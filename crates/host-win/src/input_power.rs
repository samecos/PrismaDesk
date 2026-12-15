//! High-precision Win32 `SendInput` input injection (Virtual Desktop absolute/relative mouse,
//! smooth scroll, hardware scancodes, and `KEYEVENTF_UNICODE` IME text) and Session 0 / Host
//! Power Management (`Shutdown`, `Reboot`, `Sleep`, `Hibernate`, `LockWorkstation`, `SendCtrlAltDel`).

use std::collections::{BTreeMap, BTreeSet};

use prismadesk_proto::{
    DisplayTopology, HostPowerCommand, InputEvent, MouseButton, SeamlessWindowMetadata, TouchPhase,
    WindowBounds,
};
use thiserror::Error;
use tracing::{debug, info};

use crate::privacy_curtain::PRISMA_INJECTED_MAGIC;

#[derive(Debug, Error)]
pub enum InputPowerError {
    #[error("Win32 SendInput failed: {0}")]
    InputFailed(String),
    #[error("power command '{command}' failed: {reason}")]
    PowerCommandFailed { command: String, reason: String },
}

/// Virtual desktop bounding box spanning all active physical & virtual displays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualDesktopBounds {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

impl Default for VirtualDesktopBounds {
    fn default() -> Self {
        Self {
            left: 0,
            top: 0,
            width: 3840,
            height: 2160,
        }
    }
}

/// Maps normalized `[0.0, 1.0]` pointer coordinates on a display or seamless window surface
/// into Win32 `0..=65535` `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK` coordinates.
#[derive(Debug, Default, Clone)]
pub struct SurfaceCoordinateMapper {
    pub virtual_desktop: VirtualDesktopBounds,
    /// Display surfaces are replaced atomically whenever the OS topology generation changes.
    display_surfaces: BTreeMap<u64, WindowBounds>,
    /// Seamless HWND surfaces have an independent lifetime and survive display reconfiguration.
    surfaces: BTreeMap<u64, WindowBounds>,
}

impl SurfaceCoordinateMapper {
    pub fn update_from_topology(&mut self, topology: &DisplayTopology) {
        self.display_surfaces.clear();
        if topology.displays.is_empty() {
            return;
        }
        let mut min_x = i32::MAX;
        let mut min_y = i32::MAX;
        let mut max_x = i32::MIN;
        let mut max_y = i32::MIN;

        for d in &topology.displays {
            min_x = min_x.min(d.desktop_x);
            min_y = min_y.min(d.desktop_y);
            max_x = max_x.max(d.desktop_x + d.width as i32);
            max_y = max_y.max(d.desktop_y + d.height as i32);
            self.display_surfaces.insert(
                d.display_id as u64,
                WindowBounds {
                    x: d.desktop_x,
                    y: d.desktop_y,
                    width: d.width,
                    height: d.height,
                },
            );
        }

        self.virtual_desktop = VirtualDesktopBounds {
            left: min_x,
            top: min_y,
            width: (max_x - min_x).max(1) as u32,
            height: (max_y - min_y).max(1) as u32,
        };
    }

    pub fn register_seamless_window(&mut self, meta: &SeamlessWindowMetadata) {
        self.surfaces.insert(meta.window_id, meta.bounds);
    }

    pub fn remove_surface(&mut self, surface_id: u64) {
        self.surfaces.remove(&surface_id);
    }

