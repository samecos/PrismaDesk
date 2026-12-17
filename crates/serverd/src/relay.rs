//! High-throughput zero-decryption relay.
//!
//! Two transports share one [`RelayManager`]:
//!
//! * **UDP (default `:21119`)** — the hot path for 4K/120fps media. Incoming datagrams are
//!   demultiplexed with the fixed 28-byte [`prismadesk_proto::WireHeader`];
//!   `ChannelKind::RelayEnvelope` carries
//!   [`prismadesk_proto::RelayControlPacket::BindSession`] /
//!   [`prismadesk_proto::RelayControlPacket::BindAck`], and every other channel is forwarded
//!   **byte-for-byte unmodified** to the paired peer. The relay never holds session keys, so it
//!   cannot decrypt video, audio, input or clipboard traffic.
//! * **TCP (optional `:443`)** — a `u16` big-endian length-prefixed framing of the exact same
//!   datagrams for strict UDP-blocked networks (hotel / corporate firewalls). TCP peers can be
//!   paired with UDP peers, so a Host on a UDP-capable link can still serve a firewalled Client.
//!
//! Allocations are tracked in a `DashMap` (O(1) lookup by `session_id`) and cleaned up by a
//! background reaper.
//!
//! # Session model
//!
//! * A ticket ([`prismadesk_proto::RelayAllocation`]) carries a random 16-byte auth token;
//!   `BindSession` must present the matching token or the bind is rejected.
//! * Each allocation has two peer slots, each owned by a logical client `device_id`. Rebinding
//!   the same `device_id` — from a new UDP source after NAT rebinding, or across the UDP/TCP-443
//!   fallback — updates that slot's peer source in place instead of consuming the other slot, so
//!   one client can never pair with itself or exhaust the session. A third distinct `device_id`
//!   gets [`RelayError::SessionFull`], and UDP and TCP peers may be paired freely.
//! * Forwarding resolves the opposite slot from the sender's current source, so after a peer
//!   updates its address the counterpart immediately forwards to the newest source.
//! * Forwarding refreshes the allocation TTL, and expired allocations are removed lazily on
//!   bind/forward plus periodically by [`crate::relay::run_reaper`].
//! * TCP peers get a bounded outbound queue so a slow TCP link cannot stall the shared UDP loop;
//!   excess datagrams are dropped because the media layer is loss-tolerant (FEC).
//! * A TCP connection that does not start with valid PrismaDesk framing receives a fixed HTTP
//!   400 response (`TCP_DECOY_RESPONSE`) and is closed.
//!
//! All sockets are created through `socket2` and driven by Tokio; the module has no
//! platform-specific branches.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use dashmap::DashMap;
use parking_lot::RwLock;
use rand::RngExt;
use socket2::{Domain, Protocol, SockRef, Socket, TcpKeepalive, Type};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::tcp::OwnedReadHalf;
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, warn};

use prismadesk_proto::{
    ChannelKind, PRISMA_WIRE_MAGIC, RelayAllocation, RelayControlPacket, WireHeader,
};

/// Largest datagram the relay accepts (a `u16` length prefix bounds the TCP path).
///
/// Matches the maximum value of the TCP framing's `u16` length prefix and is used as the receive
/// buffer size for both the UDP loop and each TCP connection.
pub const MAX_RELAY_DATAGRAM: usize = 65_535;

/// Timeout applied to the very first length prefix (and first frame read) of a TCP relay
/// connection.
///
/// Bounds how long a connection may stay idle before proving it speaks the PrismaDesk framing.
const TCP_FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(10);

/// Read timeout applied to each subsequent TCP relay frame once the connection is established.
///
/// A peer that stays silent for this long is considered dead and disconnected.
const TCP_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

/// Maximum time one outbound write/flush may block before the writer task gives up and closes
/// the connection. Bounds cleanup when a half-open TCP peer stops reading and its socket buffer
/// stays full.
const TCP_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long connection cleanup waits for the writer task to finish before aborting it.
const TCP_WRITER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

/// Idle time before the kernel starts TCP keepalive probes on a relay socket.
const TCP_KEEPALIVE_TIME: Duration = Duration::from_secs(30);

/// Interval between TCP keepalive probes on a relay socket.
const TCP_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);

/// Failed TCP keepalive probes tolerated before the kernel drops a relay socket.
const TCP_KEEPALIVE_RETRIES: u32 = 3;

/// Outbound queue depth for a TCP relay peer (datagrams, ~2.7 MB at 1360-byte MTU).
const TCP_PEER_QUEUE: usize = 2048;

/// Fixed HTTP 400 response served to probers that do not speak the PrismaDesk framing, so a
/// TCP/443 relay looks like an ordinary misconfigured HTTPS endpoint to active scanners.
const TCP_DECOY_RESPONSE: &[u8] =
    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

/// Errors produced while allocating, binding or forwarding through a relay session.
#[derive(Debug, thiserror::Error)]
pub enum RelayError {
    /// No allocation exists for the given `session_id` (never allocated or already reaped).
    #[error("unknown relay session {0}")]
    UnknownSession(u64),
    /// The presented auth token does not match the session's ticket token.
    #[error("invalid relay auth token for session {0}")]
    InvalidToken(u64),
    /// Both peer slots are already occupied by different peer sources.
    #[error("relay session {0} already has two bound peers")]
    SessionFull(u64),
    /// The source is bound, but the opposite slot is still empty.
    #[error("relay session {0} has no paired peer bound yet")]
    NoPeer(u64),
    /// The allocation's TTL has elapsed; the entry is removed when this error is produced.
    #[error("relay session {0} has expired")]
    Expired(u64),
    /// The peer's outbound channel is closed. Currently not constructed by this module.
    #[error("relay peer channel closed")]
    ChannelClosed,
    /// Underlying socket I/O failure.
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    /// Malformed bincode payload or framing violation.
    #[error("protocol error: {0}")]
    Protocol(String),
}

/// Identity of a peer currently bound to a relay slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelaySource {
    /// A UDP peer identified by its (possibly NAT-mapped) `SocketAddr`.
    Udp(SocketAddr),
    /// A TCP fallback peer identified by its connection id.
    Tcp(u64),
}

/// A frame queued towards a TCP fallback peer.
#[derive(Debug, Clone)]
pub enum RelayOutbound {
    /// A `u16` big-endian length-prefixed PrismaDesk datagram.
    Datagram {
        /// Datagram payload, excluding the length prefix added by the writer.
        datagram: Bytes,
        /// Allocation captured when the datagram is enqueued. A weak reference avoids a queue
        /// ownership cycle; if the allocation is gone, only the manager-wide totals are updated.
        origin: Weak<RelaySession>,
    },
    /// Raw bytes written without any framing (HTTP decoy response and pre-framed bind acks).
    Raw(Bytes),
}

/// A peer endpoint occupying one of the two slots of a [`RelaySession`].
#[derive(Clone)]
pub enum RelayPeer {
    /// A UDP peer addressed by its observed source socket address.
    Udp(SocketAddr),
    /// A TCP fallback peer identified by its connection id and fed through an outbound queue.
    Tcp {
        /// Unique connection identifier assigned by [`RelayManager`]; used as the peer source.
        conn_id: u64,
        /// Bounded queue consumed by the connection's writer task.
        tx: mpsc::Sender<RelayOutbound>,
    },
}

impl RelayPeer {
    /// Returns the source identity used to match incoming frames against this peer.
    pub fn source(&self) -> RelaySource {
        match self {
            RelayPeer::Udp(addr) => RelaySource::Udp(*addr),
            RelayPeer::Tcp { conn_id, .. } => RelaySource::Tcp(*conn_id),
        }
    }
}

impl std::fmt::Debug for RelayPeer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RelayPeer::Udp(addr) => write!(f, "RelayPeer::Udp({addr})"),
            RelayPeer::Tcp { conn_id, .. } => write!(f, "RelayPeer::Tcp(conn_id={conn_id})"),
        }
    }
}

/// Best-effort snapshot of relay forwarding counters.
///
/// Counting positions are deliberately fixed so congestion drops never inflate the
/// "forwarded" totals:
///
/// * `attempted`, `enqueued`, `dropped_queue_full`, `dropped_channel_closed` and
///   `send_failed` are incremented in [`RelayManager::forward_from`] after the session and
///   paired peer have been resolved. Every attempt ends in exactly one of those outcomes:
///   `attempted == enqueued + dropped_queue_full + dropped_channel_closed + send_failed`
///   for both packets and bytes.
/// * `written` and `write_failed` are incremented when a datagram is actually written out:
///   UDP `send_to` completions are recorded in `forward_from`, while TCP frames are recorded
///   by the writer task through `RelayManager::account_tcp_write`. A queued frame that is
///   never drained before its connection closes is counted in `enqueued` only.
///
/// All fields are loaded with relaxed ordering, so a snapshot is a best-effort diagnostic
/// view rather than linearizable state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ForwardStats {
    /// Datagrams offered to a resolved paired peer.
    pub packets_attempted: u64,
    /// Bytes offered to a resolved paired peer.
    pub bytes_attempted: u64,
    /// Datagrams accepted by the transport (UDP send completed or TCP queue accepted).
    pub packets_enqueued: u64,
    /// Bytes accepted by the transport.
    pub bytes_enqueued: u64,
    /// Datagrams actually written out (completed UDP sends plus flushed TCP frames).
    pub packets_written: u64,
    /// Bytes actually written out.
    pub bytes_written: u64,
    /// Forwarded TCP datagrams whose write or flush failed or timed out.
    pub packets_write_failed: u64,
    /// Bytes of forwarded TCP datagrams whose write or flush failed or timed out.
    pub bytes_write_failed: u64,
    /// TCP datagrams dropped because the peer's outbound queue was full.
    pub packets_dropped_queue_full: u64,
    /// Bytes dropped because the TCP peer's outbound queue was full.
    pub bytes_dropped_queue_full: u64,
    /// TCP datagrams dropped because the peer's outbound channel was closed.
    pub packets_dropped_channel_closed: u64,
    /// Bytes dropped because the TCP peer's outbound channel was closed.
    pub bytes_dropped_channel_closed: u64,
    /// UDP datagrams whose `send_to` failed.
    pub packets_send_failed: u64,
    /// Bytes of UDP datagrams whose `send_to` failed.
    pub bytes_send_failed: u64,
}

/// Atomic counters backing [`ForwardStats`] for one allocation or for the whole manager.
#[derive(Default)]
struct ForwardCounters {
    packets_attempted: AtomicU64,
    bytes_attempted: AtomicU64,
    packets_enqueued: AtomicU64,
    bytes_enqueued: AtomicU64,
    packets_written: AtomicU64,
    bytes_written: AtomicU64,
    packets_write_failed: AtomicU64,
    bytes_write_failed: AtomicU64,
    packets_dropped_queue_full: AtomicU64,
    bytes_dropped_queue_full: AtomicU64,
    packets_dropped_channel_closed: AtomicU64,
    bytes_dropped_channel_closed: AtomicU64,
    packets_send_failed: AtomicU64,
    bytes_send_failed: AtomicU64,
}

impl ForwardCounters {
    fn bump(packets: &AtomicU64, bytes: &AtomicU64, len: u64) {
        packets.fetch_add(1, Ordering::Relaxed);
        bytes.fetch_add(len, Ordering::Relaxed);
    }

