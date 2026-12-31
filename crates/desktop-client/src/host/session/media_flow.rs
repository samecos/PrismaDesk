#![allow(dead_code)]
// This file is mounted by both host and viewer modules; each side uses a different channel half.

//! Bounded video queues, per-track health and small-burst scheduling.
//!
//! All policy decisions use injected timestamps so load tests can simulate long sessions without
//! touching a capture device, decoder, network or wall clock.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use tokio::sync::Notify;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueLimits {
    pub max_frames: usize,
    pub max_bytes: usize,
    pub max_age: Duration,
}

/// Production host video queue limits: 4 logical frames, 64 MiB payload and 100 ms max age.
///
/// Mirrored by `host::session::HOST_VIDEO_QUEUE_LIMITS` and reused by the ten-minute
/// simulated scheduling load test so load tests exercise the real queue bounds.
pub const HOST_VIDEO_QUEUE_LIMITS: QueueLimits = QueueLimits {
    max_frames: 4,
    max_bytes: 64 * 1024 * 1024,
    max_age: Duration::from_millis(100),
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueueStats {
    pub high_water_frames: usize,
    pub high_water_bytes: usize,
    pub dropped_frames: u64,
    pub dropped_bytes: u64,
    pub expired_frames: u64,
    pub rejected_frames: u64,
    pub keyframe_jumps: u64,
}

#[derive(Debug)]
struct Entry<T> {
    id: u64,
    track_id: u16,
    value: T,
    bytes: usize,
    enqueued_at: Instant,
    is_keyframe: bool,
}

#[derive(Debug)]
pub struct BoundedVideoQueue<T> {
    limits: QueueLimits,
    /// Global arrival order provides cross-track fairness; one entry is one complete logical
    /// frame, including every Dual-NV12 substream produced for that frame.
    entries: VecDeque<Entry<T>>,
    bytes: usize,
    next_id: u64,
    /// Dependency state is independent for every track even though capacity is shared.
    needs_keyframe: BTreeMap<u16, bool>,
    stats: QueueStats,
}

impl<T> BoundedVideoQueue<T> {
    pub fn new(limits: QueueLimits) -> Self {
        assert!(limits.max_frames > 0);
        assert!(limits.max_bytes > 0);
        assert!(!limits.max_age.is_zero());
        Self {
            limits,
            entries: VecDeque::new(),
            bytes: 0,
            next_id: 1,
            needs_keyframe: BTreeMap::new(),
            stats: QueueStats::default(),
        }
    }

    pub fn push(
        &mut self,
        track_id: u16,
        value: T,
        bytes: usize,
        is_keyframe: bool,
        now: Instant,
    ) -> bool {
        self.expire(now);
        if bytes > self.limits.max_bytes {
            self.reject(track_id, bytes);
            return false;
        }
        if is_keyframe {
            // A recovery point revokes only this track's older dependency chain. Other tracks'
            // keyframes and predicted frames remain in their original global FIFO positions.
            self.clear_track_for_keyframe(track_id);
        }
        // Rejecting any frame invalidates only later predicted frames on the same track. A new
        // keyframe may still have to wait for capacity owned by other tracks; it must never evict
        // them to make room for itself.
        if (!is_keyframe && self.needs_keyframe(track_id))
            || self.entries.len() >= self.limits.max_frames
            || self.bytes.saturating_add(bytes) > self.limits.max_bytes
        {
            self.reject(track_id, bytes);
            return false;
        }
        self.needs_keyframe.insert(track_id, false);
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        self.bytes = self.bytes.saturating_add(bytes);
        self.entries.push_back(Entry {
            id,
            track_id,
            value,
            bytes,
            enqueued_at: now,
            is_keyframe,
        });
        self.stats.high_water_frames = self.stats.high_water_frames.max(self.entries.len());
        self.stats.high_water_bytes = self.stats.high_water_bytes.max(self.bytes);
        true
    }

    pub fn pop_front(&mut self, now: Instant) -> Option<T> {
        self.expire(now);
        let entry = self.entries.pop_front()?;
        self.bytes = self.bytes.saturating_sub(entry.bytes);
        Some(entry.value)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn needs_keyframe(&self, track_id: u16) -> bool {
        self.needs_keyframe.get(&track_id).copied().unwrap_or(false)
    }

    pub fn stats(&self) -> QueueStats {
        self.stats
    }

    fn front_with_id(&mut self, now: Instant) -> Option<(u64, &T)> {
        self.expire(now);
        self.entries.front().map(|entry| (entry.id, &entry.value))
    }

    fn acknowledge(&mut self, id: u64, now: Instant) -> bool {
        self.expire(now);
        if !self.entries.front().is_some_and(|entry| entry.id == id) {
            return false;
        }
        self.pop_front(now).is_some()
    }

    fn expire(&mut self, now: Instant) {
        if !self
            .entries
            .iter()
            .any(|entry| now.saturating_duration_since(entry.enqueued_at) > self.limits.max_age)
        {
            return;
        }
        // Expiry is also track-local. Once a frame ages out, drop only that track's dependent
        // suffix until an unexpired keyframe supplies a new decoding restart point.
        let mut discard_until_keyframe = BTreeMap::<u16, bool>::new();
        let entries = std::mem::take(&mut self.entries);
        for entry in entries {
            let expired = now.saturating_duration_since(entry.enqueued_at) > self.limits.max_age;
            let discarding = discard_until_keyframe
                .get(&entry.track_id)
                .copied()
                .unwrap_or(false);
            if discarding && entry.is_keyframe && !expired {
                discard_until_keyframe.insert(entry.track_id, false);
                self.entries.push_back(entry);
            } else if discarding || expired {
                discard_until_keyframe.insert(entry.track_id, true);
                self.note_dropped(entry, expired);
            } else {
                self.entries.push_back(entry);
            }
        }
        for (track_id, waiting) in discard_until_keyframe {
            if waiting {
                self.needs_keyframe.insert(track_id, true);
            }
        }
    }

    fn note_dropped(&mut self, entry: Entry<T>, expired: bool) {
        self.bytes = self.bytes.saturating_sub(entry.bytes);
        self.stats.dropped_frames = self.stats.dropped_frames.saturating_add(1);
        self.stats.dropped_bytes = self.stats.dropped_bytes.saturating_add(entry.bytes as u64);
        if expired {
            self.stats.expired_frames = self.stats.expired_frames.saturating_add(1);
        }
    }

    /// Drops every queued entry belonging to `track_id` and clears its dependency state.
    ///
    /// Used when a track is closed so stale frames can neither occupy shared queue capacity nor
    /// be delivered after the peer removed the track. Entries of other tracks stay in FIFO order.
    pub fn invalidate_track(&mut self, track_id: u16) {
        let mut dropped_frames = 0u64;
        let mut dropped_bytes = 0usize;
        let entries = std::mem::take(&mut self.entries);
        for entry in entries {
            if entry.track_id == track_id {
                dropped_frames = dropped_frames.saturating_add(1);
                dropped_bytes = dropped_bytes.saturating_add(entry.bytes);
            } else {
                self.entries.push_back(entry);
            }
        }
        self.bytes = self.bytes.saturating_sub(dropped_bytes);
        self.needs_keyframe.remove(&track_id);
        if dropped_frames > 0 {
            self.stats.dropped_frames = self.stats.dropped_frames.saturating_add(dropped_frames);
            self.stats.dropped_bytes = self
                .stats
                .dropped_bytes
                .saturating_add(dropped_bytes as u64);
        }
    }

    fn clear_track_for_keyframe(&mut self, track_id: u16) {
        let mut dropped = 0u64;
        let entries = std::mem::take(&mut self.entries);
        for entry in entries {
            if entry.track_id == track_id {
                dropped = dropped.saturating_add(1);
                self.note_dropped(entry, false);
            } else {
                self.entries.push_back(entry);
            }
        }
        if dropped > 0 {
            self.stats.keyframe_jumps = self.stats.keyframe_jumps.saturating_add(1);
        }
    }

    fn reject(&mut self, track_id: u16, bytes: usize) {
        self.needs_keyframe.insert(track_id, true);
        self.stats.dropped_frames = self.stats.dropped_frames.saturating_add(1);
        self.stats.dropped_bytes = self.stats.dropped_bytes.saturating_add(bytes as u64);
        self.stats.rejected_frames = self.stats.rejected_frames.saturating_add(1);
    }
}

#[derive(Debug)]
struct QueueState<T> {
    queue: BoundedVideoQueue<T>,
    open: bool,
}

#[derive(Debug)]
struct SharedQueue<T> {
    state: Mutex<QueueState<T>>,
    sync_wake: Condvar,
    async_wake: Notify,
}

impl<T> SharedQueue<T> {
    fn new(limits: QueueLimits) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(QueueState {
                queue: BoundedVideoQueue::new(limits),
                open: true,
            }),
            sync_wake: Condvar::new(),
            async_wake: Notify::new(),
        })
    }

    fn close(&self) {
        self.state.lock().open = false;
        self.sync_wake.notify_all();
        self.async_wake.notify_waiters();
    }

    fn invalidate_track(&self, track_id: u16) {
        self.state.lock().queue.invalidate_track(track_id);
    }
}

#[derive(Debug)]
pub struct AsyncVideoSender<T> {
    shared: Arc<SharedQueue<T>>,
}

#[derive(Debug)]
pub struct AsyncVideoReceiver<T> {
    shared: Arc<SharedQueue<T>>,
}

/// Cloneable queue control handle that invalidates a single track without closing the queue.
#[derive(Debug)]
pub struct AsyncVideoQueueInvalidator<T> {
    shared: Arc<SharedQueue<T>>,
}

impl<T> AsyncVideoQueueInvalidator<T> {
    /// Removes every queued frame of `track_id` while leaving other tracks untouched.
    pub fn invalidate_track(&self, track_id: u16) {
        self.shared.invalidate_track(track_id);
    }
}

pub fn async_video_queue<T>(limits: QueueLimits) -> (AsyncVideoSender<T>, AsyncVideoReceiver<T>) {
    let shared = SharedQueue::new(limits);
    (
        AsyncVideoSender {
            shared: Arc::clone(&shared),
        },
        AsyncVideoReceiver { shared },
    )
}

impl<T> AsyncVideoSender<T> {
    pub fn push(
        &self,
        track_id: u16,
        value: T,
        bytes: usize,
        is_keyframe: bool,
        now: Instant,
    ) -> bool {
        let accepted = {
            let mut state = self.shared.state.lock();
            state.open && state.queue.push(track_id, value, bytes, is_keyframe, now)
        };
        self.shared.async_wake.notify_one();
        accepted
    }

    pub fn stats(&self) -> QueueStats {
        self.shared.state.lock().queue.stats()
    }

