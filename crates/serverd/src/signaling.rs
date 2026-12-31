//! Signaling & rendezvous coordinator (TCP, default `:21116`).
//!
//! Responsibilities:
//!
//! * Device registry — online `WindowsHost` / `ControllerClient` / `LanWakeBuddy` peers with an
//!   async push channel, last heartbeat, X25519 public key, NAT type, endpoint candidates and MAC
//!   addresses; last-seen metadata is retained for offline devices.
//! * **Simultaneous hole-punch coordination** — a `ConnectRequest` makes the server push
//!   `PunchCoordinate` to *both* peers at the same instant (plus an optional pre-allocated relay
//!   ticket) so their UDP punch bursts cross the NATs within the same millisecond.
//! * **Cold-boot wake orchestration** — dispatches `BuddyExecuteWol` and `BuddyExecuteWebhook`
//!   to an always-on LAN `prismadesk-wake-buddy`, blasts WAN-direct WoL itself, and relays
//!   `WakeProgressReport`s back to the waiting client (emitting `HostServiceOnline` automatically
//!   once the host registers). Webhook credentials (`bearer_token`) ride only in the forwarded
//!   `BuddyExecuteWebhook` frame over the signaling connection and are never persisted or logged;
//!   serverd owns no HTTP client and never performs webhook requests itself.
//!
//! # Connection and security model
//!
//! Each accepted TCP connection is framed as length-prefixed bincode `SignalingMessage`s using
//! the helpers in `prismadesk_net::signaling_framing`. The connection starts with no device
//! identity; a successful `Register` binds it to one `device_id`, and later messages must name
//! that registered ID. A device ID is pinned to its X25519 identity key both while online and
//! while its in-memory offline record is retained (30 days by default). The registry tracks at
//! most 4096 distinct device identities (online plus offline pins) by default and fails closed
//! for new unknown device IDs at capacity rather than evicting unexpired pins, so a different
//! key cannot take over a device ID that recently disconnected or churn disposable IDs to
//! displace an existing pin.
//!
//! Accepted sockets enable OS TCP keepalive, and every frame read is bounded by the configured
//! signaling idle timeout. Connections demoted by the heartbeat reaper or replaced by a
//! re-registration receive an explicit close signal, so half-open sockets, tasks and FDs are
//! reclaimed instead of leaking forever.
//!
//! When a cluster key is configured, every inbound frame must be encrypted with the key (derived
//! into a ChaCha20-Poly1305 key by the framing layer); cleartext frames close the connection.
//! Outbound frames are encrypted once an encrypted inbound frame has been observed, and are
//! otherwise sent in cleartext (only possible on unkeyed deployments).
//!
//! Pin release is a separate, encrypted challenge/response exchange on an unregistered
//! loopback connection. It is disabled on open clusters. The per-connection challenge prevents
//! replay of a captured command against a subsequent binding.
//!
//! Server-originated messages (`RegisterAck`, `HeartbeatAck`, `PunchCoordinate`,
//! `PeerOffline`, `BuddyExecuteWol`, `BuddyExecuteWebhook`) are rejected if a client sends them.
//! The server never sees
//! media: payload confidentiality is provided end-to-end by the peers' session encryption; the
//! server only exchanges public keys, candidates and relay tickets.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dashmap::DashMap;
use parking_lot::Mutex;
use rand::RngExt;
use socket2::{SockRef, TcpKeepalive};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, warn};

use prismadesk_net::{
    NetError, format_mac_address, read_maybe_encrypted_signaling_frame_with_flag,
    send_wol_magic_packet, write_encrypted_signaling_frame, write_signaling_frame,
};
use prismadesk_proto::{
    DeviceRole, EndpointCandidate, NatType, RelayAllocation, SignalingMessage, WakeMethod,
    WakeStage,
};

use crate::relay::RelayManager;

/// Per-connection outbound push queue depth (signaling frames, not media).
const PUSH_QUEUE_DEPTH: usize = 512;

/// Maximum time the coordinator waits for a peer's push queue to accept a frame.
const PUSH_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum lifetime of a pending cold-boot wake entry before automatic TTL cleanup.
///
/// Applied by [`PeerRegistry::add_pending_wake`] and the heartbeat reaper's call to
/// [`PeerRegistry::prune_stale`].
pub const PENDING_WAKE_TTL: Duration = Duration::from_secs(120);

/// Hard cap on active pending cold-boot wake entries kept in memory.
const MAX_PENDING_WAKES: usize = 4096;

/// Default idle/read timeout applied to every signaling connection frame read.
///
/// Clients send `Heartbeat` every 15–20 s, so 90 s tolerates several missed beats while
/// ensuring a powered-off or network-dropped peer cannot leave its connection task and FD
/// blocked in `read` forever. Overridable through `ServerConfig::signaling_idle_timeout`.
pub const DEFAULT_SIGNALING_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

/// Maximum time one outbound signaling frame write may block before the writer task closes the
/// connection (bounds cleanup when a half-open peer stops reading).
const SIGNALING_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Idle time before the kernel starts TCP keepalive probes on a signaling socket.
const SIGNALING_KEEPALIVE_TIME: Duration = Duration::from_secs(30);

/// Interval between TCP keepalive probes on a signaling socket.
const SIGNALING_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);

/// Failed TCP keepalive probes tolerated before the kernel drops a signaling socket.
const SIGNALING_KEEPALIVE_RETRIES: u32 = 3;

