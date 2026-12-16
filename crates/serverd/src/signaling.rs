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
//! * **Cold-boot wake orchestration** — dispatches `BuddyExecuteWol` to an always-on LAN
//!   `prismadesk-wake-buddy`, blasts WAN-direct WoL itself, and relays `WakeProgressReport`s back
//!   to the waiting client (emitting `HostServiceOnline` automatically once the host registers).
//!
//! # Connection and security model
//!
//! Each accepted TCP connection is framed as length-prefixed bincode `SignalingMessage`s using
//! the helpers in `prismadesk_net::signaling_framing`. The connection starts with no device
//! identity; a successful `Register` binds it to one `device_id`, and later messages must name
//! that registered ID. A device ID that is currently online with an open channel cannot be taken
//! over by a different X25519 identity key.
//!
//! When a cluster key is configured, every inbound frame must be encrypted with the key (derived
//! into a ChaCha20-Poly1305 key by the framing layer); cleartext frames close the connection.
//! Outbound frames are encrypted once an encrypted inbound frame has been observed, and are
//! otherwise sent in cleartext (only possible on unkeyed deployments).
//!
//! Server-originated messages (`RegisterAck`, `HeartbeatAck`, `PunchCoordinate`,
//! `PeerOffline`, `BuddyExecuteWol`) are rejected if a client sends them. The server never sees
//! media: payload confidentiality is provided end-to-end by the peers' session encryption; the
//! server only exchanges public keys, candidates and relay tickets.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dashmap::DashMap;
use rand::RngExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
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
/// Created by [`PeerRegistry::unregister`] and removed when the device registers again. The
/// stored last-seen time answers `PeerOffline`; the remaining fields are exposed through
/// [`PeerRegistry::offline_record`].
#[derive(Debug, Clone)]
pub struct OfflineRecord {
    /// Device identifier.
    pub device_id: String,
    /// Human-readable device name.
    pub device_name: String,
    /// Device role.
    pub role: DeviceRole,
    /// Last known NAT type.
    pub nat_type: NatType,
    /// Last known candidate endpoints.
    pub candidates: Vec<EndpointCandidate>,
    /// Last known host NIC MAC addresses.
    pub host_mac_addrs: Vec<[u8; 6]>,
    /// Wall-clock seconds since the Unix epoch when the device disconnected.
    pub last_seen_unix_secs: u64,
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
/// All maps are concurrent `DashMap`s keyed by `device_id` (online/offline) or `request_id`
/// (pending wakes). Methods take no async locks and never hold a map guard across an await; the
/// only await is [`PeerRegistry::push`], which clones the sender first.
pub struct PeerRegistry {
    // Currently connected devices, keyed by device_id.
    online: DashMap<String, RegisteredPeer>,
    // Last-seen metadata for disconnected devices, keyed by device_id.
    offline: DashMap<String, OfflineRecord>,
    // Wake requests tracking progress reports, keyed by request_id.
    pending_wakes: DashMap<u64, PendingWake>,
    // Optional deployment access key; `None` disables both Register gating and frame encryption.
    cluster_key: Option<String>,
    // Monotonic connection identifier source, starting at 1.
    next_conn_id: AtomicU64,
}

impl PeerRegistry {
    /// Creates an empty registry, optionally enforcing `cluster_key` on registration.
    pub fn new(cluster_key: Option<String>) -> Self {
        Self {
            online: DashMap::new(),
            offline: DashMap::new(),
            pending_wakes: DashMap::new(),
            cluster_key,
            next_conn_id: AtomicU64::new(1),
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

    /// Atomically registers an online peer while defending against Device ID hijacking:
    /// rejects an imposter `Register` if `device_id` is currently online with a different
    /// `public_key_x25519` and an open signaling channel (`!existing.tx.is_closed()`),
    /// while allowing the *same* `public_key_x25519` to reconnect and replace its stale socket.
    ///
    /// The occupied check is atomic per `device_id` via the `DashMap` entry API, so two
    /// concurrent registrations cannot both pass the identity check. A previous offline record
    /// for the device is removed on success.
    ///
    /// # Errors
    ///
    /// Returns a static reason string when a different identity key owns the device ID on a live
    /// signaling channel.
    pub fn try_register(&self, peer: RegisteredPeer) -> Result<(), &'static str> {
        let device_id = peer.device_id.clone();
        // Hold the shard lock across check-and-insert so the identity decision is atomic.
        match self.online.entry(device_id.clone()) {
            dashmap::mapref::entry::Entry::Occupied(mut occ) => {
                let existing = occ.get();
                // Reconnects with the same key are allowed; a closed old channel is treated as
                // stale and also allows replacement by a different key.
                let same_identity = constant_time_bytes_eq(
                    &existing.public_key_x25519,
                    &peer.public_key_x25519,
                );
                if !same_identity && !existing.tx.is_closed() {
                    return Err("device_id already registered by another identity key");
                }
                info!(
                    device_id = %peer.device_id,
                    device_name = %peer.device_name,
                    role = ?peer.role,
                    observed = %peer.observed_addr,
                    candidates = peer.candidates.len(),
                    "device re-registered (replaced previous connection)"
                );
                occ.insert(peer);
            }
            dashmap::mapref::entry::Entry::Vacant(vac) => {
                info!(
                    device_id = %peer.device_id,
                    device_name = %peer.device_name,
                    role = ?peer.role,
                    observed = %peer.observed_addr,
                    candidates = peer.candidates.len(),
                    "device registered"
                );
                vac.insert(peer);
            }
        }
        self.offline.remove(&device_id);
        Ok(())
    }

    /// Inserts (or replaces) an online peer.
    ///
    /// Unlike [`PeerRegistry::try_register`], this performs no identity-key check and silently
    /// overwrites any existing registration for `peer.device_id`. It also clears any offline
    /// record for the device.
    pub fn register(&self, peer: RegisteredPeer) {
        info!(
            device_id = %peer.device_id,
            device_name = %peer.device_name,
            role = ?peer.role,
            observed = %peer.observed_addr,
            candidates = peer.candidates.len(),
            "device registered"
        );
        self.offline.remove(&peer.device_id);
        self.online.insert(peer.device_id.clone(), peer);
    }

    /// Removes a peer if (and only if) it is still owned by `conn_id`, remembering its metadata.
    ///
    /// The connection-ownership check prevents a stale connection's cleanup from deleting a
    /// newer registration that replaced it. On removal, the peer's metadata is moved into the
    /// offline table with the current wall-clock time; if the device re-registered between the
    /// check and the removal, the newer entry is removed instead (last writer wins).
    pub fn unregister(&self, device_id: &str, conn_id: u64) {
        let removed = match self.online.get(device_id) {
            Some(entry) if entry.conn_id == conn_id => true,
            _ => false,
        };
        if !removed {
            return;
        }
        if let Some((_, peer)) = self.online.remove(device_id) {
            info!(device_id = %peer.device_id, "device disconnected");
            self.offline.insert(
                peer.device_id.clone(),
                OfflineRecord {
                    device_id: peer.device_id,
                    device_name: peer.device_name,
                    role: peer.role,
                    nat_type: peer.nat_type,
                    candidates: peer.candidates,
                    host_mac_addrs: peer.host_mac_addrs,
                    last_seen_unix_secs: unix_now_secs(),
                },
            );
        }
    }

    /// Snapshot of an online peer, or `None` when the device is offline or unknown.
    pub fn snapshot(&self, device_id: &str) -> Option<PeerSnapshot> {
        self.online.get(device_id).map(|peer| peer.snapshot())
    }

    /// `true` when the device currently has a live signaling connection.
    pub fn is_online(&self, device_id: &str) -> bool {
        self.online.contains_key(device_id)
    }

    /// Number of currently online devices (all roles).
    pub fn online_count(&self) -> usize {
        self.online.len()
    }

    /// Device IDs of every online `LanWakeBuddy`, sorted lexicographically.
    ///
    /// Also attached to `PeerOffline` responses for offline targets.
    pub fn online_wake_buddies(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .online
            .iter()
            .filter(|entry| entry.value().role == DeviceRole::LanWakeBuddy)
            .map(|entry| entry.key().clone())
            .collect();
        ids.sort();
        ids
    }

    /// Last-seen unix timestamp (seconds) for a device that is currently offline.
    ///
    /// Returns `None` when the device has no offline record (for example, a device that was
    /// never seen or is currently online).
    pub fn last_seen_unix_secs(&self, device_id: &str) -> Option<u64> {
        self.offline.get(device_id).map(|r| r.last_seen_unix_secs)
    }

    /// Last-seen metadata for an offline device.
    pub fn offline_record(&self, device_id: &str) -> Option<OfflineRecord> {
        self.offline.get(device_id).map(|r| r.clone())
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
        match self.online.get_mut(device_id) {
            Some(mut peer) => {
                peer.nat_type = nat_type;
                peer.candidates = candidates;
                peer.last_heartbeat = Instant::now();
                peer.last_heartbeat_unix_ms = unix_now_millis();
                true
            }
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
        let tx = match self.online.get(device_id) {
            Some(peer) => peer.tx.clone(),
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
    /// `request_id` is replaced.
    pub fn add_pending_wake(&self, wake: PendingWake) {
        if !self.pending_wakes.is_empty() {
            let _ = self.prune_expired_wakes(PENDING_WAKE_TTL);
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

    /// Demotes peers that stopped sending heartbeats and expires old pending wakes; returns the demoted device ids.
    ///
    /// Online peers whose `last_heartbeat` is older than `timeout` are unregistered through
    /// [`PeerRegistry::unregister`], which moves them into the offline table. Pending wakes are
    /// pruned with [`PENDING_WAKE_TTL`] regardless of `timeout`. The returned list is the
    /// snapshot of stale device IDs before demotion.
    pub fn prune_stale(&self, timeout: Duration) -> Vec<String> {
        let _ = self.prune_expired_wakes(PENDING_WAKE_TTL);
        let stale: Vec<String> = self
            .online
            .iter()
            .filter(|entry| entry.value().last_heartbeat.elapsed() > timeout)
            .map(|entry| entry.key().clone())
            .collect();

        for device_id in &stale {
            // Look up the connection that timed out so only that owner is demoted.
            let conn_id = match self.online.get(device_id) {
                Some(peer) => peer.conn_id,
                None => continue,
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
    let hostile = |nat: NatType| {
        matches!(
            nat,
            NatType::UdpBlocked | NatType::Symmetric { .. }
        )
    };
    hostile(requester) && hostile(host)
}

/// Accept loop for the signaling listener.
///
/// Each accepted connection disables Nagle's algorithm (`TCP_NODELAY`) because signaling frames
/// are latency-sensitive, then runs `handle_connection` in its own task. Accept errors are
/// logged and retried after a 50 ms pause. The task returns when the shutdown watch flips to
/// `true` or its sender is dropped; existing connections observe the same shutdown watch and
/// terminate on their own.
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
/// The socket is split into a reader loop and a writer task connected by a bounded
/// [`PUSH_QUEUE_DEPTH`] frame queue. Inbound frames are decoded with
/// `read_maybe_encrypted_signaling_frame_with_flag`; on a keyed cluster, any cleartext frame
/// terminates the connection. Once an encrypted inbound frame has been seen, the shared
/// `conn_encrypted` flag is latched so the writer task encrypts outbound frames too.
///
/// On exit, a registered device ID is unregistered (moving it to the offline table) and the
/// queue sender is dropped so the writer task finishes before this function returns.
async fn handle_connection(
    stream: TcpStream,
    peer_addr: SocketAddr,
    registry: Arc<PeerRegistry>,
    relay: Arc<RelayManager>,
    mut shutdown: watch::Receiver<bool>,
) {
    let conn_id = registry.next_conn_id();
    let (mut reader, mut writer) = stream.into_split();
    let (tx, mut rx) = mpsc::channel::<SignalingMessage>(PUSH_QUEUE_DEPTH);
    // Latched to `true` once an encrypted inbound frame is seen; shared with the writer task.
    let conn_encrypted = Arc::new(AtomicBool::new(false));
    let writer_encrypted = Arc::clone(&conn_encrypted);
    // Snapshot of the cluster key used to encrypt outbound frames; `None` means cleartext mode.
    let writer_psk = registry.cluster_key().map(|s| s.to_string());

    let writer_task = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            let res = if writer_encrypted.load(Ordering::Acquire) {
                if let Some(psk) = writer_psk.as_deref() {
                    write_encrypted_signaling_frame(&mut writer, &msg, psk).await
                } else {
                    // No key configured: the cluster never sends encrypted frames in this mode,
                    // so fall back to plaintext framing.
                    write_signaling_frame(&mut writer, &msg).await
                }
            } else {
                write_signaling_frame(&mut writer, &msg).await
            };
            if let Err(err) = res {
                debug!(error = %err, "signaling write failed");
                break;
            }
        }
    });

    let mut state = ConnState {
        conn_id,
        device_id: None,
        peer_addr,
        tx: tx.clone(),
    };

    loop {
        let frame = tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
                continue;
            }
            frame = read_maybe_encrypted_signaling_frame_with_flag(&mut reader, registry.cluster_key()) => frame,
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

        match handle_message(msg, &mut state, &registry, &relay).await {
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
    // Release the state's sender clone and the local sender so the writer task sees the channel
    // close and exits; await it so the write half is fully dropped before returning.
    drop(state);
    drop(tx);
    let _ = writer_task.await;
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
    state: &mut ConnState,
    registry: &Arc<PeerRegistry>,
    relay: &Arc<RelayManager>,
) -> Result<ConnAction, SignalingError> {
    match msg {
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
            let registered = state.device_id.clone().ok_or(SignalingError::NotRegistered(
                "Heartbeat",
            ))?;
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
            let registered = state.device_id.clone().ok_or(SignalingError::NotRegistered(
                "ConnectRequest",
            ))?;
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
                    pushed_requester, pushed_host, "failed to deliver PunchCoordinate to both peers"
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
                        // single Magic Packet to the first resolved address.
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

                    WakeMethod::SmartPlugWebhook { entity_or_topic, .. } => {
                        // The signaling server deliberately owns no HTTP client: smart-plug
                        // webhooks are executed by a LAN `prismadesk-wake-buddy`
                        // (`prismadesk-wake-buddy webhook ...`) so credentials never leave the LAN.
                        report(
                            registry,
                            &registered,
                            request_id,
                            &target_device_id,
                            WakeStage::Failed,
                            format!(
                                "smart-plug webhook ({entity_or_topic}) must be executed by a LAN \
                                 wake-buddy; server-side dispatch is intentionally unsupported"
                            ),
                        )
                        .await;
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
        | SignalingMessage::HeartbeatAck { .. }
        | SignalingMessage::PunchCoordinate { .. }
        | SignalingMessage::PeerOffline { .. }
        | SignalingMessage::BuddyExecuteWol { .. } => Err(SignalingError::Protocol(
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

/// Resolves `ddns_host:port` and blasts a 102-byte Magic Packet from the server itself
/// (Strategy 2: WAN-direct WoL through a router port-forward + static ARP binding).
///
/// Only the first address returned by DNS resolution is used; the server does not retry other
/// A/AAAA records or resend the packet.
///
/// # Errors
///
/// Returns [`SignalingError::Io`] if DNS resolution fails, [`SignalingError::Protocol`] if the
/// host resolves to no addresses, and [`SignalingError::Net`] if sending the Magic Packet fails.
pub async fn resolve_and_blast_wol(
    ddns_host: &str,
    port: u16,
    target_mac: &[u8; 6],
) -> Result<SocketAddr, SignalingError> {
    let target = format!("{ddns_host}:{port}");
    let mut addrs = tokio::net::lookup_host(&target).await?;
    let addr = addrs
        .next()
        .ok_or_else(|| SignalingError::Protocol(format!("{target} resolved to no addresses")))?;
    send_wol_magic_packet(target_mac, addr).await?;
    Ok(addr)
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
}
