//! Pure state machines for Mac clipboard synchronization, echo suppression, per-session remote
//! copy/pull tracking, and reliable `PasteText` coordination.
//!
//! All types use explicit `Instant` clocks and never log or display clipboard text.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use prismadesk_proto::{ClipboardFormatKind, ClipboardPolicy, InputEvent, PasteTextStatus};
use sha2::{Digest, Sha256};

use crate::input_target::{SessionId, WindowInstance};
use crate::local_clipboard::{LocalClipboardBackend, normalize_for_macos};

/// Lifetime of an explicit single-use pull permit (matching `client-core`).
pub const MANUAL_PULL_TTL: Duration = Duration::from_secs(15);
/// How long after `⌘C` / `⌘X` an incoming clipboard update shows "已复制到 Mac".
pub const REMOTE_COPY_WINDOW: Duration = Duration::from_secs(6);
/// Timeout waiting for `ControlMessage::PasteResult` before warning the operator.
pub const PASTE_RESULT_TIMEOUT: Duration = Duration::from_secs(5);

/// Hashes plain text for echo-loop comparison without keeping raw clipboard text around.
pub fn digest_text(text: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(text.as_bytes());
    h.finalize().into()
}

/// Optional contextual action button displayed on a window toast.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToastAction {
    /// Two-step legacy fallback: send plain text without injecting `Ctrl+V`.
    SendTextToHost { text: String },
    /// After returning to a session that had an unapplied remote update, pull it manually.
    PullRemoteClipboard { session: SessionId },
}

/// In-window toast feedback shown directly inside the window where the action originated.
#[derive(Debug, Clone)]
pub struct WindowToast {
    pub text: String,
    pub is_error: bool,
    pub expires_at: Instant,
    pub action_label: Option<String>,
    pub action: Option<ToastAction>,
}

impl WindowToast {
    pub fn info(text: impl Into<String>, now: Instant) -> Self {
        Self {
            text: text.into(),
            is_error: false,
            expires_at: now + Duration::from_millis(2600),
            action_label: None,
            action: None,
        }
    }

    pub fn error(text: impl Into<String>, now: Instant) -> Self {
        Self {
            text: text.into(),
            is_error: true,
            expires_at: now + Duration::from_secs(6),
            action_label: None,
            action: None,
        }
    }

    pub fn with_action(
        text: impl Into<String>,
        is_error: bool,
        label: impl Into<String>,
        action: ToastAction,
        now: Instant,
    ) -> Self {
        Self {
            text: text.into(),
            is_error,
            expires_at: now + Duration::from_secs(7),
            action_label: Some(label.into()),
            action: Some(action),
        }
    }
}

/// Tracks Mac OS pasteboard change numbers and suppresses echo loops without permanently muting
/// repeated user copies of identical text.
#[derive(Debug, Default)]
pub struct LocalClipboardSyncState {
    last_observed_seq: Option<i64>,
    last_remote_write: Option<(SessionId, Option<i64>, [u8; 32])>,
}

impl LocalClipboardSyncState {
    /// Updates baseline without uploading any pre-existing clipboard contents.
    pub fn rebase_baseline(&mut self, change_count: Option<i64>) {
        self.last_observed_seq = change_count;
    }

    /// Records a write performed on behalf of `source` so the next poll does not echo it back.
    pub fn record_remote_write(
        &mut self,
        source: SessionId,
        change_count: Option<i64>,
        text: &str,
    ) {
        self.last_observed_seq = change_count;
        self.last_remote_write = Some((source, change_count, digest_text(text)));
    }

