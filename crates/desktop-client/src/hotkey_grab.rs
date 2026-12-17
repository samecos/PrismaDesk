//! Client Low-Level System Chord Grabber (`WH_KEYBOARD_LL`) & Operator Shortcut Engine.
//!
//! While the PrismaDesk viewer or a native satellite window is foreground and input-captured
//! (the UI enables grabbing while the remote page has a captured or satellite session):
//! 1. Recognizes `Ctrl + Alt + Shift + <Key>` operator hotkeys (`OperatorHotkeyAction`) without
//!    leaking stuck modifiers to either the local OS or the remote host.
//! 2. Intercepts Windows-eaten system keys and chords (`VK_LWIN`, `VK_RWIN`, `Alt+Tab`, `Alt+Esc`,
//!    `Alt+Space`, `Ctrl+Alt+Tab`, `Win+D/E/R/L/Tab/Arrows/...`, `VK_SNAPSHOT`) by returning
//!    `LRESULT(1)` from `WH_KEYBOARD_LL` so local Windows does not pop the local Start Menu,
//!    Task View, Snipping Tool, or local `Alt+Tab` switcher, queuing exact scancode events
//!    (`GrabbedEvent::RemoteKey`) for the remote session(s).
//! 3. Automatically disengages (`grab_enabled = false`) and releases any held intercepted remote
//!    keys the instant another process takes foreground focus (`GetForegroundWindow()` PID check),
//!    or immediately when `OperatorHotkeyAction::ReleaseCapture` is triggered.
//!
//! Layout:
//! - `ChordDetector` is a pure, platform-independent state machine mapping physical key
//!   transitions to `GrabbedEvent`s and a `HookDisposition`; it is unit-tested on all
//!   platforms.
//! - On Windows, `win_hook::HookWorker` installs the `WH_KEYBOARD_LL` hook on a dedicated
//!   thread (`prisma-chord-grabber`) that pumps a Win32 message loop. The hook callback resolves
//!   its shared context from a process-global slot, drives the detector, and appends produced
//!   events to a queue capped at 1024 entries (the oldest entry is dropped when full).
//! - `SystemChordGrabber` is the public owner: it starts/stops the hook worker, exposes the
//!   shared grab flag (`SystemChordGrabber::grab_flag`) and lets the UI thread drain queued
//!   events. Only one active grabber is supported per process because the hook callback reads a
//!   single global context slot.
//! - On non-Windows targets only the pure state machine is compiled; `SystemChordGrabber`
//!   keeps its API but never installs a hook or queues events.

#![allow(dead_code)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::Mutex;

/// Magic `dwExtraInfo` stamped onto PrismaDesk host `SendInput` injections (`"PRISMAIN"`).
///
/// Holds the same value as the host's `PRISMA_INJECTED_MAGIC` (`host-win/src/privacy_curtain.rs`).
/// The client hook passes through events whose `dwExtraInfo` equals this value, as well as any
/// event flagged `LLKHF_INJECTED`, so same-machine loopback testing never recurses.
pub const PRISMA_INJECTED_MAGIC: usize = 0x5052_4953_4D41_494E;

/// Client-side operator control actions triggered by `Ctrl + Alt + Shift + <Key>`.
///
/// The grabber recognizes these chords while grabbing is enabled and this process owns the
/// foreground window; the desktop UI drains the emitted [`GrabbedEvent::OperatorAction`] values
/// and applies each action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OperatorHotkeyAction {
    /// `Ctrl + Alt + Shift + Escape` — release keyboard/mouse capture back to the local OS.
    ///
    /// The hook callback also clears the grab flag as soon as this action is produced, and the
    /// UI uncaptures sessions and releases held inputs.
    ReleaseCapture,
    /// `Ctrl + Alt + Shift + B` — toggle simultaneous hotkey/input broadcast across all
    /// screens/sessions.
    ToggleBroadcastAll,
    /// `Ctrl + Alt + Shift + P` — toggle remote Host Privacy Mode (`WDA_EXCLUDEFROMCAPTURE`
    /// curtains and physical input lockout on the host).
    TogglePrivacyMode,
    /// `Ctrl + Alt + Shift + C` — explicitly pull the remote host clipboard as plain text when
    /// the active session's clipboard policy is not `Disabled`.
    PullRemoteClipboard,
    /// `Ctrl + Alt + Shift + V` — explicitly push the local clipboard to the remote host.
    PushLocalClipboard,
    /// `Ctrl + Alt + Shift + M` — toggle `audio_enabled` for the active session and send the
    /// updated `AudioConfig` to the host.
    ToggleAudioMute,
    /// `Ctrl + Alt + Shift + W` — toggle native Win32 1:1 Flip-Model multi-screen satellite
    /// windows for the active session.
    ToggleNativeSatelliteWindows,
    /// `Ctrl + Alt + Shift + F` — toggle true borderless fullscreen for the main operator window.
    ///
    /// Bare `F11` is never intercepted so it continues to reach the remote host.
    ToggleFullscreen,
    /// `Ctrl + Alt + Shift + Delete` or `Ctrl + Alt + Shift + End` — send SAS `Ctrl+Alt+Del`
    /// to the target host.
    SendCtrlAltDel,
    /// `Ctrl + Alt + Shift + 1..=9` selects a single display slot; `0` selects the All Screens
    /// Wall layout and requests all displays.
    ///
    /// The value is the digit pressed (`VK_0..VK_9` minus `VK_0`). Slots beyond the active
    /// session's preferred display count are ignored by the UI.
    SelectDisplay(u8),
}

/// Event produced by [`ChordDetector`] / [`SystemChordGrabber`] and drained by the UI loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrabbedEvent {
    /// Operator control shortcut consumed locally.
    ///
    /// The payload is the recognized [`OperatorHotkeyAction`].
    OperatorAction(OperatorHotkeyAction),
    /// Intercepted system key/chord to forward directly to the remote session(s).
    RemoteKey {
        /// Set-1 scancode (`0..=0xFF`, or the synthesized `0x5B`/`0x5C`/`0x37` fallback used
        /// when the driver reports 0 for `VK_LWIN`/`VK_RWIN`/`VK_SNAPSHOT`).
        scancode: u16,
        /// Win32 virtual-key code; a swallowed key-up reuses the VK recorded on its key-down when
        /// one was recorded, otherwise it carries the release event's own VK.
        vk_code: u16,
        /// `true` for key-down and auto-repeat, `false` for key-up.
        pressed: bool,
        /// `true` when the event carried `LLKHF_EXTENDED` (e.g. right-hand modifiers, Windows
        /// keys).
        is_extended: bool,
    },
}

