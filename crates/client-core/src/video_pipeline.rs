//! Multi-track video shard reassembly, FEC recovery and per-track sink management.
//!
//! [`MultiTrackVideoDemuxer`] turns decrypted `VideoShardHeader` and payload pairs from the
//! multiplexed UDP stream into complete [`AssembledVideoFrame`] values, one stream per display or
//! Seamless RemoteApp window track (`track_id`). Each track owns a `FecFrameAssembler`
//! (GF(2^8) Cauchy Reed-Solomon) that rebuilds frames from data and parity shards, and keeps
//! per-substream state so it can emit Selective NACK and Reference Frame Invalidation (RFI)
//! feedback when shards are missing or late.
//!
//! Substream layout: `substream_id == 0` is the primary bitstream (Native 4:4:4, 4:2:0 or the
//! primary NV12 stream of Dual-NV12); `substream_id == 1` is the auxiliary chroma stream of
//! Dual-NV12, where each 2x2 block is split across the two substreams and both halves are paired
//! by `frame_id` before a frame is emitted; `substream_id == 2` carries a lossless dirty-tile
//! patch. `capture_pts_us` is the Host capture timestamp in microseconds and the shared A/V sync
//! base.
//!
//! The demuxer is synchronous and owns no threads: the caller feeds shards with
//! [`MultiTrackVideoDemuxer::push_shard`], drives timer-based feedback with
//! [`MultiTrackVideoDemuxer::poll_timeouts`], and supplies monotonic `Instant` values.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{Duration, Instant};

use bytes::Bytes;
use prismadesk_net::{FecFrameAssembler, NetError};
use prismadesk_proto::{
    ChromaFormat, VideoCodec, VideoFeedback, VideoShardHeader, VideoTrackConfig,
};

/// Maximum number of concurrent video tracks accepted from a Host.
///
/// Guards client memory against track flooding. [`MultiTrackVideoDemuxer::configure_track`]
/// silently ignores configurations for a new track beyond this limit, and
/// [`MultiTrackVideoDemuxer::push_shard`] returns `NetError::Protocol` for shards of a new
/// track beyond it. Tracks that are already registered remain usable at the limit.
pub const MAX_VIDEO_TRACKS: usize = 32;

/// Maximum number of completed Dual-NV12 half-frames staged per track while waiting for the
/// companion substream. When exceeded, the oldest staged pairs are dropped with an RFI.
pub(crate) const MAX_PENDING_DUAL_FRAMES: usize = 16;

/// Maximum staged Dual-NV12 payload bytes per track before older pairs are dropped with an RFI.
/// The pair that just received a half is always kept, so a single large keyframe can still pair.
pub(crate) const MAX_PENDING_DUAL_BYTES: usize = 8 * 1024 * 1024;

/// Encodes `(VideoCodec, ChromaFormat)` into the 16-bit wire `format_tag`.
///
/// The high nibble holds the codec (`0 = HEVC`, `1 = AV1`, `2 = H264`) and the low nibble the
/// chroma format (`0 = Yuv444Native`, `1 = Yuv444DualNv12`, `2 = Yuv420`,
/// `3 = LosslessDirtyTile`).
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
///
/// Uses the nibble layout written by [`encode_format_tag`]. Unknown codec nibbles decode as
/// `VideoCodec::H264` and unknown chroma nibbles as `ChromaFormat::LosslessDirtyTile`.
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
///
/// A frame is produced once its substream(s) are assembled (and, for Dual-NV12, both halves are
/// paired). Bitstream payloads are cheap `Bytes` handles shared with the assembler. For a
/// dirty-tile patch, `primary_bitstream` is empty and `dirty_tile_payload` holds the patch.
#[derive(Debug, Clone)]
pub struct AssembledVideoFrame {
    /// Host-assigned track identifier (one per display or Seamless window).
    pub track_id: u16,
    /// Frame counter within the track; used to pair Dual-NV12 substreams.
    pub frame_id: u32,
    /// Bitstream codec of the frame.
    pub codec: VideoCodec,
    /// Chroma format of the frame; `Yuv444DualNv12` frames carry `aux_chroma_bitstream`.
    pub chroma: ChromaFormat,
    /// Original primary wire format tag, retained even when tolerant parsing changed codec/chroma.
    pub format_tag: u16,
    /// Original auxiliary wire format tag; present only for a paired Dual-NV12 frame.
    pub aux_format_tag: Option<u16>,
    /// Frame width in pixels from the track configuration, or 1920 when unconfigured.
    pub width: u32,
    /// Frame height in pixels from the track configuration, or 1080 when unconfigured.
    pub height: u32,
    /// True when any contributing substream was flagged as a keyframe.
    pub is_keyframe: bool,
    /// True when any contributing substream carried the intra-refresh flag.
    pub is_intra_refresh: bool,
    /// Primary bitstream (`substream_id == 0`): HEVC 4:4:4 / AV1 4:4:4 / NV12 primary stream.
    /// Empty for dirty-tile patch frames.
    pub primary_bitstream: Bytes,
    /// Auxiliary chroma bitstream (`substream_id == 1`) paired by `frame_id` for Dual-NV12 4:4:4 GPU reconstruction.
    pub aux_chroma_bitstream: Option<Bytes>,
    /// Optional lossless dirty-tile patch (`substream_id == 2`).
    pub dirty_tile_payload: Option<Bytes>,
    /// Host-reported encode latency in microseconds (maximum of the paired substreams).
    pub host_encode_us: u32,
    /// Estimated network transit time in microseconds (maximum of the paired substreams).
    pub network_transit_us: u32,
    /// Shared host monotonic capture presentation timestamp in microseconds (A/V sync base, same
    /// clock as audio capture timestamps). For Dual-NV12 the primary substream value wins when
    /// non-zero, otherwise the auxiliary value is used.
    pub capture_pts_us: u64,
    /// True when FEC parity was required to recover this frame (or either Dual-NV12 substream).
    pub fec_recovered: bool,
}

