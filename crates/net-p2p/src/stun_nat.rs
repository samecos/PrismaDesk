//! STUN binding probes and NAT traversal candidate discovery.
//!
//! [`probe_nat_and_reflexive_candidates`] sends `StunProbeMessage::BindingRequest` datagrams from
//! the caller's P2P UDP socket to a primary and a secondary STUN endpoint to learn the
//! NAT-mapped public address for each destination, derives a `NatType` (including the port
//! stride of symmetric NAT), and concurrently probes the local gateway with NAT-PMP / PCP to
//! obtain a `TransportTier::UpnpMapped` candidate. Local interface candidates
//! (`TransportTier::LanDirect` and `TransportTier::Ipv6Direct`) are discovered by asking the OS
//! routing table which source address an outbound UDP socket would use.
//!
//! [`expand_hole_punch_targets`] turns a remote symmetric NAT's measured stride into predicted
//! hole-punch ports. Probe datagrams use `ChannelKind::StunProbe` headers and are not encrypted.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket as StdUdpSocket};
use std::time::Duration;

use bytes::BytesMut;
use rand::{Rng, RngExt};
use tokio::net::UdpSocket;
use tokio::time::timeout;

use prismadesk_proto::{
    ChannelKind, EndpointCandidate, NatType, StunProbeMessage, TransportTier, WireHeader,
    decode_bincode, encode_bincode,
};

use crate::{NetError, normalize_socket_addr, send_udp_dual_stack};

/// Default NAT-PMP / PCP router port (RFC 6886 / RFC 6887).
pub const NAT_PMP_PORT: u16 = 5351;
/// Hard timeout for local gateway NAT-PMP / PCP probe so non-NAT-PMP networks never stall.
pub const NAT_PMP_PROBE_TIMEOUT: Duration = Duration::from_millis(120);

/// Returns the preferred outbound IPv4 address by connecting a UDP socket to a documentation
/// address (`198.51.100.1:80`, TEST-NET-2).
///
/// UDP `connect` only selects a route and source address through the OS routing table and sends
/// no packets. Returns `None` when the socket cannot be created or connected, or when the chosen
/// address is loopback or unspecified.
fn discover_preferred_lan_ipv4() -> Option<Ipv4Addr> {
    let probe4 = StdUdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    probe4.connect(("198.51.100.1", 80)).ok()?;
    match probe4.local_addr().ok()?.ip() {
        IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_unspecified() => Some(v4),
        _ => None,
    }
}

/// Infers candidate default-gateway IPv4 addresses (`.1` and `.254` in the same /24) for a
/// private (RFC 1918) or CGNAT (`100.64.0.0/10`) local address.
///
/// Returns an empty vector for other address ranges. The local address itself is never included,
/// and `.254` is skipped when it duplicates `.1`.
fn infer_default_gateways(local_ip: Ipv4Addr) -> Vec<Ipv4Addr> {
    let oct = local_ip.octets();
    let is_private_or_cgnat = local_ip.is_private() || (oct[0] == 100 && (64..=127).contains(&oct[1]));
    if !is_private_or_cgnat {
        return Vec::new();
    }
    let mut gateways = Vec::with_capacity(2);
    let gw1 = Ipv4Addr::new(oct[0], oct[1], oct[2], 1);
    if gw1 != local_ip {
        gateways.push(gw1);
    }
    let gw254 = Ipv4Addr::new(oct[0], oct[1], oct[2], 254);
    if gw254 != local_ip && !gateways.contains(&gw254) {
        gateways.push(gw254);
    }
    gateways
}