/// Default in-memory retention for offline device metadata and pinned identity keys.
///
/// `serverd` has no on-disk device database, so offline metadata and key pins live only in
/// memory for this TTL (30 days). Expired pins are pruned and a device may register again with
/// a new key; restarting the daemon also clears all pins. Unexpired pins are never evicted by
/// capacity pressure. Extend or shorten via `ServerConfig::offline_record_ttl`.
pub const OFFLINE_RECORD_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Default maximum number of device identities (online registrations plus offline pinned
/// records) retained in memory.
///
/// Before admitting a new unknown device ID the registry prunes expired offline records; if
/// the table is still at capacity, new unknown registrations are rejected fail-closed instead
/// of evicting unexpired identity pins, bounding memory use under device-ID churn. Existing
/// devices can still reconnect and send heartbeats. Configurable via
/// `ServerConfig::offline_table_capacity`; 0 disables offline retention and pinning.
pub const OFFLINE_TABLE_CAPACITY: usize = 4096;

/// Compares two byte strings without short-circuiting on the first mismatch.
///
/// A length mismatch sets `len_diff`, and bytes missing from `actual` are compared against a
/// `0xFF` sentinel so the loop always runs over the whole of `expected`. `black_box` keeps the
/// compiler from folding the accumulators into a branchy comparison. Used for cluster-key and
/// identity-key checks where timing side channels would matter.
#[inline]
fn constant_time_bytes_eq(expected: &[u8], actual: &[u8]) -> bool {
    let len_diff = expected.len() ^ actual.len();
    let mut byte_diff = 0u8;
    for i in 0..expected.len() {
        let rhs = actual.get(i).copied().unwrap_or(0xFF);
        byte_diff |= expected[i] ^ rhs;
    }
    // Only the combined result is tested, after both accumulators have been read.
    (std::hint::black_box(len_diff) | (std::hint::black_box(byte_diff) as usize)) == 0
}

/// Errors produced while handling a signaling connection.
#[derive(Debug, thiserror::Error)]
pub enum SignalingError {
    /// A message that requires registration arrived before a successful `Register`; the payload
    /// names the offending message kind.
    #[error("device must send Register before {0}")]
    NotRegistered(&'static str),
    /// Underlying socket read/write or DNS failure.
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    /// Signaling framing, decoding or WoL packet error from `prismadesk_net`.
    #[error("net error: {0}")]
    Net(#[from] NetError),
    /// Malformed message, mismatched device ID, forbidden target or server-only message.
    #[error("protocol error: {0}")]
    Protocol(String),
}

/// A connected, registered device.
pub struct RegisteredPeer {
    /// Unique signaling connection identifier that owns this registration.
    ///
    /// Used by [`PeerRegistry::unregister`] so that a stale connection cannot remove a newer
    /// registration for the same `device_id`.
    pub conn_id: u64,
    /// Stable device identifier chosen by the client and used as the registry key.
    pub device_id: String,
    /// Human-readable device name shown to operators.
    pub device_name: String,
    /// Device role controlling which messages and targeting rules apply.
    pub role: DeviceRole,
    /// Long-term X25519 public key used to defend the device ID against impersonation.
    pub public_key_x25519: [u8; 32],
    /// TCP source address observed by the server for this signaling connection.
    pub observed_addr: SocketAddr,
    /// NAT type last reported by the device (in `Register`, `Heartbeat` or `ConnectRequest`).
    pub nat_type: NatType,
    /// Candidate endpoints advertised by the device for hole punching.
    pub candidates: Vec<EndpointCandidate>,
    /// MAC addresses of the host's NICs, used to pick LAN wake targets; normally empty for
    /// devices that are not hosts.
    pub host_mac_addrs: Vec<[u8; 6]>,
    /// Monotonic instant of the last heartbeat or registry refresh, used for staleness pruning.
    pub last_heartbeat: Instant,
    /// Wall-clock millisecond timestamp matching `last_heartbeat`, shared with peers.
    pub last_heartbeat_unix_ms: u64,
    /// Bounded per-connection outbound frame queue consumed by the writer task.
    pub tx: mpsc::Sender<SignalingMessage>,
}

impl RegisteredPeer {
    /// Cheap clone of the immutable fields needed to build a `PunchCoordinate`.
    pub fn snapshot(&self) -> PeerSnapshot {
        PeerSnapshot {
            device_id: self.device_id.clone(),
            device_name: self.device_name.clone(),
            role: self.role,
            public_key_x25519: self.public_key_x25519,
            nat_type: self.nat_type,
            candidates: self.candidates.clone(),
            host_mac_addrs: self.host_mac_addrs.clone(),
            observed_addr: self.observed_addr,
            last_heartbeat_unix_ms: self.last_heartbeat_unix_ms,
        }
    }
}

/// Immutable view of a registered peer.
///
/// Cloned out of the registry so a `ConnectRequest` can push coordinates without holding a
/// `DashMap` guard across an await point.
#[derive(Debug, Clone)]
pub struct PeerSnapshot {
    /// Device identifier of the target.
    pub device_id: String,
    /// Human-readable device name.
    pub device_name: String,
    /// Device role; [`DeviceRole::ControllerClient`] targets are rejected.
    pub role: DeviceRole,
    /// Long-term X25519 public key handed to the connecting peer.
    pub public_key_x25519: [u8; 32],
    /// NAT type reported by the target.
    pub nat_type: NatType,
    /// Candidate endpoints reported by the target.
    pub candidates: Vec<EndpointCandidate>,
    /// Host NIC MAC addresses, used by wake orchestration.
    pub host_mac_addrs: Vec<[u8; 6]>,
    /// Last observed TCP source address of the target's signaling connection.
    pub observed_addr: SocketAddr,
    /// Wall-clock millisecond timestamp of the last heartbeat or refresh.
    pub last_heartbeat_unix_ms: u64,
}

/// Last-seen metadata retained for a device that is currently offline.
///
/// Created by [`PeerRegistry::unregister`] and removed when the device registers again or when
/// it expires past the configured offline TTL (unexpired records are never evicted at capacity).
/// The stored last-seen time answers `PeerOffline`; the remaining fields are exposed through
/// [`PeerRegistry::offline_record`]. The recorded X25519 public key pins the `device_id` while
/// the record is retained so a different key cannot take over the ID.
#[derive(Debug, Clone)]
pub struct OfflineRecord {
    /// Device identifier.
    pub device_id: String,
    /// Human-readable device name.
    pub device_name: String,
    /// Device role.
    pub role: DeviceRole,
    /// Long-term X25519 public key last registered by this device; pinned while retained.
    pub public_key_x25519: [u8; 32],
    /// Last known NAT type.
    pub nat_type: NatType,
    /// Last known candidate endpoints.
    pub candidates: Vec<EndpointCandidate>,
    /// Last known host NIC MAC addresses.
    pub host_mac_addrs: Vec<[u8; 6]>,
    /// Wall-clock seconds since the Unix epoch when the device disconnected.
    pub last_seen_unix_secs: u64,
    /// Monotonic instant when the device went offline, used for offline TTL and eviction.
    pub retired_at: Instant,
}

/// A cold-boot wake request awaiting progress reports.
///
/// Removed when a terminal stage (`HostServiceOnline` or `Failed`) is reported, when the target
/// host registers, or after [`PENDING_WAKE_TTL`].
#[derive(Debug, Clone)]
pub struct PendingWake {
    /// Random (odd) request identifier correlating progress reports.
    pub request_id: u64,
    /// Device ID of the client that issued `WakeHostRequest`.
    pub requester_id: String,
    /// Device ID of the host being woken.
    pub target_device_id: String,
    /// Instant the request was recorded, used for TTL pruning.
    pub created_at: Instant,
}

/// Central device registry shared by every signaling connection.
///
/// Device identity state lives in one `DashMap` keyed by `device_id`: each [`DeviceSlot`] is
/// either online (`online: Some(..)`) or offline with its retained metadata and identity pin
/// (`offline: Some(..)`). Every transition (register, unregister, prune/expiry) runs under a
/// short synchronous transition lock and updates one slot in place, so removing an online
/// binding and writing its offline pin record is atomic for a given device ID. No async lock or
/// map guard is held across an await; the only await is [`PeerRegistry::push`], which clones
/// the sender first.
pub struct PeerRegistry {
    // Unified per-device state keyed by device_id. Invariant: each slot has exactly one of
    // `online` or `offline` populated.
    devices: DashMap<String, DeviceSlot>,
    // Serializes registry transitions so identity-pin checks, the online-to-offline conversion
    // and the shared capacity bound are atomic across shards. Held only for brief synchronous
    // critical sections; no guard is held across an await.
    state_lock: Mutex<()>,
    // Wake requests tracking progress reports, keyed by request_id.
    pending_wakes: DashMap<u64, PendingWake>,
    // Per-connection close signals, keyed by conn_id. Signalling (or removing) the oneshot wakes
    // the connection task so it closes its socket instead of leaking a half-open task/FD.
    connections: DashMap<u64, oneshot::Sender<()>>,
    // Optional deployment access key; `None` disables both Register gating and frame encryption.
    cluster_key: Option<String>,
    // Monotonic connection identifier source, starting at 1.
    next_conn_id: AtomicU64,
    // Per-frame read idle timeout applied to signaling connections.
    signaling_idle_timeout: Duration,
    // In-memory retention for offline records (including pinned identity keys).
    offline_ttl: Duration,
    // Maximum number of offline records kept in memory.
    offline_capacity: usize,
}

/// Unified per-device registry slot: either an active connection or its offline pinned record.
struct DeviceSlot {
    online: Option<RegisteredPeer>,
    offline: Option<OfflineRecord>,
}

impl DeviceSlot {
    /// `true` when this slot is an offline record whose retention TTL has elapsed.
    fn is_expired_offline(&self, ttl: Duration) -> bool {
        self.online.is_none()
            && self
                .offline
                .as_ref()
                .is_some_and(|record| record.retired_at.elapsed() > ttl)
    }
}

impl PeerRegistry {
    /// Creates an empty registry, optionally enforcing `cluster_key` on registration.
    ///
    /// Uses [`DEFAULT_SIGNALING_IDLE_TIMEOUT`], [`OFFLINE_RECORD_TTL`] and
    /// [`OFFLINE_TABLE_CAPACITY`]; use [`PeerRegistry::with_policy`] to override them.
    pub fn new(cluster_key: Option<String>) -> Self {
        Self::with_policy(
            cluster_key,
            DEFAULT_SIGNALING_IDLE_TIMEOUT,
            OFFLINE_RECORD_TTL,
            OFFLINE_TABLE_CAPACITY,
        )
    }

    /// Creates an empty registry with explicit timeout and offline-table policy.
    ///
    /// `signaling_idle_timeout` bounds each signaling frame read (clamped to at least 10 ms).
    /// Offline records (metadata plus the pinned X25519 public key) are retained for
    /// `offline_ttl`. While `offline_capacity` is non-zero, at most `offline_capacity` distinct
    /// device identities may be tracked (online registrations plus offline pinned records); new
    /// unknown device IDs beyond that bound are rejected fail-closed and unexpired pins are
    /// never evicted. `offline_capacity == 0` disables offline retention and pinning.
    pub fn with_policy(
        cluster_key: Option<String>,
        signaling_idle_timeout: Duration,
        offline_ttl: Duration,
        offline_capacity: usize,
    ) -> Self {
        Self {
            devices: DashMap::new(),
            state_lock: Mutex::new(()),
            pending_wakes: DashMap::new(),
            connections: DashMap::new(),
            cluster_key,
            next_conn_id: AtomicU64::new(1),
            signaling_idle_timeout: signaling_idle_timeout.max(Duration::from_millis(10)),
            offline_ttl,
            offline_capacity,
        }
    }

    /// Per-frame read idle timeout applied to signaling connections.
    pub fn signaling_idle_timeout(&self) -> Duration {
        self.signaling_idle_timeout
    }

    /// Number of offline device records currently retained (after pruning expired entries).
    pub fn offline_record_count(&self) -> usize {
        let _guard = self.state_lock.lock();
        let _ = self.prune_expired_offline_locked();
        self.devices
            .iter()
            .filter(|entry| entry.value().offline.is_some())
            .count()
    }

    /// Removes offline records older than the configured offline TTL; returns how many were
    /// removed. Called by [`PeerRegistry::prune_stale`] and before admitting new registrations.
    /// Unexpired pin records are never evicted by capacity pressure.
    pub fn prune_expired_offline(&self) -> usize {
        let _guard = self.state_lock.lock();
        self.prune_expired_offline_locked()
    }

    // Prunes expired offline slots. Caller must hold `state_lock`.
    fn prune_expired_offline_locked(&self) -> usize {
        let ttl = self.offline_ttl;
        let before = self
            .devices
            .iter()
            .filter(|entry| entry.value().offline.is_some())
            .count();
        self.devices.retain(|_, slot| !slot.is_expired_offline(ttl));
        let after = self
            .devices
            .iter()
            .filter(|entry| entry.value().offline.is_some())
            .count();
        before.saturating_sub(after)
    }

    // Registers a per-connection close signal before the task enters its read loop.
    fn attach_connection(&self, conn_id: u64, closer: oneshot::Sender<()>) {
        self.connections.insert(conn_id, closer);
    }

    // Removes a connection's close signal when the task exits normally.
    fn detach_connection(&self, conn_id: u64) {
        self.connections.remove(&conn_id);
    }

    // Signals the connection task owning `conn_id` to close its socket and exit; used when the
    // peer is demoted by prune_stale or replaced by another connection's registration.
    fn close_connection(&self, conn_id: u64) {
        if let Some((_, closer)) = self.connections.remove(&conn_id) {
            let _ = closer.send(());
        }
    }

    /// Returns the configured cluster key, if signaling is keyed.
    ///
    /// Callers use this to decide whether to reject cleartext frames and to encrypt outbound
    /// frames; the key itself is only passed to the framing helpers.
    pub fn cluster_key(&self) -> Option<&str> {
        self.cluster_key.as_deref()
    }

    /// `true` when no cluster key is configured, or when `provided` matches it in constant time.
    ///
    /// A configured key requires the caller to supply a matching value; an empty or missing
    /// value is rejected and comparison uses `constant_time_bytes_eq`.
    pub fn verify_cluster_key(&self, provided: Option<&str>) -> bool {
        match (&self.cluster_key, provided) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(expected), Some(actual)) => {
                constant_time_bytes_eq(expected.as_bytes(), actual.as_bytes())
            }
        }
    }

    /// Allocates the next unique signaling connection identifier (monotonic, starting at 1).
    pub fn next_conn_id(&self) -> u64 {
        self.next_conn_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Atomically registers an online peer while pinning `device_id` to its X25519 identity key.
    ///
    /// A different `public_key_x25519` is rejected both while the device is online and while an
    /// unexpired offline record pins the device ID to the previously registered key (retained in
    /// memory for the registry's offline TTL, 30 days by default). The same key may reconnect,
    /// replacing the old registration; when the previous registration belonged to another TCP
    /// connection that connection is signalled to close. Offline records that expired past the
    /// TTL no longer pin the device ID.
    ///
    /// Registration and disconnection transitions run under a short synchronous transition lock
    /// and update one device slot in place, so `unregister` is atomic with respect to a competing
    /// `try_register` for the same ID: there is no window where a different key can slip in
    /// between the online binding being removed and the offline pin record being written.
    ///
    /// While `offline_table_capacity` is non-zero, online registrations and offline pin records
    /// share that capacity bound. Expired offline records are pruned before a new device ID is
    /// admitted; if the registry is still full, registration of a new unknown `device_id` fails
    /// closed instead of evicting an unexpired pin. Known device IDs (same key while online, or
    /// reconnecting to its own offline pin) are always allowed. Capacity 0 disables offline
    /// retention and pinning.
    ///
    /// # Errors
    ///
    /// Returns a static reason string when a different identity key owns or pinned the device ID,
    /// or when the registry is at capacity for a new unknown device ID.
    ///
    /// Validation is intentionally unchanged for explicit rotation/recovery: releasing a pin for
    /// a lost, corrupted or rotated identity requires an operator call to
    /// [`PeerRegistry::release_device_pin`] first.
    pub fn try_register(&self, peer: RegisteredPeer) -> Result<(), &'static str> {
        let device_id = peer.device_id.clone();
        let new_conn_id = peer.conn_id;
        let mut stale_conn: Option<u64> = None;
        {
            let _guard = self.state_lock.lock();
            let _ = self.prune_expired_offline_locked();
            // Compute capacity before taking the entry guard so `DashMap::len` never acquires a
            // shard lock nested under the same entry lock.
            let at_capacity =
                self.offline_capacity > 0 && self.devices.len() >= self.offline_capacity;
            match self.devices.entry(device_id.clone()) {
                dashmap::mapref::entry::Entry::Occupied(mut occ) => {
                    let slot = occ.get();
                    if let Some(existing) = slot.online.as_ref() {
                        let same_identity = constant_time_bytes_eq(
                            &existing.public_key_x25519,
                            &peer.public_key_x25519,
                        );
                        if !same_identity {
                            return Err("device_id already registered by another identity key");
                        }
                        if existing.conn_id != new_conn_id {
                            stale_conn = Some(existing.conn_id);
                        }
                        info!(
                            device_id = %peer.device_id,
                            device_name = %peer.device_name,
                            role = ?peer.role,
                            observed = %peer.observed_addr,
                            candidates = peer.candidates.len(),
                            "device re-registered (replaced previous connection)"
                        );
                    } else if let Some(record) = slot.offline.as_ref() {
                        if record.retired_at.elapsed() <= self.offline_ttl
                            && !constant_time_bytes_eq(
                                &record.public_key_x25519,
                                &peer.public_key_x25519,
                            )
                        {
                            warn!(
                                device_id = %peer.device_id,
                                observed = %peer.observed_addr,
                                "rejected Register: device_id is pinned to a different identity key"
                            );
                            return Err("device_id already registered by another identity key");
                        }
                        info!(
                            device_id = %peer.device_id,
                            device_name = %peer.device_name,
                            role = ?peer.role,
                            observed = %peer.observed_addr,
                            candidates = peer.candidates.len(),
                            "device registered"
                        );
                    } else {
                        info!(
                            device_id = %peer.device_id,
                            device_name = %peer.device_name,
                            role = ?peer.role,
                            observed = %peer.observed_addr,
                            candidates = peer.candidates.len(),
                            "device registered"
                        );
                    }
                    occ.insert(DeviceSlot {
                        online: Some(peer),
                        offline: None,
                    });
                }
                dashmap::mapref::entry::Entry::Vacant(vac) => {
                    if at_capacity {
                        warn!(
                            device_id = %peer.device_id,
                            observed = %peer.observed_addr,
                            capacity = self.offline_capacity,
                            "rejected Register: device registry is at capacity"
                        );
                        return Err("server device registry is at capacity");
                    }
                    info!(
                        device_id = %peer.device_id,
                        device_name = %peer.device_name,
                        role = ?peer.role,
                        observed = %peer.observed_addr,
                        candidates = peer.candidates.len(),
                        "device registered"
                    );
                    vac.insert(DeviceSlot {
                        online: Some(peer),
                        offline: None,
                    });
                }
            }
        }
        if let Some(old_conn_id) = stale_conn {
            self.close_connection(old_conn_id);
        }
        Ok(())
    }

    /// Inserts (or replaces) an online peer without identity-key checking.
    ///
    /// Unlike [`PeerRegistry::try_register`], this performs no identity-key check and overwrites
    /// any existing registration for `peer.device_id`. It still honors the shared capacity bound
    /// for a new unknown device ID (logging and returning without inserting when full), clears
    /// any offline record for the device, and signals a replaced connection to close.
    pub fn register(&self, peer: RegisteredPeer) {
        let device_id = peer.device_id.clone();
        let new_conn_id = peer.conn_id;
        let mut stale_conn: Option<u64> = None;
        {
            let _guard = self.state_lock.lock();
            let _ = self.prune_expired_offline_locked();
            let at_capacity =
                self.offline_capacity > 0 && self.devices.len() >= self.offline_capacity;
            match self.devices.entry(device_id) {
                dashmap::mapref::entry::Entry::Occupied(mut occ) => {
                    if let Some(previous) = occ.get().online.as_ref() {
                        if previous.conn_id != new_conn_id {
                            stale_conn = Some(previous.conn_id);
                        }
                    }
                    info!(
                        device_id = %peer.device_id,
                        device_name = %peer.device_name,
                        role = ?peer.role,
                        observed = %peer.observed_addr,
                        candidates = peer.candidates.len(),
                        "device registered"
                    );
                    occ.insert(DeviceSlot {
                        online: Some(peer),
                        offline: None,
                    });
                }
                dashmap::mapref::entry::Entry::Vacant(vac) => {
                    if at_capacity {
                        warn!(
                            device_id = %peer.device_id,
                            observed = %peer.observed_addr,
                            capacity = self.offline_capacity,
                            "rejected Register: device registry is at capacity"
                        );
                        return;
                    }
                    info!(
                        device_id = %peer.device_id,
                        device_name = %peer.device_name,
                        role = ?peer.role,
                        observed = %peer.observed_addr,
                        candidates = peer.candidates.len(),
                        "device registered"
                    );
                    vac.insert(DeviceSlot {
                        online: Some(peer),
                        offline: None,
                    });
                }
            }
        }
        if let Some(old_conn_id) = stale_conn {
            self.close_connection(old_conn_id);
        }
    }

    /// Removes a peer if (and only if) it is still owned by `conn_id`, remembering its metadata.
    ///
    /// The ownership check, removal from the online slot and transition into the offline pinned
    /// record happen atomically under the registry transition lock and the same device entry, so
    /// a concurrent registration for the same `device_id` can never observe a gap between the
    /// online binding disappearing and the offline pin being written. A stale connection's cleanup
    /// can never delete a newer registration that replaced it.
    ///
    /// When `offline_capacity` is non-zero the peer's metadata and X25519 public key move into
    /// the offline slot in place with the current wall-clock time (no capacity is consumed and no
    /// unexpired pin is evicted). With `offline_capacity == 0` the slot is removed and no offline
    /// record or pin is retained.
    pub fn unregister(&self, device_id: &str, conn_id: u64) {
        let mut removed_peer: Option<RegisteredPeer> = None;
        {
            let _guard = self.state_lock.lock();
            match self.devices.entry(device_id.to_string()) {
                dashmap::mapref::entry::Entry::Occupied(mut occ) => {
                    let owns = occ
                        .get()
                        .online
                        .as_ref()
                        .is_some_and(|peer| peer.conn_id == conn_id);
                    if !owns {
                        return;
                    }
                    if self.offline_capacity == 0 {
                        if let Some(slot) = occ.remove().online {
                            removed_peer = Some(slot);
                        }
                    } else {
                        let slot = occ.get_mut();
                        let Some(removed) = slot.online.take() else {
                            return;
                        };
                        slot.offline = Some(OfflineRecord {
                            device_id: removed.device_id.clone(),
                            device_name: removed.device_name.clone(),
                            role: removed.role,
                            public_key_x25519: removed.public_key_x25519,
                            nat_type: removed.nat_type,
                            candidates: removed.candidates.clone(),
                            host_mac_addrs: removed.host_mac_addrs.clone(),
                            last_seen_unix_secs: unix_now_secs(),
                            retired_at: Instant::now(),
                        });
                        removed_peer = Some(removed);
                    }
                }
                dashmap::mapref::entry::Entry::Vacant(_) => return,
            }
        }
        if let Some(removed) = removed_peer {
            // Wake the connection task: when called from prune_stale this closes the half-open
            // socket/FD instead of leaving the task blocked in read forever.
            self.close_connection(conn_id);
            info!(device_id = %removed.device_id, "device disconnected");
        }
    }

    /// Explicitly releases the identity pin for `device_id` after operator confirmation.
    ///
    /// Removes the device's online registration and/or offline pin record, closing any live
    /// connection for that device. Ordinary [`PeerRegistry::try_register`] validation is
    /// unchanged: a device whose persisted identity was lost, corrupted or explicitly rotated
    /// still gets rejected by the existing pin until an operator calls this method out of band.
    /// Returns `true` when a record existed and was removed.
    pub fn release_device_pin(&self, device_id: &str) -> bool {
        let mut online_conn_id = None;
        let removed = {
            let _guard = self.state_lock.lock();
            match self.devices.entry(device_id.to_string()) {
                dashmap::mapref::entry::Entry::Occupied(occupied) => {
                    if let Some(peer) = occupied.get().online.as_ref() {
                        online_conn_id = Some(peer.conn_id);
                    }
                    occupied.remove();
                    true
                }
                dashmap::mapref::entry::Entry::Vacant(_) => false,
            }
        };
        if let Some(conn_id) = online_conn_id {
            self.close_connection(conn_id);
        }
        if removed {
            info!(
                device_id = %device_id,
                "released device identity pin after explicit operator confirmation"
            );
        }
        removed
    }

    /// Snapshot of an online peer, or `None` when the device is offline or unknown.
    pub fn snapshot(&self, device_id: &str) -> Option<PeerSnapshot> {
        self.devices
            .get(device_id)
            .and_then(|slot| slot.online.as_ref().map(|peer| peer.snapshot()))
    }

    /// `true` when the device currently has a live signaling connection.
    pub fn is_online(&self, device_id: &str) -> bool {
        self.devices
            .get(device_id)
            .is_some_and(|slot| slot.online.is_some())
    }

    /// Number of currently online devices (all roles).
    pub fn online_count(&self) -> usize {
        self.devices
            .iter()
            .filter(|entry| entry.value().online.is_some())
            .count()
    }

    /// Device IDs of every online `LanWakeBuddy`, sorted lexicographically.
    ///
    /// Also attached to `PeerOffline` responses for offline targets.
    pub fn online_wake_buddies(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .devices
            .iter()
            .filter(|entry| {
                entry
                    .value()
                    .online
                    .as_ref()
                    .is_some_and(|peer| peer.role == DeviceRole::LanWakeBuddy)
            })
            .map(|entry| entry.key().clone())
            .collect();
        ids.sort();
        ids
    }

    /// Last-seen unix timestamp (seconds) for a device that is currently offline.
    ///
    /// Returns `None` when the device has no offline record (for example, a device that was
    /// never seen, is currently online, or whose record expired past the offline TTL).
    pub fn last_seen_unix_secs(&self, device_id: &str) -> Option<u64> {
        self.offline_record(device_id)
            .map(|record| record.last_seen_unix_secs)
    }

    /// Last-seen metadata for an offline device.
    ///
    /// Records older than the configured offline TTL are removed lazily and reported as `None`.
    pub fn offline_record(&self, device_id: &str) -> Option<OfflineRecord> {
        let record = self
            .devices
            .get(device_id)
            .and_then(|slot| slot.offline.clone())?;
        if record.retired_at.elapsed() > self.offline_ttl {
            let _guard = self.state_lock.lock();
            if let dashmap::mapref::entry::Entry::Occupied(occ) =
                self.devices.entry(device_id.to_string())
            {
                if occ.get().is_expired_offline(self.offline_ttl) {
                    occ.remove();
                }
            }
            None
        } else {
            Some(record)
        }
    }

    /// Refreshes heartbeat timestamp / NAT / candidates. Returns `false` when unknown.
    ///
    /// Called by `Heartbeat` and also by `ConnectRequest` to keep the registry view of the
    /// requester's NAT type and candidates fresh. Updates both the monotonic heartbeat instant
    /// and the wall-clock millisecond timestamp.
    pub fn update_heartbeat(
        &self,
        device_id: &str,
        nat_type: NatType,
        candidates: Vec<EndpointCandidate>,
    ) -> bool {
        match self.devices.get_mut(device_id) {
            Some(mut slot) => match slot.online.as_mut() {
                Some(peer) => {
                    peer.nat_type = nat_type;
                    peer.candidates = candidates;
                    peer.last_heartbeat = Instant::now();
                    peer.last_heartbeat_unix_ms = unix_now_millis();
                    true
                }
                None => false,
            },
            None => false,
        }
    }

    /// Pushes a frame to an online peer. Returns `false` when the peer is gone or congested.
    ///
    /// Waits at most `PUSH_TIMEOUT` for space in the peer's bounded queue; if the target is
    /// offline, its channel is closed, or the queue stays full for the whole timeout, the frame
    /// is dropped and `false` is returned. The sender is cloned out of the map before awaiting
    /// so no `DashMap` guard is held across the await.
    pub async fn push(&self, device_id: &str, msg: SignalingMessage) -> bool {
        let tx = match self
            .devices
            .get(device_id)
            .and_then(|slot| slot.online.as_ref().map(|peer| peer.tx.clone()))
        {
            Some(tx) => tx,
            None => {
                debug!(device_id, "push target offline");
                return false;
            }
        };
        match tokio::time::timeout(PUSH_TIMEOUT, tx.send(msg)).await {
            Ok(Ok(())) => true,
            Ok(Err(_)) => {
                debug!(device_id, "push channel closed");
                false
            }
            Err(_) => {
                warn!(device_id, "push channel congested; dropping frame");
                false
            }
        }
    }

    /// Records a wake request so progress reports can be routed back to the requester.
    ///
    /// Before inserting, prunes entries older than [`PENDING_WAKE_TTL`] (only when the map is
    /// non-empty) so abandoned requests do not accumulate. An existing entry with the same
    /// `request_id` is replaced. New entries beyond `MAX_PENDING_WAKES` active entries are dropped.
    pub fn add_pending_wake(&self, wake: PendingWake) {
        if !self.pending_wakes.is_empty() {
            let _ = self.prune_expired_wakes(PENDING_WAKE_TTL);
        }
        if self.pending_wakes.len() >= MAX_PENDING_WAKES {
            warn!("pending wake table at capacity; dropping new wake tracking entry");
            return;
        }
        self.pending_wakes.insert(wake.request_id, wake);
    }

    /// Removes pending cold-boot wake requests older than `ttl` so memory never grows unboundedly.
    ///
    /// Entries whose age is less than or equal to `ttl` are kept; returns the number removed.
    pub fn prune_expired_wakes(&self, ttl: Duration) -> usize {
        let before = self.pending_wakes.len();
        self.pending_wakes
            .retain(|_, wake| wake.created_at.elapsed() <= ttl);
        before.saturating_sub(self.pending_wakes.len())
    }

    /// Removes and returns a pending wake by request id.
    pub fn take_pending_wake(&self, request_id: u64) -> Option<PendingWake> {
        self.pending_wakes.remove(&request_id).map(|(_, wake)| wake)
    }

    /// Removes and returns every pending wake targeting `target_device_id`.
    ///
    /// The matching IDs are collected first and then removed one by one, so it is not a single
    /// atomic snapshot with concurrent insertions.
    pub fn take_pending_wakes_for_target(&self, target_device_id: &str) -> Vec<PendingWake> {
        let ids: Vec<u64> = self
            .pending_wakes
            .iter()
            .filter(|entry| entry.value().target_device_id == target_device_id)
            .map(|entry| *entry.key())
            .collect();
        ids.into_iter()
            .filter_map(|id| self.take_pending_wake(id))
            .collect()
    }

    /// Number of wake requests still awaiting completion.
    pub fn pending_wake_count(&self) -> usize {
        self.pending_wakes.len()
    }

    /// Demotes peers that stopped sending heartbeats, expires stale records and closes timed-out
    /// connections; returns the demoted device ids.
    ///
    /// Online peers whose `last_heartbeat` is older than `timeout` are unregistered through
    /// [`PeerRegistry::unregister`], which moves them into the offline table (keeping their
    /// public-key pin) and signals their connection task to close its socket and release its FD.
    /// Pending wakes are pruned with [`PENDING_WAKE_TTL`] and offline records with the configured
    /// offline TTL regardless of `timeout`. The returned list is the snapshot of stale device IDs
    /// before demotion; peers that refreshed in the meantime are skipped.
    pub fn prune_stale(&self, timeout: Duration) -> Vec<String> {
        let _ = self.prune_expired_wakes(PENDING_WAKE_TTL);
        let _ = self.prune_expired_offline();
        let stale: Vec<String> = self
            .devices
            .iter()
            .filter(|entry| {
                entry
                    .value()
                    .online
                    .as_ref()
                    .is_some_and(|peer| peer.last_heartbeat.elapsed() > timeout)
            })
            .map(|entry| entry.key().clone())
            .collect();

        for device_id in &stale {
            // Re-check the heartbeat and look up the connection that timed out so only that
            // owner is demoted and a freshly refreshed peer is left alone.
            let timed_out = self.devices.get(device_id).and_then(|slot| {
                slot.online
                    .as_ref()
                    .filter(|peer| peer.last_heartbeat.elapsed() > timeout)
                    .map(|peer| peer.conn_id)
            });
            let Some(conn_id) = timed_out else {
                continue;
            };
            warn!(device_id, "heartbeat timeout; demoting to offline");
            self.unregister(device_id, conn_id);
        }
        stale
    }
}

/// Current wall-clock time in milliseconds since the Unix epoch (0 if the clock is before it).
fn unix_now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Current wall-clock time in whole seconds since the Unix epoch.
fn unix_now_secs() -> u64 {
    unix_now_millis() / 1000
}

/// `true` when a relay hot-standby ticket must be allocated for this NAT pair.
///
/// A ticket is allocated when the requester explicitly asks for relay standby, when either side
/// is `UdpBlocked`, or when both sides are hostile (each is `UdpBlocked` or `Symmetric`, since
/// two symmetric NATs cannot reliably punch through each other). A symmetric NAT paired with a
/// cone NAT or open internet relies on port-stride prediction and gets no standby ticket unless
/// requested. (The first branch already catches `UdpBlocked`, so the closure's `UdpBlocked`
/// arm is redundant but kept for clarity.)
pub fn requires_relay_standby(requester: NatType, host: NatType, prefer_relay: bool) -> bool {
    if prefer_relay
        || matches!(requester, NatType::UdpBlocked)
        || matches!(host, NatType::UdpBlocked)
    {
        return true;
    }
    let hostile = |nat: NatType| matches!(nat, NatType::UdpBlocked | NatType::Symmetric { .. });
    hostile(requester) && hostile(host)
}

/// Requests a one-time pin release from a running, keyed daemon on the same host.
///
/// The operator must first verify device ownership and stop old instances. Both directions
/// require authenticated encryption with the cluster key, including the acknowledgement.
/// Returns false if there was no pin. A lost acknowledgement leaves the outcome unknown.
///
/// # Errors
///
/// Returns an error for invalid arguments, timeout, failed authentication or an old server
/// that does not support pin release. Never retries a destructive operation automatically.
pub async fn request_pin_release(
    server: SocketAddr,
    device_id: &str,
    cluster_key: &str,
) -> Result<bool, SignalingError> {
    if !server.ip().is_loopback() || device_id.trim().is_empty() || cluster_key.trim().is_empty() {
        return Err(SignalingError::Protocol(
            "pin release requires a loopback address, device id and non-empty cluster key".into(),
        ));
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut stream = TcpStream::connect(server).await?;
        write_encrypted_signaling_frame(
            &mut stream,
            &SignalingMessage::BeginPinRelease,
            cluster_key,
        )
        .await?;
        let (SignalingMessage::PinReleaseChallenge { nonce }, true) =
            read_maybe_encrypted_signaling_frame_with_flag(&mut stream, Some(cluster_key)).await?
        else {
            return Err(SignalingError::Protocol(
                "invalid pin release challenge".into(),
            ));
        };
        let confirm = SignalingMessage::ReleaseDevicePin {
            device_id: device_id.to_owned(),
            nonce,
        };
        write_encrypted_signaling_frame(&mut stream, &confirm, cluster_key).await?;
        match read_maybe_encrypted_signaling_frame_with_flag(&mut stream, Some(cluster_key)).await?
        {
            (
                SignalingMessage::PinReleaseAck {
                    nonce: echoed,
                    released,
                },
                true,
            ) if nonce == echoed => Ok(released),
            _ => Err(SignalingError::Protocol(
                "invalid pin release acknowledgement".into(),
            )),
        }
    })
    .await
    .map_err(|_| SignalingError::Protocol("pin release timed out".into()))?
}

