//! PrismaDesk cross-platform client core and C-FFI bridge.
//!
//! This crate implements the controller side of PrismaDesk. Transport framing, end-to-end
//! encryption, FEC packetization, and P2P/relay path selection live in `prismadesk-net`; this
//! crate consumes authenticated `HybridSessionTransport` events, reassembles multi-track FEC
//! video, enforces the asymmetric control-message firewall and clipboard policy, tracks Seamless
//! RemoteApp windows, and exposes a C ABI consumed by Flutter (`dart:ffi`) and native renderers.
//!
//! Modules:
//! - [`video_pipeline`]: multi-track FEC video demuxer supporting Native 4:4:4 / Lossless and
//!   Dual-NV12 chroma reconstruction, plus Selective NACK and Reference Frame Invalidation (RFI)
//!   feedback.
//! - [`seamless_state`]: client-side Seamless RemoteApp window tree and parent-relative popup
//!   anchor engine.
//! - [`wake_client`]: 3-in-1 cold-boot remote power-on orchestrator (LAN Wake-Buddy, WAN direct
//!   WoL, SmartPlug Webhook).
//! - [`session`]: full E2EE P2P + relay hot-standby session engine and Direct LAN mode, including
//!   the host-to-client control-message allow-list and clipboard filtering.
//! - [`ffi`]: thread-safe C-ABI bridge for Flutter `dart:ffi` and native
//!   Metal/D3D11/MediaCodec renderers.
//!
//! Public items from every module are re-exported at the crate root. Strings returned across the
//! C ABI are owned by Rust and must be released with `prismadesk_client_free_string`.

pub mod ffi;
pub mod seamless_state;
pub mod session;
pub mod video_pipeline;
pub mod wake_client;

pub use ffi::*;
pub use seamless_state::*;
pub use session::*;
pub use video_pipeline::*;
pub use wake_client::*;

#[cfg(test)]
mod tests {
    use std::ffi::{CStr, CString};
    use std::ptr;
    use std::time::{Duration, Instant};

