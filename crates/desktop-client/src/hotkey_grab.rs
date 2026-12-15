//! Client Low-Level System Chord Grabber (`WH_KEYBOARD_LL`) & Operator Shortcut Engine.
//!
//! While the PrismaDesk viewer or a native satellite window is foreground AND input-captured:
//! 1. Recognizes `Ctrl + Alt + Shift + <Key>` operator hotkeys (`OperatorHotkeyAction`) without
//!    leaking stuck modifiers to either the local OS or the remote host.
//! 2. Intercepts Windows-eaten system keys and chords (`VK_LWIN`, `VK_RWIN`, `Alt+Tab`, `Alt+Esc`,
//!    `Alt+Space`, `Win+D/E/R/L/Tab/Arrows/...`, `VK_SNAPSHOT`) by returning `LRESULT(1)` from
//!    `WH_KEYBOARD_LL` so local Windows does not pop the local Start Menu, Task View, Snipping
//!    Tool, or local `Alt+Tab` switcher, queuing exact scancode events (`GrabbedEvent::RemoteKey`)
//!    for the remote session(s).
//! 3. Automatically disengages (`grab_enabled = false`) and releases any held intercepted remote
//!    keys the instant another process takes foreground focus (`GetForegroundWindow()` PID check).

#![allow(dead_code)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::Mutex;

/// Magic `dwExtraInfo` stamped onto PrismaDesk host `SendInput` injections (`"PRISMAIN"`).
/// Ignored by the client hook so same-machine loopback testing never recurses.
pub const PRISMA_INJECTED_MAGIC: usize = 0x5052_4953_4D41_494E;

/// Client-side operator control actions triggered by `Ctrl + Alt + Shift + <Key>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OperatorHotkeyAction {
    /// `Ctrl + Alt + Shift + Escape` — release keyboard/mouse capture back to local OS.
    ReleaseCapture,
    /// `Ctrl + Alt + Shift + B` — toggle simultaneous hotkey/input broadcast across all screens/sessions.
    ToggleBroadcastAll,
    /// `Ctrl + Alt + Shift + P` — toggle remote Host Privacy Mode (`WDA_EXCLUDEFROMCAPTURE` curtains).
    TogglePrivacyMode,
    /// `Ctrl + Alt + Shift + C` — explicitly pull remote host clipboard.
    PullRemoteClipboard,
    /// `Ctrl + Alt + Shift + V` — explicitly push local clipboard to remote host.
    PushLocalClipboard,
    /// `Ctrl + Alt + Shift + M` — toggle client audio output mute.
    ToggleAudioMute,
    /// `Ctrl + Alt + Shift + W` — toggle native Win32 1:1 Flip-Model multi-screen satellite windows.
    ToggleNativeSatelliteWindows,
    /// `Ctrl + Alt + Shift + Delete` or `Ctrl + Alt + Shift + End` — send SAS `Ctrl+Alt+Del` to host.
    SendCtrlAltDel,
    /// `Ctrl + Alt + Shift + 1..=9` (`0` = All Screens Wall).
    SelectDisplay(u8),
}

/// Event produced by [`ChordDetector`] / [`SystemChordGrabber`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrabbedEvent {
    /// Operator control shortcut consumed locally.
    OperatorAction(OperatorHotkeyAction),
    /// Intercepted system key/chord to forward directly to the remote session(s).
    RemoteKey {
        scancode: u16,
        vk_code: u16,
        pressed: bool,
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
const VK_TAB_U16: u16 = 0x09;
const VK_ESCAPE_U16: u16 = 0x1B;
const VK_SPACE_U16: u16 = 0x20;
const VK_END_U16: u16 = 0x23;
const VK_SNAPSHOT_U16: u16 = 0x2C;
const VK_DELETE_U16: u16 = 0x2E;
const VK_0_U16: u16 = 0x30;
const VK_9_U16: u16 = 0x39;
const VK_B_U16: u16 = 0x42;
const VK_C_U16: u16 = 0x43;
const VK_M_U16: u16 = 0x4D;
const VK_P_U16: u16 = 0x50;
const VK_V_U16: u16 = 0x56;
const VK_W_U16: u16 = 0x57;
const VK_LWIN_U16: u16 = 0x5B;
const VK_RWIN_U16: u16 = 0x5C;
const VK_SHIFT_U16: u16 = 0x10;
const VK_CONTROL_U16: u16 = 0x11;
const VK_MENU_U16: u16 = 0x12;
const VK_LSHIFT_U16: u16 = 0xA0;
const VK_RSHIFT_U16: u16 = 0xA1;
const VK_LCONTROL_U16: u16 = 0xA2;
const VK_RCONTROL_U16: u16 = 0xA3;
const VK_LMENU_U16: u16 = 0xA4;
const VK_RMENU_U16: u16 = 0xA5;

#[derive(Debug, Clone, Copy)]
struct HeldMod {
    scancode: u16,
    vk_code: u16,
    is_extended: bool,
}

/// Deterministic low-level chord & system-key interception state machine.
#[derive(Debug, Default)]
pub struct ChordDetector {
    lctrl: Option<HeldMod>,
    rctrl: Option<HeldMod>,
    lalt: Option<HeldMod>,
    ralt: Option<HeldMod>,
    lshift: Option<HeldMod>,
    rshift: Option<HeldMod>,
    lwin: Option<HeldMod>,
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
    pub fn new() -> Self {
        Self::default()
    }

    pub fn ctrl_down(&self) -> bool {
        self.lctrl.is_some() || self.rctrl.is_some()
    }

    pub fn alt_down(&self) -> bool {
        self.lalt.is_some() || self.ralt.is_some()
    }

    pub fn shift_down(&self) -> bool {
        self.lshift.is_some() || self.rshift.is_some()
    }

    pub fn win_down(&self) -> bool {
        self.lwin.is_some() || self.rwin.is_some()
    }

    /// Matches a non-modifier `vk_code` when `Ctrl + Alt + Shift` are all held (and `Win` is not).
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
            VK_M_U16 => Some(OperatorHotkeyAction::ToggleAudioMute),
            VK_W_U16 => Some(OperatorHotkeyAction::ToggleNativeSatelliteWindows),
            VK_DELETE_U16 | VK_END_U16 => Some(OperatorHotkeyAction::SendCtrlAltDel),
            vk @ VK_0_U16..=VK_9_U16 => Some(OperatorHotkeyAction::SelectDisplay((vk - VK_0_U16) as u8)),
            _ => None,
        }
    }

    /// Resets local modifier tracking on focus-loss / ungrab, returning explicit `RemoteKey`
    /// key-up events for any currently held swallowed system keys (`VK_LWIN`, `VK_RWIN`, etc.)
    /// so the remote host never retains a stuck Windows/system key.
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

    /// Processes one physical key transition from `WH_KEYBOARD_LL`, appending any resulting
    /// [`GrabbedEvent`]s into `out` and returning whether the OS hook should swallow the event.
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
            // Also check by VK if driver reported scancode 0 on synthetic release.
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

