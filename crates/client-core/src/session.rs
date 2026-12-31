//! Controller-side session engine: connection setup, transport promotion, media demuxing, and
//! the asymmetric control-message firewall.
//!
//! [`ClientSession`] is the controller half of a PrismaDesk session. It is created by
//! [`ClientSession::connect_via_cluster`] (signaling, NAT probing, hole punching with relay
//! hot-standby), [`ClientSession::connect_direct_lan`] (LAN with a forward-secret X25519
//! handshake and no signaling server), or [`ClientSession::from_established_transport`] when
//! the caller already owns a connected transport. All three funnel into `finalize_session`,
//! which sends `Authenticate` and the client codec capabilities, then spawns three background
//! tasks (an outbound command writer, an inbound demux loop, and a timer task for NACK/RFI
//! polling, RTT pings, and HUD statistics) plus a lightweight idle-timeout watchdog.
//!
//! # Connection state machine
//!
//! Cluster connections emit `ConnectionStateChanged` for `ProbingNat`, `Signaling`, and
//! `HolePunching`; once a transport path is installed the session starts in `Authenticating`
//! and moves to `Connected` or `Failed` when `AuthResult` arrives. Direct LAN connections emit
//! `Authenticating` immediately and then follow the same `AuthResult` transition. `disconnect`
//! sets `Disconnected`. An authentication rejection or host termination marks the session
//! `Failed`, stops the transport and background tasks, and rejects further outbound sends while
//! keeping the last stats snapshot as read-only recovery information.
//!
//! Once authentication succeeds, the session arms an inbound idle watchdog (default
//! [`DEFAULT_IDLE_TIMEOUT`], configurable with `set_idle_timeout` and floored at
//! [`MIN_IDLE_TIMEOUT`]). Every successfully decoded `InboundMediaEvent` counts as liveness,
//! including media, control messages (the host answers the controller 1 s `Ping` with `Pong`),
//! and path promotions. If the host stays silent past the timeout, the watchdog declares the
//! connection lost exactly once: it marks the session `Failed`, emits a single
//! `ConnectionStateChanged` plus a final `StatsUpdated`, stops the background tasks, drops the
//! transport (clearing unacknowledged reliable-control state), and locks out further sends.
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
//! The unbounded queue is a known limitation: a slow transport can accumulate queued sends
//! without backpressure, and bounding it would need an explicit overflow policy that never
//! silently drops control messages. The inbound task processes transport events one at a time
//! in receive order, yields after 64
//! events so bursts cannot starve other tasks, and invokes user callbacks synchronously.
//! Shared state uses `parking_lot` locks; callbacks must be `Send + Sync` and should not block.
//!
//! This module is platform-independent; host-specific behavior lives behind the wire protocol
//! and in the host crates.
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::{Mutex, RwLock};
use prismadesk_net::{
    ActivePathState, ControlAdmission, DeviceIdentity, HybridSessionTransport, InboundMediaEvent,
    NetError, SessionCipher, constant_time_eq, decode_stun_datagram,
    discover_local_interface_candidates, encode_stun_datagram, perform_client_ephemeral_handshake,
    probe_nat_and_reflexive_candidates, read_maybe_encrypted_signaling_frame, send_udp_dual_stack,
    write_signaling_frame_auto,
};
use prismadesk_proto::{
    AudioCodec, AudioPacket, Chroma420Caps, ChromaFormat, ClipboardFormatKind, ClipboardPayload,
    ClipboardPolicy, ControlMessage, CursorFastUpdate, DeviceRole, DisplayMappingReport,
    DisplayTopology, DroppedFileMeta, EndpointCandidate, HostPowerCommand, InputEvent, NatType,
    RelayNodeConfig, SeamlessClientCommand, ServerClusterConfig, SessionViewMode, SignalingMessage,
    StunProbeMessage, TransportTier, VideoCodec, VideoFeedback, VirtualDisplayCommand,
    decode_privacy_curtain_coverage,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::net::{TcpStream, lookup_host};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{MissedTickBehavior, interval, timeout};
use tracing::{debug, info, warn};

use crate::seamless_state::{SeamlessStateStore, SeamlessUiNotification};
use crate::video_pipeline::{
    AssembledVideoFrame, MultiTrackVideoDemuxer, TrackConfigurationUpdate,
};
use crate::wake_client::WakeProgressEvent;

/// Headroom reserved inside the transport's `MAX_FRAGMENTED_MESSAGE_BYTES` limit for protocol
/// framing (bincode enum/string prefixes, `ReliableControlHeader` and fragment headers).
const CLIPBOARD_PROTOCOL_OVERHEAD_BYTES: usize = 1024;
/// Hard maximum size for a clipboard payload accepted by the client.
///
/// This is the transport's fragmented-message limit (8 MiB) minus 1 KiB of protocol headroom, so
/// a maximum-size clipboard payload still fits a single reliable `ControlMessage::Clipboard`
/// (bincode envelope + `ReliableControlHeader`) without being rejected by `send_control`.
///
/// Enforced by `sanitize_clipboard_payload` for text, HTML, and PNG payloads and for the
/// cumulative relative-path metadata of file-drop offers; `ClipboardOffer` messages whose
/// advertised `byte_len` exceeds this value are dropped.
pub const MAX_CLIPBOARD_PAYLOAD_BYTES: usize =
    prismadesk_net::MAX_FRAGMENTED_MESSAGE_BYTES - CLIPBOARD_PROTOCOL_OVERHEAD_BYTES;
/// Lifetime of the one-shot permit granted by `request_remote_clipboard` (`15 s`).
const EXPLICIT_CLIPBOARD_PULL_TTL: Duration = Duration::from_secs(15);

/// Default idle timeout before a connected session is declared lost (`10 s`).
///
/// Once a session reaches [`SessionConnectionState::Connected`], the controller expects at
/// least one successfully decoded inbound event (media, control including `Pong`, or a path
/// promotion) within this window. The host answers the controller 1 s `Ping` with `Pong`, so a
/// healthy but otherwise static remote desktop keeps the session alive.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(10);

/// Lower bound for [`ClientSession::set_idle_timeout`] (`2 s`).
///
/// Shorter values are clamped up to this floor so a brief scheduling pause or a couple of lost
/// datagrams cannot tear down a live session.
pub const MIN_IDLE_TIMEOUT: Duration = Duration::from_secs(2);

/// Clamps an idle-timeout request to at least [`MIN_IDLE_TIMEOUT`].
fn clamp_idle_timeout(timeout: Duration) -> Duration {
    timeout.max(MIN_IDLE_TIMEOUT)
}

/// Returns whether the host explicitly supports `ClientCodecCapabilitiesV2`.
///
/// Delegates to `prismadesk_proto::host_supports_client_codec_caps_v2`, which matches the shared
/// [`CLIENT_CODEC_CAPS_V2_MARKER`](prismadesk_proto::CLIENT_CODEC_CAPS_V2_MARKER) token exactly;
/// older hosts without it never receive the extended bincode variant and negotiate only the legacy
/// `ClientCodecCapabilities` message.
fn host_supports_420_v2(host_gpu_name: &str) -> bool {
    prismadesk_proto::host_supports_client_codec_caps_v2(host_gpu_name)
}

/// Returns whether a session with the given liveness and connection state may send outbound
/// control, input, clipboard, or reverse-audio messages.
fn outbound_sends_allowed(running: bool, state: SessionConnectionState) -> bool {
    running && state == SessionConnectionState::Connected
}

/// Returns whether `host_gpu_name` advertises display reconciliation as a capability token.
///
/// Delegates to `prismadesk_proto::host_supports_display_reconciliation`, which derives the
/// `DisplayReconcileV1` token from `prismadesk_proto::DISPLAY_RECONCILE_CAPABILITY_SUFFIX` and
/// matches it in any position among `;`- or whitespace-separated tokens.
fn host_supports_display_reconciliation(host_gpu_name: &str) -> bool {
    prismadesk_proto::host_supports_display_reconciliation(host_gpu_name)
}

/// Registers the three session tasks and aborts all of them if a terminal transition already
/// won the race with registration. Returns whether the caller must finish terminal cleanup.
fn register_session_tasks(
    tasks: &Mutex<Vec<JoinHandle<()>>>,
    running: &AtomicBool,
    state: SessionConnectionState,
    handles: [JoinHandle<()>; 3],
) -> bool {
    let mut registered = tasks.lock();
    registered.extend(handles);
    if running.load(Ordering::SeqCst) && state != SessionConnectionState::Failed {
        return false;
    }
    for handle in registered.drain(..) {
        handle.abort();
    }
    true
}

/// Pure inbound-liveness tracker used by the controller idle-timeout watchdog.
///
/// The watch stays unarmed until the host accepts authentication (`AuthResult { accepted: true }`),
/// then declares the connection lost exactly once when no successfully decoded inbound event has
/// arrived for longer than the configured timeout. Callers supply `now`, so timeout behavior is
/// deterministic and unit-testable without a tokio timer.
#[derive(Debug, Clone)]
struct IdleWatch {
    /// Whether the session has reached `Connected` and is being monitored.
    armed: bool,
    /// Timestamp of the most recent successfully decoded inbound event (or connection time).
    last_inbound: Instant,
    /// Latched after the first timeout report so expiration is one-shot.
    expired: bool,
}

impl IdleWatch {
    /// Creates an unarmed watch anchored at `now`.
    fn new(now: Instant) -> Self {
        Self {
            armed: false,
            last_inbound: now,
            expired: false,
        }
    }

    /// Arms monitoring when the host accepts authentication.
    fn mark_connected(&mut self, now: Instant) {
        if !self.expired {
            self.armed = true;
            self.last_inbound = now;
        }
    }

    /// Records a successfully decoded inbound event.
    fn on_inbound(&mut self, now: Instant) {
        if self.armed && !self.expired {
            self.last_inbound = now;
        }
    }

    /// Stops monitoring without reporting a timeout (explicit close or auth rejection).
    fn disarm(&mut self) {
        self.armed = false;
    }

    /// Returns `true` exactly once when the clamped `timeout` has elapsed with no inbound activity.
    fn poll_timeout(&mut self, now: Instant, timeout: Duration) -> bool {
        if !self.armed || self.expired {
            return false;
        }
        if now.saturating_duration_since(self.last_inbound) >= clamp_idle_timeout(timeout) {
            self.expired = true;
            return true;
        }
        false
    }
}

/// Polls the inbound idle watch and tears the session down exactly once on timeout.
async fn watch_inbound_idle(
    session: Weak<ClientSession>,
    running: Arc<AtomicBool>,
    idle_watch: Arc<Mutex<IdleWatch>>,
    idle_timeout: Arc<RwLock<Duration>>,
) {
    let mut tick = interval(Duration::from_millis(50));
    loop {
        tick.tick().await;
        if !running.load(Ordering::Relaxed) {
            break;
        }
        let Some(session) = session.upgrade() else {
            break;
        };
        let timeout = clamp_idle_timeout(*idle_timeout.read());
        let expired = idle_watch.lock().poll_timeout(Instant::now(), timeout);
        if expired {
            session.handle_connection_lost(timeout);
            break;
        }
        // Release the strong reference before waiting for the next tick so a dropped session
        // can be reclaimed immediately.
        drop(session);
    }
}

/// Verifies an optional TOFU pin against the host key reported by signaling and returns the
/// observed key to record on the session.
///
/// Returns [`ClientError::HostKeyMismatch`] in constant time when a pin is supplied and differs;
/// the comparison never embeds either key in the error.
fn verify_signaled_host_pubkey(
    expected_host_pubkey: Option<&[u8; 32]>,
    peer_pubkey: &[u8; 32],
) -> Result<[u8; 32], ClientError> {
    if let Some(expected) = expected_host_pubkey
        && !constant_time_eq(expected, peer_pubkey)
    {
        return Err(ClientError::HostKeyMismatch);
    }
    Ok(*peer_pubkey)
}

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
    /// The signaling-supplied host public key did not match the caller's TOFU-pinned
    /// `expected_host_pubkey`. The connection is aborted before deriving session keys or sending
    /// `Authenticate`; the error never embeds either key.
    #[error("host identity public key does not match the pinned fingerprint")]
    HostKeyMismatch,
    /// The session is stopped, its outbound command channel is closed, or its connection was
    /// lost (for example after the inbound idle timeout expired).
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
    /// The session failed: the host rejected authentication, terminated an authenticated
    /// session (for example after a capture or encoder failure), or an established connection
    /// was declared lost after the inbound idle timeout expired.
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
    /// Host GPU name from `AuthResult`; may carry the display-reconcile
    /// capability suffix and additional host capability markers.
    pub host_gpu_name: String,
    /// Last host encode duration in milliseconds.
    pub host_encode_ms: f32,
    /// Last measured network transit time in milliseconds.
    pub network_transit_ms: f32,
    /// Number of inbound control messages rejected by the asymmetric firewall.
    #[serde(default)]
    pub rejected_reverse_commands: u64,
    /// Failure detail published in the same stats write that moves `state` to `Failed`:
    /// `Authentication rejected: ...` during the handshake, or
    /// `Host terminated the session: ...` after authentication.
    #[serde(default)]
    pub last_failure_detail: Option<String>,
    /// Audio packets dropped because their non-zero capture generation was stale.
    #[serde(default)]
    pub audio_generation_dropped_packets: u64,
    /// Advances between non-zero audio capture generations in this connection.
    #[serde(default)]
    pub audio_generation_switches: u64,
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
            last_failure_detail: None,
            audio_generation_dropped_packets: 0,
            audio_generation_switches: 0,
        }
    }
}

/// Decoder capabilities advertised by the client after session authentication is accepted.
///
/// Every accepted session sends legacy `VideoFeedback::ClientCodecCapabilities` first. When the
/// accepted `AuthResult` carries the exact
/// [`CLIENT_CODEC_CAPS_V2_MARKER`](prismadesk_proto::CLIENT_CODEC_CAPS_V2_MARKER) token,
/// `ClientCodecCapabilitiesV2` follows it, regardless of H.264 4:2:0 support. Rejected
/// authentication sends no capabilities.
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
    /// Per-codec 4:2:0 decode capability; `None` when the client did not probe it. In that case
    /// V2 feedback infers H.264 as supported and mirrors the native HEVC/AV1 4:4:4 bits.
    #[serde(default)]
    pub supports_420: Option<Chroma420Caps>,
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
            supports_420: None,
        }
    }
}

impl ClientCodecCapabilitiesSpec {
    /// Converts these capabilities into the legacy `VideoFeedback::ClientCodecCapabilities`
    /// message.
    pub fn into_feedback(self) -> VideoFeedback {
        VideoFeedback::ClientCodecCapabilities {
            supports_hevc_444_hw: self.supports_hevc_444_hw,
            supports_av1_444_hw: self.supports_av1_444_hw,
            supports_dual_nv12_shader: self.supports_dual_nv12_shader,
            supports_hdr10: self.supports_hdr10,
            max_refresh_hz: self.max_refresh_hz,
        }
    }

    /// Converts these capabilities into V2 after legacy capabilities, preserving explicit 4:2:0
    /// probe results. `None` retains legacy inference: H.264 is always available, while HEVC/AV1
    /// follow their native 4:4:4 capability bits (both false leaves the conservative H.264 baseline).
    fn into_v2_feedback(self) -> VideoFeedback {
        let supports_420 = self.supports_420.unwrap_or(Chroma420Caps {
            h264: true,
            hevc: self.supports_hevc_444_hw,
            av1: self.supports_av1_444_hw,
        });
        VideoFeedback::ClientCodecCapabilitiesV2 {
            supports_hevc_444_hw: self.supports_hevc_444_hw,
            supports_av1_444_hw: self.supports_av1_444_hw,
            supports_dual_nv12_shader: self.supports_dual_nv12_shader,
            supports_hdr10: self.supports_hdr10,
            max_refresh_hz: self.max_refresh_hz,
            supports_420,
        }
    }

    /// Converts explicit 4:2:0 probe results into the extended capability message.
    ///
    /// Callers must only send the returned message after legacy capabilities and an accepted
    /// `AuthResult` whose `host_gpu_name` contains the exact V2 token. Older hosts only receive
    /// legacy capabilities and never encounter the unknown bincode variant.
    pub fn into_extended_feedback(self) -> Option<VideoFeedback> {
        self.supports_420.map(|_| self.into_v2_feedback())
    }
}

/// Builds the ordered capability sequence for an authentication result.
///
/// Accepted authentication always sends legacy first. An exact host V2 token appends V2 for both
/// H.264-capable and incapable clients; rejected authentication sends nothing.
fn capability_feedback_sequence_after_auth(
    accepted: bool,
    host_gpu_name: &str,
    capabilities: ClientCodecCapabilitiesSpec,
) -> Vec<VideoFeedback> {
    if !accepted {
        return Vec::new();
    }
    let mut sequence = vec![capabilities.into_feedback()];
    if host_supports_420_v2(host_gpu_name) {
        sequence.push(capabilities.into_v2_feedback());
    }
    sequence
}