    /// Creates a handle that can invalidate one track while this sender keeps the queue open.
    pub fn invalidator(&self) -> AsyncVideoQueueInvalidator<T> {
        AsyncVideoQueueInvalidator {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<T> Drop for AsyncVideoSender<T> {
    fn drop(&mut self) {
        self.shared.close();
    }
}

impl<T> AsyncVideoReceiver<T> {
    pub async fn recv(&self) -> Option<T> {
        loop {
            let notified = self.shared.async_wake.notified();
            {
                let mut state = self.shared.state.lock();
                if let Some(value) = state.queue.pop_front(Instant::now()) {
                    return Some(value);
                }
                if !state.open {
                    return None;
                }
            }
            notified.await;
        }
    }
}

impl<T> Drop for AsyncVideoReceiver<T> {
    fn drop(&mut self) {
        self.shared.close();
    }
}

#[derive(Debug)]
pub struct SyncVideoSender<T> {
    shared: Arc<SharedQueue<T>>,
}

#[derive(Debug)]
pub struct SyncVideoConsumer<T> {
    shared: Arc<SharedQueue<T>>,
}

pub fn sync_video_queue<T>(limits: QueueLimits) -> (SyncVideoSender<T>, SyncVideoConsumer<T>) {
    let shared = SharedQueue::new(limits);
    (
        SyncVideoSender {
            shared: Arc::clone(&shared),
        },
        SyncVideoConsumer { shared },
    )
}

impl<T> SyncVideoSender<T> {
    /// The viewer has one logical track; retain its original API and use track zero.
    pub fn push(&self, value: T, bytes: usize, is_keyframe: bool, now: Instant) -> bool {
        let accepted = {
            let mut state = self.shared.state.lock();
            state.open && state.queue.push(0, value, bytes, is_keyframe, now)
        };
        self.shared.sync_wake.notify_one();
        accepted
    }
}

impl<T> Drop for SyncVideoSender<T> {
    fn drop(&mut self) {
        self.shared.close();
    }
}

impl<T: Clone> SyncVideoConsumer<T> {
    pub fn front(&self, now: Instant) -> Option<(u64, T)> {
        self.shared
            .state
            .lock()
            .queue
            .front_with_id(now)
            .map(|(id, value)| (id, value.clone()))
    }

    pub fn acknowledge(&self, id: u64, now: Instant) -> bool {
        self.shared.state.lock().queue.acknowledge(id, now)
    }
}

impl<T> SyncVideoConsumer<T> {
    pub fn wait_for_work(&self, wait: Duration) -> bool {
        let mut state = self.shared.state.lock();
        if !state.open {
            return false;
        }
        // Also wait while a full decoder is backpressuring a non-empty queue. The timeout bounds
        // the delivery retry latency; producers can wake us earlier when a keyframe replaces it.
        self.shared.sync_wake.wait_for(&mut state, wait);
        state.open
    }

    /// Blocks directly on the bounded queue until a frame arrives, the queue closes, or `wait`
    /// elapses. Avoids intermediate rendezvous channels and timer-quantized polling.
    pub fn recv_timeout(&self, wait: Duration) -> Result<T, std::sync::mpsc::RecvTimeoutError> {
        let deadline = Instant::now() + wait;
        let mut state = self.shared.state.lock();
        loop {
            if let Some(value) = state.queue.pop_front(Instant::now()) {
                return Ok(value);
            }
            if !state.open {
                return Err(std::sync::mpsc::RecvTimeoutError::Disconnected);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(std::sync::mpsc::RecvTimeoutError::Timeout);
            }
            let remaining = deadline.saturating_duration_since(now);
            let wait_result = self.shared.sync_wake.wait_for(&mut state, remaining);
            if wait_result.timed_out() {
                if let Some(value) = state.queue.pop_front(Instant::now()) {
                    return Ok(value);
                }
                if !state.open {
                    return Err(std::sync::mpsc::RecvTimeoutError::Disconnected);
                }
                return Err(std::sync::mpsc::RecvTimeoutError::Timeout);
            }
        }
    }

    /// Returns the front frame immediately if present without blocking.
    pub fn try_recv(&self) -> Result<T, std::sync::mpsc::TryRecvError> {
        let mut state = self.shared.state.lock();
        if let Some(value) = state.queue.pop_front(Instant::now()) {
            Ok(value)
        } else if !state.open {
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        } else {
            Err(std::sync::mpsc::TryRecvError::Empty)
        }
    }
}

impl<T> Drop for SyncVideoConsumer<T> {
    fn drop(&mut self) {
        self.shared.close();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackHealthState {
    Healthy,
    Slow,
    Failed,
    Quarantined,
}

impl Default for TrackHealthState {
    fn default() -> Self {
        Self::Healthy
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackQuarantineReason {
    Failures,
    /// Consecutive overrun polls that produced no admitted output frame.
    Overruns,
    /// A single poll exceeded the hard cap on blocking time of the shared media thread.
    Blocking,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TrackHealthSnapshot {
    pub attempts: u64,
    pub failures: u64,
    pub consecutive_failures: u32,
    pub last_capture: Option<Duration>,
    pub max_capture: Duration,
    pub failure_rate: f64,
    pub quarantined: bool,
    /// Healthy, slow (cooling down after an overrun), failed or quarantined.
    pub state: TrackHealthState,
    /// Remaining cooldown after a latency-budget overrun; zero when not cooling.
    pub cooldown_remaining: Duration,
    /// Total capture polls whose elapsed time exceeded the per-track latency budget.
    pub overruns: u64,
    /// Consecutive overrun polls that produced no admitted output frame. Reset by any
    /// within-budget poll and by any output overrun.
    pub consecutive_no_output_overruns: u32,
    /// Why the track was quarantined, when `quarantined` is true.
    pub quarantine_reason: Option<TrackQuarantineReason>,
}

#[derive(Debug, Default)]
struct TrackHealth {
    attempts: u64,
    failures: u64,
    consecutive_failures: u32,
    last_capture: Option<Duration>,
    max_capture: Duration,
    quarantined: bool,
}

impl TrackHealth {
    fn snapshot(&self) -> TrackHealthSnapshot {
        let state = if self.quarantined {
            TrackHealthState::Quarantined
        } else if self.consecutive_failures > 0 {
            TrackHealthState::Failed
        } else {
            TrackHealthState::Healthy
        };
        TrackHealthSnapshot {
            attempts: self.attempts,
            failures: self.failures,
            consecutive_failures: self.consecutive_failures,
            last_capture: self.last_capture,
            max_capture: self.max_capture,
            failure_rate: if self.attempts == 0 {
                0.0
            } else {
                self.failures as f64 / self.attempts as f64
            },
            quarantined: self.quarantined,
            state,
            cooldown_remaining: Duration::ZERO,
            overruns: 0,
            consecutive_no_output_overruns: 0,
            quarantine_reason: self.quarantined.then_some(TrackQuarantineReason::Failures),
        }
    }
}

#[derive(Debug)]
pub struct TrackHealthBook {
    threshold: u32,
    tracks: BTreeMap<u16, TrackHealth>,
}

impl TrackHealthBook {
    pub fn new(threshold: u32) -> Self {
        assert!(threshold > 0);
        Self {
            threshold,
            tracks: BTreeMap::new(),
        }
    }

    pub fn reset(&mut self) {
        self.tracks.clear();
    }

    /// Records an idle poll without creating an attempt or clearing the real-failure streak.
    pub fn record_empty_poll(&mut self, track_id: u16, elapsed: Duration) -> TrackHealthSnapshot {
        let track = self.tracks.entry(track_id).or_default();
        track.last_capture = Some(elapsed);
        track.max_capture = track.max_capture.max(elapsed);
        track.snapshot()
    }

    pub fn record_success(&mut self, track_id: u16, elapsed: Duration) -> TrackHealthSnapshot {
        let track = self.tracks.entry(track_id).or_default();
        track.attempts = track.attempts.saturating_add(1);
        track.consecutive_failures = 0;
        track.last_capture = Some(elapsed);
        track.max_capture = track.max_capture.max(elapsed);
        track.snapshot()
    }

    pub fn record_failure(&mut self, track_id: u16, elapsed: Duration) -> TrackHealthSnapshot {
        let track = self.tracks.entry(track_id).or_default();
        track.attempts = track.attempts.saturating_add(1);
        track.failures = track.failures.saturating_add(1);
        track.consecutive_failures = track.consecutive_failures.saturating_add(1);
        track.last_capture = Some(elapsed);
        track.max_capture = track.max_capture.max(elapsed);
        if track.consecutive_failures >= self.threshold {
            track.quarantined = true;
        }
        track.snapshot()
    }

    /// Drops every health diagnostic recorded for a removed track.
    pub fn forget(&mut self, track_id: u16) {
        self.tracks.remove(&track_id);
    }

    pub fn is_quarantined(&self, track_id: u16) -> bool {
        self.tracks
            .get(&track_id)
            .is_some_and(|track| track.quarantined)
    }

    pub fn snapshot(&self, track_id: u16) -> Option<TrackHealthSnapshot> {
        self.tracks.get(&track_id).map(TrackHealth::snapshot)
    }

    pub fn track_ids(&self) -> impl Iterator<Item = u16> + '_ {
        self.tracks.keys().copied()
    }
}

/// Returns the capture wait timeout (milliseconds) used for one pollable track in one tick.
///
/// A single active track gets the full single-track budget (`period / 2`, clamped to 1..=8 ms).
/// With multiple active tracks the budget is split evenly so each track still gets at least 1 ms
/// and no stream is polled with a zero timeout. The divisor is the total active track count
/// passed by the media loop, including tracks that are cooling down, so the wait budget of the
/// remaining tracks does not drift when one track enters or leaves cooldown. Only removing a
/// track from the session changes the active count.
pub fn track_capture_timeout_ms(track_count: usize, period: Duration) -> u32 {
    let single_timeout_ms = ((period.as_millis() as u32) / 2).clamp(1, 8);
    if track_count <= 1 {
        return single_timeout_ms;
    }
    (single_timeout_ms / track_count as u32).max(1)
}

/// Extra time allowed beyond the backend wait timeout before a poll counts as an overrun.
///
/// One 60 Hz frame is the margin: hardware encode completion for a 1080p frame is normally a
/// few milliseconds, and a single capture call that runs a whole frame past its wait budget is
/// already delaying every other track on the shared media thread. The margin only controls how
/// often a slow producer enters cooldown; an overrun that still produced output never enters
/// the no-output streak or the failure budget, but a second hard-cap overrun without an
/// intervening within-budget poll still quarantines it as `Blocking`.
pub const TRACK_ENCODE_MARGIN: Duration = Duration::from_millis(16);
/// Extra margin for high-resolution (>1080p) or native 4:4:4 tracks to absorb GPU P-state wake-ups
/// (for example RTX 5070 Ti waking from P8 low-power clocks).
pub const TRACK_ENCODE_MARGIN_HIGH_RES_OR_444: Duration = Duration::from_millis(32);
/// Extra margin for high-resolution (>1080p) Dual-NV12 tracks encoding two substreams per frame.
pub const TRACK_ENCODE_MARGIN_HIGH_RES_DUAL_NV12: Duration = Duration::from_millis(48);

/// Returns the per-track encode latency margin matching resolution and chroma pipeline.
///
/// Standard 1080p 4:2:0 keeps the original `16 ms` margin; 4K/high-res or native 4:4:4 tracks use
/// `32 ms`, and high-res Dual-NV12 tracks use `48 ms`.
pub fn track_encode_margin(
    width: u32,
    height: u32,
    chroma: prismadesk_proto::ChromaFormat,
) -> Duration {
    let high_res = u64::from(width).saturating_mul(u64::from(height)) > 1920 * 1080;
    match (high_res, chroma) {
        (false, prismadesk_proto::ChromaFormat::Yuv420) => TRACK_ENCODE_MARGIN,
        (true, prismadesk_proto::ChromaFormat::Yuv444DualNv12) => {
            TRACK_ENCODE_MARGIN_HIGH_RES_DUAL_NV12
        }
        _ => TRACK_ENCODE_MARGIN_HIGH_RES_OR_444,
    }
}
/// Minimum cooldown measured in polling ticks after an overrun.
pub const SLOW_TRACK_COOLDOWN_TICKS: u32 = 32;
/// Minimum cooldown elapsed time after an overrun.
pub const SLOW_TRACK_COOLDOWN_MIN: Duration = Duration::from_millis(500);
/// Cooldown scales with the observed poll duration so a slow producer occupies at most about
/// 1/17 (~6%) of the shared media thread: `cooldown >= 16 * elapsed`.
pub const SLOW_TRACK_COOLDOWN_DURATION_FACTOR: u32 = 16;
/// Consecutive overrun polls without admitted output before a track is quarantined.
///
/// This is a deliberate trade-off, not a guarantee that encoder warm-up can never be
/// misclassified. Real asynchronous encoders (FFmpeg and Media Foundation) can return success
/// with no frame while they warm up. Warm-up polls within the latency budget are idle polls that
/// reset the streak, but three consecutive no-output polls that each exceed the soft budget
/// (even when every one stays below the hard cap) quarantine the track as `Overruns`. Output
/// returning after one or two overruns clears the streak; once the third overrun quarantines the
/// track, later output cannot lift it and the media loop removes it until a fresh Configure.
pub const SLOW_TRACK_MAX_CONSECUTIVE_NO_OUTPUT_OVERRUNS: u32 = 3;
/// A single poll longer than `max(4 ticks, 250 ms)` is past the hard cap. The first
/// hard-cap overrun of a track episode (its first poll after configuration or streaming start,
/// or its first poll after a cooldown resume) only cools once: the first poll can include
/// legitimate one-time work such as lazy DXGI binding or starting an encoder process. A second
/// hard-cap overrun before any within-budget poll quarantines as `Blocking`; any within-budget
/// poll resets the grace.
pub const SLOW_TRACK_HARD_CAP_TICKS: u32 = 4;
pub const SLOW_TRACK_HARD_CAP_MIN: Duration = Duration::from_millis(250);

/// Hard cap on one poll's blocking time of the shared media thread.
pub fn slow_track_hard_cap(period: Duration) -> Duration {
    period
        .saturating_mul(SLOW_TRACK_HARD_CAP_TICKS)
        .max(SLOW_TRACK_HARD_CAP_MIN)
}

/// Cooldown after an overrun: at least `max(32 ticks, 500 ms)` and scaled by the observed
/// duration so a slow producer's share of the media thread stays bounded.
fn slow_track_cooldown(period: Duration, elapsed: Duration) -> Duration {
    period
        .saturating_mul(SLOW_TRACK_COOLDOWN_TICKS)
        .max(SLOW_TRACK_COOLDOWN_MIN)
        .max(elapsed.saturating_mul(SLOW_TRACK_COOLDOWN_DURATION_FACTOR))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureResult {
    /// The backend produced at least one complete logical frame that was admitted for send.
    Output,
    /// The backend returned successfully but produced no admitted frame (empty or invalid poll).
    NoOutput,
    /// The encoder produced a valid logical frame but the bounded send queue rejected it
    /// (backpressure). This is neither an encode failure nor a no-output timeout: it never
    /// clears the real failure streak and never advances the no-output overrun streak.
    QueueRejected,
    /// The encoder produced a valid logical frame while its replacement Configure has not been
    /// admitted yet. The media loop re-arms the keyframe request; this consumes no failure
    /// budget and is not a backend no-output overrun.
    AdmissionPending,
    /// The backend deferred the bind retry; this does not consume the failure budget.
    RetryDeferred,
    /// A non-terminal capture/encode failure that consumes the per-track failure budget.
    Failure,
    /// A terminal error that stops the track immediately.
    Terminal,
}

/// One scheduled poll for a single track in the current tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrackPollPlan {
    pub track_id: u16,
    /// Wait timeout handed to `HostBackend::capture_and_encode`.
    pub timeout_ms: u32,
    /// Latency budget for this poll: wait timeout plus the encode margin.
    pub budget: Duration,
    /// Hard cap on this poll's blocking time. The first hard-cap overrun of an episode only
    /// cools; a second hard-cap overrun before a within-budget poll quarantines the track.
    pub hard_cap: Duration,
    /// True when this is the only active track (cooling tracks still count as active):
    /// output overruns skip cooldown so a lone producer is not throttled.
    pub single_active_track: bool,
    /// The track just left cooldown; call `force_keyframe` before polling it.
    pub resume_keyframe: bool,
}

/// Outcome of one poll, including the separate slow-track report.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrackPollReport {
    pub health: TrackHealthSnapshot,
    /// The poll exceeded `TrackPollPlan::budget`.
    pub overrun: bool,
    /// True when the track is in a cooldown window after this poll, including a completed
    /// cooldown that is still awaiting its resume poll.
    pub cooling: bool,
    /// Set when this poll caused the track to become quarantined.
    pub quarantined_now: Option<TrackQuarantineReason>,
}

#[derive(Debug, Default)]
struct TrackSchedule {
    /// `Some` from an overrun until the next completed poll clears or replaces it; kept after
    /// the deadline passes so the resume poll forces a keyframe and snapshots report Slow.
    cooldown_until: Option<Instant>,
    consecutive_no_output_overruns: u32,
    overruns: u64,
    /// One-time hard-cap grace: a hard-cap overrun consumes it and only cools once; a second
    /// hard-cap overrun before any within-budget poll quarantines as `Blocking`. Any
    /// within-budget poll resets it.
    hard_cap_grace_used: bool,
    /// Slow-track or blocking quarantine; failure-budget quarantine lives in `TrackHealthBook`.
    quarantined: Option<TrackQuarantineReason>,
}

/// Per-track media polling scheduler with injected time.
///
/// Decides which tracks are polled in a tick (healthy and not cooling), each track's wait
/// timeout and latency budget, and when a slow track may resume behind a forced keyframe.
/// Failure-budget bookkeeping remains in [`TrackHealthBook`] so cooldown and slow-track limits
/// never change attempt, failure or `RetryDeferred` accounting.
#[derive(Debug)]
pub struct TrackScheduler {
    health: TrackHealthBook,
    schedules: BTreeMap<u16, TrackSchedule>,
}

impl TrackScheduler {
    pub fn new(failure_threshold: u32) -> Self {
        Self {
            health: TrackHealthBook::new(failure_threshold),
            schedules: BTreeMap::new(),
        }
    }

    /// Clears every track's health and scheduling state for a new streaming epoch.
    pub fn reset(&mut self) {
        self.health.reset();
        self.schedules.clear();
    }

    /// Drops the polling schedule of one reconfigured track.
    pub fn clear_schedule(&mut self, track_id: u16) {
        self.schedules.remove(&track_id);
    }

    /// Drops all scheduling and health diagnostics of a track removed from the session.
    pub fn forget_track(&mut self, track_id: u16) {
        self.schedules.remove(&track_id);
        self.health.forget(track_id);
    }

    pub fn is_quarantined(&self, track_id: u16) -> bool {
        self.health.is_quarantined(track_id)
            || self
                .schedules
                .get(&track_id)
                .is_some_and(|schedule| schedule.quarantined.is_some())
    }

    /// Returns the tracks pollable at `now` using default `TRACK_ENCODE_MARGIN` for every track.
    pub fn poll_plan(
        &mut self,
        track_ids: &[u16],
        now: Instant,
        period: Duration,
    ) -> Vec<TrackPollPlan> {
        self.poll_plan_with_margins(track_ids, &BTreeMap::new(), now, period)
    }

    /// Returns the tracks pollable at `now` with per-track encode margins (for example wider
    /// budgets on 4K / 4:4:4 / Dual-NV12 tracks to avoid spurious P8 wake-up cooldowns).
    pub fn poll_plan_with_margins(
        &mut self,
        track_ids: &[u16],
        margins: &BTreeMap<u16, Duration>,
        now: Instant,
        period: Duration,
    ) -> Vec<TrackPollPlan> {
        let mut pollable = Vec::new();
        {
            let health = &self.health;
            let schedules = &mut self.schedules;
            for &track_id in track_ids {
                let schedule = schedules.entry(track_id).or_default();
                if health.is_quarantined(track_id) || schedule.quarantined.is_some() {
                    continue;
                }
                if schedule.cooldown_until.is_some_and(|until| now < until) {
                    continue;
                }
                pollable.push(track_id);
            }
        }
        // Budget uses the total active track count so cooling one track never changes the wait
        // timeout or latency budget of the remaining tracks.
        let timeout_ms = track_capture_timeout_ms(track_ids.len(), period);
        let hard_cap = slow_track_hard_cap(period);
        // A track is alone only when it is the sole active track; a cooling track still counts
        // as active, so the divisor stays stable while other tracks are cooling down.
        let single_active_track = track_ids.len() == 1;
        pollable
            .into_iter()
            .map(|track_id| {
                let margin = margins
                    .get(&track_id)
                    .copied()
                    .unwrap_or(TRACK_ENCODE_MARGIN);
                let budget = Duration::from_millis(u64::from(timeout_ms)).saturating_add(margin);
                TrackPollPlan {
                    track_id,
                    timeout_ms,
                    budget,
                    hard_cap,
                    single_active_track,
                    resume_keyframe: self
                        .schedules
                        .get(&track_id)
                        .is_some_and(|schedule| schedule.cooldown_until.is_some()),
                }
            })
            .collect()
    }

    /// Records one completed poll. `now` is the completion time and starts any cooldown.
    pub fn record_result(
        &mut self,
        track_id: u16,
        now: Instant,
        period: Duration,
        plan: &TrackPollPlan,
        result: CaptureResult,
        elapsed: Duration,
    ) -> TrackPollReport {
        let was_quarantined = self.is_quarantined(track_id);
        let overrun = elapsed > plan.budget && !matches!(result, CaptureResult::Terminal);
        // A call past the hard cap is a blocking backend call, but each track episode gets one
        // grace (initial poll or resume after cooldown) for legitimate one-time work. The grace
        // is consumed by the first hard-cap overrun and reset only by a within-budget poll.
        let hard_cap_exceeded = overrun && elapsed > plan.hard_cap;
        let health_quarantined = self.health.is_quarantined(track_id);
        let mut slow_quarantine_now = None;
        {
            let schedule = self.schedules.entry(track_id).or_default();
            if overrun && schedule.quarantined.is_none() && !health_quarantined {
                schedule.overruns = schedule.overruns.saturating_add(1);
                let blocking = hard_cap_exceeded && schedule.hard_cap_grace_used;
                if hard_cap_exceeded {
                    schedule.hard_cap_grace_used = true;
                }
                if blocking {
                    schedule.quarantined = Some(TrackQuarantineReason::Blocking);
                    schedule.cooldown_until = None;
                    slow_quarantine_now = Some(TrackQuarantineReason::Blocking);
                } else {
                    match result {
                        CaptureResult::Output
                        | CaptureResult::QueueRejected
                        | CaptureResult::AdmissionPending => {
                            // The encoder produced a valid frame even when backpressure or a
                            // pending Configure withheld it from the send queue. That is slow
                            // delivery, not a no-output backend timeout: cool the track (unless
                            // it is the sole active track) and reset the no-output streak.
                            schedule.consecutive_no_output_overruns = 0;
                            schedule.cooldown_until =
                                if plan.single_active_track && !hard_cap_exceeded {
                                    None
                                } else {
                                    Some(now + slow_track_cooldown(period, elapsed))
                                };
                        }
                        CaptureResult::NoOutput | CaptureResult::Failure => {
                            // Overruns without output form the only slow-track isolation streak.
                            // This includes async encoder warm-up polls that return success with
                            // no frame: three consecutive over-budget warm-up polls quarantine
                            // by design (see SLOW_TRACK_MAX_CONSECUTIVE_NO_OUTPUT_OVERRUNS),
                            // while a within-budget poll resets the streak.
                            schedule.consecutive_no_output_overruns =
                                schedule.consecutive_no_output_overruns.saturating_add(1);
                            if schedule.consecutive_no_output_overruns
                                >= SLOW_TRACK_MAX_CONSECUTIVE_NO_OUTPUT_OVERRUNS
                            {
                                schedule.quarantined = Some(TrackQuarantineReason::Overruns);
                                schedule.cooldown_until = None;
                                slow_quarantine_now = Some(TrackQuarantineReason::Overruns);
                            } else {
                                schedule.cooldown_until =
                                    Some(now + slow_track_cooldown(period, elapsed));
                            }
                        }
                        CaptureResult::RetryDeferred => {
                            // Deferred binds never consume the failure budget and never trigger
                            // slow-track isolation; an overrun still cools the track.
                            schedule.cooldown_until =
                                Some(now + slow_track_cooldown(period, elapsed));
                        }
                        CaptureResult::Terminal => {}
                    }
                }
            } else if !overrun && !matches!(result, CaptureResult::Terminal) {
                // Any within-budget poll resets the no-output overrun streak, cooldown and the
                // one-time hard-cap grace.
                schedule.cooldown_until = None;
                schedule.consecutive_no_output_overruns = 0;
                schedule.hard_cap_grace_used = false;
            }
        }
        match result {
            CaptureResult::Output => {
                self.health.record_success(track_id, elapsed);
            }
            CaptureResult::NoOutput
            | CaptureResult::QueueRejected
            | CaptureResult::AdmissionPending => {
                // Only an actual send-queue admission clears the real failure streak. Queue
                // backpressure and a pending replacement Configure made no send attempt and
                // must not count as encode success or as a backend no-output failure.
                self.health.record_empty_poll(track_id, elapsed);
            }
            CaptureResult::RetryDeferred | CaptureResult::Terminal => {}
            CaptureResult::Failure => {
                self.health.record_failure(track_id, elapsed);
            }
        }
        let quarantined = self.is_quarantined(track_id);
        let quarantined_now = if !was_quarantined && quarantined {
            if self.health.is_quarantined(track_id) {
                Some(TrackQuarantineReason::Failures)
            } else {
                slow_quarantine_now
            }
        } else {
            None
        };
        if quarantined_now.is_some()
            && let Some(schedule) = self.schedules.get_mut(&track_id)
        {
            schedule.cooldown_until = None;
        }
        let cooling = self
            .schedules
            .get(&track_id)
            .is_some_and(|schedule| schedule.cooldown_until.is_some());
        let health = self
            .snapshot(track_id, now)
            .expect("recorded track must have a snapshot");
        TrackPollReport {
            health,
            overrun,
            cooling,
            quarantined_now,
        }
    }

    /// Snapshot of one track, combining failure budget, slow cooldown and latency state.
    pub fn snapshot(&self, track_id: u16, now: Instant) -> Option<TrackHealthSnapshot> {
        let health = self.health.snapshot(track_id);
        let schedule = self.schedules.get(&track_id);
        if health.is_none() && schedule.is_none() {
            return None;
        }
        let mut snapshot = health.unwrap_or_default();
        let cooldown_until = schedule.and_then(|schedule| schedule.cooldown_until);
        let cooldown_remaining =
            cooldown_until.map_or(Duration::ZERO, |until| until.saturating_duration_since(now));
        let overruns = schedule.map_or(0, |schedule| schedule.overruns);
        let consecutive_no_output_overruns =
            schedule.map_or(0, |schedule| schedule.consecutive_no_output_overruns);
        let slow_quarantine = schedule.and_then(|schedule| schedule.quarantined);
        let health_quarantined = self.health.is_quarantined(track_id);
        let quarantined = health_quarantined || slow_quarantine.is_some();
        snapshot.quarantined = quarantined;
        snapshot.overruns = overruns;
        snapshot.consecutive_no_output_overruns = consecutive_no_output_overruns;
        snapshot.cooldown_remaining = if quarantined {
            Duration::ZERO
        } else {
            cooldown_remaining
        };
        snapshot.state = if quarantined {
            TrackHealthState::Quarantined
        } else if cooldown_until.is_some() {
            // Cooling down, or cooldown expired while the resume poll (which forces a keyframe)
            // is still pending: report Slow rather than Healthy until a poll completes.
            TrackHealthState::Slow
        } else if snapshot.consecutive_failures > 0 {
            TrackHealthState::Failed
        } else {
            TrackHealthState::Healthy
        };
        snapshot.quarantine_reason = if health_quarantined {
            Some(TrackQuarantineReason::Failures)
        } else {
            slow_quarantine
        };
        Some(snapshot)
    }

    /// Snapshots of every tracked track keyed by id.
    pub fn snapshots(&self, now: Instant) -> BTreeMap<u16, TrackHealthSnapshot> {
        self.health
            .track_ids()
            .chain(self.schedules.keys().copied())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter_map(|track_id| {
                self.snapshot(track_id, now)
                    .map(|snapshot| (track_id, snapshot))
            })
            .collect()
    }
}

/// Human-readable quarantine reason for a track that exhausted its slow-track budget or blocked
/// the shared media thread beyond the hard cap.
pub fn overrun_quarantine_message(
    report: &TrackPollReport,
    plan: &TrackPollPlan,
    elapsed: Duration,
) -> String {
    match report.quarantined_now.or(report.health.quarantine_reason) {
        Some(TrackQuarantineReason::Blocking) => format!(
            "capture/encode exceeded the per-track latency budget by blocking the media thread beyond the hard cap: {} ms > {} ms (budget {} ms)",
            elapsed.as_millis(),
            plan.hard_cap.as_millis(),
            plan.budget.as_millis()
        ),
        Some(TrackQuarantineReason::Overruns) => format!(
            "capture/encode exceeded the per-track latency budget without output: {} consecutive no-output overruns, last {} ms > {} ms (hard cap {} ms)",
            report.health.consecutive_no_output_overruns,
            elapsed.as_millis(),
            plan.budget.as_millis(),
            plan.hard_cap.as_millis()
        ),
        _ => format!(
            "capture/encode exceeded the per-track latency budget without output: last {} ms > {} ms (hard cap {} ms)",
            elapsed.as_millis(),
            plan.budget.as_millis(),
            plan.hard_cap.as_millis()
        ),
    }
}

pub const VIDEO_SHARD_BURST: usize = 8;

pub fn video_burst_range(offset: usize, total: usize) -> Option<(usize, usize)> {
    if offset >= total {
        return None;
    }
    let end = offset.saturating_add(VIDEO_SHARD_BURST).min(total);
    Some((offset, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> QueueLimits {
        QueueLimits {
            max_frames: 2,
            max_bytes: 8,
            max_age: Duration::from_millis(20),
        }
    }

    #[test]
    fn s04_queue_enforces_frame_and_byte_limits_then_restarts_at_keyframe() {
        let t0 = Instant::now();
        let mut queue = BoundedVideoQueue::new(limits());
        assert!(queue.push(1, 1, 4, true, t0));
        assert!(queue.push(1, 2, 4, false, t0 + Duration::from_millis(1)));
        assert!(!queue.push(1, 3, 1, false, t0 + Duration::from_millis(2)));
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.bytes(), 8);
        assert!(queue.needs_keyframe(1));
        assert!(!queue.push(1, 4, 1, false, t0 + Duration::from_millis(3)));
        assert!(queue.push(1, 5, 4, true, t0 + Duration::from_millis(4)));
        assert_eq!(queue.pop_front(t0 + Duration::from_millis(4)), Some(5));
        assert_eq!(queue.stats().high_water_frames, 2);
        assert_eq!(queue.stats().high_water_bytes, 8);
        assert!(queue.stats().keyframe_jumps >= 1);
    }

    #[test]
    fn s04_keyframe_jump_isolated_to_its_track_in_shared_queue() {
        let t0 = Instant::now();
        let mut queue = BoundedVideoQueue::new(QueueLimits {
            max_frames: 4,
            max_bytes: 64,
            max_age: Duration::from_millis(20),
        });
        assert!(queue.push(1, "a-key-old", 4, true, t0));
        assert!(queue.push(1, "a-predicted", 4, false, t0));
        assert!(queue.push(2, "b-key", 4, true, t0));
        assert!(queue.push(2, "b-predicted", 4, false, t0));
        assert!(queue.push(1, "a-key-new", 4, true, t0));
        assert!(!queue.needs_keyframe(2));
        assert_eq!(queue.pop_front(t0), Some("b-key"));
        assert_eq!(queue.pop_front(t0), Some("b-predicted"));
        assert_eq!(queue.pop_front(t0), Some("a-key-new"));
        assert!(queue.is_empty());
    }

    #[test]
    fn s04_age_expiry_discards_dependent_suffix_until_keyframe() {
        let t0 = Instant::now();
        let mut queue = BoundedVideoQueue::new(QueueLimits {
            max_frames: 4,
            max_bytes: 64,
            max_age: Duration::from_millis(5),
        });
        assert!(queue.push(1, 1, 4, true, t0));
        assert!(queue.push(1, 2, 4, false, t0 + Duration::from_millis(1)));
        assert!(queue.push(1, 3, 4, false, t0 + Duration::from_millis(2)));
        assert_eq!(queue.pop_front(t0 + Duration::from_millis(8)), None);
        assert!(queue.needs_keyframe(1));
        assert_eq!(queue.stats().expired_frames, 3);
        assert!(!queue.push(1, 4, 4, false, t0 + Duration::from_millis(9)));
        assert!(queue.push(1, 5, 4, true, t0 + Duration::from_millis(10)));
        assert_eq!(queue.pop_front(t0 + Duration::from_millis(10)), Some(5));
    }

    #[test]
    fn s04_age_expiry_does_not_drop_a_healthy_track() {
        let t0 = Instant::now();
        let mut queue = BoundedVideoQueue::new(QueueLimits {
            max_frames: 4,
            max_bytes: 64,
            max_age: Duration::from_millis(5),
        });
        assert!(queue.push(1, "stale-key", 4, true, t0));
        assert!(queue.push(2, "healthy-key", 4, true, t0 + Duration::from_millis(3)));
        assert_eq!(
            queue.pop_front(t0 + Duration::from_millis(8)),
            Some("healthy-key")
        );
        assert!(queue.needs_keyframe(1));
        assert!(!queue.needs_keyframe(2));
    }

    #[test]
    fn s04_dual_nv12_logical_frame_enqueues_and_expires_atomically() {
        let t0 = Instant::now();
        let mut queue = BoundedVideoQueue::new(QueueLimits {
            max_frames: 4,
            max_bytes: 64,
            max_age: Duration::from_millis(5),
        });
        let keyframe = vec![(0, "luma-key"), (1, "chroma-key")];
        assert!(queue.push(7, keyframe, 8, true, t0));
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.bytes(), 8);
        let predicted = vec![(0, "luma-p"), (1, "chroma-p")];
        assert!(queue.push(7, predicted, 8, false, t0 + Duration::from_millis(1)));
        assert!(queue.push(
            8,
            vec![(2, "other-track")],
            4,
            true,
            t0 + Duration::from_millis(3)
        ));
        assert_eq!(
            queue.pop_front(t0 + Duration::from_millis(8)),
            Some(vec![(2, "other-track")])
        );
        assert!(queue.is_empty());
        assert_eq!(queue.stats().expired_frames, 2);
        assert!(queue.needs_keyframe(7));
        assert!(!queue.needs_keyframe(8));
    }

    #[test]
    fn s04_byte_budget_is_independent_of_frame_budget() {
        let t0 = Instant::now();
        let mut queue = BoundedVideoQueue::new(QueueLimits {
            max_frames: 4,
            max_bytes: 8,
            max_age: Duration::from_millis(20),
        });
        assert!(queue.push(1, 1, 5, true, t0));
        assert!(!queue.push(1, 2, 4, false, t0));
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.bytes(), 5);
        assert!(!queue.push(1, 3, 9, true, t0));
        assert!(queue.push(1, 4, 8, true, t0));
        assert_eq!(queue.stats().high_water_bytes, 8);
    }

    #[test]
    fn s04_invalidating_one_track_preserves_other_tracks_in_shared_queue() {
        let t0 = Instant::now();
        let mut queue = BoundedVideoQueue::new(QueueLimits {
            max_frames: 4,
            max_bytes: 64,
            max_age: Duration::from_millis(20),
        });
        assert!(queue.push(1, "old-1a", 4, true, t0));
        assert!(queue.push(2, "healthy-2", 4, true, t0));
        assert!(queue.push(1, "old-1b", 4, false, t0));
        queue.invalidate_track(1);
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.bytes(), 4);
        assert_eq!(queue.stats().dropped_frames, 2);
        assert_eq!(queue.stats().dropped_bytes, 8);
        assert!(!queue.needs_keyframe(1));
        assert_eq!(queue.pop_front(t0), Some("healthy-2"));
        assert!(queue.is_empty());
    }

    #[tokio::test]
    async fn s04_async_queue_jumps_to_keyframe_and_closes_after_drain() {
        let limits = QueueLimits {
            max_frames: 2,
            max_bytes: 8,
            max_age: Duration::from_secs(1),
        };
        let (tx, rx) = async_video_queue(limits);
        let t0 = Instant::now();
        assert!(tx.push(1, 1, 4, true, t0));
        assert!(tx.push(1, 2, 4, false, t0));
        assert!(!tx.push(1, 3, 4, false, t0));
        assert!(tx.push(1, 4, 4, true, t0));
        assert_eq!(rx.recv().await, Some(4));
        assert_eq!(tx.stats().high_water_frames, 2);
        assert_eq!(tx.stats().high_water_bytes, 8);
        drop(tx);
        assert_eq!(rx.recv().await, None);
    }

    #[test]
    fn s04_track_failures_are_isolated_and_report_rates_and_deadlines() {
        let mut health = TrackHealthBook::new(2);
        health.record_success(60, Duration::from_millis(3));
        let first = health.record_failure(144, Duration::from_millis(25));
        assert!(!first.quarantined);
        let second = health.record_failure(144, Duration::from_millis(30));
        assert!(second.quarantined);
        assert_eq!(second.consecutive_failures, 2);
        assert_eq!(second.failure_rate, 1.0);
        assert_eq!(second.max_capture, Duration::from_millis(30));
        let healthy = health.record_success(60, Duration::from_millis(4));
        assert!(!healthy.quarantined);
        assert_eq!(healthy.consecutive_failures, 0);
        assert_eq!(healthy.failures, 0);
        assert!(health.is_quarantined(144));
        assert!(!health.is_quarantined(60));
    }

    #[test]
    fn s04_real_failure_budget_ignores_empty_polls_until_exact_threshold() {
        let mut health = TrackHealthBook::new(60);
        for attempt in 1..=60 {
            let failure = health.record_failure(9, Duration::from_millis(2));
            assert_eq!(failure.consecutive_failures, attempt);
            assert_eq!(failure.quarantined, attempt == 60);
            let empty = health.record_empty_poll(9, Duration::from_millis(1));
            assert_eq!(empty.consecutive_failures, attempt);
            assert_eq!(empty.failures, u64::from(attempt));
            assert_eq!(empty.attempts, u64::from(attempt));
            assert_eq!(empty.quarantined, attempt == 60);
        }
        let success = health.record_success(9, Duration::from_millis(3));
        assert_eq!(success.consecutive_failures, 0);
        assert_eq!(success.attempts, 61);
    }

    #[test]
    fn s04_scheduler_budget_cools_overrun_track_and_forces_keyframe_on_resume() {
        let t0 = Instant::now();
        let period = Duration::from_micros(1_000_000 / 144);
        let mut scheduler = TrackScheduler::new(60);
        let plans = scheduler.poll_plan(&[60, 144], t0, period);
        assert_eq!(plans.len(), 2);
        assert!(plans.iter().all(|plan| plan.timeout_ms == 1));
        assert!(plans.iter().all(|plan| !plan.resume_keyframe));
        assert!(
            plans
                .iter()
                .all(|plan| plan.hard_cap == Duration::from_millis(250))
        );
        assert_eq!(
            plans[0].budget,
            Duration::from_millis(1) + TRACK_ENCODE_MARGIN
        );
        let plan = plans[1];
        // Exactly at the budget is not an overrun; a poll past it starts the cooldown.
        let at_budget = scheduler.record_result(
            144,
            t0 + plan.budget,
            period,
            &plan,
            CaptureResult::NoOutput,
            plan.budget,
        );
        assert!(!at_budget.overrun);
        assert!(!at_budget.cooling);
        assert_eq!(at_budget.health.state, TrackHealthState::Healthy);

        let over = Duration::from_millis(30);
        let started_at = t0 + plan.budget + Duration::from_millis(1);
        let cooled =
            scheduler.record_result(144, started_at, period, &plan, CaptureResult::Output, over);
        assert!(cooled.overrun);
        assert!(cooled.cooling);
        assert_eq!(cooled.health.state, TrackHealthState::Slow);
        assert_eq!(cooled.health.overruns, 1);
        assert_eq!(
            cooled.health.consecutive_no_output_overruns, 0,
            "an overrun that produced output must not enter the isolation streak"
        );
        assert_eq!(cooled.health.last_capture, Some(over));
        assert_eq!(cooled.health.max_capture, over);
        assert_eq!(
            cooled.health.cooldown_remaining,
            Duration::from_millis(500),
            "32 ticks at 144 Hz is 222 ms, so the 500 ms floor wins"
        );
        assert!(!cooled.health.quarantined);
        assert_eq!(cooled.health.failures, 0);
        assert_eq!(cooled.health.attempts, 1);

        let cooldown_until = started_at + Duration::from_millis(500);
        let cooling_now = started_at + Duration::from_millis(10);
        let plans = scheduler.poll_plan(&[60, 144], cooling_now, period);
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].track_id, 60);
        assert_eq!(
            plans[0].timeout_ms, 1,
            "a cooling track stays in the active divisor so the healthy budget does not drift"
        );
        assert_eq!(
            plans[0].budget,
            Duration::from_millis(1) + TRACK_ENCODE_MARGIN
        );
        assert_eq!(
            scheduler.poll_plan(&[60], cooling_now, period)[0].timeout_ms,
            3,
            "only removing a track from the active set changes the wait share"
        );
        let snapshot = scheduler
            .snapshot(144, cooling_now)
            .expect("slow track report");
        assert_eq!(snapshot.state, TrackHealthState::Slow);
        assert_eq!(snapshot.cooldown_remaining, Duration::from_millis(490));

        assert!(
            scheduler
                .poll_plan(
                    &[60, 144],
                    cooldown_until - Duration::from_millis(1),
                    period
                )
                .iter()
                .all(|plan| plan.track_id != 144)
        );
        // Between cooldown expiry and the resume poll the track is still Slow, not Healthy.
        let awaiting_resume = scheduler
            .snapshot(144, cooldown_until)
            .expect("awaiting-resume report");
        assert_eq!(awaiting_resume.state, TrackHealthState::Slow);
        assert_eq!(awaiting_resume.cooldown_remaining, Duration::ZERO);
        let resumed = scheduler.poll_plan(&[60, 144], cooldown_until, period);
        let resumed_plan = resumed
            .iter()
            .copied()
            .find(|plan| plan.track_id == 144)
            .expect("cooled track resumes after cooldown");
        assert!(resumed_plan.resume_keyframe);
        let recovered = scheduler.record_result(
            144,
            cooldown_until + Duration::from_millis(2),
            period,
            &resumed_plan,
            CaptureResult::Output,
            Duration::from_millis(2),
        );
        assert!(!recovered.overrun);
        assert!(!recovered.cooling);
        assert_eq!(recovered.health.state, TrackHealthState::Healthy);
        assert_eq!(recovered.health.cooldown_remaining, Duration::ZERO);
        assert_eq!(recovered.health.overruns, 1);
        assert_eq!(recovered.health.consecutive_no_output_overruns, 0);
        let next = scheduler.poll_plan(
            &[60, 144],
            cooldown_until + Duration::from_millis(3),
            period,
        );
        assert_eq!(next.len(), 2);
        assert!(
            next.iter()
                .find(|plan| plan.track_id == 144)
                .is_some_and(|plan| !plan.resume_keyframe)
        );
    }

    #[test]
    fn s04_scheduler_cooldown_is_at_least_32_ticks_and_500ms() {
        let t0 = Instant::now();
        let slow_period = Duration::from_micros(1_000_000 / 15);
        let mut scheduler = TrackScheduler::new(60);
        let plan = scheduler.poll_plan(&[1], t0, slow_period)[0];
        assert_eq!(plan.timeout_ms, 8);
        assert_eq!(plan.budget, Duration::from_millis(8) + TRACK_ENCODE_MARGIN);
        assert_eq!(
            plan.hard_cap,
            Duration::from_micros(266_664),
            "4 ticks at 15 Hz exceeds the 250 ms floor"
        );
        let started = t0 + Duration::from_millis(1);
        let report = scheduler.record_result(
            1,
            started,
            slow_period,
            &plan,
            CaptureResult::NoOutput,
            Duration::from_millis(30),
        );
        assert!(report.overrun);
        assert!(report.cooling);
        let expected = slow_period.saturating_mul(SLOW_TRACK_COOLDOWN_TICKS);
        assert!(expected >= Duration::from_millis(500));
        assert!(
            expected > Duration::from_millis(30) * SLOW_TRACK_COOLDOWN_DURATION_FACTOR,
            "the 32-tick floor wins over the duration-scaled cooldown here"
        );
        assert_eq!(report.health.cooldown_remaining, expected);
        assert_eq!(report.health.state, TrackHealthState::Slow);
        let just_before = started + expected - Duration::from_micros(1);
        assert_eq!(
            scheduler.snapshot(1, just_before).unwrap().state,
            TrackHealthState::Slow
        );
        assert!(
            scheduler
                .poll_plan(&[1], just_before, slow_period)
                .is_empty()
        );
        let at_expiry = started + expected;
        let pending = scheduler.snapshot(1, at_expiry).unwrap();
        assert_eq!(pending.state, TrackHealthState::Slow);
        assert_eq!(pending.cooldown_remaining, Duration::ZERO);
        let resumed = scheduler.poll_plan(&[1], at_expiry, slow_period);
        assert_eq!(resumed.len(), 1);
        assert!(resumed[0].resume_keyframe);
    }

    #[test]
    fn s04_slow_output_track_cools_adaptively_and_is_never_quarantined() {
        let t0 = Instant::now();
        let period = Duration::from_micros(1_000_000 / 144);
        let mut scheduler = TrackScheduler::new(60);
        let mut now = t0;
        // Two active tracks: with a healthy peer present an output overrun must still cool the
        // slow track to protect the peer.
        let mut plan = scheduler.poll_plan(&[7, 8], now, period)[0];
        assert_eq!(plan.track_id, 7);
        assert!(!plan.single_active_track);
        assert_eq!(plan.budget, Duration::from_millis(1) + TRACK_ENCODE_MARGIN);
        // A 30 ms producer overruns the 17 ms budget on every poll; five cycles must keep it
        // Slow without ever entering the quarantine path.
        for cycle in 1..=5u64 {
            let finished = now + Duration::from_millis(30);
            let report = scheduler.record_result(
                7,
                finished,
                period,
                &plan,
                CaptureResult::Output,
                Duration::from_millis(30),
            );
            assert!(report.overrun);
            assert!(report.cooling);
            assert_eq!(report.health.state, TrackHealthState::Slow);
            assert_eq!(report.health.overruns, cycle);
            assert_eq!(report.health.consecutive_no_output_overruns, 0);
            assert_eq!(report.health.attempts, cycle);
            assert_eq!(report.health.failures, 0);
            assert_eq!(report.health.consecutive_failures, 0);
            assert!(!report.health.quarantined);
            assert_eq!(report.health.quarantine_reason, None);
            assert_eq!(report.quarantined_now, None);
            assert_eq!(report.health.last_capture, Some(Duration::from_millis(30)));
            assert_eq!(report.health.max_capture, Duration::from_millis(30));
            assert_eq!(report.health.cooldown_remaining, Duration::from_millis(500));
            let resume_at = finished + Duration::from_millis(500);
            let pending = scheduler.snapshot(7, resume_at).unwrap();
            assert_eq!(pending.state, TrackHealthState::Slow);
            assert_eq!(pending.cooldown_remaining, Duration::ZERO);
            let resumed = scheduler.poll_plan(&[7, 8], resume_at, period);
            assert_eq!(resumed.len(), 2);
            let resumed_plan = resumed
                .iter()
                .copied()
                .find(|plan| plan.track_id == 7)
                .expect("slow track resumes after cooldown");
            assert!(resumed_plan.resume_keyframe);
            plan = resumed_plan;
            now = resume_at;
        }
        // 20 ms still exceeds the 19 ms budget and uses the 500 ms floor.
        let finished = now + Duration::from_millis(20);
        let report = scheduler.record_result(
            7,
            finished,
            period,
            &plan,
            CaptureResult::Output,
            Duration::from_millis(20),
        );
        assert!(report.overrun);
        assert_eq!(report.health.cooldown_remaining, Duration::from_millis(500));
        assert_eq!(report.health.overruns, 6);
        assert!(!report.health.quarantined);
        now = finished + Duration::from_millis(500);
        plan = scheduler.poll_plan(&[7, 8], now, period)[0];
        // 40 ms scales the cooldown to 640 ms (16x the observed duration) beyond the floor.
        let finished = now + Duration::from_millis(40);
        let report = scheduler.record_result(
            7,
            finished,
            period,
            &plan,
            CaptureResult::Output,
            Duration::from_millis(40),
        );
        assert_eq!(report.health.cooldown_remaining, Duration::from_millis(640));
        assert_eq!(report.health.state, TrackHealthState::Slow);
        assert!(!report.health.quarantined);
        now = finished + Duration::from_millis(640);
        plan = scheduler.poll_plan(&[7, 8], now, period)[0];
        // 100 ms scales to 1.6 s so the track's media-thread share stays ~1/17.
        let finished = now + Duration::from_millis(100);
        let report = scheduler.record_result(
            7,
            finished,
            period,
            &plan,
            CaptureResult::Output,
            Duration::from_millis(100),
        );
        assert_eq!(
            report.health.cooldown_remaining,
            Duration::from_millis(1600)
        );
        assert_eq!(report.health.max_capture, Duration::from_millis(100));
        assert!(!report.health.quarantined);
        now = finished + Duration::from_millis(1600);
        plan = scheduler.poll_plan(&[7, 8], now, period)[0];
        assert!(plan.resume_keyframe);
        let recovered = scheduler.record_result(
            7,
            now + Duration::from_millis(2),
            period,
            &plan,
            CaptureResult::Output,
            Duration::from_millis(2),
        );
        assert!(!recovered.overrun);
        assert_eq!(recovered.health.state, TrackHealthState::Healthy);
        assert_eq!(recovered.health.overruns, 8);
        assert_eq!(recovered.health.attempts, 9);
        assert!(!scheduler.is_quarantined(7));
    }

    #[test]
    fn s04_no_output_overruns_quarantine_only_after_streak_and_reset_on_recovery() {
        fn resume(
            scheduler: &mut TrackScheduler,
            track_id: u16,
            finished: Instant,
            period: Duration,
        ) -> (TrackPollPlan, Instant) {
            let snapshot = scheduler
                .snapshot(track_id, finished)
                .expect("track snapshot");
            let resume_at = finished + snapshot.cooldown_remaining;
            let pending = scheduler.snapshot(track_id, resume_at).unwrap();
            assert_eq!(pending.state, TrackHealthState::Slow);
            assert_eq!(pending.cooldown_remaining, Duration::ZERO);
            let plans = scheduler.poll_plan(&[track_id], resume_at, period);
            assert_eq!(plans.len(), 1);
            assert!(plans[0].resume_keyframe);
            (plans[0], resume_at)
        }

        let t0 = Instant::now();
        let period = Duration::from_micros(1_000_000 / 144);
        let mut scheduler = TrackScheduler::new(60);
        let plan = scheduler.poll_plan(&[9], t0, period)[0];
        let finished = t0 + Duration::from_millis(30);
        let report = scheduler.record_result(
            9,
            finished,
            period,
            &plan,
            CaptureResult::NoOutput,
            Duration::from_millis(30),
        );
        assert!(report.overrun);
        assert!(report.cooling);
        assert_eq!(report.health.state, TrackHealthState::Slow);
        assert_eq!(report.health.consecutive_no_output_overruns, 1);
        assert_eq!(report.health.attempts, 0);
        assert_eq!(report.health.failures, 0);
        assert!(!report.health.quarantined);

        let (plan, at) = resume(&mut scheduler, 9, finished, period);
        let finished = at + Duration::from_millis(30);
        let report = scheduler.record_result(
            9,
            finished,
            period,
            &plan,
            CaptureResult::NoOutput,
            Duration::from_millis(30),
        );
        assert_eq!(report.health.consecutive_no_output_overruns, 2);
        assert_eq!(report.health.overruns, 2);
        assert_eq!(report.health.state, TrackHealthState::Slow);
        assert!(!report.health.quarantined);

        // Any within-budget poll resets the streak, including an empty poll.
        let (plan, at) = resume(&mut scheduler, 9, finished, period);
        let finished = at + Duration::from_millis(2);
        let report = scheduler.record_result(
            9,
            finished,
            period,
            &plan,
            CaptureResult::NoOutput,
            Duration::from_millis(2),
        );
        assert!(!report.overrun);
        assert!(!report.cooling);
        assert_eq!(report.health.state, TrackHealthState::Healthy);
        assert_eq!(report.health.consecutive_no_output_overruns, 0);
        assert_eq!(report.health.overruns, 2);
        assert_eq!(report.health.attempts, 0);
        assert_eq!(report.health.failures, 0);

        let plan = scheduler.poll_plan(&[9], finished, period)[0];
        assert!(!plan.resume_keyframe);
        let finished = finished + Duration::from_millis(30);
        let report = scheduler.record_result(
            9,
            finished,
            period,
            &plan,
            CaptureResult::NoOutput,
            Duration::from_millis(30),
        );
        assert_eq!(report.health.consecutive_no_output_overruns, 1);
        assert_eq!(report.health.overruns, 3);
        assert_eq!(report.health.state, TrackHealthState::Slow);
        assert!(!report.health.quarantined);

        // An output overrun resets the no-output streak as well. A lone active track is not
        // cooled for an output overrun, so its next poll is immediate and not a keyframe resume.
        let (plan, at) = resume(&mut scheduler, 9, finished, period);
        let finished = at + Duration::from_millis(30);
        let report = scheduler.record_result(
            9,
            finished,
            period,
            &plan,
            CaptureResult::Output,
            Duration::from_millis(30),
        );
        assert!(report.overrun);
        assert!(!report.cooling);
        assert_eq!(report.health.cooldown_remaining, Duration::ZERO);
        assert_eq!(report.health.consecutive_no_output_overruns, 0);
        assert_eq!(report.health.overruns, 4);
        assert_eq!(report.health.attempts, 1);
        assert_eq!(report.health.state, TrackHealthState::Healthy);
        assert!(!report.health.quarantined);

        let plan = scheduler.poll_plan(&[9], finished, period)[0];
        assert!(!plan.resume_keyframe);
        let finished = finished + Duration::from_millis(30);
        let report = scheduler.record_result(
            9,
            finished,
            period,
            &plan,
            CaptureResult::NoOutput,
            Duration::from_millis(30),
        );
        assert_eq!(report.health.consecutive_no_output_overruns, 1);
        assert!(!report.health.quarantined);
        let (plan, at) = resume(&mut scheduler, 9, finished, period);
        let finished = at + Duration::from_millis(30);
        let report = scheduler.record_result(
            9,
            finished,
            period,
            &plan,
            CaptureResult::NoOutput,
            Duration::from_millis(30),
        );
        assert_eq!(report.health.consecutive_no_output_overruns, 2);
        assert_eq!(report.health.overruns, 6);
        assert!(!report.health.quarantined);
        assert_eq!(report.quarantined_now, None);
        let (plan, at) = resume(&mut scheduler, 9, finished, period);
        let finished = at + Duration::from_millis(30);
        let report = scheduler.record_result(
            9,
            finished,
            period,
            &plan,
            CaptureResult::NoOutput,
            Duration::from_millis(30),
        );
        assert!(report.overrun);
        assert!(!report.cooling);
        assert_eq!(report.health.overruns, 7);
        assert_eq!(report.health.consecutive_no_output_overruns, 3);
        assert_eq!(report.health.state, TrackHealthState::Quarantined);
        assert_eq!(
            report.health.quarantine_reason,
            Some(TrackQuarantineReason::Overruns)
        );
        assert_eq!(
            report.quarantined_now,
            Some(TrackQuarantineReason::Overruns)
        );
        assert_eq!(report.health.cooldown_remaining, Duration::ZERO);
        assert_eq!(report.health.attempts, 1);
        assert_eq!(report.health.failures, 0);
        assert_eq!(report.health.consecutive_failures, 0);
        assert!(report.health.quarantined);
        let message = overrun_quarantine_message(&report, &plan, Duration::from_millis(30));
        assert!(message.contains("latency budget"), "{message}");
        assert!(message.contains("without output"), "{message}");
        assert!(
            message.contains("3 consecutive no-output overruns"),
            "{message}"
        );
        assert!(scheduler.is_quarantined(9));
        assert!(
            scheduler
                .poll_plan(&[9], finished + Duration::from_secs(1), period)
                .is_empty()
        );
        // Removing a quarantined track clears both its schedule and health diagnostics.
        scheduler.forget_track(9);
        assert!(!scheduler.is_quarantined(9));
        assert!(
            scheduler
                .snapshot(9, finished + Duration::from_secs(1))
                .is_none()
        );
        assert!(
            scheduler
                .snapshots(finished + Duration::from_secs(1))
                .is_empty()
        );
    }

    #[test]
    fn s04_scheduler_cooldown_preserves_failure_budget_and_retry_deferred_semantics() {
        let t0 = Instant::now();
        let period = Duration::from_micros(1_000_000 / 144);
        let mut scheduler = TrackScheduler::new(2);
        let plan = scheduler.poll_plan(&[9], t0, period)[0];
        let first = scheduler.record_result(
            9,
            t0,
            period,
            &plan,
            CaptureResult::Failure,
            Duration::from_millis(2),
        );
        assert_eq!(first.health.state, TrackHealthState::Failed);
        assert_eq!(first.health.attempts, 1);
        assert_eq!(first.health.failures, 1);
        assert_eq!(first.health.consecutive_failures, 1);
        assert!(!first.overrun);
        assert_eq!(first.health.last_capture, Some(Duration::from_millis(2)));

        let empty = scheduler.record_result(
            9,
            t0,
            period,
            &plan,
            CaptureResult::NoOutput,
            Duration::from_millis(1),
        );
        assert_eq!(empty.health.consecutive_failures, 1);
        assert_eq!(empty.health.attempts, 1);
        assert_eq!(empty.health.failures, 1);
        assert_eq!(empty.health.last_capture, Some(Duration::from_millis(1)));
        assert_eq!(empty.health.max_capture, Duration::from_millis(2));

        let deferred = scheduler.record_result(
            9,
            t0,
            period,
            &plan,
            CaptureResult::RetryDeferred,
            Duration::from_millis(1),
        );
        assert!(!deferred.overrun);
        assert!(!deferred.cooling);
        assert_eq!(deferred.health.attempts, 1);
        assert_eq!(deferred.health.failures, 1);
        assert_eq!(deferred.health.consecutive_failures, 1);
        assert_eq!(deferred.health.last_capture, Some(Duration::from_millis(1)));

        let slow_deferred = scheduler.record_result(
            9,
            t0 + Duration::from_millis(30),
            period,
            &plan,
            CaptureResult::RetryDeferred,
            Duration::from_millis(30),
        );
        assert!(slow_deferred.overrun);
        assert!(slow_deferred.cooling);
        assert_eq!(slow_deferred.health.state, TrackHealthState::Slow);
        assert_eq!(slow_deferred.health.attempts, 1);
        assert_eq!(slow_deferred.health.failures, 1);
        assert_eq!(slow_deferred.health.consecutive_failures, 1);
        assert_eq!(slow_deferred.health.overruns, 1);
        assert_eq!(slow_deferred.health.consecutive_no_output_overruns, 0);
        assert_eq!(
            slow_deferred.health.last_capture,
            Some(Duration::from_millis(1)),
            "RetryDeferred must not overwrite capture diagnostics"
        );
        assert_eq!(slow_deferred.health.max_capture, Duration::from_millis(2));
        assert_eq!(
            slow_deferred.health.cooldown_remaining,
            Duration::from_millis(500)
        );

        let cooldown_until = t0 + Duration::from_millis(30) + Duration::from_millis(500);
        let pending = scheduler.snapshot(9, cooldown_until).unwrap();
        assert_eq!(pending.state, TrackHealthState::Slow);
        assert_eq!(pending.cooldown_remaining, Duration::ZERO);
        let resumed = scheduler.poll_plan(&[9], cooldown_until, period)[0];
        assert!(resumed.resume_keyframe);
        let second = scheduler.record_result(
            9,
            cooldown_until,
            period,
            &resumed,
            CaptureResult::Failure,
            Duration::from_millis(2),
        );
        assert_eq!(second.health.consecutive_failures, 2);
        assert_eq!(second.health.failures, 2);
        assert_eq!(second.health.state, TrackHealthState::Quarantined);
        assert_eq!(
            second.health.quarantine_reason,
            Some(TrackQuarantineReason::Failures)
        );
        assert_eq!(
            second.quarantined_now,
            Some(TrackQuarantineReason::Failures)
        );
        assert!(!second.overrun);

        let healthy_plan = scheduler.poll_plan(&[60], cooldown_until, period)[0];
        let healthy = scheduler.record_result(
            60,
            cooldown_until,
            period,
            &healthy_plan,
            CaptureResult::Output,
            Duration::from_millis(2),
        );
        assert_eq!(healthy.health.state, TrackHealthState::Healthy);
        assert_eq!(healthy.health.failures, 0);
    }

    #[test]
    fn s04_retry_deferred_overruns_only_cool_and_terminal_keeps_diagnostics() {
        let t0 = Instant::now();
        let period = Duration::from_micros(1_000_000 / 144);
        let mut scheduler = TrackScheduler::new(60);
        let mut now = t0;
        let mut plan = scheduler.poll_plan(&[9], now, period)[0];
        for cycle in 1..=5u64 {
            let finished = now + Duration::from_millis(30);
            let report = scheduler.record_result(
                9,
                finished,
                period,
                &plan,
                CaptureResult::RetryDeferred,
                Duration::from_millis(30),
            );
            assert!(report.overrun);
            assert!(report.cooling);
            assert_eq!(report.health.state, TrackHealthState::Slow);
            assert_eq!(report.health.overruns, cycle);
            assert_eq!(report.health.consecutive_no_output_overruns, 0);
            assert_eq!(report.health.attempts, 0);
            assert_eq!(report.health.failures, 0);
            assert_eq!(
                report.health.last_capture, None,
                "RetryDeferred must not overwrite capture diagnostics"
            );
            assert_eq!(report.health.max_capture, Duration::ZERO);
            assert!(!report.health.quarantined);
            assert_eq!(report.health.cooldown_remaining, Duration::from_millis(500));
            let resume_at = finished + Duration::from_millis(500);
            let pending = scheduler.snapshot(9, resume_at).unwrap();
            assert_eq!(pending.state, TrackHealthState::Slow);
            assert_eq!(pending.cooldown_remaining, Duration::ZERO);
            plan = scheduler.poll_plan(&[9], resume_at, period)[0];
            assert!(plan.resume_keyframe);
            now = resume_at;
        }
        assert!(!scheduler.is_quarantined(9));
        assert_eq!(scheduler.snapshot(9, now).unwrap().overruns, 5);

        // Terminal results neither count as overruns nor overwrite diagnostics.
        let terminal_plan = scheduler.poll_plan(&[61], t0, period)[0];
        let failed = scheduler.record_result(
            61,
            t0 + Duration::from_millis(4),
            period,
            &terminal_plan,
            CaptureResult::Failure,
            Duration::from_millis(4),
        );
        assert_eq!(failed.health.state, TrackHealthState::Failed);
        assert_eq!(failed.health.attempts, 1);
        assert_eq!(failed.health.failures, 1);
        assert_eq!(failed.health.last_capture, Some(Duration::from_millis(4)));
        let terminal = scheduler.record_result(
            61,
            t0 + Duration::from_millis(200),
            period,
            &terminal_plan,
            CaptureResult::Terminal,
            Duration::from_millis(200),
        );
        assert!(!terminal.overrun);
        assert!(!terminal.cooling);
        assert_eq!(terminal.health.state, TrackHealthState::Failed);
        assert_eq!(terminal.health.attempts, 1);
        assert_eq!(terminal.health.failures, 1);
        assert_eq!(terminal.health.overruns, 0);
        assert_eq!(terminal.health.last_capture, Some(Duration::from_millis(4)));
        assert_eq!(terminal.health.max_capture, Duration::from_millis(4));
        assert_eq!(terminal.health.consecutive_no_output_overruns, 0);
    }

    #[test]
    fn s04_hard_cap_first_overrun_cools_then_second_blocks() {
        let t0 = Instant::now();
        let period = Duration::from_micros(1_000_000 / 144);
        // At exactly the hard cap (250 ms at 144 Hz) the poll is still a (huge) slow overrun,
        // not a hard-cap exceedance: with a second active track it only cools.
        let mut scheduler = TrackScheduler::new(60);
        let plan = scheduler.poll_plan(&[7, 8], t0, period)[0];
        assert_eq!(plan.hard_cap, Duration::from_millis(250));
        assert!(!plan.single_active_track);
        let at_cap = scheduler.record_result(
            7,
            t0 + Duration::from_millis(250),
            period,
            &plan,
            CaptureResult::Output,
            Duration::from_millis(250),
        );
        assert!(at_cap.overrun);
        assert!(at_cap.cooling);
        assert_eq!(at_cap.health.state, TrackHealthState::Slow);
        assert_eq!(at_cap.quarantined_now, None);
        assert_eq!(
            at_cap.health.cooldown_remaining,
            Duration::from_millis(4000),
            "250 ms * 16 scales the cooldown so the media-thread share stays bounded"
        );
        assert!(!at_cap.health.quarantined);

        // One millisecond past the cap on the first poll of an episode only cools once: the
        // initial poll can legitimately include lazy backend binding or encoder startup.
        let mut scheduler = TrackScheduler::new(60);
        let plan = scheduler.poll_plan(&[8], t0, period)[0];
        assert!(plan.single_active_track);
        let first = scheduler.record_result(
            8,
            t0 + Duration::from_millis(251),
            period,
            &plan,
            CaptureResult::Output,
            Duration::from_millis(251),
        );
        assert!(first.overrun);
        assert!(first.cooling);
        assert_eq!(first.health.state, TrackHealthState::Slow);
        assert_eq!(first.quarantined_now, None);
        assert!(!first.health.quarantined);
        assert_eq!(first.health.overruns, 1);
        assert_eq!(first.health.consecutive_no_output_overruns, 0);
        assert_eq!(first.health.failures, 0);
        assert_eq!(first.health.attempts, 1);
        assert_eq!(
            first.health.cooldown_remaining,
            Duration::from_millis(251 * 16)
        );

        // The very next poll is the cooldown resume; a second hard-cap overrun in the same
        // continuous overrun episode gets no second grace and quarantines as Blocking.
        let resume_at = t0 + Duration::from_millis(251) + Duration::from_millis(251 * 16);
        let resumed = scheduler.poll_plan(&[8], resume_at, period);
        assert_eq!(resumed.len(), 1);
        assert!(resumed[0].resume_keyframe);
        let blocking = scheduler.record_result(
            8,
            resume_at + Duration::from_millis(251),
            period,
            &resumed[0],
            CaptureResult::Output,
            Duration::from_millis(251),
        );
        assert!(blocking.overrun);
        assert!(!blocking.cooling);
        assert_eq!(blocking.health.state, TrackHealthState::Quarantined);
        assert_eq!(
            blocking.health.quarantine_reason,
            Some(TrackQuarantineReason::Blocking)
        );
        assert_eq!(
            blocking.quarantined_now,
            Some(TrackQuarantineReason::Blocking)
        );
        assert_eq!(blocking.health.cooldown_remaining, Duration::ZERO);
        assert_eq!(blocking.health.overruns, 2);
        assert_eq!(blocking.health.consecutive_no_output_overruns, 0);
        assert_eq!(blocking.health.failures, 0);
        assert_eq!(blocking.health.attempts, 2);
        let message =
            overrun_quarantine_message(&blocking, &resumed[0], Duration::from_millis(251));
        assert!(message.contains("hard cap"), "{message}");
        assert!(message.contains("latency budget"), "{message}");

        // At 15 Hz the hard cap is 4 ticks (266.664 ms), above the 250 ms floor.
        let slow_period = Duration::from_micros(1_000_000 / 15);
        let mut scheduler = TrackScheduler::new(60);
        let plan = scheduler.poll_plan(&[5], t0, slow_period)[0];
        assert_eq!(plan.hard_cap, Duration::from_micros(266_664));
        let below_dynamic_cap = scheduler.record_result(
            5,
            t0 + Duration::from_millis(260),
            slow_period,
            &plan,
            CaptureResult::Failure,
            Duration::from_millis(260),
        );
        assert!(below_dynamic_cap.overrun);
        assert_eq!(below_dynamic_cap.quarantined_now, None);
        assert_eq!(below_dynamic_cap.health.state, TrackHealthState::Slow);
        assert_eq!(below_dynamic_cap.health.consecutive_no_output_overruns, 1);
        assert_eq!(
            below_dynamic_cap.health.cooldown_remaining,
            Duration::from_millis(4160)
        );

        // A failure past the dynamic cap after a normal cooldown resume gets its one hard-cap
        // grace and only cools; the next hard-cap failure in the same episode is Blocking.
        let resume_at = t0 + Duration::from_millis(260) + Duration::from_millis(4160);
        let resumed = scheduler.poll_plan(&[5], resume_at, slow_period);
        assert_eq!(resumed.len(), 1);
        assert!(resumed[0].resume_keyframe);
        let first_hard_cap = scheduler.record_result(
            5,
            resume_at + Duration::from_millis(267),
            slow_period,
            &resumed[0],
            CaptureResult::Failure,
            Duration::from_millis(267),
        );
        assert!(first_hard_cap.overrun);
        assert!(first_hard_cap.cooling);
        assert_eq!(first_hard_cap.quarantined_now, None);
        assert_eq!(first_hard_cap.health.state, TrackHealthState::Slow);
        assert_eq!(first_hard_cap.health.consecutive_no_output_overruns, 2);
        assert_eq!(
            first_hard_cap.health.cooldown_remaining,
            Duration::from_millis(267 * 16)
        );
        assert_eq!(first_hard_cap.health.failures, 2);

        let resume_at = resume_at + Duration::from_millis(267) + Duration::from_millis(267 * 16);
        let resumed = scheduler.poll_plan(&[5], resume_at, slow_period);
        assert_eq!(resumed.len(), 1);
        assert!(resumed[0].resume_keyframe);
        let blocking = scheduler.record_result(
            5,
            resume_at + Duration::from_millis(267),
            slow_period,
            &resumed[0],
            CaptureResult::Failure,
            Duration::from_millis(267),
        );
        assert_eq!(
            blocking.quarantined_now,
            Some(TrackQuarantineReason::Blocking)
        );
        assert_eq!(
            blocking.health.quarantine_reason,
            Some(TrackQuarantineReason::Blocking)
        );
        assert_eq!(blocking.health.consecutive_failures, 3);
        assert_eq!(blocking.health.state, TrackHealthState::Quarantined);
    }

    #[test]
    fn s04_hard_cap_grace_resets_after_within_budget_poll() {
        let t0 = Instant::now();
        let period = Duration::from_micros(1_000_000 / 144);
        let mut scheduler = TrackScheduler::new(60);
        let mut now = t0;
        let plan = scheduler.poll_plan(&[7], now, period)[0];
        let finished = now + Duration::from_millis(300);
        let grace = scheduler.record_result(
            7,
            finished,
            period,
            &plan,
            CaptureResult::Output,
            Duration::from_millis(300),
        );
        assert!(grace.overrun);
        assert!(grace.cooling);
        assert_eq!(grace.quarantined_now, None);
        assert!(!grace.health.quarantined);
        assert_eq!(grace.health.state, TrackHealthState::Slow);
        let cooldown = Duration::from_millis(300 * 16);
        assert_eq!(grace.health.cooldown_remaining, cooldown);

        // The resume poll completes within budget, which resets the hard-cap grace.
        now = finished + cooldown;
        let resumed = scheduler.poll_plan(&[7], now, period);
        assert_eq!(resumed.len(), 1);
        assert!(resumed[0].resume_keyframe);
        let healthy = scheduler.record_result(
            7,
            now + Duration::from_millis(2),
            period,
            &resumed[0],
            CaptureResult::Output,
            Duration::from_millis(2),
        );
        assert!(!healthy.overrun);
        assert!(!healthy.cooling);
        assert_eq!(healthy.health.state, TrackHealthState::Healthy);
        assert_eq!(healthy.health.cooldown_remaining, Duration::ZERO);

        // A later hard-cap overrun is a fresh episode and receives the grace again: it cools
        // instead of quarantining immediately.
        now += Duration::from_millis(2);
        let plan = scheduler.poll_plan(&[7], now, period)[0];
        assert!(!plan.resume_keyframe);
        let finished = now + Duration::from_millis(300);
        let fresh_grace = scheduler.record_result(
            7,
            finished,
            period,
            &plan,
            CaptureResult::Output,
            Duration::from_millis(300),
        );
        assert!(fresh_grace.overrun);
        assert!(fresh_grace.cooling);
        assert_eq!(fresh_grace.quarantined_now, None);
        assert!(!fresh_grace.health.quarantined);
        assert_eq!(fresh_grace.health.state, TrackHealthState::Slow);
        assert_eq!(fresh_grace.health.overruns, 2);

        // Reconfiguring a track also restarts its episode with a fresh grace.
        scheduler.clear_schedule(7);
        now = finished + cooldown;
        let plan = scheduler.poll_plan(&[7], now, period)[0];
        assert!(!plan.resume_keyframe);
        let finished = now + Duration::from_millis(300);
        let reconfigured = scheduler.record_result(
            7,
            finished,
            period,
            &plan,
            CaptureResult::Output,
            Duration::from_millis(300),
        );
        assert!(reconfigured.overrun);
        assert!(reconfigured.cooling);
        assert_eq!(reconfigured.quarantined_now, None);
        assert!(!reconfigured.health.quarantined);

        // Terminal results never participate: a terminal poll past the hard cap does not
        // consume the grace or change diagnostics.
        let mut scheduler = TrackScheduler::new(60);
        let plan = scheduler.poll_plan(&[11], t0, period)[0];
        let terminal = scheduler.record_result(
            11,
            t0 + Duration::from_millis(400),
            period,
            &plan,
            CaptureResult::Terminal,
            Duration::from_millis(400),
        );
        assert!(!terminal.overrun);
        assert!(!terminal.cooling);
        assert_eq!(terminal.quarantined_now, None);
        assert_eq!(terminal.health.overruns, 0);
        assert_eq!(terminal.health.state, TrackHealthState::Healthy);
        assert_eq!(terminal.health.last_capture, None);
        let after_terminal = scheduler.record_result(
            11,
            t0 + Duration::from_millis(400),
            period,
            &plan,
            CaptureResult::Output,
            Duration::from_millis(300),
        );
        assert!(after_terminal.overrun);
        assert!(after_terminal.cooling);
        assert_eq!(after_terminal.quarantined_now, None);
        assert!(!after_terminal.health.quarantined);
    }

    #[test]
    fn s04_consecutive_hard_cap_overruns_quarantine_as_blocking() {
        let t0 = Instant::now();
        let period = Duration::from_micros(1_000_000 / 144);
        // First hard-cap overrun only cools; the second hard-cap overrun on the next resume
        // poll, with no within-budget poll in between, quarantines as Blocking.
        let mut scheduler = TrackScheduler::new(60);
        let plan = scheduler.poll_plan(&[7], t0, period)[0];
        let first = scheduler.record_result(
            7,
            t0 + Duration::from_millis(260),
            period,
            &plan,
            CaptureResult::Output,
            Duration::from_millis(260),
        );
        assert!(first.cooling);
        assert_eq!(first.quarantined_now, None);
        let cooldown = Duration::from_millis(260 * 16);
        let resume_at = t0 + Duration::from_millis(260) + cooldown;
        let resumed = scheduler.poll_plan(&[7], resume_at, period);
        assert_eq!(resumed.len(), 1);
        assert!(resumed[0].resume_keyframe);
        let second = scheduler.record_result(
            7,
            resume_at + Duration::from_millis(260),
            period,
            &resumed[0],
            CaptureResult::Output,
            Duration::from_millis(260),
        );
        assert!(second.overrun);
        assert!(!second.cooling);
        assert_eq!(
            second.quarantined_now,
            Some(TrackQuarantineReason::Blocking)
        );
        assert_eq!(
            second.health.quarantine_reason,
            Some(TrackQuarantineReason::Blocking)
        );
        assert!(scheduler.is_quarantined(7));

        // A below-hard-cap overrun between two hard-cap overruns does not reset the grace:
        // there was still no within-budget poll, so the next hard-cap overrun is Blocking.
        let mut scheduler = TrackScheduler::new(60);
        let plan = scheduler.poll_plan(&[7], t0, period)[0];
        let first = scheduler.record_result(
            7,
            t0 + Duration::from_millis(260),
            period,
            &plan,
            CaptureResult::Output,
            Duration::from_millis(260),
        );
        assert_eq!(first.quarantined_now, None);
        let resume_at = t0 + Duration::from_millis(260) + cooldown;
        let resumed = scheduler.poll_plan(&[7], resume_at, period);
        assert!(resumed[0].resume_keyframe);
        let middle = scheduler.record_result(
            7,
            resume_at + Duration::from_millis(30),
            period,
            &resumed[0],
            CaptureResult::Failure,
            Duration::from_millis(30),
        );
        assert!(middle.overrun);
        assert!(middle.cooling);
        assert_eq!(middle.quarantined_now, None);
        assert_eq!(middle.health.cooldown_remaining, Duration::from_millis(500));
        let second_resume = resume_at + Duration::from_millis(30) + Duration::from_millis(500);
        let resumed = scheduler.poll_plan(&[7], second_resume, period);
        assert!(resumed[0].resume_keyframe);
        let blocking = scheduler.record_result(
            7,
            second_resume + Duration::from_millis(260),
            period,
            &resumed[0],
            CaptureResult::Failure,
            Duration::from_millis(260),
        );
        assert_eq!(
            blocking.quarantined_now,
            Some(TrackQuarantineReason::Blocking)
        );
        assert_eq!(blocking.health.overruns, 3);
        assert_eq!(blocking.health.failures, 2);
        assert_eq!(blocking.health.consecutive_failures, 2);
        assert!(blocking.health.quarantined);
    }

    #[test]
    fn s04_lone_track_output_overrun_skips_cooldown_while_no_output_streak_still_quarantines() {
        let t0 = Instant::now();
        let period = Duration::from_micros(1_000_000 / 144);

        // A single active track keeps streaming at its natural rate: an output overrun does
        // not start a cooldown, so the next tick polls it again without a keyframe resume.
        let mut scheduler = TrackScheduler::new(60);
        let mut now = t0;
        let plan = scheduler.poll_plan(&[7], now, period)[0];
        assert!(plan.single_active_track);
        let first = scheduler.record_result(
            7,
            now + Duration::from_millis(30),
            period,
            &plan,
            CaptureResult::Output,
            Duration::from_millis(30),
        );
        assert!(first.overrun);
        assert!(!first.cooling);
        assert_eq!(first.health.state, TrackHealthState::Healthy);
        assert_eq!(first.health.cooldown_remaining, Duration::ZERO);
        assert_eq!(first.health.overruns, 1);
        assert_eq!(first.health.attempts, 1);
        assert_eq!(first.health.consecutive_no_output_overruns, 0);
        assert!(!first.health.quarantined);
        now += Duration::from_millis(30);
        let next = scheduler.poll_plan(&[7], now, period);
        assert_eq!(next.len(), 1);
        assert!(!next[0].resume_keyframe);
        assert!(next[0].single_active_track);
        let second = scheduler.record_result(
            7,
            now + Duration::from_millis(40),
            period,
            &next[0],
            CaptureResult::Output,
            Duration::from_millis(40),
        );
        assert!(second.overrun);
        assert!(!second.cooling);
        assert_eq!(second.health.state, TrackHealthState::Healthy);
        assert_eq!(second.health.cooldown_remaining, Duration::ZERO);
        assert_eq!(second.health.overruns, 2);
        assert!(!scheduler.is_quarantined(7));

        // With a second active track the same output overrun cools to protect the peer, and
        // the resume poll after the cooldown forces a keyframe.
        now += Duration::from_millis(40);
        let plans = scheduler.poll_plan(&[7, 8], now, period);
        assert_eq!(plans.len(), 2);
        let plan7 = plans
            .iter()
            .copied()
            .find(|plan| plan.track_id == 7)
            .expect("slow track plannable");
        assert!(!plan7.single_active_track);
        let protected = scheduler.record_result(
            7,
            now + Duration::from_millis(30),
            period,
            &plan7,
            CaptureResult::Output,
            Duration::from_millis(30),
        );
        assert!(protected.overrun);
        assert!(protected.cooling);
        assert_eq!(protected.health.state, TrackHealthState::Slow);
        assert_eq!(
            protected.health.cooldown_remaining,
            Duration::from_millis(500)
        );
        let expiry = now + Duration::from_millis(30) + Duration::from_millis(500);
        assert_eq!(
            scheduler.snapshot(7, expiry).unwrap().state,
            TrackHealthState::Slow
        );
        let resumed = scheduler.poll_plan(&[7, 8], expiry, period);
        let resumed7 = resumed
            .iter()
            .copied()
            .find(|plan| plan.track_id == 7)
            .expect("slow track resumes after cooldown");
        assert!(resumed7.resume_keyframe);
        assert!(!resumed7.single_active_track);

        // NoOutput/Failure streaks are unaffected by the lone-track output exemption: the
        // track still cools after each overrun and quarantines with Overruns on the third.
        let mut scheduler = TrackScheduler::new(60);
        let mut now = t0;
        for streak in 1..=3u32 {
            let plan = scheduler.poll_plan(&[9], now, period)[0];
            assert!(plan.single_active_track);
            let finished = now + Duration::from_millis(30);
            let report = scheduler.record_result(
                9,
                finished,
                period,
                &plan,
                CaptureResult::NoOutput,
                Duration::from_millis(30),
            );
            assert!(report.overrun);
            assert_eq!(report.health.consecutive_no_output_overruns, streak);
            assert_eq!(report.health.overruns, u64::from(streak));
            if streak < 3 {
                assert!(report.cooling);
                assert_eq!(report.health.state, TrackHealthState::Slow);
                assert_eq!(report.quarantined_now, None);
                assert!(!report.health.quarantined);
                assert_eq!(report.health.cooldown_remaining, Duration::from_millis(500));
                now = finished + Duration::from_millis(500);
                assert!(scheduler.poll_plan(&[9], now, period)[0].resume_keyframe);
            } else {
                assert!(!report.cooling);
                assert_eq!(report.health.state, TrackHealthState::Quarantined);
                assert_eq!(
                    report.quarantined_now,
                    Some(TrackQuarantineReason::Overruns)
                );
                assert_eq!(
                    report.health.quarantine_reason,
                    Some(TrackQuarantineReason::Overruns)
                );
                assert!(report.health.quarantined);
            }
        }
    }

    #[test]
    fn s04_scheduler_reconfigure_and_epoch_reset_clear_slow_state() {
        let t0 = Instant::now();
        let period = Duration::from_micros(1_000_000 / 144);
        let mut scheduler = TrackScheduler::new(60);
        let plan = scheduler.poll_plan(&[1, 2], t0, period)[1];
        scheduler.record_result(
            2,
            t0 + Duration::from_millis(30),
            period,
            &plan,
            CaptureResult::Output,
            Duration::from_millis(30),
        );
        assert_eq!(
            scheduler
                .snapshot(2, t0 + Duration::from_millis(30))
                .unwrap()
                .state,
            TrackHealthState::Slow
        );
        scheduler.clear_schedule(2);
        let plan_now = t0 + Duration::from_millis(40);
        let plans = scheduler.poll_plan(&[1, 2], plan_now, period);
        assert_eq!(plans.len(), 2);
        assert!(plans.iter().all(|plan| !plan.resume_keyframe));
        let snapshot = scheduler.snapshot(2, plan_now).unwrap();
        assert_eq!(snapshot.overruns, 0);
        assert_eq!(snapshot.cooldown_remaining, Duration::ZERO);
        assert_ne!(snapshot.state, TrackHealthState::Slow);
        assert_eq!(
            snapshot.attempts, 1,
            "reconfiguration keeps the failure budget and diagnostics"
        );
        assert_eq!(scheduler.snapshots(plan_now).len(), 2);
        scheduler.reset();
        assert!(scheduler.snapshot(1, plan_now).is_none());
        assert!(scheduler.snapshot(2, plan_now).is_none());
        assert!(scheduler.snapshots(plan_now).is_empty());
    }

    const SIM_END_US: u64 = 600 * 1_000_000;

    #[derive(Debug)]
    struct LoadReport {
        mode: &'static str,
        schedule_delay_p95_us: u64,
        schedule_delay_p99_us: u64,
        schedule_delay_max_us: u64,
        schedule_delay_over_threshold: usize,
        poll_interval_p95_us: u64,
        poll_interval_p99_us: u64,
        poll_interval_max_us: u64,
        poll_interval_over_threshold: usize,
        poll_interval_count: usize,
        healthy_polls: u64,
        healthy_output_frames: u64,
        healthy_admitted_frames: u64,
        healthy_skipped_slots: u64,
        healthy_delayed_outputs: u64,
        affected_permille: u64,
        healthy_presented: usize,
        healthy_last_present_us: u64,
        present_interval_p95_us: u64,
        present_interval_max_us: u64,
        present_interval_over_threshold: usize,
        present_non_keyframe_p95_us: u64,
        high_water_frames: usize,
        high_water_bytes: usize,
        healthy_state: TrackHealthState,
        healthy_failures: u64,
        healthy_overruns: u64,
        healthy_max_capture_ms: u128,
        faulty_state: TrackHealthState,
        faulty_quarantine_reason: Option<TrackQuarantineReason>,
        faulty_quarantined: bool,
        faulty_failures: u64,
        faulty_overruns: u64,
        faulty_attempts: u64,
        faulty_max_capture_ms: u128,
        faulty_capture_polls: u64,
        faulty_resume_keyframes: u64,
        faulty_resume_keyframe_frames: u64,
        faulty_output_frames: u64,
        faulty_forgotten: bool,
        inputs: Vec<u32>,
        faulty_presented: usize,
        queue_limits: QueueLimits,
    }

    struct LoadSim {
        t0: Instant,
        now_us: u64,
        next_consume_us: u64,
        queue: BoundedVideoQueue<(u16, u32, bool)>,
        healthy_present_intervals_us: Vec<u64>,
        healthy_present_non_keyframe_intervals_us: Vec<u64>,
        healthy_last_present_us: Option<u64>,
        healthy_last_present_was_keyframe: bool,
        healthy_presented: usize,
        faulty_presented: usize,
    }

    impl LoadSim {
        fn new(limits: QueueLimits) -> Self {
            Self {
                t0: Instant::now(),
                now_us: 0,
                next_consume_us: 0,
                queue: BoundedVideoQueue::new(limits),
                healthy_present_intervals_us: Vec::new(),
                healthy_present_non_keyframe_intervals_us: Vec::new(),
                healthy_last_present_us: None,
                healthy_last_present_was_keyframe: false,
                healthy_presented: 0,
                faulty_presented: 0,
            }
        }

        fn now(&self) -> Instant {
            self.t0 + Duration::from_micros(self.now_us)
        }

        /// Advances simulated time to `target_us`, letting the 30 Hz consumer pop every due slot
        /// on its own wall-time cadence even while the media thread is blocked in a capture call.
        fn run_consumers_until(&mut self, target_us: u64) {
            loop {
                let next = self.next_consume_us.min(target_us);
                if next > self.now_us {
                    self.now_us = next;
                }
                if self.next_consume_us <= target_us && self.now_us == self.next_consume_us {
                    let pop_now = self.now();
                    if let Some((track_id, _seq, is_keyframe)) = self.queue.pop_front(pop_now) {
                        if track_id == 60 {
                            if let Some(previous) =
                                self.healthy_last_present_us.replace(self.now_us)
                            {
                                let interval = self.now_us - previous;
                                self.healthy_present_intervals_us.push(interval);
                                if !is_keyframe && !self.healthy_last_present_was_keyframe {
                                    self.healthy_present_non_keyframe_intervals_us
                                        .push(interval);
                                }
                            }
                            self.healthy_last_present_was_keyframe = is_keyframe;
                            self.healthy_presented += 1;
                        } else {
                            self.faulty_presented += 1;
                        }
                    }
                    self.next_consume_us += 1_000_000 / 30;
                    continue;
                }
                break;
            }
            if target_us > self.now_us {
                self.now_us = target_us;
            }
        }
    }

    fn percentile(values: &mut [u64], percent: usize) -> u64 {
        if values.is_empty() {
            return 0;
        }
        values.sort_unstable();
        values[(values.len() - 1) * percent / 100]
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum LoadMode {
        Baseline,
        SlowProducer,
        TimeoutNoOutput,
    }

    impl LoadMode {
        fn label(self) -> &'static str {
            match self {
                Self::Baseline => "baseline",
                Self::SlowProducer => "slow_producer",
                Self::TimeoutNoOutput => "timeout_no_output",
            }
        }
    }

    fn run_ten_minute_load(mode: LoadMode) -> LoadReport {
        // Production topology: one shared bounded queue with the production limits, a 144 Hz
        // media tick, track 60 at 60 Hz, track 144 at 144 Hz and one rate-limited 30 Hz consumer.
        // Every poll runs through TrackScheduler and advances injected time by its simulated
        // elapsed duration, modelling the serial media thread. 600 simulated seconds need no
        // sleeps. The tick mirrors the media loop: it waits for the planned tick and starts
        // immediately after an overrun; the gap between the planned and actual start of the
        // healthy track's poll is the scheduling delay measured below.
        // A resume poll applies its `resume_keyframe` flag to the simulated frame, matching the
        // media loop calling `force_keyframe` before the resume capture. This test proves only
        // scheduler/queue behaviour under injected load, not end-to-end client presentation or
        // production input delivery.
        let period = Duration::from_micros(1_000_000 / 144);
        let period_us = period.as_micros() as u64;
        let queue_limits = HOST_VIDEO_QUEUE_LIMITS;
        let mut sim = LoadSim::new(queue_limits);
        let mut scheduler = TrackScheduler::new(60);
        let mut active_tracks = vec![60u16, 144u16];
        let mut next_tick_us = 0u64;
        let mut next_healthy_us = 0u64;
        let mut next_faulty_us = 0u64;
        let mut healthy_seq = 0u32;
        let mut faulty_seq = 0u32;
        let mut next_input_second = 0u64;
        let mut reliable_inputs = VecDeque::new();
        let mut delivered_inputs = Vec::new();
        let mut healthy_schedule_delays_us = Vec::new();
        let mut healthy_poll_intervals_us = Vec::new();
        let mut healthy_last_poll_start_us: Option<u64> = None;
        let mut healthy_polls = 0u64;
        let mut healthy_output_frames = 0u64;
        let mut healthy_admitted_frames = 0u64;
        let mut healthy_skipped_slots = 0u64;
        let mut healthy_delayed_outputs = 0u64;
        let mut faulty_capture_polls = 0u64;
        let mut faulty_resume_keyframes = 0u64;
        let mut faulty_resume_keyframe_frames = 0u64;
        let mut faulty_output_frames = 0u64;
        let mut faulty_quarantine = None;
        while sim.now_us < SIM_END_US {
            let tick_planned_us = next_tick_us;
            if sim.now_us < next_tick_us {
                sim.run_consumers_until(next_tick_us);
            }
            if sim.now_us >= SIM_END_US {
                break;
            }
            let tick_started_us = sim.now_us;
            next_tick_us = tick_started_us + period_us;
            while next_input_second < 600 && next_input_second * 1_000_000 <= tick_started_us {
                let second = next_input_second;
                reliable_inputs.push_back((second * 2) as u32);
                reliable_inputs.push_back((second * 2 + 1) as u32);
                next_input_second += 1;
            }
            // Reliable control is always drained before any video burst; no video drop policy is
            // applied to key presses, key releases or their ordering. These markers are injected
            // and drained inside this local simulation loop only; they verify local drain order,
            // not end-to-end input delivery or loss on a real transport.
            while let Some(input) = reliable_inputs.pop_front() {
                delivered_inputs.push(input);
            }
            let plans = scheduler.poll_plan(&active_tracks, sim.now(), period);
            for plan in plans {
                let track_id = plan.track_id;
                let poll_started_us = sim.now_us;
                let forced_keyframe = plan.resume_keyframe;
                if forced_keyframe && track_id == 144 {
                    faulty_resume_keyframes += 1;
                }
                let elapsed_us: u64;
                let result: CaptureResult;
                let emitted: Option<(u32, bool)>;
                if track_id == 60 {
                    healthy_polls += 1;
                    healthy_schedule_delays_us
                        .push(poll_started_us.saturating_sub(tick_planned_us));
                    if let Some(previous) = healthy_last_poll_start_us.replace(poll_started_us) {
                        healthy_poll_intervals_us.push(poll_started_us - previous);
                    }
                    elapsed_us = 2_000;
                    if sim.now_us >= next_healthy_us {
                        let due_at_us = next_healthy_us;
                        let mut due_slots = 0u32;
                        while next_healthy_us <= sim.now_us {
                            next_healthy_us += 1_000_000 / 60;
                            due_slots += 1;
                        }
                        if sim.now_us.saturating_sub(due_at_us) > 10_000 {
                            healthy_delayed_outputs += 1;
                        }
                        healthy_skipped_slots += u64::from(due_slots.saturating_sub(1));
                        let seq = healthy_seq;
                        healthy_seq += 1;
                        emitted = Some((seq, forced_keyframe || seq % 120 == 0));
                        result = CaptureResult::Output;
                        healthy_output_frames += 1;
                    } else {
                        emitted = None;
                        result = CaptureResult::NoOutput;
                    }
                } else {
                    match mode {
                        LoadMode::Baseline => {
                            elapsed_us = 2_000;
                            if sim.now_us >= next_faulty_us {
                                while next_faulty_us <= sim.now_us {
                                    next_faulty_us += 1_000_000 / 144;
                                }
                                let seq = faulty_seq;
                                faulty_seq += 1;
                                emitted = Some((seq, forced_keyframe || seq % 120 == 0));
                                result = CaptureResult::Output;
                            } else {
                                emitted = None;
                                result = CaptureResult::NoOutput;
                            }
                            faulty_capture_polls += 1;
                        }
                        LoadMode::SlowProducer => {
                            // The injected track blocks the serial media thread for 30 ms on every
                            // poll and still delivers a usable frame. Under the new policy it is
                            // cooled and reported Slow for the full ten minutes, never isolated.
                            elapsed_us = 30_000;
                            result = CaptureResult::Output;
                            let seq = faulty_seq;
                            faulty_seq += 1;
                            emitted = Some((seq, forced_keyframe || seq % 120 == 0));
                            faulty_capture_polls += 1;
                            faulty_output_frames += 1;
                        }
                        LoadMode::TimeoutNoOutput => {
                            // Pure timeout with no output: three consecutive overruns quarantine.
                            elapsed_us = 30_000;
                            result = CaptureResult::Failure;
                            emitted = None;
                            faulty_capture_polls += 1;
                        }
                    }
                }
                sim.run_consumers_until(sim.now_us + elapsed_us);
                if let Some((_, is_keyframe)) = emitted
                    && track_id == 144
                    && forced_keyframe
                    && is_keyframe
                {
                    faulty_resume_keyframe_frames += 1;
                }
                if let Some((seq, is_keyframe)) = emitted {
                    let admitted = sim.queue.push(
                        track_id,
                        (track_id, seq, is_keyframe),
                        4096,
                        is_keyframe,
                        sim.now(),
                    );
                    if track_id == 60 && admitted {
                        healthy_admitted_frames += 1;
                    }
                }
                let report = scheduler.record_result(
                    track_id,
                    sim.now(),
                    period,
                    &plan,
                    result,
                    Duration::from_micros(elapsed_us),
                );
                if report.quarantined_now.is_some() {
                    if track_id == 144 {
                        faulty_quarantine = Some(report);
                    }
                    active_tracks.retain(|id| *id != track_id);
                    // Mirror the media loop's quarantine cleanup: the removed track leaves both
                    // the schedule map and the health diagnostics.
                    scheduler.forget_track(track_id);
                }
            }
        }
        if sim.now_us < SIM_END_US {
            sim.run_consumers_until(SIM_END_US);
        }
        let end_now = sim.now();
        let healthy = scheduler
            .snapshot(60, end_now)
            .expect("healthy track report");
        let faulty_final = scheduler.snapshot(144, end_now);
        let faulty_forgotten = faulty_final.is_none() && !scheduler.is_quarantined(144);
        let faulty: TrackHealthSnapshot = faulty_final
            .or_else(|| faulty_quarantine.map(|report| report.health))
            .expect("faulty track report before or after quarantine");
        let delay_threshold_us = period_us * 2;
        let schedule_delay_over_threshold = healthy_schedule_delays_us
            .iter()
            .filter(|delay| **delay > delay_threshold_us)
            .count();
        let poll_interval_over_threshold = healthy_poll_intervals_us
            .iter()
            .filter(|interval| **interval > delay_threshold_us)
            .count();
        let poll_interval_count = healthy_poll_intervals_us.len();
        let schedule_delay_p95_us = percentile(&mut healthy_schedule_delays_us, 95);
        let schedule_delay_p99_us = percentile(&mut healthy_schedule_delays_us, 99);
        let schedule_delay_max_us = healthy_schedule_delays_us.last().copied().unwrap_or(0);
        let poll_interval_p95_us = percentile(&mut healthy_poll_intervals_us, 95);
        let poll_interval_p99_us = percentile(&mut healthy_poll_intervals_us, 99);
        let poll_interval_max_us = healthy_poll_intervals_us.last().copied().unwrap_or(0);
        let present_interval_over_threshold = sim
            .healthy_present_intervals_us
            .iter()
            .filter(|interval| **interval > 100_000)
            .count();
        let present_interval_p95_us = percentile(&mut sim.healthy_present_intervals_us, 95);
        let present_interval_max_us = sim
            .healthy_present_intervals_us
            .last()
            .copied()
            .unwrap_or(0);
        let present_non_keyframe_p95_us =
            percentile(&mut sim.healthy_present_non_keyframe_intervals_us, 95);
        let nominal_healthy_slots = healthy_output_frames + healthy_skipped_slots;
        let affected_permille = if nominal_healthy_slots == 0 {
            0
        } else {
            (healthy_skipped_slots + healthy_delayed_outputs) * 1000 / nominal_healthy_slots
        };
        let stats = sim.queue.stats();
        LoadReport {
            mode: mode.label(),
            schedule_delay_p95_us,
            schedule_delay_p99_us,
            schedule_delay_max_us,
            schedule_delay_over_threshold,
            poll_interval_p95_us,
            poll_interval_p99_us,
            poll_interval_max_us,
            poll_interval_over_threshold,
            poll_interval_count,
            healthy_polls,
            healthy_output_frames,
            healthy_admitted_frames,
            healthy_skipped_slots,
            healthy_delayed_outputs,
            affected_permille,
            healthy_presented: sim.healthy_presented,
            healthy_last_present_us: sim.healthy_last_present_us.unwrap_or(0),
            present_interval_p95_us,
            present_interval_max_us,
            present_interval_over_threshold,
            present_non_keyframe_p95_us,
            high_water_frames: stats.high_water_frames,
            high_water_bytes: stats.high_water_bytes,
            healthy_state: healthy.state,
            healthy_failures: healthy.failures,
            healthy_overruns: healthy.overruns,
            healthy_max_capture_ms: healthy.max_capture.as_millis(),
            faulty_state: faulty.state,
            faulty_quarantine_reason: faulty.quarantine_reason,
            faulty_quarantined: faulty.quarantined,
            faulty_failures: faulty.failures,
            faulty_overruns: faulty.overruns,
            faulty_attempts: faulty.attempts,
            faulty_max_capture_ms: faulty.max_capture.as_millis(),
            faulty_capture_polls,
            faulty_resume_keyframes,
            faulty_resume_keyframe_frames,
            faulty_output_frames,
            faulty_forgotten,
            inputs: delivered_inputs,
            faulty_presented: sim.faulty_presented,
            queue_limits,
        }
    }

    /// Deterministic 600-second injected-time scheduling load test for `TrackScheduler` and
    /// the bounded shared queue with production queue limits. It proves queue bounds,
    /// slow-track cooldowns and no-output isolation for this synthetic topology only. It is not
    /// an end-to-end acceptance test: the printed `present_*` values are intervals between
    /// simulated 30 Hz queue-consumer pops and the `inputs` are locally injected ordering
    /// markers, so this test supports no claim about real client presentation p95 or lossless
    /// production input delivery.
    #[test]
    fn s04_simulated_ten_minutes_bounds_queues_cools_slow_producers_and_isolates_timeout() {
        let production_limits = QueueLimits {
            max_frames: 4,
            max_bytes: 64 * 1024 * 1024,
            max_age: Duration::from_millis(100),
        };
        assert_eq!(
            HOST_VIDEO_QUEUE_LIMITS, production_limits,
            "the simulation must use the production queue limits"
        );
        let baseline = run_ten_minute_load(LoadMode::Baseline);
        let slow = run_ten_minute_load(LoadMode::SlowProducer);
        let timeout = run_ten_minute_load(LoadMode::TimeoutNoOutput);
        for report in [&baseline, &slow, &timeout] {
            assert_eq!(report.queue_limits, production_limits);
            assert!(report.high_water_frames <= 4);
            assert!(report.high_water_bytes <= 64 * 1024 * 1024);
            assert_eq!(report.inputs.len(), 1200);
            // Locally injected control markers drained by the simulation loop: this only checks
            // local ordering, not production input delivery or loss on a real transport.
            assert!(
                report
                    .inputs
                    .iter()
                    .enumerate()
                    .all(|(i, v)| i as u32 == *v)
            );
            assert_eq!(report.healthy_state, TrackHealthState::Healthy);
            assert_eq!(report.healthy_failures, 0);
            assert_eq!(report.healthy_overruns, 0);
            assert_eq!(report.healthy_max_capture_ms, 2);
            // Simulated consumer metrics: a dequeue from the shared queue, not rendered client
            // presentation.
            assert!(report.healthy_presented > 0);
            assert!(
                report.healthy_last_present_us >= 597_000_000,
                "healthy track must keep reaching the simulated queue consumer through the ten-minute run: {report:?}"
            );
            assert_eq!(
                report.healthy_polls,
                report.poll_interval_count as u64 + 1,
                "one scheduling sample per healthy poll and one interval per following poll"
            );
            assert!(
                report.schedule_delay_p95_us <= 2_000,
                "healthy scheduling delay p95 must stay bounded: {report:?}"
            );
            assert!(
                report.schedule_delay_p99_us <= 60_000,
                "healthy scheduling delay p99 must stay bounded by one slow poll: {report:?}"
            );
            assert!(
                report.schedule_delay_max_us <= 60_000,
                "healthy scheduling delay max must stay bounded by one slow poll plus a tick: {report:?}"
            );
            assert!(report.poll_interval_p95_us <= 20_000, "{report:?}");
            assert!(
                report.poll_interval_p99_us <= 60_000,
                "healthy poll interval p99 must stay bounded by one slow poll: {report:?}"
            );
            assert!(report.poll_interval_max_us <= 60_000, "{report:?}");
            assert!(report.healthy_output_frames >= 33_000, "{report:?}");
            assert!(report.healthy_admitted_frames <= report.healthy_output_frames);
            assert!(report.healthy_admitted_frames > 0);
            // The simulated 30 Hz consumer delivery intervals printed below are secondary
            // diagnostics, not end-to-end presentation latency. Under this load they are
            // dominated by the keyframe cadence: once the shared queue latches on keyframes,
            // the healthy track delivers only keyframes, so present_interval_p95_us and
            // present_non_keyframe_p95_us are not independent evidence of presentation
            // quality. They are printed only; only the scheduling delay and poll interval
            // bounds above are asserted for scheduler isolation.
        }
        assert_eq!(baseline.schedule_delay_over_threshold, 0);
        assert_eq!(baseline.poll_interval_over_threshold, 0);
        assert_eq!(baseline.faulty_state, TrackHealthState::Healthy);
        assert!(!baseline.faulty_quarantined);
        assert_eq!(baseline.faulty_failures, 0);
        assert_eq!(baseline.faulty_overruns, 0);
        assert_eq!(baseline.faulty_quarantine_reason, None);
        assert_eq!(baseline.faulty_resume_keyframe_frames, 0);
        assert!(!baseline.faulty_forgotten);
        assert!(baseline.faulty_presented > 0);
        assert!(baseline.healthy_output_frames >= 35_500);
        assert_eq!(baseline.healthy_skipped_slots, 0);
        assert_eq!(baseline.healthy_delayed_outputs, 0);
        assert_eq!(baseline.affected_permille, 0);

        // Slow but producing track for the full 600 s: every poll is a 30 ms overrun that yields
        // an Output frame, so it is cooled and reported Slow but never quarantined. Its 30 ms
        // blocks cover 30/(30+500) ~= 5.7% of the timeline, so ~5-10% of healthy frame
        // opportunities are affected and the scheduling metrics are not hidden in a tail.
        assert!(
            (1_050..=1_200).contains(&slow.faulty_capture_polls),
            "slow track polls must be bounded by adaptive cooldown: {slow:?}"
        );
        assert_eq!(slow.faulty_state, TrackHealthState::Slow);
        assert!(!slow.faulty_quarantined);
        assert_eq!(slow.faulty_quarantine_reason, None);
        assert_eq!(slow.faulty_failures, 0);
        assert_eq!(slow.faulty_overruns, slow.faulty_capture_polls);
        assert_eq!(slow.faulty_attempts, slow.faulty_capture_polls);
        assert_eq!(slow.faulty_output_frames, slow.faulty_capture_polls);
        assert_eq!(slow.faulty_max_capture_ms, 30);
        assert!(slow.faulty_resume_keyframes >= slow.faulty_capture_polls - 1);
        assert_eq!(
            slow.faulty_resume_keyframe_frames, slow.faulty_resume_keyframes,
            "every simulated resume poll must emit a keyframe when resume_keyframe is set"
        );
        assert!(!slow.faulty_forgotten);
        assert!(slow.faulty_presented > 0);
        assert!(slow.schedule_delay_over_threshold > 0);
        assert!(slow.poll_interval_over_threshold > 0);
        assert!(
            slow.schedule_delay_over_threshold + 1 >= slow.faulty_capture_polls as usize,
            "each slow poll must delay a healthy poll: {slow:?}"
        );
        assert!(slow.schedule_delay_over_threshold <= slow.faulty_capture_polls as usize);
        assert!(
            slow.poll_interval_over_threshold + 1 >= slow.faulty_capture_polls as usize,
            "each slow poll must stretch a healthy poll interval: {slow:?}"
        );
        assert!(slow.poll_interval_over_threshold <= slow.faulty_capture_polls as usize);
        assert!(slow.schedule_delay_max_us >= 20_000);
        assert!(slow.poll_interval_max_us >= 20_000);
        assert!(slow.healthy_skipped_slots > 0);
        assert!(slow.healthy_delayed_outputs > 0);
        assert!(
            (50..=100).contains(&slow.affected_permille),
            "affected healthy frame share (skipped + delayed slots) must be 5-10%: {slow:?}"
        );
        assert!(slow.healthy_output_frames * 100 >= baseline.healthy_output_frames * 90);
        assert!(slow.healthy_output_frames < baseline.healthy_output_frames);

        // Pure timeout without output: three consecutive overruns quarantine the track with an
        // explicit Overruns reason and removal cleanup drops schedule and diagnostics.
        assert_eq!(timeout.faulty_state, TrackHealthState::Quarantined);
        assert!(timeout.faulty_quarantined);
        assert_eq!(
            timeout.faulty_quarantine_reason,
            Some(TrackQuarantineReason::Overruns)
        );
        assert_eq!(timeout.faulty_capture_polls, 3);
        assert_eq!(timeout.faulty_overruns, 3);
        assert_eq!(timeout.faulty_failures, 3);
        assert_eq!(timeout.faulty_max_capture_ms, 30);
        assert_eq!(timeout.faulty_resume_keyframe_frames, 0);
        assert!(timeout.faulty_forgotten);
        assert_eq!(timeout.schedule_delay_over_threshold, 3);
        assert_eq!(timeout.poll_interval_over_threshold, 3);

        println!(
            "S04 simulated baseline: delay_p95_us={} delay_p99_us={} delay_max_us={} delay_over_threshold={} interval_p95_us={} interval_p99_us={} interval_max_us={} interval_over_threshold={} healthy_polls={} healthy_output_frames={} healthy_skipped_slots={} healthy_delayed_outputs={} affected_permille={} healthy_presented={} present_p95_us={} present_max_us={} present_over_100ms={} present_non_keyframe_p95_us={} inputs={}",
            baseline.schedule_delay_p95_us,
            baseline.schedule_delay_p99_us,
            baseline.schedule_delay_max_us,
            baseline.schedule_delay_over_threshold,
            baseline.poll_interval_p95_us,
            baseline.poll_interval_p99_us,
            baseline.poll_interval_max_us,
            baseline.poll_interval_over_threshold,
            baseline.healthy_polls,
            baseline.healthy_output_frames,
            baseline.healthy_skipped_slots,
            baseline.healthy_delayed_outputs,
            baseline.affected_permille,
            baseline.healthy_presented,
            baseline.present_interval_p95_us,
            baseline.present_interval_max_us,
            baseline.present_interval_over_threshold,
            baseline.present_non_keyframe_p95_us,
            baseline.inputs.len(),
        );
        println!(
            "S04 simulated slow_producer: delay_p95_us={} delay_p99_us={} delay_max_us={} delay_over_threshold={} interval_p95_us={} interval_p99_us={} interval_max_us={} interval_over_threshold={} healthy_polls={} healthy_output_frames={} healthy_presented={} affected_permille={} slow_polls={} slow_resume_keyframes={} slow_resume_keyframe_frames={} slow_state={:?} slow_reason={:?} slow_quarantined={} present_p95_us={} present_max_us={} present_over_100ms={} present_non_keyframe_p95_us={} high_water={}f/{}B inputs={}",
            slow.schedule_delay_p95_us,
            slow.schedule_delay_p99_us,
            slow.schedule_delay_max_us,
            slow.schedule_delay_over_threshold,
            slow.poll_interval_p95_us,
            slow.poll_interval_p99_us,
            slow.poll_interval_max_us,
            slow.poll_interval_over_threshold,
            slow.healthy_polls,
            slow.healthy_output_frames,
            slow.healthy_presented,
            slow.affected_permille,
            slow.faulty_capture_polls,
            slow.faulty_resume_keyframes,
            slow.faulty_resume_keyframe_frames,
            slow.faulty_state,
            slow.faulty_quarantine_reason,
            slow.faulty_quarantined,
            slow.present_interval_p95_us,
            slow.present_interval_max_us,
            slow.present_interval_over_threshold,
            slow.present_non_keyframe_p95_us,
            slow.high_water_frames,
            slow.high_water_bytes,
            slow.inputs.len(),
        );
        println!(
            "S04 simulated timeout_no_output: delay_p95_us={} delay_p99_us={} delay_max_us={} delay_over_threshold={} interval_over_threshold={} healthy_output_frames={} timeout_polls={} timeout_overruns={} timeout_failures={} reason={:?} quarantined={} forgotten={} inputs={}",
            timeout.schedule_delay_p95_us,
            timeout.schedule_delay_p99_us,
            timeout.schedule_delay_max_us,
            timeout.schedule_delay_over_threshold,
            timeout.poll_interval_over_threshold,
            timeout.healthy_output_frames,
            timeout.faulty_capture_polls,
            timeout.faulty_overruns,
            timeout.faulty_failures,
            timeout.faulty_quarantine_reason,
            timeout.faulty_quarantined,
            timeout.faulty_forgotten,
            timeout.inputs.len(),
        );
    }

    #[test]
    fn s04_video_burst_rechecks_reliable_control_every_eight_shards() {
        let total = 33;
        let mut offset = 0;
        let mut bursts = 0;
        let mut controls = VecDeque::from([10, 11, 12]);
        let mut delivered = Vec::new();
        while let Some((start, end)) = video_burst_range(offset, total) {
            if let Some(control) = controls.pop_front() {
                delivered.push(control);
            }
            assert!(end - start <= VIDEO_SHARD_BURST);
            offset = end;
            bursts += 1;
        }
        assert_eq!(offset, total);
        assert_eq!(bursts, 5);
        delivered.extend(controls);
        assert_eq!(delivered, vec![10, 11, 12]);
    }

    #[test]
    fn queue_rejection_and_pending_admission_preserve_real_failure_streak() {
        let t0 = Instant::now();
        let period = Duration::from_micros(1_000_000 / 60);
        let mut scheduler = TrackScheduler::new(4);
        let plan = scheduler.poll_plan(&[9], t0, period)[0];
        let mut now = t0;
        for attempt in 1..=2u32 {
            now += Duration::from_millis(1);
            let report = scheduler.record_result(
                9,
                now,
                period,
                &plan,
                CaptureResult::Failure,
                Duration::from_millis(1),
            );
            assert_eq!(report.health.consecutive_failures, attempt);
        }
        for result in [
            CaptureResult::QueueRejected,
            CaptureResult::AdmissionPending,
            CaptureResult::QueueRejected,
        ] {
            now += Duration::from_millis(1);
            let report =
                scheduler.record_result(9, now, period, &plan, result, Duration::from_millis(1));
            assert!(!report.overrun, "{result:?} stayed within the poll budget");
            assert_eq!(
                report.health.consecutive_failures, 2,
                "{result:?} must not clear the real failure streak"
            );
            assert_eq!(
                report.health.failures, 2,
                "{result:?} must not record a real failure"
            );
            assert_eq!(
                report.health.attempts, 2,
                "{result:?} must not record a send attempt or success"
            );
            assert!(!report.health.quarantined);
            assert_eq!(report.quarantined_now, None);
        }
    }

    #[test]
    fn queue_rejection_and_pending_admission_overruns_never_advance_no_output_isolation() {
        let t0 = Instant::now();
        let period = Duration::from_micros(1_000_000 / 60);
        let mut scheduler = TrackScheduler::new(4);
        let plan = scheduler.poll_plan(&[9], t0, period)[0];
        let over = plan.budget + Duration::from_millis(5);
        assert!(
            over <= plan.hard_cap,
            "the synthetic overrun must stay below the hard cap"
        );
        let mut now = t0;
        for (cycle, result) in [
            CaptureResult::QueueRejected,
            CaptureResult::AdmissionPending,
            CaptureResult::QueueRejected,
            CaptureResult::AdmissionPending,
        ]
        .into_iter()
        .enumerate()
        {
            now += over;
            let report = scheduler.record_result(9, now, period, &plan, result, over);
            assert!(report.overrun, "{result:?} overrun must be reported");
            assert_eq!(
                report.health.consecutive_no_output_overruns, 0,
                "{result:?} produced a valid frame and is not a backend no-output poll"
            );
            assert_eq!(report.health.overruns, cycle as u64 + 1);
            assert_eq!(report.health.attempts, 0);
            assert_eq!(report.health.failures, 0);
            assert!(!report.health.quarantined);
            assert_eq!(report.quarantined_now, None);
            assert!(!scheduler.is_quarantined(9));
        }
    }

    /// Real asynchronous encoders (FFmpeg and Media Foundation) may submit work successfully and
    /// return no frame while they warm up. A warm-up poll within the latency budget is an idle
    /// poll: it resets the no-output streak and cooldown, so any number of within-budget empty
    /// polls stays Healthy and the first frame admitted by the shared queue resumes normal output.
    #[test]
    fn s04_async_warmup_within_budget_never_isolates_and_admitted_output_resumes() {
        let period = Duration::from_micros(1_000_000 / 144);
        let t0 = Instant::now();
        let mut scheduler = TrackScheduler::new(60);
        let (queue_tx, _queue_rx) = async_video_queue::<u32>(HOST_VIDEO_QUEUE_LIMITS);
        let mut now = t0;
        for poll in 1..=5u32 {
            let plan = scheduler.poll_plan(&[9], now, period)[0];
            assert!(!plan.resume_keyframe, "within-budget idle polls never cool");
            assert!(
                Duration::from_millis(2) <= plan.budget,
                "the synthetic warm-up poll must stay inside the budget"
            );
            now += Duration::from_millis(2);
            let report = scheduler.record_result(
                9,
                now,
                period,
                &plan,
                CaptureResult::NoOutput,
                Duration::from_millis(2),
            );
            assert!(!report.overrun, "poll {poll} stayed within the budget");
            assert!(!report.cooling, "poll {poll} must not cool");
            assert_eq!(report.health.consecutive_no_output_overruns, 0);
            assert_eq!(report.health.overruns, 0);
            assert_eq!(report.health.attempts, 0);
            assert_eq!(report.health.failures, 0);
            assert_eq!(report.health.state, TrackHealthState::Healthy);
            assert!(!report.health.quarantined);
            assert_eq!(report.quarantined_now, None);
            assert!(!scheduler.is_quarantined(9));
        }
        // Warm-up finishes: the encoder emits a complete frame and the production shared queue
        // admits it, so accounting moves from empty polls to a real send success.
        let plan = scheduler.poll_plan(&[9], now, period)[0];
        now += Duration::from_millis(2);
        assert!(queue_tx.push(9, 0, 4096, true, now));
        let report = scheduler.record_result(
            9,
            now,
            period,
            &plan,
            CaptureResult::Output,
            Duration::from_millis(2),
        );
        assert_eq!(report.health.attempts, 1);
        assert_eq!(report.health.consecutive_no_output_overruns, 0);
        assert_eq!(report.health.state, TrackHealthState::Healthy);
        assert!(!scheduler.is_quarantined(9));
        assert_eq!(queue_tx.stats().high_water_frames, 1);
    }

    /// Over-budget asynchronous warm-up (successful call with no frame, elapsed above the soft
    /// budget but below the hard cap): two consecutive no-output overruns cool the track, and a
    /// resume poll that delivers an admitted frame clears both the cooldown and the streak.
    #[test]
    fn s04_async_warmup_over_budget_recovers_when_output_returns_before_third_overrun() {
        let period = Duration::from_micros(1_000_000 / 144);
        let t0 = Instant::now();
        let mut scheduler = TrackScheduler::new(60);
        let (queue_tx, _queue_rx) = async_video_queue::<u32>(HOST_VIDEO_QUEUE_LIMITS);
        let elapsed = Duration::from_millis(30);
        let mut now = t0;
        for streak in 1..=2u32 {
            let plan = scheduler.poll_plan(&[9], now, period)[0];
            assert!(
                elapsed > plan.budget && elapsed <= plan.hard_cap,
                "warm-up poll must exceed the soft budget without crossing the hard cap"
            );
            let finished = now + elapsed;
            let report = scheduler.record_result(
                9,
                finished,
                period,
                &plan,
                CaptureResult::NoOutput,
                elapsed,
            );
            assert!(report.overrun);
            assert!(report.cooling);
            assert_eq!(report.health.state, TrackHealthState::Slow);
            assert_eq!(report.health.consecutive_no_output_overruns, streak);
            assert_eq!(report.health.overruns, u64::from(streak));
            assert_eq!(report.health.attempts, 0);
            assert_eq!(report.health.failures, 0);
            assert_eq!(report.health.cooldown_remaining, Duration::from_millis(500));
            assert!(!report.health.quarantined);
            assert_eq!(report.quarantined_now, None);
            now = finished + Duration::from_millis(500);
            let resume = scheduler.poll_plan(&[9], now, period);
            assert_eq!(resume.len(), 1);
            assert!(resume[0].resume_keyframe);
        }
        // Third poll completes warm-up: the resume poll produces a frame admitted by the shared
        // queue within budget and clears cooldown and the no-output streak.
        let plan = scheduler.poll_plan(&[9], now, period)[0];
        assert!(plan.resume_keyframe);
        let finished = now + Duration::from_millis(2);
        assert!(queue_tx.push(9, 0, 4096, true, finished));
        let report = scheduler.record_result(
            9,
            finished,
            period,
            &plan,
            CaptureResult::Output,
            Duration::from_millis(2),
        );
        assert!(!report.overrun);
        assert!(!report.cooling);
        assert_eq!(report.health.state, TrackHealthState::Healthy);
        assert_eq!(report.health.consecutive_no_output_overruns, 0);
        assert_eq!(report.health.overruns, 2);
        assert_eq!(report.health.attempts, 1);
        assert_eq!(report.health.failures, 0);
        assert!(!report.health.quarantined);
        assert_eq!(report.quarantined_now, None);
        assert!(!scheduler.is_quarantined(9));
    }

    /// Over-budget asynchronous warm-up that keeps returning success with no frame is
    /// quarantined on the third consecutive no-output overrun (established policy, an explicit
    /// trade-off documented on SLOW_TRACK_MAX_CONSECUTIVE_NO_OUTPUT_OVERRUNS). Output arriving
    /// afterwards does not lift the isolation: the scheduler stops planning the track and the
    /// media loop removes it until a fresh Configure.
    #[test]
    fn s04_async_warmup_over_budget_isolates_on_third_overrun_and_output_cannot_lift_it() {
        let period = Duration::from_micros(1_000_000 / 144);
        let t0 = Instant::now();
        let mut scheduler = TrackScheduler::new(60);
        let elapsed = Duration::from_millis(30);
        let mut now = t0;
        let mut third_plan = None;
        for streak in 1..=3u32 {
            let plan = scheduler.poll_plan(&[9], now, period)[0];
            assert!(elapsed > plan.budget && elapsed <= plan.hard_cap);
            let finished = now + elapsed;
            let report = scheduler.record_result(
                9,
                finished,
                period,
                &plan,
                CaptureResult::NoOutput,
                elapsed,
            );
            assert!(report.overrun);
            assert_eq!(report.health.consecutive_no_output_overruns, streak);
            assert_eq!(report.health.overruns, u64::from(streak));
            assert_eq!(report.health.attempts, 0);
            assert_eq!(report.health.failures, 0);
            if streak < 3 {
                assert!(report.cooling);
                assert_eq!(report.health.state, TrackHealthState::Slow);
                assert_eq!(report.quarantined_now, None);
                assert!(!report.health.quarantined);
                assert_eq!(report.health.cooldown_remaining, Duration::from_millis(500));
                now = finished + Duration::from_millis(500);
                let resume = scheduler.poll_plan(&[9], now, period);
                assert_eq!(resume.len(), 1);
                assert!(resume[0].resume_keyframe);
            } else {
                assert!(!report.cooling);
                assert_eq!(report.health.state, TrackHealthState::Quarantined);
                assert_eq!(
                    report.health.quarantine_reason,
                    Some(TrackQuarantineReason::Overruns)
                );
                assert_eq!(
                    report.quarantined_now,
                    Some(TrackQuarantineReason::Overruns)
                );
                assert_eq!(report.health.cooldown_remaining, Duration::ZERO);
                assert!(report.health.quarantined);
                assert!(scheduler.is_quarantined(9));
                third_plan = Some(plan);
            }
        }
        let later = now + Duration::from_secs(1);
        assert!(scheduler.poll_plan(&[9], later, period).is_empty());
        let plan = third_plan.expect("third warm-up poll plan");
        let report = scheduler.record_result(
            9,
            later,
            period,
            &plan,
            CaptureResult::Output,
            Duration::from_millis(2),
        );
        assert!(
            scheduler.is_quarantined(9),
            "output arriving after the third overrun must not lift isolation"
        );
        let snapshot = scheduler.snapshot(9, later).expect("quarantined snapshot");
        assert_eq!(snapshot.state, TrackHealthState::Quarantined);
        assert_eq!(
            snapshot.quarantine_reason,
            Some(TrackQuarantineReason::Overruns)
        );
        assert_eq!(report.health.state, TrackHealthState::Quarantined);
        assert_eq!(report.quarantined_now, None);
    }

    /// Mirrors the production media-loop send accounting: an encoded logical frame is offered to
    /// the production shared queue with `HOST_VIDEO_QUEUE_LIMITS`; admission is `Output`,
    /// rejection by send-queue backpressure is `QueueRejected` (never `NoOutput`). Four
    /// consecutive over-budget rejections in a two-track session cool the backpressured track but
    /// keep the no-output streak at zero and never isolate it; a healthy track polled in the same
    /// ticks also reports `QueueRejected` without cooling or losing health. Once queue entries
    /// expire, the next resumed keyframe is admitted and counts as a real send success.
    #[test]
    fn s04_queue_backpressure_overruns_cool_but_never_count_as_no_output_or_isolate() {
        let period = Duration::from_micros(1_000_000 / 144);
        let t0 = Instant::now();
        let mut scheduler = TrackScheduler::new(60);
        let (queue_tx, _queue_rx) = async_video_queue::<u32>(HOST_VIDEO_QUEUE_LIMITS);
        let elapsed = Duration::from_millis(30);
        let mut now = t0;
        let mut slow_seq = 0u32;
        let mut healthy_seq = 0u32;
        for cycle in 0..4u64 {
            let plan = scheduler
                .poll_plan(&[60, 9], now, period)
                .into_iter()
                .find(|plan| plan.track_id == 9)
                .expect("backpressured track is pollable");
            assert!(elapsed > plan.budget && elapsed <= plan.hard_cap);
            let finished = now + elapsed;
            // Fill the production shared queue through the same AsyncVideoSender the media loop
            // uses; four fresh frames model a consumer that is momentarily behind.
            assert!(queue_tx.push(60, healthy_seq, 4096, true, finished));
            healthy_seq += 1;
            for _ in 0..3 {
                assert!(queue_tx.push(60, healthy_seq, 4096, false, finished));
                healthy_seq += 1;
            }
            assert_eq!(queue_tx.stats().high_water_frames, 4);
            let admitted = queue_tx.push(9, slow_seq, 4096, plan.resume_keyframe, finished);
            slow_seq += 1;
            assert!(
                !admitted,
                "cycle {cycle}: a full shared queue must reject the produced frame"
            );
            let outcome = if admitted {
                CaptureResult::Output
            } else {
                CaptureResult::QueueRejected
            };
            let report = scheduler.record_result(9, finished, period, &plan, outcome, elapsed);
            assert!(report.overrun);
            assert_eq!(
                report.health.consecutive_no_output_overruns, 0,
                "backpressure produced a frame and is not a backend no-output timeout"
            );
            assert_eq!(report.health.failures, 0);
            assert_eq!(report.health.consecutive_failures, 0);
            assert_eq!(
                report.health.attempts, 0,
                "rejected frames are not send successes"
            );
            assert_eq!(report.health.overruns, cycle + 1);
            assert!(report.cooling);
            assert_eq!(report.health.state, TrackHealthState::Slow);
            assert_eq!(report.health.cooldown_remaining, Duration::from_millis(500));
            assert!(!report.health.quarantined);
            assert_eq!(report.quarantined_now, None);
            assert!(!scheduler.is_quarantined(9));
            // Interleave the healthy track in the same tick: it stays within budget but its
            // produced frame is rejected by the same full shared queue.
            let healthy_plan = scheduler
                .poll_plan(&[60, 9], finished, period)
                .into_iter()
                .find(|plan| plan.track_id == 60)
                .expect("healthy track stays pollable while track 9 cools");
            let healthy_finished = finished + Duration::from_millis(2);
            assert!(!queue_tx.push(60, healthy_seq, 4096, false, healthy_finished));
            healthy_seq += 1;
            let healthy_report = scheduler.record_result(
                60,
                healthy_finished,
                period,
                &healthy_plan,
                CaptureResult::QueueRejected,
                Duration::from_millis(2),
            );
            assert!(!healthy_report.overrun);
            assert!(!healthy_report.cooling);
            assert_eq!(healthy_report.health.state, TrackHealthState::Healthy);
            assert_eq!(healthy_report.health.consecutive_no_output_overruns, 0);
            assert_eq!(healthy_report.health.attempts, 0);
            assert_eq!(healthy_report.health.failures, 0);
            assert!(!healthy_report.health.quarantined);
            assert_eq!(healthy_report.quarantined_now, None);
            assert!(!scheduler.is_quarantined(60));
            now = finished + Duration::from_millis(500);
            assert!(
                scheduler
                    .poll_plan(&[60, 9], now, period)
                    .iter()
                    .any(|plan| plan.track_id == 9 && plan.resume_keyframe),
                "cycle {cycle}: cooldown must end behind a forced keyframe"
            );
        }
        // Recovery: the earlier queue entries are older than the 100 ms max age, so the resumed
        // keyframe is admitted and counts as a real send success that clears cooldown.
        let plan = scheduler
            .poll_plan(&[60, 9], now, period)
            .into_iter()
            .find(|plan| plan.track_id == 9)
            .expect("backpressured track resumes after cooldown");
        assert!(plan.resume_keyframe);
        let finished = now + Duration::from_millis(2);
        assert!(
            queue_tx.push(9, slow_seq, 4096, true, finished),
            "expired queue entries must free capacity for the resumed keyframe"
        );
        let report = scheduler.record_result(
            9,
            finished,
            period,
            &plan,
            CaptureResult::Output,
            Duration::from_millis(2),
        );
        assert!(!report.overrun);
        assert!(!report.cooling);
        assert_eq!(report.health.state, TrackHealthState::Healthy);
        assert_eq!(report.health.consecutive_no_output_overruns, 0);
        assert_eq!(report.health.attempts, 1);
        assert_eq!(report.health.failures, 0);
        assert_eq!(report.health.overruns, 4);
        assert!(!scheduler.is_quarantined(9));
        assert!(!scheduler.is_quarantined(60));
        assert!(queue_tx.stats().rejected_frames >= 8);
    }

    /// Deterministic interleaving of production send backpressure with slow-track scheduling.
    /// Track 60 is healthy at 60 Hz; track 144 blocks the serial media thread for 30 ms per poll
    /// and produces a frame each time. A 10 Hz simulated queue consumer keeps the bounded shared
    /// queue under backpressure, so the healthy track accumulates many `QueueRejected` results
    /// (produced frames rejected by the full queue) while the slow producer's resumed keyframes
    /// are admitted and cool it. Across five simulated seconds the slow track is cooled and
    /// resumed repeatedly behind a forced keyframe and is never isolated; the healthy track
    /// absorbs backpressure without being isolated and without recording failures or no-output
    /// overruns, and its scheduling delay stays inside the existing scheduler bounds. The
    /// focused queue-backpressure test above covers the slow track's own rejected overruns.
    /// This is a scheduling/queue simulation only; it makes no end-to-end presentation or
    /// production input-delivery claim.
    #[test]
    fn s04_send_backpressure_interleaves_with_slow_producer_without_isolating_or_stalling_healthy_track()
     {
        const RUN_US: u64 = 5 * 1_000_000;
        let period = Duration::from_micros(1_000_000 / 144);
        let period_us = period.as_micros() as u64;
        let t0 = Instant::now();
        let mut queue = BoundedVideoQueue::new(HOST_VIDEO_QUEUE_LIMITS);
        let mut scheduler = TrackScheduler::new(60);
        let active_tracks = [60u16, 144u16];
        let mut now_us = 0u64;
        let mut next_tick_us = 0u64;
        let mut next_consume_us = 0u64;
        let mut next_healthy_us = 0u64;
        let mut healthy_seq = 0u32;
        let mut slow_seq = 0u32;
        let mut healthy_schedule_delays_us = Vec::new();
        let mut healthy_poll_intervals_us = Vec::new();
        let mut healthy_last_start_us: Option<u64> = None;
        let mut healthy_polls = 0u64;
        let mut healthy_admitted = 0u64;
        let mut healthy_rejected = 0u64;
        let mut slow_polls = 0u64;
        let mut slow_admitted = 0u64;
        let mut slow_rejected = 0u64;
        let mut slow_resume_keyframes = 0u64;
        let mut slow_resume_keyframe_frames = 0u64;
        while now_us < RUN_US {
            let tick_planned_us = next_tick_us;
            if now_us < next_tick_us {
                now_us = next_tick_us;
            }
            if now_us >= RUN_US {
                break;
            }
            let tick_started_us = now_us;
            next_tick_us = tick_started_us + period_us;
            let plans =
                scheduler.poll_plan(&active_tracks, t0 + Duration::from_micros(now_us), period);
            for plan in plans {
                let track_id = plan.track_id;
                let poll_started_us = now_us;
                let forced_keyframe = plan.resume_keyframe;
                let elapsed_us: u64;
                let emitted: Option<(u32, bool)>;
                if track_id == 60 {
                    healthy_polls += 1;
                    healthy_schedule_delays_us
                        .push(poll_started_us.saturating_sub(tick_planned_us));
                    if let Some(previous) = healthy_last_start_us.replace(poll_started_us) {
                        healthy_poll_intervals_us.push(poll_started_us - previous);
                    }
                    elapsed_us = 2_000;
                    if now_us >= next_healthy_us {
                        while next_healthy_us <= now_us {
                            next_healthy_us += 1_000_000 / 60;
                        }
                        let seq = healthy_seq;
                        healthy_seq += 1;
                        // A 12-frame GOP at 60 Hz refreshes the healthy track's dependency
                        // chain about every 200 ms so the shared queue stays under real
                        // backpressure instead of latching on a 2 s keyframe cadence.
                        emitted = Some((seq, forced_keyframe || seq % 12 == 0));
                    } else {
                        emitted = None;
                    }
                } else {
                    elapsed_us = 30_000;
                    if forced_keyframe {
                        slow_resume_keyframes += 1;
                    }
                    let seq = slow_seq;
                    slow_seq += 1;
                    emitted = Some((seq, forced_keyframe || seq % 120 == 0));
                    slow_polls += 1;
                }
                let finished_us = now_us + elapsed_us;
                // Simulated 10 Hz consumer pops every due 100 ms slot on its own cadence while
                // the serial media thread is inside capture, then the produced frame is offered
                // to the bounded shared queue with production limits.
                while next_consume_us <= finished_us {
                    queue.pop_front(t0 + Duration::from_micros(next_consume_us));
                    next_consume_us += 100_000;
                }
                now_us = finished_us;
                let outcome = if let Some((seq, is_keyframe)) = emitted {
                    let admitted = queue.push(
                        track_id,
                        (track_id, seq),
                        4096,
                        is_keyframe,
                        t0 + Duration::from_micros(finished_us),
                    );
                    if track_id == 60 {
                        if admitted {
                            healthy_admitted += 1;
                        } else {
                            healthy_rejected += 1;
                        }
                    } else {
                        if admitted {
                            slow_admitted += 1;
                        } else {
                            slow_rejected += 1;
                        }
                        if forced_keyframe && is_keyframe {
                            slow_resume_keyframe_frames += 1;
                        }
                    }
                    if admitted {
                        CaptureResult::Output
                    } else {
                        CaptureResult::QueueRejected
                    }
                } else {
                    CaptureResult::NoOutput
                };
                let report = scheduler.record_result(
                    track_id,
                    t0 + Duration::from_micros(now_us),
                    period,
                    &plan,
                    outcome,
                    Duration::from_micros(elapsed_us),
                );
                assert!(
                    report.quarantined_now.is_none(),
                    "backpressure interleaving must not isolate track {track_id}: {report:?}"
                );
            }
        }
        let end_now = t0 + Duration::from_micros(RUN_US);
        let healthy = scheduler.snapshot(60, end_now).expect("healthy snapshot");
        let slow = scheduler.snapshot(144, end_now).expect("slow snapshot");
        assert!(
            healthy_rejected >= 3,
            "the healthy track must absorb at least three backpressure rejections: {healthy_rejected}"
        );
        assert_eq!(slow_admitted + slow_rejected, slow_polls);
        assert!(healthy_admitted > 0);
        assert_eq!(healthy.state, TrackHealthState::Healthy);
        assert_eq!(healthy.failures, 0);
        assert_eq!(healthy.consecutive_failures, 0);
        assert_eq!(healthy.overruns, 0);
        assert_eq!(healthy.consecutive_no_output_overruns, 0);
        assert_eq!(healthy.attempts, healthy_admitted);
        assert!(!healthy.quarantined);
        assert!(!scheduler.is_quarantined(60));
        assert_eq!(slow.state, TrackHealthState::Slow);
        assert_eq!(slow.failures, 0);
        assert_eq!(slow.consecutive_failures, 0);
        assert_eq!(slow.consecutive_no_output_overruns, 0);
        assert_eq!(slow.overruns, slow_polls);
        assert_eq!(slow.attempts, slow_admitted);
        assert_eq!(slow.quarantine_reason, None);
        assert!(!slow.quarantined);
        assert!(!scheduler.is_quarantined(144));
        assert!(
            slow_polls >= 6 && slow_polls <= 12,
            "slow_polls={slow_polls}"
        );
        assert!(slow_resume_keyframes >= slow_polls - 1);
        assert_eq!(
            slow_resume_keyframe_frames, slow_resume_keyframes,
            "every resumed slow poll must emit a keyframe when resume_keyframe is set"
        );
        let delay_threshold_us = period_us * 2;
        let delay_over_threshold = healthy_schedule_delays_us
            .iter()
            .filter(|delay| **delay > delay_threshold_us)
            .count();
        let delay_p95_us = percentile(&mut healthy_schedule_delays_us, 95);
        let delay_max_us = healthy_schedule_delays_us.last().copied().unwrap_or(0);
        let interval_over_threshold = healthy_poll_intervals_us
            .iter()
            .filter(|interval| **interval > delay_threshold_us)
            .count();
        let interval_p95_us = percentile(&mut healthy_poll_intervals_us, 95);
        let interval_max_us = healthy_poll_intervals_us.last().copied().unwrap_or(0);
        assert!(
            delay_p95_us <= 2_000,
            "healthy scheduling delay p95 must stay bounded: {delay_p95_us}"
        );
        assert!(
            delay_max_us <= 60_000,
            "healthy scheduling delay max must stay bounded by one slow poll: {delay_max_us}"
        );
        assert!(
            delay_over_threshold <= slow_polls as usize,
            "healthy scheduling stalls must be bounded by the throttled slow polls"
        );
        assert!(
            interval_p95_us <= 20_000,
            "healthy poll interval p95 must stay bounded: {interval_p95_us}"
        );
        assert!(
            interval_max_us <= 60_000,
            "healthy poll interval max must stay bounded by one slow poll: {interval_max_us}"
        );
        assert!(
            interval_over_threshold <= slow_polls as usize,
            "stretched healthy intervals must be bounded by the throttled slow polls"
        );
        println!(
            "S04 backpressure interleaving simulation: healthy_polls={healthy_polls} healthy_admitted={healthy_admitted} healthy_rejected={healthy_rejected} slow_polls={slow_polls} slow_admitted={slow_admitted} slow_rejected={slow_rejected} slow_resume_keyframes={slow_resume_keyframes} slow_resume_keyframe_frames={slow_resume_keyframe_frames} delay_p95_us={delay_p95_us} delay_max_us={delay_max_us} interval_p95_us={interval_p95_us} interval_max_us={interval_max_us}"
        );
    }

    #[test]
    fn adaptive_track_encode_margin_avoids_spurious_4k_p8_cooldown() {
        use prismadesk_proto::ChromaFormat;
        assert_eq!(
            track_encode_margin(1920, 1080, ChromaFormat::Yuv420),
            Duration::from_millis(16)
        );
        assert_eq!(
            track_encode_margin(3840, 2160, ChromaFormat::Yuv444Native),
            Duration::from_millis(32)
        );
        assert_eq!(
            track_encode_margin(3840, 2160, ChromaFormat::Yuv444DualNv12),
            Duration::from_millis(48)
        );

        let t0 = Instant::now();
        let period = Duration::from_micros(1_000_000 / 160);
        let mut scheduler = TrackScheduler::new(60);
        let mut margins = BTreeMap::new();
        margins.insert(1, track_encode_margin(3840, 2160, ChromaFormat::Yuv444Native));
        margins.insert(2, track_encode_margin(3840, 2160, ChromaFormat::Yuv444Native));
        let plans = scheduler.poll_plan_with_margins(&[1, 2], &margins, t0, period);
        assert_eq!(plans[0].budget, Duration::from_millis(33));

        // 25 ms P8 wake-up on 4K 4:4:4 multi-monitor must NOT cool the track.
        let wake = scheduler.record_result(
            1,
            t0 + Duration::from_millis(25),
            period,
            &plans[0],
            CaptureResult::Output,
            Duration::from_millis(25),
        );
        assert!(!wake.overrun);
        assert!(!wake.cooling);
        assert_eq!(wake.health.state, TrackHealthState::Healthy);

        // 35 ms genuinely exceeds the 33 ms budget and still triggers cooldown.
        let slow = scheduler.record_result(
            1,
            t0 + Duration::from_millis(60),
            period,
            &plans[0],
            CaptureResult::Output,
            Duration::from_millis(35),
        );
        assert!(slow.overrun);
        assert!(slow.cooling);
        assert_eq!(slow.health.state, TrackHealthState::Slow);
    }
}
