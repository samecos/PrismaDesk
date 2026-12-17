//! Indirect Display Driver (IDD) virtual-monitor controller, Win32 display-mode matching and
//! restore guard, and Privacy Mode state for the Windows host.
//!
//! `VirtualDisplayController` owns the host's current `DisplayTopology`. It handles
//! `VirtualDisplayCommand`s by driving both physical outputs (through GDI mode changes in
//! `win32_modes`) and PrismaDesk IDD virtual monitors through the driver's duplex JSON control
//! pipe (`\\.\pipe\PrismaDeskIddControl`). A virtual monitor is only advertised in the topology
//! after the driver confirms its `create` command; a virtual display the host cannot capture is
//! never created. After every acknowledged driver command the acknowledged OS identity (adapter
//! LUID, target ID and ContainerId) is retained so capture can re-enumerate the real OS outputs
//! and bind the same generation of descriptors used for input and tracks.
//!
//! The legacy `MatchClientDisplays` path resizes existing outputs and best-effort hot-plugs IDD
//! monitors for extra client screens. Newer clients send `ReconcileClientDisplays`, which is
//! delegated to the platform-independent `display_reconciler` through the
//! `DisplayReconcileOps` implementation; its per-screen report is kept pending until the caller
//! re-enumerates the OS topology and calls `revalidate_pending_display_mapping`.
//!
//! `DisplayModeRestoreGuard` snapshots each physical monitor's original `DEVMODEW` before a
//! session mode change and restores all of them on drop when enabled. `VirtualDisplayController`
//! also forwards Privacy Mode commands to the privacy curtain controller and mirrors the
//! resulting `privacy_blank_screen` flag into the topology.
//!
//! `VirtualDisplayController` tracks the IDD virtual monitors it creates during the session and
//! unloads them on `Drop` (or an explicit [`VirtualDisplayController::shutdown`]) through
//! per-display `remove` commands. Virtual displays that were already present in the initial
//! topology are never tracked or removed. The controller's `DisplayModeRestoreGuard` field is
//! still dropped normally after `Drop::drop`, restoring physical display modes.
//!
//! Platform support: all Win32/GDI and IDD pipe side effects are Windows-only; on non-Windows
//! targets the controller is permanently in dry-run mode and only updates its in-memory
//! topology.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use prismadesk_proto::{
    ClientMonitorSpec, DisplayDescriptor, DisplayMappingReport, DisplayMappingStatus,
    DisplayTopology, VirtualDisplayCommand, encode_privacy_curtain_coverage,
};
use thiserror::Error;
use tracing::{info, warn};

use crate::capture_dxgi_wgc::IddOsIdentity;
use crate::display_reconciler::{DisplayReconcileOps, PhysicalModeAttempt, reconcile_displays};
use crate::idd_client::{IddCommandOutcome, IddControlResponse, send_command};
use crate::privacy_curtain::{
    PrivacyCurtainController, PrivacyEvidence, PrivacyModeAppliedStatus, PrivacyModeConfig,
    privacy_mode_request_fully_applied,
};

/// Starting display ID reserved for PrismaDesk IDD virtual monitors.
///
/// New controllers allocate IDs from `max(FIRST_VIRTUAL_DISPLAY_ID, highest_existing_id + 1)`.
pub const FIRST_VIRTUAL_DISPLAY_ID: u32 = 100;

/// Offscreen X coordinate offset used when isolating Seamless RemoteApp windows onto a hidden sandbox display.
pub const SEAMLESS_SANDBOX_BASE_X: i32 = 16_384;

/// Errors returned by virtual-display commands and the IDD control path.
#[derive(Debug, Error)]
pub enum VirtualDisplayError {
    /// Monitor dimensions or refresh rate are outside the supported range.
    #[error("invalid monitor geometry: {width}x{height}@{refresh_hz}Hz")]
    InvalidGeometry {
        /// Requested width in pixels (`640..=7680`).
        width: u32,
        /// Requested height in pixels (`480..=4320`).
        height: u32,
        /// Requested refresh rate in hertz (`24..=360`).
        refresh_hz: u16,
    },
    /// The requested `display_id` is not present in the topology.
    #[error("display {0} not found")]
    DisplayNotFound(u32),
    /// A virtual-only operation targeted a physical monitor.
    #[error(
        "display {0} is a physical monitor and cannot be modified or removed as a virtual IDD display"
    )]
    NotVirtualDisplay(u32),
    /// The IDD control pipe was unavailable or did not confirm the command.
    #[error("IDD driver transport error: {0}")]
    DriverIo(String),
}

/// RAII guard that snapshots each physical monitor's original `DEVMODEW` before any session mode
/// change and automatically restores original resolution & refresh rate when dropped (if enabled).
///
/// Modes are keyed by Win32 device name and snapshotted once per session; the first snapshot is
/// preserved even if later commands change the mode again. Dry-run mode is always forced on
/// non-Windows targets and makes `restore_now` a no-op.
pub struct DisplayModeRestoreGuard {
    /// When true, no Win32 calls are made; snapshots only record the fallback tuple.
    dry_run: bool,
    /// Whether `Drop` calls `restore_now`.
    restore_on_drop: bool,
    /// Original `DEVMODEW` of each physical display, keyed by Win32 device name.
    #[cfg(windows)]
    saved_modes: BTreeMap<String, windows::Win32::Graphics::Gdi::DEVMODEW>,
    /// Fallback `(width, height, refresh_hz)` record used on non-Windows targets.
    #[cfg(not(windows))]
    saved_modes: BTreeMap<String, (u32, u32, u16)>,
}

impl Default for DisplayModeRestoreGuard {
    fn default() -> Self {
        Self::new(!cfg!(windows))
    }
}

impl DisplayModeRestoreGuard {
    /// Creates a guard with restore-on-drop enabled and dry-run forced off Windows.
    pub fn new(dry_run: bool) -> Self {
        Self {
            dry_run: dry_run || !cfg!(windows),
            restore_on_drop: true,
            saved_modes: BTreeMap::new(),
        }
    }

    /// Enables or disables dry-run mode; non-Windows targets are always dry-run.
    pub fn set_dry_run(&mut self, dry_run: bool) {
        self.dry_run = dry_run || !cfg!(windows);
    }

    /// Sets whether dropping the guard restores the snapshotted modes.
    pub fn set_restore_on_drop(&mut self, restore: bool) {
        self.restore_on_drop = restore;
    }

    /// Returns whether dropping the guard restores snapshotted modes.
    pub fn restore_on_drop(&self) -> bool {
        self.restore_on_drop
    }

    /// Returns how many physical devices have a saved pre-session mode.
    pub fn saved_device_count(&self) -> usize {
        self.saved_modes.len()
    }

    /// Snapshots `device_name`'s current physical display mode once (subsequent calls during the
    /// same session preserve the initial pre-session mode).
    ///
    /// In dry-run mode the `fallback` `(width, height, refresh_hz)` tuple is stored instead of
    /// querying Windows. On Windows a failed `DEVMODEW` query records nothing, so a later call can
    /// retry.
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
    ///
    /// Drains the snapshot map first, so entries are not retried if applying a mode fails. Does
    /// nothing in dry-run mode or when no modes were saved.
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
    /// Restores saved modes on drop when `restore_on_drop` is enabled and snapshots exist.
    fn drop(&mut self) {
        if self.restore_on_drop && !self.saved_modes.is_empty() {
            self.restore_now();
        }
    }
}

/// Manages physical displays reported by DXGI alongside dynamically plugged PrismaDesk IDD virtual
/// monitors, Win32 physical mode matching, and `PrivacyCurtainController`.
///
/// `topology` is the last committed descriptor generation shared with capture/input consumers.
/// Driver-acknowledged OS identities are stored per display ID so capture can re-enumerate the
/// real OS outputs; removed monitors are absent from the map by construction. In dry-run mode no
/// control-pipe or Win32 calls are made and topology changes are applied in memory only.
pub struct VirtualDisplayController {
    /// Latest known display topology snapshot.
    topology: DisplayTopology,
    /// Next display ID to allocate to a virtual monitor; never reused within this controller.
    next_virtual_id: u32,
    /// Path of the IDD driver's duplex control pipe.
    idd_pipe_path: String,
    /// When true, IDD and Win32 side effects are skipped and simulated in memory.
    dry_run: bool,
    /// Privacy Mode curtain and input-lockout controller.
    privacy_curtain: PrivacyCurtainController,
    /// Keep the immediate result separate: a later query must not upgrade a timed-out apply.
    privacy_reply: Option<PrivacyModeAppliedStatus>,
    /// Only sessions which requested privacy subscribe to worker changes and refreshes.
    last_privacy_report: Option<((bool, u32, bool, bool), Instant)>,
    /// Snapshots and restores original physical display modes across the session.
    mode_restore_guard: DisplayModeRestoreGuard,
    /// Newest reconciliation report until the caller takes and revalidates it.
    pending_display_mapping_report: Option<DisplayMappingReport>,
    /// Next non-zero request ID for one IDD control-pipe command.
    next_idd_command_request_id: u64,
    /// Latest driver-acknowledged OS identities, keyed by PrismaDesk display ID.
    idd_identities: BTreeMap<u32, IddControlResponse>,
    /// Display IDs of IDD virtual monitors created by this controller during the session and not
    /// yet confirmed removed. Pre-existing virtual displays from the initial topology are never
    /// inserted, so teardown can never unload monitors this controller did not mount.
    session_mounted_virtual_ids: BTreeSet<u32>,
    /// Test-only recorder of IDD control payloads (including dry-run commands).
    #[cfg(test)]
    command_log: Option<std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>>,
    /// Test-only switch making the next IDD command report an unconfirmed failure.
    #[cfg(test)]
    fail_next_idd_command: bool,
}

