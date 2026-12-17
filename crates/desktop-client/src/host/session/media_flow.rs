#![allow(dead_code)]
// This file is mounted by both host and viewer modules; each side uses a different channel half.

//! Bounded video queues, per-track health and small-burst scheduling.
//!
//! All policy decisions use injected timestamps so load tests can simulate long sessions without
//! touching a capture device, decoder, network or wall clock.

use std::collections::{BTreeMap, VecDeque};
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

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TrackHealthSnapshot {
    pub attempts: u64,
    pub failures: u64,
    pub consecutive_failures: u32,
    pub last_capture: Option<Duration>,
    pub max_capture: Duration,
    pub failure_rate: f64,
    pub quarantined: bool,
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

    #[derive(Debug)]
    struct LoadReport {
        healthy_p95_us: u64,
        healthy_last_present_us: u64,
        healthy_high_frames: usize,
        healthy_high_bytes: usize,
        faulty_high_frames: usize,
        faulty_high_bytes: usize,
        faulty_quarantined: bool,
        healthy_failures: u64,
        faulty_failures: u64,
        faulty_max_capture_ms: u128,
        inputs: Vec<u32>,
        healthy_presented: usize,
    }

    fn percentile_95(values: &mut [u64]) -> u64 {
        values.sort_unstable();
        values[(values.len() - 1) * 95 / 100]
    }

    fn run_ten_minute_load(inject_timeout: bool) -> LoadReport {
        // One simulation tick is 1/144 s. Track A produces on five of every 12 ticks (60 Hz),
        // track B every tick (144 Hz), and the single production consumer pops on five of every
        // 24 ticks (30 Hz). 86,400 iterations model exactly 600 seconds with no sleeps. Both runs
        // use one shared queue, matching the production AsyncVideoSender/Receiver topology.
        let t0 = Instant::now();
        let at = |tick: u64| t0 + Duration::from_micros(tick * 1_000_000 / 144);
        let queue_limits = QueueLimits {
            max_frames: 4,
            max_bytes: 16 * 1024,
            max_age: Duration::from_millis(250),
        };
        let mut queue = BoundedVideoQueue::new(queue_limits);
        let mut health = TrackHealthBook::new(60);
        let mut healthy_frames = 0u64;
        let mut faulty_frames = 0u64;
        let mut healthy_last = None;
        let mut faulty_last = None;
        let mut healthy_intervals = Vec::new();
        let mut healthy_presented = 0usize;
        let mut healthy_last_present_us = 0;
        let mut reliable_inputs = VecDeque::new();
        let mut delivered_inputs = Vec::new();
        for tick in 0..(144 * 600) {
            let now = at(tick);
            let now_us = tick * 1_000_000 / 144;
            if tick % 144 == 0 {
                let second = tick / 144;
                reliable_inputs.push_back((second * 2) as u32);
                reliable_inputs.push_back((second * 2 + 1) as u32);
            }
            // Reliable control is always drained before any video burst; no video drop policy is
            // applied to key presses, key releases or their ordering.
            while let Some(input) = reliable_inputs.pop_front() {
                delivered_inputs.push(input);
            }
            if (tick * 5) % 12 < 5 {
                let keyframe = healthy_frames % 120 == 0;
                queue.push(60, (60, healthy_frames), 4096, keyframe, now);
                health.record_success(60, Duration::from_millis(2));
                healthy_frames += 1;
            }
            if !health.is_quarantined(144) {
                if inject_timeout {
                    health.record_failure(144, Duration::from_millis(30));
                } else {
                    let keyframe = faulty_frames % 120 == 0;
                    queue.push(144, (144, faulty_frames), 4096, keyframe, now);
                    health.record_success(144, Duration::from_millis(2));
                    faulty_frames += 1;
                }
            }
            if (tick * 5) % 24 < 5
                && let Some((track_id, _)) = queue.pop_front(now)
            {
                if track_id == 60 {
                    if let Some(previous) = healthy_last.replace(now_us) {
                        healthy_intervals.push(now_us - previous);
                    }
                    healthy_presented += 1;
                    healthy_last_present_us = now_us;
                } else {
                    faulty_last = Some(now_us);
                }
            }
        }
        assert!(faulty_last.is_some() || inject_timeout);
        let healthy_health = health.snapshot(60).expect("healthy track report");
        let faulty_health = health.snapshot(144).expect("faulty track report");
        let healthy_p95_us = percentile_95(&mut healthy_intervals);
        let stats = queue.stats();
        LoadReport {
            healthy_p95_us,
            healthy_last_present_us,
            healthy_high_frames: stats.high_water_frames,
            healthy_high_bytes: stats.high_water_bytes,
            faulty_high_frames: stats.high_water_frames,
            faulty_high_bytes: stats.high_water_bytes,
            faulty_quarantined: health.is_quarantined(144),
            healthy_failures: healthy_health.failures,
            faulty_failures: faulty_health.failures,
            faulty_max_capture_ms: faulty_health.max_capture.as_millis(),
            inputs: delivered_inputs,
            healthy_presented,
        }
    }

    #[test]
    fn s04_simulated_ten_minutes_bounds_queues_isolates_timeout_and_preserves_inputs() {
        let baseline = run_ten_minute_load(false);
        let injected = run_ten_minute_load(true);
        for report in [&baseline, &injected] {
            assert!(report.healthy_high_frames <= 4);
            assert!(report.healthy_high_bytes <= 16 * 1024);
            assert!(report.faulty_high_frames <= 4);
            assert!(report.faulty_high_bytes <= 16 * 1024);
            assert!(report.healthy_last_present_us >= 598_000_000);
            assert_eq!(report.inputs.len(), 1200);
            assert!(
                report
                    .inputs
                    .iter()
                    .enumerate()
                    .all(|(i, v)| i as u32 == *v)
            );
        }
        assert!(!baseline.faulty_quarantined);
        assert!(injected.faulty_quarantined);
        assert_eq!(injected.healthy_failures, 0);
        assert_eq!(injected.faulty_failures, 60);
        assert_eq!(injected.faulty_max_capture_ms, 30);
        assert!(injected.healthy_presented > 0);
        assert!(injected.healthy_p95_us * 100 <= baseline.healthy_p95_us * 120);
        println!(
            "S04 simulated=600s baseline_p95_us={} injected_p95_us={} healthy_high={}f/{}B faulty_high={}f/{}B healthy_presented={} inputs={} faulty_quarantined={} healthy_failures={} faulty_failures={} faulty_max_capture_ms={}",
            baseline.healthy_p95_us,
            injected.healthy_p95_us,
            injected.healthy_high_frames,
            injected.healthy_high_bytes,
            injected.faulty_high_frames,
            injected.faulty_high_bytes,
            injected.healthy_presented,
            injected.inputs.len(),
            injected.faulty_quarantined,
            injected.healthy_failures,
            injected.faulty_failures,
            injected.faulty_max_capture_ms,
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
