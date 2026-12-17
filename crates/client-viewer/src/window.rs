//! Minimal Win32 GDI window that paints the newest decoded BGRA frame and forwards mouse and
//! keyboard input to the host.
//!
//! The window is created and pumped on one thread and owns no background thread. It
//! letterboxes the picture to preserve aspect ratio and uses the same `content_rect` mapping
//! for painting and pointer coordinates, so a click lands on the pixel it shows. Key
//! messages are consumed instead of reaching `DefWindowProc`, so local shortcuts do not fire
//! as a side effect; `InputTracker` suppresses injected echoes when the viewer shares a
//! desktop with the host.

use std::collections::BTreeSet;
use std::ffi::c_void;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use prismadesk_proto::{InputEvent, MouseButton};
use windows::Win32::Foundation::{
    GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLACKNESS, BeginPaint, DIB_RGB_COLORS, EndPaint,
    GetMonitorInfoW, HALFTONE, HBRUSH, InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromWindow, PAINTSTRUCT, PatBlt, RGBQUAD, SRCCOPY, SetBrushOrgEx, SetStretchBltMode,
    StretchDIBits, UpdateWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, ReleaseCapture, SetCapture, SetFocus,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW,
    DestroyWindow, DispatchMessageW, GWL_STYLE, GWLP_USERDATA, GetClientRect, GetSystemMetrics,
    GetWindowLongPtrW, GetWindowPlacement, GetWindowRect, HICON, IDC_ARROW, LoadCursorW, MSG,
    PM_REMOVE, PeekMessageW, PostQuitMessage, RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN, SW_SHOW,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER,
    SetWindowLongPtrW, SetWindowPlacement, SetWindowPos, ShowWindow, TranslateMessage,
    WINDOW_EX_STYLE, WINDOWPLACEMENT, WM_CAPTURECHANGED, WM_DESTROY, WM_KEYDOWN, WM_KEYUP,
    WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCCREATE, WM_PAINT, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP,
    WM_SIZE, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSEXW,
    WS_OVERLAPPEDWINDOW, WS_POPUP, WS_VISIBLE,
};
use windows::core::{PCWSTR, w};

use crate::decoder::DecodedFrame;

/// Virtual-key code for `Q`, used with Ctrl and Shift to quit locally.
const VK_Q: u16 = 0x51;
/// Virtual-key code for `F`, used with Ctrl, Alt and Shift to toggle local fullscreen.
const VK_F: u16 = 0x46;
/// Virtual-key code for the generic Alt key.
const VK_MENU: u16 = 0x12;
/// Virtual-key code for the generic Shift key.
const VK_SHIFT: u16 = 0x10;
/// Virtual-key code for the generic Control key.
const VK_CONTROL: u16 = 0x11;
/// Virtual-key code for the left Shift key.
const VK_LSHIFT: u16 = 0xA0;
/// Virtual-key code for the right Shift key.
const VK_RSHIFT: u16 = 0xA1;
/// Virtual-key code for the left Control key.
const VK_LCONTROL: u16 = 0xA2;
/// Virtual-key code for the right Control key.
const VK_RCONTROL: u16 = 0xA3;
/// Wheel delta units in one notch (`WM_MOUSEWHEEL` high word).
const WHEEL_DELTA: i32 = 120;
/// Low-word wParam value identifying the first extra mouse button (`XBUTTON1`).
const XBUTTON1: u16 = 0x0001;
/// Low-word wParam value identifying the second extra mouse button (`XBUTTON2`).
const XBUTTON2: u16 = 0x0002;

/// Where forwarded input goes: the live client session in the viewer, a no-op in tests.
pub type InputSink = Arc<dyn Fn(Vec<InputEvent>) + Send + Sync>;

/// A keyboard key as Windows reports it in `WM_KEYDOWN` / `WM_KEYUP`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct KeyId {
    /// Scan code from lParam bits 16..23.
    scancode: u16,
    /// Virtual-key code from `wParam`.
    vk: u16,
    /// Extended-key flag from lParam bit 24.
    extended: bool,
}

/// Reads the key identity and the auto-repeat flag out of a key message.
fn key_from_message(wparam: WPARAM, lparam: LPARAM) -> (KeyId, bool) {
    // lParam bits 16..23 hold the scan code, bit 24 the extended-key flag and bit 30 the
    // previous key state (set on auto-repeat).
    let raw = lparam.0 as u32;
    let key = KeyId {
        scancode: ((raw >> 16) & 0xFF) as u16,
        vk: wparam.0 as u16,
        extended: (raw >> 24) & 1 == 1,
    };
    (key, (raw >> 30) & 1 == 1)
}

/// Signed client-area coordinates carried by a mouse message.
fn lparam_point(lparam: LPARAM) -> (i32, i32) {
    // Low word is signed x, high word is signed y.
    let raw = lparam.0 as u32;
    (
        (raw & 0xFFFF) as i16 as i32,
        ((raw >> 16) & 0xFFFF) as i16 as i32,
    )
}

/// Wheel movement in notches (one notch is `WHEEL_DELTA`).
fn wheel_notches(wparam: WPARAM) -> f32 {
    // High word is a signed wheel delta measured in WHEEL_DELTA units.
    (((wparam.0 >> 16) & 0xFFFF) as i16 as i32) as f32 / WHEEL_DELTA as f32
}