    /// Converts normalized `[0.0, 1.0]` coordinates on `surface_id` into Win32 virtual-desktop
    /// normalized `[0, 65535]` coordinates for `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`.
    pub fn map_to_win32_virtual_desktop(
        &self,
        surface_id: u64,
        norm_x: f32,
        norm_y: f32,
    ) -> Option<(i32, i32)> {
        let nx = norm_x.clamp(0.0, 1.0) as f64;
        let ny = norm_y.clamp(0.0, 1.0) as f64;

        // Never redirect input for a removed/unknown display to the whole desktop.
        let target = self
            .surfaces
            .get(&surface_id)
            .or_else(|| self.display_surfaces.get(&surface_id))
            .copied()?;

        let px = target.x as f64 + nx * target.width.saturating_sub(1) as f64;
        let py = target.y as f64 + ny * target.height.saturating_sub(1) as f64;

        let vd_w = self.virtual_desktop.width.saturating_sub(1).max(1) as f64;
        let vd_h = self.virtual_desktop.height.saturating_sub(1).max(1) as f64;

        let abs_x = (((px - self.virtual_desktop.left as f64) * 65535.0) / vd_w)
            .clamp(0.0, 65535.0)
            .round() as i32;
        let abs_y = (((py - self.virtual_desktop.top as f64) * 65535.0) / vd_h)
            .clamp(0.0, 65535.0)
            .round() as i32;
        Some((abs_x, abs_y))
    }
}

#[cfg(test)]
mod surface_coordinate_tests {
    use super::*;

    fn display(
        id: u32,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    ) -> prismadesk_proto::DisplayDescriptor {
        prismadesk_proto::DisplayDescriptor {
            display_id: id,
            name: format!(r"\\.\DISPLAY{}", id + 1),
            gpu_adapter_name: "test".into(),
            is_primary: id == 0,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x: x,
            desktop_y: y,
            width,
            height,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        }
    }

    fn topology(displays: Vec<prismadesk_proto::DisplayDescriptor>) -> DisplayTopology {
        DisplayTopology {
            displays,
            privacy_blank_screen: false,
        }
    }

    #[test]
    fn removed_and_unknown_surfaces_are_rejected_instead_of_redirected() {
        let mut mapper = SurfaceCoordinateMapper::default();
        mapper.update_from_topology(&topology(vec![
            display(0, 0, 0, 1920, 1080),
            display(1, -1280, 240, 1280, 1024),
        ]));
        assert!(mapper.map_to_win32_virtual_desktop(1, 0.5, 0.5).is_some());

        mapper.update_from_topology(&topology(vec![display(0, 0, 0, 2560, 1440)]));
        assert_eq!(mapper.map_to_win32_virtual_desktop(1, 0.5, 0.5), None);
        assert_eq!(mapper.map_to_win32_virtual_desktop(99, 0.5, 0.5), None);
        assert!(mapper.map_to_win32_virtual_desktop(0, 0.5, 0.5).is_some());

        mapper.update_from_topology(&topology(Vec::new()));
        assert_eq!(mapper.map_to_win32_virtual_desktop(0, 0.5, 0.5), None);
    }

    #[test]
    fn heterogeneous_negative_layout_uses_the_full_desktop_bounds() {
        let mut mapper = SurfaceCoordinateMapper::default();
        mapper.update_from_topology(&topology(vec![
            display(0, 0, 0, 3840, 2160),
            display(1, -1280, -240, 1280, 1024),
        ]));
        assert_eq!(mapper.virtual_desktop.left, -1280);
        assert_eq!(mapper.virtual_desktop.top, -240);
        assert_eq!(mapper.virtual_desktop.width, 5120);
        assert_eq!(mapper.virtual_desktop.height, 2400);
        assert_eq!(
            mapper.map_to_win32_virtual_desktop(1, 0.0, 0.0),
            Some((0, 0))
        );
        assert_eq!(
            mapper.map_to_win32_virtual_desktop(0, 1.0, 1.0),
            Some((65535, 65535))
        );
    }
}

type ReleasedHeldBatch = (Vec<(u16, u16, bool)>, Vec<MouseButton>);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum OrderedMouseButton {
    Left = 0,
    Right = 1,
    Middle = 2,
    Back = 3,
    Forward = 4,
}

impl From<MouseButton> for OrderedMouseButton {
    fn from(b: MouseButton) -> Self {
        match b {
            MouseButton::Left => Self::Left,
            MouseButton::Right => Self::Right,
            MouseButton::Middle => Self::Middle,
            MouseButton::Back => Self::Back,
            MouseButton::Forward => Self::Forward,
        }
    }
}

