//! Native local-display enumeration, independent of egui and encoder constraints.
//!
//! `enumerate_local_displays` is the crate-internal entry point; the connecting side calls it
//! when building the local monitor list for host display reconciliation. Widths and heights are
//! the current pixel dimensions reported by each platform. They are deliberately not rounded to
//! even dimensions; any encoder-specific adjustment belongs to capability negotiation.
//!
//! Supported platforms are Windows (`EnumDisplayMonitors` / `EnumDisplaySettingsExW` /
//! `GetDpiForMonitor`) and macOS (`CGGetActiveDisplayList`); other targets return an error.
//! Positions are in desktop virtual-screen pixel coordinates and may be negative for monitors
//! placed left of or above the primary display. Refresh rates are whole hertz. The DPI field is a
//! percentage where 100 means 96 DPI on Windows. On macOS it reflects the ratio of backing
//! pixels to logical points for each display.

/// One active local display with its geometry, mode and scaling.
///
/// Values come from the platform implementation and are normalized by `normalize_displays`, so
/// `display_index` is contiguous from zero in primary-first spatial order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalDisplay {
    /// Local OS output identity for saved modes. Never sent to the host.
    pub device_key: String,
    /// Zero-based contiguous index assigned after primary-first spatial ordering.
    pub display_index: u32,
    /// Left edge in desktop virtual-screen pixel coordinates; may be negative.
    pub desktop_x: i32,
    /// Top edge in desktop virtual-screen pixel coordinates; may be negative.
    pub desktop_y: i32,
    /// Current pixel width as reported by the OS; not rounded to even dimensions.
    pub width: u32,
    /// Current pixel height as reported by the OS; not rounded to even dimensions.
    pub height: u32,
    /// Current refresh rate in whole hertz.
    pub refresh_hz: u16,
    /// UI scaling as a percentage where 100 means 96 DPI (for example 125 for 120 DPI).
    ///
    /// On macOS this is the display mode's pixel-to-logical ratio (for example 200 on a Retina
    /// 2x display) so the remote host does not size the desktop to raw backing pixels at 100%.
    pub dpi_scale_percent: u16,
    /// True for the OS primary display, which sorts before every other display.
    pub is_primary: bool,
}

/// Raw macOS CoreGraphics geometry for one active display (logical points + backing pixels).
///
/// Kept independent of `crate::satellite_win` because integration tests include this module via
/// `#[path = "../src/local_displays.rs"]`.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)]
pub struct LocalDisplayBounds {
    /// CoreGraphics display identifier (`CGDirectDisplayID`).
    pub display_id: u32,
    /// Left edge of `CGDisplayBounds` in macOS logical points.
    pub origin_x: f64,
    /// Top edge of `CGDisplayBounds` in macOS logical points.
    pub origin_y: f64,
    /// Logical point width of `CGDisplayBounds`.
    pub logical_width: f64,
    /// Logical point height of `CGDisplayBounds`.
    pub logical_height: f64,
    /// Backing pixel width of the display's current mode.
    pub pixel_width: u32,
    /// Backing pixel height of the display's current mode (excluding any macOS notch safe-area
    /// band when queried for client projection).
    pub pixel_height: u32,
    /// Top safe-area inset in macOS logical points (e.g. `37.0` on a notched MacBook Pro built-in
    /// display; `0.0` on unnotched displays, external monitors, and Windows).
    pub safe_top_inset_pt: f64,
    /// Whether this display is `CGMainDisplayID`.
    pub is_primary: bool,
    /// Original index returned by `CGGetActiveDisplayList`, matching `winit`'s monitor ordering
    /// for `ViewportCommand::SetMonitor`.
    pub os_monitor_index: usize,
}

/// Computes the usable display height after subtracting a macOS top safe-area (notch) inset.
///
/// The calculation is idempotent: whether AppKit reports the full screen frame plus a positive
/// `safeAreaInsets.top`, or a compatibility-mode frame already shrunk below the notch with zero
/// safe-area inset, or a user-selected notch-free resolution, the returned `(usable_pixel_height,
/// top_inset_pt)` matches the full-screen canvas without double subtraction.
#[allow(dead_code)]
pub fn compute_usable_display_height(
    cg_logical_height: f64,
    pixel_height: u32,
    ns_frame_height_pt: Option<f64>,
    safe_top_pt: f64,
) -> (u32, f64) {
    if !cg_logical_height.is_finite() || cg_logical_height <= 1.0 || pixel_height <= 1 {
        return (pixel_height, 0.0);
    }
    let clean_safe_top = if safe_top_pt.is_finite() && safe_top_pt > 0.0 {
        safe_top_pt
    } else {
        0.0
    };
    let frame_h = ns_frame_height_pt
        .filter(|h| h.is_finite() && *h > 1.0)
        .unwrap_or(cg_logical_height);
    let usable_logical_h = (frame_h - clean_safe_top).min(cg_logical_height);
    let top_inset_pt = (cg_logical_height - usable_logical_h).max(0.0);
    if top_inset_pt < 0.5 || top_inset_pt >= cg_logical_height * 0.25 {
        return (pixel_height, 0.0);
    }
    let pixel_scale_y = f64::from(pixel_height) / cg_logical_height;
    let inset_px = (top_inset_pt * pixel_scale_y).round() as u32;
    let usable_px = pixel_height.saturating_sub(inset_px);
    if usable_px < 480 {
        return (pixel_height, 0.0);
    }
    (usable_px, top_inset_pt)
}

/// Refreshes cached platform display metrics that must be read on the UI main thread.
///
/// On macOS this snapshots `NSScreen.frame` and `NSScreen.safeAreaInsets` so background
/// connection threads can compute notch-free projection resolutions without blocking on the main
/// queue. On other platforms this is a no-op.
#[allow(dead_code)]
pub fn refresh_platform_display_metrics() {
    #[cfg(target_os = "macos")]
    imp::refresh_screen_safe_area_cache();
}

