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
//! * Each allocation has two peer slots. Rebinding the same peer source is idempotent, a third
//!   distinct peer gets [`RelayError::SessionFull`], and UDP and TCP peers may be paired freely.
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
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use dashmap::DashMap;
use parking_lot::RwLock;
use rand::RngExt;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{mpsc, watch};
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
    Datagram(Bytes),
    /// Raw bytes written without any framing (used for the HTTP decoy response).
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

/// Result of a successful [`RelaySession::bind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BindOutcome {
    /// `true` when the *other* slot was already occupied (i.e. the session is now live).
    pub peer_bound: bool,
    /// Slot index this peer was placed in (`0` = A, `1` = B).
    pub slot: usize,
}

/// One relay allocation: a `session_id` + `auth_token` pair with up to two bound peers.
///
/// Slot access is serialized by a `parking_lot::RwLock`; forwarding counters are relaxed
/// atomics because they are diagnostics/billing hints rather than linearizable state.
pub struct RelaySession {
    /// Session identifier shared with peers via the signaling ticket.
    pub session_id: u64,
    // Secret ticket token; compared in constant time by `matches_token`.
    auth_token: [u8; 16],
    // Two peer slots; slot 0 is A and slot 1 is B. A slot is freed on TCP disconnect.
    peers: RwLock<[Option<RelayPeer>; 2]>,
    /// Instant the allocation was created.
    pub created_at: Instant,
    // Refreshable expiry deadline, updated on bind and on every forwarded datagram.
    expires_at: RwLock<Instant>,
    /// Forwarded datagrams observed by this allocation.
    pub packets_forwarded: AtomicU64,
    /// Forwarded payload bytes observed by this allocation.
    pub bytes_forwarded: AtomicU64,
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
            packets_forwarded: AtomicU64::new(0),
            bytes_forwarded: AtomicU64::new(0),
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

