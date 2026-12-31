//! Win32 `SendInput` input injection and host power management.
//!
//! [`Win32InputInjector`] translates protocol `InputEvent` values into Win32 `SendInput` calls:
//! absolute mouse moves are resolved through [`SurfaceCoordinateMapper`] into the virtual desktop
//! box, relative moves and wheel deltas are passed through, keyboard events carry hardware
//! scancodes and virtual-key codes (the scancode is preferred when non-zero), and `UnicodeText`
//! is injected with `KEYEVENTF_UNICODE` for IME input. Every injected event is stamped with
//! `PRISMA_INJECTED_MAGIC` in `dwExtraInfo` so the privacy curtain's low-level hooks pass remote
//! input through while blocking local physical devices.
//!
//! An `InputBatch` is dispatched as a single atomic `SendInput` call so multi-key chords are not
//! interleaved by the OS scheduler. The injector tracks held keys and buttons and releases them on
//! `ReleaseAllKeys` or `Drop` to avoid stuck modifiers. On Windows each injection first switches
//! the calling thread to the active input desktop, which lets a Session 0 service inject into the
//! lock/login screen and UAC prompts. On non-Windows targets injection only updates counters.
//!
//! [`PowerManager`] executes `HostPowerCommand` values on Windows: shutdown and reboot enable
//! `SeShutdownPrivilege`, sleep and hibernate call `SetSuspendState`, and `SendCtrlAltDel` calls
//! `sas.dll!SendSAS(0)`, which is only effective from a Session 0 service.

use std::collections::{BTreeMap, BTreeSet};

use prismadesk_proto::{
    DisplayTopology, HostPowerCommand, InputEvent, MouseButton, SeamlessWindowMetadata, TouchPhase,
    WindowBounds,
};
use thiserror::Error;
use tracing::{debug, info};

use crate::privacy_curtain::PRISMA_INJECTED_MAGIC;

/// Errors returned by input injection and host power commands.
#[derive(Debug, Error)]
pub enum InputPowerError {
    /// `SendInput` failed (formatted detail inside), for example due to UIPI or a non-elevated
    /// session.
    #[error("Win32 SendInput failed: {0}")]
    InputFailed(String),
    /// A host power command failed.
    ///
    /// `command` names the failed command or Win32 API step, and `reason` carries the OS error
    /// text.
    #[error("power command '{command}' failed: {reason}")]
    PowerCommandFailed { command: String, reason: String },
}

/// Virtual desktop bounding box spanning all active physical & virtual displays.
///
/// Coordinates are in virtual-screen pixels; `left` and `top` can be negative for monitors placed
/// left of or above the primary monitor, and `width`/`height` cover the union of all displays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualDesktopBounds {
    /// Left edge of the bounding box in virtual-screen pixels.
    pub left: i32,
    /// Top edge of the bounding box in virtual-screen pixels.
    pub top: i32,
    /// Total width of the bounding box in pixels.
    pub width: u32,
    /// Total height of the bounding box in pixels.
    pub height: u32,
}

