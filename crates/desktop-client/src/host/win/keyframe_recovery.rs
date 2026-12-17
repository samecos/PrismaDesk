//! Per-display keyframe recovery bookkeeping and output confirmation helpers for the Windows
//! host backend.
//!
//! A keyframe request is armed per display and stays pending across empty capture polls and
//! recoverable capture / encode failures. It is only consumed once an encoded frame set confirms
//! a keyframe on every substream (single stream or Dual-NV12 substreams 0 and 1). Fallback
//! keyframe requests issued after a reference-frame invalidation could not be executed are
//! rate-limited per display so a failing encoder does not force a keyframe on every frame.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// Minimum interval between fallback keyframe requests armed for one display after reference
/// invalidation was not executed by the encoder.
pub(crate) const FALLBACK_KEYFRAME_MIN_INTERVAL: Duration = Duration::from_millis(250);

/// Recovery state of one display.
#[derive(Debug, Default)]
struct DisplayRecovery {
    /// True while the display still owes a confirmed keyframe output.
    keyframe_pending: bool,
    /// True after the pending request was submitted to the encoder. Asynchronous encoders may
    /// need several more input frames before the requested IDR can be drained.
    force_submitted: bool,
    /// Time of the last fallback keyframe request armed after a failed invalidation.
    last_fallback_request: Option<Instant>,
}

/// Tracks pending keyframe recovery independently per display.
#[derive(Debug, Default)]
pub(crate) struct KeyframeRecovery {
    displays: BTreeMap<u32, DisplayRecovery>,
}

impl KeyframeRecovery {
    /// Creates an empty recovery tracker.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Drops all recovery state for a closed track.
    pub(crate) fn remove(&mut self, display_id: u32) {
        self.displays.remove(&display_id);
    }

    /// Arms a keyframe request for `display_id`.
    ///
    /// Repeated requests coalesce while a keyframe output is still pending.
    pub(crate) fn request_keyframe(&mut self, display_id: u32) {
        let state = self.displays.entry(display_id).or_default();
        if !state.keyframe_pending {
            state.force_submitted = false;
        }
        state.keyframe_pending = true;
    }

    /// Records a fresh encoder whose first output is already guaranteed to be an IDR.
    ///
    /// A client request arriving before that output coalesces with the initial IDR instead of
    /// restarting the new encoder again.
    pub(crate) fn encoder_started(&mut self, display_id: u32) {
        let state = self.displays.entry(display_id).or_default();
        state.keyframe_pending = true;
        state.force_submitted = true;
    }

    /// Arms a fallback keyframe after reference-frame invalidation could not be executed.
    ///
    /// Returns `true` when a new request was armed. Returns `false` when a keyframe is already
    /// pending or the per-display cooldown has not elapsed yet.
    pub(crate) fn request_fallback_keyframe(&mut self, display_id: u32, now: Instant) -> bool {
        let state = self.displays.entry(display_id).or_default();
        if state.keyframe_pending {
            return false;
        }
        if let Some(last) = state.last_fallback_request
            && now.saturating_duration_since(last) < FALLBACK_KEYFRAME_MIN_INTERVAL
        {
            return false;
        }
        state.keyframe_pending = true;
        state.last_fallback_request = Some(now);
        true
    }

    /// Returns whether `display_id` still owes a keyframe.
    ///
    /// Empty capture polls and recoverable capture / encode failures never clear this flag.
    pub(crate) fn pending(&self, display_id: u32) -> bool {
        self.displays
            .get(&display_id)
            .is_some_and(|state| state.keyframe_pending)
    }

    /// Returns whether the pending request still has to be submitted to the encoder.
    pub(crate) fn needs_submission(&self, display_id: u32) -> bool {
        self.displays
            .get(&display_id)
            .is_some_and(|state| state.keyframe_pending && !state.force_submitted)
    }

    /// Marks the pending request as submitted without consuming its output confirmation.
    pub(crate) fn force_submitted(&mut self, display_id: u32) {
        if let Some(state) = self.displays.get_mut(&display_id)
            && state.keyframe_pending
        {
            state.force_submitted = true;
        }
    }

    /// Allows one new submission after a real encode failure.
    ///
    /// Empty asynchronous output is not a failure and must not call this method.
    pub(crate) fn encode_failed(&mut self, display_id: u32) {
        if let Some(state) = self.displays.get_mut(&display_id)
            && state.keyframe_pending
        {
            state.force_submitted = false;
        }
    }

    /// Consumes the pending request after the encoder confirmed a keyframe output.
    ///
    /// Returns `true` when a pending request was actually cleared.
    pub(crate) fn keyframe_confirmed(&mut self, display_id: u32) -> bool {
        let Some(state) = self.displays.get_mut(&display_id) else {
            return false;
        };
        let consumed = state.keyframe_pending;
        state.keyframe_pending = false;
        state.force_submitted = false;
        consumed
    }
}

