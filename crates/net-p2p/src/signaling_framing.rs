use bytes::BytesMut;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use prismadesk_proto::{SignalingMessage, decode_bincode, encode_bincode};

use crate::NetError;

pub const MAX_SIGNALING_FRAME_BYTES: usize = 4 * 1024 * 1024;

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
