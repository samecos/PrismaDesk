use bytes::{Buf, BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub mod display_mapping;
pub mod input_audio;
pub mod seamless;
pub mod signaling_power;
pub mod video;

pub use display_mapping::*;
pub use input_audio::*;
pub use seamless::*;
pub use signaling_power::*;
pub use video::*;

/// Magic bytes `"PRSM"` for single-port UDP demultiplexing.
pub const PRISMA_WIRE_MAGIC: u32 = 0x5052_534D;
pub const PRISMA_PROTOCOL_VERSION: u8 = 1;

/// Default ports for self-hosted `prismadesk-serverd`.
pub const DEFAULT_SIGNALING_PORT: u16 = 21116;
pub const DEFAULT_STUN_PRIMARY_PORT: u16 = 21117;
pub const DEFAULT_STUN_SECONDARY_PORT: u16 = 21118;
pub const DEFAULT_RELAY_UDP_PORT: u16 = 21119;
pub const DEFAULT_RELAY_TLS_PORT: u16 = 443;
pub const DEFAULT_LAN_DISCOVERY_PORT: u16 = 21120;

/// Maximum safe UDP payload size across PPPoE/IPv6/VPN paths without IP fragmentation.
pub const MAX_SAFE_UDP_MTU: usize = 1360;

#[derive(Debug, Error)]
pub enum ProtoError {
    #[error("buffer too short: expected at least {expected} bytes, got {actual}")]
    BufferTooShort { expected: usize, actual: usize },
    #[error("invalid PrismaDesk wire magic: 0x{0:08x}")]
    InvalidMagic(u32),
    #[error("unsupported protocol version: {0}")]
    UnsupportedVersion(u8),
    #[error("unknown channel kind tag: 0x{0:02x}")]
    UnknownChannelKind(u8),
    #[error("serialization error: {0}")]
    Encode(String),
    #[error("deserialization error: {0}")]
    Decode(String),
}

/// Multiplexed channel identifier sharing a single UDP port (P2P or Relay).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum ChannelKind {
    /// Dual-port STUN NAT discovery & P2P keepalive/hole-punch probe.
    StunProbe = 0x01,
    /// X25519 + ChaCha20-Poly1305 session handshake & key rotation.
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

/// Fixed 28-byte outer wire header for zero-allocation UDP packet demultiplexing
/// and AEAD nonce/AAD binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireHeader {
    pub version: u8,
    pub channel: ChannelKind,
    /// Bit 0: AEAD encrypted payload; Bit 1: Relayed packet; Bit 2: Urgent/Priority QoS;
    /// Bit 3: payload is one fragment of a fragmented Control / CursorFastPath message.
    pub flags: u16,
    pub session_id: u64,
    /// Monotonically increasing per-direction packet sequence (doubles as unique AEAD nonce Counter).
    pub packet_seq: u64,
    /// Sender monotonic timestamp in microseconds for glass-to-glass latency & jitter tracking.
    pub timestamp_us: u32,
}

impl WireHeader {
    pub const LEN: usize = 28;
    pub const FLAG_ENCRYPTED: u16 = 1 << 0;
    pub const FLAG_RELAYED: u16 = 1 << 1;
    pub const FLAG_URGENT: u16 = 1 << 2;
    /// Payload is one fragment of a multi-datagram Control message (see `HybridSessionTransport::send_control`).
    pub const FLAG_FRAGMENT: u16 = 1 << 3;
    /// Payload carries a reliable sequenced `ReliableControlFrame` expecting an explicit `ControlAck`.
    pub const FLAG_RELIABLE_CONTROL: u16 = 1 << 4;
    /// Payload carries a compact `ControlAckPacket` acknowledging reliable control delivery.
    pub const FLAG_CONTROL_ACK: u16 = 1 << 5;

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

    pub fn is_encrypted(&self) -> bool {
        (self.flags & Self::FLAG_ENCRYPTED) != 0
    }

    pub fn encode(&self, dst: &mut BytesMut) {
        dst.reserve(Self::LEN);
        dst.put_u32(PRISMA_WIRE_MAGIC);
        dst.put_u8(self.version);
        dst.put_u8(self.channel as u8);
        dst.put_u16(self.flags);
        dst.put_u64(self.session_id);
        dst.put_u64(self.packet_seq);
        dst.put_u32(self.timestamp_us);
    }

    pub fn to_bytes(&self) -> [u8; Self::LEN] {
        let mut buf = BytesMut::with_capacity(Self::LEN);
        self.encode(&mut buf);
        let mut out = [0u8; Self::LEN];
        out.copy_from_slice(&buf);
        out
    }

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
    ClientHello {
        session_id: u64,
        client_ephemeral_pubkey: [u8; 32],
        client_nonce: [u8; 16],
    },
    HostHello {
        session_id: u64,
        host_ephemeral_pubkey: [u8; 32],
        host_identity_pubkey: [u8; 32],
        host_nonce: [u8; 16],
        /// HMAC/SHA-256 transcript proof binding `(session_id, client_ephemeral, host_ephemeral, nonces)`.
        transcript_tag: [u8; 32],
    },
}

/// Sequenced envelope for reliable, ordered, retransmitted `ChannelKind::Control` delivery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReliableControlHeader {
    pub reliable_seq: u32,
    pub cumulative_ack: u32,
}

/// Compact acknowledgement packet sent when `WireHeader::FLAG_CONTROL_ACK` is set on `ChannelKind::Control`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlAckPacket {
    pub ack_seq: u32,
    /// Bitmask of the 64 sequence numbers immediately following `ack_seq` received out-of-order.
    pub selective_bitmap: u64,
}

/// Compact binary serialization helper using `bincode` v2 standard config.
pub fn encode_bincode<T: Serialize>(msg: &T) -> Result<Bytes, ProtoError> {
    bincode::serde::encode_to_vec(msg, bincode::config::standard())
        .map(Bytes::from)
        .map_err(|e| ProtoError::Encode(e.to_string()))
}

/// Compact binary deserialization helper using `bincode` v2 standard config.
pub fn decode_bincode<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T, ProtoError> {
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
}
