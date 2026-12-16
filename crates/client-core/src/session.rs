//! Controller-side session engine: connection setup, transport promotion, media demuxing, and
//! the asymmetric control-message firewall.
//!
//! [`ClientSession`] is the controller half of a PrismaDesk session. It is created by
//! [`ClientSession::connect_via_cluster`] (signaling, NAT probing, hole punching with relay
//! hot-standby), [`ClientSession::connect_direct_lan`] (LAN with a forward-secret X25519
//! handshake and no signaling server), or [`ClientSession::from_established_transport`] when
//! the caller already owns a connected transport. All three funnel into `finalize_session`,
//! which sends `Authenticate` and the client codec capabilities, then spawns three background
//! tasks: an outbound command writer, an inbound demux loop, and a timer task for NACK/RFI
//! polling, RTT pings, and HUD statistics.
//!
//! # Connection state machine
//!
//! Cluster connections emit `ConnectionStateChanged` for `ProbingNat`, `Signaling`, and
//! `HolePunching`; once a transport path is installed the session starts in `Authenticating`
//! and moves to `Connected` or `Failed` when `AuthResult` arrives. Direct LAN connections emit
//! `Authenticating` immediately and then follow the same `AuthResult` transition. `disconnect`
//! sets `Disconnected`. An authentication rejection marks the session `Failed` but does not
//! tear down the transport or the background tasks.
//!
//! # Control-message filtering
//!
//! The connection is end-to-end encrypted (X25519 + HKDF-SHA256 + ChaCha20-Poly1305 with the
//! `WireHeader` as AAD), so the control channel is authenticated but still treated as
//! untrusted. Every inbound control message passes through the fail-closed allow-list
//! `ControlMessage::is_host_to_client_allowed`; reverse Client -> Host commands are counted in
//! `rejected_reverse_commands`. The complementary guard,
//! `ControlMessage::requires_authenticated_session`, is enforced by the host before it executes
//! client commands. Inbound host clipboard traffic is additionally filtered by the session's
//! `ClipboardPolicy`, and clipboard payloads are sanitized and capped at
//! [`MAX_CLIPBOARD_PAYLOAD_BYTES`] in both directions.
//!
//! # Ordering and concurrency
//!
//! Outbound commands and reverse audio are queued on an unbounded FIFO channel and written by
//! the outbound task; `send_control` returns once the command is queued, not once it is sent.
//! The inbound task processes transport events one at a time in receive order, yields after 64
//! events so bursts cannot starve other tasks, and invokes user callbacks synchronously.
//! Shared state uses `parking_lot` locks; callbacks must be `Send + Sync` and should not block.
//!
//! This module is platform-independent; host-specific behavior lives behind the wire protocol
//! and in the host crates.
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
///
/// Enforced by `sanitize_clipboard_payload` for text, HTML, and PNG payloads and for the
/// cumulative relative-path metadata of file-drop offers; `ClipboardOffer` messages whose
/// advertised `byte_len` exceeds this value are dropped.
pub const MAX_CLIPBOARD_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;
/// Lifetime of the one-shot permit granted by `request_remote_clipboard` (`15 s`).
const EXPLICIT_CLIPBOARD_PULL_TTL: Duration = Duration::from_secs(15);

/// Errors returned by session setup and outbound command calls.
#[derive(Debug, Error)]
pub enum ClientError {
    /// Transport, crypto, or hole-punch error from `prismadesk-net`.
    #[error("network error: {0}")]
    Net(#[from] NetError),
    /// Local socket or address I/O failure.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Invalid configuration, address-resolution failure, or an operation disallowed by policy.
    #[error("configuration error: {0}")]
    Config(String),
    /// Signaling server failure, timeout, or rejection.
    #[error("signaling error: {0}")]
    Signaling(String),
    /// The signaling server reported the target host as not registered.
    #[error("target host is offline: {target_device_id}")]
    PeerOffline {
        /// Device identifier of the offline target host.
        target_device_id: String,
        /// Last-seen Unix timestamp in seconds, if known.
        last_seen_unix_secs: Option<u64>,
        /// Device IDs of wake-buddy nodes registered for the target.
        registered_wake_buddies: Vec<String>,
    },
    /// The session is stopped or its outbound command channel is closed.
    #[error("session is disconnected")]
    Disconnected,
}

/// High-level lifecycle state of a [`ClientSession`], serialized in `snake_case`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionConnectionState {
    /// No active session, or the session was closed with `disconnect`.
    Disconnected,
    /// Probing NAT type and local/reflexive candidates before signaling.
    ProbingNat,
    /// Connecting to and registering with the signaling server.
    Signaling,
    /// Racing P2P hole-punch paths against the relay hot-standby.
    HolePunching,
    /// A transport path is installed and `Authenticate` has been sent; awaiting `AuthResult`.
    Authenticating,
    /// The host accepted authentication.
    Connected,
    /// The host rejected authentication.
    Failed,
}