impl From<OrderedMouseButton> for MouseButton {
    fn from(b: OrderedMouseButton) -> Self {
        match b {
            OrderedMouseButton::Left => Self::Left,
            OrderedMouseButton::Right => Self::Right,
            OrderedMouseButton::Middle => Self::Middle,
            OrderedMouseButton::Back => Self::Back,
            OrderedMouseButton::Forward => Self::Forward,
        }
    }
}

/// High-precision input injector backed by Win32 `SendInput` on Windows and an event recorder in tests.
///
/// Tracks every depressed keyboard key `(scancode, vk_code, is_extended)` and mouse button so
/// `InputEvent::ReleaseAllKeys`, `release_all_held()`, and `Drop` unconditionally release stuck
/// modifiers/buttons if a session disconnects mid-press.
pub struct Win32InputInjector {
    mapper: SurfaceCoordinateMapper,
    dry_run: bool,
    injected_count: u64,
    atomic_send_calls: u64,
    last_events: Vec<InputEvent>,
    held_keys: BTreeSet<(u16, u16, bool)>,
    held_buttons: BTreeSet<OrderedMouseButton>,
}

impl Default for Win32InputInjector {
    fn default() -> Self {
        Self::new()
    }
}

impl Win32InputInjector {
    pub fn new() -> Self {
        Self {
            mapper: SurfaceCoordinateMapper::default(),
            dry_run: !cfg!(windows),
            injected_count: 0,
            atomic_send_calls: 0,
            last_events: Vec::new(),
            held_keys: BTreeSet::new(),
            held_buttons: BTreeSet::new(),
        }
    }

    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    pub fn is_dry_run(&self) -> bool {
        self.dry_run
    }

    pub fn mapper_mut(&mut self) -> &mut SurfaceCoordinateMapper {
        &mut self.mapper
    }

    pub fn injected_count(&self) -> u64 {
        self.injected_count
    }

    /// Number of atomic Win32 `SendInput` syscalls issued (1 per non-empty `InputBatch`).
    pub fn atomic_send_calls(&self) -> u64 {
        self.atomic_send_calls
    }

    pub fn last_events(&self) -> &[InputEvent] {
        &self.last_events
    }

    /// Currently depressed keyboard keys `(scancode, vk_code, is_extended)`.
    pub fn held_keys(&self) -> &BTreeSet<(u16, u16, bool)> {
        &self.held_keys
    }

    /// Currently depressed mouse buttons in deterministic order.
    pub fn held_buttons(&self) -> Vec<MouseButton> {
        self.held_buttons
            .iter()
            .copied()
            .map(MouseButton::from)
            .collect()
    }

    fn record_dry_run_event(&mut self, event: &InputEvent) {
        if self.last_events.len() >= 128 {
            self.last_events.remove(0);
        }
        self.last_events.push(event.clone());
    }

    /// Updates `held_keys` / `held_buttons` for `event`. When `event` is `InputEvent::ReleaseAllKeys`,
    /// drains and returns `(released_keys, released_buttons)` in deterministic release order.
    fn update_held_tracker(&mut self, event: &InputEvent) -> Option<ReleasedHeldBatch> {
        match event {
            InputEvent::KeyboardKey {
                scancode,
                vk_code,
                pressed,
                is_extended,
            } => {
                if *pressed {
                    self.held_keys.insert((*scancode, *vk_code, *is_extended));
                } else {
                    self.held_keys.remove(&(*scancode, *vk_code, *is_extended));
                    if *scancode != 0 {
                        self.held_keys
                            .retain(|&(s, _, ext)| !(s == *scancode && ext == *is_extended));
                    } else if *vk_code != 0 {
                        self.held_keys.retain(|&(s, vk, ext)| {
                            !(s == 0 && vk == *vk_code && ext == *is_extended)
                        });
                    }
                }
                None
            }
            InputEvent::MouseButton {
                button, pressed, ..
            } => {
                let ord = OrderedMouseButton::from(*button);
                if *pressed {
                    self.held_buttons.insert(ord);
                } else {
                    self.held_buttons.remove(&ord);
                }
                None
            }
            InputEvent::TouchPoint { phase, .. } | InputEvent::StylusPen { phase, .. } => {
                if let Some(down) = touch_phase_mouse_transition(*phase) {
                    if down {
                        self.held_buttons.insert(OrderedMouseButton::Left);
                    } else {
                        self.held_buttons.remove(&OrderedMouseButton::Left);
                    }
                }
                None
            }
            InputEvent::ReleaseAllKeys => Some(self.drain_held_sets()),
            _ => None,
        }
    }

