use serde::{Deserialize, Serialize};

/// Operating mode of a remote session: full multi-monitor desktop vs seamless isolated application.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionViewMode {
    /// Full desktop streaming of one or more physical/virtual displays.
    FullDesktop { active_display_ids: Vec<u32> },
    /// Seamless RemoteApp mode: isolated capture of target application and its owned popup/dialog tree.
    SeamlessApp {
        app_id: String,
        /// Isolate the launched app onto a hidden IDD virtual monitor so physical monitor isn't disturbed
        /// and Windows DWM never suspends rendering.
        use_virtual_display_sandbox: bool,
        /// Capture only this process tree's audio via WASAPI Process Loopback API.
        isolate_process_audio: bool,
    },
}

/// Discoverable application entry scanned from Windows Start Menu / Registry / AppX.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAppEntry {
    pub app_id: String,
    pub display_name: String,
    pub executable_path: String,
    pub default_args: Vec<String>,
    pub working_dir: Option<String>,
    /// PNG icon (32x32 or 64x64) for client-side Launchpad / desktop shortcut creation.
    pub icon_png: Vec<u8>,
}

/// Classification of Windows `HWND` tracked by `SetWinEventHook` for seamless multi-window rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SeamlessWindowKind {
    /// Main top-level application window (`WS_OVERLAPPEDWINDOW` / custom DWM titlebar).
    MainWindow,
    /// Win32 context menu (`#32768`) or XAML/WinUI/Qt popup menu.
    PopupMenu,
    /// ComboBox dropdown list.
    ComboDropdown,
    /// Transient hover tooltip.
    Tooltip,
    /// Owned modal or modeless dialog (e.g., File Open/Save dialog, Preferences).
    Dialog,
    /// Floating tool palette or secondary document window of the same process.
    SecondaryWindow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowBounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeamlessWindowMetadata {
    /// Unique stable window handle identifier (`HWND` cast to `u64`).
    pub window_id: u64,
    /// Owner or parent `HWND` (0 if root window) so popup menus anchor accurately to parent window.
    pub owner_window_id: u64,
    pub process_id: u32,
    /// Dedicated video track ID streaming this window's WGC D3D11 texture (or shared composite track).
    pub video_track_id: u16,
    pub kind: SeamlessWindowKind,
    pub title: String,
    pub bounds: WindowBounds,
    pub dpi_scale_percent: u16,
    pub is_resizable: bool,
    pub is_focused: bool,
    pub z_order: i32,
}

/// Host -> Client window lifecycle & geometry synchronization events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SeamlessWindowEvent {
    AppCatalogUpdated {
        apps: Vec<RemoteAppEntry>,
    },
    AppLaunchSucceeded {
        app_id: String,
        root_process_id: u32,
        sandbox_display_id: Option<u32>,
    },
    AppLaunchFailed {
        app_id: String,
        reason: String,
    },
    WindowCreated {
        meta: SeamlessWindowMetadata,
    },
    WindowGeometryChanged {
        window_id: u64,
        bounds: WindowBounds,
        z_order: i32,
    },
    WindowTitleChanged {
        window_id: u64,
        title: String,
    },
    WindowFocusChanged {
        focused_window_id: Option<u64>,
    },
    WindowClosed {
        window_id: u64,
    },
}

/// Client -> Host commands to launch apps and manipulate local proxy windows seamlessly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SeamlessClientCommand {
    RequestAppCatalog,
    LaunchApp {
        app_id: String,
        override_path: Option<String>,
        args: Vec<String>,
        initial_viewport: Option<WindowBounds>,
        use_virtual_display_sandbox: bool,
        isolate_process_audio: bool,
    },
    MoveOrResizeWindow {
        window_id: u64,
        new_bounds: WindowBounds,
    },
    FocusWindow {
        window_id: u64,
    },
    MinimizeWindow {
        window_id: u64,
    },
    MaximizeOrRestoreWindow {
        window_id: u64,
    },
    CloseWindow {
        window_id: u64,
    },
}
