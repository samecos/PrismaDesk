//! Byte-compatibility and single-shard recovery tests for FEC packetization.
//!
//! The reference packetizer mirrors the original implementation (one padded buffer copy per
//! data shard and log/exp multiplication per parity byte) so optimizations can be checked for
//! byte-identical headers, shard layout and parity payloads.

use prismadesk_net::{
    EncodedVideoShard, FecFrameAssembler, FecVideoPacketizer, MAX_FEC_BLOCK_DATA_SHARDS,
    MAX_FEC_BLOCK_PARITY_SHARDS, MAX_VIDEO_SHARD_PAYLOAD,
};
use prismadesk_proto::VideoShardHeader;

/// Reference GF(2^8) tables matching the production primitive polynomial `0x11d`.
struct RefGf256 {
    exp: [u8; 512],
    log: [u8; 256],
}

impl RefGf256 {
    fn build() -> Self {
        let mut exp = [0u8; 512];
        let mut log = [0u8; 256];
        let mut x: u16 = 1;
        for i in 0..255 {
            exp[i] = x as u8;
            exp[i + 255] = x as u8;
            log[x as usize] = i as u8;
            x <<= 1;
            if (x & 0x100) != 0 {
                x ^= 0x11d;
            }
        }
        Self { exp, log }
    }

    fn mul(&self, a: u8, b: u8) -> u8 {
        if a == 0 || b == 0 {
            0
        } else {
            let idx = self.log[a as usize] as usize + self.log[b as usize] as usize;
            self.exp[idx]
        }
    }

    fn inv(&self, a: u8) -> u8 {
        assert_ne!(a, 0);
        self.exp[255 - self.log[a as usize] as usize]
    }
}

fn ref_cauchy_coeff(gf: &RefGf256, parity_idx: usize, data_idx: usize, data_shards: usize) -> u8 {
    let x = (data_shards + parity_idx) as u8;
    let y = data_idx as u8;
    gf.inv(x ^ y)
}

/// Original packetizer implementation retained as the byte-exact reference.
#[allow(clippy::too_many_arguments)]
fn reference_packetize(
    fec_overhead_percent: u8,
    track_id: u16,
    substream_id: u8,
    frame_id: u32,
    is_keyframe: bool,
    is_intra_refresh: bool,
    host_encode_us: u32,
    format_tag: u16,
    capture_pts_us: u64,
    frame_bytes: &[u8],
) -> Vec<EncodedVideoShard> {
    let gf = RefGf256::build();
    let max_shard_payload = MAX_VIDEO_SHARD_PAYLOAD;
    let fec_overhead_percent = fec_overhead_percent.min(50);

    let raw_len = frame_bytes.len().max(1);
    let shard_size = max_shard_payload.min(raw_len).max(1);
    let frame_data_shards = frame_bytes.len().div_ceil(shard_size).max(1);
    let block_count = frame_data_shards.div_ceil(MAX_FEC_BLOCK_DATA_SHARDS);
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
        let parity_shards = if fec_overhead_percent == 0 {
            0
        } else {
            ((data_shards * fec_overhead_percent as usize).div_ceil(100))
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
                payload: bytes::Bytes::from(padded),
            });
        }

        for p_idx in 0..parity_shards {
            let mut parity_buf = vec![0u8; shard_size];
            for (d_idx, d_buf) in padded_data.iter().enumerate() {
                let coeff = ref_cauchy_coeff(&gf, p_idx, d_idx, data_shards);
                for (dst_b, &src_b) in parity_buf.iter_mut().zip(d_buf.iter()) {
                    *dst_b ^= gf.mul(coeff, src_b);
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
                payload: bytes::Bytes::from(parity_buf),
            });
        }
    }
    out
}

fn synthetic_frame(len: usize, seed: usize) -> Vec<u8> {
    (0..len)
        .map(|n| ((n * 73 + n / 19 + 13 + seed * 29) % 256) as u8)
        .collect()
}

const LENGTHS: &[usize] = &[
    0,
    1,
    1281,
    1282,
    1283,
    4200,
    65536,
    200 * 1282,
    200 * 1282 + 1,
    262_144,
    512 * 1024,
];

