//! Length-prefixed framing for signaling messages exchanged over TCP.
//!
//! Signaling runs over plain TCP (or an externally wrapped TLS stream) and is framed as
//! `[u32 big-endian length][bincode SignalingMessage]`. When a cluster key / PSK is configured,
//! frames may be wrapped in a ChaCha20-Poly1305 envelope prefixed by
//! [`ENCRYPTED_SIGNALING_MAGIC`]; the decoders auto-detect the envelope and can reject cleartext
//! frames on keyed deployments.
//!
//! Plaintext and encrypted frames are both capped at [`MAX_SIGNALING_FRAME_BYTES`].
use bytes::BytesMut;
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce, aead::AeadInOut};
use hkdf::Hkdf;
use rand::Rng;
use sha2::Sha256;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use prismadesk_proto::{SignalingMessage, decode_bincode, encode_bincode};

use crate::NetError;

/// Maximum bincode payload size of a signaling frame in bytes (4 MiB).
pub const MAX_SIGNALING_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Magic prefix `"PSEN"` (`0x5053_454E`) identifying a ChaCha20-Poly1305 encrypted signaling frame.
/// Because valid plaintext lengths are `<= 0x0040_0000` (top byte `0x00`), `0x5053_454E` never collides.
pub const ENCRYPTED_SIGNALING_MAGIC: u32 = 0x5053_454E;
/// Length in bytes of the per-frame ChaCha20-Poly1305 nonce.
const SIGNALING_NONCE_LEN: usize = 12;
/// Length in bytes of the Poly1305 authentication tag appended to encrypted frames.
const SIGNALING_TAG_LEN: usize = 16;

