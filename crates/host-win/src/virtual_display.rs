//! Indirect Display Driver (IDD) Virtual Monitor controller, Win32 Display Mode Matcher
//! (`160Hz`–`360Hz`+ EDID negotiation + automatic `DisplayModeRestoreGuard`), and True Win32
//! Privacy Mode manager (`WDA_EXCLUDEFROMCAPTURE` black curtains + physical input lockout).

use std::collections::BTreeMap;

use prismadesk_proto::{DisplayDescriptor, DisplayTopology, VirtualDisplayCommand};
use thiserror::Error;
use tracing::{info, warn};

use crate::privacy_curtain::{
    PrivacyCurtainController, PrivacyModeAppliedStatus, PrivacyModeConfig,
};

/// Starting display ID reserved for PrismaDesk IDD virtual monitors.
pub const FIRST_VIRTUAL_DISPLAY_ID: u32 = 100;

/// Offscreen X coordinate offset used when isolating Seamless RemoteApp windows onto a hidden sandbox display.
pub const SEAMLESS_SANDBOX_BASE_X: i32 = 16_384;

#[derive(Debug, Error)]
pub enum VirtualDisplayError {
    #[error("invalid monitor geometry: {width}x{height}@{refresh_hz}Hz")]
    InvalidGeometry {
        width: u32,
        height: u32,
        refresh_hz: u16,
    },
    #[error("display {0} not found")]
    DisplayNotFound(u32),
    #[error("display {0} is a physical monitor and cannot be modified or removed as a virtual IDD display")]
    NotVirtualDisplay(u32),
    #[error("IDD driver transport error: {0}")]
    DriverIo(String),
}

/// RAII guard that snapshots each physical monitor's original `DEVMODEW` before any session mode
/// change and automatically restores original resolution & refresh rate when dropped (if enabled).
pub struct DisplayModeRestoreGuard {
    dry_run: bool,
    restore_on_drop: bool,
    #[cfg(windows)]
    saved_modes: BTreeMap<String, windows::Win32::Graphics::Gdi::DEVMODEW>,
    #[cfg(not(windows))]
    saved_modes: BTreeMap<String, (u32, u32, u16)>,
}

impl Default for DisplayModeRestoreGuard {
    fn default() -> Self {
        Self::new(!cfg!(windows))
    }
}

impl DisplayModeRestoreGuard {
    pub fn new(dry_run: bool) -> Self {
        Self {
            dry_run: dry_run || !cfg!(windows),
            restore_on_drop: true,
            saved_modes: BTreeMap::new(),
        }
    }

    pub fn set_dry_run(&mut self, dry_run: bool) {
        self.dry_run = dry_run || !cfg!(windows);
    }

    pub fn set_restore_on_drop(&mut self, restore: bool) {
        self.restore_on_drop = restore;
    }

    pub fn restore_on_drop(&self) -> bool {
        self.restore_on_drop
    }

    pub fn saved_device_count(&self) -> usize {
        self.saved_modes.len()
    }

    /// Snapshots `device_name`'s current physical display mode once (subsequent calls during the
    /// same session preserve the initial pre-session mode).
    pub fn snapshot_original_if_needed(&mut self, device_name: &str, fallback: (u32, u32, u16)) {
        if self.saved_modes.contains_key(device_name) {
            return;
        }
        if self.dry_run {
            #[cfg(not(windows))]
            self.saved_modes.insert(device_name.to_string(), fallback);
            #[cfg(windows)]
            {
                let dm = windows::Win32::Graphics::Gdi::DEVMODEW {
                    dmPelsWidth: fallback.0,
                    dmPelsHeight: fallback.1,
                    dmDisplayFrequency: fallback.2 as u32,
                    ..Default::default()
                };
                self.saved_modes.insert(device_name.to_string(), dm);
            }
            return;
        }

        #[cfg(windows)]
        if let Some(orig) = win32_modes::query_current_devmode(device_name) {
            self.saved_modes.insert(device_name.to_string(), orig);
        }
    }

