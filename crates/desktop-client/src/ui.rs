//! Desktop operator cockpit built on `egui`/`eframe`.
//!
//! The module renders three pages: the device page (passive LAN discovery and manual WAN
//! peers), the settings page (asymmetric role, security, quality and signaling configuration),
//! and the remote page (multi-session tabs, heterogeneous Multi-Screen Wall and simultaneous
//! multi-host input broadcast).
//!
//! Connection flow: `connect_to_lan_peer` and `connect_to_manual_peer` build a `ConnectRequest`
//! and send it through `cmd_tx` to a background tokio task that calls `viewer::connect`, which
//! routes to `ClientSession::connect_direct_lan` or `connect_via_cluster`. Connected sessions
//! arrive back on `evt_rx` and are stored in `DesktopApp::sessions`, one `Viewer` per remote
//! host.
//!
//! By default the app runs in `RoleMode::ControllerOnly`: no inbound listener, no signaling
//! host registration and no LAN beacon broadcast, while LAN discovery packets are still
//! received passively. Hosting is enabled only when the configuration combines
//! `RoleMode::HostOrPeer` with `allow_incoming` (`--enable-host`, `--smoke-host`,
//! `--console-host`, `--install-service` or the settings page).
//!
//! Platform support: the UI itself is cross-platform; native D3D11 satellite windows, the
//! Windows service integration and the Windows clipboard manager are `#[cfg(windows)]`, while
//! CJK font lookup and clipboard fallbacks differ per OS.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

mod devices_model;
mod dialogs;
mod projection;
mod quality;
mod session_bar;
mod theme;
mod workspace;

use devices_model::{DeviceCardItem, DeviceFilterTab, DeviceViewMode};
use dialogs::{
    CredentialCommitOnSuccess, PasswordPromptDialog, PeerEditorDialog, PendingCredentialConnect,
    QuickConnectDialog,
};
use session_bar::SessionPopover;
use workspace::CardRoutePreference;

use parking_lot::Mutex;
use prismadesk_client_core::{SessionConnectionState, UiEvent};
use prismadesk_net::DeviceIdentity;
use prismadesk_proto::{
    AudioCodec, ClipboardFormatKind, ClipboardPayload, ClipboardPolicy, ControlMessage,
    DEFAULT_LAN_DISCOVERY_PORT, DisplayDescriptor, DisplayMappingReport, DisplayMappingStatus,
    HostPowerCommand, InputEvent, ServerClusterConfig, TransportTier, VirtualDisplayCommand,
};
use tokio::sync::mpsc;
use tracing::warn;

use crate::audio_out::{AudioPlayer, AvSyncClock};
use crate::clipboard_dispatch::{
    ClipboardDispatchScope, ClipboardOrigin, ClipboardTarget, dispatch_local_clipboard,
    format_push_notice,
};
use crate::clipboard_sync::{
    InboundClipboardDecision, LocalClipboardSyncState, PasteDispatchCmd, ReliablePasteCoordinator,
    SessionClipboardTracker, ToastAction, WindowToast,
};
use crate::config::{
    self, AppConfig, ManualPeer, ProjectionDisplayMode, ResolvedKeyboardMapping, ServerSettings,
};
use crate::decode::{FrameSlot, RgbaFrameSink, find_ffmpeg};
use crate::discovery::{Beacon, DiscoveredPeer, Discovery};
use crate::host::{HostAgent, HostStatus, backend_factory, settings_from_config};
use crate::hotkey_grab::{GrabbedEvent, OperatorHotkeyAction, SystemChordGrabber};
use crate::input::{self, HeldInputTracker, PointerTracker};
use crate::input_target::{
    ActiveDragState, ControlTarget, FocusOwner, InputRoute, InputTargetState,
    MenuDismissSuppression, ReleaseTargets, SessionId, WindowInstance, is_release_event,
    release_targets, should_preserve_intra_session_drag,
};
use crate::local_clipboard::{
    LocalClipboardBackend, SystemLocalClipboard, normalize_for_windows, validate_plain_text,
};
use crate::mac_keymap::{MacInputPipeline, OperatorAction, PipelineAction};
#[cfg(any(not(windows), test))]
use crate::satellite_win::plan_satellite_monitors;
use crate::satellite_win::{
    LocalMonitorRect, SatelliteCursorBitmap, SatelliteCursorUpdate, SatelliteInputEvent,
    SatelliteWindowManager, SequencedSatelliteEvent, SwapChainTelemetry, compute_aspect_viewport,
    drain_satellite_events,
    viewport_backend::{ViewportFullscreenAction, ViewportWindowSnapshot},
};
use crate::viewer::connection_recovery::{
    ConnectionPhase, FailureClass, RecoveryAction, RecoveryState, classify_failure, failure_advice,
    first_frame_advice, first_frame_stage,
};
use crate::viewer::track_metrics::{PresentReceipt, TrackActivity, TrackMetricsSnapshot};
use crate::viewer::{
    self, ConnectRequest, DisplayStateDelta, MultiTrackSink, RemoteCursorSlot,
    RemoteCursorSnapshot, Route, ViewerSession, ViewerSinks,
};
use std::sync::atomic::{AtomicBool, Ordering};

#[path = "cursor_cache.rs"]
pub(crate) mod cursor_cache;
#[path = "cursor_overlay.rs"]
pub(crate) mod cursor_overlay;
#[path = "display_switch.rs"]
pub(crate) mod display_switch;

use self::display_switch::DisplaySelection;

/// Pure result of splitting a display list for 3-window-in-one projection (ROOT carries the
/// primary monitor while secondary monitors get dedicated shared-texture viewports).
#[cfg(any(not(windows), test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct ViewportProjectionPlan {
    /// `(remote_display_id, assigned_local_monitor)` rendered directly in the ROOT window.
    root: Option<(u32, LocalMonitorRect)>,
    /// Remaining remote displays rendered in secondary egui viewport windows.
    secondary_displays: Vec<DisplayDescriptor>,
}

/// Splits remote `displays` across the ROOT window (primary monitor) and secondary viewports so
/// N physical monitors use exactly N projection windows with zero redundant console window.
#[cfg(any(not(windows), test))]
fn plan_viewport_projection(
    displays: &[DisplayDescriptor],
    local_monitors: &[LocalMonitorRect],
    mapping_report: Option<&DisplayMappingReport>,
) -> ViewportProjectionPlan {
    if displays.is_empty() {
        return ViewportProjectionPlan {
            root: None,
            secondary_displays: Vec::new(),
        };
    }
    let planned = plan_satellite_monitors(displays, local_monitors, mapping_report);
    let root_idx = planned
        .iter()
        .position(|monitor| monitor.is_primary)
        .unwrap_or(0);
    let root = Some((displays[root_idx].display_id, planned[root_idx]));
    let secondary_displays = displays
        .iter()
        .enumerate()
        .filter(|(idx, _)| *idx != root_idx)
        .map(|(_, desc)| desc.clone())
        .collect();
    ViewportProjectionPlan {
        root,
        secondary_displays,
    }
}

/// Target window promoted into native fullscreen by [`ProjectionFullscreenSequencer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FullscreenTarget {
    /// Secondary viewport displaying `display_id` on `os_monitor_index`.
    Secondary {
        display_id: u32,
        os_monitor_index: Option<usize>,
    },
    /// Root cockpit window displaying the primary remote monitor on `os_monitor_index`.
    Root { os_monitor_index: Option<usize> },
}

/// Delay between sequential native fullscreen transitions to prevent concurrent Cocoa animations.
const FULLSCREEN_STEP_DELAY: Duration = Duration::from_millis(120);
/// Fallback timeout when the OS does not echo a fullscreen acknowledgement promptly.
const FULLSCREEN_INFLIGHT_TIMEOUT: Duration = Duration::from_millis(700);

/// Pure time-driven scheduler that staggers native fullscreen transitions one monitor at a time.
#[derive(Debug)]
struct ProjectionFullscreenSequencer {
    queue: VecDeque<FullscreenTarget>,
    in_flight: Option<(FullscreenTarget, Instant)>,
    next_ready_at: Instant,
}

impl Default for ProjectionFullscreenSequencer {
    fn default() -> Self {
        Self {
            queue: VecDeque::new(),
            in_flight: None,
            next_ready_at: Instant::now(),
        }
    }
}

impl ProjectionFullscreenSequencer {
    /// Replaces any queued transitions with `secondaries` followed by `root`.
    fn enqueue_session(
        &mut self,
        secondaries: Vec<(u32, Option<usize>)>,
        root: Option<Option<usize>>,
        now: Instant,
    ) {
        self.queue.clear();
        self.in_flight = None;
        for (display_id, os_monitor_index) in secondaries {
            self.queue.push_back(FullscreenTarget::Secondary {
                display_id,
                os_monitor_index,
            });
        }
        if let Some(os_monitor_index) = root {
            self.queue
                .push_back(FullscreenTarget::Root { os_monitor_index });
        }
        self.next_ready_at = now + FULLSCREEN_STEP_DELAY;
    }

    /// Cancels all pending and in-flight fullscreen transitions.
    fn clear(&mut self) {
        self.queue.clear();
        self.in_flight = None;
    }

    /// Marks the currently in-flight secondary viewport as having entered native fullscreen.
    fn notify_entered_secondary(&mut self, display_id: u32, now: Instant) {
        if matches!(
            self.in_flight,
            Some((FullscreenTarget::Secondary { display_id: id, .. }, _)) if id == display_id
        ) {
            self.in_flight = None;
            self.next_ready_at = now + FULLSCREEN_STEP_DELAY;
        }
    }

    /// Marks the currently in-flight ROOT window as having entered native fullscreen.
    fn notify_entered_root(&mut self, now: Instant) {
        if matches!(self.in_flight, Some((FullscreenTarget::Root { .. }, _))) {
            self.in_flight = None;
            self.next_ready_at = now + FULLSCREEN_STEP_DELAY;
        }
    }

    /// Advances the state machine and returns the next target ready to be dispatched, if any.
    fn poll_next(&mut self, now: Instant) -> Option<FullscreenTarget> {
        if let Some((_, started_at)) = self.in_flight {
            if now.saturating_duration_since(started_at) >= FULLSCREEN_INFLIGHT_TIMEOUT {
                self.in_flight = None;
                self.next_ready_at = now;
            } else {
                return None;
            }
        }
        if now < self.next_ready_at {
            return None;
        }
        let next = self.queue.pop_front()?;
        self.in_flight = Some((next, now));
        Some(next)
    }

    /// Whether any transition is queued or waiting for acknowledgement.
    fn is_busy(&self) -> bool {
        self.in_flight.is_some() || !self.queue.is_empty()
    }
}

/// Top-level page selected in the Windows App navigation rail or remote session view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    /// 星标收藏的常用设备卡片网格。
    Favorites,
    /// Discovered LAN hosts plus manually saved cross-network / direct peers.
    Devices,
    /// 本机作为受控端的安全角色、设备号、访问密码与后台服务管理。
    HostAccess,
    /// Editable configuration draft for launch mode, quality and signaling.
    Settings,
    /// Active remote-control sessions; pure canvas with floating connection bar.
    Remote,
}

/// Vertical thickness (logical points) of the top-center hot zone that reveals the floating
/// connection bar. Kept generous enough so moving near the top edge reveals the bar without
/// slamming into the very top pixel and waking the macOS system menu bar, and overlaps the
/// macOS fullscreen offset bar's hit area (`34.0 - 6.0 = 28.0 <= 32.0`).
const PIN_BAR_HOT_ZONE_HEIGHT: f32 = 32.0;
/// Half-width fraction of the viewport around the horizontal center covered by the hot zone
/// (the centered 30%–70% band, leaving 30% clear on each side for window buttons and outer tabs).
const PIN_BAR_HOT_ZONE_HALF_WIDTH_FRACTION: f32 = 0.20;
/// Default vertical anchor offset (logical points) for the floating connection bar in windowed
/// mode and on non-macOS platforms.
const PIN_BAR_TOP_OFFSET_DEFAULT: f32 = 8.0;
/// Vertical anchor offset (logical points) on macOS fullscreen or edge-to-edge borderless spans,
/// keeping the floating bar clear of the auto-revealed macOS system menu bar and window controls.
const PIN_BAR_TOP_OFFSET_MACOS_FULLSCREEN: f32 = 34.0;
/// How long the pointer must continuously touch the top-center hot zone before the pin bar
/// appears.
const PIN_BAR_SHOW_DELAY: Duration = Duration::from_millis(180);
/// Grace period after the pointer leaves both the hot zone and the revealed pin bar before an
/// unpinned bar auto-hides.
const PIN_BAR_HIDE_LINGER: Duration = Duration::from_millis(600);

/// Returns the top vertical anchor offset (logical points) for the floating connection bar.
fn pin_bar_top_offset(is_macos: bool, fullscreen_or_edge_to_edge: bool) -> f32 {
    if is_macos && fullscreen_or_edge_to_edge {
        PIN_BAR_TOP_OFFSET_MACOS_FULLSCREEN
    } else {
        PIN_BAR_TOP_OFFSET_DEFAULT
    }
}

/// Returns whether `pos` touches the top-center edge hot zone of `screen`.
///
/// The zone spans the top `PIN_BAR_HOT_ZONE_HEIGHT` logical points (32 pt) inside `screen` and
/// the centered ±20% horizontal band (30%–70% of the width).
fn point_in_pin_hot_zone(screen: egui::Rect, pos: egui::Pos2) -> bool {
    if screen.width() <= 0.0 || screen.height() <= 0.0 {
        return false;
    }
    let dx = pos.x - screen.center().x;
    let half_band = screen.width() * PIN_BAR_HOT_ZONE_HALF_WIDTH_FRACTION;
    let dy = pos.y - screen.top();
    dx >= -half_band && dx <= half_band && dy >= 0.0 && dy <= PIN_BAR_HOT_ZONE_HEIGHT
}

/// Returns whether the top-edge connection-bar hot zone should activate for the current frame.
///
/// Active mouse drags (`dragging == true`) suppress hot-zone activation so dragging a remote
/// window to the top edge of the monitor never pops the connection bar over its title bar.
fn pin_hot_zone_active(dragging: bool, screen: egui::Rect, pointer: Option<egui::Pos2>) -> bool {
    !dragging && pointer.is_some_and(|pos| point_in_pin_hot_zone(screen, pos))
}

/// Returns whether the cockpit should use the chrome-less immersive remote layout.
fn immersive_layout_active(fullscreen: bool, page: Page, session_count: usize) -> bool {
    fullscreen && page == Page::Remote && session_count > 0
}

/// Pure auto-hide state machine for the immersive top-center pin bar.
///
/// The gate is driven once per frame with the pointer classification:
/// - `in_hot_zone`: pointer touches the top-center reveal edge;
/// - `in_bar`: pointer is over the revealed capsule.
///
/// An unpinned bar stays hidden until the pointer has remained in the hot zone continuously
/// for `PIN_BAR_SHOW_DELAY` (180 ms). Once revealed, leaving both regions starts the
/// `PIN_BAR_HIDE_LINGER` grace period before auto-hiding. Pinning keeps the bar visible
/// regardless of pointer position until unpinned.
#[derive(Debug, Default)]
struct EdgeHoverGate {
    /// First timestamp of the current continuous top-zone hover while hidden.
    hover_since: Option<Instant>,
    /// First timestamp after the pointer left both the hot zone and bar while visible.
    linger_since: Option<Instant>,
    /// Whether the capsule is currently revealed (unpinned visibility state).
    visible: bool,
    /// Whether the operator pinned the capsule open.
    pinned: bool,
}

impl EdgeHoverGate {
    /// Advances the gate to `now` and returns whether the capsule should be visible.
    fn update(&mut self, now: Instant, in_hot_zone: bool, in_bar: bool) -> bool {
        let active = in_hot_zone || in_bar;
        if self.pinned {
            self.visible = true;
            self.hover_since = None;
            self.linger_since = None;
            return true;
        }
        if self.visible {
            if active {
                self.linger_since = None;
            } else {
                let since = *self.linger_since.get_or_insert(now);
                if now.saturating_duration_since(since) >= PIN_BAR_HIDE_LINGER {
                    self.visible = false;
                    self.linger_since = None;
                    self.hover_since = None;
                }
            }
            return self.visible;
        }
        self.linger_since = None;
        if in_hot_zone {
            match self.hover_since {
                Some(since) if now.saturating_duration_since(since) >= PIN_BAR_SHOW_DELAY => {
                    self.visible = true;
                    self.hover_since = None;
                }
                Some(_) => {}
                None => self.hover_since = Some(now),
            }
        } else {
            self.hover_since = None;
        }
        self.visible
    }

    /// Toggles pinning. Pinning reveals the bar immediately; unpinning starts the hide grace.
    fn toggle_pin(&mut self, now: Instant) {
        self.pinned = !self.pinned;
        if self.pinned {
            self.visible = true;
            self.hover_since = None;
            self.linger_since = None;
        } else {
            self.hover_since = None;
            self.linger_since = self.visible.then_some(now);
        }
    }

    /// Resets visibility, hover timers and pin state (on leaving immersive/fullscreen).
    fn reset(&mut self) {
        *self = Self::default();
    }

    /// Whether the capsule should be painted right now.
    fn is_visible(&self) -> bool {
        self.pinned || self.visible
    }

    /// Whether the operator pinned the capsule open.
    fn is_pinned(&self) -> bool {
        self.pinned
    }

    /// Whether the gate needs a fast repaint tick (≤16 ms) to evaluate its timers promptly.
    fn needs_fast_tick(&self) -> bool {
        self.hover_since.is_some() || (self.is_visible() && !self.pinned)
    }
}

/// How a remote screen image is sized inside its tile or panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScaleMode {
    /// Fit inside the available tile/panel while preserving aspect ratio and snapping to Retina pixels.
    FitWindow,
    /// Map 1 remote pixel to 1 physical Retina pixel when it fits inside the panel.
    PixelExact1To1,
}

/// Which remote displays a session renders in the remote page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorLayoutMode {
    /// Simultaneous Multi-Monitor Wall: renders all active remote displays live at once
    /// (1 screen = full panel, 2 = 2×1 side-by-side, 3–4 = 2×2, 5+ = responsive grid).
    AllScreensWall,
    /// Focuses a single remote display `display_id` at `FitWindow` or `PixelExact1To1`.
    SingleDisplay(u32),
}

/// Geometry input for placing one remote screen tile in the Multi-Screen Wall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WallTileSpec {
    /// Video track id carrying this display.
    pub track_id: u16,
    /// Host display id that the tiles are matched against for pointer routing.
    pub display_id: u32,
    /// Virtual-desktop X origin of the display on the host, used for spatial ordering.
    pub desktop_x: i32,
    /// Virtual-desktop Y origin of the display on the host, used for spatial ordering.
    pub desktop_y: i32,
    /// Display width in remote pixels.
    pub width: u32,
    /// Display height in remote pixels.
    pub height: u32,
    /// Display refresh rate in hertz, or zero until the host reports it.
    pub refresh_hz: u16,
}

impl WallTileSpec {
    /// Use the remote coordinate space for the image and cursor together. Without a
    /// descriptor, preserve the frame's aspect ratio and let display IDs break position ties.
    fn for_track(
        track_id: u16,
        display_id: u32,
        frame_size: (u32, u32),
        display: Option<&DisplayDescriptor>,
    ) -> Self {
        let (width, height) = display
            .filter(|d| d.width > 0 && d.height > 0)
            .map_or(frame_size, |d| (d.width, d.height));
        Self {
            track_id,
            display_id,
            desktop_x: display.map_or(0, |d| d.desktop_x),
            desktop_y: display.map_or(0, |d| d.desktop_y),
            width,
            height,
            refresh_hz: display.map_or(0, |d| d.refresh_hz),
        }
    }
}

/// A stream's frame rate cannot tell us the remote monitor's refresh rate.
fn display_mode_label(width: u32, height: u32, refresh_hz: u16) -> String {
    if refresh_hz == 0 {
        format!("{width}×{height}")
    } else {
        format!("{width}×{height} @{refresh_hz}Hz")
    }
}

/// Computed screen rectangle for one remote monitor tile inside the Multi-Screen Wall.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WallTilePlacement {
    /// Position of the tile in the spatially sorted order, starting at zero.
    pub index: usize,
    /// Video track id rendered into this tile.
    pub track_id: u16,
    /// Host display id rendered into this tile.
    pub display_id: u32,
    /// Grid cell belonging to the tile, already shrunk by the gutter when applicable.
    pub cell_rect: egui::Rect,
    /// Retina-snapped rectangle where the remote image is drawn inside `cell_rect`.
    pub image_rect: egui::Rect,
    /// Display width in remote pixels.
    pub width: u32,
    /// Display height in remote pixels.
    pub height: u32,
    /// Display refresh rate in hertz, or zero when unknown.
    pub refresh_hz: u16,
}

/// Quick-send system chords supported from the remote toolbar and broadcast mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemChord {
    /// `Alt+Tab` task switcher.
    AltTab,
    /// A single tap of the left Windows/Super key.
    WindowsKey,
    /// `Ctrl+Shift+Esc` to open Task Manager directly.
    CtrlShiftEsc,
    /// `Win+D` to show the host desktop.
    WinShowDesktop,
}

/// Builds the user-facing notice for a host display-mapping report.
///
/// Returns the message and whether it should be shown as an error: an empty report or any
/// degraded/failed entry marks the notice as an error.
fn display_mapping_notice(label: &str, report: &DisplayMappingReport) -> (String, bool) {
    if report.entries.is_empty() {
        return (
            format!("{label}：被控端返回了空显示映射，未启用任何远端画面"),
            true,
        );
    }
    let count = |status| {
        report
            .entries
            .iter()
            .filter(|entry| entry.status == status)
            .count()
    };
    let exact = count(DisplayMappingStatus::Exact);
    let degraded = count(DisplayMappingStatus::Degraded);
    let failed = count(DisplayMappingStatus::Failed);
    let details = report
        .entries
        .iter()
        .filter(|entry| entry.status != DisplayMappingStatus::Exact)
        .take(2)
        .map(|entry| format!("屏{}：{}", entry.display_index + 1, entry.detail))
        .collect::<Vec<_>>()
        .join("；");
    (
        format!(
            "{label}：显示映射完成，精确 {exact} / 降级 {degraded} / 失败 {failed}{}",
            if details.is_empty() {
                String::new()
            } else {
                format!("。{details}")
            }
        ),
        failed > 0 || degraded > 0,
    )
}

/// Transient banner message shown under the top bar; expires after eight seconds.
struct Notice {
    /// Text displayed to the operator.
    text: String,
    /// Selects the red error color instead of the green success color.
    is_error: bool,
    /// Creation timestamp used by `poll` to expire the notice.
    at: Instant,
}

/// Maximum wait for a host privacy report before the request becomes unconfirmed.
const PRIVACY_ACK_TIMEOUT: Duration = Duration::from_secs(5);
/// A host refreshes every second. Lost updates cannot leave a permanent success indicator.
const PRIVACY_REPORT_TTL: Duration = Duration::from_secs(3);

/// Operator-facing privacy state, never derived from the click itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrivacyModePhase {
    Off,
    Pending,
    Partial,
    Active,
    Failed,
    Unconfirmed,
}

/// Component-level host evidence associated with one privacy response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PrivacyModeReport {
    detailed: bool,
    active: bool,
    curtain_monitors: u32,
    physical_monitors: u32,
    physical_input_blocked: bool,
    local_speakers_muted: bool,
}

impl PrivacyModeReport {
    fn any_active(self) -> bool {
        self.curtain_monitors > 0 || self.physical_input_blocked || self.local_speakers_muted
    }

    fn fully_active(self) -> bool {
        self.detailed
            && self.active
            && self.physical_monitors > 0
            && self.curtain_monitors == self.physical_monitors
            && self.physical_input_blocked
    }
}

/// Local intent and transport send boundary. PrivacyModeStatus has no wire request ID.
#[derive(Debug)]
struct PrivacyModeRequest {
    desired: bool,
    requested_at: Instant,
    sent_at: Option<Arc<OnceLock<Instant>>>,
    confirmed: bool,
    timed_out: bool,
    send_failed: bool,
}

/// Reports are observations, not FIFO acknowledgements. Only a new request on this connection
/// can authorize a transition to Active; subsequent observations can revoke or refresh it.
#[derive(Debug, Default)]
struct PrivacyModeState {
    connected: bool,
    topology_active: bool,
    latest: Option<PrivacyModeRequest>,
    observation: Option<(PrivacyModeReport, Instant)>,
    uncertain: bool,
}

impl PrivacyModeState {
    fn set_connected(&mut self, connected: bool) {
        if self.connected && !connected {
            self.latest = None;
            self.observation = None;
            self.topology_active = false;
            self.uncertain = true;
        }
        self.connected = connected;
    }

    fn update_topology(&mut self, active: bool) {
        self.topology_active = active;
        // The topology can arrive before the emergency OFF report (or instead of it).
        if !active && self.is_fully_active() {
            self.observation = None;
            self.uncertain = true;
        }
    }

    fn begin_request(&mut self, desired: bool, now: Instant) -> &mut PrivacyModeRequest {
        self.observation = None;
        self.uncertain = false;
        self.latest.insert(PrivacyModeRequest {
            desired,
            requested_at: now,
            sent_at: None,
            confirmed: false,
            timed_out: false,
            send_failed: false,
        })
    }

    fn receive_report(&mut self, report: PrivacyModeReport, received_at: Instant) {
        if !self.connected || self.observation.is_some_and(|(_, at)| received_at < at) {
            return;
        }
        if let Some(request) = &mut self.latest {
            // Compare receive time, not UI dequeue time. The writer can still be queued.
            if received_at <= request.requested_at
                || request
                    .sent_at
                    .as_ref()
                    .is_some_and(|sent| sent.get().is_none_or(|sent_at| received_at <= *sent_at))
            {
                return;
            }
            if !request.confirmed
                && received_at.duration_since(request.requested_at) >= PRIVACY_ACK_TIMEOUT
            {
                request.timed_out = true;
            }
            if report.detailed && !report.any_active() {
                // After a confirmed ON, local unlock ends the intent. A reordered old ON
                // must not bring that success back, even if the OFF topology arrived first.
                if !request.desired || request.confirmed || request.timed_out {
                    self.latest = None;
                }
            } else if request.desired && !request.timed_out && report.fully_active() {
                request.confirmed = true;
            }
        }
        self.uncertain = !report.detailed;
        self.topology_active = report.detailed
            && report.physical_monitors > 0
            && report.curtain_monitors == report.physical_monitors;
        self.observation = Some((report, received_at));
    }

    fn poll(&mut self, now: Instant) {
        if let Some((report, at)) = self.observation
            && report.any_active()
            && now.saturating_duration_since(at) >= PRIVACY_REPORT_TTL
        {
            self.observation = None;
            self.uncertain = true;
        }
        if let Some(request) = &mut self.latest
            && !request.confirmed
            && now.saturating_duration_since(request.requested_at) >= PRIVACY_ACK_TIMEOUT
        {
            request.timed_out = true;
        }
    }

    fn next_desired(&self) -> bool {
        match self.phase() {
            PrivacyModePhase::Off => true,
            PrivacyModePhase::Failed => self.latest.as_ref().is_some_and(|r| r.desired),
            _ => false,
        }
    }

    fn phase(&self) -> PrivacyModePhase {
        if !self.connected || self.uncertain {
            return PrivacyModePhase::Unconfirmed;
        }
        let Some(request) = &self.latest else {
            return if self.topology_active || self.observation.is_some_and(|(r, _)| r.any_active())
            {
                PrivacyModePhase::Unconfirmed
            } else {
                PrivacyModePhase::Off
            };
        };
        if request.send_failed {
            return PrivacyModePhase::Failed;
        }
        let Some((report, _)) = self.observation else {
            return if request.timed_out {
                PrivacyModePhase::Unconfirmed
            } else {
                PrivacyModePhase::Pending
            };
        };
        if report.fully_active() {
            // A late ON while cancelling is not confirmation of either request.
            if request.timed_out {
                PrivacyModePhase::Unconfirmed
            } else if request.desired && request.confirmed {
                PrivacyModePhase::Active
            } else {
                PrivacyModePhase::Pending
            }
        } else if report.any_active() {
            PrivacyModePhase::Partial
        } else {
            PrivacyModePhase::Failed
        }
    }

    fn is_fully_active(&self) -> bool {
        self.phase() == PrivacyModePhase::Active
    }

    fn toolbar_label(&self) -> String {
        let detail = match self.phase() {
            PrivacyModePhase::Off => return "🕶 Host Privacy Mode".to_string(),
            PrivacyModePhase::Pending => "待确认",
            PrivacyModePhase::Partial => "部分生效",
            PrivacyModePhase::Active => "已生效",
            PrivacyModePhase::Failed => "失败",
            PrivacyModePhase::Unconfirmed => "未确认",
        };
        format!("🕶 Host Privacy Mode: {detail}")
    }

    fn component_summary(&self) -> String {
        match self.phase() {
            PrivacyModePhase::Pending => {
                return "等待宿主确认物理屏、物理键鼠和扬声器状态；再次点击可撤销".into();
            }
            PrivacyModePhase::Unconfirmed => {
                return "宿主状态未确认（旧端、超时或断连）；再次点击可撤销".into();
            }
            _ => {}
        }
        let Some((report, _)) = self.observation else {
            return "尚未请求隐私模式".into();
        };
        format!(
            "物理屏覆盖 {}/{}；物理键鼠{}；扬声器{}",
            report.curtain_monitors,
            report.physical_monitors,
            if report.physical_input_blocked {
                "已锁定"
            } else {
                "未锁定"
            },
            if report.local_speakers_muted {
                "已静音"
            } else {
                "未静音"
            }
        )
    }
}

/// Exact decoder/target identity behind one successfully uploaded first frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TrackBinding {
    track_id: u16,
    target_id: u32,
    generation: u64,
}

/// Evidence that a frame from the current track generation reached the satellite window.
///
/// `first_frame_pts_us` is the capture PTS of the first frame uploaded for this track generation,
/// or zero when the decoder does not report PTS (for example the FFmpeg fallback). Satellite
/// input compares the last presented PTS against this watermark instead of requiring equality
/// with the latest published PTS, so a presenter that trails the publisher and a zero-PTS
/// decoder both unlock input once a frame of the current generation is on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SatelliteInputWatermark {
    /// Track bound to the display when the first frame of this generation arrived.
    track_id: u16,
    /// Live decoder generation of that track.
    track_generation: u64,
    /// Capture PTS of the first uploaded frame for this track generation, or 0 when unknown.
    first_frame_pts_us: u64,
}

/// Stable inputs that define one satellite window reconciliation request.
///
/// Backoff is keyed on this snapshot so topology, subscription, decoder-generation or
/// manual-close changes retry immediately, while an unchanged persistent failure stays throttled.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SatelliteSyncRequestKey {
    preferred_ids: Vec<u32>,
    bindings: Vec<(u16, u32, u64)>,
    closed_displays: Vec<u32>,
}

impl SatelliteSyncRequestKey {
    fn new(
        preferred_ids: &[u32],
        bindings: &[(u16, u32, u64)],
        closed_displays: &BTreeSet<u32>,
    ) -> Self {
        let mut bindings = bindings.to_vec();
        bindings.sort_unstable();
        bindings.dedup();
        Self {
            preferred_ids: preferred_ids.to_vec(),
            bindings,
            closed_displays: closed_displays.iter().copied().collect(),
        }
    }
}

/// Base retry delay after the first failed satellite topology sync.
const SATELLITE_SYNC_RETRY_BASE: Duration = Duration::from_millis(500);
/// Maximum retry delay for a persistently failing satellite topology sync.
const SATELLITE_SYNC_RETRY_MAX: Duration = Duration::from_secs(5);
/// Automatic retry budget for one unchanged failing request before pausing retries until a
/// relevant state change or explicit user action (bounds repeated 5-second startup handshake
/// stalls on the UI thread).
const SATELLITE_SYNC_MAX_AUTO_ATTEMPTS: u32 = 5;

/// Exponential backoff, request-key tracking and error de-duplication for failed satellite
/// window syncs.
///
/// Consecutive failures of the same request retry after 500ms, 1s, 2s, 4s and 5s. After
/// `SATELLITE_SYNC_MAX_AUTO_ATTEMPTS` consecutive failures the request pauses automatic retries
/// so a persistent startup timeout cannot repeatedly block the UI thread; any topology change
/// or changed request key (subscription, decoder generation, preferred displays or manual
/// closes) retries immediately and starts a fresh retry budget. Repeating the same error string
/// does not refresh the user notice until a sync succeeds or the error changes.
#[derive(Debug, Default)]
struct SatelliteSyncBackoff {
    failures: u32,
    retry_at: Option<Instant>,
    failed_request: Option<SatelliteSyncRequestKey>,
    reported_error: Option<String>,
}

impl SatelliteSyncBackoff {
    fn retry_delay(failures: u32) -> Duration {
        let exponent = failures.saturating_sub(1).min(4);
        SATELLITE_SYNC_RETRY_BASE
            .saturating_mul(1u32 << exponent)
            .min(SATELLITE_SYNC_RETRY_MAX)
    }

    fn allows_attempt(
        &self,
        now: Instant,
        request: &SatelliteSyncRequestKey,
        state_changed: bool,
    ) -> bool {
        if state_changed || self.failed_request.as_ref() != Some(request) {
            return true;
        }
        if self.failures >= SATELLITE_SYNC_MAX_AUTO_ATTEMPTS {
            return false;
        }
        self.retry_at.is_none_or(|retry_at| now >= retry_at)
    }

    fn record_success(&mut self) {
        *self = Self::default();
    }

    fn record_failure(&mut self, now: Instant, request: SatelliteSyncRequestKey) {
        if self.failed_request.as_ref() != Some(&request) {
            self.failures = 0;
        }
        self.failures = self.failures.saturating_add(1);
        self.retry_at = Some(now + Self::retry_delay(self.failures));
        self.failed_request = Some(request);
    }

    fn should_notify_error(&mut self, error: &str) -> bool {
        if self.reported_error.as_deref() == Some(error) {
            return false;
        }
        self.reported_error = Some(error.to_owned());
        true
    }
}

/// One active remote-control session inside the multi-session operator cockpit.
struct Viewer {
    /// Stable session identifier used to keep input targeting independent of tab indices.
    session_id: SessionId,
    /// Target device and logical attempt key this session was created from.
    recovery_key: RecoveryKey,
    /// Underlying session with its video tracks, audio packets, clipboard queue and cursor slot.
    remote: ViewerSession,
    /// Cached remote cursor texture and the shape hash it was uploaded for.
    cursor_texture: Option<(u64, egui::TextureHandle)>,
    /// Cached OS-native hardware cursors (`Arc<[u8]>` stays stable so `egui-winit` dedupes in O(1)).
    hw_cursor_cache: cursor_cache::CursorShapeFifo<(u16, u16, egui::CustomCursorImage)>,
    /// Display name (peer name or device id) shown in tabs and status lines.
    label: String,
    /// Human-readable description of the route used to reach this host.
    route: String,
    /// Per-track live GPU textures, uploaded without generating mipmaps.
    track_textures: BTreeMap<u16, egui::TextureHandle>,
    /// Per-track zero-copy IOSurface-backed Metal textures on macOS.
    #[cfg(target_os = "macos")]
    track_gpu_frames: BTreeMap<
        u16,
        (
            Arc<crate::decode::metal_csc::MacIoSurfaceFrame>,
            egui::TextureOptions,
        ),
    >,
    /// Exact target and generation confirmed by a successful texture upload for each track.
    track_bindings: BTreeMap<u16, TrackBinding>,
    /// Last decoded frame dimensions in remote pixels per `track_id`.
    track_sizes: BTreeMap<u16, (u32, u32)>,
    /// Latest rendered `(display_id, image_rect)` per `track_id`, used for exact multi-screen pointer hit-testing.
    track_rects: BTreeMap<u16, (u32, egui::Rect)>,
    /// Current Multi-Screen Wall vs single-display selection for this session.
    layout_mode: MonitorLayoutMode,
    /// Pending selection switch: switching banner, input pause and timeout restore state.
    display_switch: display_switch::DisplaySwitchState,
    /// Scale mode applied when only a single tile is shown.
    scale_mode: ScaleMode,
    /// Keyboard and pointer inside remote screen tiles are forwarded to the remote host(s).
    captured: bool,
    /// Last local pointer position and pressed buttons, used by `input::translate`.
    pointer: PointerTracker,
    /// Inputs currently held down on the remote host, released on uncapture or disconnect.
    held_inputs: HeldInputTracker,
    /// Low-latency WASAPI / virtual audio renderer + adaptive `AvSyncClock` (`< 15ms` A/V lock).
    audio_player: Arc<AudioPlayer>,
    /// Native Win32 D3D11 Flip-Model windows for subscribed remote displays.
    satellites: SatelliteWindowManager,
    /// Input and window-lifecycle events sent back by the native satellite windows.
    satellites_rx: std_mpsc::Receiver<SequencedSatelliteEvent>,
    /// Whether native satellite windows are currently open for this session.
    satellites_open: bool,
    /// True after the operator explicitly closed satellite windows (disables auto-reopen until
    /// manually reopened).
    satellites_user_closed: bool,
    /// Per-display pointer tracker used by cross-platform egui viewport satellite windows.
    satellite_pointers: BTreeMap<u32, PointerTracker>,
    /// Last observed focus state per display for edge-triggered focus events on viewport windows.
    satellite_focus_seen: BTreeMap<u32, bool>,
    /// Config-level subscribed `(track_id, display_id)` pairs last applied to satellite windows.
    /// Decoder generations live in `satellite_track_bindings` so a temporary decoder reset keeps
    /// the display's window instead of dropping the subscription.
    satellite_track_displays: Vec<(u16, u32)>,
    /// Live `(track_id, display_id, decoder_generation)` bindings last applied to satellite
    /// windows; generation 0 marks a configured track whose decoder is not live yet so decoder
    /// recovery triggers a resync that rebinds sinks and requests a keyframe.
    satellite_track_bindings: Vec<(u16, u32, u64)>,
    /// Displays whose satellite window the user closed manually. Resync skips them until the
    /// user reopens satellites or the display is resubscribed.
    satellite_closed_displays: BTreeSet<u32>,
    /// Remote display and assigned local monitor rendered directly inside the ROOT window during
    /// 3-window-in-one projection (non-Windows platforms).
    root_projected_display: Option<(u32, LocalMonitorRect)>,
    /// Per-display auto-hide connection bar state machines for viewport-backed satellite windows.
    satellite_pin_bars: BTreeMap<u32, EdgeHoverGate>,
    /// Last painted connection bar rectangles in viewport screen coordinates.
    satellite_pin_bar_rects: BTreeMap<u32, egui::Rect>,
    /// Latest painted `(display_id, image_rect, pixels_per_point)` per track across viewport
    /// satellite windows so texture filtering selects sharp 1:1 / 2:1 sampling.
    satellite_image_rects: BTreeMap<u16, (u32, egui::Rect, f32)>,
    /// Per-display input watermark for the current track generation.
    satellite_input_watermarks: BTreeMap<u32, SatelliteInputWatermark>,
    /// Per-display pointer-down state for cross-platform viewport satellite windows so drags
    /// keep forwarding moves and releases even after leaving `image_rect` or crossing the bar.
    satellite_pointer_down: BTreeSet<u32>,
    /// Last known global inner-rect origin of the main window for cross-viewport drag mapping.
    main_viewport_inner_origin: Option<egui::Pos2>,
    /// Last known global inner-rect origins of viewport-backed satellite windows keyed by display.
    satellite_viewport_origins: BTreeMap<u32, egui::Pos2>,
    /// Global screen-space image rectangles across the main window and satellite windows.
    global_surface_rects: BTreeMap<u32, GlobalSurfaceRect>,
    /// Focused-satellite `(display_id, window_generation)` that last satisfied the input
    /// readiness gate. Any change (rebind, decoder reset, gate closing) proactively releases
    /// held inputs so a pressed key or button cannot stick on the host.
    satellite_input_gate: Option<(u32, u64)>,
    /// Backoff state for failed satellite window syncs so a persistent failure is neither
    /// retried nor reported on every UI frame.
    satellite_sync_backoff: SatelliteSyncBackoff,
    /// Tracks whose RGBA frame slot currently holds a satellite window sink. The next sink
    /// reconciliation includes tracks that disappeared from the subscription so their stale
    /// sink is explicitly cleared.
    satellite_sink_tracks: BTreeSet<u16>,
    /// Last cursor dedup key forwarded to satellite windows, if any.
    last_cursor_key_sent: Option<SatelliteCursorDedupKey>,
    /// Display `surface_id` most recently targeted by the pointer.
    surface_id: u64,
    /// Last ordered preferred display IDs seen in the host topology, used to detect hotplug.
    last_topology_display_ids: Vec<u32>,
    /// Mirrors only a fully confirmed host privacy state for toolbar selection.
    privacy_mode_active: bool,
    /// Request, acknowledgement, timeout and disconnect state for host privacy mode.
    privacy: PrivacyModeState,
    /// Whether remote audio playback is enabled for this session.
    audio_enabled: bool,
    /// Clipboard policy enforced on incoming remote clipboard payloads.
    clipboard_policy: ClipboardPolicy,
    /// Grants exactly one incoming remote clipboard payload for explicit-pull mode.
    allow_next_clipboard_pull: bool,
    /// Character count of the last plain-text clipboard received from the host, for tooltips.
    last_clipboard_chars: Option<usize>,
    /// Per-session manual pull, copy confirmation, and unapplied remote text tracker.
    clipboard_tracker: SessionClipboardTracker,
    /// Last time each track's decoder was locally reset after an error (rate-limits retries).
    track_error_reset_at: BTreeMap<u16, Instant>,
    /// 本次会话建立后是否尚待执行「连接后自动开启多屏投送」启动策略。
    pending_auto_launch_projection: bool,
}

impl Viewer {
    /// Clears cached satellite subscription, binding, manual-close and input-watermark state
    /// after every satellite window has been closed or no subscribed window remains.
    fn clear_satellite_state(&mut self) {
        self.satellites_open = false;
        self.satellite_track_displays.clear();
        self.satellite_track_bindings.clear();
        self.satellite_closed_displays.clear();
        self.satellite_input_watermarks.clear();
        self.satellite_input_gate = None;
        self.satellite_pointer_down.clear();
        self.satellite_sync_backoff = SatelliteSyncBackoff::default();
        self.satellite_sink_tracks.clear();
        self.satellite_pointers.clear();
        self.satellite_focus_seen.clear();
        self.root_projected_display = None;
        #[cfg(not(windows))]
        self.satellites.set_excluded_monitor_device_id(None);
        self.satellite_pin_bars.clear();
        self.satellite_pin_bar_rects.clear();
        self.satellite_image_rects.clear();
        self.satellite_viewport_origins.clear();
        self.global_surface_rects.retain(|_, s| s.is_main_window);
    }

    /// Advances decoded-frame upload, compatible-takeover replay and track bindings for one
    /// UI frame, returning decoder errors for the caller to handle.
    fn update_track_frames(
        &mut self,
        idx: usize,
        ctx: &egui::Context,
        main_paint_tracks: &[u16],
        ppp: f32,
        #[cfg(target_os = "macos")] mac_gl_fallback_triggered: bool,
    ) -> Vec<(u16, String)> {
        let live_track_ids = self.remote.tracks.track_ids();
        let preferred_track_id = track_for_surface(
            live_track_ids.iter().filter_map(|track_id| {
                self.remote
                    .session
                    .track_config(*track_id)
                    .map(|cfg| (*track_id, cfg.target_id))
            }),
            self.surface_id,
        );
        if let Some(track_id) = preferred_track_id {
            self.audio_player.clock().set_primary_track(track_id);
        }
        self.audio_player
            .clock()
            .retain_video_tracks_with_preference(&live_track_ids, preferred_track_id);
        self.track_textures
            .retain(|track_id, _| live_track_ids.contains(track_id));
        #[cfg(target_os = "macos")]
        self.track_gpu_frames
            .retain(|track_id, _| live_track_ids.contains(track_id));
        self.track_bindings
            .retain(|track_id, _| live_track_ids.contains(track_id));
        self.track_sizes
            .retain(|track_id, _| live_track_ids.contains(track_id));
        self.track_rects
            .retain(|track_id, _| live_track_ids.contains(track_id));
        self.satellite_image_rects
            .retain(|track_id, _| live_track_ids.contains(track_id));
        self.track_error_reset_at
            .retain(|track_id, _| live_track_ids.contains(track_id));

        // Upload newly decoded frames for ALL active tracks simultaneously (mipmap_mode = None)!
        let mut track_errors: Vec<(u16, String)> = Vec::new();
        for (track_id, meta, slot) in self.remote.tracks.track_snapshots() {
            // A slot that only received media before a reliable configuration event is
            // prebound: keep its single pending frame untouched and wait for the real target
            // identity and a formally bound generation before uploading or attaching a sink,
            // so generation 0 can never reach satellite input gating and no frame is consumed
            // under a guessed target id.
            let configured_target_id = self
                .remote
                .session
                .track_config(track_id)
                .map(|config| config.target_id as u32);
            match track_slot_readiness(&self.remote.tracks, configured_target_id, track_id, &meta) {
                TrackSlotReadiness::Prebound => {
                    self.remote
                        .tracks
                        .observe_decoded(track_id, slot.decoded(), meta.generation);
                    continue;
                }
                TrackSlotReadiness::Stale => {
                    update_satellite_slot_sink(
                        &slot,
                        track_id,
                        None,
                        &mut self.satellite_sink_tracks,
                    );
                    continue;
                }
                TrackSlotReadiness::Ready => {}
            }
            let did = configured_target_id.expect("ready slot has a configured target");
            let binding = TrackBinding {
                track_id,
                target_id: did,
                generation: meta.generation,
            };
            if self.track_bindings.get(&track_id) != Some(&binding) {
                self.track_bindings.remove(&track_id);
                self.track_textures.remove(&track_id);
                #[cfg(target_os = "macos")]
                if let Some((old_gpu, _)) = self.track_gpu_frames.remove(&track_id) {
                    slot.recycle_gpu_frame(old_gpu);
                }
                self.track_sizes.remove(&track_id);
                self.track_rects.remove(&track_id);
            }
            #[cfg(target_os = "macos")]
            slot.set_gpu_surface_enabled(
                crate::macos_gl_surface::macos_zerocopy_enabled() && !mac_gl_fallback_triggered,
            );
            if !self
                .remote
                .tracks
                .observe_decoded(track_id, slot.decoded(), meta.generation)
            {
                continue;
            }
            let (window_binding, requested_generation, telemetry) = if self.satellites_open {
                (
                    self.satellites.window_track_binding(did),
                    self.satellites.window_generation(did),
                    self.satellites.telemetry(did),
                )
            } else {
                (None, None, None)
            };
            let upload = satellite_upload_binding(
                self.satellites_open,
                window_binding,
                track_id,
                meta.generation,
                requested_generation,
                telemetry,
                did,
            );
            let satellite_presented = upload.present_receipt;
            apply_track_output_state(
                &self.remote.tracks,
                &mut self.remote.recovery,
                track_id,
                meta.generation,
                satellite_presented.is_some() || main_paint_tracks.contains(&track_id),
                satellite_presented,
                Instant::now(),
            );
            // Consume the takeover marker under the tracks lock and take the preserved pending
            // frame before the sink is attached. The marker is registered by `allow_track`
            // itself, so a compatible takeover is replayed even when the UI never sampled
            // `Prebound`; taking before attaching ensures that a frame published after this
            // function attaches the sink is delivered by the sink and not replayed by it as
            // well. The satellite sync that runs earlier in the same UI tick can already have
            // attached the sink, so a frame published between that sync and this take can
            // still reach the satellite window twice (once through the sink, once through the
            // explicit replay); it carries the current track generation, so no stale frame or
            // wrong-generation receipt is involved.
            let takeover_replay = self
                .remote
                .tracks
                .take_takeover_replay(track_id, meta.generation);
            if !track_output_generation_current(&self.remote.tracks, track_id, meta.generation) {
                update_satellite_slot_sink(&slot, track_id, None, &mut self.satellite_sink_tracks);
                continue;
            }
            let mut preserved_takeover_frame = if takeover_replay { slot.take() } else { None };
            let tracking_sink = self.satellite_sink_tracks.contains(&track_id);
            if self.satellites_open || tracking_sink {
                let sink = if upload.attach_sink {
                    self.satellites
                        .make_frame_sink_for(did, track_id, meta.generation)
                } else {
                    None
                };
                update_satellite_slot_sink(&slot, track_id, sink, &mut self.satellite_sink_tracks);
            }
            let mut latest_upload: Option<crate::decode::ReadyFrame> = None;
            loop {
                let (ready, replay_takeover) = if let Some(frame) = preserved_takeover_frame.take()
                {
                    (frame, true)
                } else if let Some(frame) = slot.take() {
                    (frame, false)
                } else {
                    break;
                };
                // Confirm the slot still belongs to the sampled generation before any receipt,
                // metric, watermark or binding commit.
                if !track_output_generation_current(&self.remote.tracks, track_id, meta.generation)
                {
                    #[cfg(target_os = "macos")]
                    if let Some(gpu) = ready.gpu_frame {
                        slot.recycle_gpu_frame(gpu);
                    }
                    slot.recycle_image(ready.image);
                    latest_upload = None;
                    break;
                }
                let pts_us = ready.capture_pts_us;
                if replay_takeover {
                    // The prebound slot's pending frame was never pushed to a sink; replay it
                    // once to the now-confirmed satellite window instead of dropping the only
                    // frame before binding.
                    let _ = replay_prebound_takeover_frame(
                        &self.satellites,
                        upload.attach_sink,
                        did,
                        track_id,
                        meta.generation,
                        window_binding,
                        requested_generation,
                        &ready,
                    );
                }
                let size = (ready.width, ready.height);
                if pts_us > 0 {
                    self.audio_player
                        .clock()
                        .record_track_video_pts(track_id, pts_us);
                }
                self.track_sizes.insert(track_id, size);
                self.track_bindings.insert(track_id, binding);
                let watermark =
                    self.satellite_input_watermarks
                        .entry(did)
                        .or_insert(SatelliteInputWatermark {
                            track_id,
                            track_generation: binding.generation,
                            first_frame_pts_us: pts_us,
                        });
                if watermark.track_id != track_id
                    || watermark.track_generation != binding.generation
                {
                    *watermark = SatelliteInputWatermark {
                        track_id,
                        track_generation: binding.generation,
                        first_frame_pts_us: pts_us,
                    };
                } else if watermark.first_frame_pts_us == 0 && pts_us > 0 {
                    // The first frame established this track generation; a later nonzero PTS
                    // only fills in the watermark when the first frame reported none.
                    watermark.first_frame_pts_us = pts_us;
                }
                // Keep only the newest frame for OpenGL texture upload in this UI tick; superseded
                // frames are recycled immediately without queueing redundant `glTexSubImage2D`.
                if let Some(superseded) = latest_upload.replace(ready) {
                    #[cfg(target_os = "macos")]
                    if let Some(gpu) = superseded.gpu_frame {
                        slot.recycle_gpu_frame(gpu);
                    }
                    slot.recycle_image(superseded.image);
                }
            }
            if let Some(ready) = latest_upload {
                let size = (ready.width, ready.height);
                let (target_rect, target_ppp) = match self.satellite_image_rects.get(&track_id) {
                    Some(&(_, r, sat_ppp)) => (Some(r), sat_ppp),
                    None => (self.track_rects.get(&track_id).map(|(_, r)| *r), ppp),
                };
                let tex_options =
                    select_texture_options(size, target_rect, target_ppp, self.scale_mode);
                let skip_main_gl_upload = cfg!(windows)
                    && self.satellites_open
                    && self.satellite_sink_tracks.contains(&track_id)
                    && !main_paint_tracks.contains(&track_id);
                #[cfg(target_os = "macos")]
                let used_gpu_frame = if let Some(gpu_frame) = ready.gpu_frame {
                    if let Some((old_gpu, _)) = self
                        .track_gpu_frames
                        .insert(track_id, (gpu_frame, tex_options))
                    {
                        slot.recycle_gpu_frame(old_gpu);
                    }
                    self.track_textures.remove(&track_id);
                    true
                } else {
                    if let Some((old_gpu, _)) = self.track_gpu_frames.remove(&track_id) {
                        slot.recycle_gpu_frame(old_gpu);
                    }
                    false
                };
                #[cfg(not(target_os = "macos"))]
                let used_gpu_frame = false;
                if !skip_main_gl_upload && !used_gpu_frame {
                    let new_res = [ready.width as usize, ready.height as usize];
                    let img_data = egui::ImageData::Color(Arc::clone(&ready.image));
                    match self.track_textures.get_mut(&track_id) {
                        Some(tex) if tex.resolution() == new_res => {
                            tex.set_partial([0, 0], img_data, tex_options);
                        }
                        Some(tex) => {
                            tex.set(img_data, tex_options);
                        }
                        None => {
                            let tex = ctx.load_texture(
                                format!("remote-s{idx}-track-{track_id}"),
                                img_data,
                                tex_options,
                            );
                            self.track_textures.insert(track_id, tex);
                        }
                    }
                }
                slot.recycle_image(ready.image);
                let _ = self.remote.tracks.note_uploaded(track_id, meta.generation);
            }
            if let Some(error) = slot.error() {
                track_errors.push((track_id, error));
            }
        }
        track_errors
    }
}

/// Discards receive-side audio accumulated while muted before unmuting.
///
/// Muting flushes the playback queue while keeping `latest_packet_pts_us` as the generation
/// boundary. On unmute the viewer's 256-packet receive queue is drained through
/// [`AudioPlayer::discard_packet`] while the player stays muted, so queued old packets are
/// never played in arrival order and only packets whose PTS is still ahead of the watermark
/// are accepted afterwards. For generation-aware senders, client-core rejects older non-zero
/// generations before this callback and the player atomically flushes when a newer generation
/// arrives, including packets already queued in the network or in flight. This drain still covers
/// same-generation backlog. Legacy generation-zero senders retain the old limitation: queued or
/// in-flight data outside this viewer queue is handled only by the PTS watermark, not generation
/// isolation.
fn resume_audio_after_backlog_discard(
    audio_player: &AudioPlayer,
    backlog: Vec<prismadesk_proto::AudioPacket>,
) {
    audio_player.set_muted(true);
    for packet in backlog {
        audio_player.discard_packet(&packet);
    }
    audio_player.set_muted(false);
}

/// Enables or disables one viewer's audio, draining receive-side backlog on unmute.
fn set_viewer_audio_enabled(viewer: &mut Viewer, enabled: bool) {
    if enabled && !viewer.audio_enabled {
        let backlog = viewer.remote.drain_audio_packets();
        resume_audio_after_backlog_discard(&viewer.audio_player, backlog);
    } else if !enabled {
        viewer.audio_player.set_muted(true);
    }
    viewer.audio_enabled = enabled;
}

/// Sends one privacy request without treating local intent as host confirmation.
fn request_privacy_mode(viewer: &mut Viewer) {
    let next = viewer.privacy.next_desired();
    let request = viewer.privacy.begin_request(next, Instant::now());
    viewer.privacy_mode_active = false;
    match viewer.remote.session.send_virtual_display_tracked(
        VirtualDisplayCommand::SetPrivacyMode {
            blank_physical_monitors: next,
            block_physical_input: next,
            mute_local_speakers: false,
        },
    ) {
        Ok(sent_at) => request.sent_at = Some(sent_at),
        Err(err) => {
            request.send_failed = true;
            warn!(%err, "failed to queue host privacy mode request");
        }
    }
}

/// Identifies the target host of one connection attempt (device id plus resolved endpoint).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct PeerTarget {
    /// Cluster device id or direct-LAN host device id.
    device_id: String,
    /// Signaling endpoint for cluster routes, or direct socket address for LAN routes.
    endpoint: String,
}

impl PeerTarget {
    /// Derives the target key from a request route.
    fn from_route(route: &Route) -> Self {
        match route {
            Route::Lan {
                addr,
                host_device_id,
                ..
            } => Self {
                device_id: host_device_id.clone(),
                endpoint: addr.to_string(),
            },
            Route::Cluster { cluster, device_id } => Self {
                device_id: device_id.clone(),
                endpoint: cluster.signaling_endpoint.clone(),
            },
        }
    }
}

/// Unique key for one logical connection attempt: target device plus monotonic attempt token.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct RecoveryKey {
    target: PeerTarget,
    attempt_id: u64,
}

impl RecoveryKey {
    fn new(route: &Route, attempt_id: u64) -> Self {
        Self {
            target: PeerTarget::from_route(route),
            attempt_id,
        }
    }
}

/// Identifies the configured manual peer whose first-use TOFU pin is awaiting capture after the
/// exact connection attempt that started it succeeds.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ManualPinTarget {
    /// Target host device id from the manual peer entry.
    device_id: String,
    /// Signaling override stored on the peer (empty = locally configured server).
    signaling: String,
    /// Resolved signaling endpoint that the attempt actually dialed.
    signaling_endpoint: String,
}

/// Returns true when a manual pin target matches the exact cluster route of an attempt.
fn manual_pin_target_matches_route(target: &ManualPinTarget, route: &Route) -> bool {
    match route {
        Route::Cluster { cluster, device_id } => {
            !target.device_id.is_empty()
                && !target.signaling_endpoint.is_empty()
                && device_id == &target.device_id
                && cluster.signaling_endpoint == target.signaling_endpoint
        }
        Route::Lan { .. } => false,
    }
}

/// Returns true only when the succeeded session belongs to the manual pin target's device and
/// the request's cluster route matches the target device id and signaling endpoint.
fn manual_pin_session_matches(
    target: &ManualPinTarget,
    request_route: &Route,
    session_target_device_id: &str,
) -> bool {
    !session_target_device_id.is_empty()
        && session_target_device_id == target.device_id
        && manual_pin_target_matches_route(target, request_route)
}

/// Attempt-token bindings for manual-peer first-use TOFU pins.
///
/// Each target is bound to one queued attempt token and removed on failure or completion, so a
/// later successful attempt for another host can never consume it.
#[derive(Debug, Default)]
struct PendingPinAttempts {
    targets: BTreeMap<u64, ManualPinTarget>,
}

impl PendingPinAttempts {
    fn register(&mut self, attempt_id: u64, target: ManualPinTarget) {
        self.targets.insert(attempt_id, target);
    }

    fn clear(&mut self, attempt_id: u64) {
        self.targets.remove(&attempt_id);
    }

    fn complete(
        &mut self,
        attempt_id: u64,
        echoed: Option<&ManualPinTarget>,
    ) -> Option<ManualPinTarget> {
        let target = self.targets.remove(&attempt_id)?;
        (echoed == Some(&target)).then_some(target)
    }
}

/// Consumes the one-shot pin target for a completed attempt only when the attempt token, key
/// target (device id + endpoint), echoed target, request route, and session target device id
/// all match.
fn resolve_completed_pin_target(
    pending: &mut PendingPinAttempts,
    key: &RecoveryKey,
    echoed: Option<&ManualPinTarget>,
    request_route: &Route,
    session_target_device_id: &str,
) -> Option<ManualPinTarget> {
    let target = pending.complete(key.attempt_id, echoed)?;
    (key.target.device_id == target.device_id
        && key.target.endpoint == target.signaling_endpoint
        && manual_pin_session_matches(&target, request_route, session_target_device_id))
    .then_some(target)
}

/// Rebuilds a first-use pin target for a retry from the saved manual peer records.
///
/// A retry never revives a failed attempt's authorization: it re-checks the same device
/// record (device id, the peer signaling override resolved to the same endpoint and the
/// cluster route) and returns a target only while the matching peer still has no pin. Routes
/// for devices without a manual peer, with a different resolved endpoint, or whose peer is
/// already pinned yield `None`, so retries never write another device's pin or overwrite an
/// existing one.
fn manual_pin_target_for_retry_from_peers(
    manual_peers: &[ManualPeer],
    mut resolve_endpoint: impl FnMut(Option<&str>) -> Option<String>,
    request: &ConnectRequest,
) -> Option<ManualPinTarget> {
    let Route::Cluster { cluster, device_id } = &request.route else {
        return None;
    };
    let peer = manual_peers.iter().find(|peer| {
        if peer.device_id.as_str() != device_id.as_str() || peer.has_pinned_host_pubkey() {
            return false;
        }
        let signaling = (!peer.signaling.trim().is_empty()).then(|| peer.signaling.as_str());
        resolve_endpoint(signaling).is_some_and(|endpoint| endpoint == cluster.signaling_endpoint)
    })?;
    let target = ManualPinTarget {
        device_id: peer.device_id.clone(),
        signaling: peer.signaling.clone(),
        signaling_endpoint: cluster.signaling_endpoint.clone(),
    };
    manual_pin_target_matches_route(&target, &request.route).then_some(target)
}

/// Stores the first-use pin on one matching manual peer and returns its display label.
///
/// Returns `None` without modifying the record when a pin already exists, so a retry can never
/// overwrite another connection's pin.
fn commit_first_use_pin(peer: &mut ManualPeer, host_pubkey: [u8; 32]) -> Option<String> {
    if peer.has_pinned_host_pubkey() {
        return None;
    }
    peer.set_pinned_host_pubkey(host_pubkey);
    Some(if peer.name.trim().is_empty() {
        peer.device_id.clone()
    } else {
        peer.name.clone()
    })
}

/// One connection attempt dispatched to the background worker.
struct QueuedConnect {
    /// Logical attempt key (target + monotonic attempt id), echoed back in worker events.
    key: RecoveryKey,
    /// Request parameters for this attempt.
    request: ConnectRequest,
    /// First-use TOFU target bound to this attempt token, if any.
    pin_target: Option<ManualPinTarget>,
    /// Previous recovery state for a retry of this attempt (None for a fresh attempt).
    carried_recovery: Option<RecoveryState>,
}

/// Label of the worker attempt currently in flight.
struct ConnectingAttempt {
    label: String,
}

/// Recovery state retained for one failed connection attempt that has no live viewer.
struct ConnectionRecovery {
    request: ConnectRequest,
    recovery: RecoveryState,
    /// True while the worker is currently executing a retry for this entry.
    in_flight: bool,
}

/// Operator action requested from one row of the recovery panel.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RecoveryPanelAction {
    /// Retries a retained recovery entry using its preserved attempt key and retry budget.
    RetryEntry(RecoveryKey),
    /// Cancels a scheduled automatic retry on a retained recovery entry.
    CancelEntry(RecoveryKey),
    /// Dismisses a retained recovery entry and clears any pending first-use pin for its attempt.
    DismissEntry(RecoveryKey),
    /// Moves a disconnected live session into the worker for a manual retry.
    RetrySession(usize),
    /// Cancels a disconnected live session's scheduled automatic retry in place.
    CancelSession(usize),
    /// Disconnects and removes a disconnected live session.
    CloseSession(usize),
}

/// Result sent by the background connection task to the UI thread.
enum WorkerEvent {
    /// A connection attempt succeeded.
    Connected {
        /// Established remote session.
        remote: ViewerSession,
        /// Pre-spawned audio renderer fed directly from the media receive callback.
        audio_player: Arc<AudioPlayer>,
        /// Display label from the originating `ConnectRequest`.
        label: String,
        /// Human-readable route description captured before connecting.
        route: String,
        /// Attempt key echoed from the queued worker request.
        key: RecoveryKey,
        /// First-use TOFU target echoed from the queued attempt, if any.
        pin_target: Option<ManualPinTarget>,
    },
    /// A connection attempt failed; retain its route for manual or bounded automatic recovery.
    Failed {
        error: String,
        request: ConnectRequest,
        /// Attempt key echoed from the queued worker request.
        key: RecoveryKey,
    },
}

/// Modal dialog guiding RDP-to-physical-console handoff authorization or reporting remote RDP
/// capture rejections.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RdpBlockDialogKind {
    /// Hosting is active inside a local Windows RDP session, and the one-shot on-demand console
    /// handoff helper (`PrismaDeskConsoleHandoff`) has not been authorized yet.
    LocalHostNeedsHandoffAuth,
    /// The operator attempted a loopback connection back to this very machine while controlling it
    /// through an active Windows RDP window (which would kick their own RDP viewer offline).
    SelfLoopbackInRdp,
    /// The remote host rejected the connection at entry because it is inside a Windows RDP session
    /// without console handoff authorized.
    RemoteHostInRdp {
        target_label: String,
        detail: String,
    },
}

/// Returns whether a failure message indicates an RDP session capture block.
fn is_rdp_session_error(detail: &str) -> bool {
    detail.contains("远程桌面 (RDP)") || detail.contains("SM_REMOTESESSION")
}

/// Returns whether this machine already has passwordless RDP-to-physical-console handoff
/// capability ready (either via the zero-daemon on-demand helper or `PrismaDeskService`).
fn has_rdp_auto_handoff_capability(rdp_handoff_ready: bool, windows_service_running: bool) -> bool {
    rdp_handoff_ready || windows_service_running
}

/// Returns whether local in-process hosting still needs one-time authorization (or a `v1 -> v2`
/// refresh) for the zero-daemon console handoff & UIPI Task Manager input helper.
fn should_prompt_rdp_handoff_auth(
    hosting_enabled: bool,
    rdp_handoff_ready: bool,
    rdp_handoff_legacy: bool,
    windows_service_running: bool,
    local_rdp_active: bool,
) -> bool {
    hosting_enabled
        && !has_rdp_auto_handoff_capability(rdp_handoff_ready, windows_service_running)
        && (local_rdp_active || rdp_handoff_legacy)
}

/// Returns whether `route` points back to this machine itself (loopback IP or own `device_id`).
fn route_targets_local_machine(route: &Route, local_device_id: &str) -> bool {
    let own_id = local_device_id.trim();
    match route {
        Route::Lan {
            addr,
            host_device_id,
            ..
        } => addr.ip().is_loopback() || (!own_id.is_empty() && host_device_id.trim() == own_id),
        Route::Cluster { device_id, .. } => !own_id.is_empty() && device_id.trim() == own_id,
    }
}

/// Checks whether this process is running inside a Windows RDP session without software override.
fn is_local_rdp_session_without_software_override() -> bool {
    #[cfg(windows)]
    {
        let mode = std::env::var("PRISMADESK_HOST_BACKEND")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        mode != "software" && prismadesk_host::capture_dxgi_wgc::is_remote_desktop_session()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Adapts one connected viewer's live clipboard policy and underlying client session to the
/// pure per-target clipboard dispatcher.
struct SessionClipboardTarget<'a> {
    /// Index in `DesktopApp::sessions` used to route paste-key events to the same session.
    session_idx: usize,
    /// Policy chosen in the live remote toolbar for this session.
    policy: ClipboardPolicy,
    /// Whether this session's display switch is currently pausing remote input.
    display_switch_paused: bool,
    /// Underlying session whose checked `send_clipboard` enforces policy and size limits.
    session: &'a Arc<prismadesk_client_core::ClientSession>,
}

impl ClipboardTarget for SessionClipboardTarget<'_> {
    fn clipboard_policy(&self) -> ClipboardPolicy {
        self.policy
    }

    fn is_display_switch_paused(&self) -> bool {
        self.display_switch_paused
    }

    fn send_clipboard(
        &self,
        payload: ClipboardPayload,
    ) -> Result<(), prismadesk_client_core::ClientError> {
        if self.session.stats().state != SessionConnectionState::Connected {
            return Err(prismadesk_client_core::ClientError::Disconnected);
        }
        // Keep the session's firewall policy in sync with the toolbar selection before the
        // checked send so a policy changed in this frame cannot leave a stale permit window.
        self.session.set_clipboard_policy(self.policy);
        self.session.send_clipboard(payload)
    }
}

/// Root `eframe::App` state for the desktop operator cockpit.
pub struct DesktopApp {
    /// Active configuration, replaced from `draft` when the settings page is saved.
    cfg: AppConfig,
    /// Path of `client.json` used by `save_config`.
    cfg_path: PathBuf,
    /// Editable copy shown on the settings page.
    draft: AppConfig,
    /// Local-only projection controls, also accessible from the immersive toolbar.
    projection_editor: Option<projection::Editor>,
    /// Local device identity (X25519 key pair) shared with the background connect task.
    identity: DeviceIdentity,
    /// Multi-threaded tokio runtime hosting the background connection worker.
    runtime: tokio::runtime::Runtime,
    /// egui context cloned into the worker for asynchronous repaint requests.
    ctx: egui::Context,
    /// Shared snapshot of the host agent written by the agent and read by the UI.
    host_status: Arc<Mutex<HostStatus>>,
    /// Running host agent, when not delegated to the Windows system service.
    agent: Option<HostAgent>,
    /// Running LAN discovery announcer/listener.
    discovery: Option<Discovery>,
    /// Recently seen LAN peers, refreshed at most every 500 ms in `poll`.
    peers: Vec<DiscoveredPeer>,
    /// Timestamp of the last peer list refresh.
    last_refresh: Option<Instant>,
    /// Multi-session cockpit: supports 1 or multiple simultaneous remote host sessions.
    sessions: Vec<Viewer>,
    /// Index into `sessions` of the session shown on the remote page.
    active_session_idx: usize,
    /// Monotonic allocator for stable per-session identifiers.
    next_session_id: u64,
    /// Connected session order, active tab and focus claims used for input/chord routing.
    input_targets: InputTargetState,
    /// Sessions that actually received at least one routed input batch and may hold remote
    /// keys or buttons. Saved before any close/replacement so releases reach every receiver.
    input_dispatch_targets: BTreeSet<SessionId>,
    /// Simultaneous Broadcast Mode (`Ctrl+Alt+Shift+B`): dispatches keyboard, chords, IME, and
    /// clipboard paste across ALL connected sessions in parallel.
    broadcast_input: bool,
    /// Label and key of the in-flight connection attempt, shown while the worker connects.
    connecting: Option<ConnectingAttempt>,
    /// Independent recovery states keyed by target device and logical connection attempt.
    connection_recoveries: BTreeMap<RecoveryKey, ConnectionRecovery>,
    /// First-use TOFU targets bound to specific queued attempt tokens.
    pending_pin_attempts: PendingPinAttempts,
    /// Monotonic allocator for per-attempt recovery tokens.
    next_attempt_id: u64,
    /// Most recent status or error banner.
    notice: Option<Notice>,
    /// Currently selected top-level page.
    page: Page,
    /// Channel carrying `(QueuedConnect, config snapshot)` to the background worker.
    cmd_tx: mpsc::UnboundedSender<(QueuedConnect, AppConfig)>,
    /// Channel receiving completed connection attempts from the background worker.
    evt_rx: std_mpsc::Receiver<WorkerEvent>,
    /// Last text copied/pasted locally (fallback when OS clipboard read is unavailable).
    last_local_clipboard: String,
    /// 连接中心筛选分类（全部 / 附近在线 / 已保存）。
    device_filter_tab: DeviceFilterTab,
    /// 连接中心展示模式（卡片网格 / 紧凑列表）。
    device_view_mode: DeviceViewMode,
    /// 连接中心实时搜索关键词。
    device_search_query: String,
    /// 本机访问页中是否明文显示本机访问密码。
    show_host_password: bool,
    /// 添加/编辑设备模态弹窗状态。
    peer_editor_dialog: Option<PeerEditorDialog>,
    /// 按需访问密码模态弹窗状态。
    password_prompt_dialog: Option<PasswordPromptDialog>,
    /// 快速连接模态弹窗状态。
    quick_connect_dialog: Option<QuickConnectDialog>,
    /// 绑定到 `attempt_id` 的待提交设备凭据（仅在认证成功后落盘）。
    pending_credential_commits: BTreeMap<u64, CredentialCommitOnSuccess>,
    /// 绑定到 `attempt_id` 的设备存储键（用于认证失败重弹密码框）。
    pending_attempt_storage_keys: BTreeMap<u64, String>,
    /// 窗口内纯净会话视图的顶部连接栏门控（默认固定显示，可取消固定自动隐藏）。
    windowed_pin_bar: EdgeHoverGate,
    /// 当前展开的顶部连接栏下拉浮层。
    session_popover: Option<SessionPopover>,
    /// 当前帧顶部连接栏的屏幕命中矩形（用于指针穿透隔离）。
    active_bar_rect: Option<egui::Rect>,
    /// 当前帧展开浮层的屏幕命中矩形（用于指针穿透隔离与点击外部收起）。
    active_popover_rect: Option<egui::Rect>,
    /// 是否在远程画面左上角叠印完整实时逐轨 OSD 指标（默认关闭以保持纯净桌面）。
    show_canvas_osd: bool,
    /// True while the main eframe window is in native borderless fullscreen.
    fullscreen: bool,
    /// Auto-hide state machine for the immersive top-center pin bar.
    pin_bar: EdgeHoverGate,
    /// Last painted pin-bar rectangle in screen coordinates; pointer events inside it are left
    /// for egui widgets instead of being translated to the remote host.
    pin_bar_rect: Option<egui::Rect>,
    /// Latest pointer position observed in raw input, updated even when events are consumed by
    /// remote capture, used to drive the top-edge reveal gate.
    raw_pointer_pos: Option<egui::Pos2>,
    /// Low-level `WH_KEYBOARD_LL` system chord grabber (`Alt+Tab`, `Win+*`, operator chords).
    chord_grabber: Option<SystemChordGrabber>,
    /// Native Windows clipboard manager used for image/HTML clipboard formats and change polling.
    #[cfg(windows)]
    os_clipboard: prismadesk_host::clipboard_win::WinClipboardManager,
    /// True on Windows when `PrismaDeskService` (Session-0 unattended console host) is active.
    windows_service_running: bool,
    /// True when the zero-daemon on-demand `PrismaDeskConsoleHandoff` (`v2`) helper is authorized.
    rdp_handoff_ready: bool,
    /// True when an older `v1` (`tscon`-only) helper is installed and needs a refresh for Task
    /// Manager / UIPI input control.
    rdp_handoff_legacy: bool,
    /// Latest Windows service running state populated asynchronously off the UI thread.
    #[cfg(windows)]
    windows_service_running_atomic: Arc<AtomicBool>,
    /// Latest on-demand console handoff readiness populated asynchronously off the UI thread.
    #[cfg(windows)]
    rdp_handoff_ready_atomic: Arc<AtomicBool>,
    /// Latest legacy-helper presence populated asynchronously off the UI thread.
    #[cfg(windows)]
    rdp_handoff_legacy_atomic: Arc<AtomicBool>,
    /// Prevents overlapping background SCM status queries.
    #[cfg(windows)]
    service_poll_in_flight: Arc<AtomicBool>,
    /// Timestamp of the last background SCM status poll dispatch.
    #[cfg(windows)]
    last_service_poll: Option<Instant>,
    /// Cached local monitor enumeration refreshed periodically instead of every UI frame.
    cached_local_monitors: Vec<LocalMonitorRect>,
    /// Timestamp of the last local monitor enumeration refresh.
    last_local_monitors_poll: Option<Instant>,
    /// Active centered modal dialog blocking RDP capture/connection attempts.
    rdp_block_dialog: Option<RdpBlockDialogKind>,
    /// Replaceable local plain-text clipboard interface (`NSPasteboard` on macOS, Win32 on Windows).
    local_clipboard: Box<dyn LocalClipboardBackend>,
    /// Mac auto-sync change-counter and echo-suppression coordinator.
    clipboard_sync: LocalClipboardSyncState,
    /// Shared keyboard, operator-chord, Mac editing shortcut, and IME state machine.
    mac_keymap: MacInputPipeline,
    /// Reliable `PasteText` in-flight tracker and strict order queue per session.
    paste_coordinator: ReliablePasteCoordinator,
    /// One-shot suppressor for closing gestures of local menus (`Esc` up / pointer up).
    menu_dismiss: MenuDismissSuppression,
    /// Active intra-session mouse drag gesture across main/satellite viewports.
    active_drag: Option<ActiveDragState>,
    /// Per-window toast feedback shown inside the exact viewport where the action originated.
    window_toasts: BTreeMap<WindowInstance, WindowToast>,
    /// True while awaiting the user's explicit first-time confirmation to enable Mac auto-sync.
    pending_mac_auto_sync_confirm: bool,
    /// Tracks whether the local RDP hosting warning dialog has already been raised for the current
    /// RDP session so periodic polls do not reopen a dialog the operator dismissed.
    local_rdp_session_warned: bool,
    /// Staggered native fullscreen scheduler for multi-monitor projection.
    fullscreen_sequencer: ProjectionFullscreenSequencer,
    /// Whether the ROOT window currently has borderless span styling applied for projection.
    root_projection_borderless_applied: bool,
    /// Saved `(outer_position, inner_size)` of the ROOT window before entering projection.
    saved_root_window_rect: Option<(egui::Pos2, egui::Vec2)>,
    /// Shared macOS zero-copy IOSurface -> OpenGL presenter across main and satellite viewports.
    #[cfg(target_os = "macos")]
    mac_gl_renderer: Arc<Mutex<crate::macos_gl_surface::MacGlIoSurfaceRenderer>>,
}

/// 决定发起连接时是否直接携带已知凭据或需要原地弹出密码输入框。
#[derive(Debug, Clone, PartialEq, Eq)]
enum CredentialResolution {
    /// 已存在保存密码或设备明确免密，可直接发起连接。
    ConnectWith(String),
    /// 需要原地弹出访问密码对话框。
    PromptPassword { allow_passwordless_try: bool },
}

/// 按设备存储键、局域网信标密码标志与配置凭据决定连接动作。
fn resolve_connect_credential(
    cfg: &AppConfig,
    storage_key: &str,
    lan_has_password: Option<bool>,
) -> CredentialResolution {
    if let Some(saved) = cfg.saved_password_for(storage_key) {
        return CredentialResolution::ConnectWith(saved.to_owned());
    }
    if lan_has_password == Some(false) || cfg.passwordless_devices.contains(storage_key) {
        return CredentialResolution::ConnectWith(String::new());
    }
    CredentialResolution::PromptPassword {
        allow_passwordless_try: lan_has_password != Some(true),
    }
}

impl DesktopApp {
    /// Creates the cockpit, builds the tokio runtime and connection worker, starts host and LAN
    /// discovery services, and optionally connects to `startup_target` (the `--connect` flag).
    ///
    /// # Panics
    ///
    /// Panics if the tokio runtime cannot be built.
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        cfg: AppConfig,
        cfg_path: PathBuf,
        startup_target: Option<String>,
    ) -> Self {
        let ctx = cc.egui_ctx.clone();
        crate::local_displays::refresh_platform_display_metrics();
        theme::apply_windows_app_theme(&ctx);
        install_cjk_font(&ctx);

        let identity = cfg.identity();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("tokio runtime");

        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<(QueuedConnect, AppConfig)>();
        let (evt_tx, evt_rx) = std_mpsc::channel::<WorkerEvent>();
        // One long-lived task owns all blocking connect attempts in FIFO order; the UI never
        // blocks on networking and receives results as `WorkerEvent` values on `evt_rx`.
        {
            let identity = identity.clone();
            let ctx = ctx.clone();
            runtime.spawn(async move {
                while let Some((queued, live_cfg)) = cmd_rx.recv().await {
                    let QueuedConnect {
                        key,
                        request,
                        pin_target,
                        carried_recovery,
                    } = queued;
                    let ffmpeg = find_ffmpeg(&live_cfg.ffmpeg);
                    let repaint_ctx = ctx.clone();
                    let repaint_cb: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                        repaint_ctx.request_repaint();
                    });
                    let tracks = MultiTrackSink::new(ffmpeg, Some(repaint_cb));
                    let events = Arc::new(Mutex::new(Vec::new()));
                    let cursor_ctx = ctx.clone();
                    let cursor_slot = RemoteCursorSlot::new(Some(Box::new(move || {
                        cursor_ctx.request_repaint();
                    })));
                    let audio_player = Arc::new(AudioPlayer::spawn(AvSyncClock::new()));
                    audio_player.set_muted(!live_cfg.audio_enabled);
                    let audio_sink_player = Arc::clone(&audio_player);
                    let label = request.label.clone();
                    let route = request.route.describe();
                    let retry_request = request.clone();
                    let result = viewer::connect_with_recovery(
                        &live_cfg,
                        &identity,
                        request,
                        ViewerSinks {
                            tracks,
                            events,
                            cursor: Some(cursor_slot),
                            audio_sink: Some(Arc::new(move |pkt| {
                                audio_sink_player.push_packet(pkt);
                            })),
                        },
                        carried_recovery,
                    )
                    .await;
                    let event = Self::worker_event_from_connect_result(
                        result,
                        audio_player,
                        label,
                        route,
                        retry_request,
                        key,
                        pin_target,
                    );
                    let _ = evt_tx.send(event);
                    ctx.request_repaint();
                }
            });
        }

        let mut app = Self {
            draft: cfg.clone(),
            projection_editor: None,
            cfg,
            cfg_path,
            identity,
            runtime,
            ctx,
            host_status: Arc::new(Mutex::new(HostStatus::default())),
            agent: None,
            discovery: None,
            peers: Vec::new(),
            last_refresh: None,
            sessions: Vec::new(),
            active_session_idx: 0,
            next_session_id: 1,
            input_targets: InputTargetState::new(),
            input_dispatch_targets: BTreeSet::new(),
            broadcast_input: false,
            connecting: None,
            connection_recoveries: BTreeMap::new(),
            pending_pin_attempts: PendingPinAttempts::default(),
            next_attempt_id: 1,
            notice: None,
            page: Page::Devices,
            cmd_tx,
            evt_rx,
            last_local_clipboard: String::new(),
            device_filter_tab: DeviceFilterTab::All,
            device_view_mode: DeviceViewMode::Grid,
            device_search_query: String::new(),
            show_host_password: false,
            peer_editor_dialog: None,
            password_prompt_dialog: None,
            quick_connect_dialog: None,
            pending_credential_commits: BTreeMap::new(),
            pending_attempt_storage_keys: BTreeMap::new(),
            windowed_pin_bar: {
                let mut gate = EdgeHoverGate::default();
                gate.toggle_pin(Instant::now());
                gate
            },
            session_popover: None,
            active_bar_rect: None,
            active_popover_rect: None,
            show_canvas_osd: false,
            fullscreen: false,
            pin_bar: EdgeHoverGate::default(),
            pin_bar_rect: None,
            raw_pointer_pos: None,
            chord_grabber: SystemChordGrabber::start().ok(),
            #[cfg(windows)]
            os_clipboard: prismadesk_host::clipboard_win::WinClipboardManager::new(),
            windows_service_running: false,
            rdp_handoff_ready: !cfg!(windows),
            rdp_handoff_legacy: false,
            #[cfg(windows)]
            windows_service_running_atomic: Arc::new(AtomicBool::new(false)),
            #[cfg(windows)]
            rdp_handoff_ready_atomic: Arc::new(AtomicBool::new(false)),
            #[cfg(windows)]
            rdp_handoff_legacy_atomic: Arc::new(AtomicBool::new(false)),
            #[cfg(windows)]
            service_poll_in_flight: Arc::new(AtomicBool::new(false)),
            #[cfg(windows)]
            last_service_poll: None,
            cached_local_monitors: Vec::new(),
            last_local_monitors_poll: None,
            rdp_block_dialog: None,
            local_clipboard: {
                let clip: Box<dyn LocalClipboardBackend> = Box::new(SystemLocalClipboard::new());
                clip
            },
            clipboard_sync: LocalClipboardSyncState::default(),
            mac_keymap: MacInputPipeline::new(),
            paste_coordinator: ReliablePasteCoordinator::new(),
            menu_dismiss: MenuDismissSuppression::default(),
            active_drag: None,
            window_toasts: BTreeMap::new(),
            pending_mac_auto_sync_confirm: false,
            local_rdp_session_warned: false,
            fullscreen_sequencer: ProjectionFullscreenSequencer::default(),
            root_projection_borderless_applied: false,
            saved_root_window_rect: None,
            #[cfg(target_os = "macos")]
            mac_gl_renderer: Arc::new(Mutex::new(
                crate::macos_gl_surface::MacGlIoSurfaceRenderer::new(),
            )),
        };
        app.clipboard_sync
            .rebase_baseline(app.local_clipboard.change_count());
        app.start_services();
        #[cfg(windows)]
        if !app.windows_service_running {
            let _ = std::thread::Builder::new()
                .name("prisma-idd-startup-clean".into())
                .spawn(|| {
                    if !crate::host::session::has_any_active_sessions()
                        && !prismadesk_host::other_prismadesk_host_process_running()
                    {
                        let _ = prismadesk_host::virtual_display::purge_orphan_idd_displays(
                            prismadesk_host::virtual_display::DEFAULT_IDD_PIPE_PATH,
                            false,
                        );
                    }
                });
        }
        if let Some(target) = startup_target {
            app.connect_target(&target);
        }
        app
    }

    /// Connects to a command-line target: "lan:IP:PORT" or a device id through the server.
    ///
    /// Resolves the route with `viewer::route_for` and queues a `ConnectRequest` carrying the
    /// saved device password (if any) and the raw target as its label.
    fn connect_target(&mut self, target: &str) {
        match viewer::route_for(&self.cfg, target) {
            Ok(route) => {
                let storage_key = match &route {
                    Route::Lan { addr, .. } => format!("lan:{addr}"),
                    Route::Cluster { device_id, .. } => device_id.clone(),
                };
                let password = self
                    .cfg
                    .saved_password_for(&storage_key)
                    .unwrap_or("")
                    .to_owned();
                self.start_connect_with_credential(
                    ConnectRequest {
                        route,
                        password,
                        label: target.to_string(),
                        pinned_host_pubkey: None,
                        known_lan_platform: None,
                    },
                    None,
                    storage_key,
                    None,
                );
            }
            Err(err) => self.notify(err, true),
        }
    }

    /// 当前是否打开了任意模态对话框（期间必须暂停低级键盘钩子并屏蔽远端输入）。
    fn has_modal_open(&self) -> bool {
        self.rdp_block_dialog.is_some()
            || self.projection_editor.is_some()
            || self.peer_editor_dialog.is_some()
            || self.password_prompt_dialog.is_some()
            || self.quick_connect_dialog.is_some()
    }

    /// 切换活动远程会话标签并同步输入目标归属与修饰键释放。
    fn switch_active_session_tab(&mut self, next_idx: usize) {
        if next_idx >= self.sessions.len() || next_idx == self.active_session_idx {
            return;
        }
        let prev_sid = self
            .sessions
            .get(self.active_session_idx)
            .map(|v| v.session_id);
        self.mac_keymap.reset();
        self.active_drag = None;
        self.input_targets.invalidate_menu_pause();
        if let Some(old_id) = prev_sid {
            self.paste_coordinator.cancel_unsent(old_id);
        }
        self.explicit_release_capture();
        let old_route = self.target_route();
        let old_focus = self.input_targets.focus_owner();
        if let Some(viewer) = self.sessions.get(next_idx) {
            self.input_targets.set_active(viewer.session_id);
        }
        self.active_session_idx = next_idx;
        self.clipboard_sync
            .rebase_baseline(self.local_clipboard.change_count());
        self.release_after_target_change(old_route, old_focus);
    }

    /// 打开指定设备的逐屏投射与显示设置弹窗。
    fn open_device_projection_editor(&mut self, key: &str, label: &str) {
        self.projection_editor = Some(projection::Editor::device(&self.cfg, key, label, None));
    }

    /// 根据融合设备卡片与可选路由偏好构建连接请求并走按需凭据流程。
    fn initiate_card_connect(&mut self, card: &DeviceCardItem, pref: Option<CardRoutePreference>) {
        let mut pinned_host_pubkey: Option<[u8; 32]> = None;

        if let Some(idx) = card.manual_index
            && let Some(peer) = self.cfg.manual_peers.get(idx)
            && !matches!(pref, Some(CardRoutePreference::LanOnly))
        {
            match peer.pinned_host_pubkey_bytes() {
                Ok(pin) => pinned_host_pubkey = pin,
                Err(err) => {
                    self.notify(format!("无法连接：{err}"), true);
                    return;
                }
            }
        }

        let try_lan = |peer: &DiscoveredPeer| -> Option<Route> {
            peer.direct_addr().map(|addr| Route::Lan {
                addr,
                host_device_id: peer.beacon.device_id.clone(),
                host_pubkey_x25519: peer.beacon.public_key_x25519,
            })
        };

        let try_manual_direct = || -> Option<Route> {
            card.manual_direct_addr.map(|addr| Route::Lan {
                addr,
                host_device_id: if !card.device_id.is_empty() {
                    card.device_id.clone()
                } else {
                    format!("lan-{addr}")
                },
                host_pubkey_x25519: card
                    .lan_peer
                    .as_ref()
                    .and_then(|p| p.beacon.public_key_x25519),
            })
        };

        let try_cluster = |this: &Self| -> Result<(Route, Option<ManualPinTarget>), String> {
            if let Some(idx) = card.manual_index
                && let Some(peer) = this.cfg.manual_peers.get(idx)
                && !peer.device_id.trim().is_empty()
            {
                let sig = (!peer.signaling.trim().is_empty()).then(|| peer.signaling.as_str());
                let cluster = this.cluster_for(sig).ok_or_else(|| {
                    "无法连接：请先在设置里配置信令服务器，或填写对方所在的服务器".to_owned()
                })?;
                let target = ManualPinTarget {
                    device_id: peer.device_id.clone(),
                    signaling: peer.signaling.clone(),
                    signaling_endpoint: cluster.signaling_endpoint.clone(),
                };
                return Ok((
                    Route::Cluster {
                        cluster,
                        device_id: peer.device_id.clone(),
                    },
                    Some(target),
                ));
            }
            if let Some(peer) = &card.lan_peer {
                let cluster = this
                    .cluster_for(peer.beacon.signaling.as_deref())
                    .ok_or_else(|| {
                        "无法连接：该设备未开放局域网直连，也没有配置信令服务器".to_owned()
                    })?;
                return Ok((
                    Route::Cluster {
                        cluster,
                        device_id: peer.beacon.device_id.clone(),
                    },
                    None,
                ));
            }
            Err("无法连接：缺少可用的连接路由".to_owned())
        };

        let (route, lan_has_password, pin_target) = match pref {
            Some(CardRoutePreference::LanOnly) => {
                if let Some(peer) = &card.lan_peer
                    && let Some(route) = try_lan(peer)
                {
                    (route, Some(peer.beacon.has_password), None)
                } else if let Some(route) = try_manual_direct() {
                    (
                        route,
                        card.lan_peer.as_ref().map(|p| p.beacon.has_password),
                        None,
                    )
                } else {
                    self.notify("无法连接：当前没有可用的局域网/直连地址", true);
                    return;
                }
            }
            Some(CardRoutePreference::ClusterOnly) => match try_cluster(self) {
                Ok((route, target)) => (
                    route,
                    card.lan_peer.as_ref().map(|p| p.beacon.has_password),
                    target,
                ),
                Err(err) => {
                    self.notify(err, true);
                    return;
                }
            },
            None => {
                if let Some(peer) = &card.lan_peer
                    && let Some(route) = try_lan(peer)
                {
                    (route, Some(peer.beacon.has_password), None)
                } else if let Some(route) = try_manual_direct() {
                    (
                        route,
                        card.lan_peer.as_ref().map(|p| p.beacon.has_password),
                        None,
                    )
                } else {
                    match try_cluster(self) {
                        Ok((route, target)) => (
                            route,
                            card.lan_peer.as_ref().map(|p| p.beacon.has_password),
                            target,
                        ),
                        Err(err) => {
                            self.notify(err, true);
                            return;
                        }
                    }
                }
            }
        };

        let route_summary = route.describe();
        let known_lan_platform = card
            .lan_peer
            .as_ref()
            .and_then(|p| viewer::parse_beacon_platform(&p.beacon.platform));
        let base_request = ConnectRequest {
            route,
            password: String::new(),
            label: card.display_name.clone(),
            pinned_host_pubkey,
            known_lan_platform,
        };
        self.initiate_credentialed_connect(
            card.storage_key.clone(),
            card.display_name.clone(),
            route_summary,
            base_request,
            pin_target,
            lan_has_password.is_none_or(|need| !need),
            lan_has_password == Some(false),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn initiate_credentialed_connect(
        &mut self,
        storage_key: String,
        device_label: String,
        route_summary: String,
        mut base_request: ConnectRequest,
        pin_target: Option<ManualPinTarget>,
        allow_passwordless_try: bool,
        beacon_confirmed_passwordless: bool,
    ) {
        let lan_flag = if beacon_confirmed_passwordless {
            Some(false)
        } else if !allow_passwordless_try {
            Some(true)
        } else {
            None
        };
        match resolve_connect_credential(&self.cfg, &storage_key, lan_flag) {
            CredentialResolution::ConnectWith(password) => {
                base_request.password = password;
                self.start_connect_with_credential(base_request, pin_target, storage_key, None);
            }
            CredentialResolution::PromptPassword {
                allow_passwordless_try: allow_empty,
            } => {
                self.release_captured_modifiers();
                self.password_prompt_dialog = Some(PasswordPromptDialog::new(
                    PendingCredentialConnect {
                        storage_key,
                        device_label,
                        route_summary,
                        base_request,
                        pin_target,
                        allow_passwordless_try: allow_empty,
                    },
                    None,
                ));
            }
        }
    }

    /// 发起带凭据提交绑定与认证失败重弹跟踪的连接尝试。
    fn start_connect_with_credential(
        &mut self,
        request: ConnectRequest,
        pin_target: Option<ManualPinTarget>,
        storage_key: String,
        credential_commit: Option<CredentialCommitOnSuccess>,
    ) -> bool {
        if self.connecting.is_some() {
            return false;
        }
        let attempt_id = self.allocate_attempt_id();
        let key = RecoveryKey::new(&request.route, attempt_id);
        let queued = QueuedConnect {
            key,
            request,
            pin_target,
            carried_recovery: None,
        };
        if !self.queue_connect(queued) {
            return false;
        }
        self.pending_attempt_storage_keys
            .insert(attempt_id, storage_key);
        if let Some(commit) = credential_commit {
            self.pending_credential_commits.insert(attempt_id, commit);
        }
        true
    }

    /// Stops and restarts the host agent and LAN discovery from the current configuration.
    ///
    /// The host agent is always constructed with `allow_incoming = cfg.is_hosting_enabled()`,
    /// so `ControllerOnly` mode opens no inbound port and registers no signaling host. When the
    /// Windows system service is running, the in-process agent is skipped, beacon announcing is
    /// disabled and discovery failure is not reported. In controller-only mode discovery still
    /// listens passively for other hosts' beacons.
    fn start_services(&mut self) {
        if let Some(agent) = self.agent.take() {
            agent.stop();
        }
        if let Some(mut discovery) = self.discovery.take() {
            discovery.stop();
        }
        *self.host_status.lock() = HostStatus::default();

        #[cfg(windows)]
        {
            self.windows_service_running =
                crate::service_win::query_status() == crate::service_win::ServiceState::Running;
            self.windows_service_running_atomic
                .store(self.windows_service_running, Ordering::Release);
            self.rdp_handoff_ready = prismadesk_host::is_handoff_ready();
            self.rdp_handoff_ready_atomic
                .store(self.rdp_handoff_ready, Ordering::Release);
            self.rdp_handoff_legacy = prismadesk_host::is_legacy_handoff_installed();
            self.rdp_handoff_legacy_atomic
                .store(self.rdp_handoff_legacy, Ordering::Release);
            self.last_service_poll = Some(Instant::now());
        }
        #[cfg(not(windows))]
        {
            self.windows_service_running = false;
            self.rdp_handoff_ready = true;
            self.rdp_handoff_legacy = false;
        }

        let allow_incoming = self.cfg.is_hosting_enabled();
        let cluster = self.cfg.server.to_cluster();
        // The Windows service runs its own Session-0 host; avoid a second listener in-process.
        if !self.windows_service_running {
            self.agent = Some(HostAgent::start(
                self.runtime.handle(),
                Arc::new(settings_from_config(&self.cfg)),
                cluster.clone(),
                self.identity.clone(),
                allow_incoming,
                self.cfg.direct_port,
                Arc::clone(&self.host_status),
                backend_factory(self.cfg.ffmpeg.clone()),
            ));
        }

        let mut beacon = Beacon::new(self.cfg.device_id.clone(), self.cfg.device_name.clone());
        beacon.has_password = !self.cfg.password.is_empty();
        beacon.signaling = cluster.map(|c| c.signaling_endpoint);
        beacon.direct_port = if allow_incoming {
            self.cfg.direct_port
        } else {
            0
        };
        beacon.public_key_x25519 = allow_incoming.then(|| self.identity.public_bytes());

        // Passive discovery (`announce = false`) in ControllerOnly mode; active announce only when hosting!
        let announce = allow_incoming && !self.windows_service_running;
        match Discovery::start_with_mode(beacon, DEFAULT_LAN_DISCOVERY_PORT, announce) {
            Ok(discovery) => self.discovery = Some(discovery),
            Err(err) => {
                if !self.windows_service_running {
                    self.notify(
                        format!("局域网发现不可用（端口 {DEFAULT_LAN_DISCOVERY_PORT}）：{err}"),
                        true,
                    );
                }
            }
        }
        self.sync_local_rdp_host_guard();
    }

    /// Exits fullscreen, releases input capture, and displays the centered RDP block dialog.
    fn open_rdp_block_dialog(&mut self, kind: RdpBlockDialogKind) {
        if self.fullscreen {
            self.set_fullscreen(false);
        }
        self.release_captured_modifiers();
        self.rdp_block_dialog = Some(kind);
        self.ctx.request_repaint();
    }

    /// Synchronizes the local RDP handoff authorization prompt without blocking network standby.
    ///
    /// When hosting is enabled inside an RDP session and the one-shot handoff helper has not yet
    /// been authorized, raises a one-time non-blocking prompt so the user can grant on-demand
    /// `tscon` permission. `HostAgent` and `Discovery` remain online in the meantime.
    fn sync_local_rdp_host_guard(&mut self) {
        let needs_handoff_auth = should_prompt_rdp_handoff_auth(
            self.cfg.is_hosting_enabled(),
            self.rdp_handoff_ready,
            self.rdp_handoff_legacy,
            self.windows_service_running,
            is_local_rdp_session_without_software_override(),
        );
        if needs_handoff_auth {
            if !self.local_rdp_session_warned {
                self.local_rdp_session_warned = true;
                self.open_rdp_block_dialog(RdpBlockDialogKind::LocalHostNeedsHandoffAuth);
            }
        } else {
            self.local_rdp_session_warned = false;
            if self.rdp_block_dialog == Some(RdpBlockDialogKind::LocalHostNeedsHandoffAuth) {
                self.rdp_block_dialog = None;
            }
        }
    }

    /// Runs the one-time UAC installation for the zero-daemon on-demand console handoff & UIPI
    /// elevated input helper (`v2`) and refreshes local readiness flags.
    #[cfg(windows)]
    pub(super) fn authorize_rdp_handoff_helper(&mut self) -> Result<(), String> {
        prismadesk_host::install_handoff_helper("--install-rdp-handoff")?;
        self.rdp_handoff_ready = prismadesk_host::is_handoff_ready();
        self.rdp_handoff_ready_atomic
            .store(self.rdp_handoff_ready, Ordering::Release);
        self.rdp_handoff_legacy = prismadesk_host::is_legacy_handoff_installed();
        self.rdp_handoff_legacy_atomic
            .store(self.rdp_handoff_legacy, Ordering::Release);
        if self.rdp_handoff_ready
            && self.rdp_block_dialog == Some(RdpBlockDialogKind::LocalHostNeedsHandoffAuth)
        {
            self.rdp_block_dialog = None;
        }
        Ok(())
    }

    /// Replaces the visible notice banner with `text`; `is_error` selects the error styling.
    fn notify(&mut self, text: impl Into<String>, is_error: bool) {
        self.notice = Some(Notice {
            text: text.into(),
            is_error,
            at: Instant::now(),
        });
    }

    /// Copies `text` to the system clipboard (egui plus native Windows clipboard fallback) so the
    /// generated access password / device id can be pasted straight into the other machine.
    fn copy_to_clipboard(&mut self, text: &str) {
        self.ctx.copy_text(text.to_string());
        #[cfg(windows)]
        {
            let _ = self
                .os_clipboard
                .write_payload(&ClipboardPayload::PlainText(text.to_string()));
        }
    }

    /// Resolves the signaling cluster to use for a peer.
    ///
    /// A non-empty `signaling` endpoint overrides the configured server address while reusing
    /// this machine's cluster key; otherwise the configured server cluster is used as-is.
    /// Returns `None` when neither source yields a usable cluster.
    fn cluster_for(&self, signaling: Option<&str>) -> Option<ServerClusterConfig> {
        match signaling.map(str::trim).filter(|s| !s.is_empty()) {
            Some(endpoint) => ServerSettings {
                signaling: endpoint.to_string(),
                cluster_key: self.cfg.server.cluster_key.clone(),
                ..ServerSettings::default()
            }
            .to_cluster(),
            None => self.cfg.server.to_cluster(),
        }
    }

    /// Rebuilds a first-use pin target for a retry request from the current manual peer records.
    ///
    /// The retry is a new attempt: the target is recomputed from the same saved device record
    /// and is only returned while that peer is still unpinned.
    fn manual_pin_target_for_retry(&self, request: &ConnectRequest) -> Option<ManualPinTarget> {
        manual_pin_target_for_retry_from_peers(
            &self.cfg.manual_peers,
            |signaling| {
                self.cluster_for(signaling)
                    .map(|cluster| cluster.signaling_endpoint)
            },
            request,
        )
    }

    /// Records the first negotiated host public key for a manual peer only when the successful
    /// session provably belongs to the exact attempt token and target bound to that peer.
    ///
    /// The attempt token, echoed target, request route (device id + signaling endpoint), and
    /// session target device id must all match; the configured peer still has to exist with an
    /// empty pin. Existing pins are never overwritten; save failures surface as an error notice
    /// without affecting the established session.
    fn pin_manual_peer_if_first_connect(
        &mut self,
        key: &RecoveryKey,
        echoed_target: Option<&ManualPinTarget>,
        remote: &ViewerSession,
    ) {
        let request = remote.retry_request();
        let stats = remote.session.stats();
        let Some(target) = resolve_completed_pin_target(
            &mut self.pending_pin_attempts,
            key,
            echoed_target,
            &request.route,
            &stats.target_device_id,
        ) else {
            return;
        };
        let Some(index) = self.cfg.manual_peers.iter().position(|peer| {
            peer.device_id == target.device_id && peer.signaling.trim() == target.signaling.trim()
        }) else {
            return;
        };
        let peer_signaling = (!self.cfg.manual_peers[index].signaling.trim().is_empty())
            .then(|| self.cfg.manual_peers[index].signaling.as_str());
        let Some(cluster) = self.cluster_for(peer_signaling) else {
            return;
        };
        if cluster.signaling_endpoint != target.signaling_endpoint {
            return;
        }
        if self.cfg.manual_peers[index].has_pinned_host_pubkey() {
            return;
        }
        let Some(host_pubkey) = remote.session.host_pubkey_x25519() else {
            self.notify("已连接，但未获取到对方主机公钥，未能记录钉扎指纹", true);
            return;
        };
        let Some(display) = commit_first_use_pin(&mut self.cfg.manual_peers[index], host_pubkey)
        else {
            return;
        };
        let saved = config::save(&self.cfg, &self.cfg_path);
        self.draft = self.cfg.clone();
        match saved {
            Ok(()) => self.notify(
                format!("已首次记录并钉扎「{display}」的主机公钥指纹，后续连接将校验该公钥"),
                false,
            ),
            Err(err) => self.notify(format!("已连接，但保存主机公钥钉扎失败：{err}"), true),
        }
    }

    /// Allocates one fresh monotonic attempt token shared by fresh attempts and retries.
    fn allocate_attempt_id(&mut self) -> u64 {
        let attempt_id = self.next_attempt_id;
        self.next_attempt_id = self.next_attempt_id.wrapping_add(1).max(1);
        attempt_id
    }

    /// Sends one prepared attempt to the worker, binding any manual pin target to its attempt
    /// token only when the target matches the exact route.
    fn queue_connect(&mut self, mut queued: QueuedConnect) -> bool {
        if self.connecting.is_some() {
            return false;
        }
        if route_targets_local_machine(&queued.request.route, &self.cfg.device_id)
            && is_local_rdp_session_without_software_override()
        {
            self.open_rdp_block_dialog(RdpBlockDialogKind::SelfLoopbackInRdp);
            self.notify(
                "已拦截本机回环自连：当前正通过 RDP 操作本机，回环连入会自动断开当前 RDP 导致主控窗口一并失联，请从另一台设备发起连接",
                true,
            );
            return false;
        }
        self.release_captured_modifiers();
        let attempt_id = queued.key.attempt_id;
        if let Some(target) = &queued.pin_target {
            if manual_pin_target_matches_route(target, &queued.request.route) {
                self.pending_pin_attempts
                    .register(attempt_id, target.clone());
            } else {
                queued.pin_target = None;
            }
        }
        let label = queued.request.label.clone();
        crate::local_displays::refresh_platform_display_metrics();
        self.connecting = Some(ConnectingAttempt { label });
        if self.cmd_tx.send((queued, self.cfg.clone())).is_err() {
            self.connecting = None;
            self.pending_pin_attempts.clear(attempt_id);
            self.notify("连接线程不可用", true);
            return false;
        }
        true
    }

    /// Dispatches one retained recovery entry to the worker as a fresh attempt.
    ///
    /// The retry carries the saved recovery state (including the automatic-retry budget) but
    /// gets a new attempt token and recomputes any first-use pin target from the saved peer
    /// records, so a failed attempt's authorization is never reused or revived.
    fn dispatch_recovery_entry(&mut self, key: &RecoveryKey) -> bool {
        if self.connecting.is_some() {
            return false;
        }
        let Some(entry) = self.connection_recoveries.remove(key) else {
            return false;
        };
        if entry.in_flight {
            self.connection_recoveries.insert(key.clone(), entry);
            return false;
        }
        let attempt_id = self.allocate_attempt_id();
        let new_key = RecoveryKey::new(&entry.request.route, attempt_id);
        let pin_target = self.manual_pin_target_for_retry(&entry.request);
        let queued = QueuedConnect {
            key: new_key.clone(),
            request: entry.request.clone(),
            pin_target,
            carried_recovery: Some(entry.recovery.clone()),
        };
        if !self.queue_connect(queued) {
            let mut entry = entry;
            entry
                .recovery
                .fail(FailureClass::Other, "连接线程不可用".into(), Instant::now());
            self.connection_recoveries.insert(key.clone(), entry);
            return false;
        }
        self.connection_recoveries.insert(
            new_key,
            ConnectionRecovery {
                request: entry.request,
                recovery: entry.recovery,
                in_flight: true,
            },
        );
        true
    }

    /// Dispatches at most one retained recovery entry whose backoff elapsed, independent of
    /// other recovery entries or connected sessions.
    fn retry_due_recovery_entry(&mut self, now: Instant) {
        if self.connecting.is_some() {
            return;
        }
        let due = self.connection_recoveries.iter().find_map(|(key, entry)| {
            if entry.in_flight {
                return None;
            }
            let mut probe = entry.recovery.clone();
            (probe.tick(now) == RecoveryAction::Retry).then(|| (key.clone(), probe))
        });
        let Some((key, ticked)) = due else {
            return;
        };
        let label = self
            .connection_recoveries
            .get(&key)
            .map(|entry| entry.request.label.clone())
            .unwrap_or_default();
        if let Some(entry) = self.connection_recoveries.get_mut(&key) {
            entry.recovery = ticked;
        }
        if self.dispatch_recovery_entry(&key) {
            self.notify(format!("网络恢复后正在重连 {label}"), false);
        }
    }

    /// Releases held inputs and modifiers on every session and uncaptures them.
    ///
    /// Disables low-level chord grabbing, emits the held-input batch plus
    /// `build_modifier_release_batch` (all eight modifier key-ups and
    /// `InputEvent::ReleaseAllKeys`) BEFORE setting `captured = false` so `Ctrl` / `Alt` /
    /// `Shift` / `Win` never stick on any remote host.
    fn release_captured_modifiers(&mut self) {
        self.explicit_release_capture();
    }

    /// Returns the 1-based display ordinal shown in control-ownership status pills.
    fn screen_ordinal_for_display(&self, viewer: &Viewer, display_id: u32) -> usize {
        viewer
            .remote
            .session
            .topology()
            .and_then(|topo| {
                let preferred = viewer.remote.preferred_display_ids(&topo);
                let ordered = display_switch::ordered_preferred_ids(&topo, &preferred);
                ordered
                    .iter()
                    .position(|&id| id == display_id)
                    .map(|i| i + 1)
            })
            .unwrap_or(1)
    }

    /// Returns whether `target` currently belongs to a connected, unpaused, presented surface.
    fn is_control_target_ready(&self, target: ControlTarget) -> bool {
        let Some(viewer) = self
            .sessions
            .iter()
            .find(|v| v.session_id == target.session)
        else {
            return false;
        };
        if viewer.remote.session.stats().state != SessionConnectionState::Connected
            || viewer.display_switch.is_input_paused()
        {
            return false;
        }
        match target.window {
            WindowInstance::Main => {
                if viewer.track_rects.is_empty() {
                    return false;
                }
                viewer.track_rects.iter().any(|(tid, &(did, _))| {
                    did == target.display_id
                        && viewer.track_bindings.get(tid).is_some_and(|b| {
                            b.target_id == did
                                && (target.binding_generation == 0
                                    || b.generation == target.binding_generation)
                        })
                })
            }
            WindowInstance::Satellite {
                session,
                display_id,
                lifecycle,
            } => {
                session == target.session
                    && display_id == target.display_id
                    && viewer.satellites_open
                    && viewer.satellites.window_lifecycle(display_id) == Some(lifecycle)
                    && viewer.satellites.window_generation(display_id)
                        == Some(target.binding_generation)
                    && satellite_input_ready(viewer, display_id, target.binding_generation)
            }
        }
    }

    /// Resolves a ready main-window capture target (at `pos` when triggered by a click).
    fn current_main_ready_target(&self, pos: Option<egui::Pos2>) -> Option<ControlTarget> {
        if self.page != Page::Remote
            || self.has_modal_open()
            || self.active_session_idx >= self.sessions.len()
        {
            return None;
        }
        let viewer = &self.sessions[self.active_session_idx];
        if viewer.remote.session.stats().state != SessionConnectionState::Connected
            || viewer.display_switch.is_input_paused()
            || viewer.track_rects.is_empty()
        {
            return None;
        }
        let (tid, display_id) = if let Some(p) = pos {
            let (tid, sid, _, _, _) = map_pointer_to_tile(&viewer.track_rects, p)?;
            (tid, sid as u32)
        } else {
            viewer
                .track_rects
                .iter()
                .find(|(_, (did, _))| u64::from(*did) == viewer.surface_id)
                .or_else(|| viewer.track_rects.iter().next())
                .map(|(&tid, &(did, _))| (tid, did))?
        };
        let binding_generation = viewer
            .track_bindings
            .get(&tid)
            .map(|b| b.generation)
            .unwrap_or(0);
        if binding_generation == 0 {
            return None;
        }
        Some(ControlTarget {
            session: viewer.session_id,
            window: WindowInstance::Main,
            display_id,
            binding_generation,
        })
    }

    /// Resolves a ready satellite-window capture target matching the exact lifecycle instance.
    fn current_satellite_ready_target(
        &self,
        session_id: SessionId,
        display_id: u32,
        lifecycle: u64,
    ) -> Option<ControlTarget> {
        if self.has_modal_open() {
            return None;
        }
        let viewer = self.sessions.iter().find(|v| v.session_id == session_id)?;
        if viewer.remote.session.stats().state != SessionConnectionState::Connected
            || viewer.display_switch.is_input_paused()
            || !viewer.satellites_open
            || viewer.satellites.window_lifecycle(display_id) != Some(lifecycle)
        {
            return None;
        }
        let generation = viewer.satellites.window_generation(display_id)?;
        if !satellite_input_ready(viewer, display_id, generation) {
            return None;
        }
        Some(ControlTarget {
            session: session_id,
            window: WindowInstance::Satellite {
                session: session_id,
                display_id,
                lifecycle,
            },
            display_id,
            binding_generation: generation,
        })
    }

    /// Explicitly engages remote capture on `target` without synthesizing a click.
    fn engage_window_capture(&mut self, target: ControlTarget) {
        if self.input_targets.is_menu_paused() || !self.is_control_target_ready(target) {
            return;
        }
        self.input_targets.engage_capture(target);
        if self.input_targets.captured_target() == Some(target) {
            for viewer in &mut self.sessions {
                if viewer.session_id == target.session {
                    viewer.captured = matches!(target.window, WindowInstance::Main);
                    if matches!(target.window, WindowInstance::Main) {
                        viewer.surface_id = u64::from(target.display_id);
                    }
                } else {
                    viewer.captured = false;
                }
            }
            self.clipboard_sync
                .rebase_baseline(self.local_clipboard.change_count());
        }
        self.sync_chord_grab_enabled();
    }

    /// Hands control back to the local Mac unconditionally, even while a local menu is open.
    fn explicit_release_capture(&mut self) {
        if let Some(grabber) = &self.chord_grabber {
            grabber.set_grab_enabled(false);
        }
        self.mac_keymap.reset();
        self.active_drag = None;
        self.session_popover = None;
        self.menu_dismiss.clear();
        let release = self.input_targets.explicit_release(self.broadcast_input);
        match release {
            ReleaseTargets::All => {
                for viewer in &mut self.sessions {
                    self.paste_coordinator.cancel_unsent(viewer.session_id);
                    release_viewer_input(viewer, true);
                }
            }
            ReleaseTargets::One(sid) => {
                self.paste_coordinator.cancel_unsent(sid);
                for viewer in &mut self.sessions {
                    if viewer.session_id == sid {
                        release_viewer_input(viewer, true);
                    } else {
                        viewer.captured = false;
                    }
                }
            }
            ReleaseTargets::None => {
                let force = self.broadcast_input;
                for viewer in &mut self.sessions {
                    release_viewer_input(viewer, force);
                }
            }
        }
        self.clipboard_sync
            .rebase_baseline(self.local_clipboard.change_count());
    }

    /// Opens, switches, or closes the local session popover while pausing/restoring capture safely.
    fn open_or_switch_session_popover(
        &mut self,
        next: Option<SessionPopover>,
        _window: WindowInstance,
    ) {
        let was_open = self.session_popover.is_some();
        let session_ids: Vec<SessionId> = self.sessions.iter().map(|v| v.session_id).collect();
        match (was_open, next) {
            (false, Some(pop)) => {
                let release = self
                    .input_targets
                    .begin_menu_pause(self.broadcast_input, &session_ids);
                if let Some(grabber) = &self.chord_grabber {
                    grabber.set_grab_enabled(false);
                }
                self.mac_keymap.cancel_ime_composition();
                self.active_drag = None;
                match release {
                    ReleaseTargets::All => {
                        for viewer in &mut self.sessions {
                            release_viewer_holds(viewer, true);
                        }
                    }
                    ReleaseTargets::One(sid) => {
                        if let Some(viewer) = self.sessions.iter_mut().find(|v| v.session_id == sid)
                        {
                            release_viewer_holds(viewer, true);
                        }
                    }
                    ReleaseTargets::None => {}
                }
                self.session_popover = Some(pop);
            }
            (true, Some(pop)) => {
                // Switching between popovers preserves the original menu-pause snapshot.
                self.session_popover = Some(pop);
            }
            (true, None) => {
                self.pending_mac_auto_sync_confirm = false;
                let ready = self.current_main_ready_target(None);
                let resumed =
                    self.input_targets
                        .end_menu_pause(self.broadcast_input, &session_ids, ready);
                self.session_popover = None;
                if resumed {
                    if let Some(t) = self.input_targets.captured_target() {
                        for viewer in &mut self.sessions {
                            viewer.captured = viewer.session_id == t.session
                                && matches!(t.window, WindowInstance::Main);
                        }
                    }
                    self.clipboard_sync
                        .rebase_baseline(self.local_clipboard.change_count());
                } else {
                    for viewer in &mut self.sessions {
                        viewer.captured = false;
                    }
                }
                self.sync_chord_grab_enabled();
            }
            (false, None) => {}
        }
    }

    fn show_window_toast(&mut self, window: WindowInstance, toast: WindowToast) {
        self.window_toasts.insert(window, toast);
        self.ctx.request_repaint();
    }

    fn resolved_keyboard_mapping_for(&self, viewer: &Viewer) -> ResolvedKeyboardMapping {
        self.cfg.effective_keyboard_mapping(
            &viewer.remote.display_profile_key(),
            viewer.remote.effective_host_platform(),
        )
    }

    fn dispatch_ordered_input(&mut self, active_idx: usize, broadcast: bool, batch: &[InputEvent]) {
        if batch.is_empty() {
            return;
        }
        if batch.iter().all(is_release_event) {
            self.dispatch_input_batch(active_idx, broadcast, batch);
            return;
        }
        if broadcast {
            let states = self.session_states();
            for idx in 0..self.sessions.len() {
                if states.get(idx).copied() != Some(SessionConnectionState::Connected) {
                    continue;
                }
                let sid = self.sessions[idx].session_id;
                if let Some(evs) = self
                    .paste_coordinator
                    .gate_or_queue_input(sid, batch.to_vec())
                {
                    self.dispatch_input_batch(idx, false, &evs);
                }
            }
        } else if let Some(viewer) = self.sessions.get(active_idx) {
            let sid = viewer.session_id;
            if let Some(evs) = self
                .paste_coordinator
                .gate_or_queue_input(sid, batch.to_vec())
            {
                self.dispatch_input_batch(active_idx, false, &evs);
            }
        }
    }

    fn execute_paste_dispatch_cmd(&mut self, cmd: PasteDispatchCmd) {
        match cmd {
            PasteDispatchCmd::SendPaste {
                session,
                request_id,
                text,
                origin_window,
            } => {
                let send_res = self
                    .sessions
                    .iter()
                    .find(|v| v.session_id == session)
                    .ok_or_else(|| "会话已断开".to_owned())
                    .and_then(|v| {
                        v.remote
                            .session
                            .send_paste_text(request_id, text)
                            .map_err(|e| e.to_string())
                    });
                if let Err(err) = send_res {
                    self.paste_coordinator.mark_send_failed(session, request_id);
                    self.show_window_toast(
                        origin_window,
                        WindowToast::error(format!("粘贴发送失败：{err}"), Instant::now()),
                    );
                }
            }
            PasteDispatchCmd::SendInput { session, events } => {
                if let Some(idx) = self.sessions.iter().position(|v| v.session_id == session) {
                    self.dispatch_input_batch(idx, false, &events);
                }
            }
        }
    }

    fn trigger_smart_paste(&mut self, origin_window: WindowInstance) {
        let now = Instant::now();
        let text = match self.local_clipboard.read_plain_text() {
            Ok(t) => t,
            Err(err) => {
                self.show_window_toast(origin_window, WindowToast::error(err.user_message(), now));
                return;
            }
        };
        let connected_ids: Vec<SessionId> = self.sessions.iter().map(|v| v.session_id).collect();
        let target_sessions: Vec<SessionId> = if self.input_targets.is_menu_paused() {
            self.input_targets
                .menu_command_target(self.broadcast_input, &connected_ids)
                .target_sessions
        } else {
            match self.target_route() {
                InputRoute::Broadcast => connected_ids,
                InputRoute::Single(sid) => vec![sid],
                InputRoute::Paused => Vec::new(),
            }
        };
        if target_sessions.is_empty() {
            self.show_window_toast(
                origin_window,
                WindowToast::error("当前未接管远端画面，未执行粘贴", now),
            );
            return;
        }
        let mut legacy_offered = false;
        let mut skipped_disabled = 0usize;
        let mut sent_any = false;
        let mut pending_cmds = Vec::new();
        for sid in target_sessions {
            let Some(viewer) = self.sessions.iter().find(|v| v.session_id == sid) else {
                continue;
            };
            if viewer.remote.session.stats().state != SessionConnectionState::Connected
                || viewer.display_switch.is_input_paused()
            {
                continue;
            }
            if viewer.clipboard_policy == ClipboardPolicy::Disabled {
                skipped_disabled += 1;
                continue;
            }
            if viewer.remote.session.supports_clipboard_paste_v1() {
                sent_any = true;
                let normalized = normalize_for_windows(&text);
                if let Some(cmd) =
                    self.paste_coordinator
                        .submit_paste(sid, normalized, origin_window, now)
                {
                    pending_cmds.push(cmd);
                }
            } else {
                legacy_offered = true;
            }
        }
        for cmd in pending_cmds {
            self.execute_paste_dispatch_cmd(cmd);
        }
        if legacy_offered {
            self.show_window_toast(
                origin_window,
                WindowToast::with_action(
                    "对端版本较旧，不支持可靠粘贴；可先发送文本，再手动按 Ctrl+V",
                    false,
                    "发送文本到远端",
                    ToastAction::SendTextToHost { text },
                    now,
                ),
            );
        } else if !sent_any && skipped_disabled > 0 {
            self.show_window_toast(
                origin_window,
                WindowToast::error("当前剪贴板策略已禁用跨端收发，未执行粘贴", now),
            );
        }
    }

    fn trigger_manual_pull_clipboard(
        &mut self,
        origin_window: WindowInstance,
        preferred_session: Option<SessionId>,
    ) {
        let now = Instant::now();
        let connected_ids: Vec<SessionId> = self.sessions.iter().map(|v| v.session_id).collect();
        let target_sid = preferred_session.or_else(|| {
            self.input_targets
                .menu_command_target(false, &connected_ids)
                .primary_session
        });
        let Some(sid) = target_sid else {
            self.show_window_toast(
                origin_window,
                WindowToast::error("请先选择一台已连接的远端设备再取回剪贴板", now),
            );
            return;
        };
        let Some(viewer) = self.sessions.iter_mut().find(|v| v.session_id == sid) else {
            return;
        };
        if !matches!(
            viewer.clipboard_policy,
            ClipboardPolicy::Bidirectional | ClipboardPolicy::ExplicitPullFromHost
        ) {
            self.show_window_toast(
                origin_window,
                WindowToast::error("当前策略不允许从远端拉取剪贴板", now),
            );
            return;
        }
        viewer.clipboard_tracker.arm_manual_pull(
            origin_window,
            ClipboardFormatKind::PlainText,
            now,
        );
        viewer.allow_next_clipboard_pull = true;
        if let Err(err) = viewer
            .remote
            .session
            .request_remote_clipboard(ClipboardFormatKind::PlainText)
        {
            viewer.clipboard_tracker.revoke_manual_pull();
            viewer.allow_next_clipboard_pull = false;
            viewer.remote.session.revoke_pending_clipboard_pull();
            self.show_window_toast(
                origin_window,
                WindowToast::error(format!("拉取远端剪贴板失败：{err}"), now),
            );
        } else {
            self.show_window_toast(
                origin_window,
                WindowToast::info("正在从远端取回纯文本剪贴板…", now),
            );
        }
    }

    fn execute_operator_action(&mut self, action: OperatorAction, origin_window: WindowInstance) {
        match action {
            OperatorAction::ReleaseCapture => self.explicit_release_capture(),
            OperatorAction::ToggleFullscreen => {
                if let WindowInstance::Satellite {
                    session,
                    display_id,
                    ..
                } = origin_window
                {
                    if let Some(viewer) = self.sessions.iter().find(|v| v.session_id == session) {
                        viewer.satellites.toggle_fullscreen(display_id);
                    }
                } else {
                    self.toggle_fullscreen();
                }
            }
            OperatorAction::ToggleMultiScreenProjection => self.toggle_active_satellite_windows(),
            OperatorAction::ToggleAudioMute => {
                for idx in self.routed_operator_target_indices() {
                    self.toggle_audio_mute_for_index(idx);
                }
            }
            OperatorAction::TogglePrivacyMode => {
                for idx in self.routed_operator_target_indices() {
                    if let Some(v) = self.sessions.get_mut(idx) {
                        request_privacy_mode(v);
                    }
                }
            }
            OperatorAction::ToggleBroadcast => self.toggle_broadcast_input(),
            OperatorAction::PullRemoteClipboard => {
                self.trigger_manual_pull_clipboard(origin_window, None);
            }
            OperatorAction::PushLocalClipboard => {
                self.push_local_clipboard_to_targets_from(origin_window, None);
            }
            OperatorAction::SelectDisplay(slot_num) => {
                let all_at_once = self.cfg.multi_screen_all_at_once;
                let session_ids: Vec<SessionId> =
                    self.sessions.iter().map(|v| v.session_id).collect();
                let target_idx = display_switch_target_index(&self.input_targets, &session_ids);
                let notice = target_idx.and_then(|idx| {
                    let viewer = self.sessions.get_mut(idx)?;
                    let topo = viewer.remote.session.topology()?;
                    let preferred = viewer.remote.preferred_display_ids(&topo);
                    let ordered = display_switch::ordered_preferred_ids(&topo, &preferred);
                    let target = display_switch::selection_for_slot(&ordered, slot_num)?;
                    apply_display_selection(viewer, target, all_at_once, false, Instant::now())
                });
                if let Some(message) = notice {
                    self.show_window_toast(
                        origin_window,
                        WindowToast::error(message, Instant::now()),
                    );
                }
            }
        }
    }

    fn handle_toast_action(&mut self, origin_window: WindowInstance, action: ToastAction) {
        match action {
            ToastAction::SendTextToHost { text } => {
                self.push_local_clipboard_to_targets_from(origin_window, Some(text));
            }
            ToastAction::PullRemoteClipboard { session } => {
                self.trigger_manual_pull_clipboard(origin_window, Some(session));
            }
        }
    }

    fn draw_window_toast(&mut self, ctx: &egui::Context, window: WindowInstance) {
        let now = Instant::now();
        if self
            .window_toasts
            .get(&window)
            .is_some_and(|t| now >= t.expires_at)
        {
            self.window_toasts.remove(&window);
            return;
        }
        let Some(toast) = self.window_toasts.get(&window).cloned() else {
            return;
        };
        let mut clicked_action = None;
        let mut dismiss = false;
        let salt = match window {
            WindowInstance::Main => ("toast_main", 0u64, 0u32, 0u64),
            WindowInstance::Satellite {
                session,
                display_id,
                lifecycle,
            } => ("toast_sat", session.0, display_id, lifecycle),
        };
        egui::Area::new(egui::Id::unique(salt))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -18.0))
            .movable(false)
            .interactable(true)
            .show(ctx, |ui| {
                let stroke_color = if toast.is_error {
                    theme::STATUS_ERR
                } else {
                    theme::BORDER_HOVER
                };
                egui::Frame::new()
                    .fill(theme::BG_ELEVATED)
                    .stroke(egui::Stroke::new(1.0, stroke_color))
                    .corner_radius(egui::CornerRadius::same(10))
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let color = if toast.is_error {
                                theme::STATUS_ERR
                            } else {
                                theme::TEXT_PRIMARY
                            };
                            ui.label(egui::RichText::new(&toast.text).color(color).size(12.5));
                            if let (Some(label), Some(action)) =
                                (&toast.action_label, toast.action.clone())
                                && ui.small_button(label).clicked()
                            {
                                clicked_action = Some(action);
                                dismiss = true;
                            }
                            if ui.small_button("✕").clicked() {
                                dismiss = true;
                            }
                        });
                    });
            });
        if dismiss {
            self.window_toasts.remove(&window);
        }
        if let Some(action) = clicked_action {
            self.handle_toast_action(window, action);
        }
    }

    /// Whether the fullscreen immersive remote layout (no persistent chrome) is active.
    /// Returns whether the active session is currently projecting its primary display in ROOT.
    fn root_projection_active(&self) -> bool {
        self.page == Page::Remote
            && self
                .sessions
                .get(self.active_session_idx)
                .is_some_and(|v| v.satellites_open && v.root_projected_display.is_some())
    }

    fn immersive_active(&self) -> bool {
        immersive_layout_active(
            self.fullscreen || self.root_projection_active(),
            self.page,
            self.sessions.len(),
        )
    }

    /// Saves the ROOT window geometry and applies `mode` across `root_monitor` and `secondaries`.
    fn enter_root_projection(
        &mut self,
        mode: ProjectionDisplayMode,
        root_monitor: LocalMonitorRect,
        secondary_targets: Vec<(u32, Option<usize>)>,
    ) {
        if self.saved_root_window_rect.is_none() {
            let saved = self.ctx.input(|i| {
                let vp = i.viewport();
                match (vp.outer_rect, vp.inner_rect) {
                    (Some(outer), Some(inner)) => Some((outer.min, inner.size())),
                    _ => None,
                }
            });
            self.saved_root_window_rect = saved;
        }
        self.pin_bar.reset();
        self.pin_bar_rect = None;
        self.fullscreen_sequencer.clear();
        match mode {
            ProjectionDisplayMode::NativeFullscreenSpaces => {
                if self.root_projection_borderless_applied {
                    self.ctx
                        .send_viewport_cmd(egui::ViewportCommand::Decorations(true));
                    self.root_projection_borderless_applied = false;
                }
                self.fullscreen_sequencer.enqueue_session(
                    secondary_targets,
                    Some(root_monitor.os_monitor_index),
                    Instant::now(),
                );
            }
            ProjectionDisplayMode::BorderlessSpan => {
                self.fullscreen = false;
                self.ctx
                    .send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                self.ctx
                    .send_viewport_cmd(egui::ViewportCommand::Decorations(false));
                self.ctx
                    .send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
                        root_monitor.work_left as f32,
                        root_monitor.work_top as f32,
                    )));
                self.ctx
                    .send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                        root_monitor.work_width() as f32,
                        root_monitor.work_height() as f32,
                    )));
                self.root_projection_borderless_applied = true;
            }
            ProjectionDisplayMode::WindowedMultiScreen => {
                self.fullscreen = false;
                self.ctx
                    .send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                if self.root_projection_borderless_applied {
                    self.ctx
                        .send_viewport_cmd(egui::ViewportCommand::Decorations(true));
                    if let Some((pos, size)) = self.saved_root_window_rect.take() {
                        self.ctx
                            .send_viewport_cmd(egui::ViewportCommand::OuterPosition(pos));
                        self.ctx
                            .send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
                    }
                    self.root_projection_borderless_applied = false;
                } else {
                    self.ctx
                        .send_viewport_cmd(egui::ViewportCommand::Decorations(true));
                }
            }
        }
    }

    /// Reapplies a changed [`ProjectionDisplayMode`] to an already active projection session.
    fn apply_projection_mode_change(&mut self, mode: ProjectionDisplayMode) {
        self.cfg.projection_display_mode = mode;
        self.draft.projection_display_mode = mode;
        self.save_config();
        self.last_local_monitors_poll = None;
        let Some(viewer) = self.sessions.get_mut(self.active_session_idx) else {
            return;
        };
        if !viewer.satellites_open {
            return;
        }
        viewer
            .satellites
            .set_borderless_fullscreen(mode != ProjectionDisplayMode::WindowedMultiScreen);
        viewer
            .satellites
            .apply_fullscreen_to_all(mode != ProjectionDisplayMode::WindowedMultiScreen);
        let Some((_, root_monitor)) = viewer.root_projected_display else {
            return;
        };
        let secondaries: Vec<(u32, Option<usize>)> = viewer
            .satellites
            .viewport_windows()
            .into_iter()
            .map(|win| {
                let x = win.monitor.work_left as f32;
                let y = win.monitor.work_top as f32;
                let w = win.monitor.work_width() as f32;
                let h = win.monitor.work_height() as f32;
                match mode {
                    ProjectionDisplayMode::NativeFullscreenSpaces => {
                        viewer.satellites.request_window_style(
                            win.display_id,
                            true,
                            true,
                            (x, y),
                            (w, h),
                        );
                    }
                    ProjectionDisplayMode::BorderlessSpan => {
                        viewer.satellites.request_fullscreen_action(
                            win.display_id,
                            ViewportFullscreenAction::Exit,
                        );
                        viewer.satellites.request_window_style(
                            win.display_id,
                            false,
                            false,
                            (x, y),
                            (w, h),
                        );
                    }
                    ProjectionDisplayMode::WindowedMultiScreen => {
                        viewer.satellites.request_fullscreen_action(
                            win.display_id,
                            ViewportFullscreenAction::Exit,
                        );
                        viewer.satellites.request_window_style(
                            win.display_id,
                            true,
                            true,
                            (x, y + 28.0),
                            (w, (h - 28.0).max(200.0)),
                        );
                    }
                }
                (win.display_id, win.monitor.os_monitor_index)
            })
            .collect();
        self.enter_root_projection(mode, root_monitor, secondaries);
    }

    /// Exits active multi-screen projection for the given session index (or active session),
    /// closing secondary viewports and restoring the ROOT cockpit window cleanly.
    fn exit_active_projection(&mut self, session_idx: Option<usize>) {
        let old_route = self.target_route();
        let old_focus = self.input_targets.focus_owner();
        let target_idx = session_idx.unwrap_or(self.active_session_idx);
        let had_projection = self
            .sessions
            .get(target_idx)
            .is_some_and(|v| v.satellites_open || v.root_projected_display.is_some());
        if had_projection {
            self.release_dispatched_input_targets();
        }
        let mut closed_session = None;
        if let Some(viewer) = self.sessions.get_mut(target_idx)
            && (viewer.satellites_open || viewer.root_projected_display.is_some())
        {
            for (_tid, _meta, slot) in viewer.remote.tracks.track_snapshots() {
                slot.set_rgba_sink(None);
            }
            viewer.satellites.close_all();
            viewer.clear_satellite_state();
            viewer.satellites_user_closed = true;
            closed_session = Some(viewer.session_id);
        }
        self.fullscreen_sequencer.clear();
        self.pin_bar.reset();
        self.pin_bar_rect = None;
        let restored_geometry =
            self.root_projection_borderless_applied || self.saved_root_window_rect.is_some();
        if self.fullscreen {
            self.fullscreen = false;
            self.ctx
                .send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        } else if had_projection {
            self.ctx
                .send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        if self.root_projection_borderless_applied {
            self.ctx
                .send_viewport_cmd(egui::ViewportCommand::Decorations(true));
            self.root_projection_borderless_applied = false;
        }
        if restored_geometry && let Some((pos, size)) = self.saved_root_window_rect.take() {
            self.ctx
                .send_viewport_cmd(egui::ViewportCommand::OuterPosition(pos));
            self.ctx
                .send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
        }
        if had_projection {
            self.ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            self.notify("已退出多屏投送，恢复主控台窗口", false);
        }
        if let Some(session_id) = closed_session {
            self.input_targets
                .clear_satellite_focus_for_session(session_id);
            self.release_after_target_change(old_route, old_focus);
        }
    }

    /// Synthesizes OS paste (`Ctrl+V` / `Cmd+V`) through the reliable paste coordinator without
    /// falling back to any stale clipboard cache.
    fn dispatch_pasted_texts(&mut self, _pasted_texts: Vec<String>) {
        self.trigger_smart_paste(WindowInstance::Main);
    }

    /// Switches the main eframe viewport into or out of native borderless fullscreen.
    ///
    /// Sends `ViewportCommand::Fullscreen` only when the state actually changes and resets the
    /// pin-bar gate so every entry starts with a hidden capsule.
    fn set_fullscreen(&mut self, fullscreen: bool) {
        if self.fullscreen == fullscreen {
            return;
        }
        self.fullscreen = fullscreen;
        self.pin_bar.reset();
        self.pin_bar_rect = None;
        self.ctx
            .send_viewport_cmd(egui::ViewportCommand::Fullscreen(fullscreen));
    }

    /// Toggles immersive fullscreen for the remote cockpit.
    ///
    /// Entering requires an active remote session; exiting is always allowed so the operator
    /// can never get trapped in fullscreen.
    fn toggle_fullscreen(&mut self) {
        if self.fullscreen {
            self.set_fullscreen(false);
        } else if self.page == Page::Remote && !self.sessions.is_empty() {
            self.set_fullscreen(true);
        } else {
            self.notify("请先连接并进入远程桌面会话，再开启全屏", true);
        }
    }

    /// Toggles audio output for one viewer and sends the updated `AudioConfig`.
    ///
    /// Unmuting drains the receive-side backlog through the PTS high-water mark before
    /// playback resumes, so backlogged old packets are discarded instead of played in order.
    fn toggle_audio_mute_for_index(&mut self, idx: usize) {
        if let Some(v) = self.sessions.get_mut(idx) {
            let enabled = !v.audio_enabled;
            set_viewer_audio_enabled(v, enabled);
            let _ = v.remote.session.send_control(ControlMessage::AudioConfig {
                enabled,
                codec: AudioCodec::PcmI16Lossless,
                sample_rate_hz: 48_000,
                channels: 2,
            });
            // Recompute net video bitrate budget so muting immediately reallocates 1.66 Mbps PCM
            // headroom back to video (and unmuting reserves it back).
            v.remote.refresh_bandwidth_control(&self.cfg, enabled, true);
        }
    }

    /// Toggles audio output for the active tab (local toolbar control).
    fn toggle_active_audio_mute(&mut self) {
        self.toggle_audio_mute_for_index(self.active_session_idx);
    }

    /// Resolves the connected session indices reached by a remote-side operator shortcut
    /// through the focus- and readiness-gated route.
    ///
    /// `target_route()` is `Paused` while the focused satellite has not presented a frame for
    /// its current generation, so these shortcuts never fall back to the active tab and never
    /// bypass the satellite input gate.
    fn routed_operator_target_indices(&self) -> Vec<usize> {
        let states = self.session_states();
        let session_ids: Vec<SessionId> = self.sessions.iter().map(|v| v.session_id).collect();
        target_control_indices(&states, self.target_route(), &session_ids, false, |_| false)
    }

    /// Toggles host privacy mode for the active session.
    fn toggle_active_privacy_mode(&mut self) {
        if let Some(v) = self.sessions.get_mut(self.active_session_idx) {
            request_privacy_mode(v);
        }
    }

    /// Disconnects and removes the session at `idx`.
    ///
    /// Releases held inputs and modifiers on the removed session (including satellite-window
    /// input that did not set `captured`), drops the viewer (which stops its audio player and
    /// satellite windows) and keeps the active tab on the same stable session when an earlier
    /// session was removed. Leaving the last session switches the remote page back to the
    /// devices page.
    fn disconnect_session(&mut self, idx: usize) {
        if idx >= self.sessions.len() {
            return;
        }
        let removed_id = self.sessions[idx].session_id;
        let was_active = self.input_targets.active() == Some(removed_id);
        let was_focused = matches!(
            self.input_targets.focus_owner(),
            Some(FocusOwner::Satellite { session, .. }) if session == removed_id
        );
        let mut viewer = self.sessions.remove(idx);
        release_viewer_input(&mut viewer, was_active || was_focused);
        viewer.remote.session.disconnect();
        drop(viewer);
        self.input_dispatch_targets.remove(&removed_id);
        self.paste_coordinator.remove_session(removed_id);
        self.window_toasts.retain(|win, _| {
            !matches!(win, WindowInstance::Satellite { session, .. } if *session == removed_id)
        });
        if self
            .active_drag
            .as_ref()
            .is_some_and(|d| d.session == removed_id)
        {
            self.active_drag = None;
        }
        if was_active || was_focused {
            self.mac_keymap.reset();
        }

        let new_active = self.input_targets.remove_session(removed_id);
        if self.sessions.is_empty() {
            self.active_session_idx = 0;
            // Keep the remote page reachable while retained recovery entries exist so the
            // operator can still retry or dismiss them after the last session closes.
            if self.page == Page::Remote
                && self.connection_recoveries.is_empty()
                && self.connecting.is_none()
            {
                self.page = Page::Devices;
            }
            // Never leave the operator inside a chrome-less fullscreen or borderless projection.
            self.fullscreen_sequencer.clear();
            if self.root_projection_borderless_applied {
                self.ctx
                    .send_viewport_cmd(egui::ViewportCommand::Decorations(true));
                self.root_projection_borderless_applied = false;
            }
            if let Some((pos, size)) = self.saved_root_window_rect.take() {
                self.ctx
                    .send_viewport_cmd(egui::ViewportCommand::OuterPosition(pos));
                self.ctx
                    .send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
            }
            self.set_fullscreen(false);
        } else {
            self.active_session_idx = new_active
                .and_then(|id| self.sessions.iter().position(|v| v.session_id == id))
                .unwrap_or_else(|| idx.min(self.sessions.len() - 1));
        }
    }

    /// Releases captured modifiers and disconnects every session, returning to the devices page.
    fn disconnect_all(&mut self) {
        self.release_captured_modifiers();
        for viewer in self.sessions.drain(..) {
            viewer.remote.session.disconnect();
        }
        self.input_targets.clear_sessions();
        self.input_dispatch_targets.clear();
        for sid in self.window_toasts.keys().copied().collect::<Vec<_>>() {
            let _ = sid;
        }
        self.window_toasts.clear();
        self.mac_keymap.reset();
        self.active_drag = None;
        self.paste_coordinator = ReliablePasteCoordinator::new();
        self.session_popover = None;
        self.menu_dismiss.clear();
        self.active_session_idx = 0;
        if self.page == Page::Remote
            && self.connection_recoveries.is_empty()
            && self.connecting.is_none()
        {
            self.page = Page::Devices;
        }
        self.fullscreen_sequencer.clear();
        if self.root_projection_borderless_applied {
            self.ctx
                .send_viewport_cmd(egui::ViewportCommand::Decorations(true));
            self.root_projection_borderless_applied = false;
        }
        if let Some((pos, size)) = self.saved_root_window_rect.take() {
            self.ctx
                .send_viewport_cmd(egui::ViewportCommand::OuterPosition(pos));
            self.ctx
                .send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
        }
        self.set_fullscreen(false);
    }

    /// Returns whether the focused satellite window belongs to a connected session and has
    /// presented a frame for its current window and track generation.
    fn satellite_stream_ready(&self, session_id: SessionId, display_id: u32) -> bool {
        let Some(viewer) = self.sessions.iter().find(|v| v.session_id == session_id) else {
            return false;
        };
        if viewer.remote.session.stats().state != SessionConnectionState::Connected {
            return false;
        }
        let Some(generation) = viewer.satellites.window_generation(display_id) else {
            return false;
        };
        viewer.satellites_open && satellite_input_ready(viewer, display_id, generation)
    }

    /// Resolves the current input destination from explicit capture intent, menu-pause state,
    /// focus ownership, broadcast flag, and surface readiness.
    fn target_route(&self) -> InputRoute {
        if self.has_modal_open()
            || self.session_popover.is_some()
            || self.input_targets.is_menu_paused()
        {
            return InputRoute::Paused;
        }
        self.input_targets
            .resolve_captured_route(self.broadcast_input, |target| {
                self.is_control_target_ready(target)
            })
    }

    /// Returns whether the low-level system-chord grabber may capture local input.
    ///
    /// Opening a satellite window never implies capture; grabbing requires explicit capture on a
    /// ready surface with no local menu open.
    fn should_grab(&self) -> bool {
        self.page == Page::Remote
            && self.input_targets.is_captured()
            && !self.input_targets.is_menu_paused()
            && self.target_route() != InputRoute::Paused
            && self.sessions.iter().any(|v| {
                matches!(
                    v.remote.session.stats().state,
                    SessionConnectionState::Connected
                )
            })
    }

    /// Synchronizes the low-level chord grabber with [`Self::should_grab`].
    fn sync_chord_grab_enabled(&self) {
        if let Some(grabber) = &self.chord_grabber {
            let should_grab = self.should_grab();
            if grabber.is_grab_enabled() != should_grab {
                grabber.set_grab_enabled(should_grab);
            }
        }
    }

    /// Returns the `(active_idx, broadcast)` pair expected by `dispatch_input_to_sinks` for the
    /// current route; `None` means control is paused and nothing may be sent.
    fn input_dispatch_target(&self) -> Option<(usize, bool)> {
        let route = self.target_route();
        match route {
            InputRoute::Paused => None,
            InputRoute::Broadcast => Some((0, true)),
            InputRoute::Single(_) => {
                let ids: Vec<SessionId> = self.sessions.iter().map(|v| v.session_id).collect();
                route
                    .target_indices(&ids)
                    .first()
                    .copied()
                    .map(|idx| (idx, false))
            }
        }
    }

    /// Release the previous scope without dropping main-window pointer capture.
    fn toggle_broadcast_input(&mut self) {
        let targets = self
            .input_targets
            .toggle_broadcast(&mut self.broadcast_input);
        for viewer in &mut self.sessions {
            if targets == ReleaseTargets::All || targets == ReleaseTargets::One(viewer.session_id) {
                release_viewer_holds(viewer, true);
            }
        }
        self.input_dispatch_targets.clear();
    }

    fn dispatch_coalesced_input_batch(
        &mut self,
        active_idx: usize,
        broadcast: bool,
        batch: &[InputEvent],
    ) {
        let (head, tail_move) = split_coalesced_input_tail(batch);
        if !head.is_empty() {
            self.dispatch_input_batch(active_idx, broadcast, &head);
        }
        if !tail_move.is_empty() {
            self.dispatch_input_batch(active_idx, broadcast, &tail_move);
        }
    }

    fn dispatch_input_batch(&mut self, active_idx: usize, broadcast: bool, batch: &[InputEvent]) {
        let focused_satellite = self.input_targets.focused_satellite();
        let states = self.session_states();
        let paused: Vec<bool> = self
            .sessions
            .iter()
            .map(|viewer| viewer.display_switch.is_input_paused())
            .collect();
        let mut dispatched_ids: Vec<SessionId> = Vec::new();
        dispatch_input_to_connected_sinks(
            &states,
            active_idx,
            broadcast,
            batch,
            |idx| paused.get(idx).copied().unwrap_or(false),
            |idx, batch| {
                let viewer = &mut self.sessions[idx];
                let delivered_id = viewer.session_id;
                let dispatched_gate = focused_satellite.and_then(|(session, display_id)| {
                    if session != viewer.session_id {
                        return None;
                    }
                    let generation = viewer.satellites.window_generation(display_id)?;
                    (viewer.satellites_open
                        && satellite_input_ready(viewer, display_id, generation))
                    .then_some((display_id, generation))
                });
                record_ready_input_dispatch(&mut viewer.satellite_input_gate, dispatched_gate);
                viewer.held_inputs.observe_batch(batch);
                match viewer.remote.session.send_input_batch(batch.to_vec()) {
                    Ok(()) => dispatched_ids.push(delivered_id),
                    Err(err) => warn!(session_idx = idx, "input not sent: {err}"),
                }
            },
        );
        for id in dispatched_ids {
            self.input_dispatch_targets.insert(id);
        }
    }

    /// Releases held input on every session that actually received a routed input batch.
    ///
    /// The dispatch set is saved independently of the current route, so closing or replacing
    /// targets can release exactly the sessions that may hold remote presses even after the
    /// input gate has disappeared, without re-deriving a stale route.
    fn release_dispatched_input_targets(&mut self) {
        let targets = std::mem::take(&mut self.input_dispatch_targets);
        for id in targets {
            if let Some(viewer) = self.sessions.iter_mut().find(|v| v.session_id == id) {
                release_viewer_input(viewer, true);
            }
        }
    }

    /// Processes only cleanup events from a grabber tick that ended with the hook disabled.
    fn dispatch_disabled_grabber_cleanup(
        &mut self,
        events: impl IntoIterator<Item = GrabbedEvent>,
    ) {
        let mut pending: Vec<InputEvent> = Vec::new();
        for event in filter_grabbed_events_for_disabled_grabber(events) {
            match event {
                GrabbedEvent::RemoteKey {
                    scancode,
                    vk_code,
                    pressed,
                    is_extended,
                } => pending.push(InputEvent::KeyboardKey {
                    scancode,
                    vk_code,
                    pressed,
                    is_extended,
                }),
                GrabbedEvent::OperatorAction(OperatorHotkeyAction::ReleaseCapture) => {
                    if !pending.is_empty() {
                        self.send_cleanup_key_releases(&pending);
                        pending.clear();
                    }
                    self.release_captured_modifiers();
                }
                _ => {}
            }
        }
        if !pending.is_empty() {
            self.send_cleanup_key_releases(&pending);
        }
    }

    /// Sends key-up cleanup events to every session that actually received routed input,
    /// bypassing the paused-route filter because releases must always remain deliverable.
    fn send_cleanup_key_releases(&mut self, batch: &[InputEvent]) {
        if batch.is_empty() {
            return;
        }
        let targets = self.input_dispatch_targets.clone();
        for idx in 0..self.sessions.len() {
            let viewer = &mut self.sessions[idx];
            if !targets.contains(&viewer.session_id) {
                continue;
            }
            if viewer.remote.session.stats().state != SessionConnectionState::Connected {
                continue;
            }
            viewer.held_inputs.observe_batch(batch);
            if let Err(err) = viewer.remote.session.send_input_batch(batch.to_vec()) {
                warn!(session_idx = idx, "cleanup input not sent: {err}");
            }
        }
    }

    /// Returns the current connection state of every session in tab order.
    fn session_states(&self) -> Vec<SessionConnectionState> {
        self.sessions
            .iter()
            .map(|viewer| viewer.remote.session.stats().state)
            .collect()
    }

    /// Keeps `active_session_idx` aligned with the stable active session identifier.
    fn sync_active_session_idx(&mut self) {
        if let Some(active_id) = self.input_targets.active()
            && let Some(idx) = self.sessions.iter().position(|v| v.session_id == active_id)
        {
            self.active_session_idx = idx;
            return;
        }
        if self.sessions.is_empty() {
            self.active_session_idx = 0;
            return;
        }
        let idx = self.active_session_idx.min(self.sessions.len() - 1);
        self.active_session_idx = idx;
        let id = self.sessions[idx].session_id;
        self.input_targets.set_active(id);
    }

    /// Releases the previous input target(s) after a selection or focus transition.
    fn release_after_target_change(
        &mut self,
        old_route: InputRoute,
        old_focus: Option<FocusOwner>,
    ) {
        let new_route = self.target_route();
        let new_focus = self.input_targets.focus_owner();
        match release_targets(old_route, new_route, old_focus != new_focus) {
            ReleaseTargets::None => {}
            ReleaseTargets::One(id) => {
                if let Some(viewer) = self.sessions.iter_mut().find(|v| v.session_id == id) {
                    if should_preserve_intra_session_drag(
                        old_route,
                        new_route,
                        viewer.held_inputs.held_button_count(),
                    ) {
                        return;
                    }
                    release_viewer_input(viewer, true);
                }
            }
            ReleaseTargets::All => {
                for viewer in &mut self.sessions {
                    release_viewer_input(viewer, true);
                }
            }
        }
    }

    /// Clears cached satellite input gates whose owner no longer matches current focus so a
    /// same-frame switch from a satellite back to the main window never triggers a spurious
    /// gate-change release that interrupts a drag.
    fn sync_stale_satellite_input_gates(&mut self) {
        let focused = self.input_targets.focused_satellite();
        for viewer in &mut self.sessions {
            sync_viewer_satellite_gate_for_focus(
                focused,
                viewer.session_id,
                &mut viewer.satellite_input_gate,
            );
        }
    }

    /// Updates main-window focus attribution and releases any previous target when it moves,
    /// preserving capture across an active intra-session cross-viewport drag.
    fn handle_main_focus_change(&mut self, focused: bool) {
        let old_route = self.target_route();
        let old_focus = self.input_targets.focus_owner();
        let drag_sid = self.active_drag.as_ref().map(|d| d.session);
        self.input_targets
            .on_main_focus_with_drag(focused, drag_sid);
        if !focused && self.input_targets.focus_owner().is_none() {
            self.mac_keymap.reset();
            self.active_drag = None;
        }
        self.release_after_target_change(old_route, old_focus);
        self.sync_stale_satellite_input_gates();
    }

    /// Updates satellite-window focus attribution without lifecycle tag (compat wrapper).
    #[allow(dead_code)]
    fn apply_satellite_focus_change(
        &mut self,
        session_id: SessionId,
        display_id: u32,
        focused: bool,
    ) {
        let lifecycle = self
            .sessions
            .iter()
            .find(|v| v.session_id == session_id)
            .and_then(|v| v.satellites.window_lifecycle(display_id))
            .unwrap_or(0);
        self.apply_satellite_focus_change_with_lifecycle(
            session_id, display_id, lifecycle, focused,
        );
    }

    /// Updates satellite-window focus attribution tagged with window lifecycle so late blurs from
    /// destroyed instances cannot drop a rebuilt window's focus or interrupt an intra-session drag.
    fn apply_satellite_focus_change_with_lifecycle(
        &mut self,
        session_id: SessionId,
        display_id: u32,
        lifecycle: u64,
        focused: bool,
    ) {
        let old_route = self.target_route();
        let old_focus = self.input_targets.focus_owner();
        let drag_sid = self.active_drag.as_ref().map(|d| d.session);
        self.input_targets
            .on_satellite_focus_with_drag(session_id, display_id, lifecycle, focused, drag_sid);
        if !focused && self.input_targets.focus_owner().is_none() {
            self.mac_keymap.reset();
            self.active_drag = None;
        }
        self.release_after_target_change(old_route, old_focus);
        self.sync_stale_satellite_input_gates();
    }

    /// Sends a control message to the focused session, or broadcasts across ALL connected
    /// sessions when `self.broadcast_input` is active. Paused focus attribution sends nothing.
    ///
    /// Remote power-class commands (shutdown, reboot, sleep, hibernate, lock and SAS) skip any
    /// session whose display switch is still pausing input, so they never race the transition.
    /// Send errors are ignored because a session that has stopped accepting messages is detected
    /// and dropped on a later `poll` pass.
    fn send_target_control(&self, msg: ControlMessage) {
        let states = self.session_states();
        let session_ids: Vec<SessionId> = self.sessions.iter().map(|v| v.session_id).collect();
        let skip_paused = matches!(&msg, ControlMessage::Power(_));
        let targets = target_control_indices(
            &states,
            self.target_route(),
            &session_ids,
            skip_paused,
            |idx| {
                self.sessions
                    .get(idx)
                    .is_some_and(|viewer| viewer.display_switch.is_input_paused())
            },
        );
        for idx in targets {
            let _ = self.sessions[idx].remote.session.send_control(msg.clone());
        }
    }

    /// Dispatches a system chord through the pause-filtered input dispatch layer across the
    /// active session (or every session in Broadcast Mode), keeping release events deliverable
    /// while a target's display switch is pending.
    fn trigger_system_chord(&mut self, chord: SystemChord) {
        let batch = build_system_chord_events(chord);
        if let Some((active_idx, broadcast)) = self.input_dispatch_target() {
            self.dispatch_input_batch(active_idx, broadcast, &batch);
        }
    }

    /// Builds per-target clipboard adapters for connected sessions in tab order, retaining each
    /// target's session index for paste-key routing.
    fn clipboard_targets(&self) -> Vec<SessionClipboardTarget<'_>> {
        let states = self.session_states();
        connected_session_indices(&states)
            .into_iter()
            .filter_map(|idx| {
                let viewer = self.sessions.get(idx)?;
                Some(SessionClipboardTarget {
                    session_idx: idx,
                    policy: viewer.clipboard_policy,
                    display_switch_paused: viewer.display_switch.is_input_paused(),
                    session: &viewer.remote.session,
                })
            })
            .collect()
    }

    /// Resolves which connected sessions receive a manual local clipboard push or paste.
    ///
    /// Broadcast mode targets every connected session; otherwise only the focused session
    /// (focused satellite window or the active tab), and nothing while focus is unknown.
    fn clipboard_scope(&self) -> ClipboardDispatchScope {
        let states = self.session_states();
        match self.target_route() {
            InputRoute::Paused => ClipboardDispatchScope::None,
            InputRoute::Broadcast => ClipboardDispatchScope::All,
            InputRoute::Single(id) => self
                .sessions
                .iter()
                .enumerate()
                .filter(|(idx, _)| {
                    states.get(*idx).copied() == Some(SessionConnectionState::Connected)
                })
                .position(|(_, viewer)| viewer.session_id == id)
                .map_or(ClipboardDispatchScope::None, ClipboardDispatchScope::Active),
        }
    }

    /// Returns whether at least one connected session inside `scope` may receive a manual
    /// local-clipboard push (its policy is not `Off`).
    ///
    /// The toolbar button uses this so a broadcast push is not hidden behind an `Off` active tab
    /// while other sessions are still allowed; per-target policy is enforced again on dispatch.
    fn clipboard_push_has_allowed_target(&self, scope: ClipboardDispatchScope) -> bool {
        let states = self.session_states();
        let connected = connected_session_indices(&states);
        match scope {
            ClipboardDispatchScope::All => connected.iter().any(|idx| {
                self.sessions
                    .get(*idx)
                    .is_some_and(|v| v.clipboard_policy != ClipboardPolicy::Disabled)
            }),
            ClipboardDispatchScope::Active(idx) => connected
                .get(idx)
                .and_then(|session_idx| self.sessions.get(*session_idx))
                .is_some_and(|v| v.clipboard_policy != ClipboardPolicy::Disabled),
            ClipboardDispatchScope::None => false,
        }
    }

    /// Pushes the local OS clipboard to the active session (or all sessions in Broadcast Mode).
    /// Plain text is strictly read via `local_clipboard` with no stale cache fallback.
    fn push_local_clipboard_to_targets(&mut self) {
        self.push_local_clipboard_to_targets_from(WindowInstance::Main, None);
    }

    fn push_local_clipboard_to_targets_from(
        &mut self,
        origin_window: WindowInstance,
        explicit_text: Option<String>,
    ) {
        let now = Instant::now();
        if !self
            .session_states()
            .contains(&SessionConnectionState::Connected)
        {
            self.show_window_toast(
                origin_window,
                WindowToast::error("当前没有已连接的远程会话", now),
            );
            return;
        }
        let connected_ids: Vec<SessionId> = self.sessions.iter().map(|v| v.session_id).collect();
        let scope = if self.input_targets.is_menu_paused() {
            let cmd = self
                .input_targets
                .menu_command_target(self.broadcast_input, &connected_ids);
            if cmd.broadcast {
                ClipboardDispatchScope::All
            } else if let Some(sid) = cmd.primary_session {
                let states = self.session_states();
                self.sessions
                    .iter()
                    .enumerate()
                    .filter(|(idx, _)| {
                        states.get(*idx).copied() == Some(SessionConnectionState::Connected)
                    })
                    .position(|(_, viewer)| viewer.session_id == sid)
                    .map_or(ClipboardDispatchScope::None, ClipboardDispatchScope::Active)
            } else {
                ClipboardDispatchScope::None
            }
        } else {
            self.clipboard_scope()
        };
        if !self.clipboard_push_has_allowed_target(scope) {
            self.show_window_toast(
                origin_window,
                WindowToast::error("当前剪贴板策略为 Off，已阻止发送剪贴板", now),
            );
            return;
        }

        let payload = if let Some(text) = explicit_text {
            match validate_plain_text(text) {
                Ok(ok) => ClipboardPayload::PlainText(normalize_for_windows(&ok)),
                Err(err) => {
                    self.show_window_toast(
                        origin_window,
                        WindowToast::error(err.user_message(), now),
                    );
                    return;
                }
            }
        } else {
            #[cfg(windows)]
            let non_text = self
                .os_clipboard
                .read_format(ClipboardFormatKind::ImagePng)
                .ok()
                .flatten()
                .or_else(|| {
                    self.os_clipboard
                        .read_format(ClipboardFormatKind::Html)
                        .ok()
                        .flatten()
                });
            #[cfg(not(windows))]
            let non_text: Option<ClipboardPayload> = None;

            match non_text {
                Some(p) => p,
                None => match self.local_clipboard.read_plain_text() {
                    Ok(text) => ClipboardPayload::PlainText(normalize_for_windows(&text)),
                    Err(err) => {
                        self.show_window_toast(
                            origin_window,
                            WindowToast::error(err.user_message(), now),
                        );
                        return;
                    }
                },
            }
        };
        let result = {
            let targets = self.clipboard_targets();
            dispatch_local_clipboard(&targets, scope, ClipboardOrigin::ManualPush, &payload)
        };
        let (message, is_error) = format_push_notice(&result);
        if is_error {
            self.show_window_toast(origin_window, WindowToast::error(message, now));
        } else {
            self.show_window_toast(origin_window, WindowToast::info(message, now));
        }
    }

    /// Opens or closes satellite windows for the active session on Windows (native D3D11) and
    /// macOS/other platforms (shared-texture egui viewports).
    fn toggle_active_satellite_windows(&mut self) {
        // Save the pre-close route/focus and release every session that actually received
        // routed input before closing windows or clearing the gate: after `close_all` and
        // `clear_satellite_state` the old route can no longer be derived (it would be Paused).
        let old_route = self.target_route();
        let old_focus = self.input_targets.focus_owner();
        let session_ids: Vec<SessionId> = self.sessions.iter().map(|v| v.session_id).collect();
        let target_idx = display_switch_target_index(&self.input_targets, &session_ids)
            .unwrap_or(self.active_session_idx);
        let closing = self
            .sessions
            .get(target_idx)
            .is_some_and(|viewer| viewer.satellites_open);
        if closing {
            self.exit_active_projection(Some(target_idx));
            return;
        }
        let Some(viewer) = self.sessions.get_mut(target_idx) else {
            return;
        };
        if viewer.remote.session.topology().is_none() {
            self.notify("尚未收到远端多屏拓扑，请稍候重试", true);
            return;
        }
        // Reopening projection explicitly clears any manual-close suppression.
        viewer.satellites_user_closed = false;
        viewer.satellite_closed_displays.clear();
        let mode = self.cfg.projection_display_mode;
        viewer
            .satellites
            .set_borderless_fullscreen(mode != ProjectionDisplayMode::WindowedMultiScreen);
        match sync_satellite_windows(viewer) {
            Ok(0) => {
                viewer.satellites_open = false;
                viewer.root_projected_display = None;
                self.notify("当前没有已订阅且正在解码的显示器，未开启多屏投送", true);
            }
            Ok(count) => {
                viewer.satellites_open = true;
                viewer
                    .satellites
                    .apply_fullscreen_to_all(mode != ProjectionDisplayMode::WindowedMultiScreen);
                let root_monitor = viewer.root_projected_display.map(|(_, m)| m);
                let secondaries: Vec<(u32, Option<usize>)> = viewer
                    .satellites
                    .viewport_windows()
                    .into_iter()
                    .map(|win| (win.display_id, win.monitor.os_monitor_index))
                    .collect();
                if let Some(root_mon) = root_monitor {
                    self.enter_root_projection(mode, root_mon, secondaries);
                }
                self.notify(
                    format!(
                        "已开启 {count} 屏纯净投送（{}）。悬停任意屏幕顶部中央 180ms 可唤出连接条，按 Ctrl+Alt+Shift+W 可一键退出。",
                        mode.label()
                    ),
                    false,
                );
            }
            Err(err) => {
                let active = viewer.satellites.active_display_ids();
                let has_root = viewer.root_projected_display.is_some();
                if active.is_empty() && !has_root {
                    viewer.clear_satellite_state();
                } else {
                    viewer.satellites_open = true;
                }
                self.notify(format!("开启多屏投送失败：{err}"), true);
            }
        }
        let _ = (old_route, old_focus);
    }

    /// Match the active session or, in broadcast mode, each host with its own saved profile.
    ///
    /// Reports submitted sessions, legacy-protocol sessions (zero request id returned) and any
    /// per-session failures as notices.
    fn match_client_native_resolution(&mut self) {
        let mut submitted = 0usize;
        let mut legacy = 0usize;
        let mut errors = Vec::new();
        for (idx, viewer) in self.sessions.iter().enumerate() {
            if !self.broadcast_input && idx != self.active_session_idx {
                continue;
            }
            let profile = self
                .cfg
                .display_profile(&viewer.remote.display_profile_key());
            match viewer.remote.reconcile_local_displays(&profile) {
                Ok((0, _)) => legacy += 1,
                Ok(_) => submitted += 1,
                Err(err) => errors.push(format!("{}：{err}", viewer.label)),
            }
        }
        if submitted > 0 {
            self.notify(
                format!("已向 {submitted} 个会话提交投射设置，等待逐屏回执"),
                false,
            );
        }
        if legacy > 0 {
            self.notify(
                format!(
                    "{legacy} 个会话使用旧版显示匹配协议；保留各屏模式，但无布局字段和逐屏回执"
                ),
                false,
            );
        }
        if !errors.is_empty() {
            self.notify(format!("显示映射请求失败：{}", errors.join("；")), true);
        }
    }

    /// Converts a completed worker connection into exactly one result event.
    fn worker_event_from_connect_result(
        result: Result<ViewerSession, String>,
        audio_player: Arc<AudioPlayer>,
        label: String,
        route: String,
        request: ConnectRequest,
        key: RecoveryKey,
        pin_target: Option<ManualPinTarget>,
    ) -> WorkerEvent {
        match result {
            Ok(remote) => WorkerEvent::Connected {
                remote,
                audio_player,
                label,
                route,
                key,
                pin_target,
            },
            Err(error) => WorkerEvent::Failed {
                error,
                request,
                key,
            },
        }
    }

    /// Clears UI state owned by one failed connection attempt.
    fn clear_failed_attempt_state(
        connecting: &mut Option<ConnectingAttempt>,
        pending_pins: &mut PendingPinAttempts,
        key: &RecoveryKey,
    ) {
        *connecting = None;
        pending_pins.clear(key.attempt_id);
    }

    /// Returns whether a successful attempt replaces an old terminal session for the same target.
    fn should_close_replaced_session(
        session_target: &PeerTarget,
        connected_target: &PeerTarget,
        recovery_phase: ConnectionPhase,
        session_state: SessionConnectionState,
    ) -> bool {
        session_target == connected_target
            && (recovery_phase == ConnectionPhase::Disconnected
                || matches!(
                    session_state,
                    SessionConnectionState::Disconnected | SessionConnectionState::Failed
                ))
    }

    /// Drains worker results, refreshes peers and keeps every active remote session & track current.
    ///
    /// Runs once per UI frame from `eframe::App::ui`. It also syncs the low-level chord grabber,
    /// dispatches grabbed keys and operator hotkey actions, polls the Windows clipboard, enforces
    /// per-session clipboard policy, feeds audio packets, uploads decoded video textures and
    /// retains failed sessions for diagnostics and bounded/manual recovery.
    fn poll(&mut self) {
        while let Ok(event) = self.evt_rx.try_recv() {
            match event {
                WorkerEvent::Connected {
                    remote,
                    audio_player,
                    label,
                    route,
                    key,
                    pin_target,
                } => {
                    self.connecting = None;
                    // A successful attempt supersedes every retained recovery entry for the same
                    // target, while other targets keep their independent recovery states.
                    self.connection_recoveries
                        .retain(|entry_key, _| entry_key.target != key.target);
                    // A fresh success also supersedes terminal viewers for the same target. Close
                    // them before inserting the new viewer so their old retry cannot create a
                    // duplicate; healthy same-target multi-sessions and other targets stay intact.
                    let replaced_sessions: Vec<usize> = self
                        .sessions
                        .iter()
                        .enumerate()
                        .filter_map(|(idx, viewer)| {
                            Self::should_close_replaced_session(
                                &viewer.recovery_key.target,
                                &key.target,
                                viewer.remote.recovery.phase(),
                                viewer.remote.session.stats().state,
                            )
                            .then_some(idx)
                        })
                        .collect();
                    for idx in replaced_sessions.into_iter().rev() {
                        self.disconnect_session(idx);
                    }
                    // TOFU: persist the first negotiated host key for this manual peer before
                    // the session is moved into the viewer list (failure only shows a notice).
                    self.pin_manual_peer_if_first_connect(&key, pin_target.as_ref(), &remote);
                    let topology = remote.session.topology();
                    let initial_single_id = topology
                        .as_ref()
                        .and_then(display_switch::initial_single_display)
                        .unwrap_or(0);
                    let initial_layout = if self.cfg.multi_screen_all_at_once {
                        MonitorLayoutMode::AllScreensWall
                    } else {
                        MonitorLayoutMode::SingleDisplay(initial_single_id)
                    };
                    let initial_display_ids = topology
                        .as_ref()
                        .map(|topo| {
                            let preferred = remote.preferred_display_ids(topo);
                            display_switch::ordered_preferred_ids(topo, &preferred)
                        })
                        .unwrap_or_default();
                    let primary_surface = u64::from(initial_single_id);

                    self.release_captured_modifiers();
                    let session_id = SessionId(self.next_session_id);
                    self.next_session_id = self.next_session_id.saturating_add(1);
                    audio_player.set_muted(!self.cfg.audio_enabled);
                    // Known limitation: the satellite event channel stays unbounded so reliable
                    // releases, focus and close events are never dropped under a burst (dropping
                    // a release could stick a remote key and dropping a close could leak focus).
                    // The window threads only emit on input/focus/window transitions and every
                    // tick drains all queued events, so the queue cannot grow without bound in
                    // steady state; a stuck UI thread with continuous input is the residual risk.
                    let profile_key = remote.display_profile_key();
                    let launch_mode = self.cfg.effective_launch_mode(&profile_key);
                    let attempt_id = key.attempt_id;
                    let pending_storage_key = self.pending_attempt_storage_keys.remove(&attempt_id);
                    if let Some(commit) = self.pending_credential_commits.remove(&attempt_id) {
                        match commit {
                            CredentialCommitOnSuccess::SavePassword {
                                storage_key,
                                password,
                            } => {
                                self.cfg.set_saved_password(&storage_key, password);
                                self.save_config();
                            }
                            CredentialCommitOnSuccess::MarkPasswordless { storage_key } => {
                                self.cfg.mark_device_passwordless(&storage_key, true);
                                self.save_config();
                            }
                        }
                    }
                    let _ = pending_storage_key;
                    let (sat_tx, sat_rx) = std_mpsc::channel();
                    let mut satellites = SatelliteWindowManager::new(sat_tx);
                    let wake_ctx = self.ctx.clone();
                    satellites.set_event_waker(Arc::new(move || wake_ctx.request_repaint()));
                    satellites.set_borderless_fullscreen(
                        self.cfg.projection_display_mode
                            != ProjectionDisplayMode::WindowedMultiScreen,
                    );
                    self.sessions.push(Viewer {
                        session_id,
                        recovery_key: key,
                        remote,
                        cursor_texture: None,
                        hw_cursor_cache: cursor_cache::CursorShapeFifo::default(),
                        label,
                        route,
                        track_textures: BTreeMap::new(),
                        #[cfg(target_os = "macos")]
                        track_gpu_frames: BTreeMap::new(),
                        track_bindings: BTreeMap::new(),
                        track_sizes: BTreeMap::new(),
                        track_rects: BTreeMap::new(),
                        layout_mode: initial_layout,
                        display_switch: display_switch::DisplaySwitchState::new(
                            selection_from_layout(initial_layout),
                        ),
                        scale_mode: ScaleMode::FitWindow,
                        captured: false,
                        pointer: PointerTracker::default(),
                        held_inputs: HeldInputTracker::new(),
                        audio_player,
                        satellites,
                        satellites_rx: sat_rx,
                        satellites_open: false,
                        satellites_user_closed: false,
                        satellite_pointers: BTreeMap::new(),
                        satellite_focus_seen: BTreeMap::new(),
                        satellite_track_displays: Vec::new(),
                        satellite_track_bindings: Vec::new(),
                        satellite_closed_displays: BTreeSet::new(),
                        root_projected_display: None,
                        satellite_pin_bars: BTreeMap::new(),
                        satellite_pin_bar_rects: BTreeMap::new(),
                        satellite_image_rects: BTreeMap::new(),
                        satellite_input_watermarks: BTreeMap::new(),
                        satellite_input_gate: None,
                        satellite_pointer_down: BTreeSet::new(),
                        main_viewport_inner_origin: None,
                        satellite_viewport_origins: BTreeMap::new(),
                        global_surface_rects: BTreeMap::new(),
                        satellite_sync_backoff: SatelliteSyncBackoff::default(),
                        satellite_sink_tracks: BTreeSet::new(),
                        last_cursor_key_sent: None,
                        surface_id: primary_surface,
                        last_topology_display_ids: initial_display_ids,
                        privacy_mode_active: false,
                        privacy: PrivacyModeState::default(),
                        audio_enabled: self.cfg.audio_enabled,
                        clipboard_policy: self.cfg.clipboard_policy,
                        allow_next_clipboard_pull: false,
                        last_clipboard_chars: None,
                        clipboard_tracker: SessionClipboardTracker::default(),
                        track_error_reset_at: BTreeMap::new(),
                        pending_auto_launch_projection: launch_mode
                            == config::SessionLaunchMode::AutoMultiScreenProjection,
                    });
                    self.input_targets.add_session(session_id);
                    self.active_session_idx = self
                        .input_targets
                        .index_of(session_id)
                        .unwrap_or_else(|| self.sessions.len().saturating_sub(1));
                    self.session_popover = None;
                    self.page = Page::Remote;
                    match launch_mode {
                        config::SessionLaunchMode::WindowedImmersive => {
                            if !self.windowed_pin_bar.is_pinned() {
                                self.windowed_pin_bar.toggle_pin(Instant::now());
                            }
                        }
                        config::SessionLaunchMode::AutoFullscreen => {
                            self.set_fullscreen(true);
                        }
                        config::SessionLaunchMode::AutoMultiScreenProjection => {}
                    }
                }
                WorkerEvent::Failed {
                    error,
                    request,
                    key,
                } => {
                    // A failed attempt invalidates only its own first-use pin binding and pending
                    // credential commit; never persist a password that failed authentication.
                    Self::clear_failed_attempt_state(
                        &mut self.connecting,
                        &mut self.pending_pin_attempts,
                        &key,
                    );
                    self.pending_credential_commits.remove(&key.attempt_id);
                    let storage_key = self
                        .pending_attempt_storage_keys
                        .remove(&key.attempt_id)
                        .unwrap_or_else(|| match &request.route {
                            Route::Lan {
                                addr,
                                host_device_id,
                                ..
                            } => {
                                if host_device_id.starts_with("lan-") {
                                    format!("lan:{addr}")
                                } else {
                                    host_device_id.clone()
                                }
                            }
                            Route::Cluster { device_id, .. } => device_id.clone(),
                        });
                    let now = Instant::now();
                    let target_label = request.label.clone();
                    let route_desc = request.route.describe();
                    let failure = classify_failure(&error);
                    let is_rdp = is_rdp_session_error(&error);
                    if failure == FailureClass::Authentication && !is_rdp {
                        if self.cfg.passwordless_devices.remove(&storage_key) {
                            self.save_config();
                        }
                        let pin_target = self.manual_pin_target_for_retry(&request);
                        let mut base_req = request;
                        base_req.password.clear();
                        self.release_captured_modifiers();
                        self.password_prompt_dialog = Some(PasswordPromptDialog::new(
                            PendingCredentialConnect {
                                storage_key,
                                device_label: target_label,
                                route_summary: route_desc,
                                base_request: base_req,
                                pin_target,
                                allow_passwordless_try: true,
                            },
                            Some("访问密码验证未通过，请重新输入正确的访问密码".into()),
                        ));
                        self.notify(error, true);
                        continue;
                    }
                    let mut recovery = self
                        .connection_recoveries
                        .remove(&key)
                        .map(|entry| entry.recovery)
                        .unwrap_or_else(|| RecoveryState::new(route_desc, now));
                    recovery.fail(failure, error.clone(), now);
                    self.connection_recoveries.insert(
                        key.clone(),
                        ConnectionRecovery {
                            request,
                            recovery,
                            in_flight: false,
                        },
                    );
                    self.notify(error.clone(), true);
                    if is_rdp {
                        self.open_rdp_block_dialog(RdpBlockDialogKind::RemoteHostInRdp {
                            target_label,
                            detail: error,
                        });
                    }
                }
            }
        }

        // Every retained recovery entry ticks independently, so one target's pending retry or
        // failure never blocks another session or connection attempt.
        self.retry_due_recovery_entry(Instant::now());

        // Throttle discovery/host status polling to twice per second; also pick up the Windows
        // service transitioning between running and stopped without a restart.
        let refresh_due = self
            .last_refresh
            .is_none_or(|at| at.elapsed() >= Duration::from_millis(500));
        if refresh_due {
            self.last_refresh = Some(Instant::now());
            #[cfg(windows)]
            {
                let poll_due = self
                    .last_service_poll
                    .is_none_or(|at| at.elapsed() >= Duration::from_secs(2));
                if poll_due
                    && self
                        .service_poll_in_flight
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    self.last_service_poll = Some(Instant::now());
                    let state_atomic = Arc::clone(&self.windows_service_running_atomic);
                    let handoff_atomic = Arc::clone(&self.rdp_handoff_ready_atomic);
                    let legacy_atomic = Arc::clone(&self.rdp_handoff_legacy_atomic);
                    let in_flight = Arc::clone(&self.service_poll_in_flight);
                    let repaint_ctx = self.ctx.clone();
                    self.runtime.spawn_blocking(move || {
                        let running = crate::service_win::query_status()
                            == crate::service_win::ServiceState::Running;
                        let handoff = prismadesk_host::is_handoff_ready();
                        let legacy = !handoff && prismadesk_host::is_legacy_handoff_installed();
                        state_atomic.store(running, Ordering::Release);
                        handoff_atomic.store(handoff, Ordering::Release);
                        legacy_atomic.store(legacy, Ordering::Release);
                        in_flight.store(false, Ordering::Release);
                        repaint_ctx.request_repaint();
                    });
                }
                let svc_now = self.windows_service_running_atomic.load(Ordering::Acquire);
                let handoff_now = self.rdp_handoff_ready_atomic.load(Ordering::Acquire);
                let legacy_now = self.rdp_handoff_legacy_atomic.load(Ordering::Acquire);
                self.rdp_handoff_ready = handoff_now;
                self.rdp_handoff_legacy = legacy_now;
                if svc_now != self.windows_service_running {
                    self.start_services();
                }
            }
            self.sync_local_rdp_host_guard();
            self.peers = self
                .discovery
                .as_ref()
                .map(Discovery::peers)
                .unwrap_or_default();
            let status = self.host_status.lock().clone();
            let allow_incoming = self.cfg.is_hosting_enabled();
            if !self.windows_service_running
                && let Some(discovery) = &self.discovery
            {
                discovery.set_announce_enabled(allow_incoming);
                discovery.update_beacon(|beacon| {
                    beacon.direct_port = if allow_incoming && status.direct_listening {
                        status.direct_port
                    } else {
                        0
                    };
                    beacon.public_key_x25519 = allow_incoming.then(|| self.identity.public_bytes());
                    beacon.busy = !status.sessions.is_empty();
                });
            }
        }

        let ppp = self.ctx.pixels_per_point().max(1.0);
        let mut retry_sessions: Vec<usize> = Vec::new();
        let auto_retry_available = self.connecting.is_none();
        let mut accepted_remote_clipboards: Vec<ClipboardPayload> = Vec::new();
        let mut inbound_plain_texts: Vec<(SessionId, String, ClipboardPolicy, String)> = Vec::new();
        let mut paste_receipts: Vec<(SessionId, u64, prismadesk_proto::PasteTextStatus)> =
            Vec::new();
        let mut tracker_timeouts: Vec<(WindowInstance, String)> = Vec::new();
        let poll_now = Instant::now();
        self.window_toasts
            .retain(|_, toast| poll_now < toast.expires_at);

        // Process one ordered snapshot before routing grabbed chords. A key-down must reach
        // every selected host before a later focus loss or broadcast toggle releases it.
        self.drain_and_dispatch_satellite_events();

        // Sync low-level `WH_KEYBOARD_LL` chord grabber with active capture state and drain grabbed events!
        let should_grab = self.should_grab();
        let grabbed_events = if let Some(grabber) = &self.chord_grabber {
            if grabber.is_grab_enabled() != should_grab {
                grabber.set_grab_enabled(should_grab);
            }
            grabber.drain_events()
        } else {
            Vec::new()
        };
        if !grabbed_events.is_empty() {
            if should_grab {
                dispatch_grabbed_events(grabbed_events, self);
            } else {
                // The grabber is disabled for this tick (gate closed, page changed or no
                // capture): only key-up cleanup and ReleaseCapture remain deliverable.
                self.dispatch_disabled_grabber_cleanup(grabbed_events);
            }
        }

        // In Bidirectional / ClientToHostOnly clipboard mode on Windows, auto-push local OS clipboard edits!
        // poll_change() has already consumed this change and updated last_local_clipboard; when
        // routing is Paused (including a focused satellite that is not ready), the change is
        // dropped rather than queued, so recovery syncs only the next clipboard change.
        #[cfg(windows)]
        if !self.sessions.is_empty()
            && let Some(change) = self.os_clipboard.poll_change()
        {
            if let ClipboardPayload::PlainText(ref text) = change.payload {
                self.last_local_clipboard = text.clone();
            }
            let targets = self.clipboard_targets();
            if let Some(scope) = auto_clipboard_dispatch_scope(self.target_route()) {
                let _ = dispatch_local_clipboard(
                    &targets,
                    scope,
                    ClipboardOrigin::AutoSync,
                    &change.payload,
                );
            }
        }
        #[cfg(not(windows))]
        {
            let active_and_unpaused = self.page == Page::Remote
                && self.input_targets.is_captured()
                && !self.input_targets.is_menu_paused()
                && self.target_route() != InputRoute::Paused;
            if let Some(text) = self.clipboard_sync.poll_auto_sync(
                self.cfg.mac_auto_clipboard_sync,
                active_and_unpaused,
                self.local_clipboard.as_mut(),
            ) && let Some(scope) = auto_clipboard_dispatch_scope(self.target_route())
            {
                let payload = ClipboardPayload::PlainText(normalize_for_windows(&text));
                let targets = self.clipboard_targets();
                let _ =
                    dispatch_local_clipboard(&targets, scope, ClipboardOrigin::AutoSync, &payload);
            }
        }

        let mut mapping_notices = Vec::new();
        let mut satellite_window_updates: Vec<(SessionId, Vec<u32>)> = Vec::new();
        let mut failed_satellite_sessions: Vec<SessionId> = Vec::new();
        let mut satellite_gate_changed = false;
        let mut release_dispatched_after_sync = false;
        let mut auto_opened_projection: Option<(LocalMonitorRect, Vec<(u32, Option<usize>)>)> =
            None;
        let mut auto_fullscreen_fallback = false;
        let focused_satellite = self.input_targets.focused_satellite();
        let all_at_once = self.cfg.multi_screen_all_at_once;
        let switch_now = Instant::now();
        if self
            .last_local_monitors_poll
            .is_none_or(|at| switch_now.saturating_duration_since(at) >= Duration::from_secs(1))
        {
            self.cached_local_monitors = SatelliteWindowManager::enumerate_local_monitors();
            self.last_local_monitors_poll = Some(switch_now);
        }
        let local_monitors = self.cached_local_monitors.clone();

        for (idx, viewer) in self.sessions.iter_mut().enumerate() {
            // One snapshot supplies both the terminal state and its failure detail. The event
            // queue is only a compatibility fallback for a session that failed without a stats
            // detail, and then only `Failed` state events are considered.
            let snapshot = viewer.remote.session.stats();
            if matches!(
                snapshot.state,
                SessionConnectionState::Disconnected | SessionConnectionState::Failed
            ) {
                // Queue the cleanup even when recovery was already marked disconnected, so a
                // failed session never keeps satellite focus or global grab eligibility.
                if viewer.satellites_open {
                    failed_satellite_sessions.push(viewer.session_id);
                }
                if viewer.remote.recovery.phase() != ConnectionPhase::Disconnected {
                    let detail = {
                        let events = viewer.remote.events.lock();
                        disconnect_detail_from_snapshot(
                            snapshot.last_failure_detail.as_deref(),
                            events.as_slice(),
                        )
                    };
                    viewer.remote.recovery.fail(
                        classify_failure(&detail),
                        detail.clone(),
                        Instant::now(),
                    );
                    viewer.remote.clear_pending_media();
                    // Drop stale hit-test rectangles so raw input cannot capture clicks or keys
                    // over a failed session while recovery controls are on screen.
                    viewer.track_rects.clear();
                    release_viewer_input(viewer, true);
                    mapping_notices.push((
                        format!("{}：{}", viewer.label, humanize_disconnect_reason(&detail)),
                        true,
                    ));
                }
                if auto_retry_available
                    && retry_sessions.is_empty()
                    && viewer.remote.recovery.tick(Instant::now()) == RecoveryAction::Retry
                {
                    retry_sessions.push(idx);
                }
                // Never upload stale frames or replay queued clipboard/audio from a failed session.
                continue;
            }
            viewer
                .remote
                .session
                .set_clipboard_policy(viewer.clipboard_policy);
            viewer.audio_player.set_muted(!viewer.audio_enabled);

            let privacy_now = Instant::now();
            viewer.privacy.set_connected(
                viewer.remote.session.stats().state == SessionConnectionState::Connected,
            );
            viewer.remote.events.lock().retain(|event| match event {
                UiEvent::PrivacyModeChanged {
                    received_at,
                    active,
                    curtain_monitors,
                    physical_input_blocked,
                    local_speakers_muted,
                    physical_monitors,
                    detailed,
                } => {
                    if let Some(at) = received_at {
                        viewer.privacy.receive_report(
                            PrivacyModeReport {
                                detailed: *detailed,
                                active: *active,
                                curtain_monitors: *curtain_monitors,
                                physical_monitors: *physical_monitors,
                                physical_input_blocked: *physical_input_blocked,
                                local_speakers_muted: *local_speakers_muted,
                            },
                            *at,
                        );
                    }
                    false
                }
                _ => true,
            });
            viewer.privacy.poll(privacy_now);
            viewer.privacy_mode_active = viewer.privacy.is_fully_active();

            // Feed incoming 48kHz audio packets into the WASAPI renderer + AvSyncClock!
            for pkt in viewer.remote.drain_audio_packets() {
                viewer.audio_player.push_packet(pkt);
            }

            // Synchronize the hardware cursor with native satellite windows.
            if viewer.satellites_open {
                let cur = viewer.remote.cursor.snapshot();
                let window_generation = u32::try_from(cur.surface_id)
                    .ok()
                    .and_then(|display_id| viewer.satellites.window_generation(display_id));
                if let Some(cur_key) = satellite_cursor_update_due(
                    &cur,
                    viewer.last_cursor_key_sent,
                    window_generation,
                ) {
                    viewer.last_cursor_key_sent = Some(cur_key);
                    viewer.satellites.update_cursor(SatelliteCursorUpdate {
                        surface_id: cur.surface_id,
                        x: cur.x,
                        y: cur.y,
                        visible: cur.visible,
                        shape_hash: cur.shape_hash,
                        shape: cur.shape.as_ref().map(|s| SatelliteCursorBitmap {
                            width: s.width,
                            height: s.height,
                            hotspot_x: s.hotspot_x,
                            hotspot_y: s.hotspot_y,
                            rgba: s.rgba.clone(),
                        }),
                    });
                }
            }

            if let Some(timeout_notice) = viewer.clipboard_tracker.poll_timeouts(poll_now) {
                viewer.allow_next_clipboard_pull = false;
                tracker_timeouts.push(timeout_notice);
            }
            for (request_id, status) in viewer.remote.drain_paste_results() {
                paste_receipts.push((viewer.session_id, request_id, status));
            }
            // Enforce asymmetric clipboard policy on incoming remote clipboard events (Text, HTML, PNG)!
            for payload in viewer.remote.drain_clipboard() {
                match payload {
                    ClipboardPayload::PlainText(s) => {
                        viewer.last_clipboard_chars = Some(s.chars().count());
                        inbound_plain_texts.push((
                            viewer.session_id,
                            viewer.label.clone(),
                            viewer.clipboard_policy,
                            s,
                        ));
                    }
                    other => {
                        let byte_len = match &other {
                            ClipboardPayload::Html(h) => h.len(),
                            ClipboardPayload::ImagePng(b) => b.len(),
                            ClipboardPayload::FileDropOffer { .. } => usize::MAX,
                            ClipboardPayload::PlainText(_) => unreachable!(),
                        };
                        let accept = match viewer.clipboard_policy {
                            ClipboardPolicy::Bidirectional => byte_len <= 8 * 1024 * 1024,
                            ClipboardPolicy::ExplicitPullFromHost => {
                                let ok =
                                    viewer.allow_next_clipboard_pull && byte_len <= 8 * 1024 * 1024;
                                viewer.allow_next_clipboard_pull = false;
                                ok
                            }
                            ClipboardPolicy::ClientToHostOnly | ClipboardPolicy::Disabled => false,
                        };
                        if accept {
                            accepted_remote_clipboards.push(other);
                        }
                    }
                }
            }

            let topology_snapshot = viewer.remote.session.topology();
            let display_delta = viewer
                .remote
                .observe_display_state(topology_snapshot.as_ref(), &local_monitors);
            let mapping_receipt_changed = display_delta.mapping_receipt_changed;

            if mapping_receipt_changed
                && let Some(report) = viewer.remote.active_display_mapping_report()
            {
                let mapped_ids = viewer.remote.mapped_display_ids().unwrap_or_default();
                let current_ids = topology_snapshot
                    .as_ref()
                    .map(|topo| {
                        let preferred = viewer.remote.preferred_display_ids(topo);
                        display_switch::ordered_preferred_ids(topo, &preferred)
                    })
                    .unwrap_or_else(|| mapped_ids.clone());
                update_topology_display_ids(&mut viewer.last_topology_display_ids, &current_ids);
                if let MonitorLayoutMode::SingleDisplay(current) = viewer.layout_mode
                    && !mapped_ids.contains(&current)
                {
                    let ordered = topology_snapshot
                        .as_ref()
                        .map(|topo| {
                            let preferred = viewer.remote.preferred_display_ids(topo);
                            display_switch::ordered_preferred_ids(topo, &preferred)
                        })
                        .unwrap_or_else(|| mapped_ids.clone());
                    let target = ordered
                        .first()
                        .copied()
                        .map(DisplaySelection::Single)
                        .unwrap_or(DisplaySelection::Wall);
                    if let Some(notice) =
                        apply_display_selection(viewer, target, all_at_once, true, switch_now)
                    {
                        mapping_notices.push((notice, true));
                    }
                } else if viewer.layout_mode == MonitorLayoutMode::AllScreensWall
                    && !mapped_ids.is_empty()
                    && let Some(notice) = apply_display_selection(
                        viewer,
                        DisplaySelection::Wall,
                        all_at_once,
                        true,
                        switch_now,
                    )
                {
                    mapping_notices.push((notice, true));
                }
                mapping_notices.push(display_mapping_notice(&viewer.label, &report));
            }

            // Follow OS hotplug changes through the same selection entry: a disconnected selected
            // display falls back to the first remaining display, and the wall resubscribes when
            // the usable display set changes. Remote topology and local monitor generations are
            // tracked independently so either can expire the mapping receipt and resync windows.
            let mut auto_open_ordered: Option<Vec<u32>> = None;
            if let Some(topo) = topology_snapshot.as_ref() {
                viewer.privacy.update_topology(topo.privacy_blank_screen);
                viewer.privacy_mode_active = viewer.privacy.is_fully_active();
                let preferred_now = viewer.remote.preferred_display_ids(topo);
                let keep_last_wall_subscription = preserve_last_wall_subscription(
                    viewer.layout_mode,
                    display_delta,
                    viewer.remote.active_display_mapping_report().is_some(),
                );
                let non_sandbox = if keep_last_wall_subscription {
                    viewer.last_topology_display_ids.clone()
                } else {
                    preferred_now
                };
                let ordered_usable = display_switch::ordered_preferred_ids(topo, &non_sandbox);
                auto_open_ordered = Some(ordered_usable.clone());
                let display_ids_changed = update_topology_display_ids(
                    &mut viewer.last_topology_display_ids,
                    &ordered_usable,
                );
                let track_set_changed =
                    viewer.satellites_open && satellite_track_set_changed(viewer);
                let topology_changed = should_resync_satellites(
                    viewer.satellites_open,
                    display_ids_changed,
                    display_delta,
                );
                if topology_changed || track_set_changed {
                    let request_key = satellite_sync_request_key(viewer, &ordered_usable);
                    let now = Instant::now();
                    if viewer.satellite_sync_backoff.allows_attempt(
                        now,
                        &request_key,
                        topology_changed,
                    ) {
                        let sync_error =
                            sync_satellite_windows_with_preferred(viewer, Some(&ordered_usable))
                                .err();
                        let active_displays = viewer.satellites.active_display_ids();
                        if active_displays.is_empty() && viewer.root_projected_display.is_none() {
                            viewer.clear_satellite_state();
                            release_dispatched_after_sync = true;
                        }
                        satellite_window_updates.push((viewer.session_id, active_displays));
                        if let Some(err) = sync_error
                            && viewer.satellite_sync_backoff.should_notify_error(&err)
                        {
                            mapping_notices.push((
                                format!("{}：同步原生卫星窗口失败：{err}", viewer.label),
                                true,
                            ));
                        }
                    }
                }
                if let Some(target) = display_switch::reconcile_selection_on_topology(
                    selection_from_layout(viewer.layout_mode),
                    &ordered_usable,
                ) {
                    if let Some(notice) =
                        apply_display_selection(viewer, target, all_at_once, true, switch_now)
                    {
                        mapping_notices.push((notice, true));
                    }
                    mapping_notices.push((
                        format!(
                            "{} 原选显示器已断开，已切换到{}",
                            viewer.label,
                            selection_label(target)
                        ),
                        false,
                    ));
                } else if wall_resubscribe_required(
                    viewer.layout_mode,
                    display_delta,
                    display_ids_changed,
                    &ordered_usable,
                ) && let Some(notice) = apply_display_selection(
                    viewer,
                    DisplaySelection::Wall,
                    all_at_once,
                    true,
                    switch_now,
                ) {
                    mapping_notices.push((notice, true));
                }
            }

            let main_paint_tracks = if idx == self.active_session_idx && self.page == Page::Remote {
                collect_viewer_tile_specs(viewer)
                    .into_iter()
                    .map(|tile| tile.track_id)
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            let track_errors = viewer.update_track_frames(
                idx,
                &self.ctx,
                &main_paint_tracks,
                ppp,
                #[cfg(target_os = "macos")]
                self.mac_gl_renderer.lock().fallback_triggered(),
            );

            // 按会话启动策略（`SessionLaunchMode::AutoMultiScreenProjection`）自动开启多屏投送；
            // 单显示器环境下自动回退为单窗口真·全屏。
            if let Some(ordered_usable) = auto_open_ordered.as_deref()
                && viewer.pending_auto_launch_projection
            {
                let mut ready_displays = BTreeSet::new();
                for (track_id, display_id, track_gen) in live_track_bindings(viewer) {
                    if track_gen != 0
                        && ordered_usable.contains(&display_id)
                        && viewer.track_bindings.contains_key(&track_id)
                    {
                        ready_displays.insert(display_id);
                    }
                }
                let auto_want_projection = viewer.pending_auto_launch_projection;
                if should_auto_open_multi_screen_satellites(
                    auto_want_projection,
                    viewer.satellites_open,
                    viewer.satellites_user_closed,
                    snapshot.state == SessionConnectionState::Connected,
                    local_monitors.len(),
                    ready_displays.len(),
                ) {
                    let request_key = satellite_sync_request_key(viewer, ordered_usable);
                    if viewer.satellite_sync_backoff.allows_attempt(
                        Instant::now(),
                        &request_key,
                        false,
                    ) {
                        viewer.satellites.set_borderless_fullscreen(
                            self.cfg.projection_display_mode
                                != ProjectionDisplayMode::WindowedMultiScreen,
                        );
                        match sync_satellite_windows_with_preferred(viewer, Some(ordered_usable)) {
                            Ok(count) if count >= 2 => {
                                viewer.pending_auto_launch_projection = false;
                                viewer.satellites_open = true;
                                viewer.satellites.apply_fullscreen_to_all(
                                    self.cfg.projection_display_mode
                                        != ProjectionDisplayMode::WindowedMultiScreen,
                                );
                                let active_displays = viewer.satellites.active_display_ids();
                                satellite_window_updates.push((viewer.session_id, active_displays));
                                if let Some((_, root_mon)) = viewer.root_projected_display {
                                    let secondaries: Vec<(u32, Option<usize>)> = viewer
                                        .satellites
                                        .viewport_windows()
                                        .into_iter()
                                        .map(|win| (win.display_id, win.monitor.os_monitor_index))
                                        .collect();
                                    auto_opened_projection = Some((root_mon, secondaries));
                                }
                                mapping_notices.push((
                                    format!(
                                        "{}：已自动开启 {count} 屏纯净投送（{}），悬停顶部中央可唤出连接条（Ctrl+Alt+Shift+W 退出）",
                                        viewer.label,
                                        self.cfg.projection_display_mode.label()
                                    ),
                                    false,
                                ));
                            }
                            Ok(_) => {}
                            Err(err) => {
                                viewer.pending_auto_launch_projection = false;
                                if viewer.satellite_sync_backoff.should_notify_error(&err) {
                                    mapping_notices.push((
                                        format!(
                                            "{}：自动打开多屏独立窗口失败：{err}",
                                            viewer.label
                                        ),
                                        true,
                                    ));
                                }
                            }
                        }
                    }
                } else if !ready_displays.is_empty()
                    && (local_monitors.len() < 2 || ordered_usable.len() < 2)
                {
                    viewer.pending_auto_launch_projection = false;
                    if idx == self.active_session_idx {
                        auto_fullscreen_fallback = true;
                    }
                }
            }

            // A single display's decoder failure must not tear down the whole session: reset just
            // that track's decoder (rate-limited) and request a fresh keyframe for it.
            for (track_id, error) in track_errors {
                let retry_due = viewer
                    .track_error_reset_at
                    .get(&track_id)
                    .is_none_or(|at| at.elapsed() >= Duration::from_secs(2));
                if retry_due {
                    viewer.track_error_reset_at.insert(track_id, Instant::now());
                    viewer.track_textures.remove(&track_id);
                    #[cfg(target_os = "macos")]
                    viewer.track_gpu_frames.remove(&track_id);
                    viewer.track_bindings.remove(&track_id);
                    let _ = viewer.remote.tracks.reset_track(track_id);
                    mapping_notices.push((
                        format!(
                            "{} 的一个显示器解码异常，已局部重置该屏解码器（其余屏幕继续）：{error}",
                            viewer.label
                        ),
                        true,
                    ));
                }
            }

            viewer
                .satellite_input_watermarks
                .retain(|display_id, watermark| {
                    viewer
                        .track_bindings
                        .get(&watermark.track_id)
                        .is_some_and(|binding| {
                            binding.target_id == *display_id
                                && binding.generation == watermark.track_generation
                        })
                });

            // Track the focused satellite's readiness across frames. A change (window rebind,
            // decoder reset or gate closing) proactively releases held inputs for every viewer.
            let current_satellite_gate =
                focused_satellite.and_then(|(focused_session, display_id)| {
                    if focused_session != viewer.session_id {
                        return None;
                    }
                    let generation = viewer.satellites.window_generation(display_id)?;
                    (viewer.satellites_open
                        && satellite_input_ready(viewer, display_id, generation))
                    .then_some((display_id, generation))
                });
            if gate_release_after_frame(&mut viewer.satellite_input_gate, current_satellite_gate) {
                satellite_gate_changed = true;
            }

            let arrived = arrived_display_ids(viewer);
            match viewer.display_switch.observe(&arrived, switch_now) {
                display_switch::SwitchOutcome::Idle
                | display_switch::SwitchOutcome::Completed { .. } => {}
                display_switch::SwitchOutcome::StillSwitching => {
                    self.ctx.request_repaint();
                }
                display_switch::SwitchOutcome::TimedOut {
                    target,
                    restore,
                    resubscribe,
                } => {
                    let restore_layout = layout_from_selection(restore);
                    viewer.layout_mode = restore_layout;
                    let ordered_ids = viewer
                        .remote
                        .session
                        .topology()
                        .map(|topo| {
                            let preferred = viewer.remote.preferred_display_ids(&topo);
                            display_switch::ordered_preferred_ids(&topo, &preferred)
                        })
                        .unwrap_or_default();
                    match restore {
                        DisplaySelection::Single(display_id) => {
                            viewer.surface_id = u64::from(display_id);
                            if resubscribe {
                                let _ = viewer.remote.set_display_subscription(vec![display_id]);
                            }
                        }
                        DisplaySelection::Wall => {
                            if !ordered_ids.contains(&(viewer.surface_id as u32)) {
                                viewer.surface_id =
                                    ordered_ids.first().copied().map(u64::from).unwrap_or(0);
                            }
                            if resubscribe {
                                let _ = viewer.remote.request_all_displays();
                            }
                        }
                    }
                    mapping_notices.push((
                        format!(
                            "{} 切换到{}超时，已恢复原显示与输入",
                            viewer.label,
                            selection_label(target)
                        ),
                        true,
                    ));
                }
            }

            if matches!(
                viewer.remote.recovery.phase(),
                ConnectionPhase::AwaitingFirstFrame | ConnectionPhase::Displaying
            ) {
                // In `Displaying`, ticking resets the automatic-retry budget only after the
                // first valid frame has stayed stable for the required interval.
                let _ = viewer.remote.recovery.tick(Instant::now());
            }
            if snapshot.state == SessionConnectionState::Connected {
                viewer
                    .remote
                    .poll_bandwidth_control(&self.cfg, viewer.audio_enabled, switch_now);
            }
        }

        for &session_id in &failed_satellite_sessions {
            // Close a failed session's satellite windows immediately, revoke its focus claim
            // and release every session that may still hold inputs sent to it.
            let old_route = self.target_route();
            let old_focus = self.input_targets.focus_owner();
            self.release_dispatched_input_targets();
            if let Some(viewer) = self
                .sessions
                .iter_mut()
                .find(|v| v.session_id == session_id)
            {
                for (_tid, _meta, slot) in viewer.remote.tracks.track_snapshots() {
                    slot.set_rgba_sink(None);
                }
                viewer.satellites.close_all();
                viewer.clear_satellite_state();
            }
            self.input_targets
                .clear_satellite_focus_for_session(session_id);
            self.release_after_target_change(old_route, old_focus);
            for viewer in &mut self.sessions {
                release_viewer_holds(viewer, false);
            }
        }
        if satellite_gate_changed || release_dispatched_after_sync {
            self.release_dispatched_input_targets();
            for viewer in &mut self.sessions {
                release_viewer_holds(viewer, false);
            }
        }
        if !failed_satellite_sessions.is_empty() {
            self.sync_chord_grab_enabled();
        }

        for (session_id, active_displays) in satellite_window_updates {
            let Some((focused_session, focused_display)) = self.input_targets.focused_satellite()
            else {
                continue;
            };
            if focused_session != session_id || active_displays.contains(&focused_display) {
                continue;
            }
            let old_route = self.target_route();
            let old_focus = self.input_targets.focus_owner();
            self.input_targets
                .on_satellite_focus(session_id, focused_display, false);
            self.release_after_target_change(old_route, old_focus);
        }

        if let Some((root_mon, secondaries)) = auto_opened_projection {
            self.enter_root_projection(self.cfg.projection_display_mode, root_mon, secondaries);
        } else if auto_fullscreen_fallback && self.page == Page::Remote {
            self.set_fullscreen(true);
        }

        for (message, is_error) in mapping_notices {
            self.notify(message, is_error);
        }

        for (win, msg) in tracker_timeouts {
            self.show_window_toast(win, WindowToast::error(msg, poll_now));
        }

        let focused_session = match self.input_targets.focus_owner() {
            Some(FocusOwner::Satellite { session, .. }) => Some(session),
            Some(FocusOwner::Main) => self.input_targets.active(),
            None => None,
        };
        let current_local_seq = self.local_clipboard.change_count();
        for (sid, label, policy, text) in inbound_plain_texts {
            let is_fg = self.page == Page::Remote && focused_session == Some(sid);
            let decision = self
                .sessions
                .iter_mut()
                .find(|v| v.session_id == sid)
                .map(|v| {
                    let dec = v.clipboard_tracker.handle_inbound_text(
                        &label,
                        policy,
                        is_fg,
                        current_local_seq,
                        text,
                        poll_now,
                    );
                    if policy == ClipboardPolicy::ExplicitPullFromHost {
                        v.allow_next_clipboard_pull = false;
                    }
                    dec
                });
            if let Some(decision) = decision {
                match decision {
                    InboundClipboardDecision::WriteLocal {
                        text,
                        target_window,
                        notice,
                    } => match self.local_clipboard.write_plain_text(&text) {
                        Ok(new_seq) => {
                            self.clipboard_sync.record_remote_write(sid, new_seq, &text);
                            self.show_window_toast(
                                target_window,
                                WindowToast::info(notice, poll_now),
                            );
                        }
                        Err(err) => {
                            self.show_window_toast(
                                target_window,
                                WindowToast::error(err.user_message(), poll_now),
                            );
                        }
                    },
                    InboundClipboardDecision::Ignored {
                        target_window,
                        notice,
                        is_error,
                        offer_manual_pull,
                    } => {
                        if let (Some(win), Some(msg)) = (target_window, notice) {
                            let toast = if offer_manual_pull {
                                WindowToast::with_action(
                                    msg,
                                    is_error,
                                    "手动取回",
                                    ToastAction::PullRemoteClipboard { session: sid },
                                    poll_now,
                                )
                            } else if is_error {
                                WindowToast::error(msg, poll_now)
                            } else {
                                WindowToast::info(msg, poll_now)
                            };
                            self.show_window_toast(win, toast);
                        }
                    }
                }
            }
        }

        let mut queued_paste_cmds = Vec::new();
        for (sid, request_id, status) in paste_receipts {
            let (feedback, next_cmds) = self
                .paste_coordinator
                .on_result(sid, request_id, status, poll_now);
            if let Some(fb) = feedback {
                let toast = if fb.is_error {
                    WindowToast::error(fb.message, poll_now)
                } else {
                    WindowToast::info(fb.message, poll_now)
                };
                self.show_window_toast(fb.window, toast);
            }
            queued_paste_cmds.extend(next_cmds);
        }
        for cmd in queued_paste_cmds {
            self.execute_paste_dispatch_cmd(cmd);
        }
        for fb in self.paste_coordinator.poll_timeouts(poll_now) {
            self.show_window_toast(fb.window, WindowToast::error(fb.message, poll_now));
        }

        for payload in accepted_remote_clipboards {
            #[cfg(windows)]
            {
                let _ = self.os_clipboard.write_payload(&payload);
            }
            #[cfg(not(windows))]
            let _ = payload;
        }

        // Only the claimed attempt is removed and rebuilt; other failed sessions keep their
        // deadline and retained recovery entries remain untouched.
        if let Some(idx) = retry_sessions.first().copied() {
            let request = self.sessions[idx].remote.retry_request();
            let recovery = self.sessions[idx].remote.recovery.clone();
            let key = self.sessions[idx].recovery_key.clone();
            let label = request.label.clone();
            self.pending_pin_attempts.clear(key.attempt_id);
            self.connection_recoveries.insert(
                key.clone(),
                ConnectionRecovery {
                    request,
                    recovery,
                    in_flight: false,
                },
            );
            self.disconnect_session(idx);
            if self.dispatch_recovery_entry(&key) {
                self.notify(format!("正在按退避策略重连 {label}"), false);
            }
        }

        if self
            .notice
            .as_ref()
            .is_some_and(|n| n.at.elapsed() > Duration::from_secs(8))
        {
            self.notice = None;
        }
    }

    /// Persists `cfg` to `cfg_path` and resynchronizes `draft`; save failures become error notices.
    fn save_config(&mut self) {
        if let Err(err) = config::save(&self.cfg, &self.cfg_path) {
            self.notify(format!("保存配置失败：{err}"), true);
        }
        self.draft = self.cfg.clone();
    }

    /// Drains and routes one ordered snapshot of satellite window input/focus/close events.
    ///
    /// Called both from `poll()` and at the end of `draw_viewport_satellites()` so viewport
    /// mouse presses, drags and releases are dispatched on the same UI frame instead of waiting
    /// for the next tick.
    fn drain_and_dispatch_satellite_events(&mut self) {
        let sources = self
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, viewer)| viewer.satellites_open)
            .map(|(idx, viewer)| (idx, &viewer.satellites_rx));
        let mut pending_sat_batch: Option<(usize, bool, Vec<InputEvent>)> = None;
        let flush_sat_batch =
            |this: &mut Self, batch_idx: usize, batch_broadcast: bool, events: &[InputEvent]| {
                let has_key_or_text = events.iter().any(|e| {
                    matches!(
                        e,
                        InputEvent::KeyboardKey { pressed: true, .. }
                            | InputEvent::UnicodeText { .. }
                    )
                });
                if has_key_or_text {
                    this.dispatch_ordered_input(batch_idx, batch_broadcast, events);
                } else {
                    this.dispatch_coalesced_input_batch(batch_idx, batch_broadcast, events);
                }
            };
        for (idx, stamped) in drain_satellite_events(sources) {
            let session_id = self.sessions[idx].session_id;
            match stamped.event {
                SatelliteInputEvent::Input {
                    surface_id,
                    generation,
                    lifecycle,
                    event,
                } => {
                    if self.projection_editor.is_some() && !is_release_event(&event) {
                        continue;
                    }
                    let Ok(display_id) = u32::try_from(surface_id) else {
                        continue;
                    };
                    let current = self.sessions[idx].satellites.window_generation(display_id);
                    let current_lifecycle =
                        self.sessions[idx].satellites.window_lifecycle(display_id);
                    let acceptance = classify_satellite_input_event(
                        current,
                        current_lifecycle,
                        generation,
                        lifecycle,
                        is_release_event(&event),
                    );
                    let stream_ready = match acceptance {
                        SatelliteInputAcceptance::Drop => continue,
                        SatelliteInputAcceptance::ReadyGeneration => {
                            self.sessions[idx].remote.session.stats().state
                                == SessionConnectionState::Connected
                                && satellite_input_ready(
                                    &self.sessions[idx],
                                    display_id,
                                    generation,
                                )
                        }
                        SatelliteInputAcceptance::ReleaseFromPreviousGeneration => false,
                    };
                    let route = self.input_targets.resolve_satellite_captured_input(
                        session_id,
                        display_id,
                        lifecycle,
                        &event,
                        self.broadcast_input,
                        stream_ready,
                        generation,
                    );
                    if route != InputRoute::Paused {
                        let broadcast = route == InputRoute::Broadcast;
                        match &mut pending_sat_batch {
                            Some((batch_idx, batch_broadcast, events))
                                if *batch_idx == idx && *batch_broadcast == broadcast =>
                            {
                                events.push(event);
                            }
                            _ => {
                                if let Some((batch_idx, batch_broadcast, events)) =
                                    pending_sat_batch.take()
                                {
                                    flush_sat_batch(self, batch_idx, batch_broadcast, &events);
                                }
                                pending_sat_batch = Some((idx, broadcast, vec![event]));
                            }
                        }
                    }
                }
                SatelliteInputEvent::FocusChanged {
                    display_id,
                    lifecycle,
                    focused,
                    ..
                } => {
                    if let Some((batch_idx, batch_broadcast, events)) = pending_sat_batch.take() {
                        flush_sat_batch(self, batch_idx, batch_broadcast, &events);
                    }
                    if self.sessions[idx].satellites.window_lifecycle(display_id) != Some(lifecycle)
                    {
                        continue;
                    }
                    self.apply_satellite_focus_change_with_lifecycle(
                        session_id, display_id, lifecycle, focused,
                    );
                }
                SatelliteInputEvent::WindowClosed {
                    display_id,
                    lifecycle,
                    ..
                } => {
                    if let Some((batch_idx, batch_broadcast, events)) = pending_sat_batch.take() {
                        flush_sat_batch(self, batch_idx, batch_broadcast, &events);
                    }
                    if self.sessions[idx].satellites.window_lifecycle(display_id) != Some(lifecycle)
                    {
                        continue;
                    }
                    self.apply_satellite_focus_change(session_id, display_id, false);
                    self.release_dispatched_input_targets();
                    let viewer = &mut self.sessions[idx];
                    release_viewer_holds(viewer, false);
                    clear_satellite_display_sinks_for(
                        &viewer.remote.tracks,
                        &subscribed_track_displays(viewer),
                        display_id,
                    );
                    viewer.satellites.close_window(display_id);
                    viewer.satellite_pin_bars.remove(&display_id);
                    viewer.satellite_pin_bar_rects.remove(&display_id);
                    viewer.satellite_pointer_down.remove(&display_id);
                    viewer
                        .satellite_image_rects
                        .retain(|_, (did, _, _)| *did != display_id);
                    viewer.satellite_viewport_origins.remove(&display_id);
                    viewer.global_surface_rects.remove(&display_id);
                    viewer.satellite_closed_displays.insert(display_id);
                    if viewer.satellites.active_display_ids().is_empty()
                        && viewer.root_projected_display.is_none()
                    {
                        viewer.clear_satellite_state();
                        viewer.satellites_user_closed = true;
                    }
                }
                SatelliteInputEvent::FullscreenToggled { .. } => {}
            }
        }
        if let Some((batch_idx, batch_broadcast, events)) = pending_sat_batch.take() {
            flush_sat_batch(self, batch_idx, batch_broadcast, &events);
        }
    }

    /// Draws the centered modal dialog instructing the operator to disconnect RDP first.
    fn draw_rdp_block_dialog(&mut self, ctx: &egui::Context) {
        let Some(kind) = self.rdp_block_dialog.clone() else {
            return;
        };
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.rdp_block_dialog = None;
            return;
        }
        let screen_rect = ctx.content_rect();
        egui::Area::new(egui::Id::unique("rdp_block_backdrop"))
            .order(egui::Order::Middle)
            .fixed_pos(screen_rect.min)
            .movable(false)
            .interactable(true)
            .show(ctx, |ui| {
                let (_id, rect) = ui.allocate_space(screen_rect.size());
                let _ = ui.interact(
                    rect,
                    egui::Id::unique("rdp_block_backdrop_sense"),
                    egui::Sense::click_and_drag(),
                );
                ui.painter().rect_filled(
                    rect,
                    0.0,
                    egui::Color32::from_rgba_unmultiplied(0, 0, 0, 155),
                );
            });

        let mut close_clicked = false;
        let mut authorize_handoff_clicked = false;
        let show_authorize_button = cfg!(windows)
            && !has_rdp_auto_handoff_capability(
                self.rdp_handoff_ready,
                self.windows_service_running,
            )
            && matches!(kind, RdpBlockDialogKind::LocalHostNeedsHandoffAuth);
        egui::Area::new(egui::Id::unique("rdp_block_modal"))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .movable(false)
            .interactable(true)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(egui::Color32::from_rgb(20, 24, 33))
                    .stroke(egui::Stroke::new(
                        1.5,
                        egui::Color32::from_rgb(245, 165, 80),
                    ))
                    .corner_radius(egui::CornerRadius::same(12))
                    .inner_margin(egui::Margin::same(20))
                    .show(ui, |ui| {
                        ui.set_max_width(520.0);
                        match &kind {
                            RdpBlockDialogKind::LocalHostNeedsHandoffAuth => {
                                let title = if self.rdp_handoff_legacy {
                                    "⚡ 升级助手授权：解锁「任务管理器控制」与「独占接管」"
                                } else {
                                    "⚡ 待连接已开启：请授权「高权限控制与自动断开 RDP」"
                                };
                                ui.heading(
                                    egui::RichText::new(title)
                                        .color(egui::Color32::from_rgb(255, 195, 110)),
                                );
                                ui.add_space(10.0);
                                if self.rdp_handoff_legacy {
                                    ui.label(
                                        "检测到旧版按需切换助手，点击下方按钮完成一次升级（零后台常驻、不锁主程序），即可解锁对「任务管理器」及管理员高权限窗口的键鼠控制，并在登录时自动踢掉所有其它远程连接。",
                                    );
                                } else {
                                    ui.label(
                                        "本机网络待连接已正常启动。完成一次按需微助手授权（平时 0 后台进程、不锁主程序、绝不干扰正常 RDP），即可在远端 PrismaDesk 登录时自动踢掉 RDP 及其它远程会话，并支持直接操控任务管理器与管理员窗口。",
                                    );
                                }
                                ui.add_space(14.0);
                                ui.horizontal(|ui| {
                                    let btn_label = if self.rdp_handoff_legacy {
                                        "一键升级高权限控制与自动断 RDP 助手"
                                    } else {
                                        "一键授权高权限控制与自动断 RDP（零后台常驻）"
                                    };
                                    if show_authorize_button && ui.button(btn_label).clicked() {
                                        authorize_handoff_clicked = true;
                                    }
                                    if ui.button("稍后处理").clicked() {
                                        close_clicked = true;
                                    }
                                });
                            }
                            RdpBlockDialogKind::SelfLoopbackInRdp => {
                                ui.heading(
                                    egui::RichText::new(
                                        "⚠ 已阻止在 RDP 窗口内回环连接本机自身",
                                    )
                                    .color(egui::Color32::from_rgb(255, 195, 110)),
                                );
                                ui.add_space(10.0);
                                ui.label(
                                    "本机待连接状态正常，但您当前正在通过 Windows 远程桌面 (RDP) 操作本机窗口：若在此窗口内回环连接本机自身，自动断开 RDP 时会将当前主控窗口一并踢下线。",
                                );
                                ui.add_space(8.0);
                                ui.label("请直接从另一台主控设备向本机发起连接，届时将自动断开当前 RDP 并接管桌面。");
                                ui.add_space(14.0);
                                if ui.button("我知道了").clicked() {
                                    close_clicked = true;
                                }
                            }
                            RdpBlockDialogKind::RemoteHostInRdp {
                                target_label,
                                detail,
                            } => {
                                ui.heading(
                                    egui::RichText::new("⚠ 远端电脑尚未授权自动断开 RDP 切换")
                                        .color(egui::Color32::from_rgb(255, 195, 110)),
                                );
                                ui.add_space(10.0);
                                ui.label(format!(
                                    "「{target_label}」已通过连接鉴权，但远端电脑当前处于 Windows 远程桌面 (RDP) 会话且尚未启用按需控制台切换授权，无法自动断开 RDP 切回物理显卡。",
                                ));
                                ui.add_space(8.0);
                                ui.label(
                                    "请在远端电脑的 PrismaDesk「本机访问」页点击一次「一键授权自动断 RDP 切换（零后台常驻）」，之后即可在 RDP 待连接状态下随时直连并自动断掉 RDP。",
                                );
                                ui.add_space(8.0);
                                ui.collapsing("查看返回详情", |ui| {
                                    ui.colored_label(
                                        egui::Color32::from_rgb(175, 185, 200),
                                        detail,
                                    );
                                });
                                ui.add_space(14.0);
                                if ui.button("我知道了").clicked() {
                                    close_clicked = true;
                                }
                            }
                        }
                    });
            });

        if authorize_handoff_clicked {
            #[cfg(windows)]
            {
                match self.authorize_rdp_handoff_helper() {
                    Ok(()) => {
                        self.notify(
                            "已完成高权限输入与自动断 RDP 助手授权（零后台常驻）！任务管理器可自由操控，远端登录将自动踢掉其它远程连接",
                            false,
                        );
                    }
                    Err(err) => self.notify(err, true),
                }
            }
        } else if close_clicked {
            self.rdp_block_dialog = None;
        }
    }

    /// Advances the unified connection-bar auto-hide gate for either immersive fullscreen or
    /// windowed-pure session mode. An open popover keeps the bar pinned visible for the frame,
    /// while an active mouse drag suppresses top-edge hot-zone reveals so dragging remote windows
    /// to the top of the screen never pops the bar over the title bar.
    fn update_pin_bar_gate(&mut self, screen_rect: egui::Rect) -> bool {
        let is_immersive = self.immersive_active();
        let pointer = self.raw_pointer_pos;
        let dragging = self
            .sessions
            .get(self.active_session_idx)
            .is_some_and(|v| v.held_inputs.held_button_count() > 0);
        let in_hot_zone = pin_hot_zone_active(dragging, screen_rect, pointer);
        let bar_rect = self.active_bar_rect.or(self.pin_bar_rect);
        let in_popover = self.session_popover.is_some()
            && pointer.is_some_and(|pos| {
                self.active_popover_rect
                    .is_some_and(|rect| rect.expand(8.0).contains(pos))
            });
        let popover_open = self.session_popover.is_some();
        let gate = if is_immersive {
            &mut self.pin_bar
        } else {
            &mut self.windowed_pin_bar
        };
        let in_bar = popover_open
            || in_popover
            || (gate.is_visible()
                && pointer.is_some_and(|pos| {
                    bar_rect.is_some_and(|rect| rect.expand(6.0).contains(pos))
                }));
        let visible = gate.update(Instant::now(), in_hot_zone, in_bar) || popover_open;
        if !visible {
            self.active_bar_rect = None;
            self.pin_bar_rect = None;
        }
        gate.needs_fast_tick()
    }

    /// Renders every retained recovery entry and every disconnected live session, independent
    /// of the active tab or the total session count.
    ///
    /// Returns the first operator action clicked in this frame so the caller can apply it after
    /// the immutable UI pass. Retry actions are disabled while another connection attempt is in
    /// flight, while cancellation remains available for each scheduled automatic retry.
    fn recovery_panel(&self, ui: &mut egui::Ui) -> Option<RecoveryPanelAction> {
        let phases: Vec<ConnectionPhase> = self
            .sessions
            .iter()
            .map(|viewer| viewer.remote.recovery.phase())
            .collect();
        let disconnected = disconnected_session_indices(&phases);
        if !recovery_controls_visible(self.connection_recoveries.len(), disconnected.len()) {
            return None;
        }
        let mut action = None;
        let connecting_busy = self.connecting.is_some();
        ui.group(|ui| {
            ui.heading("连接恢复");
            for (key, entry) in &self.connection_recoveries {
                ui.separator();
                let recovery = &entry.recovery;
                let label = if entry.request.label.trim().is_empty() {
                    key.target.device_id.clone()
                } else {
                    entry.request.label.clone()
                };
                ui.horizontal(|ui| {
                    ui.strong(&label);
                    ui.label(format!("· 目标 {}", key.target.device_id));
                    ui.label(format!("· 端点 {}", key.target.endpoint));
                    if entry.in_flight {
                        ui.colored_label(egui::Color32::from_rgb(240, 200, 120), "正在重连…");
                    }
                });
                ui.label(format!(
                    "阶段：{:?}（断开前 {:?}） · 上次路由：{}",
                    recovery.phase(),
                    recovery.last_live_phase(),
                    recovery.route()
                ));
                if let Some(reason) = recovery.reason() {
                    ui.colored_label(egui::Color32::LIGHT_RED, humanize_disconnect_reason(reason));
                }
                ui.label(failure_advice(recovery.failure()));
                if let Some(deadline) = recovery.retry_at() {
                    ui.label(format!(
                        "已安排第 {} 次自动重连，约 {} 秒后；可取消。",
                        recovery.retries(),
                        deadline.saturating_duration_since(Instant::now()).as_secs()
                    ));
                }
                if recovery.phase() == ConnectionPhase::Disconnected && !entry.in_flight {
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(!connecting_busy, egui::Button::new("手动重连"))
                            .clicked()
                        {
                            action = Some(RecoveryPanelAction::RetryEntry(key.clone()));
                        }
                        if can_cancel_auto_retry(recovery.retry_at())
                            && ui.button("取消自动重试").clicked()
                        {
                            action = Some(RecoveryPanelAction::CancelEntry(key.clone()));
                        }
                        if ui.button("关闭恢复提示").clicked() {
                            action = Some(RecoveryPanelAction::DismissEntry(key.clone()));
                        }
                    });
                }
            }
            for idx in disconnected {
                let viewer = &self.sessions[idx];
                let recovery = &viewer.remote.recovery;
                ui.separator();
                ui.horizontal(|ui| {
                    ui.strong(&viewer.label);
                    ui.label("· 会话已断开（只读恢复信息）");
                });
                ui.label(format!(
                    "断开前阶段：{:?} · 上次路由：{}",
                    recovery.last_live_phase(),
                    recovery.route()
                ));
                if let Some(reason) = recovery.reason() {
                    ui.colored_label(egui::Color32::LIGHT_RED, humanize_disconnect_reason(reason));
                }
                ui.label(failure_advice(recovery.failure()));
                if let Some(deadline) = recovery.retry_at() {
                    ui.label(format!(
                        "第 {} 次自动重连将在约 {} 秒后开始",
                        recovery.retries(),
                        deadline.saturating_duration_since(Instant::now()).as_secs()
                    ));
                }
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!connecting_busy, egui::Button::new("手动重连"))
                        .clicked()
                    {
                        action = Some(RecoveryPanelAction::RetrySession(idx));
                    }
                    if can_cancel_auto_retry(recovery.retry_at())
                        && ui.button("取消自动重试").clicked()
                    {
                        action = Some(RecoveryPanelAction::CancelSession(idx));
                    }
                    if ui.button("断开并关闭").clicked() {
                        action = Some(RecoveryPanelAction::CloseSession(idx));
                    }
                });
            }
        });
        action
    }

    /// Applies one recovery-panel action after the immutable UI pass.
    fn apply_recovery_action(&mut self, action: RecoveryPanelAction) {
        match action {
            RecoveryPanelAction::RetryEntry(key) => {
                if self.connecting.is_some() {
                    return;
                }
                let ready = match self.connection_recoveries.get_mut(&key) {
                    Some(entry)
                        if !entry.in_flight
                            && entry.recovery.phase() == ConnectionPhase::Disconnected =>
                    {
                        entry.recovery.manual_retry(Instant::now());
                        true
                    }
                    _ => false,
                };
                if ready {
                    self.dispatch_recovery_entry(&key);
                }
            }
            RecoveryPanelAction::CancelEntry(key) => {
                if let Some(entry) = self.connection_recoveries.get_mut(&key) {
                    entry.recovery.cancel();
                }
            }
            RecoveryPanelAction::DismissEntry(key) => {
                self.pending_pin_attempts.clear(key.attempt_id);
                self.connection_recoveries.remove(&key);
                if self.page == Page::Remote
                    && self.sessions.is_empty()
                    && self.connection_recoveries.is_empty()
                    && self.connecting.is_none()
                {
                    self.page = Page::Devices;
                }
            }
            RecoveryPanelAction::RetrySession(idx) => {
                if self.connecting.is_some() {
                    return;
                }
                let Some(viewer) = self.sessions.get(idx) else {
                    return;
                };
                if viewer.remote.recovery.phase() != ConnectionPhase::Disconnected {
                    return;
                }
                let key = viewer.recovery_key.clone();
                let request = viewer.remote.retry_request();
                let mut recovery = viewer.remote.recovery.clone();
                recovery.manual_retry(Instant::now());
                let label = request.label.clone();
                self.pending_pin_attempts.clear(key.attempt_id);
                self.connection_recoveries.insert(
                    key.clone(),
                    ConnectionRecovery {
                        request,
                        recovery,
                        in_flight: false,
                    },
                );
                self.disconnect_session(idx);
                if self.dispatch_recovery_entry(&key) {
                    self.notify(format!("正在重连 {label}"), false);
                }
            }
            RecoveryPanelAction::CancelSession(idx) => {
                if let Some(viewer) = self.sessions.get_mut(idx) {
                    viewer.remote.recovery.cancel();
                }
            }
            RecoveryPanelAction::CloseSession(idx) => {
                self.disconnect_session(idx);
            }
        }
    }

    /// Draws the remote Multi-Screen Wall canvas: computes tile placements, updates
    /// `track_rects` for pointer hit-testing and paints each decoded track texture, the remote
    /// cursor and the per-screen status badge.
    fn remote_canvas(&mut self, ui: &mut egui::Ui) -> bool {
        let immersive = self.immersive_active();
        let hide_routine_osd = immersive || !self.show_canvas_osd;
        let pointer_over_bar = self.active_bar_rect.is_some_and(|rect| {
            self.raw_pointer_pos
                .is_some_and(|pos| rect.expand(6.0).contains(pos))
        });
        let pointer_over_popover = self.session_popover.is_some()
            && self.active_popover_rect.is_some_and(|rect| {
                self.raw_pointer_pos
                    .is_some_and(|pos| rect.expand(8.0).contains(pos))
            });
        let pin_bar_covers_pointer = pointer_over_bar || pointer_over_popover;
        // Multi-Screen Canvas: render All Screens Simultaneously (or focused Single Display)
        let avail = ui.available_size();
        let (response, painter) = ui.allocate_painter(avail, egui::Sense::click_and_drag());
        let ppp = ui.ctx().pixels_per_point().max(1.0);

        let viewer = &mut self.sessions[self.active_session_idx];
        let tile_specs = collect_viewer_tile_specs(viewer);
        let placements =
            compute_wall_placements(response.rect, &tile_specs, ppp, viewer.scale_mode);

        viewer.track_rects.clear();
        for tile in &placements {
            let current_binding = current_track_binding(viewer, tile.track_id);
            let tile_arrived = current_binding
                .as_ref()
                .is_some_and(|current| viewer.track_bindings.get(&tile.track_id) == Some(current));
            if tile_arrived {
                viewer
                    .track_rects
                    .insert(tile.track_id, (tile.display_id, tile.image_rect));
            }
        }
        let main_origin = ui.ctx().input(|i| {
            let vp = i.viewport();
            vp.inner_rect.or(vp.outer_rect).map(|r| r.min)
        });
        viewer.main_viewport_inner_origin = main_origin;
        viewer.global_surface_rects.retain(|_, s| !s.is_main_window);
        if let Some(origin) = main_origin {
            let offset = origin.to_vec2();
            for &(display_id, rect) in viewer.track_rects.values() {
                if rect.width() > 0.0 && rect.height() > 0.0 {
                    viewer.global_surface_rects.insert(
                        display_id,
                        GlobalSurfaceRect {
                            display_id,
                            global_image_rect: rect.translate(offset),
                            is_main_window: true,
                        },
                    );
                }
            }
        }
        let cursor = viewer.remote.cursor.snapshot();
        let mut cursor_drawn = false;
        let pointer_pos = self
            .raw_pointer_pos
            .or_else(|| ui.input(|i| i.pointer.hover_pos()));
        let hovered_tile_info =
            pointer_pos.and_then(|pos| map_pointer_to_tile(&viewer.track_rects, pos));
        // Compute hardware cursor eligibility upfront on the exact tile under the local pointer so
        // the OS cursor tracks mouse movement at 0.00 ms without waiting for remote RTT or VSync.
        let mut hw_cursor_active_on_main = false;
        let mut hw_cursor_display_id: Option<u32> = None;
        if viewer.captured
            && !pin_bar_covers_pointer
            && let Some((hovered_tid, hovered_sid, hovered_rect, _, _)) = hovered_tile_info
        {
            let hovered_did = hovered_sid as u32;
            let hovered_tile_size = placements
                .iter()
                .find(|t| t.track_id == hovered_tid)
                .map(|t| (t.width, t.height))
                .or_else(|| viewer.track_sizes.get(&hovered_tid).copied())
                .unwrap_or((0, 0));
            hw_cursor_active_on_main = true;
            hw_cursor_display_id = Some(hovered_did);
            if cursor.has_updates
                && cursor.visible
                && let Some(shape) = &cursor.shape
                && hovered_tile_size.0 > 0
                && hovered_tile_size.1 > 0
            {
                let target_size = cursor_overlay::hardware_cursor_point_size(
                    hovered_rect,
                    hovered_tile_size.0,
                    hovered_tile_size.1,
                    shape.width,
                    shape.height,
                    ppp,
                );
                let cached = viewer
                    .hw_cursor_cache
                    .get(cursor.shape_hash)
                    .filter(|(cw, ch, _)| *cw == target_size[0] && *ch == target_size[1])
                    .map(|(_, _, img)| img.clone());
                let hw_img = cached.or_else(|| {
                    let built = cursor_overlay::build_hardware_cursor_image(
                        shape.width,
                        shape.height,
                        shape.hotspot_x,
                        shape.hotspot_y,
                        &shape.rgba,
                        target_size[0],
                        target_size[1],
                        cfg!(target_os = "macos"),
                    )?;
                    viewer.hw_cursor_cache.insert(
                        cursor.shape_hash,
                        (target_size[0], target_size[1], built.clone()),
                    );
                    Some(built)
                });
                ui.ctx().set_cursor_image(hw_img);
            } else {
                // Respect the host's hidden cursor state (e.g. headless Windows hosts without a
                // physical mouse) or missing shape by keeping the local macOS default pointer.
                ui.ctx().set_cursor_image(None);
            }
        } else {
            ui.ctx().set_cursor_image(None);
        }
        let mut need_software_cursor_repaint = false;
        let switch_banner = viewer.display_switch.pending_target().map(|target| {
            format!(
                "正在切换到{}（等待目标轨首帧，输入已暂停）",
                selection_label(target)
            )
        });
        let mut received = 0_u64;
        let mut decoded = 0_u64;
        let mut uploaded = 0_u64;
        for track_id in viewer.remote.tracks.track_ids() {
            if let Some(metrics) = viewer.remote.tracks.track_metrics(track_id) {
                received += metrics.received.total;
                decoded += metrics.decoded.total;
                uploaded += metrics.uploaded.total;
            }
        }
        let first_frame_hint = viewer
            .remote
            .recovery
            .guidance_visible()
            .then(|| first_frame_advice(first_frame_stage(received, decoded, uploaded)));

        if placements.is_empty() {
            let (message, color) = match &switch_banner {
                Some(banner) => (banner.as_str(), egui::Color32::from_rgb(255, 200, 90)),
                None => ("等待远端多屏画面流…", egui::Color32::GRAY),
            };
            painter.text(
                response.rect.center(),
                egui::Align2::CENTER_CENTER,
                first_frame_hint.as_deref().unwrap_or(message),
                egui::FontId::proportional(18.0),
                color,
            );
        } else {
            let multi_wall = placements.len() > 1;
            for tile in &placements {
                let current_binding = current_track_binding(viewer, tile.track_id);
                let tile_arrived = viewer.track_rects.contains_key(&tile.track_id);

                // Subtle frame border in multi-screen wall mode so monitor boundaries are crystal clear.
                if multi_wall {
                    painter.rect_filled(tile.cell_rect, 2.0, egui::Color32::from_rgb(14, 17, 22));
                    let active_tile = viewer.surface_id == tile.display_id as u64;
                    let stroke_color = if active_tile {
                        egui::Color32::from_rgb(80, 195, 255)
                    } else {
                        egui::Color32::from_rgb(55, 62, 72)
                    };
                    painter.rect_stroke(
                        tile.image_rect,
                        0.0,
                        egui::Stroke::new(if active_tile { 1.5 } else { 1.0 }, stroke_color),
                        egui::StrokeKind::Inside,
                    );
                }

                let painted_tile = if tile_arrived {
                    #[cfg(target_os = "macos")]
                    if let Some((gpu_frame, tex_opts)) = viewer.track_gpu_frames.get(&tile.track_id)
                    {
                        paint_macos_gpu_frame(
                            &painter,
                            tile.image_rect,
                            &self.mac_gl_renderer,
                            viewer.session_id.0,
                            tile.track_id,
                            Arc::clone(gpu_frame),
                            tex_opts.magnification == egui::TextureFilter::Nearest,
                        );
                        true
                    } else if let Some(texture) = viewer.track_textures.get(&tile.track_id) {
                        painter.image(
                            texture.id(),
                            tile.image_rect,
                            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                            egui::Color32::WHITE,
                        );
                        true
                    } else {
                        false
                    }
                    #[cfg(not(target_os = "macos"))]
                    if let Some(texture) = viewer.track_textures.get(&tile.track_id) {
                        painter.image(
                            texture.id(),
                            tile.image_rect,
                            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                            egui::Color32::WHITE,
                        );
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if painted_tile {
                    if viewer.remote.tracks.note_submitted(
                        tile.track_id,
                        current_binding
                            .map(|binding| binding.generation)
                            .unwrap_or(0),
                    ) {
                        viewer.remote.recovery.first_frame(Instant::now());
                    }

                    // Overlay remote cursor onto whichever display owns `cursor.surface_id`, except
                    // when the local OS hardware cursor is already driving that controlled tile.
                    let cursor_matches_tile = cursor.surface_id == tile.display_id as u64;
                    let tile_uses_hw_cursor =
                        hw_cursor_active_on_main && hw_cursor_display_id == Some(tile.display_id);
                    if !tile_uses_hw_cursor
                        && cursor_overlay::remote_cursor_should_paint(
                            cursor.has_updates,
                            cursor.visible,
                            cursor.shape.is_some(),
                            cursor_matches_tile,
                            tile.width > 0 && tile.height > 0,
                        )
                        && let Some(shape) = &cursor.shape
                    {
                        need_software_cursor_repaint = true;
                        let need_upload = viewer
                            .cursor_texture
                            .as_ref()
                            .is_none_or(|(hash, _)| *hash != cursor.shape_hash);
                        if need_upload {
                            let img = egui::ColorImage::from_rgba_unmultiplied(
                                [shape.width as usize, shape.height as usize],
                                &shape.rgba,
                            );
                            let handle = ui.ctx().load_texture(
                                "remote-cursor",
                                img,
                                egui::TextureOptions::LINEAR,
                            );
                            viewer.cursor_texture = Some((cursor.shape_hash, handle));
                        }
                        if let Some((_, cur_tex)) = &viewer.cursor_texture {
                            let cur_rect = cursor_overlay::cursor_image_rect(
                                tile.image_rect,
                                tile.width,
                                tile.height,
                                cursor.x,
                                cursor.y,
                                shape.width,
                                shape.height,
                                shape.hotspot_x,
                                shape.hotspot_y,
                                ppp,
                            );
                            if tile.image_rect.intersects(cur_rect) {
                                painter.with_clip_rect(tile.image_rect).image(
                                    cur_tex.id(),
                                    cur_rect,
                                    egui::Rect::from_min_max(
                                        egui::pos2(0.0, 0.0),
                                        egui::pos2(1.0, 1.0),
                                    ),
                                    egui::Color32::WHITE,
                                );
                                cursor_drawn = true;
                            }
                        }
                    }
                } else {
                    painter.rect_filled(tile.image_rect, 2.0, egui::Color32::from_rgb(18, 22, 28));
                    painter.text(
                        tile.image_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        first_frame_hint.map_or_else(
                            || {
                                format!(
                                    "显示器 {} (Track {}) 等待关键帧…",
                                    tile.display_id, tile.track_id
                                )
                            },
                            str::to_string,
                        ),
                        egui::FontId::proportional(14.0),
                        egui::Color32::GRAY,
                    );
                }

                // Keep fine remote text clear in both immersive fullscreen and default pure mode;
                // only genuine stalls overlay a warning unless the operator enables OSD explicitly.
                let metrics_opt = viewer.remote.tracks.track_metrics(tile.track_id);
                if let Some(badge_text) = tile_overlay_badge_text(
                    hide_routine_osd,
                    tile.index,
                    tile.display_id,
                    tile.width,
                    tile.height,
                    tile.refresh_hz,
                    tile.track_id,
                    metrics_opt.as_ref(),
                ) {
                    let badge_pos = tile.image_rect.min + egui::vec2(8.0, 6.0);
                    let galley = painter.layout_no_wrap(
                        badge_text,
                        egui::FontId::monospace(11.5),
                        egui::Color32::from_rgb(225, 235, 245),
                    );
                    let bg_rect =
                        egui::Rect::from_min_size(badge_pos, galley.size() + egui::vec2(10.0, 4.0));
                    if tile.image_rect.contains_rect(bg_rect) {
                        painter.rect_filled(
                            bg_rect,
                            3.0,
                            egui::Color32::from_rgba_unmultiplied(12, 16, 24, 190),
                        );
                        painter.galley(
                            badge_pos + egui::vec2(5.0, 2.0),
                            galley,
                            egui::Color32::WHITE,
                        );
                    }
                }
            }

            if let Some(banner) = &switch_banner {
                let galley = painter.layout_no_wrap(
                    banner.clone(),
                    egui::FontId::proportional(14.0),
                    egui::Color32::WHITE,
                );
                let bg_rect = egui::Rect::from_center_size(
                    egui::pos2(response.rect.center().x, response.rect.min.y + 26.0),
                    galley.size() + egui::vec2(16.0, 8.0),
                );
                painter.rect_filled(
                    bg_rect,
                    4.0,
                    egui::Color32::from_rgba_unmultiplied(18, 22, 28, 225),
                );
                painter.galley(
                    bg_rect.min + egui::vec2(8.0, 4.0),
                    galley,
                    egui::Color32::WHITE,
                );
            }

            let pointer_over_remote_tile = match self.raw_pointer_pos {
                Some(pos) => map_pointer_to_tile(&viewer.track_rects, pos).is_some(),
                None => response.hovered(),
            };
            if !hw_cursor_active_on_main
                && cursor_overlay::hide_local_cursor(
                    cursor_drawn,
                    viewer.captured,
                    pointer_over_remote_tile,
                    pin_bar_covers_pointer,
                )
            {
                ui.ctx().set_cursor_icon(egui::CursorIcon::None);
            }
            viewer.remote.cursor.set_hardware_cursor_active(
                hw_cursor_active_on_main && !need_software_cursor_repaint,
            );
        }
        need_software_cursor_repaint
    }
    /// Renders shared-texture egui viewport satellite windows on non-Windows platforms (macOS).
    /// On Windows `viewport_windows()` is always empty so this returns immediately.
    fn draw_viewport_satellites(
        &mut self,
        ctx: &egui::Context,
        main_sw_cursor_session: Option<SessionId>,
    ) {
        let now = Instant::now();
        let mode = self.cfg.projection_display_mode;

        // Dispatch at most one staggered native fullscreen transition per cooldown window so
        // macOS Cocoa never races concurrent `toggleFullScreen` animations across monitors.
        if let Some(target) = self.fullscreen_sequencer.poll_next(now) {
            match target {
                FullscreenTarget::Root { os_monitor_index } => {
                    self.fullscreen = true;
                    match os_monitor_index {
                        Some(idx) => {
                            ctx.send_viewport_cmd(egui::ViewportCommand::SetMonitor(idx));
                        }
                        None => {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
                        }
                    }
                }
                FullscreenTarget::Secondary {
                    display_id,
                    os_monitor_index,
                } => {
                    if let Some(viewer) = self.sessions.get_mut(self.active_session_idx) {
                        viewer.satellites.request_fullscreen_action(
                            display_id,
                            ViewportFullscreenAction::EnterOnMonitor(os_monitor_index),
                        );
                    }
                }
            }
        }

        let mut exit_projection_session: Option<usize> = None;
        let mut disconnect_session_idx: Option<usize> = None;
        let mut toggle_audio_session_idx: Option<usize> = None;
        let mut toggle_privacy_session_idx: Option<usize> = None;
        let mut send_cad_session_idx: Option<usize> = None;
        let mut sat_engage_targets: Vec<ControlTarget> = Vec::new();
        let mut sat_release_req = false;
        let mut sat_pull_reqs: Vec<(SessionId, WindowInstance)> = Vec::new();
        let mut sat_push_reqs: Vec<WindowInstance> = Vec::new();
        let mut sat_toast_actions: Vec<(WindowInstance, ToastAction)> = Vec::new();
        let mut sat_toast_dismissed: Vec<WindowInstance> = Vec::new();
        let mut pending_sat_frames: Vec<(
            usize,
            SessionId,
            u32,
            u64,
            u64,
            ResolvedKeyboardMapping,
            bool,
            bool,
            bool,
            bool,
            egui::Rect,
            bool,
            bool,
            Vec<egui::Event>,
        )> = Vec::new();
        let ownership = self.input_targets.ownership();
        let sat_toasts = self.window_toasts.clone();
        let (pill_label_global, pill_ordinal_global) = match ownership {
            crate::input_target::ControlOwnership::RemoteActive(t) => self
                .sessions
                .iter()
                .find(|v| v.session_id == t.session)
                .map(|v| {
                    (
                        v.label.clone(),
                        self.screen_ordinal_for_display(v, t.display_id),
                    )
                })
                .unwrap_or_else(|| (String::new(), 1)),
            _ => (String::new(), 1),
        };

        let session_count = self.sessions.len();
        let broadcast_input = self.broadcast_input;
        let requested_quality = self.cfg.quality_mode();
        let bandwidth_profile = self.cfg.bandwidth_profile;

        for idx in 0..self.sessions.len() {
            if !self.sessions[idx].satellites_open {
                continue;
            }
            let windows = self.sessions[idx].satellites.viewport_windows();
            if windows.is_empty() {
                continue;
            }
            let session_id = self.sessions[idx].session_id;
            let host_label = self.sessions[idx].label.clone();
            let stats = self.sessions[idx].remote.session.stats();
            let audio_enabled = self.sessions[idx].audio_enabled;
            let clipboard_policy = self.sessions[idx].clipboard_policy;
            let mapping = self.resolved_keyboard_mapping_for(&self.sessions[idx]);
            let bw_status = self.sessions[idx]
                .remote
                .bandwidth_status(&self.cfg, audio_enabled);
            let topology = self.sessions[idx].remote.session.topology();
            let (ordered_display_ids, topology_sizes): (Vec<u32>, BTreeMap<u32, (u32, u32)>) =
                match topology.as_ref() {
                    Some(topo) => {
                        let preferred_ids = self.sessions[idx].remote.preferred_display_ids(topo);
                        let ordered =
                            display_switch::ordered_preferred_displays(topo, &preferred_ids);
                        let ids = ordered.iter().map(|d| d.display_id).collect();
                        let sizes = topo
                            .displays
                            .iter()
                            .map(|d| (d.display_id, (d.width, d.height)))
                            .collect();
                        (ids, sizes)
                    }
                    None => (Vec::new(), BTreeMap::new()),
                };
            let active_track_ids = self.sessions[idx].remote.session.active_track_ids();
            let fallback_track_configs: Vec<prismadesk_proto::VideoTrackConfig> = active_track_ids
                .iter()
                .filter_map(|&tid| self.sessions[idx].remote.session.track_config(tid))
                .collect();
            let is_single_track_session = active_track_ids.len() <= 1;
            let privacy_active = self.sessions[idx].privacy_mode_active;
            let privacy_label =
                session_bar::short_privacy_label(self.sessions[idx].privacy.phase());
            let privacy_summary = self.sessions[idx].privacy.component_summary();
            let mut any_sat_hw_cursor = false;
            let mut any_sat_sw_cursor = false;

            for win in windows {
                let vp_id = egui::ViewportId::from_hash_of((
                    "prisma-sat",
                    session_id.0,
                    win.display_id,
                    win.lifecycle,
                ));
                let builder = viewport_builder_for_satellite(&win, mode);
                let viewer = &mut self.sessions[idx];
                let mut toggle_win_fullscreen = false;
                let mut close_this_win = false;
                let sat_win_instance = WindowInstance::Satellite {
                    session: session_id,
                    display_id: win.display_id,
                    lifecycle: win.lifecycle,
                };
                let sat_ordinal = ordered_display_ids
                    .iter()
                    .position(|&d| d == win.display_id)
                    .map_or(1, |i| i + 1);
                let sat_binding_ready_flag = std::cell::Cell::new(false);
                let sat_has_frame_flag = std::cell::Cell::new(false);

                ctx.show_viewport_immediate(vp_id, builder, |ui, _class| {
                    if let Some((decorations, resizable, (px, py), (sw, sh))) = viewer
                        .satellites
                        .take_pending_window_style(win.display_id)
                    {
                        ui.ctx()
                            .send_viewport_cmd(egui::ViewportCommand::Decorations(decorations));
                        ui.ctx()
                            .send_viewport_cmd(egui::ViewportCommand::Resizable(resizable));
                        ui.ctx()
                            .send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
                                px, py,
                            )));
                        ui.ctx()
                            .send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                                sw, sh,
                            )));
                    }
                    if let Some(action) = viewer
                        .satellites
                        .take_pending_fullscreen_action(win.display_id)
                    {
                        match action {
                            ViewportFullscreenAction::EnterOnMonitor(Some(mon_idx)) => {
                                ui.ctx()
                                    .send_viewport_cmd(egui::ViewportCommand::SetMonitor(mon_idx));
                                viewer.satellites.set_window_fullscreen_state(win.display_id, true);
                                viewer.satellites.emit_viewport_fullscreen_toggled(
                                    win.display_id,
                                    win.generation,
                                    win.lifecycle,
                                    true,
                                );
                            }
                            ViewportFullscreenAction::EnterOnMonitor(None) => {
                                ui.ctx()
                                    .send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
                                viewer.satellites.set_window_fullscreen_state(win.display_id, true);
                                viewer.satellites.emit_viewport_fullscreen_toggled(
                                    win.display_id,
                                    win.generation,
                                    win.lifecycle,
                                    true,
                                );
                            }
                            ViewportFullscreenAction::Exit => {
                                ui.ctx()
                                    .send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                                viewer
                                    .satellites
                                    .set_window_fullscreen_state(win.display_id, false);
                                viewer.satellites.emit_viewport_fullscreen_toggled(
                                    win.display_id,
                                    win.generation,
                                    win.lifecycle,
                                    false,
                                );
                            }
                        }
                    }

                    // Keep internal fullscreen state and the staggered sequencer synced with the
                    // real OS window state (e.g. if the user exited via green button or Ctrl+Cmd+F).
                    if let Some(os_fs) = ui.input(|i| i.viewport().fullscreen) {
                        if os_fs {
                            self.fullscreen_sequencer
                                .notify_entered_secondary(win.display_id, now);
                        }
                        if os_fs != win.fullscreen {
                            viewer
                                .satellites
                                .set_window_fullscreen_state(win.display_id, os_fs);
                        }
                    }

                    if ui.input(|i| i.viewport().close_requested()) {
                        viewer.satellites.emit_viewport_closed(
                            win.display_id,
                            win.generation,
                            win.lifecycle,
                        );
                        return;
                    }
                    let any_pointer_down_early = ui.input(|i| i.pointer.any_down());
                    let focused = ui.input(|i| i.viewport().focused.unwrap_or(false));
                    let prev_focused = viewer
                        .satellite_focus_seen
                        .insert(win.display_id, focused);
                    if prev_focused != Some(focused) {
                        if !focused && !any_pointer_down_early {
                            viewer.satellite_pointer_down.remove(&win.display_id);
                        }
                        viewer.satellites.emit_viewport_focus(
                            win.display_id,
                            win.generation,
                            win.lifecycle,
                            focused,
                        );
                    }

                    let mut over_bar = false;
                    let mut hovered = false;
                    let mut dragged = false;
                    let mut cursor_drawn = false;
                    let mut image_rect = egui::Rect::NOTHING;
                    egui::CentralPanel::no_frame().show(ui, |ui| {
                        let avail = ui.available_size();
                        let (response, painter) =
                            ui.allocate_painter(avail, egui::Sense::click_and_drag());
                        hovered = response.hovered();
                        dragged = response.dragged();
                        let rect = response.rect;
                        painter.rect_filled(rect, 0.0, egui::Color32::from_rgb(10, 12, 16));
                        let vp_ppp = ui.ctx().pixels_per_point().max(1.0);
                        let avail_px_w = (rect.width() * vp_ppp).round().max(1.0) as u32;
                        let avail_px_h = (rect.height() * vp_ppp).round().max(1.0) as u32;

                        let expected_binding = TrackBinding {
                            track_id: win.track_id,
                            target_id: win.display_id,
                            generation: win.track_generation,
                        };
                        let binding_ready = current_track_binding(viewer, win.track_id)
                            == Some(expected_binding)
                            && viewer.track_bindings.get(&win.track_id) == Some(&expected_binding);
                        let frame_size = viewer
                            .track_sizes
                            .get(&win.track_id)
                            .copied()
                            .unwrap_or((1, 1));
                        let (vx, vy, vw, vh) = compute_aspect_viewport(
                            avail_px_w,
                            avail_px_h,
                            frame_size.0,
                            frame_size.1,
                        );
                        image_rect = egui::Rect::from_min_size(
                            rect.min + egui::vec2(vx / vp_ppp, vy / vp_ppp),
                            egui::vec2(vw / vp_ppp, vh / vp_ppp),
                        );
                        let sat_origin = ui.input(|i| {
                            let vp = i.viewport();
                            vp.inner_rect.or(vp.outer_rect).map(|r| r.min)
                        });
                        if let Some(origin) = sat_origin {
                            viewer
                                .satellite_viewport_origins
                                .insert(win.display_id, origin);
                            if image_rect.width() > 0.0 && image_rect.height() > 0.0 {
                                viewer.global_surface_rects.insert(
                                    win.display_id,
                                    GlobalSurfaceRect {
                                        display_id: win.display_id,
                                        global_image_rect: image_rect.translate(origin.to_vec2()),
                                        is_main_window: false,
                                    },
                                );
                            }
                        }

                        #[cfg(target_os = "macos")]
                        let sat_has_frame = viewer.track_gpu_frames.contains_key(&win.track_id)
                            || viewer.track_textures.contains_key(&win.track_id);
                        #[cfg(not(target_os = "macos"))]
                        let sat_has_frame = viewer.track_textures.contains_key(&win.track_id);
                        if binding_ready && sat_has_frame {
                            sat_binding_ready_flag.set(true);
                            sat_has_frame_flag.set(true);
                            viewer
                                .satellite_image_rects
                                .insert(win.track_id, (win.display_id, image_rect, vp_ppp));
                            #[cfg(target_os = "macos")]
                            if let Some((gpu_frame, tex_opts)) =
                                viewer.track_gpu_frames.get(&win.track_id)
                            {
                                paint_macos_gpu_frame(
                                    &painter,
                                    image_rect,
                                    &self.mac_gl_renderer,
                                    viewer.session_id.0,
                                    win.track_id,
                                    Arc::clone(gpu_frame),
                                    tex_opts.magnification == egui::TextureFilter::Nearest,
                                );
                            } else if let Some(texture) = viewer.track_textures.get(&win.track_id) {
                                painter.image(
                                    texture.id(),
                                    image_rect,
                                    egui::Rect::from_min_max(
                                        egui::pos2(0.0, 0.0),
                                        egui::pos2(1.0, 1.0),
                                    ),
                                    egui::Color32::WHITE,
                                );
                            }
                            #[cfg(not(target_os = "macos"))]
                            if let Some(texture) = viewer.track_textures.get(&win.track_id) {
                                painter.image(
                                    texture.id(),
                                    image_rect,
                                    egui::Rect::from_min_max(
                                        egui::pos2(0.0, 0.0),
                                        egui::pos2(1.0, 1.0),
                                    ),
                                    egui::Color32::WHITE,
                                );
                            }
                            let capture_pts_us = viewer
                                .remote
                                .tracks
                                .track_snapshots()
                                .into_iter()
                                .find(|(tid, _, _)| *tid == win.track_id)
                                .map(|(_, meta, _)| meta.capture_pts_us)
                                .filter(|&pts| pts > 0)
                                .or_else(|| {
                                    viewer
                                        .satellite_input_watermarks
                                        .get(&win.display_id)
                                        .map(|w| w.first_frame_pts_us)
                                })
                                .unwrap_or(0);
                            viewer.satellites.record_viewport_present(
                                win.display_id,
                                win.generation,
                                avail_px_w,
                                avail_px_h,
                                frame_size.0,
                                frame_size.1,
                                capture_pts_us,
                            );
                            if viewer
                                .remote
                                .tracks
                                .note_submitted(win.track_id, win.track_generation)
                            {
                                viewer.remote.recovery.first_frame(now);
                            }

                            let cursor = viewer.remote.cursor.snapshot();
                            let sat_pointer_pos = ui.input(|i| i.pointer.hover_pos());
                            let sat_prev_bar_rect =
                                viewer.satellite_pin_bar_rects.get(&win.display_id).copied();
                            let sat_over_bar_now = viewer
                                .satellite_pin_bars
                                .get(&win.display_id)
                                .is_some_and(EdgeHoverGate::is_visible)
                                && sat_pointer_pos.is_some_and(|p| {
                                    sat_prev_bar_rect.is_some_and(|r| r.expand(6.0).contains(p))
                                });
                            let sat_pointer_in_image =
                                sat_pointer_pos.is_some_and(|p| image_rect.contains(p));
                            let sat_controls_pointer = (focused
                                || hovered
                                || dragged
                                || viewer.satellite_pointer_down.contains(&win.display_id))
                                && !sat_over_bar_now
                                && sat_pointer_in_image;
                            let mut sat_hw_cursor_active = false;
                            if sat_controls_pointer {
                                sat_hw_cursor_active = true;
                                if cursor.has_updates
                                    && cursor.visible
                                    && let Some(shape) = &cursor.shape
                                    && frame_size.0 > 0
                                    && frame_size.1 > 0
                                {
                                    let target_size = cursor_overlay::hardware_cursor_point_size(
                                        image_rect,
                                        frame_size.0,
                                        frame_size.1,
                                        shape.width,
                                        shape.height,
                                        vp_ppp,
                                    );
                                    let cached = viewer
                                        .hw_cursor_cache
                                        .get(cursor.shape_hash)
                                        .filter(|(cw, ch, _)| {
                                            *cw == target_size[0] && *ch == target_size[1]
                                        })
                                        .map(|(_, _, img)| img.clone());
                                    let hw_img = cached.or_else(|| {
                                        let built = cursor_overlay::build_hardware_cursor_image(
                                            shape.width,
                                            shape.height,
                                            shape.hotspot_x,
                                            shape.hotspot_y,
                                            &shape.rgba,
                                            target_size[0],
                                            target_size[1],
                                            cfg!(target_os = "macos"),
                                        )?;
                                        viewer.hw_cursor_cache.insert(
                                            cursor.shape_hash,
                                            (target_size[0], target_size[1], built.clone()),
                                        );
                                        Some(built)
                                    });
                                    ui.ctx().set_cursor_image(hw_img);
                                } else {
                                    // Respect hidden/missing remote cursor by keeping the native
                                    // macOS default pointer instead of hiding it completely.
                                    ui.ctx().set_cursor_image(None);
                                }
                            } else {
                                ui.ctx().set_cursor_image(None);
                            }

                            let cursor_matches_tile = cursor.surface_id == u64::from(win.display_id);
                            if !sat_hw_cursor_active
                                && cursor_overlay::remote_cursor_should_paint(
                                    cursor.has_updates,
                                    cursor.visible,
                                    cursor.shape.is_some(),
                                    cursor_matches_tile,
                                    frame_size.0 > 0 && frame_size.1 > 0,
                                )
                                && let Some(shape) = &cursor.shape
                            {
                                any_sat_sw_cursor = true;
                                let need_upload = viewer
                                    .cursor_texture
                                    .as_ref()
                                    .is_none_or(|(hash, _)| *hash != cursor.shape_hash);
                                if need_upload {
                                    let img = egui::ColorImage::from_rgba_unmultiplied(
                                        [shape.width as usize, shape.height as usize],
                                        &shape.rgba,
                                    );
                                    let handle = ui.ctx().load_texture(
                                        "remote-cursor",
                                        img,
                                        egui::TextureOptions::LINEAR,
                                    );
                                    viewer.cursor_texture = Some((cursor.shape_hash, handle));
                                }
                                if let Some((_, cur_tex)) = &viewer.cursor_texture {
                                    let cur_rect = cursor_overlay::cursor_image_rect(
                                        image_rect,
                                        frame_size.0,
                                        frame_size.1,
                                        cursor.x,
                                        cursor.y,
                                        shape.width,
                                        shape.height,
                                        shape.hotspot_x,
                                        shape.hotspot_y,
                                        vp_ppp,
                                    );
                                    if image_rect.intersects(cur_rect) {
                                        painter.with_clip_rect(image_rect).image(
                                            cur_tex.id(),
                                            cur_rect,
                                            egui::Rect::from_min_max(
                                                egui::pos2(0.0, 0.0),
                                                egui::pos2(1.0, 1.0),
                                            ),
                                            egui::Color32::WHITE,
                                        );
                                        cursor_drawn = true;
                                    }
                                }
                            }
                            if sat_hw_cursor_active {
                                any_sat_hw_cursor = true;
                            }
                        } else {
                            painter.text(
                                rect.center(),
                                egui::Align2::CENTER_CENTER,
                                format!(
                                    "屏 #{} (Track {}) 等待关键帧…",
                                    win.display_id, win.track_id
                                ),
                                egui::FontId::proportional(16.0),
                                egui::Color32::GRAY,
                            );
                        }

                        // Microsoft Windows App-style top-center auto-hiding connection bar driven
                        // by `EdgeHoverGate` (180 ms dwell in the narrow centered band, 600 ms
                        // linger on leave, independent pin toggle). Suppress hot-zone reveals
                        // during active mouse drags so dragging a window to the top edge stays
                        // uninterrupted.
                        let pointer_pos = ui.input(|i| i.pointer.hover_pos());
                        let sat_dragging = dragged
                            || viewer.satellite_pointer_down.contains(&win.display_id)
                            || viewer.held_inputs.held_button_count() > 0
                            || ui.input(|i| i.pointer.any_down());
                        let in_hot_zone = pin_hot_zone_active(sat_dragging, rect, pointer_pos);
                        let prev_bar_rect =
                            viewer.satellite_pin_bar_rects.get(&win.display_id).copied();
                        let gate = viewer.satellite_pin_bars.entry(win.display_id).or_default();
                        let in_bar = gate.is_visible()
                            && pointer_pos.is_some_and(|p| {
                                prev_bar_rect.is_some_and(|r| r.expand(6.0).contains(p))
                            });
                        let show_bar = gate.update(now, in_hot_zone, in_bar);
                        let pinned = gate.is_pinned();
                        if !show_bar {
                            viewer.satellite_pin_bar_rects.remove(&win.display_id);
                            session_bar::draw_top_hot_zone_hint(ui.ctx(), rect, ("sat", vp_id));
                        } else {
                            let track_metrics = viewer.remote.tracks.track_metrics(win.track_id);
                            let track_config = viewer.remote.session.track_config(win.track_id);
                            let telemetry = session_bar::build_display_telemetry_for_track(
                                win.display_id,
                                Some(frame_size),
                                &ordered_display_ids,
                                &topology_sizes,
                                track_metrics.as_ref(),
                                track_config,
                                &fallback_track_configs,
                                requested_quality,
                                &stats,
                                &bw_status,
                                bandwidth_profile,
                                audio_enabled,
                                is_single_track_session,
                            );
                            let sat_fullscreen_or_edge = win.fullscreen
                                || mode == ProjectionDisplayMode::BorderlessSpan
                                || ui.input(|i| i.viewport().fullscreen == Some(true));
                            let top_offset = pin_bar_top_offset(
                                cfg!(target_os = "macos"),
                                sat_fullscreen_or_edge,
                            );
                            let mut toggle_pin = false;
                            let bar_area = egui::Area::new(egui::Id::unique(("sat_bar", vp_id)))
                                .order(egui::Order::Foreground)
                                .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, top_offset))
                                .movable(false)
                                .interactable(true)
                                .show(ui.ctx(), |ui| {
                                    session_bar::session_bar_frame(broadcast_input).show(
                                        ui,
                                        |ui| {
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 4.0;

                                                let host_text = if session_count > 1 {
                                                    format!(
                                                        "🖥 {host_label} ({}/{session_count})",
                                                        idx + 1
                                                    )
                                                } else {
                                                    format!("🖥 {host_label}")
                                                };
                                                ui.label(egui::RichText::new(host_text).strong());

                                                if broadcast_input {
                                                    ui.colored_label(
                                                        egui::Color32::from_rgb(255, 195, 65),
                                                        egui::RichText::new("⚡ 广播中")
                                                            .strong()
                                                            .size(12.0),
                                                    )
                                                    .on_hover_text(
                                                        "当前键盘与剪贴板输入正在同步广播到所有已连接主机",
                                                    );
                                                }

                                                let (cap_label, cap_ord) = if matches!(
                                                    ownership,
                                                    crate::input_target::ControlOwnership::RemoteActive(_)
                                                ) {
                                                    (pill_label_global.as_str(), pill_ordinal_global)
                                                } else {
                                                    (host_label.as_str(), sat_ordinal)
                                                };
                                                if let Some(pill_act) =
                                                    session_bar::draw_control_ownership_pill(
                                                        ui, ownership, cap_label, cap_ord,
                                                    )
                                                {
                                                    match pill_act {
                                                        session_bar::OwnershipPillAction::Engage => {
                                                            sat_engage_targets.push(ControlTarget {
                                                                session: session_id,
                                                                window: sat_win_instance,
                                                                display_id: win.display_id,
                                                                binding_generation: win.generation,
                                                            });
                                                        }
                                                        session_bar::OwnershipPillAction::Release => {
                                                            sat_release_req = true;
                                                        }
                                                    }
                                                }

                                                let pull_ok = matches!(
                                                    clipboard_policy,
                                                    ClipboardPolicy::Bidirectional
                                                        | ClipboardPolicy::ExplicitPullFromHost
                                                );
                                                if ui
                                                    .add_enabled(
                                                        pull_ok,
                                                        egui::Button::new("取回").small(),
                                                    )
                                                    .on_hover_text("从该远端主机手动取回纯文本剪贴板")
                                                    .clicked()
                                                {
                                                    sat_pull_reqs.push((session_id, sat_win_instance));
                                                }
                                                if ui
                                                    .add_enabled(
                                                        clipboard_policy
                                                            != ClipboardPolicy::Disabled,
                                                        egui::Button::new("发送").small(),
                                                    )
                                                    .on_hover_text("将本机纯文本剪贴板发送到该远端主机")
                                                    .clicked()
                                                {
                                                    sat_push_reqs.push(sat_win_instance);
                                                }

                                                ui.separator();

                                                if !telemetry.screen_label.is_empty() {
                                                    ui.label(
                                                        egui::RichText::new(
                                                            &telemetry.screen_label,
                                                        )
                                                        .color(theme::TEXT_SECONDARY)
                                                        .size(12.0),
                                                    );
                                                }

                                                ui.label(
                                                    egui::RichText::new(telemetry.metrics_text())
                                                        .color(telemetry.signal_color())
                                                        .size(12.0),
                                                )
                                                .on_hover_text(telemetry.hover_tooltip(false));

                                                ui.separator();

                                                ui.label(
                                                    egui::RichText::new(format!(
                                                        "📶 {}",
                                                        telemetry.bandwidth_short
                                                    ))
                                                    .color(theme::TEXT_SECONDARY)
                                                    .size(12.0),
                                                )
                                                .on_hover_text(telemetry.bandwidth_tooltip(false));

                                                let audio_label = if audio_enabled {
                                                    "🔊"
                                                } else {
                                                    "🔇"
                                                };
                                                if ui
                                                    .selectable_label(audio_enabled, audio_label)
                                                    .on_hover_text(
                                                        "切换远端音频静音（Ctrl+Alt+Shift+M）",
                                                    )
                                                    .clicked()
                                                {
                                                    toggle_audio_session_idx = Some(idx);
                                                }
                                                if ui
                                                    .selectable_label(privacy_active, privacy_label)
                                                    .on_hover_text(format!(
                                                        "{privacy_summary}（Ctrl+Alt+Shift+P）"
                                                    ))
                                                    .clicked()
                                                {
                                                    toggle_privacy_session_idx = Some(idx);
                                                }
                                                if ui
                                                    .button("Ctrl+Alt+Del")
                                                    .on_hover_text(
                                                        "向受控端发送安全注意序列 Ctrl+Alt+Del",
                                                    )
                                                    .clicked()
                                                {
                                                    send_cad_session_idx = Some(idx);
                                                }

                                                ui.separator();

                                                let pin_label = if pinned { "📌" } else { "📍" };
                                                if ui
                                                    .selectable_label(pinned, pin_label)
                                                    .on_hover_text(
                                                        "固定连接栏：鼠标离开后仍保持显示",
                                                    )
                                                    .clicked()
                                                {
                                                    toggle_pin = true;
                                                }
                                                let fs_text = if win.fullscreen {
                                                    "🗗 窗口"
                                                } else {
                                                    "⛶ 全屏"
                                                };
                                                if ui
                                                    .button(fs_text)
                                                    .on_hover_text(
                                                        "仅切换当前屏幕的全屏状态（Ctrl+Alt+Shift+F）",
                                                    )
                                                    .clicked()
                                                {
                                                    toggle_win_fullscreen = true;
                                                }
                                                if ui
                                                    .button("🗗 退出投送")
                                                    .on_hover_text(
                                                        "关闭所有投送视口并返回连接中心（Ctrl+Alt+Shift+W）",
                                                    )
                                                    .clicked()
                                                {
                                                    exit_projection_session = Some(idx);
                                                }
                                                if ui
                                                    .button(
                                                        egui::RichText::new("断开")
                                                            .color(theme::STATUS_ERR),
                                                    )
                                                    .on_hover_text("断开当前远程会话")
                                                    .clicked()
                                                {
                                                    disconnect_session_idx = Some(idx);
                                                }
                                                if ui
                                                    .small_button("✕")
                                                    .on_hover_text("仅关闭此副屏视口")
                                                    .clicked()
                                                {
                                                    close_this_win = true;
                                                }
                                            });
                                        },
                                    );
                                });
                            if toggle_pin {
                                gate.toggle_pin(now);
                            }
                            let bar_rect = bar_area.response.rect;
                            viewer
                                .satellite_pin_bar_rects
                                .insert(win.display_id, bar_rect);
                            over_bar = pointer_pos
                                .is_some_and(|p| bar_rect.expand(6.0).contains(p));
                        }

                        // Zero-ghosting cursor: hide the local macOS cursor while hovering the
                        // live remote surface when the remote hardware cursor is painted, and
                        // immediately restore the default arrow over the connection bar.
                        if over_bar {
                            ui.ctx().set_cursor_image(None);
                            ui.ctx().set_cursor_icon(egui::CursorIcon::Default);
                        } else if hovered && cursor_drawn {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::None);
                        }
                    });

                    if let Some(toast) = sat_toasts.get(&sat_win_instance)
                        && now < toast.expires_at
                    {
                        let salt = ("toast_sat", session_id.0, win.display_id, win.lifecycle);
                        egui::Area::new(egui::Id::unique(salt))
                            .order(egui::Order::Foreground)
                            .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -18.0))
                            .movable(false)
                            .interactable(true)
                            .show(ui.ctx(), |ui| {
                                let stroke_color = if toast.is_error {
                                    theme::STATUS_ERR
                                } else {
                                    theme::BORDER_HOVER
                                };
                                egui::Frame::new()
                                    .fill(theme::BG_ELEVATED)
                                    .stroke(egui::Stroke::new(1.0, stroke_color))
                                    .corner_radius(egui::CornerRadius::same(10))
                                    .inner_margin(egui::Margin::symmetric(12, 8))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            let color = if toast.is_error {
                                                theme::STATUS_ERR
                                            } else {
                                                theme::TEXT_PRIMARY
                                            };
                                            ui.label(
                                                egui::RichText::new(&toast.text)
                                                    .color(color)
                                                    .size(12.5),
                                            );
                                            if let (Some(label), Some(action)) =
                                                (&toast.action_label, toast.action.clone())
                                                && ui.small_button(label).clicked()
                                            {
                                                sat_toast_actions
                                                    .push((sat_win_instance, action));
                                                sat_toast_dismissed.push(sat_win_instance);
                                            }
                                            if ui.small_button("✕").clicked() {
                                                sat_toast_dismissed.push(sat_win_instance);
                                            }
                                        });
                                    });
                            });
                    }

                    let raw_events = ui.input(|i| i.events.clone());
                    let click_requests_focus = !over_bar
                        && !focused
                        && raw_events.iter().any(|ev| {
                            matches!(
                                ev,
                                egui::Event::PointerButton {
                                    pos, pressed: true, ..
                                } if image_rect.contains(*pos)
                            )
                        });
                    if click_requests_focus {
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Focus);
                    }
                    pending_sat_frames.push((
                        idx,
                        session_id,
                        win.display_id,
                        win.generation,
                        win.lifecycle,
                        mapping,
                        focused,
                        hovered,
                        dragged,
                        over_bar,
                        image_rect,
                        sat_binding_ready_flag.get(),
                        sat_has_frame_flag.get(),
                        raw_events,
                    ));
                });

                if toggle_win_fullscreen {
                    viewer.satellites.toggle_fullscreen_mut(win.display_id);
                }
                if close_this_win {
                    viewer.satellites.emit_viewport_closed(
                        win.display_id,
                        win.generation,
                        win.lifecycle,
                    );
                }
            }
            if any_sat_sw_cursor {
                self.sessions[idx]
                    .remote
                    .cursor
                    .set_hardware_cursor_active(false);
            } else if any_sat_hw_cursor && main_sw_cursor_session != Some(session_id) {
                self.sessions[idx]
                    .remote
                    .cursor
                    .set_hardware_cursor_active(true);
            }
        }

        for win in sat_toast_dismissed {
            self.window_toasts.remove(&win);
        }
        for (win, action) in sat_toast_actions {
            self.handle_toast_action(win, action);
        }
        for target in sat_engage_targets {
            self.apply_satellite_focus_change_with_lifecycle(
                target.session,
                target.display_id,
                match target.window {
                    WindowInstance::Satellite { lifecycle, .. } => lifecycle,
                    WindowInstance::Main => 0,
                },
                true,
            );
            self.engage_window_capture(target);
        }
        if sat_release_req {
            self.explicit_release_capture();
        }
        for (sid, win) in sat_pull_reqs {
            self.trigger_manual_pull_clipboard(win, Some(sid));
        }
        for win in sat_push_reqs {
            self.push_local_clipboard_to_targets_from(win, None);
        }

        for (
            idx,
            session_id,
            display_id,
            generation,
            lifecycle,
            mapping,
            focused,
            hovered,
            dragged,
            over_bar,
            image_rect,
            binding_ready,
            sat_has_frame,
            mut raw_events,
        ) in pending_sat_frames
        {
            raw_events.retain(|ev| !self.menu_dismiss.consume_event(ev));
            if raw_events.is_empty() || idx >= self.sessions.len() {
                continue;
            }
            let sat_win = WindowInstance::Satellite {
                session: session_id,
                display_id,
                lifecycle,
            };

            // Local menu open: only `⌃⌥⇧Esc` and bare `Esc` (dismiss menu) are honored.
            if self.session_popover.is_some() {
                let (actions, _) =
                    self.mac_keymap
                        .process_events(&raw_events, mapping, true, false, None);
                for act in actions {
                    match act {
                        PipelineAction::Operator(OperatorAction::ReleaseCapture) => {
                            self.explicit_release_capture();
                        }
                        PipelineAction::DismissMenu => {
                            self.menu_dismiss.arm_escape();
                            self.open_or_switch_session_popover(None, sat_win);
                        }
                        _ => {}
                    }
                }
                continue;
            }

            // Clicking a ready satellite surface engages capture and focuses this exact instance
            // while allowing the single click through; hover and unfocused wheel never engage.
            let sat_click = !over_bar
                && raw_events.iter().any(|ev| {
                    matches!(
                        ev,
                        egui::Event::PointerButton {
                            pos, pressed: true, ..
                        } if image_rect.contains(*pos)
                    )
                });
            if sat_click && binding_ready && sat_has_frame {
                self.apply_satellite_focus_change_with_lifecycle(
                    session_id, display_id, lifecycle, true,
                );
                let target = ControlTarget {
                    session: session_id,
                    window: sat_win,
                    display_id,
                    binding_generation: generation,
                };
                self.engage_window_capture(target);
            }

            let is_sat_captured = self.input_targets.captured_target().is_some_and(|t| {
                t.session == session_id && t.display_id == display_id && t.window == sat_win
            });

            if !is_sat_captured {
                // While uncaptured, still honor operator chords (`⌃⌥⇧ + key`).
                let (actions, _) =
                    self.mac_keymap
                        .process_events(&raw_events, mapping, false, false, None);
                for act in actions {
                    if let PipelineAction::Operator(op) = act {
                        self.execute_operator_action(op, sat_win);
                    }
                }
                continue;
            }

            let mut pointer_down = self.sessions[idx]
                .satellite_pointer_down
                .contains(&display_id);
            let mut clamp_drag =
                pointer_down || dragged || self.sessions[idx].held_inputs.held_button_count() > 0;
            let mut pointer_raw: Vec<egui::Event> = Vec::new();
            let mut non_pointer_raw: Vec<egui::Event> = Vec::new();
            let mut sat_drag_updates: Vec<(bool, prismadesk_proto::MouseButton)> = Vec::new();

            for ev in raw_events {
                match &ev {
                    egui::Event::PointerButton {
                        pos,
                        button,
                        pressed: true,
                        ..
                    } => {
                        if !over_bar && (focused || hovered) && image_rect.contains(*pos) {
                            self.sessions[idx].satellite_pointer_down.insert(display_id);
                            pointer_down = true;
                            clamp_drag = true;
                            sat_drag_updates.push((true, input::mouse_button(*button)));
                            pointer_raw.push(ev);
                        }
                    }
                    egui::Event::PointerButton {
                        button,
                        pressed: false,
                        ..
                    } => {
                        if pointer_down || dragged || (!over_bar && (focused || hovered)) {
                            sat_drag_updates.push((false, input::mouse_button(*button)));
                            pointer_raw.push(ev);
                        }
                        self.sessions[idx]
                            .satellite_pointer_down
                            .remove(&display_id);
                        pointer_down = false;
                    }
                    egui::Event::PointerMoved(_) => {
                        if pointer_down || dragged || (!over_bar && (focused || hovered)) {
                            pointer_raw.push(ev);
                        }
                    }
                    egui::Event::MouseWheel { .. } => {
                        // Wheel only forwards while this satellite already owns focus; unfocused
                        // scroll never steals focus or activates the window.
                        if !over_bar && focused && hovered {
                            pointer_raw.push(ev);
                        }
                    }
                    egui::Event::PointerGone => {
                        if pointer_down {
                            self.sessions[idx]
                                .satellite_pointer_down
                                .remove(&display_id);
                            pointer_down = false;
                        }
                        if !over_bar && (focused || hovered) {
                            pointer_raw.push(ev);
                        }
                    }
                    egui::Event::Key { .. }
                    | egui::Event::Copy
                    | egui::Event::Cut
                    | egui::Event::Paste(_)
                    | egui::Event::Ime(_)
                    | egui::Event::Text(_) => {
                        if focused {
                            non_pointer_raw.push(ev);
                        }
                    }
                    _ => {}
                }
            }

            for (pressed, btn) in sat_drag_updates {
                if pressed {
                    let drag = self.active_drag.get_or_insert_with(|| ActiveDragState {
                        session: session_id,
                        origin_window: sat_win,
                        origin_display_id: display_id,
                        buttons: Vec::new(),
                    });
                    drag.press(btn);
                } else if let Some(drag) = &mut self.active_drag
                    && drag.release(btn)
                {
                    self.active_drag = None;
                }
            }

            if !pointer_raw.is_empty() && image_rect.width() > 0.0 && image_rect.height() > 0.0 {
                let viewer = &mut self.sessions[idx];
                let sat_origin = viewer.satellite_viewport_origins.get(&display_id).copied();
                let pointer_tracker = viewer.satellite_pointers.entry(display_id).or_default();
                let translated = translate_satellite_viewport_events(
                    &pointer_raw,
                    image_rect,
                    display_id,
                    sat_origin,
                    &viewer.global_surface_rects,
                    pointer_tracker,
                    clamp_drag,
                );
                for input_ev in translated {
                    viewer.satellites.emit_viewport_input(
                        u64::from(display_id),
                        generation,
                        lifecycle,
                        input_ev,
                    );
                }
                self.drain_and_dispatch_satellite_events();
            }

            if !non_pointer_raw.is_empty() {
                let current_target = self.input_targets.captured_target();
                let (actions, _) = self.mac_keymap.process_events(
                    &non_pointer_raw,
                    mapping,
                    false,
                    true,
                    current_target,
                );
                let mut pending_emit: Vec<InputEvent> = Vec::new();
                let flush_emit = |this: &mut Self, pending: &mut Vec<InputEvent>| {
                    if pending.is_empty() {
                        return;
                    }
                    let batch = std::mem::take(pending);
                    if let Some(viewer) = this.sessions.get(idx) {
                        for input_ev in batch {
                            viewer.satellites.emit_viewport_input(
                                u64::from(display_id),
                                generation,
                                lifecycle,
                                input_ev,
                            );
                        }
                    }
                    this.drain_and_dispatch_satellite_events();
                };
                for act in actions {
                    match act {
                        PipelineAction::RemoteInput(ev) => pending_emit.push(ev),
                        PipelineAction::RemoteCopyTriggered
                        | PipelineAction::RemoteCutTriggered => {
                            flush_emit(self, &mut pending_emit);
                            let local_seq = self.local_clipboard.change_count();
                            let now = Instant::now();
                            if let Some(viewer) = self.sessions.get_mut(idx) {
                                viewer
                                    .clipboard_tracker
                                    .note_remote_copy_triggered(sat_win, local_seq, now);
                            }
                        }
                        PipelineAction::SmartPaste => {
                            flush_emit(self, &mut pending_emit);
                            self.trigger_smart_paste(sat_win);
                        }
                        PipelineAction::Operator(op) => {
                            flush_emit(self, &mut pending_emit);
                            self.execute_operator_action(op, sat_win);
                        }
                        PipelineAction::DismissMenu => {
                            flush_emit(self, &mut pending_emit);
                            self.menu_dismiss.arm_escape();
                            self.open_or_switch_session_popover(None, sat_win);
                        }
                    }
                }
                flush_emit(self, &mut pending_emit);
            }
        }

        self.drain_and_dispatch_satellite_events();
        if let Some(idx) = toggle_audio_session_idx {
            self.toggle_audio_mute_for_index(idx);
        }
        if let Some(idx) = toggle_privacy_session_idx
            && let Some(v) = self.sessions.get_mut(idx)
        {
            request_privacy_mode(v);
        }
        if let Some(idx) = send_cad_session_idx
            && let Some(v) = self.sessions.get(idx)
        {
            let _ = v
                .remote
                .session
                .send_control(ControlMessage::Power(HostPowerCommand::SendCtrlAltDel));
        }
        if let Some(idx) = disconnect_session_idx {
            self.disconnect_session(idx);
            return;
        }
        if let Some(idx) = exit_projection_session {
            self.exit_active_projection(Some(idx));
        }
    }
}

impl eframe::App for DesktopApp {
    /// Polls worker/discovery state, draws either the immersive fullscreen remote canvas or the
    /// normal top bar plus selected page, paints the auto-hiding foreground pin bar when
    /// revealed, drives cross-platform viewport satellite windows, and schedules the next repaint.
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll();
        for viewer in &self.sessions {
            viewer.remote.cursor.set_hardware_cursor_active(false);
        }
        let mut main_sw_cursor_session: Option<SessionId> = None;
        if ui.input(|i| i.viewport().fullscreen) == Some(true) {
            self.fullscreen_sequencer
                .notify_entered_root(Instant::now());
        }
        // Auto-exit fullscreen or active projection whenever the remote session or page is gone
        // so the operator can never be stranded in a chrome-less window.
        if self.fullscreen && (self.page != Page::Remote || self.sessions.is_empty()) {
            self.set_fullscreen(false);
        }
        if self.root_projection_active() && self.sessions.is_empty() {
            self.exit_active_projection(None);
        }
        let prev_page = self.page;
        let _ = prev_page;
        let mut pin_bar_needs_tick = false;
        if self.page == Page::Remote {
            self.session_popover = self.session_popover.filter(|_| !self.sessions.is_empty());
            if self.sessions.is_empty() {
                self.active_bar_rect = None;
                self.active_popover_rect = None;
                self.pin_bar.reset();
                self.pin_bar_rect = None;
                egui::CentralPanel::default()
                    .frame(egui::Frame::new().fill(theme::BG_APP))
                    .show(ui, |ui| {
                        self.draw_disconnected_session_card(ui);
                    });
            } else {
                self.sync_active_session_idx();
                let disconnected = self.sessions[self.active_session_idx]
                    .remote
                    .recovery
                    .phase()
                    == ConnectionPhase::Disconnected;
                if disconnected {
                    self.active_bar_rect = None;
                    self.active_popover_rect = None;
                    egui::CentralPanel::default()
                        .frame(egui::Frame::new().fill(theme::BG_APP))
                        .show(ui, |ui| {
                            self.draw_disconnected_session_card(ui);
                        });
                } else {
                    pin_bar_needs_tick = self.update_pin_bar_gate(ui.ctx().content_rect());
                    egui::CentralPanel::no_frame().show(ui, |ui| {
                        if self.remote_canvas(ui) {
                            main_sw_cursor_session =
                                Some(self.sessions[self.active_session_idx].session_id);
                        }
                    });
                    let show_bar = if self.immersive_active() {
                        self.pin_bar.is_visible() || self.session_popover.is_some()
                    } else {
                        self.windowed_pin_bar.is_visible() || self.session_popover.is_some()
                    };
                    if show_bar {
                        self.draw_unified_session_bar(ui.ctx());
                        self.pin_bar_rect = self.active_bar_rect;
                    } else {
                        self.active_bar_rect = None;
                        self.active_popover_rect = None;
                        self.pin_bar_rect = None;
                        session_bar::draw_top_hot_zone_hint(
                            ui.ctx(),
                            ui.ctx().content_rect(),
                            "main",
                        );
                    }
                }
            }
        } else {
            self.session_popover = None;
            self.active_bar_rect = None;
            self.active_popover_rect = None;
            self.pin_bar.reset();
            self.pin_bar_rect = None;
            self.draw_connection_center_shell(ui);
        }
        if self.rdp_block_dialog.is_some() {
            self.draw_rdp_block_dialog(ui.ctx());
        } else if self.projection_editor.is_some() {
            self.draw_projection_editor(ui.ctx());
        } else if self.peer_editor_dialog.is_some() {
            self.draw_peer_editor_dialog(ui.ctx());
        } else if self.password_prompt_dialog.is_some() {
            self.draw_password_prompt_dialog(ui.ctx());
        } else if self.quick_connect_dialog.is_some() {
            self.draw_quick_connect_dialog(ui.ctx());
        } else if let Some(attempt) = &self.connecting
            && self.page != Page::Remote
        {
            dialogs::draw_connecting_modal(ui.ctx(), &attempt.label);
        }
        self.draw_window_toast(ui.ctx(), WindowInstance::Main);
        self.draw_viewport_satellites(ui.ctx(), main_sw_cursor_session);
        let has_viewport_satellites = self
            .sessions
            .iter()
            .any(|v| v.satellites_open && !v.satellites.viewport_windows().is_empty());
        let any_sat_bar_tick = self.sessions.iter().any(|v| {
            v.satellite_pin_bars
                .values()
                .any(EdgeHoverGate::needs_fast_tick)
        });
        // Peers, status and stats change without input; keep the window ticking, and poll the
        // pin-bar hover/linger timers, fullscreen sequencer or viewport satellites at ~60 Hz.
        let repaint_after = if pin_bar_needs_tick
            || self.pin_bar.needs_fast_tick()
            || self.windowed_pin_bar.needs_fast_tick()
            || self.connecting.is_some()
            || has_viewport_satellites
            || any_sat_bar_tick
            || self.fullscreen_sequencer.is_busy()
        {
            Duration::from_millis(16)
        } else {
            Duration::from_millis(250)
        };
        self.ctx.request_repaint_after(repaint_after);
    }

    /// Intercepts raw input before egui processes it to capture the remote keyboard and pointer.
    ///
    /// Handles OS focus loss, the global `Ctrl+Alt+Shift+B` broadcast toggle,
    /// `Ctrl+Alt+Shift+F` fullscreen toggle and `Ctrl+Alt+Shift+Escape` uncapture hotkeys,
    /// first-click capture inside a screen tile, per-tile pointer translation, keyboard/IME
    /// forwarding and OS paste synthesis. Pointer events over the revealed immersive pin bar are
    /// left for egui widgets instead of being translated to the remote host.
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        // Consume one-shot closing gestures (Esc-up / pointer-up) from a just-closed local menu.
        raw_input
            .events
            .retain(|ev| !self.menu_dismiss.consume_event(ev));

        // Track the physical pointer even while captured so the immersive top-edge reveal gate
        // still observes motion up to the screen edge.
        for event in &raw_input.events {
            match event {
                egui::Event::PointerMoved(pos) | egui::Event::PointerButton { pos, .. } => {
                    self.raw_pointer_pos = Some(*pos);
                }
                egui::Event::PointerGone => {
                    self.raw_pointer_pos = None;
                }
                _ => {}
            }
        }

        let lost_focus = raw_input
            .events
            .iter()
            .any(|ev| matches!(ev, egui::Event::WindowFocused(false)));
        let gained_focus = raw_input
            .events
            .iter()
            .any(|ev| matches!(ev, egui::Event::WindowFocused(true)));
        let main_click = raw_input
            .events
            .iter()
            .any(|ev| matches!(ev, egui::Event::PointerButton { pressed: true, .. }));
        if !lost_focus && (gained_focus || main_click) {
            self.handle_main_focus_change(true);
        }

        // 1. On OS focus loss, release the previous target and held modifiers immediately;
        //    if focus did not transfer to a same-session satellite drag, reset keymap & capture.
        if lost_focus {
            let old_route = self.target_route();
            let old_focus = self.input_targets.focus_owner();
            let drag_sid = self.active_drag.as_ref().map(|d| d.session);
            self.input_targets.on_main_focus_with_drag(false, drag_sid);
            if let Some(grabber) = &self.chord_grabber {
                grabber.set_grab_enabled(false);
            }
            self.release_after_target_change(old_route, old_focus);
            self.sync_stale_satellite_input_gates();
            let focus_owner = self.input_targets.focus_owner();
            if focus_owner.is_none() {
                self.mac_keymap.reset();
                self.active_drag = None;
            }
            for viewer in &mut self.sessions {
                if should_release_viewer_on_main_focus_loss(focus_owner, viewer.session_id) {
                    release_viewer_input(viewer, false);
                } else if self.input_targets.captured_target().is_none() {
                    viewer.captured = false;
                }
            }
            return;
        }

        if self.has_modal_open() || self.page != Page::Remote || self.sessions.is_empty() {
            return;
        }
        self.sync_active_session_idx();

        let bar_click_rect = self.active_bar_rect.map(|rect| rect.expand(4.0));
        let popover_click_rect = self
            .session_popover
            .and(self.active_popover_rect)
            .map(|rect| rect.expand(6.0));
        let point_in_session_chrome = |pos: egui::Pos2| {
            bar_click_rect.is_some_and(|rect| rect.contains(pos))
                || popover_click_rect.is_some_and(|rect| rect.contains(pos))
        };
        let mapping = self.resolved_keyboard_mapping_for(&self.sessions[self.active_session_idx]);

        // 2. When a local menu/popover is open, only `⌃⌥⇧Esc` (explicit release) and bare `Esc`
        //    or clicking outside (dismiss menu) are recognized; ordinary keys never leak remotely.
        if self.session_popover.is_some() {
            let (actions, consumed) =
                self.mac_keymap
                    .process_events(&raw_input.events, mapping, true, false, None);
            let mut release_now = false;
            let mut dismiss_esc = false;
            for act in actions {
                match act {
                    PipelineAction::Operator(OperatorAction::ReleaseCapture) => release_now = true,
                    PipelineAction::DismissMenu => dismiss_esc = true,
                    _ => {}
                }
            }
            let esc_up_in_batch = raw_input.events.iter().any(|ev| {
                matches!(
                    ev,
                    egui::Event::Key {
                        key: egui::Key::Escape,
                        pressed: false,
                        ..
                    }
                )
            });
            let mut idx = 0usize;
            raw_input.events.retain(|_| {
                let drop = consumed.get(idx).copied().unwrap_or(false);
                idx += 1;
                !drop
            });
            if release_now {
                self.explicit_release_capture();
                return;
            }
            if dismiss_esc {
                if !esc_up_in_batch {
                    self.menu_dismiss.arm_escape();
                }
                self.open_or_switch_session_popover(None, WindowInstance::Main);
                return;
            }
            let outside_btn = raw_input.events.iter().find_map(|ev| match ev {
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed: true,
                    ..
                } if !point_in_session_chrome(*pos) => Some(*button),
                _ => None,
            });
            if let Some(btn) = outside_btn {
                let btn_up_in_batch = raw_input.events.iter().any(|ev| {
                    matches!(
                        ev,
                        egui::Event::PointerButton {
                            button,
                            pressed: false,
                            ..
                        } if *button == btn
                    )
                });
                if !btn_up_in_batch {
                    self.menu_dismiss.arm_pointer_button(btn);
                }
                self.open_or_switch_session_popover(None, WindowInstance::Main);
            }
            return;
        }

        let pin_bar_click_rect = self.active_bar_rect.map(|rect| rect.expand(4.0));
        let raw_pointer_pos = self.raw_pointer_pos;
        let track_rects = self.sessions[self.active_session_idx].track_rects.clone();

        // 3. Determine whether main window owns explicit capture. Hovering, moving, scrolling,
        //    or gaining focus never engages capture; only clicking a ready remote frame does.
        let captured_on_main = self
            .input_targets
            .captured_target()
            .is_some_and(|t| matches!(t.window, WindowInstance::Main));
        let mut engage_on_click = None;
        if !captured_on_main {
            engage_on_click = raw_input.events.iter().find_map(|event| match event {
                egui::Event::PointerButton {
                    pos, pressed: true, ..
                } if !pin_bar_click_rect.is_some_and(|rect| rect.contains(*pos)) => {
                    self.current_main_ready_target(Some(*pos))
                }
                _ => None,
            });
            if let Some(target) = engage_on_click {
                self.engage_window_capture(target);
            }
        }
        let main_is_captured = engage_on_click.is_some()
            || self
                .input_targets
                .captured_target()
                .is_some_and(|t| matches!(t.window, WindowInstance::Main));

        if !main_is_captured {
            // While uncaptured, still recognize operator hotkeys (`⌃⌥⇧ + key`) without touching
            // ordinary keys or local Mac shortcuts.
            let (actions, consumed) =
                self.mac_keymap
                    .process_events(&raw_input.events, mapping, false, false, None);
            let mut idx = 0usize;
            raw_input.events.retain(|_| {
                let drop = consumed.get(idx).copied().unwrap_or(false);
                idx += 1;
                !drop
            });
            for act in actions {
                if let PipelineAction::Operator(op) = act {
                    self.execute_operator_action(op, WindowInstance::Main);
                }
            }
            return;
        }

        if track_rects.is_empty() {
            return;
        }

        let current_target = self.input_targets.captured_target();
        let active_sid = self.sessions[self.active_session_idx].session_id;

        // 4. Process pointer events directly against ready tiles (preserving intra-session cross-
        //    viewport drags) while collecting keyboard/shortcut/copy/cut/paste/IME events in their
        //    original arrival order for `MacInputPipeline`.
        let mut pointer_events: Vec<InputEvent> = Vec::new();
        let mut non_pointer_events: Vec<egui::Event> = Vec::new();
        let mut non_pointer_indices: Vec<usize> = Vec::new();
        let mut drop_mask = vec![false; raw_input.events.len()];
        let mut drag_updates: Vec<(bool, prismadesk_proto::MouseButton, u32)> = Vec::new();

        {
            let active = &mut self.sessions[self.active_session_idx];
            let mut pointer = std::mem::take(&mut active.pointer);
            let mut active_surface = active.surface_id;
            let mut drag_buttons_down = active.held_inputs.held_button_count();
            let main_origin = active.main_viewport_inner_origin;
            let global_surfaces = &active.global_surface_rects;

            for (ev_idx, event) in raw_input.events.iter().enumerate() {
                match event {
                    egui::Event::PointerMoved(pos) => {
                        let dragging = drag_buttons_down > 0;
                        if !dragging && pin_bar_click_rect.is_some_and(|rect| rect.contains(*pos)) {
                            continue;
                        } else if let Some((_tid, surface_id, tile_rect, _nx, _ny)) =
                            map_pointer_to_tile(&track_rects, *pos)
                        {
                            active_surface = surface_id;
                            let translated = input::translate_with_clamp(
                                std::slice::from_ref(event),
                                tile_rect,
                                surface_id,
                                &mut pointer,
                                dragging,
                            );
                            pointer_events.extend(translated);
                            drop_mask[ev_idx] = true;
                        } else if dragging
                            && let Some(origin) = main_origin
                            && let Some((target_surface, norm_x, norm_y)) =
                                resolve_cross_viewport_drag_point(
                                    origin + pos.to_vec2(),
                                    active_surface as u32,
                                    global_surfaces,
                                )
                        {
                            active_surface = target_surface;
                            pointer.set_last_position(Some(*pos));
                            pointer_events.push(InputEvent::MouseMoveAbsolute {
                                surface_id: target_surface,
                                norm_x,
                                norm_y,
                            });
                            drop_mask[ev_idx] = true;
                        } else if dragging
                            && let Some((_tid, surface_id, tile_rect)) = track_rects
                                .iter()
                                .find(|(_, (sid, _))| u64::from(*sid) == active_surface)
                                .map(|(&tid, &(sid, rect))| (tid, u64::from(sid), rect))
                        {
                            let translated = input::translate_with_clamp(
                                std::slice::from_ref(event),
                                tile_rect,
                                surface_id,
                                &mut pointer,
                                true,
                            );
                            pointer_events.extend(translated);
                            drop_mask[ev_idx] = true;
                        }
                    }
                    egui::Event::PointerButton {
                        pos,
                        button,
                        pressed,
                        ..
                    } => {
                        let dragging = drag_buttons_down > 0;
                        let is_release = !*pressed;
                        if !(dragging && is_release)
                            && pin_bar_click_rect.is_some_and(|rect| rect.contains(*pos))
                        {
                            continue;
                        } else if let Some((_tid, surface_id, tile_rect, _nx, _ny)) =
                            map_pointer_to_tile(&track_rects, *pos)
                        {
                            if *pressed {
                                drag_buttons_down += 1;
                            } else {
                                drag_buttons_down = drag_buttons_down.saturating_sub(1);
                            }
                            active_surface = surface_id;
                            drag_updates.push((
                                *pressed,
                                input::mouse_button(*button),
                                surface_id as u32,
                            ));
                            let translated = input::translate_with_clamp(
                                std::slice::from_ref(event),
                                tile_rect,
                                surface_id,
                                &mut pointer,
                                dragging && is_release,
                            );
                            pointer_events.extend(translated);
                            drop_mask[ev_idx] = true;
                        } else if dragging
                            && is_release
                            && let Some(origin) = main_origin
                            && let Some((target_surface, norm_x, norm_y)) =
                                resolve_cross_viewport_drag_point(
                                    origin + pos.to_vec2(),
                                    active_surface as u32,
                                    global_surfaces,
                                )
                        {
                            drag_buttons_down = drag_buttons_down.saturating_sub(1);
                            active_surface = target_surface;
                            drag_updates.push((
                                false,
                                input::mouse_button(*button),
                                target_surface as u32,
                            ));
                            pointer.set_last_position(Some(*pos));
                            pointer_events.push(InputEvent::MouseMoveAbsolute {
                                surface_id: target_surface,
                                norm_x,
                                norm_y,
                            });
                            pointer_events.push(InputEvent::MouseButton {
                                surface_id: target_surface,
                                button: input::mouse_button(*button),
                                pressed: false,
                            });
                            drop_mask[ev_idx] = true;
                        } else if dragging
                            && is_release
                            && let Some((_tid, surface_id, tile_rect)) = track_rects
                                .iter()
                                .find(|(_, (sid, _))| u64::from(*sid) == active_surface)
                                .map(|(&tid, &(sid, rect))| (tid, u64::from(sid), rect))
                        {
                            drag_buttons_down = drag_buttons_down.saturating_sub(1);
                            drag_updates.push((
                                false,
                                input::mouse_button(*button),
                                surface_id as u32,
                            ));
                            let translated = input::translate_with_clamp(
                                std::slice::from_ref(event),
                                tile_rect,
                                surface_id,
                                &mut pointer,
                                true,
                            );
                            pointer_events.extend(translated);
                            drop_mask[ev_idx] = true;
                        }
                    }
                    egui::Event::MouseWheel { .. } => {
                        let over_pin_bar = pin_bar_click_rect.is_some_and(|rect| {
                            raw_pointer_pos.is_some_and(|pos| rect.contains(pos))
                        });
                        if over_pin_bar {
                            continue;
                        } else if let Some(last_pos) = pointer.last_position()
                            && let Some((_tid, surface_id, tile_rect, _nx, _ny)) =
                                map_pointer_to_tile(&track_rects, last_pos)
                        {
                            active_surface = surface_id;
                            let translated = input::translate(
                                std::slice::from_ref(event),
                                tile_rect,
                                surface_id,
                                &mut pointer,
                            );
                            pointer_events.extend(translated);
                            drop_mask[ev_idx] = true;
                        }
                    }
                    egui::Event::PointerGone => {
                        let dummy_rect = egui::Rect::ZERO;
                        let _ = input::translate(
                            std::slice::from_ref(event),
                            dummy_rect,
                            active_surface,
                            &mut pointer,
                        );
                        drop_mask[ev_idx] = true;
                    }
                    egui::Event::Key { .. }
                    | egui::Event::Copy
                    | egui::Event::Cut
                    | egui::Event::Paste(_)
                    | egui::Event::Ime(_)
                    | egui::Event::Text(_) => {
                        non_pointer_events.push(event.clone());
                        non_pointer_indices.push(ev_idx);
                    }
                    _ => {}
                }
            }
            active.surface_id = active_surface;
            active.pointer = pointer;
        }

        for (pressed, btn, did) in drag_updates {
            if pressed {
                let drag = self.active_drag.get_or_insert_with(|| ActiveDragState {
                    session: active_sid,
                    origin_window: WindowInstance::Main,
                    origin_display_id: did,
                    buttons: Vec::new(),
                });
                drag.press(btn);
            } else if let Some(drag) = &mut self.active_drag
                && drag.release(btn)
            {
                self.active_drag = None;
            }
        }

        let (pipeline_actions, consumed) = self.mac_keymap.process_events(
            &non_pointer_events,
            mapping,
            false,
            true,
            current_target,
        );
        for (k, &is_consumed) in consumed.iter().enumerate() {
            if is_consumed {
                drop_mask[non_pointer_indices[k]] = true;
            }
        }
        let mut ev_idx = 0usize;
        raw_input.events.retain(|_| {
            let drop = drop_mask.get(ev_idx).copied().unwrap_or(false);
            ev_idx += 1;
            !drop
        });

        // Send pointer events to the active session first.
        if !pointer_events.is_empty() {
            self.dispatch_coalesced_input_batch(self.active_session_idx, false, &pointer_events);
        }

        // Flush ordered keyboard, shortcut, copy/cut confirmation, smart-paste, and operator
        // actions strictly in arrival order so pastes and surrounding keys never reorder.
        let mut pending_remote: Vec<InputEvent> = Vec::new();
        let flush_remote = |this: &mut Self, pending: &mut Vec<InputEvent>| {
            if pending.is_empty() {
                return;
            }
            let batch = std::mem::take(pending);
            if let Some((active_idx, broadcast)) = this.input_dispatch_target() {
                this.dispatch_ordered_input(active_idx, broadcast, &batch);
            }
        };
        for act in pipeline_actions {
            match act {
                PipelineAction::RemoteInput(ev) => pending_remote.push(ev),
                PipelineAction::RemoteCopyTriggered | PipelineAction::RemoteCutTriggered => {
                    flush_remote(self, &mut pending_remote);
                    let local_seq = self.local_clipboard.change_count();
                    let now = Instant::now();
                    if let Some((target_idx, _)) = self.input_dispatch_target()
                        && let Some(viewer) = self.sessions.get_mut(target_idx)
                    {
                        viewer.clipboard_tracker.note_remote_copy_triggered(
                            WindowInstance::Main,
                            local_seq,
                            now,
                        );
                    }
                }
                PipelineAction::SmartPaste => {
                    flush_remote(self, &mut pending_remote);
                    self.trigger_smart_paste(WindowInstance::Main);
                }
                PipelineAction::Operator(op) => {
                    flush_remote(self, &mut pending_remote);
                    self.execute_operator_action(op, WindowInstance::Main);
                }
                PipelineAction::DismissMenu => {
                    flush_remote(self, &mut pending_remote);
                    self.menu_dismiss.arm_escape();
                    self.open_or_switch_session_popover(None, WindowInstance::Main);
                }
            }
        }
        flush_remote(self, &mut pending_remote);
    }

    /// Gracefully preempts active host sessions, stops the host agent, and sweeps any persisted
    /// IDD leases on normal application exit so virtual displays are not left orphaned.
    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
        #[cfg(target_os = "macos")]
        if let Some(gl) = gl {
            self.mac_gl_renderer.lock().destroy(gl);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = gl;
        crate::host::session::preempt_all_active_sessions();
        let _ = self.agent.take();
        #[cfg(windows)]
        {
            let _ = prismadesk_host::virtual_display::sweep_persisted_idd_leases(
                prismadesk_host::virtual_display::DEFAULT_IDD_PIPE_PATH,
                true,
            );
        }
    }
}

/// Sink that receives drained chord-grabber events in their original arrival order.
trait GrabbedEventSink {
    /// Sends one contiguous run of forwarded remote keys.
    fn send_grabbed_keys(&mut self, batch: &[InputEvent]);
    /// Applies one operator shortcut action after any earlier keys have been flushed.
    fn apply_operator_action(&mut self, action: OperatorHotkeyAction);
}

/// Keeps only local cleanup events that must still run after the grabber was disabled for this
/// tick: remote key releases already recorded by the hook and `ReleaseCapture`.
///
/// Remote key presses and every other operator shortcut are dropped so a disabled grabber can
/// never inject new remote-side operations while the input gate is closed.
fn filter_grabbed_events_for_disabled_grabber(
    events: impl IntoIterator<Item = GrabbedEvent>,
) -> Vec<GrabbedEvent> {
    events
        .into_iter()
        .filter(|event| {
            matches!(
                event,
                GrabbedEvent::RemoteKey { pressed: false, .. }
                    | GrabbedEvent::OperatorAction(OperatorHotkeyAction::ReleaseCapture)
            )
        })
        .collect()
}

/// Delivers drained chord events strictly in arrival order.
///
/// Contiguous remote keys accumulate into one batch that is flushed before every operator
/// action and once more at the end of the drain. This keeps the order recorded by the hook:
/// modifier releases and keys recorded before a `SelectDisplay` chord reach the remote host
/// before the switch starts, while keys recorded after the action are dispatched afterwards and
/// therefore observe the new routing and display-switch pause state.
fn dispatch_grabbed_events(
    events: impl IntoIterator<Item = GrabbedEvent>,
    sink: &mut impl GrabbedEventSink,
) {
    let mut pending: Vec<InputEvent> = Vec::new();
    for event in events {
        match event {
            GrabbedEvent::RemoteKey {
                scancode,
                vk_code,
                pressed,
                is_extended,
            } => pending.push(InputEvent::KeyboardKey {
                scancode,
                vk_code,
                pressed,
                is_extended,
            }),
            GrabbedEvent::OperatorAction(action) => {
                if !pending.is_empty() {
                    sink.send_grabbed_keys(&pending);
                    pending.clear();
                }
                sink.apply_operator_action(action);
            }
        }
    }
    if !pending.is_empty() {
        sink.send_grabbed_keys(&pending);
    }
}

impl GrabbedEventSink for DesktopApp {
    fn send_grabbed_keys(&mut self, batch: &[InputEvent]) {
        if !self.sessions.is_empty()
            && let Some((active_idx, broadcast)) = self.input_dispatch_target()
        {
            self.dispatch_input_batch(active_idx, broadcast, batch);
        }
    }

    fn apply_operator_action(&mut self, action: OperatorHotkeyAction) {
        match action {
            // Local cleanup exception: only releases local capture/grabber state.
            OperatorHotkeyAction::ReleaseCapture => self.release_captured_modifiers(),
            // Local route exception: toggles the local broadcast scope and releases the
            // previous target(s) itself without sending a remote payload.
            OperatorHotkeyAction::ToggleBroadcastAll => {
                self.toggle_broadcast_input();
            }
            // Remote-side shortcuts resolve their targets through `target_route()` so focus
            // (focused satellite vs active tab) and satellite readiness gate them; an unready
            // focused satellite yields no targets instead of falling back to the active tab.
            OperatorHotkeyAction::TogglePrivacyMode => {
                for idx in self.routed_operator_target_indices() {
                    if let Some(v) = self.sessions.get_mut(idx) {
                        request_privacy_mode(v);
                    }
                }
            }
            OperatorHotkeyAction::PullRemoteClipboard => {
                self.trigger_manual_pull_clipboard(WindowInstance::Main, None);
            }
            OperatorHotkeyAction::PushLocalClipboard => {
                self.push_local_clipboard_to_targets();
            }
            OperatorHotkeyAction::ToggleAudioMute => {
                for idx in self.routed_operator_target_indices() {
                    self.toggle_audio_mute_for_index(idx);
                }
            }
            // Local window-management exception: resolves the focused satellite's session
            // instead of the active tab and only opens/closes local native windows.
            OperatorHotkeyAction::ToggleNativeSatelliteWindows => {
                self.toggle_active_satellite_windows();
            }
            // Local window-management exception: toggles the focused satellite window's
            // borderless fullscreen or the local cockpit viewport; sends no remote payload.
            OperatorHotkeyAction::ToggleFullscreen => {
                // The global low-level hook swallows Ctrl+Alt+Shift+F even while a native
                // satellite window has focus, so route it to that satellite when one is
                // focused; otherwise toggle the main cockpit window.
                if let Some((session_id, display_id)) = self.input_targets.focused_satellite() {
                    if let Some(viewer) = self.sessions.iter().find(|v| v.session_id == session_id)
                    {
                        viewer.satellites.toggle_fullscreen(display_id);
                    }
                } else {
                    self.toggle_fullscreen();
                }
            }
            OperatorHotkeyAction::SendCtrlAltDel => {
                self.send_target_control(ControlMessage::Power(HostPowerCommand::SendCtrlAltDel));
            }
            // Local display-selection exception: resolves the focused satellite's session and
            // switches the local layout/subscription (releasing held input first); not a
            // direct remote payload.
            OperatorHotkeyAction::SelectDisplay(slot_num) => {
                let all_at_once = self.cfg.multi_screen_all_at_once;
                let session_ids: Vec<SessionId> =
                    self.sessions.iter().map(|v| v.session_id).collect();
                let target_idx = display_switch_target_index(&self.input_targets, &session_ids);
                let notice = target_idx.and_then(|idx| {
                    let viewer = self.sessions.get_mut(idx)?;
                    let topo = viewer.remote.session.topology()?;
                    let preferred = viewer.remote.preferred_display_ids(&topo);
                    let ordered = display_switch::ordered_preferred_ids(&topo, &preferred);
                    let target = display_switch::selection_for_slot(&ordered, slot_num)?;
                    apply_display_selection(viewer, target, all_at_once, false, Instant::now())
                });
                if let Some(message) = notice {
                    self.notify(message, true);
                }
            }
        }
    }
}

/// Applies the per-session display-switch pause without suppressing release events.
///
/// `dispatch_input_to_sinks` calls this for every selected target, so satellite windows, the
/// global low-level keyboard hook, main-window keyboard/IME, paste synthesized keys and system
/// chords all share the same filter. Releases remain deliverable so a key, button, touch or
/// stylus contact held before the switch cannot stick on the old surface.
fn input_batch_for_display_switch(
    batch: &[InputEvent],
    paused: bool,
) -> std::borrow::Cow<'_, [InputEvent]> {
    if !paused {
        return std::borrow::Cow::Borrowed(batch);
    }
    std::borrow::Cow::Owned(
        batch
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    InputEvent::KeyboardKey { pressed: false, .. }
                        | InputEvent::MouseButton { pressed: false, .. }
                        | InputEvent::TouchPoint {
                            phase: prismadesk_proto::TouchPhase::Up
                                | prismadesk_proto::TouchPhase::Cancel,
                            ..
                        }
                        | InputEvent::StylusPen {
                            phase: prismadesk_proto::TouchPhase::Up
                                | prismadesk_proto::TouchPhase::Cancel,
                            ..
                        }
                        | InputEvent::ReleaseAllKeys
                )
            })
            .cloned()
            .collect(),
    )
}

/// Dispatches an input batch to all sessions or strictly to the active session after applying
/// each target's per-session display-switch pause filter.
///
/// Pure helper shared by the pointer, keyboard/IME, paste and system-chord paths: when
/// `broadcast` is true `send_fn` is called for every session in ascending index order, otherwise
/// only for `active_idx` when it is in range. A paused target receives only release events and
/// empty filtered batches are dropped. Does nothing for an empty batch or zero sessions.
#[cfg(test)]
pub fn dispatch_input_to_sinks(
    session_count: usize,
    active_idx: usize,
    broadcast: bool,
    batch: &[InputEvent],
    mut is_paused: impl FnMut(usize) -> bool,
    mut send_fn: impl FnMut(usize, &[InputEvent]),
) {
    if batch.is_empty() || session_count == 0 {
        return;
    }
    let mut deliver = |idx: usize, batch: &[InputEvent]| {
        let filtered = input_batch_for_display_switch(batch, is_paused(idx));
        if !filtered.is_empty() {
            send_fn(idx, filtered.as_ref());
        }
    };
    if broadcast {
        for idx in 0..session_count {
            deliver(idx, batch);
        }
    } else if active_idx < session_count {
        deliver(active_idx, batch);
    }
}

/// Returns session indices whose state is `Connected`; only these sessions may receive
/// outbound input or clipboard traffic from the UI.
fn connected_session_indices(states: &[SessionConnectionState]) -> Vec<usize> {
    states
        .iter()
        .enumerate()
        .filter_map(|(idx, state)| (*state == SessionConnectionState::Connected).then_some(idx))
        .collect()
}

/// Maps paste-key target indices (which index the connected-only clipboard target list) back
/// to real session indices. Out-of-range or non-connected indices are dropped.
fn paste_key_session_indices(connected_sessions: &[usize], paste_targets: &[usize]) -> Vec<usize> {
    paste_targets
        .iter()
        .filter_map(|&idx| connected_sessions.get(idx).copied())
        .collect()
}

/// Returns session indices whose recovery state is `Disconnected`; these sessions stay in the
/// tab list with read-only recovery information and must remain controllable from the panel.
fn disconnected_session_indices(phases: &[ConnectionPhase]) -> Vec<usize> {
    phases
        .iter()
        .enumerate()
        .filter_map(|(idx, phase)| (*phase == ConnectionPhase::Disconnected).then_some(idx))
        .collect()
}

/// Returns whether the recovery panel must be rendered independently of how many live sessions
/// remain. Entries and disconnected sessions are shown even while another session is active.
fn recovery_controls_visible(recovery_entries: usize, disconnected_sessions: usize) -> bool {
    recovery_entries > 0 || disconnected_sessions > 0
}

/// Returns whether an automatic retry is currently scheduled and can be cancelled by the
/// operator through the recovery panel.
fn can_cancel_auto_retry(retry_at: Option<Instant>) -> bool {
    retry_at.is_some()
}

/// Computes the per-tile corner diagnostic badge text, if any should be rendered.
///
/// In fullscreen (`immersive == true`), routine metrics are hidden so fine text in the remote
/// workspace is never occluded; only a genuine `TrackActivity::Stalled` condition overlays a
/// compact warning.
#[allow(clippy::too_many_arguments)]
fn tile_overlay_badge_text(
    immersive: bool,
    tile_index: usize,
    display_id: u32,
    width: u32,
    height: u32,
    refresh_hz: u16,
    track_id: u16,
    metrics: Option<&crate::viewer::track_metrics::TrackMetricsSnapshot>,
) -> Option<String> {
    let stalled = metrics.is_some_and(|m| m.activity == TrackActivity::Stalled);
    if immersive && !stalled {
        return None;
    }
    if immersive {
        let age = metrics.and_then(|m| m.output_age_ms()).unwrap_or(0);
        return Some(format!(
            "Screen #{} · 显示停滞 · Δ{}ms",
            tile_index + 1,
            age
        ));
    }
    if let Some(metrics) = metrics {
        let age = metrics
            .submitted
            .age_ms
            .map_or_else(|| "—".to_string(), |age| format!("{age}ms"));
        Some(format!(
            "Screen #{} · ID {} · {} · 收{:.0}/解{:.0}/传{:.0}/主窗提交{:.0}fps · {} · 提交Δ{} · {:?}",
            tile_index + 1,
            display_id,
            display_mode_label(width, height, refresh_hz),
            metrics.received.fps,
            metrics.decoded.fps,
            metrics.uploaded.fps,
            metrics.submitted.fps,
            format_satellite_present_status(metrics),
            age,
            metrics.activity,
        ))
    } else {
        Some(format!(
            "Screen #{} · ID {} · {} · T{}",
            tile_index + 1,
            display_id,
            display_mode_label(width, height, refresh_hz),
            track_id
        ))
    }
}

/// Dispatches an input batch only to sessions currently in `Connected`, in addition to each
/// target's display-switch pause filter. Failed or disconnected sessions never receive new
/// input or release events from the UI layer.
fn dispatch_input_to_connected_sinks(
    states: &[SessionConnectionState],
    active_idx: usize,
    broadcast: bool,
    batch: &[InputEvent],
    mut is_paused: impl FnMut(usize) -> bool,
    mut send_fn: impl FnMut(usize, &[InputEvent]),
) {
    if batch.is_empty() || states.is_empty() {
        return;
    }
    let mut deliver = |idx: usize, batch: &[InputEvent]| {
        if states.get(idx).copied() != Some(SessionConnectionState::Connected) {
            return;
        }
        let filtered = input_batch_for_display_switch(batch, is_paused(idx));
        if !filtered.is_empty() {
            send_fn(idx, filtered.as_ref());
        }
    };
    if broadcast {
        for idx in 0..states.len() {
            deliver(idx, batch);
        }
    } else if active_idx < states.len() {
        deliver(active_idx, batch);
    }
}

/// Resolves the session index targeted by number-key display switching.
///
/// Mirrors fullscreen hotkey routing: a focused satellite window's session wins over the main
/// window's active tab; when no satellite owns focus, the active tab is used.
fn display_switch_target_index(
    input_targets: &InputTargetState,
    sessions: &[SessionId],
) -> Option<usize> {
    let target = input_targets.focused_or_active_session()?;
    sessions.iter().position(|&session| session == target)
}

/// Returns the connected session indices that may receive an operator control message.
///
/// `route` selects the focused session or every session in broadcast mode, and paused focus
/// selects none. When `skip_paused` is set for remote power-class commands, sessions whose
/// display switch is still pending are skipped so the command never races the transition.
fn target_control_indices(
    states: &[SessionConnectionState],
    route: InputRoute,
    session_ids: &[SessionId],
    skip_paused: bool,
    mut is_paused: impl FnMut(usize) -> bool,
) -> Vec<usize> {
    route
        .target_indices(session_ids)
        .into_iter()
        .filter(|&idx| states.get(idx).copied() == Some(SessionConnectionState::Connected))
        .filter(|&idx| !skip_paused || !is_paused(idx))
        .collect()
}

/// Builds the fail-safe modifier key-up batch sent before uncapturing input.
///
/// Contains key-up events for `ControlLeft`, `ControlRight`, `AltLeft`, `AltRight`,
/// `ShiftLeft`, `ShiftRight`, `SuperLeft` and `SuperRight` (keys without a Win32 mapping are
/// skipped), followed by `InputEvent::ReleaseAllKeys`, so modifiers never stick on the remote
/// host.
pub fn build_modifier_release_batch() -> Vec<InputEvent> {
    use egui::Key;
    let modifiers = [
        Key::ControlLeft,
        Key::ControlRight,
        Key::AltLeft,
        Key::AltRight,
        Key::ShiftLeft,
        Key::ShiftRight,
        Key::SuperLeft,
        Key::SuperRight,
    ];
    let mut batch = Vec::with_capacity(modifiers.len() + 1);
    for key in modifiers {
        if let Some(win) = input::win32_key(key) {
            batch.push(InputEvent::KeyboardKey {
                scancode: win.scancode,
                vk_code: win.vk,
                pressed: false,
                is_extended: win.extended,
            });
        }
    }
    batch.push(InputEvent::ReleaseAllKeys);
    batch
}

/// Uncaptures a session safely by emitting `build_modifier_release_batch()` BEFORE setting `*captured = false`.
///
/// `send_fn` is invoked only when `*captured` was true, and `*captured` is cleared after
/// `send_fn` returns so the release batch is sent while the session is still marked captured.
pub fn uncapture_with_release(captured: &mut bool, mut send_fn: impl FnMut(Vec<InputEvent>)) {
    if *captured {
        send_fn(build_modifier_release_batch());
        *captured = false;
    }
}

/// Releases held inputs and modifiers on one viewer and clears its capture flag.
///
/// Every held key/button key-up is followed by all eight modifier key-ups and
/// `InputEvent::ReleaseAllKeys`. When `force` is false and the viewer is neither captured nor
/// holding inputs nothing is sent, so unrelated sessions stay silent.
fn release_viewer_input(viewer: &mut Viewer, force: bool) {
    release_viewer_holds(viewer, force);
    viewer.captured = false;
}

/// Clears a viewer's cached satellite input gate when focus no longer belongs to that viewer's
/// gated satellite display, preventing a stale gate transition on the next `poll()`.
fn sync_viewer_satellite_gate_for_focus(
    focused: Option<(SessionId, u32)>,
    viewer_session_id: SessionId,
    gate: &mut Option<(u32, u64)>,
) {
    let keep = focused.is_some_and(|(sid, did)| {
        sid == viewer_session_id && gate.is_some_and(|(gate_did, _)| gate_did == did)
    });
    if !keep {
        *gate = None;
    }
}

/// Returns `true` when main-window `WindowFocused(false)` should release a viewer's held inputs.
///
/// Delayed focus-loss notifications on the main window must not release a held drag belonging to
/// a satellite window of the same session that already claimed focus.
fn should_release_viewer_on_main_focus_loss(
    focus_owner: Option<FocusOwner>,
    viewer_session_id: SessionId,
) -> bool {
    !matches!(
        focus_owner,
        Some(FocusOwner::Satellite { session, .. }) if session == viewer_session_id
    )
}

/// Send held-key/button/touch-contact and modifier releases without changing capture ownership.
///
/// A non-empty tracker releases touch/stylus contacts, buttons and keys followed by
/// `ReleaseAllKeys`. `force` (broadcast/route transitions), capture ownership or any held input
/// also sends the modifier batch ending in `ReleaseAllKeys`, so a host that maps touch or stylus
/// contacts to the primary mouse button always receives an unambiguous fail-safe release.
fn release_viewer_holds(viewer: &mut Viewer, force: bool) {
    let had_held = !viewer.held_inputs.is_empty();
    let mut should_release = should_send_hold_release(force, viewer.captured, had_held);
    let mut held_batch = viewer.held_inputs.release_all();
    let session = Arc::clone(&viewer.remote.session);
    if session.stats().state != SessionConnectionState::Connected {
        // Failed or disconnected sessions retain only read-only recovery information; clear
        // local capture ownership without dispatching release traffic through the old session.
        viewer.captured = false;
        return;
    }
    uncapture_with_release(&mut should_release, |mod_batch| {
        let mut out = if had_held {
            std::mem::take(&mut held_batch)
        } else {
            Vec::new()
        };
        out.extend(mod_batch);
        let _ = session.send_input_batch(out);
    });
}

/// Converts the UI layout mode into the pure display-selection target.
fn selection_from_layout(layout: MonitorLayoutMode) -> DisplaySelection {
    match layout {
        MonitorLayoutMode::AllScreensWall => DisplaySelection::Wall,
        MonitorLayoutMode::SingleDisplay(display_id) => DisplaySelection::Single(display_id),
    }
}

/// Converts a pure display-selection target back into the UI layout mode.
fn layout_from_selection(selection: DisplaySelection) -> MonitorLayoutMode {
    match selection {
        DisplaySelection::Wall => MonitorLayoutMode::AllScreensWall,
        DisplaySelection::Single(display_id) => MonitorLayoutMode::SingleDisplay(display_id),
    }
}

/// Formats a selection target for banners and notices.
fn selection_label(selection: DisplaySelection) -> String {
    match selection {
        DisplaySelection::Wall => "屏幕墙".to_string(),
        DisplaySelection::Single(display_id) => format!("显示器 {display_id}"),
    }
}

/// Deduplication key for cursor updates forwarded to native satellite windows.
///
/// Includes whether a decoded bitmap was available so a later refresh for the same shape hash
/// is forwarded, and the target window generation so a replaced or recreated window receives
/// the current cursor even when pointer position and shape are unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SatelliteCursorDedupKey {
    surface_id: u64,
    x: i32,
    y: i32,
    shape_hash: u64,
    shape_available: bool,
    visible: bool,
    window_generation: Option<u64>,
}

impl SatelliteCursorDedupKey {
    /// Builds a dedup key from a cursor snapshot and the target window generation.
    fn from_snapshot(snapshot: &RemoteCursorSnapshot, window_generation: Option<u64>) -> Self {
        Self {
            surface_id: snapshot.surface_id,
            x: snapshot.x,
            y: snapshot.y,
            shape_hash: snapshot.shape_hash,
            shape_available: snapshot.shape.is_some(),
            visible: snapshot.visible,
            window_generation,
        }
    }
}

/// Returns the new dedup key when a cursor snapshot must be forwarded to satellite windows.
///
/// Snapshots without any update yet are never forwarded. Otherwise the key changes when
/// position, visibility, shape hash, bitmap availability (for example a refresh restoring a
/// previously missing bitmap) or the current window generation changes.
fn satellite_cursor_update_due(
    snapshot: &RemoteCursorSnapshot,
    previous: Option<SatelliteCursorDedupKey>,
    window_generation: Option<u64>,
) -> Option<SatelliteCursorDedupKey> {
    if !snapshot.has_updates {
        return None;
    }
    let key = SatelliteCursorDedupKey::from_snapshot(snapshot, window_generation);
    (previous != Some(key)).then_some(key)
}

/// Returns whether open satellite windows must resynchronize after a mapping receipt, a
/// usable-display-set change, or a remote topology / local monitor change.
fn should_resync_satellites(
    satellites_open: bool,
    usable_display_ids_changed: bool,
    display_delta: DisplayStateDelta,
) -> bool {
    satellites_open
        && (display_delta.mapping_receipt_changed
            || usable_display_ids_changed
            || display_delta.remote_changed
            || display_delta.local_changed)
}

/// Returns whether an `AllScreensWall` frame should keep the last valid remote subscription.
///
/// A local-only display-state change (monitor move, resize or work-area change) invalidates the
/// cached mapping report, which would otherwise make `preferred_display_ids` fall back to every
/// remote display. Under the wall that expiry keeps the previously synced usable ids so the
/// remote subscription and first-frame wait state stay untouched until a remote topology change,
/// a fresh mapping receipt (explicit remap or host reply) or an explicit user selection.
fn preserve_last_wall_subscription(
    layout: MonitorLayoutMode,
    delta: DisplayStateDelta,
    has_valid_mapping_report: bool,
) -> bool {
    layout == MonitorLayoutMode::AllScreensWall
        && delta.local_changed
        && !delta.remote_changed
        && !delta.mapping_receipt_changed
        && !has_valid_mapping_report
}

/// Returns whether the `AllScreensWall` reconciliation path may change the remote subscription.
///
/// Only a remote topology change or a fresh mapping receipt may trigger the wall resubscribe;
/// local monitor geometry/work-area changes never resubscribe the host or start a first-frame
/// wait on their own.
fn wall_resubscribe_required(
    layout: MonitorLayoutMode,
    delta: DisplayStateDelta,
    display_ids_changed: bool,
    usable_ids: &[u32],
) -> bool {
    layout == MonitorLayoutMode::AllScreensWall
        && !usable_ids.is_empty()
        && display_ids_changed
        && (delta.remote_changed || delta.mapping_receipt_changed)
}

/// Returns the requested `(track_id, decoder_generation)` binding for `display_id`.
fn track_binding_for_display(track_displays: &[(u16, u32, u64)], display_id: u32) -> (u16, u64) {
    track_displays
        .iter()
        .find(|(_, target_id, _)| *target_id == display_id)
        .map_or((display_id as u16, 0), |&(track_id, _, generation)| {
            (track_id, generation)
        })
}

/// Minimal satellite-window operations needed to reconcile track sinks with native windows.
trait SatelliteSyncBackend {
    /// Returns display IDs whose existing windows will be removed, replaced or rebound by the
    /// sync, including displays whose window switches to another track or decoder generation.
    fn displays_to_replace_or_remove(
        &self,
        displays: &[DisplayDescriptor],
        mapping_report: Option<&DisplayMappingReport>,
        track_displays: &[(u16, u32, u64)],
    ) -> Vec<u32>;
    /// Synchronizes satellite windows with the topology and mapping report.
    fn sync_topology(
        &mut self,
        displays: &[DisplayDescriptor],
        mapping_report: Option<&DisplayMappingReport>,
        track_displays: &[(u16, u32, u64)],
    ) -> Result<(), String>;
    /// Returns a frame sink for `display_id`'s current window, or `None` when absent.
    fn make_frame_sink(&self, display_id: u32) -> Option<RgbaFrameSink>;
    /// Returns a frame sink only when the window's actual binding matches the complete
    /// `(track_id, track_generation)` pair.
    ///
    /// Test backends that only model display availability keep the default delegation; the
    /// real manager overrides this with the full binding check.
    fn make_frame_sink_for(
        &self,
        display_id: u32,
        track_id: u16,
        track_generation: u64,
    ) -> Option<RgbaFrameSink> {
        let _ = (track_id, track_generation);
        self.make_frame_sink(display_id)
    }
    /// Returns the manager's final bindings after sync, including surviving rollback windows.
    /// Lightweight test backends may infer the target binding from sink availability; the real
    /// manager overrides this with its rollback-aware snapshot.
    fn window_track_bindings(&self, requested: &[(u16, u32, u64)]) -> Vec<(u16, u32, u64)> {
        requested
            .iter()
            .filter(|&&(_, display_id, _)| self.make_frame_sink(display_id).is_some())
            .copied()
            .collect()
    }
    /// Returns and clears `(track_id, display_id, track_generation)` bindings whose new or
    /// rebound windows need a fresh keyframe because no matching frame could be replayed.
    fn drain_keyframe_requests(&mut self) -> Vec<(u16, u32, u64)> {
        Vec::new()
    }
}

impl SatelliteSyncBackend for SatelliteWindowManager {
    fn displays_to_replace_or_remove(
        &self,
        displays: &[DisplayDescriptor],
        mapping_report: Option<&DisplayMappingReport>,
        track_displays: &[(u16, u32, u64)],
    ) -> Vec<u32> {
        SatelliteWindowManager::displays_to_replace_or_remove(
            self,
            displays,
            mapping_report,
            |display_id| track_binding_for_display(track_displays, display_id),
        )
    }

    fn sync_topology(
        &mut self,
        displays: &[DisplayDescriptor],
        mapping_report: Option<&DisplayMappingReport>,
        track_displays: &[(u16, u32, u64)],
    ) -> Result<(), String> {
        // Sync `SatelliteWindowManager` borderless mode before invoking backend trait.
        SatelliteWindowManager::sync_topology(
            self,
            displays,
            mapping_report,
            |display_id| track_binding_for_display(track_displays, display_id),
            self.borderless_fullscreen(),
        )
    }

    fn make_frame_sink(&self, display_id: u32) -> Option<RgbaFrameSink> {
        SatelliteWindowManager::make_frame_sink(self, display_id)
    }

    fn make_frame_sink_for(
        &self,
        display_id: u32,
        track_id: u16,
        track_generation: u64,
    ) -> Option<RgbaFrameSink> {
        SatelliteWindowManager::make_frame_sink_for(self, display_id, track_id, track_generation)
    }

    fn window_track_bindings(&self, _requested: &[(u16, u32, u64)]) -> Vec<(u16, u32, u64)> {
        SatelliteWindowManager::window_track_bindings(self)
    }

    fn drain_keyframe_requests(&mut self) -> Vec<(u16, u32, u64)> {
        SatelliteWindowManager::drain_keyframe_requests(self)
    }
}

/// Returns the configured subscription `(track_id, display_id)` pairs.
///
/// Only `active_track_ids` that still have a `track_config` are included. Decoder generations are
/// deliberately excluded: a reset or restarting decoder keeps its track configured, so the
/// display keeps its window and is rebound automatically when the decoder recovers.
fn subscribed_track_displays_from(
    active_track_ids: impl IntoIterator<Item = u16>,
    mut display_for_track: impl FnMut(u16) -> Option<u32>,
) -> Vec<(u16, u32)> {
    active_track_ids
        .into_iter()
        .filter_map(|track_id| Some((track_id, display_for_track(track_id)?)))
        .collect()
}

/// Lists the configured subscriptions currently known to the session.
fn subscribed_track_displays(viewer: &Viewer) -> Vec<(u16, u32)> {
    subscribed_track_displays_from(viewer.remote.session.active_track_ids(), |track_id| {
        viewer
            .remote
            .session
            .track_config(track_id)
            .map(|config| config.target_id as u32)
    })
}

/// Pairs configured subscriptions with each track's live decoder generation.
///
/// Tracks without a spawned decoder yet carry generation `0`, so a decoder reset and its later
/// recovery both change the applied binding and trigger a resync that rebinds sinks and requests
/// a keyframe while the window itself is retained.
fn live_track_bindings_from(
    track_displays: &[(u16, u32)],
    mut track_generation: impl FnMut(u16) -> Option<u64>,
) -> Vec<(u16, u32, u64)> {
    track_displays
        .iter()
        .map(|&(track_id, display_id)| {
            (
                track_id,
                display_id,
                track_generation(track_id).unwrap_or(0),
            )
        })
        .collect()
}

/// Lists the configured subscriptions paired with their live decoder generations.
fn live_track_bindings(viewer: &Viewer) -> Vec<(u16, u32, u64)> {
    let track_displays = subscribed_track_displays(viewer);
    live_track_bindings_from(&track_displays, |track_id| {
        viewer.remote.tracks.track_generation(track_id)
    })
}

/// Keeps only display descriptors whose output owns a configured subscribed track.
fn satellite_displays_for_tracks(
    displays: &[DisplayDescriptor],
    track_displays: &[(u16, u32)],
) -> Vec<DisplayDescriptor> {
    displays
        .iter()
        .filter(|display| {
            track_displays
                .iter()
                .any(|(_, target_id)| *target_id == display.display_id)
        })
        .cloned()
        .collect()
}

/// Selects the displays that should have satellite windows now.
///
/// Manually closed displays are skipped until the user reopens satellites or resubscribes them.
fn satellite_sync_displays(
    displays: &[DisplayDescriptor],
    track_displays: &[(u16, u32)],
    closed_displays: &BTreeSet<u32>,
) -> Vec<DisplayDescriptor> {
    satellite_displays_for_tracks(displays, track_displays)
        .into_iter()
        .filter(|display| !closed_displays.contains(&display.display_id))
        .collect()
}

/// Returns whether the configured subscription differs from the last satellite sync.
fn satellite_track_displays_changed(previous: &[(u16, u32)], current: &[(u16, u32)]) -> bool {
    let normalize = |entries: &[(u16, u32)]| {
        let mut entries = entries.to_vec();
        entries.sort_unstable();
        entries.dedup();
        entries
    };
    normalize(previous) != normalize(current)
}

/// Returns whether the live `(track_id, display_id, decoder_generation)` bindings differ from
/// the last satellite sync.
fn satellite_track_bindings_changed(
    previous: &[(u16, u32, u64)],
    current: &[(u16, u32, u64)],
) -> bool {
    let normalize = |entries: &[(u16, u32, u64)]| {
        let mut entries = entries.to_vec();
        entries.sort_unstable();
        entries.dedup();
        entries
    };
    normalize(previous) != normalize(current)
}

/// Returns whether the configured subscription or any live decoder binding changed.
fn satellite_subscription_changed(
    previous_displays: &[(u16, u32)],
    previous_bindings: &[(u16, u32, u64)],
    current_displays: &[(u16, u32)],
    current_bindings: &[(u16, u32, u64)],
) -> bool {
    satellite_track_displays_changed(previous_displays, current_displays)
        || satellite_track_bindings_changed(previous_bindings, current_bindings)
}

/// Returns whether open satellite windows must resync because the subscription or a decoder
/// binding changed.
fn satellite_track_set_changed(viewer: &Viewer) -> bool {
    let current_displays = subscribed_track_displays(viewer);
    let current_bindings = live_track_bindings_from(&current_displays, |track_id| {
        viewer.remote.tracks.track_generation(track_id)
    });
    satellite_subscription_changed(
        &viewer.satellite_track_displays,
        &viewer.satellite_track_bindings,
        &current_displays,
        &current_bindings,
    )
}

/// Builds the backoff request key for the next satellite window sync.
///
/// The key captures the ordered preferred displays, live subscribed `(track_id, display_id,
/// decoder_generation)` bindings and manually closed displays, so any subscription, decoder
/// generation, display preference or close-state change retries immediately even while a previous
/// identical request is cooling down.
fn satellite_sync_request_key(viewer: &Viewer, preferred_ids: &[u32]) -> SatelliteSyncRequestKey {
    let track_displays = subscribed_track_displays(viewer);
    let bindings = live_track_bindings_from(&track_displays, |track_id| {
        viewer.remote.tracks.track_generation(track_id)
    });
    SatelliteSyncRequestKey::new(preferred_ids, &bindings, &viewer.satellite_closed_displays)
}

/// Drops manual-close suppression for displays that lost their subscription or moved to another
/// track, so resubscribing reopens the window while an unchanged subscription stays closed until
/// the user reopens satellites.
fn prune_manually_closed_displays(
    closed_displays: &mut BTreeSet<u32>,
    previous: &[(u16, u32)],
    current: &[(u16, u32)],
) {
    closed_displays.retain(|display_id| {
        let Some((track_id, _)) = current.iter().find(|(_, target)| target == display_id) else {
            return false;
        };
        previous
            .iter()
            .find(|(_, target)| target == display_id)
            .is_some_and(|(previous_track, _)| previous_track == track_id)
    });
}

/// Clears RGBA sinks bound to tracks currently subscribed to `display_id`.
///
/// Used when the user closes a satellite window so the decoder stops pushing frames into the
/// retired window even before the next topology resync.
fn clear_satellite_display_sinks_for(
    tracks: &MultiTrackSink,
    track_displays: &[(u16, u32)],
    display_id: u32,
) {
    for (track_id, _, slot) in tracks.track_snapshots() {
        let subscribed = track_displays.iter().any(|&(subscribed_track, target)| {
            subscribed_track == track_id && target == display_id
        });
        if subscribed {
            slot.set_rgba_sink(None);
        }
    }
}

/// How a satellite input event relates to the window's current requested generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SatelliteInputAcceptance {
    /// Event carries the requested generation and may be gated normally.
    ReadyGeneration,
    /// Event carries the previously applied generation while a Rebind is pending; only release
    /// events are admitted so held keys, buttons and contacts can be released.
    ReleaseFromPreviousGeneration,
    /// Stale lifecycle or a press from a superseded generation; drop it.
    Drop,
}

/// Classifies an incoming satellite input event against the window's requested generation and
/// immutable lifecycle.
///
/// The lifecycle must always match, so events from a closed window are dropped. A mismatched
/// generation is accepted only for release events during a pending Rebind; presses from the old
/// generation stay dropped.
fn classify_satellite_input_event(
    current_generation: Option<u64>,
    current_lifecycle: Option<u64>,
    event_generation: u64,
    event_lifecycle: u64,
    is_release: bool,
) -> SatelliteInputAcceptance {
    if current_lifecycle != Some(event_lifecycle) {
        return SatelliteInputAcceptance::Drop;
    }
    if current_generation == Some(event_generation) {
        return SatelliteInputAcceptance::ReadyGeneration;
    }
    if is_release {
        SatelliteInputAcceptance::ReleaseFromPreviousGeneration
    } else {
        SatelliteInputAcceptance::Drop
    }
}

/// How one decoded track should drive its target satellite window for this frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SatelliteUploadBinding {
    /// Whether a sink for the target display should be attached to the track slot.
    attach_sink: bool,
    /// Receipt passed to track metrics, or `None` to leave satellite present counters untouched.
    present_receipt: Option<PresentReceipt>,
}

/// Matches one decoded track against the actual binding of the window for its target display.
///
/// A sink is attached and a receipt is passed only when the window's actual
/// `(track_id, track_generation)` equals this track's binding. When the binding matches but the
/// window thread has not yet applied a queued Rebind (telemetry carries another generation) or
/// has no telemetry yet, the track receives `PresentReceipt { generation: requested, total: 0 }`:
/// that resets any previous generation's rate without reporting a presented frame, confirming
/// first-frame recovery or incrementing the presented history total.
#[allow(clippy::too_many_arguments)]
fn satellite_upload_binding(
    satellites_open: bool,
    window_binding: Option<(u16, u64)>,
    track_id: u16,
    track_generation: u64,
    requested_generation: Option<u64>,
    telemetry: Option<SwapChainTelemetry>,
    display_id: u32,
) -> SatelliteUploadBinding {
    if !satellites_open || window_binding != Some((track_id, track_generation)) {
        return SatelliteUploadBinding {
            attach_sink: false,
            present_receipt: None,
        };
    }
    let Some(generation) = requested_generation.filter(|&generation| generation != 0) else {
        return SatelliteUploadBinding {
            attach_sink: false,
            present_receipt: None,
        };
    };
    let present_receipt = Some(match telemetry {
        Some(telemetry)
            if telemetry.display_id == display_id && telemetry.generation == generation =>
        {
            PresentReceipt {
                generation,
                total: telemetry.frames_presented,
            }
        }
        _ => PresentReceipt {
            generation,
            total: 0,
        },
    });
    SatelliteUploadBinding {
        attach_sink: true,
        present_receipt,
    }
}

/// Readiness of one sampled track slot snapshot for UI upload and satellite binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrackSlotReadiness {
    /// No reliable configuration yet or the slot is not formally bound: preserve its frame.
    Prebound,
    /// The sampled slot generation was replaced before commit: abandon this sample.
    Stale,
    /// Configured, formally bound and current: upload under the confirmed target id.
    Ready,
}

/// Decides whether one sampled track snapshot may upload and bind to its target display.
///
/// Coverage note: the `Prebound` branch is exercised by the loopback takeover tests, while
/// `Stale` is only reachable when the slot generation is replaced between sampling and this
/// call and has no direct unit test; the generation checks at every commit point are what
/// keep a stale sample from being uploaded or bound.
fn track_slot_readiness(
    tracks: &MultiTrackSink,
    configured_target_id: Option<u32>,
    track_id: u16,
    meta: &crate::viewer::TrackMetadata,
) -> TrackSlotReadiness {
    if configured_target_id.is_none() || !meta.bound {
        return TrackSlotReadiness::Prebound;
    }
    if !track_output_generation_current(tracks, track_id, meta.generation) {
        return TrackSlotReadiness::Stale;
    }
    TrackSlotReadiness::Ready
}

/// Returns whether `track_id`'s live decoder slot still belongs to `sampled_generation`.
///
/// Guards receipt, metric, watermark and sink commits against a decoder reset or track
/// reconfiguration that replaced the slot after `track_snapshots` sampled it.
fn track_output_generation_current(
    tracks: &MultiTrackSink,
    track_id: u16,
    sampled_generation: u64,
) -> bool {
    tracks.track_generation(track_id) == Some(sampled_generation)
}

/// Replays the preserved pending frame of a prebound slot once to its newly bound satellite
/// window.
///
/// Returns `true` when the frame was forwarded. The sink and window must already be bound to
/// the same `(track_id, track_generation)` with a nonzero requested window generation.
#[allow(clippy::too_many_arguments)]
fn replay_prebound_takeover_frame(
    satellites: &SatelliteWindowManager,
    attach_sink: bool,
    display_id: u32,
    track_id: u16,
    track_generation: u64,
    window_binding: Option<(u16, u64)>,
    requested_generation: Option<u64>,
    ready: &crate::decode::ReadyFrame,
) -> bool {
    if !attach_sink
        || window_binding != Some((track_id, track_generation))
        || !requested_generation.is_some_and(|generation| generation != 0)
    {
        return false;
    }
    let rgba = color_image_rgba(&ready.materialize_color_image());
    satellites
        .present_rgba(
            display_id,
            ready.width,
            ready.height,
            &rgba,
            ready.capture_pts_us,
        )
        .is_ok()
}

/// Returns an owned RGBA8 copy of a decoded egui image for satellite replay.
fn color_image_rgba(image: &egui::ColorImage) -> Vec<u8> {
    image.as_raw().to_vec()
}

/// Installs or clears one track slot's satellite sink and updates the tracked sink set.
fn update_satellite_slot_sink(
    slot: &FrameSlot,
    track_id: u16,
    sink: Option<RgbaFrameSink>,
    sink_tracks: &mut BTreeSet<u16>,
) {
    if sink.is_some() {
        sink_tracks.insert(track_id);
    } else {
        sink_tracks.remove(&track_id);
    }
    slot.set_rgba_sink(sink);
}

/// Checks subscription, actual window binding, generation arrival, window generation and
/// presented-frame watermark for satellite input.
///
/// `arrived` contains displays whose current target and decoder generation completed a texture
/// upload. `watermark` records the track generation bound when its first frame was uploaded and
/// the capture PTS of that first frame (zero when the decoder reports no PTS, such as the FFmpeg
/// fallback). Input is ready only when:
///
/// * the display owns a live subscribed `(track_id, display_id, decoder_generation)`,
/// * the window's actual `(track_id, track_generation)` binding equals that subscription,
/// * the current track generation has arrived,
/// * the event, live window and telemetry share one nonzero window generation,
/// * the window has successfully presented at least one frame in that generation, and
/// * the watermark belongs to the current track generation and, when both PTS values are known,
///   the last presented capture PTS is at or after the first frame of this track generation.
///
/// The latest published PTS is deliberately not compared for equality: a publisher running
/// ahead of the presenter, or a fallback decoder reporting zero PTS, must not block input once
/// a frame of the current track generation is on screen.
#[allow(clippy::too_many_arguments)]
fn satellite_input_ready_from(
    subscribed_tracks: &[(u16, u32, u64)],
    arrived: &[u32],
    watermark: Option<SatelliteInputWatermark>,
    telemetry: Option<SwapChainTelemetry>,
    surface_id: u64,
    window_generation: Option<u64>,
    window_binding: Option<(u16, u64)>,
    event_generation: u64,
) -> bool {
    let Ok(display_id) = u32::try_from(surface_id) else {
        return false;
    };
    let Some(current_generation) = window_generation else {
        return false;
    };
    if current_generation == 0 {
        return false;
    }
    if event_generation != current_generation {
        return false;
    }
    let Some(&(track_id, _, track_generation)) = subscribed_tracks
        .iter()
        .find(|(_, target_id, _)| *target_id == display_id)
    else {
        return false;
    };
    if window_binding != Some((track_id, track_generation)) {
        return false;
    }
    if !arrived.contains(&display_id) {
        return false;
    }
    let Some(watermark) = watermark else {
        return false;
    };
    if watermark.track_id != track_id || watermark.track_generation != track_generation {
        return false;
    }
    let Some(telemetry) = telemetry else {
        return false;
    };
    if telemetry.display_id != display_id
        || telemetry.generation != current_generation
        || telemetry.frames_presented == 0
    {
        return false;
    }
    // PTS 0 means unknown (for example the FFmpeg fallback): the arrived track generation and
    // successful present already prove the current generation reached the window.
    if watermark.first_frame_pts_us > 0
        && telemetry.last_capture_pts_us > 0
        && telemetry.last_capture_pts_us < watermark.first_frame_pts_us
    {
        return false;
    }
    true
}

/// Records the ready generation that actually dispatched input, even if the frame began with
/// no ready gate. Later invalidation compares against this value rather than only a frame-end
/// sample, closing the None → ready → None stuck-key window.
fn record_ready_input_dispatch(gate: &mut Option<(u32, u64)>, dispatched_gate: Option<(u32, u64)>) {
    if dispatched_gate.is_some() {
        *gate = dispatched_gate;
    }
}

/// Returns whether a previously used ready generation has been invalidated.
fn satellite_gate_release_required(
    previous: Option<(u32, u64)>,
    current: Option<(u32, u64)>,
) -> bool {
    previous.is_some() && previous != current
}

/// Samples the end-of-frame gate and reports whether the recorded ready generation was
/// invalidated. Recording the gate at dispatch time makes a None -> ready -> None frame still
/// trigger a release.
fn gate_release_after_frame(gate: &mut Option<(u32, u64)>, current: Option<(u32, u64)>) -> bool {
    let release = satellite_gate_release_required(*gate, current);
    *gate = current;
    release
}

/// Returns whether a satellite sync is about to invalidate held input and must release before
/// rebinding, replacing or closing any window.
fn satellite_gate_pre_sync_release_needed(gate: Option<(u32, u64)>, has_held_inputs: bool) -> bool {
    gate.is_some() || has_held_inputs
}

/// Returns whether a hold release must dispatch for these hold/capture conditions.
fn should_send_hold_release(force: bool, captured: bool, had_held: bool) -> bool {
    force || captured || had_held
}

/// AutoSync preserves its existing all-session scope except while input routing is paused.
///
/// `InputRoute::Paused` is broader than "the focused satellite is not ready": it also covers no
/// sessions, unknown focus ownership, and main-window focus whose active tab is invalid. The
/// caller has already consumed the clipboard change through `os_clipboard.poll_change()` (and
/// updated `last_local_clipboard`) before asking for the scope, so pausing drops that consumed
/// change and does not replay it on recovery; only the next clipboard change is synchronized.
fn auto_clipboard_dispatch_scope(route: InputRoute) -> Option<ClipboardDispatchScope> {
    (route != InputRoute::Paused).then_some(ClipboardDispatchScope::All)
}

/// Returns whether multi-screen satellite windows should open automatically to spread remote
/// displays across local physical monitors.
fn should_auto_open_multi_screen_satellites(
    auto_open_enabled: bool,
    satellites_open: bool,
    user_closed: bool,
    connected: bool,
    local_monitor_count: usize,
    ready_subscribed_display_count: usize,
) -> bool {
    auto_open_enabled
        && !satellites_open
        && !user_closed
        && connected
        && local_monitor_count >= 2
        && ready_subscribed_display_count >= 2
}

/// Builds an egui [`ViewportBuilder`] positioned and sized in logical points using `win.monitor`'s
/// work area so macOS Retina 2x displays never suffer double-scaling offsets.
///
/// The builder deliberately avoids setting `.with_fullscreen(true)` in `NativeFullscreenSpaces`
/// mode so the staggered [`ProjectionFullscreenSequencer`] promotes each physical display one at
/// a time via `ViewportCommand::SetMonitor`.
fn viewport_builder_for_satellite(
    win: &ViewportWindowSnapshot,
    mode: ProjectionDisplayMode,
) -> egui::ViewportBuilder {
    let base = egui::ViewportBuilder::default()
        .with_title(win.title.clone())
        .with_min_inner_size(egui::vec2(320.0, 200.0));
    let x = win.monitor.work_left as f32;
    let y = win.monitor.work_top as f32;
    let w = win.monitor.work_width() as f32;
    let h = win.monitor.work_height() as f32;
    match mode {
        ProjectionDisplayMode::NativeFullscreenSpaces => base
            .with_position(egui::pos2(x, y))
            .with_inner_size(egui::vec2(w, h))
            .with_fullsize_content_view(true)
            .with_title_shown(false)
            .with_titlebar_shown(false)
            .with_titlebar_buttons_shown(false),
        ProjectionDisplayMode::BorderlessSpan => base
            .with_position(egui::pos2(x, y))
            .with_inner_size(egui::vec2(w, h))
            .with_decorations(false)
            .with_has_shadow(false)
            .with_resizable(false),
        ProjectionDisplayMode::WindowedMultiScreen => base
            .with_position(egui::pos2(x, y + 28.0))
            .with_inner_size(egui::vec2(w, (h - 28.0).max(200.0)))
            .with_decorations(true)
            .with_resizable(true),
    }
}

/// Returns whether a satellite input event from `display_id`'s window `generation` may reach
/// the host.
fn satellite_input_ready(viewer: &Viewer, display_id: u32, generation: u64) -> bool {
    let surface_id = u64::from(display_id);
    let subscribed: Vec<(u16, u32, u64)> = live_track_bindings(viewer)
        .into_iter()
        .filter(|&(_, _, track_generation)| track_generation != 0)
        .collect();
    let arrived = arrived_display_ids(viewer);
    let watermark = viewer.satellite_input_watermarks.get(&display_id).copied();
    satellite_input_ready_from(
        &subscribed,
        &arrived,
        watermark,
        viewer.satellites.telemetry(display_id),
        surface_id,
        viewer.satellites.window_generation(display_id),
        viewer.satellites.window_track_binding(display_id),
        generation,
    )
}

/// Result and final manager bindings from one transactional satellite-window sync.
struct SatelliteSyncReport {
    result: Result<(), String>,
    actual_bindings: Vec<(u16, u32, u64)>,
}

/// Reconciles track RGBA sinks with a satellite-window topology sync.
///
/// Only sinks whose displays will be removed or replaced are cleared before `sync_topology`, so
/// reused windows keep presenting and replaced workers can shut down. After the sync returns,
/// sinks and keyframe requests use the manager's final bindings rather than the requested target;
/// this is essential when a later window fails and an earlier rebind is rolled back.
fn sync_satellite_windows_with_report(
    backend: &mut impl SatelliteSyncBackend,
    displays: &[DisplayDescriptor],
    mapping_report: Option<&DisplayMappingReport>,
    track_displays: &[(u16, u32, u64)],
    track_snapshot_generations: Option<&[(u16, u64)]>,
    previous_sink_tracks: &BTreeSet<u16>,
    mut set_sink: impl FnMut(u16, Option<RgbaFrameSink>),
    mut request_keyframe: impl FnMut(u16),
) -> SatelliteSyncReport {
    let target_ids: Vec<u32> = track_displays
        .iter()
        .map(|(_, target_id, _)| *target_id)
        .collect();
    let displays: Vec<DisplayDescriptor> = displays
        .iter()
        .filter(|display| target_ids.contains(&display.display_id))
        .cloned()
        .collect();
    let replaced_displays =
        backend.displays_to_replace_or_remove(&displays, mapping_report, track_displays);
    for &(track_id, display_id, _) in track_displays {
        if replaced_displays.contains(&display_id) {
            set_sink(track_id, None);
        }
    }
    let result = backend.sync_topology(&displays, mapping_report, track_displays);
    let mut actual_bindings = backend.window_track_bindings(track_displays);
    actual_bindings.sort_unstable();
    actual_bindings.dedup();

    // Drained requests are tagged with the target `(track_id, display_id, track_generation)`
    // binding and request a keyframe only when that exact binding is what survives in the
    // manager. A rollback that replayed a cached frame for the surviving binding emits no
    // request (and a stale request for the failed target binding is ignored); a display removed
    // from the topology has no window consuming frames, so it requests none.
    let mut keyframe_tracks: BTreeSet<u16> = BTreeSet::new();
    for (track_id, display_id, track_generation) in backend.drain_keyframe_requests() {
        if actual_bindings.contains(&(track_id, display_id, track_generation)) {
            keyframe_tracks.insert(track_id);
        }
    }
    for track_id in keyframe_tracks {
        request_keyframe(track_id);
    }

    // Rewire the union of tracks that had a sink last frame, requested tracks and actual tracks.
    // In an A→B rollback, B is explicitly cleared while A receives the surviving window sink;
    // tracks that disappeared from both the subscription and the windows also get `None`.
    let affected_tracks: BTreeSet<u16> = previous_sink_tracks
        .iter()
        .copied()
        .chain(track_displays.iter().map(|&(track_id, _, _)| track_id))
        .chain(actual_bindings.iter().map(|&(track_id, _, _)| track_id))
        .collect();
    for track_id in affected_tracks {
        let sink = actual_bindings
            .iter()
            .find(|&&(actual_track, _, _)| actual_track == track_id)
            .and_then(|&(actual_track, display_id, track_generation)| {
                // Only wire a sink when the sampled slot generation still equals the window's
                // surviving actual binding generation. A same-track generation change clears
                // the sink instead of feeding new-generation frames into the old binding.
                if let Some(snapshot_generations) = track_snapshot_generations
                    && !snapshot_generations
                        .iter()
                        .any(|&(snapshot_track, snapshot_generation)| {
                            snapshot_track == actual_track
                                && snapshot_generation == track_generation
                        })
                {
                    return None;
                }
                backend.make_frame_sink_for(display_id, actual_track, track_generation)
            });
        set_sink(track_id, sink);
    }
    SatelliteSyncReport {
        result,
        actual_bindings,
    }
}

/// Reconciles track RGBA sinks with a satellite-window topology sync, returning only the outcome.
#[cfg(test)]
fn sync_satellite_windows_with(
    backend: &mut impl SatelliteSyncBackend,
    displays: &[DisplayDescriptor],
    mapping_report: Option<&DisplayMappingReport>,
    track_displays: &[(u16, u32, u64)],
    set_sink: impl FnMut(u16, Option<RgbaFrameSink>),
    request_keyframe: impl FnMut(u16),
) -> Result<(), String> {
    sync_satellite_windows_with_report(
        backend,
        displays,
        mapping_report,
        track_displays,
        None,
        &BTreeSet::new(),
        set_sink,
        request_keyframe,
    )
    .result
}

/// Synchronizes open native satellite windows with the current topology and mapping report,
/// creating windows only for preferred displays that own a subscribed decoder-backed track,
/// then rebinds every live track's RGBA sink to the window for its remote display.
///
/// Only sinks for displays whose windows will be removed or replaced are cleared before the
/// sync. Even when window creation fails partway through, existing windows are rebound to their
/// sinks and missing windows have stale sinks cleared. Returns the number of subscribed displays
/// synchronized.
fn sync_satellite_windows(viewer: &mut Viewer) -> Result<usize, String> {
    sync_satellite_windows_with_preferred(viewer, None)
}

/// Commits UI subscription caches only after the manager has reached its final state.
///
/// Success records the requested target. Failure records the actual rollback bindings; if a
/// backend nevertheless reports the requested bindings after an error, clearing the nonempty
/// binding cache forces one more reconciliation instead of accepting a false clean state.
fn commit_satellite_sync_cache(
    result: &Result<(), String>,
    target_displays: &[(u16, u32)],
    target_bindings: &[(u16, u32, u64)],
    actual_bindings: &[(u16, u32, u64)],
    cached_displays: &mut Vec<(u16, u32)>,
    cached_bindings: &mut Vec<(u16, u32, u64)>,
) {
    if result.is_ok() {
        *cached_displays = target_displays.to_vec();
        *cached_bindings = target_bindings.to_vec();
        return;
    }
    *cached_displays = actual_bindings
        .iter()
        .map(|&(track_id, display_id, _)| (track_id, display_id))
        .collect();
    *cached_bindings = actual_bindings.to_vec();
    if !satellite_track_displays_changed(cached_displays.as_slice(), target_displays)
        && !satellite_track_bindings_changed(cached_bindings.as_slice(), target_bindings)
        && !target_bindings.is_empty()
    {
        cached_bindings.clear();
    }
}

/// Matches remote displays to local monitors by normalized 2D bounding-box centers (breaking ties
/// by matching `is_primary`) when no `DisplayMappingReport` is available.
///
/// Prevents `(desktop_y, desktop_x)` vs `(left, top)` axis inversions on bottom-aligned or
/// T-shaped multi-monitor topologies without altering report-backed placement.
fn order_displays_for_satellites(
    displays: &[DisplayDescriptor],
    local_monitors: &[LocalMonitorRect],
    mapping_report: Option<&DisplayMappingReport>,
) -> Vec<DisplayDescriptor> {
    if mapping_report.is_some() || displays.len() <= 1 || local_monitors.is_empty() {
        return displays.to_vec();
    }
    let remote_centers: Vec<(f64, f64, bool)> = {
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for d in displays {
            let x0 = f64::from(d.desktop_x);
            let y0 = f64::from(d.desktop_y);
            min_x = min_x.min(x0);
            min_y = min_y.min(y0);
            max_x = max_x.max(x0 + f64::from(d.width.max(1)));
            max_y = max_y.max(y0 + f64::from(d.height.max(1)));
        }
        let span_x = (max_x - min_x).max(1.0);
        let span_y = (max_y - min_y).max(1.0);
        displays
            .iter()
            .map(|d| {
                let cx = f64::from(d.desktop_x) + f64::from(d.width.max(1)) * 0.5;
                let cy = f64::from(d.desktop_y) + f64::from(d.height.max(1)) * 0.5;
                ((cx - min_x) / span_x, (cy - min_y) / span_y, d.is_primary)
            })
            .collect()
    };
    let local_centers: Vec<(f64, f64, bool)> = {
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for m in local_monitors {
            let x0 = f64::from(m.left);
            let y0 = f64::from(m.top);
            min_x = min_x.min(x0);
            min_y = min_y.min(y0);
            max_x = max_x.max(x0 + f64::from(m.width().max(1)));
            max_y = max_y.max(y0 + f64::from(m.height().max(1)));
        }
        let span_x = (max_x - min_x).max(1.0);
        let span_y = (max_y - min_y).max(1.0);
        local_monitors
            .iter()
            .map(|m| {
                let cx = f64::from(m.left) + f64::from(m.width().max(1)) * 0.5;
                let cy = f64::from(m.top) + f64::from(m.height().max(1)) * 0.5;
                ((cx - min_x) / span_x, (cy - min_y) / span_y, m.is_primary)
            })
            .collect()
    };

    let pair_cost = |r_idx: usize, l_idx: usize| -> f64 {
        let (rx, ry, r_prim) = remote_centers[r_idx];
        let (lx, ly, l_prim) = local_centers[l_idx];
        let dx = rx - lx;
        let dy = ry - ly;
        let primary_penalty = if r_prim == l_prim { 0.0 } else { 1e-4 };
        dx * dx + dy * dy + primary_penalty
    };

    let pair_count = displays.len().min(local_monitors.len());
    let mut best_for_local: Vec<Option<usize>> = vec![None; pair_count];
    if displays.len() <= 6 && local_monitors.len() <= 6 {
        fn search(
            l_idx: usize,
            pair_count: usize,
            remote_count: usize,
            used: &mut [bool],
            current: &mut [Option<usize>],
            cost_so_far: f64,
            best_cost: &mut f64,
            best_assign: &mut Vec<Option<usize>>,
            pair_cost: &impl Fn(usize, usize) -> f64,
        ) {
            if cost_so_far >= *best_cost {
                return;
            }
            if l_idx == pair_count {
                *best_cost = cost_so_far;
                best_assign.clone_from_slice(current);
                return;
            }
            for r_idx in 0..remote_count {
                if used[r_idx] {
                    continue;
                }
                used[r_idx] = true;
                current[l_idx] = Some(r_idx);
                search(
                    l_idx + 1,
                    pair_count,
                    remote_count,
                    used,
                    current,
                    cost_so_far + pair_cost(r_idx, l_idx),
                    best_cost,
                    best_assign,
                    pair_cost,
                );
                used[r_idx] = false;
            }
        }
        let mut used = vec![false; displays.len()];
        let mut current = vec![None; pair_count];
        let mut best_cost = f64::INFINITY;
        search(
            0,
            pair_count,
            displays.len(),
            &mut used,
            &mut current,
            0.0,
            &mut best_cost,
            &mut best_for_local,
            &pair_cost,
        );
    } else {
        let mut used = vec![false; displays.len()];
        for (l_idx, slot) in best_for_local.iter_mut().enumerate() {
            if let Some((r_idx, _)) = (0..displays.len())
                .filter(|&r| !used[r])
                .map(|r| (r, pair_cost(r, l_idx)))
                .min_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
            {
                used[r_idx] = true;
                *slot = Some(r_idx);
            }
        }
    }

    let mut used = vec![false; displays.len()];
    let mut ordered = Vec::with_capacity(displays.len());
    for r_idx in best_for_local.into_iter().flatten() {
        used[r_idx] = true;
        ordered.push(displays[r_idx].clone());
    }
    for (r_idx, display) in displays.iter().enumerate() {
        if !used[r_idx] {
            ordered.push(display.clone());
        }
    }
    ordered
}

/// Synchronizes open satellite windows using an explicit ordered usable display set when given.
///
/// The frame loop passes its retained `AllScreensWall` usable ids so a local monitor change that
/// expired the mapping report neither opens windows for unmapped displays nor changes the remote
/// subscription. Configured subscriptions keep windows alive across decoder resets; live decoder
/// generations are passed as sink bindings, and manually closed displays are skipped until the
/// user reopens satellites or resubscribes them.
fn sync_satellite_windows_with_preferred(
    viewer: &mut Viewer,
    preferred_ids_override: Option<&[u32]>,
) -> Result<usize, String> {
    let Some(topo) = viewer.remote.session.topology() else {
        return Ok(0);
    };
    let preferred_ids = preferred_ids_override
        .map(<[u32]>::to_vec)
        .unwrap_or_else(|| viewer.remote.preferred_display_ids(&topo));
    let displays = display_switch::ordered_preferred_displays(&topo, &preferred_ids);
    let mapping_report = viewer.remote.satellite_mapping_report();
    let local_monitors_for_order = SatelliteWindowManager::enumerate_local_monitors();
    let displays = order_displays_for_satellites(
        &displays,
        &local_monitors_for_order,
        mapping_report.as_ref(),
    );
    let track_displays = subscribed_track_displays(viewer);
    prune_manually_closed_displays(
        &mut viewer.satellite_closed_displays,
        &viewer.satellite_track_displays,
        &track_displays,
    );
    let track_bindings = live_track_bindings_from(&track_displays, |track_id| {
        viewer.remote.tracks.track_generation(track_id)
    });
    let request_key = SatelliteSyncRequestKey::new(
        &preferred_ids,
        &track_bindings,
        &viewer.satellite_closed_displays,
    );
    let displays = satellite_sync_displays(
        &displays,
        &track_displays,
        &viewer.satellite_closed_displays,
    );
    let subscribed_count = displays.len();
    let prev_root_display_id = viewer.root_projected_display.map(|(did, _)| did);
    #[cfg(not(windows))]
    let displays = {
        let proj = plan_viewport_projection(
            &displays,
            &local_monitors_for_order,
            mapping_report.as_ref(),
        );
        viewer.root_projected_display = proj.root;
        viewer
            .satellites
            .set_excluded_monitor_device_id(proj.root.map(|(_, m)| m.device_id));
        proj.secondary_displays
    };
    #[cfg(windows)]
    {
        viewer.root_projected_display = None;
    }
    if let Some((root_did, _)) = viewer.root_projected_display
        && prev_root_display_id != Some(root_did)
    {
        viewer.surface_id = u64::from(root_did);
    }
    let secondary_ids: BTreeSet<u32> = displays.iter().map(|d| d.display_id).collect();
    let sync_track_bindings: Vec<(u16, u32, u64)> = if cfg!(not(windows)) {
        track_bindings
            .iter()
            .copied()
            .filter(|(_, did, _)| secondary_ids.contains(did))
            .collect()
    } else {
        track_bindings.clone()
    };
    // Invalidate held input before any reused window can be rebound or replaced. The dispatch
    // gate retains the generation that actually sent input, so the frame-end gate sample still
    // observes this transition even when it began and ended the tick as not-ready.
    if satellite_gate_pre_sync_release_needed(
        viewer.satellite_input_gate,
        !viewer.held_inputs.is_empty(),
    ) {
        release_viewer_holds(viewer, false);
    }
    let previous_sink_tracks = viewer.satellite_sink_tracks.clone();
    let snapshots = viewer.remote.tracks.track_snapshots();
    let snapshot_generations: Vec<(u16, u64)> = snapshots
        .iter()
        .map(|(track_id, meta, _)| (*track_id, meta.generation))
        .collect();
    let mut next_sink_tracks = previous_sink_tracks.clone();
    let report = sync_satellite_windows_with_report(
        &mut viewer.satellites,
        &displays,
        mapping_report.as_ref(),
        &sync_track_bindings,
        Some(&snapshot_generations),
        &previous_sink_tracks,
        |track_id, sink| match snapshots.iter().find(|(tid, _, _)| *tid == track_id) {
            Some((_, _, slot)) => {
                update_satellite_slot_sink(slot, track_id, sink, &mut next_sink_tracks);
            }
            None => {
                next_sink_tracks.remove(&track_id);
            }
        },
        |track_id| {
            let _ = viewer.remote.session.request_keyframe(track_id);
        },
    );
    viewer.satellite_sink_tracks = next_sink_tracks;
    // Commit the full subscribed track/binding snapshot (including any root-projected or
    // manually closed displays) so `satellite_track_set_changed` and
    // `prune_manually_closed_displays` compare like-for-like across frames instead of
    // resyncing and releasing held inputs on every tick.
    commit_satellite_sync_cache(
        &report.result,
        &track_displays,
        &track_bindings,
        &report.actual_bindings,
        &mut viewer.satellite_track_displays,
        &mut viewer.satellite_track_bindings,
    );
    viewer.satellite_input_watermarks.retain(|display_id, _| {
        viewer
            .satellite_track_displays
            .iter()
            .any(|(_, target_id)| target_id == display_id)
    });
    let active_secondary_ids: BTreeSet<u32> =
        viewer.satellites.active_display_ids().into_iter().collect();
    let mut valid_surface_ids = active_secondary_ids.clone();
    if let Some((root_did, _)) = viewer.root_projected_display {
        valid_surface_ids.insert(root_did);
    }
    viewer
        .global_surface_rects
        .retain(|did, _| valid_surface_ids.contains(did));
    viewer
        .satellite_viewport_origins
        .retain(|did, _| active_secondary_ids.contains(did));
    viewer
        .satellite_image_rects
        .retain(|_, (did, _, _)| active_secondary_ids.contains(did));
    match &report.result {
        Ok(()) => viewer.satellite_sync_backoff.record_success(),
        Err(_) => viewer
            .satellite_sync_backoff
            .record_failure(Instant::now(), request_key),
    }
    report.result.map(|()| subscribed_count)
}

/// Returns the current configured target and decoder generation for a live track.
fn current_track_binding(viewer: &Viewer, track_id: u16) -> Option<TrackBinding> {
    Some(TrackBinding {
        track_id,
        target_id: viewer.remote.session.track_config(track_id)?.target_id as u32,
        generation: viewer.remote.tracks.track_generation(track_id)?,
    })
}

/// Lists displays whose exact current target and generation completed a texture upload.
fn arrived_display_ids(viewer: &Viewer) -> Vec<u32> {
    viewer
        .track_bindings
        .values()
        .filter(|uploaded| {
            current_track_binding(viewer, uploaded.track_id).as_ref() == Some(*uploaded)
        })
        .map(|binding| binding.target_id)
        .collect()
}

/// Returns the track whose `target_id` is the active primary surface, if one is configured.
///
/// The audio A/V reference follows the track the operator is currently watching, so a primary
/// view switch must promote that track instead of leaving the first or lowest-id track in place.
fn track_for_surface(tracks: impl Iterator<Item = (u16, u64)>, surface_id: u64) -> Option<u16> {
    tracks
        .into_iter()
        .find(|(_, target_id)| *target_id == surface_id)
        .map(|(track_id, _)| track_id)
}

/// Updates the ordered topology cache and reports any ID or ordering change, including
/// same-count replacements that a display-count-only check would miss.
fn update_topology_display_ids(cached: &mut Vec<u32>, current: &[u32]) -> bool {
    if cached.as_slice() == current {
        return false;
    }
    cached.clear();
    cached.extend_from_slice(current);
    true
}

/// Unified display-selection entry shared by the layout menu, number hotkeys, mapping reports
/// and hotplug reconciliation.
///
/// Releases held inputs on the old display, sends the required `SwitchViewMode` subscription,
/// updates layout/surface state and enters the pending first-frame wait (which shows a switching
/// indicator, pauses wrong-screen input and restores the previous selection on timeout). Returns
/// a user-facing error when the subscription could not be sent.
fn apply_display_selection(
    viewer: &mut Viewer,
    target: DisplaySelection,
    all_at_once: bool,
    force: bool,
    now: Instant,
) -> Option<String> {
    let topology = viewer.remote.session.topology()?;
    let preferred = viewer.remote.preferred_display_ids(&topology);
    let ordered_ids = display_switch::ordered_preferred_ids(&topology, &preferred);
    let target = match target {
        DisplaySelection::Single(display_id) => {
            if !ordered_ids.contains(&display_id) {
                return None;
            }
            DisplaySelection::Single(display_id)
        }
        DisplaySelection::Wall => DisplaySelection::Wall,
    };
    if !force
        && !viewer.display_switch.is_switching()
        && viewer.display_switch.confirmed() == target
    {
        return None;
    }
    let wait_displays = display_switch::wait_displays_for(target, &ordered_ids);
    let actual_subscription = viewer.remote.display_subscription();
    let subscription = display_switch::switch_subscription(
        target,
        all_at_once,
        &ordered_ids,
        &actual_subscription,
    );
    let arrived = arrived_display_ids(viewer);
    // Release held keys/buttons on the old display before the host can remove its track.
    release_viewer_holds(viewer, false);
    if let Some(display_ids) = &subscription
        && let Err(err) = viewer.remote.set_display_subscription(display_ids.clone())
    {
        return Some(format!("切换显示器失败：{err}"));
    }
    let target_surface = match target {
        DisplaySelection::Single(display_id) => u64::from(display_id),
        DisplaySelection::Wall => {
            if ordered_ids.contains(&(viewer.surface_id as u32)) {
                viewer.surface_id
            } else {
                ordered_ids.first().copied().map(u64::from).unwrap_or(0)
            }
        }
    };
    viewer.layout_mode = layout_from_selection(target);
    viewer.surface_id = target_surface;
    let _ =
        viewer
            .display_switch
            .start(target, wait_displays, &arrived, subscription.is_some(), now);
    None
}

/// Builds a complete key-down + key-up `InputEvent` sequence for a system chord.
///
/// Keys are pressed in chord order and released in reverse order; any key without a Win32
/// mapping is skipped.
pub fn build_system_chord_events(chord: SystemChord) -> Vec<InputEvent> {
    use egui::Key;
    let keys: &[Key] = match chord {
        SystemChord::AltTab => &[Key::AltLeft, Key::Tab],
        SystemChord::WindowsKey => &[Key::SuperLeft],
        SystemChord::CtrlShiftEsc => &[Key::ControlLeft, Key::ShiftLeft, Key::Escape],
        SystemChord::WinShowDesktop => &[Key::SuperLeft, Key::D],
    };
    let mut events = Vec::with_capacity(keys.len() * 2);
    for &k in keys {
        if let Some(w) = input::win32_key(k) {
            events.push(InputEvent::KeyboardKey {
                scancode: w.scancode,
                vk_code: w.vk,
                pressed: true,
                is_extended: w.extended,
            });
        }
    }
    for &k in keys.iter().rev() {
        if let Some(w) = input::win32_key(k) {
            events.push(InputEvent::KeyboardKey {
                scancode: w.scancode,
                vk_code: w.vk,
                pressed: false,
                is_extended: w.extended,
            });
        }
    }
    events
}

/// Formats the encrypted transport route tier badge shown in the remote control bar.
///
/// `None` renders the negotiating placeholder; every `Some(tier)` appends ` E2EE`.
pub fn format_route_tier_badge(tier: Option<TransportTier>) -> &'static str {
    match tier {
        Some(TransportTier::LanDirect) => "LanDirect E2EE",
        Some(TransportTier::Ipv6Direct) => "Ipv6Direct E2EE",
        Some(TransportTier::UpnpMapped) => "UpnpMapped E2EE",
        Some(TransportTier::Ipv4HolePunch) => "Ipv4HolePunch E2EE",
        Some(TransportTier::RelayUdp) => "RelayUdp E2EE",
        Some(TransportTier::RelayTls443) => "RelayTls443 E2EE",
        None => "Negotiating E2EE",
    }
}

/// Applies one track's latest output state and advances connection recovery when a satellite
/// window confirms a newly presented frame.
///
/// Main-window paint submissions already drive `RecoveryState::first_frame` from the canvas;
/// satellite-only output must advance the same first-frame and recovery state. The commit is
/// rejected unless the live slot still belongs to `expected_generation` under the tracks lock.
fn apply_track_output_state(
    tracks: &MultiTrackSink,
    recovery: &mut RecoveryState,
    track_id: u16,
    expected_generation: u64,
    visible: bool,
    satellite_presented: Option<PresentReceipt>,
    now: Instant,
) -> bool {
    let presented = tracks.update_output_state(
        track_id,
        expected_generation,
        visible,
        satellite_presented,
        now,
    );
    if presented {
        recovery.first_frame(now);
    }
    presented
}

/// Formats the satellite present portion of the per-track metrics display.
///
/// Present counts are only claimed after a swap-chain receipt; before the first receipt the
/// satellite path is labelled as awaiting one.
fn format_satellite_present_status(metrics: &TrackMetricsSnapshot) -> String {
    if metrics.has_present_receipt {
        format!("卫星呈现 {:.0} fps", metrics.presented.fps)
    } else if metrics.awaiting_present_receipt() {
        "卫星呈现 等待回执".to_string()
    } else {
        "卫星呈现 —".to_string()
    }
}

/// Formats one row of the per-track metrics panel with separate main-window paint-submit and
/// satellite present counters so an unconfirmed satellite present never appears as a submit.
fn format_track_metrics_line(index: usize, metrics: &TrackMetricsSnapshot) -> String {
    let submit_age = metrics
        .submitted
        .age_ms
        .map_or_else(|| "—".to_string(), |age| format!("{age}ms"));
    let present = if metrics.has_present_receipt {
        let present_age = metrics
            .presented
            .age_ms
            .map_or_else(|| "—".to_string(), |age| format!("{age}ms"));
        format!(
            "{}（回执帧龄 {}）",
            format_satellite_present_status(metrics),
            present_age
        )
    } else {
        format_satellite_present_status(metrics)
    };
    let activity = match metrics.activity {
        TrackActivity::WaitingForFirstFrame => "等待首帧",
        TrackActivity::Starting => "启动中",
        TrackActivity::Live => "正常",
        TrackActivity::StaticSource => "静止/空闲源",
        TrackActivity::Hidden => "隐藏/后台（暂停停滞判定）",
        TrackActivity::Stalled => "持续收帧但显示停滞",
    };
    format!(
        "屏 {} · 收 {:.0} / 解 {:.0} / 上传 {:.0} / 主窗提交 {:.0} fps（提交帧龄 {}） · {} · {}",
        index + 1,
        metrics.received.fps,
        metrics.decoded.fps,
        metrics.uploaded.fps,
        metrics.submitted.fps,
        submit_age,
        present,
        activity,
    )
}

/// Draws a combo box for choosing the clipboard policy of the settings draft or a live session.
///
/// `id_salt` keeps multiple combo boxes on different pages/rows distinct to egui.
fn clipboard_policy_combo(ui: &mut egui::Ui, id_salt: &str, policy: &mut ClipboardPolicy) {
    let text = match *policy {
        ClipboardPolicy::Bidirectional => "双向自动同步",
        ClipboardPolicy::ClientToHostOnly => "仅主控推送至受控",
        ClipboardPolicy::ExplicitPullFromHost => "仅手动拉取",
        ClipboardPolicy::Disabled => "完全禁止",
    };
    egui::ComboBox::from_id_salt(id_salt)
        .selected_text(text)
        .show_ui(ui, |ui| {
            ui.selectable_value(policy, ClipboardPolicy::Bidirectional, "双向自动同步");
            ui.selectable_value(
                policy,
                ClipboardPolicy::ClientToHostOnly,
                "仅主控推送至受控",
            );
            ui.selectable_value(policy, ClipboardPolicy::ExplicitPullFromHost, "仅手动拉取");
            ui.selectable_value(policy, ClipboardPolicy::Disabled, "完全禁止");
        });
}

/// Collects the active tile specifications for `viewer` based on its `MonitorLayoutMode`,
/// live decoded tracks, and host `DisplayTopology`.
///
/// Tracks whose display is not in `preferred_display_ids` are skipped, and in
/// `SingleDisplay` mode with multiple tracks only the selected display is kept. Until the
/// topology arrives, the decoded frame or track metadata provides the tile dimensions.
fn collect_viewer_tile_specs(viewer: &Viewer) -> Vec<WallTileSpec> {
    let topology = viewer.remote.session.topology();
    let snapshots = viewer.remote.tracks.track_snapshots();
    let allowed_displays = topology
        .as_ref()
        .map(|topo| viewer.remote.preferred_display_ids(topo));

    let mut tiles: Vec<WallTileSpec> = Vec::new();
    for (track_id, meta, _slot) in &snapshots {
        let target_display_id = viewer
            .remote
            .session
            .track_config(*track_id)
            .map(|c| c.target_id as u32)
            .unwrap_or_else(|| {
                if snapshots.len() == 1 {
                    viewer.surface_id as u32
                } else {
                    u32::from(*track_id)
                }
            });

        if allowed_displays
            .as_ref()
            .is_some_and(|allowed| !allowed.contains(&target_display_id))
        {
            continue;
        }

        if viewer.satellites_open
            && let Some((root_did, _)) = viewer.root_projected_display
        {
            if target_display_id != root_did {
                continue;
            }
        } else if let MonitorLayoutMode::SingleDisplay(wanted_did) = viewer.layout_mode
            && target_display_id != wanted_did
            && (snapshots.len() > 1 || viewer.display_switch.is_switching())
        {
            continue;
        }

        let disp_desc = topology.as_ref().and_then(|t| {
            t.displays
                .iter()
                .find(|d| d.display_id == target_display_id)
        });
        let frame_size = viewer
            .track_sizes
            .get(track_id)
            .copied()
            .unwrap_or((meta.width, meta.height));

        tiles.push(WallTileSpec::for_track(
            *track_id,
            target_display_id,
            frame_size,
            disp_desc,
        ));
    }

    tiles
}

/// Computes `(cols, rows)` for `count` screens in the Multi-Screen Wall.
///
/// - 0 screens -> `(0, 0)`
/// - 1 screen -> `1×1` full panel
/// - 2 screens -> `2×1` side-by-side
/// - 3–4 screens -> `2×2` grid
/// - 5+ screens -> responsive near-square grid
pub fn wall_grid_dimensions(count: usize) -> (usize, usize) {
    match count {
        0 => (0, 0),
        1 => (1, 1),
        2 => (2, 1),
        3 | 4 => (2, 2),
        n => {
            let cols = (n as f32).sqrt().ceil() as usize;
            let rows = n.div_ceil(cols);
            (cols, rows)
        }
    }
}

/// Computes non-overlapping, Retina pixel-snapped screen tile rectangles ordered by remote
/// `(desktop_y, desktop_x, display_id, track_id)`.
///
/// Multi-tile walls shrink each cell by a 2 pt gutter and always fit tiles with
/// `ScaleMode::FitWindow`; a single tile uses `single_scale_mode`. Returns an empty vector
/// for empty specs or a non-positive outer size.
pub fn compute_wall_placements(
    outer: egui::Rect,
    specs: &[WallTileSpec],
    ppp: f32,
    single_scale_mode: ScaleMode,
) -> Vec<WallTilePlacement> {
    if specs.is_empty() || outer.width() <= 0.0 || outer.height() <= 0.0 {
        return Vec::new();
    }
    let mut ordered = specs.to_vec();
    ordered.sort_by_key(|s| (s.desktop_y, s.desktop_x, s.display_id, s.track_id));

    let count = ordered.len();
    let (cols, rows) = wall_grid_dimensions(count);
    let cell_w = outer.width() / cols as f32;
    let cell_h = outer.height() / rows as f32;
    // Leave a 2pt visual gutter between multi-monitor tiles so adjacent tile rects never touch or overlap.
    let gutter = if count > 1 { 2.0 } else { 0.0 };

    let mut placements = Vec::with_capacity(count);
    for (index, spec) in ordered.into_iter().enumerate() {
        let col = index % cols;
        let row = index / cols;
        let raw_cell = egui::Rect::from_min_size(
            egui::pos2(
                outer.min.x + col as f32 * cell_w,
                outer.min.y + row as f32 * cell_h,
            ),
            egui::vec2(cell_w, cell_h),
        );
        let padded_cell = if gutter > 0.0 && raw_cell.width() > 8.0 && raw_cell.height() > 8.0 {
            raw_cell.shrink(gutter)
        } else {
            raw_cell
        };
        let mode = if count == 1 {
            single_scale_mode
        } else {
            ScaleMode::FitWindow
        };
        let image_rect = compute_display_rect(padded_cell, spec.width, spec.height, ppp, mode);
        placements.push(WallTilePlacement {
            index,
            track_id: spec.track_id,
            display_id: spec.display_id,
            cell_rect: padded_cell,
            image_rect,
            width: spec.width,
            height: spec.height,
            refresh_hz: spec.refresh_hz,
        });
    }
    placements
}

/// Convenience map wrapper returning `track_id -> (display_id, image_rect)` for the Multi-Screen Wall.
#[cfg(test)]
pub fn compute_wall_layout(
    outer: egui::Rect,
    specs: &[WallTileSpec],
    ppp: f32,
    single_scale_mode: ScaleMode,
) -> BTreeMap<u16, (u32, egui::Rect)> {
    compute_wall_placements(outer, specs, ppp, single_scale_mode)
        .into_iter()
        .map(|p| (p.track_id, (p.display_id, p.image_rect)))
        .collect()
}

/// Maps a local window pointer coordinate `pos` to `(track_id, surface_id, tile_rect, norm_x, norm_y)`
/// for whichever screen tile contains `pos`.
///
/// `surface_id` is the display id widened to `u64`; `norm_x` and `norm_y` are clamped to
/// `0.0..=1.0` and default to 0 for zero-sized rects. Returns `None` when no tile contains
/// `pos`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct GlobalSurfaceRect {
    display_id: u32,
    global_image_rect: egui::Rect,
    is_main_window: bool,
}

/// Resolves a global screen-space pointer position during an active drag across main and
/// satellite windows: prefers the surface containing `global_pos`, and otherwise clamps to the
/// nearest valid surface rectangle (breaking ties in favor of `origin_display_id`).
fn resolve_cross_viewport_drag_point(
    global_pos: egui::Pos2,
    origin_display_id: u32,
    surfaces: &BTreeMap<u32, GlobalSurfaceRect>,
) -> Option<(u64, f32, f32)> {
    let normalize_rect = |rect: egui::Rect, pos: egui::Pos2| -> (f32, f32) {
        let size = rect.size();
        let nx = if size.x > 0.0 {
            ((pos.x - rect.min.x) / size.x).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let ny = if size.y > 0.0 {
            ((pos.y - rect.min.y) / size.y).clamp(0.0, 1.0)
        } else {
            0.0
        };
        (nx, ny)
    };

    for s in surfaces.values() {
        let r = s.global_image_rect;
        if r.width() > 0.0 && r.height() > 0.0 && r.contains(global_pos) {
            let (nx, ny) = normalize_rect(r, global_pos);
            return Some((u64::from(s.display_id), nx, ny));
        }
    }

    let mut best: Option<(f32, bool, &GlobalSurfaceRect)> = None;
    for s in surfaces.values() {
        let r = s.global_image_rect;
        if r.width() <= 0.0 || r.height() <= 0.0 {
            continue;
        }
        let cx = global_pos.x.clamp(r.min.x, r.max.x);
        let cy = global_pos.y.clamp(r.min.y, r.max.y);
        let dx = global_pos.x - cx;
        let dy = global_pos.y - cy;
        let dist_sq = dx * dx + dy * dy;
        let is_origin = s.display_id == origin_display_id;
        let replace = match best {
            None => true,
            Some((best_d, best_origin, _)) => {
                dist_sq < best_d || (dist_sq == best_d && is_origin && !best_origin)
            }
        };
        if replace {
            best = Some((dist_sq, is_origin, s));
        }
    }
    let (_, _, target) = best?;
    let (nx, ny) = normalize_rect(target.global_image_rect, global_pos);
    Some((u64::from(target.display_id), nx, ny))
}

/// Translates viewport satellite input events, seamlessly remapping out-of-bounds drag moves and
/// button releases onto sibling main/satellite surfaces via global window coordinates.
fn translate_satellite_viewport_events(
    events: &[egui::Event],
    image_rect: egui::Rect,
    origin_display_id: u32,
    sat_origin: Option<egui::Pos2>,
    global_surfaces: &BTreeMap<u32, GlobalSurfaceRect>,
    pointer_tracker: &mut PointerTracker,
    clamp_drag: bool,
) -> Vec<InputEvent> {
    let mut out = Vec::with_capacity(events.len());
    for ev in events {
        if clamp_drag && let Some(origin) = sat_origin {
            match ev {
                egui::Event::PointerMoved(pos) if !image_rect.contains(*pos) => {
                    if let Some((target_sid, norm_x, norm_y)) = resolve_cross_viewport_drag_point(
                        origin + pos.to_vec2(),
                        origin_display_id,
                        global_surfaces,
                    ) {
                        pointer_tracker.set_last_position(Some(*pos));
                        out.push(InputEvent::MouseMoveAbsolute {
                            surface_id: target_sid,
                            norm_x,
                            norm_y,
                        });
                        continue;
                    }
                }
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed: false,
                    ..
                } if !image_rect.contains(*pos) => {
                    if let Some((target_sid, norm_x, norm_y)) = resolve_cross_viewport_drag_point(
                        origin + pos.to_vec2(),
                        origin_display_id,
                        global_surfaces,
                    ) {
                        pointer_tracker.set_last_position(Some(*pos));
                        out.push(InputEvent::MouseMoveAbsolute {
                            surface_id: target_sid,
                            norm_x,
                            norm_y,
                        });
                        out.push(InputEvent::MouseButton {
                            surface_id: target_sid,
                            button: input::mouse_button(*button),
                            pressed: false,
                        });
                        continue;
                    }
                }
                _ => {}
            }
        }
        out.extend(input::translate_with_clamp(
            std::slice::from_ref(ev),
            image_rect,
            u64::from(origin_display_id),
            pointer_tracker,
            clamp_drag,
        ));
    }
    out
}

pub fn map_pointer_to_tile(
    track_rects: &BTreeMap<u16, (u32, egui::Rect)>,
    pos: egui::Pos2,
) -> Option<(u16, u64, egui::Rect, f32, f32)> {
    for (&track_id, &(display_id, rect)) in track_rects {
        if rect.contains(pos) {
            let size = rect.size();
            let norm_x = if size.x > 0.0 {
                ((pos.x - rect.min.x) / size.x).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let norm_y = if size.y > 0.0 {
                ((pos.y - rect.min.y) / size.y).clamp(0.0, 1.0)
            } else {
                0.0
            };
            return Some((track_id, u64::from(display_id), rect, norm_x, norm_y));
        }
    }
    None
}

/// Reads plain text from the operator's local OS clipboard (for `"📤 Push Local"`).
///
/// On Windows reads `CF_UNICODETEXT` directly through the Win32 clipboard API (capped at
/// 1 MiB); on macOS shells out to `pbpaste`; other platforms return `None`. Empty text or
/// clipboard access failures become `None`.
fn read_os_clipboard_text() -> Option<String> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::HGLOBAL;
        use windows::Win32::System::DataExchange::{
            CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
        };
        use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
        const CF_UNICODETEXT_FMT: u32 = 13;
        // SAFETY: `OpenClipboard` is paired with `CloseClipboard` on every path; the clipboard
        // handle is checked non-null before `GlobalLock`, the slice length comes from
        // `GlobalSize` (capped at 1 MiB), the pointer is checked before `GlobalUnlock`, and the
        // UTF-16 slice is only used while the clipboard remains open and locked.
        unsafe {
            if IsClipboardFormatAvailable(CF_UNICODETEXT_FMT).is_err() {
                return None;
            }
            if OpenClipboard(None).is_err() {
                return None;
            }
            let out = match GetClipboardData(CF_UNICODETEXT_FMT) {
                Ok(h) if !h.0.is_null() => {
                    let hg = HGLOBAL(h.0);
                    let size = GlobalSize(hg).min(1024 * 1024);
                    let ptr = GlobalLock(hg);
                    let s = if !ptr.is_null() && size >= 2 {
                        let slice = std::slice::from_raw_parts(ptr.cast::<u16>(), size / 2);
                        let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
                        Some(String::from_utf16_lossy(&slice[..len]))
                    } else {
                        None
                    };
                    if !ptr.is_null() {
                        let _ = GlobalUnlock(hg);
                    }
                    s
                }
                _ => None,
            };
            let _ = CloseClipboard();
            out.filter(|s| !s.is_empty())
        }
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("pbpaste")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .filter(|s| !s.is_empty())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        None
    }
}

/// Resolves a failed session's disconnect detail from the same `session.stats()` snapshot
/// (`last_failure_detail`) that carried the terminal state.
///
/// The UI event log is consulted only as a compatibility fallback when the snapshot has no
/// detail, and only `Failed` state events are accepted so a stale `Connected` or other
/// transition message can never be shown as the disconnect reason.
fn disconnect_detail_from_snapshot(snapshot_detail: Option<&str>, events: &[UiEvent]) -> String {
    if let Some(detail) = snapshot_detail
        .map(str::trim)
        .filter(|detail| !detail.is_empty())
    {
        return detail.to_string();
    }
    events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::ConnectionStateChanged {
                state: SessionConnectionState::Failed,
                detail,
            } if !detail.trim().is_empty() => Some(detail.clone()),
            _ => None,
        })
        .unwrap_or_else(|| "连接已断开".into())
}

/// Translates low-level Windows capture disconnect codes into actionable user guidance.
///
/// Details mentioning `BitBlt` gain advice to install the background Windows service for
/// lock-screen/UAC capture; all other details are returned unchanged.
fn humanize_disconnect_reason(detail: &str) -> String {
    if detail.contains("BitBlt") {
        format!(
            "{detail} —— 远端 Windows 当前运行在普通用户进程模式且会话处于无活动桌面/锁屏状态；请在远端 PrismaDesk 点击「一键启用后台系统服务」（或运行 prismadesk-desktop.exe --install-service），即可彻底脱离 Windows RDP，在开机锁屏、UAC 及物理显卡控制台下稳定直连。"
        )
    } else {
        detail.to_string()
    }
}

/// Largest rectangle with `aspect` that fits in `outer`, centered.
fn fit_aspect(outer: egui::Rect, aspect: f32) -> egui::Rect {
    let size = outer.size();
    if size.x <= 0.0 || size.y <= 0.0 || aspect <= 0.0 {
        return outer;
    }
    let (width, height) = if size.x / size.y > aspect {
        (size.y * aspect, size.y)
    } else {
        (size.x, size.x / aspect)
    };
    egui::Rect::from_center_size(outer.center(), egui::Vec2::new(width, height))
}

/// Snaps rectangle endpoints to exact Retina physical pixel boundaries so texels never sample
/// across half-pixel boundaries.
fn snap_rect_to_physical_pixels(rect: egui::Rect, ppp: f32) -> egui::Rect {
    if ppp <= 0.0 {
        return rect;
    }
    let min_x = (rect.min.x * ppp).round() / ppp;
    let min_y = (rect.min.y * ppp).round() / ppp;
    let max_x = (rect.max.x * ppp).round() / ppp;
    let max_y = (rect.max.y * ppp).round() / ppp;
    egui::Rect::from_min_max(
        egui::pos2(min_x, min_y),
        egui::pos2(max_x.max(min_x), max_y.max(min_y)),
    )
}

/// Computes the target display rectangle for `(width, height)` inside `outer` on a Retina screen.
///
/// `PixelExact1To1` centers an exact physical-pixel-sized rect when it fits (within 0.5 pt),
/// otherwise falls back to aspect-fit; zero dimensions return `outer`. The result is always
/// snapped to physical pixel boundaries.
fn compute_display_rect(
    outer: egui::Rect,
    width: u32,
    height: u32,
    ppp: f32,
    mode: ScaleMode,
) -> egui::Rect {
    if width == 0 || height == 0 {
        return outer;
    }
    let exact_pts = egui::vec2(width as f32 / ppp, height as f32 / ppp);
    let raw = match mode {
        ScaleMode::PixelExact1To1
            if exact_pts.x <= outer.width() + 0.5 && exact_pts.y <= outer.height() + 0.5 =>
        {
            egui::Rect::from_center_size(outer.center(), exact_pts)
        }
        _ => fit_aspect(outer, width as f32 / height as f32),
    };
    snap_rect_to_physical_pixels(raw, ppp)
}

/// Paints a macOS zero-copy IOSurface-backed Metal texture via `egui_glow::CallbackFn`.
///
/// Any fatal OpenGL error latches fallback on `renderer` so subsequent frames revert cleanly to
/// standard CPU `ColorImage` texture upload.
#[cfg(target_os = "macos")]
fn paint_macos_gpu_frame(
    painter: &egui::Painter,
    rect: egui::Rect,
    renderer: &Arc<Mutex<crate::macos_gl_surface::MacGlIoSurfaceRenderer>>,
    session_id: u64,
    track_id: u16,
    frame: Arc<crate::decode::metal_csc::MacIoSurfaceFrame>,
    nearest: bool,
) {
    let renderer = Arc::clone(renderer);
    let callback = eframe::egui_glow::CallbackFn::new(move |_info, glow_painter| {
        let mut guard = renderer.lock();
        if let Err(err) =
            guard.paint_frame(glow_painter.gl(), session_id, track_id, &frame, nearest)
        {
            guard.trigger_fallback(&err);
        }
    });
    painter.add(egui::PaintCallback {
        rect,
        callback: Arc::new(callback),
    });
}

/// Uses nearest filtering at 1:1 and 2:1, and linear filtering at other scales.
/// Live video textures do not need per-frame mipmap generation.
fn select_texture_options(
    frame_size: (u32, u32),
    image_rect: Option<egui::Rect>,
    ppp: f32,
    mode: ScaleMode,
) -> egui::TextureOptions {
    let (fw, fh) = frame_size;
    if fw == 0 || fh == 0 {
        return egui::TextureOptions::LINEAR;
    }
    let Some(rect) = image_rect else {
        return if mode == ScaleMode::PixelExact1To1 {
            egui::TextureOptions::NEAREST
        } else {
            egui::TextureOptions::LINEAR
        };
    };
    let phys_w = rect.width() * ppp;
    let phys_h = rect.height() * ppp;

    let is_1to1 = (phys_w - fw as f32).abs() <= 1.0 && (phys_h - fh as f32).abs() <= 1.0;
    let is_2to1 =
        (phys_w - (fw * 2) as f32).abs() <= 1.5 && (phys_h - (fh * 2) as f32).abs() <= 1.5;
    if is_1to1 || is_2to1 {
        egui::TextureOptions::NEAREST
    } else {
        egui::TextureOptions {
            magnification: egui::TextureFilter::Linear,
            minification: egui::TextureFilter::Linear,
            wrap_mode: egui::TextureWrapMode::ClampToEdge,
            mipmap_mode: None,
        }
    }
}

/// File-name fragments (lowercase) that identify CJK-capable fonts during a system font scan.
const CJK_FONT_NAME_HINTS: &[&str] = &[
    "pingfang",
    "heiti",
    "hiragino",
    "songti",
    "notosanscjk",
    "notosanssc",
    "notoserifcjk",
    "sourcehansans",
    "sourcehanserif",
    "msyh",
    "simhei",
    "simsun",
    "deng",
    "arial unicode",
    "wqy",
];

/// Known system CJK font paths per platform, followed by matching files found in system font
/// directories. Recent macOS releases move several CJK fonts into `Supplemental` or ship them
/// as on-demand assets, so the legacy top-level paths alone are not sufficient.
fn cjk_font_candidates() -> Vec<PathBuf> {
    let known: &[&str] = if cfg!(windows) {
        &[
            r"C:\Windows\Fonts\msyh.ttc",
            r"C:\Windows\Fonts\msyh.ttf",
            r"C:\Windows\Fonts\simhei.ttf",
            r"C:\Windows\Fonts\simsun.ttc",
            r"C:\Windows\Fonts\Deng.ttf",
        ]
    } else if cfg!(target_os = "macos") {
        &[
            "/System/Library/Fonts/PingFang.ttc",
            "/System/Library/Fonts/STHeiti Medium.ttc",
            "/System/Library/Fonts/STHeiti Light.ttc",
            "/System/Library/Fonts/Hiragino Sans GB.ttc",
            "/System/Library/Fonts/Supplemental/PingFang.ttc",
            "/System/Library/Fonts/Supplemental/STHeiti Medium.ttc",
            "/System/Library/Fonts/Supplemental/Hiragino Sans GB.ttc",
            "/System/Library/Fonts/Supplemental/Songti.ttc",
            "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
            "/Library/Fonts/Arial Unicode.ttf",
            "/System/Library/Fonts/Supplemental/NotoSansCJK-Regular.ttc",
            "/System/Library/Fonts/Supplemental/NotoSansSC-Regular.otf",
        ]
    } else {
        &[
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        ]
    };
    let mut paths: Vec<PathBuf> = known.iter().map(PathBuf::from).collect();
    let mut dirs = Vec::new();
    if cfg!(windows) {
        dirs.push(PathBuf::from(r"C:\Windows\Fonts"));
    } else if cfg!(target_os = "macos") {
        dirs.push(PathBuf::from("/System/Library/Fonts"));
        dirs.push(PathBuf::from("/System/Library/Fonts/Supplemental"));
        dirs.push(PathBuf::from("/Library/Fonts"));
        if let Some(home) = std::env::var_os("HOME") {
            dirs.push(PathBuf::from(home).join("Library/Fonts"));
        }
    } else {
        dirs.push(PathBuf::from("/usr/share/fonts"));
        dirs.push(PathBuf::from("/usr/local/share/fonts"));
    }
    for dir in dirs {
        collect_cjk_font_files(&dir, 0, &mut paths);
    }
    paths
}

/// Appends CJK-named font files from `dir` (bounded depth) that are not already in `out`.
fn collect_cjk_font_files(dir: &std::path::Path, depth: u8, out: &mut Vec<PathBuf>) {
    if depth > 2 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_cjk_font_files(&path, depth + 1, out);
            continue;
        }
        let supported_ext = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "ttf" | "ttc" | "otf"));
        if !supported_ext {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if CJK_FONT_NAME_HINTS.iter().any(|hint| name.contains(hint)) && !out.contains(&path) {
            out.push(path);
        }
    }
}

/// egui's built-in fonts have no CJK glyphs; add a verified system CJK font face so Chinese
/// labels render. A candidate is used only when its sfnt/TTC directory parses and its Unicode
/// `cmap` maps `'中'` to a non-zero glyph; otherwise the next candidate is tried.
fn install_cjk_font(ctx: &egui::Context) {
    let candidates = cjk_font_candidates();
    for path in &candidates {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let Some(face_index) = find_cjk_face_index(&bytes) else {
            tracing::debug!(path = %path.display(), "skipping font without a readable CJK face");
            continue;
        };
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert(
            "system-cjk".into(),
            Arc::new(egui::FontData::from_blob(Arc::new(bytes), face_index)),
        );
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts
                .families
                .entry(family)
                .or_default()
                .push("system-cjk".into());
        }
        ctx.set_fonts(fonts);
        tracing::info!(path = %path.display(), face_index, "installed system CJK font");
        return;
    }
    warn!(
        "no usable system CJK font found (tried {} candidates); Chinese text may not render",
        candidates.len()
    );
}

fn read_be_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice = bytes.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_be_bytes([slice[0], slice[1]]))
}

fn read_be_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Finds the first face in a `.ttf` / `.otf` / `.ttc` file whose Unicode `cmap` maps `'中'`
/// (U+4E2D) to a non-zero glyph. Returns `None` for malformed files or non-CJK fonts.
fn find_cjk_face_index(bytes: &[u8]) -> Option<u32> {
    const PROBE_CODEPOINT: u32 = '中' as u32;
    let is_collection = bytes.starts_with(b"ttcf");
    let face_count = if is_collection {
        read_be_u32(bytes, 8)?
    } else {
        1
    };
    if face_count == 0 || face_count > 1024 {
        return None;
    }
    for index in 0..face_count {
        let face_offset = if is_collection {
            let entry = 12usize.checked_add((index as usize).checked_mul(4)?)?;
            read_be_u32(bytes, entry)? as usize
        } else {
            0
        };
        if face_has_cjk_glyph(bytes, face_offset, PROBE_CODEPOINT) {
            return Some(index);
        }
    }
    None
}

/// Looks up the `cmap` table of one sfnt face. Table offsets in both TTF and TTC files are
/// absolute from the start of the file.
fn face_has_cjk_glyph(bytes: &[u8], face_offset: usize, codepoint: u32) -> bool {
    let Some(num_tables) = face_offset
        .checked_add(4)
        .and_then(|offset| read_be_u16(bytes, offset))
    else {
        return false;
    };
    let Some(records_start) = face_offset.checked_add(12) else {
        return false;
    };
    for table_index in 0..usize::from(num_tables) {
        let Some(record) = table_index
            .checked_mul(16)
            .and_then(|delta| records_start.checked_add(delta))
        else {
            return false;
        };
        if bytes.get(record..record.saturating_add(4)) != Some(b"cmap") {
            continue;
        }
        let Some(cmap_offset) = read_be_u32(bytes, record + 8).map(|value| value as usize) else {
            return false;
        };
        return cmap_has_codepoint(bytes, cmap_offset, codepoint);
    }
    false
}

/// Checks Unicode `cmap` subtables (platform 0, or Windows platform 3 encoding 1 / 10) for
/// `codepoint`, preferring format 12 and format 4 subtables.
fn cmap_has_codepoint(bytes: &[u8], cmap_offset: usize, codepoint: u32) -> bool {
    let Some(num_subtables) = cmap_offset
        .checked_add(2)
        .and_then(|offset| read_be_u16(bytes, offset))
    else {
        return false;
    };
    let Some(records_start) = cmap_offset.checked_add(4) else {
        return false;
    };
    for index in 0..usize::from(num_subtables) {
        let Some(record) = index
            .checked_mul(8)
            .and_then(|delta| records_start.checked_add(delta))
        else {
            return false;
        };
        let (Some(platform), Some(encoding)) =
            (read_be_u16(bytes, record), read_be_u16(bytes, record + 2))
        else {
            return false;
        };
        let is_unicode = platform == 0 || (platform == 3 && (encoding == 1 || encoding == 10));
        if !is_unicode {
            continue;
        }
        let Some(subtable_offset) = read_be_u32(bytes, record + 4)
            .and_then(|delta| cmap_offset.checked_add(delta as usize))
        else {
            return false;
        };
        match read_be_u16(bytes, subtable_offset) {
            Some(12) if cmap_format12_has(bytes, subtable_offset, codepoint) => return true,
            Some(4) if cmap_format4_has(bytes, subtable_offset, codepoint) => return true,
            _ => {}
        }
    }
    false
}

/// Segment-mapped format 12 subtable (`num_groups` sorted `(start, end, start_glyph)` records).
fn cmap_format12_has(bytes: &[u8], subtable: usize, codepoint: u32) -> bool {
    let (Some(length), Some(num_groups)) = (
        read_be_u32(bytes, subtable + 4).map(|value| value as usize),
        read_be_u32(bytes, subtable + 12).map(|value| value as usize),
    ) else {
        return false;
    };
    let Some(end) = subtable.checked_add(length) else {
        return false;
    };
    if end > bytes.len() {
        return false;
    }
    let groups_start = subtable + 16;
    let required = num_groups
        .checked_mul(12)
        .and_then(|size| groups_start.checked_add(size));
    if required.map_or(true, |last| last > end) {
        return false;
    }
    let mut lo = 0usize;
    let mut hi = num_groups;
    while lo < hi {
        let mid = (lo + hi) / 2;
        let record = groups_start + mid * 12;
        let (Some(start), Some(last), Some(start_glyph)) = (
            read_be_u32(bytes, record),
            read_be_u32(bytes, record + 4),
            read_be_u32(bytes, record + 8),
        ) else {
            return false;
        };
        if codepoint < start {
            hi = mid;
        } else if codepoint > last {
            lo = mid + 1;
        } else {
            return start_glyph
                .checked_add(codepoint - start)
                .is_some_and(|glyph| glyph != 0);
        }
    }
    false
}

/// Segment-mapped format 4 BMP subtable, handling both `idRangeOffset == 0` and glyph-array
/// indirection with `idDelta` wrap-around.
fn cmap_format4_has(bytes: &[u8], subtable: usize, codepoint: u32) -> bool {
    let Ok(code) = u16::try_from(codepoint) else {
        return false;
    };
    let (Some(length), Some(seg_count_x2)) = (
        read_be_u16(bytes, subtable + 2).map(|value| value as usize),
        read_be_u16(bytes, subtable + 6).map(|value| value as usize),
    ) else {
        return false;
    };
    if seg_count_x2 == 0 || seg_count_x2 % 2 != 0 {
        return false;
    }
    let seg_count = seg_count_x2 / 2;
    let Some(end) = subtable.checked_add(length) else {
        return false;
    };
    if end > bytes.len() {
        return false;
    }
    let end_codes = subtable + 14;
    let Some(start_codes) = end_codes
        .checked_add(seg_count_x2)
        .and_then(|offset| offset.checked_add(2))
    else {
        return false;
    };
    let deltas = start_codes + seg_count_x2;
    let range_offsets = deltas + seg_count_x2;
    if range_offsets + seg_count_x2 > end {
        return false;
    }
    for index in 0..seg_count {
        let (Some(end_code), Some(start_code), Some(delta)) = (
            read_be_u16(bytes, end_codes + index * 2),
            read_be_u16(bytes, start_codes + index * 2),
            read_be_u16(bytes, deltas + index * 2).map(|value| value as i16 as i32),
        ) else {
            return false;
        };
        if code > end_code {
            continue;
        }
        if code < start_code {
            return false;
        }
        let Some(range_offset_pos) = range_offsets.checked_add(index * 2) else {
            return false;
        };
        let Some(range_offset) = read_be_u16(bytes, range_offset_pos).map(|value| value as usize)
        else {
            return false;
        };
        if range_offset == 0 {
            let glyph = ((i32::from(code) + delta) & 0xFFFF) as u16;
            return glyph != 0;
        }
        let Some(glyph_addr) = range_offset_pos
            .checked_add(range_offset)
            .and_then(|base| base.checked_add(usize::from(code - start_code) * 2))
        else {
            return false;
        };
        if glyph_addr + 2 > end {
            return false;
        }
        let Some(raw_glyph) = read_be_u16(bytes, glyph_addr) else {
            return false;
        };
        if raw_glyph == 0 {
            return false;
        }
        let glyph = ((i32::from(raw_glyph) + delta) & 0xFFFF) as u16;
        return glyph != 0;
    }
    false
}

/// Unit tests for layout geometry, wall placement, input dispatch and modifier release.
/// Coalesces redundant pointer motion and splits a trailing `MouseMoveAbsolute` out of a mixed
/// batch so pure absolute cursor motion can take the unreliable latest-value slot without stalling
/// behind discrete clicks or keys in the reliable stream.
fn split_coalesced_input_tail(events: &[InputEvent]) -> (Vec<InputEvent>, Vec<InputEvent>) {
    let mut coalesced = input::coalesce_input_events(events);
    let has_button_press = coalesced
        .iter()
        .any(|ev| matches!(ev, InputEvent::MouseButton { pressed: true, .. }));
    if !has_button_press
        && coalesced.len() > 1
        && matches!(coalesced.last(), Some(InputEvent::MouseMoveAbsolute { .. }))
    {
        let tail = coalesced.pop().expect("non-empty tail");
        return (coalesced, vec![tail]);
    }
    (coalesced, Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::DecodedFrame;

    fn push_u16(out: &mut Vec<u8>, value: u16) {
        out.extend_from_slice(&value.to_be_bytes());
    }

    fn push_u32(out: &mut Vec<u8>, value: u32) {
        out.extend_from_slice(&value.to_be_bytes());
    }

    /// Builds a minimal `cmap` with one Windows Unicode subtable in format 4 (`idRangeOffset`
    /// indirection) or format 12.
    fn test_cmap(format: u16, codepoint: u32, glyph: u32) -> Vec<u8> {
        let mut cmap = Vec::new();
        push_u16(&mut cmap, 0);
        push_u16(&mut cmap, 1);
        push_u16(&mut cmap, 3);
        push_u16(&mut cmap, if format == 12 { 10 } else { 1 });
        push_u32(&mut cmap, 12);
        match format {
            12 => {
                push_u16(&mut cmap, 12);
                push_u16(&mut cmap, 0);
                push_u32(&mut cmap, 28);
                push_u32(&mut cmap, 0);
                push_u32(&mut cmap, 1);
                push_u32(&mut cmap, codepoint);
                push_u32(&mut cmap, codepoint);
                push_u32(&mut cmap, glyph);
            }
            4 => {
                let code = codepoint as u16;
                push_u16(&mut cmap, 4);
                push_u16(&mut cmap, 26);
                push_u16(&mut cmap, 0);
                push_u16(&mut cmap, 2);
                push_u16(&mut cmap, 2);
                push_u16(&mut cmap, 0);
                push_u16(&mut cmap, 0);
                push_u16(&mut cmap, code);
                push_u16(&mut cmap, 0);
                push_u16(&mut cmap, code);
                push_u16(&mut cmap, 0);
                push_u16(&mut cmap, 2);
                push_u16(&mut cmap, glyph as u16);
            }
            other => panic!("unsupported test cmap format {other}"),
        }
        cmap
    }

    /// Wraps raw `cmap` tables into a TTF or TTC container, fixing up absolute table offsets.
    fn test_sfnt(format: u16, faces: &[(u32, u32)]) -> Vec<u8> {
        let cmaps: Vec<Vec<u8>> = faces
            .iter()
            .map(|&(code, glyph)| test_cmap(format, code, glyph))
            .collect();
        let is_ttc = faces.len() > 1;
        let header_len = if is_ttc {
            12 + faces.len() * 4
        } else {
            12 + 16
        };
        let mut out = Vec::new();
        if is_ttc {
            out.extend_from_slice(b"ttcf");
            push_u32(&mut out, 0x0001_0000);
            push_u32(&mut out, faces.len() as u32);
            let mut face_offset = header_len;
            for cmap in &cmaps {
                push_u32(&mut out, face_offset as u32);
                face_offset += 12 + 16 + cmap.len();
            }
        }
        let mut cmap_offset = header_len;
        for cmap in &cmaps {
            if is_ttc {
                cmap_offset = out.len() + 12 + 16;
            }
            out.extend_from_slice(&[0, 1, 0, 0]);
            push_u16(&mut out, 1);
            push_u16(&mut out, 0);
            push_u16(&mut out, 0);
            push_u16(&mut out, 0);
            out.extend_from_slice(b"cmap");
            push_u32(&mut out, 0);
            push_u32(&mut out, cmap_offset as u32);
            push_u32(&mut out, cmap.len() as u32);
            out.extend_from_slice(cmap);
            cmap_offset += cmap.len();
        }
        out
    }

    #[test]
    fn cjk_face_probe_handles_format12_and_missing_glyphs() {
        let cjk = test_sfnt(12, &[(0x4E2D, 10)]);
        assert_eq!(find_cjk_face_index(&cjk), Some(0));

        let missing = test_sfnt(12, &[(0x0041, 1)]);
        assert_eq!(find_cjk_face_index(&missing), None);

        let zero_glyph = test_sfnt(12, &[(0x4E2D, 0)]);
        assert_eq!(find_cjk_face_index(&zero_glyph), None);
    }

    #[test]
    fn cjk_face_probe_selects_the_cjk_face_inside_a_ttc_with_format4() {
        let collection = test_sfnt(4, &[(0x0041, 1), (0x4E2D, 42)]);
        assert_eq!(find_cjk_face_index(&collection), Some(1));
    }

    #[test]
    fn cjk_face_probe_rejects_truncated_inputs_without_panicking() {
        let valid = test_sfnt(4, &[(0x4E2D, 42)]);
        assert_eq!(find_cjk_face_index(&[]), None);
        assert_eq!(find_cjk_face_index(b"ttcf"), None);
        assert_eq!(find_cjk_face_index(b"not a font at all"), None);
        for cut in 0..valid.len() {
            assert_eq!(find_cjk_face_index(&valid[..cut]), None, "cut={cut}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_system_fonts_yield_a_loadable_cjk_face() {
        let candidates = cjk_font_candidates();
        let found = candidates.iter().find_map(|path| {
            let bytes = std::fs::read(path).ok()?;
            let index = find_cjk_face_index(&bytes)?;
            Some((path, bytes, index))
        });
        let (path, bytes, index) = found.expect("Windows ships at least one CJK font");
        let font = egui::FontData::from_blob(Arc::new(bytes), index);
        assert!(!font.bytes().is_empty(), "loaded CJK font from {path:?}");
    }

    #[test]
    fn picture_fits_inside_the_panel_and_keeps_aspect() {
        let outer = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(1000.0, 600.0));
        let wide = fit_aspect(outer, 16.0 / 9.0);
        assert!((wide.width() - 1000.0).abs() < 0.01);
        assert!((wide.height() - 562.5).abs() < 0.01);
        assert!(outer.contains_rect(wide));

        let tall = fit_aspect(outer, 9.0 / 16.0);
        assert!((tall.height() - 600.0).abs() < 0.01);
        assert!(outer.contains_rect(tall));
    }

    #[test]
    fn retina_snapping_aligns_to_physical_pixels_and_disables_per_frame_mipmaps() {
        let outer = egui::Rect::from_min_size(egui::pos2(0.3, 0.7), egui::vec2(1200.0, 800.0));
        let rect = compute_display_rect(outer, 1920, 1080, 2.0, ScaleMode::PixelExact1To1);
        assert!(((rect.width() * 2.0) - 1920.0).abs() < 0.01);
        assert!(((rect.height() * 2.0) - 1080.0).abs() < 0.01);
        assert_eq!(
            select_texture_options((1920, 1080), Some(rect), 2.0, ScaleMode::PixelExact1To1),
            egui::TextureOptions::NEAREST
        );

        let downscaled = compute_display_rect(
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600.0, 400.0)),
            3840,
            2160,
            2.0,
            ScaleMode::FitWindow,
        );
        let opts =
            select_texture_options((3840, 2160), Some(downscaled), 2.0, ScaleMode::FitWindow);
        assert_eq!(
            opts.mipmap_mode, None,
            "live video uploads must never trigger per-frame glGenerateMipmap"
        );
    }

    #[test]
    fn wall_without_topology_uses_frame_size_and_does_not_guess_refresh_or_position() {
        let portrait = WallTileSpec::for_track(9, u32::MAX, (720, 1280), None);
        let small = WallTileSpec::for_track(5, 7, (1024, 768), None);
        assert_eq!((portrait.desktop_x, portrait.desktop_y), (0, 0));
        assert_eq!(portrait.refresh_hz, 0);
        assert_eq!(
            display_mode_label(portrait.width, portrait.height, portrait.refresh_hz),
            "720×1280"
        );
        assert_eq!((small.width, small.height), (1024, 768));
        let outer = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
        let tiles = compute_wall_placements(outer, &[portrait, small], 1.0, ScaleMode::FitWindow);
        assert_eq!(tiles[0].display_id, 7);
        assert_eq!(tiles[1].display_id, u32::MAX);
        assert!(tiles[1].image_rect.width() < tiles[1].image_rect.height());
    }

    #[test]
    fn mixed_remote_displays_fit_one_window_and_route_pointer_to_each_display() {
        let outer = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1920.0, 1080.0));
        // Deliberately shuffled. The remote desktop extends above and left of its primary.
        let specs = [
            (3, 40, 2560, 0, 1280, 1024, 75),
            (0, 10, 0, -1440, 3440, 1440, 120),
            (2, 30, 0, 0, 2560, 1440, 144),
            (1, 20, -1080, 0, 1080, 1920, 50),
        ]
        .map(
            |(track_id, display_id, desktop_x, desktop_y, width, height, refresh_hz)| {
                let display = DisplayDescriptor {
                    display_id,
                    name: format!("Display {display_id}"),
                    gpu_adapter_name: "test".into(),
                    is_primary: display_id == 30,
                    is_virtual_idd: false,
                    is_seamless_sandbox: false,
                    desktop_x,
                    desktop_y,
                    width,
                    height,
                    refresh_hz,
                    dpi_scale_percent: 125,
                    hdr_enabled: false,
                };
                WallTileSpec::for_track(track_id, display_id, (0, 0), Some(&display))
            },
        );

        assert_eq!(wall_grid_dimensions(1), (1, 1));
        assert_eq!(wall_grid_dimensions(2), (2, 1));
        assert_eq!(wall_grid_dimensions(3), (2, 2));
        assert_eq!(wall_grid_dimensions(4), (2, 2));
        assert_eq!(wall_grid_dimensions(5), (3, 2));

        let placements = compute_wall_placements(outer, &specs, 2.0, ScaleMode::FitWindow);
        assert_eq!(placements.len(), 4);
        assert_eq!(
            placements.iter().map(|p| p.display_id).collect::<Vec<_>>(),
            vec![10, 20, 30, 40],
            "tiles follow the remote desktop's spatial order"
        );
        assert_eq!(
            placements.iter().map(|p| p.refresh_hz).collect::<Vec<_>>(),
            vec![120, 50, 144, 75]
        );

        // A single local window must preserve each remote display's own aspect ratio.
        for i in 0..placements.len() {
            let r = placements[i].image_rect;
            assert!(outer.contains_rect(r));
            let aspect = r.width() / r.height();
            let expected = placements[i].width as f32 / placements[i].height as f32;
            assert!((aspect - expected).abs() < 0.02, "aspect={aspect}");
            for j in (i + 1)..placements.len() {
                assert!(
                    !r.intersects(placements[j].image_rect),
                    "tile {i} ({r:?}) must not overlap tile {j} ({:?})",
                    placements[j].image_rect
                );
            }
        }

        // Verify pointer hit-testing maps cursor coordinates inside each tile to its exact `display_id`!
        let track_rects = compute_wall_layout(outer, &specs, 2.0, ScaleMode::FitWindow);
        for p in &placements {
            let center = p.image_rect.center();
            let (hit_track, hit_surface, _rect, nx, ny) =
                map_pointer_to_tile(&track_rects, center).expect("cursor inside tile must hit");
            assert_eq!(hit_track, p.track_id);
            assert_eq!(hit_surface, u64::from(p.display_id));
            assert!((nx - 0.5).abs() < 0.01);
            assert!((ny - 0.5).abs() < 0.01);
        }
    }

    #[test]
    fn simultaneous_broadcast_dispatches_chord_across_all_sessions_and_uncapture_releases_all_modifiers()
     {
        let chord = build_system_chord_events(SystemChord::CtrlShiftEsc);
        assert_eq!(
            chord.len(),
            6,
            "Ctrl+Shift+Esc must contain 3 key-downs + 3 reverse key-ups"
        );

        // Single-target mode (`broadcast == false`): only active session (index 1) receives the batch.
        let mut per_session_single: Vec<Vec<InputEvent>> = vec![Vec::new(); 3];
        dispatch_input_to_sinks(
            3,
            1,
            false,
            &chord,
            |_| false,
            |idx, batch| {
                per_session_single[idx].extend_from_slice(batch);
            },
        );
        assert!(per_session_single[0].is_empty());
        assert_eq!(per_session_single[1], chord);
        assert!(per_session_single[2].is_empty());

        // Simultaneous Broadcast Mode (`broadcast == true`): ALL 3 connected hosts receive the chord!
        let mut per_session_bcast: Vec<Vec<InputEvent>> = vec![Vec::new(); 3];
        dispatch_input_to_sinks(
            3,
            1,
            true,
            &chord,
            |_| false,
            |idx, batch| {
                per_session_bcast[idx].extend_from_slice(batch);
            },
        );
        for idx in 0..3 {
            assert_eq!(
                per_session_bcast[idx], chord,
                "session {idx} must receive simultaneous broadcast chord"
            );
        }

        // Uncapturing must emit explicit key-ups for all 8 modifier keys + `ReleaseAllKeys`
        // BEFORE setting `captured = false`!
        let mut captured = true;
        let mut sent_while_still_captured = false;
        let mut released_events = Vec::new();
        uncapture_with_release(&mut captured, |batch| {
            // Observe state at the exact instant the release batch is transmitted:
            sent_while_still_captured = true;
            released_events = batch;
        });
        assert!(sent_while_still_captured);
        assert!(
            !captured,
            "captured must become false after sending modifier release batch"
        );
        assert_eq!(
            released_events.len(),
            9,
            "8 modifier key-ups + InputEvent::ReleaseAllKeys"
        );
        for ev in &released_events[..8] {
            assert!(
                matches!(ev, InputEvent::KeyboardKey { pressed: false, .. }),
                "expected modifier key-up, got {ev:?}"
            );
        }
        assert_eq!(released_events[8], InputEvent::ReleaseAllKeys);
    }

    #[test]
    fn display_switch_pause_filters_satellite_and_global_hook_input_per_session() {
        let key_down = InputEvent::KeyboardKey {
            scancode: 0x1E,
            vk_code: 0x41,
            pressed: true,
            is_extended: false,
        };
        let key_up = InputEvent::KeyboardKey {
            scancode: 0x1E,
            vk_code: 0x41,
            pressed: false,
            is_extended: false,
        };
        let mouse_down = InputEvent::MouseButton {
            surface_id: 10,
            button: prismadesk_proto::MouseButton::Left,
            pressed: true,
        };
        let mouse_up = InputEvent::MouseButton {
            surface_id: 10,
            button: prismadesk_proto::MouseButton::Left,
            pressed: false,
        };
        let batch = vec![
            key_down,
            key_up.clone(),
            mouse_down,
            mouse_up.clone(),
            InputEvent::UnicodeText {
                text: "blocked".into(),
            },
            InputEvent::ReleaseAllKeys,
        ];
        let releases = vec![key_up, mouse_up, InputEvent::ReleaseAllKeys];
        let paused = [false, true, false];

        // The focused satellite or global hook targets only session 1: new input is paused, but
        // release events still reach the old surface so nothing remains held.
        let mut received: Vec<Vec<InputEvent>> = vec![Vec::new(); 3];
        dispatch_input_to_sinks(
            3,
            1,
            false,
            &batch,
            |idx| paused[idx],
            |idx, batch| {
                received[idx].extend_from_slice(batch);
            },
        );
        assert!(received[0].is_empty());
        assert_eq!(received[1], releases);
        assert!(received[2].is_empty());

        // Broadcast keeps sessions 0 and 2 unchanged while only the switching session is paused.
        let mut received: Vec<Vec<InputEvent>> = vec![Vec::new(); 3];
        dispatch_input_to_sinks(
            3,
            1,
            true,
            &batch,
            |idx| paused[idx],
            |idx, batch| {
                received[idx].extend_from_slice(batch);
            },
        );
        assert_eq!(received[0], batch);
        assert_eq!(received[1], releases);
        assert_eq!(received[2], batch);
    }

    #[test]
    fn broadcast_keyboard_ime_paste_keys_and_system_chords_obey_per_session_pause() {
        let key_down = InputEvent::KeyboardKey {
            scancode: 0x1E,
            vk_code: 0x41,
            pressed: true,
            is_extended: false,
        };
        let key_up = InputEvent::KeyboardKey {
            scancode: 0x1E,
            vk_code: 0x41,
            pressed: false,
            is_extended: false,
        };
        let ime_text = InputEvent::UnicodeText {
            text: "中文".into(),
        };
        let paused = [false, true, false];

        // Broadcast main-window keyboard + IME: the paused session gets the release events but
        // neither the new key-down nor the IME text reaches its old surface.
        let keyboard_batch = vec![
            key_down.clone(),
            key_up.clone(),
            ime_text.clone(),
            InputEvent::ReleaseAllKeys,
        ];
        let mut received: Vec<Vec<InputEvent>> = vec![Vec::new(); 3];
        dispatch_input_to_sinks(
            3,
            1,
            true,
            &keyboard_batch,
            |idx| paused[idx],
            |idx, batch| received[idx].extend_from_slice(batch),
        );
        assert_eq!(received[0], keyboard_batch);
        assert_eq!(
            received[1],
            vec![key_up.clone(), InputEvent::ReleaseAllKeys]
        );
        assert_eq!(received[2], keyboard_batch);

        // Broadcast paste synthesized V key: only queued clipboard targets are dispatched, and
        // the paused target receives just the key-up release.
        let v_key = input::win32_key(egui::Key::V).expect("V key mapping");
        let v_events = vec![
            InputEvent::KeyboardKey {
                scancode: v_key.scancode,
                vk_code: v_key.vk,
                pressed: true,
                is_extended: v_key.extended,
            },
            InputEvent::KeyboardKey {
                scancode: v_key.scancode,
                vk_code: v_key.vk,
                pressed: false,
                is_extended: v_key.extended,
            },
        ];
        let mut paste_received: Vec<Vec<InputEvent>> = vec![Vec::new(); 3];
        for idx in [1usize, 2] {
            dispatch_input_to_sinks(
                3,
                idx,
                false,
                &v_events,
                |session| paused[session],
                |session, batch| paste_received[session].extend_from_slice(batch),
            );
        }
        assert!(paste_received[0].is_empty());
        assert_eq!(paste_received[1], vec![v_events[1].clone()]);
        assert_eq!(paste_received[2], v_events);

        // System chord in broadcast mode: paused targets receive only the chord key-ups, never a
        // fresh chord key-down.
        let chord = build_system_chord_events(SystemChord::CtrlShiftEsc);
        let chord_releases: Vec<InputEvent> = chord
            .iter()
            .filter(|event| matches!(event, InputEvent::KeyboardKey { pressed: false, .. }))
            .cloned()
            .collect();
        assert_eq!(chord_releases.len(), 3);
        let mut chord_received: Vec<Vec<InputEvent>> = vec![Vec::new(); 3];
        dispatch_input_to_sinks(
            3,
            1,
            true,
            &chord,
            |idx| paused[idx],
            |idx, batch| chord_received[idx].extend_from_slice(batch),
        );
        assert_eq!(chord_received[0], chord);
        assert_eq!(chord_received[1], chord_releases);
        assert_eq!(chord_received[2], chord);
    }

    #[test]
    fn satellite_cursor_dedup_key_tracks_bitmap_availability_and_window_generation() {
        use crate::viewer::DecodedCursorShape;

        let shape = Arc::new(DecodedCursorShape {
            width: 4,
            height: 4,
            hotspot_x: 1,
            hotspot_y: 1,
            rgba: vec![255; 4 * 4 * 4],
        });
        let snapshot = |shape_hash: u64, shape: Option<Arc<DecodedCursorShape>>, visible: bool| {
            RemoteCursorSnapshot {
                has_updates: true,
                surface_id: 10,
                x: 100,
                y: 200,
                visible,
                shape_hash,
                shape,
            }
        };

        // No cursor update has arrived yet, so nothing is forwarded.
        assert_eq!(
            satellite_cursor_update_due(&RemoteCursorSnapshot::default(), None, Some(1)),
            None
        );

        // The first update records shape availability and the current window generation.
        let first_snapshot = snapshot(77, None, true);
        let first_key = satellite_cursor_update_due(&first_snapshot, None, Some(1))
            .expect("first cursor update is forwarded");
        assert!(!first_key.shape_available);
        assert_eq!(first_key.window_generation, Some(1));
        assert_eq!(
            satellite_cursor_update_due(&first_snapshot, Some(first_key), Some(1)),
            None,
            "identical snapshot and window generation stay deduplicated"
        );

        // A bitmap refresh for the same shape hash (None -> Some) must be forwarded.
        let refreshed = snapshot(77, Some(Arc::clone(&shape)), true);
        let refreshed_key = satellite_cursor_update_due(&refreshed, Some(first_key), Some(1))
            .expect("bitmap availability change must resend");
        assert!(refreshed_key.shape_available);
        assert_eq!(refreshed_key.shape_hash, 77);

        // Losing the bitmap for the same hash must be forwarded so the window falls back.
        let missing = snapshot(77, None, true);
        let missing_key = satellite_cursor_update_due(&missing, Some(refreshed_key), Some(1))
            .expect("losing the bitmap must resend for the default-arrow fallback");
        assert!(!missing_key.shape_available);

        // A replaced satellite window (new generation) receives the same cursor again.
        let replaced = satellite_cursor_update_due(&missing, Some(missing_key), Some(2))
            .expect("new window generation must receive the current cursor");
        assert_eq!(replaced.window_generation, Some(2));
        assert_eq!(
            satellite_cursor_update_due(&missing, Some(replaced), Some(2)),
            None
        );

        // Remote-initiated hiding remains a distinct update with visible=false preserved.
        let hidden = snapshot(77, None, false);
        let hidden_key = satellite_cursor_update_due(&hidden, Some(replaced), Some(2))
            .expect("visibility change must be forwarded");
        assert!(!hidden_key.visible);
        assert_eq!(
            satellite_cursor_update_due(&hidden, Some(hidden_key), Some(2)),
            None
        );

        // Window generation presence (open vs absent) and pointer position both participate.
        assert!(
            satellite_cursor_update_due(&hidden, Some(hidden_key), None).is_some(),
            "window generation presence participates in the dedup key"
        );
        let moved = RemoteCursorSnapshot {
            x: 101,
            ..hidden.clone()
        };
        assert!(satellite_cursor_update_due(&moved, Some(hidden_key), Some(2)).is_some());
    }

    #[test]
    fn satellite_sync_rebinds_existing_windows_after_error_and_clears_only_replaced_sinks() {
        struct FakeBackend {
            replaced: Vec<u32>,
            open_windows: Vec<u32>,
            sync_result: Result<(), String>,
        }

        impl SatelliteSyncBackend for FakeBackend {
            fn displays_to_replace_or_remove(
                &self,
                _displays: &[DisplayDescriptor],
                _mapping_report: Option<&DisplayMappingReport>,
                _track_displays: &[(u16, u32, u64)],
            ) -> Vec<u32> {
                self.replaced.clone()
            }

            fn sync_topology(
                &mut self,
                _displays: &[DisplayDescriptor],
                _mapping_report: Option<&DisplayMappingReport>,
                _track_displays: &[(u16, u32, u64)],
            ) -> Result<(), String> {
                self.sync_result.clone()
            }

            fn make_frame_sink(&self, display_id: u32) -> Option<crate::decode::RgbaFrameSink> {
                self.open_windows.contains(&display_id).then(|| {
                    Arc::new(|_view: crate::decode::RgbaFrameView<'_>| {})
                        as crate::decode::RgbaFrameSink
                })
            }
        }

        let display = |display_id: u32| DisplayDescriptor {
            display_id,
            name: format!("DISPLAY{display_id}"),
            gpu_adapter_name: "test".into(),
            is_primary: display_id == 10,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x: 0,
            desktop_y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        };
        let displays = vec![display(10), display(20), display(30), display(40)];
        let track_displays = [(1u16, 10u32, 1u64), (2, 20, 1), (3, 30, 1), (4, 40, 1)];
        let mut backend = FakeBackend {
            replaced: vec![20, 30],
            open_windows: vec![10, 20, 40],
            sync_result: Err("display 30 failed to open".into()),
        };
        let mut calls: Vec<(u16, bool)> = Vec::new();
        let result = sync_satellite_windows_with(
            &mut backend,
            &displays,
            None,
            &track_displays,
            |track_id, sink| calls.push((track_id, sink.is_some())),
            |_track_id| {},
        );
        assert_eq!(result, Err("display 30 failed to open".into()));
        assert_eq!(
            calls,
            vec![
                (2, false),
                (3, false),
                (1, true),
                (2, true),
                (3, false),
                (4, true),
            ],
            "only replaced or removed sinks are cleared first; after an error existing windows are rebound and missing ones cleared"
        );

        backend.sync_result = Ok(());
        let mut success_calls: Vec<(u16, bool)> = Vec::new();
        let result = sync_satellite_windows_with(
            &mut backend,
            &displays,
            None,
            &track_displays,
            |track_id, sink| success_calls.push((track_id, sink.is_some())),
            |_track_id| {},
        );
        assert_eq!(result, Ok(()));
        assert_eq!(
            success_calls,
            vec![
                (2, false),
                (3, false),
                (1, true),
                (2, true),
                (3, false),
                (4, true),
            ]
        );
    }

    #[test]
    fn satellite_sync_requests_keyframe_only_for_matching_actual_bindings() {
        struct FakeBackend {
            replaced: Vec<u32>,
            drained: Vec<(u16, u32, u64)>,
            open: Vec<u32>,
        }
        impl SatelliteSyncBackend for FakeBackend {
            fn displays_to_replace_or_remove(
                &self,
                _displays: &[DisplayDescriptor],
                _mapping_report: Option<&DisplayMappingReport>,
                _track_displays: &[(u16, u32, u64)],
            ) -> Vec<u32> {
                self.replaced.clone()
            }
            fn sync_topology(
                &mut self,
                _displays: &[DisplayDescriptor],
                _mapping_report: Option<&DisplayMappingReport>,
                _track_displays: &[(u16, u32, u64)],
            ) -> Result<(), String> {
                Ok(())
            }
            fn make_frame_sink(&self, display_id: u32) -> Option<crate::decode::RgbaFrameSink> {
                self.open.contains(&display_id).then(|| {
                    Arc::new(|_view: crate::decode::RgbaFrameView<'_>| {})
                        as crate::decode::RgbaFrameSink
                })
            }

            fn drain_keyframe_requests(&mut self) -> Vec<(u16, u32, u64)> {
                std::mem::take(&mut self.drained)
            }
        }
        let display = |display_id: u32| DisplayDescriptor {
            display_id,
            name: format!("DISPLAY{display_id}"),
            gpu_adapter_name: "test".into(),
            is_primary: display_id == 10,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x: 0,
            desktop_y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        };
        let displays = vec![display(10), display(20)];
        let track_displays = [(1u16, 10u32, 1u64), (2, 20, 1), (3, 30, 1)];
        let mut backend = FakeBackend {
            replaced: vec![10, 30],
            // Track 1 matches actual binding (1, 10, 1); track 2 carries a different decoder
            // generation and track 3 belongs to removed display 30 with no live window.
            drained: vec![(1, 10, 1), (2, 20, 2), (3, 30, 1)],
            open: vec![10, 20],
        };
        let mut keyframes = Vec::new();
        let mut sinks = Vec::new();
        let result = sync_satellite_windows_with(
            &mut backend,
            &displays,
            None,
            &track_displays,
            |track_id, sink| sinks.push((track_id, sink.is_some())),
            |track_id| keyframes.push(track_id),
        );
        assert_eq!(result, Ok(()));
        assert_eq!(
            keyframes,
            vec![1],
            "only drained requests matching a live actual binding need a fresh keyframe"
        );
        assert_eq!(
            sinks,
            vec![(1, false), (3, false), (1, true), (2, true), (3, false)]
        );
    }

    #[test]
    fn satellite_sync_requests_keyframe_for_drained_rebound_and_new_displays() {
        struct FakeBackend {
            replaced: Vec<u32>,
            drained: Vec<(u16, u32, u64)>,
            open: Vec<u32>,
            sync_result: Result<(), String>,
        }
        impl SatelliteSyncBackend for FakeBackend {
            fn displays_to_replace_or_remove(
                &self,
                _displays: &[DisplayDescriptor],
                _mapping_report: Option<&DisplayMappingReport>,
                _track_displays: &[(u16, u32, u64)],
            ) -> Vec<u32> {
                self.replaced.clone()
            }
            fn sync_topology(
                &mut self,
                _displays: &[DisplayDescriptor],
                _mapping_report: Option<&DisplayMappingReport>,
                _track_displays: &[(u16, u32, u64)],
            ) -> Result<(), String> {
                self.sync_result.clone()
            }
            fn make_frame_sink(&self, display_id: u32) -> Option<crate::decode::RgbaFrameSink> {
                self.open.contains(&display_id).then(|| {
                    Arc::new(|_view: crate::decode::RgbaFrameView<'_>| {})
                        as crate::decode::RgbaFrameSink
                })
            }
            fn drain_keyframe_requests(&mut self) -> Vec<(u16, u32, u64)> {
                std::mem::take(&mut self.drained)
            }
        }
        let display = |display_id: u32| DisplayDescriptor {
            display_id,
            name: format!("DISPLAY{display_id}"),
            gpu_adapter_name: "test".into(),
            is_primary: display_id == 10,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x: 0,
            desktop_y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        };
        let displays = vec![display(10), display(20), display(30)];
        let track_displays = [(1u16, 10u32, 1u64), (2, 20, 1), (3, 30, 1)];

        // Newly created or rebound windows that could not replay a frame ask for a keyframe even
        // though they were not in the pre-sync replaced list.
        let mut backend = FakeBackend {
            replaced: Vec::new(),
            drained: vec![(3, 30, 1), (2, 20, 1), (2, 20, 1)],
            open: vec![10, 20, 30],
            sync_result: Ok(()),
        };
        let mut keyframes = Vec::new();
        let result = sync_satellite_windows_with(
            &mut backend,
            &displays,
            None,
            &track_displays,
            |_track_id, _sink| {},
            |track_id| keyframes.push(track_id),
        );
        assert_eq!(result, Ok(()));
        assert_eq!(
            keyframes,
            vec![2, 3],
            "drained display IDs request keyframes in track order, deduplicated"
        );
        assert!(
            backend.drained.is_empty(),
            "drained requests are consumed once"
        );

        // A failed sync that closed a newly created window leaves no surviving binding for that
        // display, so its drained request is not routed to a target track without a window.
        let mut backend = FakeBackend {
            replaced: Vec::new(),
            drained: vec![(2, 20, 1)],
            open: vec![10],
            sync_result: Err("display 30 failed".into()),
        };
        let mut keyframes = Vec::new();
        let result = sync_satellite_windows_with(
            &mut backend,
            &displays,
            None,
            &track_displays,
            |_track_id, _sink| {},
            |track_id| keyframes.push(track_id),
        );
        assert_eq!(result, Err("display 30 failed".into()));
        assert!(keyframes.is_empty());
        assert!(backend.drained.is_empty());

        // A failed sync can also leave a rebound window alive under its rollback binding. Its
        // drained request must still be preserved and sent to the surviving binding's track.
        let mut backend = FakeBackend {
            replaced: Vec::new(),
            drained: vec![(2, 20, 1)],
            open: vec![10, 20],
            sync_result: Err("display 30 failed".into()),
        };
        let mut keyframes = Vec::new();
        let result = sync_satellite_windows_with(
            &mut backend,
            &displays,
            None,
            &track_displays,
            |_track_id, _sink| {},
            |track_id| keyframes.push(track_id),
        );
        assert_eq!(result, Err("display 30 failed".into()));
        assert_eq!(
            keyframes,
            vec![2],
            "a surviving window keeps its keyframe request even when the sync failed"
        );
        assert!(backend.drained.is_empty());
    }

    #[test]
    fn satellite_sync_backoff_throttles_persistent_failures_and_deduplicates_notices() {
        let request =
            SatelliteSyncRequestKey::new(&[10, 20], &[(1, 10, 1), (2, 20, 1)], &BTreeSet::new());
        let mut backoff = SatelliteSyncBackoff::default();
        let start = Instant::now();
        let mut attempts = 0u32;
        let mut notices = 0u32;
        let mut last_attempt = start;
        // Simulate 300 frames at 16ms (~4.8s) of one persistently failing request. Without
        // backoff every frame would attempt a sync and refresh the notice.
        for frame in 0..300u32 {
            let now = start + Duration::from_millis(u64::from(frame) * 16);
            if backoff.allows_attempt(now, &request, false) {
                attempts += 1;
                last_attempt = now;
                backoff.record_failure(now, request.clone());
                if backoff.should_notify_error("display 20 spawn timed out") {
                    notices += 1;
                }
            }
        }
        assert_eq!(
            attempts, 4,
            "delays 500ms, 1s, 2s and 4s allow only 4 attempts in ~4.8s"
        );
        assert_eq!(
            notices, 1,
            "the same error must not refresh the notice on retry"
        );
        assert_eq!(
            backoff.retry_at,
            Some(last_attempt + Duration::from_secs(4))
        );
        assert!(!backoff.allows_attempt(
            last_attempt + Duration::from_millis(3999),
            &request,
            false
        ));

        // A changed request (subscription, decoder generation or preferred display change) and
        // an explicit topology state change both retry immediately.
        let changed_request =
            SatelliteSyncRequestKey::new(&[10, 20], &[(1, 10, 1), (2, 20, 2)], &BTreeSet::new());
        assert!(backoff.allows_attempt(
            last_attempt + Duration::from_millis(1),
            &changed_request,
            false
        ));
        assert!(backoff.allows_attempt(last_attempt + Duration::from_millis(1), &request, true));

        // The fifth retry after the backoff delay is allowed; repeating the same error still does
        // not notify, while a different error does.
        let after_delay = last_attempt + Duration::from_secs(4);
        assert!(backoff.allows_attempt(after_delay, &request, false));
        backoff.record_failure(after_delay, request.clone());
        assert_eq!(backoff.failures, SATELLITE_SYNC_MAX_AUTO_ATTEMPTS);
        assert!(!backoff.should_notify_error("display 20 spawn timed out"));
        assert!(backoff.should_notify_error("display 20 failed differently"));

        // After the automatic retry budget is exhausted, no amount of waiting retries the same
        // unchanged request, so a persistent 5-second spawn timeout cannot keep blocking the UI
        // thread. A changed request or an explicit state change still retries immediately.
        let much_later = after_delay + Duration::from_secs(3600);
        assert!(!backoff.allows_attempt(much_later, &request, false));
        assert!(backoff.allows_attempt(much_later, &changed_request, false));
        assert!(backoff.allows_attempt(much_later, &request, true));
        backoff.record_failure(much_later, changed_request.clone());
        assert_eq!(
            backoff.failures, 1,
            "a changed request starts a fresh automatic retry budget"
        );
        assert!(backoff.allows_attempt(
            much_later + Duration::from_millis(500),
            &changed_request,
            false
        ));

        // Success clears the failure state, so a later failure starts from the base delay and can
        // notify again.
        backoff.record_success();
        assert!(backoff.allows_attempt(start, &request, false));
        backoff.record_failure(after_delay, request.clone());
        assert_eq!(backoff.failures, 1);
        assert_eq!(
            backoff.retry_at,
            Some(after_delay + Duration::from_millis(500))
        );
        assert!(backoff.should_notify_error("display 20 spawn timed out"));
    }

    #[test]
    fn satellite_sync_clears_sink_of_track_missing_from_target_and_actual_bindings() {
        struct FakeBackend {
            open: Vec<u32>,
        }
        impl SatelliteSyncBackend for FakeBackend {
            fn displays_to_replace_or_remove(
                &self,
                _displays: &[DisplayDescriptor],
                _mapping_report: Option<&DisplayMappingReport>,
                _track_displays: &[(u16, u32, u64)],
            ) -> Vec<u32> {
                Vec::new()
            }
            fn sync_topology(
                &mut self,
                _displays: &[DisplayDescriptor],
                _mapping_report: Option<&DisplayMappingReport>,
                _track_displays: &[(u16, u32, u64)],
            ) -> Result<(), String> {
                Ok(())
            }
            fn make_frame_sink(&self, display_id: u32) -> Option<crate::decode::RgbaFrameSink> {
                self.open.contains(&display_id).then(|| {
                    Arc::new(|_view: crate::decode::RgbaFrameView<'_>| {})
                        as crate::decode::RgbaFrameSink
                })
            }
        }
        let display = |display_id: u32| DisplayDescriptor {
            display_id,
            name: format!("DISPLAY{display_id}"),
            gpu_adapter_name: "test".into(),
            is_primary: display_id == 10,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x: 0,
            desktop_y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        };
        let displays = vec![display(10)];
        let track_displays = [(1u16, 10u32, 1u64)];
        let mut backend = FakeBackend { open: vec![10] };
        let previous_sink_tracks = BTreeSet::from([1u16, 9]);
        let mut sink_calls = Vec::new();
        let report = sync_satellite_windows_with_report(
            &mut backend,
            &displays,
            None,
            &track_displays,
            None,
            &previous_sink_tracks,
            |track_id, sink| sink_calls.push((track_id, sink.is_some())),
            |_track_id| {},
        );
        assert_eq!(report.result, Ok(()));
        assert_eq!(
            sink_calls,
            vec![(1, true), (9, false)],
            "a track that disappeared from the subscription must have its stale sink cleared"
        );
    }

    #[test]
    fn subscribed_track_displays_use_active_configuration_and_live_bindings_track_decoder_generation()
     {
        let tracks =
            subscribed_track_displays_from([1u16, 2, 3, 4, 5], |track_id| match track_id {
                1 => Some(10),
                2 => Some(20),
                3 => Some(30),
                5 => Some(50),
                6 => Some(60),
                _ => None,
            });
        assert_eq!(
            tracks,
            vec![(1, 10), (2, 20), (3, 30), (5, 50)],
            "config-level subscription keeps active configured tracks even without a live decoder"
        );
        let bindings = live_track_bindings_from(&tracks, |track_id| match track_id {
            1 => Some(1),
            2 => None,
            3 => Some(3),
            5 => None,
            _ => None,
        });
        assert_eq!(
            bindings,
            vec![(1, 10, 1), (2, 20, 0), (3, 30, 3), (5, 50, 0)],
            "decoder generations bind sinks while missing decoders record generation zero"
        );
    }

    #[test]
    fn satellite_sync_only_opens_subscribed_tracks_and_closes_unsubscribed_windows() {
        struct RecordingBackend {
            open_windows: Vec<u32>,
            synced_displays: Vec<u32>,
            synced_tracks: Vec<(u16, u32, u64)>,
        }

        impl SatelliteSyncBackend for RecordingBackend {
            fn displays_to_replace_or_remove(
                &self,
                displays: &[DisplayDescriptor],
                _mapping_report: Option<&DisplayMappingReport>,
                _track_displays: &[(u16, u32, u64)],
            ) -> Vec<u32> {
                self.open_windows
                    .iter()
                    .copied()
                    .filter(|open| !displays.iter().any(|d| d.display_id == *open))
                    .collect()
            }

            fn sync_topology(
                &mut self,
                displays: &[DisplayDescriptor],
                _mapping_report: Option<&DisplayMappingReport>,
                track_displays: &[(u16, u32, u64)],
            ) -> Result<(), String> {
                self.synced_displays = displays.iter().map(|d| d.display_id).collect();
                self.synced_tracks = track_displays.to_vec();
                self.open_windows = self.synced_displays.clone();
                Ok(())
            }

            fn make_frame_sink(&self, display_id: u32) -> Option<crate::decode::RgbaFrameSink> {
                self.open_windows.contains(&display_id).then(|| {
                    Arc::new(|_view: crate::decode::RgbaFrameView<'_>| {})
                        as crate::decode::RgbaFrameSink
                })
            }
        }

        let display = |display_id: u32| DisplayDescriptor {
            display_id,
            name: format!("DISPLAY{display_id}"),
            gpu_adapter_name: "test".into(),
            is_primary: display_id == 10,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x: 0,
            desktop_y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        };
        let displays = vec![display(10), display(20), display(30), display(40)];
        let mut backend = RecordingBackend {
            open_windows: vec![10, 30],
            synced_displays: Vec::new(),
            synced_tracks: Vec::new(),
        };
        let track_displays = [(1u16, 10u32, 1u64), (2, 20, 1)];
        let mut called = Vec::new();
        let result = sync_satellite_windows_with(
            &mut backend,
            &displays,
            None,
            &track_displays,
            |track_id, sink| called.push((track_id, sink.is_some())),
            |_track_id| {},
        );
        assert_eq!(result, Ok(()));
        assert_eq!(
            backend.synced_displays,
            vec![10, 20],
            "displays without a subscribed decoder-backed track never get a satellite window"
        );
        assert_eq!(backend.synced_tracks, track_displays);
        assert_eq!(called, vec![(1, true), (2, true)]);
        assert_eq!(
            backend.open_windows,
            vec![10, 20],
            "unsubscribed display 30 is closed by the same sync entry"
        );

        let mut closed_calls = Vec::new();
        let result = sync_satellite_windows_with(
            &mut backend,
            &displays,
            None,
            &[],
            |track_id, sink| closed_calls.push((track_id, sink.is_some())),
            |_track_id| {},
        );
        assert_eq!(result, Ok(()));
        assert!(backend.synced_displays.is_empty());
        assert!(backend.open_windows.is_empty());
        assert!(closed_calls.is_empty());
    }

    #[test]
    fn satellite_track_set_and_binding_changes_detect_unsubscribe_and_decoder_replacement() {
        assert!(!satellite_track_displays_changed(&[], &[]));
        assert!(!satellite_track_displays_changed(
            &[(1, 10), (2, 20)],
            &[(2, 20), (1, 10)]
        ));
        assert!(satellite_track_displays_changed(
            &[(1, 10), (2, 20)],
            &[(1, 10)]
        ));
        assert!(satellite_track_displays_changed(
            &[(1, 10)],
            &[(1, 10), (2, 20)]
        ));
        assert!(satellite_track_displays_changed(&[(1, 10)], &[(2, 10)]));
        assert!(!satellite_track_bindings_changed(
            &[(1, 10, 1)],
            &[(1, 10, 1)]
        ));
        assert!(satellite_track_bindings_changed(
            &[(1, 10, 1)],
            &[(1, 10, 2)]
        ));
        assert!(satellite_track_bindings_changed(
            &[(1, 10, 1)],
            &[(1, 10, 0)]
        ));
    }

    #[test]
    fn satellite_input_gate_uses_window_generation_present_count_and_pts_watermark() {
        let telemetry =
            |display_id: u32, generation: u64, frames_presented: u64, last_capture_pts_us: u64| {
                SwapChainTelemetry {
                    display_id,
                    generation,
                    frames_presented,
                    last_capture_pts_us,
                    ..Default::default()
                }
            };
        let watermark = |track_id: u16, track_generation: u64, first_frame_pts_us: u64| {
            Some(SatelliteInputWatermark {
                track_id,
                track_generation,
                first_frame_pts_us,
            })
        };
        let subscribed = [(1u16, 10u32, 1u64), (2, 20, 1)];
        let arrived = [10u32, 20];
        let binding_for_surface = |surface_id: u64| {
            subscribed
                .iter()
                .find(|(_, target_id, _)| u64::from(*target_id) == surface_id)
                .map(|&(track_id, _, track_generation)| (track_id, track_generation))
        };
        let ready = |watermark: Option<SatelliteInputWatermark>,
                     telemetry: Option<SwapChainTelemetry>,
                     surface_id: u64,
                     window_generation: Option<u64>,
                     event_generation: u64| {
            satellite_input_ready_from(
                &subscribed,
                &arrived,
                watermark,
                telemetry,
                surface_id,
                window_generation,
                binding_for_surface(surface_id),
                event_generation,
            )
        };
        assert!(ready(
            watermark(1, 1, 500),
            Some(telemetry(10, 3, 3, 500)),
            10,
            Some(3),
            3
        ));
        // Publisher ahead of presenter: the presenter only has to reach the first-frame
        // watermark of the current track generation; it does not need to equal the latest
        // published PTS.
        assert!(
            ready(
                watermark(1, 1, 500),
                Some(telemetry(10, 3, 3, 620)),
                10,
                Some(3),
                3
            ),
            "a presenter trailing the latest published frame must stay input-ready"
        );
        // FFmpeg fallback publishes frames with capture PTS 0, so PTS comparison is skipped.
        assert!(
            ready(
                watermark(1, 1, 0),
                Some(telemetry(10, 3, 2, 0)),
                10,
                Some(3),
                3
            ),
            "zero/unknown PTS must unlock once the track generation arrived and a frame presented"
        );
        assert!(
            ready(
                watermark(1, 1, 500),
                Some(telemetry(10, 3, 2, 0)),
                10,
                Some(3),
                3
            ),
            "unknown presented PTS falls back to arrived generation and successful present"
        );
        assert!(
            !ready(
                watermark(1, 1, 500),
                Some(telemetry(10, 3, 3, 450)),
                10,
                Some(3),
                3
            ),
            "a presented PTS before the current track generation watermark must not unlock input"
        );
        assert!(
            !ready(
                watermark(1, 1, 500),
                Some(telemetry(10, 3, 0, 500)),
                10,
                Some(3),
                3
            ),
            "a window without a successfully presented frame stays blocked"
        );
        assert!(!ready(watermark(1, 1, 500), None, 10, Some(3), 3));
        assert!(!ready(None, Some(telemetry(10, 3, 3, 500)), 10, Some(3), 3));
        assert!(
            !ready(
                watermark(1, 2, 500),
                Some(telemetry(10, 3, 3, 500)),
                10,
                Some(3),
                3
            ),
            "the watermark must belong to the current track generation"
        );
        assert!(
            !ready(
                watermark(1, 1, 500),
                Some(telemetry(10, 3, 3, 500)),
                10,
                Some(3),
                4
            ),
            "an input event from an older window generation is rejected"
        );
        assert!(
            !ready(
                watermark(1, 1, 500),
                Some(telemetry(10, 4, 3, 500)),
                10,
                Some(3),
                3
            ),
            "telemetry from another window generation must not unlock input"
        );
        assert!(!ready(
            watermark(1, 1, 500),
            Some(telemetry(10, 3, 3, 500)),
            10,
            None,
            3
        ));
        assert!(
            !ready(
                watermark(3, 1, 500),
                Some(telemetry(30, 3, 3, 500)),
                30,
                Some(3),
                3
            ),
            "an unsubscribed display is never input-ready"
        );
        assert!(
            !satellite_input_ready_from(
                &subscribed,
                &[20],
                watermark(1, 1, 500),
                Some(telemetry(10, 3, 3, 500)),
                10,
                Some(3),
                Some((1, 1)),
                3
            ),
            "the current target and decoder generation must have arrived"
        );
        assert!(
            !satellite_input_ready_from(
                &subscribed,
                &arrived,
                watermark(1, 1, 0),
                Some(telemetry(10, 3, 2, 0)),
                10,
                Some(3),
                Some((1, 2)),
                3
            ),
            "a window bound to another decoder generation must not unlock input"
        );
        // PTS 0 (FFmpeg fallback) with old telemetry already presented for track 1 must not open
        // input for a subscription that now maps display 10 to track 2 until the window rebinds.
        let subscribed_track_two = [(2u16, 10u32, 1u64)];
        assert!(
            !satellite_input_ready_from(
                &subscribed_track_two,
                &arrived,
                watermark(2, 1, 0),
                Some(telemetry(10, 3, 2, 0)),
                10,
                Some(3),
                Some((1, 1)),
                3
            ),
            "a window still bound to track 1 must not gate input open for track 2"
        );
        assert!(satellite_input_ready_from(
            &subscribed_track_two,
            &arrived,
            watermark(2, 1, 0),
            Some(telemetry(10, 3, 2, 0)),
            10,
            Some(3),
            Some((2, 1)),
            3
        ));
        assert!(!ready(
            watermark(1, 1, 500),
            Some(telemetry(20, 3, 3, 500)),
            10,
            Some(3),
            3
        ));
        assert!(!ready(
            watermark(1, 1, 500),
            Some(telemetry(10, 3, 3, 500)),
            u64::from(u32::MAX) + 1,
            Some(3),
            3
        ));
    }

    #[test]
    fn manual_window_close_clears_bound_display_sink_and_skips_resync_until_reopen_or_resubscribe()
    {
        use crate::viewer::EncodedChunk;
        use crate::viewer::track_metrics::test_sink;
        use bytes::Bytes;
        use prismadesk_proto::{ChromaFormat, VideoCodec};

        let sink = test_sink();
        for track_id in [7u16, 8] {
            sink.push_chunk(
                EncodedChunk {
                    track_id,
                    frame_id: 1,
                    bitstream: Bytes::from_static(&[0]),
                    aux_chroma_bitstream: None,
                    width: 640,
                    height: 480,
                    is_keyframe: true,
                    is_intra_refresh: false,
                    codec: VideoCodec::Hevc,
                    chroma: ChromaFormat::Yuv420,
                },
                100,
            );
        }
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attach = |track_id: u16| {
            let slot = sink.slot_for(track_id).expect("track slot");
            let calls = Arc::clone(&calls);
            slot.set_rgba_sink(Some(Arc::new(
                move |_view: crate::decode::RgbaFrameView<'_>| {
                    calls.fetch_add(1, Ordering::Relaxed);
                },
            )));
            slot
        };
        let slot_10 = attach(7);
        let slot_20 = attach(8);
        let publish = |slot: &crate::decode::FrameSlot| {
            slot.publish_color32_with_meta(
                7,
                1,
                500,
                1,
                1,
                vec![egui::Color32::from_rgba_premultiplied(1, 2, 3, 4)],
            );
        };
        publish(&slot_10);
        publish(&slot_20);
        assert_eq!(calls.load(Ordering::Relaxed), 2);

        // The user closes display 10's satellite window while track 7 is its current binding.
        clear_satellite_display_sinks_for(&sink, &[(7u16, 10u32), (8, 20)], 10);
        let before = calls.load(Ordering::Relaxed);
        publish(&slot_10);
        publish(&slot_20);
        assert_eq!(
            calls.load(Ordering::Relaxed) - before,
            1,
            "only display 10's bound track sink is cleared; display 20 keeps its sink"
        );

        // Manual-close suppression persists for an unchanged subscription, clears when the
        // display is unsubscribed, and clears when its bound track changes (resubscription).
        let mut closed = BTreeSet::from([10u32, 20]);
        let previous = [(7u16, 10u32), (8, 20)];
        prune_manually_closed_displays(&mut closed, &previous, &previous);
        assert_eq!(closed, BTreeSet::from([10, 20]));
        prune_manually_closed_displays(&mut closed, &previous, &[(7u16, 10u32)]);
        assert_eq!(
            closed,
            BTreeSet::from([10]),
            "an unsubscribed display's suppression clears so resubscribing reopens it"
        );
        prune_manually_closed_displays(&mut closed, &[(7u16, 10u32)], &[(9u16, 10u32)]);
        assert!(
            closed.is_empty(),
            "a new track binding for the display counts as resubscription"
        );

        let display = |display_id: u32| DisplayDescriptor {
            display_id,
            name: format!("DISPLAY{display_id}"),
            gpu_adapter_name: "test".into(),
            is_primary: false,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x: 0,
            desktop_y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        };
        let displays = vec![display(10), display(20), display(30)];
        let track_displays = [(7u16, 10u32), (8, 20)];
        let closed = BTreeSet::from([10u32]);
        assert_eq!(
            satellite_sync_displays(&displays, &track_displays, &closed)
                .iter()
                .map(|d| d.display_id)
                .collect::<Vec<_>>(),
            vec![20],
            "resync skips manually closed display 10 while keeping display 20"
        );
        assert_eq!(
            satellite_sync_displays(&displays, &track_displays, &BTreeSet::new())
                .iter()
                .map(|d| d.display_id)
                .collect::<Vec<_>>(),
            vec![10, 20],
            "reopening restores every subscribed display"
        );
    }

    #[test]
    fn decoder_reset_keeps_config_subscription_and_recovery_triggers_rebind_with_keyframe() {
        let config = [(7u16, 10u32)];
        // Decoder reset: the config subscription is unchanged while the live binding drops to
        // generation 0, so resync clears the sink and requests a keyframe without dropping the
        // window or clearing satellites_open.
        let reset_bindings = live_track_bindings_from(&config, |_| None);
        assert_eq!(reset_bindings, vec![(7, 10, 0)]);
        assert!(
            satellite_subscription_changed(&config, &[(7, 10, 1)], &config, &reset_bindings),
            "a decoder reset must resync to request a keyframe while retaining the window"
        );
        assert!(!satellite_subscription_changed(
            &config,
            &[(7, 10, 0)],
            &config,
            &reset_bindings,
        ));
        // Decoder recovery produces a new live generation, which triggers another resync/rebind.
        let recovered_bindings = live_track_bindings_from(&config, |_| Some(2));
        assert_eq!(recovered_bindings, vec![(7, 10, 2)]);
        assert!(
            satellite_subscription_changed(&config, &reset_bindings, &config, &recovered_bindings),
            "decoder recovery must automatically rebind the window and request a keyframe"
        );
        assert_eq!(
            track_binding_for_display(&reset_bindings, 10),
            (7, 0),
            "the retained display stays bound to track 7 even while its decoder is absent"
        );
        assert_eq!(track_binding_for_display(&recovered_bindings, 10), (7, 2));

        let display = |display_id: u32| DisplayDescriptor {
            display_id,
            name: format!("DISPLAY{display_id}"),
            gpu_adapter_name: "test".into(),
            is_primary: false,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x: 0,
            desktop_y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        };
        let displays = vec![display(10)];
        let synced = satellite_sync_displays(&displays, &config, &BTreeSet::new());
        assert_eq!(synced.len(), 1);
        assert_eq!(synced[0].display_id, 10);

        struct FakeBackend {
            replaced: Vec<u32>,
            drained: Vec<(u16, u32, u64)>,
            synced_tracks: Vec<(u16, u32, u64)>,
        }
        impl SatelliteSyncBackend for FakeBackend {
            fn displays_to_replace_or_remove(
                &self,
                _displays: &[DisplayDescriptor],
                _mapping_report: Option<&DisplayMappingReport>,
                _track_displays: &[(u16, u32, u64)],
            ) -> Vec<u32> {
                self.replaced.clone()
            }
            fn sync_topology(
                &mut self,
                _displays: &[DisplayDescriptor],
                _mapping_report: Option<&DisplayMappingReport>,
                track_displays: &[(u16, u32, u64)],
            ) -> Result<(), String> {
                self.synced_tracks = track_displays.to_vec();
                Ok(())
            }
            fn make_frame_sink(&self, display_id: u32) -> Option<crate::decode::RgbaFrameSink> {
                (display_id == 10).then(|| {
                    Arc::new(|_view: crate::decode::RgbaFrameView<'_>| {})
                        as crate::decode::RgbaFrameSink
                })
            }
            fn drain_keyframe_requests(&mut self) -> Vec<(u16, u32, u64)> {
                std::mem::take(&mut self.drained)
            }
        }
        let mut backend = FakeBackend {
            replaced: vec![10],
            // The retained window rebound to the reset decoder generation (7, 10, 0) could not
            // replay a matching frame, so the manager requests a keyframe for that binding.
            drained: vec![(7, 10, 0)],
            synced_tracks: Vec::new(),
        };
        let mut sinks = Vec::new();
        let mut keyframes = Vec::new();
        let result = sync_satellite_windows_with(
            &mut backend,
            &displays,
            None,
            &reset_bindings,
            |track_id, sink| sinks.push((track_id, sink.is_some())),
            |track_id| keyframes.push(track_id),
        );
        assert_eq!(result, Ok(()));
        assert_eq!(backend.synced_tracks, vec![(7, 10, 0)]);
        assert_eq!(
            keyframes,
            vec![7],
            "a decoder reset rebinds the retained display and requests a fresh keyframe"
        );
        assert_eq!(
            sinks,
            vec![(7, false), (7, true)],
            "the replaced display's sink is cleared before the retained window is rebound"
        );
    }

    #[test]
    fn local_monitor_move_resize_or_work_area_change_keeps_wall_subscription_without_first_frame_wait()
     {
        use prismadesk_proto::DisplayTopology;

        let display = |display_id: u32, desktop_x: i32| DisplayDescriptor {
            display_id,
            name: format!("DISPLAY{display_id}"),
            gpu_adapter_name: "test".into(),
            is_primary: display_id == 10,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x,
            desktop_y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        };
        let topology = DisplayTopology {
            displays: vec![display(10, 0), display(20, 1920)],
            privacy_blank_screen: false,
        };
        // A local monitor move, resize or work-area change only sets local_changed and expires
        // the mapping report; the fallback preferred set would otherwise expand to all displays.
        let local_only = DisplayStateDelta {
            remote_changed: false,
            local_changed: true,
            mapping_receipt_changed: false,
        };
        assert!(preserve_last_wall_subscription(
            MonitorLayoutMode::AllScreensWall,
            local_only,
            false,
        ));
        let previous_usable = vec![10u32];
        let fallback_preferred = vec![10u32, 20];
        let effective = if preserve_last_wall_subscription(
            MonitorLayoutMode::AllScreensWall,
            local_only,
            false,
        ) {
            previous_usable.clone()
        } else {
            fallback_preferred.clone()
        };
        let ordered_usable = display_switch::ordered_preferred_ids(&topology, &effective);
        assert_eq!(
            ordered_usable,
            vec![10],
            "local monitor geometry changes retain the last valid remote display set"
        );
        let mut cached = previous_usable.clone();
        let display_ids_changed = update_topology_display_ids(&mut cached, &ordered_usable);
        assert!(
            !display_ids_changed,
            "a local monitor change must not look like a usable display set hotplug"
        );
        let subscription = display_switch::DisplaySubscription::from_active_ids([10]);
        assert_eq!(
            display_switch::switch_subscription(
                DisplaySelection::Wall,
                false,
                &ordered_usable,
                &subscription,
            ),
            None,
            "local monitor geometry changes must not resubscribe the remote host"
        );
        assert!(
            !wall_resubscribe_required(
                MonitorLayoutMode::AllScreensWall,
                local_only,
                display_ids_changed,
                &ordered_usable,
            ),
            "local monitor geometry changes must not enter the switch/first-frame wait path"
        );

        // Counterfactual fallback: using every remote display would resubscribe and start a
        // first-frame wait because only display 10 has arrived.
        let fallback_ordered =
            display_switch::ordered_preferred_ids(&topology, &fallback_preferred);
        assert_eq!(fallback_ordered, vec![10, 20]);
        assert_eq!(
            display_switch::switch_subscription(
                DisplaySelection::Wall,
                false,
                &fallback_ordered,
                &subscription,
            ),
            Some(vec![10, 20])
        );
        let mut switching = display_switch::DisplaySwitchState::new(DisplaySelection::Wall);
        assert_eq!(
            switching.start(
                DisplaySelection::Wall,
                fallback_ordered.clone(),
                &[10],
                true,
                Instant::now(),
            ),
            display_switch::SwitchStart::Waiting,
            "falling back to all remote displays would pause input in a first-frame wait"
        );
        assert!(switching.is_switching());

        // A remote topology change or a fresh mapping receipt (explicit remap / host reply) may
        // still change the wall subscription.
        let remote_changed = DisplayStateDelta {
            remote_changed: true,
            ..Default::default()
        };
        assert!(!preserve_last_wall_subscription(
            MonitorLayoutMode::AllScreensWall,
            remote_changed,
            false,
        ));
        let remapped = DisplayStateDelta {
            mapping_receipt_changed: true,
            ..Default::default()
        };
        assert!(!preserve_last_wall_subscription(
            MonitorLayoutMode::AllScreensWall,
            remapped,
            true,
        ));
        assert!(wall_resubscribe_required(
            MonitorLayoutMode::AllScreensWall,
            remapped,
            true,
            &fallback_ordered,
        ));
    }

    #[test]
    fn same_count_display_id_change_refreshes_the_wall_subscription() {
        let mut cached = vec![10, 20];
        assert!(!update_topology_display_ids(&mut cached, &[10, 20]));
        assert!(update_topology_display_ids(&mut cached, &[10, 30]));
        assert_eq!(cached, vec![10, 30]);
        assert_eq!(
            display_switch::switch_subscription(
                DisplaySelection::Wall,
                false,
                &cached,
                &display_switch::DisplaySubscription::from_active_ids([10, 20]),
            ),
            Some(vec![10, 30]),
            "replacing B with C at the same display count must produce a new subscription"
        );
    }

    #[test]
    fn satellites_resync_when_open_and_mapping_receipt_or_usable_display_ids_change() {
        let delta = |remote_changed: bool, local_changed: bool, mapping_receipt_changed: bool| {
            DisplayStateDelta {
                remote_changed,
                local_changed,
                mapping_receipt_changed,
            }
        };
        assert!(!should_resync_satellites(
            false,
            false,
            delta(true, true, true)
        ));
        assert!(!should_resync_satellites(
            false,
            true,
            delta(false, false, false)
        ));
        assert!(!should_resync_satellites(
            true,
            false,
            delta(false, false, false)
        ));
        assert!(should_resync_satellites(
            true,
            false,
            delta(false, false, true)
        ));
        assert!(should_resync_satellites(
            true,
            true,
            delta(false, false, false)
        ));
        assert!(should_resync_satellites(
            true,
            true,
            delta(false, false, true)
        ));
        assert!(
            should_resync_satellites(true, false, delta(true, false, false)),
            "a remote topology change must resync even when preferred ids are unchanged"
        );
        assert!(
            should_resync_satellites(true, false, delta(false, true, false)),
            "a local monitor identity or geometry change must resync even when remote ids match"
        );
    }

    #[test]
    fn receipt_after_satellites_open_rebinds_monitor_slots_and_hotplug_updates_display_set() {
        use prismadesk_proto::{
            ClientMonitorSpec, DisplayDescriptor, DisplayMappingEntry, DisplayMappingReport,
            DisplayMappingStatus, DisplayTopology,
        };

        let descriptor =
            |display_id: u32, desktop_x: i32, width: u32, height: u32, is_primary: bool| {
                DisplayDescriptor {
                    display_id,
                    name: format!("DISPLAY{display_id}"),
                    gpu_adapter_name: "test".into(),
                    is_primary,
                    is_virtual_idd: false,
                    is_seamless_sandbox: false,
                    desktop_x,
                    desktop_y: 0,
                    width,
                    height,
                    refresh_hz: 60,
                    dpi_scale_percent: 100,
                    hdr_enabled: false,
                }
            };
        let requested =
            |display_index: u32, desktop_x: i32, width: u32, height: u32, is_primary: bool| {
                ClientMonitorSpec {
                    display_index,
                    desktop_x,
                    desktop_y: 0,
                    width,
                    height,
                    refresh_hz: 60,
                    dpi_scale_percent: 100,
                    is_primary,
                }
            };

        let remote_primary = descriptor(10, 0, 2560, 1440, true);
        let remote_left = descriptor(20, -1920, 1920, 1080, false);
        let local_monitors = vec![(-1920, 0, 1920, 1080), (0, 0, 2560, 1440)];

        // Before any mapping receipt exists, open satellites bind in spatial slice order.
        let before = display_switch::ordered_preferred_displays(
            &DisplayTopology {
                displays: vec![remote_primary.clone(), remote_left.clone()],
                privacy_blank_screen: false,
            },
            &[10, 20],
        );
        assert_eq!(
            display_switch::satellite_monitor_slots(&before, &local_monitors, None),
            vec![0, 1]
        );
        assert!(should_resync_satellites(
            true,
            false,
            DisplayStateDelta {
                mapping_receipt_changed: true,
                ..Default::default()
            }
        ));

        // The receipt arrives after the windows are already open: remote display 20 is mapped
        // to the right-hand primary monitor and display 10 to the left-hand monitor, so both
        // open windows must rebind away from the initial spatial slot order.
        let report = DisplayMappingReport {
            request_id: 7,
            entries: vec![
                DisplayMappingEntry {
                    display_index: 0,
                    requested: requested(0, 0, 2560, 1440, true),
                    applied: Some(remote_left.clone()),
                    status: DisplayMappingStatus::Exact,
                    detail: String::new(),
                },
                DisplayMappingEntry {
                    display_index: 1,
                    requested: requested(1, -1920, 1920, 1080, false),
                    applied: Some(remote_primary.clone()),
                    status: DisplayMappingStatus::Exact,
                    detail: String::new(),
                },
            ],
        };
        let after_receipt = display_switch::ordered_preferred_displays(
            &DisplayTopology {
                displays: vec![remote_primary.clone(), remote_left.clone()],
                privacy_blank_screen: false,
            },
            &[10, 20],
        );
        assert_eq!(
            display_switch::satellite_monitor_slots(&after_receipt, &local_monitors, Some(&report)),
            vec![1, 0]
        );

        // A host hotplug that removes display 20 and adds display 30 changes the ordered usable
        // id set, which triggers the same resync path and drops/creates the matching window.
        let hotplug_topology = DisplayTopology {
            displays: vec![
                remote_primary.clone(),
                descriptor(30, 2560, 1920, 1080, false),
            ],
            privacy_blank_screen: false,
        };
        let before_ids = display_switch::ordered_preferred_ids(
            &DisplayTopology {
                displays: vec![remote_primary.clone(), remote_left.clone()],
                privacy_blank_screen: false,
            },
            &[10, 20],
        );
        let after_ids = display_switch::ordered_preferred_ids(&hotplug_topology, &[10, 20, 30]);
        let mut cached = before_ids.clone();
        let changed = update_topology_display_ids(&mut cached, &after_ids);
        assert_eq!(before_ids, vec![20, 10]);
        assert_eq!(after_ids, vec![10, 30]);
        assert!(changed);
        assert!(should_resync_satellites(
            true,
            changed,
            DisplayStateDelta::default()
        ));
        assert!(should_resync_satellites(
            true,
            false,
            DisplayStateDelta {
                local_changed: true,
                ..Default::default()
            }
        ));
        let hotplug_displays =
            display_switch::ordered_preferred_displays(&hotplug_topology, &[10, 20, 30]);
        assert_eq!(
            hotplug_displays
                .iter()
                .map(|display| display.display_id)
                .collect::<Vec<_>>(),
            vec![10, 30],
            "disappeared display 20 is dropped while new display 30 creates a window"
        );
    }

    #[test]
    fn audio_sync_reference_follows_the_primary_surface_track() {
        let tracks = [(1u16, 10u64), (2, 20), (3, 30)];
        assert_eq!(track_for_surface(tracks.into_iter(), 30), Some(3));
        assert_eq!(track_for_surface(tracks.into_iter(), 10), Some(1));
        assert_eq!(track_for_surface(tracks.into_iter(), 40), None);
        assert_eq!(track_for_surface(std::iter::empty(), 10), None);
    }

    #[test]
    fn immersive_layout_only_activates_in_fullscreen_remote_page_with_sessions() {
        assert!(immersive_layout_active(true, Page::Remote, 1));
        assert!(!immersive_layout_active(false, Page::Remote, 1));
        assert!(!immersive_layout_active(true, Page::Devices, 1));
        assert!(!immersive_layout_active(true, Page::Settings, 1));
        assert!(!immersive_layout_active(true, Page::Remote, 0));
    }

    #[test]
    fn pin_bar_hot_zone_covers_expanded_top_center_band() {
        let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1920.0, 1080.0));
        assert!(point_in_pin_hot_zone(screen, egui::pos2(960.0, 0.0)));
        assert!(point_in_pin_hot_zone(screen, egui::pos2(960.0, 16.0)));
        assert!(point_in_pin_hot_zone(screen, egui::pos2(960.0, 32.0)));
        assert!(point_in_pin_hot_zone(screen, egui::pos2(576.0, 12.0)));
        assert!(point_in_pin_hot_zone(screen, egui::pos2(1344.0, 12.0)));
        assert!(!point_in_pin_hot_zone(screen, egui::pos2(960.0, 33.0)));
        assert!(!point_in_pin_hot_zone(screen, egui::pos2(575.0, 12.0)));
        assert!(!point_in_pin_hot_zone(screen, egui::pos2(1345.0, 12.0)));
        assert!(!point_in_pin_hot_zone(screen, egui::pos2(960.0, -1.0)));
    }

    #[test]
    fn pin_bar_top_offset_avoids_macos_menu_bar_in_fullscreen_and_bridges_hot_zone() {
        let mac_fs = pin_bar_top_offset(true, true);
        assert_eq!(mac_fs, 34.0);
        // The floating bar expands its pointer hit area by 6 pt upward, overlapping the hot zone.
        assert!(mac_fs - 6.0 <= PIN_BAR_HOT_ZONE_HEIGHT);
        assert_eq!(pin_bar_top_offset(true, false), 8.0);
        assert_eq!(pin_bar_top_offset(false, true), 8.0);
        assert_eq!(pin_bar_top_offset(false, false), 8.0);
    }

    #[test]
    fn pin_bar_gate_waits_180ms_before_showing_and_hides_after_linger() {
        let t0 = Instant::now();
        let mut gate = EdgeHoverGate::default();
        assert!(!gate.update(t0, true, false));
        assert!(!gate.update(t0 + Duration::from_millis(179), true, false));
        assert!(!gate.is_visible());
        assert!(gate.needs_fast_tick());
        assert!(gate.update(t0 + Duration::from_millis(180), true, false));
        assert!(gate.is_visible());

        // Pointer leaves the hot zone and is not over the capsule: still visible during linger.
        let t_left = t0 + Duration::from_millis(200);
        assert!(gate.update(t_left, false, false));
        assert!(gate.update(t_left + Duration::from_millis(599), false, false));
        assert!(gate.is_visible());
        assert!(!gate.update(t_left + Duration::from_millis(600), false, false));
        assert!(!gate.is_visible());
        assert!(!gate.needs_fast_tick());
    }

    #[test]
    fn pin_bar_gate_resets_hover_if_pointer_leaves_before_delay_and_keeps_pinned_visible() {
        let t0 = Instant::now();
        let mut gate = EdgeHoverGate::default();
        assert!(!gate.update(t0, true, false));
        assert!(!gate.update(t0 + Duration::from_millis(100), false, false));
        assert!(!gate.update(t0 + Duration::from_millis(150), true, false));
        assert!(!gate.update(t0 + Duration::from_millis(329), true, false));
        assert!(gate.update(t0 + Duration::from_millis(330), true, false));

        // Moving onto the capsule keeps it open even after the hot zone is left.
        let t_on_bar = t0 + Duration::from_millis(400);
        assert!(gate.update(t_on_bar, false, true));

        // Pinning holds it visible indefinitely even with no pointer activity.
        gate.toggle_pin(t_on_bar);
        assert!(gate.is_pinned());
        let t_far = t_on_bar + Duration::from_secs(3600);
        assert!(gate.update(t_far, false, false));
        assert!(gate.is_visible());
        assert!(!gate.needs_fast_tick());

        // Unpinning starts the linger grace, then hides once it elapses without activity.
        gate.toggle_pin(t_far);
        assert!(!gate.is_pinned());
        assert!(gate.update(t_far + Duration::from_millis(599), false, false));
        assert!(!gate.update(t_far + Duration::from_millis(600), false, false));
        assert!(!gate.is_visible());
    }

    #[test]
    fn route_tier_badges_cover_all_five_e2ee_transport_tiers() {
        assert_eq!(
            format_route_tier_badge(Some(TransportTier::LanDirect)),
            "LanDirect E2EE"
        );
        assert_eq!(
            format_route_tier_badge(Some(TransportTier::Ipv6Direct)),
            "Ipv6Direct E2EE"
        );
        assert_eq!(
            format_route_tier_badge(Some(TransportTier::Ipv4HolePunch)),
            "Ipv4HolePunch E2EE"
        );
        assert_eq!(
            format_route_tier_badge(Some(TransportTier::RelayUdp)),
            "RelayUdp E2EE"
        );
        assert_eq!(
            format_route_tier_badge(Some(TransportTier::RelayTls443)),
            "RelayTls443 E2EE"
        );
    }

    #[test]
    fn per_track_metrics_separate_paint_submits_from_satellite_presents_and_awaiting_receipts() {
        use crate::viewer::track_metrics::{PresentationPath, TrackMetrics};

        let base = Instant::now();
        let mut paint = TrackMetrics::default();
        paint.note_received(base);
        paint.observe_decoded(1, base);
        paint.note_uploaded(base);
        assert!(paint.note_submitted(base));
        let paint_snapshot = paint.snapshot(base);
        let paint_line = format_track_metrics_line(0, &paint_snapshot);
        assert!(paint_line.contains("主窗提交 1 fps"));
        assert!(paint_line.contains("卫星呈现 —"));
        assert!(!paint_line.contains("等待回执"));

        let mut satellite = TrackMetrics::default();
        satellite.note_received(base);
        satellite.observe_decoded(1, base);
        satellite.note_uploaded(base);
        satellite.observe_presented(1, 0, base);
        let awaiting = satellite.snapshot(base);
        assert_eq!(
            awaiting.presentation_path,
            PresentationPath::SatellitePresent
        );
        let awaiting_line = format_track_metrics_line(0, &awaiting);
        assert!(awaiting_line.contains("主窗提交 0 fps"));
        assert!(awaiting_line.contains("等待回执"));
        assert!(!awaiting_line.contains("卫星呈现 0 fps"));
        assert_eq!(awaiting.output_age_ms(), None);

        let first_present_at = base + Duration::from_millis(16);
        satellite.observe_presented(1, 1, first_present_at);
        let confirmed = satellite.snapshot(first_present_at);
        let confirmed_line = format_track_metrics_line(0, &confirmed);
        assert!(confirmed_line.contains("主窗提交 0 fps"));
        assert!(confirmed_line.contains("卫星呈现 1 fps"));
        assert!(!confirmed_line.contains("等待回执"));
        assert_eq!(confirmed.output_age_ms(), Some(0));

        // A rebuilt satellite window must be labelled as awaiting its own receipt again.
        let replaced_at = first_present_at + Duration::from_millis(16);
        satellite.observe_presented(2, 0, replaced_at);
        let rebuilt = satellite.snapshot(replaced_at);
        assert_eq!(rebuilt.presented_generation, 2);
        assert_eq!(rebuilt.presented.total, 0);
        assert_eq!(rebuilt.presented_history_total, 1);
        assert!(rebuilt.awaiting_present_receipt());
        let rebuilt_line = format_track_metrics_line(0, &rebuilt);
        assert!(rebuilt_line.contains("等待回执"));
        assert!(!rebuilt_line.contains("卫星呈现 1 fps"));
    }

    #[test]
    fn satellite_present_drives_first_frame_and_recovery_state_through_production_path() {
        use crate::viewer::EncodedChunk;
        use crate::viewer::connection_recovery::ConnectionPhase;
        use crate::viewer::track_metrics::test_sink;
        use bytes::Bytes;
        use prismadesk_proto::{ChromaFormat, VideoCodec};

        let sink = test_sink();
        sink.push_chunk(
            EncodedChunk {
                track_id: 7,
                frame_id: 1,
                bitstream: Bytes::from_static(&[0]),
                aux_chroma_bitstream: None,
                width: 640,
                height: 480,
                is_keyframe: true,
                is_intra_refresh: false,
                codec: VideoCodec::Hevc,
                chroma: ChromaFormat::Yuv420,
            },
            100,
        );
        let generation = sink.track_generation(7).expect("track generation");
        assert_ne!(generation, 0);
        sink.note_uploaded(7, generation);

        let base = Instant::now();
        let mut recovery = RecoveryState::new("lan".into(), base);
        recovery.authenticating(base);
        recovery.authenticated(base);
        assert_eq!(recovery.phase(), ConnectionPhase::AwaitingFirstFrame);

        let awaiting_receipt = PresentReceipt {
            generation: 1,
            total: 0,
        };
        assert!(!apply_track_output_state(
            &sink,
            &mut recovery,
            7,
            generation,
            true,
            Some(awaiting_receipt),
            base,
        ));
        assert_eq!(recovery.phase(), ConnectionPhase::AwaitingFirstFrame);
        let awaiting = sink.track_metrics_at(7, base).expect("awaiting metrics");
        assert!(awaiting.awaiting_present_receipt());

        // The first successful satellite present drives the recovery state from awaiting to
        // displaying just like a main-window paint submission.
        let first_present = base + Duration::from_millis(16);
        let first_receipt = PresentReceipt {
            generation: 1,
            total: 1,
        };
        assert!(apply_track_output_state(
            &sink,
            &mut recovery,
            7,
            generation,
            true,
            Some(first_receipt),
            first_present,
        ));
        assert_eq!(recovery.phase(), ConnectionPhase::Displaying);
        let displayed = sink
            .track_metrics_at(7, first_present)
            .expect("displayed metrics");
        assert!(displayed.has_present_receipt);
        assert_eq!(displayed.presented.total, 1);
        assert_eq!(displayed.presented_history_total, 1);

        // Re-observing the same cumulative present count is not a new first frame.
        assert!(!apply_track_output_state(
            &sink,
            &mut recovery,
            7,
            generation,
            true,
            Some(PresentReceipt {
                generation: first_receipt.generation,
                total: 1
            }),
            first_present + Duration::from_millis(16),
        ));

        // A replaced satellite window starts with no receipt, then its first present restores
        // the live receipt while the historical total stays separate.
        let replaced_at = first_present + Duration::from_millis(32);
        let replaced_receipt = PresentReceipt {
            generation: 2,
            total: 0,
        };
        assert_ne!(replaced_receipt.generation, first_receipt.generation);
        assert!(!apply_track_output_state(
            &sink,
            &mut recovery,
            7,
            generation,
            true,
            Some(replaced_receipt),
            replaced_at,
        ));
        let rebuilt = sink
            .track_metrics_at(7, replaced_at)
            .expect("rebuilt metrics");
        assert_eq!(rebuilt.presented_generation, replaced_receipt.generation);
        assert_eq!(rebuilt.presented.total, 0);
        assert_eq!(rebuilt.presented_history_total, 1);
        assert!(!rebuilt.has_present_receipt);
        assert!(rebuilt.awaiting_present_receipt());

        let rebuilt_present_at = replaced_at + Duration::from_millis(16);
        let rebuilt_receipt = PresentReceipt {
            generation: 2,
            total: 1,
        };
        assert!(apply_track_output_state(
            &sink,
            &mut recovery,
            7,
            generation,
            true,
            Some(rebuilt_receipt),
            rebuilt_present_at,
        ));
        assert_eq!(recovery.phase(), ConnectionPhase::Displaying);
        let recovered = sink
            .track_metrics_at(7, rebuilt_present_at)
            .expect("recovered metrics");
        assert_eq!(recovered.presented_generation, replaced_receipt.generation);
        assert_eq!(recovered.presented.total, 1);
        assert_eq!(recovered.presented_history_total, 2);
        assert!(recovered.has_present_receipt);
    }

    #[cfg(windows)]
    #[test]
    fn reused_satellite_window_rotates_receipts_so_rebuilt_track_does_not_falsely_present() {
        use crate::satellite_win::{
            SatelliteDisplaySpec, SatelliteWindowManager, synthetic_monitor,
        };
        use crate::viewer::EncodedChunk;
        use crate::viewer::connection_recovery::ConnectionPhase;
        use crate::viewer::track_metrics::test_sink;
        use bytes::Bytes;
        use prismadesk_proto::{ChromaFormat, VideoCodec};
        use std::sync::mpsc;

        let (tx, _rx) = mpsc::channel();
        let mut mgr = SatelliteWindowManager::new(tx);
        let monitor = synthetic_monitor();
        let spec = |track_id: u16, track_generation: u64| SatelliteDisplaySpec {
            display_id: 10,
            track_id,
            track_generation,
            name: "DISPLAY10".into(),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
        };
        let receipt = |mgr: &SatelliteWindowManager| {
            mgr.telemetry(10).map(|t| PresentReceipt {
                generation: t.generation,
                total: t.frames_presented,
            })
        };
        let push_frame = |sink: &MultiTrackSink| {
            sink.push_chunk(
                EncodedChunk {
                    track_id: 7,
                    frame_id: 1,
                    bitstream: Bytes::from_static(&[0]),
                    aux_chroma_bitstream: None,
                    width: 640,
                    height: 480,
                    is_keyframe: true,
                    is_intra_refresh: false,
                    codec: VideoCodec::Hevc,
                    chroma: ChromaFormat::Yuv420,
                },
                100,
            );
            let generation = sink.track_generation(7).expect("track generation");
            assert_ne!(generation, 0);
            sink.note_uploaded(7, generation);
            generation
        };

        // The old track already presented 600 frames in window generation 1.
        mgr.test_insert_window(spec(42, 1), monitor, 1, 600);
        let old_receipt = receipt(&mgr).expect("old telemetry");
        assert_eq!(
            old_receipt,
            PresentReceipt {
                generation: 1,
                total: 600
            }
        );
        let old_sink = test_sink();
        let old_generation = push_frame(&old_sink);
        let base = Instant::now();
        let mut old_recovery = RecoveryState::new("lan".into(), base);
        old_recovery.authenticating(base);
        old_recovery.authenticated(base);
        assert!(apply_track_output_state(
            &old_sink,
            &mut old_recovery,
            7,
            old_generation,
            true,
            Some(old_receipt),
            base,
        ));
        assert_eq!(old_recovery.phase(), ConnectionPhase::Displaying);

        // The track is rebuilt with a new decoder generation while the window is reused, so the
        // manager rotates the window generation and resets the cumulative present count.
        mgr.test_open_or_update_window_on(spec(42, 2), monitor, false)
            .expect("reuse window");
        mgr.test_drain_window_commands(10);
        let reset_receipt = receipt(&mgr).expect("reset telemetry");
        assert_ne!(reset_receipt.generation, 0);
        assert_ne!(reset_receipt.generation, old_receipt.generation);
        assert_eq!(reset_receipt.total, 0);

        // The rebuilt track's first observation must not turn the old window total into a
        // present receipt or advance first_frame.
        let new_sink = test_sink();
        let new_generation = push_frame(&new_sink);
        let mut recovery = RecoveryState::new("lan".into(), base);
        recovery.authenticating(base);
        recovery.authenticated(base);
        let reset_at = base + Duration::from_millis(16);
        assert!(!apply_track_output_state(
            &new_sink,
            &mut recovery,
            7,
            new_generation,
            true,
            Some(reset_receipt),
            reset_at,
        ));
        assert_eq!(recovery.phase(), ConnectionPhase::AwaitingFirstFrame);
        let awaiting = new_sink
            .track_metrics_at(7, reset_at)
            .expect("awaiting metrics");
        assert_eq!(awaiting.presented_generation, reset_receipt.generation);
        assert_eq!(awaiting.presented.total, 0);
        assert_eq!(awaiting.presented_history_total, 0);
        assert!(awaiting.awaiting_present_receipt());

        // The first present from the rebuilt track counts as exactly one new present.
        mgr.test_record_present(10, reset_receipt.generation, 500);
        let first_receipt = receipt(&mgr).expect("first telemetry");
        assert_eq!(first_receipt.generation, reset_receipt.generation);
        assert_eq!(first_receipt.total, 1);
        let presented_at = base + Duration::from_millis(32);
        assert!(apply_track_output_state(
            &new_sink,
            &mut recovery,
            7,
            new_generation,
            true,
            Some(first_receipt),
            presented_at,
        ));
        assert_eq!(recovery.phase(), ConnectionPhase::Displaying);
        let presented = new_sink
            .track_metrics_at(7, presented_at)
            .expect("presented metrics");
        assert_eq!(presented.presented_generation, reset_receipt.generation);
        assert_eq!(presented.presented.total, 1);
        assert_eq!(presented.presented_history_total, 1);

        // Re-observing the same receipt does not count old frames again.
        let repeated_at = presented_at + Duration::from_millis(16);
        assert!(!apply_track_output_state(
            &new_sink,
            &mut recovery,
            7,
            new_generation,
            true,
            Some(first_receipt),
            repeated_at,
        ));
        let repeated = new_sink
            .track_metrics_at(7, repeated_at)
            .expect("repeated metrics");
        assert_eq!(repeated.presented.total, 1);
        assert_eq!(repeated.presented_history_total, 1);
    }

    fn privacy_report(
        detailed: bool,
        active: bool,
        curtain_monitors: u32,
        physical_input_blocked: bool,
        local_speakers_muted: bool,
    ) -> PrivacyModeReport {
        PrivacyModeReport {
            detailed,
            active,
            curtain_monitors,
            physical_monitors: 2,
            physical_input_blocked,
            local_speakers_muted,
        }
    }

    #[test]
    fn privacy_request_waits_for_verified_full_coverage() {
        let t0 = Instant::now();
        let mut state = PrivacyModeState::default();
        state.set_connected(true);
        state.begin_request(true, t0);
        assert_eq!(state.phase(), PrivacyModePhase::Pending);
        assert!(!state.is_fully_active());

        state.receive_report(
            privacy_report(true, true, 2, true, false),
            t0 + Duration::from_millis(100),
        );
        assert_eq!(state.phase(), PrivacyModePhase::Active);
        assert!(state.is_fully_active());
    }

    #[test]
    fn privacy_partial_hook_failure_and_mute_only_never_report_active() {
        let cases = [
            (
                privacy_report(true, true, 1, true, false),
                PrivacyModePhase::Partial,
            ),
            (
                privacy_report(true, true, 2, false, false),
                PrivacyModePhase::Partial,
            ),
            (
                privacy_report(true, true, 0, false, true),
                PrivacyModePhase::Partial,
            ),
            (
                privacy_report(true, false, 0, false, false),
                PrivacyModePhase::Failed,
            ),
            (
                privacy_report(false, true, 2, true, false),
                PrivacyModePhase::Unconfirmed,
            ),
        ];
        for (index, (report, expected)) in cases.into_iter().enumerate() {
            let t0 = Instant::now();
            let mut state = PrivacyModeState::default();
            state.set_connected(true);
            state.begin_request(true, t0);
            state.receive_report(report, t0 + Duration::from_millis(100));
            assert_eq!(state.phase(), expected, "case {index}");
            assert!(!state.is_fully_active(), "case {index}");
        }
    }

    #[test]
    fn privacy_timeout_late_reply_and_disconnect_remain_unconfirmed_and_allow_undo() {
        let t0 = Instant::now();
        let mut state = PrivacyModeState::default();
        state.set_connected(true);
        state.begin_request(true, t0);
        state.poll(t0 + PRIVACY_ACK_TIMEOUT);
        assert_eq!(state.phase(), PrivacyModePhase::Unconfirmed);
        assert!(!state.next_desired());

        // The late ON reply belongs to the timed-out request, not to the newer OFF request.
        state.begin_request(false, t0 + PRIVACY_ACK_TIMEOUT + Duration::from_millis(1));
        state.receive_report(
            privacy_report(true, true, 2, true, false),
            t0 + PRIVACY_ACK_TIMEOUT + Duration::from_millis(2),
        );
        assert_eq!(state.phase(), PrivacyModePhase::Pending);
        state.receive_report(
            privacy_report(true, false, 0, false, false),
            t0 + PRIVACY_ACK_TIMEOUT + Duration::from_millis(3),
        );
        assert_eq!(state.phase(), PrivacyModePhase::Off);

        state.begin_request(true, t0 + PRIVACY_ACK_TIMEOUT + Duration::from_millis(4));
        state.receive_report(
            privacy_report(true, true, 2, true, false),
            t0 + PRIVACY_ACK_TIMEOUT + Duration::from_millis(5),
        );
        assert_eq!(state.phase(), PrivacyModePhase::Active);
        state.set_connected(false);
        assert_eq!(state.phase(), PrivacyModePhase::Unconfirmed);
        assert!(!state.is_fully_active());
        assert!(!state.next_desired());
    }

    #[test]
    fn privacy_observations_do_not_consume_requests_or_cross_the_send_boundary() {
        let t = Instant::now();
        let at = |ms| t + Duration::from_millis(ms);
        let mut state = PrivacyModeState::default();
        state.set_connected(true);
        let on = privacy_report(true, true, 2, true, false);
        let off = privacy_report(true, false, 0, false, false);
        let sent = Arc::new(OnceLock::new());
        state.begin_request(true, at(10)).sent_at = Some(Arc::clone(&sent));
        state.receive_report(on, at(11)); // Writer still queued.
        sent.set(at(20)).unwrap();
        state.receive_report(on, at(9)); // Dequeued after the click, received before it.
        state.receive_report(on, at(19));
        assert_eq!(state.phase(), PrivacyModePhase::Pending);
        state.receive_report(off, at(21)); // An old host's display reconciliation reply.
        assert!(!state.is_fully_active());
        state.receive_report(on, at(22));
        assert!(state.is_fully_active());
        state.begin_request(false, at(30)); // Drop this acknowledgement entirely.
        state.begin_request(true, at(40));
        state.receive_report(on, at(41));
        assert!(state.is_fully_active());
    }

    #[test]
    fn privacy_emergency_exit_revokes_success_even_before_the_status_arrives() {
        let t = Instant::now();
        let mut state = PrivacyModeState::default();
        state.set_connected(true);
        state.begin_request(true, t);
        let on = privacy_report(true, true, 2, true, false);
        state.receive_report(on, t + Duration::from_millis(1));
        state.update_topology(true);
        assert!(state.is_fully_active());
        state.update_topology(false);
        assert_eq!(state.phase(), PrivacyModePhase::Unconfirmed);
        assert!(!state.component_summary().contains("已锁定"));
        state.receive_report(
            privacy_report(true, false, 0, false, false),
            t + Duration::from_millis(2),
        );
        assert_eq!(state.phase(), PrivacyModePhase::Off);
        assert!(state.next_desired());
        state.receive_report(on, t + Duration::from_millis(3));
        assert!(!state.is_fully_active());
    }

    #[test]
    fn privacy_unsolicited_off_alone_clears_the_active_report() {
        let t = Instant::now();
        let mut state = PrivacyModeState::default();
        state.set_connected(true);
        state.begin_request(true, t);
        state.receive_report(
            privacy_report(true, true, 2, true, false),
            t + Duration::from_secs(1),
        );
        assert!(state.is_fully_active());
        state.receive_report(
            privacy_report(true, false, 0, false, false),
            t + Duration::from_secs(2),
        );
        assert_eq!(state.phase(), PrivacyModePhase::Off);
        assert!(!state.component_summary().contains("已锁定"));
    }

    #[test]
    fn privacy_refresh_expires_and_disconnect_drops_the_old_confirmation() {
        let t = Instant::now();
        let mut state = PrivacyModeState::default();
        state.set_connected(true);
        state.begin_request(true, t);
        let on = privacy_report(true, true, 2, true, false);
        state.receive_report(on, t + Duration::from_secs(1));
        state.receive_report(on, t + Duration::from_secs(3));
        state.poll(t + Duration::from_secs(4));
        assert!(state.is_fully_active());
        let expired = t + Duration::from_secs(3) + PRIVACY_REPORT_TTL;
        state.poll(expired);
        assert_eq!(state.phase(), PrivacyModePhase::Unconfirmed);
        assert!(!state.next_desired());
        state.receive_report(on, expired + Duration::from_millis(1));
        assert!(state.is_fully_active());
        state.set_connected(false);
        state.receive_report(on, expired + Duration::from_millis(2));
        state.set_connected(true);
        state.update_topology(true);
        state.receive_report(on, expired + Duration::from_millis(3));
        assert_eq!(state.phase(), PrivacyModePhase::Unconfirmed);
        assert!(!state.component_summary().contains("2/2"));
    }

    #[test]
    fn privacy_worker_timeout_and_late_success_are_not_confirmation() {
        let t = Instant::now();
        let mut state = PrivacyModeState::default();
        state.set_connected(true);
        state.begin_request(true, t);
        state.receive_report(
            privacy_report(false, false, 0, false, false),
            t + Duration::from_secs(3),
        );
        assert_eq!(state.phase(), PrivacyModePhase::Unconfirmed);
        assert!(!state.next_desired());
        state.receive_report(
            privacy_report(true, true, 2, true, false),
            t + PRIVACY_ACK_TIMEOUT,
        );
        assert_eq!(state.phase(), PrivacyModePhase::Unconfirmed);
        assert!(!state.next_desired());
    }

    #[test]
    fn bgra_and_rgba_become_opaque_color_images() {
        let bgra = DecodedFrame::bgra(2, 1, vec![1, 2, 3, 0, 10, 20, 30, 255]).into_ready();
        assert_eq!(bgra.image.resolution(), [2, 1]);
        assert_eq!(&bgra.image.as_raw()[0..4], &[3, 2, 1, 255]);
        assert_eq!(&bgra.image.as_raw()[4..8], &[30, 20, 10, 255]);

        let rgba = DecodedFrame::rgba(2, 1, vec![3, 2, 1, 255, 30, 20, 10, 255]).into_ready();
        assert_eq!(&rgba.image.as_raw()[0..8], &[3, 2, 1, 255, 30, 20, 10, 255]);
    }

    fn test_cluster_route(device_id: &str, signaling_endpoint: &str) -> Route {
        Route::Cluster {
            cluster: ServerClusterConfig {
                signaling_endpoint: signaling_endpoint.to_string(),
                stun_primary: "stun.example:21117".into(),
                stun_secondary: "stun.example:21118".into(),
                relay_nodes: Vec::new(),
                cluster_access_key: None,
            },
            device_id: device_id.to_string(),
        }
    }

    fn test_manual_pin(
        device_id: &str,
        signaling: &str,
        signaling_endpoint: &str,
    ) -> ManualPinTarget {
        ManualPinTarget {
            device_id: device_id.to_string(),
            signaling: signaling.to_string(),
            signaling_endpoint: signaling_endpoint.to_string(),
        }
    }

    fn test_pcm_audio_packet(sequence: u32, capture_pts_us: u64) -> prismadesk_proto::AudioPacket {
        let frames = 480usize;
        let mut payload = Vec::with_capacity(frames * 4);
        for _ in 0..frames {
            payload.extend_from_slice(&0i16.to_le_bytes());
            payload.extend_from_slice(&0i16.to_le_bytes());
        }
        prismadesk_proto::AudioPacket {
            sequence,
            codec: prismadesk_proto::AudioCodec::PcmI16Lossless,
            scope: prismadesk_proto::AudioCaptureScope::SystemGlobal,
            sample_rate_hz: 48_000,
            channels: 2,
            frame_duration_us: 10_000,
            capture_pts_us,
            payload,
            generation: 0,
        }
    }

    #[test]
    fn resume_audio_after_backlog_discard_drops_old_backlog_and_keeps_pts_watermark() {
        let clock = AvSyncClock::new();
        let mut player = AudioPlayer::spawn_headless(clock);
        player.stop();
        player.set_muted(true);
        let backlog = vec![
            test_pcm_audio_packet(1, 60_020_000),
            test_pcm_audio_packet(2, 60_000_000),
        ];
        resume_audio_after_backlog_discard(&player, backlog);
        assert!(!player.is_muted());
        assert_eq!(
            player.telemetry().packets_received,
            0,
            "backlog packets are discarded instead of played"
        );
        assert_eq!(player.telemetry().queued_ms, 0.0);

        // Delayed packets behind the retained high-water mark stay rejected; newer audio plays.
        player.push_packet(test_pcm_audio_packet(3, 59_990_000));
        assert_eq!(player.telemetry().packets_received, 0);
        player.push_packet(test_pcm_audio_packet(4, 60_030_000));
        let telemetry = player.telemetry();
        assert_eq!(telemetry.packets_received, 1);
        assert_eq!(telemetry.queued_ms, 10.0);
    }

    #[test]
    fn manual_pin_retry_rebuilds_target_with_new_attempt_and_pins_only_its_device() {
        let endpoint = "sig.example:21116";
        let peers = vec![
            ManualPeer {
                device_id: "host-a".into(),
                name: "Host A".into(),
                signaling: String::new(),
                direct_addr: String::new(),
                pinned_host_pubkey: String::new(),
            },
            ManualPeer {
                device_id: "host-b".into(),
                name: "Host B".into(),
                signaling: "sig-b.example:21116".into(),
                direct_addr: String::new(),
                pinned_host_pubkey: String::new(),
            },
        ];
        let route_a = test_cluster_route("host-a", endpoint);
        let request_a = ConnectRequest {
            route: route_a.clone(),
            password: String::new(),
            label: "Host A".into(),
            pinned_host_pubkey: None,
            known_lan_platform: None,
        };
        let resolve = |signaling: Option<&str>| Some(signaling.unwrap_or(endpoint).to_string());

        // First manual connection fails: the failed attempt token is cleared and its pending
        // target is gone. A retry allocates a fresh token and rebuilds the target from the
        // same saved device record without reviving the failed authorization.
        let failed_key = RecoveryKey::new(&route_a, 1);
        let mut pending = PendingPinAttempts::default();
        pending.register(
            failed_key.attempt_id,
            test_manual_pin("host-a", "", endpoint),
        );
        pending.clear(failed_key.attempt_id);
        assert_eq!(
            resolve_completed_pin_target(
                &mut pending,
                &failed_key,
                Some(&test_manual_pin("host-a", "", endpoint)),
                &route_a,
                "host-a",
            ),
            None
        );
        let retry_key = RecoveryKey::new(&route_a, failed_key.attempt_id + 1);
        let retry_target = manual_pin_target_for_retry_from_peers(&peers, &resolve, &request_a)
            .expect("unpinned host-a peer yields a retry target");
        assert_eq!(retry_target, test_manual_pin("host-a", "", endpoint));
        pending.register(retry_key.attempt_id, retry_target.clone());
        assert_eq!(
            resolve_completed_pin_target(
                &mut pending,
                &failed_key,
                Some(&retry_target),
                &route_a,
                "host-a",
            ),
            None,
            "the failed attempt token stays unusable after a retry is queued"
        );
        let completed = resolve_completed_pin_target(
            &mut pending,
            &retry_key,
            Some(&retry_target),
            &route_a,
            "host-a",
        )
        .expect("retry success resolves the rebuilt target");
        assert_eq!(completed.device_id, "host-a");

        // Persist the first-use key only to the matching peer record; another device stays
        // untouched and an existing pin can never be overwritten.
        let mut peers = peers;
        let index = peers
            .iter()
            .position(|peer| {
                peer.device_id == completed.device_id
                    && peer.signaling.trim() == completed.signaling.trim()
            })
            .expect("matching peer record");
        let host_key = [0x5Au8; 32];
        assert_eq!(
            commit_first_use_pin(&mut peers[index], host_key),
            Some("Host A".to_string())
        );
        assert_eq!(peers[index].pinned_host_pubkey_bytes(), Ok(Some(host_key)));
        assert!(
            peers[1].pinned_host_pubkey.is_empty(),
            "host-b record must not receive host-a's pin"
        );
        assert_eq!(commit_first_use_pin(&mut peers[index], [0x11u8; 32]), None);
        assert_eq!(peers[index].pinned_host_pubkey_bytes(), Ok(Some(host_key)));

        // A different device resolves its own peer target, never host-a's.
        let route_b = test_cluster_route("host-b", "sig-b.example:21116");
        let request_b = ConnectRequest {
            route: route_b.clone(),
            password: String::new(),
            label: "Host B".into(),
            pinned_host_pubkey: None,
            known_lan_platform: None,
        };
        let target_b = manual_pin_target_for_retry_from_peers(&peers, &resolve, &request_b)
            .expect("unpinned host-b peer yields its own target");
        assert_eq!(target_b.device_id, "host-b");
        assert_eq!(target_b.signaling_endpoint, "sig-b.example:21116");
        assert_ne!(target_b.device_id, completed.device_id);

        // Once pinned, retries no longer produce a first-use target; an endpoint mismatch also
        // rejects the retry target.
        assert_eq!(
            manual_pin_target_for_retry_from_peers(&peers, &resolve, &request_a),
            None
        );
        assert_eq!(
            manual_pin_target_for_retry_from_peers(
                &peers,
                |_| Some("other.example:21116".to_string()),
                &request_b
            ),
            None
        );
    }

    #[test]
    fn first_use_pin_is_bound_to_attempt_target_and_cleared_on_failure() {
        let endpoint = "sig.example:21116";
        let target_a = test_manual_pin("host-a", "", endpoint);
        let target_b = test_manual_pin("host-b", "", endpoint);
        let route_a = test_cluster_route("host-a", endpoint);
        let route_b = test_cluster_route("host-b", endpoint);
        let key_a = RecoveryKey::new(&route_a, 1);
        let key_b = RecoveryKey::new(&route_b, 2);

        // A is registered then fails before B starts; only A's attempt token is cleared, so an
        // interleaved reconnect for B can never consume or pin A's target.
        let mut pending = PendingPinAttempts::default();
        pending.register(key_a.attempt_id, target_a.clone());
        pending.clear(key_a.attempt_id);
        pending.register(key_b.attempt_id, target_b.clone());
        assert_eq!(
            resolve_completed_pin_target(&mut pending, &key_a, Some(&target_a), &route_a, "host-a"),
            None,
            "a failed attempt's token must never resolve to a pin target"
        );
        assert_eq!(
            resolve_completed_pin_target(&mut pending, &key_b, Some(&target_b), &route_b, "host-b"),
            Some(target_b.clone()),
            "B's successful completion must still resolve to B's own target"
        );

        // A target echoed under B's token (A/B interleaving bug) is rejected and consumes B.
        let mut mismatched_echo = PendingPinAttempts::default();
        mismatched_echo.register(key_b.attempt_id, target_b.clone());
        assert_eq!(
            resolve_completed_pin_target(
                &mut mismatched_echo,
                &key_b,
                Some(&target_a),
                &route_b,
                "host-b"
            ),
            None
        );

        // Matching the attempt id alone is not enough: the event key target must also identify B.
        let mut forged_key = PendingPinAttempts::default();
        forged_key.register(key_b.attempt_id, target_b.clone());
        let wrong_key = RecoveryKey {
            target: PeerTarget {
                device_id: "host-a".into(),
                endpoint: endpoint.into(),
            },
            attempt_id: key_b.attempt_id,
        };
        assert_eq!(
            resolve_completed_pin_target(
                &mut forged_key,
                &wrong_key,
                Some(&target_b),
                &route_b,
                "host-b"
            ),
            None
        );

        // Every identity dimension must match: route device id, signaling endpoint, and the
        // session's reported target device id.
        assert!(manual_pin_target_matches_route(&target_b, &route_b));
        assert!(!manual_pin_session_matches(&target_b, &route_a, "host-b"));
        assert!(!manual_pin_session_matches(
            &target_b,
            &test_cluster_route("host-b", "other.example:21116"),
            "host-b"
        ));
        assert!(!manual_pin_session_matches(&target_b, &route_b, "host-a"));
        assert!(!manual_pin_session_matches(&target_b, &route_b, ""));

        // A failed B attempt clears its pending target; a stale success cannot pin afterwards.
        let mut failed_b = PendingPinAttempts::default();
        failed_b.register(key_b.attempt_id, target_b.clone());
        failed_b.clear(key_b.attempt_id);
        assert_eq!(
            resolve_completed_pin_target(
                &mut failed_b,
                &key_b,
                Some(&target_b),
                &route_b,
                "host-b"
            ),
            None
        );

        // A successful token is one-shot and cannot be reused by a later completion.
        let mut success_b = PendingPinAttempts::default();
        success_b.register(key_b.attempt_id, target_b.clone());
        assert_eq!(
            resolve_completed_pin_target(
                &mut success_b,
                &key_b,
                Some(&target_b),
                &route_b,
                "host-b"
            ),
            Some(target_b.clone())
        );
        assert_eq!(
            resolve_completed_pin_target(
                &mut success_b,
                &key_b,
                Some(&target_b),
                &route_b,
                "host-b"
            ),
            None
        );
        assert_ne!(key_a.target, key_b.target);
    }

    #[test]
    fn fast_failure_produces_worker_failed_and_clears_only_its_attempt_state() {
        let route_a = test_cluster_route("host-a", "sig.example:21116");
        let route_b = test_cluster_route("host-b", "sig.example:21116");
        let key_a = RecoveryKey::new(&route_a, 1);
        let key_b = RecoveryKey::new(&route_b, 2);
        let request = ConnectRequest {
            route: route_a,
            password: String::new(),
            label: "host-a".into(),
            pinned_host_pubkey: None,
            known_lan_platform: None,
        };
        let result: Result<ViewerSession, String> =
            Err("连接失败：宿主采集或编码失败（encoder initialization failed）".into());
        let event = DesktopApp::worker_event_from_connect_result(
            result,
            Arc::new(AudioPlayer::spawn_headless(AvSyncClock::new())),
            "host-a".into(),
            "cluster route".into(),
            request,
            key_a.clone(),
            None,
        );

        let mut connecting = Some(ConnectingAttempt {
            label: "host-a".into(),
        });
        let mut pending = PendingPinAttempts::default();
        pending.register(
            key_a.attempt_id,
            test_manual_pin("host-a", "", "sig.example:21116"),
        );
        pending.register(
            key_b.attempt_id,
            test_manual_pin("host-b", "", "sig.example:21116"),
        );
        match event {
            WorkerEvent::Failed {
                error,
                request,
                key,
            } => {
                assert!(error.contains("encoder initialization failed"));
                assert_eq!(request.label, "host-a");
                assert_eq!(key, key_a);
                DesktopApp::clear_failed_attempt_state(&mut connecting, &mut pending, &key);
            }
            WorkerEvent::Connected { .. } => panic!("fast failure must not emit Connected"),
        }
        assert!(connecting.is_none());
        assert!(!pending.targets.contains_key(&key_a.attempt_id));
        assert!(pending.targets.contains_key(&key_b.attempt_id));
    }

    #[test]
    fn successful_attempt_replaces_only_same_target_terminal_sessions() {
        let route_a = test_cluster_route("host-a", "sig.example:21116");
        let route_b = test_cluster_route("host-b", "sig.example:21116");
        let old_a = RecoveryKey::new(&route_a, 1);
        let new_a = RecoveryKey::new(&route_a, 2);
        let old_b = RecoveryKey::new(&route_b, 3);

        for (phase, state) in [
            (
                ConnectionPhase::Disconnected,
                SessionConnectionState::Connected,
            ),
            (
                ConnectionPhase::Displaying,
                SessionConnectionState::Disconnected,
            ),
            (
                ConnectionPhase::AwaitingFirstFrame,
                SessionConnectionState::Failed,
            ),
        ] {
            assert!(DesktopApp::should_close_replaced_session(
                &old_a.target,
                &new_a.target,
                phase,
                state,
            ));
        }
        assert!(!DesktopApp::should_close_replaced_session(
            &old_a.target,
            &new_a.target,
            ConnectionPhase::Displaying,
            SessionConnectionState::Connected,
        ));
        assert!(!DesktopApp::should_close_replaced_session(
            &old_b.target,
            &new_a.target,
            ConnectionPhase::Disconnected,
            SessionConnectionState::Failed,
        ));
    }

    #[test]
    fn recovery_state_is_independent_per_target_and_attempt_and_resets_after_stable_frame() {
        let route_a = test_cluster_route("host-a", "sig.example:21116");
        let route_b = test_cluster_route("host-b", "sig.example:21116");
        let key_a1 = RecoveryKey::new(&route_a, 1);
        let key_a2 = RecoveryKey::new(&route_a, 2);
        let key_b1 = RecoveryKey::new(&route_b, 1);
        assert_ne!(key_a1, key_a2);
        assert_ne!(key_a1, key_b1);
        assert_ne!(key_a2, key_b1);

        let now = Instant::now();
        let mut recoveries: BTreeMap<RecoveryKey, RecoveryState> = BTreeMap::new();
        for (key, route) in [
            (&key_a1, &route_a),
            (&key_a2, &route_a),
            (&key_b1, &route_b),
        ] {
            let mut state = RecoveryState::new(route.describe(), now);
            state.authenticated(now);
            state.first_frame(now);
            recoveries.insert(key.clone(), state);
        }

        // A1 fails once; only A1 schedules a retry while A2 (same target, new attempt) and B1
        // keep their own independent state.
        {
            let a1 = recoveries.get_mut(&key_a1).expect("A1 state");
            a1.fail(FailureClass::RecoverableNetwork, "offline".into(), now);
            assert_eq!(a1.retries(), 1);
            assert_eq!(a1.retry_at(), Some(now + Duration::from_secs(1)));
        }
        assert_eq!(recoveries[&key_a2].retries(), 0);
        assert_eq!(recoveries[&key_a2].retry_at(), None);
        assert_eq!(recoveries[&key_b1].retries(), 0);
        assert_eq!(recoveries[&key_b1].retry_at(), None);

        // Only A1 ticks to a retry; re-authenticating without a first frame keeps its budget.
        let retry_at = now + Duration::from_secs(1);
        assert_eq!(
            recoveries
                .get_mut(&key_a1)
                .expect("A1 state")
                .tick(retry_at),
            RecoveryAction::Retry
        );
        assert_eq!(
            recoveries
                .get_mut(&key_a2)
                .expect("A2 state")
                .tick(retry_at),
            RecoveryAction::None
        );
        {
            let a1 = recoveries.get_mut(&key_a1).expect("A1 state");
            a1.authenticating(retry_at);
            a1.authenticated(retry_at);
            assert_eq!(a1.phase(), ConnectionPhase::AwaitingFirstFrame);
            a1.fail(
                FailureClass::RecoverableNetwork,
                "no first frame".into(),
                retry_at,
            );
            assert_eq!(a1.retries(), 2);
            assert_eq!(a1.retry_at(), Some(retry_at + Duration::from_secs(2)));
        }
        let second_retry = retry_at + Duration::from_secs(2);
        {
            let a1 = recoveries.get_mut(&key_a1).expect("A1 state");
            assert_eq!(a1.tick(second_retry), RecoveryAction::Retry);
            a1.authenticating(second_retry);
            a1.authenticated(second_retry);
            a1.fail(
                FailureClass::RecoverableNetwork,
                "still no frame".into(),
                second_retry,
            );
            assert_eq!(a1.retries(), 2);
            assert_eq!(a1.retry_at(), None);
            a1.manual_retry(second_retry);
            assert_eq!(a1.retries(), 2);
            a1.authenticating(second_retry);
            a1.authenticated(second_retry);
            a1.first_frame(second_retry);
            assert_eq!(
                a1.retries(),
                2,
                "first frame alone must not reset the budget"
            );
            assert_eq!(
                a1.tick(second_retry + Duration::from_secs(9)),
                RecoveryAction::None
            );
            assert_eq!(a1.retries(), 2);
            assert_eq!(
                a1.tick(second_retry + Duration::from_secs(10)),
                RecoveryAction::None
            );
            assert_eq!(a1.retries(), 0, "stable display resets the retry budget");
        }
        assert_eq!(recoveries[&key_a2].retries(), 0);
        assert_eq!(recoveries[&key_b1].retries(), 0);
    }

    #[test]
    fn multi_session_recovery_controls_stay_reachable_and_cancellable() {
        let phases = [
            ConnectionPhase::Displaying,
            ConnectionPhase::Disconnected,
            ConnectionPhase::AwaitingFirstFrame,
            ConnectionPhase::Disconnected,
        ];
        let disconnected = disconnected_session_indices(&phases);
        assert_eq!(disconnected, vec![1, 3]);
        // Recovery UI visibility depends on entries and disconnected sessions, never on the
        // session list being empty.
        assert!(recovery_controls_visible(0, disconnected.len()));
        assert!(recovery_controls_visible(1, 0));
        assert!(!recovery_controls_visible(0, 0));

        let now = Instant::now();
        let mut state = RecoveryState::new("sig.example:21116".into(), now);
        state.authenticated(now);
        state.fail(FailureClass::RecoverableNetwork, "offline".into(), now);
        assert!(can_cancel_auto_retry(state.retry_at()));
        state.cancel();
        assert!(!can_cancel_auto_retry(state.retry_at()));
        assert_eq!(
            state.tick(now + Duration::from_secs(60)),
            RecoveryAction::None
        );
        assert_eq!(state.phase(), ConnectionPhase::Disconnected);
        // Manual recovery stays available after cancelling the automatic retry.
        state.manual_retry(now + Duration::from_secs(61));
        assert_eq!(state.phase(), ConnectionPhase::Handshaking);
    }

    #[test]
    fn chinese_failure_text_keeps_host_identity_and_password_classification_consistent() {
        let host = "连接失败：宿主采集或编码失败（Host terminated the session: no DXGI output identity could be resolved: adapter lost）";
        assert_eq!(classify_failure(host), FailureClass::HostFailure);
        assert!(failure_advice(Some(FailureClass::HostFailure)).contains("编码器"));

        let identity = "连接失败：对方设备身份校验异常（主机身份或钉扎公钥不匹配，请核对设备与钉扎公钥；host identity public key mismatch）";
        assert_eq!(classify_failure(identity), FailureClass::Identity);
        assert!(!identity.contains("访问密码"));
        assert!(failure_advice(Some(FailureClass::Identity)).contains("身份"));

        let auth = "连接失败：对方拒绝了访问密码（请核对对方设备页显示的访问密码）或会话已结束";
        assert_eq!(classify_failure(auth), FailureClass::Authentication);
        assert!(failure_advice(Some(FailureClass::Authentication)).contains("密码"));

        // The DXGI error text contains the word identity but is still a host failure.
        let raw_host = "Authentication rejected: host capture/encode failed: no DXGI output identity could be resolved";
        assert_eq!(classify_failure(raw_host), FailureClass::HostFailure);
    }

    #[test]
    fn disconnect_detail_uses_same_stats_snapshot_and_only_falls_back_to_failed_events() {
        let events = vec![
            UiEvent::ConnectionStateChanged {
                state: SessionConnectionState::Failed,
                detail: "old failed detail".into(),
            },
            UiEvent::ConnectionStateChanged {
                state: SessionConnectionState::Failed,
                detail: "newest failed fallback detail".into(),
            },
            UiEvent::ConnectionStateChanged {
                state: SessionConnectionState::Connected,
                detail: "Authenticated on host GPU: late connected detail".into(),
            },
        ];
        assert_eq!(
            disconnect_detail_from_snapshot(Some("snapshot failure detail"), &events),
            "snapshot failure detail"
        );
        assert_eq!(
            disconnect_detail_from_snapshot(None, &events),
            "newest failed fallback detail"
        );

        let non_failed_events = vec![
            UiEvent::ConnectionStateChanged {
                state: SessionConnectionState::Connected,
                detail: "Authenticated on host GPU".into(),
            },
            UiEvent::ConnectionStateChanged {
                state: SessionConnectionState::Disconnected,
                detail: "clean disconnect".into(),
            },
        ];
        assert_eq!(
            disconnect_detail_from_snapshot(Some("   "), &non_failed_events),
            "连接已断开"
        );

        let blank_failed = vec![UiEvent::ConnectionStateChanged {
            state: SessionConnectionState::Failed,
            detail: "  ".into(),
        }];
        assert_eq!(
            disconnect_detail_from_snapshot(None, &blank_failed),
            "连接已断开"
        );
    }

    #[test]
    fn ui_input_and_clipboard_dispatch_exclude_failed_or_disconnected_sessions() {
        let states = [
            SessionConnectionState::Connected,
            SessionConnectionState::Failed,
            SessionConnectionState::Connected,
            SessionConnectionState::Disconnected,
        ];
        assert_eq!(connected_session_indices(&states), vec![0, 2]);

        let key_down = InputEvent::KeyboardKey {
            scancode: 0x1E,
            vk_code: 0x41,
            pressed: true,
            is_extended: false,
        };
        let key_up = InputEvent::KeyboardKey {
            scancode: 0x1E,
            vk_code: 0x41,
            pressed: false,
            is_extended: false,
        };
        let batch = vec![key_down.clone(), key_up.clone(), InputEvent::ReleaseAllKeys];

        // The active session is Failed: not even release events may be dispatched to it.
        let mut received: Vec<Vec<InputEvent>> = vec![Vec::new(); states.len()];
        dispatch_input_to_connected_sinks(
            &states,
            1,
            false,
            &batch,
            |_| false,
            |idx, events| received[idx].extend_from_slice(events),
        );
        assert!(received.iter().all(|events| events.is_empty()));

        // Broadcast reaches only Connected sessions and ignores Failed/Disconnected slots.
        let mut received: Vec<Vec<InputEvent>> = vec![Vec::new(); states.len()];
        dispatch_input_to_connected_sinks(
            &states,
            0,
            true,
            &batch,
            |_| false,
            |idx, events| received[idx].extend_from_slice(events),
        );
        assert_eq!(received[0], batch);
        assert!(received[1].is_empty());
        assert_eq!(received[2], batch);
        assert!(received[3].is_empty());

        // Display-switch pause filtering still applies to connected sessions only.
        let mut received: Vec<Vec<InputEvent>> = vec![Vec::new(); states.len()];
        dispatch_input_to_connected_sinks(
            &states,
            2,
            false,
            &batch,
            |idx| idx == 2,
            |idx, events| received[idx].extend_from_slice(events),
        );
        assert!(received[0].is_empty());
        assert!(received[1].is_empty());
        assert_eq!(
            received[2],
            vec![key_up.clone(), InputEvent::ReleaseAllKeys]
        );
        assert!(received[3].is_empty());

        // Clipboard targets are built from connected indices; paste-key indices from the
        // filtered target list map back to the real session indices (skipping failed slots).
        let connected = connected_session_indices(&states);
        assert_eq!(paste_key_session_indices(&connected, &[0, 1]), vec![0, 2]);
        assert_eq!(
            paste_key_session_indices(&connected, &[2, 99]),
            Vec::<usize>::new()
        );
    }

    #[test]
    fn e07_reconnect_replaces_terminal_session_leaving_single_active_viewer() {
        let target_a = PeerTarget {
            device_id: "host-a".into(),
            endpoint: "192.168.1.10:21121".into(),
        };
        let target_b = PeerTarget {
            device_id: "host-b".into(),
            endpoint: "192.168.1.20:21121".into(),
        };

        // Terminal (Disconnected or Failed) viewers for the same target must be closed when the
        // reconnect succeeds, while unrelated targets and healthy sessions stay intact.
        assert!(DesktopApp::should_close_replaced_session(
            &target_a,
            &target_a,
            ConnectionPhase::Disconnected,
            SessionConnectionState::Failed,
        ));
        assert!(DesktopApp::should_close_replaced_session(
            &target_a,
            &target_a,
            ConnectionPhase::Displaying,
            SessionConnectionState::Disconnected,
        ));
        assert!(!DesktopApp::should_close_replaced_session(
            &target_b,
            &target_a,
            ConnectionPhase::Disconnected,
            SessionConnectionState::Failed,
        ));
        assert!(!DesktopApp::should_close_replaced_session(
            &target_a,
            &target_a,
            ConnectionPhase::Displaying,
            SessionConnectionState::Connected,
        ));

        // Simulate a failed viewer for target_a alongside an active viewer for target_b, plus
        // two stale recovery entries for target_a and one for target_b.
        let mut sessions = vec![
            (
                target_a.clone(),
                ConnectionPhase::Disconnected,
                SessionConnectionState::Failed,
            ),
            (
                target_b.clone(),
                ConnectionPhase::Displaying,
                SessionConnectionState::Connected,
            ),
        ];
        let mut recovery_entries = vec![
            RecoveryKey {
                target: target_a.clone(),
                attempt_id: 1,
            },
            RecoveryKey {
                target: target_a.clone(),
                attempt_id: 2,
            },
            RecoveryKey {
                target: target_b.clone(),
                attempt_id: 3,
            },
        ];

        // Mirror `WorkerEvent::Connected` cleanup for target_a.
        recovery_entries.retain(|entry| entry.target != target_a);
        let replaced: Vec<usize> = sessions
            .iter()
            .enumerate()
            .filter_map(|(idx, (target, phase, state))| {
                DesktopApp::should_close_replaced_session(target, &target_a, *phase, *state)
                    .then_some(idx)
            })
            .collect();
        for idx in replaced.into_iter().rev() {
            sessions.remove(idx);
        }
        sessions.push((
            target_a.clone(),
            ConnectionPhase::AwaitingFirstFrame,
            SessionConnectionState::Connected,
        ));

        let a_count = sessions.iter().filter(|(t, _, _)| t == &target_a).count();
        let b_count = sessions.iter().filter(|(t, _, _)| t == &target_b).count();
        assert_eq!(
            a_count, 1,
            "reconnecting a failed target must leave exactly one session for that target"
        );
        assert_eq!(b_count, 1, "unrelated live target must remain untouched");
        assert_eq!(
            recovery_entries.len(),
            1,
            "all recovery entries for the reconnected target must be cleared"
        );
        assert_eq!(recovery_entries[0].target, target_b);
    }

    #[test]
    fn e07_reconnected_session_starts_clean_without_replaying_stale_input_or_clipboard() {
        // Old session held keys before disconnecting.
        let mut old_held = HeldInputTracker::new();
        let held_ctrl = InputEvent::KeyboardKey {
            scancode: 0x1D,
            vk_code: 0x11,
            pressed: true,
            is_extended: false,
        };
        let held_a = InputEvent::KeyboardKey {
            scancode: 0x1E,
            vk_code: 0x41,
            pressed: true,
            is_extended: false,
        };
        old_held.observe(&held_ctrl);
        old_held.observe(&held_a);
        assert_eq!(old_held.held_key_count(), 2);

        // When the old session fails, input dispatch excludes it so stale events cannot queue;
        // disconnecting / replacing releases the old tracker cleanly.
        let states = [SessionConnectionState::Failed];
        let mut dispatched = Vec::new();
        dispatch_input_to_connected_sinks(
            &states,
            0,
            false,
            &[held_a],
            |_| false,
            |_idx, events| dispatched.extend_from_slice(events),
        );
        assert!(
            dispatched.is_empty(),
            "failed session must not receive or buffer stale input"
        );

        let flushed = old_held.release_all();
        assert!(flushed.iter().any(|e| matches!(
            e,
            InputEvent::KeyboardKey {
                vk_code: 0x11,
                pressed: false,
                ..
            }
        )));
        assert!(old_held.is_empty());

        // A freshly reconnected Viewer starts with an empty HeldInputTracker and no carried-over
        // clipboard pull/payload state, so nothing from the old session is replayed.
        let mut fresh_held = HeldInputTracker::new();
        assert!(fresh_held.is_empty());
        assert_eq!(fresh_held.held_key_count(), 0);
        assert_eq!(
            fresh_held.release_all(),
            vec![InputEvent::ReleaseAllKeys],
            "fresh session must not inherit or replay any individual held keys from the old session"
        );
        let fresh_clipboard_chars: Option<usize> = None;
        let fresh_allow_pull = false;
        assert!(fresh_clipboard_chars.is_none() && !fresh_allow_pull);
    }

    #[test]
    fn e08_fullscreen_hides_non_stalled_diagnostic_badges_and_keeps_pin_bar_retracted() {
        use crate::viewer::track_metrics::{PresentationPath, StageSnapshot, TrackMetricsSnapshot};

        let make_metrics = |activity: TrackActivity| TrackMetricsSnapshot {
            received: StageSnapshot {
                fps: 60.0,
                total: 120,
                age_ms: Some(16),
            },
            decoded: StageSnapshot {
                fps: 60.0,
                total: 120,
                age_ms: Some(16),
            },
            uploaded: StageSnapshot {
                fps: 60.0,
                total: 120,
                age_ms: Some(16),
            },
            submitted: StageSnapshot {
                fps: 60.0,
                total: 120,
                age_ms: Some(16),
            },
            presented: StageSnapshot::default(),
            presented_generation: 0,
            presented_history_total: 0,
            activity,
            presentation_path: PresentationPath::PaintSubmit,
            has_present_receipt: false,
        };

        // In immersive fullscreen, routine live, static, starting, hidden or missing metrics must
        // not paint a corner diagnostic bar over fine remote text.
        for activity in [
            TrackActivity::Live,
            TrackActivity::StaticSource,
            TrackActivity::Starting,
            TrackActivity::WaitingForFirstFrame,
            TrackActivity::Hidden,
        ] {
            let m = make_metrics(activity);
            assert_eq!(
                tile_overlay_badge_text(true, 0, 100, 3840, 2160, 120, 1, Some(&m)),
                None,
                "fullscreen must not occlude workspace for {activity:?}"
            );
        }
        assert_eq!(
            tile_overlay_badge_text(true, 0, 100, 3840, 2160, 120, 1, None),
            None,
            "fullscreen with no metrics yet must not paint a diagnostic badge"
        );

        // Only a genuine display stall surfaces a compact stall badge in fullscreen.
        let stalled = make_metrics(TrackActivity::Stalled);
        let stall_badge = tile_overlay_badge_text(true, 0, 100, 3840, 2160, 120, 1, Some(&stalled))
            .expect("stalled track should surface a compact warning in fullscreen");
        assert!(stall_badge.contains("显示停滞"));
        assert!(!stall_badge.contains("收60/解60"));

        // Windowed mode retains the full four-stage telemetry line.
        let live = make_metrics(TrackActivity::Live);
        let windowed_badge =
            tile_overlay_badge_text(false, 0, 100, 3840, 2160, 120, 1, Some(&live))
                .expect("windowed mode renders full per-track badge");
        assert!(windowed_badge.contains("收60/解60/传60/主窗提交60fps"));

        // Default fullscreen pin bar starts retracted (not visible) so it never covers top text.
        let pin_bar = EdgeHoverGate::default();
        assert!(!pin_bar.is_visible());
        assert!(!pin_bar.is_pinned());
    }

    struct FakeGrabbedSink {
        paused: [bool; 3],
        delivered: Vec<Vec<InputEvent>>,
        action_log: Vec<OperatorHotkeyAction>,
        timeline: Vec<String>,
    }

    impl FakeGrabbedSink {
        fn new() -> Self {
            Self {
                paused: [false; 3],
                delivered: Vec::new(),
                action_log: Vec::new(),
                timeline: Vec::new(),
            }
        }
    }

    fn input_event_label(event: &InputEvent) -> String {
        match event {
            InputEvent::KeyboardKey {
                vk_code, pressed, ..
            } => format!("key_{vk_code:02x}_{}", if *pressed { "down" } else { "up" }),
            other => format!("{other:?}"),
        }
    }

    fn grabbed_key(scancode: u16, vk_code: u16, pressed: bool) -> GrabbedEvent {
        GrabbedEvent::RemoteKey {
            scancode,
            vk_code,
            pressed,
            is_extended: false,
        }
    }

    impl GrabbedEventSink for FakeGrabbedSink {
        fn send_grabbed_keys(&mut self, batch: &[InputEvent]) {
            let states = [SessionConnectionState::Connected; 3];
            let paused = self.paused;
            let timeline = &mut self.timeline;
            let delivered = &mut self.delivered;
            dispatch_input_to_connected_sinks(
                &states,
                1,
                false,
                batch,
                |idx| paused[idx],
                |idx, filtered| {
                    let labels: Vec<String> = filtered.iter().map(input_event_label).collect();
                    timeline.push(format!("session{idx}:{}", labels.join("+")));
                    delivered.push(filtered.to_vec());
                },
            );
        }

        fn apply_operator_action(&mut self, action: OperatorHotkeyAction) {
            self.action_log.push(action);
            self.timeline.push(format!("action:{action:?}"));
            if matches!(action, OperatorHotkeyAction::SelectDisplay(_)) {
                // Starting a display switch pauses new input on the active target session.
                self.paused[1] = true;
            }
        }
    }

    #[test]
    fn grabbed_events_process_in_arrival_order_and_flush_keys_before_operator_actions() {
        // Action first, then remote keys: the switch starts before the keys are dispatched, so
        // the paused session receives only the key release (never the key-down).
        let mut sink = FakeGrabbedSink::new();
        dispatch_grabbed_events(
            vec![
                GrabbedEvent::OperatorAction(OperatorHotkeyAction::SelectDisplay(1)),
                grabbed_key(0x1E, 0x41, true),
                grabbed_key(0x1E, 0x41, false),
            ],
            &mut sink,
        );
        assert_eq!(
            sink.action_log,
            vec![OperatorHotkeyAction::SelectDisplay(1)]
        );
        assert_eq!(
            sink.timeline,
            vec!["action:SelectDisplay(1)", "session1:key_41_up"]
        );
        assert_eq!(
            sink.delivered,
            vec![vec![InputEvent::KeyboardKey {
                scancode: 0x1E,
                vk_code: 0x41,
                pressed: false,
                is_extended: false,
            }]]
        );

        // Keys recorded before the action are flushed first; keys after it are flushed last.
        let mut sink = FakeGrabbedSink::new();
        dispatch_grabbed_events(
            vec![
                grabbed_key(0x1E, 0x41, true),
                GrabbedEvent::OperatorAction(OperatorHotkeyAction::ToggleBroadcastAll),
                grabbed_key(0x1E, 0x41, false),
            ],
            &mut sink,
        );
        assert_eq!(
            sink.timeline,
            vec![
                "session1:key_41_down",
                "action:ToggleBroadcastAll",
                "session1:key_41_up",
            ]
        );
        assert_eq!(
            sink.delivered,
            vec![
                vec![InputEvent::KeyboardKey {
                    scancode: 0x1E,
                    vk_code: 0x41,
                    pressed: true,
                    is_extended: false,
                }],
                vec![InputEvent::KeyboardKey {
                    scancode: 0x1E,
                    vk_code: 0x41,
                    pressed: false,
                    is_extended: false,
                }],
            ]
        );
    }

    #[test]
    fn number_hotkey_display_switch_targets_focused_satellite_session_over_active_tab() {
        let a = SessionId(1);
        let b = SessionId(2);
        let c = SessionId(3);
        let mut input_targets = InputTargetState::new();
        input_targets.add_session(a);
        input_targets.add_session(b);
        input_targets.add_session(c);
        input_targets.set_active(b);
        let sessions = [a, b, c];

        // Main window focused with tab B active.
        assert_eq!(
            display_switch_target_index(&input_targets, &sessions),
            Some(1)
        );

        // Satellite window C owns OS focus even though tab B remains the active main tab.
        input_targets.on_satellite_focus(c, 20, true);
        assert_eq!(input_targets.active(), Some(b));
        assert_eq!(
            display_switch_target_index(&input_targets, &sessions),
            Some(2)
        );

        // Returning focus to the main window restores the active tab target.
        input_targets.on_satellite_focus(c, 20, false);
        input_targets.on_main_focus(true);
        assert_eq!(
            display_switch_target_index(&input_targets, &sessions),
            Some(1)
        );
    }

    #[test]
    fn power_control_messages_skip_sessions_paused_by_display_switch() {
        let states = [
            SessionConnectionState::Connected,
            SessionConnectionState::Connected,
            SessionConnectionState::Connected,
            SessionConnectionState::Failed,
        ];
        let ids = [SessionId(1), SessionId(2), SessionId(3), SessionId(4)];
        let paused = [false, true, false, false];

        // Broadcast power commands skip paused and failed sessions while reaching connected,
        // unpaused targets.
        let broadcasts =
            target_control_indices(&states, InputRoute::Broadcast, &ids, true, |idx| {
                paused[idx]
            });
        assert_eq!(broadcasts, vec![0, 2]);
        let unpaused = target_control_indices(&states, InputRoute::Broadcast, &ids, false, |idx| {
            paused[idx]
        });
        assert_eq!(unpaused, vec![0, 1, 2]);

        // A focused single target is skipped while its display switch is pending.
        assert_eq!(
            target_control_indices(&states, InputRoute::Single(ids[1]), &ids, true, |idx| {
                paused[idx]
            }),
            Vec::<usize>::new()
        );
        assert_eq!(
            target_control_indices(&states, InputRoute::Single(ids[2]), &ids, true, |idx| {
                paused[idx]
            }),
            vec![2]
        );

        // Unknown focus pauses every target.
        assert!(
            target_control_indices(&states, InputRoute::Paused, &ids, true, |idx| paused[idx])
                .is_empty()
        );
    }

    #[cfg(windows)]
    #[test]
    fn satellite_sync_failure_restores_rollback_binding_sinks_and_keyframe_target() {
        use crate::decode::{RgbaFrameSink, RgbaFrameView};
        use crate::satellite_win::{
            SatelliteDisplaySpec, SatelliteWindowManager, synthetic_monitor,
        };
        use std::sync::mpsc;

        struct RollbackBackend {
            manager: SatelliteWindowManager,
        }

        impl SatelliteSyncBackend for RollbackBackend {
            fn displays_to_replace_or_remove(
                &self,
                displays: &[DisplayDescriptor],
                mapping_report: Option<&DisplayMappingReport>,
                track_displays: &[(u16, u32, u64)],
            ) -> Vec<u32> {
                SatelliteWindowManager::displays_to_replace_or_remove(
                    &self.manager,
                    displays,
                    mapping_report,
                    |display_id| track_binding_for_display(track_displays, display_id),
                )
            }

            fn sync_topology(
                &mut self,
                displays: &[DisplayDescriptor],
                _mapping_report: Option<&DisplayMappingReport>,
                track_displays: &[(u16, u32, u64)],
            ) -> Result<(), String> {
                let display = displays
                    .iter()
                    .find(|display| display.display_id == 10)
                    .expect("display 10 in topology");
                let previous_binding = self
                    .manager
                    .window_track_bindings()
                    .into_iter()
                    .find_map(|(track_id, display_id, track_generation)| {
                        (display_id == 10).then_some((track_id, track_generation))
                    })
                    .expect("initial binding for display 10");
                let rebound_binding = track_binding_for_display(track_displays, 10);
                assert_ne!(previous_binding, rebound_binding);
                // Mirror the real sync: display 10 reuses its window and goes A -> B.
                self.manager
                    .test_open_or_update_window_on(
                        SatelliteDisplaySpec::from_descriptor(
                            display,
                            rebound_binding.0,
                            rebound_binding.1,
                        ),
                        synthetic_monitor(),
                        false,
                    )
                    .expect("rebind display 10 to target binding");
                // Display 20 fails to open; the real manager restores display 10 to A.
                self.manager
                    .test_restore_rebound_window(10, previous_binding);
                Err("display 20 failed to open".into())
            }

            fn make_frame_sink(&self, display_id: u32) -> Option<RgbaFrameSink> {
                self.manager.make_frame_sink(display_id)
            }

            fn window_track_bindings(
                &self,
                _requested: &[(u16, u32, u64)],
            ) -> Vec<(u16, u32, u64)> {
                self.manager.window_track_bindings()
            }

            fn drain_keyframe_requests(&mut self) -> Vec<(u16, u32, u64)> {
                self.manager.drain_keyframe_requests()
            }
        }

        let (tx, _rx) = mpsc::channel();
        let mut backend = RollbackBackend {
            manager: SatelliteWindowManager::new(tx),
        };
        backend.manager.test_insert_window(
            SatelliteDisplaySpec {
                display_id: 10,
                track_id: 7,
                track_generation: 3,
                name: "DISPLAY10".into(),
                width: 1,
                height: 1,
                refresh_hz: 60,
            },
            synthetic_monitor(),
            5,
            0,
        );
        let display = |display_id: u32| DisplayDescriptor {
            display_id,
            name: format!("DISPLAY{display_id}"),
            gpu_adapter_name: "test".into(),
            is_primary: display_id == 10,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x: 0,
            desktop_y: 0,
            width: 1,
            height: 1,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        };
        let displays = vec![display(10), display(20)];
        let target_track_displays = [(8u16, 10u32), (2u16, 20u32)];
        let target_bindings = [(8u16, 10u32, 1u64), (2u16, 20u32, 1u64)];
        let mut sink_calls: Vec<(u16, bool)> = Vec::new();
        let mut track7_sink: Option<RgbaFrameSink> = None;
        let mut keyframes = Vec::new();
        let report = sync_satellite_windows_with_report(
            &mut backend,
            &displays,
            None,
            &target_bindings,
            None,
            &BTreeSet::new(),
            |track_id, sink| {
                sink_calls.push((track_id, sink.is_some()));
                if track_id == 7 {
                    track7_sink = sink;
                }
            },
            |track_id| keyframes.push(track_id),
        );
        assert_eq!(report.result, Err("display 20 failed to open".into()));
        assert_eq!(report.actual_bindings, vec![(7, 10, 3)]);
        assert_eq!(
            keyframes,
            vec![7],
            "rollback must request the keyframe for the surviving track 7 binding, never target track 8"
        );
        assert_eq!(
            sink_calls,
            vec![(8, false), (2, false), (7, true), (8, false)],
            "target track 8 stays unwired, surviving track 7 gets its sink, and absent display 20 clears track 2"
        );

        // UI caches adopt the actual rollback binding, so the next frame compares A against the
        // desired B and forces another resync instead of trusting the failed target cache.
        let mut cached_displays = target_track_displays.to_vec();
        let mut cached_bindings = target_bindings.to_vec();
        commit_satellite_sync_cache(
            &report.result,
            &target_track_displays,
            &target_bindings,
            &report.actual_bindings,
            &mut cached_displays,
            &mut cached_bindings,
        );
        assert_eq!(cached_displays, vec![(7, 10)]);
        assert_eq!(cached_bindings, vec![(7, 10, 3)]);
        assert!(satellite_track_displays_changed(
            &cached_displays,
            &target_track_displays
        ));
        assert!(satellite_track_bindings_changed(
            &cached_bindings,
            &target_bindings
        ));

        // The sink attached to track 7 only accepts pixels produced by track 7; a miswired
        // rollback sink receiving track 8 pixels must drop them instead of presenting them.
        let sink = track7_sink.expect("surviving track 7 sink");
        let view = |track_id: u16| RgbaFrameView {
            track_id,
            frame_id: 1,
            capture_pts_us: 500,
            width: 1,
            height: 1,
            rgba: &[0, 0, 0, 255],
        };
        sink(view(8));
        assert_eq!(
            backend.manager.test_latest_frame(10),
            None,
            "pixels from target track 8 must not enter the rollback-bound track 7 window"
        );
        sink(view(7));
        let active_generation = backend
            .manager
            .window_generation(10)
            .expect("rollback window generation");
        assert_eq!(
            backend.manager.test_latest_frame(10),
            Some((active_generation, 7, 3)),
            "the surviving sink accepts only frames tagged with the rollback binding"
        );
    }

    #[test]
    fn failed_sync_with_actual_equal_to_requested_forces_binding_resync() {
        let target_displays = [(7u16, 10u32), (2u16, 20u32)];
        let target_bindings = [(7u16, 10u32, 3u64), (2u16, 20u32, 1u64)];
        let actual_bindings = [(2u16, 20u32, 1u64), (7u16, 10u32, 3u64)];
        let mut cached_displays = Vec::new();
        let mut cached_bindings = Vec::new();
        let result: Result<(), String> = Err("transient sync failure".into());
        commit_satellite_sync_cache(
            &result,
            &target_displays,
            &target_bindings,
            &actual_bindings,
            &mut cached_displays,
            &mut cached_bindings,
        );
        assert_eq!(cached_displays, vec![(2, 20), (7, 10)]);
        assert!(
            cached_bindings.is_empty(),
            "an error with no observed rollback must not cache a clean binding set"
        );
        assert!(satellite_track_bindings_changed(
            &cached_bindings,
            &target_bindings
        ));
    }

    #[test]
    fn satellite_gate_records_dispatch_and_releases_same_tick_none_ready_none() {
        let key_down = InputEvent::KeyboardKey {
            scancode: 0x1E,
            vk_code: 0x41,
            pressed: true,
            is_extended: false,
        };
        let mut gate: Option<(u32, u64)> = None;
        let mut held = HeldInputTracker::new();

        // The frame starts with no ready gate (never focused), then focus moves to a ready
        // satellite and a global key-down is dispatched in the same tick.
        record_ready_input_dispatch(&mut gate, None);
        assert_eq!(gate, None);
        record_ready_input_dispatch(&mut gate, Some((20, 7)));
        held.observe_batch(&[key_down]);
        assert_eq!(gate, Some((20, 7)));
        assert!(!held.is_empty());
        assert!(satellite_gate_pre_sync_release_needed(
            gate,
            !held.is_empty()
        ));
        assert!(should_send_hold_release(false, false, !held.is_empty()));

        // A later dispatch without a ready gate must not clear the recorded generation before
        // the end-of-frame comparison.
        record_ready_input_dispatch(&mut gate, None);
        assert_eq!(gate, Some((20, 7)));

        // The window is replaced in the same tick: the held input is released immediately and
        // the frame-end sample (now None) still observes the invalidated ready generation.
        let release_batch = held.release_all();
        assert!(release_batch.iter().any(|event| matches!(
            event,
            InputEvent::KeyboardKey {
                scancode: 0x1E,
                vk_code: 0x41,
                pressed: false,
                is_extended: false,
            }
        )));
        assert_eq!(release_batch.last(), Some(&InputEvent::ReleaseAllKeys));
        assert!(held.is_empty());
        assert!(gate_release_after_frame(&mut gate, None));
        assert_eq!(gate, None);

        // While the gate stays closed, release checks are idempotent and silent when nothing is
        // held; a frame that is unready from start to finish triggers no release.
        assert!(!satellite_gate_pre_sync_release_needed(
            gate,
            !held.is_empty()
        ));
        assert!(!should_send_hold_release(false, false, !held.is_empty()));
        assert!(!gate_release_after_frame(&mut gate, None));
    }

    #[test]
    fn auto_sync_clipboard_pauses_while_focused_satellite_is_unready() {
        let a = SessionId(1);
        let b = SessionId(2);
        let c = SessionId(3);
        let mut targets = InputTargetState::new();
        targets.add_session(a);
        targets.add_session(b);
        targets.add_session(c);
        targets.set_active(b);
        targets.on_satellite_focus(c, 20, true);

        let unready = targets.resolve_with_ready(false, |sid, did| (sid, did) != (c, 20));
        assert_eq!(unready, InputRoute::Paused);
        assert_eq!(
            auto_clipboard_dispatch_scope(unready),
            None,
            "local clipboard auto-sync must not broadcast while the focused satellite is unready"
        );
        let unready_broadcast = targets.resolve_with_ready(true, |sid, did| (sid, did) != (c, 20));
        assert_eq!(unready_broadcast, InputRoute::Paused);
        assert_eq!(auto_clipboard_dispatch_scope(unready_broadcast), None);

        // Once the focused satellite is ready, AutoSync keeps its all-session scope.
        let ready = targets.resolve_with_ready(false, |sid, did| (sid, did) == (c, 20));
        assert_eq!(ready, InputRoute::Single(c));
        assert_eq!(
            auto_clipboard_dispatch_scope(ready),
            Some(ClipboardDispatchScope::All)
        );
        let ready_broadcast = targets.resolve_with_ready(true, |sid, did| (sid, did) == (c, 20));
        assert_eq!(ready_broadcast, InputRoute::Broadcast);
        assert_eq!(
            auto_clipboard_dispatch_scope(ready_broadcast),
            Some(ClipboardDispatchScope::All)
        );

        // Main-window focus never consults the satellite readiness gate.
        targets.on_satellite_focus(c, 20, false);
        targets.on_main_focus(true);
        let main = targets.resolve_with_ready(false, |_, _| false);
        assert_eq!(main, InputRoute::Single(b));
        assert_eq!(
            auto_clipboard_dispatch_scope(main),
            Some(ClipboardDispatchScope::All)
        );
    }

    #[test]
    fn satellite_upload_binding_gates_sinks_and_receipts_on_actual_window_binding() {
        let old_telemetry = SwapChainTelemetry {
            display_id: 10,
            generation: 5,
            frames_presented: 30,
            last_capture_pts_us: 900,
            ..Default::default()
        };
        // A -> B rollback: the window is actually bound to track 7 while the requested target is
        // track 8. Track 8 must not get a sink or any receipt.
        let target_b =
            satellite_upload_binding(true, Some((7, 3)), 8, 1, Some(7), Some(old_telemetry), 10);
        assert!(!target_b.attach_sink);
        assert_eq!(target_b.present_receipt, None);

        // Track 7 matches its actual binding, but the applied telemetry still belongs to the old
        // window generation while Rebind is queued: a zero-total receipt resets metrics without
        // claiming a first frame or adding to the presented history.
        let queued_rebind =
            satellite_upload_binding(true, Some((7, 3)), 7, 3, Some(8), Some(old_telemetry), 10);
        assert!(queued_rebind.attach_sink);
        assert_eq!(
            queued_rebind.present_receipt,
            Some(PresentReceipt {
                generation: 8,
                total: 0,
            })
        );
        // A matching generation receipt passes its cumulative total through unchecked.
        let applied = SwapChainTelemetry {
            display_id: 10,
            generation: 8,
            frames_presented: 2,
            last_capture_pts_us: 500,
            ..Default::default()
        };
        let matched =
            satellite_upload_binding(true, Some((7, 3)), 7, 3, Some(8), Some(applied), 10);
        assert_eq!(
            matched.present_receipt,
            Some(PresentReceipt {
                generation: 8,
                total: 2,
            })
        );
        // Missing telemetry still yields the fallback zero receipt for the bound track.
        assert_eq!(
            satellite_upload_binding(true, Some((7, 3)), 7, 3, Some(8), None, 10).present_receipt,
            Some(PresentReceipt {
                generation: 8,
                total: 0,
            })
        );
        // Closed satellites, an absent window, or a stale decoder generation never attach/report.
        let inactive = SatelliteUploadBinding {
            attach_sink: false,
            present_receipt: None,
        };
        assert_eq!(
            satellite_upload_binding(false, Some((7, 3)), 7, 3, Some(8), Some(applied), 10),
            inactive
        );
        assert_eq!(
            satellite_upload_binding(true, None, 7, 3, Some(8), Some(applied), 10),
            inactive
        );
        assert_eq!(
            satellite_upload_binding(true, Some((7, 3)), 7, 4, Some(8), Some(applied), 10),
            inactive
        );

        // Clearing a slot sink removes a previously attached sink so pixels stop reaching it.
        let slot = FrameSlot::new(None);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_for_sink = Arc::clone(&calls);
        slot.set_rgba_sink(Some(Arc::new(
            move |_view: crate::decode::RgbaFrameView<'_>| {
                calls_for_sink.fetch_add(1, Ordering::Relaxed);
            },
        )));
        let mut sink_tracks = BTreeSet::from([8u16]);
        update_satellite_slot_sink(&slot, 8, None, &mut sink_tracks);
        assert!(!sink_tracks.contains(&8));
        slot.publish_color32_with_meta(
            8,
            1,
            500,
            1,
            1,
            vec![egui::Color32::from_rgba_premultiplied(1, 2, 3, 4)],
        );
        assert_eq!(
            calls.load(Ordering::Relaxed),
            0,
            "publishing after clearing the sink must not invoke the old sink"
        );
    }

    #[test]
    fn satellite_gate_and_tracker_release_touch_hold_on_same_tick_invalidation() {
        use prismadesk_proto::TouchPhase;

        let touch_down = InputEvent::TouchPoint {
            surface_id: 20,
            pointer_id: 1,
            phase: TouchPhase::Down,
            norm_x: 0.5,
            norm_y: 0.25,
        };
        let mut gate: Option<(u32, u64)> = Some((20, 7));
        let mut held = HeldInputTracker::new();
        held.observe(&touch_down);
        assert!(!held.is_empty());
        assert_eq!(held.held_contact_count(), 1);
        assert!(satellite_gate_pre_sync_release_needed(
            gate,
            !held.is_empty()
        ));
        assert!(should_send_hold_release(false, false, !held.is_empty()));
        assert!(satellite_gate_release_required(gate, None));

        let release_batch = held.release_all();
        assert!(held.is_empty());
        assert_eq!(held.held_contact_count(), 0);
        assert!(release_batch.iter().any(|event| matches!(
            event,
            InputEvent::TouchPoint {
                surface_id: 20,
                pointer_id: 1,
                phase: TouchPhase::Cancel,
                ..
            }
        )));
        assert_eq!(release_batch.last(), Some(&InputEvent::ReleaseAllKeys));
        assert!(gate_release_after_frame(&mut gate, None));
        assert_eq!(gate, None);

        // Once the tracker is empty the same-tick checks stay silent and idempotent.
        assert!(!should_send_hold_release(false, false, !held.is_empty()));
        assert!(!satellite_gate_pre_sync_release_needed(
            gate,
            !held.is_empty()
        ));
        // A forced transition always emits a ReleaseAllKeys-terminated batch even with no hold.
        assert!(should_send_hold_release(true, false, false));
        let forced = build_modifier_release_batch();
        assert_eq!(forced.last(), Some(&InputEvent::ReleaseAllKeys));
    }

    #[test]
    fn satellite_release_events_remap_across_pending_rebind_while_presses_are_dropped() {
        use prismadesk_proto::{MouseButton, TouchPhase};

        let key_up = InputEvent::KeyboardKey {
            scancode: 0x1E,
            vk_code: 0x41,
            pressed: false,
            is_extended: false,
        };
        let key_down = InputEvent::KeyboardKey {
            scancode: 0x1E,
            vk_code: 0x41,
            pressed: true,
            is_extended: false,
        };
        let touch_cancel = InputEvent::TouchPoint {
            surface_id: 10,
            pointer_id: 1,
            phase: TouchPhase::Cancel,
            norm_x: 0.5,
            norm_y: 0.5,
        };
        let stylus_up = InputEvent::StylusPen {
            surface_id: 10,
            phase: TouchPhase::Up,
            norm_x: 0.5,
            norm_y: 0.5,
            pressure: 0.0,
            tilt_x: 0.0,
            tilt_y: 0.0,
            barrel_button: false,
            eraser: false,
        };
        let mouse_down = InputEvent::MouseButton {
            surface_id: 10,
            button: MouseButton::Left,
            pressed: true,
        };

        // Pending Rebind: requested generation 9, window events still carry applied generation 8.
        assert_eq!(
            classify_satellite_input_event(Some(9), Some(4), 8, 4, is_release_event(&key_up)),
            SatelliteInputAcceptance::ReleaseFromPreviousGeneration
        );
        assert_eq!(
            classify_satellite_input_event(Some(9), Some(4), 8, 4, is_release_event(&touch_cancel)),
            SatelliteInputAcceptance::ReleaseFromPreviousGeneration
        );
        assert_eq!(
            classify_satellite_input_event(Some(9), Some(4), 8, 4, is_release_event(&stylus_up)),
            SatelliteInputAcceptance::ReleaseFromPreviousGeneration
        );
        assert_eq!(
            classify_satellite_input_event(Some(9), Some(4), 8, 4, is_release_event(&key_down)),
            SatelliteInputAcceptance::Drop
        );
        assert_eq!(
            classify_satellite_input_event(Some(9), Some(4), 8, 4, is_release_event(&mouse_down)),
            SatelliteInputAcceptance::Drop
        );
        // A different window lifecycle drops even a release.
        assert_eq!(
            classify_satellite_input_event(Some(9), Some(5), 8, 4, is_release_event(&key_up)),
            SatelliteInputAcceptance::Drop
        );
        // A matching generation participates in normal readiness gating for presses and releases.
        assert_eq!(
            classify_satellite_input_event(Some(9), Some(4), 9, 4, is_release_event(&key_down)),
            SatelliteInputAcceptance::ReadyGeneration
        );
        assert_eq!(
            classify_satellite_input_event(Some(9), Some(4), 9, 4, is_release_event(&key_up)),
            SatelliteInputAcceptance::ReadyGeneration
        );

        // The not-ready path routes a remapped release only to the focused session, while a
        // press remains paused.
        let mut targets = InputTargetState::new();
        let session = SessionId(1);
        targets.add_session(session);
        targets.set_active(session);
        targets.on_satellite_focus(session, 10, true);
        assert_eq!(
            targets.resolve_satellite_input_ready(session, 10, &key_up, true, false),
            InputRoute::Single(session)
        );
        assert_eq!(
            targets.resolve_satellite_input_ready(session, 10, &touch_cancel, true, false),
            InputRoute::Single(session)
        );
        assert_eq!(
            targets.resolve_satellite_input_ready(session, 10, &key_down, true, false),
            InputRoute::Paused
        );
    }

    #[cfg(windows)]
    #[test]
    fn satellite_rollback_replays_cached_frame_skips_keyframe_and_gates_upload_on_actual_binding() {
        use crate::decode::RgbaFrameSink;
        use crate::satellite_win::{
            SatelliteDisplaySpec, SatelliteWindowManager, synthetic_monitor,
        };
        use crate::viewer::EncodedChunk;
        use crate::viewer::connection_recovery::ConnectionPhase;
        use crate::viewer::track_metrics::test_sink;
        use bytes::Bytes;
        use prismadesk_proto::{ChromaFormat, VideoCodec};
        use std::sync::mpsc;

        struct RollbackBackend {
            manager: SatelliteWindowManager,
        }
        impl SatelliteSyncBackend for RollbackBackend {
            fn displays_to_replace_or_remove(
                &self,
                displays: &[DisplayDescriptor],
                mapping_report: Option<&DisplayMappingReport>,
                track_displays: &[(u16, u32, u64)],
            ) -> Vec<u32> {
                SatelliteWindowManager::displays_to_replace_or_remove(
                    &self.manager,
                    displays,
                    mapping_report,
                    |display_id| track_binding_for_display(track_displays, display_id),
                )
            }
            fn sync_topology(
                &mut self,
                displays: &[DisplayDescriptor],
                _mapping_report: Option<&DisplayMappingReport>,
                track_displays: &[(u16, u32, u64)],
            ) -> Result<(), String> {
                let display = displays
                    .iter()
                    .find(|display| display.display_id == 10)
                    .expect("display 10 in topology");
                let previous_binding = self
                    .manager
                    .window_track_bindings()
                    .into_iter()
                    .find_map(|(track_id, display_id, track_generation)| {
                        (display_id == 10).then_some((track_id, track_generation))
                    })
                    .expect("initial binding for display 10");
                let rebound_binding = track_binding_for_display(track_displays, 10);
                assert_ne!(previous_binding, rebound_binding);
                self.manager
                    .test_open_or_update_window_on(
                        SatelliteDisplaySpec::from_descriptor(
                            display,
                            rebound_binding.0,
                            rebound_binding.1,
                        ),
                        synthetic_monitor(),
                        false,
                    )
                    .expect("rebind display 10 to target binding");
                self.manager
                    .test_restore_rebound_window(10, previous_binding);
                Err("display 20 failed to open".into())
            }
            fn make_frame_sink(&self, display_id: u32) -> Option<RgbaFrameSink> {
                self.manager.make_frame_sink(display_id)
            }
            fn window_track_bindings(
                &self,
                _requested: &[(u16, u32, u64)],
            ) -> Vec<(u16, u32, u64)> {
                self.manager.window_track_bindings()
            }
            fn drain_keyframe_requests(&mut self) -> Vec<(u16, u32, u64)> {
                self.manager.drain_keyframe_requests()
            }
        }

        let (tx, _rx) = mpsc::channel();
        let mut manager = SatelliteWindowManager::new(tx);
        manager.test_insert_window(
            SatelliteDisplaySpec {
                display_id: 10,
                track_id: 7,
                track_generation: 3,
                name: "DISPLAY10".into(),
                width: 1,
                height: 1,
                refresh_hz: 60,
            },
            synthetic_monitor(),
            5,
            1,
        );
        // Retain one presented frame for track 7 so the rollback can replay it.
        assert!(manager.test_push_frame(10, 1, 1, 500));
        let mut backend = RollbackBackend { manager };
        let display = |display_id: u32| DisplayDescriptor {
            display_id,
            name: format!("DISPLAY{display_id}"),
            gpu_adapter_name: "test".into(),
            is_primary: display_id == 10,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x: 0,
            desktop_y: 0,
            width: 1,
            height: 1,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        };
        let displays = vec![display(10), display(20)];
        let target_bindings = [(8u16, 10u32, 1u64), (2, 20, 1)];
        let previous_sink_tracks = BTreeSet::from([7u16, 9]);
        let mut sink_calls = Vec::new();
        let mut keyframes = Vec::new();
        let report = sync_satellite_windows_with_report(
            &mut backend,
            &displays,
            None,
            &target_bindings,
            None,
            &previous_sink_tracks,
            |track_id, sink| sink_calls.push((track_id, sink.is_some())),
            |track_id| keyframes.push(track_id),
        );
        assert_eq!(report.result, Err("display 20 failed to open".into()));
        assert_eq!(report.actual_bindings, vec![(7, 10, 3)]);
        assert!(
            keyframes.is_empty(),
            "the rollback replayed track 7's cached frame: the stale request for target track 8 and any request for track 7 must be skipped"
        );
        let requested_generation = backend
            .manager
            .window_generation(10)
            .expect("rollback requested generation");
        assert_ne!(requested_generation, 5);
        assert_eq!(
            backend.manager.window_track_binding(10),
            Some((7, 3)),
            "the actual manager binding follows the rollback immediately"
        );
        assert_eq!(
            backend.manager.test_latest_frame(10),
            Some((requested_generation, 7, 3)),
            "the cached frame is replayed under the rollback generation and binding"
        );
        assert!(backend.manager.make_frame_sink_for(10, 8, 1).is_none());
        assert!(backend.manager.make_frame_sink_for(10, 7, 3).is_some());
        assert!(backend.manager.make_frame_sink_for(10, 7, 1).is_none());
        assert_eq!(
            sink_calls,
            vec![(8, false), (2, false), (7, true), (8, false), (9, false)],
            "rollback rewires the surviving track and clears target track 8 and disappeared track 9"
        );

        // Metrics for target track 8 and source track 7: the old applied telemetry (generation 5,
        // frames_presented=1) must not count as a present for either track.
        let sink = test_sink();
        for track_id in [7u16, 8] {
            sink.push_chunk(
                EncodedChunk {
                    track_id,
                    frame_id: 1,
                    bitstream: Bytes::from_static(&[0]),
                    aux_chroma_bitstream: None,
                    width: 640,
                    height: 480,
                    is_keyframe: true,
                    is_intra_refresh: false,
                    codec: VideoCodec::Hevc,
                    chroma: ChromaFormat::Yuv420,
                },
                100,
            );
        }
        let generation = sink.track_generation(7).expect("track 7 generation");
        assert_ne!(generation, 0);
        let target_generation = sink.track_generation(8).expect("track 8 generation");
        assert_ne!(target_generation, 0);
        let base = Instant::now();
        let mut recovery = RecoveryState::new("lan".into(), base);
        recovery.authenticating(base);
        recovery.authenticated(base);
        assert_eq!(recovery.phase(), ConnectionPhase::AwaitingFirstFrame);

        let target_upload = satellite_upload_binding(
            true,
            Some((7, 3)),
            8,
            1,
            Some(requested_generation),
            backend.manager.telemetry(10),
            10,
        );
        assert!(!target_upload.attach_sink);
        assert_eq!(target_upload.present_receipt, None);
        assert!(!apply_track_output_state(
            &sink,
            &mut recovery,
            8,
            target_generation,
            false,
            target_upload.present_receipt,
            base,
        ));
        assert_eq!(recovery.phase(), ConnectionPhase::AwaitingFirstFrame);
        let target_metrics = sink
            .track_metrics_at(8, base)
            .expect("target track metrics");
        assert_eq!(target_metrics.presented_history_total, 0);
        assert_eq!(target_metrics.presented.total, 0);
        assert!(!target_metrics.has_present_receipt);

        let source_old = satellite_upload_binding(
            true,
            Some((7, 3)),
            7,
            3,
            Some(requested_generation),
            backend.manager.telemetry(10),
            10,
        );
        assert!(source_old.attach_sink);
        assert_eq!(
            source_old.present_receipt,
            Some(PresentReceipt {
                generation: requested_generation,
                total: 0,
            }),
            "old-generation telemetry becomes a zero receipt for the requested generation"
        );
        assert!(!apply_track_output_state(
            &sink,
            &mut recovery,
            7,
            generation,
            true,
            source_old.present_receipt,
            base,
        ));
        assert_eq!(recovery.phase(), ConnectionPhase::AwaitingFirstFrame);
        let source_metrics = sink
            .track_metrics_at(7, base)
            .expect("source track metrics");
        assert_eq!(source_metrics.presented_history_total, 0);
        assert_eq!(source_metrics.presented.total, 0);
        assert!(source_metrics.awaiting_present_receipt());

        // The window thread applies the rollback Rebind: receipts restart at zero for the
        // requested generation and the replayed track 7 frame survives the reset.
        backend.manager.test_drain_window_commands(10);
        let reset_telemetry = backend.manager.telemetry(10).expect("reset telemetry");
        assert_eq!(
            (reset_telemetry.generation, reset_telemetry.frames_presented),
            (requested_generation, 0)
        );
        assert_eq!(
            backend.manager.test_latest_frame(10),
            Some((requested_generation, 7, 3))
        );
        let subscribed_a = [(7u16, 10u32, 3u64)];
        let watermark_a = Some(SatelliteInputWatermark {
            track_id: 7,
            track_generation: 3,
            first_frame_pts_us: 0,
        });
        assert!(
            !satellite_input_ready_from(
                &subscribed_a,
                &[10],
                watermark_a,
                backend.manager.telemetry(10),
                10,
                Some(requested_generation),
                backend.manager.window_track_binding(10),
                requested_generation,
            ),
            "track 7 input stays closed until a frame of the requested generation presents"
        );

        // Once track 7's replayed frame presents in the requested generation, track 7 opens its
        // gate while track 8 remains closed because the window is actually bound to track 7.
        backend
            .manager
            .test_record_present(10, requested_generation, 500);
        assert!(satellite_input_ready_from(
            &subscribed_a,
            &[10],
            watermark_a,
            backend.manager.telemetry(10),
            10,
            Some(requested_generation),
            backend.manager.window_track_binding(10),
            requested_generation,
        ));
        let subscribed_b = [(8u16, 10u32, 1u64)];
        let watermark_b = Some(SatelliteInputWatermark {
            track_id: 8,
            track_generation: 1,
            first_frame_pts_us: 0,
        });
        assert!(
            !satellite_input_ready_from(
                &subscribed_b,
                &[10],
                watermark_b,
                backend.manager.telemetry(10),
                10,
                Some(requested_generation),
                backend.manager.window_track_binding(10),
                requested_generation,
            ),
            "the window's actual track 7 binding must keep track 8's input gate closed even with PTS 0 and a presented frame"
        );
        let source_presented = satellite_upload_binding(
            true,
            Some((7, 3)),
            7,
            3,
            Some(requested_generation),
            backend.manager.telemetry(10),
            10,
        );
        assert_eq!(
            source_presented.present_receipt,
            Some(PresentReceipt {
                generation: requested_generation,
                total: 1,
            })
        );
        let presented_at = base + Duration::from_millis(16);
        assert!(apply_track_output_state(
            &sink,
            &mut recovery,
            7,
            generation,
            true,
            source_presented.present_receipt,
            presented_at,
        ));
        assert_eq!(recovery.phase(), ConnectionPhase::Displaying);
        let presented_metrics = sink
            .track_metrics_at(7, presented_at)
            .expect("presented source metrics");
        assert!(presented_metrics.has_present_receipt);
        assert_eq!(presented_metrics.presented.total, 1);
        assert_eq!(presented_metrics.presented_history_total, 1);
        let target_after = satellite_upload_binding(
            true,
            Some((7, 3)),
            8,
            1,
            Some(requested_generation),
            backend.manager.telemetry(10),
            10,
        );
        assert!(!target_after.attach_sink);
        assert_eq!(target_after.present_receipt, None);
        assert!(!apply_track_output_state(
            &sink,
            &mut recovery,
            8,
            target_generation,
            false,
            target_after.present_receipt,
            presented_at,
        ));
        let target_after_metrics = sink
            .track_metrics_at(8, presented_at)
            .expect("target metrics after source present");
        assert_eq!(target_after_metrics.presented_history_total, 0);
        assert!(!target_after_metrics.has_present_receipt);
    }

    #[test]
    fn stale_track_generation_output_state_does_not_advance_recovery() {
        use crate::viewer::EncodedChunk;
        use crate::viewer::track_metrics::test_sink;
        use bytes::Bytes;
        use prismadesk_proto::{ChromaFormat, VideoCodec};

        let sink = test_sink();
        let chunk = |frame_id: u32| EncodedChunk {
            track_id: 7,
            frame_id,
            bitstream: Bytes::from_static(&[0]),
            aux_chroma_bitstream: None,
            width: 640,
            height: 480,
            is_keyframe: true,
            is_intra_refresh: false,
            codec: VideoCodec::Hevc,
            chroma: ChromaFormat::Yuv420,
        };
        sink.push_chunk(chunk(1), 100);
        let sampled_generation = sink.track_generation(7).expect("sampled generation");
        assert_ne!(sampled_generation, 0);

        // The slot is rebuilt between the UI sampling its metadata and committing output state.
        assert!(sink.reset_track(7));
        sink.push_chunk(chunk(2), 200);
        let rebuilt_generation = sink.track_generation(7).expect("rebuilt generation");
        assert_ne!(rebuilt_generation, sampled_generation);

        let base = Instant::now();
        let mut recovery = RecoveryState::new("lan".into(), base);
        recovery.authenticating(base);
        recovery.authenticated(base);
        assert_eq!(recovery.phase(), ConnectionPhase::AwaitingFirstFrame);
        let receipt = Some(PresentReceipt {
            generation: 1,
            total: 1,
        });
        let stale_at = base + Duration::from_millis(16);
        assert!(
            !apply_track_output_state(
                &sink,
                &mut recovery,
                7,
                sampled_generation,
                true,
                receipt,
                stale_at,
            ),
            "a stale sampled generation must not commit output state"
        );
        assert_eq!(
            recovery.phase(),
            ConnectionPhase::AwaitingFirstFrame,
            "a stale generation must never advance first-frame recovery"
        );
        let stale_metrics = sink.track_metrics_at(7, stale_at).expect("rebuilt metrics");
        assert_eq!(stale_metrics.presented.total, 0);
        assert_eq!(stale_metrics.presented_history_total, 0);
        assert!(!stale_metrics.has_present_receipt);

        // The rebuilt slot's own generation commits normally.
        let fresh_at = base + Duration::from_millis(32);
        assert!(apply_track_output_state(
            &sink,
            &mut recovery,
            7,
            rebuilt_generation,
            true,
            receipt,
            fresh_at,
        ));
        assert_eq!(recovery.phase(), ConnectionPhase::Displaying);
        let fresh_metrics = sink.track_metrics_at(7, fresh_at).expect("fresh metrics");
        assert_eq!(fresh_metrics.presented.total, 1);
        assert_eq!(fresh_metrics.presented_history_total, 1);
        assert!(fresh_metrics.has_present_receipt);
    }

    /// Polls `condition` until it holds or `timeout` elapses.
    #[cfg(windows)]
    async fn wait_until_within(
        timeout: Duration,
        label: &str,
        mut condition: impl FnMut() -> bool,
    ) {
        let deadline = Instant::now() + timeout;
        loop {
            if condition() {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {label}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Creates a multi-track sink whose spawner yields a fresh `FrameSlot` per track and keeps
    /// every slot so tests can publish decoded frames through the real session callbacks.
    #[cfg(windows)]
    fn takeover_test_tracks() -> (
        Arc<MultiTrackSink>,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<Mutex<Vec<Arc<FrameSlot>>>>,
    ) {
        use crate::viewer::{EncodedChunk, TrackFrameSender};
        use std::sync::atomic::AtomicUsize;

        let spawns = Arc::new(AtomicUsize::new(0));
        let spawn_counter = Arc::clone(&spawns);
        let slots: Arc<Mutex<Vec<Arc<FrameSlot>>>> = Arc::new(Mutex::new(Vec::new()));
        let slot_sink = Arc::clone(&slots);
        let tracks = MultiTrackSink::with_spawner(Arc::new(move |_track_id| {
            spawn_counter.fetch_add(1, Ordering::SeqCst);
            let slot = FrameSlot::new(None);
            slot_sink.lock().push(Arc::clone(&slot));
            let (tx, _rx) = std_mpsc::channel::<EncodedChunk>();
            (TrackFrameSender::unbounded(tx), slot, None)
        }));
        (tracks, spawns, slots)
    }

    /// Builds a `Viewer` around an established loopback session and its real callbacks.
    #[cfg(windows)]
    #[allow(clippy::too_many_arguments)]
    fn test_viewer_for(
        route: Route,
        session: Arc<prismadesk_client_core::ClientSession>,
        tracks: Arc<MultiTrackSink>,
        events: Arc<Mutex<Vec<UiEvent>>>,
        clipboard_inbox: Arc<Mutex<std::collections::VecDeque<ClipboardPayload>>>,
        audio_rx: std_mpsc::Receiver<prismadesk_proto::AudioPacket>,
        audio_packets_received: Arc<std::sync::atomic::AtomicU64>,
        audio_packets_dropped: Arc<std::sync::atomic::AtomicU64>,
        audio_last_pts_us: Arc<std::sync::atomic::AtomicU64>,
    ) -> Viewer {
        let retry_request = ConnectRequest {
            route: route.clone(),
            password: "pw".into(),
            label: "host".into(),
            pinned_host_pubkey: None,
            known_lan_platform: None,
        };
        let recovery_key = RecoveryKey::new(&route, 1);
        let remote = crate::viewer::test_viewer_session(
            session,
            tracks,
            RemoteCursorSlot::new(None),
            events,
            clipboard_inbox,
            audio_rx,
            audio_packets_received,
            audio_packets_dropped,
            audio_last_pts_us,
            retry_request,
        );
        let layout_mode = MonitorLayoutMode::SingleDisplay(10);
        let (sat_tx, sat_rx) = std_mpsc::channel();
        Viewer {
            session_id: SessionId(1),
            recovery_key,
            remote,
            cursor_texture: None,
            hw_cursor_cache: cursor_cache::CursorShapeFifo::default(),
            label: "host".into(),
            route: route.describe(),
            track_textures: BTreeMap::new(),
            #[cfg(target_os = "macos")]
            track_gpu_frames: BTreeMap::new(),
            track_bindings: BTreeMap::new(),
            track_sizes: BTreeMap::new(),
            track_rects: BTreeMap::new(),
            layout_mode,
            display_switch: display_switch::DisplaySwitchState::new(selection_from_layout(
                layout_mode,
            )),
            scale_mode: ScaleMode::FitWindow,
            captured: false,
            pointer: PointerTracker::default(),
            held_inputs: HeldInputTracker::new(),
            audio_player: Arc::new(AudioPlayer::spawn_headless(AvSyncClock::new())),
            satellites: SatelliteWindowManager::new(sat_tx),
            satellites_rx: sat_rx,
            satellites_open: true,
            satellites_user_closed: false,
            satellite_pointers: BTreeMap::new(),
            satellite_focus_seen: BTreeMap::new(),
            satellite_track_displays: Vec::new(),
            satellite_track_bindings: Vec::new(),
            satellite_closed_displays: BTreeSet::new(),
            root_projected_display: None,
            satellite_pin_bars: BTreeMap::new(),
            satellite_pin_bar_rects: BTreeMap::new(),
            satellite_image_rects: BTreeMap::new(),
            satellite_input_watermarks: BTreeMap::new(),
            satellite_input_gate: None,
            satellite_pointer_down: BTreeSet::new(),
            main_viewport_inner_origin: None,
            satellite_viewport_origins: BTreeMap::new(),
            global_surface_rects: BTreeMap::new(),
            satellite_sync_backoff: SatelliteSyncBackoff::default(),
            satellite_sink_tracks: BTreeSet::new(),
            last_cursor_key_sent: None,
            surface_id: 10,
            last_topology_display_ids: vec![10],
            privacy_mode_active: false,
            privacy: PrivacyModeState::default(),
            audio_enabled: false,
            clipboard_policy: ClipboardPolicy::Bidirectional,
            allow_next_clipboard_pull: false,
            last_clipboard_chars: None,
            clipboard_tracker: SessionClipboardTracker::default(),
            track_error_reset_at: BTreeMap::new(),
            pending_auto_launch_projection: false,
        }
    }

    /// Real loopback session wired through `build_callbacks` into a test `Viewer`.
    #[cfg(windows)]
    struct TakeoverTestRig {
        viewer: Viewer,
        session: Arc<prismadesk_client_core::ClientSession>,
        host_tx: Arc<prismadesk_net::HybridSessionTransport>,
        tracks: Arc<MultiTrackSink>,
        spawns: Arc<std::sync::atomic::AtomicUsize>,
        slots: Arc<Mutex<Vec<Arc<FrameSlot>>>>,
        events: Arc<Mutex<Vec<UiEvent>>>,
    }

    /// Establishes a real `ClientSession` over in-process loopback UDP with the same callback
    /// wiring the desktop app uses (`build_callbacks`) and wraps it in a test `Viewer`.
    #[cfg(windows)]
    async fn established_takeover_rig() -> TakeoverTestRig {
        use crate::viewer::build_callbacks;
        use prismadesk_client_core::{
            ClientCodecCapabilitiesSpec, ClientSession, SeamlessStateStore,
        };
        use prismadesk_net::{HybridSessionTransport, InboundMediaEvent, SessionCipher};
        use prismadesk_proto::{DisplayTopology, NatType, SessionViewMode};
        use std::collections::VecDeque;
        use std::net::SocketAddr;
        use std::sync::atomic::AtomicU64;

        let (tracks, spawns, slots) = takeover_test_tracks();
        let events: Arc<Mutex<Vec<UiEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let clipboard_inbox = Arc::new(Mutex::new(VecDeque::new()));
        let (audio_tx, audio_rx) = std_mpsc::sync_channel(4);
        let audio_packets_received = Arc::new(AtomicU64::new(0));
        let audio_packets_dropped = Arc::new(AtomicU64::new(0));
        let audio_last_pts_us = Arc::new(AtomicU64::new(0));
        let callbacks = build_callbacks(
            Arc::clone(&tracks),
            Arc::clone(&events),
            None,
            Arc::clone(&clipboard_inbox),
            audio_tx,
            Arc::clone(&audio_packets_received),
            Arc::clone(&audio_packets_dropped),
            Arc::clone(&audio_last_pts_us),
        );

        let session_id = 0x7461_6b65_6f76_6572u64;
        let client_identity = DeviceIdentity::generate();
        let host_identity = DeviceIdentity::generate();
        let client_sock = Arc::new(
            HybridSessionTransport::bind_dual_stack_any().expect("client loopback socket"),
        );
        let host_sock =
            Arc::new(HybridSessionTransport::bind_dual_stack_any().expect("host loopback socket"));
        let client_addr: SocketAddr = format!(
            "127.0.0.1:{}",
            client_sock.local_addr().expect("client local addr").port()
        )
        .parse()
        .expect("client loopback addr");
        let host_addr: SocketAddr = format!(
            "127.0.0.1:{}",
            host_sock.local_addr().expect("host local addr").port()
        )
        .parse()
        .expect("host loopback addr");
        let client_cipher = Arc::new(
            SessionCipher::from_ecdh(
                &client_identity,
                &host_identity.public_bytes(),
                session_id,
                true,
            )
            .expect("client cipher"),
        );
        let host_cipher = Arc::new(
            SessionCipher::from_ecdh(
                &host_identity,
                &client_identity.public_bytes(),
                session_id,
                false,
            )
            .expect("host cipher"),
        );
        let client_tx = Arc::new(HybridSessionTransport::new(
            client_sock,
            session_id,
            "client",
            client_cipher,
            11,
        ));
        let host_tx = Arc::new(HybridSessionTransport::new(
            host_sock,
            session_id,
            "host",
            host_cipher,
            11,
        ));
        client_tx.set_direct_peer(host_addr, TransportTier::LanDirect);
        host_tx.set_direct_peer(client_addr, TransportTier::LanDirect);
        let initial_path = client_tx.active_path().expect("initial loopback path");

        let session = ClientSession::from_established_transport(
            client_tx,
            session_id,
            "host".into(),
            "client".into(),
            NatType::OpenInternet,
            initial_path,
            "pw".into(),
            SessionViewMode::FullDesktop {
                active_display_ids: vec![10],
            },
            ClientCodecCapabilitiesSpec::default(),
            Arc::new(SeamlessStateStore::new()),
            callbacks,
        )
        .await
        .expect("established loopback transport must build a session");

        let authenticate = tokio::time::timeout(Duration::from_secs(2), host_tx.recv_event())
            .await
            .expect("Authenticate timeout")
            .expect("Authenticate event");
        assert!(matches!(
            authenticate,
            InboundMediaEvent::Control(ControlMessage::Authenticate { .. })
        ));
        host_tx
            .send_control(&ControlMessage::AuthResult {
                accepted: true,
                reason: "ok".into(),
                host_gpu_name: "PrismaDesk Loopback Host".into(),
                topology: Some(DisplayTopology {
                    displays: vec![DisplayDescriptor {
                        display_id: 10,
                        name: "DISPLAY10".into(),
                        gpu_adapter_name: "test".into(),
                        is_primary: true,
                        is_virtual_idd: false,
                        is_seamless_sandbox: false,
                        desktop_x: 0,
                        desktop_y: 0,
                        width: 1920,
                        height: 1080,
                        refresh_hz: 60,
                        dpi_scale_percent: 100,
                        hdr_enabled: false,
                    }],
                    privacy_blank_screen: false,
                }),
            })
            .await
            .expect("send AuthResult");
        wait_until_within(Duration::from_secs(2), "session reaches Connected", || {
            session.stats().state == SessionConnectionState::Connected
        })
        .await;

        let route = Route::Lan {
            addr: host_addr,
            host_device_id: "host".into(),
            host_pubkey_x25519: None,
        };
        let viewer = test_viewer_for(
            route,
            Arc::clone(&session),
            Arc::clone(&tracks),
            Arc::clone(&events),
            clipboard_inbox,
            audio_rx,
            audio_packets_received,
            audio_packets_dropped,
            audio_last_pts_us,
        );
        TakeoverTestRig {
            viewer,
            session,
            host_tx,
            tracks,
            spawns,
            slots,
            events,
        }
    }

    /// Sends one keyframe through the real host transport as an encrypted FEC video shard.
    #[cfg(windows)]
    async fn send_test_video_frame(
        host: &prismadesk_net::HybridSessionTransport,
        track_id: u16,
        frame_id: u32,
        format_tag: u16,
        payload: &[u8],
    ) {
        use prismadesk_net::FecVideoPacketizer;

        let shards = FecVideoPacketizer::new(0)
            .packetize_frame(track_id, 0, frame_id, true, false, 700, format_tag, payload)
            .expect("packetize loopback video frame");
        for shard in shards {
            host.send_video_shard(&shard)
                .await
                .expect("send loopback video shard");
        }
    }

    /// Waits until the simulated host observes both keyframe-recovery messages for `track_id`.
    #[cfg(windows)]
    async fn wait_for_host_video_feedback(
        host: &prismadesk_net::HybridSessionTransport,
        track_id: u16,
        timeout: Duration,
    ) -> (bool, bool) {
        use prismadesk_net::InboundMediaEvent;
        use prismadesk_proto::VideoFeedback;

        let deadline = Instant::now() + timeout;
        let mut invalidated = false;
        let mut keyframe_requested = false;
        while !(invalidated && keyframe_requested) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, host.recv_event()).await {
                Ok(Ok(InboundMediaEvent::Control(ControlMessage::VideoFeedback(
                    VideoFeedback::InvalidateReferenceFrame { track_id: id, .. },
                )))) if id == track_id => invalidated = true,
                Ok(Ok(InboundMediaEvent::Control(ControlMessage::VideoFeedback(
                    VideoFeedback::RequestKeyframe { track_id: id },
                )))) if id == track_id => keyframe_requested = true,
                Ok(Ok(_)) => {}
                Ok(Err(_)) | Err(_) => break,
            }
        }
        (invalidated, keyframe_requested)
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn compatible_takeover_without_intermediate_ui_poll_replays_pending_frame_once() {
        use crate::satellite_win::{SatelliteDisplaySpec, synthetic_monitor};
        use prismadesk_client_core::encode_format_tag;
        use prismadesk_proto::{
            ChromaFormat, ColorBitDepth, EncodeQualityMode, VideoCodec, VideoTrackConfig,
        };

        let mut rig = established_takeover_rig().await;
        let format_tag = encode_format_tag(VideoCodec::Hevc, ChromaFormat::Yuv420);

        // Media arrives before the reliable configuration, creating an unbound pre-bound slot.
        send_test_video_frame(
            rig.host_tx.as_ref(),
            7,
            1,
            format_tag,
            &[0, 0, 0, 1, 0x65, 0x11],
        )
        .await;
        wait_until_within(
            Duration::from_secs(2),
            "pre-bound frame creates a decoder slot",
            || rig.tracks.track_metadata(7).is_some(),
        )
        .await;
        let prebound = rig.tracks.track_metadata(7).expect("pre-bound metadata");
        assert_ne!(prebound.generation, 0);
        assert!(!prebound.bound);
        assert_eq!((prebound.width, prebound.height), (1920, 1080));
        assert_eq!(rig.spawns.load(Ordering::SeqCst), 1);
        let prebound_slot = rig.tracks.slot_for(7).expect("pre-bound slot");
        {
            let slots = rig.slots.lock();
            assert_eq!(slots.len(), 1);
            assert!(Arc::ptr_eq(&prebound_slot, &slots[0]));
        }
        prebound_slot.publish_color32_with_meta(
            7,
            1,
            500,
            2,
            2,
            vec![egui::Color32::from_rgb(10, 20, 30); 4],
        );
        assert_eq!(prebound_slot.decoded(), 1);

        // The matching configuration arrives immediately after the media with no UI poll between.
        let config = VideoTrackConfig {
            track_id: 7,
            target_id: 10,
            codec: VideoCodec::Hevc,
            chroma: ChromaFormat::Yuv420,
            bit_depth: ColorBitDepth::Bit8Sdr,
            quality_mode: EncodeQualityMode::VisualLossless444,
            width: 1920,
            height: 1080,
            target_fps: 60,
            max_bitrate_kbps: 20_000,
            intra_refresh: false,
        };
        rig.host_tx
            .send_control(&ControlMessage::ConfigureVideoTrack(config))
            .await
            .expect("send compatible ConfigureVideoTrack");
        wait_until_within(
            Duration::from_secs(2),
            "compatible takeover binds the pre-bound slot",
            || {
                rig.session.track_config(7).is_some()
                    && rig.tracks.track_metadata(7).is_some_and(|meta| meta.bound)
                    && rig
                        .events
                        .lock()
                        .iter()
                        .any(|event| matches!(event, UiEvent::VideoTrackConfigured { .. }))
            },
        )
        .await;

        {
            let recorded = rig.events.lock();
            let configured: Vec<UiEvent> = recorded
                .iter()
                .filter(|event| matches!(event, UiEvent::VideoTrackConfigured { .. }))
                .cloned()
                .collect();
            assert!(matches!(
                configured.as_slice(),
                [UiEvent::VideoTrackConfigured {
                    track_id: 7,
                    reset_decoder: false,
                }]
            ));
        }
        let bound = rig.tracks.track_metadata(7).expect("bound metadata");
        assert!(bound.bound);
        assert!(bound.generation > prebound.generation);
        assert_eq!(rig.spawns.load(Ordering::SeqCst), 1);
        assert!(Arc::ptr_eq(
            &prebound_slot,
            &rig.tracks.slot_for(7).expect("retained slot")
        ));
        assert_eq!(
            prebound_slot.decoded(),
            1,
            "the pre-bound pending frame survives until the UI polls"
        );

        let spec = |track_generation: u64| SatelliteDisplaySpec {
            display_id: 10,
            track_id: 7,
            track_generation,
            name: "DISPLAY10".into(),
            width: 2,
            height: 2,
            refresh_hz: 60,
        };
        rig.viewer
            .satellites
            .test_insert_window(spec(bound.generation), synthetic_monitor(), 1, 0);
        assert_eq!(
            rig.viewer.satellites.window_track_binding(10),
            Some((7, bound.generation))
        );
        let requested_generation = rig
            .viewer
            .satellites
            .window_generation(10)
            .expect("satellite window generation");
        assert_eq!(requested_generation, 1);

        // The first UI frame drives the real viewer path without the UI ever sampling Prebound.
        let ctx = egui::Context::default();
        let track_errors = rig.viewer.update_track_frames(
            0,
            &ctx,
            &[7],
            1.0,
            #[cfg(target_os = "macos")]
            false,
        );
        assert!(track_errors.is_empty());
        assert_eq!(
            rig.viewer.satellites.test_latest_frame(10),
            Some((requested_generation, 7, bound.generation)),
            "the preserved pending frame is replayed once to the rebound satellite window"
        );
        assert!(rig.viewer.track_textures.contains_key(&7));
        assert_eq!(
            rig.viewer.track_bindings.get(&7),
            Some(&TrackBinding {
                track_id: 7,
                target_id: 10,
                generation: bound.generation,
            })
        );
        assert_eq!(rig.viewer.track_sizes.get(&7), Some(&(2, 2)));
        assert_eq!(
            rig.viewer.satellite_input_watermarks.get(&10),
            Some(&SatelliteInputWatermark {
                track_id: 7,
                track_generation: bound.generation,
                first_frame_pts_us: 500,
            })
        );
        assert!(rig.viewer.satellite_sink_tracks.contains(&7));
        assert!(
            prebound_slot.take().is_none(),
            "the preserved frame was taken once"
        );
        assert!(
            !rig.tracks.take_takeover_replay(7, bound.generation),
            "the takeover replay marker is consumed exactly once"
        );
        let after_first_poll = rig.tracks.track_metrics(7).expect("track metrics");
        assert_eq!(after_first_poll.received.total, 1);
        assert_eq!(after_first_poll.decoded.total, 1);
        assert_eq!(after_first_poll.uploaded.total, 1);
        assert_eq!(
            rig.viewer.remote.recovery.phase(),
            ConnectionPhase::AwaitingFirstFrame
        );

        // A frame published after sink attachment is delivered by the sink alone; clearing the
        // mailbox before the next poll proves the second frame is never replayed explicitly.
        assert_eq!(
            rig.viewer.satellites.test_take_recent_frame(10),
            Some((requested_generation, 7, bound.generation))
        );
        assert_eq!(rig.viewer.satellites.test_latest_frame(10), None);
        rig.viewer
            .satellites
            .test_record_present(10, requested_generation, 500);
        prebound_slot.publish_color32_with_meta(
            7,
            2,
            600,
            2,
            2,
            vec![egui::Color32::from_rgb(40, 50, 60); 4],
        );
        assert_eq!(prebound_slot.decoded(), 2);
        assert_eq!(
            rig.viewer.satellites.test_latest_frame(10),
            Some((requested_generation, 7, bound.generation)),
            "the attached sink delivers post-takeover frames without any UI poll"
        );
        assert_eq!(
            rig.viewer.satellites.test_take_recent_frame(10),
            Some((requested_generation, 7, bound.generation))
        );
        let track_errors = rig.viewer.update_track_frames(
            0,
            &ctx,
            &[7],
            1.0,
            #[cfg(target_os = "macos")]
            false,
        );
        assert!(track_errors.is_empty());
        assert_eq!(
            rig.viewer.satellites.test_latest_frame(10),
            None,
            "the second frame is uploaded through the normal slot path, not replayed again"
        );
        assert_eq!(
            rig.viewer.satellite_input_watermarks.get(&10),
            Some(&SatelliteInputWatermark {
                track_id: 7,
                track_generation: bound.generation,
                first_frame_pts_us: 500,
            }),
            "a later frame never rewrites the first-frame watermark"
        );
        assert_eq!(
            rig.viewer.remote.recovery.phase(),
            ConnectionPhase::Displaying
        );
        let after_present = rig.tracks.track_metrics(7).expect("track metrics");
        assert_eq!(after_present.decoded.total, 2);
        assert_eq!(after_present.uploaded.total, 2);
        assert_eq!(after_present.presented.total, 1);
        assert_eq!(after_present.presented_history_total, 1);
        assert!(
            rig.events
                .lock()
                .iter()
                .filter(|event| matches!(event, UiEvent::VideoTrackConfigured { .. }))
                .count()
                == 1,
            "no duplicate configuration event is emitted for the same takeover"
        );
        rig.session.disconnect();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn non_default_geometry_restart_discards_prebound_slot_and_recovers_from_new_keyframe() {
        use crate::satellite_win::{SatelliteDisplaySpec, synthetic_monitor};
        use prismadesk_client_core::encode_format_tag;
        use prismadesk_proto::{
            ChromaFormat, ColorBitDepth, EncodeQualityMode, VideoCodec, VideoTrackConfig,
        };

        let mut rig = established_takeover_rig().await;
        let format_tag = encode_format_tag(VideoCodec::Hevc, ChromaFormat::Yuv420);
        let spec = |track_generation: u64, width: u32, height: u32| SatelliteDisplaySpec {
            display_id: 10,
            track_id: 7,
            track_generation,
            name: "DISPLAY10".into(),
            width,
            height,
            refresh_hz: 60,
        };

        // Media-first track arrives under the demuxer's default geometry (1920x1080).
        send_test_video_frame(
            rig.host_tx.as_ref(),
            7,
            1,
            format_tag,
            &[0, 0, 0, 1, 0x65, 0x21],
        )
        .await;
        wait_until_within(
            Duration::from_secs(2),
            "pre-bound frame creates a decoder slot",
            || rig.tracks.track_metadata(7).is_some(),
        )
        .await;
        let prebound = rig.tracks.track_metadata(7).expect("pre-bound metadata");
        assert_ne!(prebound.generation, 0);
        assert!(!prebound.bound);
        assert_eq!((prebound.width, prebound.height), (1920, 1080));
        assert_eq!(rig.spawns.load(Ordering::SeqCst), 1);
        let old_slot = rig.tracks.slot_for(7).expect("pre-bound slot");
        old_slot.publish_color32_with_meta(
            7,
            1,
            500,
            2,
            2,
            vec![egui::Color32::from_rgb(10, 20, 30); 4],
        );
        assert_eq!(old_slot.decoded(), 1);
        rig.viewer.satellites.test_insert_window(
            spec(prebound.generation, 2, 2),
            synthetic_monitor(),
            1,
            0,
        );

        // A configuration whose geometry differs from the media-first geometry is Restarted.
        let restarted_config = VideoTrackConfig {
            track_id: 7,
            target_id: 10,
            codec: VideoCodec::Hevc,
            chroma: ChromaFormat::Yuv420,
            bit_depth: ColorBitDepth::Bit8Sdr,
            quality_mode: EncodeQualityMode::VisualLossless444,
            width: 1280,
            height: 720,
            target_fps: 60,
            max_bitrate_kbps: 20_000,
            intra_refresh: false,
        };
        rig.host_tx
            .send_control(&ControlMessage::ConfigureVideoTrack(restarted_config))
            .await
            .expect("send incompatible ConfigureVideoTrack");
        wait_until_within(
            Duration::from_secs(2),
            "incompatible configuration restarts and emits a reset event",
            || {
                rig.session
                    .track_config(7)
                    .is_some_and(|config| (config.width, config.height) == (1280, 720))
                    && rig.events.lock().iter().any(|event| {
                        matches!(
                            event,
                            UiEvent::VideoTrackConfigured {
                                track_id: 7,
                                reset_decoder: true,
                            }
                        )
                    })
            },
        )
        .await;

        {
            let recorded = rig.events.lock();
            let configured: Vec<UiEvent> = recorded
                .iter()
                .filter(|event| matches!(event, UiEvent::VideoTrackConfigured { .. }))
                .cloned()
                .collect();
            assert!(matches!(
                configured.as_slice(),
                [UiEvent::VideoTrackConfigured {
                    track_id: 7,
                    reset_decoder: true,
                }]
            ));
        }
        assert!(rig.tracks.track_ids().is_empty());
        assert_eq!(rig.tracks.track_generation(7), None);
        assert!(rig.tracks.slot_for(7).is_none());
        assert!(rig.tracks.track_metadata(7).is_none());
        assert_eq!(rig.spawns.load(Ordering::SeqCst), 1);
        assert!(!rig.tracks.take_takeover_replay(7, prebound.generation));

        // The restarted lifecycle requests recovery from the host before any new frame arrives.
        let (invalidated, keyframe_requested) =
            wait_for_host_video_feedback(rig.host_tx.as_ref(), 7, Duration::from_secs(2)).await;
        assert!(
            invalidated,
            "an incompatible restart admits an InvalidateReferenceFrame for the new lifecycle"
        );
        assert!(
            keyframe_requested,
            "an incompatible restart admits a RequestKeyframe for the new lifecycle"
        );

        // The UI must never upload or replay the discarded pre-bound frame.
        let ctx = egui::Context::default();
        let track_errors = rig.viewer.update_track_frames(
            0,
            &ctx,
            &[7],
            1.0,
            #[cfg(target_os = "macos")]
            false,
        );
        assert!(track_errors.is_empty());
        assert!(rig.viewer.track_textures.is_empty());
        assert!(rig.viewer.track_bindings.is_empty());
        assert!(rig.viewer.track_sizes.is_empty());
        assert!(rig.viewer.satellite_input_watermarks.is_empty());
        assert_eq!(rig.viewer.satellites.test_latest_frame(10), None);
        assert_eq!(
            old_slot
                .take()
                .expect("detached pre-bound frame remains outside the viewer")
                .capture_pts_us,
            500
        );

        // The next keyframe builds a fresh bound decoder under the new non-default geometry.
        send_test_video_frame(
            rig.host_tx.as_ref(),
            7,
            2,
            format_tag,
            &[0, 0, 0, 1, 0x65, 0x22],
        )
        .await;
        wait_until_within(
            Duration::from_secs(2),
            "keyframe after restart creates a bound decoder",
            || {
                rig.tracks
                    .track_metadata(7)
                    .is_some_and(|metadata| metadata.bound)
            },
        )
        .await;
        let restarted = rig.tracks.track_metadata(7).expect("restarted metadata");
        assert!(restarted.bound);
        assert!(restarted.generation > prebound.generation);
        assert_eq!((restarted.width, restarted.height), (1280, 720));
        assert_eq!(rig.spawns.load(Ordering::SeqCst), 2);
        let new_slot = rig.tracks.slot_for(7).expect("restarted slot");
        assert!(!Arc::ptr_eq(&old_slot, &new_slot));
        assert!(!rig.tracks.take_takeover_replay(7, restarted.generation));
        assert!(new_slot.take().is_none());

        // Rebind the satellite window to the fresh generation and attach its sink first.
        rig.viewer
            .satellites
            .test_open_or_update_window_on(
                spec(restarted.generation, 1280, 720),
                synthetic_monitor(),
                false,
            )
            .expect("rebind satellite window to restarted generation");
        rig.viewer.satellites.test_drain_window_commands(10);
        assert_eq!(
            rig.viewer.satellites.window_track_binding(10),
            Some((7, restarted.generation))
        );
        let requested_generation = rig
            .viewer
            .satellites
            .window_generation(10)
            .expect("restarted window generation");
        assert_ne!(requested_generation, 0);
        assert_ne!(requested_generation, 1);

        let track_errors = rig.viewer.update_track_frames(
            0,
            &ctx,
            &[7],
            1.0,
            #[cfg(target_os = "macos")]
            false,
        );
        assert!(track_errors.is_empty());
        assert!(rig.viewer.satellite_sink_tracks.contains(&7));
        assert!(rig.viewer.track_textures.get(&7).is_none());
        assert!(rig.viewer.track_bindings.get(&7).is_none());
        assert!(rig.viewer.track_sizes.get(&7).is_none());
        assert!(rig.viewer.satellite_input_watermarks.is_empty());
        assert_eq!(rig.viewer.satellites.test_latest_frame(10), None);
        assert_eq!(
            rig.viewer.remote.recovery.phase(),
            ConnectionPhase::AwaitingFirstFrame
        );

        // A frame published to the rebuilt slot flows through the attached sink and the UI upload.
        new_slot.publish_color32_with_meta(
            7,
            2,
            900,
            4,
            3,
            vec![egui::Color32::from_rgb(5, 6, 7); 12],
        );
        assert_eq!(new_slot.decoded(), 1);
        assert_eq!(
            rig.viewer.satellites.test_latest_frame(10),
            Some((requested_generation, 7, restarted.generation)),
            "the rebuilt slot sink carries the new-generation frame to the rebound window"
        );
        let track_errors = rig.viewer.update_track_frames(
            0,
            &ctx,
            &[7],
            1.0,
            #[cfg(target_os = "macos")]
            false,
        );
        assert!(track_errors.is_empty());
        assert!(rig.viewer.track_textures.contains_key(&7));
        assert_eq!(
            rig.viewer.track_bindings.get(&7),
            Some(&TrackBinding {
                track_id: 7,
                target_id: 10,
                generation: restarted.generation,
            })
        );
        assert_eq!(rig.viewer.track_sizes.get(&7), Some(&(4, 3)));
        assert_eq!(
            rig.viewer.satellite_input_watermarks.get(&10),
            Some(&SatelliteInputWatermark {
                track_id: 7,
                track_generation: restarted.generation,
                first_frame_pts_us: 900,
            })
        );
        assert!(new_slot.take().is_none());
        let after_upload = rig
            .tracks
            .track_metrics(7)
            .expect("restarted track metrics");
        assert_eq!(after_upload.received.total, 1);
        assert_eq!(after_upload.decoded.total, 1);
        assert_eq!(after_upload.uploaded.total, 1);
        assert_eq!(
            rig.viewer.remote.recovery.phase(),
            ConnectionPhase::AwaitingFirstFrame,
            "upload alone does not advance recovery before a presented receipt"
        );

        rig.viewer
            .satellites
            .test_record_present(10, requested_generation, 900);
        let track_errors = rig.viewer.update_track_frames(
            0,
            &ctx,
            &[7],
            1.0,
            #[cfg(target_os = "macos")]
            false,
        );
        assert!(track_errors.is_empty());
        assert_eq!(
            rig.viewer.remote.recovery.phase(),
            ConnectionPhase::Displaying
        );
        let after_present = rig
            .tracks
            .track_metrics(7)
            .expect("presented track metrics");
        assert_eq!(after_present.presented.total, 1);
        assert_eq!(after_present.presented_history_total, 1);
        assert!(after_present.has_present_receipt);
        assert_eq!(
            rig.events
                .lock()
                .iter()
                .filter(|event| matches!(event, UiEvent::VideoTrackConfigured { .. }))
                .count(),
            1,
            "the restarted lifecycle emits exactly one configuration event"
        );
        rig.session.disconnect();
    }

    #[cfg(windows)]
    #[test]
    fn same_track_generation_rollback_clears_sink_for_stale_slot_generation() {
        use crate::decode::RgbaFrameSink;
        use crate::satellite_win::{
            SatelliteDisplaySpec, SatelliteWindowManager, synthetic_monitor,
        };
        use std::sync::mpsc;

        struct RollbackBackend {
            manager: SatelliteWindowManager,
        }
        impl SatelliteSyncBackend for RollbackBackend {
            fn displays_to_replace_or_remove(
                &self,
                displays: &[DisplayDescriptor],
                mapping_report: Option<&DisplayMappingReport>,
                track_displays: &[(u16, u32, u64)],
            ) -> Vec<u32> {
                SatelliteWindowManager::displays_to_replace_or_remove(
                    &self.manager,
                    displays,
                    mapping_report,
                    |display_id| track_binding_for_display(track_displays, display_id),
                )
            }
            fn sync_topology(
                &mut self,
                displays: &[DisplayDescriptor],
                _mapping_report: Option<&DisplayMappingReport>,
                track_displays: &[(u16, u32, u64)],
            ) -> Result<(), String> {
                let display = displays
                    .iter()
                    .find(|display| display.display_id == 10)
                    .expect("display 10 in topology");
                let previous_binding = self
                    .manager
                    .window_track_bindings()
                    .into_iter()
                    .find_map(|(track_id, display_id, track_generation)| {
                        (display_id == 10).then_some((track_id, track_generation))
                    })
                    .expect("binding for display 10");
                let rebound_binding = track_binding_for_display(track_displays, 10);
                if previous_binding == rebound_binding {
                    return Ok(());
                }
                assert_eq!(
                    previous_binding.0, rebound_binding.0,
                    "this test covers a same-track generation change"
                );
                assert_ne!(previous_binding.1, rebound_binding.1);
                self.manager
                    .test_open_or_update_window_on(
                        SatelliteDisplaySpec::from_descriptor(
                            display,
                            rebound_binding.0,
                            rebound_binding.1,
                        ),
                        synthetic_monitor(),
                        false,
                    )
                    .expect("rebind display 10 to new track generation");
                self.manager
                    .test_restore_rebound_window(10, previous_binding);
                Err("same-track generation rollback".into())
            }
            fn make_frame_sink(&self, display_id: u32) -> Option<RgbaFrameSink> {
                self.manager.make_frame_sink(display_id)
            }
            fn make_frame_sink_for(
                &self,
                display_id: u32,
                track_id: u16,
                track_generation: u64,
            ) -> Option<RgbaFrameSink> {
                self.manager
                    .make_frame_sink_for(display_id, track_id, track_generation)
            }
            fn window_track_bindings(
                &self,
                _requested: &[(u16, u32, u64)],
            ) -> Vec<(u16, u32, u64)> {
                self.manager.window_track_bindings()
            }
            fn drain_keyframe_requests(&mut self) -> Vec<(u16, u32, u64)> {
                self.manager.drain_keyframe_requests()
            }
        }

        let (tx, _rx) = mpsc::channel();
        let mut manager = SatelliteWindowManager::new(tx);
        // The window initially serves track 7 generation 3; a sync attempts to rebind the
        // same track to generation 5 and rolls back to (7, 3) after failing.
        manager.test_insert_window(
            SatelliteDisplaySpec {
                display_id: 10,
                track_id: 7,
                track_generation: 3,
                name: "DISPLAY10".into(),
                width: 1,
                height: 1,
                refresh_hz: 60,
            },
            synthetic_monitor(),
            5,
            0,
        );
        assert!(manager.test_push_frame(10, 1, 1, 500));
        let mut backend = RollbackBackend { manager };
        let displays = vec![DisplayDescriptor {
            display_id: 10,
            name: "DISPLAY10".into(),
            gpu_adapter_name: "test".into(),
            is_primary: true,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x: 0,
            desktop_y: 0,
            width: 1,
            height: 1,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        }];
        let target_bindings = [(7u16, 10u32, 5u64)];
        let mut sink_calls = Vec::new();
        let mut keyframes = Vec::new();
        let report = sync_satellite_windows_with_report(
            &mut backend,
            &displays,
            None,
            &target_bindings,
            Some(&[(7u16, 5u64)]),
            &BTreeSet::from([7u16]),
            |track_id, sink| sink_calls.push((track_id, sink.is_some())),
            |track_id| keyframes.push(track_id),
        );
        assert_eq!(report.result, Err("same-track generation rollback".into()));
        assert_eq!(report.actual_bindings, vec![(7, 10, 3)]);
        assert!(
            keyframes.is_empty(),
            "the rollback replayed track 7 cached frame, so no keyframe is requested for the stale target generation"
        );
        assert_eq!(
            sink_calls,
            vec![(7, false), (7, false)],
            "cleared before sync and after rollback because the sampled slot generation (5) no longer matches the surviving actual binding generation (3)"
        );
        assert!(backend.manager.make_frame_sink_for(10, 7, 5).is_none());
        assert!(backend.manager.make_frame_sink_for(10, 7, 3).is_some());

        // Once the sampled slot generation is really 3 again, the next sync wires the sink.
        let mut sink_calls = Vec::new();
        let report = sync_satellite_windows_with_report(
            &mut backend,
            &displays,
            None,
            &[(7u16, 10u32, 3u64)],
            Some(&[(7u16, 3u64)]),
            &BTreeSet::from([7u16]),
            |track_id, sink| sink_calls.push((track_id, sink.is_some())),
            |track_id| keyframes.push(track_id),
        );
        assert_eq!(report.result, Ok(()));
        assert_eq!(report.actual_bindings, vec![(7, 10, 3)]);
        assert!(sink_calls.iter().all(|&(track_id, _)| track_id == 7));
        assert_eq!(
            sink_calls.last(),
            Some(&(7, true)),
            "a matching sampled slot generation receives the surviving binding sink"
        );
        assert!(keyframes.is_empty());
    }

    #[test]
    fn disabled_grabber_only_keeps_cleanup_events() {
        let events = vec![
            GrabbedEvent::RemoteKey {
                scancode: 0x1E,
                vk_code: 0x41,
                pressed: true,
                is_extended: false,
            },
            GrabbedEvent::OperatorAction(OperatorHotkeyAction::TogglePrivacyMode),
            GrabbedEvent::RemoteKey {
                scancode: 0x1E,
                vk_code: 0x41,
                pressed: false,
                is_extended: false,
            },
            GrabbedEvent::OperatorAction(OperatorHotkeyAction::ReleaseCapture),
            GrabbedEvent::OperatorAction(OperatorHotkeyAction::PullRemoteClipboard),
            GrabbedEvent::OperatorAction(OperatorHotkeyAction::ToggleAudioMute),
            GrabbedEvent::OperatorAction(OperatorHotkeyAction::SendCtrlAltDel),
        ];
        let filtered = filter_grabbed_events_for_disabled_grabber(events);
        assert_eq!(
            filtered,
            vec![
                GrabbedEvent::RemoteKey {
                    scancode: 0x1E,
                    vk_code: 0x41,
                    pressed: false,
                    is_extended: false,
                },
                GrabbedEvent::OperatorAction(OperatorHotkeyAction::ReleaseCapture),
            ],
            "a disabled grabber may only deliver recorded key releases and local capture release"
        );
    }

    #[test]
    fn routed_operator_hotkeys_follow_focused_ready_satellite_not_active_tab() {
        let a = SessionId(1);
        let b = SessionId(2);
        let c = SessionId(3);
        let ids = [a, b, c];
        let states = [SessionConnectionState::Connected; 3];
        let mut targets = InputTargetState::new();
        targets.add_session(a);
        targets.add_session(b);
        targets.add_session(c);
        targets.set_active(b);
        targets.on_satellite_focus(c, 20, true);
        let resolve = |targets: &InputTargetState, broadcast: bool, ready: bool| {
            let route = targets.resolve_with_ready(broadcast, |session, display_id| {
                ready && (session, display_id) == (c, 20)
            });
            target_control_indices(&states, route, &ids, false, |_| false)
        };
        // While the focused satellite is unready, remote-side operator hotkeys (privacy mode,
        // remote clipboard pull, audio mute) target nothing instead of falling back to tab B.
        assert_eq!(resolve(&targets, false, false), Vec::<usize>::new());
        assert_eq!(resolve(&targets, true, false), Vec::<usize>::new());
        // Once it is ready, single-target shortcuts follow the focused satellite C and
        // broadcast reaches every connected session.
        assert_eq!(resolve(&targets, false, true), vec![2]);
        assert_eq!(resolve(&targets, true, true), vec![0, 1, 2]);
        // With main-window focus restored, the active tab B is targeted again.
        targets.on_satellite_focus(c, 20, false);
        targets.on_main_focus(true);
        assert_eq!(resolve(&targets, false, false), vec![1]);
    }

    #[test]
    fn rdp_error_detection_matches_host_rejection_and_never_auto_retries() {
        #[cfg(not(windows))]
        let raw = "当前处于 Windows 远程桌面 (RDP) 会话，已直接拦截抓屏连接：RDP 间接显示驱动不支持物理显卡 DXGI 桌面复制";
        #[cfg(windows)]
        let raw = prismadesk_host::capture_dxgi_wgc::RDP_SESSION_GUIDANCE;
        let host_reason = format!("host capture/encode failed: {raw}");
        let ui_error = format!("连接失败：宿主采集或编码失败（{host_reason}）");
        assert!(is_rdp_session_error(raw));
        assert!(is_rdp_session_error(&host_reason));
        assert!(is_rdp_session_error(&ui_error));
        assert!(!is_rdp_session_error("连接失败：对方拒绝了访问密码"));

        let class = classify_failure(&ui_error);
        assert_eq!(class, FailureClass::HostFailure);
        let now = Instant::now();
        let mut recovery = RecoveryState::new("lan".into(), now);
        recovery.fail(class, ui_error, now);
        assert_eq!(
            recovery.retry_at(),
            None,
            "RDP entry rejection must never trigger automatic retries"
        );
    }

    #[test]
    fn rdp_local_handoff_prompt_respects_role_on_demand_helper_legacy_and_service() {
        assert!(should_prompt_rdp_handoff_auth(
            true, false, false, false, true
        ));
        assert!(should_prompt_rdp_handoff_auth(
            true, false, true, false, false
        ));
        assert!(!should_prompt_rdp_handoff_auth(
            false, false, true, false, true
        ));
        assert!(!should_prompt_rdp_handoff_auth(
            true, true, false, false, true
        ));
        assert!(!should_prompt_rdp_handoff_auth(
            true, false, true, true, true
        ));
        assert!(!should_prompt_rdp_handoff_auth(
            true, false, false, false, false
        ));
    }

    #[test]
    fn superseded_session_eviction_never_auto_retries_or_prompts_password() {
        let detail = "Host terminated the session: superseded by a newer remote session: 该主机已由新的控制端登录接管，当前连接已自动断开";
        let class = classify_failure(detail);
        assert_eq!(class, FailureClass::HostFailure);
        let now = Instant::now();
        let mut recovery = RecoveryState::new("lan".into(), now);
        recovery.fail(class, detail.to_string(), now);
        assert_eq!(
            recovery.retry_at(),
            None,
            "an evicted older viewer must never auto-reconnect and preempt the newer login"
        );
    }

    #[test]
    fn rdp_loopback_precheck_distinguishes_self_from_remote_peers() {
        let loopback_v4 = Route::Lan {
            addr: "127.0.0.1:21121".parse().unwrap(),
            host_device_id: "other-id".into(),
            host_pubkey_x25519: None,
        };
        let loopback_v6 = Route::Lan {
            addr: "[::1]:21121".parse().unwrap(),
            host_device_id: "other-id".into(),
            host_pubkey_x25519: None,
        };
        let same_lan_id = Route::Lan {
            addr: "192.168.1.20:21121".parse().unwrap(),
            host_device_id: "SELF-123".into(),
            host_pubkey_x25519: None,
        };
        let remote_lan = Route::Lan {
            addr: "192.168.1.20:21121".parse().unwrap(),
            host_device_id: "PEER-456".into(),
            host_pubkey_x25519: None,
        };
        let cluster = ServerClusterConfig {
            signaling_endpoint: "127.0.0.1:21116".into(),
            stun_primary: "127.0.0.1:21117".into(),
            stun_secondary: "127.0.0.1:21118".into(),
            relay_nodes: Vec::new(),
            cluster_access_key: None,
        };
        let same_cluster_id = Route::Cluster {
            cluster: cluster.clone(),
            device_id: "SELF-123".into(),
        };
        let remote_cluster = Route::Cluster {
            cluster,
            device_id: "PEER-456".into(),
        };
        assert!(route_targets_local_machine(&loopback_v4, "SELF-123"));
        assert!(route_targets_local_machine(&loopback_v6, "SELF-123"));
        assert!(route_targets_local_machine(&same_lan_id, "SELF-123"));
        assert!(route_targets_local_machine(&same_cluster_id, "SELF-123"));
        assert!(!route_targets_local_machine(&remote_lan, "SELF-123"));
        assert!(!route_targets_local_machine(&remote_cluster, "SELF-123"));
        assert!(!route_targets_local_machine(&remote_cluster, "   "));
    }

    #[test]
    fn auto_open_multi_screen_satellites_requires_multi_local_and_remote_and_respects_user_close() {
        assert!(should_auto_open_multi_screen_satellites(
            true, false, false, true, 3, 3
        ));
        assert!(should_auto_open_multi_screen_satellites(
            true, false, false, true, 2, 2
        ));
        assert!(!should_auto_open_multi_screen_satellites(
            false, false, false, true, 3, 3
        ));
        assert!(!should_auto_open_multi_screen_satellites(
            true, true, false, true, 3, 3
        ));
        assert!(!should_auto_open_multi_screen_satellites(
            true, false, true, true, 3, 3
        ));
        assert!(!should_auto_open_multi_screen_satellites(
            true, false, false, false, 3, 3
        ));
        assert!(!should_auto_open_multi_screen_satellites(
            true, false, false, true, 1, 3
        ));
        assert!(!should_auto_open_multi_screen_satellites(
            true, false, false, true, 3, 1
        ));
    }

    #[test]
    fn viewport_builder_for_satellite_respects_all_three_projection_modes() {
        let win = ViewportWindowSnapshot {
            display_id: 100,
            track_id: 2,
            track_generation: 1,
            generation: 3,
            lifecycle: 4,
            title: "PrismaDesk Screen #100".into(),
            monitor: crate::satellite_win::LocalMonitorRect {
                device_id: 1,
                left: 0,
                top: 0,
                right: 3024,
                bottom: 1964,
                work_left: 0,
                work_top: 0,
                work_right: 1512,
                work_bottom: 982,
                is_primary: true,
                os_monitor_index: Some(0),
            },
            fullscreen: false,
            visible: true,
            pending_fullscreen_action: None,
        };
        let native_fs =
            viewport_builder_for_satellite(&win, ProjectionDisplayMode::NativeFullscreenSpaces);
        assert_eq!(native_fs.position, Some(egui::pos2(0.0, 0.0)));
        assert_eq!(native_fs.inner_size, Some(egui::vec2(1512.0, 982.0)));
        assert_eq!(native_fs.fullscreen, None);
        assert_eq!(native_fs.fullsize_content_view, Some(true));
        assert_eq!(native_fs.title_shown, Some(false));
        assert_eq!(native_fs.titlebar_shown, Some(false));
        assert_eq!(native_fs.titlebar_buttons_shown, Some(false));

        let borderless =
            viewport_builder_for_satellite(&win, ProjectionDisplayMode::BorderlessSpan);
        assert_eq!(borderless.decorations, Some(false));
        assert_eq!(borderless.has_shadow, Some(false));
        assert_eq!(borderless.resizable, Some(false));
        assert_eq!(borderless.inner_size, Some(egui::vec2(1512.0, 982.0)));

        let windowed =
            viewport_builder_for_satellite(&win, ProjectionDisplayMode::WindowedMultiScreen);
        assert_eq!(windowed.decorations, Some(true));
        assert_eq!(windowed.resizable, Some(true));
        assert_eq!(windowed.position, Some(egui::pos2(0.0, 28.0)));
        assert_eq!(windowed.inner_size, Some(egui::vec2(1512.0, 954.0)));
    }

    #[test]
    fn projection_plan_splits_primary_to_root_and_secondaries_to_viewports() {
        let desc = |id: u32, x: i32, w: u32, h: u32| DisplayDescriptor {
            display_id: id,
            name: format!("D{id}"),
            gpu_adapter_name: "gpu".into(),
            is_primary: id == 0,
            is_virtual_idd: id != 0,
            is_seamless_sandbox: false,
            desktop_x: x,
            desktop_y: 0,
            width: w,
            height: h,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        };
        let mon =
            |id: u64, left: i32, w: u32, h: u32, is_primary: bool, idx: usize| LocalMonitorRect {
                device_id: id,
                left,
                top: 0,
                right: left + w as i32,
                bottom: h as i32,
                work_left: left,
                work_top: 0,
                work_right: left + w as i32,
                work_bottom: h as i32,
                is_primary,
                os_monitor_index: Some(idx),
            };
        let displays = vec![
            desc(100, -1920, 1920, 1080),
            desc(0, 0, 3024, 1964),
            desc(101, 3024, 3840, 2160),
        ];
        let monitors = vec![
            mon(1, -1920, 1920, 1080, false, 1),
            mon(2, 0, 3024, 1964, true, 0),
            mon(3, 3024, 3840, 2160, false, 2),
        ];
        let plan = plan_viewport_projection(&displays, &monitors, None);
        assert_eq!(plan.root.map(|(did, m)| (did, m.device_id)), Some((0, 2)));
        let sec_ids: Vec<u32> = plan
            .secondary_displays
            .iter()
            .map(|d| d.display_id)
            .collect();
        assert_eq!(sec_ids, vec![100, 101]);

        let single = plan_viewport_projection(&displays[1..2], &monitors[1..2], None);
        assert_eq!(single.root.map(|(did, _)| did), Some(0));
        assert!(single.secondary_displays.is_empty());

        let empty = plan_viewport_projection(&[], &monitors, None);
        assert!(empty.root.is_none());
        assert!(empty.secondary_displays.is_empty());
    }

    #[test]
    fn order_displays_for_satellites_aligns_t_shape_and_bottom_aligned_without_report() {
        let desc = |id: u32, x: i32, y: i32, w: u32, h: u32, primary: bool| DisplayDescriptor {
            display_id: id,
            name: format!("D{id}"),
            gpu_adapter_name: "gpu".into(),
            is_primary: primary,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x: x,
            desktop_y: y,
            width: w,
            height: h,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        };
        let mon = |id: u64, x: i32, y: i32, w: u32, h: u32, primary: bool| LocalMonitorRect {
            device_id: id,
            left: x,
            top: y,
            right: x + w as i32,
            bottom: y + h as i32,
            work_left: x,
            work_top: y,
            work_right: x + w as i32,
            work_bottom: y + h as i32,
            is_primary: primary,
            os_monitor_index: Some(id as usize),
        };

        // T-shape: upper-left 4K, upper-right 4K, bottom-center laptop (primary).
        let remote_t = vec![
            desc(10, -2432, -2160, 3840, 2160, false),
            desc(20, 1408, -2160, 3840, 2160, false),
            desc(30, 0, 0, 3024, 1964, true),
        ];
        // Local monitors sorted by (left, top).
        let local_t = vec![
            mon(1, -2432, -2160, 3840, 2160, false),
            mon(2, 0, 0, 3024, 1964, true),
            mon(3, 1408, -2160, 3840, 2160, false),
        ];
        let ordered_t = order_displays_for_satellites(&remote_t, &local_t, None);
        let ids_t: Vec<u32> = ordered_t.iter().map(|d| d.display_id).collect();
        assert_eq!(ids_t, vec![10, 30, 20]);

        // Bottom-aligned pair where right screen is taller (so its top y is negative, causing
        // `(desktop_y, desktop_x)` to sort right before left if not 2D-matched).
        let remote_pair = vec![
            desc(200, 1920, -360, 2560, 1440, false),
            desc(100, 0, 0, 1920, 1080, true),
        ];
        let local_pair = vec![
            mon(1, 0, 0, 1920, 1080, true),
            mon(2, 1920, -360, 2560, 1440, false),
        ];
        let ordered_pair = order_displays_for_satellites(&remote_pair, &local_pair, None);
        let ids_pair: Vec<u32> = ordered_pair.iter().map(|d| d.display_id).collect();
        assert_eq!(ids_pair, vec![100, 200]);
    }

    #[test]
    fn projection_fullscreen_sequencer_staggers_and_respects_timeout() {
        let t0 = Instant::now();
        let mut seq = ProjectionFullscreenSequencer::default();
        seq.enqueue_session(vec![(100, Some(1)), (101, Some(2))], Some(Some(0)), t0);
        assert!(seq.is_busy());
        assert_eq!(seq.poll_next(t0), None);
        assert_eq!(
            seq.poll_next(t0 + Duration::from_millis(120)),
            Some(FullscreenTarget::Secondary {
                display_id: 100,
                os_monitor_index: Some(1),
            })
        );
        // While 100 is in flight, next target waits until entered or timeout.
        assert_eq!(seq.poll_next(t0 + Duration::from_millis(300)), None);
        seq.notify_entered_secondary(100, t0 + Duration::from_millis(300));
        assert_eq!(seq.poll_next(t0 + Duration::from_millis(400)), None);
        assert_eq!(
            seq.poll_next(t0 + Duration::from_millis(420)),
            Some(FullscreenTarget::Secondary {
                display_id: 101,
                os_monitor_index: Some(2),
            })
        );
        // Simulate missed OS ack for 101 -> advances after FULLSCREEN_INFLIGHT_TIMEOUT (700 ms).
        assert_eq!(seq.poll_next(t0 + Duration::from_millis(1119)), None);
        assert_eq!(
            seq.poll_next(t0 + Duration::from_millis(1120)),
            Some(FullscreenTarget::Root {
                os_monitor_index: Some(0),
            })
        );
        seq.notify_entered_root(t0 + Duration::from_millis(1200));
        assert_eq!(seq.poll_next(t0 + Duration::from_millis(2000)), None);
        assert!(!seq.is_busy());
    }

    #[test]
    fn credential_flow_resolves_saved_passwordless_and_prompt_states_cleanly() {
        let mut cfg = AppConfig::default();
        assert_eq!(
            resolve_connect_credential(&cfg, "office", Some(true)),
            CredentialResolution::PromptPassword {
                allow_passwordless_try: false
            }
        );
        assert_eq!(
            resolve_connect_credential(&cfg, "manual-host", None),
            CredentialResolution::PromptPassword {
                allow_passwordless_try: true
            }
        );
        assert_eq!(
            resolve_connect_credential(&cfg, "open-lan", Some(false)),
            CredentialResolution::ConnectWith(String::new())
        );

        cfg.set_saved_password("office", "SavedPass42!".into());
        assert_eq!(
            resolve_connect_credential(&cfg, "office", Some(true)),
            CredentialResolution::ConnectWith("SavedPass42!".into())
        );

        cfg.mark_device_passwordless("manual-host", true);
        assert_eq!(
            resolve_connect_credential(&cfg, "manual-host", None),
            CredentialResolution::ConnectWith(String::new())
        );

        // New non-remote pages never activate immersive layout.
        assert!(!immersive_layout_active(true, Page::Favorites, 1));
        assert!(!immersive_layout_active(true, Page::HostAccess, 1));
    }

    #[test]
    fn session_launch_mode_respects_per_device_display_profile_override() {
        let mut cfg = AppConfig::default();
        assert_eq!(
            cfg.effective_launch_mode("home"),
            config::SessionLaunchMode::WindowedImmersive
        );
        cfg.session_launch_mode = config::SessionLaunchMode::AutoFullscreen;
        assert_eq!(
            cfg.effective_launch_mode("home"),
            config::SessionLaunchMode::AutoFullscreen
        );
        cfg.device_display_profiles.insert(
            "studio".into(),
            crate::display_profile::DisplayProfile {
                auto_match: true,
                monitors: BTreeMap::new(),
                launch_mode: Some(config::SessionLaunchMode::AutoMultiScreenProjection),
            },
        );
        assert_eq!(
            cfg.effective_launch_mode("studio"),
            config::SessionLaunchMode::AutoMultiScreenProjection
        );
        assert_eq!(
            cfg.effective_launch_mode("home"),
            config::SessionLaunchMode::AutoFullscreen
        );
    }

    #[test]
    fn session_bar_popover_and_canvas_osd_defaults_stay_pure_and_isolate_input() {
        let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1280.0, 800.0));
        let bar_rect =
            egui::Rect::from_center_size(egui::pos2(640.0, 26.0), egui::vec2(520.0, 36.0));
        let popover_rect =
            egui::Rect::from_center_size(egui::pos2(640.0, 160.0), egui::vec2(360.0, 220.0));
        assert!(bar_rect.expand(4.0).contains(egui::pos2(640.0, 26.0)));
        assert!(popover_rect.expand(6.0).contains(egui::pos2(640.0, 160.0)));
        assert!(!bar_rect.expand(4.0).contains(egui::pos2(120.0, 400.0)));
        assert!(point_in_pin_hot_zone(screen, egui::pos2(640.0, 2.0)));
        // Non-stalled diagnostics stay hidden when routine OSD is disabled.
        assert_eq!(
            tile_overlay_badge_text(true, 0, 1, 1920, 1080, 60, 1, None),
            None
        );
    }

    #[test]
    fn split_coalesced_input_tail_keeps_drag_start_batch_together() {
        let drag_start = vec![
            InputEvent::MouseMoveAbsolute {
                surface_id: 1,
                norm_x: 0.2,
                norm_y: 0.3,
            },
            InputEvent::MouseButton {
                surface_id: 1,
                button: prismadesk_proto::MouseButton::Left,
                pressed: true,
            },
            InputEvent::MouseMoveAbsolute {
                surface_id: 1,
                norm_x: 0.4,
                norm_y: 0.3,
            },
        ];
        let (reliable, unreliable) = split_coalesced_input_tail(&drag_start);
        assert_eq!(reliable, drag_start);
        assert!(
            unreliable.is_empty(),
            "trailing drag move must stay ordered behind LeftDown on the reliable stream"
        );

        let key_and_move = vec![
            InputEvent::KeyboardKey {
                scancode: 0x1E,
                vk_code: 0x41,
                pressed: false,
                is_extended: false,
            },
            InputEvent::MouseMoveAbsolute {
                surface_id: 1,
                norm_x: 0.6,
                norm_y: 0.6,
            },
        ];
        let (reliable, unreliable) = split_coalesced_input_tail(&key_and_move);
        assert_eq!(reliable.len(), 1);
        assert_eq!(unreliable.len(), 1);
    }

    #[test]
    fn satellite_gate_sync_prevents_same_frame_release_when_returning_to_main() {
        let mut targets = InputTargetState::new();
        let sid = SessionId(7);
        targets.add_session(sid);
        targets.on_satellite_focus(sid, 10, true);
        let mut gate = Some((10u32, 3u64));

        // Clicking back onto the main window clears satellite focus and immediately clears the
        // cached gate before poll() observes the transition.
        targets.on_main_focus(true);
        sync_viewer_satellite_gate_for_focus(targets.focused_satellite(), sid, &mut gate);
        assert_eq!(gate, None);
        assert!(
            !gate_release_after_frame(&mut gate, None),
            "poll() must not emit a spurious release once main focus already took over"
        );
    }

    #[test]
    fn main_window_delayed_focus_loss_preserves_focused_satellite_drag() {
        let mut targets = InputTargetState::new();
        let sid_a = SessionId(1);
        let sid_b = SessionId(2);
        targets.add_session(sid_a);
        targets.add_session(sid_b);
        targets.on_satellite_focus(sid_a, 20, true);
        targets.on_main_focus(false);

        let owner = targets.focus_owner();
        assert_eq!(
            owner,
            Some(FocusOwner::Satellite {
                session: sid_a,
                display_id: 20,
            })
        );
        assert!(!should_release_viewer_on_main_focus_loss(owner, sid_a));
        assert!(should_release_viewer_on_main_focus_loss(owner, sid_b));
        assert!(should_release_viewer_on_main_focus_loss(None, sid_a));
    }

    #[test]
    fn commit_satellite_sync_cache_full_subscription_prevents_every_frame_resync_and_hold_release()
    {
        // Two subscribed remote displays: display 10 is projected in the ROOT window on macOS and
        // display 20 is opened as a secondary satellite window.
        let full_displays = vec![(1u16, 10u32), (2u16, 20u32)];
        let full_bindings = vec![(1u16, 10u32, 1u64), (2u16, 20u32, 1u64)];
        let secondary_actual = vec![(2u16, 20u32, 1u64)];

        let mut cached_displays = Vec::new();
        let mut cached_bindings = Vec::new();
        commit_satellite_sync_cache(
            &Ok(()),
            &full_displays,
            &full_bindings,
            &secondary_actual,
            &mut cached_displays,
            &mut cached_bindings,
        );

        // Next poll compares the full live subscription against the cache; it must stay clean so
        // sync_satellite_windows_with_preferred is not re-entered every frame to release held
        // mouse buttons.
        assert!(
            !satellite_subscription_changed(
                &cached_displays,
                &cached_bindings,
                &full_displays,
                &full_bindings,
            ),
            "full-subscription cache must match subscribed tracks when a display is root-projected"
        );

        // Manually closing secondary display 20 must stay suppressed across later sync checks
        // while the subscription itself is unchanged.
        let mut closed = BTreeSet::from([20u32]);
        prune_manually_closed_displays(&mut closed, &cached_displays, &full_displays);
        assert!(
            closed.contains(&20),
            "manual close of secondary display must survive unchanged full subscription"
        );

        // A real decoder generation change still triggers a resync.
        let updated_bindings = vec![(1u16, 10u32, 1u64), (2u16, 20u32, 2u64)];
        assert!(satellite_subscription_changed(
            &cached_displays,
            &cached_bindings,
            &full_displays,
            &updated_bindings,
        ));

        // A failed sync records actual rollback bindings, which differ from the full target and
        // force a retry once backoff clears.
        commit_satellite_sync_cache(
            &Err("secondary open failed".into()),
            &full_displays,
            &full_bindings,
            &[],
            &mut cached_displays,
            &mut cached_bindings,
        );
        assert!(satellite_subscription_changed(
            &cached_displays,
            &cached_bindings,
            &full_displays,
            &full_bindings,
        ));
    }

    #[test]
    fn pin_hot_zone_active_suppresses_top_bar_reveal_during_active_drag() {
        let screen = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1920.0, 1080.0));
        let top_center = Some(egui::pos2(960.0, 2.0));
        assert!(pin_hot_zone_active(false, screen, top_center));
        assert!(
            !pin_hot_zone_active(true, screen, top_center),
            "dragging a remote window to the top edge must not trigger the pin bar hot zone"
        );
        assert!(!pin_hot_zone_active(false, screen, None));
    }

    #[test]
    fn cross_viewport_drag_maps_main_to_satellite_siblings_and_negative_coords() {
        let mut surfaces = BTreeMap::new();
        // Physical screen (-2432, -2160) 3840x2160, primary (0, 0) 3024x1964, secondary (1408, -2160) 3840x2160.
        surfaces.insert(
            0,
            GlobalSurfaceRect {
                display_id: 0,
                global_image_rect: egui::Rect::from_min_size(
                    egui::pos2(-2432.0, -2160.0),
                    egui::vec2(3840.0, 2160.0),
                ),
                is_main_window: true,
            },
        );
        surfaces.insert(
            111,
            GlobalSurfaceRect {
                display_id: 111,
                global_image_rect: egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(3024.0, 1964.0),
                ),
                is_main_window: false,
            },
        );
        surfaces.insert(
            112,
            GlobalSurfaceRect {
                display_id: 112,
                global_image_rect: egui::Rect::from_min_size(
                    egui::pos2(1408.0, -2160.0),
                    egui::vec2(3840.0, 2160.0),
                ),
                is_main_window: false,
            },
        );

        // Main (0) -> satellite (112)
        let (sid, nx, ny) =
            resolve_cross_viewport_drag_point(egui::pos2(1908.0, -1080.0), 0, &surfaces).unwrap();
        assert_eq!(sid, 112);
        assert!((nx - (500.0 / 3840.0)).abs() < 1e-4);
        assert!((ny - 0.5).abs() < 1e-4);

        // Satellite (112) -> satellite (111)
        let (sid, nx, ny) =
            resolve_cross_viewport_drag_point(egui::pos2(1512.0, 982.0), 112, &surfaces).unwrap();
        assert_eq!(sid, 111);
        assert!((nx - 0.5).abs() < 1e-4);
        assert!((ny - 0.5).abs() < 1e-4);

        // Satellite (111) -> main (0) in negative coordinate space
        let (sid, nx, ny) =
            resolve_cross_viewport_drag_point(egui::pos2(-512.0, -1080.0), 111, &surfaces).unwrap();
        assert_eq!(sid, 0);
        assert!((nx - 0.5).abs() < 1e-4);
        assert!((ny - 0.5).abs() < 1e-4);

        // Gap snap picks the closest surface (and breaks ties toward origin).
        let (sid, _, _) =
            resolve_cross_viewport_drag_point(egui::pos2(3030.0, 500.0), 0, &surfaces).unwrap();
        assert_eq!(sid, 111);

        // Translating an out-of-bounds drag move & button release on satellite 112 retargets 111.
        let mut tracker = PointerTracker::default();
        let events = vec![
            egui::Event::PointerMoved(egui::pos2(104.0, 3142.0)),
            egui::Event::PointerButton {
                pos: egui::pos2(104.0, 3142.0),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let local_rect =
            egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(3840.0, 2160.0));
        let translated = translate_satellite_viewport_events(
            &events,
            local_rect,
            112,
            Some(egui::pos2(1408.0, -2160.0)),
            &surfaces,
            &mut tracker,
            true,
        );
        assert_eq!(translated.len(), 3);
        assert!(matches!(
            translated[0],
            InputEvent::MouseMoveAbsolute {
                surface_id: 111,
                ..
            }
        ));
        assert!(matches!(
            translated[2],
            InputEvent::MouseButton {
                surface_id: 111,
                button: prismadesk_proto::MouseButton::Left,
                pressed: false,
            }
        ));

        // Focus transition within the same session while a mouse button is held preserves drag.
        let s1 = SessionId(42);
        let s2 = SessionId(99);
        assert!(should_preserve_intra_session_drag(
            InputRoute::Single(s1),
            InputRoute::Single(s1),
            1
        ));
        assert!(!should_preserve_intra_session_drag(
            InputRoute::Single(s1),
            InputRoute::Single(s2),
            1
        ));
    }
}