    fn drain_held_sets(&mut self) -> ReleasedHeldBatch {
        let buttons: Vec<MouseButton> = std::mem::take(&mut self.held_buttons)
            .into_iter()
            .map(MouseButton::from)
            .collect();
        // Release in reverse order so chord keys unwind cleanly before modifier keys
        let keys: Vec<(u16, u16, bool)> = std::mem::take(&mut self.held_keys)
            .into_iter()
            .rev()
            .collect();
        (keys, buttons)
    }

    /// Synthesizes and injects `KEYUP` and mouse-button-up events for every currently depressed
    /// key and mouse button in one atomic `SendInput` call. Returns total items released.
    pub fn release_all_held(&mut self) -> Result<usize, InputPowerError> {
        let (keys, buttons) = self.drain_held_sets();
        let released_total = keys.len() + buttons.len();
        if released_total == 0 {
            return Ok(0);
        }

        if self.dry_run {
            for btn in &buttons {
                self.record_dry_run_event(&InputEvent::MouseButton {
                    surface_id: 0,
                    button: *btn,
                    pressed: false,
                });
            }
            for &(scancode, vk_code, is_extended) in &keys {
                self.record_dry_run_event(&InputEvent::KeyboardKey {
                    scancode,
                    vk_code,
                    pressed: false,
                    is_extended,
                });
            }
            return Ok(released_total);
        }

        #[cfg(windows)]
        {
            windows_input::sync_thread_to_input_desktop();
            let mut all_inputs = Vec::with_capacity(released_total);
            windows_input::append_release_inputs(&keys, &buttons, &mut all_inputs);
            if !all_inputs.is_empty() {
                windows_input::dispatch_atomic_inputs(&all_inputs)?;
                self.atomic_send_calls += 1;
            }
        }
        Ok(released_total)
    }

    /// Coalesces an entire `InputBatch` into a **single atomic Win32 `SendInput` call** so
    /// multi-key remote hotkey chords execute atomically without OS scheduler interleaving.
    pub fn inject_batch(&mut self, events: &[InputEvent]) -> Result<usize, InputPowerError> {
        if events.is_empty() {
            return Ok(0);
        }

        if self.dry_run {
            for ev in events {
                self.injected_count += 1;
                let released = self.update_held_tracker(ev);
                self.record_dry_run_event(ev);
                if let Some((keys, buttons)) = released {
                    for btn in buttons {
                        self.record_dry_run_event(&InputEvent::MouseButton {
                            surface_id: 0,
                            button: btn,
                            pressed: false,
                        });
                    }
                    for (scancode, vk_code, is_extended) in keys {
                        self.record_dry_run_event(&InputEvent::KeyboardKey {
                            scancode,
                            vk_code,
                            pressed: false,
                            is_extended,
                        });
                    }
                }
                debug!(?ev, "dry-run input event injected");
            }
            self.atomic_send_calls += 1;
            return Ok(events.len());
        }

        #[cfg(windows)]
        {
            windows_input::sync_thread_to_input_desktop();
            let mut all_inputs = Vec::with_capacity(events.len() * 2);
            for ev in events {
                self.injected_count += 1;
                if let Some((keys, buttons)) = self.update_held_tracker(ev) {
                    windows_input::append_release_inputs(&keys, &buttons, &mut all_inputs);
                } else {
                    windows_input::append_event_inputs(&self.mapper, ev, &mut all_inputs);
                }
            }
            if !all_inputs.is_empty() {
                windows_input::dispatch_atomic_inputs(&all_inputs)?;
                self.atomic_send_calls += 1;
            }
            Ok(events.len())
        }

        #[cfg(not(windows))]
        {
            self.injected_count += events.len() as u64;
            Ok(events.len())
        }
    }

