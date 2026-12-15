//! Seamless RemoteApp engine: Windows Start Menu / Registry application scanner,
//! isolated process launcher onto IDD sandbox virtual monitors, Win32 `HWND` window tree &
//! popup/dialog tracker (`#32768`, `ComboLBox`, `tooltips_class32`, `#32770`), and
//! `SeamlessClientCommand` executor.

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

#[derive(Debug, Error)]
pub enum SeamlessError {
    #[error("application not found in catalog: {0}")]
    AppNotFound(String),
    #[error("failed to launch process '{path}': {reason}")]
    LaunchFailed { path: String, reason: String },
    #[error("tracked seamless window not found: 0x{0:x}")]
    WindowNotFound(u64),
    #[error("virtual display sandbox error: {0}")]
    VirtualDisplay(String),
}

/// Classifies a Win32 `HWND` into a `SeamlessWindowKind` based on its Win32 class name and owner relationship.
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

/// Generates a deterministic, URL-safe `app_id` from display name + executable path.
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

/// Recursively scans a directory (e.g. Start Menu Programs) for `.lnk` and `.exe` entries.
pub fn scan_directory_for_apps(root: &Path, max_depth: usize) -> Vec<RemoteAppEntry> {
    let mut entries = Vec::new();
    scan_dir_recursive(root, 0, max_depth, &mut entries);
    entries
}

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

/// Scans Windows Start Menu folders (`%ProgramData%`, `%AppData%`) and
/// `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths` to build the RemoteApp Launchpad catalog.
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

/// Raw OS window observation captured by `EnumWindows` (or injected in unit tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowSnapshot {
    pub hwnd: u64,
    pub owner_hwnd: u64,
    pub process_id: u32,
    pub class_name: String,
    pub title: String,
    pub bounds: WindowBounds,
    pub dpi_scale_percent: u16,
    pub is_resizable: bool,
    pub is_focused: bool,
    pub z_order: i32,
    pub is_tool_window: bool,
    pub has_caption: bool,
}

/// Tracks a target Seamless RemoteApp process tree and computes minimal `SeamlessWindowEvent` diffs
/// across Main windows, `#32768` context menus, `ComboLBox` dropdowns, tooltips, and `#32770` dialogs.
pub struct SeamlessWindowTracker {
    tracked_pids: HashSet<u32>,
    windows: BTreeMap<u64, SeamlessWindowMetadata>,
    focused_window: Option<u64>,
    next_track_id: u16,
}

impl Default for SeamlessWindowTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl SeamlessWindowTracker {
    pub fn new() -> Self {
        Self {
            tracked_pids: HashSet::new(),
            windows: BTreeMap::new(),
            focused_window: None,
            next_track_id: 10,
        }
    }

    pub fn track_pid(&mut self, pid: u32) {
        self.tracked_pids.insert(pid);
    }

    pub fn tracked_pids(&self) -> &HashSet<u32> {
        &self.tracked_pids
    }

    pub fn windows(&self) -> &BTreeMap<u64, SeamlessWindowMetadata> {
        &self.windows
    }

    pub fn get_window(&self, hwnd: u64) -> Option<&SeamlessWindowMetadata> {
        self.windows.get(&hwnd)
    }

    pub fn get_window_mut(&mut self, hwnd: u64) -> Option<&mut SeamlessWindowMetadata> {
        self.windows.get_mut(&hwnd)
    }

    /// Reconciles the latest OS window snapshot list and emits exact lifecycle/geometry/focus/title diffs.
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

/// High-level Seamless RemoteApp controller integrating app catalog scanning, process launching onto
/// IDD sandbox displays, Win32 window enumeration, and applying `SeamlessClientCommand`s.
pub struct SeamlessAppController {
    catalog: Vec<RemoteAppEntry>,
    tracker: SeamlessWindowTracker,
    sandbox_display_id: Option<u32>,
    dry_run_os_calls: bool,
}

impl Default for SeamlessAppController {
    fn default() -> Self {
        Self::new()
    }
}

impl SeamlessAppController {
    pub fn new() -> Self {
        Self {
            catalog: scan_installed_apps(),
            tracker: SeamlessWindowTracker::new(),
            sandbox_display_id: None,
            dry_run_os_calls: !cfg!(windows),
        }
    }

    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run_os_calls = dry_run;
        self
    }

