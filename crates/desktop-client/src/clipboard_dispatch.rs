//! Per-target local clipboard dispatch for manual push, paste and automatic synchronization.
//!
//! Each selected session applies its own `ClipboardPolicy` and the checked
//! `ClientSession::send_clipboard` validation before anything is queued; the returned
//! `ClipboardDispatchResult` distinguishes queued, policy-skipped and failed targets so notices
//! and synthesized paste keystrokes only account for payloads that were actually enqueued.

use prismadesk_client_core::ClientError;
use prismadesk_proto::{ClipboardPayload, ClipboardPolicy};

/// One connected session target that can accept a local clipboard payload.
///
/// The implementation mirrors `ClientSession`: `send_clipboard` enforces the session's
/// `ClipboardPolicy` and payload size/path sanitization before enqueueing the control message.
pub trait ClipboardTarget {
    /// Returns the session's live clipboard policy.
    fn clipboard_policy(&self) -> ClipboardPolicy;
    /// Returns whether this target's display switch is currently pausing remote input.
    ///
    /// `Paste` must not queue the clipboard payload or synthesize its paste key while paused;
    /// manual push and automatic synchronization ignore this flag.
    fn is_display_switch_paused(&self) -> bool {
        false
    }
    /// Sanitizes and queues a clipboard payload for the host.
    fn send_clipboard(&self, payload: ClipboardPayload) -> Result<(), ClientError>;
}

/// Conversation that triggered a local clipboard dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardOrigin {
    /// Explicit operator "Push Local" action or operator hotkey.
    ManualPush,
    /// Remote-canvas paste (`Ctrl+V` / `Cmd+V`) that also synthesizes a `V` keystroke.
    Paste,
    /// Automatic local OS clipboard change synchronization.
    AutoSync,
}

/// Which connected targets a dispatch applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardDispatchScope {
    /// No target is eligible (for example while input focus ownership is unknown).
    None,
    /// Only the target at this index (active tab, non-broadcast mode).
    Active(usize),
    /// Every connected target (explicit broadcast mode or automatic synchronization).
    All,
}

/// Per-target outcome of a local clipboard dispatch.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClipboardDispatchResult {
    /// Indices of targets whose clipboard payload was accepted and queued, ascending.
    pub queued: Vec<usize>,
    /// Targets skipped because their policy forbids this transfer or, for `Paste`, because
    /// their display switch is currently pausing input.
    pub skipped: usize,
    /// Targets whose checked send failed (oversized payload, unsafe paths, disconnected session).
    pub failed: usize,
}

impl ClipboardDispatchResult {
    /// Returns the number of targets that actually accepted and queued the payload.
    pub fn queued_count(&self) -> usize {
        self.queued.len()
    }
}

/// Returns target indices that should receive the synthesized paste keystroke after `Paste`.
///
/// Only targets whose clipboard payload was queued qualify; skipped or failed targets must never
/// receive a synthesized `V` key press.
pub fn paste_key_targets(result: &ClipboardDispatchResult) -> &[usize] {
    &result.queued
}

/// Formats the operator notice for a manual local-clipboard push.
///
/// The reported count is the number of sessions that actually queued the payload, never the
/// number of connected sessions. Returns the message and whether it should be styled as an error.
pub fn format_push_notice(result: &ClipboardDispatchResult) -> (String, bool) {
    let queued = result.queued_count();
    if result.skipped == 0 && result.failed == 0 {
        return (format!("已推送本地剪贴板到 {queued} 台远端主机"), false);
    }
    if queued == 0 {
        return (
            format!(
                "未推送本地剪贴板：跳过 {} 台，失败 {} 台",
                result.skipped, result.failed
            ),
            true,
        );
    }
    (
        format!(
            "已推送本地剪贴板到 {queued} 台远端主机（跳过 {} 台，失败 {} 台）",
            result.skipped, result.failed
        ),
        result.failed > 0,
    )
}

