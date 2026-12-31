//! Shared macOS keyboard, operator-chord, editing-shortcut, and IME pipeline for both the main
//! viewport and every satellite viewport.
//!
//! Processing order (per event, preserving original order):
//! 1. Explicit release (`⌃⌥⇧Esc`) — highest priority, works even while a local menu is open.
//! 2. Open local menu — bare `Esc` dismisses the menu; ordinary keys never leak remotely.
//! 3. Operator chords (`⌃⌥⇧ + F / W / M / P / B / C / V / 0..=9`).
//! 4. Mac-to-Windows editing shortcuts (only in `MacToWindows` mode while captured):
//!    - `⌘C` / `Event::Copy` -> single `Ctrl+C` + `RemoteCopyTriggered`.
//!    - `⌘X` / `Event::Cut` -> single `Ctrl+X` + `RemoteCutTriggered`.
//!    - `⌘V` / `Event::Paste` -> single `SmartPaste`.
//!    - `⌘A / S / F / Z` -> `Ctrl+A / S / F / Z`.
//!    - `⌘⇧Z` -> `Ctrl+Y`.
//!    - Physical `Ctrl+C/X/V` stays Windows-native and never touches the Mac clipboard.
//!    - `⌘Tab / ⌘Space / ⌘Q / ⌘H / ⌘W` and unlisted `⌘` combos stay local without leaking Win keys.
//! 5. Ordinary keys (including bare `F11` and `Esc` when no menu is open) and target-bound IME.

use std::collections::BTreeSet;

use egui::{Event, ImeEvent, Key};
use prismadesk_proto::InputEvent;

use crate::config::ResolvedKeyboardMapping;
use crate::input;
use crate::input_target::ControlTarget;

/// Operator shortcut actions shared across main and satellite windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorAction {
    ReleaseCapture,
    ToggleFullscreen,
    ToggleMultiScreenProjection,
    ToggleAudioMute,
    TogglePrivacyMode,
    ToggleBroadcast,
    PullRemoteClipboard,
    PushLocalClipboard,
    SelectDisplay(u8),
}

/// Ordered actions produced by [`MacInputPipeline::process_events`].
#[derive(Debug, Clone, PartialEq)]
pub enum PipelineAction {
    RemoteInput(InputEvent),
    Operator(OperatorAction),
    SmartPaste,
    RemoteCopyTriggered,
    RemoteCutTriggered,
    DismissMenu,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum GestureKind {
    Copy,
    Cut,
    Paste,
}

/// Tracks physical modifiers that were actually forwarded to the remote host so synthetic chords
/// never release the user's own held Ctrl/Shift/Alt keys.
#[derive(Debug, Default, Clone)]
pub struct ModifierOwnershipTracker {
    held_remote_ctrl: BTreeSet<u16>,
    held_remote_shift: BTreeSet<u16>,
    held_remote_alt: BTreeSet<u16>,
}

impl ModifierOwnershipTracker {
    pub fn observe_remote(&mut self, event: &InputEvent) {
        match *event {
            InputEvent::KeyboardKey {
                vk_code, pressed, ..
            } => {
                let set = match vk_code {
                    0xA2 | 0xA3 => Some(&mut self.held_remote_ctrl),
                    0xA0 | 0xA1 => Some(&mut self.held_remote_shift),
                    0xA4 | 0xA5 => Some(&mut self.held_remote_alt),
                    _ => None,
                };
                if let Some(target) = set {
                    if pressed {
                        target.insert(vk_code);
                    } else {
                        target.remove(&vk_code);
                    }
                }
            }
            InputEvent::ReleaseAllKeys => self.clear(),
            _ => {}
        }
    }

    pub fn clear(&mut self) {
        self.held_remote_ctrl.clear();
        self.held_remote_shift.clear();
        self.held_remote_alt.clear();
    }

    pub fn is_remote_modifier_held(&self, key: Key) -> bool {
        let Some(win) = input::win32_key(key) else {
            return false;
        };
        self.held_remote_ctrl.contains(&win.vk)
            || self.held_remote_shift.contains(&win.vk)
            || self.held_remote_alt.contains(&win.vk)
    }

