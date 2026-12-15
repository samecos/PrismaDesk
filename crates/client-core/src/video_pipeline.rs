use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use bytes::Bytes;
use prismadesk_net::{FecFrameAssembler, NetError};
use prismadesk_proto::{
    ChromaFormat, VideoCodec, VideoFeedback, VideoShardHeader, VideoTrackConfig,
};

/// Maximum concurrent video tracks accepted from a Host (protects client memory against track-flooding).
pub const MAX_VIDEO_TRACKS: usize = 32;

/// Encodes `(VideoCodec, ChromaFormat)` into the 16-bit wire `format_tag`.
pub fn encode_format_tag(codec: VideoCodec, chroma: ChromaFormat) -> u16 {
    let c: u16 = match codec {
        VideoCodec::Hevc => 0,
        VideoCodec::Av1 => 1,
        VideoCodec::H264 => 2,
    };
    let ch: u16 = match chroma {
        ChromaFormat::Yuv444Native => 0,
        ChromaFormat::Yuv444DualNv12 => 1,
        ChromaFormat::Yuv420 => 2,
        ChromaFormat::LosslessDirtyTile => 3,
    };
    (c << 4) | ch
}

/// Decodes `(VideoCodec, ChromaFormat)` from the 16-bit wire `format_tag`.
pub fn decode_format_tag(format_tag: u16) -> (VideoCodec, ChromaFormat) {
    let codec = match (format_tag >> 4) & 0x0F {
        0 => VideoCodec::Hevc,
        1 => VideoCodec::Av1,
        _ => VideoCodec::H264,
    };
    let chroma = match format_tag & 0x0F {
        0 => ChromaFormat::Yuv444Native,
        1 => ChromaFormat::Yuv444DualNv12,
        2 => ChromaFormat::Yuv420,
        _ => ChromaFormat::LosslessDirtyTile,
    };
    (codec, chroma)
}

/// Complete video frame ready for zero-copy native hardware decoding (VideoToolbox / D3D11VA / MediaCodec).
#[derive(Debug, Clone)]
pub struct AssembledVideoFrame {
    pub track_id: u16,
    pub frame_id: u32,
    pub codec: VideoCodec,
    pub chroma: ChromaFormat,
    pub width: u32,
    pub height: u32,
    pub is_keyframe: bool,
    pub is_intra_refresh: bool,
    /// Primary bitstream (`substream_id == 0`): HEVC 4:4:4 / AV1 4:4:4 / NV12 primary stream.
    pub primary_bitstream: Bytes,
    /// Auxiliary chroma bitstream (`substream_id == 1`) paired by `frame_id` for Dual-NV12 4:4:4 GPU reconstruction.
    pub aux_chroma_bitstream: Option<Bytes>,
    /// Optional lossless dirty-tile patch (`substream_id == 2`).
    pub dirty_tile_payload: Option<Bytes>,
    pub host_encode_us: u32,
    pub network_transit_us: u32,
    /// Shared host monotonic capture presentation timestamp in microseconds (locked to `AudioPacket.capture_pts_us`).
    pub capture_pts_us: u64,
    pub fec_recovered: bool,
}

/// Result of pushing a single UDP video shard into `MultiTrackVideoDemuxer`.
#[derive(Debug, Default)]
pub struct VideoPipelineOutput {
    pub frames: Vec<AssembledVideoFrame>,
    pub feedback: Vec<VideoFeedback>,
}

/// Aggregated video pipeline statistics across all active display & seamless tracks.
#[derive(Debug, Clone, Default)]
pub struct VideoTelemetrySnapshot {
    pub frames_delivered: u64,
    pub fec_recovered_frames: u64,
    pub nacks_sent: u64,
    pub rfi_sent: u64,
    pub fps: f32,
    pub bitrate_mbps: f32,
    pub last_codec: Option<VideoCodec>,
    pub last_chroma: Option<ChromaFormat>,
    pub last_host_encode_us: u32,
    pub last_network_transit_us: u32,
}

