use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket as StdUdpSocket};
use std::time::Duration;

use bytes::BytesMut;
use rand::Rng;
use tokio::net::UdpSocket;
use tokio::time::timeout;

use prismadesk_proto::{
    ChannelKind, EndpointCandidate, NatType, StunProbeMessage, TransportTier, WireHeader,
    decode_bincode, encode_bincode,
};

use crate::NetError;

/// Discovers local LAN IPv4 (`TransportTier::LanDirect`) and Global Unicast IPv6 (`TransportTier::Ipv6Direct`)
/// candidates without external Tailscale/VPN dependencies.
pub fn discover_local_interface_candidates(local_bound_port: u16) -> Vec<EndpointCandidate> {
    let mut candidates = Vec::new();

    // Probe outbound routing table for preferred LAN IPv4 address (no packets actually transmitted on UDP connect)
    if let Ok(probe4) = StdUdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) {
        if probe4.connect(("198.51.100.1", 80)).is_ok() {
            if let Ok(local_addr) = probe4.local_addr() {
                if !local_addr.ip().is_loopback() && !local_addr.ip().is_unspecified() {
                    candidates.push(EndpointCandidate {
                        tier: TransportTier::LanDirect,
                        addr: SocketAddr::new(local_addr.ip(), local_bound_port),
                        priority: 1000,
                    });
                }
            }
        }
    }

    // Probe outbound routing table for Global Unicast IPv6 address (critical for bypassing carrier IPv4 CGNAT!)
    if let Ok(probe6) = StdUdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)) {
        if probe6.connect(("2001:db8::1", 80)).is_ok() {
            if let Ok(SocketAddr::V6(v6_addr)) = probe6.local_addr() {
                let ip6 = *v6_addr.ip();
                let is_global_unicast = !ip6.is_loopback()
                    && !ip6.is_unspecified()
                    && !ip6.is_unicast_link_local()
                    && !ip6.is_unique_local();
                if is_global_unicast {
                    candidates.push(EndpointCandidate {
                        tier: TransportTier::Ipv6Direct,
                        addr: SocketAddr::new(IpAddr::V6(ip6), local_bound_port),
                        priority: 900,
                    });
                }
            }
        }
    }

    candidates
}

/// Encodes an unencrypted `StunProbeMessage` inside a `ChannelKind::StunProbe` `WireHeader` datagram.
pub fn encode_stun_datagram(msg: &StunProbeMessage) -> Result<BytesMut, NetError> {
    let body = encode_bincode(msg)?;
    let hdr = WireHeader::new(ChannelKind::StunProbe, 0, 0, 0, 0);
    let mut buf = BytesMut::with_capacity(WireHeader::LEN + body.len());
    hdr.encode(&mut buf);
    buf.extend_from_slice(&body);
    Ok(buf)
}

pub fn decode_stun_datagram(raw: &[u8]) -> Result<StunProbeMessage, NetError> {
    let hdr = WireHeader::decode(raw)?;
    if hdr.channel != ChannelKind::StunProbe {
        return Err(NetError::Protocol("not a StunProbe datagram".into()));
    }
    Ok(decode_bincode(&raw[WireHeader::LEN..])?)
}

