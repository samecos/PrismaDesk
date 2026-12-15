//! Host side of the peer client: lets other machines connect to this one.
//!
//! The protocol logic here is platform-neutral. It speaks the same wire protocol as
//! `prismadesk-host` (signaling registration, hole punching, E2EE control, FEC video shards) but
//! owns its own lifecycle so a desktop app can start, stop and reconnect it, and it adds a
//! direct-LAN listener so two machines on one network need no server at all.

pub mod agent;
pub mod backend;
pub mod session;

#[cfg(windows)]
pub mod win;
#[cfg(windows)]
pub mod win_mf;
#[cfg(target_os = "macos")]
pub mod macos;

use std::sync::Arc;

use backend::HostBackend;
use prismadesk_proto::EncodeQualityMode;

pub use agent::{HostAgent, HostEvent, HostStatus};

/// Everything the host side needs that is not a per-session secret.
#[derive(Debug, Clone)]
pub struct HostSettings {
    /// Device id other machines connect to.
    pub device_id: String,
    pub device_name: String,
    /// Password peers must prove; `None` = open access.
    pub password: Option<String>,
    pub quality: EncodeQualityMode,
    pub target_fps: u16,
    pub max_bitrate_kbps: u32,
    pub fec_overhead_percent: u8,
}

/// Host settings derived from the persisted client configuration.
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
pub fn backend_factory(ffmpeg: String) -> session::BackendFactory {
    Arc::new(move || create_backend(&ffmpeg))
}

/// Creates the platform's capture / encode / input backend.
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