/// Computes non-overlapping desktop pixel coordinates `(desktop_x, desktop_y)` from macOS
/// CoreGraphics logical bounds and backing pixel dimensions.
///
/// The primary display (or index 0 when none is marked primary) is anchored at `(0, 0)`.
/// Edge-adjacent monitors snap flush in pixel space while preserving top/bottom/left/right
/// alignment; isolated or overlapping monitors are pushed apart until no two rectangles intersect.
#[allow(dead_code)]
pub fn compute_pixel_desktop_positions(bounds: &[LocalDisplayBounds]) -> Vec<(i32, i32)> {
    const EDGE_TOLERANCE_PT: f64 = 2.0;

    fn ranges_overlap(a0: f64, a1: f64, b0: f64, b1: f64) -> bool {
        a0.max(b0) < a1.min(b1)
    }

    fn align_axis(
        a_log_start: f64,
        a_log_len: f64,
        a_px_start: i32,
        a_px_len: u32,
        b_log_start: f64,
        b_log_len: f64,
        b_px_len: u32,
    ) -> i32 {
        let a_log_end = a_log_start + a_log_len;
        let b_log_end = b_log_start + b_log_len;
        if (b_log_start - a_log_start).abs() <= EDGE_TOLERANCE_PT {
            a_px_start
        } else if (b_log_end - a_log_end).abs() <= EDGE_TOLERANCE_PT {
            a_px_start
                .saturating_add(a_px_len as i32)
                .saturating_sub(b_px_len as i32)
        } else {
            let scale = if a_log_len.abs() > f64::EPSILON {
                f64::from(a_px_len) / a_log_len
            } else {
                1.0
            };
            a_px_start.saturating_add(((b_log_start - a_log_start) * scale).round() as i32)
        }
    }

    fn rects_intersect(ax: i32, ay: i32, aw: u32, ah: u32, bx: i32, by: i32, bw: u32, bh: u32) -> bool {
        let ax2 = i64::from(ax) + i64::from(aw.max(1));
        let ay2 = i64::from(ay) + i64::from(ah.max(1));
        let bx2 = i64::from(bx) + i64::from(bw.max(1));
        let by2 = i64::from(by) + i64::from(bh.max(1));
        i64::from(ax) < bx2 && i64::from(bx) < ax2 && i64::from(ay) < by2 && i64::from(by) < ay2
    }

    let n = bounds.len();
    if n == 0 {
        return Vec::new();
    }
    let anchor_idx = bounds.iter().position(|b| b.is_primary).unwrap_or(0);
    let mut placed: Vec<Option<(i32, i32)>> = vec![None; n];
    placed[anchor_idx] = Some((0, 0));
    let mut remaining = n - 1;

    while remaining > 0 {
        let mut snapped: Option<(usize, (i32, i32))> = None;
        'outer: for (i, b) in bounds.iter().enumerate() {
            if placed[i].is_some() {
                continue;
            }
            for (j, a) in bounds.iter().enumerate() {
                let Some((ax, ay)) = placed[j] else {
                    continue;
                };
                let y_overlap = ranges_overlap(
                    a.origin_y,
                    a.origin_y + a.logical_height,
                    b.origin_y,
                    b.origin_y + b.logical_height,
                );
                let x_overlap = ranges_overlap(
                    a.origin_x,
                    a.origin_x + a.logical_width,
                    b.origin_x,
                    b.origin_x + b.logical_width,
                );
                if y_overlap && (b.origin_x - (a.origin_x + a.logical_width)).abs() <= EDGE_TOLERANCE_PT {
                    let px_x = ax.saturating_add(a.pixel_width.max(1) as i32);
                    let px_y = align_axis(
                        a.origin_y,
                        a.logical_height,
                        ay,
                        a.pixel_height.max(1),
                        b.origin_y,
                        b.logical_height,
                        b.pixel_height.max(1),
                    );
                    snapped = Some((i, (px_x, px_y)));
                    break 'outer;
                }
                if y_overlap && ((b.origin_x + b.logical_width) - a.origin_x).abs() <= EDGE_TOLERANCE_PT {
                    let px_x = ax.saturating_sub(b.pixel_width.max(1) as i32);
                    let px_y = align_axis(
                        a.origin_y,
                        a.logical_height,
                        ay,
                        a.pixel_height.max(1),
                        b.origin_y,
                        b.logical_height,
                        b.pixel_height.max(1),
                    );
                    snapped = Some((i, (px_x, px_y)));
                    break 'outer;
                }
                if x_overlap && (b.origin_y - (a.origin_y + a.logical_height)).abs() <= EDGE_TOLERANCE_PT {
                    let px_y = ay.saturating_add(a.pixel_height.max(1) as i32);
                    let px_x = align_axis(
                        a.origin_x,
                        a.logical_width,
                        ax,
                        a.pixel_width.max(1),
                        b.origin_x,
                        b.logical_width,
                        b.pixel_width.max(1),
                    );
                    snapped = Some((i, (px_x, px_y)));
                    break 'outer;
                }
                if x_overlap && ((b.origin_y + b.logical_height) - a.origin_y).abs() <= EDGE_TOLERANCE_PT {
                    let px_y = ay.saturating_sub(b.pixel_height.max(1) as i32);
                    let px_x = align_axis(
                        a.origin_x,
                        a.logical_width,
                        ax,
                        a.pixel_width.max(1),
                        b.origin_x,
                        b.logical_width,
                        b.pixel_width.max(1),
                    );
                    snapped = Some((i, (px_x, px_y)));
                    break 'outer;
                }
            }
        }

        if let Some((idx, pos)) = snapped {
            placed[idx] = Some(pos);
            remaining -= 1;
            continue;
        }

        // Isolated monitor: attach flush to the anchor along the dominant relative direction.
        let a = &bounds[anchor_idx];
        let a_cx = a.origin_x + a.logical_width * 0.5;
        let a_cy = a.origin_y + a.logical_height * 0.5;
        let next_idx = bounds
            .iter()
            .enumerate()
            .filter(|(i, _)| placed[*i].is_none())
            .min_by(|(_, left), (_, right)| {
                let l_dx = left.origin_x + left.logical_width * 0.5 - a_cx;
                let l_dy = left.origin_y + left.logical_height * 0.5 - a_cy;
                let r_dx = right.origin_x + right.logical_width * 0.5 - a_cx;
                let r_dy = right.origin_y + right.logical_height * 0.5 - a_cy;
                (l_dx * l_dx + l_dy * l_dy)
                    .partial_cmp(&(r_dx * r_dx + r_dy * r_dy))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|(i, _)| i)
            .expect("remaining > 0 guarantees an unplaced monitor");
        let b = &bounds[next_idx];
        let dx = (b.origin_x + b.logical_width * 0.5) - a_cx;
        let dy = (b.origin_y + b.logical_height * 0.5) - a_cy;
        let norm_x = (dx / a.logical_width.max(1.0)).abs();
        let norm_y = (dy / a.logical_height.max(1.0)).abs();
        let pos = if norm_x >= norm_y {
            let px_x = if dx >= 0.0 {
                a.pixel_width.max(1) as i32
            } else {
                -(b.pixel_width.max(1) as i32)
            };
            let px_y = align_axis(
                a.origin_y,
                a.logical_height,
                0,
                a.pixel_height.max(1),
                b.origin_y,
                b.logical_height,
                b.pixel_height.max(1),
            );
            (px_x, px_y)
        } else {
            let px_y = if dy >= 0.0 {
                a.pixel_height.max(1) as i32
            } else {
                -(b.pixel_height.max(1) as i32)
            };
            let px_x = align_axis(
                a.origin_x,
                a.logical_width,
                0,
                a.pixel_width.max(1),
                b.origin_x,
                b.logical_width,
                b.pixel_width.max(1),
            );
            (px_x, px_y)
        };
        placed[next_idx] = Some(pos);
        remaining -= 1;
    }

    let mut positions: Vec<(i32, i32)> = placed.into_iter().map(|p| p.unwrap_or((0, 0))).collect();
    let max_rounds = n.saturating_mul(4).max(1);
    for _ in 0..max_rounds {
        let mut moved = false;
        for i in 0..n {
            for j in (i + 1)..n {
                let (ax, ay) = positions[i];
                let (bx, by) = positions[j];
                let aw = bounds[i].pixel_width.max(1);
                let ah = bounds[i].pixel_height.max(1);
                let bw = bounds[j].pixel_width.max(1);
                let bh = bounds[j].pixel_height.max(1);
                if !rects_intersect(ax, ay, aw, ah, bx, by, bw, bh) {
                    continue;
                }
                let (fixed, mover) = if j == anchor_idx { (j, i) } else { (i, j) };
                let (fx, fy) = positions[fixed];
                let fw = bounds[fixed].pixel_width.max(1);
                let fh = bounds[fixed].pixel_height.max(1);
                let mw = bounds[mover].pixel_width.max(1);
                let mh = bounds[mover].pixel_height.max(1);
                let dx = (bounds[mover].origin_x + bounds[mover].logical_width * 0.5)
                    - (bounds[fixed].origin_x + bounds[fixed].logical_width * 0.5);
                let dy = (bounds[mover].origin_y + bounds[mover].logical_height * 0.5)
                    - (bounds[fixed].origin_y + bounds[fixed].logical_height * 0.5);
                let new_pos = if dx.abs() >= dy.abs() {
                    if dx < 0.0 {
                        (fx.saturating_sub(mw as i32), positions[mover].1)
                    } else {
                        (fx.saturating_add(fw as i32), positions[mover].1)
                    }
                } else if dy < 0.0 {
                    (positions[mover].0, fy.saturating_sub(mh as i32))
                } else {
                    (positions[mover].0, fy.saturating_add(fh as i32))
                };
                if positions[mover] != new_pos {
                    positions[mover] = new_pos;
                    moved = true;
                }
            }
        }
        if !moved {
            break;
        }
    }
    positions
}