    use prismadesk_net::FecVideoPacketizer;
    use prismadesk_proto::{
        ChromaFormat, ColorBitDepth, EncodeQualityMode, SeamlessWindowEvent, SeamlessWindowKind,
        SeamlessWindowMetadata, ServerClusterConfig, VideoCodec, VideoFeedback, VideoTrackConfig,
        WakeMethod, WakeStage, WebhookProvider, WindowBounds,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn video_pipeline_native_444_fec_recovery_and_nack_rfi() {
        let mut demuxer =
            MultiTrackVideoDemuxer::with_timeouts(Duration::from_millis(5), Duration::from_millis(20));
        demuxer.configure_track(VideoTrackConfig {
            track_id: 1,
            target_id: 0,
            codec: VideoCodec::Av1,
            chroma: ChromaFormat::Yuv444Native,
            bit_depth: ColorBitDepth::Bit10Hdr,
            quality_mode: EncodeQualityMode::HardwareLossless,
            width: 3840,
            height: 2160,
            target_fps: 120,
            max_bitrate_kbps: 250_000,
            intra_refresh: true,
        });

        let packetizer = FecVideoPacketizer::new(25);
        let tag = encode_format_tag(VideoCodec::Av1, ChromaFormat::Yuv444Native);

        // Frame 100: drop 2 data shards -> GF(256) parity shards must recover it seamlessly!
        let frame_100: Vec<u8> = (0..18_000).map(|i| ((i * 31 + 7) & 0xFF) as u8).collect();
        let shards_100 = packetizer
            .packetize_frame(1, 0, 100, true, false, 640, tag, &frame_100)
            .expect("packetize 100");
        let mut delivered_100 = None;
        for shard in shards_100 {
            if matches!(shard.header.shard_index, 1 | 4) {
                continue;
            }
            let out = demuxer
                .push_shard(10_000, 11_200, shard.header, shard.payload)
                .expect("push 100");
            if let Some(f) = out.frames.into_iter().next() {
                delivered_100 = Some(f);
                break;
            }
        }
        let f100 = delivered_100.expect("FEC must recover frame 100");
        assert_eq!(f100.track_id, 1);
        assert_eq!(f100.codec, VideoCodec::Av1);
        assert_eq!(f100.chroma, ChromaFormat::Yuv444Native);
        assert_eq!(f100.width, 3840);
        assert_eq!(f100.height, 2160);
        assert!(f100.fec_recovered);
        assert!(f100.aux_chroma_bitstream.is_none());
        assert_eq!(&f100.primary_bitstream[..frame_100.len()], &frame_100[..]);

        // Frame 101: send only shard 0 (incomplete), then frame 102 arrives -> triggers SelectiveNack for 101!
        let frame_101 = vec![0xABu8; 6_000];
        let shards_101 = packetizer
            .packetize_frame(1, 0, 101, false, true, 500, tag, &frame_101)
            .expect("packetize 101");
        let out_101 = demuxer
            .push_shard(20_000, 21_000, shards_101[0].header, shards_101[0].payload.clone())
            .expect("push 101 partial");
        assert!(out_101.frames.is_empty());

        let frame_102 = vec![0xCDu8; 2_000];
        let shards_102 = packetizer
            .packetize_frame(1, 0, 102, false, true, 520, tag, &frame_102)
            .expect("packetize 102");
        let out_102 = demuxer
            .push_shard(28_000, 29_000, shards_102[0].header, shards_102[0].payload.clone())
            .expect("push 102");
        assert!(out_102.feedback.iter().any(|fb| matches!(
            fb,
            VideoFeedback::SelectiveNack {
                track_id: 1,
                frame_id: 101,
                missing_shards
            } if !missing_shards.is_empty()
        )));

        // Advance time past RFI timeout -> must emit InvalidateReferenceFrame preventing freeze/IDR storm!
        let timeout_fbs = demuxer.poll_timeouts(Instant::now() + Duration::from_millis(50));
        assert!(timeout_fbs.iter().any(|fb| matches!(
            fb,
            VideoFeedback::InvalidateReferenceFrame {
                track_id: 1,
                damaged_frame_id: 101,
                last_good_frame_id: 100
            }
        )));
    }

    #[test]
    fn video_pipeline_dual_nv12_substream_pairing() {
        let mut demuxer = MultiTrackVideoDemuxer::new();
        demuxer.configure_track(VideoTrackConfig {
            track_id: 2,
            target_id: 99,
            codec: VideoCodec::Hevc,
            chroma: ChromaFormat::Yuv444DualNv12,
            bit_depth: ColorBitDepth::Bit8Sdr,
            quality_mode: EncodeQualityMode::VisualLossless444,
            width: 2732,
            height: 2048,
            target_fps: 120,
            max_bitrate_kbps: 120_000,
            intra_refresh: true,
        });

        let packetizer = FecVideoPacketizer::new(20);
        let tag = encode_format_tag(VideoCodec::Hevc, ChromaFormat::Yuv444DualNv12);
        let primary_bytes = vec![0x11u8; 4_200];
        let aux_chroma_bytes = vec![0x22u8; 3_100];

        let primary_shards = packetizer
            .packetize_frame(2, 0, 50, true, false, 700, tag, &primary_bytes)
            .expect("primary");
        let aux_shards = packetizer
            .packetize_frame(2, 1, 50, true, false, 710, tag, &aux_chroma_bytes)
            .expect("aux");

        // Push substream 0 completely -> must wait for substream 1
        let mut paired = None;
        for s in primary_shards {
            let out = demuxer
                .push_shard(1000, 1800, s.header, s.payload)
                .expect("push primary");
            assert!(out.frames.is_empty(), "must wait for paired chroma substream");
        }

        // Push substream 1 -> must immediately emit synchronized Dual-NV12 frame
        for s in aux_shards {
            let out = demuxer
                .push_shard(1010, 1820, s.header, s.payload)
                .expect("push aux");
            if let Some(f) = out.frames.into_iter().next() {
                paired = Some(f);
                break;
            }
        }

        let paired = paired.expect("Dual-NV12 primary + aux must emit synchronized frame");
        assert_eq!(paired.frame_id, 50);
        assert_eq!(paired.chroma, ChromaFormat::Yuv444DualNv12);
        assert_eq!(paired.primary_bitstream.as_ref(), primary_bytes.as_slice());
        assert_eq!(
            paired.aux_chroma_bitstream.as_deref(),
            Some(aux_chroma_bytes.as_slice())
        );
        assert_eq!(paired.width, 2732);
        assert_eq!(paired.height, 2048);
    }

    fn dual_nv12_track_config(track_id: u16) -> VideoTrackConfig {
        VideoTrackConfig {
            track_id,
            target_id: 99,
            codec: VideoCodec::Hevc,
            chroma: ChromaFormat::Yuv444DualNv12,
            bit_depth: ColorBitDepth::Bit8Sdr,
            quality_mode: EncodeQualityMode::VisualLossless444,
            width: 2732,
            height: 2048,
            target_fps: 120,
            max_bitrate_kbps: 120_000,
            intra_refresh: true,
        }
    }

    #[test]
    fn video_pipeline_dual_nv12_interleaved_streams_deliver_all_frames() {
        let primary_bytes = vec![0x11u8; 4_200];
        let aux_bytes = vec![0x22u8; 4_200];
        let tag = encode_format_tag(VideoCodec::Hevc, ChromaFormat::Yuv444DualNv12);
        for fec in [0u8, 20u8] {
            for warmup in [0u32, 46, 47, 60] {
                for aux_first in [false, true] {
                    let mut demuxer = MultiTrackVideoDemuxer::new();
                    demuxer.configure_track(dual_nv12_track_config(2));
                    let packetizer = FecVideoPacketizer::new(fec);
                    let total_frames = warmup + 1;
                    let at = if fec == 0 { 1 } else { 2 };
                    let mut delivered = Vec::new();
                    let mut last_frame_shards = Vec::new();
                    for frame_id in 1..=total_frames {
                        let pts = frame_id as u64 * 8_000;
                        let mut primary = packetizer
                            .packetize_frame_with_pts(
                                2,
                                0,
                                frame_id,
                                true,
                                false,
                                700,
                                tag,
                                pts,
                                &primary_bytes,
                            )
                            .expect("primary");
                        let aux = packetizer
                            .packetize_frame_with_pts(
                                2, 1, frame_id, true, false, 700, tag, pts, &aux_bytes,
                            )
                            .expect("aux");
                        let shards = if frame_id == total_frames {
                            if aux_first {
                                let mut combined = aux;
                                combined.splice(at..at, primary);
                                combined
                            } else {
                                primary.splice(at..at, aux);
                                primary
                            }
                        } else {
                            primary.extend(aux);
                            primary
                        };
                        for shard in shards {
                            let out = demuxer
                                .push_shard(1000, 1800, shard.header, shard.payload.clone())
                                .expect("push shard");
                            let duplicate = demuxer
                                .push_shard(1000, 1800, shard.header, shard.payload.clone())
                                .expect("push duplicate shard");
                            assert!(
                                duplicate.frames.is_empty(),
                                "duplicate shard must not emit a frame"
                            );
                            delivered.extend(out.frames);
                            if frame_id == total_frames {
                                last_frame_shards.push((shard.header, shard.payload));
                            }
                        }
                    }
                    assert_eq!(
                        delivered.len(),
                        total_frames as usize,
                        "fec={fec} warmup={warmup} aux_first={aux_first}: every dual-NV12 frame must be delivered"
                    );
                    for (idx, frame) in delivered.iter().enumerate() {
                        let expected_id = idx as u32 + 1;
                        assert_eq!(frame.track_id, 2);
                        assert_eq!(frame.frame_id, expected_id);
                        assert_eq!(frame.capture_pts_us, expected_id as u64 * 8_000);
                        assert_eq!(frame.chroma, ChromaFormat::Yuv444DualNv12);
                        assert_eq!(frame.primary_bitstream.as_ref(), primary_bytes.as_slice());
                        assert_eq!(
                            frame.aux_chroma_bitstream.as_deref(),
                            Some(aux_bytes.as_slice())
                        );
                    }
                    // Replaying a completed frame must not deliver it a second time.
                    for (header, payload) in &last_frame_shards {
                        let replayed = demuxer
                            .push_shard(1000, 1800, *header, payload.clone())
                            .expect("replay completed frame");
                        assert!(
                            replayed.frames.is_empty(),
                            "completed frame replay must not emit a frame"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn video_pipeline_timeout_cleanup_expires_incomplete_tracking_after_early_rfi() {
        let mut demuxer = MultiTrackVideoDemuxer::with_timeouts(
            Duration::from_millis(12),
            Duration::from_millis(45),
        );
        demuxer.configure_track(dual_nv12_track_config(2));
        let packetizer = FecVideoPacketizer::new(0);
        let tag = encode_format_tag(VideoCodec::Hevc, ChromaFormat::Yuv444DualNv12);
        let payload = vec![0x33u8; 4_200];
        let frame_one = packetizer
            .packetize_frame_with_pts(2, 0, 1, true, false, 700, tag, 8_000, &payload)
            .expect("frame 1");
        let first_out = demuxer
            .push_shard(
                1000,
                1800,
                frame_one[0].header,
                frame_one[0].payload.clone(),
            )
            .expect("frame 1 shard");
        assert!(first_out.feedback.is_empty());

        // Jumping three frames ahead reports incomplete frame 1 through gap detection.
        let frame_five = packetizer
            .packetize_frame_with_pts(2, 0, 5, true, false, 700, tag, 40_000, &payload)
            .expect("frame 5");
        let gap_out = demuxer
            .push_shard(
                1000,
                1800,
                frame_five[0].header,
                frame_five[0].payload.clone(),
            )
            .expect("frame 5 shard");
        assert!(gap_out.feedback.iter().any(|fb| matches!(
            fb,
            VideoFeedback::InvalidateReferenceFrame {
                track_id: 2,
                damaged_frame_id: 1,
                last_good_frame_id: 0
            }
        )));
        assert_eq!(demuxer.tracked_substream_entries(), 2);

        let timeout_feedback = demuxer.poll_timeouts(Instant::now() + Duration::from_millis(100));
        assert!(
            !timeout_feedback.iter().any(|fb| matches!(
                fb,
                VideoFeedback::InvalidateReferenceFrame {
                    damaged_frame_id: 1,
                    ..
                }
            )),
            "a frame that already sent its RFI must not send it again"
        );
        assert!(timeout_feedback.iter().any(|fb| matches!(
            fb,
            VideoFeedback::InvalidateReferenceFrame {
                damaged_frame_id: 5,
                ..
            }
        )));
        assert_eq!(
            demuxer.tracked_substream_entries(),
            0,
            "RFI timeout must expire incomplete tracking even after an early RFI"
        );
    }

    #[test]
    fn video_pipeline_multi_track_long_run_keeps_memory_bounded() {
        let dual_tag = encode_format_tag(VideoCodec::Hevc, ChromaFormat::Yuv444DualNv12);
        let native_config = VideoTrackConfig {
            codec: VideoCodec::Hevc,
            chroma: ChromaFormat::Yuv444Native,
            ..dual_nv12_track_config(23)
        };
        let primary_bytes = vec![0x11u8; 4_200];
        let aux_bytes = vec![0x22u8; 4_200];
        let native_bytes = vec![0x44u8; 3_000];
        let packetizer = FecVideoPacketizer::new(20);
        let mut demuxer = MultiTrackVideoDemuxer::with_timeouts(
            Duration::from_millis(12),
            Duration::from_millis(45),
        );
        for track_id in [20u16, 21, 22] {
            demuxer.configure_track(dual_nv12_track_config(track_id));
        }
        demuxer.configure_track(native_config);

        const FRAMES: u32 = 160;
        let mut delivered_track_20 = Vec::new();
        let mut delivered_track_23 = Vec::new();
        let mut gap_rfi_count = 0usize;
        for frame_id in 1..=FRAMES {
            let pts = frame_id as u64 * 8_000;
            // Track 20: healthy Dual-NV12 stream with periodic duplicate shards.
            for (sub, bytes) in [(0u8, &primary_bytes), (1u8, &aux_bytes)] {
                let shards = packetizer
                    .packetize_frame_with_pts(
                        20, sub, frame_id, true, false, 700, dual_tag, pts, bytes,
                    )
                    .expect("track 20 packetize");
                for shard in shards {
                    let out = demuxer
                        .push_shard(1000, 1800, shard.header, shard.payload.clone())
                        .expect("track 20 push");
                    delivered_track_20.extend(out.frames);
                    if frame_id % 17 == 0 {
                        let duplicate = demuxer
                            .push_shard(1000, 1800, shard.header, shard.payload)
                            .expect("track 20 duplicate");
                        assert!(duplicate.frames.is_empty());
                    }
                }
            }
            // Track 21: every frame misses shards and never completes.
            let shards_21 = packetizer
                .packetize_frame_with_pts(
                    21,
                    0,
                    frame_id,
                    true,
                    false,
                    700,
                    dual_tag,
                    pts,
                    &primary_bytes,
                )
                .expect("track 21 packetize");
            let out_21 = demuxer
                .push_shard(
                    1000,
                    1800,
                    shards_21[0].header,
                    shards_21[0].payload.clone(),
                )
                .expect("track 21 push");
            assert!(out_21.frames.is_empty());
            // Track 22: one partial frame per four frames with two fully skipped frames between,
            // so the partial frame receives an early gap RFI before timing out.
            if frame_id % 4 == 1 || frame_id % 4 == 0 {
                let shards_22 = packetizer
                    .packetize_frame_with_pts(
                        22,
                        0,
                        frame_id,
                        true,
                        false,
                        700,
                        dual_tag,
                        pts,
                        &primary_bytes,
                    )
                    .expect("track 22 packetize");
                let out_22 = demuxer
                    .push_shard(
                        1000,
                        1800,
                        shards_22[0].header,
                        shards_22[0].payload.clone(),
                    )
                    .expect("track 22 push");
                assert!(out_22.frames.is_empty());
                gap_rfi_count += out_22
                    .feedback
                    .iter()
                    .filter(|fb| {
                        matches!(
                            fb,
                            VideoFeedback::InvalidateReferenceFrame { track_id: 22, .. }
                        )
                    })
                    .count();
            }
            // Track 23: healthy single-stream native 4:4:4 track.
            let shards_23 = packetizer
                .packetize_frame_with_pts(
                    23,
                    0,
                    frame_id,
                    true,
                    false,
                    700,
                    0x00,
                    pts,
                    &native_bytes,
                )
                .expect("track 23 packetize");
            for shard in shards_23 {
                let out = demuxer
                    .push_shard(1000, 1800, shard.header, shard.payload)
                    .expect("track 23 push");
                delivered_track_23.extend(out.frames);
            }
            if frame_id % 4 == 0 {
                let timeout_feedback =
                    demuxer.poll_timeouts(Instant::now() + Duration::from_millis(100));
                gap_rfi_count += timeout_feedback
                    .iter()
                    .filter(|fb| {
                        matches!(
                            fb,
                            VideoFeedback::InvalidateReferenceFrame { track_id: 22, .. }
                        )
                    })
                    .count();
            }
        }

        assert_eq!(delivered_track_20.len(), FRAMES as usize);
        for (idx, frame) in delivered_track_20.iter().enumerate() {
            let expected_id = idx as u32 + 1;
            assert_eq!(frame.frame_id, expected_id);
            assert_eq!(frame.capture_pts_us, expected_id as u64 * 8_000);
            assert_eq!(frame.primary_bitstream.as_ref(), primary_bytes.as_slice());
            assert_eq!(
                frame.aux_chroma_bitstream.as_deref(),
                Some(aux_bytes.as_slice())
            );
        }
        assert_eq!(delivered_track_23.len(), FRAMES as usize);
        for (idx, frame) in delivered_track_23.iter().enumerate() {
            let expected_id = idx as u32 + 1;
            assert_eq!(frame.frame_id, expected_id);
            assert_eq!(frame.capture_pts_us, expected_id as u64 * 8_000);
            assert_eq!(frame.primary_bitstream.as_ref(), native_bytes.as_slice());
            assert!(frame.aux_chroma_bitstream.is_none());
        }
        assert!(gap_rfi_count >= 2 * (FRAMES as usize / 4));
        assert_eq!(demuxer.pending_dual_pairs(), 0);
        assert_eq!(demuxer.pending_dual_staged_bytes(), 0);
        assert!(
            demuxer.tracked_substream_entries() <= 64,
            "tracked substream metadata must stay bounded, got {}",
            demuxer.tracked_substream_entries()
        );
        for track_id in [20u16, 21, 22, 23] {
            let (tracked, in_flight, buffered_bytes) = demuxer
                .assembler_memory_stats(track_id)
                .expect("registered track");
            assert!(tracked <= 48, "track {track_id} tracked {tracked} frames");
            assert!(in_flight <= 48, "track {track_id} in flight {in_flight}");
            assert!(
                buffered_bytes <= 48 * 1_282,
                "track {track_id} buffered {buffered_bytes} bytes"
            );
        }
        assert_eq!(
            demuxer.assembler_memory_stats(20),
            Some((48, 0, 0)),
            "completed frames must retain only dedup markers"
        );
        assert_eq!(demuxer.assembler_memory_stats(23), Some((48, 0, 0)));
        assert_eq!(
            demuxer.assembler_memory_stats(21),
            Some((48, 48, 48 * 1_282))
        );
    }

    #[test]
    fn video_pipeline_dual_pending_is_bounded_by_frames_and_bytes() {
        let tag = encode_format_tag(VideoCodec::Hevc, ChromaFormat::Yuv444DualNv12);
        let small_payload = vec![0x55u8; 4_200];
        let packetizer = FecVideoPacketizer::new(0);
        let mut demuxer = MultiTrackVideoDemuxer::new();
        demuxer.configure_track(dual_nv12_track_config(30));
        let mut rfi_evictions = 0usize;
        for frame_id in 1..=40u32 {
            // Primary completes while the auxiliary chroma substream never arrives.
            let shards = packetizer
                .packetize_frame_with_pts(
                    30,
                    0,
                    frame_id,
                    true,
                    false,
                    700,
                    tag,
                    frame_id as u64 * 8_000,
                    &small_payload,
                )
                .expect("primary packetize");
            for shard in shards {
                let out = demuxer
                    .push_shard(1000, 1800, shard.header, shard.payload)
                    .expect("primary push");
                assert!(out.frames.is_empty());
                rfi_evictions += out
                    .feedback
                    .iter()
                    .filter(|fb| {
                        matches!(
                            fb,
                            VideoFeedback::InvalidateReferenceFrame { track_id: 30, .. }
                        )
                    })
                    .count();
                assert!(demuxer.pending_dual_pairs() <= MAX_PENDING_DUAL_FRAMES);
                assert!(demuxer.pending_dual_staged_bytes() <= MAX_PENDING_DUAL_BYTES);
            }
        }
        assert_eq!(demuxer.pending_dual_pairs(), MAX_PENDING_DUAL_FRAMES);
        assert_eq!(
            demuxer.pending_dual_staged_bytes(),
            MAX_PENDING_DUAL_FRAMES * small_payload.len()
        );
        assert_eq!(rfi_evictions, 40 - MAX_PENDING_DUAL_FRAMES);
        assert!(demuxer.tracked_substream_entries() <= MAX_PENDING_DUAL_FRAMES);

        // Advancing past the pairing timeout releases the remaining staged primaries.
        let timeout_feedback = demuxer.poll_timeouts(Instant::now() + Duration::from_millis(400));
        assert_eq!(demuxer.pending_dual_pairs(), 0);
        assert_eq!(demuxer.pending_dual_staged_bytes(), 0);
        assert_eq!(demuxer.tracked_substream_entries(), 0);
        assert_eq!(
            timeout_feedback
                .iter()
                .filter(|fb| {
                    matches!(
                        fb,
                        VideoFeedback::InvalidateReferenceFrame { track_id: 30, .. }
                    )
                })
                .count(),
            MAX_PENDING_DUAL_FRAMES
        );

        // Byte cap: 1 MiB primaries force the oldest pairs out before the frame count limit.
        let big_payload = vec![0x66u8; 1024 * 1024];
        demuxer.configure_track(dual_nv12_track_config(31));
        let frames_to_stage = MAX_PENDING_DUAL_BYTES / big_payload.len() + 1;
        for frame_id in 1..=frames_to_stage as u32 {
            let shards = packetizer
                .packetize_frame_with_pts(
                    31,
                    0,
                    frame_id,
                    true,
                    false,
                    700,
                    tag,
                    frame_id as u64 * 8_000,
                    &big_payload,
                )
                .expect("big primary packetize");
            for shard in shards {
                let out = demuxer
                    .push_shard(1000, 1800, shard.header, shard.payload)
                    .expect("big primary push");
                assert!(out.frames.is_empty());
                assert!(demuxer.pending_dual_pairs() <= MAX_PENDING_DUAL_FRAMES);
                assert!(demuxer.pending_dual_staged_bytes() <= MAX_PENDING_DUAL_BYTES);
            }
        }
        assert_eq!(
            demuxer.pending_dual_pairs(),
            MAX_PENDING_DUAL_BYTES / big_payload.len()
        );
        assert_eq!(demuxer.pending_dual_staged_bytes(), MAX_PENDING_DUAL_BYTES);
    }

    #[test]
    fn seamless_window_tree_and_popup_anchor_offsets() {
        let store = SeamlessStateStore::new();

        // Main app window at (200, 150)
        let main_notifs = store.apply_event(SeamlessWindowEvent::WindowCreated {
            meta: SeamlessWindowMetadata {
                window_id: 0x1001,
                owner_window_id: 0,
                process_id: 4242,
                video_track_id: 10,
                kind: SeamlessWindowKind::MainWindow,
                title: "Adobe Photoshop".to_string(),
                bounds: WindowBounds {
                    x: 200,
                    y: 150,
                    width: 1600,
                    height: 1000,
                },
                dpi_scale_percent: 200,
                is_resizable: true,
                is_focused: true,
                z_order: 1,
            },
        });
        assert_eq!(main_notifs.len(), 1);

        // Win32 #32768 context popup menu owned by 0x1001 at (340, 275) -> anchor offset must be (+140, +125)
        let popup_notifs = store.apply_event(SeamlessWindowEvent::WindowCreated {
            meta: SeamlessWindowMetadata {
                window_id: 0x2002,
                owner_window_id: 0x1001,
                process_id: 4242,
                video_track_id: 11,
                kind: SeamlessWindowKind::PopupMenu,
                title: String::new(),
                bounds: WindowBounds {
                    x: 340,
                    y: 275,
                    width: 240,
                    height: 360,
                },
                dpi_scale_percent: 200,
                is_resizable: false,
                is_focused: false,
                z_order: 10,
            },
        });
        match &popup_notifs[0] {
            SeamlessUiNotification::WindowUpserted { window } => {
                assert!(window.is_transient_popup);
                assert!(window.has_resolved_owner);
                assert_eq!(window.parent_anchor_offset_x, 140);
                assert_eq!(window.parent_anchor_offset_y, 125);
            }
            other => panic!("unexpected notification: {other:?}"),
        }

        // Moving parent window updates child popup's parent-relative anchor offset automatically
        let move_notifs = store.apply_event(SeamlessWindowEvent::WindowGeometryChanged {
            window_id: 0x1001,
            bounds: WindowBounds {
                x: 240,
                y: 175,
                width: 1600,
                height: 1000,
            },
            z_order: 1,
        });
        assert_eq!(move_notifs.len(), 2);
        let popup_view = store.get_window(0x2002).expect("popup exists");
        assert_eq!(popup_view.parent_anchor_offset_x, 100);
        assert_eq!(popup_view.parent_anchor_offset_y, 100);

        // Focus & close lifecycle
        store.apply_event(SeamlessWindowEvent::WindowFocusChanged {
            focused_window_id: Some(0x2002),
        });
        assert_eq!(store.focused_window_id(), Some(0x2002));
        let close_notifications =
            store.apply_event(SeamlessWindowEvent::WindowClosed { window_id: 0x2002 });
        assert_eq!(close_notifications.len(), 1, "host owns focus notifications");
        assert!(store.get_window(0x2002).is_none());
        assert_eq!(store.focused_window_id(), None);
    }

    #[test]
    fn seamless_window_tree_snapshot_replaces_stale_state_atomically() {
        let store = SeamlessStateStore::new();
        let meta = |window_id, owner_window_id| SeamlessWindowMetadata {
            window_id,
            owner_window_id,
            process_id: 4242,
            video_track_id: 10,
            kind: if owner_window_id == 0 {
                SeamlessWindowKind::MainWindow
            } else {
                SeamlessWindowKind::PopupMenu
            },
            title: format!("window-{window_id}"),
            bounds: WindowBounds {
                x: 0,
                y: 0,
                width: 640,
                height: 480,
            },
            dpi_scale_percent: 100,
            is_resizable: true,
            is_focused: false,
            z_order: window_id as i32,
        };
        store.apply_event(SeamlessWindowEvent::WindowCreated { meta: meta(1, 0) });
        store.apply_event(SeamlessWindowEvent::WindowCreated { meta: meta(2, 1) });
        store.apply_event(SeamlessWindowEvent::WindowCreated { meta: meta(3, 0) });
        store.apply_event(SeamlessWindowEvent::WindowFocusChanged {
            focused_window_id: Some(1),
        });
        store.apply_event(SeamlessWindowEvent::AppCatalogUpdated {
            apps: vec![prismadesk_proto::RemoteAppEntry {
                app_id: "editor".into(),
                display_name: "Editor".into(),
                executable_path: "C:\\Tools\\editor.exe".into(),
                default_args: Vec::new(),
                working_dir: None,
                icon_png: Vec::new(),
            }],
        });

        let mut recovered_main = meta(1, 0);
        recovered_main.title = "recovered-main".into();
        recovered_main.bounds = WindowBounds {
            x: 500,
            y: 600,
            width: 1280,
            height: 720,
        };
        recovered_main.z_order = 3;
        let mut recovered_dialog = meta(4, 1);
        recovered_dialog.kind = SeamlessWindowKind::Dialog;
        recovered_dialog.bounds = WindowBounds {
            x: 540,
            y: 660,
            width: 400,
            height: 300,
        };
        recovered_dialog.is_focused = true;
        recovered_dialog.z_order = 2;

        let notifications = store.replace_window_tree(vec![recovered_main, recovered_dialog]);
        let mut closed_ids: Vec<u64> = notifications
            .iter()
            .filter_map(|notification| match notification {
                SeamlessUiNotification::WindowClosed { window_id } => Some(*window_id),
                _ => None,
            })
            .collect();
        closed_ids.sort_unstable();
        assert_eq!(closed_ids, vec![2, 3], "stale windows must be closed");
        assert!(notifications.iter().any(|notification| matches!(
            notification,
            SeamlessUiNotification::WindowFocusChanged {
                focused_window_id: Some(4)
            }
        )));

        let snapshot = store.snapshot_windows();
        assert_eq!(snapshot.len(), 2);
        let ordered_ids: Vec<u64> = snapshot.iter().map(|view| view.meta.window_id).collect();
        assert_eq!(
            ordered_ids,
            vec![1, 4],
            "EnumWindows z=0 is frontmost, so back-to-front order uses descending z"
        );
        assert_eq!(store.get_window(2), None);
        assert_eq!(store.get_window(3), None);
        assert_eq!(
            store.get_window(1).expect("main survives").meta.title,
            "recovered-main"
        );
        let dialog = store.get_window(4).expect("dialog recovered");
        assert!(dialog.has_resolved_owner);
        assert_eq!(dialog.parent_anchor_offset_x, 40);
        assert_eq!(dialog.parent_anchor_offset_y, 60);
        assert_eq!(store.focused_window_id(), Some(4));
        assert_eq!(
            store.app_catalog().len(),
            1,
            "window resync preserves catalog"
        );

        store.replace_window_tree(Vec::new());
        assert!(store.snapshot_windows().is_empty());
        assert_eq!(store.focused_window_id(), None);
        assert_eq!(store.app_catalog().len(), 1);
    }

    #[test]
    fn ffi_lifecycle_configure_binary_input_wake_and_destroy() {
        let dev_id = CString::new("macbook-pro-m4").unwrap();
        let handle = prismadesk_client_create(dev_id.as_ptr());
        assert!(!handle.is_null());

        let cluster = ServerClusterConfig {
            signaling_endpoint: "127.0.0.1:21116".to_string(),
            stun_primary: "127.0.0.1:21117".to_string(),
            stun_secondary: "127.0.0.1:21118".to_string(),
            relay_nodes: vec![],
            cluster_access_key: Some("prisma-dev-key".to_string()),
        };
        let cluster_json = CString::new(serde_json::to_string(&cluster).unwrap()).unwrap();
        assert_eq!(
            prismadesk_client_configure_cluster(handle, cluster_json.as_ptr()),
            PRISMA_OK
        );

        // Zero-JSON binary pointer & key input calls (returns NOT_CONNECTED when idle, increments counter safely)
        assert_eq!(
            prismadesk_client_send_pointer(handle, 1, 0, 0.5, 0.5, 0, 0, 0, 0, 0.0, 0.0, 0),
            PRISMA_ERR_NOT_CONNECTED
        );
        assert_eq!(
            prismadesk_client_send_key(handle, 0x1E, 0x41, 1, 0),
            PRISMA_ERR_NOT_CONNECTED
        );
        assert_eq!(
            prismadesk_client_send_touch_pen(handle, 1, 1, 0, 0, 0.25, 0.75, 0.8, 12.0, -4.0, 0, 0),
            PRISMA_ERR_NOT_CONNECTED
        );
        let unicode = CString::new("你好PrismaDesk").unwrap();
        assert_eq!(
            prismadesk_client_send_unicode(handle, unicode.as_ptr()),
            PRISMA_ERR_NOT_CONNECTED
        );
        assert_eq!(unsafe { (*handle).input_events_dispatched() }, 4);

        // Trigger 3-in-1 Wake plan via FFI with a local WanDirectWol target (loopback UDP)
        let plan = WakeHostPlan {
            target_device_id: "rtx5070ti-workstation".to_string(),
            methods: vec![WakeMethod::WanDirectWol {
                ddns_host: "127.0.0.1".to_string(),
                port: 9,
                target_mac: [0xAA, 0xBB, 0xCC, 0x11, 0x22, 0x33],
            }],
            server_listen_secs: 1,
        };
        let plan_json = CString::new(serde_json::to_string(&plan).unwrap()).unwrap();
        assert_eq!(
            prismadesk_client_trigger_wake_json(handle, plan_json.as_ptr()),
            PRISMA_OK
        );

        // Wait briefly for the async wake event to land in UI queue
        let mut got_wake_event = false;
        for _ in 0..40 {
            let ev_ptr = prismadesk_client_poll_ui_event_json(handle);
            if !ev_ptr.is_null() {
                let s = unsafe { CStr::from_ptr(ev_ptr) }.to_str().unwrap().to_string();
                prismadesk_client_free_string(ev_ptr);
                if s.contains("wake_progress") && s.contains("MagicPacketSent") {
                    got_wake_event = true;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(got_wake_event, "expected WakeProgress MagicPacketSent event from FFI queue");

        // Verify stats JSON & seamless windows JSON return valid UTF-8 JSON
        let stats_ptr = prismadesk_client_get_stats_json(handle);
        assert!(!stats_ptr.is_null());
        let stats_str = unsafe { CStr::from_ptr(stats_ptr) }.to_str().unwrap().to_string();
        prismadesk_client_free_string(stats_ptr);
        assert!(stats_str.contains("\"state\":\"disconnected\""));

        let win_ptr = prismadesk_client_get_seamless_windows_json(handle);
        assert!(!win_ptr.is_null());
        prismadesk_client_free_string(win_ptr);

        // Register/unregister null callbacks cleanly
        assert_eq!(
            prismadesk_client_register_video_callback(handle, None, ptr::null_mut()),
            PRISMA_OK
        );
        assert_eq!(
            prismadesk_client_register_cursor_callback(handle, None, ptr::null_mut()),
            PRISMA_OK
        );
        assert_eq!(
            prismadesk_client_register_audio_callback(handle, None, ptr::null_mut()),
            PRISMA_OK
        );

        prismadesk_client_destroy(handle);
    }

    #[tokio::test]
    async fn wake_client_smart_plug_webhook_executes_http_post() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 1024];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK")
                .await
                .unwrap();
            req
        });

        let plan = WakeHostPlan {
            target_device_id: "rtx5070ti-host".to_string(),
            methods: vec![WakeMethod::SmartPlugWebhook {
                provider: WebhookProvider::HomeAssistantRest,
                endpoint_url: format!("http://{addr}/api/services/switch/turn_on"),
                bearer_token: Some("ha-token-123".to_string()),
                entity_or_topic: "switch.workstation_ac".to_string(),
                power_cycle_if_needed: false,
            }],
            server_listen_secs: 1,
        };

        let events = WakeClient::execute_wake_plan(None, "client-ipad", &plan, None).await;
        assert!(
            events.iter().any(|e| e.stage == WakeStage::WebhookTriggered),
            "expected WebhookTriggered event, got {events:?}"
        );

        let raw_req = server.await.unwrap();
        assert!(raw_req.contains("POST /api/services/switch/turn_on HTTP/1.1"));
        assert!(raw_req.contains("Authorization: Bearer ha-token-123"));
        assert!(raw_req.contains("switch.workstation_ac"));
    }
}
