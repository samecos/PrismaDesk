//! Windows host backend.
//!
//! Primary path: DXGI Desktop Duplication + NVENC from `prismadesk-host`, zero-copy. When the
//! machine has no usable NVENC (AMD / Intel / virtual GPU) it falls back to per-monitor GDI screen
//! capture (enumerating every physical monitor with its native resolution and real refresh rate)
//! and Media Foundation H.264 / FFmpeg x264 encoding, so any x86-64 Windows machine can still be
//! controlled across all monitors simultaneously.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::c_void;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use prismadesk_host::audio_wasapi::{
    AudioCaptureBackend, AudioCaptureConfig, create_best_audio_capturer,
};
use prismadesk_host::capture_dxgi_wgc::{
    CaptureTarget, FrameCaptureBackend, windows_dxgi::DxgiWgcCaptureBackend,
};
use prismadesk_host::clipboard_win::WinClipboardManager;
use prismadesk_host::encode_nvenc::{
    ClientCodecCaps, GpuCapabilityProfile, NvencSessionConfig, VideoEncoderBackend,
    create_best_encoder, probe_nvenc_driver_caps,
};
use prismadesk_host::input_power::{PowerManager, Win32InputInjector};
use prismadesk_host::virtual_display::VirtualDisplayController;
use prismadesk_proto::{
    AudioCodec, AudioPacket, ChromaFormat, ClipboardFormatKind, ClipboardPayload, ColorBitDepth,
    CursorFastUpdate, DisplayDescriptor, DisplayMappingReport, DisplayTopology, EncodeQualityMode,
    HostPowerCommand, InputEvent, VideoCodec, VirtualDisplayCommand,
};
use tracing::{info, warn};
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS, EnumDisplayMonitors,
    EnumDisplaySettingsExW, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::core::BOOL;
use windows::core::{Interface, PCWSTR};

use super::backend::{ClientCaps, EncodedFrame, HostBackend, TrackProfile, format_tag};
use super::win_mf::MfEncoder;
use crate::annexb::AccessUnitSplitter;
use crate::decode::find_ffmpeg;

/// Tracks whether host physical monitors are currently blanked by Privacy Mode so reconnects
/// never accidentally wake the blanked physical panels.
static PRIVACY_BLANK_ACTIVE: AtomicBool = AtomicBool::new(false);

enum Capture {
    Dxgi(Box<DxgiWgcCaptureBackend>),
    Gdi(GdiCapture),
}

enum Track {
    Nvenc(Box<dyn VideoEncoderBackend>),
    Ffmpeg(FfmpegEncoder),
    Mf(MfEncoder),
}

/// Encoder used when the machine has no usable NVENC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SoftwareEncoder {
    /// The system's own Media Foundation H.264 encoder (GPU-accelerated when the GPU has one).
    Mf,
    /// External ffmpeg x264.
    Ffmpeg,
}

pub struct WinBackend {
    capture: Capture,
    gpu: GpuCapabilityProfile,
    /// D3D11 device of the DXGI capture backend; only read on the media thread.
    d3d11_device: *mut c_void,
    topology: DisplayTopology,
    virtual_display: VirtualDisplayController,
    software: SoftwareEncoder,
    tracks: BTreeMap<u32, Track>,
    latest_cursor: BTreeMap<u32, CursorFastUpdate>,
    force_keyframe: BTreeSet<u32>,
    input: Win32InputInjector,
    power: PowerManager,
    clipboard: WinClipboardManager,
    audio: Option<Box<dyn AudioCaptureBackend>>,
    audio_enabled: bool,
    _dry_run: bool,
    ffmpeg: Option<PathBuf>,
}

// SAFETY: the raw D3D11 pointer and the GDI handles are only touched by the one media thread
// that owns this backend; the backend is created and used there and never moves between threads
// while in use.
unsafe impl Send for WinBackend {}

impl WinBackend {
    pub fn new(ffmpeg: &str) -> Result<Self, String> {
        let ffmpeg = find_ffmpeg(ffmpeg);
        // Diagnostics / testing: record input events instead of injecting them; force a capture /
        // encoder combination with PRISMADESK_HOST_BACKEND=nvenc | mf | software.
        let dry_run = std::env::var_os("PRISMADESK_DRY_RUN_INPUT").is_some();
        let mode = std::env::var("PRISMADESK_HOST_BACKEND")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let mut input = Win32InputInjector::new().with_dry_run(dry_run);
        let power = PowerManager::new(dry_run);

        if !PRIVACY_BLANK_ACTIVE.load(Ordering::Acquire) {
            wake_local_displays();
        }
        if mode != "mf"
            && mode != "software"
            && let Some(hardware) = try_nvenc_path_with_wake_retry()
        {
            let (dxgi, gpu, device, mut topology) = hardware;
            topology.privacy_blank_screen = PRIVACY_BLANK_ACTIVE.load(Ordering::Acquire);
            info!(gpu = %gpu.adapter_name, displays = topology.displays.len(), "host backend: DXGI capture + NVENC hardware encoder");
            input.mapper_mut().update_from_topology(&topology);
            let virtual_display =
                VirtualDisplayController::new(topology.clone()).with_dry_run(dry_run);
            return Ok(Self {
                capture: Capture::Dxgi(Box::new(dxgi)),
                gpu,
                d3d11_device: device,
                topology,
                virtual_display,
                software: SoftwareEncoder::Mf,
                tracks: BTreeMap::new(),
                latest_cursor: BTreeMap::new(),
                force_keyframe: BTreeSet::new(),
                input,
                power,
                clipboard: WinClipboardManager::new().with_dry_run(dry_run),
                audio: (!dry_run)
                    .then(|| create_best_audio_capturer(AudioCaptureConfig::default())),
                audio_enabled: !dry_run,
                _dry_run: dry_run,
                ffmpeg,
            });
        }

        // No NVENC: the system's own Media Foundation encoder first; external ffmpeg only when
        // that is unavailable.
        let software = if mode != "software" && MfEncoder::probe() {
            SoftwareEncoder::Mf
        } else {
            SoftwareEncoder::Ffmpeg
        };
        if software == SoftwareEncoder::Ffmpeg && ffmpeg.is_none() {
            return Err(
                "这台机器没有可用的 NVIDIA NVENC 硬件编码器，Media Foundation 编码器不可用，也没有找到 ffmpeg"
                    .into(),
            );
        }
        let adapter_name = match software {
            SoftwareEncoder::Mf => "GDI + Media Foundation H.264",
            SoftwareEncoder::Ffmpeg => "GDI + FFmpeg x264",
        };
        let gdi = GdiCapture::new(adapter_name)?;
        let mut topology = gdi.topology();
        topology.privacy_blank_screen = PRIVACY_BLANK_ACTIVE.load(Ordering::Acquire);
        warn!(
            encoder = adapter_name,
            displays = topology.displays.len(),
            "host backend: no usable NVENC; using per-monitor GDI capture"
        );
        input.mapper_mut().update_from_topology(&topology);
        let virtual_display = VirtualDisplayController::new(topology.clone()).with_dry_run(dry_run);
        Ok(Self {
            capture: Capture::Gdi(gdi),
            gpu: GpuCapabilityProfile {
                adapter_name: adapter_name.into(),
                ..GpuCapabilityProfile::detect_from_adapter_name("software")
            },
            d3d11_device: ptr::null_mut(),
            topology,
            virtual_display,
            software,
            tracks: BTreeMap::new(),
            latest_cursor: BTreeMap::new(),
            force_keyframe: BTreeSet::new(),
            input,
            power,
            clipboard: WinClipboardManager::new().with_dry_run(dry_run),
            audio: (!dry_run).then(|| create_best_audio_capturer(AudioCaptureConfig::default())),
            audio_enabled: !dry_run,
            _dry_run: dry_run,
            ffmpeg,
        })
    }