    fn record_attempt(&self, bytes: u64) {
        Self::bump(&self.packets_attempted, &self.bytes_attempted, bytes);
    }

    fn record_enqueued(&self, bytes: u64) {
        Self::bump(&self.packets_enqueued, &self.bytes_enqueued, bytes);
    }

    fn record_written(&self, bytes: u64) {
        Self::bump(&self.packets_written, &self.bytes_written, bytes);
    }

    fn record_write_failed(&self, bytes: u64) {
        Self::bump(&self.packets_write_failed, &self.bytes_write_failed, bytes);
    }

    fn record_queue_full(&self, bytes: u64) {
        Self::bump(
            &self.packets_dropped_queue_full,
            &self.bytes_dropped_queue_full,
            bytes,
        );
    }

    fn record_channel_closed(&self, bytes: u64) {
        Self::bump(
            &self.packets_dropped_channel_closed,
            &self.bytes_dropped_channel_closed,
            bytes,
        );
    }

    fn record_send_failed(&self, bytes: u64) {
        Self::bump(&self.packets_send_failed, &self.bytes_send_failed, bytes);
    }

    fn snapshot(&self) -> ForwardStats {
        ForwardStats {
            packets_attempted: self.packets_attempted.load(Ordering::Relaxed),
            bytes_attempted: self.bytes_attempted.load(Ordering::Relaxed),
            packets_enqueued: self.packets_enqueued.load(Ordering::Relaxed),
            bytes_enqueued: self.bytes_enqueued.load(Ordering::Relaxed),
            packets_written: self.packets_written.load(Ordering::Relaxed),
            bytes_written: self.bytes_written.load(Ordering::Relaxed),
            packets_write_failed: self.packets_write_failed.load(Ordering::Relaxed),
            bytes_write_failed: self.bytes_write_failed.load(Ordering::Relaxed),
            packets_dropped_queue_full: self.packets_dropped_queue_full.load(Ordering::Relaxed),
            bytes_dropped_queue_full: self.bytes_dropped_queue_full.load(Ordering::Relaxed),
            packets_dropped_channel_closed: self
                .packets_dropped_channel_closed
                .load(Ordering::Relaxed),
            bytes_dropped_channel_closed: self.bytes_dropped_channel_closed.load(Ordering::Relaxed),
            packets_send_failed: self.packets_send_failed.load(Ordering::Relaxed),
            bytes_send_failed: self.bytes_send_failed.load(Ordering::Relaxed),
        }
    }
}

/// Result of a successful [`RelaySession::bind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BindOutcome {
    /// `true` when the *other* slot was already occupied (i.e. the session is now live).
    pub peer_bound: bool,
    /// Slot index this peer was placed in (`0` = A, `1` = B).
    pub slot: usize,
}

/// A bound peer slot: the logical `device_id` that owns the slot plus its latest transport source.
#[derive(Clone)]
struct BoundPeer {
    device_id: String,
    peer: RelayPeer,
}

/// One relay allocation: a `session_id` + `auth_token` pair with up to two bound peers.
///
/// Slots are keyed by the logical `device_id` presented in `BindSession`; the stored
/// [`RelayPeer`] holds the latest UDP source or TCP connection for that device. Slot access is
/// serialized by a `parking_lot::RwLock`; forwarding counters are relaxed atomics because they
/// are diagnostics/billing hints rather than linearizable state.
pub struct RelaySession {
    /// Session identifier shared with peers via the signaling ticket.
    pub session_id: u64,
    // Secret ticket token; compared in constant time by `matches_token`.
    auth_token: [u8; 16],
    // Two peer slots; slot 0 is A and slot 1 is B. Each slot is owned by one device_id, and a
    // slot is freed on TCP disconnect (or lazily when the allocation expires).
    peers: RwLock<[Option<BoundPeer>; 2]>,
    /// Instant the allocation was created.
    pub created_at: Instant,
    // Refreshable expiry deadline, updated on bind and on every forwarded datagram.
    expires_at: RwLock<Instant>,
    // Forwarding counters for this allocation; see [`ForwardStats`] for the counting points.
    stats: ForwardCounters,
}

impl RelaySession {
    /// Creates an unbound session whose expiry starts `ttl` from now.
    fn new(session_id: u64, auth_token: [u8; 16], ttl: Duration) -> Self {
        let now = Instant::now();
        Self {
            session_id,
            auth_token,
            peers: RwLock::new([None, None]),
            created_at: now,
            expires_at: RwLock::new(now + ttl),
            stats: ForwardCounters::default(),
        }
    }

    /// Constant-time token comparison (defends against remote timing oracles).
    ///
    /// Both tokens are fixed 16-byte arrays, so the loop always runs the same number of
    /// iterations and only the accumulated XOR is tested at the end.
    pub fn matches_token(&self, candidate: &[u8; 16]) -> bool {
        let mut diff = 0u8;
        for (a, b) in self.auth_token.iter().zip(candidate.iter()) {
            diff |= a ^ b;
        }
        diff == 0
    }

    /// Returns `true` once the refreshed expiry deadline has passed.
    pub fn is_expired(&self) -> bool {
        Instant::now() >= *self.expires_at.read()
    }

    /// Extends the allocation lifetime (called on every successfully forwarded packet).
    ///
    /// Also called after a successful bind, so an idle allocation survives for `ttl` after its
    /// most recent bind or forward and the second peer must bind before it expires.
    pub fn touch(&self, ttl: Duration) {
        *self.expires_at.write() = Instant::now() + ttl;
    }

    /// Binds `peer` under logical client `device_id`.
    ///
    /// A `device_id` already bound to this session keeps its slot: the slot's peer/source is
    /// updated in place (NAT port drift, or switching between UDP and the TCP fallback), so the
    /// same client never consumes both slots or forwards to itself. A new `device_id` takes the
    /// first free slot; a third distinct `device_id` gets [`RelayError::SessionFull`].
    ///
    /// Re-binding the same `device_id` updates the source seen by [`RelaySession::other_peer`],
    /// so datagrams sent by the counterpart go to the newest address.
    ///
    /// # Errors
    ///
    /// Returns [`RelayError::Protocol`] when `device_id` is empty and
    /// [`RelayError::SessionFull`] when both slots are owned by other devices.
    pub fn bind(&self, device_id: &str, peer: RelayPeer) -> Result<BindOutcome, RelayError> {
        if device_id.is_empty() {
            return Err(RelayError::Protocol(
                "relay BindSession requires a non-empty device_id".to_string(),
            ));
        }
        let mut slots = self.peers.write();

        if let Some(idx) = slots
            .iter()
            .position(|slot| slot.as_ref().is_some_and(|b| b.device_id == device_id))
        {
            // Same logical client: keep the slot and refresh its current transport source.
            if let Some(bound) = slots[idx].as_mut() {
                bound.peer = peer;
            }
            let peer_bound = slots[1 - idx].is_some();
            return Ok(BindOutcome {
                peer_bound,
                slot: idx,
            });
        }

        let idx = match slots.iter().position(|slot| slot.is_none()) {
            Some(idx) => idx,
            None => return Err(RelayError::SessionFull(self.session_id)),
        };
        slots[idx] = Some(BoundPeer {
            device_id: device_id.to_string(),
            peer,
        });
        let peer_bound = slots[1 - idx].is_some();
        Ok(BindOutcome {
            peer_bound,
            slot: idx,
        })
    }

    /// Removes the slot currently holding `source` (used when a TCP connection drops).
    ///
    /// Unlike `bind`, a matching source is cleared rather than kept idempotently; unknown
    /// sources are ignored. Because the slot stores the device's *latest* source, a stale TCP
    /// connection that was already superseded by a UDP rebind or a newer TCP connection cannot
    /// clear the newer binding.
    pub fn unbind(&self, source: &RelaySource) {
        let mut slots = self.peers.write();
        for slot in slots.iter_mut() {
            if slot
                .as_ref()
                .is_some_and(|bound| bound.peer.source() == *source)
            {
                *slot = None;
            }
        }
    }

    /// Returns a clone of the peer paired with `source`, if any.
    ///
    /// Returns `None` when `source` is not bound to any slot or when only `source` itself is
    /// bound (the opposite slot is empty).
    pub fn other_peer(&self, source: &RelaySource) -> Option<RelayPeer> {
        let slots = self.peers.read();
        let my_slot = slots.iter().position(|slot| {
            slot.as_ref()
                .is_some_and(|bound| bound.peer.source() == *source)
        })?;
        slots[1 - my_slot].as_ref().map(|bound| bound.peer.clone())
    }

    /// `true` when both slots are occupied.
    pub fn is_fully_bound(&self) -> bool {
        let slots = self.peers.read();
        slots[0].is_some() && slots[1].is_some()
    }

    /// Successfully enqueued/forwarded datagrams for this allocation.
    ///
    /// Queue-full and closed-channel drops are excluded; see [`ForwardStats`] for the full
    /// breakdown. Read with relaxed ordering; the value is a best-effort snapshot.
    pub fn packets(&self) -> u64 {
        self.stats.packets_enqueued.load(Ordering::Relaxed)
    }

    /// Successfully enqueued/forwarded bytes for this allocation.
    ///
    /// Read with relaxed ordering; the value is a best-effort snapshot.
    pub fn bytes(&self) -> u64 {
        self.stats.bytes_enqueued.load(Ordering::Relaxed)
    }

    /// Best-effort snapshot of this allocation's forwarding counters.
    pub fn forward_stats(&self) -> ForwardStats {
        self.stats.snapshot()
    }
}

/// Owner of all live relay allocations plus the sockets used to forward datagrams.
///
/// Shared between the UDP receive loop, the TCP connection tasks, the signaling server (which
/// calls [`RelayManager::allocate`]) and the reaper. The session map is a concurrent `DashMap`;
/// the UDP socket is shared behind an `Arc`.
pub struct RelayManager {
    // Keyed by signaling `session_id`; values are cheap `Arc` clones.
    sessions: DashMap<u64, Arc<RelaySession>>,
    // Shared UDP socket bound once at startup and used for both receive and forward sends.
    udp: Arc<UdpSocket>,
    // Address (public IP, bound port) advertised in tickets.
    udp_public_addr: SocketAddr,
    // Optional TCP fallback address advertised in tickets; `None` when disabled.
    tcp_public_addr: Option<SocketAddr>,
    // Default allocation lifetime refreshed on bind and forward.
    ttl: Duration,
    // Monotonic TCP connection identifier source, starting at 1.
    next_conn_id: AtomicU64,
    // Cumulative counters across every allocation ever served by this manager. Kept on the
    // manager (not only on allocations) so totals never regress when an allocation is reaped.
    stats: ForwardCounters,
}

impl RelayManager {
    /// Creates a manager around an already-bound UDP socket and the addresses to advertise.
    ///
    /// No I/O is performed here; forwarding uses `udp` directly and the TCP client id space
    /// starts at 1.
    pub fn new(
        udp: UdpSocket,
        udp_public_addr: SocketAddr,
        tcp_public_addr: Option<SocketAddr>,
        ttl: Duration,
    ) -> Self {
        Self {
            sessions: DashMap::new(),
            udp: Arc::new(udp),
            udp_public_addr,
            tcp_public_addr,
            ttl,
            next_conn_id: AtomicU64::new(1),
            stats: ForwardCounters::default(),
        }
    }