/// Derives the ChaCha20-Poly1305 key used for encrypted signaling frames from `psk`.
///
/// Uses HKDF-SHA256 with the salt `prismadesk-v1-signaling-salt` and info string
/// `prismadesk-v1-signaling-aead` to expand a 32-byte key, then builds a fresh AEAD instance.
///
/// # Errors
///
/// Returns `NetError::Crypto` when `psk` is empty or HKDF expansion fails.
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
///
/// The message is bincode-encoded and prefixed with a 4-byte big-endian length, giving the layout
/// `[payload_len: u32 BE][bincode payload]`. Payloads larger than
/// [`MAX_SIGNALING_FRAME_BYTES`] are rejected before anything is written. The whole frame is
/// written with `write_all` and then flushed.
///
/// # Errors
///
/// Returns `NetError::Protocol` if the encoded payload exceeds the frame limit, `NetError::Proto`
/// if encoding fails, and I/O errors from writing or flushing.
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
///
/// Reads the 4-byte big-endian length, rejects zero and lengths above
/// [`MAX_SIGNALING_FRAME_BYTES`], reads exactly that many bytes, and bincode-decodes them.
///
/// # Errors
///
/// Returns `NetError::Protocol` for a zero or oversized length, `NetError::Proto` if decoding
/// fails, and I/O errors from reading the length or body.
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
///
/// `inner_len` is the byte count after the two leading `u32` words
/// (`SIGNALING_NONCE_LEN + payload.len() + SIGNALING_TAG_LEN`). Those two header words are also
/// the 8-byte AEAD AAD, and a fresh random 12-byte nonce is generated per frame. The bincode
/// payload is encrypted in place inside the frame buffer before the detached tag is appended.
///
/// # Errors
///
/// Returns `NetError::Protocol` if the encoded payload exceeds [`MAX_SIGNALING_FRAME_BYTES`],
/// `NetError::Crypto` if the key is missing or AEAD encryption fails, `NetError::Proto` on
/// encoding failure, and I/O errors from the writer.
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

    // inner_len covers nonce + ciphertext + tag; the two leading words double as the AEAD AAD.
    let inner_len = SIGNALING_NONCE_LEN + payload.len() + SIGNALING_TAG_LEN;
    let mut aad = [0u8; 8];
    aad[..4].copy_from_slice(&ENCRYPTED_SIGNALING_MAGIC.to_be_bytes());
    aad[4..8].copy_from_slice(&(inner_len as u32).to_be_bytes());

    // Wire image: 8-byte header (magic, inner_len), then nonce and ciphertext.
    let mut frame = BytesMut::with_capacity(8 + inner_len);
    frame.extend_from_slice(&aad);
    frame.extend_from_slice(&nonce_raw);
    let ct_offset = frame.len();
    frame.extend_from_slice(&payload);

    // Encrypt the payload in place, then append the detached authentication tag.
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
///
/// If the first `u32` equals [`ENCRYPTED_SIGNALING_MAGIC`], the frame is treated as encrypted:
/// the inner length must leave room for exactly one or more ciphertext bytes plus nonce and tag
/// and must not exceed [`MAX_SIGNALING_FRAME_BYTES`] of ciphertext, and a non-empty `psk` is
/// required to derive the key. The two leading words are rebuilt and authenticated as AAD, the
/// detached tag is verified, and the decrypted bytes are bincode-decoded. Otherwise the first
/// word is treated as a plaintext payload length and the frame is returned with `false`.
/// When `psk` is `Some` non-empty, a cleartext frame is rejected immediately after reading the
/// 4-byte first word — no body bytes are read and no payload buffer is allocated.
///
/// # Errors
///
/// Returns `NetError::Crypto` when a cleartext frame is received while a non-empty `psk` is set,
/// for a missing key, malformed nonce/tag lengths, or failed AEAD authentication, and
/// `NetError::Protocol` for invalid lengths, `NetError::Proto` for decode failures, and I/O
/// errors from the reader.
pub async fn read_maybe_encrypted_signaling_frame_with_flag<R: AsyncRead + Unpin>(
    reader: &mut R,
    psk: Option<&str>,
) -> Result<(SignalingMessage, bool), NetError> {
    let first_word = reader.read_u32().await?;
    if first_word == ENCRYPTED_SIGNALING_MAGIC {
        let inner_len = reader.read_u32().await? as usize;
        // Require at least one ciphertext byte plus nonce and tag, and at most the payload limit.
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

        // Rebuild the exact 8-byte header that was read; it is authenticated as AAD.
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
        // Reject cleartext on a keyed cluster right at the header, before allocating or reading
        // an attacker-chosen body.
        if psk.is_some_and(|k| !k.is_empty()) {
            return Err(NetError::Crypto(
                "refusing cleartext signaling frame on a keyed cluster (rejected at header)".into(),
            ));
        }
        // Otherwise the first word is the plaintext payload length; validate and decode it.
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
/// When `psk` is configured, a cleartext frame is **rejected** immediately after reading the
/// 4-byte first word (no body bytes read, no buffer allocated): signaling runs over plain TCP with
/// no server authentication, so a MITM impersonating `serverd` could otherwise feed forged
/// `RegisterAck` / `PunchCoordinate` frames (leaking candidates and steering the handshake).
///
/// # Errors
///
/// Returns `NetError::Crypto` when a cleartext frame arrives while a non-empty `psk` is set, plus
/// any error from [`read_maybe_encrypted_signaling_frame_with_flag`].
pub async fn read_maybe_encrypted_signaling_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    psk: Option<&str>,
) -> Result<SignalingMessage, NetError> {
    let (msg, was_encrypted) = read_maybe_encrypted_signaling_frame_with_flag(reader, psk).await?;
    // Refuse a silent downgrade to cleartext when the cluster is keyed.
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
///
/// An empty `psk` is treated the same as `None`. Returns the errors of
/// [`write_encrypted_signaling_frame`] or [`write_signaling_frame`] respectively.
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn keyed_rejects_plaintext_after_four_bytes_without_reading_body() {
        // Declare a 4 MiB body and never write a single body byte while keeping the writer open:
        // a keyed reader must fail on the header alone instead of blocking on body bytes.
        let (mut reader, mut writer) = tokio::io::duplex(1024);
        writer
            .write_all(&0x0040_0000u32.to_be_bytes())
            .await
            .expect("write header");
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            read_maybe_encrypted_signaling_frame_with_flag(&mut reader, Some("test-psk")),
        )
        .await
        .expect("rejected without waiting for body");
        assert!(matches!(result, Err(NetError::Crypto(_))));
        drop(writer);

        // Send a complete small plaintext frame: only the 4-byte header may be consumed.
        let msg = SignalingMessage::HeartbeatAck {
            server_time_ms: 1_700_000_000_000,
        };
        let payload = encode_bincode(&msg).expect("encode payload");
        assert!(!payload.is_empty());
        let mut encoded = Vec::with_capacity(4 + payload.len());
        encoded.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        encoded.extend_from_slice(&payload);

        let (mut reader, mut writer) = tokio::io::duplex(1024);
        writer.write_all(&encoded).await.expect("write plaintext");
        let rejected = read_maybe_encrypted_signaling_frame(&mut reader, Some("test-psk")).await;
        assert!(matches!(rejected, Err(NetError::Crypto(_))));
        let mut remaining = vec![0u8; payload.len()];
        reader
            .read_exact(&mut remaining)
            .await
            .expect("body still unread in stream");
        assert_eq!(remaining.as_slice(), &payload[..]);
        drop(writer);

        // Without a PSK the existing zero-length plaintext check still applies.
        let (mut reader, mut writer) = tokio::io::duplex(16);
        writer
            .write_all(&0u32.to_be_bytes())
            .await
            .expect("write zero length");
        let zero_len = read_maybe_encrypted_signaling_frame_with_flag(&mut reader, None).await;
        assert!(matches!(zero_len, Err(NetError::Protocol(_))));
    }

    #[tokio::test]
    async fn encrypted_frame_roundtrips_with_key_and_rejected_without_key() {
        let psk = "test-psk";
        let expected = SignalingMessage::HeartbeatAck {
            server_time_ms: 42_424_242,
        };

        let (mut reader, mut writer) = tokio::io::duplex(1024);
        write_encrypted_signaling_frame(&mut writer, &expected, psk)
            .await
            .expect("write encrypted");
        let (got, was_encrypted) =
            read_maybe_encrypted_signaling_frame_with_flag(&mut reader, Some(psk))
                .await
                .expect("read encrypted");
        assert_eq!(got, expected);
        assert!(was_encrypted);

        // A peer without the key cannot read the frame and fails cleanly with Crypto.
        let (mut reader, mut writer) = tokio::io::duplex(1024);
        write_encrypted_signaling_frame(&mut writer, &expected, psk)
            .await
            .expect("write encrypted");
        let without_key = read_maybe_encrypted_signaling_frame_with_flag(&mut reader, None).await;
        assert!(matches!(without_key, Err(NetError::Crypto(_))));
    }
}
