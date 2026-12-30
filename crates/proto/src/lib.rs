//! Wire-protocol definitions shared by PrismaDesk peers and the `prismadesk-serverd` services.
//!
//! This crate is the shared contract between `desktop-client`, `host-win`, `client-core`,
//! `serverd`, `wake-buddy`, and the Flutter C ABI. It defines the fixed 28-byte outer
//! [`WireHeader`], the seven multiplexed channel kinds, default server ports, the UDP payload
//! budget, error values, and the handshake and reliable-control envelopes used on the single
//! multiplexed UDP port.
//!
//! Serialized messages use `serde` and are usually encoded with [`encode_bincode`] (bincode v2
//! standard configuration). Field order and enum variant order are therefore part of the wire
//! contract: changing or reordering existing fields or variants can break older peers, so new
//! variants should be appended and covered by wire-format tests.

use bytes::{Buf, BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Display-topology reconciliation and mapping-report messages.
pub mod display_mapping;
/// Input, cursor, clipboard, and audio protocol messages.
pub mod input_audio;
/// Seamless RemoteApp session and window-synchronization messages.
pub mod seamless;
/// Signaling, STUN, wake, power, and session control messages.
pub mod signaling_power;
/// Video track configuration, shard headers, and encoder feedback messages.
pub mod video;

pub use display_mapping::*;
pub use input_audio::*;
pub use seamless::*;
pub use signaling_power::*;
pub use video::*;

/// Magic bytes `"PRSM"` for single-port UDP demultiplexing.
pub const PRISMA_WIRE_MAGIC: u32 = 0x5052_534D;
/// Current wire-protocol version stored in [`WireHeader::version`].
///
/// [`WireHeader::decode`] rejects any packet whose version differs from this value.
pub const PRISMA_PROTOCOL_VERSION: u8 = 1;

/// Default TCP signaling port for self-hosted `prismadesk-serverd`.
pub const DEFAULT_SIGNALING_PORT: u16 = 21116;
/// Default UDP primary STUN port.
pub const DEFAULT_STUN_PRIMARY_PORT: u16 = 21117;
/// Default UDP secondary STUN port.
pub const DEFAULT_STUN_SECONDARY_PORT: u16 = 21118;
/// Default UDP relay port.
pub const DEFAULT_RELAY_UDP_PORT: u16 = 21119;
/// Default TCP relay fallback port.
///
/// Despite the constant name, the relay carries length-prefixed end-to-end encrypted payloads over
/// plain TCP on port 443 rather than TLS.
pub const DEFAULT_RELAY_TLS_PORT: u16 = 443;
/// Default UDP LAN discovery port.
pub const DEFAULT_LAN_DISCOVERY_PORT: u16 = 21120;

/// Maximum safe UDP payload size in bytes across PPPoE/IPv6/VPN paths without IP fragmentation.
pub const MAX_SAFE_UDP_MTU: usize = 1360;
/// Safe UDP payload size in bytes across Tailscale / WireGuard / VPN tunnels (1280-byte IP MTU)
/// without IP-layer fragmentation under IPv4 or IPv6 headers.
pub const TUNNEL_SAFE_UDP_MTU: usize = 1180;

/// Returns `true` when `ip` belongs to an overlay/VPN tunnel address range (such as Tailscale
/// CGNAT `100.64.0.0/10`, its IPv4-mapped IPv6 form `::ffff:100.64.0.0/10`, or Tailscale IPv6
/// ULA `fd7a:115c:a1e0::/48`) that should be treated as a WAN-constrained tunnel path.
pub fn is_overlay_or_tunnel_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let oct = v4.octets();
            oct[0] == 100 && (oct[1] & 0xC0) == 64
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_overlay_or_tunnel_ip(std::net::IpAddr::V4(v4));
            }
            let seg = v6.segments();
            seg[0] == 0xfd7a && seg[1] == 0x115c && seg[2] == 0xa1e0
        }
    }
}

