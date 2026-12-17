//! Lifecycle of the host side: signaling registration, hole-punch rendezvous and the
//! direct-LAN listener.
//!
//! In strict asymmetric `ControllerOnly` mode (`allow_incoming == false`), `HostAgent` spawns
//! **zero** inbound UDP listeners and **zero** signaling registrations, guaranteeing that remote
//! machines cannot connect to or control the operator workstation.
//!
//! When hosting is explicitly enabled (`allow_incoming == true`), two ways in exist for a peer:
//! - **Direct LAN**: a UDP listener on a fixed port. The peer learns the port from the discovery
//!   beacon and opens the session itself; no server is involved.
//! - **Cluster**: registration with `prismadesk-serverd`; the server pushes a `PunchCoordinate`
//!   for every peer that asks, and both sides punch / fall back to the relay.
//!
//! [`HostAgent::start`] is the entry point. It spawns Tokio tasks on the supplied runtime: an
//! event pump that applies [`HostEvent`]s to the shared [`HostStatus`], the cluster loop (when a
//! `ServerClusterConfig` is given) and the direct-LAN listener. Each accepted connection is handed
//! to `host::session::run` as its own task. [`HostAgent::stop`] (also called from `Drop`) sets the
//! stop flag and aborts those tasks.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use parking_lot::Mutex;
use prismadesk_net::{
    DeviceIdentity, HybridSessionTransport, SessionCipher, discover_local_interface_candidates,
    probe_nat_and_reflexive_candidates, read_maybe_encrypted_signaling_frame,
    respond_host_ephemeral_handshake_datagram, write_signaling_frame_auto,
};
use prismadesk_proto::{
    ChannelKind, DeviceRole, EndpointCandidate, NatType, RelayAllocation, ServerClusterConfig,
    SignalingMessage, TransportTier, WireHeader,
};
use tokio::net::{TcpStream, UdpSocket, lookup_host};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use super::HostSettings;
use super::session::{
    BackendFactory, DatagramSource, SessionParams, direct_lan_psk, run as run_session,
};

/// Concurrent direct-LAN sessions one instance accepts.
///
/// Additional handshakes and new legacy-PSK sessions are dropped until a slot frees up (closed
/// session entries are pruned once per second).
const MAX_DIRECT_SESSIONS: usize = 4;
/// Interval between `Heartbeat` messages sent to the signaling server.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
/// Timeout for the STUN NAT probe run on a freshly bound session socket.
const STUN_PROBE_TIMEOUT: Duration = Duration::from_millis(800);
/// Number of hole-punch rounds passed to `start_punch_and_relay_race`.
const HOLE_PUNCH_ROUNDS: usize = 5;
/// Delay between hole-punch rounds.
const HOLE_PUNCH_INTERVAL: Duration = Duration::from_millis(30);

/// Events emitted by host tasks that update [`HostStatus`].
///
/// They are sent over an unbounded channel to the event-pump task spawned by
/// [`HostAgent::start`], which calls `apply_event` under the status lock.
#[derive(Debug, Clone)]
pub enum HostEvent {
    /// A session task started; `peer` is the initial peer hint and `via` is `lan` or `cluster`.
    ///
    /// Fields: `session_id` is the wire session id, `peer` a temporary label (`lan:<addr>` or the
    /// peer device id from signaling), and `via` the transport that created the session.
    SessionStarted {
        session_id: u64,
        peer: String,
        via: &'static str,
    },
    /// The peer passed `Authenticate`; `peer_device_id` replaces the stored session's peer label.
    SessionAuthenticated {
        session_id: u64,
        peer_device_id: String,
    },
    /// A session task finished and should be removed from [`HostStatus::sessions`].
    ///
    /// `reason` is `"closed"` on a normal end or the error string that ended the session.
    SessionEnded {
        session_id: u64,
        reason: String,
    },
}

/// One peer currently controlling this machine.
#[derive(Debug, Clone)]
pub struct InboundSession {
    /// Wire session identifier of the inbound connection.
    pub session_id: u64,
    /// Peer label: `lan:<addr>` for direct-LAN sessions until authentication, a peer device id
    /// for cluster sessions, replaced by the authenticated `peer_device_id` once known.
    pub peer: String,
    /// Transport that created the session: `lan` or `cluster`.
    pub via: &'static str,
    /// Seconds since the Unix epoch when the session started.
    pub since_unix: u64,
}