    /// Immediately restores all modified physical displays back to their pre-session `DEVMODEW`.
    pub fn restore_now(&mut self) {
        let drained = std::mem::take(&mut self.saved_modes);
        if self.dry_run || drained.is_empty() {
            return;
        }
        #[cfg(windows)]
        for (device_name, dm) in drained {
            if win32_modes::apply_devmode(&device_name, &dm) {
                info!(
                    device = %device_name,
                    width = dm.dmPelsWidth,
                    height = dm.dmPelsHeight,
                    refresh_hz = dm.dmDisplayFrequency,
                    "restored original physical display mode on session teardown"
                );
            } else {
                warn!(
                    device = %device_name,
                    "ChangeDisplaySettingsExW failed while restoring original physical display mode"
                );
            }
        }
    }
}

impl Drop for DisplayModeRestoreGuard {
    fn drop(&mut self) {
        if self.restore_on_drop && !self.saved_modes.is_empty() {
            self.restore_now();
        }
    }
}

/// Manages physical displays reported by DXGI alongside dynamically plugged PrismaDesk IDD virtual
/// monitors, Win32 physical mode matching, and `PrivacyCurtainController`.
pub struct VirtualDisplayController {
    topology: DisplayTopology,
    next_virtual_id: u32,
    idd_pipe_path: String,
    dry_run: bool,
    privacy_curtain: PrivacyCurtainController,
    mode_restore_guard: DisplayModeRestoreGuard,
}

