use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::{Mutex, RwLock};
use prismadesk_net::{
    ActivePathState, DeviceIdentity, HybridSessionTransport, InboundMediaEvent, NetError,
    SessionCipher, decode_stun_datagram, discover_local_interface_candidates, encode_stun_datagram,
    perform_client_ephemeral_handshake, probe_nat_and_reflexive_candidates,
    read_maybe_encrypted_signaling_frame, send_udp_dual_stack, write_signaling_frame_auto,
};
use prismadesk_proto::{
    AudioCodec, AudioPacket, ChromaFormat, ClipboardFormatKind, ClipboardPayload, ClipboardPolicy,
    ControlMessage, CursorFastUpdate, DeviceRole, DisplayMappingReport, DisplayTopology,
    DroppedFileMeta, EndpointCandidate, HostPowerCommand, InputEvent, NatType, RelayNodeConfig,
    SeamlessClientCommand, ServerClusterConfig, SessionViewMode, SignalingMessage,
    StunProbeMessage, TransportTier, VideoCodec, VideoFeedback, VirtualDisplayCommand,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::net::{TcpStream, lookup_host};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{interval, timeout};
use tracing::{debug, info, warn};

use crate::seamless_state::{SeamlessStateStore, SeamlessUiNotification};
use crate::video_pipeline::{AssembledVideoFrame, MultiTrackVideoDemuxer};
use crate::wake_client::WakeProgressEvent;

/// Hard maximum size for a clipboard payload accepted by the client (`8 MiB`).
pub const MAX_CLIPBOARD_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;
const EXPLICIT_CLIPBOARD_PULL_TTL: Duration = Duration::from_secs(15);

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("network error: {0}")]
    Net(#[from] NetError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("configuration error: {0}")]
    Config(String),
    #[error("signaling error: {0}")]
    Signaling(String),
    #[error("target host is offline: {target_device_id}")]
    PeerOffline {
        target_device_id: String,
        last_seen_unix_secs: Option<u64>,
        registered_wake_buddies: Vec<String>,
    },
    #[error("session is disconnected")]
    Disconnected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionConnectionState {
    Disconnected,
    ProbingNat,
    Signaling,
    HolePunching,
    Authenticating,
    Connected,
    Failed,
}

/// Live glass-to-glass telemetry snapshot for the client HUD and FFI polling.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionStats {
    pub state: SessionConnectionState,
    pub session_id: u64,
    pub target_device_id: String,
    pub active_tier: Option<TransportTier>,
    pub is_relayed: bool,
    pub remote_endpoint: String,
    pub local_nat_type: NatType,
    pub rtt_ms: f64,
    pub fps: f32,
    pub bitrate_mbps: f32,
    pub active_codec: VideoCodec,
    pub active_chroma: ChromaFormat,
    pub fec_recovered_frames: u64,
    pub nacks_sent: u64,
    pub rfi_sent: u64,
    pub host_gpu_name: String,
    pub host_encode_ms: f32,
    pub network_transit_ms: f32,
    #[serde(default)]
    pub rejected_reverse_commands: u64,
}

impl Default for SessionStats {
    fn default() -> Self {
        Self {
            state: SessionConnectionState::Disconnected,
            session_id: 0,
            target_device_id: String::new(),
            active_tier: None,
            is_relayed: false,
            remote_endpoint: String::new(),
            local_nat_type: NatType::PortRestrictedCone,
            rtt_ms: 0.0,
            fps: 0.0,
            bitrate_mbps: 0.0,
            active_codec: VideoCodec::Hevc,
            active_chroma: ChromaFormat::Yuv444Native,
            fec_recovered_frames: 0,
            nacks_sent: 0,
            rfi_sent: 0,
            host_gpu_name: String::new(),
            host_encode_ms: 0.0,
            network_transit_ms: 0.0,
            rejected_reverse_commands: 0,
        }
    }
}

/// Decoder capabilities advertised by the client during session authentication.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientCodecCapabilitiesSpec {
    pub supports_hevc_444_hw: bool,
    pub supports_av1_444_hw: bool,
    pub supports_dual_nv12_shader: bool,
    pub supports_hdr10: bool,
    pub max_refresh_hz: u16,
}

impl Default for ClientCodecCapabilitiesSpec {
    fn default() -> Self {
        Self {
            supports_hevc_444_hw: true,
            supports_av1_444_hw: true,
            supports_dual_nv12_shader: true,
            supports_hdr10: true,
            max_refresh_hz: 120,
        }
    }
}

impl ClientCodecCapabilitiesSpec {
    pub fn into_feedback(self) -> VideoFeedback {
        VideoFeedback::ClientCodecCapabilities {
            supports_hevc_444_hw: self.supports_hevc_444_hw,
            supports_av1_444_hw: self.supports_av1_444_hw,
            supports_dual_nv12_shader: self.supports_dual_nv12_shader,
            supports_hdr10: self.supports_hdr10,
            max_refresh_hz: self.max_refresh_hz,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectOptions {
    pub target_device_id: String,
    pub password: String,
    pub view_mode: SessionViewMode,
    #[serde(default)]
    pub capabilities: ClientCodecCapabilitiesSpec,
    #[serde(default = "default_true")]
    pub prefer_relay_standby: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectLanConnectOptions {
    pub host_addr: SocketAddr,
    pub host_device_id: String,
    /// Optional 32-byte X25519 host public key; if omitted, performs ephemeral X25519 handshake (falling back to PSK).
    #[serde(default)]
    pub host_pubkey_x25519: Option<[u8; 32]>,
    #[serde(default = "default_lan_session_id")]
    pub session_id: u64,
    pub password: String,
    pub view_mode: SessionViewMode,
    #[serde(default)]
    pub capabilities: ClientCodecCapabilitiesSpec,
}

fn default_lan_session_id() -> u64 {
    rand::random::<u64>().max(1)
}

/// Diagnostic snapshot returned by `probe_cluster_nat`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NatDiagnosticReport {
    pub nat_type: NatType,
    pub has_global_ipv6: bool,
    pub candidates: Vec<EndpointCandidate>,
}

/// Structured UI events emitted to Flutter (via JSON queue in FFI or direct callback in Rust).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UiEvent {
    ConnectionStateChanged {
        state: SessionConnectionState,
        detail: String,
    },
    StatsUpdated {
        stats: SessionStats,
    },
    DisplayTopologyChanged {
        topology: DisplayTopology,
    },
    VideoTrackConfigured {
        track_id: u16,
    },
    VideoTrackRemoved {
        track_id: u16,
    },
    DisplayMappingCompleted {
        report: DisplayMappingReport,
    },
    PrivacyModeChanged {
        active: bool,
        curtain_monitors: u32,
        physical_input_blocked: bool,
        local_speakers_muted: bool,
    },
    Seamless {
        notification: SeamlessUiNotification,
    },
    WakeProgress {
        progress: WakeProgressEvent,
    },
    ClipboardOffered {
        sequence: u64,
        formats: Vec<ClipboardFormatKind>,
        byte_len: u64,
    },
    ClipboardReceived {
        payload: ClipboardPayload,
    },
    PeerOffline {
        target_device_id: String,
        last_seen_unix_secs: Option<u64>,
        registered_wake_buddies: Vec<String>,
    },
    Error {
        code: String,
        message: String,
    },
}

pub type VideoFrameSink = Arc<dyn Fn(&AssembledVideoFrame) + Send + Sync>;
pub type CursorSink = Arc<dyn Fn(&CursorFastUpdate) + Send + Sync>;
pub type AudioSink = Arc<dyn Fn(&AudioPacket) + Send + Sync>;
pub type UiEventSink = Arc<dyn Fn(UiEvent) + Send + Sync>;

#[derive(Clone, Default)]
pub struct SessionCallbacks {
    pub on_video_frame: Option<VideoFrameSink>,
    pub on_cursor: Option<CursorSink>,
    pub on_audio: Option<AudioSink>,
    pub on_ui_event: Option<UiEventSink>,
}

impl SessionCallbacks {
    pub fn emit_ui(&self, ev: UiEvent) {
        if let Some(cb) = &self.on_ui_event {
            cb(ev);
        }
    }
}

/// Sanitizes a `DroppedFileMeta::relative_path` received from a remote Host:
/// rejects `..` traversal components, rooted paths (`/`, `\`), Windows drive letters / NTFS ADS (`:`),
/// NUL/control characters, and Windows reserved device names.
pub fn sanitize_dropped_relative_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed.contains(':')
        || trimmed.bytes().any(|b| b < 0x20)
    {
        return None;
    }

    let mut clean_segments = Vec::new();
    for seg in trimmed.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return None;
        }
        let base_upper = seg
            .split('.')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_uppercase();
        if matches!(
            base_upper.as_str(),
            "CON"
                | "PRN"
                | "AUX"
                | "NUL"
                | "COM1"
                | "COM2"
                | "COM3"
                | "COM4"
                | "COM5"
                | "COM6"
                | "COM7"
                | "COM8"
                | "COM9"
                | "LPT1"
                | "LPT2"
                | "LPT3"
                | "LPT4"
                | "LPT5"
                | "LPT6"
                | "LPT7"
                | "LPT8"
                | "LPT9"
        ) {
            return None;
        }
        clean_segments.push(seg);
    }

    if clean_segments.is_empty() {
        None
    } else {
        Some(clean_segments.join("/"))
    }
}

