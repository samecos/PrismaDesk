//! Windows host backend.
//!
//! Primary path: DXGI/WGC capture plus NVENC from `prismadesk-host`. When the
//! machine has no usable NVENC (AMD / Intel / virtual GPU) it falls back to per-monitor GDI screen
//! capture (enumerating every physical monitor with its native resolution and real refresh rate)
//! and Media Foundation H.264 / FFmpeg x264 encoding, so any x86-64 Windows machine can still be
//! controlled across all monitors simultaneously.
//!
//! Entry point: `WinBackend::new`, which selects the capture and encoder path once per host
//! session; `WinBackend` then implements [`HostBackend`]. The backend owns thread-affine GPU,
//! GDI, COM and audio objects and must be created and driven on the session media thread.
//! Every display in the topology is addressed by its `display_id` / `track_id`; GDI encoders
//! produce a single H.264 4:2:0 substream 0, while NVENC tracks may emit two Dual-NV12
//! substreams.
//!
//! Diagnostics: `PRISMADESK_DRY_RUN_INPUT` suppresses real input, power, clipboard and audio
//! side effects, and `PRISMADESK_HOST_BACKEND=nvenc | mf | software` forces the encoder path.
//! `PRIVACY_BLANK_ACTIVE` is process-wide so a backend created while privacy blanking is active
//! neither wakes the physical displays nor clears the privacy flag.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::c_void;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use parking_lot::Mutex;
use prismadesk_host::NvEncTuningInfo;
use prismadesk_host::audio_wasapi::{
    AudioCaptureBackend, AudioCaptureConfig, create_best_audio_capturer,
};
use prismadesk_host::capture_dxgi_wgc::{
    CaptureError as DxgiCaptureError, CaptureTarget, CursorShapeCache, FrameCaptureBackend,
    IddOsIdentity, select_authoritative_cursor_updates, windows_dxgi::DxgiWgcCaptureBackend,
};
use prismadesk_host::clipboard_win::WinClipboardManager;
use prismadesk_host::encode_nvenc::{
    ClientCodecCaps, GpuCapabilityProfile, NvencSessionConfig, create_best_encoder,
    probe_nvenc_driver_caps,
};
use prismadesk_host::input_power::{PowerManager, Win32InputInjector};
use prismadesk_host::virtual_display::VirtualDisplayController;
use prismadesk_proto::{
    AudioCodec, AudioPacket, ChromaFormat, ClipboardFormatKind, ClipboardPayload, ColorBitDepth,
    CursorFastUpdate, CursorPixelFormat, CursorShapePayload, DisplayDescriptor,
    DisplayMappingReport, DisplayTopology, EncodeQualityMode, HostPowerCommand, InputEvent,
    VideoCodec, VirtualDisplayCommand,
};
use tracing::{info, warn};
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS, EnumDisplayMonitors,
    EnumDisplaySettingsExW, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::core::BOOL;
use windows::core::{Interface, PCWSTR};

use super::backend::{
    ClientCaps, EncodedFrame, HostBackend, TrackProfile, VideoCaptureError, format_tag,
    replacement_next_frame_id,
};
use super::win_mf::MfEncoder;
use crate::annexb::AccessUnitSplitter;
use crate::decode::find_ffmpeg;

mod keyframe_recovery;
use keyframe_recovery::KeyframeRecovery;
mod nvenc_track;
use nvenc_track::{NvencTrack, UNDECODABLE_H264_420_REASON};
/// Session-facing first-frame fallback error marker and predicate.
#[allow(unused_imports)]
pub use nvenc_track::{TERMINAL_VIDEO_ENCODE_PREFIX, is_terminal_video_error};

/// Tracks whether host physical monitors are currently blanked by Privacy Mode so reconnects
/// never accidentally wake the blanked physical panels.
static PRIVACY_BLANK_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Active screen capture path of a [`WinBackend`].
enum Capture {
    /// DXGI/WGC capture from `prismadesk-host`; used with the NVENC hardware encoder. The
    /// boxed trait object keeps the concrete DXGI backend in production and lets tests inject a
    /// deterministic capture backend.
    Dxgi(Box<dyn FrameCaptureBackend>),
    /// Per-monitor GDI `BitBlt` capture; used with the Media Foundation or FFmpeg encoder.
    Gdi(GdiCapture),
}

/// Per-display encoder kept in the `WinBackend::tracks` map, keyed by `display_id`.
enum Track {
    /// NVENC hardware encoder used with the DXGI capture path, including first-frame fallback
    /// state.
    Nvenc(NvencTrack),
    /// External ffmpeg `libx264` process used when Media Foundation is unavailable.
    Ffmpeg(FfmpegEncoder),
    /// Media Foundation H.264 transform, normally the system software encoder.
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

/// Separates the user's requested quality tier from the tier of the actual encoded bitstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackQualityReport {
    /// Quality tier requested by the controller.
    pub requested: EncodeQualityMode,
    /// Quality tier actually used for the negotiated codec and chroma.
    pub actual: EncodeQualityMode,
    /// Why the actual tier or compatibility codec differs from the original request.
    pub degradation_reason: Option<&'static str>,
}

/// Windows implementation of [`HostBackend`].
///
/// Created once per host session on the session media thread and never shared: it owns
/// thread-affine GPU, GDI, COM and audio objects. Capture and encoding use the DXGI + NVENC
/// path when a hardware encoder is usable, and otherwise fall back to per-monitor GDI capture
/// with Media Foundation or FFmpeg encoding. Input, power, clipboard, audio and
/// virtual-display commands are delegated to the `prismadesk-host` modules.
pub struct WinBackend {
    /// Active capture path, fixed at construction.
    capture: Capture,
    /// GPU capability profile used to negotiate NVENC sessions.
    gpu: GpuCapabilityProfile,
    /// D3D11 device of the DXGI capture backend; only read on the media thread.
    d3d11_device: *mut c_void,
    /// Current display topology; replaced by `apply_virtual_display` and
    /// `apply_physical_topology`.
    topology: DisplayTopology,
    /// Owns IDD virtual displays, privacy blanking and display-mapping reconciliation.
    virtual_display: RefCell<VirtualDisplayController>,
    /// Software encoder selected at construction for the GDI capture path.
    software: SoftwareEncoder,
    /// Encoders by `display_id`, created by `configure_track` and dropped by `close_track`.
    tracks: BTreeMap<u32, Track>,
    /// Newest cursor update per `display_id` received alongside a captured frame.
    latest_cursor: BTreeMap<u32, CursorFastUpdate>,
    /// Last display surface reported as owning the visible desktop cursor.
    last_visible_cursor_surface: Option<u64>,
    /// Per-display keyframe recovery state. A request stays pending until an encoded output
    /// confirms a keyframe, and fallback requests after failed invalidation are rate-limited.
    keyframe_recovery: KeyframeRecovery,
    /// Requested and actual quality tiers by `display_id`, including any degradation reason.
    quality_reports: BTreeMap<u32, TrackQualityReport>,
    /// Actual negotiated profile by `display_id`, updated by `configure_track` and fallbacks.
    profiles: BTreeMap<u32, TrackProfile>,
    /// Last frame id emitted by each GDI software track. `MfEncoder` does not expose its
    /// private counter, so the backend tracks emitted ids to keep replacements continuous.
    gdi_last_frame_ids: BTreeMap<u32, u32>,
    /// Local mouse / keyboard injector shared with the dedicated low-latency input thread.
    input: Arc<Mutex<Win32InputInjector>>,
    /// Local power / SAS command executor, in dry-run mode as set by `PowerManager::new`.
    power: PowerManager,
    /// Local host clipboard bridge shared with the serial input/paste worker.
    clipboard: Arc<Mutex<WinClipboardManager>>,
    /// Per-session bounded deduplication cache for `PasteText`.
    paste_cache: Arc<Mutex<prismadesk_host::clipboard_paste::PasteRequestCache>>,
    /// Monotonic epoch bumped whenever an emergency `ReleaseAllKeys` arrives.
    emergency_release_epoch: Arc<std::sync::atomic::AtomicU64>,
    /// Audio loopback capturer; `None` when disabled or in dry-run mode.
    audio: Option<Box<dyn AudioCaptureBackend>>,
    /// Whether audio capture is enabled for this session.
    audio_enabled: bool,
    /// Token from the newest read-only DXGI observation awaiting confirmation.
    pending_dxgi_observation_id: Option<u64>,
    /// True when `PRISMADESK_DRY_RUN_INPUT` was set; checked before DXGI topology refreshes
    /// after IDD changes so dry-run sessions do not poll the real desktop.
    _dry_run: bool,
    /// Resolved ffmpeg executable path, used only by the FFmpeg software encoder.
    ffmpeg: Option<PathBuf>,
}

// SAFETY: the raw D3D11 pointer and the GDI handles are only touched by the one media thread
// that owns this backend; the backend is created and used there and never moves between threads
// while in use.
unsafe impl Send for WinBackend {}

impl WinBackend {
    /// Creates the Windows backend and selects the capture / encode path.
    ///
    /// `ffmpeg` is the configured ffmpeg path or name and is resolved up front. Diagnostics:
    /// `PRISMADESK_DRY_RUN_INPUT` records input events and disables audio capture, clipboard
    /// writes and power execution, and `PRISMADESK_HOST_BACKEND=nvenc | mf | software` forces a
    /// capture / encoder combination.
    ///
    /// Physical displays are woken from DPMS standby first unless host privacy blanking is
    /// active. The DXGI + NVENC path is tried first (up to three attempts); if it is unavailable
    /// or forced off, per-monitor GDI capture is used with the system Media Foundation encoder,
    /// and with external ffmpeg only when Media Foundation is unavailable.
    ///
    /// # Errors
    ///
    /// Returns an error when no NVENC path is usable and neither Media Foundation nor a found
    /// ffmpeg binary can encode, or when GDI capture cannot open the desktop or find any
    /// display to capture.
    pub fn new(ffmpeg: &str) -> Result<Self, String> {
        let ffmpeg = find_ffmpeg(ffmpeg);
        // Diagnostics / testing: record input events instead of injecting them; force a capture /
        // encoder combination with PRISMADESK_HOST_BACKEND=nvenc | mf | software.
        let dry_run = std::env::var_os("PRISMADESK_DRY_RUN_INPUT").is_some();
        let mode = std::env::var("PRISMADESK_HOST_BACKEND")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let mut did_console_handoff = false;
        if mode != "software"
            && (prismadesk_host::needs_console_handoff()
                || prismadesk_host::has_other_active_sessions())
        {
            match prismadesk_host::handoff_current_session_to_console() {
                Ok(switched) => {
                    did_console_handoff = switched;
                }
                Err(handoff_err) => {
                    return Err(handoff_err);
                }
            }
        }
        if let Some(guidance) = rdp_session_entry_rejection(
            &mode,
            prismadesk_host::capture_dxgi_wgc::is_remote_desktop_session(),
        ) {
            return Err(guidance.to_string());
        }
        let mut input = Win32InputInjector::new().with_dry_run(dry_run);
        let power = PowerManager::new(dry_run);

        if !dry_run {
            let _ = prismadesk_host::virtual_display::purge_orphan_idd_displays(
                prismadesk_host::virtual_display::DEFAULT_IDD_PIPE_PATH,
                true,
            );
        }
        if !PRIVACY_BLANK_ACTIVE.load(Ordering::Acquire) {
            wake_local_displays();
        }
        let nvenc_attempts = if did_console_handoff { 12 } else { 3 };
        if mode != "mf"
            && mode != "software"
            && let Some(hardware) =
                try_nvenc_path_with_wake_retry(nvenc_attempts, did_console_handoff)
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
                virtual_display: RefCell::new(virtual_display),
                software: SoftwareEncoder::Mf,
                tracks: BTreeMap::new(),
                latest_cursor: BTreeMap::new(),
                last_visible_cursor_surface: None,
                keyframe_recovery: KeyframeRecovery::new(),
                quality_reports: BTreeMap::new(),
                profiles: BTreeMap::new(),
                gdi_last_frame_ids: BTreeMap::new(),
                input: Arc::new(parking_lot::Mutex::new(input)),
                power,
                clipboard: Arc::new(Mutex::new(WinClipboardManager::new().with_dry_run(dry_run))),
                paste_cache: Arc::new(Mutex::new(
                    prismadesk_host::clipboard_paste::PasteRequestCache::new(),
                )),
                emergency_release_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                audio: (!dry_run)
                    .then(|| create_best_audio_capturer(AudioCaptureConfig::default())),
                audio_enabled: !dry_run,
                pending_dxgi_observation_id: None,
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
        let gdi = match GdiCapture::new(adapter_name) {
            Ok(gdi) => gdi,
            Err(err) if did_console_handoff => {
                return Err(format!(
                    "已自动断开 RDP 切回物理控制台，但本机物理显卡未检测到可用显示器输出（若主机未插物理显示器，请接入 HDMI 欺骗器或启用 PrismaDesk IDD 虚拟显示器驱动）：{err}"
                ));
            }
            Err(err) => return Err(err),
        };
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
            virtual_display: RefCell::new(virtual_display),
            software,
            tracks: BTreeMap::new(),
            latest_cursor: BTreeMap::new(),
            last_visible_cursor_surface: None,
            keyframe_recovery: KeyframeRecovery::new(),
            quality_reports: BTreeMap::new(),
            profiles: BTreeMap::new(),
            gdi_last_frame_ids: BTreeMap::new(),
            input: Arc::new(parking_lot::Mutex::new(input)),
            power,
            clipboard: Arc::new(Mutex::new(WinClipboardManager::new().with_dry_run(dry_run))),
            paste_cache: Arc::new(Mutex::new(
                prismadesk_host::clipboard_paste::PasteRequestCache::new(),
            )),
            emergency_release_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            audio: (!dry_run).then(|| create_best_audio_capturer(AudioCaptureConfig::default())),
            audio_enabled: !dry_run,
            pending_dxgi_observation_id: None,
            _dry_run: dry_run,
            ffmpeg,
        })
    }

    /// Returns the requested and actual quality tiers most recently applied to `display_id`.
    ///
    /// The requested tier always keeps the controller's original request; every difference from
    /// the actual tier or codec/chroma carries a degradation reason.
    #[allow(dead_code)]
    pub fn quality_report(&self, display_id: u32) -> Option<TrackQualityReport> {
        self.quality_reports.get(&display_id).copied()
    }

    /// Returns the actual profile most recently applied to `display_id`, if its track exists.
    #[allow(dead_code)]
    pub fn track_profile(&self, display_id: u32) -> Option<TrackProfile> {
        self.profiles.get(&display_id).copied()
    }

    /// Takes the profile that must be re-announced via `ConfigureVideoTrack` after the track
    /// switched to H.264 4:2:0 on its first-frame failure.
    ///
    /// Returns `Some` exactly once per successful first-frame fallback. The session layer calls
    /// this after `capture_and_encode` succeeds and sends `ConfigureVideoTrack` with the returned
    /// profile so the peer learns the actual codec, chroma and quality tier.
    pub fn take_profile_update(&mut self, display_id: u32) -> Option<TrackProfile> {
        match self.tracks.get_mut(&display_id) {
            Some(Track::Nvenc(track)) => track.take_profile_update(),
            _ => None,
        }
    }

    /// Stores a quality report and makes every tier downgrade visible in the host log.
    fn record_quality_report(&mut self, display_id: u32, report: TrackQualityReport) {
        if report.actual != report.requested {
            warn!(
                display_id,
                requested_quality = ?report.requested,
                actual_quality = ?report.actual,
                reason = report.degradation_reason,
                "video quality request degraded"
            );
        }
        self.quality_reports.insert(display_id, report);
    }

    /// Looks up the descriptor of `display_id` in the current topology.
    ///
    /// # Errors
    ///
    /// Returns an error when no display with that id exists.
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
///
/// Requests display and system availability from the calling thread via
/// `SetThreadExecutionState` and injects a zero-delta mouse move. Returns without touching
/// power state while `PRIVACY_BLANK_ACTIVE` is set, so reconnecting never wakes displays that
/// a privacy curtain has blanked.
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
    // SAFETY: both functions are plain Win32 calls with no pointers or handle ownership; the
    // declared signatures match the platform ABI and the flags are valid execution-state bits.
    unsafe {
        let _ = SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
        mouse_event(MOUSEEVENTF_MOVE, 0, 0, 0, 0);
    }
}