/// Accept loop for the signaling listener.
///
/// Each accepted connection disables Nagle's algorithm (`TCP_NODELAY`) because signaling frames
/// are latency-sensitive and gets OS TCP keepalive enabled (best effort; the application-level
/// idle read timeout still applies), then runs `handle_connection` in its own task. Accept
/// errors are logged and retried after a 50 ms pause. The task returns when the shutdown watch
/// flips to `true` or its sender is dropped; existing connections observe the same shutdown watch
/// and terminate on their own.
pub async fn run_signaling_server(
    listener: TcpListener,
    registry: Arc<PeerRegistry>,
    relay: Arc<RelayManager>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    info!("signaling server shutting down");
                    return;
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, peer_addr)) => {
                        let _ = stream.set_nodelay(true);
                        let registry = Arc::clone(&registry);
                        let relay = Arc::clone(&relay);
                        let shutdown = shutdown.clone();
                        tokio::spawn(async move {
                            handle_connection(stream, peer_addr, registry, relay, shutdown).await;
                        });
                    }
                    Err(err) => {
                        warn!(error = %err, "signaling accept failed");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }
}

/// Background task demoting peers whose heartbeats stopped.
///
/// Every `interval` (clamped to at least 10 ms), calls [`PeerRegistry::prune_stale`] with
/// `timeout`, which also prunes expired pending wakes. Uses `MissedTickBehavior::Delay` to
/// avoid catch-up bursts after runtime pauses. Returns when the shutdown watch flips to `true`
/// or its sender is dropped.
pub async fn run_heartbeat_reaper(
    registry: Arc<PeerRegistry>,
    timeout: Duration,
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
                let demoted = registry.prune_stale(timeout);
                if !demoted.is_empty() {
                    info!(?demoted, "demoted stale peers");
                }
            }
        }
    }
}

