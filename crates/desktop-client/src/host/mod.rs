//! Host side of the peer client: lets other machines connect to this one.
//!
//! The protocol logic here is platform-neutral. It speaks the same wire protocol as
//! `prismadesk-host` (signaling registration, hole punching, E2EE control, FEC video shards) but
//! owns its own lifecycle so a desktop app can start, stop and reconnect it, and it adds a
//! direct-LAN listener so two machines on one network need no server at all.
//!
//! Layout:
//! - `agent`: `HostAgent` owns the lifecycle (signaling registration, hole-punch rendezvous and
//!   the direct-LAN listener) and reports `HostEvent`s to the UI.
//! - `session`: the per-connection session loop. The host is only run when the desktop client
//!   is configured with `RoleMode::HostOrPeer` and `allow_incoming` enabled.
//! - `backend`: the `HostBackend` trait separating screen capture, encoding, input, power,
//!   clipboard and audio from the platform-neutral protocol logic.
//! - `win` / `win_mf` (Windows) and `macos` (macOS): the platform backends.
//!
//! Entry points: `settings_from_config` maps the persisted client configuration to
//! `HostSettings`, `backend_factory` / `create_backend` construct the platform backend on each
//! session media thread, and `HostAgent` is re-exported for the UI.

/// Host lifecycle: signaling registration, hole-punch rendezvous and the direct-LAN listener.
pub mod agent;
/// Platform boundary trait and the shared capture / encode / input data types.
pub mod backend;
/// Cross-platform atomic `PasteText` validation, deduplication and write/recheck/inject helper.
pub mod paste;
/// Per-connection session loop implementing the host side of the wire protocol.
pub mod session;

/// macOS host backend: ScreenCaptureKit capture, VideoToolbox HEVC encoding and CoreGraphics
/// input injection.
#[cfg(target_os = "macos")]
pub mod macos;
/// Windows host backend: DXGI capture with NVENC, with a GDI + Media Foundation / FFmpeg
/// fallback.
#[cfg(windows)]
pub mod win;
/// Media Foundation H.264 encoder used by the Windows host fallback path.
#[cfg(windows)]
pub mod win_mf;

use std::sync::Arc;

use backend::HostBackend;
use prismadesk_proto::EncodeQualityMode;

pub use agent::{HostAgent, HostEvent, HostStatus};

/// Everything the host side needs that is not a per-session secret.
#[derive(Debug, Clone)]
pub struct HostSettings {
    /// Device id other machines connect to.
    pub device_id: String,
    /// Human-readable name shown to connecting peers.
    pub device_name: String,
    /// Password peers must prove; `None` = open access.
    pub password: Option<String>,
    /// Requested encode quality mode; each track is negotiated with the peer capabilities.
    pub quality: EncodeQualityMode,
    /// Requested frame rate in frames per second, as sent to each track setup.
    pub target_fps: u16,
    /// Bitrate ceiling in kbit/s, as sent to each track setup.
    pub max_bitrate_kbps: u32,
    /// Percentage of FEC parity overhead added to video shards.
    pub fec_overhead_percent: u8,
}

/// Host settings derived from the persisted client configuration.
///
/// `target_fps` is clamped to `15..=360` and `max_bitrate_kbps` to `1_000..=500_000`;
/// `fec_overhead_percent` is fixed at 20. The password comes from
/// `AppConfig::host_password`, where `None` means passwordless access.
pub fn settings_from_config(cfg: &crate::config::AppConfig) -> HostSettings {
    HostSettings {
        device_id: cfg.device_id.clone(),
        device_name: cfg.device_name.clone(),
        password: cfg.host_password(),
        quality: cfg.quality_mode(),
        target_fps: cfg.max_fps.clamp(15, 360),
        max_bitrate_kbps: cfg.max_bitrate_kbps.clamp(1_000, 500_000),
        fec_overhead_percent: 20,
    }
}

/// Backend factory bound to one `ffmpeg` setting; called on each session's media thread.
///
/// The returned closure clones the `ffmpeg` path and delegates to [`create_backend`], so
/// each session gets its own backend instance on its own media thread.
pub fn backend_factory(ffmpeg: String) -> session::BackendFactory {
    Arc::new(move || create_backend(&ffmpeg))
}

/// Creates the platform's capture / encode / input backend.
///
/// On Windows this is [`win::WinBackend::new`]; on macOS it is `MacBackend::new`, which
/// ignores `ffmpeg`. Other platforms have no backend and return an error.
///
/// # Errors
///
/// Returns the backend constructor error when the platform has no usable capture / encode
/// path (for example no hardware encoder and no usable software encoder), or when the
/// platform has no host backend at all.
pub fn create_backend(ffmpeg: &str) -> Result<Box<dyn HostBackend>, String> {
    #[cfg(windows)]
    {
        win::WinBackend::new(ffmpeg).map(|b| Box::new(b) as Box<dyn HostBackend>)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = ffmpeg;
        macos::MacBackend::new().map(|b| Box::new(b) as Box<dyn HostBackend>)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = ffmpeg;
        Err("this platform has no host backend".into())
    }
}