    pub fn inject_event(&mut self, event: &InputEvent) -> Result<(), InputPowerError> {
        let _ = self.inject_batch(std::slice::from_ref(event))?;
        Ok(())
    }
}

impl Drop for Win32InputInjector {
    fn drop(&mut self) {
        if !self.dry_run && (!self.held_keys.is_empty() || !self.held_buttons.is_empty()) {
            let _ = self.release_all_held();
        } else {
            self.held_keys.clear();
            self.held_buttons.clear();
        }
    }
}

/// Session 0 / Host Power Manager executing `HostPowerCommand` safely.
pub struct PowerManager {
    dry_run: bool,
    executed_commands: Vec<HostPowerCommand>,
}

impl Default for PowerManager {
    fn default() -> Self {
        Self::new(false)
    }
}

impl PowerManager {
    pub fn new(dry_run: bool) -> Self {
        Self {
            dry_run: dry_run || !cfg!(windows),
            executed_commands: Vec::new(),
        }
    }

    pub fn executed_commands(&self) -> &[HostPowerCommand] {
        &self.executed_commands
    }

    pub fn execute(&mut self, cmd: HostPowerCommand) -> Result<(), InputPowerError> {
        info!(command = ?cmd, dry_run = self.dry_run, "executing host power command");
        self.executed_commands.push(cmd.clone());

        if self.dry_run {
            return Ok(());
        }

        #[cfg(windows)]
        {
            windows_power::execute_power_command(cmd)?;
        }
        Ok(())
    }
}

/// Helper converting scroll delta into Win32 `WHEEL_DELTA` (120 units per notch).
pub fn wheel_delta_to_win32(delta: f32, is_pixel_precise: bool) -> i32 {
    if is_pixel_precise {
        (delta * 3.0).round() as i32
    } else {
        (delta * 120.0).round() as i32
    }
}

/// Maps `MouseButton` + `pressed` to Win32 `(mouse_flags, mouse_data)`.
pub fn mouse_button_to_win32_flags(button: MouseButton, pressed: bool) -> (u32, u32) {
    match (button, pressed) {
        (MouseButton::Left, true) => (0x0002, 0), // MOUSEEVENTF_LEFTDOWN
        (MouseButton::Left, false) => (0x0004, 0), // MOUSEEVENTF_LEFTUP
        (MouseButton::Right, true) => (0x0008, 0), // MOUSEEVENTF_RIGHTDOWN
        (MouseButton::Right, false) => (0x0010, 0), // MOUSEEVENTF_RIGHTUP
        (MouseButton::Middle, true) => (0x0020, 0), // MOUSEEVENTF_MIDDLEDOWN
        (MouseButton::Middle, false) => (0x0040, 0), // MOUSEEVENTF_MIDDLEUP
        (MouseButton::Back, true) => (0x0080, 1), // MOUSEEVENTF_XDOWN, XBUTTON1
        (MouseButton::Back, false) => (0x0100, 1), // MOUSEEVENTF_XUP, XBUTTON1
        (MouseButton::Forward, true) => (0x0080, 2), // MOUSEEVENTF_XDOWN, XBUTTON2
        (MouseButton::Forward, false) => (0x0100, 2), // MOUSEEVENTF_XUP, XBUTTON2
    }
}

/// Maps `TouchPhase` to whether primary pointer contact is down or up for fallback synthesis.
pub fn touch_phase_mouse_transition(phase: TouchPhase) -> Option<bool> {
    match phase {
        TouchPhase::Down => Some(true),
        TouchPhase::Up | TouchPhase::Cancel => Some(false),
        TouchPhase::Move => None,
    }
}

