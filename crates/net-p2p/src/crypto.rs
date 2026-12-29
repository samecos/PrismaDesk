//! Device identity, session key agreement, AEAD sealing and anti-replay protection.
//!
//! Media and control datagrams are encrypted end-to-end with `ChaCha20-Poly1305`. The 28-byte
//! `WireHeader` is authenticated as AEAD additional data (AAD) and the nonce is derived from
//! the header's `session_id` and `packet_seq`. Keys are derived with HKDF-SHA256 from either a
//! static X25519 ECDH shared secret ([`SessionCipher::from_ecdh`]) or the ephemeral handshake
//! ([`perform_client_ephemeral_handshake`] / [`respond_host_ephemeral_handshake`]). The
//! ephemeral handshake key schedule depends only on the ephemeral X25519 ECDH shared secret and
//! the handshake transcript, never on the access password: `HostHello` carries no
//! password-derived output, so an anonymous peer cannot test password guesses offline. Password
//! authentication happens only after the handshake, inside the encrypted channel, through
//! `ControlMessage::Authenticate`.
//!
//! Traffic is split by direction: both peers expand a client-to-host and a host-to-client key
//! from the same shared secret, and `is_initiator` selects which becomes TX and which becomes RX.
//! The receiver keeps a 65536-packet sliding anti-replay bitmap (`ReplayWindow`).
//!
//! This module also contains helpers for dual-stack UDP sockets (IPv4 and IPv4-mapped IPv6
//! addresses) shared by the transport and NAT traversal code.
use std::net::{IpAddr, SocketAddr, SocketAddrV6};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use chacha20poly1305::{
    ChaCha20Poly1305, KeyInit, Nonce,
    aead::{AeadInOut, Payload},
};
use hkdf::Hkdf;
use parking_lot::Mutex;
use rand::Rng;
use sha2::{Digest, Sha256};
use tokio::net::UdpSocket;
use x25519_dalek::{PublicKey, StaticSecret};

use prismadesk_proto::{
    ChannelKind, HandshakeMessage, TransportTier, WireHeader, decode_bincode, encode_bincode,
};

use crate::NetError;

/// Number of 64-bit words in the anti-replay bitmap (`1024 * 64 = 65536` packets).
pub const REPLAY_WINDOW_WORDS: usize = 1024;
/// Sliding anti-replay window capacity in packets (sized for multi-megabyte fragmented control
/// messages with 5000+ datagrams, 4K 160Hz multi-block bursts, and P2P path promotion).
pub const REPLAY_WINDOW_SIZE: u64 = (REPLAY_WINDOW_WORDS * 64) as u64;

/// Compares two byte slices without data-dependent early exit.
///
/// Returns `true` only when the lengths match and every byte of `a` equals the corresponding
/// byte of `b`. The loop always runs `a.len()` iterations: bytes past the end of `b` read as
/// `0xFF`, and the length difference and accumulated XOR difference are both passed through
/// `std::hint::black_box` so the compiler cannot turn the check into a short-circuiting
/// comparison. Running time therefore depends on the length of `a` but not on where (or whether)
/// the contents differ.
#[inline]
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let len_diff = a.len() ^ b.len();
    let mut byte_diff = 0u8;
    for i in 0..a.len() {
        // Out-of-range bytes on the shorter side fold in as 0xFF so the tail still differs.
        let rhs = b.get(i).copied().unwrap_or(0xFF);
        byte_diff |= a[i] ^ rhs;
    }
    // black_box prevents the optimizer from branching on an intermediate mismatch.
    (std::hint::black_box(len_diff) | (std::hint::black_box(byte_diff) as usize)) == 0
}

