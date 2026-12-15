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

/// Number of 64-bit words in the anti-replay bitmap (`64 * 64 = 4096` packets).
pub const REPLAY_WINDOW_WORDS: usize = 64;
/// Sliding anti-replay window capacity in packets (sized for 4K 160Hz multi-block bursts & P2P promotion).
pub const REPLAY_WINDOW_SIZE: u64 = (REPLAY_WINDOW_WORDS * 64) as u64;

/// Constant-time byte slice equality check.
#[inline]
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let len_diff = a.len() ^ b.len();
    let mut byte_diff = 0u8;
    for i in 0..a.len() {
        let rhs = b.get(i).copied().unwrap_or(0xFF);
        byte_diff |= a[i] ^ rhs;
    }
    (std::hint::black_box(len_diff) | (std::hint::black_box(byte_diff) as usize)) == 0
}

/// RFC 2104 HMAC-SHA256 over a 32-byte key.
pub(crate) fn hmac_sha256(key: &[u8; 32], data: &[u8]) -> [u8; 32] {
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
pub async fn send_udp_dual_stack(
    socket: &UdpSocket,
    payload: &[u8],
    target: SocketAddr,
) -> Result<usize, NetError> {
    let is_v6 = socket.local_addr()?.is_ipv6();
    let Some(dest) = to_socket_target(is_v6, target) else {
        return Err(NetError::Protocol(format!(
            "cannot reach IPv6 destination {target} from IPv4-only socket"
        )));
    };
    Ok(socket.send_to(payload, dest).await?)
}

/// Persistent or ephemeral X25519 device identity for end-to-end encrypted P2P & Relayed sessions.
#[derive(Clone)]
pub struct DeviceIdentity {
    secret: StaticSecret,
    public: PublicKey,
}

impl DeviceIdentity {
    pub fn generate() -> Self {
        let secret = StaticSecret::random_from_rng(&mut rand::rng());
        let public = PublicKey::from(&secret);
        Self { secret, public }
    }

    pub fn from_secret_bytes(bytes: [u8; 32]) -> Self {
        let secret = StaticSecret::from(bytes);
        let public = PublicKey::from(&secret);
        Self { secret, public }
    }

    pub fn secret_bytes(&self) -> [u8; 32] {
        self.secret.to_bytes()
    }

    pub fn public_bytes(&self) -> [u8; 32] {
        self.public.to_bytes()
    }

    /// Performs X25519 ECDH and rejects low-order / non-contributory public keys.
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

    pub fn diffie_hellman(&self, peer_public: &[u8; 32]) -> [u8; 32] {
        let peer_pk = PublicKey::from(*peer_public);
        self.secret.diffie_hellman(&peer_pk).to_bytes()
    }
}

/// Sliding 4096-packet (`[u64; 64]`) anti-replay window for high-bitrate 4K 160Hz UDP bursts
/// and seamless Relay -> Direct P2P path promotion.
#[derive(Debug)]
struct ReplayWindow {
    highest_seq: u64,
    bitmap: [u64; REPLAY_WINDOW_WORDS],
    initialized: bool,
}

impl Default for ReplayWindow {
    fn default() -> Self {
        Self {
            highest_seq: 0,
            bitmap: [0u64; REPLAY_WINDOW_WORDS],
            initialized: false,
        }
    }
}

impl ReplayWindow {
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

    fn check_and_accept(&mut self, seq: u64) -> bool {
        if !self.initialized {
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
/// Even when routed through a self-hosted Relay node, the Relay cannot decrypt video, audio, or input.
pub struct SessionCipher {
    session_id: u64,
    tx_aead: ChaCha20Poly1305,
    rx_aead: ChaCha20Poly1305,
    punch_auth_key: [u8; 32],
    replay: Mutex<ReplayWindow>,
}

impl SessionCipher {
    pub const TAG_LEN: usize = 16;

    /// Derives directional TX/RX keys from X25519 ECDH shared secret and `session_id`,
    /// rejecting non-contributory / low-order X25519 public keys.
    /// `is_initiator` must be `true` on the Controller Client and `false` on the Windows Host.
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

    pub fn from_shared_secret(
        shared_secret: &[u8; 32],
        session_id: u64,
        is_initiator: bool,
    ) -> Result<Self, NetError> {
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

    fn make_nonce(session_id: u64, packet_seq: u64) -> Nonce {
        let mut raw = [0u8; 12];
        raw[0..4].copy_from_slice(&(session_id as u32).to_be_bytes());
        raw[4..12].copy_from_slice(&packet_seq.to_be_bytes());
        Nonce::from(raw)
    }

    /// Encrypts `plaintext` with `WireHeader` authenticated as AEAD AAD, outputting `[WireHeader | Ciphertext | Tag]`.
    pub fn seal_datagram(&self, mut header: WireHeader, plaintext: &[u8]) -> Result<Bytes, NetError> {
        header.session_id = self.session_id;
        header.flags |= WireHeader::FLAG_ENCRYPTED;
        let aad = header.to_bytes();
        let nonce = Self::make_nonce(header.session_id, header.packet_seq);

        let mut out = BytesMut::with_capacity(WireHeader::LEN + plaintext.len() + Self::TAG_LEN);
        out.extend_from_slice(&aad);
        let body_offset = out.len();
        out.extend_from_slice(plaintext);

        let tag = self
            .tx_aead
            .encrypt_inout_detached(&nonce, &aad, (&mut out[body_offset..]).into())
            .map_err(|_| NetError::Crypto("AEAD seal failed".into()))?;
        out.extend_from_slice(&tag);
        Ok(out.freeze())
    }

    /// Verifies anti-replay window + AEAD authentication tag and returns `(WireHeader, Plaintext)`.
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
            return Err(NetError::Crypto("expected encrypted flag on datagram".into()));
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

        if !self.replay.lock().check_and_accept(header.packet_seq) {
            return Err(NetError::ReplayRejected(header.packet_seq));
        }

        Ok((header, buf.freeze()))
    }
}

/// Encodes an unencrypted `HandshakeMessage` inside a `ChannelKind::Handshake` `WireHeader` datagram.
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
pub fn decode_handshake_datagram(raw: &[u8]) -> Result<(WireHeader, HandshakeMessage), NetError> {
    let hdr = WireHeader::decode(raw)?;
    if hdr.channel != ChannelKind::Handshake {
        return Err(NetError::Protocol("not a Handshake datagram".into()));
    }
    let msg: HandshakeMessage = decode_bincode(&raw[WireHeader::LEN..])?;
    Ok((hdr, msg))
}

#[allow(clippy::too_many_arguments)]
fn derive_ephemeral_handshake_keys(
    ecdh_shared: &[u8; 32],
    session_id: u64,
    client_ephemeral_pubkey: &[u8; 32],
    host_ephemeral_pubkey: &[u8; 32],
    host_identity_pubkey: &[u8; 32],
    client_nonce: &[u8; 16],
    host_nonce: &[u8; 16],
    password: Option<&str>,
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

    let pw_bytes = password.unwrap_or("").as_bytes();
    let pw_hash: [u8; 32] = Sha256::digest(pw_bytes).into();

    let mut ikm = [0u8; 64];
    ikm[..32].copy_from_slice(ecdh_shared);
    ikm[32..].copy_from_slice(&pw_hash);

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
pub fn respond_host_ephemeral_handshake_datagram(
    raw_client_hello: &[u8],
    host_identity: &DeviceIdentity,
    password: Option<&str>,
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
        password,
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
/// Protects Direct-LAN and P2P sessions against passive sniffing even when `password` is empty.
pub async fn perform_client_ephemeral_handshake(
    socket: &UdpSocket,
    host_addr: SocketAddr,
    session_id: u64,
    password: Option<&str>,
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
    let retry_step = (total_budget / 3).clamp(Duration::from_millis(40), Duration::from_millis(250));
    let deadline = tokio::time::Instant::now() + total_budget;
    let mut buf = [0u8; 2048];

    while tokio::time::Instant::now() < deadline {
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
                        password,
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
pub async fn respond_host_ephemeral_handshake(
    socket: &UdpSocket,
    host_identity: &DeviceIdentity,
    password: Option<&str>,
    handshake_timeout: Duration,
) -> Result<(SessionCipher, u64, SocketAddr), NetError> {
    let deadline = tokio::time::Instant::now() + handshake_timeout.max(Duration::from_millis(50));
    let mut buf = [0u8; 2048];

    while tokio::time::Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(rem, socket.recv_from(&mut buf)).await {
            Ok(Ok((n, raw_src))) => {
                let src = normalize_socket_addr(raw_src);
                match respond_host_ephemeral_handshake_datagram(&buf[..n], host_identity, password) {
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

/// unused import guard
#[allow(dead_code)]
type _PayloadRef<'a> = Payload<'a, 'a>;