/// Tries the DXGI + NVENC path up to `max_attempts` times, sleeping 250 ms between attempts.
///
/// The retry gives a display adapter woken from standby (or freshly handed off from an RDP
/// session via `tscon /dest:console`) time to bring up WDDM outputs, DXGI capture and an NVENC
/// session; returns the first success, or `None` once all attempts have failed.
fn try_nvenc_path_with_wake_retry(
    max_attempts: usize,
    rewake_each_retry: bool,
) -> Option<(
    DxgiWgcCaptureBackend,
    GpuCapabilityProfile,
    *mut c_void,
    DisplayTopology,
)> {
    let attempts = max_attempts.max(1);
    for attempt in 0..attempts {
        if attempt > 0 && rewake_each_retry && !PRIVACY_BLANK_ACTIVE.load(Ordering::Acquire) {
            wake_local_displays();
        }
        if let Some(found) = try_nvenc_path() {
            return Some(found);
        }
        if attempt + 1 < attempts {
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    None
}

/// Opens the DXGI capture backend and proves that NVENC really encodes on this GPU. Returns
/// `None` when either step fails, in which case the caller falls back to the software path.
///
/// The GPU is described by the adapter name of the first display that mentions NVIDIA
/// (falling back to the first display), enriched with probed NVENC driver capabilities. A
/// trial `VisualLossless444` session is negotiated at the primary display size, 60 fps and
/// 20_000 kbit/s, and the path is only accepted when the created encoder reports hardware.
fn try_nvenc_path() -> Option<(
    DxgiWgcCaptureBackend,
    GpuCapabilityProfile,
    *mut c_void,
    DisplayTopology,
)> {
    let mut dxgi = match DxgiWgcCaptureBackend::new(0) {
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
    let any_duplicable = topology.displays.iter().any(|display| {
        dxgi.reconfigure_target(CaptureTarget::DesktopDisplay {
            display_id: display.display_id,
        })
        .is_ok()
    });
    if !any_duplicable {
        warn!(
            displays = topology.displays.len(),
            "DXGI enumerated displays, but none supports DuplicateOutput"
        );
        return None;
    }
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

/// Returns the quality tier that the desktop host actually applies to a codec/chroma pair.
///
/// Visual-lossless 4:4:4 requires one of the two 4:4:4 reconstruction paths. Every single-stream
/// 4:2:0 encode is reported as adaptive lossy, regardless of which codec carries it.
fn actual_quality_mode(
    codec: VideoCodec,
    chroma: ChromaFormat,
    requested: EncodeQualityMode,
) -> EncodeQualityMode {
    match requested {
        EncodeQualityMode::AdaptiveWan => EncodeQualityMode::AdaptiveWan,
        EncodeQualityMode::VisualLossless444 => match chroma {
            ChromaFormat::Yuv444Native | ChromaFormat::Yuv444DualNv12 => {
                EncodeQualityMode::VisualLossless444
            }
            _ => EncodeQualityMode::AdaptiveWan,
        },
        EncodeQualityMode::HardwareLossless => match (codec, chroma) {
            (VideoCodec::Hevc, ChromaFormat::Yuv444Native) => EncodeQualityMode::HardwareLossless,
            (_, ChromaFormat::Yuv444Native | ChromaFormat::Yuv444DualNv12) => {
                EncodeQualityMode::VisualLossless444
            }
            _ => EncodeQualityMode::AdaptiveWan,
        },
    }
}

/// Builds the persisted per-track report without losing the original user request.
fn track_quality_report(
    requested: EncodeQualityMode,
    codec: VideoCodec,
    chroma: ChromaFormat,
    negotiated_reason: Option<&'static str>,
) -> TrackQualityReport {
    let actual = actual_quality_mode(codec, chroma, requested);
    let degradation_reason = negotiated_reason.or((actual != requested).then_some(
        "requested quality tier is unavailable for the actual codec/chroma; using a lower lossy tier",
    ));
    TrackQualityReport {
        requested,
        actual,
        degradation_reason,
    }
}

/// Applies the desktop host's actual-tier rule before the configuration reaches the encoder.
fn normalize_actual_quality(mut cfg: NvencSessionConfig) -> NvencSessionConfig {
    let report = track_quality_report(
        cfg.requested_quality_mode,
        cfg.codec,
        cfg.chroma,
        cfg.degradation_reason,
    );
    cfg.quality_mode = report.actual;
    cfg.degradation_reason = report.degradation_reason;
    cfg
}

/// Builds the announced track profile from the configuration an encoder actually applies.
fn track_profile_from_config(cfg: &NvencSessionConfig) -> TrackProfile {
    let report = track_quality_report(
        cfg.requested_quality_mode,
        cfg.codec,
        cfg.chroma,
        cfg.degradation_reason,
    );
    TrackProfile {
        codec: cfg.codec,
        chroma: cfg.chroma,
        bit_depth: cfg.bit_depth,
        quality_mode: report.actual,
        width: cfg.width,
        height: cfg.height,
        target_fps: cfg.target_fps,
        max_bitrate_kbps: cfg.max_bitrate_kbps,
        intra_refresh: cfg.intra_refresh,
    }
}

/// Preserves DXGI retry backoff as a typed non-attempt instead of flattening it to text.
fn video_capture_error_from_dxgi(error: DxgiCaptureError) -> VideoCaptureError {
    match error {
        DxgiCaptureError::RetryDeferred { reason } => {
            VideoCaptureError::RetryDeferred(format!("capture retry deferred: {reason}"))
        }
        other => VideoCaptureError::Failed(format!("capture: {other}")),
    }
}

/// Returns whether the client can decode `codec` in single-stream 4:2:0.
///
/// Legacy clients infer HEVC/AV1 4:2:0 from the native 4:4:4 bits; clients that advertise
/// per-codec 4:2:0 capabilities use those bits only.
fn client_decodes_420(caps: &ClientCaps, codec: VideoCodec) -> bool {
    match caps.supports_420 {
        Some(declared) => match codec {
            VideoCodec::H264 => declared.h264,
            VideoCodec::Hevc => declared.hevc,
            VideoCodec::Av1 => declared.av1,
        },
        None => match codec {
            VideoCodec::H264 => true,
            VideoCodec::Hevc => caps.supports_hevc_444_hw,
            VideoCodec::Av1 => caps.supports_av1_444_hw,
        },
    }
}

/// Rejects a negotiated configuration whose only output would be H.264 4:2:0 for a client
/// that explicitly declared H.264 4:2:0 undecodable because no common 4:2:0 codec exists.
fn reject_undecodable_h264_420(cfg: &NvencSessionConfig) -> Result<(), String> {
    if cfg.is_known_undecodable() {
        return Err(UNDECODABLE_H264_420_REASON.to_string());
    }
    Ok(())
}

/// Guards the negotiated codec/chroma pair against the client's explicit decode capabilities.
///
/// For legacy clients (no V2 4:2:0 advertisement), native HEVC/AV1 support also covers that
/// codec's 4:2:0 form and the Dual-NV12 shader proves only H.264 substream decoding. Clients with
/// per-codec 4:2:0 capabilities are checked against those bits and fall back only to a codec
/// they declared decodable, using the same preference order as negotiation. Unsupported input
/// still terminates at H.264 4:2:0 (`chroma_format_idc = 1`, dual-NV12 disabled) with a reason.
fn baseline_codec(cfg: NvencSessionConfig, caps: &ClientCaps) -> NvencSessionConfig {
    let mut cfg = normalize_actual_quality(cfg);
    let can_decode = match (cfg.codec, cfg.chroma) {
        (VideoCodec::H264, ChromaFormat::Yuv420) => client_decodes_420(caps, VideoCodec::H264),
        (VideoCodec::Hevc, ChromaFormat::Yuv420) => client_decodes_420(caps, VideoCodec::Hevc),
        (VideoCodec::Av1, ChromaFormat::Yuv420) => client_decodes_420(caps, VideoCodec::Av1),
        (VideoCodec::Hevc, ChromaFormat::Yuv444Native) => caps.supports_hevc_444_hw,
        (VideoCodec::Av1, ChromaFormat::Yuv444Native) => caps.supports_av1_444_hw,
        (
            codec @ (VideoCodec::H264 | VideoCodec::Hevc | VideoCodec::Av1),
            ChromaFormat::Yuv444DualNv12,
        ) => caps.supports_dual_nv12_shader && client_decodes_420(caps, codec),
        _ => false,
    };
    if can_decode {
        return cfg;
    }

    let use_dual = caps.supports_dual_nv12_shader && cfg.chroma == ChromaFormat::Yuv444DualNv12;
    if caps.supports_420.is_none() {
        // A shader bit alone proves only the H.264 Dual-NV12 path. Never use it to infer AV1/HEVC.
        let reason = if use_dual {
            "client cannot decode the negotiated codec; using H.264 Dual-NV12"
        } else {
            "client cannot decode the negotiated codec/chroma; using H.264 4:2:0"
        };
        warn!(negotiated = ?cfg.codec, chroma = ?cfg.chroma, reason, "using baseline video compatibility profile");
        cfg.codec = VideoCodec::H264;
        cfg.chroma = if use_dual {
            ChromaFormat::Yuv444DualNv12
        } else {
            ChromaFormat::Yuv420
        };
        cfg.bit_depth = ColorBitDepth::Bit8Sdr;
        cfg.quality_mode = actual_quality_mode(cfg.codec, cfg.chroma, cfg.requested_quality_mode);
        cfg.degradation_reason = Some(reason);
        cfg.tuning_info = NvEncTuningInfo::UltraLowLatency;
        cfg.const_qp = None;
        cfg.chroma_format_idc = 1;
        cfg.dual_nv12_mode = use_dual;
        return cfg;
    }

    // Preserve the negotiator's explicit empty-intersection H.264 4:2:0 result and its reason.
    if cfg.codec == VideoCodec::H264 && cfg.chroma == ChromaFormat::Yuv420 {
        if cfg.degradation_reason.is_none() {
            cfg.degradation_reason = Some(
                "client 4:2:0 decode capabilities match no host-encodable codec; using H.264 4:2:0",
            );
            warn!(negotiated = ?cfg.codec, chroma = ?cfg.chroma, "using baseline video compatibility profile");
        }
        return cfg;
    }

    // Fall back only to a codec the client declared decodable, following negotiate's preference:
    // Dual-NV12 substreams H.264 -> HEVC -> AV1; single-stream 4:2:0 AV1 -> HEVC -> H.264 for
    // AdaptiveWan and HEVC -> H.264 -> AV1 otherwise.
    let dual_preference = [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1];
    let single_preference: &[VideoCodec] = match cfg.requested_quality_mode {
        EncodeQualityMode::AdaptiveWan => &[VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264],
        EncodeQualityMode::VisualLossless444 | EncodeQualityMode::HardwareLossless => {
            &[VideoCodec::Hevc, VideoCodec::H264, VideoCodec::Av1]
        }
    };
    let preference: &[VideoCodec] = if use_dual {
        &dual_preference
    } else {
        single_preference
    };
    let Some(codec) = preference
        .iter()
        .copied()
        .find(|&codec| client_decodes_420(caps, codec))
    else {
        // No client-decodable 4:2:0 codec remains: keep the terminal H.264 4:2:0 output with an
        // explicit reason instead of inventing a stream the client cannot decode.
        let reason =
            "client 4:2:0 decode capabilities match no host-encodable codec; using H.264 4:2:0";
        warn!(negotiated = ?cfg.codec, chroma = ?cfg.chroma, reason, "using baseline video compatibility profile");
        cfg.codec = VideoCodec::H264;
        cfg.chroma = ChromaFormat::Yuv420;
        cfg.bit_depth = ColorBitDepth::Bit8Sdr;
        cfg.quality_mode = actual_quality_mode(cfg.codec, cfg.chroma, cfg.requested_quality_mode);
        cfg.degradation_reason = Some(reason);
        cfg.tuning_info = NvEncTuningInfo::UltraLowLatency;
        cfg.const_qp = None;
        cfg.chroma_format_idc = 1;
        cfg.dual_nv12_mode = false;
        return cfg;
    };
    let reason = if use_dual {
        "client cannot decode the negotiated codec; using a decodable Dual-NV12 codec"
    } else {
        "client cannot decode the negotiated codec/chroma; using a decodable 4:2:0 codec"
    };
    warn!(negotiated = ?cfg.codec, chroma = ?cfg.chroma, codec = ?codec, reason, "using baseline video compatibility profile");
    cfg.codec = codec;
    cfg.chroma = if use_dual {
        ChromaFormat::Yuv444DualNv12
    } else {
        ChromaFormat::Yuv420
    };
    cfg.bit_depth = ColorBitDepth::Bit8Sdr;
    cfg.quality_mode = actual_quality_mode(cfg.codec, cfg.chroma, cfg.requested_quality_mode);
    cfg.degradation_reason = Some(reason);
    cfg.tuning_info = NvEncTuningInfo::UltraLowLatency;
    cfg.const_qp = None;
    cfg.chroma_format_idc = 1;
    cfg.dual_nv12_mode = use_dual;
    cfg
}

/// Common keyframe submission boundary for the two GDI software encoders.
trait SoftwareEncode {
    /// Submits one keyframe request, restarting the encoder only when its native force operation
    /// is unavailable.
    fn submit_keyframe(&mut self) -> Result<(), String>;

    /// Feeds one frame and drains every output that is ready.
    fn encode(&mut self, pixels: &[u8]) -> Result<Vec<EncodedFrame>, String>;
}

impl SoftwareEncode for MfEncoder {
    fn submit_keyframe(&mut self) -> Result<(), String> {
        // Rebuilding the transform would cost its whole look-ahead again.
        if let Err(err) = self.force_keyframe() {
            warn!("encoder cannot force a keyframe ({err}); restarting it");
            self.restart()?;
        }
        Ok(())
    }

    fn encode(&mut self, pixels: &[u8]) -> Result<Vec<EncodedFrame>, String> {
        MfEncoder::encode(self, pixels)
    }
}

impl SoftwareEncode for FfmpegEncoder {
    fn submit_keyframe(&mut self) -> Result<(), String> {
        self.restart()
    }

    fn encode(&mut self, pixels: &[u8]) -> Result<Vec<EncodedFrame>, String> {
        FfmpegEncoder::encode(self, pixels)
    }
}

/// Submits a pending keyframe at most once, then keeps feeding input until its IDR is drained.
fn encode_software<E: SoftwareEncode>(
    recovery: &mut KeyframeRecovery,
    display_id: u32,
    encoder: &mut E,
    pixels: &[u8],
) -> Result<Vec<EncodedFrame>, String> {
    if recovery.needs_submission(display_id) {
        encoder.submit_keyframe()?;
        recovery.force_submitted(display_id);
    }
    let frames = match encoder.encode(pixels) {
        Ok(frames) => frames,
        Err(err) => {
            recovery.encode_failed(display_id);
            return Err(err);
        }
    };
    if recovery.pending(display_id)
        && keyframe_recovery::outputs_confirm_keyframe(frames.iter().map(|frame| frame.is_keyframe))
    {
        recovery.keyframe_confirmed(display_id);
    }
    Ok(frames)
}

/// Overlays the latest hotplug-observed physical descriptors onto a command result.
///
/// Commands that do not re-read the OS (such as privacy mode changes) build their returned
/// topology from the virtual-display controller, whose physical descriptors may predate a
/// physical hotplug. Physical descriptors are taken from `latest_topology` while virtual outputs
/// and the privacy flag come from `command_topology`. Virtual outputs are never added, removed or
/// reordered by this helper.
fn overlay_latest_physical_displays(
    latest_topology: &DisplayTopology,
    mut command_topology: DisplayTopology,
) -> DisplayTopology {
    let virtual_by_id: BTreeMap<u32, DisplayDescriptor> = command_topology
        .displays
        .iter()
        .filter(|display| display.is_virtual_idd)
        .map(|display| (display.display_id, display.clone()))
        .collect();
    let mut displays = Vec::with_capacity(latest_topology.displays.len() + virtual_by_id.len());
    let mut seen_virtual = BTreeSet::new();
    for existing in &latest_topology.displays {
        if existing.is_virtual_idd {
            if let Some(updated) = virtual_by_id.get(&existing.display_id) {
                displays.push(updated.clone());
                seen_virtual.insert(existing.display_id);
            }
        } else {
            displays.push(existing.clone());
        }
    }
    for (display_id, updated) in virtual_by_id {
        if !seen_virtual.contains(&display_id) {
            displays.push(updated);
        }
    }
    command_topology.displays = displays;
    command_topology
}

/// Returns whether the name has the stable Win32 monitor device form `\\.\DISPLAYn`.
fn is_stable_gdi_device_name(device_name: &str) -> bool {
    let bytes = device_name.as_bytes();
    bytes.len() > 4 && bytes.starts_with(b"\\\\.\\")
}

/// Positively verifies that a GDI resize target is a physical output before any mode change.
///
/// This is the host's own identity gate for the `ChangeDisplaySettingsExW` path, which bypasses
/// the IDD driver's lease authorization. It does not mean the driver lease itself is weaker: IDD
/// outputs remain protected by their lease on the IDD path and are rejected here because this
/// path verifies no driver lease. Any output without positive physical identity proof is refused.
fn check_gdi_resize_physical_identity<F>(
    topology: &DisplayTopology,
    display_id: u32,
    classify: F,
) -> Result<(), String>
where
    F: FnOnce(&str) -> prismadesk_host::capture_dxgi_wgc::windows_dxgi::GdiDisplayIdentity,
{
    let Some(display) = topology
        .displays
        .iter()
        .find(|display| display.display_id == display_id)
    else {
        return Err(format!(
            "GDI resize target {display_id} is absent from the current topology"
        ));
    };
    if display.is_virtual_idd {
        return Err(format!(
            "GDI capture has no verified IDD driver identity; virtual-display resize of display {display_id} is forbidden"
        ));
    }
    if !is_stable_gdi_device_name(&display.name) {
        return Err(format!(
            "GDI resize target {display_id} ({:?}) does not carry a stable Win32 device name; refusing physical mode change",
            display.name
        ));
    }
    let identity = classify(&display.name);
    if !identity.is_physical() {
        return Err(format!(
            "GDI resize target {display_id} ({}) could not be positively identified as a physical output: {}",
            display.name,
            identity.detail()
        ));
    }
    Ok(())
}

/// Copies non-OS flags (`privacy_blank_screen` and `is_seamless_sandbox`) from `provisional`
/// into `actual`.
fn carry_forward_non_os_display_flags(actual: &mut DisplayTopology, provisional: &DisplayTopology) {
    actual.privacy_blank_screen = provisional.privacy_blank_screen;
    for display in &mut actual.displays {
        if provisional.displays.iter().any(|previous| {
            previous.display_id == display.display_id && previous.is_seamless_sandbox
        }) {
            display.is_seamless_sandbox = true;
        }
    }
}

/// Returns whether two already-normalized snapshots describe the same public OS display
/// generation, independent of DXGI output enumeration order.
fn same_display_generation(left: &DisplayTopology, right: &DisplayTopology) -> bool {
    if left.displays.len() != right.displays.len() {
        return false;
    }
    let mut left_displays: Vec<&DisplayDescriptor> = left.displays.iter().collect();
    let mut right_displays: Vec<&DisplayDescriptor> = right.displays.iter().collect();
    left_displays.sort_by_key(|display| display.display_id);
    right_displays.sort_by_key(|display| display.display_id);
    left_displays == right_displays
}

/// Returns whether every expected IDD output id has appeared in `actual`.
fn all_idd_identities_present(actual: &DisplayTopology, identities: &[IddOsIdentity]) -> bool {
    identities.iter().all(|identity| {
        actual
            .displays
            .iter()
            .any(|display| display.is_virtual_idd && display.display_id == identity.display_id)
    })
}

/// Binds and commits a refreshed DXGI/IDD topology from one immutable capture identity snapshot.
///
/// Carries the non-OS flags forward from the provisional command topology, asks the capture
/// backend to bind every pending target in one batch, verifies the same public generation (up to
/// three clean rebinds if OS PnP arrives mid-batch), then revalidates the mapping report and runs
/// one final backend binding verification before commit. Degraded mode mismatches (such as DPI
/// or refresh rate differing from the client's request) are accepted because only the refreshed
/// OS snapshot is compared against itself.
fn bind_refreshed_dxgi_displays(
    capture: &mut dyn FrameCaptureBackend,
    virtual_display: &mut VirtualDisplayController,
    provisional: &DisplayTopology,
    actual: DisplayTopology,
    os_complete: bool,
    identities: &[IddOsIdentity],
) -> Result<DisplayTopology, String> {
    const MAX_GENERATION_REBIND_ATTEMPTS: usize = 3;
    let mut current_actual = actual;
    let mut current_complete = os_complete;
    carry_forward_non_os_display_flags(&mut current_actual, provisional);

    for attempt in 0..MAX_GENERATION_REBIND_ATTEMPTS {
        let targets = virtual_display.pending_capture_validation_display_ids(&current_actual);
        let batch_binding = capture.bind_desktop_displays_batch(&targets);
        let final_refresh =
            match capture.refresh_display_topology_with_idd_identities_complete(identities) {
                Ok(refresh) => refresh,
                Err(error) => {
                    let _ = virtual_display.take_display_mapping_report();
                    return Err(format!("DXGI final topology verification failed: {error}"));
                }
            };
        let mut final_actual = final_refresh.topology;
        carry_forward_non_os_display_flags(&mut final_actual, provisional);

        let generation_stable = same_display_generation(&current_actual, &final_actual)
            && !(current_complete && !final_refresh.complete);
        if !generation_stable {
            if attempt + 1 < MAX_GENERATION_REBIND_ATTEMPTS {
                warn!(
                    attempt = attempt + 1,
                    before_displays = current_actual.displays.len(),
                    after_displays = final_actual.displays.len(),
                    "DXGI topology generation shifted during batch capture binding; rebinding against newest snapshot"
                );
                current_actual = final_actual;
                current_complete = final_refresh.complete;
                #[cfg(not(test))]
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            let _ = virtual_display.take_display_mapping_report();
            return Err("DXGI topology generation changed during batch capture binding".into());
        }

        let mut capture_confirmed_ids = BTreeSet::new();
        let validated = virtual_display
            .try_revalidate_pending_display_mapping_with_capture(&final_actual, |display_id| {
                let result = batch_binding.result_for(display_id);
                if result.is_ok() {
                    capture_confirmed_ids.insert(display_id);
                }
                result
            })
            .map_err(|err| err.to_string())?;
        let confirmed_binding = batch_binding.confirmed_subset(&capture_confirmed_ids);
        if let Err(error) = capture.verify_desktop_display_bindings(&confirmed_binding) {
            let _ = virtual_display.take_display_mapping_report();
            return Err(format!(
                "DXGI final capture binding verification failed: {error}"
            ));
        }
        virtual_display.commit_display_topology_with_observed_and_completeness(
            &final_actual,
            validated.clone(),
            current_complete,
        );
        return Ok(validated);
    }
    let _ = virtual_display.take_display_mapping_report();
    Err("DXGI topology generation changed during batch capture binding".into())
}

/// GDI enumeration ordinals are not IDD ownership identities. Fail closed before any driver call.
fn check_gdi_virtual_display_permission(
    topology: &DisplayTopology,
    command: &VirtualDisplayCommand,
) -> Result<(), String> {
    let reject = || {
        Err("GDI capture has no verified IDD driver identity; virtual-display create/remove/match is forbidden".to_string())
    };
    match command {
        VirtualDisplayCommand::CreateMonitor { .. }
        | VirtualDisplayCommand::RemoveMonitor { .. }
        | VirtualDisplayCommand::MatchClientDisplays { .. }
        | VirtualDisplayCommand::ReconcileClientDisplays { .. } => reject(),
        VirtualDisplayCommand::ResizeMonitor { display_id, .. }
            if topology
                .displays
                .iter()
                .any(|display| display.display_id == *display_id && display.is_virtual_idd) =>
        {
            reject()
        }
        _ => Ok(()),
    }
}

/// Runs the real GDI surface creation and BitBlt probe in a testable fixed order.
fn verify_gdi_capture_with<T, F, C>(
    context: &mut T,
    ensure_surface: F,
    capture: C,
) -> Result<(), String>
where
    F: FnOnce(&mut T) -> Result<(), String>,
    C: FnOnce(&mut T) -> Result<(), String>,
{
    ensure_surface(context)?;
    capture(context)
}

fn verify_gdi_display(gdi: &mut GdiCapture, display: &DisplayDescriptor) -> Result<(), String> {
    #[cfg(test)]
    if let Some(result) = &gdi.capture_verification {
        return result.clone();
    }
    verify_gdi_capture_with(
        gdi,
        |gdi| {
            gdi.ensure_surface(
                display.display_id,
                display.desktop_x,
                display.desktop_y,
                display.width as i32,
                display.height as i32,
            )
        },
        |gdi| gdi.capture_display(display.display_id).map(|_| ()),
    )
}

/// Only OS device names, not generated ordinal labels, are stable enough for GDI matching.
fn gdi_observation_has_stable_identities(topology: &DisplayTopology) -> bool {
    let names: BTreeSet<&str> = topology
        .displays
        .iter()
        .map(|display| display.name.as_str())
        .collect();
    names.len() == topology.displays.len()
        && topology.displays.iter().all(|display| {
            let bytes = display.name.as_bytes();
            bytes.starts_with(&[b'\\', b'\\']) && bytes.get(2) == Some(&b'.')
        })
}

/// Requires a stable-name edge for every expected physical GDI output; display-id-only matches
/// are invalid. Expected outputs already identified as indirect/virtual are skipped because an
/// unrelated indirect output must not reject a physical ResizeMonitor.
fn gdi_observation_matches_expected_identities(
    expected: &DisplayTopology,
    actual: &DisplayTopology,
) -> bool {
    expected
        .displays
        .iter()
        .filter(|expected| !expected.is_virtual_idd)
        .all(|expected| {
            actual.displays.iter().any(|actual| {
                !actual.is_virtual_idd && !expected.name.is_empty() && actual.name == expected.name
            })
        })
}

impl HostBackend for WinBackend {
    /// Only DXGI has verified IDD identities; GDI must not attract Reconcile requests.
    fn supports_display_reconciliation(&self) -> bool {
        matches!(self.capture, Capture::Dxgi(_))
    }

    /// Returns the backend name shown on the connecting side.
    ///
    /// The NVENC path includes the GPU adapter name; the GDI path names the selected
    /// software encoder.
    fn name(&self) -> String {
        match self.capture {
            Capture::Dxgi(_) => format!("{} (NVENC 硬件编码)", self.gpu.adapter_name),
            Capture::Gdi(_) => match self.software {
                SoftwareEncoder::Mf => "GDI 抓屏 + Media Foundation H.264 编码".into(),
                SoftwareEncoder::Ffmpeg => "GDI 抓屏 + FFmpeg x264 软件编码".into(),
            },
        }
    }

    /// Returns a clone of the current display topology.
    ///
    /// Physical descriptors come from the hotplug-updated cached topology, while the privacy
    /// flag is read from the virtual-display controller so asynchronous privacy observations are
    /// still reflected without making the controller reconcile physical hotplug state.
    fn topology(&self) -> DisplayTopology {
        let mut topology = self.topology.clone();
        topology.privacy_blank_screen = self
            .virtual_display
            .borrow()
            .topology()
            .privacy_blank_screen;
        topology
    }

    /// Re-enumerates physical displays for hotplug polling without committing a session topology.
    ///
    /// Dry-run sessions keep their cached topology so diagnostics never touch the real desktop.
    /// The DXGI path calls [`FrameCaptureBackend::refresh_physical_display_topology`]: a complete
    /// snapshot prunes stale output bindings and installs fresh display identity / rectangle
    /// lookup tables so newly attached outputs become capturable, while an incomplete snapshot
    /// leaves those tables and bindings untouched and is reported here as a read failure so the
    /// session clears its debounce candidate. The GDI path re-enumerates the monitors without
    /// modifying its cached list or surfaces; API or callback failures are read failures, while a
    /// successful empty enumeration remains a genuine empty topology.
    fn enumerate_physical_topology(&mut self) -> Result<DisplayTopology, String> {
        if self._dry_run {
            return Ok(self.topology());
        }
        match &mut self.capture {
            Capture::Dxgi(dxgi) => {
                let observation = dxgi
                    .observe_physical_display_topology()
                    .map_err(|err| err.to_string())?;
                if !observation.complete {
                    return Err(
                        "incomplete physical display topology snapshot; keeping previous topology"
                            .into(),
                    );
                }
                self.pending_dxgi_observation_id = Some(observation.observation_id);
                Ok(observation.topology)
            }
            Capture::Gdi(gdi) => gdi.observe_displays(),
        }
    }

    /// Commits a confirmed topology update from polling without modifying IDD ownership lifecycle.
    fn apply_physical_topology(&mut self, topology: DisplayTopology) {
        let previous_physical_ids: BTreeSet<u32> = self
            .topology
            .displays
            .iter()
            .filter(|display| !display.is_virtual_idd)
            .map(|display| display.display_id)
            .collect();
        let next_physical_ids: BTreeSet<u32> = topology
            .displays
            .iter()
            .filter(|display| !display.is_virtual_idd)
            .map(|display| display.display_id)
            .collect();
        let removed_displays: Vec<u32> = previous_physical_ids
            .difference(&next_physical_ids)
            .copied()
            .collect();
        for display_id in removed_displays {
            self.latest_cursor.remove(&display_id);
        }
        match &mut self.capture {
            Capture::Dxgi(dxgi) => {
                if !self._dry_run {
                    let committed = self
                        .pending_dxgi_observation_id
                        .take()
                        .is_some_and(|obs_id| {
                            dxgi.commit_physical_display_observation(obs_id).is_ok()
                        });
                    if !committed {
                        match dxgi.refresh_physical_display_topology() {
                            Ok(refresh) if refresh.complete => {}
                            Ok(_) => warn!(
                                "incomplete DXGI topology snapshot after physical topology change; keeping existing capture bindings"
                            ),
                            Err(error) => warn!(
                                %error,
                                "failed to refresh DXGI capture bindings after physical topology change"
                            ),
                        }
                    }
                }
            }
            Capture::Gdi(gdi) => gdi.apply_physical_topology(&topology),
        }
        self.virtual_display
            .get_mut()
            .commit_physical_display_topology(topology.clone());
        self.topology = topology;
        self.input
            .lock()
            .mapper_mut()
            .update_from_topology(&self.topology);
    }

    /// Creates or reconfigures the encoder for `display_id`.
    ///
    /// `target_fps` is clamped to `15..=360` and `max_bitrate_kbps` to `1_000..=500_000`. On the
    /// DXGI path the negotiated NVENC configuration passes through [`baseline_codec`] and is
    /// applied to the existing encoder when one exists, otherwise a new hardware encoder is
    /// created and must report itself as hardware. On the GDI path the surface is resized if
    /// needed and a fresh Media Foundation or FFmpeg encoder is started for the display (its
    /// first frame is an IDR), replacing any previous encoder.
    ///
    /// # Errors
    ///
    /// Returns an error when `display_id` is unknown, when the negotiated stream is H.264 4:2:0
    /// for a client that declared H.264 4:2:0 undecodable, when the hardware encoder cannot be
    /// created or reconfigured, when Media Foundation rejects the stream parameters, or when
    /// the FFmpeg encoder is selected but no ffmpeg binary was found.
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
                        supports_420: caps.supports_420,
                    },
                    quality,
                    display.width,
                    display.height,
                    target_fps,
                    max_bitrate_kbps,
                );
                let cfg = baseline_codec(cfg, &caps);
                reject_undecodable_h264_420(&cfg)?;
                let actual = match self.tracks.get_mut(&display_id) {
                    Some(Track::Nvenc(track)) => {
                        track.reconfigure(cfg)?;
                        track.config().clone()
                    }
                    _ => {
                        let encoder = create_best_encoder(cfg, self.d3d11_device);
                        if !encoder.is_hardware() {
                            return Err("NVENC 硬件编码器创建失败".into());
                        }
                        let track = NvencTrack::new(encoder);
                        let active = track.config().clone();
                        self.tracks.insert(display_id, Track::Nvenc(track));
                        active
                    }
                };
                let quality_report = track_quality_report(
                    quality,
                    actual.codec,
                    actual.chroma,
                    actual.degradation_reason,
                );
                let profile = TrackProfile {
                    codec: actual.codec,
                    chroma: actual.chroma,
                    bit_depth: actual.bit_depth,
                    quality_mode: quality_report.actual,
                    width: actual.width,
                    height: actual.height,
                    target_fps: actual.target_fps,
                    max_bitrate_kbps: actual.max_bitrate_kbps,
                    intra_refresh: actual.intra_refresh,
                };
                self.profiles.insert(display_id, profile);
                self.record_quality_report(display_id, quality_report);
                Ok(profile)
            }
            Capture::Gdi(ref mut gdi) => {
                // The GDI fallback always produces H.264 4:2:0. Refuse a client that declared
                // H.264 4:2:0 undecodable before touching the surface or creating an encoder.
                if !client_decodes_420(&caps, VideoCodec::H264) {
                    return Err(UNDECODABLE_H264_420_REASON.to_string());
                }
                gdi.ensure_surface(
                    display_id,
                    display.desktop_x,
                    display.desktop_y,
                    display.width as i32,
                    display.height as i32,
                )?;
                let quality_report =
                    track_quality_report(quality, VideoCodec::H264, ChromaFormat::Yuv420, None);
                let profile = TrackProfile {
                    codec: VideoCodec::H264,
                    chroma: ChromaFormat::Yuv420,
                    bit_depth: ColorBitDepth::Bit8Sdr,
                    quality_mode: quality_report.actual,
                    width: display.width,
                    height: display.height,
                    target_fps,
                    max_bitrate_kbps,
                    intra_refresh: false,
                };
                self.profiles.insert(display_id, profile);
                // A replacement software encoder continues from the old track last frame id + 1.
                let previous_last_frame_id = match self.tracks.get(&display_id) {
                    Some(Track::Ffmpeg(encoder)) => Some(encoder.last_frame_id()),
                    Some(Track::Mf(_)) => self.gdi_last_frame_ids.get(&display_id).copied(),
                    Some(Track::Nvenc(track)) => Some(track.last_frame_id()),
                    None => None,
                };
                let next_frame_id = replacement_next_frame_id(previous_last_frame_id);
                // Every (re)configuration starts a fresh encoder, whose first frame is an IDR.
                let track = match self.software {
                    SoftwareEncoder::Mf => Track::Mf(MfEncoder::new(
                        display.width,
                        display.height,
                        target_fps,
                        max_bitrate_kbps,
                        next_frame_id,
                    )?),
                    SoftwareEncoder::Ffmpeg => {
                        let ffmpeg = self
                            .ffmpeg
                            .clone()
                            .ok_or_else(|| "软件编码需要 ffmpeg".to_string())?;
                        let mut encoder = FfmpegEncoder::spawn(
                            ffmpeg,
                            display.width,
                            display.height,
                            target_fps,
                            max_bitrate_kbps,
                        )?;
                        encoder.set_next_frame_id(next_frame_id);
                        Track::Ffmpeg(encoder)
                    }
                };
                self.tracks.insert(display_id, track);
                // A fresh software encoder already owes an initial IDR; do not restart it when
                // SetStreaming immediately asks for a keyframe.
                self.keyframe_recovery.encoder_started(display_id);
                self.record_quality_report(display_id, quality_report);
                Ok(profile)
            }
        }
    }

    /// Drops the encoder and any pending keyframe request for `display_id`, and releases its
    /// GDI surface when the backend is on the GDI path.
    fn close_track(&mut self, display_id: u32) {
        self.tracks.remove(&display_id);
        self.keyframe_recovery.remove(display_id);
        self.quality_reports.remove(&display_id);
        self.profiles.remove(&display_id);
        self.gdi_last_frame_ids.remove(&display_id);
        self.latest_cursor.remove(&display_id);
        if let Capture::Gdi(ref mut gdi) = self.capture {
            gdi.remove_surface(display_id);
        }
    }

    /// Captures the newest frame of `display_id` and encodes it.
    ///
    /// A pending keyframe request is never consumed before a frame is encoded: empty polls and
    /// recoverable capture errors leave it armed, and it is only cleared after the encoder
    /// confirms a keyframe output (on every substream). On the DXGI path capture waits up to
    /// `timeout_ms`; a timeout with no new frame still moves any pending cursor update into
    /// `latest_cursor`. Without a pending keyframe request it returns an empty vector. When a
    /// keyframe request is pending and no new frame arrived, the most recently captured image of
    /// the display is re-encoded with a forced IDR through the same encode path (profile update,
    /// submission confirmation, output confirmation, quality report, error handling and the
    /// single H.264 4:2:0 first-frame fallback); a display that has never produced an image
    /// keeps the request armed and returns an empty vector without error. Cursor updates attached
    /// to a captured frame are buffered the same way. `host_encode_us` is the larger of the
    /// measured encode time and the value reported by the encoder. On the GDI path every call
    /// BitBlts the current surface and feeds it to the encoder, so a keyframe request is submitted
    /// once to Media Foundation (restarting only if the transform refuses to force one) or FFmpeg;
    /// later polls keep feeding frames and draining asynchronous output until an IDR confirms the
    /// request.
    /// On the DXGI path a first-frame NVENC failure triggers the single H.264 4:2:0 compatibility
    /// retry (forced IDR, actual profile exposed through `take_profile_update`). If H.264 4:2:0 also
    /// fails, the returned error starts with [`TERMINAL_VIDEO_ENCODE_PREFIX`] and the track is not
    /// rebuilt again.
    ///
    /// # Errors
    ///
    /// Returns an error when the display has no encoder, capture times out with an error, or
    /// the encoder rejects the frame. A terminal H.264 4:2:0 failure is distinguishable with
    /// [`is_terminal_video_error`].
    fn capture_and_encode(
        &mut self,
        display_id: u32,
        timeout_ms: u32,
    ) -> Result<Vec<EncodedFrame>, VideoCaptureError> {
        let pending_force = self.keyframe_recovery.pending(display_id);
        let mut submit_force = self.keyframe_recovery.needs_submission(display_id);
        match self.capture {
            Capture::Dxgi(ref mut dxgi) => {
                if !matches!(self.tracks.get(&display_id), Some(Track::Nvenc(_))) {
                    return Err(format!("display {display_id} has no encoder").into());
                }
                let device = self.d3d11_device;
                let target = CaptureTarget::DesktopDisplay { display_id };
                let frame = dxgi
                    .capture_next_frame(target, timeout_ms)
                    .map_err(video_capture_error_from_dxgi)?;
                let frame = match frame {
                    Some(frame) => frame,
                    None => {
                        if let Some(cur) = dxgi.take_cursor_update(display_id as u64) {
                            self.latest_cursor.insert(display_id, cur);
                        }
                        // A static desktop produces no new frame. Answer a pending keyframe
                        // request by re-encoding the last captured image with a forced IDR; the
                        // image is used within this call only, as the capture backend requires.
                        // Without a pending request, or before any image was ever captured, keep
                        // the request (if any) armed and return an empty poll without error.
                        let replay = if pending_force {
                            dxgi.last_captured_frame(target)
                        } else {
                            None
                        };
                        let Some(frame) = replay else {
                            return Ok(Vec::new());
                        };
                        submit_force = true;
                        frame
                    }
                };
                if let Some(cur) = frame.cursor_update.clone() {
                    self.latest_cursor.insert(display_id, cur);
                }
                let started = Instant::now();
                let step = {
                    let Some(Track::Nvenc(track)) = self.tracks.get_mut(&display_id) else {
                        return Err(format!("display {display_id} has no encoder").into());
                    };
                    match track
                        .encode_frame(&frame, submit_force, |cfg| create_best_encoder(cfg, device))
                    {
                        Ok(step) => step,
                        Err(err) => {
                            self.keyframe_recovery.encode_failed(display_id);
                            return Err(err.into());
                        }
                    }
                };
                if step.fallback_applied {
                    let (profile, report) = match self.tracks.get(&display_id) {
                        Some(Track::Nvenc(track)) => (track.profile(), track.quality_report()),
                        _ => {
                            return Err(format!(
                                "display {display_id} lost its encoder after first-frame fallback"
                            )
                            .into());
                        }
                    };
                    self.profiles.insert(display_id, profile);
                    self.record_quality_report(display_id, report);
                }
                let outputs = step.outputs;
                if submit_force {
                    self.keyframe_recovery.force_submitted(display_id);
                }
                let candidate = keyframe_recovery::outputs_confirm_keyframe(
                    outputs.iter().map(|out| out.is_keyframe),
                );
                let host_encode_us = started.elapsed().as_micros().max(1) as u32;
                let frames: Vec<EncodedFrame> = outputs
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
                    .collect();
                if pending_force && candidate {
                    self.keyframe_recovery.keyframe_confirmed(display_id);
                }
                Ok(frames)
            }
            Capture::Gdi(ref mut gdi) => {
                let frames = {
                    let pixels = gdi.capture_display(display_id)?;
                    match self.tracks.get_mut(&display_id) {
                        Some(Track::Mf(encoder)) => encode_software(
                            &mut self.keyframe_recovery,
                            display_id,
                            encoder,
                            pixels,
                        )?,
                        Some(Track::Ffmpeg(encoder)) => encode_software(
                            &mut self.keyframe_recovery,
                            display_id,
                            encoder,
                            pixels,
                        )?,
                        _ => return Err(format!("display {display_id} has no encoder").into()),
                    }
                };
                if let Some(last) = frames.iter().map(|frame| frame.frame_id).max() {
                    self.gdi_last_frame_ids.insert(display_id, last);
                }
                Ok(frames)
            }
        }
    }

    fn supports_parallel_batch_capture(&self) -> bool {
        matches!(self.capture, Capture::Dxgi(_)) && self.tracks.len() >= 2
    }

    fn capture_and_encode_batch(
        &mut self,
        requests: &[(u32, u32)],
    ) -> Vec<(Result<Vec<EncodedFrame>, VideoCaptureError>, Duration)> {
        let mut unique_ids = BTreeSet::new();
        let all_unique = requests
            .iter()
            .all(|&(display_id, _)| unique_ids.insert(display_id));
        if requests.len() <= 1 || !matches!(self.capture, Capture::Dxgi(_)) || !all_unique {
            return requests
                .iter()
                .map(|&(display_id, timeout_ms)| {
                    let started = Instant::now();
                    let res = self.capture_and_encode(display_id, timeout_ms);
                    (res, started.elapsed())
                })
                .collect();
        }

        let mut results: Vec<Option<(Result<Vec<EncodedFrame>, VideoCaptureError>, Duration)>> =
            (0..requests.len()).map(|_| None).collect();
        // Stage 1: acquire all displays quickly; once any display yields a new frame in this tick,
        // subsequent displays use timeout 0 so idle monitors never stall an active 120/160 Hz screen.
        let mut encode_jobs: BTreeMap<
            u32,
            (
                usize,
                prismadesk_host::capture_dxgi_wgc::CapturedFrame,
                bool,
                bool,
                Duration,
            ),
        > = BTreeMap::new();
        let mut any_fresh_frame = false;
        if let Capture::Dxgi(ref mut dxgi) = self.capture {
            for (req_idx, &(display_id, req_timeout_ms)) in requests.iter().enumerate() {
                let cap_started = Instant::now();
                if !matches!(self.tracks.get(&display_id), Some(Track::Nvenc(_))) {
                    results[req_idx] = Some((
                        Err(format!("display {display_id} has no encoder").into()),
                        cap_started.elapsed(),
                    ));
                    continue;
                }
                let pending_force = self.keyframe_recovery.pending(display_id);
                let mut submit_force = self.keyframe_recovery.needs_submission(display_id);
                let effective_timeout_ms = if any_fresh_frame { 0 } else { req_timeout_ms };
                let target = CaptureTarget::DesktopDisplay { display_id };
                let frame = match dxgi
                    .capture_next_frame(target, effective_timeout_ms)
                    .map_err(video_capture_error_from_dxgi)
                {
                    Ok(Some(frame)) => {
                        any_fresh_frame = true;
                        frame
                    }
                    Ok(None) => {
                        if let Some(cur) = dxgi.take_cursor_update(display_id as u64) {
                            self.latest_cursor.insert(display_id, cur);
                        }
                        let replay = if pending_force {
                            dxgi.last_captured_frame(target)
                        } else {
                            None
                        };
                        let Some(frame) = replay else {
                            results[req_idx] = Some((Ok(Vec::new()), cap_started.elapsed()));
                            continue;
                        };
                        submit_force = true;
                        frame
                    }
                    Err(err) => {
                        results[req_idx] = Some((Err(err), cap_started.elapsed()));
                        continue;
                    }
                };
                if let Some(cur) = frame.cursor_update.clone() {
                    self.latest_cursor.insert(display_id, cur);
                }
                encode_jobs.insert(
                    display_id,
                    (
                        req_idx,
                        frame,
                        pending_force,
                        submit_force,
                        cap_started.elapsed(),
                    ),
                );
            }
        }

        // Stage 2: encode ready frames concurrently across independent NVENC sessions.
        if !encode_jobs.is_empty() {
            let device_addr = self.d3d11_device as usize;
            let mut matched: Vec<(
                usize,
                u32,
                &mut NvencTrack,
                prismadesk_host::capture_dxgi_wgc::CapturedFrame,
                bool,
                bool,
                Duration,
            )> = Vec::with_capacity(encode_jobs.len());
            for (&display_id, track) in self.tracks.iter_mut() {
                if let (
                    Track::Nvenc(nvenc),
                    Some((req_idx, frame, pending_force, submit_force, cap_dur)),
                ) = (track, encode_jobs.remove(&display_id))
                {
                    matched.push((
                        req_idx,
                        display_id,
                        nvenc,
                        frame,
                        pending_force,
                        submit_force,
                        cap_dur,
                    ));
                }
            }
            let encoded_steps = if matched.len() >= 2 {
                std::thread::scope(|scope| {
                    let mut iter = matched.into_iter();
                    let (idx0, did0, tr0, fr0, pf0, sf0, cap0) = iter.next().expect("len >= 2");
                    let handles: Vec<_> = iter
                        .map(|(req_idx, did, tr, fr, pf, sf, cap)| {
                            scope.spawn(move || {
                                let enc_started = Instant::now();
                                let res = tr.encode_frame(&fr, sf, |cfg| {
                                    create_best_encoder(cfg, device_addr as *mut c_void)
                                });
                                (req_idx, did, tr, pf, sf, cap, enc_started.elapsed(), res)
                            })
                        })
                        .collect();
                    let enc_started0 = Instant::now();
                    let res0 = tr0.encode_frame(&fr0, sf0, |cfg| {
                        create_best_encoder(cfg, device_addr as *mut c_void)
                    });
                    let mut out = Vec::with_capacity(handles.len() + 1);
                    out.push((
                        idx0,
                        did0,
                        tr0,
                        pf0,
                        sf0,
                        cap0,
                        enc_started0.elapsed(),
                        res0,
                    ));
                    for h in handles {
                        if let Ok(item) = h.join() {
                            out.push(item);
                        }
                    }
                    out
                })
            } else {
                matched
                    .into_iter()
                    .map(|(req_idx, did, tr, fr, pf, sf, cap)| {
                        let enc_started = Instant::now();
                        let res = tr.encode_frame(&fr, sf, |cfg| {
                            create_best_encoder(cfg, device_addr as *mut c_void)
                        });
                        (req_idx, did, tr, pf, sf, cap, enc_started.elapsed(), res)
                    })
                    .collect()
            };

            let mut deferred_reports = Vec::new();
            for (
                req_idx,
                display_id,
                track,
                pending_force,
                submit_force,
                cap_dur,
                enc_dur,
                step_res,
            ) in encoded_steps
            {
                let total_elapsed = cap_dur.saturating_add(enc_dur);
                match step_res {
                    Ok(step) => {
                        if step.fallback_applied {
                            deferred_reports.push((
                                display_id,
                                track.profile(),
                                track.quality_report(),
                            ));
                        }
                        if submit_force {
                            self.keyframe_recovery.force_submitted(display_id);
                        }
                        let candidate = keyframe_recovery::outputs_confirm_keyframe(
                            step.outputs.iter().map(|out| out.is_keyframe),
                        );
                        let host_encode_us = enc_dur.as_micros().max(1) as u32;
                        let frames: Vec<EncodedFrame> = step
                            .outputs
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
                            .collect();
                        if pending_force && candidate {
                            self.keyframe_recovery.keyframe_confirmed(display_id);
                        }
                        results[req_idx] = Some((Ok(frames), total_elapsed));
                    }
                    Err(err) => {
                        self.keyframe_recovery.encode_failed(display_id);
                        results[req_idx] = Some((Err(err.into()), total_elapsed));
                    }
                }
            }
            for (display_id, profile, report) in deferred_reports {
                self.profiles.insert(display_id, profile);
                self.record_quality_report(display_id, report);
            }
        }

        results
            .into_iter()
            .map(|entry| entry.unwrap_or_else(|| (Ok(Vec::new()), Duration::ZERO)))
            .collect()
    }

    fn take_profile_update(&mut self, display_id: u32) -> Option<TrackProfile> {
        WinBackend::take_profile_update(self, display_id)
    }

    fn update_track_rate(
        &mut self,
        display_id: u32,
        target_fps: u16,
        max_bitrate_kbps: u32,
    ) -> bool {
        let target_fps = target_fps.clamp(15, 360);
        let max_bitrate_kbps = max_bitrate_kbps.clamp(1_000, 500_000);
        let updated = match self.tracks.get_mut(&display_id) {
            Some(Track::Nvenc(track)) => track.update_rate_in_place(target_fps, max_bitrate_kbps),
            _ => false,
        };
        if updated && let Some(profile) = self.profiles.get_mut(&display_id) {
            profile.target_fps = target_fps;
            profile.max_bitrate_kbps = max_bitrate_kbps;
        }
        updated
    }

    fn is_terminal_video_error(&self, message: &str) -> bool {
        is_terminal_video_error(message)
    }

    /// Takes the newest fast-path cursor update for `display_id`, if any.
    ///
    /// A cursor update buffered with a captured frame wins over the DXGI backend's own queue.
    /// The GDI path never composites the cursor into the video frame; it reads the live Win32
    /// cursor on demand so the remote cursor overlay is the single pointer source.
    fn take_cursor(&mut self, display_id: u32) -> Option<CursorFastUpdate> {
        if let Some(cur) = self.latest_cursor.remove(&display_id) {
            return Some(cur);
        }
        match self.capture {
            Capture::Dxgi(ref mut dxgi) => dxgi.take_cursor_update(display_id as u64),
            Capture::Gdi(ref mut gdi) => gdi.take_cursor_update(display_id),
        }
    }

    /// Takes the cached fast-path cursor updates for every active display after one media tick.
    ///
    /// The DXGI path buffers cursor snapshots per display (attached to captured frames or in
    /// its own pending queue), so draining every active display here removes the extra N-1 tick
    /// rotation delay for non-anchor tracks. The GDI path still reads the live Win32 cursor at
    /// most once per tick regardless of how many displays are active.
    fn take_cursor_updates(&mut self, active_displays: &[u32]) -> Vec<CursorFastUpdate> {
        let raw = match self.capture {
            Capture::Gdi(ref mut gdi) => {
                let Some(&anchor_display) = active_displays.first() else {
                    return Vec::new();
                };
                gdi.take_cursor_update(anchor_display).into_iter().collect()
            }
            Capture::Dxgi(ref mut dxgi) => {
                let mut updates = Vec::new();
                for &display_id in active_displays {
                    let cursor = self
                        .latest_cursor
                        .remove(&display_id)
                        .or_else(|| dxgi.take_cursor_update(display_id as u64));
                    if let Some(cursor) = cursor {
                        updates.push(cursor);
                    }
                }
                updates
            }
        };
        select_authoritative_cursor_updates(raw, &mut self.last_visible_cursor_surface)
    }

    /// Schedules the next encoded frame of `display_id` to be a keyframe.
    fn force_keyframe(&mut self, display_id: u32) {
        self.keyframe_recovery.request_keyframe(display_id);
    }

    /// Handles a peer loss report for `display_id`.
    ///
    /// Without a previous good frame (`last_good_frame_id == 0`) the next frame is forced to be
    /// a keyframe. NVENC tracks ask the encoder to drop the damaged reference frames and fall
    /// back to a rate-limited forced keyframe when the invalidation was not executed or failed;
    /// software encoders cannot drop a single reference, so they force a keyframe instead (the
    /// next frame after an encoder restart is an IDR). The other displays keep their encoders
    /// and pending state untouched.
    fn invalidate_reference(
        &mut self,
        display_id: u32,
        damaged_frame_id: u32,
        last_good_frame_id: u32,
    ) {
        if last_good_frame_id == 0 {
            self.keyframe_recovery.request_keyframe(display_id);
            return;
        }
        let outcome = match self.tracks.get_mut(&display_id) {
            Some(Track::Nvenc(track)) => Some(
                track
                    .encoder_mut()
                    .invalidate_reference_frames(damaged_frame_id, last_good_frame_id),
            ),
            // A software encoder cannot drop a reference; the next frame after a restart is an IDR.
            Some(Track::Ffmpeg(_)) | Some(Track::Mf(_)) | None => None,
        };
        match outcome {
            Some(Ok(true)) => {}
            Some(Ok(false)) => {
                if self
                    .keyframe_recovery
                    .request_fallback_keyframe(display_id, Instant::now())
                {
                    warn!(
                        display_id,
                        damaged_frame_id,
                        "NVENC reference invalidation was not executed; requesting a fallback keyframe"
                    );
                }
            }
            Some(Err(err)) => {
                if self
                    .keyframe_recovery
                    .request_fallback_keyframe(display_id, Instant::now())
                {
                    warn!(
                        display_id,
                        damaged_frame_id,
                        "NVENC reference invalidation failed ({err}); requesting a fallback keyframe"
                    );
                }
            }
            None => self.keyframe_recovery.request_keyframe(display_id),
        }
    }

    /// Injects a batch of remote input events into the local desktop session.
    ///
    /// # Errors
    ///
    /// Returns the injector error as a string (in dry-run mode the events are only recorded).
    fn inject_input(&mut self, events: &[InputEvent]) -> Result<(), String> {
        self.input
            .lock()
            .inject_batch(events)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn input_fast_path(
        &self,
    ) -> Option<Arc<dyn Fn(&[InputEvent]) -> Result<(), String> + Send + Sync>> {
        let input = Arc::clone(&self.input);
        Some(Arc::new(move |events: &[InputEvent]| {
            input
                .lock()
                .inject_batch(events)
                .map(|_| ())
                .map_err(|e| e.to_string())
        }))
    }

    fn supports_clipboard_paste_v1(&self) -> bool {
        true
    }

    fn host_platform(&self) -> Option<prismadesk_proto::HostPlatform> {
        Some(prismadesk_proto::HostPlatform::Windows)
    }

    fn paste_fast_path(
        &self,
    ) -> Option<Arc<dyn Fn(u64, &str) -> prismadesk_proto::PasteTextStatus + Send + Sync>> {
        let clipboard = Arc::clone(&self.clipboard);
        let input = Arc::clone(&self.input);
        let cache = Arc::clone(&self.paste_cache);
        let epoch = Arc::clone(&self.emergency_release_epoch);
        Some(Arc::new(move |request_id: u64, text: &str| {
            let mut cache = cache.lock();
            let mut ops = prismadesk_host::clipboard_paste::WinPasteHostOps {
                clipboard: &clipboard,
                input: &input,
                emergency_release_epoch: &epoch,
            };
            prismadesk_host::clipboard_paste::execute_paste_text_request(
                true,
                request_id,
                text,
                &mut cache,
                &mut ops,
                Instant::now(),
            )
        }))
    }

    fn execute_paste_text(
        &mut self,
        request_id: u64,
        text: &str,
    ) -> prismadesk_proto::PasteTextStatus {
        let mut cache = self.paste_cache.lock();
        let mut ops = prismadesk_host::clipboard_paste::WinPasteHostOps {
            clipboard: &self.clipboard,
            input: &self.input,
            emergency_release_epoch: &self.emergency_release_epoch,
        };
        prismadesk_host::clipboard_paste::execute_paste_text_request(
            true,
            request_id,
            text,
            &mut cache,
            &mut ops,
            Instant::now(),
        )
    }

    fn emergency_release_notifier(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        let epoch = Arc::clone(&self.emergency_release_epoch);
        Some(Arc::new(move || {
            epoch.fetch_add(1, Ordering::AcqRel);
        }))
    }

    /// Returns how many input events have been injected (or recorded in dry-run mode).
    fn injected_input_count(&self) -> u64 {
        self.input.lock().injected_count()
    }

    /// Executes a host power / SAS command against the local Windows session.
    ///
    /// # Errors
    ///
    /// Returns the `PowerManager` error as a string.
    fn execute_power(&mut self, cmd: HostPowerCommand) -> Result<(), String> {
        self.power.execute(cmd).map_err(|e| e.to_string())
    }

    /// Applies a virtual-display, privacy-mode or client-display-topology command.
    ///
    /// Updates the process-wide privacy blank flag from the resulting topology. For
    /// `ReconcileClientDisplays` on the DXGI path outside dry-run mode, the OS topology is
    /// re-read with the IDD identities from the controller: up to ten attempts with 50 ms
    /// pauses, discarding the pending mapping report on failure. The privacy flag and
    /// seamless-sandbox markers are carried over into the refreshed topology, the pending
    /// display-mapping entries are revalidated against it and it is committed to the virtual
    /// display controller. On the GDI path the physical monitors are re-enumerated and merged
    /// with any active virtual IDD displays without duplicating ids. The input mapper is
    /// always updated to the new topology.
    ///
    /// # Errors
    ///
    /// Returns an error when the command is rejected by the virtual display controller, or
    /// when the OS topology does not stabilize within the retry window after IDD changes.
    fn apply_virtual_display(
        &mut self,
        cmd: VirtualDisplayCommand,
    ) -> Result<DisplayTopology, String> {
        let is_reconcile = matches!(&cmd, VirtualDisplayCommand::ReconcileClientDisplays { .. });
        let gdi_mapping_requires_identity =
            is_reconcile || matches!(&cmd, VirtualDisplayCommand::ResizeMonitor { .. });
        let changes_idd_outputs = matches!(
            &cmd,
            VirtualDisplayCommand::CreateMonitor { .. }
                | VirtualDisplayCommand::ResizeMonitor { .. }
                | VirtualDisplayCommand::RemoveMonitor { .. }
                | VirtualDisplayCommand::MatchClientDisplays { .. }
                | VirtualDisplayCommand::ReconcileClientDisplays { .. }
        );
        if matches!(self.capture, Capture::Gdi(_)) {
            check_gdi_virtual_display_permission(&self.topology, &cmd)?;
            if !self._dry_run
                && let VirtualDisplayCommand::ResizeMonitor { display_id, .. } = &cmd
            {
                check_gdi_resize_physical_identity(&self.topology, *display_id, |device_name| {
                    prismadesk_host::capture_dxgi_wgc::windows_dxgi::classify_gdi_display_device(
                        device_name,
                    )
                })?;
            }
        }
        self.pending_dxgi_observation_id = None;
        let virtual_display = self.virtual_display.get_mut();
        let mut topo = virtual_display
            .apply_command(cmd)
            .map_err(|e| e.to_string())?;
        PRIVACY_BLANK_ACTIVE.store(topo.privacy_blank_screen, Ordering::Release);

        if changes_idd_outputs
            && !self._dry_run
            && let Capture::Dxgi(ref mut dxgi) = self.capture
        {
            let identities = virtual_display.idd_os_identity_snapshot();
            let mut refreshed = None;
            let mut previous_actual: Option<DisplayTopology> = None;
            let mut stable_polls = 0_u32;
            let mut last_error = String::new();
            for attempt in 0..20 {
                match dxgi.refresh_display_topology_with_idd_identities_complete(&identities) {
                    Ok(refresh) => {
                        let actual = refresh.topology;
                        let exact_match = virtual_display
                            .pending_display_mapping_outputs_present(&actual)
                            && virtual_display.idd_output_ids_match_actual(&actual);
                        if exact_match {
                            refreshed = Some((actual, refresh.complete));
                            break;
                        }
                        if all_idd_identities_present(&actual, &identities)
                            && previous_actual
                                .as_ref()
                                .is_some_and(|prev| same_display_generation(prev, &actual))
                        {
                            stable_polls += 1;
                        } else {
                            stable_polls = 0;
                        }
                        previous_actual = Some(actual.clone());
                        refreshed = Some((actual, refresh.complete));
                        if stable_polls >= 4 {
                            break;
                        }
                        last_error =
                            "one or more requested outputs have not appeared in the OS topology"
                                .to_string();
                        if attempt < 19 {
                            std::thread::sleep(std::time::Duration::from_millis(50));
                        }
                    }
                    Err(err) => {
                        refreshed = None;
                        previous_actual = None;
                        stable_polls = 0;
                        last_error = err.to_string();
                        if attempt < 19 {
                            std::thread::sleep(std::time::Duration::from_millis(50));
                        }
                    }
                }
            }
            let Some((mut actual, mut os_complete)) = refreshed else {
                let _ = virtual_display.take_display_mapping_report();
                if !is_reconcile {
                    // No output can be considered present or capturable after total refresh failure.
                    // Reuse the standalone/legacy path to reclaim any newly confirmed create now.
                    let _ = virtual_display
                        .try_revalidate_pending_display_mapping_with_capture(
                            &DisplayTopology {
                                displays: Vec::new(),
                                privacy_blank_screen: false,
                            },
                            |_| Ok(()),
                        )
                        .map_err(|err| err.to_string())?;
                }
                return Err(format!(
                    "OS display topology did not stabilize after IDD changes: {last_error}"
                ));
            };
            if is_reconcile && virtual_display.apply_reconciled_os_layout_and_dpi(&actual) {
                let before_layout = actual.clone();
                let mut prev_post: Option<DisplayTopology> = None;
                let mut stable_post = 0_u32;
                for post_attempt in 0..12 {
                    #[cfg(not(test))]
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    if let Ok(post_refresh) =
                        dxgi.refresh_display_topology_with_idd_identities_complete(&identities)
                    {
                        actual = post_refresh.topology;
                        os_complete = post_refresh.complete;
                        if virtual_display.reconciled_layout_matches_actual(&actual) {
                            break;
                        }
                        if !same_display_generation(&before_layout, &actual)
                            && prev_post
                                .as_ref()
                                .is_some_and(|prev| same_display_generation(prev, &actual))
                        {
                            stable_post += 1;
                            if stable_post >= 2 {
                                break;
                            }
                        } else {
                            stable_post = 0;
                        }
                        prev_post = Some(actual.clone());
                    }
                    let _ = post_attempt;
                }
            }
            topo = bind_refreshed_dxgi_displays(
                dxgi.as_mut(),
                virtual_display,
                &topo,
                actual,
                os_complete,
                &identities,
            )?;
        }

        if let Capture::Gdi(ref mut gdi) = self.capture {
            let mut actual = gdi
                .refresh_displays()
                .map_err(|err| format!("GDI display refresh failed: {err}"))?;
            // This identity check runs after `apply_command` already updated controller state
            // (and, for a physical resize, after the Win32 mode change). The pre-check before
            // `apply_command` rejects the main unstable-name/missing-physical risks up front;
            // if this check fails from a concurrent topology change, `self.topology` keeps its
            // previous snapshot until the next refresh.
            let needs_identity = gdi_mapping_requires_identity;
            if needs_identity
                && (!gdi_observation_has_stable_identities(&actual)
                    || !gdi_observation_matches_expected_identities(&topo, &actual))
            {
                return Err("GDI outputs lack unique stable OS device identities".into());
            }
            actual.privacy_blank_screen = topo.privacy_blank_screen;
            let descriptors = actual.clone();
            let validated = virtual_display
                .try_revalidate_pending_display_mapping_with_capture(&actual, |display_id| {
                    let descriptor = descriptors
                        .displays
                        .iter()
                        .find(|display| display.display_id == display_id)
                        .ok_or_else(|| {
                            format!("GDI output {display_id} disappeared before capture probe")
                        })?;
                    verify_gdi_display(gdi, descriptor)
                })
                .map_err(|err| err.to_string())?;
            let final_actual = gdi
                .observe_displays()
                .map_err(|err| format!("GDI topology changed during capture validation: {err}"))?;
            if final_actual.displays.len() != actual.displays.len()
                || final_actual
                    .displays
                    .iter()
                    .zip(&actual.displays)
                    .any(|(next, previous)| next != previous)
                || (needs_identity && !gdi_observation_has_stable_identities(&final_actual))
            {
                let _ = virtual_display.take_display_mapping_report();
                return Err("GDI topology changed during surface/capture validation".into());
            }
            let mut observed = final_actual;
            observed.privacy_blank_screen = topo.privacy_blank_screen;
            virtual_display.commit_display_topology_with_observed(&observed, validated.clone());
            topo = validated;
        }
        let refreshed_from_os = matches!(&self.capture, Capture::Gdi(_))
            || (changes_idd_outputs && !self._dry_run && matches!(&self.capture, Capture::Dxgi(_)));
        if !refreshed_from_os {
            // Commands that do not re-read the OS (for example privacy changes) return the
            // controller's cached physical descriptors, which can predate a physical hotplug.
            topo = overlay_latest_physical_displays(&self.topology, topo);
        }
        self.topology = topo.clone();
        self.input
            .lock()
            .mapper_mut()
            .update_from_topology(&self.topology);
        Ok(topo)
    }

    /// Takes the report produced by the newest full-topology reconciliation, if any.
    fn take_display_mapping_report(&mut self) -> Option<DisplayMappingReport> {
        self.virtual_display.get_mut().take_display_mapping_report()
    }

    /// The media thread is the sole owner. Both immediate and asynchronous observations use
    /// the same controller snapshot for the wire status, cached topology and wake guard.
    fn privacy_mode_status(&self) -> Option<(bool, u32, bool, bool)> {
        let mut displays = self.virtual_display.borrow_mut();
        let report = displays.poll_privacy_report(Instant::now())?;
        PRIVACY_BLANK_ACTIVE.store(displays.topology().privacy_blank_screen, Ordering::Release);
        Some(report)
    }

    /// Writes `payload` to the local host clipboard.
    ///
    /// # Errors
    ///
    /// Returns the clipboard manager error as a string.
    fn set_clipboard(&mut self, payload: ClipboardPayload) -> Result<(), String> {
        self.clipboard
            .lock()
            .write_payload(&payload)
            .map_err(|e| e.to_string())
    }

    /// Reads the local host clipboard in `format`.
    ///
    /// # Errors
    ///
    /// Returns the clipboard manager error as a string.
    fn get_clipboard(
        &mut self,
        format: ClipboardFormatKind,
    ) -> Result<Option<ClipboardPayload>, String> {
        self.clipboard
            .lock()
            .read_format(format)
            .map_err(|e| e.to_string())
    }

    /// Polls for a local clipboard change, returning `(sequence, formats, byte_len, payload)`.
    fn poll_clipboard_change(
        &mut self,
    ) -> Option<(u64, Vec<ClipboardFormatKind>, u64, ClipboardPayload)> {
        let mut clip = self.clipboard.try_lock()?;
        let ch = clip.poll_change()?;
        Some((ch.sequence, ch.formats, ch.byte_len, ch.payload))
    }

    /// Enables or disables host audio loopback capture.
    ///
    /// When enabled a fresh capturer is created with `sample_rate_hz` clamped to
    /// `8_000..=96_000` and `channels` clamped to `1..=8`; when disabled the capturer is
    /// dropped. This implementation has no failure path and always returns `Ok(())`.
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

    /// Polls the next captured audio packet, if audio is enabled and a packet is ready.
    ///
    /// Capture read errors are swallowed and reported as `None` for that call.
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

/// Win32 `BITMAPINFOHEADER` layout passed to `CreateDIBSection`.
#[repr(C)]
struct BitmapInfoHeader {
    /// Size of this header in bytes (`BITMAPINFOHEADER`).
    size: u32,
    /// Bitmap width in pixels.
    width: i32,
    /// Bitmap height in pixels; negative for a top-down DIB.
    height: i32,
    /// Number of colour planes, always 1 for 32-bit DIBs.
    planes: u16,
    /// Bits per pixel, 32 here (BGRA).
    bit_count: u16,
    /// Compression format, `BI_RGB` for uncompressed pixels.
    compression: u32,
    /// Image size for compressed formats; 0 for `BI_RGB`.
    size_image: u32,
    /// Horizontal resolution in pixels per metre, 0 when unused.
    x_pels_per_meter: i32,
    /// Vertical resolution in pixels per metre, 0 when unused.
    y_pels_per_meter: i32,
    /// Number of palette entries used, 0 for true colour.
    clr_used: u32,
    /// Number of palette entries required, 0 for true colour.
    clr_important: u32,
}

/// Win32 `BITMAPINFO` header plus one placeholder colour entry, as required by the layout.
#[repr(C)]
struct BitmapInfo {
    /// Bitmap format description.
    header: BitmapInfoHeader,
    /// Single palette entry; unused for 32-bit `BI_RGB` DIBs.
    colors: [u32; 1],
}

/// `GetSystemMetrics` index for the virtual screen's left edge.
const SM_XVIRTUALSCREEN: i32 = 76;
/// `GetSystemMetrics` index for the virtual screen's top edge.
const SM_YVIRTUALSCREEN: i32 = 77;
/// `GetSystemMetrics` index for the virtual screen's width.
const SM_CXVIRTUALSCREEN: i32 = 78;
/// `GetSystemMetrics` index for the virtual screen's height.
const SM_CYVIRTUALSCREEN: i32 = 79;
/// GDI raster operation copying source pixels directly to the destination (`SRCCOPY`).
const SRCCOPY: u32 = 0x00CC_0020;
/// GDI raster operation including layered windows (`CAPTUREBLT`).
const CAPTUREBLT: u32 = 0x4000_0000;
/// `OpenInputDesktop` access right requesting desktop switch permission.
const DESKTOP_SWITCHDESKTOP: u32 = 0x0100;
/// `OpenInputDesktop` and `OpenDesktop` generic-all access mask.
const GENERIC_ALL: u32 = 0x1000_0000;
/// `GetSystemMetrics` index telling whether the session is a Remote Desktop session.
const SM_REMOTESESSION: i32 = 0x1000;
/// User-facing guidance when DXGI + NVENC is unavailable because the host runs inside RDP.
use prismadesk_host::capture_dxgi_wgc::RDP_SESSION_GUIDANCE;

/// Returns the startup rejection guidance when `WinBackend::new` is invoked inside an RDP
/// session without an explicit `PRISMADESK_HOST_BACKEND=software` diagnostic override.
fn rdp_session_entry_rejection(mode: &str, remote_session: bool) -> Option<&'static str> {
    (mode != "software" && remote_session).then_some(RDP_SESSION_GUIDANCE)
}
/// `CreateDIBSection` compression value for uncompressed RGB data.
const BI_RGB: u32 = 0;
/// `CreateDIBSection` colour-use flag for direct RGB values.
const DIB_RGB_COLORS: u32 = 0;
/// `MONITORINFO::dwFlags` bit marking the primary monitor.
const MONITORINFOF_PRIMARY_FLAG: u32 = 1;
/// `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2`: capture and inject in physical pixels.
const DPI_AWARENESS_PER_MONITOR_V2: isize = -4;
/// `CURSORINFO::flags` bit 0: the cursor is showing.
const CURSOR_SHOWING_BIT: u32 = 0x0001;
/// Mirrors the Win32 `CURSORINFO` layout used to read the live cursor pointer.
#[repr(C)]
struct CursorInfoRaw {
    cb_size: u32,
    flags: u32,
    hcursor: *mut c_void,
    pt_screen_x: i32,
    pt_screen_y: i32,
}

/// Mirrors the Win32 `ICONINFO` layout returned by `GetIconInfo`.
#[repr(C)]
struct IconInfoRaw {
    f_icon: i32,
    x_hotspot: u32,
    y_hotspot: u32,
    hbm_mask: *mut c_void,
    hbm_color: *mut c_void,
}

/// Mirrors the Win32 `BITMAP` layout filled by `GetObjectW` for cursor bitmaps.
#[repr(C)]
struct BitmapRaw {
    bm_type: i32,
    bm_width: i32,
    bm_height: i32,
    bm_width_bytes: i32,
    bm_planes: u16,
    bm_bits_pixel: u16,
    bm_bits: *mut c_void,
}

// Win32 functions imported directly here so the GDI fallback does not depend on extra wrapper
// modules; handles and desktop names are passed as raw pointer-sized values.
#[link(name = "user32")]
unsafe extern "system" {
    fn GetDC(hwnd: *mut c_void) -> *mut c_void;
    fn ReleaseDC(hwnd: *mut c_void, hdc: *mut c_void) -> i32;
    fn GetSystemMetrics(index: i32) -> i32;
    fn SetProcessDpiAwarenessContext(value: isize) -> i32;
    fn OpenInputDesktop(flags: u32, inherit: i32, desired_access: u32) -> *mut c_void;
    fn SetThreadDesktop(desktop: *mut c_void) -> i32;
    fn CloseDesktop(desktop: *mut c_void) -> i32;
    fn GetCursorInfo(info: *mut CursorInfoRaw) -> i32;
    fn GetIconInfo(cursor: *mut c_void, info: *mut IconInfoRaw) -> i32;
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
    fn GetObjectW(object: *mut c_void, size: i32, out: *mut c_void) -> i32;
    fn GetDIBits(
        hdc: *mut c_void,
        hbitmap: *mut c_void,
        start: u32,
        lines: u32,
        bits: *mut c_void,
        info: *mut BitmapInfo,
        usage: u32,
    ) -> i32;
    fn DeleteObject(object: *mut c_void) -> i32;
    fn DeleteDC(hdc: *mut c_void) -> i32;
}

/// Owned off-screen 32-bit top-down DIB and memory DC backing one monitor's GDI capture.
///
/// Created and dropped only on the media thread. `mem_dc` has `bitmap` selected, and
/// `previous` remembers the object to restore before the bitmap is deleted.
struct GdiMonitorSurface {
    /// Memory device context used for `BitBlt` and `CreateDIBSection`.
    mem_dc: *mut c_void,
    /// DIB section handle created on `mem_dc`; deleted in `Drop`.
    bitmap: *mut c_void,
    /// Object that was selected into `mem_dc` before `bitmap`; restored in `Drop`.
    previous: *mut c_void,
    /// Pointer to the DIB pixel memory, `width * height * 4` bytes of top-down BGRA.
    bits: *mut u8,
    /// Desktop x coordinate of the monitor's top-left corner (the `BitBlt` source x).
    origin_x: i32,
    /// Desktop y coordinate of the monitor's top-left corner (the `BitBlt` source y).
    origin_y: i32,
    /// Even surface width in pixels.
    width: i32,
    /// Even surface height in pixels.
    height: i32,
}

impl GdiMonitorSurface {
    /// Creates a top-down 32-bit `BI_RGB` DIB surface for a monitor at `(origin_x, origin_y)`.
    ///
    /// `width` and `height` are rounded down to even values because the H.264 4:2:0 encoders
    /// need even dimensions; the negative DIB height requests top-down rows.
    ///
    /// # Errors
    ///
    /// Returns an error when the rounded size is smaller than 2x2, or when
    /// `CreateCompatibleDC` or `CreateDIBSection` fails. The memory DC is released if DIB
    /// creation fails.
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
        // SAFETY: `screen_dc` is a live desktop DC owned by the caller; all structures passed
        // to GDI are fully initialised, returned handles are checked for null before use, and
        // the created DC is cleaned up on every error path. The DIB memory stays mapped until
        // the bitmap is deleted in `Drop`.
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
        // SAFETY: restores the previous object first so the owned bitmap is not selected into
        // the DC when it is deleted, then deletes the bitmap and the DC; all handles were
        // created by this surface and are no longer used afterwards.
        unsafe {
            SelectObject(self.mem_dc, self.previous);
            DeleteObject(self.bitmap);
            DeleteDC(self.mem_dc);
        }
    }
}