    /// Returns new local plain text when auto-sync is enabled, actively captured, and the OS
    /// change counter genuinely advanced past both the baseline and any recorded remote write.
    pub fn poll_auto_sync(
        &mut self,
        auto_sync_enabled: bool,
        active_and_unpaused: bool,
        clipboard: &mut dyn LocalClipboardBackend,
    ) -> Option<String> {
        let current_seq = clipboard.change_count();
        if !auto_sync_enabled || !active_and_unpaused {
            // Do not queue edits while paused/inactive; keep baseline aligned so resume never
            // backfills old content.
            self.last_observed_seq = current_seq;
            return None;
        }
        if current_seq == self.last_observed_seq {
            return None;
        }
        self.last_observed_seq = current_seq;

        // Skip only the exact sequence produced by the remote write. A later user copy with a new
        // sequence number always passes through even when the text is identical.
        if let Some((_, Some(remote_seq), _)) = self.last_remote_write
            && current_seq == Some(remote_seq)
        {
            return None;
        }
        match clipboard.read_plain_text() {
            Ok(text) => {
                let digest = digest_text(&text);
                if matches!(self.last_remote_write, Some((_, None, d)) if d == digest) {
                    self.last_remote_write = None;
                    return None;
                }
                self.last_remote_write = None;
                Some(text)
            }
            Err(_) => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PendingManualPull {
    pub origin_window: WindowInstance,
    pub format: ClipboardFormatKind,
    pub expires_at: Instant,
}

#[derive(Debug, Clone)]
pub struct PendingRemoteCopy {
    pub origin_window: WindowInstance,
    pub local_change_count_at_copy: Option<i64>,
    pub expires_at: Instant,
}

/// Decision produced when an inbound plain-text clipboard payload arrives from a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboundClipboardDecision {
    WriteLocal {
        text: String,
        target_window: WindowInstance,
        notice: String,
    },
    Ignored {
        target_window: Option<WindowInstance>,
        notice: Option<String>,
        is_error: bool,
        offer_manual_pull: bool,
    },
}

/// Per-session tracker for manual pull requests and `⌘C` / `⌘X` copy confirmations.
#[derive(Debug, Default)]
pub struct SessionClipboardTracker {
    pub pending_pull: Option<PendingManualPull>,
    pub pending_copy: Option<PendingRemoteCopy>,
    pub pending_unapplied_remote_text: bool,
    pub last_chars: Option<usize>,
}

impl SessionClipboardTracker {
    pub fn arm_manual_pull(
        &mut self,
        origin_window: WindowInstance,
        format: ClipboardFormatKind,
        now: Instant,
    ) {
        self.pending_pull = Some(PendingManualPull {
            origin_window,
            format,
            expires_at: now + MANUAL_PULL_TTL,
        });
    }

    pub fn revoke_manual_pull(&mut self) {
        self.pending_pull = None;
    }

    pub fn note_remote_copy_triggered(
        &mut self,
        origin_window: WindowInstance,
        local_change_count: Option<i64>,
        now: Instant,
    ) {
        self.pending_copy = Some(PendingRemoteCopy {
            origin_window,
            local_change_count_at_copy: local_change_count,
            expires_at: now + REMOTE_COPY_WINDOW,
        });
    }

    pub fn on_policy_changed(&mut self, policy: ClipboardPolicy) {
        if matches!(
            policy,
            ClipboardPolicy::Disabled | ClipboardPolicy::ClientToHostOnly
        ) {
            self.pending_pull = None;
            self.pending_copy = None;
            self.pending_unapplied_remote_text = false;
        } else if policy == ClipboardPolicy::Bidirectional {
            // Keep pending copy if user just pressed Cmd+C, revoke explicit pull permit.
            self.pending_pull = None;
        }
    }

    /// Expires stale pull permits or copy expectations and returns an optional timeout notice.
    pub fn poll_timeouts(&mut self, now: Instant) -> Option<(WindowInstance, String)> {
        if let Some(pull) = &self.pending_pull
            && now > pull.expires_at
        {
            let win = pull.origin_window;
            self.pending_pull = None;
            return Some((win, "取回远端剪贴板超时，请重试".to_owned()));
        }
        if let Some(copy) = &self.pending_copy
            && now > copy.expires_at
        {
            self.pending_copy = None;
        }
        None
    }

    /// Decides whether an inbound plain-text clipboard payload may overwrite the local Mac
    /// clipboard.
    pub fn handle_inbound_text(
        &mut self,
        label: &str,
        policy: ClipboardPolicy,
        is_foreground_target: bool,
        current_local_change_count: Option<i64>,
        text: String,
        now: Instant,
    ) -> InboundClipboardDecision {
        self.last_chars = Some(text.chars().count());
        let normalized = normalize_for_macos(&text);
        match policy {
            ClipboardPolicy::Disabled | ClipboardPolicy::ClientToHostOnly => {
                self.pending_pull = None;
                self.pending_copy = None;
                InboundClipboardDecision::Ignored {
                    target_window: None,
                    notice: None,
                    is_error: false,
                    offer_manual_pull: false,
                }
            }
            ClipboardPolicy::ExplicitPullFromHost => {
                let Some(pull) = self.pending_pull.take() else {
                    return InboundClipboardDecision::Ignored {
                        target_window: None,
                        notice: None,
                        is_error: false,
                        offer_manual_pull: false,
                    };
                };
                if now > pull.expires_at {
                    return InboundClipboardDecision::Ignored {
                        target_window: Some(pull.origin_window),
                        notice: Some("取回请求已过期，未写入本机剪贴板".to_owned()),
                        is_error: true,
                        offer_manual_pull: false,
                    };
                }
                if pull.format != ClipboardFormatKind::PlainText {
                    return InboundClipboardDecision::Ignored {
                        target_window: Some(pull.origin_window),
                        notice: Some("返回格式与请求不符，已忽略".to_owned()),
                        is_error: true,
                        offer_manual_pull: false,
                    };
                }
                if !is_foreground_target {
                    self.pending_unapplied_remote_text = true;
                    return InboundClipboardDecision::Ignored {
                        target_window: Some(pull.origin_window),
                        notice: Some("已切换窗口，未覆盖本机剪贴板".to_owned()),
                        is_error: false,
                        offer_manual_pull: true,
                    };
                }
                self.pending_unapplied_remote_text = false;
                InboundClipboardDecision::WriteLocal {
                    text: normalized,
                    target_window: pull.origin_window,
                    notice: format!("已从 {label} 取回纯文本到 Mac"),
                }
            }
            ClipboardPolicy::Bidirectional => {
                let copy_window = self.pending_copy.take().and_then(|c| {
                    (now <= c.expires_at).then_some((c.origin_window, c.local_change_count_at_copy))
                });
                if !is_foreground_target {
                    // Never let a background device overwrite Mac clipboard after Cmd+Tab.
                    self.pending_unapplied_remote_text = true;
                    return InboundClipboardDecision::Ignored {
                        target_window: None,
                        notice: None,
                        is_error: false,
                        offer_manual_pull: true,
                    };
                }
                if let Some((win, seq_at_copy)) = copy_window {
                    if seq_at_copy.is_some()
                        && current_local_change_count.is_some()
                        && current_local_change_count != seq_at_copy
                    {
                        self.pending_unapplied_remote_text = true;
                        return InboundClipboardDecision::Ignored {
                            target_window: Some(win),
                            notice: Some(
                                "本机已有更新剪贴板内容，未覆盖；需要时可手动取回".to_owned(),
                            ),
                            is_error: false,
                            offer_manual_pull: true,
                        };
                    }
                    self.pending_unapplied_remote_text = false;
                    return InboundClipboardDecision::WriteLocal {
                        text: normalized,
                        target_window: win,
                        notice: "已复制到 Mac".to_owned(),
                    };
                }
                let pull_win = self
                    .pending_pull
                    .take()
                    .map(|p| p.origin_window)
                    .unwrap_or(WindowInstance::Main);
                self.pending_unapplied_remote_text = false;
                InboundClipboardDecision::WriteLocal {
                    text: normalized,
                    target_window: pull_win,
                    notice: "已复制到 Mac".to_owned(),
                }
            }
        }
    }
}

/// Reason a session was excluded from a paste gesture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasteTargetSkip {
    PolicyDisabled,
    LegacyHostTwoStep,
    NotReady,
    Disconnected,
}

/// Per-session state owned by [`ReliablePasteCoordinator`].
#[derive(Debug, Default)]
struct SessionPasteQueue {
    in_flight: Option<InFlightPaste>,
    pending: VecDeque<DeferredAction>,
}

#[derive(Debug, Clone)]
struct InFlightPaste {
    request_id: u64,
    origin_window: WindowInstance,
    timeout_at: Instant,
}

#[derive(Debug, Clone)]
enum DeferredAction {
    Paste {
        text: String,
        origin_window: WindowInstance,
    },
    Input(Vec<InputEvent>),
}

/// Coordinates at-most-one in-flight `PasteText` per session and keeps subsequent pastes and
/// discrete inputs strictly ordered (`Paste(A) -> Paste(B) -> Input(C)`).
#[derive(Debug, Default)]
pub struct ReliablePasteCoordinator {
    next_request_id: u64,
    queues: BTreeMap<SessionId, SessionPasteQueue>,
}

/// Immediate outbound work returned by coordinator operations.
#[derive(Debug, Clone, PartialEq)]
pub enum PasteDispatchCmd {
    SendPaste {
        session: SessionId,
        request_id: u64,
        text: String,
        origin_window: WindowInstance,
    },
    SendInput {
        session: SessionId,
        events: Vec<InputEvent>,
    },
}

/// User-facing status produced when a `PasteResult` or timeout arrives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasteFeedback {
    pub session: SessionId,
    pub window: WindowInstance,
    pub message: String,
    pub is_error: bool,
}