impl VirtualDisplayController {
    /// Creates a controller seeded with `initial_topology`.
    ///
    /// The first virtual display ID is `max(100, highest existing ID + 1)`. The control pipe path
    /// is `\\.\pipe\PrismaDeskIddControl`, and the controller starts in dry-run mode off Windows.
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
            privacy_reply: None,
            last_privacy_report: None,
            mode_restore_guard: DisplayModeRestoreGuard::new(dry_run),
            pending_display_mapping_report: None,
            next_idd_command_request_id: 1,
            idd_identities: BTreeMap::new(),
            session_mounted_virtual_ids: BTreeSet::new(),
            #[cfg(test)]
            command_log: None,
            #[cfg(test)]
            fail_next_idd_command: false,
        }
    }

    /// Switches the controller (and its privacy and mode-restore helpers) to dry-run mode.
    ///
    /// Non-Windows targets always remain in dry-run mode regardless of `dry_run`.
    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        let effective = dry_run || !cfg!(windows);
        self.dry_run = effective;
        self.privacy_curtain = std::mem::take(&mut self.privacy_curtain).with_dry_run(effective);
        self.mode_restore_guard.set_dry_run(effective);
        self
    }

    /// Returns the current display topology snapshot.
    pub fn topology(&self) -> &DisplayTopology {
        &self.topology
    }

    /// Takes the newest full-topology mapping report. A second call returns None until
    /// another ReconcileClientDisplays command produces a new report.
    pub fn take_display_mapping_report(&mut self) -> Option<DisplayMappingReport> {
        self.pending_display_mapping_report.take()
    }

    /// Returns whether the controller is in dry-run mode.
    pub fn is_dry_run(&self) -> bool {
        self.dry_run
    }

    /// Full snapshot for capture re-enumeration. Removed monitors are absent by construction.
    ///
    /// Only driver-acknowledged identities with `has_os_identity` are included; entries are
    /// dropped on removal and when a legacy write-only driver leaves the identity unverified.
    pub fn idd_os_identity_snapshot(&self) -> Vec<IddOsIdentity> {
        self.idd_identities
            .values()
            .filter(|identity| identity.has_os_identity)
            .map(|identity| IddOsIdentity {
                display_id: identity.display_id,
                os_adapter_luid_high: identity.os_adapter_luid_high,
                os_adapter_luid_low: identity.os_adapter_luid_low,
                os_target_id: identity.os_target_id,
                container_id: identity.container_id.clone(),
            })
            .collect()
    }

    /// Commits the same actual generation used by capture, input, and subsequent reconciliation.
    ///
    /// Replaces `topology` with the re-enumerated OS snapshot; failed and pending report entries
    /// are not recalculated here (call `revalidate_pending_display_mapping` first). Driver identities
    /// whose IDD output is absent are dropped so a later refresh cannot bind a stale target.
    pub fn commit_display_topology(&mut self, topology: DisplayTopology) {
        let present_virtual_ids: BTreeSet<u32> = topology
            .displays
            .iter()
            .filter(|display| display.is_virtual_idd)
            .map(|display| display.display_id)
            .collect();
        self.idd_identities
            .retain(|display_id, _| present_virtual_ids.contains(display_id));
        self.topology = topology;
    }

    /// Returns whether one provisional output has the same verified identity in the OS snapshot.
    /// Virtual outputs require both the logical ID and IDD type to match; physical outputs retain
    /// the legacy ID/name fallback used by enumeration backends.
    fn output_identity_matches(
        provisional: &DisplayDescriptor,
        actual: &DisplayDescriptor,
    ) -> bool {
        if provisional.is_virtual_idd || actual.is_virtual_idd {
            return provisional.is_virtual_idd
                && actual.is_virtual_idd
                && provisional.display_id == actual.display_id;
        }
        provisional.display_id == actual.display_id
            || (!provisional.name.is_empty() && provisional.name == actual.name)
    }

    /// Returns true when every applied report entry has a matching output in `actual`.
    ///
    /// A missing report or entries already failed without an output do not delay completion. An
    /// incomplete snapshot returns false so the host can retry while IDD arrival is asynchronous.
    pub fn pending_display_mapping_outputs_present(&self, actual: &DisplayTopology) -> bool {
        let Some(report) = self.pending_display_mapping_report.as_ref() else {
            return true;
        };
        report
            .entries
            .iter()
            .filter_map(|entry| entry.applied.as_ref())
            .all(|provisional| {
                actual
                    .displays
                    .iter()
                    .any(|display| Self::output_identity_matches(provisional, display))
            })
    }

    /// Returns whether the actual snapshot contains exactly the currently expected IDD outputs.
    ///
    /// Unlike a driver write/acknowledgement, this checks both delayed arrival and delayed removal.
    /// Physical outputs are deliberately excluded; their per-request presence is checked above.
    pub fn idd_output_ids_match_actual(&self, actual: &DisplayTopology) -> bool {
        let expected: BTreeSet<u32> = self
            .topology
            .displays
            .iter()
            .filter(|display| display.is_virtual_idd)
            .map(|display| display.display_id)
            .collect();
        let observed: BTreeSet<u32> = actual
            .displays
            .iter()
            .filter(|display| display.is_virtual_idd)
            .map(|display| display.display_id)
            .collect();
        expected == observed
    }

    /// Replaces provisional descriptors with the actual OS generation and recomputes each result.
    ///
    /// An entry's provisional descriptor is matched in `actual` by display ID and virtual/physical
    /// type, or for physical descriptors by device name. Matches recompute `Exact`
    /// only when every requested mode and layout field matches, otherwise `Degraded`. Entries
    /// whose output disappeared become `Failed`; entries without an applied descriptor are left
    /// untouched.
    pub fn revalidate_pending_display_mapping(&mut self, actual: &DisplayTopology) {
        self.revalidate_pending_display_mapping_with_capture(actual, |_| Ok(()));
    }

    /// Revalidates the pending report and requires each applied output to pass a real capture bind.
    ///
    /// The callback must acquire the same capture resource used by video tracks. A failed bind
    /// fails only that entry and clears its applied descriptor so it cannot become an active track.
    pub fn revalidate_pending_display_mapping_with_capture<F>(
        &mut self,
        actual: &DisplayTopology,
        mut ensure_capturable: F,
    ) where
        F: FnMut(u32) -> Result<(), String>,
    {
        let Some(report) = self.pending_display_mapping_report.as_mut() else {
            return;
        };
        for entry in &mut report.entries {
            let Some(provisional) = entry.applied.take() else {
                continue;
            };
            let Some(current) = actual
                .displays
                .iter()
                .find(|display| Self::output_identity_matches(&provisional, display))
                .cloned()
            else {
                entry.status = DisplayMappingStatus::Failed;
                entry.detail = format!(
                    "{}; host output {} was absent after OS topology re-enumeration",
                    entry.detail, provisional.display_id
                );
                continue;
            };
            if let Err(err) = ensure_capturable(current.display_id) {
                entry.status = DisplayMappingStatus::Failed;
                entry.applied = None;
                entry.detail = format!(
                    "{}; host output {} was enumerated but capture binding failed: {err}",
                    entry.detail, current.display_id
                );
                continue;
            }
            let requested = &entry.requested;
            let exact = requested.width == current.width
                && requested.height == current.height
                && requested.refresh_hz == current.refresh_hz
                && requested.dpi_scale_percent == current.dpi_scale_percent
                && requested.desktop_x == current.desktop_x
                && requested.desktop_y == current.desktop_y
                && requested.is_primary == current.is_primary;
            entry.status = if exact {
                DisplayMappingStatus::Exact
            } else {
                DisplayMappingStatus::Degraded
            };
            entry.applied = Some(current);
            entry.detail = format!("{}; OS topology re-enumerated", entry.detail);
        }
    }

    /// Returns the OS identity acknowledged by the new duplex IDD driver, if available.
    ///
    /// The response includes the acknowledged adapter LUID/target ID, connector index and
    /// whether the driver resolved an OS identity for the display.
    pub fn idd_os_identity(&self, display_id: u32) -> Option<&IddControlResponse> {
        self.idd_identities.get(&display_id)
    }

    /// Returns the descriptor for `display_id` in the current topology, if present.
    pub fn find_display(&self, display_id: u32) -> Option<&DisplayDescriptor> {
        self.topology
            .displays
            .iter()
            .find(|d| d.display_id == display_id)
    }

    /// Returns the current Privacy Mode status with `active` set only on complete application.
    pub fn privacy_status(&self) -> PrivacyModeAppliedStatus {
        self.normalized_privacy_status(self.privacy_curtain.status())
    }

    /// Returns the number of non-virtual physical outputs the curtain worker must cover.
    pub fn privacy_physical_monitor_count(&self) -> u32 {
        self.topology
            .displays
            .iter()
            .filter(|display| !display.is_virtual_idd && !display.is_seamless_sandbox)
            .count() as u32
    }

    /// Returns whether the OS-wide curtain count can be compared with physical outputs safely.
    fn privacy_curtain_identity_is_unambiguous(&self) -> bool {
        self.topology.displays.iter().all(|display| {
            // A dry run creates no OS outputs for its own simulated IDD monitors. Real or
            // pre-existing virtual outputs still make an OS-wide window count ambiguous.
            (!display.is_virtual_idd && !display.is_seamless_sandbox)
                || (self.dry_run
                    && self
                        .session_mounted_virtual_ids
                        .contains(&display.display_id))
        })
    }

    /// Converts raw worker evidence into a complete-request verdict.
    fn normalized_privacy_status(
        &self,
        mut status: PrivacyModeAppliedStatus,
    ) -> PrivacyModeAppliedStatus {
        let config = self.privacy_curtain.config();
        let physical_monitors = self.privacy_physical_monitor_count();
        if self.dry_run && status.evidence == PrivacyEvidence::Observed {
            status.curtain_monitors = if config.blank_physical_monitors {
                physical_monitors
            } else {
                0
            };
        }
        status.active = (!config.blank_physical_monitors
            || self.privacy_curtain_identity_is_unambiguous())
            && privacy_mode_request_fully_applied(config, physical_monitors, status);
        status
    }

    fn apply_privacy(&mut self, config: PrivacyModeConfig) {
        let result = self.privacy_curtain.apply(config);
        let status = self.normalized_privacy_status(result);
        self.privacy_reply = Some(status);
        self.privacy_components(status);
        info!(?status, "host privacy mode apply result");
    }

    /// The topology bit describes curtains only. A stale or ambiguous count must not carry
    /// the verification bit, even when the raw number happens to match the physical count.
    fn privacy_components(&mut self, status: PrivacyModeAppliedStatus) -> (bool, u32, bool, bool) {
        let physical = self.privacy_physical_monitor_count();
        let verified = status.evidence != PrivacyEvidence::Unconfirmed
            && (status.curtain_monitors == 0 || self.privacy_curtain_identity_is_unambiguous());
        self.topology.privacy_blank_screen =
            verified && physical > 0 && status.curtain_monitors == physical;
        if !verified {
            return (false, 0, false, false);
        }
        (
            status.active,
            encode_privacy_curtain_coverage(status.curtain_monitors, physical),
            status.physical_input_blocked,
            status.local_speakers_muted,
        )
    }

    /// Both host loops use this for the command result, unsolicited changes (including local
    /// emergency unlock) and a one-second refresh while effects may still be present.
    pub fn poll_privacy_report(&mut self, now: Instant) -> Option<(bool, u32, bool, bool)> {
        let reply = self.privacy_reply.take();
        if reply.is_none() && self.last_privacy_report.is_none() {
            return None;
        }
        let status = reply.unwrap_or_else(|| self.privacy_status());
        let components = self.privacy_components(status);
        if reply.is_none()
            && let Some((previous, sent_at)) = self.last_privacy_report
            && components == previous
            && now.saturating_duration_since(sent_at) < Duration::from_secs(1)
        {
            return None;
        }
        self.last_privacy_report = Some((components, now));
        Some(components)
    }

    /// Returns the Privacy Mode curtain controller.
    pub fn privacy_curtain(&self) -> &PrivacyCurtainController {
        &self.privacy_curtain
    }

    /// Returns the Privacy Mode curtain controller mutably.
    pub fn privacy_curtain_mut(&mut self) -> &mut PrivacyCurtainController {
        &mut self.privacy_curtain
    }

    /// Returns the physical display-mode restore guard.
    pub fn mode_restore_guard(&self) -> &DisplayModeRestoreGuard {
        &self.mode_restore_guard
    }

    /// Returns the existing Seamless RemoteApp sandbox display, or creates a hidden IDD virtual
    /// display sized for the requested remote client viewport.
    ///
    /// Width and height are clamped to at least 1280x720, refresh to `30..=360` Hz and DPI to
    /// `100..=300`%; HDR is disabled. If no sandbox display exists after the create command it
    /// returns `VirtualDisplayError::DriverIo`.
    ///
    /// # Errors
    ///
    /// Returns an error when the create command is rejected or no sandbox display appears in
    /// the updated topology.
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
    ///
    /// Virtual monitor create, resize and remove operations update the in-memory topology only
    /// after the IDD driver confirms the command (or immediately in dry-run mode).
    /// `MatchClientDisplays` resizes existing outputs and best-effort adds IDD monitors;
    /// `ReconcileClientDisplays` delegates to `display_reconciler` and stores its report for
    /// `take_display_mapping_report`. Privacy commands update the curtain controller and the
    /// topology's `privacy_blank_screen` flag.
    ///
    /// # Errors
    ///
    /// Returns `InvalidGeometry` for out-of-range geometry, `DisplayNotFound` for an unknown
    /// display ID, `NotVirtualDisplay` when removing a physical monitor, and `DriverIo` when the
    /// IDD driver does not confirm a create command.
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
                )?;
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

                // Virtual outputs resize through the IDD control pipe; physical outputs
                // negotiate a Win32 mode instead.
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
                        // Keep it in `session_mounted_virtual_ids` so teardown still attempts to
                        // unload it if the driver returns before this controller drops.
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

                if self.notify_idd_driver(&serde_json::json!({
                    "op": "remove",
                    "display_id": display_id,
                })) {
                    self.session_mounted_virtual_ids.remove(&display_id);
                } else {
                    warn!(
                        display_id,
                        "IDD remove command was not confirmed; keeping display tracked for teardown retry"
                    );
                }
                self.reflow_non_sandbox_virtual_displays();
                info!(display_id, "removed IDD virtual display");
            }
            VirtualDisplayCommand::SetPrivacyBlankPhysicalMonitors { enabled } => {
                self.apply_privacy(PrivacyModeConfig {
                    blank_physical_monitors: enabled,
                    ..self.privacy_curtain.config()
                });
            }
            VirtualDisplayCommand::SetPrivacyMode {
                blank_physical_monitors,
                block_physical_input,
                mute_local_speakers,
            } => {
                self.apply_privacy(PrivacyModeConfig {
                    blank_physical_monitors,
                    block_physical_input,
                    mute_local_speakers,
                });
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

                // Map each client screen onto the non-sandbox output at the same list position;
                // extra client screens are created as IDD monitors below.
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
                        if let Err(err) = self.create_virtual_monitor_internal(
                            spec.width,
                            spec.height,
                            spec.refresh_hz,
                            spec.dpi_scale_percent,
                            false,
                            false,
                        ) {
                            // Preserve legacy best-effort behavior, but never advertise a
                            // monitor whose driver create command failed.
                            warn!(
                                display_index = spec.display_index,
                                "legacy MatchClientDisplays could not create IDD monitor: {err}"
                            );
                        }
                    }
                }

                // Remove excess virtual non-sandbox displays if client requested fewer monitors than
                // previously plugged virtual monitors (physical displays are never removed).
                if specs.len() < existing_non_sandbox.len() && !specs.is_empty() {
                    let excess_virtual_ids: Vec<u32> = existing_non_sandbox[specs.len()..]
                        .iter()
                        .filter_map(|&idx| {
                            let d = &self.topology.displays[idx];
                            (d.is_virtual_idd
                                && self.session_mounted_virtual_ids.contains(&d.display_id))
                            .then_some(d.display_id)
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
                            if self.notify_idd_driver(&serde_json::json!({
                                "op": "remove",
                                "display_id": vid,
                            })) {
                                self.session_mounted_virtual_ids.remove(&vid);
                            } else {
                                warn!(
                                    display_id = vid,
                                    "IDD remove command was not confirmed while shrinking the legacy display match; keeping display tracked for teardown retry"
                                );
                            }
                        }
                    }
                }

                self.reflow_non_sandbox_virtual_displays();
            }
            VirtualDisplayCommand::ReconcileClientDisplays {
                request_id,
                displays,
                restore_on_disconnect,
            } => {
                // Full-topology reconciliation runs through the platform-independent reconciler;
                // the caller revalidates the stored report after OS topology re-enumeration.
                self.mode_restore_guard
                    .set_restore_on_drop(restore_on_disconnect);
                let initial_displays = self.topology.displays.clone();
                let report = reconcile_displays(&initial_displays, request_id, &displays, self);
                self.pending_display_mapping_report = Some(report);
            }
        }

        Ok(self.topology.clone())
    }

    /// Allocates an IDD virtual monitor and announces it to the client topology.
    ///
    /// The new monitor is positioned to the right of the existing non-sandbox displays (or of the
    /// existing sandbox displays starting at `SEAMLESS_SANDBOX_BASE_X`) and is primary only when
    /// the topology is empty. DPI is clamped to `100..=400`%. The descriptor is pushed to the
    /// topology and the ID is advanced only after the driver confirms the create command; if no
    /// driver is present the call fails without advertising an uncapturable display.
    fn create_virtual_monitor_internal(
        &mut self,
        width: u32,
        height: u32,
        refresh_hz: u16,
        dpi_scale_percent: u16,
        hdr: bool,
        for_seamless_sandbox: bool,
    ) -> Result<DisplayDescriptor, VirtualDisplayError> {
        let display_id = self.next_virtual_id;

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
            // The create command may already have reached the driver even though no matching
            // confirmation arrived (for example a response timeout or a closed pipe). Remember
            // this display id for teardown and never reuse it for a retry, so a monitor that
            // did materialize can still be removed and is not leaked as a ghost output.
            self.session_mounted_virtual_ids.insert(display_id);
            self.next_virtual_id += 1;
            warn!(
                display_id,
                width,
                height,
                refresh_hz,
                "refusing to advertise an unconfirmed IDD virtual display; teardown will try to remove it"
            );
            return Err(VirtualDisplayError::DriverIo(format!(
                "IDD driver did not confirm create command for display {display_id}"
            )));
        }

        info!(
            display_id,
            width,
            height,
            refresh_hz,
            sandbox = for_seamless_sandbox,
            "IDD create command accepted; OS arrival unverified"
        );
        self.next_virtual_id += 1;
        self.topology.displays.push(descriptor.clone());
        self.session_mounted_virtual_ids.insert(display_id);
        Ok(descriptor)
    }

    /// Resizes the physical output at `idx` by negotiating a Win32 mode.
    ///
    /// Snapshots the original mode first (once per device per session). In dry-run mode only
    /// the descriptor is updated. On Windows the requested mode is negotiated against the EDID;
    /// if the panel rejects it, the descriptor keeps the OS's current resolution and refresh
    /// rate and leaves the DPI scale unchanged.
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
                    // Panel EDID rejected unsupported mode: keep the OS's current resolution/Hz so
                    // DXGI capture surfaces remain 1:1 aligned; DPI scale is left unchanged.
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

    /// Lays out non-sandbox virtual displays left to right after the physical outputs.
    ///
    /// `desktop_x` is computed from the right edge of all non-virtual, non-sandbox displays (or
    /// `0`); only `desktop_x` of non-sandbox virtual displays is changed. Legacy commands call
    /// this after changes; full-topology reconciliation deliberately keeps client positions and
    /// reports layout differences as degraded instead.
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

    /// Validates monitor geometry against `640..=7680` x `480..=4320` at `24..=360` Hz.
    ///
    /// DPI scale is not validated here; callers clamp it.
    ///
    /// # Errors
    ///
    /// Returns `VirtualDisplayError::InvalidGeometry` when any value is out of range.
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

    /// Allocates a process-local non-zero ID for exactly one control-pipe command.
    fn allocate_idd_command_request_id(&mut self) -> u64 {
        let request_id = self.next_idd_command_request_id;
        self.next_idd_command_request_id = self.next_idd_command_request_id.wrapping_add(1);
        if self.next_idd_command_request_id == 0 {
            self.next_idd_command_request_id = 1;
        }
        request_id
    }

    /// Records a successful driver response or an explicitly unverified legacy write.
    fn record_idd_command_outcome(
        &mut self,
        op: &str,
        display_id: u32,
        outcome: IddCommandOutcome,
    ) -> bool {
        match outcome {
            IddCommandOutcome::Applied(response) => {
                if op == "remove" {
                    self.idd_identities.remove(&display_id);
                } else if response.has_os_identity {
                    self.idd_identities.insert(display_id, response);
                } else {
                    self.idd_identities.remove(&display_id);
                }
                true
            }
            IddCommandOutcome::AcceptedUnverified => {
                // A write-only driver cannot confirm IddCx arrival or provide a fresh identity.
                self.idd_identities.remove(&display_id);
                true
            }
        }
    }

    /// Sends one JSON command to the IDD control pipe and records the driver's answer.
    ///
    /// Returns `true` immediately in dry-run mode. The command is confirmed only when
    /// `send_command` receives a driver result with a matching `request_id`, `op` and
    /// `display_id` and `ok = true`; that response's OS identity replaces the stored identity
    /// for the display (or removes it for `remove`). A legacy write-only pipe is treated as
    /// accepted but unverified: the identity is discarded and the call still returns `true` so
    /// compatibility is preserved. Any transport, timeout or rejection error logs a warning and
    /// returns `false`.
    fn notify_idd_driver(&mut self, payload: &serde_json::Value) -> bool {
        #[cfg(test)]
        if let Some(log) = &self.command_log
            && let Ok(mut entries) = log.lock()
        {
            entries.push(payload.clone());
        }
        #[cfg(test)]
        if self.fail_next_idd_command {
            self.fail_next_idd_command = false;
            return false;
        }
        if self.dry_run {
            return true;
        }
        // Client reconciliation IDs and standalone commands are not pipe correlation IDs: every
        // driver command gets its own non-zero ID so stale replies cannot be accepted.
        let request_id = self.allocate_idd_command_request_id();
        let display_id = payload
            .get("display_id")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_default() as u32;
        let op = payload
            .get("op")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        match send_command(&self.idd_pipe_path, request_id, payload) {
            Ok(outcome) => self.record_idd_command_outcome(op, display_id, outcome),
            Err(err) => {
                warn!(
                    pipe = %self.idd_pipe_path,
                    display_id,
                    request_id,
                    "PrismaDesk IDD command was not confirmed: {err}"
                );
                false
            }
        }
    }
}