#[derive(Debug)]
struct SubstreamMeta {
    first_seen: Instant,
    data_shards: u16,
    seen_data_count: u16,
    seen_parity: bool,
    is_keyframe: bool,
    is_intra_refresh: bool,
    host_encode_us: u32,
    network_transit_us: u32,
    format_tag: u16,
    capture_pts_us: u64,
    nack_sent: bool,
    rfi_sent: bool,
    completed: bool,
}

#[derive(Debug)]
struct CompletedSubstream {
    bitstream: Bytes,
    is_keyframe: bool,
    is_intra_refresh: bool,
    host_encode_us: u32,
    network_transit_us: u32,
    format_tag: u16,
    capture_pts_us: u64,
    fec_recovered: bool,
}

#[derive(Debug)]
struct PendingDualPair {
    created_at: Instant,
    primary: Option<CompletedSubstream>,
    aux: Option<CompletedSubstream>,
}

struct TrackPipelineState {
    track_id: u16,
    config: Option<VideoTrackConfig>,
    assembler: FecFrameAssembler,
    /// Per `(substream_id, frame_id)` tracking for NACK & Reference Frame Invalidation.
    in_flight: BTreeMap<(u8, u32), SubstreamMeta>,
    /// Paired `frame_id` staging map for `ChromaFormat::Yuv444DualNv12` synchronized dual hardware decode.
    dual_pending: BTreeMap<u32, PendingDualPair>,
    highest_seen_frame_id: Option<u32>,
    last_good_frame_id: u32,
    has_good_frame: bool,
}

impl TrackPipelineState {
    fn new(track_id: u16) -> Self {
        Self {
            track_id,
            config: None,
            assembler: FecFrameAssembler::new(48),
            in_flight: BTreeMap::new(),
            dual_pending: BTreeMap::new(),
            highest_seen_frame_id: None,
            last_good_frame_id: 0,
            has_good_frame: false,
        }
    }

    fn dimensions(&self) -> (u32, u32) {
        self.config
            .as_ref()
            .map(|c| (c.width, c.height))
            .unwrap_or((1920, 1080))
    }

    fn resolve_codec_chroma(&self, format_tag: u16, substream_id: u8) -> (VideoCodec, ChromaFormat) {
        let codec_nibble = (format_tag >> 4) & 0x0F;
        let chroma_nibble = format_tag & 0x0F;
        // Every encoder stamps the actual frame's codec & chroma into `format_tag`; prefer it over
        // `ConfigureVideoTrack`, which may arrive out-of-order over UDP or reflect pre-fallback config.
        if codec_nibble <= 2 && chroma_nibble <= 3 {
            let (codec, mut chroma) = decode_format_tag(format_tag);
            if substream_id == 1 {
                chroma = ChromaFormat::Yuv444DualNv12;
            }
            return (codec, chroma);
        }
        if let Some(cfg) = &self.config {
            return (cfg.codec, cfg.chroma);
        }
        let (codec, mut chroma) = decode_format_tag(format_tag);
        if substream_id == 1 {
            chroma = ChromaFormat::Yuv444DualNv12;
        }
        (codec, chroma)
    }

    fn is_dual_nv12(&self, format_tag: u16, substream_id: u8) -> bool {
        let (_, chroma) = self.resolve_codec_chroma(format_tag, substream_id);
        chroma == ChromaFormat::Yuv444DualNv12 || substream_id == 1
    }
}

#[inline]
fn build_selective_nack(
    track_id: u16,
    substream_id: u8,
    frame_id: u32,
    missing_shards: Vec<u16>,
) -> VideoFeedback {
    if substream_id == 0 {
        VideoFeedback::SelectiveNack {
            track_id,
            frame_id,
            missing_shards,
        }
    } else {
        VideoFeedback::SelectiveNackSubstream {
            track_id,
            substream_id,
            frame_id,
            missing_shards,
        }
    }
}

/// Multi-track video stream demuxer and FEC frame assembler manager.
/// Simultaneously manages multiple physical/virtual display tracks and Seamless RemoteApp window tracks.
pub struct MultiTrackVideoDemuxer {
    tracks: BTreeMap<u16, TrackPipelineState>,
    nack_timeout: Duration,
    rfi_timeout: Duration,
    dual_pair_timeout: Duration,
    frames_delivered: u64,
    fec_recovered_frames: u64,
    nacks_sent: u64,
    rfi_sent: u64,
    last_codec: Option<VideoCodec>,
    last_chroma: Option<ChromaFormat>,
    last_host_encode_us: u32,
    last_network_transit_us: u32,
    recent_frames: VecDeque<(Instant, usize)>,
}

