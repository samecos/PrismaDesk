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
    Overruns,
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
    /// Overruns since the last successful output frame that fit the budget.
    pub consecutive_overruns: u32,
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
            consecutive_overruns: 0,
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
/// A single track gets the full single-track budget (`period / 2`, clamped to 1..=8 ms). With
/// multiple pollable tracks the budget is split evenly so each track still gets at least 1 ms and
/// no stream is polled with a zero timeout. Tracks that are cooling down or quarantined are
/// excluded from the divisor, so a stalled monitor cannot shrink the healthy tracks' wait window.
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
/// already delaying every other track on the shared media thread.
pub const TRACK_ENCODE_MARGIN: Duration = Duration::from_millis(16);
/// Minimum cooldown measured in polling ticks after an overrun.
pub const SLOW_TRACK_COOLDOWN_TICKS: u32 = 32;
/// Minimum cooldown elapsed time after an overrun.
pub const SLOW_TRACK_COOLDOWN_MIN: Duration = Duration::from_millis(500);
/// Consecutive overrun polls before a persistently slow track is quarantined.
pub const SLOW_TRACK_MAX_CONSECUTIVE_OVERRUNS: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureResult {
    /// The backend produced at least one complete logical frame that was admitted for send.
    Output,
    /// The backend returned successfully but produced no admitted frame (empty or invalid poll).
    NoOutput,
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
    /// The track just left cooldown; call `force_keyframe` before polling it.
    pub resume_keyframe: bool,
}

/// Outcome of one poll, including the separate slow-track report.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrackPollReport {
    pub health: TrackHealthSnapshot,
    /// The poll exceeded `TrackPollPlan::budget`.
    pub overrun: bool,
    /// This overrun put the track into a new cooldown window.
    pub cooldown_started: bool,
    /// Set when this poll caused the track to become quarantined.
    pub quarantined_now: Option<TrackQuarantineReason>,
}

#[derive(Debug, Default)]
struct TrackSchedule {
    cooldown_until: Option<Instant>,
    consecutive_overruns: u32,
    overruns: u64,
    slow_quarantined: bool,
    last_elapsed: Option<Duration>,
    max_elapsed: Duration,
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

    /// Drops the polling schedule of one reconfigured or removed track.
    pub fn clear_schedule(&mut self, track_id: u16) {
        self.schedules.remove(&track_id);
    }

    pub fn is_quarantined(&self, track_id: u16) -> bool {
        self.health.is_quarantined(track_id)
            || self
                .schedules
                .get(&track_id)
                .is_some_and(|schedule| schedule.slow_quarantined)
    }

