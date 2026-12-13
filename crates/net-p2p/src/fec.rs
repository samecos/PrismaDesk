use std::collections::{BTreeMap, VecDeque};

use bytes::{Bytes, BytesMut};
use prismadesk_proto::{MAX_SAFE_UDP_MTU, VideoShardHeader, WireHeader};

use crate::NetError;

/// Usable video payload per UDP shard after outer `WireHeader` (28B), AEAD tag (16B), and `VideoShardHeader` (22B).
pub const MAX_VIDEO_SHARD_PAYLOAD: usize =
    MAX_SAFE_UDP_MTU - WireHeader::LEN - 16 - VideoShardHeader::LEN;

/// Precomputed GF(2^8) tables (`x^8 + x^4 + x^3 + x^2 + 1`, primitive poly `0x11d`)
/// for fast systematic Cauchy Reed-Solomon erasure coding.
struct Gf256Tables {
    exp: [u8; 512],
    log: [u8; 256],
}

impl Gf256Tables {
    const fn build() -> Self {
        let mut exp = [0u8; 512];
        let mut log = [0u8; 256];
        let mut x: u16 = 1;
        let mut i = 0;
        while i < 255 {
            exp[i] = x as u8;
            exp[i + 255] = x as u8;
            log[x as usize] = i as u8;
            x <<= 1;
            if (x & 0x100) != 0 {
                x ^= 0x11d;
            }
            i += 1;
        }
        exp[510] = exp[0];
        exp[511] = exp[1];
        Self { exp, log }
    }

    #[inline]
    fn mul(&self, a: u8, b: u8) -> u8 {
        if a == 0 || b == 0 {
            0
        } else {
            let idx = self.log[a as usize] as usize + self.log[b as usize] as usize;
            self.exp[idx]
        }
    }

    #[inline]
    fn inv(&self, a: u8) -> u8 {
        debug_assert!(a != 0);
        self.exp[255 - self.log[a as usize] as usize]
    }
}

static GF256: Gf256Tables = Gf256Tables::build();

/// Cauchy coefficient `1 / (x_p ^ y_d)` in GF(2^8), guaranteed invertible for `data_shards + parity_shards <= 255`.
#[inline]
fn cauchy_coeff(parity_idx: usize, data_idx: usize, data_shards: usize) -> u8 {
    let x = (data_shards + parity_idx) as u8;
    let y = data_idx as u8;
    GF256.inv(x ^ y)
}

#[derive(Debug, Clone)]
pub struct EncodedVideoShard {
    pub header: VideoShardHeader,
    pub payload: Bytes,
}

/// Splits an encoded GPU bitstream frame (e.g., HEVC 4:4:4 / AV1 4:4:4 / Lossless slice) into MTU-safe shards
/// and generates systematic GF(2^8) Cauchy FEC parity shards so burst packet loss recovers with 0 RTT stall.
pub struct FecVideoPacketizer {
    max_shard_payload: usize,
    fec_overhead_percent: u8,
}

impl FecVideoPacketizer {
    pub fn new(fec_overhead_percent: u8) -> Self {
        Self {
            max_shard_payload: MAX_VIDEO_SHARD_PAYLOAD,
            fec_overhead_percent: fec_overhead_percent.min(50),
        }
    }

    pub fn packetize_frame(
        &self,
        track_id: u16,
        substream_id: u8,
        frame_id: u32,
        is_keyframe: bool,
        is_intra_refresh: bool,
        host_encode_us: u32,
        format_tag: u16,
        frame_bytes: &[u8],
    ) -> Result<Vec<EncodedVideoShard>, NetError> {
        let raw_len = frame_bytes.len().max(1);
        let shard_size = self.max_shard_payload.min(raw_len).max(1);
        let data_shards = frame_bytes.len().div_ceil(shard_size).max(1);
        let parity_shards = if self.fec_overhead_percent == 0 {
            0
        } else {
            ((data_shards * self.fec_overhead_percent as usize).div_ceil(100)).clamp(1, 32)
        };

        if data_shards + parity_shards > 255 {
            return Err(NetError::Fec(format!(
                "frame shard count {} exceeds single-block GF(256) limit; increase MTU or slice count",
                data_shards + parity_shards
            )));
        }

        let mut base_flags = 0u8;
        if is_keyframe {
            base_flags |= VideoShardHeader::FLAG_KEYFRAME;
        }
        if is_intra_refresh {
            base_flags |= VideoShardHeader::FLAG_INTRA_REFRESH;
        }

        let mut padded_data: Vec<Vec<u8>> = Vec::with_capacity(data_shards);
        let mut out = Vec::with_capacity(data_shards + parity_shards);

        for idx in 0..data_shards {
            let start = idx * shard_size;
            let end = ((idx + 1) * shard_size).min(frame_bytes.len());
            let slice = if start < frame_bytes.len() {
                &frame_bytes[start..end]
            } else {
                &[][..]
            };

            let mut padded = vec![0u8; shard_size];
            padded[..slice.len()].copy_from_slice(slice);
            padded_data.push(padded.clone());

            let mut flags = base_flags;
            if idx + 1 == data_shards {
                flags |= VideoShardHeader::FLAG_END_OF_FRAME;
            }

            out.push(EncodedVideoShard {
                header: VideoShardHeader {
                    track_id,
                    substream_id,
                    frame_flags: flags,
                    frame_id,
                    shard_index: idx as u16,
                    data_shards: data_shards as u16,
                    parity_shards: parity_shards as u16,
                    payload_len: slice.len() as u16,
                    host_encode_us,
                    format_tag,
                },
                payload: Bytes::from(padded),
            });
        }

        // Generate systematic Cauchy parity shards in GF(2^8)
        for p_idx in 0..parity_shards {
            let mut parity_buf = vec![0u8; shard_size];
            for (d_idx, d_buf) in padded_data.iter().enumerate() {
                let coeff = cauchy_coeff(p_idx, d_idx, data_shards);
                for (dst_b, &src_b) in parity_buf.iter_mut().zip(d_buf.iter()) {
                    *dst_b ^= GF256.mul(coeff, src_b);
                }
            }
            out.push(EncodedVideoShard {
                header: VideoShardHeader {
                    track_id,
                    substream_id,
                    frame_flags: base_flags | VideoShardHeader::FLAG_FEC_PARITY,
                    frame_id,
                    shard_index: (data_shards + p_idx) as u16,
                    data_shards: data_shards as u16,
                    parity_shards: parity_shards as u16,
                    payload_len: shard_size as u16,
                    host_encode_us,
                    format_tag,
                },
                payload: Bytes::from(parity_buf),
            });
        }

        Ok(out)
    }
}

