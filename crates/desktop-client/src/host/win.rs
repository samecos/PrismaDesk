//! Windows host backend.
//!
//! Primary path: DXGI Desktop Duplication + NVENC from `prismadesk-host`, zero-copy. When the
//! machine has no usable NVENC (AMD / Intel / virtual GPU) it falls back to GDI screen capture
//! and an FFmpeg x264 software encoder, so any x86-64 Windows machine can still be controlled.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::c_void;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::ptr;
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use prismadesk_host::capture_dxgi_wgc::{
    CaptureTarget, FrameCaptureBackend, windows_dxgi::DxgiWgcCaptureBackend,
};
use prismadesk_host::encode_nvenc::{
    ClientCodecCaps, GpuCapabilityProfile, NvencSessionConfig, VideoEncoderBackend,
    create_best_encoder, probe_nvenc_driver_caps,
};
use prismadesk_host::input_power::Win32InputInjector;
use prismadesk_proto::{
    ChromaFormat, ColorBitDepth, CursorFastUpdate, DisplayDescriptor, DisplayTopology,
    EncodeQualityMode, InputEvent, VideoCodec,
};
use tracing::{info, warn};
use windows::core::Interface;

use super::backend::{ClientCaps, EncodedFrame, HostBackend, TrackProfile, format_tag};
use super::win_mf::MfEncoder;
use crate::annexb::AccessUnitSplitter;
use crate::decode::find_ffmpeg;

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
    software: SoftwareEncoder,
    tracks: BTreeMap<u32, Track>,
    latest_cursor: BTreeMap<u32, CursorFastUpdate>,
    force_keyframe: BTreeSet<u32>,
    input: Win32InputInjector,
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
        let dry_run_input = std::env::var_os("PRISMADESK_DRY_RUN_INPUT").is_some();
        let mode = std::env::var("PRISMADESK_HOST_BACKEND")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let mut input = Win32InputInjector::new().with_dry_run(dry_run_input);

        wake_local_displays();
        if mode != "mf" && mode != "software" && let Some(hardware) = try_nvenc_path_with_wake_retry() {
            let (dxgi, gpu, device, topology) = hardware;
            info!(gpu = %gpu.adapter_name, "host backend: DXGI capture + NVENC hardware encoder");
            input.mapper_mut().update_from_topology(&topology);
            return Ok(Self {
                capture: Capture::Dxgi(Box::new(dxgi)),
                gpu,
                d3d11_device: device,
                topology,
                software: SoftwareEncoder::Mf,
                tracks: BTreeMap::new(),
                latest_cursor: BTreeMap::new(),
                force_keyframe: BTreeSet::new(),
                input,
                ffmpeg,
            });
        }

        let gdi = GdiCapture::new()?;
        let topology = gdi.topology();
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
        warn!(encoder = adapter_name, "host backend: no usable NVENC; using GDI capture");
        input.mapper_mut().update_from_topology(&topology);
        Ok(Self {
            capture: Capture::Gdi(gdi),
            gpu: GpuCapabilityProfile {
                adapter_name: adapter_name.into(),
                ..GpuCapabilityProfile::detect_from_adapter_name("software")
            },
            d3d11_device: ptr::null_mut(),
            topology,
            software,
            tracks: BTreeMap::new(),
            latest_cursor: BTreeMap::new(),
            force_keyframe: BTreeSet::new(),
            input,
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

/// Wakes physical monitors from DPMS standby when an incoming remote session starts.
fn wake_local_displays() {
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

fn try_nvenc_path_with_wake_retry(
) -> Option<(DxgiWgcCaptureBackend, GpuCapabilityProfile, *mut c_void, DisplayTopology)> {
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
fn try_nvenc_path() -> Option<(DxgiWgcCaptureBackend, GpuCapabilityProfile, *mut c_void, DisplayTopology)> {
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
    if !caps.supports_hevc_444_hw
        && !caps.supports_av1_444_hw
        && !caps.supports_dual_nv12_shader
        && cfg.codec != VideoCodec::H264
    {
        warn!(
            negotiated = ?cfg.codec,
            "client cannot decode 4:4:4 or Dual-NV12; sending H.264 4:2:0 so it needs no extra decoder"
        );
        cfg.codec = VideoCodec::H264;
        cfg.chroma = ChromaFormat::Yuv420;
        cfg.chroma_format_idc = 1;
        cfg.dual_nv12_mode = false;
    }
    cfg
}

impl HostBackend for WinBackend {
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
                        encoder.reconfigure(cfg).map_err(|e| format!("NVENC reconfigure: {e}"))?;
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
            Capture::Gdi(_) => {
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
                let pixels = gdi.capture()?;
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

    fn invalidate_reference(&mut self, display_id: u32, damaged_frame_id: u32, last_good_frame_id: u32) {
        if last_good_frame_id == 0 {
            self.force_keyframe.insert(display_id);
            return;
        }
        match self.tracks.get_mut(&display_id) {
            Some(Track::Nvenc(encoder)) => {
                if let Err(err) = encoder.invalidate_reference_frames(damaged_frame_id, last_good_frame_id) {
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
        self.input.inject_batch(events).map(|_| ()).map_err(|e| e.to_string())
    }

    fn injected_input_count(&self) -> u64 {
        self.input.injected_count()
    }
}

// ---------------------------------------------------------------------------------------------
// GDI screen capture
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

/// Captures the whole virtual desktop into a top-down BGRA DIB. One surface, display id 0.
struct GdiCapture {
    screen_dc: *mut c_void,
    mem_dc: *mut c_void,
    bitmap: *mut c_void,
    previous: *mut c_void,
    bits: *mut u8,
    width: i32,
    height: i32,
    origin_x: i32,
    origin_y: i32,
}

// SAFETY: GDI handles are owned by this value and only used from the media thread.
unsafe impl Send for GdiCapture {}

impl GdiCapture {
    fn new() -> Result<Self, String> {
        unsafe {
            // Best effort: the host may already be per-monitor aware.
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_PER_MONITOR_V2);
            let origin_x = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let origin_y = GetSystemMetrics(SM_YVIRTUALSCREEN);
            // x264 needs even dimensions.
            let width = GetSystemMetrics(SM_CXVIRTUALSCREEN) & !1;
            let height = GetSystemMetrics(SM_CYVIRTUALSCREEN) & !1;
            if width < 2 || height < 2 {
                return Err("没有可抓取的桌面（当前会话可能没有显示设备）".into());
            }
            let screen_dc = GetDC(ptr::null_mut());
            if screen_dc.is_null() {
                return Err("GetDC 失败".into());
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_null() {
                ReleaseDC(ptr::null_mut(), screen_dc);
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
            let bitmap = CreateDIBSection(mem_dc, &info, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
            if bitmap.is_null() || bits.is_null() {
                DeleteDC(mem_dc);
                ReleaseDC(ptr::null_mut(), screen_dc);
                return Err("CreateDIBSection 失败".into());
            }
            let previous = SelectObject(mem_dc, bitmap);
            Ok(Self {
                screen_dc,
                mem_dc,
                bitmap,
                previous,
                bits: bits.cast(),
                width,
                height,
                origin_x,
                origin_y,
            })
        }
    }

    fn topology(&self) -> DisplayTopology {
        DisplayTopology {
            displays: vec![DisplayDescriptor {
                display_id: 0,
                name: "虚拟桌面（GDI 抓屏）".into(),
                gpu_adapter_name: "GDI + FFmpeg x264".into(),
                is_primary: true,
                is_virtual_idd: false,
                is_seamless_sandbox: false,
                desktop_x: self.origin_x,
                desktop_y: self.origin_y,
                width: self.width as u32,
                height: self.height as u32,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                hdr_enabled: false,
            }],
            privacy_blank_screen: false,
        }
    }

    fn capture(&mut self) -> Result<&[u8], String> {
        let mut ok = unsafe {
            BitBlt(
                self.mem_dc,
                0,
                0,
                self.width,
                self.height,
                self.screen_dc,
                self.origin_x,
                self.origin_y,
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
                        self.mem_dc,
                        0,
                        0,
                        self.width,
                        self.height,
                        self.screen_dc,
                        self.origin_x,
                        self.origin_y,
                        SRCCOPY | CAPTUREBLT,
                    );
                }
            }
        }
        if ok == 0 {
            return Err("BitBlt 失败：当前 Windows 会话无活动桌面（若刚关闭了微软远程桌面 RDP，会话会进入 Disc 状态卸载显示表面；请执行 scripts\\disconnect-rdp-to-console.bat 切回物理控制台）".into());
        }
        let len = self.width as usize * self.height as usize * 4;
        // SAFETY: the DIB section owns `len` bytes that stay mapped until the bitmap is deleted.
        Ok(unsafe { std::slice::from_raw_parts(self.bits, len) })
    }
}

impl Drop for GdiCapture {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.mem_dc, self.previous);
            DeleteObject(self.bitmap);
            DeleteDC(self.mem_dc);
            ReleaseDC(ptr::null_mut(), self.screen_dc);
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
    fn spawn(ffmpeg: PathBuf, width: u32, height: u32, fps: u16, kbps: u32) -> Result<Self, String> {
        let fps = fps.clamp(15, 120);
        let kbps = kbps.clamp(500, 300_000);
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
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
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