/// Live glass-to-glass telemetry snapshot for the client HUD and FFI polling.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionStats {
    /// Current session lifecycle state.
    pub state: SessionConnectionState,
    /// Session identifier assigned by signaling or chosen locally for direct LAN.
    pub session_id: u64,
    /// Device identifier of the host.
    pub target_device_id: String,
    /// Transport tier of the active path, if a path is installed.
    pub active_tier: Option<TransportTier>,
    /// Whether the active path traverses a relay.
    pub is_relayed: bool,
    /// Textual socket address of the active remote endpoint.
    pub remote_endpoint: String,
    /// Locally detected NAT type (defaults to `PortRestrictedCone` when no probe ran).
    pub local_nat_type: NatType,
    /// Round-trip time to the host in milliseconds, from the active path or `Pong` replies.
    pub rtt_ms: f64,
    /// Incoming video frame rate in frames per second reported by the demuxer telemetry.
    pub fps: f32,
    /// Incoming video bitrate in megabits per second reported by the demuxer telemetry.
    pub bitrate_mbps: f32,
    /// Video codec of the most recently configured or received track.
    pub active_codec: VideoCodec,
    /// Chroma format of the most recently configured or received track.
    pub active_chroma: ChromaFormat,
    /// Cumulative frames recovered by FEC parity.
    pub fec_recovered_frames: u64,
    /// Cumulative selective NACK feedback counter reported by the demuxer.
    pub nacks_sent: u64,
    /// Cumulative reference-frame invalidation feedback counter reported by the demuxer.
    pub rfi_sent: u64,
    /// Host GPU name from `AuthResult`; may end with
    /// `prismadesk_proto::DISPLAY_RECONCILE_CAPABILITY_SUFFIX`.
    pub host_gpu_name: String,
    /// Last host encode duration in milliseconds.
    pub host_encode_ms: f32,
    /// Last measured network transit time in milliseconds.
    pub network_transit_ms: f32,
    /// Number of inbound control messages rejected by the asymmetric firewall.
    #[serde(default)]
    pub rejected_reverse_commands: u64,
}

impl Default for SessionStats {
    /// Returns the disconnected baseline snapshot (`Hevc` / `Yuv444Native` defaults).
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
///
/// Sent to the host as `VideoFeedback::ClientCodecCapabilities` immediately after
/// `Authenticate` so the host can choose a codec, chroma layout, and refresh rate the client
/// can decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientCodecCapabilitiesSpec {
    /// Whether the client can hardware-decode HEVC 4:4:4.
    pub supports_hevc_444_hw: bool,
    /// Whether the client can hardware-decode AV1 4:4:4.
    pub supports_av1_444_hw: bool,
    /// Whether the client can reconstruct Dual-NV12 4:4:4 in a GPU shader.
    pub supports_dual_nv12_shader: bool,
    /// Whether the client can display HDR10.
    pub supports_hdr10: bool,
    /// Maximum display refresh rate in hertz the client supports.
    pub max_refresh_hz: u16,
}

impl Default for ClientCodecCapabilitiesSpec {
    /// Returns the permissive default capability set (all features enabled, `120` Hz).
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
    /// Converts these capabilities into the `VideoFeedback::ClientCodecCapabilities` message.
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

/// Options for [`ClientSession::connect_via_cluster`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectOptions {
    /// Device identifier of the target host to reach through signaling.
    pub target_device_id: String,
    /// Access password used to derive the authentication proof and, for legacy direct-LAN
    /// fallback, the pre-shared key.
    pub password: String,
    /// Requested session view mode passed in `Authenticate`.
    pub view_mode: SessionViewMode,
    /// Decoder capabilities advertised right after authentication.
    #[serde(default)]
    pub capabilities: ClientCodecCapabilitiesSpec,
    /// When `true`, requests a relay hot-standby path from signaling even if direct P2P may
    /// succeed. `NatType::UdpBlocked` forces this on regardless of the option.
    #[serde(default = "default_true")]
    pub prefer_relay_standby: bool,
}

/// Serde default for `ConnectOptions::prefer_relay_standby`, which defaults to `true`.
fn default_true() -> bool {
    true
}

/// Options for [`ClientSession::connect_direct_lan`], which needs no signaling or STUN server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectLanConnectOptions {
    /// Host UDP address on the direct LAN link.
    pub host_addr: SocketAddr,
    /// Device ID reported by the host; stored as the target device ID in session stats.
    pub host_device_id: String,
    /// Optional 32-byte X25519 host public key.
    ///
    /// When present, the ephemeral handshake verifies the host against this key and it is also
    /// the static ECDH peer if the legacy fallback is explicitly enabled. When absent, the
    /// legacy fallback derives a pre-shared key from `password` and `session_id` instead.
    #[serde(default)]
    pub host_pubkey_x25519: Option<[u8; 32]>,
    /// Session identifier; must be non-zero for the ephemeral handshake. Defaults to a random
    /// non-zero `u64`.
    #[serde(default = "default_lan_session_id")]
    pub session_id: u64,
    /// Access password used for the `Authenticate` proof and legacy key derivation.
    pub password: String,
    /// Requested session view mode passed in `Authenticate`.
    pub view_mode: SessionViewMode,
    /// Decoder capabilities advertised right after authentication.
    #[serde(default)]
    pub capabilities: ClientCodecCapabilitiesSpec,
}

/// Returns a random non-zero session id for direct LAN connections (`0` is rejected by the
/// ephemeral handshake).
fn default_lan_session_id() -> u64 {
    rand::random::<u64>().max(1)
}