    pub fn tracker(&self) -> &SeamlessWindowTracker {
        &self.tracker
    }

    pub fn tracker_mut(&mut self) -> &mut SeamlessWindowTracker {
        &mut self.tracker
    }

    pub fn catalog(&self) -> &[RemoteAppEntry] {
        &self.catalog
    }

    pub fn sandbox_display_id(&self) -> Option<u32> {
        self.sandbox_display_id
    }

    /// Executes a `SeamlessClientCommand` and returns any immediate `SeamlessWindowEvent`s to send to the client.
    pub fn handle_command(
        &mut self,
        cmd: SeamlessClientCommand,
        virtual_display: &mut VirtualDisplayController,
    ) -> Vec<SeamlessWindowEvent> {
        match cmd {
            SeamlessClientCommand::RequestAppCatalog => {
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

                let entry = self.catalog.iter().find(|e| e.app_id == app_id).cloned();
                let target_path = override_path.or_else(|| entry.as_ref().map(|e| e.executable_path.clone()));

                let Some(exe_path) = target_path else {
                    return vec![SeamlessWindowEvent::AppLaunchFailed {
                        app_id,
                        reason: "application not found in host catalog".into(),
                    }];
                };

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
                if !self.dry_run_os_calls {
                    #[cfg(windows)]
                    windows_hwnd::move_or_resize_window(window_id, new_bounds);
                }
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
                if !self.dry_run_os_calls {
                    #[cfg(windows)]
                    windows_hwnd::focus_window(window_id);
                }
                if self.tracker.get_window(window_id).is_some() {
                    return vec![SeamlessWindowEvent::WindowFocusChanged {
                        focused_window_id: Some(window_id),
                    }];
                }
                Vec::new()
            }
            SeamlessClientCommand::MinimizeWindow { window_id } => {
                if !self.dry_run_os_calls {
                    #[cfg(windows)]
                    windows_hwnd::minimize_window(window_id);
                }
                debug!(window_id, "minimized seamless window");
                Vec::new()
            }
            SeamlessClientCommand::MaximizeOrRestoreWindow { window_id } => {
                if !self.dry_run_os_calls {
                    #[cfg(windows)]
                    windows_hwnd::maximize_or_restore_window(window_id);
                }
                debug!(window_id, "toggled maximize/restore on seamless window");
                Vec::new()
            }
            SeamlessClientCommand::CloseWindow { window_id } => {
                if !self.dry_run_os_calls {
                    #[cfg(windows)]
                    windows_hwnd::close_window(window_id);
                }
                if self.tracker.windows.remove(&window_id).is_some() {
                    return vec![SeamlessWindowEvent::WindowClosed { window_id }];
                }
                Vec::new()
            }
        }
    }

    /// Polls live OS windows (on Windows) and returns diff events.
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