#[test]
fn packetizer_matches_reference_bytes_and_layout() {
    for &overhead in &[0u8, 1, 20, 50, 80] {
        let packetizer = FecVideoPacketizer::new(overhead);
        for (seed, &len) in LENGTHS.iter().enumerate() {
            let frame = synthetic_frame(len, seed);
            let is_keyframe = seed % 2 == 0;
            let is_intra_refresh = seed % 3 == 0;
            let capture_pts_us = 8000 * (seed as u64 + 1);
            let actual = packetizer
                .packetize_frame_with_pts(
                    7,
                    (seed % 2) as u8,
                    seed as u32 + 1,
                    is_keyframe,
                    is_intra_refresh,
                    500,
                    0x0102,
                    capture_pts_us,
                    &frame,
                )
                .expect("packetize");
            let expected = reference_packetize(
                overhead,
                7,
                (seed % 2) as u8,
                seed as u32 + 1,
                is_keyframe,
                is_intra_refresh,
                500,
                0x0102,
                capture_pts_us,
                &frame,
            );
            assert_eq!(
                actual.len(),
                expected.len(),
                "shard count mismatch for len={len} overhead={overhead}"
            );
            for (index, (actual_shard, expected_shard)) in
                actual.iter().zip(expected.iter()).enumerate()
            {
                assert_eq!(
                    actual_shard.header, expected_shard.header,
                    "header mismatch for len={len} overhead={overhead} shard={index}"
                );
                assert_eq!(
                    actual_shard.payload, expected_shard.payload,
                    "payload mismatch for len={len} overhead={overhead} shard={index}"
                );
            }
        }
    }
}

#[test]
fn packetize_frame_without_pts_matches_reference() {
    let packetizer = FecVideoPacketizer::new(20);
    let frame = synthetic_frame(4200, 5);
    let actual = packetizer
        .packetize_frame(3, 1, 9, true, false, 321, 77, &frame)
        .expect("packetize");
    let expected = reference_packetize(20, 3, 1, 9, true, false, 321, 77, 0, &frame);
    assert_eq!(actual.len(), expected.len());
    for (actual_shard, expected_shard) in actual.iter().zip(expected.iter()) {
        assert_eq!(actual_shard.header, expected_shard.header);
        assert_eq!(actual_shard.payload, expected_shard.payload);
    }
}

fn assert_recovers_with_missing_data_shard(
    packetizer: &FecVideoPacketizer,
    frame: &[u8],
    missing_indices: &[usize],
) {
    let shards = packetizer
        .packetize_frame_with_pts(1, 0, 17, true, false, 100, 0, 100, frame)
        .expect("packetize");
    let data_shards: Vec<&EncodedVideoShard> = shards
        .iter()
        .filter(|shard| !shard.header.is_parity())
        .collect();
    let data_shard_count = data_shards.len();
    let last_is_short = data_shards
        .last()
        .is_some_and(|shard| (shard.header.payload_len as usize) < shard.payload.len());
    for &missing in missing_indices {
        assert!(
            missing < data_shard_count,
            "missing index must be a data shard"
        );
        let mut assembler = FecFrameAssembler::new(48);
        let mut delivered = None;
        for shard in &shards {
            if shard.header.shard_index as usize == missing {
                assert!(!shard.header.is_parity());
                continue;
            }
            if let Some(bytes) = assembler
                .push_shard(shard.header, shard.payload.clone())
                .expect("push shard")
            {
                assert!(delivered.is_none(), "frame delivered more than once");
                delivered = Some(bytes);
            }
        }
        let delivered = delivered.expect("frame did not recover");
        if last_is_short && missing == data_shard_count - 1 {
            // A recovered shard carries no payload_len, so losing the short final data shard
            // leaves zero padding at the end of the recovered bitstream. The payload prefix must
            // still match the original frame.
            assert!(delivered.len() >= frame.len());
            assert_eq!(
                &delivered[..frame.len()],
                frame,
                "recovered prefix mismatch with final data shard missing"
            );
            assert!(
                delivered[frame.len()..].iter().all(|&byte| byte == 0),
                "trailing recovered bytes must be zero padding"
            );
        } else {
            assert_eq!(
                &delivered[..],
                frame,
                "frame did not recover exactly with data shard {missing} missing"
            );
        }
    }
}

#[test]
fn single_missing_data_shard_recovers_exact_frame() {
    for &overhead in &[20u8, 50] {
        let packetizer = FecVideoPacketizer::new(overhead);

        let frame_64k = synthetic_frame(65536, 1);
        let data_64k = frame_64k.len().div_ceil(MAX_VIDEO_SHARD_PAYLOAD).max(1);
        let all_indices: Vec<usize> = (0..data_64k).collect();
        assert_recovers_with_missing_data_shard(&packetizer, &frame_64k, &all_indices);

        let frame_256k = synthetic_frame(262_144, 2);
        let data_256k = frame_256k.len().div_ceil(MAX_VIDEO_SHARD_PAYLOAD).max(1);
        assert!(data_256k > MAX_FEC_BLOCK_DATA_SHARDS);
        assert_recovers_with_missing_data_shard(
            &packetizer,
            &frame_256k,
            &[0, 1, data_256k / 2, data_256k - 2, data_256k - 1],
        );

        let small = synthetic_frame(4200, 3);
        let data_small = small.len().div_ceil(MAX_VIDEO_SHARD_PAYLOAD).max(1);
        let small_indices: Vec<usize> = (0..data_small).collect();
        assert_recovers_with_missing_data_shard(&packetizer, &small, &small_indices);
    }
}