/// Mutable per-connection state tracked while handling signaling frames.
struct ConnState {
    /// Unique connection identifier assigned by the registry.
    conn_id: u64,
    /// Device ID this connection registered as, if any.
    device_id: Option<String>,
    /// Issued only to an authenticated local operator and consumed by the very next frame.
    pin_challenge: Option<[u8; 16]>,
    /// TCP address of the peer; reported to clients as `observed_ip`.
    peer_addr: SocketAddr,
    /// Push queue to the connection's writer task.
    tx: mpsc::Sender<SignalingMessage>,
}

/// Outcome of handling one signaling frame.
enum ConnAction {
    /// Keep the connection open for more frames.
    Continue,
    /// Close the connection after the current frame.
    Close,
}

/// Reads and dispatches signaling frames for one TCP connection until it closes or shuts down.
///
/// OS TCP keepalive is enabled on the accepted socket, and every frame read is wrapped in the
/// registry's signaling idle timeout so a powered-off or network-dropped peer cannot leave this
/// task blocked in `read` forever. The connection also selects on a per-connection oneshot close
/// signal: [`PeerRegistry::prune_stale`] and same-key re-registration from another connection
/// fire it, which closes the socket halves and releases the task/FD promptly.
///
/// The socket is split into a reader loop and a writer task connected by a bounded
/// [`PUSH_QUEUE_DEPTH`] frame queue; each outbound frame write is bounded by
/// [`SIGNALING_WRITE_TIMEOUT`] so cleanup cannot hang on a half-open writer either. Inbound
/// frames are decoded with `read_maybe_encrypted_signaling_frame_with_flag`; on a keyed cluster,
/// any cleartext frame terminates the connection. Once an encrypted inbound frame has been seen,
/// the shared `conn_encrypted` flag is latched so the writer task encrypts outbound frames too.
///
/// On exit, a registered device ID is unregistered (moving it to the offline table with its
/// public-key pin), the close signal is detached, and the queue sender is dropped so the writer
/// task finishes before this function returns.
async fn handle_connection(
    stream: TcpStream,
    peer_addr: SocketAddr,
    registry: Arc<PeerRegistry>,
    relay: Arc<RelayManager>,
    mut shutdown: watch::Receiver<bool>,
) {
    let conn_id = registry.next_conn_id();
    let (close_tx, mut close_rx) = oneshot::channel::<()>();
    registry.attach_connection(conn_id, close_tx);
    if let Err(err) = configure_signaling_keepalive(&stream) {
        debug!(%peer_addr, error = %err, "failed to enable TCP keepalive on signaling socket");
    }
    let (mut reader, mut writer) = stream.into_split();
    let (tx, mut rx) = mpsc::channel::<SignalingMessage>(PUSH_QUEUE_DEPTH);
    // Latched to `true` once an encrypted inbound frame is seen; shared with the writer task.
    let conn_encrypted = Arc::new(AtomicBool::new(false));
    let writer_encrypted = Arc::clone(&conn_encrypted);
    // Snapshot of the cluster key used to encrypt outbound frames; `None` means cleartext mode.
    let writer_psk = registry.cluster_key().map(|s| s.to_string());

    let writer_task = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            let res = tokio::time::timeout(SIGNALING_WRITE_TIMEOUT, async {
                if writer_encrypted.load(Ordering::Acquire) {
                    if let Some(psk) = writer_psk.as_deref() {
                        write_encrypted_signaling_frame(&mut writer, &msg, psk).await
                    } else {
                        // No key configured: the cluster never sends encrypted frames in this
                        // mode, so fall back to plaintext framing.
                        write_signaling_frame(&mut writer, &msg).await
                    }
                } else {
                    write_signaling_frame(&mut writer, &msg).await
                }
            })
            .await;
            match res {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    debug!(error = %err, "signaling write failed");
                    break;
                }
                Err(_) => {
                    debug!("signaling write timed out; closing connection");
                    break;
                }
            }
        }
    });

    let mut state = ConnState {
        conn_id,
        device_id: None,
        pin_challenge: None,
        peer_addr,
        tx: tx.clone(),
    };

    let idle_timeout = registry.signaling_idle_timeout();
    loop {
        let frame = tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
                continue;
            }
            _ = &mut close_rx => {
                debug!(%peer_addr, "signaling connection closed by registry");
                break;
            }
            timed = tokio::time::timeout(
                idle_timeout,
                read_maybe_encrypted_signaling_frame_with_flag(&mut reader, registry.cluster_key()),
            ) => match timed {
                Ok(frame) => frame,
                Err(_) => {
                    debug!(%peer_addr, ?idle_timeout, "signaling connection idle timeout");
                    break;
                }
            },
        };

        let (msg, was_encrypted) = match frame {
            Ok(pair) => pair,
            Err(err) => {
                debug!(%peer_addr, error = %err, "signaling connection closed");
                break;
            }
        };
        // Latch encryption for all future outbound frames once the peer speaks encrypted
        // framing (Acquire/Release pairing with the writer task's load).
        if was_encrypted {
            conn_encrypted.store(true, Ordering::Release);
        } else if registry.cluster_key().is_some() {
            // A keyed deployment must never accept cleartext signaling: the cluster key, device
            // identities, host MACs and relay auth tokens would otherwise leak to any on-path observer.
            warn!(%peer_addr, "rejected cleartext signaling frame on a keyed cluster");
            break;
        }

        match handle_message(msg, was_encrypted, &mut state, &registry, &relay).await {
            Ok(ConnAction::Continue) => {}
            Ok(ConnAction::Close) => break,
            Err(err) => {
                warn!(%peer_addr, error = %err, "signaling message rejected");
                break;
            }
        }
    }

    // Only demote the registration if this connection still owns it.
    if let Some(device_id) = state.device_id.clone() {
        registry.unregister(&device_id, conn_id);
    }
    registry.detach_connection(conn_id);
    // Release the state's sender clone and the local sender so the writer task sees the channel
    // close and exits; await it so the write half is fully dropped before returning.
    drop(state);
    drop(tx);
    let _ = writer_task.await;
}