    /// Returns the tracks pollable at `now` and the timeout/budget for each poll.
    pub fn poll_plan(
        &mut self,
        track_ids: &[u16],
        now: Instant,
        period: Duration,
    ) -> Vec<TrackPollPlan> {
        let mut pollable = Vec::new();
        {
            let health = &self.health;
            let schedules = &mut self.schedules;
            for &track_id in track_ids {
                let schedule = schedules.entry(track_id).or_default();
                if health.is_quarantined(track_id) || schedule.slow_quarantined {
                    continue;
                }
                if schedule.cooldown_until.is_some_and(|until| now < until) {
                    continue;
                }
                pollable.push(track_id);
            }
        }
        let timeout_ms = track_capture_timeout_ms(pollable.len(), period);
        let budget =
            Duration::from_millis(u64::from(timeout_ms)).saturating_add(TRACK_ENCODE_MARGIN);
        pollable
            .into_iter()
            .map(|track_id| TrackPollPlan {
                track_id,
                timeout_ms,
                budget,
                resume_keyframe: self
                    .schedules
                    .get(&track_id)
                    .is_some_and(|schedule| schedule.cooldown_until.is_some()),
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
        let health_quarantined = self.health.is_quarantined(track_id);
        let mut slow_quarantine_now = false;
        {
            let schedule = self.schedules.entry(track_id).or_default();
            schedule.last_elapsed = Some(elapsed);
            schedule.max_elapsed = schedule.max_elapsed.max(elapsed);
            if overrun && !schedule.slow_quarantined && !health_quarantined {
                schedule.overruns = schedule.overruns.saturating_add(1);
                schedule.consecutive_overruns = schedule.consecutive_overruns.saturating_add(1);
                if schedule.consecutive_overruns >= SLOW_TRACK_MAX_CONSECUTIVE_OVERRUNS {
                    schedule.slow_quarantined = true;
                    schedule.cooldown_until = None;
                    slow_quarantine_now = true;
                } else {
                    schedule.cooldown_until = Some(
                        now + period
                            .saturating_mul(SLOW_TRACK_COOLDOWN_TICKS)
                            .max(SLOW_TRACK_COOLDOWN_MIN),
                    );
                }
            } else if !overrun {
                schedule.cooldown_until = None;
                if matches!(result, CaptureResult::Output) {
                    schedule.consecutive_overruns = 0;
                }
            } else {
                schedule.cooldown_until = None;
            }
        }
        match result {
            CaptureResult::Output => {
                self.health.record_success(track_id, elapsed);
            }
            CaptureResult::NoOutput => {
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
            } else if slow_quarantine_now {
                Some(TrackQuarantineReason::Overruns)
            } else {
                None
            }
        } else {
            None
        };
        if quarantined_now.is_some()
            && let Some(schedule) = self.schedules.get_mut(&track_id)
        {
            schedule.cooldown_until = None;
        }
        let cooldown_started = self
            .schedules
            .get(&track_id)
            .is_some_and(|schedule| schedule.cooldown_until.is_some());
        let health = self
            .snapshot(track_id, now)
            .expect("recorded track must have a snapshot");
        TrackPollReport {
            health,
            overrun,
            cooldown_started,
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
        let cooldown_remaining = schedule
            .and_then(|schedule| schedule.cooldown_until)
            .map_or(Duration::ZERO, |until| until.saturating_duration_since(now));
        let overruns = schedule.map_or(0, |schedule| schedule.overruns);
        let consecutive_overruns = schedule.map_or(0, |schedule| schedule.consecutive_overruns);
        let slow_quarantined = schedule.is_some_and(|schedule| schedule.slow_quarantined);
        if let Some(schedule) = schedule {
            if let Some(last) = schedule.last_elapsed {
                snapshot.last_capture = Some(last);
            }
            snapshot.max_capture = snapshot.max_capture.max(schedule.max_elapsed);
        }
        let health_quarantined = self.health.is_quarantined(track_id);
        let quarantined = health_quarantined || slow_quarantined;
        snapshot.quarantined = quarantined;
        snapshot.overruns = overruns;
        snapshot.consecutive_overruns = consecutive_overruns;
        snapshot.cooldown_remaining = if quarantined {
            Duration::ZERO
        } else {
            cooldown_remaining
        };
        snapshot.state = if quarantined {
            TrackHealthState::Quarantined
        } else if cooldown_remaining > Duration::ZERO {
            TrackHealthState::Slow
        } else if snapshot.consecutive_failures > 0 {
            TrackHealthState::Failed
        } else {
            TrackHealthState::Healthy
        };
        snapshot.quarantine_reason = if health_quarantined {
            Some(TrackQuarantineReason::Failures)
        } else if slow_quarantined {
            Some(TrackQuarantineReason::Overruns)
        } else {
            None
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

/// Human-readable quarantine reason for a track that exhausted its slow-track budget.
pub fn overrun_quarantine_message(
    report: &TrackPollReport,
    plan: &TrackPollPlan,
    elapsed: Duration,
) -> String {
    format!(
        "capture/encode exceeded the per-track latency budget: {} consecutive overruns, last {} ms > {} ms",
        report.health.consecutive_overruns,
        elapsed.as_millis(),
        plan.budget.as_millis()
    )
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
        assert!(!at_budget.cooldown_started);
        assert_eq!(at_budget.health.state, TrackHealthState::Healthy);

        let over = Duration::from_millis(30);
        let started_at = t0 + plan.budget + Duration::from_millis(1);
        let cooled =
            scheduler.record_result(144, started_at, period, &plan, CaptureResult::Output, over);
        assert!(cooled.overrun);
        assert!(cooled.cooldown_started);
        assert_eq!(cooled.health.state, TrackHealthState::Slow);
        assert_eq!(cooled.health.overruns, 1);
        assert_eq!(cooled.health.consecutive_overruns, 1);
        assert_eq!(cooled.health.last_capture, Some(over));
        assert_eq!(cooled.health.max_capture, over);
        assert_eq!(
            cooled.health.cooldown_remaining,
            Duration::from_millis(500),
            "32 ticks at 144 Hz is 222 ms, so the 500 ms floor wins"
        );
        assert!(!cooled.health.quarantined);
        assert_eq!(cooled.health.failures, 0);

        let cooldown_until = started_at + Duration::from_millis(500);
        let cooling_now = started_at + Duration::from_millis(10);
        let plans = scheduler.poll_plan(&[60, 144], cooling_now, period);
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].track_id, 60);
        assert_eq!(
            plans[0].timeout_ms, 3,
            "a single pollable track regains the full wait share"
        );
        let snapshot = scheduler
            .snapshot(144, cooling_now)
            .expect("slow track report");
        assert_eq!(snapshot.state, TrackHealthState::Slow);
        assert_eq!(snapshot.cooldown_remaining, Duration::from_millis(490));

        assert!(
            scheduler
                .poll_plan(&[144], cooldown_until - Duration::from_millis(1), period)
                .is_empty()
        );
        let resumed = scheduler.poll_plan(&[144], cooldown_until, period);
        assert_eq!(resumed.len(), 1);
        assert!(resumed[0].resume_keyframe);
        let resumed_plan = resumed[0];
        let recovered = scheduler.record_result(
            144,
            cooldown_until + Duration::from_millis(2),
            period,
            &resumed_plan,
            CaptureResult::Output,
            Duration::from_millis(2),
        );
        assert!(!recovered.overrun);
        assert!(!recovered.cooldown_started);
        assert_eq!(recovered.health.state, TrackHealthState::Healthy);
        assert_eq!(recovered.health.cooldown_remaining, Duration::ZERO);
        assert_eq!(recovered.health.overruns, 1);
        assert_eq!(recovered.health.consecutive_overruns, 0);
        let next = scheduler.poll_plan(&[144], cooldown_until + Duration::from_millis(3), period);
        assert_eq!(next.len(), 1);
        assert!(!next[0].resume_keyframe);
    }

    #[test]
    fn s04_scheduler_cooldown_is_at_least_32_ticks_and_500ms() {
        let t0 = Instant::now();
        let slow_period = Duration::from_micros(1_000_000 / 15);
        let mut scheduler = TrackScheduler::new(60);
        let plan = scheduler.poll_plan(&[1], t0, slow_period)[0];
        let started = t0 + Duration::from_millis(1);
        let report = scheduler.record_result(
            1,
            started,
            slow_period,
            &plan,
            CaptureResult::NoOutput,
            Duration::from_millis(30),
        );
        assert!(report.cooldown_started);
        let expected = slow_period.saturating_mul(SLOW_TRACK_COOLDOWN_TICKS);
        assert!(expected >= Duration::from_millis(500));
        assert_eq!(report.health.cooldown_remaining, expected);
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
        let resumed = scheduler.poll_plan(&[1], started + expected, slow_period);
        assert_eq!(resumed.len(), 1);
        assert!(resumed[0].resume_keyframe);
    }

    #[test]
    fn s04_slow_output_track_is_cooled_then_quarantined_without_failures() {
        let t0 = Instant::now();
        let period = Duration::from_micros(1_000_000 / 144);
        let mut scheduler = TrackScheduler::new(60);
        let mut now = t0;
        let mut plan = scheduler.poll_plan(&[7, 60], now, period)[0];
        assert_eq!(plan.track_id, 7);
        for overrun in 1..=SLOW_TRACK_MAX_CONSECUTIVE_OVERRUNS {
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
            assert_eq!(report.health.overruns, u64::from(overrun));
            assert_eq!(report.health.consecutive_overruns, overrun);
            assert_eq!(report.health.failures, 0);
            assert_eq!(report.health.attempts, u64::from(overrun));
            assert_eq!(report.health.consecutive_failures, 0);
            if overrun < SLOW_TRACK_MAX_CONSECUTIVE_OVERRUNS {
                assert_eq!(report.health.state, TrackHealthState::Slow);
                assert_eq!(report.health.quarantine_reason, None);
                assert_eq!(report.quarantined_now, None);
                let resume_at = finished + Duration::from_millis(500);
                assert!(
                    scheduler
                        .poll_plan(&[7, 60], resume_at - Duration::from_millis(1), period)
                        .iter()
                        .all(|plan| plan.track_id != 7)
                );
                now = resume_at;
                let plans = scheduler.poll_plan(&[7, 60], now, period);
                plan = plans
                    .iter()
                    .copied()
                    .find(|plan| plan.track_id == 7)
                    .expect("cooled track resumes after cooldown");
                assert!(plan.resume_keyframe);
            } else {
                assert_eq!(report.health.state, TrackHealthState::Quarantined);
                assert_eq!(
                    report.health.quarantine_reason,
                    Some(TrackQuarantineReason::Overruns)
                );
                assert_eq!(
                    report.quarantined_now,
                    Some(TrackQuarantineReason::Overruns)
                );
                assert!(report.health.quarantined);
                assert_eq!(report.health.cooldown_remaining, Duration::ZERO);
            }
        }
        assert!(scheduler.is_quarantined(7));
        assert!(
            scheduler
                .poll_plan(&[7, 60], now + Duration::from_secs(1), period)
                .iter()
                .all(|plan| plan.track_id != 7)
        );
        // The healthy track's report is independent and never carries slow or failure state.
        let healthy = scheduler.snapshot(60, now).expect("healthy track report");
        assert_eq!(healthy.state, TrackHealthState::Healthy);
    }

    #[test]
    fn s04_fast_output_resets_consecutive_overruns_but_keeps_history() {
        let t0 = Instant::now();
        let period = Duration::from_micros(1_000_000 / 144);
        let mut scheduler = TrackScheduler::new(60);
        let mut now = t0;
        let mut plan = scheduler.poll_plan(&[5], now, period)[0];
        for _ in 0..2 {
            let report = scheduler.record_result(
                5,
                now + Duration::from_millis(30),
                period,
                &plan,
                CaptureResult::Output,
                Duration::from_millis(30),
            );
            assert!(!report.health.quarantined);
            now = now + Duration::from_millis(30) + Duration::from_millis(500);
            plan = scheduler.poll_plan(&[5], now, period)[0];
        }
        let recovered = scheduler.record_result(
            5,
            now + Duration::from_millis(2),
            period,
            &plan,
            CaptureResult::Output,
            Duration::from_millis(2),
        );
        assert_eq!(recovered.health.state, TrackHealthState::Healthy);
        assert_eq!(recovered.health.overruns, 2);
        assert_eq!(recovered.health.consecutive_overruns, 0);
        assert!(!recovered.health.quarantined);
        now += Duration::from_millis(3);
        let mut plan = scheduler.poll_plan(&[5], now, period)[0];
        for overrun in 1..=2 {
            let report = scheduler.record_result(
                5,
                now + Duration::from_millis(30),
                period,
                &plan,
                CaptureResult::Output,
                Duration::from_millis(30),
            );
            assert_eq!(report.health.overruns, 2 + u64::from(overrun));
            assert_eq!(report.health.consecutive_overruns, overrun);
            assert!(!report.health.quarantined);
            now = now + Duration::from_millis(30) + Duration::from_millis(500);
            plan = scheduler.poll_plan(&[5], now, period)[0];
        }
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

        let deferred = scheduler.record_result(
            9,
            t0,
            period,
            &plan,
            CaptureResult::RetryDeferred,
            Duration::from_millis(1),
        );
        assert_eq!(deferred.health.attempts, 1);
        assert_eq!(deferred.health.failures, 1);
        assert_eq!(deferred.health.consecutive_failures, 1);

        let slow_deferred = scheduler.record_result(
            9,
            t0 + Duration::from_millis(30),
            period,
            &plan,
            CaptureResult::RetryDeferred,
            Duration::from_millis(30),
        );
        assert!(slow_deferred.overrun);
        assert_eq!(slow_deferred.health.state, TrackHealthState::Slow);
        assert_eq!(slow_deferred.health.attempts, 1);
        assert_eq!(slow_deferred.health.failures, 1);
        assert_eq!(slow_deferred.health.consecutive_failures, 1);
        assert_eq!(slow_deferred.health.overruns, 1);

        let cooldown_until = t0 + Duration::from_millis(30) + Duration::from_millis(500);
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
        assert_eq!(scheduler.snapshots(plan_now).len(), 2);
        scheduler.reset();
        assert!(scheduler.snapshot(1, plan_now).is_none());
        assert!(scheduler.snapshot(2, plan_now).is_none());
        assert!(scheduler.snapshots(plan_now).is_empty());
    }

    #[derive(Debug)]
    struct LoadReport {
        healthy_p95_us: u64,
        healthy_last_present_us: u64,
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
        faulty_max_capture_ms: u128,
        faulty_capture_polls: u64,
        inputs: Vec<u32>,
        healthy_presented: usize,
        faulty_presented: usize,
    }

    struct LoadSim {
        t0: Instant,
        now_us: u64,
        next_consume_us: u64,
        queue: BoundedVideoQueue<(u16, u32)>,
        healthy_intervals: Vec<u64>,
        healthy_last_present_us: Option<u64>,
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
                healthy_intervals: Vec::new(),
                healthy_last_present_us: None,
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
                    if let Some((track_id, _)) = self.queue.pop_front(pop_now) {
                        if track_id == 60 {
                            if let Some(previous) =
                                self.healthy_last_present_us.replace(self.now_us)
                            {
                                self.healthy_intervals.push(self.now_us - previous);
                            }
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

    fn percentile_95(values: &mut [u64]) -> u64 {
        values.sort_unstable();
        values[(values.len() - 1) * 95 / 100]
    }

    fn run_ten_minute_load(inject_timeout: bool) -> LoadReport {
        // Production topology: one shared bounded queue, a 144 Hz media tick (the production
        // Duration::from_micros(1_000_000 / 144)), track 60 at 60 Hz, track 144 at 144 Hz and one
        // rate-limited 30 Hz consumer. Every poll runs through TrackScheduler and advances
        // injected time by its simulated elapsed duration, modelling the serial media thread.
        // 600 simulated seconds therefore need no sleeps.
        let period = Duration::from_micros(1_000_000 / 144);
        let queue_limits = QueueLimits {
            max_frames: 4,
            max_bytes: 16 * 1024,
            max_age: Duration::from_millis(250),
        };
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
        let mut faulty_capture_polls = 0u64;
        const END_US: u64 = 600 * 1_000_000;
        while sim.now_us < END_US {
            if sim.now_us < next_tick_us {
                sim.run_consumers_until(next_tick_us);
            } else {
                let now_us = sim.now_us;
                sim.run_consumers_until(now_us);
            }
            next_tick_us = sim.now_us + period.as_micros() as u64;
            while next_input_second < 600 && next_input_second * 1_000_000 <= sim.now_us {
                let second = next_input_second;
                reliable_inputs.push_back((second * 2) as u32);
                reliable_inputs.push_back((second * 2 + 1) as u32);
                next_input_second += 1;
            }
            // Reliable control is always drained before any video burst; no video drop policy is
            // applied to key presses, key releases or their ordering.
            while let Some(input) = reliable_inputs.pop_front() {
                delivered_inputs.push(input);
            }
            let plans = scheduler.poll_plan(&active_tracks, sim.now(), period);
            for plan in plans {
                let track_id = plan.track_id;
                let elapsed_us: u64;
                let result: CaptureResult;
                let emitted: Option<(u32, bool)>;
                if track_id == 60 {
                    elapsed_us = 2_000;
                    if sim.now_us >= next_healthy_us {
                        while next_healthy_us <= sim.now_us {
                            next_healthy_us += 1_000_000 / 60;
                        }
                        let seq = healthy_seq;
                        healthy_seq += 1;
                        emitted = Some((seq, seq % 120 == 0));
                        result = CaptureResult::Output;
                    } else {
                        emitted = None;
                        result = CaptureResult::NoOutput;
                    }
                } else if inject_timeout {
                    // The faulty track blocks the serial media thread for 30 ms and times out.
                    elapsed_us = 30_000;
                    result = CaptureResult::Failure;
                    emitted = None;
                    faulty_capture_polls += 1;
                } else {
                    elapsed_us = 2_000;
                    if sim.now_us >= next_faulty_us {
                        while next_faulty_us <= sim.now_us {
                            next_faulty_us += 1_000_000 / 144;
                        }
                        let seq = faulty_seq;
                        faulty_seq += 1;
                        emitted = Some((seq, seq % 120 == 0));
                        result = CaptureResult::Output;
                    } else {
                        emitted = None;
                        result = CaptureResult::NoOutput;
                    }
                    faulty_capture_polls += 1;
                }
                sim.run_consumers_until(sim.now_us + elapsed_us);
                if let Some((seq, is_keyframe)) = emitted {
                    sim.queue
                        .push(track_id, (track_id, seq), 4096, is_keyframe, sim.now());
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
                    active_tracks.retain(|id| *id != track_id);
                }
            }
        }
        if sim.now_us < END_US {
            sim.run_consumers_until(END_US);
        }
        let end_now = sim.now();
        let healthy = scheduler
            .snapshot(60, end_now)
            .expect("healthy track report");
        let faulty = scheduler
            .snapshot(144, end_now)
            .expect("faulty track report");
        let healthy_p95_us = percentile_95(&mut sim.healthy_intervals);
        let stats = sim.queue.stats();
        LoadReport {
            healthy_p95_us,
            healthy_last_present_us: sim.healthy_last_present_us.unwrap_or(0),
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
            faulty_max_capture_ms: faulty.max_capture.as_millis(),
            faulty_capture_polls,
            inputs: delivered_inputs,
            healthy_presented: sim.healthy_presented,
            faulty_presented: sim.faulty_presented,
        }
    }

    #[test]
    fn s04_simulated_ten_minutes_bounds_queues_isolates_timeout_and_preserves_inputs() {
        let baseline = run_ten_minute_load(false);
        let injected = run_ten_minute_load(true);
        for report in [&baseline, &injected] {
            assert!(report.high_water_frames <= 4);
            assert!(report.high_water_bytes <= 16 * 1024);
            assert!(
                report.healthy_last_present_us >= 597_000_000,
                "healthy track must keep presenting through the ten-minute run: {report:?}"
            );
            assert_eq!(report.inputs.len(), 1200);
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
            assert!(report.healthy_presented > 0);
        }
        assert_eq!(baseline.faulty_state, TrackHealthState::Healthy);
        assert!(!baseline.faulty_quarantined);
        assert_eq!(baseline.faulty_failures, 0);
        assert_eq!(baseline.faulty_overruns, 0);
        assert_eq!(baseline.faulty_quarantine_reason, None);
        assert!(baseline.faulty_presented > 0);

        // Injected 30 ms capture timeout against the 1 ms + 16 ms budget: the faulty track is
        // cooled after each overrun, isolated by the slow budget after three consecutive
        // overruns, and reported separately while the healthy track stays healthy.
        assert_eq!(injected.faulty_state, TrackHealthState::Quarantined);
        assert!(injected.faulty_quarantined);
        assert_eq!(
            injected.faulty_quarantine_reason,
            Some(TrackQuarantineReason::Overruns)
        );
        assert_eq!(
            injected.faulty_capture_polls,
            u64::from(SLOW_TRACK_MAX_CONSECUTIVE_OVERRUNS)
        );
        assert_eq!(injected.faulty_overruns, 3);
        assert_eq!(injected.faulty_failures, 3);
        assert_eq!(injected.faulty_max_capture_ms, 30);
        assert!(injected.healthy_presented > 0);
        assert!(
            injected.healthy_p95_us * 100 <= baseline.healthy_p95_us * 120,
            "healthy p95 degraded more than 20%: baseline={}us injected={}us",
            baseline.healthy_p95_us,
            injected.healthy_p95_us
        );
        println!(
            "S04 simulated=600s baseline_p95_us={} injected_p95_us={} high_water={}f/{}B baseline_healthy_presented={} injected_healthy_presented={} inputs={} baseline_faulty_presented={} injected_faulty_state={:?} reason={:?} polls={} overruns={} failures={} max_capture_ms={} healthy_max_capture_ms={}",
            baseline.healthy_p95_us,
            injected.healthy_p95_us,
            injected.high_water_frames,
            injected.high_water_bytes,
            baseline.healthy_presented,
            injected.healthy_presented,
            injected.inputs.len(),
            baseline.faulty_presented,
            injected.faulty_state,
            injected.faulty_quarantine_reason,
            injected.faulty_capture_polls,
            injected.faulty_overruns,
            injected.faulty_failures,
            injected.faulty_max_capture_ms,
            injected.healthy_max_capture_ms,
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
}
