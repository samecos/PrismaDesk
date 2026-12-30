//! GF(2^8) Cauchy Reed-Solomon FEC sharding and frame reassembly for video.
//!
//! [`FecVideoPacketizer`] splits an encoded frame into MTU-sized data shards and generates
//! systematic parity shards over GF(2^8) (primitive polynomial `0x11d`), so the receiver can
//! recover lost shards without a retransmission round trip. [`FecFrameAssembler`] collects
//! shards per `(track_id, substream_id, frame_id)` and reconstructs the frame once every FEC
//! block has enough shards. [`OutboundShardRetransmitCache`] keeps a bounded host-side ring of
//! recently transmitted shards for `SelectiveNack` / `SelectiveNackSubstream` replies.
//!
//! Frames larger than one block are split into independent blocks of at most
//! [`MAX_FEC_BLOCK_DATA_SHARDS`] data shards each; shard indices stay frame-wide and unique (see
//! [`FecVideoPacketizer`]).
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use bytes::{Bytes, BytesMut};
use prismadesk_proto::{MAX_SAFE_UDP_MTU, VideoShardHeader, WireHeader};

use crate::NetError;

/// Usable video payload per UDP shard after outer `WireHeader` (28B), AEAD tag (16B), and `VideoShardHeader`.
///
/// With [`MAX_SAFE_UDP_MTU`] = 1360 and a 34-byte `VideoShardHeader` this is 1282 bytes.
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
    /// Antilog table: `exp[log(a) + log(b)] = a * b` for non-zero `a`, `b`. The 255 entries are
    /// duplicated so the sum of two logs (at most 508) indexes the table without modular reduction.
    exp: [u8; 512],
    /// Discrete log table indexed by field element; `log[0]` stays `0` and is never read because
    /// `mul` handles zero operands explicitly.
    log: [u8; 256],
}

impl Gf256Tables {
    /// Builds the antilog/log tables at compile time using generator `2` and reduction
    /// polynomial `0x11d` (`x^8 + x^4 + x^3 + x^2 + 1`).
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

    /// Multiplies two GF(2^8) elements via table lookups; returns `0` when either operand is `0`.
    #[inline]
    fn mul(&self, a: u8, b: u8) -> u8 {
        if a == 0 || b == 0 {
            0
        } else {
            let idx = self.log[a as usize] as usize + self.log[b as usize] as usize;
            self.exp[idx]
        }
    }

    /// Returns the multiplicative inverse of `a` in GF(2^8).
    ///
    /// `a` must be non-zero; in debug builds a zero input trips `debug_assert!`, while release
    /// builds return `exp[255]` (the inverse computation for `log[0] == 0`).
    #[inline]
    fn inv(&self, a: u8) -> u8 {
        debug_assert!(a != 0);
        self.exp[255 - self.log[a as usize] as usize]
    }
}

/// Shared compile-time GF(2^8) lookup tables used by all FEC encoding and decoding.
static GF256: Gf256Tables = Gf256Tables::build();

/// Cauchy coefficient `1 / (x_p ^ y_d)` in GF(2^8), guaranteed invertible for `data_shards + parity_shards <= 255`.
///
/// `x_p = data_shards + parity_idx` places parity row coordinates after all data coordinates and
/// `y_d = data_idx` selects the data shard, so `x_p ^ y_d` is non-zero throughout a valid block.
#[inline]
fn cauchy_coeff(parity_idx: usize, data_idx: usize, data_shards: usize) -> u8 {
    let x = (data_shards + parity_idx) as u8;
    let y = data_idx as u8;
    GF256.inv(x ^ y)
}

/// One encoded data or parity shard, ready to be sent with its `VideoShardHeader`.
#[derive(Debug, Clone)]
pub struct EncodedVideoShard {
    /// Header describing the shard's position, flags and frame metadata.
    pub header: VideoShardHeader,
    /// Shard bytes: data shards carry `header.payload_len` meaningful bytes followed by zero
    /// padding up to the uniform shard size; parity shards are always the full shard size.
    pub payload: Bytes,
}