/// Raw per-monitor data collected by `EnumDisplayMonitors` before it becomes a
/// `DisplayDescriptor`.
#[derive(Clone)]
struct RawEnumMonitor {
    /// Device name from `MONITORINFOEXW::szDevice` (for example `\\.\DISPLAY1`), possibly empty.
    device_name: String,
    /// Whether the monitor reports `MONITORINFOF_PRIMARY`.
    is_primary: bool,
    /// Desktop x of the monitor's top-left corner, from the current DEVMODE when available.
    desktop_x: i32,
    /// Desktop y of the monitor's top-left corner, from the current DEVMODE when available.
    desktop_y: i32,
    /// Current mode pixel width rounded down to even, at least 16.
    width: u32,
    /// Current mode pixel height rounded down to even, at least 16.
    height: u32,
    /// Refresh rate in Hz clamped to `15..=360`, or 60 when the mode reports none.
    refresh_hz: u16,
    /// DPI scale percentage derived from the mode width over the monitor rect width, clamped
    /// to `100..=400`.
    dpi_scale_percent: u16,
    /// True only when the host identity check positively classifies this output as
    /// indirect/virtual. Unresolved outputs stay false and are still refused by the pre-mode
    /// positive physical-identity gate.
    is_virtual_idd: bool,
}

