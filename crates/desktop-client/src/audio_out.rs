//! Low-latency Windows WASAPI Shared-Mode audio renderer, Virtual Headless Audio Sink fallback,
//! and shared [`AvSyncClock`] with ±2% adaptive linear-interpolation drift resampling.
//!
//! Keeps remote audio locked within `< 15ms` of 160Hz+ video presentation without audible pitch
//! shifts, hard-dropping stale queued audio only if lag exceeds `90ms` and applying a smooth
//! zero-cross fade on underruns.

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

/// Thread-safe shared presentation clock correlating `AudioPacket.capture_pts_us` and
/// `VideoFrame.capture_pts_us` across decoder, satellite SwapChains, and WASAPI audio threads.
pub struct AvSyncClock {
    video_pts_us: AtomicU64,
    has_video: AtomicBool,
    primary_track: AtomicU16,
    per_track_video_pts: Mutex<HashMap<u16, u64>>,
    audio_pts_us: AtomicU64,
    has_audio: AtomicBool,
    underruns: AtomicU64,
    hard_drops: AtomicU64,
}

impl Default for AvSyncClock {
    fn default() -> Self {
        Self {
            video_pts_us: AtomicU64::new(0),
            has_video: AtomicBool::new(false),
            primary_track: AtomicU16::new(u16::MAX),
            per_track_video_pts: Mutex::new(HashMap::new()),
            audio_pts_us: AtomicU64::new(0),
            has_audio: AtomicBool::new(false),
            underruns: AtomicU64::new(0),
            hard_drops: AtomicU64::new(0),
        }
    }
}

impl AvSyncClock {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Records the latest rendered primary video frame's host `capture_pts_us`.
    pub fn record_video_pts(&self, capture_pts_us: u64) {
        self.video_pts_us.store(capture_pts_us, Ordering::Release);
        self.has_video.store(true, Ordering::Release);
    }

    /// Records a rendered video frame's `capture_pts_us` for `track_id`, updating the primary A/V
    /// reference clock if `track_id` is the active/primary track.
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

    pub fn set_primary_track(&self, track_id: u16) {
        self.primary_track.store(track_id, Ordering::Relaxed);
        if let Some(&pts) = self.per_track_video_pts.lock().get(&track_id) {
            self.record_video_pts(pts);
        }
    }

    /// Records the latest audio `capture_pts_us` written into the audio endpoint, adjusted by
    /// `unplayed_endpoint_us` (derived from `IAudioClient::GetCurrentPadding()`).
    pub fn record_audio_playout(&self, written_end_pts_us: u64, unplayed_endpoint_us: u64) {
        let effective = written_end_pts_us.saturating_sub(unplayed_endpoint_us);
        self.audio_pts_us.store(effective, Ordering::Release);
        self.has_audio.store(true, Ordering::Release);
    }

    pub fn video_pts_us(&self) -> Option<u64> {
        self.has_video
            .load(Ordering::Acquire)
            .then(|| self.video_pts_us.load(Ordering::Acquire))
    }

    pub fn audio_pts_us(&self) -> Option<u64> {
        self.has_audio
            .load(Ordering::Acquire)
            .then(|| self.audio_pts_us.load(Ordering::Acquire))
    }