/// Enables OS TCP keepalive on an accepted signaling socket.
///
/// The kernel probes an idle connection after [`SIGNALING_KEEPALIVE_TIME`], repeats every
/// [`SIGNALING_KEEPALIVE_INTERVAL`], and drops it after [`SIGNALING_KEEPALIVE_RETRIES`] failed
/// probes. Failures to set the option are non-fatal because [`handle_connection`] also enforces
/// an application-level idle read timeout.
fn configure_signaling_keepalive(stream: &TcpStream) -> std::io::Result<()> {
    let keepalive = TcpKeepalive::new()
        .with_time(SIGNALING_KEEPALIVE_TIME)
        .with_interval(SIGNALING_KEEPALIVE_INTERVAL)
        .with_retries(SIGNALING_KEEPALIVE_RETRIES);
    SockRef::from(stream).set_tcp_keepalive(&keepalive)
}

/// Returns `true` when a `WakeHostRequest` may be executed for `source_ip`.
///
/// Loopback peers (local operator tools and loopback-only tests) are always allowed. Any
/// non-loopback source must arrive over AEAD-encrypted signaling on a cluster with a non-blank
/// `PRISMA_CLUSTER_KEY`, so an anonymous internet peer on an open cluster cannot trigger wake
/// dispatches, LAN webhook calls or WAN-direct WoL packets from `serverd`.
fn wake_request_authorized(
    was_encrypted: bool,
    cluster_key: Option<&str>,
    source_ip: IpAddr,
) -> bool {
    let keyed_encrypted = was_encrypted && cluster_key.is_some_and(|k| !k.trim().is_empty());
    keyed_encrypted || source_ip.is_loopback()
}

/// Handles one client-originated signaling message and updates connection/registry state.
///
/// Registration binds the connection to a single `device_id`; subsequent messages must refer to
/// that same ID or return [`SignalingError::Protocol`]. Rejected `Register` attempts receive a
/// negative `RegisterAck` and close the connection. Server-originated message kinds are always
/// rejected.
///
/// # Errors
///
/// Returns [`SignalingError::NotRegistered`] when a message arrives before `Register`,
/// [`SignalingError::Protocol`] for mismatched IDs, forbidden targets, server-only messages or a
/// closed push queue, and [`SignalingError`] I/O/network errors from WoL dispatch.
async fn handle_message(
    msg: SignalingMessage,
    was_encrypted: bool,
    state: &mut ConnState,
    registry: &Arc<PeerRegistry>,
    relay: &Arc<RelayManager>,
) -> Result<ConnAction, SignalingError> {
    let challenge = state.pin_challenge.take();
    match msg {
        SignalingMessage::BeginPinRelease => {
            // The framing layer verifies the AEAD tag using registry.cluster_key(). Unlike
            // ordinary registration, never authorize an open cluster or an existing device.
            if !was_encrypted
                || !registry
                    .cluster_key()
                    .is_some_and(|key| !key.trim().is_empty())
                || !state.peer_addr.ip().is_loopback()
                || state.device_id.is_some()
            {
                return Err(SignalingError::Protocol("pin release denied".into()));
            }
            let nonce = rand::random();
            state.pin_challenge = Some(nonce);
            state
                .tx
                .send(SignalingMessage::PinReleaseChallenge { nonce })
                .await
                .map_err(|_| SignalingError::Protocol("push channel closed".into()))?;
            Ok(ConnAction::Continue)
        }
        SignalingMessage::ReleaseDevicePin { device_id, nonce } => {
            if !was_encrypted || challenge != Some(nonce) || device_id.trim().is_empty() {
                return Err(SignalingError::Protocol(
                    "invalid pin release confirmation".into(),
                ));
            }
            let released = registry.release_device_pin(&device_id);
            warn!(
                observed = %state.peer_addr,
                device_id = ?device_id,
                released,
                "authenticated operator requested device pin release"
            );
            state
                .tx
                .send(SignalingMessage::PinReleaseAck { nonce, released })
                .await
                .map_err(|_| SignalingError::Protocol("push channel closed".into()))?;
            Ok(ConnAction::Close)
        }
        SignalingMessage::Register {
            device_id,
            device_name,
            role,
            cluster_key,
            public_key_x25519,
            nat_type,
            candidates,
            host_mac_addrs,
        } => {
            // Gate registration on the cluster key (constant-time comparison; always passes when
            // no key is configured). The negative ack is sent before closing the connection.
            if !registry.verify_cluster_key(cluster_key.as_deref()) {
                warn!(%device_id, observed = %state.peer_addr, "rejected Register: invalid cluster key");
                state
                    .tx
                    .send(SignalingMessage::RegisterAck {
                        ok: false,
                        observed_ip: state.peer_addr,
                        message: "invalid or missing cluster access key".to_string(),
                    })
                    .await
                    .map_err(|_| SignalingError::Protocol("push channel closed".into()))?;
                return Ok(ConnAction::Close);
            }

            // If this same socket previously registered under a different device_id, unregister the old one first.
            if let Some(previous) = state.device_id.as_ref() {
                if previous != &device_id {
                    registry.unregister(previous, state.conn_id);
                    state.device_id = None;
                }
            }

            let candidate_peer = RegisteredPeer {
                conn_id: state.conn_id,
                device_id: device_id.clone(),
                device_name,
                role,
                public_key_x25519,
                observed_addr: state.peer_addr,
                nat_type,
                candidates,
                host_mac_addrs,
                last_heartbeat: Instant::now(),
                last_heartbeat_unix_ms: unix_now_millis(),
                tx: state.tx.clone(),
            };

            // `try_register` atomically enforces the X25519 identity-key ownership rule for
            // an online device ID.
            if let Err(reason) = registry.try_register(candidate_peer) {
                warn!(
                    %device_id,
                    observed = %state.peer_addr,
                    "rejected Register: {reason}"
                );
                state
                    .tx
                    .send(SignalingMessage::RegisterAck {
                        ok: false,
                        observed_ip: state.peer_addr,
                        message: reason.to_string(),
                    })
                    .await
                    .map_err(|_| SignalingError::Protocol("push channel closed".into()))?;
                return Ok(ConnAction::Close);
            }

            state.device_id = Some(device_id.clone());

            state
                .tx
                .send(SignalingMessage::RegisterAck {
                    ok: true,
                    observed_ip: state.peer_addr,
                    message: "registered".to_string(),
                })
                .await
                .map_err(|_| SignalingError::Protocol("push channel closed".into()))?;

            // A host coming online may be the target of a pending cold-boot wake; notify every
            // waiting requester that the host service is online.
            if role == DeviceRole::WindowsHost {
                notify_woken_host_online(&device_id, registry).await;
            }

            Ok(ConnAction::Continue)
        }

        SignalingMessage::Heartbeat {
            device_id,
            candidates,
            nat_type,
        } => {
            // Heartbeats must come from the device ID this connection registered as; the
            // message cannot refresh another device's liveness or candidates.
            let registered = state
                .device_id
                .clone()
                .ok_or(SignalingError::NotRegistered("Heartbeat"))?;
            if device_id != registered {
                return Err(SignalingError::Protocol(format!(
                    "heartbeat device_id {device_id} does not match registered {registered}"
                )));
            }
            registry.update_heartbeat(&device_id, nat_type, candidates);
            state
                .tx
                .send(SignalingMessage::HeartbeatAck {
                    server_time_ms: unix_now_millis(),
                })
                .await
                .map_err(|_| SignalingError::Protocol("push channel closed".into()))?;
            Ok(ConnAction::Continue)
        }

        SignalingMessage::ConnectRequest {
            requester_id,
            target_device_id,
            requester_pubkey,
            requester_nat,
            requester_candidates,
            prefer_relay_standby,
        } => {
            // Only the connection's own registered ID may issue connect requests, so a client
            // cannot make the server push coordinates to peers on another device's behalf.
            let registered = state
                .device_id
                .clone()
                .ok_or(SignalingError::NotRegistered("ConnectRequest"))?;
            if requester_id != registered {
                return Err(SignalingError::Protocol(format!(
                    "requester_id {requester_id} does not match registered {registered}"
                )));
            }

            // Keep the registry fresh with the NAT/candidate view advertised by this request.
            registry.update_heartbeat(&registered, requester_nat, requester_candidates.clone());

            let Some(host) = registry.snapshot(&target_device_id) else {
                let buddies = registry.online_wake_buddies();
                warn!(
                    requester = %registered,
                    target = %target_device_id,
                    buddies = buddies.len(),
                    "target host offline"
                );
                state
                    .tx
                    .send(SignalingMessage::PeerOffline {
                        target_device_id: target_device_id.clone(),
                        last_seen_unix_secs: registry.last_seen_unix_secs(&target_device_id),
                        registered_wake_buddies: buddies,
                    })
                    .await
                    .map_err(|_| SignalingError::Protocol("push channel closed".into()))?;
                return Ok(ConnAction::Continue);
            };

            // ASYMMETRIC SAFETY: only controllable host roles may ever be punched/relayed to.
            // A `ControllerClient` (operator) registers only so it can reach hosts; it must never be
            // a valid ConnectRequest target, otherwise anyone could learn its candidates and pull a
            // relay ticket against the operator machine.
            if host.role == DeviceRole::ControllerClient {
                warn!(
                    requester = %registered,
                    target = %target_device_id,
                    "rejected ConnectRequest targeting a ControllerClient (operator) device"
                );
                return Err(SignalingError::Protocol(
                    "target device is an operator client and cannot be connected to".into(),
                ));
            }

            // Scope the RNG so `ThreadRng` (which is `!Send`) never crosses an await point.
            // The low bit is forced so session IDs and punch tokens are odd and thus non-zero.
            let (session_id, punch_token) = {
                let mut rng = rand::rng();
                (rng.random::<u64>() | 1, rng.random::<u64>() | 1)
            };

            // Only hostile NAT pairs (or an explicit request) get a pre-allocated relay ticket;
            // the ticket is also the fallback path if hole punching fails.
            let relay_ticket: Option<RelayAllocation> =
                if requires_relay_standby(requester_nat, host.nat_type, prefer_relay_standby) {
                    Some(relay.allocate(session_id))
                } else {
                    None
                };

            info!(
                session_id,
                requester = %registered,
                target = %target_device_id,
                relay = relay_ticket.is_some(),
                "coordinating simultaneous UDP hole punch"
            );

            // Push to BOTH peers so their punch bursts cross the NATs at the same instant.
            let to_requester = SignalingMessage::PunchCoordinate {
                session_id,
                punch_token,
                peer_device_id: host.device_id.clone(),
                peer_pubkey: host.public_key_x25519,
                peer_nat: host.nat_type,
                peer_candidates: host.candidates.clone(),
                relay_ticket: relay_ticket.clone(),
            };
            let to_host = SignalingMessage::PunchCoordinate {
                session_id,
                punch_token,
                peer_device_id: registered.clone(),
                peer_pubkey: requester_pubkey,
                peer_nat: requester_nat,
                peer_candidates: requester_candidates,
                relay_ticket,
            };

            // Delivery failures are tolerated: a pre-allocated ticket is not revoked here and
            // simply expires if unused.
            let pushed_requester = registry.push(&registered, to_requester).await;
            let pushed_host = registry.push(&target_device_id, to_host).await;
            if !pushed_requester || !pushed_host {
                warn!(
                    session_id,
                    pushed_requester,
                    pushed_host,
                    "failed to deliver PunchCoordinate to both peers"
                );
            }

            Ok(ConnAction::Continue)
        }

        SignalingMessage::WakeHostRequest {
            requester_id,
            target_device_id,
            methods,
        } => {
            let registered = state
                .device_id
                .clone()
                .ok_or(SignalingError::NotRegistered("WakeHostRequest"))?;
            if requester_id != registered {
                return Err(SignalingError::Protocol(format!(
                    "requester_id {requester_id} does not match registered {registered}"
                )));
            }
            if !wake_request_authorized(was_encrypted, registry.cluster_key(), state.peer_addr.ip())
            {
                return Err(SignalingError::Protocol(
                    "WakeHostRequest over non-loopback connections requires encrypted signaling with PRISMA_CLUSTER_KEY configured on serverd".into(),
                ));
            }
            if methods.is_empty() || methods.len() > 64 {
                return Err(SignalingError::Protocol(
                    "WakeHostRequest methods must contain 1..=64 entries".into(),
                ));
            }
            if !state.peer_addr.ip().is_loopback()
                && registry.pending_wake_count() >= MAX_PENDING_WAKES
            {
                return Err(SignalingError::Protocol(
                    "too many pending wake requests; retry after existing wakes complete".into(),
                ));
            }

            // Odd request id so it is never zero; recorded before dispatch so progress reports
            // produced during this handler can already be routed back.
            let request_id = rand::rng().random::<u64>() | 1;
            registry.add_pending_wake(PendingWake {
                request_id,
                requester_id: registered.clone(),
                target_device_id: target_device_id.clone(),
                created_at: Instant::now(),
            });

            info!(
                request_id,
                requester = %registered,
                target = %target_device_id,
                methods = methods.len(),
                "cold-boot wake requested"
            );

            for method in methods {
                match method {
                    WakeMethod::LanWakeBuddy {
                        buddy_device_id,
                        target_mac,
                        broadcast_ip,
                        wol_port,
                    } => {
                        // The LAN helper must be connected; otherwise report failure for this
                        // method and continue with any remaining methods.
                        if !registry.is_online(&buddy_device_id) {
                            report(
                                registry,
                                &registered,
                                request_id,
                                &target_device_id,
                                WakeStage::Failed,
                                format!("LAN wake-buddy {buddy_device_id} is offline"),
                            )
                            .await;
                            continue;
                        }

                        let mac = format_mac_address(&target_mac);
                        let delivered = registry
                            .push(
                                &buddy_device_id,
                                SignalingMessage::BuddyExecuteWol {
                                    request_id,
                                    target_device_id: target_device_id.clone(),
                                    target_mac,
                                    broadcast_ip: broadcast_ip.clone(),
                                    wol_port,
                                },
                            )
                            .await;

                        if delivered {
                            report(
                                registry,
                                &registered,
                                request_id,
                                &target_device_id,
                                WakeStage::MagicPacketSent,
                                format!(
                                    "dispatched WoL for {mac} to LAN wake-buddy {buddy_device_id} \
                                     ({broadcast_ip}:{wol_port})"
                                ),
                            )
                            .await;
                        } else {
                            report(
                                registry,
                                &registered,
                                request_id,
                                &target_device_id,
                                WakeStage::Failed,
                                format!("failed to reach LAN wake-buddy {buddy_device_id}"),
                            )
                            .await;
                        }
                    }

                    WakeMethod::WanDirectWol {
                        ddns_host,
                        port,
                        target_mac,
                    } => {
                        // WAN-direct WoL: the server itself resolves the DDNS host and sends a
                        // Magic Packet to up to the first 4 validated resolved addresses.
                        let mac = format_mac_address(&target_mac);
                        match resolve_and_blast_wol(&ddns_host, port, &target_mac).await {
                            Ok(addr) => {
                                report(
                                    registry,
                                    &registered,
                                    request_id,
                                    &target_device_id,
                                    WakeStage::MagicPacketSent,
                                    format!("server blasted WAN-direct WoL for {mac} to {addr}"),
                                )
                                .await;
                            }
                            Err(err) => {
                                report(
                                    registry,
                                    &registered,
                                    request_id,
                                    &target_device_id,
                                    WakeStage::Failed,
                                    format!("WAN-direct WoL for {mac} failed: {err}"),
                                )
                                .await;
                            }
                        }
                    }

                    WakeMethod::SmartPlugWebhook {
                        provider,
                        endpoint_url,
                        bearer_token,
                        entity_or_topic,
                        power_cycle_if_needed,
                    } => {
                        // The signaling server deliberately owns no HTTP client: smart-plug
                        // webhooks are delegated to an online LAN `prismadesk-wake-buddy`, which
                        // sends the provider-specific payload on the host's LAN. Credentials ride
                        // only in the pushed `BuddyExecuteWebhook` frame over the
                        // (cluster-key-protected) signaling connection and are never persisted or
                        // logged by serverd.
                        let Some(buddy_device_id) =
                            registry.online_wake_buddies().into_iter().next()
                        else {
                            report(
                                registry,
                                &registered,
                                request_id,
                                &target_device_id,
                                WakeStage::Failed,
                                format!(
                                    "smart-plug webhook ({entity_or_topic}) failed: no online LAN \
                                     wake-buddy available to execute it"
                                ),
                            )
                            .await;
                            continue;
                        };

                        let delivered = registry
                            .push(
                                &buddy_device_id,
                                SignalingMessage::BuddyExecuteWebhook {
                                    request_id,
                                    target_device_id: target_device_id.clone(),
                                    provider,
                                    endpoint_url: endpoint_url.clone(),
                                    bearer_token,
                                    entity_or_topic: entity_or_topic.clone(),
                                    power_cycle_if_needed,
                                },
                            )
                            .await;

                        if delivered {
                            report(
                                registry,
                                &registered,
                                request_id,
                                &target_device_id,
                                WakeStage::WebhookTriggered,
                                format!(
                                    "dispatched smart-plug webhook ({entity_or_topic}) to LAN \
                                     wake-buddy {buddy_device_id}"
                                ),
                            )
                            .await;
                        } else {
                            report(
                                registry,
                                &registered,
                                request_id,
                                &target_device_id,
                                WakeStage::Failed,
                                format!(
                                    "failed to reach LAN wake-buddy {buddy_device_id} for \
                                     smart-plug webhook ({entity_or_topic})"
                                ),
                            )
                            .await;
                        }
                    }
                }
            }

            Ok(ConnAction::Continue)
        }

        SignalingMessage::WakeProgressReport {
            request_id,
            target_device_id,
            stage,
            detail,
        } => {
            // Remove the entry first so a terminal report is processed exactly once; unknown
            // request IDs (already completed or expired) are ignored without closing the socket.
            let Some(pending) = registry.take_pending_wake(request_id) else {
                debug!(request_id, "progress report for unknown wake request");
                return Ok(ConnAction::Continue);
            };

            // Non-terminal stages keep the wake request alive for subsequent reports; terminal
            // stages (`HostServiceOnline` or `Failed`) drop it. Forward the report to the
            // original requester regardless of whether it is still online.
            let terminal = matches!(stage, WakeStage::HostServiceOnline | WakeStage::Failed);
            let requester = pending.requester_id.clone();
            if !terminal {
                registry.add_pending_wake(pending);
            }

            registry
                .push(
                    &requester,
                    SignalingMessage::WakeProgressReport {
                        request_id,
                        target_device_id,
                        stage,
                        detail,
                    },
                )
                .await;
            Ok(ConnAction::Continue)
        }

        // Server-originated messages must never be sent by a client.
        SignalingMessage::RegisterAck { .. }
        | SignalingMessage::PinReleaseChallenge { .. }
        | SignalingMessage::PinReleaseAck { .. }
        | SignalingMessage::HeartbeatAck { .. }
        | SignalingMessage::PunchCoordinate { .. }
        | SignalingMessage::PeerOffline { .. }
        | SignalingMessage::BuddyExecuteWol { .. }
        | SignalingMessage::BuddyExecuteWebhook { .. } => Err(SignalingError::Protocol(
            "message is server-originated only".to_string(),
        )),
    }
}