/// State shared with the `EnumDisplayMonitors` callback during one enumeration pass.
struct GdiMonitorEnumState {
    /// Monitors collected so far.
    monitors: Vec<RawEnumMonitor>,
    /// First callback read failure, returned after enumeration completes.
    error: Option<String>,
}

/// Enumerates the display monitors currently attached to the desktop.
///
/// Each monitor's current mode is read with `EnumDisplaySettingsExW(ENUM_CURRENT_SETTINGS)`;
/// when that fails or reports a size below 16 pixels, the `GetMonitorInfoW` rectangle is used
/// instead with 60 Hz and 100 % scale. Monitors whose even-rounded size is below 16x16 are
/// skipped. The result is sorted primary first, then top-to-bottom, left-to-right. Returns an
/// error when `EnumDisplayMonitors` fails or any monitor's `GetMonitorInfoW` call fails, so a
/// read failure is never confused with a successful enumeration of zero monitors.
fn enumerate_physical_gdi_monitors() -> Result<Vec<RawEnumMonitor>, String> {
    // SAFETY: the callback matches the `MONITORENUMPROC` ABI and is only invoked
    // synchronously by `EnumDisplayMonitors` below while `lparam` points to the live
    // `GdiMonitorEnumState`.
    unsafe extern "system" fn enum_monitor_cb(
        hmon: HMONITOR,
        _hdc: HDC,
        _lprect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        // SAFETY: `lparam` is the `&mut GdiMonitorEnumState` passed below; it outlives the
        // synchronous enumeration and the callback is not called concurrently.
        let state = unsafe { &mut *(lparam.0 as *mut GdiMonitorEnumState) };
        let mut mi_ex = MONITORINFOEXW::default();
        mi_ex.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: `hmon` is a valid monitor handle supplied by Windows and `mi_ex` has its
        // `cbSize` set; the cast to `*mut MONITORINFO` is valid because `MONITORINFOEXW`
        // starts with `MONITORINFO`, and the structure stays alive for the call.
        let ok = unsafe {
            GetMonitorInfoW(
                hmon,
                (&mut mi_ex as *mut MONITORINFOEXW).cast::<MONITORINFO>(),
            )
            .as_bool()
        };
        if !ok {
            if state.error.is_none() {
                state.error = Some(format!(
                    "GetMonitorInfoW failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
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
        // SAFETY: `mi_ex.szDevice` is the NUL-terminated UTF-16 device name of this monitor
        // and `devmode` has `dmSize` initialised; the call fills `devmode` for the current mode.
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
                // SAFETY: `has_mode` is true, so `EnumDisplaySettingsExW` filled `devmode`
                // for the current display mode and the anonymous union holds the position.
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
            state.monitors.push(RawEnumMonitor {
                device_name,
                is_primary,
                desktop_x,
                desktop_y,
                width,
                height,
                refresh_hz,
                dpi_scale_percent,
                is_virtual_idd: false,
            });
        }
        BOOL::from(true)
    }

    let mut state = GdiMonitorEnumState {
        monitors: Vec::new(),
        error: None,
    };
    // SAFETY: `EnumDisplayMonitors` invokes the callback synchronously on this thread while
    // `state` stays alive and exclusively borrowed; the callback is an `extern "system"` fn
    // with the expected signature.
    let enumerated = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitor_cb),
            LPARAM(&mut state as *mut GdiMonitorEnumState as isize),
        )
    };
    if !enumerated.as_bool() {
        return Err(format!(
            "EnumDisplayMonitors failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    if let Some(error) = state.error {
        return Err(error);
    }
    let mut monitors = state.monitors;
    // Deterministic spatial ordering: primary first if desired or top-to-bottom, left-to-right.
    monitors.sort_by_key(|m| (!m.is_primary, m.desktop_y, m.desktop_x));
    let identities = prismadesk_host::capture_dxgi_wgc::windows_dxgi::classify_gdi_display_devices(
        &monitors
            .iter()
            .map(|monitor| monitor.device_name.clone())
            .collect::<Vec<_>>(),
    );
    for (monitor, identity) in monitors.iter_mut().zip(identities) {
        monitor.is_virtual_idd = identity.is_indirect();
    }
    Ok(monitors)
}

/// Builds the GDI topology from one monitor enumeration result and an optional virtual-screen
/// fallback rectangle `(origin_x, origin_y, width, height)`.
///
/// A successful empty enumeration uses the fallback when the desktop still exists and yields a
/// genuine empty topology otherwise; an enumeration error propagates unchanged.
fn gdi_topology_from_observation(
    adapter_name: &str,
    enumerated: Result<Vec<RawEnumMonitor>, String>,
    virtual_fallback: Option<(i32, i32, u32, u32)>,
    privacy_blank_screen: bool,
) -> Result<DisplayTopology, String> {
    let enumerated = enumerated?;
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
                gpu_adapter_name: adapter_name.to_string(),
                is_primary: m.is_primary || idx == 0,
                is_virtual_idd: m.is_virtual_idd,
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
    } else if let Some((origin_x, origin_y, width, height)) = virtual_fallback {
        displays.push(DisplayDescriptor {
            display_id: 0,
            name: "显示器 1（GDI 抓屏）".into(),
            gpu_adapter_name: adapter_name.to_string(),
            is_primary: true,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x: origin_x,
            desktop_y: origin_y,
            width,
            height,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        });
    }
    // Ensure single primary flag consistency.
    if !displays.is_empty() && !displays.iter().any(|d| d.is_primary) {
        displays[0].is_primary = true;
    }
    Ok(DisplayTopology {
        displays,
        privacy_blank_screen,
    })
}

/// Reads the desktop virtual-screen bounds for the GDI empty-enumeration fallback.
///
/// Returns `None` when no captureable desktop exists (for example after every monitor was
/// removed), which lets the caller report a genuine empty topology instead of fabricating a
/// display.
fn gdi_virtual_screen_fallback() -> Option<(i32, i32, u32, u32)> {
    // SAFETY: `GetSystemMetrics` takes only integer indices and returns plain values.
    unsafe {
        let origin_x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let origin_y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let width = GetSystemMetrics(SM_CXVIRTUALSCREEN) & !1;
        let height = GetSystemMetrics(SM_CYVIRTUALSCREEN) & !1;
        (width >= 2 && height >= 2).then_some((origin_x, origin_y, width as u32, height as u32))
    }
}

/// Per-display cursor fast-path state for the GDI fallback.
///
/// Tracks the last emitted pointer sample, shape hash and keepalive time, and uses
/// [`CursorShapeCache`] to omit repeated cursor bitmaps while refreshing them periodically.
struct GdiCursorState {
    /// Shape hash cache shared with the fast-path wire payload.
    cache: CursorShapeCache,
    /// Last emitted `(relative x, relative y, visible)` sample.
    last_sample: Option<(i32, i32, bool)>,
    /// Hash of the last extracted cursor shape.
    last_shape_hash: Option<u64>,
    /// Raw `HCURSOR` value whose bitmap was last extracted.
    last_cursor_handle: usize,
    /// True once a shape payload was handed to the cache.
    shape_ever_sent: bool,
    /// True once any update was emitted for this display.
    ever_sent: bool,
    /// When the last update was emitted, for the 4 Hz keepalive.
    last_sent_at: Option<Instant>,
}

impl Default for GdiCursorState {
    fn default() -> Self {
        Self {
            cache: CursorShapeCache::new(),
            last_sample: None,
            last_shape_hash: None,
            last_cursor_handle: 0,
            shape_ever_sent: false,
            ever_sent: false,
            last_sent_at: None,
        }
    }
}

impl GdiCursorState {
    /// Low-rate keepalive matching the DXGI cursor fast path (4 Hz).
    const KEEPALIVE_INTERVAL: Duration = Duration::from_millis(250);

    /// Returns `true` when the cursor bitmap must be extracted for `handle`.
    fn needs_shape(&self, handle: usize) -> bool {
        !self.shape_ever_sent || self.last_cursor_handle != handle
    }

    /// Builds the next fast-path cursor update, if one is due.
    ///
    /// `screen_x` and `screen_y` are desktop coordinates; the emitted update carries
    /// coordinates relative to the display origin. `shape` is `Some` only when a fresh bitmap
    /// extraction was requested with [`Self::needs_shape`].
    #[allow(clippy::too_many_arguments)]
    fn update(
        &mut self,
        display_id: u32,
        origin_x: i32,
        origin_y: i32,
        width: i32,
        height: i32,
        screen_x: i32,
        screen_y: i32,
        visible: bool,
        handle: usize,
        shape: Option<CursorShapePayload>,
    ) -> Option<CursorFastUpdate> {
        let rel_x = screen_x.saturating_sub(origin_x);
        let rel_y = screen_y.saturating_sub(origin_y);
        let show = visible
            && screen_x >= origin_x
            && screen_y >= origin_y
            && screen_x < origin_x.saturating_add(width)
            && screen_y < origin_y.saturating_add(height);
        let mut shape_changed = false;
        let mut pending_shape = None;
        if show {
            if let Some(shape) = shape {
                let hash = CursorShapeCache::hash_shape(&shape);
                shape_changed = self.last_shape_hash != Some(hash);
                self.last_shape_hash = Some(hash);
                self.shape_ever_sent = true;
                self.last_cursor_handle = handle;
                pending_shape = Some(shape);
            }
        }
        let moved = self.last_sample != Some((rel_x, rel_y, show));
        let keepalive_due = self.ever_sent
            && self
                .last_sent_at
                .is_none_or(|sent| sent.elapsed() >= Self::KEEPALIVE_INTERVAL);
        if self.ever_sent && !moved && !shape_changed && !keepalive_due {
            return None;
        }
        let update = self
            .cache
            .build_update(display_id as u64, rel_x, rel_y, show, pending_shape);
        self.ever_sent = true;
        self.last_sample = Some((rel_x, rel_y, show));
        self.last_sent_at = Some(Instant::now());
        Some(update)
    }
}

/// Extracts an `HCURSOR` bitmap into the wire cursor shape format via `GetIconInfo` and
/// `GetDIBits`.
///
/// Color cursors become `Rgba8` (icon alpha with the AND mask applied); monochrome cursors keep
/// their raw AND/XOR mask rows as `MonochromeAndXor`.
///
/// # Safety
///
/// `cursor` must be a valid live `HCURSOR` handle obtained from `GetCursorInfo` on the calling
/// thread. The function owns and deletes the two GDI bitmaps returned by `GetIconInfo`.
unsafe fn read_cursor_icon_shape(cursor: *mut c_void) -> Option<CursorShapePayload> {
    unsafe {
        let mut icon = IconInfoRaw {
            f_icon: 0,
            x_hotspot: 0,
            y_hotspot: 0,
            hbm_mask: ptr::null_mut(),
            hbm_color: ptr::null_mut(),
        };
        if GetIconInfo(cursor, &mut icon) == 0 {
            return None;
        }
        let has_color = !icon.hbm_color.is_null();
        let source = if has_color {
            icon.hbm_color
        } else {
            icon.hbm_mask
        };
        let mut bm = BitmapRaw {
            bm_type: 0,
            bm_width: 0,
            bm_height: 0,
            bm_width_bytes: 0,
            bm_planes: 0,
            bm_bits_pixel: 0,
            bm_bits: ptr::null_mut(),
        };
        let got = GetObjectW(
            source,
            std::mem::size_of::<BitmapRaw>() as i32,
            (&mut bm as *mut BitmapRaw).cast::<c_void>(),
        ) != 0;
        let mut result = None;
        if got && bm.bm_width > 0 && bm.bm_height > 0 {
            let width = bm.bm_width as u32;
            let rows = bm.bm_height as u32;
            let hdc = CreateCompatibleDC(ptr::null_mut());
            if !hdc.is_null() {
                let mut bmi = BitmapInfo {
                    header: BitmapInfoHeader {
                        size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                        width: width as i32,
                        height: -(rows as i32),
                        planes: 1,
                        bit_count: 32,
                        compression: BI_RGB,
                        size_image: 0,
                        x_pels_per_meter: 0,
                        y_pels_per_meter: 0,
                        clr_used: 0,
                        clr_important: 0,
                    },
                    colors: [0],
                };
                let mut color = vec![0u8; (width * rows * 4) as usize];
                let color_lines = if has_color {
                    GetDIBits(
                        hdc,
                        icon.hbm_color,
                        0,
                        rows,
                        color.as_mut_ptr().cast::<c_void>(),
                        &mut bmi,
                        DIB_RGB_COLORS,
                    )
                } else {
                    0
                };
                bmi.header.bit_count = 1;
                let mask_stride = width.div_ceil(32) * 4;
                let mut mask = vec![0u8; (mask_stride * rows) as usize];
                let mask_lines = GetDIBits(
                    hdc,
                    icon.hbm_mask,
                    0,
                    rows,
                    mask.as_mut_ptr().cast::<c_void>(),
                    &mut bmi,
                    DIB_RGB_COLORS,
                );
                if has_color && color_lines > 0 && mask_lines > 0 {
                    let mut rgba = Vec::with_capacity((width * rows * 4) as usize);
                    for y in 0..rows {
                        for x in 0..width {
                            let i = ((y * width + x) * 4) as usize;
                            let mask_bit =
                                (mask[(y * mask_stride + x / 8) as usize] >> (7 - (x % 8))) & 1;
                            let alpha = color[i + 3];
                            if alpha == 0 && mask_bit == 0 {
                                rgba.extend_from_slice(&[0, 0, 0, 255]);
                            } else {
                                rgba.extend_from_slice(&[
                                    color[i + 2],
                                    color[i + 1],
                                    color[i],
                                    alpha,
                                ]);
                            }
                        }
                    }
                    result = Some(CursorShapePayload {
                        format: CursorPixelFormat::Rgba8,
                        width: width.min(u16::MAX as u32) as u16,
                        height: rows.min(u16::MAX as u32) as u16,
                        hotspot_x: icon.x_hotspot.min(u16::MAX as u32) as u16,
                        hotspot_y: icon.y_hotspot.min(u16::MAX as u32) as u16,
                        pixels: rgba,
                    });
                } else if !has_color && mask_lines > 0 {
                    result = Some(CursorShapePayload {
                        format: CursorPixelFormat::MonochromeAndXor,
                        width: width.min(u16::MAX as u32) as u16,
                        height: (rows / 2).min(u16::MAX as u32) as u16,
                        hotspot_x: icon.x_hotspot.min(u16::MAX as u32) as u16,
                        hotspot_y: icon.y_hotspot.min(u16::MAX as u32) as u16,
                        pixels: mask,
                    });
                }
                let _ = DeleteDC(hdc);
            }
        }
        if !icon.hbm_mask.is_null() {
            DeleteObject(icon.hbm_mask);
        }
        if !icon.hbm_color.is_null() {
            DeleteObject(icon.hbm_color);
        }
        result
    }
}

/// Assigns stable display IDs to GDI monitors keyed by stable `\\.\DISPLAYx` device names so
/// swapping primary monitors never exchanges display IDs across refreshes.
fn assign_stable_gdi_display_ids(
    table: &mut BTreeMap<String, u32>,
    displays: &mut [DisplayDescriptor],
) {
    let mut used: BTreeSet<u32> = table.values().copied().collect();
    for display in displays.iter_mut() {
        if !is_stable_gdi_device_name(&display.name) {
            continue;
        }
        if let Some(&existing) = table.get(&display.name) {
            display.display_id = existing;
            continue;
        }
        let chosen = if !used.contains(&display.display_id) {
            display.display_id
        } else {
            (0..u32::MAX)
                .find(|candidate| !used.contains(candidate))
                .unwrap_or(display.display_id)
        };
        used.insert(chosen);
        table.insert(display.name.clone(), chosen);
        display.display_id = chosen;
    }
}

/// Captures each physical monitor individually into its own top-down BGRA DIB surface.
struct GdiCapture {
    /// Adapter / encoder description recorded in every `DisplayDescriptor`.
    adapter_name: String,
    /// Desktop DC from `GetDC(null)`, re-obtained after desktop switches and released in `Drop`.
    screen_dc: *mut c_void,
    /// Cached display descriptors from the last `refresh_displays` call.
    displays: Vec<DisplayDescriptor>,
    /// Session-lifetime stable `\\.\DISPLAYx -> display_id` map across primary swaps.
    device_display_ids: RefCell<BTreeMap<String, u32>>,
    /// One DIB surface per `display_id`; created lazily by `capture_display` if missing.
    surfaces: BTreeMap<u32, GdiMonitorSurface>,
    /// Per-display remote-cursor fast-path state.
    cursor_states: BTreeMap<u32, GdiCursorState>,
    /// Single global cursor owner; other displays never publish a competing snapshot.
    active_cursor_display: Option<u32>,
    /// Test-only injected observation returned by `observe_displays` instead of Win32 enumeration.
    #[cfg(test)]
    observed_topology: Option<DisplayTopology>,
    /// Test-only capture verification outcome returned by `verify_gdi_display` instead of BitBlt.
    #[cfg(test)]
    capture_verification: Option<Result<(), String>>,
}

// SAFETY: GDI handles are owned by this value and only used from the media thread.
unsafe impl Send for GdiCapture {}

/// Chooses the sole global cursor update target for one GDI sampling round from the actually
/// active reportable display set.
///
/// A visible pointer inside a reportable display owns the cursor there. Any other position
/// (hidden pointer, or a pointer outside every reportable display such as an unstreamed
/// monitor) falls back only to the previous owner while that owner is still reportable, so the
/// caller can emit one hidden update before releasing ownership. Without a still-reportable
/// previous owner there is no target and no update is published.
fn gdi_cursor_target_display(
    displays: &[DisplayDescriptor],
    reportable: &BTreeSet<u32>,
    active: Option<u32>,
    screen_x: i32,
    screen_y: i32,
    visible: bool,
) -> Option<u32> {
    displays
        .iter()
        .find(|display| {
            reportable.contains(&display.display_id)
                && visible
                && screen_x >= display.desktop_x
                && screen_y >= display.desktop_y
                && screen_x < display.desktop_x.saturating_add(display.width as i32)
                && screen_y < display.desktop_y.saturating_add(display.height as i32)
        })
        .map(|display| display.display_id)
        .or_else(|| active.filter(|id| reportable.contains(id)))
}

impl GdiCapture {
    /// Creates the desktop DC and captures the initial display layout.
    ///
    /// The process is made per-monitor DPI aware (v2) so capture and coordinate mapping use
    /// physical pixels. Monitor surfaces are allocated lazily by `configure_track` or
    /// `capture_display`, so the surface map always mirrors the active reportable display set
    /// instead of every attached monitor.
    ///
    /// # Errors
    ///
    /// Returns an error when `GetDC` fails, when no display is present or the session has no
    /// captureable desktop, or when a monitor surface cannot be created.
    fn new(adapter_name: &str) -> Result<Self, String> {
        // SAFETY: `SetProcessDpiAwarenessContext` and `GetDC(null)` are plain Win32 calls; the
        // returned DC is null-checked and stored in `this` whose `Drop` releases it. On the
        // early error path below the DC is released before being nulled.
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
                device_display_ids: RefCell::new(BTreeMap::new()),
                surfaces: BTreeMap::new(),
                cursor_states: BTreeMap::new(),
                active_cursor_display: None,
                #[cfg(test)]
                observed_topology: None,
                #[cfg(test)]
                capture_verification: None,
            };
            let topo = this.refresh_displays()?;
            if topo.displays.is_empty() {
                ReleaseDC(ptr::null_mut(), this.screen_dc);
                this.screen_dc = ptr::null_mut();
                return Err("没有可抓取的桌面（当前会话可能没有显示设备）".into());
            }
            Ok(this)
        }
    }

    /// Enumerates every physical monitor individually with its native resolution and real
    /// `dmDisplayFrequency` refresh rate (`EnumDisplayMonitors` + `GetMonitorInfoW` +
    /// `EnumDisplaySettingsExW(ENUM_CURRENT_SETTINGS)`), falling back to virtual-screen metrics
    /// only if no physical monitor handle is returned.
    ///
    /// Display ids are the enumeration indices; an empty device name becomes a numbered label,
    /// and the first display is forced primary if none is flagged. This observation does not
    /// modify the cached display list or surfaces. Enumeration or callback read failures return
    /// an error; a successful empty enumeration with no captureable desktop is a genuine empty
    /// topology.
    fn observe_displays(&self) -> Result<DisplayTopology, String> {
        #[cfg(test)]
        if let Some(observed) = &self.observed_topology {
            return Ok(observed.clone());
        }
        let mut topology = gdi_topology_from_observation(
            &self.adapter_name,
            enumerate_physical_gdi_monitors(),
            gdi_virtual_screen_fallback(),
            PRIVACY_BLANK_ACTIVE.load(Ordering::Acquire),
        )?;
        assign_stable_gdi_display_ids(
            &mut self.device_display_ids.borrow_mut(),
            &mut topology.displays,
        );
        Ok(topology)
    }

    /// Enumerates physical monitors and replaces the cached display list with the result.
    fn refresh_displays(&mut self) -> Result<DisplayTopology, String> {
        let topology = self.observe_displays()?;
        self.displays = topology.displays.clone();
        Ok(topology)
    }

    /// Applies a merged topology to the cached physical descriptors, surfaces and cursor state.
    ///
    /// Virtual IDD outputs are skipped because GDI capture only targets physical monitors.
    /// Existing surfaces are reused when geometry is unchanged and replaced otherwise; surfaces
    /// and cursor state of disappeared physical monitors are released immediately so stale GDI
    /// bindings are not kept until the next bind or session end. Newly attached outputs are
    /// recorded in the cached descriptor list without preallocating a surface: configure_track
    /// and capture_display allocate it lazily once the session selects the display.
    fn apply_physical_topology(&mut self, topology: &DisplayTopology) {
        let displays: Vec<DisplayDescriptor> = topology
            .displays
            .iter()
            .filter(|display| !display.is_virtual_idd)
            .cloned()
            .collect();
        let physical_ids: BTreeSet<u32> =
            displays.iter().map(|display| display.display_id).collect();
        self.surfaces
            .retain(|display_id, _| physical_ids.contains(display_id));
        self.cursor_states
            .retain(|display_id, _| physical_ids.contains(display_id));
        if self
            .active_cursor_display
            .is_some_and(|id| !physical_ids.contains(&id))
        {
            self.active_cursor_display = None;
        }
        self.displays = displays.clone();
        for descriptor in &displays {
            // Only keep surfaces of displays that already had one (for example an already
            // configured track resized by the change). A newly attached, not yet configured
            // display allocates its DIB surface lazily in configure_track/capture_display.
            if !self.surfaces.contains_key(&descriptor.display_id) {
                continue;
            }
            if let Err(error) = self.ensure_surface(
                descriptor.display_id,
                descriptor.desktop_x,
                descriptor.desktop_y,
                descriptor.width as i32,
                descriptor.height as i32,
            ) {
                warn!(
                    display_id = descriptor.display_id,
                    %error,
                    "GDI display surface update failed after physical topology change"
                );
            }
        }
    }

    /// Returns a clone of the cached display list with the current privacy blank flag.
    fn topology(&self) -> DisplayTopology {
        DisplayTopology {
            displays: self.displays.clone(),
            privacy_blank_screen: PRIVACY_BLANK_ACTIVE.load(Ordering::Acquire),
        }
    }

    /// Ensures the surface for `display_id` exists with the given even-rounded size and origin.
    ///
    /// An existing surface of the same size is reused and only its desktop origin is updated;
    /// otherwise a new surface is created and replaces the old one.
    ///
    /// # Errors
    ///
    /// Returns an error when the new DIB surface cannot be created.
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

    /// Drops the surface of `display_id`, releasing its GDI objects.
    fn remove_surface(&mut self, display_id: u32) {
        self.surfaces.remove(&display_id);
        self.cursor_states.remove(&display_id);
    }

    /// Reads the live Win32 cursor once for the media tick and returns the next fast-path
    /// update for the actually active reportable display set.
    ///
    /// The `display_id` argument is intentionally ignored: GDI samples the single global Win32
    /// cursor and chooses the target from the configured (surface-backed) display set, so
    /// moving from a streamed display to an unstreamed one emits one hidden update to the
    /// previous owner instead of leaving a stale visible cursor on it. Coordinates are relative
    /// to the target display desktop origin. The returned update feeds the remote cursor
    /// overlay; the cursor is never painted into the captured BGRA frame.
    fn take_cursor_update(&mut self, _display_id: u32) -> Option<CursorFastUpdate> {
        let mut info = CursorInfoRaw {
            cb_size: std::mem::size_of::<CursorInfoRaw>() as u32,
            flags: 0,
            hcursor: ptr::null_mut(),
            pt_screen_x: 0,
            pt_screen_y: 0,
        };
        // SAFETY: `info` is a valid `CURSORINFO` local with its size set and receives the live
        // cursor handle, flags and screen position.
        if unsafe { GetCursorInfo(&mut info) } == 0 {
            return None;
        }
        let visible = (info.flags & CURSOR_SHOWING_BIT) != 0 && !info.hcursor.is_null();
        let handle = info.hcursor as usize;
        let cursor_handle = info.hcursor;
        let (screen_x, screen_y) = (info.pt_screen_x, info.pt_screen_y);
        self.sample_cursor_update(visible, screen_x, screen_y, handle, |_| {
            // SAFETY: `cursor_handle` came from `GetCursorInfo` on this thread and remains valid
            // for this sampling round; the helper deletes both GDI bitmaps before returning.
            if visible {
                unsafe { read_cursor_icon_shape(cursor_handle) }
            } else {
                None
            }
        })
    }

    /// Applies one sampled cursor observation to the reportable display set and owner state.
    ///
    /// Pure over its inputs so tests exercise owner handoff without reading the live desktop
    /// cursor. `read_shape` is invoked at most once, only for a visible inside pointer whose
    /// shape is not cached.
    fn sample_cursor_update<F>(
        &mut self,
        visible: bool,
        screen_x: i32,
        screen_y: i32,
        handle: usize,
        read_shape: F,
    ) -> Option<CursorFastUpdate>
    where
        F: FnOnce(usize) -> Option<CursorShapePayload>,
    {
        // A closed track removes its surface; drop an owner that can no longer be reported.
        if self
            .active_cursor_display
            .is_some_and(|display_id| !self.surfaces.contains_key(&display_id))
        {
            self.active_cursor_display = None;
        }
        let reportable: BTreeSet<u32> = self.surfaces.keys().copied().collect();
        let target_display = gdi_cursor_target_display(
            &self.displays,
            &reportable,
            self.active_cursor_display,
            screen_x,
            screen_y,
            visible,
        )?;
        let display = self
            .displays
            .iter()
            .find(|display| display.display_id == target_display)?
            .clone();
        let (origin_x, origin_y, width, height) = (
            display.desktop_x,
            display.desktop_y,
            display.width as i32,
            display.height as i32,
        );
        let owner_changed = self.active_cursor_display != Some(target_display);
        let inside = visible
            && screen_x >= origin_x
            && screen_y >= origin_y
            && screen_x < origin_x.saturating_add(width)
            && screen_y < origin_y.saturating_add(height);
        let state = self.cursor_states.entry(target_display).or_default();
        if owner_changed {
            state.last_sample = None;
        }
        let shape = if inside && state.needs_shape(handle) {
            read_shape(handle)
        } else {
            None
        };
        let update = state.update(
            target_display,
            origin_x,
            origin_y,
            width,
            height,
            screen_x,
            screen_y,
            visible,
            handle,
            shape,
        );
        if update.is_some() {
            // A visible inside update takes ownership; a hidden update (pointer left the
            // reportable set or became invisible) releases the previous owner after being sent
            // once so later ticks never emit keepalive hidden updates forever.
            self.active_cursor_display = if inside { Some(target_display) } else { None };
        }
        update
    }

    /// Copies the desktop region of `display_id` into its DIB surface.
    ///
    /// Returns the raw BGRA pixels as a top-down slice of `width * height * 4` bytes. The
    /// surface is created on demand from the cached display list if it is missing. The copy is
    /// a `BitBlt` with `SRCCOPY | CAPTUREBLT`. When the first attempt fails, the calling thread
    /// is switched to the current input desktop and `screen_dc` is re-obtained once before
    /// retrying, covering desktop transitions such as UAC prompts, lock/unlock and `tscon`
    /// console reattach.
    ///
    /// # Errors
    ///
    /// Returns a Chinese user-visible error when no surface exists for `display_id` or when
    /// capture still fails after the desktop rebind (for example a disconnected RDP session,
    /// a UAC prompt or the lock screen leaves no accessible desktop).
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

        // SAFETY: `mem_dc`, `self.screen_dc` and the destination DIB are live GDI objects; the
        // destination rectangle lies inside the DIB sized by `ensure_surface`.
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
            // SAFETY: the desktop handle returned by `OpenInputDesktop` is null-checked before
            // use, closed immediately after the thread is attached, and the cached DC is
            // released before being replaced with a fresh null-checked `GetDC`.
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
        // The hardware cursor is intentionally not composited into the video frame: the GDI
        // path reports it through the remote cursor overlay (`take_cursor`) so the local cursor
        // and the remote overlay never appear together.
        let surface = self.surfaces.get(&display_id).expect("surface exists");
        let len = surface.width as usize * surface.height as usize * 4;
        // SAFETY: the DIB section owns `len` bytes that stay mapped until the bitmap is deleted.
        Ok(unsafe { std::slice::from_raw_parts(surface.bits, len) })
    }
}