/// Enumerates active macOS display bounds (logical points + backing pixels), ordered by
/// `(origin_x, origin_y, display_id)`.
#[cfg(target_os = "macos")]
pub fn enumerate_macos_display_bounds() -> Vec<LocalDisplayBounds> {
    imp::enumerate_display_bounds()
}

/// Enumerates active local displays using native OS APIs.
///
/// The returned displays are ordered primary-first, then top-to-bottom (`desktop_y`) and
/// left-to-right (`desktop_x`); `display_index` is assigned contiguously from zero after that
/// ordering, and ties keep OS enumeration order.
///
/// # Errors
///
/// Returns an error when no active display is found, when a platform API fails, or on platforms
/// other than Windows and macOS.
pub fn enumerate_local_displays() -> Result<Vec<LocalDisplay>, String> {
    imp::enumerate()
}

/// Sorts displays into primary-first spatial order, reindexes them and rejects an empty list.
///
/// `display_index` is overwritten with each display's new position. The sort is stable, so
/// displays with identical `(is_primary, desktop_y, desktop_x)` keys keep the order the OS
/// returned.
///
/// # Errors
///
/// Returns an error when `displays` is empty or the number of displays does not fit in `u32`.
fn normalize_displays(mut displays: Vec<LocalDisplay>) -> Result<Vec<LocalDisplay>, String> {
    if displays.is_empty() {
        return Err("no active local displays were found".to_string());
    }

    // `sort_by_key` is stable, so displays with identical spatial keys retain OS enum order.
    displays.sort_by_key(|display| (!display.is_primary, display.desktop_y, display.desktop_x));
    for (index, display) in displays.iter_mut().enumerate() {
        display.display_index =
            u32::try_from(index).map_err(|_| "too many local displays to index".to_string())?;
    }
    Ok(displays)
}

/// Windows implementation using GDI monitor enumeration and per-monitor effective DPI.
#[cfg(windows)]
mod imp {
    use std::mem::size_of;

    use windows::Win32::Foundation::{LPARAM, RECT};
    use windows::Win32::Graphics::Gdi::{
        DEVMODEW, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS, EnumDisplayMonitors,
        EnumDisplaySettingsExW, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
    };
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;
    use windows::core::{BOOL, Error, PCWSTR};

    use super::{LocalDisplay, normalize_displays};

    /// State shared with the `EnumDisplayMonitors` callback during one enumeration pass.
    struct EnumState {
        /// Displays collected so far, in OS enumeration order.
        displays: Vec<LocalDisplay>,
        /// First callback error; stops enumeration via a `false` callback return.
        error: Option<String>,
    }

