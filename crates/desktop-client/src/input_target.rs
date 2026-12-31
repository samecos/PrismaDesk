//! Stable session identifiers and focus-aware input targeting for the multi-session cockpit.
//!
//! The cockpit needs to route keyboard batches, system chords and clipboard operations to the
//! session that actually owns OS focus. Tab indices shift when earlier sessions disconnect, and
//! native satellite windows report focus separately from the main window; this module keeps a
//! pure state machine for both so the UI can resolve a target, detect unattributed focus and
//! release held inputs when ownership moves.

use prismadesk_proto::InputEvent;

/// Stable identifier assigned to a connected session tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionId(pub u64);

/// Window that currently claims OS keyboard focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusOwner {
    /// Main cockpit window.
    Main,
    /// Native satellite window showing `display_id` of `session`.
    Satellite {
        /// Session that owns the focused satellite window.
        session: SessionId,
        /// Remote display shown by the focused satellite window.
        display_id: u32,
    },
}

/// Resolved destination for input batches and system chords.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputRoute {
    /// Deliver only to the session with this stable identifier.
    Single(SessionId),
    /// Explicit user-enabled broadcast across every connected session.
    Broadcast,
    /// No PrismaDesk window clearly owns focus: pause remote input until focus returns.
    Paused,
}

impl InputRoute {
    /// Returns the connected-session indices selected by this route in ascending order.
    pub fn target_indices(self, sessions: &[SessionId]) -> Vec<usize> {
        match self {
            InputRoute::Paused => Vec::new(),
            InputRoute::Broadcast => (0..sessions.len()).collect(),
            InputRoute::Single(id) => sessions
                .iter()
                .position(|&session| session == id)
                .into_iter()
                .collect(),
        }
    }
}

/// Returns whether `event` releases held state rather than starting new remote input.
///
/// Release events may still be delivered to a focused satellite surface while its stream is
/// between generations, so a held key or button can never stay stuck on the host.
pub fn is_release_event(event: &InputEvent) -> bool {
    matches!(
        event,
        InputEvent::KeyboardKey { pressed: false, .. }
            | InputEvent::MouseButton { pressed: false, .. }
            | InputEvent::TouchPoint {
                phase: prismadesk_proto::TouchPhase::Up | prismadesk_proto::TouchPhase::Cancel,
                ..
            }
            | InputEvent::StylusPen {
                phase: prismadesk_proto::TouchPhase::Up | prismadesk_proto::TouchPhase::Cancel,
                ..
            }
            | InputEvent::ReleaseAllKeys
    )
}


/// Which targets must receive a fail-safe release batch when input ownership transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseTargets {
    /// Ownership did not change; nothing needs releasing.
    None,
    /// Only this previous target needs its held inputs and modifiers released.
    One(SessionId),
    /// Every connected session was a broadcast target and must be released.
    All,
}

/// Returns `true` when focus moved within the same session while at least one mouse button is
/// held down, so cross-screen drags between the main window and satellite windows are not
/// aborted by a synthetic mouse-up.
pub fn should_preserve_intra_session_drag(
    old_route: InputRoute,
    new_route: InputRoute,
    held_button_count: usize,
) -> bool {
    held_button_count > 0
        && matches!(
            (old_route, new_route),
            (InputRoute::Single(old_id), InputRoute::Single(new_id)) if old_id == new_id
        )
}

/// Returns the sessions to release after a selection or focus transition.
///
/// The old target always receives a release batch when focus moves away, even if the new window
/// belongs to the same session, so switching between the main window and a satellite (or between
/// satellite displays) can never leave a modifier held on the remote host.
pub fn release_targets(
    old_route: InputRoute,
    new_route: InputRoute,
    focus_changed: bool,
) -> ReleaseTargets {
    if !focus_changed && old_route == new_route {
        return ReleaseTargets::None;
    }
    match old_route {
        InputRoute::Paused => ReleaseTargets::None,
        InputRoute::Single(id) => ReleaseTargets::One(id),
        InputRoute::Broadcast => ReleaseTargets::All,
    }
}

/// Pure state machine tracking connected session order, the active tab and window focus claims.
#[derive(Debug, Clone)]
pub struct InputTargetState {
    /// Connected session ids in tab order.
    sessions: Vec<SessionId>,
    /// Selected tab kept by stable session id so earlier removals cannot retarget it.
    active: Option<SessionId>,
    /// Satellite window that most recently claimed focus, if any.
    satellite_focus: Option<(SessionId, u32)>,
    /// Whether the main cockpit window currently claims OS focus.
    main_focused: bool,
}

impl Default for InputTargetState {
    fn default() -> Self {
        Self::new()
    }
}

impl InputTargetState {
    /// Creates an empty state with the main cockpit window assumed focused.
    pub fn new() -> Self {
        Self {
            sessions: Vec::new(),
            active: None,
            satellite_focus: None,
            main_focused: true,
        }
    }