impl ReliablePasteCoordinator {
    pub fn new() -> Self {
        Self {
            next_request_id: 1,
            queues: BTreeMap::new(),
        }
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_request_id.max(1);
        self.next_request_id = id.wrapping_add(1).max(1);
        id
    }

    /// Returns whether `session` currently has an unacknowledged `PasteText` request.
    pub fn has_in_flight(&self, session: SessionId) -> bool {
        self.queues
            .get(&session)
            .is_some_and(|q| q.in_flight.is_some())
    }

    /// Enqueues one `PasteText` snapshot for `session`. Sends immediately when idle.
    pub fn submit_paste(
        &mut self,
        session: SessionId,
        text: String,
        origin_window: WindowInstance,
        now: Instant,
    ) -> Option<PasteDispatchCmd> {
        if self
            .queues
            .get(&session)
            .is_some_and(|q| q.in_flight.is_some() || !q.pending.is_empty())
        {
            self.queues
                .entry(session)
                .or_default()
                .pending
                .push_back(DeferredAction::Paste {
                    text,
                    origin_window,
                });
            return None;
        }
        let request_id = self.alloc_id();
        self.queues.entry(session).or_default().in_flight = Some(InFlightPaste {
            request_id,
            origin_window,
            timeout_at: now + PASTE_RESULT_TIMEOUT,
        });
        Some(PasteDispatchCmd::SendPaste {
            session,
            request_id,
            text,
            origin_window,
        })
    }

