//! Seamless RemoteApp session and window-synchronization protocol messages.
//!
//! [`SessionViewMode`] selects full-desktop streaming or isolated application capture. In seamless
//! mode the host publishes launchable applications in [`RemoteAppEntry`] and synchronizes proxy
//! windows with [`SeamlessWindowEvent`], while the client sends [`SeamlessClientCommand`] actions.
//! Messages are serialized with bincode inside control messages, so field order and enum variant
//! order are compatibility-sensitive.

use serde::{Deserialize, Serialize};

/// Operating mode of a remote session: full multi-monitor desktop vs seamless isolated application.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionViewMode {
    /// Full desktop streaming of one or more physical/virtual displays.
    FullDesktop {
        /// Host display IDs to stream.
        active_display_ids: Vec<u32>,
    },
    /// Seamless RemoteApp mode: isolated capture of target application and its owned popup/dialog tree.
    SeamlessApp {
        /// Identifier of the application in the host catalog.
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
    /// Stable application identifier used in launch and catalog messages.
    pub app_id: String,
    /// Human-readable application name.
    pub display_name: String,
    /// Path to the application executable on the host.
    pub executable_path: String,
    /// Default command-line arguments for launching the application.
    pub default_args: Vec<String>,
    /// Optional working directory for the launched process.
    pub working_dir: Option<String>,
    /// PNG icon (32x32 or 64x64) for client-side Launchpad / desktop shortcut creation.
    pub icon_png: Vec<u8>,
}

/// Classification of a Windows `HWND` tracked by the host's window-tree synchronization for
/// seamless multi-window rendering.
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

/// Window rectangle in signed desktop coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowBounds {
    /// Horizontal origin in pixels.
    pub x: i32,
    /// Vertical origin in pixels.
    pub y: i32,
    /// Window width in pixels.
    pub width: u32,
    /// Window height in pixels.
    pub height: u32,
}

/// Metadata for one host window tracked in seamless mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeamlessWindowMetadata {
    /// Unique stable window handle identifier (`HWND` cast to `u64`).
    pub window_id: u64,
    /// Owner or parent `HWND` (0 if root window) so popup menus anchor accurately to parent window.
    pub owner_window_id: u64,
    /// Process ID that owns the window.
    pub process_id: u32,
    /// Dedicated video track ID streaming this window's WGC D3D11 texture (or shared composite track).
    pub video_track_id: u16,
    /// Window classification used for popup and dialog handling.
    pub kind: SeamlessWindowKind,
    /// Current window title.
    pub title: String,
    /// Current window bounds.
    pub bounds: WindowBounds,
    /// DPI scaling percentage for the window (100 = 100%).
    pub dpi_scale_percent: u16,
    /// Whether the window can be resized.
    pub is_resizable: bool,
    /// Whether the window currently has focus.
    pub is_focused: bool,
    /// Host z-order value used to sort client proxy windows.
    pub z_order: i32,
}

/// Host -> Client window lifecycle & geometry synchronization events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SeamlessWindowEvent {
    /// Host published an updated catalog of discoverable applications.
    AppCatalogUpdated {
        /// Available applications.
        apps: Vec<RemoteAppEntry>,
    },
    /// A requested application launched successfully.
    AppLaunchSucceeded {
        /// Identifier of the launched application.
        app_id: String,
        /// Root process ID of the launched application.
        root_process_id: u32,
        /// Sandbox virtual display ID when launched in a sandbox, if any.
        sandbox_display_id: Option<u32>,
    },
    /// A requested application failed to launch.
    AppLaunchFailed {
        /// Identifier of the application that failed to launch.
        app_id: String,
        /// Human-readable failure reason.
        reason: String,
    },
    /// A tracked host window was created.
    WindowCreated {
        /// Initial window metadata.
        meta: SeamlessWindowMetadata,
    },
    /// A tracked window moved, resized, or changed stacking order.
    WindowGeometryChanged {
        /// Window identifier.
        window_id: u64,
        /// New window bounds.
        bounds: WindowBounds,
        /// New z-order value.
        z_order: i32,
    },
    /// A tracked window changed title.
    WindowTitleChanged {
        /// Window identifier.
        window_id: u64,
        /// New window title.
        title: String,
    },
    /// Window focus changed.
    WindowFocusChanged {
        /// Focused window identifier, if any.
        focused_window_id: Option<u64>,
    },
    /// A tracked window was closed.
    WindowClosed {
        /// Window identifier.
        window_id: u64,
    },
}

/// Client -> Host commands to launch apps and manipulate local proxy windows seamlessly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SeamlessClientCommand {
    /// Requests the current application catalog.
    RequestAppCatalog,
    /// Requests launching an application.
    LaunchApp {
        /// Identifier of the application to launch.
        app_id: String,
        /// Optional executable path override.
        override_path: Option<String>,
        /// Command-line arguments for the launch.
        args: Vec<String>,
        /// Optional initial window viewport.
        initial_viewport: Option<WindowBounds>,
        /// Whether to launch on a hidden virtual-display sandbox.
        use_virtual_display_sandbox: bool,
        /// Whether to isolate the application's process-tree audio.
        isolate_process_audio: bool,
    },
    /// Requests moving or resizing a proxy window.
    MoveOrResizeWindow {
        /// Target window identifier.
        window_id: u64,
        /// Requested window bounds.
        new_bounds: WindowBounds,
    },
    /// Requests focusing a window.
    FocusWindow {
        /// Target window identifier.
        window_id: u64,
    },
    /// Requests minimizing a window.
    MinimizeWindow {
        /// Target window identifier.
        window_id: u64,
    },
    /// Requests maximizing or restoring a window.
    MaximizeOrRestoreWindow {
        /// Target window identifier.
        window_id: u64,
    },
    /// Requests closing a window.
    CloseWindow {
        /// Target window identifier.
        window_id: u64,
    },
}