impl DisplayReconcileOps for VirtualDisplayController {
    /// Applies the requested mode to a physical monitor and reports whether it matched exactly.
    ///
    /// The physical output is never removed or replaced here: `actual` is the capturable
    /// descriptor after the attempt, and `exact_mode` is true only when width, height, refresh
    /// rate and DPI scale all equal the request. Layout fields are ignored by `exact_mode`.
    fn apply_physical_mode(
        &mut self,
        current: &DisplayDescriptor,
        requested: &ClientMonitorSpec,
    ) -> PhysicalModeAttempt {
        let Some(index) = self
            .topology
            .displays
            .iter()
            .position(|display| display.display_id == current.display_id)
        else {
            return PhysicalModeAttempt {
                actual: current.clone(),
                exact_mode: false,
                detail: format!(
                    "physical host display {} disappeared before mode reconciliation",
                    current.display_id
                ),
            };
        };

        // This helper snapshots only the original physical DEVMODE. It never snapshots
        // virtual outputs, and the restore guard's drop behavior remains unchanged.
        self.resize_physical_display_at_index(
            index,
            requested.width,
            requested.height,
            requested.refresh_hz,
            requested.dpi_scale_percent,
        );
        let actual = self.topology.displays[index].clone();
        let exact_mode = actual.width == requested.width
            && actual.height == requested.height
            && actual.refresh_hz == requested.refresh_hz
            && actual.dpi_scale_percent == requested.dpi_scale_percent;
        let detail = if exact_mode {
            format!(
                "physical driver accepted the exact requested mode on {}",
                current.name
            )
        } else {
            format!(
                "physical EDID/mode negotiation did not accept the exact request on {}; actual mode is {}x{}@{}Hz/{}%",
                current.name,
                actual.width,
                actual.height,
                actual.refresh_hz,
                actual.dpi_scale_percent
            )
        };
        PhysicalModeAttempt {
            actual,
            exact_mode,
            detail,
        }
    }

