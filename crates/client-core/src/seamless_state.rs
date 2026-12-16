//! Client-side Seamless RemoteApp window tree and application catalog.
//!
//! The Windows host streams incremental `SeamlessWindowEvent` updates (creation, geometry,
//! title, focus, close) over the session control channel. This module mirrors that window
//! tree on the controller, resolves owner-relative anchor offsets for transient popups, and
//! emits JSON-serializable UI notifications for the Flutter multi-window host and
//! mobile/tablet stage.
//!
//! All window metadata and focus share one `RwLock` so replacing the tree from a snapshot is
//! atomic to readers. The application catalog lives behind a separate lock and survives
//! window-tree resyncs.
use std::collections::BTreeMap;

use parking_lot::RwLock;
use prismadesk_proto::{
    RemoteAppEntry, SeamlessWindowEvent, SeamlessWindowKind, SeamlessWindowMetadata,
};
use serde::{Deserialize, Serialize};

/// Enriched client-side window descriptor including parent-relative anchor coordinates.
///
/// Anchor offsets are resolved against the current window tree when the view is built and drive
/// borderless Win32 `#32768` popup menus, ComboBox dropdowns, tooltips, and modal dialogs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnchoredWindowView {
    /// Underlying window metadata supplied by the host.
    pub meta: SeamlessWindowMetadata,
    /// True for transient child windows (`PopupMenu`, `ComboDropdown`, `Tooltip`, `Dialog`).
    pub is_transient_popup: bool,
    /// X offset relative to `owner_window_id`'s top-left corner (0 if root window or owner unknown).
    ///
    /// Computed as `meta.bounds.x - owner.bounds.x` and may be negative.
    pub parent_anchor_offset_x: i32,
    /// Y offset relative to `owner_window_id`'s top-left corner (0 if root window or owner unknown).
    ///
    /// Computed as `meta.bounds.y - owner.bounds.y` and may be negative.
    pub parent_anchor_offset_y: i32,
    /// True if `owner_window_id` is currently tracked in the active window tree.
    pub has_resolved_owner: bool,
}

/// JSON-serializable UI notifications emitted for the Flutter multi-window host and stage.
///
/// Serialized with an internal `event` tag in `snake_case`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum SeamlessUiNotification {
    /// The host published a complete Start Menu application catalog snapshot.
    AppCatalogUpdated {
        /// Remote applications currently offered by the host.
        apps: Vec<RemoteAppEntry>,
    },
    /// A remote application launch succeeded.
    AppLaunchSucceeded {
        /// Identifier of the launched application.
        app_id: String,
        /// Process ID of the launched application root.
        root_process_id: u32,
        /// Display ID of the sandbox display backing the app, if one was created.
        sandbox_display_id: Option<u32>,
    },
    /// A remote application launch failed.
    AppLaunchFailed {
        /// Identifier of the application that failed to launch.
        app_id: String,
        /// Human-readable failure reason.
        reason: String,
    },
    /// A tracked window was created, or its geometry or title changed.
    WindowUpserted {
        /// Fresh anchored view of the window.
        window: AnchoredWindowView,
    },
    /// The host reported an authoritative focus change.
    WindowFocusChanged {
        /// Newly focused window, or `None` if no tracked window is focused.
        focused_window_id: Option<u64>,
    },
    /// A tracked window was removed from the tree.
    WindowClosed {
        /// Identifier of the closed window.
        window_id: u64,
    },
}

/// Window metadata and focus, updated together under a single lock.
#[derive(Default)]
struct WindowTreeState {
    /// Tracked windows keyed by `window_id`.
    windows: BTreeMap<u64, SeamlessWindowMetadata>,
    /// Currently focused window; kept consistent with each window's `is_focused` flag.
    focused_window_id: Option<u64>,
}