    /// Defers ordinary non-release input behind an in-flight `PasteText` so typing `C` right after
    /// pasting `A` and `B` arrives in strict `A -> B -> C` order. Returns `Some(events)` when no
    /// paste is pending and the caller may send immediately.
    pub fn gate_or_queue_input(
        &mut self,
        session: SessionId,
        events: Vec<InputEvent>,
    ) -> Option<Vec<InputEvent>> {
        if events.is_empty() {
            return None;
        }
        let queue = self.queues.entry(session).or_default();
        if queue.in_flight.is_some() || !queue.pending.is_empty() {
            queue.pending.push_back(DeferredAction::Input(events));
            None
        } else {
            Some(events)
        }
    }

    /// Cancels unsent queued requests for `session` without ever retrying an already-sent request.
    pub fn cancel_unsent(&mut self, session: SessionId) {
        if let Some(queue) = self.queues.get_mut(&session) {
            queue.pending.clear();
        }
    }

    /// Drops all state for a disconnected or closed session.
    pub fn remove_session(&mut self, session: SessionId) {
        self.queues.remove(&session);
    }

    fn drain_ready(&mut self, session: SessionId, now: Instant) -> Vec<PasteDispatchCmd> {
        let mut out = Vec::new();
        loop {
            let next = {
                let Some(queue) = self.queues.get_mut(&session) else {
                    break;
                };
                if queue.in_flight.is_some() {
                    break;
                }
                queue.pending.pop_front()
            };
            match next {
                None => break,
                Some(DeferredAction::Input(events)) => {
                    out.push(PasteDispatchCmd::SendInput { session, events });
                }
                Some(DeferredAction::Paste {
                    text,
                    origin_window,
                }) => {
                    let request_id = self.alloc_id();
                    if let Some(queue) = self.queues.get_mut(&session) {
                        queue.in_flight = Some(InFlightPaste {
                            request_id,
                            origin_window,
                            timeout_at: now + PASTE_RESULT_TIMEOUT,
                        });
                    }
                    out.push(PasteDispatchCmd::SendPaste {
                        session,
                        request_id,
                        text,
                        origin_window,
                    });
                    break;
                }
            }
        }
        out
    }