    /// Shared UDP socket used by the receive loop and for outbound forwards.
    pub fn udp_socket(&self) -> &Arc<UdpSocket> {
        &self.udp
    }

    /// Address advertised to clients inside [`RelayAllocation`] tickets.
    pub fn public_udp_addr(&self) -> SocketAddr {
        self.udp_public_addr
    }

    /// TCP/443 fallback address advertised to clients (when the fallback listener is enabled).
    pub fn public_tcp_addr(&self) -> Option<SocketAddr> {
        self.tcp_public_addr
    }

    /// Default allocation lifetime applied to new tickets and TTL refreshes.
    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    /// Number of allocations currently stored, including expired ones not yet reaped or touched.
    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    /// Returns the live allocation for `session_id`, if it has not been removed.
    ///
    /// Expiry is not evaluated here; the caller must check [`RelaySession::is_expired`].
    pub fn session(&self, session_id: u64) -> Option<Arc<RelaySession>> {
        self.sessions.get(&session_id).map(|s| Arc::clone(&s))
    }

    /// Cumulative aggregate `(packets, bytes)` successfully enqueued/forwarded across every
    /// allocation this manager has served.
    ///
    /// Queue-full and closed-channel drops are excluded. Counters live on the manager and only
    /// ever increase, so totals do not regress when an allocation expires and is reaped. Read
    /// with relaxed ordering, so the value is a best-effort snapshot.
    pub fn total_forwarded(&self) -> (u64, u64) {
        (
            self.stats.packets_enqueued.load(Ordering::Relaxed),
            self.stats.bytes_enqueued.load(Ordering::Relaxed),
        )
    }

    /// Cumulative forwarding counters across every allocation this manager has served.
    ///
    /// Counters live on the manager and only ever increase, so they do not regress when an
    /// allocation expires and is reaped. See [`ForwardStats`] for the counting points.
    pub fn total_forward_stats(&self) -> ForwardStats {
        self.stats.snapshot()
    }

    fn record_attempt(&self, session: &RelaySession, bytes: u64) {
        session.stats.record_attempt(bytes);
        self.stats.record_attempt(bytes);
    }

    fn record_enqueued(&self, session: &RelaySession, bytes: u64) {
        session.stats.record_enqueued(bytes);
        self.stats.record_enqueued(bytes);
    }

    fn record_written(&self, session: &RelaySession, bytes: u64) {
        session.stats.record_written(bytes);
        self.stats.record_written(bytes);
    }

    fn record_queue_full(&self, session: &RelaySession, bytes: u64) {
        session.stats.record_queue_full(bytes);
        self.stats.record_queue_full(bytes);
    }

    fn record_channel_closed(&self, session: &RelaySession, bytes: u64) {
        session.stats.record_channel_closed(bytes);
        self.stats.record_channel_closed(bytes);
    }

    fn record_send_failed(&self, session: &RelaySession, bytes: u64) {
        session.stats.record_send_failed(bytes);
        self.stats.record_send_failed(bytes);
    }

    /// Accounts the result of one TCP writer write for forwarded traffic.
    ///
    /// Called by the per-connection writer task after [`write_outbound_frame`] finishes (and
    /// directly by tests with a fake queue). `written`/`write_failed` are recorded on the
    /// manager's cumulative totals and on the allocation captured when the frame was enqueued.
    /// A later rebind or read-side cleanup cannot redirect the write to another allocation. If
    /// the originating allocation has been dropped, only the manager totals increase. Raw frames
    /// (decoy responses and pre-framed bind acks) carry no forwarded bytes and are ignored here.
    fn account_tcp_write(&self, frame: &RelayOutbound, outcome: TcpFrameWrite) {
        let session = match frame {
            RelayOutbound::Datagram { origin, .. } => origin.upgrade(),
            RelayOutbound::Raw(_) => None,
        };
        match outcome {
            TcpFrameWrite::Written {
                forwarded_bytes: Some(bytes),
            } => {
                self.stats.record_written(bytes);
                if let Some(session) = session {
                    session.stats.record_written(bytes);
                }
            }
            TcpFrameWrite::Failed {
                forwarded_bytes: Some(bytes),
            }
            | TcpFrameWrite::Oversize {
                forwarded_bytes: bytes,
            } => {
                self.stats.record_write_failed(bytes);
                if let Some(session) = session {
                    session.stats.record_write_failed(bytes);
                }
            }
            TcpFrameWrite::Written {
                forwarded_bytes: None,
            }
            | TcpFrameWrite::Failed {
                forwarded_bytes: None,
            } => {}
        }
    }

    /// Ids of every currently stored allocation, sorted ascending.
    pub fn session_ids(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = self.sessions.iter().map(|entry| *entry.key()).collect();
        ids.sort_unstable();
        ids
    }

    /// Pre-allocates a relay ticket for `session_id` (or replaces an existing one).
    ///
    /// Uses this manager's configured default TTL.
    pub fn allocate(&self, session_id: u64) -> RelayAllocation {
        self.allocate_with_ttl(session_id, self.ttl)
    }

    /// Pre-allocates a relay ticket with an explicit lifetime.
    ///
    /// Generates a random 16-byte auth token and replaces any existing allocation under the same
    /// `session_id` without unbinding its peers first. `expires_in_secs` in the ticket is the
    /// TTL truncated to `u32` seconds.
    pub fn allocate_with_ttl(&self, session_id: u64, ttl: Duration) -> RelayAllocation {
        // Random per-session token; binding peers must present it in `BindSession`.
        let mut auth_token = [0u8; 16];
        rand::rng().fill(&mut auth_token);
        let session = Arc::new(RelaySession::new(session_id, auth_token, ttl));
        self.sessions.insert(session_id, session);

        RelayAllocation {
            session_id,
            relay_udp_addr: self.udp_public_addr,
            relay_tls_addr: self.tcp_public_addr,
            auth_token,
            expires_in_secs: ttl.as_secs().min(u32::MAX as u64) as u32,
        }
    }

    // Allocates the next unique TCP connection id (monotonic, starting at 1).
    fn next_conn_id(&self) -> u64 {
        self.next_conn_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Validates the ticket and binds a UDP peer for `session_id` under `device_id`.
    ///
    /// The peer source is the observed UDP source address `addr`. Rebinding the same
    /// `device_id` from a new address (NAT port drift) updates its slot instead of occupying a
    /// second one.
    ///
    /// # Errors
    ///
    /// Returns an error when the session is unknown, expired, the token is invalid, `device_id`
    /// is empty, or both slots are already taken by other devices.
    pub fn bind_udp(
        &self,
        session_id: u64,
        auth_token: &[u8; 16],
        device_id: &str,
        addr: SocketAddr,
    ) -> Result<BindOutcome, RelayError> {
        self.bind_peer(session_id, auth_token, device_id, RelayPeer::Udp(addr))
    }

    /// Validates the ticket and binds a TCP fallback peer for `session_id` under `device_id`.
    ///
    /// The peer source is `RelaySource::Tcp(conn_id)` and forwarded datagrams are queued to
    /// `tx`. Rebinding the same `device_id` over UDP or a newer TCP connection updates its
    /// existing slot in place.
    ///
    /// # Errors
    ///
    /// Returns an error when the session is unknown, expired, the token is invalid, `device_id`
    /// is empty, or both slots are already taken by other devices.
    pub fn bind_tcp(
        &self,
        session_id: u64,
        auth_token: &[u8; 16],
        device_id: &str,
        conn_id: u64,
        tx: mpsc::Sender<RelayOutbound>,
    ) -> Result<BindOutcome, RelayError> {
        self.bind_peer(
            session_id,
            auth_token,
            device_id,
            RelayPeer::Tcp { conn_id, tx },
        )
    }

    /// Removes `session_id` only when the stored allocation is still the same object.
    ///
    /// An expired task can hold an `Arc` captured before another task removed and re-allocated
    /// the same session ID. Unconditional removal would delete the new session, so removal is
    /// conditioned on pointer identity with `session`.
    fn remove_session_if_current(&self, session_id: u64, session: &Arc<RelaySession>) -> bool {
        match self.sessions.entry(session_id) {
            dashmap::mapref::entry::Entry::Occupied(occupied)
                if Arc::ptr_eq(occupied.get(), session) =>
            {
                occupied.remove();
                true
            }
            _ => false,
        }
    }

    /// Shared bind path: checks expiry and token, then binds the peer and refreshes the TTL.
    ///
    /// Expired allocations are removed eagerly before returning [`RelayError::Expired`].
    fn bind_peer(
        &self,
        session_id: u64,
        auth_token: &[u8; 16],
        device_id: &str,
        peer: RelayPeer,
    ) -> Result<BindOutcome, RelayError> {
        let session = self
            .sessions
            .get(&session_id)
            .map(|s| Arc::clone(&s))
            .ok_or(RelayError::UnknownSession(session_id))?;

        if session.is_expired() {
            self.remove_session_if_current(session_id, &session);
            return Err(RelayError::Expired(session_id));
        }
        if !session.matches_token(auth_token) {
            return Err(RelayError::InvalidToken(session_id));
        }

        let outcome = session.bind(device_id, peer)?;
        session.touch(self.ttl);
        Ok(outcome)
    }

    /// Releases a slot held by `source` (TCP disconnect).
    ///
    /// Unknown sessions are ignored; the allocation itself is left in place until its TTL
    /// expires.
    pub fn unbind_source(&self, session_id: u64, source: &RelaySource) {
        if let Some(session) = self.sessions.get(&session_id).map(|s| Arc::clone(&s)) {
            session.unbind(source);
        }
    }

    /// Forwards one raw datagram to the peer paired with `source` — **without touching a single
    /// byte**, so the end-to-end AEAD tag (which authenticates the outer `WireHeader`) stays valid.
    ///
    /// UDP forwards await the shared socket directly. TCP forwards are queued with `try_send`
    /// and dropped (logged at debug level) when the peer's queue is full or closed, so this call
    /// never blocks on a slow TCP peer. Attempts are recorded before the transport send/queue
    /// operation; only successful enqueues increment the forwarded totals, while queue-full and
    /// closed-channel drops increment their dedicated failure counters (see [`ForwardStats`]).
    /// The allocation TTL is refreshed on every attempt, and the allocation is removed eagerly
    /// if it has already expired.
    ///
    /// # Errors
    ///
    /// Returns [`RelayError::UnknownSession`] or [`RelayError::Expired`] when the allocation is
    /// missing or expired, [`RelayError::NoPeer`] when the opposite slot is empty, and
    /// [`RelayError::Io`] if the UDP send fails (counted as a send failure, not as forwarded).
    pub async fn forward_from(
        &self,
        session_id: u64,
        source: RelaySource,
        datagram: &[u8],
    ) -> Result<(), RelayError> {
        let session = self
            .sessions
            .get(&session_id)
            .map(|s| Arc::clone(&s))
            .ok_or(RelayError::UnknownSession(session_id))?;

        if session.is_expired() {
            self.remove_session_if_current(session_id, &session);
            return Err(RelayError::Expired(session_id));
        }

        let peer = session
            .other_peer(&source)
            .ok_or(RelayError::NoPeer(session_id))?;

        let bytes = datagram.len() as u64;
        match peer {
            RelayPeer::Udp(addr) => {
                self.record_attempt(&session, bytes);
                if let Err(err) = self.udp.send_to(datagram, addr).await {
                    self.record_send_failed(&session, bytes);
                    return Err(err.into());
                }
                // UDP has no queue: a completed send is both the enqueue and the actual write.
                self.record_enqueued(&session, bytes);
                self.record_written(&session, bytes);
            }
            RelayPeer::Tcp { tx, .. } => {
                // Never block the shared UDP hot loop on a slow TCP peer: media datagrams are
                // loss-tolerant (FEC) and a full queue means the TCP peer is already congested.
                self.record_attempt(&session, bytes);
                let frame = RelayOutbound::Datagram {
                    datagram: Bytes::copy_from_slice(datagram),
                    origin: Arc::downgrade(&session),
                };
                match tx.try_send(frame) {
                    Ok(()) => self.record_enqueued(&session, bytes),
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        self.record_queue_full(&session, bytes);
                        debug!(
                            session_id,
                            bytes, "dropping datagram: congested TCP peer queue full"
                        );
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        self.record_channel_closed(&session, bytes);
                        debug!(
                            session_id,
                            bytes, "dropping datagram: TCP peer channel closed"
                        );
                    }
                }
            }
        }

        session.touch(self.ttl);
        Ok(())
    }

