//! Hybrid P2P/relay UDP session transport built on one socket and the 28-byte `WireHeader`.
//!
//! [`HybridSessionTransport`] carries every PrismaDesk channel (`Control`, `VideoShard`,
//! `AudioFrame`, `CursorFastPath`) over a single bound UDP socket, or over a `u16` big-endian
//! length-prefixed TCP relay connection when UDP is blocked. Every media/control payload is
//! sealed with the session's `SessionCipher` (ChaCha20-Poly1305 with the header as AAD);
//! relayed datagrams additionally carry `FLAG_RELAYED`, and the relay only forwards ciphertext.
//!
//! Key mechanisms:
//!
//! * **Path selection and promotion.** [`HybridSessionTransport::start_punch_and_relay_race`]
//!   installs the relay as a hot-standby path and probes peer candidates with authenticated
//!   `PeerPunchPingAuth` datagrams. A valid `PeerPunchPingAuth` or `PeerPunchPongAuth` promotes
//!   the sender to a direct path when it beats the current `TransportTier` (or replaces a
//!   relayed path). Promotion swaps only the `active_path` under its lock: the packet sequence
//!   counters, cipher replay state, fragment reassembly buffers and pending reliable-control
//!   queue are untouched, and media/control events already decoded during the race are queued
//!   for [`HybridSessionTransport::recv_event`], so the stream continues across the switch.
//!   [`HybridSessionTransport::poll_maintenance`] fails a silent direct path back to the relay
//!   while the relay ticket is still valid. A `RelayTls443` connection whose reader/writer tasks
//!   exit (EOF or I/O error) is marked dead and automatically fails back to `RelayUdp` on the
//!   next maintenance tick.
//! * **Fragmentation.** Control, cursor and audio payloads larger than `MAX_FRAGMENT_PAYLOAD`
//!   (1152 bytes, chosen so the sealed datagram stays under the 1360-byte safe UDP MTU) are split
//!   into `FLAG_FRAGMENT` datagrams carrying an 8-byte `[message_id u32 | index u16 | count u16]`
//!   header (big-endian) and reassembled by `accept_fragment`, up to
//!   `MAX_FRAGMENTED_MESSAGE_BYTES` (8 MiB) per message. Large fragmented sends are paced in
//!   short bursts (`FRAGMENT_PACING_BATCH` fragments followed by a brief pause) so a 5000+
//!   fragment payload cannot dump its whole packet sequence range into the socket at once.
//!   Incomplete reassemblies expire after `CONTROL_REASSEMBLY_TIMEOUT` (5 s) scaled by the
//!   message's fragment count and refreshed on every incoming fragment, so multi-megabyte paced
//!   sends complete on slow links while truly abandoned partial messages are still purged.
//!   Video shards are sent whole.
//! * **Reliable control.** [`HybridSessionTransport::send_control`] validates the complete framed
//!   size (`ReliableControlHeader` plus encoded message, at most
//!   `MAX_FRAGMENTED_MESSAGE_BYTES`) and the send-queue limits (message count and total queued
//!   bytes) *before* allocating a `reliable_seq`, so rejected messages never leave permanent
//!   sequence gaps. Accepted messages are prefixed with a `ReliableControlHeader` (`reliable_seq`,
//!   piggybacked `cumulative_ack`) and sent with `FLAG_RELIABLE_CONTROL`; the receiver delivers
//!   messages in strict sequence order and answers each with a `ControlAckPacket`
//!   (`FLAG_CONTROL_ACK`, cumulative ack plus 64-bit selective bitmap). `cumulative_ack` only
//!   advances on a real message with the next expected sequence number; missing sequences are
//!   never skipped or falsely ACKed. Unacked state messages are retransmitted with capped
//!   exponential backoff until acknowledged or the session ends (no retry limit and no eviction
//!   of unacknowledged entries; when the queue is full new messages are rejected instead).
//!   Non-empty `InputBatch` messages containing only `MouseMoveAbsolute` / `MouseMoveRelative`
//!   events and liveness `Ping` / `Pong` messages bypass the reliable stream and are sent as
//!   urgent, unreliable datagrams so a large pending or slowly fragmented state message cannot
//!   block heartbeats.
//! * **Maintenance clock.** [`HybridSessionTransport::recv_event`] and
//!   [`HybridSessionTransport::recv_fed_event`] share one absolute-deadline maintenance clock per
//!   session (reliable RTOs, ticket-TTL-derived relay keepalives, direct failback and TCP
//!   liveness). Due maintenance runs before reading more input, so continuous traffic cannot
//!   starve it; callers without a receive loop can call [`HybridSessionTransport::poll_maintenance`]
//!   directly.
//!
//! Platform notes: UDP binding supports dual-stack IPv6 sockets (`IPV6_V6ONLY = false`) with
//! IPv4-mapped addresses normalized to `SocketAddr::V4` on receive and mapped back on send, and
//! falls back to an IPv4-only socket when IPv6 is unavailable. `RelayTls443` is plain
//! length-prefixed TCP framing (not TLS) whose payloads remain end-to-end encrypted.
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::{BufMut, Bytes, BytesMut};
use parking_lot::{Mutex, RwLock};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;

use prismadesk_proto::{
    AudioPacket, ChannelKind, ControlAckPacket, ControlMessage, CursorFastUpdate,
    EndpointCandidate, InputEvent, NatType, ProtoError, RelayAllocation, RelayControlPacket,
    ReliableControlHeader, StunProbeMessage, TransportTier, VideoFeedback, VideoShardHeader,
    WireHeader, decode_audio_packet, decode_bincode, encode_audio_packet, encode_bincode,
};

use crate::{
    EncodedVideoShard, NetError, SessionCipher, decode_stun_datagram, encode_stun_datagram,
    expand_hole_punch_targets, normalize_socket_addr, send_udp_dual_stack_with_family,
    to_socket_target,
};

/// Snapshot of the transport path currently used for outbound datagrams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivePathState {
    /// Transport tier of the path; lower values are preferred (`LanDirect` = 0 through
    /// `RelayTls443` = 5).
    pub tier: TransportTier,
    /// Peer address for direct tiers, or the relay address for `RelayUdp` / `RelayTls443`,
    /// with IPv4-mapped IPv6 addresses normalized to IPv4.
    pub remote_addr: SocketAddr,
    /// Whether outbound datagrams traverse the self-hosted relay.
    pub is_relayed: bool,
    /// Last measured round-trip time in microseconds, or `0` when not measured (relay paths and
    /// promotions triggered by an inbound `PeerPunchPingAuth`).
    pub rtt_us: u64,
}

/// Decrypted inbound event produced by [`HybridSessionTransport::recv_event`].
#[derive(Debug)]
pub enum InboundMediaEvent {
    /// A decoded control message. Reliable control messages arrive in reliable-sequence order;
    /// unreliable ones (including pure pointer-move `InputBatch` messages sent via the
    /// latest-state-wins path) are delivered as they arrive.
    Control(ControlMessage),
    /// One decrypted video FEC shard, still to be fed to the FEC frame assembler.
    VideoShard {
        /// Outer `WireHeader` of the decrypted datagram.
        wire: WireHeader,
        /// Decoded `VideoShardHeader` at the start of the plaintext.
        shard_header: VideoShardHeader,
        /// Remaining plaintext bytes after the shard header.
        payload: Bytes,
    },
    /// A reassembled audio packet.
    Audio(AudioPacket),
    /// A reassembled cursor update.
    Cursor(CursorFastUpdate),
    /// The active path changed to a better direct path or failed back to the relay.
    PathPromoted(ActivePathState),
}

/// Outcome of one [`HybridSessionTransport::recv_fed_event`] wait on a Fed datagram channel.
#[derive(Debug)]
pub enum FedReceive {
    /// A decoded application event, including ordered reliable control messages already queued
    /// behind an earlier datagram.
    Event(InboundMediaEvent),
    /// A datagram was consumed without producing an application event.
    Idle,
    /// The direct-LAN listener closed the session's datagram channel.
    Closed,
}