/// Performs Dual-Port STUN probing on the caller's exact P2P `UdpSocket` against `prismadesk-serverd`
/// (`stun_primary` e.g. `:21117` and `stun_secondary` e.g. `:21118`).
/// Accurately distinguishes OpenInternet, Cone NAT, and Symmetric NAT (including exact `port_stride` delta!).
pub async fn probe_nat_and_reflexive_candidates(
    socket: &UdpSocket,
    stun_primary: SocketAddr,
    stun_secondary: SocketAddr,
    device_id: &str,
    probe_timeout: Duration,
) -> Result<(NatType, Vec<EndpointCandidate>), NetError> {
    let local_port = socket.local_addr()?.port();
    let mut candidates = discover_local_interface_candidates(local_port);

    let tx1: u64 = rand::thread_rng().r#gen();
    let tx2: u64 = rand::thread_rng().r#gen();

    let pkt1 = encode_stun_datagram(&StunProbeMessage::BindingRequest {
        transaction_id: tx1,
        device_id: device_id.to_string(),
    })?;
    let pkt2 = encode_stun_datagram(&StunProbeMessage::BindingRequest {
        transaction_id: tx2,
        device_id: device_id.to_string(),
    })?;

    let _ = socket.send_to(&pkt1, stun_primary).await;
    let _ = socket.send_to(&pkt2, stun_secondary).await;

    let mut mapped1: Option<SocketAddr> = None;
    let mut mapped2: Option<SocketAddr> = None;
    let mut buf = [0u8; 1500];

    let deadline = tokio::time::Instant::now() + probe_timeout;
    while (mapped1.is_none() || mapped2.is_none()) && tokio::time::Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        match timeout(rem, socket.recv_from(&mut buf)).await {
            Ok(Ok((n, _from))) => {
                if let Ok(StunProbeMessage::BindingResponse {
                    transaction_id,
                    mapped_addr,
                    ..
                }) = decode_stun_datagram(&buf[..n])
                {
                    if transaction_id == tx1 {
                        mapped1 = Some(mapped_addr);
                    } else if transaction_id == tx2 {
                        mapped2 = Some(mapped_addr);
                    }
                }
            }
            _ => break,
        }
    }

    let nat_type = match (mapped1, mapped2) {
        (None, None) => NatType::UdpBlocked,
        (Some(m1), None) | (None, Some(m1)) => {
            candidates.push(EndpointCandidate {
                tier: TransportTier::Ipv4HolePunch,
                addr: m1,
                priority: 700,
            });
            NatType::PortRestrictedCone
        }
        (Some(m1), Some(m2)) => {
            let matches_local = candidates.iter().any(|c| c.addr == m1);
            candidates.push(EndpointCandidate {
                tier: TransportTier::Ipv4HolePunch,
                addr: m1,
                priority: 750,
            });
            if matches_local {
                NatType::OpenInternet
            } else if m1.port() == m2.port() {
                NatType::PortRestrictedCone
            } else {
                let stride = (m2.port() as i32 - m1.port() as i32).clamp(-1024, 1024) as i16;
                NatType::Symmetric {
                    port_stride: if stride == 0 { 1 } else { stride },
                }
            }
        }
    };

    candidates.sort_by(|a, b| b.priority.cmp(&a.priority));
    candidates.dedup_by(|a, b| a.addr == b.addr);
    Ok((nat_type, candidates))
}

/// Expands peer candidates with deterministic Symmetric-NAT port predictions when `peer_nat` is `Symmetric`.
pub fn expand_hole_punch_targets(
    peer_nat: NatType,
    peer_candidates: &[EndpointCandidate],
    max_symmetric_predictions: usize,
) -> Vec<EndpointCandidate> {
    let mut targets = peer_candidates.to_vec();

    if let NatType::Symmetric { port_stride } = peer_nat {
        let step = if port_stride == 0 { 1i32 } else { port_stride as i32 };
        for base in peer_candidates
            .iter()
            .filter(|c| c.tier == TransportTier::Ipv4HolePunch)
        {
            let base_port = base.addr.port() as i32;
            for k in 1..=max_symmetric_predictions.min(24) as i32 {
                let predicted = base_port + k * step;
                if (1024..=65535).contains(&predicted) {
                    targets.push(EndpointCandidate {
                        tier: TransportTier::Ipv4HolePunch,
                        addr: SocketAddr::new(base.addr.ip(), predicted as u16),
                        priority: base.priority.saturating_sub(k as u32),
                    });
                }
            }
        }
    }

    targets.sort_by(|a, b| a.tier.cmp(&b.tier).then_with(|| b.priority.cmp(&a.priority)));
    targets.dedup_by(|a, b| a.addr == b.addr);
    targets
}
