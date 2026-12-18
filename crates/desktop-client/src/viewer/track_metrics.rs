//! Per-track video stage accounting with injected monotonic timestamps.
//!
//! Main-window egui paint submissions and satellite-window present receipts are tracked
//! separately so an unconfirmed satellite present is never exported as a paint submit.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub const STALL_AFTER: Duration = Duration::from_secs(2);
const RATE_WINDOW: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StageSnapshot {
    pub fps: f32,
    pub total: u64,
    pub age_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackActivity {
    WaitingForFirstFrame,
    Starting,
    Live,
    StaticSource,
    Hidden,
    Stalled,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrackMetricsSnapshot {
    pub received: StageSnapshot,
    pub decoded: StageSnapshot,
    pub uploaded: StageSnapshot,
    /// Main-window submissions into egui's paint queue.
    pub submitted: StageSnapshot,
    /// Satellite-window swap-chain presents confirmed by successful receipts in the current
    /// window generation.
    pub presented: StageSnapshot,
    /// Satellite-window generation of the latest receipt; zero before any satellite receipt.
    pub presented_generation: u64,
    /// Cumulative satellite presents across every window generation, kept separately from the
    /// current generation's `presented.total`.
    pub presented_history_total: u64,
    pub activity: TrackActivity,
    /// Which output path currently drives `activity`.
    pub presentation_path: PresentationPath,
    pub has_present_receipt: bool,
}

/// One satellite-window present receipt tagged with the generation of the window that produced
/// its cumulative `total`, so a rebuilt window starts from zero instead of inheriting old counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentReceipt {
    /// Monotonic satellite-window generation; a replaced window always uses a new generation.
    pub generation: u64,
    /// Cumulative successfully presented frames for that window instance.
    pub total: u64,
}

impl TrackMetricsSnapshot {
    /// Returns whether the satellite path is selected but no successful present has arrived.
    pub fn awaiting_present_receipt(&self) -> bool {
        self.presentation_path == PresentationPath::SatellitePresent && !self.has_present_receipt
    }

    /// Returns the age of the latest event on the output path that drives `activity`.
    pub fn output_age_ms(&self) -> Option<u64> {
        match self.presentation_path {
            PresentationPath::PaintSubmit => self.submitted.age_ms,
            PresentationPath::SatellitePresent => self.presented.age_ms,
        }
    }
}

impl Default for TrackMetricsSnapshot {
    fn default() -> Self {
        Self {
            received: StageSnapshot::default(),
            decoded: StageSnapshot::default(),
            uploaded: StageSnapshot::default(),
            submitted: StageSnapshot::default(),
            presented: StageSnapshot::default(),
            presented_generation: 0,
            presented_history_total: 0,
            activity: TrackActivity::WaitingForFirstFrame,
            presentation_path: PresentationPath::PaintSubmit,
            has_present_receipt: false,
        }
    }
}

#[derive(Debug, Default)]
struct RateCounter {
    events: VecDeque<(Instant, u64)>,
    total: u64,
    last_at: Option<Instant>,
    first_at: Option<Instant>,
    observed_total: Option<u64>,
}

impl RateCounter {
    fn increment(&mut self, now: Instant) {
        self.record_delta(1, now);
    }

    fn observe_total(&mut self, total: u64, now: Instant) -> u64 {
        let delta = self
            .observed_total
            .map_or(total, |previous| total.saturating_sub(previous));
        self.observed_total = Some(total);
        if delta > 0 {
            self.record_delta(delta, now);
        }
        delta
    }

    fn record_delta(&mut self, delta: u64, now: Instant) {
        self.total = self.total.saturating_add(delta);
        self.events.push_back((now, delta));
        self.last_at = Some(now);
        self.first_at.get_or_insert(now);
    }

    fn snapshot(&mut self, now: Instant) -> StageSnapshot {
        let cutoff = now.checked_sub(RATE_WINDOW).unwrap_or(now);
        while self.events.front().is_some_and(|(at, _)| *at < cutoff) {
            self.events.pop_front();
        }
        let in_window: u64 = self.events.iter().map(|(_, count)| count).sum();
        StageSnapshot {
            fps: in_window as f32,
            total: self.total,
            age_ms: self.last_at.map(|at| {
                now.checked_duration_since(at)
                    .unwrap_or_default()
                    .as_millis() as u64
            }),
        }
    }
}

/// Output path whose receipts drive a track's liveness state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PresentationPath {
    /// The main egui window paints the track; submissions cannot confirm GPU presentation.
    #[default]
    PaintSubmit,
    /// A native satellite window owns output; presents require a swap-chain receipt.
    SatellitePresent,
}

#[derive(Debug, Default)]
pub struct TrackMetrics {
    received: RateCounter,
    decoded: RateCounter,
    uploaded: RateCounter,
    submitted: RateCounter,
    presented: RateCounter,
    presented_generation: u64,
    presented_history_total: u64,
    awaiting_submission: bool,
    hidden: bool,
    presentation_path: PresentationPath,
    output_pending: bool,
    output_path_since: Option<Instant>,
}