/// Disposition returned to the Win32 `WH_KEYBOARD_LL` hook procedure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookDisposition {
    /// Pass event to `CallNextHookEx`.
    PassThrough,
    /// Swallow event locally (`return LRESULT(1)`).
    Swallow,
}

// Win32 Virtual-Key constants used by the pure state machine on all platforms.
/// Win32 `VK_TAB` (`0x09`).
const VK_TAB_U16: u16 = 0x09;
/// Win32 `VK_ESCAPE` (`0x1B`).
const VK_ESCAPE_U16: u16 = 0x1B;
/// Win32 `VK_SPACE` (`0x20`).
const VK_SPACE_U16: u16 = 0x20;
/// Win32 `VK_END` (`0x23`), an operator trigger for `Ctrl+Alt+Del`.
const VK_END_U16: u16 = 0x23;
/// Win32 `VK_SNAPSHOT` (`0x2C`), PrintScreen.
const VK_SNAPSHOT_U16: u16 = 0x2C;
/// Win32 `VK_DELETE` (`0x2E`), an operator trigger for `Ctrl+Alt+Del`.
const VK_DELETE_U16: u16 = 0x2E;
/// Win32 `VK_0` (`0x30`), the start of the digit range used by `SelectDisplay`.
const VK_0_U16: u16 = 0x30;
/// Win32 `VK_9` (`0x39`), the end of the digit range used by `SelectDisplay`.
const VK_9_U16: u16 = 0x39;
/// Win32 `VK_B` (`0x42`).
const VK_B_U16: u16 = 0x42;
/// Win32 `VK_C` (`0x43`).
const VK_C_U16: u16 = 0x43;
/// Win32 `VK_F` (`0x46`), the operator trigger for main-window fullscreen.
const VK_F_U16: u16 = 0x46;
/// Win32 `VK_M` (`0x4D`).
const VK_M_U16: u16 = 0x4D;
/// Win32 `VK_P` (`0x50`).
const VK_P_U16: u16 = 0x50;
/// Win32 `VK_V` (`0x56`).
const VK_V_U16: u16 = 0x56;
/// Win32 `VK_W` (`0x57`).
const VK_W_U16: u16 = 0x57;
/// Win32 `VK_LWIN` (`0x5B`), left Windows key.
const VK_LWIN_U16: u16 = 0x5B;
/// Win32 `VK_RWIN` (`0x5C`), right Windows key.
const VK_RWIN_U16: u16 = 0x5C;
/// Win32 `VK_SHIFT` (`0x10`), generic Shift (left/right resolved from the scancode).
const VK_SHIFT_U16: u16 = 0x10;
/// Win32 `VK_CONTROL` (`0x11`), generic Control (left/right resolved from the extended flag).
const VK_CONTROL_U16: u16 = 0x11;
/// Win32 `VK_MENU` (`0x12`), generic Alt (left/right resolved from the extended flag).
const VK_MENU_U16: u16 = 0x12;
/// Win32 `VK_LSHIFT` (`0xA0`), left Shift.
const VK_LSHIFT_U16: u16 = 0xA0;
/// Win32 `VK_RSHIFT` (`0xA1`), right Shift.
const VK_RSHIFT_U16: u16 = 0xA1;
/// Win32 `VK_LCONTROL` (`0xA2`), left Control.
const VK_LCONTROL_U16: u16 = 0xA2;
/// Win32 `VK_RCONTROL` (`0xA3`), right Control.
const VK_RCONTROL_U16: u16 = 0xA3;
/// Win32 `VK_LMENU` (`0xA4`), left Alt.
const VK_LMENU_U16: u16 = 0xA4;
/// Win32 `VK_RMENU` (`0xA5`), right Alt.
const VK_RMENU_U16: u16 = 0xA5;

/// Identity of one physically held modifier key, retained so synthetic remote key-ups can
/// replay the exact scancode, virtual key and extended flag reported on key-down.
#[derive(Debug, Clone, Copy)]
struct HeldMod {
    /// Set-1 scancode reported on key-down.
    scancode: u16,
    /// Virtual-key code reported on key-down.
    vk_code: u16,
    /// Whether key-down carried `LLKHF_EXTENDED`.
    is_extended: bool,
}

/// Deterministic low-level chord & system-key interception state machine.
///
/// Feed physical key transitions through [`ChordDetector::on_key`] in hook order and collect
/// the resulting [`GrabbedEvent`]s; the returned [`HookDisposition`] tells a `WH_KEYBOARD_LL`
/// hook whether to swallow the event. The type performs no OS calls and is unit-tested on all
/// platforms.
#[derive(Debug, Default)]
pub struct ChordDetector {
    /// Currently held left Control key, if any.
    lctrl: Option<HeldMod>,
    /// Currently held right Control key, if any.
    rctrl: Option<HeldMod>,
    /// Currently held left Alt (Menu) key, if any.
    lalt: Option<HeldMod>,
    /// Currently held right Alt (Menu) key, if any.
    ralt: Option<HeldMod>,
    /// Currently held left Shift key, if any.
    lshift: Option<HeldMod>,
    /// Currently held right Shift key, if any.
    rshift: Option<HeldMod>,
    /// Currently held left Windows key, if any.
    lwin: Option<HeldMod>,
    /// Currently held right Windows key, if any.
    rwin: Option<HeldMod>,
    /// True once an `OperatorHotkeyAction` has already neutralized remote `Ctrl+Alt+Shift`
    /// modifiers during the current modifier hold, preventing duplicate synthetic releases on
    /// chained shortcuts (`Ctrl+Alt+Shift+1`, then `2`, etc.).
    remote_mods_neutralized: bool,
    /// Operator shortcut trigger VKs currently held down (repeats & key-ups are swallowed).
    swallowed_operator_vks: HashSet<u16>,
    /// System keys/chords whose key-down was swallowed and sent via `GrabbedEvent::RemoteKey`:
    /// maps `(scancode, is_extended) -> vk_code` so the matching key-up is always swallowed and
    /// forwarded cleanly even if `Win` or `Alt` was released first.
    swallowed_remote_keys: HashMap<(u16, bool), u16>,
}

