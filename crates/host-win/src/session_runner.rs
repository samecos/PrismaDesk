//! Async Windows Host Runtime connecting to `prismadesk-serverd`, performing NAT probing and
//! simultaneous UDP hole punching + Relay hot-standby via `HybridSessionTransport`, and driving
//! zero-copy video streaming, 0ms cursor fast-path updates, audio capture, NACK/RFI feedback,
//! virtual displays, Seamless RemoteApp, input injection, and power management.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use prismadesk_net::{
    DeviceIdentity, EncodedVideoShard, FecVideoPacketizer, HybridSessionTransport,
    InboundMediaEvent, OutboundShardRetransmitCache, SessionCipher,
    probe_nat_and_reflexive_candidates, read_maybe_encrypted_signaling_frame,
    write_signaling_frame_auto,
};
use prismadesk_proto::{
    AudioCaptureScope, AudioPacket, ClipboardFormatKind, ClipboardPayload, ControlMessage,
    CursorFastUpdate, DEFAULT_SIGNALING_PORT, DEFAULT_STUN_PRIMARY_PORT,
    DEFAULT_STUN_SECONDARY_PORT, DeviceRole, DisplayMappingReport, DisplayMappingStatus,
    EncodeQualityMode, SeamlessClientCommand, SeamlessWindowEvent, SessionViewMode,
    SignalingMessage, VideoFeedback, VideoTrackConfig, VirtualDisplayCommand,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::net::TcpStream;
use tracing::{debug, info, warn};

use crate::audio_wasapi::{
    AudioCaptureBackend, AudioCaptureConfig, VirtualSilentAudioCapturer, create_best_audio_capturer,
};
use crate::capture_dxgi_wgc::{CaptureTarget, FrameCaptureBackend, SyntheticTestCaptureBackend};
use crate::clipboard_win::{ClipboardError, WinClipboardManager};
use crate::encode_nvenc::{
    ClientCodecCaps, EncodedFrameOutput, EncoderError, GpuCapabilityProfile, NvencSessionConfig,
    VideoEncoderBackend, create_best_encoder, probe_nvenc_driver_caps,
};
use crate::input_power::{PowerManager, Win32InputInjector};
use crate::seamless_app::SeamlessAppController;
use crate::virtual_display::VirtualDisplayController;

#[derive(Debug, Error)]
pub enum HostError {
    #[error("network error: {0}")]
    Net(#[from] prismadesk_net::NetError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("capture error: {0}")]
    Capture(#[from] crate::capture_dxgi_wgc::CaptureError),
    #[error("encoder error: {0}")]
    Encoder(#[from] crate::encode_nvenc::EncoderError),
    #[error("virtual display error: {0}")]
    VirtualDisplay(#[from] crate::virtual_display::VirtualDisplayError),
    #[error("audio error: {0}")]
    Audio(#[from] crate::audio_wasapi::AudioError),
    #[error("input/power error: {0}")]
    InputPower(#[from] crate::input_power::InputPowerError),
    #[error("clipboard error: {0}")]
    Clipboard(#[from] ClipboardError),
    #[error("signaling rejected registration: {0}")]
    SignalingRejected(String),
    #[error("invalid address '{addr}': {reason}")]
    InvalidAddress { addr: String, reason: String },
}

/// Persistent / CLI configuration for `prismadesk-host`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostConfig {
    pub server_addr: String,
    pub stun_primary: String,
    pub stun_secondary: String,
    pub device_id: String,
    pub device_name: String,
    pub cluster_key: Option<String>,
    pub access_password: Option<String>,
    pub default_quality: EncodeQualityMode,
    pub target_fps: u16,
    pub max_bitrate_kbps: u32,
    pub fec_overhead_percent: u8,
    pub retransmit_cache_size: usize,
    pub service_mode: bool,
    pub dry_run_power: bool,
    /// Refuse to stream when the hardware NVENC encoder is unavailable instead of falling back
    /// to the synthetic test encoder.
    #[serde(default)]
    pub require_hardware_encoder: bool,
}

impl HostConfig {
    /// Access password enforced for incoming peers. `None` (or an empty string) means the host
    /// allows passwordless access.
    pub fn effective_access_password(&self) -> Option<&str> {
        self.access_password.as_deref().filter(|pw| !pw.is_empty())
    }
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            server_addr: format!("127.0.0.1:{DEFAULT_SIGNALING_PORT}"),
            stun_primary: format!("127.0.0.1:{DEFAULT_STUN_PRIMARY_PORT}"),
            stun_secondary: format!("127.0.0.1:{DEFAULT_STUN_SECONDARY_PORT}"),
            device_id: "win-host-rtx5070ti".into(),
            device_name: "Windows RTX 5070 Ti Workstation".into(),
            cluster_key: None,
            access_password: None,
            default_quality: EncodeQualityMode::VisualLossless444,
            target_fps: 120,
            max_bitrate_kbps: 150_000,
            fec_overhead_percent: 20,
            retransmit_cache_size: 2048,
            service_mode: false,
            dry_run_power: false,
            require_hardware_encoder: false,
        }
    }
}

/// Immediate outbound actions produced while handling a `ControlMessage`.
#[derive(Debug)]
pub enum SessionOutboundAction {
    Control(ControlMessage),
    RetransmitShard(EncodedVideoShard),
}

/// Output produced by one streaming media tick.
#[derive(Debug, Default)]
pub struct MediaTickOutput {
    pub cursor: Option<CursorFastUpdate>,
    pub video_shards: Vec<EncodedVideoShard>,
    pub audio: Option<AudioPacket>,
    pub audio_packets: Vec<AudioPacket>,
    pub seamless_events: Vec<SeamlessWindowEvent>,
}

/// One encoded frame tagged with the video track it belongs to.
#[derive(Debug, Clone)]
pub struct TrackFrame {
    pub track_id: u16,
    pub frame: EncodedFrameOutput,
}

/// Phase A of one media tick: GPU capture and encode are done, FEC is not applied yet.
#[derive(Debug, Default)]
pub struct RawMediaTick {
    pub cursors: Vec<CursorFastUpdate>,
    pub frames: Vec<TrackFrame>,
    pub audio: Option<AudioPacket>,
    pub audio_packets: Vec<AudioPacket>,
    pub seamless_events: Vec<SeamlessWindowEvent>,
    pub fec_overhead_percent: u8,
}

/// Computes microsecond-precision frame pacing interval for `15Hz`–`360Hz` high-refresh displays
/// (`160Hz` -> exact `6_250 µs`, `240Hz` -> `4_166 µs`, `360Hz` -> `2_777 µs`).
pub fn compute_frame_period(target_fps: u16) -> Duration {
    let clamped_fps = target_fps.clamp(15, 360) as u64;
    Duration::from_micros((1_000_000 / clamped_fps).max(2_500))
}

/// Constant-time 32-byte digest comparison (XOR fold with `black_box` barrier against timing side channels).
#[inline(never)]
pub fn constant_time_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut acc = 0u8;
    for i in 0..32 {
        acc |= std::hint::black_box(a[i] ^ b[i]);
    }
    std::hint::black_box(acc) == 0
}

/// Phase B of a media tick: GF(256) FEC packetization. CPU-bound and independent of the engine,
/// so the session runner runs it off the async workers without holding the engine lock.
pub fn packetize_media_tick(
    tick: &RawMediaTick,
) -> Result<Vec<EncodedVideoShard>, prismadesk_net::NetError> {
    let packetizer = FecVideoPacketizer::new(tick.fec_overhead_percent);
    let mut shards = Vec::new();
    for track_frame in &tick.frames {
        let frame = &track_frame.frame;
        shards.extend(packetizer.packetize_frame_with_pts(
            track_frame.track_id,
            frame.substream_id,
            frame.frame_id,
            frame.is_keyframe,
            frame.is_intra_refresh,
            frame.host_encode_us,
            frame.format_tag,
            frame.capture_pts_us,
            &frame.bitstream,
        )?);
    }
    Ok(shards)
}

/// One video track: a capture target (one display) and its own encoder.
struct TrackState {
    display_id: u32,
    target: CaptureTarget,
    encoder: Box<dyn VideoEncoderBackend>,
}

/// Self-contained per-session Host media & control engine.
/// Decoupled from socket I/O so every feedback loop (NACK, RFI, Virtual Display, Seamless App,
/// Auth, Input/Power, Privacy Mode, Clipboard) is directly unit-testable on any OS.
pub struct HostSessionEngine {
    config: HostConfig,
    session_id: u64,
    authenticated: bool,
    allow_unsalted_auth: bool,
    session_origin: Instant,
    audio_enabled: bool,
    last_audio_seq: u32,
    gpu_profile: GpuCapabilityProfile,
    client_caps: ClientCodecCaps,
    view_mode: SessionViewMode,
    /// A reconciled selection may deliberately be empty; legacy `None` keeps the old defaults.
    mapped_display_ids: Option<Vec<u32>>,
    /// One track per active display. Declared before the capture backend so encoders are
    /// dropped first: NVENC must unregister the capture surface before the D3D11 device is released.
    tracks: BTreeMap<u16, TrackState>,
    /// D3D11 device used to create per-track hardware encoders (`None` = synthetic encoders).
    d3d11_device: Option<*mut c_void>,
    capture: Box<dyn FrameCaptureBackend>,
    /// Shared with the media pipeline so shards are recorded without the engine lock.
    retransmit_cache: Arc<Mutex<OutboundShardRetransmitCache>>,
    virtual_display: VirtualDisplayController,
    seamless: SeamlessAppController,
    audio: Box<dyn AudioCaptureBackend>,
    input: Win32InputInjector,
    power: PowerManager,
    clipboard: WinClipboardManager,
    last_clipboard: Option<ClipboardPayload>,
}

// SAFETY: the raw D3D11 device pointer is only used to create encoders while the engine lock is held.
unsafe impl Send for HostSessionEngine {}

impl HostSessionEngine {
    pub fn new(
        config: HostConfig,
        capture: Box<dyn FrameCaptureBackend>,
        mut audio: Box<dyn AudioCaptureBackend>,
        gpu_profile: GpuCapabilityProfile,
        d3d11_device: Option<*mut c_void>,
    ) -> Result<Self, HostError> {
        let session_origin = Instant::now();
        audio.set_pts_origin(session_origin);

        let is_synthetic = d3d11_device.is_none();
        let initial_topology = capture.enumerate_displays()?;
        let mut input = Win32InputInjector::new();
        if is_synthetic {
            input = input.with_dry_run(true);
        }
        input.mapper_mut().update_from_topology(&initial_topology);

        let initial_display_ids = initial_topology
            .displays
            .first()
            .map(|d| vec![d.display_id])
            .unwrap_or_else(|| vec![0]);

        let mut virtual_display = VirtualDisplayController::new(initial_topology);
        if is_synthetic {
            virtual_display = virtual_display.with_dry_run(true);
        }
        let clipboard = WinClipboardManager::new().with_dry_run(is_synthetic);
        let retransmit_cache = Arc::new(Mutex::new(OutboundShardRetransmitCache::new(
            config.retransmit_cache_size,
        )));
        let power = PowerManager::new(config.dry_run_power);

        let authenticated = config.effective_access_password().is_none();
        let mut engine = Self {
            config,
            session_id: 0,
            authenticated,
            allow_unsalted_auth: false,
            session_origin,
            audio_enabled: true,
            last_audio_seq: 0,
            gpu_profile,
            client_caps: ClientCodecCaps::default(),
            view_mode: SessionViewMode::FullDesktop {
                active_display_ids: initial_display_ids,
            },
            mapped_display_ids: None,
            tracks: BTreeMap::new(),
            d3d11_device,
            capture,
            retransmit_cache,
            virtual_display,
            seamless: SeamlessAppController::new(),
            audio,
            input,
            power,
            clipboard,
            last_clipboard: None,
        };
        engine.ensure_tracks();
        Ok(engine)
    }

    /// Creates a default synthetic RTX 5070 Ti session engine for cross-platform simulation & testing.
    pub fn new_synthetic_rtx5070ti(
        config: HostConfig,
        width: u32,
        height: u32,
    ) -> Result<Self, HostError> {
        let gpu = GpuCapabilityProfile::rtx_5070_ti();
        let capture = Box::new(SyntheticTestCaptureBackend::new(
            width,
            height,
            gpu.adapter_name.clone(),
        ));
        // Deterministic silent audio keeps the synthetic engine reproducible on every OS;
        // the real WASAPI loopback capturer is wired in `new_platform_best`.
        let audio = Box::new(VirtualSilentAudioCapturer::new(
            AudioCaptureConfig::default(),
        ));
        Self::new(config, capture, audio, gpu, None)
    }

    /// Brings the track set in line with the view mode and topology: one track, with its own
    /// encoder, per active display. Returns `RemoveVideoTrack` for closed tracks plus
    /// `ConfigureVideoTrack` per active track so the client learns the track layout, codec and geometry.
    fn ensure_tracks(&mut self) -> Vec<SessionOutboundAction> {
        let mut actions = Vec::new();
        let desired: Vec<(u32, CaptureTarget)> = match &self.view_mode {
            SessionViewMode::FullDesktop { active_display_ids } => {
                let ids: Vec<u32> = if let Some(allowed) = &self.mapped_display_ids {
                    if active_display_ids.is_empty() {
                        allowed.clone()
                    } else {
                        active_display_ids
                            .iter()
                            .copied()
                            .filter(|id| allowed.contains(id))
                            .collect()
                    }
                } else if active_display_ids.is_empty() {
                    self.virtual_display
                        .topology()
                        .displays
                        .iter()
                        .map(|d| d.display_id)
                        .collect()
                } else {
                    active_display_ids.clone()
                };
                ids.into_iter()
                    .filter(|id| self.virtual_display.find_display(*id).is_some())
                    .map(|id| (id, CaptureTarget::DesktopDisplay { display_id: id }))
                    .collect()
            }
            SessionViewMode::SeamlessApp { .. } => {
                let target = self.current_capture_target();
                let display_id = match target {
                    CaptureTarget::DesktopDisplay { display_id } => display_id,
                    CaptureTarget::SeamlessWindow { .. } => 0,
                };
                vec![(display_id, target)]
            }
        };

        // Drop tracks whose display is no longer active (dropping the encoder closes its session).
        let wanted: Vec<u32> = desired.iter().map(|(id, _)| *id).collect();
        let stale: Vec<u16> = self
            .tracks
            .iter()
            .filter(|(_, track)| !wanted.contains(&track.display_id))
            .map(|(id, _)| *id)
            .collect();
        for track_id in stale {
            self.tracks.remove(&track_id);
            info!(track_id, "removed video track");
            actions.push(SessionOutboundAction::Control(
                ControlMessage::RemoveVideoTrack { track_id },
            ));
        }

        for (display_id, target) in desired {
            let Some(disp) = self.virtual_display.find_display(display_id).cloned() else {
                continue;
            };
            if let Some(track) = self
                .tracks
                .values_mut()
                .find(|t| t.display_id == display_id)
            {
                track.target = target;
                let curr_cfg = track.encoder.config();
                if curr_cfg.width != disp.width || curr_cfg.height != disp.height {
                    let resized_cfg = NvencSessionConfig::negotiate(
                        &self.gpu_profile,
                        &self.client_caps,
                        self.config.default_quality,
                        disp.width,
                        disp.height,
                        self.config.target_fps,
                        self.config.max_bitrate_kbps,
                    );
                    let _ = track.encoder.reconfigure(resized_cfg);
                }
                continue;
            }
            let track_id = self
                .tracks
                .keys()
                .next_back()
                .map_or(1, |max| max.saturating_add(1));
            let cfg = NvencSessionConfig::negotiate(
                &self.gpu_profile,
                &self.client_caps,
                self.config.default_quality,
                disp.width,
                disp.height,
                self.config.target_fps,
                self.config.max_bitrate_kbps,
            );
            let encoder = create_best_encoder(
                cfg.clone(),
                self.d3d11_device.unwrap_or(std::ptr::null_mut()),
            );
            info!(
                track_id,
                display_id,
                backend = encoder.backend_name(),
                codec = ?cfg.codec,
                chroma = ?cfg.chroma,
                width = disp.width,
                height = disp.height,
                "created video track"
            );
            self.tracks.insert(
                track_id,
                TrackState {
                    display_id,
                    target,
                    encoder,
                },
            );
        }

        actions.extend(self.tracks.iter().map(|(track_id, track)| {
            let cfg = track.encoder.config();
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(VideoTrackConfig {
                track_id: *track_id,
                target_id: track.display_id as u64,
                codec: cfg.codec,
                chroma: cfg.chroma,
                bit_depth: cfg.bit_depth,
                quality_mode: cfg.quality_mode,
                width: cfg.width,
                height: cfg.height,
                target_fps: cfg.target_fps,
                max_bitrate_kbps: cfg.max_bitrate_kbps,
                intra_refresh: cfg.intra_refresh,
            }))
        }));
        actions
    }

    /// Creates the best platform-native session engine (DXGI/WGC + NVENC + WASAPI on Windows,
    /// synthetic RTX 5070 Ti fallback elsewhere).
    pub fn new_platform_best(config: HostConfig) -> Result<Self, HostError> {
        #[cfg(windows)]
        {
            use crate::capture_dxgi_wgc::windows_dxgi::DxgiWgcCaptureBackend;
            use windows::core::Interface;

            if let Ok(dxgi) = DxgiWgcCaptureBackend::new(0) {
                let topo = dxgi.enumerate_displays()?;
                let gpu_name = topo
                    .displays
                    .first()
                    .map(|d| d.gpu_adapter_name.clone())
                    .unwrap_or_else(|| "NVIDIA GeForce RTX 5070 Ti".into());
                let mut gpu = GpuCapabilityProfile::detect_from_adapter_name(&gpu_name);
                let raw_dev = dxgi.d3d11_device().as_raw();
                if let Some(caps) = probe_nvenc_driver_caps(raw_dev) {
                    info!(?caps, "probed NVENC driver capabilities");
                    gpu.apply_driver_caps(&caps);
                }
                let audio = create_best_audio_capturer(AudioCaptureConfig::default());
                // One track, with its own encoder, is created per active display in `new`.
                return Self::new(config, Box::new(dxgi), audio, gpu, Some(raw_dev));
            }
        }
        Self::new_synthetic_rtx5070ti(config, 1920, 1080)
    }

    pub fn is_authenticated(&self) -> bool {
        self.authenticated
    }

    pub fn set_session_id(&mut self, session_id: u64) {
        self.session_id = session_id;
    }

    pub fn session_id(&self) -> u64 {
        self.session_id
    }

    /// Explicitly opts into accepting legacy unsalted `SHA256(password)` proofs even when a non-zero
    /// `session_id` is bound (disabled by default to defeat cross-session proof replay).
    pub fn set_allow_unsalted_auth(&mut self, allow: bool) {
        self.allow_unsalted_auth = allow;
    }

    /// Session-relative monotonic presentation clock in microseconds (shared across all video tracks & WASAPI audio).
    pub fn monotonic_pts_us(&self) -> u64 {
        self.session_origin.elapsed().as_micros().max(1) as u64
    }

    pub fn gpu_profile(&self) -> &GpuCapabilityProfile {
        &self.gpu_profile
    }

    /// Encoder of one video track.
    pub fn track_encoder(&self, track_id: u16) -> Option<&dyn VideoEncoderBackend> {
        self.tracks.get(&track_id).map(|t| t.encoder.as_ref())
    }

    pub fn track_ids(&self) -> Vec<u16> {
        self.tracks.keys().copied().collect()
    }

    /// True when every active track is encoded by the GPU hardware encoder.
    pub fn all_tracks_hardware(&self) -> bool {
        !self.tracks.is_empty() && self.tracks.values().all(|t| t.encoder.is_hardware())
    }

    pub fn virtual_display(&self) -> &VirtualDisplayController {
        &self.virtual_display
    }

    pub fn seamless(&self) -> &SeamlessAppController {
        &self.seamless
    }

    pub fn input_injector(&self) -> &Win32InputInjector {
        &self.input
    }

    pub fn power_manager(&self) -> &PowerManager {
        &self.power
    }

    pub fn clipboard_manager(&self) -> &WinClipboardManager {
        &self.clipboard
    }

    pub fn clipboard_manager_mut(&mut self) -> &mut WinClipboardManager {
        &mut self.clipboard
    }

    /// Switches between isolated dry-run clipboard memory and real Win32 OS clipboard access.
    pub fn set_real_os_clipboard(&mut self, enabled: bool) {
        self.clipboard.set_dry_run(!enabled);
    }

    pub fn last_clipboard(&self) -> Option<&ClipboardPayload> {
        self.last_clipboard.as_ref()
    }

    pub fn is_audio_enabled(&self) -> bool {
        self.audio_enabled
    }

    fn current_capture_target(&self) -> CaptureTarget {
        match &self.view_mode {
            SessionViewMode::FullDesktop { active_display_ids } => CaptureTarget::DesktopDisplay {
                display_id: active_display_ids.first().copied().unwrap_or(0),
            },
            SessionViewMode::SeamlessApp { .. } => {
                if let Some((&hwnd, _)) = self.seamless.tracker().windows().iter().next() {
                    CaptureTarget::SeamlessWindow {
                        hwnd,
                        borderless_win11: true,
                    }
                } else {
                    let display_id = self.seamless.sandbox_display_id().unwrap_or(0);
                    CaptureTarget::DesktopDisplay { display_id }
                }
            }
        }
    }

    /// Processes an inbound encrypted `ControlMessage` and returns immediate outbound replies/retransmits.
    pub fn handle_control_message(
        &mut self,
        msg: ControlMessage,
    ) -> Result<Vec<SessionOutboundAction>, HostError> {
        if msg.requires_authenticated_session() && !self.authenticated {
            warn!(?msg, "rejecting unauthenticated control command");
            return Ok(Vec::new());
        }

        let mut actions = Vec::new();

        match msg {
            ControlMessage::Ping { client_send_us } => {
                let host_recv_us = now_us();
                actions.push(SessionOutboundAction::Control(ControlMessage::Pong {
                    client_send_us,
                    host_recv_us,
                }));
            }
            ControlMessage::Pong { .. } => {}
            ControlMessage::Authenticate {
                device_id,
                password_proof_sha256,
                requested_mode,
            } => {
                let accepted = match self.config.effective_access_password() {
                    None => true,
                    Some(expected_pw) => {
                        let salted =
                            compute_salted_password_proof_sha256(expected_pw, self.session_id);
                        let unsalted = compute_password_proof_sha256(expected_pw);
                        let match_salted = constant_time_eq_32(&password_proof_sha256, &salted);
                        let match_unsalted = constant_time_eq_32(&password_proof_sha256, &unsalted);
                        if self.session_id == 0 || self.allow_unsalted_auth {
                            match_salted | match_unsalted
                        } else {
                            match_salted
                        }
                    }
                };
                self.authenticated = accepted;
                if accepted {
                    self.view_mode = requested_mode;
                    info!(peer = %device_id, gpu = %self.gpu_profile.adapter_name, "client authenticated");
                } else {
                    warn!(peer = %device_id, "client authentication rejected: invalid password proof");
                }
                actions.push(SessionOutboundAction::Control(ControlMessage::AuthResult {
                    accepted,
                    reason: if accepted {
                        "authenticated".into()
                    } else {
                        "invalid access password".into()
                    },
                    host_gpu_name: prismadesk_proto::with_display_reconcile_capability(
                        &self.gpu_profile.adapter_name,
                    ),
                    topology: if accepted {
                        Some(self.virtual_display.topology().clone())
                    } else {
                        None
                    },
                }));
                if accepted {
                    actions.extend(self.ensure_tracks());
                }
            }
            ControlMessage::ConfigureVideoTrack(track_cfg) => {
                if let Some(track) = self.tracks.get_mut(&track_cfg.track_id) {
                    let nvenc_cfg = NvencSessionConfig::from_track_config(&track_cfg);
                    track.encoder.reconfigure(nvenc_cfg)?;
                    info!(
                        track_id = track_cfg.track_id,
                        codec = ?track_cfg.codec,
                        chroma = ?track_cfg.chroma,
                        quality = ?track_cfg.quality_mode,
                        "reconfigured video track encoder"
                    );
                } else {
                    debug!(
                        track_id = track_cfg.track_id,
                        "ignoring ConfigureVideoTrack for an unknown track"
                    );
                }
            }
            ControlMessage::VideoFeedback(feedback) => match feedback {
                VideoFeedback::SelectiveNack {
                    track_id,
                    frame_id,
                    missing_shards,
                } => {
                    let found =
                        self.retransmit_cache
                            .lock()
                            .lookup(track_id, frame_id, &missing_shards);
                    debug!(
                        track_id,
                        frame_id,
                        requested = missing_shards.len(),
                        retransmitted = found.len(),
                        "handled SelectiveNack retransmission"
                    );
                    for shard in found {
                        actions.push(SessionOutboundAction::RetransmitShard(shard));
                    }
                }
                VideoFeedback::InvalidateReferenceFrame {
                    track_id,
                    damaged_frame_id,
                    last_good_frame_id,
                } => {
                    info!(
                        track_id,
                        damaged_frame_id,
                        last_good_frame_id,
                        "forwarding reference frame invalidation to NVENC"
                    );
                    if let Some(track) = self.tracks.get_mut(&track_id) {
                        track
                            .encoder
                            .invalidate_reference_frames(damaged_frame_id, last_good_frame_id)?;
                    }
                }
                VideoFeedback::SelectiveNackSubstream {
                    track_id,
                    substream_id,
                    frame_id,
                    missing_shards,
                } => {
                    let found =
                        self.retransmit_cache
                            .lock()
                            .lookup(track_id, frame_id, &missing_shards);
                    for shard in found {
                        if shard.header.substream_id == substream_id {
                            actions.push(SessionOutboundAction::RetransmitShard(shard));
                        }
                    }
                }
                VideoFeedback::RequestKeyframe { track_id } => {
                    if let Some(track) = self.tracks.get_mut(&track_id) {
                        track.encoder.force_keyframe();
                    }
                }
                VideoFeedback::ClientCodecCapabilities {
                    supports_hevc_444_hw,
                    supports_av1_444_hw,
                    supports_dual_nv12_shader,
                    supports_hdr10,
                    max_refresh_hz,
                } => {
                    self.client_caps = ClientCodecCaps {
                        supports_hevc_444_hw,
                        supports_av1_444_hw,
                        supports_dual_nv12_shader,
                        supports_hdr10,
                        max_refresh_hz,
                    };
                    let track_ids: Vec<u16> = self.tracks.keys().copied().collect();
                    for track_id in track_ids {
                        let curr = self.tracks[&track_id].encoder.config().clone();
                        let negotiated = NvencSessionConfig::negotiate(
                            &self.gpu_profile,
                            &self.client_caps,
                            self.config.default_quality,
                            curr.width,
                            curr.height,
                            self.config.target_fps,
                            self.config.max_bitrate_kbps,
                        );
                        info!(
                            track_id,
                            codec = ?negotiated.codec,
                            chroma = ?negotiated.chroma,
                            dual_nv12 = negotiated.dual_nv12_mode,
                            "renegotiated NVENC profile from client codec capabilities"
                        );
                        if let Some(track) = self.tracks.get_mut(&track_id) {
                            track.encoder.reconfigure(negotiated)?;
                        }
                    }
                    actions.extend(self.ensure_tracks());
                }
            },
            ControlMessage::SwitchViewMode(mode) => {
                info!(?mode, "switching host session view mode");
                self.mapped_display_ids = None;
                self.view_mode = mode.clone();
                match &mode {
                    SessionViewMode::FullDesktop { .. } => {
                        let _ = self
                            .audio
                            .reconfigure_scope(AudioCaptureScope::SystemGlobal);
                    }
                    SessionViewMode::SeamlessApp {
                        isolate_process_audio,
                        ..
                    } => {
                        if *isolate_process_audio {
                            if let Some(&pid) = self.seamless.tracker().tracked_pids().iter().next()
                            {
                                let _ = self.audio.reconfigure_scope(
                                    AudioCaptureScope::ProcessIsolated { root_pid: pid },
                                );
                            }
                        }
                    }
                }
                if matches!(mode, SessionViewMode::SeamlessApp { .. }) {
                    let target = self.current_capture_target();
                    let _ = self.capture.reconfigure_target(target);
                }
                actions.extend(self.ensure_tracks());
            }
            ControlMessage::VirtualDisplay(cmd) => {
                let reconcile_request = match &cmd {
                    VirtualDisplayCommand::ReconcileClientDisplays {
                        request_id,
                        displays,
                        ..
                    } => Some((*request_id, displays.clone())),
                    _ => None,
                };
                let is_privacy_cmd = matches!(
                    cmd,
                    VirtualDisplayCommand::SetPrivacyMode { .. }
                        | VirtualDisplayCommand::SetPrivacyBlankPhysicalMonitors { .. }
                );
                let mut updated = match self.virtual_display.apply_command(cmd) {
                    Ok(updated) => updated,
                    Err(err) => {
                        if let Some((request_id, displays)) = reconcile_request {
                            let detail = err.to_string();
                            self.mapped_display_ids = Some(Vec::new());
                            actions.extend(self.ensure_tracks());
                            actions.push(SessionOutboundAction::Control(
                                ControlMessage::DisplayMappingReport(DisplayMappingReport::failed(
                                    request_id, &displays, detail,
                                )),
                            ));
                            return Ok(actions);
                        }
                        return Err(err.into());
                    }
                };
                if reconcile_request.is_some() && self.d3d11_device.is_some() {
                    let identities = self.virtual_display.idd_os_identity_snapshot();
                    let mut refreshed = None;
                    let mut last_error = String::new();
                    for attempt in 0..10 {
                        match self
                            .capture
                            .refresh_display_topology_with_idd_identities(&identities)
                        {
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
                        self.mapped_display_ids = Some(Vec::new());
                        actions.extend(self.ensure_tracks());
                        if let Some((request_id, displays)) = reconcile_request {
                            actions.push(SessionOutboundAction::Control(
                                ControlMessage::DisplayMappingReport(DisplayMappingReport::failed(
                                    request_id,
                                    &displays,
                                    format!(
                                        "OS display topology did not stabilize after IDD changes: {last_error}"
                                    ),
                                )),
                            ));
                        }
                        return Ok(actions);
                    };
                    actual.privacy_blank_screen = updated.privacy_blank_screen;
                    for display in &mut actual.displays {
                        if updated.displays.iter().any(|previous| {
                            previous.display_id == display.display_id
                                && previous.is_seamless_sandbox
                        }) {
                            display.is_seamless_sandbox = true;
                        }
                    }
                    self.virtual_display
                        .revalidate_pending_display_mapping(&actual);
                    self.virtual_display.commit_display_topology(actual.clone());
                    updated = actual;
                }
                self.input.mapper_mut().update_from_topology(&updated);
                actions.push(SessionOutboundAction::Control(
                    ControlMessage::DisplayTopologyChanged(updated),
                ));
                if let Some(report) = self.virtual_display.take_display_mapping_report() {
                    let mut seen = std::collections::BTreeSet::new();
                    self.mapped_display_ids = Some(
                        report
                            .entries
                            .iter()
                            .filter(|entry| entry.status != DisplayMappingStatus::Failed)
                            .filter_map(|entry| entry.applied.as_ref())
                            .filter(|display| !display.is_seamless_sandbox)
                            .map(|display| display.display_id)
                            .filter(|display_id| seen.insert(*display_id))
                            .collect(),
                    );
                    actions.push(SessionOutboundAction::Control(
                        ControlMessage::DisplayMappingReport(report),
                    ));
                }
                if is_privacy_cmd {
                    let st = self.virtual_display.privacy_status();
                    actions.push(SessionOutboundAction::Control(
                        ControlMessage::PrivacyModeStatus {
                            active: st.active,
                            curtain_monitors: st.curtain_monitors,
                            physical_input_blocked: st.physical_input_blocked,
                            local_speakers_muted: st.local_speakers_muted,
                        },
                    ));
                }
                actions.extend(self.ensure_tracks());
            }
            ControlMessage::SeamlessCommand(cmd) => {
                let isolate_audio_requested = matches!(
                    cmd,
                    SeamlessClientCommand::LaunchApp {
                        isolate_process_audio: true,
                        ..
                    }
                );
                let events = self.seamless.handle_command(cmd, &mut self.virtual_display);
                for ev in events {
                    if let SeamlessWindowEvent::AppLaunchSucceeded {
                        root_process_id, ..
                    } = &ev
                    {
                        if isolate_audio_requested {
                            let _ =
                                self.audio
                                    .reconfigure_scope(AudioCaptureScope::ProcessIsolated {
                                        root_pid: *root_process_id,
                                    });
                        }
                    }
                    if let SeamlessWindowEvent::WindowCreated { meta } = &ev {
                        self.input.mapper_mut().register_seamless_window(meta);
                    }
                    if let SeamlessWindowEvent::WindowClosed { window_id } = &ev {
                        self.input.mapper_mut().remove_surface(*window_id);
                    }
                    actions.push(SessionOutboundAction::Control(
                        ControlMessage::SeamlessEvent(ev),
                    ));
                }
                // If a sandbox display was created, broadcast updated topology as well
                if self.seamless.sandbox_display_id().is_some() {
                    let topo = self.virtual_display.topology().clone();
                    self.input.mapper_mut().update_from_topology(&topo);
                }
            }
            ControlMessage::InputBatch(events) => {
                self.input.inject_batch(&events)?;
            }
            ControlMessage::Clipboard(payload) => {
                debug!("received remote clipboard synchronization payload");
                if let Err(err) = self.clipboard.write_payload(&payload) {
                    warn!("failed to synchronize remote clipboard to OS: {err}");
                }
                self.last_clipboard = Some(payload);
            }
            ControlMessage::ClipboardRequest { format } => {
                let from_os = self.clipboard.read_format(format).ok().flatten();
                let fallback = if from_os.is_none() {
                    match (&self.last_clipboard, format) {
                        (Some(ClipboardPayload::PlainText(s)), ClipboardFormatKind::PlainText) => {
                            Some(ClipboardPayload::PlainText(s.clone()))
                        }
                        (Some(ClipboardPayload::Html(h)), ClipboardFormatKind::Html) => {
                            Some(ClipboardPayload::Html(h.clone()))
                        }
                        (Some(ClipboardPayload::ImagePng(b)), ClipboardFormatKind::ImagePng) => {
                            Some(ClipboardPayload::ImagePng(b.clone()))
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                if let Some(payload) = from_os.or(fallback) {
                    actions.push(SessionOutboundAction::Control(ControlMessage::Clipboard(
                        payload,
                    )));
                }
            }
            ControlMessage::AudioConfig {
                enabled,
                codec,
                sample_rate_hz,
                channels,
            } => {
                self.audio_enabled = enabled;
                info!(
                    enabled,
                    ?codec,
                    sample_rate_hz,
                    channels,
                    "updated host audio streaming configuration"
                );
            }
            ControlMessage::Power(cmd) => {
                self.power.execute(cmd)?;
            }
            ControlMessage::PromoteTransport {
                new_tier,
                probe_token,
            } => {
                info!(
                    ?new_tier,
                    probe_token, "client notified transport promotion"
                );
            }
            ControlMessage::AuthResult { .. }
            | ControlMessage::RemoveVideoTrack { .. }
            | ControlMessage::DisplayTopologyChanged(_)
            | ControlMessage::DisplayMappingReport(_)
            | ControlMessage::PrivacyModeStatus { .. }
            | ControlMessage::SeamlessEvent(_)
            | ControlMessage::ClipboardOffer { .. }
            | ControlMessage::MediaSyncClock { .. } => {}
        }

        Ok(actions)
    }

    /// Drains all queued 48kHz stereo WASAPI audio packets (up to 16 per tick).
    pub fn drain_audio_packets(&mut self) -> Result<Vec<AudioPacket>, HostError> {
        if !self.audio_enabled {
            return Ok(Vec::new());
        }
        let packets = self.audio.drain_packets()?;
        if let Some(last) = packets.last() {
            self.last_audio_seq = last.sequence;
        }
        Ok(packets)
    }

    /// Polls the host OS clipboard for new local changes (suppressing echoes of remote writes)
    /// and returns `[ClipboardOffer, Clipboard]` messages when changed.
    pub fn poll_clipboard_updates(&mut self) -> Vec<ControlMessage> {
        if !self.authenticated {
            return Vec::new();
        }
        let Some(change) = self.clipboard.poll_change() else {
            return Vec::new();
        };
        self.last_clipboard = Some(change.payload.clone());
        vec![
            ControlMessage::ClipboardOffer {
                sequence: change.sequence,
                formats: change.formats,
                byte_len: change.byte_len,
            },
            ControlMessage::Clipboard(change.payload),
        ]
    }

    /// Builds a periodic A/V clock correlation anchor tying the host's shared monotonic clock
    /// (`capture_pts_us`) to the latest video `frame_id` and `audio_sequence`.
    pub fn build_media_sync_clock(&self) -> Option<ControlMessage> {
        if !self.authenticated {
            return None;
        }
        let (track_id, video_frame_id) = self
            .tracks
            .iter()
            .next()
            .map(|(&tid, tr)| (tid, tr.encoder.last_frame_id()))
            .unwrap_or((1, 0));
        Some(ControlMessage::MediaSyncClock {
            host_monotonic_us: self.monotonic_pts_us(),
            track_id,
            video_frame_id,
            audio_sequence: self.last_audio_seq,
        })
    }

    /// Phase A (video + cursor + seamless diff only; used when `run_peer_session` drains audio on
    /// its dedicated 5ms high-priority timer).
    pub fn capture_and_encode_video_only(&mut self) -> Result<RawMediaTick, HostError> {
        self.capture_and_encode_inner(false)
    }

    /// Phase A: zero-copy capture -> GPU encode -> 0ms cursor fast-path -> WASAPI audio ->
    /// Seamless window diff. No FEC here, so the engine lock is held only for GPU work.
    pub fn capture_and_encode(&mut self) -> Result<RawMediaTick, HostError> {
        self.capture_and_encode_inner(true)
    }

    fn capture_and_encode_inner(&mut self, include_audio: bool) -> Result<RawMediaTick, HostError> {
        let mut out = RawMediaTick {
            fec_overhead_percent: self.config.fec_overhead_percent,
            ..RawMediaTick::default()
        };
        let tick_pts_us = self.monotonic_pts_us();

        let targets: Vec<(u16, CaptureTarget)> = self
            .tracks
            .iter()
            .map(|(id, track)| (*id, track.target))
            .collect();
        // Multi-display (`N > 1`) and ultra-high-refresh (`> 120Hz`) use `timeout_ms = 0` on
        // `AcquireNextFrame` so idle secondary monitors return `WAIT_TIMEOUT` instantaneously
        // instead of stalling `1ms * N` inside DXGI every tick!
        let timeout_ms: u32 = if targets.len() > 1 || self.config.target_fps > 120 {
            0
        } else {
            1
        };
        for (track_id, target) in targets {
            let surface_id = match target {
                CaptureTarget::DesktopDisplay { display_id } => display_id as u64,
                CaptureTarget::SeamlessWindow { hwnd, .. } => hwnd,
            };
            match self.capture.capture_next_frame(target, timeout_ms)? {
                Some(mut frame) => {
                    frame.capture_timestamp_us = tick_pts_us;
                    if let Some(cursor) = frame.cursor_update.clone() {
                        out.cursors.push(cursor);
                    }
                    if let Some(track) = self.tracks.get_mut(&track_id) {
                        for encoded in track.encoder.encode_frame(&frame, false)? {
                            out.frames.push(TrackFrame {
                                track_id,
                                frame: encoded,
                            });
                        }
                    }
                }
                None => {
                    // Initial / pointer-only / keepalive cursor state without a new desktop image.
                    if let Some(cursor) = self.capture.take_cursor_update(surface_id) {
                        out.cursors.push(cursor);
                    }
                }
            }
        }

        if include_audio {
            let packets = self.drain_audio_packets()?;
            out.audio = packets.first().cloned();
            out.audio_packets = packets;
        }

        let diffs = self.seamless.poll_os_window_diffs();
        for ev in &diffs {
            match ev {
                SeamlessWindowEvent::WindowCreated { meta } => {
                    self.input.mapper_mut().register_seamless_window(meta);
                }
                SeamlessWindowEvent::WindowClosed { window_id } => {
                    self.input.mapper_mut().remove_surface(*window_id);
                }
                _ => {}
            }
        }
        out.seamless_events = diffs;

        Ok(out)
    }

    /// Shared retransmit cache handle for the media pipeline (records shards without the engine lock).
    pub fn retransmit_cache(&self) -> Arc<Mutex<OutboundShardRetransmitCache>> {
        Arc::clone(&self.retransmit_cache)
    }

    /// Convenience: both phases in one call (capture + encode + FEC + retransmit cache). The
    /// session runner uses the two phases separately to keep large frames off the control path.
    pub fn produce_media_tick(&mut self) -> Result<MediaTickOutput, HostError> {
        let raw = self.capture_and_encode()?;
        let shards = packetize_media_tick(&raw)?;
        self.retransmit_cache.lock().record_all(shards.clone());
        Ok(MediaTickOutput {
            cursor: raw.cursors.into_iter().next(),
            video_shards: shards,
            audio: raw.audio,
            audio_packets: raw.audio_packets,
            seamless_events: raw.seamless_events,
        })
    }
}

/// Computes unsalted SHA-256 proof matching `ControlMessage::Authenticate.password_proof_sha256`.
pub fn compute_password_proof_sha256(password: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(password.as_bytes());
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Computes session-bound SHA-256(`password || session_id_be_bytes`) proof matching `ClientSession::hash_password_proof`.
pub fn compute_salted_password_proof_sha256(password: &str, session_id: u64) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(password.as_bytes());
    hasher.update(session_id.to_be_bytes());
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

/// Top-level async Windows Host daemon maintaining signaling registration with `prismadesk-serverd`
/// and spawning encrypted P2P/Relay streaming sessions on `SignalingMessage::PunchCoordinate`.
pub struct HostRuntime {
    config: HostConfig,
    identity: DeviceIdentity,
}

impl HostRuntime {
    pub fn new(config: HostConfig) -> Self {
        Self {
            config,
            identity: DeviceIdentity::generate(),
        }
    }

    pub fn identity(&self) -> &DeviceIdentity {
        &self.identity
    }

    /// Connects to `prismadesk-serverd`, probes NAT via dual-port STUN, registers this Windows Host,
    /// and serves incoming client sessions until signaling disconnects or shutdown is triggered.
    pub async fn run(&self) -> Result<(), HostError> {
        let stun_primary: SocketAddr =
            self.config
                .stun_primary
                .parse()
                .map_err(|e: std::net::AddrParseError| HostError::InvalidAddress {
                    addr: self.config.stun_primary.clone(),
                    reason: e.to_string(),
                })?;
        let stun_secondary: SocketAddr =
            self.config
                .stun_secondary
                .parse()
                .map_err(|e: std::net::AddrParseError| HostError::InvalidAddress {
                    addr: self.config.stun_secondary.clone(),
                    reason: e.to_string(),
                })?;

        let mut udp_socket = Arc::new(HybridSessionTransport::bind_dual_stack_any()?);
        let (mut nat_type, mut candidates) = probe_nat_and_reflexive_candidates(
            &udp_socket,
            stun_primary,
            stun_secondary,
            &self.config.device_id,
            Duration::from_millis(800),
        )
        .await?;

        info!(
            device_id = %self.config.device_id,
            ?nat_type,
            candidate_count = candidates.len(),
            server = %self.config.server_addr,
            "probed NAT and connecting to prismadesk-serverd"
        );

        let mut tcp = TcpStream::connect(&self.config.server_addr).await?;
        let register_msg = SignalingMessage::Register {
            device_id: self.config.device_id.clone(),
            device_name: self.config.device_name.clone(),
            role: DeviceRole::WindowsHost,
            cluster_key: self.config.cluster_key.clone(),
            public_key_x25519: self.identity.public_bytes(),
            nat_type,
            candidates: candidates.clone(),
            host_mac_addrs: Vec::new(),
        };
        let sig_key = self.config.cluster_key.as_deref();
        write_signaling_frame_auto(&mut tcp, &register_msg, sig_key).await?;

        let ack = read_maybe_encrypted_signaling_frame(&mut tcp, sig_key).await?;
        match ack {
            SignalingMessage::RegisterAck {
                ok: true,
                observed_ip,
                message,
            } => {
                info!(%observed_ip, %message, "registered Windows Host with signaling server");
            }
            SignalingMessage::RegisterAck {
                ok: false, message, ..
            } => {
                return Err(HostError::SignalingRejected(message));
            }
            other => {
                warn!(?other, "unexpected initial signaling frame");
            }
        }

        let mut heartbeat_interval = tokio::time::interval(Duration::from_secs(15));
        heartbeat_interval.tick().await; // consume immediate tick

        loop {
            tokio::select! {
                _ = heartbeat_interval.tick() => {
                    let hb = SignalingMessage::Heartbeat {
                        device_id: self.config.device_id.clone(),
                        candidates: candidates.clone(),
                        nat_type,
                    };
                    write_signaling_frame_auto(&mut tcp, &hb, sig_key).await?;
                }
                frame_res = read_maybe_encrypted_signaling_frame(&mut tcp, sig_key) => {
                    let msg = frame_res?;
                    match msg {
                        SignalingMessage::HeartbeatAck { server_time_ms } => {
                            debug!(server_time_ms, "signaling heartbeat ack");
                        }
                        SignalingMessage::PunchCoordinate {
                            session_id,
                            punch_token,
                            peer_device_id,
                            peer_pubkey,
                            peer_nat,
                            peer_candidates,
                            relay_ticket,
                        } => {
                            info!(
                                session_id,
                                peer = %peer_device_id,
                                ?peer_nat,
                                has_relay = relay_ticket.is_some(),
                                "received PunchCoordinate; launching P2P/Relay session"
                            );
                            // Hand off the exact STUN-probed UDP socket so NAT port mapping is 100% preserved!
                            let session_sock = Arc::clone(&udp_socket);
                            let cipher = Arc::new(SessionCipher::from_ecdh(
                                &self.identity,
                                &peer_pubkey,
                                session_id,
                                false, // Host is responder (`is_initiator = false`)
                            )?);
                            let transport = Arc::new(HybridSessionTransport::new(
                                session_sock,
                                session_id,
                                self.config.device_id.clone(),
                                cipher,
                                punch_token,
                            ));
                            let cfg = self.config.clone();
                            tokio::spawn(async move {
                                if let Err(err) = run_peer_session(
                                    cfg,
                                    session_id,
                                    transport,
                                    peer_nat,
                                    peer_candidates,
                                    relay_ticket,
                                ).await {
                                    warn!(session_id, "peer session ended: {err}");
                                }
                            });

                            // Pre-allocate and STUN-probe a fresh standby UDP socket for any subsequent client session
                            if let Ok(next_sock) = HybridSessionTransport::bind_dual_stack_any() {
                                let next_sock = Arc::new(next_sock);
                                if let Ok((next_nat, next_cands)) = probe_nat_and_reflexive_candidates(
                                    &next_sock,
                                    stun_primary,
                                    stun_secondary,
                                    &self.config.device_id,
                                    Duration::from_millis(500),
                                )
                                .await
                                {
                                    udp_socket = next_sock;
                                    nat_type = next_nat;
                                    candidates = next_cands;
                                    let hb = SignalingMessage::Heartbeat {
                                        device_id: self.config.device_id.clone(),
                                        candidates: candidates.clone(),
                                        nat_type,
                                    };
                                    let _ = write_signaling_frame_auto(&mut tcp, &hb, sig_key).await;
                                }
                            }
                        }
                        other => {
                            debug!(?other, "ignoring signaling message on host");
                        }
                    }
                }
            }
        }
    }
}

/// How long a peer may stay completely silent before the host ends the session. A live client
/// sends a control `Ping` every second, so silence this long means the client is gone.
const PEER_SILENCE_TIMEOUT: Duration = Duration::from_secs(15);

/// Per-host-device registry of live inbound sessions (`device_id -> session_id -> preempt flag`).
///
/// DXGI Desktop Duplication allows only **one** duplication object per physical output, so two
/// concurrent sessions of the SAME host can never capture the same displays. The newest
/// authenticated session of a host therefore preempts that host's older sessions ("newest
/// operator wins"), releasing stale duplications immediately instead of waiting for the 15 s
/// peer-silence timeout. Sessions of *different* host devices never preempt each other.
static ACTIVE_SESSIONS: parking_lot::Mutex<
    std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<u64, Arc<std::sync::atomic::AtomicBool>>,
    >,
> = parking_lot::Mutex::new(std::collections::BTreeMap::new());
/// `(device_id, session_id)` currently allowed to stream physical displays.
static STREAM_OWNER: parking_lot::Mutex<std::collections::BTreeMap<String, u64>> =
    parking_lot::Mutex::new(std::collections::BTreeMap::new());

fn register_host_session(device_id: &str, session_id: u64) -> Arc<std::sync::atomic::AtomicBool> {
    let preempt = Arc::new(std::sync::atomic::AtomicBool::new(false));
    ACTIVE_SESSIONS
        .lock()
        .entry(device_id.to_string())
        .or_default()
        .insert(session_id, Arc::clone(&preempt));
    preempt
}

fn claim_host_display_ownership(device_id: &str, session_id: u64) {
    STREAM_OWNER
        .lock()
        .insert(device_id.to_string(), session_id);
    if let Some(sessions) = ACTIVE_SESSIONS.lock().get(device_id) {
        for (other_id, flag) in sessions.iter() {
            if *other_id != session_id {
                flag.store(true, std::sync::atomic::Ordering::Release);
            }
        }
    }
}

struct HostSessionGuard {
    device_id: String,
    session_id: u64,
}

impl Drop for HostSessionGuard {
    fn drop(&mut self) {
        {
            let mut sessions = ACTIVE_SESSIONS.lock();
            if let Some(map) = sessions.get_mut(&self.device_id) {
                map.remove(&self.session_id);
                if map.is_empty() {
                    sessions.remove(&self.device_id);
                }
            }
        }
        let mut owners = STREAM_OWNER.lock();
        if owners.get(&self.device_id) == Some(&self.session_id) {
            owners.remove(&self.device_id);
        }
    }
}

/// How long receive errors may persist without one good datagram before the host ends the
/// session. Once the peer's socket is closed, Windows reports ICMP port-unreachable as a sticky
/// receive error; a short burst is transient (path change), a sustained streak is not.
const RECV_ERROR_STREAK_TIMEOUT: Duration = Duration::from_secs(3);

/// Pause between receive errors, so a dead peer cannot spin a core on a sticky socket error.
const RECV_ERROR_BACKOFF: Duration = Duration::from_millis(50);

/// Bookkeeping that decides when the peer of a session is gone. No I/O, so the exit rules can be
/// unit-tested; `run_peer_session` owns one and stops its control loop when it says so.
#[derive(Debug)]
pub(crate) struct PeerLiveness {
    last_inbound: Instant,
    error_streak_since: Option<Instant>,
}

impl PeerLiveness {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            last_inbound: now,
            error_streak_since: None,
        }
    }

    /// Any decoded inbound event proves the peer is alive.
    pub(crate) fn on_inbound(&mut self, now: Instant) {
        self.last_inbound = now;
        self.error_streak_since = None;
    }

    /// Time left before a silent peer is considered gone (zero = already gone).
    pub(crate) fn silence_remaining(&self, now: Instant) -> Duration {
        PEER_SILENCE_TIMEOUT.saturating_sub(now.saturating_duration_since(self.last_inbound))
    }

    /// Records a receive error; returns `true` once errors have persisted with no good datagram
    /// in between for `RECV_ERROR_STREAK_TIMEOUT`.
    pub(crate) fn on_recv_error(&mut self, now: Instant) -> bool {
        let since = *self.error_streak_since.get_or_insert(now);
        now.saturating_duration_since(since) >= RECV_ERROR_STREAK_TIMEOUT
    }
}

async fn run_peer_session(
    config: HostConfig,
    session_id: u64,
    transport: Arc<HybridSessionTransport>,
    peer_nat: prismadesk_proto::NatType,
    peer_candidates: Vec<prismadesk_proto::EndpointCandidate>,
    relay_ticket: Option<prismadesk_proto::RelayAllocation>,
) -> Result<(), HostError> {
    let active = transport
        .start_punch_and_relay_race(
            peer_nat,
            &peer_candidates,
            relay_ticket.as_ref(),
            5,
            Duration::from_millis(30),
        )
        .await?;

    if let Some(path) = active {
        info!(?path, "established encrypted session transport path");
    } else {
        warn!(
            "no initial transport path established during punch race; waiting for inbound probes"
        );
    }

    let frame_period = compute_frame_period(config.target_fps);
    let require_hardware_encoder = config.require_hardware_encoder;
    // Newest session of THIS host device wins the physical displays: register before creating the
    // capture engine so an older live session of the same host releases its DXGI duplication first.
    let host_device_id = config.device_id.clone();
    let preempted = register_host_session(&host_device_id, session_id);
    let _session_guard = HostSessionGuard {
        device_id: host_device_id.clone(),
        session_id,
    };
    let mut ownership_claimed = false;
    let mut initial_engine = HostSessionEngine::new_platform_best(config)?;
    if require_hardware_encoder && !initial_engine.all_tracks_hardware() {
        return Err(HostError::Encoder(EncoderError::InvalidConfig(
            "hardware NVENC encoder required but unavailable".into(),
        )));
    }
    initial_engine.set_session_id(session_id);
    let engine = Arc::new(Mutex::new(initial_engine));
    let retransmit_cache = engine.lock().retransmit_cache();

    // One egress task serializes every burst: control replies first, then NACK retransmissions,
    // then new-frame shards. Control therefore jumps ahead of queued video, and overlapping
    // senders can never multiply a burst.
    enum EgressItem {
        Control(ControlMessage),
        Shards(Vec<EncodedVideoShard>),
    }
    let (control_tx, mut control_rx) = tokio::sync::mpsc::unbounded_channel::<EgressItem>();
    let (retransmit_tx, mut retransmit_rx) = tokio::sync::mpsc::channel::<EgressItem>(8);
    // One queued frame at most: the media task waits instead of piling up multi-megabyte batches.
    let (media_tx, mut media_rx) = tokio::sync::mpsc::channel::<EgressItem>(1);
    let egress_task = {
        let transport = Arc::clone(&transport);
        tokio::spawn(async move {
            loop {
                let item = tokio::select! {
                    biased;
                    Some(item) = control_rx.recv() => item,
                    Some(item) = retransmit_rx.recv() => item,
                    Some(item) = media_rx.recv() => item,
                    else => break,
                };
                match item {
                    EgressItem::Control(msg) => {
                        let _ = transport.send_control(&msg).await;
                    }
                    EgressItem::Shards(batch) => {
                        for (sent, shard) in batch.iter().enumerate() {
                            let _ = transport.send_video_shard(shard).await;
                            if sent % 16 == 15 {
                                tokio::task::yield_now().await;
                            }
                        }
                    }
                }
            }
        })
    };

    // Independent fast 5ms audio drain + periodic MediaSyncClock + OS clipboard change poller:
    // decoupled from video FPS & heavy keyframe FEC so 48kHz audio never underruns or bursts.
    let audio_aux_task = {
        let engine = Arc::clone(&engine);
        let transport = Arc::clone(&transport);
        let control_tx = control_tx.clone();
        tokio::spawn(async move {
            let mut audio_tick = tokio::time::interval(Duration::from_millis(5));
            audio_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut tick_count: u64 = 0;
            loop {
                audio_tick.tick().await;
                if transport.active_path().is_none() {
                    continue;
                }
                tick_count = tick_count.wrapping_add(1);
                let (audio_packets, clip_msgs, sync_clock) = {
                    let mut guard = engine.lock();
                    if !guard.is_authenticated() {
                        continue;
                    }
                    let pkts = guard.drain_audio_packets().unwrap_or_default();
                    let clips = if tick_count.is_multiple_of(30) {
                        guard.poll_clipboard_updates()
                    } else {
                        Vec::new()
                    };
                    let sync = if tick_count.is_multiple_of(50) {
                        guard.build_media_sync_clock()
                    } else {
                        None
                    };
                    (pkts, clips, sync)
                };

                for pkt in &audio_packets {
                    let _ = transport.send_audio(pkt).await;
                }
                for msg in clip_msgs {
                    let _ = control_tx.send(EgressItem::Control(msg));
                }
                if let Some(clock_msg) = sync_clock {
                    let _ = control_tx.send(EgressItem::Control(clock_msg));
                }
            }
        })
    };

    // The media pipeline runs in its own task: a multi-megabyte lossless keyframe takes long to
    // FEC-encode and send, and must never delay control messages (input, NACK, RFI, power).
    let media_task = {
        let engine = Arc::clone(&engine);
        let transport = Arc::clone(&transport);
        let retransmit_cache = Arc::clone(&retransmit_cache);
        tokio::spawn(async move {
            let mut media_tick = tokio::time::interval(frame_period);
            // Never burst to catch up: a late tick just means the next frame is captured late.
            media_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                media_tick.tick().await;
                if transport.active_path().is_none() {
                    continue;
                }
                let raw = {
                    let mut guard = engine.lock();
                    if !guard.is_authenticated() {
                        continue;
                    }
                    match guard.capture_and_encode_video_only() {
                        Ok(raw) => raw,
                        Err(err) => {
                            warn!("media tick failed: {err}");
                            continue;
                        }
                    }
                };

                // Small, latency-sensitive items go out directly, before the video burst.
                for cursor in &raw.cursors {
                    let _ = transport.send_cursor(cursor).await;
                }
                for ev in &raw.seamless_events {
                    let _ = transport
                        .send_control(&ControlMessage::SeamlessEvent(ev.clone()))
                        .await;
                }

                // GF(256) FEC is CPU-bound: run it on the blocking pool, without the engine lock.
                let cache = Arc::clone(&retransmit_cache);
                let packetized = tokio::task::spawn_blocking(move || {
                    let shards = packetize_media_tick(&raw)?;
                    cache.lock().record_all(shards.clone());
                    Ok::<_, prismadesk_net::NetError>(shards)
                })
                .await;
                let shards = match packetized {
                    Ok(Ok(shards)) => shards,
                    Ok(Err(err)) => {
                        warn!("FEC packetization failed: {err}");
                        continue;
                    }
                    Err(err) => {
                        warn!("FEC packetization task failed: {err}");
                        continue;
                    }
                };
                // Backpressure: wait until the egress task has room for this frame.
                if media_tx.send(EgressItem::Shards(shards)).await.is_err() {
                    break;
                }
            }
        })
    };

    // The loop below is the only place that notices the peer is gone; see `PeerLiveness`.
    let mut liveness = PeerLiveness::new(Instant::now());
    let control_result: Result<(), HostError> = async {
        loop {
            if preempted.load(std::sync::atomic::Ordering::Acquire) {
                info!(
                    session_id,
                    "superseded by a newer remote session; ending session"
                );
                break;
            }
            let silence_left = liveness.silence_remaining(Instant::now());
            // Poll the preempt flag at least every 500ms so a newer session takes over promptly.
            let wait = silence_left.min(Duration::from_millis(500));
            match tokio::time::timeout(wait, transport.recv_event()).await {
                Ok(Ok(InboundMediaEvent::Control(ctrl_msg))) => {
                    liveness.on_inbound(Instant::now());
                    if let ControlMessage::Ping { client_send_us } = &ctrl_msg {
                        // Same-machine measurement: how long the ping waited before the host
                        // control loop picked it up (socket queue + engine lock).
                        debug!(
                            queue_delay_us = now_us().saturating_sub(*client_send_us),
                            "control ping reached the host"
                        );
                    }
                    let actions = {
                        let mut guard = engine.lock();
                        let actions = guard.handle_control_message(ctrl_msg)?;
                        if !ownership_claimed && guard.is_authenticated() {
                            ownership_claimed = true;
                            claim_host_display_ownership(&host_device_id, session_id);
                        }
                        actions
                    };
                    let mut retransmit = Vec::new();
                    for action in actions {
                        match action {
                            SessionOutboundAction::Control(reply) => {
                                let _ = control_tx.send(EgressItem::Control(reply));
                            }
                            SessionOutboundAction::RetransmitShard(shard) => {
                                retransmit.push(shard);
                            }
                        }
                    }
                    if !retransmit.is_empty()
                        && retransmit_tx
                            .try_send(EgressItem::Shards(retransmit))
                            .is_err()
                    {
                        debug!(
                            "retransmit queue full; dropping batch (the client will NACK again)"
                        );
                    }
                }
                Ok(Ok(InboundMediaEvent::PathPromoted(new_path))) => {
                    liveness.on_inbound(Instant::now());
                    info!(
                        ?new_path,
                        "hot-promoted session transport from Relay to Direct P2P"
                    );
                }
                Ok(Ok(_)) => {
                    liveness.on_inbound(Instant::now());
                }
                Ok(Err(err)) => {
                    if liveness.on_recv_error(Instant::now()) {
                        info!(session_id, "peer socket is gone ({err}); ending session");
                        break;
                    }
                    debug!("ignoring transient UDP receive error: {err}");
                    // A closed peer port makes Windows report the same error on every receive;
                    // pause between attempts so a dead peer cannot spin a core while we wait it out.
                    tokio::time::sleep(RECV_ERROR_BACKOFF).await;
                }
                Err(_elapsed) => {
                    if preempted.load(std::sync::atomic::Ordering::Acquire) {
                        info!(
                            session_id,
                            "superseded by a newer remote session; ending session"
                        );
                        break;
                    }
                    if liveness.silence_remaining(Instant::now()).is_zero() {
                        info!(
                            session_id,
                            "peer silent for {PEER_SILENCE_TIMEOUT:?}; ending session"
                        );
                        break;
                    }
                }
            }
            tokio::task::yield_now().await;
        }
        Ok(())
    }
    .await;
    media_task.abort();
    audio_aux_task.abort();
    egress_task.abort();
    // Wait for all tasks to drop their engine and transport references before returning: the
    // next session can only bind an output once this session's duplication object is released,
    // and dropping `engine` releases any held keys, tears down privacy curtains, and restores display modes.
    let _ = media_task.await;
    let _ = audio_aux_task.await;
    let _ = egress_task.await;
    control_result
}

#[cfg(test)]
mod tests {
    use super::*;
    use prismadesk_proto::SessionViewMode;

    #[test]
    fn empty_access_password_is_treated_as_passwordless_open_host() {
        let mut cfg = HostConfig::default();
        assert!(cfg.effective_access_password().is_none());

        cfg.access_password = Some(String::new());
        assert!(cfg.effective_access_password().is_none());

        cfg.access_password = Some("Secret99".into());
        assert_eq!(cfg.effective_access_password(), Some("Secret99"));

        cfg.access_password = Some(String::new());
        let mut engine = HostSessionEngine::new_synthetic_rtx5070ti(cfg, 640, 360)
            .expect("synthetic host engine");
        engine.set_session_id(42);
        let out = engine
            .handle_control_message(ControlMessage::Authenticate {
                device_id: "open-client".into(),
                password_proof_sha256: compute_salted_password_proof_sha256("anything", 42),
                requested_mode: SessionViewMode::FullDesktop {
                    active_display_ids: vec![0],
                },
            })
            .expect("open-host auth handled");
        assert!(engine.is_authenticated());
        assert!(out.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::AuthResult { accepted: true, .. })
        )));
    }
}