    /// Returns the selected tab's stable id, if any.
    pub fn active(&self) -> Option<SessionId> {
        self.active
    }

    /// Returns the index of `id` in tab order.
    pub fn index_of(&self, id: SessionId) -> Option<usize> {
        self.sessions.iter().position(|&session| session == id)
    }

    /// Registers a newly connected session and selects its tab.
    pub fn add_session(&mut self, id: SessionId) {
        if !self.sessions.contains(&id) {
            self.sessions.push(id);
        }
        self.active = Some(id);
    }

    /// Removes a disconnected session and returns the selected tab afterwards.
    ///
    /// Removing a non-active session leaves the active id untouched so the selected target
    /// follows the session rather than the shifted table index. Removing the active session
    /// selects the next tab at the same position, or the previous tab when the last one closed.
    pub fn remove_session(&mut self, id: SessionId) -> Option<SessionId> {
        let Some(pos) = self.index_of(id) else {
            return self.active;
        };
        self.sessions.remove(pos);
        if self.satellite_focus.is_some_and(|(sid, _)| sid == id) {
            self.satellite_focus = None;
        }
        if self.active == Some(id) {
            self.active = self
                .sessions
                .get(pos)
                .or_else(|| self.sessions.last())
                .copied();
        }
        self.active
    }

    /// Selects the tab with stable id `id` when it is connected.
    pub fn set_active(&mut self, id: SessionId) {
        if self.sessions.contains(&id) {
            self.active = Some(id);
        }
    }

    /// Clears every session and focus claim when disconnecting all sessions.
    pub fn clear_sessions(&mut self) {
        self.sessions.clear();
        self.active = None;
        self.satellite_focus = None;
    }

    /// Records main cockpit window focus changes.
    ///
    /// Only one top-level window owns OS focus at a time: the main window gaining focus
    /// supersedes any satellite focus claim. Losing focus without a satellite claim leaves
    /// ownership unknown until another focus event arrives.
    pub fn on_main_focus(&mut self, focused: bool) {
        if focused {
            self.main_focused = true;
            self.satellite_focus = None;
        } else {
            self.main_focused = false;
        }
    }

    /// Records a satellite window focus claim for a specific session display.
    pub fn on_satellite_focus(&mut self, session: SessionId, display_id: u32, focused: bool) {
        if focused {
            if self.sessions.contains(&session) {
                self.satellite_focus = Some((session, display_id));
                self.main_focused = false;
            }
        } else if self.satellite_focus == Some((session, display_id)) {
            self.satellite_focus = None;
        }
    }

    /// Clears a satellite focus claim when that session's satellite windows close.
    pub fn clear_satellite_focus_for_session(&mut self, session: SessionId) {
        if self.satellite_focus.is_some_and(|(sid, _)| sid == session) {
            self.satellite_focus = None;
        }
    }

    /// Returns the focused satellite window's session and display id, if any.
    pub fn focused_satellite(&self) -> Option<(SessionId, u32)> {
        self.satellite_focus
            .filter(|(sid, _)| self.sessions.contains(sid))
    }

    /// Returns the session that operator display actions should target.
    ///
    /// A focused satellite window takes precedence over the main window's active tab, matching
    /// fullscreen hotkey routing; otherwise the selected tab is returned when it is connected.
    pub fn focused_or_active_session(&self) -> Option<SessionId> {
        self.focused_satellite()
            .map(|(session, _)| session)
            .or_else(|| self.active.filter(|id| self.sessions.contains(id)))
    }

    /// Returns which PrismaDesk window currently owns focus, or `None` when ambiguous.
    pub fn focus_owner(&self) -> Option<FocusOwner> {
        if let Some((session, display_id)) = self.focused_satellite() {
            return Some(FocusOwner::Satellite {
                session,
                display_id,
            });
        }
        if self.main_focused {
            return Some(FocusOwner::Main);
        }
        None
    }

    /// Only the focused window can originate input. Pointer coordinates and buttons stay
    /// on their own display even when keyboard and IME broadcast is enabled.
    pub fn resolve_satellite_input(
        &self,
        session: SessionId,
        surface_id: u64,
        event: &InputEvent,
        broadcast: bool,
    ) -> InputRoute {
        self.resolve_satellite_input_ready(session, surface_id, event, broadcast, true)
    }

    /// Resolves satellite input only when focus matches and its current stream was presented.
    ///
    /// Release events are the one exception: a focused satellite still receives key-ups,
    /// button releases and touch/stylus endings while its stream is not ready, so an
    /// in-progress press cannot stick on the host across a generation change.
    pub fn resolve_satellite_input_ready(
        &self,
        session: SessionId,
        surface_id: u64,
        event: &InputEvent,
        broadcast: bool,
        stream_ready: bool,
    ) -> InputRoute {
        let Some((focused_session, display_id)) = self.focused_satellite() else {
            return InputRoute::Paused;
        };
        if focused_session != session || u64::from(display_id) != surface_id {
            return InputRoute::Paused;
        }
        if !stream_ready {
            if !is_release_event(event) {
                return InputRoute::Paused;
            }
            // A release repairs only the focused session's held state, even when keyboard
            // broadcast is enabled; other sessions never received the corresponding press.
            return InputRoute::Single(focused_session);
        }
        let is_key = matches!(
            event,
            InputEvent::KeyboardKey { .. } | InputEvent::UnicodeText { .. }
        );
        self.resolve_ungated(broadcast && is_key)
    }

