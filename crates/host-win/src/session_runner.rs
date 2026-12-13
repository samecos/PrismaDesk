//! Async Windows Host Runtime connecting to `prismadesk-serverd`, performing NAT probing and
//! simultaneous UDP hole punching + Relay hot-standby via `HybridSessionTransport`, and driving
//! zero-copy video streaming, 0ms cursor fast-path updates, audio capture, NACK/RFI feedback,
//! virtual displays, Seamless RemoteApp, input injection, and power management.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use prismadesk_net::{
    DeviceIdentity, EncodedVideoShard, FecVideoPacketizer, HybridSessionTransport,
    InboundMediaEvent, OutboundShardRetransmitCache, SessionCipher,
    probe_nat_and_reflexive_candidates, read_signaling_frame, write_signaling_frame,
};
use prismadesk_proto::{
    AudioCaptureScope, AudioPacket, ClipboardPayload, ControlMessage, CursorFastUpdate,
    DEFAULT_SIGNALING_PORT, DEFAULT_STUN_PRIMARY_PORT, DEFAULT_STUN_SECONDARY_PORT, DeviceRole,
    EncodeQualityMode, SeamlessClientCommand, SeamlessWindowEvent, SessionViewMode,
    SignalingMessage, VideoFeedback,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::net::TcpStream;
use tracing::{debug, info, warn};

use crate::audio_wasapi::{
    AudioCaptureBackend, AudioCaptureConfig, VirtualSilentAudioCapturer, create_best_audio_capturer,
};
use crate::capture_dxgi_wgc::{
    CaptureTarget, FrameCaptureBackend, SyntheticTestCaptureBackend,
};
use crate::encode_nvenc::{
    ClientCodecCaps, EncodedFrameOutput, EncoderError, GpuCapabilityProfile, NvencSessionConfig,
    SyntheticVideoEncoder, VideoEncoderBackend, probe_nvenc_driver_caps,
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
    pub seamless_events: Vec<SeamlessWindowEvent>,
}

/// Phase A of one media tick: GPU capture and encode are done, FEC is not applied yet.
#[derive(Debug, Default)]
pub struct RawMediaTick {
    pub cursor: Option<CursorFastUpdate>,
    pub encoded_frames: Vec<EncodedFrameOutput>,
    pub audio: Option<AudioPacket>,
    pub seamless_events: Vec<SeamlessWindowEvent>,
    pub track_id: u16,
    pub fec_overhead_percent: u8,
}

/// Phase B of a media tick: GF(256) FEC packetization. CPU-bound and independent of the engine,
/// so the session runner runs it off the async workers without holding the engine lock.
pub fn packetize_media_tick(
    tick: &RawMediaTick,
) -> Result<Vec<EncodedVideoShard>, prismadesk_net::NetError> {
    let packetizer = FecVideoPacketizer::new(tick.fec_overhead_percent);
    let mut shards = Vec::new();
    for frame in &tick.encoded_frames {
        shards.extend(packetizer.packetize_frame(
            tick.track_id,
            frame.substream_id,
            frame.frame_id,
            frame.is_keyframe,
            frame.is_intra_refresh,
            frame.host_encode_us,
            frame.format_tag,
            &frame.bitstream,
        )?);
    }
    Ok(shards)
}

/// Self-contained per-session Host media & control engine.
/// Decoupled from socket I/O so every feedback loop (NACK, RFI, Virtual Display, Seamless App,
/// Auth, Input/Power) is directly unit-testable on any OS.
pub struct HostSessionEngine {
    config: HostConfig,
    session_id: u64,
    authenticated: bool,
    gpu_profile: GpuCapabilityProfile,
    client_caps: ClientCodecCaps,
    view_mode: SessionViewMode,
    active_track_id: u16,
    // The encoder is declared before the capture backend so it is dropped first: NVENC must
    // unregister the capture surface before the D3D11 device and texture are released.
    encoder: Box<dyn VideoEncoderBackend>,
    capture: Box<dyn FrameCaptureBackend>,
    /// Shared with the media pipeline so shards are recorded without the engine lock.
    retransmit_cache: Arc<Mutex<OutboundShardRetransmitCache>>,
    virtual_display: VirtualDisplayController,
    seamless: SeamlessAppController,
    audio: Box<dyn AudioCaptureBackend>,
    input: Win32InputInjector,
    power: PowerManager,
    last_clipboard: Option<ClipboardPayload>,
}

impl HostSessionEngine {
    pub fn new(
        config: HostConfig,
        capture: Box<dyn FrameCaptureBackend>,
        encoder: Box<dyn VideoEncoderBackend>,
        audio: Box<dyn AudioCaptureBackend>,
        gpu_profile: GpuCapabilityProfile,
    ) -> Result<Self, HostError> {
        let initial_topology = capture.enumerate_displays()?;
        let mut input = Win32InputInjector::new();
        input.mapper_mut().update_from_topology(&initial_topology);

        let initial_display_ids = initial_topology
            .displays
            .first()
            .map(|d| vec![d.display_id])
            .unwrap_or_else(|| vec![0]);

        let virtual_display = VirtualDisplayController::new(initial_topology);
        let retransmit_cache = Arc::new(Mutex::new(OutboundShardRetransmitCache::new(
            config.retransmit_cache_size,
        )));
        let power = PowerManager::new(config.dry_run_power);

        let authenticated = config.access_password.is_none();
        Ok(Self {
            config,
            session_id: 0,
            authenticated,
            gpu_profile,
            client_caps: ClientCodecCaps::default(),
            view_mode: SessionViewMode::FullDesktop {
                active_display_ids: initial_display_ids,
            },
            active_track_id: 1,
            capture,
            encoder,
            retransmit_cache,
            virtual_display,
            seamless: SeamlessAppController::new(),
            audio,
            input,
            power,
            last_clipboard: None,
        })
    }

    /// Creates a default synthetic RTX 5070 Ti session engine for cross-platform simulation & testing.
    pub fn new_synthetic_rtx5070ti(config: HostConfig, width: u32, height: u32) -> Result<Self, HostError> {
        let gpu = GpuCapabilityProfile::rtx_5070_ti();
        let client_caps = ClientCodecCaps::default();
        let enc_cfg = NvencSessionConfig::negotiate(
            &gpu,
            &client_caps,
            config.default_quality,
            width,
            height,
            config.target_fps,
            config.max_bitrate_kbps,
        );
        let capture = Box::new(SyntheticTestCaptureBackend::new(
            width,
            height,
            gpu.adapter_name.clone(),
        ));
        let encoder = Box::new(SyntheticVideoEncoder::new(enc_cfg));
        // Deterministic silent audio keeps the synthetic engine reproducible on every OS;
        // the real WASAPI loopback capturer is wired in `new_platform_best`.
        let audio = Box::new(VirtualSilentAudioCapturer::new(AudioCaptureConfig::default()));
        Self::new(config, capture, encoder, audio, gpu)
    }

    /// Creates the best platform-native session engine (DXGI/WGC + NVENC + WASAPI on Windows,
    /// synthetic RTX 5070 Ti fallback elsewhere).
    pub fn new_platform_best(config: HostConfig) -> Result<Self, HostError> {
        #[cfg(windows)]
        {
            use crate::capture_dxgi_wgc::windows_dxgi::DxgiWgcCaptureBackend;
            use crate::encode_nvenc::create_best_encoder;
            use windows::core::Interface;

            if let Ok(dxgi) = DxgiWgcCaptureBackend::new(0) {
                let topo = dxgi.enumerate_displays()?;
                let first_disp = topo.displays.first();
                let gpu_name = first_disp
                    .map(|d| d.gpu_adapter_name.clone())
                    .unwrap_or_else(|| "NVIDIA GeForce RTX 5070 Ti".into());
                let width = first_disp.map(|d| d.width).unwrap_or(1920);
                let height = first_disp.map(|d| d.height).unwrap_or(1080);
                let mut gpu = GpuCapabilityProfile::detect_from_adapter_name(&gpu_name);
                let raw_dev = dxgi.d3d11_device().as_raw();
                if let Some(caps) = probe_nvenc_driver_caps(raw_dev) {
                    info!(?caps, "probed NVENC driver capabilities");
                    gpu.apply_driver_caps(&caps);
                }
                let enc_cfg = NvencSessionConfig::negotiate(
                    &gpu,
                    &ClientCodecCaps::default(),
                    config.default_quality,
                    width,
                    height,
                    config.target_fps,
                    config.max_bitrate_kbps,
                );
                let encoder = create_best_encoder(enc_cfg.clone(), raw_dev);
                info!(
                    backend = encoder.backend_name(),
                    codec = ?enc_cfg.codec,
                    chroma = ?enc_cfg.chroma,
                    width,
                    height,
                    "selected video encoder"
                );
                let audio = create_best_audio_capturer(AudioCaptureConfig::default());
                return Self::new(config, Box::new(dxgi), encoder, audio, gpu);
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

    pub fn gpu_profile(&self) -> &GpuCapabilityProfile {
        &self.gpu_profile
    }

    pub fn encoder(&self) -> &dyn VideoEncoderBackend {
        self.encoder.as_ref()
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

    pub fn last_clipboard(&self) -> Option<&ClipboardPayload> {
        self.last_clipboard.as_ref()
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
                let accepted = match &self.config.access_password {
                    None => true,
                    Some(expected_pw) => {
                        let unsalted = compute_password_proof_sha256(expected_pw);
                        let salted =
                            compute_salted_password_proof_sha256(expected_pw, self.session_id);
                        password_proof_sha256 == salted || password_proof_sha256 == unsalted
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
                    host_gpu_name: self.gpu_profile.adapter_name.clone(),
                    topology: if accepted {
                        Some(self.virtual_display.topology().clone())
                    } else {
                        None
                    },
                }));
            }
            ControlMessage::ConfigureVideoTrack(track_cfg) => {
                self.active_track_id = track_cfg.track_id;
                let nvenc_cfg = NvencSessionConfig::from_track_config(&track_cfg);
                self.encoder.reconfigure(nvenc_cfg)?;
                info!(
                    track_id = track_cfg.track_id,
                    codec = ?track_cfg.codec,
                    chroma = ?track_cfg.chroma,
                    quality = ?track_cfg.quality_mode,
                    "reconfigured video track encoder"
                );
            }
            ControlMessage::VideoFeedback(feedback) => match feedback {
                VideoFeedback::SelectiveNack {
                    track_id,
                    frame_id,
                    missing_shards,
                } => {
                    let found = self
                        .retransmit_cache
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
                    self.encoder
                        .invalidate_reference_frames(damaged_frame_id, last_good_frame_id)?;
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
                    let curr = self.encoder.config().clone();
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
                        codec = ?negotiated.codec,
                        chroma = ?negotiated.chroma,
                        dual_nv12 = negotiated.dual_nv12_mode,
                        "renegotiated NVENC profile from client codec capabilities"
                    );
                    self.encoder.reconfigure(negotiated)?;
                }
            },
            ControlMessage::SwitchViewMode(mode) => {
                info!(?mode, "switching host session view mode");
                self.view_mode = mode.clone();
                match &mode {
                    SessionViewMode::FullDesktop { .. } => {
                        let _ = self.audio.reconfigure_scope(AudioCaptureScope::SystemGlobal);
                    }
                    SessionViewMode::SeamlessApp {
                        isolate_process_audio,
                        ..
                    } => {
                        if *isolate_process_audio {
                            if let Some(&pid) = self.seamless.tracker().tracked_pids().iter().next() {
                                let _ = self
                                    .audio
                                    .reconfigure_scope(AudioCaptureScope::ProcessIsolated {
                                        root_pid: pid,
                                    });
                            }
                        }
                    }
                }
                let target = self.current_capture_target();
                let _ = self.capture.reconfigure_target(target);
            }
            ControlMessage::VirtualDisplay(cmd) => {
                let updated = self.virtual_display.apply_command(cmd)?;
                self.input.mapper_mut().update_from_topology(&updated);
                actions.push(SessionOutboundAction::Control(
                    ControlMessage::DisplayTopologyChanged(updated),
                ));
            }
            ControlMessage::SeamlessCommand(cmd) => {
                let isolate_audio_requested = matches!(
                    cmd,
                    SeamlessClientCommand::LaunchApp {
                        isolate_process_audio: true,
                        ..
                    }
                );
                let events = self
                    .seamless
                    .handle_command(cmd, &mut self.virtual_display);
                for ev in events {
                    if let SeamlessWindowEvent::AppLaunchSucceeded {
                        root_process_id, ..
                    } = &ev
                    {
                        if isolate_audio_requested {
                            let _ = self
                                .audio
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
                self.last_clipboard = Some(payload);
            }
            ControlMessage::Power(cmd) => {
                self.power.execute(cmd)?;
            }
            ControlMessage::PromoteTransport {
                new_tier,
                probe_token,
            } => {
                info!(?new_tier, probe_token, "client notified transport promotion");
            }
            ControlMessage::AuthResult { .. }
            | ControlMessage::DisplayTopologyChanged(_)
            | ControlMessage::SeamlessEvent(_) => {}
        }

        Ok(actions)
    }

    /// Phase A: zero-copy capture -> GPU encode -> 0ms cursor fast-path -> WASAPI audio ->
    /// Seamless window diff. No FEC here, so the engine lock is held only for GPU work.
    pub fn capture_and_encode(&mut self) -> Result<RawMediaTick, HostError> {
        let mut out = RawMediaTick {
            track_id: self.active_track_id,
            fec_overhead_percent: self.config.fec_overhead_percent,
            ..RawMediaTick::default()
        };
        let target = self.current_capture_target();
        let surface_id = match target {
            CaptureTarget::DesktopDisplay { display_id } => display_id as u64,
            CaptureTarget::SeamlessWindow { hwnd, .. } => hwnd,
        };

        if let Some(frame) = self.capture.capture_next_frame(target, 4)? {
            out.cursor = frame.cursor_update.clone();
            out.encoded_frames = self.encoder.encode_frame(&frame, false)?;
        } else if let Some(cursor) = self.capture.take_cursor_update(surface_id) {
            // Initial / pointer-only / keepalive cursor state without a new desktop image.
            out.cursor = Some(cursor);
        }

        if let Some(audio_pkt) = self.audio.read_next_packet()? {
            out.audio = Some(audio_pkt);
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
            cursor: raw.cursor,
            video_shards: shards,
            audio: raw.audio,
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

        let mut udp_socket = Arc::new(HybridSessionTransport::bind_any_ipv4(0)?);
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
        write_signaling_frame(&mut tcp, &register_msg).await?;

        let ack = read_signaling_frame(&mut tcp).await?;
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
                    write_signaling_frame(&mut tcp, &hb).await?;
                }
                frame_res = read_signaling_frame(&mut tcp) => {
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
                            if let Ok(next_sock) = HybridSessionTransport::bind_any_ipv4(0) {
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
                                    let _ = write_signaling_frame(&mut tcp, &hb).await;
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
        warn!("no initial transport path established during punch race; waiting for inbound probes");
    }

    let frame_period_ms = (1000 / config.target_fps.clamp(15, 240) as u64).max(4);
    let require_hardware_encoder = config.require_hardware_encoder;
    let mut initial_engine = HostSessionEngine::new_platform_best(config)?;
    if require_hardware_encoder && !initial_engine.encoder().is_hardware() {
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

    // The media pipeline runs in its own task: a multi-megabyte lossless keyframe takes long to
    // FEC-encode and send, and must never delay control messages (input, NACK, RFI, power).
    let media_task = {
        let engine = Arc::clone(&engine);
        let transport = Arc::clone(&transport);
        let retransmit_cache = Arc::clone(&retransmit_cache);
        tokio::spawn(async move {
            let mut media_tick = tokio::time::interval(Duration::from_millis(frame_period_ms));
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
                    match guard.capture_and_encode() {
                        Ok(raw) => raw,
                        Err(err) => {
                            warn!("media tick failed: {err}");
                            continue;
                        }
                    }
                };

                // Small, latency-sensitive items go out directly, before the video burst.
                if let Some(cursor) = raw.cursor.as_ref() {
                    let _ = transport.send_cursor(cursor).await;
                }
                if let Some(audio) = raw.audio.as_ref() {
                    let _ = transport.send_audio(audio).await;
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

    let control_result: Result<(), HostError> = async {
        loop {
            match transport.recv_event().await {
                Ok(InboundMediaEvent::Control(ctrl_msg)) => {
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
                        guard.handle_control_message(ctrl_msg)?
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
                        && retransmit_tx.try_send(EgressItem::Shards(retransmit)).is_err()
                    {
                        debug!("retransmit queue full; dropping batch (the client will NACK again)");
                    }
                }
                Ok(InboundMediaEvent::PathPromoted(new_path)) => {
                    info!(?new_path, "hot-promoted session transport from Relay to Direct P2P");
                }
                Ok(_) => {}
                Err(err) => {
                    debug!("ignoring transient UDP receive error: {err}");
                }
            }
            tokio::task::yield_now().await;
        }
    }
    .await;
    media_task.abort();
    egress_task.abort();
    control_result
}