/// Gaussian elimination over GF(2^8) to invert an `m x m` submatrix for erasure recovery.
fn invert_gf256_matrix(mut mat: Vec<Vec<u8>>) -> Result<Vec<Vec<u8>>, NetError> {
    let n = mat.len();
    let mut inv = vec![vec![0u8; n]; n];
    for (i, row) in inv.iter_mut().enumerate() {
        row[i] = 1;
    }

    for col in 0..n {
        let pivot = (col..n)
            .find(|&r| mat[r][col] != 0)
            .ok_or_else(|| NetError::Fec("singular Cauchy submatrix in GF(256)".into()))?;
        if pivot != col {
            mat.swap(col, pivot);
            inv.swap(col, pivot);
        }

        let diag_inv = GF256.inv(mat[col][col]);
        for c in 0..n {
            mat[col][c] = GF256.mul(mat[col][c], diag_inv);
            inv[col][c] = GF256.mul(inv[col][c], diag_inv);
        }

        for row in 0..n {
            if row != col && mat[row][col] != 0 {
                let factor = mat[row][col];
                for c in 0..n {
                    mat[row][c] ^= GF256.mul(factor, mat[col][c]);
                    inv[row][c] ^= GF256.mul(factor, inv[col][c]);
                }
            }
        }
    }
    Ok(inv)
}

struct InFlightFrame {
    data_shards: usize,
    parity_shards: usize,
    shard_size: usize,
    received: BTreeMap<usize, (VideoShardHeader, Bytes)>,
    completed: bool,
}

/// Client-side zero-stall video frame assembler with GF(2^8) erasure recovery and NACK detection.
pub struct FecFrameAssembler {
    frames: BTreeMap<(u16, u8, u32), InFlightFrame>,
    max_tracked_frames: usize,
}

impl Default for FecFrameAssembler {
    fn default() -> Self {
        Self::new(32)
    }
}

impl FecFrameAssembler {
    pub fn new(max_tracked_frames: usize) -> Self {
        Self {
            frames: BTreeMap::new(),
            max_tracked_frames: max_tracked_frames.max(4),
        }
    }

