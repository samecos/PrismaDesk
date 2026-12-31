//! Shared atomic `PasteText` execution helper used by both Windows host implementations.
//!
//! Guarantees the strict write-then-recheck-then-inject contract:
//! 1. Require authenticated session and deduplicate per-session `request_id` (bounded LRU/TTL).
//! 2. Validate text size/content and input availability.
//! 3. Capture emergency-release epoch and foreground window before touching the clipboard.
//! 4. Write plain text (normalizing Windows line endings) and immediately release the clipboard
//!    lock without waiting for the target app.
//! 5. Re-verify emergency-release epoch, foreground window, and post-write clipboard sequence
//!    number before injecting a single complete `Ctrl+V` chord (`LCtrl↓ V↓ V↑ LCtrl↑`).
//! 6. Never inject when writing failed, writing outcome is unknown, or the target changed; on
//!    injection failure, release all held keys and report [`PasteTextStatus::InjectFailed`].

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use prismadesk_proto::{InputEvent, PasteTextStatus};

use crate::clipboard_win::{PasteClipboardWriteOutcome, WinClipboardManager};
use crate::input_power::Win32InputInjector;

/// Maximum plain-text payload accepted by `ControlMessage::PasteText` (8 MiB, matching
/// `prismadesk_client_core::MAX_CLIPBOARD_PAYLOAD_BYTES`).
pub const MAX_PASTE_TEXT_BYTES: usize = 8 * 1024 * 1024;
/// Maximum cached `request_id` outcomes retained per session for deduplication.
pub const MAX_PASTE_DEDUPE_ENTRIES: usize = 128;
/// Retention duration for cached `request_id` outcomes.
pub const PASTE_DEDUPE_TTL: Duration = Duration::from_secs(60);

/// Returns the four wire events for one complete `Ctrl+V` chord.
pub fn ctrl_v_chord_events() -> [InputEvent; 4] {
    [
        InputEvent::KeyboardKey {
            scancode: 0x1D,
            vk_code: 0xA2,
            pressed: true,
            is_extended: false,
        },
        InputEvent::KeyboardKey {
            scancode: 0x2F,
            vk_code: 0x56,
            pressed: true,
            is_extended: false,
        },
        InputEvent::KeyboardKey {
            scancode: 0x2F,
            vk_code: 0x56,
            pressed: false,
            is_extended: false,
        },
        InputEvent::KeyboardKey {
            scancode: 0x1D,
            vk_code: 0xA2,
            pressed: false,
            is_extended: false,
        },
    ]
}

/// Bounded per-session deduplication cache for `PasteText` request IDs.
#[derive(Debug, Default)]
pub struct PasteRequestCache {
    entries: VecDeque<(u64, PasteTextStatus, Instant)>,
}

impl PasteRequestCache {
    /// Creates an empty cache.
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

    /// Returns the cached status for `request_id` if still within TTL.
    pub fn get(&mut self, request_id: u64, now: Instant) -> Option<PasteTextStatus> {
        self.prune(now);
        self.entries
            .iter()
            .rev()
            .find(|(id, _, _)| *id == request_id)
            .map(|(_, status, _)| *status)
    }

    /// Records `status` for `request_id`, evicting expired or oldest entries past capacity.
    pub fn record(&mut self, request_id: u64, status: PasteTextStatus, now: Instant) {
        self.entries.retain(|(id, _, _)| *id != request_id);
        self.entries.push_back((request_id, status, now));
        self.prune(now);
    }

    /// Returns the number of currently retained entries.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Platform boundary for executing one `PasteText` request.
pub trait PasteHostOps {
    /// Returns whether input injection is currently permitted and available.
    fn is_input_available(&self) -> bool;
    /// Monotonic counter bumped whenever an emergency `ReleaseAllKeys` arrives.
    fn emergency_release_epoch(&self) -> u64;
    /// Returns the active desktop foreground window identifier, if available.
    fn foreground_window(&mut self) -> Option<u64>;
    /// Returns the current clipboard sequence number without locking or reading contents.
    fn clipboard_sequence(&self) -> u32;
    /// Writes plain text to the clipboard and immediately releases the clipboard lock.
    fn write_plain_text(&mut self, text: &str) -> PasteClipboardWriteOutcome;
    /// Injects one complete `Ctrl+V` chord (`LCtrl↓ V↓ V↑ LCtrl↑`).
    fn inject_ctrl_v(&mut self) -> Result<(), String>;
    /// Clears all held keys after a failed injection attempt.
    fn release_all_keys(&mut self);
}

/// Executes one `PasteText` request following the strict write/recheck/inject contract.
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
        PasteClipboardWriteOutcome::Written { sequence } => sequence,
        PasteClipboardWriteOutcome::Failed => return finish(cache, PasteTextStatus::WriteFailed),
        PasteClipboardWriteOutcome::Unknown => return finish(cache, PasteTextStatus::WriteUnknown),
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

/// Queries the active input desktop's foreground window handle on Windows.
pub fn current_foreground_window() -> Option<u64> {
    #[cfg(windows)]
    {
        // SAFETY: `sync_thread_to_input_desktop` handles null checks internally and
        // `GetForegroundWindow` takes no arguments.
        unsafe {
            crate::input_power::windows_input::sync_thread_to_input_desktop();
            let hwnd = windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow();
            let raw = hwnd.0 as usize as u64;
            (raw != 0).then_some(raw)
        }
    }
    #[cfg(not(windows))]
    {
        Some(1)
    }
}

/// Production adapter binding [`WinClipboardManager`] and [`Win32InputInjector`] without holding
/// the input lock while writing the clipboard (so emergency `ReleaseAllKeys` is never blocked).
pub struct WinPasteHostOps<'a> {
    pub clipboard: &'a parking_lot::Mutex<WinClipboardManager>,
    pub input: &'a parking_lot::Mutex<Win32InputInjector>,
    pub emergency_release_epoch: &'a std::sync::atomic::AtomicU64,
}

