use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::{BufMut, Bytes, BytesMut};
use parking_lot::{Mutex, RwLock};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;

use prismadesk_proto::{
    AudioPacket, ChannelKind, ControlMessage, CursorFastUpdate, EndpointCandidate, NatType,
    RelayAllocation, RelayControlPacket, StunProbeMessage, TransportTier, VideoShardHeader,
    WireHeader, decode_bincode, encode_bincode,
};

use crate::{
    EncodedVideoShard, NetError, SessionCipher, decode_stun_datagram, encode_stun_datagram,
    expand_hole_punch_targets,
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

/// Maximum plaintext bytes per Control / Cursor fragment. Keeps the encrypted datagram
/// (28B wire header + 8B fragment header + payload + 16B AEAD tag) under the 1472-byte IPv4 MTU,
/// so a fragmented message never relies on IP fragmentation.
const MAX_FRAGMENT_PAYLOAD: usize = 1152;
/// Hard cap for a single fragmented message.
const MAX_FRAGMENTED_MESSAGE_BYTES: usize = 1024 * 1024;
const CONTROL_FRAGMENT_HEADER_LEN: usize = 8;
const MAX_PENDING_CONTROL_MESSAGES: usize = 8;
const CONTROL_REASSEMBLY_TIMEOUT: Duration = Duration::from_secs(5);

/// Incomplete fragmented message awaiting the rest of its datagrams.
struct PendingControlMessage {
    fragments: Vec<Option<Bytes>>,
    received: usize,
    bytes: usize,
    first_seen: Instant,
}

/// High-performance single-port UDP socket + Relay hot-standby session transport.
/// Supports seamless zero-drop promotion from Relay (`Tier 4`) to Direct P2P (`Tier 0..3`)
/// the moment simultaneous UDP hole punching succeeds!
pub struct HybridSessionTransport {
    socket: Arc<UdpSocket>,
    session_id: u64,
    local_device_id: String,
    cipher: Arc<SessionCipher>,
    tx_seq: AtomicU64,
    tx_msg_id: AtomicU32,
    rx_fragments: Mutex<HashMap<u32, PendingControlMessage>>,
    active_path: Arc<RwLock<Option<ActivePathState>>>,
    punch_token: u64,
}

impl HybridSessionTransport {
    /// Creates a dual-stack / high-buffer UDP socket optimized for 4K 120fps 4:4:4 streaming.
    ///
    /// macOS caps `SO_RCVBUF` / `SO_SNDBUF` below `kern.ipc.maxsockbuf` (typically ~7.1 MiB out of
    /// 8 MiB after mbuf overhead) and rejects larger values with `ENOBUFS`, leaving the socket at
    /// the tiny default buffer if we only try 8 MiB once. Try a descending ladder instead.
    pub fn bind_high_throughput_udp(bind_addr: SocketAddr) -> Result<UdpSocket, NetError> {
        const BUFFER_CANDIDATES: [usize; 6] = [
            8 * 1024 * 1024,
            7 * 1024 * 1024,
            6 * 1024 * 1024,
            4 * 1024 * 1024,
            2 * 1024 * 1024,
            1024 * 1024,
        ];
        let domain = if bind_addr.is_ipv6() {
            Domain::IPV6
        } else {
            Domain::IPV4
        };
        let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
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
        sock.set_nonblocking(true)?;
        sock.bind(&bind_addr.into())?;
        Ok(UdpSocket::from_std(sock.into())?)
    }

    pub fn bind_any_ipv4(port: u16) -> Result<UdpSocket, NetError> {
        Self::bind_high_throughput_udp(SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), port))
    }

    pub fn new(
        socket: Arc<UdpSocket>,
        session_id: u64,
        local_device_id: impl Into<String>,
        cipher: Arc<SessionCipher>,
        punch_token: u64,
    ) -> Self {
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
        }
    }

    pub fn socket(&self) -> &Arc<UdpSocket> {
        &self.socket
    }

    pub fn active_path(&self) -> Option<ActivePathState> {
        *self.active_path.read()
    }

    pub fn set_direct_peer(&self, addr: SocketAddr, tier: TransportTier) {
        *self.active_path.write() = Some(ActivePathState {
            tier,
            remote_addr: addr,
            is_relayed: false,
            rtt_us: 0,
        });
    }

    fn now_us() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros() as u64
    }

    /// Binds Relay hot-standby session immediately AND fires 5-tier Happy Eyeballs UDP hole-punch probes
    /// (including Symmetric NAT stride-predicted ports).
    pub async fn start_punch_and_relay_race(
        &self,
        peer_nat: NatType,
        peer_candidates: &[EndpointCandidate],
        relay_ticket: Option<&RelayAllocation>,
        rounds: usize,
        round_interval: Duration,
    ) -> Result<Option<ActivePathState>, NetError> {
        // 1. If a Relay ticket was pre-allocated, bind it right away as Tier-4 hot standby
        if let Some(relay) = relay_ticket {
            let bind_pkt = RelayControlPacket::BindSession {
                session_id: self.session_id,
                device_id: self.local_device_id.clone(),
                auth_token: relay.auth_token,
            };
            let body = encode_bincode(&bind_pkt)?;
            let hdr = WireHeader::new(
                ChannelKind::RelayEnvelope,
                WireHeader::FLAG_RELAYED,
                self.session_id,
                0,
                Self::now_us() as u32,
            );
            let mut raw = BytesMut::with_capacity(WireHeader::LEN + body.len());
            hdr.encode(&mut raw);
            raw.extend_from_slice(&body);
            let _ = self.socket.send_to(&raw, relay.relay_udp_addr).await;

            let mut guard = self.active_path.write();
            if guard.is_none() {
                *guard = Some(ActivePathState {
                    tier: TransportTier::RelayUdp,
                    remote_addr: relay.relay_udp_addr,
                    is_relayed: true,
                    rtt_us: 0,
                });
            }
        }

        // 2. Expand peer targets (LAN -> IPv6 -> Cone IPv4 -> Symmetric stride window)
        let targets = expand_hole_punch_targets(peer_nat, peer_candidates, 16);

        for _ in 0..rounds.max(1) {
            for cand in &targets {
                // Skip IP family mismatch with bound socket
                if cand.addr.is_ipv6() != self.socket.local_addr()?.is_ipv6() {
                    continue;
                }
                let ping = StunProbeMessage::PeerPunchPing {
                    punch_token: self.punch_token,
                    sender_device_id: self.local_device_id.clone(),
                    tier: cand.tier,
                    send_ts_us: Self::now_us(),
                };
                if let Ok(pkt) = encode_stun_datagram(&ping) {
                    let _ = self.socket.send_to(&pkt, cand.addr).await;
                }
            }

            // Non-blocking drain of any immediate punch responses during this round
            let deadline = tokio::time::Instant::now() + round_interval;
            let mut buf = [0u8; 2048];
            while tokio::time::Instant::now() < deadline {
                let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(rem, self.socket.recv_from(&mut buf)).await {
                    Ok(Ok((n, src))) => {
                        let _ = self.handle_raw_datagram(&buf[..n], src).await;
                        if let Some(path) = self.active_path() {
                            if !path.is_relayed && path.tier <= TransportTier::Ipv4HolePunch {
                                return Ok(Some(path));
                            }
                        }
                    }
                    _ => break,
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
        self.socket.send_to(&datagram, path.remote_addr).await?;
        Ok(())
    }

    pub async fn send_control(&self, msg: &ControlMessage) -> Result<(), NetError> {
        let body = encode_bincode(msg)?;
        self.send_fragmentable(ChannelKind::Control, true, &body).await
    }

    pub async fn send_cursor(&self, cursor: &CursorFastUpdate) -> Result<(), NetError> {
        let body = encode_bincode(cursor)?;
        self.send_fragmentable(ChannelKind::CursorFastPath, true, &body)
            .await
    }

    /// Sends a Control / CursorFastPath payload. Payloads that fit one MTU-sized datagram are sent
    /// as before; larger ones (app catalogs, clipboard payloads, cursor shape bitmaps, big
    /// topologies) are split into `FLAG_FRAGMENT` datagrams carrying
    /// `[message_id u32 | index u16 | count u16 | chunk]` and reassembled by `accept_fragment`.
    async fn send_fragmentable(
        &self,
        channel: ChannelKind,
        urgent: bool,
        body: &[u8],
    ) -> Result<(), NetError> {
        if body.len() <= MAX_FRAGMENT_PAYLOAD {
            return self.send_encrypted_channel(channel, urgent, body).await;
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
            self.send_encrypted_datagram(channel, WireHeader::FLAG_FRAGMENT, &plain)
                .await?;
            // Let the receiver drain between fragments instead of overflowing its socket buffer.
            tokio::task::yield_now().await;
        }
        Ok(())
    }

    pub async fn send_audio(&self, audio: &AudioPacket) -> Result<(), NetError> {
        let body = encode_bincode(audio)?;
        self.send_encrypted_channel(ChannelKind::AudioFrame, true, &body)
            .await
    }

    pub async fn send_video_shard(&self, shard: &EncodedVideoShard) -> Result<(), NetError> {
        let mut buf = BytesMut::with_capacity(VideoShardHeader::LEN + shard.payload.len());
        shard.header.encode(&mut buf);
        buf.extend_from_slice(&shard.payload);
        self.send_encrypted_channel(ChannelKind::VideoShard, false, &buf)
            .await
    }

    /// Receives and processes the next UDP datagram, automatically replying to P2P hole-punch pings,
    /// promoting active transport from Relay to Direct P2P when a higher-priority direct path wins,
    /// and decrypting E2EE media/control payloads.
    pub async fn recv_event(&self) -> Result<InboundMediaEvent, NetError> {
        // Sized for the largest unfragmented datagram we emit (multi-channel PCM audio frames);
        // Control and Cursor payloads above the MTU are split by `send_fragmentable`.
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            let (n, src) = self.socket.recv_from(&mut buf).await?;
            if let Some(ev) = self.handle_raw_datagram(&buf[..n], src).await? {
                return Ok(ev);
            }
        }
    }

    pub async fn handle_raw_datagram(
        &self,
        raw: &[u8],
        src: SocketAddr,
    ) -> Result<Option<InboundMediaEvent>, NetError> {
        let outer = WireHeader::decode(raw)?;

        match outer.channel {
            ChannelKind::StunProbe => {
                if let Ok(probe) = decode_stun_datagram(raw) {
                    match probe {
                        StunProbeMessage::PeerPunchPing {
                            punch_token,
                            tier,
                            send_ts_us,
                            ..
                        } if punch_token == self.punch_token => {
                            let pong = StunProbeMessage::PeerPunchPong {
                                punch_token,
                                responder_device_id: self.local_device_id.clone(),
                                tier,
                                echo_send_ts_us: send_ts_us,
                            };
                            if let Ok(pkt) = encode_stun_datagram(&pong) {
                                let _ = self.socket.send_to(&pkt, src).await;
                            }
                            if let Some(promoted) = self.try_promote_direct_path(src, tier, 0) {
                                return Ok(Some(InboundMediaEvent::PathPromoted(promoted)));
                            }
                        }
                        StunProbeMessage::PeerPunchPong {
                            punch_token,
                            tier,
                            echo_send_ts_us,
                            ..
                        } if punch_token == self.punch_token => {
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
            ChannelKind::RelayEnvelope => Ok(None),
            ChannelKind::Handshake => Ok(None),
            ChannelKind::Control
            | ChannelKind::VideoShard
            | ChannelKind::AudioFrame
            | ChannelKind::CursorFastPath => {
                let (hdr, plain) = self.cipher.open_datagram(raw)?;
                match hdr.channel {
                    ChannelKind::Control => {
                        let body = if (hdr.flags & WireHeader::FLAG_FRAGMENT) != 0 {
                            match self.accept_fragment(&plain) {
                                Some(body) => body,
                                None => return Ok(None), // still awaiting remaining fragments
                            }
                        } else {
                            plain
                        };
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
                        let audio: AudioPacket = decode_bincode(&plain)?;
                        Ok(Some(InboundMediaEvent::Audio(audio)))
                    }
                    ChannelKind::CursorFastPath => {
                        let body = if (hdr.flags & WireHeader::FLAG_FRAGMENT) != 0 {
                            match self.accept_fragment(&plain) {
                                Some(body) => body,
                                None => return Ok(None), // still awaiting remaining fragments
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

    /// Reassembles a fragmented Control / CursorFastPath message; returns the full body once the
    /// last missing fragment arrives. Incomplete messages are bounded in count and expire after
    /// 5 seconds.
    fn accept_fragment(&self, plain: &[u8]) -> Option<Bytes> {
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
        if count.saturating_mul(MAX_FRAGMENT_PAYLOAD) > MAX_FRAGMENTED_MESSAGE_BYTES {
            return None;
        }

        let now = Instant::now();
        let mut guard = self.rx_fragments.lock();
        guard.retain(|_, pending| now.duration_since(pending.first_seen) <= CONTROL_REASSEMBLY_TIMEOUT);
        if !guard.contains_key(&message_id) {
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
                message_id,
                PendingControlMessage {
                    fragments: vec![None; count],
                    received: 0,
                    bytes: 0,
                    first_seen: now,
                },
            );
        }

        let pending = guard.get_mut(&message_id)?;
        if pending.fragments.len() != count || pending.fragments[index].is_some() {
            return None;
        }
        pending.bytes += chunk.len();
        if pending.bytes > MAX_FRAGMENTED_MESSAGE_BYTES {
            guard.remove(&message_id);
            return None;
        }
        pending.fragments[index] = Some(chunk);
        pending.received += 1;
        if pending.received < count {
            return None;
        }

        let pending = guard.remove(&message_id)?;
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
                remote_addr: src,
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