#[cfg(windows)]
pub mod windows_input {
    use prismadesk_proto::{InputEvent, MouseButton};
    use std::ffi::c_void;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
        KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE,
        MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
        MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
        MOUSEINPUT, SendInput, VIRTUAL_KEY,
    };

    use super::{
        InputPowerError, PRISMA_INJECTED_MAGIC, SurfaceCoordinateMapper,
        mouse_button_to_win32_flags, touch_phase_mouse_transition, wheel_delta_to_win32,
    };

    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenInputDesktop(flags: u32, inherit: i32, desired_access: u32) -> *mut c_void;
        fn SetThreadDesktop(desktop: *mut c_void) -> i32;
        fn CloseDesktop(desktop: *mut c_void) -> i32;
    }

    /// Switches the calling thread to the currently active input desktop (`WinSta0\Default` or
    /// `WinSta0\Winlogon`) so `SendInput` works on Lock/Login screens and UAC prompts when running
    /// under `PrismaDeskService` (`SYSTEM`).
    pub fn sync_thread_to_input_desktop() {
        const GENERIC_ALL: u32 = 0x1000_0000;
        const DESKTOP_SWITCHDESKTOP: u32 = 0x0100;
        unsafe {
            let desk = OpenInputDesktop(0, 0, GENERIC_ALL | DESKTOP_SWITCHDESKTOP);
            if !desk.is_null() {
                let _ = SetThreadDesktop(desk);
                let _ = CloseDesktop(desk);
            }
        }
    }

    pub fn make_mouse_input(dx: i32, dy: i32, mouse_data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: mouse_data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: PRISMA_INJECTED_MAGIC,
                },
            },
        }
    }

    pub fn make_keybd_input(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    wScan: scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: PRISMA_INJECTED_MAGIC,
                },
            },
        }
    }

    pub fn append_release_inputs(
        keys: &[(u16, u16, bool)],
        buttons: &[MouseButton],
        inputs: &mut Vec<INPUT>,
    ) {
        for &button in buttons {
            let (raw_flags, data) = mouse_button_to_win32_flags(button, false);
            inputs.push(make_mouse_input(0, 0, data, MOUSE_EVENT_FLAGS(raw_flags)));
        }
        for &(scancode, vk_code, is_extended) in keys {
            let mut flags = KEYEVENTF_KEYUP;
            if scancode != 0 {
                flags |= KEYEVENTF_SCANCODE;
            }
            if is_extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            let vk = if scancode != 0 { 0 } else { vk_code };
            inputs.push(make_keybd_input(vk, scancode, flags));
        }
    }

    pub fn append_event_inputs(
        mapper: &SurfaceCoordinateMapper,
        event: &InputEvent,
        inputs: &mut Vec<INPUT>,
    ) {
        match event {
            InputEvent::MouseMoveAbsolute {
                surface_id,
                norm_x,
                norm_y,
            } => {
                let Some((abs_x, abs_y)) =
                    mapper.map_to_win32_virtual_desktop(*surface_id, *norm_x, *norm_y)
                else {
                    return;
                };
                inputs.push(make_mouse_input(
                    abs_x,
                    abs_y,
                    0,
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                ));
            }
            InputEvent::MouseMoveRelative { dx, dy } => {
                inputs.push(make_mouse_input(*dx, *dy, 0, MOUSEEVENTF_MOVE));
            }
            InputEvent::MouseButton {
                surface_id: _,
                button,
                pressed,
            } => {
                let (raw_flags, data) = mouse_button_to_win32_flags(*button, *pressed);
                inputs.push(make_mouse_input(0, 0, data, MOUSE_EVENT_FLAGS(raw_flags)));
            }
            InputEvent::MouseWheel {
                surface_id: _,
                delta_x,
                delta_y,
                is_pixel_precise,
            } => {
                let vy = wheel_delta_to_win32(*delta_y, *is_pixel_precise);
                if vy != 0 {
                    inputs.push(make_mouse_input(0, 0, vy as u32, MOUSEEVENTF_WHEEL));
                }
                let vx = wheel_delta_to_win32(*delta_x, *is_pixel_precise);
                if vx != 0 {
                    inputs.push(make_mouse_input(0, 0, vx as u32, MOUSEEVENTF_HWHEEL));
                }
            }
            InputEvent::KeyboardKey {
                scancode,
                vk_code,
                pressed,
                is_extended,
            } => {
                let mut flags = if *scancode != 0 {
                    KEYEVENTF_SCANCODE
                } else {
                    KEYBD_EVENT_FLAGS(0)
                };
                if *is_extended {
                    flags |= KEYEVENTF_EXTENDEDKEY;
                }
                if !*pressed {
                    flags |= KEYEVENTF_KEYUP;
                }
                let vk = if *scancode != 0 { 0 } else { *vk_code };
                inputs.push(make_keybd_input(vk, *scancode, flags));
            }
            InputEvent::UnicodeText { text } => {
                // Direct UTF-16 Unicode injection (`KEYEVENTF_UNICODE`) so Mac/iOS/Android IMEs work seamlessly!
                for code_unit in text.encode_utf16() {
                    inputs.push(make_keybd_input(0, code_unit, KEYEVENTF_UNICODE));
                    inputs.push(make_keybd_input(
                        0,
                        code_unit,
                        KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                    ));
                }
            }
            InputEvent::TouchPoint {
                surface_id,
                phase,
                norm_x,
                norm_y,
                ..
            }
            | InputEvent::StylusPen {
                surface_id,
                phase,
                norm_x,
                norm_y,
                ..
            } => {
                let Some((abs_x, abs_y)) =
                    mapper.map_to_win32_virtual_desktop(*surface_id, *norm_x, *norm_y)
                else {
                    return;
                };
                inputs.push(make_mouse_input(
                    abs_x,
                    abs_y,
                    0,
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                ));
                if let Some(down) = touch_phase_mouse_transition(*phase) {
                    let btn = if down {
                        MOUSEEVENTF_LEFTDOWN
                    } else {
                        MOUSEEVENTF_LEFTUP
                    };
                    inputs.push(make_mouse_input(0, 0, 0, btn));
                }
            }
            InputEvent::ReleaseAllKeys => {}
        }
    }

    pub fn dispatch_atomic_inputs(inputs: &[INPUT]) -> Result<(), InputPowerError> {
        if inputs.is_empty() {
            return Ok(());
        }
        let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
        if sent == 0 {
            return Err(InputPowerError::InputFailed(
                "SendInput returned 0 (possibly blocked by UIPI / non-elevated session)".into(),
            ));
        }
        Ok(())
    }

    /// Inspects `dwExtraInfo` on every Win32 `INPUT` struct built for `events` (for unit testing
    /// `PRISMA_INJECTED_MAGIC` stamping without dispatching hardware events).
    pub fn inspect_batch_extra_infos(
        mapper: &SurfaceCoordinateMapper,
        events: &[InputEvent],
    ) -> Vec<usize> {
        let mut inputs = Vec::new();
        for ev in events {
            append_event_inputs(mapper, ev, &mut inputs);
        }
        inputs
            .into_iter()
            .map(|inp| unsafe {
                if inp.r#type == INPUT_MOUSE {
                    inp.Anonymous.mi.dwExtraInfo
                } else {
                    inp.Anonymous.ki.dwExtraInfo
                }
            })
            .collect()
    }
}