    /// Enumerates monitors with `EnumDisplayMonitors` and normalizes the collected list.
    ///
    /// # Errors
    ///
    /// Returns the first callback error, or an error when `EnumDisplayMonitors` fails, reports
    /// no displays, or normalization fails.
    pub(super) fn enumerate() -> Result<Vec<LocalDisplay>, String> {
        let mut state = EnumState {
            displays: Vec::new(),
            error: None,
        };
        let succeeded = unsafe {
            EnumDisplayMonitors(
                None,
                None,
                Some(enum_monitor_callback),
                LPARAM((&mut state as *mut EnumState) as isize),
            )
        }
        .as_bool();

        if let Some(error) = state.error {
            return Err(error);
        }
        if !succeeded {
            return Err("EnumDisplayMonitors failed".to_string());
        }
        normalize_displays(state.displays)
    }

    /// Callback invoked by `EnumDisplayMonitors` for each active monitor.
    ///
    /// Appends the queried monitor to `EnumState`; returning `false` stops enumeration and
    /// records the first error.
    unsafe extern "system" fn enum_monitor_callback(
        monitor: HMONITOR,
        _hdc: HDC,
        _clip: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        // SAFETY: EnumDisplayMonitors invokes this callback synchronously with the valid pointer
        // supplied above; no other reference to EnumState exists during the enumeration.
        let state = unsafe { &mut *(data.0 as *mut EnumState) };
        // SAFETY: monitor is supplied by EnumDisplayMonitors and remains valid in this callback.
        match unsafe { query_monitor(monitor) } {
            Ok(display) => {
                state.displays.push(display);
                BOOL::from(true)
            }
            Err(error) => {
                state.error = Some(error);
                BOOL::from(false)
            }
        }
    }

    /// Reads geometry, current mode, refresh rate, effective DPI and primary flag for a monitor.
    ///
    /// # Safety
    ///
    /// `monitor` must be a valid `HMONITOR` handle from the current monitor enumeration.
    ///
    /// # Errors
    ///
    /// Returns an error when `GetMonitorInfoW`, `EnumDisplaySettingsExW` or `GetDpiForMonitor`
    /// fails, when the current mode is zero-sized or reports a refresh rate of 0 or 1 Hz, or when
    /// the DPI is zero or a reported value does not fit its field.
    unsafe fn query_monitor(monitor: HMONITOR) -> Result<LocalDisplay, String> {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: info points to a correctly sized MONITORINFOEXW for the duration of the call.
        let info_ok = unsafe {
            GetMonitorInfoW(
                monitor,
                (&mut info as *mut MONITORINFOEXW).cast::<MONITORINFO>(),
            )
        }
        .as_bool();
        if !info_ok {
            return Err(format!("GetMonitorInfoW failed: {}", Error::from_thread()));
        }

        let device_name_len = info
            .szDevice
            .iter()
            .position(|&character| character == 0)
            .unwrap_or(info.szDevice.len());
        let device_name = String::from_utf16_lossy(&info.szDevice[..device_name_len]);
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: szDevice is the NUL-terminated device name from MONITORINFOEXW; mode is a
        // valid, initialized DEVMODEW output buffer.
        let mode_ok = unsafe {
            EnumDisplaySettingsExW(
                PCWSTR(info.szDevice.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut mode,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
        }
        .as_bool();
        if !mode_ok {
            return Err(format!(
                "EnumDisplaySettingsExW(ENUM_CURRENT_SETTINGS) failed for {device_name}: {}",
                Error::from_thread()
            ));
        }
        if mode.dmPelsWidth == 0 || mode.dmPelsHeight == 0 {
            return Err(format!(
                "{device_name} reported an invalid zero-sized current display mode"
            ));
        }
        // 0 and 1 Hz are sentinel values meaning the current mode did not report a usable rate.
        if mode.dmDisplayFrequency <= 1 {
            return Err(format!(
                "{device_name} did not report its current refresh rate"
            ));
        }
        let refresh_hz = u16::try_from(mode.dmDisplayFrequency).map_err(|_| {
            format!(
                "{device_name} reported an out-of-range refresh rate: {} Hz",
                mode.dmDisplayFrequency
            )
        })?;

        let mut dpi_x = 0_u32;
        let mut dpi_y = 0_u32;
        // SAFETY: monitor is valid in this callback and both DPI pointers are valid outputs.
        unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }
            .map_err(|error| format!("GetDpiForMonitor failed for {device_name}: {error}"))?;
        if dpi_x == 0 {
            return Err(format!("{device_name} reported an invalid zero DPI"));
        }
        // Convert DPI to a percentage of 96 DPI, rounded half up: (dpi * 100 + 48) / 96.
        let dpi_scale_percent = u16::try_from((u64::from(dpi_x) * 100 + 48) / 96)
            .map_err(|_| format!("{device_name} reported an out-of-range DPI value: {dpi_x}"))?;

        // DEVMODE's current-mode position is in desktop pixel coordinates and supports negative
        // origins for displays above or left of the primary display.
        let position = unsafe { mode.Anonymous1.Anonymous2.dmPosition };
        Ok(LocalDisplay {
            device_key: device_name,
            display_index: 0,
            desktop_x: position.x,
            desktop_y: position.y,
            width: mode.dmPelsWidth,
            height: mode.dmPelsHeight,
            refresh_hz,
            dpi_scale_percent,
            is_primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
        })
    }
}

/// macOS implementation using CoreGraphics display APIs.
#[cfg(target_os = "macos")]
mod imp {
    use std::collections::HashMap;
    use std::ptr;
    use std::sync::{Mutex, OnceLock};

    use objc2::rc::{Retained, autoreleasepool};
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2::{MainThreadMarker, msg_send, sel};
    use objc2_core_foundation::CGRect;
    use objc2_core_graphics::{
        CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayMode, CGDisplayPixelsHigh,
        CGDisplayPixelsWide, CGError, CGGetActiveDisplayList, CGMainDisplayID,
    };
    use objc2_foundation::{NSArray, NSEdgeInsets, NSString};

    use super::{LocalDisplay, LocalDisplayBounds, normalize_displays};

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {}

    #[derive(Debug, Clone, Copy)]
    struct ScreenSafeAreaMetrics {
        frame_height_pt: f64,
        safe_top_pt: f64,
    }

    static SCREEN_SAFE_AREA_CACHE: OnceLock<Mutex<HashMap<u32, ScreenSafeAreaMetrics>>> =
        OnceLock::new();

    fn safe_area_cache() -> &'static Mutex<HashMap<u32, ScreenSafeAreaMetrics>> {
        SCREEN_SAFE_AREA_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
    }