/// Effect of one explicit track configuration on the decoder generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackConfigurationUpdate {
    /// Idempotent announcement or compatible adoption of an already active preconfigured track.
    Unchanged,
    /// First configuration before any frame created a decoder.
    Started,
    /// Actual identity change requiring decoder teardown and a fresh keyframe.
    Restarted,
}

/// Result of pushing a single UDP video shard into [`MultiTrackVideoDemuxer`].
#[derive(Debug, Default)]
pub struct VideoPipelineOutput {
    /// Frames completed while processing this shard, in completion order.
    pub frames: Vec<AssembledVideoFrame>,
    /// Feedback packets generated while processing this shard (gap detection and proactive
    /// NACK/RFI), to be sent back to the Host.
    pub feedback: Vec<VideoFeedback>,
}

/// Aggregated video pipeline statistics across all active display and Seamless tracks.
#[derive(Debug, Clone, Default)]
pub struct VideoTelemetrySnapshot {
    /// Cumulative number of frames emitted since the demuxer was created.
    pub frames_delivered: u64,
    /// Cumulative number of emitted frames that required FEC parity recovery.
    pub fec_recovered_frames: u64,
    /// Cumulative number of Selective NACK feedback packets emitted.
    pub nacks_sent: u64,
    /// Cumulative number of InvalidateReferenceFrame feedback packets emitted.
    pub rfi_sent: u64,
    /// Number of frames recorded in the last one-second window at snapshot time.
    pub fps: f32,
    /// Approximate throughput of recorded frames over the last second, in megabits per second.
    pub bitrate_mbps: f32,
    /// Codec of the most recently delivered frame, if any.
    pub last_codec: Option<VideoCodec>,
    /// Chroma format of the most recently delivered frame, if any.
    pub last_chroma: Option<ChromaFormat>,
    /// Host encode latency in microseconds of the most recently delivered frame.
    pub last_host_encode_us: u32,
    /// Estimated network transit time in microseconds of the most recently delivered frame.
    pub last_network_transit_us: u32,
}

/// Tracking metadata accumulated from the shards of one `(substream_id, frame_id)` while it is in
/// flight; the base for timeout-driven NACK and RFI decisions.
#[derive(Debug)]
struct SubstreamMeta {
    /// Local monotonic time the first shard of the substream arrived.
    first_seen: Instant,
    /// Total data shards announced by the first shard (`frame_data_shards`).
    data_shards: u16,
    /// Number of data shards observed so far (saturating).
    seen_data_count: u16,
    /// Whether at least one parity shard was observed.
    seen_parity: bool,
    /// Keyframe flag from the first shard.
    is_keyframe: bool,
    /// Intra-refresh flag from the first shard.
    is_intra_refresh: bool,
    /// Host encode latency from the first shard, in microseconds.
    host_encode_us: u32,
    /// Estimated transit time from the first shard, in microseconds.
    network_transit_us: u32,
    /// Wire format tag from the first shard.
    format_tag: u16,
    /// Capture timestamp in microseconds, backfilled if the first shard reported zero.
    capture_pts_us: u64,
    /// Guards so at most one Selective NACK is emitted for this substream.
    nack_sent: bool,
    /// Guards so at most one RFI is emitted for this substream.
    rfi_sent: bool,
    /// Set once the FEC assembler has returned the completed bitstream.
    completed: bool,
}

/// A fully assembled substream waiting for its Dual-NV12 companion or for direct frame emission.
#[derive(Debug)]
struct CompletedSubstream {
    /// Assembled bitstream bytes.
    bitstream: Bytes,
    /// Whether the substream was flagged as a keyframe.
    is_keyframe: bool,
    /// Whether the substream carried the intra-refresh flag.
    is_intra_refresh: bool,
    /// Host encode latency in microseconds from the first shard.
    host_encode_us: u32,
    /// Minimum transit estimate seen for this substream, in microseconds.
    network_transit_us: u32,
    /// Wire format tag from the first shard.
    format_tag: u16,
    /// Capture timestamp in microseconds.
    capture_pts_us: u64,
    /// Whether parity shards were needed to complete the substream.
    fec_recovered: bool,
}

/// Partial Dual-NV12 frame whose substreams complete independently and are emitted together once
/// both halves are present.
#[derive(Debug)]
struct PendingDualPair {
    /// Local monotonic time the first half was staged; drives the pairing timeout.
    created_at: Instant,
    /// Completed substream 0 (primary), if it has arrived.
    primary: Option<CompletedSubstream>,
    /// Completed substream 1 (auxiliary chroma), if it has arrived.
    aux: Option<CompletedSubstream>,
}

