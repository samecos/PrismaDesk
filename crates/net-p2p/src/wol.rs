//! Wake-on-LAN Magic Packet parsing, construction and transmission.
//!
//! A Magic Packet is 102 bytes: six `0xFF` bytes followed by the target MAC address repeated 16
//! times. [`send_wol_magic_packet`] transmits it over UDP so a sleeping host on the LAN can be
//! woken by a broadcast, or a remote host can be woken through a port-forwarded address.
//! Used by the `wake-buddy` node and the desktop wake client.
use std::net::{Ipv4Addr, SocketAddr};

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;

use crate::NetError;

/// Parses `"AA:BB:CC:DD:EE:FF"` or `"AA-BB-CC-DD-EE-FF"` into a 6-byte hardware MAC address.
///
/// The input is trimmed, split on `:` or `-` (either separator, including mixed, is accepted),
/// and must yield exactly 6 parts, each parsed as a base-16 `u8`.
///
/// # Errors
///
/// Returns `NetError::InvalidMacAddress` (carrying the original string) when the part count is
/// not 6 or any part is not valid hexadecimal in `u8` range.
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

/// Formats a 6-byte MAC address as uppercase colon-separated hex (`AA:BB:CC:DD:EE:FF`).
pub fn format_mac_address(mac: &[u8; 6]) -> String {
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

/// Builds a standard IEEE 802.3 102-byte Wake-on-LAN Magic Packet (`6 x 0xFF` + `16 x MAC`).
///
/// Bytes `0..6` are `0xFF` and bytes `6..102` contain sixteen consecutive copies of `mac`.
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
///
/// Creates a non-blocking UDP socket of the same address family as `target` (IPv6 when `target`
/// is IPv6, otherwise IPv4), enables broadcast, binds the wildcard address on port 0, and sends
/// the 102-byte packet three times with a 15 ms delay between sends (none after the last).
///
/// # Errors
///
/// Returns `NetError::Io` for socket creation, option, bind, conversion, or send failures.
pub async fn send_wol_magic_packet(mac: &[u8; 6], target: SocketAddr) -> Result<(), NetError> {
    let domain = if target.is_ipv6() {
        Domain::IPV6
    } else {
        Domain::IPV4
    };
    let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    // Required to transmit to 255.255.255.255; harmless for unicast targets.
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
