//! Indirect Display Driver (IDD) Virtual Monitor controller & Privacy Screen manager.
//! Handles dynamic creation/resizing/removal of virtual displays (e.g. matching iPad Pro
//! `2732x2048@120Hz`, Mac Retina, or hidden offscreen Seamless RemoteApp sandboxes)
//! and physical monitor blanking.

use prismadesk_proto::{DisplayDescriptor, DisplayTopology, VirtualDisplayCommand};
use thiserror::Error;
use tracing::info;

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

/// Manages physical displays reported by DXGI alongside dynamically plugged PrismaDesk IDD virtual monitors.
pub struct VirtualDisplayController {
    topology: DisplayTopology,
    next_virtual_id: u32,
    idd_pipe_path: String,
    dry_run: bool,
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
        Self {
            topology: initial_topology,
            next_virtual_id,
            idd_pipe_path: r"\\.\pipe\PrismaDeskIddControl".to_string(),
            dry_run: !cfg!(windows),
        }
    }

    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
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
            refresh_hz: refresh_hz.clamp(30, 240),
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
            .ok_or_else(|| VirtualDisplayError::DriverIo("failed to allocate sandbox display".into()))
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
                let display_id = self.next_virtual_id;
                self.next_virtual_id += 1;

                let desktop_x = if for_seamless_sandbox {
                    let sandbox_right = self
                        .topology
                        .displays
                        .iter()
                        .filter(|d| d.is_seamless_sandbox)
                        .map(|d| d.desktop_x + d.width as i32)
                        .max()
                        .unwrap_or(SEAMLESS_SANDBOX_BASE_X);
                    sandbox_right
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

                self.notify_idd_driver(&serde_json::json!({
                    "op": "create",
                    "display_id": display_id,
                    "width": width,
                    "height": height,
                    "refresh_hz": refresh_hz,
                    "dpi_scale_percent": descriptor.dpi_scale_percent,
                    "hdr": hdr,
                    "sandbox": for_seamless_sandbox,
                }));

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
            VirtualDisplayCommand::ResizeMonitor {
                display_id,
                width,
                height,
                refresh_hz,
                dpi_scale_percent,
            } => {
                Self::validate_geometry(width, height, refresh_hz)?;
                let disp = self
                    .topology
                    .displays
                    .iter_mut()
                    .find(|d| d.display_id == display_id)
                    .ok_or(VirtualDisplayError::DisplayNotFound(display_id))?;
                if !disp.is_virtual_idd {
                    return Err(VirtualDisplayError::NotVirtualDisplay(display_id));
                }
                disp.width = width;
                disp.height = height;
                disp.refresh_hz = refresh_hz;
                disp.dpi_scale_percent = dpi_scale_percent.clamp(100, 400);

                self.notify_idd_driver(&serde_json::json!({
                    "op": "resize",
                    "display_id": display_id,
                    "width": width,
                    "height": height,
                    "refresh_hz": refresh_hz,
                    "dpi_scale_percent": dpi_scale_percent,
                }));
                info!(display_id, width, height, refresh_hz, "resized IDD virtual display");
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
                info!(display_id, "removed IDD virtual display");
            }
            VirtualDisplayCommand::SetPrivacyBlankPhysicalMonitors { enabled } => {
                self.topology.privacy_blank_screen = enabled;
                self.apply_privacy_blank_os(enabled);
                info!(enabled, "updated physical monitor privacy screen state");
            }
        }

        Ok(self.topology.clone())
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

    fn notify_idd_driver(&self, payload: &serde_json::Value) {
        if self.dry_run {
            return;
        }
        #[cfg(windows)]
        {
            use std::io::Write;
            use tracing::warn;
            match std::fs::OpenOptions::new()
                .write(true)
                .open(&self.idd_pipe_path)
            {
                Ok(mut pipe) => {
                    let line = format!("{payload}\n");
                    if let Err(err) = pipe.write_all(line.as_bytes()) {
                        warn!(pipe = %self.idd_pipe_path, "IDD pipe write failed: {err}");
                    }
                }
                Err(err) => {
                    warn!(
                        pipe = %self.idd_pipe_path,
                        "PrismaDesk IDD control pipe not present (logical topology updated): {err}"
                    );
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (&self.idd_pipe_path, payload);
        }
    }

    fn apply_privacy_blank_os(&self, enabled: bool) {
        if self.dry_run {
            return;
        }
        #[cfg(windows)]
        {
            use windows::Win32::Foundation::{LPARAM, WPARAM};
            use windows::Win32::UI::WindowsAndMessaging::{
                HWND_BROADCAST, SC_MONITORPOWER, SMTO_ABORTIFHUNG, SendMessageTimeoutW,
                WM_SYSCOMMAND,
            };

            // LPARAM = 2 powers off physical display panel; -1 wakes it up.
            // Virtual IDD displays continue rendering in VRAM unaffected.
            let power_state: isize = if enabled { 2 } else { -1 };
            let mut _result = 0usize;
            unsafe {
                let _ = SendMessageTimeoutW(
                    HWND_BROADCAST,
                    WM_SYSCOMMAND,
                    WPARAM(SC_MONITORPOWER as usize),
                    LPARAM(power_state),
                    SMTO_ABORTIFHUNG,
                    500,
                    Some(&mut _result),
                );
            }
        }
        #[cfg(not(windows))]
        {
            let _ = enabled;
        }
    }
}