/// Thread-safe client-side Seamless RemoteApp window tree and Start Menu app catalog store.
///
/// Window metadata and focus share one lock so a full-tree reconciliation is atomic to readers.
/// The application catalog has an independent lifetime and is not cleared by window resyncs.
/// All methods are safe to call concurrently from session tasks and UI/FFI threads.
pub struct SeamlessStateStore {
    tree: RwLock<WindowTreeState>,
    app_catalog: RwLock<Vec<RemoteAppEntry>>,
}

impl Default for SeamlessStateStore {
    /// Creates an empty store.
    fn default() -> Self {
        Self::new()
    }
}

impl SeamlessStateStore {
    /// Creates an empty store with no windows and an empty application catalog.
    pub fn new() -> Self {
        Self {
            tree: RwLock::new(WindowTreeState::default()),
            app_catalog: RwLock::new(Vec::new()),
        }
    }

    /// Returns `true` for window kinds that are transient popups anchored to an owner window.
    ///
    /// Matches `PopupMenu`, `ComboDropdown`, `Tooltip`, and `Dialog`; returns `false` for all
    /// other kinds.
    pub fn is_transient_kind(kind: SeamlessWindowKind) -> bool {
        matches!(
            kind,
            SeamlessWindowKind::PopupMenu
                | SeamlessWindowKind::ComboDropdown
                | SeamlessWindowKind::Tooltip
                | SeamlessWindowKind::Dialog
        )
    }

    /// Computes `(offset_x, offset_y, has_resolved_owner)` relative to the owner's top-left corner.
    ///
    /// Returns `(0, 0, false)` when `owner_window_id` is `0` (no owner) or the owner is not
    /// present in `windows`.
    fn anchor_offset(
        windows: &BTreeMap<u64, SeamlessWindowMetadata>,
        meta: &SeamlessWindowMetadata,
    ) -> (i32, i32, bool) {
        if meta.owner_window_id == 0 {
            return (0, 0, false);
        }
        if let Some(owner) = windows.get(&meta.owner_window_id) {
            let dx = meta.bounds.x - owner.bounds.x;
            let dy = meta.bounds.y - owner.bounds.y;
            (dx, dy, true)
        } else {
            (0, 0, false)
        }
    }

    /// Builds an [`AnchoredWindowView`] for `meta`, resolving its owner anchor against `windows`.
    fn build_anchored_view(
        windows: &BTreeMap<u64, SeamlessWindowMetadata>,
        meta: SeamlessWindowMetadata,
    ) -> AnchoredWindowView {
        let (dx, dy, has_owner) = Self::anchor_offset(windows, &meta);
        let is_transient_popup = Self::is_transient_kind(meta.kind);
        AnchoredWindowView {
            meta,
            is_transient_popup,
            parent_anchor_offset_x: dx,
            parent_anchor_offset_y: dy,
            has_resolved_owner: has_owner,
        }
    }

    /// Computes parent-relative `(offset_x, offset_y, has_resolved_owner)` for a window.
    ///
    /// Reads the current tree under a shared lock; returns `(0, 0, false)` when the window has no
    /// owner or the owner is not tracked.
    pub fn compute_anchor_offset(&self, meta: &SeamlessWindowMetadata) -> (i32, i32, bool) {
        Self::anchor_offset(&self.tree.read().windows, meta)
    }