/// Diagnostic snapshot returned by `probe_cluster_nat`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NatDiagnosticReport {
    /// Detected NAT type, or `PortRestrictedCone` when STUN was unavailable.
    pub nat_type: NatType,
    /// `true` when at least one candidate has tier `TransportTier::Ipv6Direct`.
    pub has_global_ipv6: bool,
    /// Gathered local-interface and STUN reflexive candidates.
    pub candidates: Vec<EndpointCandidate>,
}

/// Structured UI events emitted to the desktop UI or Flutter.
///
/// In Rust callers receive these through `SessionCallbacks::on_ui_event`; the FFI layer
/// serializes them as JSON with an internal `type` tag in `snake_case`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UiEvent {
    /// A connection state transition with a human-readable diagnostic detail.
    ConnectionStateChanged {
        /// New session lifecycle state.
        state: SessionConnectionState,
        /// Human-readable description of the transition.
        detail: String,
    },
    /// A session telemetry snapshot for the HUD.
    StatsUpdated {
        /// Current statistics snapshot.
        stats: SessionStats,
    },
    /// The host display topology was supplied by `AuthResult` or replaced by the host.
    DisplayTopologyChanged {
        /// New display topology.
        topology: DisplayTopology,
    },
    /// The host configured (or reconfigured) a video track.
    VideoTrackConfigured {
        /// Track identifier that now has a configuration.
        track_id: u16,
    },
    /// The host removed a video track.
    VideoTrackRemoved {
        /// Track identifier that was removed.
        track_id: u16,
    },
    /// A display-mapping reconciliation report was accepted as the newest one.
    DisplayMappingCompleted {
        /// Per-display reconciliation outcomes.
        report: DisplayMappingReport,
    },
    /// Host privacy-mode status changed.
    PrivacyModeChanged {
        /// Whether privacy mode is active on the host.
        active: bool,
        /// Number of monitors covered by the privacy curtain.
        curtain_monitors: u32,
        /// Whether local physical input is blocked on the host.
        physical_input_blocked: bool,
        /// Whether the host's local speakers are muted.
        local_speakers_muted: bool,
    },
    /// A Seamless RemoteApp window-tree or app-catalog notification.
    Seamless {
        /// Structured window or catalog notification.
        notification: SeamlessUiNotification,
    },
    /// Remote power-on orchestration progress.
    WakeProgress {
        /// Latest wake stage event.
        progress: WakeProgressEvent,
    },
    /// The host offered clipboard contents that the client policy allows pulling.
    ClipboardOffered {
        /// Host clipboard sequence number.
        sequence: u64,
        /// Formats available for the offer.
        formats: Vec<ClipboardFormatKind>,
        /// Advertised payload size in bytes.
        byte_len: u64,
    },
    /// A sanitized host clipboard payload was accepted by policy.
    ClipboardReceived {
        /// Sanitized clipboard payload.
        payload: ClipboardPayload,
    },
    /// Signaling reported that the target host is offline.
    PeerOffline {
        /// Device identifier of the offline target host.
        target_device_id: String,
        /// Last-seen Unix timestamp in seconds, if known.
        last_seen_unix_secs: Option<u64>,
        /// Device IDs of wake-buddy nodes registered for the target.
        registered_wake_buddies: Vec<String>,
    },
    /// Structured error for display in the UI.
    Error {
        /// Machine-readable error code.
        code: String,
        /// Human-readable error message.
        message: String,
    },
}

/// Callback invoked synchronously on the inbound task for each assembled video frame.
pub type VideoFrameSink = Arc<dyn Fn(&AssembledVideoFrame) + Send + Sync>;
/// Callback invoked synchronously on the inbound task for each cursor fast-path update.
pub type CursorSink = Arc<dyn Fn(&CursorFastUpdate) + Send + Sync>;
/// Callback invoked synchronously on the inbound task for each audio packet.
pub type AudioSink = Arc<dyn Fn(&AudioPacket) + Send + Sync>;
/// Callback invoked for each structured UI event.
pub type UiEventSink = Arc<dyn Fn(UiEvent) + Send + Sync>;

/// Optional callbacks invoked from session background tasks.
///
/// Callbacks run synchronously on the inbound task or timer task, so they must not block for
/// long periods. Cloning the struct shares the same `Arc` sinks.
#[derive(Clone, Default)]
pub struct SessionCallbacks {
    /// Called for each fully assembled (including FEC-recovered) video frame.
    pub on_video_frame: Option<VideoFrameSink>,
    /// Called for each cursor fast-path update.
    pub on_cursor: Option<CursorSink>,
    /// Called for each inbound audio packet.
    pub on_audio: Option<AudioSink>,
    /// Called for each UI event emitted by the session.
    pub on_ui_event: Option<UiEventSink>,
}

impl SessionCallbacks {
    /// Delivers `ev` to the UI callback if one is registered; otherwise does nothing.
    pub fn emit_ui(&self, ev: UiEvent) {
        if let Some(cb) = &self.on_ui_event {
            cb(ev);
        }
    }
}

