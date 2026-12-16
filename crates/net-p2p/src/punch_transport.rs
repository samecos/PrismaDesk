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
//!   while the relay ticket is still valid.
//! * **Fragmentation.** Control, cursor and audio payloads larger than `MAX_FRAGMENT_PAYLOAD`
//!   (1152 bytes, chosen so the sealed datagram stays under the 1360-byte safe UDP MTU) are split
//!   into `FLAG_FRAGMENT` datagrams carrying an 8-byte `[message_id u32 | index u16 | count u16]`
//!   header (big-endian) and reassembled by `accept_fragment`, up to
//!   `MAX_FRAGMENTED_MESSAGE_BYTES` (8 MiB) per message. Video shards are sent whole.
//! * **Reliable control.** [`HybridSessionTransport::send_control`] prefixes the encoded message
//!   with a `ReliableControlHeader` (`reliable_seq`, piggybacked `cumulative_ack`) and sets
//!   `FLAG_RELIABLE_CONTROL`; the receiver delivers messages in sequence order and answers each
//!   with a `ControlAckPacket` (`FLAG_CONTROL_ACK`, cumulative ack plus 64-bit selective
//!   bitmap). Unacked messages are retransmitted with capped exponential backoff until acked or
//!   dropped after `RELIABLE_CONTROL_MAX_RETRIES` retransmissions.
//! * **Maintenance ticks.** [`HybridSessionTransport::recv_event`] runs a maintenance tick every
//!   80 ms while waiting for datagrams, so retransmits, relay keepalives and failback continue as
//!   long as the receive loop is pumped; callers without a receive loop can call
//!   [`HybridSessionTransport::poll_maintenance`] directly.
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
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use prismadesk_proto::{
    AudioPacket, ChannelKind, ControlAckPacket, ControlMessage, CursorFastUpdate,
    EndpointCandidate, NatType, ProtoError, RelayAllocation, RelayControlPacket,
    ReliableControlHeader, StunProbeMessage, TransportTier, VideoShardHeader, WireHeader,
    decode_bincode, encode_bincode,
};

use crate::{
    EncodedVideoShard, NetError, SessionCipher, decode_stun_datagram, encode_stun_datagram,
    expand_hole_punch_targets, normalize_socket_addr, send_udp_dual_stack, to_socket_target,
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
    /// unreliable ones are delivered as they arrive.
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
// Incomplete reassemblies older than this are purged the next time a fragment arrives.
const CONTROL_REASSEMBLY_TIMEOUT: Duration = Duration::from_secs(5);

/// Reliable control retransmission parameters.
// Base retransmission timeout; doubles per retry up to `RELIABLE_CONTROL_MAX_RTO`.
const RELIABLE_CONTROL_INITIAL_RTO: Duration = Duration::from_millis(80);
// Upper bound on the backed-off retransmission timeout.
const RELIABLE_CONTROL_MAX_RTO: Duration = Duration::from_millis(400);
// Retransmissions attempted before an unacked message is dropped from the send queue.
const RELIABLE_CONTROL_MAX_RETRIES: u8 = 12;
// Send-queue capacity; inserting beyond this evicts the lowest sequence number still queued.
const MAX_INFLIGHT_RELIABLE_CONTROL: usize = 256;
// Buffered out-of-order receive messages before the window is force-advanced.
const MAX_OOO_RELIABLE_CONTROL: usize = 64;
// Age of the oldest buffered out-of-order message at which the receive window is force-advanced.
const OOO_RELIABLE_FLUSH_TIMEOUT: Duration = Duration::from_millis(300);

/// Default dead-path threshold before automatically failing back from Direct P2P to Relay hot-standby.
pub const DEFAULT_DIRECT_FAILBACK_TIMEOUT: Duration = Duration::from_millis(2500);
// Minimum spacing between periodic UDP `BindSession` keepalives sent by `poll_maintenance`.
const RELAY_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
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
    /// Instant the first fragment arrived; drives expiry and oldest-first eviction.
    first_seen: Instant,
}