    /// Resizes an existing non-sandbox virtual display through the IDD control pipe.
    ///
    /// On success the descriptor's mode fields are updated and returned without changing layout
    /// or reflowing other virtual displays; on failure a diagnostic string is returned so the
    /// reconciler can try a fresh IDD replacement.
    fn resize_virtual(
        &mut self,
        current: &DisplayDescriptor,
        requested: &ClientMonitorSpec,
    ) -> Result<DisplayDescriptor, String> {
        let Some(index) = self.topology.displays.iter().position(|display| {
            display.display_id == current.display_id
                && display.is_virtual_idd
                && !display.is_seamless_sandbox
        }) else {
            return Err(format!(
                "virtual host display {} is no longer present",
                current.display_id
            ));
        };

        if !self.notify_idd_driver(&serde_json::json!({
            "op": "resize",
            "display_id": current.display_id,
            "width": requested.width,
            "height": requested.height,
            "refresh_hz": requested.refresh_hz,
            "dpi_scale_percent": requested.dpi_scale_percent,
        })) {
            return Err(format!(
                "IDD driver did not accept resize command for display {}",
                current.display_id
            ));
        }

        let display = &mut self.topology.displays[index];
        display.width = requested.width;
        display.height = requested.height;
        display.refresh_hz = requested.refresh_hz;
        display.dpi_scale_percent = requested.dpi_scale_percent;
        // Do not call the legacy rightward reflow here: target coordinates stay
        // independent, and unapplied OS layout differences are reported as Degraded.
        Ok(display.clone())
    }