/// Sanitizes a `DroppedFileMeta::relative_path` received from a remote host.
///
/// Leading and trailing whitespace is trimmed. Input is rejected when it is empty, starts with
/// `/` or `\`, contains `:`, contains an ASCII control character (`< 0x20`, including NUL),
/// contains a `..` component, or has a component whose name before the first `.` is a Windows
/// reserved device name (`CON`, `PRN`, `AUX`, `NUL`, `COM1`-`COM9`, `LPT1`-`LPT9`, matched
/// case-insensitively). Empty and `.` segments are dropped, and accepted segments are rejoined
/// with `/`. Returns `None` when the path is rejected or no segments remain.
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

/// Validates clipboard payload size limits and sanitizes file-drop relative paths.
///
/// `PlainText`, `Html`, and `ImagePng` payloads are accepted when their byte length is at most
/// [`MAX_CLIPBOARD_PAYLOAD_BYTES`]. A `FileDropOffer` is rejected when it lists more than
/// `4096` files, when a non-empty list loses every entry during path sanitization, or when the
/// cumulative sanitized relative-path bytes exceed the limit; invalid individual entries are
/// dropped from the returned offer.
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

/// Returns `true` when `payload` satisfies an explicit pull request for `format`.
///
/// File-drop offers never match a format-specific pull request.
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

/// One-shot permission for a single Host -> Client clipboard push requested by the operator.
#[derive(Clone, Copy)]
struct PendingClipboardPull {
    /// Format requested from the host; the reply must match it.
    format: ClipboardFormatKind,
    /// Deadline after which the permit no longer accepts a payload.
    expires_at: Instant,
}

/// Work item queued for the session's outbound writer task.
///
/// Sent through an unbounded FIFO channel so callers never block; the outbound task preserves
/// submission order across control messages and reverse audio packets.
enum OutboundSessionCmd {
    /// Control-channel message to send to the host.
    Control(ControlMessage),
    /// Audio packet to send on the reverse (Client -> Host) audio path.
    Audio(AudioPacket),
}

/// Active PrismaDesk controller session.
///
/// Owns the connected [`HybridSessionTransport`], the multi-track FEC video demuxer, session
/// telemetry, the Seamless window store, clipboard policy state, and the background tasks
/// created by `finalize_session`. Outbound commands are queued and delivered asynchronously;
/// inbound events are processed in order and filtered by
/// `ControlMessage::is_host_to_client_allowed` and the clipboard policy before any state
/// changes or UI events are emitted.
///
/// The session is shared as an `Arc`; all interior state uses thread-safe locks or atomics.
/// Dropping it or calling [`ClientSession::disconnect`] stops the background tasks.
pub struct ClientSession {
    /// Transport shared with the outbound and inbound tasks.
    transport: Arc<HybridSessionTransport>,
    /// Multi-track video demuxer guarded by a mutex shared by inbound and timer tasks.
    demuxer: Arc<Mutex<MultiTrackVideoDemuxer>>,
    /// Telemetry snapshot updated by the inbound, timer, and control paths.
    stats: Arc<RwLock<SessionStats>>,
    /// Seamless RemoteApp window-tree and app-catalog store.
    seamless: Arc<SeamlessStateStore>,
    /// Most recently received host display topology.
    topology: Arc<RwLock<Option<DisplayTopology>>>,
    /// Most recently accepted display-mapping reconciliation report.
    display_mapping: Arc<RwLock<Option<DisplayMappingReport>>>,
    /// Policy governing Host <-> Client clipboard traffic.
    clipboard_policy: Arc<RwLock<ClipboardPolicy>>,
    /// One-shot permit for `ClipboardPolicy::ExplicitPullFromHost` replies.
    pending_clipboard_pull: Arc<Mutex<Option<PendingClipboardPull>>>,
    /// Count of reverse control messages rejected by the asymmetric firewall.
    rejected_reverse_commands: Arc<AtomicU64>,
    /// Count of Host -> Client clipboard payloads rejected by policy or sanitization.
    rejected_clipboard_payloads: Arc<AtomicU64>,
    /// Latest host A/V clock anchor as
    /// `(host_monotonic_us, track_id, video_frame_id, audio_sequence)`.
    media_sync_clock: Arc<RwLock<Option<(u64, u16, u32, u32)>>>,
    /// User callbacks invoked from session tasks.
    callbacks: SessionCallbacks,
    /// Queue drained by the outbound writer task.
    tx_cmd: mpsc::UnboundedSender<OutboundSessionCmd>,
    /// Gate checked by background tasks; cleared by `disconnect` and `Drop`.
    running: Arc<AtomicBool>,
    /// Handles of background tasks, aborted by `disconnect` and `Drop`.
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl ClientSession {
    /// Returns the current wall-clock time in microseconds since the Unix epoch.
    ///
    /// Used as the `client_send_us` timestamp for RTT pings, as the local arrival timestamp
    /// passed to the demuxer, and for `Pong` RTT measurement. Returns `0` if the clock is before
    /// the epoch.
    fn now_us() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros() as u64
    }

