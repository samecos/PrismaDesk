//! Local network-interface MAC address enumeration for signaling `Register`.
//!
//! The standalone host and the desktop client's embedded host both advertise their physical
//! NIC MAC addresses in `SignalingMessage::Register.host_mac_addrs` so a controller can later
//! send a Wake-on-LAN magic packet through `wake-buddy` or the signaling server.
//!
//! The Win32 call (`GetAdaptersAddresses`) is isolated behind `cfg(windows)`; filtering,
//! deduplication and ordering live in platform-independent helpers so they can be unit-tested
//! everywhere. Any API failure degrades safely to an empty list and never panics.

/// Windows `IF_TYPE_SOFTWARE_LOOPBACK`: software loopback pseudo-interface.
const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
/// Windows `IF_TYPE_TUNNEL`: IPv4/IPv6 tunnel pseudo-interface.
const IF_TYPE_TUNNEL: u32 = 131;
/// Windows `IF_TYPE_PPP`: PPP/dial-up link, which has no stable hardware MAC.
const IF_TYPE_PPP: u32 = 23;

/// One adapter's address facts, decoupled from Win32 types so filtering and deduplication can
/// be unit-tested on every platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AdapterAddress {
    /// `IP_ADAPTER_ADDRESSES::IfType` (IANAifType / `IF_TYPE_*`).
    if_type: u32,
    /// Whether `OperStatus` is `IfOperStatusUp` (the interface is enabled and connected).
    oper_status_up: bool,
    /// Raw `PhysicalAddress` bytes reported by the OS (up to 8 bytes in the Win32 struct).
    physical_address: [u8; 8],
    /// `PhysicalAddressLength` reported by the OS.
    physical_address_len: u32,
}