    /// Decodes a `RelayEnvelope` bind request and returns the raw `BindAck` datagram to send back.
    ///
    /// `raw` is the complete datagram including the 28-byte `WireHeader`, which the caller is
    /// expected to have validated as `ChannelKind::RelayEnvelope`. Returns `None` when the
    /// envelope is malformed, carries a `BindAck` (ignored), or the bind is rejected; rejections
    /// are logged at warn level and malformed envelopes at debug level.
    pub fn handle_bind_datagram(&self, raw: &[u8], src: SocketAddr) -> Option<Vec<u8>> {
        // Header was already validated by the caller; only the bincode body is decoded here.
        let body = raw.get(WireHeader::LEN..)?;
        let packet = match decode_relay_control(body) {
            Ok(packet) => packet,
            Err(err) => {
                debug!(%src, error = %err, "malformed RelayEnvelope datagram");
                return None;
            }
        };

        match packet {
            RelayControlPacket::BindSession {
                session_id,
                device_id,
                auth_token,
            } => match self.bind_udp(session_id, &auth_token, &device_id, src) {
                Ok(outcome) => {
                    debug!(
                        session_id,
                        %src,
                        %device_id,
                        slot = outcome.slot,
                        peer_bound = outcome.peer_bound,
                        "UDP relay peer bound"
                    );
                    Some(encode_bind_ack(session_id, outcome.peer_bound))
                }
                Err(err) => {
                    warn!(session_id, %src, %device_id, error = %err, "UDP relay bind rejected");
                    None
                }
            },
            RelayControlPacket::BindAck { .. } => None,
        }
    }

    /// Drops every expired allocation; returns how many were removed.
    pub fn reap_expired(&self) -> usize {
        let before = self.sessions.len();
        self.sessions.retain(|_, session| !session.is_expired());
        before.saturating_sub(self.sessions.len())
    }
}

/// Encodes a `RelayEnvelope` datagram carrying a [`RelayControlPacket::BindSession`].
///
/// The envelope is wrapped in a 28-byte `WireHeader` with `ChannelKind::RelayEnvelope`,
/// `FLAG_RELAYED`, and `session_id`; this is the first frame a peer sends on either transport.
pub fn encode_bind_session(session_id: u64, device_id: &str, auth_token: [u8; 16]) -> Vec<u8> {
    let body = encode_relay_control(&RelayControlPacket::BindSession {
        session_id,
        device_id: device_id.to_string(),
        auth_token,
    });
    wrap_relay_envelope(session_id, &body)
}

/// Encodes a `RelayEnvelope` datagram carrying a [`RelayControlPacket::BindAck`].
///
/// `peer_bound` is `true` once both slots are occupied. The framing matches
/// [`encode_bind_session`].
pub fn encode_bind_ack(session_id: u64, peer_bound: bool) -> Vec<u8> {
    let body = encode_relay_control(&RelayControlPacket::BindAck {
        session_id,
        peer_bound,
    });
    wrap_relay_envelope(session_id, &body)
}

/// Wraps a relay-control body in a `RelayEnvelope` `WireHeader` and returns the full datagram.
///
/// `packet_seq` and `timestamp_us` are set to zero: relay control frames are neither sequenced
/// nor timestamped.
fn wrap_relay_envelope(session_id: u64, body: &[u8]) -> Vec<u8> {
    let header = WireHeader::new(
        ChannelKind::RelayEnvelope,
        WireHeader::FLAG_RELAYED,
        session_id,
        0,
        0,
    );
    let mut out = BytesMut::with_capacity(WireHeader::LEN + body.len());
    header.encode(&mut out);
    out.extend_from_slice(body);
    out.to_vec()
}

/// Encodes a [`RelayControlPacket`] straight into a `Vec<u8>` (bincode standard config).
///
/// Uses `bincode` directly instead of [`prismadesk_proto::encode_bincode`] to avoid the
/// intermediate `Bytes` allocation on the relay hot path.
fn encode_relay_control(packet: &RelayControlPacket) -> Vec<u8> {
    bincode::serde::encode_to_vec(packet, bincode::config::standard())
        .expect("RelayControlPacket is always encodable")
}

/// Decodes a [`RelayControlPacket`] from a `RelayEnvelope` body.
fn decode_relay_control(body: &[u8]) -> Result<RelayControlPacket, RelayError> {
    let (packet, _consumed) = bincode::serde::decode_from_slice(body, bincode::config::standard())
        .map_err(|err| RelayError::Protocol(err.to_string()))?;
    Ok(packet)
}

/// Binds a high-throughput UDP socket (8 MB buffers) suitable for relaying 4K media.
///
/// Address reuse and the large send/receive buffers are requested on a best-effort basis; the
/// OS may clamp or reject them (e.g. without elevated privileges) and the errors are ignored.
/// The socket is switched to non-blocking mode before binding so the returned `tokio` socket
/// can be registered with the runtime.
///
/// # Errors
///
/// Returns an error if socket creation, setting non-blocking mode or binding fails.
pub fn bind_high_throughput_udp(bind_addr: SocketAddr) -> std::io::Result<UdpSocket> {
    let domain = if bind_addr.is_ipv6() {
        Domain::IPV6
    } else {
        Domain::IPV4
    };
    let socket = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    // Best-effort socket tuning: failures here are non-fatal.
    let _ = socket.set_reuse_address(true);
    let _ = socket.set_recv_buffer_size(8 * 1024 * 1024);
    let _ = socket.set_send_buffer_size(8 * 1024 * 1024);
    socket.set_nonblocking(true)?;
    socket.bind(&bind_addr.into())?;
    UdpSocket::from_std(socket.into())
}

/// Binds a TCP listener with `SO_REUSEADDR`, non-blocking mode and a listen backlog of 1024.
///
/// The reuse-address option lets a restart rebind a port whose previous sockets are in
/// `TIME_WAIT`.
///
/// # Errors
///
/// Returns an error if socket creation, option setting, binding or listening fails.
pub fn bind_reuse_tcp_listener(addr: SocketAddr) -> std::io::Result<TcpListener> {
    let domain = if addr.is_ipv6() {
        Domain::IPV6
    } else {
        Domain::IPV4
    };
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    TcpListener::from_std(socket.into())
}

/// UDP relay receive loop: demultiplexes bind envelopes and forwards everything else verbatim.
///
/// A single reusable receive buffer of [`MAX_RELAY_DATAGRAM`] bytes serves every datagram.
/// Datagrams without a valid [`WireHeader`] are dropped at debug level. `RelayEnvelope` frames
/// are handled as bind requests (with a `BindAck` sent back to `src`), `StunProbe` frames are
/// ignored, and all media/control channels are forwarded through [`RelayManager::forward_from`]
/// using the observed source address as the peer identity.
///
/// The task returns when the shutdown watch flips to `true` or its sender is dropped.
pub async fn run_udp_relay(manager: Arc<RelayManager>, mut shutdown: watch::Receiver<bool>) {
    let socket = Arc::clone(manager.udp_socket());
    // Reused for every recv_from; no per-datagram allocation in the hot path.
    let mut buf = vec![0u8; MAX_RELAY_DATAGRAM];
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    info!("UDP relay shutting down");
                    return;
                }
            }
            received = socket.recv_from(&mut buf) => {
                let (len, src) = match received {
                    Ok(v) => v,
                    Err(err) => {
                        warn!(error = %err, "UDP relay recv_from failed");
                        continue;
                    }
                };
                let raw = &buf[..len];
                let header = match WireHeader::decode(raw) {
                    Ok(header) => header,
                    Err(err) => {
                        debug!(%src, error = %err, "UDP relay dropping non-PrismaDesk datagram");
                        continue;
                    }
                };

                match header.channel {
                    ChannelKind::RelayEnvelope => {
                        // Bind control frames never carry media; the reply is a BindAck only.
                        if let Some(ack) = manager.handle_bind_datagram(raw, src) {
                            if let Err(err) = socket.send_to(&ack, src).await {
                                warn!(%src, error = %err, "failed to send BindAck");
                            }
                        }
                    }
                    ChannelKind::StunProbe => {
                        // STUN probing belongs to the dedicated STUN ports, not the relay.
                        debug!(%src, "ignoring STUN probe on relay port");
                    }
                    ChannelKind::Handshake
                    | ChannelKind::Control
                    | ChannelKind::VideoShard
                    | ChannelKind::AudioFrame
                    | ChannelKind::CursorFastPath => {
                        if let Err(err) = manager
                            .forward_from(header.session_id, RelaySource::Udp(src), raw)
                            .await
                        {
                            debug!(session_id = header.session_id, %src, error = %err, "UDP relay forward skipped");
                        }
                    }
                }
            }
        }
    }
}

/// TCP disguised-fallback accept loop.
///
/// Each accepted connection is handed to its own `handle_tcp_connection` task. Accept errors
/// are logged and retried after a 50 ms pause to avoid a busy loop on persistent failures. The
/// task returns when the shutdown watch flips to `true` or its sender is dropped.
pub async fn run_tcp_relay(
    listener: TcpListener,
    manager: Arc<RelayManager>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    info!("TCP relay shutting down");
                    return;
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, peer_addr)) => {
                        let manager = Arc::clone(&manager);
                        let connection_shutdown = shutdown.clone();
                        tokio::spawn(async move {
                            handle_tcp_connection(
                                stream,
                                peer_addr,
                                manager,
                                connection_shutdown,
                            )
                            .await;
                        });
                    }
                    Err(err) => {
                        warn!(error = %err, "TCP relay accept failed");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }
}