    /// Creates a non-sandbox, non-HDR IDD virtual display for `requested`.
    ///
    /// The returned descriptor carries a provisional display ID; the caller must re-enumerate
    /// the OS topology before treating it as final. Errors are converted to a diagnostic string.
    fn create_virtual(
        &mut self,
        requested: &ClientMonitorSpec,
    ) -> Result<DisplayDescriptor, String> {
        self.create_virtual_monitor_internal(
            requested.width,
            requested.height,
            requested.refresh_hz,
            requested.dpi_scale_percent,
            false,
            false,
        )
        .map_err(|error| error.to_string())
    }

    /// Removes an unused non-sandbox virtual display from the topology and the IDD driver.
    ///
    /// Does nothing for pre-existing displays, absent IDs, or non-virtual/sandbox outputs. A failed
    /// driver remove command is warned about but does not restore the descriptor. No reflow is
    /// performed after a full-topology reconciliation.
    fn remove_virtual(&mut self, display_id: u32) {
        if !self.session_mounted_virtual_ids.contains(&display_id) {
            return;
        }
        let Some(index) = self.topology.displays.iter().position(|display| {
            display.display_id == display_id
                && display.is_virtual_idd
                && !display.is_seamless_sandbox
        }) else {
            return;
        };
        self.topology.displays.remove(index);
        if self.notify_idd_driver(&serde_json::json!({
            "op": "remove",
            "display_id": display_id,
        })) {
            self.session_mounted_virtual_ids.remove(&display_id);
        } else {
            warn!(
                display_id,
                "IDD remove command failed after shrinking the requested topology; keeping display tracked for teardown retry"
            );
        }
        // Deliberately no legacy reflow after a full-topology reconciliation.
    }
}

impl VirtualDisplayController {
    /// Unloads every IDD virtual display created by this controller during the current session.
    ///
    /// Each tracked display is removed from the in-memory topology and OS-identity map, then the
    /// IDD control pipe is asked to `remove` it (waiting for driver confirmation in production).
    /// Only display IDs successfully created by this controller are tracked, so virtual displays
    /// that were already present in the initial topology are never touched. A failed remove
    /// command is logged (never panics) and the display stays tracked so a later call or `Drop`
    /// can retry. In dry-run mode only the in-memory state changes and no pipe I/O is performed.
    /// Calling this repeatedly is safe: confirmed removals are not sent again.
    pub fn shutdown(&mut self) {
        if self.session_mounted_virtual_ids.is_empty() {
            return;
        }
        let display_ids: Vec<u32> = self.session_mounted_virtual_ids.iter().copied().collect();
        for display_id in display_ids.into_iter().rev() {
            self.topology
                .displays
                .retain(|display| !(display.display_id == display_id && display.is_virtual_idd));
            self.idd_identities.remove(&display_id);
            if self.notify_idd_driver(&serde_json::json!({
                "op": "remove",
                "display_id": display_id,
            })) {
                self.session_mounted_virtual_ids.remove(&display_id);
                info!(
                    display_id,
                    "unloaded session IDD virtual display on controller teardown"
                );
            } else {
                warn!(
                    display_id,
                    "IDD remove command was not confirmed during controller teardown; display remains tracked"
                );
            }
        }
    }
}