impl Default for MultiTrackVideoDemuxer {
    fn default() -> Self {
        Self::new()
    }
}

impl MultiTrackVideoDemuxer {
    pub fn new() -> Self {
        Self {
            tracks: BTreeMap::new(),
            nack_timeout: Duration::from_millis(12),
            rfi_timeout: Duration::from_millis(45),
            // Dual-NV12 substreams arrive one after another; a large 4:4:4 keyframe can span
            // 200+ FEC shards per substream, so allow enough time for both halves to finish
            // assembling even on unoptimised debug builds or a busy CPU.
            dual_pair_timeout: Duration::from_millis(250),
            frames_delivered: 0,
            fec_recovered_frames: 0,
            nacks_sent: 0,
            rfi_sent: 0,
            last_codec: None,
            last_chroma: None,
            last_host_encode_us: 0,
            last_network_transit_us: 0,
            recent_frames: VecDeque::with_capacity(256),
        }
    }

    pub fn with_timeouts(nack_timeout: Duration, rfi_timeout: Duration) -> Self {
        Self {
            nack_timeout,
            rfi_timeout,
            ..Self::new()
        }
    }

    pub fn configure_track(&mut self, config: VideoTrackConfig) {
        if !self.tracks.contains_key(&config.track_id) && self.tracks.len() >= MAX_VIDEO_TRACKS {
            return;
        }
        let state = self
            .tracks
            .entry(config.track_id)
            .or_insert_with(|| TrackPipelineState::new(config.track_id));
        state.config = Some(config);
    }

    pub fn remove_track(&mut self, track_id: u16) {
        self.tracks.remove(&track_id);
    }

    pub fn active_track_ids(&self) -> Vec<u16> {
        self.tracks.keys().copied().collect()
    }

    pub fn track_config(&self, track_id: u16) -> Option<VideoTrackConfig> {
        self.tracks.get(&track_id).and_then(|t| t.config.clone())
    }