    /// Snapshots `NSScreen.frame` and `NSScreen.safeAreaInsets` into a thread-safe cache.
    ///
    /// Must run on the main thread; calling from a background thread is a no-op so it never
    /// deadlocks against the UI event loop or `--smoke-connect`.
    pub(super) fn refresh_screen_safe_area_cache() {
        if MainThreadMarker::new().is_none() {
            return;
        }
        let queried = autoreleasepool(|_| -> HashMap<u32, ScreenSafeAreaMetrics> {
            let mut map = HashMap::new();
            let Some(cls) = AnyClass::get(c"NSScreen") else {
                return map;
            };
            // SAFETY: executed on the main thread; `+[NSScreen screens]` returns `NSArray<NSScreen*>*`.
            let screens: Option<Retained<NSArray<AnyObject>>> = unsafe { msg_send![cls, screens] };
            let Some(screens) = screens else {
                return map;
            };
            let key = NSString::from_str("NSScreenNumber");
            let count = screens.count();
            for i in 0..count {
                let screen = screens.objectAtIndex(i);
                // SAFETY: `deviceDescription` returns `NSDictionary*`, queried for `NSScreenNumber`.
                let desc: Option<Retained<AnyObject>> =
                    unsafe { msg_send![&*screen, deviceDescription] };
                let Some(desc) = desc else {
                    continue;
                };
                // SAFETY: `objectForKey:` accepts `NSString*` and returns nullable `NSNumber*`.
                let num: Option<Retained<AnyObject>> =
                    unsafe { msg_send![&*desc, objectForKey: &*key] };
                let Some(num) = num else {
                    continue;
                };
                // SAFETY: guard with `respondsToSelector:` before calling `unsignedIntValue`.
                let has_uint: bool =
                    unsafe { msg_send![&*num, respondsToSelector: sel!(unsignedIntValue)] };
                if !has_uint {
                    continue;
                }
                let display_id: u32 = unsafe { msg_send![&*num, unsignedIntValue] };
                // SAFETY: `-[NSScreen frame]` returns `NSRect` (`CGRect`) on macOS.
                let frame: CGRect = unsafe { msg_send![&*screen, frame] };
                // SAFETY: `safeAreaInsets` exists on macOS 12+; guarded via `respondsToSelector:`.
                let has_safe_area: bool =
                    unsafe { msg_send![&*screen, respondsToSelector: sel!(safeAreaInsets)] };
                let safe_top_pt = if has_safe_area {
                    let insets: NSEdgeInsets = unsafe { msg_send![&*screen, safeAreaInsets] };
                    insets.top.max(0.0)
                } else {
                    0.0
                };
                map.insert(
                    display_id,
                    ScreenSafeAreaMetrics {
                        frame_height_pt: frame.size.height,
                        safe_top_pt,
                    },
                );
            }
            map
        });
        if !queried.is_empty() {
            let mut guard = safe_area_cache()
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            *guard = queried;
        }
    }