/// Compile-time GF(2^8) product table used by the packetizer's Cauchy parity rows.
///
/// Row `c` maps every input byte `b` to `c * b`, so each byte of the parity inner loop costs
/// one table lookup instead of repeated zero checks and log/exp lookups.
struct Gf256MulTable([[u8; 256]; 256]);

impl Gf256MulTable {
    /// Builds the product table with the same primitive polynomial `0x11d` as [`Gf256Tables`].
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
        let mut mul = [[0u8; 256]; 256];
        let mut c = 1usize;
        while c < 256 {
            let mut b = 0usize;
            while b < 256 {
                if b != 0 {
                    mul[c][b] = exp[log[c] as usize + log[b] as usize];
                }
                b += 1;
            }
            c += 1;
        }
        Self(mul)
    }
}

/// Shared compile-time GF(2^8) product table used for FEC parity generation.
static GF256_MUL: Gf256MulTable = Gf256MulTable::build();

/// Splits an encoded GPU bitstream frame (e.g., HEVC 4:4:4 / AV1 4:4:4 / Lossless slice) into MTU-safe shards
/// and generates systematic GF(2^8) Cauchy FEC parity shards so burst packet loss recovers with 0 RTT stall.
///
/// Frames larger than one GF(256) block (multi-megabyte 4K lossless keyframes) are split into
/// several independent FEC blocks of at most `MAX_FEC_BLOCK_DATA_SHARDS` data shards each. Shard
/// indices stay unique across the frame: data shard `i` of block `b` is `b * block_data + i`,
/// parity shard `p` of block `b` is `frame_data_shards + b * MAX_FEC_BLOCK_PARITY_SHARDS + p`.
pub struct FecVideoPacketizer {
    /// Maximum payload bytes per data shard, set to [`MAX_VIDEO_SHARD_PAYLOAD`].
    max_shard_payload: usize,
    /// Parity overhead as a percentage of data shards, clamped to `0..=50` at construction.
    fec_overhead_percent: u8,
}

impl FecVideoPacketizer {
    /// Creates a packetizer with the given parity overhead percentage.
    ///
    /// Values above `50` are clamped to `50`; `0` disables parity generation entirely so blocks
    /// contain only data shards.
    pub fn new(fec_overhead_percent: u8) -> Self {
        Self {
            max_shard_payload: MAX_VIDEO_SHARD_PAYLOAD,
            fec_overhead_percent: fec_overhead_percent.min(50),
        }
    }

    /// Creates a packetizer bounded to `udp_mtu` bytes per outer encrypted UDP datagram
    /// (e.g. [`prismadesk_proto::TUNNEL_SAFE_UDP_MTU`] on Tailscale/WireGuard paths).
    pub fn with_udp_mtu(fec_overhead_percent: u8, udp_mtu: usize) -> Self {
        let clamped_mtu = udp_mtu.clamp(512, MAX_SAFE_UDP_MTU);
        let max_shard_payload = clamped_mtu - WireHeader::LEN - 16 - VideoShardHeader::LEN;
        Self {
            max_shard_payload,
            fec_overhead_percent: fec_overhead_percent.min(50),
        }
    }

    /// Splits a frame into data and parity shards with `capture_pts_us` set to `0`.
    ///
    /// Convenience wrapper around [`Self::packetize_frame_with_pts`] for callers that do not
    /// attach a presentation timestamp.
    ///
    /// # Errors
    ///
    /// Returns [`NetError::Fec`] if the frame does not fit the shard index space accepted by
    /// [`Self::packetize_frame_with_pts`].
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