/// Maximum plaintext bytes per Control / Cursor / Audio fragment. Keeps the encrypted datagram
/// (28B wire header + 8B fragment header + payload + 16B AEAD tag) under the 1360-byte safe MTU,
/// so a fragmented message never relies on IP fragmentation and fits inside u16 TCP-443 frames.
const MAX_FRAGMENT_PAYLOAD: usize = 1152;
/// Hard cap for a single fragmented message (8 MiB for high-DPI PNG clipboard screenshots & large catalogs).
pub const MAX_FRAGMENTED_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
// Fragment header layout: message_id (u32), fragment index (u16), fragment count (u16), all BE.
const CONTROL_FRAGMENT_HEADER_LEN: usize = 8;
// Concurrent incomplete reassemblies per transport; the oldest entry is evicted when full.
const MAX_PENDING_CONTROL_MESSAGES: usize = 32;
// Base timeout for an incomplete reassembly. The effective timeout is this base plus
// `REASSEMBLY_TIMEOUT_PER_FRAGMENT_MS` per expected fragment (capped at
// `MAX_CONTROL_REASSEMBLY_TIMEOUT`) and is refreshed on every well-formed fragment, so slow
// multi-megabyte sends complete while abandoned partial messages are still purged.
const CONTROL_REASSEMBLY_TIMEOUT: Duration = Duration::from_secs(5);
// Additional reassembly lifetime granted per expected fragment (2 ms x ~7300 fragments ≈ 14.6 s
// for an 8 MiB message).
const REASSEMBLY_TIMEOUT_PER_FRAGMENT_MS: u64 = 2;
// Upper bound on the scaled reassembly timeout for very large fragmented messages.
const MAX_CONTROL_REASSEMBLY_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum encoded length of a `ReliableControlHeader` (two bincode varint `u32` fields, each at
/// most a marker byte plus four bytes). Used as a conservative pre-allocation size bound so an
/// oversized message can be rejected before any reliable sequence number or queue entry exists.
pub const RELIABLE_CONTROL_HEADER_MAX_LEN: usize = 10;
/// Maximum number of unacknowledged reliable control messages kept in the send queue. When full,
/// new messages are rejected (never evicting unacked entries, which would create a sequence gap).
pub const MAX_PENDING_RELIABLE_CONTROL_MESSAGES: usize = 256;
/// Maximum total encoded control bytes kept in the reliable control send queue. When adding a
/// message would exceed this budget it is rejected without consuming a reliable sequence number.
pub const MAX_PENDING_RELIABLE_CONTROL_BYTES: usize = 16 * 1024 * 1024;

/// Reliable control retransmission parameters.
// Base retransmission timeout; doubles per retry up to `RELIABLE_CONTROL_MAX_RTO`.
const RELIABLE_CONTROL_INITIAL_RTO: Duration = Duration::from_millis(80);
// Upper bound on the backed-off retransmission timeout.
const RELIABLE_CONTROL_MAX_RTO: Duration = Duration::from_millis(400);
// Buffered out-of-order receive messages. When full, newly arriving out-of-order messages are
// dropped without acknowledgement so the sender retransmits them later; the receive window is
// never force-advanced across a missing sequence number.
const MAX_OOO_RELIABLE_CONTROL: usize = 64;

// Fragment pacing: number of fragments sent in one burst before yielding to the executor and
// pausing briefly. Unfragmented payloads and messages shorter than one batch are not delayed.
const FRAGMENT_PACING_BATCH: usize = 32;
// Short pause inserted between fragment bursts so a multi-megabyte payload (5000+ fragments)
// does not blast thousands of datagrams / packet_seq values into the socket at once.
const FRAGMENT_PACING_INTERVAL: Duration = Duration::from_micros(250);

/// Default dead-path threshold before automatically failing back from Direct P2P to Relay hot-standby.
pub const DEFAULT_DIRECT_FAILBACK_TIMEOUT: Duration = Duration::from_millis(2500);
// Maximum spacing between periodic relay `BindSession` keepalives sent by maintenance; shorter
// tickets use a fraction of their TTL so they are renewed before expiring.
const RELAY_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
// Minimum spacing for very short relay tickets.
const RELAY_KEEPALIVE_MIN_INTERVAL: Duration = Duration::from_secs(1);
// Liveness poll interval while a TCP relay connection exists so a dead writer task is still
// noticed while inbound UDP traffic keeps the receive loop busy.
const TCP_RELAY_LIVENESS_INTERVAL: Duration = Duration::from_millis(80);
// Socket buffer sizes tried in descending order by `configure_socket_buffers` until one is
// accepted; hosts with a lower socket-buffer ceiling keep their OS default if all fail.
const BUFFER_CANDIDATES: [usize; 6] = [
    8 * 1024 * 1024,
    7 * 1024 * 1024,
    6 * 1024 * 1024,
    4 * 1024 * 1024,
    2 * 1024 * 1024,
    1024 * 1024,
];

/// Incomplete fragmented message awaiting the rest of its datagrams.
struct PendingControlMessage {
    /// One slot per fragment index, filled as fragments arrive.
    fragments: Vec<Option<Bytes>>,
    /// Number of fragments received so far.
    received: usize,
    /// Total bytes accumulated so far, checked against `MAX_FRAGMENTED_MESSAGE_BYTES`.
    bytes: usize,
    /// Instant the first fragment arrived; drives oldest-first eviction.
    first_seen: Instant,
    /// Instant the most recent well-formed fragment (including duplicates) arrived; drives the
    /// size-scaled expiry check so slow multi-megabyte sends are not discarded mid-flight.
    last_update: Instant,
}

/// Active TCP-443 relay connection state shared with its reader/writer tasks.
struct TcpRelayConnection {
    /// Relay address, also used as the source tag for inbound frames from this connection.
    addr: SocketAddr,
    /// Outbound frame queue feeding the writer task.
    tx: mpsc::Sender<Bytes>,
    /// Cleared when either task exits (I/O error, EOF, abort or channel close).
    alive: Arc<AtomicBool>,
}

/// Marks a TCP relay connection dead when its reader or writer task exits, including on abort.
struct TcpConnectionGuard(Arc<AtomicBool>);

impl Drop for TcpConnectionGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// A reliable control message kept until acknowledged (or the session ends).
#[derive(Clone)]
struct PendingReliableControl {
    /// Encoded `ControlMessage` without the reliable header, reframed on every transmission.
    control_bytes: Bytes,
    /// Instant of the last transmission, compared against the current RTO.
    last_sent: Instant,
    /// Retransmission count; selects the exponential backoff step (capped at 3) and never
    /// causes the message to be dropped.
    retries: u32,
}

/// Proof that a control message passed admission and was accepted for reliable delivery.
/// The nested result preserves the initial send outcome without changing its original error.
#[derive(Debug)]
pub struct ControlAdmission {
    /// Result of the first send attempt after admission. An error here does not mean rejection:
    /// the reliable queue already owns the message and will retransmit it.
    pub first_send_result: Result<(), NetError>,
}

/// Receive-side state of the in-order reliable control channel.
#[derive(Default)]
struct RxReliableState {
    /// Highest reliable sequence number delivered contiguously so far; only advances when the
    /// next expected sequence number is actually received.
    cumulative_ack: u32,
    /// Buffered messages above `cumulative_ack`, keyed by sequence.
    out_of_order: BTreeMap<u32, ControlMessage>,
}

/// Single-socket session transport with relay hot-standby and direct P2P promotion.
///
/// Multiplexes all channels over one shared UDP socket plus an optional length-prefixed TCP
/// relay connection. Promotes from a relay tier (`RelayUdp` / `RelayTls443`) to a direct path
/// (`LanDirect`..`Ipv4HolePunch`) when an authenticated punch probe arrives, and automatically
/// fails back to a still-valid relay when a direct path goes silent (see
/// [`Self::poll_maintenance`]).
///
/// All send methods take `&self` and may be called concurrently from multiple tasks; shared
/// state is guarded by `parking_lot` locks and atomics. [`Self::recv_event`] or
/// [`Self::recv_fed_event`] should be driven by a single receive task per session: `recv_event`
/// owns the socket's `recv_from` side and would otherwise compete with the passive `recv_from`
/// done inside [`Self::start_punch_and_relay_race`].
///
/// Dropping the transport aborts the TCP relay reader and writer tasks but does not close the
/// shared UDP socket, which stays alive while any `Arc` clone is held.
pub struct HybridSessionTransport {
    /// Shared bound UDP socket; all UDP sends and receives go through it.
    socket: Arc<UdpSocket>,
    /// Cached address family of `socket` so hot-path sends avoid per-packet `getsockname`.
    socket_is_v6: bool,
    /// Session identifier placed in every `WireHeader` and bound into cipher and punch MACs.
    session_id: u64,
    /// Local device id string sent in `BindSession` and bound into punch MACs.
    local_device_id: String,
    /// End-to-end cipher for all media/control datagrams and punch-probe MACs.
    cipher: Arc<SessionCipher>,
    /// Next `WireHeader::packet_seq` for sealed datagrams (starts at 1, never reused as a nonce).
    tx_seq: AtomicU64,
    /// Next fragment `message_id` for fragmented payloads (starts at 1).
    tx_msg_id: AtomicU32,
    /// Incomplete fragmented messages, keyed by `(channel, message_id)`.
    rx_fragments: Mutex<HashMap<(ChannelKind, u32), PendingControlMessage>>,
    /// Currently selected outbound path; `None` until a relay ticket or direct peer installs one.
    active_path: Arc<RwLock<Option<ActivePathState>>>,
    /// Expected punch token; probes carrying any other token are ignored.
    punch_token: u64,
    /// Locally detected NAT type; `UdpBlocked` makes the relay race and failback prefer TCP-443.
    local_nat: RwLock<Option<NatType>>,
    /// Relay allocation and the instant it was last stored or refreshed (matching `BindAck` or
    /// successfully sent keepalive), checked against `expires_in_secs`.
    relay_ticket: RwLock<Option<(RelayAllocation, Instant)>>,
    /// Set once a `BindAck` for this session arrives over UDP or TCP-443.
    relay_bound_ack: AtomicBool,
    /// Latest `peer_bound` flag reported by the relay's `BindAck`.
    relay_peer_bound: AtomicBool,
    /// Instant of the last inbound datagram that refreshed activity (verified punch probe,
    /// matching relay `BindAck`, or decrypted channel frame) or explicit path install;
    /// direct-path silence is measured from here.
    last_inbound_instant: Mutex<Instant>,
    /// Instant of the last UDP `BindSession` sent or TCP relay connect; paces the keepalive.
    last_relay_keepalive: Mutex<Instant>,
    /// Direct-path silence threshold after which `poll_maintenance` fails back to the relay.
    direct_failback_timeout: RwLock<Duration>,
    /// Base lifetime of an incomplete fragmented-message reassembly (normally
    /// `CONTROL_REASSEMBLY_TIMEOUT`); injectable in tests to exercise expiry/refresh quickly.
    reassembly_timeout_base: RwLock<Duration>,
    // TCP-443 disguised fallback relay state
    /// Active TCP relay connection (relay address, outbound frame sender and liveness flag). The
    /// relay address is also reported as the source of inbound frames from that connection.
    tcp_tx: RwLock<Option<TcpRelayConnection>>,
    /// Receiving half of the current connection's inbound frame channel; `None` when no TCP relay
    /// connection is installed or after its reader task exited and the channel was closed. The
    /// transport keeps no sender clone, so the channel actually closes when the reader exits.
    tcp_inbound_rx: tokio::sync::Mutex<Option<mpsc::Receiver<(Bytes, SocketAddr)>>>,
    /// Reader/writer tasks of the current TCP relay connection; aborted on replacement or drop.
    tcp_tasks: Mutex<Vec<JoinHandle<()>>>,
    // Reliable sequenced control channel state
    /// Next reliable sequence number for `send_control` (starts at 1; receivers treat 0 as
    /// out-of-band and deliver it immediately).
    tx_reliable_seq: AtomicU32,
    /// Whether `tx_reliable_queue` is non-empty; lets the hot path skip locking the queue when
    /// idle.
    has_pending_reliable: AtomicBool,
    /// Sent messages awaiting cumulative or selective ack, keyed by reliable sequence number.
    tx_reliable_queue: Mutex<BTreeMap<u32, PendingReliableControl>>,
    /// Receive sequence window for reliable control.
    rx_reliable: Mutex<RxReliableState>,
    /// Events decoded outside `recv_event` / `recv_fed_event` (punch race, reliable reordering)
    /// waiting to be returned by the next call.
    ready_events: Mutex<VecDeque<InboundMediaEvent>>,
    /// Wakes a receive driver when maintenance state changes (new reliable message, ticket or
    /// path update) so its absolute maintenance deadline is recomputed without waiting for the
    /// next datagram.
    maintenance_notify: Notify,
    /// Reusable 64 KiB UDP receive buffer shared by `recv_event` calls to avoid per-packet
    /// allocation and zeroing.
    rx_buf: tokio::sync::Mutex<Vec<u8>>,
    /// Number of consecutive fast-path non-blocking datagrams processed before yielding to the
    /// maintenance/TCP select path.
    rx_fast_streak: AtomicU32,
    /// Highest `WireHeader::packet_seq` accepted for cursor updates (prevents out-of-order
    /// position rollback while still passing bitmap-carrying shape packets).
    rx_latest_cursor_seq: AtomicU64,
    /// Highest `WireHeader::packet_seq` accepted for unreliable pure `MouseMoveAbsolute` batches.
    rx_latest_pointer_move_seq: AtomicU64,
}

/// Aborts the TCP relay reader/writer tasks so they do not outlive the transport.
impl Drop for HybridSessionTransport {
    fn drop(&mut self) {
        if let Some(conn) = self.tcp_tx.get_mut().take() {
            conn.alive.store(false, Ordering::Release);
        }
        for task in self.tcp_tasks.get_mut().drain(..) {
            task.abort();
        }
    }
}

impl HybridSessionTransport {
    /// Enables `SO_REUSEADDR` and applies the first accepted size from `BUFFER_CANDIDATES` to
    /// both the receive and send socket buffers; all failures are ignored.
    fn configure_socket_buffers(sock: &Socket) {
        let _ = sock.set_reuse_address(true);
        for size in BUFFER_CANDIDATES {
            if sock.set_recv_buffer_size(size).is_ok() {
                break;
            }
        }
        for size in BUFFER_CANDIDATES {
            if sock.set_send_buffer_size(size).is_ok() {
                break;
            }
        }
    }

    /// Creates a high-buffer, non-blocking UDP socket optimized for 4K 120-160fps 4:4:4 streaming.
    ///
    /// macOS caps `SO_RCVBUF` / `SO_SNDBUF` below `kern.ipc.maxsockbuf` (typically ~7.1 MiB out of
    /// 8 MiB after mbuf overhead) and rejects larger values with `ENOBUFS`, leaving the socket at
    /// the tiny default buffer if we only try 8 MiB once. Try a descending ladder instead.
    ///
    /// An IPv6 `bind_addr` also disables `IPV6_V6ONLY` (best effort) so the socket accepts
    /// IPv4-mapped traffic as well.
    ///
    /// # Errors
    ///
    /// Returns [`NetError::Io`] if the socket cannot be created, set non-blocking, bound, or
    /// converted for Tokio. Buffer-size and `IPV6_V6ONLY` failures are ignored.
    pub fn bind_high_throughput_udp(bind_addr: SocketAddr) -> Result<UdpSocket, NetError> {
        let domain = if bind_addr.is_ipv6() {
            Domain::IPV6
        } else {
            Domain::IPV4
        };
        let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
        if bind_addr.is_ipv6() {
            let _ = sock.set_only_v6(false);
        }
        Self::configure_socket_buffers(&sock);
        sock.set_nonblocking(true)?;
        sock.bind(&bind_addr.into())?;
        Ok(UdpSocket::from_std(sock.into())?)
    }

    /// Binds the high-throughput UDP socket on `0.0.0.0:port`; `port = 0` picks an ephemeral port.
    ///
    /// # Errors
    ///
    /// Returns [`NetError::Io`] if socket creation, bind, or Tokio conversion fails.
    pub fn bind_any_ipv4(port: u16) -> Result<UdpSocket, NetError> {
        Self::bind_high_throughput_udp(SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), port))
    }

    /// Binds a dual-stack (`AF_INET6` with `IPV6_V6ONLY = false`) high-throughput UDP socket capable
    /// of reaching both `Tier 1: Ipv6Direct` and IPv4 endpoints (`::ffff:a.b.c.d`) on one port,
    /// falling back gracefully to `bind_any_ipv4(port)` if IPv6 is disabled on the host OS.
    ///
    /// # Errors
    ///
    /// Returns [`NetError::Io`] only if the IPv4 fallback bind also fails; any IPv6 attempt
    /// error is discarded.
    pub fn bind_dual_stack(port: u16) -> Result<UdpSocket, NetError> {
        let try_v6 = (|| -> Result<UdpSocket, NetError> {
            let sock = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
            sock.set_only_v6(false)?;
            Self::configure_socket_buffers(&sock);
            sock.set_nonblocking(true)?;
            let bind_addr = SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port);
            sock.bind(&bind_addr.into())?;
            Ok(UdpSocket::from_std(sock.into())?)
        })();
        match try_v6 {
            Ok(sock) => Ok(sock),
            Err(_) => Self::bind_any_ipv4(port),
        }
    }

    /// Binds an ephemeral dual-stack IPv6 + IPv4 UDP socket (`port = 0`), falling back to IPv4
    /// as described on [`Self::bind_dual_stack`].
    ///
    /// # Errors
    ///
    /// Returns [`NetError::Io`] if binding fails.
    pub fn bind_dual_stack_any() -> Result<UdpSocket, NetError> {
        Self::bind_dual_stack(0)
    }

    /// Creates a transport over an already-bound shared UDP socket with no active path.
    ///
    /// `local_device_id` is sent in relay bind requests and bound into punch-probe MACs, and
    /// `punch_token` is the token expected on inbound punch probes. `cipher` must have been derived
    /// for the same `session_id`. Packet and fragment sequence counters start at 1, the TCP relay
    /// channels are allocated but no TCP connection is made, and the active path stays `None`
    /// until [`Self::set_direct_peer`], [`Self::start_punch_and_relay_race`] or
    /// [`Self::connect_tcp_relay`] installs one.
    pub fn new(
        socket: Arc<UdpSocket>,
        session_id: u64,
        local_device_id: impl Into<String>,
        cipher: Arc<SessionCipher>,
        punch_token: u64,
    ) -> Self {
        let now = Instant::now();
        let socket_is_v6 = socket
            .local_addr()
            .map(|addr| addr.is_ipv6())
            .unwrap_or(false);
        Self {
            socket,
            socket_is_v6,
            session_id,
            local_device_id: local_device_id.into(),
            cipher,
            tx_seq: AtomicU64::new(1),
            tx_msg_id: AtomicU32::new(1),
            rx_fragments: Mutex::new(HashMap::new()),
            active_path: Arc::new(RwLock::new(None)),
            punch_token,
            local_nat: RwLock::new(None),
            relay_ticket: RwLock::new(None),
            relay_bound_ack: AtomicBool::new(false),
            relay_peer_bound: AtomicBool::new(false),
            last_inbound_instant: Mutex::new(now),
            last_relay_keepalive: Mutex::new(now),
            direct_failback_timeout: RwLock::new(DEFAULT_DIRECT_FAILBACK_TIMEOUT),
            reassembly_timeout_base: RwLock::new(CONTROL_REASSEMBLY_TIMEOUT),
            tcp_tx: RwLock::new(None),
            tcp_inbound_rx: tokio::sync::Mutex::new(None),
            tcp_tasks: Mutex::new(Vec::new()),
            tx_reliable_seq: AtomicU32::new(1),
            has_pending_reliable: AtomicBool::new(false),
            tx_reliable_queue: Mutex::new(BTreeMap::new()),
            rx_reliable: Mutex::new(RxReliableState::default()),
            ready_events: Mutex::new(VecDeque::new()),
            maintenance_notify: Notify::new(),
            rx_buf: tokio::sync::Mutex::new(vec![0u8; 65_536]),
            rx_fast_streak: AtomicU32::new(0),
            rx_latest_cursor_seq: AtomicU64::new(0),
            rx_latest_pointer_move_seq: AtomicU64::new(0),
        }
    }

    /// Returns the shared UDP socket bound to this transport.
    pub fn socket(&self) -> &Arc<UdpSocket> {
        &self.socket
    }

    /// Returns a copy of the current active path, or `None` if no path is installed yet.
    pub fn active_path(&self) -> Option<ActivePathState> {
        *self.active_path.read()
    }

    /// Records the locally detected NAT type.
    ///
    /// `NatType::UdpBlocked` makes the relay race and direct-path failback prefer the TCP-443
    /// relay when the allocation offers one.
    pub fn set_local_nat(&self, nat: NatType) {
        *self.local_nat.write() = Some(nat);
    }

    /// Stores or replaces the relay allocation used by the race, keepalives and failback,
    /// timestamping it now for local TTL checks and restarting keepalive pacing from this moment.
    /// Does not change the active path.
    pub fn set_relay_ticket(&self, ticket: RelayAllocation) {
        *self.relay_ticket.write() = Some((ticket, Instant::now()));
        *self.last_relay_keepalive.lock() = Instant::now();
        self.maintenance_notify.notify_one();
    }

    /// Refreshes the stored relay ticket's activity timestamp after a matching relay `BindAck`
    /// or a successfully sent `BindSession` keepalive.
    ///
    /// Does nothing when no ticket is stored or when the ticket has already expired locally, so
    /// a stale ticket cannot be revived indefinitely.
    fn refresh_relay_ticket(&self) {
        let mut guard = self.relay_ticket.write();
        if let Some((ticket, last_refreshed)) = guard.as_mut() {
            let ttl = Duration::from_secs((ticket.expires_in_secs as u64).max(5));
            if last_refreshed.elapsed() < ttl {
                *last_refreshed = Instant::now();
            }
        }
    }

    /// Returns `true` once a relay `BindAck` matching this session has been received over UDP or
    /// TCP-443. [`Self::start_punch_and_relay_race`] clears the flag when it stores a ticket.
    pub fn relay_bound_ack(&self) -> bool {
        self.relay_bound_ack.load(Ordering::Acquire)
    }

    /// Returns the `peer_bound` flag from the most recent relay `BindAck`, which reports whether
    /// the relay has also bound the peer device.
    pub fn relay_peer_bound(&self) -> bool {
        self.relay_peer_bound.load(Ordering::Acquire)
    }

    /// Returns how many reliable control messages are still awaiting acknowledgement.
    pub fn pending_reliable_control_count(&self) -> usize {
        self.tx_reliable_queue.lock().len()
    }

    /// Test-only: elapsed time since the stored relay ticket was last stored or refreshed.
    #[cfg(test)]
    pub(crate) fn relay_ticket_refreshed_elapsed_for_test(&self) -> Option<Duration> {
        self.relay_ticket
            .read()
            .as_ref()
            .map(|(_, at)| at.elapsed())
    }

    /// Test-only: whether the stored relay ticket is currently valid under its local TTL.
    #[cfg(test)]
    pub(crate) fn relay_ticket_is_valid_for_test(&self) -> bool {
        self.has_valid_relay_ticket().is_some()
    }

    /// Test-only: move the stored relay ticket timestamp `by` into the past.
    #[cfg(test)]
    pub(crate) fn backdate_relay_ticket_for_test(&self, by: Duration) {
        if let Some((_, at)) = self.relay_ticket.write().as_mut() {
            if let Some(earlier) = Instant::now().checked_sub(by) {
                *at = earlier;
            }
        }
        self.maintenance_notify.notify_one();
    }

    /// Test-only: move the keepalive pacing timestamp `by` into the past.
    #[cfg(test)]
    pub(crate) fn backdate_relay_keepalive_for_test(&self, by: Duration) {
        if let Some(earlier) = Instant::now().checked_sub(by) {
            *self.last_relay_keepalive.lock() = earlier;
        }
        self.maintenance_notify.notify_one();
    }

    /// Test-only: move the inbound activity timestamp `by` into the past so direct-path silence
    /// and failback deadlines can be simulated without waiting for the full failback timeout.
    #[cfg(test)]
    pub(crate) fn backdate_inbound_activity_for_test(&self, by: Duration) {
        if let Some(earlier) = Instant::now().checked_sub(by) {
            *self.last_inbound_instant.lock() = earlier;
        }
        self.maintenance_notify.notify_one();
    }

    /// Test-only: next reliable control sequence number that `send_control` will assign.
    #[cfg(test)]
    pub(crate) fn next_reliable_control_seq_for_test(&self) -> u32 {
        self.tx_reliable_seq.load(Ordering::Relaxed)
    }

    /// Test-only: override the base fragmented-reassembly timeout so refresh/expiry tests do not
    /// have to wait for the 5 s default.
    #[cfg(test)]
    pub(crate) fn set_reassembly_timeout_base_for_test(&self, timeout: Duration) {
        *self.reassembly_timeout_base.write() = timeout;
    }

    /// Test-only: feed one raw fragment payload directly into `accept_fragment`.
    #[cfg(test)]
    pub(crate) fn accept_fragment_for_test(
        &self,
        channel: ChannelKind,
        plain: &[u8],
    ) -> Option<Bytes> {
        self.accept_fragment(channel, plain)
    }

    /// Test-only: number of incomplete fragmented reassemblies currently buffered.
    #[cfg(test)]
    pub(crate) fn pending_reassembly_count_for_test(&self) -> usize {
        self.rx_fragments.lock().len()
    }

    /// Test-only: reassembly timeout computed for a message with `fragment_count` fragments
    /// under the default base timeout.
    #[cfg(test)]
    pub(crate) fn reassembly_timeout_for_test(fragment_count: usize) -> Duration {
        Self::reassembly_timeout(CONTROL_REASSEMBLY_TIMEOUT, fragment_count)
    }

    /// Test-only: whether the current TCP relay connection is marked alive.
    #[cfg(test)]
    pub(crate) fn tcp_relay_alive_for_test(&self) -> bool {
        self.live_tcp_relay().is_some()
    }

    /// Test-only: whether an inbound TCP relay receiver is currently installed.
    #[cfg(test)]
    pub(crate) fn has_tcp_inbound_receiver_for_test(&self) -> bool {
        match self.tcp_inbound_rx.try_lock() {
            Ok(guard) => guard.is_some(),
            Err(_) => true,
        }
    }

    /// Sets how long a direct path may receive nothing before [`Self::poll_maintenance`] fails
    /// back to the relay; values below 50 ms are clamped to 50 ms.
    pub fn set_direct_failback_timeout(&self, timeout: Duration) {
        *self.direct_failback_timeout.write() = timeout.max(Duration::from_millis(50));
        self.maintenance_notify.notify_one();
    }

    /// Installs a non-relayed path to `addr` at `tier` without a punch handshake, normalizing
    /// IPv4-mapped IPv6 addresses and refreshing the inbound-activity timestamp.
    ///
    /// The path's `rtt_us` is `0`.
    pub fn set_direct_peer(&self, addr: SocketAddr, tier: TransportTier) {
        let norm = normalize_socket_addr(addr);
        *self.active_path.write() = Some(ActivePathState {
            tier,
            remote_addr: norm,
            is_relayed: false,
            rtt_us: 0,
        });
        *self.last_inbound_instant.lock() = Instant::now();
        self.maintenance_notify.notify_one();
    }

    /// Returns the current Unix time in microseconds truncated to `u64`, or `0` if the clock is
    /// set before the epoch.
    fn now_us() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros() as u64
    }

    /// Returns the stored relay allocation if its local TTL has not elapsed, where the TTL is
    /// `max(expires_in_secs, 5)` seconds counted from the last activity refresh
    /// ([`Self::set_relay_ticket`], a matching relay `BindAck`, or a successfully sent keepalive).
    fn has_valid_relay_ticket(&self) -> Option<RelayAllocation> {
        let guard = self.relay_ticket.read();
        let (ticket, stored_at) = guard.as_ref()?;
        let ttl = Duration::from_secs((ticket.expires_in_secs as u64).max(5));
        if stored_at.elapsed() < ttl {
            Some(ticket.clone())
        } else {
            None
        }
    }

    /// Returns the keepalive interval for `ticket`: one third of its local TTL (at least 5 s),
    /// clamped to 1..=15 s, so short tickets are renewed before they expire.
    fn relay_keepalive_interval(ticket: &RelayAllocation) -> Duration {
        let ttl = Duration::from_secs((ticket.expires_in_secs as u64).max(5));
        (ttl / 3)
            .max(RELAY_KEEPALIVE_MIN_INTERVAL)
            .min(RELAY_KEEPALIVE_INTERVAL)
    }

    /// Returns the retransmission timeout for a reliable control message retried `retries` times:
    /// 80 ms doubling up to `RELIABLE_CONTROL_MAX_RTO` (400 ms).
    fn reliable_control_rto(retries: u32) -> Duration {
        (RELIABLE_CONTROL_INITIAL_RTO * (1u32 << retries.min(3))).min(RELIABLE_CONTROL_MAX_RTO)
    }

    /// Encodes a relay `BindSession` request as a `WireHeader` followed by the bincode body.
    ///
    /// The header uses `ChannelKind::RelayEnvelope`, `FLAG_RELAYED`, `packet_seq = 0`, and the
    /// low 32 bits of the current Unix time as its timestamp.
    fn encode_relay_bind_datagram(
        session_id: u64,
        device_id: &str,
        auth_token: [u8; 16],
    ) -> Result<Bytes, NetError> {
        let bind_pkt = RelayControlPacket::BindSession {
            session_id,
            device_id: device_id.to_string(),
            auth_token,
        };
        let body = encode_bincode(&bind_pkt)?;
        let hdr = WireHeader::new(
            ChannelKind::RelayEnvelope,
            WireHeader::FLAG_RELAYED,
            session_id,
            0,
            Self::now_us() as u32,
        );
        let mut raw = BytesMut::with_capacity(WireHeader::LEN + body.len());
        hdr.encode(&mut raw);
        raw.extend_from_slice(&body);
        Ok(raw.freeze())
    }

    /// Sends one raw datagram to `target`, mapping the address for dual-stack sockets using the
    /// cached socket address family.
    async fn send_udp_to(&self, payload: &[u8], target: SocketAddr) -> Result<(), NetError> {
        send_udp_dual_stack_with_family(&self.socket, self.socket_is_v6, payload, target).await?;
        Ok(())
    }

    /// Returns the current TCP-443 relay connection when its reader/writer tasks are alive.
    fn live_tcp_relay(&self) -> Option<(SocketAddr, mpsc::Sender<Bytes>, Arc<AtomicBool>)> {
        let guard = self.tcp_tx.read();
        let conn = guard.as_ref()?;
        if conn.alive.load(Ordering::Acquire) {
            Some((conn.addr, conn.tx.clone(), Arc::clone(&conn.alive)))
        } else {
            None
        }
    }

    /// Tears down the current TCP-443 relay connection: marks it dead, drops the outbound
    /// sender, aborts its reader/writer tasks and closes the inbound frame channel so
    /// `recv_event` stops polling a dead connection.
    async fn clear_tcp_relay(&self) {
        if let Some(conn) = self.tcp_tx.write().take() {
            conn.alive.store(false, Ordering::Release);
        }
        let tasks: Vec<JoinHandle<()>> = {
            let mut tasks = self.tcp_tasks.lock();
            tasks.drain(..).collect()
        };
        for task in tasks {
            task.abort();
        }
        *self.tcp_inbound_rx.lock().await = None;
    }

    #[cfg(test)]
    pub(crate) fn tcp_task_count(&self) -> usize {
        self.tcp_tasks
            .lock()
            .iter()
            .filter(|handle| !handle.is_finished())
            .count()
    }

    /// Falls back to the UDP relay for `ticket`: sends a UDP `BindSession` to
    /// `ticket.relay_udp_addr`, refreshes the stored ticket when that send succeeds, refreshes
    /// the keepalive timestamp, installs `RelayUdp` as the active path, resets inbound activity
    /// and returns the new path.
    async fn failback_to_udp_relay(&self, ticket: &RelayAllocation) -> ActivePathState {
        if let Ok(bind_raw) = Self::encode_relay_bind_datagram(
            self.session_id,
            &self.local_device_id,
            ticket.auth_token,
        ) {
            if self
                .send_udp_to(&bind_raw, ticket.relay_udp_addr)
                .await
                .is_ok()
            {
                self.refresh_relay_ticket();
            }
        }
        *self.last_relay_keepalive.lock() = Instant::now();
        let next_path = ActivePathState {
            tier: TransportTier::RelayUdp,
            remote_addr: normalize_socket_addr(ticket.relay_udp_addr),
            is_relayed: true,
            rtt_us: 0,
        };
        *self.active_path.write() = Some(next_path);
        *self.last_inbound_instant.lock() = Instant::now();
        next_path
    }

    /// Computes the reassembly expiry window for a message with `fragment_count` expected
    /// fragments: `base` plus a per-fragment allowance, capped at
    /// `MAX_CONTROL_REASSEMBLY_TIMEOUT`.
    fn reassembly_timeout(base: Duration, fragment_count: usize) -> Duration {
        let extra = Duration::from_millis(
            (fragment_count as u64).saturating_mul(REASSEMBLY_TIMEOUT_PER_FRAGMENT_MS),
        );
        base.saturating_add(extra)
            .min(MAX_CONTROL_REASSEMBLY_TIMEOUT)
    }

    /// Transmits one already-sealed datagram over `path`.
    ///
    /// `RelayTls443` paths queue the datagram to the TCP relay writer task (awaiting channel
    /// capacity), while all other tiers send over UDP to `path.remote_addr`.
    ///
    /// # Errors
    ///
    /// Returns [`NetError::NoActiveTransportPath`] for a TCP path when no live writer task is
    /// connected or its channel has closed, and propagates UDP send errors.
    async fn send_over_path(&self, path: ActivePathState, datagram: Bytes) -> Result<(), NetError> {
        if path.tier == TransportTier::RelayTls443 {
            let Some((_, tx, alive)) = self.live_tcp_relay() else {
                return Err(NetError::NoActiveTransportPath);
            };
            if tx.send(datagram).await.is_err() {
                alive.store(false, Ordering::Release);
                return Err(NetError::NoActiveTransportPath);
            }
            Ok(())
        } else {
            self.send_udp_to(&datagram, path.remote_addr).await
        }
    }

    /// Connects to the disguised TCP-443 fallback relay (`relay_ticket.relay_tls_addr`), completes
    /// the `u16` big-endian length-prefixed `BindSession` / `BindAck` handshake matching
    /// `prismadesk-serverd/src/relay.rs`, and activates `TransportTier::RelayTls443`.
    ///
    /// The ticket is stored first. Connecting and reading the ack length and body each have a
    /// 3-second timeout; the bind-frame writes are not bounded by a timeout. The ack must carry
    /// `ChannelKind::RelayEnvelope`, decode as `RelayControlPacket::BindAck`, and match this
    /// `session_id`; its `peer_bound` flag is stored and the stored relay ticket timestamp is
    /// refreshed. On success any previous TCP relay connection/tasks are torn down and replaced by
    /// a writer task (draining a 2048-frame channel, skipping frames longer than `u16::MAX`) and
    /// a reader task (forwarding each frame into the connection's inbound channel tagged with the
    /// relay address). Both tasks clear the connection's liveness flag when they exit on I/O
    /// errors, EOF, malformed frames or abort; [`Self::poll_maintenance`] then falls back to the
    /// UDP relay automatically. Finally the active path is set to `RelayTls443` and the
    /// inbound-activity and keepalive timestamps are refreshed.
    ///
    /// # Errors
    ///
    /// Returns [`NetError::NoActiveTransportPath`] when the allocation has no `relay_tls_addr`,
    /// [`NetError::Io`] on connect, write or read failures (timeouts map to
    /// `io::ErrorKind::TimedOut`), and [`NetError::Protocol`] if the bind frame exceeds a `u16`
    /// frame, the ack is truncated, carries an unexpected channel, or is not a matching `BindAck`.
    pub async fn connect_tcp_relay(
        &self,
        relay: &RelayAllocation,
    ) -> Result<ActivePathState, NetError> {
        let tls_addr = normalize_socket_addr(
            relay
                .relay_tls_addr
                .ok_or(NetError::NoActiveTransportPath)?,
        );
        self.set_relay_ticket(relay.clone());

        let stream = tokio::time::timeout(Duration::from_secs(3), TcpStream::connect(tls_addr))
            .await
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "TCP-443 relay connect timeout",
                )
            })??;
        let _ = stream.set_nodelay(true);
        let (mut reader, mut writer) = stream.into_split();

        let bind_raw = Self::encode_relay_bind_datagram(
            self.session_id,
            &self.local_device_id,
            relay.auth_token,
        )?;
        let bind_len = u16::try_from(bind_raw.len())
            .map_err(|_| NetError::Protocol("relay BindSession exceeds u16 frame".into()))?;
        writer.write_all(&bind_len.to_be_bytes()).await?;
        writer.write_all(&bind_raw).await?;
        writer.flush().await?;

        // Read immediate BindAck over TCP
        let ack_len = tokio::time::timeout(Duration::from_secs(3), reader.read_u16())
            .await
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "TCP-443 relay BindAck timeout",
                )
            })?? as usize;
        if ack_len < WireHeader::LEN {
            return Err(NetError::Protocol(
                "TCP-443 relay returned truncated BindAck".into(),
            ));
        }
        let mut ack_buf = vec![0u8; ack_len];
        tokio::time::timeout(Duration::from_secs(3), reader.read_exact(&mut ack_buf))
            .await
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "TCP-443 relay BindAck body timeout",
                )
            })??;
        let ack_hdr = WireHeader::decode(&ack_buf)?;
        if ack_hdr.channel != ChannelKind::RelayEnvelope {
            return Err(NetError::Protocol(
                "unexpected channel on TCP-443 relay BindAck".into(),
            ));
        }
        if let Ok(RelayControlPacket::BindAck {
            session_id,
            peer_bound,
        }) = decode_bincode::<RelayControlPacket>(&ack_buf[WireHeader::LEN..])
        {
            if session_id != self.session_id {
                return Err(NetError::Protocol(
                    "TCP-443 relay session_id mismatch".into(),
                ));
            }
            self.relay_bound_ack.store(true, Ordering::Release);
            self.relay_peer_bound.store(peer_bound, Ordering::Release);
            self.refresh_relay_ticket();
        } else {
            return Err(NetError::Protocol(
                "expected RelayControlPacket::BindAck from TCP-443 relay".into(),
            ));
        }

        // Replace any prior TCP relay connection and worker tasks cleanly. The old inbound
        // receiver is dropped here so its reader task sees a closed channel and exits.
        self.clear_tcp_relay().await;

        let (out_tx, mut out_rx) = mpsc::channel::<Bytes>(2048);
        let (inbound_tx, inbound_rx) = mpsc::channel::<(Bytes, SocketAddr)>(2048);
        let alive = Arc::new(AtomicBool::new(true));
        let writer_alive = Arc::clone(&alive);
        let writer_task = tokio::spawn(async move {
            // Clears the connection's liveness flag on any exit path, including abort.
            let _dead_guard = TcpConnectionGuard(writer_alive);
            while let Some(datagram) = out_rx.recv().await {
                let Ok(len) = u16::try_from(datagram.len()) else {
                    continue;
                };
                if writer.write_all(&len.to_be_bytes()).await.is_err() {
                    break;
                }
                if writer.write_all(&datagram).await.is_err() {
                    break;
                }
            }
        });

        let reader_alive = Arc::clone(&alive);
        let reader_task = tokio::spawn(async move {
            let _dead_guard = TcpConnectionGuard(reader_alive);
            loop {
                let Ok(len) = reader.read_u16().await else {
                    break;
                };
                let len = len as usize;
                if len < WireHeader::LEN {
                    break;
                }
                let mut frame = vec![0u8; len];
                if reader.read_exact(&mut frame).await.is_err() {
                    break;
                }
                if inbound_tx
                    .send((Bytes::from(frame), tls_addr))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });

        *self.tcp_inbound_rx.lock().await = Some(inbound_rx);
        *self.tcp_tx.write() = Some(TcpRelayConnection {
            addr: tls_addr,
            tx: out_tx,
            alive,
        });
        {
            let mut tasks = self.tcp_tasks.lock();
            tasks.push(writer_task);
            tasks.push(reader_task);
        }

        let path = ActivePathState {
            tier: TransportTier::RelayTls443,
            remote_addr: tls_addr,
            is_relayed: true,
            rtt_us: 0,
        };
        *self.active_path.write() = Some(path);
        *self.last_inbound_instant.lock() = Instant::now();
        *self.last_relay_keepalive.lock() = Instant::now();
        Ok(path)
    }

    /// Transmits authenticated `PeerPunchPingAuth` probes to all expanded peer candidates.
    ///
    /// Targets are produced by `expand_hole_punch_targets(peer_nat, peer_candidates, 16)`;
    /// candidates unreachable from the socket's address family are skipped. Each probe carries
    /// `punch_token`, `local_device_id`, the candidate tier, a fresh microsecond timestamp and a
    /// MAC from the session cipher (`compute_punch_mac`). Send failures are ignored.
    ///
    /// Never calls `recv_from` on the socket, so it is safe to run from background P2P promotion
    /// tasks while another task owns receives through [`Self::recv_event`] without stealing
    /// packets from it.
    ///
    /// # Errors
    ///
    /// Returns an error only if the local socket address cannot be read.
    pub async fn send_punch_probes_only(
        &self,
        local_device_id: &str,
        punch_token: u64,
        peer_nat: NatType,
        peer_candidates: &[EndpointCandidate],
    ) -> Result<(), NetError> {
        let targets = expand_hole_punch_targets(peer_nat, peer_candidates, 16);
        let socket_is_v6 = self.socket.local_addr()?.is_ipv6();

        for cand in &targets {
            if to_socket_target(socket_is_v6, cand.addr).is_none() {
                continue;
            }
            let send_ts_us = Self::now_us();
            let auth_mac = self.cipher.compute_punch_mac(
                self.session_id,
                punch_token,
                local_device_id,
                cand.tier,
                send_ts_us,
            );
            let ping = StunProbeMessage::PeerPunchPingAuth {
                punch_token,
                sender_device_id: local_device_id.to_string(),
                tier: cand.tier,
                send_ts_us,
                auth_mac,
            };
            if let Ok(pkt) = encode_stun_datagram(&ping) {
                let _ = self.send_udp_to(&pkt, cand.addr).await;
            }
        }
        Ok(())
    }

    /// Installs relay hot-standby and races it against authenticated UDP hole-punch probes.
    ///
    /// When `relay_ticket` is `Some`, the ticket is stored and `relay_bound_ack` is cleared. If
    /// `local_nat` is `NatType::UdpBlocked` and the ticket has a `relay_tls_addr`, a TCP-443 relay
    /// connection is attempted first and returned immediately on success. Otherwise the active
    /// path is set to `RelayUdp` only when no path is installed yet.
    ///
    /// The race runs `rounds.max(3)` rounds with a relay ticket, or `rounds.max(1)` without one.
    /// Each round first sends a UDP `BindSession` while fewer than 3 attempts have been made and
    /// no `BindAck` has arrived, then sends punch probes during the first `rounds.max(1)` rounds,
    /// and waits `round_interval` (shortened to at most 30 ms for extra BindAck retry rounds).
    /// Inbound datagrams are read directly from the socket and parsed with
    /// [`Self::handle_raw_datagram`]; decoded media/control events are queued for
    /// [`Self::recv_event`] so nothing is discarded during the race. The race returns early once
    /// a non-relayed path at tier `Ipv4HolePunch` or better is active, or once there are no peer
    /// candidates to probe and `BindAck` has arrived.
    ///
    /// After the rounds, if no direct path won and no UDP `BindAck` arrived, a TCP-443 relay
    /// connection is attempted when `relay_tls_addr` is present. Malformed inbound datagrams and
    /// failed TCP relay attempts during the race are ignored.
    ///
    /// Returns the active path, or `Ok(None)` only if no path at all could be installed.
    ///
    /// # Errors
    ///
    /// Propagates errors from encoding the bind request and from sending punch probes.
    pub async fn start_punch_and_relay_race(
        &self,
        peer_nat: NatType,
        peer_candidates: &[EndpointCandidate],
        relay_ticket: Option<&RelayAllocation>,
        rounds: usize,
        round_interval: Duration,
    ) -> Result<Option<ActivePathState>, NetError> {
        let local_udp_blocked = *self.local_nat.read() == Some(NatType::UdpBlocked);

        if let Some(relay) = relay_ticket {
            self.set_relay_ticket(relay.clone());
            self.relay_bound_ack.store(false, Ordering::Release);

            // If local network completely blocks UDP, jump straight to TCP-443 disguised relay!
            if local_udp_blocked && relay.relay_tls_addr.is_some() {
                if let Ok(tcp_path) = self.connect_tcp_relay(relay).await {
                    return Ok(Some(tcp_path));
                }
            }

            let relay_udp_addr = normalize_socket_addr(relay.relay_udp_addr);
            let mut guard = self.active_path.write();
            if guard.is_none() {
                *guard = Some(ActivePathState {
                    tier: TransportTier::RelayUdp,
                    remote_addr: relay_udp_addr,
                    is_relayed: true,
                    rtt_us: 0,
                });
            }
        }

        let total_rounds = if relay_ticket.is_some() {
            rounds.max(3)
        } else {
            rounds.max(1)
        };
        let mut udp_bind_attempts = 0usize;
        let mut buf = [0u8; 4096];

        for round in 0..total_rounds {
            // Retry UDP BindSession up to 3 times if BindAck has not yet arrived
            if let Some(relay) = relay_ticket {
                if udp_bind_attempts < 3 && !self.relay_bound_ack.load(Ordering::Acquire) {
                    udp_bind_attempts += 1;
                    let bind_raw = Self::encode_relay_bind_datagram(
                        self.session_id,
                        &self.local_device_id,
                        relay.auth_token,
                    )?;
                    let _ = self.send_udp_to(&bind_raw, relay.relay_udp_addr).await;
                    *self.last_relay_keepalive.lock() = Instant::now();
                }
            }

            if round < rounds.max(1) && !peer_candidates.is_empty() {
                self.send_punch_probes_only(
                    &self.local_device_id,
                    self.punch_token,
                    peer_nat,
                    peer_candidates,
                )
                .await?;
            }

            // If caller requested fewer punch rounds than the 3 BindSession retries and BindAck
            // already arrived with no direct candidates left to probe, exit early without delay.
            if round >= rounds.max(1) && self.relay_bound_ack.load(Ordering::Acquire) {
                break;
            }

            let wait_dur = if round >= rounds.max(1) {
                round_interval.min(Duration::from_millis(30))
            } else {
                round_interval
            };
            let deadline = tokio::time::Instant::now() + wait_dur;
            while tokio::time::Instant::now() < deadline {
                let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(rem, self.socket.recv_from(&mut buf)).await {
                    Ok(Ok((n, raw_src))) => {
                        let src = normalize_socket_addr(raw_src);
                        if let Ok(Some(ev)) = self.handle_raw_datagram(&buf[..n], src).await {
                            // Never discard early encrypted control/media packets that arrive
                            // during the punch race! Queue them for `recv_event()`.
                            if !matches!(ev, InboundMediaEvent::PathPromoted(_)) {
                                self.ready_events.lock().push_back(ev);
                            }
                        }
                        if let Some(path) = self.active_path() {
                            if !path.is_relayed && path.tier <= TransportTier::Ipv4HolePunch {
                                return Ok(Some(path));
                            }
                        }
                        if peer_candidates.is_empty()
                            && self.relay_bound_ack.load(Ordering::Acquire)
                        {
                            return Ok(self.active_path());
                        }
                    }
                    _ => break,
                }
            }
        }

        // If neither direct P2P nor UDP Relay BindAck succeeded, fall back to TCP-443 Relay if available!
        if let Some(relay) = relay_ticket {
            let direct_won = self
                .active_path()
                .is_some_and(|p| !p.is_relayed && p.tier <= TransportTier::Ipv4HolePunch);
            if !direct_won
                && !self.relay_bound_ack.load(Ordering::Acquire)
                && relay.relay_tls_addr.is_some()
            {
                if let Ok(tcp_path) = self.connect_tcp_relay(relay).await {
                    return Ok(Some(tcp_path));
                }
            }
        }

        Ok(self.active_path())
    }

    /// Retransmits due reliable control messages until they are acknowledged.

    /// Seals `plaintext` into an encrypted datagram and sends it over the active path.
    ///
    /// Allocates the next `packet_seq`, sets `FLAG_ENCRYPTED`, adds `FLAG_RELAYED` on relayed
    /// paths, and uses the low 32 bits of the current Unix time as the header timestamp. Every
    /// retransmission is sealed with a fresh `packet_seq`, so ciphertexts never reuse a nonce.
    ///
    /// # Errors
    ///
    /// Returns [`NetError::NoActiveTransportPath`] when no path is installed, and propagates
    /// cipher and send errors.
    async fn send_encrypted_datagram(
        &self,
        channel: ChannelKind,
        extra_flags: u16,
        plaintext: &[u8],
    ) -> Result<(), NetError> {
        let path = self
            .active_path()
            .ok_or_else(|| NetError::NoActiveTransportPath)?;
        let seq = self.tx_seq.fetch_add(1, Ordering::Relaxed);
        let mut flags = WireHeader::FLAG_ENCRYPTED | extra_flags;
        if path.is_relayed {
            flags |= WireHeader::FLAG_RELAYED;
        }
        let hdr = WireHeader::new(channel, flags, self.session_id, seq, Self::now_us() as u32);
        let datagram = self.cipher.seal_datagram(hdr, plaintext)?;
        self.send_over_path(path, datagram).await
    }

    /// Transmits a `ControlAckPacket` with `FLAG_URGENT | FLAG_CONTROL_ACK` on the active path.
    ///
    /// When no active path is installed yet (for example during the punch race), the ack is sent
    /// directly over UDP to `fallback_src`, the address the reliable control datagram arrived
    /// from. Encoding and send failures are ignored.
    async fn send_control_ack(&self, ack: &ControlAckPacket, fallback_src: SocketAddr) {
        let Ok(body) = encode_bincode(ack) else {
            return;
        };
        if self.active_path().is_some() {
            let _ = self
                .send_encrypted_datagram(
                    ChannelKind::Control,
                    WireHeader::FLAG_URGENT | WireHeader::FLAG_CONTROL_ACK,
                    &body,
                )
                .await;
        } else {
            let seq = self.tx_seq.fetch_add(1, Ordering::Relaxed);
            let flags =
                WireHeader::FLAG_ENCRYPTED | WireHeader::FLAG_URGENT | WireHeader::FLAG_CONTROL_ACK;
            let hdr = WireHeader::new(
                ChannelKind::Control,
                flags,
                self.session_id,
                seq,
                Self::now_us() as u32,
            );
            if let Ok(datagram) = self.cipher.seal_datagram(hdr, &body) {
                let _ = self.send_udp_to(&datagram, fallback_src).await;
            }
        }
    }

    /// Prepends a `ReliableControlHeader` carrying `reliable_seq` and the current receive
    /// `cumulative_ack` (piggybacked ack) to the encoded control message.
    ///
    /// # Errors
    ///
    /// Propagates bincode encoding errors from the header.
    fn build_reliable_control_payload(
        &self,
        reliable_seq: u32,
        control_bytes: &[u8],
    ) -> Result<Bytes, NetError> {
        let cumulative_ack = self.rx_reliable.lock().cumulative_ack;
        let rel_hdr = ReliableControlHeader {
            reliable_seq,
            cumulative_ack,
        };
        let hdr_bytes = encode_bincode(&rel_hdr)?;
        let mut framed = BytesMut::with_capacity(hdr_bytes.len() + control_bytes.len());
        framed.extend_from_slice(&hdr_bytes);
        framed.extend_from_slice(control_bytes);
        Ok(framed.freeze())
    }

    /// Returns `true` for a non-empty `InputBatch` consisting solely of pointer-move events
    /// (`MouseMoveAbsolute` / `MouseMoveRelative`), which use the unreliable latest-state-wins
    /// path instead of the reliable control stream.
    fn is_pure_pointer_move(msg: &ControlMessage) -> bool {
        matches!(
            msg,
            ControlMessage::InputBatch(events)
                if !events.is_empty()
                    && events.iter().all(|event| matches!(
                        event,
                        InputEvent::MouseMoveAbsolute { .. } | InputEvent::MouseMoveRelative { .. }
                    ))
        )
    }

    /// Returns `true` for idempotent liveness messages (`Ping` / `Pong`), which bypass the
    /// reliable stream and are sent as urgent single-datagram messages so heartbeats are never
    /// blocked behind large pending or slowly fragmented reliable traffic.
    fn is_unreliable_liveness(msg: &ControlMessage) -> bool {
        matches!(
            msg,
            ControlMessage::Ping { .. } | ControlMessage::Pong { .. }
        )
    }

    /// Returns `true` for time-sensitive shard-level NACK feedback (`SelectiveNack` /
    /// `SelectiveNackSubstream`). These expire within tens of milliseconds and must never block
    /// the ordered reliable control stream during packet loss.
    fn is_unreliable_video_nack(msg: &ControlMessage) -> bool {
        matches!(
            msg,
            ControlMessage::VideoFeedback(
                VideoFeedback::SelectiveNack { .. } | VideoFeedback::SelectiveNackSubstream { .. }
            )
        )
    }

    /// Returns `true` when `msg` is a non-empty `InputBatch` consisting solely of
    /// `MouseMoveAbsolute` events (safe to drop out-of-order older packets).
    fn is_pure_abs_pointer_move(msg: &ControlMessage) -> bool {
        matches!(
            msg,
            ControlMessage::InputBatch(events)
                if !events.is_empty()
                    && events
                        .iter()
                        .all(|event| matches!(event, InputEvent::MouseMoveAbsolute { .. }))
        )
    }

    /// Updates `slot` monotonically if `seq > prev`, returning `true` when `seq` is newer.
    fn accept_newer_seq(slot: &AtomicU64, seq: u64) -> bool {
        let mut prev = slot.load(Ordering::Relaxed);
        loop {
            if seq <= prev {
                return false;
            }
            match slot.compare_exchange_weak(prev, seq, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return true,
                Err(actual) => prev = actual,
            }
        }
    }

    /// Sends a control message with ordered, reliable, retransmitted delivery, except for
    /// liveness messages and pure pointer-move batches which use the unreliable path.
    ///
    /// `Ping` and `Pong` are idempotent liveness messages: they are encoded and sent once on
    /// `ChannelKind::Control` with `FLAG_URGENT` (no reliable header), consuming no reliable
    /// sequence number and never touching or blocking the reliable queue. Likewise a non-empty
    /// `InputBatch` whose events are all `MouseMoveAbsolute` or `MouseMoveRelative` is sent
    /// once with `FLAG_URGENT` (fragmented if needed). Any batch containing a button, wheel,
    /// touch, stylus, keyboard or other event — and every other `ControlMessage` — uses the
    /// reliable path.
    ///
    /// On the reliable path, earlier pending messages are first pumped via
    /// `poll_reliable_retransmits`. Before a reliable sequence number is allocated, the encoded
    /// message is checked against `MAX_FRAGMENTED_MESSAGE_BYTES` (using the conservative
    /// `RELIABLE_CONTROL_HEADER_MAX_LEN` bound and then the exact framed payload length) and the
    /// send queue is checked against `MAX_PENDING_RELIABLE_CONTROL_MESSAGES` and
    /// `MAX_PENDING_RELIABLE_CONTROL_BYTES`. Any rejection returns an error with the sequence
    /// counter and queue completely unchanged, so no permanent sequence gap can be created. The
    /// accepted message is prefixed with a `ReliableControlHeader` carrying the next
    /// `reliable_seq` and the current cumulative receive ack, then queued with zero retries and
    /// committed together with the sequence increment under the queue lock. Unacknowledged state
    /// messages are never evicted by a retry limit or a queue-size cap: they stay queued and are
    /// retransmitted until acknowledged or the session ends; when the queue is full new messages
    /// are rejected rather than evicting unacked entries. The framed payload is sent on
    /// `ChannelKind::Control` with `FLAG_URGENT | FLAG_RELIABLE_CONTROL` and is fragmented
    /// when it exceeds `MAX_FRAGMENT_PAYLOAD`.
    ///
    /// The queue entry is inserted before sending, so a message whose initial send fails (for
    /// example because no path is active yet) stays queued for retransmission once a path exists.
    ///
    /// # Errors
    ///
    /// Returns bincode encoding errors, [`NetError::Protocol`] if the framed message exceeds
    /// `MAX_FRAGMENTED_MESSAGE_BYTES` or the reliable send queue is full, and send errors from
    /// the active path.
    pub async fn send_control(&self, msg: &ControlMessage) -> Result<(), NetError> {
        self.send_control_with_admission(msg)
            .await?
            .first_send_result
    }

    /// Admits a reliable recovery control message, distinguishing pre-admission rejection from
    /// a later initial-send failure. `Err` is returned before any queue mutation or send attempt.
    /// `Ok` proves reliable-queue ownership; its nested result reports the initial send attempt.
    /// Messages that would use an unreliable early-exit path are rejected by this recovery API.
    pub async fn admit_control_for_recovery(
        &self,
        msg: &ControlMessage,
    ) -> Result<ControlAdmission, NetError> {
        if Self::is_pure_pointer_move(msg)
            || Self::is_unreliable_liveness(msg)
            || Self::is_unreliable_video_nack(msg)
        {
            return Err(NetError::Protocol(
                "recovery admission requires a reliable control message".into(),
            ));
        }
        self.send_control_with_admission(msg).await
    }

    async fn send_control_with_admission(
        &self,
        msg: &ControlMessage,
    ) -> Result<ControlAdmission, NetError> {
        if Self::is_pure_pointer_move(msg)
            || Self::is_unreliable_liveness(msg)
            || Self::is_unreliable_video_nack(msg)
        {
            let body = encode_bincode(msg)?;
            let first_send_result = self
                .send_fragmentable(ChannelKind::Control, true, &body)
                .await;
            return Ok(ControlAdmission { first_send_result });
        }
        if self.has_pending_reliable.load(Ordering::Relaxed) {
            let _ = self.poll_reliable_retransmits().await;
        }
        let control_bytes = encode_bincode(msg)?;

        // Conservative pre-check against the worst-case reliable header size, before touching
        // the sequence counter or queue. The exact framed length is checked again below.
        if control_bytes
            .len()
            .saturating_add(RELIABLE_CONTROL_HEADER_MAX_LEN)
            > MAX_FRAGMENTED_MESSAGE_BYTES
        {
            return Err(NetError::Protocol(format!(
                "reliable control message too large: {} payload bytes plus header exceeds {} byte limit",
                control_bytes.len(),
                MAX_FRAGMENTED_MESSAGE_BYTES
            )));
        }

        let framed = {
            let mut q = self.tx_reliable_queue.lock();
            if q.len() >= MAX_PENDING_RELIABLE_CONTROL_MESSAGES {
                return Err(NetError::Protocol(format!(
                    "reliable control queue full: {} messages awaiting acknowledgement (limit {})",
                    q.len(),
                    MAX_PENDING_RELIABLE_CONTROL_MESSAGES
                )));
            }
            let queued_bytes: usize = q.values().map(|entry| entry.control_bytes.len()).sum();
            if queued_bytes.saturating_add(control_bytes.len()) > MAX_PENDING_RELIABLE_CONTROL_BYTES
            {
                return Err(NetError::Protocol(format!(
                    "reliable control queue full: {} + {} queued bytes exceeds {} byte limit",
                    queued_bytes,
                    control_bytes.len(),
                    MAX_PENDING_RELIABLE_CONTROL_BYTES
                )));
            }

            // Validate the exact framed payload with a candidate sequence number without
            // advancing the counter, then commit sequence + queue entry together under the lock.
            let candidate_seq = self.tx_reliable_seq.load(Ordering::Relaxed);
            let framed = self.build_reliable_control_payload(candidate_seq, &control_bytes)?;
            if framed.len() > MAX_FRAGMENTED_MESSAGE_BYTES {
                return Err(NetError::Protocol(format!(
                    "reliable control message too large: {} framed bytes exceeds {} byte limit",
                    framed.len(),
                    MAX_FRAGMENTED_MESSAGE_BYTES
                )));
            }
            self.tx_reliable_seq
                .store(candidate_seq.wrapping_add(1), Ordering::Relaxed);
            q.insert(
                candidate_seq,
                PendingReliableControl {
                    control_bytes,
                    last_sent: Instant::now(),
                    retries: 0,
                },
            );
            self.has_pending_reliable.store(true, Ordering::Release);
            framed
        };
        self.maintenance_notify.notify_one();

        let first_send_result = self
            .send_fragmentable_with_flags(
                ChannelKind::Control,
                WireHeader::FLAG_URGENT | WireHeader::FLAG_RELIABLE_CONTROL,
                &framed,
            )
            .await;
        Ok(ControlAdmission { first_send_result })
    }

    /// Sends a control message without reliable framing, sequencing or retransmission.
    ///
    /// Carries only `FLAG_URGENT` (plus `FLAG_FRAGMENT` when fragmented), so the message is
    /// delivered at most once. Useful for raw compatibility tests.
    ///
    /// # Errors
    ///
    /// Propagates encoding, size-limit and send errors like [`Self::send_control`].
    pub async fn send_control_unreliable(&self, msg: &ControlMessage) -> Result<(), NetError> {
        let body = encode_bincode(msg)?;
        self.send_fragmentable(ChannelKind::Control, true, &body)
            .await
    }

    /// Sends a cursor update on `ChannelKind::CursorFastPath` as an urgent, unreliable message.
    ///
    /// Updates larger than `MAX_FRAGMENT_PAYLOAD` (large cursor shapes) are fragmented and
    /// reassembled by the peer. Shape-carrying updates establish the receiver's bitmap cache, so
    /// a second independent copy is sent immediately (with its own fragment message id) to keep a
    /// single lost datagram from leaving the client without a bitmap until the next low-rate
    /// shape refresh.
    ///
    /// # Errors
    ///
    /// Propagates encoding, size-limit and send errors from the first copy.
    pub async fn send_cursor(&self, cursor: &CursorFastUpdate) -> Result<(), NetError> {
        let body = encode_bincode(cursor)?;
        self.send_fragmentable(ChannelKind::CursorFastPath, true, &body)
            .await?;
        if cursor.shape.is_some() {
            // Best-effort redundant copy for the bitmap-establishing update.
            let _ = self
                .send_fragmentable(ChannelKind::CursorFastPath, true, &body)
                .await;
        }
        Ok(())
    }

    /// Sets `FLAG_URGENT` when `urgent` is true and delegates to
    /// `send_fragmentable_with_flags`.
    async fn send_fragmentable(
        &self,
        channel: ChannelKind,
        urgent: bool,
        body: &[u8],
    ) -> Result<(), NetError> {
        let flags = if urgent { WireHeader::FLAG_URGENT } else { 0 };
        self.send_fragmentable_with_flags(channel, flags, body)
            .await
    }

    /// Sends a Control / CursorFastPath / AudioFrame payload, fragmenting it when needed.
    ///
    /// Payloads up to `MAX_FRAGMENT_PAYLOAD` are sent as a single sealed datagram. Larger ones
    /// (app catalogs, PNG clipboards up to 8 MiB, cursor shape bitmaps, multi-channel lossless
    /// 48 kHz PCM audio) are split into `body.len().div_ceil(MAX_FRAGMENT_PAYLOAD)` chunks. Each
    /// chunk is sealed as a `FLAG_FRAGMENT` datagram whose plaintext is the 8-byte big-endian
    /// `[message_id u32 | index u16 | count u16]` header followed by the chunk. The task yields
    /// to the executor after every `FRAGMENT_PACING_BATCH` (32) fragments and pauses for
    /// `FRAGMENT_PACING_INTERVAL` (250 µs) before the next burst, so large messages (5000+
    /// fragments) pace their `packet_seq` advance and do not flood the socket; small messages and
    /// bursts shorter than one batch incur no delay. Reassembly is done by `accept_fragment`.
    ///
    /// A send error mid-way abandons the remaining fragments; the receiver discards the partial
    /// message when it expires after `CONTROL_REASSEMBLY_TIMEOUT`.
    ///
    /// # Errors
    ///
    /// Returns [`NetError::Protocol`] if `body` exceeds `MAX_FRAGMENTED_MESSAGE_BYTES` (8 MiB),
    /// and propagates sealing and send errors from the active path.
    async fn send_fragmentable_with_flags(
        &self,
        channel: ChannelKind,
        extra_flags: u16,
        body: &[u8],
    ) -> Result<(), NetError> {
        if body.len() <= MAX_FRAGMENT_PAYLOAD {
            return self
                .send_encrypted_datagram(channel, extra_flags, body)
                .await;
        }
        if body.len() > MAX_FRAGMENTED_MESSAGE_BYTES {
            return Err(NetError::Protocol(format!(
                "message too large to fragment: {} bytes",
                body.len()
            )));
        }

        let message_id = self.tx_msg_id.fetch_add(1, Ordering::Relaxed);
        let fragment_count = body.len().div_ceil(MAX_FRAGMENT_PAYLOAD);
        for (index, chunk) in body.chunks(MAX_FRAGMENT_PAYLOAD).enumerate() {
            let mut plain = BytesMut::with_capacity(CONTROL_FRAGMENT_HEADER_LEN + chunk.len());
            plain.put_u32(message_id);
            plain.put_u16(index as u16);
            plain.put_u16(fragment_count as u16);
            plain.extend_from_slice(chunk);
            self.send_encrypted_datagram(channel, extra_flags | WireHeader::FLAG_FRAGMENT, &plain)
                .await?;
            // Let the receiver drain between bursts rather than dumping thousands of fragments
            // (and advancing packet_seq that many times) in a single burst.
            if (index + 1) % FRAGMENT_PACING_BATCH == 0 && index + 1 < fragment_count {
                tokio::task::yield_now().await;
                tokio::time::sleep(FRAGMENT_PACING_INTERVAL).await;
            }
        }
        Ok(())
    }

    /// Sends an encoded `AudioPacket` on `ChannelKind::AudioFrame` as an urgent message.
    ///
    /// Packets larger than `MAX_FRAGMENT_PAYLOAD` are fragmented and reassembled by the peer.
    ///
    /// # Errors
    ///
    /// Propagates encoding, size-limit and send errors.
    pub async fn send_audio(&self, audio: &AudioPacket) -> Result<(), NetError> {
        let body = encode_audio_packet(audio)?;
        self.send_fragmentable(ChannelKind::AudioFrame, true, &body)
            .await
    }

    /// Sends one encoded video FEC shard on `ChannelKind::VideoShard` without `FLAG_URGENT`.
    ///
    /// Writes `VideoShardHeader` followed by `shard.payload` as the plaintext of a single sealed
    /// datagram. Shards are never fragmented; the FEC packetizer sizes each shard to fit one safe
    /// UDP datagram (`MAX_VIDEO_SHARD_PAYLOAD`).
    ///
    /// # Errors
    ///
    /// Propagates sealing and send errors from the active path.
    pub async fn send_video_shard(&self, shard: &EncodedVideoShard) -> Result<(), NetError> {
        let path = self
            .active_path()
            .ok_or_else(|| NetError::NoActiveTransportPath)?;
        let seq = self.tx_seq.fetch_add(1, Ordering::Relaxed);
        let mut flags = WireHeader::FLAG_ENCRYPTED;
        if path.is_relayed {
            flags |= WireHeader::FLAG_RELAYED;
        }
        let wire = WireHeader::new(
            ChannelKind::VideoShard,
            flags,
            self.session_id,
            seq,
            Self::now_us() as u32,
        );
        let hdr_buf = shard.header.encode_to_array();
        let datagram = self
            .cipher
            .seal_datagram_parts(wire, &hdr_buf, &shard.payload)?;
        self.send_over_path(path, datagram).await
    }

    /// Retransmits due reliable control messages until they are acknowledged.
    ///
    /// Returns immediately when no active path is installed, leaving the queue untouched. Every
    /// queued message stays in the queue until acknowledged or the session ends; there is no
    /// retry limit and no eviction. A message is retransmitted once the time since `last_sent`
    /// reaches the RTO `min(80 ms * 2^min(retries, 3), 400 ms)` (80, 160, 320, then 400 ms),
    /// incrementing `retries` and refreshing `last_sent`. At most 8 messages are retransmitted per
    /// call, in reliable sequence order. Retransmit send failures are ignored.
    ///
    /// # Errors
    ///
    /// Always returns `Ok(())`; encode and send failures are ignored.
    async fn poll_reliable_retransmits(&self) -> Result<(), NetError> {
        if self.active_path().is_none() {
            return Ok(());
        }
        let now = Instant::now();
        let mut due: Vec<(u32, Bytes)> = Vec::new();
        {
            let mut q = self.tx_reliable_queue.lock();
            for (&seq, entry) in q.iter_mut() {
                let rto = Self::reliable_control_rto(entry.retries);
                if now.saturating_duration_since(entry.last_sent) >= rto {
                    entry.last_sent = now;
                    entry.retries = entry.retries.saturating_add(1);
                    due.push((seq, entry.control_bytes.clone()));
                    if due.len() >= 8 {
                        break;
                    }
                }
            }
            self.has_pending_reliable
                .store(!q.is_empty(), Ordering::Release);
        }

        for (seq, control_bytes) in due {
            if let Ok(framed) = self.build_reliable_control_payload(seq, &control_bytes) {
                let _ = self
                    .send_fragmentable_with_flags(
                        ChannelKind::Control,
                        WireHeader::FLAG_URGENT | WireHeader::FLAG_RELIABLE_CONTROL,
                        &framed,
                    )
                    .await;
            }
        }
        Ok(())
    }

    /// Pops the next event decoded outside a receive wait (punch race or reliable reordering).
    fn take_ready_event(&self) -> Option<InboundMediaEvent> {
        self.ready_events.lock().pop_front()
    }

    /// Returns the earliest absolute instant at which [`Self::poll_maintenance`] has actionable
    /// work, or `None` when idle:
    ///
    /// * reliable control retransmission deadlines while an active path exists;
    /// * relay keepalive dues when a stored ticket is still valid, using the ticket-TTL interval;
    /// * direct-path failback when a valid relay ticket can take over;
    /// * a short TCP relay liveness poll while a TCP connection record exists.
    fn next_maintenance_deadline(&self, now: Instant) -> Option<Instant> {
        let mut next: Option<Instant> = None;
        let mut schedule = |deadline: Instant| {
            next = Some(next.map_or(deadline, |current| current.min(deadline)));
        };

        let active_path = self.active_path();
        let valid_ticket = self.has_valid_relay_ticket();

        // Without an active path `poll_reliable_retransmits` leaves the queue untouched, so only
        // schedule its RTOs once a path is installed (`set_direct_peer` / ticket / promotion
        // notify the receive driver when that changes).
        if active_path.is_some() && self.has_pending_reliable.load(Ordering::Acquire) {
            let queue = self.tx_reliable_queue.lock();
            for entry in queue.values() {
                schedule(entry.last_sent + Self::reliable_control_rto(entry.retries));
            }
        }

        if let Some(ticket) = valid_ticket.as_ref() {
            let interval = Self::relay_keepalive_interval(ticket);
            schedule(*self.last_relay_keepalive.lock() + interval);
            if let Some(path) = active_path
                && !path.is_relayed
            {
                let timeout = *self.direct_failback_timeout.read();
                schedule(*self.last_inbound_instant.lock() + timeout);
            }
        }

        // A dead TCP relay connection is cleared before more input is read, so continuous
        // inbound traffic cannot push the check out by 80 ms on every iteration; a live
        // connection only needs the periodic liveness poll.
        if let Some(conn) = self.tcp_tx.read().as_ref() {
            if conn.alive.load(Ordering::Acquire) {
                schedule(now + TCP_RELAY_LIVENESS_INTERVAL);
            } else {
                schedule(now);
            }
        }

        next
    }

    /// Runs periodic transport maintenance and reports a path change.
    ///
    /// In order:
    /// 0. If a TCP-443 relay connection exists but its reader/writer task marked it dead (EOF,
    ///    I/O error or abort), tears that connection down. When `RelayTls443` is still the
    ///    active path, falls back to `RelayUdp`: sends a UDP `BindSession` to
    ///    `relay_udp_addr`, refreshes the still-valid ticket/keepalive timestamps, installs
    ///    `RelayUdp` and returns the new path.
    /// 1. Retransmits unacknowledged `FLAG_RELIABLE_CONTROL` messages when any are queued.
    /// 2. If a stored relay ticket is still valid, sends a `BindSession` keepalive once the
    ///    ticket-TTL-derived interval (`ttl / 3`, clamped to 1..=15 s) has passed since the last
    ///    one, so NAT bindings and the relay allocation stay live. The keepalive goes through
    ///    the live TCP relay writer
    ///    (`try_send`); if that send fails because the writer is gone (closed/dead) the dead TCP
    ///    connection is cleared and, when it was the active path, fails back to `RelayUdp`; on
    ///    channel backpressure (full) or when no TCP relay is connected the keepalive is sent over
    ///    UDP to `relay_udp_addr`. Only a keepalive that was actually sent refreshes the stored
    ///    relay ticket timestamp, extending its local TTL so an active session keeps relay
    ///    hot-standby past the ticket's initial lifetime. Without a valid ticket the call returns
    ///    `Ok(None)` at this point.
    /// 3. If the active path is not relayed and nothing has arrived for longer than the failback
    ///    timeout (default 2.5 s, see [`Self::set_direct_failback_timeout`]), fails back to the
    ///    relay: the live TCP relay if present; else a new TCP-443 connection when `local_nat` is
    ///    `UdpBlocked` and `relay_tls_addr` is present; else `RelayUdp` after sending a
    ///    `BindSession`. The new path is installed, inbound activity is reset, and the path is
    ///    returned.
    ///
    /// # Errors
    ///
    /// Propagates connection errors from the TCP-443 failback branch; other encode and send
    /// failures are ignored.
    pub async fn poll_maintenance(&self) -> Result<Option<ActivePathState>, NetError> {
        if self.has_pending_reliable.load(Ordering::Relaxed) {
            let _ = self.poll_reliable_retransmits().await;
        }

        let active_tier = self.active_path().map(|path| path.tier);

        // A dead TCP relay connection (reader/writer exited or was aborted) must not linger as
        // the active path: tear it down, and if it was active fail back to the UDP relay now.
        let tcp_dead = self
            .tcp_tx
            .read()
            .as_ref()
            .is_some_and(|conn| !conn.alive.load(Ordering::Acquire));
        if tcp_dead {
            self.clear_tcp_relay().await;
        }
        if active_tier == Some(TransportTier::RelayTls443) && self.live_tcp_relay().is_none() {
            let Some(ticket) = self.has_valid_relay_ticket() else {
                return Ok(None);
            };
            let next_path = self.failback_to_udp_relay(&ticket).await;
            return Ok(Some(next_path));
        }

        let Some(ticket) = self.has_valid_relay_ticket() else {
            return Ok(None);
        };

        // Periodic Relay keepalive, paced from the ticket TTL.
        let keepalive_interval = Self::relay_keepalive_interval(&ticket);
        let should_keepalive = {
            let mut last_ka = self.last_relay_keepalive.lock();
            if last_ka.elapsed() >= keepalive_interval {
                *last_ka = Instant::now();
                true
            } else {
                false
            }
        };
        if should_keepalive {
            if let Ok(bind_raw) = Self::encode_relay_bind_datagram(
                self.session_id,
                &self.local_device_id,
                ticket.auth_token,
            ) {
                let mut sent_via_tcp = false;
                let mut tcp_failed = false;
                if let Some((_, tx, alive)) = self.live_tcp_relay() {
                    match tx.try_send(bind_raw.clone()) {
                        Ok(()) => sent_via_tcp = true,
                        // Slow TCP link / full queue: keep TCP, send the keepalive over UDP so
                        // the relay allocation and NAT bindings remain live.
                        Err(mpsc::error::TrySendError::Full(_)) => {}
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            alive.store(false, Ordering::Release);
                            tcp_failed = true;
                        }
                    }
                } else if self.tcp_tx.read().is_some() {
                    // A connection record exists but its tasks already marked it dead.
                    tcp_failed = true;
                }
                if tcp_failed {
                    self.clear_tcp_relay().await;
                    if active_tier == Some(TransportTier::RelayTls443) {
                        let next_path = self.failback_to_udp_relay(&ticket).await;
                        return Ok(Some(next_path));
                    }
                }
                if sent_via_tcp {
                    self.refresh_relay_ticket();
                } else if self
                    .send_udp_to(&bind_raw, ticket.relay_udp_addr)
                    .await
                    .is_ok()
                {
                    self.refresh_relay_ticket();
                }
            }
        }

        // Dead Direct-P2P path detection -> automatic failback to Relay!
        let failback_timeout = *self.direct_failback_timeout.read();
        if let Some(curr) = self.active_path() {
            let silence = self.last_inbound_instant.lock().elapsed();
            if !curr.is_relayed && silence > failback_timeout {
                let tcp_active = self.live_tcp_relay().map(|(addr, _, _)| addr);
                let next_path = if let Some(tls_addr) = tcp_active {
                    ActivePathState {
                        tier: TransportTier::RelayTls443,
                        remote_addr: tls_addr,
                        is_relayed: true,
                        rtt_us: 0,
                    }
                } else if *self.local_nat.read() == Some(NatType::UdpBlocked)
                    && ticket.relay_tls_addr.is_some()
                {
                    self.connect_tcp_relay(&ticket).await?
                } else {
                    if let Ok(bind_raw) = Self::encode_relay_bind_datagram(
                        self.session_id,
                        &self.local_device_id,
                        ticket.auth_token,
                    ) {
                        if self
                            .send_udp_to(&bind_raw, ticket.relay_udp_addr)
                            .await
                            .is_ok()
                        {
                            self.refresh_relay_ticket();
                        }
                    }
                    ActivePathState {
                        tier: TransportTier::RelayUdp,
                        remote_addr: normalize_socket_addr(ticket.relay_udp_addr),
                        is_relayed: true,
                        rtt_us: 0,
                    }
                };
                *self.active_path.write() = Some(next_path);
                *self.last_inbound_instant.lock() = Instant::now();
                return Ok(Some(next_path));
            }
        }

        Ok(None)
    }

    /// Waits for and processes the next inbound event from the transport's own UDP socket and
    /// optional TCP relay reader.
    ///
    /// Events already queued (from the punch race or reliable reordering) are returned first.
    /// Otherwise each loop iteration first evaluates the session's single absolute maintenance
    /// deadline; when it is already due, [`Self::poll_maintenance`] runs before another datagram
    /// is read, so continuous traffic cannot starve retransmits, keepalives or failback. The
    /// biased `select!` then waits for inbound TCP relay frames (when a live connection installed
    /// a receiver), the UDP socket, a state-change notification, or the absolute deadline.
    ///
    /// Each frame or datagram is passed to [`Self::handle_raw_datagram`]. When the TCP reader task
    /// exits, its sender is dropped and the inbound channel closes; `recv_event` drops the closed
    /// receiver and runs maintenance immediately so a dead `RelayTls443` path fails back to the
    /// UDP relay. A maintenance path change is returned as [`InboundMediaEvent::PathPromoted`].
    ///
    /// Should be driven by a single task at a time; concurrent callers would compete for UDP
    /// datagrams and duplicate maintenance work. Duplicate, unauthenticated, or unrecognized
    /// datagrams produce no event and the loop continues. A 64 KiB receive buffer is allocated
    /// per call.
    ///
    /// # Errors
    ///
    /// Propagates socket I/O errors from `recv_from`, datagram decode, decryption or replay
    /// errors from [`Self::handle_raw_datagram`], and maintenance errors.
    pub async fn recv_event(&self) -> Result<InboundMediaEvent, NetError> {
        const FAST_RECV_BUDGET: u32 = 32;
        let mut buf = self.rx_buf.lock().await;
        loop {
            if let Some(queued) = self.take_ready_event() {
                return Ok(queued);
            }

            // Fast non-blocking UDP drain path: avoids locking 6 maintenance mutexes and
            // registering/canceling a Tokio timer on every single video shard when idle of
            // reliable retransmits and TCP relay traffic.
            if self.rx_fast_streak.load(Ordering::Relaxed) < FAST_RECV_BUDGET
                && !self.has_pending_reliable.load(Ordering::Relaxed)
                && self.tcp_tx.read().is_none()
            {
                match self.socket.try_recv_from(&mut buf) {
                    Ok((n, raw_src)) => {
                        self.rx_fast_streak.fetch_add(1, Ordering::Relaxed);
                        let src = normalize_socket_addr(raw_src);
                        if let Some(ev) = self.handle_raw_datagram(&buf[..n], src).await? {
                            return Ok(ev);
                        }
                        continue;
                    }
                    Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        self.rx_fast_streak.store(0, Ordering::Relaxed);
                    }
                    Err(err) => return Err(err.into()),
                }
            } else {
                self.rx_fast_streak.store(0, Ordering::Relaxed);
            }

            let now = Instant::now();
            let deadline = self.next_maintenance_deadline(now);
            if deadline.is_some_and(|due| due <= now) {
                if let Some(next_path) = self.poll_maintenance().await? {
                    return Ok(InboundMediaEvent::PathPromoted(next_path));
                }
                continue;
            }

            enum Step {
                Udp(Result<(usize, SocketAddr), std::io::Error>),
                Tcp((Bytes, SocketAddr)),
                TcpClosed,
                Tick,
                Wake,
            }

            let notified = self.maintenance_notify.notified();
            tokio::pin!(notified);
            let maintenance_tick = async {
                match deadline {
                    Some(deadline) => {
                        tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::pin!(maintenance_tick);

            // Biased so queued TCP relay frames drain before UDP. The transport holds no sender
            // clone for the inbound channel, so when the reader task exits (EOF/error/abort) the
            // channel closes and `recv()` yields `None` instead of waiting forever.
            let step = {
                let mut tcp_rx_guard = self.tcp_inbound_rx.lock().await;
                if let Some(tcp_rx) = tcp_rx_guard.as_mut() {
                    tokio::select! {
                        biased;
                        item = tcp_rx.recv() => match item {
                            Some(item) => Step::Tcp(item),
                            None => Step::TcpClosed,
                        },
                        res = self.socket.recv_from(&mut buf) => Step::Udp(res),
                        _ = &mut notified => Step::Wake,
                        _ = &mut maintenance_tick => Step::Tick,
                    }
                } else {
                    tokio::select! {
                        biased;
                        res = self.socket.recv_from(&mut buf) => Step::Udp(res),
                        _ = &mut notified => Step::Wake,
                        _ = &mut maintenance_tick => Step::Tick,
                    }
                }
            };

            match step {
                Step::Wake => {}
                Step::TcpClosed => {
                    *self.tcp_inbound_rx.lock().await = None;
                    if let Some(next_path) = self.poll_maintenance().await? {
                        return Ok(InboundMediaEvent::PathPromoted(next_path));
                    }
                }
                Step::Udp(res) => {
                    let (n, raw_src) = res?;
                    let src = normalize_socket_addr(raw_src);
                    if let Some(ev) = self.handle_raw_datagram(&buf[..n], src).await? {
                        return Ok(ev);
                    }
                }
                Step::Tcp((frame, src)) => {
                    if let Some(ev) = self.handle_raw_datagram(&frame, src).await? {
                        return Ok(ev);
                    }
                }
                Step::Tick => {
                    if let Some(next_path) = self.poll_maintenance().await? {
                        return Ok(InboundMediaEvent::PathPromoted(next_path));
                    }
                }
            }
        }
    }

    /// Waits for and processes the next inbound event from a Fed direct-LAN datagram channel.
    ///
    /// This is the shared receive interface for transports that do not read the UDP socket
    /// themselves: the direct-LAN listener owns the socket's single reader and forwards raw
    /// datagrams into `rx`. Events already queued behind an earlier datagram (reliable reordering)
    /// are returned before `rx` is polled, so an in-order release can deliver every buffered
    /// message without requiring another datagram to arrive.
    ///
    /// Maintenance uses the same session-wide absolute deadline as [`Self::recv_event`], so
    /// reliable retransmits, relay keepalives and direct-path failback run while datagrams keep
    /// arriving and while the channel is idle. A maintenance path change is returned as
    /// [`InboundMediaEvent::PathPromoted`] wrapped in [`FedReceive::Event`].
    ///
    /// # Errors
    ///
    /// Propagates datagram decode, decryption or replay errors from [`Self::handle_raw_datagram`],
    /// and maintenance errors.
    pub async fn recv_fed_event(
        &self,
        rx: &mut mpsc::UnboundedReceiver<(Bytes, SocketAddr)>,
    ) -> Result<FedReceive, NetError> {
        loop {
            if let Some(queued) = self.take_ready_event() {
                return Ok(FedReceive::Event(queued));
            }

            let now = Instant::now();
            let deadline = self.next_maintenance_deadline(now);
            if deadline.is_some_and(|due| due <= now) {
                if let Some(next_path) = self.poll_maintenance().await? {
                    return Ok(FedReceive::Event(InboundMediaEvent::PathPromoted(
                        next_path,
                    )));
                }
                continue;
            }

            enum Step {
                Datagram(Option<(Bytes, SocketAddr)>),
                Tick,
                Wake,
            }

            let notified = self.maintenance_notify.notified();
            tokio::pin!(notified);
            let maintenance_tick = async {
                match deadline {
                    Some(deadline) => {
                        tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::pin!(maintenance_tick);

            let step = tokio::select! {
                biased;
                item = rx.recv() => Step::Datagram(item),
                _ = &mut notified => Step::Wake,
                _ = &mut maintenance_tick => Step::Tick,
            };

            match step {
                Step::Wake => {}
                Step::Tick => {
                    if let Some(next_path) = self.poll_maintenance().await? {
                        return Ok(FedReceive::Event(InboundMediaEvent::PathPromoted(
                            next_path,
                        )));
                    }
                }
                Step::Datagram(Some((raw, src))) => {
                    if let Some(ev) = self.handle_raw_datagram(&raw, src).await? {
                        return Ok(FedReceive::Event(ev));
                    }
                    if let Some(queued) = self.take_ready_event() {
                        return Ok(FedReceive::Event(queued));
                    }
                    return Ok(FedReceive::Idle);
                }
                Step::Datagram(None) => return Ok(FedReceive::Closed),
            }
        }
    }

    /// Dispatches one raw UDP datagram or TCP relay frame received from `raw_src`.
    ///
    /// The outer `WireHeader` is decoded first and its channel selects the handler:
    ///
    /// * `StunProbe` — `PeerPunchPingAuth` and `PeerPunchPongAuth` are accepted only when their
    ///   `punch_token` matches and the MAC verifies against the session cipher. A valid ping
    ///   refreshes inbound activity, answers with a signed `PeerPunchPongAuth` echoing the
    ///   timestamp, and tries to promote the sender (with RTT `0`). A valid pong refreshes
    ///   activity, computes the RTT from the echoed timestamp, and tries to promote. A promotion
    ///   is returned as [`InboundMediaEvent::PathPromoted`] only when the path actually changed.
    ///   Unparseable STUN datagrams and probes with a wrong token or MAC yield `Ok(None)`.
    /// * `RelayEnvelope` — a body that decodes as `BindAck` with the matching `session_id` sets
    ///   `relay_bound_ack` / `relay_peer_bound`, refreshes the stored relay ticket timestamp
    ///   (keeping a live relay allocation valid beyond its initial TTL), and refreshes inbound
    ///   activity. No event.
    /// * `Handshake` — ignored; no event.
    /// * `Control`, `VideoShard`, `AudioFrame`, `CursorFastPath` — decrypted and authenticated by
    ///   the session cipher (replay window and AEAD), which also refreshes inbound activity.
    ///   Control frames with `FLAG_CONTROL_ACK` update the reliable send queue and produce no
    ///   event. `FLAG_FRAGMENT` payloads are buffered until the message is complete.
    ///   `FLAG_RELIABLE_CONTROL` payloads go through ordered reliable delivery: the first
    ///   deliverable message is returned and any contiguous successors are queued for the shared
    ///   receive interface. Other control, audio and cursor payloads are bincode-decoded; video
    ///   shards return their decrypted shard header and payload without FEC decoding.
    ///
    /// # Errors
    ///
    /// Returns errors for a malformed outer header, failed decryption or replay rejection, and
    /// malformed decrypted payloads. Each error concerns only the datagram just read.
    pub async fn handle_raw_datagram(
        &self,
        raw: &[u8],
        raw_src: SocketAddr,
    ) -> Result<Option<InboundMediaEvent>, NetError> {
        let src = normalize_socket_addr(raw_src);
        let outer = WireHeader::decode(raw)?;

        match outer.channel {
            ChannelKind::StunProbe => {
                if let Ok(probe) = decode_stun_datagram(raw) {
                    match probe {
                        StunProbeMessage::PeerPunchPingAuth {
                            punch_token,
                            sender_device_id,
                            tier,
                            send_ts_us,
                            auth_mac,
                        } if punch_token == self.punch_token => {
                            if !self.cipher.verify_punch_mac(
                                self.session_id,
                                punch_token,
                                &sender_device_id,
                                tier,
                                send_ts_us,
                                &auth_mac,
                            ) {
                                return Ok(None);
                            }
                            *self.last_inbound_instant.lock() = Instant::now();
                            let pong_mac = self.cipher.compute_punch_mac(
                                self.session_id,
                                punch_token,
                                &self.local_device_id,
                                tier,
                                send_ts_us,
                            );
                            let pong = StunProbeMessage::PeerPunchPongAuth {
                                punch_token,
                                responder_device_id: self.local_device_id.clone(),
                                tier,
                                echo_send_ts_us: send_ts_us,
                                auth_mac: pong_mac,
                            };
                            if let Ok(pkt) = encode_stun_datagram(&pong) {
                                let _ = self.send_udp_to(&pkt, src).await;
                            }
                            if let Some(promoted) = self.try_promote_direct_path(src, tier, 0) {
                                return Ok(Some(InboundMediaEvent::PathPromoted(promoted)));
                            }
                        }
                        StunProbeMessage::PeerPunchPongAuth {
                            punch_token,
                            responder_device_id,
                            tier,
                            echo_send_ts_us,
                            auth_mac,
                        } if punch_token == self.punch_token => {
                            if !self.cipher.verify_punch_mac(
                                self.session_id,
                                punch_token,
                                &responder_device_id,
                                tier,
                                echo_send_ts_us,
                                &auth_mac,
                            ) {
                                return Ok(None);
                            }
                            *self.last_inbound_instant.lock() = Instant::now();
                            let rtt = Self::now_us().saturating_sub(echo_send_ts_us);
                            if let Some(promoted) = self.try_promote_direct_path(src, tier, rtt) {
                                return Ok(Some(InboundMediaEvent::PathPromoted(promoted)));
                            }
                        }
                        _ => {}
                    }
                }
                Ok(None)
            }
            ChannelKind::RelayEnvelope => {
                if raw.len() > WireHeader::LEN {
                    if let Ok(RelayControlPacket::BindAck {
                        session_id,
                        peer_bound,
                    }) = decode_bincode::<RelayControlPacket>(&raw[WireHeader::LEN..])
                    {
                        if session_id == self.session_id {
                            self.relay_bound_ack.store(true, Ordering::Release);
                            self.relay_peer_bound.store(peer_bound, Ordering::Release);
                            self.refresh_relay_ticket();
                            *self.last_inbound_instant.lock() = Instant::now();
                        }
                    }
                }
                Ok(None)
            }
            ChannelKind::Handshake => Ok(None),
            ChannelKind::Control
            | ChannelKind::VideoShard
            | ChannelKind::AudioFrame
            | ChannelKind::CursorFastPath => {
                let (hdr, plain) = self.cipher.open_datagram(raw)?;
                *self.last_inbound_instant.lock() = Instant::now();

                match hdr.channel {
                    ChannelKind::Control => {
                        if (hdr.flags & WireHeader::FLAG_CONTROL_ACK) != 0 {
                            if let Ok(ack) = decode_bincode::<ControlAckPacket>(&plain) {
                                self.handle_control_ack(ack).await;
                            }
                            return Ok(None);
                        }

                        let body = if (hdr.flags & WireHeader::FLAG_FRAGMENT) != 0 {
                            match self.accept_fragment(ChannelKind::Control, &plain) {
                                Some(body) => body,
                                None => return Ok(None),
                            }
                        } else {
                            plain
                        };

                        if (hdr.flags & WireHeader::FLAG_RELIABLE_CONTROL) != 0 {
                            return self.handle_reliable_control_body(&body, src).await;
                        }

                        let msg: ControlMessage = decode_bincode(&body)?;
                        if Self::is_pure_abs_pointer_move(&msg)
                            && !Self::accept_newer_seq(
                                &self.rx_latest_pointer_move_seq,
                                hdr.packet_seq,
                            )
                        {
                            return Ok(None);
                        }
                        Ok(Some(InboundMediaEvent::Control(msg)))
                    }
                    ChannelKind::VideoShard => {
                        let shard_header = VideoShardHeader::decode(&plain)?;
                        let payload = plain.slice(VideoShardHeader::LEN..);
                        Ok(Some(InboundMediaEvent::VideoShard {
                            wire: hdr,
                            shard_header,
                            payload,
                        }))
                    }
                    ChannelKind::AudioFrame => {
                        let body = if (hdr.flags & WireHeader::FLAG_FRAGMENT) != 0 {
                            match self.accept_fragment(ChannelKind::AudioFrame, &plain) {
                                Some(body) => body,
                                None => return Ok(None),
                            }
                        } else {
                            plain
                        };
                        let audio = decode_audio_packet(&body)?;
                        Ok(Some(InboundMediaEvent::Audio(audio)))
                    }
                    ChannelKind::CursorFastPath => {
                        let body = if (hdr.flags & WireHeader::FLAG_FRAGMENT) != 0 {
                            match self.accept_fragment(ChannelKind::CursorFastPath, &plain) {
                                Some(body) => body,
                                None => return Ok(None),
                            }
                        } else {
                            plain
                        };
                        let cursor: CursorFastUpdate = decode_bincode(&body)?;
                        if !Self::accept_newer_seq(&self.rx_latest_cursor_seq, hdr.packet_seq)
                            && cursor.shape.is_none()
                        {
                            return Ok(None);
                        }
                        Ok(Some(InboundMediaEvent::Cursor(cursor)))
                    }
                    _ => Ok(None),
                }
            }
        }
    }

    /// Applies a `ControlAckPacket` to the reliable send queue.
    ///
    /// Removes every queued message with `seq <= ack_seq`, plus `seq = ack_seq + 1 + bit` for
    /// each set bit in the 64-bit `selective_bitmap`. Messages are only ever removed once
    /// acknowledged this way. When the bitmap is non-zero, up to 4 remaining messages below the
    /// highest selectively acknowledged sequence that have not been sent for at least 15 ms are
    /// retransmitted immediately (fast retransmit), incrementing their retry count.
    /// Retransmissions are fragmented when necessary; send failures are ignored.
    async fn handle_control_ack(&self, ack: ControlAckPacket) {
        let mut fast_retransmit: Vec<(u32, Bytes)> = Vec::new();
        let now = Instant::now();
        {
            let mut q = self.tx_reliable_queue.lock();
            q.retain(|&seq, _| seq > ack.ack_seq);
            let mut highest_selective = ack.ack_seq;
            if ack.selective_bitmap != 0 {
                for bit in 0..64u32 {
                    if (ack.selective_bitmap & (1u64 << bit)) != 0 {
                        let s = ack.ack_seq.saturating_add(1 + bit);
                        q.remove(&s);
                        highest_selective = highest_selective.max(s);
                    }
                }
                // Fast-retransmit gaps below `highest_selective`
                for (&seq, entry) in q.iter_mut() {
                    if seq < highest_selective
                        && now.saturating_duration_since(entry.last_sent)
                            >= Duration::from_millis(15)
                    {
                        entry.last_sent = now;
                        entry.retries = entry.retries.saturating_add(1);
                        fast_retransmit.push((seq, entry.control_bytes.clone()));
                        if fast_retransmit.len() >= 4 {
                            break;
                        }
                    }
                }
            }
            self.has_pending_reliable
                .store(!q.is_empty(), Ordering::Release);
        }

        for (seq, control_bytes) in fast_retransmit {
            if let Ok(framed) = self.build_reliable_control_payload(seq, &control_bytes) {
                let _ = self
                    .send_fragmentable_with_flags(
                        ChannelKind::Control,
                        WireHeader::FLAG_URGENT | WireHeader::FLAG_RELIABLE_CONTROL,
                        &framed,
                    )
                    .await;
            }
        }
    }

    /// Processes a `FLAG_RELIABLE_CONTROL` payload and returns the next in-order message.
    ///
    /// The payload is a bincode `ReliableControlHeader` followed by a bincode `ControlMessage`.
    /// A non-zero `cumulative_ack` in the header acknowledges (removes) queued outbound messages
    /// up to that sequence. On the receive side, sequence 0 is delivered immediately; duplicates
    /// (`seq <= cumulative_ack` or already buffered) are dropped; the next expected sequence
    /// advances `cumulative_ack` and drains contiguous buffered successors; later sequences are
    /// buffered up to `MAX_OOO_RELIABLE_CONTROL` (64). `cumulative_ack` only advances when a real
    /// message with the next expected sequence arrives — missing sequence numbers are never
    /// skipped and ACKs are never forged. When the out-of-order buffer is full, a newly arriving
    /// out-of-order message is dropped without acknowledgement so the sender retransmits it; once
    /// the missing sequence arrives the buffered successors drain in order.
    ///
    /// A `ControlAckPacket` carrying `cumulative_ack` and a 64-bit selective bitmap starting at
    /// `cumulative_ack + 1` is sent to `src` (or over the active path) for every accepted,
    /// duplicate, or in-order reliable frame. A newly arrived out-of-order frame dropped because
    /// the buffer is full is not acknowledged. Every message ready for delivery is appended, in
    /// reliable sequence order, to the shared FIFO `ready_events` queue in the same critical
    /// section that advances `cumulative_ack`, before the ACK is sent, and this function returns
    /// `Ok(None)`. A cancelled or failed ACK send therefore never loses the queued batch, and a
    /// retransmission is re-acknowledged without redelivering it. All receive entry points (punch
    /// race, `recv_event` and `recv_fed_event`) then
    /// drain that same queue, so an early control frame received during the punch race cannot
    /// overtake or be reordered behind a released contiguous successor.
    ///
    /// # Errors
    ///
    /// Returns decode errors when the reliable header or the control message body is malformed.
    async fn handle_reliable_control_body(
        &self,
        body: &[u8],
        src: SocketAddr,
    ) -> Result<Option<InboundMediaEvent>, NetError> {
        let (rel_hdr, consumed): (ReliableControlHeader, usize) =
            bincode::serde::decode_from_slice(body, bincode::config::standard())
                .map_err(|e| ProtoError::Decode(e.to_string()))?;

        // Process piggybacked cumulative ACK
        if rel_hdr.cumulative_ack > 0 {
            let mut q = self.tx_reliable_queue.lock();
            q.retain(|&seq, _| seq > rel_hdr.cumulative_ack);
            self.has_pending_reliable
                .store(!q.is_empty(), Ordering::Release);
        }

        let msg: ControlMessage = decode_bincode(&body[consumed..])?;
        let seq = rel_hdr.reliable_seq;

        let ack_pkt = {
            let mut rx = self.rx_reliable.lock();
            let mut deliverable = Vec::new();

            // Sequence 0 is out-of-band (the sender's counter starts at 1): deliver immediately.
            if seq == 0 {
                deliverable.push(msg);
            } else if seq <= rx.cumulative_ack || rx.out_of_order.contains_key(&seq) {
                // Duplicate retransmission: drop duplicate, re-send current ACK below
            } else if seq == rx.cumulative_ack + 1 {
                rx.cumulative_ack = seq;
                deliverable.push(msg);
                loop {
                    let next_seq = rx.cumulative_ack + 1;
                    let Some(next_msg) = rx.out_of_order.remove(&next_seq) else {
                        break;
                    };
                    rx.cumulative_ack = next_seq;
                    deliverable.push(next_msg);
                }
            } else if rx.out_of_order.len() < MAX_OOO_RELIABLE_CONTROL {
                rx.out_of_order.insert(seq, msg);
            } else {
                // Out-of-order buffer is full: drop this message without acknowledging it and
                // without advancing the receive window. The sender retransmits the missing
                // sequence (and later this one); no gap is skipped or falsely ACKed.
                return Ok(None);
            }

            // Persist the complete ordered delivery batch in the same critical section that
            // advances the receive sequence and before any ACK I/O. Once `cumulative_ack` has
            // advanced, retransmissions are deduplicated, so the messages must already be held
            // durably here: cancelling this receive while the ACK send is pending, or a failed
            // ACK send, then leaves the batch queued for the next `recv_event` instead of
            // losing it. Every deliverable message enters the single shared FIFO in reliable
            // sequence order. Returning the first message here would make the punch-race loop
            // re-append it after its successors, reversing e.g. 2 -> 1 delivery when seq 1
            // releases buffered seq 2.
            if !deliverable.is_empty() {
                let mut ready = self.ready_events.lock();
                for message in deliverable {
                    ready.push_back(InboundMediaEvent::Control(message));
                }
            }

            let mut selective_bitmap = 0u64;
            for bit in 0..64u32 {
                if rx
                    .out_of_order
                    .contains_key(&(rx.cumulative_ack.saturating_add(1 + bit)))
                {
                    selective_bitmap |= 1u64 << bit;
                }
            }
            ControlAckPacket {
                ack_seq: rx.cumulative_ack,
                selective_bitmap,
            }
        };

        // The batch is already persisted; a cancelled or failed ACK send only makes the peer
        // retransmit, which is acknowledged again without redelivering the queued messages.
        self.send_control_ack(&ack_pkt, src).await;
        Ok(None)
    }

    /// Reassembles a fragmented Control / CursorFastPath / AudioFrame message.
    ///
    /// `plain` starts with the 8-byte big-endian header `[message_id u32 | index u16 |
    /// count u16]` followed by the chunk. Returns `Some` with the concatenated body (in index
    /// order) once the last missing fragment arrives, and `None` while incomplete or when the
    /// fragment is malformed: `plain` shorter than the header, `count == 0`, `index >= count`, a
    /// declared size above `MAX_FRAGMENTED_MESSAGE_BYTES` plus one chunk, a mismatched `count` for
    /// an existing message, or a duplicate index.
    ///
    /// Pending messages are keyed by `(channel, message_id)` and bounded: at most
    /// `MAX_PENDING_CONTROL_MESSAGES` (32) are kept by evicting the oldest, and a message whose
    /// accumulated bytes exceed `MAX_FRAGMENTED_MESSAGE_BYTES` is dropped. An incomplete message
    /// expires when no well-formed fragment (including a duplicate from a retransmit) has arrived
    /// for its size-scaled timeout — `reassembly_timeout_base` plus 2 ms per expected fragment,
    /// capped at `MAX_CONTROL_REASSEMBLY_TIMEOUT` — so slow paced 8 MiB transfers complete while
    /// truly abandoned partial messages are still purged on the next fragment arrival.
    fn accept_fragment(&self, channel: ChannelKind, plain: &[u8]) -> Option<Bytes> {
        if plain.len() < CONTROL_FRAGMENT_HEADER_LEN {
            return None;
        }
        let message_id = u32::from_be_bytes(plain[0..4].try_into().ok()?);
        let index = u16::from_be_bytes(plain[4..6].try_into().ok()?) as usize;
        let count = u16::from_be_bytes(plain[6..8].try_into().ok()?) as usize;
        let chunk = Bytes::copy_from_slice(&plain[CONTROL_FRAGMENT_HEADER_LEN..]);
        if count == 0 || index >= count {
            return None;
        }
        if count.saturating_mul(MAX_FRAGMENT_PAYLOAD)
            > MAX_FRAGMENTED_MESSAGE_BYTES + MAX_FRAGMENT_PAYLOAD
        {
            return None;
        }

        let key = (channel, message_id);
        let now = Instant::now();
        let base_timeout = *self.reassembly_timeout_base.read();
        let mut guard = self.rx_fragments.lock();
        guard.retain(|_, pending| {
            let timeout = Self::reassembly_timeout(base_timeout, pending.fragments.len());
            now.saturating_duration_since(pending.last_update) <= timeout
        });
        if !guard.contains_key(&key) {
            if guard.len() >= MAX_PENDING_CONTROL_MESSAGES {
                let oldest = guard
                    .iter()
                    .min_by_key(|(_, pending)| pending.first_seen)
                    .map(|(id, _)| *id);
                if let Some(id) = oldest {
                    guard.remove(&id);
                }
            }
            guard.insert(
                key,
                PendingControlMessage {
                    fragments: vec![None; count],
                    received: 0,
                    bytes: 0,
                    first_seen: now,
                    last_update: now,
                },
            );
        }

        let pending = guard.get_mut(&key)?;
        if pending.fragments.len() != count {
            return None;
        }
        // Refresh on every well-formed fragment (including duplicates from a retransmission) so
        // a slow or lossy multi-megabyte send is never discarded while it is still making progress.
        pending.last_update = now;
        if pending.fragments[index].is_some() {
            return None;
        }
        pending.bytes += chunk.len();
        if pending.bytes > MAX_FRAGMENTED_MESSAGE_BYTES {
            guard.remove(&key);
            return None;
        }
        pending.fragments[index] = Some(chunk);
        pending.received += 1;
        if pending.received < count {
            return None;
        }

        let pending = guard.remove(&key)?;
        let mut body = BytesMut::with_capacity(pending.bytes);
        for fragment in pending.fragments.into_iter().flatten() {
            body.extend_from_slice(&fragment);
        }
        Some(body.freeze())
    }

    /// Promotes a verified direct path to `src` at `tier` if it beats the current path.
    ///
    /// Replacement happens when no path is installed, the current path is relayed, or `tier` is
    /// strictly lower (higher priority) than the current tier. A non-relayed path at the same or
    /// a better tier is kept. Returns the installed path when it changed, otherwise `None`.
    /// Callers refresh inbound activity before calling this.
    fn try_promote_direct_path(
        &self,
        src: SocketAddr,
        tier: TransportTier,
        rtt_us: u64,
    ) -> Option<ActivePathState> {
        let mut guard = self.active_path.write();
        let should_promote = match *guard {
            None => true,
            Some(curr) => curr.is_relayed || tier < curr.tier,
        };
        if should_promote {
            let next = ActivePathState {
                tier,
                remote_addr: normalize_socket_addr(src),
                is_relayed: false,
                rtt_us,
            };
            *guard = Some(next);
            Some(next)
        } else {
            None
        }
    }
}

/// Returns whether `msg` takes the transport's unreliable early-exit path.
///
/// Read-only classification shared with callers that must tell the unreliable early-exit
/// rejection of `admit_control_for_recovery` apart from a reliable-control admission failure:
/// `Ping`/`Pong` liveness messages, or a non-empty `InputBatch` containing only pointer movement
/// events. It reuses the transport's own predicates so the two can never disagree.
pub fn uses_unreliable_control_path(msg: &ControlMessage) -> bool {
    HybridSessionTransport::is_pure_pointer_move(msg)
        || HybridSessionTransport::is_unreliable_liveness(msg)
        || HybridSessionTransport::is_unreliable_video_nack(msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DeviceIdentity;
    use prismadesk_proto::{AudioCaptureScope, AudioCodec, VideoFeedback};

    fn reliable_control_datagram(
        cipher: &SessionCipher,
        session_id: u64,
        packet_seq: u64,
        reliable_seq: u32,
        message: &ControlMessage,
    ) -> Bytes {
        let mut body = Vec::new();
        body.extend_from_slice(
            &encode_bincode(&ReliableControlHeader {
                reliable_seq,
                cumulative_ack: 0,
            })
            .expect("encode reliable header"),
        );
        body.extend_from_slice(&encode_bincode(message).expect("encode control message"));
        let header = WireHeader::new(
            ChannelKind::Control,
            WireHeader::FLAG_ENCRYPTED
                | WireHeader::FLAG_URGENT
                | WireHeader::FLAG_RELIABLE_CONTROL,
            session_id,
            packet_seq,
            0,
        );
        Bytes::from(
            cipher
                .seal_datagram(header, &body)
                .expect("seal reliable control"),
        )
    }

    #[derive(serde::Serialize)]
    struct LegacyAudioPacket {
        sequence: u32,
        codec: AudioCodec,
        scope: AudioCaptureScope,
        sample_rate_hz: u32,
        channels: u8,
        frame_duration_us: u32,
        capture_pts_us: u64,
        payload: Vec<u8>,
    }

    fn generation_test_packet(scope: AudioCaptureScope, generation: u32) -> AudioPacket {
        AudioPacket {
            sequence: 80,
            codec: AudioCodec::PcmI16Lossless,
            scope,
            sample_rate_hz: 48_000,
            channels: 2,
            frame_duration_us: 10_000,
            capture_pts_us: 900_000,
            payload: vec![1, 2, 3, 4],
            generation,
        }
    }

    fn sealed_audio_datagram(
        cipher: &SessionCipher,
        session_id: u64,
        packet_seq: u64,
        body: &[u8],
    ) -> Bytes {
        let header = WireHeader::new(
            ChannelKind::AudioFrame,
            WireHeader::FLAG_ENCRYPTED | WireHeader::FLAG_URGENT,
            session_id,
            packet_seq,
            0,
        );
        Bytes::from(
            cipher
                .seal_datagram(header, body)
                .expect("seal audio datagram"),
        )
    }

    #[tokio::test]
    async fn audio_generation_survives_udp_and_tcp_relay_receive_paths() {
        let client_key = DeviceIdentity::generate();
        let host_key = DeviceIdentity::generate();
        let session_id = 0x0A0D_0E04;
        let client_sock = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
        let host_sock = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
        let client_addr = SocketAddr::new(
            Ipv4Addr::LOCALHOST.into(),
            client_sock.local_addr().unwrap().port(),
        );
        let host_addr = SocketAddr::new(
            Ipv4Addr::LOCALHOST.into(),
            host_sock.local_addr().unwrap().port(),
        );
        let client_cipher = Arc::new(
            SessionCipher::from_ecdh(&client_key, &host_key.public_bytes(), session_id, true)
                .unwrap(),
        );
        let host_cipher = Arc::new(
            SessionCipher::from_ecdh(&host_key, &client_key.public_bytes(), session_id, false)
                .unwrap(),
        );
        let client_tx = Arc::new(HybridSessionTransport::new(
            client_sock,
            session_id,
            "client",
            Arc::clone(&client_cipher),
            7,
        ));
        let host_tx = Arc::new(HybridSessionTransport::new(
            host_sock,
            session_id,
            "host",
            Arc::clone(&host_cipher),
            7,
        ));
        client_tx.set_direct_peer(host_addr, TransportTier::LanDirect);
        host_tx.set_direct_peer(client_addr, TransportTier::LanDirect);

        // A legacy reverse-audio packet keeps its prefix and decodes as generation zero over UDP.
        let legacy_reverse = LegacyAudioPacket {
            sequence: 77,
            codec: AudioCodec::PcmI16Lossless,
            scope: AudioCaptureScope::ClientMicrophoneReverse,
            sample_rate_hz: 48_000,
            channels: 2,
            frame_duration_us: 10_000,
            capture_pts_us: 800_000,
            payload: vec![7, 7],
        };
        client_tx
            .send_fragmentable(
                ChannelKind::AudioFrame,
                true,
                &encode_bincode(&legacy_reverse).expect("encode legacy reverse audio"),
            )
            .await
            .expect("send legacy reverse audio over UDP");
        let event = tokio::time::timeout(Duration::from_secs(2), host_tx.recv_event())
            .await
            .expect("legacy UDP audio")
            .expect("decode legacy UDP audio");
        match event {
            InboundMediaEvent::Audio(packet) => {
                assert_eq!(packet.sequence, 77);
                assert_eq!(packet.scope, AudioCaptureScope::ClientMicrophoneReverse);
                assert_eq!(packet.generation, 0);
            }
            other => panic!("expected legacy UDP audio, got {other:?}"),
        }

        let udp_packet = generation_test_packet(AudioCaptureScope::SystemGlobal, 4);
        host_tx
            .send_audio(&udp_packet)
            .await
            .expect("send generation audio over UDP");
        let event = tokio::time::timeout(Duration::from_secs(2), client_tx.recv_event())
            .await
            .expect("new UDP audio")
            .expect("decode new UDP audio");
        match event {
            InboundMediaEvent::Audio(packet) => assert_eq!(packet, udp_packet),
            other => panic!("expected new UDP audio, got {other:?}"),
        }

        // Feed the same post-framing queue used by RelayTls443 so recv_event takes Step::Tcp.
        let (tcp_tx, tcp_rx) = mpsc::channel(2);
        *host_tx.tcp_inbound_rx.lock().await = Some(tcp_rx);
        let relay_addr: SocketAddr = "127.0.0.1:24443".parse().unwrap();
        let legacy_body = encode_bincode(&legacy_reverse).expect("encode legacy TCP audio");
        tcp_tx
            .send((
                sealed_audio_datagram(&client_cipher, session_id, 100, &legacy_body),
                relay_addr,
            ))
            .await
            .expect("queue legacy TCP audio");
        let new_tcp_packet = generation_test_packet(AudioCaptureScope::ClientMicrophoneReverse, 6);
        let new_body = encode_audio_packet(&new_tcp_packet).expect("encode new TCP audio");
        tcp_tx
            .send((
                sealed_audio_datagram(&client_cipher, session_id, 101, &new_body),
                relay_addr,
            ))
            .await
            .expect("queue new TCP audio");

        let event = tokio::time::timeout(Duration::from_secs(2), host_tx.recv_event())
            .await
            .expect("legacy TCP audio")
            .expect("decode legacy TCP audio");
        match event {
            InboundMediaEvent::Audio(packet) => assert_eq!(packet.generation, 0),
            other => panic!("expected legacy TCP audio, got {other:?}"),
        }
        let event = tokio::time::timeout(Duration::from_secs(2), host_tx.recv_event())
            .await
            .expect("new TCP audio")
            .expect("decode new TCP audio");
        match event {
            InboundMediaEvent::Audio(packet) => assert_eq!(packet, new_tcp_packet),
            other => panic!("expected new TCP audio, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn recovery_admission_rejects_unreliable_messages_without_sending() {
        let client_key = DeviceIdentity::generate();
        let host_key = DeviceIdentity::generate();
        let session_id = 0x0A0B_0C0D;
        let sock = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
        let cipher = Arc::new(
            SessionCipher::from_ecdh(&client_key, &host_key.public_bytes(), session_id, true)
                .unwrap(),
        );
        let transport = HybridSessionTransport::new(sock, session_id, "client", cipher, 1);
        let receiver = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        transport.set_direct_peer(receiver.local_addr().unwrap(), TransportTier::LanDirect);

        let ping = ControlMessage::Ping { client_send_us: 42 };
        let messages = [
            ping.clone(),
            ControlMessage::Pong {
                client_send_us: 42,
                host_recv_us: 84,
            },
            ControlMessage::InputBatch(vec![InputEvent::MouseMoveAbsolute {
                surface_id: 0,
                norm_x: 0.5,
                norm_y: 0.5,
            }]),
        ];
        for message in messages {
            assert!(
                transport
                    .admit_control_for_recovery(&message)
                    .await
                    .is_err()
            );
        }
        let mut datagram = [0u8; 2_048];
        assert!(
            receiver.try_recv_from(&mut datagram).is_err(),
            "recovery admission must not use the unreliable send path"
        );
        assert_eq!(transport.pending_reliable_control_count(), 0);
        assert_eq!(transport.next_reliable_control_seq_for_test(), 1);

        // The unchanged legacy API still sends the same Ping through its unreliable liveness path.
        transport
            .send_control(&ping)
            .await
            .expect("legacy Ping send");
        tokio::time::timeout(
            Duration::from_millis(200),
            receiver.recv_from(&mut datagram),
        )
        .await
        .expect("legacy Ping datagram")
        .expect("receive legacy Ping");
        assert_eq!(transport.pending_reliable_control_count(), 0);
        assert_eq!(transport.next_reliable_control_seq_for_test(), 1);
    }

    #[tokio::test]
    async fn recovery_admission_queue_full_commits_neither_sequence_nor_message() {
        let client_key = DeviceIdentity::generate();
        let host_key = DeviceIdentity::generate();
        let session_id = 0x0A0B_0C0D;
        let sock = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
        let cipher = Arc::new(
            SessionCipher::from_ecdh(&client_key, &host_key.public_bytes(), session_id, true)
                .unwrap(),
        );
        let transport = HybridSessionTransport::new(sock, session_id, "client", cipher, 1);
        let original_seq = transport.next_reliable_control_seq_for_test();
        {
            let mut queue = transport.tx_reliable_queue.lock();
            for sequence in 0..MAX_PENDING_RELIABLE_CONTROL_MESSAGES {
                queue.insert(
                    sequence as u32,
                    PendingReliableControl {
                        control_bytes: Bytes::from_static(&[0]),
                        last_sent: Instant::now(),
                        retries: 0,
                    },
                );
            }
            transport
                .has_pending_reliable
                .store(true, Ordering::Release);
        }
        let message = ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 9 });

        assert!(
            transport
                .admit_control_for_recovery(&message)
                .await
                .is_err()
        );
        assert_eq!(
            transport.pending_reliable_control_count(),
            MAX_PENDING_RELIABLE_CONTROL_MESSAGES
        );
        assert_eq!(transport.next_reliable_control_seq_for_test(), original_seq);
    }

    #[tokio::test]
    async fn recovery_admission_distinguishes_initial_send_failure_from_rejection() {
        let client_key = DeviceIdentity::generate();
        let host_key = DeviceIdentity::generate();
        let session_id = 0x0A0B_0C0D;
        let sock = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
        let cipher = Arc::new(
            SessionCipher::from_ecdh(&client_key, &host_key.public_bytes(), session_id, true)
                .unwrap(),
        );
        let transport = HybridSessionTransport::new(sock, session_id, "client", cipher, 1);
        let first = ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 1 });
        let second = ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 2 });

        // No active path makes the initial send fail after the reliable queue has accepted the message.
        let admission = transport
            .admit_control_for_recovery(&first)
            .await
            .expect("message was admitted before its initial send failed");
        assert!(admission.first_send_result.is_err());
        assert_eq!(transport.pending_reliable_control_count(), 1);

        // Legacy send_control keeps returning that initial error while retaining queue ownership.
        assert!(transport.send_control(&second).await.is_err());
        assert_eq!(transport.pending_reliable_control_count(), 2);
        assert_eq!(transport.next_reliable_control_seq_for_test(), 3);
    }

    #[tokio::test]
    async fn reliable_control_ooo_during_punch_race_is_delivered_in_order() {
        let client_key = DeviceIdentity::generate();
        let host_key = DeviceIdentity::generate();
        let session_id = 0x0A0B_0C0D;
        let host_sock = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
        let host_addr = SocketAddr::new(
            Ipv4Addr::LOCALHOST.into(),
            host_sock.local_addr().unwrap().port(),
        );
        let c_cipher = Arc::new(
            SessionCipher::from_ecdh(&client_key, &host_key.public_bytes(), session_id, true)
                .unwrap(),
        );
        let h_cipher = Arc::new(
            SessionCipher::from_ecdh(&host_key, &client_key.public_bytes(), session_id, false)
                .unwrap(),
        );
        let host_tx = Arc::new(HybridSessionTransport::new(
            host_sock, session_id, "host", h_cipher, 1,
        ));

        let msg1 = ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 1 });
        let msg2 = ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 2 });
        // Send reliable seq 2 first with packet seq 1, then seq 1 with packet seq 2, after the
        // race has entered its UDP receive window and before it ends.
        let packet2 = reliable_control_datagram(&c_cipher, session_id, 1, 2, &msg2);
        let packet1 = reliable_control_datagram(&c_cipher, session_id, 2, 1, &msg1);

        let race_host = Arc::clone(&host_tx);
        let race = tokio::spawn(async move {
            race_host
                .start_punch_and_relay_race(
                    NatType::PortRestrictedCone,
                    &[],
                    None,
                    1,
                    Duration::from_millis(250),
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;

        let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        sender.send_to(packet2.as_ref(), host_addr).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        sender.send_to(packet1.as_ref(), host_addr).await.unwrap();

        let path = race.await.unwrap().expect("race result");
        assert!(
            path.is_none(),
            "no direct path is created by control traffic alone"
        );

        let mut delivered = Vec::new();
        for _ in 0..2 {
            let event = tokio::time::timeout(Duration::from_secs(1), host_tx.recv_event())
                .await
                .expect("queued reliable control must be delivered after the race")
                .expect("recv_event");
            match event {
                InboundMediaEvent::Control(ControlMessage::VideoFeedback(
                    VideoFeedback::RequestKeyframe { track_id },
                )) => delivered.push(track_id),
                other => panic!("unexpected event: {other:?}"),
            }
        }
        assert_eq!(delivered, vec![1, 2]);
    }

    /// Installs a fake live `RelayTls443` active path whose outbound channel is primed to
    /// capacity, so an ACK sent over the active path necessarily parks at `tx.send(..).await`
    /// (Pending) until the test drains the returned receiver.
    fn install_blocked_tcp_relay(transport: &HybridSessionTransport) -> mpsc::Receiver<Bytes> {
        let (tx, rx) = mpsc::channel::<Bytes>(1);
        tx.try_send(Bytes::from_static(b"filler"))
            .expect("prime outbound relay channel to capacity");
        let addr: SocketAddr = "127.0.0.1:29999".parse().unwrap();
        *transport.tcp_tx.write() = Some(TcpRelayConnection {
            addr,
            tx,
            alive: Arc::new(AtomicBool::new(true)),
        });
        *transport.active_path.write() = Some(ActivePathState {
            tier: TransportTier::RelayTls443,
            remote_addr: addr,
            is_relayed: true,
            rtt_us: 0,
        });
        rx
    }

    async fn wait_until(condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !condition() {
            assert!(
                Instant::now() < deadline,
                "condition was not reached within 2s"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    #[tokio::test]
    async fn reliable_control_cancelled_during_pending_ack_in_punch_race_is_delivered_once() {
        let client_key = DeviceIdentity::generate();
        let host_key = DeviceIdentity::generate();
        let session_id = 0x0A0B_0C0F;
        let host_sock = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
        let host_addr = SocketAddr::new(
            Ipv4Addr::LOCALHOST.into(),
            host_sock.local_addr().unwrap().port(),
        );
        let c_cipher = Arc::new(
            SessionCipher::from_ecdh(&client_key, &host_key.public_bytes(), session_id, true)
                .unwrap(),
        );
        let h_cipher = Arc::new(
            SessionCipher::from_ecdh(&host_key, &client_key.public_bytes(), session_id, false)
                .unwrap(),
        );
        let host_tx = Arc::new(HybridSessionTransport::new(
            host_sock, session_id, "host", h_cipher, 1,
        ));
        let mut relay_rx = install_blocked_tcp_relay(&host_tx);

        let msg = ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 7 });
        let packet = reliable_control_datagram(&c_cipher, session_id, 1, 1, &msg);

        let race_host = Arc::clone(&host_tx);
        let race = tokio::spawn(async move {
            race_host
                .start_punch_and_relay_race(
                    NatType::PortRestrictedCone,
                    &[],
                    None,
                    1,
                    Duration::from_millis(250),
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;

        let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        sender.send_to(packet.as_ref(), host_addr).await.unwrap();

        // The batch must be persisted before the ACK send parks on the full relay channel.
        wait_until(|| !host_tx.ready_events.lock().is_empty()).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !race.is_finished(),
            "race task must be parked in the pending ACK send"
        );
        assert_eq!(
            relay_rx.len(),
            1,
            "ACK send must not have queued a frame yet"
        );

        race.abort();
        assert!(race.await.unwrap_err().is_cancelled());

        let event = tokio::time::timeout(Duration::from_secs(1), host_tx.recv_event())
            .await
            .expect("persisted reliable control must survive the cancelled race")
            .expect("recv_event");
        match event {
            InboundMediaEvent::Control(ControlMessage::VideoFeedback(
                VideoFeedback::RequestKeyframe { track_id },
            )) => assert_eq!(track_id, 7),
            other => panic!("unexpected event: {other:?}"),
        }

        // A retransmission of the same reliable sequence is acknowledged again but is not
        // delivered a second time.
        assert_eq!(relay_rx.try_recv().unwrap(), Bytes::from_static(b"filler"));
        let retransmit = reliable_control_datagram(&c_cipher, session_id, 2, 1, &msg);
        let sender_addr = sender.local_addr().unwrap();
        let replayed = tokio::time::timeout(
            Duration::from_secs(1),
            host_tx.handle_raw_datagram(&retransmit, sender_addr),
        )
        .await
        .expect("retransmission ACK must complete once the relay channel has capacity")
        .unwrap();
        assert!(replayed.is_none());
        assert!(
            host_tx.take_ready_event().is_none(),
            "retransmission must not deliver the message twice"
        );
        let ack_raw = relay_rx.try_recv().expect("retransmission ACK frame");
        let (ack_hdr, ack_plain) = c_cipher.open_datagram(&ack_raw).unwrap();
        assert_eq!(ack_hdr.channel, ChannelKind::Control);
        assert_ne!(ack_hdr.flags & WireHeader::FLAG_CONTROL_ACK, 0);
        let ack: ControlAckPacket = decode_bincode(&ack_plain).unwrap();
        assert_eq!(ack.ack_seq, 1);
    }

    #[tokio::test]
    async fn reliable_control_cancelled_during_pending_ack_in_recv_event_is_delivered_once() {
        let client_key = DeviceIdentity::generate();
        let host_key = DeviceIdentity::generate();
        let session_id = 0x0A0B_0C10;
        let host_sock = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
        let host_addr = SocketAddr::new(
            Ipv4Addr::LOCALHOST.into(),
            host_sock.local_addr().unwrap().port(),
        );
        let c_cipher = Arc::new(
            SessionCipher::from_ecdh(&client_key, &host_key.public_bytes(), session_id, true)
                .unwrap(),
        );
        let h_cipher = Arc::new(
            SessionCipher::from_ecdh(&host_key, &client_key.public_bytes(), session_id, false)
                .unwrap(),
        );
        let host_tx = Arc::new(HybridSessionTransport::new(
            host_sock, session_id, "host", h_cipher, 1,
        ));
        let mut relay_rx = install_blocked_tcp_relay(&host_tx);

        let msg = ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 9 });
        let packet = reliable_control_datagram(&c_cipher, session_id, 1, 1, &msg);

        let recv_host = Arc::clone(&host_tx);
        let recv_task = tokio::spawn(async move { recv_host.recv_event().await });
        let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        sender.send_to(packet.as_ref(), host_addr).await.unwrap();

        // The batch must be persisted before the ACK send parks on the full relay channel.
        wait_until(|| !host_tx.ready_events.lock().is_empty()).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !recv_task.is_finished(),
            "recv_event task must be parked in the pending ACK send"
        );
        assert_eq!(
            relay_rx.len(),
            1,
            "ACK send must not have queued a frame yet"
        );

        recv_task.abort();
        assert!(recv_task.await.unwrap_err().is_cancelled());

        let event = tokio::time::timeout(Duration::from_secs(1), host_tx.recv_event())
            .await
            .expect("persisted reliable control must survive the cancelled recv_event")
            .expect("recv_event");
        match event {
            InboundMediaEvent::Control(ControlMessage::VideoFeedback(
                VideoFeedback::RequestKeyframe { track_id },
            )) => assert_eq!(track_id, 9),
            other => panic!("unexpected event: {other:?}"),
        }

        // A retransmission of the same reliable sequence is re-acknowledged without producing
        // a second delivery.
        assert_eq!(relay_rx.try_recv().unwrap(), Bytes::from_static(b"filler"));
        let retransmit = reliable_control_datagram(&c_cipher, session_id, 2, 1, &msg);
        sender
            .send_to(retransmit.as_ref(), host_addr)
            .await
            .unwrap();
        let dup_host = Arc::clone(&host_tx);
        let dup_task = tokio::spawn(async move { dup_host.recv_event().await });
        wait_until(|| relay_rx.len() == 1).await;
        assert!(
            host_tx.take_ready_event().is_none(),
            "duplicate retransmission must not be delivered a second time"
        );
        assert_eq!(host_tx.rx_reliable.lock().cumulative_ack, 1);
        dup_task.abort();
        assert!(dup_task.await.unwrap_err().is_cancelled());
        let ack_raw = relay_rx.try_recv().expect("retransmission ACK frame");
        let ack_hdr = WireHeader::decode(&ack_raw).unwrap();
        assert_ne!(ack_hdr.flags & WireHeader::FLAG_CONTROL_ACK, 0);
    }

    #[tokio::test]
    async fn selective_nack_bypasses_reliable_queue_while_keyframe_and_rfi_stay_reliable() {
        let session_id = 0x5151_6262;
        let shared = [0x33u8; 32];
        let c_cipher = Arc::new(SessionCipher::from_shared_secret(&shared, session_id, true).unwrap());
        let h_cipher =
            Arc::new(SessionCipher::from_shared_secret(&shared, session_id, false).unwrap());
        let client_sock = Arc::new(HybridSessionTransport::bind_dual_stack_any().unwrap());
        let host_sock = Arc::new(HybridSessionTransport::bind_dual_stack_any().unwrap());
        let host_addr: SocketAddr =
            SocketAddr::from(([127, 0, 0, 1], host_sock.local_addr().unwrap().port()));
        let client = HybridSessionTransport::new(client_sock, session_id, "client", c_cipher, 7);
        let host = HybridSessionTransport::new(host_sock, session_id, "host", h_cipher, 7);
        client.set_direct_peer(host_addr, TransportTier::LanDirect);

        let nack = ControlMessage::VideoFeedback(VideoFeedback::SelectiveNack {
            track_id: 1,
            frame_id: 12,
            missing_shards: vec![2, 5],
        });
        let nack_sub = ControlMessage::VideoFeedback(VideoFeedback::SelectiveNackSubstream {
            track_id: 1,
            substream_id: 1,
            frame_id: 12,
            missing_shards: vec![0],
        });
        assert!(uses_unreliable_control_path(&nack));
        assert!(uses_unreliable_control_path(&nack_sub));
        client.send_control(&nack).await.unwrap();
        client.send_control(&nack_sub).await.unwrap();
        assert_eq!(client.pending_reliable_control_count(), 0);
        assert!(client.admit_control_for_recovery(&nack).await.is_err());

        for expected_id in [12u32, 12u32] {
            match tokio::time::timeout(Duration::from_secs(1), host.recv_event())
                .await
                .unwrap()
                .unwrap()
            {
                InboundMediaEvent::Control(ControlMessage::VideoFeedback(
                    VideoFeedback::SelectiveNack { frame_id, .. }
                    | VideoFeedback::SelectiveNackSubstream { frame_id, .. },
                )) => assert_eq!(frame_id, expected_id),
                other => panic!("unexpected event: {other:?}"),
            }
        }

        let rfi = ControlMessage::VideoFeedback(VideoFeedback::InvalidateReferenceFrame {
            track_id: 1,
            damaged_frame_id: 12,
            last_good_frame_id: 11,
        });
        let keyframe = ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 1 });
        assert!(!uses_unreliable_control_path(&rfi));
        assert!(!uses_unreliable_control_path(&keyframe));
        client.send_control(&rfi).await.unwrap();
        client.send_control(&keyframe).await.unwrap();
        assert_eq!(client.pending_reliable_control_count(), 2);
    }

    #[tokio::test]
    async fn out_of_order_abs_move_and_shapeless_cursor_are_dropped_without_affecting_shape_or_rel() {
        let session_id = 0x7777_8888;
        let shared = [0x44u8; 32];
        let c_cipher = Arc::new(SessionCipher::from_shared_secret(&shared, session_id, true).unwrap());
        let h_cipher =
            Arc::new(SessionCipher::from_shared_secret(&shared, session_id, false).unwrap());
        let host_sock = Arc::new(HybridSessionTransport::bind_dual_stack_any().unwrap());
        let peer_addr: SocketAddr = "127.0.0.1:40001".parse().unwrap();
        let host = HybridSessionTransport::new(host_sock, session_id, "host", h_cipher, 1);

        let seal = |channel, seq: u64, msg: &Bytes| {
            let hdr = WireHeader::new(
                channel,
                WireHeader::FLAG_ENCRYPTED | WireHeader::FLAG_URGENT,
                session_id,
                seq,
                0,
            );
            c_cipher.seal_datagram(hdr, msg).unwrap()
        };

        // Newer abs move (seq 10) then older abs move (seq 8) -> only seq 10 passes.
        let newer_abs = encode_bincode(&ControlMessage::InputBatch(vec![
            InputEvent::MouseMoveAbsolute {
                surface_id: 1,
                norm_x: 0.8,
                norm_y: 0.8,
            },
        ]))
        .unwrap();
        let older_abs = encode_bincode(&ControlMessage::InputBatch(vec![
            InputEvent::MouseMoveAbsolute {
                surface_id: 1,
                norm_x: 0.2,
                norm_y: 0.2,
            },
        ]))
        .unwrap();
        let rel_move = encode_bincode(&ControlMessage::InputBatch(vec![
            InputEvent::MouseMoveRelative { dx: 5, dy: -3 },
        ]))
        .unwrap();
        assert!(
            host.handle_raw_datagram(&seal(ChannelKind::Control, 10, &newer_abs), peer_addr)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            host.handle_raw_datagram(&seal(ChannelKind::Control, 8, &older_abs), peer_addr)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            host.handle_raw_datagram(&seal(ChannelKind::Control, 9, &rel_move), peer_addr)
                .await
                .unwrap()
                .is_some(),
            "relative mouse deltas must never be dropped when out of order"
        );

        // Newer cursor (seq 20) then older shapeless cursor (seq 18 dropped) then older shape
        // cursor (seq 19 kept for shape caching).
        let newer_cur = encode_bincode(&CursorFastUpdate {
            surface_id: 1,
            x: 200,
            y: 200,
            visible: true,
            shape_hash: 1,
            shape: None,
        })
        .unwrap();
        let older_cur = encode_bincode(&CursorFastUpdate {
            surface_id: 1,
            x: 100,
            y: 100,
            visible: true,
            shape_hash: 1,
            shape: None,
        })
        .unwrap();
        let older_shape_cur = encode_bincode(&CursorFastUpdate {
            surface_id: 1,
            x: 120,
            y: 120,
            visible: true,
            shape_hash: 2,
            shape: Some(prismadesk_proto::CursorShapePayload {
                format: prismadesk_proto::CursorPixelFormat::Rgba8,
                width: 1,
                height: 1,
                hotspot_x: 0,
                hotspot_y: 0,
                pixels: vec![255, 255, 255, 255],
            }),
        })
        .unwrap();
        assert!(
            host.handle_raw_datagram(&seal(ChannelKind::CursorFastPath, 20, &newer_cur), peer_addr)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            host.handle_raw_datagram(&seal(ChannelKind::CursorFastPath, 18, &older_cur), peer_addr)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            host.handle_raw_datagram(
                &seal(ChannelKind::CursorFastPath, 19, &older_shape_cur),
                peer_addr,
            )
            .await
            .unwrap()
            .is_some(),
            "older cursor packets carrying shape bitmaps must pass through"
        );
    }

    #[test]
    fn seal_datagram_parts_matches_seal_datagram_exactly() {
        let shared = [0x99u8; 32];
        let c1 = SessionCipher::from_shared_secret(&shared, 42, true).unwrap();
        let c2 = SessionCipher::from_shared_secret(&shared, 42, true).unwrap();
        let opener = SessionCipher::from_shared_secret(&shared, 42, false).unwrap();
        let hdr = WireHeader::new(ChannelKind::VideoShard, 0, 42, 7, 1234);
        let p1 = b"header-part-";
        let p2 = b"payload-part-0123456789";
        let mut combined = Vec::from(&p1[..]);
        combined.extend_from_slice(p2);
        let b1 = c1.seal_datagram(hdr, &combined).unwrap();
        let b2 = c2.seal_datagram_parts(hdr, p1, p2).unwrap();
        assert_eq!(b1, b2);
        let (_, plain) = opener.open_datagram(&b2).unwrap();
        assert_eq!(&plain[..], &combined[..]);
    }
}