/// Returns the [`MouseButton`] for a button message, or `None` for other messages and
/// unknown X-button ids.
fn button_from_message(msg: u32, wparam: WPARAM) -> Option<MouseButton> {
    match msg {
        WM_LBUTTONDOWN | WM_LBUTTONUP => Some(MouseButton::Left),
        WM_RBUTTONDOWN | WM_RBUTTONUP => Some(MouseButton::Right),
        WM_MBUTTONDOWN | WM_MBUTTONUP => Some(MouseButton::Middle),
        WM_XBUTTONDOWN | WM_XBUTTONUP => match (wparam.0 & 0xFFFF) as u16 {
            XBUTTON1 => Some(MouseButton::Back),
            XBUTTON2 => Some(MouseButton::Forward),
            _ => None,
        },
        _ => None,
    }
}

/// Returns `true` when `msg` is a button-down message.
fn is_button_down(msg: u32) -> bool {
    matches!(
        msg,
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
    )
}

/// Returns the bit in [`InputTracker`]'s button mask that represents `button`.
fn button_bit(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 1,
        MouseButton::Right => 2,
        MouseButton::Middle => 4,
        MouseButton::Back => 8,
        MouseButton::Forward => 16,
    }
}

/// Every supported mouse button, used to expand a held-button bit mask back into events.
const ALL_BUTTONS: [MouseButton; 5] = [
    MouseButton::Left,
    MouseButton::Right,
    MouseButton::Middle,
    MouseButton::Back,
    MouseButton::Forward,
];

/// Which keys and mouse buttons the viewer believes are held on the host.
///
/// It exists to break an echo loop: when the viewer runs on the same desktop as the host, an
/// injected key or click can land on the viewer's own window and come straight back. A press
/// for something already held (that is not an OS auto-repeat) and a release for something not
/// held are therefore dropped instead of being forwarded again.
#[derive(Default)]
struct InputTracker {
    /// Keys currently believed to be held on the host.
    keys: BTreeSet<KeyId>,
    /// Bit mask (from [`button_bit`]) of mouse buttons believed to be held.
    buttons: u8,
}

impl InputTracker {
    /// Returns `true` when the key-down should be forwarded.
    fn key_down(&mut self, key: KeyId, is_repeat: bool) -> bool {
        if self.keys.contains(&key) && !is_repeat {
            return false;
        }
        self.keys.insert(key);
        true
    }

    /// Returns `true` when the key-up should be forwarded.
    fn key_up(&mut self, key: KeyId) -> bool {
        self.keys.remove(&key)
    }

    /// Returns `true` when the button-down should be forwarded.
    fn button_down(&mut self, button: MouseButton) -> bool {
        let bit = button_bit(button);
        if self.buttons & bit != 0 {
            return false;
        }
        self.buttons |= bit;
        true
    }

    /// Returns `true` when the button-up should be forwarded.
    fn button_up(&mut self, button: MouseButton) -> bool {
        let bit = button_bit(button);
        if self.buttons & bit == 0 {
            return false;
        }
        self.buttons &= !bit;
        true
    }

    /// Forgets the mouse buttons held and returns them as a bit mask.
    fn take_buttons(&mut self) -> u8 {
        let buttons = self.buttons;
        self.buttons = 0;
        buttons
    }

    /// Forgets everything held and returns the keys and buttons that need a release.
    fn take_held(&mut self) -> (Vec<KeyId>, u8) {
        let keys = self.keys.iter().copied().collect();
        let buttons = self.buttons;
        self.keys.clear();
        self.buttons = 0;
        (keys, buttons)
    }
}

/// Returns mouse-button release events for every button set in `mask`.
fn released_buttons(surface_id: u64, mask: u8) -> Vec<InputEvent> {
    ALL_BUTTONS
        .into_iter()
        .filter(|button| mask & button_bit(*button) != 0)
        .map(|button| InputEvent::MouseButton {
            surface_id,
            button,
            pressed: false,
        })
        .collect()
}

/// Decision for an `F` key event evaluated against the Ctrl+Alt+Shift+F fullscreen hotkey.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FullscreenHotkeyAction {
    /// Let the key go through the normal tracker and remote-forwarding path.
    Forward,
    /// Swallow the key and toggle local borderless fullscreen.
    Toggle,
    /// Swallow the key without toggling (auto-repeat or matching release).
    Swallow,
}

/// Decides how an `F` key event interacts with the local fullscreen hotkey.
///
/// Only `F` with Ctrl+Alt+Shift held becomes a local toggle; every other key (including bare
/// `F11`) returns [`FullscreenHotkeyAction::Forward`] so the remote host receives it. Once a
/// toggle press is swallowed, `hotkey_down` keeps the matching release swallowed even if the
/// modifiers are released first.
fn fullscreen_hotkey_action(
    key: KeyId,
    pressed: bool,
    is_repeat: bool,
    modifiers_down: bool,
    hotkey_down: &mut bool,
) -> FullscreenHotkeyAction {
    if key.vk != VK_F {
        return FullscreenHotkeyAction::Forward;
    }
    // While the chord's initial press is still held, swallow every repeat and the matching
    // release even if modifiers were released first, so the remote never sees an orphan F down.
    if *hotkey_down {
        if !pressed {
            *hotkey_down = false;
        }
        return FullscreenHotkeyAction::Swallow;
    }
    if !pressed {
        return FullscreenHotkeyAction::Forward;
    }
    if !modifiers_down {
        return FullscreenHotkeyAction::Forward;
    }
    *hotkey_down = true;
    if is_repeat {
        FullscreenHotkeyAction::Swallow
    } else {
        FullscreenHotkeyAction::Toggle
    }
}