    fn key_ev(vk: u16, pressed: bool) -> InputEvent {
        let (scancode, is_extended) = match vk {
            0xA2 => (0x1D, false),
            0xA3 => (0x1D, true),
            0xA0 => (0x2A, false),
            0xA1 => (0x36, false),
            0xA4 => (0x38, false),
            0xA5 => (0x38, true),
            _ => (0, false),
        };
        InputEvent::KeyboardKey {
            scancode,
            vk_code: vk,
            pressed,
            is_extended,
        }
    }

    /// Emits release events for remote Ctrl/Alt/Shift modifiers before executing a local operator
    /// action so nothing stays stuck remotely.
    pub fn neutralize_for_operator(&mut self, out: &mut Vec<PipelineAction>) {
        for vk in std::mem::take(&mut self.held_remote_shift) {
            out.push(PipelineAction::RemoteInput(Self::key_ev(vk, false)));
        }
        for vk in std::mem::take(&mut self.held_remote_alt) {
            out.push(PipelineAction::RemoteInput(Self::key_ev(vk, false)));
        }
        for vk in std::mem::take(&mut self.held_remote_ctrl) {
            out.push(PipelineAction::RemoteInput(Self::key_ev(vk, false)));
        }
    }

    /// Emits one synthetic `Ctrl+<key>` tap while preserving any physical Ctrl/Shift already held
    /// by the user. When `clear_shift` is true (for `Cmd+Shift+Z -> Ctrl+Y`), any forwarded Shift
    /// is temporarily lifted around the tap without leaking a stuck modifier.
    pub fn emit_ctrl_tap(&self, letter: Key, clear_shift: bool, out: &mut Vec<PipelineAction>) {
        let Some(win) = input::win32_key(letter) else {
            return;
        };
        let lifted_shifts: Vec<u16> = if clear_shift {
            self.held_remote_shift.iter().copied().collect()
        } else {
            Vec::new()
        };
        for &vk in &lifted_shifts {
            out.push(PipelineAction::RemoteInput(Self::key_ev(vk, false)));
        }
        let own_ctrl = self.held_remote_ctrl.is_empty();
        if own_ctrl {
            out.push(PipelineAction::RemoteInput(Self::key_ev(0xA2, true)));
        }
        out.push(PipelineAction::RemoteInput(InputEvent::KeyboardKey {
            scancode: win.scancode,
            vk_code: win.vk,
            pressed: true,
            is_extended: win.extended,
        }));
        out.push(PipelineAction::RemoteInput(InputEvent::KeyboardKey {
            scancode: win.scancode,
            vk_code: win.vk,
            pressed: false,
            is_extended: win.extended,
        }));
        if own_ctrl {
            out.push(PipelineAction::RemoteInput(Self::key_ev(0xA2, false)));
        }
        for &vk in &lifted_shifts {
            out.push(PipelineAction::RemoteInput(Self::key_ev(vk, true)));
        }
    }
}

/// Shared keyboard, shortcut, gesture-dedup, and IME state machine.
#[derive(Debug, Default)]
pub struct MacInputPipeline {
    modifiers: ModifierOwnershipTracker,
    /// Keys swallowed as operator or mapped shortcut triggers until their matching key-up.
    swallowed_keys: BTreeSet<Key>,
    /// Tracks whether physical Command (Super) is currently held.
    cmd_held: bool,
    /// Active IME preedit composition bound to the exact target where it started.
    ime_target: Option<ControlTarget>,
    /// Set when an active IME composition was cancelled; late commits are dropped.
    ime_cancelled: bool,
}

impl MacInputPipeline {
    pub fn new() -> Self {
        Self::default()
    }

    /// Cancels any active IME composition so a late `Commit` cannot land on a new target.
    pub fn cancel_ime_composition(&mut self) {
        if self.ime_target.is_some() {
            self.ime_cancelled = true;
            self.ime_target = None;
        }
    }

    /// Clears transient key tracking after focus loss or explicit release.
    pub fn reset(&mut self) {
        self.modifiers.clear();
        self.swallowed_keys.clear();
        self.cmd_held = false;
        self.cancel_ime_composition();
    }