    fn safe_area_snapshot() -> HashMap<u32, ScreenSafeAreaMetrics> {
        safe_area_cache()
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    /// Enumerates active CoreGraphics displays with both logical-point bounds and backing pixel
    /// sizes, sorted deterministically left-to-right, top-to-bottom.
    pub(super) fn enumerate_display_bounds() -> Vec<LocalDisplayBounds> {
        refresh_screen_safe_area_cache();
        let safe_areas = safe_area_snapshot();
        let mut display_count = 0_u32;
        if check_cg_status(unsafe { CGGetActiveDisplayList(0, ptr::null_mut(), &mut display_count) })
            .is_err()
            || display_count == 0
        {
            return Vec::new();
        }
        let mut display_ids = vec![0_u32; display_count as usize];
        let mut returned_count = 0_u32;
        if check_cg_status(unsafe {
            CGGetActiveDisplayList(display_count, display_ids.as_mut_ptr(), &mut returned_count)
        })
        .is_err()
        {
            return Vec::new();
        }
        display_ids.truncate((returned_count as usize).min(display_ids.len()));
        let main_display = CGMainDisplayID();
        let mut out = Vec::with_capacity(display_ids.len());
        for (os_monitor_index, display_id) in display_ids.into_iter().enumerate() {
            let bounds = CGDisplayBounds(display_id);
            let mode = CGDisplayCopyDisplayMode(display_id);
            let mode_px_w = mode
                .as_deref()
                .map(|m| CGDisplayMode::pixel_width(Some(m)))
                .unwrap_or(0);
            let mode_px_h = mode
                .as_deref()
                .map(|m| CGDisplayMode::pixel_height(Some(m)))
                .unwrap_or(0);
            let pixel_width = checked_dimension(
                if mode_px_w == 0 {
                    CGDisplayPixelsWide(display_id)
                } else {
                    mode_px_w
                },
                display_id,
                "width",
            )
            .unwrap_or_else(|_| bounds.size.width.round().max(1.0) as u32);
            let raw_pixel_height = checked_dimension(
                if mode_px_h == 0 {
                    CGDisplayPixelsHigh(display_id)
                } else {
                    mode_px_h
                },
                display_id,
                "height",
            )
            .unwrap_or_else(|_| bounds.size.height.round().max(1.0) as u32);
            let logical_height = bounds.size.height.max(1.0);
            let (ns_frame_h, safe_top_pt) = match safe_areas.get(&display_id) {
                Some(m) => (Some(m.frame_height_pt), m.safe_top_pt),
                None => (None, 0.0),
            };
            let (pixel_height, safe_top_inset_pt) = super::compute_usable_display_height(
                logical_height,
                raw_pixel_height,
                ns_frame_h,
                safe_top_pt,
            );
            out.push(LocalDisplayBounds {
                display_id,
                origin_x: bounds.origin.x,
                origin_y: bounds.origin.y,
                logical_width: bounds.size.width.max(1.0),
                logical_height,
                pixel_width,
                pixel_height,
                safe_top_inset_pt,
                is_primary: display_id == main_display,
                os_monitor_index,
            });
        }
        out.sort_by_key(|b| {
            (
                b.origin_x.round() as i32,
                b.origin_y.round() as i32,
                b.display_id,
            )
        });
        out
    }

    /// Enumerates active displays with `CGGetActiveDisplayList` and normalizes the result.
    ///
    /// # Errors
    ///
    /// Returns an error when CoreGraphics reports a failure, a display cannot be queried, or the
    /// topology changes between the count query and the fetch.
    pub(super) fn enumerate() -> Result<Vec<LocalDisplay>, String> {
        refresh_screen_safe_area_cache();
        let safe_areas = safe_area_snapshot();
        let mut display_count = 0_u32;
        // SAFETY: a null list with max_displays == 0 asks CoreGraphics for the required count;
        // display_count is a valid output pointer.
        check_cg_status(unsafe { CGGetActiveDisplayList(0, ptr::null_mut(), &mut display_count) })?;
        if display_count == 0 {
            return normalize_displays(Vec::new());
        }

        let mut display_ids = vec![0_u32; display_count as usize];
        let mut returned_count = 0_u32;
        // SAFETY: display_ids has capacity for display_count entries and returned_count is valid.
        check_cg_status(unsafe {
            CGGetActiveDisplayList(display_count, display_ids.as_mut_ptr(), &mut returned_count)
        })?;
        // The topology can change between the two calls; reject a count larger than the buffer
        // instead of treating it as valid.
        if returned_count as usize > display_ids.len() {
            return Err(
                "the active display topology changed during CoreGraphics enumeration; retry"
                    .to_string(),
            );
        }
        display_ids.truncate(returned_count as usize);

        let main_display = CGMainDisplayID();
        let queried = display_ids
            .into_iter()
            .enumerate()
            .map(|(os_monitor_index, display_id)| {
                query_display_with_bounds(
                    display_id,
                    main_display,
                    os_monitor_index,
                    safe_areas.get(&display_id).copied(),
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        let bounds_list: Vec<LocalDisplayBounds> = queried
            .iter()
            .map(|(bounds, _, _)| bounds.clone())
            .collect();
        let pixel_positions = super::compute_pixel_desktop_positions(&bounds_list);
        let displays = queried
            .into_iter()
            .zip(pixel_positions)
            .map(
                |((bounds, refresh_hz, dpi_scale_percent), (desktop_x, desktop_y))| LocalDisplay {
                    device_key: format!("cg-{}", bounds.display_id),
                    display_index: 0,
                    desktop_x,
                    desktop_y,
                    width: bounds.pixel_width,
                    height: bounds.pixel_height,
                    refresh_hz,
                    dpi_scale_percent,
                    is_primary: bounds.is_primary,
                },
            )
            .collect::<Vec<_>>();
        normalize_displays(displays)
    }

    /// Converts a CoreGraphics error status into `Ok(())` or a descriptive error.
    fn check_cg_status(status: CGError) -> Result<(), String> {
        if status == CGError::Success {
            Ok(())
        } else {
            Err(format!(
                "CGGetActiveDisplayList failed with CoreGraphics error {}",
                status.0
            ))
        }
    }

    /// Reads geometry, current mode, refresh rate and primary flag for one CoreGraphics display.
    ///
    /// `main_display` is the `CGMainDisplayID` value used to mark the primary display.
    ///
    /// # Errors
    ///
    /// Returns an error when the display has no current mode, reports a non-finite, non-positive
    /// or out-of-range refresh rate, or reports a zero or oversized pixel dimension.
    fn query_display_with_bounds(
        display_id: u32,
        main_display: u32,
        os_monitor_index: usize,
        safe_area: Option<ScreenSafeAreaMetrics>,
    ) -> Result<(LocalDisplayBounds, u16, u16), String> {
        let bounds = CGDisplayBounds(display_id);
        let mode = CGDisplayCopyDisplayMode(display_id).ok_or_else(|| {
            format!("CGDisplayCopyDisplayMode returned no current mode for display {display_id}")
        })?;

        // Prefer the mode's pixel dimensions; fall back to the display pixel accessors when the
        // mode reports zero.
        let pixel_width = CGDisplayMode::pixel_width(Some(&mode));
        let pixel_height = CGDisplayMode::pixel_height(Some(&mode));
        let width = checked_dimension(
            if pixel_width == 0 {
                CGDisplayPixelsWide(display_id)
            } else {
                pixel_width
            },
            display_id,
            "width",
        )?;
        let height = checked_dimension(
            if pixel_height == 0 {
                CGDisplayPixelsHigh(display_id)
            } else {
                pixel_height
            },
            display_id,
            "height",
        )?;

        // The refresh rate is a float in hertz; reject non-finite, non-positive or values that
        // round outside `u16`, then round to whole hertz.
        let raw_refresh_hz = CGDisplayMode::refresh_rate(Some(&mode));
        if !raw_refresh_hz.is_finite()
            || raw_refresh_hz <= 0.0
            || raw_refresh_hz.round() > f64::from(u16::MAX)
        {
            return Err(format!(
                "display {display_id} reported an invalid refresh rate: {raw_refresh_hz}"
            ));
        }
        let refresh_hz = raw_refresh_hz.round() as u16;
        if refresh_hz == 0 {
            return Err(format!(
                "display {display_id} reported a zero rounded refresh rate"
            ));
        }

        // `pixel_width` is the backing-pixel width while `CGDisplayMode::width` (falling back to
        // the CoreGraphics bounds, which are points) is the logical desktop width. Their ratio is
        // the Retina/backing scale (usually 100 or 200) and must be reported so a remote Windows
        // host does not apply a 3K/4K physical resolution at 100% scaling.
        let mode_width = CGDisplayMode::width(Some(&mode));
        let logical_width = if mode_width > 0 {
            mode_width
        } else {
            bounds.size.width.round().max(1.0) as usize
        };
        let scale = (f64::from(width) * 100.0) / logical_width as f64;
        let dpi_scale_percent = if scale.is_finite() && (50.0..=500.0).contains(&scale) {
            scale.round() as u16
        } else {
            100
        };

        let logical_height = bounds.size.height.max(1.0);
        let (ns_frame_h, safe_top_pt) = match safe_area {
            Some(m) => (Some(m.frame_height_pt), m.safe_top_pt),
            None => (None, 0.0),
        };
        let (usable_height, safe_top_inset_pt) =
            super::compute_usable_display_height(logical_height, height, ns_frame_h, safe_top_pt);

        Ok((
            LocalDisplayBounds {
                display_id,
                origin_x: bounds.origin.x,
                origin_y: bounds.origin.y,
                logical_width: bounds.size.width.max(1.0),
                logical_height,
                pixel_width: width,
                pixel_height: usable_height,
                safe_top_inset_pt,
                is_primary: display_id == main_display,
                os_monitor_index,
            },
            refresh_hz,
            dpi_scale_percent,
        ))
    }

    /// Converts a pixel dimension to `u32`, rejecting zero and values that do not fit.
    fn checked_dimension(value: usize, display_id: u32, axis: &str) -> Result<u32, String> {
        let value = u32::try_from(value)
            .map_err(|_| format!("display {display_id} reported an out-of-range pixel {axis}"))?;
        if value == 0 {
            return Err(format!(
                "display {display_id} reported an invalid zero pixel {axis}"
            ));
        }
        Ok(value)
    }
}

/// Fallback implementation for unsupported platforms, always reporting an error.
#[cfg(not(any(windows, target_os = "macos")))]
mod imp {
    use super::LocalDisplay;

    /// Returns an error because local display enumeration is unavailable on this platform.
    pub(super) fn enumerate() -> Result<Vec<LocalDisplay>, String> {
        Err("local display enumeration is supported only on Windows and macOS".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::{LocalDisplay, normalize_displays};

    /// Builds a test `LocalDisplay` from explicit fields.
    fn display(
        display_index: u32,
        desktop_x: i32,
        desktop_y: i32,
        width: u32,
        height: u32,
        refresh_hz: u16,
        dpi_scale_percent: u16,
        is_primary: bool,
    ) -> LocalDisplay {
        LocalDisplay {
            device_key: format!("test-{display_index}"),
            display_index,
            desktop_x,
            desktop_y,
            width,
            height,
            refresh_hz,
            dpi_scale_percent,
            is_primary,
        }
    }

    /// Asserts `normalized` equals the selected `input` entries with reindexed `display_index`.
    fn assert_order_and_indices(
        input: &[LocalDisplay],
        normalized: &[LocalDisplay],
        expected_sources: &[usize],
    ) {
        assert_eq!(normalized.len(), expected_sources.len());
        for (output_index, &source_index) in expected_sources.iter().enumerate() {
            let mut expected = input[source_index].clone();
            expected.display_index = output_index as u32;
            assert_eq!(&normalized[output_index], &expected);
        }
    }

    #[test]
    fn one_display_is_reindexed_and_empty_input_is_rejected() {
        let input = vec![display(77, -1920, -120, 1921, 1081, 75, 125, true)];
        let normalized = normalize_displays(input.clone()).expect("one display should normalize");
        assert_order_and_indices(&input, &normalized, &[0]);
        assert!(normalize_displays(Vec::new()).is_err());
    }

    #[test]
    fn two_displays_put_primary_before_spatial_ordering() {
        let input = vec![
            display(90, -1920, 0, 1920, 1080, 144, 100, false),
            display(3, 1920, 200, 2560, 1440, 165, 150, true),
        ];
        let normalized = normalize_displays(input.clone()).expect("two displays should normalize");
        assert_order_and_indices(&input, &normalized, &[1, 0]);
    }

    #[test]
    fn five_displays_handle_negative_coordinates_and_stable_ties() {
        let input = vec![
            display(10, 0, 0, 1280, 720, 60, 100, false),
            display(20, -100, 0, 1920, 1080, 120, 125, false),
            display(30, 500, 500, 3840, 2160, 240, 200, true),
            display(40, 0, 0, 1366, 768, 60, 100, false),
            display(50, -100, -50, 1080, 1920, 90, 150, false),
        ];
        let normalized = normalize_displays(input.clone()).expect("five displays should normalize");
        assert_order_and_indices(&input, &normalized, &[2, 4, 1, 0, 3]);
    }

    #[test]
    fn nine_displays_preserve_all_heterogeneous_parameters() {
        let input = vec![
            display(100, 0, 0, 1280, 720, 60, 100, false),
            display(101, -2560, 0, 2560, 1440, 165, 125, false),
            display(102, 1920, -200, 1921, 1081, 75, 150, false),
            display(103, -1920, -200, 3440, 1440, 100, 175, false),
            display(104, 0, -200, 3840, 2160, 240, 200, false),
            display(105, 2560, 0, 1366, 768, 60, 100, false),
            display(106, 4000, 500, 5120, 2880, 120, 225, true),
            display(107, -1920, 0, 1080, 1920, 59, 133, false),
            display(108, 0, 200, 1537, 865, 144, 250, false),
        ];
        let normalized = normalize_displays(input.clone()).expect("nine displays should normalize");
        assert_order_and_indices(&input, &normalized, &[6, 3, 4, 2, 1, 7, 0, 5, 8]);

        // In particular, enumeration normalization must not apply encoder-driven even clipping.
        assert_eq!((normalized[3].width, normalized[3].height), (1921, 1081));
        assert_eq!((normalized[8].width, normalized[8].height), (1537, 865));
        assert_eq!(normalized[5].refresh_hz, 59);
        assert_eq!(normalized[5].dpi_scale_percent, 133);
    }

    fn test_bounds(
        display_id: u32,
        origin_x: f64,
        origin_y: f64,
        logical_width: f64,
        logical_height: f64,
        pixel_width: u32,
        pixel_height: u32,
        is_primary: bool,
        os_monitor_index: usize,
    ) -> super::LocalDisplayBounds {
        super::LocalDisplayBounds {
            display_id,
            origin_x,
            origin_y,
            logical_width,
            logical_height,
            pixel_width,
            pixel_height,
            safe_top_inset_pt: 0.0,
            is_primary,
            os_monitor_index,
        }
    }

    fn assert_no_pixel_overlap(bounds: &[super::LocalDisplayBounds], pos: &[(i32, i32)]) {
        for i in 0..bounds.len() {
            for j in (i + 1)..bounds.len() {
                let ax1 = i64::from(pos[i].0);
                let ay1 = i64::from(pos[i].1);
                let ax2 = ax1 + i64::from(bounds[i].pixel_width);
                let ay2 = ay1 + i64::from(bounds[i].pixel_height);
                let bx1 = i64::from(pos[j].0);
                let by1 = i64::from(pos[j].1);
                let bx2 = bx1 + i64::from(bounds[j].pixel_width);
                let by2 = by1 + i64::from(bounds[j].pixel_height);
                let intersects = ax1 < bx2 && bx1 < ax2 && ay1 < by2 && by1 < ay2;
                assert!(
                    !intersects,
                    "display {i} ({ax1},{ay1})-({ax2},{ay2}) overlaps display {j} ({bx1},{by1})-({bx2},{by2})"
                );
            }
        }
    }

    #[test]
    fn pixel_desktop_positions_dual_retina_side_by_side() {
        let bounds = vec![
            test_bounds(1, 0.0, 0.0, 1512.0, 982.0, 3024, 1964, true, 0),
            test_bounds(2, 1512.0, 0.0, 1920.0, 1080.0, 3840, 2160, false, 1),
        ];
        let pos = super::compute_pixel_desktop_positions(&bounds);
        assert_eq!(pos, vec![(0, 0), (3024, 0)]);
        assert_no_pixel_overlap(&bounds, &pos);
    }

    #[test]
    fn pixel_desktop_positions_triple_mixed_dpi_with_negative_left() {
        let bounds = vec![
            test_bounds(10, -1920.0, 0.0, 1920.0, 1080.0, 1920, 1080, false, 1),
            test_bounds(20, 0.0, 0.0, 1512.0, 982.0, 3024, 1964, true, 0),
            test_bounds(30, 1512.0, 0.0, 1920.0, 1080.0, 3840, 2160, false, 2),
        ];
        let pos = super::compute_pixel_desktop_positions(&bounds);
        assert_eq!(pos, vec![(-1920, 0), (0, 0), (3024, 0)]);
        assert_no_pixel_overlap(&bounds, &pos);
    }

    #[test]
    fn pixel_desktop_positions_vertical_stack_and_isolated_non_adjacent() {
        let vertical = vec![
            test_bounds(1, 0.0, 0.0, 1920.0, 1080.0, 3840, 2160, true, 0),
            test_bounds(2, 0.0, -1080.0, 1920.0, 1080.0, 1920, 1080, false, 1),
        ];
        let vpos = super::compute_pixel_desktop_positions(&vertical);
        assert_eq!(vpos, vec![(0, 0), (0, -1080)]);
        assert_no_pixel_overlap(&vertical, &vpos);

        let isolated = vec![
            test_bounds(1, 0.0, 0.0, 1512.0, 982.0, 3024, 1964, true, 0),
            test_bounds(2, 1800.0, 0.0, 1920.0, 1080.0, 3840, 2160, false, 1),
            test_bounds(3, 1900.0, 0.0, 1920.0, 1080.0, 1920, 1080, false, 2),
        ];
        let ipos = super::compute_pixel_desktop_positions(&isolated);
        assert_eq!(ipos[0], (0, 0));
        assert_no_pixel_overlap(&isolated, &ipos);
    }

    #[test]
    fn usable_display_height_subtracts_notch_idempotently_and_guards_invalid_values() {
        // 14-inch MacBook Pro default scaled mode (3024x1964 -> 3024x1890, 37pt notch).
        assert_eq!(
            super::compute_usable_display_height(982.0, 1964, Some(982.0), 37.0),
            (1890, 37.0)
        );
        // 16-inch MacBook Pro default scaled mode (3456x2234 -> 3456x2160, 37pt notch).
        assert_eq!(
            super::compute_usable_display_height(1117.0, 2234, Some(1117.0), 37.0),
            (2160, 37.0)
        );
        // 14-inch MacBook Pro "More Space" mode (1169pt / 2338px, 44pt notch).
        assert_eq!(
            super::compute_usable_display_height(1169.0, 2338, Some(1169.0), 44.0),
            (2250, 44.0)
        );
        // 13.6-inch MacBook Air native mode (832pt / 1664px, 32pt notch).
        assert_eq!(
            super::compute_usable_display_height(832.0, 1664, Some(832.0), 32.0),
            (1600, 32.0)
        );
        // User-selected notch-free resolution (no double subtraction).
        assert_eq!(
            super::compute_usable_display_height(945.0, 1890, Some(945.0), 0.0),
            (1890, 0.0)
        );
        // Compatibility mode where AppKit already shrank NSScreen.frame below the notch.
        assert_eq!(
            super::compute_usable_display_height(982.0, 1964, Some(945.0), 0.0),
            (1890, 37.0)
        );
        // Ordinary external monitor without notch.
        assert_eq!(
            super::compute_usable_display_height(1080.0, 2160, Some(1080.0), 0.0),
            (2160, 0.0)
        );
        // Safety guards: NaN, negative, excessive (>=25%), or resulting height < 480 px.
        assert_eq!(
            super::compute_usable_display_height(982.0, 1964, Some(982.0), f64::NAN),
            (1964, 0.0)
        );
        assert_eq!(
            super::compute_usable_display_height(982.0, 1964, Some(982.0), -12.0),
            (1964, 0.0)
        );
        assert_eq!(
            super::compute_usable_display_height(982.0, 1964, Some(982.0), 250.0),
            (1964, 0.0)
        );
        assert_eq!(
            super::compute_usable_display_height(600.0, 600, Some(600.0), 140.0),
            (600, 0.0)
        );
    }

    #[test]
    fn pixel_desktop_positions_t_shape_with_notched_primary_keeps_top_monitors_flush() {
        let baseline_primary = test_bounds(1, 0.0, 0.0, 1512.0, 982.0, 3024, 1964, true, 0);
        let mut notched_primary = test_bounds(1, 0.0, 0.0, 1512.0, 982.0, 3024, 1890, true, 0);
        notched_primary.safe_top_inset_pt = 37.0;
        let top_left = test_bounds(2, -1216.0, -1080.0, 1920.0, 1080.0, 3840, 2160, false, 1);
        let top_right = test_bounds(3, 704.0, -1080.0, 1920.0, 1080.0, 3840, 2160, false, 2);

        let baseline_pos =
            super::compute_pixel_desktop_positions(&[baseline_primary, top_left.clone(), top_right.clone()]);
        let bounds = vec![notched_primary, top_left, top_right];
        let pos = super::compute_pixel_desktop_positions(&bounds);
        assert_eq!(pos, vec![(0, 0), (-2432, -2160), (1408, -2160)]);
        assert_eq!(pos[2].0, pos[1].0 + 3840);
        assert_eq!(pos, baseline_pos);
        assert_no_pixel_overlap(&bounds, &pos);
    }
}
