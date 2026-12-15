use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use bytes::{Bytes, BytesMut};
use prismadesk_proto::{MAX_SAFE_UDP_MTU, VideoShardHeader, WireHeader};

use crate::NetError;

/// Usable video payload per UDP shard after outer `WireHeader` (28B), AEAD tag (16B), and `VideoShardHeader`.
pub const MAX_VIDEO_SHARD_PAYLOAD: usize =
    MAX_SAFE_UDP_MTU - WireHeader::LEN - 16 - VideoShardHeader::LEN;

/// Maximum data shards per GF(256) FEC block. Together with up to 32 parity shards this stays
/// under the 255-shard limit of one Reed-Solomon block over GF(2^8).
pub const MAX_FEC_BLOCK_DATA_SHARDS: usize = 200;
/// Maximum parity shards per FEC block; also the stride of parity shard indices inside a frame.
pub const MAX_FEC_BLOCK_PARITY_SHARDS: usize = 32;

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
///
/// Frames larger than one GF(256) block (multi-megabyte 4K lossless keyframes) are split into
/// several independent FEC blocks of at most `MAX_FEC_BLOCK_DATA_SHARDS` data shards each. Shard
/// indices stay unique across the frame: data shard `i` of block `b` is `b * block_data + i`,
/// parity shard `p` of block `b` is `frame_data_shards + b * MAX_FEC_BLOCK_PARITY_SHARDS + p`.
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
        self.packetize_frame_with_pts(
            track_id,
            substream_id,
            frame_id,
            is_keyframe,
            is_intra_refresh,
            host_encode_us,
            format_tag,
            0,
            frame_bytes,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn packetize_frame_with_pts(
        &self,
        track_id: u16,
        substream_id: u8,
        frame_id: u32,
        is_keyframe: bool,
        is_intra_refresh: bool,
        host_encode_us: u32,
        format_tag: u16,
        capture_pts_us: u64,
        frame_bytes: &[u8],
    ) -> Result<Vec<EncodedVideoShard>, NetError> {
        let raw_len = frame_bytes.len().max(1);
        let shard_size = self.max_shard_payload.min(raw_len).max(1);
        let frame_data_shards = frame_bytes.len().div_ceil(shard_size).max(1);
        let block_count = frame_data_shards.div_ceil(MAX_FEC_BLOCK_DATA_SHARDS);
        if block_count > u8::MAX as usize
            || frame_data_shards + block_count * MAX_FEC_BLOCK_PARITY_SHARDS > u16::MAX as usize
        {
            return Err(NetError::Fec(format!(
                "frame too large for the shard index space: {frame_data_shards} data shards in {block_count} FEC blocks"
            )));
        }
        let block_data = frame_data_shards.div_ceil(block_count);

        let mut base_flags = 0u8;
        if is_keyframe {
            base_flags |= VideoShardHeader::FLAG_KEYFRAME;
        }
        if is_intra_refresh {
            base_flags |= VideoShardHeader::FLAG_INTRA_REFRESH;
        }

        let mut out = Vec::with_capacity(frame_data_shards + block_count * 8);

        for block in 0..block_count {
            let first = block * block_data;
            let data_shards = (frame_data_shards - first).min(block_data);
            let parity_shards = if self.fec_overhead_percent == 0 {
                0
            } else {
                ((data_shards * self.fec_overhead_percent as usize).div_ceil(100))
                    .clamp(1, MAX_FEC_BLOCK_PARITY_SHARDS)
            };

            let mut padded_data: Vec<Vec<u8>> = Vec::with_capacity(data_shards);
            for local in 0..data_shards {
                let idx = first + local;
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
                if idx + 1 == frame_data_shards {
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
                        fec_block_index: block as u8,
                        fec_block_count: block_count as u8,
                        frame_data_shards: frame_data_shards as u16,
                        payload_len: slice.len() as u16,
                        host_encode_us,
                        format_tag,
                        capture_pts_us,
                    },
                    payload: Bytes::from(padded),
                });
            }

            // Generate systematic Cauchy parity shards in GF(2^8) for this block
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
                        shard_index: (frame_data_shards
                            + block * MAX_FEC_BLOCK_PARITY_SHARDS
                            + p_idx) as u16,
                        data_shards: data_shards as u16,
                        parity_shards: parity_shards as u16,
                        fec_block_index: block as u8,
                        fec_block_count: block_count as u8,
                        frame_data_shards: frame_data_shards as u16,
                        payload_len: shard_size as u16,
                        host_encode_us,
                        format_tag,
                        capture_pts_us,
                    },
                    payload: Bytes::from(parity_buf),
                });
            }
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

/// One GF(256) FEC block of a frame; `received` is keyed by the shard index within the block
/// (`0..data_shards` data, then parity).
struct InFlightBlock {
    data_shards: usize,
    parity_shards: usize,
    shard_size: usize,
    received: BTreeMap<usize, (VideoShardHeader, Bytes)>,
    completed: Option<Bytes>,
}