impl ChordDetector {
    /// Creates a detector with no held modifiers and no swallowed keys.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if either left or right Control is currently held.
    pub fn ctrl_down(&self) -> bool {
        self.lctrl.is_some() || self.rctrl.is_some()
    }

    /// Returns `true` if either left or right Alt (Menu) is currently held.
    pub fn alt_down(&self) -> bool {
        self.lalt.is_some() || self.ralt.is_some()
    }

    /// Returns `true` if either left or right Shift is currently held.
    pub fn shift_down(&self) -> bool {
        self.lshift.is_some() || self.rshift.is_some()
    }

    /// Returns `true` if either left or right Windows key is currently held.
    pub fn win_down(&self) -> bool {
        self.lwin.is_some() || self.rwin.is_some()
    }

    /// Matches a non-modifier `vk_code` when `Ctrl + Alt + Shift` are all held (and `Win` is not).
    ///
    /// Maps `Escape`, `B`, `P`, `C`, `V`, `M`, `W`, `Delete`/`End` and the digit keys
    /// `0`..=`9` to their [`OperatorHotkeyAction`] and returns `None` for any other key or
    /// modifier combination. Pure function with no access to detector state.
    pub fn match_operator_chord(
        ctrl: bool,
        alt: bool,
        shift: bool,
        win: bool,
        vk_code: u16,
    ) -> Option<OperatorHotkeyAction> {
        if !(ctrl && alt && shift) || win {
            return None;
        }
        match vk_code {
            VK_ESCAPE_U16 => Some(OperatorHotkeyAction::ReleaseCapture),
            VK_B_U16 => Some(OperatorHotkeyAction::ToggleBroadcastAll),
            VK_P_U16 => Some(OperatorHotkeyAction::TogglePrivacyMode),
            VK_C_U16 => Some(OperatorHotkeyAction::PullRemoteClipboard),
            VK_V_U16 => Some(OperatorHotkeyAction::PushLocalClipboard),
            VK_F_U16 => Some(OperatorHotkeyAction::ToggleFullscreen),
            VK_M_U16 => Some(OperatorHotkeyAction::ToggleAudioMute),
            VK_W_U16 => Some(OperatorHotkeyAction::ToggleNativeSatelliteWindows),
            VK_DELETE_U16 | VK_END_U16 => Some(OperatorHotkeyAction::SendCtrlAltDel),
            vk @ VK_0_U16..=VK_9_U16 => Some(OperatorHotkeyAction::SelectDisplay((vk - VK_0_U16) as u8)),
            _ => None,
        }
    }

    /// Resets local modifier tracking on focus-loss / ungrab, returning explicit `RemoteKey`
    /// key-up events for currently held swallowed system keys (`VK_LWIN`, `VK_RWIN`, etc.)
    /// so the remote host never retains a stuck Windows/system key.
    ///
    /// One `RemoteKey { pressed: false }` is emitted per entry in `swallowed_remote_keys`,
    /// with non-Win chord keys released before `VK_LWIN`/`VK_RWIN` for clean remote chord
    /// teardown; the entire detector is then reset to its default empty state. Modifier keys
    /// already neutralized for an operator shortcut are not re-emitted here.
    pub fn reset_and_drain_held(&mut self) -> Vec<GrabbedEvent> {
        let mut out = Vec::new();
        let mut remaining: Vec<((u16, bool), u16)> = self.swallowed_remote_keys.drain().collect();
        // Release non-Win chord keys before Win keys for clean remote chord teardown.
        remaining.sort_by_key(|&((_, _), vk)| u8::from(vk == VK_LWIN_U16 || vk == VK_RWIN_U16));
        for ((scancode, is_extended), vk_code) in remaining {
            out.push(GrabbedEvent::RemoteKey {
                scancode,
                vk_code,
                pressed: false,
                is_extended,
            });
        }
        *self = Self::default();
        out
    }