    /// Applies an inbound `SeamlessWindowEvent` from the Windows Host and returns UI notifications.
    ///
    /// Window events are applied under the tree write lock in arrival order. `WindowCreated` and
    /// `WindowFocusChanged` normalize every window's `is_focused` flag against the stored focus.
    /// `WindowGeometryChanged` updates bounds and z-order and re-emits every tracked direct child
    /// owned by the moved window so popup anchors stay correct. Closing the focused window clears
    /// the stored focus without emitting a focus notification of its own. Geometry and title
    /// updates for unknown window ids are ignored and produce no notifications.
    pub fn apply_event(&self, event: SeamlessWindowEvent) -> Vec<SeamlessUiNotification> {
        match event {
            SeamlessWindowEvent::AppCatalogUpdated { apps } => {
                *self.app_catalog.write() = apps.clone();
                vec![SeamlessUiNotification::AppCatalogUpdated { apps }]
            }
            SeamlessWindowEvent::AppLaunchSucceeded {
                app_id,
                root_process_id,
                sandbox_display_id,
            } => vec![SeamlessUiNotification::AppLaunchSucceeded {
                app_id,
                root_process_id,
                sandbox_display_id,
            }],
            SeamlessWindowEvent::AppLaunchFailed { app_id, reason } => {
                vec![SeamlessUiNotification::AppLaunchFailed { app_id, reason }]
            }
            SeamlessWindowEvent::WindowCreated { meta } => {
                let window_id = meta.window_id;
                let mut tree = self.tree.write();
                if meta.is_focused {
                    tree.focused_window_id = Some(window_id);
                }
                tree.windows.insert(window_id, meta);
                let focused_window_id = tree.focused_window_id;
                for (id, window) in tree.windows.iter_mut() {
                    window.is_focused = focused_window_id == Some(*id);
                }
                let view =
                    Self::build_anchored_view(&tree.windows, tree.windows[&window_id].clone());
                vec![SeamlessUiNotification::WindowUpserted { window: view }]
            }
            SeamlessWindowEvent::WindowGeometryChanged {
                window_id,
                bounds,
                z_order,
            } => {
                let mut tree = self.tree.write();
                let mut notifications = Vec::new();
                let updated_meta = if let Some(entry) = tree.windows.get_mut(&window_id) {
                    entry.bounds = bounds;
                    entry.z_order = z_order;
                    Some(entry.clone())
                } else {
                    None
                };

                if let Some(meta) = updated_meta {
                    notifications.push(SeamlessUiNotification::WindowUpserted {
                        window: Self::build_anchored_view(&tree.windows, meta),
                    });
                    // Recompute parent-relative anchor offsets for any active popups/dialogs owned
                    // by this window.
                    let owned_children: Vec<SeamlessWindowMetadata> = tree
                        .windows
                        .values()
                        .filter(|entry| entry.owner_window_id == window_id)
                        .cloned()
                        .collect();
                    for child in owned_children {
                        notifications.push(SeamlessUiNotification::WindowUpserted {
                            window: Self::build_anchored_view(&tree.windows, child),
                        });
                    }
                }
                notifications
            }
            SeamlessWindowEvent::WindowTitleChanged { window_id, title } => {
                let mut tree = self.tree.write();
                let updated_meta = if let Some(entry) = tree.windows.get_mut(&window_id) {
                    entry.title = title;
                    Some(entry.clone())
                } else {
                    None
                };
                updated_meta
                    .map(|meta| {
                        vec![SeamlessUiNotification::WindowUpserted {
                            window: Self::build_anchored_view(&tree.windows, meta),
                        }]
                    })
                    .unwrap_or_default()
            }
            SeamlessWindowEvent::WindowFocusChanged { focused_window_id } => {
                let mut tree = self.tree.write();
                tree.focused_window_id = focused_window_id;
                for (id, window) in tree.windows.iter_mut() {
                    window.is_focused = focused_window_id == Some(*id);
                }
                vec![SeamlessUiNotification::WindowFocusChanged { focused_window_id }]
            }
            SeamlessWindowEvent::WindowClosed { window_id } => {
                let mut tree = self.tree.write();
                tree.windows.remove(&window_id);
                if tree.focused_window_id == Some(window_id) {
                    tree.focused_window_id = None;
                }
                // The host emits the authoritative focus event after this close in the same diff.
                vec![SeamlessUiNotification::WindowClosed { window_id }]
            }
        }
    }