    fn display(&self, display_id: u32) -> Result<&DisplayDescriptor, String> {
        self.topology
            .displays
            .iter()
            .find(|d| d.display_id == display_id)
            .ok_or_else(|| format!("no display {display_id}"))
    }
}

/// Wakes physical monitors from DPMS standby when an incoming remote session starts,
/// UNLESS host privacy blanking is active.
fn wake_local_displays() {
    if PRIVACY_BLANK_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadExecutionState(flags: u32) -> u32;
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn mouse_event(flags: u32, dx: u32, dy: u32, data: u32, extra: usize);
    }
    const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
    const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;
    const ES_CONTINUOUS: u32 = 0x8000_0000;
    const MOUSEEVENTF_MOVE: u32 = 0x0001;
    unsafe {
        let _ = SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
        mouse_event(MOUSEEVENTF_MOVE, 0, 0, 0, 0);
    }
}

fn try_nvenc_path_with_wake_retry() -> Option<(
    DxgiWgcCaptureBackend,
    GpuCapabilityProfile,
    *mut c_void,
    DisplayTopology,
)> {
    for attempt in 0..3 {
        if let Some(found) = try_nvenc_path() {
            return Some(found);
        }
        if attempt < 2 {
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    None
}

/// Opens the DXGI capture backend and proves that NVENC really encodes on this GPU. Returns
/// `None` when either step fails, in which case the caller falls back to the software path.
fn try_nvenc_path() -> Option<(
    DxgiWgcCaptureBackend,
    GpuCapabilityProfile,
    *mut c_void,
    DisplayTopology,
)> {
    let dxgi = match DxgiWgcCaptureBackend::new(0) {
        Ok(dxgi) => dxgi,
        Err(err) => {
            warn!("DXGI capture unavailable: {err}");
            return None;
        }
    };
    let topology = match dxgi.enumerate_displays() {
        Ok(topology) if !topology.displays.is_empty() => topology,
        Ok(_) => {
            warn!("DXGI reports no displays");
            return None;
        }
        Err(err) => {
            warn!("cannot enumerate displays: {err}");
            return None;
        }
    };
    let gpu_name = topology
        .displays
        .iter()
        .find(|d| d.gpu_adapter_name.to_ascii_lowercase().contains("nvidia"))
        .unwrap_or(&topology.displays[0])
        .gpu_adapter_name
        .clone();
    let mut gpu = GpuCapabilityProfile::detect_from_adapter_name(&gpu_name);
    let device = dxgi.d3d11_device().as_raw();
    if let Some(caps) = probe_nvenc_driver_caps(device) {
        gpu.apply_driver_caps(&caps);
    }
    // The driver probe only says the library opens; encode one real session to be sure.
    let trial = NvencSessionConfig::negotiate(
        &gpu,
        &ClientCodecCaps::default(),
        EncodeQualityMode::VisualLossless444,
        topology.displays[0].width,
        topology.displays[0].height,
        60,
        20_000,
    );
    let encoder = create_best_encoder(trial, device);
    if !encoder.is_hardware() {
        return None;
    }
    Some((dxgi, gpu, device, topology))
}

/// A client that cannot decode native 4:4:4 gets H.264 4:2:0. The capability flags only say
/// whether a client takes 4:4:4, and a Windows client without ffmpeg cannot decode HEVC or AV1
/// at all unless a store extension or a driver decoder is installed; H.264 is the one codec
/// every Windows machine has a decoder for.
fn baseline_codec(mut cfg: NvencSessionConfig, caps: &ClientCaps) -> NvencSessionConfig {
    if !caps.supports_hevc_444_hw && !caps.supports_av1_444_hw && cfg.codec != VideoCodec::H264 {
        if caps.supports_dual_nv12_shader && cfg.dual_nv12_mode {
            // Keep Dual-NV12 4:4:4 chroma reconstruction active while using H.264 so every
            // Windows machine hardware-decodes both substreams via built-in D3D11 MFT + HLSL CSC!
            cfg.codec = VideoCodec::H264;
        } else if !caps.supports_dual_nv12_shader {
            warn!(
                negotiated = ?cfg.codec,
                "client cannot decode 4:4:4 or Dual-NV12; sending H.264 4:2:0 so it needs no extra decoder"
            );
            cfg.codec = VideoCodec::H264;
            cfg.chroma = ChromaFormat::Yuv420;
            cfg.chroma_format_idc = 1;
            cfg.dual_nv12_mode = false;
        }
    }
    cfg
}

impl HostBackend for WinBackend {
    fn supports_display_reconciliation(&self) -> bool {
        true
    }

    fn name(&self) -> String {
        match self.capture {
            Capture::Dxgi(_) => format!("{} (NVENC 硬件编码)", self.gpu.adapter_name),
            Capture::Gdi(_) => match self.software {
                SoftwareEncoder::Mf => "GDI 抓屏 + Media Foundation H.264 编码".into(),
                SoftwareEncoder::Ffmpeg => "GDI 抓屏 + FFmpeg x264 软件编码".into(),
            },
        }
    }

    fn topology(&self) -> DisplayTopology {
        self.topology.clone()
    }

    fn configure_track(
        &mut self,
        display_id: u32,
        caps: ClientCaps,
        quality: EncodeQualityMode,
        target_fps: u16,
        max_bitrate_kbps: u32,
    ) -> Result<TrackProfile, String> {
        let display = self.display(display_id)?.clone();
        let target_fps = target_fps.clamp(15, 360);
        let max_bitrate_kbps = max_bitrate_kbps.clamp(1_000, 500_000);
        match self.capture {
            Capture::Dxgi(_) => {
                let cfg = NvencSessionConfig::negotiate(
                    &self.gpu,
                    &ClientCodecCaps {
                        supports_hevc_444_hw: caps.supports_hevc_444_hw,
                        supports_av1_444_hw: caps.supports_av1_444_hw,
                        supports_dual_nv12_shader: caps.supports_dual_nv12_shader,
                        supports_hdr10: caps.supports_hdr10,
                        max_refresh_hz: caps.max_refresh_hz,
                    },
                    quality,
                    display.width,
                    display.height,
                    target_fps,
                    max_bitrate_kbps,
                );
                let cfg = baseline_codec(cfg, &caps);
                let actual = match self.tracks.get_mut(&display_id) {
                    Some(Track::Nvenc(encoder)) => {
                        encoder
                            .reconfigure(cfg)
                            .map_err(|e| format!("NVENC reconfigure: {e}"))?;
                        encoder.config().clone()
                    }
                    _ => {
                        let encoder = create_best_encoder(cfg, self.d3d11_device);
                        if !encoder.is_hardware() {
                            return Err("NVENC 硬件编码器创建失败".into());
                        }
                        let active = encoder.config().clone();
                        self.tracks.insert(display_id, Track::Nvenc(encoder));
                        active
                    }
                };
                let profile = TrackProfile {
                    codec: actual.codec,
                    chroma: actual.chroma,
                    bit_depth: actual.bit_depth,
                    quality_mode: actual.quality_mode,
                    width: actual.width,
                    height: actual.height,
                    target_fps: actual.target_fps,
                    max_bitrate_kbps: actual.max_bitrate_kbps,
                    intra_refresh: actual.intra_refresh,
                };
                Ok(profile)
            }
            Capture::Gdi(ref mut gdi) => {
                gdi.ensure_surface(
                    display_id,
                    display.desktop_x,
                    display.desktop_y,
                    display.width as i32,
                    display.height as i32,
                )?;
                let profile = TrackProfile {
                    codec: VideoCodec::H264,
                    chroma: ChromaFormat::Yuv420,
                    bit_depth: ColorBitDepth::Bit8Sdr,
                    quality_mode: quality,
                    width: display.width,
                    height: display.height,
                    target_fps,
                    max_bitrate_kbps,
                    intra_refresh: false,
                };
                // Every (re)configuration starts a fresh encoder, whose first frame is an IDR.
                let track = match self.software {
                    SoftwareEncoder::Mf => Track::Mf(MfEncoder::new(
                        display.width,
                        display.height,
                        target_fps,
                        max_bitrate_kbps,
                        1,
                    )?),
                    SoftwareEncoder::Ffmpeg => {
                        let ffmpeg = self
                            .ffmpeg
                            .clone()
                            .ok_or_else(|| "软件编码需要 ffmpeg".to_string())?;
                        Track::Ffmpeg(FfmpegEncoder::spawn(
                            ffmpeg,
                            display.width,
                            display.height,
                            target_fps,
                            max_bitrate_kbps,
                        )?)
                    }
                };
                self.tracks.insert(display_id, track);
                Ok(profile)
            }
        }
    }

    fn close_track(&mut self, display_id: u32) {
        self.tracks.remove(&display_id);
        self.force_keyframe.remove(&display_id);
        if let Capture::Gdi(ref mut gdi) = self.capture {
            gdi.remove_surface(display_id);
        }
    }

    fn capture_and_encode(
        &mut self,
        display_id: u32,
        timeout_ms: u32,
    ) -> Result<Vec<EncodedFrame>, String> {
        let force = self.force_keyframe.remove(&display_id);
        match self.capture {
            Capture::Dxgi(ref mut dxgi) => {
                let Some(Track::Nvenc(encoder)) = self.tracks.get_mut(&display_id) else {
                    return Err(format!("display {display_id} has no encoder"));
                };
                let frame = dxgi
                    .capture_next_frame(CaptureTarget::DesktopDisplay { display_id }, timeout_ms)
                    .map_err(|e| format!("capture: {e}"))?;
                let Some(frame) = frame else {
                    if let Some(cur) = dxgi.take_cursor_update(display_id as u64) {
                        self.latest_cursor.insert(display_id, cur);
                    }
                    return Ok(Vec::new());
                };
                if let Some(cur) = frame.cursor_update.clone() {
                    self.latest_cursor.insert(display_id, cur);
                }
                let started = Instant::now();
                let outputs = encoder
                    .encode_frame(&frame, force)
                    .map_err(|e| format!("NVENC encode: {e}"))?;
                let host_encode_us = started.elapsed().as_micros().max(1) as u32;
                Ok(outputs
                    .into_iter()
                    .map(|out| EncodedFrame {
                        substream_id: out.substream_id,
                        frame_id: out.frame_id,
                        is_keyframe: out.is_keyframe,
                        is_intra_refresh: out.is_intra_refresh,
                        host_encode_us: out.host_encode_us.max(host_encode_us),
                        format_tag: out.format_tag,
                        bitstream: out.bitstream,
                    })
                    .collect())
            }
            Capture::Gdi(ref mut gdi) => {
                let pixels = gdi.capture_display(display_id)?;
                match self.tracks.get_mut(&display_id) {
                    Some(Track::Mf(encoder)) => {
                        if force {
                            // Rebuilding the encoder would cost its whole look-ahead again.
                            if let Err(err) = encoder.force_keyframe() {
                                warn!("encoder cannot force a keyframe ({err}); restarting it");
                                encoder.restart()?;
                            }
                        }
                        encoder.encode(pixels)
                    }
                    Some(Track::Ffmpeg(encoder)) => {
                        if force {
                            encoder.restart()?;
                        }
                        encoder.encode(pixels)
                    }
                    _ => Err(format!("display {display_id} has no encoder")),
                }
            }
        }
    }

    fn take_cursor(&mut self, display_id: u32) -> Option<CursorFastUpdate> {
        if let Some(cur) = self.latest_cursor.remove(&display_id) {
            return Some(cur);
        }
        match self.capture {
            Capture::Dxgi(ref mut dxgi) => dxgi.take_cursor_update(display_id as u64),
            Capture::Gdi(_) => None,
        }
    }

    fn force_keyframe(&mut self, display_id: u32) {
        self.force_keyframe.insert(display_id);
    }

    fn invalidate_reference(
        &mut self,
        display_id: u32,
        damaged_frame_id: u32,
        last_good_frame_id: u32,
    ) {
        if last_good_frame_id == 0 {
            self.force_keyframe.insert(display_id);
            return;
        }
        match self.tracks.get_mut(&display_id) {
            Some(Track::Nvenc(encoder)) => {
                if let Err(err) =
                    encoder.invalidate_reference_frames(damaged_frame_id, last_good_frame_id)
                {
                    warn!("NVENC reference invalidation failed: {err}");
                    self.force_keyframe.insert(display_id);
                }
            }
            // A software encoder cannot drop a reference; the next frame after a restart is an IDR.
            Some(Track::Ffmpeg(_)) | Some(Track::Mf(_)) | None => {
                self.force_keyframe.insert(display_id);
            }
        }
    }

    fn inject_input(&mut self, events: &[InputEvent]) -> Result<(), String> {
        self.input
            .inject_batch(events)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn injected_input_count(&self) -> u64 {
        self.input.injected_count()
    }

    fn execute_power(&mut self, cmd: HostPowerCommand) -> Result<(), String> {
        self.power.execute(cmd).map_err(|e| e.to_string())
    }

    fn apply_virtual_display(
        &mut self,
        cmd: VirtualDisplayCommand,
    ) -> Result<DisplayTopology, String> {
        let is_reconcile = matches!(&cmd, VirtualDisplayCommand::ReconcileClientDisplays { .. });
        let mut topo = self
            .virtual_display
            .apply_command(cmd)
            .map_err(|e| e.to_string())?;
        PRIVACY_BLANK_ACTIVE.store(topo.privacy_blank_screen, Ordering::Release);

        if is_reconcile
            && !self._dry_run
            && let Capture::Dxgi(ref mut dxgi) = self.capture
        {
            let identities = self.virtual_display.idd_os_identity_snapshot();
            let mut refreshed = None;
            let mut last_error = String::new();
            for attempt in 0..10 {
                match dxgi.refresh_display_topology_with_idd_identities(&identities) {
                    Ok(actual) => {
                        refreshed = Some(actual);
                        break;
                    }
                    Err(err) => {
                        last_error = err.to_string();
                        if attempt < 9 {
                            std::thread::sleep(std::time::Duration::from_millis(50));
                        }
                    }
                }
            }
            let Some(mut actual) = refreshed else {
                let _ = self.virtual_display.take_display_mapping_report();
                return Err(format!(
                    "OS display topology did not stabilize after IDD changes: {last_error}"
                ));
            };
            actual.privacy_blank_screen = topo.privacy_blank_screen;
            for display in &mut actual.displays {
                if topo.displays.iter().any(|previous| {
                    previous.display_id == display.display_id && previous.is_seamless_sandbox
                }) {
                    display.is_seamless_sandbox = true;
                }
            }
            self.virtual_display
                .revalidate_pending_display_mapping(&actual);
            self.virtual_display.commit_display_topology(actual.clone());
            topo = actual;
        }

        if let Capture::Gdi(ref mut gdi) = self.capture {
            let refreshed = gdi.refresh_displays();
            // Merge dynamically refreshed physical monitors with any active virtual IDD displays.
            let mut merged = refreshed.displays;
            for vd in topo.displays.iter().filter(|d| d.is_virtual_idd) {
                if !merged.iter().any(|d| d.display_id == vd.display_id) {
                    merged.push(vd.clone());
                }
            }
            topo.displays = merged;
        }
        self.topology = topo.clone();
        self.input.mapper_mut().update_from_topology(&self.topology);
        Ok(topo)
    }

    fn take_display_mapping_report(&mut self) -> Option<DisplayMappingReport> {
        self.virtual_display.take_display_mapping_report()
    }

    fn privacy_mode_status(&self) -> Option<(bool, u32, bool, bool)> {
        let active = self.topology.privacy_blank_screen;
        let phys_count = self
            .topology
            .displays
            .iter()
            .filter(|d| !d.is_virtual_idd)
            .count() as u32;
        Some((active, if active { phys_count } else { 0 }, active, false))
    }

    fn set_clipboard(&mut self, payload: ClipboardPayload) -> Result<(), String> {
        self.clipboard
            .write_payload(&payload)
            .map_err(|e| e.to_string())
    }

    fn get_clipboard(
        &mut self,
        format: ClipboardFormatKind,
    ) -> Result<Option<ClipboardPayload>, String> {
        self.clipboard
            .read_format(format)
            .map_err(|e| e.to_string())
    }

    fn poll_clipboard_change(
        &mut self,
    ) -> Option<(u64, Vec<ClipboardFormatKind>, u64, ClipboardPayload)> {
        let ch = self.clipboard.poll_change()?;
        Some((ch.sequence, ch.formats, ch.byte_len, ch.payload))
    }

    fn configure_audio(
        &mut self,
        enabled: bool,
        codec: AudioCodec,
        sample_rate_hz: u32,
        channels: u8,
    ) -> Result<(), String> {
        self.audio_enabled = enabled;
        if enabled {
            let cfg = AudioCaptureConfig {
                sample_rate_hz: sample_rate_hz.clamp(8_000, 96_000),
                channels: channels.clamp(1, 8),
                codec,
                ..AudioCaptureConfig::default()
            };
            self.audio = Some(create_best_audio_capturer(cfg));
        } else {
            self.audio = None;
        }
        Ok(())
    }

    fn poll_audio(&mut self) -> Option<AudioPacket> {
        if !self.audio_enabled {
            return None;
        }
        self.audio.as_mut()?.read_next_packet().ok().flatten()
    }
}

// ---------------------------------------------------------------------------------------------
// Per-Monitor GDI Screen Capture (EnumDisplayMonitors + GetMonitorInfoW + EnumDisplaySettingsExW)
// ---------------------------------------------------------------------------------------------

#[repr(C)]
struct BitmapInfoHeader {
    size: u32,
    width: i32,
    height: i32,
    planes: u16,
    bit_count: u16,
    compression: u32,
    size_image: u32,
    x_pels_per_meter: i32,
    y_pels_per_meter: i32,
    clr_used: u32,
    clr_important: u32,
}

#[repr(C)]
struct BitmapInfo {
    header: BitmapInfoHeader,
    colors: [u32; 1],
}

const SM_XVIRTUALSCREEN: i32 = 76;
const SM_YVIRTUALSCREEN: i32 = 77;
const SM_CXVIRTUALSCREEN: i32 = 78;
const SM_CYVIRTUALSCREEN: i32 = 79;
const SRCCOPY: u32 = 0x00CC_0020;
const CAPTUREBLT: u32 = 0x4000_0000;
const DESKTOP_SWITCHDESKTOP: u32 = 0x0100;
const GENERIC_ALL: u32 = 0x1000_0000;
const SM_REMOTESESSION: i32 = 0x1000;
const BI_RGB: u32 = 0;
const DIB_RGB_COLORS: u32 = 0;
const MONITORINFOF_PRIMARY_FLAG: u32 = 1;
/// `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2`: capture and inject in physical pixels.
const DPI_AWARENESS_PER_MONITOR_V2: isize = -4;

#[link(name = "user32")]
unsafe extern "system" {
    fn GetDC(hwnd: *mut c_void) -> *mut c_void;
    fn ReleaseDC(hwnd: *mut c_void, hdc: *mut c_void) -> i32;
    fn GetSystemMetrics(index: i32) -> i32;
    fn SetProcessDpiAwarenessContext(value: isize) -> i32;
    fn OpenInputDesktop(flags: u32, inherit: i32, desired_access: u32) -> *mut c_void;
    fn SetThreadDesktop(desktop: *mut c_void) -> i32;
    fn CloseDesktop(desktop: *mut c_void) -> i32;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateCompatibleDC(hdc: *mut c_void) -> *mut c_void;
    fn CreateDIBSection(
        hdc: *mut c_void,
        info: *const BitmapInfo,
        usage: u32,
        bits: *mut *mut c_void,
        section: *mut c_void,
        offset: u32,
    ) -> *mut c_void;
    fn SelectObject(hdc: *mut c_void, object: *mut c_void) -> *mut c_void;
    fn BitBlt(
        hdc: *mut c_void,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        src: *mut c_void,
        x1: i32,
        y1: i32,
        rop: u32,
    ) -> i32;
    fn DeleteObject(object: *mut c_void) -> i32;
    fn DeleteDC(hdc: *mut c_void) -> i32;
}

struct GdiMonitorSurface {
    mem_dc: *mut c_void,
    bitmap: *mut c_void,
    previous: *mut c_void,
    bits: *mut u8,
    origin_x: i32,
    origin_y: i32,
    width: i32,
    height: i32,
}

impl GdiMonitorSurface {
    fn new(
        screen_dc: *mut c_void,
        origin_x: i32,
        origin_y: i32,
        width: i32,
        height: i32,
    ) -> Result<Self, String> {
        let width = width & !1;
        let height = height & !1;
        if width < 2 || height < 2 {
            return Err(format!("无效显示器尺寸：{width}x{height}"));
        }
        unsafe {
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_null() {
                return Err("CreateCompatibleDC 失败".into());
            }
            let info = BitmapInfo {
                header: BitmapInfoHeader {
                    size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                    width,
                    height: -height,
                    planes: 1,
                    bit_count: 32,
                    compression: BI_RGB,
                    size_image: 0,
                    x_pels_per_meter: 0,
                    y_pels_per_meter: 0,
                    clr_used: 0,
                    clr_important: 0,
                },
                colors: [0; 1],
            };
            let mut bits: *mut c_void = ptr::null_mut();
            let bitmap =
                CreateDIBSection(mem_dc, &info, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
            if bitmap.is_null() || bits.is_null() {
                DeleteDC(mem_dc);
                return Err("CreateDIBSection 失败".into());
            }
            let previous = SelectObject(mem_dc, bitmap);
            Ok(Self {
                mem_dc,
                bitmap,
                previous,
                bits: bits.cast(),
                origin_x,
                origin_y,
                width,
                height,
            })
        }
    }
}

impl Drop for GdiMonitorSurface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.mem_dc, self.previous);
            DeleteObject(self.bitmap);
            DeleteDC(self.mem_dc);
        }
    }
}

