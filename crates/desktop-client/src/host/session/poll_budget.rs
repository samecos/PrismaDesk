//! Capture poll timeout budgeting for the host media thread.

use std::time::Duration;

/// Returns the capture wait timeout (milliseconds) used for every active track in one tick.
///
/// A single track gets the full single-track budget (`period / 2`, clamped to 1..=8 ms). With
/// multiple tracks the budget is split evenly so each track still gets at least 1 ms and no
/// stream is polled with a zero timeout; the per-track share shrinks as tracks are added so idle
/// monitors cannot stall the loop for the whole capture period.
pub(crate) fn track_capture_timeout_ms(track_count: usize, period: Duration) -> u32 {
    let single_timeout_ms = ((period.as_millis() as u32) / 2).clamp(1, 8);
    if track_count <= 1 {
        return single_timeout_ms;
    }
    (single_timeout_ms / track_count as u32).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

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