    /// Returns whether `event` is kept for local macOS handling (never sent remotely).
    fn is_local_reserved_cmd_combo(key: Key) -> bool {
        matches!(key, Key::Tab | Key::Space | Key::Q | Key::H | Key::W)
    }

    fn match_operator(key: Key) -> Option<OperatorAction> {
        match key {
            Key::Escape => Some(OperatorAction::ReleaseCapture),
            Key::F => Some(OperatorAction::ToggleFullscreen),
            Key::W => Some(OperatorAction::ToggleMultiScreenProjection),
            Key::M => Some(OperatorAction::ToggleAudioMute),
            Key::P => Some(OperatorAction::TogglePrivacyMode),
            Key::B => Some(OperatorAction::ToggleBroadcast),
            Key::C => Some(OperatorAction::PullRemoteClipboard),
            Key::V => Some(OperatorAction::PushLocalClipboard),
            Key::Num0 => Some(OperatorAction::SelectDisplay(0)),
            Key::Num1 => Some(OperatorAction::SelectDisplay(1)),
            Key::Num2 => Some(OperatorAction::SelectDisplay(2)),
            Key::Num3 => Some(OperatorAction::SelectDisplay(3)),
            Key::Num4 => Some(OperatorAction::SelectDisplay(4)),
            Key::Num5 => Some(OperatorAction::SelectDisplay(5)),
            Key::Num6 => Some(OperatorAction::SelectDisplay(6)),
            Key::Num7 => Some(OperatorAction::SelectDisplay(7)),
            Key::Num8 => Some(OperatorAction::SelectDisplay(8)),
            Key::Num9 => Some(OperatorAction::SelectDisplay(9)),
            _ => None,
        }
    }

    fn emit_edit_gesture(
        &mut self,
        kind: GestureKind,
        frame_dedup: &mut BTreeSet<GestureKind>,
        out: &mut Vec<PipelineAction>,
    ) {
        // Dedup paired semantic + raw key events within the same frame without affecting
        // subsequent real presses in later frames.
        if !frame_dedup.insert(kind) {
            return;
        }
        match kind {
            GestureKind::Copy => {
                self.modifiers.emit_ctrl_tap(Key::C, false, out);
                out.push(PipelineAction::RemoteCopyTriggered);
            }
            GestureKind::Cut => {
                self.modifiers.emit_ctrl_tap(Key::X, false, out);
                out.push(PipelineAction::RemoteCutTriggered);
            }
            GestureKind::Paste => {
                out.push(PipelineAction::SmartPaste);
            }
        }
    }