/// Validates maximum clipboard byte size (`8 MiB`) and sanitizes any file-drop relative paths.
pub fn sanitize_clipboard_payload(payload: ClipboardPayload) -> Option<ClipboardPayload> {
    match payload {
        ClipboardPayload::PlainText(s) => {
            (s.len() <= MAX_CLIPBOARD_PAYLOAD_BYTES).then_some(ClipboardPayload::PlainText(s))
        }
        ClipboardPayload::Html(s) => {
            (s.len() <= MAX_CLIPBOARD_PAYLOAD_BYTES).then_some(ClipboardPayload::Html(s))
        }
        ClipboardPayload::ImagePng(bytes) => (bytes.len() <= MAX_CLIPBOARD_PAYLOAD_BYTES)
            .then_some(ClipboardPayload::ImagePng(bytes)),
        ClipboardPayload::FileDropOffer { transfer_id, files } => {
            if files.len() > 4096 {
                return None;
            }
            let was_non_empty = !files.is_empty();
            let mut total_meta_bytes = 0usize;
            let mut clean_files = Vec::with_capacity(files.len());
            for f in files {
                let Some(clean_path) = sanitize_dropped_relative_path(&f.relative_path) else {
                    continue;
                };
                total_meta_bytes = total_meta_bytes.saturating_add(clean_path.len());
                if total_meta_bytes > MAX_CLIPBOARD_PAYLOAD_BYTES {
                    return None;
                }
                clean_files.push(DroppedFileMeta {
                    relative_path: clean_path,
                    size_bytes: f.size_bytes,
                });
            }
            if was_non_empty && clean_files.is_empty() {
                return None;
            }
            Some(ClipboardPayload::FileDropOffer {
                transfer_id,
                files: clean_files,
            })
        }
    }
}

fn clipboard_matches_requested_format(
    payload: &ClipboardPayload,
    format: ClipboardFormatKind,
) -> bool {
    matches!(
        (payload, format),
        (
            ClipboardPayload::PlainText(_),
            ClipboardFormatKind::PlainText
        ) | (ClipboardPayload::Html(_), ClipboardFormatKind::Html)
            | (ClipboardPayload::ImagePng(_), ClipboardFormatKind::ImagePng)
    )
}

#[derive(Clone, Copy)]
struct PendingClipboardPull {
    format: ClipboardFormatKind,
    expires_at: Instant,
}

enum OutboundSessionCmd {
    Control(ControlMessage),
    Audio(AudioPacket),
}

/// Active PrismaDesk client session handling signaling, P2P hole punch + Relay hot-standby,
/// E2EE ChaCha20-Poly1305 media transport, strict asymmetric protocol firewall, multi-track FEC
/// video assembly, 0ms cursor, audio, and Seamless RemoteApp window tree synchronization.
pub struct ClientSession {
    transport: Arc<HybridSessionTransport>,
    demuxer: Arc<Mutex<MultiTrackVideoDemuxer>>,
    stats: Arc<RwLock<SessionStats>>,
    seamless: Arc<SeamlessStateStore>,
    topology: Arc<RwLock<Option<DisplayTopology>>>,
    display_mapping: Arc<RwLock<Option<DisplayMappingReport>>>,
    clipboard_policy: Arc<RwLock<ClipboardPolicy>>,
    pending_clipboard_pull: Arc<Mutex<Option<PendingClipboardPull>>>,
    rejected_reverse_commands: Arc<AtomicU64>,
    rejected_clipboard_payloads: Arc<AtomicU64>,
    media_sync_clock: Arc<RwLock<Option<(u64, u16, u32, u32)>>>,
    callbacks: SessionCallbacks,
    tx_cmd: mpsc::UnboundedSender<OutboundSessionCmd>,
    running: Arc<AtomicBool>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl ClientSession {
    fn now_us() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros() as u64
    }

