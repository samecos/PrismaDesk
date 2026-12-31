//! Cross-platform atomic `PasteText` helper for the desktop client's host side.
//!
//! Mirrors `prismadesk-host`'s `clipboard_paste` contract so unit tests can verify request
//! deduplication, target rechecks, failure reporting, and serial input ordering on non-Windows
//! hosts (macOS / Linux) as well as Windows.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use prismadesk_proto::PasteTextStatus;

/// Maximum plain-text payload accepted by `ControlMessage::PasteText` (8 MiB).
pub const MAX_PASTE_TEXT_BYTES: usize = 8 * 1024 * 1024;
/// Maximum cached `request_id` outcomes retained per session for deduplication.
pub const MAX_PASTE_DEDUPE_ENTRIES: usize = 128;
/// Retention duration for cached `request_id` outcomes.
pub const PASTE_DEDUPE_TTL: Duration = Duration::from_secs(60);

/// Outcome of writing plain text to a clipboard backend during `PasteText`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteWriteOutcome {
    Written { sequence: u32 },
    Failed,
    Unknown,
}

/// Bounded per-session deduplication cache for `PasteText` request IDs.
#[derive(Debug, Default)]
pub struct PasteRequestCache {
    entries: VecDeque<(u64, PasteTextStatus, Instant)>,
}

impl PasteRequestCache {
    pub fn new() -> Self {
        Self::default()
    }

    fn prune(&mut self, now: Instant) {
        while let Some((_, _, at)) = self.entries.front() {
            if now.saturating_duration_since(*at) > PASTE_DEDUPE_TTL {
                self.entries.pop_front();
            } else {
                break;
            }
        }
        while self.entries.len() > MAX_PASTE_DEDUPE_ENTRIES {
            self.entries.pop_front();
        }
    }

    pub fn get(&mut self, request_id: u64, now: Instant) -> Option<PasteTextStatus> {
        self.prune(now);
        self.entries
            .iter()
            .rev()
            .find(|(id, _, _)| *id == request_id)
            .map(|(_, status, _)| *status)
    }

    pub fn record(&mut self, request_id: u64, status: PasteTextStatus, now: Instant) {
        self.entries.retain(|(id, _, _)| *id != request_id);
        self.entries.push_back((request_id, status, now));
        self.prune(now);
    }
}

/// Platform boundary for executing one desktop-host `PasteText` request.
pub trait PasteHostOps {
    fn is_input_available(&self) -> bool;
    fn emergency_release_epoch(&self) -> u64;
    fn foreground_window(&mut self) -> Option<u64>;
    fn clipboard_sequence(&self) -> u32;
    fn write_plain_text(&mut self, text: &str) -> PasteWriteOutcome;
    fn inject_ctrl_v(&mut self) -> Result<(), String>;
    fn release_all_keys(&mut self);
}