impl Drop for VirtualDisplayController {
    /// Unloads all IDD virtual displays still mounted by this session.
    ///
    /// After this returns, Rust drops the fields (including `mode_restore_guard`, whose own
    /// `Drop` restores physical display modes).
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Windows GDI display-mode helpers for enumerating displays, querying modes and negotiating and
/// applying physical modes.
///
/// Device names are converted to NUL-terminated UTF-16 buffers before calling the Unicode
/// `EnumDisplay*` / `ChangeDisplaySettingsExW` APIs. A rejected call is reported as `false`,
/// an empty list or `None`.
#[cfg(windows)]
pub mod win32_modes {
    use tracing::{debug, info};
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
            // SAFETY: `dd` is a valid writable `DISPLAY_DEVICEW` with `cb` set; the call writes
            // the device description into it and no pointer outlives the call.
            let ok = unsafe { EnumDisplayDevicesW(PCWSTR::null(), dev_idx, &mut dd, 0).as_bool() };
            if !ok {
                break;
            }
            if (dd.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP).0 != 0 {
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

    /// Returns the current `DEVMODEW` for `device_name` via `ENUM_CURRENT_SETTINGS`, or `None`
    /// when the query fails.
    pub fn query_current_devmode(device_name: &str) -> Option<DEVMODEW> {
        let wide: Vec<u16> = device_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: `wide` is a live NUL-terminated UTF-16 buffer and `dm` is a valid writable
        // `DEVMODEW` with `dmSize` set.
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
    ///
    /// Enumerates modes until `EnumDisplaySettingsExW` fails, keeps entries of at least
    /// 640x480 with 32+ bpp, clamps refresh to `1..=1000` and removes duplicates.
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
            // SAFETY: `wide` is a live NUL-terminated UTF-16 buffer and `dm` is a valid
            // writable `DEVMODEW` with `dmSize` set.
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
    ///
    /// Only modes with at least 32 bpp and the exact target width and height are considered. An
    /// exact refresh-rate match returns immediately; otherwise the mode with the smallest
    /// absolute difference is returned, or `None` when no size matches.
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
            // SAFETY: `wide` is a live NUL-terminated UTF-16 buffer and `dm` is a valid
            // writable `DEVMODEW` with `dmSize` set.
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

    /// Probes whether `device_name` accepts `dm` using `ChangeDisplaySettingsExW` with `CDS_TEST`.
    ///
    /// Does not modify the current display mode. Returns `true` only for
    /// `DISP_CHANGE_SUCCESSFUL`.
    pub fn test_devmode(device_name: &str, dm: &DEVMODEW) -> bool {
        let wide: Vec<u16> = device_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` is a live NUL-terminated UTF-16 buffer and `dm` is a valid `DEVMODEW`
        // with `dmSize` set; `CDS_TEST` only validates the mode without changing display state.
        let status = unsafe {
            ChangeDisplaySettingsExW(PCWSTR(wide.as_ptr()), Some(dm), None, CDS_TEST, None)
        };
        status == DISP_CHANGE_SUCCESSFUL
    }

    /// Applies `dm` to `device_name` with `ChangeDisplaySettingsExW` and `CDS_FULLSCREEN`.
    ///
    /// Returns `true` only for `DISP_CHANGE_SUCCESSFUL`; the caller is responsible for restoring
    /// the previous mode later.
    pub fn apply_devmode(device_name: &str, dm: &DEVMODEW) -> bool {
        let wide: Vec<u16> = device_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` is a live NUL-terminated UTF-16 buffer and `dm` is a valid `DEVMODEW`
        // with `dmSize` set; the call applies the mode to the named display.
        let status = unsafe {
            ChangeDisplaySettingsExW(PCWSTR(wide.as_ptr()), Some(dm), None, CDS_FULLSCREEN, None)
        };
        status == DISP_CHANGE_SUCCESSFUL
    }

    /// Negotiates and applies `(target_w, target_h, target_hz)` on `device_name`.
    /// Returns `Some((applied_w, applied_h, applied_hz))` on success, or `None` if rejected by EDID.
    ///
    /// Returns the requested triple immediately when the display already runs that mode. First
    /// tries the closest EDID-advertised mode for the target size, then a custom `DEVMODEW`
    /// derived from the current mode with the requested size/refresh and 32 bpp. Each candidate
    /// is probed with `CDS_TEST` before being applied.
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

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::Value;

    use super::*;

    fn physical_display(display_id: u32) -> DisplayDescriptor {
        DisplayDescriptor {
            display_id,
            name: format!("\\\\.\\DISPLAY{display_id}"),
            gpu_adapter_name: "dry-run physical adapter".into(),
            is_primary: display_id == 0,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x: 0,
            desktop_y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        }
    }

    fn preexisting_virtual_display(display_id: u32, sandbox: bool) -> DisplayDescriptor {
        DisplayDescriptor {
            display_id,
            name: format!("\\\\.\\PRISMA_EXTERNAL_{display_id}"),
            gpu_adapter_name: "PrismaDesk Indirect Display Driver (IDD)".into(),
            is_primary: false,
            is_virtual_idd: true,
            is_seamless_sandbox: sandbox,
            desktop_x: if sandbox {
                SEAMLESS_SANDBOX_BASE_X
            } else {
                1920
            },
            desktop_y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        }
    }

    fn topology(displays: Vec<DisplayDescriptor>) -> DisplayTopology {
        DisplayTopology {
            displays,
            privacy_blank_screen: false,
        }
    }

    fn create_command() -> VirtualDisplayCommand {
        VirtualDisplayCommand::CreateMonitor {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr: false,
            for_seamless_sandbox: false,
        }
    }

    fn command_ids(log: &Arc<Mutex<Vec<Value>>>, op: &str) -> Vec<u32> {
        log.lock()
            .expect("command log lock")
            .iter()
            .filter(|payload| payload.get("op").and_then(Value::as_str) == Some(op))
            .filter_map(|payload| {
                payload
                    .get("display_id")
                    .and_then(Value::as_u64)
                    .map(|id| id as u32)
            })
            .collect()
    }

    fn topology_display_ids(controller: &VirtualDisplayController) -> Vec<u32> {
        controller
            .topology()
            .displays
            .iter()
            .map(|display| display.display_id)
            .collect()
    }

    #[test]
    fn shutdown_unloads_only_session_created_virtual_displays_and_is_idempotent() {
        let initial = topology(vec![
            physical_display(0),
            preexisting_virtual_display(5, false),
        ]);
        let mut controller = VirtualDisplayController::new(initial).with_dry_run(true);
        let log = Arc::new(Mutex::new(Vec::new()));
        controller.command_log = Some(log.clone());

        let created = controller.apply_command(create_command()).unwrap();
        assert_eq!(
            controller
                .session_mounted_virtual_ids
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            vec![100]
        );
        assert_eq!(
            created
                .displays
                .iter()
                .map(|d| d.display_id)
                .collect::<Vec<_>>(),
            vec![0, 5, 100]
        );

        let sandbox = controller
            .ensure_seamless_sandbox(1920, 1080, 120, 100)
            .unwrap();
        assert_eq!(sandbox.display_id, 101);

        controller.apply_command(create_command()).unwrap();
        assert_eq!(controller.session_mounted_virtual_ids.len(), 3);

        // Explicit removal of a session-created monitor is confirmed in dry-run, so teardown must
        // not send a duplicate remove request for it.
        controller
            .apply_command(VirtualDisplayCommand::RemoveMonitor { display_id: 102 })
            .unwrap();
        assert_eq!(
            controller
                .session_mounted_virtual_ids
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            vec![100, 101]
        );

        // Resize the physical display so the restore guard holds a snapshot; shutdown must leave
        // the guard intact for its own Drop-based restore path.
        controller
            .apply_command(VirtualDisplayCommand::ResizeMonitor {
                display_id: 0,
                width: 1280,
                height: 720,
                refresh_hz: 60,
                dpi_scale_percent: 100,
            })
            .unwrap();
        assert_eq!(controller.mode_restore_guard.saved_device_count(), 1);
        assert!(controller.mode_restore_guard.restore_on_drop());

        controller.idd_identities.insert(
            100,
            IddControlResponse {
                display_id: 100,
                ..Default::default()
            },
        );
        controller.idd_identities.insert(
            5,
            IddControlResponse {
                display_id: 5,
                ..Default::default()
            },
        );

        controller.shutdown();

        // Physical 0 and pre-existing virtual 5 survive; session-created 100/101 are gone.
        assert_eq!(topology_display_ids(&controller), vec![0, 5]);
        assert!(controller.session_mounted_virtual_ids.is_empty());
        assert!(!controller.idd_identities.contains_key(&100));
        assert!(controller.idd_identities.contains_key(&5));
        assert_eq!(controller.mode_restore_guard.saved_device_count(), 1);
        assert!(controller.mode_restore_guard.restore_on_drop());
        assert_eq!(command_ids(&log, "remove"), vec![102, 101, 100]);
        assert!(!command_ids(&log, "remove").contains(&5));
        assert!(!command_ids(&log, "remove").contains(&0));

        let logged_before_second_shutdown = log.lock().unwrap().len();
        controller.shutdown();
        assert_eq!(log.lock().unwrap().len(), logged_before_second_shutdown);
        assert_eq!(topology_display_ids(&controller), vec![0, 5]);
    }

    #[test]
    fn drop_unloads_session_created_monitors_and_spares_preexisting_virtual_and_sandbox_displays() {
        let log = Arc::new(Mutex::new(Vec::new()));
        {
            let initial = topology(vec![
                physical_display(0),
                preexisting_virtual_display(5, false),
            ]);
            let mut controller = VirtualDisplayController::new(initial).with_dry_run(true);
            controller.command_log = Some(log.clone());
            controller.apply_command(create_command()).unwrap();
            let sandbox = controller
                .ensure_seamless_sandbox(1920, 1080, 120, 100)
                .unwrap();
            assert_eq!(sandbox.display_id, 101);
            assert_eq!(
                controller
                    .session_mounted_virtual_ids
                    .iter()
                    .copied()
                    .collect::<Vec<_>>(),
                vec![100, 101]
            );
        }
        assert_eq!(command_ids(&log, "remove"), vec![101, 100]);
        assert!(!command_ids(&log, "remove").contains(&5));
        assert!(!command_ids(&log, "remove").contains(&0));

        // A pre-existing sandbox display is reused without being tracked or unloaded on drop.
        let reuse_log = Arc::new(Mutex::new(Vec::new()));
        {
            let initial = topology(vec![
                physical_display(0),
                preexisting_virtual_display(5, false),
                preexisting_virtual_display(6, true),
            ]);
            let mut controller = VirtualDisplayController::new(initial).with_dry_run(true);
            controller.command_log = Some(reuse_log.clone());
            let reused = controller
                .ensure_seamless_sandbox(2560, 1440, 120, 150)
                .unwrap();
            assert_eq!(reused.display_id, 6);
            assert!(controller.session_mounted_virtual_ids.is_empty());
        }
        assert!(command_ids(&reuse_log, "create").is_empty());
        assert!(command_ids(&reuse_log, "remove").is_empty());
    }

    #[test]
    fn legacy_match_client_displays_tracks_only_newly_created_virtual_monitors() {
        let log = Arc::new(Mutex::new(Vec::new()));
        {
            let initial = topology(vec![
                physical_display(0),
                preexisting_virtual_display(5, false),
            ]);
            let mut controller = VirtualDisplayController::new(initial).with_dry_run(true);
            controller.command_log = Some(log.clone());
            let specs: Vec<_> = (0..3)
                .map(|idx| prismadesk_proto::ClientDisplaySpec {
                    display_index: idx,
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                    dpi_scale_percent: 100,
                })
                .collect();
            controller
                .apply_command(VirtualDisplayCommand::MatchClientDisplays {
                    specs,
                    restore_on_disconnect: true,
                })
                .unwrap();
            assert_eq!(
                controller
                    .session_mounted_virtual_ids
                    .iter()
                    .copied()
                    .collect::<Vec<_>>(),
                vec![100]
            );
            assert_eq!(topology_display_ids(&controller), vec![0, 5, 100]);
        }
        assert_eq!(command_ids(&log, "remove"), vec![100]);
        assert!(command_ids(&log, "resize").contains(&5));
    }

    #[test]
    fn unconfirmed_create_is_tracked_for_teardown_and_retry_uses_a_new_id() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let initial = topology(vec![physical_display(0)]);
        let mut controller = VirtualDisplayController::new(initial).with_dry_run(true);
        controller.command_log = Some(log.clone());
        controller.fail_next_idd_command = true;

        let err = controller
            .apply_command(create_command())
            .expect_err("unconfirmed create must fail");
        assert!(matches!(err, VirtualDisplayError::DriverIo(_)));
        // The driver may have created monitor 100 despite the missing reply: it is not advertised
        // in the topology, but teardown must still try to remove it and retry must use a fresh id.
        assert_eq!(topology_display_ids(&controller), vec![0]);
        assert_eq!(
            controller
                .session_mounted_virtual_ids
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            vec![100]
        );
        assert_eq!(controller.next_virtual_id, 101);

        controller.shutdown();
        assert_eq!(command_ids(&log, "remove"), vec![100]);
        assert!(controller.session_mounted_virtual_ids.is_empty());

        let created = controller
            .apply_command(create_command())
            .expect("retry succeeds on a new id");
        assert_eq!(created.displays.last().map(|d| d.display_id), Some(101));
    }

    #[test]
    fn legacy_shrink_preserves_preexisting_virtual_displays() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let initial = topology(vec![
            physical_display(0),
            preexisting_virtual_display(5, false),
        ]);
        let mut controller = VirtualDisplayController::new(initial).with_dry_run(true);
        controller.command_log = Some(log.clone());

        controller
            .apply_command(VirtualDisplayCommand::MatchClientDisplays {
                specs: vec![prismadesk_proto::ClientDisplaySpec {
                    display_index: 0,
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                    dpi_scale_percent: 100,
                }],
                restore_on_disconnect: true,
            })
            .unwrap();

        assert_eq!(topology_display_ids(&controller), vec![0, 5]);
        assert!(!command_ids(&log, "remove").contains(&5));
    }

