//! Seamless RemoteApp engine: application catalog scanning, sandboxed process launching and
//! Win32 window-tree tracking.
//!
//! Seamless APP mode streams individual applications instead of a whole desktop. This module
//! owns the host half:
//!
//! - Catalog scanning: [`scan_installed_apps`] walks the per-machine and per-user Start Menu
//!   `Programs` folders (`.lnk`, `.exe`) and `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\App
//!
//Paths` (via `advapi32.dll`) to produce deterministic [`prismadesk_proto::RemoteAppEntry`] items.
//! - Launching: [`SeamlessAppController::handle_command`] launches an app, optionally allocating
//!   an IDD sandbox virtual display through [`VirtualDisplayController`], and registers its PID
//!   with [`SeamlessWindowTracker`].
//! - Window-tree synchronization: [`SeamlessAppController::poll_os_window_diffs`] snapshots
//!   visible top-level windows with `EnumWindows`, and
//!   [`SeamlessWindowTracker::reconcile_snapshot`] diffs them into
//[`prismadesk_proto::SeamlessWindowEvent`]s,
//!   classifying main windows, popup menus (`#32768`), combo dropdowns (`ComboLBox`), tooltips
//!   (`tooltips_class32`) and dialogs (`#32770`).
//!
//! Windows owned by an already-tracked window are followed even when their process ID is not in
//! the tracked set, which keeps cross-process COM file dialogs and system popup menus attached
//! to the application. Commands that target an untracked `window_id` are rejected before any OS
//! call is made.
//!
//! Platform support: catalog deduplication, classification and tracking logic are
//! platform-independent; Win32 enumeration, window commands and registry scanning are
//! `#[cfg(windows)]`. On other targets (and in dry-run mode) process spawning returns a synthetic
//! PID and OS calls are skipped.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use prismadesk_proto::{
    RemoteAppEntry, SeamlessClientCommand, SeamlessWindowEvent, SeamlessWindowKind,
    SeamlessWindowMetadata, WindowBounds,
};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tracing::{debug, info, warn};

use crate::virtual_display::VirtualDisplayController;

/// Errors returned while launching seamless applications or allocating virtual displays.
#[derive(Debug, Error)]
pub enum SeamlessError {
    /// No catalog entry matches the requested `app_id` and no path override was supplied.
    #[error("application not found in catalog: {0}")]
    AppNotFound(String),
    /// Spawning the executable at `path` failed; `reason` is the OS error.
    #[error("failed to launch process '{path}': {reason}")]
    LaunchFailed { path: String, reason: String },
    /// The referenced seamless window handle (`0x...` hex) is not tracked.
    #[error("tracked seamless window not found: 0x{0:x}")]
    WindowNotFound(u64),
    /// A virtual-display sandbox operation failed.
    #[error("virtual display sandbox error: {0}")]
    VirtualDisplay(String),
}

/// Classifies a Win32 `HWND` into a [`SeamlessWindowKind`] from its class name and style flags.
///
/// Classes are checked in this order, case-insensitively unless noted: popup menus (`#32768`
/// exact, Qt drop-shadow popup helpers, names containing `popup` or `menu`), combo dropdowns
/// (`ComboLBox`, names containing `dropdown`), tooltips (`tooltips_class32`, names containing
/// `tooltip`), dialogs (`#32770` exact, names containing `dialog`). Anything else with an owner,
/// `WS_EX_TOOLWINDOW`, or without `WS_CAPTION` is a `SecondaryWindow`; the remainder is a
/// `MainWindow`.
pub fn classify_window_kind(
    class_name: &str,
    owner_hwnd: u64,
    is_tool_window: bool,
    has_caption: bool,
) -> SeamlessWindowKind {
    let lower = class_name.to_ascii_lowercase();
    if class_name == "#32768"
        || lower.contains("popup")
        || lower.contains("menu")
        || lower == "qt5qwindowpopupdropshadowsavebits"
        || lower == "qt6qwindowpopupdropshadowsavebits"
    {
        return SeamlessWindowKind::PopupMenu;
    }
    if class_name.eq_ignore_ascii_case("ComboLBox")
        || lower.contains("dropdown")
        || lower.contains("combolbox")
    {
        return SeamlessWindowKind::ComboDropdown;
    }
    if class_name.eq_ignore_ascii_case("tooltips_class32") || lower.contains("tooltip") {
        return SeamlessWindowKind::Tooltip;
    }
    if class_name == "#32770" || lower.contains("dialog") {
        return SeamlessWindowKind::Dialog;
    }
    if owner_hwnd != 0 || is_tool_window || !has_caption {
        return SeamlessWindowKind::SecondaryWindow;
    }
    SeamlessWindowKind::MainWindow
}