/// Errors produced when encoding, decoding, or validating wire-protocol data.
#[derive(Debug, Error)]
pub enum ProtoError {
    /// A fixed-size header or field needs more bytes than the input contains.
    #[error("buffer too short: expected at least {expected} bytes, got {actual}")]
    BufferTooShort {
        /// Minimum number of bytes the decoder required.
        expected: usize,
        /// Number of bytes the input actually contained.
        actual: usize,
    },
    /// The leading four bytes did not match [`PRISMA_WIRE_MAGIC`].
    #[error("invalid PrismaDesk wire magic: 0x{0:08x}")]
    InvalidMagic(u32),
    /// The header version byte is not [`PRISMA_PROTOCOL_VERSION`].
    #[error("unsupported protocol version: {0}")]
    UnsupportedVersion(u8),
    /// The channel byte is not one of the defined [`ChannelKind`] discriminants.
    #[error("unknown channel kind tag: 0x{0:02x}")]
    UnknownChannelKind(u8),
    /// Serialization failed; contains the underlying error rendered as text.
    #[error("serialization error: {0}")]
    Encode(String),
    /// Deserialization failed; contains the underlying error rendered as text.
    #[error("deserialization error: {0}")]
    Decode(String),
}

/// Multiplexed channel identifier sharing a single UDP port (P2P or Relay).
///
/// The explicit `u8` discriminants are transmitted in [`WireHeader::channel`] and are
/// compatibility-sensitive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum ChannelKind {
    /// Dual-port STUN NAT discovery & P2P keepalive/hole-punch probe.
    StunProbe = 0x01,
    /// Ephemeral X25519 handshake used to derive the ChaCha20-Poly1305 session cipher.
    Handshake = 0x02,
    /// Reliable encrypted control message (input, seamless window tree, topology, feedback).
    Control = 0x03,
    /// Ultra-low-latency GPU video shard (data or Reed-Solomon/GF256 FEC parity shard).
    VideoShard = 0x04,
    /// Low-latency Opus or lossless PCM audio packet.
    AudioFrame = 0x05,
    /// Decoupled 0ms hardware cursor position & shape update.
    CursorFastPath = 0x06,
    /// Relay session binding & forwarding envelope.
    RelayEnvelope = 0x07,
}

impl TryFrom<u8> for ChannelKind {
    type Error = ProtoError;

    /// Maps a raw channel tag byte to its [`ChannelKind`].
    ///
    /// # Errors
    ///
    /// Returns [`ProtoError::UnknownChannelKind`] for any unrecognized byte.
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0x01 => Ok(Self::StunProbe),
            0x02 => Ok(Self::Handshake),
            0x03 => Ok(Self::Control),
            0x04 => Ok(Self::VideoShard),
            0x05 => Ok(Self::AudioFrame),
            0x06 => Ok(Self::CursorFastPath),
            0x07 => Ok(Self::RelayEnvelope),
            other => Err(ProtoError::UnknownChannelKind(other)),
        }
    }
}

/// Fixed 28-byte outer wire header used for UDP demultiplexing and as AEAD authenticated data.
///
/// On the wire all integer fields are big-endian, in the order encoded by [`WireHeader::encode`].
/// The header is also passed as AAD to ChaCha20-Poly1305, binding the channel, flags, session,
/// sequence, and timestamp to each encrypted payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireHeader {
    /// Protocol version byte; must equal [`PRISMA_PROTOCOL_VERSION`].
    pub version: u8,
    /// Multiplexed channel that determines how the payload is interpreted.
    pub channel: ChannelKind,
    /// Packet flags. Bit 0: AEAD-encrypted payload; bit 1: relayed packet; bit 2: urgent/priority
    /// QoS; bit 3: fragment of a fragmented Control/CursorFastPath/AudioFrame message; bit 4:
    /// reliable sequenced control frame; bit 5: compact control acknowledgement.
    pub flags: u16,
    /// Session identifier shared by all packets of one session.
    pub session_id: u64,
    /// Monotonically increasing per-direction packet sequence number; the session cipher uses it
    /// as the AEAD nonce counter.
    pub packet_seq: u64,
    /// Sender monotonic timestamp in microseconds for glass-to-glass latency & jitter tracking.
    pub timestamp_us: u32,
}

impl WireHeader {
    /// Encoded size of [`WireHeader`] in bytes.
    pub const LEN: usize = 28;
    /// Payload is encrypted with the session's ChaCha20-Poly1305 cipher.
    pub const FLAG_ENCRYPTED: u16 = 1 << 0;
    /// Packet was forwarded through a relay.
    pub const FLAG_RELAYED: u16 = 1 << 1;
    /// Packet has urgent/priority QoS.
    pub const FLAG_URGENT: u16 = 1 << 2;
    /// Payload is one fragment of a multi-datagram Control, CursorFastPath, or AudioFrame message.
    ///
    /// See `HybridSessionTransport::send_control` and `send_fragmentable_with_flags` in
    /// `prismadesk-net`.
    pub const FLAG_FRAGMENT: u16 = 1 << 3;
    /// Payload carries a reliable sequenced [`ReliableControlHeader`] followed by a
    /// [`ControlMessage`] and expects an explicit [`ControlAckPacket`].
    pub const FLAG_RELIABLE_CONTROL: u16 = 1 << 4;
    /// Payload is an encoded [`ControlAckPacket`] acknowledging reliable control delivery.
    pub const FLAG_CONTROL_ACK: u16 = 1 << 5;