/// Options for [`ClientSession::connect_via_cluster`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectOptions {
    /// Device identifier of the target host to reach through signaling.
    pub target_device_id: String,
    /// Access password used to derive the `Authenticate` proof inside the encrypted channel. It
    /// is never mixed into any handshake key schedule.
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
    /// Optional TOFU-pinned 32-byte X25519 host public key for the target device (a previously
    /// observed or out-of-band verified fingerprint).
    ///
    /// When `Some`, [`ClientSession::connect_via_cluster`] compares it in constant time against
    /// the `PunchCoordinate.peer_pubkey` supplied by signaling before constructing the session
    /// cipher, opening a transport, or sending `Authenticate`; a mismatch fails with
    /// [`ClientError::HostKeyMismatch`]. When `None`, the signaling-supplied key is trusted
    /// (legacy behavior) and the caller can record the observed key for future pinning.
    #[serde(default)]
    pub expected_host_pubkey: Option<[u8; 32]>,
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
    /// Access password used for the `Authenticate` proof inside the encrypted channel. It is
    /// never mixed into the ephemeral handshake key derivation; only the explicitly enabled
    /// legacy fallback without `host_pubkey_x25519` derives a pre-shared key from it.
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
        /// Whether the viewer must discard the track's decoder slot and any pending frame
        /// because the configuration is incompatible with media decoded before it arrived
        /// (`Restarted`), relying on the new lifecycle's keyframe recovery instead.
        #[serde(default)]
        reset_decoder: bool,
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
        /// Local monotonic receive time, never serialized onto the wire or FFI event stream.
        #[serde(skip)]
        received_at: Option<Instant>,
        /// Whether privacy mode is active on the host.
        active: bool,
        /// Number of monitors covered by the privacy curtain.
        curtain_monitors: u32,
        /// Whether local physical input is blocked on the host.
        physical_input_blocked: bool,
        /// Whether the host's local speakers are muted.
        local_speakers_muted: bool,
        /// Physical monitors the host attempted to cover; zero for legacy reports.
        #[serde(default)]
        physical_monitors: u32,
        /// Whether the host supplied verified component-level accounting.
        #[serde(default)]
        detailed: bool,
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
    /// Host completed or rejected a `ControlMessage::PasteText` request.
    PasteCompleted {
        /// Request identifier echoed from `ControlMessage::PasteText`.
        request_id: u64,
        /// Outcome reported by the host.
        status: prismadesk_proto::PasteTextStatus,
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

#[derive(Default)]
struct AudioGenerationFilter {
    current: Option<u32>,
}

/// Applies the per-connection audio generation fence before any consumer callback or PTS accounting.
fn accept_audio_generation(
    filter: &mut AudioGenerationFilter,
    stats: &mut SessionStats,
    generation: u32,
) -> bool {
    // Legacy senders always use zero and retain their existing PTS-only behavior.
    if generation == 0 {
        return true;
    }
    match filter.current {
        Some(current) if generation < current => {
            stats.audio_generation_dropped_packets =
                stats.audio_generation_dropped_packets.saturating_add(1);
            false
        }
        Some(current) if generation == current => true,
        Some(_) => {
            filter.current = Some(generation);
            stats.audio_generation_switches = stats.audio_generation_switches.saturating_add(1);
            true
        }
        None => {
            filter.current = Some(generation);
            true
        }
    }
}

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
///
/// Known limitation: the queue is unbounded. A slow transport plus a burst of outbound sends
/// can grow memory without backpressure. Bounding it requires an explicit overflow policy for
/// control messages (they must never be silently dropped), which is not implemented here.
enum OutboundSessionCmd {
    /// Control-channel message to send to the host.
    Control(ControlMessage),
    /// Ordered control messages that must remain adjacent despite competing producers.
    ControlBatch(Vec<ControlMessage>),
    /// The desktop needs a local send boundary, not a request identifier on the wire.
    TrackedVirtualDisplay(VirtualDisplayCommand, Arc<OnceLock<Instant>>),
    /// Audio packet to send on the reverse (Client -> Host) audio path.
    Audio(AudioPacket),
}

/// Recovery retry cadence for the outbound writer's persistent keyframe-request state.
const KEYFRAME_RECOVERY_RETRY_INTERVAL: Duration = Duration::from_millis(100);
/// Maximum number of tracks one recovery round may touch.
///
/// A round handles at most this many pending tracks (at most twice as many transport admission
/// awaits), then returns to the outbound `select!` so queued ordinary commands get another
/// chance to be consumed before the next round.
const KEYFRAME_RECOVERY_MAX_TRACKS_PER_ROUND: usize = 2;

/// Per-track recovery lifecycle and formal binding state.
///
/// A track seen only through media shards (no `ConfigureVideoTrack` yet) uses the implicit
/// generation `0` without an entry here. A compatible configuration binds that lifecycle and
/// emits `VideoTrackConfigured` once; removing the track invalidates the lifecycle so late
/// decoder callbacks cannot register recovery until the id is reconfigured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrackRecoveryLifecycle {
    /// The current lifecycle is formally bound; `generation` changes on stream restart or id
    /// reuse after removal.
    Bound { generation: u64 },
    /// The track was removed; its lifecycle is invalid until a new configuration revives the id.
    Removed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingKeyframeRecovery {
    request_id: u64,
    /// Track lifecycle generation captured when this request was queued.
    generation: u64,
    damaged_frame_id: u32,
    last_good_frame_id: u32,
    invalidate_admitted: bool,
    keyframe_admitted: bool,
}

struct KeyframeRecoveryState {
    next_request_id: u64,
    next_generation: u64,
    /// Per-track lifecycle state; absent tracks use implicit generation 0 and are unbound.
    lifecycles: BTreeMap<u16, TrackRecoveryLifecycle>,
    by_track: BTreeMap<u16, PendingKeyframeRecovery>,
    /// Last track served by a recovery round; the next round resumes after this id.
    round_robin_cursor: Option<u16>,
    /// Immediate wake-up signal so newly queued recovery requests bypass the 100 ms retry timer.
    notify: Arc<tokio::sync::Notify>,
}

impl Default for KeyframeRecoveryState {
    fn default() -> Self {
        Self {
            next_request_id: 0,
            next_generation: 0,
            lifecycles: BTreeMap::new(),
            by_track: BTreeMap::new(),
            round_robin_cursor: None,
            notify: Arc::new(tokio::sync::Notify::new()),
        }
    }
}

impl KeyframeRecoveryState {
    /// Returns a cloned handle to the immediate recovery wake-up notifier.
    fn notifier(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.notify)
    }

    /// Allocates a fresh, non-zero lifecycle generation.
    fn allocate_generation(&mut self) -> u64 {
        self.next_generation = self.next_generation.wrapping_add(1);
        if self.next_generation == 0 {
            self.next_generation = 1;
        }
        self.next_generation
    }

    /// Returns the live lifecycle generation for `track_id`, or `None` when the track was
    /// removed and has not been reconfigured yet.
    fn live_generation(&self, track_id: u16) -> Option<u64> {
        match self.lifecycles.get(&track_id) {
            None => Some(0),
            Some(TrackRecoveryLifecycle::Bound { generation }) => Some(*generation),
            Some(TrackRecoveryLifecycle::Removed) => None,
        }
    }

    /// Starts a new lifecycle generation for `track_id`, invalidating pending recovery from the
    /// previous lifecycle and optionally queueing a fresh pair for the new generation.
    fn begin_lifecycle(&mut self, track_id: u16, recovery: Option<(u32, u32)>) -> u64 {
        let generation = self.allocate_generation();
        self.lifecycles
            .insert(track_id, TrackRecoveryLifecycle::Bound { generation });
        self.by_track.remove(&track_id);
        if let Some((damaged_frame_id, last_good_frame_id)) = recovery {
            self.insert_recovery(track_id, generation, damaged_frame_id, last_good_frame_id);
        }
        generation
    }

    /// Records a compatible takeover in the current lifecycle, returning `true` only for the
    /// first binding of that lifecycle. Exact duplicate announcements after binding return
    /// `false` and keep the generation unchanged.
    fn bind_first_compatible_takeover(&mut self, track_id: u16) -> bool {
        match self.lifecycles.get(&track_id).copied() {
            None => {
                // Media-first track: bind implicit generation 0 while preserving any recovery
                // progress queued before the configuration arrived.
                self.lifecycles
                    .insert(track_id, TrackRecoveryLifecycle::Bound { generation: 0 });
                true
            }
            Some(TrackRecoveryLifecycle::Bound { .. }) => false,
            Some(TrackRecoveryLifecycle::Removed) => {
                // Defensive: a registered configuration must not leave the track marked
                // removed; revive it as a fresh bound lifecycle.
                self.begin_lifecycle(track_id, None);
                true
            }
        }
    }

    /// Inserts a recovery need, preserving request identity and per-half admission progress
    /// when the same unfinished need is registered again in the same lifecycle generation.
    fn insert_recovery(
        &mut self,
        track_id: u16,
        generation: u64,
        damaged_frame_id: u32,
        last_good_frame_id: u32,
    ) {
        if let Some(existing) = self.by_track.get(&track_id)
            && existing.generation == generation
            && existing.damaged_frame_id == damaged_frame_id
            && existing.last_good_frame_id == last_good_frame_id
            && !(existing.invalidate_admitted && existing.keyframe_admitted)
        {
            return;
        }
        self.next_request_id = self.next_request_id.wrapping_add(1);
        let request_id = self.next_request_id;
        self.by_track.insert(
            track_id,
            PendingKeyframeRecovery {
                request_id,
                generation,
                damaged_frame_id,
                last_good_frame_id,
                invalidate_admitted: false,
                keyframe_admitted: false,
            },
        );
        self.notify.notify_one();
    }
}

/// Queues or coalesces a recovery need for a live track lifecycle.
///
/// Returns `false` without registering anything when the track was removed and not yet
/// reconfigured, so late decoder callbacks from the removed generation cannot resurrect it.
fn queue_keyframe_recovery(
    state: &Arc<Mutex<KeyframeRecoveryState>>,
    track_id: u16,
    damaged_frame_id: u32,
    last_good_frame_id: u32,
) -> bool {
    let mut guard = state.lock();
    let Some(generation) = guard.live_generation(track_id) else {
        debug!(
            track_id,
            "ignored keyframe recovery for a removed track lifecycle"
        );
        return false;
    };
    guard.insert_recovery(track_id, generation, damaged_frame_id, last_good_frame_id);
    true
}

fn keyframe_recovery_messages(
    track_id: u16,
    request: PendingKeyframeRecovery,
) -> [ControlMessage; 2] {
    [
        ControlMessage::VideoFeedback(VideoFeedback::InvalidateReferenceFrame {
            track_id,
            damaged_frame_id: request.damaged_frame_id,
            last_good_frame_id: request.last_good_frame_id,
        }),
        ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id }),
    ]
}

/// Transport boundary used by the production outbound writer and its deterministic tests.
trait OutboundTransport {
    fn send_control_owned(
        &self,
        msg: ControlMessage,
    ) -> impl std::future::Future<Output = Result<(), NetError>> + Send;

    fn admit_control_for_recovery(
        &self,
        msg: ControlMessage,
    ) -> impl std::future::Future<Output = Result<ControlAdmission, NetError>> + Send;

    fn send_audio_owned(
        &self,
        packet: AudioPacket,
    ) -> impl std::future::Future<Output = Result<(), NetError>> + Send;
}

impl OutboundTransport for Arc<HybridSessionTransport> {
    fn send_control_owned(
        &self,
        msg: ControlMessage,
    ) -> impl std::future::Future<Output = Result<(), NetError>> + Send {
        async move { self.as_ref().send_control(&msg).await }
    }

    fn admit_control_for_recovery(
        &self,
        msg: ControlMessage,
    ) -> impl std::future::Future<Output = Result<ControlAdmission, NetError>> + Send {
        async move { self.as_ref().admit_control_for_recovery(&msg).await }
    }

    fn send_audio_owned(
        &self,
        packet: AudioPacket,
    ) -> impl std::future::Future<Output = Result<(), NetError>> + Send {
        async move { self.as_ref().send_audio(&packet).await }
    }
}

/// Returns whether `snapshot` still matches the live pending request for `track_id`.
///
/// Identity is the `(request_id, generation)` pair: a replacement request receives a new
/// `request_id`, and a configuration restart or removal/reconfiguration changes `generation`.
fn recovery_request_is_current(
    state: &KeyframeRecoveryState,
    track_id: u16,
    snapshot: PendingKeyframeRecovery,
) -> bool {
    state.by_track.get(&track_id).is_some_and(|current| {
        current.request_id == snapshot.request_id && current.generation == snapshot.generation
    })
}

/// Attempts at most one bounded recovery round.
///
/// The round selects up to [`KEYFRAME_RECOVERY_MAX_TRACKS_PER_ROUND`] pending tracks, starting
/// after the rotating cursor so a slow or persistently failing track cannot monopolize every
/// round. For each selected track, both half-admissions re-verify under the state lock that the
/// snapshot still matches the live `(request_id, generation)` before calling the transport:
/// - A request removed or replaced before its first admission is skipped when its identity no
///   longer matches at the verification point. A removal that lands after the verification and
///   before the transport enqueues the message cannot withdraw it.
/// - An invalidation already accepted by the transport cannot be withdrawn; it is recorded only
///   against that exact identity and never attributed to a replacement request. Its
///   not-yet-admitted keyframe half is skipped once the identity no longer matches.
///
/// Transport boundary: admission is awaited on the same outbound task as ordinary FIFO
/// commands. `HybridSessionTransport::admit_control_for_recovery` may flush pending reliable
/// retransmissions before enqueueing, and on the TCP-443 relay path it awaits capacity in the
/// bounded relay writer channel. While that await is pending, ordinary FIFO commands are not
/// consumed. Tokio's default `select!` polls both branches and does not deterministically
/// starve either one; between bounded rounds the writer returns to the `select!`. This bounds
/// recovery's own work per round and rotates tracks, but it does not claim ordinary controls
/// never wait behind a slow transport admission.
async fn flush_keyframe_recoveries<T: OutboundTransport>(
    transport: &T,
    state: &Arc<Mutex<KeyframeRecoveryState>>,
) {
    let requests: Vec<(u16, PendingKeyframeRecovery)> = {
        let mut guard = state.lock();
        if guard.by_track.is_empty() {
            return;
        }
        let track_ids: Vec<u16> = guard.by_track.keys().copied().collect();
        let start = match guard.round_robin_cursor {
            Some(cursor) => track_ids.partition_point(|&id| id <= cursor) % track_ids.len(),
            None => 0,
        };
        let count = track_ids.len().min(KEYFRAME_RECOVERY_MAX_TRACKS_PER_ROUND);
        let mut round = Vec::with_capacity(count);
        for offset in 0..count {
            let track_id = track_ids[(start + offset) % track_ids.len()];
            if let Some(request) = guard.by_track.get(&track_id) {
                round.push((track_id, *request));
            }
        }
        guard.round_robin_cursor = Some(track_ids[(start + count - 1) % track_ids.len()]);
        round
    };
    for (track_id, snapshot) in requests {
        let [invalidate, keyframe] = keyframe_recovery_messages(track_id, snapshot);
        // Half one: verify request identity and live admission state before awaiting.
        let need_invalidate = {
            let guard = state.lock();
            match guard.by_track.get(&track_id) {
                Some(current) if recovery_request_is_current(&guard, track_id, snapshot) => {
                    Some(!current.invalidate_admitted)
                }
                _ => None,
            }
        };
        let Some(need_invalidate) = need_invalidate else {
            continue;
        };
        if need_invalidate {
            match transport.admit_control_for_recovery(invalidate).await {
                Ok(_) => {
                    // Any Ok proves admission, including an initial send error owned by
                    // retransmit. Record it only while the same request identity is live; a
                    // message the transport already accepted cannot be withdrawn if the request
                    // was removed or replaced during the await.
                    let mut guard = state.lock();
                    if let Some(current) = guard.by_track.get_mut(&track_id)
                        && current.request_id == snapshot.request_id
                        && current.generation == snapshot.generation
                    {
                        current.invalidate_admitted = true;
                    }
                }
                Err(err) => {
                    warn!(
                        track_id,
                        "keyframe recovery invalidation admission failed: {err}"
                    );
                    continue;
                }
            }
        }
        // Half two: verify identity again after the first await so a request removed,
        // reconfigured or replaced during that await does not receive its stale keyframe half.
        // A removal that lands after this verification and before the transport enqueues the
        // message still cannot withdraw it.
        let need_keyframe = {
            let guard = state.lock();
            match guard.by_track.get(&track_id) {
                Some(current) if recovery_request_is_current(&guard, track_id, snapshot) => {
                    Some(!current.keyframe_admitted)
                }
                _ => None,
            }
        };
        let Some(need_keyframe) = need_keyframe else {
            continue;
        };
        if need_keyframe {
            match transport.admit_control_for_recovery(keyframe).await {
                Ok(_) => {
                    let mut guard = state.lock();
                    if let Some(current) = guard.by_track.get_mut(&track_id)
                        && current.request_id == snapshot.request_id
                        && current.generation == snapshot.generation
                    {
                        current.keyframe_admitted = true;
                    }
                }
                Err(err) => {
                    // Only RequestKeyframe remains pending; the admitted invalidation is not
                    // repeated on later rounds.
                    warn!(
                        track_id,
                        "keyframe recovery request admission failed: {err}"
                    );
                    continue;
                }
            }
        }
        let mut guard = state.lock();
        if let Some(current) = guard.by_track.get(&track_id)
            && current.request_id == snapshot.request_id
            && current.generation == snapshot.generation
            && current.invalidate_admitted
            && current.keyframe_admitted
        {
            guard.by_track.remove(&track_id);
        }
    }
}

/// Serializes ordinary outbound traffic on one FIFO and interleaves persistent keyframe recovery.
///
/// `recovery_retry` uses [`MissedTickBehavior::Skip`] so a slow round cannot accumulate overdue
/// ticks and fire them in a burst. Each tick performs one bounded round (at most
/// [`KEYFRAME_RECOVERY_MAX_TRACKS_PER_ROUND`] tracks; see [`flush_keyframe_recoveries`]) and
/// returns to `tokio::select!` between rounds so queued ordinary commands can be consumed.
///
/// This is not a hard real-time guarantee: each recovery admission is awaited on this same task,
/// so ordinary FIFO commands wait while the transport blocks inside `admit_control_for_recovery`
/// (for example retransmit flushing or TCP-443 relay writer capacity). Tokio's default `select!`
/// polls ready branches without deterministic starvation of either branch; the bounded per-round
/// work and rotation limit how long recovery itself can monopolize the loop, but a slow
/// transport admission can still delay ordinary control.
/// Latest-state-wins slot for pure `MouseMoveAbsolute` batches so high-rate pointer motion
/// never queues behind multi-megabyte clipboards or TCP relay backpressure.
#[derive(Default)]
struct PendingPointerMoveSlot {
    latest: Mutex<Option<ControlMessage>>,
    notify: tokio::sync::Notify,
}

impl PendingPointerMoveSlot {
    fn set(&self, msg: ControlMessage) {
        *self.latest.lock() = Some(msg);
        self.notify.notify_one();
    }

    fn take(&self) -> Option<ControlMessage> {
        self.latest.lock().take()
    }

    fn clear(&self) {
        *self.latest.lock() = None;
    }
}

fn is_pure_abs_pointer_move_events(events: &[InputEvent]) -> bool {
    !events.is_empty()
        && events
            .iter()
            .all(|ev| matches!(ev, InputEvent::MouseMoveAbsolute { .. }))
}

#[cfg(test)]
async fn run_outbound_writer<T: OutboundTransport>(
    transport: T,
    rx_cmd: mpsc::UnboundedReceiver<OutboundSessionCmd>,
    recovery_state: Arc<Mutex<KeyframeRecoveryState>>,
    running: Arc<AtomicBool>,
) {
    let pointer_slot = Arc::new(PendingPointerMoveSlot::default());
    run_outbound_writer_with_pointer_slot(transport, rx_cmd, pointer_slot, recovery_state, running)
        .await;
}

async fn run_outbound_writer_with_pointer_slot<T: OutboundTransport>(
    transport: T,
    mut rx_cmd: mpsc::UnboundedReceiver<OutboundSessionCmd>,
    pointer_slot: Arc<PendingPointerMoveSlot>,
    recovery_state: Arc<Mutex<KeyframeRecoveryState>>,
    running: Arc<AtomicBool>,
) {
    let mut recovery_retry = interval(KEYFRAME_RECOVERY_RETRY_INTERVAL);
    recovery_retry.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let recovery_notify = recovery_state.lock().notifier();
    while running.load(Ordering::Relaxed) {
        let mut handled_cmd = false;
        tokio::select! {
            biased;
            maybe_cmd = rx_cmd.recv() => {
                match maybe_cmd {
                    Some(OutboundSessionCmd::Control(msg)) => {
                        handled_cmd = true;
                        if let Err(err) = transport.send_control_owned(msg).await {
                            warn!("outbound control send error: {err}");
                        }
                    }
                    Some(OutboundSessionCmd::ControlBatch(messages)) => {
                        handled_cmd = true;
                        for msg in messages {
                            if let Err(err) = transport.send_control_owned(msg).await {
                                warn!("outbound control send error: {err}");
                            }
                        }
                    }
                    Some(OutboundSessionCmd::TrackedVirtualDisplay(cmd, sent_at)) => {
                        handled_cmd = true;
                        let msg = ControlMessage::VirtualDisplay(cmd);
                        match transport.send_control_owned(msg).await {
                            Ok(()) => {
                                let _ = sent_at.set(Instant::now());
                            }
                            Err(err) => warn!("outbound virtual display send error: {err}"),
                        }
                    }
                    Some(OutboundSessionCmd::Audio(pkt)) => {
                        handled_cmd = true;
                        if let Err(err) = transport.send_audio_owned(pkt).await {
                            warn!("outbound reverse audio send error: {err}");
                        }
                    }
                    None => break,
                }
            }
            _ = pointer_slot.notify.notified() => {
                if let Some(msg) = pointer_slot.take()
                    && let Err(err) = transport.send_control_owned(msg).await
                {
                    warn!("outbound pointer move send error: {err}");
                }
            }
            _ = recovery_notify.notified() => {
                handled_cmd = true;
                flush_keyframe_recoveries(&transport, &recovery_state).await;
            }
            _ = recovery_retry.tick() => {
                handled_cmd = true;
                flush_keyframe_recoveries(&transport, &recovery_state).await;
            }
        }
        // Fair 1:1 interleaving: after handling one queued command or recovery tick, flush at
        // most one latest pointer move so high-rate motion never starves discrete commands and
        // sustained command queues never stall pointer tracking.
        if handled_cmd
            && let Some(msg) = pointer_slot.take()
            && let Err(err) = transport.send_control_owned(msg).await
        {
            warn!("outbound pointer move send error: {err}");
        }
    }
}