/// Snapshot of the host side for the UI.
///
/// Shared as `Arc<parking_lot::Mutex<HostStatus>>` between the UI, the event pump and the
/// signaling / direct-LAN tasks.
#[derive(Debug, Clone, Default)]
pub struct HostStatus {
    /// Whether the cluster signaling registration is currently active.
    pub registered: bool,
    /// Signaling endpoint the host registered with, if any.
    pub signaling: Option<String>,
    /// Most recent signaling or LAN-listener error message, if any.
    pub last_error: Option<String>,
    /// Whether the direct-LAN UDP listener is bound and running.
    pub direct_listening: bool,
    /// Bound direct-LAN port; `0` when not listening.
    pub direct_port: u16,
    /// NAT type detected by the latest STUN probe on a session socket, if any.
    pub nat: Option<NatType>,
    /// Live inbound sessions.
    pub sessions: Vec<InboundSession>,
}

/// Handle to the running host tasks.
///
/// Stopping it sets the stop flag and aborts the event pump, the cluster signaling loop and the
/// direct-LAN listener. Aborting the listener drops its session routing channels, which ends
/// direct-LAN session tasks; cluster session tasks are detached and end on their own when the
/// peer leaves or goes silent.
pub struct HostAgent {
    /// Cooperative stop flag checked by the background loops.
    stop: Arc<AtomicBool>,
    /// Join handles aborted by `stop` (event pump, cluster loop, direct listener).
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl HostAgent {
    /// Starts the host lifecycle tasks on `rt` and returns a handle that stops them on drop.
    ///
    /// When `allow_incoming` is false (strict `ControllerOnly` mode), no task is spawned, no
    /// socket is bound and `status` is reset to [`HostStatus::default`]. Otherwise this spawns the
    /// event pump, the cluster signaling loop when `cluster` is `Some`, and the direct-LAN
    /// listener on `direct_port` (`0` binds an ephemeral port).
    ///
    /// `identity` is the host's long-term X25519 identity used for direct-LAN handshakes and
    /// cluster session keys; `backend` is invoked once per session on its media thread.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        rt: &tokio::runtime::Handle,
        settings: Arc<HostSettings>,
        cluster: Option<ServerClusterConfig>,
        identity: DeviceIdentity,
        allow_incoming: bool,
        direct_port: u16,
        status: Arc<Mutex<HostStatus>>,
        backend: BackendFactory,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let mut tasks = Vec::new();

        if !allow_incoming {
            // Strict Asymmetric Operator Mode: zero inbound listeners, zero host signaling registration.
            *status.lock() = HostStatus::default();
            return Self {
                stop,
                tasks: Mutex::new(tasks),
            };
        }

        let (events_tx, mut events_rx) = mpsc::unbounded_channel::<HostEvent>();
        {
            let status = Arc::clone(&status);
            tasks.push(rt.spawn(async move {
                while let Some(event) = events_rx.recv().await {
                    apply_event(&status, event);
                }
            }));
        }

        if let Some(cluster) = cluster {
            tasks.push(rt.spawn(cluster_loop(
                settings.clone(),
                cluster,
                identity.clone(),
                status.clone(),
                events_tx.clone(),
                backend.clone(),
                stop.clone(),
            )));
        }
        tasks.push(rt.spawn(direct_loop(
            settings,
            identity,
            direct_port,
            status,
            events_tx,
            backend,
            stop.clone(),
        )));

        Self {
            stop,
            tasks: Mutex::new(tasks),
        }
    }

    /// Signals the loops to stop and aborts every spawned task.
    ///
    /// Idempotent: the task vector is drained, so later calls only reset the stop flag.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        for task in self.tasks.lock().drain(..) {
            task.abort();
        }
    }
}