    /// Creates a header with [`PRISMA_PROTOCOL_VERSION`] and the supplied fields.
    pub fn new(
        channel: ChannelKind,
        flags: u16,
        session_id: u64,
        packet_seq: u64,
        timestamp_us: u32,
    ) -> Self {
        Self {
            version: PRISMA_PROTOCOL_VERSION,
            channel,
            flags,
            session_id,
            packet_seq,
            timestamp_us,
        }
    }

    /// Returns `true` if [`FLAG_ENCRYPTED`](Self::FLAG_ENCRYPTED) is set.
    pub fn is_encrypted(&self) -> bool {
        (self.flags & Self::FLAG_ENCRYPTED) != 0
    }

    /// Appends the 28-byte big-endian header encoding to `dst`.
    pub fn encode(&self, dst: &mut BytesMut) {
        // Wire layout: magic u32 BE | version u8 | channel u8 | flags u16 BE |
        // session_id u64 BE | packet_seq u64 BE | timestamp_us u32 BE (28 bytes total).
        dst.reserve(Self::LEN);
        dst.put_u32(PRISMA_WIRE_MAGIC);
        dst.put_u8(self.version);
        dst.put_u8(self.channel as u8);
        dst.put_u16(self.flags);
        dst.put_u64(self.session_id);
        dst.put_u64(self.packet_seq);
        dst.put_u32(self.timestamp_us);
    }

    /// Encodes the header into a fixed 28-byte array.
    pub fn to_bytes(&self) -> [u8; Self::LEN] {
        let mut buf = BytesMut::with_capacity(Self::LEN);
        self.encode(&mut buf);
        let mut out = [0u8; Self::LEN];
        out.copy_from_slice(&buf);
        out
    }

    /// Decodes a header from the first [`LEN`](Self::LEN) bytes of `src`.
    ///
    /// Parsing is big-endian and ignores any bytes after the header.
    ///
    /// # Errors
    ///
    /// Returns [`ProtoError::BufferTooShort`] when `src` has fewer than 28 bytes,
    /// [`ProtoError::InvalidMagic`] when the magic does not match,
    /// [`ProtoError::UnsupportedVersion`] for a version other than
    /// [`PRISMA_PROTOCOL_VERSION`], or [`ProtoError::UnknownChannelKind`] for an unknown channel
    /// tag.
    pub fn decode(mut src: &[u8]) -> Result<Self, ProtoError> {
        if src.len() < Self::LEN {
            return Err(ProtoError::BufferTooShort {
                expected: Self::LEN,
                actual: src.len(),
            });
        }
        let magic = src.get_u32();
        if magic != PRISMA_WIRE_MAGIC {
            return Err(ProtoError::InvalidMagic(magic));
        }
        let version = src.get_u8();
        if version != PRISMA_PROTOCOL_VERSION {
            return Err(ProtoError::UnsupportedVersion(version));
        }
        let channel = ChannelKind::try_from(src.get_u8())?;
        let flags = src.get_u16();
        let session_id = src.get_u64();
        let packet_seq = src.get_u64();
        let timestamp_us = src.get_u32();

        Ok(Self {
            version,
            channel,
            flags,
            session_id,
            packet_seq,
            timestamp_us,
        })
    }
}

/// Ephemeral X25519 forward-secret session handshake exchanged over `ChannelKind::Handshake`
/// (protects Direct-LAN and P2P sessions against passive sniffing even when an access password is empty).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HandshakeMessage {
    /// Client-initiated handshake hello carrying the session ID and ephemeral key material.
    ClientHello {
        /// Non-zero session identifier selected by the client.
        session_id: u64,
        /// Client's ephemeral X25519 public key (32 bytes).
        client_ephemeral_pubkey: [u8; 32],
        /// Random 16-byte client nonce mixed into the handshake transcript.
        client_nonce: [u8; 16],
    },
    /// Host reply carrying its ephemeral and identity keys plus the transcript proof.
    HostHello {
        /// Session identifier echoed from `ClientHello`.
        session_id: u64,
        /// Host's ephemeral X25519 public key (32 bytes).
        host_ephemeral_pubkey: [u8; 32],
        /// Host's long-term X25519 identity public key (32 bytes).
        host_identity_pubkey: [u8; 32],
        /// Random 16-byte host nonce mixed into the handshake transcript.
        host_nonce: [u8; 16],
        /// HMAC/SHA-256 transcript proof binding `(session_id, client_ephemeral, host_ephemeral,
        /// host_identity, client_nonce, host_nonce)`.
        transcript_tag: [u8; 32],
    },
}