#[cfg(windows)]
mod windows_power {
    use libloading::Library;
    use prismadesk_proto::HostPowerCommand;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, LUID};
    use windows::Win32::Security::{
        AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
        SE_SHUTDOWN_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows::Win32::System::Power::SetSuspendState;
    use windows::Win32::System::Shutdown::{
        InitiateSystemShutdownExW, LockWorkStation, SHTDN_REASON_MAJOR_OTHER,
        SHTDN_REASON_MINOR_OTHER,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows::core::PWSTR;

    use tracing::warn;

    use super::InputPowerError;

    fn enable_shutdown_privilege() -> Result<(), InputPowerError> {
        unsafe {
            let mut token = HANDLE::default();
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut token,
            )
            .map_err(|e| InputPowerError::PowerCommandFailed {
                command: "OpenProcessToken".into(),
                reason: e.to_string(),
            })?;

            let mut luid = LUID::default();
            let lookup = LookupPrivilegeValueW(None, SE_SHUTDOWN_NAME, &mut luid);
            if let Err(err) = lookup {
                let _ = CloseHandle(token);
                return Err(InputPowerError::PowerCommandFailed {
                    command: "LookupPrivilegeValueW".into(),
                    reason: err.to_string(),
                });
            }

            let tp = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            let adj = AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None);
            let _ = CloseHandle(token);
            adj.map_err(|e| InputPowerError::PowerCommandFailed {
                command: "AdjustTokenPrivileges".into(),
                reason: e.to_string(),
            })?;
        }
        Ok(())
    }

    pub fn execute_power_command(cmd: HostPowerCommand) -> Result<(), InputPowerError> {
        match cmd {
            HostPowerCommand::Shutdown { force, delay_secs } => {
                if let Err(err) = enable_shutdown_privilege() {
                    warn!("could not enable SeShutdownPrivilege: {err}");
                }
                let mut msg: Vec<u16> = "PrismaDesk Remote Shutdown"
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .collect();
                unsafe {
                    InitiateSystemShutdownExW(
                        PWSTR::null(),
                        PWSTR(msg.as_mut_ptr()),
                        delay_secs as u32,
                        force,
                        false,
                        SHTDN_REASON_MAJOR_OTHER | SHTDN_REASON_MINOR_OTHER,
                    )
                }
                .map_err(|e| InputPowerError::PowerCommandFailed {
                    command: "Shutdown".into(),
                    reason: e.to_string(),
                })
            }
            HostPowerCommand::Reboot { force } => {
                if let Err(err) = enable_shutdown_privilege() {
                    warn!("could not enable SeShutdownPrivilege: {err}");
                }
                let mut msg: Vec<u16> = "PrismaDesk Remote Reboot"
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .collect();
                unsafe {
                    InitiateSystemShutdownExW(
                        PWSTR::null(),
                        PWSTR(msg.as_mut_ptr()),
                        0,
                        force,
                        true,
                        SHTDN_REASON_MAJOR_OTHER | SHTDN_REASON_MINOR_OTHER,
                    )
                }
                .map_err(|e| InputPowerError::PowerCommandFailed {
                    command: "Reboot".into(),
                    reason: e.to_string(),
                })
            }
            HostPowerCommand::Sleep => {
                let ok = unsafe { SetSuspendState(0, 0, 0) };
                if ok == 0 {
                    return Err(InputPowerError::PowerCommandFailed {
                        command: "Sleep".into(),
                        reason: "SetSuspendState(false) returned false".into(),
                    });
                }
                Ok(())
            }
            HostPowerCommand::Hibernate => {
                let ok = unsafe { SetSuspendState(1, 0, 0) };
                if ok == 0 {
                    return Err(InputPowerError::PowerCommandFailed {
                        command: "Hibernate".into(),
                        reason: "SetSuspendState(true) returned false".into(),
                    });
                }
                Ok(())
            }
            HostPowerCommand::LockWorkstation => {
                unsafe { LockWorkStation() }.map_err(|e| InputPowerError::PowerCommandFailed {
                    command: "LockWorkstation".into(),
                    reason: e.to_string(),
                })
            }
            HostPowerCommand::SendCtrlAltDel => {
                // Official Windows Session 0 service API: sas.dll!SendSAS(FALSE)
                let lib = unsafe { Library::new("sas.dll") }.map_err(|e| {
                    InputPowerError::PowerCommandFailed {
                        command: "SendCtrlAltDel".into(),
                        reason: format!("load sas.dll: {e}"),
                    }
                })?;
                unsafe {
                    let send_sas: libloading::Symbol<'_, unsafe extern "system" fn(i32)> = lib
                        .get(b"SendSAS\0")
                        .map_err(|e| InputPowerError::PowerCommandFailed {
                            command: "SendCtrlAltDel".into(),
                            reason: format!("resolve SendSAS: {e}"),
                        })?;
                    send_sas(0); // FALSE = called from Session 0 service
                }
                Ok(())
            }
        }
    }
}