/// Returns the physical MAC addresses of enabled, non-loopback, non-tunnel network adapters.
///
/// Each address is the first six bytes of the adapter's physical address. Duplicates (for
/// example a bonded/teamed pair or virtual miniports sharing a MAC) are removed while keeping
/// the OS enumeration order stable. Returns an empty `Vec` on non-Windows platforms and whenever
/// the OS query fails; it never panics.
pub fn local_mac_addresses() -> Vec<[u8; 6]> {
    #[cfg(windows)]
    {
        platform::local_mac_addresses()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// Normalises one adapter's physical address into a six-byte MAC, or `None` when the adapter
/// must not be reported.
///
/// Rejected adapters: loopback/tunnel/PPP pseudo-interfaces, interfaces that are not up, and
/// addresses shorter than six bytes or equal to the all-zero/all-ones placeholder. Multicast
/// (group-bit) addresses are also rejected because they cannot be a NIC station address.
fn adapter_mac(candidate: &AdapterAddress) -> Option<[u8; 6]> {
    if matches!(
        candidate.if_type,
        IF_TYPE_SOFTWARE_LOOPBACK | IF_TYPE_TUNNEL | IF_TYPE_PPP
    ) {
        return None;
    }
    if !candidate.oper_status_up || candidate.physical_address_len < 6 {
        return None;
    }
    let mac: [u8; 6] = candidate.physical_address[..6].try_into().ok()?;
    if mac == [0u8; 6] || mac == [0xFFu8; 6] {
        return None;
    }
    // Bit 0 of the first octet is the I/G (individual/group) bit; a unicast station address
    // must have it cleared. This also rejects 01:00:5E.. / 33:33.. multicast placeholders.
    if mac[0] & 0x01 != 0 {
        return None;
    }
    Some(mac)
}

/// Filters `candidates` through [`adapter_mac`] and deduplicates the result, preserving the
/// first occurrence order.
fn collect_mac_addresses(candidates: &[AdapterAddress]) -> Vec<[u8; 6]> {
    let mut out: Vec<[u8; 6]> = Vec::new();
    for candidate in candidates {
        if let Some(mac) = adapter_mac(candidate) {
            if !out.contains(&mac) {
                out.push(mac);
            }
        }
    }
    out
}

#[cfg(windows)]
mod platform {
    //! Win32 `GetAdaptersAddresses` wrapper: reads `IP_ADAPTER_ADDRESSES` nodes and hands the
    //! raw facts to the platform-independent filter in the parent module.

    use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
    use windows::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
        GAA_FLAG_SKIP_UNICAST, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::AF_UNSPEC;

    use super::{AdapterAddress, collect_mac_addresses};

    /// Initial buffer size for `GetAdaptersAddresses`; the call grows it on overflow.
    const INITIAL_BUFFER_BYTES: u32 = 16 * 1024;
    /// Upper bound for a single retry buffer, guarding against a bogus required-size answer.
    const MAX_BUFFER_BYTES: u32 = 4 * 1024 * 1024;
    /// Maximum adapter nodes walked in one enumeration, guarding against a cyclic list.
    const MAX_ADAPTERS: usize = 256;

    /// Enumerates adapter addresses with `GetAdaptersAddresses`, retrying once or twice when the
    /// OS reports `ERROR_BUFFER_OVERFLOW`. Every failure path returns an empty list.
    pub(super) fn local_mac_addresses() -> Vec<[u8; 6]> {
        let flags = GAA_FLAG_SKIP_UNICAST
            | GAA_FLAG_SKIP_ANYCAST
            | GAA_FLAG_SKIP_MULTICAST
            | GAA_FLAG_SKIP_DNS_SERVER;
        let mut size = INITIAL_BUFFER_BYTES;
        for _ in 0..3 {
            // `Vec<u64>` keeps the buffer 8-byte aligned, as required by IP_ADAPTER_ADDRESSES.
            let words = usize::try_from(size)
                .unwrap_or(0)
                .div_ceil(std::mem::size_of::<u64>())
                .max(1);
            let mut buffer: Vec<u64> = vec![0; words];
            let mut buffer_len = size;
            // SAFETY: `buffer` provides `words * 8 >= size` writable, 8-byte aligned bytes and
            // stays alive across the call; `buffer_len` points to a valid in/out length. Passing
            // `None` for `reserved` is required by the API contract.
            let status = unsafe {
                GetAdaptersAddresses(
                    u32::from(AF_UNSPEC.0),
                    flags,
                    None,
                    Some(buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>()),
                    &mut buffer_len,
                )
            };
            if status == ERROR_SUCCESS.0 {
                let first = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
                return collect_from_list(first);
            }
            if status != ERROR_BUFFER_OVERFLOW.0 || buffer_len == 0 || buffer_len > MAX_BUFFER_BYTES
            {
                return Vec::new();
            }
            size = buffer_len;
        }
        Vec::new()
    }

    /// Walks the NULL-terminated adapter list inside a freshly filled buffer and applies the pure
    /// filter/deduplication helper.
    fn collect_from_list(first: *const IP_ADAPTER_ADDRESSES_LH) -> Vec<[u8; 6]> {
        let mut candidates = Vec::new();
        let mut current = first;
        let mut remaining = MAX_ADAPTERS;
        while !current.is_null() && remaining > 0 {
            remaining -= 1;
            // SAFETY: `current` points at an adapter node inside the live buffer filled by
            // `GetAdaptersAddresses`; `Next` is either null or another node in that buffer, and
            // each node is only read for the duration of this walk.
            let adapter = unsafe { &*current };
            candidates.push(AdapterAddress {
                if_type: adapter.IfType,
                oper_status_up: adapter.OperStatus == IfOperStatusUp,
                physical_address: adapter.PhysicalAddress,
                physical_address_len: adapter.PhysicalAddressLength,
            });
            current = adapter.Next;
        }
        collect_mac_addresses(&candidates)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ETHERNET: u32 = 6;
    const IEEE80211: u32 = 71;

    fn adapter(if_type: u32, oper_status_up: bool, bytes: &[u8]) -> AdapterAddress {
        let mut physical_address = [0u8; 8];
        let len = bytes.len().min(physical_address.len());
        physical_address[..len].copy_from_slice(&bytes[..len]);
        AdapterAddress {
            if_type,
            oper_status_up,
            physical_address,
            physical_address_len: bytes.len() as u32,
        }
    }

    #[test]
    fn loopback_tunnel_and_ppp_adapters_are_skipped() {
        let candidates = [
            adapter(
                IF_TYPE_SOFTWARE_LOOPBACK,
                true,
                &[0x02, 0x00, 0x00, 0x00, 0x00, 0x01],
            ),
            adapter(IF_TYPE_TUNNEL, true, &[0x00, 0x21, 0x5a, 0x11, 0x22, 0x33]),
            adapter(IF_TYPE_PPP, true, &[0x00, 0x21, 0x5a, 0x11, 0x22, 0x34]),
            adapter(ETHERNET, true, &[0x00, 0x11, 0x22, 0x33, 0x44, 0x55]),
        ];
        assert_eq!(
            collect_mac_addresses(&candidates),
            vec![[0x00, 0x11, 0x22, 0x33, 0x44, 0x55]]
        );
    }

    #[test]
    fn down_short_zero_broadcast_and_multicast_addresses_are_skipped() {
        let candidates = [
            // Disabled / disconnected adapter.
            adapter(ETHERNET, false, &[0x00, 0x11, 0x22, 0x33, 0x44, 0x01]),
            // Too short: zero length, five bytes.
            adapter(ETHERNET, true, &[]),
            adapter(IEEE80211, true, &[0x00, 0x11, 0x22, 0x33, 0x44]),
            // Empty / placeholder all-zero MAC from a virtual miniport.
            adapter(ETHERNET, true, &[0; 6]),
            // Broadcast placeholder.
            adapter(ETHERNET, true, &[0xFF; 6]),
            // Multicast/group bit set in the first octet.
            adapter(ETHERNET, true, &[0x01, 0x00, 0x5E, 0x00, 0x00, 0xFB]),
            // Valid wireless adapter survives.
            adapter(IEEE80211, true, &[0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x02]),
        ];
        assert_eq!(
            collect_mac_addresses(&candidates),
            vec![[0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x02]]
        );
    }

    #[test]
    fn six_byte_mac_takes_the_first_six_of_longer_physical_addresses() {
        let candidates = [adapter(
            ETHERNET,
            true,
            &[0x02, 0x1A, 0x2B, 0x3C, 0x4D, 0x5E, 0x6F, 0x70],
        )];
        assert_eq!(
            collect_mac_addresses(&candidates),
            vec![[0x02, 0x1A, 0x2B, 0x3C, 0x4D, 0x5E]],
            "an 8-byte physical address must be truncated to its first 6 bytes"
        );
    }

    #[test]
    fn deduplicates_and_preserves_first_seen_order() {
        let a = [0x00, 0x1A, 0x2B, 0x3C, 0x4D, 0x5E];
        let b = [0x02, 0x00, 0x00, 0x00, 0x00, 0x99];
        let c = [0x00, 0x50, 0x56, 0xC0, 0x00, 0x08];
        let candidates = [
            adapter(ETHERNET, true, &a),
            adapter(ETHERNET, true, &b),
            adapter(ETHERNET, true, &a),
            adapter(ETHERNET, true, &c),
            adapter(ETHERNET, true, &b),
        ];
        assert_eq!(collect_mac_addresses(&candidates), vec![a, b, c]);
        assert!(collect_mac_addresses(&[]).is_empty());
    }
}
