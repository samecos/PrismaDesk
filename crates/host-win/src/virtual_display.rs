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
//! `VirtualDisplayController` establishes session ownership only for IDD virtual monitors whose
//! `create_owned` command received a matching driver confirmation (`Applied`). Owned create,
//! resize and remove commands carry one opaque per-controller lease that the driver checks before
//! mutation. Ownership advances from `Confirmed` to `Appeared` when the output is observed in a
//! committed OS topology and to `Capturable` when a capture bind succeeds. Commands that were never sent, were accepted by a
//! legacy write-only pipe, or were written without a validated confirmation never create session
//! ownership. Removal must be confirmed by the driver or the actual output must disappear from a
//! committed OS topology before ownership is released; unconfirmed removals stay tracked as
//! `RemovalPending` for teardown retry. `Drop` (or an explicit
//! [`VirtualDisplayController::shutdown`]) only unloads displays owned by this controller; virtual
//! displays that were already present in the initial topology are never tracked or removed.
//! Unconfirmed writes on newly allocated IDs are tracked separately for one exact-ID best-effort
//! `remove_owned`; the driver accepts that compensation only for the same lease and display
//! generation, and these writes never become owned or advertised. The controller's
//! `DisplayModeRestoreGuard` field is still dropped normally after `Drop::drop`, restoring physical display modes.
//!
//! Platform support: all Win32/GDI and IDD pipe side effects are Windows-only; on non-Windows
//! targets the controller is permanently in dry-run mode and only updates its in-memory
//! topology.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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

/// Default Windows named pipe path exposed by the PrismaDesk IDD control server.
pub const DEFAULT_IDD_PIPE_PATH: &str = r"\\.\pipe\PrismaDeskIddControl";

/// One persisted IDD lease written before sending `create_owned` so a subsequent process can
/// reclaim virtual monitors left behind by a crash or abrupt exit.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PersistedIddLease {
    /// Logical display ID passed to `create_owned`.
    pub display_id: u32,
    /// Driver-verifiable owner token bound to the monitor slot.
    pub owner_token: String,
    /// Process ID that created the lease.
    pub pid: u32,
}

/// Serializes read-modify-write updates to the persisted IDD lease ledger.
static IDD_LEASE_FILE_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// Resolves the persisted IDD lease ledger path, preferring `%LOCALAPPDATA%` and falling back
/// to `%ProgramData%` (or the temp directory if neither is present).
#[cfg(any(windows, test))]
fn default_idd_lease_path() -> std::path::PathBuf {
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        return std::path::PathBuf::from(local)
            .join("PrismaDesk")
            .join("idd_leases.json");
    }
    if let Some(program_data) = std::env::var_os("ProgramData") {
        return std::path::PathBuf::from(program_data)
            .join("PrismaDesk")
            .join("idd_leases.json");
    }
    std::env::temp_dir()
        .join("PrismaDesk")
        .join("idd_leases.json")
}

/// Reads persisted leases from `path`, returning an empty list on missing or malformed files.
fn load_persisted_leases_at(path: &std::path::Path) -> Vec<PersistedIddLease> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<PersistedIddLease>>(&raw).unwrap_or_default()
}

/// Atomically writes `leases` to `path`, removing the file once the ledger becomes empty.
fn save_persisted_leases_at(path: &std::path::Path, leases: &[PersistedIddLease]) {
    if leases.is_empty() {
        let _ = std::fs::remove_file(path);
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(serialized) = serde_json::to_vec(leases) else {
        return;
    };
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    if std::fs::write(&tmp, &serialized).is_ok() {
        if std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::write(path, &serialized);
            let _ = std::fs::remove_file(&tmp);
        }
    } else {
        let _ = std::fs::write(path, &serialized);
    }
}

/// Appends or refreshes a `(display_id, owner_token)` lease entry in the process ledger.
#[cfg(windows)]
fn record_persisted_idd_lease(display_id: u32, owner_token: &str) {
    let path = default_idd_lease_path();
    let _guard = IDD_LEASE_FILE_LOCK.lock();
    let mut leases = load_persisted_leases_at(&path);
    leases.retain(|entry| !(entry.display_id == display_id && entry.owner_token == owner_token));
    leases.push(PersistedIddLease {
        display_id,
        owner_token: owner_token.to_string(),
        pid: std::process::id(),
    });
    save_persisted_leases_at(&path, &leases);
}

/// Removes one `(display_id, owner_token)` entry from the process ledger when released or rejected
/// prior to driver execution.
#[cfg(windows)]
fn remove_persisted_idd_lease(display_id: u32, owner_token: &str) {
    let path = default_idd_lease_path();
    let _guard = IDD_LEASE_FILE_LOCK.lock();
    let mut leases = load_persisted_leases_at(&path);
    let before = leases.len();
    leases.retain(|entry| !(entry.display_id == display_id && entry.owner_token == owner_token));
    if leases.len() != before {
        save_persisted_leases_at(&path, &leases);
    }
}

/// Returns `true` when `outcome` proves a live session's lease no longer backs a monitor slot.
#[cfg(any(windows, test))]
fn is_idd_lease_released_outcome(outcome: &IddCommandOutcome) -> bool {
    matches!(outcome, IddCommandOutcome::Applied(_))
        || matches!(outcome, IddCommandOutcome::Rejected(err) if err == "display_not_found")
}

/// Returns `true` when a swept historical lease can be retired from the ledger (either removed,
/// already absent, or superseded by another owner token).
fn is_idd_lease_dead_on_sweep(outcome: &IddCommandOutcome) -> bool {
    matches!(outcome, IddCommandOutcome::Applied(_))
        || matches!(
            outcome,
            IddCommandOutcome::Rejected(err)
                if err == "display_not_found" || err == "ownership_mismatch"
        )
}

/// Sweeps stale persisted IDD leases at `path` by sending `remove_owned` through `send`.
///
/// Entries belonging to `current_pid` are skipped unless `include_current_pid` is true.
/// Returns the number of virtual monitors confirmed departed (`Applied`), so callers can wait
/// briefly for Windows topology removal only when at least one display was actually removed.
/// Transport failures keep the entry in the ledger for a future retry, while `Applied`,
/// `display_not_found` and `ownership_mismatch` prune the dead lease without clobbering entries
/// concurrently added by another thread.
pub fn sweep_persisted_idd_leases_with<F>(
    path: &std::path::Path,
    include_current_pid: bool,
    current_pid: u32,
    mut send: F,
) -> usize
where
    F: FnMut(u64, &serde_json::Value) -> IddCommandOutcome,
{
    let candidates: Vec<PersistedIddLease> = {
        let _guard = IDD_LEASE_FILE_LOCK.lock();
        load_persisted_leases_at(path)
            .into_iter()
            .filter(|entry| include_current_pid || entry.pid != current_pid)
            .collect()
    };
    if candidates.is_empty() {
        return 0;
    }

    let mut removed_from_driver = 0usize;
    let mut dead_entries = Vec::<PersistedIddLease>::new();
    for (idx, entry) in candidates.into_iter().enumerate() {
        let payload = serde_json::json!({
            "op": "remove_owned",
            "owner_token": entry.owner_token,
            "display_id": entry.display_id,
        });
        let request_id = 900_000_000u64.saturating_add(idx as u64 + 1);
        let outcome = send(request_id, &payload);
        if matches!(outcome, IddCommandOutcome::Applied(_)) {
            removed_from_driver += 1;
            dead_entries.push(entry);
        } else if is_idd_lease_dead_on_sweep(&outcome) {
            dead_entries.push(entry);
        } else {
            warn!(
                display_id = entry.display_id,
                pid = entry.pid,
                reason = outcome.unconfirmed_reason().unwrap_or("unconfirmed"),
                "failed to sweep stale persisted IDD lease; keeping entry for later retry"
            );
        }
    }

    if !dead_entries.is_empty() {
        let _guard = IDD_LEASE_FILE_LOCK.lock();
        let mut current = load_persisted_leases_at(path);
        let before = current.len();
        current.retain(|item| !dead_entries.contains(item));
        if current.len() != before {
            save_persisted_leases_at(path, &current);
        }
    }
    removed_from_driver
}

/// Attempts to reclaim stale IDD virtual displays recorded in the default lease ledger.
///
/// Always a no-op outside Windows and inside unit tests (`cfg!(test)`).
pub fn sweep_persisted_idd_leases(pipe_path: &str, include_current_pid: bool) -> usize {
    #[cfg(windows)]
    {
        if cfg!(test) {
            let _ = (pipe_path, include_current_pid);
            return 0;
        }
        sweep_persisted_idd_leases_with(
            &default_idd_lease_path(),
            include_current_pid,
            std::process::id(),
            |request_id, payload| send_command(pipe_path, request_id, payload),
        )
    }
    #[cfg(not(windows))]
    {
        let _ = (pipe_path, include_current_pid);
        0
    }
}

/// Queries `capabilities` on the IDD control pipe and returns `active_monitors`.
///
/// Returns `None` outside Windows, inside unit tests, or when the pipe is unavailable.
pub fn query_idd_active_monitors(pipe_path: &str) -> Option<u32> {
    #[cfg(windows)]
    {
        if cfg!(test) {
            let _ = pipe_path;
            return None;
        }
        let payload = serde_json::json!({ "op": "capabilities" });
        match send_command(pipe_path, 910_000_001, &payload) {
            IddCommandOutcome::Applied(resp) => Some(resp.active_monitors),
            _ => None,
        }
    }
    #[cfg(not(windows))]
    {
        let _ = pipe_path;
        None
    }
}

/// Sends `reclaim_orphans` to the IDD control pipe when supported by the installed driver.
///
/// Always returns `false` outside Windows, inside unit tests, or on older drivers.
pub fn reclaim_orphans_via_idd_pipe(pipe_path: &str) -> bool {
    #[cfg(windows)]
    {
        if cfg!(test) {
            let _ = pipe_path;
            return false;
        }
        let payload = serde_json::json!({ "op": "reclaim_orphans" });
        matches!(
            send_command(pipe_path, 910_000_002, &payload),
            IddCommandOutcome::Applied(_)
        )
    }
    #[cfg(not(windows))]
    {
        let _ = pipe_path;
        false
    }
}

/// Polls `capabilities` until the IDD control pipe responds or `timeout` elapses.
pub fn wait_for_idd_pipe_ready(pipe_path: &str, timeout: Duration) -> Option<u32> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(active) = query_idd_active_monitors(pipe_path) {
            return Some(active);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Determines whether `active_idd` virtual displays indicate stale orphan monitors rather than a
/// single auto-created headless bootstrap monitor.
pub fn should_reset_idd_for_active_monitors(active_idd: u32, attached_total: usize) -> bool {
    active_idd > 0 && (attached_total > active_idd as usize || active_idd > 1)
}

/// Purges stale IDD virtual displays **before** opening DXGI/D3D11 handles:
/// 1. Sweeps persisted leases (`remove_owned`).
/// 2. Sends `reclaim_orphans` for newer IDD drivers.
/// 3. Queries `capabilities` and, if non-headless orphan virtual monitors remain, restarts
///    `Root\PrismaDeskIddDriver` (when permitted without UAC) and waits for the pipe to return.
pub fn purge_orphan_idd_displays(pipe_path: &str, include_current_pid: bool) -> bool {
    #[cfg(windows)]
    {
        if cfg!(test) {
            let _ = (pipe_path, include_current_pid);
            return false;
        }
        let swept = sweep_persisted_idd_leases(pipe_path, include_current_pid);
        let reclaimed = reclaim_orphans_via_idd_pipe(pipe_path);
        if swept > 0 || reclaimed {
            std::thread::sleep(Duration::from_millis(120));
        }
        let Some(active_idd) = query_idd_active_monitors(pipe_path) else {
            return swept > 0 || reclaimed;
        };
        if active_idd == 0 {
            return swept > 0 || reclaimed;
        }
        let attached_total = win32_modes::enumerate_attached_display_devices().len();
        if !should_reset_idd_for_active_monitors(active_idd, attached_total) {
            return swept > 0 || reclaimed;
        }
        if crate::console_handoff::can_request_idd_driver_reset_without_elevation() {
            match crate::console_handoff::request_idd_driver_reset() {
                Ok(true) => {
                    info!(
                        active_idd,
                        attached_total,
                        "restarted PrismaDesk IDD driver to purge orphan virtual displays before capture init"
                    );
                    let _ = wait_for_idd_pipe_ready(pipe_path, Duration::from_secs(5));
                    std::thread::sleep(Duration::from_millis(150));
                    return true;
                }
                Ok(false) => {}
                Err(err) => {
                    warn!(
                        active_idd,
                        attached_total,
                        %err,
                        "failed to restart PrismaDesk IDD driver while purging orphan virtual displays"
                    );
                }
            }
        } else {
            warn!(
                active_idd,
                attached_total,
                "detected orphan PrismaDesk IDD virtual displays; upgrade PrismaDeskConsoleHandoff to v3 or click 清理残留虚拟显示器 in 本机访问"
            );
        }
        swept > 0 || reclaimed
    }
    #[cfg(not(windows))]
    {
        let _ = (pipe_path, include_current_pid);
        false
    }
}

/// Process-local sequence combined with the process ID and current time for lease uniqueness.
static IDD_OWNER_SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// Generates an opaque lease token, not a credential, for driver-verifiable session ownership.
fn allocate_idd_owner_token() -> String {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = IDD_OWNER_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!("{:x}-{timestamp:x}-{sequence:x}", std::process::id())
}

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
    /// A virtual-only mutation targeted a virtual display this controller did not create.
    #[error(
        "display {0} is a pre-existing virtual IDD display not created by this session and cannot be modified or removed"
    )]
    NotOwnedVirtualDisplay(u32),
    /// The IDD control pipe was unavailable or did not confirm the command.
    #[error("IDD driver transport error: {0}")]
    DriverIo(String),
    /// A physical mode change was refused because the host could not positively prove the
    /// output is a physical display, or because the original mode snapshot could not be saved.
    #[error("physical display identity verification failed: {0}")]
    PhysicalIdentityUnverified(String),
    /// An IDD resize command was not confirmed by the driver.
    ///
    /// The controller leaves its topology and ownership unchanged and records an
    /// unconfirmed-resize marker, so an unconfirmed command never hides or removes an output
    /// that may still be live. `apply_command` still clears its routine pending validation
    /// state at entry.
    #[error("IDD resize was not confirmed (phase {phase:?}): {reason}")]
    UnconfirmedResize {
        /// Confirmation phase reached by the control-pipe command.
        phase: IddCommandPhase,
        /// Driver-supplied or synthesized reason the command was not confirmed.
        reason: String,
    },
}

/// Snapshot of one physical display's pre-session mode and the positive physical identity proof
/// captured when the snapshot was taken.
#[cfg(windows)]
struct SavedPhysicalDisplayMode {
    /// Original `DEVMODEW` to restore.
    devmode: windows::Win32::Graphics::Gdi::DEVMODEW,
    /// Monitor device interface path and ContainerId verified at snapshot time. `None` only for
    /// dry-run fallback snapshots, which never reach `apply_devmode`.
    physical_identity: Option<crate::capture_dxgi_wgc::windows_dxgi::GdiPhysicalDisplayProof>,
    /// Original relative Windows DPI step captured via `DISPLAYCONFIG_DEVICE_INFO_GET_DPI_SCALE`
    /// (`-3`), restored after session teardown when the physical identity still matches.
    original_dpi_rel: Option<i32>,
}

/// Supported Windows per-monitor UI scaling percentages in exact CCD step order.
pub const WINDOWS_DPI_SCALE_TABLE: &[u16] =
    &[100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

/// Target desktop position and DPI scale derived for one reconciled OS display output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopPlacementPlan {
    /// Host display identifier.
    pub display_id: u32,
    /// Win32 GDI source device name (e.g. `\\.\DISPLAY1`).
    pub device_name: String,
    /// Whether this output is an indirect virtual display (IDD).
    pub is_virtual_idd: bool,
    /// Target virtual-desktop X coordinate in pixels.
    pub x: i32,
    /// Target virtual-desktop Y coordinate in pixels.
    pub y: i32,
    /// Actual OS output width in pixels.
    pub width: u32,
    /// Actual OS output height in pixels.
    pub height: u32,
    /// Actual OS output refresh rate in Hz (`current.refresh_hz`).
    pub refresh_hz: u16,
    /// Whether this output is the planned Windows OS primary monitor (anchored at `(0, 0)`).
    pub is_primary: bool,
    /// Quantized Windows DPI scaling percentage (member of [`WINDOWS_DPI_SCALE_TABLE`]).
    pub target_dpi_percent: u16,
}

/// Snaps `requested` percent to the nearest legal Windows scaling tier.
pub fn quantize_windows_dpi_percent(requested: u16) -> u16 {
    WINDOWS_DPI_SCALE_TABLE
        .iter()
        .copied()
        .min_by_key(|&tier| (i32::from(tier) - i32::from(requested)).abs())
        .unwrap_or(100)
}

/// Computes the relative CCD DPI step (`SET_DPI_SCALE = -4`) needed to reach `target_percent`.
///
/// Windows `GET_DPI_SCALE (-3)` reports `min_rel <= 0 <= max_rel` where `-min_rel` is the index of
/// the recommended scale in [`WINDOWS_DPI_SCALE_TABLE`] (index 0 is always 100%). Returns `None`
/// when the monitor already runs at the clamped target step or when `min_rel > 0`.
pub fn compute_dpi_relative_step(
    min_rel: i32,
    cur_rel: i32,
    max_rel: i32,
    target_percent: u16,
) -> Option<i32> {
    if min_rel > 0 || min_rel > max_rel {
        return None;
    }
    let snapped = quantize_windows_dpi_percent(target_percent);
    let target_idx = WINDOWS_DPI_SCALE_TABLE.iter().position(|&p| p == snapped)?;
    let rec_idx = (-min_rel) as i32;
    let desired_rel = (target_idx as i32 - rec_idx).clamp(min_rel, max_rel);
    (desired_rel != cur_rel).then_some(desired_rel)
}

/// Selects `(requested_anchor_idx, selected_anchor_idx)` for anchoring Windows `(0, 0)`.
///
/// Strictly honors the controller's requested primary display when present; only falls back to
/// the current OS primary monitor or index `0` when no requested monitor is marked primary.
fn select_windows_primary_anchor(
    plans: &[DesktopPlacementPlan],
    actual: &DisplayTopology,
) -> (usize, usize) {
    let anchor_idx = plans
        .iter()
        .position(|p| p.is_primary)
        .or_else(|| {
            actual
                .displays
                .iter()
                .find(|d| d.is_primary)
                .and_then(|prim| plans.iter().position(|p| p.display_id == prim.display_id))
        })
        .unwrap_or(0);
    (anchor_idx, anchor_idx)
}

#[inline]
fn rects_overlap_i64(a: (i32, i32, u32, u32), b: (i32, i32, u32, u32)) -> bool {
    let ax1 = i64::from(a.0);
    let ay1 = i64::from(a.1);
    let ax2 = ax1 + i64::from(a.2.max(1));
    let ay2 = ay1 + i64::from(a.3.max(1));
    let bx1 = i64::from(b.0);
    let by1 = i64::from(b.1);
    let bx2 = bx1 + i64::from(b.2.max(1));
    let by2 = by1 + i64::from(b.3.max(1));
    ax1 < bx2 && bx1 < ax2 && ay1 < by2 && by1 < ay2
}

/// Returns `true` when two non-overlapping rectangles share a positive-length horizontal or
/// vertical edge (corner-only contact returns `false`, matching Windows `SetDisplayConfig`).
#[inline]
fn rects_share_edge_i64(a: (i32, i32, u32, u32), b: (i32, i32, u32, u32)) -> bool {
    let ax1 = i64::from(a.0);
    let ay1 = i64::from(a.1);
    let ax2 = ax1 + i64::from(a.2.max(1));
    let ay2 = ay1 + i64::from(a.3.max(1));
    let bx1 = i64::from(b.0);
    let by1 = i64::from(b.1);
    let bx2 = bx1 + i64::from(b.2.max(1));
    let by2 = by1 + i64::from(b.3.max(1));
    let touch_x = ax2 == bx1 || bx2 == ax1;
    let touch_y = ay2 == by1 || by2 == ay1;
    let overlap_x = ax1.max(bx1) < ax2.min(bx2);
    let overlap_y = ay1.max(by1) < ay2.min(by2);
    (touch_x && overlap_y) || (touch_y && overlap_x)
}

fn rects_edge_connected(rects: &[(i32, i32, u32, u32)]) -> bool {
    let n = rects.len();
    if n <= 1 {
        return true;
    }
    let mut visited = vec![false; n];
    let mut queue = std::collections::VecDeque::new();
    visited[0] = true;
    queue.push_back(0);
    let mut seen = 1usize;
    while let Some(u) = queue.pop_front() {
        for v in 0..n {
            if !visited[v] && rects_share_edge_i64(rects[u], rects[v]) {
                visited[v] = true;
                seen += 1;
                queue.push_back(v);
            }
        }
    }
    seen == n
}