/// Logs a wake progress event and pushes a `WakeProgressReport` to the requester.
///
/// Delivery failures are ignored (`push` returns `false`); progress reports are best-effort.
async fn report(
    registry: &Arc<PeerRegistry>,
    requester_id: &str,
    request_id: u64,
    target_device_id: &str,
    stage: WakeStage,
    detail: String,
) {
    info!(request_id, %requester_id, ?stage, %detail, "wake progress");
    registry
        .push(
            requester_id,
            SignalingMessage::WakeProgressReport {
                request_id,
                target_device_id: target_device_id.to_string(),
                stage,
                detail,
            },
        )
        .await;
}

/// Completes every pending wake targeting a host that has just registered as online.
///
/// Takes the matching pending wakes and pushes a terminal `HostServiceOnline` report to each
/// requester. Called on every `WindowsHost` registration.
async fn notify_woken_host_online(device_id: &str, registry: &Arc<PeerRegistry>) {
    for pending in registry.take_pending_wakes_for_target(device_id) {
        info!(
            request_id = pending.request_id,
            requester = %pending.requester_id,
            host = %device_id,
            "woken Windows host registered; notifying requester"
        );
        registry
            .push(
                &pending.requester_id,
                SignalingMessage::WakeProgressReport {
                    request_id: pending.request_id,
                    target_device_id: device_id.to_string(),
                    stage: WakeStage::HostServiceOnline,
                    detail: format!("host service {device_id} is online"),
                },
            )
            .await;
    }
}

/// Returns `true` only for globally routable unicast IP addresses accepted as WAN-direct WoL
/// targets.
///
/// Rejects loopback, private / unique-local, link-local, carrier-grade NAT (`100.64.0.0/10`),
/// multicast, unspecified, broadcast/reserved, documentation, benchmarking and other
/// special-purpose ranges. IPv4-mapped, IPv4-compatible, NAT64 well-known-prefix and 6to4 IPv6
/// forms are unwrapped and checked against the IPv4 rules so they cannot smuggle an internal
/// destination past the filter.
pub fn is_public_unicast_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => is_public_ipv6(v6),
    }
}

/// IPv4 portion of [`is_public_unicast_ip`].
fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    // 0.0.0.0/8 ("this network"), 10/8 (private), 100.64/10 (CGNAT), 127/8 (loopback),
    // 169.254/16 (link-local), 172.16/12 (private), 192.0.0/24 (IETF protocol assignments),
    // 192.0.2/24 / 198.51.100/24 / 203.0.113/24 (documentation), 192.88.99/24 (6to4 relay),
    // 192.168/16 (private), 198.18/15 (benchmarking), 224/4 (multicast), 240/4 (reserved,
    // including 255.255.255.255 broadcast).
    !(o[0] == 0
        || o[0] == 10
        || o[0] == 127
        || (o[0] == 100 && (o[1] & 0xC0) == 64)
        || (o[0] == 169 && o[1] == 254)
        || (o[0] == 172 && (o[1] & 0xF0) == 16)
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)
        || (o[0] == 192 && o[1] == 0 && o[2] == 2)
        || (o[0] == 192 && o[1] == 88 && o[2] == 99)
        || (o[0] == 192 && o[1] == 168)
        || (o[0] == 198 && (o[1] & 0xFE) == 18)
        || (o[0] == 198 && o[1] == 51 && o[2] == 100)
        || (o[0] == 203 && o[1] == 0 && o[2] == 113)
        || o[0] >= 224)
}

/// IPv6 portion of [`is_public_unicast_ip`].
fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() {
        return false;
    }
    // IPv4-mapped (::ffff:0:0/96) and IPv4-compatible (::/96) addresses follow IPv4 rules.
    if let Some(v4) = ip.to_ipv4() {
        return is_public_ipv4(v4);
    }
    let s = ip.segments();
    // IPv4-translatable prefix `::ffff:0:0:0/96` (groups 0,0,0,0,0xffff,0,...) is
    // special-purpose and is rejected explicitly instead of relying on `to_ipv4()`, which only
    // unwraps the IPv4-mapped `::ffff:0:0/96` prefix. Both are non-public: mapped addresses are
    // checked against the IPv4 rules above, and the translatable range is refused outright.
    if s[0] == 0 && s[1] == 0 && s[2] == 0 && s[3] == 0 && s[4] == 0xffff && s[5] == 0 {
        return false;
    }
    // fc00::/7 unique local, fe80::/10 link-local, fec0::/10 deprecated site-local.
    if (s[0] & 0xFE00) == 0xFC00 || (s[0] & 0xFFC0) == 0xFE80 || (s[0] & 0xFFC0) == 0xFEC0 {
        return false;
    }
    // 2001::/32 Teredo, 2001:2::/48 benchmarking, 2001:10::/28 and 2001:20::/28 ORCHID,
    // 2001:db8::/32 documentation, 3fff::/20 documentation, 100::/64 discard-only,
    // 64:ff9b:1::/48 local-use NAT64.
    if (s[0] == 0x2001
        && (s[1] == 0
            || (s[1] == 0x0002 && s[2] == 0)
            || (s[1] & 0xFFF0) == 0x0010
            || (s[1] & 0xFFF0) == 0x0020
            || s[1] == 0x0db8))
        || (s[0] & 0xFFF0) == 0x3FF0
        || (s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0)
        || (s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0x0001)
    {
        return false;
    }
    // 6to4 2002::/16 embeds an IPv4 address in segments 1..=2.
    if s[0] == 0x2002 {
        let v4 = Ipv4Addr::new((s[1] >> 8) as u8, s[1] as u8, (s[2] >> 8) as u8, s[2] as u8);
        return is_public_ipv4(v4);
    }
    // Well-known NAT64 prefix 64:ff9b::/96 embeds an IPv4 address in the low 32 bits.
    if s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0 {
        let v4 = Ipv4Addr::new((s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8);
        return is_public_ipv4(v4);
    }
    true
}