    /// Handles a `PasteCompleted` receipt; ignores mismatched or stale session/request IDs.
    pub fn on_result(
        &mut self,
        session: SessionId,
        request_id: u64,
        status: PasteTextStatus,
        now: Instant,
    ) -> (Option<PasteFeedback>, Vec<PasteDispatchCmd>) {
        let matches = self
            .queues
            .get(&session)
            .and_then(|q| q.in_flight.as_ref())
            .is_some_and(|inf| inf.request_id == request_id);
        if !matches {
            return (None, Vec::new());
        }
        let inf = self
            .queues
            .get_mut(&session)
            .and_then(|q| q.in_flight.take())
            .expect("matched in-flight paste");
        let (message, is_error) = format_paste_status(status);
        let feedback = Some(PasteFeedback {
            session,
            window: inf.origin_window,
            message,
            is_error,
        });
        let next = self.drain_ready(session, now);
        (feedback, next)
    }

    /// Cancels timed-out in-flight requests and warns without claiming rollback or retrying.
    pub fn poll_timeouts(&mut self, now: Instant) -> Vec<PasteFeedback> {
        let timed_out: Vec<SessionId> = self
            .queues
            .iter()
            .filter_map(|(&sid, q)| {
                q.in_flight
                    .as_ref()
                    .is_some_and(|inf| now >= inf.timeout_at)
                    .then_some(sid)
            })
            .collect();
        let mut out = Vec::new();
        for sid in timed_out {
            if let Some(q) = self.queues.get_mut(&sid)
                && let Some(inf) = q.in_flight.take()
            {
                q.pending.clear();
                out.push(PasteFeedback {
                    session: sid,
                    window: inf.origin_window,
                    message: "未收到确认，请先检查远端（未自动重试）".to_owned(),
                    is_error: true,
                });
            }
        }
        out
    }

    /// Marks send failure right after `submit_paste` failed locally so the queue never hangs.
    pub fn mark_send_failed(&mut self, session: SessionId, request_id: u64) {
        if let Some(q) = self.queues.get_mut(&session)
            && q.in_flight
                .as_ref()
                .is_some_and(|inf| inf.request_id == request_id)
        {
            q.in_flight = None;
            q.pending.clear();
        }
    }
}