    /// Processes a decrypted `VideoShardHeader` + shard payload and outputs any completed frames
    /// and/or immediate `SelectiveNack` / `SelectiveNackSubstream` / `InvalidateReferenceFrame` feedback packets.
    pub fn push_shard(
        &mut self,
        wire_timestamp_us: u32,
        now_us: u32,
        header: VideoShardHeader,
        payload: Bytes,
    ) -> Result<VideoPipelineOutput, NetError> {
        if !self.tracks.contains_key(&header.track_id) && self.tracks.len() >= MAX_VIDEO_TRACKS {
            return Err(NetError::Protocol(format!(
                "maximum concurrent video tracks ({MAX_VIDEO_TRACKS}) exceeded; rejecting track {}",
                header.track_id
            )));
        }

        let now = Instant::now();
        let network_transit_us = now_us.wrapping_sub(wire_timestamp_us);
        let payload_len = payload.len();
        let mut out = VideoPipelineOutput::default();

        let track = self
            .tracks
            .entry(header.track_id)
            .or_insert_with(|| TrackPipelineState::new(header.track_id));

        // Update highest seen frame_id and detect skipped/stalled earlier frames immediately
        if let Some(prev_highest) = track.highest_seen_frame_id {
            if header.frame_id > prev_highest {
                // Check for completely unreceived frame gap (e.g., jumped from frame 10 to frame 13)
                if track.has_good_frame
                    && header.frame_id > track.last_good_frame_id.saturating_add(2)
                    && !header.is_keyframe()
                {
                    // Check if intermediate frames are missing completely (never even saw 1 shard)
                    let suspected_damaged = track.last_good_frame_id.saturating_add(1);
                    let has_primary_inflight = track
                        .in_flight
                        .contains_key(&(0, suspected_damaged));
                    if !has_primary_inflight {
                        out.feedback.push(VideoFeedback::InvalidateReferenceFrame {
                            track_id: track.track_id,
                            damaged_frame_id: suspected_damaged,
                            last_good_frame_id: track.last_good_frame_id,
                        });
                        self.rfi_sent += 1;
                    }
                }
                track.highest_seen_frame_id = Some(header.frame_id);
            }
        } else {
            track.highest_seen_frame_id = Some(header.frame_id);
        }

        // Trigger proactive SelectiveNack / SelectiveNackSubstream for any older incomplete frame
        // once a newer frame begins arriving on that substream.
        let older_keys: Vec<(u8, u32)> = track
            .in_flight
            .iter()
            .filter(|((sub, fid), meta)| {
                *sub == header.substream_id && *fid < header.frame_id && !meta.completed
            })
            .map(|(k, _)| *k)
            .collect();

        for key @ (sub, fid) in older_keys {
            let gap = header.frame_id.saturating_sub(fid);
            if let Some(meta) = track.in_flight.get_mut(&key) {
                if gap >= 3 && !meta.rfi_sent {
                    meta.rfi_sent = true;
                    out.feedback.push(VideoFeedback::InvalidateReferenceFrame {
                        track_id: track.track_id,
                        damaged_frame_id: fid,
                        last_good_frame_id: track.last_good_frame_id,
                    });
                    self.rfi_sent += 1;
                } else if !meta.nack_sent {
                    let missing = track
                        .assembler
                        .missing_data_shards(track.track_id, sub, fid);
                    if !missing.is_empty() {
                        meta.nack_sent = true;
                        out.feedback
                            .push(build_selective_nack(track.track_id, sub, fid, missing));
                        self.nacks_sent += 1;
                    }
                }
            }
        }

        // Record metadata for this shard's frame
        let meta = track
            .in_flight
            .entry((header.substream_id, header.frame_id))
            .or_insert_with(|| SubstreamMeta {
                first_seen: now,
                data_shards: header.frame_data_shards,
                seen_data_count: 0,
                seen_parity: false,
                is_keyframe: header.is_keyframe(),
                is_intra_refresh: (header.frame_flags & VideoShardHeader::FLAG_INTRA_REFRESH) != 0,
                host_encode_us: header.host_encode_us,
                network_transit_us,
                format_tag: header.format_tag,
                capture_pts_us: header.capture_pts_us,
                nack_sent: false,
                rfi_sent: false,
                completed: false,
            });

        if meta.capture_pts_us == 0 && header.capture_pts_us != 0 {
            meta.capture_pts_us = header.capture_pts_us;
        }
        if header.is_parity() {
            meta.seen_parity = true;
        } else {
            meta.seen_data_count = meta.seen_data_count.saturating_add(1);
        }

        // Push into GF(256) Cauchy FEC frame assembler
        if let Some(bitstream) = track.assembler.push_shard(header, payload)? {
            let meta_done = track
                .in_flight
                .get_mut(&(header.substream_id, header.frame_id));
            let (
                is_keyframe,
                is_intra_refresh,
                host_encode_us,
                effective_transit_us,
                format_tag,
                capture_pts_us,
                fec_recovered,
            ) = if let Some(m) = meta_done {
                m.completed = true;
                let recovered = m.seen_parity && m.seen_data_count < m.data_shards;
                (
                    m.is_keyframe,
                    m.is_intra_refresh,
                    m.host_encode_us,
                    m.network_transit_us.min(network_transit_us),
                    m.format_tag,
                    m.capture_pts_us,
                    recovered,
                )
            } else {
                (
                    header.is_keyframe(),
                    (header.frame_flags & VideoShardHeader::FLAG_INTRA_REFRESH) != 0,
                    header.host_encode_us,
                    network_transit_us,
                    header.format_tag,
                    header.capture_pts_us,
                    false,
                )
            };

            let completed_sub = CompletedSubstream {
                bitstream,
                is_keyframe,
                is_intra_refresh,
                host_encode_us,
                network_transit_us: effective_transit_us,
                format_tag,
                capture_pts_us,
                fec_recovered,
            };

            let (width, height) = track.dimensions();
            let (codec, chroma) =
                track.resolve_codec_chroma(completed_sub.format_tag, header.substream_id);
            let is_dual = track.is_dual_nv12(completed_sub.format_tag, header.substream_id);

            let assembled_opt = if header.substream_id == 2 {
                // Static lossless dirty-tile patch delivered immediately
                Some(AssembledVideoFrame {
                    track_id: header.track_id,
                    frame_id: header.frame_id,
                    codec,
                    chroma: ChromaFormat::LosslessDirtyTile,
                    width,
                    height,
                    is_keyframe: completed_sub.is_keyframe,
                    is_intra_refresh: completed_sub.is_intra_refresh,
                    primary_bitstream: Bytes::new(),
                    aux_chroma_bitstream: None,
                    dirty_tile_payload: Some(completed_sub.bitstream),
                    host_encode_us: completed_sub.host_encode_us,
                    network_transit_us: completed_sub.network_transit_us,
                    capture_pts_us: completed_sub.capture_pts_us,
                    fec_recovered: completed_sub.fec_recovered,
                })
            } else if is_dual {
                // Dual-NV12 Chroma-Reconstructed 4:4:4: pair substream 0 (Y + even UV) & substream 1 (odd UV) by frame_id!
                let pair = track
                    .dual_pending
                    .entry(header.frame_id)
                    .or_insert_with(|| PendingDualPair {
                        created_at: now,
                        primary: None,
                        aux: None,
                    });
                if header.substream_id == 0 {
                    pair.primary = Some(completed_sub);
                } else {
                    pair.aux = Some(completed_sub);
                }

                if pair.primary.is_some() && pair.aux.is_some() {
                    let finished = track.dual_pending.remove(&header.frame_id).expect("exists");
                    let p = finished.primary.expect("primary");
                    let a = finished.aux.expect("aux");
                    Some(AssembledVideoFrame {
                        track_id: header.track_id,
                        frame_id: header.frame_id,
                        codec,
                        chroma: ChromaFormat::Yuv444DualNv12,
                        width,
                        height,
                        is_keyframe: p.is_keyframe || a.is_keyframe,
                        is_intra_refresh: p.is_intra_refresh || a.is_intra_refresh,
                        primary_bitstream: p.bitstream,
                        aux_chroma_bitstream: Some(a.bitstream),
                        dirty_tile_payload: None,
                        host_encode_us: p.host_encode_us.max(a.host_encode_us),
                        network_transit_us: p.network_transit_us.max(a.network_transit_us),
                        capture_pts_us: if p.capture_pts_us != 0 {
                            p.capture_pts_us
                        } else {
                            a.capture_pts_us
                        },
                        fec_recovered: p.fec_recovered || a.fec_recovered,
                    })
                } else {
                    None
                }
            } else {
                // Single-stream Native 4:4:4 / Lossless or YUV 4:2:0 (`substream_id == 0`)
                Some(AssembledVideoFrame {
                    track_id: header.track_id,
                    frame_id: header.frame_id,
                    codec,
                    chroma,
                    width,
                    height,
                    is_keyframe: completed_sub.is_keyframe,
                    is_intra_refresh: completed_sub.is_intra_refresh,
                    primary_bitstream: completed_sub.bitstream,
                    aux_chroma_bitstream: None,
                    dirty_tile_payload: None,
                    host_encode_us: completed_sub.host_encode_us,
                    network_transit_us: completed_sub.network_transit_us,
                    capture_pts_us: completed_sub.capture_pts_us,
                    fec_recovered: completed_sub.fec_recovered,
                })
            };

            if let Some(frame) = assembled_opt {
                if !track.has_good_frame || frame.frame_id >= track.last_good_frame_id {
                    track.last_good_frame_id = frame.frame_id;
                    track.has_good_frame = true;
                }
                // Prune older tracking entries for this track
                let keep_after = frame.frame_id.saturating_sub(16);
                track.in_flight.retain(|&(_, fid), _| fid >= keep_after);
                track.dual_pending.retain(|&fid, _| fid >= keep_after);

                let frame_bytes = frame.primary_bitstream.len()
                    + frame.aux_chroma_bitstream.as_ref().map_or(0, |b| b.len())
                    + frame.dirty_tile_payload.as_ref().map_or(0, |b| b.len());

                self.frames_delivered += 1;
                if frame.fec_recovered {
                    self.fec_recovered_frames += 1;
                }
                self.last_codec = Some(frame.codec);
                self.last_chroma = Some(frame.chroma);
                self.last_host_encode_us = frame.host_encode_us;
                self.last_network_transit_us = frame.network_transit_us;
                self.record_recent_frame(now, frame_bytes.max(payload_len));

                out.frames.push(frame);
            }
        }

        Ok(out)
    }