/// Executes one `PasteText` request following the strict write/recheck/inject contract.
#[allow(dead_code)]
pub fn execute_paste_text_request(
    authenticated: bool,
    request_id: u64,
    text: &str,
    cache: &mut PasteRequestCache,
    ops: &mut impl PasteHostOps,
    now: Instant,
) -> PasteTextStatus {
    if !authenticated {
        return PasteTextStatus::Rejected;
    }
    if let Some(previous) = cache.get(request_id, now) {
        return previous;
    }
    let finish = |cache: &mut PasteRequestCache, status: PasteTextStatus| {
        cache.record(request_id, status, now);
        status
    };
    if request_id == 0
        || text.is_empty()
        || text.len() > MAX_PASTE_TEXT_BYTES
        || text.contains('\0')
        || !ops.is_input_available()
    {
        return finish(cache, PasteTextStatus::Rejected);
    }
    let epoch_before = ops.emergency_release_epoch();
    let fg_before = ops.foreground_window();
    if fg_before.is_none() {
        return finish(cache, PasteTextStatus::TargetChanged);
    }
    let written_seq = match ops.write_plain_text(text) {
        PasteWriteOutcome::Written { sequence } => sequence,
        PasteWriteOutcome::Failed => return finish(cache, PasteTextStatus::WriteFailed),
        PasteWriteOutcome::Unknown => return finish(cache, PasteTextStatus::WriteUnknown),
    };
    if ops.emergency_release_epoch() != epoch_before
        || ops.foreground_window() != fg_before
        || (written_seq != 0 && ops.clipboard_sequence() != written_seq)
    {
        return finish(cache, PasteTextStatus::TargetChanged);
    }
    match ops.inject_ctrl_v() {
        Ok(()) => finish(cache, PasteTextStatus::Injected),
        Err(_) => {
            ops.release_all_keys();
            finish(cache, PasteTextStatus::InjectFailed)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockOps {
        seq: u32,
        epoch: u64,
        fg: Vec<Option<u64>>,
        outcome: PasteWriteOutcome,
        inject_err: Option<&'static str>,
        writes: Vec<String>,
        pastes: usize,
        releases: usize,
    }

    impl PasteHostOps for MockOps {
        fn is_input_available(&self) -> bool {
            true
        }
        fn emergency_release_epoch(&self) -> u64 {
            self.epoch
        }
        fn foreground_window(&mut self) -> Option<u64> {
            if self.fg.len() > 1 {
                self.fg.remove(0)
            } else {
                self.fg.first().copied().flatten()
            }
        }
        fn clipboard_sequence(&self) -> u32 {
            self.seq
        }
        fn write_plain_text(&mut self, text: &str) -> PasteWriteOutcome {
            self.writes.push(text.to_owned());
            if let PasteWriteOutcome::Written { sequence } = self.outcome {
                self.seq = sequence;
            }
            self.outcome
        }
        fn inject_ctrl_v(&mut self) -> Result<(), String> {
            self.pastes += 1;
            self.inject_err.map_or(Ok(()), |msg| Err(msg.to_owned()))
        }
        fn release_all_keys(&mut self) {
            self.releases += 1;
        }
    }

    #[test]
    fn desktop_host_paste_deduplicates_and_guards_target_changes() {
        let mut cache = PasteRequestCache::new();
        let now = Instant::now();
        let mut ops = MockOps {
            seq: 1,
            epoch: 0,
            fg: vec![Some(7), Some(7)],
            outcome: PasteWriteOutcome::Written { sequence: 2 },
            inject_err: None,
            writes: Vec::new(),
            pastes: 0,
            releases: 0,
        };
        assert_eq!(
            execute_paste_text_request(true, 11, "HELLO", &mut cache, &mut ops, now),
            PasteTextStatus::Injected
        );
        assert_eq!(
            execute_paste_text_request(true, 11, "HELLO", &mut cache, &mut ops, now),
            PasteTextStatus::Injected
        );
        assert_eq!(ops.writes.len(), 1);
        assert_eq!(ops.pastes, 1);

        let mut ops_changed = MockOps {
            seq: 1,
            epoch: 0,
            fg: vec![Some(7), Some(8)],
            outcome: PasteWriteOutcome::Written { sequence: 2 },
            inject_err: None,
            writes: Vec::new(),
            pastes: 0,
            releases: 0,
        };
        assert_eq!(
            execute_paste_text_request(true, 12, "HELLO", &mut cache, &mut ops_changed, now),
            PasteTextStatus::TargetChanged
        );
        assert_eq!(ops_changed.pastes, 0);

        let mut ops_err = MockOps {
            seq: 1,
            epoch: 0,
            fg: vec![Some(7), Some(7)],
            outcome: PasteWriteOutcome::Written { sequence: 2 },
            inject_err: Some("blocked"),
            writes: Vec::new(),
            pastes: 0,
            releases: 0,
        };
        assert_eq!(
            execute_paste_text_request(true, 13, "HELLO", &mut cache, &mut ops_err, now),
            PasteTextStatus::InjectFailed
        );
        assert_eq!(ops_err.releases, 1);
    }
}