    fn spawn_app_process(&self, exe_path: &str, args: &[String]) -> Result<u32, SeamlessError> {
        if self.dry_run_os_calls {
            // Deterministic synthetic PID for non-Windows & unit tests
            let mut h = Sha256::new();
            h.update(exe_path.as_bytes());
            let d = h.finalize();
            let pid = 10_000 + u16::from_be_bytes([d[0], d[1]]) as u32;
            return Ok(pid);
        }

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
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    use libloading::Library;
    use prismadesk_proto::RemoteAppEntry;

    use super::compute_app_id;

    const HKEY_LOCAL_MACHINE: isize = 0x8000_0002u32 as isize;
    const KEY_READ: u32 = 0x20019;
    const ERROR_SUCCESS: i32 = 0;

    type RegOpenKeyExW = unsafe extern "system" fn(
        hkey: isize,
        subkey: *const u16,
        options: u32,
        sam: u32,
        result: *mut isize,
    ) -> i32;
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
    type RegQueryValueExW = unsafe extern "system" fn(
        hkey: isize,
        value_name: *const u16,
        reserved: *mut u32,
        val_type: *mut u32,
        data: *mut u8,
        data_len: *mut u32,
    ) -> i32;
    type RegCloseKey = unsafe extern "system" fn(hkey: isize) -> i32;

    fn to_wide_null(s: &str) -> Vec<u16> {
        OsString::from(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    /// Scans `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths` dynamically via `advapi32.dll`.
    pub fn scan_hklm_app_paths() -> Vec<RemoteAppEntry> {
        let mut results = Vec::new();
        let Ok(lib) = (unsafe { Library::new("advapi32.dll") }) else {
            return results;
        };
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

        let subkey = to_wide_null(r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths");
        let mut root_hkey: isize = 0;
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
            if unsafe { open_fn(root_hkey, app_key_w.as_ptr(), 0, KEY_READ, &mut app_hkey) }
                == ERROR_SUCCESS
            {
                let mut val_buf = [0u16; 520];
                let mut val_bytes = (val_buf.len() * 2) as u32;
                let mut val_type = 0u32;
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
                unsafe { close_fn(app_hkey) };
            }
        }

        unsafe { close_fn(root_hkey) };
        results
    }
}

#[cfg(windows)]
mod windows_hwnd {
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

    struct EnumState {
        foreground: HWND,
        z_counter: i32,
        out: Vec<WindowSnapshot>,
    }

    unsafe extern "system" fn enum_window_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let state = unsafe { &mut *(lparam.0 as *mut EnumState) };
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return TRUE;
        }

        let mut rect = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
            return TRUE;
        }
        let width = (rect.right - rect.left).max(0) as u32;
        let height = (rect.bottom - rect.top).max(0) as u32;
        if width == 0 || height == 0 {
            return TRUE;
        }

        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };

        let owner = unsafe { GetWindow(hwnd, GW_OWNER) }.unwrap_or(HWND(std::ptr::null_mut()));

        let mut class_buf = [0u16; 256];
        let class_len = unsafe { GetClassNameW(hwnd, &mut class_buf) } as usize;
        let class_name = String::from_utf16_lossy(&class_buf[..class_len]);

        let mut title_buf = [0u16; 512];
        let title_len = unsafe { GetWindowTextW(hwnd, &mut title_buf) } as usize;
        let title = String::from_utf16_lossy(&title_buf[..title_len]);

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

    pub fn enumerate_visible_windows() -> Vec<WindowSnapshot> {
        let mut state = EnumState {
            foreground: unsafe { GetForegroundWindow() },
            z_counter: 0,
            out: Vec::new(),
        };
        let _ = unsafe {
            EnumWindows(
                Some(enum_window_cb),
                LPARAM(&mut state as *mut EnumState as isize),
            )
        };
        state.out
    }

    pub fn move_or_resize_window(window_id: u64, bounds: WindowBounds) {
        let hwnd = HWND(window_id as usize as *mut c_void);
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

    pub fn focus_window(window_id: u64) {
        let hwnd = HWND(window_id as usize as *mut c_void);
        let _ = unsafe { SetForegroundWindow(hwnd) };
    }

    pub fn minimize_window(window_id: u64) {
        let hwnd = HWND(window_id as usize as *mut c_void);
        let _ = unsafe { ShowWindow(hwnd, SW_MINIMIZE) };
    }

    pub fn maximize_or_restore_window(window_id: u64) {
        let hwnd = HWND(window_id as usize as *mut c_void);
        let zoomed = unsafe { IsZoomed(hwnd) }.as_bool();
        let cmd = if zoomed { SW_RESTORE } else { SW_MAXIMIZE };
        let _ = unsafe { ShowWindow(hwnd, cmd) };
    }

    pub fn close_window(window_id: u64) {
        let hwnd = HWND(window_id as usize as *mut c_void);
        let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }
}