    /// Binds `peer` into the first free slot. Re-binding an already bound peer is idempotent.
    ///
    /// Peers are matched by [`RelayPeer::source`]. Re-binding an existing source returns its
    /// current slot and reports whether the other slot is occupied. If both slots hold other
    /// sources, returns [`RelayError::SessionFull`].
    ///
    /// # Errors
    ///
    /// Returns [`RelayError::SessionFull`] when no free slot exists for a new source.
    pub fn bind(&self, peer: RelayPeer) -> Result<BindOutcome, RelayError> {
        let source = peer.source();
        let mut slots = self.peers.write();

        if let Some(idx) = slots
            .iter()
            .position(|slot| slot.as_ref().is_some_and(|p| p.source() == source))
        {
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
        slots[idx] = Some(peer);
        let peer_bound = slots[1 - idx].is_some();
        Ok(BindOutcome { peer_bound, slot: idx })
    }

    /// Removes the slot occupied by `source` (used when a TCP connection drops).
    ///
    /// Unlike `bind`, a matching source is cleared rather than kept idempotently; unknown
    /// sources are ignored.
    pub fn unbind(&self, source: &RelaySource) {
        let mut slots = self.peers.write();
        for slot in slots.iter_mut() {
            if slot.as_ref().is_some_and(|p| p.source() == *source) {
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
        let my_slot = slots
            .iter()
            .position(|slot| slot.as_ref().is_some_and(|p| p.source() == *source))?;
        slots[1 - my_slot].clone()
    }

    /// `true` when both slots are occupied.
    pub fn is_fully_bound(&self) -> bool {
        let slots = self.peers.read();
        slots[0].is_some() && slots[1].is_some()
    }

    /// Total forwarded datagrams (diagnostics / billing).
    ///
    /// Read with relaxed ordering; the value is a best-effort snapshot.
    pub fn packets(&self) -> u64 {
        self.packets_forwarded.load(Ordering::Relaxed)
    }

    /// Total forwarded bytes (diagnostics / billing).
    ///
    /// Read with relaxed ordering; the value is a best-effort snapshot.
    pub fn bytes(&self) -> u64 {
        self.bytes_forwarded.load(Ordering::Relaxed)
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

    /// Aggregate `(packets, bytes)` forwarded across every allocation currently stored.
    ///
    /// Sums relaxed counters, so the result is a best-effort snapshot and decreases once
    /// expired allocations are reaped.
    pub fn total_forwarded(&self) -> (u64, u64) {
        self.sessions
            .iter()
            .fold((0u64, 0u64), |(p, b), entry| {
                (p + entry.value().packets(), b + entry.value().bytes())
            })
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

    /// Validates the ticket and binds a UDP peer for `session_id`.
    ///
    /// The peer source is the observed UDP source address `addr`.
    ///
    /// # Errors
    ///
    /// Returns an error when the session is unknown, expired, the token is invalid, or both
    /// slots are already taken by other peers.
    pub fn bind_udp(
        &self,
        session_id: u64,
        auth_token: &[u8; 16],
        addr: SocketAddr,
    ) -> Result<BindOutcome, RelayError> {
        self.bind_peer(session_id, auth_token, RelayPeer::Udp(addr))
    }

    /// Validates the ticket and binds a TCP fallback peer for `session_id`.
    ///
    /// The peer source is `RelaySource::Tcp(conn_id)` and forwarded datagrams are queued to
    /// `tx`.
    ///
    /// # Errors
    ///
    /// Returns an error when the session is unknown, expired, the token is invalid, or both
    /// slots are already taken by other peers.
    pub fn bind_tcp(
        &self,
        session_id: u64,
        auth_token: &[u8; 16],
        conn_id: u64,
        tx: mpsc::Sender<RelayOutbound>,
    ) -> Result<BindOutcome, RelayError> {
        self.bind_peer(session_id, auth_token, RelayPeer::Tcp { conn_id, tx })
    }

    /// Shared bind path: checks expiry and token, then binds the peer and refreshes the TTL.
    ///
    /// Expired allocations are removed eagerly before returning [`RelayError::Expired`].
    fn bind_peer(
        &self,
        session_id: u64,
        auth_token: &[u8; 16],
        peer: RelayPeer,
    ) -> Result<BindOutcome, RelayError> {
        let session = self
            .sessions
            .get(&session_id)
            .map(|s| Arc::clone(&s))
            .ok_or(RelayError::UnknownSession(session_id))?;

        if session.is_expired() {
            self.sessions.remove(&session_id);
            return Err(RelayError::Expired(session_id));
        }
        if !session.matches_token(auth_token) {
            return Err(RelayError::InvalidToken(session_id));
        }

        let outcome = session.bind(peer)?;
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
    /// and dropped (logged at debug level) when the peer's queue is full, so this call never
    /// blocks on a slow TCP peer. The session's counters and TTL are updated in both cases, and
    /// the allocation is removed eagerly if it has already expired.
    ///
    /// # Errors
    ///
    /// Returns [`RelayError::UnknownSession`] or [`RelayError::Expired`] when the allocation is
    /// missing or expired, [`RelayError::NoPeer`] when the opposite slot is empty, and
    /// [`RelayError::Io`] if the UDP send fails.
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
            self.sessions.remove(&session_id);
            return Err(RelayError::Expired(session_id));
        }

        let peer = session
            .other_peer(&source)
            .ok_or(RelayError::NoPeer(session_id))?;

        match peer {
            RelayPeer::Udp(addr) => {
                self.udp.send_to(datagram, addr).await?;
            }
            RelayPeer::Tcp { tx, .. } => {
                // Never block the shared UDP hot loop on a slow TCP peer: media datagrams are
                // loss-tolerant (FEC) and a full queue means the TCP peer is already congested.
                let frame = RelayOutbound::Datagram(Bytes::copy_from_slice(datagram));
                if let Err(err) = tx.try_send(frame) {
                    debug!(session_id, error = %err, "dropping datagram for congested TCP peer");
                }
            }
        }

        session.packets_forwarded.fetch_add(1, Ordering::Relaxed);
        session
            .bytes_forwarded
            .fetch_add(datagram.len() as u64, Ordering::Relaxed);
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
            } => match self.bind_udp(session_id, &auth_token, src) {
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
                        tokio::spawn(async move {
                            handle_tcp_connection(stream, peer_addr, manager).await;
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
/// [`RelayOutbound::Raw`] frames bypass framing for the decoy. On exit, the peer is unbound
/// from its session and the channel sender is dropped so the writer task can finish.
async fn handle_tcp_connection(
    stream: TcpStream,
    peer_addr: SocketAddr,
    manager: Arc<RelayManager>,
) {
    // Unique id per TCP connection, used as this peer's `RelaySource::Tcp`.
    let conn_id = manager.next_conn_id();
    let (mut reader, mut writer) = stream.into_split();
    let (tx, mut rx) = mpsc::channel::<RelayOutbound>(TCP_PEER_QUEUE);

    let writer_task = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            let datagram = match frame {
                RelayOutbound::Datagram(bytes) => bytes,
                RelayOutbound::Raw(bytes) => {
                    if writer.write_all(&bytes).await.is_err() {
                        break;
                    }
                    let _ = writer.flush().await;
                    continue;
                }
            };
            // Lengths above `u16::MAX` cannot be framed; skip such frames defensively.
            let len = match u16::try_from(datagram.len()) {
                Ok(len) => len,
                Err(_) => continue,
            };
            if writer.write_all(&len.to_be_bytes()).await.is_err() {
                break;
            }
            if writer.write_all(&datagram).await.is_err() {
                break;
            }
        }
    });

    let mut bound_session: Option<u64> = None;
    // Reused for every frame read on this connection.
    let mut buf = vec![0u8; MAX_RELAY_DATAGRAM];
    let mut first_frame = true;

    loop {
        let read_timeout = if first_frame {
            TCP_FIRST_FRAME_TIMEOUT
        } else {
            TCP_IDLE_TIMEOUT
        };
        let len = match tokio::time::timeout(read_timeout, reader.read_u16()).await {
            Ok(Ok(len)) => len as usize,
            Ok(Err(_)) => break,
            Err(_) => {
                debug!(%peer_addr, "TCP relay connection idle timeout");
                break;
            }
        };
        first_frame = false;

        if len < WireHeader::LEN || len > MAX_RELAY_DATAGRAM {
            debug!(%peer_addr, len, "TCP relay framing violation; serving decoy");
            let _ = tx.try_send(RelayOutbound::Raw(Bytes::from_static(TCP_DECOY_RESPONSE)));
            break;
        }

        let frame = &mut buf[..len];

        // Validate the wire magic before committing to the full frame read: an active prober
        // announcing a bogus length must be answered with the HTTP decoy immediately.
        let mut magic = [0u8; 4];
        if tokio::time::timeout(read_timeout, reader.read_exact(&mut magic))
            .await
            .map(|r| r.is_err())
            .unwrap_or(true)
        {
            break;
        }
        if magic != PRISMA_WIRE_MAGIC.to_be_bytes() {
            debug!(%peer_addr, "TCP relay received non-PrismaDesk bytes; serving decoy");
            let _ = tx.try_send(RelayOutbound::Raw(Bytes::from_static(TCP_DECOY_RESPONSE)));
            break;
        }
        frame[..4].copy_from_slice(&magic);

        if tokio::time::timeout(read_timeout, reader.read_exact(&mut frame[4..]))
            .await
            .map(|r| r.is_err())
            .unwrap_or(true)
        {
            break;
        }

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
                    } => match manager.bind_tcp(session_id, &auth_token, conn_id, tx.clone()) {
                        Ok(outcome) => {
                            debug!(
                                session_id,
                                %peer_addr,
                                %device_id,
                                slot = outcome.slot,
                                peer_bound = outcome.peer_bound,
                                "TCP relay peer bound"
                            );
                            bound_session = Some(session_id);
                            let ack = RelayOutbound::Datagram(Bytes::from(encode_bind_ack(
                                session_id,
                                outcome.peer_bound,
                            )));
                            let _ = tx.try_send(ack);
                        }
                        Err(err) => {
                            warn!(session_id, %peer_addr, error = %err, "TCP relay bind rejected");
                            break;
                        }
                    },
                    // Clients never send BindAck to the server; ignore it like the UDP path.
                    RelayControlPacket::BindAck { .. } => {}
                }
            }
            _ => {
                // Media/control frames are only valid after a successful BindSession.
                let Some(session_id) = bound_session else {
                    warn!(%peer_addr, "TCP relay frame before BindSession; closing");
                    break;
                };
                if let Err(err) = manager
                    .forward_from(session_id, RelaySource::Tcp(conn_id), frame)
                    .await
                {
                    debug!(session_id, %peer_addr, error = %err, "TCP relay forward skipped");
                }
            }
        }
    }

    if let Some(session_id) = bound_session {
        manager.unbind_source(session_id, &RelaySource::Tcp(conn_id));
        debug!(session_id, %peer_addr, "TCP relay peer unbound");
    }
    // Dropping the last sender finishes the writer task; await it so the socket halves close
    // deterministically.
    drop(tx);
    let _ = writer_task.await;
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
            .bind(RelayPeer::Udp("127.0.0.1:1000".parse().unwrap()))
            .expect("slot a");
        assert_eq!(a.slot, 0);
        assert!(!a.peer_bound);

        let b = session
            .bind(RelayPeer::Tcp { conn_id: 5, tx })
            .expect("slot b");
        assert_eq!(b.slot, 1);
        assert!(b.peer_bound);
        assert!(session.is_fully_bound());

        // Idempotent re-bind
        let again = session
            .bind(RelayPeer::Udp("127.0.0.1:1000".parse().unwrap()))
            .expect("rebind");
        assert_eq!(again.slot, 0);
        assert!(again.peer_bound);

        let (tx2, _rx2) = mpsc::channel(1);
        let err = session
            .bind(RelayPeer::Tcp { conn_id: 6, tx: tx2 })
            .unwrap_err();
        assert!(matches!(err, RelayError::SessionFull(7)));

        session.unbind(&RelaySource::Tcp(5));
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
}