    /// Change broadcast scope and return the old destinations that may still hold inputs.
    #[must_use]
    pub fn toggle_broadcast(&self, broadcast: &mut bool) -> ReleaseTargets {
        let old_route = self.resolve(*broadcast);
        *broadcast = !*broadcast;
        release_targets(old_route, self.resolve(*broadcast), false)
    }

    /// Resolves the input destination for the current focus state and broadcast flag.
    ///
    /// Unknown focus pauses control even when the broadcast toggle was left on. Broadcast still
    /// only applies when explicitly enabled; otherwise the focused satellite's session or the
    /// active tab owns the input.
    pub fn resolve(&self, broadcast: bool) -> InputRoute {
        self.resolve_ungated(broadcast)
    }

    /// Resolves global input routes while gating any focused satellite on stream readiness.
    ///
    /// `satellite_ready` receives the focused satellite's session and display id. When it
    /// returns `false` every route (including broadcast) pauses, so hooked keys, system chords,
    /// synthesized keys and device actions cannot reach a satellite whose current binding has
    /// not presented a frame yet. A focused main window never queries the satellite gate.
    pub fn resolve_with_ready(
        &self,
        broadcast: bool,
        satellite_ready: impl FnOnce(SessionId, u32) -> bool,
    ) -> InputRoute {
        if let Some((session, display_id)) = self.focused_satellite()
            && !satellite_ready(session, display_id)
        {
            return InputRoute::Paused;
        }
        self.resolve_ungated(broadcast)
    }