    /// Splits a frame into data and parity shards, attaching `capture_pts_us` to every shard.
    ///
    /// Each data shard carries up to [`MAX_VIDEO_SHARD_PAYLOAD`] bytes; only the last data shard
    /// of the frame may be shorter and records its byte count in `payload_len`. Data shards are
    /// zero-padded to a uniform shard size for Reed-Solomon arithmetic. An empty frame still
    /// produces one data shard with `payload_len == 0`.
    ///
    /// The frame is split into `block_count = ceil(frame_data_shards / MAX_FEC_BLOCK_DATA_SHARDS)`
    /// GF(2^8) blocks balanced so each block has `block_data = ceil(frame_data_shards /
    /// block_count)` data shards except possibly the last. With non-zero overhead, each block
    /// generates `ceil(data_shards * percent / 100)` parity shards clamped to
    /// `1..=MAX_FEC_BLOCK_PARITY_SHARDS`.
    ///
    /// Frame-wide `shard_index` assignment: data shards use `0..frame_data_shards`; parity shard
    /// `p` of block `b` is `frame_data_shards + b * MAX_FEC_BLOCK_PARITY_SHARDS + p`. The last
    /// data shard of the frame carries `FLAG_END_OF_FRAME`, and parity shards carry
    /// `FLAG_FEC_PARITY`.
    ///
    /// # Errors
    ///
    /// Returns [`NetError::Fec`] when the frame needs more than 255 FEC blocks, or when
    /// `frame_data_shards + block_count * MAX_FEC_BLOCK_PARITY_SHARDS` exceeds `u16::MAX`.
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
        // Uniform shard size keeps data and parity shards equal-length; an empty frame
        // yields one shard.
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
        // Split evenly across blocks; only the final block may hold fewer than `block_data` shards.
        let block_data = frame_data_shards.div_ceil(block_count);

        let mut base_flags = 0u8;
        if is_keyframe {
            base_flags |= VideoShardHeader::FLAG_KEYFRAME;
        }
        if is_intra_refresh {
            base_flags |= VideoShardHeader::FLAG_INTRA_REFRESH;
        }

        let mut out =
            Vec::with_capacity(frame_data_shards + block_count * MAX_FEC_BLOCK_PARITY_SHARDS);

        for block in 0..block_count {
            let first = block * block_data;
            let data_shards = (frame_data_shards - first).min(block_data);
            let parity_shards = if self.fec_overhead_percent == 0 {
                0
            } else {
                ((data_shards * self.fec_overhead_percent as usize).div_ceil(100))
                    .clamp(1, MAX_FEC_BLOCK_PARITY_SHARDS)
            };

            let data_start = out.len();
            for local in 0..data_shards {
                let idx = first + local;
                let start = idx * shard_size;
                let end = ((idx + 1) * shard_size).min(frame_bytes.len());
                let slice = if start < frame_bytes.len() {
                    &frame_bytes[start..end]
                } else {
                    &[][..]
                };

                // Full shards copy straight into their payload; only a short trailing shard
                // needs zero padding to the uniform shard size.
                let payload = if slice.len() == shard_size {
                    Bytes::copy_from_slice(slice)
                } else {
                    let mut padded = vec![0u8; shard_size];
                    padded[..slice.len()].copy_from_slice(slice);
                    Bytes::from(padded)
                };

                let mut flags = base_flags;
                // Only the final data shard of the whole frame carries the end-of-frame marker.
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
                    payload,
                });
            }

            // Generate systematic Cauchy parity shards in GF(2^8) for this block
            // Parity shard p is the XOR sum over data shards d of cauchy_coeff(p, d) * data[d].
            for p_idx in 0..parity_shards {
                let mut parity_buf = vec![0u8; shard_size];
                for (d_idx, data_shard) in
                    out[data_start..data_start + data_shards].iter().enumerate()
                {
                    let coeff = cauchy_coeff(p_idx, d_idx, data_shards);
                    let mul_row = &GF256_MUL.0[coeff as usize];
                    for (dst_b, &src_b) in parity_buf.iter_mut().zip(data_shard.payload.iter()) {
                        *dst_b ^= mul_row[src_b as usize];
                    }
                }
                // Parity shards sit after all frame data indices with a fixed per-block stride.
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
///
/// Performs Gauss-Jordan elimination with row swaps only: for each column, the first row at or
/// below it with a non-zero entry is swapped into the pivot position, the pivot row is scaled by
/// the inverse of its diagonal element, and that column is XOR-ed out of every other row. In
/// GF(2^8), subtraction is XOR.
///
/// # Errors
///
/// Returns [`NetError::Fec`] if a column has no non-zero pivot (singular matrix).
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
    /// Data shard count for this block, taken from the last received shard header.
    data_shards: usize,
    /// Parity shard count for this block, taken from the last received shard header.
    parity_shards: usize,
    /// Largest observed payload length in this block; recovered shards are padded to it.
    shard_size: usize,
    /// Received shards keyed by block-local index (`0..data_shards` data, then parity); the first
    /// copy of a duplicate index wins.
    received: BTreeMap<usize, (VideoShardHeader, Bytes)>,
    /// Reassembled block bytes once enough shards have arrived.
    completed: Option<Bytes>,
}