/// Computes RFC 2104 HMAC-SHA256 with a fixed 32-byte key.
///
/// The 32-byte key is shorter than the 64-byte SHA-256 block size, so it is zero-padded by
/// XOR-ing it into the first 32 bytes of the `0x36` inner and `0x5C` outer pads; the key itself
/// is never hashed first. Returns the full 32-byte MAC.
pub(crate) fn hmac_sha256(key: &[u8; 32], data: &[u8]) -> [u8; 32] {
    // SHA-256 block size in bytes; keys shorter than this are padded with zero bytes.
    const BLOCK_LEN: usize = 64;
    let mut ipad = [0x36u8; BLOCK_LEN];
    let mut opad = [0x5Cu8; BLOCK_LEN];
    for i in 0..32 {
        ipad[i] ^= key[i];
        opad[i] ^= key[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    outer.finalize().into()
}

/// Normalizes IPv4-mapped IPv6 addresses (`[::ffff:a.b.c.d]:port`) back into `SocketAddr::V4`.
///
/// Plain IPv4 addresses pass through unchanged, and native IPv6 addresses (including loopback
/// and unspecified) are returned as-is.
pub fn normalize_socket_addr(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V6(v6) => match v6.ip().to_ipv4_mapped() {
            Some(v4) => SocketAddr::new(IpAddr::V4(v4), v6.port()),
            None => SocketAddr::V6(v6),
        },
        SocketAddr::V4(_) => addr,
    }
}

/// Converts a target `SocketAddr` into the address family required by a bound UDP socket
/// (mapping IPv4 destinations to `::ffff:a.b.c.d` on dual-stack `AF_INET6` sockets).
///
/// `target` is normalized first, so a mapped IPv6 target on an IPv4 socket is treated as IPv4.
/// Returns `None` only when the socket is IPv4-only and the target is a native IPv6 address.
pub fn to_socket_target(socket_is_v6: bool, target: SocketAddr) -> Option<SocketAddr> {
    let norm = normalize_socket_addr(target);
    match (socket_is_v6, norm) {
        (true, SocketAddr::V4(v4)) => Some(SocketAddr::V6(SocketAddrV6::new(
            v4.ip().to_ipv6_mapped(),
            v4.port(),
            0,
            0,
        ))),
        (true, SocketAddr::V6(v6)) => Some(SocketAddr::V6(v6)),
        (false, SocketAddr::V4(v4)) => Some(SocketAddr::V4(v4)),
        (false, SocketAddr::V6(_)) => None,
    }
}

/// Sends a UDP datagram seamlessly across either an IPv4 socket or a dual-stack IPv6 socket.
///
/// The destination is resolved with [`to_socket_target`] using the socket's own address family.
/// Returns the number of bytes written, which is the payload length on success.
///
/// # Errors
///
/// Returns [`NetError::Protocol`] if `socket` is IPv4-only and `target` is a native IPv6 address,
/// and I/O errors from reading the local address or sending the datagram.
pub async fn send_udp_dual_stack_with_family(
    socket: &UdpSocket,
    is_v6: bool,
    payload: &[u8],
    target: SocketAddr,
) -> Result<usize, NetError> {
    let Some(dest) = to_socket_target(is_v6, target) else {
        return Err(NetError::Protocol(format!(
            "cannot reach IPv6 destination {target} from IPv4-only socket"
        )));
    };
    Ok(socket.send_to(payload, dest).await?)
}

pub async fn send_udp_dual_stack(
    socket: &UdpSocket,
    payload: &[u8],
    target: SocketAddr,
) -> Result<usize, NetError> {
    let is_v6 = socket.local_addr()?.is_ipv6();
    send_udp_dual_stack_with_family(socket, is_v6, payload, target).await
}

/// Persistent or ephemeral X25519 device identity for end-to-end encrypted P2P & Relayed sessions.
///
/// A persistent identity is rebuilt from stored secret bytes with
/// [`DeviceIdentity::from_secret_bytes`]; ephemeral identities are created with
/// [`DeviceIdentity::generate`] for each handshake or session. Cloning copies both keys.
#[derive(Clone)]
pub struct DeviceIdentity {
    /// X25519 private key used for Diffie-Hellman exchanges.
    secret: StaticSecret,
    /// Public key computed from `secret`.
    public: PublicKey,
}

impl DeviceIdentity {
    /// Generates a new random X25519 identity using `rand::rng()`.
    pub fn generate() -> Self {
        let secret = StaticSecret::random_from_rng(&mut rand::rng());
        let public = PublicKey::from(&secret);
        Self { secret, public }
    }

    /// Rebuilds an identity from a stored 32-byte X25519 secret key, deriving its public key.
    pub fn from_secret_bytes(bytes: [u8; 32]) -> Self {
        let secret = StaticSecret::from(bytes);
        let public = PublicKey::from(&secret);
        Self { secret, public }
    }

    /// Exposes the raw 32-byte X25519 secret key so callers can persist it; this value must not
    /// be logged or included in diagnostics.
    pub fn secret_bytes(&self) -> [u8; 32] {
        self.secret.to_bytes()
    }

    /// Returns the 32-byte X25519 public key.
    pub fn public_bytes(&self) -> [u8; 32] {
        self.public.to_bytes()
    }

    /// Performs X25519 ECDH and rejects low-order / non-contributory public keys.
    ///
    /// # Errors
    ///
    /// Returns [`NetError::Crypto`] when the derived shared secret is all zeros / non-contributory.
    pub fn try_diffie_hellman(&self, peer_public: &[u8; 32]) -> Result<[u8; 32], NetError> {
        let peer_pk = PublicKey::from(*peer_public);
        let shared = self.secret.diffie_hellman(&peer_pk);
        if !shared.was_contributory() {
            return Err(NetError::Crypto(
                "non-contributory X25519 public key".into(),
            ));
        }
        Ok(shared.to_bytes())
    }

    /// Computes the raw X25519 shared secret without the contributory-key check performed by
    /// [`Self::try_diffie_hellman`].
    pub fn diffie_hellman(&self, peer_public: &[u8; 32]) -> [u8; 32] {
        let peer_pk = PublicKey::from(*peer_public);
        self.secret.diffie_hellman(&peer_pk).to_bytes()
    }
}

/// Sliding 65536-packet (`[u64; 1024]`, 8 KiB) anti-replay window for high-bitrate 4K 160Hz UDP
/// bursts, multi-megabyte fragmented control messages, and seamless Relay -> Direct P2P path
/// promotion.
#[derive(Debug)]
struct ReplayWindow {
    /// Highest sequence number accepted so far; only meaningful when `initialized` is `true`.
    highest_seq: u64,
    /// Accepted-packet bitmap: bit `d` of word `d / 64` represents `highest_seq - d`, so bit 0
    /// of `bitmap[0]` marks `highest_seq` itself.
    bitmap: [u64; REPLAY_WINDOW_WORDS],
    /// `false` until the first packet is accepted; the first sequence number is always accepted.
    initialized: bool,
}

impl Default for ReplayWindow {
    /// Creates a window that has not accepted any packet yet.
    fn default() -> Self {
        Self {
            highest_seq: 0,
            bitmap: [0u64; REPLAY_WINDOW_WORDS],
            initialized: false,
        }
    }
}

impl ReplayWindow {
    /// Slides the window forward by `shift` sequence numbers, zero-filling the freed low bits.
    ///
    /// A shift of at least `REPLAY_WINDOW_SIZE` clears the whole bitmap. Because bit 0 of
    /// `bitmap[0]` tracks the newest packet, moving forward shifts existing bits toward higher
    /// word and bit indices (toward the older end of the window).
    fn shift_left(&mut self, shift: u64) {
        if shift >= REPLAY_WINDOW_SIZE {
            self.bitmap = [0u64; REPLAY_WINDOW_WORDS];
            return;
        }
        let word_shift = (shift / 64) as usize;
        let bit_shift = (shift % 64) as u32;
        if bit_shift == 0 {
            if word_shift > 0 {
                for i in (word_shift..REPLAY_WINDOW_WORDS).rev() {
                    self.bitmap[i] = self.bitmap[i - word_shift];
                }
                for i in 0..word_shift {
                    self.bitmap[i] = 0;
                }
            }
        } else {
            for i in (word_shift..REPLAY_WINDOW_WORDS).rev() {
                let hi = self.bitmap[i - word_shift] << bit_shift;
                let lo = if i > word_shift {
                    self.bitmap[i - word_shift - 1] >> (64 - bit_shift)
                } else {
                    0
                };
                self.bitmap[i] = hi | lo;
            }
            for i in 0..word_shift {
                self.bitmap[i] = 0;
            }
        }
    }

    /// Checks `seq` against the sliding window and records it when it is new.
    ///
    /// Returns `true` for the first packet ever seen, for any packet newer than `highest_seq`
    /// (advancing the window and discarding entries that fall out of range), and for unseen
    /// packets within `REPLAY_WINDOW_SIZE` of the highest. Duplicates and packets older than the
    /// window return `false` without mutating the window.
    fn check_and_accept(&mut self, seq: u64) -> bool {
        if !self.initialized {
            // Anchor the window at the first sequence number and mark it received.
            self.initialized = true;
            self.highest_seq = seq;
            self.bitmap = [0u64; REPLAY_WINDOW_WORDS];
            self.bitmap[0] = 1;
            return true;
        }
        if seq > self.highest_seq {
            let shift = seq - self.highest_seq;
            self.shift_left(shift);
            self.bitmap[0] |= 1;
            self.highest_seq = seq;
            true
        } else {
            let diff = self.highest_seq - seq;
            if diff >= REPLAY_WINDOW_SIZE {
                return false;
            }
            let word_idx = (diff / 64) as usize;
            let bit_idx = (diff % 64) as u32;
            let mask = 1u64 << bit_idx;
            if (self.bitmap[word_idx] & mask) != 0 {
                return false;
            }
            self.bitmap[word_idx] |= mask;
            true
        }
    }
}

/// Directional AEAD session cipher (`ChaCha20-Poly1305`).
///
/// Each side keeps separate transmit and receive ciphers keyed from the same X25519 shared secret
/// in opposite directions, plus a punch-authentication subkey. Even when routed through a
/// self-hosted Relay node, the Relay cannot decrypt video, audio, or input.
///
/// The receive side owns a `ReplayWindow` behind a `parking_lot::Mutex`, so
/// [`SessionCipher::open_datagram`] can be called concurrently (for example from multiple socket
/// tasks) and serializes only the replay check.
pub struct SessionCipher {
    /// Session identifier bound into the nonce and authenticated header.
    session_id: u64,
    /// AEAD cipher for outbound datagrams.
    tx_aead: ChaCha20Poly1305,
    /// AEAD cipher for inbound datagrams.
    rx_aead: ChaCha20Poly1305,
    /// Subkey used by [`Self::compute_punch_mac`] to authenticate hole-punch probes.
    punch_auth_key: [u8; 32],
    /// Sliding anti-replay window for received `packet_seq` values.
    replay: Mutex<ReplayWindow>,
}

impl SessionCipher {
    /// Length in bytes of the detached Poly1305 authentication tag appended to sealed payloads.
    pub const TAG_LEN: usize = 16;

    /// Derives directional TX/RX keys from X25519 ECDH shared secret and `session_id`,
    /// rejecting non-contributory / low-order X25519 public keys.
    /// `is_initiator` must be `true` on the Controller Client and `false` on the Windows Host.
    ///
    /// The shared secret is expanded via [`Self::from_shared_secret`]; the initiator transmits
    /// with the `prismadesk-v1-client-to-host` key and receives with
    /// `prismadesk-v1-host-to-client`, and the responder uses the reverse mapping.
    ///
    /// # Errors
    ///
    /// Returns [`NetError::Crypto`] if `peer_public` is non-contributory or HKDF expansion fails.
    pub fn from_ecdh(
        identity: &DeviceIdentity,
        peer_public: &[u8; 32],
        session_id: u64,
        is_initiator: bool,
    ) -> Result<Self, NetError> {
        let shared = identity.try_diffie_hellman(peer_public)?;
        Self::from_shared_secret(&shared, session_id, is_initiator)
    }

    /// Explicit fallible alias to [`SessionCipher::from_ecdh`].
    pub fn try_from_ecdh(
        identity: &DeviceIdentity,
        peer_public: &[u8; 32],
        session_id: u64,
        is_initiator: bool,
    ) -> Result<Self, NetError> {
        Self::from_ecdh(identity, peer_public, session_id, is_initiator)
    }

    /// Expands a 32-byte shared secret into directional AEAD keys using HKDF-SHA256.
    ///
    /// `session_id` is encoded big-endian and used as the HKDF salt, and three 32-byte keys are
    /// expanded: `prismadesk-v1-client-to-host`, `prismadesk-v1-host-to-client` (mapped to TX/RX
    /// according to `is_initiator`) and `prismadesk-v1-punch-auth-mac` for
    /// [`Self::compute_punch_mac`]. The receive direction starts with an empty anti-replay window.
    ///
    /// # Errors
    ///
    /// Returns [`NetError::Crypto`] if any HKDF expansion fails.
    pub fn from_shared_secret(
        shared_secret: &[u8; 32],
        session_id: u64,
        is_initiator: bool,
    ) -> Result<Self, NetError> {
        // The session ID is the HKDF salt so identical ECDH secrets never share keys across
        // sessions.
        let salt = session_id.to_be_bytes();
        let hk = Hkdf::<Sha256>::new(Some(&salt), shared_secret);
        let mut c2h_key = [0u8; 32];
        let mut h2c_key = [0u8; 32];
        let mut punch_auth_key = [0u8; 32];
        hk.expand(b"prismadesk-v1-client-to-host", &mut c2h_key)
            .map_err(|_| NetError::Crypto("HKDF expand c2h failed".into()))?;
        hk.expand(b"prismadesk-v1-host-to-client", &mut h2c_key)
            .map_err(|_| NetError::Crypto("HKDF expand h2c failed".into()))?;
        hk.expand(b"prismadesk-v1-punch-auth-mac", &mut punch_auth_key)
            .map_err(|_| NetError::Crypto("HKDF expand punch-auth failed".into()))?;

        let (tx_raw, rx_raw) = if is_initiator {
            (&c2h_key, &h2c_key)
        } else {
            (&h2c_key, &c2h_key)
        };

        Ok(Self {
            session_id,
            tx_aead: ChaCha20Poly1305::new(tx_raw.into()),
            rx_aead: ChaCha20Poly1305::new(rx_raw.into()),
            punch_auth_key,
            replay: Mutex::new(ReplayWindow::default()),
        })
    }

    /// Computes a 128-bit keyed HMAC-SHA256 tag over a dedicated HKDF punch-authentication subkey,
    /// cryptographically proving possession of the session key on `PeerPunchPingAuth` / `PeerPunchPongAuth`.
    ///
    /// The MAC input is, in order: the ASCII domain separator `prismadesk-v1-punch-mac`, the
    /// big-endian `session_id` and `punch_token` (`u64` each), `device_id.len()` as a big-endian
    /// `u32` followed by the UTF-8 bytes of `device_id`, `tier` as one byte, and the big-endian
    /// microsecond timestamp `ts_us` (`u64`). The first 16 bytes of the digest are returned.
    pub fn compute_punch_mac(
        &self,
        session_id: u64,
        punch_token: u64,
        device_id: &str,
        tier: TransportTier,
        ts_us: u64,
    ) -> [u8; 16] {
        let mut payload = Vec::with_capacity(64 + device_id.len());
        payload.extend_from_slice(b"prismadesk-v1-punch-mac");
        payload.extend_from_slice(&session_id.to_be_bytes());
        payload.extend_from_slice(&punch_token.to_be_bytes());
        payload.extend_from_slice(&(device_id.len() as u32).to_be_bytes());
        payload.extend_from_slice(device_id.as_bytes());
        payload.push(tier as u8);
        payload.extend_from_slice(&ts_us.to_be_bytes());

        let digest = hmac_sha256(&self.punch_auth_key, &payload);
        let mut mac = [0u8; 16];
        mac.copy_from_slice(&digest[..16]);
        mac
    }

    /// Verifies a `PeerPunchPingAuth` / `PeerPunchPongAuth` MAC in constant time.
    ///
    /// Recomputes the expected tag with [`Self::compute_punch_mac`] and compares it against
    /// `candidate_mac` using `constant_time_eq`.
    pub fn verify_punch_mac(
        &self,
        session_id: u64,
        punch_token: u64,
        device_id: &str,
        tier: TransportTier,
        ts_us: u64,
        candidate_mac: &[u8; 16],
    ) -> bool {
        let expected = self.compute_punch_mac(session_id, punch_token, device_id, tier, ts_us);
        constant_time_eq(&expected, candidate_mac)
    }

    /// Builds the 12-byte AEAD nonce from the session ID and packet sequence number.
    ///
    /// Layout: the low 32 bits of `session_id` big-endian followed by the full `packet_seq`
    /// big-endian, so each sequence number within a session yields a distinct nonce as long as
    /// sequence numbers are not reused.
    fn make_nonce(session_id: u64, packet_seq: u64) -> Nonce {
        let mut raw = [0u8; 12];
        // Only the low 32 bits of the session ID fit in the nonce prefix; the sequence fills
        // the rest.
        raw[0..4].copy_from_slice(&(session_id as u32).to_be_bytes());
        raw[4..12].copy_from_slice(&packet_seq.to_be_bytes());
        Nonce::from(raw)
    }

    /// Encrypts `plaintext` with `WireHeader` authenticated as AEAD AAD, outputting `[WireHeader | Ciphertext | Tag]`.
    ///
    /// `header.session_id` is overwritten with this session's ID and `FLAG_ENCRYPTED` is set before
    /// the 28-byte header is serialized as AAD, so both fields are authenticated. The nonce is
    /// built from the resulting header's `session_id` and `packet_seq`. The body is encrypted in
    /// place in the output buffer and the detached 16-byte tag is appended.
    ///
    /// # Errors
    ///
    /// Returns [`NetError::Crypto`] if AEAD sealing fails.
    pub fn seal_datagram(
        &self,
        header: WireHeader,
        plaintext: &[u8],
    ) -> Result<Bytes, NetError> {
        self.seal_datagram_parts(header, plaintext, &[])
    }

    /// Encrypts two contiguous plaintext slices (`part1` followed by `part2`) into a single
    /// `[WireHeader | Ciphertext | Tag]` allocation with `WireHeader` authenticated as AAD.
    pub fn seal_datagram_parts(
        &self,
        mut header: WireHeader,
        part1: &[u8],
        part2: &[u8],
    ) -> Result<Bytes, NetError> {
        // Bind the session and encrypted-flag bits into the authenticated header before AAD
        // hashing.
        header.session_id = self.session_id;
        header.flags |= WireHeader::FLAG_ENCRYPTED;
        let aad = header.to_bytes();
        let nonce = Self::make_nonce(header.session_id, header.packet_seq);

        let mut out =
            BytesMut::with_capacity(WireHeader::LEN + part1.len() + part2.len() + Self::TAG_LEN);
        out.extend_from_slice(&aad);
        let body_offset = out.len();
        out.extend_from_slice(part1);
        out.extend_from_slice(part2);

        let tag = self
            .tx_aead
            .encrypt_inout_detached(&nonce, &aad, (&mut out[body_offset..]).into())
            .map_err(|_| NetError::Crypto("AEAD seal failed".into()))?;
        out.extend_from_slice(&tag);
        Ok(out.freeze())
    }

    /// Verifies anti-replay window + AEAD authentication tag and returns `(WireHeader, Plaintext)`.
    ///
    /// The header must carry this session's `session_id` and the encrypted flag. The raw 28-byte
    /// header slice is passed as AAD and the nonce uses the header's `packet_seq`. AEAD
    /// verification runs before the replay window is checked, so unauthenticated datagrams never
    /// mutate replay state; the mutex is only held for the bitmap check/update.
    ///
    /// # Errors
    ///
    /// Returns [`NetError::Proto`] if the wire header cannot be decoded, [`NetError::Crypto`] for a
    /// truncated datagram, session mismatch, missing encryption flag, or failed tag, and
    /// [`NetError::ReplayRejected`] with the sequence number for duplicates or packets outside the
    /// 65536-packet window.
    pub fn open_datagram(&self, datagram: &[u8]) -> Result<(WireHeader, Bytes), NetError> {
        if datagram.len() < WireHeader::LEN + Self::TAG_LEN {
            return Err(NetError::Crypto(
                "encrypted datagram shorter than header+tag".into(),
            ));
        }
        let header = WireHeader::decode(&datagram[..WireHeader::LEN])?;
        if header.session_id != self.session_id {
            return Err(NetError::Crypto("session_id mismatch".into()));
        }
        if !header.is_encrypted() {
            return Err(NetError::Crypto(
                "expected encrypted flag on datagram".into(),
            ));
        }

        let aad = &datagram[..WireHeader::LEN];
        let nonce = Self::make_nonce(header.session_id, header.packet_seq);
        let cipher_and_tag = &datagram[WireHeader::LEN..];
        let ct_len = cipher_and_tag.len() - Self::TAG_LEN;
        let mut buf = BytesMut::from(&cipher_and_tag[..ct_len]);
        let tag = chacha20poly1305::Tag::try_from(&cipher_and_tag[ct_len..])
            .map_err(|_| NetError::Crypto("AEAD tag length mismatch".into()))?;
        self.rx_aead
            .decrypt_inout_detached(&nonce, aad, (&mut buf[..]).into(), &tag)
            .map_err(|_| NetError::Crypto("AEAD authentication failed".into()))?;

        // Record the sequence only after the tag authenticates, so forged traffic cannot
        // advance it.
        if !self.replay.lock().check_and_accept(header.packet_seq) {
            return Err(NetError::ReplayRejected(header.packet_seq));
        }

        Ok((header, buf.freeze()))
    }
}

/// Encodes an unencrypted `HandshakeMessage` inside a `ChannelKind::Handshake` `WireHeader` datagram.
///
/// The header is built with zero flags, the given `session_id`, `packet_seq = 0` and
/// `timestamp_us = 0`; the bincode-encoded message follows the 28-byte header. Handshake
/// messages are not AEAD-sealed because session keys are still being derived; the `HostHello`
/// transcript tag provides authentication instead.
///
/// # Errors
///
/// Returns [`NetError::Proto`] if the message cannot be bincode-encoded.
pub fn encode_handshake_datagram(
    session_id: u64,
    msg: &HandshakeMessage,
) -> Result<Bytes, NetError> {
    let body = encode_bincode(msg)?;
    let hdr = WireHeader::new(ChannelKind::Handshake, 0, session_id, 0, 0);
    let mut out = BytesMut::with_capacity(WireHeader::LEN + body.len());
    hdr.encode(&mut out);
    out.extend_from_slice(&body);
    Ok(out.freeze())
}

/// Decodes a `ChannelKind::Handshake` wire datagram.
///
/// Returns the decoded header and the bincode-decoded handshake message that follows it.
///
/// # Errors
///
/// Returns [`NetError::Proto`] if the `WireHeader` or body cannot be decoded, and
/// [`NetError::Protocol`] if the header's channel is not `ChannelKind::Handshake`.
pub fn decode_handshake_datagram(raw: &[u8]) -> Result<(WireHeader, HandshakeMessage), NetError> {
    let hdr = WireHeader::decode(raw)?;
    if hdr.channel != ChannelKind::Handshake {
        return Err(NetError::Protocol("not a Handshake datagram".into()));
    }
    let msg: HandshakeMessage = decode_bincode(&raw[WireHeader::LEN..])?;
    Ok((hdr, msg))
}

/// Derives the ephemeral handshake session keys and transcript authentication tag.
///
/// Builds a transcript of the ASCII label `prismadesk-v1-ephemeral-handshake`, the big-endian
/// `session_id`, the client ephemeral public key, the host ephemeral public key, the host
/// identity public key, the client nonce and the host nonce. The HKDF input key material is the
/// ASCII domain-separation label `prismadesk-v1-ephemeral-handshake-ikm` concatenated with the
/// 32-byte ephemeral X25519 ECDH shared secret, salted with `SHA-256(transcript)`.
///
/// The access password is deliberately **not** an input to this derivation: `HostHello` is sent
/// before any authentication, so any password-dependent value in it would let an anonymous peer
/// test password guesses offline. Password authentication is performed afterwards inside the
/// encrypted channel by `ControlMessage::Authenticate`. HKDF-SHA256 expands two 32-byte values:
///
/// * `prismadesk-v1-hs-transcript-key`, used to compute `transcript_tag =
///   HMAC-SHA256(transcript_key, transcript)`, which proves both peers holding the same
///   ephemeral ECDH secret saw the same handshake transcript.
/// * `prismadesk-v1-hs-session-secret`, passed to [`SessionCipher::from_shared_secret`] with the
///   same `session_id` and `is_initiator`.
///
/// # Errors
///
/// Returns [`NetError::Crypto`] if HKDF expansion fails or session key derivation rejects the
/// master secret.
#[allow(clippy::too_many_arguments)]
fn derive_ephemeral_handshake_keys(
    ecdh_shared: &[u8; 32],
    session_id: u64,
    client_ephemeral_pubkey: &[u8; 32],
    host_ephemeral_pubkey: &[u8; 32],
    host_identity_pubkey: &[u8; 32],
    client_nonce: &[u8; 16],
    host_nonce: &[u8; 16],
    is_initiator: bool,
) -> Result<(SessionCipher, [u8; 32]), NetError> {
    let mut transcript = Vec::with_capacity(180);
    transcript.extend_from_slice(b"prismadesk-v1-ephemeral-handshake");
    transcript.extend_from_slice(&session_id.to_be_bytes());
    transcript.extend_from_slice(client_ephemeral_pubkey);
    transcript.extend_from_slice(host_ephemeral_pubkey);
    transcript.extend_from_slice(host_identity_pubkey);
    transcript.extend_from_slice(client_nonce);
    transcript.extend_from_slice(host_nonce);

    // Password-independent key schedule: the IKM is the ephemeral X25519 ECDH shared secret
    // under a fixed domain-separation label. Mixing the access password in here would turn the
    // cleartext `HostHello` transcript tag into an offline GPU password oracle, so password
    // verification is left exclusively to `ControlMessage::Authenticate` inside the encrypted
    // channel.
    let mut ikm = Vec::with_capacity(37 + ecdh_shared.len());
    ikm.extend_from_slice(b"prismadesk-v1-ephemeral-handshake-ikm");
    ikm.extend_from_slice(ecdh_shared);

    let salt: [u8; 32] = Sha256::digest(&transcript).into();
    let hk = Hkdf::<Sha256>::new(Some(&salt), &ikm);

    let mut transcript_key = [0u8; 32];
    let mut session_master = [0u8; 32];
    hk.expand(b"prismadesk-v1-hs-transcript-key", &mut transcript_key)
        .map_err(|_| NetError::Crypto("HKDF expand handshake transcript key failed".into()))?;
    hk.expand(b"prismadesk-v1-hs-session-secret", &mut session_master)
        .map_err(|_| NetError::Crypto("HKDF expand handshake session secret failed".into()))?;

    let transcript_tag = hmac_sha256(&transcript_key, &transcript);
    let cipher = SessionCipher::from_shared_secret(&session_master, session_id, is_initiator)?;
    Ok((cipher, transcript_tag))
}

/// Processes a single `ClientHello` handshake datagram on the Host, generating a fresh ephemeral
/// X25519 keypair and returning `(SessionCipher, session_id, encoded_host_hello_datagram)`.
///
/// Rejects a zero `session_id` and non-contributory client ephemeral keys. The returned datagram
/// is an encoded `HandshakeMessage::HostHello` carrying a random 16-byte host nonce, the host's
/// ephemeral and identity public keys, and the transcript tag.
///
/// The handshake is password-independent: none of the returned values depends on the access
/// password, so an arbitrary anonymous `ClientHello` yields no offline password-verification
/// oracle. The caller must authenticate the peer through `ControlMessage::Authenticate` over the
/// established encrypted channel before executing protected commands.
///
/// # Errors
///
/// Returns [`NetError::Protocol`] if the datagram is not a `ClientHello` or has a zero session ID,
/// [`NetError::Crypto`] if key agreement or derivation fails, and [`NetError::Proto`] on decode
/// or encode failures.
pub fn respond_host_ephemeral_handshake_datagram(
    raw_client_hello: &[u8],
    host_identity: &DeviceIdentity,
) -> Result<(SessionCipher, u64, Bytes), NetError> {
    let (_hdr, msg) = decode_handshake_datagram(raw_client_hello)?;
    let HandshakeMessage::ClientHello {
        session_id,
        client_ephemeral_pubkey,
        client_nonce,
    } = msg
    else {
        return Err(NetError::Protocol(
            "expected HandshakeMessage::ClientHello".into(),
        ));
    };
    if session_id == 0 {
        return Err(NetError::Protocol(
            "handshake session_id must be non-zero".into(),
        ));
    }

    let host_eph = DeviceIdentity::generate();
    let ecdh_shared = host_eph.try_diffie_hellman(&client_ephemeral_pubkey)?;
    let mut host_nonce = [0u8; 16];
    rand::rng().fill_bytes(&mut host_nonce);

    let host_eph_pub = host_eph.public_bytes();
    let host_id_pub = host_identity.public_bytes();

    let (cipher, transcript_tag) = derive_ephemeral_handshake_keys(
        &ecdh_shared,
        session_id,
        &client_ephemeral_pubkey,
        &host_eph_pub,
        &host_id_pub,
        &client_nonce,
        &host_nonce,
        false,
    )?;

    let reply = HandshakeMessage::HostHello {
        session_id,
        host_ephemeral_pubkey: host_eph_pub,
        host_identity_pubkey: host_id_pub,
        host_nonce,
        transcript_tag,
    };
    let encoded = encode_handshake_datagram(session_id, &reply)?;
    Ok((cipher, session_id, encoded))
}

/// Performs an ephemeral X25519 forward-secret client handshake over UDP (`ChannelKind::Handshake`),
/// returning `(SessionCipher, host_identity_pubkey)`.
/// Protects Direct-LAN and P2P sessions against passive sniffing; the handshake itself is
/// independent of the access password, which is authenticated afterwards by
/// `ControlMessage::Authenticate` over the established encrypted channel.
///
/// Sends `ClientHello` and waits for a matching `HostHello`, retrying within
/// `handshake_timeout` (raised to at least 50 ms) at a retry step of `budget / 3` clamped to
/// 40–250 ms. Non-handshake, malformed, non-`HostHello` and wrong-session datagrams are ignored.
/// When `expected_host_pubkey` is supplied, the host identity key is compared in constant time
/// before key derivation; the returned transcript tag is also verified in constant time.
///
/// This function reads directly from `socket` and discards datagrams that are not handshake
/// replies while it runs.
///
/// # Errors
///
/// Returns [`NetError::Protocol`] for a zero `session_id` or timeout, [`NetError::Crypto`] for a
/// host identity mismatch, non-contributory ephemeral key, or transcript tag mismatch, and I/O
/// errors from the socket.
pub async fn perform_client_ephemeral_handshake(
    socket: &UdpSocket,
    host_addr: SocketAddr,
    session_id: u64,
    expected_host_pubkey: Option<&[u8; 32]>,
    handshake_timeout: Duration,
) -> Result<(SessionCipher, [u8; 32]), NetError> {
    if session_id == 0 {
        return Err(NetError::Protocol(
            "handshake session_id must be non-zero".into(),
        ));
    }

    let client_eph = DeviceIdentity::generate();
    let client_eph_pub = client_eph.public_bytes();
    let mut client_nonce = [0u8; 16];
    rand::rng().fill_bytes(&mut client_nonce);

    let hello = HandshakeMessage::ClientHello {
        session_id,
        client_ephemeral_pubkey: client_eph_pub,
        client_nonce,
    };
    let hello_pkt = encode_handshake_datagram(session_id, &hello)?;

    let total_budget = handshake_timeout.max(Duration::from_millis(50));
    let retry_step =
        (total_budget / 3).clamp(Duration::from_millis(40), Duration::from_millis(250));
    let deadline = tokio::time::Instant::now() + total_budget;
    let mut buf = [0u8; 2048];

    while tokio::time::Instant::now() < deadline {
        // Resend ClientHello once per retry step; every attempt shares the same overall deadline.
        send_udp_dual_stack(socket, &hello_pkt, host_addr).await?;
        let attempt_end = (tokio::time::Instant::now() + retry_step).min(deadline);

        while tokio::time::Instant::now() < attempt_end {
            let rem = attempt_end.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(rem, socket.recv_from(&mut buf)).await {
                Ok(Ok((n, _src))) => {
                    let Ok((_, msg)) = decode_handshake_datagram(&buf[..n]) else {
                        continue;
                    };
                    let HandshakeMessage::HostHello {
                        session_id: resp_sid,
                        host_ephemeral_pubkey,
                        host_identity_pubkey,
                        host_nonce,
                        transcript_tag,
                    } = msg
                    else {
                        continue;
                    };
                    if resp_sid != session_id {
                        continue;
                    }
                    if let Some(expected_pk) = expected_host_pubkey {
                        if !constant_time_eq(expected_pk, &host_identity_pubkey) {
                            return Err(NetError::Crypto(
                                "host identity public key mismatch".into(),
                            ));
                        }
                    }

                    // Reject all-zero / low-order X25519 points immediately!
                    let ecdh_shared = client_eph.try_diffie_hellman(&host_ephemeral_pubkey)?;
                    let (cipher, expected_tag) = derive_ephemeral_handshake_keys(
                        &ecdh_shared,
                        session_id,
                        &client_eph_pub,
                        &host_ephemeral_pubkey,
                        &host_identity_pubkey,
                        &client_nonce,
                        &host_nonce,
                        true,
                    )?;
                    if !constant_time_eq(&expected_tag, &transcript_tag) {
                        return Err(NetError::Crypto(
                            "ephemeral handshake transcript authentication failed".into(),
                        ));
                    }
                    return Ok((cipher, host_identity_pubkey));
                }
                Ok(Err(err)) => return Err(NetError::Io(err)),
                Err(_) => break,
            }
        }
    }

    Err(NetError::Protocol(
        "ephemeral X25519 handshake timed out".into(),
    ))
}

/// Waits for an incoming `HandshakeMessage::ClientHello` on `socket`, replies with `HostHello`,
/// and returns `(SessionCipher, session_id, client_addr)`.
///
/// The timeout is raised to at least 50 ms. Incoming datagrams that fail to decode or are not a
/// valid `ClientHello` are skipped; a cryptographic failure (for example a non-contributory
/// client key) aborts immediately. The source address is normalized before it is returned and
/// used as the reply destination, so IPv4-mapped IPv6 peers are reported as IPv4.
///
/// The handshake is password-independent (see [`respond_host_ephemeral_handshake_datagram`]);
/// the caller must still verify the peer through `ControlMessage::Authenticate` inside the
/// encrypted channel before honoring protected commands.
///
/// # Errors
///
/// Returns [`NetError::Crypto`] on handshake cryptographic failure, [`NetError::Protocol`] if the
/// timeout expires without a valid `ClientHello`, and I/O errors from the socket.
pub async fn respond_host_ephemeral_handshake(
    socket: &UdpSocket,
    host_identity: &DeviceIdentity,
    handshake_timeout: Duration,
) -> Result<(SessionCipher, u64, SocketAddr), NetError> {
    let deadline = tokio::time::Instant::now() + handshake_timeout.max(Duration::from_millis(50));
    let mut buf = [0u8; 2048];

    while tokio::time::Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(rem, socket.recv_from(&mut buf)).await {
            Ok(Ok((n, raw_src))) => {
                let src = normalize_socket_addr(raw_src);
                match respond_host_ephemeral_handshake_datagram(&buf[..n], host_identity) {
                    Ok((cipher, session_id, reply_pkt)) => {
                        send_udp_dual_stack(socket, &reply_pkt, src).await?;
                        return Ok((cipher, session_id, src));
                    }
                    Err(NetError::Crypto(e)) => return Err(NetError::Crypto(e)),
                    Err(_) => continue,
                }
            }
            Ok(Err(err)) => return Err(NetError::Io(err)),
            Err(_) => break,
        }
    }

    Err(NetError::Protocol(
        "timed out waiting for ClientHello handshake".into(),
    ))
}