impl PendingDualPair {
    /// Total payload bytes staged in this pair across both substreams.
    fn staged_bytes(&self) -> usize {
        self.primary.as_ref().map_or(0, |s| s.bitstream.len())
            + self.aux.as_ref().map_or(0, |s| s.bitstream.len())
    }
}

/// Total payload bytes staged across all pending Dual-NV12 pairs of one track.
fn pending_dual_bytes(pending: &BTreeMap<u32, PendingDualPair>) -> usize {
    pending.values().map(PendingDualPair::staged_bytes).sum()
}

/// Returns `true` when `candidate` is strictly newer than `reference` under wrapping `u32` order.
#[inline]
fn is_newer_frame_id(candidate: u32, reference: u32) -> bool {
    candidate != reference && candidate.wrapping_sub(reference) < (u32::MAX / 2)
}

/// Per-track demuxing state: configuration, FEC assembler, in-flight tracking and frame ordering.
struct TrackPipelineState {
    /// Host-assigned track identifier.
    track_id: u16,
    /// Latest `VideoTrackConfig` received for the track, if any.
    config: Option<VideoTrackConfig>,
    /// Cauchy Reed-Solomon FEC frame assembler for this track (tracks up to 48 frames).
    assembler: FecFrameAssembler,
    /// Per `(substream_id, frame_id)` tracking for NACK and Reference Frame Invalidation.
    in_flight: BTreeMap<(u8, u32), SubstreamMeta>,
    /// Paired `frame_id` staging map for `ChromaFormat::Yuv444DualNv12` synchronized dual hardware decode.
    dual_pending: BTreeMap<u32, PendingDualPair>,
    /// Highest `frame_id` observed on any substream, used to detect skipped frames.
    highest_seen_frame_id: Option<u32>,
    /// Highest `frame_id` actually emitted downstream to prevent late out-of-order P-frames from
    /// rewinding decoder reference state.
    last_emitted_frame_id: Option<u32>,
    /// Highest contiguous/trusted delivered frame id, reported as `last_good_frame_id` in RFI feedback.
    last_good_frame_id: u32,
    /// Dedup marker for the last completely-unreceived frame gap RFI emitted, preventing storms
    /// while subsequent frames keep arriving before the host recovers.
    last_gap_rfi_damaged_frame_id: Option<u32>,
    /// Whether `last_good_frame_id` is meaningful (set after the first delivered frame).
    has_good_frame: bool,
    /// Actual format and dimensions of the most recently delivered preconfigured frame.
    delivered_format: Option<(VideoCodec, ChromaFormat, u32, u32)>,
}

impl TrackPipelineState {
    /// Creates empty pipeline state for `track_id` with no configuration and no good frame yet.
    fn new(track_id: u16) -> Self {
        Self {
            track_id,
            config: None,
            assembler: FecFrameAssembler::new(48),
            in_flight: BTreeMap::new(),
            dual_pending: BTreeMap::new(),
            highest_seen_frame_id: None,
            last_emitted_frame_id: None,
            last_good_frame_id: 0,
            last_gap_rfi_damaged_frame_id: None,
            has_good_frame: false,
            delivered_format: None,
        }
    }

    /// Returns `(width, height)` from the track configuration, or `1920x1080` when unconfigured.
    fn dimensions(&self) -> (u32, u32) {
        self.config
            .as_ref()
            .map(|c| (c.width, c.height))
            .unwrap_or((1920, 1080))
    }

    /// Resolves the frame codec and chroma format, preferring the per-frame `format_tag`.
    ///
    /// When both tag nibbles are in range the tag is decoded and `substream_id == 1` is forced to
    /// `ChromaFormat::Yuv444DualNv12`; otherwise the configured track format is used if present,
    /// and as a last resort the tag is decoded tolerantly with the same substream override.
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

    /// Returns true when the frame belongs to a Dual-NV12 pair (resolved chroma is Dual-NV12 or
    /// the shard is substream 1).
    fn is_dual_nv12(&self, format_tag: u16, substream_id: u8) -> bool {
        let (_, chroma) = self.resolve_codec_chroma(format_tag, substream_id);
        chroma == ChromaFormat::Yuv444DualNv12 || substream_id == 1
    }
}

/// Builds the substream-appropriate Selective NACK feedback.
///
/// Substream 0 uses `VideoFeedback::SelectiveNack`; any other substream uses
/// `VideoFeedback::SelectiveNackSubstream`.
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
///
/// Simultaneously manages up to [`MAX_VIDEO_TRACKS`] physical/virtual display tracks and Seamless
/// RemoteApp window tracks. Tracks are independent: each has its own FEC assembler, dual-substream
/// pairing state and frame ordering. Frames may complete out of order across or within tracks;
/// consumers should order by `frame_id` where it matters.
pub struct MultiTrackVideoDemuxer {
    /// Registered tracks keyed by `track_id`.
    tracks: BTreeMap<u16, TrackPipelineState>,
    /// Removed IDs whose late shards are rejected until explicit reconfiguration. The `u16` key
    /// space bounds this set to 65,536 entries regardless of how long the demuxer lives.
    tombstoned_tracks: BTreeSet<u16>,
    /// Elapsed time before an incomplete substream triggers a Selective NACK.
    nack_timeout: Duration,
    /// Elapsed time before an incomplete substream is abandoned with an RFI.
    rfi_timeout: Duration,
    /// Maximum time to wait for both halves of a Dual-NV12 frame.
    dual_pair_timeout: Duration,
    /// Cumulative count of emitted frames.
    frames_delivered: u64,
    /// Cumulative count of emitted frames that needed FEC recovery.
    fec_recovered_frames: u64,
    /// Cumulative count of Selective NACK packets emitted.
    nacks_sent: u64,
    /// Cumulative count of InvalidateReferenceFrame packets emitted.
    rfi_sent: u64,
    /// Codec of the last emitted frame, if any.
    last_codec: Option<VideoCodec>,
    /// Chroma format of the last emitted frame, if any.
    last_chroma: Option<ChromaFormat>,
    /// Host encode latency of the last emitted frame, in microseconds.
    last_host_encode_us: u32,
    /// Network transit estimate of the last emitted frame, in microseconds.
    last_network_transit_us: u32,
    /// Timestamped byte counts of the last second, used for fps and bitrate telemetry.
    recent_frames: VecDeque<(Instant, usize)>,
}