    /// Periodic timer tick (e.g. every 5-10ms) that emits `SelectiveNack` / `SelectiveNackSubstream`
    /// for stalled frames and `InvalidateReferenceFrame` when a frame cannot be recovered in time.
    pub fn poll_timeouts(&mut self, now: Instant) -> Vec<VideoFeedback> {
        let mut feedback = Vec::new();

        for track in self.tracks.values_mut() {
            let mut expired_keys = Vec::new();
            for (&(sub, fid), meta) in &mut track.in_flight {
                if meta.completed {
                    continue;
                }
                let elapsed = now.saturating_duration_since(meta.first_seen);
                if elapsed >= self.rfi_timeout && !meta.rfi_sent {
                    meta.rfi_sent = true;
                    feedback.push(VideoFeedback::InvalidateReferenceFrame {
                        track_id: track.track_id,
                        damaged_frame_id: fid,
                        last_good_frame_id: track.last_good_frame_id,
                    });
                    self.rfi_sent += 1;
                    expired_keys.push((sub, fid));
                } else if elapsed >= self.nack_timeout && !meta.nack_sent {
                    let missing = track.assembler.missing_data_shards(track.track_id, sub, fid);
                    if !missing.is_empty() {
                        meta.nack_sent = true;
                        feedback.push(build_selective_nack(track.track_id, sub, fid, missing));
                        self.nacks_sent += 1;
                    }
                }
            }
            for key in expired_keys {
                track.in_flight.remove(&key);
            }

            // Expire orphaned Dual-NV12 halves whose companion substream never arrived
            let mut orphaned_dual = Vec::new();
            for (&fid, pair) in &track.dual_pending {
                if now.saturating_duration_since(pair.created_at) >= self.dual_pair_timeout {
                    orphaned_dual.push(fid);
                }
            }
            for fid in orphaned_dual {
                track.dual_pending.remove(&fid);
                feedback.push(VideoFeedback::InvalidateReferenceFrame {
                    track_id: track.track_id,
                    damaged_frame_id: fid,
                    last_good_frame_id: track.last_good_frame_id,
                });
                self.rfi_sent += 1;
            }
        }

        feedback
    }