impl PasteHostOps for WinPasteHostOps<'_> {
    fn is_input_available(&self) -> bool {
        true
    }

    fn emergency_release_epoch(&self) -> u64 {
        self.emergency_release_epoch
            .load(std::sync::atomic::Ordering::Acquire)
    }

    fn foreground_window(&mut self) -> Option<u64> {
        current_foreground_window()
    }

    fn clipboard_sequence(&self) -> u32 {
        self.clipboard.lock().current_sequence_number()
    }

    fn write_plain_text(&mut self, text: &str) -> PasteClipboardWriteOutcome {
        self.clipboard.lock().write_plain_text_for_paste(text)
    }

    fn inject_ctrl_v(&mut self) -> Result<(), String> {
        let chord = ctrl_v_chord_events();
        self.input
            .lock()
            .inject_batch(&chord)
            .map(|_| ())
            .map_err(|err| err.to_string())
    }

    fn release_all_keys(&mut self) {
        let _ = self
            .input
            .lock()
            .inject_batch(&[InputEvent::ReleaseAllKeys]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakePasteOps {
        input_available: bool,
        epoch: u64,
        fg_calls: Vec<Option<u64>>,
        seq: u32,
        seq_after_write: Option<u32>,
        epoch_after_write: Option<u64>,
        write_outcome: PasteClipboardWriteOutcome,
        inject_result: Result<(), String>,
        writes: Vec<String>,
        injected_chords: usize,
        released: usize,
    }

    impl FakePasteOps {
        fn ok() -> Self {
            Self {
                input_available: true,
                epoch: 1,
                fg_calls: vec![Some(100), Some(100)],
                seq: 1,
                seq_after_write: None,
                epoch_after_write: None,
                write_outcome: PasteClipboardWriteOutcome::Written { sequence: 2 },
                inject_result: Ok(()),
                writes: Vec::new(),
                injected_chords: 0,
                released: 0,
            }
        }
    }

    impl PasteHostOps for FakePasteOps {
        fn is_input_available(&self) -> bool {
            self.input_available
        }
        fn emergency_release_epoch(&self) -> u64 {
            self.epoch
        }
        fn foreground_window(&mut self) -> Option<u64> {
            if self.fg_calls.len() > 1 {
                self.fg_calls.remove(0)
            } else {
                self.fg_calls.first().copied().flatten()
            }
        }
        fn clipboard_sequence(&self) -> u32 {
            self.seq
        }
        fn write_plain_text(&mut self, text: &str) -> PasteClipboardWriteOutcome {
            self.writes.push(text.to_owned());
            if let PasteClipboardWriteOutcome::Written { sequence } = self.write_outcome {
                self.seq = self.seq_after_write.unwrap_or(sequence);
            }
            if let Some(ep) = self.epoch_after_write {
                self.epoch = ep;
            }
            self.write_outcome
        }
        fn inject_ctrl_v(&mut self) -> Result<(), String> {
            self.injected_chords += 1;
            self.inject_result.clone()
        }
        fn release_all_keys(&mut self) {
            self.released += 1;
        }
    }

    #[test]
    fn paste_writes_then_rechecks_then_injects_once_and_deduplicates() {
        let mut cache = PasteRequestCache::new();
        let mut ops = FakePasteOps::ok();
        let now = Instant::now();

        let status = execute_paste_text_request(true, 1, "NEW", &mut cache, &mut ops, now);
        assert_eq!(status, PasteTextStatus::Injected);
        assert_eq!(ops.writes, vec!["NEW"]);
        assert_eq!(ops.injected_chords, 1);

        // Duplicate request_id must return cached outcome without rewriting or reinjecting.
        let dup = execute_paste_text_request(true, 1, "NEW", &mut cache, &mut ops, now);
        assert_eq!(dup, PasteTextStatus::Injected);
        assert_eq!(ops.writes.len(), 1);
        assert_eq!(ops.injected_chords, 1);
    }

    #[test]
    fn write_failure_unknown_target_change_and_epoch_bump_never_inject_ctrl_v() {
        let now = Instant::now();

        // WriteFailed
        let mut cache = PasteRequestCache::new();
        let mut ops = FakePasteOps::ok();
        ops.write_outcome = PasteClipboardWriteOutcome::Failed;
        assert_eq!(
            execute_paste_text_request(true, 1, "NEW", &mut cache, &mut ops, now),
            PasteTextStatus::WriteFailed
        );
        assert_eq!(ops.injected_chords, 0);

        // WriteUnknown
        let mut ops = FakePasteOps::ok();
        ops.write_outcome = PasteClipboardWriteOutcome::Unknown;
        assert_eq!(
            execute_paste_text_request(true, 2, "NEW", &mut cache, &mut ops, now),
            PasteTextStatus::WriteUnknown
        );
        assert_eq!(ops.injected_chords, 0);

        // Foreground window changed after write
        let mut ops = FakePasteOps::ok();
        ops.fg_calls = vec![Some(100), Some(200)];
        assert_eq!(
            execute_paste_text_request(true, 3, "NEW", &mut cache, &mut ops, now),
            PasteTextStatus::TargetChanged
        );
        assert_eq!(ops.injected_chords, 0);

        // Clipboard sequence changed by another process after write
        let mut ops = FakePasteOps::ok();
        ops.seq_after_write = Some(99);
        assert_eq!(
            execute_paste_text_request(true, 4, "NEW", &mut cache, &mut ops, now),
            PasteTextStatus::TargetChanged
        );
        assert_eq!(ops.injected_chords, 0);

        // Emergency release happened during write
        let mut ops = FakePasteOps::ok();
        ops.epoch_after_write = Some(2);
        assert_eq!(
            execute_paste_text_request(true, 5, "NEW", &mut cache, &mut ops, now),
            PasteTextStatus::TargetChanged
        );
        assert_eq!(ops.injected_chords, 0);

        // Missing foreground window before write
        let mut ops = FakePasteOps::ok();
        ops.fg_calls = vec![None];
        assert_eq!(
            execute_paste_text_request(true, 6, "NEW", &mut cache, &mut ops, now),
            PasteTextStatus::TargetChanged
        );
        assert_eq!(ops.writes.len(), 0);
        assert_eq!(ops.injected_chords, 0);
    }

    #[test]
    fn inject_failure_clears_held_keys_and_invalid_or_unauth_requests_are_rejected() {
        let now = Instant::now();
        let mut cache = PasteRequestCache::new();

        let mut ops = FakePasteOps::ok();
        ops.inject_result = Err("SendInput blocked".into());
        assert_eq!(
            execute_paste_text_request(true, 1, "NEW", &mut cache, &mut ops, now),
            PasteTextStatus::InjectFailed
        );
        assert_eq!(ops.injected_chords, 1);
        assert_eq!(ops.released, 1);

        // Unauthenticated request is rejected without caching.
        let mut ops = FakePasteOps::ok();
        assert_eq!(
            execute_paste_text_request(false, 2, "NEW", &mut cache, &mut ops, now),
            PasteTextStatus::Rejected
        );
        assert_eq!(cache.get(2, now), None);

        // Empty / NUL / oversized / unavailable input
        assert_eq!(
            execute_paste_text_request(true, 3, "", &mut cache, &mut ops, now),
            PasteTextStatus::Rejected
        );
        assert_eq!(
            execute_paste_text_request(true, 4, "a\0b", &mut cache, &mut ops, now),
            PasteTextStatus::Rejected
        );
        let huge = "x".repeat(MAX_PASTE_TEXT_BYTES + 1);
        assert_eq!(
            execute_paste_text_request(true, 5, &huge, &mut cache, &mut ops, now),
            PasteTextStatus::Rejected
        );
        ops.input_available = false;
        assert_eq!(
            execute_paste_text_request(true, 6, "ok", &mut cache, &mut ops, now),
            PasteTextStatus::Rejected
        );
        assert!(ops.writes.is_empty());
    }

    #[test]
    fn dedupe_cache_caps_entries_and_expires_old_requests() {
        let mut cache = PasteRequestCache::new();
        let t0 = Instant::now();
        for id in 1..=(MAX_PASTE_DEDUPE_ENTRIES as u64 + 10) {
            cache.record(id, PasteTextStatus::Injected, t0);
        }
        assert_eq!(cache.len(), MAX_PASTE_DEDUPE_ENTRIES);
        assert_eq!(cache.get(1, t0), None);
        assert_eq!(
            cache.get(MAX_PASTE_DEDUPE_ENTRIES as u64 + 10, t0),
            Some(PasteTextStatus::Injected)
        );
        assert_eq!(
            cache.get(
                MAX_PASTE_DEDUPE_ENTRIES as u64 + 10,
                t0 + PASTE_DEDUPE_TTL + Duration::from_secs(1)
            ),
            None
        );
    }

    #[test]
    fn normalize_windows_newlines_preserves_spaces_tabs_and_unicode() {
        assert_eq!(
            crate::clipboard_win::normalize_windows_newlines(" 你好\n世界\r\n\t表情🌍\r末行 "),
            " 你好\r\n世界\r\n\t表情🌍\r\n末行 "
        );
    }
}