impl TrackMetrics {
    pub fn note_received(&mut self, now: Instant) {
        self.received.increment(now);
    }
    pub fn observe_decoded(&mut self, total: u64, now: Instant) {
        self.decoded.observe_total(total, now);
    }
    pub fn note_uploaded(&mut self, now: Instant) {
        self.uploaded.increment(now);
        self.awaiting_submission = true;
    }
    pub fn note_submitted(&mut self, now: Instant) -> bool {
        if self.hidden || !self.awaiting_submission {
            return false;
        }
        self.awaiting_submission = false;
        self.submitted.increment(now);
        // Main-window submits accumulate independently of satellite presents; the selected
        // presentation path only decides which counter drives stall detection.
        if self.presentation_path == PresentationPath::PaintSubmit {
            self.output_pending = false;
        }
        true
    }

    pub fn set_visible(&mut self, visible: bool, now: Instant) {
        let resumed = self.hidden && visible;
        self.hidden = !visible;
        if resumed {
            self.output_pending = true;
            self.output_path_since = Some(now);
        }
    }

    fn select_presentation_path(&mut self, path: PresentationPath, now: Instant) {
        if self.presentation_path != path {
            self.presentation_path = path;
            self.output_pending = true;
            self.output_path_since = Some(now);
        }
    }

    /// Records a satellite-window receipt, returning whether it confirmed a new present.
    ///
    /// A new window generation clears the current generation's presented counter, receipt and
    /// wait start while leaving `presented_history_total` intact.
    pub fn observe_presented(&mut self, generation: u64, total: u64, now: Instant) -> bool {
        if self.presented_generation != generation {
            self.presented_generation = generation;
            self.presented = RateCounter::default();
            self.presentation_path = PresentationPath::SatellitePresent;
            self.output_pending = true;
            self.output_path_since = Some(now);
        } else {
            self.select_presentation_path(PresentationPath::SatellitePresent, now);
        }
        let delta = self.presented.observe_total(total, now);
        self.presented_history_total = self.presented_history_total.saturating_add(delta);
        if delta > 0 {
            self.output_pending = false;
            true
        } else {
            false
        }
    }

    pub fn use_paint_submit(&mut self, now: Instant) {
        self.select_presentation_path(PresentationPath::PaintSubmit, now);
    }

    pub fn snapshot(&mut self, now: Instant) -> TrackMetricsSnapshot {
        let received = self.received.snapshot(now);
        let decoded = self.decoded.snapshot(now);
        let uploaded = self.uploaded.snapshot(now);
        let submitted = self.submitted.snapshot(now);
        let presented = self.presented.snapshot(now);
        let output = match self.presentation_path {
            PresentationPath::PaintSubmit => submitted,
            PresentationPath::SatellitePresent => presented,
        };
        let quiet = |stage: &StageSnapshot| {
            stage
                .age_ms
                .is_none_or(|age| age >= STALL_AFTER.as_millis() as u64)
        };
        let stale_submit = output
            .age_ms
            .is_none_or(|age| age >= STALL_AFTER.as_millis() as u64);
        let first_submit_timed_out = if self.output_pending {
            self.output_path_since
                .is_some_and(|since| now.saturating_duration_since(since) >= STALL_AFTER)
        } else {
            output.total == 0
                && self
                    .received
                    .first_at
                    .is_some_and(|first| now.saturating_duration_since(first) >= STALL_AFTER)
        };
        let activity = if received.total == 0 {
            TrackActivity::WaitingForFirstFrame
        } else if self.hidden {
            TrackActivity::Hidden
        } else if quiet(&received) && quiet(&decoded) {
            TrackActivity::StaticSource
        } else if !quiet(&received)
            && (!self.output_pending && stale_submit && output.total > 0 || first_submit_timed_out)
        {
            TrackActivity::Stalled
        } else if self.output_pending || output.total == 0 {
            TrackActivity::Starting
        } else {
            TrackActivity::Live
        };
        TrackMetricsSnapshot {
            received,
            decoded,
            uploaded,
            submitted,
            presented,
            presented_generation: self.presented_generation,
            presented_history_total: self.presented_history_total,
            activity,
            presentation_path: self.presentation_path,
            has_present_receipt: self.presentation_path == PresentationPath::SatellitePresent
                && presented.total > 0,
        }
    }
}

impl super::MultiTrackSink {
    /// Supplies the UI output path without inferring visibility from incoming frame activity.
    ///
    /// The update is rejected without touching the metrics or returning a new present when the
    /// live slot no longer belongs to `expected_generation`, verified under the `tracks` lock.
    /// Returns whether the update confirmed a newly presented satellite frame.
    pub fn update_output_state(
        &self,
        track_id: u16,
        expected_generation: u64,
        visible: bool,
        satellite_presented: Option<PresentReceipt>,
        now: Instant,
    ) -> bool {
        let mut tracks = self.tracks.lock();
        let Some(sink) = tracks.get_mut(&track_id) else {
            return false;
        };
        if !sink.matches_generation(expected_generation) {
            return false;
        }
        sink.metrics.set_visible(visible, now);
        match satellite_presented {
            Some(receipt) => sink
                .metrics
                .observe_presented(receipt.generation, receipt.total, now),
            None => {
                sink.metrics.use_paint_submit(now);
                false
            }
        }
    }