/// Returns `true` when Ctrl, Alt and Shift are all held right now.
///
/// Reads modifier state with `GetAsyncKeyState` instead of relying on modifier messages seen so
/// far, so the chord works even if a modifier was pressed before the viewer had focus.
fn fullscreen_modifiers_down() -> bool {
    // SAFETY: `GetAsyncKeyState` takes a virtual-key code and has no pointer preconditions.
    unsafe {
        let down = |vk: u16| (GetAsyncKeyState(i32::from(vk)) as u16 & 0x8000) != 0;
        down(VK_CONTROL) && down(VK_MENU) && down(VK_SHIFT)
    }
}

/// Letterboxed rectangle `(x, y, width, height)` that shows a `src_width` x `src_height`
/// picture inside a `client_width` x `client_height` area without distortion. Painting and
/// pointer mapping both use it, so a click lands where the picture shows it.
///
/// The rectangle is centered and at least 1 pixel wide and high.
fn content_rect(
    client_width: i32,
    client_height: i32,
    src_width: u32,
    src_height: u32,
) -> (i32, i32, i32, i32) {
    let scale = (client_width as f64 / src_width.max(1) as f64)
        .min(client_height as f64 / src_height.max(1) as f64);
    let width = (((src_width as f64) * scale).round() as i32).max(1);
    let height = (((src_height as f64) * scale).round() as i32).max(1);
    (
        (client_width - width) / 2,
        (client_height - height) / 2,
        width,
        height,
    )
}

/// Normalized `[0.0, 1.0]` position of a client-area point inside `rect`, clamped to it.
///
/// Points in a letterbox bar or outside the window (while the mouse is captured) clamp to
/// the nearest edge of the picture.
fn normalize_in_rect(x: i32, y: i32, rect: (i32, i32, i32, i32)) -> (f32, f32) {
    let (rect_x, rect_y, width, height) = rect;
    let norm_x = (x - rect_x) as f32 / width.max(1) as f32;
    let norm_y = (y - rect_y) as f32 / height.max(1) as f32;
    (norm_x.clamp(0.0, 1.0), norm_y.clamp(0.0, 1.0))
}

/// A resizable window showing one remote display and sending input to it. Closing it (the
/// close button or Ctrl+Shift+Q) ends the viewer.
pub struct ViewerWindow {
    /// Handle of the registered Win32 window.
    hwnd: HWND,
    /// State reachable from the window procedure through `GWLP_USERDATA`.
    state: Box<WindowState>,
}

/// Per-window state shared between the public methods and the window procedure.
struct WindowState {
    /// Most recent decoded frame, painted on `WM_PAINT`.
    frame: Option<DecodedFrame>,
    /// Callback that forwards batches of input events to the session.
    sink: InputSink,
    /// Host surface that receives pointer input (the display ID).
    surface_id: u64,
    /// Newest pointer position, sent once per message-pump pass instead of per move message.
    pending_pointer: Option<(f32, f32)>,
    /// Keys and buttons believed to be held, used to drop echo events.
    tracker: InputTracker,
    /// Whether Control is currently held locally.
    ctrl_down: bool,
    /// Whether Shift is currently held locally.
    shift_down: bool,
    /// Whether the window is currently in borderless fullscreen.
    fullscreen: bool,
    /// Window placement saved when entering fullscreen, restored when leaving.
    saved_placement: WINDOWPLACEMENT,
    /// Original `GWL_STYLE` saved when entering fullscreen, restored when leaving.
    saved_style: isize,
    /// Set while the Ctrl+Alt+Shift+F chord is held so its F release is swallowed too.
    fullscreen_hotkey_down: bool,
    /// Presses and releases that came back from the host's own injection and were dropped.
    echoes_dropped: u64,
}

impl WindowState {
    /// Sends input events as one batch, so the host applies them back to back.
    fn send(&self, events: Vec<InputEvent>) {
        if !events.is_empty() {
            (self.sink)(events);
        }
    }

    /// Takes the queued pointer position as an event, if there is one.
    fn take_pointer(&mut self) -> Option<InputEvent> {
        self.pending_pointer
            .take()
            .map(|(norm_x, norm_y)| InputEvent::MouseMoveAbsolute {
                surface_id: self.surface_id,
                norm_x,
                norm_y,
            })
    }

    /// Sends the newest pointer position, if any. Must run before a click or wheel event so
    /// the host moves the pointer before it acts.
    fn flush_pointer(&mut self) {
        if let Some(event) = self.take_pointer() {
            self.send(vec![event]);
        }
    }

    /// Maps a mouse message's client coordinates to normalized `[0, 1]` coordinates inside
    /// the letterboxed picture; returns `None` until the first frame is known.
    fn pointer_norm(&self, hwnd: HWND, lparam: LPARAM) -> Option<(f32, f32)> {
        let frame = self.frame.as_ref()?;
        let (x, y) = lparam_point(lparam);
        let mut client = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: `hwnd` is a live window handle owned by the viewer and `client` is a valid
        // writable RECT.
        unsafe {
            let _ = GetClientRect(hwnd, &mut client);
        }
        let rect = content_rect(
            client.right - client.left,
            client.bottom - client.top,
            frame.width,
            frame.height,
        );
        Some(normalize_in_rect(x, y, rect))
    }

