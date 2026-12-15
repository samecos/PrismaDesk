use bytes::BytesMut;
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce, aead::AeadInOut};
use hkdf::Hkdf;
use rand::Rng;
use sha2::Sha256;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use prismadesk_proto::{SignalingMessage, decode_bincode, encode_bincode};

use crate::NetError;

pub const MAX_SIGNALING_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Magic prefix `"PSEN"` (`0x5053_454E`) identifying a ChaCha20-Poly1305 encrypted signaling frame.
/// Because valid plaintext lengths are `<= 0x0040_0000` (top byte `0x00`), `0x5053_454E` never collides.
pub const ENCRYPTED_SIGNALING_MAGIC: u32 = 0x5053_454E;
const SIGNALING_NONCE_LEN: usize = 12;
const SIGNALING_TAG_LEN: usize = 16;

fn derive_signaling_cipher(psk: &str) -> Result<ChaCha20Poly1305, NetError> {
    if psk.is_empty() {
        return Err(NetError::Crypto(
            "encrypted signaling frame requires non-empty PSK / cluster_key".into(),
        ));
    }
    let hk = Hkdf::<Sha256>::new(Some(b"prismadesk-v1-signaling-salt"), psk.as_bytes());
    let mut key = [0u8; 32];
    hk.expand(b"prismadesk-v1-signaling-aead", &mut key)
        .map_err(|_| NetError::Crypto("HKDF expand signaling key failed".into()))?;
    Ok(ChaCha20Poly1305::new((&key).into()))
}

/// Writes a length-prefixed (`u32` big-endian) `SignalingMessage` over any async stream (TCP or TLS).
pub async fn write_signaling_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg: &SignalingMessage,
) -> Result<(), NetError> {
    let payload = encode_bincode(msg)?;
    if payload.len() > MAX_SIGNALING_FRAME_BYTES {
        return Err(NetError::Protocol(format!(
            "signaling frame exceeds limit: {} bytes",
            payload.len()
        )));
    }
    let mut frame = BytesMut::with_capacity(4 + payload.len());
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(&payload);
    writer.write_all(&frame).await?;
    writer.flush().await?;
    Ok(())
}

/// Reads a length-prefixed (`u32` big-endian) `SignalingMessage` from any async stream (TCP or TLS).
pub async fn read_signaling_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<SignalingMessage, NetError> {
    let len = reader.read_u32().await? as usize;
    if len == 0 || len > MAX_SIGNALING_FRAME_BYTES {
        return Err(NetError::Protocol(format!(
            "invalid signaling frame length: {} bytes",
            len
        )));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    let msg = decode_bincode(&buf)?;
    Ok(msg)
}

/// Writes a ChaCha20-Poly1305 encrypted `SignalingMessage` keyed from `psk` / `cluster_key`.
/// Wire layout: `[ENCRYPTED_SIGNALING_MAGIC: u32 BE][inner_len: u32 BE][12B nonce][ciphertext][16B tag]`.
pub async fn write_encrypted_signaling_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg: &SignalingMessage,
    psk: &str,
) -> Result<(), NetError> {
    let payload = encode_bincode(msg)?;
    if payload.len() > MAX_SIGNALING_FRAME_BYTES {
        return Err(NetError::Protocol(format!(
            "signaling frame exceeds limit: {} bytes",
            payload.len()
        )));
    }
    let aead = derive_signaling_cipher(psk)?;
    let mut nonce_raw = [0u8; SIGNALING_NONCE_LEN];
    rand::rng().fill_bytes(&mut nonce_raw);
    let nonce = Nonce::from(nonce_raw);

    let inner_len = SIGNALING_NONCE_LEN + payload.len() + SIGNALING_TAG_LEN;
    let mut aad = [0u8; 8];
    aad[..4].copy_from_slice(&ENCRYPTED_SIGNALING_MAGIC.to_be_bytes());
    aad[4..8].copy_from_slice(&(inner_len as u32).to_be_bytes());

    let mut frame = BytesMut::with_capacity(8 + inner_len);
    frame.extend_from_slice(&aad);
    frame.extend_from_slice(&nonce_raw);
    let ct_offset = frame.len();
    frame.extend_from_slice(&payload);

    let tag = aead
        .encrypt_inout_detached(&nonce, &aad, (&mut frame[ct_offset..]).into())
        .map_err(|_| NetError::Crypto("signaling frame AEAD encrypt failed".into()))?;
    frame.extend_from_slice(&tag);

    writer.write_all(&frame).await?;
    writer.flush().await?;
    Ok(())
}