/// Resolves `ddns_host:port`, validates every resolved address, and blasts a 102-byte Magic
/// Packet from the server itself (Strategy 2: WAN-direct WoL through a router port-forward +
/// static ARP binding).
///
/// Every address returned by DNS resolution is checked with [`is_public_unicast_ip`]. If the
/// resolution is empty or contains even one non-public address (loopback, private, link-local,
/// multicast, special-purpose, IPv4-translatable, etc.) the entire request is rejected before
/// any UDP packet is sent, preventing the wake path from being abused as a UDP SSRF primitive
/// and refusing hosts that mix public and private DNS records. When all addresses are public
/// the Magic Packet is sent to up to the first 4 validated resolved `SocketAddr`s in resolution
/// order (no second DNS lookup), and the first validated address is returned.
///
/// # Errors
///
/// Returns [`SignalingError::Io`] if DNS resolution fails, [`SignalingError::Protocol`] if the
/// host resolves to no addresses or to any non-public address, and [`SignalingError::Net`] if
/// sending the Magic Packet fails.
pub async fn resolve_and_blast_wol(
    ddns_host: &str,
    port: u16,
    target_mac: &[u8; 6],
) -> Result<SocketAddr, SignalingError> {
    let resolved = match ddns_host.parse::<IpAddr>() {
        // Literal IPv4/IPv6 (including "::1" without brackets) needs no DNS lookup.
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => {
            let target = format!("{ddns_host}:{port}");
            let addrs = tokio::net::lookup_host(&target).await?;
            addrs.collect::<Vec<_>>()
        }
    };
    let targets = validate_public_wol_targets(&format!("{ddns_host}:{port}"), resolved)?;
    let first = targets[0];
    for addr in targets.iter().take(4) {
        send_wol_magic_packet(target_mac, *addr).await?;
    }
    Ok(first)
}