    /// Returns `(audio_pts_us - video_pts_us)` in milliseconds (`> 0` = audio ahead of video,
    /// `< 0` = audio lagging behind video). Returns `0.0` until both clocks have samples.
    pub fn av_skew_ms(&self) -> f32 {
        if !self.has_video.load(Ordering::Acquire) || !self.has_audio.load(Ordering::Acquire) {
            return 0.0;
        }
        let a = self.audio_pts_us.load(Ordering::Acquire) as i64;
        let v = self.video_pts_us.load(Ordering::Acquire) as i64;
        (a.saturating_sub(v)) as f32 / 1000.0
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

    pub fn reset(&self) {
        self.has_video.store(false, Ordering::Release);
        self.has_audio.store(false, Ordering::Release);
        self.video_pts_us.store(0, Ordering::Release);
        self.audio_pts_us.store(0, Ordering::Release);
        self.per_track_video_pts.lock().clear();
    }

    pub fn underruns(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    pub fn hard_drops(&self) -> u64 {
        self.hard_drops.load(Ordering::Relaxed)
    }

    fn inc_underrun(&self) {
        self.underruns.fetch_add(1, Ordering::Relaxed);
    }

    fn inc_hard_drop(&self) {
        self.hard_drops.fetch_add(1, Ordering::Relaxed);
    }
}

/// Live audio renderer telemetry for HUD & diagnostics.
#[derive(Debug, Clone)]
pub struct AudioTelemetry {
    pub backend: String,
    pub is_headless_fallback: bool,
    pub endpoint_sample_rate_hz: u32,
    pub endpoint_channels: u16,
    pub av_skew_ms: f32,
    pub resample_ratio: f32,
    pub rms_level: f32,
    pub queued_ms: f32,
    pub packets_received: u64,
    pub underruns: u64,
    pub hard_drops: u64,
}

struct QueuedChunk {
    sample_rate_hz: u32,
    start_pts_us: u64,
    /// Interleaved stereo `[L, R]` normalized float samples in `[-1.0, 1.0]`.
    frames: Vec<[f32; 2]>,
}

impl QueuedChunk {
    fn duration_us(&self) -> u64 {
        if self.sample_rate_hz == 0 {
            return 0;
        }
        (self.frames.len() as u64 * 1_000_000) / u64::from(self.sample_rate_hz)
    }
}

struct SharedAudioQueue {
    chunks: VecDeque<QueuedChunk>,
    total_queued_us: u64,
}

impl SharedAudioQueue {
    fn new() -> Self {
        Self {
            chunks: VecDeque::with_capacity(32),
            total_queued_us: 0,
        }
    }
}

struct AudioSharedState {
    queue: Mutex<SharedAudioQueue>,
    backend_name: Mutex<String>,
    is_headless: AtomicBool,
    endpoint_rate: AtomicU32,
    endpoint_channels: AtomicU16,
    volume_percent: AtomicU8,
    muted: AtomicBool,
    rms_bits: AtomicU32,
    queued_us_atomic: AtomicU64,
    packets_received: AtomicU64,
}

/// Linear-interpolation stereo resampler + A/V drift compensator owned by the audio output thread.
struct DriftResampler {
    current: Option<QueuedChunk>,
    frac_idx: f64,
    prev_sample: [f32; 2],
    last_out: [f32; 2],
    last_pts_us: Option<u64>,
    crossfade_from: Option<([f32; 2], u32)>,
}

impl DriftResampler {
    fn new() -> Self {
        Self {
            current: None,
            frac_idx: 0.0,
            prev_sample: [0.0, 0.0],
            last_out: [0.0, 0.0],
            last_pts_us: None,
            crossfade_from: None,
        }
    }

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

    /// Renders `out_frames` stereo `[L, R]` samples at `dst_rate_hz`, applying adaptive drift
    /// ratio, hard-dropping stale lag > `90ms`, and performing zero-cross fades on underruns.
    fn render_stereo(
        &mut self,
        shared: &AudioSharedState,
        clock: &AvSyncClock,
        dst_rate_hz: u32,
        endpoint_padding_frames: Option<u32>,
        out: &mut [[f32; 2]],
    ) {
        if out.is_empty() || dst_rate_hz == 0 {
            return;
        }

        // Check for >90ms lag (`av_skew_ms < -90ms` or >130ms queued jitter pileup) -> hard drop
        // stale audio down to ~20ms target with a click-free 32-sample crossfade.
        let skew_ms = clock.av_skew_ms();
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
        }

        if had_underrun && shared.packets_received.load(Ordering::Relaxed) > 0 {
            clock.inc_underrun();
        }

        let rms = (sum_sq / (out.len() as f64)).sqrt() as f32;
        shared.rms_bits.store(rms.to_bits(), Ordering::Relaxed);
        shared
            .queued_us_atomic
            .store(self.current_queued_us(shared), Ordering::Relaxed);

        if real_frames_rendered > 0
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
pub struct AudioPlayer {
    clock: Arc<AvSyncClock>,
    shared: Arc<AudioSharedState>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AudioPlayer {
    /// Spawns the audio renderer thread (trying Windows WASAPI Shared-Mode first and falling back
    /// automatically to the real-time Virtual Headless Audio Sink if no render endpoint exists).
    pub fn spawn(clock: Arc<AvSyncClock>) -> Self {
        Self::spawn_with_mode(clock, false)
    }

    /// Spawns the deterministic real-time Virtual Headless Audio Sink directly (useful on CI /
    /// headless hosts or deterministic A/V sync convergence tests).
    pub fn spawn_headless(clock: Arc<AvSyncClock>) -> Self {
        Self::spawn_with_mode(clock, true)
    }

    fn spawn_with_mode(clock: Arc<AvSyncClock>, force_headless: bool) -> Self {
        let shared = Arc::new(AudioSharedState {
            queue: Mutex::new(SharedAudioQueue::new()),
            backend_name: Mutex::new("initializing".into()),
            is_headless: AtomicBool::new(force_headless || !cfg!(windows)),
            endpoint_rate: AtomicU32::new(48_000),
            endpoint_channels: AtomicU16::new(2),
            volume_percent: AtomicU8::new(100),
            muted: AtomicBool::new(false),
            rms_bits: AtomicU32::new(0.0f32.to_bits()),
            queued_us_atomic: AtomicU64::new(0),
            packets_received: AtomicU64::new(0),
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

    /// Enqueues an incoming [`AudioPacket`] for playback.
    pub fn push_packet(&self, packet: AudioPacket) {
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
        let mut q = self.shared.queue.lock();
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

    /// Sets playback volume percentage (`0..=150`, where `100` = unity gain).
    pub fn set_volume_percent(&self, percent: u8) {
        self.shared
            .volume_percent
            .store(percent.min(150), Ordering::Relaxed);
    }

    pub fn volume_percent(&self) -> u8 {
        self.shared.volume_percent.load(Ordering::Relaxed)
    }

    pub fn set_muted(&self, muted: bool) {
        self.shared.muted.store(muted, Ordering::Relaxed);
    }

    pub fn toggle_mute(&self) -> bool {
        let prev = self.shared.muted.fetch_xor(true, Ordering::Relaxed);
        !prev
    }

    pub fn is_muted(&self) -> bool {
        self.shared.muted.load(Ordering::Relaxed)
    }

    pub fn rms_level(&self) -> f32 {
        f32::from_bits(self.shared.rms_bits.load(Ordering::Relaxed))
    }

    pub fn clock(&self) -> &Arc<AvSyncClock> {
        &self.clock
    }

    pub fn telemetry(&self) -> AudioTelemetry {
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
            underruns: self.clock.underruns(),
            hard_drops: self.clock.hard_drops(),
        }
    }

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

    const WAVE_FORMAT_PCM_TAG: u16 = 0x0001;
    const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 0x0003;
    const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;

    const SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
    const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

    #[repr(C, packed)]
    #[derive(Clone, Copy)]
    struct WaveFormatExtensibleRaw {
        format: WAVEFORMATEX,
        samples: u16,
        channel_mask: u32,
        sub_format: GUID,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum SampleEncoding {
        Float32,
        Pcm16,
        Pcm32,
    }

    struct ComThreadGuard(bool);
    impl Drop for ComThreadGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    pub fn run_wasapi_loop(
        shared: &AudioSharedState,
        clock: &AvSyncClock,
        stop: &AtomicBool,
    ) -> Result<(), String> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let _com = ComThreadGuard(hr.is_ok());
        if hr.is_err() && hr != RPC_E_CHANGED_MODE {
            return Err(format!("CoInitializeEx failed: {hr:?}"));
        }

        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                .map_err(|e| format!("CoCreateInstance(MMDeviceEnumerator): {e}"))?;
        let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
            .map_err(|e| format!("GetDefaultAudioEndpoint(eRender): {e}"))?;
        let audio_client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
            .map_err(|e| format!("IMMDevice::Activate(IAudioClient): {e}"))?;

        let mix_ptr = unsafe { audio_client.GetMixFormat() }
            .map_err(|e| format!("IAudioClient::GetMixFormat: {e}"))?;
        if mix_ptr.is_null() {
            return Err("GetMixFormat returned null".into());
        }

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

        let buffer_frames = unsafe { audio_client.GetBufferSize() }
            .map_err(|e| format!("IAudioClient::GetBufferSize: {e}"))?;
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

                match unsafe { render_client.GetBuffer(to_write) } {
                    Ok(dst_ptr) if !dst_ptr.is_null() => {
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

        unsafe {
            let _ = audio_client.Stop();
        }
        Ok(())
    }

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

        // Audio lagging behind video by -25ms -> ratio 1.02
        clock.record_audio_playout(990_000, 15_000);
        assert!((clock.av_skew_ms() - (-25.0)).abs() < 0.01);
        assert!((clock.adaptive_resample_ratio() - 1.02).abs() < 1e-4);

        // Locked within 1ms -> ratio 1.0
        clock.record_audio_playout(1_015_500, 15_000);
        assert!(clock.av_skew_ms().abs() <= 1.0);
        assert_eq!(clock.adaptive_resample_ratio(), 1.0);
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