/// Unused type alias kept so the `Payload` import stays referenced under `#[allow(dead_code)]`.
#[allow(dead_code)]
type _PayloadRef<'a> = Payload<'a, 'a>;

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn replay_window_constants_cover_65536_packets() {
        assert_eq!(REPLAY_WINDOW_WORDS, 1024);
        assert_eq!(REPLAY_WINDOW_SIZE, 65_536);
        assert!(
            std::mem::size_of::<ReplayWindow>() <= 16 * 1024,
            "replay window memory footprint must stay reasonable"
        );
    }

    #[test]
    fn replay_window_boundary_rejects_seq_at_exact_window_distance() {
        let mut replay = ReplayWindow::default();
        assert!(replay.check_and_accept(1));
        let top = 1 + REPLAY_WINDOW_SIZE;
        assert!(replay.check_and_accept(top));
        assert!(
            !replay.check_and_accept(1),
            "seq at diff == REPLAY_WINDOW_SIZE must be too old"
        );
        let inside = top - 1;
        assert!(
            replay.check_and_accept(inside),
            "seq at diff == REPLAY_WINDOW_SIZE - 1 is still inside the window"
        );
        assert!(
            !replay.check_and_accept(inside),
            "duplicate inside the window must be rejected"
        );
    }

    #[test]
    fn replay_window_matches_reference_sliding_set_across_64k_word_boundaries() {
        let window = REPLAY_WINDOW_SIZE;
        let mut replay = ReplayWindow::default();
        let mut seen = HashSet::new();
        let mut highest = 0u64;
        let mut initialized = false;
        let mut next_fresh = 1u64;
        let mut state = 0x1234_5678_9abc_def0u64;
        let mut next_rand = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as u64
        };

        for iteration in 0..3000 {
            let seq = if !initialized || next_rand() % 3 != 0 {
                // Fresh sequence, usually advancing a little and occasionally jumping far so
                // shifts cross 64-bit word boundaries and hit the whole-window clear path.
                let jump = match next_rand() % 8 {
                    0 => 1,
                    1 => 63 + (next_rand() % 3),
                    2 => 64 * (1 + next_rand() % 4),
                    3 => 2_000 + next_rand() % 5_000,
                    4 => 40_000 + next_rand() % 20_000,
                    5 => window + 100 + next_rand() % 500,
                    _ => 1 + next_rand() % 1_000,
                };
                let s = next_fresh;
                next_fresh += jump.max(1);
                s
            } else {
                let span = 1 + next_rand() % (window + 128);
                highest.saturating_sub(span).max(1)
            };

            let expected = if !initialized || seq > highest {
                true
            } else {
                let diff = highest - seq;
                diff < window && !seen.contains(&seq)
            };
            assert_eq!(
                replay.check_and_accept(seq),
                expected,
                "iteration {iteration}: seq={seq}, highest={highest}, initialized={initialized}"
            );
            if expected {
                initialized = true;
                if seq > highest {
                    highest = seq;
                }
                seen.insert(seq);
                let cutoff = highest.saturating_sub(window - 1);
                seen.retain(|&s| s >= cutoff);
            }
        }
    }

    #[test]
    fn ephemeral_handshake_key_schedule_depends_only_on_ecdh_and_transcript() {
        let client_eph = DeviceIdentity::generate();
        let host_eph = DeviceIdentity::generate();
        let host_identity = DeviceIdentity::generate();
        let session_id = 0x1122_3344_5566_7788u64;
        let client_nonce = [0x11u8; 16];
        let host_nonce = [0x22u8; 16];
        let client_pub = client_eph.public_bytes();
        let host_eph_pub = host_eph.public_bytes();
        let host_id_pub = host_identity.public_bytes();

        let client_shared = client_eph
            .try_diffie_hellman(&host_eph_pub)
            .expect("client shared secret");
        let host_shared = host_eph
            .try_diffie_hellman(&client_pub)
            .expect("host shared secret");
        assert_eq!(client_shared, host_shared);

        let (client_cipher, client_tag) = derive_ephemeral_handshake_keys(
            &client_shared,
            session_id,
            &client_pub,
            &host_eph_pub,
            &host_id_pub,
            &client_nonce,
            &host_nonce,
            true,
        )
        .expect("client handshake keys");
        let (host_cipher, host_tag) = derive_ephemeral_handshake_keys(
            &host_shared,
            session_id,
            &client_pub,
            &host_eph_pub,
            &host_id_pub,
            &client_nonce,
            &host_nonce,
            false,
        )
        .expect("host handshake keys");
        assert_eq!(client_tag, host_tag);

        // Recompute the transcript tag independently from the documented inputs. There is no
        // password (or any secret beyond the ephemeral ECDH shared secret) in the input key
        // material, so HostHello cannot serve as an offline password-verification oracle.
        let mut transcript = Vec::new();
        transcript.extend_from_slice(b"prismadesk-v1-ephemeral-handshake");
        transcript.extend_from_slice(&session_id.to_be_bytes());
        transcript.extend_from_slice(&client_pub);
        transcript.extend_from_slice(&host_eph_pub);
        transcript.extend_from_slice(&host_id_pub);
        transcript.extend_from_slice(&client_nonce);
        transcript.extend_from_slice(&host_nonce);
        let salt: [u8; 32] = Sha256::digest(&transcript).into();
        let mut ikm = Vec::new();
        ikm.extend_from_slice(b"prismadesk-v1-ephemeral-handshake-ikm");
        ikm.extend_from_slice(&client_shared);
        let hk = Hkdf::<Sha256>::new(Some(&salt), &ikm);
        let mut transcript_key = [0u8; 32];
        hk.expand(b"prismadesk-v1-hs-transcript-key", &mut transcript_key)
            .expect("transcript key");
        let expected_tag = hmac_sha256(&transcript_key, &transcript);
        assert_eq!(client_tag, expected_tag);

        // Sealing with one side opens on the other, proving the directional session keys agree.
        let hdr = WireHeader::new(ChannelKind::Control, 0, session_id, 1, 0);
        let sealed = client_cipher
            .seal_datagram(hdr, b"password-independent-handshake")
            .expect("seal");
        let (_, plain) = host_cipher.open_datagram(&sealed).expect("open");
        assert_eq!(&plain[..], b"password-independent-handshake");

        // A different ECDH shared secret produces a different transcript tag, so the tag
        // authenticates the ephemeral key agreement without revealing any password information.
        let other = DeviceIdentity::generate();
        let other_shared = other
            .try_diffie_hellman(&host_eph_pub)
            .expect("other shared");
        let (_, other_tag) = derive_ephemeral_handshake_keys(
            &other_shared,
            session_id,
            &other.public_bytes(),
            &host_eph_pub,
            &host_id_pub,
            &client_nonce,
            &host_nonce,
            true,
        )
        .expect("other handshake keys");
        assert_ne!(client_tag, other_tag);
    }

    #[test]
    fn host_hello_transcript_tag_matches_ephemeral_ecdh_without_password() {
        let host_identity = DeviceIdentity::generate();
        let client_eph = DeviceIdentity::generate();
        let session_id = 0x9988_7766_5544_3322u64;
        let client_nonce = [0x5Au8; 16];
        let hello = encode_handshake_datagram(
            session_id,
            &HandshakeMessage::ClientHello {
                session_id,
                client_ephemeral_pubkey: client_eph.public_bytes(),
                client_nonce,
            },
        )
        .expect("encode ClientHello");

        // Repeating the same ClientHello must yield fresh host ephemeral material each time (no
        // deterministic password-testable output) while still authenticating the transcript.
        for _ in 0..2 {
            let (host_cipher, sid, reply) =
                respond_host_ephemeral_handshake_datagram(&hello, &host_identity)
                    .expect("respond to ClientHello");
            assert_eq!(sid, session_id);
            let (_, msg) = decode_handshake_datagram(&reply).expect("decode HostHello");
            let HandshakeMessage::HostHello {
                session_id: resp_sid,
                host_ephemeral_pubkey,
                host_identity_pubkey,
                host_nonce,
                transcript_tag,
            } = msg
            else {
                panic!("expected HostHello");
            };
            assert_eq!(resp_sid, session_id);
            assert_eq!(host_identity_pubkey, host_identity.public_bytes());
            let shared = client_eph
                .try_diffie_hellman(&host_ephemeral_pubkey)
                .expect("client derives shared secret");
            let (client_cipher, expected_tag) = derive_ephemeral_handshake_keys(
                &shared,
                session_id,
                &client_eph.public_bytes(),
                &host_ephemeral_pubkey,
                &host_identity_pubkey,
                &client_nonce,
                &host_nonce,
                true,
            )
            .expect("client keys");
            assert_eq!(
                transcript_tag, expected_tag,
                "HostHello tag proves only ephemeral ECDH transcript agreement"
            );

            let hdr = WireHeader::new(ChannelKind::Control, 0, session_id, 1, 0);
            let sealed = client_cipher
                .seal_datagram(hdr, b"host-hello-ok")
                .expect("seal");
            let (_, plain) = host_cipher.open_datagram(&sealed).expect("open");
            assert_eq!(&plain[..], b"host-hello-ok");
        }
    }
}