    fn record_recent_frame(&mut self, now: Instant, bytes: usize) {
        self.recent_frames.push_back((now, bytes));
        let cutoff = now.checked_sub(Duration::from_secs(1)).unwrap_or(now);
        while let Some((ts, _)) = self.recent_frames.front() {
            if *ts < cutoff {
                self.recent_frames.pop_front();
            } else {
                break;
            }
        }
    }

    pub fn telemetry_snapshot(&self) -> VideoTelemetrySnapshot {
        let now = Instant::now();
        let cutoff = now.checked_sub(Duration::from_secs(1)).unwrap_or(now);
        let mut count = 0u32;
        let mut bytes_1s = 0usize;
        for &(ts, len) in &self.recent_frames {
            if ts >= cutoff {
                count += 1;
                bytes_1s += len;
            }
        }
        let bitrate_mbps = (bytes_1s as f32 * 8.0) / 1_000_000.0;
        VideoTelemetrySnapshot {
            frames_delivered: self.frames_delivered,
            fec_recovered_frames: self.fec_recovered_frames,
            nacks_sent: self.nacks_sent,
            rfi_sent: self.rfi_sent,
            fps: count as f32,
            bitrate_mbps,
            last_codec: self.last_codec,
            last_chroma: self.last_chroma,
            last_host_encode_us: self.last_host_encode_us,
            last_network_transit_us: self.last_network_transit_us,
        }
    }
}