/// Background reaper freeing expired allocations.
///
/// Reaps every `interval` (clamped to at least 10 ms) using `MissedTickBehavior::Delay` so a
/// paused runtime does not cause catch-up bursts. Logs only when at least one allocation was
/// removed. Returns when the shutdown watch flips to `true` or its sender is dropped.
pub async fn run_reaper(
    manager: Arc<RelayManager>,
    interval: Duration,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut ticker = tokio::time::interval(interval.max(Duration::from_millis(10)));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return;
                }
            }
            _ = ticker.tick() => {
                let removed = manager.reap_expired();
                if removed > 0 {
                    info!(removed, remaining = manager.session_count(), "reaped expired relay allocations");
                }
            }
        }
    }
}

/// Result of reading one framed TCP relay message from the peer.
enum TcpReadOutcome {
    /// A complete length-prefixed datagram of this length was read into the buffer.
    Frame(usize),
    /// Framing was invalid or non-PrismaDesk bytes were sent; answer with the HTTP decoy.
    Decoy,
    /// The peer closed, timed out, or the frame was truncated.
    Closed,
}

/// Reads one `[u16 length][datagram]` frame from `reader` with per-read timeouts.
///
/// Validates the length bounds and wire magic before reading the rest of the frame so active
/// probers get the HTTP decoy promptly instead of consuming a large bogus frame.
async fn read_tcp_frame(
    reader: &mut OwnedReadHalf,
    buf: &mut [u8],
    read_timeout: Duration,
) -> TcpReadOutcome {
    let len = match tokio::time::timeout(read_timeout, reader.read_u16()).await {
        Ok(Ok(len)) => len as usize,
        Ok(Err(_)) | Err(_) => return TcpReadOutcome::Closed,
    };
    if len < WireHeader::LEN || len > MAX_RELAY_DATAGRAM {
        return TcpReadOutcome::Decoy;
    }
    let frame = &mut buf[..len];
    let mut magic = [0u8; 4];
    if tokio::time::timeout(read_timeout, reader.read_exact(&mut magic))
        .await
        .map(|r| r.is_err())
        .unwrap_or(true)
    {
        return TcpReadOutcome::Closed;
    }
    if magic != PRISMA_WIRE_MAGIC.to_be_bytes() {
        return TcpReadOutcome::Decoy;
    }
    frame[..4].copy_from_slice(&magic);
    if tokio::time::timeout(read_timeout, reader.read_exact(&mut frame[4..]))
        .await
        .map(|r| r.is_err())
        .unwrap_or(true)
    {
        return TcpReadOutcome::Closed;
    }
    TcpReadOutcome::Frame(len)
}

/// Writes raw bytes and flushes with `timeout`; returns `false` on error or timeout.
async fn write_raw_with_timeout<W: AsyncWrite + Unpin>(
    writer: &mut W,
    bytes: &[u8],
    timeout: Duration,
) -> bool {
    let write = async {
        writer.write_all(bytes).await?;
        writer.flush().await
    };
    matches!(tokio::time::timeout(timeout, write).await, Ok(Ok(())))
}

/// Writes one length-prefixed datagram and flushes under a single `timeout` budget.
async fn write_framed_with_timeout<W: AsyncWrite + Unpin>(
    writer: &mut W,
    len: u16,
    datagram: &[u8],
    timeout: Duration,
) -> bool {
    let write = async {
        writer.write_all(&len.to_be_bytes()).await?;
        writer.write_all(datagram).await?;
        writer.flush().await
    };
    matches!(tokio::time::timeout(timeout, write).await, Ok(Ok(())))
}

/// Result of writing one [`RelayOutbound`] frame to a TCP writer.
#[derive(Debug, Clone, Copy)]
enum TcpFrameWrite {
    /// Frame was fully written and flushed; `forwarded_bytes` is `Some(len)` for a forwarded
    /// datagram and `None` for raw control/decoy frames.
    Written { forwarded_bytes: Option<u64> },
    /// Frame failed or timed out while writing/flushing.
    Failed { forwarded_bytes: Option<u64> },
    /// A forwarded datagram exceeded the `u16` frame length limit and was skipped defensively.
    Oversize { forwarded_bytes: u64 },
}

/// Writes one outbound frame: raw bytes verbatim, datagrams with their `u16` length prefix.
///
/// Pure I/O without counter updates so tests can drive a fake queue and writer directly; the
/// caller accounts the returned outcome through [`RelayManager::account_tcp_write`].
async fn write_outbound_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &RelayOutbound,
    timeout: Duration,
) -> TcpFrameWrite {
    match frame {
        RelayOutbound::Raw(bytes) => {
            if write_raw_with_timeout(writer, bytes, timeout).await {
                TcpFrameWrite::Written {
                    forwarded_bytes: None,
                }
            } else {
                TcpFrameWrite::Failed {
                    forwarded_bytes: None,
                }
            }
        }
        RelayOutbound::Datagram { datagram, .. } => {
            let forwarded_bytes = datagram.len() as u64;
            match u16::try_from(datagram.len()) {
                Ok(len) => {
                    if write_framed_with_timeout(writer, len, datagram, timeout).await {
                        TcpFrameWrite::Written {
                            forwarded_bytes: Some(forwarded_bytes),
                        }
                    } else {
                        TcpFrameWrite::Failed {
                            forwarded_bytes: Some(forwarded_bytes),
                        }
                    }
                }
                Err(_) => TcpFrameWrite::Oversize { forwarded_bytes },
            }
        }
    }
}

/// Enables OS TCP keepalive on an accepted relay socket.
///
/// Failures are non-fatal because [`TCP_IDLE_TIMEOUT`] and [`TCP_FIRST_FRAME_TIMEOUT`] still bound
/// idle reads and write/flush operations are bounded by [`TCP_WRITE_TIMEOUT`].
fn configure_tcp_keepalive(stream: &TcpStream) -> std::io::Result<()> {
    let keepalive = TcpKeepalive::new()
        .with_time(TCP_KEEPALIVE_TIME)
        .with_interval(TCP_KEEPALIVE_INTERVAL)
        .with_retries(TCP_KEEPALIVE_RETRIES);
    SockRef::from(stream).set_tcp_keepalive(&keepalive)
}

/// Serves one TCP fallback connection: first frame must be a `BindSession`, every later frame is
/// forwarded verbatim to the paired peer.
///
/// Wire framing is `[u16 big-endian length][datagram bytes]`, where the datagram includes the
/// 28-byte `WireHeader`. The first frame has [`TCP_FIRST_FRAME_TIMEOUT`] to arrive and later
/// frames [`TCP_IDLE_TIMEOUT`]. A length outside `WireHeader::LEN..=MAX_RELAY_DATAGRAM` or a
/// bad wire magic triggers the HTTP decoy response ([`TCP_DECOY_RESPONSE`]) and closes the
/// connection. Frames other than `RelayEnvelope` are rejected until a `BindSession` succeeds.
///
/// A dedicated writer task drains the bounded outbound queue and applies the length prefix;
/// [`RelayOutbound::Raw`] frames bypass framing for the decoy. Every write/flush is bounded by
/// [`TCP_WRITE_TIMEOUT`], so a peer that stops reading cannot block the writer forever. The
/// connection task also selects on `shutdown` and on the writer task exiting; on exit the peer is
/// unbound, the channel sender is dropped, and the writer is awaited with
/// [`TCP_WRITER_SHUTDOWN_TIMEOUT`] before being aborted, so cleanup always completes promptly.
async fn handle_tcp_connection(
    stream: TcpStream,
    peer_addr: SocketAddr,
    manager: Arc<RelayManager>,
    mut shutdown: watch::Receiver<bool>,
) {
    // Unique id per TCP connection, used as this peer's `RelaySource::Tcp`.
    let conn_id = manager.next_conn_id();
    let _ = stream.set_nodelay(true);
    if let Err(err) = configure_tcp_keepalive(&stream) {
        debug!(%peer_addr, error = %err, "failed to enable TCP keepalive on relay connection");
    }
    let (mut reader, mut writer) = stream.into_split();
    let (tx, mut rx) = mpsc::channel::<RelayOutbound>(TCP_PEER_QUEUE);
    let (writer_done_tx, mut writer_done_rx) = oneshot::channel::<()>();
    let mut writer_shutdown = shutdown.clone();
    let writer_manager = Arc::clone(&manager);

    let mut writer_task = tokio::spawn(async move {
        loop {
            if *writer_shutdown.borrow() {
                break;
            }
            let frame = tokio::select! {
                changed = writer_shutdown.changed() => {
                    if changed.is_err() || *writer_shutdown.borrow() {
                        break;
                    }
                    continue;
                }
                frame = rx.recv() => match frame {
                    Some(frame) => frame,
                    None => break,
                },
            };
            let outcome = write_outbound_frame(&mut writer, &frame, TCP_WRITE_TIMEOUT).await;
            writer_manager.account_tcp_write(&frame, outcome);
            match outcome {
                TcpFrameWrite::Written { .. } => {}
                // Lengths above `u16::MAX` cannot be framed; skip such frames defensively.
                TcpFrameWrite::Oversize { .. } => continue,
                TcpFrameWrite::Failed { .. } => {
                    debug!(%peer_addr, "TCP relay writer failed or timed out; closing connection");
                    break;
                }
            }
        }
        let _ = writer_done_tx.send(());
    });

    // Session and device this TCP connection is currently bound as. Tracked together so a
    // re-bind with another device or session releases the old slot before taking a new one.
    let mut bound: Option<(u64, String)> = None;
    // Reused for every frame read on this connection.
    let mut buf = vec![0u8; MAX_RELAY_DATAGRAM];
    let mut first_frame = true;

    loop {
        if *shutdown.borrow() {
            debug!(%peer_addr, "TCP relay connection closing on shutdown");
            break;
        }
        let read_timeout = if first_frame {
            TCP_FIRST_FRAME_TIMEOUT
        } else {
            TCP_IDLE_TIMEOUT
        };
        let outcome = tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    debug!(%peer_addr, "TCP relay connection closing on shutdown");
                    break;
                }
                continue;
            }
            _ = &mut writer_done_rx => {
                debug!(%peer_addr, "TCP relay writer exited; closing connection");
                break;
            }
            outcome = read_tcp_frame(&mut reader, &mut buf, read_timeout) => outcome,
        };
        let len = match outcome {
            TcpReadOutcome::Closed => {
                debug!(%peer_addr, "TCP relay connection closed or idle");
                break;
            }
            TcpReadOutcome::Decoy => {
                debug!(%peer_addr, "TCP relay framing violation; serving decoy");
                let _ = tx.try_send(RelayOutbound::Raw(Bytes::from_static(TCP_DECOY_RESPONSE)));
                break;
            }
            TcpReadOutcome::Frame(len) => len,
        };
        first_frame = false;

        let frame = &mut buf[..len];
        let header = match WireHeader::decode(frame) {
            Ok(header) => header,
            Err(_) => break,
        };

        match header.channel {
            ChannelKind::RelayEnvelope => {
                let packet = match decode_relay_control(&frame[WireHeader::LEN..]) {
                    Ok(packet) => packet,
                    Err(err) => {
                        warn!(%peer_addr, error = %err, "malformed TCP relay bind frame");
                        break;
                    }
                };
                match packet {
                    RelayControlPacket::BindSession {
                        session_id,
                        device_id,
                        auth_token,
                    } => {
                        // Re-binding the same TCP connection under another session/device must
                        // release the previous slot first; otherwise the old slot would keep
                        // pointing at this connection's tx.
                        if let Some((prev_session, prev_device)) = &bound {
                            if *prev_session != session_id || prev_device != &device_id {
                                manager.unbind_source(*prev_session, &RelaySource::Tcp(conn_id));
                                bound = None;
                            }
                        }
                        match manager.bind_tcp(
                            session_id,
                            &auth_token,
                            &device_id,
                            conn_id,
                            tx.clone(),
                        ) {
                            Ok(outcome) => {
                                debug!(
                                    session_id,
                                    %peer_addr,
                                    %device_id,
                                    slot = outcome.slot,
                                    peer_bound = outcome.peer_bound,
                                    "TCP relay peer bound"
                                );
                                bound = Some((session_id, device_id));
                                // Pre-frame the BindAck as raw bytes so the writer does not
                                // count it as forwarded (data-plane) traffic in the counters.
                                let ack = encode_bind_ack(session_id, outcome.peer_bound);
                                let mut framed = Vec::with_capacity(2 + ack.len());
                                framed.extend_from_slice(&(ack.len() as u16).to_be_bytes());
                                framed.extend_from_slice(&ack);
                                let _ = tx.try_send(RelayOutbound::Raw(Bytes::from(framed)));
                            }
                            Err(err) => {
                                warn!(session_id, %peer_addr, error = %err, "TCP relay bind rejected");
                                break;
                            }
                        }
                    }
                    // Clients never send BindAck to the server; ignore it like the UDP path.
                    RelayControlPacket::BindAck { .. } => {}
                }
            }
            _ => {
                // Media/control frames are only valid after a successful BindSession.
                let Some((session_id, _)) = &bound else {
                    warn!(%peer_addr, "TCP relay frame before BindSession; closing");
                    break;
                };
                let session_id = *session_id;
                if let Err(err) = manager
                    .forward_from(session_id, RelaySource::Tcp(conn_id), frame)
                    .await
                {
                    debug!(session_id, %peer_addr, error = %err, "TCP relay forward skipped");
                }
            }
        }
    }

    if let Some((session_id, _)) = &bound {
        // Only clears the slot if it still points at this TCP connection; a superseded slot
        // already rebound over UDP or a newer TCP connection is left untouched.
        manager.unbind_source(*session_id, &RelaySource::Tcp(conn_id));
        debug!(session_id, %peer_addr, "TCP relay peer unbound");
    }
    // Dropping the last sender finishes the writer task once shutdown is not already set. Bound
    // the wait so a writer stuck in a timed-out write cannot block cleanup indefinitely; abort it
    // if it does not exit promptly.
    drop(tx);
    if tokio::time::timeout(TCP_WRITER_SHUTDOWN_TIMEOUT, &mut writer_task)
        .await
        .is_err()
    {
        debug!(%peer_addr, "TCP relay writer did not exit in time; aborting");
        writer_task.abort();
        let _ = tokio::time::timeout(TCP_WRITER_SHUTDOWN_TIMEOUT, &mut writer_task).await;
    }
}