impl InFlightBlock {
    /// Returns the block's data bytes once any `data_shards` distinct shards (data or parity)
    /// have arrived, recovering erasures from parity when needed.
    fn try_complete(&mut self) -> Result<Option<Bytes>, NetError> {
        if self.received.len() < self.data_shards {
            return Ok(None);
        }

        // Fast path: all data shards arrived directly without loss
        let all_data_present = (0..self.data_shards).all(|i| self.received.contains_key(&i));
        if all_data_present {
            let mut out = BytesMut::with_capacity(self.data_shards * self.shard_size);
            for i in 0..self.data_shards {
                let (hdr, bytes) = &self.received[&i];
                let len = (hdr.payload_len as usize).min(bytes.len());
                out.extend_from_slice(&bytes[..len]);
            }
            return Ok(Some(out.freeze()));
        }

        // Erasure recovery path: solve only for the missing data shards using received parity shards!
        let missing_data: Vec<usize> = (0..self.data_shards)
            .filter(|i| !self.received.contains_key(i))
            .collect();
        let m = missing_data.len();

        let available_parities: Vec<usize> = (self.data_shards
            ..self.data_shards + self.parity_shards)
            .filter(|p| self.received.contains_key(p))
            .take(m)
            .collect();

        if available_parities.len() < m {
            return Ok(None);
        }

        let shard_size = self.shard_size;
        // For each parity row, subtract contribution of already-known data shards
        let mut rhs: Vec<Vec<u8>> = Vec::with_capacity(m);
        let mut submatrix: Vec<Vec<u8>> = Vec::with_capacity(m);

        for &s_idx in &available_parities {
            let p_idx = s_idx - self.data_shards;
            let mut syndrome = self.received[&s_idx].1.to_vec();
            syndrome.resize(shard_size, 0);

            for d_idx in 0..self.data_shards {
                if let Some((_, d_bytes)) = self.received.get(&d_idx) {
                    let coeff = cauchy_coeff(p_idx, d_idx, self.data_shards);
                    for (dst_b, &src_b) in syndrome.iter_mut().zip(d_bytes.iter()) {
                        *dst_b ^= GF256.mul(coeff, src_b);
                    }
                }
            }
            rhs.push(syndrome);

            let row: Vec<u8> = missing_data
                .iter()
                .map(|&d_idx| cauchy_coeff(p_idx, d_idx, self.data_shards))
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

        let mut out = BytesMut::with_capacity(self.data_shards * shard_size);
        for i in 0..self.data_shards {
            if let Some((hdr, bytes)) = self.received.get(&i) {
                let len = (hdr.payload_len as usize).min(bytes.len());
                out.extend_from_slice(&bytes[..len]);
            } else if let Some(rec) = recovered_map.get(&i) {
                // A recovered shard has no `payload_len`; only the frame's very last data shard can
                // be short, so any zero padding ends up at the end of the bitstream.
                out.extend_from_slice(rec);
            }
        }
        Ok(Some(out.freeze()))
    }
}

struct InFlightFrame {
    frame_data_shards: usize,
    block_data_shards: usize,
    blocks: Vec<InFlightBlock>,
    completed: bool,
}

impl InFlightFrame {
    fn new(header: &VideoShardHeader) -> Self {
        let frame_data_shards = (header.frame_data_shards as usize).max(1);
        let block_count = (header.fec_block_count as usize).max(1);
        let block_data_shards = frame_data_shards.div_ceil(block_count);
        let blocks = (0..block_count)
            .map(|_| InFlightBlock {
                data_shards: 0,
                parity_shards: 0,
                shard_size: 0,
                received: BTreeMap::new(),
                completed: None,
            })
            .collect();
        Self {
            frame_data_shards,
            block_data_shards,
            blocks,
            completed: false,
        }
    }

    /// Data shard count of `block`, derived from the frame layout.
    fn expected_data_shards(&self, block: usize) -> usize {
        (self.frame_data_shards - block * self.block_data_shards).min(self.block_data_shards)
    }

    /// Maps a frame-wide `shard_index` to `(block, index within the block)`.
    fn locate(&self, header: &VideoShardHeader) -> Option<(usize, usize)> {
        let idx = header.shard_index as usize;
        if header.is_parity() {
            if idx < self.frame_data_shards {
                return None;
            }
            let rel = idx - self.frame_data_shards;
            let block = rel / MAX_FEC_BLOCK_PARITY_SHARDS;
            (block < self.blocks.len()).then(|| (block, rel % MAX_FEC_BLOCK_PARITY_SHARDS))
        } else {
            if idx >= self.frame_data_shards {
                return None;
            }
            let block = idx / self.block_data_shards;
            (block < self.blocks.len()).then(|| (block, idx % self.block_data_shards))
        }
    }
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

    /// Inserts a received video/FEC shard. Returns `Ok(Some(frame))` once every FEC block of the
    /// frame has any `data_shards` distinct shards (data or parity).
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

        let entry = self
            .frames
            .entry(key)
            .or_insert_with(|| InFlightFrame::new(&header));

