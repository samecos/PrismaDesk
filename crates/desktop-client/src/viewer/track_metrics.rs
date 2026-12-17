//! Per-track video stage accounting with injected monotonic timestamps.
//!
//! The final stage is called submitted because egui cannot always confirm GPU presentation.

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
    pub submitted: StageSnapshot,
    pub activity: TrackActivity,
    pub has_present_receipt: bool,
}

impl Default for TrackMetricsSnapshot {
    fn default() -> Self {
        Self {
            received: StageSnapshot::default(),
            decoded: StageSnapshot::default(),
            uploaded: StageSnapshot::default(),
            submitted: StageSnapshot::default(),
            activity: TrackActivity::WaitingForFirstFrame,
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

    fn observe_total(&mut self, total: u64, now: Instant) {
        let delta = self
            .observed_total
            .map_or(total, |previous| total.saturating_sub(previous));
        self.observed_total = Some(total);
        if delta > 0 {
            self.record_delta(delta, now);
        }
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum PresentationPath {
    #[default]
    PaintSubmit,
    SatellitePresent,
}

#[derive(Debug, Default)]
pub struct TrackMetrics {
    received: RateCounter,
    decoded: RateCounter,
    uploaded: RateCounter,
    submitted: RateCounter,
    presented: RateCounter,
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
        if self.hidden
            || self.presentation_path != PresentationPath::PaintSubmit
            || !self.awaiting_submission
        {
            return false;
        }
        self.awaiting_submission = false;
        self.submitted.increment(now);
        self.output_pending = false;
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

    pub fn observe_presented(&mut self, total: u64, now: Instant) {
        self.select_presentation_path(PresentationPath::SatellitePresent, now);
        let previous_total = self.presented.total;
        self.presented.observe_total(total, now);
        if self.presented.total > previous_total {
            self.output_pending = false;
        }
    }

    pub fn use_paint_submit(&mut self, now: Instant) {
        self.select_presentation_path(PresentationPath::PaintSubmit, now);
    }

    pub fn snapshot(&mut self, now: Instant) -> TrackMetricsSnapshot {
        let received = self.received.snapshot(now);
        let decoded = self.decoded.snapshot(now);
        let uploaded = self.uploaded.snapshot(now);
        let submitted = match self.presentation_path {
            PresentationPath::PaintSubmit => self.submitted.snapshot(now),
            PresentationPath::SatellitePresent => self.presented.snapshot(now),
        };
        let quiet = |stage: &StageSnapshot| {
            stage
                .age_ms
                .is_none_or(|age| age >= STALL_AFTER.as_millis() as u64)
        };
        let stale_submit = submitted
            .age_ms
            .is_none_or(|age| age >= STALL_AFTER.as_millis() as u64);
        let first_submit_timed_out = if self.output_pending {
            self.output_path_since
                .is_some_and(|since| now.saturating_duration_since(since) >= STALL_AFTER)
        } else {
            submitted.total == 0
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
            && (!self.output_pending && stale_submit && submitted.total > 0
                || first_submit_timed_out)
        {
            TrackActivity::Stalled
        } else if self.output_pending || submitted.total == 0 {
            TrackActivity::Starting
        } else {
            TrackActivity::Live
        };
        TrackMetricsSnapshot {
            received,
            decoded,
            uploaded,
            submitted,
            activity,
            has_present_receipt: self.presentation_path == PresentationPath::SatellitePresent
                && self.presented.total > 0,
        }
    }
}

impl super::MultiTrackSink {
    /// Supplies the UI output path without inferring visibility from incoming frame activity.
    pub fn update_output_state(
        &self,
        track_id: u16,
        visible: bool,
        satellite_presented: Option<u64>,
    ) {
        let now = Instant::now();
        if let Some(sink) = self.tracks.lock().get_mut(&track_id) {
            sink.metrics.set_visible(visible, now);
            match satellite_presented {
                Some(total) => sink.metrics.observe_presented(total, now),
                None => sink.metrics.use_paint_submit(now),
            }
        }
    }
}

pub fn redacted_report(tracks: &[(u16, TrackMetricsSnapshot)]) -> String {
    let has_present_receipts = tracks.iter().any(|(_, track)| track.has_present_receipt);
    let mut out = String::from(if has_present_receipts {
        "PrismaDesk track metrics; final stage=present-receipt where marked, otherwise paint-submit
"
    } else {
        "PrismaDesk track metrics; final stage=paint-submit (not present receipt)
"
    });
    for (index, (_, track)) in tracks.iter().enumerate() {
        let final_stage = if track.has_present_receipt {
            "present-receipt"
        } else {
            "paint-submit"
        };
        out.push_str(&format!(
            "track[{}] final_stage={} receive={:.1}fps decode={:.1}fps upload={:.1}fps submit={:.1}fps receive_age_ms={} decode_age_ms={} upload_age_ms={} submit_age_ms={} state={:?}
",
            index,
            final_stage,
            track.received.fps,
            track.decoded.fps,
            track.uploaded.fps,
            track.submitted.fps,
            track.received.age_ms.map_or_else(|| "n/a".into(), |age| age.to_string()),
            track.decoded.age_ms.map_or_else(|| "n/a".into(), |age| age.to_string()),
            track.uploaded.age_ms.map_or_else(|| "n/a".into(), |age| age.to_string()),
            track.submitted.age_ms.map_or_else(|| "n/a".into(), |age| age.to_string()),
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
        assert!(!snapshot.has_present_receipt);
        let report = redacted_report(&[(42, snapshot)]);
        assert!(report.contains("track[0]"));
        assert!(report.contains("paint-submit"));
        assert!(report.contains("final_stage=paint-submit"));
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
        after_success.observe_presented(1, base);
        before_success.observe_presented(0, base);
        for frame in 1..=180 {
            let now = at(base, frame);
            for metrics in [&mut after_success, &mut before_success] {
                metrics.note_received(now);
                metrics.observe_decoded(frame + 1, now);
                metrics.note_uploaded(now);
                assert!(!metrics.note_submitted(now));
            }
            after_success.observe_presented(1, now);
            before_success.observe_presented(0, now);
        }

        let end = base + Duration::from_secs(3);
        let after = after_success.snapshot(end);
        let before = before_success.snapshot(end);
        assert_eq!(after.activity, TrackActivity::Stalled);
        assert_eq!(before.activity, TrackActivity::Stalled);
        assert!(after.has_present_receipt);
        assert!(!before.has_present_receipt);
        assert_eq!(after.submitted.total, 1);
        assert_eq!(after.submitted.fps, 0.0);
        assert_eq!(after.submitted.age_ms, Some(3_000));
        assert_eq!(before.submitted.total, 0);
        assert_eq!(before.submitted.age_ms, None);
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
            metrics.observe_presented(frame + 1, now);
        }
        let snapshot = metrics.snapshot(base + Duration::from_secs(1));
        assert_eq!(snapshot.activity, TrackActivity::Live);
        assert!(snapshot.has_present_receipt);
        assert_eq!(snapshot.submitted.total, 60);
        assert_eq!(snapshot.submitted.fps, 60.0);
        let report = redacted_report(&[(42, snapshot)]);
        assert!(report.contains("final_stage=present-receipt"));
        assert!(!report.contains("42"));
    }

    #[test]
    fn zero_successful_presents_do_not_claim_a_present_receipt() {
        let base = Instant::now();
        let mut metrics = TrackMetrics::default();
        metrics.note_received(base);
        metrics.observe_decoded(1, base);
        metrics.note_uploaded(base);
        metrics.observe_presented(0, base);
        let waiting = metrics.snapshot(base);
        assert!(!waiting.has_present_receipt);
        assert_eq!(waiting.submitted.total, 0);
        let report = redacted_report(&[(42, waiting)]);
        assert!(report.contains("final_stage=paint-submit"));
        assert!(!report.contains("final_stage=present-receipt"));

        let first_present_at = base + Duration::from_millis(16);
        metrics.observe_presented(1, first_present_at);
        let presented = metrics.snapshot(first_present_at);
        assert!(presented.has_present_receipt);
        assert_eq!(presented.submitted.total, 1);
    }
}