/// Probes a specific NAT-PMP / PCP gateway (`gateway_addr`, typically `<router_ip>:5351`) to map
/// `internal_port` (UDP) and discover a `TransportTier::UpnpMapped` public candidate within `probe_timeout`.
///
/// The timeout is `probe_timeout` clamped to 15–120 ms. A fresh wildcard-bound UDP socket is used
/// for the exchange: it sends a NAT-PMP external-address request (opcode 0) and a UDP mapping
/// request (opcode 1) for `internal_port` with `lifetime_secs`, falling back once to a PCP v2 MAP
/// request if the gateway answers UNSUPP_VERSION (result code 1). Replies are accepted only from
/// the gateway's IP address (after IPv4-mapped normalization) and parsed as NAT-PMP external
/// address, NAT-PMP UDP mapping, or PCP MAP responses. Returns a `TransportTier::UpnpMapped`
/// candidate with priority 850 once both a public IP and mapped port are known; a successful PCP
/// response returns immediately.
///
/// # Errors
///
/// Propagates only UDP socket bind failures; send failures are ignored, and receive timeouts or
/// errors end the probe loop, returning `Ok(None)` if no mapping was completed.
pub async fn probe_nat_pmp_gateway(
    gateway_addr: SocketAddr,
    local_client_ip: Option<Ipv4Addr>,
    internal_port: u16,
    lifetime_secs: u32,
    probe_timeout: Duration,
) -> Result<Option<EndpointCandidate>, NetError> {
    if internal_port == 0 {
        return Ok(None);
    }
    let bounded_timeout = probe_timeout.min(NAT_PMP_PROBE_TIMEOUT).max(Duration::from_millis(15));
    let bind_addr: SocketAddr = if gateway_addr.is_ipv6() {
        (Ipv6Addr::UNSPECIFIED, 0).into()
    } else {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    };
    let sock = UdpSocket::bind(bind_addr).await?;

    // 1. Send RFC 6886 NAT-PMP External Address Request (opcode 0) + UDP Map Request (opcode 1)
    // The external-address request is the 2-byte header [version=0, opcode=0].
    // UDP Map Request layout (12 bytes): [version=0][opcode=1][reserved: 2B]
    // [internal port: u16 BE][suggested external port: u16 BE][lifetime: u32 BE].
    let ext_addr_req = [0u8, 0u8];
    let mut udp_map_req = [0u8; 12];
    udp_map_req[0] = 0; // version 0 (NAT-PMP)
    udp_map_req[1] = 1; // opcode 1 (Map UDP)
    udp_map_req[4..6].copy_from_slice(&internal_port.to_be_bytes());
    udp_map_req[6..8].copy_from_slice(&internal_port.to_be_bytes());
    udp_map_req[8..12].copy_from_slice(&lifetime_secs.to_be_bytes());

    let _ = sock.send_to(&ext_addr_req, gateway_addr).await;
    let _ = sock.send_to(&udp_map_req, gateway_addr).await;

    let mut pcp_nonce = [0u8; 12];
    rand::rng().fill_bytes(&mut pcp_nonce);
    let mut sent_pcp_fallback = false;

    let mut ext_ip: Option<IpAddr> = None;
    let mut ext_port: Option<u16> = None;
    let mut buf = [0u8; 256];
    let deadline = tokio::time::Instant::now() + bounded_timeout;

    while tokio::time::Instant::now() < deadline {
        if let (Some(ip), Some(port)) = (ext_ip, ext_port) {
            return Ok(Some(EndpointCandidate {
                tier: TransportTier::UpnpMapped,
                addr: SocketAddr::new(ip, port),
                priority: 850,
            }));
        }
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Ok(Ok((n, from))) = timeout(rem, sock.recv_from(&mut buf)).await else {
            break;
        };
        if normalize_socket_addr(from).ip() != normalize_socket_addr(gateway_addr).ip() {
            continue;
        }
        let pkt = &buf[..n];

        // Check if gateway requested PCP v2 (NAT-PMP UNSUPP_VERSION result_code == 1)
        if n >= 4 && !sent_pcp_fallback {
            let result_code = u16::from_be_bytes([pkt[2], pkt[3]]);
            if result_code == 1 {
                sent_pcp_fallback = true;
                let client_v4 = local_client_ip.unwrap_or(Ipv4Addr::UNSPECIFIED);
                // PCP MAP request (60 bytes): [version=2][opcode=1][reserved: 2B][lifetime: u32 BE]
                // [client IP: IPv4-mapped 16B][nonce: 12B][protocol=17 UDP][reserved: 3B]
                // [internal port: u16 BE][suggested external port: u16 BE]
                // [suggested external IP: 16B].
                let mut pcp_req = [0u8; 60];
                pcp_req[0] = 2; // PCP v2
                pcp_req[1] = 1; // MAP opcode
                pcp_req[4..8].copy_from_slice(&lifetime_secs.to_be_bytes());
                pcp_req[8..24].copy_from_slice(&client_v4.to_ipv6_mapped().octets());
                pcp_req[24..36].copy_from_slice(&pcp_nonce);
                pcp_req[36] = 17; // UDP
                pcp_req[40..42].copy_from_slice(&internal_port.to_be_bytes());
                pcp_req[42..44].copy_from_slice(&internal_port.to_be_bytes());
                pcp_req[44..60].copy_from_slice(&Ipv4Addr::UNSPECIFIED.to_ipv6_mapped().octets());
                let _ = sock.send_to(&pcp_req, gateway_addr).await;
                continue;
            }
        }

        // Parse NAT-PMP External Address Response (12 bytes, version 0, opcode 128)
        // Result code is bytes 2..4 (0 = success); the external IPv4 address is bytes 8..12.
        if n >= 12 && pkt[0] == 0 && pkt[1] == 128 && u16::from_be_bytes([pkt[2], pkt[3]]) == 0 {
            let v4 = Ipv4Addr::new(pkt[8], pkt[9], pkt[10], pkt[11]);
            if !v4.is_unspecified() && !v4.is_loopback() {
                ext_ip = Some(IpAddr::V4(v4));
            }
        }
        // Parse NAT-PMP UDP Mapping Response (16 bytes, version 0, opcode 129)
        // Bytes 8..10 echo the internal port, 10..12 hold the mapped port, 12..16 the lifetime.
        else if n >= 16 && pkt[0] == 0 && pkt[1] == 129 && u16::from_be_bytes([pkt[2], pkt[3]]) == 0
        {
            let resp_internal = u16::from_be_bytes([pkt[8], pkt[9]]);
            let mapped_port = u16::from_be_bytes([pkt[10], pkt[11]]);
            let mapped_lifetime = u32::from_be_bytes([pkt[12], pkt[13], pkt[14], pkt[15]]);
            if resp_internal == internal_port && mapped_port > 0 && mapped_lifetime > 0 {
                ext_port = Some(mapped_port);
            }
        }
        // Parse RFC 6887 PCP v2 MAP Response (60 bytes, version 2, opcode 0x81, result 0)
        // Nonce (bytes 24..36) must match; bytes 42..44 hold the assigned port and 44..60 the
        // external address as IPv4-mapped IPv6 or native IPv6.
        else if n >= 60 && pkt[0] == 2 && pkt[1] == 0x81 && pkt[3] == 0 {
            if pkt[24..36] == pcp_nonce && u16::from_be_bytes([pkt[40], pkt[41]]) == internal_port {
                let mapped_port = u16::from_be_bytes([pkt[42], pkt[43]]);
                let mut raw_ip = [0u8; 16];
                raw_ip.copy_from_slice(&pkt[44..60]);
                let v6 = Ipv6Addr::from(raw_ip);
                let ip = match v6.to_ipv4_mapped() {
                    Some(v4) if !v4.is_unspecified() && !v4.is_loopback() => Some(IpAddr::V4(v4)),
                    None if !v6.is_unspecified() && !v6.is_loopback() => Some(IpAddr::V6(v6)),
                    _ => None,
                };
                if let Some(valid_ip) = ip {
                    if mapped_port > 0 {
                        return Ok(Some(EndpointCandidate {
                            tier: TransportTier::UpnpMapped,
                            addr: SocketAddr::new(valid_ip, mapped_port),
                            priority: 850,
                        }));
                    }
                }
            }
        }
    }

    if let (Some(ip), Some(port)) = (ext_ip, ext_port) {
        return Ok(Some(EndpointCandidate {
            tier: TransportTier::UpnpMapped,
            addr: SocketAddr::new(ip, port),
            priority: 850,
        }));
    }

    Ok(None)
}

