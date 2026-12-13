use bytes::{Bytes, BytesMut};
use chacha20poly1305::{
    ChaCha20Poly1305, KeyInit, Nonce,
    aead::{AeadInPlace, Payload},
};
use hkdf::Hkdf;
use parking_lot::Mutex;
use rand::rngs::OsRng;
use sha2::Sha256;
use x25519_dalek::{PublicKey, StaticSecret};

use prismadesk_proto::WireHeader;

use crate::NetError;

/// Persistent or ephemeral X25519 device identity for end-to-end encrypted P2P & Relayed sessions.
#[derive(Clone)]
pub struct DeviceIdentity {
    secret: StaticSecret,
    public: PublicKey,
}

impl DeviceIdentity {
    pub fn generate() -> Self {
        let secret = StaticSecret::random_from_rng(OsRng);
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

    pub fn diffie_hellman(&self, peer_public: &[u8; 32]) -> [u8; 32] {
        let peer_pk = PublicKey::from(*peer_public);
        self.secret.diffie_hellman(&peer_pk).to_bytes()
    }
}

/// Sliding 64-packet anti-replay window for UDP datagrams.
#[derive(Debug, Default)]
struct ReplayWindow {
    highest_seq: u64,
    bitmap: u64,
    initialized: bool,
}

impl ReplayWindow {
    fn check_and_accept(&mut self, seq: u64) -> bool {
        if !self.initialized {
            self.initialized = true;
            self.highest_seq = seq;
            self.bitmap = 1;
            return true;
        }
        if seq > self.highest_seq {
            let shift = seq - self.highest_seq;
            if shift >= 64 {
                self.bitmap = 1;
            } else {
                self.bitmap = (self.bitmap << shift) | 1;
            }
            self.highest_seq = seq;
            true
        } else {
            let diff = self.highest_seq - seq;
            if diff >= 64 {
                return false;
            }
            let mask = 1u64 << diff;
            if (self.bitmap & mask) != 0 {
                return false;
            }
            self.bitmap |= mask;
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
    replay: Mutex<ReplayWindow>,
}

impl SessionCipher {
    pub const TAG_LEN: usize = 16;

    /// Derives directional TX/RX keys from X25519 ECDH shared secret and `session_id`.
    /// `is_initiator` must be `true` on the Controller Client and `false` on the Windows Host.
    pub fn from_ecdh(
        identity: &DeviceIdentity,
        peer_public: &[u8; 32],
        session_id: u64,
        is_initiator: bool,
    ) -> Result<Self, NetError> {
        let shared = identity.diffie_hellman(peer_public);
        Self::from_shared_secret(&shared, session_id, is_initiator)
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
        hk.expand(b"prismadesk-v1-client-to-host", &mut c2h_key)
            .map_err(|_| NetError::Crypto("HKDF expand c2h failed".into()))?;
        hk.expand(b"prismadesk-v1-host-to-client", &mut h2c_key)
            .map_err(|_| NetError::Crypto("HKDF expand h2c failed".into()))?;

        let (tx_raw, rx_raw) = if is_initiator {
            (&c2h_key, &h2c_key)
        } else {
            (&h2c_key, &c2h_key)
        };

        Ok(Self {
            session_id,
            tx_aead: ChaCha20Poly1305::new(tx_raw.into()),
            rx_aead: ChaCha20Poly1305::new(rx_raw.into()),
            replay: Mutex::new(ReplayWindow::default()),
        })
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
            .encrypt_in_place_detached(&nonce, &aad, &mut out[body_offset..])
            .map_err(|_| NetError::Crypto("AEAD seal failed".into()))?;
        out.extend_from_slice(&tag);
        Ok(out.freeze())
    }

    /// Verifies anti-replay window + AEAD authentication tag and returns `(WireHeader, Plaintext)`.
    pub fn open_datagram(&self, datagram: &[u8]) -> Result<(WireHeader, Bytes), NetError> {
        if datagram.len() < WireHeader::LEN + Self::TAG_LEN {
            return Err(NetError::Crypto("encrypted datagram shorter than header+tag".into()));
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
        let tag = chacha20poly1305::Tag::from_slice(&cipher_and_tag[ct_len..]);
        self.rx_aead
            .decrypt_in_place_detached(&nonce, aad, &mut buf, tag)
            .map_err(|_| NetError::Crypto("AEAD authentication failed".into()))?;

        if !self.replay.lock().check_and_accept(header.packet_seq) {
            return Err(NetError::ReplayRejected(header.packet_seq));
        }

        Ok((header, buf.freeze()))
    }
}

/// unused import guard
#[allow(dead_code)]
type _PayloadRef<'a> = Payload<'a, 'a>;