/// Binds a high-throughput UDP relay socket on `127.0.0.1` for callers that only need a
/// loopback socket (tests, diagnostics). Port `0` requests an ephemeral port.
///
/// # Errors
///
/// Returns the underlying socket error if binding fails.
pub fn loopback_udp(port: u16) -> std::io::Result<UdpSocket> {
    bind_high_throughput_udp(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tcp_writer_timeout_bounds_a_stalled_peer_write() {
        use std::pin::Pin;
        use std::task::{Context, Poll};

        struct NeverWriter;
        impl AsyncWrite for NeverWriter {
            fn poll_write(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                _buf: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                Poll::Pending
            }
            fn poll_flush(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Pending
            }
            fn poll_shutdown(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        let mut writer = NeverWriter;
        let started = Instant::now();
        assert!(
            !write_raw_with_timeout(&mut writer, b"blocked", Duration::from_millis(20)).await,
            "stalled raw write must time out"
        );
        assert!(
            !write_framed_with_timeout(&mut writer, 3, b"abc", Duration::from_millis(20)).await,
            "stalled framed write must time out"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "write timeouts must fire promptly"
        );
    }

    #[test]
    fn constant_time_token_check() {
        let session = RelaySession::new(1, [9u8; 16], Duration::from_secs(30));
        assert!(session.matches_token(&[9u8; 16]));
        assert!(!session.matches_token(&[8u8; 16]));
        let mut almost = [9u8; 16];
        almost[15] = 10;
        assert!(!session.matches_token(&almost));
    }

    #[test]
    fn bind_ack_roundtrip() {
        let raw = encode_bind_ack(42, true);
        let header = WireHeader::decode(&raw).expect("header");
        assert_eq!(header.channel, ChannelKind::RelayEnvelope);
        assert_eq!(header.session_id, 42);
        match decode_relay_control(&raw[WireHeader::LEN..]).expect("decode") {
            RelayControlPacket::BindAck {
                session_id,
                peer_bound,
            } => {
                assert_eq!(session_id, 42);
                assert!(peer_bound);
            }
            other => panic!("unexpected packet: {other:?}"),
        }
    }

    #[test]
    fn session_slots_are_exclusive() {
        let session = RelaySession::new(7, [1u8; 16], Duration::from_secs(30));
        let (tx, _rx) = mpsc::channel(1);
        let a = session
            .bind(
                "device-a",
                RelayPeer::Udp("127.0.0.1:1000".parse().unwrap()),
            )
            .expect("slot a");
        assert_eq!(a.slot, 0);
        assert!(!a.peer_bound);

        let b = session
            .bind("device-b", RelayPeer::Tcp { conn_id: 5, tx })
            .expect("slot b");
        assert_eq!(b.slot, 1);
        assert!(b.peer_bound);
        assert!(session.is_fully_bound());

        // Idempotent re-bind of the same logical device keeps its slot.
        let again = session
            .bind(
                "device-a",
                RelayPeer::Udp("127.0.0.1:1000".parse().unwrap()),
            )
            .expect("rebind");
        assert_eq!(again.slot, 0);
        assert!(again.peer_bound);

        // A third distinct device_id is rejected while both slots are owned.
        let (tx2, _rx2) = mpsc::channel(1);
        let err = session
            .bind(
                "device-c",
                RelayPeer::Tcp {
                    conn_id: 6,
                    tx: tx2,
                },
            )
            .unwrap_err();
        assert!(matches!(err, RelayError::SessionFull(7)));

        session.unbind(&RelaySource::Tcp(5));
        assert!(!session.is_fully_bound());
    }

    #[test]
    fn same_device_id_rebind_updates_address_and_transport_in_one_slot() {
        let session = RelaySession::new(8, [2u8; 16], Duration::from_secs(30));
        let (tx, _rx) = mpsc::channel(4);

        let first = session
            .bind(
                "device-a",
                RelayPeer::Udp("127.0.0.1:1000".parse().unwrap()),
            )
            .expect("bind a udp");
        assert_eq!(first.slot, 0);
        assert!(!first.peer_bound);

        // Same device_id switching to TCP fallback reuses slot 0 instead of taking slot 1.
        let tcp = session
            .bind("device-a", RelayPeer::Tcp { conn_id: 5, tx })
            .expect("bind a tcp");
        assert_eq!(tcp.slot, 0);
        assert!(!tcp.peer_bound, "other slot must still be free");
        assert!(session.other_peer(&RelaySource::Tcp(5)).is_none());

        // Another device_id can now take the second slot, so the pair is live.
        let b = session
            .bind(
                "device-b",
                RelayPeer::Udp("127.0.0.1:2000".parse().unwrap()),
            )
            .expect("bind b");
        assert_eq!(b.slot, 1);
        assert!(b.peer_bound);
        assert!(session.is_fully_bound());

        // NAT port drift for device-a (TCP -> new UDP address) updates slot 0 in place.
        let drifted = session
            .bind(
                "device-a",
                RelayPeer::Udp("127.0.0.1:3000".parse().unwrap()),
            )
            .expect("rebind a udp drift");
        assert_eq!(drifted.slot, 0);
        assert!(drifted.peer_bound);
        assert_eq!(
            session
                .other_peer(&RelaySource::Udp("127.0.0.1:2000".parse().unwrap()))
                .map(|p| p.source()),
            Some(RelaySource::Udp("127.0.0.1:3000".parse().unwrap())),
            "counterpart forwarding must target the latest address"
        );
        assert_eq!(
            session
                .other_peer(&RelaySource::Udp("127.0.0.1:3000".parse().unwrap()))
                .map(|p| p.source()),
            Some(RelaySource::Udp("127.0.0.1:2000".parse().unwrap()))
        );
        assert!(
            session
                .other_peer(&RelaySource::Udp("127.0.0.1:1000".parse().unwrap()))
                .is_none(),
            "stale source must no longer resolve after drift"
        );
        assert!(
            session.other_peer(&RelaySource::Tcp(5)).is_none(),
            "superseded TCP source must no longer resolve"
        );

        // A late unbind from the superseded TCP connection must not clear the new UDP binding.
        session.unbind(&RelaySource::Tcp(5));
        assert!(session.is_fully_bound());

        // Switching back to TCP (new connection id) again reuses slot 0 and updates forwarding.
        let (tx2, _rx2) = mpsc::channel(4);
        let tcp2 = session
            .bind(
                "device-a",
                RelayPeer::Tcp {
                    conn_id: 6,
                    tx: tx2,
                },
            )
            .expect("rebind a tcp2");
        assert_eq!(tcp2.slot, 0);
        assert!(tcp2.peer_bound);
        assert_eq!(
            session
                .other_peer(&RelaySource::Udp("127.0.0.1:2000".parse().unwrap()))
                .map(|p| p.source()),
            Some(RelaySource::Tcp(6))
        );

        // Empty device_id is rejected by the protocol-level validation.
        let (tx3, _rx3) = mpsc::channel(4);
        let err = session
            .bind(
                "",
                RelayPeer::Tcp {
                    conn_id: 7,
                    tx: tx3,
                },
            )
            .unwrap_err();
        assert!(matches!(err, RelayError::Protocol(_)));

        session.unbind(&RelaySource::Tcp(6));
        assert!(!session.is_fully_bound());
    }

    #[tokio::test]
    async fn expired_allocations_are_reaped() {
        let socket = loopback_udp(0).expect("bind");
        let addr = socket.local_addr().expect("addr");
        let manager = RelayManager::new(socket, addr, None, Duration::from_secs(60));
        let ticket = manager.allocate_with_ttl(1, Duration::from_millis(30));
        assert_eq!(manager.session_count(), 1);
        assert_eq!(ticket.relay_udp_addr, addr);
        assert!(ticket.relay_tls_addr.is_none());

        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(manager.reap_expired(), 1);
        assert_eq!(manager.session_count(), 0);
    }

    #[tokio::test]
    async fn stale_expired_cleanup_does_not_remove_reallocated_session() {
        let socket = loopback_udp(0).expect("bind");
        let addr = socket.local_addr().expect("addr");
        let manager = RelayManager::new(socket, addr, None, Duration::from_secs(60));
        let old_ticket = manager.allocate_with_ttl(77, Duration::from_millis(30));
        let old_session = manager
            .sessions
            .get(&77)
            .map(|entry| Arc::clone(&entry))
            .expect("old session");
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(old_session.is_expired());
        assert_eq!(manager.reap_expired(), 1);
        assert_eq!(manager.session_count(), 0);

        // Recreate a new session with the same ID while the stale task still holds the old Arc.
        let new_ticket = manager.allocate_with_ttl(77, Duration::from_secs(60));
        let new_session = manager
            .sessions
            .get(&77)
            .map(|entry| Arc::clone(&entry))
            .expect("new session");
        assert!(!Arc::ptr_eq(&old_session, &new_session));
        assert_ne!(new_ticket.auth_token, old_ticket.auth_token);

        // Stale cleanup must not delete the replacement session.
        assert!(!manager.remove_session_if_current(77, &old_session));
        assert_eq!(manager.session_count(), 1);
        let stored = manager
            .sessions
            .get(&77)
            .map(|entry| Arc::clone(&entry))
            .expect("replacement session must survive");
        assert!(Arc::ptr_eq(&stored, &new_session));
        assert!(stored.matches_token(&new_ticket.auth_token));

        // Cleanup with the current Arc removes the session.
        assert!(manager.remove_session_if_current(77, &new_session));
        assert_eq!(manager.session_count(), 0);
    }

    #[tokio::test]
    async fn cumulative_forwarded_totals_survive_session_reaping() {
        let socket = loopback_udp(0).expect("bind");
        let addr = socket.local_addr().expect("addr");
        // Short default TTL: bind/forward touch the allocation with the manager TTL.
        let manager = RelayManager::new(socket, addr, None, Duration::from_millis(30));
        let ticket = manager.allocate_with_ttl(9, Duration::from_millis(30));

        let peer_a = UdpSocket::bind("127.0.0.1:0").await.expect("bind a");
        let peer_b = UdpSocket::bind("127.0.0.1:0").await.expect("bind b");
        let addr_a = peer_a.local_addr().expect("addr a");
        let addr_b = peer_b.local_addr().expect("addr b");
        manager
            .bind_udp(9, &ticket.auth_token, "peer-a", addr_a)
            .expect("bind a");
        manager
            .bind_udp(9, &ticket.auth_token, "peer-b", addr_b)
            .expect("bind b");

        let datagram = b"relayed-payload";
        manager
            .forward_from(9, RelaySource::Udp(addr_a), datagram)
            .await
            .expect("forward");
        assert_eq!(manager.total_forwarded(), (1, datagram.len() as u64));

        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(manager.reap_expired(), 1);
        assert_eq!(manager.session_count(), 0);
        assert_eq!(
            manager.total_forwarded(),
            (1, datagram.len() as u64),
            "daemon-lifetime totals must not shrink when an allocation is reaped"
        );
        let stats = manager.total_forward_stats();
        let len = datagram.len() as u64;
        assert_eq!((stats.packets_attempted, stats.bytes_attempted), (1, len));
        assert_eq!((stats.packets_enqueued, stats.bytes_enqueued), (1, len));
        assert_eq!((stats.packets_written, stats.bytes_written), (1, len));
        assert_eq!(
            (
                stats.packets_dropped_queue_full,
                stats.bytes_dropped_queue_full
            ),
            (0, 0)
        );
        assert_eq!(
            (
                stats.packets_dropped_channel_closed,
                stats.bytes_dropped_channel_closed
            ),
            (0, 0)
        );
        assert_eq!((stats.packets_send_failed, stats.bytes_send_failed), (0, 0));
    }

    struct RecordingWriter(Vec<u8>);

    impl AsyncWrite for RecordingWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            self.0.extend_from_slice(buf);
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    struct FailingWriter;

    impl AsyncWrite for FailingWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "simulated write failure",
            )))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn tcp_relay_accounts_enqueue_full_closed_and_write_outcomes() {
        let socket = loopback_udp(0).expect("bind");
        let addr = socket.local_addr().expect("addr");
        let manager = RelayManager::new(socket, addr, None, Duration::from_secs(60));
        let session_id = 10;
        let ticket = manager.allocate(session_id);
        let sender = "127.0.0.1:41000".parse().unwrap();
        let (tx, mut rx) = mpsc::channel::<RelayOutbound>(1);
        manager
            .bind_udp(session_id, &ticket.auth_token, "udp-sender", sender)
            .expect("bind udp");
        manager
            .bind_tcp(session_id, &ticket.auth_token, "tcp-sink", 1, tx)
            .expect("bind tcp");
        let session = manager.session(session_id).expect("session");

        // Normal: try_send succeeds, then the writer writes and flushes the queued frame.
        manager
            .forward_from(session_id, RelaySource::Udp(sender), b"one")
            .await
            .expect("forward one");
        let frame = rx.try_recv().expect("queued frame");
        let mut writer = RecordingWriter(Vec::new());
        let outcome = write_outbound_frame(&mut writer, &frame, Duration::from_secs(1)).await;
        assert!(matches!(
            &outcome,
            TcpFrameWrite::Written {
                forwarded_bytes: Some(3)
            }
        ));
        manager.account_tcp_write(&frame, outcome);
        assert_eq!(writer.0, [0, 3, b'o', b'n', b'e']);
        let stats = session.forward_stats();
        assert_eq!((stats.packets_attempted, stats.bytes_attempted), (1, 3));
        assert_eq!((stats.packets_enqueued, stats.bytes_enqueued), (1, 3));
        assert_eq!((stats.packets_written, stats.bytes_written), (1, 3));
        assert_eq!(stats.packets_dropped_queue_full, 0);
        assert_eq!(stats.packets_dropped_channel_closed, 0);
        assert_eq!(stats.packets_write_failed, 0);
        assert_eq!(stats.packets_send_failed, 0);

        // Write failure: a queued frame that fails while writing is not counted as written.
        manager
            .forward_from(session_id, RelaySource::Udp(sender), b"two")
            .await
            .expect("forward two");
        let frame = rx.try_recv().expect("queued frame two");
        let mut failing = FailingWriter;
        let outcome = write_outbound_frame(&mut failing, &frame, Duration::from_secs(1)).await;
        assert!(matches!(
            &outcome,
            TcpFrameWrite::Failed {
                forwarded_bytes: Some(3)
            }
        ));
        manager.account_tcp_write(&frame, outcome);

        // Capacity 1: one more frame fills the queue, the next one is dropped as full.
        manager
            .forward_from(session_id, RelaySource::Udp(sender), b"full")
            .await
            .expect("forward fill");
        manager
            .forward_from(session_id, RelaySource::Udp(sender), b"drop")
            .await
            .expect("forward full");

        // Closed: dropping the receiver makes the next try_send fail as closed.
        drop(rx);
        manager
            .forward_from(session_id, RelaySource::Udp(sender), b"gone")
            .await
            .expect("forward closed");

        let stats = session.forward_stats();
        // Attempts and bytes are conserved across all enqueue outcomes.
        assert_eq!(stats.packets_attempted, 5);
        assert_eq!(stats.packets_enqueued, 3);
        assert_eq!(stats.packets_dropped_queue_full, 1);
        assert_eq!(stats.packets_dropped_channel_closed, 1);
        assert_eq!(stats.packets_send_failed, 0);
        assert_eq!(
            stats.packets_attempted,
            stats.packets_enqueued
                + stats.packets_dropped_queue_full
                + stats.packets_dropped_channel_closed
                + stats.packets_send_failed
        );
        assert_eq!(stats.bytes_attempted, 18);
        assert_eq!(stats.bytes_enqueued, 10);
        assert_eq!(stats.bytes_dropped_queue_full, 4);
        assert_eq!(stats.bytes_dropped_channel_closed, 4);
        assert_eq!(stats.bytes_send_failed, 0);
        assert_eq!(
            stats.bytes_attempted,
            stats.bytes_enqueued
                + stats.bytes_dropped_queue_full
                + stats.bytes_dropped_channel_closed
                + stats.bytes_send_failed
        );
        assert_eq!((stats.packets_written, stats.bytes_written), (1, 3));
        assert_eq!(
            (stats.packets_write_failed, stats.bytes_write_failed),
            (1, 3)
        );
        assert_eq!(
            stats.packets_enqueued,
            stats.packets_written + stats.packets_write_failed + 1,
            "one enqueued frame remains queued in the closed channel"
        );
        assert_eq!(
            stats.bytes_enqueued,
            stats.bytes_written + stats.bytes_write_failed + 4
        );

        // Session accessors report successfully enqueued traffic, never drops or attempts.
        assert_eq!(session.packets(), 3);
        assert_eq!(session.bytes(), 10);

        // Manager cumulative totals match the single allocation's enqueued counters.
        assert_eq!(manager.total_forwarded(), (3, 10));
        assert_eq!(manager.total_forward_stats(), stats);
    }

    #[tokio::test]
    async fn tcp_write_after_rebind_belongs_to_enqueued_session() {
        let socket = loopback_udp(0).expect("bind");
        let addr = socket.local_addr().expect("addr");
        let manager = RelayManager::new(socket, addr, None, Duration::from_secs(60));
        let original_id = 20;
        let rebound_id = 21;
        let original = manager.allocate(original_id);
        let rebound = manager.allocate(rebound_id);
        let original_sender = "127.0.0.1:43000".parse().unwrap();
        let rebound_sender = "127.0.0.1:43001".parse().unwrap();
        let (tx, mut rx) = mpsc::channel::<RelayOutbound>(1);
        manager
            .bind_udp(
                original_id,
                &original.auth_token,
                "udp-sender",
                original_sender,
            )
            .expect("bind original udp");
        manager
            .bind_tcp(original_id, &original.auth_token, "tcp-sink", 7, tx.clone())
            .expect("bind original tcp");
        manager
            .bind_udp(
                rebound_id,
                &rebound.auth_token,
                "udp-sender",
                rebound_sender,
            )
            .expect("bind rebound udp");
        let original_session = manager.session(original_id).expect("original session");
        let rebound_session = manager.session(rebound_id).expect("rebound session");

        manager
            .forward_from(original_id, RelaySource::Udp(original_sender), b"old")
            .await
            .expect("queue original datagram");
        let original_frame = rx.try_recv().expect("original queued frame");

        // The connection takes a new binding before its writer drains the old queue item.
        manager.unbind_source(original_id, &RelaySource::Tcp(7));
        manager
            .bind_tcp(rebound_id, &rebound.auth_token, "tcp-sink", 7, tx)
            .expect("rebind tcp to another session");
        let mut writer = RecordingWriter(Vec::new());
        let outcome =
            write_outbound_frame(&mut writer, &original_frame, Duration::from_secs(1)).await;
        manager.account_tcp_write(&original_frame, outcome);

        let original_stats = original_session.forward_stats();
        assert_eq!(
            (
                original_stats.packets_attempted,
                original_stats.bytes_attempted
            ),
            (1, 3)
        );
        assert_eq!(
            (
                original_stats.packets_enqueued,
                original_stats.bytes_enqueued
            ),
            (1, 3)
        );
        assert_eq!(
            (original_stats.packets_written, original_stats.bytes_written),
            (1, 3)
        );
        assert_eq!(
            original_stats.packets_attempted,
            original_stats.packets_enqueued
                + original_stats.packets_dropped_queue_full
                + original_stats.packets_dropped_channel_closed
                + original_stats.packets_send_failed
        );
        assert_eq!(
            original_stats.bytes_attempted,
            original_stats.bytes_enqueued
                + original_stats.bytes_dropped_queue_full
                + original_stats.bytes_dropped_channel_closed
                + original_stats.bytes_send_failed
        );
        assert_eq!(
            rebound_session.forward_stats(),
            ForwardStats::default(),
            "a late write must not be charged to the connection's new binding"
        );

        // The new binding remains usable and accounts only its own traffic.
        manager
            .forward_from(rebound_id, RelaySource::Udp(rebound_sender), b"new")
            .await
            .expect("forward through rebound session");
        let rebound_frame = rx.try_recv().expect("rebound queued frame");
        let outcome =
            write_outbound_frame(&mut writer, &rebound_frame, Duration::from_secs(1)).await;
        manager.account_tcp_write(&rebound_frame, outcome);
        let rebound_stats = rebound_session.forward_stats();
        assert_eq!(
            (
                rebound_stats.packets_attempted,
                rebound_stats.bytes_attempted
            ),
            (1, 3)
        );
        assert_eq!(
            (rebound_stats.packets_enqueued, rebound_stats.bytes_enqueued),
            (1, 3)
        );
        assert_eq!(
            (rebound_stats.packets_written, rebound_stats.bytes_written),
            (1, 3)
        );
        assert_eq!(original_session.forward_stats(), original_stats);
        assert_eq!(manager.total_forwarded(), (2, 6));
        let totals = manager.total_forward_stats();
        assert_eq!((totals.packets_written, totals.bytes_written), (2, 6));
        assert_eq!(totals.packets_attempted, totals.packets_enqueued);
        assert_eq!(totals.bytes_attempted, totals.bytes_enqueued);
    }

    #[tokio::test]
    async fn tcp_write_after_read_cleanup_preserves_origin_and_cumulative_totals() {
        let socket = loopback_udp(0).expect("bind");
        let addr = socket.local_addr().expect("addr");
        let manager = RelayManager::new(socket, addr, None, Duration::from_millis(40));
        let session_id = 30;
        let ticket = manager.allocate(session_id);
        let sender = "127.0.0.1:44000".parse().unwrap();
        let (tx, mut rx) = mpsc::channel::<RelayOutbound>(1);
        manager
            .bind_udp(session_id, &ticket.auth_token, "udp-sender", sender)
            .expect("bind udp");
        manager
            .bind_tcp(session_id, &ticket.auth_token, "tcp-sink", 9, tx)
            .expect("bind tcp");
        let original_session = manager.session(session_id).expect("original session");
        manager
            .forward_from(session_id, RelaySource::Udp(sender), b"queued")
            .await
            .expect("queue datagram");
        let frame = rx.try_recv().expect("queued frame");

        // Model read-side teardown, then reap the allocation before the writer completes.
        manager.unbind_source(session_id, &RelaySource::Tcp(9));
        assert!(!original_session.is_fully_bound());
        let before_reap = manager.total_forward_stats();
        tokio::time::sleep(Duration::from_millis(90)).await;
        assert_eq!(manager.reap_expired(), 1);
        assert!(manager.session(session_id).is_none());
        assert_eq!(manager.total_forward_stats(), before_reap);

        // Reusing the numeric id must not capture the old frame's write outcome.
        let replacement = manager.allocate(session_id);
        let replacement_session = manager.session(session_id).expect("replacement session");
        assert_ne!(replacement.auth_token, ticket.auth_token);
        let mut writer = RecordingWriter(Vec::new());
        let outcome = write_outbound_frame(&mut writer, &frame, Duration::from_secs(1)).await;
        manager.account_tcp_write(&frame, outcome);

        let original_stats = original_session.forward_stats();
        assert_eq!(
            (
                original_stats.packets_attempted,
                original_stats.bytes_attempted
            ),
            (1, 6)
        );
        assert_eq!(
            (
                original_stats.packets_enqueued,
                original_stats.bytes_enqueued
            ),
            (1, 6)
        );
        assert_eq!(
            (original_stats.packets_written, original_stats.bytes_written),
            (1, 6)
        );
        assert_eq!(
            original_stats.packets_attempted,
            original_stats.packets_enqueued
                + original_stats.packets_dropped_queue_full
                + original_stats.packets_dropped_channel_closed
                + original_stats.packets_send_failed
        );
        assert_eq!(
            original_stats.bytes_attempted,
            original_stats.bytes_enqueued
                + original_stats.bytes_dropped_queue_full
                + original_stats.bytes_dropped_channel_closed
                + original_stats.bytes_send_failed
        );
        assert_eq!(replacement_session.forward_stats(), ForwardStats::default());
        let after_write = manager.total_forward_stats();
        assert_eq!(
            after_write,
            ForwardStats {
                packets_written: before_reap.packets_written + 1,
                bytes_written: before_reap.bytes_written + 6,
                ..before_reap
            }
        );

        // A bystander allocation still forwards normally after the late write.
        let healthy_id = 31;
        let healthy = manager.allocate(healthy_id);
        let peer_a = UdpSocket::bind("127.0.0.1:0").await.expect("bind peer a");
        let peer_b = UdpSocket::bind("127.0.0.1:0").await.expect("bind peer b");
        let addr_a = peer_a.local_addr().expect("addr a");
        let addr_b = peer_b.local_addr().expect("addr b");
        manager
            .bind_udp(healthy_id, &healthy.auth_token, "peer-a", addr_a)
            .expect("bind healthy a");
        manager
            .bind_udp(healthy_id, &healthy.auth_token, "peer-b", addr_b)
            .expect("bind healthy b");
        manager
            .forward_from(healthy_id, RelaySource::Udp(addr_a), b"ok")
            .await
            .expect("forward healthy datagram");
        let mut buf = [0u8; 16];
        let (len, _) = tokio::time::timeout(Duration::from_secs(2), peer_b.recv_from(&mut buf))
            .await
            .expect("healthy datagram within timeout")
            .expect("receive healthy datagram");
        assert_eq!(&buf[..len], b"ok");
        assert_eq!(original_session.forward_stats(), original_stats);
        assert_eq!(replacement_session.forward_stats(), ForwardStats::default());
        let healthy_stats = manager
            .session(healthy_id)
            .expect("healthy session")
            .forward_stats();
        assert_eq!(
            (
                healthy_stats.packets_attempted,
                healthy_stats.bytes_attempted
            ),
            (1, 2)
        );
        assert_eq!(
            (healthy_stats.packets_enqueued, healthy_stats.bytes_enqueued),
            (1, 2)
        );
        assert_eq!(
            (healthy_stats.packets_written, healthy_stats.bytes_written),
            (1, 2)
        );
        let final_totals = manager.total_forward_stats();
        assert_eq!(
            final_totals.packets_attempted,
            final_totals.packets_enqueued
        );
        assert_eq!(final_totals.bytes_attempted, final_totals.bytes_enqueued);
        assert_eq!(
            final_totals.packets_attempted,
            after_write.packets_attempted + 1
        );
        assert_eq!(
            final_totals.bytes_attempted,
            after_write.bytes_attempted + 2
        );
        assert_eq!(
            final_totals.packets_written,
            after_write.packets_written + 1
        );
        assert_eq!(final_totals.bytes_written, after_write.bytes_written + 2);
    }

    #[tokio::test]
    async fn congested_session_does_not_block_other_sessions_and_reaping_keeps_totals() {
        let socket = loopback_udp(0).expect("bind");
        let addr = socket.local_addr().expect("addr");
        let manager = RelayManager::new(socket, addr, None, Duration::from_millis(40));
        let congested_id = 11;
        let congested = manager.allocate_with_ttl(congested_id, Duration::from_millis(40));
        let sender = "127.0.0.1:42000".parse().unwrap();
        let (tx, mut rx) = mpsc::channel::<RelayOutbound>(1);
        manager
            .bind_udp(congested_id, &congested.auth_token, "udp-sender", sender)
            .expect("bind udp");
        manager
            .bind_tcp(congested_id, &congested.auth_token, "tcp-sink", 2, tx)
            .expect("bind tcp");
        manager
            .forward_from(congested_id, RelaySource::Udp(sender), b"keep")
            .await
            .expect("forward keep");
        manager
            .forward_from(congested_id, RelaySource::Udp(sender), b"drop")
            .await
            .expect("forward drop");
        let congested_session = manager.session(congested_id).expect("congested session");
        assert_eq!(congested_session.forward_stats().packets_enqueued, 1);
        assert_eq!(
            congested_session.forward_stats().packets_dropped_queue_full,
            1
        );
        assert_eq!(manager.total_forwarded(), (1, 4));

        // A healthy session sharing the same manager keeps forwarding over UDP.
        let healthy_id = 12;
        let healthy = manager.allocate(healthy_id);
        let peer_a = UdpSocket::bind("127.0.0.1:0").await.expect("bind peer a");
        let peer_b = UdpSocket::bind("127.0.0.1:0").await.expect("bind peer b");
        let addr_a = peer_a.local_addr().expect("addr a");
        let addr_b = peer_b.local_addr().expect("addr b");
        manager
            .bind_udp(healthy_id, &healthy.auth_token, "peer-a", addr_a)
            .expect("bind a");
        manager
            .bind_udp(healthy_id, &healthy.auth_token, "peer-b", addr_b)
            .expect("bind b");
        let payload = b"healthy-path";
        manager
            .forward_from(healthy_id, RelaySource::Udp(addr_a), payload)
            .await
            .expect("healthy forward");
        let mut buf = [0u8; 64];
        let (len, _) = tokio::time::timeout(Duration::from_secs(2), peer_b.recv_from(&mut buf))
            .await
            .expect("healthy datagram within timeout")
            .expect("recv healthy datagram");
        assert_eq!(&buf[..len], payload);
        let healthy_session = manager.session(healthy_id).expect("healthy session");
        let healthy_stats = healthy_session.forward_stats();
        assert_eq!(healthy_stats.packets_enqueued, 1);
        assert_eq!(healthy_stats.packets_written, 1);
        let expected_bytes = 4 + payload.len() as u64;
        assert_eq!(manager.total_forwarded(), (2, expected_bytes));

        // Reaping allocations must not regress cumulative counters; a TCP write completing
        // after the allocation was reaped still counts on the manager totals.
        tokio::time::sleep(Duration::from_millis(90)).await;
        assert_eq!(manager.reap_expired(), 2);
        assert_eq!(manager.session_count(), 0);
        let before = manager.total_forward_stats();
        assert_eq!(
            (before.packets_enqueued, before.bytes_enqueued),
            (2, expected_bytes)
        );
        assert_eq!(before.packets_dropped_queue_full, 1);
        // Drop the last strong reference so this late write exercises the manager-only bucket.
        drop(congested_session);
        let late_frame = rx.try_recv().expect("late queued frame");
        manager.account_tcp_write(
            &late_frame,
            TcpFrameWrite::Written {
                forwarded_bytes: Some(4),
            },
        );
        let after = manager.total_forward_stats();
        assert_eq!(after.packets_written, before.packets_written + 1);
        assert_eq!(after.bytes_written, before.bytes_written + 4);
        assert_eq!(after.packets_attempted, before.packets_attempted);
        assert_eq!(after.packets_enqueued, before.packets_enqueued);
    }
}