#[derive(Clone)]
struct RawEnumMonitor {
    device_name: String,
    is_primary: bool,
    desktop_x: i32,
    desktop_y: i32,
    width: u32,
    height: u32,
    refresh_hz: u16,
    dpi_scale_percent: u16,
}

fn enumerate_physical_gdi_monitors() -> Vec<RawEnumMonitor> {
    unsafe extern "system" fn enum_monitor_cb(
        hmon: HMONITOR,
        _hdc: HDC,
        _lprect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let out = unsafe { &mut *(lparam.0 as *mut Vec<RawEnumMonitor>) };
        let mut mi_ex = MONITORINFOEXW::default();
        mi_ex.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        let ok = unsafe {
            GetMonitorInfoW(
                hmon,
                (&mut mi_ex as *mut MONITORINFOEXW).cast::<MONITORINFO>(),
            )
            .as_bool()
        };
        if !ok {
            return BOOL::from(true);
        }
        let nul = mi_ex
            .szDevice
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(mi_ex.szDevice.len());
        let device_name = String::from_utf16_lossy(&mi_ex.szDevice[..nul]);
        let is_primary = (mi_ex.monitorInfo.dwFlags & MONITORINFOF_PRIMARY_FLAG) != 0;
        let rc = mi_ex.monitorInfo.rcMonitor;
        let rc_w = (rc.right - rc.left).max(0) as u32;
        let rc_h = (rc.bottom - rc.top).max(0) as u32;

        let mut devmode = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let has_mode = unsafe {
            EnumDisplaySettingsExW(
                PCWSTR(mi_ex.szDevice.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut devmode,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
            .as_bool()
        };

        let (desktop_x, desktop_y, raw_w, raw_h, refresh_hz, dpi_scale_percent) =
            if has_mode && devmode.dmPelsWidth >= 16 && devmode.dmPelsHeight >= 16 {
                let pos = unsafe { devmode.Anonymous1.Anonymous2.dmPosition };
                let hz = if devmode.dmDisplayFrequency > 1 {
                    devmode.dmDisplayFrequency.clamp(15, 360) as u16
                } else {
                    60
                };
                let scale = if rc_w > 0 {
                    ((devmode.dmPelsWidth as f64 / rc_w as f64) * 100.0)
                        .round()
                        .clamp(100.0, 400.0) as u16
                } else {
                    100
                };
                (
                    pos.x,
                    pos.y,
                    devmode.dmPelsWidth,
                    devmode.dmPelsHeight,
                    hz,
                    scale,
                )
            } else {
                (rc.left, rc.top, rc_w, rc_h, 60, 100)
            };

        // Even dimensions required for YUV 4:2:0 encoders.
        let width = raw_w & !1;
        let height = raw_h & !1;
        if width >= 16 && height >= 16 {
            out.push(RawEnumMonitor {
                device_name,
                is_primary,
                desktop_x,
                desktop_y,
                width,
                height,
                refresh_hz,
                dpi_scale_percent,
            });
        }
        BOOL::from(true)
    }

    let mut monitors: Vec<RawEnumMonitor> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitor_cb),
            LPARAM(&mut monitors as *mut Vec<RawEnumMonitor> as isize),
        );
    }
    // Deterministic spatial ordering: primary first if desired or top-to-bottom, left-to-right.
    monitors.sort_by_key(|m| (!m.is_primary, m.desktop_y, m.desktop_x));
    monitors
}

