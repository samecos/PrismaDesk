//! Capture poll timeout budgeting for the host media thread.
//!
//! The budget decision lives with [`super::media_flow::TrackScheduler`] so the scheduler and the
//! media loop share one implementation; this module re-exports it for focused tests.

#[allow(unused_imports)]
pub(crate) use super::media_flow::track_capture_timeout_ms;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn single_track_keeps_the_full_budget_clamped_to_1_to_8_ms() {
        assert_eq!(track_capture_timeout_ms(1, Duration::from_millis(16)), 8);
        assert_eq!(track_capture_timeout_ms(1, Duration::from_millis(8)), 4);
        assert_eq!(track_capture_timeout_ms(1, Duration::from_millis(4)), 2);
        assert_eq!(track_capture_timeout_ms(1, Duration::from_micros(500)), 1);
        assert_eq!(track_capture_timeout_ms(1, Duration::from_millis(1000)), 8);
    }

    #[test]
    fn multi_track_polling_never_uses_a_zero_wait_branch() {
        for track_count in 2..=8 {
            let timeout_ms = track_capture_timeout_ms(track_count, Duration::from_millis(16));
            assert!(
                timeout_ms >= 1,
                "track_count {track_count} received a zero capture timeout"
            );
            assert!(timeout_ms <= 8);
        }
        // Two streams share the single-track budget (8 ms at 60 Hz) as 4 ms each.
        assert_eq!(track_capture_timeout_ms(2, Duration::from_millis(16)), 4);
        // Three streams share it as 2 ms each, keeping the total wait inside the budget.
        assert_eq!(track_capture_timeout_ms(3, Duration::from_millis(16)), 2);
        // High refresh rate periods still give each stream a bounded wait window.
        assert_eq!(track_capture_timeout_ms(2, Duration::from_millis(6)), 1);
        assert_eq!(track_capture_timeout_ms(4, Duration::from_millis(6)), 1);
    }
}
