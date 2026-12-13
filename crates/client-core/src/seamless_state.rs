use dashmap::DashMap;
use parking_lot::RwLock;
use prismadesk_proto::{
    RemoteAppEntry, SeamlessWindowEvent, SeamlessWindowKind, SeamlessWindowMetadata,
};
use serde::{Deserialize, Serialize};

/// Enriched client-side window descriptor including parent-relative anchor coordinates
/// for borderless Win32 `#32768` popup menus, ComboBox dropdowns, tooltips, and modal dialogs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnchoredWindowView {
    pub meta: SeamlessWindowMetadata,
    /// True for transient child windows (`PopupMenu`, `ComboDropdown`, `Tooltip`, `Dialog`).
    pub is_transient_popup: bool,
    /// X offset relative to `owner_window_id`'s top-left corner (0 if root window or owner unknown).
    pub parent_anchor_offset_x: i32,
    /// Y offset relative to `owner_window_id`'s top-left corner (0 if root window or owner unknown).
    pub parent_anchor_offset_y: i32,
    /// True if `owner_window_id` is currently tracked in the active window tree.
    pub has_resolved_owner: bool,
}

/// JSON-serializable UI notifications emitted to Flutter desktop multi-window host & mobile/tablet stage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum SeamlessUiNotification {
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
    WindowUpserted {
        window: AnchoredWindowView,
    },
    WindowFocusChanged {
        focused_window_id: Option<u64>,
    },
    WindowClosed {
        window_id: u64,
    },
}

/// Thread-safe client-side Seamless RemoteApp window tree and Start Menu app catalog store.
pub struct SeamlessStateStore {
    windows: DashMap<u64, SeamlessWindowMetadata>,
    app_catalog: RwLock<Vec<RemoteAppEntry>>,
    focused_window_id: RwLock<Option<u64>>,
}

impl Default for SeamlessStateStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SeamlessStateStore {
    pub fn new() -> Self {
        Self {
            windows: DashMap::new(),
            app_catalog: RwLock::new(Vec::new()),
            focused_window_id: RwLock::new(None),
        }
    }

    pub fn is_transient_kind(kind: SeamlessWindowKind) -> bool {
        matches!(
            kind,
            SeamlessWindowKind::PopupMenu
                | SeamlessWindowKind::ComboDropdown
                | SeamlessWindowKind::Tooltip
                | SeamlessWindowKind::Dialog
        )
    }

    /// Computes parent-relative `(offset_x, offset_y, has_resolved_owner)` for a window.
    pub fn compute_anchor_offset(&self, meta: &SeamlessWindowMetadata) -> (i32, i32, bool) {
        if meta.owner_window_id == 0 {
            return (0, 0, false);
        }
        if let Some(owner) = self.windows.get(&meta.owner_window_id) {
            let dx = meta.bounds.x - owner.bounds.x;
            let dy = meta.bounds.y - owner.bounds.y;
            (dx, dy, true)
        } else {
            (0, 0, false)
        }
    }

    fn build_anchored_view(&self, meta: SeamlessWindowMetadata) -> AnchoredWindowView {
        let (dx, dy, has_owner) = self.compute_anchor_offset(&meta);
        let is_transient_popup = Self::is_transient_kind(meta.kind);
        AnchoredWindowView {
            meta,
            is_transient_popup,
            parent_anchor_offset_x: dx,
            parent_anchor_offset_y: dy,
            has_resolved_owner: has_owner,
        }
    }

    /// Applies an inbound `SeamlessWindowEvent` from the Windows Host and returns structured UI notifications.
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
                if meta.is_focused {
                    *self.focused_window_id.write() = Some(meta.window_id);
                }
                self.windows.insert(meta.window_id, meta.clone());
                let view = self.build_anchored_view(meta);
                vec![SeamlessUiNotification::WindowUpserted { window: view }]
            }
            SeamlessWindowEvent::WindowGeometryChanged {
                window_id,
                bounds,
                z_order,
            } => {
                let mut notifications = Vec::new();
                let updated_meta = if let Some(mut entry) = self.windows.get_mut(&window_id) {
                    entry.bounds = bounds;
                    entry.z_order = z_order;
                    Some(entry.clone())
                } else {
                    None
                };

                if let Some(meta) = updated_meta {
                    notifications.push(SeamlessUiNotification::WindowUpserted {
                        window: self.build_anchored_view(meta),
                    });
                    // Recompute parent-relative anchor offsets for any active popups/dialogs owned by this window
                    let owned_children: Vec<SeamlessWindowMetadata> = self
                        .windows
                        .iter()
                        .filter(|entry| entry.value().owner_window_id == window_id)
                        .map(|entry| entry.value().clone())
                        .collect();
                    for child in owned_children {
                        notifications.push(SeamlessUiNotification::WindowUpserted {
                            window: self.build_anchored_view(child),
                        });
                    }
                }
                notifications
            }
            SeamlessWindowEvent::WindowTitleChanged { window_id, title } => {
                let updated_meta = if let Some(mut entry) = self.windows.get_mut(&window_id) {
                    entry.title = title;
                    Some(entry.clone())
                } else {
                    None
                };
                if let Some(meta) = updated_meta {
                    vec![SeamlessUiNotification::WindowUpserted {
                        window: self.build_anchored_view(meta),
                    }]
                } else {
                    Vec::new()
                }
            }
            SeamlessWindowEvent::WindowFocusChanged { focused_window_id } => {
                *self.focused_window_id.write() = focused_window_id;
                for mut entry in self.windows.iter_mut() {
                    entry.is_focused = Some(*entry.key()) == focused_window_id;
                }
                vec![SeamlessUiNotification::WindowFocusChanged { focused_window_id }]
            }
            SeamlessWindowEvent::WindowClosed { window_id } => {
                self.windows.remove(&window_id);
                let mut focused = self.focused_window_id.write();
                if *focused == Some(window_id) {
                    *focused = None;
                }
                vec![SeamlessUiNotification::WindowClosed { window_id }]
            }
        }
    }

    pub fn get_window(&self, window_id: u64) -> Option<AnchoredWindowView> {
        self.windows
            .get(&window_id)
            .map(|entry| self.build_anchored_view(entry.value().clone()))
    }

    /// Returns all currently tracked windows sorted from back-to-front by `z_order` (then `window_id`).
    pub fn snapshot_windows(&self) -> Vec<AnchoredWindowView> {
        let mut views: Vec<AnchoredWindowView> = self
            .windows
            .iter()
            .map(|entry| self.build_anchored_view(entry.value().clone()))
            .collect();
        views.sort_by_key(|v| (v.meta.z_order, v.meta.window_id));
        views
    }

    pub fn app_catalog(&self) -> Vec<RemoteAppEntry> {
        self.app_catalog.read().clone()
    }

    pub fn focused_window_id(&self) -> Option<u64> {
        *self.focused_window_id.read()
    }

    pub fn clear(&self) {
        self.windows.clear();
        self.app_catalog.write().clear();
        *self.focused_window_id.write() = None;
    }
}
