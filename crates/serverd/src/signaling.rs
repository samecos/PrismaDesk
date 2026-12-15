//! Signaling & rendezvous coordinator (TCP, default `:21116`).
//!
//! Responsibilities:
//!
//! * Device registry — online `WindowsHost` / `ControllerClient` / `LanWakeBuddy` peers with an
//!   async push channel, last heartbeat, X25519 public key, NAT type, endpoint candidates and MAC
//!   addresses; last-seen metadata is retained for offline hosts.
//! * **Simultaneous hole-punch coordination** — a `ConnectRequest` makes the server push
//!   `PunchCoordinate` to *both* peers at the same instant (plus an optional pre-allocated relay
//!   ticket) so their UDP punch bursts cross the NATs within the same millisecond.
//! * **Cold-boot wake orchestration** — dispatches `BuddyExecuteWol` to an always-on LAN
//!   `prismadesk-wake-buddy`, blasts WAN-direct WoL itself, and relays `WakeProgressReport`s back
//!   to the waiting client (emitting `HostServiceOnline` automatically once the host registers).

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dashmap::DashMap;
use rand::Rng;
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
pub const PENDING_WAKE_TTL: Duration = Duration::from_secs(120);

#[inline]
fn constant_time_bytes_eq(expected: &[u8], actual: &[u8]) -> bool {
    let len_diff = expected.len() ^ actual.len();
    let mut byte_diff = 0u8;
    for i in 0..expected.len() {
        let rhs = actual.get(i).copied().unwrap_or(0xFF);
        byte_diff |= expected[i] ^ rhs;
    }
    (std::hint::black_box(len_diff) | (std::hint::black_box(byte_diff) as usize)) == 0
}

