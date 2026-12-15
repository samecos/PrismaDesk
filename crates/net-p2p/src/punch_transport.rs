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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivePathState {
    pub tier: TransportTier,
    pub remote_addr: SocketAddr,
    pub is_relayed: bool,
    pub rtt_us: u64,
}

#[derive(Debug)]
pub enum InboundMediaEvent {
    Control(ControlMessage),
    VideoShard {
        wire: WireHeader,
        shard_header: VideoShardHeader,
        payload: Bytes,
    },
    Audio(AudioPacket),
    Cursor(CursorFastUpdate),
    PathPromoted(ActivePathState),
}

/// Maximum plaintext bytes per Control / Cursor / Audio fragment. Keeps the encrypted datagram
/// (28B wire header + 8B fragment header + payload + 16B AEAD tag) under the 1360-byte safe MTU,
/// so a fragmented message never relies on IP fragmentation and fits inside u16 TCP-443 frames.
const MAX_FRAGMENT_PAYLOAD: usize = 1152;
/// Hard cap for a single fragmented message (8 MiB for high-DPI PNG clipboard screenshots & large catalogs).
pub const MAX_FRAGMENTED_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
const CONTROL_FRAGMENT_HEADER_LEN: usize = 8;
const MAX_PENDING_CONTROL_MESSAGES: usize = 32;
const CONTROL_REASSEMBLY_TIMEOUT: Duration = Duration::from_secs(5);

/// Reliable control retransmission parameters.
const RELIABLE_CONTROL_INITIAL_RTO: Duration = Duration::from_millis(80);
const RELIABLE_CONTROL_MAX_RTO: Duration = Duration::from_millis(400);
const RELIABLE_CONTROL_MAX_RETRIES: u8 = 12;
const MAX_INFLIGHT_RELIABLE_CONTROL: usize = 256;
const MAX_OOO_RELIABLE_CONTROL: usize = 64;
const OOO_RELIABLE_FLUSH_TIMEOUT: Duration = Duration::from_millis(300);

/// Default dead-path threshold before automatically failing back from Direct P2P to Relay hot-standby.
pub const DEFAULT_DIRECT_FAILBACK_TIMEOUT: Duration = Duration::from_millis(2500);
const RELAY_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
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
    fragments: Vec<Option<Bytes>>,
    received: usize,
    bytes: usize,
    first_seen: Instant,
}

#[derive(Clone)]
struct PendingReliableControl {
    control_bytes: Bytes,
    last_sent: Instant,
    retries: u8,
}

#[derive(Default)]
struct RxReliableState {
    cumulative_ack: u32,
    out_of_order: BTreeMap<u32, (ControlMessage, Instant)>,
}

/// High-performance single-port dual-stack UDP socket + UDP/TCP-443 Relay hot-standby session transport.
/// Supports seamless zero-drop promotion from Relay (`Tier 4`) to Direct P2P (`Tier 0..3`)
/// and automatic failback to Relay if Direct P2P goes dead while a Relay ticket remains valid.
pub struct HybridSessionTransport {
    socket: Arc<UdpSocket>,
    session_id: u64,
    local_device_id: String,
    cipher: Arc<SessionCipher>,
    tx_seq: AtomicU64,
    tx_msg_id: AtomicU32,
    rx_fragments: Mutex<HashMap<(ChannelKind, u32), PendingControlMessage>>,
    active_path: Arc<RwLock<Option<ActivePathState>>>,
    punch_token: u64,
    local_nat: RwLock<Option<NatType>>,
    relay_ticket: RwLock<Option<(RelayAllocation, Instant)>>,
    relay_bound_ack: AtomicBool,
    relay_peer_bound: AtomicBool,
    last_inbound_instant: Mutex<Instant>,
    last_relay_keepalive: Mutex<Instant>,
    direct_failback_timeout: RwLock<Duration>,
    // TCP-443 disguised fallback relay state
    tcp_tx: RwLock<Option<(SocketAddr, mpsc::Sender<Bytes>)>>,
    tcp_inbound_tx: mpsc::Sender<(Bytes, SocketAddr)>,
    tcp_inbound_rx: tokio::sync::Mutex<mpsc::Receiver<(Bytes, SocketAddr)>>,
    tcp_tasks: Mutex<Vec<JoinHandle<()>>>,
    // Reliable sequenced control channel state
    tx_reliable_seq: AtomicU32,
    has_pending_reliable: AtomicBool,
    tx_reliable_queue: Mutex<BTreeMap<u32, PendingReliableControl>>,
    rx_reliable: Mutex<RxReliableState>,
    ready_events: Mutex<VecDeque<InboundMediaEvent>>,
}

impl Drop for HybridSessionTransport {
    fn drop(&mut self) {
        for task in self.tcp_tasks.get_mut().drain(..) {
            task.abort();
        }
    }
}

impl HybridSessionTransport {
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

    /// Creates a high-buffer UDP socket optimized for 4K 120-160fps 4:4:4 streaming.
    ///
    /// macOS caps `SO_RCVBUF` / `SO_SNDBUF` below `kern.ipc.maxsockbuf` (typically ~7.1 MiB out of
    /// 8 MiB after mbuf overhead) and rejects larger values with `ENOBUFS`, leaving the socket at
    /// the tiny default buffer if we only try 8 MiB once. Try a descending ladder instead.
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