impl VirtualDisplayController {
    pub fn new(initial_topology: DisplayTopology) -> Self {
        let max_existing = initial_topology
            .displays
            .iter()
            .map(|d| d.display_id)
            .max()
            .unwrap_or(0);
        let next_virtual_id = (max_existing + 1).max(FIRST_VIRTUAL_DISPLAY_ID);
        let dry_run = !cfg!(windows);
        Self {
            topology: initial_topology,
            next_virtual_id,
            idd_pipe_path: r"\\.\pipe\PrismaDeskIddControl".to_string(),
            dry_run,
            privacy_curtain: PrivacyCurtainController::new().with_dry_run(dry_run),
            mode_restore_guard: DisplayModeRestoreGuard::new(dry_run),
        }
    }

    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        let effective = dry_run || !cfg!(windows);
        self.dry_run = effective;
        self.privacy_curtain = std::mem::take(&mut self.privacy_curtain).with_dry_run(effective);
        self.mode_restore_guard.set_dry_run(effective);
        self
    }

    pub fn topology(&self) -> &DisplayTopology {
        &self.topology
    }

    pub fn find_display(&self, display_id: u32) -> Option<&DisplayDescriptor> {
        self.topology
            .displays
            .iter()
            .find(|d| d.display_id == display_id)
    }

    pub fn privacy_status(&self) -> PrivacyModeAppliedStatus {
        self.privacy_curtain.status()
    }

    pub fn privacy_curtain(&self) -> &PrivacyCurtainController {
        &self.privacy_curtain
    }

    pub fn privacy_curtain_mut(&mut self) -> &mut PrivacyCurtainController {
        &mut self.privacy_curtain
    }

    pub fn mode_restore_guard(&self) -> &DisplayModeRestoreGuard {
        &self.mode_restore_guard
    }

    /// Returns the existing Seamless RemoteApp sandbox display, or creates a hidden IDD virtual
    /// display sized for the requested remote client viewport.
    pub fn ensure_seamless_sandbox(
        &mut self,
        width: u32,
        height: u32,
        refresh_hz: u16,
        dpi_scale_percent: u16,
    ) -> Result<DisplayDescriptor, VirtualDisplayError> {
        if let Some(existing) = self
            .topology
            .displays
            .iter()
            .find(|d| d.is_virtual_idd && d.is_seamless_sandbox)
            .cloned()
        {
            return Ok(existing);
        }

        self.apply_command(VirtualDisplayCommand::CreateMonitor {
            width: width.max(1280),
            height: height.max(720),
            refresh_hz: refresh_hz.clamp(30, 360),
            dpi_scale_percent: dpi_scale_percent.clamp(100, 300),
            hdr: false,
            for_seamless_sandbox: true,
        })?;

        self.topology
            .displays
            .iter()
            .rev()
            .find(|d| d.is_virtual_idd && d.is_seamless_sandbox)
            .cloned()
            .ok_or_else(|| {
                VirtualDisplayError::DriverIo("failed to allocate sandbox display".into())
            })
    }

    /// Applies a client `VirtualDisplayCommand` and returns the updated `DisplayTopology`.
    pub fn apply_command(
        &mut self,
        cmd: VirtualDisplayCommand,
    ) -> Result<DisplayTopology, VirtualDisplayError> {
        match cmd {
            VirtualDisplayCommand::CreateMonitor {
                width,
                height,
                refresh_hz,
                dpi_scale_percent,
                hdr,
                for_seamless_sandbox,
            } => {
                Self::validate_geometry(width, height, refresh_hz)?;
                self.create_virtual_monitor_internal(
                    width,
                    height,
                    refresh_hz,
                    dpi_scale_percent,
                    hdr,
                    for_seamless_sandbox,
                );
            }
            VirtualDisplayCommand::ResizeMonitor {
                display_id,
                width,
                height,
                refresh_hz,
                dpi_scale_percent,
            } => {
                Self::validate_geometry(width, height, refresh_hz)?;
                let idx = self
                    .topology
                    .displays
                    .iter()
                    .position(|d| d.display_id == display_id)
                    .ok_or(VirtualDisplayError::DisplayNotFound(display_id))?;

                let is_virtual = self.topology.displays[idx].is_virtual_idd;
                if is_virtual {
                    let clamped_dpi = dpi_scale_percent.clamp(100, 400);
                    let applied = self.notify_idd_driver(&serde_json::json!({
                        "op": "resize",
                        "display_id": display_id,
                        "width": width,
                        "height": height,
                        "refresh_hz": refresh_hz,
                        "dpi_scale_percent": clamped_dpi,
                    }));
                    if !applied {
                        // The driver is gone: drop the monitor instead of advertising a stale entry.
                        warn!(
                            display_id,
                            "IDD driver unavailable; removing virtual monitor instead of resizing it"
                        );
                        self.topology.displays.remove(idx);
                        return Ok(self.topology.clone());
                    }
                    let disp = &mut self.topology.displays[idx];
                    disp.width = width;
                    disp.height = height;
                    disp.refresh_hz = refresh_hz;
                    disp.dpi_scale_percent = clamped_dpi;

                    self.reflow_non_sandbox_virtual_displays();
                    info!(
                        display_id,
                        width, height, refresh_hz, "resized IDD virtual display"
                    );
                } else {
                    self.resize_physical_display_at_index(
                        idx,
                        width,
                        height,
                        refresh_hz,
                        dpi_scale_percent,
                    );
                    self.reflow_non_sandbox_virtual_displays();
                }
            }
            VirtualDisplayCommand::RemoveMonitor { display_id } => {
                let idx = self
                    .topology
                    .displays
                    .iter()
                    .position(|d| d.display_id == display_id)
                    .ok_or(VirtualDisplayError::DisplayNotFound(display_id))?;
                if !self.topology.displays[idx].is_virtual_idd {
                    return Err(VirtualDisplayError::NotVirtualDisplay(display_id));
                }
                self.topology.displays.remove(idx);

                self.notify_idd_driver(&serde_json::json!({
                    "op": "remove",
                    "display_id": display_id,
                }));
                self.reflow_non_sandbox_virtual_displays();
                info!(display_id, "removed IDD virtual display");
            }
            VirtualDisplayCommand::SetPrivacyBlankPhysicalMonitors { enabled } => {
                let prev = self.privacy_curtain.config();
                let next_cfg = if enabled {
                    PrivacyModeConfig {
                        blank_physical_monitors: true,
                        ..prev
                    }
                } else {
                    PrivacyModeConfig {
                        blank_physical_monitors: false,
                        ..prev
                    }
                };
                let st = self.privacy_curtain.apply(next_cfg);
                self.topology.privacy_blank_screen = if self.dry_run {
                    enabled
                } else {
                    st.curtain_monitors > 0
                };
                info!(
                    enabled,
                    curtains = st.curtain_monitors,
                    "updated physical monitor privacy curtain state"
                );
            }
            VirtualDisplayCommand::SetPrivacyMode {
                blank_physical_monitors,
                block_physical_input,
                mute_local_speakers,
            } => {
                let st = self.privacy_curtain.apply(PrivacyModeConfig {
                    blank_physical_monitors,
                    block_physical_input,
                    mute_local_speakers,
                });
                self.topology.privacy_blank_screen = if self.dry_run {
                    blank_physical_monitors
                } else {
                    st.curtain_monitors > 0
                };
                info!(
                    ?st,
                    "applied full Win32 Privacy Mode (WDA_EXCLUDEFROMCAPTURE curtains + input hook + speaker mute)"
                );
            }
            VirtualDisplayCommand::MatchClientDisplays {
                specs,
                restore_on_disconnect,
            } => {
                for spec in &specs {
                    Self::validate_geometry(spec.width, spec.height, spec.refresh_hz)?;
                }
                self.mode_restore_guard
                    .set_restore_on_drop(restore_on_disconnect);

                let existing_non_sandbox: Vec<usize> = self
                    .topology
                    .displays
                    .iter()
                    .enumerate()
                    .filter(|(_, d)| !d.is_seamless_sandbox)
                    .map(|(i, _)| i)
                    .collect();

                for (slot, spec) in specs.iter().enumerate() {
                    if let Some(&idx) = existing_non_sandbox.get(slot) {
                        if self.topology.displays[idx].is_virtual_idd {
                            let disp_id = self.topology.displays[idx].display_id;
                            let clamped_dpi = spec.dpi_scale_percent.clamp(100, 400);
                            let disp = &mut self.topology.displays[idx];
                            disp.width = spec.width;
                            disp.height = spec.height;
                            disp.refresh_hz = spec.refresh_hz;
                            disp.dpi_scale_percent = clamped_dpi;
                            self.notify_idd_driver(&serde_json::json!({
                                "op": "resize",
                                "display_id": disp_id,
                                "width": spec.width,
                                "height": spec.height,
                                "refresh_hz": spec.refresh_hz,
                                "dpi_scale_percent": clamped_dpi,
                            }));
                        } else {
                            self.resize_physical_display_at_index(
                                idx,
                                spec.width,
                                spec.height,
                                spec.refresh_hz,
                                spec.dpi_scale_percent,
                            );
                        }
                    } else {
                        // Client has more screens than the host has physical outputs (e.g. 4x 4K 160Hz):
                        // hot-plug a logical/IDD virtual monitor for each additional client screen.
                        self.create_virtual_monitor_internal(
                            spec.width,
                            spec.height,
                            spec.refresh_hz,
                            spec.dpi_scale_percent,
                            false,
                            false,
                        );
                    }
                }

                // Remove excess virtual non-sandbox displays if client requested fewer monitors than
                // previously plugged virtual monitors (physical displays are never removed).
                if specs.len() < existing_non_sandbox.len() && !specs.is_empty() {
                    let excess_virtual_ids: Vec<u32> = existing_non_sandbox[specs.len()..]
                        .iter()
                        .filter_map(|&idx| {
                            let d = &self.topology.displays[idx];
                            d.is_virtual_idd.then_some(d.display_id)
                        })
                        .collect();
                    for vid in excess_virtual_ids {
                        if let Some(pos) = self
                            .topology
                            .displays
                            .iter()
                            .position(|d| d.display_id == vid)
                        {
                            self.topology.displays.remove(pos);
                            self.notify_idd_driver(&serde_json::json!({
                                "op": "remove",
                                "display_id": vid,
                            }));
                        }
                    }
                }

                self.reflow_non_sandbox_virtual_displays();
            }
        }

        Ok(self.topology.clone())
    }

    fn create_virtual_monitor_internal(
        &mut self,
        width: u32,
        height: u32,
        refresh_hz: u16,
        dpi_scale_percent: u16,
        hdr: bool,
        for_seamless_sandbox: bool,
    ) {
        let display_id = self.next_virtual_id;
        self.next_virtual_id += 1;

        let desktop_x = if for_seamless_sandbox {
            self.topology
                .displays
                .iter()
                .filter(|d| d.is_seamless_sandbox)
                .map(|d| d.desktop_x + d.width as i32)
                .max()
                .unwrap_or(SEAMLESS_SANDBOX_BASE_X)
        } else {
            self.topology
                .displays
                .iter()
                .filter(|d| !d.is_seamless_sandbox)
                .map(|d| d.desktop_x + d.width as i32)
                .max()
                .unwrap_or(0)
        };

        let descriptor = DisplayDescriptor {
            display_id,
            name: if for_seamless_sandbox {
                format!(r"\\.\PRISMA_SANDBOX_{display_id}")
            } else {
                format!(r"\\.\PRISMA_IDD_{display_id}")
            },
            gpu_adapter_name: "PrismaDesk Indirect Display Driver (IDD)".into(),
            is_primary: self.topology.displays.is_empty(),
            is_virtual_idd: true,
            is_seamless_sandbox: for_seamless_sandbox,
            desktop_x,
            desktop_y: 0,
            width,
            height,
            refresh_hz,
            dpi_scale_percent: dpi_scale_percent.clamp(100, 400),
            hdr_enabled: hdr,
        };

        // NEVER advertise a virtual monitor that no driver actually created: a logical-only entry
        // would never bind a DXGI output and would silently stream zero frames to the client.
        if !self.notify_idd_driver(&serde_json::json!({
            "op": "create",
            "display_id": display_id,
            "width": width,
            "height": height,
            "refresh_hz": refresh_hz,
            "dpi_scale_percent": descriptor.dpi_scale_percent,
            "hdr": hdr,
            "sandbox": for_seamless_sandbox,
        })) {
            warn!(
                width,
                height,
                refresh_hz,
                "refusing to create an unbacked IDD virtual display (install the PrismaDesk IDD driver first)"
            );
            return;
        }

        info!(
            display_id,
            width,
            height,
            refresh_hz,
            sandbox = for_seamless_sandbox,
            "created IDD virtual display"
        );
        self.topology.displays.push(descriptor);
    }

    fn resize_physical_display_at_index(
        &mut self,
        idx: usize,
        width: u32,
        height: u32,
        refresh_hz: u16,
        dpi_scale_percent: u16,
    ) {
        let clamped_dpi = dpi_scale_percent.clamp(100, 400);
        let fallback_tuple = {
            let d = &self.topology.displays[idx];
            (d.width, d.height, d.refresh_hz)
        };
        let device_name = self.topology.displays[idx].name.clone();
        self.mode_restore_guard
            .snapshot_original_if_needed(&device_name, fallback_tuple);

        if self.dry_run {
            let disp = &mut self.topology.displays[idx];
            disp.width = width;
            disp.height = height;
            disp.refresh_hz = refresh_hz;
            disp.dpi_scale_percent = clamped_dpi;
            return;
        }

        #[cfg(windows)]
        {
            match win32_modes::negotiate_and_apply_physical_mode(
                &device_name,
                width,
                height,
                refresh_hz,
            ) {
                Some((applied_w, applied_h, applied_hz)) => {
                    let disp = &mut self.topology.displays[idx];
                    disp.width = applied_w;
                    disp.height = applied_h;
                    disp.refresh_hz = applied_hz;
                    disp.dpi_scale_percent = clamped_dpi;
                }
                None => {
                    // Panel EDID rejected unsupported mode: keep current physical resolution/Hz so
                    // DXGI capture surfaces remain 1:1 aligned, and update logical DPI hint cleanly.
                    warn!(
                        device = %device_name,
                        requested_w = width,
                        requested_h = height,
                        requested_hz = refresh_hz,
                        "physical panel EDID rejected requested display mode; keeping native physical mode"
                    );
                    if let Some(curr) = win32_modes::query_current_devmode(&device_name) {
                        let disp = &mut self.topology.displays[idx];
                        if curr.dmPelsWidth > 0 && curr.dmPelsHeight > 0 {
                            disp.width = curr.dmPelsWidth;
                            disp.height = curr.dmPelsHeight;
                        }
                        if curr.dmDisplayFrequency > 1 {
                            disp.refresh_hz = curr.dmDisplayFrequency.min(1000) as u16;
                        }
                    }
                }
            }
        }
    }

    fn reflow_non_sandbox_virtual_displays(&mut self) {
        let mut cursor_x = self
            .topology
            .displays
            .iter()
            .filter(|d| !d.is_virtual_idd && !d.is_seamless_sandbox)
            .map(|d| d.desktop_x + d.width as i32)
            .max()
            .unwrap_or(0);

        for disp in &mut self.topology.displays {
            if disp.is_virtual_idd && !disp.is_seamless_sandbox {
                disp.desktop_x = cursor_x;
                cursor_x += disp.width as i32;
            }
        }
    }

    fn validate_geometry(
        width: u32,
        height: u32,
        refresh_hz: u16,
    ) -> Result<(), VirtualDisplayError> {
        if !(640..=7680).contains(&width)
            || !(480..=4320).contains(&height)
            || !(24..=360).contains(&refresh_hz)
        {
            return Err(VirtualDisplayError::InvalidGeometry {
                width,
                height,
                refresh_hz,
            });
        }
        Ok(())
    }

    fn notify_idd_driver(&self, payload: &serde_json::Value) -> bool {
        if self.dry_run {
            return true;
        }
        #[cfg(windows)]
        {
            use std::io::Write;
            match std::fs::OpenOptions::new()
                .write(true)
                .open(&self.idd_pipe_path)
            {
                Ok(mut pipe) => {
                    let line = format!("{payload}\n");
                    if let Err(err) = pipe.write_all(line.as_bytes()) {
                        warn!(pipe = %self.idd_pipe_path, "IDD pipe write failed: {err}");
                        return false;
                    }
                    true
                }
                Err(err) => {
                    warn!(
                        pipe = %self.idd_pipe_path,
                        "PrismaDesk IDD driver is not installed; no virtual monitor was created: {err}"
                    );
                    false
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (&self.idd_pipe_path, payload);
            false
        }
    }
}

#[cfg(windows)]
pub mod win32_modes {
    use tracing::{debug, info};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{
        CDS_FULLSCREEN, CDS_TEST, ChangeDisplaySettingsExW, DEVMODEW, DISP_CHANGE_SUCCESSFUL,
        DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICEW, DM_BITSPERPEL, DM_DISPLAYFREQUENCY,
        DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS,
        ENUM_DISPLAY_SETTINGS_MODE, EnumDisplayDevicesW, EnumDisplaySettingsExW,
    };
    use windows::core::PCWSTR;

    /// Enumerates active attached Win32 display device names (e.g. `\\.\DISPLAY1`).
    pub fn enumerate_attached_display_devices() -> Vec<String> {
        let mut out = Vec::new();
        let mut dev_idx = 0u32;
        loop {
            let mut dd = DISPLAY_DEVICEW {
                cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
                ..Default::default()
            };
            let ok = unsafe { EnumDisplayDevicesW(PCWSTR::null(), dev_idx, &mut dd, 0).as_bool() };
            if !ok {
                break;
            }
            if (dd.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP) != 0 {
                let end = dd
                    .DeviceName
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(dd.DeviceName.len());
                out.push(String::from_utf16_lossy(&dd.DeviceName[..end]));
            }
            dev_idx += 1;
        }
        out
    }

    pub fn query_current_devmode(device_name: &str) -> Option<DEVMODEW> {
        let wide: Vec<u16> = device_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let ok = unsafe {
            EnumDisplaySettingsExW(
                PCWSTR(wide.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut dm,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
            .as_bool()
        };
        ok.then_some(dm)
    }

    /// Lists all 32-bpp `(width, height, refresh_hz)` modes supported by `device_name`'s EDID / driver.
    pub fn list_supported_modes(device_name: &str) -> Vec<(u32, u32, u16)> {
        let wide: Vec<u16> = device_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut modes = Vec::new();
        let mut idx = 0u32;
        loop {
            let mut dm = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            let ok = unsafe {
                EnumDisplaySettingsExW(
                    PCWSTR(wide.as_ptr()),
                    ENUM_DISPLAY_SETTINGS_MODE(idx),
                    &mut dm,
                    ENUM_DISPLAY_SETTINGS_FLAGS(0),
                )
                .as_bool()
            };
            if !ok {
                break;
            }
            if dm.dmBitsPerPel >= 32 && dm.dmPelsWidth >= 640 && dm.dmPelsHeight >= 480 {
                let hz = dm.dmDisplayFrequency.clamp(1, 1000) as u16;
                let triple = (dm.dmPelsWidth, dm.dmPelsHeight, hz);
                if !modes.contains(&triple) {
                    modes.push(triple);
                }
            }
            idx += 1;
        }
        modes
    }

    /// Picks the best EDID-advertised `DEVMODEW` matching `(target_w, target_h)` and closest `target_hz`.
    pub fn find_best_matching_devmode(
        device_name: &str,
        target_w: u32,
        target_h: u32,
        target_hz: u16,
    ) -> Option<DEVMODEW> {
        let wide: Vec<u16> = device_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut best: Option<(DEVMODEW, u32)> = None;
        let mut idx = 0u32;
        loop {
            let mut dm = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            let ok = unsafe {
                EnumDisplaySettingsExW(
                    PCWSTR(wide.as_ptr()),
                    ENUM_DISPLAY_SETTINGS_MODE(idx),
                    &mut dm,
                    ENUM_DISPLAY_SETTINGS_FLAGS(0),
                )
                .as_bool()
            };
            if !ok {
                break;
            }
            if dm.dmBitsPerPel >= 32 && dm.dmPelsWidth == target_w && dm.dmPelsHeight == target_h {
                let hz = dm.dmDisplayFrequency.max(1);
                let dist = hz.abs_diff(target_hz as u32);
                if dist == 0 {
                    return Some(dm);
                }
                if best.as_ref().is_none_or(|(_, best_dist)| dist < *best_dist) {
                    best = Some((dm, dist));
                }
            }
            idx += 1;
        }
        best.map(|(dm, _)| dm)
    }

    pub fn test_devmode(device_name: &str, dm: &DEVMODEW) -> bool {
        let wide: Vec<u16> = device_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let status = unsafe {
            ChangeDisplaySettingsExW(
                PCWSTR(wide.as_ptr()),
                Some(dm),
                HWND(std::ptr::null_mut()),
                CDS_TEST,
                None,
            )
        };
        status == DISP_CHANGE_SUCCESSFUL
    }

    pub fn apply_devmode(device_name: &str, dm: &DEVMODEW) -> bool {
        let wide: Vec<u16> = device_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let status = unsafe {
            ChangeDisplaySettingsExW(
                PCWSTR(wide.as_ptr()),
                Some(dm),
                HWND(std::ptr::null_mut()),
                CDS_FULLSCREEN,
                None,
            )
        };
        status == DISP_CHANGE_SUCCESSFUL
    }

    /// Negotiates and applies `(target_w, target_h, target_hz)` on `device_name`.
    /// Returns `Some((applied_w, applied_h, applied_hz))` on success, or `None` if rejected by EDID.
    pub fn negotiate_and_apply_physical_mode(
        device_name: &str,
        target_w: u32,
        target_h: u32,
        target_hz: u16,
    ) -> Option<(u32, u32, u16)> {
        let curr = query_current_devmode(device_name)?;
        if curr.dmPelsWidth == target_w
            && curr.dmPelsHeight == target_h
            && curr.dmDisplayFrequency == target_hz as u32
        {
            debug!(
                device = %device_name,
                target_w,
                target_h,
                target_hz,
                "physical display already running at exact requested mode"
            );
            return Some((target_w, target_h, target_hz));
        }

        // 1. Try exact or closest-Hz EDID mode for `(target_w, target_h)`
        if let Some(candidate) =
            find_best_matching_devmode(device_name, target_w, target_h, target_hz)
            && test_devmode(device_name, &candidate)
            && apply_devmode(device_name, &candidate)
        {
            let hz = candidate.dmDisplayFrequency.clamp(1, 1000) as u16;
            info!(
                device = %device_name,
                width = candidate.dmPelsWidth,
                height = candidate.dmPelsHeight,
                refresh_hz = hz,
                "applied matched physical Win32 display mode"
            );
            return Some((candidate.dmPelsWidth, candidate.dmPelsHeight, hz));
        }

        // 2. Try driver-synthesized custom mode based on current DEVMODEW via safe CDS_TEST probe
        let mut custom = curr;
        custom.dmPelsWidth = target_w;
        custom.dmPelsHeight = target_h;
        custom.dmDisplayFrequency = target_hz as u32;
        custom.dmBitsPerPel = 32;
        custom.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY | DM_BITSPERPEL;
        if test_devmode(device_name, &custom) && apply_devmode(device_name, &custom) {
            info!(
                device = %device_name,
                target_w,
                target_h,
                target_hz,
                "applied driver-scaled custom Win32 display mode"
            );
            return Some((target_w, target_h, target_hz));
        }

        None
    }
}