    /// Processes a batch of `egui::Event`s in order. Returns `(actions, consumed_mask)` where
    /// `consumed_mask[i] == true` means event `i` must NOT be passed through to local egui.
    pub fn process_events(
        &mut self,
        events: &[Event],
        mapping: ResolvedKeyboardMapping,
        menu_open: bool,
        captured: bool,
        current_target: Option<ControlTarget>,
    ) -> (Vec<PipelineAction>, Vec<bool>) {
        let mut actions = Vec::new();
        let mut consumed = vec![false; events.len()];
        let mut frame_dedup = BTreeSet::new();
        let use_mac_map = mapping == ResolvedKeyboardMapping::MacToWindows;

        for (i, ev) in events.iter().enumerate() {
            match ev {
                Event::Key {
                    key,
                    physical_key,
                    pressed,
                    repeat,
                    modifiers,
                } => {
                    let phys = physical_key.unwrap_or(*key);

                    // Track physical Command press/release so we never emit it prematurely as Win.
                    if matches!(phys, Key::SuperLeft | Key::SuperRight) {
                        self.cmd_held = *pressed;
                        if use_mac_map && !menu_open && captured {
                            // Hold back Command in Mac mapping mode so it never leaks as Win key.
                            consumed[i] = true;
                            continue;
                        }
                    }

                    // 1. Explicit release (`⌃⌥⇧Esc`) always wins, even while a local menu is open.
                    if phys == Key::Escape
                        && modifiers.ctrl
                        && modifiers.alt
                        && modifiers.shift
                        && !modifiers.mac_cmd
                    {
                        if *pressed && !*repeat {
                            self.swallowed_keys.insert(phys);
                            self.modifiers.neutralize_for_operator(&mut actions);
                            self.cancel_ime_composition();
                            actions.push(PipelineAction::Operator(OperatorAction::ReleaseCapture));
                        }
                        consumed[i] = true;
                        continue;
                    }

                    // Swallow repeats & key-ups of previously consumed operator or shortcut keys.
                    if self.swallowed_keys.contains(&phys) {
                        if !*pressed {
                            self.swallowed_keys.remove(&phys);
                        }
                        consumed[i] = true;
                        continue;
                    }

                    // 2. Open local menu intercepts Esc to dismiss and blocks ordinary keys.
                    if menu_open {
                        if phys == Key::Escape && *pressed && !*repeat {
                            self.swallowed_keys.insert(phys);
                            actions.push(PipelineAction::DismissMenu);
                            consumed[i] = true;
                        }
                        continue;
                    }

                    // 3. Operator chords (`⌃⌥⇧ + key`, without Command).
                    if modifiers.ctrl && modifiers.alt && modifiers.shift && !modifiers.mac_cmd {
                        if let Some(op) = Self::match_operator(phys) {
                            if *pressed && !*repeat {
                                self.swallowed_keys.insert(phys);
                                self.modifiers.neutralize_for_operator(&mut actions);
                                actions.push(PipelineAction::Operator(op));
                            }
                            consumed[i] = true;
                            continue;
                        }
                    }

                    if !captured {
                        continue;
                    }

                    // 4. Mac-to-Windows editing shortcuts (never hijack physical Ctrl combos).
                    let cmd_active = modifiers.mac_cmd || self.cmd_held;
                    if use_mac_map && cmd_active && !modifiers.ctrl && !modifiers.alt {
                        if Self::is_local_reserved_cmd_combo(phys) {
                            // Leave for local macOS handling without forwarding anything remotely.
                            consumed[i] = false;
                            continue;
                        }
                        if *pressed {
                            match (phys, modifiers.shift) {
                                (Key::C, false) => {
                                    if !*repeat {
                                        self.swallowed_keys.insert(phys);
                                        self.emit_edit_gesture(
                                            GestureKind::Copy,
                                            &mut frame_dedup,
                                            &mut actions,
                                        );
                                    }
                                    consumed[i] = true;
                                    continue;
                                }
                                (Key::X, false) => {
                                    if !*repeat {
                                        self.swallowed_keys.insert(phys);
                                        self.emit_edit_gesture(
                                            GestureKind::Cut,
                                            &mut frame_dedup,
                                            &mut actions,
                                        );
                                    }
                                    consumed[i] = true;
                                    continue;
                                }
                                (Key::V, false) => {
                                    if !*repeat {
                                        self.swallowed_keys.insert(phys);
                                        self.emit_edit_gesture(
                                            GestureKind::Paste,
                                            &mut frame_dedup,
                                            &mut actions,
                                        );
                                    }
                                    consumed[i] = true;
                                    continue;
                                }
                                (Key::A | Key::S | Key::F | Key::Z, false) => {
                                    self.swallowed_keys.insert(phys);
                                    self.modifiers.emit_ctrl_tap(phys, false, &mut actions);
                                    consumed[i] = true;
                                    continue;
                                }
                                (Key::Z, true) => {
                                    self.swallowed_keys.insert(phys);
                                    self.modifiers.emit_ctrl_tap(Key::Y, true, &mut actions);
                                    consumed[i] = true;
                                    continue;
                                }
                                _ => {
                                    // Unlisted Command chords stay local; do not do global Cmd->Ctrl.
                                    consumed[i] = false;
                                    continue;
                                }
                            }
                        } else if !self.modifiers.is_remote_modifier_held(phys) {
                            // Never leak stray key-ups for unlisted local Cmd combos, but do let
                            // already-forwarded physical modifiers (e.g. Shift released during
                            // Cmd+Shift+Z) fall through to step 5 so they cannot stick remotely.
                            consumed[i] = false;
                            continue;
                        }
                    }

                    // 5. Ordinary key passthrough (including physical Ctrl+C/X/V, F11, bare Esc).
                    // During active IME composition, suppress non-modifier key-downs so raw pinyin
                    // letters never leak to the remote host; key-ups and modifiers still flow.
                    let is_modifier = matches!(
                        phys,
                        Key::ShiftLeft
                            | Key::ShiftRight
                            | Key::ControlLeft
                            | Key::ControlRight
                            | Key::AltLeft
                            | Key::AltRight
                            | Key::SuperLeft
                            | Key::SuperRight
                    );
                    if self.ime_target.is_some() && *pressed && !is_modifier {
                        consumed[i] = true;
                        continue;
                    }
                    if let Some(win) = input::win32_key(phys) {
                        let input_ev = InputEvent::KeyboardKey {
                            scancode: win.scancode,
                            vk_code: win.vk,
                            pressed: *pressed,
                            is_extended: win.extended,
                        };
                        self.modifiers.observe_remote(&input_ev);
                        actions.push(PipelineAction::RemoteInput(input_ev));
                        consumed[i] = true;
                    }
                }
                Event::Copy => {
                    if !menu_open && captured && use_mac_map {
                        self.emit_edit_gesture(GestureKind::Copy, &mut frame_dedup, &mut actions);
                        consumed[i] = true;
                    }
                }
                Event::Cut => {
                    if !menu_open && captured && use_mac_map {
                        self.emit_edit_gesture(GestureKind::Cut, &mut frame_dedup, &mut actions);
                        consumed[i] = true;
                    }
                }
                Event::Paste(_) => {
                    if !menu_open && captured {
                        if use_mac_map {
                            self.emit_edit_gesture(
                                GestureKind::Paste,
                                &mut frame_dedup,
                                &mut actions,
                            );
                        } else {
                            actions.push(PipelineAction::SmartPaste);
                        }
                        consumed[i] = true;
                    }
                }
                Event::Ime(ime_ev) => match ime_ev {
                    ImeEvent::Preedit { text, .. } => {
                        if !captured || menu_open {
                            continue;
                        }
                        if text.is_empty() {
                            self.ime_target = None;
                            self.ime_cancelled = false;
                        } else {
                            self.ime_target = current_target;
                            self.ime_cancelled = false;
                        }
                        // Candidate phase never emits characters remotely.
                        consumed[i] = true;
                    }
                    ImeEvent::Commit(text) => {
                        let valid_target =
                            self.ime_target.is_none() || self.ime_target == current_target;
                        if !self.ime_cancelled
                            && valid_target
                            && captured
                            && !menu_open
                            && !text.is_empty()
                        {
                            actions.push(PipelineAction::RemoteInput(InputEvent::UnicodeText {
                                text: text.clone(),
                            }));
                        }
                        self.ime_target = None;
                        self.ime_cancelled = false;
                        consumed[i] = captured;
                    }
                    #[allow(deprecated)]
                    ImeEvent::Disabled => {
                        self.cancel_ime_composition();
                    }
                    #[allow(deprecated)]
                    ImeEvent::Enabled => {
                        self.ime_cancelled = false;
                    }
                    ImeEvent::DeleteSurrounding { .. } => {
                        consumed[i] = captured && !menu_open;
                    }
                },
                Event::Text(_) => {
                    // Text events are intentionally suppressed; characters come from physical keys
                    // or IME Commit.
                    if captured && !menu_open {
                        consumed[i] = true;
                    }
                }
                _ => {}
            }
        }

        (actions, consumed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input_target::{SessionId, WindowInstance};

    fn cmd_mods(shift: bool) -> egui::Modifiers {
        egui::Modifiers {
            mac_cmd: true,
            command: true,
            shift,
            ..egui::Modifiers::NONE
        }
    }

    fn op_mods() -> egui::Modifiers {
        egui::Modifiers {
            ctrl: true,
            alt: true,
            shift: true,
            ..egui::Modifiers::NONE
        }
    }

    fn key_ev(key: Key, pressed: bool, repeat: bool, modifiers: egui::Modifiers) -> Event {
        Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat,
            modifiers,
        }
    }

    fn target(session: u64, display_id: u32) -> ControlTarget {
        ControlTarget {
            session: SessionId(session),
            window: WindowInstance::Main,
            display_id,
            binding_generation: 1,
        }
    }

    #[test]
    fn k1_cmd_shortcuts_dedup_semantic_pairs_and_preserve_user_ctrl() {
        let mut pipe = MacInputPipeline::new();
        let t = target(1, 0);

        // Paired Event::Copy + Cmd+C triggers exactly once.
        let (actions, _) = pipe.process_events(
            &[
                Event::Copy,
                key_ev(Key::C, true, false, cmd_mods(false)),
                key_ev(Key::C, false, false, cmd_mods(false)),
            ],
            ResolvedKeyboardMapping::MacToWindows,
            false,
            true,
            Some(t),
        );
        assert_eq!(
            actions
                .iter()
                .filter(|a| matches!(a, PipelineAction::RemoteCopyTriggered))
                .count(),
            1
        );
        assert_eq!(
            actions
                .iter()
                .filter(|a| matches!(a, PipelineAction::RemoteInput(_)))
                .count(),
            4
        );

        // Two consecutive real Cmd+V presses execute twice.
        let (a1, _) = pipe.process_events(
            &[
                key_ev(Key::V, true, false, cmd_mods(false)),
                key_ev(Key::V, false, false, cmd_mods(false)),
            ],
            ResolvedKeyboardMapping::MacToWindows,
            false,
            true,
            Some(t),
        );
        let (a2, _) = pipe.process_events(
            &[
                key_ev(Key::V, true, false, cmd_mods(false)),
                key_ev(Key::V, false, false, cmd_mods(false)),
            ],
            ResolvedKeyboardMapping::MacToWindows,
            false,
            true,
            Some(t),
        );
        assert_eq!(a1, vec![PipelineAction::SmartPaste]);
        assert_eq!(a2, vec![PipelineAction::SmartPaste]);

        // Cmd+Shift+Z emits Ctrl+Y without leaking Shift.
        let (redo, _) = pipe.process_events(
            &[
                key_ev(Key::ShiftLeft, true, false, egui::Modifiers::SHIFT),
                key_ev(Key::Z, true, false, cmd_mods(true)),
                key_ev(Key::Z, false, false, cmd_mods(true)),
            ],
            ResolvedKeyboardMapping::MacToWindows,
            false,
            true,
            Some(t),
        );
        assert!(redo.iter().any(|a| matches!(
            a,
            PipelineAction::RemoteInput(InputEvent::KeyboardKey {
                vk_code: 0x59,
                pressed: true,
                ..
            })
        )));

        // Physical Ctrl+V passes through raw and never emits SmartPaste.
        let (raw_ctrl_v, _) = pipe.process_events(
            &[
                key_ev(Key::ControlLeft, true, false, egui::Modifiers::CTRL),
                key_ev(Key::V, true, false, egui::Modifiers::CTRL),
                key_ev(Key::V, false, false, egui::Modifiers::CTRL),
                key_ev(Key::ControlLeft, false, false, egui::Modifiers::NONE),
            ],
            ResolvedKeyboardMapping::MacToWindows,
            false,
            true,
            Some(t),
        );
        assert!(!raw_ctrl_v.contains(&PipelineAction::SmartPaste));
        assert_eq!(raw_ctrl_v.len(), 4);
    }

    #[test]
    fn k2_k3_local_cmd_combos_stay_local_and_operator_chords_win() {
        let mut pipe = MacInputPipeline::new();
        let t = target(1, 0);

        for local_key in [Key::Tab, Key::Space, Key::Q, Key::H, Key::W] {
            let (actions, consumed) = pipe.process_events(
                &[
                    key_ev(Key::SuperLeft, true, false, cmd_mods(false)),
                    key_ev(local_key, true, false, cmd_mods(false)),
                    key_ev(local_key, false, false, cmd_mods(false)),
                    key_ev(Key::SuperLeft, false, false, egui::Modifiers::NONE),
                ],
                ResolvedKeyboardMapping::MacToWindows,
                false,
                true,
                Some(t),
            );
            assert!(
                actions.is_empty(),
                "Cmd+{local_key:?} must not leak remotely: {actions:?}"
            );
            assert!(
                !consumed[1],
                "Cmd+{local_key:?} must stay available locally"
            );
        }

        // Release chord wins even while a local menu is open.
        let (esc_actions, _) = pipe.process_events(
            &[
                key_ev(Key::Escape, true, false, op_mods()),
                key_ev(Key::Escape, false, false, egui::Modifiers::NONE),
            ],
            ResolvedKeyboardMapping::MacToWindows,
            true,
            true,
            Some(t),
        );
        assert_eq!(
            esc_actions,
            vec![PipelineAction::Operator(OperatorAction::ReleaseCapture)]
        );

        // Bare F11 passes through; bare Esc closes menu when open.
        let (f11, _) = pipe.process_events(
            &[key_ev(Key::F11, true, false, egui::Modifiers::NONE)],
            ResolvedKeyboardMapping::MacToWindows,
            false,
            true,
            Some(t),
        );
        assert!(matches!(
            f11.as_slice(),
            [PipelineAction::RemoteInput(InputEvent::KeyboardKey {
                vk_code: 0x7A,
                pressed: true,
                ..
            })]
        ));

        let (menu_esc, _) = pipe.process_events(
            &[key_ev(Key::Escape, true, false, egui::Modifiers::NONE)],
            ResolvedKeyboardMapping::MacToWindows,
            true,
            true,
            Some(t),
        );
        assert_eq!(menu_esc, vec![PipelineAction::DismissMenu]);
    }

    #[test]
    fn k4_ime_preedit_emits_nothing_and_cancel_or_target_switch_drops_late_commit() {
        let mut pipe = MacInputPipeline::new();
        let t1 = target(1, 0);
        let t2 = target(2, 0);

        let (pre, _) = pipe.process_events(
            &[Event::Ime(ImeEvent::Preedit {
                text: "nihao".into(),
                active_range_chars: None,
            })],
            ResolvedKeyboardMapping::MacToWindows,
            false,
            true,
            Some(t1),
        );
        assert!(pre.is_empty());

        let (commit_ok, _) = pipe.process_events(
            &[Event::Ime(ImeEvent::Commit("你好".into()))],
            ResolvedKeyboardMapping::MacToWindows,
            false,
            true,
            Some(t1),
        );
        assert_eq!(
            commit_ok,
            vec![PipelineAction::RemoteInput(InputEvent::UnicodeText {
                text: "你好".into()
            })]
        );

        // Cancelled composition drops late commit.
        let _ = pipe.process_events(
            &[Event::Ime(ImeEvent::Preedit {
                text: "zhong".into(),
                active_range_chars: None,
            })],
            ResolvedKeyboardMapping::MacToWindows,
            false,
            true,
            Some(t1),
        );
        pipe.cancel_ime_composition();
        let (late, _) = pipe.process_events(
            &[Event::Ime(ImeEvent::Commit("中".into()))],
            ResolvedKeyboardMapping::MacToWindows,
            false,
            true,
            Some(t1),
        );
        assert!(late.is_empty());

        // Switching target mid-composition drops commit intended for previous target.
        let _ = pipe.process_events(
            &[Event::Ime(ImeEvent::Preedit {
                text: "wen".into(),
                active_range_chars: None,
            })],
            ResolvedKeyboardMapping::MacToWindows,
            false,
            true,
            Some(t1),
        );
        let (cross_target, _) = pipe.process_events(
            &[Event::Ime(ImeEvent::Commit("文".into()))],
            ResolvedKeyboardMapping::MacToWindows,
            false,
            true,
            Some(t2),
        );
        assert!(cross_target.is_empty());
    }

    #[test]
    fn shift_released_during_cmd_shift_z_does_not_stick_remotely() {
        let mut pipe = MacInputPipeline::new();
        let t = target(1, 0);
        let (actions, consumed) = pipe.process_events(
            &[
                key_ev(Key::ShiftLeft, true, false, egui::Modifiers::SHIFT),
                key_ev(Key::SuperLeft, true, false, cmd_mods(true)),
                key_ev(Key::Z, true, false, cmd_mods(true)),
                key_ev(Key::ShiftLeft, false, false, cmd_mods(false)),
                key_ev(Key::Z, false, false, cmd_mods(false)),
                key_ev(Key::SuperLeft, false, false, egui::Modifiers::NONE),
            ],
            ResolvedKeyboardMapping::MacToWindows,
            false,
            true,
            Some(t),
        );
        assert!(
            consumed[3],
            "ShiftLeft release must be forwarded to release remote Shift"
        );
        assert!(
            matches!(
                actions.last(),
                Some(PipelineAction::RemoteInput(InputEvent::KeyboardKey {
                    vk_code: 0xA0,
                    pressed: false,
                    ..
                }))
            ),
            "expected trailing ShiftLeft release, got {actions:?}"
        );
        assert!(!pipe.modifiers.is_remote_modifier_held(Key::ShiftLeft));
    }

    #[test]
    fn consecutive_cmd_v_in_separate_frames_and_paired_paste_dedup() {
        let mut pipe = MacInputPipeline::new();
        let t = target(1, 0);

        // Same-frame Event::Paste + Cmd+V executes only once.
        let (paired, _) = pipe.process_events(
            &[
                Event::Paste("x".into()),
                key_ev(Key::V, true, false, cmd_mods(false)),
                key_ev(Key::V, false, false, cmd_mods(false)),
            ],
            ResolvedKeyboardMapping::MacToWindows,
            false,
            true,
            Some(t),
        );
        assert_eq!(paired, vec![PipelineAction::SmartPaste]);

        // Holding Cmd across two separate V presses in subsequent frames executes twice.
        let (first, _) = pipe.process_events(
            &[
                key_ev(Key::SuperLeft, true, false, cmd_mods(false)),
                key_ev(Key::V, true, false, cmd_mods(false)),
                key_ev(Key::V, false, false, cmd_mods(false)),
            ],
            ResolvedKeyboardMapping::MacToWindows,
            false,
            true,
            Some(t),
        );
        let (second, _) = pipe.process_events(
            &[
                key_ev(Key::V, true, false, cmd_mods(false)),
                key_ev(Key::V, false, false, cmd_mods(false)),
                key_ev(Key::SuperLeft, false, false, egui::Modifiers::NONE),
            ],
            ResolvedKeyboardMapping::MacToWindows,
            false,
            true,
            Some(t),
        );
        assert_eq!(first, vec![PipelineAction::SmartPaste]);
        assert_eq!(second, vec![PipelineAction::SmartPaste]);
    }

    #[test]
    fn ime_preedit_blocks_raw_letter_downs_and_restores_english_after_commit() {
        let mut pipe = MacInputPipeline::new();
        let t = target(1, 0);

        let (actions, consumed) = pipe.process_events(
            &[
                Event::Ime(ImeEvent::Preedit {
                    text: "ni".into(),
                    active_range_chars: None,
                }),
                key_ev(Key::N, true, false, egui::Modifiers::NONE),
                key_ev(Key::I, true, false, egui::Modifiers::NONE),
                Event::Ime(ImeEvent::Commit("你".into())),
                key_ev(Key::A, true, false, egui::Modifiers::NONE),
            ],
            ResolvedKeyboardMapping::MacToWindows,
            false,
            true,
            Some(t),
        );
        assert!(consumed[1] && consumed[2]);
        assert_eq!(
            actions,
            vec![
                PipelineAction::RemoteInput(InputEvent::UnicodeText { text: "你".into() }),
                PipelineAction::RemoteInput(InputEvent::KeyboardKey {
                    scancode: 0x1E,
                    vk_code: 0x41,
                    pressed: true,
                    is_extended: false,
                }),
            ]
        );
    }
}