    /// Processes one physical key transition from `WH_KEYBOARD_LL`.
    ///
    /// `scancode`, `vk_code`, `pressed` and `is_extended` describe the physical event; any
    /// resulting [`GrabbedEvent`]s are appended to `out` (never cleared) and the returned
    /// [`HookDisposition`] tells the hook whether to swallow the event.
    ///
    /// Processing order:
    /// 1. Updates physical modifier state from the event (both generic
    ///    `VK_SHIFT`/`VK_CONTROL`/`VK_MENU` and the left/right variants; right Shift is
    ///    detected by scancode `0x36`) and clears `remote_mods_neutralized` once
    ///    `Ctrl + Alt + Shift` are not all held.
    /// 2. Swallows repeats and key-ups of trigger keys already consumed as an
    ///    [`OperatorHotkeyAction`].
    /// 3. On key-up, emits a `RemoteKey { pressed: false }` and swallows the release when the
    ///    matching key-down was intercepted; `VK_LWIN`, `VK_RWIN` and `VK_SNAPSHOT` releases are
    ///    always forwarded and swallowed even when the key-down was not recorded. Other key-ups
    ///    pass through.
    /// 4. On key-down, matches `Ctrl + Alt + Shift + <Key>` operator chords first, swallows the
    ///    trigger key, emits one-time synthetic key-ups for held `Ctrl`/`Alt`/`Shift` modifiers
    ///    (so the remote side never keeps stuck modifiers), and emits the
    ///    [`GrabbedEvent::OperatorAction`].
    /// 5. Otherwise swallows system keys and chords (Windows keys, any chord while Win is held,
    ///    `Alt+Tab`, `Alt+Esc`, `Alt+Space`, `Ctrl+Alt+Tab`, `VK_SNAPSHOT`) and emits a
    ///    `RemoteKey { pressed: true }`, suppressing auto-repeat for the Windows keys
    ///    themselves.
    pub fn on_key(
        &mut self,
        scancode: u16,
        vk_code: u16,
        pressed: bool,
        is_extended: bool,
        out: &mut Vec<GrabbedEvent>,
    ) -> HookDisposition {
        let key_id = (scancode, is_extended);

        // 1. Update physical modifier state first.
        let mod_entry = pressed.then_some(HeldMod {
            scancode,
            vk_code,
            is_extended,
        });
        match vk_code {
            VK_LCONTROL_U16 => self.lctrl = mod_entry,
            VK_RCONTROL_U16 => self.rctrl = mod_entry,
            VK_CONTROL_U16 => {
                if is_extended {
                    self.rctrl = mod_entry;
                } else {
                    self.lctrl = mod_entry;
                }
            }
            VK_LMENU_U16 => self.lalt = mod_entry,
            VK_RMENU_U16 => self.ralt = mod_entry,
            VK_MENU_U16 => {
                if is_extended {
                    self.ralt = mod_entry;
                } else {
                    self.lalt = mod_entry;
                }
            }
            VK_LSHIFT_U16 => self.lshift = mod_entry,
            VK_RSHIFT_U16 => self.rshift = mod_entry,
            VK_SHIFT_U16 => {
                if scancode == 0x36 {
                    self.rshift = mod_entry;
                } else {
                    self.lshift = mod_entry;
                }
            }
            VK_LWIN_U16 => self.lwin = mod_entry,
            VK_RWIN_U16 => self.rwin = mod_entry,
            _ => {}
        }

        if !(self.ctrl_down() && self.alt_down() && self.shift_down()) {
            self.remote_mods_neutralized = false;
        }

        // 2. If this key was previously swallowed as an OperatorHotkeyAction trigger, swallow
        //    auto-repeats and the matching key-up without leaking any remote key event.
        if self.swallowed_operator_vks.contains(&vk_code) {
            if !pressed {
                self.swallowed_operator_vks.remove(&vk_code);
            }
            return HookDisposition::Swallow;
        }

        // 3. On key-up: if this key's press was swallowed and routed via `GrabbedEvent::RemoteKey`,
        //    always swallow its release and emit the matching `RemoteKey { pressed: false }`.
        if !pressed {
            if let Some(orig_vk) = self.swallowed_remote_keys.remove(&key_id) {
                out.push(GrabbedEvent::RemoteKey {
                    scancode,
                    vk_code: orig_vk,
                    pressed: false,
                    is_extended,
                });
                return HookDisposition::Swallow;
            }
            // Windows keys and PrintScreen releases are always swallowed and forwarded even when
            // the matching key-down was not recorded (for example when the release reports a
            // different or zero scancode).
            if vk_code == VK_LWIN_U16 || vk_code == VK_RWIN_U16 || vk_code == VK_SNAPSHOT_U16 {
                out.push(GrabbedEvent::RemoteKey {
                    scancode,
                    vk_code,
                    pressed: false,
                    is_extended,
                });
                return HookDisposition::Swallow;
            }
            return HookDisposition::PassThrough;
        }

        // 4. Key-down: check `OperatorHotkeyAction` (`Ctrl + Alt + Shift + <Key>`) FIRST!
        if let Some(action) = Self::match_operator_chord(
            self.ctrl_down(),
            self.alt_down(),
            self.shift_down(),
            self.win_down(),
            vk_code,
        ) {
            self.swallowed_operator_vks.insert(vk_code);
            // Neutralize any held Ctrl/Alt/Shift modifiers on the remote session so the remote OS
            // never keeps stuck modifiers (critical when `ReleaseCapture` immediately stops capture!).
            if !self.remote_mods_neutralized {
                self.remote_mods_neutralized = true;
                for m in [
                    self.lshift,
                    self.rshift,
                    self.lalt,
                    self.ralt,
                    self.lctrl,
                    self.rctrl,
                ]
                .into_iter()
                .flatten()
                {
                    out.push(GrabbedEvent::RemoteKey {
                        scancode: m.scancode,
                        vk_code: m.vk_code,
                        pressed: false,
                        is_extended: m.is_extended,
                    });
                }
            }
            out.push(GrabbedEvent::OperatorAction(action));
            return HookDisposition::Swallow;
        }

        // 5. Key-down: intercept Windows-eaten system keys & chords (`VK_LWIN`, `VK_RWIN`,
        //    any `Win + <Key>` chord, `Alt + Tab`, `Alt + Esc`, `Alt + Space`, `VK_SNAPSHOT`).
        let is_win_key = vk_code == VK_LWIN_U16 || vk_code == VK_RWIN_U16;
        let is_win_chord = self.win_down();
        let is_alt_system_chord = self.alt_down()
            && !self.ctrl_down()
            && matches!(vk_code, VK_TAB_U16 | VK_ESCAPE_U16 | VK_SPACE_U16);
        let is_ctrl_alt_tab = self.alt_down() && self.ctrl_down() && vk_code == VK_TAB_U16;
        let is_snapshot = vk_code == VK_SNAPSHOT_U16;

        if is_win_key || is_win_chord || is_alt_system_chord || is_ctrl_alt_tab || is_snapshot {
            let is_repeat = self.swallowed_remote_keys.contains_key(&key_id);
            self.swallowed_remote_keys.insert(key_id, vk_code);
            if !is_repeat || !is_win_key {
                out.push(GrabbedEvent::RemoteKey {
                    scancode,
                    vk_code,
                    pressed: true,
                    is_extended,
                });
            }
            return HookDisposition::Swallow;
        }

        HookDisposition::PassThrough
    }
}

/// State shared between the hook thread and the UI/grabber handle.
///
/// `grab_enabled` is the same `Arc<AtomicBool>` handed out by
/// [`SystemChordGrabber::grab_flag`] (stored with `Release`, loaded with `Acquire`). The
/// detector and event queue are guarded by `parking_lot::Mutex` so the hook callback can lock
/// them without poisoning; the queue holds at most 1024 entries, dropping the oldest first.
struct SharedGrabberContext {
    /// Shared enable flag; when `false` the hook passes every event through.
    grab_enabled: Arc<AtomicBool>,
    /// Process id captured at start; events are dropped when another process is foreground.
    our_pid: u32,
    /// Chord state machine driven by the hook thread.
    detector: Mutex<ChordDetector>,
    /// FIFO queue of events awaiting the UI thread (`drain_events` / `try_recv`).
    events: Mutex<VecDeque<GrabbedEvent>>,
}