    /// Atomically replaces the complete window tree from an authoritative host snapshot.
    ///
    /// This is the recovery primitive for reconnects and dropped incremental events: windows absent
    /// from the snapshot are closed, surviving windows are refreshed, and owner/focus derivatives
    /// are
    /// recomputed before any reader can observe the new tree. The application catalog is preserved.
    ///
    /// Duplicate `window_id` entries collapse to the last one. Focus is taken from the entry with
    /// `is_focused` set and the smallest `(z_order, window_id)` pair (`z_order = 0` is frontmost).
    /// Notifications are ordered as `WindowClosed` for stale ids in ascending id order, then
    /// `WindowUpserted` for every snapshot window back-to-front, then a `WindowFocusChanged` only
    /// when focus actually changed.
    pub fn replace_window_tree(
        &self,
        windows: Vec<SeamlessWindowMetadata>,
    ) -> Vec<SeamlessUiNotification> {
        let mut next_windows: BTreeMap<u64, SeamlessWindowMetadata> = windows
            .into_iter()
            .map(|meta| (meta.window_id, meta))
            .collect();
        let focused_window_id = next_windows
            .values()
            .filter(|meta| meta.is_focused)
            .min_by_key(|meta| (meta.z_order, meta.window_id))
            .map(|meta| meta.window_id);
        for (id, meta) in next_windows.iter_mut() {
            meta.is_focused = focused_window_id == Some(*id);
        }

        let mut tree = self.tree.write();
        let previous_focus = tree.focused_window_id;
        let stale_ids: Vec<u64> = tree
            .windows
            .keys()
            .filter(|id| !next_windows.contains_key(id))
            .copied()
            .collect();

        let mut notifications: Vec<SeamlessUiNotification> = stale_ids
            .into_iter()
            .map(|window_id| SeamlessUiNotification::WindowClosed { window_id })
            .collect();
        let mut views: Vec<AnchoredWindowView> = next_windows
            .values()
            .cloned()
            .map(|meta| Self::build_anchored_view(&next_windows, meta))
            .collect();
        views.sort_by_key(|view| (std::cmp::Reverse(view.meta.z_order), view.meta.window_id));
        notifications.extend(
            views
                .into_iter()
                .map(|window| SeamlessUiNotification::WindowUpserted { window }),
        );

        tree.windows = next_windows;
        tree.focused_window_id = focused_window_id;
        if previous_focus != focused_window_id {
            notifications.push(SeamlessUiNotification::WindowFocusChanged { focused_window_id });
        }
        notifications
    }

    /// Returns an anchored view of `window_id`, or `None` if it is not tracked.
    pub fn get_window(&self, window_id: u64) -> Option<AnchoredWindowView> {
        let tree = self.tree.read();
        tree.windows
            .get(&window_id)
            .cloned()
            .map(|meta| Self::build_anchored_view(&tree.windows, meta))
    }

    /// Returns all currently tracked windows sorted from back-to-front.
    ///
    /// Windows are ordered by descending `z_order`, then ascending `window_id`. On Windows,
    /// `EnumWindows` reports `z_order = 0` as the frontmost window, so descending `z_order` is
    /// back-to-front paint order.
    pub fn snapshot_windows(&self) -> Vec<AnchoredWindowView> {
        let tree = self.tree.read();
        let mut views: Vec<AnchoredWindowView> = tree
            .windows
            .values()
            .cloned()
            .map(|meta| Self::build_anchored_view(&tree.windows, meta))
            .collect();
        views.sort_by_key(|view| (std::cmp::Reverse(view.meta.z_order), view.meta.window_id));
        views
    }

    /// Returns a cloned snapshot of the Start Menu application catalog.
    pub fn app_catalog(&self) -> Vec<RemoteAppEntry> {
        self.app_catalog.read().clone()
    }

    /// Returns the currently focused window id, if any.
    pub fn focused_window_id(&self) -> Option<u64> {
        self.tree.read().focused_window_id
    }

    /// Clears all tracked windows, focus, and the application catalog without emitting
    /// notifications.
    pub fn clear(&self) {
        let mut tree = self.tree.write();
        tree.windows.clear();
        tree.focused_window_id = None;
        drop(tree);
        self.app_catalog.write().clear();
    }
}