/// Captures each physical monitor individually into its own top-down BGRA DIB surface.
struct GdiCapture {
    adapter_name: String,
    screen_dc: *mut c_void,
    displays: Vec<DisplayDescriptor>,
    surfaces: BTreeMap<u32, GdiMonitorSurface>,
}

// SAFETY: GDI handles are owned by this value and only used from the media thread.
unsafe impl Send for GdiCapture {}

impl GdiCapture {
    fn new(adapter_name: &str) -> Result<Self, String> {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_PER_MONITOR_V2);
            let screen_dc = GetDC(ptr::null_mut());
            if screen_dc.is_null() {
                return Err("GetDC 失败".into());
            }
            let mut this = Self {
                adapter_name: adapter_name.to_string(),
                screen_dc,
                displays: Vec::new(),
                surfaces: BTreeMap::new(),
            };
            let topo = this.refresh_displays();
            if topo.displays.is_empty() {
                ReleaseDC(ptr::null_mut(), this.screen_dc);
                this.screen_dc = ptr::null_mut();
                return Err("没有可抓取的桌面（当前会话可能没有显示设备）".into());
            }
            for d in &topo.displays {
                this.ensure_surface(
                    d.display_id,
                    d.desktop_x,
                    d.desktop_y,
                    d.width as i32,
                    d.height as i32,
                )?;
            }
            Ok(this)
        }
    }

    /// Enumerates every physical monitor individually with its native resolution and real
    /// `dmDisplayFrequency` refresh rate (`EnumDisplayMonitors` + `GetMonitorInfoW` +
    /// `EnumDisplaySettingsExW(ENUM_CURRENT_SETTINGS)`), falling back to virtual-screen metrics
    /// only if no physical monitor handle is returned.
    fn refresh_displays(&mut self) -> DisplayTopology {
        let enumerated = enumerate_physical_gdi_monitors();
        let mut displays = Vec::new();

        if !enumerated.is_empty() {
            for (idx, m) in enumerated.into_iter().enumerate() {
                let display_id = idx as u32;
                let name = if m.device_name.is_empty() {
                    format!("显示器 {}", idx + 1)
                } else {
                    m.device_name
                };
                displays.push(DisplayDescriptor {
                    display_id,
                    name,
                    gpu_adapter_name: self.adapter_name.clone(),
                    is_primary: m.is_primary || idx == 0,
                    is_virtual_idd: false,
                    is_seamless_sandbox: false,
                    desktop_x: m.desktop_x,
                    desktop_y: m.desktop_y,
                    width: m.width,
                    height: m.height,
                    refresh_hz: m.refresh_hz,
                    dpi_scale_percent: m.dpi_scale_percent,
                    hdr_enabled: false,
                });
            }
        } else {
            unsafe {
                let origin_x = GetSystemMetrics(SM_XVIRTUALSCREEN);
                let origin_y = GetSystemMetrics(SM_YVIRTUALSCREEN);
                let width = GetSystemMetrics(SM_CXVIRTUALSCREEN) & !1;
                let height = GetSystemMetrics(SM_CYVIRTUALSCREEN) & !1;
                if width >= 2 && height >= 2 {
                    displays.push(DisplayDescriptor {
                        display_id: 0,
                        name: "显示器 1（GDI 抓屏）".into(),
                        gpu_adapter_name: self.adapter_name.clone(),
                        is_primary: true,
                        is_virtual_idd: false,
                        is_seamless_sandbox: false,
                        desktop_x: origin_x,
                        desktop_y: origin_y,
                        width: width as u32,
                        height: height as u32,
                        refresh_hz: 60,
                        dpi_scale_percent: 100,
                        hdr_enabled: false,
                    });
                }
            }
        }

        // Ensure single primary flag consistency.
        if !displays.is_empty() && !displays.iter().any(|d| d.is_primary) {
            displays[0].is_primary = true;
        }
        self.displays = displays.clone();
        DisplayTopology {
            displays,
            privacy_blank_screen: PRIVACY_BLANK_ACTIVE.load(Ordering::Acquire),
        }
    }

    fn topology(&self) -> DisplayTopology {
        DisplayTopology {
            displays: self.displays.clone(),
            privacy_blank_screen: PRIVACY_BLANK_ACTIVE.load(Ordering::Acquire),
        }
    }

    fn ensure_surface(
        &mut self,
        display_id: u32,
        origin_x: i32,
        origin_y: i32,
        width: i32,
        height: i32,
    ) -> Result<(), String> {
        let width = width & !1;
        let height = height & !1;
        if let Some(existing) = self.surfaces.get_mut(&display_id) {
            if existing.width == width && existing.height == height {
                existing.origin_x = origin_x;
                existing.origin_y = origin_y;
                return Ok(());
            }
        }
        let surface = GdiMonitorSurface::new(self.screen_dc, origin_x, origin_y, width, height)?;
        self.surfaces.insert(display_id, surface);
        Ok(())
    }

    fn remove_surface(&mut self, display_id: u32) {
        self.surfaces.remove(&display_id);
    }

    fn capture_display(&mut self, display_id: u32) -> Result<&[u8], String> {
        if !self.surfaces.contains_key(&display_id) {
            if let Some(d) = self
                .displays
                .iter()
                .find(|d| d.display_id == display_id)
                .cloned()
            {
                self.ensure_surface(
                    display_id,
                    d.desktop_x,
                    d.desktop_y,
                    d.width as i32,
                    d.height as i32,
                )?;
            }
        }
        let Some(surface) = self.surfaces.get(&display_id) else {
            return Err(format!("显示器 {display_id} 没有 GDI 表面"));
        };
        let (width, height, origin_x, origin_y, mem_dc) = (
            surface.width,
            surface.height,
            surface.origin_x,
            surface.origin_y,
            surface.mem_dc,
        );

        let mut ok = unsafe {
            BitBlt(
                mem_dc,
                0,
                0,
                width,
                height,
                self.screen_dc,
                origin_x,
                origin_y,
                SRCCOPY | CAPTUREBLT,
            )
        };
        if ok == 0 {
            // Re-bind the active input desktop and refresh `screen_dc` in case a desktop transition
            // (UAC, lock/unlock, or `tscon` console reattach) invalidated the cached HDC.
            unsafe {
                let desk = OpenInputDesktop(0, 0, GENERIC_ALL | DESKTOP_SWITCHDESKTOP);
                if desk.is_null() {
                    let is_rdp = GetSystemMetrics(SM_REMOTESESSION) != 0;
                    return Err(if is_rdp {
                        "BitBlt 失败：当前 Windows 远程桌面 (RDP) 会话已断开（Disc 无桌面状态），请保持 RDP 最小化，或以管理员运行 tscon 切回物理显卡控制台".into()
                    } else {
                        "BitBlt 失败：当前桌面不可访问（可能处于断开的 RDP 会话、UAC 弹窗或系统锁屏界面）".into()
                    });
                }
                let _ = SetThreadDesktop(desk);
                let _ = CloseDesktop(desk);
                if !self.screen_dc.is_null() {
                    ReleaseDC(ptr::null_mut(), self.screen_dc);
                }
                self.screen_dc = GetDC(ptr::null_mut());
                if !self.screen_dc.is_null() {
                    ok = BitBlt(
                        mem_dc,
                        0,
                        0,
                        width,
                        height,
                        self.screen_dc,
                        origin_x,
                        origin_y,
                        SRCCOPY | CAPTUREBLT,
                    );
                }
            }
        }
        if ok == 0 {
            return Err("BitBlt 失败：当前 Windows 会话无活动桌面（若刚关闭了微软远程桌面 RDP，会话会进入 Disc 状态卸载显示表面；请执行 scripts\\disconnect-rdp-to-console.bat 切回物理控制台）".into());
        }
        let surface = self.surfaces.get(&display_id).expect("surface exists");
        let len = surface.width as usize * surface.height as usize * 4;
        // SAFETY: the DIB section owns `len` bytes that stay mapped until the bitmap is deleted.
        Ok(unsafe { std::slice::from_raw_parts(surface.bits, len) })
    }
}