impl Default for MultiTrackVideoDemuxer {
    fn default() -> Self {
        Self::new()
    }
}

impl MultiTrackVideoDemuxer {
    /// Creates an empty demuxer with default timeouts: 12 ms to NACK, 45 ms to abandon with an
    /// RFI, and 250 ms to pair a Dual-NV12 frame.
    pub fn new() -> Self {
        Self {
            tracks: BTreeMap::new(),
            tombstoned_tracks: BTreeSet::new(),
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

    /// Creates an empty demuxer with custom NACK and RFI timeouts.
    ///
    /// The Dual-NV12 pairing timeout keeps the default 250 ms from [`Self::new`].
    pub fn with_timeouts(nack_timeout: Duration, rfi_timeout: Duration) -> Self {
        Self {
            nack_timeout,
            rfi_timeout,
            ..Self::new()
        }
    }

    /// Registers or updates a track configuration and reports its decoder-generation effect.
    ///
    /// Exact duplicates are idempotent. If media arrived before its first reliable configuration,
    /// matching actual codec/chroma/dimensions adopt the existing decoder without discarding its
    /// reference frames. Any configured identity change, or an incompatible preconfigured track,
    /// returns [`TrackConfigurationUpdate::Restarted`] so the caller can bind teardown to a fresh
    /// keyframe request. Existing reassembly state is retained in every case.
    pub fn configure_track(&mut self, config: VideoTrackConfig) -> TrackConfigurationUpdate {
        if !self.tracks.contains_key(&config.track_id) && self.tracks.len() >= MAX_VIDEO_TRACKS {
            return TrackConfigurationUpdate::Unchanged;
        }
        // Reliable control ordering makes this explicit configuration the only operation that
        // revives a removed ID. An ignored over-capacity configuration returns before this point.
        self.tombstoned_tracks.remove(&config.track_id);
        let state = self
            .tracks
            .entry(config.track_id)
            .or_insert_with(|| TrackPipelineState::new(config.track_id));
        let update = match state.config.as_ref() {
            Some(current) if current == &config => TrackConfigurationUpdate::Unchanged,
            Some(_) => TrackConfigurationUpdate::Restarted,
            None => match state.delivered_format {
                Some((codec, chroma, width, height))
                    if codec == config.codec
                        && chroma == config.chroma
                        && width == config.width
                        && height == config.height =>
                {
                    TrackConfigurationUpdate::Unchanged
                }
                Some(_) => TrackConfigurationUpdate::Restarted,
                None => TrackConfigurationUpdate::Started,
            },
        };
        if update == TrackConfigurationUpdate::Restarted {
            state.last_emitted_frame_id = None;
            state.last_good_frame_id = 0;
            state.has_good_frame = false;
            state.highest_seen_frame_id = None;
            state.last_gap_rfi_damaged_frame_id = None;
        }
        state.config = Some(config);
        update
    }

    /// Removes a track, drops its reassembly state, and rejects late shards until reconfiguration.
    ///
    /// No feedback is generated for dropped frames. Tombstoning an unknown ID also prevents
    /// unsolicited shards from creating unconfigured state before an explicit configuration.
    pub fn remove_track(&mut self, track_id: u16) {
        self.tracks.remove(&track_id);
        self.tombstoned_tracks.insert(track_id);
    }

    /// Returns the `track_id` values of all registered tracks, in ascending order.
    pub fn active_track_ids(&self) -> Vec<u16> {
        self.tracks.keys().copied().collect()
    }

    /// Returns a clone of the track configuration, if the track exists and was configured.
    pub fn track_config(&self, track_id: u16) -> Option<VideoTrackConfig> {
        self.tracks.get(&track_id).and_then(|t| t.config.clone())
    }

    /// Processes a decrypted `VideoShardHeader` and shard payload and returns completed frames
    /// and immediate feedback.
    ///
    /// `wire_timestamp_us` is the Host send timestamp and `now_us` the local receive timestamp,
    /// both wrapping 32-bit microsecond counters; their wrapping difference estimates
    /// `network_transit_us`. Internal timeouts start from the first shard of a substream.
    /// A shard may complete a substream without emitting a frame yet (Dual-NV12 waits for the
    /// companion substream), or emit a single-stream, dirty-tile or paired Dual-NV12 frame.
    ///
    /// When a newer `frame_id` arrives, earlier incomplete substreams on the same track can
    /// produce an immediate RFI (gap of 3 or more frames, once per substream) or a Selective NACK
    /// (gap below 3, once per substream). A newer first shard that is more than 2 frames ahead of
    /// `last_good_frame_id`, is not a keyframe, and has no tracked substream for the next
    /// expected frame also emits an immediate RFI for that skipped frame.
    ///
    /// # Errors
    ///
    /// Shards for tombstoned IDs return an empty output without creating track state. Otherwise,
    /// returns `NetError::Protocol` when a shard targets a new `track_id` while
    /// [`MAX_VIDEO_TRACKS`] tracks are already registered, and propagates errors from the FEC
    /// assembler (malformed shard layout or failed erasure recovery).
    pub fn push_shard(
        &mut self,
        wire_timestamp_us: u32,
        now_us: u32,
        header: VideoShardHeader,
        payload: Bytes,
    ) -> Result<VideoPipelineOutput, NetError> {
        if self.tombstoned_tracks.contains(&header.track_id) {
            return Ok(VideoPipelineOutput::default());
        }
        if !self.tracks.contains_key(&header.track_id) && self.tracks.len() >= MAX_VIDEO_TRACKS {
            return Err(NetError::Protocol(format!(
                "maximum concurrent video tracks ({MAX_VIDEO_TRACKS}) exceeded; rejecting track {}",
                header.track_id
            )));
        }

        let now = Instant::now();
        // Both timestamps are wrapping 32-bit microsecond counters; wrapping_sub tolerates
        // rollover.
        let network_transit_us = now_us.wrapping_sub(wire_timestamp_us);
        let payload_len = payload.len();
        let mut out = VideoPipelineOutput::default();

        let track = self
            .tracks
            .entry(header.track_id)
            .or_insert_with(|| TrackPipelineState::new(header.track_id));

        // Completed substreams keep only dedup state. Ignore late duplicate shards so they cannot
        // re-enter the FEC assembler, emit a frame twice, or generate extra gap feedback.
        if track
            .in_flight
            .get(&(header.substream_id, header.frame_id))
            .is_some_and(|meta| meta.completed)
            || track
                .assembler
                .is_completed(header.track_id, header.substream_id, header.frame_id)
        {
            return Ok(out);
        }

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
                    if !has_primary_inflight
                        && track.last_gap_rfi_damaged_frame_id != Some(suspected_damaged)
                    {
                        track.last_gap_rfi_damaged_frame_id = Some(suspected_damaged);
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
                // Counted as FEC-recovered only when parity arrived and at least one data shard was
                // missing.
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
                    format_tag: completed_sub.format_tag,
                    aux_format_tag: None,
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
                let pair_ready = pair.primary.is_some() && pair.aux.is_some();

                if pair_ready {
                    let finished = track.dual_pending.remove(&header.frame_id).expect("exists");
                    let p = finished.primary.expect("primary");
                    let a = finished.aux.expect("aux");
                    Some(AssembledVideoFrame {
                        track_id: header.track_id,
                        frame_id: header.frame_id,
                        codec,
                        chroma: ChromaFormat::Yuv444DualNv12,
                        format_tag: p.format_tag,
                        aux_format_tag: Some(a.format_tag),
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
                    // Bound staged pairs and bytes while the companion substream is missing:
                    // drop the oldest pairs first (never the pair that just received a half) and
                    // report each dropped frame as damaged so the Host can refresh references.
                    while track.dual_pending.len() > MAX_PENDING_DUAL_FRAMES
                        || (track.dual_pending.len() > 1
                            && pending_dual_bytes(&track.dual_pending) > MAX_PENDING_DUAL_BYTES)
                    {
                        let victim = track
                            .dual_pending
                            .iter()
                            .filter(|&(fid, _)| *fid != header.frame_id)
                            .min_by_key(|&(fid, pair)| (pair.created_at, *fid))
                            .map(|(fid, _)| *fid);
                        let Some(victim) = victim else {
                            break;
                        };
                        track.dual_pending.remove(&victim);
                        // Completed halves of a dropped pair no longer need tracking metadata;
                        // the assembler keeps only its small dedup marker.
                        track
                            .in_flight
                            .retain(|&(_, fid), meta| fid != victim || !meta.completed);
                        out.feedback.push(VideoFeedback::InvalidateReferenceFrame {
                            track_id: track.track_id,
                            damaged_frame_id: victim,
                            last_good_frame_id: track.last_good_frame_id,
                        });
                        self.rfi_sent += 1;
                    }
                    None
                }
            } else {
                // Single-stream Native 4:4:4 / Lossless or YUV 4:2:0 (`substream_id == 0`)
                Some(AssembledVideoFrame {
                    track_id: header.track_id,
                    frame_id: header.frame_id,
                    codec,
                    chroma,
                    format_tag: completed_sub.format_tag,
                    aux_format_tag: None,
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
                // Drop late out-of-order predicted frames (for example delayed NACK arrivals) that
                // are not newer than the frame already emitted downstream, so decoder DPB state
                // never rewinds. Keyframes always establish a fresh restart point.
                let is_stale_non_keyframe = !frame.is_keyframe
                    && track
                        .last_emitted_frame_id
                        .is_some_and(|last| !is_newer_frame_id(frame.frame_id, last));
                if is_stale_non_keyframe {
                    let keep_after = track
                        .last_emitted_frame_id
                        .unwrap_or(frame.frame_id)
                        .saturating_sub(16);
                    track.in_flight.retain(|&(_, fid), _| fid >= keep_after);
                    track.dual_pending.retain(|&fid, _| fid >= keep_after);
                } else {
                    track.delivered_format =
                        Some((frame.codec, frame.chroma, frame.width, frame.height));
                    track.last_emitted_frame_id = Some(frame.frame_id);

                    // Advance `last_good_frame_id` only on the first frame, on a keyframe, or when
                    // this frame is strictly contiguous with no earlier incomplete primary substream.
                    let has_earlier_incomplete_primary = track.has_good_frame
                        && track.in_flight.iter().any(|(&(sub, fid), meta)| {
                            sub == 0
                                && !meta.completed
                                && is_newer_frame_id(frame.frame_id, fid)
                                && is_newer_frame_id(fid, track.last_good_frame_id)
                        });
                    let is_contiguous_next = track.has_good_frame
                        && frame.frame_id == track.last_good_frame_id.wrapping_add(1);
                    if !track.has_good_frame
                        || frame.is_keyframe
                        || (is_contiguous_next && !has_earlier_incomplete_primary)
                    {
                        track.last_good_frame_id = frame.frame_id;
                        track.has_good_frame = true;
                        if track
                            .last_gap_rfi_damaged_frame_id
                            .is_some_and(|damaged| !is_newer_frame_id(damaged, frame.frame_id))
                        {
                            track.last_gap_rfi_damaged_frame_id = None;
                        }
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
                    // Charge at least the triggering shard payload so tiny frames never record zero
                    // bytes.
                    self.record_recent_frame(now, frame_bytes.max(payload_len));

                    out.frames.push(frame);
                }
            }
        }

        Ok(out)
    }

    /// Advances timeout-driven feedback and returns the packets to send to the Host.
    ///
    /// Call periodically (for example every 5-10 ms) with a monotonic `now`. For each track:
    /// - incomplete substreams waiting at least the RFI timeout emit one
    ///   `InvalidateReferenceFrame` and are removed from in-flight tracking;
    /// - incomplete substreams waiting at least the NACK timeout emit one substream-appropriate
    ///   Selective NACK with the missing data shard indices and stay tracked until completion or
    ///   RFI expiry;
    /// - Dual-NV12 pairs whose companion has not completed within the pairing timeout are dropped
    ///   and emit one `InvalidateReferenceFrame`.
    pub fn poll_timeouts(&mut self, now: Instant) -> Vec<VideoFeedback> {
        let mut feedback = Vec::new();

        for track in self.tracks.values_mut() {
            let mut expired_keys = Vec::new();
            for (&(sub, fid), meta) in &mut track.in_flight {
                if meta.completed {
                    continue;
                }
                let elapsed = now.saturating_duration_since(meta.first_seen);
                if elapsed >= self.rfi_timeout {
                    // Expire incomplete tracking regardless of whether an RFI was already sent
                    // early (for example through gap detection), so metadata stays bounded.
                    if !meta.rfi_sent {
                        meta.rfi_sent = true;
                        feedback.push(VideoFeedback::InvalidateReferenceFrame {
                            track_id: track.track_id,
                            damaged_frame_id: fid,
                            last_good_frame_id: track.last_good_frame_id,
                        });
                        self.rfi_sent += 1;
                    }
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
                // Drop completed-half tracking metadata; the assembler keeps only its dedup marker.
                track
                    .in_flight
                    .retain(|&(_, frame_id), meta| frame_id != fid || !meta.completed);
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

    /// Records a delivered frame for the one-second fps/bitrate window and prunes entries older
    /// than one second.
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

    /// Returns a statistics snapshot using `Instant::now()` as the window end.
    ///
    /// The cumulative counters are returned as-is; `fps` and `bitrate_mbps` cover only the
    /// recorded frames from the last second.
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

#[cfg(test)]
impl MultiTrackVideoDemuxer {
    /// Total per-substream tracking entries across all registered tracks (test-only).
    pub(crate) fn tracked_substream_entries(&self) -> usize {
        self.tracks
            .values()
            .map(|track| track.in_flight.len())
            .sum()
    }

    /// Total staged Dual-NV12 pairs across all registered tracks (test-only).
    pub(crate) fn pending_dual_pairs(&self) -> usize {
        self.tracks
            .values()
            .map(|track| track.dual_pending.len())
            .sum()
    }

    /// Total payload bytes staged in Dual-NV12 pairs across all registered tracks (test-only).
    pub(crate) fn pending_dual_staged_bytes(&self) -> usize {
        self.tracks
            .values()
            .map(|track| pending_dual_bytes(&track.dual_pending))
            .sum()
    }

    /// Per-track assembler counters `(tracked_frames, in_flight_frames, buffered_bytes)`, or
    /// `None` when the track is not registered (test-only).
    pub(crate) fn assembler_memory_stats(&self, track_id: u16) -> Option<(usize, usize, usize)> {
        self.tracks.get(&track_id).map(|track| {
            (
                track.assembler.tracked_frame_count(),
                track.assembler.in_flight_frame_count(),
                track.assembler.buffered_shard_bytes(),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prismadesk_net::FecVideoPacketizer;
    use prismadesk_proto::{ColorBitDepth, EncodeQualityMode};

    fn native_config(track_id: u16) -> VideoTrackConfig {
        VideoTrackConfig {
            track_id,
            target_id: u64::from(track_id),
            codec: VideoCodec::Hevc,
            chroma: ChromaFormat::Yuv444Native,
            bit_depth: ColorBitDepth::Bit8Sdr,
            quality_mode: EncodeQualityMode::VisualLossless444,
            width: 1920,
            height: 1080,
            target_fps: 60,
            max_bitrate_kbps: 20_000,
            intra_refresh: false,
        }
    }

    fn push_frame(
        demuxer: &mut MultiTrackVideoDemuxer,
        packetizer: &FecVideoPacketizer,
        track_id: u16,
        frame_id: u32,
        payload: &[u8],
    ) -> Vec<AssembledVideoFrame> {
        let shards = packetizer
            .packetize_frame(
                track_id,
                0,
                frame_id,
                true,
                false,
                700,
                encode_format_tag(VideoCodec::Hevc, ChromaFormat::Yuv444Native),
                payload,
            )
            .expect("packetize native frame");
        let mut frames = Vec::new();
        for shard in shards {
            let out = demuxer
                .push_shard(1000, 1800, shard.header, shard.payload)
                .expect("push native shard");
            frames.extend(out.frames);
        }
        frames
    }

    #[test]
    fn repeated_track_configuration_is_idempotent_until_identity_changes() {
        let mut demuxer = MultiTrackVideoDemuxer::new();
        let initial = native_config(7);
        assert_eq!(
            demuxer.configure_track(initial.clone()),
            TrackConfigurationUpdate::Started
        );
        assert_eq!(
            demuxer.configure_track(initial.clone()),
            TrackConfigurationUpdate::Unchanged
        );
        let changed = VideoTrackConfig {
            target_id: 70,
            ..initial
        };
        assert_eq!(
            demuxer.configure_track(changed.clone()),
            TrackConfigurationUpdate::Restarted
        );
        assert_eq!(
            demuxer.configure_track(changed),
            TrackConfigurationUpdate::Unchanged
        );
    }

    #[test]
    fn first_configuration_adopts_only_a_compatible_preconfigured_track() {
        let packetizer = FecVideoPacketizer::new(0);
        let mut compatible = MultiTrackVideoDemuxer::new();
        assert_eq!(
            push_frame(&mut compatible, &packetizer, 7, 1, &[0x11; 128]).len(),
            1
        );
        assert_eq!(
            compatible.configure_track(native_config(7)),
            TrackConfigurationUpdate::Unchanged,
            "matching media keeps the decoder that already received the keyframe"
        );
        assert_eq!(compatible.track_config(7), Some(native_config(7)));

        let mut incompatible = MultiTrackVideoDemuxer::new();
        assert_eq!(
            push_frame(&mut incompatible, &packetizer, 7, 1, &[0x11; 128]).len(),
            1
        );
        assert_eq!(
            incompatible.configure_track(VideoTrackConfig {
                width: 1280,
                height: 720,
                ..native_config(7)
            }),
            TrackConfigurationUpdate::Restarted
        );
    }

    #[test]
    fn removed_track_rejects_late_shards_until_explicit_reconfigure() {
        let mut demuxer = MultiTrackVideoDemuxer::new();
        let packetizer = FecVideoPacketizer::new(0);
        demuxer.configure_track(native_config(7));
        demuxer.configure_track(native_config(8));
        assert_eq!(
            push_frame(&mut demuxer, &packetizer, 7, 1, &[0x11; 128]).len(),
            1
        );
        assert_eq!(
            push_frame(&mut demuxer, &packetizer, 8, 1, &[0x22; 128]).len(),
            1
        );

        // Leave frame 2 incomplete, then model its already-transmitted shards arriving after Remove.
        let old_shards = packetizer
            .packetize_frame(
                7,
                0,
                2,
                true,
                false,
                700,
                encode_format_tag(VideoCodec::Hevc, ChromaFormat::Yuv444Native),
                &[0x55; 4000],
            )
            .expect("packetize old multi-shard frame");
        assert!(old_shards.len() > 1);
        let first = demuxer
            .push_shard(
                1000,
                1800,
                old_shards[0].header,
                old_shards[0].payload.clone(),
            )
            .expect("push first old shard");
        assert!(first.frames.is_empty());
        demuxer.remove_track(7);

        for shard in &old_shards {
            let late = demuxer
                .push_shard(1000, 1800, shard.header, shard.payload.clone())
                .expect("late tombstoned shard is ignored");
            assert!(late.frames.is_empty());
            assert!(late.feedback.is_empty());
        }
        assert!(!demuxer.active_track_ids().contains(&7));
        assert!(demuxer.track_config(7).is_none());
        assert!(demuxer.assembler_memory_stats(7).is_none());
        assert!(demuxer.tombstoned_tracks.contains(&7));
        assert_eq!(demuxer.telemetry_snapshot().frames_delivered, 2);

        // The never-removed configured track continues normal delivery while track 7 is fenced.
        assert_eq!(
            push_frame(&mut demuxer, &packetizer, 8, 2, &[0x88; 128]).len(),
            1
        );

        demuxer.configure_track(VideoTrackConfig {
            target_id: 70,
            width: 1280,
            height: 720,
            ..native_config(7)
        });
        assert!(!demuxer.tombstoned_tracks.contains(&7));
        let recovered = push_frame(&mut demuxer, &packetizer, 7, 3, &[0x99; 128]);
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].track_id, 7);
        assert_eq!(recovered[0].frame_id, 3);
        assert_eq!(recovered[0].width, 1280);
        assert_eq!(recovered[0].primary_bitstream.as_ref(), &[0x99; 128]);
        assert_eq!(demuxer.telemetry_snapshot().frames_delivered, 4);
    }

    #[test]
    fn never_removed_unconfigured_track_still_accepts_shards() {
        let mut demuxer = MultiTrackVideoDemuxer::new();
        let packetizer = FecVideoPacketizer::new(0);
        let frames = push_frame(&mut demuxer, &packetizer, 9, 1, &[0x33; 128]);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].track_id, 9);
        assert!(demuxer.active_track_ids().contains(&9));
        assert!(demuxer.track_config(9).is_none());
        assert!(!demuxer.tombstoned_tracks.contains(&9));
    }

    #[test]
    fn completely_missing_frame_gap_emits_rfi_only_once() {
        let mut demuxer = MultiTrackVideoDemuxer::new();
        let packetizer = FecVideoPacketizer::new(0);
        demuxer.configure_track(native_config(1));
        assert_eq!(push_frame(&mut demuxer, &packetizer, 1, 10, &[0x11; 64]).len(), 1);

        let mut gap_rfis = 0usize;
        for fid in [13u32, 14, 15, 16] {
            let shards = packetizer
                .packetize_frame(
                    1,
                    0,
                    fid,
                    false,
                    false,
                    500,
                    encode_format_tag(VideoCodec::Hevc, ChromaFormat::Yuv444Native),
                    &[0x22; 64],
                )
                .unwrap();
            let out = demuxer
                .push_shard(1000, 1500, shards[0].header, shards[0].payload.clone())
                .unwrap();
            for fb in out.feedback {
                if matches!(
                    fb,
                    VideoFeedback::InvalidateReferenceFrame {
                        damaged_frame_id: 11,
                        ..
                    }
                ) {
                    gap_rfis += 1;
                }
            }
        }
        assert_eq!(gap_rfis, 1, "missing frame 11 must not spam duplicate RFIs");
    }

    #[test]
    fn late_non_keyframe_is_dropped_and_gap_keeps_last_good_frame_id() {
        let mut demuxer = MultiTrackVideoDemuxer::with_timeouts(
            Duration::from_millis(12),
            Duration::from_millis(45),
        );
        let packetizer = FecVideoPacketizer::new(0);
        let tag = encode_format_tag(VideoCodec::Hevc, ChromaFormat::Yuv444Native);
        demuxer.configure_track(native_config(1));

        // Frame 10 (keyframe) establishes last_good_frame_id = 10.
        assert_eq!(push_frame(&mut demuxer, &packetizer, 1, 10, &[0x11; 64]).len(), 1);

        // Frame 11 arrives only partially (missing remaining shards).
        let f11 = packetizer
            .packetize_frame(1, 0, 11, false, false, 500, tag, &[0x22; 4000])
            .unwrap();
        assert!(f11.len() > 1);
        let out11 = demuxer
            .push_shard(1000, 1500, f11[0].header, f11[0].payload.clone())
            .unwrap();
        assert!(out11.frames.is_empty());

        // Frame 12 (non-keyframe) arrives complete ahead of frame 11. It is delivered, but
        // last_good_frame_id must stay anchored at 10 because frame 11 is still missing.
        let f12 = packetizer
            .packetize_frame(1, 0, 12, false, false, 500, tag, &[0x33; 64])
            .unwrap();
        let out12 = demuxer
            .push_shard(1000, 1500, f12[0].header, f12[0].payload.clone())
            .unwrap();
        assert_eq!(out12.frames.len(), 1);
        assert_eq!(out12.frames[0].frame_id, 12);

        // Late completion of frame 11 must be dropped instead of rewinding the decoder.
        let mut late_emitted = Vec::new();
        for shard in &f11[1..] {
            let out = demuxer
                .push_shard(1000, 1500, shard.header, shard.payload.clone())
                .unwrap();
            late_emitted.extend(out.frames);
        }
        assert!(
            late_emitted.is_empty(),
            "late out-of-order P-frame 11 must not be emitted after frame 12"
        );

        // Missing frame 13 partially, then timing out must report last_good_frame_id == 10.
        let f13 = packetizer
            .packetize_frame(1, 0, 13, false, false, 500, tag, &[0x44; 4000])
            .unwrap();
        let _ = demuxer
            .push_shard(1000, 1500, f13[0].header, f13[0].payload.clone())
            .unwrap();
        let fbs = demuxer.poll_timeouts(Instant::now() + Duration::from_millis(100));
        assert!(fbs.iter().any(|fb| matches!(
            fb,
            VideoFeedback::InvalidateReferenceFrame {
                track_id: 1,
                damaged_frame_id: 13,
                last_good_frame_id: 10,
            }
        )));

        // Restarting the track resets frame-id ordering so a new keyframe/P-frame at id 1 works.
        assert_eq!(
            demuxer.configure_track(VideoTrackConfig {
                width: 1280,
                height: 720,
                ..native_config(1)
            }),
            TrackConfigurationUpdate::Restarted
        );
        let restarted_kf = push_frame(&mut demuxer, &packetizer, 1, 1, &[0x55; 64]);
        assert_eq!(restarted_kf.len(), 1);
        assert_eq!(restarted_kf[0].frame_id, 1);
    }
}