impl SharedGrabberContext {
    /// Appends `batch` to the event queue, popping the oldest entry when the queue is full.
    fn push_events(&self, batch: impl IntoIterator<Item = GrabbedEvent>) {
        let mut q = self.events.lock();
        for ev in batch {
            if q.len() >= 1024 {
                q.pop_front();
            }
            q.push_back(ev);
        }
    }

    /// Disables grabbing, resets the detector and queues key-ups for any held swallowed keys.
    fn disable_and_flush_held(&self) {
        self.grab_enabled.store(false, Ordering::Release);
        let cleanup = self.detector.lock().reset_and_drain_held();
        if !cleanup.is_empty() {
            self.push_events(cleanup);
        }
    }
}

/// Windows `WH_KEYBOARD_LL` hook worker thread, hook callback and Win32 message loop.
#[cfg(windows)]
mod win_hook {
    use super::*;
    use std::sync::{OnceLock, mpsc};
    use std::thread::JoinHandle;
    use std::time::Duration;

    use tracing::warn;
    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId, HHOOK,
        KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_INJECTED, LLKHF_UP, MSG, PM_NOREMOVE, PeekMessageW,
        PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_KEYDOWN,
        WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_USER,
    };

    /// Process-global slot holding the active grabber context for the hook callback.
    ///
    /// `WH_KEYBOARD_LL` installs a plain function pointer without user data, so
    /// `ll_keyboard_proc` looks up the [`SharedGrabberContext`] here. The mutex is shared
    /// between the hook thread and any thread stopping the worker.
    static ACTIVE_GRABBER: OnceLock<Mutex<Option<Arc<SharedGrabberContext>>>> = OnceLock::new();

    /// Returns the lazily initialized global context slot.
    fn global_slot() -> &'static Mutex<Option<Arc<SharedGrabberContext>>> {
        ACTIVE_GRABBER.get_or_init(|| Mutex::new(None))
    }

    /// Owner of the dedicated `WH_KEYBOARD_LL` thread and its installed hook.
    ///
    /// Low-level hook callbacks are delivered through the installing thread's message queue, so
    /// the worker keeps that thread id and posts `WM_QUIT` to it in `stop`; the hook is
    /// unhooked on the hook thread itself before it exits.
    pub struct HookWorker {
        /// Thread id of the hook thread, used with `PostThreadMessageW(WM_QUIT)`; 0 after stop.
        hook_tid: u32,
        /// Shared context registered in `ACTIVE_GRABBER` while the hook is active.
        ctx: Arc<SharedGrabberContext>,
        /// Join handle of the hook thread; taken by `stop`.
        join: Option<JoinHandle<()>>,
    }

    impl HookWorker {
        /// Spawns the hook thread, installs `WH_KEYBOARD_LL`, and waits up to 3 seconds for
        /// the thread to report readiness.
        ///
        /// Registers `ctx` in the global slot before spawning. The thread creates its message
        /// queue before signalling readiness with its thread id, then pumps messages until
        /// `WM_QUIT` and unhooks the hook before exiting.
        ///
        /// # Errors
        ///
        /// Returns an error when the thread cannot be spawned, `SetWindowsHookExW` fails or
        /// returns a null hook, or the thread does not report readiness within 3 seconds. On
        /// failure the global slot is cleared; on timeout the spawned thread is not joined.
        pub fn start(ctx: Arc<SharedGrabberContext>) -> Result<Self, String> {
            *global_slot().lock() = Some(Arc::clone(&ctx));
            let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<u32, String>>(1);

            let join = std::thread::Builder::new()
                .name("prisma-chord-grabber".into())
                .spawn(move || {
                    // SAFETY: `GetCurrentThreadId` has no preconditions and cannot fail.
                    let tid = unsafe { GetCurrentThreadId() };
                    // Force Win32 message queue creation before signaling `ready_tx` so
                    // `PostThreadMessageW(WM_QUIT)` is guaranteed never to race on teardown.
                    // SAFETY: `dummy` is a valid `MSG` for the call; peeking for `WM_USER`
                    // with `PM_NOREMOVE` only forces the thread's message queue to exist.
                    unsafe {
                        let mut dummy = MSG::default();
                        let _ = PeekMessageW(
                            &mut dummy,
                            None,
                            WM_USER,
                            WM_USER,
                            PM_NOREMOVE,
                        );
                    }

                    // SAFETY: `None` requests the current executable module handle; a null
                    // result becomes a null `HINSTANCE` (allowed for an in-process hook).
                    let hmod = unsafe { GetModuleHandleW(None).unwrap_or_default() };
                    // SAFETY: `ll_keyboard_proc` is a valid `HOOKPROC` in this process and
                    // thread id 0 installs a low-level keyboard hook whose callbacks are
                    // dispatched to this thread's message loop.
                    let hhook: HHOOK = match unsafe {
                        SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), Some(hmod.into()), 0)
                    } {
                        Ok(h) if !h.0.is_null() => h,
                        Ok(_) => {
                            let _ = ready_tx
                                .send(Err("SetWindowsHookExW(WH_KEYBOARD_LL) returned null".into()));
                            return;
                        }
                        Err(e) => {
                            let _ = ready_tx
                                .send(Err(format!("SetWindowsHookExW(WH_KEYBOARD_LL) failed: {e}")));
                            return;
                        }
                    };

                    let _ = ready_tx.send(Ok(tid));

                    let mut msg = MSG::default();
                    // SAFETY: runs on the hook thread that installed `hhook`; `msg` is a valid
                    // `MSG` out-parameter and the loop exits when `GetMessageW` returns 0
                    // (`WM_QUIT`) or -1. The hook is removed on the same thread before exit.
                    unsafe {
                        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {}
                        if let Err(e) = UnhookWindowsHookEx(hhook) {
                            warn!(%e, "UnhookWindowsHookEx(WH_KEYBOARD_LL) failed");
                        }
                    }
                })
                .map_err(|e| format!("failed to spawn WH_KEYBOARD_LL thread: {e}"))?;

            match ready_rx.recv_timeout(Duration::from_secs(3)) {
                Ok(Ok(hook_tid)) => Ok(Self {
                    hook_tid,
                    ctx,
                    join: Some(join),
                }),
                Ok(Err(err)) => {
                    *global_slot().lock() = None;
                    let _ = join.join();
                    Err(err)
                }
                Err(e) => {
                    *global_slot().lock() = None;
                    Err(format!("WH_KEYBOARD_LL startup timeout: {e}"))
                }
            }
        }

        /// Disables grabbing, clears the global slot if it still points at this worker's
        /// context, posts `WM_QUIT` to the hook thread and joins it.
        ///
        /// Safe to call more than once.
        pub fn stop(&mut self) {
            self.ctx.disable_and_flush_held();
            {
                let mut slot = global_slot().lock();
                if slot
                    .as_ref()
                    .is_some_and(|active| Arc::ptr_eq(active, &self.ctx))
                {
                    *slot = None;
                }
            }
            if self.hook_tid != 0 {
                // SAFETY: posts `WM_QUIT` to the hook thread, whose message queue exists and
                // was created before readiness was signalled; a failed post is ignored.
                unsafe {
                    let _ = PostThreadMessageW(self.hook_tid, WM_QUIT, WPARAM(0), LPARAM(0));
                }
                self.hook_tid = 0;
            }
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    impl Drop for HookWorker {
        /// Stops the hook thread and clears the global slot before the worker is dropped.
        fn drop(&mut self) {
            self.stop();
        }
    }

    /// `WH_KEYBOARD_LL` hook callback executed on the hook worker thread.
    ///
    /// Passes events through (`CallNextHookEx`) when `code < 0`, `lparam` is null, no grabber
    /// context is installed, grabbing is disabled, the event was synthesized
    /// (`LLKHF_INJECTED` or `dwExtraInfo == PRISMA_INJECTED_MAGIC`), the foreground window
    /// does not belong to this process, or the message is not a key down/up message. On
    /// foreground loss the grab flag is cleared and held swallowed keys are flushed as key-ups
    /// before passing the event through.
    ///
    /// Foreground key events are mapped to [`ChordDetector::on_key`] inputs (falling back to
    /// fixed scancodes for `VK_LWIN`/`VK_RWIN`/`VK_SNAPSHOT` when the driver reports 0),
    /// the produced events are appended to the shared queue, and the event is swallowed
    /// (`LRESULT(1)`) when the detector returns [`HookDisposition::Swallow`]. Producing
    /// [`OperatorHotkeyAction::ReleaseCapture`] also clears the grab flag on the hook thread.
    ///
    /// # Safety
    ///
    /// Must only be called by the `WH_KEYBOARD_LL` infrastructure with `code >= 0` and, for
    /// action notifications, a valid `lparam` pointing to a `KBDLLHOOKSTRUCT` for the duration
    /// of the call.
    unsafe extern "system" fn ll_keyboard_proc(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if code < 0 || lparam.0 == 0 {
            return CallNextHookEx(None, code, wparam, lparam);
        }

        let maybe_ctx = global_slot().lock().clone();
        let Some(ctx) = maybe_ctx else {
            return CallNextHookEx(None, code, wparam, lparam);
        };

        if !ctx.grab_enabled.load(Ordering::Acquire) {
            return CallNextHookEx(None, code, wparam, lparam);
        }

        // SAFETY: `lparam` points to a `KBDLLHOOKSTRUCT` owned by the hook infrastructure and
        // valid for this callback (`code < 0` and null `lparam` were rejected above).
        let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        // Never intercept synthetic SendInput events injected by PrismaDesk Host on the same PC!
        if (kb.flags.0 & LLKHF_INJECTED.0) != 0 || kb.dwExtraInfo == PRISMA_INJECTED_MAGIC {
            return CallNextHookEx(None, code, wparam, lparam);
        }

        // Verify foreground HWND still belongs to this PrismaDesk client process; if another local
        // application took focus, immediately disable grab and release any held remote system keys.
        let fg = GetForegroundWindow();
        let mut fg_pid = 0u32;
        if !fg.0.is_null() {
            GetWindowThreadProcessId(fg, Some(&mut fg_pid));
        }
        if fg_pid != ctx.our_pid {
            ctx.disable_and_flush_held();
            return CallNextHookEx(None, code, wparam, lparam);
        }

        let msg = wparam.0 as u32;
        let is_key_msg = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP);
        if !is_key_msg {
            return CallNextHookEx(None, code, wparam, lparam);
        }

        let pressed = (kb.flags.0 & LLKHF_UP.0) == 0 && (msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN);
        let is_extended = (kb.flags.0 & LLKHF_EXTENDED.0) != 0;
        let vk_code = (kb.vkCode & 0xFFFF) as u16;
        let mut scancode = (kb.scanCode & 0xFF) as u16;
        // Some drivers and synthetic events report a zero scancode; synthesize the standard
        // Set-1 scancode for the keys this grabber intercepts.
        if scancode == 0 {
            scancode = match vk_code {
                VK_LWIN_U16 => 0x5B,
                VK_RWIN_U16 => 0x5C,
                VK_SNAPSHOT_U16 => 0x37,
                _ => 0,
            };
        }

        let mut produced = Vec::new();
        let disp = ctx
            .detector
            .lock()
            .on_key(scancode, vk_code, pressed, is_extended, &mut produced);

        // If the operator pressed `Ctrl + Alt + Shift + Escape` (`ReleaseCapture`), immediately
        // disarm the grabber flag on the hook thread too.
        if produced
            .iter()
            .any(|e| matches!(e, GrabbedEvent::OperatorAction(OperatorHotkeyAction::ReleaseCapture)))
        {
            ctx.grab_enabled.store(false, Ordering::Release);
        }

        if !produced.is_empty() {
            ctx.push_events(produced);
        }

        match disp {
            HookDisposition::Swallow => LRESULT(1),
            HookDisposition::PassThrough => CallNextHookEx(None, code, wparam, lparam),
        }
    }
}

