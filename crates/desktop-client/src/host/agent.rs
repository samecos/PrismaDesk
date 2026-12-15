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
const MAX_DIRECT_SESSIONS: usize = 4;
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
const STUN_PROBE_TIMEOUT: Duration = Duration::from_millis(800);
const HOLE_PUNCH_ROUNDS: usize = 5;
const HOLE_PUNCH_INTERVAL: Duration = Duration::from_millis(30);

#[derive(Debug, Clone)]
pub enum HostEvent {
    SessionStarted {
        session_id: u64,
        peer: String,
        via: &'static str,
    },
    SessionAuthenticated {
        session_id: u64,
        peer_device_id: String,
    },
    SessionEnded {
        session_id: u64,
        reason: String,
    },
}

/// One peer currently controlling this machine.
#[derive(Debug, Clone)]
pub struct InboundSession {
    pub session_id: u64,
    pub peer: String,
    pub via: &'static str,
    pub since_unix: u64,
}

/// Snapshot of the host side for the UI.
#[derive(Debug, Clone, Default)]
pub struct HostStatus {
    pub registered: bool,
    pub signaling: Option<String>,
    pub last_error: Option<String>,
    pub direct_listening: bool,
    pub direct_port: u16,
    pub nat: Option<NatType>,
    pub sessions: Vec<InboundSession>,
}

/// Handle to the running host tasks. Stopping it ends registration, the LAN listener and every
/// inbound session.
pub struct HostAgent {
    stop: Arc<AtomicBool>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl HostAgent {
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
            host_mac_addrs: Vec::new(),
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

    struct Entry {
        tx: mpsc::UnboundedSender<(Bytes, SocketAddr)>,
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
                    if let Ok((cipher, session_id, host_hello)) =
                        respond_host_ephemeral_handshake_datagram(
                            &buf[..n],
                            &identity,
                            settings.password.as_deref().filter(|pw| !pw.is_empty()),
                        )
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
}
