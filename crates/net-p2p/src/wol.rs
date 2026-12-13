use std::net::{Ipv4Addr, SocketAddr};

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;

use crate::NetError;

/// Parses `"AA:BB:CC:DD:EE:FF"` or `"AA-BB-CC-DD-EE-FF"` into a 6-byte hardware MAC address.
pub fn parse_mac_address(s: &str) -> Result<[u8; 6], NetError> {
    let cleaned: Vec<&str> = s.trim().split([':', '-']).collect();
    if cleaned.len() != 6 {
        return Err(NetError::InvalidMacAddress(s.to_string()));
    }
    let mut mac = [0u8; 6];
    for (i, part) in cleaned.iter().enumerate() {
        mac[i] = u8::from_str_radix(part, 16)
            .map_err(|_| NetError::InvalidMacAddress(s.to_string()))?;
    }
    Ok(mac)
}

pub fn format_mac_address(mac: &[u8; 6]) -> String {
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

/// Builds a standard IEEE 802.3 102-byte Wake-on-LAN Magic Packet (`6 x 0xFF` + `16 x MAC`).
pub fn build_wol_magic_packet(mac: &[u8; 6]) -> [u8; 102] {
    let mut pkt = [0xFFu8; 102];
    for i in 0..16 {
        let offset = 6 + i * 6;
        pkt[offset..offset + 6].copy_from_slice(mac);
    }
    pkt
}

/// Broadcasts or unicasts a Wake-on-LAN Magic Packet (supports both `255.255.255.255:9` LAN broadcast
/// and router DDNS/port-forwarded WAN Direct WoL).
pub async fn send_wol_magic_packet(mac: &[u8; 6], target: SocketAddr) -> Result<(), NetError> {
    let domain = if target.is_ipv6() {
        Domain::IPV6
    } else {
        Domain::IPV4
    };
    let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_broadcast(true)?;
    sock.set_nonblocking(true)?;
    let bind_addr: SocketAddr = if target.is_ipv6() {
        "[::]:0".parse().expect("valid ipv6 unspec")
    } else {
        SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0)
    };
    sock.bind(&bind_addr.into())?;

    let udp = UdpSocket::from_std(sock.into())?;
    let packet = build_wol_magic_packet(mac);
    // Send 3 times spaced 15ms apart to guard against switch/NIC sleep wake-filter packet drop
    for i in 0..3 {
        udp.send_to(&packet, target).await?;
        if i < 2 {
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
    }
    Ok(())
}