    /// Returns one track's metrics at an injected timestamp without waiting for wall-clock time.
    #[cfg(test)]
    pub fn track_metrics_at(&self, track_id: u16, now: Instant) -> Option<TrackMetricsSnapshot> {
        self.tracks
            .lock()
            .get_mut(&track_id)
            .map(|sink| sink.metrics.snapshot(now))
    }
}

/// Creates an isolated multi-track sink with detached frame channels for UI tests.
#[cfg(test)]
pub(crate) fn test_sink() -> std::sync::Arc<super::MultiTrackSink> {
    use crate::decode::FrameSlot;
    use std::sync::mpsc as std_mpsc;

    super::MultiTrackSink::with_spawner(std::sync::Arc::new(|_track_id| {
        let (tx, _rx) = std_mpsc::channel::<super::EncodedChunk>();
        (
            super::TrackFrameSender::unbounded(tx),
            FrameSlot::new(None),
            None,
        )
    }))
}

pub fn redacted_report(tracks: &[(u16, TrackMetricsSnapshot)]) -> String {
    let has_present_receipts = tracks.iter().any(|(_, track)| track.has_present_receipt);
    let awaiting_receipts = tracks
        .iter()
        .any(|(_, track)| track.awaiting_present_receipt());
    let mut out = String::from(if has_present_receipts {
        "PrismaDesk track metrics; final stage=present-receipt where marked, otherwise paint-submit or awaiting-receipt
"
    } else if awaiting_receipts {
        "PrismaDesk track metrics; final stage=awaiting-receipt where marked, otherwise paint-submit (not present receipt)
"
    } else {
        "PrismaDesk track metrics; final stage=paint-submit (not present receipt)
"
    });
    for (index, (_, track)) in tracks.iter().enumerate() {
        let final_stage = if track.has_present_receipt {
            "present-receipt"
        } else if track.awaiting_present_receipt() {
            "awaiting-receipt"
        } else {
            "paint-submit"
        };
        out.push_str(&format!(
            "track[{}] final_stage={} receive={:.1}fps decode={:.1}fps upload={:.1}fps submit={:.1}fps present={:.1}fps receive_age_ms={} decode_age_ms={} upload_age_ms={} submit_age_ms={} present_age_ms={} state={:?}
",
            index,
            final_stage,
            track.received.fps,
            track.decoded.fps,
            track.uploaded.fps,
            track.submitted.fps,
            track.presented.fps,
            track.received.age_ms.map_or_else(|| "n/a".into(), |age| age.to_string()),
            track.decoded.age_ms.map_or_else(|| "n/a".into(), |age| age.to_string()),
            track.uploaded.age_ms.map_or_else(|| "n/a".into(), |age| age.to_string()),
            track.submitted.age_ms.map_or_else(|| "n/a".into(), |age| age.to_string()),
            track.presented.age_ms.map_or_else(|| "n/a".into(), |age| age.to_string()),
            track.activity,
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(base: Instant, frame: u64) -> Instant {
        base + Duration::from_micros(frame * 1_000_000 / 60)
    }

    #[test]
    fn two_tracks_keep_separate_rates_ages_and_pause_timeouts() {
        let base = Instant::now();
        let mut first = TrackMetrics::default();
        let mut second = TrackMetrics::default();
        for frame in 0..60 {
            let now = at(base, frame);
            for track in [&mut first, &mut second] {
                track.note_received(now);
                track.observe_decoded(frame + 1, now);
                track.note_uploaded(now);
            }
            first.note_submitted(now);
            if frame % 2 == 0 {
                second.note_submitted(now);
            }
        }
        let first_live = first.snapshot(base + Duration::from_secs(1));
        let second_live = second.snapshot(base + Duration::from_secs(1));
        assert_eq!(first_live.received.fps, 60.0);
        assert_eq!(first_live.decoded.fps, 60.0);
        assert_eq!(first_live.uploaded.fps, 60.0);
        assert_eq!(first_live.submitted.fps, 60.0);
        assert_eq!(second_live.received.fps, 60.0);
        assert_eq!(second_live.submitted.fps, 30.0);
        assert_ne!(first_live.submitted.age_ms, second_live.submitted.age_ms);
        for frame in 60..360 {
            let now = at(base, frame);
            first.note_received(now);
            first.observe_decoded(frame + 1, now);
            first.note_uploaded(now);
            first.note_submitted(now);
        }
        let end = base + Duration::from_secs(6);
        let first_after = first.snapshot(end);
        let second_after = second.snapshot(end);
        assert_eq!(first_after.submitted.fps, 60.0);
        assert_eq!(second_after.received.fps, 0.0);
        assert_eq!(second_after.decoded.fps, 0.0);
        assert_eq!(second_after.uploaded.fps, 0.0);
        assert_eq!(second_after.submitted.fps, 0.0);
        assert!(second_after.submitted.age_ms.unwrap() >= 5_000);
        assert!(first_after.submitted.age_ms.unwrap() < 100);
        assert_eq!(second_after.activity, TrackActivity::StaticSource);
    }

    #[test]
    fn active_arrivals_without_submission_stall_but_idle_source_does_not() {
        let base = Instant::now();
        let mut stalled = TrackMetrics::default();
        stalled.note_received(base);
        stalled.observe_decoded(1, base);
        stalled.note_uploaded(base);
        stalled.note_submitted(base);
        for frame in 1..=180 {
            let now = at(base, frame);
            stalled.note_received(now);
            stalled.observe_decoded(frame + 1, now);
            stalled.note_uploaded(now);
        }
        assert_eq!(
            stalled.snapshot(base + Duration::from_secs(3)).activity,
            TrackActivity::Stalled
        );
        let mut idle = TrackMetrics::default();
        idle.note_received(base);
        idle.observe_decoded(1, base);
        idle.note_uploaded(base);
        idle.note_submitted(base);
        let snapshot = idle.snapshot(base + Duration::from_secs(5));
        assert_eq!(snapshot.activity, TrackActivity::StaticSource);
        assert_eq!(snapshot.received.fps, 0.0);
    }

    #[test]
    fn repeated_paint_without_a_new_upload_ages_and_expires_submission() {
        let base = Instant::now();
        let mut metrics = TrackMetrics::default();
        metrics.note_received(base);
        metrics.observe_decoded(1, base);
        metrics.note_uploaded(base);
        metrics.note_submitted(base);
        for repaint in 1..=300 {
            metrics.note_submitted(at(base, repaint));
        }
        let snapshot = metrics.snapshot(base + Duration::from_secs(5));
        assert_eq!(snapshot.submitted.total, 1);
        assert_eq!(snapshot.submitted.fps, 0.0);
        assert_eq!(snapshot.submitted.age_ms, Some(5_000));
    }

    #[test]
    fn export_is_per_track_and_does_not_claim_present_receipts() {
        let base = Instant::now();
        let mut metrics = TrackMetrics::default();
        metrics.note_received(base);
        metrics.observe_decoded(1, base);
        metrics.note_uploaded(base);
        metrics.note_submitted(base);
        let snapshot = metrics.snapshot(base);
        assert_eq!(snapshot.presentation_path, PresentationPath::PaintSubmit);
        assert!(!snapshot.has_present_receipt);
        assert!(!snapshot.awaiting_present_receipt());
        assert_eq!(snapshot.submitted.total, 1);
        assert_eq!(snapshot.presented.total, 0);
        let report = redacted_report(&[(42, snapshot)]);
        assert!(report.contains("track[0]"));
        assert!(report.contains("paint-submit"));
        assert!(report.contains("final_stage=paint-submit"));
        assert!(report.contains("submit=1.0fps"));
        assert!(report.contains("present=0.0fps"));
        assert!(!report.contains("42"));
        assert!(!report.contains("present receipt) receive"));
    }

    #[test]
    fn hidden_active_track_pauses_stall_detection_and_resumes_on_new_submission() {
        let base = Instant::now();
        let mut metrics = TrackMetrics::default();
        metrics.note_received(base);
        metrics.observe_decoded(1, base);
        metrics.note_uploaded(base);
        assert!(metrics.note_submitted(base));
        metrics.set_visible(false, base);
        for frame in 1..=180 {
            let now = at(base, frame);
            metrics.note_received(now);
            metrics.observe_decoded(frame + 1, now);
            metrics.note_uploaded(now);
        }
        let resumed_at = base + Duration::from_secs(3);
        assert_eq!(metrics.snapshot(resumed_at).activity, TrackActivity::Hidden);

        metrics.set_visible(true, resumed_at);
        assert_eq!(
            metrics.snapshot(resumed_at).activity,
            TrackActivity::Starting
        );
        assert!(metrics.note_submitted(resumed_at));
        assert_eq!(metrics.snapshot(resumed_at).activity, TrackActivity::Live);
    }

    #[test]
    fn satellite_without_new_present_stalls_even_if_main_window_keeps_painting() {
        let base = Instant::now();
        let mut after_success = TrackMetrics::default();
        let mut before_success = TrackMetrics::default();
        for metrics in [&mut after_success, &mut before_success] {
            metrics.note_received(base);
            metrics.observe_decoded(1, base);
            metrics.note_uploaded(base);
            assert!(metrics.note_submitted(base));
        }
        after_success.observe_presented(1, 1, base);
        before_success.observe_presented(1, 0, base);
        for frame in 1..=180 {
            let now = at(base, frame);
            for metrics in [&mut after_success, &mut before_success] {
                metrics.note_received(now);
                metrics.observe_decoded(frame + 1, now);
                metrics.note_uploaded(now);
                assert!(metrics.note_submitted(now));
            }
            after_success.observe_presented(1, 1, now);
            before_success.observe_presented(1, 0, now);
        }

        let end = base + Duration::from_secs(3);
        let after = after_success.snapshot(end);
        let before = before_success.snapshot(end);
        assert_eq!(after.activity, TrackActivity::Stalled);
        assert_eq!(before.activity, TrackActivity::Stalled);
        assert_eq!(after.presentation_path, PresentationPath::SatellitePresent);
        assert_eq!(before.presentation_path, PresentationPath::SatellitePresent);
        assert!(after.has_present_receipt);
        assert!(!before.has_present_receipt);
        assert!(!after.awaiting_present_receipt());
        assert!(before.awaiting_present_receipt());
        // Main-window submissions accumulate independently even while the satellite path
        // drives liveness; missing presents still leave both tracks stalled.
        assert_eq!(after.submitted.total, 181);
        assert!(after.submitted.fps > 0.0);
        assert_eq!(after.submitted.age_ms, Some(0));
        assert_eq!(before.submitted.total, 181);
        assert_eq!(before.submitted.age_ms, Some(0));
        assert_eq!(after.presented.total, 1);
        assert_eq!(after.presented.fps, 0.0);
        assert_eq!(after.presented.age_ms, Some(3_000));
        assert_eq!(before.presented.total, 0);
        assert_eq!(before.presented.fps, 0.0);
        assert_eq!(before.presented.age_ms, None);
    }

    #[test]
    fn satellite_present_deltas_drive_live_state_and_export_stage() {
        let base = Instant::now();
        let mut metrics = TrackMetrics::default();
        for frame in 0..60 {
            let now = at(base, frame);
            metrics.note_received(now);
            metrics.observe_decoded(frame + 1, now);
            metrics.note_uploaded(now);
            metrics.observe_presented(1, frame + 1, now);
        }
        let snapshot = metrics.snapshot(base + Duration::from_secs(1));
        assert_eq!(snapshot.activity, TrackActivity::Live);
        assert_eq!(
            snapshot.presentation_path,
            PresentationPath::SatellitePresent
        );
        assert!(snapshot.has_present_receipt);
        assert!(!snapshot.awaiting_present_receipt());
        assert_eq!(snapshot.submitted.total, 0);
        assert_eq!(snapshot.submitted.fps, 0.0);
        assert_eq!(snapshot.presented.total, 60);
        assert_eq!(snapshot.presented.fps, 60.0);
        let report = redacted_report(&[(42, snapshot)]);
        assert!(report.contains("final_stage=present-receipt"));
        assert!(report.contains("submit=0.0fps"));
        assert!(report.contains("present=60.0fps"));
        assert!(!report.contains("submit=60.0fps"));
        assert!(!report.contains("42"));
    }

    #[test]
    fn zero_successful_presents_do_not_claim_a_present_receipt() {
        let base = Instant::now();
        let mut metrics = TrackMetrics::default();
        metrics.note_received(base);
        metrics.observe_decoded(1, base);
        metrics.note_uploaded(base);
        metrics.observe_presented(1, 0, base);
        let waiting = metrics.snapshot(base);
        assert_eq!(
            waiting.presentation_path,
            PresentationPath::SatellitePresent
        );
        assert!(!waiting.has_present_receipt);
        assert!(waiting.awaiting_present_receipt());
        assert_eq!(waiting.submitted.total, 0);
        assert_eq!(waiting.presented.total, 0);
        let report = redacted_report(&[(42, waiting)]);
        assert!(report.contains("final_stage=awaiting-receipt"));
        assert!(report.contains("submit=0.0fps"));
        assert!(report.contains("present=0.0fps"));
        assert!(!report.contains("final_stage=paint-submit"));
        assert!(!report.contains("final_stage=present-receipt"));

        let first_present_at = base + Duration::from_millis(16);
        metrics.observe_presented(1, 1, first_present_at);
        let presented = metrics.snapshot(first_present_at);
        assert!(presented.has_present_receipt);
        assert!(!presented.awaiting_present_receipt());
        assert_eq!(presented.submitted.total, 0);
        assert_eq!(presented.presented.total, 1);
        let report = redacted_report(&[(42, presented)]);
        assert!(report.contains("final_stage=present-receipt"));
        assert!(report.contains("submit=0.0fps"));
        assert!(report.contains("present=1.0fps"));
    }

    #[test]
    fn production_output_state_keeps_paint_submit_and_satellite_presents_separate() {
        use crate::decode::FrameSlot;
        use crate::viewer::{EncodedChunk, MultiTrackSink, TrackFrameSender};
        use bytes::Bytes;
        use prismadesk_proto::{ChromaFormat, VideoCodec};
        use std::sync::Arc;
        use std::sync::mpsc as std_mpsc;

        let sink = MultiTrackSink::with_spawner(Arc::new(|_track_id| {
            let (tx, _rx) = std_mpsc::channel::<EncodedChunk>();
            (TrackFrameSender::unbounded(tx), FrameSlot::new(None), None)
        }));
        sink.push_chunk(
            EncodedChunk {
                track_id: 7,
                frame_id: 1,
                bitstream: Bytes::from_static(&[0]),
                aux_chroma_bitstream: None,
                width: 640,
                height: 480,
                is_keyframe: true,
                is_intra_refresh: false,
                codec: VideoCodec::Hevc,
                chroma: ChromaFormat::Yuv420,
            },
            100,
        );
        let generation = sink.track_generation(7).expect("track generation");
        assert_ne!(generation, 0);
        sink.note_uploaded(7, generation);

        // An open satellite window with zero successful presents is awaiting a receipt, not a
        // zero-valued paint submission.
        let base = Instant::now();
        sink.update_output_state(
            7,
            generation,
            true,
            Some(PresentReceipt {
                generation: 1,
                total: 0,
            }),
            base,
        );
        let awaiting = sink.track_metrics(7).expect("awaiting track metrics");
        assert_eq!(
            awaiting.presentation_path,
            PresentationPath::SatellitePresent
        );
        assert!(!awaiting.has_present_receipt);
        assert!(awaiting.awaiting_present_receipt());
        assert_eq!(awaiting.submitted.total, 0);
        assert_eq!(awaiting.presented.total, 0);
        let awaiting_report = redacted_report(&[(7, awaiting)]);
        assert!(awaiting_report.contains("final_stage=awaiting-receipt"));
        assert!(awaiting_report.contains("submit=0.0fps"));
        assert!(awaiting_report.contains("present=0.0fps"));
        assert!(!awaiting_report.contains("final_stage=paint-submit"));

        // The first confirmed present fills only the presented counter.
        sink.update_output_state(
            7,
            generation,
            true,
            Some(PresentReceipt {
                generation: 1,
                total: 1,
            }),
            base,
        );
        let confirmed = sink.track_metrics(7).expect("confirmed track metrics");
        assert!(confirmed.has_present_receipt);
        assert!(!confirmed.awaiting_present_receipt());
        assert_eq!(confirmed.submitted.total, 0);
        assert_eq!(confirmed.presented.total, 1);
        let confirmed_report = redacted_report(&[(7, confirmed)]);
        assert!(confirmed_report.contains("final_stage=present-receipt"));
        assert!(confirmed_report.contains("submit=0.0fps"));
        assert!(confirmed_report.contains("present="));

        // Returning to the main-window path records paint submissions without discarding the
        // historical satellite present count.
        sink.update_output_state(7, generation, true, None, base);
        assert!(sink.note_submitted(7, generation));
        let paint = sink.track_metrics(7).expect("paint track metrics");
        assert_eq!(paint.presentation_path, PresentationPath::PaintSubmit);
        assert!(!paint.has_present_receipt);
        assert!(!paint.awaiting_present_receipt());
        assert_eq!(paint.submitted.total, 1);
        assert_eq!(paint.presented.total, 1);
        let paint_report = redacted_report(&[(7, paint)]);
        assert!(paint_report.contains("final_stage=paint-submit"));
        assert!(!paint_report.contains("final_stage=awaiting-receipt"));
        assert!(paint_report.contains("submit="));
        assert!(paint_report.contains("present="));
    }

    #[test]
    fn satellite_window_generation_switch_resets_receipt_and_keeps_history() {
        let base = Instant::now();
        let mut metrics = TrackMetrics::default();
        for frame in 0..60 {
            let now = at(base, frame);
            metrics.note_received(now);
            metrics.observe_decoded(frame + 1, now);
            metrics.note_uploaded(now);
            metrics.observe_presented(1, frame + 1, now);
        }
        let first_window_at = base + Duration::from_secs(1);
        let first = metrics.snapshot(first_window_at);
        assert_eq!(first.presented_generation, 1);
        assert_eq!(first.presented.total, 60);
        assert_eq!(first.presented_history_total, 60);
        assert!(first.has_present_receipt);
        assert_eq!(first.activity, TrackActivity::Live);

        // Rebuilding the satellite window starts a fresh generation with zero presented frames
        // and arms a new wait start instead of reusing the old window's receipt.
        let replaced_at = at(base, 60);
        metrics.observe_presented(2, 0, replaced_at);
        let replaced = metrics.snapshot(replaced_at);
        assert_eq!(replaced.presented_generation, 2);
        assert_eq!(replaced.presented.total, 0);
        assert_eq!(replaced.presented.fps, 0.0);
        assert_eq!(replaced.presented.age_ms, None);
        assert_eq!(replaced.presented_history_total, 60);
        assert!(!replaced.has_present_receipt);
        assert!(replaced.awaiting_present_receipt());
        assert_eq!(replaced.activity, TrackActivity::Starting);
        assert_eq!(replaced.output_age_ms(), None);

        // The new window's count starts from one rather than continuing at 61.
        let first_new_present = at(base, 61);
        metrics.note_received(first_new_present);
        metrics.observe_decoded(62, first_new_present);
        metrics.note_uploaded(first_new_present);
        assert!(metrics.observe_presented(2, 1, first_new_present));
        let confirmed = metrics.snapshot(first_new_present);
        assert_eq!(confirmed.presented_generation, 2);
        assert_eq!(confirmed.presented.total, 1);
        assert_eq!(confirmed.presented.fps, 1.0);
        assert_eq!(confirmed.presented_history_total, 61);
        assert!(confirmed.has_present_receipt);
        assert!(!confirmed.awaiting_present_receipt());
        assert_eq!(confirmed.activity, TrackActivity::Live);
        // Re-observing the same cumulative total is not a new present and does not double count.
        assert!(!metrics.observe_presented(2, 1, at(base, 62)));
        let steady = metrics.snapshot(at(base, 62));
        assert_eq!(steady.presented.total, 1);
        assert_eq!(steady.presented_history_total, 61);
    }

    #[test]
    fn satellite_window_replacement_restarts_stall_wait_from_replacement_time() {
        let base = Instant::now();
        let mut metrics = TrackMetrics::default();
        for frame in 0..=60 {
            let now = at(base, frame);
            metrics.note_received(now);
            metrics.observe_decoded(frame + 1, now);
            metrics.note_uploaded(now);
            if frame < 60 {
                metrics.observe_presented(1, frame + 1, now);
            }
        }
        let replaced_at = at(base, 60);
        assert_eq!(metrics.snapshot(replaced_at).activity, TrackActivity::Live);
        metrics.observe_presented(2, 0, replaced_at);
        let just_before_timeout = replaced_at + STALL_AFTER - Duration::from_millis(1);
        assert_eq!(
            metrics.snapshot(just_before_timeout).activity,
            TrackActivity::Starting
        );
        // Keep frames arriving through the new window's wait period.
        for frame in 61..=180 {
            let now = at(base, frame);
            metrics.note_received(now);
            metrics.observe_decoded(frame + 1, now);
            metrics.note_uploaded(now);
        }
        let timeout_at = replaced_at + STALL_AFTER;
        let stalled = metrics.snapshot(timeout_at);
        assert_eq!(stalled.activity, TrackActivity::Stalled);
        assert_eq!(stalled.presented_generation, 2);
        assert_eq!(stalled.presented.total, 0);
        assert_eq!(stalled.presented_history_total, 60);
        assert!(stalled.awaiting_present_receipt());
        // A first present after the timeout recovers the track immediately.
        let recovered_at = timeout_at + Duration::from_millis(1);
        assert!(metrics.observe_presented(2, 1, recovered_at));
        let recovered = metrics.snapshot(recovered_at);
        assert_eq!(recovered.activity, TrackActivity::Live);
        assert_eq!(recovered.presented.total, 1);
        assert_eq!(recovered.presented_history_total, 61);
        assert!(recovered.has_present_receipt);
    }

    #[test]
    fn production_sink_isolates_present_counts_per_window_generation() {
        use crate::decode::FrameSlot;
        use crate::viewer::{EncodedChunk, MultiTrackSink, TrackFrameSender};
        use bytes::Bytes;
        use prismadesk_proto::{ChromaFormat, VideoCodec};
        use std::sync::Arc;
        use std::sync::mpsc as std_mpsc;

        let sink = MultiTrackSink::with_spawner(Arc::new(|_track_id| {
            let (tx, _rx) = std_mpsc::channel::<EncodedChunk>();
            (TrackFrameSender::unbounded(tx), FrameSlot::new(None), None)
        }));
        sink.push_chunk(
            EncodedChunk {
                track_id: 7,
                frame_id: 1,
                bitstream: Bytes::from_static(&[0]),
                aux_chroma_bitstream: None,
                width: 640,
                height: 480,
                is_keyframe: true,
                is_intra_refresh: false,
                codec: VideoCodec::Hevc,
                chroma: ChromaFormat::Yuv420,
            },
            100,
        );
        let track_generation = sink.track_generation(7).expect("track generation");
        assert_ne!(track_generation, 0);
        sink.note_uploaded(7, track_generation);
        let base = Instant::now();
        let receipt = |generation, total| PresentReceipt { generation, total };

        assert!(!sink.update_output_state(7, track_generation, true, Some(receipt(1, 0)), base));
        assert!(sink.update_output_state(7, track_generation, true, Some(receipt(1, 1)), base));
        assert!(sink.update_output_state(7, track_generation, true, Some(receipt(1, 3)), base));
        assert!(!sink.update_output_state(7, track_generation, true, Some(receipt(1, 3)), base));
        let first = sink
            .track_metrics_at(7, base)
            .expect("first window metrics");
        assert_eq!(first.presented_generation, 1);
        assert_eq!(first.presented.total, 3);
        assert_eq!(first.presented_history_total, 3);
        assert!(first.has_present_receipt);

        assert!(!sink.update_output_state(7, track_generation, true, Some(receipt(2, 0)), base));
        let rebuilt = sink
            .track_metrics_at(7, base)
            .expect("rebuilt window metrics");
        assert_eq!(rebuilt.presented_generation, 2);
        assert_eq!(rebuilt.presented.total, 0);
        assert_eq!(rebuilt.presented.fps, 0.0);
        assert_eq!(rebuilt.presented_history_total, 3);
        assert!(!rebuilt.has_present_receipt);
        assert!(rebuilt.awaiting_present_receipt());
        assert_eq!(
            rebuilt.presentation_path,
            PresentationPath::SatellitePresent
        );

        assert!(sink.update_output_state(7, track_generation, true, Some(receipt(2, 2)), base));
        let second = sink
            .track_metrics_at(7, base)
            .expect("second window metrics");
        assert_eq!(second.presented_generation, 2);
        assert_eq!(second.presented.total, 2);
        assert_eq!(second.presented_history_total, 5);
        assert!(second.has_present_receipt);
    }

    #[test]
    fn paint_submissions_accumulate_independently_while_satellite_presents() {
        let mut metrics = TrackMetrics::default();
        let base = Instant::now();
        // Without a freshly uploaded frame there is nothing to submit.
        assert!(!metrics.note_submitted(base));

        metrics.note_received(base);
        metrics.observe_decoded(1, base);
        metrics.note_uploaded(base);
        assert!(metrics.note_submitted(base));
        assert!(
            !metrics.note_submitted(base),
            "repainting the same uploaded frame must not count a second submit"
        );

        // Satellite presents select the satellite path for stall detection.
        assert!(metrics.observe_presented(1, 1, base));
        let shown = metrics.snapshot(base);
        assert_eq!(shown.presentation_path, PresentationPath::SatellitePresent);
        assert_eq!(shown.submitted.total, 1);
        assert_eq!(shown.presented.total, 1);

        // The main window keeps painting the same track while the satellite stays active:
        // both counters advance independently.
        for frame in 2..=5u64 {
            let now = base + Duration::from_millis(16 * frame);
            metrics.note_received(now);
            metrics.observe_decoded(frame, now);
            metrics.note_uploaded(now);
            assert!(metrics.note_submitted(now));
        }
        let both_at = base + Duration::from_millis(16 * 5);
        let snapshot = metrics.snapshot(both_at);
        assert_eq!(snapshot.presentation_path, PresentationPath::SatellitePresent);
        assert_eq!(snapshot.submitted.total, 5);
        assert_eq!(snapshot.submitted.fps, 5.0);
        assert_eq!(snapshot.presented.total, 1);
        assert_eq!(snapshot.activity, TrackActivity::Live);

        // A further present receipt advances only the present counter.
        assert!(metrics.observe_presented(1, 2, both_at + Duration::from_millis(1)));
        let after = metrics.snapshot(both_at + Duration::from_millis(2));
        assert_eq!(after.submitted.total, 5);
        assert_eq!(after.presented.total, 2);

        // Switching back to main-window presentation keeps both totals.
        metrics.use_paint_submit(both_at + Duration::from_millis(3));
        let back = metrics.snapshot(both_at + Duration::from_millis(4));
        assert_eq!(back.presentation_path, PresentationPath::PaintSubmit);
        assert_eq!(back.submitted.total, 5);
        assert_eq!(back.presented.total, 2);
    }

    #[test]
    fn stale_generation_metric_and_output_commits_are_rejected_after_slot_rebuild() {
        use crate::viewer::EncodedChunk;
        use bytes::Bytes;
        use prismadesk_proto::{ChromaFormat, VideoCodec};

        let sink = test_sink();
        let chunk = |frame_id: u32| EncodedChunk {
            track_id: 7,
            frame_id,
            bitstream: Bytes::from_static(&[0]),
            aux_chroma_bitstream: None,
            width: 640,
            height: 480,
            is_keyframe: true,
            is_intra_refresh: false,
            codec: VideoCodec::Hevc,
            chroma: ChromaFormat::Yuv420,
        };
        sink.push_chunk(chunk(1), 100);
        let sampled = sink.track_metadata(7).expect("sampled metadata");
        assert_ne!(sampled.generation, 0);

        // Rebuild the same track slot after the metadata snapshot was sampled.
        assert!(sink.reset_track(7));
        sink.push_chunk(chunk(2), 200);
        let rebuilt = sink.track_metadata(7).expect("rebuilt metadata");
        assert_ne!(rebuilt.generation, sampled.generation);

        let base = Instant::now();
        // Commits carrying the stale sampled generation are rejected without touching the
        // rebuilt slot metrics or recovery-facing output state.
        assert!(!sink.observe_decoded(7, 1, sampled.generation));
        assert!(!sink.note_uploaded(7, sampled.generation));
        assert!(!sink.note_submitted(7, sampled.generation));
        assert!(!sink.update_output_state(
            7,
            sampled.generation,
            true,
            Some(PresentReceipt {
                generation: 1,
                total: 1,
            }),
            base,
        ));
        let untouched = sink.track_metrics_at(7, base).expect("untouched metrics");
        assert_eq!(untouched.decoded.total, 0);
        assert_eq!(untouched.uploaded.total, 0);
        assert_eq!(untouched.submitted.total, 0);
        assert_eq!(untouched.presented.total, 0);
        assert_eq!(untouched.presented_history_total, 0);
        assert!(!untouched.has_present_receipt);
        assert_eq!(untouched.presentation_path, PresentationPath::PaintSubmit);

        // The rebuilt generation still accepts its own commits.
        assert!(sink.observe_decoded(7, 1, rebuilt.generation));
        assert!(sink.note_uploaded(7, rebuilt.generation));
        assert!(sink.note_submitted(7, rebuilt.generation));
        assert!(!sink.update_output_state(
            7,
            rebuilt.generation,
            true,
            Some(PresentReceipt {
                generation: 1,
                total: 0,
            }),
            base,
        ));
        assert!(sink.update_output_state(
            7,
            rebuilt.generation,
            true,
            Some(PresentReceipt {
                generation: 1,
                total: 1,
            }),
            base,
        ));
        let committed = sink.track_metrics_at(7, base).expect("committed metrics");
        assert_eq!(committed.decoded.total, 1);
        assert_eq!(committed.uploaded.total, 1);
        assert_eq!(committed.submitted.total, 1);
        assert_eq!(committed.presented.total, 1);
        assert_eq!(committed.presented_history_total, 1);
        assert!(committed.has_present_receipt);
    }
}