/// Sequenced envelope for reliable, ordered, retransmitted `ChannelKind::Control` delivery.
///
/// The header is bincode-encoded and prefixed to the bincode-encoded [`ControlMessage`] payload
/// when [`WireHeader::FLAG_RELIABLE_CONTROL`] is set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReliableControlHeader {
    /// Sequence number assigned by the sender; starts at 1.
    pub reliable_seq: u32,
    /// Highest contiguous reliable sequence number received by the sender, or 0 if none.
    pub cumulative_ack: u32,
}

/// Compact acknowledgement packet sent when `WireHeader::FLAG_CONTROL_ACK` is set on `ChannelKind::Control`.
///
/// The payload is a bincode-encoded `ControlAckPacket`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlAckPacket {
    /// Highest reliable control sequence number received contiguously.
    pub ack_seq: u32,
    /// Bitmask of the 64 sequence numbers immediately following `ack_seq` received out-of-order.
    pub selective_bitmap: u64,
}

/// Compact binary serialization helper using `bincode` v2 standard config.
///
/// # Errors
///
/// Returns [`ProtoError::Encode`] if serialization fails.
pub fn encode_bincode<T: Serialize>(msg: &T) -> Result<Bytes, ProtoError> {
    bincode::serde::encode_to_vec(msg, bincode::config::standard())
        .map(Bytes::from)
        .map_err(|e| ProtoError::Encode(e.to_string()))
}

/// Compact binary deserialization helper using `bincode` v2 standard config.
///
/// Trailing bytes after the decoded value are ignored.
///
/// # Errors
///
/// Returns [`ProtoError::Decode`] if deserialization fails.
pub fn decode_bincode<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T, ProtoError> {
    // The consumed length is not checked against `bytes.len()`, so trailing bytes are ignored.
    let (val, _) = bincode::serde::decode_from_slice(bytes, bincode::config::standard())
        .map_err(|e| ProtoError::Decode(e.to_string()))?;
    Ok(val)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_header_roundtrip() {
        let hdr = WireHeader::new(
            ChannelKind::VideoShard,
            WireHeader::FLAG_ENCRYPTED | WireHeader::FLAG_URGENT,
            0xDEAD_BEEF_CAFE_BABE,
            42,
            123_456,
        );
        let raw = hdr.to_bytes();
        assert_eq!(raw.len(), WireHeader::LEN);
        let decoded = WireHeader::decode(&raw).expect("valid wire header");
        assert_eq!(decoded, hdr);
        assert!(decoded.is_encrypted());
    }

    #[test]
    fn control_message_roundtrip() {
        let msg = ControlMessage::Ping {
            client_send_us: 999_111,
        };
        let encoded = encode_bincode(&msg).expect("encode control");
        let decoded: ControlMessage = decode_bincode(&encoded).expect("decode control");
        assert_eq!(decoded, msg);
    }

    #[test]
    fn overlay_and_tunnel_ip_detection_covers_tailscale_v4_mapped_and_v6() {
        use std::net::IpAddr;
        assert!(is_overlay_or_tunnel_ip("100.64.0.1".parse::<IpAddr>().unwrap()));
        assert!(is_overlay_or_tunnel_ip("100.127.255.254".parse::<IpAddr>().unwrap()));
        assert!(is_overlay_or_tunnel_ip(
            "::ffff:100.100.100.100".parse::<IpAddr>().unwrap()
        ));
        assert!(is_overlay_or_tunnel_ip(
            "fd7a:115c:a1e0::1234".parse::<IpAddr>().unwrap()
        ));
        assert!(!is_overlay_or_tunnel_ip("100.63.255.255".parse::<IpAddr>().unwrap()));
        assert!(!is_overlay_or_tunnel_ip("100.128.0.1".parse::<IpAddr>().unwrap()));
        assert!(!is_overlay_or_tunnel_ip("192.168.1.10".parse::<IpAddr>().unwrap()));
        assert!(!is_overlay_or_tunnel_ip("10.0.0.5".parse::<IpAddr>().unwrap()));
        assert!(!is_overlay_or_tunnel_ip("fd00::1".parse::<IpAddr>().unwrap()));
    }
}