impl Default for VirtualDesktopBounds {
    fn default() -> Self {
        // Fallback 3840x2160 layout at the origin used until `update_from_topology` supplies a real
        // display topology.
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
///
/// Input events refer to surfaces by `surface_id`: display surfaces are refreshed from the
/// current [`DisplayTopology`], while seamless window surfaces follow window lifetime.
#[derive(Debug, Default, Clone)]
pub struct SurfaceCoordinateMapper {
    /// Bounding box of all current display surfaces, used to normalize absolute coordinates.
    pub virtual_desktop: VirtualDesktopBounds,
    /// Display surfaces are replaced atomically whenever the OS topology generation changes.
    display_surfaces: BTreeMap<u64, WindowBounds>,
    /// Real Win32 GDI source device names (`\\.\DISPLAYx`) for live OS bounds self-calibration.
    display_device_names: BTreeMap<u64, String>,
    /// Most recent live `SM_*VIRTUALSCREEN` snapshot already synchronized via OS bounds query.
    last_synced_os_vd: Option<VirtualDesktopBounds>,
    /// Seamless HWND surfaces have an independent lifetime and survive display reconfiguration.
    surfaces: BTreeMap<u64, WindowBounds>,
}

impl SurfaceCoordinateMapper {
    /// Replaces all display surfaces from `topology` and recomputes `virtual_desktop`.
    ///
    /// Display surfaces are keyed by `display_id`; seamless window surfaces are left untouched.
    /// An empty display list clears the display surfaces and returns without changing
    /// `virtual_desktop`.
    pub fn update_from_topology(&mut self, topology: &DisplayTopology) {
        self.display_surfaces.clear();
        self.display_device_names.clear();
        self.last_synced_os_vd = None;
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
            let surface_id = d.display_id as u64;
            self.display_surfaces.insert(
                surface_id,
                WindowBounds {
                    x: d.desktop_x,
                    y: d.desktop_y,
                    width: d.width,
                    height: d.height,
                },
            );
            if d.name.starts_with(r"\\.\") && !d.name.starts_with(r"\\.\PRISMA_") {
                self.display_device_names.insert(surface_id, d.name.clone());
            }
        }

        self.virtual_desktop = VirtualDesktopBounds {
            left: min_x,
            top: min_y,
            width: (max_x - min_x).max(1) as u32,
            height: (max_y - min_y).max(1) as u32,
        };
    }

    /// Returns `true` when `live_vd` differs from both the cached topology bounding box and the
    /// last live snapshot that was already synchronized from the OS.
    pub fn needs_os_bounds_resync(&self, live_vd: VirtualDesktopBounds) -> bool {
        !self.display_device_names.is_empty()
            && live_vd != self.virtual_desktop
            && self.last_synced_os_vd != Some(live_vd)
    }

    /// Recomputes cached display rectangles using `query_bounds` for each known GDI device name
    /// so pointer mapping stays pixel-accurate immediately after an OS primary swap without
    /// waiting for the debounced topology poll.
    pub fn resync_display_surfaces_with<F>(
        &mut self,
        live_vd: VirtualDesktopBounds,
        mut query_bounds: F,
    ) -> usize
    where
        F: FnMut(&str) -> Option<WindowBounds>,
    {
        let mut updated = 0usize;
        for (&surface_id, device_name) in &self.display_device_names {
            let Some(bounds) = query_bounds(device_name) else {
                continue;
            };
            if bounds.width == 0 || bounds.height == 0 {
                continue;
            }
            if self.display_surfaces.get(&surface_id) != Some(&bounds) {
                self.display_surfaces.insert(surface_id, bounds);
                updated += 1;
            }
        }
        if !self.display_surfaces.is_empty() {
            let mut min_x = i32::MAX;
            let mut min_y = i32::MAX;
            let mut max_x = i32::MIN;
            let mut max_y = i32::MIN;
            for b in self.display_surfaces.values() {
                min_x = min_x.min(b.x);
                min_y = min_y.min(b.y);
                max_x = max_x.max(b.x.saturating_add(b.width as i32));
                max_y = max_y.max(b.y.saturating_add(b.height as i32));
            }
            self.virtual_desktop = VirtualDesktopBounds {
                left: min_x,
                top: min_y,
                width: (max_x - min_x).max(1) as u32,
                height: (max_y - min_y).max(1) as u32,
            };
        }
        self.last_synced_os_vd = Some(live_vd);
        updated
    }

    /// Queries live Win32 `DEVMODEW` bounds for every tracked GDI device name.
    #[cfg(windows)]
    pub fn resync_display_surfaces_from_os(&mut self, live_vd: VirtualDesktopBounds) -> usize {
        self.resync_display_surfaces_with(live_vd, windows_input::query_gdi_device_bounds)
    }

    /// Registers or updates the bounds of a seamless window surface keyed by `window_id`.
    pub fn register_seamless_window(&mut self, meta: &SeamlessWindowMetadata) {
        self.surfaces.insert(meta.window_id, meta.bounds);
    }

    /// Removes a seamless window surface; display surfaces are not affected.
    pub fn remove_surface(&mut self, surface_id: u64) {
        self.surfaces.remove(&surface_id);
    }

    /// Converts normalized `[0.0, 1.0]` coordinates on `surface_id` into Win32 virtual-desktop
    /// normalized `[0, 65535]` coordinates for `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`.
    ///
    /// Uses [`Self::virtual_desktop`] as the bounding box; live Windows injection passes the
    /// real OS `SM_*VIRTUALSCREEN` rectangle through
    /// [`Self::map_to_win32_virtual_desktop_with_bounds`].
    pub fn map_to_win32_virtual_desktop(
        &self,
        surface_id: u64,
        norm_x: f32,
        norm_y: f32,
    ) -> Option<(i32, i32)> {
        self.map_to_win32_virtual_desktop_with_bounds(
            surface_id,
            norm_x,
            norm_y,
            self.virtual_desktop,
        )
    }

    /// Converts normalized `[0.0, 1.0]` coordinates on `surface_id` into Win32 virtual-desktop
    /// `[0, 65535]` coordinates against an explicit virtual-desktop bounding box `vd`.
    ///
    /// Uses pixel-center `floor((offset + 0.5) * 65536 / len)` mapping so Win32's kernel inverse
    /// `floor(abs * len / 65536)` lands on the exact target pixel without systematic rounding bias,
    /// while pinning exact boundary pixels to `0` and `65535`. Seamless window surfaces take
    /// precedence over display surfaces with the same id; unknown surfaces return `None`.
    pub fn map_to_win32_virtual_desktop_with_bounds(
        &self,
        surface_id: u64,
        norm_x: f32,
        norm_y: f32,
        vd: VirtualDesktopBounds,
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

        let map_axis = |p: f64, vd_min: i32, vd_len: u32| -> i32 {
            if vd_len <= 1 || p <= vd_min as f64 {
                return 0;
            }
            if p >= vd_min as f64 + (vd_len - 1) as f64 {
                return 65535;
            }
            (((p - vd_min as f64) + 0.5) * 65536.0 / vd_len as f64)
                .floor()
                .clamp(0.0, 65535.0) as i32
        };

        Some((
            map_axis(px, vd.left, vd.width),
            map_axis(py, vd.top, vd.height),
        ))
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

    #[test]
    fn explicit_os_virtual_desktop_bounds_prevent_excluded_monitor_shift() {
        // Session topology only exposes display 1 (1920x1080 at x=0), while the real OS virtual
        // desktop also includes an excluded monitor to its left (-1920..0).
        let mut mapper = SurfaceCoordinateMapper::default();
        mapper.update_from_topology(&topology(vec![display(1, 0, 0, 1920, 1080)]));
        let os_vd = VirtualDesktopBounds {
            left: -1920,
            top: 0,
            width: 3840,
            height: 1080,
        };
        let (abs_x, abs_y) = mapper
            .map_to_win32_virtual_desktop_with_bounds(1, 0.0, 0.0, os_vd)
            .expect("mapped against live OS bounds");
        let reconstructed_x = -1920 + ((abs_x as i64 * 3840) / 65536) as i32;
        let reconstructed_y = ((abs_y as i64 * 1080) / 65536) as i32;
        assert_eq!((reconstructed_x, reconstructed_y), (0, 0));
    }

    #[test]
    fn pixel_center_mapping_is_exact_bijection_across_1920x1080() {
        let mut mapper = SurfaceCoordinateMapper::default();
        mapper.update_from_topology(&topology(vec![display(0, 0, 0, 1920, 1080)]));
        let vd = mapper.virtual_desktop;
        for px in 0..1920u32 {
            let nx = px as f32 / 1919.0;
            let (abs_x, _) = mapper
                .map_to_win32_virtual_desktop_with_bounds(0, nx, 0.0, vd)
                .unwrap();
            let got_px = (abs_x as i64 * 1920) / 65536;
            assert_eq!(got_px, px as i64, "x mismatch at px={px} abs_x={abs_x}");
        }
        for py in 0..1080u32 {
            let ny = py as f32 / 1079.0;
            let (_, abs_y) = mapper
                .map_to_win32_virtual_desktop_with_bounds(0, 0.0, ny, vd)
                .unwrap();
            let got_py = (abs_y as i64 * 1080) / 65536;
            assert_eq!(got_py, py as i64, "y mismatch at py={py} abs_y={abs_y}");
        }
    }

    #[test]
    fn live_os_bounds_resync_aligns_three_screens_immediately_after_primary_swap() {
        let mut d0 = display(0, 0, 0, 1920, 1080);
        d0.name = r"\\.\DISPLAY1".into();
        let mut d100 = display(100, 1920, 0, 1920, 1080);
        d100.name = r"\\.\DISPLAY2".into();
        d100.is_virtual_idd = true;
        let mut d101 = display(101, 3840, 0, 2560, 1440);
        d101.name = r"\\.\DISPLAY3".into();
        d101.is_virtual_idd = true;
        let mut mapper = SurfaceCoordinateMapper::default();
        mapper.update_from_topology(&topology(vec![d0, d100, d101]));

        // Host swaps primary to DISPLAY2 (id 100) before the debounced poll commits.
        let live_vd = VirtualDesktopBounds {
            left: -1920,
            top: 0,
            width: 6400,
            height: 1440,
        };
        assert!(mapper.needs_os_bounds_resync(live_vd));
        let updated = mapper.resync_display_surfaces_with(live_vd, |name| match name {
            r"\\.\DISPLAY1" => Some(WindowBounds {
                x: -1920,
                y: 0,
                width: 1920,
                height: 1080,
            }),
            r"\\.\DISPLAY2" => Some(WindowBounds {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            }),
            r"\\.\DISPLAY3" => Some(WindowBounds {
                x: 1920,
                y: 0,
                width: 2560,
                height: 1440,
            }),
            _ => None,
        });
        assert_eq!(updated, 3);
        assert!(!mapper.needs_os_bounds_resync(live_vd));

        // Verify corners and center of every display round-trip with 0 pixel error.
        let expected_rects = [
            (0u64, -1920i32, 0i32, 1920u32, 1080u32),
            (100u64, 0, 0, 1920, 1080),
            (101u64, 1920, 0, 2560, 1440),
        ];
        for (sid, rx, ry, rw, rh) in expected_rects {
            for (nx, ny) in [(0.0f32, 0.0f32), (0.5, 0.5), (1.0, 1.0)] {
                let (abs_x, abs_y) = mapper
                    .map_to_win32_virtual_desktop_with_bounds(sid, nx, ny, live_vd)
                    .unwrap();
                let target_x = rx + (f64::from(nx) * f64::from(rw - 1)).round() as i32;
                let target_y = ry + (f64::from(ny) * f64::from(rh - 1)).round() as i32;
                let got_x =
                    live_vd.left + ((i64::from(abs_x) * i64::from(live_vd.width)) / 65536) as i32;
                let got_y =
                    live_vd.top + ((i64::from(abs_y) * i64::from(live_vd.height)) / 65536) as i32;
                assert!(
                    (got_x - target_x).abs() <= 1 && (got_y - target_y).abs() <= 1,
                    "sid={sid} n=({nx},{ny}) expected=({target_x},{target_y}) got=({got_x},{got_y})"
                );
            }
        }
        // Excluded extra monitor keeps live_vd != virtual_desktop, yet does not re-query endlessly.
        let vd_with_excluded = VirtualDesktopBounds {
            left: -3840,
            top: 0,
            width: 8320,
            height: 1440,
        };
        assert!(mapper.needs_os_bounds_resync(vd_with_excluded));
        let _ = mapper.resync_display_surfaces_with(vd_with_excluded, |_| None);
        assert!(!mapper.needs_os_bounds_resync(vd_with_excluded));
    }
}

/// Batch of held inputs to release: keys as `(scancode, vk_code, is_extended)` then buttons.
type ReleasedHeldBatch = (Vec<(u16, u16, bool)>, Vec<MouseButton>);

/// `MouseButton` with a fixed ordering so held buttons release deterministically from a `BTreeSet`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum OrderedMouseButton {
    /// Left mouse button.
    Left = 0,
    /// Right mouse button.
    Right = 1,
    /// Middle mouse button.
    Middle = 2,
    /// Back (XBUTTON1) mouse button.
    Back = 3,
    /// Forward (XBUTTON2) mouse button.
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
/// modifiers/buttons if a session disconnects mid-press. Not internally synchronized; use from one
/// thread at a time.
pub struct Win32InputInjector {
    /// Maps protocol surface-relative coordinates to Win32 virtual-desktop coordinates.
    mapper: SurfaceCoordinateMapper,
    /// When true, events are recorded in `last_events` instead of being injected.
    dry_run: bool,
    /// Cumulative count of `InputEvent` values processed.
    injected_count: u64,
    /// Count of atomic dispatch calls (real or simulated `InputBatch` sends).
    atomic_send_calls: u64,
    /// Ring buffer of the latest dry-run events, oldest first, capped at 128 entries.
    last_events: Vec<InputEvent>,
    /// Currently depressed keys as `(scancode, vk_code, is_extended)`.
    held_keys: BTreeSet<(u16, u16, bool)>,
    /// Currently depressed mouse buttons, including touch/stylus left-button synthesis.
    held_buttons: BTreeSet<OrderedMouseButton>,
    /// Lazily connected session-scoped `SYSTEM` input pipe used when this process runs at Medium
    /// Integrity so Task Manager (`Taskmgr.exe`) and elevated windows never block mouse/keyboard.
    #[cfg(windows)]
    elevated_bridge: Option<crate::console_handoff::ElevatedInputBridge>,
    /// Timestamp of the last failed `ElevatedInputBridge::connect` attempt (5 s retry backoff).
    #[cfg(windows)]
    last_bridge_error_at: Option<std::time::Instant>,
}

impl Default for Win32InputInjector {
    fn default() -> Self {
        Self::new()
    }
}

impl Win32InputInjector {
    /// Creates an injector with default coordinate bounds; `dry_run` is on for non-Windows targets.
    pub fn new() -> Self {
        Self {
            mapper: SurfaceCoordinateMapper::default(),
            dry_run: !cfg!(windows),
            injected_count: 0,
            atomic_send_calls: 0,
            last_events: Vec::new(),
            held_keys: BTreeSet::new(),
            held_buttons: BTreeSet::new(),
            #[cfg(windows)]
            elevated_bridge: None,
            #[cfg(windows)]
            last_bridge_error_at: None,
        }
    }

    /// Sets the `dry_run` flag directly and returns the updated injector.
    ///
    /// Unlike the clipboard manager this does not force dry-run on non-Windows targets; those
    /// targets only count events in `inject_batch` regardless of the flag.
    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    /// Returns whether input events are recorded in memory instead of injected.
    pub fn is_dry_run(&self) -> bool {
        self.dry_run
    }

    /// Returns mutable access to the coordinate mapper used to refresh topology and window bounds.
    pub fn mapper_mut(&mut self) -> &mut SurfaceCoordinateMapper {
        &mut self.mapper
    }

    /// Returns the cumulative number of input events processed by `inject_batch` or `inject_event`.
    pub fn injected_count(&self) -> u64 {
        self.injected_count
    }

    /// Number of atomic Win32 `SendInput` syscalls issued (1 per non-empty `InputBatch`).
    ///
    /// In `dry_run` mode each non-empty `inject_batch` increments this once as well, while
    /// `release_all_held` does not increment it.
    pub fn atomic_send_calls(&self) -> u64 {
        self.atomic_send_calls
    }

    /// Returns the events recorded in `dry_run` mode, oldest first, capped at the latest 128.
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

    /// Appends `event` to the dry-run record, dropping the oldest entry beyond 128 events.
    fn record_dry_run_event(&mut self, event: &InputEvent) {
        if self.last_events.len() >= 128 {
            self.last_events.remove(0);
        }
        self.last_events.push(event.clone());
    }

    /// Updates `held_keys` / `held_buttons` for `event`. When `event` is `InputEvent::ReleaseAllKeys`,
    /// drains and returns `(released_keys, released_buttons)` in deterministic release order.
    ///
    /// Releasing a key removes the exact `(scancode, vk_code, is_extended)` tuple, then also drops
    /// entries matching only the non-zero scancode (or the vk code and extended flag when the
    /// scancode is 0) so slightly mismatched key-up events cannot leave a key held. Touch and
    /// stylus contact mirror the left mouse button.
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

    /// Empties the held sets and returns the keys in reverse order followed by all buttons.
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
    ///
    /// On Windows the thread is first synchronized to the active input desktop. In `dry_run`
    /// mode synthetic release events are appended to the dry-run record instead. The held sets are
    /// drained before dispatching, so a dispatch error does not release them a second time.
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
            let mut all_inputs = Vec::with_capacity(released_total);
            windows_input::append_release_inputs(&keys, &buttons, &mut all_inputs);
            if !all_inputs.is_empty() {
                self.dispatch_win32_inputs(&all_inputs)?;
                self.atomic_send_calls += 1;
            }
        }
        Ok(released_total)
    }