/// Low-level system keyboard chord grabber (`WH_KEYBOARD_LL` on Windows, portable stub elsewhere).
///
/// Created with [`SystemChordGrabber::start`], which installs the hook with grabbing disabled;
/// callers enable it with [`SystemChordGrabber::set_grab_enabled`] (the desktop UI does so
/// while a remote session is input-captured) and drain events from the UI thread with
/// [`SystemChordGrabber::drain_events`]. Dropping the grabber stops the hook worker and
/// flushes held remote keys.
///
/// Only one grabber should be active per process: the hook callback resolves its context from
/// a single process-global slot.
pub struct SystemChordGrabber {
    /// Shared state between this handle, the UI and the hook thread.
    ctx: Arc<SharedGrabberContext>,
    /// Hook worker thread owner on Windows; absent on other targets.
    #[cfg(windows)]
    worker: Option<win_hook::HookWorker>,
}

impl SystemChordGrabber {
    /// Starts the grabber with grabbing initially disabled (`grab_enabled = false`).
    ///
    /// On Windows this spawns the dedicated hook thread and installs `WH_KEYBOARD_LL`; on
    /// other targets it only allocates the shared context.
    ///
    /// # Errors
    ///
    /// On Windows, returns an error when the hook thread cannot be spawned,
    /// `SetWindowsHookExW` fails, or the hook thread does not become ready within 3 seconds.
    pub fn start() -> Result<Self, String> {
        let ctx = Arc::new(SharedGrabberContext {
            grab_enabled: Arc::new(AtomicBool::new(false)),
            our_pid: std::process::id(),
            detector: Mutex::new(ChordDetector::new()),
            events: Mutex::new(VecDeque::with_capacity(64)),
        });

        #[cfg(windows)]
        let worker = Some(win_hook::HookWorker::start(Arc::clone(&ctx))?);

        Ok(Self {
            ctx,
            #[cfg(windows)]
            worker,
        })
    }