/// A reliable control message kept until acknowledged or retry-exhausted.
#[derive(Clone)]
struct PendingReliableControl {
    /// Encoded `ControlMessage` without the reliable header, reframed on every transmission.
    control_bytes: Bytes,
    /// Instant of the last transmission, compared against the current RTO.
    last_sent: Instant,
    /// Retransmission count; also selects the exponential backoff step.
    retries: u8,
}

/// Receive-side state of the in-order reliable control channel.
#[derive(Default)]
struct RxReliableState {
    /// Highest reliable sequence number delivered contiguously so far.
    cumulative_ack: u32,
    /// Buffered messages above `cumulative_ack`, keyed by sequence, with their arrival instant.
    out_of_order: BTreeMap<u32, (ControlMessage, Instant)>,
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
/// state is guarded by `parking_lot` locks and atomics. [`Self::recv_event`] should be driven by
/// a single receive task, because it owns the socket's `recv_from` side and would otherwise
/// compete with the passive `recv_from` done inside [`Self::start_punch_and_relay_race`].
///
/// Dropping the transport aborts the TCP relay reader and writer tasks but does not close the
/// shared UDP socket, which stays alive while any `Arc` clone is held.
pub struct HybridSessionTransport {
    /// Shared bound UDP socket; all UDP sends and receives go through it.
    socket: Arc<UdpSocket>,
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
    /// Relay allocation and the instant it was stored, checked against `expires_in_secs`.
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
    // TCP-443 disguised fallback relay state
    /// Active TCP relay connection as `(relay_addr, outbound frame sender)`; the relay address is
    /// also reported as the source of inbound frames from that connection.
    tcp_tx: RwLock<Option<(SocketAddr, mpsc::Sender<Bytes>)>>,
    /// Inbound TCP relay frames forwarded by the reader task to `recv_event`.
    tcp_inbound_tx: mpsc::Sender<(Bytes, SocketAddr)>,
    /// Receiving half of `tcp_inbound_tx`, locked while `recv_event` waits on it.
    tcp_inbound_rx: tokio::sync::Mutex<mpsc::Receiver<(Bytes, SocketAddr)>>,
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
    /// Events decoded outside `recv_event` (punch race, reliable reordering, aged-OOO flush)
    /// waiting to be returned by the next call.
    ready_events: Mutex<VecDeque<InboundMediaEvent>>,
}

/// Aborts the TCP relay reader/writer tasks so they do not outlive the transport.
impl Drop for HybridSessionTransport {
    fn drop(&mut self) {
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
        let (tcp_inbound_tx, tcp_inbound_rx) = mpsc::channel(2048);
        let now = Instant::now();
        Self {
            socket,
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
            tcp_tx: RwLock::new(None),
            tcp_inbound_tx,
            tcp_inbound_rx: tokio::sync::Mutex::new(tcp_inbound_rx),
            tcp_tasks: Mutex::new(Vec::new()),
            tx_reliable_seq: AtomicU32::new(1),
            has_pending_reliable: AtomicBool::new(false),
            tx_reliable_queue: Mutex::new(BTreeMap::new()),
            rx_reliable: Mutex::new(RxReliableState::default()),
            ready_events: Mutex::new(VecDeque::new()),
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
    /// timestamping it now for local TTL checks. Does not change the active path.
    pub fn set_relay_ticket(&self, ticket: RelayAllocation) {
        *self.relay_ticket.write() = Some((ticket, Instant::now()));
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

    /// Sets how long a direct path may receive nothing before [`Self::poll_maintenance`] fails
    /// back to the relay; values below 50 ms are clamped to 50 ms.
    pub fn set_direct_failback_timeout(&self, timeout: Duration) {
        *self.direct_failback_timeout.write() = timeout.max(Duration::from_millis(50));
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
    /// `max(expires_in_secs, 5)` seconds counted from [`Self::set_relay_ticket`].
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

    /// Sends one raw datagram to `target`, mapping the address for dual-stack sockets through
    /// [`send_udp_dual_stack`].
    async fn send_udp_to(&self, payload: &[u8], target: SocketAddr) -> Result<(), NetError> {
        send_udp_dual_stack(&self.socket, payload, target).await?;
        Ok(())
    }

    /// Transmits one already-sealed datagram over `path`.
    ///
    /// `RelayTls443` paths queue the datagram to the TCP relay writer task (awaiting channel
    /// capacity), while all other tiers send over UDP to `path.remote_addr`.
    ///
    /// # Errors
    ///
    /// Returns [`NetError::NoActiveTransportPath`] for a TCP path when no writer task is
    /// connected or its channel has closed, and propagates UDP send errors.
    async fn send_over_path(&self, path: ActivePathState, datagram: Bytes) -> Result<(), NetError> {
        if path.tier == TransportTier::RelayTls443 {
            let tx_opt = self.tcp_tx.read().as_ref().map(|(_, tx)| tx.clone());
            let Some(tx) = tx_opt else {
                return Err(NetError::NoActiveTransportPath);
            };
            tx.send(datagram)
                .await
                .map_err(|_| NetError::NoActiveTransportPath)?;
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
    /// `session_id`; its `peer_bound` flag is stored. On success any previous TCP relay tasks are
    /// aborted and replaced by a writer task (draining a 2048-frame channel, skipping frames
    /// longer than `u16::MAX`) and a reader task (forwarding each frame into the inbound channel
    /// tagged with the relay address). Both tasks exit silently on I/O errors or frames shorter
    /// than `WireHeader::LEN`. Finally the active path is set to `RelayTls443` and the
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
                std::io::Error::new(std::io::ErrorKind::TimedOut, "TCP-443 relay connect timeout")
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
                std::io::Error::new(std::io::ErrorKind::TimedOut, "TCP-443 relay BindAck timeout")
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
                return Err(NetError::Protocol("TCP-443 relay session_id mismatch".into()));
            }
            self.relay_bound_ack.store(true, Ordering::Release);
            self.relay_peer_bound.store(peer_bound, Ordering::Release);
        } else {
            return Err(NetError::Protocol(
                "expected RelayControlPacket::BindAck from TCP-443 relay".into(),
            ));
        }

        // Replace any prior TCP relay worker tasks cleanly
        {
            let mut tasks = self.tcp_tasks.lock();
            for old in tasks.drain(..) {
                old.abort();
            }
        }

        let (out_tx, mut out_rx) = mpsc::channel::<Bytes>(2048);
        let writer_task = tokio::spawn(async move {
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

        let inbound_tx = self.tcp_inbound_tx.clone();
        let reader_task = tokio::spawn(async move {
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
                if inbound_tx.send((Bytes::from(frame), tls_addr)).await.is_err() {
                    break;
                }
            }
        });

        *self.tcp_tx.write() = Some((tls_addr, out_tx));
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

    /// Seals `plaintext` on `channel` with `FLAG_URGENT` when `urgent` is set and sends it over
    /// the active path.
    async fn send_encrypted_channel(
        &self,
        channel: ChannelKind,
        urgent: bool,
        plaintext: &[u8],
    ) -> Result<(), NetError> {
        let flags = if urgent { WireHeader::FLAG_URGENT } else { 0 };
        self.send_encrypted_datagram(channel, flags, plaintext).await
    }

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

    /// Sends a control message with ordered, reliable, retransmitted delivery.
    ///
    /// First pumps `poll_reliable_retransmits` if an earlier message is still pending. The encoded
    /// message is prefixed with a `ReliableControlHeader` carrying the next `reliable_seq` and the
    /// current cumulative receive ack, then queued with zero retries; if the queue already holds
    /// `MAX_INFLIGHT_RELIABLE_CONTROL` (256) entries, the lowest sequence number is evicted first.
    /// The framed payload is sent on `ChannelKind::Control` with
    /// `FLAG_URGENT | FLAG_RELIABLE_CONTROL` and is fragmented when it exceeds
    /// `MAX_FRAGMENT_PAYLOAD`.
    ///
    /// The queue entry is inserted before sending, so a message whose initial send fails (for
    /// example because no path is active yet) stays queued for retransmission once a path exists.
    ///
    /// # Errors
    ///
    /// Returns bincode encoding errors, [`NetError::Protocol`] if the framed message exceeds
    /// `MAX_FRAGMENTED_MESSAGE_BYTES`, and send errors from the active path.
    pub async fn send_control(&self, msg: &ControlMessage) -> Result<(), NetError> {
        if self.has_pending_reliable.load(Ordering::Relaxed) {
            let _ = self.poll_reliable_retransmits().await;
        }
        let control_bytes = encode_bincode(msg)?;
        let reliable_seq = self.tx_reliable_seq.fetch_add(1, Ordering::Relaxed);
        let framed = self.build_reliable_control_payload(reliable_seq, &control_bytes)?;

        {
            let mut q = self.tx_reliable_queue.lock();
            if q.len() >= MAX_INFLIGHT_RELIABLE_CONTROL {
                if let Some(&oldest) = q.keys().next() {
                    q.remove(&oldest);
                }
            }
            q.insert(
                reliable_seq,
                PendingReliableControl {
                    control_bytes,
                    last_sent: Instant::now(),
                    retries: 0,
                },
            );
            self.has_pending_reliable.store(true, Ordering::Release);
        }

        self.send_fragmentable_with_flags(
            ChannelKind::Control,
            WireHeader::FLAG_URGENT | WireHeader::FLAG_RELIABLE_CONTROL,
            &framed,
        )
        .await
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
    /// reassembled by the peer.
    ///
    /// # Errors
    ///
    /// Propagates encoding, size-limit and send errors.
    pub async fn send_cursor(&self, cursor: &CursorFastUpdate) -> Result<(), NetError> {
        let body = encode_bincode(cursor)?;
        self.send_fragmentable(ChannelKind::CursorFastPath, true, &body)
            .await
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
    /// `[message_id u32 | index u16 | count u16]` header followed by the chunk. The task yields to
    /// the executor after every fourth fragment so the receiver can drain its socket buffer.
    /// Reassembly is done by `accept_fragment`.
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
            self.send_encrypted_datagram(
                channel,
                extra_flags | WireHeader::FLAG_FRAGMENT,
                &plain,
            )
            .await?;
            // Let the receiver drain between fragments instead of overflowing its socket buffer.
            if index % 4 == 3 {
                tokio::task::yield_now().await;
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
        let body = encode_bincode(audio)?;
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
        let mut buf = BytesMut::with_capacity(VideoShardHeader::LEN + shard.payload.len());
        shard.header.encode(&mut buf);
        buf.extend_from_slice(&shard.payload);
        self.send_encrypted_channel(ChannelKind::VideoShard, false, &buf)
            .await
    }

    /// Retransmits due reliable control messages and drops retry-exhausted ones.
    ///
    /// Returns immediately when no active path is installed, leaving the queue untouched. Each
    /// entry with `retries >= RELIABLE_CONTROL_MAX_RETRIES` (12) is removed; otherwise it is
    /// retransmitted once the time since `last_sent` reaches the RTO
    /// `min(80 ms * 2^min(retries, 3), 400 ms)` (80, 160, 320, then 400 ms), incrementing `retries`
    /// and refreshing `last_sent`. At most 8 messages are retransmitted per call, in reliable
    /// sequence order. Retransmit send failures are ignored.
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
            let mut expired = Vec::new();
            for (&seq, entry) in q.iter_mut() {
                if entry.retries >= RELIABLE_CONTROL_MAX_RETRIES {
                    expired.push(seq);
                    continue;
                }
                let rto = (RELIABLE_CONTROL_INITIAL_RTO * (1u32 << entry.retries.min(3)))
                    .min(RELIABLE_CONTROL_MAX_RTO);
                if now.saturating_duration_since(entry.last_sent) >= rto {
                    entry.last_sent = now;
                    entry.retries += 1;
                    due.push((seq, entry.control_bytes.clone()));
                    if due.len() >= 8 {
                        break;
                    }
                }
            }
            for seq in expired {
                q.remove(&seq);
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

    /// Force-advances the reliable-control receive window when its oldest buffered out-of-order
    /// message has waited at least `OOO_RELIABLE_FLUSH_TIMEOUT` (300 ms).
    ///
    /// Sets `cumulative_ack` to the lowest buffered sequence number, delivers it and every
    /// contiguous successor by pushing them onto the ready-event queue, and abandons still-missing
    /// lower sequences so delivery cannot stall on a lost message. Does nothing when the
    /// out-of-order buffer is empty or still young.
    fn flush_aged_out_of_order_control(&self) {
        let now = Instant::now();
        let mut flushed = Vec::new();
        {
            let mut rx = self.rx_reliable.lock();
            let Some(& (_, first_ts)) = rx.out_of_order.values().next() else {
                return;
            };
            if now.saturating_duration_since(first_ts) < OOO_RELIABLE_FLUSH_TIMEOUT {
                return;
            }
            if let Some((&first_seq, _)) = rx.out_of_order.iter().next() {
                rx.cumulative_ack = first_seq;
                if let Some((msg, _)) = rx.out_of_order.remove(&first_seq) {
                    flushed.push(msg);
                }
                loop {
                    let next_seq = rx.cumulative_ack + 1;
                    let Some((next_msg, _)) = rx.out_of_order.remove(&next_seq) else {
                        break;
                    };
                    rx.cumulative_ack = next_seq;
                    flushed.push(next_msg);
                }
            }
        }
        if !flushed.is_empty() {
            let mut ready = self.ready_events.lock();
            for msg in flushed {
                ready.push_back(InboundMediaEvent::Control(msg));
            }
        }
    }

    /// Runs periodic transport maintenance and reports a path change.
    ///
    /// In order:
    /// 1. Retransmits unacknowledged `FLAG_RELIABLE_CONTROL` messages when any are queued.
    /// 2. Flushes out-of-order reliable control messages that have aged out.
    /// 3. If a stored relay ticket is still valid, sends a `BindSession` keepalive once at least
    ///    `RELAY_KEEPALIVE_INTERVAL` (15 s) has passed since the last one, so NAT bindings and the
    ///    relay allocation stay live. The keepalive goes through the TCP relay channel when one is
    ///    connected (`try_send`, so it is dropped if the channel is full) and otherwise over UDP
    ///    to `relay_udp_addr`. Without a valid ticket the call returns `Ok(None)` at this point.
    /// 4. If the active path is not relayed and nothing has arrived for longer than the failback
    ///    timeout (default 2.5 s, see [`Self::set_direct_failback_timeout`]), fails back to the
    ///    relay: the connected TCP relay if present; else a new TCP-443 connection when
    ///    `local_nat` is `UdpBlocked` and `relay_tls_addr` is present; else `RelayUdp` after
    ///    sending a `BindSession`. The new path is installed, inbound activity is reset, and the
    ///    path is returned.
    ///
    /// # Errors
    ///
    /// Propagates connection errors from the TCP-443 failback branch; other encode and send
    /// failures are ignored.
    pub async fn poll_maintenance(&self) -> Result<Option<ActivePathState>, NetError> {
        if self.has_pending_reliable.load(Ordering::Relaxed) {
            let _ = self.poll_reliable_retransmits().await;
        }
        self.flush_aged_out_of_order_control();

        let Some(ticket) = self.has_valid_relay_ticket() else {
            return Ok(None);
        };

        // Periodic Relay keepalive
        let should_keepalive = {
            let mut last_ka = self.last_relay_keepalive.lock();
            if last_ka.elapsed() >= RELAY_KEEPALIVE_INTERVAL {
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
                let tcp_tx = self.tcp_tx.read().as_ref().map(|(_, tx)| tx.clone());
                if let Some(tx) = tcp_tx {
                    let _ = tx.try_send(bind_raw);
                } else {
                    let _ = self.send_udp_to(&bind_raw, ticket.relay_udp_addr).await;
                }
            }
        }

        // Dead Direct-P2P path detection -> automatic failback to Relay!
        let failback_timeout = *self.direct_failback_timeout.read();
        if let Some(curr) = self.active_path() {
            let silence = self.last_inbound_instant.lock().elapsed();
            if !curr.is_relayed && silence > failback_timeout {
                let tcp_active = self.tcp_tx.read().as_ref().map(|(addr, _)| *addr);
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
                        let _ = self.send_udp_to(&bind_raw, ticket.relay_udp_addr).await;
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

    /// Waits for and processes the next inbound event.
    ///
    /// Events already queued (from the punch race, reliable reordering, or an aged out-of-order
    /// flush) are returned first. Otherwise performs a biased `select!` over inbound TCP relay
    /// frames, the UDP socket, and an 80 ms timer. Each frame or datagram is passed to
    /// [`Self::handle_raw_datagram`]; when the timer fires, [`Self::poll_maintenance`] runs and a
    /// failback result is returned as [`InboundMediaEvent::PathPromoted`].
    ///
    /// Should be driven by a single task at a time; concurrent callers would compete for UDP
    /// datagrams. Duplicate, unauthenticated, or unrecognized datagrams produce no event and the
    /// loop continues. A 64 KiB receive buffer is allocated per call.
    ///
    /// # Errors
    ///
    /// Propagates socket I/O errors from `recv_from`, datagram decode, decryption or replay
    /// errors from [`Self::handle_raw_datagram`], and maintenance errors.
    pub async fn recv_event(&self) -> Result<InboundMediaEvent, NetError> {
        let mut buf = vec![0u8; 65_536];
        loop {
            if let Some(queued) = self.ready_events.lock().pop_front() {
                return Ok(queued);
            }

            enum Step {
                Udp(Result<(usize, SocketAddr), std::io::Error>),
                Tcp((Bytes, SocketAddr)),
                Tick,
            }

            // Biased so queued TCP relay frames drain before UDP; the 80 ms tick bounds idle time
            // and drives maintenance even when no datagrams arrive.
            let step = {
                let mut tcp_rx = self.tcp_inbound_rx.lock().await;
                tokio::select! {
                    biased;
                    Some(item) = tcp_rx.recv() => Step::Tcp(item),
                    res = self.socket.recv_from(&mut buf) => Step::Udp(res),
                    _ = tokio::time::sleep(Duration::from_millis(80)) => Step::Tick,
                }
            };

            match step {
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
    ///   `relay_bound_ack` / `relay_peer_bound` and refreshes inbound activity. No event.
    /// * `Handshake` — ignored; no event.
    /// * `Control`, `VideoShard`, `AudioFrame`, `CursorFastPath` — decrypted and authenticated by
    ///   the session cipher (replay window and AEAD), which also refreshes inbound activity.
    ///   Control frames with `FLAG_CONTROL_ACK` update the reliable send queue and produce no
    ///   event. `FLAG_FRAGMENT` payloads are buffered until the message is complete.
    ///   `FLAG_RELIABLE_CONTROL` payloads go through ordered reliable delivery. Other control,
    ///   audio and cursor payloads are bincode-decoded; video shards return their decrypted
    ///   shard header and payload without FEC decoding.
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
                        let audio: AudioPacket = decode_bincode(&body)?;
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
    /// each set bit in the 64-bit `selective_bitmap`. When the bitmap is non-zero, up to 4
    /// remaining messages below the highest selectively acknowledged sequence that have not been
    /// sent for at least 15 ms are retransmitted immediately (fast retransmit), counting as a
    /// retry. Retransmissions are fragmented when necessary; send failures are ignored.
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
                        && entry.retries < RELIABLE_CONTROL_MAX_RETRIES
                        && now.saturating_duration_since(entry.last_sent)
                            >= Duration::from_millis(15)
                    {
                        entry.last_sent = now;
                        entry.retries += 1;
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
    /// buffered up to `MAX_OOO_RELIABLE_CONTROL` (64). When the buffer is full, the new message is
    /// still inserted and the window is force-advanced to the lowest buffered sequence, dropping
    /// any gap so delivery cannot stall.
    ///
    /// A `ControlAckPacket` carrying `cumulative_ack` and a 64-bit selective bitmap starting at
    /// `cumulative_ack + 1` is sent to `src` (or over the active path) for every valid reliable
    /// frame, including duplicates and out-of-order ones. The first message ready for delivery is
    /// returned; any additional ones are queued for the next [`Self::recv_event`] call.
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

        let (deliverable, ack_pkt) = {
            let mut rx = self.rx_reliable.lock();
            let mut out = Vec::new();

            // Sequence 0 is out-of-band (the sender's counter starts at 1): deliver immediately.
            if seq == 0 {
                out.push(msg);
            } else if seq <= rx.cumulative_ack || rx.out_of_order.contains_key(&seq) {
                // Duplicate retransmission: drop duplicate, re-send current ACK below
            } else if seq == rx.cumulative_ack + 1 {
                rx.cumulative_ack = seq;
                out.push(msg);
                loop {
                    let next_seq = rx.cumulative_ack + 1;
                    let Some((next_msg, _)) = rx.out_of_order.remove(&next_seq) else {
                        break;
                    };
                    rx.cumulative_ack = next_seq;
                    out.push(next_msg);
                }
            } else if rx.out_of_order.len() < MAX_OOO_RELIABLE_CONTROL {
                rx.out_of_order.insert(seq, (msg, Instant::now()));
            } else {
                // Bounded OOO buffer overflow safety valve: advance window without losing packet
                rx.out_of_order.insert(seq, (msg, Instant::now()));
                if let Some((&lowest, _)) = rx.out_of_order.iter().next() {
                    rx.cumulative_ack = lowest;
                    if let Some((m, _)) = rx.out_of_order.remove(&lowest) {
                        out.push(m);
                    }
                    loop {
                        let next_seq = rx.cumulative_ack + 1;
                        let Some((next_msg, _)) = rx.out_of_order.remove(&next_seq) else {
                            break;
                        };
                        rx.cumulative_ack = next_seq;
                        out.push(next_msg);
                    }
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
            let ack = ControlAckPacket {
                ack_seq: rx.cumulative_ack,
                selective_bitmap,
            };
            (out, ack)
        };

        self.send_control_ack(&ack_pkt, src).await;

        let mut iter = deliverable.into_iter();
        let Some(first) = iter.next() else {
            return Ok(None);
        };
        let rest: Vec<ControlMessage> = iter.collect();
        if !rest.is_empty() {
            let mut ready = self.ready_events.lock();
            for m in rest {
                ready.push_back(InboundMediaEvent::Control(m));
            }
        }
        Ok(Some(InboundMediaEvent::Control(first)))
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
    /// Pending messages are keyed by `(channel, message_id)` and bounded: entries older than
    /// `CONTROL_REASSEMBLY_TIMEOUT` (5 s) are purged on each call, at most
    /// `MAX_PENDING_CONTROL_MESSAGES` (32) are kept by evicting the oldest, and a message whose
    /// accumulated bytes exceed `MAX_FRAGMENTED_MESSAGE_BYTES` is dropped.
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
        if count.saturating_mul(MAX_FRAGMENT_PAYLOAD) > MAX_FRAGMENTED_MESSAGE_BYTES + MAX_FRAGMENT_PAYLOAD {
            return None;
        }

        let key = (channel, message_id);
        let now = Instant::now();
        let mut guard = self.rx_fragments.lock();
        guard.retain(|_, pending| now.duration_since(pending.first_seen) <= CONTROL_REASSEMBLY_TIMEOUT);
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
                },
            );
        }

        let pending = guard.get_mut(&key)?;
        if pending.fragments.len() != count || pending.fragments[index].is_some() {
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