    /// Handles a mouse-button message, dropping echoes and sending the queued pointer
    /// position in the same batch as the button event; updates mouse capture and focus.
    fn on_button(&mut self, hwnd: HWND, button: MouseButton, pressed: bool) {
        let forward = if pressed {
            self.tracker.button_down(button)
        } else {
            self.tracker.button_up(button)
        };
        if !forward {
            self.echoes_dropped += 1;
            return;
        }
        // The pointer move and the button travel together, so the host moves the pointer and
        // clicks before anything else can move it in between.
        let mut events: Vec<InputEvent> = self.take_pointer().into_iter().collect();
        events.push(InputEvent::MouseButton {
            surface_id: self.surface_id,
            button,
            pressed,
        });
        self.send(events);
        // SAFETY: `hwnd` is the live viewer window and these input/capture calls run on the
        // UI thread that owns it.
        unsafe {
            if pressed {
                // Keep receiving moves while a button is held, and take keyboard focus.
                SetCapture(hwnd);
                let _ = SetFocus(Some(hwnd));
            } else if self.tracker.buttons == 0 {
                let _ = ReleaseCapture();
            }
        }
    }

    /// Sends any queued pointer position together with a wheel event in notch units.
    fn on_wheel(&mut self, delta_x: f32, delta_y: f32) {
        let mut events: Vec<InputEvent> = self.take_pointer().into_iter().collect();
        events.push(InputEvent::MouseWheel {
            surface_id: self.surface_id,
            delta_x,
            delta_y,
            is_pixel_precise: false,
        });
        self.send(events);
    }

    /// Updates modifier state, handles Ctrl+Shift+Q as a local quit, filters echoes and
    /// forwards other keys with their scan code, virtual key and extended flag.
    fn on_key(&mut self, hwnd: HWND, wparam: WPARAM, lparam: LPARAM, pressed: bool) {
        let (key, is_repeat) = key_from_message(wparam, lparam);
        match key.vk {
            VK_SHIFT | VK_LSHIFT | VK_RSHIFT => self.shift_down = pressed,
            VK_CONTROL | VK_LCONTROL | VK_RCONTROL => self.ctrl_down = pressed,
            _ => {}
        }
        // Ctrl+Alt+Shift+F toggles local borderless fullscreen. Both the press and its matching
        // release are consumed so the remote host never sees the F key; bare F11 and every other
        // key keep going through the normal scancode path below.
        if key.vk == VK_F {
            let modifiers = pressed && fullscreen_modifiers_down();
            match fullscreen_hotkey_action(
                key,
                pressed,
                is_repeat,
                modifiers,
                &mut self.fullscreen_hotkey_down,
            ) {
                FullscreenHotkeyAction::Forward => {}
                FullscreenHotkeyAction::Toggle => {
                    toggle_fullscreen(hwnd, self);
                    return;
                }
                FullscreenHotkeyAction::Swallow => return,
            }
        }
        if pressed && key.vk == VK_Q && self.ctrl_down && self.shift_down {
            // Local quit. WM_DESTROY releases Ctrl and Shift on the host.
            // SAFETY: `hwnd` is the live viewer window and this runs on its owning thread.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return;
        }
        let forward = if pressed {
            self.tracker.key_down(key, is_repeat)
        } else {
            self.tracker.key_up(key)
        };
        if forward {
            self.send(vec![InputEvent::KeyboardKey {
                scancode: key.scancode,
                vk_code: key.vk,
                pressed,
                is_extended: key.extended,
            }]);
        } else {
            self.echoes_dropped += 1;
        }
    }

    /// Releases the mouse buttons still held, for example after the window lost mouse capture.
    /// Keys are left alone: the window may still have keyboard focus.
    fn release_buttons(&mut self) {
        let buttons = self.tracker.take_buttons();
        self.send(released_buttons(self.surface_id, buttons));
    }

    /// Releases everything still held so the host is not left with a stuck key or button.
    fn release_all(&mut self) {
        self.pending_pointer = None;
        let (keys, buttons) = self.tracker.take_held();
        let mut events: Vec<InputEvent> = keys
            .into_iter()
            .map(|key| InputEvent::KeyboardKey {
                scancode: key.scancode,
                vk_code: key.vk,
                pressed: false,
                is_extended: key.extended,
            })
            .collect();
        events.extend(released_buttons(self.surface_id, buttons));
        self.send(events);
        self.ctrl_down = false;
        self.shift_down = false;
        self.fullscreen_hotkey_down = false;
    }
}

/// Toggles borderless fullscreen covering the monitor the window is currently on.
///
/// Entering fullscreen saves the placement and `GWL_STYLE`, swaps `WS_OVERLAPPEDWINDOW` for
/// `WS_POPUP | WS_VISIBLE` and stretches the window over the monitor's `rcMonitor` rectangle;
/// leaving restores the saved style and placement and forces a frame recalculation.
fn toggle_fullscreen(hwnd: HWND, state: &mut WindowState) {
    // SAFETY: all calls operate on this thread's live `hwnd` and stack structs whose
    // `length`/`cbSize` fields are initialized before use; coordinates are virtual-screen pixels.
    unsafe {
        if !state.fullscreen {
            state.saved_placement.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
            if GetWindowPlacement(hwnd, &mut state.saved_placement).is_err() {
                return;
            }
            let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut monitor = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(hmon, &mut monitor).as_bool() {
                let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
                state.saved_style = style;
                let fullscreen_style =
                    ((style as u32) & !WS_OVERLAPPEDWINDOW.0) | WS_POPUP.0 | WS_VISIBLE.0;
                SetWindowLongPtrW(hwnd, GWL_STYLE, fullscreen_style as isize);
                // Cover the monitor's full `rcMonitor` rectangle; `SWP_FRAMECHANGED` makes
                // Windows recalculate the client area for the new borderless style.
                let rect = monitor.rcMonitor;
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    rect.left,
                    rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    SWP_FRAMECHANGED | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_NOACTIVATE,
                );
                state.fullscreen = true;
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        } else {
            SetWindowLongPtrW(hwnd, GWL_STYLE, state.saved_style);
            let _ = SetWindowPlacement(hwnd, &state.saved_placement);
            // `SetWindowPlacement` restores position/size for the restored style; this pass
            // forces the non-client frame to recalculate without moving or resizing again.
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE
                    | SWP_NOSIZE
                    | SWP_NOZORDER
                    | SWP_NOOWNERZORDER
                    | SWP_FRAMECHANGED
                    | SWP_NOACTIVATE,
            );
            state.fullscreen = false;
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }
}