/// Returns whether a non-empty encoded frame set confirms a keyframe on every substream.
///
/// Dual-NV12 emits substream 0 and 1 for the same frame; both must be keyframes for the first
/// valid output to be independently decodable.
pub(crate) fn outputs_confirm_keyframe(is_keyframe: impl IntoIterator<Item = bool>) -> bool {
    let mut any = false;
    for keyframe in is_keyframe {
        any = true;
        if !keyframe {
            return false;
        }
    }
    any
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_polls_and_recoverable_failure_keep_keyframe_request_until_output() {
        enum Poll {
            Empty,
            RecoverableError,
            DualStreamFrame([bool; 2]),
        }

        let mut recovery = KeyframeRecovery::new();
        // Display 0 received a keyframe request from the client; display 1 is healthy.
        recovery.request_keyframe(0);
        assert!(recovery.pending(0));
        assert!(!recovery.pending(1));

        let polls = [
            Poll::Empty,
            Poll::Empty,
            Poll::Empty,
            Poll::RecoverableError,
            Poll::DualStreamFrame([true, true]),
        ];
        let mut first_valid_output = None;
        let mut encoded_with_force = false;
        for (index, poll) in polls.into_iter().enumerate() {
            match poll {
                Poll::Empty | Poll::RecoverableError => {
                    // capture_and_encode returns Ok(Vec::new()) for an empty poll and Err for a
                    // recoverable failure; neither path may consume the pending keyframe request.
                    assert!(
                        recovery.pending(0),
                        "poll {index} consumed the pending keyframe request"
                    );
                }
                Poll::DualStreamFrame(keyframes) => {
                    // The first valid frame is encoded with the request still armed (force_idr =
                    // true) and emits keyframes on both substreams, so it decodes independently.
                    encoded_with_force = recovery.pending(0);
                    if outputs_confirm_keyframe(keyframes) {
                        assert!(recovery.keyframe_confirmed(0));
                        first_valid_output = Some(keyframes);
                    }
                }
            }
        }
        assert!(encoded_with_force);
        assert_eq!(first_valid_output, Some([true, true]));
        assert!(!recovery.pending(0));
        // The healthy display was never touched or rebuilt.
        assert!(!recovery.pending(1));
    }

    #[test]
    fn partial_dual_stream_output_does_not_consume_pending_request() {
        let mut recovery = KeyframeRecovery::new();
        recovery.request_keyframe(0);
        // Only one substream being a keyframe does not confirm recovery.
        assert!(!outputs_confirm_keyframe([true, false]));
        assert!(recovery.pending(0));
        // A complete keyframe output on both substreams consumes the request.
        assert!(outputs_confirm_keyframe([true, true]));
        assert!(recovery.keyframe_confirmed(0));
        assert!(!recovery.pending(0));
    }

    #[test]
    fn dual_stream_displays_recover_independently_without_rebuilding_the_other_screen() {
        let mut recovery = KeyframeRecovery::new();
        recovery.request_keyframe(0);
        recovery.request_keyframe(1);
        // Display 0 delivers both substreams as keyframes first.
        assert!(outputs_confirm_keyframe([true, true]));
        assert!(recovery.keyframe_confirmed(0));
        assert!(!recovery.pending(0));
        // Display 1 keeps its pending recovery and is not reset or rebuilt.
        assert!(recovery.pending(1));
        // Display 1 then delivers its own keyframe output.
        assert!(recovery.keyframe_confirmed(1));
        assert!(!recovery.pending(1));
    }

    #[test]
    fn fallback_keyframe_requests_are_rate_limited_per_display() {
        let t0 = Instant::now();
        let mut recovery = KeyframeRecovery::new();
        assert!(recovery.request_fallback_keyframe(0, t0));
        // Repeated failures while a keyframe is pending do not pile up more requests.
        for step in 1..=5 {
            assert!(!recovery.request_fallback_keyframe(0, t0 + Duration::from_millis(step * 10)));
        }
        assert!(recovery.keyframe_confirmed(0));
        // Another failure right after the keyframe still respects the cooldown.
        assert!(!recovery.request_fallback_keyframe(
            0,
            t0 + FALLBACK_KEYFRAME_MIN_INTERVAL - Duration::from_millis(1)
        ));
        // The cooldown expires and the next failure can arm one new request.
        assert!(recovery.request_fallback_keyframe(0, t0 + FALLBACK_KEYFRAME_MIN_INTERVAL));
        // Other displays have their own cooldown state.
        assert!(recovery.request_fallback_keyframe(1, t0));
    }

    #[test]
    fn closing_a_track_drops_its_pending_recovery_state() {
        let mut recovery = KeyframeRecovery::new();
        recovery.request_keyframe(0);
        recovery.remove(0);
        assert!(!recovery.pending(0));
        assert!(!recovery.keyframe_confirmed(0));
    }
}