/// Dynamic stream bitrate, frame-rate, and quality budget requested by the controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamControlSpec {
    /// Total net video encoder bitrate budget across active tracks in kbps (`0` = host default).
    pub max_total_bitrate_kbps: u32,
    /// Target maximum frame rate in Hz (`15..=360`).
    pub target_fps: u16,
    /// Requested encode quality tier.
    pub quality_mode: prismadesk_proto::EncodeQualityMode,
    /// Prefer 4:2:0 chroma subsampling over 4:4:4 to maximize motion smoothness at low bitrates.
    pub prefer_yuv420: bool,
}

/// Converts `base_capabilities` and `spec` into either `StreamControl` (for hosts advertising
/// `;caps=streamctrlv1`) or adjusted legacy/V2 capability feedback for older hosts.
fn build_stream_control_messages(
    host_gpu_name: &str,
    base_capabilities: ClientCodecCapabilitiesSpec,
    spec: StreamControlSpec,
) -> Vec<ControlMessage> {
    if prismadesk_proto::host_supports_stream_control_v1(host_gpu_name) {
        return vec![ControlMessage::VideoFeedback(
            VideoFeedback::StreamControl {
                max_total_bitrate_kbps: spec.max_total_bitrate_kbps,
                target_fps: spec.target_fps,
                quality_mode: spec.quality_mode,
                prefer_yuv420: spec.prefer_yuv420,
            },
        )];
    }
    let mut adjusted = base_capabilities;
    if spec.target_fps > 0 {
        adjusted.max_refresh_hz = spec
            .target_fps
            .clamp(15, base_capabilities.max_refresh_hz.max(15));
    }
    if spec.prefer_yuv420 || spec.quality_mode == prismadesk_proto::EncodeQualityMode::AdaptiveWan {
        adjusted.supports_hevc_444_hw = false;
        adjusted.supports_av1_444_hw = false;
        adjusted.supports_dual_nv12_shader = false;
    }
    capability_feedback_sequence_after_auth(true, host_gpu_name, adjusted)
        .into_iter()
        .map(ControlMessage::VideoFeedback)
        .collect()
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
    /// Transport shared with the background tasks until the session ends; taken and dropped
    /// on disconnect, idle timeout, or terminal authentication/host failure.
    transport: Arc<Mutex<Option<Arc<HybridSessionTransport>>>>,
    /// Multi-track video demuxer guarded by a mutex shared by inbound and timer tasks.
    demuxer: Arc<Mutex<MultiTrackVideoDemuxer>>,
    /// Persistent per-track recovery requests retried by the outbound writer.
    keyframe_recovery: Arc<Mutex<KeyframeRecoveryState>>,
    /// Telemetry snapshot updated by the inbound, timer, and control paths.
    stats: Arc<RwLock<SessionStats>>,
    /// Seamless RemoteApp window-tree and app-catalog store.
    seamless: Arc<SeamlessStateStore>,
    /// Host X25519 identity public key negotiated or verified during connection setup;
    /// exposed read-only via [`ClientSession::host_pubkey_x25519`] for TOFU pinning.
    host_pubkey_x25519: Option<[u8; 32]>,
    /// Original client decoder capabilities used as the base when falling back on older hosts.
    base_capabilities: ClientCodecCapabilitiesSpec,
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
    /// Coalescing latest-state-wins slot for pure `MouseMoveAbsolute` input batches.
    pending_pointer_move: Arc<PendingPointerMoveSlot>,
    /// Inbound liveness tracker armed once authentication succeeds.
    idle_watch: Arc<Mutex<IdleWatch>>,
    /// Effective inbound idle timeout, always at least `MIN_IDLE_TIMEOUT`.
    idle_timeout: Arc<RwLock<Duration>>,
    /// Gate checked by background tasks; cleared by `disconnect`, `Drop`, and idle timeout.
    running: Arc<AtomicBool>,
    /// Handles of background tasks, aborted by `disconnect`, `Drop`, idle timeout, and terminal
    /// failure teardown. The idle watchdog itself is intentionally detached and never stored here
    /// so teardown can abort every task without aborting the watchdog that requested it.
    tasks: Arc<Mutex<Vec<JoinHandle<()>>>>,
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
    /// forward-secret handshake fallback is explicitly enabled; the forward-secret ephemeral
    /// handshake itself never mixes in the password.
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
    /// 3. Verify the signaling-supplied `peer_pubkey` against `opts.expected_host_pubkey` when a
    ///    TOFU pin is set, derive directional session keys via X25519 ECDH, race P2P hole punching
    ///    against the UDP/TCP-443 relay hot-standby (`6` rounds, `80 ms` apart), then start the
    ///    session through `finalize_session`, recording the observed host key for later pinning.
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
    /// [`UiEvent::PeerOffline`]), [`ClientError::HostKeyMismatch`] when `opts.expected_host_pubkey`
    /// is set and does not match the `peer_pubkey` supplied by signaling, and [`ClientError::Net`]
    /// for transport, crypto, or path errors.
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

        // TOFU public-key pinning: when the caller supplies a previously learned or verified
        // host fingerprint, compare it in constant time against the key supplied by signaling
        // before deriving any session cipher, opening a transport, or sending `Authenticate`. A
        // mismatch aborts without embedding either key in the error. On success the observed
        // key is recorded on the session for the caller to persist as a first-use pin.
        let host_pubkey_x25519 =
            verify_signaled_host_pubkey(opts.expected_host_pubkey.as_ref(), &peer_pubkey)?;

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
            Some(host_pubkey_x25519),
            seamless,
            callbacks,
        )
        .await?;

        Self::start_background_hole_punch(
            &session,
            active_path,
            local_nat,
            peer_nat,
            peer_candidates,
            punch_token,
            local_device_id,
        );

        Ok(session)
    }

    /// Continues low-rate hole punching after a relay hot-standby cluster connection.
    ///
    /// A fast authentication rejection or terminal host failure can tear down the transport
    /// before cluster setup reaches this point. In that case no probe task is started; the
    /// failed session is returned so the caller's existing handshake poll can report the error.
    fn start_background_hole_punch(
        session: &Arc<Self>,
        active_path: ActivePathState,
        local_nat: NatType,
        peer_nat: NatType,
        peer_candidates: Vec<EndpointCandidate>,
        punch_token: u64,
        local_device_id: &str,
    ) {
        if !active_path.is_relayed
            || local_nat == NatType::UdpBlocked
            || peer_candidates.is_empty()
            || !session.running.load(Ordering::SeqCst)
        {
            return;
        }
        let Some(bg_transport) = session.transport() else {
            return;
        };

        // `send_punch_probes_only` never calls `recv_from`, so the inbound task receives
        // `PeerPunchPongAuth` and promotes to direct P2P without stealing media/control packets.
        let bg_running = Arc::clone(&session.running);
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
                    .send_punch_probes_only(&bg_device_id, punch_token, peer_nat, &peer_candidates)
                    .await;
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        });
        let mut tasks = session.tasks.lock();
        if session.running.load(Ordering::SeqCst) {
            tasks.push(bg_handle);
        } else {
            bg_handle.abort();
        }
    }

    /// Connects directly to a host on the LAN without signaling or STUN.
    ///
    /// Emits `Authenticating`, binds a dual-stack UDP socket, and first attempts the ephemeral
    /// forward-secret X25519 handshake (`ChannelKind::Handshake`, `160 ms` timeout) so direct-LAN
    /// sessions are forward-secret and independent of `password`. The handshake verifies the
    /// optional expected host public key and never receives or emits password-derived output;
    /// password authentication happens afterwards through `ControlMessage::Authenticate` inside
    /// the encrypted channel.
    ///
    /// A crypto handshake failure is always fatal. Other handshake failures (for example a legacy
    /// pre-handshake host) are also fatal unless `PRISMADESK_ALLOW_INSECURE_LAN_FALLBACK` is set;
    /// in that explicit opt-in legacy case the session falls back to static ECDH with
    /// `host_pubkey_x25519`, or to a pre-shared key derived by `hash_password_proof` when no host
    /// key is configured. That legacy PSK channel still relies on `ControlMessage::Authenticate`
    /// inside the channel to verify the password.
    ///
    /// The host X25519 public key authenticated by the ephemeral handshake (or the configured
    /// static `host_pubkey_x25519` in the legacy ECDH fallback) is recorded on the session and
    /// exposed through [`ClientSession::host_pubkey_x25519`]; the PSK fallback exposes `None`.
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
        let (cipher, host_pubkey_x25519) = match perform_client_ephemeral_handshake(
            &udp_socket,
            opts.host_addr,
            opts.session_id,
            opts.host_pubkey_x25519.as_ref(),
            Duration::from_millis(160),
        )
        .await
        {
            Ok((eph_cipher, host_id_pk)) => (Arc::new(eph_cipher), Some(host_id_pk)),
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
                    (
                        Arc::new(SessionCipher::from_ecdh(
                            identity,
                            &host_pk,
                            opts.session_id,
                            true,
                        )?),
                        Some(host_pk),
                    )
                } else {
                    // Legacy pre-shared-key fallback for pre-handshake peers only (explicit
                    // opt-in above, never silent). The password is used here solely as a
                    // pre-shared-key input for this legacy transport; password verification
                    // still happens via `ControlMessage::Authenticate` inside the channel.
                    let psk = Self::hash_password_proof(&opts.password, opts.session_id);
                    (
                        Arc::new(SessionCipher::from_shared_secret(
                            &psk,
                            opts.session_id,
                            true,
                        )?),
                        None,
                    )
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
            host_pubkey_x25519,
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
            None,
            seamless,
            callbacks,
        )
        .await
    }

    /// Sends the authentication handshake and starts the session tasks on an installed transport.
    ///
    /// Immediately sends `ControlMessage::Authenticate` directly on `transport` before any
    /// background task is spawned, so it precedes every queued command. Accepted authentication
    /// queues legacy capabilities first and appends V2 only when the host carries the exact V2
    /// capability token, regardless of the client's H.264 4:2:0 support. Rejection queues neither.
    /// `initial_path` seeds the initial transport tier, relay flag, remote endpoint, and RTT in
    /// `SessionStats`, and the state starts as `Authenticating` until `AuthResult` is handled.
    ///
    /// Starts three tasks:
    /// - outbound writer draining `tx_cmd` in FIFO order,
    /// - inbound demux loop processing video shards, cursor, audio, path promotions, and control
    ///   messages sequentially (yielding every 64 events),
    /// - timer task polling NACK/RFI timeouts every `10 ms`, sending a `Ping` every `1 s`, and
    ///   refreshing HUD telemetry every `500 ms`.
    ///
    /// `running` gates all three tasks; `disconnect`, `Drop`, terminal authentication/host
    /// failure, and idle timeout clear it and abort the handles.
    ///
    /// `host_pubkey_x25519` is the host X25519 identity key negotiated or verified during setup
    /// (or `None` for an already-established transport); it is stored on the session and exposed
    /// read-only via [`ClientSession::host_pubkey_x25519`] for TOFU pinning.
    ///
    /// # Errors
    /// Returns an error if the initial `Authenticate` cannot be sent.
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
        host_pubkey_x25519: Option<[u8; 32]>,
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
        let idle_watch = Arc::new(Mutex::new(IdleWatch::new(Instant::now())));
        let idle_timeout = Arc::new(RwLock::new(DEFAULT_IDLE_TIMEOUT));
        // Known limitation: the ordinary outbound FIFO is unbounded so synchronous callers
        // never block and control events are never silently dropped; a stalled transport can
        // accumulate queued sends without backpressure. A bounded queue would need an explicit
        // non-dropping overflow policy, which is intentionally out of scope.
        let (tx_cmd, rx_cmd) = mpsc::unbounded_channel::<OutboundSessionCmd>();
        let pending_pointer_move = Arc::new(PendingPointerMoveSlot::default());
        let transport_slot = Arc::new(Mutex::new(Some(Arc::clone(&transport))));
        let tasks: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));

        // Authenticate immediately on the transport so it precedes every queued command. Both
        // capability messages are withheld until AuthResult so rejection sends neither; accepted
        // sessions preserve the required Authenticate -> legacy -> optional V2 order.
        let auth_msg = ControlMessage::Authenticate {
            device_id: local_device_id,
            password_proof_sha256: Self::hash_password_proof(&password, session_id),
            requested_mode: view_mode,
        };
        transport.send_control(&auth_msg).await?;

        let demuxer = Arc::new(Mutex::new(MultiTrackVideoDemuxer::new()));

        // Outbound writer: serializes ordinary FIFO traffic and persistently retries recovery.
        let keyframe_recovery = Arc::new(Mutex::new(KeyframeRecoveryState::default()));
        let outbound_recovery = Arc::clone(&keyframe_recovery);
        let outbound_pointer = Arc::clone(&pending_pointer_move);
        let outbound_task = tokio::spawn(run_outbound_writer_with_pointer_slot(
            Arc::clone(&transport),
            rx_cmd,
            outbound_pointer,
            outbound_recovery,
            Arc::clone(&running),
        ));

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
        let rx_idle_watch = Arc::clone(&idle_watch);
        let rx_transport_slot = Arc::clone(&transport_slot);
        let rx_tasks = Arc::clone(&tasks);
        let rx_capabilities = capabilities;
        let rx_keyframe_recovery = Arc::clone(&keyframe_recovery);

        let inbound_task = tokio::spawn(async move {
            // A fresh filter belongs to this connection; the next connection starts unknown again.
            let mut audio_generation = AudioGenerationFilter::default();
            let mut burst_count: u8 = 0;
            while rx_running.load(Ordering::Relaxed) {
                match rx_transport.recv_event().await {
                    Ok(event) => {
                        // Any successfully decoded inbound event (media, control including
                        // Pong, or path promotion) proves the host is still alive.
                        rx_idle_watch.lock().on_inbound(Instant::now());
                        match event {
                            InboundMediaEvent::VideoShard {
                                wire,
                                shard_header,
                                payload,
                            } => {
                                let now_us = Self::now_us() as u32;
                                let result = {
                                    let mut guard = rx_demuxer.lock();
                                    guard.push_shard(
                                        wire.timestamp_us,
                                        now_us,
                                        shard_header,
                                        payload,
                                    )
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
                            InboundMediaEvent::Cursor(cursor) => {
                                if let Some(cursor_cb) = &rx_callbacks.on_cursor {
                                    cursor_cb(&cursor);
                                }
                            }
                            InboundMediaEvent::Audio(audio) => {
                                let accepted = {
                                    let mut stats = rx_stats.write();
                                    accept_audio_generation(
                                        &mut audio_generation,
                                        &mut stats,
                                        audio.generation,
                                    )
                                };
                                if accepted && let Some(audio_cb) = &rx_callbacks.on_audio {
                                    audio_cb(&audio);
                                }
                            }
                            InboundMediaEvent::PathPromoted(new_path) => {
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
                            InboundMediaEvent::Control(msg) => {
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
                                    &rx_keyframe_recovery,
                                    &rx_callbacks,
                                    &rx_idle_watch,
                                    rx_capabilities,
                                    &rx_tx_cmd,
                                );
                                if rx_stats.read().state == SessionConnectionState::Failed {
                                    // Terminal authentication/host failure: keep the read-only
                                    // stats snapshot for recovery, but stop the old transport and
                                    // every background task so it cannot send or receive again.
                                    rx_running.store(false, Ordering::SeqCst);
                                    rx_idle_watch.lock().disarm();
                                    let _ = rx_transport_slot.lock().take();
                                    let mut handles = rx_tasks.lock();
                                    for handle in handles.drain(..) {
                                        handle.abort();
                                    }
                                    drop(handles);
                                    break;
                                }
                            }
                        }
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
        let tick_transport = Arc::clone(&transport);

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
                        // Liveness pings bypass the serialized outbound control queue so a large
                        // reliable clipboard upload cannot delay them (and trigger the idle
                        // watchdog on a slow link).
                        let ping = ControlMessage::Ping {
                            client_send_us: Self::now_us(),
                        };
                        if let Err(err) = tick_transport.send_control(&ping).await {
                            debug!("liveness ping send error: {err}");
                        }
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

        // The inbound task can observe a terminal host failure before these handles are
        // registered. Register first, then repeat the terminal check so an outbound task already
        // waiting on `rx_cmd.recv()` cannot escape the earlier empty-drain teardown.
        let failed_before_registration = register_session_tasks(
            &tasks,
            &running,
            stats.read().state,
            [outbound_task, inbound_task, timer_task],
        );
        if failed_before_registration {
            running.store(false, Ordering::SeqCst);
            idle_watch.lock().disarm();
            let _ = transport_slot.lock().take();
        }
        let watchdog_running = Arc::clone(&running);
        let session = Arc::new(Self {
            transport: transport_slot,
            demuxer,
            keyframe_recovery,
            stats,
            seamless,
            host_pubkey_x25519,
            base_capabilities: capabilities,
            topology,
            display_mapping,
            clipboard_policy,
            pending_clipboard_pull,
            rejected_reverse_commands,
            rejected_clipboard_payloads,
            media_sync_clock,
            callbacks,
            tx_cmd,
            pending_pointer_move,
            idle_watch: Arc::clone(&idle_watch),
            idle_timeout: Arc::clone(&idle_timeout),
            running,
            tasks: Arc::clone(&tasks),
        });

        // Detached idle watchdog: never stored in `tasks`, so teardown can abort every stored
        // task without aborting the task that detected the timeout. It holds only a `Weak`
        // session reference and exits on the next 50 ms tick after `running` clears or the
        // session is dropped.
        tokio::spawn(watch_inbound_idle(
            Arc::downgrade(&session),
            watchdog_running,
            idle_watch,
            idle_timeout,
        ));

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
    ///   may carry capability suffixes), publishes the optional topology, and queues legacy
    ///   capabilities followed by `ClientCodecCapabilitiesV2` only when `host_gpu_name` contains
    ///   the exact [`CLIENT_CODEC_CAPS_V2_MARKER`](prismadesk_proto::CLIENT_CODEC_CAPS_V2_MARKER)
    ///   token. A rejection during the handshake
    ///   moves it to `Failed` with `Authentication rejected: ...`; a rejection after the session
    ///   was authenticated is a host-side termination and moves it to `Failed` with
    ///   `Host terminated the session: ...` instead (for example, host capture or encoder
    ///   failure). Stats are written before the event fires and the inbound task tears down the
    ///   transport and background tasks once it observes `Failed`.
    /// - `Pong`: updates `rtt_ms` from the echoed `client_send_us` using the local clock
    ///   (saturating).
    /// - `ConfigureVideoTrack` / `RemoveVideoTrack`: updates stats and the demuxer, maintains the
    ///   per-track recovery lifecycle, then emits the corresponding UI event. The first compatible
    ///   takeover of a track lifecycle emits `VideoTrackConfigured` once; exact duplicate
    ///   announcements stay silent without advancing the lifecycle. Removal invalidates the
    ///   lifecycle before deleting pending recovery so stale decoder callbacks cannot re-register.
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
        keyframe_recovery: &Arc<Mutex<KeyframeRecoveryState>>,
        callbacks: &SessionCallbacks,
        idle_watch: &Arc<Mutex<IdleWatch>>,
        capabilities: ClientCodecCapabilitiesSpec,
        tx_cmd: &mpsc::UnboundedSender<OutboundSessionCmd>,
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
                    // Queue one indivisible FIFO item before publishing Connected. Initialization
                    // commands can only follow this batch, and no producer can insert itself
                    // between legacy and V2. Unmarked hosts receive legacy only.
                    let capability_batch = capability_feedback_sequence_after_auth(
                        accepted,
                        &host_gpu_name,
                        capabilities,
                    )
                    .into_iter()
                    .map(ControlMessage::VideoFeedback)
                    .collect();
                    let _ = tx_cmd.send(OutboundSessionCmd::ControlBatch(capability_batch));
                    {
                        let mut st = stats.write();
                        st.state = SessionConnectionState::Connected;
                        st.host_gpu_name = host_gpu_name.clone();
                    }
                    // Begin inbound liveness monitoring only once the session is established.
                    idle_watch.lock().mark_connected(Instant::now());
                    callbacks.emit_ui(UiEvent::ConnectionStateChanged {
                        state: SessionConnectionState::Connected,
                        detail: format!("Authenticated on host GPU: {host_gpu_name}"),
                    });
                    if let Some(t) = topo {
                        *topology.write() = Some(t.clone());
                        callbacks.emit_ui(UiEvent::DisplayTopologyChanged { topology: t });
                    }
                } else {
                    let detail = {
                        let mut st = stats.write();
                        let was_authenticated = st.state == SessionConnectionState::Connected;
                        // A rejection after authentication is a host-side termination (for
                        // example, capture or encoder failure), not a password rejection.
                        let detail = if was_authenticated {
                            format!("Host terminated the session: {reason}")
                        } else {
                            format!("Authentication rejected: {reason}")
                        };
                        st.state = SessionConnectionState::Failed;
                        st.last_failure_detail = Some(detail.clone());
                        detail
                    };
                    idle_watch.lock().disarm();
                    callbacks.emit_ui(UiEvent::ConnectionStateChanged {
                        state: SessionConnectionState::Failed,
                        detail,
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
                // Capture `update` in its own statement so the demuxer lock guard is released
                // before matching, registering recovery, or emitting UI events. UI callbacks may
                // synchronously re-enter `track_config` / `active_track_ids`, which lock the same
                // non-reentrant demuxer mutex.
                let update = demuxer.lock().configure_track(cfg);
                match update {
                    TrackConfigurationUpdate::Unchanged => {
                        // `configure_track` also returns `Unchanged` for an over-capacity track it
                        // refuses to register; only a registered track is a compatible takeover or
                        // duplicate announcement.
                        let registered = demuxer.lock().track_config(track_id).is_some();
                        if registered {
                            let first_binding = keyframe_recovery
                                .lock()
                                .bind_first_compatible_takeover(track_id);
                            if first_binding {
                                // The first compatible takeover binds the retained decoder
                                // lifecycle once; exact duplicate announcements stay silent and
                                // keep their generation.
                                callbacks.emit_ui(UiEvent::VideoTrackConfigured {
                                    track_id,
                                    reset_decoder: false,
                                });
                            }
                        }
                    }
                    TrackConfigurationUpdate::Started => {
                        // A new lifecycle generation starts; any recovery from an older use of
                        // this track id is stale and cannot be admitted.
                        keyframe_recovery.lock().begin_lifecycle(track_id, None);
                        callbacks.emit_ui(UiEvent::VideoTrackConfigured {
                            track_id,
                            reset_decoder: false,
                        });
                    }
                    TrackConfigurationUpdate::Restarted => {
                        // A configuration change starts a new lifecycle generation, discarding
                        // old half-admitted progress and queueing a fresh pair persistently until
                        // both recovery messages are admitted by the transport.
                        keyframe_recovery
                            .lock()
                            .begin_lifecycle(track_id, Some((0, 0)));
                        callbacks.emit_ui(UiEvent::VideoTrackConfigured {
                            track_id,
                            reset_decoder: true,
                        });
                    }
                }
            }
            ControlMessage::RemoveVideoTrack { track_id } => {
                {
                    let mut recovery = keyframe_recovery.lock();
                    // Invalidate the lifecycle before dropping the pending record, both under one
                    // lock, so a late decoder callback racing with removal cannot re-register
                    // recovery for the removed track until a new configuration revives the id.
                    recovery
                        .lifecycles
                        .insert(track_id, TrackRecoveryLifecycle::Removed);
                    recovery.by_track.remove(&track_id);
                }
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
                let received_at = Instant::now();
                let coverage = decode_privacy_curtain_coverage(curtain_monitors);
                if let Some(ref mut topo) = *topology.write() {
                    // The curtain flag is independent of hooks, mute and overall success.
                    topo.privacy_blank_screen = coverage.verified
                        && coverage.physical_monitors > 0
                        && coverage.curtain_monitors == coverage.physical_monitors;
                }
                callbacks.emit_ui(UiEvent::PrivacyModeChanged {
                    received_at: Some(received_at),
                    active,
                    curtain_monitors: coverage.curtain_monitors,
                    physical_input_blocked,
                    local_speakers_muted,
                    physical_monitors: coverage.physical_monitors,
                    detailed: coverage.verified,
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
            ControlMessage::PasteResult { request_id, status } => {
                callbacks.emit_ui(UiEvent::PasteCompleted { request_id, status });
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

    /// Returns a clone of the underlying transport while the session still owns one.
    ///
    /// Returns `None` once the inbound idle watchdog has declared the connection lost and
    /// dropped the transport to release its sockets, relay tasks, and reliable-control queue.
    pub fn transport(&self) -> Option<Arc<HybridSessionTransport>> {
        self.transport.lock().clone()
    }

    /// Returns the host's X25519 identity public key negotiated or verified for this session.
    ///
    /// Cluster sessions report the `peer_pubkey` supplied by signaling after it passed the
    /// optional `expected_host_pubkey` TOFU check; direct-LAN sessions report the host identity
    /// key authenticated by the forward-secret ephemeral handshake (or the static
    /// `host_pubkey_x25519` used by the explicit legacy ECDH fallback); sessions built with
    /// [`ClientSession::from_established_transport`] report `None`.
    pub fn host_pubkey_x25519(&self) -> Option<[u8; 32]> {
        self.host_pubkey_x25519
    }

    /// Sets how long a connected session may go without inbound activity before it is
    /// declared lost. Values below [`MIN_IDLE_TIMEOUT`] are clamped up to that floor.
    ///
    /// The change takes effect on the next watchdog tick, including for an active session.
    pub fn set_idle_timeout(&self, timeout: Duration) {
        *self.idle_timeout.write() = clamp_idle_timeout(timeout);
    }

    /// Returns the effective inbound idle timeout.
    pub fn idle_timeout(&self) -> Duration {
        *self.idle_timeout.read()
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

    /// Revokes any outstanding one-shot explicit clipboard pull permit.
    pub fn revoke_pending_clipboard_pull(&self) {
        *self.pending_clipboard_pull.lock() = None;
    }

    /// Grants a one-shot explicit pull permit and asks the host for clipboard contents.
    ///
    /// The permit records `format` and expires after `15 s` (`EXPLICIT_CLIPBOARD_PULL_TTL`); it is
    /// installed before `ControlMessage::ClipboardRequest` is enqueued and replaces any earlier
    /// permit. If enqueueing fails the permit is immediately revoked.
    ///
    /// # Errors
    /// Returns [`ClientError::Config`] when policy forbids host-to-client pulls (`Disabled` or
    /// `ClientToHostOnly`), or [`ClientError::Disconnected`] when the session is not connected
    /// or running.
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
        if !self.accepts_outbound() {
            return Err(ClientError::Disconnected);
        }
        // Install the permit before enqueueing the request so a fast reply cannot race it.
        *self.pending_clipboard_pull.lock() = Some(PendingClipboardPull {
            format,
            expires_at: Instant::now() + EXPLICIT_CLIPBOARD_PULL_TTL,
        });
        if let Err(err) = self.send_control(ControlMessage::ClipboardRequest { format }) {
            *self.pending_clipboard_pull.lock() = None;
            return Err(err);
        }
        Ok(())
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

    /// Returns `true` only while the session is running and authenticated as `Connected`.
    fn accepts_outbound(&self) -> bool {
        outbound_sends_allowed(
            self.running.load(Ordering::Relaxed),
            self.stats.read().state,
        )
    }

    /// Queues a control message for asynchronous delivery to the host.
    ///
    /// The message is ordered behind earlier control messages and audio packets on the same
    /// channel and sent later by the outbound task.
    ///
    /// # Errors
    /// Returns [`ClientError::Disconnected`] when the session is not `Connected`, has been
    /// stopped, or the outbound task has exited.
    pub fn send_control(&self, msg: ControlMessage) -> Result<(), ClientError> {
        if !self.accepts_outbound() {
            return Err(ClientError::Disconnected);
        }
        self.tx_cmd
            .send(OutboundSessionCmd::Control(msg))
            .map_err(|_| ClientError::Disconnected)
    }

    /// Queues a single input event as an `InputBatch`.
    pub fn send_input_event(&self, ev: InputEvent) -> Result<(), ClientError> {
        self.send_input_batch(vec![ev])
    }

    /// Queues a batch of input events; an empty batch is a no-op returning `Ok(())` on a
    /// connected session, while non-connected sessions always reject input. Pure
    /// `MouseMoveAbsolute` batches bypass the unbounded FIFO via a latest-state-wins slot so
    /// high-rate motion cannot lag behind clipboards or relay backpressure.
    pub fn send_input_batch(&self, events: Vec<InputEvent>) -> Result<(), ClientError> {
        if !self.accepts_outbound() {
            return Err(ClientError::Disconnected);
        }
        if events.is_empty() {
            return Ok(());
        }
        if is_pure_abs_pointer_move_events(&events) {
            self.pending_pointer_move
                .set(ControlMessage::InputBatch(events));
            return Ok(());
        }
        // Clear any pending stale move before queueing a discrete event (buttons carry their own
        // exact position prefix and keys/wheels must not be overtaken by an older move).
        self.pending_pointer_move.clear();
        self.send_control(ControlMessage::InputBatch(events))
    }

    /// Queues a virtual-display command and records when the transport actually sent it.
    /// A failed or still queued send has no timestamp and cannot confirm a privacy request.
    pub fn send_virtual_display_tracked(
        &self,
        cmd: VirtualDisplayCommand,
    ) -> Result<Arc<OnceLock<Instant>>, ClientError> {
        if !self.accepts_outbound() {
            return Err(ClientError::Disconnected);
        }
        let sent_at = Arc::new(OnceLock::new());
        self.tx_cmd
            .send(OutboundSessionCmd::TrackedVirtualDisplay(
                cmd,
                Arc::clone(&sent_at),
            ))
            .map_err(|_| ClientError::Disconnected)?;
        Ok(sent_at)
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
            ClientError::Config(
                "clipboard payload exceeds the maximum size or contains unsafe paths".into(),
            )
        })?;
        self.send_control(ControlMessage::Clipboard(clean))
    }

    /// Returns `true` when the host advertised reliable atomic paste (`;caps=clipboardpastev1`).
    pub fn supports_clipboard_paste_v1(&self) -> bool {
        prismadesk_proto::host_supports_clipboard_paste_v1(&self.stats.read().host_gpu_name)
    }

    /// Returns the operating system explicitly advertised by the host, if any.
    pub fn declared_host_platform(&self) -> Option<prismadesk_proto::HostPlatform> {
        prismadesk_proto::host_declared_platform(&self.stats.read().host_gpu_name)
    }

    /// Sends an atomic plain-text write-and-paste request (`ControlMessage::PasteText`) to a host
    /// that declared `;caps=clipboardpastev1`.
    ///
    /// # Errors
    /// Returns [`ClientError::Disconnected`] when the session is not connected, or
    /// [`ClientError::Config`] when policy is `Disabled`, the host lacks `clipboardpastev1`,
    /// `request_id == 0`, or `text` is empty, contains NUL, or exceeds
    /// [`MAX_CLIPBOARD_PAYLOAD_BYTES`].
    pub fn send_paste_text(&self, request_id: u64, text: String) -> Result<(), ClientError> {
        if !self.accepts_outbound() {
            return Err(ClientError::Disconnected);
        }
        if *self.clipboard_policy.read() == ClipboardPolicy::Disabled {
            return Err(ClientError::Config(
                "clipboard synchronization is disabled by ClipboardPolicy".into(),
            ));
        }
        if !self.supports_clipboard_paste_v1() {
            return Err(ClientError::Config(
                "host does not support clipboardpastev1".into(),
            ));
        }
        if request_id == 0 || text.is_empty() || text.contains('\0') {
            return Err(ClientError::Config("invalid paste text request".into()));
        }
        if text.len() > MAX_CLIPBOARD_PAYLOAD_BYTES {
            return Err(ClientError::Config(
                "paste text exceeds maximum clipboard payload bytes".into(),
            ));
        }
        self.pending_pointer_move.clear();
        self.send_control(ControlMessage::PasteText { request_id, text })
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

    /// Queues a persistent keyframe recovery pair, retried until both messages are admitted.
    ///
    /// A request for a track whose lifecycle was invalidated by `RemoveVideoTrack` is ignored
    /// until a new configuration revives that track id, so late decoder callbacks cannot
    /// re-register recovery for a removed track. Re-registering the same unfinished need within
    /// one lifecycle generation preserves request identity and any half already admitted.
    pub fn request_keyframe_recovery(
        &self,
        track_id: u16,
        damaged_frame_id: u32,
    ) -> Result<(), ClientError> {
        if !self.accepts_outbound() {
            return Err(ClientError::Disconnected);
        }
        queue_keyframe_recovery(&self.keyframe_recovery, track_id, damaged_frame_id, 0);
        Ok(())
    }

    /// Requests an immediate keyframe with persistent transport-admission retry.
    pub fn request_keyframe(&self, track_id: u16) -> Result<(), ClientError> {
        self.request_keyframe_recovery(track_id, 0)
    }

    /// Queues a session view-mode switch request.
    pub fn switch_view_mode(&self, mode: SessionViewMode) -> Result<(), ClientError> {
        self.send_control(ControlMessage::SwitchViewMode(mode))
    }

    /// Queues a reverse-audio packet for asynchronous delivery to the host.
    ///
    /// # Errors
    /// Returns [`ClientError::Disconnected`] when the session is not `Connected`, has been
    /// stopped, or the outbound task has exited.
    pub fn send_reverse_audio(&self, mut packet: AudioPacket) -> Result<(), ClientError> {
        if !self.accepts_outbound() {
            return Err(ClientError::Disconnected);
        }
        // Reverse capture has no rebuild lifecycle in this API; use one generation per connection.
        packet.generation = 1;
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

    /// Returns `true` when the host advertised `StreamControl` (`;caps=streamctrlv1`).
    pub fn supports_stream_control(&self) -> bool {
        prismadesk_proto::host_supports_stream_control_v1(&self.stats.read().host_gpu_name)
    }

    /// Requests a dynamic bitrate, frame-rate, and chroma budget update from the host.
    ///
    /// Hosts advertising `;caps=streamctrlv1` receive `VideoFeedback::StreamControl`. Older
    /// hosts never receive the unknown enum variant; instead they receive adjusted
    /// `ClientCodecCapabilities` (and `V2` when advertised) carrying the capped refresh rate and
    /// 4:2:0 preference.
    pub fn apply_stream_control(&self, spec: StreamControlSpec) -> Result<(), ClientError> {
        if !self.accepts_outbound() {
            return Err(ClientError::Disconnected);
        }
        let host_gpu_name = self.stats.read().host_gpu_name.clone();
        let messages = build_stream_control_messages(&host_gpu_name, self.base_capabilities, spec);
        self.tx_cmd
            .send(OutboundSessionCmd::ControlBatch(messages))
            .map_err(|_| ClientError::Disconnected)
    }

    /// Returns `true` when the host advertised display reconciliation in `AuthResult`.
    ///
    /// The capability is carried as `prismadesk_proto::DISPLAY_RECONCILE_CAPABILITY_TOKEN`;
    /// hosts may place further `;caps=...` markers before or after it.
    pub fn supports_display_reconciliation(&self) -> bool {
        host_supports_display_reconciliation(&self.stats.read().host_gpu_name)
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
    /// Clears `running`, aborts every stored task handle, disarms the idle watchdog, drops the
    /// session-owned transport handle, sets `stats.state` to `Disconnected`, and emits
    /// `UiEvent::ConnectionStateChanged`. Task cancellation is asynchronous
    /// (`JoinHandle::abort`); this method does not wait for tasks to finish. Calling it more
    /// than once is harmless and re-emits the disconnected event.
    pub fn disconnect(&self) {
        self.running.store(false, Ordering::SeqCst);
        self.idle_watch.lock().disarm();
        let mut tasks = self.tasks.lock();
        // Abort rather than wait: a wedged transport must not keep tasks alive; aborts take
        // effect at the task's next await point.
        for handle in tasks.drain(..) {
            handle.abort();
        }
        // Release the transport and its reliable-control queue once aborted tasks unwind.
        let _ = self.transport.lock().take();
        self.stats.write().state = SessionConnectionState::Disconnected;
        self.callbacks.emit_ui(UiEvent::ConnectionStateChanged {
            state: SessionConnectionState::Disconnected,
            detail: "Session closed".to_string(),
        });
    }

    /// Declares the connection lost after inbound silence exceeded `idle_timeout`.
    ///
    /// Runs on the detached idle watchdog task (never on the timer task), so aborting the
    /// stored background tasks cannot abort the caller. Idempotent: only the first caller that
    /// flips `running` from `true` to `false` performs teardown and emits UI notifications.
    fn handle_connection_lost(&self, idle_timeout: Duration) {
        if !self.running.swap(false, Ordering::SeqCst) {
            return;
        }
        self.idle_watch.lock().disarm();
        {
            let mut tasks = self.tasks.lock();
            for handle in tasks.drain(..) {
                handle.abort();
            }
        }
        // Drop the session-owned transport handle. Once the aborted outbound and inbound tasks
        // unwind and drop their clones, `HybridSessionTransport::drop` aborts TCP relay tasks,
        // the UDP socket closes, and unacknowledged reliable-control entries are freed.
        let _ = self.transport.lock().take();
        let detail = format!(
            "Connection lost: no inbound activity for {:.1}s (idle timeout)",
            idle_timeout.as_secs_f64()
        );
        let snapshot = {
            let mut st = self.stats.write();
            st.state = SessionConnectionState::Failed;
            st.last_failure_detail = Some(detail.clone());
            st.clone()
        };
        warn!(
            session_id = snapshot.session_id,
            idle_timeout_secs = idle_timeout.as_secs_f64(),
            "controller session connection lost: inbound idle timeout expired"
        );
        self.callbacks.emit_ui(UiEvent::ConnectionStateChanged {
            state: SessionConnectionState::Failed,
            detail,
        });
        self.callbacks
            .emit_ui(UiEvent::StatsUpdated { stats: snapshot });
    }
}

/// Stops the session's background tasks without touching statistics or emitting UI events.
///
/// Fallback cleanup when `disconnect` was not called explicitly.
impl Drop for ClientSession {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        for handle in self.tasks.lock().drain(..) {
            handle.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MockOutboundState {
        accepting: bool,
        fail_admissions: std::collections::VecDeque<bool>,
        first_send_failures: std::collections::VecDeque<bool>,
        reject_tracks: std::collections::BTreeSet<u16>,
        attempts: Vec<ControlMessage>,
        accepted: Vec<ControlMessage>,
    }

    /// Returns the video track targeted by a recovery feedback message, if any.
    fn recovery_message_track_id(message: &ControlMessage) -> Option<u16> {
        match message {
            ControlMessage::VideoFeedback(VideoFeedback::InvalidateReferenceFrame {
                track_id,
                ..
            })
            | ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id }) => {
                Some(*track_id)
            }
            _ => None,
        }
    }

    #[derive(Clone, Default)]
    struct MockOutboundTransport {
        state: Arc<Mutex<MockOutboundState>>,
    }

    impl MockOutboundTransport {
        fn admit_message(&self, msg: ControlMessage) -> Result<ControlAdmission, NetError> {
            let mut state = self.state.lock();
            state.attempts.push(msg.clone());
            let rejected = !state.accepting
                || recovery_message_track_id(&msg)
                    .is_some_and(|track_id| state.reject_tracks.contains(&track_id))
                || state.fail_admissions.pop_front().unwrap_or(false);
            if rejected {
                return Err(NetError::Protocol("reliable control queue full".into()));
            }
            state.accepted.push(msg);
            let first_send_result = if state.first_send_failures.pop_front().unwrap_or(false) {
                Err(NetError::Protocol(
                    "initial send failed after admission".into(),
                ))
            } else {
                Ok(())
            };
            Ok(ControlAdmission { first_send_result })
        }
    }

    impl OutboundTransport for MockOutboundTransport {
        fn send_control_owned(
            &self,
            msg: ControlMessage,
        ) -> impl std::future::Future<Output = Result<(), NetError>> + Send {
            async move { self.admit_message(msg)?.first_send_result }
        }

        fn admit_control_for_recovery(
            &self,
            msg: ControlMessage,
        ) -> impl std::future::Future<Output = Result<ControlAdmission, NetError>> + Send {
            async move { self.admit_message(msg) }
        }

        fn send_audio_owned(
            &self,
            _packet: AudioPacket,
        ) -> impl std::future::Future<Output = Result<(), NetError>> + Send {
            async { Ok(()) }
        }
    }

    /// Test transport whose `gate_attempt`-th recovery admission (1-based) waits for a permit before
    /// accepting. Every other admission is accepted immediately.
    #[derive(Clone)]
    struct GatedOutboundTransport {
        state: Arc<Mutex<MockOutboundState>>,
        gate: Arc<tokio::sync::Semaphore>,
        gate_attempt: usize,
    }

    impl GatedOutboundTransport {
        fn new(gate_attempt: usize) -> Self {
            Self {
                state: Arc::new(Mutex::new(MockOutboundState {
                    accepting: true,
                    ..MockOutboundState::default()
                })),
                gate: Arc::new(tokio::sync::Semaphore::new(0)),
                gate_attempt,
            }
        }

        fn attempts(&self) -> Vec<ControlMessage> {
            self.state.lock().attempts.clone()
        }

        fn accepted(&self) -> Vec<ControlMessage> {
            self.state.lock().accepted.clone()
        }
    }

    impl OutboundTransport for GatedOutboundTransport {
        fn send_control_owned(
            &self,
            _msg: ControlMessage,
        ) -> impl std::future::Future<Output = Result<(), NetError>> + Send {
            async { Ok(()) }
        }

        fn admit_control_for_recovery(
            &self,
            msg: ControlMessage,
        ) -> impl std::future::Future<Output = Result<ControlAdmission, NetError>> + Send {
            let state = Arc::clone(&self.state);
            let gate = Arc::clone(&self.gate);
            let gate_attempt = self.gate_attempt;
            async move {
                let attempt = {
                    let mut state = state.lock();
                    state.attempts.push(msg.clone());
                    state.attempts.len()
                };
                if attempt == gate_attempt {
                    let _permit = gate.acquire().await;
                }
                let mut state = state.lock();
                if !state.accepting {
                    return Err(NetError::Protocol("gated admission rejected".into()));
                }
                state.accepted.push(msg);
                Ok(ControlAdmission {
                    first_send_result: Ok(()),
                })
            }
        }

        fn send_audio_owned(
            &self,
            _packet: AudioPacket,
        ) -> impl std::future::Future<Output = Result<(), NetError>> + Send {
            async { Ok(()) }
        }
    }

    async fn wait_for_recovery_completion(
        recovery: &Arc<Mutex<KeyframeRecoveryState>>,
        transport: &MockOutboundTransport,
        expected_messages: usize,
    ) {
        timeout(Duration::from_secs(2), async {
            loop {
                let complete = recovery.lock().by_track.is_empty()
                    && transport.state.lock().accepted.len() >= expected_messages;
                if complete {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed out waiting for persistent keyframe recovery");
    }

    async fn wait_for_condition(mut condition: impl FnMut() -> bool, what: &str) {
        timeout(Duration::from_secs(2), async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }

    fn event_recorder() -> (SessionCallbacks, Arc<Mutex<Vec<UiEvent>>>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let callbacks = SessionCallbacks {
            on_ui_event: Some(Arc::new(move |event| sink.lock().push(event))),
            ..SessionCallbacks::default()
        };
        (callbacks, events)
    }

    fn dispatch_inbound_control(
        message: ControlMessage,
        demuxer: &Arc<Mutex<MultiTrackVideoDemuxer>>,
        keyframe_recovery: &Arc<Mutex<KeyframeRecoveryState>>,
        callbacks: &SessionCallbacks,
    ) {
        let (tx_cmd, _rx_cmd) = mpsc::unbounded_channel();
        ClientSession::handle_inbound_control(
            message,
            demuxer,
            &Arc::default(), // stats
            &Arc::default(), // seamless
            &Arc::default(), // topology
            &Arc::default(), // display_mapping
            &Arc::default(), // clipboard_policy
            &Arc::default(), // pending_clipboard_pull
            &Arc::default(), // rejected_reverse_commands
            &Arc::default(), // rejected_clipboard_payloads
            &Arc::default(), // media_sync_clock
            keyframe_recovery,
            callbacks,
            &Arc::new(Mutex::new(IdleWatch::new(Instant::now()))),
            ClientCodecCapabilitiesSpec::default(),
            &tx_cmd,
        );
    }

    #[test]
    fn privacy_status_caches_only_verified_full_curtain_coverage() {
        use prismadesk_proto::encode_privacy_curtain_coverage;

        let topology = Arc::new(RwLock::new(Some(DisplayTopology {
            displays: Vec::new(),
            privacy_blank_screen: false,
        })));
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let callbacks = SessionCallbacks {
            on_ui_event: Some(Arc::new(move |ev| sink.lock().push(ev))),
            ..SessionCallbacks::default()
        };
        let (tx_cmd, _rx_cmd) = mpsc::unbounded_channel();
        for (wire, active, blank, detailed) in [
            (encode_privacy_curtain_coverage(2, 2), false, true, true), // Hook failure.
            (encode_privacy_curtain_coverage(1, 2), true, false, true),
            (encode_privacy_curtain_coverage(0, 0), true, false, true),
            (encode_privacy_curtain_coverage(2, 2), true, true, true),
            (2, true, false, false),  // Legacy host.
            (0, false, false, false), // Unconfirmed worker.
        ] {
            ClientSession::handle_inbound_control(
                ControlMessage::PrivacyModeStatus {
                    active,
                    curtain_monitors: wire,
                    physical_input_blocked: false,
                    local_speakers_muted: false,
                },
                &Arc::new(Mutex::new(MultiTrackVideoDemuxer::new())),
                &Arc::default(),
                &Arc::default(),
                &topology,
                &Arc::default(),
                &Arc::new(RwLock::new(ClipboardPolicy::Disabled)),
                &Arc::default(),
                &Arc::default(),
                &Arc::default(),
                &Arc::default(),
                &Arc::default(),
                &callbacks,
                &Arc::new(Mutex::new(IdleWatch::new(Instant::now()))),
                ClientCodecCapabilitiesSpec::default(),
                &tx_cmd,
            );
            assert_eq!(
                topology.read().as_ref().unwrap().privacy_blank_screen,
                blank
            );
            let event = events.lock().pop().unwrap();
            assert!(matches!(event, UiEvent::PrivacyModeChanged {
                received_at: Some(_), detailed: verified, ..
            } if verified == detailed));
            assert!(
                !serde_json::to_string(&event)
                    .unwrap()
                    .contains("received_at")
            );
        }
    }

    #[test]
    fn idle_watch_requires_connection_and_activity_prevents_timeout() {
        let t0 = Instant::now();
        let mut watch = IdleWatch::new(t0);
        // Unarmed (not yet Connected): silence never declares the session lost.
        assert!(!watch.poll_timeout(t0 + Duration::from_secs(60), DEFAULT_IDLE_TIMEOUT));

        watch.mark_connected(t0);
        // Inbound events inside the window keep resetting the deadline indefinitely.
        for second in 1..=30 {
            let now = t0 + Duration::from_secs(second);
            watch.on_inbound(now);
            assert!(!watch.poll_timeout(now, DEFAULT_IDLE_TIMEOUT));
        }

        let last = t0 + Duration::from_secs(30);
        assert!(!watch.poll_timeout(last + Duration::from_millis(9_999), DEFAULT_IDLE_TIMEOUT));
        assert!(watch.poll_timeout(last + Duration::from_secs(10), DEFAULT_IDLE_TIMEOUT));
    }

    #[test]
    fn idle_watch_expires_only_once_and_ignores_late_events() {
        let t0 = Instant::now();
        let mut watch = IdleWatch::new(t0);
        watch.mark_connected(t0);

        let deadline = t0 + DEFAULT_IDLE_TIMEOUT;
        assert!(watch.poll_timeout(deadline, DEFAULT_IDLE_TIMEOUT));
        // Latched: repeated polls never fire again.
        assert!(!watch.poll_timeout(deadline + Duration::from_secs(1), DEFAULT_IDLE_TIMEOUT));
        assert!(!watch.poll_timeout(deadline + Duration::from_secs(120), DEFAULT_IDLE_TIMEOUT));
        // Late inbound activity (or a duplicate Connected transition) cannot resurrect it.
        watch.on_inbound(deadline + Duration::from_secs(121));
        watch.mark_connected(deadline + Duration::from_secs(121));
        assert!(!watch.poll_timeout(deadline + Duration::from_secs(360), DEFAULT_IDLE_TIMEOUT));
    }

    #[test]
    fn idle_timeout_is_clamped_to_minimum() {
        assert_eq!(DEFAULT_IDLE_TIMEOUT, Duration::from_secs(10));
        assert_eq!(MIN_IDLE_TIMEOUT, Duration::from_secs(2));
        assert_eq!(clamp_idle_timeout(Duration::ZERO), MIN_IDLE_TIMEOUT);
        assert_eq!(
            clamp_idle_timeout(Duration::from_millis(100)),
            MIN_IDLE_TIMEOUT
        );
        assert_eq!(clamp_idle_timeout(MIN_IDLE_TIMEOUT), MIN_IDLE_TIMEOUT);
        assert_eq!(
            clamp_idle_timeout(Duration::from_secs(10)),
            Duration::from_secs(10)
        );

        // poll_timeout enforces the same floor even when given a sub-minimum request.
        let t0 = Instant::now();
        let mut watch = IdleWatch::new(t0);
        watch.mark_connected(t0);
        assert!(!watch.poll_timeout(t0 + Duration::from_millis(1_999), Duration::from_millis(50)));
        assert!(watch.poll_timeout(t0 + MIN_IDLE_TIMEOUT, Duration::from_millis(50)));
    }

    #[test]
    fn idle_watch_disarm_stops_monitoring() {
        let t0 = Instant::now();
        let mut watch = IdleWatch::new(t0);
        watch.mark_connected(t0);
        watch.disarm();
        assert!(!watch.poll_timeout(t0 + Duration::from_secs(60), DEFAULT_IDLE_TIMEOUT));
    }

    #[test]
    fn clipboard_limit_leaves_transport_protocol_headroom() {
        assert_eq!(
            MAX_CLIPBOARD_PAYLOAD_BYTES,
            prismadesk_net::MAX_FRAGMENTED_MESSAGE_BYTES - 1024
        );
        assert!(MAX_CLIPBOARD_PAYLOAD_BYTES < prismadesk_net::MAX_FRAGMENTED_MESSAGE_BYTES);

        // A maximum accepted PlainText clipboard payload encodes to a ControlMessage whose
        // framed size (ReliableControlHeader + bincode body) stays within the transport limit.
        let max_text = "a".repeat(MAX_CLIPBOARD_PAYLOAD_BYTES);
        let payload = ClipboardPayload::PlainText(max_text);
        assert!(sanitize_clipboard_payload(payload.clone()).is_some());
        let oversized = ClipboardPayload::PlainText("a".repeat(MAX_CLIPBOARD_PAYLOAD_BYTES + 1));
        assert!(sanitize_clipboard_payload(oversized).is_none());

        let encoded =
            prismadesk_proto::encode_bincode(&ControlMessage::Clipboard(payload)).unwrap();
        assert!(
            encoded.len() + prismadesk_net::RELIABLE_CONTROL_HEADER_MAX_LEN
                <= prismadesk_net::MAX_FRAGMENTED_MESSAGE_BYTES,
            "encoded max clipboard {} + worst-case header must fit transport limit {}",
            encoded.len(),
            prismadesk_net::MAX_FRAGMENTED_MESSAGE_BYTES
        );
        let header = prismadesk_proto::encode_bincode(&prismadesk_proto::ReliableControlHeader {
            reliable_seq: 1,
            cumulative_ack: 0,
        })
        .unwrap();
        assert!(header.len() + encoded.len() <= prismadesk_net::MAX_FRAGMENTED_MESSAGE_BYTES);
    }

    #[test]
    fn host_key_mismatch_error_message_leaks_no_key_material() {
        let rendered = ClientError::HostKeyMismatch.to_string();
        assert_eq!(
            rendered,
            "host identity public key does not match the pinned fingerprint"
        );
        assert!(!rendered.contains("0x"));
    }

    #[test]
    fn matching_pinned_host_pubkey_is_accepted_and_exposed_while_mismatch_is_rejected() {
        let key = [0x5a; 32];
        // A matching pin passes verification and yields the observed key recorded on the session.
        assert_eq!(
            verify_signaled_host_pubkey(Some(&key), &key).expect("matching pin accepted"),
            key
        );
        // First-use trust (no pin yet) also exposes the signaling-supplied key for pinning.
        assert_eq!(
            verify_signaled_host_pubkey(None, &key).expect("first-use trust exposes observed key"),
            key
        );
        // A different pinned key aborts before key derivation and never echoes key material.
        let other = [0xa5; 32];
        let err =
            verify_signaled_host_pubkey(Some(&other), &key).expect_err("mismatched pin must fail");
        assert!(matches!(err, ClientError::HostKeyMismatch));
        assert!(!err.to_string().contains("5a5a"));
        assert!(!err.to_string().contains("a5a5"));
    }

    #[test]
    fn client_codec_capabilities_preserve_explicit_420_support_in_v2() {
        let base = ClientCodecCapabilitiesSpec {
            supports_hevc_444_hw: false,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: false,
            supports_hdr10: false,
            max_refresh_hz: 120,
            supports_420: None,
        };

        assert!(matches!(
            base.into_feedback(),
            VideoFeedback::ClientCodecCapabilities {
                max_refresh_hz: 120,
                ..
            }
        ));
        assert!(base.into_extended_feedback().is_none());
        assert!(matches!(
            base.into_v2_feedback(),
            VideoFeedback::ClientCodecCapabilitiesV2 {
                supports_420: Chroma420Caps {
                    h264: true,
                    hevc: false,
                    av1: false,
                },
                ..
            }
        ));

        let native_hevc_without_probe = ClientCodecCapabilitiesSpec {
            supports_hevc_444_hw: true,
            supports_420: None,
            ..base
        };
        assert!(matches!(
            native_hevc_without_probe.into_v2_feedback(),
            VideoFeedback::ClientCodecCapabilitiesV2 {
                supports_420: Chroma420Caps {
                    h264: true,
                    hevc: true,
                    av1: false,
                },
                ..
            }
        ));

        let h264_true = ClientCodecCapabilitiesSpec {
            supports_420: Some(Chroma420Caps {
                h264: true,
                hevc: true,
                av1: false,
            }),
            ..base
        };
        assert!(matches!(
            h264_true.into_feedback(),
            VideoFeedback::ClientCodecCapabilities {
                max_refresh_hz: 120,
                ..
            }
        ));
        assert_eq!(
            h264_true.into_extended_feedback(),
            Some(VideoFeedback::ClientCodecCapabilitiesV2 {
                supports_hevc_444_hw: false,
                supports_av1_444_hw: false,
                supports_dual_nv12_shader: false,
                supports_hdr10: false,
                max_refresh_hz: 120,
                supports_420: Chroma420Caps {
                    h264: true,
                    hevc: true,
                    av1: false,
                },
            })
        );

        let hevc_only = ClientCodecCapabilitiesSpec {
            supports_hevc_444_hw: false,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: false,
            supports_hdr10: false,
            max_refresh_hz: 144,
            supports_420: Some(Chroma420Caps {
                h264: false,
                hevc: true,
                av1: false,
            }),
        };
        assert!(matches!(
            hevc_only.into_feedback(),
            VideoFeedback::ClientCodecCapabilities {
                max_refresh_hz: 144,
                ..
            }
        ));
        let legacy = hevc_only.into_feedback();
        assert!(matches!(
            legacy,
            VideoFeedback::ClientCodecCapabilities {
                max_refresh_hz: 144,
                ..
            }
        ));
        assert_eq!(
            hevc_only.into_extended_feedback(),
            Some(VideoFeedback::ClientCodecCapabilitiesV2 {
                supports_hevc_444_hw: false,
                supports_av1_444_hw: false,
                supports_dual_nv12_shader: false,
                supports_hdr10: false,
                max_refresh_hz: 144,
                supports_420: Chroma420Caps {
                    h264: false,
                    hevc: true,
                    av1: false,
                },
            })
        );
    }

    #[tokio::test]
    async fn outbound_retries_partial_recovery_after_admission_failure_while_idle() {
        let transport = MockOutboundTransport::default();
        {
            let mut state = transport.state.lock();
            state.accepting = true;
            // Invalidate is admitted, RequestKeyframe is rejected before admission, then retried.
            state.fail_admissions = [false, true, false].into();
        }
        let recovery = Arc::new(Mutex::new(KeyframeRecoveryState::default()));
        queue_keyframe_recovery(&recovery, 7, 44, 0);
        let running = Arc::new(AtomicBool::new(true));
        let (tx_cmd, rx_cmd) = mpsc::unbounded_channel();
        let writer = tokio::spawn(run_outbound_writer(
            transport.clone(),
            rx_cmd,
            Arc::clone(&recovery),
            Arc::clone(&running),
        ));

        // Keep the ordinary command channel open but idle: only the fixed retry tick can recover.
        wait_for_recovery_completion(&recovery, &transport, 2).await;
        running.store(false, Ordering::Relaxed);
        drop(tx_cmd);
        writer.await.expect("outbound writer");

        let state = transport.state.lock();
        let accepted = &state.accepted;
        assert_eq!(
            accepted.len(),
            2,
            "only the rejected second message is retried"
        );
        assert_eq!(state.attempts.len(), 3, "one retry occurs on a later tick");
        assert!(matches!(
            accepted[0],
            ControlMessage::VideoFeedback(VideoFeedback::InvalidateReferenceFrame {
                track_id: 7,
                damaged_frame_id: 44,
                ..
            })
        ));
        assert!(matches!(
            accepted[1],
            ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 7 })
        ));
        assert!(matches!(
            state.attempts[2],
            ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 7 })
        ));
    }

    #[tokio::test]
    async fn outbound_does_not_requeue_an_admitted_initial_send_failure() {
        let transport = MockOutboundTransport::default();
        {
            let mut state = transport.state.lock();
            state.accepting = true;
            // Both messages are saved; the first initial send then fails after admission.
            state.first_send_failures = [true, false].into();
        }
        let recovery = Arc::new(Mutex::new(KeyframeRecoveryState::default()));
        queue_keyframe_recovery(&recovery, 8, 55, 0);
        let running = Arc::new(AtomicBool::new(true));
        let (tx_cmd, rx_cmd) = mpsc::unbounded_channel();
        let writer = tokio::spawn(run_outbound_writer(
            transport.clone(),
            rx_cmd,
            Arc::clone(&recovery),
            Arc::clone(&running),
        ));

        wait_for_recovery_completion(&recovery, &transport, 2).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        running.store(false, Ordering::Relaxed);
        drop(tx_cmd);
        writer.await.expect("outbound writer");

        let state = transport.state.lock();
        assert!(recovery.lock().by_track.is_empty());
        assert_eq!(
            state.accepted.len(),
            2,
            "the whole pair is enqueued exactly once"
        );
        assert_eq!(
            state.attempts.len(),
            2,
            "no admitted message is enqueued twice"
        );
        assert!(matches!(
            state.accepted[0],
            ControlMessage::VideoFeedback(VideoFeedback::InvalidateReferenceFrame {
                track_id: 8,
                damaged_frame_id: 55,
                ..
            })
        ));
        assert!(matches!(
            state.accepted[1],
            ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 8 })
        ));
    }

    #[tokio::test]
    async fn outbound_coalesces_repeated_generations_and_sends_only_latest_recovery() {
        let transport = MockOutboundTransport::default();
        let recovery = Arc::new(Mutex::new(KeyframeRecoveryState::default()));
        let running = Arc::new(AtomicBool::new(true));
        let (tx_cmd, rx_cmd) = mpsc::unbounded_channel();
        let writer = tokio::spawn(run_outbound_writer(
            transport.clone(),
            rx_cmd,
            Arc::clone(&recovery),
            Arc::clone(&running),
        ));

        queue_keyframe_recovery(&recovery, 9, 100, 0);
        queue_keyframe_recovery(&recovery, 9, 200, 0);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(transport.state.lock().accepted.is_empty());
        assert_eq!(recovery.lock().by_track.len(), 1);
        assert_eq!(recovery.lock().by_track[&9].damaged_frame_id, 200);

        transport.state.lock().accepting = true;
        wait_for_recovery_completion(&recovery, &transport, 2).await;
        running.store(false, Ordering::Relaxed);
        drop(tx_cmd);
        writer.await.expect("outbound writer");

        let accepted = &transport.state.lock().accepted;
        assert_eq!(accepted.len(), 2, "only the latest generation is admitted");
        assert!(matches!(
            accepted[0],
            ControlMessage::VideoFeedback(VideoFeedback::InvalidateReferenceFrame {
                track_id: 9,
                damaged_frame_id: 200,
                ..
            })
        ));
        assert!(matches!(
            accepted[1],
            ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 9 })
        ));
    }

    #[test]
    fn track_recovery_is_idempotent_and_remove_cancels_pending_before_id_reuse() {
        use prismadesk_proto::{ColorBitDepth, EncodeQualityMode, VideoTrackConfig};

        let demuxer = Arc::new(Mutex::new(MultiTrackVideoDemuxer::new()));
        let events = Arc::new(Mutex::new(Vec::new()));
        let event_sink = Arc::clone(&events);
        let callbacks = SessionCallbacks {
            on_ui_event: Some(Arc::new(move |event| event_sink.lock().push(event))),
            ..SessionCallbacks::default()
        };
        let (tx_cmd, mut rx_cmd) = mpsc::unbounded_channel();
        let keyframe_recovery = Arc::new(Mutex::new(KeyframeRecoveryState::default()));
        let send = |message: ControlMessage| {
            ClientSession::handle_inbound_control(
                message,
                &demuxer,
                &Arc::default(),
                &Arc::default(),
                &Arc::default(),
                &Arc::default(),
                &Arc::default(),
                &Arc::default(),
                &Arc::default(),
                &Arc::default(),
                &Arc::default(),
                &keyframe_recovery,
                &callbacks,
                &Arc::new(Mutex::new(IdleWatch::new(Instant::now()))),
                ClientCodecCapabilitiesSpec::default(),
                &tx_cmd,
            );
        };
        let initial = VideoTrackConfig {
            track_id: 7,
            target_id: 70,
            codec: VideoCodec::Hevc,
            chroma: ChromaFormat::Yuv420,
            bit_depth: ColorBitDepth::Bit8Sdr,
            quality_mode: EncodeQualityMode::AdaptiveWan,
            width: 1920,
            height: 1080,
            target_fps: 60,
            max_bitrate_kbps: 4_000,
            intra_refresh: false,
        };

        send(ControlMessage::ConfigureVideoTrack(initial.clone()));
        assert_eq!(events.lock().len(), 1);
        assert!(
            rx_cmd.try_recv().is_err(),
            "initial configuration needs no recovery"
        );
        send(ControlMessage::ConfigureVideoTrack(initial));
        assert_eq!(
            events.lock().len(),
            1,
            "duplicate announcement is idempotent"
        );
        assert!(rx_cmd.try_recv().is_err(), "duplicate requests no keyframe");

        let changed = VideoTrackConfig {
            target_id: 71,
            ..demuxer.lock().track_config(7).expect("current config")
        };
        send(ControlMessage::ConfigureVideoTrack(changed.clone()));
        assert_eq!(
            events.lock().len(),
            2,
            "a real change starts a new generation"
        );
        assert!(
            rx_cmd.try_recv().is_err(),
            "recovery persists independently of the ordinary command FIFO"
        );
        let pending = keyframe_recovery.lock();
        assert_eq!(pending.by_track.len(), 1);
        assert_eq!(pending.by_track[&7].damaged_frame_id, 0);
        assert_eq!(pending.by_track[&7].last_good_frame_id, 0);
        let old_request_id = pending.by_track[&7].request_id;
        drop(pending);

        send(ControlMessage::RemoveVideoTrack { track_id: 7 });
        assert!(keyframe_recovery.lock().by_track.is_empty());
        let reused = VideoTrackConfig {
            target_id: 72,
            ..changed.clone()
        };
        send(ControlMessage::ConfigureVideoTrack(reused.clone()));
        assert!(
            keyframe_recovery.lock().by_track.is_empty(),
            "reusing the id starts cleanly without the removed request"
        );
        let reused_changed = VideoTrackConfig {
            target_id: 73,
            ..reused
        };
        send(ControlMessage::ConfigureVideoTrack(reused_changed));
        let pending = keyframe_recovery.lock();
        assert_eq!(pending.by_track.len(), 1);
        assert!(pending.by_track[&7].request_id > old_request_id);
    }

    fn test_track_config(track_id: u16) -> prismadesk_proto::VideoTrackConfig {
        use prismadesk_proto::{ColorBitDepth, EncodeQualityMode, VideoTrackConfig};
        VideoTrackConfig {
            track_id,
            target_id: u64::from(track_id) * 10,
            codec: VideoCodec::Hevc,
            chroma: ChromaFormat::Yuv444Native,
            bit_depth: ColorBitDepth::Bit8Sdr,
            quality_mode: EncodeQualityMode::VisualLossless444,
            width: 1920,
            height: 1080,
            target_fps: 60,
            max_bitrate_kbps: 20_000,
            intra_refresh: false,
        }
    }

    #[test]
    fn configure_video_track_releases_demuxer_lock_before_ui_callback() {
        let demuxer = Arc::new(Mutex::new(MultiTrackVideoDemuxer::new()));
        let callback_demuxer = Arc::clone(&demuxer);
        let checks = Arc::new(Mutex::new(Vec::new()));
        let checks_sink = Arc::clone(&checks);
        let callbacks = SessionCallbacks {
            on_ui_event: Some(Arc::new(move |event| {
                let UiEvent::VideoTrackConfigured {
                    track_id,
                    reset_decoder,
                } = event
                else {
                    return;
                };
                // Public readers (`track_config` / `active_track_ids`) take the same
                // non-reentrant demuxer mutex. try_lock turns a still-held lock into an immediate
                // test failure instead of hanging the test thread in a reentrant deadlock.
                let guard = callback_demuxer
                    .try_lock()
                    .expect("demuxer lock must be released before UI callbacks run");
                let active = guard.active_track_ids();
                let config_present = guard.track_config(track_id).is_some();
                drop(guard);
                checks_sink
                    .lock()
                    .push((active, config_present, reset_decoder));
            })),
            ..SessionCallbacks::default()
        };
        let recovery = Arc::new(Mutex::new(KeyframeRecoveryState::default()));
        dispatch_inbound_control(
            ControlMessage::ConfigureVideoTrack(test_track_config(7)),
            &demuxer,
            &recovery,
            &callbacks,
        );
        let checks = checks.lock();
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].0, vec![7]);
        assert!(checks[0].1);
        assert!(
            !checks[0].2,
            "a freshly started track configuration must not reset the decoder"
        );
    }

    #[test]
    fn first_compatible_takeover_notifies_once_and_duplicates_stay_silent() {
        use crate::video_pipeline::encode_format_tag;
        use prismadesk_net::FecVideoPacketizer;

        let demuxer = Arc::new(Mutex::new(MultiTrackVideoDemuxer::new()));
        // Media arrives before its reliable configuration and is delivered with the demuxer's
        // unconfigured default dimensions, creating the implicit generation 0 lifecycle.
        let packetizer = FecVideoPacketizer::new(0);
        let shards = packetizer
            .packetize_frame(
                7,
                0,
                1,
                true,
                false,
                700,
                encode_format_tag(VideoCodec::Hevc, ChromaFormat::Yuv444Native),
                &[0x11; 128],
            )
            .expect("packetize media-first frame");
        {
            let mut guard = demuxer.lock();
            let mut delivered = 0;
            for shard in shards {
                delivered += guard
                    .push_shard(1000, 1800, shard.header, shard.payload)
                    .expect("push media-first shard")
                    .frames
                    .len();
            }
            assert_eq!(delivered, 1);
            assert!(guard.track_config(7).is_none());
        }
        let (callbacks, events) = event_recorder();
        let recovery = Arc::new(Mutex::new(KeyframeRecoveryState::default()));
        // A decoder callback may already have queued recovery in generation 0; the compatible
        // takeover must keep that pending request intact.
        assert!(queue_keyframe_recovery(&recovery, 7, 12, 0));
        let pending_before = *recovery
            .lock()
            .by_track
            .get(&7)
            .expect("media-first pending");
        let config = test_track_config(7);

        dispatch_inbound_control(
            ControlMessage::ConfigureVideoTrack(config.clone()),
            &demuxer,
            &recovery,
            &callbacks,
        );
        assert_eq!(
            events.lock().len(),
            1,
            "first compatible takeover notifies once"
        );
        {
            let recorded = events.lock();
            assert!(matches!(
                recorded.as_slice(),
                [UiEvent::VideoTrackConfigured {
                    track_id: 7,
                    reset_decoder: false,
                }]
            ));
        }
        {
            let guard = recovery.lock();
            assert_eq!(
                guard.lifecycles.get(&7),
                Some(&TrackRecoveryLifecycle::Bound { generation: 0 })
            );
            let pending = guard.by_track.get(&7).expect("pending preserved");
            assert_eq!(pending.request_id, pending_before.request_id);
            assert_eq!(pending.generation, 0);
        }

        // Exact duplicates stay silent and keep the bound generation.
        dispatch_inbound_control(
            ControlMessage::ConfigureVideoTrack(config.clone()),
            &demuxer,
            &recovery,
            &callbacks,
        );
        dispatch_inbound_control(
            ControlMessage::ConfigureVideoTrack(config.clone()),
            &demuxer,
            &recovery,
            &callbacks,
        );
        assert_eq!(
            events.lock().len(),
            1,
            "duplicate announcements must not notify"
        );

        // Half-admitted recovery progress from the old lifecycle must not survive a restart.
        recovery
            .lock()
            .by_track
            .get_mut(&7)
            .expect("pending before restart")
            .invalidate_admitted = true;
        let changed = prismadesk_proto::VideoTrackConfig {
            target_id: 71,
            ..config
        };
        dispatch_inbound_control(
            ControlMessage::ConfigureVideoTrack(changed.clone()),
            &demuxer,
            &recovery,
            &callbacks,
        );
        assert_eq!(events.lock().len(), 2, "restart notifies a new generation");
        {
            let recorded = events.lock();
            assert!(matches!(
                recorded.as_slice(),
                [
                    UiEvent::VideoTrackConfigured {
                        track_id: 7,
                        reset_decoder: false,
                    },
                    UiEvent::VideoTrackConfigured {
                        track_id: 7,
                        reset_decoder: true,
                    },
                ]
            ));
        }
        {
            let guard = recovery.lock();
            assert!(matches!(
                guard.lifecycles.get(&7),
                Some(TrackRecoveryLifecycle::Bound { generation }) if *generation != 0
            ));
            let pending = guard.by_track.get(&7).expect("restart queues recovery");
            assert_ne!(pending.generation, pending_before.generation);
            assert_ne!(pending.request_id, pending_before.request_id);
            assert!(
                !pending.invalidate_admitted,
                "new generation starts unadmitted"
            );
            assert!(!pending.keyframe_admitted);
        }
        dispatch_inbound_control(
            ControlMessage::ConfigureVideoTrack(changed),
            &demuxer,
            &recovery,
            &callbacks,
        );
        assert_eq!(
            events.lock().len(),
            2,
            "duplicate changed announcement stays silent"
        );
    }

    #[test]
    fn removed_track_rejects_late_recovery_until_reconfigured() {
        let demuxer = Arc::new(Mutex::new(MultiTrackVideoDemuxer::new()));
        let (callbacks, events) = event_recorder();
        let recovery = Arc::new(Mutex::new(KeyframeRecoveryState::default()));
        let config = test_track_config(7);
        dispatch_inbound_control(
            ControlMessage::ConfigureVideoTrack(config.clone()),
            &demuxer,
            &recovery,
            &callbacks,
        );
        assert!(queue_keyframe_recovery(&recovery, 7, 44, 0));
        let (first_generation, first_request_id) = {
            let mut guard = recovery.lock();
            let pending = guard.by_track.get_mut(&7).expect("pending recovery");
            pending.invalidate_admitted = true;
            (pending.generation, pending.request_id)
        };

        dispatch_inbound_control(
            ControlMessage::RemoveVideoTrack { track_id: 7 },
            &demuxer,
            &recovery,
            &callbacks,
        );
        assert!(recovery.lock().by_track.is_empty());
        assert_eq!(
            recovery.lock().lifecycles.get(&7),
            Some(&TrackRecoveryLifecycle::Removed)
        );
        // Late decoder callbacks must not re-register recovery for a removed lifecycle.
        assert!(!queue_keyframe_recovery(&recovery, 7, 44, 0));
        assert!(!queue_keyframe_recovery(&recovery, 7, 99, 0));
        assert!(recovery.lock().by_track.is_empty());
        assert_eq!(
            events
                .lock()
                .iter()
                .filter(|event| matches!(event, UiEvent::VideoTrackRemoved { track_id: 7 }))
                .count(),
            1
        );

        // Reconfiguring the reused id revives it with a distinct generation and clean state.
        let reused = prismadesk_proto::VideoTrackConfig {
            target_id: 80,
            ..config
        };
        dispatch_inbound_control(
            ControlMessage::ConfigureVideoTrack(reused),
            &demuxer,
            &recovery,
            &callbacks,
        );
        {
            let guard = recovery.lock();
            assert!(matches!(
                guard.lifecycles.get(&7),
                Some(TrackRecoveryLifecycle::Bound { generation }) if *generation != first_generation
            ));
            assert!(
                guard.by_track.is_empty(),
                "configuration start does not revive old pending"
            );
        }
        assert!(queue_keyframe_recovery(&recovery, 7, 44, 0));
        {
            let guard = recovery.lock();
            let pending = guard.by_track.get(&7).expect("new lifecycle pending");
            assert_ne!(pending.generation, first_generation);
            assert_ne!(pending.request_id, first_request_id);
            assert!(!pending.invalidate_admitted);
            assert!(!pending.keyframe_admitted);
        }
    }

    #[test]
    fn repeated_same_recovery_need_preserves_half_admission_progress() {
        let recovery = Arc::new(Mutex::new(KeyframeRecoveryState::default()));
        assert!(queue_keyframe_recovery(&recovery, 7, 44, 9));
        let first_request_id = {
            let mut guard = recovery.lock();
            let pending = guard.by_track.get_mut(&7).expect("pending");
            pending.invalidate_admitted = true;
            pending.request_id
        };
        // Re-registering the identical unfinished need keeps identity and the admitted half.
        assert!(queue_keyframe_recovery(&recovery, 7, 44, 9));
        {
            let guard = recovery.lock();
            let pending = guard.by_track.get(&7).expect("pending");
            assert_eq!(pending.request_id, first_request_id);
            assert!(pending.invalidate_admitted);
            assert!(!pending.keyframe_admitted);
        }
        // A different damaged frame is a genuinely new generation of recovery.
        assert!(queue_keyframe_recovery(&recovery, 7, 45, 9));
        {
            let guard = recovery.lock();
            let pending = guard.by_track.get(&7).expect("pending");
            assert_ne!(pending.request_id, first_request_id);
            assert!(!pending.invalidate_admitted);
            assert!(!pending.keyframe_admitted);
        }
    }

    #[tokio::test]
    async fn outbound_preserves_half_admitted_progress_across_reregistration() {
        let transport = MockOutboundTransport::default();
        transport.state.lock().accepting = true;
        let recovery = Arc::new(Mutex::new(KeyframeRecoveryState::default()));
        assert!(queue_keyframe_recovery(&recovery, 7, 44, 0));
        let first_request_id = {
            let mut guard = recovery.lock();
            let pending = guard.by_track.get_mut(&7).expect("pending");
            pending.invalidate_admitted = true;
            pending.request_id
        };
        // Re-register the same unfinished need before the writer admits its second half.
        assert!(queue_keyframe_recovery(&recovery, 7, 44, 0));
        {
            let guard = recovery.lock();
            let pending = guard.by_track.get(&7).expect("pending");
            assert_eq!(pending.request_id, first_request_id);
            assert!(pending.invalidate_admitted);
        }
        let running = Arc::new(AtomicBool::new(true));
        let (tx_cmd, rx_cmd) = mpsc::unbounded_channel();
        let writer = tokio::spawn(run_outbound_writer(
            transport.clone(),
            rx_cmd,
            Arc::clone(&recovery),
            Arc::clone(&running),
        ));
        wait_for_recovery_completion(&recovery, &transport, 1).await;
        running.store(false, Ordering::Relaxed);
        drop(tx_cmd);
        writer.await.expect("outbound writer");

        let state = transport.state.lock();
        assert_eq!(
            state.attempts.len(),
            1,
            "the admitted invalidation must not repeat"
        );
        assert_eq!(state.accepted.len(), 1);
        assert!(matches!(
            state.accepted[0],
            ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 7 })
        ));
    }

    #[tokio::test]
    async fn recovery_round_is_bounded_and_round_robins_past_a_failing_track() {
        let transport = MockOutboundTransport::default();
        {
            let mut state = transport.state.lock();
            state.accepting = true;
            state.reject_tracks.insert(1);
        }
        let recovery = Arc::new(Mutex::new(KeyframeRecoveryState::default()));
        for track_id in [1u16, 2, 3] {
            assert!(queue_keyframe_recovery(
                &recovery,
                track_id,
                10 + u32::from(track_id),
                0
            ));
        }

        // Round one touches at most KEYFRAME_RECOVERY_MAX_TRACKS_PER_ROUND tracks (1 and 2).
        flush_keyframe_recoveries(&transport, &recovery).await;
        {
            let state = transport.state.lock();
            assert!(
                state.attempts.len() <= KEYFRAME_RECOVERY_MAX_TRACKS_PER_ROUND * 2,
                "a round performs bounded admission work"
            );
            assert_eq!(
                state.attempts.len(),
                3,
                "track 1 fails its first half; track 2 uses two"
            );
            assert!(
                state
                    .accepted
                    .iter()
                    .all(|message| recovery_message_track_id(message) != Some(3)),
                "track 3 must wait for the next round"
            );
            assert_eq!(
                state
                    .accepted
                    .iter()
                    .filter(|message| recovery_message_track_id(message) == Some(2))
                    .count(),
                2
            );
        }
        {
            let guard = recovery.lock();
            let pending: Vec<u16> = guard.by_track.keys().copied().collect();
            assert_eq!(pending, vec![1, 3]);
            assert_eq!(guard.round_robin_cursor, Some(2));
        }

        // Round two resumes after track 2, so track 3 is served while track 1 keeps failing.
        flush_keyframe_recoveries(&transport, &recovery).await;
        {
            let state = transport.state.lock();
            assert_eq!(
                state.attempts.len(),
                6,
                "round two retries track 1 once and completes track 3"
            );
            assert!(
                state
                    .accepted
                    .iter()
                    .all(|message| recovery_message_track_id(message) != Some(1))
            );
            assert_eq!(
                state
                    .accepted
                    .iter()
                    .filter(|message| recovery_message_track_id(message) == Some(3))
                    .count(),
                2
            );
        }
        {
            let guard = recovery.lock();
            let pending: Vec<u16> = guard.by_track.keys().copied().collect();
            assert_eq!(pending, vec![1]);
        }
    }

    #[tokio::test]
    async fn stale_snapshot_is_skipped_after_removal_while_earlier_track_admission_awaits() {
        let transport = GatedOutboundTransport::new(1);
        let recovery = Arc::new(Mutex::new(KeyframeRecoveryState::default()));
        assert!(queue_keyframe_recovery(&recovery, 1, 11, 0));
        assert!(queue_keyframe_recovery(&recovery, 7, 44, 0));
        let demuxer = Arc::new(Mutex::new(MultiTrackVideoDemuxer::new()));
        let callbacks = SessionCallbacks::default();
        let running = Arc::new(AtomicBool::new(true));
        let (tx_cmd, rx_cmd) = mpsc::unbounded_channel();
        let writer = tokio::spawn(run_outbound_writer(
            transport.clone(),
            rx_cmd,
            Arc::clone(&recovery),
            Arc::clone(&running),
        ));
        wait_for_condition(
            || transport.attempts().len() == 1,
            "track 1 admission to enter gate",
        )
        .await;
        // Remove track 7 while track 1's invalidation admission is awaited in the same round.
        dispatch_inbound_control(
            ControlMessage::RemoveVideoTrack { track_id: 7 },
            &demuxer,
            &recovery,
            &callbacks,
        );
        transport.gate.add_permits(1);
        wait_for_condition(
            || recovery.lock().by_track.is_empty(),
            "track 1 recovery completion",
        )
        .await;
        // Give later retry ticks a chance to expose any stale track 7 admission.
        tokio::time::sleep(Duration::from_millis(150)).await;
        running.store(false, Ordering::Relaxed);
        drop(tx_cmd);
        writer.await.expect("outbound writer");

        let attempts = transport.attempts();
        assert_eq!(
            attempts.len(),
            2,
            "the removed track snapshot is never admitted"
        );
        assert!(
            attempts
                .iter()
                .all(|message| recovery_message_track_id(message) == Some(1))
        );
        let accepted = transport.accepted();
        assert_eq!(accepted.len(), 2);
        assert!(matches!(
            accepted[0],
            ControlMessage::VideoFeedback(VideoFeedback::InvalidateReferenceFrame {
                track_id: 1,
                damaged_frame_id: 11,
                ..
            })
        ));
        assert!(matches!(
            accepted[1],
            ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 1 })
        ));
    }

    #[tokio::test]
    async fn removed_track_skips_unadmitted_keyframe_half_after_invalidation_is_accepted() {
        let transport = GatedOutboundTransport::new(1);
        let recovery = Arc::new(Mutex::new(KeyframeRecoveryState::default()));
        assert!(queue_keyframe_recovery(&recovery, 7, 44, 0));
        let demuxer = Arc::new(Mutex::new(MultiTrackVideoDemuxer::new()));
        let callbacks = SessionCallbacks::default();
        let running = Arc::new(AtomicBool::new(true));
        let (tx_cmd, rx_cmd) = mpsc::unbounded_channel();
        let writer = tokio::spawn(run_outbound_writer(
            transport.clone(),
            rx_cmd,
            Arc::clone(&recovery),
            Arc::clone(&running),
        ));
        wait_for_condition(
            || transport.attempts().len() == 1,
            "invalidation admission to enter gate",
        )
        .await;
        // The invalidation is already inside the transport when removal arrives; that message
        // cannot be withdrawn, but its unadmitted keyframe half must not be sent.
        dispatch_inbound_control(
            ControlMessage::RemoveVideoTrack { track_id: 7 },
            &demuxer,
            &recovery,
            &callbacks,
        );
        transport.gate.add_permits(1);
        wait_for_condition(
            || transport.accepted().len() == 1,
            "in-flight invalidation acceptance",
        )
        .await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        running.store(false, Ordering::Relaxed);
        drop(tx_cmd);
        writer.await.expect("outbound writer");

        let attempts = transport.attempts();
        assert_eq!(attempts.len(), 1, "the unadmitted keyframe half is skipped");
        let accepted = transport.accepted();
        assert_eq!(
            accepted.len(),
            1,
            "only the in-flight invalidation was accepted"
        );
        assert!(matches!(
            accepted[0],
            ControlMessage::VideoFeedback(VideoFeedback::InvalidateReferenceFrame {
                track_id: 7,
                damaged_frame_id: 44,
                ..
            })
        ));
        assert!(recovery.lock().by_track.is_empty());
    }

    #[tokio::test]
    async fn replacement_during_admission_skips_stale_snapshot_and_admits_only_new_need() {
        let transport = GatedOutboundTransport::new(1);
        let recovery = Arc::new(Mutex::new(KeyframeRecoveryState::default()));
        assert!(queue_keyframe_recovery(&recovery, 1, 11, 0));
        assert!(queue_keyframe_recovery(&recovery, 7, 44, 0));
        let running = Arc::new(AtomicBool::new(true));
        let (tx_cmd, rx_cmd) = mpsc::unbounded_channel();
        let writer = tokio::spawn(run_outbound_writer(
            transport.clone(),
            rx_cmd,
            Arc::clone(&recovery),
            Arc::clone(&running),
        ));
        wait_for_condition(
            || transport.attempts().len() == 1,
            "track 1 admission to enter gate",
        )
        .await;
        // Replace track 7's pending need while the earlier track's snapshot is still in flight.
        assert!(queue_keyframe_recovery(&recovery, 7, 200, 0));
        transport.gate.add_permits(1);
        wait_for_condition(
            || recovery.lock().by_track.is_empty(),
            "all recoveries complete",
        )
        .await;
        running.store(false, Ordering::Relaxed);
        drop(tx_cmd);
        writer.await.expect("outbound writer");

        let accepted = transport.accepted();
        assert_eq!(accepted.len(), 4);
        assert!(
            !accepted.iter().any(|message| matches!(
                message,
                ControlMessage::VideoFeedback(VideoFeedback::InvalidateReferenceFrame {
                    track_id: 7,
                    damaged_frame_id: 44,
                    ..
                })
            )),
            "the stale replacement snapshot must never be admitted"
        );
        let track_seven: Vec<&ControlMessage> = accepted
            .iter()
            .filter(|message| recovery_message_track_id(message) == Some(7))
            .collect();
        assert_eq!(track_seven.len(), 2);
        assert!(matches!(
            track_seven[0],
            ControlMessage::VideoFeedback(VideoFeedback::InvalidateReferenceFrame {
                track_id: 7,
                damaged_frame_id: 200,
                last_good_frame_id: 0,
            })
        ));
        assert!(matches!(
            track_seven[1],
            ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 7 })
        ));
    }

    #[test]
    fn auth_rejection_after_authentication_is_host_termination_but_handshake_rejection_is_not() {
        let send = |message: ControlMessage,
                    stats: &Arc<RwLock<SessionStats>>,
                    events: &Arc<Mutex<Vec<UiEvent>>>| {
            let sink = Arc::clone(events);
            let callbacks = SessionCallbacks {
                on_ui_event: Some(Arc::new(move |ev| sink.lock().push(ev))),
                ..SessionCallbacks::default()
            };
            let (tx_cmd, _rx_cmd) = mpsc::unbounded_channel();
            ClientSession::handle_inbound_control(
                message,
                &Arc::new(Mutex::new(MultiTrackVideoDemuxer::new())),
                stats,
                &Arc::default(), // seamless
                &Arc::default(), // topology
                &Arc::default(), // display_mapping
                &Arc::default(), // clipboard_policy
                &Arc::default(), // pending_clipboard_pull
                &Arc::default(), // rejected_reverse_commands
                &Arc::default(), // rejected_clipboard_payloads
                &Arc::default(), // media_sync_clock
                &Arc::default(), // keyframe_recovery
                &callbacks,
                &Arc::new(Mutex::new(IdleWatch::new(Instant::now()))),
                ClientCodecCapabilitiesSpec::default(),
                &tx_cmd,
            );
        };

        let handshake_stats = Arc::new(RwLock::new(SessionStats {
            state: SessionConnectionState::Authenticating,
            ..SessionStats::default()
        }));
        let handshake_events = Arc::new(Mutex::new(Vec::new()));
        send(
            ControlMessage::AuthResult {
                accepted: false,
                reason: "invalid access password".into(),
                host_gpu_name: String::new(),
                topology: None,
            },
            &handshake_stats,
            &handshake_events,
        );
        let handshake_snapshot = handshake_stats.read().clone();
        assert_eq!(handshake_snapshot.state, SessionConnectionState::Failed);
        assert_eq!(
            handshake_snapshot.last_failure_detail.as_deref(),
            Some("Authentication rejected: invalid access password")
        );
        match handshake_events.lock().pop().expect("rejection event") {
            UiEvent::ConnectionStateChanged { state, detail } => {
                assert_eq!(state, SessionConnectionState::Failed);
                assert_eq!(detail, "Authentication rejected: invalid access password");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let session_stats = Arc::new(RwLock::new(SessionStats {
            state: SessionConnectionState::Authenticating,
            ..SessionStats::default()
        }));
        let session_events = Arc::new(Mutex::new(Vec::new()));
        send(
            ControlMessage::AuthResult {
                accepted: true,
                reason: String::new(),
                host_gpu_name: "Test GPU".into(),
                topology: None,
            },
            &session_stats,
            &session_events,
        );
        assert_eq!(
            session_stats.read().state,
            SessionConnectionState::Connected
        );
        assert_eq!(session_stats.read().last_failure_detail, None);
        send(
            ControlMessage::AuthResult {
                accepted: false,
                reason: "host capture/encode failed: encoder initialization failed".into(),
                host_gpu_name: String::new(),
                topology: None,
            },
            &session_stats,
            &session_events,
        );
        let session_snapshot = session_stats.read().clone();
        assert_eq!(session_snapshot.state, SessionConnectionState::Failed);
        assert_eq!(
            session_snapshot.last_failure_detail.as_deref(),
            Some(
                "Host terminated the session: host capture/encode failed: encoder initialization failed"
            )
        );
        match session_events.lock().pop().expect("termination event") {
            UiEvent::ConnectionStateChanged { state, detail } => {
                assert_eq!(state, SessionConnectionState::Failed);
                assert_eq!(
                    detail,
                    "Host terminated the session: host capture/encode failed: encoder initialization failed"
                );
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(session_events.lock().iter().any(|event| matches!(
            event,
            UiEvent::ConnectionStateChanged {
                state: SessionConnectionState::Connected,
                ..
            }
        )));
    }

    #[test]
    fn auth_failure_publishes_detail_before_emitting_failed_event() {
        let run = |pre_authenticated: bool, reason: &str, expected_detail: &str| {
            let stats = Arc::new(RwLock::new(SessionStats {
                state: if pre_authenticated {
                    SessionConnectionState::Connected
                } else {
                    SessionConnectionState::Authenticating
                },
                ..SessionStats::default()
            }));
            let observed = Arc::new(Mutex::new(Vec::new()));
            let callback_stats = Arc::clone(&stats);
            let callback_observed = Arc::clone(&observed);
            let callbacks = SessionCallbacks {
                on_ui_event: Some(Arc::new(move |ev| {
                    callback_observed
                        .lock()
                        .push((callback_stats.read().clone(), ev));
                })),
                ..SessionCallbacks::default()
            };
            let (tx_cmd, _rx_cmd) = mpsc::unbounded_channel();
            ClientSession::handle_inbound_control(
                ControlMessage::AuthResult {
                    accepted: false,
                    reason: reason.into(),
                    host_gpu_name: String::new(),
                    topology: None,
                },
                &Arc::new(Mutex::new(MultiTrackVideoDemuxer::new())),
                &stats,
                &Arc::default(), // seamless
                &Arc::default(), // topology
                &Arc::default(), // display_mapping
                &Arc::default(), // clipboard_policy
                &Arc::default(), // pending_clipboard_pull
                &Arc::default(), // rejected_reverse_commands
                &Arc::default(), // rejected_clipboard_payloads
                &Arc::default(), // media_sync_clock
                &Arc::default(), // keyframe_recovery
                &callbacks,
                &Arc::new(Mutex::new(IdleWatch::new(Instant::now()))),
                ClientCodecCapabilitiesSpec::default(),
                &tx_cmd,
            );
            let snapshot = stats.read().clone();
            assert_eq!(snapshot.state, SessionConnectionState::Failed);
            assert_eq!(
                snapshot.last_failure_detail.as_deref(),
                Some(expected_detail)
            );
            let events = observed.lock();
            assert_eq!(events.len(), 1);
            let (state_at_event, event) = &events[0];
            assert_eq!(state_at_event.state, SessionConnectionState::Failed);
            assert_eq!(
                state_at_event.last_failure_detail.as_deref(),
                Some(expected_detail),
                "failure detail must be visible before the Failed event fires"
            );
            match event {
                UiEvent::ConnectionStateChanged { state, detail } => {
                    assert_eq!(*state, SessionConnectionState::Failed);
                    assert_eq!(detail, expected_detail);
                }
                other => panic!("unexpected event: {other:?}"),
            }
        };

        run(
            false,
            "host capture/encode failed: encoder initialization failed",
            "Authentication rejected: host capture/encode failed: encoder initialization failed",
        );
        run(
            true,
            "video track 1 (display 0) configuration failed: encoder unavailable",
            "Host terminated the session: video track 1 (display 0) configuration failed: encoder unavailable",
        );
    }

    #[test]
    fn accepted_auth_sends_legacy_then_v2_only_for_exact_host_marker() {
        let capabilities = ClientCodecCapabilitiesSpec {
            supports_hevc_444_hw: false,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: false,
            supports_hdr10: false,
            max_refresh_hz: 144,
            supports_420: Some(Chroma420Caps {
                h264: false,
                hevc: true,
                av1: false,
            }),
        };
        let send = |accepted: bool,
                    host_gpu_name: &str,
                    capabilities: ClientCodecCapabilitiesSpec|
         -> (SessionStats, Vec<ControlMessage>) {
            let stats = Arc::new(RwLock::new(SessionStats {
                state: SessionConnectionState::Authenticating,
                ..SessionStats::default()
            }));
            let events = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&events);
            let callbacks = SessionCallbacks {
                on_ui_event: Some(Arc::new(move |ev| sink.lock().push(ev))),
                ..SessionCallbacks::default()
            };
            let (tx_cmd, mut rx_cmd) = mpsc::unbounded_channel();
            ClientSession::handle_inbound_control(
                ControlMessage::AuthResult {
                    accepted,
                    reason: if accepted {
                        String::new()
                    } else {
                        "rejected".into()
                    },
                    host_gpu_name: host_gpu_name.into(),
                    topology: None,
                },
                &Arc::new(Mutex::new(MultiTrackVideoDemuxer::new())),
                &stats,
                &Arc::default(),
                &Arc::default(),
                &Arc::default(),
                &Arc::default(),
                &Arc::default(),
                &Arc::default(),
                &Arc::default(),
                &Arc::default(),
                &Arc::default(),
                &callbacks,
                &Arc::new(Mutex::new(IdleWatch::new(Instant::now()))),
                capabilities,
                &tx_cmd,
            );
            let mut queued = Vec::new();
            while let Ok(cmd) = rx_cmd.try_recv() {
                match cmd {
                    OutboundSessionCmd::Control(msg) => queued.push(msg),
                    OutboundSessionCmd::ControlBatch(messages) => queued.extend(messages),
                    _ => panic!("unexpected non-control command in capability test"),
                }
            }
            (stats.read().clone(), queued)
        };

        // No marker: exactly the legacy capability is sent, even without H.264 4:2:0 support.
        let (legacy_stats, queued) = send(true, "Test GPU", capabilities);
        assert_eq!(legacy_stats.state, SessionConnectionState::Connected);
        assert_eq!(queued.len(), 1);
        assert!(matches!(
            queued.first(),
            Some(ControlMessage::VideoFeedback(
                VideoFeedback::ClientCodecCapabilities { .. }
            ))
        ));

        // Rejected auth with the marker must not queue anything.
        let (rejected_stats, queued) = send(false, "Test GPU;caps=420v2", capabilities);
        assert_eq!(rejected_stats.state, SessionConnectionState::Failed);
        assert!(queued.is_empty(), "rejected auth must not queue V2");

        // Exact marker + no H.264 support: legacy first, then V2 with the explicit probe values.
        let (marked_stats, queued) = send(true, "Test GPU;caps=420v2", capabilities);
        assert_eq!(marked_stats.state, SessionConnectionState::Connected);
        assert_eq!(queued.len(), 2);
        assert!(matches!(
            queued.first(),
            Some(ControlMessage::VideoFeedback(
                VideoFeedback::ClientCodecCapabilities { .. }
            ))
        ));
        assert!(matches!(
            queued.get(1),
            Some(ControlMessage::VideoFeedback(
                VideoFeedback::ClientCodecCapabilitiesV2 {
                    supports_420,
                    max_refresh_hz: 144,
                    ..
                }
            )) if !supports_420.h264 && supports_420.hevc
        ));

        // Similar strings are not the capability token and must all select legacy only.
        for host_gpu_name in [
            "Test GPU;caps=420v20",
            "Test GPU;caps=420v2-beta",
            "Test GPU;420v2",
            "Test GPU;notcaps=420v2",
            "Test GPU;caps=420v20;caps=420v2-beta",
        ] {
            let (_, queued) = send(true, host_gpu_name, capabilities);
            assert_eq!(queued.len(), 1, "{host_gpu_name}");
            assert!(
                matches!(
                    queued.first(),
                    Some(ControlMessage::VideoFeedback(
                        VideoFeedback::ClientCodecCapabilities { .. }
                    ))
                ),
                "{host_gpu_name}"
            );
        }

        // Exact marker + H.264 support still appends V2 after legacy.
        let h264_capable = ClientCodecCapabilitiesSpec {
            supports_420: Some(Chroma420Caps {
                h264: true,
                hevc: true,
                av1: false,
            }),
            ..capabilities
        };
        let (_, queued) = send(true, "Test GPU;caps=420v2", h264_capable);
        assert_eq!(queued.len(), 2);
        assert!(matches!(
            queued.first(),
            Some(ControlMessage::VideoFeedback(
                VideoFeedback::ClientCodecCapabilities { .. }
            ))
        ));
        assert!(matches!(
            queued.get(1),
            Some(ControlMessage::VideoFeedback(
                VideoFeedback::ClientCodecCapabilitiesV2 {
                    supports_420,
                    ..
                }
            )) if supports_420.h264 && supports_420.hevc
        ));
    }

    #[test]
    fn connected_competitor_cannot_split_or_overtake_capability_batch() {
        let stats = Arc::new(RwLock::new(SessionStats {
            state: SessionConnectionState::Authenticating,
            ..SessionStats::default()
        }));
        let (tx_cmd, mut rx_cmd) = mpsc::unbounded_channel();
        let competitor_stats = Arc::clone(&stats);
        let competitor_tx = tx_cmd.clone();
        let competitor = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(1);
            while competitor_stats.read().state != SessionConnectionState::Connected {
                assert!(Instant::now() < deadline, "Connected was not published");
                std::thread::yield_now();
            }
            competitor_tx
                .send(OutboundSessionCmd::Control(ControlMessage::AudioConfig {
                    enabled: true,
                    codec: AudioCodec::PcmI16Lossless,
                    sample_rate_hz: 48_000,
                    channels: 2,
                }))
                .expect("competing initialization command");
        });

        ClientSession::handle_inbound_control(
            ControlMessage::AuthResult {
                accepted: true,
                reason: String::new(),
                host_gpu_name: "Test GPU;caps=420v2".into(),
                topology: None,
            },
            &Arc::new(Mutex::new(MultiTrackVideoDemuxer::new())),
            &stats,
            &Arc::default(),
            &Arc::default(),
            &Arc::default(),
            &Arc::default(),
            &Arc::default(),
            &Arc::default(),
            &Arc::default(),
            &Arc::default(),
            &Arc::default(),
            &SessionCallbacks::default(),
            &Arc::new(Mutex::new(IdleWatch::new(Instant::now()))),
            ClientCodecCapabilitiesSpec::default(),
            &tx_cmd,
        );
        competitor.join().expect("competing producer thread");
        assert_eq!(stats.read().state, SessionConnectionState::Connected);

        match rx_cmd.try_recv().expect("capability batch must be first") {
            OutboundSessionCmd::ControlBatch(messages) => {
                assert!(matches!(
                    messages.as_slice(),
                    [
                        ControlMessage::VideoFeedback(
                            VideoFeedback::ClientCodecCapabilities { .. }
                        ),
                        ControlMessage::VideoFeedback(
                            VideoFeedback::ClientCodecCapabilitiesV2 { .. }
                        )
                    ]
                ));
            }
            _ => panic!("legacy and V2 must share one outbound work item"),
        }
        assert!(matches!(
            rx_cmd.try_recv(),
            Ok(OutboundSessionCmd::Control(
                ControlMessage::AudioConfig { .. }
            ))
        ));
        assert!(rx_cmd.try_recv().is_err());
    }

    #[tokio::test]
    async fn terminal_failure_before_task_registration_aborts_every_handle() {
        let tasks = Mutex::new(Vec::new());
        let running = AtomicBool::new(false);
        let (tx_cmd, mut rx_cmd) = mpsc::unbounded_channel::<OutboundSessionCmd>();
        let outbound = tokio::spawn(async move {
            let _ = rx_cmd.recv().await;
            std::future::pending::<()>().await;
        });
        let inbound = tokio::spawn(std::future::pending::<()>());
        let timer = tokio::spawn(std::future::pending::<()>());
        let handles = [outbound, inbound, timer];
        let abort_handles: Vec<_> = handles.iter().map(|handle| handle.abort_handle()).collect();

        assert!(register_session_tasks(
            &tasks,
            &running,
            SessionConnectionState::Failed,
            handles,
        ));
        assert!(tasks.lock().is_empty());
        for _ in 0..20 {
            if abort_handles.iter().all(|handle| handle.is_finished()) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            abort_handles.iter().all(|handle| handle.is_finished()),
            "all tasks registered after a terminal failure must be aborted"
        );
        assert!(tx_cmd.is_closed(), "the outbound receiver must be dropped");
    }

    #[tokio::test]
    async fn relay_hot_standby_fast_host_failure_skips_punch_and_preserves_failure() {
        let session_id = 0x5151_AAAA_2222_3333;
        let client_identity = DeviceIdentity::generate();
        let host_identity = DeviceIdentity::generate();
        let client_socket = Arc::new(HybridSessionTransport::bind_dual_stack_any().unwrap());
        let host_socket = Arc::new(HybridSessionTransport::bind_dual_stack_any().unwrap());
        let client_addr: SocketAddr =
            format!("127.0.0.1:{}", client_socket.local_addr().unwrap().port())
                .parse()
                .unwrap();
        let host_addr: SocketAddr =
            format!("127.0.0.1:{}", host_socket.local_addr().unwrap().port())
                .parse()
                .unwrap();
        let client_cipher = Arc::new(
            SessionCipher::from_ecdh(
                &client_identity,
                &host_identity.public_bytes(),
                session_id,
                true,
            )
            .unwrap(),
        );
        let host_cipher = Arc::new(
            SessionCipher::from_ecdh(
                &host_identity,
                &client_identity.public_bytes(),
                session_id,
                false,
            )
            .unwrap(),
        );
        let client_transport = Arc::new(HybridSessionTransport::new(
            client_socket,
            session_id,
            "client",
            client_cipher,
            11,
        ));
        let host_transport = Arc::new(HybridSessionTransport::new(
            host_socket,
            session_id,
            "host",
            host_cipher,
            11,
        ));
        client_transport.set_direct_peer(host_addr, TransportTier::LanDirect);
        host_transport.set_direct_peer(client_addr, TransportTier::LanDirect);
        let relay_path = ActivePathState {
            tier: TransportTier::RelayUdp,
            remote_addr: host_addr,
            is_relayed: true,
            rtt_us: 0,
        };

        let events = Arc::new(Mutex::new(Vec::new()));
        let event_sink = Arc::clone(&events);
        let callbacks = SessionCallbacks {
            on_ui_event: Some(Arc::new(move |event| event_sink.lock().push(event))),
            ..SessionCallbacks::default()
        };
        let rejecting_host = Arc::clone(&host_transport);
        let host_task = tokio::spawn(async move {
            let first = timeout(Duration::from_secs(2), rejecting_host.recv_event())
                .await
                .expect("Authenticate timeout")
                .expect("Authenticate receive");
            assert!(matches!(
                first,
                InboundMediaEvent::Control(ControlMessage::Authenticate { .. })
            ));
            rejecting_host
                .send_control(&ControlMessage::AuthResult {
                    accepted: false,
                    reason: "host capture/encode failed: encoder initialization failed".into(),
                    host_gpu_name: String::new(),
                    topology: None,
                })
                .await
                .expect("immediate host rejection");
        });

        let session = ClientSession::from_established_transport(
            client_transport,
            session_id,
            "host".into(),
            "client".into(),
            NatType::OpenInternet,
            relay_path,
            String::new(),
            SessionViewMode::FullDesktop {
                active_display_ids: Vec::new(),
            },
            ClientCodecCapabilitiesSpec::default(),
            Arc::new(SeamlessStateStore::new()),
            callbacks,
        )
        .await
        .expect("session setup returns before handshake completion");
        host_task.await.expect("rejecting host task");
        for _ in 0..100 {
            if session.stats().state == SessionConnectionState::Failed {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(session.stats().state, SessionConnectionState::Failed);
        assert!(session.transport().is_none());

        // This is the cluster relay-hot-standby continuation that previously called expect().
        ClientSession::start_background_hole_punch(
            &session,
            relay_path,
            NatType::OpenInternet,
            NatType::OpenInternet,
            vec![EndpointCandidate {
                tier: TransportTier::Ipv4HolePunch,
                addr: host_addr,
                priority: 1,
            }],
            11,
            "client",
        );

        assert!(!session.running.load(Ordering::SeqCst));
        assert!(session.tasks.lock().is_empty());
        let snapshot = session.stats();
        assert!(
            snapshot
                .last_failure_detail
                .as_deref()
                .is_some_and(|detail| detail.contains("host capture/encode failed"))
        );
        assert!(events.lock().iter().any(|event| matches!(
            event,
            UiEvent::ConnectionStateChanged {
                state: SessionConnectionState::Failed,
                ..
            }
        )));
        session.disconnect();
    }

    #[test]
    fn outbound_sends_require_running_connected_session() {
        assert!(outbound_sends_allowed(
            true,
            SessionConnectionState::Connected
        ));
        for state in [
            SessionConnectionState::Disconnected,
            SessionConnectionState::ProbingNat,
            SessionConnectionState::Signaling,
            SessionConnectionState::HolePunching,
            SessionConnectionState::Authenticating,
            SessionConnectionState::Failed,
        ] {
            assert!(!outbound_sends_allowed(true, state), "{state:?}");
        }
        assert!(!outbound_sends_allowed(
            false,
            SessionConnectionState::Connected
        ));
    }

    #[test]
    fn display_reconciliation_capability_is_detected_as_a_token_in_any_position() {
        let gpu = "NVIDIA GeForce RTX 4090";
        let old_format = prismadesk_proto::with_display_reconcile_capability(gpu);
        assert!(host_supports_display_reconciliation(&old_format));

        // New marker before the legacy suffix, leaving the suffix at the end.
        let marker_before_suffix = format!(
            "{gpu}{}{}",
            prismadesk_proto::CLIENT_CODEC_CAPS_V2_MARKER,
            prismadesk_proto::DISPLAY_RECONCILE_CAPABILITY_SUFFIX
        );
        assert!(host_supports_display_reconciliation(&marker_before_suffix));

        // New marker after the legacy suffix, so the suffix is no longer at the end.
        let marker_after_suffix = format!(
            "{old_format}{}",
            prismadesk_proto::CLIENT_CODEC_CAPS_V2_MARKER
        );
        assert!(host_supports_display_reconciliation(&marker_after_suffix));

        // Plain GPU names and the V2 marker alone do not advertise display reconciliation.
        assert!(!host_supports_display_reconciliation(gpu));
        assert!(!host_supports_display_reconciliation(&format!(
            "{gpu}{}",
            prismadesk_proto::CLIENT_CODEC_CAPS_V2_MARKER
        )));

        // Token-boundary check: embedded strings must not match.
        assert!(!host_supports_display_reconciliation(
            "NVIDIA NotDisplayReconcileV1"
        ));
    }

    #[test]
    fn audio_generation_filter_drops_stale_packets_and_resets_per_connection() {
        let mut filter = AudioGenerationFilter::default();
        let mut stats = SessionStats::default();
        assert!(accept_audio_generation(&mut filter, &mut stats, 1));
        assert!(accept_audio_generation(&mut filter, &mut stats, 3));
        assert_eq!(stats.audio_generation_switches, 1);

        // New, old, new: the stale packet is counted and never reaches a consumer.
        assert!(!accept_audio_generation(&mut filter, &mut stats, 2));
        assert!(accept_audio_generation(&mut filter, &mut stats, 3));
        assert_eq!(stats.audio_generation_dropped_packets, 1);
        assert_eq!(stats.audio_generation_switches, 1);

        // Legacy zero-generation packets bypass the fence without changing its current value.
        assert!(accept_audio_generation(&mut filter, &mut stats, 0));
        assert_eq!(filter.current, Some(3));
        assert_eq!(stats.audio_generation_dropped_packets, 1);

        // A new connection starts unknown, so generation one is not compared with the old three.
        let mut next_connection = AudioGenerationFilter::default();
        let mut next_stats = SessionStats::default();
        assert!(accept_audio_generation(
            &mut next_connection,
            &mut next_stats,
            1
        ));
        assert_eq!(next_connection.current, Some(1));
        assert_eq!(next_stats.audio_generation_dropped_packets, 0);
        assert_eq!(next_stats.audio_generation_switches, 0);
    }

    #[tokio::test]
    async fn outbound_writer_interleaves_pointer_slot_without_starving_commands() {
        #[derive(Clone)]
        struct StormTransport {
            slot: Arc<PendingPointerMoveSlot>,
            sent: Arc<Mutex<Vec<ControlMessage>>>,
            next_seq: Arc<std::sync::atomic::AtomicU32>,
        }

        impl OutboundTransport for StormTransport {
            fn send_control_owned(
                &self,
                msg: ControlMessage,
            ) -> impl std::future::Future<Output = Result<(), NetError>> + Send {
                let slot = Arc::clone(&self.slot);
                let sent = Arc::clone(&self.sent);
                let next_seq = Arc::clone(&self.next_seq);
                async move {
                    sent.lock().push(msg);
                    let seq = next_seq.fetch_add(1, Ordering::Relaxed);
                    if seq < 64 {
                        slot.set(ControlMessage::InputBatch(vec![
                            InputEvent::MouseMoveAbsolute {
                                surface_id: 1,
                                norm_x: seq as f32 / 100.0,
                                norm_y: 0.5,
                            },
                        ]));
                    }
                    Ok(())
                }
            }

            fn admit_control_for_recovery(
                &self,
                _msg: ControlMessage,
            ) -> impl std::future::Future<Output = Result<ControlAdmission, NetError>> + Send
            {
                async {
                    Ok(ControlAdmission {
                        first_send_result: Ok(()),
                    })
                }
            }

            fn send_audio_owned(
                &self,
                _pkt: AudioPacket,
            ) -> impl std::future::Future<Output = Result<(), NetError>> + Send {
                async { Ok(()) }
            }
        }

        let pointer_slot = Arc::new(PendingPointerMoveSlot::default());
        let sent = Arc::new(Mutex::new(Vec::new()));
        let transport = StormTransport {
            slot: Arc::clone(&pointer_slot),
            sent: Arc::clone(&sent),
            next_seq: Arc::new(std::sync::atomic::AtomicU32::new(1)),
        };
        let recovery = Arc::new(Mutex::new(KeyframeRecoveryState::default()));
        let running = Arc::new(AtomicBool::new(true));
        let (tx_cmd, rx_cmd) = mpsc::unbounded_channel();

        pointer_slot.set(ControlMessage::InputBatch(vec![
            InputEvent::MouseMoveAbsolute {
                surface_id: 1,
                norm_x: 0.0,
                norm_y: 0.5,
            },
        ]));
        for i in 0..8 {
            tx_cmd
                .send(OutboundSessionCmd::Control(ControlMessage::Ping {
                    client_send_us: i,
                }))
                .expect("queue control");
        }
        drop(tx_cmd);

        let writer = tokio::spawn(run_outbound_writer_with_pointer_slot(
            transport,
            rx_cmd,
            Arc::clone(&pointer_slot),
            recovery,
            Arc::clone(&running),
        ));
        tokio::time::timeout(Duration::from_secs(2), writer)
            .await
            .expect("writer finishes without starvation")
            .expect("writer join");

        let sent = sent.lock().clone();
        let pings: Vec<u64> = sent
            .iter()
            .filter_map(|msg| match msg {
                ControlMessage::Ping { client_send_us } => Some(*client_send_us),
                _ => None,
            })
            .collect();
        assert_eq!(pings, (0..8).collect::<Vec<_>>());
        assert!(matches!(
            sent.first(),
            Some(ControlMessage::Ping { client_send_us: 0 })
        ));
        assert!(matches!(
            sent.get(1),
            Some(ControlMessage::InputBatch(ev))
                if matches!(ev.as_slice(), [InputEvent::MouseMoveAbsolute { .. }])
        ));
        assert!(matches!(
            sent.get(2),
            Some(ControlMessage::Ping { client_send_us: 1 })
        ));
    }

    #[tokio::test]
    async fn keyframe_recovery_wakes_outbound_writer_immediately() {
        let transport = MockOutboundTransport::default();
        transport.state.lock().accepting = true;
        let recovery = Arc::new(Mutex::new(KeyframeRecoveryState::default()));
        let running = Arc::new(AtomicBool::new(true));
        let (tx_cmd, rx_cmd) = mpsc::unbounded_channel();
        let writer = tokio::spawn(run_outbound_writer(
            transport.clone(),
            rx_cmd,
            Arc::clone(&recovery),
            Arc::clone(&running),
        ));

        // Let the initial immediate interval tick fire and drain.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let started = Instant::now();
        assert!(queue_keyframe_recovery(&recovery, 3, 42, 40));

        // Wait until both recovery messages are admitted, proving wakeup did not wait 100 ms.
        let mut elapsed = Duration::MAX;
        for _ in 0..50 {
            if transport.state.lock().accepted.len() >= 2 {
                elapsed = started.elapsed();
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(
            elapsed < Duration::from_millis(50),
            "expected immediate recovery dispatch without waiting for 100 ms tick, got {elapsed:?}"
        );
        let accepted = transport.state.lock().accepted.clone();
        assert_eq!(accepted.len(), 2);
        assert!(matches!(
            accepted[0],
            ControlMessage::VideoFeedback(VideoFeedback::InvalidateReferenceFrame {
                track_id: 3,
                damaged_frame_id: 42,
                last_good_frame_id: 40,
            })
        ));
        assert!(matches!(
            accepted[1],
            ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 3 })
        ));

        running.store(false, Ordering::SeqCst);
        drop(tx_cmd);
        let _ = tokio::time::timeout(Duration::from_secs(1), writer).await;
    }

    #[test]
    fn stream_control_targets_new_hosts_and_falls_back_on_legacy_hosts() {
        let base = ClientCodecCapabilitiesSpec {
            supports_hevc_444_hw: true,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: true,
            supports_hdr10: false,
            max_refresh_hz: 160,
            supports_420: Some(Chroma420Caps {
                h264: true,
                hevc: true,
                av1: true,
            }),
        };
        let spec = StreamControlSpec {
            max_total_bitrate_kbps: 14_787,
            target_fps: 60,
            quality_mode: prismadesk_proto::EncodeQualityMode::AdaptiveWan,
            prefer_yuv420: true,
        };

        let modern = build_stream_control_messages(
            "RTX 5070 Ti;caps=420v2;caps=streamctrlv1 + DisplayReconcileV1",
            base,
            spec,
        );
        assert_eq!(
            modern,
            vec![ControlMessage::VideoFeedback(
                VideoFeedback::StreamControl {
                    max_total_bitrate_kbps: 14_787,
                    target_fps: 60,
                    quality_mode: prismadesk_proto::EncodeQualityMode::AdaptiveWan,
                    prefer_yuv420: true,
                }
            )]
        );

        let v2_legacy = build_stream_control_messages("RTX 5070 Ti;caps=420v2", base, spec);
        assert_eq!(v2_legacy.len(), 2);
        assert!(matches!(
            v2_legacy[0],
            ControlMessage::VideoFeedback(VideoFeedback::ClientCodecCapabilities {
                supports_hevc_444_hw: false,
                supports_av1_444_hw: false,
                supports_dual_nv12_shader: false,
                max_refresh_hz: 60,
                ..
            })
        ));
        assert!(matches!(
            v2_legacy[1],
            ControlMessage::VideoFeedback(VideoFeedback::ClientCodecCapabilitiesV2 {
                supports_hevc_444_hw: false,
                supports_av1_444_hw: false,
                supports_dual_nv12_shader: false,
                max_refresh_hz: 60,
                ..
            })
        ));

        let old_legacy = build_stream_control_messages("RTX 5070 Ti", base, spec);
        assert_eq!(old_legacy.len(), 1);
        assert!(matches!(
            old_legacy[0],
            ControlMessage::VideoFeedback(VideoFeedback::ClientCodecCapabilities {
                supports_hevc_444_hw: false,
                supports_dual_nv12_shader: false,
                max_refresh_hz: 60,
                ..
            })
        ));
    }
}