    /// Inserts a received video/FEC shard. Returns `Ok(Some(ReassembledFrame))` immediately once
    /// any `data_shards` distinct shards (data or parity) have arrived!
    pub fn push_shard(
        &mut self,
        header: VideoShardHeader,
        payload: Bytes,
    ) -> Result<Option<Bytes>, NetError> {
        let key = (header.track_id, header.substream_id, header.frame_id);

        if self.frames.len() >= self.max_tracked_frames && !self.frames.contains_key(&key) {
            if let Some(oldest) = self.frames.keys().next().cloned() {
                self.frames.remove(&oldest);
            }
        }

        let entry = self.frames.entry(key).or_insert_with(|| InFlightFrame {
            data_shards: header.data_shards as usize,
            parity_shards: header.parity_shards as usize,
            shard_size: payload.len(),
            received: BTreeMap::new(),
            completed: false,
        });

        if entry.completed {
            return Ok(None);
        }

        let idx = header.shard_index as usize;
        if idx >= entry.data_shards + entry.parity_shards {
            return Err(NetError::Fec("shard_index out of bounds".into()));
        }
        entry.shard_size = entry.shard_size.max(payload.len());
        entry.received.entry(idx).or_insert((header, payload));

        if entry.received.len() < entry.data_shards {
            return Ok(None);
        }

        // Fast path: all data shards arrived directly without loss
        let all_data_present = (0..entry.data_shards).all(|i| entry.received.contains_key(&i));
        if all_data_present {
            entry.completed = true;
            let mut out = BytesMut::with_capacity(entry.data_shards * entry.shard_size);
            for i in 0..entry.data_shards {
                let (hdr, bytes) = &entry.received[&i];
                let len = (hdr.payload_len as usize).min(bytes.len());
                out.extend_from_slice(&bytes[..len]);
            }
            return Ok(Some(out.freeze()));
        }

        // Erasure recovery path: solve only for the missing data shards using received parity shards!
        let missing_data: Vec<usize> = (0..entry.data_shards)
            .filter(|i| !entry.received.contains_key(i))
            .collect();
        let m = missing_data.len();

        let available_parities: Vec<usize> = (entry.data_shards
            ..entry.data_shards + entry.parity_shards)
            .filter(|p| entry.received.contains_key(p))
            .take(m)
            .collect();

        if available_parities.len() < m {
            return Ok(None);
        }

        let shard_size = entry.shard_size;
        // For each parity row, subtract contribution of already-known data shards
        let mut rhs: Vec<Vec<u8>> = Vec::with_capacity(m);
        let mut submatrix: Vec<Vec<u8>> = Vec::with_capacity(m);

        for &s_idx in &available_parities {
            let p_idx = s_idx - entry.data_shards;
            let mut syndrome = entry.received[&s_idx].1.to_vec();
            syndrome.resize(shard_size, 0);

            for d_idx in 0..entry.data_shards {
                if let Some((_, d_bytes)) = entry.received.get(&d_idx) {
                    let coeff = cauchy_coeff(p_idx, d_idx, entry.data_shards);
                    for (dst_b, &src_b) in syndrome.iter_mut().zip(d_bytes.iter()) {
                        *dst_b ^= GF256.mul(coeff, src_b);
                    }
                }
            }
            rhs.push(syndrome);

            let row: Vec<u8> = missing_data
                .iter()
                .map(|&d_idx| cauchy_coeff(p_idx, d_idx, entry.data_shards))
                .collect();
            submatrix.push(row);
        }

        let inv = invert_gf256_matrix(submatrix)?;
        let mut recovered_map: BTreeMap<usize, Vec<u8>> = BTreeMap::new();
        for (r, &missing_d_idx) in missing_data.iter().enumerate() {
            let mut rec = vec![0u8; shard_size];
            for c in 0..m {
                let coeff = inv[r][c];
                if coeff != 0 {
                    for (dst_b, &src_b) in rec.iter_mut().zip(rhs[c].iter()) {
                        *dst_b ^= GF256.mul(coeff, src_b);
                    }
                }
            }
            recovered_map.insert(missing_d_idx, rec);
        }

        entry.completed = true;
        let mut out = BytesMut::with_capacity(entry.data_shards * shard_size);
        for i in 0..entry.data_shards {
            if let Some((hdr, bytes)) = entry.received.get(&i) {
                let len = (hdr.payload_len as usize).min(bytes.len());
                out.extend_from_slice(&bytes[..len]);
            } else if let Some(rec) = recovered_map.get(&i) {
                // Note: non-final shards always carry full `shard_size`; if final shard was recovered,
                // trailing zero-padding in Annex-B HEVC/H264 RBSP or OBU stream is harmless or trimmed by payload framing.
                out.extend_from_slice(rec);
            }
        }
        Ok(Some(out.freeze()))
    }

    /// Returns missing data shard indices for a partially received frame so client can send `SelectiveNack`.
    pub fn missing_data_shards(&self, track_id: u16, substream_id: u8, frame_id: u32) -> Vec<u16> {
        let Some(frame) = self.frames.get(&(track_id, substream_id, frame_id)) else {
            return Vec::new();
        };
        if frame.completed {
            return Vec::new();
        }
        (0..frame.data_shards)
            .filter(|i| !frame.received.contains_key(i))
            .map(|i| i as u16)
            .collect()
    }
}

/// Host-side bounded ring cache of recently transmitted shards for instant `SelectiveNack` retransmission.
pub struct OutboundShardRetransmitCache {
    max_entries: usize,
    queue: VecDeque<EncodedVideoShard>,
}

impl OutboundShardRetransmitCache {
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(64),
            queue: VecDeque::new(),
        }
    }

    pub fn record(&mut self, shard: EncodedVideoShard) {
        if self.queue.len() >= self.max_entries {
            self.queue.pop_front();
        }
        self.queue.push_back(shard);
    }

    pub fn lookup(&self, track_id: u16, frame_id: u32, shard_indices: &[u16]) -> Vec<EncodedVideoShard> {
        self.queue
            .iter()
            .filter(|s| {
                s.header.track_id == track_id
                    && s.header.frame_id == frame_id
                    && shard_indices.contains(&s.header.shard_index)
            })
            .cloned()
            .collect()
    }
}
