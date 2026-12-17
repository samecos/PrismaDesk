//! Connection-phase and bounded retry policy for desktop viewer recovery.
//!
//! Callers inject monotonic timestamps so network loss and cancellation are deterministic.

use std::time::{Duration, Instant};

pub const FIRST_FRAME_GUIDANCE_AFTER: Duration = Duration::from_secs(5);
pub const MAX_AUTO_RETRIES: u8 = 2;
/// How long a session must stay in `Displaying` after its first valid frame before the
/// automatic-retry budget is reset. Re-authenticating without a stable frame keeps the budget.
pub const RETRY_BUDGET_RESET_AFTER: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionPhase {
    Handshaking,
    Authenticating,
    AwaitingFirstFrame,
    Displaying,
    Disconnected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureClass {
    RecoverableNetwork,
    Authentication,
    Identity,
    HostFailure,
    Decoder,
    Capture,
    UserExit,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryAction {
    None,
    ShowFirstFrameGuidance,
    Retry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstFrameStage {
    NetworkOrCapture,
    Decode,
    Upload,
}

#[derive(Debug, Clone)]
pub struct RecoveryState {
    phase: ConnectionPhase,
    last_live_phase: ConnectionPhase,
    route: String,
    phase_since: Instant,
    reason: Option<String>,
    failure: Option<FailureClass>,
    retries: u8,
    retry_at: Option<Instant>,
    guidance_visible: bool,
}

impl RecoveryState {
    pub fn new(route: String, now: Instant) -> Self {
        Self {
            phase: ConnectionPhase::Handshaking,
            last_live_phase: ConnectionPhase::Handshaking,
            route,
            phase_since: now,
            reason: None,
            failure: None,
            retries: 0,
            retry_at: None,
            guidance_visible: false,
        }
    }

    pub fn authenticating(&mut self, now: Instant) {
        self.phase = ConnectionPhase::Authenticating;
        self.last_live_phase = ConnectionPhase::Authenticating;
        self.phase_since = now;
    }

    pub fn authenticated(&mut self, now: Instant) {
        self.phase = ConnectionPhase::AwaitingFirstFrame;
        self.last_live_phase = ConnectionPhase::AwaitingFirstFrame;
        self.phase_since = now;
        self.reason = None;
        self.failure = None;
        self.retry_at = None;
        self.guidance_visible = false;
    }

    /// Records the first valid displayed frame. The automatic-retry budget is intentionally
    /// kept until the display has stayed stable for [`RETRY_BUDGET_RESET_AFTER`] (see `tick`).
    ///
    /// Repeated submissions while already `Displaying` are idempotent so they cannot keep
    /// pushing back the stable-display timestamp used to reset the retry budget.
    pub fn first_frame(&mut self, now: Instant) {
        if self.phase == ConnectionPhase::Displaying {
            return;
        }
        self.phase = ConnectionPhase::Displaying;
        self.last_live_phase = ConnectionPhase::Displaying;
        self.phase_since = now;
        self.reason = None;
        self.failure = None;
        self.retry_at = None;
        self.guidance_visible = false;
    }

    pub fn fail(&mut self, class: FailureClass, reason: String, now: Instant) {
        self.phase = ConnectionPhase::Disconnected;
        self.phase_since = now;
        self.failure = Some(class);
        self.reason = Some(reason);
        self.guidance_visible = false;
        self.retry_at =
            if class == FailureClass::RecoverableNetwork && self.retries < MAX_AUTO_RETRIES {
                let delay = Duration::from_secs(1_u64 << self.retries);
                self.retries += 1;
                Some(now + delay)
            } else {
                None
            };
    }

    pub fn tick(&mut self, now: Instant) -> RecoveryAction {
        if self.phase == ConnectionPhase::Displaying
            && self.retries > 0
            && now.saturating_duration_since(self.phase_since) >= RETRY_BUDGET_RESET_AFTER
        {
            self.retries = 0;
        }
        if self.phase == ConnectionPhase::AwaitingFirstFrame
            && !self.guidance_visible
            && now.saturating_duration_since(self.phase_since) >= FIRST_FRAME_GUIDANCE_AFTER
        {
            self.guidance_visible = true;
            return RecoveryAction::ShowFirstFrameGuidance;
        }
        if self.phase == ConnectionPhase::Disconnected
            && self.retry_at.is_some_and(|deadline| now >= deadline)
        {
            self.phase = ConnectionPhase::Handshaking;
            self.last_live_phase = ConnectionPhase::Handshaking;
            self.phase_since = now;
            self.retry_at = None;
            self.reason = None;
            self.failure = None;
            return RecoveryAction::Retry;
        }
        RecoveryAction::None
    }

    pub fn cancel(&mut self) {
        self.retry_at = None;
    }

    /// Starts an operator-requested retry. The automatic-retry budget is preserved so a manual
    /// retry cannot be used to escape the bounded retry loop before a stable frame is shown.
    pub fn manual_retry(&mut self, now: Instant) {
        self.phase = ConnectionPhase::Handshaking;
        self.last_live_phase = ConnectionPhase::Handshaking;
        self.phase_since = now;
        self.reason = None;
        self.failure = None;
        self.retry_at = None;
        self.guidance_visible = false;
    }

    pub fn phase(&self) -> ConnectionPhase {
        self.phase
    }
    pub fn last_live_phase(&self) -> ConnectionPhase {
        self.last_live_phase
    }
    pub fn route(&self) -> &str {
        &self.route
    }
    pub fn reason(&self) -> Option<&str> {
        self.reason.as_deref()
    }
    pub fn failure(&self) -> Option<FailureClass> {
        self.failure
    }
    pub fn retries(&self) -> u8 {
        self.retries
    }
    pub fn retry_at(&self) -> Option<Instant> {
        self.retry_at
    }
    pub fn guidance_visible(&self) -> bool {
        self.guidance_visible
    }
}

pub fn classify_failure(detail: &str) -> FailureClass {
    let lower = detail.to_lowercase();
    let trimmed = lower.trim_start();
    let generic_host_termination = trimmed.starts_with("host terminated the session")
        || lower.contains("（host terminated the session");
    // Explicit host-fault markers take precedence over incidental words such as the DXGI error
    // `no DXGI output identity could be resolved`, which must never be classified as an auth or
    // identity rejection. A generic Host terminated prefix does not: identity and authentication
    // text carried by that prefix must retain their real classes.
    if lower.contains("host capture/encode failed")
        || lower.contains("dxgi")
        || lower.contains("宿主采集或编码失败")
    {
        FailureClass::HostFailure
    } else if lower.contains("identity")
        || lower.contains("public key")
        || lower.contains("fingerprint")
        || lower.contains("身份")
        || lower.contains("公钥")
    {
        FailureClass::Identity
    } else if lower.contains("auth") || lower.contains("password") || lower.contains("密码") {
        FailureClass::Authentication
    } else if generic_host_termination {
        FailureClass::HostFailure
    } else if lower.contains("decode") || lower.contains("解码") {
        FailureClass::Decoder
    } else if lower.contains("capture") || lower.contains("采集") {
        FailureClass::Capture
    } else if lower.contains("user exit") || lower.contains("主动退出") {
        FailureClass::UserExit
    } else if lower.contains("offline")
        || lower.contains("timeout")
        || lower.contains("timed out")
        || lower.contains("connection lost")
        || lower.contains("no inbound")
        || lower.contains("network")
        || lower.contains("transport")
        || lower.contains("没有响应")
    {
        FailureClass::RecoverableNetwork
    } else {
        FailureClass::Other
    }
}

pub fn first_frame_stage(received: u64, decoded: u64, uploaded: u64) -> FirstFrameStage {
    if received == 0 {
        FirstFrameStage::NetworkOrCapture
    } else if decoded == 0 {
        FirstFrameStage::Decode
    } else {
        let _ = uploaded;
        FirstFrameStage::Upload
    }
}

/// Returns a non-secret action appropriate to the retained failure class.
pub fn failure_advice(class: Option<FailureClass>) -> &'static str {
    match class {
        Some(FailureClass::Authentication) => {
            "认证未通过：核对访问密码后手动重连，不会自动重复尝试。"
        }
        Some(FailureClass::Identity) => "主机身份异常：核对设备与钉扎公钥；确认前不要重连。",
        Some(FailureClass::HostFailure) => {
            "宿主采集或编码失败：检查宿主显卡驱动、编码器和显示器状态；不会自动重试，排除后可手动重连。"
        }
        Some(FailureClass::Decoder) => "解码失败：查看逐轨解码指标并重置异常屏解码器。",
        Some(FailureClass::Capture) => "采集失败：检查宿主屏幕采集权限和显示器状态。",
        Some(FailureClass::RecoverableNetwork) => {
            "网络中断：恢复网络后可等待限次退避或立即手动重连。"
        }
        Some(FailureClass::UserExit) => "会话已主动退出，不会自动重连。",
        Some(FailureClass::Other) | None => "会话已结束：保留上次路由，可手动重连。",
    }
}

/// Returns guidance for the furthest stage reached before the first visible frame.
pub fn first_frame_advice(stage: FirstFrameStage) -> &'static str {
    match stage {
        FirstFrameStage::NetworkOrCapture => {
            "已认证但 5 秒未收到首帧：检查网络链路、宿主采集权限和关键帧请求。"
        }
        FirstFrameStage::Decode => "已收到码流但没有解码帧：检查编解码能力与解码器错误。",
        FirstFrameStage::Upload => "已有解码帧但未完成纹理上传：检查渲染后端与窗口状态。",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn displaying(now: Instant) -> RecoveryState {
        let mut state = RecoveryState::new("test route".into(), now);
        state.authenticated(now);
        state.first_frame(now);
        state
    }

    #[test]
    fn handshake_auth_first_frame_and_display_are_distinct() {
        let now = Instant::now();
        let mut state = RecoveryState::new("test route".into(), now);
        assert_eq!(state.phase(), ConnectionPhase::Handshaking);
        state.authenticating(now);
        assert_eq!(state.phase(), ConnectionPhase::Authenticating);
        state.authenticated(now);
        assert_eq!(state.phase(), ConnectionPhase::AwaitingFirstFrame);
        state.first_frame(now);
        assert_eq!(state.phase(), ConnectionPhase::Displaying);
        state.fail(FailureClass::RecoverableNetwork, "offline".into(), now);
        assert_eq!(state.phase(), ConnectionPhase::Disconnected);
        assert_eq!(state.last_live_phase(), ConnectionPhase::Displaying);
    }

    #[test]
    fn authenticated_without_first_frame_emits_guidance_once_after_five_seconds() {
        let now = Instant::now();
        let mut state = RecoveryState::new("test route".into(), now);
        state.authenticated(now);
        assert_eq!(
            state.tick(now + Duration::from_secs(4)),
            RecoveryAction::None
        );
        assert_eq!(state.phase(), ConnectionPhase::AwaitingFirstFrame);
        assert_eq!(
            state.tick(now + FIRST_FRAME_GUIDANCE_AFTER),
            RecoveryAction::ShowFirstFrameGuidance
        );
        assert!(state.guidance_visible());
        assert_eq!(
            state.tick(now + Duration::from_secs(6)),
            RecoveryAction::None
        );
        state.first_frame(now + Duration::from_secs(7));
        assert_eq!(state.phase(), ConnectionPhase::Displaying);
        assert!(!state.guidance_visible());
    }

    #[test]
    fn recoverable_network_failure_backs_off_twice_then_requires_manual_retry() {
        let now = Instant::now();
        let mut state = displaying(now);
        state.fail(FailureClass::RecoverableNetwork, "10s silent".into(), now);
        assert_eq!(state.retry_at(), Some(now + Duration::from_secs(1)));
        assert_eq!(
            state.tick(now + Duration::from_millis(999)),
            RecoveryAction::None
        );
        assert_eq!(
            state.tick(now + Duration::from_secs(1)),
            RecoveryAction::Retry
        );
        state.fail(
            FailureClass::RecoverableNetwork,
            "still offline".into(),
            now + Duration::from_secs(1),
        );
        assert_eq!(state.retry_at(), Some(now + Duration::from_secs(3)));
        assert_eq!(
            state.tick(now + Duration::from_secs(3)),
            RecoveryAction::Retry
        );
        state.fail(
            FailureClass::RecoverableNetwork,
            "offline again".into(),
            now + Duration::from_secs(3),
        );
        assert_eq!(state.retries(), MAX_AUTO_RETRIES);
        assert_eq!(state.retry_at(), None);
        assert_eq!(
            state.tick(now + Duration::from_secs(60)),
            RecoveryAction::None
        );
        state.manual_retry(now + Duration::from_secs(61));
        assert_eq!(state.phase(), ConnectionPhase::Handshaking);
        assert_eq!(state.reason(), None);
        assert_eq!(
            state.retries(),
            MAX_AUTO_RETRIES,
            "manual retry must keep the automatic-retry budget until a stable frame is shown"
        );
    }

    #[test]
    fn auth_identity_and_user_exit_never_retry_automatically() {
        let now = Instant::now();
        for class in [
            FailureClass::Authentication,
            FailureClass::Identity,
            FailureClass::UserExit,
        ] {
            let mut state = displaying(now);
            state.fail(class, "terminal".into(), now);
            assert_eq!(state.retry_at(), None);
            assert_eq!(
                state.tick(now + Duration::from_secs(60)),
                RecoveryAction::None
            );
        }
    }

    #[test]
    fn cancellation_stops_backoff_without_removing_manual_recovery() {
        let now = Instant::now();
        let mut state = displaying(now);
        state.fail(FailureClass::RecoverableNetwork, "offline".into(), now);
        state.cancel();
        assert_eq!(
            state.tick(now + Duration::from_secs(10)),
            RecoveryAction::None
        );
        assert_eq!(state.phase(), ConnectionPhase::Disconnected);
        assert!(state.reason().is_some());
        state.manual_retry(now + Duration::from_secs(11));
        assert_eq!(state.phase(), ConnectionPhase::Handshaking);
    }

    #[test]
    fn existing_error_text_is_classified_without_protocol_changes() {
        assert_eq!(
            classify_failure("Connection lost: no inbound activity for 10.0s"),
            FailureClass::RecoverableNetwork
        );
        assert_eq!(
            classify_failure("invalid password"),
            FailureClass::Authentication
        );
        assert_eq!(
            classify_failure("host public key fingerprint mismatch"),
            FailureClass::Identity
        );
        assert_eq!(classify_failure("user exit"), FailureClass::UserExit);
    }

    #[test]
    fn host_capture_or_encode_failure_is_classified_as_host_failure() {
        let details = [
            "Authentication rejected: host capture/encode failed: encoder initialization failed",
            "Authentication rejected: host capture/encode failed: no DXGI output identity could be resolved: adapter vanished",
            "Host terminated the session: host capture/encode failed: all video tracks failed",
            "Host terminated the session: no DXGI output identity could be resolved: monitor offline",
            "Host terminated the session: encoder stopped",
            "连接失败：宿主采集或编码失败（Host terminated the session: encoder stopped）",
        ];
        for detail in details {
            let class = classify_failure(detail);
            assert_eq!(class, FailureClass::HostFailure);
            let advice = failure_advice(Some(class));
            assert!(advice.contains("显卡驱动"));
            assert!(advice.contains("编码器"));
            assert!(advice.contains("显示器"));
            assert!(!advice.contains("密码"));

            let now = Instant::now();
            let mut state = displaying(now);
            state.fail(class, detail.into(), now);
            assert_eq!(state.retry_at(), None);
            assert_eq!(
                state.tick(now + Duration::from_secs(60)),
                RecoveryAction::None
            );
        }
    }

    #[test]
    fn authentication_and_identity_rejections_keep_their_classification() {
        let auth = classify_failure("Authentication rejected: invalid access password");
        assert_eq!(auth, FailureClass::Authentication);
        assert!(failure_advice(Some(auth)).contains("密码"));

        let identity = classify_failure("host identity public key mismatch");
        assert_eq!(identity, FailureClass::Identity);
        let identity =
            classify_failure("连接失败：对方设备身份校验失败（对方可能刚重启或发现信息已过期）");
        assert_eq!(identity, FailureClass::Identity);
    }

    #[test]
    fn generic_host_termination_preserves_identity_and_authentication_classes() {
        for (detail, expected) in [
            (
                "Host terminated the session: host identity public key mismatch",
                FailureClass::Identity,
            ),
            (
                "Host terminated the session: invalid access password",
                FailureClass::Authentication,
            ),
            (
                "Host terminated the session: encoder stopped",
                FailureClass::HostFailure,
            ),
        ] {
            assert_eq!(classify_failure(detail), expected, "{detail}");
        }
    }

    #[test]
    fn retry_budget_survives_reauthentication_and_resets_only_after_stable_first_frame() {
        let t0 = Instant::now();
        let mut state = displaying(t0);
        state.fail(FailureClass::RecoverableNetwork, "offline".into(), t0);
        assert_eq!(state.retries(), 1);
        assert_eq!(
            state.tick(t0 + Duration::from_secs(1)),
            RecoveryAction::Retry
        );

        // Authentication succeeding again must not hand out a fresh auto-retry budget.
        let t1 = t0 + Duration::from_secs(1);
        state.authenticating(t1);
        state.authenticated(t1);
        assert_eq!(state.retries(), 1);
        state.fail(
            FailureClass::RecoverableNetwork,
            "no first frame".into(),
            t1,
        );
        assert_eq!(state.retries(), MAX_AUTO_RETRIES);
        assert_eq!(
            state.tick(t1 + Duration::from_secs(2)),
            RecoveryAction::Retry
        );
        let t2 = t1 + Duration::from_secs(2);
        state.authenticating(t2);
        state.authenticated(t2);
        state.fail(
            FailureClass::RecoverableNetwork,
            "still no frame".into(),
            t2,
        );
        assert_eq!(state.retries(), MAX_AUTO_RETRIES);
        assert_eq!(state.retry_at(), None);

        // Manual retry and a first frame alone do not reset the budget either.
        state.manual_retry(t2 + Duration::from_secs(10));
        assert_eq!(state.retries(), MAX_AUTO_RETRIES);
        let t3 = t2 + Duration::from_secs(11);
        state.authenticating(t3);
        state.authenticated(t3);
        state.first_frame(t3);
        assert_eq!(state.retries(), MAX_AUTO_RETRIES);
        // Repeated paint submissions during display must not push back the stable timer.
        state.first_frame(t3 + Duration::from_secs(5));
        assert_eq!(
            state.tick(t3 + RETRY_BUDGET_RESET_AFTER - Duration::from_millis(1)),
            RecoveryAction::None
        );
        assert_eq!(state.retries(), MAX_AUTO_RETRIES);

        // Staying in Displaying for the stable window finally resets the budget.
        assert_eq!(
            state.tick(t3 + RETRY_BUDGET_RESET_AFTER),
            RecoveryAction::None
        );
        assert_eq!(state.retries(), 0);
        let t4 = t3 + RETRY_BUDGET_RESET_AFTER;
        state.fail(FailureClass::RecoverableNetwork, "later loss".into(), t4);
        assert_eq!(state.retries(), 1);
        assert!(state.retry_at().is_some());
    }

    #[test]
    fn lan_identity_mismatch_chinese_message_is_an_identity_failure() {
        let detail =
            "连接失败：对方设备身份校验失败（对方可能刚重启或发现信息已过期，请稍后重试）。";
        let class = classify_failure(detail);
        assert_eq!(class, FailureClass::Identity);
        assert!(failure_advice(Some(class)).contains("主机身份异常"));
        assert_ne!(
            failure_advice(Some(class)),
            failure_advice(Some(FailureClass::Other))
        );
    }

    #[test]
    fn first_frame_guidance_identifies_network_decode_and_upload_stages() {
        assert_eq!(
            first_frame_stage(0, 0, 0),
            FirstFrameStage::NetworkOrCapture
        );
        assert_eq!(first_frame_stage(10, 0, 0), FirstFrameStage::Decode);
        assert_eq!(first_frame_stage(10, 8, 0), FirstFrameStage::Upload);
    }
}