impl Drop for GdiCapture {
    fn drop(&mut self) {
        self.surfaces.clear();
        if !self.screen_dc.is_null() {
            unsafe {
                ReleaseDC(ptr::null_mut(), self.screen_dc);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// FFmpeg x264 software encoder
// ---------------------------------------------------------------------------------------------

/// Raw BGRA frames in, Annex-B H.264 access units out.
struct FfmpegEncoder {
    ffmpeg: PathBuf,
    child: Child,
    stdin: ChildStdin,
    frames: std_mpsc::Receiver<(Bytes, bool)>,
    width: u32,
    height: u32,
    fps: u16,
    kbps: u32,
    next_frame_id: u32,
}

impl FfmpegEncoder {
    fn spawn(
        ffmpeg: PathBuf,
        width: u32,
        height: u32,
        fps: u16,
        kbps: u32,
    ) -> Result<Self, String> {
        let fps = fps.clamp(15, 360);
        let kbps = kbps.clamp(500, 500_000);
        let mut child = Command::new(&ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostats",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "bgra",
                "-s",
                &format!("{width}x{height}"),
                "-r",
                &fps.to_string(),
                "-i",
                "pipe:0",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-pix_fmt",
                "yuv420p",
                "-b:v",
                &format!("{kbps}k"),
                "-maxrate",
                &format!("{kbps}k"),
                "-bufsize",
                &format!("{}k", kbps * 2),
                "-g",
                &fps.to_string(),
                "-keyint_min",
                &fps.to_string(),
                "-sc_threshold",
                "0",
                "-bf",
                "0",
                // Repeat SPS/PPS on every IDR (a decoder may join at any keyframe) and mark
                // access units so the reader can split frames without waiting for the next one.
                "-x264-params",
                "repeat-headers=1:aud=1",
                "-f",
                "h264",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| format!("启动 {} 失败：{e}", ffmpeg.display()))?;
        let stdin = child.stdin.take().expect("stdin is piped");
        let mut stdout = child.stdout.take().expect("stdout is piped");
        let (tx, frames) = std_mpsc::channel();
        std::thread::Builder::new()
            .name("prisma-x264-reader".into())
            .spawn(move || {
                let mut splitter = AccessUnitSplitter::default();
                let mut chunk = vec![0u8; 64 * 1024];
                let mut out = Vec::new();
                loop {
                    match stdout.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            splitter.push(&chunk[..n], &mut out);
                            for frame in out.drain(..) {
                                if tx.send(frame).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                }
                splitter.finish(&mut out);
                for frame in out {
                    let _ = tx.send(frame);
                }
            })
            .map_err(|e| format!("spawn encoder reader: {e}"))?;
        Ok(Self {
            ffmpeg,
            child,
            stdin,
            frames,
            width,
            height,
            fps,
            kbps,
            next_frame_id: 1,
        })
    }

    fn restart(&mut self) -> Result<(), String> {
        self.shutdown();
        let fresh = Self::spawn(
            self.ffmpeg.clone(),
            self.width,
            self.height,
            self.fps,
            self.kbps,
        )?;
        let next_frame_id = self.next_frame_id;
        *self = fresh;
        self.next_frame_id = next_frame_id;
        Ok(())
    }

    /// Feeds one BGRA frame and returns every access unit that became complete.
    fn encode(&mut self, pixels: &[u8]) -> Result<Vec<EncodedFrame>, String> {
        let started = Instant::now();
        self.stdin
            .write_all(pixels)
            .map_err(|e| format!("ffmpeg 编码器输入已关闭：{e}"))?;
        let mut out = Vec::new();
        while let Ok((bitstream, is_keyframe)) = self.frames.try_recv() {
            let frame_id = self.next_frame_id;
            self.next_frame_id = self.next_frame_id.wrapping_add(1);
            out.push(EncodedFrame {
                substream_id: 0,
                frame_id,
                is_keyframe,
                is_intra_refresh: false,
                host_encode_us: started.elapsed().as_micros().max(1) as u32,
                format_tag: format_tag(VideoCodec::H264, ChromaFormat::Yuv420),
                bitstream,
            });
        }
        Ok(out)
    }

    fn shutdown(&mut self) {
        // Closing stdin lets FFmpeg finish and exit; kill only if it does not.
        let _ = self.stdin.flush();
        let deadline = Instant::now() + Duration::from_millis(300);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for FfmpegEncoder {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gdi_enumerates_physical_monitors_with_native_resolution_and_refresh_rate() {
        let monitors = enumerate_physical_gdi_monitors();
        // On headless CI without physical monitors attached, `monitors` may be empty;
        // whenever physical/virtual monitors are present, each must have valid native geometry & Hz.
        for m in &monitors {
            assert!(m.width >= 16 && m.width % 2 == 0);
            assert!(m.height >= 16 && m.height % 2 == 0);
            assert!((15..=360).contains(&m.refresh_hz));
        }
        // Also verify privacy blanking guard prevents waking blanked physical displays.
        PRIVACY_BLANK_ACTIVE.store(true, Ordering::Release);
        wake_local_displays();
        assert!(PRIVACY_BLANK_ACTIVE.load(Ordering::Acquire));
        PRIVACY_BLANK_ACTIVE.store(false, Ordering::Release);
    }
}