/// Validates every address resolved for a WAN-direct WoL target.
///
/// Rejects an empty resolution and any resolution containing at least one non-public address so
/// a mixed public/private DNS answer cannot bypass [`is_public_unicast_ip`]. Returns all
/// validated addresses in their original order when every entry is public unicast.
fn validate_public_wol_targets(
    target: &str,
    addrs: Vec<SocketAddr>,
) -> Result<Vec<SocketAddr>, SignalingError> {
    if addrs.is_empty() {
        return Err(SignalingError::Protocol(format!(
            "{target} resolved to no addresses"
        )));
    }
    if let Some(bad) = addrs.iter().find(|addr| !is_public_unicast_ip(addr.ip())) {
        return Err(SignalingError::Protocol(format!(
            "refusing WAN-direct WoL: {target} resolved to non-public address {bad}"
        )));
    }
    Ok(addrs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_standby_decision() {
        assert!(requires_relay_standby(
            NatType::OpenInternet,
            NatType::FullCone,
            true
        ));
        assert!(!requires_relay_standby(
            NatType::OpenInternet,
            NatType::FullCone,
            false
        ));
        assert!(requires_relay_standby(
            NatType::Symmetric { port_stride: 2 },
            NatType::Symmetric { port_stride: 4 },
            false
        ));
        assert!(requires_relay_standby(
            NatType::UdpBlocked,
            NatType::Symmetric { port_stride: 1 },
            false
        ));
        assert!(!requires_relay_standby(
            NatType::Symmetric { port_stride: 2 },
            NatType::FullCone,
            false
        ));
    }

    #[test]
    fn cluster_key_enforcement() {
        let open = PeerRegistry::new(None);
        assert!(open.verify_cluster_key(None));
        assert!(open.verify_cluster_key(Some("anything")));

        let locked = PeerRegistry::new(Some("s3cret".into()));
        assert!(!locked.verify_cluster_key(None));
        assert!(!locked.verify_cluster_key(Some("wrong")));
        assert!(locked.verify_cluster_key(Some("s3cret")));
    }

    fn test_peer(
        device_id: &str,
        public_key_x25519: [u8; 32],
        conn_id: u64,
    ) -> (RegisteredPeer, mpsc::Receiver<SignalingMessage>) {
        let (tx, rx) = mpsc::channel(8);
        (
            RegisteredPeer {
                conn_id,
                device_id: device_id.to_string(),
                device_name: format!("{device_id}-name"),
                role: DeviceRole::WindowsHost,
                public_key_x25519,
                observed_addr: "127.0.0.1:40000".parse().expect("addr"),
                nat_type: NatType::OpenInternet,
                candidates: vec![],
                host_mac_addrs: vec![],
                last_heartbeat: Instant::now(),
                last_heartbeat_unix_ms: unix_now_millis(),
                tx,
            },
            rx,
        )
    }

    #[test]
    fn offline_record_pins_device_key_and_rejects_different_key() {
        let registry = PeerRegistry::new(None);
        let (peer, _rx) = test_peer("device-1", [1u8; 32], 10);
        registry.try_register(peer).expect("register");
        registry.unregister("device-1", 10);
        assert!(!registry.is_online("device-1"));
        let record = registry.offline_record("device-1").expect("offline record");
        assert_eq!(record.public_key_x25519, [1u8; 32]);

        // A different key cannot take over the offline device_id while the pin is retained.
        let (imposter, _rx2) = test_peer("device-1", [2u8; 32], 11);
        let reason = match registry.try_register(imposter) {
            Ok(()) => panic!("different key must be rejected while offline"),
            Err(reason) => reason,
        };
        assert_eq!(
            reason,
            "device_id already registered by another identity key"
        );
        assert!(!registry.is_online("device-1"));
        assert_eq!(
            registry
                .offline_record("device-1")
                .expect("record retained")
                .public_key_x25519,
            [1u8; 32]
        );

        // The same key may re-register and clears the offline record.
        let (legit, _rx3) = test_peer("device-1", [1u8; 32], 12);
        registry.try_register(legit).expect("same key reconnect");
        assert!(registry.is_online("device-1"));
        assert!(registry.offline_record("device-1").is_none());
    }

    #[test]
    fn offline_table_enforces_capacity_and_ttl() {
        let registry =
            PeerRegistry::with_policy(None, Duration::from_secs(5), Duration::from_millis(40), 2);
        for (idx, device_id) in ["d1", "d2"].into_iter().enumerate() {
            let conn_id = idx as u64 + 1;
            let (peer, _rx) = test_peer(device_id, [idx as u8 + 1; 32], conn_id);
            registry.try_register(peer).expect("register");
            registry.unregister(device_id, conn_id);
            std::thread::sleep(Duration::from_millis(3));
        }
        assert_eq!(registry.offline_record_count(), 2);
        assert!(registry.offline_record("d1").is_some());
        assert!(registry.offline_record("d2").is_some());

        // At capacity, a new unknown device ID is rejected fail-closed instead of evicting an
        // unexpired pin record.
        let (d3, _rx3) = test_peer("d3", [3u8; 32], 3);
        let reason = match registry.try_register(d3) {
            Ok(()) => panic!("new device must be rejected while pin table is full"),
            Err(reason) => reason,
        };
        assert_eq!(reason, "server device registry is at capacity");
        assert!(!registry.is_online("d3"));
        assert_eq!(registry.offline_record_count(), 2);
        assert!(registry.offline_record("d1").is_some());
        assert!(
            registry.offline_record("d2").is_some(),
            "unexpired pin must not be evicted at capacity"
        );

        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(registry.prune_expired_offline(), 2);
        assert_eq!(registry.offline_record_count(), 0);
        assert!(registry.offline_record("d2").is_none());

        // Once expired, the pins are gone and a different key may register.
        let (new_key, _rx) = test_peer("d2", [9u8; 32], 20);
        registry
            .try_register(new_key)
            .expect("expired pin must not block a new key");
    }

    #[test]
    fn capacity_full_rejects_churn_without_evicting_target_pin() {
        let registry =
            PeerRegistry::with_policy(None, Duration::from_secs(5), Duration::from_secs(60), 2);
        // Victim pins its device ID, then disconnects.
        let (target, _rx_target) = test_peer("target-pc", [1u8; 32], 1);
        registry.try_register(target).expect("target registers");
        registry.unregister("target-pc", 1);
        // Attacker can fill only the remaining slot with a disposable ID...
        let (disposable, _rx_d1) = test_peer("attacker-1", [2u8; 32], 2);
        registry.try_register(disposable).expect("first disposable");
        registry.unregister("attacker-1", 2);
        // ...but cannot evict the victim's pin to free a slot for more churn.
        let (disposable2, _rx_d2) = test_peer("attacker-2", [3u8; 32], 3);
        assert_eq!(
            registry.try_register(disposable2).unwrap_err(),
            "server device registry is at capacity"
        );
        // Nor can a new key claim the victim's pinned ID.
        let (imposter, _rx_bad) = test_peer("target-pc", [4u8; 32], 4);
        assert_eq!(
            registry.try_register(imposter).unwrap_err(),
            "device_id already registered by another identity key"
        );
        let record = registry.offline_record("target-pc").expect("pin retained");
        assert_eq!(record.public_key_x25519, [1u8; 32]);
        assert!(!registry.is_online("target-pc"));
        // The legitimate key can still reconnect at capacity.
        let (legit, _rx_legit) = test_peer("target-pc", [1u8; 32], 5);
        registry
            .try_register(legit)
            .expect("pinned device reconnect");
        assert!(registry.is_online("target-pc"));
        assert!(registry.offline_record("target-pc").is_none());
    }

    #[test]
    fn capacity_full_still_allows_known_device_heartbeat() {
        let registry =
            PeerRegistry::with_policy(None, Duration::from_secs(5), Duration::from_secs(60), 1);
        let (peer, _rx) = test_peer("known", [5u8; 32], 1);
        registry.try_register(peer).expect("known registers");
        let (stranger, _rx2) = test_peer("stranger", [6u8; 32], 2);
        assert_eq!(
            registry.try_register(stranger).unwrap_err(),
            "server device registry is at capacity"
        );
        assert!(registry.update_heartbeat("known", NatType::OpenInternet, Vec::new()));
        let (same, _rx3) = test_peer("known", [5u8; 32], 3);
        registry
            .try_register(same)
            .expect("same-key re-register at capacity");
        assert!(registry.is_online("known"));
    }

    #[test]
    fn concurrent_unregister_and_imposter_register_cannot_take_over_device_id() {
        use std::sync::{Arc, Barrier};

        let registry = Arc::new(PeerRegistry::with_policy(
            None,
            Duration::from_secs(5),
            Duration::from_secs(60),
            8,
        ));
        for round in 0..100u64 {
            let conn_id = 1000 + round;
            let (legit, _rx) = test_peer("racetarget", [1u8; 32], conn_id);
            registry.try_register(legit).expect("legit register");
            let barrier = Arc::new(Barrier::new(3));
            std::thread::scope(|scope| {
                let unreg_registry = Arc::clone(&registry);
                let reg_registry = Arc::clone(&registry);
                let unreg_barrier = Arc::clone(&barrier);
                let reg_barrier = Arc::clone(&barrier);
                scope.spawn(move || {
                    unreg_barrier.wait();
                    unreg_registry.unregister("racetarget", conn_id);
                });
                scope.spawn(move || {
                    reg_barrier.wait();
                    let (imposter, _rx) = test_peer("racetarget", [2u8; 32], 5000 + round);
                    let result = reg_registry.try_register(imposter);
                    assert_eq!(
                        result.unwrap_err(),
                        "device_id already registered by another identity key",
                        "different key must never register during unregister race"
                    );
                });
                barrier.wait();
            });
            assert!(!registry.is_online("racetarget"));
            assert_eq!(
                registry
                    .offline_record("racetarget")
                    .expect("pin must survive atomic unregister")
                    .public_key_x25519,
                [1u8; 32],
                "round {round}: offline pin must stay bound to the legitimate key"
            );
            let (imposter, _rx) = test_peer("racetarget", [2u8; 32], 7000 + round);
            assert!(registry.try_register(imposter).is_err());
        }
    }

    #[tokio::test]
    async fn prune_stale_closes_connection_signal_and_keeps_pin() {
        let registry = PeerRegistry::new(None);
        let (mut peer, _rx) = test_peer("stale-host", [7u8; 32], 33);
        peer.last_heartbeat = Instant::now() - Duration::from_secs(10);
        registry.try_register(peer).expect("register");
        let (closer_tx, closer_rx) = oneshot::channel::<()>();
        registry.attach_connection(33, closer_tx);

        let demoted = registry.prune_stale(Duration::from_secs(1));
        assert_eq!(demoted, vec!["stale-host".to_string()]);
        assert!(!registry.is_online("stale-host"));
        assert!(
            closer_rx.await.is_ok(),
            "prune_stale must signal the connection task to close its socket"
        );
        let record = registry
            .offline_record("stale-host")
            .expect("demoted peer moved offline");
        assert_eq!(record.public_key_x25519, [7u8; 32]);

        let (imposter, _rx2) = test_peer("stale-host", [8u8; 32], 34);
        assert!(registry.try_register(imposter).is_err());
    }

    #[test]
    fn wan_direct_wol_rejects_non_public_addresses() {
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.10",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "239.255.255.250",
            "255.255.255.255",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "198.18.0.1",
        ] {
            let parsed: IpAddr = ip.parse().expect("ipv4");
            assert!(!is_public_unicast_ip(parsed), "{ip} must be rejected");
        }
        for ip in [
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "fd12:3456::1",
            "ff02::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
            "::ffff:192.168.0.1",
            "::ffff:0:0:0",
            "::ffff:0:0:1",
            "::ffff:0:8.8.8.8",
            "2002:7f00:1::",
            "64:ff9b::a00:1",
        ] {
            let parsed: IpAddr = ip.parse().expect("ipv6");
            assert!(!is_public_unicast_ip(parsed), "{ip} must be rejected");
        }
        for ip in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
            "::ffff:8.8.8.8",
        ] {
            let parsed: IpAddr = ip.parse().expect("public");
            assert!(is_public_unicast_ip(parsed), "{ip} must be accepted");
        }
    }

    #[test]
    fn wol_resolution_validation_rejects_mixed_public_and_private_answers() {
        let public_a: SocketAddr = "1.1.1.1:9".parse().unwrap();
        let public_b: SocketAddr = "8.8.8.8:9".parse().unwrap();
        let private: SocketAddr = "192.168.1.10:9".parse().unwrap();
        // Empty resolution is rejected.
        assert!(matches!(
            validate_public_wol_targets("empty.example:9", vec![]),
            Err(SignalingError::Protocol(_))
        ));
        // All-public resolutions keep every address in order.
        let validated = validate_public_wol_targets("public.example:9", vec![public_a, public_b])
            .expect("all-public resolution");
        assert_eq!(validated, vec![public_a, public_b]);
        // One private record rejects the whole resolution, even with a public first address.
        for order in [[public_a, private], [private, public_a]] {
            let err = validate_public_wol_targets("mixed.example:9", order.to_vec())
                .expect_err("mixed resolution must be rejected");
            assert!(matches!(err, SignalingError::Protocol(_)));
        }
        // IPv4-translatable IPv6 addresses are rejected wherever they appear in the answer.
        let translatable: SocketAddr = "[::ffff:0:0:1]:9".parse().unwrap();
        assert!(matches!(
            validate_public_wol_targets("v6.example:9", vec![public_a, translatable]),
            Err(SignalingError::Protocol(_))
        ));
    }

    #[tokio::test]
    async fn resolve_and_blast_wol_rejects_non_public_targets() {
        let mac = [0xAA; 6];
        for host in [
            "127.0.0.1",
            "10.0.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "::1",
            "localhost",
        ] {
            let result = resolve_and_blast_wol(host, 9, &mac).await;
            assert!(result.is_err(), "{host} must be rejected before sending");
            if host != "localhost" {
                assert!(
                    matches!(result, Err(SignalingError::Protocol(_))),
                    "{host} must fail with a protocol rejection"
                );
            }
        }
    }

    #[tokio::test]
    async fn pin_release_rejects_open_cleartext_wrong_key_and_replayed_confirmations() {
        use crate::{ServerConfig, ServerDaemon};

        let key = rand::random::<u128>().to_string();
        for configured in [None, Some(key.clone())] {
            let mut config = ServerConfig::loopback_ephemeral();
            config.cluster_key = configured.clone();
            let daemon = ServerDaemon::start(config).await.expect("loopback daemon");
            let addr = daemon.signaling_addr();
            let registry = daemon.registry();
            let (peer, _rx) = test_peer("bound", [1; 32], 1);
            registry.try_register(peer).expect("online binding");

            let mut plain = TcpStream::connect(addr).await.expect("connect");
            write_signaling_frame(&mut plain, &SignalingMessage::BeginPinRelease)
                .await
                .expect("plaintext request");
            assert!(
                tokio::time::timeout(
                    Duration::from_secs(3),
                    read_maybe_encrypted_signaling_frame_with_flag(
                        &mut plain,
                        configured.as_deref()
                    ),
                )
                .await
                .expect("connection closed")
                .is_err()
            );
            assert!(request_pin_release(addr, "bound", " ").await.is_err());
            assert!(request_pin_release(addr, "bound", "wrong").await.is_err());
            assert!(registry.is_online("bound"));
            if configured.is_none() {
                daemon.shutdown().await;
                continue;
            }

            let mut stream = TcpStream::connect(addr).await.expect("connect");
            write_encrypted_signaling_frame(&mut stream, &SignalingMessage::BeginPinRelease, &key)
                .await
                .expect("request challenge");
            let (SignalingMessage::PinReleaseChallenge { nonce }, true) =
                read_maybe_encrypted_signaling_frame_with_flag(&mut stream, Some(&key))
                    .await
                    .expect("challenge")
            else {
                panic!("expected encrypted challenge");
            };
            let confirm = SignalingMessage::ReleaseDevicePin {
                device_id: "bound".into(),
                nonce,
            };
            write_encrypted_signaling_frame(&mut stream, &confirm, &key)
                .await
                .expect("confirm");
            assert!(matches!(
                read_maybe_encrypted_signaling_frame_with_flag(&mut stream, Some(&key)).await,
                Ok((SignalingMessage::PinReleaseAck { released: true, .. }, true))
            ));
            assert!(!registry.is_online("bound"));
            let (new_peer, _rx) = test_peer("bound", [2; 32], 2);
            registry.try_register(new_peer).expect("new binding");
            let mut replay = TcpStream::connect(addr).await.expect("reconnect");
            write_encrypted_signaling_frame(&mut replay, &SignalingMessage::BeginPinRelease, &key)
                .await
                .expect("new challenge request");
            assert!(matches!(
                read_maybe_encrypted_signaling_frame_with_flag(&mut replay, Some(&key)).await,
                Ok((SignalingMessage::PinReleaseChallenge { .. }, true))
            ));
            write_encrypted_signaling_frame(&mut replay, &confirm, &key)
                .await
                .expect("old confirmation");
            assert!(
                read_maybe_encrypted_signaling_frame_with_flag(&mut replay, Some(&key))
                    .await
                    .is_err()
            );
            assert!(registry.is_online("bound"));
            assert!(
                request_pin_release(addr, "bound", &key)
                    .await
                    .expect("release")
            );
            assert!(
                !request_pin_release(addr, "bound", &key)
                    .await
                    .expect("absent")
            );
            daemon.shutdown().await;
        }
    }

    #[test]
    fn explicit_release_device_pin_allows_rotation_and_keeps_registration_validation() {
        let registry = PeerRegistry::new(None);
        let (old, _rx) = test_peer("rotate-device", [1u8; 32], 1);
        registry.try_register(old).expect("old identity registers");
        registry.unregister("rotate-device", 1);
        assert!(registry.offline_record("rotate-device").is_some());

        // A rotated key is still rejected while the old pin exists (validation unchanged).
        let (rotated, _rx2) = test_peer("rotate-device", [2u8; 32], 2);
        assert_eq!(
            registry.try_register(rotated).unwrap_err(),
            "device_id already registered by another identity key"
        );

        // Explicit operator recovery releases the pin so the rotated key can register.
        assert!(registry.release_device_pin("rotate-device"));
        assert!(!registry.release_device_pin("rotate-device"));
        assert!(registry.offline_record("rotate-device").is_none());
        let (rotated, _rx3) = test_peer("rotate-device", [2u8; 32], 3);
        registry
            .try_register(rotated)
            .expect("rotated key registers after explicit release");
        assert!(registry.is_online("rotate-device"));

        // Releasing an online device disconnects it and the retired key is rejected afterwards.
        let (close_tx, mut close_rx) = tokio::sync::oneshot::channel();
        registry.attach_connection(3, close_tx);
        assert!(registry.release_device_pin("rotate-device"));
        assert!(close_rx.try_recv().is_ok());
        assert!(!registry.is_online("rotate-device"));
        let (old_again, _rx4) = test_peer("rotate-device", [1u8; 32], 4);
        registry
            .try_register(old_again)
            .expect("released id accepts a fresh key");
        registry.unregister("rotate-device", 4);
        let (imposter, _rx5) = test_peer("rotate-device", [3u8; 32], 5);
        assert_eq!(
            registry.try_register(imposter).unwrap_err(),
            "device_id already registered by another identity key"
        );
    }

    #[test]
    fn wake_request_authorized_enforces_keyed_encryption_off_loopback() {
        let loopback_v4: IpAddr = "127.0.0.1".parse().expect("loopback v4");
        let loopback_v6: IpAddr = "::1".parse().expect("loopback v6");
        let public_ip: IpAddr = "203.0.113.5".parse().expect("public test ip");

        assert!(wake_request_authorized(false, None, loopback_v4));
        assert!(wake_request_authorized(false, Some(""), loopback_v6));
        assert!(wake_request_authorized(true, Some("s3cret"), loopback_v4));
        assert!(!wake_request_authorized(false, None, public_ip));
        assert!(!wake_request_authorized(false, Some("s3cret"), public_ip));
        assert!(wake_request_authorized(true, Some("s3cret"), public_ip));
        assert!(!wake_request_authorized(true, Some(""), public_ip));
        assert!(!wake_request_authorized(true, Some("   "), public_ip));
        assert!(!wake_request_authorized(true, None, public_ip));
    }

    #[test]
    fn pending_wake_table_enforces_capacity_bound() {
        let registry = PeerRegistry::new(None);
        for i in 0..MAX_PENDING_WAKES as u64 {
            registry.pending_wakes.insert(
                i,
                PendingWake {
                    request_id: i,
                    requester_id: "requester".into(),
                    target_device_id: "target".into(),
                    created_at: Instant::now(),
                },
            );
        }
        assert_eq!(registry.pending_wake_count(), MAX_PENDING_WAKES);

        // Taking an entry first (as non-terminal progress reports do) can still re-insert it.
        let taken = registry.take_pending_wake(0).expect("existing wake");
        registry.add_pending_wake(taken);
        assert_eq!(registry.pending_wake_count(), MAX_PENDING_WAKES);

        // A brand-new entry at full capacity is dropped rather than growing the table.
        let overflow = MAX_PENDING_WAKES as u64 + 1;
        registry.add_pending_wake(PendingWake {
            request_id: overflow,
            requester_id: "requester".into(),
            target_device_id: "target".into(),
            created_at: Instant::now(),
        });
        assert_eq!(registry.pending_wake_count(), MAX_PENDING_WAKES);
        assert!(registry.take_pending_wake(overflow).is_none());

        // Expired entries are pruned before applying the cap, freeing room for fresh wakes.
        for mut entry in registry.pending_wakes.iter_mut() {
            if *entry.key() % 2 == 0 {
                entry.created_at = Instant::now() - Duration::from_secs(300);
            }
        }
        registry.add_pending_wake(PendingWake {
            request_id: overflow,
            requester_id: "requester".into(),
            target_device_id: "target".into(),
            created_at: Instant::now(),
        });
        assert!(registry.pending_wake_count() < MAX_PENDING_WAKES);
        assert!(registry.take_pending_wake(overflow).is_some());
    }
}