        if entry.completed {
            return Ok(None);
        }

        let (block_idx, local_idx) = entry
            .locate(&header)
            .ok_or_else(|| NetError::Fec("shard_index out of bounds".into()))?;
        let block = &mut entry.blocks[block_idx];
        block.data_shards = header.data_shards as usize;
        block.parity_shards = header.parity_shards as usize;
        let local_idx = if header.is_parity() {
            block.data_shards + local_idx
        } else {
            local_idx
        };
        if local_idx >= block.data_shards + block.parity_shards {
            return Err(NetError::Fec("shard_index out of bounds".into()));
        }

        block.shard_size = block.shard_size.max(payload.len());
        block
            .received
            .entry(local_idx)
            .or_insert((header, payload));

        if block.completed.is_none() {
            block.completed = block.try_complete()?;
        }
        if entry.blocks.iter().any(|b| b.completed.is_none()) {
            return Ok(None);
        }

        entry.completed = true;
        let total: usize = entry
            .blocks
            .iter()
            .filter_map(|b| b.completed.as_ref())
            .map(Bytes::len)
            .sum();
        let mut out = BytesMut::with_capacity(total);
        for block in &entry.blocks {
            if let Some(bytes) = block.completed.as_ref() {
                out.extend_from_slice(bytes);
            }
        }
        Ok(Some(out.freeze()))
    }

    /// Returns frame-wide indices of missing data shards for a partially received frame so the
    /// client can send `SelectiveNack`.
    pub fn missing_data_shards(&self, track_id: u16, substream_id: u8, frame_id: u32) -> Vec<u16> {
        let Some(frame) = self.frames.get(&(track_id, substream_id, frame_id)) else {
            return Vec::new();
        };
        if frame.completed {
            return Vec::new();
        }
        let mut missing = Vec::new();
        for (block_idx, block) in frame.blocks.iter().enumerate() {
            if block.completed.is_some() {
                continue;
            }
            for local in 0..frame.expected_data_shards(block_idx) {
                if !block.received.contains_key(&local) {
                    missing.push((block_idx * frame.block_data_shards + local) as u16);
                }
            }
        }
        missing
    }
}

type ShardCacheKey = (u16, u8, u32, u16);

/// Host-side bounded ring cache of recently transmitted shards keyed by
/// `(track_id, substream_id, frame_id, shard_index)` for instant `SelectiveNack`
/// and `SelectiveNackSubstream` retransmission.
pub struct OutboundShardRetransmitCache {
    max_entries: usize,
    order: VecDeque<ShardCacheKey>,
    shards: HashMap<ShardCacheKey, EncodedVideoShard>,
    seen_substreams: Vec<u8>,
}

impl OutboundShardRetransmitCache {
    pub fn new(max_entries: usize) -> Self {
        let cap = max_entries.max(64);
        Self {
            max_entries: cap,
            order: VecDeque::with_capacity(cap),
            shards: HashMap::with_capacity(cap),
            seen_substreams: vec![0],
        }
    }

    pub fn record_all(&mut self, shards: Vec<EncodedVideoShard>) {
        for shard in shards {
            self.record(shard);
        }
    }

    pub fn record(&mut self, shard: EncodedVideoShard) {
        let key = (
            shard.header.track_id,
            shard.header.substream_id,
            shard.header.frame_id,
            shard.header.shard_index,
        );
        if !self.seen_substreams.contains(&shard.header.substream_id) {
            self.seen_substreams.push(shard.header.substream_id);
        }
        if !self.shards.contains_key(&key) {
            if self.order.len() >= self.max_entries {
                if let Some(evicted) = self.order.pop_front() {
                    self.shards.remove(&evicted);
                }
            }
            self.order.push_back(key);
        }
        self.shards.insert(key, shard);
    }

    /// Substream-disambiguated shard lookup (`SelectiveNackSubstream`, e.g. Dual-NV12 substream 0 vs 1).
    pub fn lookup_substream(
        &self,
        track_id: u16,
        substream_id: u8,
        frame_id: u32,
        shard_indices: &[u16],
    ) -> Vec<EncodedVideoShard> {
        let mut out = Vec::with_capacity(shard_indices.len());
        let mut seen = HashSet::with_capacity(shard_indices.len());
        for &idx in shard_indices {
            if !seen.insert(idx) {
                continue;
            }
            if let Some(shard) = self.shards.get(&(track_id, substream_id, frame_id, idx)) {
                out.push(shard.clone());
            }
        }
        out
    }

    pub fn lookup(&self, track_id: u16, frame_id: u32, shard_indices: &[u16]) -> Vec<EncodedVideoShard> {
        let mut out = Vec::with_capacity(shard_indices.len());
        let mut seen = HashSet::with_capacity(shard_indices.len());
        for &idx in shard_indices {
            if !seen.insert(idx) {
                continue;
            }
            for &sub in &self.seen_substreams {
                if let Some(shard) = self.shards.get(&(track_id, sub, frame_id, idx)) {
                    out.push(shard.clone());
                }
            }
        }
        out
    }
}