    /// Returns the shared atomic grab flag (`true` = intercept chords when foreground).
    ///
    /// Enabling or disabling the flag takes effect immediately for the hook callback, and the
    /// hook callback itself clears it on foreground loss or `ReleaseCapture`.
    pub fn grab_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.ctx.grab_enabled)
    }

    /// Enables or disables system chord grabbing. Disabling flushes any held intercepted keys.
    ///
    /// Disabling clears the flag and queues key-up events for any swallowed keys still held so
    /// the remote side does not keep them stuck.
    pub fn set_grab_enabled(&self, enabled: bool) {
        if enabled {
            self.ctx.grab_enabled.store(true, Ordering::Release);
        } else {
            self.ctx.disable_and_flush_held();
        }
    }

    /// Returns whether grabbing is currently enabled.
    pub fn is_grab_enabled(&self) -> bool {
        self.ctx.grab_enabled.load(Ordering::Acquire)
    }

    /// Pops the next queued [`GrabbedEvent`] in FIFO order, if any.
    pub fn try_recv(&self) -> Option<GrabbedEvent> {
        self.ctx.events.lock().pop_front()
    }

    /// Drains all currently queued [`GrabbedEvent`]s in FIFO order, leaving the queue empty.
    pub fn drain_events(&self) -> Vec<GrabbedEvent> {
        self.ctx.events.lock().drain(..).collect()
    }

    /// Disables grabbing, flushes held keys, and stops and joins the Windows hook thread.
    ///
    /// Safe to call more than once.
    pub fn stop(&mut self) {
        self.ctx.disable_and_flush_held();
        #[cfg(windows)]
        if let Some(mut worker) = self.worker.take() {
            worker.stop();
        }
    }
}

impl Drop for SystemChordGrabber {
    /// Stops grabbing and joins the hook thread before the grabber is dropped.
    fn drop(&mut self) {
        self.stop();
    }
}

