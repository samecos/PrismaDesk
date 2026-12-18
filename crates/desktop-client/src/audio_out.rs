//! Low-latency Windows WASAPI Shared-Mode audio renderer, Virtual Headless Audio Sink fallback,
//! and shared `AvSyncClock` with ±2% adaptive linear-interpolation drift resampling.
//!
//! Keeps remote audio locked within `< 15ms` of 160Hz+ video presentation without audible pitch
//! shifts, hard-dropping stale queued audio if lag exceeds `90ms` or backlog exceeds `140ms`, and
//! applying a smooth zero-cross fade on underruns. A video reference that stops changing expires
//! after `300ms`, letting audio free-run. Recovery with a full backlog is bounded but lossy: older
//! audio is first dropped to a `20ms` target, then playback continues without repeated mass drops.
//!
//! `AudioPlayer` owns a background thread (`prisma-audio-out`) that renders stereo `[f32; 2]`
//! frames from a bounded queue filled by `AudioPlayer::push_packet`. On Windows it first tries
//! WASAPI shared mode in the default endpoint's mix format and falls back to a wall-clock-paced
//! virtual sink when no render endpoint is available; non-Windows builds always use the virtual
//! sink.
//!
//! A/V synchronisation is driven by the shared `AvSyncClock`: the video path records the host
//! `capture_pts_us` of the presented frame, the audio thread records the capture timestamp of the
//! sample currently audible after subtracting unplayed endpoint padding, and
//! `AvSyncClock::av_skew_ms` feeds the drift resampler for gradual correction. The module is
//! compiled unconditionally, while the `wasapi_out` submodule exists only under `#[cfg(windows)]`.

#![allow(dead_code)]

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use prismadesk_proto::{AudioCodec, AudioPacket};
#[cfg(windows)]
use tracing::{info, warn};

/// Maximum adaptive resampling speed adjustment (`±2%`: `[0.98, 1.02]`), imperceptible in pitch (~34 cents max).
pub const MAX_DRIFT_RATIO_DELTA: f32 = 0.02;
/// Skew threshold above which full adaptive drift resampling engages.
pub const SKEW_CORRECTION_THRESHOLD_MS: f32 = 10.0;
/// Fine deadband inside which resampling locks to exact `1.0000`.
const SKEW_DEADBAND_MS: f32 = 1.5;
/// Excessive audio lag threshold (`-90ms`) triggering an immediate stale-buffer drop.
pub const HARD_DROP_LAG_MS: f32 = 90.0;
/// A video reference older than this stops driving audio correction until its PTS changes.
const VIDEO_REFERENCE_STALE_US: u64 = 300_000;
/// Small tolerance for capture-clock jitter when rejecting out-of-order audio packets.
const AUDIO_REORDER_TOLERANCE_US: u64 = 1_000;

/// Thread-safe shared presentation clock correlating `AudioPacket.capture_pts_us` and
/// `VideoFrame.capture_pts_us` across decoder, satellite SwapChains, and WASAPI audio threads.
///
/// Video and audio timestamps are stored independently behind `Release`/`Acquire` atomics with a
/// companion "has sample" flag, so readers never observe a timestamp without its matching
/// validity bit. Per-track video timestamps are kept under a mutex and the primary track is
/// mirrored into `video_pts_us`.
pub struct AvSyncClock {
    /// Host `capture_pts_us` of the latest primary video frame, in microseconds.
    video_pts_us: AtomicU64,
    /// Process-local monotonic origin used to age the video reference without wall-clock jumps.
    monotonic_origin: Instant,
    /// `monotonic_timestamp_us()` at the latest primary-video PTS change; zero means no sample.
    video_last_progress_us: AtomicU64,
    /// Whether at least one primary video timestamp has been recorded.
    has_video: AtomicBool,
    /// Track currently driving the A/V reference clock; `u16::MAX` until one is selected.
    primary_track: AtomicU16,
    /// Latest recorded video timestamp per `track_id`.
    per_track_video_pts: Mutex<HashMap<u16, u64>>,
    /// Effective audio playout timestamp in host capture microseconds.
    audio_pts_us: AtomicU64,
    /// Whether at least one audio playout timestamp has been recorded.
    has_audio: AtomicBool,
    /// Cumulative underrun events reported by the audio renderer.
    underruns: AtomicU64,
    /// Cumulative hard-dropped audio events (renderer lag drops and queue overflow drops).
    hard_drops: AtomicU64,
    /// Render blocks that skipped an audio-ahead wait because the video reference was stale.
    stale_video_wait_skips: AtomicU64,
}

impl Default for AvSyncClock {
    fn default() -> Self {
        Self {
            video_pts_us: AtomicU64::new(0),
            monotonic_origin: Instant::now(),
            video_last_progress_us: AtomicU64::new(0),
            has_video: AtomicBool::new(false),
            primary_track: AtomicU16::new(u16::MAX),
            per_track_video_pts: Mutex::new(HashMap::new()),
            audio_pts_us: AtomicU64::new(0),
            has_audio: AtomicBool::new(false),
            underruns: AtomicU64::new(0),
            hard_drops: AtomicU64::new(0),
            stale_video_wait_skips: AtomicU64::new(0),
        }
    }
}

impl AvSyncClock {
    /// Creates a new shared clock wrapped in an `Arc`.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Returns a non-zero timestamp from this clock's process-local monotonic origin.
    fn monotonic_timestamp_us(&self) -> u64 {
        (self.monotonic_origin.elapsed().as_micros() as u64).saturating_add(1)
    }

    /// Records the latest rendered primary video frame's host `capture_pts_us`.
    ///
    /// Repeating an identical PTS does not refresh the reference: a static picture must age out
    /// even if a presentation loop reports the same frame again.
    pub fn record_video_pts(&self, capture_pts_us: u64) {
        let had_video = self.has_video.load(Ordering::Acquire);
        let previous_pts_us = self.video_pts_us.load(Ordering::Acquire);
        if !had_video || previous_pts_us != capture_pts_us {
            self.video_last_progress_us
                .store(self.monotonic_timestamp_us(), Ordering::Release);
        }
        self.video_pts_us.store(capture_pts_us, Ordering::Release);
        self.has_video.store(true, Ordering::Release);
    }