/// Best-effort bounded (`<= 120ms`) NAT-PMP / PCP discovery against the inferred default LAN gateway.
///
/// Discovers the preferred LAN IPv4 address, derives candidate gateways with
/// `infer_default_gateways`, and probes each on [`NAT_PMP_PORT`] (`5351`) with a 3600-second
/// mapping lifetime and a budget of `probe_timeout` capped at [`NAT_PMP_PROBE_TIMEOUT`]. Returns
/// the first candidate found, or `None` when no local IPv4 address exists or no gateway answers.
pub async fn try_discover_nat_pmp_candidate(
    internal_port: u16,
    probe_timeout: Duration,
) -> Option<EndpointCandidate> {
    let local_ip = discover_preferred_lan_ipv4()?;
    let gateways = infer_default_gateways(local_ip);
    let budget = probe_timeout.min(NAT_PMP_PROBE_TIMEOUT);
    for gw in gateways {
        let gw_addr = SocketAddr::new(IpAddr::V4(gw), NAT_PMP_PORT);
        if let Ok(Some(cand)) =
            probe_nat_pmp_gateway(gw_addr, Some(local_ip), internal_port, 3600, budget).await
        {
            return Some(cand);
        }
    }
    None
}

/// Discovers local LAN IPv4 (`TransportTier::LanDirect`) and Global Unicast IPv6 (`TransportTier::Ipv6Direct`)
/// candidates without external Tailscale/VPN dependencies.
///
/// Both addresses come from asking the OS routing table which source address an outbound UDP
/// socket would use (no packets are sent). The IPv4 candidate has priority 1000 and is skipped
/// for loopback or unspecified results; the IPv6 candidate has priority 900 and is included only
/// when it is not loopback, unspecified, link-local or unique-local.
pub fn discover_local_interface_candidates(local_bound_port: u16) -> Vec<EndpointCandidate> {
    let mut candidates = Vec::new();

    // Probe outbound routing table for preferred LAN IPv4 address (no packets actually transmitted on UDP connect)
    if let Some(v4) = discover_preferred_lan_ipv4() {
        candidates.push(EndpointCandidate {
            tier: TransportTier::LanDirect,
            addr: SocketAddr::new(IpAddr::V4(v4), local_bound_port),
            priority: 1000,
        });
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
///
/// The header is built with zero flags, `session_id = 0`, `packet_seq = 0` and
/// `timestamp_us = 0`, followed by the bincode-encoded message.
///
/// # Errors
///
/// Returns `NetError::Proto` if the message cannot be bincode-encoded.
pub fn encode_stun_datagram(msg: &StunProbeMessage) -> Result<BytesMut, NetError> {
    let body = encode_bincode(msg)?;
    let hdr = WireHeader::new(ChannelKind::StunProbe, 0, 0, 0, 0);
    let mut buf = BytesMut::with_capacity(WireHeader::LEN + body.len());
    hdr.encode(&mut buf);
    buf.extend_from_slice(&body);
    Ok(buf)
}

/// Decodes a `ChannelKind::StunProbe` datagram into its `StunProbeMessage`.
///
/// # Errors
///
/// Returns `NetError::Proto` if the `WireHeader` or bincode body cannot be decoded, and
/// `NetError::Protocol` if the header channel is not `ChannelKind::StunProbe`.
pub fn decode_stun_datagram(raw: &[u8]) -> Result<StunProbeMessage, NetError> {
    let hdr = WireHeader::decode(raw)?;
    if hdr.channel != ChannelKind::StunProbe {
        return Err(NetError::Protocol("not a StunProbe datagram".into()));
    }
    Ok(decode_bincode(&raw[WireHeader::LEN..])?)
}

/// Performs Dual-Port STUN probing (with up to 3 automatic retries on UDP packet loss) AND
/// concurrent bounded (`<=120ms`) NAT-PMP / PCP router mapping discovery on the caller's P2P `UdpSocket`.
/// Accurately distinguishes OpenInternet, Cone NAT, and Symmetric NAT (including exact `port_stride` delta!).
///
/// Starts from local interface candidates for the socket's local port, then sends two
/// `BindingRequest`s with random `transaction_id`s from `socket` to `stun_primary` and
/// `stun_secondary`. Each endpoint is retried while unanswered, up to 3 attempts with a retry
/// step of `probe_timeout / 3` clamped to 15–250 ms within the overall `probe_timeout`.
/// Responses are matched by transaction ID and their `mapped_addr` is normalized. NAT-PMP / PCP
/// discovery runs concurrently with a budget of `min(probe_timeout, NAT_PMP_PROBE_TIMEOUT)`.
///
/// Classification: no responses yields `NatType::UdpBlocked`; a single response adds an
/// `Ipv4HolePunch` candidate with priority 700 and yields `PortRestrictedCone`; both responses
/// add the primary mapping with priority 750 and yield `OpenInternet` when that mapping equals a
/// discovered `LanDirect` address, `PortRestrictedCone` when both mapped ports match, and
/// `NatType::Symmetric { port_stride }` otherwise, where `port_stride` is
/// `secondary_port - primary_port` clamped to `-1024..=1024` (with zero replaced by 1).
/// `FullCone` and `RestrictedCone` are not produced here. Candidates are sorted by descending
/// priority, and consecutive duplicates with the same address and tier are removed.
///
/// # Errors
///
/// Returns I/O errors from reading the local socket address or errors encoding the STUN
/// requests.
pub async fn probe_nat_and_reflexive_candidates(
    socket: &UdpSocket,
    stun_primary: SocketAddr,
    stun_secondary: SocketAddr,
    device_id: &str,
    probe_timeout: Duration,
) -> Result<(NatType, Vec<EndpointCandidate>), NetError> {
    let local_port = socket.local_addr()?.port();
    let mut candidates = discover_local_interface_candidates(local_port);

    // Random per-probe transaction IDs pair each response with the endpoint that was probed.
    let (tx1, tx2): (u64, u64) = {
        let mut rng = rand::rng();
        (rng.random(), rng.random())
    };

    let pkt1 = encode_stun_datagram(&StunProbeMessage::BindingRequest {
        transaction_id: tx1,
        device_id: device_id.to_string(),
    })?;
    let pkt2 = encode_stun_datagram(&StunProbeMessage::BindingRequest {
        transaction_id: tx2,
        device_id: device_id.to_string(),
    })?;

    let stun_fut = async {
        let mut mapped1: Option<SocketAddr> = None;
        let mut mapped2: Option<SocketAddr> = None;
        let mut buf = [0u8; 1500];

        // Retry unanswered probes up to 3 times, each attempt bounded by a clamped retry step.
        let max_attempts = 3usize;
        let retry_interval = (probe_timeout / max_attempts as u32)
            .min(Duration::from_millis(250))
            .max(Duration::from_millis(15));
        let overall_deadline = tokio::time::Instant::now() + probe_timeout;

        for attempt in 0..max_attempts {
            if mapped1.is_some() && mapped2.is_some() {
                break;
            }
            if tokio::time::Instant::now() >= overall_deadline {
                break;
            }
            if mapped1.is_none() {
                let _ = send_udp_dual_stack(socket, &pkt1, stun_primary).await;
            }
            if mapped2.is_none() {
                let _ = send_udp_dual_stack(socket, &pkt2, stun_secondary).await;
            }

            let attempt_deadline = if attempt + 1 == max_attempts {
                overall_deadline
            } else {
                (tokio::time::Instant::now() + retry_interval).min(overall_deadline)
            };

            while (mapped1.is_none() || mapped2.is_none())
                && tokio::time::Instant::now() < attempt_deadline
            {
                let rem = attempt_deadline.saturating_duration_since(tokio::time::Instant::now());
                match timeout(rem, socket.recv_from(&mut buf)).await {
                    Ok(Ok((n, _from))) => {
                        if let Ok(StunProbeMessage::BindingResponse {
                            transaction_id,
                            mapped_addr,
                            ..
                        }) = decode_stun_datagram(&buf[..n])
                        {
                            let clean_addr = normalize_socket_addr(mapped_addr);
                            if transaction_id == tx1 {
                                mapped1 = Some(clean_addr);
                            } else if transaction_id == tx2 {
                                mapped2 = Some(clean_addr);
                            }
                        }
                    }
                    _ => break,
                }
            }
        }
        (mapped1, mapped2)
    };

    let pmp_budget = probe_timeout.min(NAT_PMP_PROBE_TIMEOUT);
    let ((mapped1, mapped2), nat_pmp_cand) =
        tokio::join!(stun_fut, try_discover_nat_pmp_candidate(local_port, pmp_budget));

    if let Some(upnp_cand) = nat_pmp_cand {
        candidates.push(upnp_cand);
    }

    // Classify the NAT from which endpoints answered and whether their mapped ports match.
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
            let matches_local = candidates
                .iter()
                .any(|c| c.tier == TransportTier::LanDirect && c.addr == m1);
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
                // Ports differ in this branch, so the clamped difference is non-zero; the guard is
                // defensive.
                let stride = (m2.port() as i32 - m1.port() as i32).clamp(-1024, 1024) as i16;
                NatType::Symmetric {
                    port_stride: if stride == 0 { 1 } else { stride },
                }
            }
        }
    };

    candidates.sort_by(|a, b| b.priority.cmp(&a.priority));
    candidates.dedup_by(|a, b| a.addr == b.addr && a.tier == b.tier);
    Ok((nat_type, candidates))
}

/// Expands peer candidates with deterministic Symmetric-NAT port predictions when `peer_nat` is `Symmetric`.
///
/// Starts from a clone of `peer_candidates`. When `peer_nat` is
/// `NatType::Symmetric { port_stride }`, each `TransportTier::Ipv4HolePunch` candidate generates
/// predictions `base_port + k * step` for `k = 1..=min(max_symmetric_predictions, 24)` (a zero
/// stride is treated as 1), keeping only ports in `1024..=65535` with priority
/// `base.priority.saturating_sub(k)`. Results are sorted by tier ascending then priority
/// descending, and consecutive entries with the same address are deduplicated.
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
            // Predict the next ports the peer's symmetric NAT is expected to allocate
            // along its stride.
            let base_port = base.addr.port() as i32;
            for k in 1..=max_symmetric_predictions.min(24) as i32 {
                let predicted = base_port + k * step;
                // Skip predicted ports outside the unprivileged range.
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