/// Generates a deterministic, URL-safe `app_id` from a display name and executable path.
///
/// The slug is the first 24 ASCII alphanumeric characters of `display_name`, lowercased; when it
/// is empty the prefix is `app`. The 4-byte suffix is the first four bytes of the SHA-256 of the
/// lowercased `executable_path` as lowercase hex. Format: `{slug}-{suffix}` or `app-{suffix}`.
pub fn compute_app_id(display_name: &str, executable_path: &str) -> String {
    let slug: String = display_name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(24)
        .collect::<String>()
        .to_ascii_lowercase();
    let mut hasher = Sha256::new();
    hasher.update(executable_path.to_ascii_lowercase().as_bytes());
    let digest = hasher.finalize();
    let suffix = format!(
        "{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    );
    if slug.is_empty() {
        format!("app-{suffix}")
    } else {
        format!("{slug}-{suffix}")
    }
}

/// Recursively scans a directory for `.lnk` and `.exe` entries up to `max_depth` levels.
///
/// Entries whose file stem contains `uninstall` or `readme` (case-insensitive) are skipped.
/// Unreadable directories and non-UTF-8 names are ignored rather than reported. Returned entries
/// have empty `default_args` and `icon_png`, with `working_dir` set to the containing directory.
pub fn scan_directory_for_apps(root: &Path, max_depth: usize) -> Vec<RemoteAppEntry> {
    let mut entries = Vec::new();
    scan_dir_recursive(root, 0, max_depth, &mut entries);
    entries
}

/// Recursive worker for [`scan_directory_for_apps`]; stops once `depth > max_depth`.
fn scan_dir_recursive(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    out: &mut Vec<RemoteAppEntry>,
) {
    if depth > max_depth {
        return;
    }
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };
    for item in read_dir.flatten() {
        let path = item.path();
        if path.is_dir() {
            scan_dir_recursive(&path, depth + 1, max_depth, out);
            continue;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        if !matches!(ext.as_deref(), Some("lnk") | Some("exe")) {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let lower_stem = stem.to_ascii_lowercase();
        if lower_stem.contains("uninstall") || lower_stem.contains("readme") {
            continue;
        }
        let exe_path = path.to_string_lossy().to_string();
        let app_id = compute_app_id(stem, &exe_path);
        out.push(RemoteAppEntry {
            app_id,
            display_name: stem.to_string(),
            executable_path: exe_path,
            default_args: Vec::new(),
            working_dir: path.parent().map(|p| p.to_string_lossy().to_string()),
            icon_png: Vec::new(),
        });
    }
}

/// Builds the RemoteApp Launchpad catalog from the local system.
///
/// On Windows it scans the machine and user Start Menu `Programs` directories (`ProgramData` and
/// `AppData`, depth 4) and `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths`. On other
/// targets it returns a small built-in reference catalog of Windows applications used by
/// cross-platform development and unit tests. Results are sorted by lowercase display name and
/// deduplicated by first-seen `app_id`.
pub fn scan_installed_apps() -> Vec<RemoteAppEntry> {
    let mut apps = Vec::new();

    #[cfg(windows)]
    {
        if let Ok(program_data) = std::env::var("ProgramData") {
            let start_menu = PathBuf::from(program_data)
                .join("Microsoft")
                .join("Windows")
                .join("Start Menu")
                .join("Programs");
            apps.extend(scan_directory_for_apps(&start_menu, 4));
        }
        if let Ok(app_data) = std::env::var("AppData") {
            let user_menu = PathBuf::from(app_data)
                .join("Microsoft")
                .join("Windows")
                .join("Start Menu")
                .join("Programs");
            apps.extend(scan_directory_for_apps(&user_menu, 4));
        }
        apps.extend(windows_registry::scan_hklm_app_paths());
    }

    #[cfg(not(windows))]
    {
        // Built-in reference catalog for cross-platform development & macOS unit tests
        let builtin = [
            ("Visual Studio Code", r"C:\Users\Dev\AppData\Local\Programs\Microsoft VS Code\Code.exe"),
            ("Microsoft Edge", r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
            ("Windows Terminal", r"C:\Windows\System32\wt.exe"),
            ("Notepad", r"C:\Windows\System32\notepad.exe"),
        ];
        for (name, path) in builtin {
            apps.push(RemoteAppEntry {
                app_id: compute_app_id(name, path),
                display_name: name.to_string(),
                executable_path: path.to_string(),
                default_args: Vec::new(),
                working_dir: PathBuf::from(path)
                    .parent()
                    .map(|p| p.to_string_lossy().to_string()),
                icon_png: Vec::new(),
            });
        }
    }

    // Deduplicate by app_id while sorting cleanly by display name
    apps.sort_by(|a, b| a.display_name.to_lowercase().cmp(&b.display_name.to_lowercase()));
    let mut seen = HashSet::new();
    apps.retain(|a| seen.insert(a.app_id.clone()));
    apps
}

/// Raw observation of one visible Win32 top-level window.
///
/// Produced by `EnumWindows` on Windows (the private `windows_hwnd` module) or injected by unit
/// tests. All fields are plain data so snapshots can be compared and diffed without touching
/// Win32 again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowSnapshot {
    /// Window handle (`HWND`) cast to `u64`; also used as the metadata `window_id`.
    pub hwnd: u64,
    /// Owner window handle from `GW_OWNER`, or `0` for unowned windows.
    pub owner_hwnd: u64,
    /// Process ID of the window's owning thread (`GetWindowThreadProcessId`).
    pub process_id: u32,
    /// Win32 window class name, truncated to the 256-unit capture buffer.
    pub class_name: String,
    /// Window title as returned by `GetWindowTextW`, truncated to 512 UTF-16 units.
    pub title: String,
    /// Window rectangle in virtual-screen pixels (`GetWindowRect`).
    pub bounds: WindowBounds,
    /// Window DPI as a percentage of 96 DPI (`100` = 96 DPI, `150` = 144 DPI).
    pub dpi_scale_percent: u16,
    /// Whether the style includes `WS_THICKFRAME`.
    pub is_resizable: bool,
    /// Whether this window was the foreground window when enumerated.
    pub is_focused: bool,
    /// Zero-based index in `EnumWindows` enumeration order.
    pub z_order: i32,
    /// Whether the extended style includes `WS_EX_TOOLWINDOW`.
    pub is_tool_window: bool,
    /// Whether the style includes `WS_CAPTION`.
    pub has_caption: bool,
}

/// Tracks a target seamless application's window tree and diffs OS snapshots into events.
///
/// Windows are kept in a `BTreeMap` keyed by `HWND` so event order is deterministic. The tracker
/// follows windows whose process ID is registered through [`track_pid`](Self::track_pid), plus
/// any window owned by an already-tracked window (this captures cross-process COM dialogs and
/// popup menus). Each newly seen window receives the next `video_track_id` starting at `10`,
/// which is never reused within a tracker's lifetime.
pub struct SeamlessWindowTracker {
    /// Process IDs whose windows are tracked (root apps launched by this controller).
    tracked_pids: HashSet<u32>,
    /// Currently known windows keyed by `HWND`, iterated in ascending handle order.
    windows: BTreeMap<u64, SeamlessWindowMetadata>,
    /// Last reported focused window, used to suppress duplicate focus events.
    focused_window: Option<u64>,
    /// Next `video_track_id` to assign; starts at `10` and saturates instead of wrapping.
    next_track_id: u16,
}

impl Default for SeamlessWindowTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl SeamlessWindowTracker {
    /// Creates an empty tracker with no tracked PIDs or windows.
    pub fn new() -> Self {
        Self {
            tracked_pids: HashSet::new(),
            windows: BTreeMap::new(),
            focused_window: None,
            next_track_id: 10,
        }
    }

    /// Registers `pid` so windows owned by that process are included in snapshots.
    pub fn track_pid(&mut self, pid: u32) {
        self.tracked_pids.insert(pid);
    }

    /// Returns the set of registered process IDs.
    pub fn tracked_pids(&self) -> &HashSet<u32> {
        &self.tracked_pids
    }

    /// Returns the tracked windows keyed by `HWND`.
    pub fn windows(&self) -> &BTreeMap<u64, SeamlessWindowMetadata> {
        &self.windows
    }

    /// Returns metadata for the window with handle `hwnd`, if tracked.
    pub fn get_window(&self, hwnd: u64) -> Option<&SeamlessWindowMetadata> {
        self.windows.get(&hwnd)
    }

    /// Returns mutable metadata for `hwnd`, used to mirror local geometry edits.
    pub fn get_window_mut(&mut self, hwnd: u64) -> Option<&mut SeamlessWindowMetadata> {
        self.windows.get_mut(&hwnd)
    }

    /// Reconciles the latest OS window snapshot list and emits exact lifecycle, geometry, focus
    /// and title diffs.
    ///
    /// Only snapshots belonging to a tracked PID or owned by an already-tracked window are
    /// considered. New windows emit `WindowCreated`; bounds or z-order changes emit
    /// `WindowGeometryChanged`; title changes emit `WindowTitleChanged`; previously tracked
    /// windows absent from `snapshots` are removed and emit `WindowClosed`; and a change in the
    /// foreground window emits one `WindowFocusChanged`. If several snapshots are focused, the
    /// last one wins. Fields without a dedicated event (`is_focused`, `owner_window_id`, `kind`)
    /// are still refreshed on the stored metadata.
    pub fn reconcile_snapshot(&mut self, snapshots: &[WindowSnapshot]) -> Vec<SeamlessWindowEvent> {
        let mut events = Vec::new();
        let mut seen_hwnds = HashSet::new();
        let mut new_focus: Option<u64> = None;

        for snap in snapshots {
            // Include windows belonging to tracked PIDs OR owned by an already-tracked window
            // (crucial for cross-process COM File Open/Save dialogs and `#32768` popup menus!).
            let belongs = self.tracked_pids.contains(&snap.process_id)
                || (snap.owner_hwnd != 0 && self.windows.contains_key(&snap.owner_hwnd));
            if !belongs {
                continue;
            }
            seen_hwnds.insert(snap.hwnd);
            if snap.is_focused {
                new_focus = Some(snap.hwnd);
            }

            let kind = classify_window_kind(
                &snap.class_name,
                snap.owner_hwnd,
                snap.is_tool_window,
                snap.has_caption,
            );

            match self.windows.get_mut(&snap.hwnd) {
                None => {
                    let video_track_id = self.next_track_id;
                    self.next_track_id = self.next_track_id.saturating_add(1);
                    let meta = SeamlessWindowMetadata {
                        window_id: snap.hwnd,
                        owner_window_id: snap.owner_hwnd,
                        process_id: snap.process_id,
                        video_track_id,
                        kind,
                        title: snap.title.clone(),
                        bounds: snap.bounds,
                        dpi_scale_percent: snap.dpi_scale_percent,
                        is_resizable: snap.is_resizable,
                        is_focused: snap.is_focused,
                        z_order: snap.z_order,
                    };
                    self.windows.insert(snap.hwnd, meta.clone());
                    events.push(SeamlessWindowEvent::WindowCreated { meta });
                }
                Some(existing) => {
                    if existing.bounds != snap.bounds || existing.z_order != snap.z_order {
                        existing.bounds = snap.bounds;
                        existing.z_order = snap.z_order;
                        events.push(SeamlessWindowEvent::WindowGeometryChanged {
                            window_id: snap.hwnd,
                            bounds: snap.bounds,
                            z_order: snap.z_order,
                        });
                    }
                    if existing.title != snap.title {
                        existing.title = snap.title.clone();
                        events.push(SeamlessWindowEvent::WindowTitleChanged {
                            window_id: snap.hwnd,
                            title: snap.title.clone(),
                        });
                    }
                    existing.is_focused = snap.is_focused;
                    existing.owner_window_id = snap.owner_hwnd;
                    existing.kind = kind;
                }
            }
        }

        // Emit WindowClosed for any previously tracked window no longer present
        let closed_ids: Vec<u64> = self
            .windows
            .keys()
            .copied()
            .filter(|id| !seen_hwnds.contains(id))
            .collect();
        for id in closed_ids {
            self.windows.remove(&id);
            events.push(SeamlessWindowEvent::WindowClosed { window_id: id });
        }

        if new_focus != self.focused_window {
            self.focused_window = new_focus;
            events.push(SeamlessWindowEvent::WindowFocusChanged {
                focused_window_id: new_focus,
            });
        }

        events
    }
}

/// High-level seamless RemoteApp controller.
///
/// Combines the scanned application catalog, a [`SeamlessWindowTracker`] and the latest sandbox
/// display ID. It has no background thread: the session engine calls
/// [`handle_command`](Self::handle_command) for client commands and
/// [`poll_os_window_diffs`](Self::poll_os_window_diffs) on each media tick. When
/// `dry_run_os_calls` is set (always on non-Windows, opt-in via
/// [`with_dry_run`](Self::with_dry_run)) no Win32 window calls or processes are created.
pub struct SeamlessAppController {
    /// Cached catalog returned by the last scan.
    catalog: Vec<RemoteAppEntry>,
    /// Window tree tracker for launched processes.
    tracker: SeamlessWindowTracker,
    /// ID of the most recent sandbox virtual display created for a launch.
    sandbox_display_id: Option<u32>,
    /// When true, skips Win32 calls and uses a synthetic PID on launch.
    dry_run_os_calls: bool,
}

impl Default for SeamlessAppController {
    fn default() -> Self {
        Self::new()
    }
}

impl SeamlessAppController {
    /// Creates a controller with a freshly scanned catalog; dry-run is enabled off Windows.
    pub fn new() -> Self {
        Self {
            catalog: scan_installed_apps(),
            tracker: SeamlessWindowTracker::new(),
            sandbox_display_id: None,
            dry_run_os_calls: !cfg!(windows),
        }
    }

    /// Sets dry-run mode, mainly for tests.
    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run_os_calls = dry_run;
        self
    }

    /// Returns a shared reference to the window tracker.
    pub fn tracker(&self) -> &SeamlessWindowTracker {
        &self.tracker
    }

    /// Returns a mutable reference to the window tracker, used by tests and the session engine
    /// to feed snapshots.
    pub fn tracker_mut(&mut self) -> &mut SeamlessWindowTracker {
        &mut self.tracker
    }

    /// Returns the cached application catalog.
    pub fn catalog(&self) -> &[RemoteAppEntry] {
        &self.catalog
    }

    /// Returns the ID of the last sandbox display created for a launch, if any.
    pub fn sandbox_display_id(&self) -> Option<u32> {
        self.sandbox_display_id
    }

    /// Returns whether `window_id` is currently tracked.
    ///
    /// Commands for handles the tracker does not know are logged with `operation` and rejected, so
    /// a client cannot drive arbitrary `HWND`s through the host's Win32 calls.
    fn authorize_window_command(&self, window_id: u64, operation: &'static str) -> bool {
        let allowed = self.tracker.windows.contains_key(&window_id);
        if !allowed {
            warn!(
                window_id,
                operation, "rejected seamless window command for an untracked HWND"
            );
        }
        allowed
    }

    /// Executes a `SeamlessClientCommand` and returns any immediate `SeamlessWindowEvent`s to send to the client.
    pub fn handle_command(
        &mut self,
        cmd: SeamlessClientCommand,
        virtual_display: &mut VirtualDisplayController,
    ) -> Vec<SeamlessWindowEvent> {
        match cmd {
            SeamlessClientCommand::RequestAppCatalog => {
                // Rescan on demand so apps installed since the last request appear.
                self.catalog = scan_installed_apps();
                vec![SeamlessWindowEvent::AppCatalogUpdated {
                    apps: self.catalog.clone(),
                }]
            }
            SeamlessClientCommand::LaunchApp {
                app_id,
                override_path,
                args,
                initial_viewport,
                use_virtual_display_sandbox,
                isolate_process_audio: _,
            } => {
                // Sandbox isolation uses (or creates) an IDD display sized for the initial viewport
                // (1920x1080 when absent) at 120 Hz and 100% DPI. Allocation failure is logged and
                // the app still launches on the normal desktop.
                let sandbox_id = if use_virtual_display_sandbox {
                    let vp = initial_viewport.unwrap_or(WindowBounds {
                        x: 0,
                        y: 0,
                        width: 1920,
                        height: 1080,
                    });
                    match virtual_display.ensure_seamless_sandbox(vp.width, vp.height, 120, 100) {
                        Ok(desc) => {
                            self.sandbox_display_id = Some(desc.display_id);
                            Some(desc.display_id)
                        }
                        Err(err) => {
                            warn!("sandbox virtual display allocation failed: {err}");
                            None
                        }
                    }
                } else {
                    None
                };

                // Resolve the executable from the catalog unless the client supplied a path.
                let entry = self.catalog.iter().find(|e| e.app_id == app_id).cloned();
                let target_path = override_path.or_else(|| entry.as_ref().map(|e| e.executable_path.clone()));

                let Some(exe_path) = target_path else {
                    return vec![SeamlessWindowEvent::AppLaunchFailed {
                        app_id,
                        reason: "application not found in host catalog".into(),
                    }];
                };

                // Catalog default arguments come first, then client-supplied arguments.
                let mut launch_args = entry
                    .as_ref()
                    .map(|e| e.default_args.clone())
                    .unwrap_or_default();
                launch_args.extend(args);

                match self.spawn_app_process(&exe_path, &launch_args) {
                    Ok(pid) => {
                        self.tracker.track_pid(pid);
                        info!(app_id = %app_id, pid, sandbox_id = ?sandbox_id, "launched seamless RemoteApp");
                        vec![SeamlessWindowEvent::AppLaunchSucceeded {
                            app_id,
                            root_process_id: pid,
                            sandbox_display_id: sandbox_id,
                        }]
                    }
                    Err(err) => vec![SeamlessWindowEvent::AppLaunchFailed {
                        app_id,
                        reason: err.to_string(),
                    }],
                }
            }
            SeamlessClientCommand::MoveOrResizeWindow {
                window_id,
                new_bounds,
            } => {
                if !self.authorize_window_command(window_id, "move_or_resize") {
                    return Vec::new();
                }
                if !self.dry_run_os_calls {
                    #[cfg(windows)]
                    windows_hwnd::move_or_resize_window(window_id, new_bounds);
                }
                // Mirror the accepted bounds locally so the next OS snapshot does not report a
                // duplicate geometry change.
                if let Some(meta) = self.tracker.get_window_mut(window_id) {
                    meta.bounds = new_bounds;
                    let z = meta.z_order;
                    return vec![SeamlessWindowEvent::WindowGeometryChanged {
                        window_id,
                        bounds: new_bounds,
                        z_order: z,
                    }];
                }
                Vec::new()
            }
            SeamlessClientCommand::FocusWindow { window_id } => {
                if !self.authorize_window_command(window_id, "focus") {
                    return Vec::new();
                }
                if !self.dry_run_os_calls {
                    #[cfg(windows)]
                    windows_hwnd::focus_window(window_id);
                }
                // Report focus immediately; the next OS snapshot reconciles if Windows refused it.
                vec![SeamlessWindowEvent::WindowFocusChanged {
                    focused_window_id: Some(window_id),
                }]
            }
            SeamlessClientCommand::MinimizeWindow { window_id } => {
                if !self.authorize_window_command(window_id, "minimize") {
                    return Vec::new();
                }
                // Fire-and-forget: the new placement reaches the client via the next OS snapshot.
                if !self.dry_run_os_calls {
                    #[cfg(windows)]
                    windows_hwnd::minimize_window(window_id);
                }
                debug!(window_id, "requested seamless window minimize");
                Vec::new()
            }
            SeamlessClientCommand::MaximizeOrRestoreWindow { window_id } => {
                if !self.authorize_window_command(window_id, "maximize_or_restore") {
                    return Vec::new();
                }
                // Fire-and-forget: the OS helper toggles between `SW_MAXIMIZE` and `SW_RESTORE`.
                if !self.dry_run_os_calls {
                    #[cfg(windows)]
                    windows_hwnd::maximize_or_restore_window(window_id);
                }
                debug!(window_id, "requested seamless window maximize/restore");
                Vec::new()
            }
            SeamlessClientCommand::CloseWindow { window_id } => {
                if !self.authorize_window_command(window_id, "close") {
                    return Vec::new();
                }
                if !self.dry_run_os_calls {
                    #[cfg(windows)]
                    windows_hwnd::close_window(window_id);
                }
                // WM_CLOSE is only a request: the app may show a save prompt or cancel closing.
                // Keep the window tracked until a later OS snapshot confirms that it disappeared.
                debug!(window_id, "requested seamless window close");
                Vec::new()
            }
        }
    }

    /// Polls live OS windows and returns diff events for tracked processes.
    ///
    /// Returns an empty vector immediately in dry-run mode or when no PID has been tracked, so
    /// `EnumWindows` is not called until an app is launched. Non-Windows builds always return an
    /// empty vector.
    pub fn poll_os_window_diffs(&mut self) -> Vec<SeamlessWindowEvent> {
        if self.dry_run_os_calls || self.tracker.tracked_pids.is_empty() {
            return Vec::new();
        }
        #[cfg(windows)]
        {
            let snaps = windows_hwnd::enumerate_visible_windows();
            self.tracker.reconcile_snapshot(&snaps)
        }
        #[cfg(not(windows))]
        {
            Vec::new()
        }
    }

    /// Spawns `exe_path` with `args` and returns its process ID.
    ///
    /// In dry-run mode no process is created; a deterministic synthetic PID in `10000..=75535`
    /// is derived from the executable path instead so tests can track windows for it.
    fn spawn_app_process(&self, exe_path: &str, args: &[String]) -> Result<u32, SeamlessError> {
        if self.dry_run_os_calls {
            // Deterministic synthetic PID for non-Windows & unit tests
            let mut h = Sha256::new();
            h.update(exe_path.as_bytes());
            let d = h.finalize();
            let pid = 10_000 + u16::from_be_bytes([d[0], d[1]]) as u32;
            return Ok(pid);
        }

        // The returned `Child` is dropped immediately; the host does not wait for or supervise it.
        let child = std::process::Command::new(exe_path)
            .args(args)
            .spawn()
            .map_err(|e| SeamlessError::LaunchFailed {
                path: exe_path.to_string(),
                reason: e.to_string(),
            })?;
        Ok(child.id())
    }
}

#[cfg(windows)]
mod windows_registry {

    //! Minimal `advapi32.dll` registry reader for the `App Paths` key.
    //!
    //! Functions are resolved with `libloading` on each scan rather than through the `windows`
    //! crate bindings. Every key opened here is closed before returning, and early failures that
    //! return partial results only happen before any key is left open.
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    use libloading::Library;
    use prismadesk_proto::RemoteAppEntry;

    use super::compute_app_id;

    /// Predefined root key `HKEY_LOCAL_MACHINE` (`0x80000002`).
    const HKEY_LOCAL_MACHINE: isize = 0x8000_0002u32 as isize;
    /// `KEY_READ` access mask (`0x20019`).
    const KEY_READ: u32 = 0x20019;
    /// Win32 `ERROR_SUCCESS` return code.
    const ERROR_SUCCESS: i32 = 0;

    /// Function-pointer type for `RegOpenKeyExW`.
    type RegOpenKeyExW = unsafe extern "system" fn(
        hkey: isize,
        subkey: *const u16,
        options: u32,
        sam: u32,
        result: *mut isize,
    ) -> i32;
    /// Function-pointer type for `RegEnumKeyExW`.
    type RegEnumKeyExW = unsafe extern "system" fn(
        hkey: isize,
        index: u32,
        name: *mut u16,
        name_len: *mut u32,
        reserved: *mut u32,
        class: *mut u16,
        class_len: *mut u32,
        last_write: *mut u64,
    ) -> i32;
    /// Function-pointer type for `RegQueryValueExW`.
    type RegQueryValueExW = unsafe extern "system" fn(
        hkey: isize,
        value_name: *const u16,
        reserved: *mut u32,
        val_type: *mut u32,
        data: *mut u8,
        data_len: *mut u32,
    ) -> i32;
    /// Function-pointer type for `RegCloseKey`.
    type RegCloseKey = unsafe extern "system" fn(hkey: isize) -> i32;

    /// Encodes `s` as UTF-16 with a trailing NUL for Win32 APIs.
    fn to_wide_null(s: &str) -> Vec<u16> {
        OsString::from(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    /// Scans `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths` for executables.
    ///
    /// Each subkey is named after an executable and its default string value is the full path
    /// (surrounding quotes are stripped). The display name is the subkey name without a trailing
    /// `.exe`/`.EXE`. Failure to load `advapi32.dll`, resolve the functions or open the root key
    /// ends the scan with the entries collected so far.
    pub fn scan_hklm_app_paths() -> Vec<RemoteAppEntry> {
        let mut results = Vec::new();
        // SAFETY: Loading a system DLL only runs its `DllMain`; the library outlives the function
        // pointers resolved from it below.
        let Ok(lib) = (unsafe { Library::new("advapi32.dll") }) else {
            return results;
        };
        // SAFETY: The byte strings are NUL-terminated and each signature matches its Win32 API.
        let (open_fn, enum_fn, query_fn, close_fn) = unsafe {
            let Ok(o) = lib.get::<RegOpenKeyExW>(b"RegOpenKeyExW\0") else {
                return results;
            };
            let Ok(e) = lib.get::<RegEnumKeyExW>(b"RegEnumKeyExW\0") else {
                return results;
            };
            let Ok(q) = lib.get::<RegQueryValueExW>(b"RegQueryValueExW\0") else {
                return results;
            };
            let Ok(c) = lib.get::<RegCloseKey>(b"RegCloseKey\0") else {
                return results;
            };
            (*o, *e, *q, *c)
        };

        // App Paths entries are named after the executable (for example `code.exe`).
        let subkey = to_wide_null(r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths");
        let mut root_hkey: isize = 0;
        // SAFETY: `subkey` is NUL-terminated and `root_hkey` is a valid out-pointer; the handle is
        // closed at the end of the function.
        if unsafe { open_fn(HKEY_LOCAL_MACHINE, subkey.as_ptr(), 0, KEY_READ, &mut root_hkey) }
            != ERROR_SUCCESS
        {
            return results;
        }

        let mut index = 0u32;
        let mut name_buf = [0u16; 260];
        loop {
            let mut name_len = name_buf.len() as u32;
            let st = unsafe {
                enum_fn(
                    root_hkey,
                    index,
                    name_buf.as_mut_ptr(),
                    &mut name_len,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if st != ERROR_SUCCESS {
                break;
            }
            index += 1;

            let exe_name = OsString::from_wide(&name_buf[..name_len as usize])
                .to_string_lossy()
                .to_string();
            let app_key_w = to_wide_null(&exe_name);
            let mut app_hkey: isize = 0;
            // SAFETY: `app_key_w` is NUL-terminated and `app_hkey` is a valid out-pointer; the
            // handle is closed right after its value is read.
            if unsafe { open_fn(root_hkey, app_key_w.as_ptr(), 0, KEY_READ, &mut app_hkey) }
                == ERROR_SUCCESS
            {
                // Default (unnamed) value holds the full path as UTF-16; 520 units fit long paths.
                let mut val_buf = [0u16; 520];
                let mut val_bytes = (val_buf.len() * 2) as u32;
                let mut val_type = 0u32;
                // SAFETY: `val_buf` is writable for `val_bytes` bytes and `val_bytes`/`val_type`
                // are
                // valid stack locals.
                let qst = unsafe {
                    query_fn(
                        app_hkey,
                        std::ptr::null(),
                        std::ptr::null_mut(),
                        &mut val_type,
                        val_buf.as_mut_ptr() as *mut u8,
                        &mut val_bytes,
                    )
                };
                if qst == ERROR_SUCCESS && val_bytes >= 2 {
                    // Registry strings may include a trailing NUL; trim it before decoding.
                    let wchar_len = (val_bytes as usize / 2).min(val_buf.len());
                    let trimmed = val_buf[..wchar_len]
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(wchar_len);
                    let raw_path = OsString::from_wide(&val_buf[..trimmed])
                        .to_string_lossy()
                        .trim_matches('"')
                        .to_string();
                    if !raw_path.is_empty() {
                        // Use the key name without a trailing .exe as the display name.
                        let display = exe_name
                            .strip_suffix(".exe")
                            .or_else(|| exe_name.strip_suffix(".EXE"))
                            .unwrap_or(&exe_name)
                            .to_string();
                        let app_id = compute_app_id(&display, &raw_path);
                        results.push(RemoteAppEntry {
                            app_id,
                            display_name: display,
                            executable_path: raw_path,
                            default_args: Vec::new(),
                            working_dir: None,
                            icon_png: Vec::new(),
                        });
                    }
                }
                // SAFETY: Closes the subkey handle opened above.
                unsafe { close_fn(app_hkey) };
            }
        }

        // SAFETY: Closes the root key handle; all subkeys were already closed.
        unsafe { close_fn(root_hkey) };
        results
    }
}

#[cfg(windows)]
mod windows_hwnd {

    //! Win32 `HWND` enumeration, geometry queries and window commands.
    //!
    //! `enumerate_visible_windows` performs one synchronous `EnumWindows` pass on the calling
    //! thread; each callback invocation queries the window rectangle, PID, owner, class, title,
    //! style, DPI and foreground state. The command helpers cast a previously tracked
    //! `window_id` back to an `HWND` and apply the requested change, ignoring failures because the
    //! window may have been destroyed since the last snapshot.
    use std::ffi::c_void;

    use prismadesk_proto::WindowBounds;
    use windows::Win32::Foundation::{HWND, LPARAM, RECT, TRUE, WPARAM};
    use windows::core::BOOL;
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetClassNameW, GetForegroundWindow,
        GetWindow, GetWindowLongW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId,
        IsWindowVisible, IsZoomed, PostMessageW, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE,
        SWP_NOACTIVATE, SWP_NOZORDER, SetForegroundWindow, SetWindowPos, ShowWindow, WM_CLOSE,
        WS_CAPTION, WS_EX_TOOLWINDOW, WS_THICKFRAME,
    };

    use super::WindowSnapshot;

    /// Mutable state threaded through `EnumWindows` via the callback's `LPARAM`.
    struct EnumState {
        /// Foreground window captured before enumeration starts.
        foreground: HWND,
        /// Running index assigned to `WindowSnapshot::z_order`.
        z_counter: i32,
        /// Snapshots collected so far, in enumeration order.
        out: Vec<WindowSnapshot>,
    }

    /// `EnumWindows` callback that appends a [`WindowSnapshot`] for each visible, non-empty window.
    ///
    /// Invisible windows, windows whose rectangle query fails and zero-sized windows are skipped;
    /// the callback always returns `TRUE` so enumeration continues. Class and title buffers are
    /// fixed-size, so longer names are truncated.
    unsafe extern "system" fn enum_window_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` is the `*mut EnumState` passed by `enumerate_visible_windows` and lives
        // for the whole enumeration.
        let state = unsafe { &mut *(lparam.0 as *mut EnumState) };
        // SAFETY: `hwnd` is supplied by `EnumWindows`; only read-only queries are made on it.
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return TRUE;
        }

        let mut rect = RECT::default();
        // SAFETY: `rect` is a valid out-pointer and `hwnd` comes from `EnumWindows`.
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
            return TRUE;
        }
        let width = (rect.right - rect.left).max(0) as u32;
        let height = (rect.bottom - rect.top).max(0) as u32;
        if width == 0 || height == 0 {
            return TRUE;
        }

        let mut pid = 0u32;
        // SAFETY: `pid` is a valid out-pointer for the owning process ID.
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };

        // SAFETY: `hwnd` is valid; `GW_OWNER` returns either an owner handle or null.
        let owner = unsafe { GetWindow(hwnd, GW_OWNER) }.unwrap_or(HWND(std::ptr::null_mut()));

        let mut class_buf = [0u16; 256];
        // SAFETY: `class_buf` is a writable 256-unit UTF-16 buffer matched to the API's length.
        let class_len = unsafe { GetClassNameW(hwnd, &mut class_buf) } as usize;
        let class_name = String::from_utf16_lossy(&class_buf[..class_len]);

        let mut title_buf = [0u16; 512];
        // SAFETY: `title_buf` is a writable 512-unit UTF-16 buffer matched to the API's length.
        let title_len = unsafe { GetWindowTextW(hwnd, &mut title_buf) } as usize;
        let title = String::from_utf16_lossy(&title_buf[..title_len]);

        // SAFETY: Read-only style and DPI queries on a window obtained from `EnumWindows`.
        let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
        let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        let dpi_scale_percent = if dpi == 0 {
            100
        } else {
            ((dpi * 100) / 96) as u16
        };

        let z_order = state.z_counter;
        state.z_counter += 1;

        state.out.push(WindowSnapshot {
            hwnd: hwnd.0 as usize as u64,
            owner_hwnd: owner.0 as usize as u64,
            process_id: pid,
            class_name,
            title,
            bounds: WindowBounds {
                x: rect.left,
                y: rect.top,
                width,
                height,
            },
            dpi_scale_percent,
            is_resizable: (style & WS_THICKFRAME.0) != 0,
            is_focused: hwnd == state.foreground,
            z_order,
            is_tool_window: (ex_style & WS_EX_TOOLWINDOW.0) != 0,
            has_caption: (style & WS_CAPTION.0) != 0,
        });

        TRUE
    }

    /// Enumerates all visible top-level windows with non-empty rectangles.
    ///
    /// Captures the foreground window once up front so every snapshot's `is_focused` compares
    /// against the same handle. Snapshots are returned in `EnumWindows` order with `z_order`
    /// numbered from `0`.
    pub fn enumerate_visible_windows() -> Vec<WindowSnapshot> {
        let mut state = EnumState {
            // SAFETY: `GetForegroundWindow` takes no pointers and may return null.
            foreground: unsafe { GetForegroundWindow() },
            z_counter: 0,
            out: Vec::new(),
        };
        // SAFETY: `state` is pinned on this stack frame for the call and the callback only
        // accesses it through `lparam`; the pointer never escapes.
        let _ = unsafe {
            EnumWindows(
                Some(enum_window_cb),
                LPARAM(&mut state as *mut EnumState as isize),
            )
        };
        state.out
    }

    /// Moves and resizes `window_id` without changing z-order or activation.
    ///
    /// `bounds` is passed to `SetWindowPos` with `SWP_NOZORDER | SWP_NOACTIVATE`; failures are
    /// ignored.
    pub fn move_or_resize_window(window_id: u64, bounds: WindowBounds) {
        let hwnd = HWND(window_id as usize as *mut c_void);
        // SAFETY: `window_id` came from a tracked `HWND`; Win32 validates the handle.
        let _ = unsafe {
            SetWindowPos(
                hwnd,
                None,
                bounds.x,
                bounds.y,
                bounds.width as i32,
                bounds.height as i32,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
        };
    }

    /// Requests that `window_id` become the foreground window (`SetForegroundWindow`).
    pub fn focus_window(window_id: u64) {
        let hwnd = HWND(window_id as usize as *mut c_void);
        // SAFETY: `window_id` came from a tracked `HWND`; Win32 validates the handle.
        let _ = unsafe { SetForegroundWindow(hwnd) };
    }

    /// Minimizes `window_id` (`ShowWindow(SW_MINIMIZE)`).
    pub fn minimize_window(window_id: u64) {
        let hwnd = HWND(window_id as usize as *mut c_void);
        // SAFETY: `window_id` came from a tracked `HWND`; Win32 validates the handle.
        let _ = unsafe { ShowWindow(hwnd, SW_MINIMIZE) };
    }

    /// Toggles `window_id` between maximized (`SW_MAXIMIZE`) and restored (`SW_RESTORE`).
    ///
    /// The direction is chosen from `IsZoomed` at call time, so a minimized window is maximized
    /// rather than restored.
    pub fn maximize_or_restore_window(window_id: u64) {
        let hwnd = HWND(window_id as usize as *mut c_void);
        // SAFETY: `window_id` came from a tracked `HWND`; Win32 validates the handle.
        let zoomed = unsafe { IsZoomed(hwnd) }.as_bool();
        let cmd = if zoomed { SW_RESTORE } else { SW_MAXIMIZE };
        // SAFETY: `window_id` came from a tracked `HWND`; `cmd` is `SW_RESTORE` or `SW_MAXIMIZE`.
        let _ = unsafe { ShowWindow(hwnd, cmd) };
    }

    /// Posts `WM_CLOSE` to `window_id` without waiting for it to close.
    ///
    /// Closing can be vetoed by a save prompt, so the tracker emits `WindowClosed` only after a
    /// later snapshot no longer contains the window.
    pub fn close_window(window_id: u64) {
        let hwnd = HWND(window_id as usize as *mut c_void);
        // SAFETY: `window_id` came from a tracked `HWND`; the message carries no pointers.
        let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }
}
