//! Native local-display enumeration, independent of egui and encoder constraints.
//!
//! Widths and heights are the current pixel dimensions reported by each platform. They are
//! deliberately not rounded to even dimensions; any encoder-specific adjustment belongs to
//! capability negotiation.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalDisplay {
    pub display_index: u32,
    pub desktop_x: i32,
    pub desktop_y: i32,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
    pub dpi_scale_percent: u16,
    pub is_primary: bool,
}

/// Enumerates active local displays using native OS APIs.
///
/// The returned displays are ordered primary-first, then top-to-bottom and left-to-right.
/// `display_index` is assigned contiguously from zero after that ordering.
pub fn enumerate_local_displays() -> Result<Vec<LocalDisplay>, String> {
    imp::enumerate()
}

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

    struct EnumState {
        displays: Vec<LocalDisplay>,
        error: Option<String>,
    }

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
        let dpi_scale_percent = u16::try_from((u64::from(dpi_x) * 100 + 48) / 96)
            .map_err(|_| format!("{device_name} reported an out-of-range DPI value: {dpi_x}"))?;

        // DEVMODE's current-mode position is in desktop pixel coordinates and supports negative
        // origins for displays above or left of the primary display.
        let position = unsafe { mode.Anonymous1.Anonymous2.dmPosition };
        Ok(LocalDisplay {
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

#[cfg(target_os = "macos")]
mod imp {
    use std::ptr;

    use objc2_core_graphics::{
        CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayMode, CGDisplayPixelsHigh,
        CGDisplayPixelsWide, CGError, CGGetActiveDisplayList, CGMainDisplayID,
    };

    use super::{LocalDisplay, normalize_displays};

    pub(super) fn enumerate() -> Result<Vec<LocalDisplay>, String> {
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
        if returned_count as usize > display_ids.len() {
            return Err(
                "the active display topology changed during CoreGraphics enumeration; retry"
                    .to_string(),
            );
        }
        display_ids.truncate(returned_count as usize);

        let main_display = CGMainDisplayID();
        let displays = display_ids
            .into_iter()
            .map(|display_id| query_display(display_id, main_display))
            .collect::<Result<Vec<_>, _>>()?;
        normalize_displays(displays)
    }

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

    fn query_display(display_id: u32, main_display: u32) -> Result<LocalDisplay, String> {
        let bounds = CGDisplayBounds(display_id);
        let mode = CGDisplayCopyDisplayMode(display_id).ok_or_else(|| {
            format!("CGDisplayCopyDisplayMode returned no current mode for display {display_id}")
        })?;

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

        Ok(LocalDisplay {
            display_index: 0,
            desktop_x: bounds.origin.x.round() as i32,
            desktop_y: bounds.origin.y.round() as i32,
            width,
            height,
            refresh_hz,
            // CoreGraphics does not reliably expose the user's per-display UI scale here.
            // pixel_width / bounds.width is a backing-pixel ratio (often Retina 2x), not a
            // Windows-style DPI percentage, so report an explicit neutral 100 instead of
            // presenting that ratio as DPI.
            dpi_scale_percent: 100,
            is_primary: display_id == main_display,
        })
    }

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

#[cfg(not(any(windows, target_os = "macos")))]
mod imp {
    use super::LocalDisplay;

    pub(super) fn enumerate() -> Result<Vec<LocalDisplay>, String> {
        Err("local display enumeration is supported only on Windows and macOS".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::{LocalDisplay, normalize_displays};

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
}