/// Reads either a `write_encrypted_signaling_frame` (detected by `ENCRYPTED_SIGNALING_MAGIC`) or a
/// legacy plaintext `write_signaling_frame`, returning `(SignalingMessage, was_encrypted)`.
pub async fn read_maybe_encrypted_signaling_frame_with_flag<R: AsyncRead + Unpin>(
    reader: &mut R,
    psk: Option<&str>,
) -> Result<(SignalingMessage, bool), NetError> {
    let first_word = reader.read_u32().await?;
    if first_word == ENCRYPTED_SIGNALING_MAGIC {
        let inner_len = reader.read_u32().await? as usize;
        let min_inner = SIGNALING_NONCE_LEN + 1 + SIGNALING_TAG_LEN;
        let max_inner = MAX_SIGNALING_FRAME_BYTES + SIGNALING_NONCE_LEN + SIGNALING_TAG_LEN;
        if inner_len < min_inner || inner_len > max_inner {
            return Err(NetError::Protocol(format!(
                "invalid encrypted signaling frame length: {} bytes",
                inner_len
            )));
        }
        let key_str = psk.filter(|k| !k.is_empty()).ok_or_else(|| {
            NetError::Crypto("encrypted signaling frame received without cluster_key".into())
        })?;
        let aead = derive_signaling_cipher(key_str)?;

        let mut raw = vec![0u8; inner_len];
        reader.read_exact(&mut raw).await?;

        let mut aad = [0u8; 8];
        aad[..4].copy_from_slice(&ENCRYPTED_SIGNALING_MAGIC.to_be_bytes());
        aad[4..8].copy_from_slice(&(inner_len as u32).to_be_bytes());

        let nonce = Nonce::try_from(&raw[..SIGNALING_NONCE_LEN])
            .map_err(|_| NetError::Crypto("invalid signaling nonce length".into()))?;
        let tag_start = inner_len - SIGNALING_TAG_LEN;
        let tag = chacha20poly1305::Tag::try_from(&raw[tag_start..])
            .map_err(|_| NetError::Crypto("invalid signaling tag length".into()))?;
        let mut ct_buf = BytesMut::from(&raw[SIGNALING_NONCE_LEN..tag_start]);
        aead.decrypt_inout_detached(&nonce, &aad, (&mut ct_buf[..]).into(), &tag)
            .map_err(|_| NetError::Crypto("encrypted signaling frame AEAD auth failed".into()))?;

        let msg = decode_bincode(&ct_buf)?;
        Ok((msg, true))
    } else {
        let len = first_word as usize;
        if len == 0 || len > MAX_SIGNALING_FRAME_BYTES {
            return Err(NetError::Protocol(format!(
                "invalid signaling frame length: {} bytes",
                len
            )));
        }
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf).await?;
        let msg = decode_bincode(&buf)?;
        Ok((msg, false))
    }
}

/// Reads either an encrypted (`ENCRYPTED_SIGNALING_MAGIC`) or plaintext signaling frame.
///
/// When `psk` is configured, a cleartext frame is **rejected**: signaling runs over plain TCP with
/// no server authentication, so a MITM impersonating `serverd` could otherwise feed forged
/// `RegisterAck` / `PunchCoordinate` frames (leaking candidates and steering the handshake).
pub async fn read_maybe_encrypted_signaling_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    psk: Option<&str>,
) -> Result<SignalingMessage, NetError> {
    let (msg, was_encrypted) = read_maybe_encrypted_signaling_frame_with_flag(reader, psk).await?;
    if psk.is_some_and(|k| !k.is_empty()) && !was_encrypted {
        return Err(NetError::Crypto(
            "refusing cleartext signaling frame on a keyed cluster (possible server impersonation)"
                .into(),
        ));
    }
    Ok(msg)
}

/// Writes an encrypted signaling frame whenever a `cluster_key` / PSK is configured, otherwise a
/// legacy plaintext frame. All production peers use this so the cluster key, device identities,
/// host MACs and relay tokens never travel in cleartext on a keyed deployment.
pub async fn write_signaling_frame_auto<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg: &SignalingMessage,
    psk: Option<&str>,
) -> Result<(), NetError> {
    match psk.filter(|k| !k.is_empty()) {
        Some(key) => write_encrypted_signaling_frame(writer, msg, key).await,
        None => write_signaling_frame(writer, msg).await,
    }
}