impl ViewerWindow {
    /// Creates the window sized for a `src_width` x `src_height` picture, scaled down to fit
    /// the screen. Must be called on the thread that pumps the messages.
    ///
    /// The outer window is centered on the primary screen and shown immediately.
    ///
    /// # Errors
    ///
    /// Returns an error if the arrow cursor cannot be loaded, the window class cannot be
    /// registered, or `CreateWindowExW` fails.
    pub fn create(
        title: &str,
        src_width: u32,
        src_height: u32,
        sink: InputSink,
        surface_id: u64,
    ) -> Result<Self> {
        // SAFETY: plain Win32 calls on the calling thread. `state` outlives the window because
        // `Drop` destroys the window before the Box is freed.
        unsafe {
            // Opt into per-monitor v2 DPI awareness so Windows does not bitmap-scale the
            // window; failure (for example when it is already set) is ignored.
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let hmodule = GetModuleHandleW(None).context("GetModuleHandleW")?;
            let hinstance = HINSTANCE(hmodule.0);
            let class_name = w!("PrismaDeskViewerWindow");
            let window_class = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: HICON::default(),
                hCursor: LoadCursorW(None, IDC_ARROW).context("LoadCursorW")?,
                // No background brush: the picture covers the whole client area, so there is
                // nothing to erase and no flicker.
                hbrBackground: HBRUSH::default(),
                lpszMenuName: PCWSTR::null(),
                lpszClassName: class_name,
                hIconSm: HICON::default(),
            };
            if RegisterClassExW(&window_class) == 0 {
                bail!("RegisterClassExW failed: {:?}", GetLastError());
            }

            let (client_width, client_height) = fit_client_size(src_width, src_height);
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: client_width,
                bottom: client_height,
            };
            let _ = AdjustWindowRectEx(
                &mut rect,
                WS_OVERLAPPEDWINDOW,
                false,
                WINDOW_EX_STYLE::default(),
            );
            let outer_width = rect.right - rect.left;
            let outer_height = rect.bottom - rect.top;
            // Center the outer window on the primary screen.
            let x = ((GetSystemMetrics(SM_CXSCREEN) - outer_width) / 2).max(0);
            let y = ((GetSystemMetrics(SM_CYSCREEN) - outer_height) / 2).max(0);

            let title: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
            let mut state = Box::new(WindowState {
                frame: None,
                sink,
                surface_id,
                pending_pointer: None,
                tracker: InputTracker::default(),
                ctrl_down: false,
                shift_down: false,
                fullscreen: false,
                saved_placement: WINDOWPLACEMENT {
                    length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                    ..Default::default()
                },
                saved_style: (WS_OVERLAPPEDWINDOW | WS_VISIBLE).0 as isize,
                fullscreen_hotkey_down: false,
                echoes_dropped: 0,
            });
            let state_ptr: *mut WindowState = &mut *state;
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class_name,
                PCWSTR(title.as_ptr()),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                x,
                y,
                outer_width,
                outer_height,
                None,
                None,
                Some(hinstance),
                Some(state_ptr as *const c_void),
            )
            .context("CreateWindowExW")?;
            if hwnd.0.is_null() {
                bail!("CreateWindowExW returned a null window");
            }
            // WS_VISIBLE already shows the window, but a parent that started this process
            // hidden (scheduled task, hidden shell) makes that first show a no-op.
            let _ = ShowWindow(hwnd, SW_SHOW);
            Ok(Self { hwnd, state })
        }
    }

    /// Window rectangle `(left, top, right, bottom)` in screen pixels.
    pub fn window_rect(&self) -> (i32, i32, i32, i32) {
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: `self.hwnd` is a live window handle and `rect` is a valid writable RECT.
        unsafe {
            let _ = GetWindowRect(self.hwnd, &mut rect);
        }
        (rect.left, rect.top, rect.right, rect.bottom)
    }

    /// Presses and releases that came back from the host's own injection and were dropped.
    pub fn echoes_dropped(&self) -> u64 {
        self.state.echoes_dropped
    }

    /// Toggles borderless fullscreen over the monitor the window currently occupies.
    ///
    /// Entering saves the placement and style, switches the window to `WS_POPUP | WS_VISIBLE`
    /// and covers the monitor rectangle; leaving restores both. The same toggle is bound to
    /// Ctrl+Alt+Shift+F inside the window procedure.
    pub fn toggle_fullscreen(&mut self) {
        if !self.hwnd.0.is_null() {
            toggle_fullscreen(self.hwnd, &mut self.state);
        }
    }

    /// Stores the frame as the picture to paint and repaints the window.
    pub fn set_frame(&mut self, frame: DecodedFrame) {
        self.state.frame = Some(frame);
        // SAFETY: `self.hwnd` is a live window handle; invalidating and updating it with no
        // region repaints the whole client area on the owning thread.
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
            let _ = UpdateWindow(self.hwnd);
        }
    }

    /// Processes pending window messages and sends any queued pointer move; returns `false`
    /// once the window has been closed.
    pub fn pump(&mut self) -> bool {
        // SAFETY: `msg` is a valid writable MSG; `PeekMessageW` with a null window and the
        // calling thread's queue is safe from the UI thread.
        unsafe {
            let mut msg = MSG {
                hwnd: HWND::default(),
                message: 0,
                wParam: WPARAM(0),
                lParam: LPARAM(0),
                time: 0,
                pt: POINT::default(),
            };
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    self.hwnd = HWND::default();
                    return false;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        self.state.flush_pointer();
        true
    }
}