impl Drop for GdiCapture {
    fn drop(&mut self) {
        // Release surfaces first so their memory DCs and bitmaps are gone before the desktop DC.
        self.surfaces.clear();
        if !self.screen_dc.is_null() {
            // SAFETY: `screen_dc` was obtained from `GetDC(null)` (a null HWND) and has not
            // been released yet because nulling it always accompanies `ReleaseDC`.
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
///
/// Runs an external ffmpeg process with `libx264` (ultrafast, zero latency, no B-frames). A
/// reader thread drains its stdout through an `AccessUnitSplitter` and sends completed
/// access units together with their keyframe flag over a channel; `encode` drains that
/// channel without blocking and assigns `frame_id`s in output order.
struct FfmpegEncoder {
    /// Path of the resolved ffmpeg executable, kept to restart the process.
    ffmpeg: PathBuf,
    /// The ffmpeg child process; killed and reaped in `shutdown` if it does not exit alone.
    child: Child,
    /// Pipe to ffmpeg's stdin, which receives raw BGRA frames.
    stdin: ChildStdin,
    /// Completed access units `(Annex-B bitstream, is_keyframe)` from the reader thread.
    frames: std_mpsc::Receiver<(Bytes, bool)>,
    /// Frame width in pixels.
    width: u32,
    /// Frame height in pixels.
    height: u32,
    /// Frame rate in frames per second, clamped to `15..=360` when spawned.
    fps: u16,
    /// Target bitrate in kbit/s, clamped to `500..=500_000` when spawned.
    kbps: u32,
    /// Frame id assigned to the next access unit taken from `frames`.
    next_frame_id: u32,
}

impl FfmpegEncoder {
    /// Spawns ffmpeg encoding raw BGRA from stdin to Annex-B H.264 on stdout.
    ///
    /// `fps` is clamped to `15..=360` and `kbps` to `500..=500_000`. The GOP and minimum
    /// keyframe interval are both one second (`fps`), scenecut is disabled, and SPS/PPS are
    /// repeated on every IDR so a decoder can join at any keyframe. A named reader thread
    /// (`prisma-x264-reader`) splits stdout into access units using an `AccessUnitSplitter`.
    /// ffmpeg's stderr is inherited by the host process.
    ///
    /// # Errors
    ///
    /// Returns an error when the ffmpeg process cannot be started or the reader thread cannot
    /// be spawned.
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

    /// Last 1-based frame id emitted by this encoder (`0` before the first output).
    fn last_frame_id(&self) -> u32 {
        self.next_frame_id.wrapping_sub(1)
    }

    /// Sets the 1-based frame id assigned to the next completed access unit.
    fn set_next_frame_id(&mut self, next_frame_id: u32) {
        self.next_frame_id = next_frame_id;
    }

    /// Restarts the ffmpeg process so the next frame is an IDR, keeping the frame id counter.
    ///
    /// # Errors
    ///
    /// Returns an error when the replacement process cannot be started.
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
    ///
    /// Writes the whole frame to ffmpeg's stdin (blocking until the pipe accepts it), then
    /// drains the reader channel without blocking. Each returned frame uses substream 0,
    /// H.264 4:2:0, a wrapping `frame_id`, and the elapsed write time as `host_encode_us`.
    /// Because output is read asynchronously, a frame may be returned a call or more after it
    /// was written.
    ///
    /// # Errors
    ///
    /// Returns an error when writing to ffmpeg's stdin fails (the process has exited).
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

    /// Flushes pending input and stops the ffmpeg process.
    ///
    /// Waits up to 300 ms (polling every 10 ms) for ffmpeg to exit on its own, then kills and
    /// reaps it. Safe to call from `Drop` and before a restart.
    fn shutdown(&mut self) {
        // Give ffmpeg a short chance to exit after the last input; kill it if it does not.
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
    /// Stops the ffmpeg child process.
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::AtomicUsize;
    use std::sync::{Arc, Mutex};

    use prismadesk_host::capture_dxgi_wgc::windows_dxgi::GdiDisplayIdentity;
    use prismadesk_host::capture_dxgi_wgc::{
        BatchDisplayBinding, BoundDisplayIdentity, CaptureError, CapturedFrame,
        CapturedPixelSource, PhysicalTopologyRefresh,
    };
    use prismadesk_host::encode_nvenc::{
        EncodedFrameOutput, EncoderError, ReferenceInvalidationRecord, VideoEncoderBackend,
    };

    #[test]
    fn gdi_physical_resize_succeeds_beside_identified_indirect_output() {
        let physical = batch_test_descriptor(0, r"\\.\DISPLAY1", false);
        let indirect = batch_test_descriptor(1, r"\\.\DISPLAY2", true);
        // Production GDI enumeration marks recognised indirect outputs as `is_virtual_idd: true`
        // (`identity.is_indirect()`), so the earlier assumption that production GDI always
        // reports `false` and this topology is unreachable does not hold: an identified indirect
        // output beside a physical monitor is reachable (only Create/Remove/Match/Reconcile are
        // rejected by `check_gdi_virtual_display_permission`). This fixture pins the identity
        // predicate for that topology: `gdi_observation_matches_expected_identities` skips
        // virtual expected outputs and only constrains non-virtual expected identities, while
        // `validated = actual` keeps the device from the OS snapshot but drops the expected
        // virtual-marker semantics because the predicate never checks them.
        let initial = DisplayTopology {
            displays: vec![physical.clone(), indirect],
            privacy_blank_screen: false,
        };
        let mut resized_physical = physical;
        resized_physical.width = 1280;
        resized_physical.height = 720;
        let mut moved_indirect = initial.displays[1].clone();
        moved_indirect.desktop_x = 1280;
        let observed = DisplayTopology {
            displays: vec![resized_physical, moved_indirect],
            privacy_blank_screen: false,
        };
        let gdi = GdiCapture {
            adapter_name: "test-gdi".into(),
            screen_dc: ptr::null_mut(),
            displays: initial.displays.clone(),
            device_display_ids: RefCell::new(BTreeMap::new()),
            surfaces: BTreeMap::new(),
            cursor_states: BTreeMap::new(),
            active_cursor_display: None,
            observed_topology: Some(observed.clone()),
            capture_verification: Some(Ok(())),
        };
        let mut input = Win32InputInjector::new().with_dry_run(true);
        input.mapper_mut().update_from_topology(&initial);
        let mut backend = WinBackend {
            capture: Capture::Gdi(gdi),
            gpu: GpuCapabilityProfile {
                adapter_name: "test-gdi".into(),
                ..GpuCapabilityProfile::detect_from_adapter_name("software")
            },
            d3d11_device: ptr::null_mut(),
            topology: initial.clone(),
            virtual_display: RefCell::new(
                VirtualDisplayController::new(initial.clone()).with_dry_run(true),
            ),
            software: SoftwareEncoder::Mf,
            tracks: BTreeMap::new(),
            latest_cursor: BTreeMap::new(),
            last_visible_cursor_surface: None,
            keyframe_recovery: KeyframeRecovery::new(),
            quality_reports: BTreeMap::new(),
            profiles: BTreeMap::new(),
            gdi_last_frame_ids: BTreeMap::new(),
            input: Arc::new(parking_lot::Mutex::new(input)),
            power: PowerManager::new(true),
            clipboard: Arc::new(parking_lot::Mutex::new(
                WinClipboardManager::new().with_dry_run(true),
            )),
            paste_cache: Arc::new(parking_lot::Mutex::new(
                prismadesk_host::clipboard_paste::PasteRequestCache::new(),
            )),
            emergency_release_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            audio: None,
            audio_enabled: false,
            pending_dxgi_observation_id: None,
            _dry_run: true,
            ffmpeg: None,
        };

        let topology = backend
            .apply_virtual_display(VirtualDisplayCommand::ResizeMonitor {
                display_id: 0,
                width: 1280,
                height: 720,
                refresh_hz: 60,
                dpi_scale_percent: 100,
            })
            .expect("a physical GDI resize beside an identified indirect output must succeed");
        assert_eq!(topology.displays.len(), 2);
        let resized = topology
            .displays
            .iter()
            .find(|display| display.display_id == 0)
            .expect("resized physical display");
        assert_eq!(
            (resized.width, resized.height, resized.is_virtual_idd),
            (1280, 720, false)
        );
        let indirect_after = topology
            .displays
            .iter()
            .find(|display| display.display_id == 1)
            .expect("indirect output stays advertised");
        assert!(indirect_after.is_virtual_idd);
        assert_eq!(indirect_after.desktop_x, 1280);
        assert_eq!(
            topology.displays, observed.displays,
            "the host commits the refreshed OS generation"
        );
        assert_eq!(
            backend.topology().displays,
            topology.displays,
            "the host topology must match the successful command result so it is broadcast"
        );
        assert_eq!(
            backend.virtual_display.borrow().topology().displays,
            topology.displays
        );
        assert!(backend.take_display_mapping_report().is_none());

        let mut without_physical = observed.clone();
        without_physical
            .displays
            .retain(|display| display.display_id != 0);
        assert!(!gdi_observation_matches_expected_identities(
            &topology,
            &without_physical
        ));
        assert!(gdi_observation_matches_expected_identities(
            &topology, &observed
        ));
        assert!(gdi_observation_has_stable_identities(&observed));
    }

    #[cfg(debug_assertions)]
    #[test]
    fn dxgi_unconfirmed_resize_is_harmless_and_keeps_host_topology_consistent() {
        let observed = Arc::new(Mutex::new(FakeDxgiCapture::empty_topology()));
        let (capture, _capture_calls, refresh_calls) =
            FakeDxgiCapture::with_observed_topology(None, Arc::clone(&observed));
        let calls = Arc::new(Mutex::new(FakeNvencCalls::default()));
        let mut backend = dxgi_test_backend(capture, Arc::clone(&calls), false);
        let created = backend
            .apply_virtual_display(VirtualDisplayCommand::CreateMonitor {
                width: 1280,
                height: 720,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                hdr: false,
                for_seamless_sandbox: false,
            })
            .expect("dry-run owned virtual create");
        assert!(
            created
                .displays
                .iter()
                .any(|display| display.display_id == 100)
        );

        // Switch the host and controller to the real non-dry-run DXGI verification path while
        // keeping the owned output created above. The fake OS observation still enumerates
        // output 100 at its last confirmed mode.
        backend._dry_run = false;
        let placeholder_topology = backend.topology().clone();
        let controller = std::mem::replace(
            &mut backend.virtual_display,
            RefCell::new(VirtualDisplayController::new(placeholder_topology)),
        )
        .into_inner()
        .with_dry_run(false);
        backend.virtual_display = RefCell::new(controller);
        assert!(!backend.virtual_display.borrow().is_dry_run());
        let before = backend.topology().clone();
        assert!(
            before
                .displays
                .iter()
                .any(|display| display.display_id == 100 && display.width == 1280)
        );
        *observed.lock().unwrap() = before.clone();

        backend
            .virtual_display
            .borrow_mut()
            .push_forced_idd_outcome(
                prismadesk_host::idd_client::IddCommandOutcome::WrittenUnverified(
                    "resize timeout".into(),
                ),
            );
        let error = backend
            .apply_virtual_display(VirtualDisplayCommand::ResizeMonitor {
                display_id: 100,
                width: 800,
                height: 600,
                refresh_hz: 60,
                dpi_scale_percent: 100,
            })
            .expect_err("an unconfirmed resize must return a harmless error");
        assert!(error.contains("IDD resize was not confirmed"), "{error}");
        assert!(error.contains("WrittenUnverified"), "{error}");
        assert!(error.contains("resize timeout"), "{error}");
        assert!(
            observed
                .lock()
                .unwrap()
                .displays
                .iter()
                .any(|display| display.display_id == 100 && display.width == 1280),
            "the fake OS observation still contains output 100"
        );
        assert_eq!(
            backend.topology().displays,
            before.displays,
            "the host topology keeps output 100 at its last confirmed mode"
        );
        assert_eq!(
            backend.virtual_display.borrow().topology().displays,
            backend.topology().displays,
            "controller and host topology must stay identical"
        );
        assert!(backend.virtual_display.borrow().owns_display(100));
        assert_eq!(
            refresh_calls.load(Ordering::SeqCst),
            0,
            "an unconfirmed resize must fail before any DXGI refresh retry loop"
        );
        assert!(backend.take_display_mapping_report().is_none());

        // The next command succeeds: output 100 resizes to the mode the OS now reports.
        backend
            .virtual_display
            .borrow_mut()
            .push_forced_idd_outcome(prismadesk_host::idd_client::IddCommandOutcome::Applied(
                prismadesk_host::idd_client::IddControlResponse {
                    op: "resize_owned".into(),
                    display_id: 100,
                    ok: true,
                    has_os_identity: false,
                    ..Default::default()
                },
            ));
        {
            let mut obs = observed.lock().unwrap();
            let display_100 = obs
                .displays
                .iter_mut()
                .find(|display| display.display_id == 100)
                .expect("observed output 100");
            display_100.width = 1024;
            display_100.height = 640;
        }
        let resized = backend
            .apply_virtual_display(VirtualDisplayCommand::ResizeMonitor {
                display_id: 100,
                width: 1024,
                height: 640,
                refresh_hz: 60,
                dpi_scale_percent: 100,
            })
            .expect("the next IDD command must succeed after an unconfirmed resize");
        let resized_100 = resized
            .displays
            .iter()
            .find(|display| display.display_id == 100)
            .expect("resized output 100 stays advertised");
        assert_eq!((resized_100.width, resized_100.height), (1024, 640));
        assert_eq!(
            backend.topology().displays,
            resized.displays,
            "host topology matches the successful command result"
        );
        assert_eq!(
            backend.virtual_display.borrow().topology().displays,
            resized.displays,
            "controller topology matches the host topology"
        );
        assert_eq!(
            refresh_calls.load(Ordering::SeqCst),
            2,
            "one identification refresh plus one final generation read-back"
        );
        assert!(backend.take_display_mapping_report().is_none());
    }

    #[cfg(debug_assertions)]
    #[test]
    fn dxgi_unconfirmed_resize_reconciles_observed_mode_on_next_command() {
        let observed = Arc::new(Mutex::new(FakeDxgiCapture::empty_topology()));
        let (capture, _capture_calls, refresh_calls) =
            FakeDxgiCapture::with_observed_topology(None, Arc::clone(&observed));
        let calls = Arc::new(Mutex::new(FakeNvencCalls::default()));
        let mut backend = dxgi_test_backend(capture, Arc::clone(&calls), false);
        let created = backend
            .apply_virtual_display(VirtualDisplayCommand::CreateMonitor {
                width: 1280,
                height: 720,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                hdr: false,
                for_seamless_sandbox: false,
            })
            .expect("dry-run owned virtual create");
        assert!(
            created
                .displays
                .iter()
                .any(|display| display.display_id == 100)
        );

        // Switch the host and controller to the real non-dry-run DXGI verification path while
        // keeping the owned output created above.
        backend._dry_run = false;
        let placeholder_topology = backend.topology().clone();
        let controller = std::mem::replace(
            &mut backend.virtual_display,
            RefCell::new(VirtualDisplayController::new(placeholder_topology)),
        )
        .into_inner()
        .with_dry_run(false);
        backend.virtual_display = RefCell::new(controller);
        let before = backend.topology().clone();
        *observed.lock().unwrap() = before.clone();

        backend
            .virtual_display
            .borrow_mut()
            .push_forced_idd_outcome(
                prismadesk_host::idd_client::IddCommandOutcome::WrittenUnverified(
                    "resize timeout".into(),
                ),
            );
        let error = backend
            .apply_virtual_display(VirtualDisplayCommand::ResizeMonitor {
                display_id: 100,
                width: 800,
                height: 600,
                refresh_hz: 60,
                dpi_scale_percent: 100,
            })
            .expect_err("an unconfirmed resize must return a harmless error");
        assert!(error.contains("IDD resize was not confirmed"), "{error}");
        assert_eq!(backend.topology().displays, before.displays);
        assert_eq!(refresh_calls.load(Ordering::SeqCst), 0);

        // Simulate the driver having applied the unconfirmed resize and recreated the output
        // under a new device name: the fake DXGI observation now reports output 100 at 800x600
        // with a changed device name.
        {
            let mut obs = observed.lock().unwrap();
            let display_100 = obs
                .displays
                .iter_mut()
                .find(|display| display.display_id == 100)
                .expect("observed output 100");
            display_100.name = "PRISMA_IDD_100_RENUMBERED".into();
            display_100.width = 800;
            display_100.height = 600;
            let mut virtual_101 = win_test_virtual_descriptor(101, 1280 + 800);
            virtual_101.width = 1024;
            virtual_101.height = 768;
            obs.displays.push(virtual_101);
        }
        backend
            .virtual_display
            .borrow_mut()
            .push_forced_idd_outcome(prismadesk_host::idd_client::IddCommandOutcome::Applied(
                prismadesk_host::idd_client::IddControlResponse {
                    op: "create_owned".into(),
                    display_id: 101,
                    ok: true,
                    has_os_identity: false,
                    ..Default::default()
                },
            ));
        let reconciled = backend
            .apply_virtual_display(VirtualDisplayCommand::CreateMonitor {
                width: 1024,
                height: 768,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                hdr: false,
                for_seamless_sandbox: false,
            })
            .expect("the next IDD command must succeed after an unconfirmed resize");
        let display_100 = reconciled
            .displays
            .iter()
            .find(|display| display.display_id == 100)
            .expect("output 100 stays advertised");
        assert_eq!(
            (
                display_100.name.as_str(),
                display_100.width,
                display_100.height,
            ),
            ("PRISMA_IDD_100_RENUMBERED", 800, 600),
            "the controller adopts the observed device name and mode on the next successful command"
        );
        assert!(
            reconciled
                .displays
                .iter()
                .any(|display| display.display_id == 101
                    && display.width == 1024
                    && display.height == 768)
        );
        assert_eq!(
            backend.topology().displays,
            reconciled.displays,
            "host topology matches the successful command result"
        );
        assert_eq!(
            backend.virtual_display.borrow().topology().displays,
            reconciled.displays,
            "controller topology matches the host topology and adopted identity and mode"
        );
        assert_eq!(
            refresh_calls.load(Ordering::SeqCst),
            2,
            "one identification refresh plus one final generation read-back, not a 10x retry storm"
        );
        assert!(backend.take_display_mapping_report().is_none());
        assert!(
            backend
                .virtual_display
                .borrow()
                .idd_output_ids_match_actual(&observed.lock().unwrap().clone())
        );

        // The marker was cleared by the commit, so the strict mode requirement is active again.
        let mut stale_observed = observed.lock().unwrap().clone();
        let stale_100 = stale_observed
            .displays
            .iter_mut()
            .find(|display| display.display_id == 100)
            .expect("observed output 100");
        stale_100.width = 1280;
        stale_100.height = 720;
        assert!(
            !backend
                .virtual_display
                .borrow()
                .idd_output_ids_match_actual(&stale_observed)
        );
    }

    #[cfg(debug_assertions)]
    #[test]
    fn dxgi_unconfirmed_resize_reconciles_observed_absence_on_next_command() {
        let observed = Arc::new(Mutex::new(FakeDxgiCapture::empty_topology()));
        let (capture, _capture_calls, refresh_calls) =
            FakeDxgiCapture::with_observed_topology(None, Arc::clone(&observed));
        let calls = Arc::new(Mutex::new(FakeNvencCalls::default()));
        let mut backend = dxgi_test_backend(capture, Arc::clone(&calls), false);
        let created = backend
            .apply_virtual_display(VirtualDisplayCommand::CreateMonitor {
                width: 1280,
                height: 720,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                hdr: false,
                for_seamless_sandbox: false,
            })
            .expect("dry-run owned virtual create");
        assert!(
            created
                .displays
                .iter()
                .any(|display| display.display_id == 100)
        );

        // Switch the host and controller to the real non-dry-run DXGI verification path while
        // keeping the owned output created above.
        backend._dry_run = false;
        let placeholder_topology = backend.topology().clone();
        let controller = std::mem::replace(
            &mut backend.virtual_display,
            RefCell::new(VirtualDisplayController::new(placeholder_topology)),
        )
        .into_inner()
        .with_dry_run(false);
        backend.virtual_display = RefCell::new(controller);
        let before = backend.topology().clone();
        *observed.lock().unwrap() = before.clone();

        backend
            .virtual_display
            .borrow_mut()
            .push_forced_idd_outcome(
                prismadesk_host::idd_client::IddCommandOutcome::WrittenUnverified(
                    "resize timeout".into(),
                ),
            );
        let error = backend
            .apply_virtual_display(VirtualDisplayCommand::ResizeMonitor {
                display_id: 100,
                width: 800,
                height: 600,
                refresh_hz: 60,
                dpi_scale_percent: 100,
            })
            .expect_err("an unconfirmed resize must return a harmless error");
        assert!(error.contains("IDD resize was not confirmed"), "{error}");
        assert_eq!(backend.topology().displays, before.displays);
        assert_eq!(refresh_calls.load(Ordering::SeqCst), 0);

        // Simulate the driver having departed output 100 without a replacement arrival: the
        // fake DXGI observation no longer enumerates it while a follow-up create is reported
        // as arrived.
        {
            let mut obs = observed.lock().unwrap();
            obs.displays.retain(|display| display.display_id != 100);
            let mut virtual_101 = win_test_virtual_descriptor(101, 1280);
            virtual_101.width = 1024;
            virtual_101.height = 768;
            obs.displays.push(virtual_101);
        }
        backend
            .virtual_display
            .borrow_mut()
            .push_forced_idd_outcome(prismadesk_host::idd_client::IddCommandOutcome::Applied(
                prismadesk_host::idd_client::IddControlResponse {
                    op: "create_owned".into(),
                    display_id: 101,
                    ok: true,
                    has_os_identity: false,
                    ..Default::default()
                },
            ));
        let reconciled = backend
            .apply_virtual_display(VirtualDisplayCommand::CreateMonitor {
                width: 1024,
                height: 768,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                hdr: false,
                for_seamless_sandbox: false,
            })
            .expect(
                "the next IDD command must succeed when a marked display is absent from the OS",
            );
        assert!(
            reconciled
                .displays
                .iter()
                .all(|display| display.display_id != 100),
            "the absent marked display leaves the topology: {reconciled:?}"
        );
        assert!(
            reconciled
                .displays
                .iter()
                .any(|display| display.display_id == 101
                    && display.width == 1024
                    && display.height == 768)
        );
        assert_eq!(
            backend.topology().displays,
            reconciled.displays,
            "host topology matches the successful command result"
        );
        assert_eq!(
            backend.virtual_display.borrow().topology().displays,
            reconciled.displays,
            "controller topology drops the absent marked display and matches the host"
        );
        assert!(
            !backend
                .virtual_display
                .borrow()
                .topology()
                .displays
                .iter()
                .any(|display| display.display_id == 100)
        );
        assert_eq!(
            refresh_calls.load(Ordering::SeqCst),
            2,
            "one identification refresh plus one final generation read-back, not a 10x retry storm"
        );
        assert!(backend.take_display_mapping_report().is_none());

        // The marker was cleared by the commit: if the OS later enumerates output 100 again it
        // is an unexpected virtual output and the strict check rejects it.
        let mut observed_with_100 = observed.lock().unwrap().clone();
        observed_with_100.displays.push(
            before
                .displays
                .iter()
                .find(|display| display.display_id == 100)
                .cloned()
                .expect("pre-resize output 100"),
        );
        assert!(
            !backend
                .virtual_display
                .borrow()
                .idd_output_ids_match_actual(&observed_with_100)
        );
    }
    #[cfg(windows)]
    #[test]
    fn dxgi_physical_identity_refusal_leaves_host_and_controller_topology_unchanged() {
        let (capture, _capture_calls) = FakeDxgiCapture::static_desktop(None);
        let calls = Arc::new(Mutex::new(FakeNvencCalls::default()));
        let mut backend = dxgi_test_backend(capture, Arc::clone(&calls), false);
        let before = backend.topology().clone();
        backend._dry_run = false;
        backend.virtual_display = RefCell::new(VirtualDisplayController::new(before.clone()));
        assert!(!backend.virtual_display.borrow().is_dry_run());
        let error = backend
            .apply_virtual_display(VirtualDisplayCommand::ResizeMonitor {
                display_id: 0,
                width: 1024,
                height: 768,
                refresh_hz: 60,
                dpi_scale_percent: 100,
            })
            .expect_err("an unverified physical identity must be refused before any mode change");
        assert!(
            error.contains("physical display identity verification failed"),
            "{error}"
        );
        assert_eq!(backend.topology().displays, before.displays);
        assert_eq!(
            backend.virtual_display.borrow().topology().displays,
            before.displays
        );
        assert!(backend.take_display_mapping_report().is_none());
    }

    fn batch_test_descriptor(id: u32, name: &str, is_virtual_idd: bool) -> DisplayDescriptor {
        DisplayDescriptor {
            display_id: id,
            name: name.into(),
            gpu_adapter_name: if is_virtual_idd {
                "PrismaDesk Indirect Display Driver (IDD)".into()
            } else {
                "Test GPU".into()
            },
            is_primary: id == 0,
            is_virtual_idd,
            is_seamless_sandbox: false,
            desktop_x: if id == 0 { 0 } else { 1920 },
            desktop_y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        }
    }

    fn batch_test_identity(display: &DisplayDescriptor) -> BoundDisplayIdentity {
        BoundDisplayIdentity {
            display_id: display.display_id,
            adapter_luid_high: 0,
            adapter_luid_low: 100 + display.display_id,
            device_name: display.name.clone(),
            monitor_device_path: Some(format!("monitor-{}", display.display_id)),
            container_id: Some((display.display_id as u128) + 1),
            os_target_id: Some(display.display_id),
            is_prismadesk_idd: display.is_virtual_idd,
        }
    }

    struct DesktopBatchFakeCapture {
        topology: DisplayTopology,
        identities: BTreeMap<u32, BoundDisplayIdentity>,
        bound: BTreeMap<u32, BoundDisplayIdentity>,
        batch_targets: Vec<Vec<u32>>,
        verify_bindings: Vec<BatchDisplayBinding>,
        reconfigure_calls: Vec<u32>,
        final_refreshes: usize,
        lose_binding_on_final_refresh: Option<u32>,
        refresh_sequence: std::collections::VecDeque<PhysicalTopologyRefresh>,
    }

    impl DesktopBatchFakeCapture {
        fn new(topology: DisplayTopology) -> Self {
            let identities = topology
                .displays
                .iter()
                .map(|display| (display.display_id, batch_test_identity(display)))
                .collect();
            Self {
                topology,
                identities,
                bound: BTreeMap::new(),
                batch_targets: Vec::new(),
                verify_bindings: Vec::new(),
                reconfigure_calls: Vec::new(),
                final_refreshes: 0,
                lose_binding_on_final_refresh: None,
                refresh_sequence: std::collections::VecDeque::new(),
            }
        }
    }

    impl FrameCaptureBackend for DesktopBatchFakeCapture {
        fn enumerate_displays(&self) -> Result<DisplayTopology, CaptureError> {
            Ok(self.topology.clone())
        }

        fn capture_next_frame(
            &mut self,
            _target: CaptureTarget,
            _timeout_ms: u32,
        ) -> Result<Option<CapturedFrame>, CaptureError> {
            Ok(None)
        }

        fn reconfigure_target(&mut self, target: CaptureTarget) -> Result<(), CaptureError> {
            let display_id = match target {
                CaptureTarget::DesktopDisplay { display_id } => display_id,
                CaptureTarget::SeamlessWindow { .. } => {
                    return Err(CaptureError::Platform("unexpected window target".into()));
                }
            };
            self.reconfigure_calls.push(display_id);
            let Some(identity) = self.identities.get(&display_id).cloned() else {
                return Err(CaptureError::Platform(format!(
                    "display {display_id} has no identity"
                )));
            };
            // Model the real DXGI backend: per-target re-enumeration prunes every other binding.
            self.bound.clear();
            self.bound.insert(display_id, identity);
            Ok(())
        }

        fn bind_desktop_displays_batch(&mut self, display_ids: &[u32]) -> BatchDisplayBinding {
            self.batch_targets.push(display_ids.to_vec());
            let frozen = self.identities.clone();
            let mut result = BatchDisplayBinding::default();
            for display_id in display_ids.iter().copied() {
                if result.bound.contains_key(&display_id) || result.failed.contains_key(&display_id)
                {
                    continue;
                }
                if let Some(identity) = frozen.get(&display_id) {
                    self.bound.insert(display_id, identity.clone());
                    result.bound.insert(display_id, identity.clone());
                } else {
                    result.failed.insert(
                        display_id,
                        format!("display {display_id} has no resolvable OS identity in the frozen snapshot"),
                    );
                }
            }
            result
        }

        fn verify_desktop_display_bindings(
            &mut self,
            binding: &BatchDisplayBinding,
        ) -> Result<(), CaptureError> {
            self.verify_bindings.push(binding.clone());
            for (display_id, expected) in &binding.bound {
                if self.bound.get(display_id) != Some(expected) {
                    return Err(CaptureError::Platform(format!(
                        "capture binding for display {display_id} disappeared after IDD rebinding: bound output is absent or changed"
                    )));
                }
                if self.identities.get(display_id) != Some(expected) {
                    return Err(CaptureError::Platform(format!(
                        "capture binding for display {display_id} disappeared after IDD rebinding: current OS identity changed"
                    )));
                }
            }
            Ok(())
        }

        fn refresh_physical_display_topology(
            &mut self,
        ) -> Result<PhysicalTopologyRefresh, CaptureError> {
            self.final_refreshes += 1;
            if let Some(display_id) = self.lose_binding_on_final_refresh.take() {
                self.bound.remove(&display_id);
            }
            if let Some(next) = self.refresh_sequence.pop_front() {
                self.topology = next.topology.clone();
                self.identities = next
                    .topology
                    .displays
                    .iter()
                    .map(|display| (display.display_id, batch_test_identity(display)))
                    .collect();
                return Ok(next);
            }
            Ok(PhysicalTopologyRefresh {
                topology: self.topology.clone(),
                complete: true,
            })
        }

        fn refresh_display_topology_with_idd_identities_complete(
            &mut self,
            _identities: &[IddOsIdentity],
        ) -> Result<PhysicalTopologyRefresh, CaptureError> {
            self.refresh_physical_display_topology()
        }
    }

    fn reconcile_two_target_controller() -> (VirtualDisplayController, DisplayTopology) {
        let initial = DisplayTopology {
            displays: vec![
                batch_test_descriptor(0, r"\\.\DISPLAY1", false),
                batch_test_descriptor(100, r"\\.\PRISMA_EXTERNAL_100", true),
            ],
            privacy_blank_screen: false,
        };
        let mut controller = VirtualDisplayController::new(initial.clone()).with_dry_run(true);
        let specs = initial
            .displays
            .iter()
            .enumerate()
            .map(|(index, display)| prismadesk_proto::ClientMonitorSpec {
                display_index: index as u32,
                desktop_x: display.desktop_x,
                desktop_y: display.desktop_y,
                width: display.width,
                height: display.height,
                refresh_hz: display.refresh_hz,
                dpi_scale_percent: display.dpi_scale_percent,
                is_primary: display.is_primary,
            })
            .collect();
        controller
            .apply_command(VirtualDisplayCommand::ReconcileClientDisplays {
                request_id: 81,
                displays: specs,
                restore_on_disconnect: true,
            })
            .expect("dry-run reconciliation");
        let topo = controller.topology().clone();
        (controller, topo)
    }

    #[test]
    fn gdi_resize_physical_identity_gate_requires_positive_physical_proof() {
        let topology = DisplayTopology {
            displays: vec![
                batch_test_descriptor(0, r"\\.\DISPLAY1", false),
                batch_test_descriptor(1, "DISPLAY1", false),
                batch_test_descriptor(100, r"\\.\PRISMA_EXTERNAL_100", true),
            ],
            privacy_blank_screen: false,
        };
        assert!(
            check_gdi_resize_physical_identity(&topology, 0, |name| {
                assert_eq!(name, r"\\.\DISPLAY1");
                GdiDisplayIdentity::Physical
            })
            .is_ok()
        );
        let indirect = check_gdi_resize_physical_identity(&topology, 0, |_| {
            GdiDisplayIdentity::Indirect("fixture indirect".into())
        })
        .expect_err("indirect identity must be refused");
        assert!(indirect.contains("fixture indirect"), "{indirect}");
        let unresolved = check_gdi_resize_physical_identity(&topology, 0, |_| {
            GdiDisplayIdentity::Unresolved("qdc unavailable".into())
        })
        .expect_err("unresolved identity must be refused");
        assert!(unresolved.contains("qdc unavailable"), "{unresolved}");
        let virtual_err =
            check_gdi_resize_physical_identity(&topology, 100, |_| -> GdiDisplayIdentity {
                panic!("virtual outputs must be rejected before classification")
            })
            .expect_err("virtual identity must be refused");
        assert!(
            virtual_err.contains("virtual-display resize"),
            "{virtual_err}"
        );
        let unstable =
            check_gdi_resize_physical_identity(&topology, 1, |_| GdiDisplayIdentity::Physical)
                .expect_err("unstable device name must be refused");
        assert!(unstable.contains("stable Win32 device name"), "{unstable}");
        let absent =
            check_gdi_resize_physical_identity(&topology, 99, |_| GdiDisplayIdentity::Physical)
                .expect_err("absent target must be refused");
        assert!(absent.contains("absent"), "{absent}");
    }

    #[test]
    fn gdi_observation_marks_identified_indirect_output_and_blocks_resize() {
        let monitors = vec![
            RawEnumMonitor {
                device_name: r"\\.\DISPLAY1".into(),
                is_primary: true,
                desktop_x: 0,
                desktop_y: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                is_virtual_idd: false,
            },
            RawEnumMonitor {
                device_name: r"\\.\DISPLAY2".into(),
                is_primary: false,
                desktop_x: 1920,
                desktop_y: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                is_virtual_idd: true,
            },
        ];
        let topology = gdi_topology_from_observation("test-gdi", Ok(monitors), None, false)
            .expect("synthetic GDI observation");
        assert!(!topology.displays[0].is_virtual_idd);
        assert!(topology.displays[1].is_virtual_idd);
        let command = VirtualDisplayCommand::ResizeMonitor {
            display_id: 1,
            width: 1280,
            height: 720,
            refresh_hz: 60,
            dpi_scale_percent: 100,
        };
        let error = check_gdi_virtual_display_permission(&topology, &command)
            .expect_err("identified indirect output must be refused before resize");
        assert!(error.contains("virtual-display"), "{error}");
    }

    #[test]
    fn dxgi_batch_binding_keeps_every_target_and_verifies_once() {
        let (mut controller, topo) = reconcile_two_target_controller();
        let mut fake = DesktopBatchFakeCapture::new(topo.clone());
        let validated = bind_refreshed_dxgi_displays(
            &mut fake,
            &mut controller,
            &topo,
            topo.clone(),
            true,
            &[],
        )
        .expect("batch binding and verification succeed");
        assert_eq!(fake.batch_targets.len(), 1);
        let mut targets = fake.batch_targets[0].clone();
        targets.sort_unstable();
        assert_eq!(targets, vec![0, 100]);
        assert!(
            fake.reconfigure_calls.is_empty(),
            "batch binding must not fall back to per-target reconfiguration: {:?}",
            fake.reconfigure_calls
        );
        assert_eq!(fake.final_refreshes, 1);
        assert_eq!(fake.verify_bindings.len(), 1);
        let verified_keys: Vec<u32> = fake.verify_bindings[0].bound.keys().copied().collect();
        assert_eq!(verified_keys, vec![0, 100]);
        assert_eq!(fake.bound.len(), 2);
        assert_eq!(validated.displays.len(), 2);
        assert_eq!(controller.topology().displays.len(), 2);
    }

    #[test]
    fn dxgi_final_binding_loss_prevents_commit_and_clears_report() {
        let (mut controller, topo) = reconcile_two_target_controller();
        let mut actual = topo.clone();
        actual.displays[1].desktop_x = 2560;
        let mut fake = DesktopBatchFakeCapture::new(actual.clone());
        fake.lose_binding_on_final_refresh = Some(100);
        let error =
            bind_refreshed_dxgi_displays(&mut fake, &mut controller, &topo, actual, true, &[])
                .expect_err("a binding lost before final verification must fail");
        assert!(
            error.contains("DXGI final capture binding verification failed"),
            "{error}"
        );
        assert!(
            error.contains("capture binding for display 100 disappeared after IDD rebinding"),
            "{error}"
        );
        assert_eq!(fake.final_refreshes, 1);
        assert_eq!(fake.verify_bindings.len(), 1);
        assert!(fake.reconfigure_calls.is_empty());
        assert_eq!(
            controller.topology().displays[1].desktop_x,
            1920,
            "failed final verification must not commit the refreshed generation"
        );
        assert!(
            controller.take_display_mapping_report().is_none(),
            "failed final verification must clear the pending report"
        );
    }

    #[test]
    fn dxgi_unverifiable_batch_target_does_not_get_success_mapping() {
        let (mut controller, topo) = reconcile_two_target_controller();
        let mut fake = DesktopBatchFakeCapture::new(topo.clone());
        fake.identities.remove(&100);
        let validated = bind_refreshed_dxgi_displays(
            &mut fake,
            &mut controller,
            &topo,
            topo.clone(),
            true,
            &[],
        )
        .expect("the healthy target still maps successfully");
        assert_eq!(
            validated
                .displays
                .iter()
                .map(|display| display.display_id)
                .collect::<Vec<_>>(),
            vec![0]
        );
        assert_eq!(fake.verify_bindings.len(), 1);
        assert_eq!(
            fake.verify_bindings[0]
                .bound
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![0]
        );
        let report = controller
            .take_display_mapping_report()
            .expect("mapping report remains available");
        assert_eq!(report.entries.len(), 2);
        assert_eq!(
            report.entries[0].status,
            prismadesk_proto::DisplayMappingStatus::Exact
        );
        assert_eq!(
            report.entries[1].status,
            prismadesk_proto::DisplayMappingStatus::Failed
        );
        assert!(report.entries[1].applied.is_none());
        assert!(report.entries[1].detail.contains("capture binding failed"));
    }

    #[test]
    fn dxgi_batch_binding_accepts_degraded_dpi_and_refresh_modes() {
        let requested_primary = DisplayDescriptor {
            width: 3024,
            height: 1964,
            refresh_hz: 120,
            dpi_scale_percent: 200,
            ..batch_test_descriptor(0, r"\\.\DISPLAY1", false)
        };
        let requested_virtual = DisplayDescriptor {
            desktop_x: 3024,
            width: 3024,
            height: 1964,
            refresh_hz: 120,
            dpi_scale_percent: 200,
            ..batch_test_descriptor(100, r"\\.\PRISMA_EXTERNAL_100", true)
        };
        let provisional = DisplayTopology {
            displays: vec![requested_primary.clone(), requested_virtual.clone()],
            privacy_blank_screen: false,
        };
        let mut controller = VirtualDisplayController::new(provisional.clone()).with_dry_run(true);
        let specs = provisional
            .displays
            .iter()
            .enumerate()
            .map(|(index, display)| prismadesk_proto::ClientMonitorSpec {
                display_index: index as u32,
                desktop_x: display.desktop_x,
                desktop_y: display.desktop_y,
                width: display.width,
                height: display.height,
                refresh_hz: display.refresh_hz,
                dpi_scale_percent: display.dpi_scale_percent,
                is_primary: display.is_primary,
            })
            .collect();
        controller
            .apply_command(VirtualDisplayCommand::ReconcileClientDisplays {
                request_id: 91,
                displays: specs,
                restore_on_disconnect: true,
            })
            .expect("dry-run reconciliation");
        let actual_degraded = DisplayTopology {
            displays: vec![
                DisplayDescriptor {
                    refresh_hz: 60,
                    dpi_scale_percent: 100,
                    ..requested_primary
                },
                DisplayDescriptor {
                    refresh_hz: 60,
                    dpi_scale_percent: 100,
                    ..requested_virtual
                },
            ],
            privacy_blank_screen: false,
        };
        let mut fake = DesktopBatchFakeCapture::new(actual_degraded.clone());
        let validated = bind_refreshed_dxgi_displays(
            &mut fake,
            &mut controller,
            &provisional,
            actual_degraded.clone(),
            true,
            &[],
        )
        .expect("degraded DPI/refresh modes must commit instead of reporting generation shift");
        assert_eq!(validated.displays.len(), 2);
        let report = controller
            .take_display_mapping_report()
            .expect("mapping report preserved");
        assert_eq!(report.entries.len(), 2);
        assert!(
            report
                .entries
                .iter()
                .all(|entry| entry.status == prismadesk_proto::DisplayMappingStatus::Degraded)
        );
        assert_eq!(controller.topology().displays, actual_degraded.displays);
    }

    #[test]
    fn dxgi_batch_binding_retries_when_os_topology_stabilizes_one_tick_later() {
        let (mut controller, topo) = reconcile_two_target_controller();
        let initial_actual = DisplayTopology {
            displays: vec![topo.displays[0].clone()],
            privacy_blank_screen: false,
        };
        let mut fake = DesktopBatchFakeCapture::new(initial_actual.clone());
        fake.refresh_sequence.push_back(PhysicalTopologyRefresh {
            topology: topo.clone(),
            complete: true,
        });
        fake.refresh_sequence.push_back(PhysicalTopologyRefresh {
            topology: topo.clone(),
            complete: true,
        });
        let validated = bind_refreshed_dxgi_displays(
            &mut fake,
            &mut controller,
            &topo,
            initial_actual,
            true,
            &[],
        )
        .expect("rebind against newly arrived snapshot should succeed");
        assert_eq!(fake.batch_targets.len(), 2);
        assert_eq!(fake.final_refreshes, 2);
        assert_eq!(fake.verify_bindings.len(), 1);
        assert_eq!(
            fake.verify_bindings[0]
                .bound
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![0, 100]
        );
        assert_eq!(validated.displays.len(), 2);
    }

    #[test]
    fn dxgi_batch_binding_fails_cleanly_when_topology_keeps_churning() {
        let (mut controller, topo) = reconcile_two_target_controller();
        let mut fake = DesktopBatchFakeCapture::new(topo.clone());
        for offset in [10, 20, 30] {
            let mut moved = topo.clone();
            moved.displays[1].desktop_x += offset;
            fake.refresh_sequence.push_back(PhysicalTopologyRefresh {
                topology: moved,
                complete: true,
            });
        }
        let error = bind_refreshed_dxgi_displays(
            &mut fake,
            &mut controller,
            &topo,
            topo.clone(),
            true,
            &[],
        )
        .expect_err("persistently churning topology must fail after bounded retries");
        assert_eq!(
            error,
            "DXGI topology generation changed during batch capture binding"
        );
        assert_eq!(fake.final_refreshes, 3);
        assert!(fake.verify_bindings.is_empty());
        assert!(controller.take_display_mapping_report().is_none());
        assert_eq!(controller.topology().displays, topo.displays);
    }

    struct AsyncFakeEncoder {
        restarts: usize,
        empty_outputs: usize,
        initial_idr: bool,
        queued_idr: bool,
        fail_once: bool,
    }

    impl AsyncFakeEncoder {
        fn delayed(empty_outputs: usize) -> Self {
            Self {
                restarts: 0,
                empty_outputs,
                initial_idr: false,
                queued_idr: false,
                fail_once: false,
            }
        }

        fn output(is_keyframe: bool) -> EncodedFrame {
            EncodedFrame {
                substream_id: 0,
                frame_id: 1,
                is_keyframe,
                is_intra_refresh: false,
                host_encode_us: 1,
                format_tag: format_tag(VideoCodec::H264, ChromaFormat::Yuv420),
                bitstream: Bytes::from_static(&[0]),
            }
        }
    }

    impl SoftwareEncode for AsyncFakeEncoder {
        fn submit_keyframe(&mut self) -> Result<(), String> {
            self.restarts += 1;
            self.queued_idr = true;
            Ok(())
        }

        fn encode(&mut self, _pixels: &[u8]) -> Result<Vec<EncodedFrame>, String> {
            if self.fail_once {
                self.fail_once = false;
                return Err("recoverable test encode failure".into());
            }
            if self.empty_outputs > 0 {
                self.empty_outputs -= 1;
                return Ok(Vec::new());
            }
            let is_keyframe = self.initial_idr || self.queued_idr;
            self.initial_idr = false;
            self.queued_idr = false;
            Ok(vec![Self::output(is_keyframe)])
        }
    }

    #[test]
    fn software_keyframe_request_restarts_async_encoder_only_once() {
        let mut recovery = KeyframeRecovery::new();
        let mut encoder = AsyncFakeEncoder::delayed(3);
        recovery.request_keyframe(0);

        for poll in 0..3 {
            let frames = encode_software(&mut recovery, 0, &mut encoder, &[]).unwrap();
            assert!(
                frames.is_empty(),
                "poll {poll} unexpectedly produced output"
            );
            assert_eq!(
                encoder.restarts, 1,
                "poll {poll} restarted the encoder again"
            );
            assert!(recovery.pending(0));
            assert!(!recovery.needs_submission(0));
        }

        let frames = encode_software(&mut recovery, 0, &mut encoder, &[]).unwrap();
        assert_eq!(frames.len(), 1);
        assert!(frames[0].is_keyframe);
        assert_eq!(encoder.restarts, 1);
        assert!(!recovery.pending(0));

        let frames = encode_software(&mut recovery, 0, &mut encoder, &[]).unwrap();
        assert!(!frames[0].is_keyframe);
        assert_eq!(encoder.restarts, 1);
    }

    #[test]
    fn software_keyframe_submission_retries_only_after_encode_failure() {
        let mut recovery = KeyframeRecovery::new();
        let mut encoder = AsyncFakeEncoder::delayed(0);
        encoder.fail_once = true;
        recovery.request_keyframe(0);

        assert!(encode_software(&mut recovery, 0, &mut encoder, &[]).is_err());
        assert_eq!(encoder.restarts, 1);
        assert!(recovery.needs_submission(0));

        let frames = encode_software(&mut recovery, 0, &mut encoder, &[]).unwrap();
        assert!(frames[0].is_keyframe);
        assert_eq!(encoder.restarts, 2);
        assert!(!recovery.pending(0));
    }

    #[test]
    fn fresh_software_encoder_uses_initial_idr_without_another_restart() {
        let mut recovery = KeyframeRecovery::new();
        let mut encoder = AsyncFakeEncoder::delayed(0);
        encoder.initial_idr = true;
        recovery.encoder_started(0);
        recovery.request_keyframe(0);

        let frames = encode_software(&mut recovery, 0, &mut encoder, &[]).unwrap();
        assert!(frames[0].is_keyframe);
        assert_eq!(encoder.restarts, 0);
        assert!(!recovery.pending(0));
    }

    /// Fake DXGI/WGC capture backend used by the DXGI keyframe-recovery tests.
    ///
    /// `capture_next_frame` models a static desktop by returning no new frame, while
    /// `last_captured_frame` returns the fixed last image (if any) and counts capture calls.
    struct FakeDxgiCapture {
        next_frame: Option<CapturedFrame>,
        last_frame: Option<CapturedFrame>,
        capture_calls: Arc<AtomicUsize>,
        observed_topology: Arc<Mutex<DisplayTopology>>,
        refresh_calls: Arc<AtomicUsize>,
    }

    impl FakeDxgiCapture {
        fn empty_topology() -> DisplayTopology {
            DisplayTopology {
                displays: Vec::new(),
                privacy_blank_screen: false,
            }
        }

        fn static_desktop(last_frame: Option<CapturedFrame>) -> (Self, Arc<AtomicUsize>) {
            let capture_calls = Arc::new(AtomicUsize::new(0));
            (
                Self {
                    next_frame: None,
                    last_frame,
                    capture_calls: Arc::clone(&capture_calls),
                    observed_topology: Arc::new(Mutex::new(Self::empty_topology())),
                    refresh_calls: Arc::new(AtomicUsize::new(0)),
                },
                capture_calls,
            )
        }

        #[cfg(debug_assertions)]
        fn with_observed_topology(
            last_frame: Option<CapturedFrame>,
            observed_topology: Arc<Mutex<DisplayTopology>>,
        ) -> (Self, Arc<AtomicUsize>, Arc<AtomicUsize>) {
            let capture_calls = Arc::new(AtomicUsize::new(0));
            let refresh_calls = Arc::new(AtomicUsize::new(0));
            (
                Self {
                    next_frame: None,
                    last_frame,
                    capture_calls: Arc::clone(&capture_calls),
                    observed_topology,
                    refresh_calls: Arc::clone(&refresh_calls),
                },
                capture_calls,
                refresh_calls,
            )
        }
    }

    impl FrameCaptureBackend for FakeDxgiCapture {
        fn enumerate_displays(&self) -> Result<DisplayTopology, DxgiCaptureError> {
            Ok(self.observed_topology.lock().unwrap().clone())
        }

        fn refresh_physical_display_topology(
            &mut self,
        ) -> Result<PhysicalTopologyRefresh, DxgiCaptureError> {
            self.refresh_calls.fetch_add(1, Ordering::SeqCst);
            Ok(PhysicalTopologyRefresh {
                topology: self.observed_topology.lock().unwrap().clone(),
                complete: true,
            })
        }

        fn refresh_display_topology_with_idd_identities(
            &mut self,
            _identities: &[prismadesk_host::capture_dxgi_wgc::IddOsIdentity],
        ) -> Result<DisplayTopology, DxgiCaptureError> {
            self.refresh_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.observed_topology.lock().unwrap().clone())
        }

        fn capture_next_frame(
            &mut self,
            _target: CaptureTarget,
            _timeout_ms: u32,
        ) -> Result<Option<CapturedFrame>, DxgiCaptureError> {
            self.capture_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.next_frame.take())
        }

        fn last_captured_frame(&self, _target: CaptureTarget) -> Option<CapturedFrame> {
            self.last_frame.clone()
        }

        fn reconfigure_target(&mut self, _target: CaptureTarget) -> Result<(), DxgiCaptureError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeNvencCalls {
        encode_calls: usize,
        forced_ids: Vec<bool>,
        frame_seqs: Vec<u64>,
        lazy_fallback: bool,
        pending_fallback: Option<NvencSessionConfig>,
        last_emitted_frame_id: u32,
    }

    /// Minimal hardware encoder fake: emits a keyframe exactly when forced and can apply the
    /// lazy one-shot first-frame fallback configuration reported through `take_fallback_config`.
    struct FakeNvencEncoder {
        cfg: NvencSessionConfig,
        calls: Arc<Mutex<FakeNvencCalls>>,
    }

    impl FakeNvencEncoder {
        fn new(cfg: NvencSessionConfig, calls: Arc<Mutex<FakeNvencCalls>>) -> Self {
            Self { cfg, calls }
        }
    }

    impl VideoEncoderBackend for FakeNvencEncoder {
        fn config(&self) -> &NvencSessionConfig {
            &self.cfg
        }

        fn take_fallback_config(&mut self) -> Option<NvencSessionConfig> {
            self.calls.lock().unwrap().pending_fallback.take()
        }

        fn is_hardware(&self) -> bool {
            true
        }

        fn force_keyframe(&mut self) {}

        fn last_frame_id(&self) -> u32 {
            self.calls.lock().unwrap().last_emitted_frame_id
        }

        fn set_next_frame_id(&mut self, next_frame_id: u32) {
            self.calls.lock().unwrap().last_emitted_frame_id = next_frame_id.wrapping_sub(1);
        }

        fn reconfigure(&mut self, config: NvencSessionConfig) -> Result<(), EncoderError> {
            self.cfg = config;
            Ok(())
        }

        fn encode_frame(
            &mut self,
            frame: &CapturedFrame,
            force_idr: bool,
        ) -> Result<Vec<EncodedFrameOutput>, EncoderError> {
            let mut calls = self.calls.lock().unwrap();
            calls.encode_calls += 1;
            calls.forced_ids.push(force_idr);
            calls.frame_seqs.push(frame.frame_seq);
            if calls.lazy_fallback {
                calls.lazy_fallback = false;
                let fallback = self
                    .cfg
                    .fallback_after_first_frame_failure()
                    .expect("test profile supports the H.264 4:2:0 fallback");
                self.cfg = fallback.clone();
                calls.pending_fallback = Some(fallback);
            }
            let frame_id = calls.last_emitted_frame_id.wrapping_add(1);
            calls.last_emitted_frame_id = frame_id;
            Ok(vec![EncodedFrameOutput {
                substream_id: 0,
                frame_id,
                is_keyframe: force_idr,
                is_intra_refresh: false,
                host_encode_us: 10,
                format_tag: format_tag(self.cfg.codec, self.cfg.chroma),
                capture_pts_us: 1,
                bitstream: Bytes::from_static(&[0, 0, 0, 1]),
            }])
        }

        fn invalidate_reference_frames(
            &mut self,
            _damaged_frame_id: u32,
            _last_good_frame_id: u32,
        ) -> Result<bool, EncoderError> {
            Ok(true)
        }

        fn last_invalidation(&self) -> Option<ReferenceInvalidationRecord> {
            None
        }
    }

    fn dxgi_test_config() -> NvencSessionConfig {
        let host = GpuCapabilityProfile::rtx_5070_ti();
        let codec_caps = ClientCodecCaps {
            supports_hevc_444_hw: true,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: false,
            supports_hdr10: false,
            max_refresh_hz: 60,
            supports_420: None,
        };
        let negotiated = NvencSessionConfig::negotiate(
            &host,
            &codec_caps,
            EncodeQualityMode::VisualLossless444,
            1280,
            720,
            60,
            20_000,
        );
        let caps = ClientCaps {
            supports_hevc_444_hw: true,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: false,
            supports_hdr10: false,
            max_refresh_hz: 60,
            supports_420: None,
        };
        baseline_codec(negotiated, &caps)
    }

    fn captured_test_frame(frame_seq: u64) -> CapturedFrame {
        CapturedFrame {
            surface_id: 0,
            width: 1280,
            height: 720,
            frame_seq,
            capture_timestamp_us: 1,
            dirty_rects: Vec::new(),
            cursor_update: None,
            pixels: CapturedPixelSource::CpuBgra(vec![0; 4]),
        }
    }

    /// Builds a DXGI-path `WinBackend` with a fake capture backend and a fake NVENC track, so
    /// capture/encode behavior can be exercised without real DXGI or NVENC hardware.
    fn dxgi_test_backend(
        capture: FakeDxgiCapture,
        calls: Arc<Mutex<FakeNvencCalls>>,
        lazy_fallback: bool,
    ) -> WinBackend {
        let cfg = dxgi_test_config();
        let display = win_test_physical_descriptor(0, true, 0, 1280, 720);
        let topology = DisplayTopology {
            displays: vec![display],
            privacy_blank_screen: false,
        };
        calls.lock().unwrap().lazy_fallback = lazy_fallback;
        let mut input = Win32InputInjector::new().with_dry_run(true);
        input.mapper_mut().update_from_topology(&topology);
        let mut tracks = BTreeMap::new();
        tracks.insert(
            0,
            Track::Nvenc(NvencTrack::new(Box::new(FakeNvencEncoder::new(cfg, calls)))),
        );
        WinBackend {
            capture: Capture::Dxgi(Box::new(capture)),
            gpu: GpuCapabilityProfile::rtx_5070_ti(),
            d3d11_device: ptr::null_mut(),
            topology: topology.clone(),
            virtual_display: RefCell::new(
                VirtualDisplayController::new(topology).with_dry_run(true),
            ),
            software: SoftwareEncoder::Mf,
            tracks,
            latest_cursor: BTreeMap::new(),
            last_visible_cursor_surface: None,
            keyframe_recovery: KeyframeRecovery::new(),
            quality_reports: BTreeMap::new(),
            profiles: BTreeMap::new(),
            gdi_last_frame_ids: BTreeMap::new(),
            input: Arc::new(parking_lot::Mutex::new(input)),
            power: PowerManager::new(true),
            clipboard: Arc::new(parking_lot::Mutex::new(
                WinClipboardManager::new().with_dry_run(true),
            )),
            paste_cache: Arc::new(parking_lot::Mutex::new(
                prismadesk_host::clipboard_paste::PasteRequestCache::new(),
            )),
            emergency_release_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            audio: None,
            audio_enabled: false,
            pending_dxgi_observation_id: None,
            _dry_run: true,
            ffmpeg: None,
        }
    }

    #[test]
    fn gdi_pending_keyframe_forces_idr_from_the_current_surface() {
        let mut recovery = KeyframeRecovery::new();
        let mut encoder = AsyncFakeEncoder::delayed(0);
        recovery.request_keyframe(0);

        // Every GDI poll BitBlts the current surface and feeds those pixels to the encoder;
        // a pending request submits a forced keyframe before encoding that surface.
        let frames = encode_software(&mut recovery, 0, &mut encoder, &[1, 2, 3, 4]).unwrap();
        assert_eq!(frames.len(), 1);
        assert!(frames[0].is_keyframe);
        assert_eq!(encoder.restarts, 1);
        assert!(!recovery.pending(0));

        // A static follow-up poll with no pending request encodes a regular frame.
        let frames = encode_software(&mut recovery, 0, &mut encoder, &[1, 2, 3, 4]).unwrap();
        assert!(!frames[0].is_keyframe);
        assert_eq!(encoder.restarts, 1);
    }

    #[test]
    fn dxgi_pending_keyframe_reencodes_last_captured_frame_as_idr() {
        let (capture, capture_calls) =
            FakeDxgiCapture::static_desktop(Some(captured_test_frame(7)));
        let calls = Arc::new(Mutex::new(FakeNvencCalls::default()));
        let mut backend = dxgi_test_backend(capture, Arc::clone(&calls), false);
        backend.keyframe_recovery.request_keyframe(0);

        let frames = backend
            .capture_and_encode(0, 5)
            .expect("forced replay must encode the last captured frame");
        assert_eq!(frames.len(), 1);
        assert!(
            frames[0].is_keyframe,
            "the replayed frame must carry a real keyframe flag"
        );
        assert_eq!(frames[0].frame_id, 1);
        assert_eq!(capture_calls.load(Ordering::SeqCst), 1);
        {
            let calls = calls.lock().unwrap();
            assert_eq!(calls.encode_calls, 1);
            assert_eq!(calls.forced_ids, vec![true]);
            assert_eq!(
                calls.frame_seqs,
                vec![7],
                "the last captured image must be re-encoded"
            );
        }
        assert!(
            !backend.keyframe_recovery.pending(0),
            "a confirmed keyframe output must clear the pending request"
        );
        assert!(!backend.keyframe_recovery.needs_submission(0));
    }

    #[test]
    fn dxgi_empty_poll_without_pending_keyframe_does_not_encode() {
        let (capture, capture_calls) =
            FakeDxgiCapture::static_desktop(Some(captured_test_frame(3)));
        let calls = Arc::new(Mutex::new(FakeNvencCalls::default()));
        let mut backend = dxgi_test_backend(capture, Arc::clone(&calls), false);

        let frames = backend
            .capture_and_encode(0, 5)
            .expect("an empty poll without a keyframe request is not an error");
        assert!(frames.is_empty());
        assert_eq!(capture_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            calls.lock().unwrap().encode_calls,
            0,
            "no encoder call may happen without a pending keyframe request"
        );
        assert!(!backend.keyframe_recovery.pending(0));
    }

    #[test]
    fn dxgi_pending_keyframe_without_last_captured_frame_stays_armed() {
        let (capture, capture_calls) = FakeDxgiCapture::static_desktop(None);
        let calls = Arc::new(Mutex::new(FakeNvencCalls::default()));
        let mut backend = dxgi_test_backend(capture, Arc::clone(&calls), false);
        backend.keyframe_recovery.request_keyframe(0);

        for poll in 0..2 {
            let frames = backend
                .capture_and_encode(0, 5)
                .unwrap_or_else(|err| panic!("poll {poll} must not fail: {err:?}"));
            assert!(
                frames.is_empty(),
                "poll {poll} must not emit an empty frame"
            );
            assert!(
                backend.keyframe_recovery.pending(0),
                "poll {poll} consumed the pending keyframe request without an image"
            );
            assert!(backend.keyframe_recovery.needs_submission(0));
        }
        assert_eq!(capture_calls.load(Ordering::SeqCst), 2);
        assert_eq!(calls.lock().unwrap().encode_calls, 0);
    }

    #[test]
    fn dxgi_forced_keyframe_uses_same_first_frame_fallback_and_profile_announcement_path() {
        let (capture, _capture_calls) =
            FakeDxgiCapture::static_desktop(Some(captured_test_frame(11)));
        let calls = Arc::new(Mutex::new(FakeNvencCalls::default()));
        let mut backend = dxgi_test_backend(capture, Arc::clone(&calls), true);
        assert!(backend.track_profile(0).is_none());
        backend.keyframe_recovery.request_keyframe(0);

        let frames = backend
            .capture_and_encode(0, 5)
            .expect("forced frame with lazy first-frame fallback must succeed");
        assert_eq!(frames.len(), 1);
        assert!(frames[0].is_keyframe);
        assert_eq!(
            frames[0].format_tag,
            format_tag(VideoCodec::H264, ChromaFormat::Yuv420)
        );
        {
            let calls = calls.lock().unwrap();
            assert_eq!(calls.forced_ids, vec![true]);
            assert_eq!(calls.frame_seqs, vec![11]);
        }
        assert!(
            !backend.keyframe_recovery.pending(0),
            "the forced encode's keyframe output must confirm the request"
        );
        let profile = backend
            .track_profile(0)
            .expect("fallback profile must be recorded");
        assert_eq!(profile.codec, VideoCodec::H264);
        assert_eq!(profile.chroma, ChromaFormat::Yuv420);
        assert_eq!(profile.quality_mode, EncodeQualityMode::AdaptiveWan);
        let report = backend
            .quality_report(0)
            .expect("fallback quality report must be recorded");
        assert_eq!(report.requested, EncodeQualityMode::VisualLossless444);
        assert_eq!(report.actual, EncodeQualityMode::AdaptiveWan);
        assert!(report.degradation_reason.is_some());
        let announced = backend
            .take_profile_update(0)
            .expect("forced encode must expose the fallback profile for ConfigureVideoTrack");
        assert_eq!(announced.codec, VideoCodec::H264);
        assert_eq!(announced.chroma, ChromaFormat::Yuv420);
        assert_eq!(announced.quality_mode, EncodeQualityMode::AdaptiveWan);
        assert!(
            backend.take_profile_update(0).is_none(),
            "the fallback profile is announced exactly once"
        );
    }

    #[test]
    fn visual_lossless_request_on_420_is_adaptive_with_reason() {
        for codec in [VideoCodec::Hevc, VideoCodec::Av1, VideoCodec::H264] {
            let report = track_quality_report(
                EncodeQualityMode::VisualLossless444,
                codec,
                ChromaFormat::Yuv420,
                None,
            );
            assert_eq!(report.requested, EncodeQualityMode::VisualLossless444);
            assert_eq!(report.actual, EncodeQualityMode::AdaptiveWan);
            assert!(report.degradation_reason.is_some());
        }
    }

    #[test]
    fn actual_quality_rule_covers_adaptive_444_and_hardware_lossless() {
        let codecs = [VideoCodec::Hevc, VideoCodec::Av1, VideoCodec::H264];
        let chromas = [
            ChromaFormat::Yuv444Native,
            ChromaFormat::Yuv444DualNv12,
            ChromaFormat::Yuv420,
            ChromaFormat::LosslessDirtyTile,
        ];
        for codec in codecs {
            for chroma in chromas {
                assert_eq!(
                    actual_quality_mode(codec, chroma, EncodeQualityMode::AdaptiveWan),
                    EncodeQualityMode::AdaptiveWan
                );
            }
            for chroma in [ChromaFormat::Yuv444Native, ChromaFormat::Yuv444DualNv12] {
                assert_eq!(
                    actual_quality_mode(codec, chroma, EncodeQualityMode::VisualLossless444),
                    EncodeQualityMode::VisualLossless444
                );
            }
        }

        assert_eq!(
            actual_quality_mode(
                VideoCodec::Hevc,
                ChromaFormat::Yuv444Native,
                EncodeQualityMode::HardwareLossless,
            ),
            EncodeQualityMode::HardwareLossless
        );
        assert_eq!(
            actual_quality_mode(
                VideoCodec::H264,
                ChromaFormat::Yuv444DualNv12,
                EncodeQualityMode::HardwareLossless,
            ),
            EncodeQualityMode::VisualLossless444
        );
        assert_eq!(
            actual_quality_mode(
                VideoCodec::Hevc,
                ChromaFormat::Yuv420,
                EncodeQualityMode::HardwareLossless,
            ),
            EncodeQualityMode::AdaptiveWan
        );
    }

    #[test]
    fn old_client_visual_lossless_baseline_reports_actual_adaptive_tier() {
        let cfg = NvencSessionConfig::negotiate(
            &GpuCapabilityProfile::rtx_5070_ti(),
            &ClientCodecCaps::default(),
            EncodeQualityMode::VisualLossless444,
            1920,
            1080,
            60,
            20_000,
        );
        let actual = baseline_codec(cfg, &ClientCaps::default());
        assert_eq!(actual.codec, VideoCodec::H264);
        assert_eq!(actual.chroma, ChromaFormat::Yuv420);
        assert_eq!(
            actual.requested_quality_mode,
            EncodeQualityMode::VisualLossless444
        );
        assert_eq!(actual.quality_mode, EncodeQualityMode::AdaptiveWan);
        assert!(actual.degradation_reason.is_some());
    }

    #[test]
    fn e10_baseline_codec_checks_codec_and_chroma_separately() {
        let client = ClientCaps {
            supports_hevc_444_hw: false,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: true,
            supports_hdr10: false,
            max_refresh_hz: 120,
            supports_420: None,
        };
        let host = GpuCapabilityProfile::rtx_5070_ti();
        let codec_caps = ClientCodecCaps {
            supports_hevc_444_hw: false,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: true,
            supports_hdr10: false,
            max_refresh_hz: 120,
            supports_420: None,
        };
        let mut cfg = NvencSessionConfig::negotiate(
            &host,
            &codec_caps,
            EncodeQualityMode::AdaptiveWan,
            1920,
            1080,
            60,
            40_000,
        );
        assert_eq!(cfg.codec, VideoCodec::H264);
        assert_eq!(cfg.chroma, ChromaFormat::Yuv444DualNv12);

        // Simulate an older encoder entry that inferred AV1 from the Dual-NV12 shader bit.
        cfg.codec = VideoCodec::Av1;
        let repaired = baseline_codec(cfg.clone(), &client);
        assert_eq!(repaired.codec, VideoCodec::H264);
        assert_eq!(repaired.chroma, ChromaFormat::Yuv444DualNv12);
        assert!(repaired.dual_nv12_mode);
        assert!(repaired.degradation_reason.is_some());

        let no_shader = ClientCaps {
            supports_dual_nv12_shader: false,
            ..client
        };
        let terminal = baseline_codec(cfg, &no_shader);
        assert_eq!(terminal.codec, VideoCodec::H264);
        assert_eq!(terminal.chroma, ChromaFormat::Yuv420);
        assert!(!terminal.dual_nv12_mode);
        assert_eq!(terminal.quality_mode, EncodeQualityMode::AdaptiveWan);
        assert_eq!(baseline_codec(terminal.clone(), &no_shader), terminal);
    }

    /// Checks monitor enumeration geometry and Hz, and that `wake_local_displays` keeps
    /// `PRIVACY_BLANK_ACTIVE` set while privacy blanking is active.
    #[test]
    fn gdi_enumerates_physical_monitors_with_native_resolution_and_refresh_rate() {
        let monitors = enumerate_physical_gdi_monitors().expect("GDI monitor enumeration");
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

    #[test]
    fn visual_lossless_444_paths_keep_requested_tier_without_degradation() {
        for codec in [VideoCodec::Hevc, VideoCodec::Av1, VideoCodec::H264] {
            for chroma in [ChromaFormat::Yuv444Native, ChromaFormat::Yuv444DualNv12] {
                let report =
                    track_quality_report(EncodeQualityMode::VisualLossless444, codec, chroma, None);
                assert_eq!(report.requested, EncodeQualityMode::VisualLossless444);
                assert_eq!(report.actual, EncodeQualityMode::VisualLossless444);
                assert!(report.degradation_reason.is_none());
            }
        }
    }

    #[test]
    fn adaptive_wan_request_stays_adaptive_for_every_codec_and_chroma() {
        for codec in [VideoCodec::Hevc, VideoCodec::Av1, VideoCodec::H264] {
            for chroma in [
                ChromaFormat::Yuv444Native,
                ChromaFormat::Yuv444DualNv12,
                ChromaFormat::Yuv420,
                ChromaFormat::LosslessDirtyTile,
            ] {
                let report =
                    track_quality_report(EncodeQualityMode::AdaptiveWan, codec, chroma, None);
                assert_eq!(report.requested, EncodeQualityMode::AdaptiveWan);
                assert_eq!(report.actual, EncodeQualityMode::AdaptiveWan);
                assert!(report.degradation_reason.is_none());
            }
        }
    }

    #[test]
    fn normalize_actual_quality_downgrades_420_configs_for_all_codecs() {
        let host = GpuCapabilityProfile::rtx_5070_ti();
        let client = ClientCodecCaps {
            supports_hevc_444_hw: true,
            supports_av1_444_hw: true,
            supports_dual_nv12_shader: false,
            supports_hdr10: false,
            max_refresh_hz: 60,
            supports_420: None,
        };
        for codec in [VideoCodec::Hevc, VideoCodec::Av1, VideoCodec::H264] {
            let mut legacy = NvencSessionConfig::negotiate(
                &host,
                &client,
                EncodeQualityMode::VisualLossless444,
                1920,
                1080,
                60,
                20_000,
            );
            // Simulate an encoder configuration that still carries the request on a 4:2:0 stream.
            legacy.codec = codec;
            legacy.chroma = ChromaFormat::Yuv420;
            legacy.dual_nv12_mode = false;
            legacy.chroma_format_idc = 1;
            legacy.quality_mode = EncodeQualityMode::VisualLossless444;
            legacy.degradation_reason = None;

            let normalized = normalize_actual_quality(legacy);
            assert_eq!(normalized.codec, codec);
            assert_eq!(normalized.chroma, ChromaFormat::Yuv420);
            assert_eq!(
                normalized.requested_quality_mode,
                EncodeQualityMode::VisualLossless444
            );
            assert_eq!(normalized.quality_mode, EncodeQualityMode::AdaptiveWan);
            assert!(normalized.degradation_reason.is_some());
            let profile = track_profile_from_config(&normalized);
            assert_eq!(profile.quality_mode, EncodeQualityMode::AdaptiveWan);
        }
    }

    #[test]
    fn negotiated_444_and_dual_nv12_profiles_stay_visual_lossless() {
        let host = GpuCapabilityProfile::rtx_5070_ti();
        let native_caps = ClientCaps {
            supports_hevc_444_hw: true,
            supports_av1_444_hw: true,
            supports_dual_nv12_shader: false,
            supports_hdr10: false,
            max_refresh_hz: 60,
            supports_420: None,
        };
        let native = baseline_codec(
            NvencSessionConfig::negotiate(
                &host,
                &ClientCodecCaps {
                    supports_hevc_444_hw: true,
                    supports_av1_444_hw: true,
                    supports_dual_nv12_shader: false,
                    supports_hdr10: false,
                    max_refresh_hz: 60,
                    supports_420: None,
                },
                EncodeQualityMode::VisualLossless444,
                1920,
                1080,
                60,
                20_000,
            ),
            &native_caps,
        );
        assert_eq!(native.chroma, ChromaFormat::Yuv444Native);
        assert_eq!(
            native.requested_quality_mode,
            EncodeQualityMode::VisualLossless444
        );
        assert_eq!(native.quality_mode, EncodeQualityMode::VisualLossless444);
        assert_eq!(
            track_profile_from_config(&native).quality_mode,
            EncodeQualityMode::VisualLossless444
        );

        let dual_caps = ClientCaps {
            supports_hevc_444_hw: false,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: true,
            supports_hdr10: false,
            max_refresh_hz: 60,
            supports_420: None,
        };
        let dual = baseline_codec(
            NvencSessionConfig::negotiate(
                &host,
                &ClientCodecCaps {
                    supports_hevc_444_hw: false,
                    supports_av1_444_hw: false,
                    supports_dual_nv12_shader: true,
                    supports_hdr10: false,
                    max_refresh_hz: 60,
                    supports_420: None,
                },
                EncodeQualityMode::VisualLossless444,
                1920,
                1080,
                60,
                20_000,
            ),
            &dual_caps,
        );
        assert_eq!(dual.codec, VideoCodec::H264);
        assert_eq!(dual.chroma, ChromaFormat::Yuv444DualNv12);
        assert_eq!(dual.quality_mode, EncodeQualityMode::VisualLossless444);
        assert_eq!(
            track_profile_from_config(&dual).quality_mode,
            EncodeQualityMode::VisualLossless444
        );
    }

    #[test]
    fn old_client_hardware_lossless_baseline_reports_adaptive_tier() {
        let cfg = NvencSessionConfig::negotiate(
            &GpuCapabilityProfile::rtx_5070_ti(),
            &ClientCodecCaps::default(),
            EncodeQualityMode::HardwareLossless,
            1920,
            1080,
            60,
            20_000,
        );
        let actual = baseline_codec(cfg, &ClientCaps::default());
        assert_eq!(actual.codec, VideoCodec::H264);
        assert_eq!(actual.chroma, ChromaFormat::Yuv420);
        assert_eq!(
            actual.requested_quality_mode,
            EncodeQualityMode::HardwareLossless
        );
        assert_eq!(actual.quality_mode, EncodeQualityMode::AdaptiveWan);
        assert!(actual.degradation_reason.is_some());
        let profile = track_profile_from_config(&actual);
        assert_eq!(profile.quality_mode, EncodeQualityMode::AdaptiveWan);
        assert_eq!(profile.codec, VideoCodec::H264);
        assert_eq!(profile.chroma, ChromaFormat::Yuv420);
    }
    #[test]
    fn e10_hevc_420_only_client_negotiates_hevc_420_on_desktop_host() {
        use prismadesk_proto::Chroma420Caps;

        let host = GpuCapabilityProfile::rtx_5070_ti();
        let hevc_420 = Chroma420Caps {
            h264: false,
            hevc: true,
            av1: false,
        };
        let caps = ClientCaps {
            supports_hevc_444_hw: false,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: false,
            supports_hdr10: false,
            max_refresh_hz: 120,
            supports_420: Some(hevc_420),
        };
        let codec_caps = ClientCodecCaps {
            supports_hevc_444_hw: false,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: false,
            supports_hdr10: false,
            max_refresh_hz: 120,
            supports_420: Some(hevc_420),
        };
        for (requested, expected_quality, reason_expected) in [
            (
                EncodeQualityMode::HardwareLossless,
                EncodeQualityMode::AdaptiveWan,
                true,
            ),
            (
                EncodeQualityMode::VisualLossless444,
                EncodeQualityMode::AdaptiveWan,
                true,
            ),
            (
                EncodeQualityMode::AdaptiveWan,
                EncodeQualityMode::AdaptiveWan,
                false,
            ),
        ] {
            let negotiated = NvencSessionConfig::negotiate(
                &host,
                &codec_caps,
                requested,
                1920,
                1080,
                60,
                40_000,
            );
            let actual = baseline_codec(negotiated, &caps);
            assert_eq!(actual.codec, VideoCodec::Hevc, "{requested:?}");
            assert_eq!(actual.chroma, ChromaFormat::Yuv420, "{requested:?}");
            assert!(!actual.dual_nv12_mode, "{requested:?}");
            assert_eq!(actual.quality_mode, expected_quality, "{requested:?}");
            assert_eq!(
                actual.degradation_reason.is_some(),
                reason_expected,
                "{requested:?}: {:?}",
                actual.degradation_reason
            );
        }

        // A HEVC 4:2:0-only client with the Dual-NV12 shader keeps Dual-NV12 substreams on HEVC.
        let dual_caps = ClientCaps {
            supports_dual_nv12_shader: true,
            ..caps
        };
        let dual_codec_caps = ClientCodecCaps {
            supports_dual_nv12_shader: true,
            ..codec_caps
        };
        let dual = baseline_codec(
            NvencSessionConfig::negotiate(
                &host,
                &dual_codec_caps,
                EncodeQualityMode::VisualLossless444,
                1920,
                1080,
                60,
                40_000,
            ),
            &dual_caps,
        );
        assert_eq!(dual.codec, VideoCodec::Hevc);
        assert_eq!(dual.chroma, ChromaFormat::Yuv444DualNv12);
        assert!(dual.dual_nv12_mode);
    }

    #[test]
    fn e10_empty_420_intersection_is_refused_before_creating_a_desktop_encoder() {
        use prismadesk_proto::Chroma420Caps;

        let host = GpuCapabilityProfile::rtx_5070_ti();
        let no_common = Some(Chroma420Caps {
            h264: false,
            hevc: false,
            av1: false,
        });
        let caps = ClientCaps {
            supports_420: no_common,
            ..ClientCaps::default()
        };
        let negotiated = NvencSessionConfig::negotiate(
            &host,
            &ClientCodecCaps {
                supports_420: no_common,
                ..ClientCodecCaps::default()
            },
            EncodeQualityMode::AdaptiveWan,
            1920,
            1080,
            60,
            40_000,
        );
        let baseline = baseline_codec(negotiated, &caps);
        assert_eq!(baseline.codec, VideoCodec::H264);
        assert_eq!(baseline.chroma, ChromaFormat::Yuv420);
        assert!(baseline.is_known_undecodable());
        let err = reject_undecodable_h264_420(&baseline)
            .expect_err("a client that cannot decode H.264 4:2:0 must get an explicit error");
        assert_eq!(err, UNDECODABLE_H264_420_REASON);

        // Legacy clients and HEVC-only clients keep their previous behaviour.
        let legacy_caps = ClientCaps::default();
        let legacy = baseline_codec(
            NvencSessionConfig::negotiate(
                &host,
                &ClientCodecCaps::default(),
                EncodeQualityMode::AdaptiveWan,
                1920,
                1080,
                60,
                40_000,
            ),
            &legacy_caps,
        );
        assert_eq!(legacy.codec, VideoCodec::H264);
        assert_eq!(legacy.chroma, ChromaFormat::Yuv420);
        assert!(!legacy.is_known_undecodable());
        reject_undecodable_h264_420(&legacy).expect("legacy H.264 4:2:0 stays allowed");

        let hevc_only = Some(Chroma420Caps {
            h264: false,
            hevc: true,
            av1: false,
        });
        let hevc_caps = ClientCaps {
            supports_420: hevc_only,
            ..ClientCaps::default()
        };
        let hevc = baseline_codec(
            NvencSessionConfig::negotiate(
                &host,
                &ClientCodecCaps {
                    supports_420: hevc_only,
                    ..ClientCodecCaps::default()
                },
                EncodeQualityMode::AdaptiveWan,
                1920,
                1080,
                60,
                40_000,
            ),
            &hevc_caps,
        );
        assert_eq!(hevc.codec, VideoCodec::Hevc);
        assert_eq!(hevc.chroma, ChromaFormat::Yuv420);
        assert!(!hevc.is_known_undecodable());
        reject_undecodable_h264_420(&hevc).expect("HEVC 4:2:0 stays allowed");
    }

    /// Builds a GDI-path `WinBackend` with synthetic display metadata and no live GDI/encoder
    /// resources, so branch-level checks can be exercised without touching the real desktop.
    fn gdi_test_backend() -> WinBackend {
        let display = DisplayDescriptor {
            display_id: 0,
            name: "test".into(),
            gpu_adapter_name: "test-gdi".into(),
            is_primary: true,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x: 0,
            desktop_y: 0,
            width: 1280,
            height: 720,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        };
        let topology = DisplayTopology {
            displays: vec![display.clone()],
            privacy_blank_screen: false,
        };
        let gdi = GdiCapture {
            adapter_name: "test-gdi".into(),
            screen_dc: ptr::null_mut(),
            displays: vec![display],
            device_display_ids: RefCell::new(BTreeMap::new()),
            surfaces: BTreeMap::new(),
            cursor_states: BTreeMap::new(),
            active_cursor_display: None,
            observed_topology: None,
            capture_verification: None,
        };
        let mut input = Win32InputInjector::new().with_dry_run(true);
        input.mapper_mut().update_from_topology(&topology);
        WinBackend {
            capture: Capture::Gdi(gdi),
            gpu: GpuCapabilityProfile {
                adapter_name: "test-gdi".into(),
                ..GpuCapabilityProfile::detect_from_adapter_name("software")
            },
            d3d11_device: ptr::null_mut(),
            topology: topology.clone(),
            virtual_display: RefCell::new(
                VirtualDisplayController::new(topology).with_dry_run(true),
            ),
            software: SoftwareEncoder::Mf,
            tracks: BTreeMap::new(),
            latest_cursor: BTreeMap::new(),
            last_visible_cursor_surface: None,
            keyframe_recovery: KeyframeRecovery::new(),
            quality_reports: BTreeMap::new(),
            profiles: BTreeMap::new(),
            gdi_last_frame_ids: BTreeMap::new(),
            input: Arc::new(parking_lot::Mutex::new(input)),
            power: PowerManager::new(true),
            clipboard: Arc::new(parking_lot::Mutex::new(
                WinClipboardManager::new().with_dry_run(true),
            )),
            paste_cache: Arc::new(parking_lot::Mutex::new(
                prismadesk_host::clipboard_paste::PasteRequestCache::new(),
            )),
            emergency_release_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            audio: None,
            audio_enabled: false,
            pending_dxgi_observation_id: None,
            _dry_run: true,
            ffmpeg: None,
        }
    }

    #[test]
    fn gdi_path_refuses_undecodable_h264_420_before_creating_a_software_encoder() {
        use prismadesk_proto::Chroma420Caps;

        let caps = ClientCaps {
            supports_420: Some(Chroma420Caps {
                h264: false,
                hevc: true,
                av1: false,
            }),
            ..ClientCaps::default()
        };
        let mut backend = gdi_test_backend();
        let err = backend
            .configure_track(0, caps, EncodeQualityMode::AdaptiveWan, 60, 20_000)
            .expect_err(
                "GDI can only encode H.264 4:2:0 and must refuse a client that cannot decode it",
            );
        assert_eq!(err, UNDECODABLE_H264_420_REASON);
        assert!(
            backend.tracks.is_empty(),
            "no software encoder may be created"
        );
        assert!(backend.profiles.is_empty());
        assert!(backend.quality_reports.is_empty());
    }

    #[test]
    fn dxgi_retry_deferred_remains_a_typed_non_attempt() {
        let error = video_capture_error_from_dxgi(DxgiCaptureError::RetryDeferred {
            reason: "bind backoff".into(),
        });
        assert!(error.is_retry_deferred());
        assert!(error.message().contains("bind backoff"));
        let real = video_capture_error_from_dxgi(DxgiCaptureError::AccessLost);
        assert!(!real.is_retry_deferred());
    }

    #[test]
    fn gdi_without_driver_identity_cannot_create_or_delete_idd_outputs() {
        let topology = DisplayTopology {
            displays: vec![win_test_physical_descriptor(0, true, 0, 64, 64)],
            privacy_blank_screen: false,
        };
        for command in [
            VirtualDisplayCommand::CreateMonitor {
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                hdr: false,
                for_seamless_sandbox: false,
            },
            VirtualDisplayCommand::RemoveMonitor { display_id: 100 },
            VirtualDisplayCommand::MatchClientDisplays {
                specs: Vec::new(),
                restore_on_disconnect: false,
            },
            VirtualDisplayCommand::ReconcileClientDisplays {
                request_id: 1,
                displays: Vec::new(),
                restore_on_disconnect: false,
            },
        ] {
            assert!(check_gdi_virtual_display_permission(&topology, &command).is_err());
        }
        assert!(
            check_gdi_virtual_display_permission(
                &topology,
                &VirtualDisplayCommand::ResizeMonitor {
                    display_id: 0,
                    width: 1280,
                    height: 720,
                    refresh_hz: 60,
                    dpi_scale_percent: 100,
                },
            )
            .is_ok()
        );
        assert!(
            check_gdi_virtual_display_permission(
                &topology,
                &VirtualDisplayCommand::SetPrivacyBlankPhysicalMonitors { enabled: true },
            )
            .is_ok()
        );
    }

    #[test]
    fn gdi_mapping_rejects_same_ordinal_with_a_different_stable_identity() {
        let mut expected_display = win_test_physical_descriptor(0, true, 0, 64, 64);
        expected_display.name = "stable-a".into();
        let expected = DisplayTopology {
            displays: vec![expected_display],
            privacy_blank_screen: false,
        };
        let mut actual_display = win_test_physical_descriptor(0, true, 0, 64, 64);
        actual_display.name = "stable-b".into();
        let actual = DisplayTopology {
            displays: vec![actual_display],
            privacy_blank_screen: false,
        };
        assert!(!gdi_observation_matches_expected_identities(
            &expected, &actual
        ));
        let mut renumbered = actual.clone();
        renumbered.displays[0].display_id = 9;
        renumbered.displays[0].name = "stable-a".into();
        assert!(gdi_observation_matches_expected_identities(
            &expected,
            &renumbered
        ));
    }

    #[test]
    fn gdi_success_requires_surface_then_real_capture_probe() {
        let mut calls = Vec::new();
        verify_gdi_capture_with(
            &mut calls,
            |calls| {
                calls.push("surface");
                Ok(())
            },
            |calls| {
                calls.push("capture");
                Ok(())
            },
        )
        .expect("successful probe");
        assert_eq!(calls, ["surface", "capture"]);

        calls.clear();
        let error = verify_gdi_capture_with(
            &mut calls,
            |calls| {
                calls.push("surface");
                Ok(())
            },
            |calls| {
                calls.push("capture");
                Err("BitBlt failed".into())
            },
        )
        .expect_err("capture failure must be reported");
        assert_eq!(error, "BitBlt failed");
        assert_eq!(calls, ["surface", "capture"]);

        calls.clear();
        verify_gdi_capture_with(
            &mut calls,
            |calls| {
                calls.push("surface");
                Err("DIB failed".into())
            },
            |calls| {
                calls.push("capture");
                Ok(())
            },
        )
        .expect_err("surface failure must stop the probe");
        assert_eq!(calls, ["surface"]);
    }

    #[test]
    fn gdi_replacement_frame_id_continues_from_the_previous_last_frame() {
        assert_eq!(replacement_next_frame_id(None), 1);
        assert_eq!(replacement_next_frame_id(Some(0)), 1);
        assert_eq!(replacement_next_frame_id(Some(7)), 8);
        assert_eq!(replacement_next_frame_id(Some(u32::MAX)), 0);
    }

    #[test]
    fn gdi_multi_monitor_cursor_sampling_has_exactly_one_global_target() {
        let left = win_test_physical_descriptor(0, true, 0, 60, 60);
        let mut right = win_test_physical_descriptor(1, false, 100, 60, 60);
        right.desktop_x = 100;
        let displays = vec![left, right];
        let both = BTreeSet::from([0, 1]);
        let target = gdi_cursor_target_display(&displays, &both, Some(0), 120, 10, true);
        assert_eq!(target, Some(1));
        let emitted: Vec<u32> = displays
            .iter()
            .map(|display| display.display_id)
            .filter(|display_id| target == Some(*display_id))
            .collect();
        assert_eq!(emitted, [1], "only the display under the pointer emits");
        assert_eq!(
            gdi_cursor_target_display(&displays, &both, Some(0), 80, 10, true),
            Some(0),
            "a gap between displays explicitly hides the previous global cursor"
        );
        assert_eq!(
            gdi_cursor_target_display(&displays, &both, Some(1), 120, 10, false),
            Some(1),
            "one visibility loss update remains on the previous owner"
        );
        let only_left = BTreeSet::from([0]);
        assert_eq!(
            gdi_cursor_target_display(&displays, &only_left, Some(0), 120, 10, true),
            Some(0),
            "a pointer over an unstreamed display falls back to the still-reportable previous owner"
        );
        assert_eq!(
            gdi_cursor_target_display(&displays, &only_left, None, 120, 10, true),
            None,
            "an unstreamed display never becomes the cursor target"
        );
        assert_eq!(
            gdi_cursor_target_display(&displays, &BTreeSet::from([1]), Some(0), 80, 10, true),
            None,
            "a previous owner that is no longer reportable receives no update"
        );
    }

    #[test]
    fn gdi_cursor_unstreamed_display_handoff_emits_one_hidden_update_and_releases_owner() {
        let left = win_test_physical_descriptor(0, true, 0, 64, 64);
        let right = win_test_physical_descriptor(1, false, 64, 64, 64);
        let mut gdi = GdiCapture {
            adapter_name: "test-gdi".into(),
            screen_dc: ptr::null_mut(),
            displays: vec![left.clone(), right],
            device_display_ids: RefCell::new(BTreeMap::new()),
            surfaces: BTreeMap::new(),
            cursor_states: BTreeMap::new(),
            active_cursor_display: None,
            observed_topology: None,
            capture_verification: None,
        };
        gdi.surfaces.insert(
            left.display_id,
            GdiMonitorSurface::new(ptr::null_mut(), 0, 0, 64, 64)
                .expect("create a tiny off-screen DIB surface without touching the desktop"),
        );
        let shape = CursorShapePayload {
            format: CursorPixelFormat::Rgba8,
            width: 2,
            height: 2,
            hotspot_x: 0,
            hotspot_y: 0,
            pixels: vec![255; 16],
        };
        let mut shape_reads = 0usize;
        let first = gdi
            .sample_cursor_update(true, 10, 20, 1, |_| {
                shape_reads += 1;
                Some(shape.clone())
            })
            .expect("a visible pointer on the streamed display emits an update");
        assert_eq!(
            (first.surface_id, first.x, first.y, first.visible),
            (0, 10, 20, true)
        );
        assert!(first.shape.is_some());
        assert_eq!(gdi.active_cursor_display, Some(0));
        assert_eq!(shape_reads, 1);

        let moved = gdi
            .sample_cursor_update(true, 80, 10, 1, |_| {
                shape_reads += 1;
                Some(shape.clone())
            })
            .expect(
                "moving onto the unstreamed display emits one hidden update to the previous owner",
            );
        assert_eq!((moved.surface_id, moved.visible), (0, false));
        assert_eq!(gdi.active_cursor_display, None);
        assert_eq!(
            shape_reads, 1,
            "a hidden handoff update must not read the cursor shape"
        );

        // Make the 4 Hz keepalive due on the previous owner; releasing the owner must stop it
        // from emitting repeated hidden updates.
        gdi.cursor_states
            .get_mut(&0)
            .expect("the previous owner state remains cached")
            .last_sent_at = Some(Instant::now() - Duration::from_secs(5));
        assert!(
            gdi.sample_cursor_update(true, 80, 10, 1, |_| {
                shape_reads += 1;
                None
            })
            .is_none(),
            "a released owner must not keep sending keepalive hidden updates"
        );
        assert_eq!(gdi.active_cursor_display, None);

        let back = gdi
            .sample_cursor_update(true, 20, 30, 1, |_| {
                shape_reads += 1;
                Some(shape.clone())
            })
            .expect("re-entering the streamed display emits a visible update");
        assert_eq!(
            (back.surface_id, back.x, back.y, back.visible),
            (0, 20, 30, true)
        );
        assert_eq!(gdi.active_cursor_display, Some(0));

        gdi.remove_surface(0);
        assert!(
            gdi.sample_cursor_update(true, 30, 30, 1, |_| {
                shape_reads += 1;
                None
            })
            .is_none(),
            "a closed track releases the owner and emits nothing"
        );
        assert_eq!(gdi.active_cursor_display, None);
    }

    #[test]
    fn gdi_cursor_updates_track_position_visibility_and_shape_changes() {
        let shape = CursorShapePayload {
            format: CursorPixelFormat::Rgba8,
            width: 2,
            height: 2,
            hotspot_x: 0,
            hotspot_y: 0,
            pixels: vec![255; 16],
        };
        let mut state = GdiCursorState::default();
        let first = state
            .update(0, 0, 0, 1920, 1080, 10, 20, true, 1, Some(shape.clone()))
            .expect("the first sample emits an update");
        assert_eq!(
            (first.surface_id, first.x, first.y, first.visible),
            (0, 10, 20, true)
        );
        assert!(
            first.shape.is_some(),
            "the initial shape payload is sent in full"
        );
        assert!(
            state
                .update(0, 0, 0, 1920, 1080, 10, 20, true, 1, None)
                .is_none(),
            "an unchanged sample must not emit another update"
        );

        let moved = state
            .update(0, 0, 0, 1920, 1080, 15, 25, true, 1, None)
            .expect("movement emits an update");
        assert_eq!((moved.x, moved.y, moved.visible), (15, 25, true));
        assert!(moved.shape.is_none(), "a cached shape is omitted");

        let off_display = state
            .update(0, 0, 0, 1920, 1080, 1925, 25, true, 1, None)
            .expect("leaving the display emits visible=false");
        assert!(!off_display.visible);

        let new_shape = CursorShapePayload {
            pixels: vec![7; 16],
            ..shape.clone()
        };
        let back = state
            .update(0, 0, 0, 1920, 1080, 30, 40, true, 2, Some(new_shape))
            .expect("re-entering with a new cursor shape emits an update");
        assert!(back.visible);
        assert!(back.shape.is_some());
        assert_ne!(back.shape_hash, first.shape_hash);
    }

    fn win_test_physical_descriptor(
        display_id: u32,
        is_primary: bool,
        desktop_x: i32,
        width: u32,
        height: u32,
    ) -> DisplayDescriptor {
        DisplayDescriptor {
            display_id,
            name: format!("DISPLAY{display_id}"),
            gpu_adapter_name: "test-gdi".into(),
            is_primary,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x,
            desktop_y: 0,
            width,
            height,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        }
    }

    fn win_test_virtual_descriptor(display_id: u32, desktop_x: i32) -> DisplayDescriptor {
        DisplayDescriptor {
            display_id,
            name: format!("PRISMA_IDD_{display_id}"),
            gpu_adapter_name: "PrismaDesk Indirect Display Driver (IDD)".into(),
            is_primary: false,
            is_virtual_idd: true,
            is_seamless_sandbox: false,
            desktop_x,
            desktop_y: 0,
            width: 1280,
            height: 720,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        }
    }

    #[test]
    fn overlay_latest_physical_displays_keeps_latest_physical_and_command_virtual_outputs() {
        let latest = DisplayTopology {
            displays: vec![
                win_test_physical_descriptor(0, true, 0, 2560, 1440),
                win_test_physical_descriptor(1, false, 2560, 1024, 768),
                win_test_virtual_descriptor(100, 3584),
            ],
            privacy_blank_screen: false,
        };
        let command = DisplayTopology {
            displays: vec![
                win_test_physical_descriptor(0, true, 0, 1920, 1080),
                win_test_virtual_descriptor(100, 1920),
                win_test_virtual_descriptor(102, 4480),
            ],
            privacy_blank_screen: true,
        };
        let overlaid = overlay_latest_physical_displays(&latest, command);
        assert!(overlaid.privacy_blank_screen);
        let ids: Vec<u32> = overlaid.displays.iter().map(|d| d.display_id).collect();
        assert_eq!(ids, vec![0, 1, 100, 102]);
        assert_eq!(overlaid.displays[0].width, 2560, "latest physical wins");
        assert_eq!(
            overlaid.displays[1].width, 1024,
            "hotplug-added physical kept"
        );
        assert_eq!(
            overlaid.displays[2].desktop_x, 1920,
            "command virtual descriptor wins at its latest position"
        );
        assert_eq!(overlaid.displays[3].display_id, 102);

        let mut removed_virtual_command = DisplayTopology {
            displays: vec![
                win_test_physical_descriptor(0, true, 0, 1920, 1080),
                win_test_virtual_descriptor(102, 4480),
            ],
            privacy_blank_screen: false,
        };
        removed_virtual_command.privacy_blank_screen = false;
        let overlaid = overlay_latest_physical_displays(&latest, removed_virtual_command);
        let ids: Vec<u32> = overlaid.displays.iter().map(|d| d.display_id).collect();
        assert_eq!(
            ids,
            vec![0, 1, 102],
            "a virtual output removed by the command is not resurrected"
        );
    }

    #[test]
    fn physical_apply_does_not_mutate_virtual_controller_topology_or_identities() {
        let mut backend = gdi_test_backend();
        let controller_topology = backend
            .virtual_display
            .get_mut()
            .apply_command(VirtualDisplayCommand::CreateMonitor {
                width: 1280,
                height: 720,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                hdr: false,
                for_seamless_sandbox: false,
            })
            .expect("dry-run virtual display creation");
        backend.topology = controller_topology.clone();
        backend
            .input
            .lock()
            .mapper_mut()
            .update_from_topology(&backend.topology);
        let controller_before = backend.virtual_display.borrow().topology().clone();
        let identities_before = backend.virtual_display.borrow().idd_os_identity_snapshot();
        let virtual_before = controller_before
            .displays
            .iter()
            .find(|display| display.is_virtual_idd)
            .cloned()
            .expect("session-owned virtual display");

        // Dry-run enumeration returns the cached backend topology without touching the
        // virtual-display controller.
        let enumerated = backend
            .enumerate_physical_topology()
            .expect("dry-run physical enumeration");
        assert_eq!(enumerated.displays, backend.topology.displays);
        assert_eq!(
            backend.virtual_display.borrow().topology(),
            &controller_before
        );

        // A confirmed physical hotplug removes physical display 0 while the session keeps the
        // virtual output descriptor. Applying this must not call any virtual controller commit.
        let merged = DisplayTopology {
            displays: vec![virtual_before.clone()],
            privacy_blank_screen: false,
        };
        backend.apply_physical_topology(merged.clone());
        assert_eq!(
            backend.virtual_display.borrow().topology(),
            &controller_before,
            "poll-driven apply must not commit controller topology or drop its stale physical entry"
        );
        assert_eq!(
            backend.virtual_display.borrow().idd_os_identity_snapshot(),
            identities_before,
            "poll-driven apply must not rewrite IDD identities"
        );
        let visible = backend.topology();
        assert_eq!(visible.displays, merged.displays);
        assert_eq!(
            visible
                .displays
                .iter()
                .find(|display| display.is_virtual_idd),
            Some(&virtual_before)
        );
        match &backend.capture {
            Capture::Gdi(gdi) => {
                assert!(
                    gdi.displays.is_empty(),
                    "GDI physical cache follows the merged physical set only"
                );
                assert!(gdi.surfaces.is_empty());
            }
            Capture::Dxgi(_) => panic!("test backend uses GDI capture"),
        }
    }

    #[test]
    fn gdi_physical_apply_releases_disappeared_surface_and_cursor_state() {
        let physical = win_test_physical_descriptor(0, true, 0, 64, 64);
        let mut gdi = GdiCapture {
            adapter_name: "test-gdi".into(),
            screen_dc: ptr::null_mut(),
            displays: vec![physical.clone()],
            device_display_ids: RefCell::new(BTreeMap::new()),
            surfaces: BTreeMap::new(),
            cursor_states: BTreeMap::new(),
            active_cursor_display: None,
            observed_topology: None,
            capture_verification: None,
        };
        let surface = GdiMonitorSurface::new(ptr::null_mut(), 0, 0, 4, 4)
            .expect("create a tiny off-screen DIB surface without touching the desktop");
        gdi.surfaces.insert(physical.display_id, surface);
        gdi.cursor_states
            .insert(physical.display_id, GdiCursorState::default());
        let removed = DisplayTopology {
            displays: vec![win_test_virtual_descriptor(100, 0)],
            privacy_blank_screen: false,
        };
        gdi.apply_physical_topology(&removed);
        assert!(
            gdi.surfaces.is_empty(),
            "disappeared output must release its GDI surface immediately"
        );
        assert!(
            gdi.cursor_states.is_empty(),
            "disappeared output must release its cursor state immediately"
        );
        assert!(
            gdi.displays.is_empty(),
            "virtual outputs are not GDI targets"
        );
    }

    #[test]
    fn gdi_observation_distinguishes_read_failure_from_genuine_empty_topology() {
        let failure = gdi_topology_from_observation(
            "test-gdi",
            Err("EnumDisplayMonitors failed: synthetic".into()),
            Some((0, 0, 1920, 1080)),
            false,
        )
        .expect_err("a GDI read failure must not look like an empty topology");
        assert!(failure.contains("EnumDisplayMonitors failed: synthetic"));

        let empty = gdi_topology_from_observation("test-gdi", Ok(Vec::new()), None, false)
            .expect("a successful empty enumeration without a desktop is a valid observation");
        assert!(empty.displays.is_empty());

        let fallback = gdi_topology_from_observation(
            "test-gdi",
            Ok(Vec::new()),
            Some((-10, 5, 1280, 720)),
            true,
        )
        .expect("a successful empty enumeration falls back to the virtual screen");
        assert!(fallback.privacy_blank_screen);
        assert_eq!(fallback.displays.len(), 1);
        assert_eq!(fallback.displays[0].display_id, 0);
        assert_eq!(fallback.displays[0].name, "显示器 1（GDI 抓屏）");
        assert_eq!(
            (
                fallback.displays[0].desktop_x,
                fallback.displays[0].desktop_y
            ),
            (-10, 5)
        );
        assert_eq!(
            (fallback.displays[0].width, fallback.displays[0].height),
            (1280, 720)
        );
        assert!(fallback.displays[0].is_primary);
        assert!(!fallback.displays[0].is_virtual_idd);

        let monitors = vec![
            RawEnumMonitor {
                device_name: String::new(),
                is_primary: false,
                desktop_x: 0,
                desktop_y: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 120,
                dpi_scale_percent: 150,
                is_virtual_idd: false,
            },
            RawEnumMonitor {
                device_name: "\\\\.\\DISPLAY2".into(),
                is_primary: true,
                desktop_x: 1920,
                desktop_y: 0,
                width: 2560,
                height: 1440,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                is_virtual_idd: false,
            },
        ];
        let observed = gdi_topology_from_observation(
            "test-gdi",
            Ok(monitors),
            Some((0, 0, 4480, 1440)),
            false,
        )
        .expect("successful enumeration yields descriptors");
        assert_eq!(observed.displays.len(), 2);
        assert_eq!(observed.displays[0].display_id, 0);
        assert_eq!(observed.displays[0].name, "显示器 1");
        assert!(
            observed.displays[0].is_primary,
            "the first display is forced primary when no monitor is flagged"
        );
        assert_eq!(observed.displays[0].refresh_hz, 120);
        assert_eq!(observed.displays[0].dpi_scale_percent, 150);
        assert_eq!(observed.displays[1].display_id, 1);
        assert_eq!(observed.displays[1].name, "\\\\.\\DISPLAY2");
        assert!(observed.displays[1].is_primary);
        assert_eq!(observed.displays[1].desktop_x, 1920);
        assert_eq!(
            (observed.displays[1].width, observed.displays[1].height),
            (2560, 1440)
        );
    }

    #[test]
    fn assign_stable_gdi_display_ids_preserves_ids_across_primary_swap() {
        let mut table = BTreeMap::new();
        let mut first = vec![
            win_test_physical_descriptor(0, true, 0, 1920, 1080),
            win_test_physical_descriptor(1, false, 1920, 1920, 1080),
        ];
        first[0].name = r"\\.\DISPLAY1".into();
        first[1].name = r"\\.\DISPLAY2".into();
        assign_stable_gdi_display_ids(&mut table, &mut first);
        assert_eq!((first[0].display_id, first[1].display_id), (0, 1));

        // Primary swap reverses sorted GDI order: DISPLAY2 comes first with index 0.
        let mut swapped = vec![
            win_test_physical_descriptor(0, true, 0, 1920, 1080),
            win_test_physical_descriptor(1, false, -1920, 1920, 1080),
        ];
        swapped[0].name = r"\\.\DISPLAY2".into();
        swapped[1].name = r"\\.\DISPLAY1".into();
        assign_stable_gdi_display_ids(&mut table, &mut swapped);
        assert_eq!((swapped[0].display_id, swapped[1].display_id), (1, 0));
    }

    #[test]
    fn gdi_physical_apply_updates_existing_surfaces_without_preallocating_new_displays() {
        let existing = win_test_physical_descriptor(0, true, 0, 64, 64);
        let mut gdi = GdiCapture {
            adapter_name: "test-gdi".into(),
            screen_dc: ptr::null_mut(),
            displays: vec![existing.clone()],
            device_display_ids: RefCell::new(BTreeMap::new()),
            surfaces: BTreeMap::new(),
            cursor_states: BTreeMap::new(),
            active_cursor_display: None,
            observed_topology: None,
            capture_verification: None,
        };
        gdi.surfaces.insert(
            existing.display_id,
            GdiMonitorSurface::new(ptr::null_mut(), 0, 0, 64, 64)
                .expect("create a tiny off-screen DIB surface without touching the desktop"),
        );
        let resized = win_test_physical_descriptor(0, true, 20, 128, 96);
        let added = win_test_physical_descriptor(1, false, 160, 64, 64);
        let topology = DisplayTopology {
            displays: vec![
                resized.clone(),
                added.clone(),
                win_test_virtual_descriptor(100, 400),
            ],
            privacy_blank_screen: false,
        };
        gdi.apply_physical_topology(&topology);

        assert_eq!(gdi.displays, vec![resized.clone(), added.clone()]);
        let surface = gdi
            .surfaces
            .get(&resized.display_id)
            .expect("an existing display keeps its surface after a resize");
        assert_eq!((surface.width, surface.height), (128, 96));
        assert_eq!((surface.origin_x, surface.origin_y), (20, 0));
        assert!(
            !gdi.surfaces.contains_key(&added.display_id),
            "a newly attached display must not preallocate a surface before configure_track"
        );
        assert_eq!(gdi.surfaces.len(), 1);
    }

    #[test]
    fn rdp_entry_rejection_blocks_default_nvenc_and_mf_modes_before_probe() {
        for mode in ["", "nvenc", "mf"] {
            assert_eq!(
                rdp_session_entry_rejection(mode, true),
                Some(RDP_SESSION_GUIDANCE),
                "mode '{mode}' must be rejected immediately in an RDP session"
            );
            assert_eq!(rdp_session_entry_rejection(mode, false), None);
        }
        assert_eq!(rdp_session_entry_rejection("software", true), None);
        assert_eq!(rdp_session_entry_rejection("software", false), None);
    }
}