    /// Derives the 32-byte authentication proof for `Authenticate`.
    ///
    /// Computes `SHA-256(password || session_id_be_bytes)` with the session ID encoded
    /// big-endian. The same derivation is used as the legacy direct-LAN pre-shared key when the
    /// forward-secret handshake fallback is explicitly enabled.
    pub fn hash_password_proof(password: &str, session_id: u64) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(password.as_bytes());
        hasher.update(session_id.to_be_bytes());
        hasher.finalize().into()
    }

    /// Resolves a socket address literal or DNS `host:port` name to one address.
    ///
    /// Returns the parsed literal when possible, otherwise the first address produced by
    /// `lookup_host`.
    ///
    /// # Errors
    /// Returns [`ClientError::Config`] when DNS resolution fails or yields no addresses.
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

    /// Measures one relay node's RTT as the faster of a TCP-443 connect and a UDP STUN probe.
    ///
    /// The TCP probe only establishes and immediately drops a TCP connection to `tls443_endpoint`
    /// (no TLS handshake is performed); the UDP probe sends a STUN `BindingRequest` to
    /// `udp_endpoint` and accepts only a `BindingResponse` with the matching transaction id.
    /// Each probe is bounded by `probe_timeout` and yields `Duration::MAX` on timeout, resolution
    /// failure, or invalid reply.
    async fn measure_single_relay_rtt(node: &RelayNodeConfig, probe_timeout: Duration) -> Duration {
        // TCP probe measures connect latency only; it does not perform a TLS handshake.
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

        // UDP probe pairs a random STUN transaction id with the relay's BindingResponse.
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

        // Both probes run concurrently; the faster successful measurement wins.
        let (tcp_rtt, udp_rtt) = tokio::join!(tcp_fut, udp_fut);
        tcp_rtt.min(udp_rtt)
    }

    /// Probes all configured `RelayNodeConfig` endpoints concurrently and ranks them by RTT.
    ///
    /// Unreachable nodes report `Duration::MAX` and therefore sort last; ties preserve the input
    /// configuration order. A single node is probed without spawning a task.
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
        // Sort by RTT, then by original index so ties (including unreachable nodes) keep config
        // order.
        results.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
        results
            .into_iter()
            .map(|(_, node, rtt)| (node, rtt))
            .collect()
    }

    /// Selects the fastest relay node by probing RTT.
    ///
    /// Returns `None` only when `relay_nodes` is empty; a single unreachable node is still
    /// returned with `Duration::MAX`.
    pub async fn select_fastest_relay_node(
        relay_nodes: &[RelayNodeConfig],
        probe_timeout: Duration,
    ) -> Option<(RelayNodeConfig, Duration)> {
        Self::rank_relay_nodes_by_rtt(relay_nodes, probe_timeout)
            .await
            .into_iter()
            .next()
    }

    /// Runs dual-port STUN NAT-type, IPv6, and NAT-PMP reflexive candidate discovery.
    ///
    /// Uses one freshly bound dual-stack UDP socket. When both `stun_primary` and `stun_secondary`
    /// are configured and resolve, probes them with a `900 ms` timeout; otherwise it falls back to
    /// `NatType::PortRestrictedCone` with local interface candidates. `has_global_ipv6` is `true`
    /// when any candidate has tier `TransportTier::Ipv6Direct`.
    ///
    /// # Errors
    /// Returns an error if the socket cannot be bound or addressed, or if the STUN probe fails.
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

        // STUN is unavailable or unconfigured; fall back to conservative local-interface
        // candidates.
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

    /// Connects to a host through the PrismaDesk cluster (signaling + P2P punch + relay standby).
    ///
    /// The lifecycle is:
    /// 1. Bind a dual-stack UDP socket, probe dual-port STUN for NAT type and candidates (in
    ///    parallel with RTT ranking of `relay_nodes` when more than one is configured).
    /// 2. Open a TCP signaling connection, register as `DeviceRole::ControllerClient`, send
    ///    `ConnectRequest`, and await `PunchCoordinate` or `PeerOffline`.
    /// 3. Derive directional session keys via X25519 ECDH and race P2P hole punching against the
    ///    UDP/TCP-443 relay hot-standby (`6` rounds, `80 ms` apart), then start the session through
    ///    `finalize_session`.
    /// 4. When the winning path is a UDP relay, keep probing peer candidates in a background task
    ///    (up to 8 rounds, `500 ms` apart) so the transport can promote itself to direct P2P.
    ///
    /// Signaling requires `cluster_access_key` unless `PRISMADESK_ALLOW_UNKEYED_SIGNALING` is set.
    /// Relay nodes are probed with a `150 ms` per-node timeout; if signaling omitted the relay
    /// ticket's `relay_tls_addr`, the first resolvable TLS-443 endpoint from the ranking fills it.
    /// Signaling steps are bounded: `5 s` to connect, `5 s` for `RegisterAck`, `6 s` for
    /// `PunchCoordinate`.
    ///
    /// # Errors
    /// Returns [`ClientError::Config`] when `signaling_endpoint` is empty,
    /// [`ClientError::Signaling`] for connect/register/coordinate failures or rejections,
    /// [`ClientError::PeerOffline`] when signaling reports the target offline (also emitting
    /// [`UiEvent::PeerOffline`]), and [`ClientError::Net`] for transport, crypto, or path errors.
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

        // STUN is optional: fall back to local-interface candidates when endpoints are missing or
        // unresolvable.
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

        // Rank relay nodes concurrently with NAT probing; a single node skips the RTT probe.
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

        // Bound every signaling wait so a dead server fails the connect promptly.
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

        // UDP-blocked clients cannot use direct UDP punching, so force relay standby on.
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

        // Derive directional client/host ChaCha20-Poly1305 keys from the X25519 exchange.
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

        // Race P2P punch paths against any relay ticket and take the first installed path.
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

    /// Connects directly to a host on the LAN without signaling or STUN.
    ///
    /// Emits `Authenticating`, binds a dual-stack UDP socket, and first attempts the ephemeral
    /// forward-secret X25519 handshake (`ChannelKind::Handshake`, `160 ms` timeout) so direct-LAN
    /// sessions are forward-secret even with an empty password. The handshake receives `password`
    /// and the optional expected host public key.
    ///
    /// A crypto handshake failure is always fatal. Other handshake failures (for example a legacy
    /// pre-handshake host) are also fatal unless `PRISMADESK_ALLOW_INSECURE_LAN_FALLBACK` is set;
    /// in that explicit opt-in case the session falls back to static ECDH with
    /// `host_pubkey_x25519`, or to a pre-shared key derived by `hash_password_proof` when no host
    /// key is configured.
    ///
    /// # Errors
    /// Returns [`ClientError::Net`] when the handshake fails or is refused, and propagates errors
    /// from transport setup and `finalize_session`.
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
        // Try the ephemeral forward-secret handshake first; fail closed unless the legacy fallback
        // environment variable is explicitly set.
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

    /// Starts a session on a transport that is already connected.
    ///
    /// Used by embedders and integration tests that own the [`HybridSessionTransport`] setup;
    /// this method delegates directly to `finalize_session`, which sends `Authenticate` and
    /// capabilities, spawns the background tasks, and starts in
    /// `SessionConnectionState::Authenticating`.
    ///
    /// # Errors
    /// Propagates outbound send errors from the initial `Authenticate` or capability message.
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

    /// Sends the authentication handshake and starts the session tasks on an installed transport.
    ///
    /// Immediately sends `ControlMessage::Authenticate` with the derived password proof and
    /// `VideoFeedback::ClientCodecCapabilities` directly on `transport` before any background task
    /// is spawned, so those two messages precede every queued command. `initial_path` seeds the
    /// initial transport tier, relay flag, remote endpoint, and RTT in `SessionStats`, and the
    /// state starts as `Authenticating` until `AuthResult` is handled.
    ///
    /// Starts three tasks:
    /// - outbound writer draining `tx_cmd` in FIFO order,
    /// - inbound demux loop processing video shards, cursor, audio, path promotions, and control
    ///   messages sequentially (yielding every 64 events),
    /// - timer task polling NACK/RFI timeouts every `10 ms`, sending a `Ping` every `1 s`, and
    ///   refreshing HUD telemetry every `500 ms`.
    ///
    /// `running` gates all three tasks; `disconnect` and `Drop` clear it and abort the handles.
    ///
    /// # Errors
    /// Returns an error if the initial `Authenticate` or capability message cannot be sent.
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
        // Seed stats from the installed path; state stays Authenticating until AuthResult.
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

        // Authenticate and advertise hardware decoder capabilities immediately, directly on the
        // transport so they are the first control messages ahead of any queued outbound command.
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

        // Outbound writer: serializes queued control messages and reverse audio onto the transport
        // in FIFO order; send failures are logged and do not stop the session.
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

        // Inbound loop: processes events one at a time in receive order. Video shards are demuxed
        // under the demuxer lock and resulting feedback is queued before frame callbacks run.
        // Yielding every 64 events keeps media bursts from starving the timer task.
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

        // Timer task: polls demuxer timeouts every 10 ms (emitting NACK/RFI feedback), sends a
        // Ping every 1 s for RTT sampling, and refreshes telemetry every 500 ms for the HUD.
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

    /// Applies one inbound host control message to session state and emits UI events.
    ///
    /// The first gate is the fail-closed allow-list `ControlMessage::is_host_to_client_allowed`.
    /// Messages outside the allow-list (Client -> Host commands sent in reverse by a host)
    /// increment `rejected_reverse_commands` atomically and in cached stats, log a warning, and
    /// are dropped without side effects.
    ///
    /// Accepted messages are handled as follows:
    /// - `AuthResult`: acceptance moves the session to `Connected`, records `host_gpu_name` (which
    ///   may carry the display-reconciliation capability suffix), and publishes the optional
    ///   topology; rejection moves it to `Failed`. The transport and tasks keep running either
    ///   way.
    /// - `Pong`: updates `rtt_ms` from the echoed `client_send_us` using the local clock
    ///   (saturating).
    /// - `ConfigureVideoTrack` / `RemoveVideoTrack`: updates stats and the demuxer, then emits the
    ///   corresponding UI event.
    /// - `DisplayTopologyChanged` / `PrivacyModeStatus`: updates cached topology (privacy also
    ///   flips `privacy_blank_screen` when a topology is cached) and emits the UI event.
    /// - `DisplayMappingReport`: applies and emits only when `request_id` is at least the stored
    ///   one, guarding against UDP reordering.
    /// - `SeamlessEvent`: applies through `SeamlessStateStore` and emits one `UiEvent::Seamless`
    ///   per resulting notification.
    /// - `ClipboardOffer`: dropped silently when policy is `Disabled` or `ClientToHostOnly`, or
    ///   when `byte_len` exceeds [`MAX_CLIPBOARD_PAYLOAD_BYTES`].
    /// - `Clipboard(payload)`: enforces `ClipboardPolicy`. `Disabled` and `ClientToHostOnly`
    ///   reject; `ExplicitPullFromHost` requires an unexpired pending pull whose format matches
    ///   the payload and consumes that one-shot permit; `Bidirectional` accepts. Rejections
    ///   increment `rejected_clipboard_payloads` with a warning. Accepted payloads are then
    ///   sanitized with `sanitize_clipboard_payload` (failure also increments the counter) before
    ///   emitting `UiEvent::ClipboardReceived`.
    /// - `MediaSyncClock`: stores the latest A/V anchor tuple.
    ///
    /// Other allow-listed messages (`Ping`, `PromoteTransport`, etc.) require no client-side
    /// action and are ignored here.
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
        // Strict asymmetric protocol firewall: fail-closed allow-list of Host -> Client messages.
        // A malicious or compromised host must not trigger client-side actions by sending
        // Client -> Host commands such as InputBatch, Power, VirtualDisplay, or ClipboardRequest
        // in reverse.
        if !msg.is_host_to_client_allowed() {
            let count = rejected_reverse_commands.fetch_add(1, Ordering::Relaxed) + 1;
            // Mirror the atomic counter into cached stats so HUD/FFI snapshots observe it.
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
                // Offers are advisory: hide them when policy forbids host pulls or the advertised
                // size is over the cap (not counted as rejected payloads).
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
                        // Consume the one-shot permit on receipt, before sanitization: even a
                        // payload
                        // rejected below uses the permit, so each pull yields at most one reply.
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

    /// Returns the underlying transport shared with the session background tasks.
    pub fn transport(&self) -> &Arc<HybridSessionTransport> {
        &self.transport
    }

    /// Replaces the clipboard policy.
    ///
    /// Leaving `ExplicitPullFromHost` clears any pending explicit-pull permit so a stale request
    /// cannot be satisfied later; switching to it keeps any permit already installed.
    pub fn set_clipboard_policy(&self, policy: ClipboardPolicy) {
        *self.clipboard_policy.write() = policy;
        if policy != ClipboardPolicy::ExplicitPullFromHost {
            // Revoke any outstanding one-shot permit when explicit-pull mode is left.
            *self.pending_clipboard_pull.lock() = None;
        }
    }

    /// Returns the current clipboard policy.
    pub fn clipboard_policy(&self) -> ClipboardPolicy {
        *self.clipboard_policy.read()
    }

    /// Grants a one-shot explicit pull permit and asks the host for clipboard contents.
    ///
    /// The permit records `format` and expires after `15 s` (`EXPLICIT_CLIPBOARD_PULL_TTL`); it is
    /// installed before `ControlMessage::ClipboardRequest` is enqueued and replaces any earlier
    /// permit.
    ///
    /// # Errors
    /// Returns [`ClientError::Config`] when policy forbids host-to-client pulls (`Disabled` or
    /// `ClientToHostOnly`), or [`ClientError::Disconnected`] when the session is not running.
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
        // Install the permit before enqueueing the request so a fast reply cannot race it.
        *self.pending_clipboard_pull.lock() = Some(PendingClipboardPull {
            format,
            expires_at: Instant::now() + EXPLICIT_CLIPBOARD_PULL_TTL,
        });
        self.send_control(ControlMessage::ClipboardRequest { format })
    }

    /// Returns the number of inbound control messages rejected by the asymmetric firewall.
    pub fn rejected_reverse_command_count(&self) -> u64 {
        self.rejected_reverse_commands.load(Ordering::Relaxed)
    }

    /// Returns the number of inbound Host -> Client `Clipboard` payloads rejected by policy or
    /// sanitization.
    pub fn rejected_clipboard_count(&self) -> u64 {
        self.rejected_clipboard_payloads.load(Ordering::Relaxed)
    }

    /// Returns the latest host A/V clock anchor as
    /// `(host_monotonic_us, track_id, video_frame_id, audio_sequence)`.
    pub fn latest_media_sync_clock(&self) -> Option<(u64, u16, u32, u32)> {
        *self.media_sync_clock.read()
    }

    /// Queues a control message for asynchronous delivery to the host.
    ///
    /// The message is ordered behind earlier control messages and audio packets on the same
    /// channel and sent later by the outbound task.
    ///
    /// # Errors
    /// Returns [`ClientError::Disconnected`] when the session has been stopped or the outbound
    /// task has exited.
    pub fn send_control(&self, msg: ControlMessage) -> Result<(), ClientError> {
        if !self.running.load(Ordering::Relaxed) {
            return Err(ClientError::Disconnected);
        }
        self.tx_cmd
            .send(OutboundSessionCmd::Control(msg))
            .map_err(|_| ClientError::Disconnected)
    }

    /// Queues a single input event as an `InputBatch`.
    pub fn send_input_event(&self, ev: InputEvent) -> Result<(), ClientError> {
        self.send_control(ControlMessage::InputBatch(vec![ev]))
    }

    /// Queues a batch of input events; an empty batch is a no-op returning `Ok(())`.
    pub fn send_input_batch(&self, events: Vec<InputEvent>) -> Result<(), ClientError> {
        if events.is_empty() {
            return Ok(());
        }
        self.send_control(ControlMessage::InputBatch(events))
    }

    /// Queues a `VirtualDisplayCommand` for the host.
    pub fn send_virtual_display(&self, cmd: VirtualDisplayCommand) -> Result<(), ClientError> {
        self.send_control(ControlMessage::VirtualDisplay(cmd))
    }

    /// Queues a `SeamlessClientCommand` for the host.
    pub fn send_seamless_command(&self, cmd: SeamlessClientCommand) -> Result<(), ClientError> {
        self.send_control(ControlMessage::SeamlessCommand(cmd))
    }

    /// Queues a host power or session command.
    pub fn send_power_command(&self, cmd: HostPowerCommand) -> Result<(), ClientError> {
        self.send_control(ControlMessage::Power(cmd))
    }

    /// Sanitizes and queues a clipboard payload for the host.
    ///
    /// # Errors
    /// Returns [`ClientError::Config`] when policy is `Disabled` or when
    /// `sanitize_clipboard_payload` rejects the payload (oversized or unsafe file-drop paths).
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

    /// Queues an audio configuration (enable flag, codec, sample rate in hertz, channels).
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

    /// Requests an immediate keyframe for `track_id` via `VideoFeedback::RequestKeyframe`.
    pub fn request_keyframe(&self, track_id: u16) -> Result<(), ClientError> {
        self.send_control(ControlMessage::VideoFeedback(
            VideoFeedback::RequestKeyframe { track_id },
        ))
    }

    /// Queues a session view-mode switch request.
    pub fn switch_view_mode(&self, mode: SessionViewMode) -> Result<(), ClientError> {
        self.send_control(ControlMessage::SwitchViewMode(mode))
    }

    /// Queues a reverse-audio packet for asynchronous delivery to the host.
    ///
    /// # Errors
    /// Returns [`ClientError::Disconnected`] when the session has been stopped or the outbound
    /// task has exited.
    pub fn send_reverse_audio(&self, packet: AudioPacket) -> Result<(), ClientError> {
        if !self.running.load(Ordering::Relaxed) {
            return Err(ClientError::Disconnected);
        }
        self.tx_cmd
            .send(OutboundSessionCmd::Audio(packet))
            .map_err(|_| ClientError::Disconnected)
    }

    /// Returns a cloned snapshot of the current session statistics.
    pub fn stats(&self) -> SessionStats {
        self.stats.read().clone()
    }

    /// Returns the most recently received host display topology, if any.
    pub fn topology(&self) -> Option<DisplayTopology> {
        self.topology.read().clone()
    }

    /// Returns the most recently accepted display-mapping reconciliation report, if any.
    pub fn display_mapping_report(&self) -> Option<DisplayMappingReport> {
        self.display_mapping.read().clone()
    }

    /// Returns `true` when the host advertised display reconciliation in `AuthResult`.
    ///
    /// The capability is encoded as a suffix on `host_gpu_name` and detected with
    /// `prismadesk_proto::DISPLAY_RECONCILE_CAPABILITY_SUFFIX`.
    pub fn supports_display_reconciliation(&self) -> bool {
        self.stats
            .read()
            .host_gpu_name
            .ends_with(prismadesk_proto::DISPLAY_RECONCILE_CAPABILITY_SUFFIX)
    }

    /// Returns the demuxer's configured `VideoTrackConfig` for `track_id`, if present.
    pub fn track_config(&self, track_id: u16) -> Option<prismadesk_proto::VideoTrackConfig> {
        self.demuxer.lock().track_config(track_id)
    }

    /// Returns the IDs of all video tracks currently known to the demuxer.
    pub fn active_track_ids(&self) -> Vec<u16> {
        self.demuxer.lock().active_track_ids()
    }

    /// Returns the shared Seamless RemoteApp state store.
    pub fn seamless_store(&self) -> &Arc<SeamlessStateStore> {
        &self.seamless
    }

    /// Stops the session and notifies the UI that the connection closed.
    ///
    /// Clears `running`, aborts every stored task handle, sets `stats.state` to `Disconnected`,
    /// and emits `UiEvent::ConnectionStateChanged`. Task cancellation is asynchronous
    /// (`JoinHandle::abort`); this method does not wait for tasks to finish. Calling it more
    /// than once is harmless and re-emits the disconnected event.
    pub fn disconnect(&self) {
        self.running.store(false, Ordering::SeqCst);
        let mut tasks = self.tasks.lock();
        // Abort rather than wait: a wedged transport must not keep tasks alive; aborts take
        // effect at the task's next await point.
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

/// Stops the session's background tasks without touching statistics or emitting UI events.
///
/// Fallback cleanup when `disconnect` was not called explicitly.
impl Drop for ClientSession {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        for handle in self.tasks.get_mut().drain(..) {
            handle.abort();
        }
    }
}