impl Drop for HostAgent {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Applies one [`HostEvent`] to `status` under the status lock.
///
/// `SessionStarted` replaces an existing entry with the same session id and stamps `since_unix`;
/// `SessionAuthenticated` updates the peer label; `SessionEnded` removes the entry.
fn apply_event(status: &Mutex<HostStatus>, event: HostEvent) {
    let mut st = status.lock();
    match event {
        HostEvent::SessionStarted {
            session_id,
            peer,
            via,
        } => {
            st.sessions.retain(|s| s.session_id != session_id);
            st.sessions.push(InboundSession {
                session_id,
                peer,
                via,
                since_unix: now_unix(),
            });
        }
        HostEvent::SessionAuthenticated {
            session_id,
            peer_device_id,
        } => {
            if let Some(session) = st.sessions.iter_mut().find(|s| s.session_id == session_id) {
                session.peer = peer_device_id;
            }
        }
        HostEvent::SessionEnded { session_id, reason } => {
            debug!(session_id, %reason, "removing finished session from host status");
            st.sessions.retain(|s| s.session_id != session_id);
        }
    }
}

/// Keeps the cluster signaling connection alive until `stop` is set.
///
/// Runs `cluster_once` in a loop, recording failures in [`HostStatus`] and reconnecting with
/// exponential backoff that starts at 2 s, doubles per attempt up to 30 s and resets to 2 s after
/// a clean return. The wait between attempts polls `stop` every 250 ms so shutdown is prompt.
async fn cluster_loop(
    settings: Arc<HostSettings>,
    cluster: ServerClusterConfig,
    identity: DeviceIdentity,
    status: Arc<Mutex<HostStatus>>,
    events: mpsc::UnboundedSender<HostEvent>,
    backend: BackendFactory,
    stop: Arc<AtomicBool>,
) {
    let mut backoff = Duration::from_secs(2);
    while !stop.load(Ordering::Relaxed) {
        match cluster_once(&settings, &cluster, &identity, &status, &events, &backend, &stop).await {
            Ok(()) => backoff = Duration::from_secs(2),
            Err(err) => {
                let mut st = status.lock();
                st.registered = false;
                st.last_error = Some(format!("信令服务器: {err}"));
                warn!(server = %cluster.signaling_endpoint, "signaling connection lost: {err}");
            }
        }
        let deadline = tokio::time::Instant::now() + backoff;
        while tokio::time::Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
    status.lock().registered = false;
}

/// Collects the MAC addresses advertised in signaling `Register` so controllers can send
/// Wake-on-LAN magic packets to this host later.
///
/// Windows forwards the standalone host's adapter enumeration (`prismadesk-host` is linked on
/// Windows targets only); other platforms report no MAC addresses. Failures degrade to an empty
/// list.
fn register_mac_addresses() -> Vec<[u8; 6]> {
    #[cfg(windows)]
    {
        prismadesk_host::local_mac_addresses()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// Runs one signaling connection lifetime and returns when `stop` is set or the connection
/// fails.
///
/// Binds a fresh UDP socket (STUN-probed when both STUN endpoints resolve), connects to
/// `cluster.signaling_endpoint`, and sends `Register` (encrypted when the cluster has an access
/// key) with the socket's candidates. After `RegisterAck` it exchanges `Heartbeat` messages and
/// handles `PunchCoordinate`: each coordinate starts a cluster session that takes over the
/// current socket, after which a fresh socket is probed and announced so the next peer can reach
/// the host.
///
/// # Errors
///
/// Returns an error string on socket bind, TCP connect, registration rejection, session key
/// derivation, or heartbeat / signaling read-write failure.
async fn cluster_once(
    settings: &Arc<HostSettings>,
    cluster: &ServerClusterConfig,
    identity: &DeviceIdentity,
    status: &Arc<Mutex<HostStatus>>,
    events: &mpsc::UnboundedSender<HostEvent>,
    backend: &BackendFactory,
    stop: &Arc<AtomicBool>,
) -> Result<(), String> {
    let stun = match (
        resolve(&cluster.stun_primary).await,
        resolve(&cluster.stun_secondary).await,
    ) {
        (Some(primary), Some(secondary)) => Some((primary, secondary)),
        _ => None,
    };
    let (mut socket, mut nat, mut candidates) = probe_socket(settings, stun).await?;

    let mut tcp = TcpStream::connect(&cluster.signaling_endpoint)
        .await
        .map_err(|e| format!("connect {}: {e}", cluster.signaling_endpoint))?;
    let _ = tcp.set_nodelay(true);
    let sig_key = cluster.cluster_access_key.as_deref();
    write_signaling_frame_auto(
        &mut tcp,
        &SignalingMessage::Register {
            device_id: settings.device_id.clone(),
            device_name: settings.device_name.clone(),
            // `DeviceRole` has no macOS variant and the role is not used for authorization;
            // reusing the host role keeps the wire enum (and so serverd) unchanged.
            role: DeviceRole::WindowsHost,
            cluster_key: cluster.cluster_access_key.clone(),
            public_key_x25519: identity.public_bytes(),
            nat_type: nat,
            candidates: candidates.clone(),
            host_mac_addrs: register_mac_addresses(),
        },
        sig_key,
    )
    .await
    .map_err(|e| format!("register: {e}"))?;

    match read_maybe_encrypted_signaling_frame(&mut tcp, sig_key)
        .await
        .map_err(|e| format!("register reply: {e}"))?
    {
        SignalingMessage::RegisterAck { ok: true, .. } => {}
        SignalingMessage::RegisterAck {
            ok: false, message, ..
        } => {
            return Err(format!("服务器拒绝注册: {message}"));
        }
        other => warn!(?other, "unexpected reply to Register"),
    }
    {
        let mut st = status.lock();
        st.registered = true;
        st.last_error = None;
        st.signaling = Some(cluster.signaling_endpoint.clone());
        st.nat = Some(nat);
    }
    info!(device_id = %settings.device_id, server = %cluster.signaling_endpoint, ?nat, "registered with signaling server");

    let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
    heartbeat.tick().await;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        tokio::select! {
            _ = heartbeat.tick() => {
                let beat = SignalingMessage::Heartbeat {
                    device_id: settings.device_id.clone(),
                    candidates: candidates.clone(),
                    nat_type: nat,
                };
                write_signaling_frame_auto(&mut tcp, &beat, sig_key).await.map_err(|e| format!("heartbeat: {e}"))?;
            }
            frame = read_maybe_encrypted_signaling_frame(&mut tcp, sig_key) => {
                match frame.map_err(|e| format!("signaling read: {e}"))? {
                    SignalingMessage::PunchCoordinate {
                        session_id,
                        punch_token,
                        peer_device_id,
                        peer_pubkey,
                        peer_nat,
                        peer_candidates,
                        relay_ticket,
                    } => {
                        // The peer punches toward the candidates announced with the last
                        // heartbeat, so the first session must run on that very socket.
                        let cipher = Arc::new(
                            SessionCipher::from_ecdh(identity, &peer_pubkey, session_id, false)
                                .map_err(|e| format!("session key: {e}"))?,
                        );
                        let transport = Arc::new(HybridSessionTransport::new(
                            Arc::clone(&socket),
                            session_id,
                            settings.device_id.clone(),
                            cipher,
                            punch_token,
                        ));
                        spawn_cluster_session(
                            Arc::clone(settings),
                            backend.clone(),
                            events.clone(),
                            session_id,
                            peer_device_id,
                            transport,
                            peer_nat,
                            peer_candidates,
                            relay_ticket,
                        );
                        // The socket now belongs to that session: probe a fresh one and tell the
                        // server its candidates so the next peer reaches it.
                        match probe_socket(settings, stun).await {
                            Ok((next, next_nat, next_candidates)) => {
                                socket = next;
                                nat = next_nat;
                                candidates = next_candidates;
                                status.lock().nat = Some(nat);
                                let beat = SignalingMessage::Heartbeat {
                                    device_id: settings.device_id.clone(),
                                    candidates: candidates.clone(),
                                    nat_type: nat,
                                };
                                write_signaling_frame_auto(&mut tcp, &beat, sig_key).await.map_err(|e| format!("heartbeat: {e}"))?;
                            }
                            Err(err) => warn!("cannot refresh the session socket: {err}"),
                        }
                    }
                    SignalingMessage::HeartbeatAck { .. } => {}
                    other => debug!(?other, "ignoring signaling message on host"),
                }
            }
        }
    }
}

/// Spawns a detached task that runs the hole-punch / relay race on `transport` and then the
/// session loop reading directly from that socket.
///
/// A punch failure is only logged; the session still starts and may use the relay path. The
/// session reports itself as arriving via `cluster`.
#[allow(clippy::too_many_arguments)]
fn spawn_cluster_session(
    settings: Arc<HostSettings>,
    backend: BackendFactory,
    events: mpsc::UnboundedSender<HostEvent>,
    session_id: u64,
    peer_device_id: String,
    transport: Arc<HybridSessionTransport>,
    peer_nat: NatType,
    peer_candidates: Vec<EndpointCandidate>,
    relay_ticket: Option<RelayAllocation>,
) {
    tokio::spawn(async move {
        // Punch first, then own the socket for the rest of the session (same order as
        // `prismadesk-host`): two concurrent readers would drop control events.
        if let Err(err) = transport
            .start_punch_and_relay_race(
                peer_nat,
                &peer_candidates,
                relay_ticket.as_ref(),
                HOLE_PUNCH_ROUNDS,
                HOLE_PUNCH_INTERVAL,
            )
            .await
        {
            warn!(session_id, "hole punch race failed: {err}");
        }
        run_session(
            SessionParams {
                session_id,
                via: "cluster",
                peer_hint: peer_device_id,
                settings,
                backend,
                events,
            },
            transport,
            DatagramSource::Socket,
        )
        .await;
    });
}

/// Binds the direct-LAN UDP listener on `port` and routes datagrams to per-session channels.
///
/// `port == 0` binds an ephemeral port; the actual port is published through `status`. On bind
/// failure the error is stored in `status.last_error` and the loop returns. The listener accepts
/// at most [`MAX_DIRECT_SESSIONS`] concurrent sessions and works without any server:
///
/// - Forward-secret handshakes (`ChannelKind::Handshake`, unencrypted) are answered with a
///   `HostHello` datagram; the cached reply is re-sent if the same `ClientHello` arrives again.
///   The handshake is password-independent and `HostHello` carries no password-derived output;
///   the spawned session verifies the password afterwards via `ControlMessage::Authenticate`
///   inside the encrypted channel.
/// - Legacy PSK sessions start on an encrypted `Control` datagram whose `session_id` is unknown;
///   the key is derived from the host password and that session id via [`direct_lan_psk`].
/// - Datagrams for known sessions are forwarded to the session task through the session's
///   `DatagramSource::Fed` channel.
///
/// Session entries whose receiver is closed are pruned on a one-second tick, which is also where
/// `stop` is checked. Exiting clears `status.direct_listening`.
async fn direct_loop(
    settings: Arc<HostSettings>,
    identity: DeviceIdentity,
    port: u16,
    status: Arc<Mutex<HostStatus>>,
    events: mpsc::UnboundedSender<HostEvent>,
    backend: BackendFactory,
    stop: Arc<AtomicBool>,
) {
    let _host_pubkey = identity.public_bytes();
    let socket = match HybridSessionTransport::bind_dual_stack(port) {
        Ok(socket) => Arc::new(socket),
        Err(err) => {
            status.lock().last_error = Some(format!("局域网直连端口 {port} 不可用: {err}"));
            warn!(port, "cannot bind the direct-LAN listener: {err}");
            return;
        }
    };
    let bound_port = socket.local_addr().map_or(port, |a| a.port());
    {
        let mut st = status.lock();
        st.direct_listening = true;
        st.direct_port = bound_port;
    }
    info!(port = bound_port, device_id = %settings.device_id, "direct-LAN host listener ready");

    /// Routing entry for one live direct-LAN session.
    struct Entry {
        /// Channel feeding datagrams to the session's `DatagramSource::Fed` receiver.
        tx: mpsc::UnboundedSender<(Bytes, SocketAddr)>,
        /// Cached `HostHello` reply re-sent on duplicate `ClientHello` for this session id, or
        /// `None` for legacy PSK sessions.
        host_hello_reply: Option<Bytes>,
    }
    let mut sessions: HashMap<u64, Entry> = HashMap::new();
    let mut buf = vec![0u8; 16 * 1024];
    let mut cleanup = tokio::time::interval(Duration::from_secs(1));
    cleanup.tick().await;
    loop {
        tokio::select! {
            _ = cleanup.tick() => {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                sessions.retain(|_, entry| !entry.tx.is_closed());
            }
            received = socket.recv_from(&mut buf) => {
                let Ok((n, src)) = received else { continue };
                let Ok(header) = WireHeader::decode(&buf[..n]) else { continue };

                // Forward-secret X25519 Direct-LAN handshake (`ClientHello` -> `HostHello`):
                if header.channel == ChannelKind::Handshake && !header.is_encrypted() {
                    if let Some(existing) = sessions.get(&header.session_id) {
                        if let Some(reply) = &existing.host_hello_reply {
                            let _ = socket.send_to(reply, src).await;
                        }
                        continue;
                    }
                    if sessions.len() >= MAX_DIRECT_SESSIONS {
                        continue;
                    }
                    // Password-independent handshake: `HostHello` carries no password-derived
                    // output, so an anonymous ClientHello cannot be used as an offline password
                    // oracle. The spawned session authenticates the peer via
                    // `ControlMessage::Authenticate` inside the encrypted channel.
                    if let Ok((cipher, session_id, host_hello)) =
                        respond_host_ephemeral_handshake_datagram(&buf[..n], &identity)
                    {
                        let _ = socket.send_to(&host_hello, src).await;
                        let cipher = Arc::new(cipher);
                        let transport = Arc::new(HybridSessionTransport::new(
                            Arc::clone(&socket),
                            session_id,
                            settings.device_id.clone(),
                            cipher,
                            0,
                        ));
                        transport.set_direct_peer(src, TransportTier::LanDirect);
                        let (tx, rx) = mpsc::unbounded_channel();
                        sessions.insert(
                            session_id,
                            Entry {
                                tx,
                                host_hello_reply: Some(host_hello),
                            },
                        );
                        let params = SessionParams {
                            session_id,
                            via: "lan",
                            peer_hint: format!("lan:{src}"),
                            settings: Arc::clone(&settings),
                            backend: Arc::clone(&backend),
                            events: events.clone(),
                        };
                        tokio::spawn(run_session(params, transport, DatagramSource::Fed(rx)));
                    }
                    continue;
                }

                // Encrypted session datagrams (either post-handshake X25519 or legacy PSK fallback):
                if !header.is_encrypted() || header.session_id == 0 {
                    continue;
                }
                let raw = Bytes::copy_from_slice(&buf[..n]);
                if let Some(entry) = sessions.get(&header.session_id) {
                    let _ = entry.tx.send((raw, src));
                    continue;
                }
                if header.channel != ChannelKind::Control || sessions.len() >= MAX_DIRECT_SESSIONS {
                    continue;
                }
                let password = settings.password.clone().unwrap_or_default();
                let psk = direct_lan_psk(&password, header.session_id);
                let Ok(cipher) = SessionCipher::from_shared_secret(&psk, header.session_id, false) else {
                    continue;
                };
                let cipher = Arc::new(cipher);
                let transport = Arc::new(HybridSessionTransport::new(
                    Arc::clone(&socket),
                    header.session_id,
                    settings.device_id.clone(),
                    cipher,
                    0,
                ));
                transport.set_direct_peer(src, TransportTier::LanDirect);
                let (tx, rx) = mpsc::unbounded_channel();
                let _ = tx.send((raw, src));
                sessions.insert(
                    header.session_id,
                    Entry {
                        tx,
                        host_hello_reply: None,
                    },
                );
                let params = SessionParams {
                    session_id: header.session_id,
                    via: "lan",
                    peer_hint: format!("lan:{src}"),
                    settings: Arc::clone(&settings),
                    backend: Arc::clone(&backend),
                    events: events.clone(),
                };
                tokio::spawn(run_session(params, transport, DatagramSource::Fed(rx)));
            }
        }
    }
    status.lock().direct_listening = false;
}

/// Binds a session socket and discovers the addresses peers can reach it on. The STUN probe must
/// run on this socket: it is what creates the NAT mapping the peers will punch toward.
///
/// Without usable STUN endpoints (or when the probe fails) the NAT type stays
/// `NatType::PortRestrictedCone` and only local interface candidates are returned.
async fn probe_socket(
    settings: &HostSettings,
    stun: Option<(SocketAddr, SocketAddr)>,
) -> Result<(Arc<UdpSocket>, NatType, Vec<EndpointCandidate>), String> {
    let socket =
        HybridSessionTransport::bind_dual_stack_any().map_err(|e| format!("bind udp: {e}"))?;
    let port = socket.local_addr().map_err(|e| e.to_string())?.port();
    let mut nat = NatType::PortRestrictedCone;
    let mut candidates = discover_local_interface_candidates(port);
    if let Some((primary, secondary)) = stun
        && let Ok((probed_nat, probed)) = probe_nat_and_reflexive_candidates(
            &socket,
            primary,
            secondary,
            &settings.device_id,
            STUN_PROBE_TIMEOUT,
        )
        .await
    {
        nat = probed_nat;
        candidates = probed;
    }
    Ok((Arc::new(socket), nat, candidates))
}

/// Resolves an endpoint specification to one socket address.
///
/// Parses an `IP:port` literal first; otherwise resolves the host name and takes the first
/// returned address. Returns `None` for empty input or resolution failure.
async fn resolve(spec: &str) -> Option<SocketAddr> {
    let spec = spec.trim();
    if spec.is_empty() {
        return None;
    }
    if let Ok(addr) = spec.parse::<SocketAddr>() {
        return Some(addr);
    }
    lookup_host(spec).await.ok()?.next()
}

/// Returns the current Unix time in seconds, or `0` if the clock is earlier than the epoch.
fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use prismadesk_proto::EncodeQualityMode;

    #[test]
    fn session_events_track_inbound_sessions() {
        let status = Mutex::new(HostStatus::default());
        apply_event(
            &status,
            HostEvent::SessionStarted {
                session_id: 7,
                peer: "lan:192.168.1.5:5000".into(),
                via: "lan",
            },
        );
        apply_event(
            &status,
            HostEvent::SessionAuthenticated {
                session_id: 7,
                peer_device_id: "mac-studio".into(),
            },
        );
        {
            let st = status.lock();
            assert_eq!(st.sessions.len(), 1);
            assert_eq!(st.sessions[0].peer, "mac-studio");
            assert_eq!(st.sessions[0].via, "lan");
        }
        apply_event(
            &status,
            HostEvent::SessionEnded {
                session_id: 7,
                reason: "closed".into(),
            },
        );
        assert!(status.lock().sessions.is_empty());
    }

    #[tokio::test]
    async fn asymmetric_controller_only_spawns_zero_inbound_listeners() {
        let status = Arc::new(Mutex::new(HostStatus {
            registered: true,
            direct_listening: true,
            direct_port: 21121,
            ..HostStatus::default()
        }));
        let settings = Arc::new(HostSettings {
            device_id: "operator-1".into(),
            device_name: "Operator".into(),
            password: Some("Secret99".into()),
            quality: EncodeQualityMode::VisualLossless444,
            target_fps: 160,
            max_bitrate_kbps: 120_000,
            fec_overhead_percent: 20,
        });
        let agent = HostAgent::start(
            &tokio::runtime::Handle::current(),
            settings,
            None,
            DeviceIdentity::generate(),
            false,
            0,
            Arc::clone(&status),
            Arc::new(|| Err("no backend should be instantiated".into())),
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        let st = status.lock().clone();
        assert!(!st.registered);
        assert!(!st.direct_listening);
        assert_eq!(st.direct_port, 0);
        assert!(agent.tasks.lock().is_empty());
        agent.stop();
    }

    #[test]
    fn register_mac_addresses_returns_only_unicast_non_placeholder_macs() {
        // Never asserts specific NICs: the list may legitimately be empty (for example on a
        // machine without physical adapters or on non-Windows targets).
        for mac in register_mac_addresses() {
            assert_ne!(mac, [0u8; 6], "placeholder MACs must be filtered out");
            assert_ne!(mac, [0xFFu8; 6], "broadcast MACs must be filtered out");
            assert_eq!(
                mac[0] & 0x01,
                0,
                "multicast/group MACs must be filtered out"
            );
        }
    }
}