    /// Coalesces an entire `InputBatch` into a **single atomic Win32 `SendInput` call** so
    /// multi-key remote hotkey chords execute atomically without OS scheduler interleaving.
    ///
    /// Events are processed in order; `InputEvent::ReleaseAllKeys` expands into releases for all
    /// held keys and buttons and adds no input of its own. Returns the number of events consumed,
    /// not the number of Win32 `INPUT` structs. On Windows the thread is synchronized to the active
    /// input desktop before dispatch, and `InputPowerError::InputFailed` is returned when
    /// `SendInput` reports zero events sent. On non-Windows targets only counters are updated.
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
            let vd = windows_input::live_win32_virtual_desktop_bounds()
                .unwrap_or(self.mapper.virtual_desktop);
            if self.mapper.needs_os_bounds_resync(vd) {
                let _ = self.mapper.resync_display_surfaces_from_os(vd);
            }
            let mut all_inputs = Vec::with_capacity(events.len() * 2);
            for (index, ev) in events.iter().enumerate() {
                self.injected_count += 1;
                if let Some((keys, buttons)) = self.update_held_tracker(ev) {
                    windows_input::append_release_inputs(&keys, &buttons, &mut all_inputs);
                } else {
                    windows_input::append_event_inputs_with_bounds(
                        &self.mapper,
                        vd,
                        ev,
                        &mut all_inputs,
                    );
                }
                let cross_packet_drag_release = !self.held_buttons.is_empty()
                    && matches!(
                        ev,
                        InputEvent::MouseMoveAbsolute { .. } | InputEvent::MouseMoveRelative { .. }
                    )
                    && matches!(
                        events.get(index + 1),
                        Some(InputEvent::MouseButton { pressed: false, .. })
                    );
                if (should_flush_mouse_drag_segment_after(index, events)
                    || cross_packet_drag_release)
                    && !all_inputs.is_empty()
                {
                    self.dispatch_win32_inputs(&all_inputs)?;
                    self.atomic_send_calls += 1;
                    all_inputs.clear();
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
            if !all_inputs.is_empty() {
                self.dispatch_win32_inputs(&all_inputs)?;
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

    /// Dispatches `inputs` either directly in-process (when already running elevated or as
    /// `LocalSystem`) or through the session-scoped `ElevatedInputBridge` so Task Manager and
    /// other High-Integrity / `uiAccess` windows never drop mouse or keyboard control due to UIPI.
    #[cfg(windows)]
    fn dispatch_win32_inputs(
        &mut self,
        inputs: &[windows::Win32::UI::Input::KeyboardAndMouse::INPUT],
    ) -> Result<(), InputPowerError> {
        static SELF_HAS_HIGH_OR_SYSTEM_INTEGRITY: std::sync::OnceLock<bool> =
            std::sync::OnceLock::new();
        let already_privileged = *SELF_HAS_HIGH_OR_SYSTEM_INTEGRITY.get_or_init(|| {
            crate::console_handoff::is_elevated()
                || crate::console_handoff::is_current_process_system()
        });

        if !already_privileged {
            if self.elevated_bridge.is_none() {
                let retry_allowed = self
                    .last_bridge_error_at
                    .is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(5));
                if retry_allowed && crate::console_handoff::is_handoff_ready() {
                    match crate::console_handoff::ElevatedInputBridge::connect() {
                        Ok(bridge) => {
                            self.elevated_bridge = Some(bridge);
                            self.last_bridge_error_at = None;
                        }
                        Err(err) => {
                            tracing::warn!(
                                "UIPI elevated input bridge unavailable, falling back to in-process SendInput: {err}"
                            );
                            self.last_bridge_error_at = Some(std::time::Instant::now());
                        }
                    }
                }
            }

            if let Some(bridge) = self.elevated_bridge.as_mut() {
                match bridge.send_inputs(inputs) {
                    Ok(()) => return Ok(()),
                    Err(err) => {
                        tracing::warn!(
                            "UIPI elevated input bridge disconnected ({err}); falling back to in-process SendInput"
                        );
                        self.elevated_bridge = None;
                        self.last_bridge_error_at = Some(std::time::Instant::now());
                    }
                }
            }
        }

        windows_input::sync_thread_to_input_desktop();
        windows_input::dispatch_atomic_inputs(inputs)
    }

    /// Injects a single event through `inject_batch`.
    pub fn inject_event(&mut self, event: &InputEvent) -> Result<(), InputPowerError> {
        let _ = self.inject_batch(std::slice::from_ref(event))?;
        Ok(())
    }
}

impl Drop for Win32InputInjector {
    fn drop(&mut self) {
        // Best-effort failsafe: release any still-held keys/buttons so a dropped session cannot
        // leave modifiers or mouse buttons stuck on the host.
        if !self.dry_run && (!self.held_keys.is_empty() || !self.held_buttons.is_empty()) {
            let _ = self.release_all_held();
        } else {
            self.held_keys.clear();
            self.held_buttons.clear();
        }
    }
}

/// Session 0 / Host Power Manager executing `HostPowerCommand` safely.
///
/// In `dry_run` mode (forced on non-Windows targets) commands are only logged and recorded. On
/// Windows the backend performs the requested shutdown, reboot, sleep, hibernate, lock, or SAS
/// action; `SendCtrlAltDel` only works when the host runs as a Session 0 service.
pub struct PowerManager {
    /// When true, commands are recorded without touching the OS.
    dry_run: bool,
    /// Every command passed to `execute`, in call order (including dry-run and failed attempts).
    executed_commands: Vec<HostPowerCommand>,
}

impl Default for PowerManager {
    fn default() -> Self {
        Self::new(false)
    }
}

impl PowerManager {
    /// Creates a power manager; `dry_run` is forced on for non-Windows targets.
    pub fn new(dry_run: bool) -> Self {
        Self {
            dry_run: dry_run || !cfg!(windows),
            executed_commands: Vec::new(),
        }
    }

    /// Returns all power commands attempted so far, in call order.
    pub fn executed_commands(&self) -> &[HostPowerCommand] {
        &self.executed_commands
    }

    /// Records and executes `cmd`, returning an error if the Win32 power call fails.
    ///
    /// The command is recorded before execution, so failed and dry-run attempts are included.
    /// In `dry_run` mode the call returns `Ok(())` without touching the OS.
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

/// Decides whether a live Windows `SendInput` batch should flush immediately after `events[index]`
/// so `explorer.exe`'s `DragDetect` observes button-down, drag-motion and button-up transitions
/// across distinct input ticks. Pure key/button chords (such as `[Key, Key, Key, LeftDown,
/// RightDown]`) and simple `[Move, LeftDown]` click prefixes stay in one atomic call.
pub(crate) fn should_flush_mouse_drag_segment_after(index: usize, events: &[InputEvent]) -> bool {
    let Some(current) = events.get(index) else {
        return false;
    };
    let Some(next) = events.get(index + 1) else {
        return false;
    };
    let is_move = |ev: &InputEvent| {
        matches!(
            ev,
            InputEvent::MouseMoveAbsolute { .. } | InputEvent::MouseMoveRelative { .. }
        )
    };
    let is_btn_up = |ev: &InputEvent| matches!(ev, InputEvent::MouseButton { pressed: false, .. });
    if matches!(current, InputEvent::MouseButton { pressed: true, .. })
        && (is_move(next) || is_btn_up(next))
    {
        return true;
    }
    if is_move(current) && is_btn_up(next) {
        return events[..index]
            .iter()
            .any(|ev| matches!(ev, InputEvent::MouseButton { pressed: true, .. }));
    }
    false
}

/// Helper converting scroll delta into Win32 `WHEEL_DELTA` (120 units per notch).
///
/// Multiplies `delta` by 120 for notch-based scrolling, or by 3 when `is_pixel_precise` is true,
/// rounding to the nearest integer. Tiny deltas can round to zero; callers skip zero inputs.
pub fn wheel_delta_to_win32(delta: f32, is_pixel_precise: bool) -> i32 {
    if is_pixel_precise {
        (delta * 3.0).round() as i32
    } else {
        (delta * 120.0).round() as i32
    }
}

/// Maps `MouseButton` + `pressed` to Win32 `(mouse_flags, mouse_data)`.
///
/// X buttons (`Back`, `Forward`) use `MOUSEEVENTF_XDOWN`/`MOUSEEVENTF_XUP` with `XBUTTON1` or
/// `XBUTTON2` in `mouse_data`; the other buttons pass `0`.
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
///
/// Returns `Some(true)` for `Down`, `Some(false)` for `Up` and `Cancel`, and `None` for `Move`.
pub fn touch_phase_mouse_transition(phase: TouchPhase) -> Option<bool> {
    match phase {
        TouchPhase::Down => Some(true),
        TouchPhase::Up | TouchPhase::Cancel => Some(false),
        TouchPhase::Move => None,
    }
}

#[cfg(windows)]
pub mod windows_input {
    //! Windows-only `SendInput` construction helpers and the `user32` input-desktop FFI used by
    //! [`super::Win32InputInjector`].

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
        InputPowerError, PRISMA_INJECTED_MAGIC, SurfaceCoordinateMapper, VirtualDesktopBounds,
        mouse_button_to_win32_flags, touch_phase_mouse_transition, wheel_delta_to_win32,
    };

    // SAFETY: The declared signatures mirror the `user32.dll` exports and are only called inside
    // `unsafe` blocks with handles checked for null and closed on every path.
    #[link(name = "user32")]
    unsafe extern "system" {
        /// Opens the desktop currently receiving user input, or returns a null handle.
        fn OpenInputDesktop(flags: u32, inherit: i32, desired_access: u32) -> *mut c_void;
        /// Assigns `desktop` as the calling thread's desktop; returns non-zero on success.
        fn SetThreadDesktop(desktop: *mut c_void) -> i32;
        /// Closes a desktop handle opened by `OpenInputDesktop`; returns non-zero on success.
        fn CloseDesktop(desktop: *mut c_void) -> i32;
        /// Reads Win32 system metrics (used for live `SM_*VIRTUALSCREEN` bounds).
        fn GetSystemMetrics(index: i32) -> i32;
    }

    /// Reads the live Win32 virtual desktop bounds (`SM_*VIRTUALSCREEN`).
    ///
    /// Using the live OS bounds guarantees `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`
    /// stays accurate even when a session excludes or temporarily suspends one or more monitors.
    pub fn live_win32_virtual_desktop_bounds() -> Option<VirtualDesktopBounds> {
        const SM_XVIRTUALSCREEN: i32 = 76;
        const SM_YVIRTUALSCREEN: i32 = 77;
        const SM_CXVIRTUALSCREEN: i32 = 78;
        const SM_CYVIRTUALSCREEN: i32 = 79;
        // SAFETY: `GetSystemMetrics` takes integer metric IDs and no pointers.
        unsafe {
            let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let width = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let height = GetSystemMetrics(SM_CYVIRTUALSCREEN);
            if width > 0 && height > 0 {
                Some(VirtualDesktopBounds {
                    left,
                    top,
                    width: width as u32,
                    height: height as u32,
                })
            } else {
                None
            }
        }
    }

    /// Queries the live Win32 virtual-desktop rectangle of one GDI display device name.
    pub fn query_gdi_device_bounds(device_name: &str) -> Option<prismadesk_proto::WindowBounds> {
        use windows::Win32::Graphics::Gdi::{
            DEVMODEW, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS, EnumDisplaySettingsExW,
        };
        use windows::core::PCWSTR;

        let wide: Vec<u16> = device_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: `wide` is NUL-terminated for the call and `dm.dmSize` is initialized.
        let ok = unsafe {
            EnumDisplaySettingsExW(
                PCWSTR(wide.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut dm,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
            .as_bool()
        };
        if !ok || dm.dmPelsWidth == 0 || dm.dmPelsHeight == 0 {
            return None;
        }
        // SAFETY: successful `EnumDisplaySettingsExW` populates the `dmPosition` arm.
        let pos = unsafe { dm.Anonymous1.Anonymous2.dmPosition };
        Some(prismadesk_proto::WindowBounds {
            x: pos.x,
            y: pos.y,
            width: dm.dmPelsWidth,
            height: dm.dmPelsHeight,
        })
    }

    /// Switches the calling thread to the currently active input desktop (`WinSta0\Default` or
    /// `WinSta0\Winlogon`) so `SendInput` works on Lock/Login screens and UAC prompts when running
    /// under `PrismaDeskService` (`SYSTEM`).
    ///
    /// Best effort: failures are ignored and the thread stays on its current desktop. Must be
    /// called
    /// on the same thread that will call `SendInput`; the opened desktop handle is closed right
    /// after `SetThreadDesktop`, which keeps the desktop assignment valid.
    pub fn sync_thread_to_input_desktop() {
        const GENERIC_ALL: u32 = 0x1000_0000;
        const DESKTOP_SWITCHDESKTOP: u32 = 0x0100;
        // SAFETY: `desk` is checked for null before use and closed after `SetThreadDesktop`; no
        // pointer outlives the block.
        unsafe {
            let desk = OpenInputDesktop(0, 0, GENERIC_ALL | DESKTOP_SWITCHDESKTOP);
            if !desk.is_null() {
                let _ = SetThreadDesktop(desk);
                let _ = CloseDesktop(desk);
            }
        }
    }

    /// Builds a Win32 mouse `INPUT` stamped with [`PRISMA_INJECTED_MAGIC`] in `dwExtraInfo`.
    ///
    /// `dx`/`dy` are absolute virtual-desktop coordinates when `MOUSEEVENTF_ABSOLUTE` is set, or
    /// relative movement otherwise; `mouse_data` carries wheel deltas or X-button ids.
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

    /// Builds a Win32 keyboard `INPUT` stamped with [`PRISMA_INJECTED_MAGIC`] in `dwExtraInfo`.
    ///
    /// The injector sets either `wVk` or `wScan` (with `KEYEVENTF_SCANCODE`); `time` is left at 0.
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

    /// Appends mouse-button-up inputs for `buttons`, then key-up inputs for `keys`.
    ///
    /// A key with a non-zero `scancode` is released by scancode (`KEYEVENTF_SCANCODE`, `wVk` 0);
    /// otherwise its virtual-key code is used. `is_extended` adds `KEYEVENTF_EXTENDEDKEY`.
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

    /// Translates one `InputEvent` into Win32 `INPUT` structs appended to `inputs`.
    ///
    /// Absolute mouse moves and touch/stylus contacts resolve their surface through `mapper` and
    /// add nothing when the surface is unknown. Relative moves pass `dx`/`dy` straight through,
    /// wheel deltas are converted with `wheel_delta_to_win32` and skipped when they round to zero,
    /// and `UnicodeText` emits a down/up pair per UTF-16 code unit with `KEYEVENTF_UNICODE`.
    /// `ReleaseAllKeys` adds nothing; it is expanded by `Win32InputInjector`.
    pub fn append_event_inputs(
        mapper: &SurfaceCoordinateMapper,
        event: &InputEvent,
        inputs: &mut Vec<INPUT>,
    ) {
        append_event_inputs_with_bounds(mapper, mapper.virtual_desktop, event, inputs);
    }

    /// Translates one `InputEvent` into Win32 `INPUT` structs against explicit virtual-desktop
    /// bounds `vd`.
    pub fn append_event_inputs_with_bounds(
        mapper: &SurfaceCoordinateMapper,
        vd: VirtualDesktopBounds,
        event: &InputEvent,
        inputs: &mut Vec<INPUT>,
    ) {
        match event {
            InputEvent::MouseMoveAbsolute {
                surface_id,
                norm_x,
                norm_y,
            } => {
                let Some((abs_x, abs_y)) = mapper.map_to_win32_virtual_desktop_with_bounds(
                    *surface_id,
                    *norm_x,
                    *norm_y,
                    vd,
                ) else {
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
                let Some((abs_x, abs_y)) = mapper.map_to_win32_virtual_desktop_with_bounds(
                    *surface_id,
                    *norm_x,
                    *norm_y,
                    vd,
                ) else {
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

    /// Submits all `inputs` in a single `SendInput` call so a chord is inserted atomically.
    ///
    /// Returns `Ok(())` for an empty slice. Only a zero return value is treated as failure, which
    /// yields [`InputPowerError::InputFailed`] with a note about UIPI or a non-elevated session.
    pub fn dispatch_atomic_inputs(inputs: &[INPUT]) -> Result<(), InputPowerError> {
        if inputs.is_empty() {
            return Ok(());
        }
        // SAFETY: `inputs` is a valid slice of initialized `INPUT` structs and the element size
        // passed to `SendInput` is `size_of::<INPUT>()`.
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
    ///
    /// Only `append_event_inputs` output is inspected (no synthetic release inputs), and the active
    /// branch of the `INPUT` union is chosen from `type` before reading `dwExtraInfo`.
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
            // SAFETY: `make_mouse_input`/`make_keybd_input` initialized the union member that
            // matches `inp.r#type`, so reading its `dwExtraInfo` field is valid.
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
    //! Windows-only implementation of [`super::PowerManager`] commands through Win32 power,
    //! shutdown, and SAS APIs.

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

    /// Enables `SeShutdownPrivilege` on the current process token, returning an error if the token
    /// cannot be opened, the privilege LUID cannot be looked up, or `AdjustTokenPrivileges` fails.
    ///
    /// The token handle is closed on every path after a successful open.
    fn enable_shutdown_privilege() -> Result<(), InputPowerError> {
        // SAFETY: The token handle and LUID are stack-local; the token is closed on every path
        // after
        // `OpenProcessToken` succeeds, and `AdjustTokenPrivileges` receives a valid stack buffer.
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

    /// Executes one `HostPowerCommand` through the corresponding Win32 API.
    ///
    /// `Shutdown` and `Reboot` best-effort enable `SeShutdownPrivilege` (logging a warning on
    /// failure) and call `InitiateSystemShutdownExW` with a PrismaDesk message and the requested
    /// force flag; `Sleep`/`Hibernate` call `SetSuspendState(0)`/`SetSuspendState(1)` and fail on
    /// a zero return; `LockWorkstation` calls `LockWorkStation`. `SendCtrlAltDel` loads `sas.dll`
    /// and calls `SendSAS(FALSE)`, which Windows only honors for a process running as a Session 0
    /// service. Errors are reported as [`InputPowerError::PowerCommandFailed`].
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
                // SAFETY: `msg` is a NUL-terminated UTF-16 buffer alive for the call and the
                // remaining arguments are plain flags; the shutdown privilege was requested above.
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
                // SAFETY: `msg` is a NUL-terminated UTF-16 buffer alive for the call and the
                // remaining arguments are plain flags; the shutdown privilege was requested above.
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
                // SAFETY: `SetSuspendState` takes three integer flags and no pointers.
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
                // SAFETY: `SetSuspendState` takes three integer flags and no pointers.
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
                // SAFETY: `LockWorkStation` takes no arguments and has no preconditions.
                unsafe { LockWorkStation() }.map_err(|e| InputPowerError::PowerCommandFailed {
                    command: "LockWorkstation".into(),
                    reason: e.to_string(),
                })
            }
            HostPowerCommand::SendCtrlAltDel => {
                // Official Windows Session 0 service API: sas.dll!SendSAS(FALSE)
                // SAFETY: Loading a system DLL by name; `lib` stays alive while the symbol is used.
                let lib = unsafe { Library::new("sas.dll") }.map_err(|e| {
                    InputPowerError::PowerCommandFailed {
                        command: "SendCtrlAltDel".into(),
                        reason: format!("load sas.dll: {e}"),
                    }
                })?;
                // SAFETY: The resolved `SendSAS` export has the Windows signature
                // `BOOL SendSAS(BOOL AsUser)`; `lib` outlives the call and `0` (`FALSE`) marks the
                // caller as a Session 0 service.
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

#[cfg(test)]
mod tests {
    use super::*;

    fn segment_count(events: &[InputEvent]) -> usize {
        if events.is_empty() {
            return 0;
        }
        let mut segments = 1usize;
        for idx in 0..events.len() {
            if should_flush_mouse_drag_segment_after(idx, events) {
                segments += 1;
            }
        }
        segments
    }

    #[test]
    fn mouse_drag_segmentation_keeps_chords_atomic_and_splits_drag_phases() {
        let key = |scancode, vk_code| InputEvent::KeyboardKey {
            scancode,
            vk_code,
            pressed: true,
            is_extended: false,
        };
        let mv = |x, y| InputEvent::MouseMoveAbsolute {
            surface_id: 0,
            norm_x: x,
            norm_y: y,
        };
        let btn = |button, pressed| InputEvent::MouseButton {
            surface_id: 0,
            button,
            pressed,
        };

        assert_eq!(
            segment_count(&[
                key(0x1D, 0xA2),
                key(0x2A, 0xA0),
                key(0x1F, 0x53),
                btn(MouseButton::Left, true),
                btn(MouseButton::Right, true),
            ]),
            1,
            "5-event key+button chord must stay atomic"
        );
        assert_eq!(
            segment_count(&[mv(0.2, 0.2), btn(MouseButton::Left, true)]),
            1,
            "[Move, LeftDown] must stay atomic"
        );
        assert_eq!(
            segment_count(&[mv(0.2, 0.2), btn(MouseButton::Left, true), mv(0.5, 0.5)]),
            2,
            "[Move, LeftDown, Move] must split into 2 segments"
        );
        assert_eq!(
            segment_count(&[
                mv(0.2, 0.2),
                btn(MouseButton::Left, true),
                mv(0.5, 0.5),
                btn(MouseButton::Left, false),
            ]),
            3,
            "[Move, LeftDown, Move, LeftUp] must split into 3 segments"
        );
        assert_eq!(
            segment_count(&[
                mv(0.2, 0.2),
                btn(MouseButton::Left, true),
                btn(MouseButton::Left, false)
            ]),
            2,
            "[Move, LeftDown, LeftUp] must split between down and up"
        );
    }
}