    /// Routes an already focus-verified event without applying the satellite readiness gate.
    fn resolve_ungated(&self, broadcast: bool) -> InputRoute {
        if self.sessions.is_empty() {
            return InputRoute::Paused;
        }
        let Some(focus) = self.focus_owner() else {
            return InputRoute::Paused;
        };
        if broadcast {
            return InputRoute::Broadcast;
        }
        match focus {
            FocusOwner::Satellite { session, .. } => InputRoute::Single(session),
            FocusOwner::Main => match self.active {
                Some(id) if self.sessions.contains(&id) => InputRoute::Single(id),
                _ => InputRoute::Paused,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::HeldInputTracker;
    use crate::ui::{SystemChord, build_modifier_release_batch, build_system_chord_events};

    /// In-memory stand-in for one connected session's input queue and held-key tracker.
    struct FakeInputSession {
        id: SessionId,
        received: Vec<InputEvent>,
        held: HeldInputTracker,
    }

    impl FakeInputSession {
        fn new(id: SessionId) -> Self {
            Self {
                id,
                received: Vec::new(),
                held: HeldInputTracker::new(),
            }
        }

        fn receive(&mut self, batch: &[InputEvent]) {
            self.held.observe_batch(batch);
            self.received.extend_from_slice(batch);
        }

        fn release_all(&mut self) {
            let mut out = if self.held.is_empty() {
                Vec::new()
            } else {
                self.held.release_all()
            };
            out.extend(build_modifier_release_batch());
            self.received.extend_from_slice(&out);
        }
    }

    fn key(scancode: u16, vk: u16, pressed: bool) -> InputEvent {
        InputEvent::KeyboardKey {
            scancode,
            vk_code: vk,
            pressed,
            is_extended: false,
        }
    }

    fn session_ids(sessions: &[FakeInputSession]) -> Vec<SessionId> {
        sessions.iter().map(|s| s.id).collect()
    }

    fn dispatch_route(route: InputRoute, sessions: &mut [FakeInputSession], batch: &[InputEvent]) {
        let ids = session_ids(sessions);
        for idx in route.target_indices(&ids) {
            sessions[idx].receive(batch);
        }
    }

    fn apply_release(targets: ReleaseTargets, sessions: &mut [FakeInputSession]) {
        match targets {
            ReleaseTargets::None => {}
            ReleaseTargets::One(id) => {
                if let Some(session) = sessions.iter_mut().find(|s| s.id == id) {
                    session.release_all();
                }
            }
            ReleaseTargets::All => {
                for session in sessions {
                    session.release_all();
                }
            }
        }
    }

    fn make_three() -> (InputTargetState, SessionId, SessionId, SessionId) {
        let a = SessionId(1);
        let b = SessionId(2);
        let c = SessionId(3);
        let mut state = InputTargetState::new();
        state.add_session(a);
        state.add_session(b);
        state.add_session(c);
        state.set_active(b);
        (state, a, b, c)
    }

    #[test]
    fn disconnecting_earlier_session_keeps_active_tab_and_closing_active_releases_only_old_target()
    {
        let (mut state, a, b, c) = make_three();
        assert_eq!(state.active(), Some(b));
        assert_eq!(state.resolve(false), InputRoute::Single(b));

        let mut sessions = vec![
            FakeInputSession::new(a),
            FakeInputSession::new(b),
            FakeInputSession::new(c),
        ];
        // Hold Ctrl on active B.
        let ctrl_down = key(0x1D, 0xA2, true);
        dispatch_route(state.resolve(false), &mut sessions, &[ctrl_down.clone()]);
        assert_eq!(sessions[0].received.len(), 0);
        assert_eq!(sessions[1].received, vec![ctrl_down.clone()]);
        assert_eq!(sessions[2].received.len(), 0);

        // Disconnect earlier A: B stays active at its new index 0, C receives nothing.
        let old_route = state.resolve(false);
        let new_active = state.remove_session(a);
        let new_route = state.resolve(false);
        assert_eq!(new_active, Some(b));
        assert_eq!(state.active(), Some(b));
        assert_eq!(state.index_of(b), Some(0));
        assert_eq!(new_route, InputRoute::Single(b));
        assert_eq!(
            release_targets(old_route, new_route, false),
            ReleaseTargets::None,
            "removing a non-target tab must not disturb the active target"
        );
        sessions.remove(0);
        assert_eq!(session_ids(&sessions), vec![b, c]);
        assert_eq!(old_route.target_indices(&session_ids(&sessions)), vec![0]);
        assert_eq!(sessions[1].received.len(), 0);

        // Close active tab B while Ctrl is still held: B gets the release events, C stays untouched.
        let old_route = state.resolve(false);
        let new_active = state.remove_session(b);
        let new_route = state.resolve(false);
        assert_eq!(new_active, Some(c));
        assert_eq!(new_route, InputRoute::Single(c));
        let releases = release_targets(old_route, new_route, false);
        assert_eq!(releases, ReleaseTargets::One(b));
        apply_release(releases, &mut sessions);
        assert!(
            sessions[0].held.is_empty(),
            "closing active tab must not leave modifiers held"
        );
        assert!(
            sessions[0]
                .received
                .iter()
                .any(|ev| matches!(ev, InputEvent::ReleaseAllKeys))
        );
        for ev in
            &sessions[0].received[sessions[0].received.len() - 9..sessions[0].received.len() - 1]
        {
            assert!(
                matches!(ev, InputEvent::KeyboardKey { pressed: false, .. }),
                "expected modifier key-up, got {ev:?}"
            );
        }
        // Remove B from the fake list after its release was observed; C got zero input.
        sessions.remove(0);
        assert_eq!(sessions[0].id, c);
        assert_eq!(sessions[0].received.len(), 0);

        // New input is routed only to the new active tab C.
        let key_tab = key(0x0F, 0x09, true);
        dispatch_route(new_route, &mut sessions, &[key_tab.clone()]);
        assert_eq!(sessions[0].received, vec![key_tab]);
    }

    #[test]
    fn focused_satellite_session_takes_precedence_over_active_tab_for_display_actions() {
        let (mut state, a, b, c) = make_three();
        // Main window focused: the active tab B is the display target.
        assert_eq!(state.focused_or_active_session(), Some(b));

        // Focus C's satellite window while tab B stays active: C owns display actions.
        state.on_satellite_focus(c, 20, true);
        assert_eq!(state.active(), Some(b));
        assert_eq!(state.focused_or_active_session(), Some(c));

        // Focus another session's satellite: that session owns display actions instead.
        state.on_satellite_focus(a, 10, true);
        assert_eq!(state.focused_or_active_session(), Some(a));

        // Closing the focused satellite and returning to the main window restores the active tab.
        state.on_satellite_focus(a, 10, false);
        state.on_main_focus(true);
        assert_eq!(state.focused_or_active_session(), Some(b));

        // Losing focus to another application keeps the active-tab fallback.
        state.on_main_focus(false);
        assert_eq!(state.focused_or_active_session(), Some(b));
        state.on_main_focus(true);

        // Disconnecting sessions clears the fallback.
        state.clear_sessions();
        assert_eq!(state.focused_or_active_session(), None);
    }

    #[test]
    fn focused_satellite_of_c_routes_chords_only_to_c_and_releases_previous_target() {
        let (mut state, a, b, c) = make_three();
        let mut sessions = vec![
            FakeInputSession::new(a),
            FakeInputSession::new(b),
            FakeInputSession::new(c),
        ];
        // Hold a modifier on active B while the main window owns focus.
        let old_route = state.resolve(false);
        let old_focus = state.focus_owner();
        assert_eq!(old_route, InputRoute::Single(b));
        assert_eq!(old_focus, Some(FocusOwner::Main));
        let ctrl_down = key(0x1D, 0xA2, true);
        dispatch_route(old_route, &mut sessions, &[ctrl_down]);
        let b_before_release = sessions[1].received.len();

        // Focus C's satellite window on display 20.
        state.on_satellite_focus(c, 20, true);
        let new_route = state.resolve(false);
        let new_focus = state.focus_owner();
        assert_eq!(
            new_focus,
            Some(FocusOwner::Satellite {
                session: c,
                display_id: 20
            })
        );
        assert_eq!(state.focused_satellite(), Some((c, 20)));
        assert_eq!(new_route, InputRoute::Single(c));
        let releases = release_targets(old_route, new_route, old_focus != new_focus);
        assert_eq!(releases, ReleaseTargets::One(b));
        apply_release(releases, &mut sessions);
        assert!(sessions[1].held.is_empty());
        assert!(sessions[1].received.len() > b_before_release);
        assert_eq!(sessions[0].received.len(), 0);
        assert_eq!(sessions[2].received.len(), 0);

        // System chord (Alt+Tab) goes only to C; A and B receive zero new input.
        let chord = build_system_chord_events(SystemChord::AltTab);
        let b_after_release = sessions[1].received.clone();
        dispatch_route(state.resolve(false), &mut sessions, &chord);
        assert_eq!(sessions[0].received.len(), 0);
        assert_eq!(sessions[1].received, b_after_release);
        assert_eq!(sessions[2].received, chord);

        // A grabbed remote key also goes only to C.
        let grabbed = key(0x1E, 0x41, true);
        dispatch_route(state.resolve(false), &mut sessions, &[grabbed.clone()]);
        assert_eq!(sessions[0].received.len(), 0);
        assert_eq!(sessions[1].received, b_after_release);
        assert_eq!(sessions[2].received.last(), Some(&grabbed));
    }

    #[test]
    fn holding_modifier_across_satellite_switch_focus_loss_and_close_leaves_no_stuck_keys() {
        let (mut state, a, b, c) = make_three();
        let mut sessions = vec![
            FakeInputSession::new(a),
            FakeInputSession::new(b),
            FakeInputSession::new(c),
        ];
        state.on_satellite_focus(c, 20, true);
        let shift_down = key(0x2A, 0xA0, true);
        dispatch_route(state.resolve(false), &mut sessions, &[shift_down]);
        assert!(!sessions[2].held.is_empty());
        assert_eq!(sessions[0].received.len(), 0);
        assert_eq!(sessions[1].received.len(), 0);

        // Hold Shift on C, then switch focus directly to A's satellite window.
        let old_route = state.resolve(false);
        let old_focus = state.focus_owner();
        state.on_satellite_focus(a, 10, true);
        let new_route = state.resolve(false);
        let new_focus = state.focus_owner();
        assert_eq!(new_route, InputRoute::Single(a));
        assert_eq!(
            new_focus,
            Some(FocusOwner::Satellite {
                session: a,
                display_id: 10
            })
        );
        assert_eq!(
            release_targets(old_route, new_route, old_focus != new_focus),
            ReleaseTargets::One(c)
        );
        apply_release(ReleaseTargets::One(c), &mut sessions);
        assert!(
            sessions[2].held.is_empty(),
            "switching windows must release old target"
        );
        assert!(
            sessions[0].received.is_empty(),
            "new target gets no input until a new event"
        );
        assert!(sessions[1].received.is_empty());

        // Focus is lost from A's satellite without main focus: pause and release A.
        let old_route = state.resolve(false);
        let old_focus = state.focus_owner();
        state.on_satellite_focus(a, 10, false);
        let new_route = state.resolve(false);
        assert_eq!(new_route, InputRoute::Paused);
        assert_eq!(state.focus_owner(), None);
        assert_eq!(
            release_targets(old_route, new_route, old_focus != state.focus_owner()),
            ReleaseTargets::One(a)
        );
        apply_release(ReleaseTargets::One(a), &mut sessions);
        assert!(sessions[0].held.is_empty());
        assert!(
            sessions[0]
                .received
                .iter()
                .any(|ev| matches!(ev, InputEvent::ReleaseAllKeys))
        );

        // While focus is unknown no session receives input.
        assert!(new_route.target_indices(&session_ids(&sessions)).is_empty());
        let before: Vec<usize> = sessions.iter().map(|s| s.received.len()).collect();
        dispatch_route(
            new_route,
            &mut sessions,
            &build_system_chord_events(SystemChord::AltTab),
        );
        let after: Vec<usize> = sessions.iter().map(|s| s.received.len()).collect();
        assert_eq!(before, after);

        // Focus returns to the main window -> active tab B owns input again.
        state.on_main_focus(true);
        let resumed = state.resolve(false);
        assert_eq!(resumed, InputRoute::Single(b));
        let key_tab = key(0x0F, 0x09, true);
        dispatch_route(resumed, &mut sessions, &[key_tab.clone()]);
        assert_eq!(sessions[1].received.last(), Some(&key_tab));
        assert!(sessions[0].received.iter().all(|ev| *ev != key_tab));
        assert!(sessions[2].received.iter().all(|ev| *ev != key_tab));
    }

    #[test]
    fn focus_loss_closing_focused_session_and_satellite_close_pause_until_focus_returns() {
        let (mut state, a, b, c) = make_three();
        // Focus C satellite, then disconnect C: focus is unknown and route pauses.
        state.on_satellite_focus(c, 20, true);
        let old_route = state.resolve(false);
        state.remove_session(c);
        let new_route = state.resolve(false);
        assert_eq!(state.focused_satellite(), None);
        assert_eq!(new_route, InputRoute::Paused);
        assert_eq!(
            release_targets(old_route, new_route, true),
            ReleaseTargets::One(c)
        );
        // Main window regains focus -> active tab B.
        state.on_main_focus(true);
        assert_eq!(state.resolve(false), InputRoute::Single(b));
        assert_eq!(state.active(), Some(b));

        // Closing satellite windows of the focused session also clears the claim.
        state.on_satellite_focus(a, 10, true);
        assert_eq!(state.resolve(false), InputRoute::Single(a));
        state.clear_satellite_focus_for_session(a);
        assert_eq!(state.resolve(false), InputRoute::Paused);
        state.on_main_focus(true);
        assert_eq!(state.resolve(false), InputRoute::Single(b));

        // Main window losing focus with no satellite pauses until it returns.
        state.on_main_focus(false);
        assert_eq!(state.resolve(false), InputRoute::Paused);
        assert_eq!(state.focus_owner(), None);
        state.on_main_focus(true);
        assert_eq!(state.resolve(false), InputRoute::Single(b));
    }

    #[test]
    fn broadcast_requires_explicit_enable_and_other_sessions_stay_silent_otherwise() {
        let (mut state, a, b, c) = make_three();
        let mut sessions = vec![
            FakeInputSession::new(a),
            FakeInputSession::new(b),
            FakeInputSession::new(c),
        ];
        let chord = build_system_chord_events(SystemChord::CtrlShiftEsc);

        // Broadcast disabled: only the active tab B receives the chord.
        let single = state.resolve(false);
        assert_eq!(single, InputRoute::Single(b));
        dispatch_route(single, &mut sessions, &chord);
        assert_eq!(sessions[0].received.len(), 0);
        assert_eq!(sessions[1].received, chord);
        assert_eq!(sessions[2].received.len(), 0);

        // Broadcast explicitly enabled: every connected session receives it.
        let mut broadcast = vec![
            FakeInputSession::new(a),
            FakeInputSession::new(b),
            FakeInputSession::new(c),
        ];
        let all = state.resolve(true);
        assert_eq!(all, InputRoute::Broadcast);
        dispatch_route(all, &mut broadcast, &chord);
        for session in &broadcast {
            assert_eq!(session.received, chord);
        }

        // Unknown focus pauses control even when the broadcast toggle is left on.
        state.on_main_focus(false);
        assert_eq!(state.resolve(false), InputRoute::Paused);
        assert_eq!(state.resolve(true), InputRoute::Paused);
        let paused_targets = state.resolve(true).target_indices(&session_ids(&broadcast));
        assert!(paused_targets.is_empty());
        let before: Vec<usize> = broadcast.iter().map(|s| s.received.len()).collect();
        dispatch_route(state.resolve(true), &mut broadcast, &chord);
        let after: Vec<usize> = broadcast.iter().map(|s| s.received.len()).collect();
        assert_eq!(before, after);
    }

    #[test]
    fn satellite_input_requires_the_focused_session_and_display_even_in_broadcast() {
        let (mut state, a, _, c) = make_three();
        let pointer = |surface_id| InputEvent::MouseMoveAbsolute {
            surface_id,
            norm_x: 0.25,
            norm_y: 0.5,
        };
        let ctrl = key(0x1D, 0xA2, true);
        let ime = InputEvent::UnicodeText { text: "字".into() };
        let paused = InputRoute::Paused;
        assert_eq!(state.resolve_satellite_input(c, 20, &ctrl, true), paused);
        state.on_satellite_focus(c, 20, true);
        for broadcast in [false, true] {
            let route = |id, surface, event: &InputEvent| {
                state.resolve_satellite_input(id, surface, event, broadcast)
            };
            assert_eq!(route(a, 20, &pointer(20)), paused);
            assert_eq!(route(c, 10, &pointer(10)), paused);
            assert_eq!(route(a, 20, &ctrl), paused);
            assert_eq!(route(c, 10, &ime), paused);
            assert_eq!(route(c, 20, &pointer(20)), InputRoute::Single(c));
            assert_eq!(route(c, 20, &ime), state.resolve(broadcast));
        }

        // The activation click follows the new window's focus claim.
        state.on_satellite_focus(a, 10, true);
        let click = InputEvent::MouseButton {
            surface_id: 10,
            button: prismadesk_proto::MouseButton::Left,
            pressed: true,
        };
        assert_eq!(
            state.resolve_satellite_input(a, 10, &click, true),
            InputRoute::Single(a)
        );
        state.on_satellite_focus(a, 10, false);
        for event in [pointer(10), click, ctrl, ime] {
            assert_eq!(state.resolve_satellite_input(a, 10, &event, true), paused);
        }
    }

    #[test]
    fn satellite_input_waits_for_current_subscription_generation_present() {
        let (mut state, _a, _b, c) = make_three();
        state.on_satellite_focus(c, 20, true);
        let ctrl = key(0x1D, 0xA2, true);
        assert_eq!(
            state.resolve_satellite_input_ready(c, 20, &ctrl, false, false),
            InputRoute::Paused,
            "focus alone must not unblock an unsubscribed or unpresented display"
        );
        assert_eq!(
            state.resolve_satellite_input_ready(c, 10, &ctrl, false, true),
            InputRoute::Paused,
            "a focused satellite still rejects a mismatched surface"
        );
        assert_eq!(
            state.resolve_satellite_input_ready(c, 20, &ctrl, false, true),
            InputRoute::Single(c)
        );
    }

    #[test]
    fn broadcast_toggle_releases_old_targets_before_the_next_satellite_input() {
        let (mut state, a, b, c) = make_three();
        let mut sessions = [a, b, c].map(FakeInputSession::new);
        state.on_satellite_focus(c, 20, true);
        let mut broadcast = false;
        let ctrl = key(0x1D, 0xA2, true);
        let press = |sessions: &mut [FakeInputSession], broadcast| {
            let route = state.resolve_satellite_input(c, 20, &ctrl, broadcast);
            dispatch_route(route, sessions, std::slice::from_ref(&ctrl));
        };
        press(&mut sessions, broadcast);
        let releases = state.toggle_broadcast(&mut broadcast);
        assert_eq!(releases, ReleaseTargets::One(c));
        apply_release(releases, &mut sessions);
        assert!(sessions[2].held.is_empty());
        assert!(sessions[..2].iter().all(|s| s.received.is_empty()));

        // The key was broadcast earlier in this frame; disabling must release every host.
        press(&mut sessions, broadcast);
        assert!(sessions.iter().all(|s| s.received.last() == Some(&ctrl)));
        let releases = state.toggle_broadcast(&mut broadcast);
        assert_eq!(releases, ReleaseTargets::All);
        apply_release(releases, &mut sessions);
        assert!(sessions.iter().all(|s| s.held.is_empty()));
        press(&mut sessions, broadcast);
        for session in &sessions[..2] {
            assert_eq!(session.received.last(), Some(&InputEvent::ReleaseAllKeys));
        }
        assert_eq!(sessions[2].received.last(), Some(&ctrl));
    }

    #[test]
    fn satellite_focus_loss_releases_broadcast_keys_and_blocks_late_input() {
        let (mut state, a, b, c) = make_three();
        let mut sessions = [a, b, c].map(FakeInputSession::new);
        let mut broadcast = true;
        state.on_satellite_focus(a, 10, true);
        let ctrl = key(0x1D, 0xA2, true);
        let old = state.resolve_satellite_input(a, 10, &ctrl, broadcast);
        dispatch_route(old, &mut sessions, std::slice::from_ref(&ctrl));
        state.on_satellite_focus(a, 10, false);
        apply_release(
            release_targets(old, state.resolve(broadcast), true),
            &mut sessions,
        );
        let late = state.resolve_satellite_input(a, 10, &ctrl, broadcast);
        dispatch_route(late, &mut sessions, std::slice::from_ref(&ctrl));
        for session in &sessions {
            assert_eq!(session.received.first(), Some(&ctrl));
            assert_eq!(session.received.last(), Some(&InputEvent::ReleaseAllKeys));
            assert!(session.held.is_empty());
        }
        assert_eq!(state.toggle_broadcast(&mut broadcast), ReleaseTargets::None);
    }

    #[test]
    fn switching_satellite_display_in_same_session_still_releases_old_target() {
        let (mut state, _a, _b, c) = make_three();
        let mut sessions = vec![FakeInputSession::new(c)];
        state.on_satellite_focus(c, 10, true);
        let old_route = state.resolve(false);
        let old_focus = state.focus_owner();
        let ctrl_down = key(0x1D, 0xA2, true);
        dispatch_route(old_route, &mut sessions, &[ctrl_down]);
        assert!(!sessions[0].held.is_empty());

        // Same session, different satellite display: route stays Single(C), but focus changed.
        state.on_satellite_focus(c, 20, true);
        let new_route = state.resolve(false);
        let new_focus = state.focus_owner();
        assert_eq!(new_route, old_route);
        assert_ne!(new_focus, old_focus);
        let releases = release_targets(old_route, new_route, old_focus != new_focus);
        assert_eq!(releases, ReleaseTargets::One(c));
        apply_release(releases, &mut sessions);
        assert!(sessions[0].held.is_empty());
        assert!(
            sessions[0]
                .received
                .iter()
                .any(|ev| matches!(ev, InputEvent::ReleaseAllKeys))
        );
    }

    #[test]
    fn satellite_readiness_gates_global_routes_and_releases_still_pass_when_unready() {
        let (mut state, a, b, c) = make_three();
        state.on_satellite_focus(c, 20, true);

        // An unready focused satellite pauses single and broadcast global routes.
        for broadcast in [false, true] {
            assert_eq!(
                state.resolve_with_ready(broadcast, |sid, did| (sid, did) != (c, 20)),
                InputRoute::Paused
            );
            assert_eq!(
                state.resolve_with_ready(broadcast, |sid, did| (sid, did) == (c, 20)),
                if broadcast {
                    InputRoute::Broadcast
                } else {
                    InputRoute::Single(c)
                }
            );
        }

        // A focused main window does not consult the satellite readiness gate.
        state.on_main_focus(true);
        assert_eq!(
            state.resolve_with_ready(false, |_, _| false),
            InputRoute::Single(b),
            "main window input stays routed to the active tab"
        );

        // Return to the unready satellite: releases still pass, new input is paused.
        state.on_satellite_focus(c, 20, true);
        let key_down = key(0x1E, 0x41, true);
        let key_up = key(0x1E, 0x41, false);
        let pointer = InputEvent::MouseMoveAbsolute {
            surface_id: 20,
            norm_x: 0.5,
            norm_y: 0.5,
        };
        let mouse_down = InputEvent::MouseButton {
            surface_id: 20,
            button: prismadesk_proto::MouseButton::Left,
            pressed: true,
        };
        let mouse_up = InputEvent::MouseButton {
            surface_id: 20,
            button: prismadesk_proto::MouseButton::Left,
            pressed: false,
        };
        let touch_down = InputEvent::TouchPoint {
            surface_id: 20,
            pointer_id: 1,
            phase: prismadesk_proto::TouchPhase::Down,
            norm_x: 0.5,
            norm_y: 0.5,
        };
        let touch_up = InputEvent::TouchPoint {
            surface_id: 20,
            pointer_id: 1,
            phase: prismadesk_proto::TouchPhase::Up,
            norm_x: 0.5,
            norm_y: 0.5,
        };
        assert_eq!(
            state.resolve_satellite_input_ready(c, 20, &key_down, false, false),
            InputRoute::Paused
        );
        assert_eq!(
            state.resolve_satellite_input_ready(c, 20, &pointer, false, false),
            InputRoute::Paused
        );
        assert_eq!(
            state.resolve_satellite_input_ready(c, 20, &mouse_down, false, false),
            InputRoute::Paused
        );
        assert_eq!(
            state.resolve_satellite_input_ready(c, 20, &touch_down, false, false),
            InputRoute::Paused
        );
        assert_eq!(
            state.resolve_satellite_input_ready(c, 20, &key_up, false, false),
            InputRoute::Single(c)
        );
        assert_eq!(
            state.resolve_satellite_input_ready(c, 20, &key_up, true, false),
            InputRoute::Single(c),
            "keyboard releases stay focused-only even when broadcast is enabled and the satellite is unready"
        );
        assert_eq!(
            state.resolve_satellite_input_ready(c, 20, &mouse_up, true, false),
            InputRoute::Single(c),
            "releases are never broadcast even when broadcast mode is enabled"
        );
        assert_eq!(
            state.resolve_satellite_input_ready(c, 20, &touch_up, false, false),
            InputRoute::Single(c)
        );
        assert_eq!(
            state.resolve_satellite_input_ready(
                c,
                20,
                &InputEvent::ReleaseAllKeys,
                false,
                false
            ),
            InputRoute::Single(c)
        );
        // Releases for another surface or session stay paused.
        assert_eq!(
            state.resolve_satellite_input_ready(a, 20, &key_up, false, false),
            InputRoute::Paused
        );
        assert_eq!(
            state.resolve_satellite_input_ready(c, 10, &key_up, false, false),
            InputRoute::Paused
        );
        assert_eq!(
            state.resolve_satellite_input_ready(c, 20, &key_down, true, true),
            InputRoute::Broadcast
        );
    }

    #[test]
    fn preserve_intra_session_drag_only_when_button_held_on_same_single_session() {
        let a = SessionId(1);
        let b = SessionId(2);
        assert!(should_preserve_intra_session_drag(
            InputRoute::Single(a),
            InputRoute::Single(a),
            1
        ));
        assert!(!should_preserve_intra_session_drag(
            InputRoute::Single(a),
            InputRoute::Single(a),
            0
        ));
        assert!(!should_preserve_intra_session_drag(
            InputRoute::Single(a),
            InputRoute::Single(b),
            1
        ));
        assert!(!should_preserve_intra_session_drag(
            InputRoute::Single(a),
            InputRoute::Paused,
            1
        ));
        assert!(!should_preserve_intra_session_drag(
            InputRoute::Single(a),
            InputRoute::Broadcast,
            1
        ));
    }
}