    pub fn bind_any_ipv4(port: u16) -> Result<UdpSocket, NetError> {
        Self::bind_high_throughput_udp(SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), port))
    }

    /// Binds a dual-stack (`AF_INET6` with `IPV6_V6ONLY = false`) high-throughput UDP socket capable
    /// of reaching both `Tier 1: Ipv6Direct` and IPv4 endpoints (`::ffff:a.b.c.d`) on one port,
    /// falling back gracefully to `bind_any_ipv4(port)` if IPv6 is disabled on the host OS.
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

    /// Binds an ephemeral dual-stack IPv6 + IPv4 UDP socket (`port = 0`).
    pub fn bind_dual_stack_any() -> Result<UdpSocket, NetError> {
        Self::bind_dual_stack(0)
    }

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

    pub fn socket(&self) -> &Arc<UdpSocket> {
        &self.socket
    }

    pub fn active_path(&self) -> Option<ActivePathState> {
        *self.active_path.read()
    }

    pub fn set_local_nat(&self, nat: NatType) {
        *self.local_nat.write() = Some(nat);
    }

    pub fn set_relay_ticket(&self, ticket: RelayAllocation) {
        *self.relay_ticket.write() = Some((ticket, Instant::now()));
    }

    pub fn relay_bound_ack(&self) -> bool {
        self.relay_bound_ack.load(Ordering::Acquire)
    }

    pub fn relay_peer_bound(&self) -> bool {
        self.relay_peer_bound.load(Ordering::Acquire)
    }

    pub fn pending_reliable_control_count(&self) -> usize {
        self.tx_reliable_queue.lock().len()
    }

    pub fn set_direct_failback_timeout(&self, timeout: Duration) {
        *self.direct_failback_timeout.write() = timeout.max(Duration::from_millis(50));
    }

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

    fn now_us() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros() as u64
    }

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

    async fn send_udp_to(&self, payload: &[u8], target: SocketAddr) -> Result<(), NetError> {
        send_udp_dual_stack(&self.socket, payload, target).await?;
        Ok(())
    }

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

    /// Transmits authenticated `PeerPunchPingAuth` probes to all expanded peer candidates
    /// WITHOUT calling `self.socket.recv_from(...)` — safe to run from background P2P promotion
    /// tasks while `inbound_task`'s `recv_event()` owns the socket exclusively with zero stolen packets!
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

    /// Binds Relay hot-standby session immediately (with up to 3 UDP `BindSession` retries and
    /// automatic TCP-443 fallback when `local_nat == NatType::UdpBlocked` or UDP relay fails)
    /// AND fires 5-tier Happy Eyeballs authenticated UDP hole-punch probes.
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

    async fn send_encrypted_channel(
        &self,
        channel: ChannelKind,
        urgent: bool,
        plaintext: &[u8],
    ) -> Result<(), NetError> {
        let flags = if urgent { WireHeader::FLAG_URGENT } else { 0 };
        self.send_encrypted_datagram(channel, flags, plaintext).await
    }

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

    /// Sends an unflagged legacy `ChannelKind::Control` message (useful for raw compatibility tests).
    pub async fn send_control_unreliable(&self, msg: &ControlMessage) -> Result<(), NetError> {
        let body = encode_bincode(msg)?;
        self.send_fragmentable(ChannelKind::Control, true, &body)
            .await
    }

    pub async fn send_cursor(&self, cursor: &CursorFastUpdate) -> Result<(), NetError> {
        let body = encode_bincode(cursor)?;
        self.send_fragmentable(ChannelKind::CursorFastPath, true, &body)
            .await
    }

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

    /// Sends a Control / CursorFastPath / AudioFrame payload. Payloads that fit one MTU-sized
    /// datagram are sent directly; larger ones (app catalogs, 8 MiB PNG clipboards, cursor shape
    /// bitmaps, >1360B lossless 48kHz PCM audio packets) are split into `FLAG_FRAGMENT` datagrams
    /// carrying `[message_id u32 | index u16 | count u16 | chunk]` and reassembled by `accept_fragment`.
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

    pub async fn send_audio(&self, audio: &AudioPacket) -> Result<(), NetError> {
        let body = encode_bincode(audio)?;
        self.send_fragmentable(ChannelKind::AudioFrame, true, &body)
            .await
    }

    pub async fn send_video_shard(&self, shard: &EncodedVideoShard) -> Result<(), NetError> {
        let mut buf = BytesMut::with_capacity(VideoShardHeader::LEN + shard.payload.len());
        shard.header.encode(&mut buf);
        buf.extend_from_slice(&shard.payload);
        self.send_encrypted_channel(ChannelKind::VideoShard, false, &buf)
            .await
    }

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

    /// Runs periodic transport maintenance:
    /// 1. Retransmits unacknowledged `FLAG_RELIABLE_CONTROL` messages.
    /// 2. Sends periodic Relay hot-standby keepalives (`BindSession`) so NAT mappings & allocations stay live.
    /// 3. Automatically fails back to Relay (`RelayUdp` or `RelayTls443`) if a promoted Direct P2P path
    ///    goes silent for `> 2.5s` while a Relay ticket is still valid.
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

    /// Receives and processes the next UDP or TCP-443 Relay datagram, replying to authenticated
    /// P2P hole-punch pings, promoting active transport from Relay to Direct P2P when a higher-priority
    /// direct path wins, failing back to Relay if Direct P2P dies, retransmitting un-ACKed reliable
    /// control packets, and decrypting E2EE media/control payloads.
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

    /// Reassembles a fragmented Control / CursorFastPath / AudioFrame message; returns the full
    /// body once the last missing fragment arrives. Incomplete messages are bounded in count and
    /// expire after 5 seconds.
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