    #[test]
    fn reconciled_shrink_preserves_preexisting_virtual_displays() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let initial = topology(vec![
            physical_display(0),
            preexisting_virtual_display(5, false),
        ]);
        let mut controller = VirtualDisplayController::new(initial).with_dry_run(true);
        controller.command_log = Some(log.clone());

        controller
            .apply_command(VirtualDisplayCommand::ReconcileClientDisplays {
                request_id: 77,
                displays: vec![prismadesk_proto::ClientMonitorSpec {
                    display_index: 0,
                    desktop_x: 0,
                    desktop_y: 0,
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                    dpi_scale_percent: 100,
                    is_primary: true,
                }],
                restore_on_disconnect: true,
            })
            .unwrap();

        assert_eq!(topology_display_ids(&controller), vec![0, 5]);
        assert!(!command_ids(&log, "remove").contains(&5));
    }

    #[test]
    fn revalidation_fails_only_the_virtual_entry_without_a_verified_output() {
        let initial = topology(vec![physical_display(0)]);
        let mut controller = VirtualDisplayController::new(initial).with_dry_run(true);
        let requested = vec![
            prismadesk_proto::ClientMonitorSpec {
                display_index: 0,
                desktop_x: 0,
                desktop_y: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                is_primary: true,
            },
            prismadesk_proto::ClientMonitorSpec {
                display_index: 1,
                desktop_x: 1920,
                desktop_y: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                is_primary: false,
            },
        ];
        controller
            .apply_command(VirtualDisplayCommand::ReconcileClientDisplays {
                request_id: 78,
                displays: requested,
                restore_on_disconnect: true,
            })
            .unwrap();

        // GDI uses ordinal ids and cannot prove that ordinal 100 is the requested IDD output.
        let mut gdi_alias = physical_display(100);
        gdi_alias.is_primary = false;
        gdi_alias.desktop_x = 1920;
        let actual = topology(vec![physical_display(0), gdi_alias]);
        controller.idd_identities.insert(
            100,
            IddControlResponse {
                display_id: 100,
                has_os_identity: true,
                ..Default::default()
            },
        );
        controller.revalidate_pending_display_mapping(&actual);
        let report = controller.take_display_mapping_report().unwrap();

        assert_eq!(report.entries[0].status, DisplayMappingStatus::Exact);
        assert_eq!(report.entries[1].status, DisplayMappingStatus::Failed);
        assert!(report.entries[1].applied.is_none());
        controller.commit_display_topology(actual);
        assert!(controller.idd_os_identity(100).is_none());
    }

    #[test]
    fn legacy_match_waits_for_actual_create_and_drops_a_missing_provisional_output() {
        let initial = topology(vec![
            physical_display(0),
            preexisting_virtual_display(5, false),
        ]);
        let mut controller = VirtualDisplayController::new(initial).with_dry_run(true);
        let specs: Vec<_> = (0..3)
            .map(|display_index| prismadesk_proto::ClientDisplaySpec {
                display_index,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                dpi_scale_percent: 100,
            })
            .collect();
        controller
            .apply_command(VirtualDisplayCommand::MatchClientDisplays {
                specs,
                restore_on_disconnect: true,
            })
            .unwrap();
        assert_eq!(topology_display_ids(&controller), vec![0, 5, 100]);

        let delayed = topology(vec![
            physical_display(0),
            preexisting_virtual_display(5, false),
        ]);
        assert!(!controller.idd_output_ids_match_actual(&delayed));
        let arrived = topology(vec![
            physical_display(0),
            preexisting_virtual_display(5, false),
            preexisting_virtual_display(100, false),
        ]);
        assert!(controller.idd_output_ids_match_actual(&arrived));

        // A legacy write-only command has no per-screen report. Committing the last real snapshot
        // must still discard the missing provisional descriptor and preserve the pre-existing IDD.
        controller.commit_display_topology(delayed);
        assert_eq!(topology_display_ids(&controller), vec![0, 5]);
        assert!(controller.session_mounted_virtual_ids.contains(&100));
    }

    #[test]
    fn idd_removal_waits_until_the_actual_output_disappears() {
        let mut controller =
            VirtualDisplayController::new(topology(vec![physical_display(0)])).with_dry_run(true);
        controller.apply_command(create_command()).unwrap();
        controller
            .apply_command(VirtualDisplayCommand::RemoveMonitor { display_id: 100 })
            .unwrap();

        let stale = topology(vec![
            physical_display(0),
            preexisting_virtual_display(100, false),
        ]);
        assert!(!controller.idd_output_ids_match_actual(&stale));
        assert!(controller.idd_output_ids_match_actual(&topology(vec![physical_display(0)])));
    }

    #[test]
    fn capture_binding_failure_fails_only_the_uncapturable_mapping_entry() {
        let initial = topology(vec![
            physical_display(0),
            preexisting_virtual_display(100, false),
        ]);
        let mut controller = VirtualDisplayController::new(initial).with_dry_run(true);
        let requested = vec![
            prismadesk_proto::ClientMonitorSpec {
                display_index: 0,
                desktop_x: 0,
                desktop_y: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                is_primary: true,
            },
            prismadesk_proto::ClientMonitorSpec {
                display_index: 1,
                desktop_x: 1920,
                desktop_y: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                is_primary: false,
            },
        ];
        controller
            .apply_command(VirtualDisplayCommand::ReconcileClientDisplays {
                request_id: 80,
                displays: requested,
                restore_on_disconnect: true,
            })
            .unwrap();
        let actual = controller.topology().clone();
        let mut checked = Vec::new();
        controller.revalidate_pending_display_mapping_with_capture(&actual, |display_id| {
            checked.push(display_id);
            if display_id == 100 {
                Err("simulated DuplicateOutput failure".to_string())
            } else {
                Ok(())
            }
        });
        let report = controller.take_display_mapping_report().unwrap();

        assert_eq!(checked, vec![0, 100]);
        assert_eq!(report.entries[0].status, DisplayMappingStatus::Exact);
        assert_eq!(
            report.entries[0].applied.as_ref().map(|d| d.display_id),
            Some(0)
        );
        assert_eq!(report.entries[1].status, DisplayMappingStatus::Failed);
        assert!(report.entries[1].applied.is_none());
        assert!(
            report.entries[1]
                .detail
                .contains("simulated DuplicateOutput failure")
        );
    }