struct SharedGrabberContext {
    grab_enabled: Arc<AtomicBool>,
    our_pid: u32,
    detector: Mutex<ChordDetector>,
    events: Mutex<VecDeque<GrabbedEvent>>,
}

impl SharedGrabberContext {
    fn push_events(&self, batch: impl IntoIterator<Item = GrabbedEvent>) {
        let mut q = self.events.lock();
        for ev in batch {
            if q.len() >= 1024 {
                q.pop_front();
            }
            q.push_back(ev);
        }
    }

    fn disable_and_flush_held(&self) {
        self.grab_enabled.store(false, Ordering::Release);
        let cleanup = self.detector.lock().reset_and_drain_held();
        if !cleanup.is_empty() {
            self.push_events(cleanup);
        }
    }
}

#[cfg(windows)]
mod win_hook {
    use super::*;
    use std::ptr;
    use std::sync::{OnceLock, mpsc};
    use std::thread::JoinHandle;
    use std::time::Duration;

    use tracing::warn;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId, HHOOK,
        KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_INJECTED, LLKHF_UP, MSG, PM_NOREMOVE, PeekMessageW,
        PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_KEYDOWN,
        WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_USER,
    };

    static ACTIVE_GRABBER: OnceLock<Mutex<Option<Arc<SharedGrabberContext>>>> = OnceLock::new();

    fn global_slot() -> &'static Mutex<Option<Arc<SharedGrabberContext>>> {
        ACTIVE_GRABBER.get_or_init(|| Mutex::new(None))
    }

    pub struct HookWorker {
        hook_tid: u32,
        ctx: Arc<SharedGrabberContext>,
        join: Option<JoinHandle<()>>,
    }

    impl HookWorker {
        pub fn start(ctx: Arc<SharedGrabberContext>) -> Result<Self, String> {
            *global_slot().lock() = Some(Arc::clone(&ctx));
            let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<u32, String>>(1);

            let join = std::thread::Builder::new()
                .name("prisma-chord-grabber".into())
                .spawn(move || {
                    let tid = unsafe { GetCurrentThreadId() };
                    // Force Win32 message queue creation before signaling `ready_tx` so
                    // `PostThreadMessageW(WM_QUIT)` is guaranteed never to race on teardown.
                    unsafe {
                        let mut dummy = MSG::default();
                        let _ = PeekMessageW(
                            &mut dummy,
                            HWND(ptr::null_mut()),
                            WM_USER,
                            WM_USER,
                            PM_NOREMOVE,
                        );
                    }

                    let hmod = unsafe { GetModuleHandleW(None).unwrap_or_default() };
                    let hhook: HHOOK = match unsafe {
                        SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), hmod, 0)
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
                    unsafe {
                        while GetMessageW(&mut msg, HWND(ptr::null_mut()), 0, 0).0 > 0 {}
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
        fn drop(&mut self) {
            self.stop();
        }
    }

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
pub struct SystemChordGrabber {
    ctx: Arc<SharedGrabberContext>,
    #[cfg(windows)]
    worker: Option<win_hook::HookWorker>,
}

impl SystemChordGrabber {
    /// Starts the dedicated low-level keyboard hook thread with `grab_enabled = false`.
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
    pub fn grab_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.ctx.grab_enabled)
    }

    /// Enables or disables system chord grabbing. Disabling flushes any held intercepted keys.
    pub fn set_grab_enabled(&self, enabled: bool) {
        if enabled {
            self.ctx.grab_enabled.store(true, Ordering::Release);
        } else {
            self.ctx.disable_and_flush_held();
        }
    }

    pub fn is_grab_enabled(&self) -> bool {
        self.ctx.grab_enabled.load(Ordering::Acquire)
    }

    /// Pops the next queued [`GrabbedEvent`], if any.
    pub fn try_recv(&self) -> Option<GrabbedEvent> {
        self.ctx.events.lock().pop_front()
    }

    /// Drains all currently queued [`GrabbedEvent`]s in FIFO order.
    pub fn drain_events(&self) -> Vec<GrabbedEvent> {
        self.ctx.events.lock().drain(..).collect()
    }

    pub fn stop(&mut self) {
        self.ctx.disable_and_flush_held();
        #[cfg(windows)]
        if let Some(mut worker) = self.worker.take() {
            worker.stop();
        }
    }
}

impl Drop for SystemChordGrabber {
    fn drop(&mut self) {
        self.stop();
    }
}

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