#[derive(Debug, thiserror::Error)]
pub enum SignalingError {
    #[error("device must send Register before {0}")]
    NotRegistered(&'static str),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("net error: {0}")]
    Net(#[from] NetError),
    #[error("protocol error: {0}")]
    Protocol(String),
}

/// A connected, registered device.
pub struct RegisteredPeer {
    pub conn_id: u64,
    pub device_id: String,
    pub device_name: String,
    pub role: DeviceRole,
    pub public_key_x25519: [u8; 32],
    pub observed_addr: SocketAddr,
    pub nat_type: NatType,
    pub candidates: Vec<EndpointCandidate>,
    pub host_mac_addrs: Vec<[u8; 6]>,
    pub last_heartbeat: Instant,
    pub last_heartbeat_unix_ms: u64,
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
#[derive(Debug, Clone)]
pub struct PeerSnapshot {
    pub device_id: String,
    pub device_name: String,
    pub role: DeviceRole,
    pub public_key_x25519: [u8; 32],
    pub nat_type: NatType,
    pub candidates: Vec<EndpointCandidate>,
    pub host_mac_addrs: Vec<[u8; 6]>,
    pub observed_addr: SocketAddr,
    pub last_heartbeat_unix_ms: u64,
}

/// Last-seen metadata retained for a device that is currently offline.
#[derive(Debug, Clone)]
pub struct OfflineRecord {
    pub device_id: String,
    pub device_name: String,
    pub role: DeviceRole,
    pub nat_type: NatType,
    pub candidates: Vec<EndpointCandidate>,
    pub host_mac_addrs: Vec<[u8; 6]>,
    pub last_seen_unix_secs: u64,
}

/// A cold-boot wake request awaiting progress reports.
#[derive(Debug, Clone)]
pub struct PendingWake {
    pub request_id: u64,
    pub requester_id: String,
    pub target_device_id: String,
    pub created_at: Instant,
}

/// Central device registry shared by every signaling connection.
pub struct PeerRegistry {
    online: DashMap<String, RegisteredPeer>,
    offline: DashMap<String, OfflineRecord>,
    pending_wakes: DashMap<u64, PendingWake>,
    cluster_key: Option<String>,
    next_conn_id: AtomicU64,
}

impl PeerRegistry {
    pub fn new(cluster_key: Option<String>) -> Self {
        Self {
            online: DashMap::new(),
            offline: DashMap::new(),
            pending_wakes: DashMap::new(),
            cluster_key,
            next_conn_id: AtomicU64::new(1),
        }
    }

    pub fn cluster_key(&self) -> Option<&str> {
        self.cluster_key.as_deref()
    }

    /// `true` when no cluster key is configured, or when `provided` matches it in constant time.
    pub fn verify_cluster_key(&self, provided: Option<&str>) -> bool {
        match (&self.cluster_key, provided) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(expected), Some(actual)) => {
                constant_time_bytes_eq(expected.as_bytes(), actual.as_bytes())
            }
        }
    }

    pub fn next_conn_id(&self) -> u64 {
        self.next_conn_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Atomically registers an online peer while defending against Device ID hijacking:
    /// rejects an imposter `Register` if `device_id` is currently online with a different
    /// `public_key_x25519` and an open signaling channel (`!existing.tx.is_closed()`),
    /// while allowing the *same* `public_key_x25519` to reconnect and replace its stale socket.
    pub fn try_register(&self, peer: RegisteredPeer) -> Result<(), &'static str> {
        let device_id = peer.device_id.clone();
        match self.online.entry(device_id.clone()) {
            dashmap::mapref::entry::Entry::Occupied(mut occ) => {
                let existing = occ.get();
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

    /// Snapshot of an online peer.
    pub fn snapshot(&self, device_id: &str) -> Option<PeerSnapshot> {
        self.online.get(device_id).map(|peer| peer.snapshot())
    }

    /// `true` when the device currently has a live signaling connection.
    pub fn is_online(&self, device_id: &str) -> bool {
        self.online.contains_key(device_id)
    }

    /// Number of online devices.
    pub fn online_count(&self) -> usize {
        self.online.len()
    }

    /// Device IDs of every online `LanWakeBuddy`.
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
    pub fn last_seen_unix_secs(&self, device_id: &str) -> Option<u64> {
        self.offline.get(device_id).map(|r| r.last_seen_unix_secs)
    }

    /// Last-seen metadata for an offline device.
    pub fn offline_record(&self, device_id: &str) -> Option<OfflineRecord> {
        self.offline.get(device_id).map(|r| r.clone())
    }

    /// Refreshes heartbeat timestamp / NAT / candidates. Returns `false` when unknown.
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
    pub fn add_pending_wake(&self, wake: PendingWake) {
        if !self.pending_wakes.is_empty() {
            let _ = self.prune_expired_wakes(PENDING_WAKE_TTL);
        }
        self.pending_wakes.insert(wake.request_id, wake);
    }

    /// Removes pending cold-boot wake requests older than `ttl` so memory never grows unboundedly.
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
    pub fn prune_stale(&self, timeout: Duration) -> Vec<String> {
        let _ = self.prune_expired_wakes(PENDING_WAKE_TTL);
        let stale: Vec<String> = self
            .online
            .iter()
            .filter(|entry| entry.value().last_heartbeat.elapsed() > timeout)
            .map(|entry| entry.key().clone())
            .collect();

        for device_id in &stale {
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

fn unix_now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn unix_now_secs() -> u64 {
    unix_now_millis() / 1000
}

/// `true` when a relay hot-standby ticket must be allocated for this NAT pair.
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

struct ConnState {
    conn_id: u64,
    device_id: Option<String>,
    peer_addr: SocketAddr,
    tx: mpsc::Sender<SignalingMessage>,
}

enum ConnAction {
    Continue,
    Close,
}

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
    let conn_encrypted = Arc::new(AtomicBool::new(false));
    let writer_encrypted = Arc::clone(&conn_encrypted);
    let writer_psk = registry.cluster_key().map(|s| s.to_string());

    let writer_task = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            let res = if writer_encrypted.load(Ordering::Acquire) {
                if let Some(psk) = writer_psk.as_deref() {
                    write_encrypted_signaling_frame(&mut writer, &msg, psk).await
                } else {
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

    if let Some(device_id) = state.device_id.clone() {
        registry.unregister(&device_id, conn_id);
    }
    drop(state);
    drop(tx);
    let _ = writer_task.await;
}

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
            let (session_id, punch_token) = {
                let mut rng = rand::thread_rng();
                (rng.r#gen::<u64>() | 1, rng.r#gen::<u64>() | 1)
            };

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

            let request_id = rand::thread_rng().r#gen::<u64>() | 1;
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
            let Some(pending) = registry.take_pending_wake(request_id) else {
                debug!(request_id, "progress report for unknown wake request");
                return Ok(ConnAction::Continue);
            };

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