/// Unit tests for the pure [`ChordDetector`] state machine and the live Windows hook lifecycle.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operator_hotkey_detector_recognizes_all_shortcuts_without_leaking_stuck_modifiers() {
        let cases: &[(u16, u16, bool, OperatorHotkeyAction)] = &[
            (0x01, VK_ESCAPE_U16, false, OperatorHotkeyAction::ReleaseCapture),
            (0x30, VK_B_U16, false, OperatorHotkeyAction::ToggleBroadcastAll),
            (0x19, VK_P_U16, false, OperatorHotkeyAction::TogglePrivacyMode),
            (0x2E, VK_C_U16, false, OperatorHotkeyAction::PullRemoteClipboard),
            (0x2F, VK_V_U16, false, OperatorHotkeyAction::PushLocalClipboard),
            (0x32, VK_M_U16, false, OperatorHotkeyAction::ToggleAudioMute),
            (
                0x11,
                VK_W_U16,
                false,
                OperatorHotkeyAction::ToggleNativeSatelliteWindows,
            ),
            (0x21, VK_F_U16, false, OperatorHotkeyAction::ToggleFullscreen),
            (0x53, VK_DELETE_U16, true, OperatorHotkeyAction::SendCtrlAltDel),
            (0x4F, VK_END_U16, true, OperatorHotkeyAction::SendCtrlAltDel),
            (0x0B, VK_0_U16, false, OperatorHotkeyAction::SelectDisplay(0)),
            (0x02, VK_0_U16 + 1, false, OperatorHotkeyAction::SelectDisplay(1)),
            (0x05, VK_0_U16 + 4, false, OperatorHotkeyAction::SelectDisplay(4)),
            (0x0A, VK_9_U16, false, OperatorHotkeyAction::SelectDisplay(9)),
        ];

        for &(sc, vk, ext, expected_action) in cases {
            let mut det = ChordDetector::new();
            let mut out = Vec::new();

            // Press Ctrl + Alt + Shift: pass through to OS so local Windows modifier state stays coherent
            assert_eq!(
                det.on_key(0x1D, VK_LCONTROL_U16, true, false, &mut out),
                HookDisposition::PassThrough
            );
            assert_eq!(
                det.on_key(0x38, VK_LMENU_U16, true, false, &mut out),
                HookDisposition::PassThrough
            );
            assert_eq!(
                det.on_key(0x2A, VK_LSHIFT_U16, true, false, &mut out),
                HookDisposition::PassThrough
            );
            assert!(out.is_empty());

            // Press trigger key: swallowed locally, emits remote modifier releases + OperatorAction!
            assert_eq!(
                det.on_key(sc, vk, true, ext, &mut out),
                HookDisposition::Swallow
            );
            assert!(
                out.contains(&GrabbedEvent::OperatorAction(expected_action)),
                "missing {expected_action:?} in {out:?}"
            );
            // Verify all 3 remote modifiers (LShift, LAlt, LCtrl) received explicit pressed=false
            // neutralizations so remote host never gets stuck Ctrl+Alt+Shift!
            for mod_vk in [VK_LSHIFT_U16, VK_LMENU_U16, VK_LCONTROL_U16] {
                assert!(
                    out.iter().any(|e| matches!(
                        e,
                        GrabbedEvent::RemoteKey {
                            vk_code,
                            pressed: false,
                            ..
                        } if *vk_code == mod_vk
                    )),
                    "expected remote modifier {mod_vk:#x} release before {expected_action:?}, got {out:?}"
                );
            }
            // Verify trigger key itself never leaked as a RemoteKey
            assert!(
                !out.iter().any(|e| matches!(e, GrabbedEvent::RemoteKey { vk_code, .. } if *vk_code == vk)),
                "operator trigger key {vk:#x} must not leak as RemoteKey"
            );

            // Trigger key-up is also swallowed cleanly without emitting stray RemoteKey
            out.clear();
            assert_eq!(
                det.on_key(sc, vk, false, ext, &mut out),
                HookDisposition::Swallow
            );
            assert!(out.is_empty());

            // Modifier key-ups pass through cleanly to local OS so local Windows has zero stuck modifiers!
            assert_eq!(
                det.on_key(0x2A, VK_LSHIFT_U16, false, false, &mut out),
                HookDisposition::PassThrough
            );
            assert_eq!(
                det.on_key(0x38, VK_LMENU_U16, false, false, &mut out),
                HookDisposition::PassThrough
            );
            assert_eq!(
                det.on_key(0x1D, VK_LCONTROL_U16, false, false, &mut out),
                HookDisposition::PassThrough
            );
            assert!(!det.ctrl_down() && !det.alt_down() && !det.shift_down());
        }
    }

    #[test]
    fn bare_f11_is_forwarded_to_remote_and_never_hijacked_for_local_fullscreen() {
        let mut det = ChordDetector::new();
        let mut out = Vec::new();

        // VK_F11 (0x7A), Set-1 scancode 0x57: without Ctrl+Alt+Shift it must pass straight
        // through to the remote host instead of toggling local fullscreen.
        assert_eq!(
            det.on_key(0x57, 0x7A, true, false, &mut out),
            HookDisposition::PassThrough
        );
        assert!(out.is_empty(), "bare F11 must not be swallowed/queued: {out:?}");
        assert_eq!(
            det.on_key(0x57, 0x7A, false, false, &mut out),
            HookDisposition::PassThrough
        );
        assert!(out.is_empty());
        assert!(!det.swallowed_operator_vks.contains(&0x7A));
    }

    #[test]
    fn system_chords_win_key_alt_tab_and_printscreen_are_swallowed_and_forwarded_cleanly() {
        let mut det = ChordDetector::new();
        let mut out = Vec::new();

        // Win + D (even when LWin is released BEFORE D!)
        assert_eq!(
            det.on_key(0x5B, VK_LWIN_U16, true, true, &mut out),
            HookDisposition::Swallow
        );
        assert_eq!(
            det.on_key(0x20, 0x44, true, false, &mut out),
            HookDisposition::Swallow
        );
        // Release LWin first, then D: BOTH releases must be swallowed and forwarded!
        assert_eq!(
            det.on_key(0x5B, VK_LWIN_U16, false, true, &mut out),
            HookDisposition::Swallow
        );
        assert_eq!(
            det.on_key(0x20, 0x44, false, false, &mut out),
            HookDisposition::Swallow
        );
        assert_eq!(
            out,
            vec![
                GrabbedEvent::RemoteKey {
                    scancode: 0x5B,
                    vk_code: VK_LWIN_U16,
                    pressed: true,
                    is_extended: true
                },
                GrabbedEvent::RemoteKey {
                    scancode: 0x20,
                    vk_code: 0x44,
                    pressed: true,
                    is_extended: false
                },
                GrabbedEvent::RemoteKey {
                    scancode: 0x5B,
                    vk_code: VK_LWIN_U16,
                    pressed: false,
                    is_extended: true
                },
                GrabbedEvent::RemoteKey {
                    scancode: 0x20,
                    vk_code: 0x44,
                    pressed: false,
                    is_extended: false
                },
            ]
        );

        // Alt + Tab + PrintScreen
        out.clear();
        assert_eq!(
            det.on_key(0x38, VK_LMENU_U16, true, false, &mut out),
            HookDisposition::PassThrough
        );
        assert_eq!(
            det.on_key(0x0F, VK_TAB_U16, true, false, &mut out),
            HookDisposition::Swallow
        );
        assert_eq!(
            det.on_key(0x0F, VK_TAB_U16, false, false, &mut out),
            HookDisposition::Swallow
        );
        assert_eq!(
            det.on_key(0x38, VK_LMENU_U16, false, false, &mut out),
            HookDisposition::PassThrough
        );
        assert_eq!(
            det.on_key(0x37, VK_SNAPSHOT_U16, true, true, &mut out),
            HookDisposition::Swallow
        );
        assert_eq!(
            det.on_key(0x37, VK_SNAPSHOT_U16, false, true, &mut out),
            HookDisposition::Swallow
        );
        assert_eq!(out.len(), 4);
    }

    #[cfg(windows)]
    #[test]
    fn live_win32_system_chord_grabber_installs_and_unhooks_cleanly() {
        let mut grabber = SystemChordGrabber::start().expect("install WH_KEYBOARD_LL hook");
        assert!(!grabber.is_grab_enabled());
        grabber.set_grab_enabled(true);
        assert!(grabber.is_grab_enabled());
        grabber.set_grab_enabled(false);
        assert!(!grabber.is_grab_enabled());
        grabber.stop();
    }
}