impl InFlightBlock {
    /// Returns the block's data bytes once any `data_shards` distinct shards (data or parity)
    /// have arrived, recovering erasures from parity when needed.
    ///
    /// Returns `Ok(None)` while fewer than `data_shards` shards are present or while missing data
    /// shards outnumber received parity shards.
    ///
    /// # Errors
    ///
    /// Returns [`NetError::Fec`] if the Cauchy submatrix for the missing shards is singular.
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
        // Build an m x m system over GF(2^8) for the m missing data shards.
        let missing_data: Vec<usize> = (0..self.data_shards)
            .filter(|i| !self.received.contains_key(i))
            .collect();
        let m = missing_data.len();

        // Only the first m received parity shards are needed to solve for m unknowns.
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
        // (subtraction in GF(2^8) is XOR), leaving the syndrome contributed by the missing data.
        let mut rhs: Vec<Vec<u8>> = Vec::with_capacity(m);
        let mut submatrix: Vec<Vec<u8>> = Vec::with_capacity(m);

        for &s_idx in &available_parities {
            let p_idx = s_idx - self.data_shards;
            let mut syndrome = self.received[&s_idx].1.to_vec();
            syndrome.resize(shard_size, 0);

            for d_idx in 0..self.data_shards {
                if let Some((_, d_bytes)) = self.received.get(&d_idx) {
                    let coeff = cauchy_coeff(p_idx, d_idx, self.data_shards);
                    if coeff == 0 {
                        continue;
                    }
                    let mul_row = &GF256_MUL.0[coeff as usize];
                    for (dst_b, &src_b) in syndrome.iter_mut().zip(d_bytes.iter()) {
                        *dst_b ^= mul_row[src_b as usize];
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

        // Solve inv * syndrome for the missing data shards.
        let inv = invert_gf256_matrix(submatrix)?;
        let mut recovered_map: BTreeMap<usize, Vec<u8>> = BTreeMap::new();
        for (r, &missing_d_idx) in missing_data.iter().enumerate() {
            let mut rec = vec![0u8; shard_size];
            for c in 0..m {
                let coeff = inv[r][c];
                if coeff == 0 {
                    continue;
                }
                let mul_row = &GF256_MUL.0[coeff as usize];
                for (dst_b, &src_b) in rec.iter_mut().zip(rhs[c].iter()) {
                    *dst_b ^= mul_row[src_b as usize];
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

/// Reassembly state for one frame split across one or more FEC blocks.
struct InFlightFrame {
    /// Total data shards across all blocks of the frame.
    frame_data_shards: usize,
    /// Data shards per block in the balanced layout (the last block may have fewer).
    block_data_shards: usize,
    /// Per-block reassembly state in block order; empty once the frame completed and only the
    /// dedup marker is kept.
    blocks: Vec<InFlightBlock>,
    /// `true` once every block completed and the frame was emitted.
    completed: bool,
    /// Monotonic arrival sequence assigned by the assembler when the frame was first tracked.
    arrival_seq: u64,
}

impl InFlightFrame {
    /// Allocates empty per-block state from the first received shard header.
    fn new(header: &VideoShardHeader, arrival_seq: u64) -> Self {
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
            arrival_seq,
        }
    }

    /// Data shard count of `block`, derived from the frame layout.
    fn expected_data_shards(&self, block: usize) -> usize {
        (self.frame_data_shards - block * self.block_data_shards).min(self.block_data_shards)
    }

    /// Maps a frame-wide `shard_index` to `(block, index within the block)`.
    ///
    /// Data indices are divided by `block_data_shards`, while parity indices past
    /// `frame_data_shards` are divided by `MAX_FEC_BLOCK_PARITY_SHARDS` because each block
    /// reserves a fixed parity range. Returns `None` when the index falls outside the layout.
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
    /// Tracked frames keyed by `(track_id, substream_id, frame_id)`. Completed frames keep only
    /// a small dedup marker and release their shard buffers.
    frames: HashMap<(u16, u8, u32), InFlightFrame>,
    /// Maximum number of frames tracked simultaneously, at least 4.
    max_tracked_frames: usize,
    /// Monotonic arrival sequence assigned to each newly tracked frame for eviction ordering.
    next_arrival_seq: u64,
}

impl Default for FecFrameAssembler {
    /// Creates an assembler tracking up to 32 frames.
    fn default() -> Self {
        Self::new(32)
    }
}

impl FecFrameAssembler {
    /// Creates an assembler tracking at most `max_tracked_frames` frames, clamped to at least 4.
    pub fn new(max_tracked_frames: usize) -> Self {
        Self {
            frames: HashMap::new(),
            max_tracked_frames: max_tracked_frames.max(4),
            next_arrival_seq: 0,
        }
    }

    /// Frees one tracking slot when the table is full.
    ///
    /// Completed frames hold only dedup state, so they are reclaimed before any in-flight frame;
    /// within each group the frame that arrived first is evicted. Ordering by completion state
    /// and arrival time instead of key order keeps a freshly started frame (for example
    /// substream 0 of a Dual-NV12 frame) alive while older frames are still being reassembled.
    fn evict_for_capacity(&mut self) {
        let victim = self
            .frames
            .iter()
            .filter(|(_, frame)| frame.completed)
            .min_by_key(|(_, frame)| frame.arrival_seq)
            .or_else(|| {
                self.frames
                    .iter()
                    .min_by_key(|(_, frame)| frame.arrival_seq)
            })
            .map(|(key, _)| *key);
        if let Some(victim) = victim {
            self.frames.remove(&victim);
        }
    }

    /// Inserts a received video/FEC shard. Returns `Ok(Some(frame))` once every FEC block of the
    /// frame has any `data_shards` distinct shards (data or parity).
    ///
    /// The first shard for a new `(track_id, substream_id, frame_id)` allocates frame state; when
    /// the table is full, the oldest completed frame (holding only dedup state) is evicted first,
    /// and only when every tracked frame is still in flight is the oldest arrival evicted.
    /// Completed frames release their shard buffers and keep only a dedup marker, so duplicate
    /// shards for an already received block-local index or for a completed frame return
    /// `Ok(None)`.
    ///
    /// # Errors
    ///
    /// Returns [`NetError::Fec`] if the shard index falls outside the frame layout or if erasure
    /// recovery fails for a block (for example a singular matrix).
    pub fn push_shard(
        &mut self,
        header: VideoShardHeader,
        payload: Bytes,
    ) -> Result<Option<Bytes>, NetError> {
        let key = (header.track_id, header.substream_id, header.frame_id);

        if !self.frames.contains_key(&key) {
            if self.frames.len() >= self.max_tracked_frames {
                self.evict_for_capacity();
            }
            let arrival_seq = self.next_arrival_seq;
            self.next_arrival_seq = self.next_arrival_seq.wrapping_add(1);
            self.frames
                .insert(key, InFlightFrame::new(&header, arrival_seq));
        }

        let entry = self.frames.get_mut(&key).expect("frame tracked above");

        if entry.completed {
            return Ok(None);
        }

        let (block_idx, local_idx) = entry
            .locate(&header)
            .ok_or_else(|| NetError::Fec("shard_index out of bounds".into()))?;
        let block = &mut entry.blocks[block_idx];
        block.data_shards = header.data_shards as usize;
        block.parity_shards = header.parity_shards as usize;
        // Parity shards share the block-local index space after the data shards.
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
        // Completed frames only keep their key as a dedup marker; release all shard buffers.
        let finished_blocks = std::mem::take(&mut entry.blocks);
        let total: usize = finished_blocks
            .iter()
            .filter_map(|b| b.completed.as_ref())
            .map(Bytes::len)
            .sum();
        let mut out = BytesMut::with_capacity(total);
        for block in &finished_blocks {
            if let Some(bytes) = block.completed.as_ref() {
                out.extend_from_slice(bytes);
            }
        }
        Ok(Some(out.freeze()))
    }

    /// Returns `true` when the frame has already been assembled and is still remembered as a
    /// completed dedup marker.
    pub fn is_completed(&self, track_id: u16, substream_id: u8, frame_id: u32) -> bool {
        self.frames
            .get(&(track_id, substream_id, frame_id))
            .is_some_and(|frame| frame.completed)
    }

    /// Returns the number of frames currently tracked (in-flight frames plus completed dedup
    /// markers), never more than the configured maximum.
    pub fn tracked_frame_count(&self) -> usize {
        self.frames.len()
    }

    /// Returns the number of tracked frames that are still assembling and retaining shard bytes.
    pub fn in_flight_frame_count(&self) -> usize {
        self.frames
            .values()
            .filter(|frame| !frame.completed)
            .count()
    }

    /// Returns the total shard payload bytes still retained by incomplete frames.
    pub fn buffered_shard_bytes(&self) -> usize {
        self.frames
            .values()
            .filter(|frame| !frame.completed)
            .flat_map(|frame| frame.blocks.iter())
            .flat_map(|block| block.received.values())
            .map(|(_, payload)| payload.len())
            .sum()
    }

    /// Returns frame-wide indices of missing data shards for a partially received frame so the
    /// client can send `SelectiveNack`.
    ///
    /// Only blocks that have not completed are inspected, and only data shards are reported: for
    /// each incomplete block, every absent local data index `0..expected_data_shards(block)` is
    /// mapped to its frame-wide index `block * block_data_shards + local`. Unknown or already
    /// completed frames return an empty vector.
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

/// Retransmission cache key: `(track_id, substream_id, frame_id, shard_index)`.
type ShardCacheKey = (u16, u8, u32, u16);

/// Host-side bounded ring cache of recently transmitted shards keyed by
/// `(track_id, substream_id, frame_id, shard_index)` for instant `SelectiveNack`
/// and `SelectiveNackSubstream` retransmission.
pub struct OutboundShardRetransmitCache {
    /// Hard upper bound on cached shards, at least 64.
    max_entries: usize,
    /// Insertion-order queue of cached keys used for FIFO eviction.
    order: VecDeque<ShardCacheKey>,
    /// Cached shards keyed by track, substream, frame and shard index.
    shards: HashMap<ShardCacheKey, EncodedVideoShard>,
    /// Substream IDs recorded so far; `0` is present from construction and `lookup` scans all of
    /// them.
    seen_substreams: Vec<u8>,
}

impl OutboundShardRetransmitCache {
    /// Creates a cache holding at most `max_entries` shards, clamped to at least 64.
    pub fn new(max_entries: usize) -> Self {
        let cap = max_entries.max(64);
        Self {
            max_entries: cap,
            order: VecDeque::with_capacity(cap),
            shards: HashMap::with_capacity(cap),
            seen_substreams: vec![0],
        }
    }

    /// Records every shard in `shards` into the cache, in iteration order.
    pub fn record_all(&mut self, shards: Vec<EncodedVideoShard>) {
        for shard in shards {
            self.record(shard);
        }
    }

    /// Caches one shard, recording its substream and evicting the oldest inserted shard when the
    /// cache is full.
    ///
    /// Updating an already cached key replaces its payload without changing its position in the
    /// eviction order.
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
        // Only new keys enter the FIFO queue; overwriting an existing key refreshes it in place.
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
    ///
    /// Duplicate indices in `shard_indices` are looked up once; results are cloned shards for the
    /// exact `(track_id, substream_id, frame_id)` in request order.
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

    /// Looks up shards by `(track_id, frame_id, shard_index)` across every substream seen so
    /// far.
    ///
    /// Duplicate indices in `shard_indices` are processed once; for each index, matching shards
    /// from all recorded substreams are cloned into the result.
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

#[cfg(test)]
mod tests {
    use super::*;

    fn packetize_stream(
        packetizer: &FecVideoPacketizer,
        substream_id: u8,
        frame_id: u32,
        bytes: &[u8],
    ) -> Vec<EncodedVideoShard> {
        packetizer
            .packetize_frame(7, substream_id, frame_id, true, false, 500, 0x01, bytes)
            .expect("packetize")
    }

    #[test]
    fn completed_frames_release_payloads_and_ignore_duplicates() {
        let packetizer = FecVideoPacketizer::new(20);
        let frame: Vec<u8> = (0..4_200).map(|i| ((i * 17 + 3) & 0xFF) as u8).collect();
        let shards = packetize_stream(&packetizer, 0, 1, &frame);
        let mut assembler = FecFrameAssembler::new(8);
        let mut delivered = None;
        for shard in &shards {
            if let Some(bytes) = assembler
                .push_shard(shard.header, shard.payload.clone())
                .expect("push")
            {
                delivered = Some(bytes);
            }
        }
        assert_eq!(delivered.as_deref(), Some(frame.as_slice()));
        assert!(assembler.is_completed(7, 0, 1));
        assert_eq!(assembler.tracked_frame_count(), 1);
        assert_eq!(assembler.in_flight_frame_count(), 0);
        assert_eq!(
            assembler.buffered_shard_bytes(),
            0,
            "completed frames must keep only dedup markers, not shard buffers"
        );
        for shard in &shards {
            assert!(
                assembler
                    .push_shard(shard.header, shard.payload.clone())
                    .expect("duplicate push")
                    .is_none(),
                "duplicates of a completed frame must be ignored"
            );
        }
        assert_eq!(assembler.tracked_frame_count(), 1);
        assert_eq!(assembler.buffered_shard_bytes(), 0);
    }

    #[test]
    fn interleaved_dual_streams_keep_in_flight_frames_over_completed_markers() {
        let packetizer = FecVideoPacketizer::new(0);
        let primary: Vec<u8> = vec![0x11; 4_200];
        let aux: Vec<u8> = vec![0x22; 4_200];
        let mut assembler = FecFrameAssembler::new(8);
        let mut warm_delivered = 0usize;
        for frame_id in 1..=8u32 {
            for shard in packetize_stream(&packetizer, 0, frame_id, &primary) {
                warm_delivered += usize::from(
                    assembler
                        .push_shard(shard.header, shard.payload)
                        .expect("warm primary")
                        .is_some(),
                );
            }
            for shard in packetize_stream(&packetizer, 1, frame_id, &aux) {
                warm_delivered += usize::from(
                    assembler
                        .push_shard(shard.header, shard.payload)
                        .expect("warm aux")
                        .is_some(),
                );
            }
        }
        assert_eq!(warm_delivered, 16);
        assert_eq!(assembler.tracked_frame_count(), 8);
        assert_eq!(assembler.buffered_shard_bytes(), 0);

        // The table is full of completed markers. Start frame 9 with a primary shard, deliver
        // the whole auxiliary substream, then the remaining primary shards. Neither in-flight
        // frame may be evicted by the other.
        let mut primary_shards = packetize_stream(&packetizer, 0, 9, &primary);
        let aux_shards = packetize_stream(&packetizer, 1, 9, &aux);
        let mut queue = Vec::new();
        queue.push(primary_shards.remove(0));
        queue.extend(aux_shards);
        queue.extend(primary_shards);
        let mut primary_out = None;
        let mut aux_out = None;
        for shard in queue {
            if let Some(bytes) = assembler
                .push_shard(shard.header, shard.payload)
                .expect("interleaved push")
            {
                match shard.header.substream_id {
                    0 => primary_out = Some(bytes),
                    1 => aux_out = Some(bytes),
                    other => panic!("unexpected substream {other}"),
                }
            }
        }
        assert_eq!(primary_out.as_deref(), Some(primary.as_slice()));
        assert_eq!(aux_out.as_deref(), Some(aux.as_slice()));
        assert!(assembler.tracked_frame_count() <= 8);
        assert_eq!(assembler.buffered_shard_bytes(), 0);
    }

    #[test]
    fn all_in_flight_frames_evict_oldest_arrival_and_stay_bounded() {
        let packetizer = FecVideoPacketizer::new(0);
        let payload = vec![0x5A; 4_200];
        let mut assembler = FecFrameAssembler::new(4);
        // Arrive out of frame-id order; eviction must follow arrival order, not key order.
        for frame_id in [50u32, 10, 20, 30] {
            let shard = &packetize_stream(&packetizer, 0, frame_id, &payload)[0];
            assert!(
                assembler
                    .push_shard(shard.header, shard.payload.clone())
                    .expect("incomplete push")
                    .is_none()
            );
        }
        assert_eq!(assembler.tracked_frame_count(), 4);
        assert_eq!(assembler.in_flight_frame_count(), 4);
        assert_eq!(assembler.buffered_shard_bytes(), 4 * 1_282);

        let shard = &packetize_stream(&packetizer, 0, 40, &payload)[0];
        assembler
            .push_shard(shard.header, shard.payload.clone())
            .expect("fifth incomplete push");
        assert_eq!(assembler.tracked_frame_count(), 4);
        assert_eq!(
            assembler.missing_data_shards(7, 0, 50),
            Vec::<u16>::new(),
            "oldest arrival (frame 50) must be evicted first"
        );
        for kept in [10u32, 20, 30, 40] {
            assert!(
                !assembler.missing_data_shards(7, 0, kept).is_empty(),
                "frame {kept} must remain tracked"
            );
        }
        assert_eq!(assembler.buffered_shard_bytes(), 4 * 1_282);
    }

    #[test]
    fn completed_markers_are_evicted_before_in_flight_frames() {
        let packetizer = FecVideoPacketizer::new(0);
        let payload = vec![0x6B; 4_200];
        let mut assembler = FecFrameAssembler::new(4);
        let partial = packetize_stream(&packetizer, 0, 1, &payload);
        assert!(
            assembler
                .push_shard(partial[0].header, partial[0].payload.clone())
                .unwrap()
                .is_none()
        );
        let mut aux_completed = None;
        for shard in packetize_stream(&packetizer, 1, 1, &payload) {
            aux_completed = assembler
                .push_shard(shard.header, shard.payload)
                .expect("complete slot");
        }
        assert!(aux_completed.is_some());
        // Slot 1 is a completed marker; the other slots are incomplete frames 1..=3.
        for frame_id in 2..=4u32 {
            let shard = &packetize_stream(&packetizer, 0, frame_id, &payload)[0];
            assert!(
                assembler
                    .push_shard(shard.header, shard.payload.clone())
                    .expect("incomplete push")
                    .is_none()
            );
        }
        assert_eq!(assembler.tracked_frame_count(), 4);
        assert_eq!(assembler.in_flight_frame_count(), 4);
        assert!(!assembler.is_completed(7, 1, 1));
        for frame_id in 1..=4u32 {
            assert!(
                !assembler.missing_data_shards(7, 0, frame_id).is_empty(),
                "in-flight primary frame {frame_id} must survive completion eviction"
            );
        }
        assert_eq!(assembler.buffered_shard_bytes(), 4 * 1_282);
    }

    #[test]
    fn tunnel_safe_mtu_packetizer_bounds_datagram_size_and_recovers_loss() {
        let mtu = prismadesk_proto::TUNNEL_SAFE_UDP_MTU;
        let overhead = WireHeader::LEN + 16 + VideoShardHeader::LEN;
        let packetizer = FecVideoPacketizer::with_udp_mtu(10, mtu);
        let frame: Vec<u8> = (0..18_000).map(|i| ((i * 29 + 3) & 0xFF) as u8).collect();
        let shards = packetizer
            .packetize_frame_with_pts(3, 0, 42, true, false, 1200, 0x10, 999_000, &frame)
            .expect("packetize under tunnel MTU");
        assert!(shards.iter().any(|s| s.header.is_parity()));
        for shard in &shards {
            assert!(
                overhead + shard.payload.len() <= mtu,
                "outer datagram {} exceeds tunnel MTU {mtu}",
                overhead + shard.payload.len()
            );
        }

        // Drop one data shard and verify GF(256) parity recovers the exact frame.
        let mut assembler = FecFrameAssembler::new(8);
        let mut recovered = None;
        for shard in shards.into_iter().filter(|s| s.header.shard_index != 2) {
            if let Some(done) = assembler
                .push_shard(shard.header, shard.payload)
                .expect("push shard")
            {
                recovered = Some(done);
                break;
            }
        }
        let assembled = recovered.expect("tunnel-MTU frame recovered");
        assert_eq!(&assembled[..frame.len()], &frame[..]);
    }
}