    /// Records a rendered video frame's `capture_pts_us` for `track_id`, updating the primary A/V
    /// reference clock if `track_id` is the active/primary track.
    ///
    /// The first track to report becomes the primary track; later tracks update only their entry
    /// in the per-track timestamp table unless they are already primary.
    pub fn record_track_video_pts(&self, track_id: u16, capture_pts_us: u64) {
        self.per_track_video_pts
            .lock()
            .insert(track_id, capture_pts_us);
        let current_primary = self.primary_track.load(Ordering::Relaxed);
        if current_primary == u16::MAX {
            let _ = self.primary_track.compare_exchange(
                u16::MAX,
                track_id,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
        }
        if self.primary_track.load(Ordering::Relaxed) == track_id {
            self.record_video_pts(capture_pts_us);
        }
    }

    /// Selects the track whose video timestamps drive the A/V reference clock.
    ///
    /// If the track has already reported a timestamp, it is promoted to the active video clock
    /// immediately.
    pub fn set_primary_track(&self, track_id: u16) {
        self.primary_track.store(track_id, Ordering::Relaxed);
        if let Some(&pts) = self.per_track_video_pts.lock().get(&track_id) {
            self.record_video_pts(pts);
        } else {
            self.has_video.store(false, Ordering::Release);
            self.video_pts_us.store(0, Ordering::Release);
        }
    }

    /// Drops timestamps for tracks no longer present and promotes a remaining track when needed.
    ///
    /// The lowest remaining track id becomes the reference if the current primary was removed.
    /// If no track remains, video validity is cleared until a new frame arrives.
    pub fn retain_video_tracks(&self, active_track_ids: &[u16]) {
        self.retain_video_tracks_with_preference(active_track_ids, None);
    }

    /// Drops removed tracks while keeping the caller's current primary track as the A/V reference.
    ///
    /// An active `preferred_track_id` takes priority over the lowest-id fallback, even when it has
    /// not reported a frame yet. Only a removed or unspecified preference permits another track to
    /// become the reference.
    pub fn retain_video_tracks_with_preference(
        &self,
        active_track_ids: &[u16],
        preferred_track_id: Option<u16>,
    ) {
        let mut tracks = self.per_track_video_pts.lock();
        tracks.retain(|track_id, _| active_track_ids.contains(track_id));
        let primary = self.primary_track.load(Ordering::Relaxed);
        if let Some(preferred) = preferred_track_id.filter(|id| active_track_ids.contains(id)) {
            if primary != preferred {
                self.primary_track.store(preferred, Ordering::Relaxed);
                self.has_video.store(false, Ordering::Release);
                if let Some(&pts) = tracks.get(&preferred) {
                    self.record_video_pts(pts);
                } else {
                    self.video_pts_us.store(0, Ordering::Release);
                }
            }
            return;
        }
        if active_track_ids.contains(&primary) {
            return;
        }

        let replacement = tracks
            .iter()
            .min_by_key(|(track_id, _)| **track_id)
            .map(|(&track_id, &pts)| (track_id, pts));
        self.has_video.store(false, Ordering::Release);
        if let Some((track_id, pts)) = replacement {
            self.primary_track.store(track_id, Ordering::Relaxed);
            self.record_video_pts(pts);
        } else {
            self.primary_track.store(u16::MAX, Ordering::Relaxed);
            self.video_pts_us.store(0, Ordering::Release);
        }
    }

    /// Records the latest audio `capture_pts_us` written into the audio endpoint, adjusted by
    /// `unplayed_endpoint_us` (derived from `IAudioClient::GetCurrentPadding()`).
    ///
    /// The subtraction saturates at zero if `unplayed_endpoint_us` exceeds `written_end_pts_us`.
    /// The effective playout clock never moves backwards until it is explicitly cleared.
    pub fn record_audio_playout(&self, written_end_pts_us: u64, unplayed_endpoint_us: u64) {
        let effective = written_end_pts_us.saturating_sub(unplayed_endpoint_us);
        self.audio_pts_us.fetch_max(effective, Ordering::AcqRel);
        self.has_audio.store(true, Ordering::Release);
    }

    /// Returns the latest primary video timestamp in host capture microseconds, or `None` until a
    /// video frame has been recorded.
    pub fn video_pts_us(&self) -> Option<u64> {
        self.has_video
            .load(Ordering::Acquire)
            .then(|| self.video_pts_us.load(Ordering::Acquire))
    }

    /// Returns whether a recorded primary-video PTS has stopped changing for 300ms.
    fn video_reference_is_stale(&self) -> bool {
        if !self.has_video.load(Ordering::Acquire) {
            return false;
        }
        let last_progress_us = self.video_last_progress_us.load(Ordering::Acquire);
        last_progress_us == 0
            || self
                .monotonic_timestamp_us()
                .saturating_sub(last_progress_us)
                >= VIDEO_REFERENCE_STALE_US
    }

    /// Returns the latest effective audio playout timestamp in host capture microseconds, or
    /// `None` until audio has been rendered.
    pub fn audio_pts_us(&self) -> Option<u64> {
        self.has_audio
            .load(Ordering::Acquire)
            .then(|| self.audio_pts_us.load(Ordering::Acquire))
    }

    /// Returns the measured `(audio_pts_us - video_pts_us)` without applying reference expiry.
    fn measured_av_skew_ms(&self) -> f32 {
        if !self.has_video.load(Ordering::Acquire) || !self.has_audio.load(Ordering::Acquire) {
            return 0.0;
        }
        let a = self.audio_pts_us.load(Ordering::Acquire) as i64;
        let v = self.video_pts_us.load(Ordering::Acquire) as i64;
        (a.saturating_sub(v)) as f32 / 1000.0
    }

    /// Returns `(audio_pts_us - video_pts_us)` in milliseconds (`> 0` = audio ahead of video,
    /// `< 0` = audio lagging behind video). Returns `0.0` until both clocks have samples, and
    /// while the video reference is stale so audio free-runs instead of chasing a frozen PTS.
    pub fn av_skew_ms(&self) -> f32 {
        if self.video_reference_is_stale() {
            0.0
        } else {
            self.measured_av_skew_ms()
        }
    }

    /// Computes a smooth adaptive resampling ratio in `[0.98, 1.02]` (`±2%` linear interpolation
    /// step factor):
    /// - When `skew_ms > 0` (audio ahead of video): ratio `< 1.0` (down to `0.98`), stretching
    ///   audio slightly so video catches up.
    /// - When `skew_ms < 0` (audio behind video): ratio `> 1.0` (up to `1.02`), advancing audio
    ///   slightly faster so audio catches up.
    pub fn adaptive_resample_ratio(&self) -> f32 {
        let skew = self.av_skew_ms();
        let abs_skew = skew.abs();
        if abs_skew <= SKEW_DEADBAND_MS {
            return 1.0;
        }
        // Full ±2% engages at |skew| >= 10ms, tapering smoothly to 0% at |skew| == 1.5ms so
        // +35ms skew converges briskly below 10ms without oscillation or step artifacts.
        let norm = ((abs_skew - SKEW_DEADBAND_MS) / (SKEW_CORRECTION_THRESHOLD_MS - SKEW_DEADBAND_MS))
            .clamp(0.0, 1.0);
        let delta = norm * MAX_DRIFT_RATIO_DELTA;
        if skew > 0.0 {
            (1.0 - delta).clamp(0.98, 1.02)
        } else {
            (1.0 + delta).clamp(0.98, 1.02)
        }
    }

    /// Clears the last audio playout sample while preserving video and cumulative diagnostics.
    fn clear_audio_playout(&self) {
        self.has_audio.store(false, Ordering::Release);
        self.audio_pts_us.store(0, Ordering::Release);
    }

    /// Clears both validity flags, both timestamps, and the per-track timestamp table.
    ///
    /// The cumulative `underruns` and `hard_drops` counters and the selected primary track are
    /// left untouched.
    pub fn reset(&self) {
        self.has_video.store(false, Ordering::Release);
        self.has_audio.store(false, Ordering::Release);
        self.video_pts_us.store(0, Ordering::Release);
        self.video_last_progress_us.store(0, Ordering::Release);
        self.audio_pts_us.store(0, Ordering::Release);
        self.per_track_video_pts.lock().clear();
    }

    /// Returns the cumulative number of audio underruns observed since construction.
    pub fn underruns(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    /// Returns the cumulative number of hard-dropped audio events since construction.
    pub fn hard_drops(&self) -> u64 {
        self.hard_drops.load(Ordering::Relaxed)
    }

    /// Returns the cumulative number of stale-reference audio-ahead waits skipped.
    pub fn stale_video_wait_skips(&self) -> u64 {
        self.stale_video_wait_skips.load(Ordering::Relaxed)
    }

    /// Increments the cumulative underrun counter.
    fn inc_underrun(&self) {
        self.underruns.fetch_add(1, Ordering::Relaxed);
    }

    /// Increments the cumulative hard-drop counter.
    fn inc_hard_drop(&self) {
        self.hard_drops.fetch_add(1, Ordering::Relaxed);
    }

    /// Increments the count of audio-ahead waits suppressed by video-reference expiry.
    fn inc_stale_video_wait_skip(&self) {
        self.stale_video_wait_skips.fetch_add(1, Ordering::Relaxed);
    }
}

/// Live audio renderer telemetry for HUD & diagnostics.
#[derive(Debug, Clone)]
pub struct AudioTelemetry {
    /// Human-readable label of the active backend (for example `WASAPI Shared (...)`).
    pub backend: String,
    /// Whether playback is running on the Virtual Headless Audio Sink instead of a real endpoint.
    pub is_headless_fallback: bool,
    /// Sample rate of the active output endpoint in Hz.
    pub endpoint_sample_rate_hz: u32,
    /// Channel count of the active output endpoint.
    pub endpoint_channels: u16,
    /// Current A/V skew in milliseconds (`> 0` = audio ahead of video).
    pub av_skew_ms: f32,
    /// Current adaptive resampling ratio in `[0.98, 1.02]`.
    pub resample_ratio: f32,
    /// Approximate RMS amplitude of the most recently rendered block.
    pub rms_level: f32,
    /// Duration of audio buffered in the shared queue plus the current chunk, in milliseconds.
    pub queued_ms: f32,
    /// Number of audio packets accepted by `push_packet`.
    pub packets_received: u64,
    /// Packets rejected by the non-zero capture-generation fence.
    pub generation_dropped_packets: u64,
    /// Advances between non-zero capture generations observed by this player.
    pub generation_switches: u64,
    /// Cumulative underrun count from the shared clock.
    pub underruns: u64,
    /// Cumulative hard-drop count from the shared clock.
    pub hard_drops: u64,
    /// Number of audio-ahead waits skipped because the video reference was stale.
    pub stale_video_wait_skips: u64,
}

struct QueuedChunk {
    /// Sample rate of `frames` in Hz.
    sample_rate_hz: u32,
    /// Host `capture_pts_us` of the first sample in `frames`.
    start_pts_us: u64,
    /// Interleaved stereo `[L, R]` normalized float samples in `[-1.0, 1.0]`.
    frames: Vec<[f32; 2]>,
}

impl QueuedChunk {
    /// Returns the playback duration of this chunk rounded down to whole microseconds.
    fn duration_us(&self) -> u64 {
        if self.sample_rate_hz == 0 {
            return 0;
        }
        (self.frames.len() as u64 * 1_000_000) / u64::from(self.sample_rate_hz)
    }
}

/// FIFO of decoded chunks waiting for the audio thread, guarded by `AudioSharedState::queue`.
struct SharedAudioQueue {
    /// Chunks in arrival order.
    chunks: VecDeque<QueuedChunk>,
    /// Sum of `duration_us()` across `chunks`, maintained on every push and pop.
    total_queued_us: u64,
    /// Highest packet PTS observed, retained across flushes to reject late packets.
    latest_packet_pts_us: Option<u64>,
    /// Highest non-zero capture generation observed by this player.
    capture_generation: Option<u32>,
    /// Packets rejected because their non-zero generation was stale.
    generation_dropped_packets: u64,
    /// Advances between non-zero capture generations.
    generation_switches: u64,
}

impl SharedAudioQueue {
    /// Creates an empty queue with a small initial chunk capacity.
    fn new() -> Self {
        Self {
            chunks: VecDeque::with_capacity(32),
            total_queued_us: 0,
            latest_packet_pts_us: None,
            capture_generation: None,
            generation_dropped_packets: 0,
            generation_switches: 0,
        }
    }
}

/// State shared between `AudioPlayer` handles and the background render thread.
struct AudioSharedState {
    /// Pending decoded audio chunks.
    queue: Mutex<SharedAudioQueue>,
    /// Incremented when mute or a capture-generation switch invalidates rendered chunks.
    flush_generation: AtomicU64,
    /// Human-readable backend label exposed through telemetry.
    backend_name: Mutex<String>,
    /// Whether the render thread is using the virtual headless sink.
    is_headless: AtomicBool,
    /// Active endpoint sample rate in Hz.
    endpoint_rate: AtomicU32,
    /// Active endpoint channel count.
    endpoint_channels: AtomicU16,
    /// Linear playback volume percentage clamped to `0..=150` (`100` = unity gain).
    volume_percent: AtomicU8,
    /// When `true`, output is silenced and incoming or pending audio is discarded.
    muted: AtomicBool,
    /// `f32::to_bits()` of the most recently rendered block's RMS level.
    rms_bits: AtomicU32,
    /// Approximate queued audio duration in microseconds.
    queued_us_atomic: AtomicU64,
    /// Total number of packets accepted by `push_packet`.
    packets_received: AtomicU64,
    /// Cumulative receive count at the latest flush, used to suppress the restart warm-up gap.
    packets_received_at_flush: AtomicU64,
}

/// Linear-interpolation stereo resampler + A/V drift compensator owned by the audio output thread.
///
/// Only the render thread touches it; it reads the shared queue for new chunks and the shared
/// clock for skew targets.
struct DriftResampler {
    /// Chunk currently being interpolated, or `None` when the queue is drained.
    current: Option<QueuedChunk>,
    /// Fractional frame index into `current`.
    frac_idx: f64,
    /// Last sample of the previous chunk, used to interpolate across chunk boundaries.
    prev_sample: [f32; 2],
    /// Most recent post-crossfade sample before volume scaling, used for click-free fades.
    last_out: [f32; 2],
    /// Host capture timestamp of the last generated sample, if any.
    last_pts_us: Option<u64>,
    /// Short crossfade applied after a hard drop: `(source sample, remaining frames)`.
    crossfade_from: Option<([f32; 2], u32)>,
    /// Last queue flush observed by this render-thread-owned resampler.
    observed_flush_generation: u64,
    /// Runs after the first rendered frame to deterministically test cross-thread mute races.
    #[cfg(test)]
    test_after_frame_hook: Option<Box<dyn FnOnce()>>,
}

impl DriftResampler {
    /// Creates a resampler with no current chunk and zeroed history.
    fn new() -> Self {
        Self {
            current: None,
            frac_idx: 0.0,
            prev_sample: [0.0, 0.0],
            last_out: [0.0, 0.0],
            last_pts_us: None,
            crossfade_from: None,
            observed_flush_generation: 0,
            #[cfg(test)]
            test_after_frame_hook: None,
        }
    }

    /// Returns the queued audio remaining in the shared queue plus the unread tail of the current
    /// chunk, in microseconds.
    fn current_queued_us(&self, shared: &AudioSharedState) -> u64 {
        let q_us = shared.queue.lock().total_queued_us;
        let cur_rem_us = match &self.current {
            Some(c) if c.sample_rate_hz > 0 => {
                let rem = (c.frames.len() as f64 - self.frac_idx).max(0.0);
                ((rem * 1_000_000.0) / f64::from(c.sample_rate_hz)) as u64
            }
            _ => 0,
        };
        q_us + cur_rem_us
    }

    /// Renders `out.len()` stereo `[L, R]` samples at `dst_rate_hz`, applying adaptive drift
    /// ratio, hard-dropping stale lag > `90ms`, and performing zero-cross fades on underruns.
    ///
    /// The `140ms` backlog guard stays active when the video reference is stale. Resuming playback
    /// is therefore bounded recovery, not lossless recovery: older chunks are dropped to roughly
    /// `20ms` before subsequent blocks continue with the retained audio.
    ///
    /// When `endpoint_padding_frames` is `Some`, those still-unplayed endpoint frames are counted
    /// as unplayed audio when reporting the playout timestamp to `clock`. Rendered samples
    /// already include the current shared volume, or silence while muted. As a side effect this
    /// updates the shared RMS and queued-duration atomics.
    fn render_stereo(
        &mut self,
        shared: &AudioSharedState,
        clock: &AvSyncClock,
        dst_rate_hz: u32,
        endpoint_padding_frames: Option<u32>,
        out: &mut [[f32; 2]],
    ) {
        let flush_generation = shared.flush_generation.load(Ordering::Acquire);
        if self.observed_flush_generation != flush_generation {
            self.observed_flush_generation = flush_generation;
            self.current = None;
            self.frac_idx = 0.0;
            self.prev_sample = [0.0; 2];
            self.last_out = [0.0; 2];
            self.last_pts_us = None;
            self.crossfade_from = None;
        }
        if out.is_empty() || dst_rate_hz == 0 {
            return;
        }

        // Check for >90ms lag or >140ms queued jitter pileup, then hard-drop stale audio down to
        // ~20ms with a click-free 32-sample crossfade. The backlog branch intentionally remains
        // independent of video-reference freshness so recovery cannot repeatedly render silence.
        let video_reference_stale = clock.video_reference_is_stale();
        let measured_skew_ms = clock.measured_av_skew_ms();
        let skew_ms = if video_reference_stale {
            0.0
        } else {
            measured_skew_ms
        };
        if video_reference_stale && measured_skew_ms > 15.0 {
            clock.inc_stale_video_wait_skip();
        }
        let queued_us = self.current_queued_us(shared);
        if (skew_ms < -HARD_DROP_LAG_MS && queued_us > 25_000) || queued_us > 140_000 {
            let mut q = shared.queue.lock();
            let mut dropped = false;
            if self.current.take().is_some() {
                self.frac_idx = 0.0;
                dropped = true;
            }
            while q.total_queued_us > 20_000 && q.chunks.len() > 1 {
                if let Some(old) = q.chunks.pop_front() {
                    q.total_queued_us = q.total_queued_us.saturating_sub(old.duration_us());
                    dropped = true;
                }
            }
            drop(q);
            if dropped {
                self.crossfade_from = Some((self.last_out, 32));
                clock.inc_hard_drop();
            }
        }

        let drift_ratio = f64::from(clock.adaptive_resample_ratio());

        // FAST A/V RE-LOCK SERVO: the ±2% drift resampler needs seconds to close a large offset, so
        // when |skew| exceeds 15ms we immediately re-lock:
        //   skew > 0  -> audio is ahead of the presented video -> hold (delay) audio
        //   skew < 0  -> audio lags the presented video      -> skip ahead in the audio stream
        let mut servo_hold_remaining: u32 = if skew_ms > 15.0 {
            ((f64::from(skew_ms) / 1000.0) * f64::from(dst_rate_hz)).clamp(0.0, 96_000.0) as u32
        } else {
            0
        };
        if skew_ms < -15.0 {
            let skip_frames = (f64::from(-skew_ms) / 1000.0) * f64::from(dst_rate_hz);
            self.frac_idx += skip_frames;
        }

        let vol = if shared.muted.load(Ordering::Relaxed) {
            0.0f32
        } else {
            f32::from(shared.volume_percent.load(Ordering::Relaxed).min(150)) / 100.0
        };

        let mut had_underrun = false;
        let mut real_frames_rendered = 0u32;
        let mut sum_sq = 0.0f64;

        for slot in out.iter_mut() {
            if servo_hold_remaining > 0 {
                // Hold (delay) audio so the presented video can catch up; fade to silence click-free.
                servo_hold_remaining -= 1;
                self.last_out[0] *= 0.85;
                self.last_out[1] *= 0.85;
                if self.last_out[0].abs() < 1e-5 {
                    self.last_out[0] = 0.0;
                }
                if self.last_out[1].abs() < 1e-5 {
                    self.last_out[1] = 0.0;
                }
                *slot = [self.last_out[0] * vol, self.last_out[1] * vol];
                continue;
            }
            if self.current.is_none() {
                let mut q = shared.queue.lock();
                if let Some(next) = q.chunks.pop_front() {
                    q.total_queued_us = q.total_queued_us.saturating_sub(next.duration_us());
                    self.current = Some(next);
                    self.frac_idx = 0.0;
                }
            }

            let sample = if let Some(chunk) = &self.current {
                real_frames_rendered += 1;
                let src_rate = chunk.sample_rate_hz.max(8_000);
                let step = (f64::from(src_rate) / f64::from(dst_rate_hz)) * drift_ratio;
                let idx0 = self.frac_idx.floor() as isize;
                let frac = (self.frac_idx - (idx0 as f64)) as f32;

                let s0 = if idx0 < 0 {
                    self.prev_sample
                } else {
                    chunk
                        .frames
                        .get(idx0 as usize)
                        .copied()
                        .unwrap_or(self.prev_sample)
                };
                let s1 = chunk
                    .frames
                    .get((idx0 + 1).max(0) as usize)
                    .copied()
                    .unwrap_or(s0);

                let interp = [
                    s0[0] + (s1[0] - s0[0]) * frac,
                    s0[1] + (s1[1] - s0[1]) * frac,
                ];

                self.frac_idx += step;
                // Report the source timestamp of the sample just emitted, accounting for the
                // accumulated fractional resampling position.
                let pts_offset_us =
                    ((self.frac_idx.max(0.0) * 1_000_000.0) / f64::from(src_rate)) as u64;
                self.last_pts_us = Some(chunk.start_pts_us.saturating_add(pts_offset_us));

                // Advance across chunk boundary while preserving fractional phase!
                while let Some(cur) = &self.current {
                    let len = cur.frames.len() as f64;
                    if self.frac_idx >= len {
                        self.prev_sample = cur.frames.last().copied().unwrap_or([0.0, 0.0]);
                        self.frac_idx -= len;
                        let mut q = shared.queue.lock();
                        if let Some(next) = q.chunks.pop_front() {
                            q.total_queued_us =
                                q.total_queued_us.saturating_sub(next.duration_us());
                            self.current = Some(next);
                        } else {
                            self.current = None;
                            self.frac_idx = 0.0;
                            break;
                        }
                    } else {
                        break;
                    }
                }

                interp
            } else {
                // Underrun: brief zero-cross exponential decay fade-out so there is no pop/click.
                had_underrun = true;
                self.last_out[0] *= 0.85;
                self.last_out[1] *= 0.85;
                if self.last_out[0].abs() < 1e-5 {
                    self.last_out[0] = 0.0;
                }
                if self.last_out[1].abs() < 1e-5 {
                    self.last_out[1] = 0.0;
                }
                self.prev_sample = self.last_out;
                self.last_out
            };

            let mut blended = sample;
            if let Some((from_px, rem)) = &mut self.crossfade_from {
                let alpha = (*rem as f32) / 32.0;
                blended[0] = blended[0] * (1.0 - alpha) + from_px[0] * alpha;
                blended[1] = blended[1] * (1.0 - alpha) + from_px[1] * alpha;
                if *rem <= 1 {
                    self.crossfade_from = None;
                } else {
                    *rem -= 1;
                }
            }

            self.last_out = blended;
            let l = (blended[0] * vol).clamp(-1.0, 1.0);
            let r = (blended[1] * vol).clamp(-1.0, 1.0);
            *slot = [l, r];
            sum_sq += f64::from(l * l + r * r) * 0.5;
            #[cfg(test)]
            if let Some(hook) = self.test_after_frame_hook.take() {
                hook();
            }
        }

        let latest_flush_generation = shared.flush_generation.load(Ordering::Acquire);
        if latest_flush_generation != flush_generation || shared.muted.load(Ordering::Acquire) {
            self.observed_flush_generation = latest_flush_generation;
            self.current = None;
            self.frac_idx = 0.0;
            self.prev_sample = [0.0; 2];
            self.last_out = [0.0; 2];
            self.last_pts_us = None;
            self.crossfade_from = None;
            out.fill([0.0; 2]);
            shared.rms_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
            shared
                .queued_us_atomic
                .store(self.current_queued_us(shared), Ordering::Relaxed);
            return;
        }

        if had_underrun
            && !shared.muted.load(Ordering::Relaxed)
            && shared.packets_received.load(Ordering::Relaxed)
                > shared.packets_received_at_flush.load(Ordering::Relaxed)
        {
            clock.inc_underrun();
        }

        let rms = (sum_sq / (out.len() as f64)).sqrt() as f32;
        shared.rms_bits.store(rms.to_bits(), Ordering::Relaxed);
        shared
            .queued_us_atomic
            .store(self.current_queued_us(shared), Ordering::Relaxed);

        if real_frames_rendered > 0
            && self.observed_flush_generation == shared.flush_generation.load(Ordering::Acquire)
            && let Some(end_pts_us) = self.last_pts_us
        {
            let total_unplayed_frames = match endpoint_padding_frames {
                Some(pad) => u64::from(pad) + u64::from(real_frames_rendered),
                None => 0,
            };
            let unplayed_us = (total_unplayed_frames * 1_000_000) / u64::from(dst_rate_hz);
            clock.record_audio_playout(end_pts_us, unplayed_us);
        }
    }
}

/// Low-latency audio player driving Windows WASAPI Shared-Mode (`25ms` engine buffer) with
/// automatic Virtual Headless Audio Sink fallback.
///
/// `push_packet`, the volume/mute setters and the telemetry getters are safe to call from any
/// thread; `stop` and `Drop` join the background render thread.
pub struct AudioPlayer {
    /// Shared A/V clock updated by the render thread.
    clock: Arc<AvSyncClock>,
    /// State shared with the render thread (queue, volume, telemetry).
    shared: Arc<AudioSharedState>,
    /// Set to `true` to ask the render thread to exit its loop.
    stop: Arc<AtomicBool>,
    /// Join handle of the running render thread, taken when it is stopped.
    thread: Option<JoinHandle<()>>,
}

impl AudioPlayer {
    /// Spawns the audio renderer thread (trying Windows WASAPI Shared-Mode first and falling back
    /// automatically to the real-time Virtual Headless Audio Sink if no render endpoint exists).
    ///
    /// Returns immediately; on non-Windows platforms the thread starts directly on the virtual
    /// sink.
    pub fn spawn(clock: Arc<AvSyncClock>) -> Self {
        Self::spawn_with_mode(clock, false)
    }

    /// Spawns the deterministic real-time Virtual Headless Audio Sink directly (useful on CI /
    /// headless hosts or deterministic A/V sync convergence tests).
    pub fn spawn_headless(clock: Arc<AvSyncClock>) -> Self {
        Self::spawn_with_mode(clock, true)
    }

    /// Spawns the render thread, skipping WASAPI when `force_headless` is set.
    ///
    /// If spawning fails, no render thread runs and `thread` stays `None`.
    fn spawn_with_mode(clock: Arc<AvSyncClock>, force_headless: bool) -> Self {
        let shared = Arc::new(AudioSharedState {
            queue: Mutex::new(SharedAudioQueue::new()),
            flush_generation: AtomicU64::new(0),
            backend_name: Mutex::new("initializing".into()),
            is_headless: AtomicBool::new(force_headless || !cfg!(windows)),
            endpoint_rate: AtomicU32::new(48_000),
            endpoint_channels: AtomicU16::new(2),
            volume_percent: AtomicU8::new(100),
            muted: AtomicBool::new(false),
            rms_bits: AtomicU32::new(0.0f32.to_bits()),
            queued_us_atomic: AtomicU64::new(0),
            packets_received: AtomicU64::new(0),
            packets_received_at_flush: AtomicU64::new(0),
        });
        let stop = Arc::new(AtomicBool::new(false));

        let clock_bg = Arc::clone(&clock);
        let shared_bg = Arc::clone(&shared);
        let stop_bg = Arc::clone(&stop);

        let thread = std::thread::Builder::new()
            .name("prisma-audio-out".into())
            .spawn(move || {
                #[cfg(windows)]
                if !force_headless {
                    match wasapi_out::run_wasapi_loop(&shared_bg, &clock_bg, &stop_bg) {
                        Ok(()) => return,
                        Err(err) => {
                            warn!(
                                %err,
                                "WASAPI render endpoint unavailable; falling back to Virtual Headless Audio Sink"
                            );
                        }
                    }
                }
                run_virtual_headless_loop(&shared_bg, &clock_bg, &stop_bg);
            })
            .ok();

        Self {
            clock,
            shared,
            stop,
            thread,
        }
    }

    /// Applies the capture-generation fence and atomically flushes stale queued audio on advance.
    fn accept_generation_locked(&self, q: &mut SharedAudioQueue, generation: u32) -> bool {
        if generation == 0 {
            return true;
        }
        let advance = match q.capture_generation {
            Some(current) if generation < current => {
                q.generation_dropped_packets = q.generation_dropped_packets.saturating_add(1);
                return false;
            }
            Some(current) if generation == current => false,
            Some(_) => true,
            None => {
                q.capture_generation = Some(generation);
                false
            }
        };
        if advance {
            q.capture_generation = Some(generation);
            q.generation_switches = q.generation_switches.saturating_add(1);
            self.shared.packets_received_at_flush.store(
                self.shared.packets_received.load(Ordering::Relaxed),
                Ordering::Relaxed,
            );
            self.shared.flush_generation.fetch_add(1, Ordering::AcqRel);
            q.chunks.clear();
            q.total_queued_us = 0;
            self.shared.queued_us_atomic.store(0, Ordering::Relaxed);
            // Keep the PTS watermark and every AvSyncClock skew/playout field unchanged.
        }
        true
    }

    /// Enqueues an incoming [`AudioPacket`] for playback.
    ///
    /// Only `PcmI16Lossless` packets are decoded; packets with another codec, an empty payload,
    /// or a zero sample rate or channel count are ignored. The queue is bounded at about `250ms`
    /// by dropping the oldest chunks (counting each as a hard drop on the shared clock). This
    /// blocks only on the shared queue mutex. Packets more than 1ms behind the highest observed
    /// PTS are dropped. A newer non-zero generation atomically clears pending audio first;
    /// older generations cannot decode, enqueue, or advance PTS. Generation zero is legacy.
    pub fn push_packet(&self, packet: AudioPacket) {
        let mut q = self.shared.queue.lock();
        if !self.accept_generation_locked(&mut q, packet.generation) {
            return;
        }
        if packet.payload.is_empty() || packet.sample_rate_hz == 0 || packet.channels == 0 {
            return;
        }
        let frames = match packet.codec {
            AudioCodec::PcmI16Lossless => decode_pcm_i16_to_stereo(&packet.payload, packet.channels),
            AudioCodec::Opus => {
                // Fallback safety: if an unencoded/PCM payload arrives tagged Opus or Opus decoder
                // is absent in thin builds, avoid panic.
                return;
            }
        };
        if frames.is_empty() {
            return;
        }

        let chunk = QueuedChunk {
            sample_rate_hz: packet.sample_rate_hz,
            start_pts_us: packet.capture_pts_us,
            frames,
        };
        let dur_us = chunk.duration_us();
        // Check while holding the queue lock so a concurrent mute either clears this packet or
        // makes the muted check fail before it can become stale pending audio. Observe PTS even
        // while muted so the accepted generation's drained tail advances the rejection watermark.
        let is_late = q.latest_packet_pts_us.is_some_and(|latest_pts_us| {
            packet
                .capture_pts_us
                .saturating_add(AUDIO_REORDER_TOLERANCE_US)
                < latest_pts_us
        });
        q.latest_packet_pts_us = Some(
            q.latest_packet_pts_us
                .unwrap_or(packet.capture_pts_us)
                .max(packet.capture_pts_us),
        );
        if self.shared.muted.load(Ordering::Relaxed) || is_late {
            return;
        }
        // Cap unbounded memory growth if audio thread is stalled (>250ms)
        while q.total_queued_us > 250_000 && !q.chunks.is_empty() {
            if let Some(dropped) = q.chunks.pop_front() {
                q.total_queued_us = q.total_queued_us.saturating_sub(dropped.duration_us());
                self.clock.inc_hard_drop();
            }
        }
        q.total_queued_us += dur_us;
        q.chunks.push_back(chunk);
        self.shared
            .queued_us_atomic
            .store(q.total_queued_us, Ordering::Relaxed);
        self.shared.packets_received.fetch_add(1, Ordering::Relaxed);
    }

    /// Advances the packet PTS high-water mark without decoding or enqueueing `packet`.
    ///
    /// Unmuting drains the viewer receive queue through this method while the player is muted.
    /// Generation filtering still applies, so a stale packet cannot advance the watermark.
    pub fn discard_packet(&self, packet: &AudioPacket) {
        let mut q = self.shared.queue.lock();
        if !self.accept_generation_locked(&mut q, packet.generation) {
            return;
        }
        q.latest_packet_pts_us = Some(
            q.latest_packet_pts_us
                .unwrap_or(packet.capture_pts_us)
                .max(packet.capture_pts_us),
        );
    }

    /// Sets playback volume percentage (`0..=150`, where `100` = unity gain).
    ///
    /// Values above `150` are clamped to `150`.
    pub fn set_volume_percent(&self, percent: u8) {
        self.shared
            .volume_percent
            .store(percent.min(150), Ordering::Relaxed);
    }

    /// Returns the current volume percentage in `0..=150`.
    pub fn volume_percent(&self) -> u8 {
        self.shared.volume_percent.load(Ordering::Relaxed)
    }

    /// Invalidates pending audio and asks the render thread to discard its current chunk.
    fn clear_pending(&self) {
        let mut queue = self.shared.queue.lock();
        self.shared.packets_received_at_flush.store(
            self.shared.packets_received.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        self.shared.flush_generation.fetch_add(1, Ordering::AcqRel);
        queue.chunks.clear();
        queue.total_queued_us = 0;
        // Keep `latest_packet_pts_us`: it is the late-packet boundary for the accepted stream.
        drop(queue);
        self.shared.queued_us_atomic.store(0, Ordering::Relaxed);
        self.clock.clear_audio_playout();
    }

    /// Mutes or unmutes output. Every transition discards pending and partially rendered audio.
    pub fn set_muted(&self, muted: bool) {
        let previous = self.shared.muted.swap(muted, Ordering::AcqRel);
        if muted != previous {
            self.clear_pending();
        }
    }

    /// Toggles mute and returns the new muted state.
    pub fn toggle_mute(&self) -> bool {
        let prev = self.shared.muted.fetch_xor(true, Ordering::AcqRel);
        self.clear_pending();
        !prev
    }

    /// Returns whether output is currently muted.
    pub fn is_muted(&self) -> bool {
        self.shared.muted.load(Ordering::Relaxed)
    }

    /// Returns the approximate RMS amplitude of the most recently rendered block.
    pub fn rms_level(&self) -> f32 {
        f32::from_bits(self.shared.rms_bits.load(Ordering::Relaxed))
    }

    /// Returns a reference to the shared A/V clock driven by this player.
    pub fn clock(&self) -> &Arc<AvSyncClock> {
        &self.clock
    }

    /// Snapshots current renderer state, queue depth, RMS level, and shared-clock counters.
    ///
    /// Locks `backend_name` only to clone the label; all other fields come from relaxed atomic
    /// loads.
    pub fn telemetry(&self) -> AudioTelemetry {
        let (generation_dropped_packets, generation_switches) = {
            let queue = self.shared.queue.lock();
            (queue.generation_dropped_packets, queue.generation_switches)
        };
        AudioTelemetry {
            backend: self.shared.backend_name.lock().clone(),
            is_headless_fallback: self.shared.is_headless.load(Ordering::Relaxed),
            endpoint_sample_rate_hz: self.shared.endpoint_rate.load(Ordering::Relaxed),
            endpoint_channels: self.shared.endpoint_channels.load(Ordering::Relaxed),
            av_skew_ms: self.clock.av_skew_ms(),
            resample_ratio: self.clock.adaptive_resample_ratio(),
            rms_level: self.rms_level(),
            queued_ms: self.shared.queued_us_atomic.load(Ordering::Relaxed) as f32 / 1000.0,
            packets_received: self.shared.packets_received.load(Ordering::Relaxed),
            generation_dropped_packets,
            generation_switches,
            underruns: self.clock.underruns(),
            hard_drops: self.clock.hard_drops(),
            stale_video_wait_skips: self.clock.stale_video_wait_skips(),
        }
    }

    /// Signals the render thread to stop and joins it.
    ///
    /// Idempotent: after the first call the handle is `None` and later calls return immediately.
    /// Blocks until the current render iteration (a few milliseconds) finishes.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for AudioPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Converts little-endian signed 16-bit PCM into normalized stereo `[L, R]` frames.
///
/// Mono input is duplicated into both channels; for multi-channel input only the first two
/// channels are kept. A trailing odd byte is discarded. Samples are scaled by `1 / 32768`, giving
/// values in `[-1.0, 1.0]`.
fn decode_pcm_i16_to_stereo(payload: &[u8], channels: u8) -> Vec<[f32; 2]> {
    let ch = (channels as usize).max(1);
    let sample_count = payload.len() / 2;
    let frame_count = sample_count / ch;
    let mut out = Vec::with_capacity(frame_count);
    let norm = 1.0 / 32768.0f32;

    for f in 0..frame_count {
        let base = f * ch * 2;
        let read_i16 = |c: usize| -> f32 {
            let off = base + c * 2;
            f32::from(i16::from_le_bytes([payload[off], payload[off + 1]])) * norm
        };
        let pair = if ch == 1 {
            let m = read_i16(0);
            [m, m]
        } else {
            [read_i16(0), read_i16(1)]
        };
        out.push(pair);
    }
    out
}

/// Real-time wall-clock Virtual Headless Audio Sink consuming 48kHz stereo frames at exact
/// wall-clock pace so headless servers / CI runners maintain accurate `AvSyncClock` & `rms_level`.
///
/// Runs in 5ms ticks until `stop` is set and renders up to `2400` frames per tick (50ms at
/// 48kHz) to catch up after a scheduling stall. Until the first audio packet arrives the emitted
/// frame counter tracks wall-clock time without rendering, so no leading silence is pre-queued.
fn run_virtual_headless_loop(
    shared: &AudioSharedState,
    clock: &AvSyncClock,
    stop: &AtomicBool,
) {
    const RATE: u32 = 48_000;
    const TICK_MS: u64 = 5;
    shared.is_headless.store(true, Ordering::Relaxed);
    shared.endpoint_rate.store(RATE, Ordering::Relaxed);
    shared.endpoint_channels.store(2, Ordering::Relaxed);
    *shared.backend_name.lock() = "Virtual Headless Sink (48000Hz 2ch)".into();

    let mut resampler = DriftResampler::new();
    let mut scratch = Vec::<[f32; 2]>::with_capacity(960);
    let epoch = Instant::now();
    let mut emitted_frames: u64 = 0;

    while !stop.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(TICK_MS));
        if shared.packets_received.load(Ordering::Acquire) == 0 && resampler.current.is_none() {
            // Reset wall-clock epoch until the first audio packet arrives so zero leading silence is pre-queued.
            emitted_frames = (epoch.elapsed().as_micros() as u64 * u64::from(RATE)) / 1_000_000;
            continue;
        }
        let elapsed_us = epoch.elapsed().as_micros() as u64;
        let target_frames = (elapsed_us * u64::from(RATE)) / 1_000_000;
        let due = target_frames.saturating_sub(emitted_frames).min(2_400) as usize;
        if due == 0 {
            continue;
        }
        scratch.resize(due, [0.0, 0.0]);
        // Headless wall-clock sink consumes `due` frames that have just elapsed up to `now`.
        resampler.render_stereo(shared, clock, RATE, None, &mut scratch);
        emitted_frames += due as u64;
    }
}

/// Windows WASAPI shared-mode renderer with endpoint mix-format conversion.
#[cfg(windows)]
mod wasapi_out {
    use super::*;
    use std::ptr;
    use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
    use windows::Win32::Media::Audio::{
        AUDCLNT_SHAREMODE_SHARED, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator,
        MMDeviceEnumerator, WAVEFORMATEX, eConsole, eRender,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
        CoUninitialize,
    };
    use windows::core::GUID;

    /// `WAVE_FORMAT_PCM` `wFormatTag` for 16/32-bit integer PCM.
    const WAVE_FORMAT_PCM_TAG: u16 = 0x0001;
    /// `WAVE_FORMAT_IEEE_FLOAT` `wFormatTag` for 32-bit float PCM.
    const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 0x0003;
    /// `WAVE_FORMAT_EXTENSIBLE` `wFormatTag`; the real encoding is carried in `SubFormat`.
    const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;

    /// `KSDATAFORMAT_SUBTYPE_PCM` GUID used as `WAVEFORMATEXTENSIBLE::SubFormat`.
    const SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
    /// `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT` GUID used as `WAVEFORMATEXTENSIBLE::SubFormat`.
    const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

    /// Packed view of `WAVEFORMATEXTENSIBLE` over the header returned by `GetMixFormat`.
    ///
    /// `packed` removes padding assumptions so the layout matches the Win32 header exactly.
    #[repr(C, packed)]
    #[derive(Clone, Copy)]
    struct WaveFormatExtensibleRaw {
        /// Base `WAVEFORMATEX` header including `cbSize`.
        format: WAVEFORMATEX,
        /// Union `Samples` (`wValidBitsPerSample` or `wSamplesPerBlock`).
        samples: u16,
        /// `dwChannelMask` speaker assignment bitmask.
        channel_mask: u32,
        /// `SubFormat` GUID identifying PCM or IEEE float.
        sub_format: GUID,
    }

    /// Sample layout of the endpoint mix format selected for conversion.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum SampleEncoding {
        /// 32-bit IEEE float samples.
        Float32,
        /// 16-bit signed integer PCM samples.
        Pcm16,
        /// 32-bit signed integer PCM samples.
        Pcm32,
    }

    /// Calls `CoUninitialize` on drop when this thread successfully initialized COM.
    struct ComThreadGuard(bool);
    impl Drop for ComThreadGuard {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: the guard is only constructed with `true` when `CoInitializeEx`
                // succeeded on this thread, and drop runs on that same thread.
                unsafe { CoUninitialize() };
            }
        }
    }

    /// Runs the WASAPI shared-mode render loop until `stop` is set or the endpoint fails.
    ///
    /// Returns `Err` when COM initialization, endpoint discovery, format negotiation, or
    /// `IAudioClient::Initialize` fails, so the caller can fall back to the virtual sink. A
    /// `GetCurrentPadding` or `GetBuffer` failure logs a warning and returns `Ok(())`, ending the
    /// loop. `RPC_E_CHANGED_MODE` from `CoInitializeEx` is accepted because COM is already
    /// initialized on the thread in another mode.
    pub fn run_wasapi_loop(
        shared: &AudioSharedState,
        clock: &AvSyncClock,
        stop: &AtomicBool,
    ) -> Result<(), String> {
        // SAFETY: `CoInitializeEx` with no reserved pointer is valid on any thread; a matching
        // `CoUninitialize` is issued by `ComThreadGuard` only when the call succeeded.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let _com = ComThreadGuard(hr.is_ok());
        if hr.is_err() && hr != RPC_E_CHANGED_MODE {
            return Err(format!("CoInitializeEx failed: {hr:?}"));
        }

        // SAFETY: COM is initialized on this thread (or was already initialized in another mode)
        // and `MMDeviceEnumerator` is a registered system class; the returned interface is
        // reference counted.
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                .map_err(|e| format!("CoCreateInstance(MMDeviceEnumerator): {e}"))?;
        // SAFETY: `enumerator` is a live COM interface for the duration of the call; `eRender` and
        // `eConsole` select the default playback endpoint.
        let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
            .map_err(|e| format!("GetDefaultAudioEndpoint(eRender): {e}"))?;
        // SAFETY: `device` is a live interface and `None` lets WASAPI choose the implementation
        // for the requested `IAudioClient` interface type.
        let audio_client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
            .map_err(|e| format!("IMMDevice::Activate(IAudioClient): {e}"))?;

        // SAFETY: `audio_client` is live; Windows allocates the returned format with
        // `CoTaskMemAlloc`, which is released below with `CoTaskMemFree`.
        let mix_ptr = unsafe { audio_client.GetMixFormat() }
            .map_err(|e| format!("IAudioClient::GetMixFormat: {e}"))?;
        if mix_ptr.is_null() {
            return Err("GetMixFormat returned null".into());
        }

        // SAFETY: `mix_ptr` is non-null and points to a WASAPI-allocated `WAVEFORMATEX`; the
        // extensible tail is read only after checking `cbSize >= 22`, and every read uses
        // `read_unaligned` because the header comes from a raw pointer. `Initialize` receives that
        // same valid format pointer, which `CoTaskMemFree` then releases exactly once.
        let (encoding, dst_rate, dst_channels, block_align) = unsafe {
            let wf = ptr::read_unaligned(mix_ptr);
            let tag = wf.wFormatTag;
            let ch = wf.nChannels;
            let rate = wf.nSamplesPerSec;
            let bits = wf.wBitsPerSample;
            let align = wf.nBlockAlign;

            let enc = if tag == WAVE_FORMAT_IEEE_FLOAT_TAG && bits == 32 {
                Some(SampleEncoding::Float32)
            } else if tag == WAVE_FORMAT_PCM_TAG && bits == 16 {
                Some(SampleEncoding::Pcm16)
            } else if tag == WAVE_FORMAT_PCM_TAG && bits == 32 {
                Some(SampleEncoding::Pcm32)
            } else if tag == WAVE_FORMAT_EXTENSIBLE_TAG && wf.cbSize >= 22 {
                let ext = ptr::read_unaligned(mix_ptr.cast::<WaveFormatExtensibleRaw>());
                let sub = ext.sub_format;
                if sub == SUBTYPE_IEEE_FLOAT && bits == 32 {
                    Some(SampleEncoding::Float32)
                } else if sub == SUBTYPE_PCM && bits == 16 {
                    Some(SampleEncoding::Pcm16)
                } else if sub == SUBTYPE_PCM && bits == 32 {
                    Some(SampleEncoding::Pcm32)
                } else {
                    None
                }
            } else {
                None
            };

            // Initialize WASAPI Shared Mode with 25ms (250,000 * 100ns) low-latency buffer duration.
            let init_res =
                audio_client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 250_000, 0, mix_ptr, None);
            CoTaskMemFree(Some(mix_ptr.cast()));
            init_res.map_err(|e| format!("IAudioClient::Initialize(25ms shared): {e}"))?;

            let enc = enc.ok_or_else(|| {
                format!("unsupported WASAPI mix format: tag=0x{tag:04x} bits={bits}")
            })?;
            (enc, rate, ch.max(1), align as usize)
        };

        // SAFETY: `audio_client` has been initialized and stays alive for the whole loop.
        let buffer_frames = unsafe { audio_client.GetBufferSize() }
            .map_err(|e| format!("IAudioClient::GetBufferSize: {e}"))?;
        // SAFETY: `audio_client` has been initialized; the target type selects the
        // `IAudioRenderClient` service interface.
        let render_client: IAudioRenderClient = unsafe { audio_client.GetService() }
            .map_err(|e| format!("IAudioClient::GetService(IAudioRenderClient): {e}"))?;

        shared.is_headless.store(false, Ordering::Relaxed);
        shared.endpoint_rate.store(dst_rate, Ordering::Relaxed);
        shared
            .endpoint_channels
            .store(dst_channels, Ordering::Relaxed);
        let label = format!("WASAPI Shared ({dst_rate}Hz {dst_channels}ch {encoding:?})");
        info!(backend = %label, buffer_frames, "WASAPI audio output ready");
        *shared.backend_name.lock() = label;

        // Target low-latency endpoint fill level (~18ms) so we never over-buffer while easily
        // riding 10ms OS audio engine periods without underrunning.
        let target_fill_frames = ((dst_rate / 55).max(buffer_frames / 2)).min(buffer_frames);
        let mut resampler = DriftResampler::new();
        let mut stereo_buf = Vec::<[f32; 2]>::with_capacity(buffer_frames as usize);

        let mut started = false;
        while !stop.load(Ordering::Acquire) {
            if shared.packets_received.load(Ordering::Acquire) == 0 && resampler.current.is_none() {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
            // SAFETY: `audio_client` is initialized and outlives this loop iteration.
            let padding = match unsafe { audio_client.GetCurrentPadding() } {
                Ok(p) => p,
                Err(e) => {
                    warn!(%e, "WASAPI GetCurrentPadding failed; stopping WASAPI loop");
                    break;
                }
            };

            let to_write = target_fill_frames
                .saturating_sub(padding)
                .min(buffer_frames.saturating_sub(padding));
            if to_write > 0 {
                stereo_buf.resize(to_write as usize, [0.0, 0.0]);
                resampler.render_stereo(shared, clock, dst_rate, Some(padding), &mut stereo_buf);

                // SAFETY: `to_write` is capped by the free space WASAPI reports and by the buffer
                // size; the returned pointer is valid for `to_write` frames until `ReleaseBuffer`.
                match unsafe { render_client.GetBuffer(to_write) } {
                    Ok(dst_ptr) if !dst_ptr.is_null() => {
                        // SAFETY: `dst_ptr` points to `to_write` frames as returned by
                        // `GetBuffer` and `stereo_buf` was resized to `to_write` frames above.
                        // `ReleaseBuffer` is called exactly once for the acquired buffer.
                        unsafe {
                            write_endpoint_samples(
                                dst_ptr,
                                &stereo_buf,
                                dst_channels as usize,
                                block_align,
                                encoding,
                            );
                            let _ = render_client.ReleaseBuffer(to_write, 0);
                        }
                        if !started {
                            // SAFETY: `audio_client` is initialized and started only once, after
                            // the first buffer has been committed.
                            unsafe { audio_client.Start() }
                                .map_err(|e| format!("IAudioClient::Start: {e}"))?;
                            started = true;
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        warn!(%e, "WASAPI GetBuffer failed");
                        break;
                    }
                }
            }

            std::thread::sleep(Duration::from_millis(4));
        }

        // SAFETY: `audio_client` is initialized and still alive; any stop error is ignored
        // because the render loop is exiting.
        unsafe {
            let _ = audio_client.Stop();
        }
        Ok(())
    }

    /// Writes stereo `[L, R]` frames into the WASAPI endpoint buffer in its native encoding.
    ///
    /// Mono endpoints receive the average of both channels, and channels beyond the first two
    /// are zero-filled. Samples are clamped to `[-1.0, 1.0]` before integer conversion.
    ///
    /// # Safety
    /// `dst_ptr` must point to at least `stereo.len() * block_align` writable bytes of a WASAPI
    /// render buffer obtained from `GetBuffer` for at least `stereo.len()` frames, and
    /// `block_align` and `dst_channels` must match that buffer's mix format.
    unsafe fn write_endpoint_samples(
        dst_ptr: *mut u8,
        stereo: &[[f32; 2]],
        dst_channels: usize,
        block_align: usize,
        encoding: SampleEncoding,
    ) {
        for (i, &[l, r]) in stereo.iter().enumerate() {
            let frame_ptr = dst_ptr.add(i * block_align);
            match encoding {
                SampleEncoding::Float32 => {
                    let f_ptr = frame_ptr.cast::<f32>();
                    if dst_channels == 1 {
                        ptr::write_unaligned(f_ptr, (l + r) * 0.5);
                    } else {
                        ptr::write_unaligned(f_ptr, l);
                        ptr::write_unaligned(f_ptr.add(1), r);
                        for c in 2..dst_channels {
                            ptr::write_unaligned(f_ptr.add(c), 0.0);
                        }
                    }
                }
                SampleEncoding::Pcm16 => {
                    let i_ptr = frame_ptr.cast::<i16>();
                    let to_i16 = |v: f32| (v.clamp(-1.0, 1.0) * 32767.0).round() as i16;
                    if dst_channels == 1 {
                        ptr::write_unaligned(i_ptr, to_i16((l + r) * 0.5));
                    } else {
                        ptr::write_unaligned(i_ptr, to_i16(l));
                        ptr::write_unaligned(i_ptr.add(1), to_i16(r));
                        for c in 2..dst_channels {
                            ptr::write_unaligned(i_ptr.add(c), 0);
                        }
                    }
                }
                SampleEncoding::Pcm32 => {
                    let i_ptr = frame_ptr.cast::<i32>();
                    let to_i32 = |v: f32| (v.clamp(-1.0, 1.0) * 2_147_483_520.0).round() as i32;
                    if dst_channels == 1 {
                        ptr::write_unaligned(i_ptr, to_i32((l + r) * 0.5));
                    } else {
                        ptr::write_unaligned(i_ptr, to_i32(l));
                        ptr::write_unaligned(i_ptr.add(1), to_i32(r));
                        for c in 2..dst_channels {
                            ptr::write_unaligned(i_ptr.add(c), 0);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prismadesk_proto::AudioCaptureScope;

    fn make_48khz_sine_packet(seq: u32, capture_pts_us: u64, freq_hz: f32, amp: f32) -> AudioPacket {
        let rate = 48_000u32;
        let frames = 480usize; // 10ms
        let mut payload = Vec::with_capacity(frames * 2 * 2);
        let phase_base = seq as usize * frames;
        for i in 0..frames {
            let t = (phase_base + i) as f32 / rate as f32;
            let s = ((2.0 * std::f32::consts::PI * freq_hz * t).sin() * amp * 32767.0) as i16;
            payload.extend_from_slice(&s.to_le_bytes());
            payload.extend_from_slice(&s.to_le_bytes());
        }
        AudioPacket {
            sequence: seq,
            codec: AudioCodec::PcmI16Lossless,
            scope: AudioCaptureScope::SystemGlobal,
            sample_rate_hz: rate,
            channels: 2,
            frame_duration_us: 10_000,
            capture_pts_us,
            payload,
            generation: 0,
        }
    }

    #[test]
    fn av_sync_clock_computes_skew_and_clamps_adaptive_ratio_to_2_percent() {
        let clock = AvSyncClock::new();
        assert_eq!(clock.av_skew_ms(), 0.0);
        assert_eq!(clock.adaptive_resample_ratio(), 1.0);

        // Video at 1000ms, audio at 1035ms (+35ms audio ahead -> ratio 0.98)
        clock.record_video_pts(1_000_000);
        clock.record_audio_playout(1_050_000, 15_000);
        assert!((clock.av_skew_ms() - 35.0).abs() < 0.01);
        assert!((clock.adaptive_resample_ratio() - 0.98).abs() < 1e-4);

        // Clear explicitly to exercise the opposite skew direction on the monotonic playout clock.
        clock.clear_audio_playout();
        // Audio lagging behind video by -25ms -> ratio 1.02
        clock.record_audio_playout(990_000, 15_000);
        assert!((clock.av_skew_ms() - (-25.0)).abs() < 0.01);
        assert!((clock.adaptive_resample_ratio() - 1.02).abs() < 1e-4);

        clock.clear_audio_playout();
        // Locked within 1ms -> ratio 1.0
        clock.record_audio_playout(1_015_500, 15_000);
        assert!(clock.av_skew_ms().abs() <= 1.0);
        assert_eq!(clock.adaptive_resample_ratio(), 1.0);
    }

    #[test]
    fn av_sync_clock_promotes_another_track_when_primary_is_removed() {
        let clock = AvSyncClock::new();
        clock.record_track_video_pts(1, 1_000_000);
        clock.record_track_video_pts(2, 1_100_000);
        clock.retain_video_tracks(&[2]);
        assert_eq!(clock.video_pts_us(), Some(1_100_000));

        clock.record_track_video_pts(2, 1_200_000);
        assert_eq!(clock.video_pts_us(), Some(1_200_000));
        clock.retain_video_tracks(&[]);
        assert_eq!(clock.video_pts_us(), None);
        clock.record_track_video_pts(3, 2_000_000);
        assert_eq!(clock.video_pts_us(), Some(2_000_000));
    }

    #[test]
    fn av_sync_clock_follows_and_retains_the_preferred_primary_track() {
        let clock = AvSyncClock::new();
        clock.record_track_video_pts(1, 1_000_000);
        clock.record_track_video_pts(2, 1_100_000);
        clock.record_track_video_pts(3, 1_200_000);

        clock.set_primary_track(3);
        assert_eq!(clock.video_pts_us(), Some(1_200_000));
        clock.retain_video_tracks_with_preference(&[2, 3], Some(3));
        assert_eq!(clock.video_pts_us(), Some(1_200_000));

        clock.record_track_video_pts(3, 1_300_000);
        assert_eq!(clock.video_pts_us(), Some(1_300_000));
        clock.retain_video_tracks_with_preference(&[2], Some(3));
        assert_eq!(clock.video_pts_us(), Some(1_100_000));

        let pending_primary = AvSyncClock::new();
        pending_primary.record_track_video_pts(1, 2_000_000);
        pending_primary.set_primary_track(3);
        assert_eq!(pending_primary.video_pts_us(), None);
        pending_primary.record_track_video_pts(3, 2_100_000);
        assert_eq!(pending_primary.video_pts_us(), Some(2_100_000));
    }

    #[test]
    fn static_video_reference_expires_and_audio_free_runs_with_wait_skip_accounting() {
        let clock = AvSyncClock::new();
        let mut player = AudioPlayer::spawn_headless(Arc::clone(&clock));
        player.stop();

        let base_pts_us = 60_000_000u64;
        for seq in 0..6u32 {
            player.push_packet(make_48khz_sine_packet(
                seq,
                base_pts_us + 100_000 + u64::from(seq) * 10_000,
                440.0,
                0.5,
            ));
        }
        clock.record_video_pts(base_pts_us);
        let mut resampler = DriftResampler::new();
        let mut out = [[0.0; 2]; 480];

        // Prime the audio clock, then verify that a fresh reference keeps the original hold.
        resampler.render_stereo(&player.shared, &clock, 48_000, None, &mut out);
        let initial_audio_pts_us = clock.audio_pts_us().expect("primed audio PTS");
        resampler.render_stereo(&player.shared, &clock, 48_000, None, &mut out);
        assert_eq!(clock.audio_pts_us(), Some(initial_audio_pts_us));
        assert_eq!(clock.stale_video_wait_skips(), 0);
        assert!(clock.adaptive_resample_ratio() < 1.0);

        // Age the reference without sleeping or opening an endpoint. Audio is 100ms ahead, so the
        // old implementation would reapply the same 100ms wait on every 10ms render block.
        let aged_timestamp_us = clock
            .monotonic_timestamp_us()
            .saturating_sub(VIDEO_REFERENCE_STALE_US + 1);
        clock
            .video_last_progress_us
            .store(aged_timestamp_us, Ordering::Release);
        assert!(clock.video_reference_is_stale());

        resampler.render_stereo(&player.shared, &clock, 48_000, None, &mut out);
        let free_running_pts_us = clock.audio_pts_us().expect("free-running audio PTS");
        assert!(free_running_pts_us > initial_audio_pts_us);
        assert_eq!(clock.stale_video_wait_skips(), 1);
        assert_eq!(clock.av_skew_ms(), 0.0);
        assert_eq!(clock.adaptive_resample_ratio(), 1.0);

        for _ in 0..3 {
            resampler.render_stereo(&player.shared, &clock, 48_000, None, &mut out);
        }
        assert!(clock.audio_pts_us().expect("advanced audio PTS") > free_running_pts_us);
        assert_eq!(clock.stale_video_wait_skips(), 4);
        assert_eq!(player.telemetry().stale_video_wait_skips, 4);

        // Re-reporting a frozen PTS does not refresh expiry; real PTS progress re-arms A/V sync.
        clock.record_video_pts(base_pts_us);
        assert!(clock.video_reference_is_stale());
        clock.record_video_pts(base_pts_us + 10_000);
        assert!(!clock.video_reference_is_stale());
        assert!(clock.av_skew_ms() > 15.0);
    }

    #[test]
    fn stale_video_reference_with_over_140ms_backlog_recovers_with_bounded_loss() {
        let clock = AvSyncClock::new();
        let mut player = AudioPlayer::spawn_headless(Arc::clone(&clock));
        player.stop();

        let base_pts_us = 60_000_000u64;
        for seq in 0..18u32 {
            player.push_packet(make_48khz_sine_packet(
                seq,
                base_pts_us + 100_000 + u64::from(seq) * 10_000,
                440.0,
                0.5,
            ));
        }
        assert_eq!(player.shared.queue.lock().total_queued_us, 180_000);
        clock.record_video_pts(base_pts_us);
        clock.record_audio_playout(base_pts_us + 100_000, 0);
        let aged_timestamp_us = clock
            .monotonic_timestamp_us()
            .saturating_sub(VIDEO_REFERENCE_STALE_US + 1);
        clock
            .video_last_progress_us
            .store(aged_timestamp_us, Ordering::Release);
        assert!(clock.video_reference_is_stale());

        let mut resampler = DriftResampler::new();
        let mut out = [[0.0; 2]; 480];
        resampler.render_stereo(&player.shared, &clock, 48_000, None, &mut out);

        // The backlog guard drops exactly the oldest 160ms, retaining packets 16 and 17 (20ms).
        // Packet 16 is rendered immediately; packet 17 remains for the next 10ms render block.
        assert_eq!(clock.hard_drops(), 1);
        assert_eq!(clock.audio_pts_us(), Some(base_pts_us + 270_000));
        assert!(player.shared.queue.lock().chunks.is_empty());
        assert_eq!(
            resampler
                .current
                .as_ref()
                .map(|chunk| chunk.start_pts_us),
            Some(base_pts_us + 270_000)
        );
        assert_eq!(player.telemetry().queued_ms, 10.0);
        assert_eq!(clock.stale_video_wait_skips(), 1);

        // The retained packet plays next: no additional mass drop and no whole-block underrun.
        resampler.render_stereo(&player.shared, &clock, 48_000, None, &mut out);
        assert_eq!(clock.hard_drops(), 1);
        assert_eq!(clock.audio_pts_us(), Some(base_pts_us + 280_000));
        assert!(resampler.current.is_none());
        assert_eq!(clock.underruns(), 0);
        assert_eq!(clock.stale_video_wait_skips(), 2);
    }

    #[test]
    fn late_and_reordered_packets_are_dropped_and_playout_pts_never_rewinds() {
        let clock = AvSyncClock::new();
        let mut player = AudioPlayer::spawn_headless(clock);
        player.stop();

        player.push_packet(make_48khz_sine_packet(2, 60_010_000, 440.0, 0.5));
        player.push_packet(make_48khz_sine_packet(1, 60_000_000, 440.0, 0.5));
        {
            let queue = player.shared.queue.lock();
            assert_eq!(queue.chunks.len(), 1);
            assert_eq!(queue.chunks[0].start_pts_us, 60_010_000);
        }

        let mut resampler = DriftResampler::new();
        let mut out = [[0.0; 2]; 480];
        resampler.render_stereo(&player.shared, &player.clock, 48_000, None, &mut out);
        let played_pts_us = player.clock.audio_pts_us().expect("played PTS");

        // A 500us rewind fits the jitter tolerance and is rendered, but cannot rewind the clock.
        player.push_packet(make_48khz_sine_packet(3, 60_009_500, 440.0, 0.5));
        assert_eq!(player.shared.queue.lock().chunks.len(), 1);
        resampler.render_stereo(&player.shared, &player.clock, 48_000, None, &mut out);
        assert_eq!(player.clock.audio_pts_us(), Some(played_pts_us));

        player.push_packet(make_48khz_sine_packet(4, 60_000_000, 440.0, 0.5));
        assert!(player.shared.queue.lock().chunks.is_empty());
        player.push_packet(make_48khz_sine_packet(5, 60_020_000, 440.0, 0.5));
        let queue = player.shared.queue.lock();
        assert_eq!(queue.chunks.len(), 1);
        assert_eq!(queue.chunks[0].start_pts_us, 60_020_000);
        drop(queue);
        assert_eq!(player.telemetry().packets_received, 3);
    }

    #[test]
    fn mute_generation_retains_pts_watermark_and_drops_delayed_old_packets() {
        let clock = AvSyncClock::new();
        let mut player = AudioPlayer::spawn_headless(clock);
        player.stop();

        player.push_packet(make_48khz_sine_packet(1, 60_000_000, 440.0, 0.5));
        player.set_muted(true);
        let mute_generation = player.shared.flush_generation.load(Ordering::Acquire);

        // The muted drain observes the old sender tail. It stays dropped but advances the watermark.
        player.push_packet(make_48khz_sine_packet(2, 60_020_000, 440.0, 0.5));
        assert!(player.shared.queue.lock().chunks.is_empty());
        player.set_muted(false);
        assert!(player.shared.flush_generation.load(Ordering::Acquire) > mute_generation);

        player.push_packet(make_48khz_sine_packet(3, 59_990_000, 440.0, 0.5));
        player.push_packet(make_48khz_sine_packet(4, 60_010_000, 440.0, 0.5));
        assert!(player.shared.queue.lock().chunks.is_empty());

        player.push_packet(make_48khz_sine_packet(5, 60_030_000, 440.0, 0.5));
        let queue = player.shared.queue.lock();
        assert_eq!(queue.chunks.len(), 1);
        assert_eq!(queue.chunks[0].start_pts_us, 60_030_000);
        drop(queue);
        assert_eq!(player.telemetry().packets_received, 2);
    }

    #[test]
    fn discard_packet_advances_pts_watermark_without_enqueueing_or_counting_received() {
        let clock = AvSyncClock::new();
        let mut player = AudioPlayer::spawn_headless(clock);
        player.stop();

        player.set_muted(true);
        player.discard_packet(&make_48khz_sine_packet(1, 60_020_000, 440.0, 0.5));
        assert!(player.shared.queue.lock().chunks.is_empty());
        assert_eq!(player.telemetry().packets_received, 0);
        player.set_muted(false);

        // The discarded packet still raised the high-water mark, so older backlog is late.
        player.push_packet(make_48khz_sine_packet(2, 60_000_000, 440.0, 0.5));
        assert!(player.shared.queue.lock().chunks.is_empty());
        // A packet newer than the discarded backlog is accepted and counted normally.
        player.push_packet(make_48khz_sine_packet(3, 60_030_000, 440.0, 0.5));
        let queue = player.shared.queue.lock();
        assert_eq!(queue.chunks.len(), 1);
        assert_eq!(queue.chunks[0].start_pts_us, 60_030_000);
        drop(queue);
        assert_eq!(player.telemetry().packets_received, 1);
    }

    #[test]
    fn audio_generation_switch_flushes_atomically_and_rejects_higher_pts_stale_packets() {
        let clock = AvSyncClock::new();
        let mut player = AudioPlayer::spawn_headless(clock);
        player.stop();
        player.clock.record_audio_playout(59_990_000, 0);
        let sync_pts_before = player.clock.audio_pts_us();
        let sync_ratio_before = player.clock.adaptive_resample_ratio();

        let mut first = make_48khz_sine_packet(1, 60_000_000, 440.0, 0.5);
        first.generation = 1;
        player.push_packet(first);
        let mut same = make_48khz_sine_packet(2, 60_010_000, 440.0, 0.5);
        same.generation = 1;
        player.push_packet(same);
        assert_eq!(player.shared.queue.lock().chunks.len(), 2);

        let flush_before = player.shared.flush_generation.load(Ordering::Acquire);
        let mut next = make_48khz_sine_packet(3, 60_020_000, 440.0, 0.5);
        next.generation = 2;
        player.push_packet(next);
        {
            let queue = player.shared.queue.lock();
            assert_eq!(queue.chunks.len(), 1, "old chunks are cleared before the new chunk");
            assert_eq!(queue.chunks[0].start_pts_us, 60_020_000);
            assert_eq!(queue.latest_packet_pts_us, Some(60_020_000));
        }
        assert!(player.shared.flush_generation.load(Ordering::Acquire) > flush_before);
        assert_eq!(player.telemetry().generation_switches, 1);
        assert_eq!(player.clock.audio_pts_us(), sync_pts_before);
        assert_eq!(player.clock.adaptive_resample_ratio(), sync_ratio_before);

        // New, old, new: the old packet has a much higher PTS but cannot raise the watermark.
        let mut stale = make_48khz_sine_packet(4, 360_000_000, 440.0, 0.5);
        stale.generation = 1;
        player.push_packet(stale.clone());
        player.discard_packet(&stale);
        {
            let queue = player.shared.queue.lock();
            assert_eq!(queue.chunks.len(), 1);
            assert_eq!(queue.latest_packet_pts_us, Some(60_020_000));
        }
        let telemetry = player.telemetry();
        assert_eq!(telemetry.packets_received, 3);
        assert_eq!(telemetry.generation_dropped_packets, 2);
        assert_eq!(telemetry.generation_switches, 1);

        let mut current = make_48khz_sine_packet(5, 60_030_000, 440.0, 0.5);
        current.generation = 2;
        player.push_packet(current);
        assert_eq!(player.shared.queue.lock().latest_packet_pts_us, Some(60_030_000));
        assert_eq!(player.telemetry().generation_switches, 1);

        // A legacy sender remains PTS-based and is not rejected merely because generation two exists.
        let legacy = make_48khz_sine_packet(6, 60_040_000, 440.0, 0.5);
        assert_eq!(legacy.generation, 0);
        player.push_packet(legacy);
        let telemetry = player.telemetry();
        assert_eq!(telemetry.packets_received, 5);
        assert_eq!(telemetry.generation_dropped_packets, 2);
        assert_eq!(telemetry.generation_switches, 1);
        assert_eq!(player.shared.queue.lock().latest_packet_pts_us, Some(60_040_000));
    }

    #[test]
    fn audio_mute_flushes_pending_and_current_chunks_without_real_endpoint() {
        let clock = AvSyncClock::new();
        let mut player = AudioPlayer::spawn_headless(clock);
        player.stop();

        let old = make_48khz_sine_packet(1, 60_000_000, 440.0, 0.5);
        let old_frames = decode_pcm_i16_to_stereo(&old.payload, old.channels);
        player.push_packet(old);
        assert_eq!(player.shared.queue.lock().chunks.len(), 1);
        player.set_muted(true);
        assert!(player.shared.queue.lock().chunks.is_empty());
        assert_eq!(player.shared.queued_us_atomic.load(Ordering::Relaxed), 0);

        let mut resampler = DriftResampler::new();
        resampler.current = Some(QueuedChunk {
            sample_rate_hz: 48_000,
            start_pts_us: 60_000_000,
            frames: old_frames,
        });
        resampler.last_pts_us = Some(60_000_000);
        let mut out = [[0.0; 2]; 16];
        resampler.render_stereo(&player.shared, &player.clock, 48_000, None, &mut out);
        assert!(resampler.current.is_none());
        assert_eq!(resampler.last_pts_us, None);
        assert_eq!(player.clock.underruns(), 0);

        player.push_packet(make_48khz_sine_packet(2, 5_000, 440.0, 0.5));
        assert!(player.shared.queue.lock().chunks.is_empty());
        player.set_muted(false);
        player.push_packet(make_48khz_sine_packet(3, 60_100_000, 440.0, 0.5));
        let queue = player.shared.queue.lock();
        assert_eq!(queue.chunks.len(), 1);
        assert_eq!(queue.chunks[0].start_pts_us, 60_100_000);
    }

    #[test]
    fn audio_mute_during_render_zeroes_the_entire_in_flight_block() {
        let clock = AvSyncClock::new();
        let mut player = AudioPlayer::spawn_headless(clock);
        player.stop();
        let player = Arc::new(player);
        player.push_packet(make_48khz_sine_packet(1, 60_000_000, 440.0, 0.5));

        let mut resampler = DriftResampler::new();
        let hook_player = Arc::clone(&player);
        resampler.test_after_frame_hook = Some(Box::new(move || hook_player.set_muted(true)));
        let mut out = [[0.0; 2]; 16];
        resampler.render_stereo(&player.shared, &player.clock, 48_000, None, &mut out);

        assert!(player.is_muted());
        assert!(out.iter().all(|frame| *frame == [0.0; 2]));
        assert!(resampler.current.is_none());
        assert_eq!(resampler.last_pts_us, None);
        assert_eq!(player.clock.underruns(), 0);
        assert_eq!(player.rms_level(), 0.0);
    }

    #[test]
    fn audio_unmute_warmup_skips_underruns_without_resetting_received_total() {
        let clock = AvSyncClock::new();
        let mut player = AudioPlayer::spawn_headless(clock);
        player.stop();
        let mut resampler = DriftResampler::new();
        let mut out = [[0.0; 2]; 960];

        player.push_packet(make_48khz_sine_packet(0, 60_000_000, 440.0, 0.5));
        resampler.render_stereo(&player.shared, &player.clock, 48_000, None, &mut out);
        assert_eq!(player.clock.underruns(), 1);
        assert_eq!(player.telemetry().packets_received, 1);

        for cycle in 1..=5u32 {
            player.set_muted(true);
            player.set_muted(false);
            let underruns_before_warmup = player.clock.underruns();
            let mut warmup = [[0.0; 2]; 16];
            resampler.render_stereo(
                &player.shared,
                &player.clock,
                48_000,
                None,
                &mut warmup,
            );
            assert_eq!(player.clock.underruns(), underruns_before_warmup);

            player.push_packet(make_48khz_sine_packet(
                cycle,
                60_100_000 + u64::from(cycle) * 10_000,
                440.0,
                0.5,
            ));
            assert_eq!(player.telemetry().packets_received, u64::from(cycle) + 1);
            resampler.render_stereo(&player.shared, &player.clock, 48_000, None, &mut out);
            assert_eq!(player.clock.underruns(), underruns_before_warmup + 1);
        }

        assert_eq!(player.telemetry().packets_received, 6);
        assert_eq!(player.clock.underruns(), 6);
    }

    fn verify_plus_35ms_skew_convergence(mut player: AudioPlayer, label: &str) {
        let clock = Arc::clone(player.clock());
        player.set_volume_percent(25);

        let init_deadline = Instant::now() + Duration::from_secs(2);
        while player.telemetry().backend == "initializing" && Instant::now() < init_deadline {
            std::thread::sleep(Duration::from_millis(2));
        }

        let audio_offset_us: u64 = 35_000;
        let base_pts_us: u64 = 1_000_000;
        let start = Instant::now();
        clock.record_video_pts(base_pts_us);
        for seq in 0..4u32 {
            let pkt_pts = base_pts_us + audio_offset_us + u64::from(seq) * 10_000;
            player.push_packet(make_48khz_sine_packet(seq, pkt_pts, 440.0, 0.5));
        }

        let mut next_seq = 4u32;
        let mut peak_initial_skew = f32::MIN;
        let mut observed_rms = 0.0f32;

        // Stream 2.25s of real-time 48kHz sine packets + video PTS updates.
        // At 0.98 adaptive drift ratio (-20ms/sec), +35ms skew converges cleanly to < 10ms!
        while next_seq < 230 {
            let target_wall = Duration::from_millis(u64::from(next_seq - 3) * 10);
            if let Some(rem) = target_wall.checked_sub(start.elapsed()) {
                std::thread::sleep(rem);
            }
            let elapsed_us = start.elapsed().as_micros() as u64;
            clock.record_video_pts(base_pts_us + elapsed_us);

            let pkt_pts = base_pts_us + audio_offset_us + u64::from(next_seq) * 10_000;
            player.push_packet(make_48khz_sine_packet(next_seq, pkt_pts, 440.0, 0.5));
            next_seq += 1;

            if clock.audio_pts_us().is_some() && next_seq <= 20 {
                peak_initial_skew = peak_initial_skew.max(clock.av_skew_ms());
            }
            observed_rms = observed_rms.max(player.rms_level());
        }

        let final_telem = player.telemetry();
        let final_skew = clock.av_skew_ms();
        println!(
            "[{label}] backend=\"{}\" peak_initial_skew={:.2}ms -> final_skew={:.2}ms ratio={:.4} rms={:.4} underruns={} drops={}",
            final_telem.backend,
            peak_initial_skew,
            final_skew,
            final_telem.resample_ratio,
            observed_rms,
            final_telem.underruns,
            final_telem.hard_drops
        );

        assert!(
            peak_initial_skew >= 15.0,
            "[{label}] expected a real positive initial A/V skew (simulated +35ms), saw {peak_initial_skew:.2}ms"
        );
        assert!(
            final_skew.abs() < 10.0,
            "[{label}] expected initial A/V skew to converge to < 10ms via adaptive drift resampling, got {final_skew:.2}ms (peak {peak_initial_skew:.2}ms)"
        );
        assert!(
            final_skew < peak_initial_skew,
            "[{label}] expected skew to decrease (peak {peak_initial_skew:.2}ms -> final {final_skew:.2}ms)"
        );
        assert!(
            observed_rms > 0.05,
            "[{label}] expected non-zero sine-wave RMS telemetry, got {observed_rms}"
        );
        player.stop();
    }

    #[test]
    fn audio_player_plays_48khz_sine_tracks_pts_and_converges_plus_35ms_av_skew_below_10ms() {
        let clock_live = AvSyncClock::new();
        verify_plus_35ms_skew_convergence(AudioPlayer::spawn(clock_live), "live-wasapi");

        let clock_headless = AvSyncClock::new();
        verify_plus_35ms_skew_convergence(
            AudioPlayer::spawn_headless(clock_headless),
            "headless-fallback",
        );
    }
}