/// Maps `PasteTextStatus` to concise Chinese feedback distinguishing each execution phase.
pub fn format_paste_status(status: PasteTextStatus) -> (String, bool) {
    match status {
        PasteTextStatus::Injected => ("已写入远端并发送粘贴键".to_owned(), false),
        PasteTextStatus::WriteFailed => ("远端写入剪贴板失败，未执行粘贴".to_owned(), true),
        PasteTextStatus::WriteUnknown => ("远端写入结果未知，未执行粘贴".to_owned(), true),
        PasteTextStatus::TargetChanged => ("写入后目标变化，未执行粘贴".to_owned(), true),
        PasteTextStatus::InjectFailed => (
            "已写入远端，但发送粘贴键失败（已清理按键）".to_owned(),
            true,
        ),
        PasteTextStatus::Rejected => ("远端拒绝了粘贴请求".to_owned(), true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_clipboard::InMemoryClipboard;

    #[test]
    fn c1_c2_c3_c5_clipboard_sync_and_echo_suppression_behave_accurately() {
        let mut sync = LocalClipboardSyncState::default();
        let mut clip = InMemoryClipboard::with_text("OLD");
        let s1 = SessionId(1);

        // Entering session only rebases baseline, never uploads history.
        sync.rebase_baseline(clip.change_count());
        assert_eq!(sync.poll_auto_sync(true, true, &mut clip), None);

        // Remote write sets baseline and suppresses echo.
        let new_seq = clip.write_plain_text("FROM_HOST").unwrap();
        sync.record_remote_write(s1, new_seq, "FROM_HOST");
        assert_eq!(sync.poll_auto_sync(true, true, &mut clip), None);

        // Re-copying identical text locally produces a new changeCount and IS synced.
        clip.set_text("FROM_HOST");
        assert_eq!(
            sync.poll_auto_sync(true, true, &mut clip),
            Some("FROM_HOST".to_owned())
        );

        // Pausing does not accumulate changes; resuming does not backfill.
        clip.set_text("WHILE_PAUSED");
        assert_eq!(sync.poll_auto_sync(true, false, &mut clip), None);
        assert_eq!(sync.poll_auto_sync(true, true, &mut clip), None);
    }

    #[test]
    fn c2_c3_inbound_copy_pull_guards_background_and_newer_local_edits() {
        let t0 = Instant::now();
        let mut tracker = SessionClipboardTracker::default();

        // Explicit pull: single use, expires cleanly.
        tracker.arm_manual_pull(WindowInstance::Main, ClipboardFormatKind::PlainText, t0);
        let res = tracker.handle_inbound_text(
            "Win11",
            ClipboardPolicy::ExplicitPullFromHost,
            true,
            Some(1),
            "hello".into(),
            t0 + Duration::from_secs(1),
        );
        assert!(matches!(res, InboundClipboardDecision::WriteLocal { .. }));
        // Second unsolicited reply is dropped.
        let dup = tracker.handle_inbound_text(
            "Win11",
            ClipboardPolicy::ExplicitPullFromHost,
            true,
            Some(2),
            "extra".into(),
            t0 + Duration::from_secs(2),
        );
        assert!(matches!(dup, InboundClipboardDecision::Ignored { .. }));

        // Bidirectional copy when local Mac clipboard changed in the meantime must not overwrite.
        tracker.note_remote_copy_triggered(WindowInstance::Main, Some(5), t0);
        let guarded = tracker.handle_inbound_text(
            "Win11",
            ClipboardPolicy::Bidirectional,
            true,
            Some(6),
            "remote".into(),
            t0 + Duration::from_millis(500),
        );
        assert!(matches!(
            guarded,
            InboundClipboardDecision::Ignored {
                offer_manual_pull: true,
                ..
            }
        ));

        // Background device never overwrites Mac clipboard after Cmd+Tab.
        let bg = tracker.handle_inbound_text(
            "Win11",
            ClipboardPolicy::Bidirectional,
            false,
            Some(6),
            "bg".into(),
            t0 + Duration::from_secs(1),
        );
        assert!(matches!(
            bg,
            InboundClipboardDecision::Ignored {
                offer_manual_pull: true,
                ..
            }
        ));
    }

    #[test]
    fn p3_p4_reliable_paste_coordinator_orders_a_b_c_and_handles_timeout_without_retry() {
        let mut coord = ReliablePasteCoordinator::new();
        let s1 = SessionId(1);
        let t0 = Instant::now();

        let first = coord
            .submit_paste(s1, "A".into(), WindowInstance::Main, t0)
            .expect("send A immediately");
        let req_a = match first {
            PasteDispatchCmd::SendPaste { request_id, .. } => request_id,
            _ => panic!("expected SendPaste"),
        };
        assert!(
            coord
                .submit_paste(s1, "B".into(), WindowInstance::Main, t0)
                .is_none()
        );
        let input_c = vec![InputEvent::UnicodeText { text: "C".into() }];
        assert!(coord.gate_or_queue_input(s1, input_c.clone()).is_none());

        // Mismatched receipt is ignored.
        let (fb_bad, next_bad) = coord.on_result(s1, 9999, PasteTextStatus::Injected, t0);
        assert!(fb_bad.is_none() && next_bad.is_empty());

        // Completing A dispatches B.
        let (fb_a, next_b) = coord.on_result(s1, req_a, PasteTextStatus::Injected, t0);
        assert!(fb_a.is_some());
        let req_b = match next_b.as_slice() {
            [
                PasteDispatchCmd::SendPaste {
                    request_id, text, ..
                },
            ] => {
                assert_eq!(text, "B");
                *request_id
            }
            other => panic!("expected B, got {other:?}"),
        };

        // Completing B releases C.
        let (_, next_c) = coord.on_result(s1, req_b, PasteTextStatus::Injected, t0);
        assert_eq!(
            next_c,
            vec![PasteDispatchCmd::SendInput {
                session: s1,
                events: input_c
            }]
        );

        // Timeout reports unknown without retrying.
        let _ = coord
            .submit_paste(s1, "D".into(), WindowInstance::Main, t0)
            .expect("send D");
        let _ = coord.submit_paste(s1, "E".into(), WindowInstance::Main, t0);
        let timeouts = coord.poll_timeouts(t0 + PASTE_RESULT_TIMEOUT + Duration::from_secs(1));
        assert_eq!(timeouts.len(), 1);
        assert!(timeouts[0].message.contains("未收到确认"));
        assert!(!coord.has_in_flight(s1));
    }
}