/// Dispatches a local clipboard payload to the selected targets.
///
/// Every selected target is checked individually:
/// - `ManualPush` and `Paste` skip targets whose policy is `Disabled`;
/// - `Paste` also skips targets whose display switch is currently pausing input before any
///   payload is queued, keeping the text and synthesized paste key in sync;
/// - `AutoSync` is an independent background policy and additionally skips policies that do not
///   allow automatic client-to-host sync (`ExplicitPullFromHost` and `Disabled`);
/// - every remaining target goes through the checked `send_clipboard` interface, so oversized
///   payloads and disconnected sessions fail without enqueueing anything.
pub fn dispatch_local_clipboard<T: ClipboardTarget>(
    targets: &[T],
    scope: ClipboardDispatchScope,
    origin: ClipboardOrigin,
    payload: &ClipboardPayload,
) -> ClipboardDispatchResult {
    let selected: Vec<usize> = match scope {
        ClipboardDispatchScope::None => Vec::new(),
        ClipboardDispatchScope::Active(idx) => {
            if idx < targets.len() {
                vec![idx]
            } else {
                Vec::new()
            }
        }
        ClipboardDispatchScope::All => (0..targets.len()).collect(),
    };
    let mut result = ClipboardDispatchResult::default();
    for idx in selected {
        let target = &targets[idx];
        let allowed = match origin {
            ClipboardOrigin::AutoSync => matches!(
                target.clipboard_policy(),
                ClipboardPolicy::Bidirectional | ClipboardPolicy::ClientToHostOnly
            ),
            ClipboardOrigin::ManualPush => target.clipboard_policy() != ClipboardPolicy::Disabled,
            ClipboardOrigin::Paste => {
                target.clipboard_policy() != ClipboardPolicy::Disabled
                    && !target.is_display_switch_paused()
            }
        };
        if !allowed {
            result.skipped += 1;
            continue;
        }
        match target.send_clipboard(payload.clone()) {
            Ok(()) => result.queued.push(idx),
            Err(_) => result.failed += 1,
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use prismadesk_client_core::{MAX_CLIPBOARD_PAYLOAD_BYTES, sanitize_clipboard_payload};
    use prismadesk_proto::InputEvent;
    use std::cell::RefCell;

    struct FakeClipboardSession {
        policy: ClipboardPolicy,
        connected: bool,
        display_switch_paused: bool,
        queued: RefCell<Vec<ClipboardPayload>>,
        paste_keys: RefCell<Vec<InputEvent>>,
    }

    impl FakeClipboardSession {
        fn new(policy: ClipboardPolicy, connected: bool) -> Self {
            Self::with_pause(policy, connected, false)
        }

        fn with_pause(policy: ClipboardPolicy, connected: bool, paused: bool) -> Self {
            Self {
                policy,
                connected,
                display_switch_paused: paused,
                queued: RefCell::new(Vec::new()),
                paste_keys: RefCell::new(Vec::new()),
            }
        }
        fn queued_len(&self) -> usize {
            self.queued.borrow().len()
        }
    }

    impl ClipboardTarget for FakeClipboardSession {
        fn clipboard_policy(&self) -> ClipboardPolicy {
            self.policy
        }
        fn is_display_switch_paused(&self) -> bool {
            self.display_switch_paused
        }
        fn send_clipboard(&self, payload: ClipboardPayload) -> Result<(), ClientError> {
            if self.policy == ClipboardPolicy::Disabled {
                return Err(ClientError::Config(
                    "clipboard synchronization is disabled by ClipboardPolicy".into(),
                ));
            }
            let Some(clean) = sanitize_clipboard_payload(payload) else {
                return Err(ClientError::Config(
                    "clipboard payload exceeds the maximum size or contains unsafe paths".into(),
                ));
            };
            if !self.connected {
                return Err(ClientError::Disconnected);
            }
            self.queued.borrow_mut().push(clean);
            Ok(())
        }
    }

    fn make_targets() -> Vec<FakeClipboardSession> {
        vec![
            FakeClipboardSession::new(ClipboardPolicy::Bidirectional, true),
            FakeClipboardSession::new(ClipboardPolicy::Disabled, true),
            FakeClipboardSession::new(ClipboardPolicy::Bidirectional, false),
        ]
    }

    fn apply_paste_keys(targets: &[FakeClipboardSession], result: &ClipboardDispatchResult) {
        for &idx in paste_key_targets(result) {
            targets[idx].paste_keys.borrow_mut().extend([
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
            ]);
        }
    }

    fn total_queued(targets: &[FakeClipboardSession]) -> usize {
        targets.iter().map(FakeClipboardSession::queued_len).sum()
    }

    #[test]
    fn manual_push_and_paste_skip_off_and_disconnected_targets_and_report_only_queued() {
        let payload = ClipboardPayload::PlainText("broadcast clip".into());
        for _active_tab in 0..3 {
            let targets = make_targets();
            let push = dispatch_local_clipboard(
                &targets,
                ClipboardDispatchScope::All,
                ClipboardOrigin::ManualPush,
                &payload,
            );
            assert_eq!(push.queued, vec![0]);
            assert_eq!(push.skipped, 1);
            assert_eq!(push.failed, 1);
            assert_eq!(
                targets
                    .iter()
                    .map(FakeClipboardSession::queued_len)
                    .collect::<Vec<_>>(),
                vec![1, 0, 0],
                "Off target receives zero payload; disconnected target queues nothing"
            );
            let (notice, is_error) = format_push_notice(&push);
            assert_eq!(
                push.queued_count(),
                total_queued(&targets),
                "notice count must equal the number of actually queued payloads"
            );
            assert_eq!(
                notice,
                "已推送本地剪贴板到 1 台远端主机（跳过 1 台，失败 1 台）"
            );
            assert!(is_error);

            let paste = dispatch_local_clipboard(
                &targets,
                ClipboardDispatchScope::All,
                ClipboardOrigin::Paste,
                &payload,
            );
            apply_paste_keys(&targets, &paste);
            assert_eq!(paste.queued, vec![0]);
            assert_eq!(paste.skipped, 1);
            assert_eq!(paste.failed, 1);
            assert_eq!(targets[0].queued_len(), 2);
            assert_eq!(targets[0].paste_keys.borrow().len(), 2);
            assert!(
                targets[1].paste_keys.borrow().is_empty(),
                "Off target must never receive a synthesized paste keystroke"
            );
            assert!(targets[2].paste_keys.borrow().is_empty());
            assert_eq!(targets[1].queued_len(), 0);
        }
    }

    #[test]
    fn rotating_active_tab_without_broadcast_only_contacts_selected_target() {
        let payload = ClipboardPayload::PlainText("active clip".into());
        // Active tab 0: allowed target.
        let targets = make_targets();
        let push = dispatch_local_clipboard(
            &targets,
            ClipboardDispatchScope::Active(0),
            ClipboardOrigin::ManualPush,
            &payload,
        );
        assert_eq!(push.queued, vec![0]);
        assert_eq!((push.skipped, push.failed), (0, 0));
        assert_eq!(
            format_push_notice(&push).0,
            "已推送本地剪贴板到 1 台远端主机"
        );
        let paste = dispatch_local_clipboard(
            &targets,
            ClipboardDispatchScope::Active(0),
            ClipboardOrigin::Paste,
            &payload,
        );
        apply_paste_keys(&targets, &paste);
        assert_eq!(total_queued(&targets), 2);
        assert_eq!(targets[0].paste_keys.borrow().len(), 2);
        assert_eq!(targets[1].paste_keys.borrow().len(), 0);
        assert_eq!(targets[2].paste_keys.borrow().len(), 0);

        // Active tab 1: Off target.
        let targets = make_targets();
        let push = dispatch_local_clipboard(
            &targets,
            ClipboardDispatchScope::Active(1),
            ClipboardOrigin::ManualPush,
            &payload,
        );
        assert!(push.queued.is_empty());
        assert_eq!((push.skipped, push.failed), (1, 0));
        assert_eq!(
            format_push_notice(&push).0,
            "未推送本地剪贴板：跳过 1 台，失败 0 台"
        );
        let paste = dispatch_local_clipboard(
            &targets,
            ClipboardDispatchScope::Active(1),
            ClipboardOrigin::Paste,
            &payload,
        );
        apply_paste_keys(&targets, &paste);
        assert_eq!(total_queued(&targets), 0);
        for target in &targets {
            assert!(target.paste_keys.borrow().is_empty());
        }

        // Active tab 2: disconnected target.
        let targets = make_targets();
        let push = dispatch_local_clipboard(
            &targets,
            ClipboardDispatchScope::Active(2),
            ClipboardOrigin::ManualPush,
            &payload,
        );
        assert!(push.queued.is_empty());
        assert_eq!((push.skipped, push.failed), (0, 1));
        assert_eq!(
            format_push_notice(&push).0,
            "未推送本地剪贴板：跳过 0 台，失败 1 台"
        );
        let paste = dispatch_local_clipboard(
            &targets,
            ClipboardDispatchScope::Active(2),
            ClipboardOrigin::Paste,
            &payload,
        );
        apply_paste_keys(&targets, &paste);
        assert_eq!(total_queued(&targets), 0);
        for target in &targets {
            assert!(target.paste_keys.borrow().is_empty());
        }

        // Paused scope: no target is contacted.
        let targets = make_targets();
        let push = dispatch_local_clipboard(
            &targets,
            ClipboardDispatchScope::None,
            ClipboardOrigin::ManualPush,
            &payload,
        );
        assert_eq!(push, ClipboardDispatchResult::default());
        assert_eq!(total_queued(&targets), 0);
    }

    #[test]
    fn paste_skips_display_switch_paused_targets_before_sending_payload() {
        let payload = ClipboardPayload::PlainText("paste clip".into());

        // Broadcast paste: paused and Off targets are skipped before any payload is queued, so
        // they receive neither the text nor a synthesized paste key.
        let targets = vec![
            FakeClipboardSession::new(ClipboardPolicy::Bidirectional, true),
            FakeClipboardSession::with_pause(ClipboardPolicy::Bidirectional, true, true),
            FakeClipboardSession::new(ClipboardPolicy::Disabled, true),
            FakeClipboardSession::with_pause(ClipboardPolicy::ClientToHostOnly, true, true),
        ];
        let paste = dispatch_local_clipboard(
            &targets,
            ClipboardDispatchScope::All,
            ClipboardOrigin::Paste,
            &payload,
        );
        assert_eq!(paste.queued, vec![0]);
        assert_eq!(paste.skipped, 3);
        assert_eq!(paste.failed, 0);
        assert_eq!(paste_key_targets(&paste), &[0]);
        assert_eq!(total_queued(&targets), 1);
        assert_eq!(targets[0].queued_len(), 1);
        assert_eq!(targets[1].queued_len(), 0);
        assert_eq!(targets[3].queued_len(), 0);
        apply_paste_keys(&targets, &paste);
        assert_eq!(targets[0].paste_keys.borrow().len(), 2);
        assert!(targets[1].paste_keys.borrow().is_empty());
        assert!(targets[3].paste_keys.borrow().is_empty());

        // Single focused paste target paused by a pending display switch: nothing is queued.
        let targets = vec![
            FakeClipboardSession::new(ClipboardPolicy::Bidirectional, true),
            FakeClipboardSession::with_pause(ClipboardPolicy::Bidirectional, true, true),
        ];
        let active_paste = dispatch_local_clipboard(
            &targets,
            ClipboardDispatchScope::Active(1),
            ClipboardOrigin::Paste,
            &payload,
        );
        assert_eq!(
            active_paste,
            ClipboardDispatchResult {
                queued: Vec::new(),
                skipped: 1,
                failed: 0,
            }
        );
        assert_eq!(total_queued(&targets), 0);
        apply_paste_keys(&targets, &active_paste);
        assert!(targets[1].paste_keys.borrow().is_empty());

        // Manual push and automatic synchronization stay independent of the display-switch pause.
        let manual_targets = vec![
            FakeClipboardSession::new(ClipboardPolicy::Bidirectional, true),
            FakeClipboardSession::with_pause(ClipboardPolicy::Bidirectional, true, true),
        ];
        let manual = dispatch_local_clipboard(
            &manual_targets,
            ClipboardDispatchScope::All,
            ClipboardOrigin::ManualPush,
            &payload,
        );
        assert_eq!(manual.queued, vec![0, 1]);
        assert_eq!(manual.skipped, 0);
        assert_eq!(total_queued(&manual_targets), 2);

        let sync_targets = vec![
            FakeClipboardSession::new(ClipboardPolicy::Bidirectional, true),
            FakeClipboardSession::with_pause(ClipboardPolicy::Bidirectional, true, true),
        ];
        let sync = dispatch_local_clipboard(
            &sync_targets,
            ClipboardDispatchScope::All,
            ClipboardOrigin::AutoSync,
            &payload,
        );
        assert_eq!(sync.queued, vec![0, 1]);
        assert_eq!(sync.skipped, 0);
        assert_eq!(total_queued(&sync_targets), 2);
    }

    #[test]
    fn auto_sync_uses_checked_send_and_rejects_oversized_images() {
        let text = ClipboardPayload::PlainText("sync clip".into());
        for _active_tab in 0..3 {
            let targets = make_targets();
            let result = dispatch_local_clipboard(
                &targets,
                ClipboardDispatchScope::All,
                ClipboardOrigin::AutoSync,
                &text,
            );
            assert_eq!(result.queued, vec![0]);
            assert_eq!(result.skipped, 1);
            assert_eq!(result.failed, 1);
            assert_eq!(
                targets
                    .iter()
                    .map(FakeClipboardSession::queued_len)
                    .collect::<Vec<_>>(),
                vec![1, 0, 0]
            );
        }

        let oversized = ClipboardPayload::ImagePng(vec![0u8; MAX_CLIPBOARD_PAYLOAD_BYTES + 1]);
        for origin in [
            ClipboardOrigin::ManualPush,
            ClipboardOrigin::AutoSync,
            ClipboardOrigin::Paste,
        ] {
            let targets = make_targets();
            let result =
                dispatch_local_clipboard(&targets, ClipboardDispatchScope::All, origin, &oversized);
            assert!(
                result.queued.is_empty(),
                "{origin:?} must not queue an oversized image"
            );
            assert_eq!((result.skipped, result.failed), (1, 2));
            assert_eq!(total_queued(&targets), 0);
            apply_paste_keys(&targets, &result);
            for target in &targets {
                assert!(target.paste_keys.borrow().is_empty());
            }
            if origin != ClipboardOrigin::AutoSync {
                assert_eq!(
                    format_push_notice(&result).0,
                    "未推送本地剪贴板：跳过 1 台，失败 2 台"
                );
            }
        }
    }

    #[test]
    fn auto_sync_targets_push_capable_policies_only() {
        let targets = vec![
            FakeClipboardSession::new(ClipboardPolicy::Bidirectional, true),
            FakeClipboardSession::new(ClipboardPolicy::ClientToHostOnly, true),
            FakeClipboardSession::new(ClipboardPolicy::ExplicitPullFromHost, true),
            FakeClipboardSession::new(ClipboardPolicy::Disabled, true),
        ];
        let payload = ClipboardPayload::PlainText("sync".into());
        let result = dispatch_local_clipboard(
            &targets,
            ClipboardDispatchScope::All,
            ClipboardOrigin::AutoSync,
            &payload,
        );
        assert_eq!(result.queued, vec![0, 1]);
        assert_eq!(result.skipped, 2);
        assert_eq!((result.failed, result.queued_count()), (0, 2));
        assert_eq!(total_queued(&targets), 2);
    }

    #[test]
    fn format_push_notice_reflects_zero_queued_and_partial_failures() {
        assert_eq!(
            format_push_notice(&ClipboardDispatchResult {
                queued: vec![0],
                skipped: 0,
                failed: 0,
            }),
            ("已推送本地剪贴板到 1 台远端主机".to_string(), false)
        );
        assert_eq!(
            format_push_notice(&ClipboardDispatchResult {
                queued: vec![0, 1],
                skipped: 0,
                failed: 1,
            }),
            (
                "已推送本地剪贴板到 2 台远端主机（跳过 0 台，失败 1 台）".to_string(),
                true
            )
        );
        assert_eq!(
            format_push_notice(&ClipboardDispatchResult {
                queued: Vec::new(),
                skipped: 2,
                failed: 1,
            }),
            ("未推送本地剪贴板：跳过 2 台，失败 1 台".to_string(), true)
        );
    }
}