impl Drop for ViewerWindow {
    fn drop(&mut self) {
        if !self.hwnd.0.is_null() {
            // SAFETY: `self.hwnd` is a non-null window handle owned by this window; destroying
            // it here also runs `WM_DESTROY` while `self.state` is still alive.
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

/// Window procedure for the viewer window.
///
/// `WM_NCCREATE` stores the `WindowState` pointer in `GWLP_USERDATA`; every other message
/// reads it back. Key messages are consumed (returning `0`) so Windows does not act on them
/// locally, focus loss releases everything held, capture loss releases mouse buttons, and
/// `WM_DESTROY` releases everything before posting the quit message.
///
/// # Safety
///
/// Called by Windows only, with `hwnd` a window created by [`ViewerWindow::create`] and
/// `GWLP_USERDATA` either unset or holding a valid pointer to the `WindowState` that
/// outlives the window.
unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Windows dispatches this procedure for a live window with a valid HWND; the
    // `WM_NCCREATE` create struct and the stored `WindowState` pointer are valid for the
    // lifetime of the window because `Drop` destroys the window before freeing the state.
    unsafe {
        if msg == WM_NCCREATE {
            let create = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
            // DefWindowProc takes the caption from the create struct; returning TRUE here
            // instead leaves the window without a title.
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowState;
        if state.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let state = &mut *state;
        match msg {
            WM_SIZE => {
                // Painting and pointer mapping re-read `GetClientRect`, so a repaint is all
                // that is needed after a resize or fullscreen toggle.
                let _ = InvalidateRect(Some(hwnd), None, false);
                LRESULT(0)
            }
            WM_PAINT => {
                paint(hwnd, state);
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                if let Some(point) = state.pointer_norm(hwnd, lparam) {
                    state.pending_pointer = Some(point);
                }
                LRESULT(0)
            }
            WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
            | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
                if let Some(button) = button_from_message(msg, wparam) {
                    state.on_button(hwnd, button, is_button_down(msg));
                }
                LRESULT(0)
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                let notches = wheel_notches(wparam);
                if msg == WM_MOUSEWHEEL {
                    state.on_wheel(0.0, notches);
                } else {
                    state.on_wheel(notches, 0.0);
                }
                LRESULT(0)
            }
            // Keys are forwarded by scancode, so the local window must not also act on them
            // (Alt+F4, F10, Alt+Space): returning 0 skips DefWindowProc.
            WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
                state.on_key(
                    hwnd,
                    wparam,
                    lparam,
                    matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN),
                );
                LRESULT(0)
            }
            WM_KILLFOCUS => {
                state.release_all();
                LRESULT(0)
            }
            WM_CAPTURECHANGED => {
                state.release_buttons();
                LRESULT(0)
            }
            WM_DESTROY => {
                state.release_all();
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

/// Paints the current frame into the window's client area, letterboxed with black bars.
///
/// # Safety
///
/// Must be called from the window's owning thread with a valid `hwnd` and the
/// `WindowState` stored for that window.
unsafe fn paint(hwnd: HWND, state: &WindowState) {
    // SAFETY: called from the window procedure on the owning thread with a valid HWND; the
    // GDI calls use handles and the pixel buffer that stay alive for the duration of the call.
    unsafe {
        let mut paint_struct = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut paint_struct);
        if let Some(frame) = state.frame.as_ref() {
            let mut client = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            let _ = GetClientRect(hwnd, &mut client);
            let client_width = client.right - client.left;
            let client_height = client.bottom - client.top;
            // Black bars around the picture when the window aspect differs from the display.
            let _ = PatBlt(hdc, 0, 0, client_width, client_height, BLACKNESS);
            let (x, y, width, height) =
                content_rect(client_width, client_height, frame.width, frame.height);
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: frame.width as i32,
                    // Negative height = top-down rows, matching FFmpeg's `bgra` layout.
                    biHeight: -(frame.height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    biSizeImage: frame.pixels.len() as u32,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [RGBQUAD::default(); 1],
            };
            SetStretchBltMode(hdc, HALFTONE);
            let _ = SetBrushOrgEx(hdc, 0, 0, None);
            StretchDIBits(
                hdc,
                x,
                y,
                width,
                height,
                0,
                0,
                frame.width as i32,
                frame.height as i32,
                Some(frame.pixels.as_ptr() as *const c_void),
                &info,
                DIB_RGB_COLORS,
                SRCCOPY,
            );
        }
        let _ = EndPaint(hwnd, &paint_struct);
    }
}

/// Largest 1:1 client size that still fits 85% of the primary screen.
fn fit_client_size(src_width: u32, src_height: u32) -> (i32, i32) {
    // SAFETY: `GetSystemMetrics` takes no pointers or handles and has no preconditions.
    let screen_width = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(1);
    // SAFETY: `GetSystemMetrics` takes no pointers or handles and has no preconditions.
    let screen_height = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(1);
    let max_width = screen_width * 85 / 100;
    let max_height = screen_height * 85 / 100;
    let scale = (max_width as f64 / src_width.max(1) as f64)
        .min(max_height as f64 / src_height.max(1) as f64)
        .min(1.0);
    (
        ((src_width as f64) * scale) as i32,
        ((src_height as f64) * scale) as i32,
    )
}

/// Writes a decoded frame as a 32-bit bottom-up BMP (what GDI calls BI_RGB).
///
/// # Errors
///
/// Returns an I/O error if the file cannot be written.
pub fn write_bmp(path: &Path, frame: &DecodedFrame) -> std::io::Result<()> {
    std::fs::write(path, encode_bmp(frame))
}

/// Encodes a decoded frame as a 32-bit bottom-up BMP (what GDI calls BI_RGB).
fn encode_bmp(frame: &DecodedFrame) -> Vec<u8> {
    const FILE_HEADER: usize = 14;
    const INFO_HEADER: usize = 40;
    let row_bytes = frame.width as usize * 4;
    let image_bytes = row_bytes * frame.height as usize;
    // BITMAPFILEHEADER (14 bytes) followed by BITMAPINFOHEADER (40 bytes), little-endian.
    let mut out = Vec::with_capacity(FILE_HEADER + INFO_HEADER + image_bytes);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&((FILE_HEADER + INFO_HEADER + image_bytes) as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&((FILE_HEADER + INFO_HEADER) as u32).to_le_bytes());
    out.extend_from_slice(&(INFO_HEADER as u32).to_le_bytes());
    out.extend_from_slice(&(frame.width as i32).to_le_bytes());
    out.extend_from_slice(&(frame.height as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(image_bytes as u32).to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    // BMP rows are stored bottom-up while the decoded buffer is top-down, so copy rows in
    // reverse order.
    for row in (0..frame.height as usize).rev() {
        out.extend_from_slice(&frame.pixels[row * row_bytes..(row + 1) * row_bytes]);
    }
    out
}

/// Unit tests for geometry, input decoding, echo suppression and BMP encoding.
#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowTextW, SW_HIDE};

    fn key_id(scancode: u16, vk: u16, extended: bool) -> KeyId {
        KeyId {
            scancode,
            vk,
            extended,
        }
    }

    #[test]
    fn window_keeps_its_title() {
        let window = ViewerWindow::create(
            "PrismaDesk Viewer - unit test",
            640,
            360,
            Arc::new(|_| {}),
            0,
        )
        .expect("create viewer window");
        // SAFETY: `window.hwnd` is a live window handle created on this test thread.
        unsafe {
            let _ = ShowWindow(window.hwnd, SW_HIDE);
        }
        let mut buffer = [0u16; 128];
        // SAFETY: the buffer is valid for `buffer.len()` UTF-16 units.
        let len = unsafe { GetWindowTextW(window.hwnd, &mut buffer) } as usize;
        assert_eq!(
            String::from_utf16_lossy(&buffer[..len]),
            "PrismaDesk Viewer - unit test"
        );
    }

    #[test]
    fn content_rect_fills_matching_aspect_and_letterboxes_otherwise() {
        // Same aspect as the picture: no bars.
        assert_eq!(content_rect(1512, 949, 1512, 949), (0, 0, 1512, 949));
        // Square window: width-limited, bars above and below.
        let (x, y, width, height) = content_rect(1000, 1000, 1512, 949);
        assert_eq!((x, width), (0, 1000));
        assert_eq!(height, 628);
        assert_eq!(y, (1000 - 628) / 2);
        // Tall window: height-limited, bars left and right.
        let (x, y, width, height) = content_rect(1000, 200, 1512, 949);
        assert_eq!((y, height), (0, 200));
        assert_eq!(width, 319);
        assert_eq!(x, (1000 - 319) / 2);
    }

    #[test]
    fn pointer_is_normalized_inside_the_content_rect_and_clamped() {
        let rect = (100, 50, 1000, 500);
        assert_eq!(normalize_in_rect(100, 50, rect), (0.0, 0.0));
        assert_eq!(normalize_in_rect(600, 300, rect), (0.5, 0.5));
        assert_eq!(normalize_in_rect(1100, 550, rect), (1.0, 1.0));
        // In the letterbox bar or outside the window while captured: clamp to the picture.
        assert_eq!(normalize_in_rect(50, 300, rect), (0.0, 0.5));
        assert_eq!(normalize_in_rect(600, 900, rect), (0.5, 1.0));
    }

    #[test]
    fn key_message_carries_scancode_extended_and_repeat() {
        // 'A' down: scan 0x1E, repeat count 1.
        let (key, repeat) = key_from_message(WPARAM(0x41), LPARAM(0x001E_0001));
        assert_eq!(key, key_id(0x1E, 0x41, false));
        assert!(!repeat);
        // Same key auto-repeating: bit 30 set.
        let (_, repeat) = key_from_message(WPARAM(0x41), LPARAM(0x401E_0001));
        assert!(repeat);
        // Key up: bits 30 and 31 set, identity unchanged.
        let (key, _) = key_from_message(WPARAM(0x41), LPARAM(0xC01E_0001));
        assert_eq!(key, key_id(0x1E, 0x41, false));
        // Insert: scan 0x48 with the extended bit (24) set.
        let (key, _) = key_from_message(WPARAM(0x2D), LPARAM(0x0148_0001));
        assert_eq!(key, key_id(0x48, 0x2D, true));
    }

    #[test]
    fn wheel_delta_becomes_notches() {
        assert_eq!(wheel_notches(WPARAM((120usize << 16) | 0)), 1.0);
        assert_eq!(wheel_notches(WPARAM((0xFF88usize << 16) | 0)), -1.0);
        assert_eq!(wheel_notches(WPARAM((240usize << 16) | 0)), 2.0);
    }

    #[test]
    fn buttons_map_from_messages() {
        assert!(matches!(
            button_from_message(WM_LBUTTONDOWN, WPARAM(1)),
            Some(MouseButton::Left)
        ));
        assert!(matches!(
            button_from_message(WM_RBUTTONUP, WPARAM(2)),
            Some(MouseButton::Right)
        ));
        assert!(matches!(
            button_from_message(WM_XBUTTONDOWN, WPARAM(XBUTTON2 as usize)),
            Some(MouseButton::Forward)
        ));
        assert!(button_from_message(WM_MOUSEMOVE, WPARAM(0)).is_none());
        assert!(is_button_down(WM_MBUTTONDOWN));
        assert!(!is_button_down(WM_MBUTTONUP));
    }

    #[test]
    fn fullscreen_hotkey_only_toggles_for_ctrl_alt_shift_f() {
        let f = key_id(0x21, VK_F, false);
        let f11 = key_id(0x57, 0x7A, false);
        let mut held = false;
        // Bare F (and F11 even with modifiers) forwards to the remote host.
        assert_eq!(
            fullscreen_hotkey_action(f, true, false, false, &mut held),
            FullscreenHotkeyAction::Forward
        );
        assert_eq!(
            fullscreen_hotkey_action(f11, true, false, true, &mut held),
            FullscreenHotkeyAction::Forward
        );
        // Full chord toggles once on the initial press; auto-repeat is swallowed.
        assert_eq!(
            fullscreen_hotkey_action(f, true, false, true, &mut held),
            FullscreenHotkeyAction::Toggle
        );
        assert!(held);
        assert_eq!(
            fullscreen_hotkey_action(f, true, true, true, &mut held),
            FullscreenHotkeyAction::Swallow
        );
        // An auto-repeat after the modifiers are released must also stay swallowed rather than
        // leaking an F key-down without a matching key-up to the remote host.
        assert_eq!(
            fullscreen_hotkey_action(f, true, true, false, &mut held),
            FullscreenHotkeyAction::Swallow
        );
        // The matching release stays swallowed even if modifiers were released first.
        assert_eq!(
            fullscreen_hotkey_action(f, false, false, false, &mut held),
            FullscreenHotkeyAction::Swallow
        );
        assert!(!held);
        // A release whose press was forwarded still goes through.
        assert_eq!(
            fullscreen_hotkey_action(f, false, false, false, &mut held),
            FullscreenHotkeyAction::Forward
        );
    }

    #[test]
    fn tracker_drops_echoes_and_keeps_repeats() {
        let mut tracker = InputTracker::default();
        let a = key_id(0x1E, 0x41, false);
        assert!(tracker.key_down(a, false));
        // An injected copy of the same press coming back: already held, not a repeat.
        assert!(!tracker.key_down(a, false));
        // The OS auto-repeating a held key still goes through.
        assert!(tracker.key_down(a, true));
        assert!(tracker.key_up(a));
        // An injected copy of the release: no longer held.
        assert!(!tracker.key_up(a));
        // A different key is independent.
        let b = key_id(0x30, 0x42, false);
        assert!(tracker.key_down(b, false));
        assert!(tracker.key_up(b));
    }

    #[test]
    fn tracker_drops_button_echoes_and_releases_everything_held() {
        let mut tracker = InputTracker::default();
        assert!(tracker.button_down(MouseButton::Left));
        assert!(!tracker.button_down(MouseButton::Left));
        assert!(tracker.button_down(MouseButton::Right));
        assert!(tracker.button_up(MouseButton::Left));
        assert!(!tracker.button_up(MouseButton::Left));
        assert!(tracker.button_down(MouseButton::Left));
        tracker.key_down(key_id(0x1D, 0x11, false), false);
        tracker.key_down(key_id(0x2A, 0xA0, false), false);

        let (keys, buttons) = tracker.take_held();
        assert_eq!(keys.len(), 2);
        assert_eq!(
            buttons,
            button_bit(MouseButton::Left) | button_bit(MouseButton::Right)
        );
        // Nothing is left to release twice.
        assert!(tracker.take_held().0.is_empty());
        assert_eq!(tracker.take_held().1, 0);
    }

    #[test]
    fn losing_mouse_capture_releases_buttons_but_keeps_keys() {
        let mut tracker = InputTracker::default();
        tracker.button_down(MouseButton::Left);
        tracker.key_down(key_id(0x1D, 0x11, false), false);
        assert_eq!(tracker.take_buttons(), button_bit(MouseButton::Left));
        // The key is still held, so its release is forwarded when it arrives.
        assert!(tracker.key_up(key_id(0x1D, 0x11, false)));
        assert_eq!(released_buttons(7, button_bit(MouseButton::Right)).len(), 1);
        assert!(released_buttons(7, 0).is_empty());
    }
}