/// Computes non-overlapping, edge-connected Win32 positions with `anchor_idx` pinned to `(0, 0)`.
///
/// Each element in `specs` is `(req_x, req_y, req_w, req_h, act_w, act_h)`. When every actual
/// output matches its requested size and the shifted rectangles are already disjoint and
/// edge-connected, the exact requested shifts are preserved. Otherwise outputs are snapped flush
/// along their requested adjacency graph (BFS from `anchor_idx`), isolated monitors attach flush
/// to the anchor along their dominant direction, and any remaining overlaps are pushed apart
/// while keeping `anchor_idx` fixed at `(0, 0)`.
fn compute_connected_windows_positions(
    anchor_idx: usize,
    specs: &[(i32, i32, u32, u32, u32, u32)],
) -> Vec<(i32, i32)> {
    const EDGE_TOLERANCE: i64 = 2;

    let n = specs.len();
    if n == 0 {
        return Vec::new();
    }
    let anchor = anchor_idx.min(n - 1);
    let (shift_x, shift_y) = (specs[anchor].0, specs[anchor].1);

    let shifted: Vec<(i32, i32, u32, u32)> = specs
        .iter()
        .map(|&(rx, ry, _, _, aw, ah)| {
            (
                rx.saturating_sub(shift_x),
                ry.saturating_sub(shift_y),
                aw.max(1),
                ah.max(1),
            )
        })
        .collect();
    let all_sizes_match = specs
        .iter()
        .all(|&(_, _, rw, rh, aw, ah)| rw.max(1) == aw.max(1) && rh.max(1) == ah.max(1));
    let any_overlap =
        (0..n).any(|i| ((i + 1)..n).any(|j| rects_overlap_i64(shifted[i], shifted[j])));
    if all_sizes_match && !any_overlap && rects_edge_connected(&shifted) {
        return shifted.into_iter().map(|(x, y, _, _)| (x, y)).collect();
    }

    let align_axis = |a_req_start: i32,
                      a_req_len: u32,
                      a_act_start: i32,
                      a_act_len: u32,
                      b_req_start: i32,
                      b_req_len: u32,
                      b_act_len: u32|
     -> i32 {
        let a_req_end = i64::from(a_req_start) + i64::from(a_req_len.max(1));
        let b_req_end = i64::from(b_req_start) + i64::from(b_req_len.max(1));
        if (i64::from(b_req_start) - i64::from(a_req_start)).abs() <= EDGE_TOLERANCE {
            a_act_start
        } else if (b_req_end - a_req_end).abs() <= EDGE_TOLERANCE {
            a_act_start
                .saturating_add(a_act_len.max(1) as i32)
                .saturating_sub(b_act_len.max(1) as i32)
        } else {
            let scale = f64::from(a_act_len.max(1)) / f64::from(a_req_len.max(1));
            let offset =
                (f64::from(b_req_start.saturating_sub(a_req_start)) * scale).round() as i32;
            a_act_start.saturating_add(offset)
        }
    };

    let mut placed: Vec<Option<(i32, i32)>> = vec![None; n];
    placed[anchor] = Some((0, 0));
    let mut queue = std::collections::VecDeque::new();
    queue.push_back(anchor);
    let mut remaining = n - 1;

    while remaining > 0 {
        while let Some(j) = queue.pop_front() {
            let Some((ax, ay)) = placed[j] else {
                continue;
            };
            let (arx, ary, arw, arh, aaw, aah) = specs[j];
            let arx1 = i64::from(arx);
            let ary1 = i64::from(ary);
            let arx2 = arx1 + i64::from(arw.max(1));
            let ary2 = ary1 + i64::from(arh.max(1));

            for i in 0..n {
                if placed[i].is_some() {
                    continue;
                }
                let (brx, bry, brw, brh, baw, bah) = specs[i];
                let brx1 = i64::from(brx);
                let bry1 = i64::from(bry);
                let brx2 = brx1 + i64::from(brw.max(1));
                let bry2 = bry1 + i64::from(brh.max(1));
                let y_overlap = ary1.max(bry1) < ary2.min(bry2);
                let x_overlap = arx1.max(brx1) < arx2.min(brx2);
                let pos = if y_overlap && (brx1 - arx2).abs() <= EDGE_TOLERANCE {
                    Some((
                        ax.saturating_add(aaw.max(1) as i32),
                        align_axis(ary, arh, ay, aah, bry, brh, bah),
                    ))
                } else if y_overlap && (brx2 - arx1).abs() <= EDGE_TOLERANCE {
                    Some((
                        ax.saturating_sub(baw.max(1) as i32),
                        align_axis(ary, arh, ay, aah, bry, brh, bah),
                    ))
                } else if x_overlap && (bry1 - ary2).abs() <= EDGE_TOLERANCE {
                    Some((
                        align_axis(arx, arw, ax, aaw, brx, brw, baw),
                        ay.saturating_add(aah.max(1) as i32),
                    ))
                } else if x_overlap && (bry2 - ary1).abs() <= EDGE_TOLERANCE {
                    Some((
                        align_axis(arx, arw, ax, aaw, brx, brw, baw),
                        ay.saturating_sub(bah.max(1) as i32),
                    ))
                } else {
                    None
                };
                if let Some(p) = pos {
                    placed[i] = Some(p);
                    queue.push_back(i);
                    remaining -= 1;
                }
            }
        }
        if remaining == 0 {
            break;
        }
        // Attach the closest unplaced isolated monitor flush to the anchor.
        let (arx, ary, arw, arh, aaw, aah) = specs[anchor];
        let a_cx = f64::from(arx) + f64::from(arw.max(1)) * 0.5;
        let a_cy = f64::from(ary) + f64::from(arh.max(1)) * 0.5;
        let next_idx = (0..n)
            .filter(|&i| placed[i].is_none())
            .min_by(|&l, &r| {
                let l_dx = f64::from(specs[l].0) + f64::from(specs[l].2.max(1)) * 0.5 - a_cx;
                let l_dy = f64::from(specs[l].1) + f64::from(specs[l].3.max(1)) * 0.5 - a_cy;
                let r_dx = f64::from(specs[r].0) + f64::from(specs[r].2.max(1)) * 0.5 - a_cx;
                let r_dy = f64::from(specs[r].1) + f64::from(specs[r].3.max(1)) * 0.5 - a_cy;
                (l_dx * l_dx + l_dy * l_dy)
                    .partial_cmp(&(r_dx * r_dx + r_dy * r_dy))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .expect("remaining > 0 guarantees an unplaced monitor");
        let (brx, bry, brw, brh, baw, bah) = specs[next_idx];
        let dx = f64::from(brx) + f64::from(brw.max(1)) * 0.5 - a_cx;
        let dy = f64::from(bry) + f64::from(brh.max(1)) * 0.5 - a_cy;
        let norm_x = (dx / f64::from(arw.max(1))).abs();
        let norm_y = (dy / f64::from(arh.max(1))).abs();
        let pos = if norm_x >= norm_y {
            let px = if dx >= 0.0 {
                aaw.max(1) as i32
            } else {
                -(baw.max(1) as i32)
            };
            let py = align_axis(ary, arh, 0, aah, bry, brh, bah);
            (px, py)
        } else {
            let py = if dy >= 0.0 {
                aah.max(1) as i32
            } else {
                -(bah.max(1) as i32)
            };
            let px = align_axis(arx, arw, 0, aaw, brx, brw, baw);
            (px, py)
        };
        placed[next_idx] = Some(pos);
        queue.push_back(next_idx);
        remaining -= 1;
    }

    let mut positions: Vec<(i32, i32)> = placed.into_iter().map(|p| p.unwrap_or((0, 0))).collect();
    let max_rounds = n.saturating_mul(4).max(1);
    for _ in 0..max_rounds {
        let mut moved = false;
        for i in 0..n {
            for j in (i + 1)..n {
                let rect_i = (positions[i].0, positions[i].1, specs[i].4, specs[i].5);
                let rect_j = (positions[j].0, positions[j].1, specs[j].4, specs[j].5);
                if !rects_overlap_i64(rect_i, rect_j) {
                    continue;
                }
                let (fixed, mover) = if j == anchor { (j, i) } else { (i, j) };
                let fx = positions[fixed].0;
                let fy = positions[fixed].1;
                let fw = specs[fixed].4.max(1) as i32;
                let fh = specs[fixed].5.max(1) as i32;
                let mw = specs[mover].4.max(1) as i32;
                let mh = specs[mover].5.max(1) as i32;
                let dx = (i64::from(positions[mover].0) * 2 + i64::from(mw))
                    - (i64::from(fx) * 2 + i64::from(fw));
                let dy = (i64::from(positions[mover].1) * 2 + i64::from(mh))
                    - (i64::from(fy) * 2 + i64::from(fh));
                let next = if dx.abs() >= dy.abs() {
                    if dx < 0 {
                        (fx.saturating_sub(mw), positions[mover].1)
                    } else {
                        (fx.saturating_add(fw), positions[mover].1)
                    }
                } else if dy < 0 {
                    (positions[mover].0, fy.saturating_sub(mh))
                } else {
                    (positions[mover].0, fy.saturating_add(fh))
                };
                if positions[mover] != next {
                    positions[mover] = next;
                    moved = true;
                }
            }
        }
        if !moved {
            break;
        }
    }
    let mut rects: Vec<(i32, i32, u32, u32)> = positions
        .iter()
        .zip(specs.iter())
        .map(|(&(x, y), &(_, _, _, _, aw, ah))| (x, y, aw.max(1), ah.max(1)))
        .collect();
    if !rects_edge_connected(&rects) {
        let mut in_main = vec![false; n];
        let mut queue = std::collections::VecDeque::new();
        in_main[anchor] = true;
        queue.push_back(anchor);
        while let Some(u) = queue.pop_front() {
            for v in 0..n {
                if !in_main[v] && rects_share_edge_i64(rects[u], rects[v]) {
                    in_main[v] = true;
                    queue.push_back(v);
                }
            }
        }
        for i in 0..n {
            if in_main[i] {
                continue;
            }
            if let Some(&(rx, ry, rw, _)) = (0..n)
                .filter(|&j| in_main[j])
                .map(|j| &rects[j])
                .max_by_key(|&&(x, y, w, _)| (i64::from(x) + i64::from(w.max(1)), -i64::from(y)))
            {
                let target_x = i64::from(rx)
                    .saturating_add(i64::from(rw.max(1)))
                    .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
                positions[i] = (target_x, ry);
                rects[i].0 = target_x;
                rects[i].1 = ry;
                in_main[i] = true;
            }
        }
    }
    positions
}

/// Repositions any unscheduled active display sources so they neither overlap planned sources,
/// duplicate the `(0, 0)` primary origin, nor sit disconnected / corner-touching.
///
/// Unscheduled sources that need adjustment are attached flush to the right edge of the rightmost
/// planned rectangle using that rectangle's `top` coordinate, guaranteeing positive-length vertical
/// edge contact even on T-shaped multi-monitor topologies. Returns the number of repositioned extras.
#[cfg(any(windows, test))]
fn reconcile_unscheduled_source_positions(
    planned: &[(i32, i32, u32, u32)],
    extras: &mut [(i32, i32, u32, u32)],
) -> usize {
    if planned.is_empty() {
        return 0;
    }
    let planned_has_origin = planned.iter().any(|&(x, y, _, _)| x == 0 && y == 0);
    let mut placed: Vec<(i32, i32, u32, u32)> = planned.to_vec();
    let mut updated = 0usize;

    for extra in extras.iter_mut() {
        let overlaps = placed.iter().any(|&p| rects_overlap_i64(*extra, p));
        let duplicate_origin = planned_has_origin && extra.0 == 0 && extra.1 == 0;
        let connected = placed.iter().any(|&p| rects_share_edge_i64(*extra, p));
        if (overlaps || duplicate_origin || !connected)
            && let Some(&(rx, ry, rw, _)) = placed
                .iter()
                .max_by_key(|&&(x, y, w, _)| (i64::from(x) + i64::from(w.max(1)), -i64::from(y)))
        {
            let target_x = i64::from(rx)
                .saturating_add(i64::from(rw.max(1)))
                .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
            if extra.0 != target_x || extra.1 != ry {
                extra.0 = target_x;
                extra.1 = ry;
                updated += 1;
            }
        }
        placed.push(*extra);
    }
    updated
}

/// Plans non-overlapping, edge-connected Win32 desktop positions (requested primary shifted to
/// `(0, 0)`) and quantized DPI tiers from a pending [`DisplayMappingReport`] and observed OS
/// [`DisplayTopology`].
///
/// Reuses [`VirtualDisplayController::assign_outputs_one_to_one`] so renumbered physical outputs
/// whose device names still match are paired identically to report revalidation.
pub fn plan_windows_desktop_layout(
    report: &DisplayMappingReport,
    actual: &DisplayTopology,
) -> Vec<DesktopPlacementPlan> {
    plan_windows_desktop_layout_with_anchor(report, actual).0
}

/// Internal layout planner returning both placement plans and `(requested_idx, selected_idx)`.
fn plan_windows_desktop_layout_with_anchor(
    report: &DisplayMappingReport,
    actual: &DisplayTopology,
) -> (Vec<DesktopPlacementPlan>, Option<(usize, usize)>) {
    let candidates: Vec<&prismadesk_proto::DisplayMappingEntry> = report
        .entries
        .iter()
        .filter(|entry| entry.status != DisplayMappingStatus::Failed && entry.applied.is_some())
        .collect();
    let provisionals: Vec<&DisplayDescriptor> = candidates
        .iter()
        .filter_map(|entry| entry.applied.as_ref())
        .collect();
    let actual_outputs: Vec<&DisplayDescriptor> = actual.displays.iter().collect();
    let assignment =
        VirtualDisplayController::assign_outputs_one_to_one(&provisionals, &actual_outputs, false);
    let mut plans = Vec::new();
    let mut rect_specs = Vec::new();
    for (entry, matched_idx) in candidates.into_iter().zip(assignment) {
        let Some(current) = matched_idx.and_then(|idx| actual.displays.get(idx)) else {
            continue;
        };
        let act_w = current.width.max(1);
        let act_h = current.height.max(1);
        rect_specs.push((
            entry.requested.desktop_x,
            entry.requested.desktop_y,
            entry.requested.width.max(1),
            entry.requested.height.max(1),
            act_w,
            act_h,
        ));
        plans.push(DesktopPlacementPlan {
            display_id: current.display_id,
            device_name: current.name.clone(),
            is_virtual_idd: current.is_virtual_idd,
            x: entry.requested.desktop_x,
            y: entry.requested.desktop_y,
            width: act_w,
            height: act_h,
            refresh_hz: current.refresh_hz,
            is_primary: entry.requested.is_primary,
            target_dpi_percent: quantize_windows_dpi_percent(entry.requested.dpi_scale_percent),
        });
    }
    if plans.is_empty() {
        return (plans, None);
    }
    let (requested_anchor_idx, anchor_idx) = select_windows_primary_anchor(&plans, actual);
    let positions = compute_connected_windows_positions(anchor_idx, &rect_specs);
    for (idx, (plan, (x, y))) in plans.iter_mut().zip(positions).enumerate() {
        plan.is_primary = idx == anchor_idx;
        plan.x = x;
        plan.y = y;
    }
    (plans, Some((requested_anchor_idx, anchor_idx)))
}

/// RAII guard that snapshots each physical monitor's original `DEVMODEW` before any session mode
/// change and automatically restores original resolution & refresh rate when dropped (if enabled).
///
/// Modes are keyed by Win32 device name and snapshotted once per session; the first snapshot is
/// preserved even if later commands change the mode again. On Windows, each snapshot also records
/// the positively verified monitor device path and ContainerId, and `restore_now` re-classifies
/// the output and skips the mode change with a warning unless that proof still matches. Dry-run
/// mode is always forced on non-Windows targets and makes `restore_now` a no-op.
pub struct DisplayModeRestoreGuard {
    /// When true, no Win32 calls are made; snapshots only record the fallback tuple.
    dry_run: bool,
    /// Whether `Drop` calls `restore_now`.
    restore_on_drop: bool,
    /// Original `DEVMODEW` and verified physical identity of each physical display, keyed by
    /// Win32 device name.
    #[cfg(windows)]
    saved_modes: BTreeMap<String, SavedPhysicalDisplayMode>,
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
    /// querying Windows. Outside dry-run mode on Windows, the snapshot is only recorded when the
    /// output is positively classified as physical and its monitor device path and ContainerId are
    /// available; a failed `DEVMODEW` query or missing proof records nothing, so a later call can
    /// retry.
    ///
    /// Returns whether a usable snapshot is available for `device_name` (including one saved by
    /// an earlier call). Callers that are about to change a physical mode must refuse the change
    /// when this returns false so the original mode can never be lost.
    pub fn snapshot_original_if_needed(
        &mut self,
        device_name: &str,
        fallback: (u32, u32, u16),
    ) -> bool {
        if self.saved_modes.contains_key(device_name) {
            #[cfg(windows)]
            {
                return self.dry_run
                    || self
                        .saved_modes
                        .get(device_name)
                        .is_some_and(|saved| saved.physical_identity.is_some());
            }
            #[cfg(not(windows))]
            {
                return true;
            }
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
                self.saved_modes.insert(
                    device_name.to_string(),
                    SavedPhysicalDisplayMode {
                        devmode: dm,
                        physical_identity: None,
                        original_dpi_rel: None,
                    },
                );
            }
            return true;
        }

        #[cfg(windows)]
        {
            let (identity, physical_identity) =
                crate::capture_dxgi_wgc::windows_dxgi::classify_gdi_display_device_with_proof(
                    device_name,
                );
            if !identity.is_physical() {
                warn!(
                    device = %device_name,
                    reason = %identity.detail(),
                    "not snapshotting physical display mode without positive physical identity proof"
                );
                return false;
            }
            let Some(physical_identity) = physical_identity else {
                warn!(
                    device = %device_name,
                    "not snapshotting physical display mode because monitor path and ContainerId proof is unavailable"
                );
                return false;
            };
            if let Some(orig) = win32_modes::query_current_devmode(device_name) {
                let original_dpi_rel =
                    win32_modes::query_display_dpi_scale(device_name).map(|(_, cur, _)| cur);
                self.saved_modes.insert(
                    device_name.to_string(),
                    SavedPhysicalDisplayMode {
                        devmode: orig,
                        physical_identity: Some(physical_identity),
                        original_dpi_rel,
                    },
                );
                true
            } else {
                warn!(
                    device = %device_name,
                    "not snapshotting physical display mode because the current DEVMODEW could not be queried"
                );
                false
            }
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    /// Immediately restores all modified physical displays back to their pre-session `DEVMODEW`.
    ///
    /// Drains the snapshot map first, so entries are not retried if applying a mode fails. Before
    /// each `ChangeDisplaySettingsExW` the output is positively re-classified as physical and its
    /// monitor device path and ContainerId must still match the snapshot; otherwise the restore is
    /// skipped with a warning. Does nothing in dry-run mode or when no modes were saved.
    ///
    /// Fail-closed by design: while the display is asleep, disconnected, or QDC/DXGI cannot
    /// re-prove the snapshotted physical identity, the original mode is not restored rather than
    /// applying a mode to an unverified output.
    pub fn restore_now(&mut self) {
        let drained = std::mem::take(&mut self.saved_modes);
        if self.dry_run || drained.is_empty() {
            return;
        }
        #[cfg(windows)]
        for (device_name, saved) in drained {
            let Some(snapshot_identity) = saved.physical_identity.as_ref() else {
                warn!(
                    device = %device_name,
                    "skipping physical display mode restore without a verified physical identity snapshot"
                );
                continue;
            };
            if !restore_physical_identity_matches(&device_name, snapshot_identity) {
                warn!(
                    device = %device_name,
                    monitor_device_path = %snapshot_identity.monitor_device_path,
                    "skipping physical display mode restore because the output no longer positively matches the snapshotted physical identity"
                );
                continue;
            }
            let dm = saved.devmode;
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
            if let Some(orig_dpi_rel) = saved.original_dpi_rel {
                if win32_modes::set_display_dpi_relative(&device_name, orig_dpi_rel) {
                    info!(
                        device = %device_name,
                        scale_rel = orig_dpi_rel,
                        "restored original physical display DPI scaling on session teardown"
                    );
                } else {
                    warn!(
                        device = %device_name,
                        scale_rel = orig_dpi_rel,
                        "DisplayConfigSetDeviceInfo failed while restoring original physical display DPI"
                    );
                }
            }
        }
    }
}

/// Re-runs the positive physical-identity classification and checks that the output still matches
/// the snapshotted monitor device path and ContainerId before a restore mode change.
#[cfg(windows)]
fn restore_physical_identity_matches(
    device_name: &str,
    snapshot: &crate::capture_dxgi_wgc::windows_dxgi::GdiPhysicalDisplayProof,
) -> bool {
    let (identity, current) =
        crate::capture_dxgi_wgc::windows_dxgi::classify_gdi_display_device_with_proof(device_name);
    identity.is_physical() && current.as_ref() == Some(snapshot)
}

impl Drop for DisplayModeRestoreGuard {
    /// Restores saved modes on drop when `restore_on_drop` is enabled and snapshots exist.
    fn drop(&mut self) {
        if self.restore_on_drop && !self.saved_modes.is_empty() {
            self.restore_now();
        }
    }
}

/// Phase of one IDD control-pipe command as seen by the controller.
///
/// Only [`IddCommandPhase::Confirmed`] (a matching `ok = true` driver result) may establish or
/// release session ownership. [`IddCommandPhase::NotSent`] never reached the driver,
/// [`IddCommandPhase::AcceptedUnverified`] was written to a legacy write-only pipe without any
/// result channel, and [`IddCommandPhase::WrittenUnverified`] reached a duplex pipe without a
/// validated matching confirmation. A matching `ok = false` never confirms ownership; its stable
/// error code determines whether execution-side effects and cleanup remain possible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IddCommandPhase {
    /// The request was never written to the IDD control pipe.
    NotSent,
    /// A legacy write-only pipe accepted the write and cannot report a result.
    AcceptedUnverified,
    /// The pipe write was attempted but no matching confirmation was validated.
    WrittenUnverified,
    /// The driver explicitly rejected the matching request with `ok = false`.
    Rejected,
    /// The driver returned a matching result with `ok = true`.
    Confirmed,
}

impl IddCommandPhase {
    /// Classifies one control-pipe outcome into its confirmation phase.
    fn from_outcome(outcome: &IddCommandOutcome) -> Self {
        match outcome {
            IddCommandOutcome::NotSent(_) => Self::NotSent,
            IddCommandOutcome::AcceptedUnverified => Self::AcceptedUnverified,
            IddCommandOutcome::WrittenUnverified(_) => Self::WrittenUnverified,
            IddCommandOutcome::Rejected(_) => Self::Rejected,
            IddCommandOutcome::Applied(_) => Self::Confirmed,
        }
    }
}

/// Lifecycle of a session-owned IDD virtual display.
///
/// Ownership starts in [`IddOwnershipState::Confirmed`] only after the driver confirms the
/// `create` command, advances to [`IddOwnershipState::Appeared`] once the virtual output is
/// observed in a committed OS topology, and to [`IddOwnershipState::Capturable`] once capture
/// binding succeeds. An unconfirmed `remove` moves the display to
/// [`IddOwnershipState::RemovalPending`]; ownership is released only when a later `remove` is
/// confirmed or the actual virtual output disappears from a committed OS topology. Pre-existing
/// virtual displays are never inserted into the ownership map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IddOwnershipState {
    /// Driver-confirmed `create`; the session owns the display but OS arrival is unverified.
    Confirmed,
    /// The virtual output was observed in a committed OS topology.
    Appeared,
    /// Capture binding succeeded for the observed virtual output.
    Capturable,
    /// Removal was requested without confirmation; ownership waits for a confirmed `remove` or
    /// for the actual output to disappear from a committed OS topology.
    RemovalPending,
}

/// A newly allocated ID whose create may have reached the driver but was never confirmed.
///
/// This is cleanup responsibility, not session ownership. One teardown remove is attempted; the
/// entry is released only when a later real OS topology no longer enumerates that exact ID.
#[derive(Debug, Default, Clone, Copy)]
struct PendingIddCleanup {
    /// Whether the bounded best-effort remove has already been attempted.
    remove_attempted: bool,
}

/// Capture validation for IDD-changing commands that do not carry a reconciliation report.
#[derive(Debug, Default)]
struct PendingCaptureValidation {
    /// Outputs which must be rebound before they can remain in the returned topology.
    expected: Vec<DisplayDescriptor>,
    /// Outputs deliberately removed or rejected by the command; stale OS entries are withheld.
    removed: BTreeSet<u32>,
    /// Standalone commands fail when one of their expected outputs cannot be validated.
    strict: bool,
    /// Newly created IDs are removed immediately when absent or uncapturable.
    created: BTreeSet<u32>,
    /// Legacy matching must not report success when no capturable output remains.
    require_non_empty: bool,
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
    /// Opaque session lease sent with every owned create and remove.
    idd_owner_token: String,
    /// Latest driver-acknowledged OS identities, keyed by PrismaDesk display ID.
    idd_identities: BTreeMap<u32, IddControlResponse>,
    /// Session-owned IDD virtual displays keyed by display ID with their confirmed lifecycle
    /// state. Only displays whose `create` command was confirmed by the driver are inserted;
    /// pre-existing virtual displays are never owned or removed by teardown.
    idd_ownership: BTreeMap<u32, IddOwnershipState>,
    /// Unconfirmed creates which may have produced an IDD screen and require exact-ID cleanup.
    pending_idd_cleanup: BTreeMap<u32, PendingIddCleanup>,
    /// Virtual display IDs whose most recent resize command was not confirmed by the driver.
    ///
    /// While present, `idd_output_ids_match_actual` and
    /// `pending_display_mapping_outputs_present` exclude that display from both the expected and
    /// observed sets, so its presence, absence, mode changes or device-name changes cannot block
    /// reconciliation; the next commit adopts the observed descriptor (or drops the display when
    /// absent) and clears the marker, restoring strict checking. The marker is also cleared by a
    /// confirmed resize, by a topology commit that adopts observed descriptors, or when the
    /// display leaves the topology.
    unconfirmed_resize_modes: BTreeSet<u32>,
    /// Real capture validation state for standalone and legacy commands without a mapping report.
    pending_capture_validation: Option<PendingCaptureValidation>,
    /// Test-only recorder of IDD control payloads (including dry-run commands).
    #[cfg(test)]
    command_log: Option<std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>>,
    /// Test-support queue of forced IDD command outcomes consumed before the dry-run simulation.
    #[cfg(any(test, debug_assertions))]
    forced_idd_outcomes: std::collections::VecDeque<IddCommandOutcome>,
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
            idd_pipe_path: DEFAULT_IDD_PIPE_PATH.to_string(),
            dry_run,
            privacy_curtain: PrivacyCurtainController::new().with_dry_run(dry_run),
            privacy_reply: None,
            last_privacy_report: None,
            mode_restore_guard: DisplayModeRestoreGuard::new(dry_run),
            pending_display_mapping_report: None,
            next_idd_command_request_id: 1,
            idd_owner_token: allocate_idd_owner_token(),
            idd_identities: BTreeMap::new(),
            idd_ownership: BTreeMap::new(),
            pending_idd_cleanup: BTreeMap::new(),
            unconfirmed_resize_modes: BTreeSet::new(),
            pending_capture_validation: None,
            #[cfg(test)]
            command_log: None,
            #[cfg(any(test, debug_assertions))]
            forced_idd_outcomes: std::collections::VecDeque::new(),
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

    /// Applies relative Win32 desktop positions and per-monitor DPI scaling for the pending
    /// `ReconcileClientDisplays` report on non-dry-run Windows hosts.
    ///
    /// Physical outputs are protected fail-closed by [`DisplayModeRestoreGuard`]: any physical
    /// display whose identity proof cannot be captured is skipped instead of mutated. Returns
    /// `true` when at least one OS position or DPI scale was changed.
    pub fn apply_reconciled_os_layout_and_dpi(&mut self, actual: &DisplayTopology) -> bool {
        if self.dry_run {
            return false;
        }
        #[cfg(windows)]
        {
            let Some(report) = self.pending_display_mapping_report.as_ref() else {
                return false;
            };
            let plans = plan_windows_desktop_layout(report, actual);
            if plans.is_empty() {
                return false;
            }
            let mut safe_plans = Vec::with_capacity(plans.len());
            for plan in plans {
                if plan.is_virtual_idd {
                    safe_plans.push(plan);
                } else if self
                    .mode_restore_guard
                    .snapshot_original_if_needed(&plan.device_name, (plan.width, plan.height, 60))
                {
                    safe_plans.push(plan);
                } else {
                    warn!(
                        device = %plan.device_name,
                        "skipping OS position/DPI change for physical display without verified identity snapshot"
                    );
                }
            }
            if safe_plans.is_empty() {
                return false;
            }
            let mut changed = false;
            match win32_modes::apply_desktop_positions(&safe_plans) {
                Ok(updated) if updated > 0 => {
                    changed = true;
                    info!(
                        updated,
                        "applied reconciled Win32 multi-monitor desktop positions"
                    );
                }
                Ok(_) => {}
                Err(err) => {
                    warn!("SetDisplayConfig failed to apply reconciled desktop positions: {err}");
                }
            }
            for plan in &safe_plans {
                let Some((min_rel, cur_rel, max_rel)) =
                    win32_modes::query_display_dpi_scale(&plan.device_name)
                else {
                    continue;
                };
                if let Some(target_rel) =
                    compute_dpi_relative_step(min_rel, cur_rel, max_rel, plan.target_dpi_percent)
                {
                    if win32_modes::set_display_dpi_relative(&plan.device_name, target_rel) {
                        changed = true;
                        info!(
                            device = %plan.device_name,
                            target_dpi_percent = plan.target_dpi_percent,
                            scale_rel = target_rel,
                            "applied per-monitor Windows DPI scaling"
                        );
                    } else {
                        warn!(
                            device = %plan.device_name,
                            target_dpi_percent = plan.target_dpi_percent,
                            scale_rel = target_rel,
                            "DisplayConfigSetDeviceInfo failed to apply per-monitor DPI scaling"
                        );
                    }
                }
            }
            changed
        }
        #[cfg(not(windows))]
        {
            let _ = actual;
            false
        }
    }

    /// Returns `true` when every planned desktop position and primary flag from the pending
    /// `ReconcileClientDisplays` report already matches `actual` (or when no plan applies).
    pub fn reconciled_layout_matches_actual(&self, actual: &DisplayTopology) -> bool {
        let Some(report) = self.pending_display_mapping_report.as_ref() else {
            return true;
        };
        let plans = plan_windows_desktop_layout(report, actual);
        if plans.is_empty() {
            return true;
        }
        plans.iter().all(|plan| {
            actual.displays.iter().any(|display| {
                display.display_id == plan.display_id
                    && display.desktop_x == plan.x
                    && display.desktop_y == plan.y
                    && display.is_primary == plan.is_primary
            })
        })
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

    /// Commits an unfiltered snapshot used as both OS evidence and the advertised topology.
    ///
    /// Production capture paths which remove failed or deliberately removed outputs must call
    /// [`Self::commit_display_topology_with_observed`] instead. This compatibility entry retains the
    /// existing behavior for GDI and tests where both views are the same input snapshot.
    pub fn commit_display_topology(&mut self, topology: DisplayTopology) {
        self.commit_display_topology_with_observed(&topology.clone(), topology);
    }

    /// Commits separate OS-observation and advertised generations without conflating their meaning.
    ///
    /// Delegates to [`Self::commit_display_topology_with_observed_and_completeness`] with
    /// `os_complete = true`, preserving the complete-snapshot semantics used by the desktop host.
    pub fn commit_display_topology_with_observed(
        &mut self,
        observed: &DisplayTopology,
        validated: DisplayTopology,
    ) {
        self.commit_display_topology_with_observed_and_completeness(observed, validated, true);
    }

    /// Commits separate OS-observation and advertised generations with explicit snapshot
    /// completeness.
    ///
    /// `observed` is the unfiltered OS snapshot and is the only source of disappearance evidence for
    /// `RemovalPending` ownership, pending-create cleanup and stale driver identities. `validated`
    /// is the capture-filtered view stored for input, client notifications and video tracks. Thus an
    /// output withheld from advertising remains present for lifecycle purposes until the OS really
    /// stops enumerating it.
    ///
    /// When `os_complete` is `false`, the enumeration skipped outputs whose identity could not be
    /// resolved, so absence from `observed` is not disappearance evidence: `RemovalPending`
    /// ownership, pending-create cleanup and driver identities are all left untouched. The
    /// advertised validated view is still replaced, with pending-cleanup and removal-pending
    /// virtual outputs withheld.
    pub fn commit_display_topology_with_observed_and_completeness(
        &mut self,
        observed: &DisplayTopology,
        mut validated: DisplayTopology,
        os_complete: bool,
    ) {
        if os_complete {
            let present_virtual_ids: BTreeSet<u32> = observed
                .displays
                .iter()
                .filter(|display| display.is_virtual_idd)
                .map(|display| display.display_id)
                .collect();
            // Only the unfiltered OS generation can prove cleanup; the advertising filter cannot.
            self.pending_idd_cleanup.retain(|display_id, cleanup| {
                !cleanup.remove_attempted || present_virtual_ids.contains(display_id)
            });
            self.idd_identities
                .retain(|display_id, _| present_virtual_ids.contains(display_id));
            self.idd_ownership.retain(|display_id, state| {
                let present = present_virtual_ids.contains(display_id);
                match *state {
                    IddOwnershipState::Confirmed => {
                        if present {
                            *state = IddOwnershipState::Appeared;
                        }
                        true
                    }
                    IddOwnershipState::Appeared | IddOwnershipState::Capturable => {
                        if !present {
                            *state = IddOwnershipState::Confirmed;
                        }
                        true
                    }
                    IddOwnershipState::RemovalPending => present,
                }
            });
        }
        // An unconfirmed create is never promoted into the committed topology, even if a delayed
        // OS arrival appears before its teardown remove completes.
        validated.displays.retain(|display| {
            !(display.is_virtual_idd && self.pending_idd_cleanup.contains_key(&display.display_id))
        });
        // A display whose explicit removal has not been confirmed (or observed gone in a complete
        // snapshot) stays owned as RemovalPending and must not reappear in the advertised view.
        validated.displays.retain(|display| {
            !(display.is_virtual_idd
                && matches!(
                    self.idd_ownership.get(&display.display_id),
                    Some(IddOwnershipState::RemovalPending)
                ))
        });
        self.topology = validated;
        // Every retained descriptor was adopted from the observed OS snapshot, and any display
        // absent from it left the advertised topology, so unconfirmed-resize markers are
        // reconciled by this commit.
        self.unconfirmed_resize_modes.clear();
    }

    /// Replaces physical display descriptors and refreshes OS-live layout/mode fields for
    /// already-arrived virtual displays in the committed topology.
    ///
    /// Physical hotplug polling calls this entry instead of any topology commit that reconciles
    /// IDD lifecycle: `RemovalPending` ownership, `pending_idd_cleanup`, driver OS identities,
    /// capture-validation state and every ownership state are left untouched. Virtual displays
    /// still in `Confirmed` (unarrived) or `RemovalPending` stay verbatim; arrived virtual
    /// displays (`Appeared`, `Capturable`, or pre-existing) adopt only OS-live coordinates,
    /// primary flag, mode and GDI device name while preserving `is_virtual_idd` and
    /// `is_seamless_sandbox`. Privacy blanking and existing physical Seamless sandbox markers are
    /// preserved.
    pub fn commit_physical_display_topology(&mut self, mut validated: DisplayTopology) {
        let virtual_displays: Vec<DisplayDescriptor> = self
            .topology
            .displays
            .iter()
            .filter(|display| display.is_virtual_idd)
            .cloned()
            .collect();
        let virtual_ids: BTreeSet<u32> = virtual_displays
            .iter()
            .map(|display| display.display_id)
            .collect();
        let mut adopted = Vec::with_capacity(validated.displays.len().max(virtual_displays.len()));
        let mut seen_virtual = BTreeSet::new();
        for mut display in validated.displays {
            if display.is_virtual_idd {
                if let Some(owned) = virtual_displays
                    .iter()
                    .find(|owned| owned.display_id == display.display_id)
                    && seen_virtual.insert(owned.display_id)
                {
                    let keep_verbatim = matches!(
                        self.idd_ownership.get(&owned.display_id),
                        Some(IddOwnershipState::Confirmed | IddOwnershipState::RemovalPending)
                    );
                    if keep_verbatim {
                        adopted.push(owned.clone());
                    } else {
                        let mut merged_virtual = owned.clone();
                        merged_virtual.desktop_x = display.desktop_x;
                        merged_virtual.desktop_y = display.desktop_y;
                        merged_virtual.is_primary = display.is_primary;
                        merged_virtual.width = display.width;
                        merged_virtual.height = display.height;
                        merged_virtual.refresh_hz = display.refresh_hz;
                        merged_virtual.dpi_scale_percent = display.dpi_scale_percent;
                        if display.name.starts_with(r"\\.\")
                            && !display.name.starts_with(r"\\.\PRISMA_")
                        {
                            merged_virtual.name = display.name;
                        }
                        merged_virtual.is_virtual_idd = true;
                        merged_virtual.is_seamless_sandbox = owned.is_seamless_sandbox;
                        adopted.push(merged_virtual);
                    }
                }
                continue;
            }
            if virtual_ids.contains(&display.display_id) {
                continue;
            }
            if let Some(previous) = self.topology.displays.iter().find(|previous| {
                !previous.is_virtual_idd && previous.display_id == display.display_id
            }) {
                display.is_seamless_sandbox = previous.is_seamless_sandbox;
            }
            adopted.push(display);
        }
        for owned in virtual_displays {
            if seen_virtual.insert(owned.display_id) {
                adopted.push(owned);
            }
        }
        validated.displays = adopted;
        validated.privacy_blank_screen = self.topology.privacy_blank_screen;
        self.topology = validated;
        // Preserve unconfirmed-resize markers only for virtual outputs still in the topology.
        let present_virtual_ids: BTreeSet<u32> = self
            .topology
            .displays
            .iter()
            .filter(|display| display.is_virtual_idd)
            .map(|display| display.display_id)
            .collect();
        self.unconfirmed_resize_modes
            .retain(|display_id| present_virtual_ids.contains(display_id));
    }

    /// Ranks one provisional output against one actual OS output, or returns `None` when they
    /// cannot be the same output.
    ///
    /// Virtual outputs require both sides to be IDD virtual outputs with the same display ID.
    /// Physical outputs require both display ID and non-empty device name to match (rank 2).
    /// Matching only a non-empty device name remains rank 1 so a renumbered physical output can
    /// still match, but an equal display ID with a different or missing name never matches on its
    /// own: an unverifiable output must not inherit a mapping solely by reusing an ordinal ID.
    fn output_identity_match_rank(
        provisional: &DisplayDescriptor,
        actual: &DisplayDescriptor,
    ) -> Option<u8> {
        if provisional.is_virtual_idd || actual.is_virtual_idd {
            return (provisional.is_virtual_idd
                && actual.is_virtual_idd
                && provisional.display_id == actual.display_id)
                .then_some(0);
        }
        let id_matches = provisional.display_id == actual.display_id;
        let name_matches = !provisional.name.is_empty() && provisional.name == actual.name;
        match (id_matches, name_matches) {
            (true, true) => Some(2),
            (false, true) => Some(1),
            _ => None,
        }
    }

    /// Returns whether `actual` reports the target geometry and mode of `expected`.
    fn output_mode_matches(expected: &DisplayDescriptor, actual: &DisplayDescriptor) -> bool {
        expected.width == actual.width
            && expected.height == actual.height
            && expected.refresh_hz == actual.refresh_hz
            && expected.dpi_scale_percent == actual.dpi_scale_percent
    }

    /// Assigns provisional outputs one-to-one to distinct actual OS outputs.
    ///
    /// Returns an index into `actuals` for each provisional. Each actual output can be assigned
    /// at most once, so one OS output can never satisfy two provisional entries. Candidate pairs
    /// are ranked by [`Self::output_identity_match_rank`]; when `require_mode` is true the actual
    /// output must also report the provisional target geometry and mode. Augmenting paths keep
    /// the matching maximum-cardinality while preferring stronger identity matches.
    fn assign_outputs_one_to_one(
        provisionals: &[&DisplayDescriptor],
        actuals: &[&DisplayDescriptor],
        require_mode: bool,
    ) -> Vec<Option<usize>> {
        let edges: Vec<Vec<(u8, usize)>> = provisionals
            .iter()
            .map(|provisional| {
                let mut candidates: Vec<(u8, usize)> = actuals
                    .iter()
                    .enumerate()
                    .filter_map(|(actual_index, actual)| {
                        let rank = Self::output_identity_match_rank(provisional, actual)?;
                        if require_mode && !Self::output_mode_matches(provisional, actual) {
                            return None;
                        }
                        Some((rank, actual_index))
                    })
                    .collect();
                candidates.sort_by(|left, right| right.0.cmp(&left.0).then(left.1.cmp(&right.1)));
                candidates
            })
            .collect();

        fn augment(
            provisional_index: usize,
            edges: &[Vec<(u8, usize)>],
            matched_actual: &mut [Option<usize>],
            visited_actual: &mut [bool],
        ) -> bool {
            for &(_, actual_index) in &edges[provisional_index] {
                if visited_actual[actual_index] {
                    continue;
                }
                visited_actual[actual_index] = true;
                let can_reassign = matched_actual[actual_index]
                    .is_none_or(|other| augment(other, edges, matched_actual, visited_actual));
                if can_reassign {
                    matched_actual[actual_index] = Some(provisional_index);
                    return true;
                }
            }
            false
        }

        let mut order: Vec<usize> = (0..provisionals.len()).collect();
        order.sort_by(|&left, &right| {
            let left_rank = edges[left].first().map(|(rank, _)| *rank);
            let right_rank = edges[right].first().map(|(rank, _)| *rank);
            right_rank.cmp(&left_rank).then(left.cmp(&right))
        });

        let mut matched_actual: Vec<Option<usize>> = vec![None; actuals.len()];
        for provisional_index in order {
            let mut visited_actual = vec![false; actuals.len()];
            let _ = augment(
                provisional_index,
                &edges,
                &mut matched_actual,
                &mut visited_actual,
            );
        }

        let mut assigned = vec![None; provisionals.len()];
        for (actual_index, provisional_index) in matched_actual.into_iter().enumerate() {
            if let Some(provisional_index) = provisional_index {
                assigned[provisional_index] = Some(actual_index);
            }
        }
        assigned
    }

    /// Returns true when every applied report entry has a distinct matching output in `actual`
    /// that reports the target geometry and mode.
    ///
    /// Displays carrying an unconfirmed-resize marker are excluded from both the applied entries
    /// and the observed outputs, so their presence, absence, mode changes or device-name changes
    /// cannot block reconciliation; the subsequent commit adopts the observed descriptor (or drops
    /// the display) and clears the marker, restoring strict checking. A missing report or entries
    /// already failed without an output do not delay completion. Each actual output can satisfy
    /// at most one applied entry. An incomplete snapshot, or a same-ID output still enumerating an
    /// old mode, returns false so the host can retry while IDD arrival and mode changes are
    /// asynchronous.
    pub fn pending_display_mapping_outputs_present(&self, actual: &DisplayTopology) -> bool {
        let Some(report) = self.pending_display_mapping_report.as_ref() else {
            return true;
        };
        let provisionals: Vec<&DisplayDescriptor> = report
            .entries
            .iter()
            .filter_map(|entry| entry.applied.as_ref())
            .filter(|display| {
                !(display.is_virtual_idd
                    && self.unconfirmed_resize_modes.contains(&display.display_id))
            })
            .collect();
        let actual_outputs: Vec<&DisplayDescriptor> = actual
            .displays
            .iter()
            .filter(|display| {
                !(display.is_virtual_idd
                    && self.unconfirmed_resize_modes.contains(&display.display_id))
            })
            .collect();
        Self::assign_outputs_one_to_one(&provisionals, &actual_outputs, true)
            .into_iter()
            .all(|assigned| assigned.is_some())
    }

    /// Returns whether the actual snapshot contains exactly the currently expected IDD outputs
    /// at their expected geometry and modes.
    ///
    /// Displays carrying an unconfirmed-resize marker are excluded from both the expected and
    /// observed virtual output sets, so their presence, absence, mode changes or device-name
    /// changes cannot make this check fail; the subsequent commit adopts the observed descriptor
    /// (or drops the display when absent) and clears the marker, restoring strict checking for
    /// every retained display. Unlike a driver write/acknowledgement, this checks delayed
    /// arrival, delayed removal, a same-ID output still reporting its previous mode after a
    /// resize, and extra or duplicate IDD outputs. Physical outputs are deliberately excluded;
    /// their per-request presence is checked by
    /// [`Self::pending_display_mapping_outputs_present`].
    pub fn idd_output_ids_match_actual(&self, actual: &DisplayTopology) -> bool {
        let expected: Vec<&DisplayDescriptor> = self
            .topology
            .displays
            .iter()
            .filter(|display| {
                display.is_virtual_idd
                    && !self.unconfirmed_resize_modes.contains(&display.display_id)
            })
            .collect();
        let observed: Vec<&DisplayDescriptor> = actual
            .displays
            .iter()
            .filter(|display| {
                display.is_virtual_idd
                    && !self.pending_idd_cleanup.contains_key(&display.display_id)
                    && !self.unconfirmed_resize_modes.contains(&display.display_id)
            })
            .collect();
        if expected.len() != observed.len() {
            return false;
        }
        Self::assign_outputs_one_to_one(&expected, &observed, true)
            .into_iter()
            .all(|assigned| assigned.is_some())
    }

    /// Returns the actual OS display ids that the next capture revalidation will ask the backend
    /// to bind.
    ///
    /// The ids are derived from the same immutable pending mapping report or pending capture
    /// validation descriptors and the same one-to-one assignment used by revalidation. Hosts pass
    /// this set to the capture backend before revalidation so every target is bound from one
    /// identity snapshot instead of per-target re-enumeration. Results follow actual topology
    /// order and are de-duplicated.
    pub fn pending_capture_validation_display_ids(&self, actual: &DisplayTopology) -> Vec<u32> {
        let actual_outputs: Vec<&DisplayDescriptor> = actual.displays.iter().collect();
        let mut ids = Vec::new();
        if let Some(report) = self.pending_display_mapping_report.as_ref() {
            let provisionals: Vec<&DisplayDescriptor> = report
                .entries
                .iter()
                .filter_map(|entry| entry.applied.as_ref())
                .collect();
            let assignment = Self::assign_outputs_one_to_one(&provisionals, &actual_outputs, false);
            for actual_index in assignment.into_iter().flatten() {
                if let Some(display) = actual.displays.get(actual_index)
                    && !ids.contains(&display.display_id)
                {
                    ids.push(display.display_id);
                }
            }
            return ids;
        }
        if let Some(validation) = self.pending_capture_validation.as_ref() {
            let provisionals: Vec<&DisplayDescriptor> = validation.expected.iter().collect();
            let assignment = Self::assign_outputs_one_to_one(&provisionals, &actual_outputs, false);
            for actual_index in assignment.into_iter().flatten() {
                if let Some(display) = actual.displays.get(actual_index)
                    && !ids.contains(&display.display_id)
                {
                    ids.push(display.display_id);
                }
            }
        }
        ids
    }

    /// Replaces provisional descriptors with the actual OS generation and recomputes each result.
    ///
    /// Each provisional descriptor is matched one-to-one with a distinct output in `actual` by
    /// display ID and virtual/physical type, or for physical descriptors by device name/id, so
    /// one actual output cannot confirm two entries. Matches recompute `Exact` only when every
    /// requested mode and layout field matches, otherwise `Degraded`. Entries whose output
    /// disappeared become `Failed`; entries without an applied descriptor are left untouched.
    pub fn revalidate_pending_display_mapping(&mut self, actual: &DisplayTopology) {
        let _ = self.revalidate_pending_display_mapping_internal(actual, |_| Ok(()), false);
    }

    /// Compatibility entry for tests which only need report revalidation.
    /// Production hosts use [`Self::try_revalidate_pending_display_mapping_with_capture`] to obtain
    /// the filtered topology and propagate standalone command failures.
    pub fn revalidate_pending_display_mapping_with_capture<F>(
        &mut self,
        actual: &DisplayTopology,
        ensure_capturable: F,
    ) where
        F: FnMut(u32) -> Result<(), String>,
    {
        let _ = self.try_revalidate_pending_display_mapping_with_capture(actual, ensure_capturable);
    }

    /// Returns whether `display` is an owned virtual output whose removal was requested but not
    /// yet confirmed by the driver or by the output disappearing from a complete OS snapshot.
    ///
    /// Such outputs stay in the controller's ownership bookkeeping for lifecycle purposes but are
    /// never part of a revalidated advertised topology.
    fn is_removal_pending_output(&self, display: &DisplayDescriptor) -> bool {
        display.is_virtual_idd
            && matches!(
                self.idd_ownership.get(&display.display_id),
                Some(IddOwnershipState::RemovalPending)
            )
    }

    /// Revalidates an IDD-changing command and returns only outputs which passed capture binding.
    ///
    /// The callback must acquire the same capture resource used by video tracks. For reconciliation,
    /// a failed bind fails only that report entry and clears its applied descriptor. Standalone
    /// create/resize commands fail on an absent or uncapturable target; legacy matching degrades
    /// individual outputs but fails when no non-sandbox output remains. In every case the returned
    /// topology excludes failed, deliberately removed, removal-pending and pending-cleanup outputs.
    pub fn try_revalidate_pending_display_mapping_with_capture<F>(
        &mut self,
        actual: &DisplayTopology,
        ensure_capturable: F,
    ) -> Result<DisplayTopology, VirtualDisplayError>
    where
        F: FnMut(u32) -> Result<(), String>,
    {
        self.revalidate_pending_display_mapping_internal(actual, ensure_capturable, true)
    }

    /// Shared revalidation implementation; `capture_verified` is true only when the caller
    /// supplied the real capture bind used by production tracks.
    fn revalidate_pending_display_mapping_internal<F>(
        &mut self,
        actual: &DisplayTopology,
        mut ensure_capturable: F,
        capture_verified: bool,
    ) -> Result<DisplayTopology, VirtualDisplayError>
    where
        F: FnMut(u32) -> Result<(), String>,
    {
        let Some(mut report) = self.pending_display_mapping_report.take() else {
            return self.revalidate_unreported_outputs_with_capture(
                actual,
                ensure_capturable,
                capture_verified,
            );
        };
        let provisionals: Vec<&DisplayDescriptor> = report
            .entries
            .iter()
            .filter_map(|entry| entry.applied.as_ref())
            .collect();
        let actual_outputs: Vec<&DisplayDescriptor> = actual.displays.iter().collect();
        let assignment = Self::assign_outputs_one_to_one(&provisionals, &actual_outputs, false);
        let mut applied_index = 0usize;
        let mut failed_outputs = BTreeSet::new();
        for entry in &mut report.entries {
            let Some(provisional) = entry.applied.take() else {
                continue;
            };
            let matched_actual = assignment
                .get(applied_index)
                .copied()
                .flatten()
                .and_then(|actual_index| actual.displays.get(actual_index))
                .cloned();
            applied_index += 1;
            let Some(current) = matched_actual else {
                entry.status = DisplayMappingStatus::Failed;
                entry.detail = format!(
                    "{}; host output {} was absent after OS topology re-enumeration",
                    entry.detail, provisional.display_id
                );
                continue;
            };
            let capture_result = ensure_capturable(current.display_id);
            self.update_capture_ownership(&current, &capture_result, capture_verified);
            if let Err(err) = capture_result {
                entry.status = DisplayMappingStatus::Failed;
                entry.applied = None;
                entry.detail = format!(
                    "{}; host output {} was enumerated but capture binding failed: {err}",
                    entry.detail, current.display_id
                );
                failed_outputs.insert(current.display_id);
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
        self.pending_display_mapping_report = Some(report);
        let mut validated = actual.clone();
        validated.displays.retain(|display| {
            !failed_outputs.contains(&display.display_id)
                && !self.pending_idd_cleanup.contains_key(&display.display_id)
                && !self.is_removal_pending_output(display)
        });
        Ok(validated)
    }

    /// Validates outputs affected by standalone and legacy commands which have no mapping report.
    fn revalidate_unreported_outputs_with_capture<F>(
        &mut self,
        actual: &DisplayTopology,
        mut ensure_capturable: F,
        capture_verified: bool,
    ) -> Result<DisplayTopology, VirtualDisplayError>
    where
        F: FnMut(u32) -> Result<(), String>,
    {
        let Some(validation) = self.pending_capture_validation.take() else {
            let mut validated = actual.clone();
            validated.displays.retain(|display| {
                !self.pending_idd_cleanup.contains_key(&display.display_id)
                    && !self.is_removal_pending_output(display)
            });
            return Ok(validated);
        };
        let provisionals: Vec<&DisplayDescriptor> = validation.expected.iter().collect();
        let actual_outputs: Vec<&DisplayDescriptor> = actual.displays.iter().collect();
        let assignment = Self::assign_outputs_one_to_one(&provisionals, &actual_outputs, false);
        let mut failed_outputs = validation.removed.clone();
        let mut failed_creates = Vec::new();
        let mut first_error = None;

        for (index, provisional) in validation.expected.iter().enumerate() {
            let matched_actual = assignment
                .get(index)
                .copied()
                .flatten()
                .and_then(|actual_index| actual.displays.get(actual_index))
                .cloned();
            let Some(current) = matched_actual else {
                let detail = format!(
                    "host output {} was absent after OS topology re-enumeration",
                    provisional.display_id
                );
                failed_outputs.insert(provisional.display_id);
                if validation.created.contains(&provisional.display_id) {
                    failed_creates.push(provisional.display_id);
                }
                if validation.strict && first_error.is_none() {
                    first_error = Some(detail);
                }
                continue;
            };

            let capture_result = ensure_capturable(current.display_id);
            self.update_capture_ownership(&current, &capture_result, capture_verified);
            if let Err(err) = capture_result {
                let detail = format!(
                    "host output {} was enumerated but capture binding failed: {err}",
                    current.display_id
                );
                failed_outputs.insert(current.display_id);
                if validation.created.contains(&provisional.display_id) {
                    failed_creates.push(provisional.display_id);
                }
                if validation.strict && first_error.is_none() {
                    first_error = Some(detail);
                }
            }
        }

        failed_creates.sort_unstable();
        failed_creates.dedup();
        for display_id in failed_creates {
            self.remove_unusable_created_display(display_id);
        }

        let mut validated = actual.clone();
        validated.displays.retain(|display| {
            !failed_outputs.contains(&display.display_id)
                && !self.pending_idd_cleanup.contains_key(&display.display_id)
                && !self.is_removal_pending_output(display)
        });
        if let Some(detail) = first_error {
            return Err(VirtualDisplayError::DriverIo(detail));
        }
        if validation.require_non_empty
            && !validated
                .displays
                .iter()
                .any(|display| !display.is_seamless_sandbox)
        {
            return Err(VirtualDisplayError::DriverIo(
                "no capturable non-sandbox host output remains after display matching".into(),
            ));
        }
        Ok(validated)
    }

    /// Advances confirmed ownership only after the real capture callback has run.
    fn update_capture_ownership(
        &mut self,
        current: &DisplayDescriptor,
        capture_result: &Result<(), String>,
        capture_verified: bool,
    ) {
        if current.is_virtual_idd
            && let Some(state) = self.idd_ownership.get_mut(&current.display_id)
            && !matches!(*state, IddOwnershipState::RemovalPending)
        {
            *state = match (capture_result, capture_verified) {
                (Ok(()), true) => IddOwnershipState::Capturable,
                (Err(_), true) => IddOwnershipState::Appeared,
                (_, false) => match *state {
                    IddOwnershipState::Capturable => IddOwnershipState::Capturable,
                    _ => IddOwnershipState::Appeared,
                },
            };
        }
    }

    /// Best-effort immediate removal for a confirmed create whose output cannot be streamed.
    fn remove_unusable_created_display(&mut self, display_id: u32) {
        self.topology
            .displays
            .retain(|display| display.display_id != display_id);
        self.idd_identities.remove(&display_id);
        self.unconfirmed_resize_modes.remove(&display_id);
        let outcome = self.remove_owned_idd_display(display_id);
        if IddCommandPhase::from_outcome(&outcome) == IddCommandPhase::Confirmed {
            self.idd_ownership.remove(&display_id);
            self.pending_idd_cleanup.remove(&display_id);
        } else {
            self.mark_removal_pending(display_id);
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
                || (self.dry_run && self.idd_ownership.contains_key(&display.display_id))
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
    /// display ID, `NotVirtualDisplay` when removing a physical monitor, `DriverIo` when the
    /// IDD driver does not confirm a create command, and `UnconfirmedResize` when an IDD resize
    /// is not confirmed (topology and ownership are unchanged and an unconfirmed-resize marker
    /// is recorded).
    pub fn apply_command(
        &mut self,
        cmd: VirtualDisplayCommand,
    ) -> Result<DisplayTopology, VirtualDisplayError> {
        self.pending_capture_validation = None;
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
                let descriptor = self.create_virtual_monitor_internal(
                    width,
                    height,
                    refresh_hz,
                    dpi_scale_percent,
                    hdr,
                    for_seamless_sandbox,
                )?;
                self.pending_capture_validation = Some(PendingCaptureValidation {
                    expected: vec![descriptor.clone()],
                    strict: true,
                    created: BTreeSet::from([descriptor.display_id]),
                    require_non_empty: true,
                    ..Default::default()
                });
            }
            VirtualDisplayCommand::ResizeMonitor {
                display_id,
                width,
                height,
                refresh_hz,
                dpi_scale_percent,
            } => {
                Self::validate_geometry(width, height, refresh_hz)?;
                let Some(idx) = self
                    .topology
                    .displays
                    .iter()
                    .position(|d| d.display_id == display_id)
                else {
                    // Session ownership is independent of the advertised validated topology: an
                    // owned output withheld by a temporary capture-binding failure still resolves
                    // through the owned lease path instead of failing as DisplayNotFound.
                    if !self.owns_virtual_display(display_id) {
                        return Err(VirtualDisplayError::DisplayNotFound(display_id));
                    }
                    let clamped_dpi = dpi_scale_percent.clamp(100, 400);
                    let outcome = self.resize_owned_idd_display(
                        display_id,
                        width,
                        height,
                        refresh_hz,
                        clamped_dpi,
                    );
                    let phase = IddCommandPhase::from_outcome(&outcome);
                    if phase != IddCommandPhase::Confirmed {
                        let reason = outcome
                            .unconfirmed_reason()
                            .unwrap_or("driver result rejected")
                            .to_string();
                        // Leave topology, ownership and pending validation untouched: the
                        // hidden output keeps its confirmed identity and no
                        // `pending_capture_validation.removed` evidence is fabricated. The
                        // marker lets the next OS refresh reconcile an applied mode.
                        warn!(
                            display_id,
                            phase = ?phase,
                            reason = %reason,
                            "IDD driver did not confirm resize of a session-owned display hidden from the advertised topology; keeping the last confirmed output state"
                        );
                        self.unconfirmed_resize_modes.insert(display_id);
                        return Err(VirtualDisplayError::UnconfirmedResize { phase, reason });
                    }
                    self.unconfirmed_resize_modes.remove(&display_id);
                    // Confirmed hidden resize keeps the hidden output withheld from this
                    // command's validated snapshot; `removed` filters advertising only and
                    // establishes no removal evidence.
                    self.pending_capture_validation = Some(PendingCaptureValidation {
                        removed: BTreeSet::from([display_id]),
                        ..Default::default()
                    });
                    info!(
                        display_id,
                        width,
                        height,
                        refresh_hz,
                        "resized hidden session-owned IDD virtual display"
                    );
                    return Ok(self.topology.clone());
                };

                // Virtual outputs resize through the IDD control pipe; physical outputs
                // negotiate a Win32 mode instead.
                let is_virtual = self.topology.displays[idx].is_virtual_idd;
                if is_virtual && !self.owns_virtual_display(display_id) {
                    return Err(VirtualDisplayError::NotOwnedVirtualDisplay(display_id));
                }
                let mut capture_validation = PendingCaptureValidation {
                    strict: true,
                    require_non_empty: true,
                    ..Default::default()
                };
                if is_virtual {
                    let clamped_dpi = dpi_scale_percent.clamp(100, 400);
                    let outcome = self.resize_owned_idd_display(
                        display_id,
                        width,
                        height,
                        refresh_hz,
                        clamped_dpi,
                    );
                    let phase = IddCommandPhase::from_outcome(&outcome);
                    if phase != IddCommandPhase::Confirmed {
                        let reason = outcome
                            .unconfirmed_reason()
                            .unwrap_or("driver result rejected")
                            .to_string();
                        // Leave topology, ownership and pending validation untouched: the output
                        // stays in the topology with its last confirmed mode and no
                        // `pending_capture_validation.removed` evidence is written. The marker
                        // lets the next OS refresh reconcile a mode the driver already applied.
                        warn!(
                            display_id,
                            phase = ?phase,
                            reason = %reason,
                            "IDD driver did not confirm resize; keeping the last confirmed output state"
                        );
                        self.unconfirmed_resize_modes.insert(display_id);
                        return Err(VirtualDisplayError::UnconfirmedResize { phase, reason });
                    }
                    self.unconfirmed_resize_modes.remove(&display_id);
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
                    )?;
                    self.reflow_non_sandbox_virtual_displays();
                }
                if let Some(display) = self.topology.displays.get(idx) {
                    capture_validation.expected.push(display.clone());
                }
                self.pending_capture_validation = Some(capture_validation);
            }
            VirtualDisplayCommand::RemoveMonitor { display_id } => {
                if let Some(idx) = self
                    .topology
                    .displays
                    .iter()
                    .position(|d| d.display_id == display_id)
                {
                    if !self.topology.displays[idx].is_virtual_idd {
                        return Err(VirtualDisplayError::NotVirtualDisplay(display_id));
                    }
                    if !self.owns_virtual_display(display_id) {
                        return Err(VirtualDisplayError::NotOwnedVirtualDisplay(display_id));
                    }
                    self.topology.displays.remove(idx);
                } else if !self.owns_virtual_display(display_id) {
                    // Unknown, pre-existing virtual and physical IDs remain absent from the
                    // advertised topology. Only an owned ID withheld by the validated view is
                    // still resolved through the owned lease path.
                    return Err(VirtualDisplayError::DisplayNotFound(display_id));
                }

                self.unconfirmed_resize_modes.remove(&display_id);
                let outcome = self.remove_owned_idd_display(display_id);
                let phase = IddCommandPhase::from_outcome(&outcome);
                if phase == IddCommandPhase::Confirmed {
                    self.idd_ownership.remove(&display_id);
                } else {
                    let reason = outcome
                        .unconfirmed_reason()
                        .unwrap_or("driver result rejected");
                    self.mark_removal_pending(display_id);
                    warn!(
                        display_id,
                        phase = ?phase,
                        reason = %reason,
                        "IDD remove command was not confirmed; keeping ownership removal-pending until confirmation or actual disappearance"
                    );
                }
                self.reflow_non_sandbox_virtual_displays();
                self.pending_capture_validation = Some(PendingCaptureValidation {
                    removed: BTreeSet::from([display_id]),
                    ..Default::default()
                });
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
                let mut capture_validation = PendingCaptureValidation {
                    require_non_empty: !specs.is_empty(),
                    ..Default::default()
                };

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
                            if !self.owns_virtual_display(disp_id) {
                                // Legacy matching has no per-display report channel. Keep the
                                // pre-existing mode and report the ownership degradation here.
                                warn!(
                                    display_id = disp_id,
                                    requested_width = spec.width,
                                    requested_height = spec.height,
                                    requested_refresh_hz = spec.refresh_hz,
                                    "legacy display match skipped resize of a virtual display not owned by this session"
                                );
                            } else {
                                let clamped_dpi = spec.dpi_scale_percent.clamp(100, 400);
                                let outcome = self.resize_owned_idd_display(
                                    disp_id,
                                    spec.width,
                                    spec.height,
                                    spec.refresh_hz,
                                    clamped_dpi,
                                );
                                let phase = IddCommandPhase::from_outcome(&outcome);
                                if phase == IddCommandPhase::Confirmed {
                                    let disp = &mut self.topology.displays[idx];
                                    disp.width = spec.width;
                                    disp.height = spec.height;
                                    disp.refresh_hz = spec.refresh_hz;
                                    disp.dpi_scale_percent = clamped_dpi;
                                    self.unconfirmed_resize_modes.remove(&disp_id);
                                } else {
                                    let reason = outcome
                                        .unconfirmed_reason()
                                        .unwrap_or("driver result rejected");
                                    self.unconfirmed_resize_modes.insert(disp_id);
                                    warn!(
                                        display_id = disp_id,
                                        phase = ?phase,
                                        reason = %reason,
                                        "legacy display match did not receive IDD resize confirmation; keeping previous descriptor"
                                    );
                                }
                            }
                        } else if let Err(error) = self.resize_physical_display_at_index(
                            idx,
                            spec.width,
                            spec.height,
                            spec.refresh_hz,
                            spec.dpi_scale_percent,
                        ) {
                            warn!(
                                display_id = self.topology.displays[idx].display_id,
                                device = %self.topology.displays[idx].name,
                                requested_width = spec.width,
                                requested_height = spec.height,
                                requested_refresh_hz = spec.refresh_hz,
                                "legacy display match refused physical mode change: {error}"
                            );
                        }
                    } else {
                        // No host output is available for this client screen. Ask IDD for its mode.
                        match self.create_virtual_monitor_internal(
                            spec.width,
                            spec.height,
                            spec.refresh_hz,
                            spec.dpi_scale_percent,
                            false,
                            false,
                        ) {
                            Ok(descriptor) => {
                                capture_validation.created.insert(descriptor.display_id);
                                capture_validation.expected.push(descriptor);
                            }
                            Err(err) => {
                                // Preserve legacy best-effort behavior, but never advertise a
                                // monitor whose driver create command failed.
                                warn!(
                                    display_index = spec.display_index,
                                    "legacy MatchClientDisplays could not create IDD monitor: {err}"
                                );
                            }
                        }
                    }
                    if let Some(&idx) = existing_non_sandbox.get(slot)
                        && let Some(display) = self.topology.displays.get(idx)
                    {
                        capture_validation.expected.push(display.clone());
                    }
                }

                // Remove excess virtual non-sandbox displays if client requested fewer monitors than
                // previously plugged virtual monitors (physical displays are never removed).
                if specs.len() < existing_non_sandbox.len() && !specs.is_empty() {
                    let excess_virtual_ids: Vec<u32> = existing_non_sandbox[specs.len()..]
                        .iter()
                        .filter_map(|&idx| {
                            let d = &self.topology.displays[idx];
                            (d.is_virtual_idd && self.idd_ownership.contains_key(&d.display_id))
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
                            self.unconfirmed_resize_modes.remove(&vid);
                            capture_validation.removed.insert(vid);
                            let outcome = self.remove_owned_idd_display(vid);
                            let phase = IddCommandPhase::from_outcome(&outcome);
                            if phase == IddCommandPhase::Confirmed {
                                self.idd_ownership.remove(&vid);
                            } else {
                                let reason = outcome
                                    .unconfirmed_reason()
                                    .unwrap_or("driver result rejected");
                                self.mark_removal_pending(vid);
                                warn!(
                                    display_id = vid,
                                    phase = ?phase,
                                    reason = %reason,
                                    "IDD remove command was not confirmed while shrinking the legacy display match; keeping display tracked as removal pending"
                                );
                            }
                        }
                    }
                }

                self.reflow_non_sandbox_virtual_displays();
                self.pending_capture_validation = Some(capture_validation);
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
        #[cfg(windows)]
        if self.should_persist_idd_leases() {
            record_persisted_idd_lease(display_id, &self.idd_owner_token);
        }
        let outcome = self.notify_idd_driver(&serde_json::json!({
            "op": "create_owned",
            "owner_token": self.idd_owner_token,
            "display_id": display_id,
            "width": width,
            "height": height,
            "refresh_hz": refresh_hz,
            "dpi_scale_percent": descriptor.dpi_scale_percent,
            "hdr": hdr,
            "sandbox": for_seamless_sandbox,
        }));
        let phase = IddCommandPhase::from_outcome(&outcome);
        let reason = outcome
            .unconfirmed_reason()
            .unwrap_or("driver result rejected");
        if phase != IddCommandPhase::Confirmed {
            // Validation/open failures with a stable pre-execution error need no cleanup. All
            // execution-stage rejections and unknown write results may have created a monitor.
            if phase == IddCommandPhase::NotSent || outcome.is_pre_execution_rejection() {
                #[cfg(windows)]
                if self.should_persist_idd_leases() {
                    remove_persisted_idd_lease(display_id, &self.idd_owner_token);
                }
            } else {
                self.pending_idd_cleanup
                    .insert(display_id, PendingIddCleanup::default());
            }
            // An unconfirmed create must not establish session ownership. The ID is still consumed
            // so a retry cannot collide with a monitor the driver may have created.
            self.next_virtual_id += 1;
            warn!(
                display_id,
                width,
                height,
                refresh_hz,
                phase = ?phase,
                reason = %reason,
                "refusing to advertise an unconfirmed IDD virtual display; no session ownership was recorded"
            );
            return Err(VirtualDisplayError::DriverIo(format!(
                "IDD driver did not confirm create command for display {display_id} ({phase:?}): {reason}"
            )));
        }

        info!(
            display_id,
            width,
            height,
            refresh_hz,
            sandbox = for_seamless_sandbox,
            "IDD create command confirmed; OS arrival unverified"
        );
        self.next_virtual_id += 1;
        self.topology.displays.push(descriptor.clone());
        self.idd_ownership
            .insert(display_id, IddOwnershipState::Confirmed);
        Ok(descriptor)
    }

    /// Resizes the physical output at `idx` by negotiating a Win32 mode.
    ///
    /// Before any snapshot or mode change, the output must pass the host's positive physical
    /// identity gate. This gate protects the `ChangeDisplaySettingsExW` path, which bypasses the
    /// IDD driver's lease authorization; it does not mean the driver lease itself is weaker. IDD
    /// outputs remain protected by their driver lease on the IDD path and are refused here because
    /// this path verifies no lease. Snapshots the original mode first (once per device per
    /// session). In dry-run mode only the descriptor is updated. On Windows the requested mode is
    /// negotiated against the EDID; if the panel rejects it, the descriptor keeps the OS's current
    /// resolution and refresh rate and leaves the DPI scale unchanged. Returns
    /// [`VirtualDisplayError::PhysicalIdentityUnverified`] without touching the mode when the
    /// output cannot be positively identified as physical or when the original mode snapshot
    /// cannot be saved for restore.
    fn resize_physical_display_at_index(
        &mut self,
        idx: usize,
        width: u32,
        height: u32,
        refresh_hz: u16,
        dpi_scale_percent: u16,
    ) -> Result<(), VirtualDisplayError> {
        let display_id = self.topology.displays[idx].display_id;
        let clamped_dpi = dpi_scale_percent.clamp(100, 400);
        let fallback_tuple = {
            let d = &self.topology.displays[idx];
            (d.width, d.height, d.refresh_hz)
        };
        let device_name = self.topology.displays[idx].name.clone();
        if self.dry_run {
            self.mode_restore_guard
                .snapshot_original_if_needed(&device_name, fallback_tuple);
            let disp = &mut self.topology.displays[idx];
            disp.width = width;
            disp.height = height;
            disp.refresh_hz = refresh_hz;
            disp.dpi_scale_percent = clamped_dpi;
            return Ok(());
        }

        #[cfg(windows)]
        {
            let identity =
                crate::capture_dxgi_wgc::windows_dxgi::classify_gdi_display_device(&device_name);
            if !identity.is_physical() {
                warn!(
                    display_id,
                    device = %device_name,
                    reason = %identity.detail(),
                    "refusing physical display mode change without positive physical identity proof"
                );
                return Err(VirtualDisplayError::PhysicalIdentityUnverified(format!(
                    "display {display_id} ({device_name}): {}",
                    identity.detail()
                )));
            }
            if !self
                .mode_restore_guard
                .snapshot_original_if_needed(&device_name, fallback_tuple)
            {
                warn!(
                    display_id,
                    device = %device_name,
                    "refusing physical display mode change because the original physical mode snapshot could not be saved"
                );
                return Err(VirtualDisplayError::PhysicalIdentityUnverified(format!(
                    "display {display_id} ({device_name}): original physical mode snapshot unavailable"
                )));
            }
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
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let _ = (display_id, fallback_tuple);
            Ok(())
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

    /// Returns whether this controller confirmed the create of `display_id` and still owns it.
    fn owns_virtual_display(&self, display_id: u32) -> bool {
        self.idd_ownership.contains_key(&display_id)
    }

    /// Returns whether `display_id` is still session-owned, including displays whose removal is
    /// tracked as `RemovalPending` awaiting driver confirmation or OS disappearance.
    ///
    /// This ownership knowledge is independent of the advertised validated topology, which may
    /// temporarily withhold an owned output after a capture-binding failure.
    pub fn owns_display(&self, display_id: u32) -> bool {
        self.owns_virtual_display(display_id)
    }

    /// Returns all session-owned IDD display IDs, including outputs withheld from the advertised
    /// topology and `RemovalPending` displays.
    pub fn session_owned_display_ids(&self) -> BTreeSet<u32> {
        self.idd_ownership.keys().copied().collect()
    }

    /// Test-only: records IDD control payloads for engine-level assertions.
    #[cfg(test)]
    pub(crate) fn install_command_log(
        &mut self,
        log: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    ) {
        self.command_log = Some(log);
    }

    /// Test-support hook: forces the next IDD command outcomes before the dry-run simulation.
    ///
    /// Available in unit tests and debug builds so host crates can exercise unconfirmed-driver
    /// paths without a live IDD pipe; release builds do not compile this hook.
    #[cfg(any(test, debug_assertions))]
    #[doc(hidden)]
    pub fn push_forced_idd_outcome(&mut self, outcome: IddCommandOutcome) {
        self.forced_idd_outcomes.push_back(outcome);
    }

    /// Marks an owned display as waiting for a confirmed removal or actual disappearance.
    fn mark_removal_pending(&mut self, display_id: u32) {
        if let Some(state) = self.idd_ownership.get_mut(&display_id) {
            *state = IddOwnershipState::RemovalPending;
        }
    }

    /// Records one driver outcome for `op` on `display_id` and returns whether it was confirmed.
    ///
    /// Only a matching `Applied` response updates or removes the stored OS identity. A legacy
    /// write-only pipe (`AcceptedUnverified`) or a write without a validated confirmation
    /// (`WrittenUnverified`) clears the stale identity and is never confirmed. `NotSent` leaves the
    /// previous identity untouched. A rejected resize/remove may have replaced the arrival during
    /// rollback, so its old target identity is always discarded.
    fn record_idd_command_outcome(
        &mut self,
        op: &str,
        display_id: u32,
        outcome: IddCommandOutcome,
    ) -> bool {
        match outcome {
            IddCommandOutcome::Applied(response) => {
                if matches!(op, "remove" | "remove_owned") {
                    self.idd_identities.remove(&display_id);
                } else if response.has_os_identity {
                    self.idd_identities.insert(display_id, response);
                } else {
                    self.idd_identities.remove(&display_id);
                }
                true
            }
            IddCommandOutcome::AcceptedUnverified | IddCommandOutcome::WrittenUnverified(_) => {
                // Unconfirmed: the driver may already have acted, so no identity can be trusted.
                self.idd_identities.remove(&display_id);
                false
            }
            IddCommandOutcome::Rejected(_) => {
                if matches!(op, "resize" | "resize_owned" | "remove" | "remove_owned") {
                    self.idd_identities.remove(&display_id);
                }
                false
            }
            IddCommandOutcome::NotSent(_) => false,
        }
    }

    /// Resizes only a display carrying this controller's driver-verifiable session lease.
    fn resize_owned_idd_display(
        &mut self,
        display_id: u32,
        width: u32,
        height: u32,
        refresh_hz: u16,
        dpi_scale_percent: u16,
    ) -> IddCommandOutcome {
        self.notify_idd_driver(&serde_json::json!({
            "op": "resize_owned",
            "owner_token": self.idd_owner_token,
            "display_id": display_id,
            "width": width,
            "height": height,
            "refresh_hz": refresh_hz,
            "dpi_scale_percent": dpi_scale_percent,
        }))
    }

    /// Returns whether persisted IDD lease ledger reads/writes should occur for this controller.
    ///
    /// Disabled outside Windows, in dry-run mode, and inside unit tests so tests never touch the
    /// user's `%LOCALAPPDATA%` or `%ProgramData%` ledger.
    #[cfg(windows)]
    fn should_persist_idd_leases(&self) -> bool {
        !self.dry_run && !cfg!(test)
    }

    /// Removes only a display carrying this controller's driver-verifiable session lease.
    fn remove_owned_idd_display(&mut self, display_id: u32) -> IddCommandOutcome {
        let outcome = self.notify_idd_driver(&serde_json::json!({
            "op": "remove_owned",
            "owner_token": self.idd_owner_token,
            "display_id": display_id,
        }));
        #[cfg(windows)]
        if self.should_persist_idd_leases() && is_idd_lease_released_outcome(&outcome) {
            remove_persisted_idd_lease(display_id, &self.idd_owner_token);
        }
        outcome
    }

    /// Sends one JSON command to the IDD control pipe, records the driver's answer, and returns
    /// the classified outcome.
    ///
    /// In dry-run mode the command is simulated as a matching `Applied` result. The command is
    /// confirmed only when `send_command` returns a matching `ok = true` result. Any
    /// unconfirmed outcome logs a warning and is never treated as applied.
    fn notify_idd_driver(&mut self, payload: &serde_json::Value) -> IddCommandOutcome {
        #[cfg(test)]
        if let Some(log) = &self.command_log
            && let Ok(mut entries) = log.lock()
        {
            entries.push(payload.clone());
        }
        let display_id = payload
            .get("display_id")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_default() as u32;
        let op = payload
            .get("op")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        #[cfg(any(test, debug_assertions))]
        if let Some(outcome) = self.forced_idd_outcomes.pop_front() {
            let confirmed = self.record_idd_command_outcome(&op, display_id, outcome.clone());
            if !confirmed {
                warn!(
                    display_id,
                    "PrismaDesk IDD command was not confirmed: {}",
                    outcome
                        .unconfirmed_reason()
                        .unwrap_or("forced unconfirmed test outcome")
                );
            }
            return outcome;
        }
        if self.dry_run {
            let outcome = IddCommandOutcome::Applied(IddControlResponse {
                op: op.clone(),
                display_id,
                ok: true,
                ..Default::default()
            });
            let _ = self.record_idd_command_outcome(&op, display_id, outcome.clone());
            return outcome;
        }
        // Client reconciliation IDs and standalone commands are not pipe correlation IDs: every
        // driver command gets its own non-zero ID so stale replies cannot be accepted.
        let request_id = self.allocate_idd_command_request_id();
        let outcome = send_command(&self.idd_pipe_path, request_id, payload);
        let confirmed = self.record_idd_command_outcome(&op, display_id, outcome.clone());
        if !confirmed {
            warn!(
                pipe = %self.idd_pipe_path,
                display_id,
                request_id,
                "PrismaDesk IDD command was not confirmed: {}",
                outcome
                    .unconfirmed_reason()
                    .unwrap_or("driver result rejected")
            );
        }
        outcome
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
        if let Err(error) = self.resize_physical_display_at_index(
            index,
            requested.width,
            requested.height,
            requested.refresh_hz,
            requested.dpi_scale_percent,
        ) {
            return PhysicalModeAttempt {
                actual: current.clone(),
                exact_mode: false,
                detail: error.to_string(),
            };
        }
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

        if !self.owns_virtual_display(current.display_id) {
            return Err(format!(
                "virtual host display {} is not owned by this session; refusing to resize it",
                current.display_id
            ));
        }

        let outcome = self.resize_owned_idd_display(
            current.display_id,
            requested.width,
            requested.height,
            requested.refresh_hz,
            requested.dpi_scale_percent,
        );
        let phase = IddCommandPhase::from_outcome(&outcome);
        if phase != IddCommandPhase::Confirmed {
            let reason = outcome
                .unconfirmed_reason()
                .unwrap_or("driver result rejected");
            self.unconfirmed_resize_modes.insert(current.display_id);
            warn!(
                display_id = current.display_id,
                phase = ?phase,
                reason = %reason,
                "IDD driver did not accept resize command while reconciling a virtual display"
            );
            return Err(format!(
                "IDD driver did not accept resize command for display {} ({phase:?}): {reason}",
                current.display_id
            ));
        }

        let display = &mut self.topology.displays[index];
        display.width = requested.width;
        display.height = requested.height;
        display.refresh_hz = requested.refresh_hz;
        display.dpi_scale_percent = requested.dpi_scale_percent;
        self.unconfirmed_resize_modes.remove(&current.display_id);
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
        if !self.owns_virtual_display(display_id) {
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
        self.unconfirmed_resize_modes.remove(&display_id);
        let outcome = self.remove_owned_idd_display(display_id);
        let phase = IddCommandPhase::from_outcome(&outcome);
        if phase == IddCommandPhase::Confirmed {
            self.idd_ownership.remove(&display_id);
        } else {
            let reason = outcome
                .unconfirmed_reason()
                .unwrap_or("driver result rejected");
            self.mark_removal_pending(display_id);
            warn!(
                display_id,
                phase = ?phase,
                reason = %reason,
                "IDD remove command failed after shrinking the requested topology; keeping display tracked as removal pending"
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
    /// Confirmed ownership and unconfirmed-create cleanup are tracked separately; both use IDs newly
    /// allocated by this controller, so virtual displays present in the initial topology are never
    /// touched. A failed confirmed-ownership remove is logged and stays tracked for a later retry.
    /// Calling this repeatedly is safe: confirmed ownership removals and attempted pending-create
    /// cleanups are not sent again. Pending cleanup records are released by real OS absence.
    pub fn shutdown(&mut self) {
        if self.idd_ownership.is_empty() && self.pending_idd_cleanup.is_empty() {
            return;
        }
        let display_ids: Vec<u32> = self.idd_ownership.keys().copied().collect();
        for display_id in display_ids.into_iter().rev() {
            if !self.owns_virtual_display(display_id) {
                continue;
            }
            self.topology
                .displays
                .retain(|display| !(display.display_id == display_id && display.is_virtual_idd));
            self.idd_identities.remove(&display_id);
            self.unconfirmed_resize_modes.remove(&display_id);
            let outcome = self.remove_owned_idd_display(display_id);
            let phase = IddCommandPhase::from_outcome(&outcome);
            if phase == IddCommandPhase::Confirmed {
                self.idd_ownership.remove(&display_id);
                info!(
                    display_id,
                    "unloaded session IDD virtual display on controller teardown"
                );
            } else {
                let reason = outcome
                    .unconfirmed_reason()
                    .unwrap_or("driver result rejected");
                self.mark_removal_pending(display_id);
                warn!(
                    display_id,
                    phase = ?phase,
                    reason = %reason,
                    "IDD remove command was not confirmed during controller teardown; ownership remains removal pending"
                );
            }
        }

        // Cleanup responsibility is deliberately separate from confirmed ownership. Each uncertain
        // create gets exactly one exact-ID remove attempt across explicit shutdown and Drop. A later
        // real topology commit without that ID releases the record; an unconfirmed remove never
        // becomes ownership and never causes a pre-existing display to be removed.
        let cleanup_ids: Vec<u32> = self.pending_idd_cleanup.keys().copied().collect();
        for display_id in cleanup_ids.into_iter().rev() {
            let Some(cleanup) = self.pending_idd_cleanup.get_mut(&display_id) else {
                continue;
            };
            if cleanup.remove_attempted {
                continue;
            }
            cleanup.remove_attempted = true;
            self.topology
                .displays
                .retain(|display| display.display_id != display_id);
            self.idd_identities.remove(&display_id);
            self.unconfirmed_resize_modes.remove(&display_id);
            let outcome = self.remove_owned_idd_display(display_id);
            let phase = IddCommandPhase::from_outcome(&outcome);
            if phase == IddCommandPhase::Confirmed {
                info!(
                    display_id,
                    "removed unconfirmed session IDD create; awaiting OS re-enumeration"
                );
            } else {
                warn!(
                    display_id,
                    phase = ?phase,
                    "best-effort remove for unconfirmed IDD create was not confirmed; awaiting OS re-enumeration"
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

    #[repr(C)]
    struct DisplayConfigSourceDpiScaleGet {
        header: windows::Win32::Devices::Display::DISPLAYCONFIG_DEVICE_INFO_HEADER,
        min_scale_rel: i32,
        cur_scale_rel: i32,
        max_scale_rel: i32,
    }

    #[repr(C)]
    struct DisplayConfigSourceDpiScaleSet {
        header: windows::Win32::Devices::Display::DISPLAYCONFIG_DEVICE_INFO_HEADER,
        scale_rel: i32,
    }

    /// Queries active CCD paths and mode info arrays using `QDC_ONLY_ACTIVE_PATHS`.
    fn query_active_display_config() -> Result<
        (
            Vec<windows::Win32::Devices::Display::DISPLAYCONFIG_PATH_INFO>,
            Vec<windows::Win32::Devices::Display::DISPLAYCONFIG_MODE_INFO>,
        ),
        String,
    > {
        use windows::Win32::Devices::Display::{
            GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
        };
        use windows::Win32::Foundation::ERROR_SUCCESS;

        let mut path_count = 0_u32;
        let mut mode_count = 0_u32;
        // SAFETY: `path_count` and `mode_count` are valid out pointers.
        let size_err = unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
        };
        if size_err != ERROR_SUCCESS {
            return Err(format!(
                "GetDisplayConfigBufferSizes failed: {}",
                size_err.0
            ));
        }
        let mut paths = vec![Default::default(); path_count as usize];
        let mut modes = vec![Default::default(); mode_count as usize];
        // SAFETY: buffers match the queried capacities and remain live throughout the call.
        let query_err = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if query_err != ERROR_SUCCESS {
            return Err(format!("QueryDisplayConfig failed: {}", query_err.0));
        }
        paths.truncate(path_count as usize);
        modes.truncate(mode_count as usize);
        Ok((paths, modes))
    }

    /// Resolves the Win32 GDI device name (`\\.\DISPLAYx`) for one CCD path source.
    fn query_source_gdi_name(
        path: &windows::Win32::Devices::Display::DISPLAYCONFIG_PATH_INFO,
    ) -> Option<String> {
        use windows::Win32::Devices::Display::{
            DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
            DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo,
        };
        let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            ..Default::default()
        };
        // SAFETY: header type and size match `DISPLAYCONFIG_SOURCE_DEVICE_NAME`.
        let code = unsafe { DisplayConfigGetDeviceInfo(&mut source.header) };
        if code != 0 {
            return None;
        }
        let end = source
            .viewGdiDeviceName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(source.viewGdiDeviceName.len());
        Some(String::from_utf16_lossy(&source.viewGdiDeviceName[..end]))
    }

    /// Applies relative desktop coordinates in memory (deliberately omitting `SDC_SAVE_TO_DATABASE`
    /// so abnormal termination never persists temporary remote layouts).
    pub fn apply_desktop_positions(plans: &[super::DesktopPlacementPlan]) -> Result<usize, String> {
        use windows::Win32::Devices::Display::{
            DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, SDC_ALLOW_CHANGES, SDC_APPLY,
            SDC_USE_SUPPLIED_DISPLAY_CONFIG, SetDisplayConfig,
        };
        use windows::Win32::Foundation::POINTL;

        let (paths, mut modes) = query_active_display_config()?;
        let mut updated = 0usize;
        let mut active_mode_indices = std::collections::BTreeSet::new();
        let mut planned_mode_indices = std::collections::BTreeSet::new();
        for path in &paths {
            // SAFETY: `QueryDisplayConfig` populated `sourceInfo.Anonymous.modeInfoIdx` for
            // active paths returned by `QDC_ONLY_ACTIVE_PATHS`.
            let mode_idx = unsafe { path.sourceInfo.Anonymous.modeInfoIdx } as usize;
            let Some(mode) = modes.get_mut(mode_idx) else {
                continue;
            };
            if mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
                continue;
            }
            active_mode_indices.insert(mode_idx);
            let Some(gdi_name) = query_source_gdi_name(path) else {
                continue;
            };
            let Some(plan) = plans
                .iter()
                .find(|p| p.device_name.eq_ignore_ascii_case(&gdi_name))
            else {
                continue;
            };
            planned_mode_indices.insert(mode_idx);
            // SAFETY: `infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE` identifies `sourceMode`.
            let src = unsafe { &mut mode.Anonymous.sourceMode };
            if src.position.x != plan.x || src.position.y != plan.y {
                src.position = POINTL {
                    x: plan.x,
                    y: plan.y,
                };
                updated += 1;
            }
        }
        // Keep unscheduled active sources (e.g. a leftover IDD or excluded physical panel)
        // non-overlapping, non-origin-conflicting and edge-connected to the planned layout so
        // `SetDisplayConfig` never rejects the batch for gaps or corner-only contact.
        let planned_rects: Vec<(i32, i32, u32, u32)> = planned_mode_indices
            .iter()
            .filter_map(|&idx| {
                let mode = modes.get(idx)?;
                if mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
                    return None;
                }
                // SAFETY: checked `DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE`.
                let src = unsafe { &mode.Anonymous.sourceMode };
                Some((
                    src.position.x,
                    src.position.y,
                    src.width.max(1),
                    src.height.max(1),
                ))
            })
            .collect();
        let unscheduled_indices: Vec<usize> = active_mode_indices
            .iter()
            .copied()
            .filter(|idx| !planned_mode_indices.contains(idx))
            .collect();
        if !planned_rects.is_empty() && !unscheduled_indices.is_empty() {
            let mut extra_rects: Vec<(i32, i32, u32, u32)> = unscheduled_indices
                .iter()
                .map(|&idx| {
                    // SAFETY: `active_mode_indices` only contains `DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE`.
                    let src = unsafe { &modes[idx].Anonymous.sourceMode };
                    (
                        src.position.x,
                        src.position.y,
                        src.width.max(1),
                        src.height.max(1),
                    )
                })
                .collect();
            updated +=
                super::reconcile_unscheduled_source_positions(&planned_rects, &mut extra_rects);
            for (idx, rect) in unscheduled_indices.into_iter().zip(extra_rects) {
                // SAFETY: checked `DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE`.
                let src = unsafe { &mut modes[idx].Anonymous.sourceMode };
                src.position = POINTL {
                    x: rect.0,
                    y: rect.1,
                };
            }
        }
        if updated == 0 {
            return Ok(0);
        }
        // Windows requires exactly one active source origin at `(0, 0)`.
        let origin_count = active_mode_indices
            .iter()
            .filter(|&&idx| {
                // SAFETY: `active_mode_indices` only contains `DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE`.
                let pos = unsafe { modes[idx].Anonymous.sourceMode.position };
                pos.x == 0 && pos.y == 0
            })
            .count();
        if origin_count != 1 {
            tracing::warn!(
                origin_count,
                "skipping SetDisplayConfig because active display sources do not have exactly one origin at (0, 0)"
            );
            return Ok(0);
        }
        // SAFETY: `paths` and `modes` came directly from `QueryDisplayConfig` with only source
        // positions modified; `SDC_SAVE_TO_DATABASE` is intentionally omitted.
        let status = unsafe {
            SetDisplayConfig(
                Some(&paths),
                Some(&modes),
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
            )
        };
        if status != 0 {
            return Err(format!("SetDisplayConfig returned Win32 status {status}"));
        }
        Ok(updated)
    }

    /// Queries `(min_rel, cur_rel, max_rel)` DPI scaling steps for `device_name`.
    pub fn query_display_dpi_scale(device_name: &str) -> Option<(i32, i32, i32)> {
        use windows::Win32::Devices::Display::{
            DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_DEVICE_INFO_TYPE,
            DisplayConfigGetDeviceInfo,
        };
        let (paths, _) = query_active_display_config().ok()?;
        let path = paths.iter().find(|p| {
            query_source_gdi_name(p).is_some_and(|n| n.eq_ignore_ascii_case(device_name))
        })?;
        let mut req = DisplayConfigSourceDpiScaleGet {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(-3),
                size: std::mem::size_of::<DisplayConfigSourceDpiScaleGet>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            min_scale_rel: 0,
            cur_scale_rel: 0,
            max_scale_rel: 0,
        };
        // SAFETY: header type `-3` matches `DisplayConfigSourceDpiScaleGet` layout.
        let code = unsafe { DisplayConfigGetDeviceInfo(&mut req.header) };
        (code == 0).then_some((req.min_scale_rel, req.cur_scale_rel, req.max_scale_rel))
    }

    /// Applies relative DPI step `scale_rel` to `device_name` via `DisplayConfigSetDeviceInfo(-4)`.
    pub fn set_display_dpi_relative(device_name: &str, scale_rel: i32) -> bool {
        use windows::Win32::Devices::Display::{
            DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_DEVICE_INFO_TYPE,
            DisplayConfigSetDeviceInfo,
        };
        let Ok((paths, _)) = query_active_display_config() else {
            return false;
        };
        let Some(path) = paths.iter().find(|p| {
            query_source_gdi_name(p).is_some_and(|n| n.eq_ignore_ascii_case(device_name))
        }) else {
            return false;
        };
        let req = DisplayConfigSourceDpiScaleSet {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(-4),
                size: std::mem::size_of::<DisplayConfigSourceDpiScaleSet>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            scale_rel,
        };
        // SAFETY: header type `-4` matches `DisplayConfigSourceDpiScaleSet` layout.
        unsafe { DisplayConfigSetDeviceInfo(&req.header) == 0 }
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

    fn owned_virtual_ids(controller: &VirtualDisplayController) -> Vec<u32> {
        controller.idd_ownership.keys().copied().collect()
    }

    fn virtual_display_with_mode(
        display_id: u32,
        width: u32,
        height: u32,
        refresh_hz: u16,
        dpi_scale_percent: u16,
    ) -> DisplayDescriptor {
        let mut display = preexisting_virtual_display(display_id, false);
        display.width = width;
        display.height = height;
        display.refresh_hz = refresh_hz;
        display.dpi_scale_percent = dpi_scale_percent;
        display
    }

    fn monitor_spec(
        display_index: u32,
        desktop_x: i32,
        desktop_y: i32,
        width: u32,
        height: u32,
        refresh_hz: u16,
        dpi_scale_percent: u16,
        is_primary: bool,
    ) -> prismadesk_proto::ClientMonitorSpec {
        prismadesk_proto::ClientMonitorSpec {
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
        assert_eq!(owned_virtual_ids(&controller), vec![100]);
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
        assert_eq!(owned_virtual_ids(&controller).len(), 3);

        // Explicit removal of a session-created monitor is confirmed in dry-run, so teardown must
        // not send a duplicate remove request for it.
        controller
            .apply_command(VirtualDisplayCommand::RemoveMonitor { display_id: 102 })
            .unwrap();
        assert_eq!(owned_virtual_ids(&controller), vec![100, 101]);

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
        assert!(owned_virtual_ids(&controller).is_empty());
        assert!(!controller.idd_identities.contains_key(&100));
        assert!(controller.idd_identities.contains_key(&5));
        assert_eq!(controller.mode_restore_guard.saved_device_count(), 1);
        assert!(controller.mode_restore_guard.restore_on_drop());
        assert_eq!(command_ids(&log, "remove_owned"), vec![102, 101, 100]);
        assert!(!command_ids(&log, "remove_owned").contains(&5));
        assert!(!command_ids(&log, "remove_owned").contains(&0));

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
            assert_eq!(owned_virtual_ids(&controller), vec![100, 101]);
        }
        assert_eq!(command_ids(&log, "remove_owned"), vec![101, 100]);
        assert!(!command_ids(&log, "remove_owned").contains(&5));
        assert!(!command_ids(&log, "remove_owned").contains(&0));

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
            assert!(owned_virtual_ids(&controller).is_empty());
        }
        assert!(command_ids(&reuse_log, "create").is_empty());
        assert!(command_ids(&reuse_log, "remove_owned").is_empty());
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
            assert_eq!(owned_virtual_ids(&controller), vec![100]);
            assert_eq!(topology_display_ids(&controller), vec![0, 5, 100]);
        }
        assert_eq!(command_ids(&log, "remove_owned"), vec![100]);
        assert!(!command_ids(&log, "resize").contains(&5));
        assert!(!command_ids(&log, "resize_owned").contains(&5));
    }

    #[test]
    fn standalone_resize_requires_ownership_and_uses_session_lease() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut controller = VirtualDisplayController::new(topology(vec![
            physical_display(0),
            preexisting_virtual_display(5, false),
        ]))
        .with_dry_run(true);
        controller.command_log = Some(log.clone());

        let err = controller
            .apply_command(VirtualDisplayCommand::ResizeMonitor {
                display_id: 5,
                width: 2560,
                height: 1440,
                refresh_hz: 120,
                dpi_scale_percent: 150,
            })
            .expect_err("a pre-existing virtual display is not session-owned");
        assert!(matches!(
            err,
            VirtualDisplayError::NotOwnedVirtualDisplay(5)
        ));
        assert!(log.lock().expect("command log lock").is_empty());

        controller.apply_command(create_command()).unwrap();
        controller
            .apply_command(VirtualDisplayCommand::ResizeMonitor {
                display_id: 100,
                width: 2560,
                height: 1440,
                refresh_hz: 120,
                dpi_scale_percent: 150,
            })
            .unwrap();
        let entries = log.lock().expect("command log lock").clone();
        let owner = entries[0].get("owner_token").and_then(Value::as_str);
        assert!(owner.is_some());
        assert_eq!(command_ids(&log, "resize"), Vec::<u32>::new());
        assert_eq!(command_ids(&log, "resize_owned"), vec![100]);
        let resize = entries
            .iter()
            .find(|entry| entry.get("op").and_then(Value::as_str) == Some("resize_owned"))
            .expect("owned resize command");
        assert_eq!(resize.get("owner_token").and_then(Value::as_str), owner);
    }

    #[test]
    fn legacy_match_skips_unowned_resize_and_uses_lease_for_owned_display() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut controller = VirtualDisplayController::new(topology(vec![
            physical_display(0),
            preexisting_virtual_display(5, false),
        ]))
        .with_dry_run(true);
        controller.command_log = Some(log.clone());
        controller.apply_command(create_command()).unwrap();

        let specs = vec![
            prismadesk_proto::ClientDisplaySpec {
                display_index: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                dpi_scale_percent: 100,
            },
            prismadesk_proto::ClientDisplaySpec {
                display_index: 1,
                width: 2560,
                height: 1440,
                refresh_hz: 120,
                dpi_scale_percent: 150,
            },
            prismadesk_proto::ClientDisplaySpec {
                display_index: 2,
                width: 1280,
                height: 720,
                refresh_hz: 60,
                dpi_scale_percent: 125,
            },
        ];
        controller
            .apply_command(VirtualDisplayCommand::MatchClientDisplays {
                specs,
                restore_on_disconnect: true,
            })
            .unwrap();

        let displays = &controller.topology().displays;
        let preexisting = displays
            .iter()
            .find(|display| display.display_id == 5)
            .unwrap();
        assert_eq!(
            (
                preexisting.width,
                preexisting.height,
                preexisting.refresh_hz
            ),
            (1920, 1080, 60)
        );
        assert_eq!(preexisting.dpi_scale_percent, 100);
        let owned = displays
            .iter()
            .find(|display| display.display_id == 100)
            .unwrap();
        assert_eq!(
            (owned.width, owned.height, owned.dpi_scale_percent),
            (1280, 720, 125)
        );
        assert_eq!(command_ids(&log, "resize"), Vec::<u32>::new());
        assert_eq!(command_ids(&log, "resize_owned"), vec![100]);

        let entries = log.lock().expect("command log lock");
        let owner = entries[0].get("owner_token").and_then(Value::as_str);
        let resize = entries
            .iter()
            .find(|entry| entry.get("op").and_then(Value::as_str) == Some("resize_owned"))
            .expect("owned legacy resize");
        assert_eq!(resize.get("owner_token").and_then(Value::as_str), owner);
    }

    #[test]
    fn reconcile_resize_requires_ownership_and_uses_session_lease() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut controller = VirtualDisplayController::new(topology(vec![
            physical_display(0),
            preexisting_virtual_display(5, false),
        ]))
        .with_dry_run(true);
        controller.command_log = Some(log.clone());
        let requested = monitor_spec(1, 1920, 0, 2560, 1440, 120, 150, false);

        let preexisting = controller.find_display(5).cloned().unwrap();
        let err = controller
            .resize_virtual(&preexisting, &requested)
            .expect_err("reconcile must not resize another session's display");
        assert!(err.contains("not owned"), "unexpected error: {err}");
        assert!(log.lock().expect("command log lock").is_empty());

        controller.apply_command(create_command()).unwrap();
        let owned = controller.find_display(100).cloned().unwrap();
        let resized = controller.resize_virtual(&owned, &requested).unwrap();
        assert_eq!(
            (resized.width, resized.height, resized.refresh_hz),
            (2560, 1440, 120)
        );
        assert_eq!(command_ids(&log, "resize"), Vec::<u32>::new());
        assert_eq!(command_ids(&log, "resize_owned"), vec![100]);

        let entries = log.lock().expect("command log lock");
        let owner = entries[0].get("owner_token").and_then(Value::as_str);
        let resize = entries
            .iter()
            .find(|entry| entry.get("op").and_then(Value::as_str) == Some("resize_owned"))
            .expect("owned reconcile resize");
        assert_eq!(resize.get("owner_token").and_then(Value::as_str), owner);
    }

    #[test]
    fn unconfirmed_create_compensation_reuses_only_originating_session_lease() {
        let initial = topology(vec![physical_display(0)]);
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut first = VirtualDisplayController::new(initial.clone()).with_dry_run(true);
        first.command_log = Some(log.clone());
        first
            .forced_idd_outcomes
            .push_back(IddCommandOutcome::WrittenUnverified("response lost".into()));
        assert!(first.apply_command(create_command()).is_err());
        assert!(first.pending_idd_cleanup.contains_key(&100));

        // The create reply was lost, so only the lease sent with that write can authorize cleanup.
        first.shutdown();
        let entries = log.lock().expect("command log lock").clone();
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[0].get("op").and_then(Value::as_str),
            Some("create_owned")
        );
        assert_eq!(
            entries[1].get("op").and_then(Value::as_str),
            Some("remove_owned")
        );
        let owner = entries[0]
            .get("owner_token")
            .and_then(Value::as_str)
            .expect("create lease");
        assert!(!owner.is_empty());
        assert_eq!(
            entries[1].get("owner_token").and_then(Value::as_str),
            Some(owner),
            "compensation must present the same lease as the unconfirmed create"
        );

        let second = VirtualDisplayController::new(initial).with_dry_run(true);
        assert_ne!(second.idd_owner_token, owner);
        assert!(second.idd_ownership.is_empty());
        assert!(second.pending_idd_cleanup.is_empty());
    }

    #[test]
    fn create_conflict_and_old_driver_rejection_never_schedule_numeric_cleanup() {
        let baseline_legacy_reply = r#"{"request_id":42,"op":"create_owned","display_id":0,"ok":false,"error":"invalid_command"}"#;
        let legacy_outcome = crate::idd_client::classify_control_response_line(
            baseline_legacy_reply,
            42,
            "create_owned",
            100,
        );
        assert!(matches!(
            &legacy_outcome,
            IddCommandOutcome::Rejected(reason)
                if reason == crate::idd_client::IDD_OWNERSHIP_PROTOCOL_UNSUPPORTED
        ));

        for outcome in [
            IddCommandOutcome::Rejected("display_already_exists".into()),
            legacy_outcome,
        ] {
            let log = Arc::new(Mutex::new(Vec::new()));
            let mut controller = VirtualDisplayController::new(topology(vec![physical_display(0)]))
                .with_dry_run(true);
            controller.command_log = Some(log.clone());
            controller.forced_idd_outcomes.push_back(outcome);

            assert!(controller.apply_command(create_command()).is_err());
            assert!(controller.idd_ownership.is_empty());
            assert!(controller.pending_idd_cleanup.is_empty());
            controller.shutdown();

            let entries = log.lock().expect("command log lock");
            assert_eq!(
                entries.len(),
                1,
                "pre-execution rejection needs no compensating remove"
            );
            assert_eq!(
                entries[0].get("op").and_then(Value::as_str),
                Some("create_owned")
            );
        }
    }

    #[test]
    fn unconfirmed_create_is_tracked_for_bounded_teardown_cleanup() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let initial = topology(vec![
            physical_display(0),
            preexisting_virtual_display(5, false),
        ]);
        let mut controller = VirtualDisplayController::new(initial.clone()).with_dry_run(true);
        controller.command_log = Some(log.clone());

        let outcomes = [
            IddCommandOutcome::AcceptedUnverified,
            IddCommandOutcome::WrittenUnverified("response timeout".into()),
            IddCommandOutcome::WrittenUnverified("mismatched request_id".into()),
            IddCommandOutcome::NotSent("pipe unavailable".into()),
            IddCommandOutcome::Rejected("monitor_limit".into()),
            IddCommandOutcome::Rejected("iddcx_monitor_arrival_failed".into()),
        ];
        for (index, outcome) in outcomes.into_iter().enumerate() {
            controller.forced_idd_outcomes.push_back(outcome);
            let err = controller
                .apply_command(create_command())
                .expect_err("unconfirmed create must fail");
            assert!(matches!(err, VirtualDisplayError::DriverIo(_)));
            assert_eq!(topology_display_ids(&controller), vec![0, 5]);
            assert!(controller.idd_ownership.is_empty());
            assert_eq!(controller.next_virtual_id, 101 + index as u32);
        }
        assert_eq!(
            controller
                .pending_idd_cleanup
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![100, 101, 102, 105],
            "unknown writes and execution-stage rejection need cleanup; pre-execution rejection does not"
        );

        controller.shutdown();
        assert_eq!(command_ids(&log, "remove_owned"), vec![105, 102, 101, 100]);
        assert!(!command_ids(&log, "remove_owned").contains(&5));
        assert!(controller.idd_ownership.is_empty());
        controller.shutdown();
        assert_eq!(
            command_ids(&log, "remove_owned"),
            vec![105, 102, 101, 100],
            "explicit shutdown and Drop share one bounded remove attempt"
        );

        // The actual OS generation confirms that all uncertain IDs are gone. A delayed arrival is
        // filtered rather than advertised while its cleanup record remains live.
        controller.commit_display_topology(initial);
        assert!(controller.pending_idd_cleanup.is_empty());
        let created = controller
            .apply_command(create_command())
            .expect("retry succeeds on a fresh id");
        assert_eq!(created.displays.last().map(|d| d.display_id), Some(106));
        assert_eq!(
            controller.idd_ownership.get(&106),
            Some(&IddOwnershipState::Confirmed)
        );
        controller.shutdown();
        assert_eq!(
            command_ids(&log, "remove_owned"),
            vec![105, 102, 101, 100, 106]
        );
    }

    #[test]
    fn unconfirmed_create_is_tracked_and_reclaimed_on_drop_without_repeating_remove() {
        let log = Arc::new(Mutex::new(Vec::new()));
        {
            let mut controller = VirtualDisplayController::new(topology(vec![
                physical_display(0),
                preexisting_virtual_display(5, false),
            ]))
            .with_dry_run(true);
            controller.command_log = Some(log.clone());
            controller
                .forced_idd_outcomes
                .push_back(IddCommandOutcome::AcceptedUnverified);
            assert!(controller.apply_command(create_command()).is_err());
            assert!(controller.pending_idd_cleanup.contains_key(&100));
        }
        assert_eq!(command_ids(&log, "remove_owned"), vec![100]);
        assert!(!command_ids(&log, "remove_owned").contains(&5));
    }

    #[test]
    fn unconfirmed_cleanup_waits_for_real_absence_and_never_advertises_delayed_arrival() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let initial = topology(vec![physical_display(0)]);
        let mut controller = VirtualDisplayController::new(initial.clone()).with_dry_run(true);
        controller.command_log = Some(log.clone());
        controller
            .forced_idd_outcomes
            .push_back(IddCommandOutcome::WrittenUnverified("timeout".into()));
        assert!(controller.apply_command(create_command()).is_err());
        controller
            .forced_idd_outcomes
            .push_back(IddCommandOutcome::WrittenUnverified(
                "remove timeout".into(),
            ));
        controller.shutdown();

        let delayed = topology(vec![
            physical_display(0),
            virtual_display_with_mode(100, 1920, 1080, 60, 100),
        ]);
        let validated = controller
            .try_revalidate_pending_display_mapping_with_capture(&delayed, |_| {
                panic!("pending-cleanup output must not reach capture binding")
            })
            .unwrap();
        assert_eq!(validated.displays.len(), 1);
        controller.commit_display_topology_with_observed(&delayed, validated);
        assert!(
            controller.pending_idd_cleanup.contains_key(&100),
            "the advertising filter must not be mistaken for OS disappearance"
        );
        assert_eq!(topology_display_ids(&controller), vec![0]);
        controller.shutdown();
        assert_eq!(
            command_ids(&log, "remove_owned"),
            vec![100],
            "a failed cleanup remove is not repeated by explicit shutdown plus Drop"
        );

        let validated = controller
            .try_revalidate_pending_display_mapping_with_capture(&initial, |_| Ok(()))
            .unwrap();
        controller.commit_display_topology_with_observed(&initial, validated);
        assert!(
            controller.pending_idd_cleanup.is_empty(),
            "only an unfiltered snapshot without the ID releases cleanup"
        );
    }

    #[test]
    fn standalone_create_rejects_missing_or_uncapturable_output_and_reclaims_it() {
        for output_present in [false, true] {
            let log = Arc::new(Mutex::new(Vec::new()));
            let mut controller = VirtualDisplayController::new(topology(vec![physical_display(0)]))
                .with_dry_run(true);
            controller.command_log = Some(log.clone());
            controller.apply_command(create_command()).unwrap();
            let actual = if output_present {
                controller.topology().clone()
            } else {
                topology(vec![physical_display(0)])
            };
            let mut checked = Vec::new();
            let result = controller.try_revalidate_pending_display_mapping_with_capture(
                &actual,
                |display_id| {
                    checked.push(display_id);
                    Err("simulated capture bind failure".into())
                },
            );

            assert!(result.is_err(), "a direct create must not report success");
            assert_eq!(
                checked,
                if output_present {
                    vec![100]
                } else {
                    Vec::new()
                }
            );
            assert_eq!(command_ids(&log, "remove_owned"), vec![100]);
            assert!(controller.idd_ownership.is_empty());
            assert_eq!(topology_display_ids(&controller), vec![0]);
        }
    }

    #[test]
    fn legacy_match_client_displays_tracks_only_capturable_outputs() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut controller =
            VirtualDisplayController::new(topology(vec![physical_display(0)])).with_dry_run(true);
        controller.command_log = Some(log.clone());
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
        let actual = controller.topology().clone();
        let mut checked = Vec::new();
        let validated = controller
            .try_revalidate_pending_display_mapping_with_capture(&actual, |display_id| {
                checked.push(display_id);
                if display_id == 100 {
                    Err("simulated capture bind failure".into())
                } else {
                    Ok(())
                }
            })
            .unwrap();

        assert_eq!(checked, vec![0, 100, 101]);
        assert_eq!(
            validated
                .displays
                .iter()
                .map(|display| display.display_id)
                .collect::<Vec<_>>(),
            vec![0, 101]
        );
        assert_eq!(command_ids(&log, "remove_owned"), vec![100]);
        assert!(!controller.idd_ownership.contains_key(&100));
        assert_eq!(
            controller.idd_ownership.get(&101),
            Some(&IddOwnershipState::Capturable)
        );
    }

    #[test]
    fn legacy_match_client_displays_fails_when_no_output_is_capturable() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut controller = VirtualDisplayController::new(topology(Vec::new())).with_dry_run(true);
        controller.command_log = Some(log.clone());
        let specs: Vec<_> = (0..2)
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
        let actual = controller.topology().clone();
        let result = controller
            .try_revalidate_pending_display_mapping_with_capture(&actual, |_| {
                Err("all capture binds fail".into())
            });

        assert!(matches!(result, Err(VirtualDisplayError::DriverIo(_))));
        assert_eq!(command_ids(&log, "remove_owned"), vec![100, 101]);
        assert!(controller.idd_ownership.is_empty());
        assert!(controller.topology().displays.is_empty());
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
        assert!(!command_ids(&log, "remove_owned").contains(&5));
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
        assert!(!command_ids(&log, "remove_owned").contains(&5));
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
        assert_eq!(owned_virtual_ids(&controller), vec![100]);
        assert_eq!(
            controller.idd_ownership.get(&100),
            Some(&IddOwnershipState::Confirmed)
        );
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
        let validated = controller
            .try_revalidate_pending_display_mapping_with_capture(&actual, |display_id| {
                checked.push(display_id);
                if display_id == 100 {
                    Err("simulated DuplicateOutput failure".to_string())
                } else {
                    Ok(())
                }
            })
            .unwrap();
        let report = controller.take_display_mapping_report().unwrap();

        assert_eq!(checked, vec![0, 100]);
        assert_eq!(
            validated
                .displays
                .iter()
                .map(|display| display.display_id)
                .collect::<Vec<_>>(),
            vec![0],
            "the production topology must not reintroduce a capture-failed output"
        );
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
    fn rejected_resize_and_remove_distrust_cached_os_identity() {
        let mut controller = VirtualDisplayController::new(topology(Vec::new())).with_dry_run(true);
        for op in ["resize", "resize_owned", "remove", "remove_owned"] {
            controller.idd_identities.insert(
                100,
                IddControlResponse {
                    display_id: 100,
                    has_os_identity: true,
                    os_target_id: 7,
                    ..Default::default()
                },
            );
            assert!(!controller.record_idd_command_outcome(
                op,
                100,
                IddCommandOutcome::Rejected("iddcx_monitor_arrival_failed".into()),
            ));
            assert!(
                controller.idd_os_identity(100).is_none(),
                "{op} rejection may have produced a rollback arrival with a new target"
            );
        }

        controller.idd_identities.insert(
            100,
            IddControlResponse {
                display_id: 100,
                has_os_identity: true,
                os_target_id: 7,
                ..Default::default()
            },
        );
        assert!(!controller.record_idd_command_outcome(
            "resize",
            100,
            IddCommandOutcome::NotSent("pipe unavailable".into()),
        ));
        assert_eq!(
            controller
                .idd_os_identity(100)
                .map(|identity| identity.os_target_id),
            Some(7),
            "NotSent alone still proves the old arrival was untouched"
        );
    }

    #[test]
    fn legacy_write_only_outcome_clears_driver_confirmation_and_is_not_confirmed() {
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
            IddCommandOutcome::Applied(response.clone()),
        ));
        assert!(controller.idd_os_identity(100).is_some());

        assert!(!controller.record_idd_command_outcome(
            "create",
            100,
            IddCommandOutcome::AcceptedUnverified,
        ));
        assert!(controller.idd_os_identity(100).is_none());
        assert!(controller.idd_os_identity_snapshot().is_empty());

        assert!(controller.record_idd_command_outcome(
            "resize",
            100,
            IddCommandOutcome::Applied(response),
        ));
        assert!(controller.idd_os_identity(100).is_some());
        assert!(!controller.record_idd_command_outcome(
            "resize",
            100,
            IddCommandOutcome::WrittenUnverified("stale response".into()),
        ));
        assert!(controller.idd_os_identity(100).is_none());

        controller.idd_identities.insert(
            100,
            IddControlResponse {
                display_id: 100,
                has_os_identity: true,
                ..Default::default()
            },
        );
        assert!(!controller.record_idd_command_outcome(
            "resize",
            100,
            IddCommandOutcome::NotSent("pipe missing".into()),
        ));
        assert!(controller.idd_os_identity(100).is_some());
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

    #[test]
    fn ownership_advances_confirmed_appeared_capturable_and_removal_pending_waits_for_actual_gone()
    {
        let initial = topology(vec![physical_display(0)]);
        let mut controller = VirtualDisplayController::new(initial).with_dry_run(true);
        let log = Arc::new(Mutex::new(Vec::new()));
        controller.command_log = Some(log.clone());
        controller
            .apply_command(VirtualDisplayCommand::ReconcileClientDisplays {
                request_id: 90,
                displays: vec![
                    monitor_spec(0, 0, 0, 1920, 1080, 60, 100, true),
                    monitor_spec(1, 1920, 0, 2560, 1440, 120, 150, false),
                ],
                restore_on_disconnect: true,
            })
            .unwrap();
        assert_eq!(
            controller.idd_ownership.get(&100),
            Some(&IddOwnershipState::Confirmed)
        );

        let appeared = topology(vec![
            physical_display(0),
            virtual_display_with_mode(100, 2560, 1440, 120, 150),
        ]);
        controller.commit_display_topology(appeared.clone());
        assert_eq!(
            controller.idd_ownership.get(&100),
            Some(&IddOwnershipState::Appeared)
        );

        controller.revalidate_pending_display_mapping_with_capture(&appeared, |_| Ok(()));
        assert_eq!(
            controller.idd_ownership.get(&100),
            Some(&IddOwnershipState::Capturable)
        );
        let report = controller.take_display_mapping_report().unwrap();
        assert!(
            report
                .entries
                .iter()
                .all(|entry| entry.status == DisplayMappingStatus::Exact)
        );

        // A legacy write-only remove is not a confirmation and must not clear ownership early.
        controller
            .forced_idd_outcomes
            .push_back(IddCommandOutcome::AcceptedUnverified);
        controller
            .apply_command(VirtualDisplayCommand::RemoveMonitor { display_id: 100 })
            .unwrap();
        assert_eq!(topology_display_ids(&controller), vec![0]);
        assert_eq!(
            controller.idd_ownership.get(&100),
            Some(&IddOwnershipState::RemovalPending)
        );

        // Production filtering withholds the removed output, but only the raw OS snapshot is
        // allowed to prove disappearance and release RemovalPending ownership.
        let validated = controller
            .try_revalidate_pending_display_mapping_with_capture(&appeared, |_| {
                panic!("removed output must not be rebound for advertising")
            })
            .unwrap();
        assert_eq!(
            validated
                .displays
                .iter()
                .map(|display| display.display_id)
                .collect::<Vec<_>>(),
            vec![0]
        );
        controller.commit_display_topology_with_observed(&appeared, validated);
        assert_eq!(
            controller.idd_ownership.get(&100),
            Some(&IddOwnershipState::RemovalPending)
        );
        assert_eq!(topology_display_ids(&controller), vec![0]);

        let gone = topology(vec![physical_display(0)]);
        let validated = controller
            .try_revalidate_pending_display_mapping_with_capture(&gone, |_| Ok(()))
            .unwrap();
        controller.commit_display_topology_with_observed(&gone, validated);
        assert!(controller.idd_ownership.is_empty());

        // Once released by disappearance, teardown must not resend a remove command.
        let removes_before = command_ids(&log, "remove_owned").len();
        controller.shutdown();
        assert_eq!(command_ids(&log, "remove_owned").len(), removes_before);
    }

    #[test]
    fn confirmed_remove_after_unconfirmed_attempt_releases_removal_pending_ownership() {
        let initial = topology(vec![physical_display(0)]);
        let mut controller = VirtualDisplayController::new(initial).with_dry_run(true);
        let log = Arc::new(Mutex::new(Vec::new()));
        controller.command_log = Some(log.clone());
        controller.apply_command(create_command()).unwrap();

        controller
            .forced_idd_outcomes
            .push_back(IddCommandOutcome::WrittenUnverified("timeout".into()));
        controller
            .apply_command(VirtualDisplayCommand::RemoveMonitor { display_id: 100 })
            .unwrap();
        assert_eq!(
            controller.idd_ownership.get(&100),
            Some(&IddOwnershipState::RemovalPending)
        );

        controller
            .forced_idd_outcomes
            .push_back(IddCommandOutcome::Applied(IddControlResponse {
                request_id: 9,
                op: "remove_owned".into(),
                display_id: 100,
                ok: true,
                ..Default::default()
            }));
        controller.shutdown();
        assert!(controller.idd_ownership.is_empty());
        assert_eq!(command_ids(&log, "remove_owned"), vec![100, 100]);
        controller.shutdown();
        assert_eq!(command_ids(&log, "remove_owned"), vec![100, 100]);
    }

    #[test]
    fn physical_hotplug_commit_preserves_removal_pending_ownership_and_shutdown_retries() {
        let initial = topology(vec![physical_display(0)]);
        let mut controller = VirtualDisplayController::new(initial).with_dry_run(true);
        let log = Arc::new(Mutex::new(Vec::new()));
        controller.command_log = Some(log.clone());
        controller.apply_command(create_command()).unwrap();
        controller
            .forced_idd_outcomes
            .push_back(IddCommandOutcome::WrittenUnverified(
                "remove timeout".into(),
            ));
        controller
            .apply_command(VirtualDisplayCommand::RemoveMonitor { display_id: 100 })
            .unwrap();
        assert_eq!(
            controller.idd_ownership.get(&100),
            Some(&IddOwnershipState::RemovalPending)
        );
        assert_eq!(topology_display_ids(&controller), vec![0]);

        // The OS still enumerates the removal-pending 100 while physical display 1 is hotplugged.
        // Passing an OS-style view that contains 100 must not reconcile IDD lifecycle.
        let os_view = topology(vec![
            physical_display(0),
            physical_display(1),
            preexisting_virtual_display(100, false),
        ]);
        controller.commit_physical_display_topology(os_view);
        assert_eq!(
            controller.idd_ownership.get(&100),
            Some(&IddOwnershipState::RemovalPending),
            "physical hotplug must not release removal-pending ownership"
        );
        assert_eq!(topology_display_ids(&controller), vec![0, 1]);

        controller
            .forced_idd_outcomes
            .push_back(IddCommandOutcome::Applied(IddControlResponse {
                request_id: 10,
                op: "remove_owned".into(),
                display_id: 100,
                ok: true,
                ..Default::default()
            }));
        controller.shutdown();
        assert!(controller.idd_ownership.is_empty());
        assert_eq!(
            command_ids(&log, "remove_owned"),
            vec![100, 100],
            "shutdown must still retry the pending IDD remove"
        );
    }

    #[test]
    fn physical_hotplug_commit_keeps_confirmed_ownership_and_owned_virtual_descriptor() {
        let initial = topology(vec![physical_display(0)]);
        let mut controller = VirtualDisplayController::new(initial).with_dry_run(true);
        controller.apply_command(create_command()).unwrap();
        let virtual_before = controller
            .topology()
            .displays
            .iter()
            .find(|display| display.is_virtual_idd)
            .cloned()
            .expect("owned virtual display");
        assert_eq!(
            controller.idd_ownership.get(&100),
            Some(&IddOwnershipState::Confirmed)
        );
        let mut rewritten = preexisting_virtual_display(100, true);
        rewritten.width = 640;
        let mut merged = topology(vec![physical_display(0), physical_display(1), rewritten]);
        merged.privacy_blank_screen = true;
        controller.commit_physical_display_topology(merged);
        assert_eq!(
            controller.idd_ownership.get(&100),
            Some(&IddOwnershipState::Confirmed),
            "physical hotplug must not advance confirmed ownership to appeared"
        );
        assert_eq!(
            controller
                .topology()
                .displays
                .iter()
                .find(|display| display.is_virtual_idd),
            Some(&virtual_before),
            "caller-supplied virtual descriptors must be replaced by the owned descriptor"
        );
        assert!(!controller.topology().privacy_blank_screen);
        assert_eq!(topology_display_ids(&controller), vec![0, 1, 100]);
    }

    #[test]
    fn remove_monitor_rejects_preexisting_virtual_display_and_teardown_never_removes_it() {
        let log = Arc::new(Mutex::new(Vec::new()));
        {
            let initial = topology(vec![
                physical_display(0),
                preexisting_virtual_display(5, false),
            ]);
            let mut controller = VirtualDisplayController::new(initial).with_dry_run(true);
            controller.command_log = Some(log.clone());
            let err = controller
                .apply_command(VirtualDisplayCommand::RemoveMonitor { display_id: 5 })
                .expect_err("pre-existing virtual display is not owned by this session");
            assert!(matches!(
                err,
                VirtualDisplayError::NotOwnedVirtualDisplay(5)
            ));
            assert_eq!(topology_display_ids(&controller), vec![0, 5]);
            assert!(controller.idd_ownership.is_empty());
            assert!(command_ids(&log, "remove_owned").is_empty());
            controller.shutdown();
        }
        assert!(command_ids(&log, "remove_owned").is_empty());
    }

    #[test]
    fn wait_predicates_require_target_mode_for_same_virtual_display_id() {
        let initial = topology(vec![physical_display(0)]);
        let mut controller = VirtualDisplayController::new(initial).with_dry_run(true);
        controller
            .apply_command(VirtualDisplayCommand::ReconcileClientDisplays {
                request_id: 91,
                displays: vec![
                    monitor_spec(0, 0, 0, 1920, 1080, 60, 100, true),
                    monitor_spec(1, 1920, 0, 2560, 1440, 120, 150, false),
                ],
                restore_on_disconnect: true,
            })
            .unwrap();
        assert_eq!(topology_display_ids(&controller), vec![0, 100]);

        // Same virtual display ID but the OS still enumerates its previous mode: neither wait
        // predicate may report success until the target geometry and mode are observed.
        let old_mode = topology(vec![
            physical_display(0),
            virtual_display_with_mode(100, 1920, 1080, 60, 100),
        ]);
        assert!(!controller.pending_display_mapping_outputs_present(&old_mode));
        assert!(!controller.idd_output_ids_match_actual(&old_mode));

        let target_mode = topology(vec![
            physical_display(0),
            virtual_display_with_mode(100, 2560, 1440, 120, 150),
        ]);
        assert!(controller.pending_display_mapping_outputs_present(&target_mode));
        assert!(controller.idd_output_ids_match_actual(&target_mode));
    }

    #[test]
    fn physical_outputs_match_one_to_one_and_revalidation_rejects_double_assignment() {
        use prismadesk_proto::{ClientMonitorSpec, DisplayMappingEntry, DisplayMappingReport};

        let requested = ClientMonitorSpec {
            display_index: 0,
            desktop_x: 0,
            desktop_y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            is_primary: true,
        };
        let entry = |applied: DisplayDescriptor| DisplayMappingEntry {
            display_index: 0,
            requested: requested.clone(),
            applied: Some(applied),
            status: DisplayMappingStatus::Degraded,
            detail: "pending".into(),
        };
        let mut controller = VirtualDisplayController::new(topology(Vec::new())).with_dry_run(true);
        controller.pending_display_mapping_report = Some(DisplayMappingReport {
            request_id: 92,
            entries: vec![entry(physical_display(1)), entry(physical_display(2))],
        });

        // One actual output renumbered to display 1 while keeping DISPLAY2's device name: only
        // entry B can claim it (name match outranks A's stale id match). The single actual output
        // must not be allowed to satisfy both provisional entries.
        let mut only_actual = physical_display(1);
        only_actual.name = r"\\.\DISPLAY2".into();
        only_actual.desktop_x = 0;
        only_actual.desktop_y = 0;
        only_actual.is_primary = true;
        let single = topology(vec![only_actual]);
        assert!(!controller.pending_display_mapping_outputs_present(&single));

        let mut checked = Vec::new();
        controller.revalidate_pending_display_mapping_with_capture(&single, |display_id| {
            checked.push(display_id);
            Ok(())
        });
        let report = controller.take_display_mapping_report().unwrap();
        assert_eq!(checked, vec![1]);
        assert_eq!(report.entries[0].status, DisplayMappingStatus::Failed);
        assert!(report.entries[0].applied.is_none());
        assert_eq!(report.entries[1].status, DisplayMappingStatus::Exact);
        assert_eq!(
            report.entries[1]
                .applied
                .as_ref()
                .map(|display| display.display_id),
            Some(1)
        );
    }

    /// Creates owned display 100 and commits an OS/validated pair that hides it, matching the
    /// state produced when a refresh capture-binding failure withholds an owned output.
    fn hide_owned_display_100(controller: &mut VirtualDisplayController) -> DisplayTopology {
        controller.apply_command(create_command()).unwrap();
        assert!(controller.owns_virtual_display(100));
        let observed = controller.topology().clone();
        assert!(observed.displays.iter().any(|d| d.display_id == 100));
        let mut validated = observed.clone();
        validated.displays.retain(|d| d.display_id != 100);
        controller.commit_display_topology_with_observed(&observed, validated);
        assert!(
            controller
                .topology()
                .displays
                .iter()
                .all(|d| d.display_id != 100),
            "owned output must be hidden from the advertised topology"
        );
        assert!(
            controller.owns_virtual_display(100),
            "hiding must not discard session ownership"
        );
        observed
    }

    #[test]
    fn physical_output_identity_match_rejects_id_only_fallback() {
        let provisional = physical_display(0);
        let same = provisional.clone();
        let mut same_id_other_name = provisional.clone();
        same_id_other_name.name = r"\\.\DISPLAY9".into();
        let mut new_id_same_name = provisional.clone();
        new_id_same_name.display_id = 7;
        let mut empty_name = provisional.clone();
        empty_name.name.clear();
        assert_eq!(
            VirtualDisplayController::output_identity_match_rank(&provisional, &same),
            Some(2)
        );
        assert_eq!(
            VirtualDisplayController::output_identity_match_rank(&provisional, &new_id_same_name),
            Some(1)
        );
        assert_eq!(
            VirtualDisplayController::output_identity_match_rank(&provisional, &same_id_other_name),
            None,
            "an equal ordinal with a different device name must not match"
        );
        assert_eq!(
            VirtualDisplayController::output_identity_match_rank(&provisional, &empty_name),
            None
        );
        let actual = topology(vec![same_id_other_name]);
        let actual_outputs: Vec<&DisplayDescriptor> = actual.displays.iter().collect();
        let assignment = VirtualDisplayController::assign_outputs_one_to_one(
            &[&provisional],
            &actual_outputs,
            false,
        );
        assert_eq!(assignment, vec![None]);
    }

    #[test]
    fn unconfirmed_resize_keeps_output_state_and_ownership() {
        let mut visible =
            VirtualDisplayController::new(topology(vec![physical_display(0)])).with_dry_run(true);
        visible.apply_command(create_command()).unwrap();
        let visible_before = visible.topology().clone();
        let visible_ownership_before = visible.idd_ownership.clone();
        let confirmed = visible
            .topology()
            .displays
            .iter()
            .find(|display| display.display_id == 100)
            .cloned()
            .expect("created output 100 is advertised");
        visible.push_forced_idd_outcome(IddCommandOutcome::WrittenUnverified(
            "resize timeout".into(),
        ));
        let error = visible
            .apply_command(VirtualDisplayCommand::ResizeMonitor {
                display_id: 100,
                width: 800,
                height: 600,
                refresh_hz: 60,
                dpi_scale_percent: 100,
            })
            .expect_err("an unconfirmed visible resize must not be reported as success");
        match error {
            VirtualDisplayError::UnconfirmedResize { phase, reason } => {
                assert_eq!(phase, IddCommandPhase::WrittenUnverified);
                assert_eq!(reason, "resize timeout");
            }
            other => panic!("unexpected error: {other:?}"),
        }
        assert_eq!(
            visible.topology().displays,
            visible_before.displays,
            "an unconfirmed resize must leave the advertised topology untouched"
        );
        let kept = visible
            .topology()
            .displays
            .iter()
            .find(|display| display.display_id == 100)
            .expect("the visible output must stay advertised");
        assert_eq!(kept, &confirmed, "the last confirmed mode must be retained");
        assert_eq!((kept.width, kept.height, kept.refresh_hz), (1920, 1080, 60));
        assert!(visible.owns_virtual_display(100));
        assert!(visible.unconfirmed_resize_modes.contains(&100));
        assert_eq!(
            visible.idd_ownership, visible_ownership_before,
            "an unconfirmed resize must keep the ownership state unchanged"
        );
        assert!(
            visible
                .pending_capture_validation
                .as_ref()
                .is_none_or(|validation| validation.removed.is_empty())
        );

        let mut hidden =
            VirtualDisplayController::new(topology(vec![physical_display(0)])).with_dry_run(true);
        let _observed = hide_owned_display_100(&mut hidden);
        let hidden_before = hidden.topology().clone();
        let hidden_ownership_before = hidden.idd_ownership.clone();
        hidden.push_forced_idd_outcome(IddCommandOutcome::Rejected(
            "iddcx_monitor_resize_failed".into(),
        ));
        let error = hidden
            .apply_command(VirtualDisplayCommand::ResizeMonitor {
                display_id: 100,
                width: 800,
                height: 600,
                refresh_hz: 60,
                dpi_scale_percent: 100,
            })
            .expect_err("an unconfirmed hidden owned resize must not be reported as success");
        match error {
            VirtualDisplayError::UnconfirmedResize { phase, reason } => {
                assert_eq!(phase, IddCommandPhase::Rejected);
                assert_eq!(reason, "iddcx_monitor_resize_failed");
            }
            other => panic!("unexpected error: {other:?}"),
        }
        assert_eq!(
            hidden.topology().displays,
            hidden_before.displays,
            "an unconfirmed hidden resize must leave the advertised topology untouched"
        );
        assert!(hidden.owns_virtual_display(100));
        assert!(hidden.unconfirmed_resize_modes.contains(&100));
        assert_eq!(
            hidden.idd_ownership, hidden_ownership_before,
            "an unconfirmed hidden resize must keep the ownership state unchanged"
        );
        assert!(
            hidden
                .pending_capture_validation
                .as_ref()
                .is_none_or(|validation| validation.removed.is_empty())
        );
    }

    #[test]
    fn unconfirmed_resize_marker_excludes_display_from_matching_and_clears_on_commit() {
        let mut controller = VirtualDisplayController::new(topology(vec![
            physical_display(0),
            preexisting_virtual_display(5, false),
        ]))
        .with_dry_run(true);
        controller.apply_command(create_command()).unwrap();
        let confirmed = controller
            .find_display(100)
            .cloned()
            .expect("created output 100 is advertised");
        let external = controller
            .find_display(5)
            .cloned()
            .expect("pre-existing output 5 is advertised");
        controller.push_forced_idd_outcome(IddCommandOutcome::WrittenUnverified(
            "resize timeout".into(),
        ));
        controller
            .apply_command(VirtualDisplayCommand::ResizeMonitor {
                display_id: 100,
                width: 2560,
                height: 1440,
                refresh_hz: 120,
                dpi_scale_percent: 150,
            })
            .expect_err("unconfirmed resize must return UnconfirmedResize");
        assert!(controller.unconfirmed_resize_modes.contains(&100));
        assert_eq!(controller.find_display(100), Some(&confirmed));

        let mut driver_applied = confirmed.clone();
        driver_applied.name = r"\\.\PRISMA_IDD_100_RENUMBERED".into();
        driver_applied.width = 2560;
        driver_applied.height = 1440;
        driver_applied.refresh_hz = 120;
        driver_applied.dpi_scale_percent = 150;
        let observed_new_mode = topology(vec![
            physical_display(0),
            external.clone(),
            driver_applied.clone(),
        ]);
        assert!(
            controller.idd_output_ids_match_actual(&observed_new_mode),
            "a marked display is excluded from both sides, so an observed name and mode change is accepted"
        );

        let mut other_id = driver_applied.clone();
        other_id.display_id = 101;
        assert!(!controller.idd_output_ids_match_actual(&topology(vec![
            physical_display(0),
            external.clone(),
            other_id,
        ])));
        let mut other_name = driver_applied.clone();
        other_name.name = r"\\.\PRISMA_IDD_999".into();
        assert!(
            controller.idd_output_ids_match_actual(&topology(vec![
                physical_display(0),
                external.clone(),
                other_name,
            ])),
            "a marked display device-name change is excluded from both sides and cannot fail the check"
        );

        let mut changed_external = external.clone();
        changed_external.width += 1;
        assert!(
            !controller.idd_output_ids_match_actual(&topology(vec![
                physical_display(0),
                changed_external,
                driver_applied.clone(),
            ])),
            "an unmarked virtual display still requires its expected mode"
        );

        controller
            .commit_display_topology_with_observed(&observed_new_mode, observed_new_mode.clone());
        assert!(!controller.unconfirmed_resize_modes.contains(&100));
        assert_eq!(
            controller.find_display(100).map(|display| (
                display.name.as_str(),
                display.width,
                display.height,
                display.refresh_hz,
                display.dpi_scale_percent,
            )),
            Some((r"\\.\PRISMA_IDD_100_RENUMBERED", 2560, 1440, 120, 150)),
            "the commit adopts the observed name and mode descriptor"
        );
        assert!(controller.idd_output_ids_match_actual(&observed_new_mode));
        let old_mode_observed = topology(vec![physical_display(0), external, confirmed]);
        assert!(!controller.idd_output_ids_match_actual(&old_mode_observed));
    }

    #[test]
    fn unconfirmed_resize_marker_excludes_display_from_wait_predicates_and_clears_on_absence_commit()
     {
        use prismadesk_proto::{ClientMonitorSpec, DisplayMappingEntry, DisplayMappingReport};

        let mut controller = VirtualDisplayController::new(topology(vec![
            physical_display(0),
            preexisting_virtual_display(5, false),
        ]))
        .with_dry_run(true);
        controller.apply_command(create_command()).unwrap();
        let confirmed_100 = controller
            .find_display(100)
            .cloned()
            .expect("created output 100 is advertised");
        let external = controller
            .find_display(5)
            .cloned()
            .expect("pre-existing output 5 is advertised");
        let physical = controller
            .find_display(0)
            .cloned()
            .expect("physical output 0 is advertised");
        let requested = ClientMonitorSpec {
            display_index: 0,
            desktop_x: 0,
            desktop_y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            is_primary: true,
        };
        let entry = |applied: DisplayDescriptor| DisplayMappingEntry {
            display_index: 0,
            requested: requested.clone(),
            applied: Some(applied),
            status: DisplayMappingStatus::Degraded,
            detail: "pending".into(),
        };
        controller.pending_display_mapping_report = Some(DisplayMappingReport {
            request_id: 94,
            entries: vec![entry(physical.clone()), entry(confirmed_100.clone())],
        });
        controller.push_forced_idd_outcome(IddCommandOutcome::WrittenUnverified(
            "resize timeout".into(),
        ));
        controller
            .apply_command(VirtualDisplayCommand::ResizeMonitor {
                display_id: 100,
                width: 800,
                height: 600,
                refresh_hz: 60,
                dpi_scale_percent: 100,
            })
            .expect_err("unconfirmed resize must return UnconfirmedResize");
        assert!(controller.unconfirmed_resize_modes.contains(&100));

        // Absent from the OS observation: the marked display is excluded from both sides of
        // both wait predicates, so reconciliation is not blocked.
        let observed_absent = topology(vec![physical.clone(), external.clone()]);
        assert!(controller.idd_output_ids_match_actual(&observed_absent));
        assert!(controller.pending_display_mapping_outputs_present(&observed_absent));

        // Still present with a changed device name and mode: the marked display is excluded
        // from both predicates, while unmarked applied entries stay strict.
        let mut renamed_100 = confirmed_100.clone();
        renamed_100.name = r"\\.\PRISMA_IDD_100_RENUMBERED".into();
        renamed_100.width = 800;
        renamed_100.height = 600;
        let observed_renamed = topology(vec![
            physical.clone(),
            external.clone(),
            renamed_100.clone(),
        ]);
        assert!(controller.idd_output_ids_match_actual(&observed_renamed));
        assert!(controller.pending_display_mapping_outputs_present(&observed_renamed));
        let mut changed_physical = physical.clone();
        changed_physical.width += 1;
        assert!(
            !controller.pending_display_mapping_outputs_present(&topology(vec![
                changed_physical,
                external.clone(),
                renamed_100.clone(),
            ])),
            "an unmarked applied output still requires its target mode while another display is marked"
        );
        let mut unexpected_101 = confirmed_100.clone();
        unexpected_101.display_id = 101;
        unexpected_101.name = r"\\.\PRISMA_IDD_101".into();
        assert!(!controller.idd_output_ids_match_actual(&topology(vec![
            physical.clone(),
            external.clone(),
            renamed_100,
            unexpected_101,
        ])));

        let _ = controller.take_display_mapping_report();
        controller.commit_display_topology_with_observed(&observed_absent, observed_absent.clone());
        assert!(!controller.unconfirmed_resize_modes.contains(&100));
        assert!(controller.find_display(100).is_none());
        assert_eq!(topology_display_ids(&controller), vec![0, 5]);
        // Strict checking is restored after the marker is cleared: the committed absence is
        // accepted, while an observation that brings output 100 back is rejected.
        assert!(controller.idd_output_ids_match_actual(&observed_absent));
        let mut reappeared_100 = confirmed_100;
        reappeared_100.width = 800;
        reappeared_100.height = 600;
        assert!(!controller.idd_output_ids_match_actual(&topology(vec![
            physical,
            external,
            reappeared_100,
        ])));
    }

    #[test]
    fn confirmed_resize_and_remove_clear_unconfirmed_resize_marker() {
        let mut controller =
            VirtualDisplayController::new(topology(vec![physical_display(0)])).with_dry_run(true);
        controller.apply_command(create_command()).unwrap();
        controller.push_forced_idd_outcome(IddCommandOutcome::WrittenUnverified(
            "resize timeout".into(),
        ));
        controller
            .apply_command(VirtualDisplayCommand::ResizeMonitor {
                display_id: 100,
                width: 800,
                height: 600,
                refresh_hz: 60,
                dpi_scale_percent: 100,
            })
            .expect_err("unconfirmed resize must return UnconfirmedResize");
        assert!(controller.unconfirmed_resize_modes.contains(&100));

        controller
            .apply_command(VirtualDisplayCommand::ResizeMonitor {
                display_id: 100,
                width: 1024,
                height: 640,
                refresh_hz: 60,
                dpi_scale_percent: 100,
            })
            .expect("confirmed dry-run resize succeeds");
        assert!(!controller.unconfirmed_resize_modes.contains(&100));
        let observed = controller.topology().clone();
        assert!(controller.idd_output_ids_match_actual(&observed));
        let mut stale = observed;
        let stale_100 = stale
            .displays
            .iter_mut()
            .find(|display| display.display_id == 100)
            .expect("output 100 is advertised");
        stale_100.width = 800;
        stale_100.height = 600;
        assert!(!controller.idd_output_ids_match_actual(&stale));

        controller.push_forced_idd_outcome(IddCommandOutcome::WrittenUnverified(
            "resize timeout again".into(),
        ));
        controller
            .apply_command(VirtualDisplayCommand::ResizeMonitor {
                display_id: 100,
                width: 800,
                height: 600,
                refresh_hz: 60,
                dpi_scale_percent: 100,
            })
            .expect_err("unconfirmed resize must return UnconfirmedResize");
        assert!(controller.unconfirmed_resize_modes.contains(&100));
        controller
            .apply_command(VirtualDisplayCommand::RemoveMonitor { display_id: 100 })
            .expect("confirmed dry-run remove succeeds");
        assert!(!controller.unconfirmed_resize_modes.contains(&100));
    }

    #[cfg(windows)]
    #[test]
    fn physical_identity_refusal_leaves_controller_topology_and_guard_unchanged() {
        let mut display = physical_display(0);
        // An unstable device name fails closed before QDC/DXGI or ChangeDisplaySettingsExW.
        display.name = "DISPLAY0".into();
        let mut controller = VirtualDisplayController::new(topology(vec![display]));
        assert!(!controller.is_dry_run());
        let before = controller.topology().clone();
        let error = controller
            .apply_command(VirtualDisplayCommand::ResizeMonitor {
                display_id: 0,
                width: 1280,
                height: 720,
                refresh_hz: 60,
                dpi_scale_percent: 100,
            })
            .expect_err("unstable physical name must be refused");
        match error {
            VirtualDisplayError::PhysicalIdentityUnverified(detail) => {
                assert!(
                    detail.contains("not a stable Win32 monitor name"),
                    "{detail}"
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
        assert_eq!(controller.topology().displays, before.displays);
        assert_eq!(controller.mode_restore_guard.saved_device_count(), 0);
        assert!(controller.pending_capture_validation.is_none());
    }

    #[cfg(windows)]
    #[test]
    fn restore_now_rechecks_physical_identity_before_applying_saved_mode() {
        use crate::capture_dxgi_wgc::windows_dxgi::GdiPhysicalDisplayProof;

        let snapshot = GdiPhysicalDisplayProof {
            monitor_device_path: "monitor-fixture".into(),
            container_id: 0x0102_0304_0506_0708_090A_0B0C_0D0E_0F10,
        };
        assert!(
            !restore_physical_identity_matches("DISPLAY1", &snapshot),
            "an unstable device name must never match a snapshotted physical identity"
        );

        for physical_identity in [None, Some(snapshot)] {
            let mut guard = DisplayModeRestoreGuard {
                dry_run: false,
                restore_on_drop: false,
                saved_modes: BTreeMap::from([(
                    "DISPLAY1".to_string(),
                    SavedPhysicalDisplayMode {
                        devmode: windows::Win32::Graphics::Gdi::DEVMODEW::default(),
                        physical_identity,
                        original_dpi_rel: None,
                    },
                )]),
            };
            guard.restore_now();
            assert_eq!(
                guard.saved_device_count(),
                0,
                "restore_now drains the snapshot without calling apply_devmode when identity proof fails"
            );
        }
    }

    #[test]
    fn hidden_owned_display_resolves_resize_and_remove_through_owned_lease() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut controller =
            VirtualDisplayController::new(topology(vec![physical_display(0)])).with_dry_run(true);
        controller.command_log = Some(log.clone());
        let _observed = hide_owned_display_100(&mut controller);
        let log_before_resize = log.lock().expect("command log lock").len();

        controller
            .apply_command(VirtualDisplayCommand::ResizeMonitor {
                display_id: 100,
                width: 800,
                height: 600,
                refresh_hz: 60,
                dpi_scale_percent: 100,
            })
            .expect("hidden owned resize must resolve through the owned lease");
        let entries = log.lock().expect("command log lock").clone();
        let resize_entry = entries
            .iter()
            .skip(log_before_resize)
            .find(|entry| entry.get("op").and_then(Value::as_str) == Some("resize_owned"))
            .expect("resize must use resize_owned");
        assert_eq!(
            resize_entry.get("display_id").and_then(Value::as_u64),
            Some(100)
        );
        assert_eq!(resize_entry.get("width").and_then(Value::as_u64), Some(800));
        assert_eq!(
            resize_entry.get("height").and_then(Value::as_u64),
            Some(600)
        );
        assert!(
            command_ids(&log, "resize").is_empty(),
            "hidden owned resize must not take the non-owned resize path"
        );
        assert!(
            controller
                .topology()
                .displays
                .iter()
                .all(|d| d.display_id != 100)
        );
        assert!(controller.owns_virtual_display(100));
        assert!(
            controller
                .pending_capture_validation
                .as_ref()
                .is_some_and(|validation| validation.removed.contains(&100))
        );

        controller
            .apply_command(VirtualDisplayCommand::RemoveMonitor { display_id: 100 })
            .expect("hidden owned remove must resolve through the owned lease");
        assert_eq!(command_ids(&log, "remove_owned"), vec![100]);
        assert!(!controller.owns_virtual_display(100));
        assert!(controller.session_owned_display_ids().is_empty());
        assert!(
            controller
                .topology()
                .displays
                .iter()
                .all(|d| d.display_id != 100)
        );
    }

    #[test]
    fn hidden_owned_command_failures_and_benign_targets_are_classified() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let initial = topology(vec![
            physical_display(0),
            preexisting_virtual_display(5, false),
        ]);
        let mut controller = VirtualDisplayController::new(initial).with_dry_run(true);
        controller.command_log = Some(log.clone());
        let _observed = hide_owned_display_100(&mut controller);

        for (display_id, expected) in [
            (999_u32, "DisplayNotFound"),
            (5_u32, "NotOwnedVirtualDisplay"),
        ] {
            let resize_err = controller
                .apply_command(VirtualDisplayCommand::ResizeMonitor {
                    display_id,
                    width: 800,
                    height: 600,
                    refresh_hz: 60,
                    dpi_scale_percent: 100,
                })
                .expect_err("unknown or unowned resize target must still fail");
            assert!(
                format!("{resize_err:?}").contains(expected),
                "unexpected resize error for {display_id}: {resize_err:?}"
            );
            let remove_err = controller
                .apply_command(VirtualDisplayCommand::RemoveMonitor { display_id })
                .expect_err("unknown or non-owned remove target must still fail");
            assert!(
                format!("{remove_err:?}").contains(expected),
                "unexpected remove error for {display_id}: {remove_err:?}"
            );
        }
        let physical_remove = controller
            .apply_command(VirtualDisplayCommand::RemoveMonitor { display_id: 0 })
            .expect_err("physical monitor removal must stay rejected");
        assert!(matches!(
            physical_remove,
            VirtualDisplayError::NotVirtualDisplay(0)
        ));
        // Physical resize keeps its existing non-owned behavior and never uses the owned lease.
        controller
            .apply_command(VirtualDisplayCommand::ResizeMonitor {
                display_id: 0,
                width: 1280,
                height: 720,
                refresh_hz: 60,
                dpi_scale_percent: 100,
            })
            .expect("physical resize stays allowed");
        assert!(command_ids(&log, "remove_owned").is_empty());
        assert!(!command_ids(&log, "resize_owned").contains(&0));
        assert!(controller.owns_virtual_display(100));
        assert!(
            controller
                .topology()
                .displays
                .iter()
                .all(|d| d.display_id != 100)
        );
    }

    #[test]
    fn unconfirmed_hidden_owned_remove_stays_removal_pending_and_hidden() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut controller =
            VirtualDisplayController::new(topology(vec![physical_display(0)])).with_dry_run(true);
        controller.command_log = Some(log.clone());
        let observed = hide_owned_display_100(&mut controller);
        controller.push_forced_idd_outcome(IddCommandOutcome::WrittenUnverified(
            "remove timeout".into(),
        ));
        controller
            .apply_command(VirtualDisplayCommand::RemoveMonitor { display_id: 100 })
            .expect("unconfirmed hidden owned remove still returns Ok");
        assert_eq!(command_ids(&log, "remove_owned"), vec![100]);
        assert!(controller.owns_virtual_display(100));
        assert_eq!(
            controller.idd_ownership.get(&100),
            Some(&IddOwnershipState::RemovalPending)
        );
        assert!(
            controller
                .topology()
                .displays
                .iter()
                .all(|d| d.display_id != 100)
        );

        // The OS still enumerating 100 must neither release ownership nor re-advertise it.
        controller.commit_display_topology_with_observed(&observed, observed.clone());
        assert!(controller.owns_virtual_display(100));
        assert!(
            controller
                .topology()
                .displays
                .iter()
                .all(|d| d.display_id != 100),
            "RemovalPending must stay hidden even when the OS still enumerates the output"
        );

        // A committed OS snapshot without 100 proves disappearance and releases ownership.
        let absent = topology(vec![physical_display(0)]);
        controller.commit_display_topology_with_observed(&absent, absent.clone());
        assert!(!controller.owns_virtual_display(100));
    }

    #[test]
    fn incomplete_commit_preserves_removal_pending_identity_and_pending_cleanup() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let initial = topology(vec![
            physical_display(0),
            preexisting_virtual_display(5, false),
        ]);
        let mut controller = VirtualDisplayController::new(initial).with_dry_run(true);
        controller.command_log = Some(log.clone());
        controller.idd_identities.insert(
            5,
            IddControlResponse {
                display_id: 5,
                has_os_identity: true,
                ..Default::default()
            },
        );
        controller.apply_command(create_command()).unwrap();
        controller
            .forced_idd_outcomes
            .push_back(IddCommandOutcome::WrittenUnverified(
                "remove timeout".into(),
            ));
        controller
            .apply_command(VirtualDisplayCommand::RemoveMonitor { display_id: 100 })
            .unwrap();
        assert_eq!(
            controller.idd_ownership.get(&100),
            Some(&IddOwnershipState::RemovalPending)
        );
        // An unconfirmed create of the next output leaves a pending cleanup record.
        controller
            .forced_idd_outcomes
            .push_back(IddCommandOutcome::WrittenUnverified(
                "create timeout".into(),
            ));
        assert!(controller.apply_command(create_command()).is_err());
        assert!(controller.pending_idd_cleanup.contains_key(&101));
        // Model a teardown remove attempt whose outcome is still unconfirmed: from here on only a
        // complete OS absence may release the pending cleanup record.
        controller
            .pending_idd_cleanup
            .get_mut(&101)
            .expect("pending cleanup record")
            .remove_attempted = true;

        // Two identical incomplete snapshots omit every virtual output. Absence in an incomplete
        // enumeration is not disappearance evidence and must not release lifecycle state.
        let incomplete_absent = topology(vec![physical_display(0)]);
        for _ in 0..2 {
            controller.commit_display_topology_with_observed_and_completeness(
                &incomplete_absent,
                incomplete_absent.clone(),
                false,
            );
            assert_eq!(
                controller.idd_ownership.get(&100),
                Some(&IddOwnershipState::RemovalPending),
                "incomplete absence must not release RemovalPending ownership"
            );
            assert!(controller.owns_virtual_display(100));
            assert!(
                controller.idd_identities.contains_key(&5),
                "incomplete absence must not drop recorded driver identities"
            );
            assert!(
                controller.pending_idd_cleanup.contains_key(&101),
                "incomplete absence must not release pending-create cleanup"
            );
            assert_eq!(topology_display_ids(&controller), vec![0]);
            assert!(controller.find_display(100).is_none());
        }

        // A complete snapshot that enumerates 100 again must keep it withheld while ownership is
        // still RemovalPending, and release only cleanup proven gone by complete absence.
        let observed_with_100 = topology(vec![
            physical_display(0),
            preexisting_virtual_display(5, false),
            virtual_display_with_mode(100, 1280, 720, 60, 100),
        ]);
        controller.commit_display_topology_with_observed_and_completeness(
            &observed_with_100,
            observed_with_100.clone(),
            true,
        );
        assert_eq!(
            controller.idd_ownership.get(&100),
            Some(&IddOwnershipState::RemovalPending)
        );
        assert_eq!(topology_display_ids(&controller), vec![0, 5]);
        assert!(controller.find_display(100).is_none());
        assert!(controller.idd_identities.contains_key(&5));
        assert!(controller.pending_idd_cleanup.is_empty());

        let complete_absent = topology(vec![physical_display(0)]);
        controller.commit_display_topology_with_observed_and_completeness(
            &complete_absent,
            complete_absent.clone(),
            true,
        );
        assert!(controller.idd_ownership.is_empty());
        assert!(!controller.owns_virtual_display(100));
        assert!(!controller.idd_identities.contains_key(&5));
    }

    #[test]
    fn removal_pending_owned_output_is_excluded_from_revalidation() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut controller =
            VirtualDisplayController::new(topology(vec![physical_display(0)])).with_dry_run(true);
        controller.command_log = Some(log.clone());
        let observed = hide_owned_display_100(&mut controller);
        controller.push_forced_idd_outcome(IddCommandOutcome::WrittenUnverified(
            "remove timeout".into(),
        ));
        controller
            .apply_command(VirtualDisplayCommand::RemoveMonitor { display_id: 100 })
            .expect("unconfirmed hidden owned remove still returns Ok");
        assert_eq!(
            controller.idd_ownership.get(&100),
            Some(&IddOwnershipState::RemovalPending)
        );

        // A later command replaces pending capture validation while the OS still enumerates
        // 100; revalidation must keep the removal-pending output out of its returned topology.
        controller
            .apply_command(VirtualDisplayCommand::ResizeMonitor {
                display_id: 0,
                width: 1280,
                height: 720,
                refresh_hz: 60,
                dpi_scale_percent: 100,
            })
            .expect("physical resize stays allowed");
        let validated = controller
            .try_revalidate_pending_display_mapping_with_capture(&observed, |_| Ok(()))
            .expect("revalidation succeeds for the physical output");
        assert!(
            validated
                .displays
                .iter()
                .all(|display| display.display_id != 100),
            "a RemovalPending output must stay hidden after a later unreported revalidation"
        );
        assert!(
            validated
                .displays
                .iter()
                .any(|display| display.display_id == 0)
        );
        assert!(controller.owns_virtual_display(100));

        // Without pending capture validation the same removal-pending filter applies.
        controller.pending_capture_validation = None;
        let validated = controller
            .try_revalidate_pending_display_mapping_with_capture(&observed, |_| Ok(()))
            .expect("revalidation without pending validation succeeds");
        assert!(
            validated
                .displays
                .iter()
                .all(|display| display.display_id != 100),
            "a RemovalPending output must stay hidden without pending capture validation"
        );

        // A pending mapping report follows the same removal-pending filter.
        controller.pending_display_mapping_report = Some(DisplayMappingReport {
            request_id: 7,
            entries: Vec::new(),
        });
        let validated = controller
            .try_revalidate_pending_display_mapping_with_capture(&observed, |_| Ok(()))
            .expect("mapping revalidation succeeds");
        assert!(
            validated
                .displays
                .iter()
                .all(|display| display.display_id != 100),
            "a RemovalPending output must stay hidden during mapping revalidation"
        );
        assert!(controller.owns_virtual_display(100));
        assert_eq!(
            controller.idd_ownership.get(&100),
            Some(&IddOwnershipState::RemovalPending)
        );
    }

    #[test]
    fn windows_dpi_quantize_and_relative_step_match_ccd_table() {
        assert_eq!(quantize_windows_dpi_percent(100), 100);
        assert_eq!(quantize_windows_dpi_percent(112), 100);
        assert_eq!(quantize_windows_dpi_percent(113), 125);
        assert_eq!(quantize_windows_dpi_percent(198), 200);
        assert_eq!(quantize_windows_dpi_percent(212), 200);
        assert_eq!(quantize_windows_dpi_percent(999), 500);

        // Recommended = 100% (min_rel = 0), target 200% -> step +4.
        assert_eq!(compute_dpi_relative_step(0, 0, 6, 200), Some(4));
        assert_eq!(compute_dpi_relative_step(0, 4, 6, 200), None);
        // Recommended = 150% (min_rel = -2), target 200% -> step +2; target 100% -> step -2.
        assert_eq!(compute_dpi_relative_step(-2, 0, 4, 200), Some(2));
        assert_eq!(compute_dpi_relative_step(-2, 0, 4, 100), Some(-2));
        // Clamped to max_rel.
        assert_eq!(compute_dpi_relative_step(-2, 0, 1, 300), Some(1));
        assert_eq!(compute_dpi_relative_step(1, 0, 3, 200), None);
    }

    #[test]
    fn plan_windows_desktop_layout_shifts_primary_to_origin_and_pushes_overlaps() {
        let entry =
            |idx: u32,
             did: u32,
             req_x: i32,
             req_w: u32,
             req_h: u32,
             dpi: u16,
             is_primary: bool,
             status: DisplayMappingStatus| prismadesk_proto::DisplayMappingEntry {
                display_index: idx,
                requested: ClientMonitorSpec {
                    display_index: idx,
                    desktop_x: req_x,
                    desktop_y: 0,
                    width: req_w,
                    height: req_h,
                    refresh_hz: 60,
                    dpi_scale_percent: dpi,
                    is_primary,
                },
                applied: Some(DisplayDescriptor {
                    display_id: did,
                    name: format!("\\\\.\\DISPLAY{did}"),
                    gpu_adapter_name: "gpu".into(),
                    is_primary: false,
                    is_virtual_idd: did >= 100,
                    is_seamless_sandbox: false,
                    desktop_x: 0,
                    desktop_y: 0,
                    width: req_w,
                    height: req_h,
                    refresh_hz: 60,
                    dpi_scale_percent: 100,
                    hdr_enabled: false,
                }),
                status,
                detail: String::new(),
            };
        let report = DisplayMappingReport {
            request_id: 1,
            entries: vec![
                entry(
                    0,
                    101,
                    500,
                    1920,
                    1080,
                    100,
                    false,
                    DisplayMappingStatus::Degraded,
                ),
                entry(
                    1,
                    1,
                    2420,
                    3024,
                    1964,
                    200,
                    true,
                    DisplayMappingStatus::Degraded,
                ),
                entry(
                    2,
                    102,
                    4000,
                    3840,
                    2160,
                    198,
                    false,
                    DisplayMappingStatus::Degraded,
                ),
            ],
        };
        let actual = DisplayTopology {
            displays: report
                .entries
                .iter()
                .filter_map(|e| e.applied.clone())
                .collect(),
            privacy_blank_screen: false,
        };
        let plans = plan_windows_desktop_layout(&report, &actual);
        assert_eq!(plans.len(), 3);
        assert_eq!((plans[1].x, plans[1].y), (0, 0));
        assert_eq!(plans[1].target_dpi_percent, 200);
        assert_eq!(plans[0].x, -1920);
        assert_eq!(plans[2].target_dpi_percent, 200);
        // Verify zero overlap across all planned rectangles.
        for i in 0..plans.len() {
            for j in (i + 1)..plans.len() {
                let ax2 = i64::from(plans[i].x) + i64::from(plans[i].width);
                let ay2 = i64::from(plans[i].y) + i64::from(plans[i].height);
                let bx2 = i64::from(plans[j].x) + i64::from(plans[j].width);
                let by2 = i64::from(plans[j].y) + i64::from(plans[j].height);
                let overlap = i64::from(plans[i].x) < bx2
                    && i64::from(plans[j].x) < ax2
                    && i64::from(plans[i].y) < by2
                    && i64::from(plans[j].y) < ay2;
                assert!(!overlap, "plan {i} overlaps plan {j}: {plans:?}");
            }
        }
    }

    #[test]
    fn plan_windows_desktop_layout_pairs_renumbered_physical_output_by_name() {
        let provisional = DisplayDescriptor {
            display_id: 7,
            name: "\\\\.\\DISPLAY1".into(),
            gpu_adapter_name: "gpu".into(),
            is_primary: true,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x: 0,
            desktop_y: 0,
            width: 3024,
            height: 1964,
            refresh_hz: 60,
            dpi_scale_percent: 200,
            hdr_enabled: false,
        };
        let actual_renumbered = DisplayDescriptor {
            display_id: 42,
            ..provisional.clone()
        };
        let report = DisplayMappingReport {
            request_id: 9,
            entries: vec![prismadesk_proto::DisplayMappingEntry {
                display_index: 0,
                requested: ClientMonitorSpec {
                    display_index: 0,
                    desktop_x: 100,
                    desktop_y: 50,
                    width: 3024,
                    height: 1964,
                    refresh_hz: 60,
                    dpi_scale_percent: 200,
                    is_primary: true,
                },
                applied: Some(provisional),
                status: DisplayMappingStatus::Exact,
                detail: String::new(),
            }],
        };
        let actual = DisplayTopology {
            displays: vec![actual_renumbered],
            privacy_blank_screen: false,
        };
        let plans = plan_windows_desktop_layout(&report, &actual);
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].display_id, 42);
        assert_eq!(plans[0].device_name, "\\\\.\\DISPLAY1");
        assert_eq!((plans[0].x, plans[0].y), (0, 0));
    }

    fn make_layout_entry(
        idx: u32,
        did: u32,
        is_virtual_idd: bool,
        req_x: i32,
        req_y: i32,
        req_w: u32,
        req_h: u32,
        req_hz: u16,
        actual_hz: u16,
        requested_primary: bool,
        actual_primary: bool,
    ) -> prismadesk_proto::DisplayMappingEntry {
        prismadesk_proto::DisplayMappingEntry {
            display_index: idx,
            requested: ClientMonitorSpec {
                display_index: idx,
                desktop_x: req_x,
                desktop_y: req_y,
                width: req_w,
                height: req_h,
                refresh_hz: req_hz,
                dpi_scale_percent: 200,
                is_primary: requested_primary,
            },
            applied: Some(DisplayDescriptor {
                display_id: did,
                name: format!("\\\\.\\DISPLAY{did}"),
                gpu_adapter_name: "gpu".into(),
                is_primary: actual_primary,
                is_virtual_idd,
                is_seamless_sandbox: false,
                desktop_x: 0,
                desktop_y: 0,
                width: req_w,
                height: req_h,
                refresh_hz: actual_hz,
                dpi_scale_percent: 200,
                hdr_enabled: false,
            }),
            status: DisplayMappingStatus::Degraded,
            detail: String::new(),
        }
    }

    #[test]
    fn plan_windows_desktop_layout_strictly_honors_requested_primary_regardless_of_refresh() {
        let report = DisplayMappingReport {
            request_id: 10,
            entries: vec![
                // Requested primary (Mac built-in 120Hz IDD)
                make_layout_entry(0, 111, true, 0, 0, 3024, 1964, 120, 120, true, false),
                // Physical 4K@60Hz reused for a requested 160Hz screen
                make_layout_entry(1, 1, false, -2432, -2160, 3840, 2160, 160, 60, false, true),
                // Virtual 4K@160Hz IDD screen
                make_layout_entry(
                    2, 112, true, 1408, -2160, 3840, 2160, 160, 160, false, false,
                ),
            ],
        };
        let actual = DisplayTopology {
            displays: report
                .entries
                .iter()
                .filter_map(|e| e.applied.clone())
                .collect(),
            privacy_blank_screen: false,
        };
        let plans = plan_windows_desktop_layout(&report, &actual);
        assert_eq!(plans.len(), 3);
        // Requested primary (120Hz IDD) remains anchored at (0, 0) even with a 160Hz secondary.
        assert_eq!(plans[0].display_id, 111);
        assert_eq!((plans[0].x, plans[0].y), (0, 0));
        assert!(plans[0].is_primary);
        assert_eq!(plans[0].refresh_hz, 120);
        // Secondaries preserve exact relative coordinates without overlap.
        assert_eq!((plans[1].x, plans[1].y), (-2432, -2160));
        assert!(!plans[1].is_primary);
        assert_eq!((plans[2].x, plans[2].y), (1408, -2160));
        assert!(!plans[2].is_primary);
        assert_eq!(plans[2].refresh_hz, 160);
        let rects: Vec<_> = plans
            .iter()
            .map(|p| (p.x, p.y, p.width, p.height))
            .collect();
        assert!(rects_edge_connected(&rects));
        for i in 0..rects.len() {
            for j in (i + 1)..rects.len() {
                assert!(
                    !rects_overlap_i64(rects[i], rects[j]),
                    "plan {i} overlaps plan {j}: {plans:?}"
                );
            }
        }
    }

    #[test]
    fn plan_windows_desktop_layout_keeps_requested_primary_when_already_highest_or_tied() {
        // Equal refresh rates (both 120Hz): keep requested primary.
        let tied = DisplayMappingReport {
            request_id: 11,
            entries: vec![
                make_layout_entry(0, 111, true, 0, 0, 3024, 1964, 120, 120, true, true),
                make_layout_entry(1, 112, true, 3024, 0, 3840, 2160, 120, 120, false, false),
            ],
        };
        let tied_actual = DisplayTopology {
            displays: tied
                .entries
                .iter()
                .filter_map(|e| e.applied.clone())
                .collect(),
            privacy_blank_screen: false,
        };
        let tied_plans = plan_windows_desktop_layout(&tied, &tied_actual);
        assert_eq!((tied_plans[0].x, tied_plans[0].y), (0, 0));
        assert!(tied_plans[0].is_primary);
        assert!(!tied_plans[1].is_primary);

        // Requested primary already fastest (160Hz physical vs 120Hz virtual): keep requested.
        let fastest = DisplayMappingReport {
            request_id: 12,
            entries: vec![
                make_layout_entry(0, 1, false, 0, 0, 3840, 2160, 160, 160, true, true),
                make_layout_entry(1, 111, true, 3840, 0, 3024, 1964, 120, 120, false, false),
            ],
        };
        let fastest_actual = DisplayTopology {
            displays: fastest
                .entries
                .iter()
                .filter_map(|e| e.applied.clone())
                .collect(),
            privacy_blank_screen: false,
        };
        let fastest_plans = plan_windows_desktop_layout(&fastest, &fastest_actual);
        assert_eq!((fastest_plans[0].x, fastest_plans[0].y), (0, 0));
        assert!(fastest_plans[0].is_primary);
        assert!(!fastest_plans[1].is_primary);
    }

    #[test]
    fn plan_windows_desktop_layout_does_not_promote_virtual_over_requested_primary_on_max_refresh()
    {
        let report = DisplayMappingReport {
            request_id: 13,
            entries: vec![
                make_layout_entry(0, 111, true, 0, 0, 3024, 1964, 120, 120, true, false),
                make_layout_entry(1, 1, false, -3840, 0, 3840, 2160, 160, 160, false, true),
                make_layout_entry(2, 112, true, 3024, 0, 3840, 2160, 160, 160, false, false),
            ],
        };
        let actual = DisplayTopology {
            displays: report
                .entries
                .iter()
                .filter_map(|e| e.applied.clone())
                .collect(),
            privacy_blank_screen: false,
        };
        let plans = plan_windows_desktop_layout(&report, &actual);
        assert_eq!(plans[0].display_id, 111);
        assert!(plans[0].is_primary);
        assert_eq!((plans[0].x, plans[0].y), (0, 0));
        assert!(!plans[1].is_primary);
        assert!(!plans[2].is_primary);
    }

    #[test]
    fn plan_windows_desktop_layout_snaps_degraded_sizes_edge_connected_without_gaps_or_overlap() {
        let mut entry_left =
            make_layout_entry(1, 1, false, -3840, 0, 3840, 2160, 60, 60, false, false);
        if let Some(actual) = entry_left.applied.as_mut() {
            actual.width = 2560;
            actual.height = 1440;
        }
        let mut entry_right =
            make_layout_entry(2, 112, true, 3024, 0, 3840, 2160, 120, 120, false, false);
        if let Some(actual) = entry_right.applied.as_mut() {
            actual.width = 1920;
            actual.height = 1080;
        }
        let report = DisplayMappingReport {
            request_id: 15,
            entries: vec![
                make_layout_entry(0, 111, true, 0, 0, 3024, 1964, 120, 120, true, false),
                entry_left,
                entry_right,
            ],
        };
        let actual = DisplayTopology {
            displays: report
                .entries
                .iter()
                .filter_map(|e| e.applied.clone())
                .collect(),
            privacy_blank_screen: false,
        };
        let plans = plan_windows_desktop_layout(&report, &actual);
        assert_eq!(plans[0].display_id, 111);
        assert_eq!((plans[0].x, plans[0].y), (0, 0));
        assert!(plans[0].is_primary);
        // Degraded left screen snaps flush to x = -2560 (no 1280px gap); right screen touches x = 3024.
        assert_eq!((plans[1].x, plans[1].y), (-2560, 0));
        assert_eq!((plans[2].x, plans[2].y), (3024, 0));
        let rects: Vec<_> = plans
            .iter()
            .map(|p| (p.x, p.y, p.width, p.height))
            .collect();
        assert!(rects_edge_connected(&rects));
        for i in 0..rects.len() {
            for j in (i + 1)..rects.len() {
                assert!(!rects_overlap_i64(rects[i], rects[j]));
            }
        }
    }

    #[test]
    fn reconcile_unscheduled_sources_avoids_origin_conflict_corner_contact_and_gaps() {
        // T-shaped planned layout: primary at (0,0) and rightmost 4K panel elevated at (1408, -2160).
        let planned = [
            (0, 0, 3024, 1964),
            (-2432, -2160, 3840, 2160),
            (1408, -2160, 3840, 2160),
        ];
        // Extra 0: old physical primary stuck at (0,0). Extra 1: disconnected orphan island.
        let mut extras = [(0, 0, 1920, 1080), (20_000, 5_000, 1280, 720)];
        let changed = reconcile_unscheduled_source_positions(&planned, &mut extras);
        assert_eq!(changed, 2);
        // Attached flush to rightmost edge (1408 + 3840 = 5248) sharing top y = -2160 (full edge contact).
        assert_eq!(extras[0], (5248, -2160, 1920, 1080));
        assert_eq!(extras[1], (5248 + 1920, -2160, 1280, 720));
        let mut all = planned.to_vec();
        all.extend_from_slice(&extras);
        assert!(rects_edge_connected(&all));
        assert_eq!(
            all.iter().filter(|&&(x, y, _, _)| x == 0 && y == 0).count(),
            1
        );
        for i in 0..all.len() {
            for j in (i + 1)..all.len() {
                assert!(!rects_overlap_i64(all[i], all[j]));
            }
        }

        // First extra legitimately occupies the right edge untouched; the second extra conflicts
        // with (0, 0) and must land after extras[0] (at 3840, 0) rather than overlapping it.
        let planned_single = [(0, 0, 1920, 1080)];
        let mut extras_mixed = [(1920, 0, 1920, 1080), (0, 0, 1280, 720)];
        let changed_mixed = reconcile_unscheduled_source_positions(&planned_single, &mut extras_mixed);
        assert_eq!(changed_mixed, 1);
        assert_eq!(extras_mixed[0], (1920, 0, 1920, 1080));
        assert_eq!(extras_mixed[1], (3840, 0, 1280, 720));
        let mut all_mixed = planned_single.to_vec();
        all_mixed.extend_from_slice(&extras_mixed);
        assert!(rects_edge_connected(&all_mixed));
        assert_eq!(
            all_mixed
                .iter()
                .filter(|&&(x, y, _, _)| x == 0 && y == 0)
                .count(),
            1
        );
        for i in 0..all_mixed.len() {
            for j in (i + 1)..all_mixed.len() {
                assert!(!rects_overlap_i64(all_mixed[i], all_mixed[j]));
            }
        }
    }

    #[test]
    fn compute_connected_windows_positions_recovers_connectivity_after_overlap_push() {
        // Anchor at (0,0) 1920x1080; monitor 1 sits right of anchor but expands to 2560x1440;
        // monitor 2 sits to the right of monitor 1's requested box (3840, 0) and monitor 3
        // starts above monitor 1 slightly overlapping on a degraded size, risking detachment.
        let specs = [
            (0, 0, 1920, 1080, 1920, 1080),
            (1920, 0, 1920, 1080, 2560, 1440),
            (3840, 0, 1920, 1080, 1920, 1080),
            (2000, -1080, 1920, 1080, 1280, 1024),
        ];
        let positions = compute_connected_windows_positions(0, &specs);
        assert_eq!(positions[0], (0, 0));
        let rects: Vec<(i32, i32, u32, u32)> = positions
            .iter()
            .zip(specs.iter())
            .map(|(&(x, y), &(_, _, _, _, aw, ah))| (x, y, aw, ah))
            .collect();
        assert!(rects_edge_connected(&rects));
        for i in 0..rects.len() {
            for j in (i + 1)..rects.len() {
                assert!(!rects_overlap_i64(rects[i], rects[j]));
            }
        }

        // Also exercise the post-overlap-push reconnect branch directly: three monitors where
        // monitor 2 is originally attached only to monitor 1's bottom edge, and monitor 1's
        // actual width grows wide enough that pushing overlaps can separate components.
        let chain_specs = [
            (0, 0, 1920, 1080, 1920, 1080),
            (1920, 0, 1000, 1080, 3000, 1080),
            (1920, 1080, 1000, 1080, 1000, 1080),
            (2920, 1080, 1000, 1080, 1000, 1080),
        ];
        let chain_pos = compute_connected_windows_positions(0, &chain_specs);
        assert_eq!(chain_pos[0], (0, 0));
        let chain_rects: Vec<(i32, i32, u32, u32)> = chain_pos
            .iter()
            .zip(chain_specs.iter())
            .map(|(&(x, y), &(_, _, _, _, aw, ah))| (x, y, aw, ah))
            .collect();
        assert!(rects_edge_connected(&chain_rects));
        for i in 0..chain_rects.len() {
            for j in (i + 1)..chain_rects.len() {
                assert!(!rects_overlap_i64(chain_rects[i], chain_rects[j]));
            }
        }
    }

    #[test]
    fn physical_hotplug_commit_updates_arrived_virtual_layout_without_changing_ownership() {
        let initial = topology(vec![physical_display(0)]);
        let mut controller = VirtualDisplayController::new(initial).with_dry_run(true);
        controller.apply_command(create_command()).unwrap();
        // Promote owned virtual 100 to Appeared via a complete OS commit.
        let mut arrived_virtual = preexisting_virtual_display(100, false);
        arrived_virtual.name = r"\\.\DISPLAY2".into();
        arrived_virtual.desktop_x = 1920;
        arrived_virtual.desktop_y = 0;
        arrived_virtual.width = 1920;
        arrived_virtual.height = 1080;
        arrived_virtual.is_primary = false;
        let observed = topology(vec![physical_display(0), arrived_virtual.clone()]);
        controller.commit_display_topology_with_observed(&observed, observed.clone());
        assert_eq!(
            controller.idd_ownership.get(&100),
            Some(&IddOwnershipState::Appeared)
        );

        // User swaps primary on host: virtual 100 moves to (0, 0) primary, physical 0 moves to (-1920, 0).
        let mut moved_physical = physical_display(0);
        moved_physical.is_primary = false;
        moved_physical.desktop_x = -1920;
        let mut promoted_virtual = arrived_virtual;
        promoted_virtual.is_primary = true;
        promoted_virtual.desktop_x = 0;
        controller
            .commit_physical_display_topology(topology(vec![moved_physical, promoted_virtual]));
        assert_eq!(
            controller.idd_ownership.get(&100),
            Some(&IddOwnershipState::Appeared)
        );
        let virt = controller.find_display(100).expect("virtual 100 present");
        assert!(virt.is_primary);
        assert_eq!((virt.desktop_x, virt.desktop_y), (0, 0));
        assert!(virt.is_virtual_idd);
        assert_eq!(virt.name, r"\\.\DISPLAY2");
        let phys = controller.find_display(0).expect("physical 0 present");
        assert!(!phys.is_primary);
        assert_eq!((phys.desktop_x, phys.desktop_y), (-1920, 0));
    }

    #[test]
    fn sweep_persisted_idd_leases_retires_dead_entries_and_keeps_transport_errors() {
        let dir = std::env::temp_dir().join(format!(
            "prismadesk-idd-lease-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let path = dir.join("idd_leases.json");
        let initial = vec![
            PersistedIddLease {
                display_id: 101,
                owner_token: "tok-applied".into(),
                pid: 1111,
            },
            PersistedIddLease {
                display_id: 102,
                owner_token: "tok-missing".into(),
                pid: 2222,
            },
            PersistedIddLease {
                display_id: 103,
                owner_token: "tok-mismatch".into(),
                pid: 3333,
            },
            PersistedIddLease {
                display_id: 104,
                owner_token: "tok-offline".into(),
                pid: 4444,
            },
            PersistedIddLease {
                display_id: 105,
                owner_token: "tok-current".into(),
                pid: 9999,
            },
        ];
        save_persisted_leases_at(&path, &initial);

        let mut sent = Vec::new();
        let removed = sweep_persisted_idd_leases_with(&path, false, 9999, |req_id, payload| {
            let did = payload["display_id"].as_u64().unwrap() as u32;
            sent.push((
                req_id,
                did,
                payload["owner_token"].as_str().unwrap().to_string(),
            ));
            match did {
                101 => IddCommandOutcome::Applied(IddControlResponse {
                    request_id: req_id,
                    op: "remove_owned".into(),
                    display_id: 101,
                    ok: true,
                    ..Default::default()
                }),
                102 => IddCommandOutcome::Rejected("display_not_found".into()),
                103 => IddCommandOutcome::Rejected("ownership_mismatch".into()),
                104 => IddCommandOutcome::NotSent("pipe busy".into()),
                _ => panic!("unexpected display_id {did}"),
            }
        });
        assert_eq!(
            removed, 1,
            "only Applied counts as a departed virtual display"
        );
        assert_eq!(
            sent.len(),
            4,
            "current pid must be skipped when include_current_pid is false"
        );

        let remaining = load_persisted_leases_at(&path);
        assert_eq!(
            remaining,
            vec![
                PersistedIddLease {
                    display_id: 104,
                    owner_token: "tok-offline".into(),
                    pid: 4444,
                },
                PersistedIddLease {
                    display_id: 105,
                    owner_token: "tok-current".into(),
                    pid: 9999,
                },
            ]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn should_reset_idd_spares_single_headless_monitor_and_catches_orphans() {
        assert!(!should_reset_idd_for_active_monitors(0, 1));
        assert!(!should_reset_idd_for_active_monitors(1, 1));
        assert!(should_reset_idd_for_active_monitors(2, 2));
        assert!(should_reset_idd_for_active_monitors(1, 2));
        assert!(should_reset_idd_for_active_monitors(8, 9));
    }
}