    #[test]
    fn partial_identity_snapshot_keeps_healthy_entry_and_fails_unresolved_output() {
        let initial = topology(vec![
            physical_display(0),
            preexisting_virtual_display(100, false),
        ]);
        let mut controller = VirtualDisplayController::new(initial).with_dry_run(true);
        let requested = vec![
            prismadesk_proto::ClientMonitorSpec {
                display_index: 0,
                desktop_x: 0,
                desktop_y: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                is_primary: true,
            },
            prismadesk_proto::ClientMonitorSpec {
                display_index: 1,
                desktop_x: 1920,
                desktop_y: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                is_primary: false,
            },
        ];
        controller
            .apply_command(VirtualDisplayCommand::ReconcileClientDisplays {
                request_id: 81,
                displays: requested,
                restore_on_disconnect: true,
            })
            .unwrap();

        // Enumeration skipped the IDD output whose identity could not be resolved, leaving only
        // the healthy physical output in the real snapshot.
        let healthy = controller
            .topology()
            .displays
            .iter()
            .find(|display| display.display_id == 0)
            .cloned()
            .expect("physical display 0");
        let actual = topology(vec![healthy]);
        let mut checked = Vec::new();
        controller.revalidate_pending_display_mapping_with_capture(&actual, |display_id| {
            checked.push(display_id);
            if display_id == 0 {
                Ok(())
            } else {
                Err("unexpected capture bind for unresolved output".to_string())
            }
        });
        let report = controller.take_display_mapping_report().unwrap();

        assert_eq!(checked, vec![0]);
        assert_eq!(report.entries[0].status, DisplayMappingStatus::Exact);
        assert_eq!(
            report.entries[0].applied.as_ref().map(|d| d.display_id),
            Some(0)
        );
        assert_eq!(report.entries[1].status, DisplayMappingStatus::Failed);
        assert!(report.entries[1].applied.is_none());
        assert!(
            report.entries[1]
                .detail
                .contains("absent after OS topology re-enumeration")
        );
    }

    #[test]
    fn idd_command_request_ids_are_nonzero_unique_and_skip_zero_on_wrap() {
        let mut controller = VirtualDisplayController::new(topology(Vec::new())).with_dry_run(true);
        assert_eq!(controller.allocate_idd_command_request_id(), 1);
        assert_eq!(controller.allocate_idd_command_request_id(), 2);

        controller.next_idd_command_request_id = u64::MAX;
        assert_eq!(controller.allocate_idd_command_request_id(), u64::MAX);
        assert_eq!(controller.allocate_idd_command_request_id(), 1);
    }

    #[test]
    fn applied_response_without_os_identity_clears_stale_identity() {
        let mut controller = VirtualDisplayController::new(topology(Vec::new())).with_dry_run(true);
        controller.idd_identities.insert(
            100,
            IddControlResponse {
                display_id: 100,
                has_os_identity: true,
                ..Default::default()
            },
        );

        assert!(controller.record_idd_command_outcome(
            "resize",
            100,
            IddCommandOutcome::Applied(IddControlResponse {
                request_id: 2,
                op: "resize".into(),
                display_id: 100,
                ok: true,
                has_os_identity: false,
                ..Default::default()
            }),
        ));
        assert!(controller.idd_os_identity(100).is_none());
    }

    #[test]
    fn legacy_write_only_outcome_clears_driver_confirmation() {
        let mut controller = VirtualDisplayController::new(topology(Vec::new())).with_dry_run(true);
        let response = IddControlResponse {
            request_id: 1,
            op: "create".into(),
            display_id: 100,
            ok: true,
            has_os_identity: true,
            os_target_id: 7,
            ..Default::default()
        };
        assert!(controller.record_idd_command_outcome(
            "create",
            100,
            IddCommandOutcome::Applied(response),
        ));
        assert!(controller.idd_os_identity(100).is_some());

        assert!(controller.record_idd_command_outcome(
            "create",
            100,
            IddCommandOutcome::AcceptedUnverified,
        ));
        assert!(controller.idd_os_identity(100).is_none());
        assert!(controller.idd_os_identity_snapshot().is_empty());
    }

    #[test]
    fn delayed_os_arrival_is_pending_until_the_same_virtual_output_is_enumerated() {
        let mut controller =
            VirtualDisplayController::new(topology(vec![physical_display(0)])).with_dry_run(true);
        let requested = vec![
            prismadesk_proto::ClientMonitorSpec {
                display_index: 0,
                desktop_x: 0,
                desktop_y: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                is_primary: true,
            },
            prismadesk_proto::ClientMonitorSpec {
                display_index: 1,
                desktop_x: 1920,
                desktop_y: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                is_primary: false,
            },
        ];
        controller
            .apply_command(VirtualDisplayCommand::ReconcileClientDisplays {
                request_id: 79,
                displays: requested,
                restore_on_disconnect: true,
            })
            .unwrap();

        let delayed = topology(vec![physical_display(0)]);
        assert!(!controller.pending_display_mapping_outputs_present(&delayed));
        let arrived = controller.topology().clone();
        assert!(controller.pending_display_mapping_outputs_present(&arrived));

        controller.revalidate_pending_display_mapping(&arrived);
        let report = controller.take_display_mapping_report().unwrap();
        assert!(
            report
                .entries
                .iter()
                .all(|entry| entry.status == DisplayMappingStatus::Exact)
        );
    }

    #[test]
    fn privacy_timeout_is_unverified_until_a_fresh_worker_observation() {
        use prismadesk_proto::decode_privacy_curtain_coverage;

        let initial = topology(vec![physical_display(0), physical_display(1)]);
        let mut controller = VirtualDisplayController::new(initial).with_dry_run(true);
        let now = Instant::now();
        assert!(controller.poll_privacy_report(now).is_none());
        controller.apply_privacy(PrivacyModeConfig {
            blank_physical_monitors: true,
            block_physical_input: true,
            mute_local_speakers: false,
        });
        // Simulate a timeout followed by completion before the session collects its reply.
        controller.privacy_reply = Some(PrivacyModeAppliedStatus {
            evidence: PrivacyEvidence::Unconfirmed,
            ..controller.privacy_status()
        });
        let timeout = controller.poll_privacy_report(now).unwrap();
        assert_eq!(timeout, (false, 0, false, false));
        assert!(!decode_privacy_curtain_coverage(timeout.1).verified);
        assert!(!controller.topology().privacy_blank_screen);
        let late = controller
            .poll_privacy_report(now + Duration::from_millis(200))
            .unwrap();
        assert!(late.0 && late.2 && decode_privacy_curtain_coverage(late.1).verified);
        assert!(controller.topology().privacy_blank_screen);
        let failed = controller.privacy_components(PrivacyModeAppliedStatus {
            evidence: PrivacyEvidence::Failed,
            ..PrivacyModeAppliedStatus::default()
        });
        assert!(!failed.0 && decode_privacy_curtain_coverage(failed.1).verified);
        assert!(!controller.topology().privacy_blank_screen);
        let hook_failure = controller.privacy_components(PrivacyModeAppliedStatus {
            curtain_monitors: 2,
            ..PrivacyModeAppliedStatus::default()
        });
        assert!(!hook_failure.0 && !hook_failure.2);
        assert!(controller.topology().privacy_blank_screen);
    }

    #[test]
    fn privacy_mode_dry_run_reports_every_physical_monitor() {
        let initial = topology(vec![physical_display(0), physical_display(1)]);
        let mut controller = VirtualDisplayController::new(initial).with_dry_run(true);

        let updated = controller
            .apply_command(VirtualDisplayCommand::SetPrivacyMode {
                blank_physical_monitors: true,
                block_physical_input: true,
                mute_local_speakers: false,
            })
            .expect("dry-run privacy mode applies");
        let status = controller.privacy_status();

        assert_eq!(status.curtain_monitors, 2);
        assert!(status.active);
        assert!(updated.privacy_blank_screen);
    }

    #[test]
    fn privacy_mode_with_virtual_outputs_fails_closed_when_curtain_identity_is_ambiguous() {
        let initial = topology(vec![
            physical_display(0),
            preexisting_virtual_display(5, false),
        ]);
        let mut controller = VirtualDisplayController::new(initial).with_dry_run(true);
        controller
            .apply_command(VirtualDisplayCommand::SetPrivacyMode {
                blank_physical_monitors: true,
                block_physical_input: true,
                mute_local_speakers: false,
            })
            .expect("dry-run privacy mode applies");

        let status = controller.normalized_privacy_status(PrivacyModeAppliedStatus {
            evidence: PrivacyEvidence::Observed,
            active: true,
            curtain_monitors: 1,
            physical_input_blocked: true,
            local_speakers_muted: false,
        });
        assert!(!status.active);
        assert!(!controller.topology().privacy_blank_screen);
    }
}