    pub fn hash_password_proof(password: &str, session_id: u64) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(password.as_bytes());
        hasher.update(session_id.to_be_bytes());
        hasher.finalize().into()
    }

    async fn resolve_socket_addr(spec: &str) -> Result<SocketAddr, ClientError> {
        if let Ok(addr) = spec.parse::<SocketAddr>() {
            return Ok(addr);
        }
        let mut addrs = lookup_host(spec)
            .await
            .map_err(|e| ClientError::Config(format!("failed to resolve '{spec}': {e}")))?;
        addrs
            .next()
            .ok_or_else(|| ClientError::Config(format!("no addresses resolved for '{spec}'")))
    }

    async fn measure_single_relay_rtt(node: &RelayNodeConfig, probe_timeout: Duration) -> Duration {
        let tcp_fut = async {
            let Some(tls_ep) = node
                .tls443_endpoint
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            else {
                return Duration::MAX;
            };
            let Ok(addr) = Self::resolve_socket_addr(tls_ep).await else {
                return Duration::MAX;
            };
            let start = Instant::now();
            match timeout(probe_timeout, TcpStream::connect(addr)).await {
                Ok(Ok(stream)) => {
                    drop(stream);
                    start.elapsed()
                }
                _ => Duration::MAX,
            }
        };

        let udp_fut = async {
            if node.udp_endpoint.trim().is_empty() {
                return Duration::MAX;
            }
            let Ok(addr) = Self::resolve_socket_addr(&node.udp_endpoint).await else {
                return Duration::MAX;
            };
            let Ok(sock) = HybridSessionTransport::bind_dual_stack_any() else {
                return Duration::MAX;
            };
            let tx_id: u64 = rand::random();
            let Ok(pkt) = encode_stun_datagram(&StunProbeMessage::BindingRequest {
                transaction_id: tx_id,
                device_id: "relay-rtt-probe".into(),
            }) else {
                return Duration::MAX;
            };
            let start = Instant::now();
            if send_udp_dual_stack(&sock, &pkt, addr).await.is_err() {
                return Duration::MAX;
            }
            let mut buf = [0u8; 512];
            match timeout(probe_timeout, sock.recv_from(&mut buf)).await {
                Ok(Ok((n, _))) => match decode_stun_datagram(&buf[..n]) {
                    Ok(StunProbeMessage::BindingResponse { transaction_id, .. })
                        if transaction_id == tx_id =>
                    {
                        start.elapsed()
                    }
                    _ => Duration::MAX,
                },
                _ => Duration::MAX,
            }
        };

        let (tcp_rtt, udp_rtt) = tokio::join!(tcp_fut, udp_fut);
        tcp_rtt.min(udp_rtt)
    }

    /// Probes all configured `RelayNodeConfig` endpoints concurrently and returns them ordered by
    /// lowest measured RTT (unreachable nodes sort last in original configuration order).
    pub async fn rank_relay_nodes_by_rtt(
        relay_nodes: &[RelayNodeConfig],
        probe_timeout: Duration,
    ) -> Vec<(RelayNodeConfig, Duration)> {
        if relay_nodes.is_empty() {
            return Vec::new();
        }
        if relay_nodes.len() == 1 {
            let rtt = Self::measure_single_relay_rtt(&relay_nodes[0], probe_timeout).await;
            return vec![(relay_nodes[0].clone(), rtt)];
        }

        let mut handles = Vec::with_capacity(relay_nodes.len());
        for (idx, node) in relay_nodes.iter().cloned().enumerate() {
            handles.push(tokio::spawn(async move {
                let rtt = Self::measure_single_relay_rtt(&node, probe_timeout).await;
                (idx, node, rtt)
            }));
        }

        let mut results = Vec::with_capacity(relay_nodes.len());
        for h in handles {
            if let Ok(item) = h.await {
                results.push(item);
            }
        }
        results.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
        results
            .into_iter()
            .map(|(_, node, rtt)| (node, rtt))
            .collect()
    }

    /// Selects the lowest-RTT relay node from `relay_nodes`.
    pub async fn select_fastest_relay_node(
        relay_nodes: &[RelayNodeConfig],
        probe_timeout: Duration,
    ) -> Option<(RelayNodeConfig, Duration)> {
        Self::rank_relay_nodes_by_rtt(relay_nodes, probe_timeout)
            .await
            .into_iter()
            .next()
    }

    /// Runs dual-port STUN NAT type, IPv6, & NAT-PMP reflexive candidate discovery against the configured cluster.
    pub async fn probe_cluster_nat(
        cluster: Option<&ServerClusterConfig>,
        device_id: &str,
    ) -> Result<NatDiagnosticReport, ClientError> {
        let sock = HybridSessionTransport::bind_dual_stack_any()?;
        let local_port = sock.local_addr()?.port();

        if let Some(cfg) = cluster {
            if !cfg.stun_primary.trim().is_empty() && !cfg.stun_secondary.trim().is_empty() {
                if let (Ok(p1), Ok(p2)) = (
                    Self::resolve_socket_addr(&cfg.stun_primary).await,
                    Self::resolve_socket_addr(&cfg.stun_secondary).await,
                ) {
                    let (nat_type, candidates) = probe_nat_and_reflexive_candidates(
                        &sock,
                        p1,
                        p2,
                        device_id,
                        Duration::from_millis(900),
                    )
                    .await?;
                    let has_global_ipv6 = candidates
                        .iter()
                        .any(|c| c.tier == TransportTier::Ipv6Direct);
                    return Ok(NatDiagnosticReport {
                        nat_type,
                        has_global_ipv6,
                        candidates,
                    });
                }
            }
        }

        let candidates = discover_local_interface_candidates(local_port);
        let has_global_ipv6 = candidates
            .iter()
            .any(|c| c.tier == TransportTier::Ipv6Direct);
        Ok(NatDiagnosticReport {
            nat_type: NatType::PortRestrictedCone,
            has_global_ipv6,
            candidates,
        })
    }

    /// Full async cluster session lifecycle:
    /// 1. Dual-stack socket + Dual-port STUN + NAT-PMP probe (+ parallel Multi-Relay RTT ranking if `relay_nodes.len() > 1`)
    /// 2. Signaling Register & ConnectRequest -> PunchCoordinate (or PeerOffline)
    /// 3. 5-tier Happy Eyeballs authenticated hole punch + UDP/TCP-443 Relay hot-standby race + zero-drop background promotion
    /// 4. E2EE Authenticate + ClientCodecCapabilities + strict asymmetric firewall media/cursor/audio/control loops
    pub async fn connect_via_cluster(
        cluster: &ServerClusterConfig,
        identity: &DeviceIdentity,
        local_device_id: &str,
        device_name: &str,
        opts: ConnectOptions,
        seamless: Arc<SeamlessStateStore>,
        callbacks: SessionCallbacks,
    ) -> Result<Arc<Self>, ClientError> {
        if cluster.signaling_endpoint.trim().is_empty() {
            return Err(ClientError::Config(
                "signaling_endpoint must be configured".into(),
            ));
        }

        callbacks.emit_ui(UiEvent::ConnectionStateChanged {
            state: SessionConnectionState::ProbingNat,
            detail: format!("Probing NAT via {}", cluster.stun_primary),
        });

        let udp_socket = Arc::new(HybridSessionTransport::bind_dual_stack_any()?);
        let local_port = udp_socket.local_addr()?.port();

        let nat_fut = async {
            if !cluster.stun_primary.trim().is_empty() && !cluster.stun_secondary.trim().is_empty()
            {
                match (
                    Self::resolve_socket_addr(&cluster.stun_primary).await,
                    Self::resolve_socket_addr(&cluster.stun_secondary).await,
                ) {
                    (Ok(p1), Ok(p2)) => probe_nat_and_reflexive_candidates(
                        &udp_socket,
                        p1,
                        p2,
                        local_device_id,
                        Duration::from_millis(850),
                    )
                    .await
                    .unwrap_or_else(|_| {
                        (
                            NatType::PortRestrictedCone,
                            discover_local_interface_candidates(local_port),
                        )
                    }),
                    _ => (
                        NatType::PortRestrictedCone,
                        discover_local_interface_candidates(local_port),
                    ),
                }
            } else {
                (
                    NatType::PortRestrictedCone,
                    discover_local_interface_candidates(local_port),
                )
            }
        };

        let relay_rank_fut = async {
            if cluster.relay_nodes.len() > 1 {
                Self::rank_relay_nodes_by_rtt(&cluster.relay_nodes, Duration::from_millis(150))
                    .await
            } else {
                cluster
                    .relay_nodes
                    .first()
                    .cloned()
                    .map(|n| vec![(n, Duration::ZERO)])
                    .unwrap_or_default()
            }
        };

        let ((local_nat, local_candidates), ranked_relays) = tokio::join!(nat_fut, relay_rank_fut);

        callbacks.emit_ui(UiEvent::ConnectionStateChanged {
            state: SessionConnectionState::Signaling,
            detail: format!(
                "Connecting to signaling server {}",
                cluster.signaling_endpoint
            ),
        });

        let mut sig_stream = timeout(
            Duration::from_secs(5),
            TcpStream::connect(&cluster.signaling_endpoint),
        )
        .await
        .map_err(|_| ClientError::Signaling("signaling connect timeout".into()))??;

        // ALL ROADS ENCRYPTED: a cluster deployment must carry a cluster access key so signaling
        // (identities, candidates, host MACs, relay tokens) is never cleartext and the server is
        // authenticated by that shared secret. Unkeyed signaling is an explicit legacy opt-in.
        if cluster
            .cluster_access_key
            .as_deref()
            .is_none_or(|k| k.trim().is_empty())
            && std::env::var_os("PRISMADESK_ALLOW_UNKEYED_SIGNALING").is_none()
        {
            return Err(ClientError::Signaling(
                "refusing unkeyed signaling: configure a cluster access key on both the server and \
                 this client (or set PRISMADESK_ALLOW_UNKEYED_SIGNALING=1 for a legacy deployment)"
                    .into(),
            ));
        }

        let register_msg = SignalingMessage::Register {
            device_id: local_device_id.to_string(),
            device_name: device_name.to_string(),
            role: DeviceRole::ControllerClient,
            cluster_key: cluster.cluster_access_key.clone(),
            public_key_x25519: identity.public_bytes(),
            nat_type: local_nat,
            candidates: local_candidates.clone(),
            host_mac_addrs: Vec::new(),
        };
        write_signaling_frame_auto(
            &mut sig_stream,
            &register_msg,
            cluster.cluster_access_key.as_deref(),
        )
        .await?;

        match timeout(
            Duration::from_secs(5),
            read_maybe_encrypted_signaling_frame(
                &mut sig_stream,
                cluster.cluster_access_key.as_deref(),
            ),
        )
        .await
        .map_err(|_| ClientError::Signaling("RegisterAck timeout".into()))??
        {
            SignalingMessage::RegisterAck { ok: true, .. } => {}
            SignalingMessage::RegisterAck {
                ok: false, message, ..
            } => {
                return Err(ClientError::Signaling(format!(
                    "registration rejected: {message}"
                )));
            }
            other => {
                return Err(ClientError::Signaling(format!(
                    "unexpected response to Register: {other:?}"
                )));
            }
        }

        let prefer_relay = opts.prefer_relay_standby || matches!(local_nat, NatType::UdpBlocked);
        let connect_req = SignalingMessage::ConnectRequest {
            requester_id: local_device_id.to_string(),
            target_device_id: opts.target_device_id.clone(),
            requester_pubkey: identity.public_bytes(),
            requester_nat: local_nat,
            requester_candidates: local_candidates,
            prefer_relay_standby: prefer_relay,
        };
        write_signaling_frame_auto(
            &mut sig_stream,
            &connect_req,
            cluster.cluster_access_key.as_deref(),
        )
        .await?;

        let coord = match timeout(
            Duration::from_secs(6),
            read_maybe_encrypted_signaling_frame(
                &mut sig_stream,
                cluster.cluster_access_key.as_deref(),
            ),
        )
        .await
        .map_err(|_| ClientError::Signaling("PunchCoordinate timeout".into()))??
        {
            SignalingMessage::PunchCoordinate {
                session_id,
                punch_token,
                peer_device_id,
                peer_pubkey,
                peer_nat,
                peer_candidates,
                relay_ticket,
            } => (
                session_id,
                punch_token,
                peer_device_id,
                peer_pubkey,
                peer_nat,
                peer_candidates,
                relay_ticket,
            ),
            SignalingMessage::PeerOffline {
                target_device_id,
                last_seen_unix_secs,
                registered_wake_buddies,
            } => {
                callbacks.emit_ui(UiEvent::PeerOffline {
                    target_device_id: target_device_id.clone(),
                    last_seen_unix_secs,
                    registered_wake_buddies: registered_wake_buddies.clone(),
                });
                return Err(ClientError::PeerOffline {
                    target_device_id,
                    last_seen_unix_secs,
                    registered_wake_buddies,
                });
            }
            other => {
                return Err(ClientError::Signaling(format!(
                    "unexpected response to ConnectRequest: {other:?}"
                )));
            }
        };

        let (
            session_id,
            punch_token,
            peer_device_id,
            peer_pubkey,
            peer_nat,
            peer_candidates,
            mut relay_ticket,
        ) = coord;

        // Enrich relay ticket with fastest probed RelayNodeConfig TLS-443 endpoint if omitted by signaling
        if let Some(ref mut ticket) = relay_ticket {
            if ticket.relay_tls_addr.is_none() {
                for (node, _) in &ranked_relays {
                    if let Some(tls_ep) = node
                        .tls443_endpoint
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                    {
                        if let Ok(addr) = Self::resolve_socket_addr(tls_ep).await {
                            ticket.relay_tls_addr = Some(addr);
                            break;
                        }
                    }
                }
            }
        }

        callbacks.emit_ui(UiEvent::ConnectionStateChanged {
            state: SessionConnectionState::HolePunching,
            detail: format!(
                "Racing 5-tier P2P punch ({} candidates) + Relay hot-standby",
                peer_candidates.len()
            ),
        });

        let cipher = Arc::new(SessionCipher::from_ecdh(
            identity,
            &peer_pubkey,
            session_id,
            true,
        )?);
        let transport = Arc::new(HybridSessionTransport::new(
            udp_socket,
            session_id,
            local_device_id,
            cipher,
            punch_token,
        ));
        transport.set_local_nat(local_nat);

        let active_path = transport
            .start_punch_and_relay_race(
                peer_nat,
                &peer_candidates,
                relay_ticket.as_ref(),
                6,
                Duration::from_millis(80),
            )
            .await?
            .ok_or(NetError::NoActiveTransportPath)?;

        let session = Self::finalize_session(
            transport,
            session_id,
            peer_device_id,
            local_device_id.to_string(),
            local_nat,
            active_path,
            opts.password,
            opts.view_mode,
            opts.capabilities,
            seamless,
            callbacks,
        )
        .await?;

        // If started on UDP Relay hot-standby, continue low-rate background hole-punch probes
        // using `send_punch_probes_only` (NEVER calling `recv_from`, so `inbound_task` receives
        // `PeerPunchPongAuth` and promotes to Direct P2P with 0 dropped video/control packets!).
        if active_path.is_relayed && local_nat != NatType::UdpBlocked && !peer_candidates.is_empty()
        {
            let bg_transport = Arc::clone(&session.transport);
            let bg_running = Arc::clone(&session.running);
            let bg_candidates = peer_candidates;
            let bg_device_id = local_device_id.to_string();
            let bg_handle = tokio::spawn(async move {
                for _ in 0..8 {
                    if !bg_running.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Some(curr) = bg_transport.active_path() {
                        if !curr.is_relayed {
                            break;
                        }
                    }
                    let _ = bg_transport
                        .send_punch_probes_only(
                            &bg_device_id,
                            punch_token,
                            peer_nat,
                            &bg_candidates,
                        )
                        .await;
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            });
            session.tasks.lock().push(bg_handle);
        }

        Ok(session)
    }

    /// Direct LAN IP connection mode without requiring any signaling or STUN server.
    /// Attempts an ephemeral forward-secret X25519 handshake (`ChannelKind::Handshake`) first so
    /// Direct-LAN sessions are forward-secret even with an empty password, falling back cleanly if
    /// connecting to a legacy pre-handshake peer.
    pub async fn connect_direct_lan(
        identity: &DeviceIdentity,
        local_device_id: &str,
        opts: DirectLanConnectOptions,
        seamless: Arc<SeamlessStateStore>,
        callbacks: SessionCallbacks,
    ) -> Result<Arc<Self>, ClientError> {
        callbacks.emit_ui(UiEvent::ConnectionStateChanged {
            state: SessionConnectionState::Authenticating,
            detail: format!("Direct LAN connect to {}", opts.host_addr),
        });

        let udp_socket = Arc::new(HybridSessionTransport::bind_dual_stack_any()?);
        let cipher = match perform_client_ephemeral_handshake(
            &udp_socket,
            opts.host_addr,
            opts.session_id,
            Some(&opts.password),
            opts.host_pubkey_x25519.as_ref(),
            Duration::from_millis(160),
        )
        .await
        {
            Ok((eph_cipher, _host_id_pk)) => Arc::new(eph_cipher),
            Err(NetError::Crypto(e)) => return Err(ClientError::Net(NetError::Crypto(e))),
            Err(other) => {
                // NO SILENT CRYPTO DOWNGRADE: an on-path attacker who drops `HostHello` must not be
                // able to force a static-ECDH or password-PSK session. Legacy peers without the
                // forward-secret handshake are only accepted behind an explicit opt-in.
                if std::env::var_os("PRISMADESK_ALLOW_INSECURE_LAN_FALLBACK").is_none() {
                    return Err(ClientError::Net(NetError::Crypto(format!(
                        "forward-secret LAN handshake failed ({other}); refusing insecure fallback \
                         (set PRISMADESK_ALLOW_INSECURE_LAN_FALLBACK=1 only for legacy pre-handshake peers)"
                    ))));
                }
                tracing::warn!(
                    error = %other,
                    "forward-secret LAN handshake failed; falling back to legacy key derivation (explicitly allowed)"
                );
                if let Some(host_pk) = opts.host_pubkey_x25519 {
                    Arc::new(SessionCipher::from_ecdh(
                        identity,
                        &host_pk,
                        opts.session_id,
                        true,
                    )?)
                } else {
                    let psk = Self::hash_password_proof(&opts.password, opts.session_id);
                    Arc::new(SessionCipher::from_shared_secret(
                        &psk,
                        opts.session_id,
                        true,
                    )?)
                }
            }
        };

        let transport = Arc::new(HybridSessionTransport::new(
            udp_socket,
            opts.session_id,
            local_device_id,
            cipher,
            0,
        ));
        transport.set_direct_peer(opts.host_addr, TransportTier::LanDirect);
        let active_path = transport
            .active_path()
            .ok_or(NetError::NoActiveTransportPath)?;

        Self::finalize_session(
            transport,
            opts.session_id,
            opts.host_device_id,
            local_device_id.to_string(),
            NatType::OpenInternet,
            active_path,
            opts.password,
            opts.view_mode,
            opts.capabilities,
            seamless,
            callbacks,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn from_established_transport(
        transport: Arc<HybridSessionTransport>,
        session_id: u64,
        target_device_id: String,
        local_device_id: String,
        local_nat: NatType,
        initial_path: ActivePathState,
        password: String,
        view_mode: SessionViewMode,
        capabilities: ClientCodecCapabilitiesSpec,
        seamless: Arc<SeamlessStateStore>,
        callbacks: SessionCallbacks,
    ) -> Result<Arc<Self>, ClientError> {
        Self::finalize_session(
            transport,
            session_id,
            target_device_id,
            local_device_id,
            local_nat,
            initial_path,
            password,
            view_mode,
            capabilities,
            seamless,
            callbacks,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn finalize_session(
        transport: Arc<HybridSessionTransport>,
        session_id: u64,
        target_device_id: String,
        local_device_id: String,
        local_nat: NatType,
        initial_path: ActivePathState,
        password: String,
        view_mode: SessionViewMode,
        capabilities: ClientCodecCapabilitiesSpec,
        seamless: Arc<SeamlessStateStore>,
        callbacks: SessionCallbacks,
    ) -> Result<Arc<Self>, ClientError> {
        let initial_stats = SessionStats {
            state: SessionConnectionState::Authenticating,
            session_id,
            target_device_id: target_device_id.clone(),
            active_tier: Some(initial_path.tier),
            is_relayed: initial_path.is_relayed,
            remote_endpoint: initial_path.remote_addr.to_string(),
            local_nat_type: local_nat,
            rtt_ms: initial_path.rtt_us as f64 / 1000.0,
            ..SessionStats::default()
        };

        let stats = Arc::new(RwLock::new(initial_stats));
        let topology = Arc::new(RwLock::new(None));
        let display_mapping = Arc::new(RwLock::new(None));
        let clipboard_policy = Arc::new(RwLock::new(ClipboardPolicy::Bidirectional));
        let pending_clipboard_pull = Arc::new(Mutex::new(None));
        let rejected_reverse_commands = Arc::new(AtomicU64::new(0));
        let rejected_clipboard_payloads = Arc::new(AtomicU64::new(0));
        let media_sync_clock = Arc::new(RwLock::new(None));
        let running = Arc::new(AtomicBool::new(true));
        let (tx_cmd, mut rx_cmd) = mpsc::unbounded_channel::<OutboundSessionCmd>();

        // Authenticate and advertise hardware decoder capabilities immediately
        let auth_msg = ControlMessage::Authenticate {
            device_id: local_device_id,
            password_proof_sha256: Self::hash_password_proof(&password, session_id),
            requested_mode: view_mode,
        };
        transport.send_control(&auth_msg).await?;
        transport
            .send_control(&ControlMessage::VideoFeedback(capabilities.into_feedback()))
            .await?;

        let demuxer = Arc::new(Mutex::new(MultiTrackVideoDemuxer::new()));

        // Outbound command sender task
        let tx_transport = Arc::clone(&transport);
        let tx_running = Arc::clone(&running);
        let outbound_task = tokio::spawn(async move {
            while tx_running.load(Ordering::Relaxed) {
                match rx_cmd.recv().await {
                    Some(OutboundSessionCmd::Control(msg)) => {
                        if let Err(err) = tx_transport.send_control(&msg).await {
                            warn!("outbound control send error: {err}");
                        }
                    }
                    Some(OutboundSessionCmd::Audio(pkt)) => {
                        if let Err(err) = tx_transport.send_audio(&pkt).await {
                            warn!("outbound reverse audio send error: {err}");
                        }
                    }
                    None => break,
                }
            }
        });

        // Inbound media/cursor/audio/control demux loop
        let rx_transport = Arc::clone(&transport);
        let rx_demuxer = Arc::clone(&demuxer);
        let rx_stats = Arc::clone(&stats);
        let rx_seamless = Arc::clone(&seamless);
        let rx_topology = Arc::clone(&topology);
        let rx_display_mapping = Arc::clone(&display_mapping);
        let rx_clip_policy = Arc::clone(&clipboard_policy);
        let rx_clip_pull = Arc::clone(&pending_clipboard_pull);
        let rx_rejected_rev = Arc::clone(&rejected_reverse_commands);
        let rx_rejected_clip = Arc::clone(&rejected_clipboard_payloads);
        let rx_sync_clock = Arc::clone(&media_sync_clock);
        let rx_callbacks = callbacks.clone();
        let rx_running = Arc::clone(&running);
        let rx_tx_cmd = tx_cmd.clone();

        let inbound_task = tokio::spawn(async move {
            let mut burst_count: u8 = 0;
            while rx_running.load(Ordering::Relaxed) {
                match rx_transport.recv_event().await {
                    Ok(InboundMediaEvent::VideoShard {
                        wire,
                        shard_header,
                        payload,
                    }) => {
                        let now_us = Self::now_us() as u32;
                        let result = {
                            let mut guard = rx_demuxer.lock();
                            guard.push_shard(wire.timestamp_us, now_us, shard_header, payload)
                        };
                        match result {
                            Ok(output) => {
                                for fb in output.feedback {
                                    let _ = rx_tx_cmd.send(OutboundSessionCmd::Control(
                                        ControlMessage::VideoFeedback(fb),
                                    ));
                                }
                                if let Some(video_cb) = &rx_callbacks.on_video_frame {
                                    for frame in &output.frames {
                                        video_cb(frame);
                                    }
                                }
                            }
                            Err(err) => {
                                debug!("video shard ignored: {err}");
                            }
                        }
                    }
                    Ok(InboundMediaEvent::Cursor(cursor)) => {
                        if let Some(cursor_cb) = &rx_callbacks.on_cursor {
                            cursor_cb(&cursor);
                        }
                    }
                    Ok(InboundMediaEvent::Audio(audio)) => {
                        if let Some(audio_cb) = &rx_callbacks.on_audio {
                            audio_cb(&audio);
                        }
                    }
                    Ok(InboundMediaEvent::PathPromoted(new_path)) => {
                        info!(
                            "Transport seamlessly updated to {:?} ({})",
                            new_path.tier, new_path.remote_addr
                        );
                        {
                            let mut st = rx_stats.write();
                            st.active_tier = Some(new_path.tier);
                            st.is_relayed = new_path.is_relayed;
                            st.remote_endpoint = new_path.remote_addr.to_string();
                            if new_path.rtt_us > 0 {
                                st.rtt_ms = new_path.rtt_us as f64 / 1000.0;
                            }
                        }
                        let _ = rx_tx_cmd.send(OutboundSessionCmd::Control(
                            ControlMessage::PromoteTransport {
                                new_tier: new_path.tier,
                                probe_token: 0,
                            },
                        ));
                        let snapshot = rx_stats.read().clone();
                        rx_callbacks.emit_ui(UiEvent::StatsUpdated { stats: snapshot });
                    }
                    Ok(InboundMediaEvent::Control(msg)) => {
                        Self::handle_inbound_control(
                            msg,
                            &rx_demuxer,
                            &rx_stats,
                            &rx_seamless,
                            &rx_topology,
                            &rx_display_mapping,
                            &rx_clip_policy,
                            &rx_clip_pull,
                            &rx_rejected_rev,
                            &rx_rejected_clip,
                            &rx_sync_clock,
                            &rx_callbacks,
                        );
                    }
                    Err(err) => {
                        if rx_running.load(Ordering::Relaxed) {
                            debug!("recv_event transient error: {err}");
                        }
                    }
                }
                burst_count = burst_count.wrapping_add(1);
                if burst_count >= 64 {
                    burst_count = 0;
                    tokio::task::yield_now().await;
                }
            }
        });

        // Periodic NACK/RFI timeout watcher, RTT ping, and HUD telemetry broadcaster
        let tick_demuxer = Arc::clone(&demuxer);
        let tick_stats = Arc::clone(&stats);
        let tick_rejected_rev = Arc::clone(&rejected_reverse_commands);
        let tick_callbacks = callbacks.clone();
        let tick_running = Arc::clone(&running);
        let tick_tx_cmd = tx_cmd.clone();

        let timer_task = tokio::spawn(async move {
            let mut nack_tick = interval(Duration::from_millis(10));
            let mut ping_tick = interval(Duration::from_secs(1));
            let mut hud_tick = interval(Duration::from_millis(500));

            while tick_running.load(Ordering::Relaxed) {
                tokio::select! {
                    _ = nack_tick.tick() => {
                        let fbs = tick_demuxer.lock().poll_timeouts(Instant::now());
                        for fb in fbs {
                            let _ = tick_tx_cmd.send(OutboundSessionCmd::Control(
                                ControlMessage::VideoFeedback(fb)
                            ));
                        }
                    }
                    _ = ping_tick.tick() => {
                        let _ = tick_tx_cmd.send(OutboundSessionCmd::Control(
                            ControlMessage::Ping {
                                client_send_us: Self::now_us(),
                            }
                        ));
                    }
                    _ = hud_tick.tick() => {
                        let vid = tick_demuxer.lock().telemetry_snapshot();
                        let snapshot = {
                            let mut st = tick_stats.write();
                            st.fps = vid.fps;
                            st.bitrate_mbps = vid.bitrate_mbps;
                            if let Some(c) = vid.last_codec {
                                st.active_codec = c;
                            }
                            if let Some(ch) = vid.last_chroma {
                                st.active_chroma = ch;
                            }
                            st.fec_recovered_frames = vid.fec_recovered_frames;
                            st.nacks_sent = vid.nacks_sent;
                            st.rfi_sent = vid.rfi_sent;
                            st.host_encode_ms = vid.last_host_encode_us as f32 / 1000.0;
                            st.network_transit_ms = vid.last_network_transit_us as f32 / 1000.0;
                            st.rejected_reverse_commands = tick_rejected_rev.load(Ordering::Relaxed);
                            st.clone()
                        };
                        tick_callbacks.emit_ui(UiEvent::StatsUpdated { stats: snapshot });
                    }
                }
            }
        });

        let session = Arc::new(Self {
            transport,
            demuxer,
            stats,
            seamless,
            topology,
            display_mapping,
            clipboard_policy,
            pending_clipboard_pull,
            rejected_reverse_commands,
            rejected_clipboard_payloads,
            media_sync_clock,
            callbacks,
            tx_cmd,
            running,
            tasks: Mutex::new(vec![outbound_task, inbound_task, timer_task]),
        });

        Ok(session)
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_inbound_control(
        msg: ControlMessage,
        demuxer: &Arc<Mutex<MultiTrackVideoDemuxer>>,
        stats: &Arc<RwLock<SessionStats>>,
        seamless: &Arc<SeamlessStateStore>,
        topology: &Arc<RwLock<Option<DisplayTopology>>>,
        display_mapping: &Arc<RwLock<Option<DisplayMappingReport>>>,
        clipboard_policy: &Arc<RwLock<ClipboardPolicy>>,
        pending_clipboard_pull: &Arc<Mutex<Option<PendingClipboardPull>>>,
        rejected_reverse_commands: &Arc<AtomicU64>,
        rejected_clipboard_payloads: &Arc<AtomicU64>,
        media_sync_clock: &Arc<RwLock<Option<(u64, u16, u32, u32)>>>,
        callbacks: &SessionCallbacks,
    ) {
        // STRICT ASYMMETRIC PROTOCOL FIREWALL:
        // Block any Client -> Host-only control command sent in reverse by a malicious/compromised Host!
        if !msg.is_host_to_client_allowed() {
            let count = rejected_reverse_commands.fetch_add(1, Ordering::Relaxed) + 1;
            stats.write().rejected_reverse_commands = count;
            warn!(
                rejected_reverse_commands = count,
                "SECURITY FIREWALL: rejected forbidden reverse Host -> Client command"
            );
            return;
        }

        match msg {
            ControlMessage::AuthResult {
                accepted,
                reason,
                host_gpu_name,
                topology: topo,
            } => {
                if accepted {
                    {
                        let mut st = stats.write();
                        st.state = SessionConnectionState::Connected;
                        st.host_gpu_name = host_gpu_name.clone();
                    }
                    callbacks.emit_ui(UiEvent::ConnectionStateChanged {
                        state: SessionConnectionState::Connected,
                        detail: format!("Authenticated on host GPU: {host_gpu_name}"),
                    });
                    if let Some(t) = topo {
                        *topology.write() = Some(t.clone());
                        callbacks.emit_ui(UiEvent::DisplayTopologyChanged { topology: t });
                    }
                } else {
                    stats.write().state = SessionConnectionState::Failed;
                    callbacks.emit_ui(UiEvent::ConnectionStateChanged {
                        state: SessionConnectionState::Failed,
                        detail: format!("Authentication rejected: {reason}"),
                    });
                }
            }
            ControlMessage::Pong { client_send_us, .. } => {
                let rtt_us = Self::now_us().saturating_sub(client_send_us);
                stats.write().rtt_ms = rtt_us as f64 / 1000.0;
            }
            ControlMessage::ConfigureVideoTrack(cfg) => {
                {
                    let mut st = stats.write();
                    st.active_codec = cfg.codec;
                    st.active_chroma = cfg.chroma;
                }
                let track_id = cfg.track_id;
                demuxer.lock().configure_track(cfg);
                callbacks.emit_ui(UiEvent::VideoTrackConfigured { track_id });
            }
            ControlMessage::RemoveVideoTrack { track_id } => {
                demuxer.lock().remove_track(track_id);
                callbacks.emit_ui(UiEvent::VideoTrackRemoved { track_id });
            }
            ControlMessage::DisplayTopologyChanged(topo) => {
                *topology.write() = Some(topo.clone());
                callbacks.emit_ui(UiEvent::DisplayTopologyChanged { topology: topo });
            }
            ControlMessage::DisplayMappingReport(report) => {
                // UDP control messages can be reordered: an older reconciliation must never
                // replace the display selection produced by a newer request.
                let is_newest = display_mapping
                    .read()
                    .as_ref()
                    .is_none_or(|current| report.request_id >= current.request_id);
                if is_newest {
                    *display_mapping.write() = Some(report.clone());
                    callbacks.emit_ui(UiEvent::DisplayMappingCompleted { report });
                }
            }
            ControlMessage::PrivacyModeStatus {
                active,
                curtain_monitors,
                physical_input_blocked,
                local_speakers_muted,
            } => {
                if let Some(ref mut topo) = *topology.write() {
                    topo.privacy_blank_screen = active;
                }
                callbacks.emit_ui(UiEvent::PrivacyModeChanged {
                    active,
                    curtain_monitors,
                    physical_input_blocked,
                    local_speakers_muted,
                });
            }
            ControlMessage::SeamlessEvent(ev) => {
                let notifications = seamless.apply_event(ev);
                for notification in notifications {
                    callbacks.emit_ui(UiEvent::Seamless { notification });
                }
            }
            ControlMessage::ClipboardOffer {
                sequence,
                formats,
                byte_len,
            } => {
                let policy = *clipboard_policy.read();
                if matches!(
                    policy,
                    ClipboardPolicy::Disabled | ClipboardPolicy::ClientToHostOnly
                ) || (byte_len as usize) > MAX_CLIPBOARD_PAYLOAD_BYTES
                {
                    return;
                }
                callbacks.emit_ui(UiEvent::ClipboardOffered {
                    sequence,
                    formats,
                    byte_len,
                });
            }
            ControlMessage::Clipboard(payload) => {
                let policy = *clipboard_policy.read();
                match policy {
                    ClipboardPolicy::Disabled | ClipboardPolicy::ClientToHostOnly => {
                        rejected_clipboard_payloads.fetch_add(1, Ordering::Relaxed);
                        warn!(
                            ?policy,
                            "SECURITY FIREWALL: dropped unsolicited Host -> Client clipboard payload"
                        );
                        return;
                    }
                    ClipboardPolicy::ExplicitPullFromHost => {
                        let mut permit_guard = pending_clipboard_pull.lock();
                        let valid_permit = match *permit_guard {
                            Some(permit)
                                if Instant::now() <= permit.expires_at
                                    && clipboard_matches_requested_format(
                                        &payload,
                                        permit.format,
                                    ) =>
                            {
                                true
                            }
                            _ => false,
                        };
                        if !valid_permit {
                            rejected_clipboard_payloads.fetch_add(1, Ordering::Relaxed);
                            warn!(
                                "SECURITY FIREWALL: dropped unsolicited Host -> Client clipboard without explicit pull permit"
                            );
                            return;
                        }
                        // One-shot permit consumed upon receipt!
                        *permit_guard = None;
                    }
                    ClipboardPolicy::Bidirectional => {}
                }

                let Some(clean_payload) = sanitize_clipboard_payload(payload) else {
                    rejected_clipboard_payloads.fetch_add(1, Ordering::Relaxed);
                    warn!(
                        "SECURITY FIREWALL: dropped oversized or path-traversal Host -> Client clipboard payload"
                    );
                    return;
                };
                callbacks.emit_ui(UiEvent::ClipboardReceived {
                    payload: clean_payload,
                });
            }
            ControlMessage::MediaSyncClock {
                host_monotonic_us,
                track_id,
                video_frame_id,
                audio_sequence,
            } => {
                *media_sync_clock.write() =
                    Some((host_monotonic_us, track_id, video_frame_id, audio_sequence));
            }
            _ => {}
        }
    }

    pub fn transport(&self) -> &Arc<HybridSessionTransport> {
        &self.transport
    }

    pub fn set_clipboard_policy(&self, policy: ClipboardPolicy) {
        *self.clipboard_policy.write() = policy;
        if policy != ClipboardPolicy::ExplicitPullFromHost {
            *self.pending_clipboard_pull.lock() = None;
        }
    }

    pub fn clipboard_policy(&self) -> ClipboardPolicy {
        *self.clipboard_policy.read()
    }

    /// Grants a one-shot explicit pull permit (`15s` window) and sends `ControlMessage::ClipboardRequest` to the Host.
    pub fn request_remote_clipboard(&self, format: ClipboardFormatKind) -> Result<(), ClientError> {
        let policy = *self.clipboard_policy.read();
        if matches!(
            policy,
            ClipboardPolicy::Disabled | ClipboardPolicy::ClientToHostOnly
        ) {
            return Err(ClientError::Config(
                "remote clipboard pull is disabled by current ClipboardPolicy".into(),
            ));
        }
        *self.pending_clipboard_pull.lock() = Some(PendingClipboardPull {
            format,
            expires_at: Instant::now() + EXPLICIT_CLIPBOARD_PULL_TTL,
        });
        self.send_control(ControlMessage::ClipboardRequest { format })
    }

    pub fn rejected_reverse_command_count(&self) -> u64 {
        self.rejected_reverse_commands.load(Ordering::Relaxed)
    }

    pub fn rejected_clipboard_count(&self) -> u64 {
        self.rejected_clipboard_payloads.load(Ordering::Relaxed)
    }

    pub fn latest_media_sync_clock(&self) -> Option<(u64, u16, u32, u32)> {
        *self.media_sync_clock.read()
    }

    pub fn send_control(&self, msg: ControlMessage) -> Result<(), ClientError> {
        if !self.running.load(Ordering::Relaxed) {
            return Err(ClientError::Disconnected);
        }
        self.tx_cmd
            .send(OutboundSessionCmd::Control(msg))
            .map_err(|_| ClientError::Disconnected)
    }

    pub fn send_input_event(&self, ev: InputEvent) -> Result<(), ClientError> {
        self.send_control(ControlMessage::InputBatch(vec![ev]))
    }

    pub fn send_input_batch(&self, events: Vec<InputEvent>) -> Result<(), ClientError> {
        if events.is_empty() {
            return Ok(());
        }
        self.send_control(ControlMessage::InputBatch(events))
    }

    pub fn send_virtual_display(&self, cmd: VirtualDisplayCommand) -> Result<(), ClientError> {
        self.send_control(ControlMessage::VirtualDisplay(cmd))
    }

    pub fn send_seamless_command(&self, cmd: SeamlessClientCommand) -> Result<(), ClientError> {
        self.send_control(ControlMessage::SeamlessCommand(cmd))
    }

    pub fn send_power_command(&self, cmd: HostPowerCommand) -> Result<(), ClientError> {
        self.send_control(ControlMessage::Power(cmd))
    }

    pub fn send_clipboard(&self, payload: ClipboardPayload) -> Result<(), ClientError> {
        if *self.clipboard_policy.read() == ClipboardPolicy::Disabled {
            return Err(ClientError::Config(
                "clipboard synchronization is disabled by ClipboardPolicy".into(),
            ));
        }
        let clean = sanitize_clipboard_payload(payload).ok_or_else(|| {
            ClientError::Config("clipboard payload exceeds 8 MiB or contains unsafe paths".into())
        })?;
        self.send_control(ControlMessage::Clipboard(clean))
    }

    pub fn send_audio_config(
        &self,
        enabled: bool,
        codec: AudioCodec,
        sample_rate_hz: u32,
        channels: u8,
    ) -> Result<(), ClientError> {
        self.send_control(ControlMessage::AudioConfig {
            enabled,
            codec,
            sample_rate_hz,
            channels,
        })
    }

    pub fn request_keyframe(&self, track_id: u16) -> Result<(), ClientError> {
        self.send_control(ControlMessage::VideoFeedback(
            VideoFeedback::RequestKeyframe { track_id },
        ))
    }

    pub fn switch_view_mode(&self, mode: SessionViewMode) -> Result<(), ClientError> {
        self.send_control(ControlMessage::SwitchViewMode(mode))
    }

    pub fn send_reverse_audio(&self, packet: AudioPacket) -> Result<(), ClientError> {
        if !self.running.load(Ordering::Relaxed) {
            return Err(ClientError::Disconnected);
        }
        self.tx_cmd
            .send(OutboundSessionCmd::Audio(packet))
            .map_err(|_| ClientError::Disconnected)
    }

    pub fn stats(&self) -> SessionStats {
        self.stats.read().clone()
    }

    pub fn topology(&self) -> Option<DisplayTopology> {
        self.topology.read().clone()
    }

    pub fn display_mapping_report(&self) -> Option<DisplayMappingReport> {
        self.display_mapping.read().clone()
    }

    pub fn supports_display_reconciliation(&self) -> bool {
        self.stats
            .read()
            .host_gpu_name
            .ends_with(prismadesk_proto::DISPLAY_RECONCILE_CAPABILITY_SUFFIX)
    }

    pub fn track_config(&self, track_id: u16) -> Option<prismadesk_proto::VideoTrackConfig> {
        self.demuxer.lock().track_config(track_id)
    }

    pub fn active_track_ids(&self) -> Vec<u16> {
        self.demuxer.lock().active_track_ids()
    }

    pub fn seamless_store(&self) -> &Arc<SeamlessStateStore> {
        &self.seamless
    }

    pub fn disconnect(&self) {
        self.running.store(false, Ordering::SeqCst);
        let mut tasks = self.tasks.lock();
        for handle in tasks.drain(..) {
            handle.abort();
        }
        self.stats.write().state = SessionConnectionState::Disconnected;
        self.callbacks.emit_ui(UiEvent::ConnectionStateChanged {
            state: SessionConnectionState::Disconnected,
            detail: "Session closed".to_string(),
        });
    }
}

impl Drop for ClientSession {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        for handle in self.tasks.get_mut().drain(..) {
            handle.abort();
        }
    }
}
