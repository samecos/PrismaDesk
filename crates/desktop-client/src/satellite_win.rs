//! Native Win32 + D3D11 / DXGI flip-model windows for remote displays.
//!
//! Spawns one lightweight native Win32 window per remote `display_id` / `track_id` positioned
//! automatically across local physical monitors (`EnumDisplayMonitors`), backed by a
//! `DXGI_SWAP_EFFECT_FLIP_DISCARD` SwapChain running unlocked (`SyncInterval = 0` +
//! `DXGI_PRESENT_ALLOW_TEARING` when `IDXGIFactory5` reports tearing support),
//! native `HCURSOR` rendering (`CreateIconIndirect`),
//! and per-screen `surface_id`-tagged mouse & keyboard capture.
//!
//! # Role
//!
//! This module backs the desktop client's "native multi-screen satellite windows" mode: instead
//! of drawing remote video inside the egui viewer panel, `ui.rs` creates a
//! `SatelliteWindowManager` and calls `SatelliteWindowManager::sync_topology` to pop one
//! borderless-capable OS window per remote display. Each window owns a D3D11 device, a flip-model
//! SwapChain and a dedicated message-loop thread. Decoded RGBA frames from the client-core video
//! pipeline arrive through the `RgbaFrameSink` returned by
//! `SatelliteWindowManager::make_frame_sink` (or the explicit `present_rgba*` methods), and
//! local mouse/keyboard input in a satellite window is reported back as
//! `SatelliteInputEvent` values on the channel supplied to `SatelliteWindowManager::new`.
//!
//! # Threading and state
//!
//! All Win32 window state (HWND, `WNDPROC` state, D3D11 device/context and SwapChain) is owned by
//! the window's own thread, created in `imp::SatelliteWindowWorker::spawn`. Other threads
//! communicate with it through an `Arc`-shared mailbox of atomics, a single-slot latest-frame
//! slot, a command vector and a condition variable; `PostMessageW` with module-private
//! `WM_APP` messages wakes the loop. Cursor bitmaps and frames are copied into the mailbox, so
//! callers never need to keep the source buffers alive.
//!
//! # Platform support
//!
//! On Windows the module compiles `imp` and creates real HWNDs and D3D11 SwapChains. On other
//! platforms `imp` is not compiled and `SatelliteWindowManager` degrades to a stub that
//! reports no monitors, no active windows and accepts presentation calls as no-ops.

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender};

use prismadesk_proto::{DisplayDescriptor, DisplayMappingReport, InputEvent};

use crate::decode::{RgbaFrameSink, RgbaFrameView};

/// Virtual-desktop screen rectangle published by a native satellite window for cross-screen drags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SatelliteScreenRect {
    pub surface_id: u64,
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// Resolves a virtual-desktop screen coordinate during an active native satellite drag, preferring
/// the sibling window containing `(screen_x, screen_y)` and otherwise clamping to the nearest one.
pub(crate) fn resolve_native_satellite_drag_target(
    screen_x: i32,
    screen_y: i32,
    origin_surface_id: u64,
    siblings: &BTreeMap<u32, SatelliteScreenRect>,
) -> Option<(u64, f32, f32)> {
    let normalize = |r: &SatelliteScreenRect| -> (f32, f32) {
        let w = (r.right - r.left).max(1) as f64;
        let h = (r.bottom - r.top).max(1) as f64;
        let nx = ((screen_x - r.left) as f64 / w).clamp(0.0, 1.0) as f32;
        let ny = ((screen_y - r.top) as f64 / h).clamp(0.0, 1.0) as f32;
        (nx, ny)
    };

    for r in siblings.values() {
        if r.right > r.left
            && r.bottom > r.top
            && screen_x >= r.left
            && screen_x < r.right
            && screen_y >= r.top
            && screen_y < r.bottom
        {
            let (nx, ny) = normalize(r);
            return Some((r.surface_id, nx, ny));
        }
    }

    let mut best: Option<(i64, bool, &SatelliteScreenRect)> = None;
    for r in siblings.values() {
        if r.right <= r.left || r.bottom <= r.top {
            continue;
        }
        let cx = screen_x.clamp(r.left, r.right) as i64;
        let cy = screen_y.clamp(r.top, r.bottom) as i64;
        let dx = screen_x as i64 - cx;
        let dy = screen_y as i64 - cy;
        let dist_sq = dx * dx + dy * dy;
        let is_origin = r.surface_id == origin_surface_id;
        let replace = match best {
            None => true,
            Some((best_d, best_origin, _)) => {
                dist_sq < best_d || (dist_sq == best_d && is_origin && !best_origin)
            }
        };
        if replace {
            best = Some((dist_sq, is_origin, r));
        }
    }
    let (_, _, target) = best?;
    let (nx, ny) = normalize(target);
    Some((target.surface_id, nx, ny))
}

/// Specification for one remote display satellite window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SatelliteDisplaySpec {
    /// Remote display identifier; also used as the window's map key and `surface_id` source.
    pub display_id: u32,
    /// Media track carrying this display's video stream.
    pub track_id: u16,
    /// Decoder generation of the track bound to this window.
    ///
    /// Reusing a window for a different track id or decoder generation starts a fresh window
    /// generation and resets its present receipts.
    pub track_generation: u64,
    /// Human-readable remote display name from the topology descriptor.
    pub name: String,
    /// Native frame width in pixels, at least 1.
    pub width: u32,
    /// Native frame height in pixels, at least 1.
    pub height: u32,
    /// Remote display refresh rate in hertz, or zero if unknown.
    pub refresh_hz: u16,
}

impl SatelliteDisplaySpec {
    /// Returns the OS window title shown for this satellite window.
    pub fn window_title(&self) -> String {
        if self.refresh_hz == 0 {
            return format!(
                "PrismaDesk Screen #{} — {}x{}",
                self.display_id, self.width, self.height
            );
        }
        format!(
            "PrismaDesk Screen #{} — {}x{} @ {}Hz",
            self.display_id, self.width, self.height, self.refresh_hz
        )
    }

    /// Keeps the host's refresh rate and prevents zero-sized windows.
    pub fn from_descriptor(desc: &DisplayDescriptor, track_id: u16, track_generation: u64) -> Self {
        Self {
            display_id: desc.display_id,
            track_id,
            track_generation,
            name: desc.name.clone(),
            width: desc.width.max(1),
            height: desc.height.max(1),
            refresh_hz: desc.refresh_hz,
        }
    }
}

/// Decoded RGBA8888 cursor shape bitmap for hardware Win32 `HCURSOR` creation.
#[derive(Debug, Clone)]
pub struct SatelliteCursorBitmap {
    /// Cursor width in pixels.
    pub width: u16,
    /// Cursor height in pixels.
    pub height: u16,
    /// Hotspot X offset in pixels, clamped to `width - 1` before use.
    pub hotspot_x: u16,
    /// Hotspot Y offset in pixels, clamped to `height - 1` before use.
    pub hotspot_y: u16,
    /// Row-major RGBA8 pixels, `width * height * 4` bytes.
    pub rgba: Vec<u8>,
}

/// Fast-path cursor update routed to the matching satellite window.
#[derive(Debug, Clone)]
pub struct SatelliteCursorUpdate {
    /// Target surface identifier; cast to `u32` to find the satellite window by display ID.
    pub surface_id: u64,
    /// Cursor X position reported by the host, passed through for diagnostics only.
    pub x: i32,
    /// Cursor Y position reported by the host, passed through for diagnostics only.
    pub y: i32,
    /// Whether the OS cursor should be shown while over the client area.
    pub visible: bool,
    /// Hash identifying `shape` in the per-window `HCURSOR` cache.
    pub shape_hash: u64,
    /// New cursor bitmap, if the shape changed; `None` reuses the cached cursor for
    /// `shape_hash` (or leaves the current cursor untouched if it is not cached).
    pub shape: Option<SatelliteCursorBitmap>,
}

/// Owned native cursor handle stored in the per-window FIFO cache.
///
/// The raw handle is copied out for `SetCursor`; the owned value destroys the native resource
/// when its cache entry is evicted, replaced, or cleared during teardown.
trait OwnedCursorHandle: Sized {
    /// Copyable native handle used by the window procedure.
    type Raw: Copy + PartialEq;

    /// Creates an owned handle from a decoded bitmap, returning `None` when invalid or on
    /// native resource creation failure.
    fn create(bitmap: &SatelliteCursorBitmap) -> Option<Self>;

    /// Returns the raw native handle.
    fn raw(&self) -> Self::Raw;
}

/// Per-window satellite cursor visibility and shape-handle cache.
///
/// The cache follows the same 64-entry FIFO policy as the host sender and UI receiver: a new
/// shape hash at capacity evicts exactly the oldest entry (destroying its native handle), and
/// existing entries keep their insertion order. An update whose shape hash is not cached always
/// selects `default_arrow` instead of leaving a stale cursor active.
struct SatelliteCursorState<T: OwnedCursorHandle> {
    /// Whether the remote host currently wants the cursor visible.
    visible: bool,
    /// Raw handle currently selected for `WM_SETCURSOR`.
    current: T::Raw,
    /// Shared stock arrow used as the default and cache-miss fallback.
    default_arrow: T::Raw,
    /// Owned handle FIFO keyed by shape hash (capacity 64 by default).
    cache: crate::ui::cursor_cache::CursorShapeFifo<T>,
}

impl<T: OwnedCursorHandle> SatelliteCursorState<T> {
    /// Creates an empty cursor state selecting `default_arrow`.
    fn new(default_arrow: T::Raw) -> Self {
        Self {
            visible: true,
            current: default_arrow,
            default_arrow,
            cache: crate::ui::cursor_cache::CursorShapeFifo::default(),
        }
    }

    /// Applies one cursor update, caching a new bitmap when present and selecting the cached
    /// handle for its hash or falling back to the default arrow on a miss.
    fn apply(&mut self, cur: &SatelliteCursorUpdate) {
        self.visible = cur.visible;
        if let Some(bitmap) = &cur.shape
            && self.cache.get(cur.shape_hash).is_none()
            && let Some(handle) = T::create(bitmap)
        {
            if let Some((_evicted_hash, evicted)) = self.cache.insert(cur.shape_hash, handle) {
                if self.current == evicted.raw() {
                    self.current = self.default_arrow;
                }
                // `evicted` drops here, releasing its native icon handle.
            }
        }
        self.current = self
            .cache
            .get(cur.shape_hash)
            .map(|cached| cached.raw())
            .unwrap_or(self.default_arrow);
    }

    /// Returns whether the host currently wants the cursor shown.
    fn visible(&self) -> bool {
        self.visible
    }

    /// Returns the raw handle selected for the current shape or the default arrow fallback.
    fn current(&self) -> T::Raw {
        self.current
    }

    /// Returns the stock default arrow cursor handle (used in letterbox margins).
    fn default_arrow(&self) -> T::Raw {
        self.default_arrow
    }

    /// Drops every cached shape handle and restores the default arrow.
    fn clear(&mut self) {
        self.cache.clear();
        self.current = self.default_arrow;
    }

    /// Returns the number of cached shape handles.
    #[cfg(test)]
    fn cached_len(&self) -> usize {
        self.cache.len()
    }

    /// Returns whether `shape_hash` has a cached handle.
    #[cfg(test)]
    fn is_cached(&self, shape_hash: u64) -> bool {
        self.cache.get(shape_hash).is_some()
    }
}

/// Stable identity plus full rectangle of one local physical monitor.
///
/// Two placements compare equal only when the same physical display identity still occupies the
/// same virtual-desktop rectangle, so a reused slot that now holds another monitor or a moved or
/// resized monitor is detected and its satellite window respawned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MonitorPlacement {
    /// Stable hash of the OS device name, or 0 for a synthetic headless monitor.
    pub device_id: u64,
    /// Left edge of the monitor rectangle in virtual-screen pixels.
    pub left: i32,
    /// Top edge of the monitor rectangle.
    pub top: i32,
    /// Monitor width in pixels.
    pub width: u32,
    /// Monitor height in pixels.
    pub height: u32,
}

/// Local physical monitor geometry discovered via `EnumDisplayMonitors`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalMonitorRect {
    /// Stable hash of the OS device name, or 0 for the synthetic headless monitor.
    pub device_id: u64,
    /// Left edge of the full monitor rectangle in virtual-screen pixels.
    pub left: i32,
    /// Top edge of the full monitor rectangle in virtual-screen pixels.
    pub top: i32,
    /// Right edge of the full monitor rectangle in virtual-screen pixels (exclusive).
    pub right: i32,
    /// Bottom edge of the full monitor rectangle in virtual-screen pixels (exclusive).
    pub bottom: i32,
    /// Left edge of the monitor work area (excluding taskbar and app bars).
    pub work_left: i32,
    /// Top edge of the monitor work area.
    pub work_top: i32,
    /// Right edge of the monitor work area (exclusive).
    pub work_right: i32,
    /// Bottom edge of the monitor work area (exclusive).
    pub work_bottom: i32,
    /// Whether Windows reports this monitor as the primary monitor.
    pub is_primary: bool,
    /// Original OS monitor index matching `winit`'s `available_monitors()` order (used on macOS
    /// for `ViewportCommand::SetMonitor`).
    pub os_monitor_index: Option<usize>,
}

impl LocalMonitorRect {
    /// Returns the identity and geometry key used to decide whether a window can be reused.
    pub fn placement(&self) -> MonitorPlacement {
        MonitorPlacement {
            device_id: self.device_id,
            left: self.left,
            top: self.top,
            width: self.width(),
            height: self.height(),
        }
    }

    /// Returns the full monitor width in pixels, clamped to at least 1.
    pub fn width(&self) -> u32 {
        (self.right - self.left).max(1) as u32
    }

    /// Returns the full monitor height in pixels, clamped to at least 1.
    pub fn height(&self) -> u32 {
        (self.bottom - self.top).max(1) as u32
    }

    /// Returns the work-area width in pixels, clamped to at least 1.
    pub fn work_width(&self) -> u32 {
        (self.work_right - self.work_left).max(1) as u32
    }

    /// Returns the work-area height in pixels, clamped to at least 1.
    pub fn work_height(&self) -> u32 {
        (self.work_bottom - self.work_top).max(1) as u32
    }
}

/// Hashes a NUL-terminated UTF-16 OS device name into a stable 64-bit monitor identity.
///
/// Uses FNV-1a over the code units before the first NUL so the same physical output keeps
/// the same identity across enumeration calls even when its rectangle changes.
pub fn hash_device_name(name: &[u16]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &unit in name {
        if unit == 0 {
            break;
        }
        for byte in unit.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    hash
}

/// Events emitted by satellite windows back to the session controller.
///
/// Every event carries the unique `generation` of the window instance that emitted it so
/// stale events from a replaced or closed window can never affect its successor.
#[derive(Debug, Clone, PartialEq)]
pub enum SatelliteInputEvent {
    /// Mouse move / button / wheel / scancode tagged with `surface_id` (`display_id as u64`).
    /// `surface_id` duplicates the target surface stored inside `event` for quick routing.
    /// `generation` is the track-binding window generation; `lifecycle` identifies the window
    /// instance and is unchanged when a reused window is rebound to another track.
    Input {
        surface_id: u64,
        generation: u64,
        lifecycle: u64,
        event: InputEvent,
    },
    /// User toggled borderless fullscreen (`Ctrl+Alt+Shift+F`) on a satellite window;
    /// `display_id` is the window's display and `fullscreen` is the new state.
    FullscreenToggled {
        display_id: u32,
        generation: u64,
        lifecycle: u64,
        fullscreen: bool,
    },
    /// User closed a satellite window (`WM_CLOSE`); the window thread then exits and the
    /// manager should drop the worker via `close_window(display_id)`.
    WindowClosed {
        display_id: u32,
        generation: u64,
        lifecycle: u64,
    },
    /// Focus entered (`focused = true`) or left (`focused = false`) a satellite window.
    FocusChanged {
        display_id: u32,
        generation: u64,
        lifecycle: u64,
        focused: bool,
    },
}

/// Local ordering metadata; only the payload is ever forwarded to a remote session.
pub(crate) struct SequencedSatelliteEvent {
    sequence: u64,
    pub event: SatelliteInputEvent,
}

// Serialize stamping and enqueueing with the frame snapshot. Otherwise a sender could
// reserve an earlier number but publish it only after a later event was already drained.
static SATELLITE_SEQUENCE: parking_lot::Mutex<u64> = parking_lot::Mutex::new(0);

#[derive(Clone)]
struct SatelliteEventSender {
    tx: Sender<SequencedSatelliteEvent>,
    waker: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl SatelliteEventSender {
    fn new(tx: Sender<SequencedSatelliteEvent>) -> Self {
        Self { tx, waker: None }
    }

    fn set_waker(&mut self, waker: Arc<dyn Fn() + Send + Sync>) {
        self.waker = Some(waker);
    }

    fn emit(&self, event: SatelliteInputEvent) {
        let sent = {
            let mut sequence = SATELLITE_SEQUENCE.lock();
            *sequence += 1;
            self.tx.send(SequencedSatelliteEvent {
                sequence: *sequence,
                event,
            })
        };
        if sent.is_ok()
            && let Some(waker) = &self.waker
        {
            waker();
        }
    }
}

/// Take one consistent snapshot across session channels, then sort outside the lock.
pub(crate) fn drain_satellite_events<'a>(
    sources: impl IntoIterator<Item = (usize, &'a Receiver<SequencedSatelliteEvent>)>,
) -> Vec<(usize, SequencedSatelliteEvent)> {
    let mut events = Vec::new();
    {
        let _snapshot = SATELLITE_SEQUENCE.lock();
        for (idx, rx) in sources {
            events.extend(rx.try_iter().map(|event| (idx, event)));
        }
    }
    events.sort_unstable_by_key(|(_, event)| event.sequence);
    events
}

/// Live DXGI SwapChain presentation telemetry for a satellite window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SwapChainTelemetry {
    /// Remote display identifier this snapshot describes.
    pub display_id: u32,
    /// Unique generation of the satellite window instance that produced this receipt.
    pub generation: u64,
    /// Current client-area width in pixels.
    pub window_width: u32,
    /// Current client-area height in pixels.
    pub window_height: u32,
    /// Width of the most recently presented frame in pixels.
    pub frame_width: u32,
    /// Height of the most recently presented frame in pixels.
    pub frame_height: u32,
    /// Whether the SwapChain was created with `ALLOW_TEARING` (unlocked presentation).
    pub allow_tearing: bool,
    /// Always `true`; the presenter only ever creates `DXGI_SWAP_EFFECT_FLIP_DISCARD` chains.
    pub swap_effect_flip_discard: bool,
    /// Whether the last frame took the direct 1:1 `CopyResource` path (no shader scaling).
    pub direct_copy_1to1: bool,
    /// Whether the window is currently in borderless fullscreen.
    pub fullscreen: bool,
    /// Cumulative count of successfully presented frames.
    pub frames_presented: u64,
    /// Capture timestamp in microseconds of the last presented frame (0 until the first frame).
    pub last_capture_pts_us: u64,
}

/// Computes an aspect-preserving `(x, y, width, height)` viewport inside `(win_w, win_h)`.
///
/// The frame is centered and letterboxed/pillarboxed within the client area; all values are in
/// client pixels as `f32`. Returns the full client rectangle when the window and frame sizes match
/// exactly, and clamps zero dimensions to 1 to avoid degenerate div-by-zero math.
pub fn compute_aspect_viewport(
    win_w: u32,
    win_h: u32,
    frame_w: u32,
    frame_h: u32,
) -> (f32, f32, f32, f32) {
    let ww = win_w.max(1) as f32;
    let wh = win_h.max(1) as f32;
    let fw = frame_w.max(1) as f32;
    let fh = frame_h.max(1) as f32;

    if win_w == frame_w && win_h == frame_h {
        return (0.0, 0.0, ww, wh);
    }
    let scale = (ww / fw).min(wh / fh);
    let vw = (fw * scale).round().clamp(1.0, ww);
    let vh = (fh * scale).round().clamp(1.0, wh);
    let vx = ((ww - vw) * 0.5).floor().max(0.0);
    let vy = ((wh - vh) * 0.5).floor().max(0.0);
    (vx, vy, vw, vh)
}

/// Maps client-area pixel `(px, py)` against an aspect-preserved viewport `(vx, vy, vw, vh)` into
/// normalized `[0.0, 1.0]` coordinates (`None` when outside letterbox/pillarbox video bounds).
///
/// Returns `None` for a degenerate viewport, and also for points outside the `[vx, vx + vw) x
/// [vy, vy + vh)` pixel grid unless `clamp_outside` is `true`, in which case out-of-bounds points
/// are clamped to the nearest edge (used while a mouse button is held so drags keep reporting
/// inside the remote screen). Uses `(vw - 1)` / `(vh - 1)` so the rightmost/bottommost video pixel
/// reaches exact `1.0` matching the host's `target.width - 1` coordinate span.
pub fn normalize_viewport_point(
    px: i32,
    py: i32,
    viewport: (f32, f32, f32, f32),
    clamp_outside: bool,
) -> Option<(f32, f32)> {
    let (vx, vy, vw, vh) = viewport;
    if vw <= 0.0 || vh <= 0.0 {
        return None;
    }
    let fx = px as f32;
    let fy = py as f32;
    if !clamp_outside && (fx < vx || fx >= vx + vw || fy < vy || fy >= vy + vh) {
        return None;
    }
    let nx = if vw > 1.0 {
        ((fx - vx) / (vw - 1.0)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let ny = if vh > 1.0 {
        ((fy - vy) / (vh - 1.0)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    Some((nx, ny))
}

/// Converts the byte length returned by `ImmGetCompositionStringW(GCS_RESULTSTR, None, 0)`
/// into the number of UTF-16 code units needed for the follow-up read.
///
/// Negative values are IMM error returns and yield `None`. An odd byte count is rounded up so
/// the trailing byte still has a slot; the decoder clamps to the bytes actually copied.
pub fn ime_utf16_buffer_units(byte_len: i32) -> Option<usize> {
    let byte_len = usize::try_from(byte_len).ok()?;
    Some(byte_len.div_ceil(2))
}

/// Decodes the UTF-16 code units read from `ImmGetCompositionStringW(GCS_RESULTSTR)`.
///
/// `copied_bytes` is the byte count returned by the second call. It is clamped to the number of
/// available units and rounded down to whole UTF-16 units, so an inconsistent IME can never
/// index past `units`. Unpaired surrogates are replaced with U+FFFD by `from_utf16_lossy`.
pub fn decode_ime_result_utf16(units: &[u16], copied_bytes: i32) -> String {
    let copied_bytes = usize::try_from(copied_bytes).unwrap_or(0);
    let count = (copied_bytes / 2).min(units.len());
    String::from_utf16_lossy(&units[..count])
}

/// Expands a Win32 satellite `buttons_mask` into the ordered list of currently held protocol
/// mouse buttons so `WM_KILLFOCUS`, `WM_CAPTURECHANGED` and `WM_CANCELMODE` can release every
/// depressed button deterministically.
#[allow(dead_code)]
pub(crate) fn buttons_from_mask(mask: u8) -> Vec<prismadesk_proto::MouseButton> {
    use prismadesk_proto::MouseButton;
    const BITS: [(u8, MouseButton); 5] = [
        (1u8 << 0, MouseButton::Left),
        (1u8 << 1, MouseButton::Right),
        (1u8 << 2, MouseButton::Middle),
        (1u8 << 3, MouseButton::Back),
        (1u8 << 4, MouseButton::Forward),
    ];
    BITS.iter()
        .filter_map(|&(bit, button)| ((mask & bit) != 0).then_some(button))
        .collect()
}

#[cfg(windows)]
/// Windows implementation of the native satellite window manager.
///
/// Each satellite window runs a dedicated thread that owns the HWND, its `WNDPROC` state and a
/// `D3d11FlipPresenter`. Producers on other threads submit frames, commands and stop signals
/// through `Arc`-shared state and wake the window thread with a posted message.
mod imp {
    use super::*;
    use std::ffi::c_void;
    use std::mem;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use std::sync::{Once, OnceLock, mpsc};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use parking_lot::Mutex;
    use prismadesk_proto::MouseButton;
    use tracing::warn;
    use windows::Win32::Foundation::{
        HINSTANCE, HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
    };
    use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_11_1, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SRV_DIMENSION_TEXTURE2D,
        ID3DBlob,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_COMPARISON_NEVER, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_SAMPLER_DESC, D3D11_SDK_VERSION,
        D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV,
        D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIEWPORT,
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader,
        ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
        ID3D11VertexShader,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        DXGI_FEATURE_PRESENT_ALLOW_TEARING, DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT,
        DXGI_PRESENT_ALLOW_TEARING, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
        DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING, DXGI_SWAP_EFFECT_FLIP_DISCARD,
        DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIAdapter, IDXGIDevice, IDXGIFactory2, IDXGIFactory5,
        IDXGISwapChain1,
    };
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, ClientToScreen, CreateBitmap, CreateDIBSection,
        DIB_RGB_COLORS, DeleteObject, EnumDisplayMonitors, GetMonitorInfoW, HDC, HGDIOBJ, HMONITOR,
        MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW, MonitorFromWindow, ScreenToClient,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
    };
    use windows::Win32::UI::Input::Ime::{
        CANDIDATEFORM, CFS_CANDIDATEPOS, CFS_POINT, COMPOSITIONFORM, GCS_COMPSTR, GCS_RESULTSTR,
        HIMC, ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext, ImmSetCandidateWindow,
        ImmSetCompositionWindow,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, ReleaseCapture, SetCapture, VK_CONTROL, VK_F, VK_MENU, VK_PROCESSKEY,
        VK_SHIFT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AdjustWindowRectEx, CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, CreateIconIndirect,
        CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyWindow, DispatchMessageW, GWL_STYLE,
        GWLP_USERDATA, GetClientRect, GetCursorPos, GetWindowLongPtrW, GetWindowPlacement, HCURSOR,
        HICON, HTCLIENT, ICONINFO, IDC_ARROW, LoadCursorW, MSG, MWMO_INPUTAVAILABLE,
        MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, PostMessageW, QS_ALLINPUT,
        RegisterClassExW, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE, SWP_FRAMECHANGED, SWP_NOACTIVATE,
        SWP_NOOWNERZORDER, SWP_NOZORDER, SetCursor, SetWindowLongPtrW, SetWindowPlacement,
        SetWindowPos, SetWindowTextW, ShowWindow, TranslateMessage, WINDOWPLACEMENT, WM_APP,
        WM_CANCELMODE, WM_CAPTURECHANGED, WM_CHAR, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND,
        WM_IME_CHAR, WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION, WM_IME_STARTCOMPOSITION,
        WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN,
        WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_MOVE, WM_NCCREATE,
        WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_SETFOCUS, WM_SIZE, WM_SYSKEYDOWN,
        WM_SYSKEYUP, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSEXW, WS_EX_APPWINDOW,
        WS_OVERLAPPEDWINDOW, WS_POPUP, WS_VISIBLE,
    };
    use windows::core::BOOL;
    use windows::core::{Interface, PCSTR, PCWSTR};

    /// Posted to a satellite HWND after a frame or command is queued in the mailbox.
    const WM_SAT_WAKE: u32 = WM_APP + 0x51;
    /// Posted to a satellite HWND to ask its message loop to exit and clean up.
    const WM_SAT_SHUTDOWN: u32 = WM_APP + 0x52;

    /// Guards one-time `RegisterClassExW` registration of the shared satellite window class.
    static REGISTER_SATELLITE_CLASS: Once = Once::new();

    /// NUL-terminated UTF-16 name of the shared satellite window class.
    const SATELLITE_CLASS_NAME: &[u16] = &[
        b'P' as u16,
        b'r' as u16,
        b'i' as u16,
        b's' as u16,
        b'm' as u16,
        b'a' as u16,
        b'D' as u16,
        b'e' as u16,
        b's' as u16,
        b'k' as u16,
        b'S' as u16,
        b'a' as u16,
        b't' as u16,
        b'W' as u16,
        b'n' as u16,
        b'd' as u16,
        0,
    ];

    /// HLSL source for the fallback aspect-preserving blit (fullscreen triangle + texture sample).
    ///
    /// Only used when the SwapChain size differs from the frame size; the 1:1 path copies the
    /// source texture directly instead.
    const QUAD_HLSL: &str = r#"
struct VsOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VsOut VS_FullscreenTri(uint vid : SV_VertexID) {
    VsOut o;
    float2 uv = float2((vid << 1) & 2, vid & 2);
    o.uv = uv;
    o.pos = float4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    return o;
}

Texture2D<float4> g_frame : register(t0);
SamplerState      g_samp  : register(s0);

float4 PS_BlitRgba(VsOut i) : SV_Target {
    return float4(g_frame.Sample(g_samp, i.uv).rgb, 1.0);
}
"#;

    /// One decoded RGBA8 frame waiting to be uploaded and presented by the window thread.
    struct PendingFrame {
        /// Frame width in pixels.
        width: u32,
        /// Frame height in pixels.
        height: u32,
        /// Capture presentation timestamp in microseconds, forwarded to telemetry (0 = unknown).
        capture_pts_us: u64,
        /// Packed RGBA8 pixels, `width * height * 4` bytes; the `Vec` is recycled between frames.
        rgba: Vec<u8>,
        /// Window generation that enqueued this frame; stale generations are not counted.
        generation: u64,
        /// Track id bound to the window when the frame was enqueued.
        track_id: u16,
        /// Decoder generation of the bound track when the frame was enqueued.
        track_generation: u64,
    }

    /// Control commands queued from the manager thread for the window thread to drain.
    enum WindowCmd {
        /// Updates the window title/track metadata if the new spec differs from the current one.
        UpdateSpec(SatelliteDisplaySpec),
        /// Applies a requested window generation before the next frame can be taken for Present.
        Rebind(u64),
        /// Toggles borderless fullscreen and reports the result via `FullscreenToggled`.
        ToggleFullscreen,
        /// Shows or hides the window without activating it (or unminimizing on show).
        SetVisible(bool),
        /// Applies a new hardware cursor shape/visibility update.
        UpdateCursor(SatelliteCursorUpdate),
    }

    /// Presentation receipt state for one applied window generation.
    ///
    /// The generation, cumulative counters, last frame size and last capture PTS live behind one
    /// short mutex so a rebind reset is published as a single atomic snapshot to telemetry
    /// readers. The lock is never held across D3D11 Present.
    #[derive(Clone, Copy)]
    struct PresentReceipts {
        /// Generation whose presents are currently counted.
        generation: u64,
        /// Width of the last presented frame in pixels.
        frame_width: u32,
        /// Height of the last presented frame in pixels.
        frame_height: u32,
        /// Whether the last present used the direct 1:1 `CopyResource` path.
        direct_copy_1to1: bool,
        /// Cumulative number of frames presented since the current generation started.
        frames_presented: u64,
        /// Capture timestamp in microseconds of the last presented frame in this generation.
        last_capture_pts_us: u64,
    }

    /// Telemetry shared between the window thread and any thread holding the worker.
    ///
    /// Window geometry, tearing, fullscreen, lifecycle and shutdown flags are independent
    /// atomics; every generation-scoped receipt is guarded by `receipts` so readers never observe
    /// a new generation with stale counters or frame size.
    struct SharedTelemetry {
        /// Current client-area width in pixels.
        window_width: AtomicU32,
        /// Current client-area height in pixels.
        window_height: AtomicU32,
        /// Whether tearing was enabled on the SwapChain.
        allow_tearing: AtomicBool,
        /// Current borderless-fullscreen state.
        fullscreen: AtomicBool,
        /// Immutable window-instance lifecycle number; it never rotates when a reused window
        /// switches track bindings and only changes when a new window thread is created.
        lifecycle: u64,
        /// Monotonic lifetime present sequence waited on by blocking presenters; never reset.
        present_sequence: AtomicU64,
        /// Set once the window thread has begun teardown; presenters fail fast after this.
        closed: AtomicBool,
        /// Generation-scoped receipt block committed atomically per rebind reset and present.
        receipts: std::sync::Mutex<PresentReceipts>,
    }

    /// Coalescing window command mailbox drained once per window-thread iteration.
    ///
    /// Continuous state updates overwrite the pending value of the same kind (latest spec,
    /// latest cursor, latest requested visibility, latest requested rebind generation) instead
    /// of growing a queue, while fullscreen toggles retain only their parity. Discrete or
    /// reliable events (input, focus, close) are never carried by this mailbox.
    #[derive(Default)]
    struct CommandMailbox {
        /// Latest pending spec/title update.
        spec: Option<SatelliteDisplaySpec>,
        /// Latest pending cursor shape/visibility update.
        cursor: Option<SatelliteCursorUpdate>,
        /// Latest pending rebind generation.
        rebind: Option<u64>,
        /// Latest requested window visibility.
        visible: Option<bool>,
        /// Pending fullscreen toggle parity.
        toggle_fullscreen: bool,
    }

    /// Coalesced commands taken from a [`CommandMailbox`] in one drain.
    struct DrainedCommands {
        /// Latest pending spec/title update.
        spec: Option<SatelliteDisplaySpec>,
        /// Latest pending cursor shape/visibility update.
        cursor: Option<SatelliteCursorUpdate>,
        /// Latest pending rebind generation.
        rebind: Option<u64>,
        /// Latest requested window visibility.
        visible: Option<bool>,
        /// Pending fullscreen toggle parity.
        toggle_fullscreen: bool,
    }

    impl CommandMailbox {
        /// Inserts `cmd`, overwriting any pending command of the same kind.
        fn push(&mut self, cmd: WindowCmd) {
            match cmd {
                WindowCmd::UpdateSpec(spec) => self.spec = Some(spec),
                WindowCmd::UpdateCursor(cursor) => self.cursor = Some(cursor),
                WindowCmd::Rebind(generation) => self.rebind = Some(generation),
                WindowCmd::SetVisible(visible) => self.visible = Some(visible),
                WindowCmd::ToggleFullscreen => self.toggle_fullscreen = !self.toggle_fullscreen,
            }
        }

        /// Takes the currently pending commands, leaving the mailbox empty.
        fn take(&mut self) -> DrainedCommands {
            DrainedCommands {
                spec: self.spec.take(),
                cursor: self.cursor.take(),
                rebind: self.rebind.take(),
                visible: self.visible.take(),
                toggle_fullscreen: std::mem::replace(&mut self.toggle_fullscreen, false),
            }
        }

        /// Takes only the pending rebind generation, leaving other commands queued.
        fn take_rebind(&mut self) -> Option<u64> {
            self.rebind.take()
        }

        /// Returns `true` when no coalesced command is pending.
        fn is_empty(&self) -> bool {
            self.spec.is_none()
                && self.cursor.is_none()
                && self.rebind.is_none()
                && self.visible.is_none()
                && !self.toggle_fullscreen
        }
    }

    /// Shared channel between the manager and a satellite window's thread.
    ///
    /// The window thread polls `latest_frame` and `cmds` each loop iteration and is woken by
    /// `PostMessageW(WM_SAT_WAKE)`; lock ordering is never nested between the two mutexes.
    struct SharedFrameMailbox {
        /// Single-slot most-recent frame; a newer frame replaces an unconsumed older one.
        latest_frame: Mutex<Option<PendingFrame>>,
        /// The most recently presented frame for the current generation, retained so a
        /// newly opened or rebound window can replay it without waiting for new video.
        last_frame: Mutex<Option<PendingFrame>>,
        /// Coalescing window control commands drained by the window thread.
        cmds: Mutex<CommandMailbox>,
        /// Latest manager-assigned generation; the window thread applies it via `Rebind`.
        ///
        /// Shared through the mailbox so sinks, the rebind reset and stale-command rejection all
        /// compare against one authoritative requested generation.
        requested_generation: AtomicU64,
        /// Signaled after each successful present and on teardown to release blocking presenters.
        present_done: std::sync::Condvar,
        /// Holds the last presented frame sequence number, paired with `present_done`.
        present_lock: std::sync::Mutex<u64>,
        /// Window geometry/state atomics plus the atomic receipt block.
        telem: SharedTelemetry,
        /// Test-only hook run inside `reset_present_receipts` after the generation is written
        /// and before the receipt counters are cleared, while the receipts lock is held.
        #[cfg(test)]
        reset_pause_hook: std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    }

    impl SharedFrameMailbox {
        /// Creates a shared mailbox for a window starting at `generation`.
        fn new(
            window_width: u32,
            window_height: u32,
            borderless_fullscreen: bool,
            generation: u64,
        ) -> Self {
            Self {
                latest_frame: Mutex::new(None),
                last_frame: Mutex::new(None),
                cmds: Mutex::new(CommandMailbox::default()),
                requested_generation: AtomicU64::new(generation),
                present_done: std::sync::Condvar::new(),
                present_lock: std::sync::Mutex::new(0),
                telem: SharedTelemetry {
                    window_width: AtomicU32::new(window_width),
                    window_height: AtomicU32::new(window_height),
                    allow_tearing: AtomicBool::new(false),
                    fullscreen: AtomicBool::new(borderless_fullscreen),
                    lifecycle: generation,
                    present_sequence: AtomicU64::new(0),
                    closed: AtomicBool::new(false),
                    receipts: std::sync::Mutex::new(PresentReceipts {
                        generation,
                        frame_width: 0,
                        frame_height: 0,
                        direct_copy_1to1: false,
                        frames_presented: 0,
                        last_capture_pts_us: 0,
                    }),
                },
                #[cfg(test)]
                reset_pause_hook: std::sync::Mutex::new(None),
            }
        }

        /// Returns a consistent snapshot of the generation-scoped presentation receipts.
        ///
        /// The snapshot is copied under one short lock, so readers observe the complete old or
        /// complete reset block across a concurrent rebind and never a torn generation/counter mix.
        fn receipts(&self) -> PresentReceipts {
            *self
                .telem
                .receipts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }

        /// Returns the generation currently applied by the window thread.
        fn current_generation(&self) -> u64 {
            self.receipts().generation
        }

        /// Returns the latest manager-assigned generation, possibly awaiting a `Rebind` command.
        fn requested_generation(&self) -> u64 {
            self.requested_generation.load(Ordering::Acquire)
        }

        /// Applies a queued window rebind for `generation` on the window thread and resets
        /// presentation receipts.
        ///
        /// Returns `false` without touching frames or telemetry when `generation` is no longer
        /// the latest requested generation, so a stale queued `Rebind` that was already taken by
        /// the window thread can never discard a frame replayed for a later request or rollback.
        ///
        /// Only frames strictly older than `generation` are discarded; a frame already enqueued
        /// for `generation` or for a newer requested generation is preserved. The generation and
        /// every receipt counter/frame size/PTS are written in one critical section of the
        /// receipts mutex, so telemetry readers observe either the complete old block or the
        /// complete reset block, never a new generation with old counters. The lock is never held
        /// across D3D11 Present.
        fn reset_present_receipts(&self, generation: u64) -> bool {
            if self.requested_generation() != generation {
                return false;
            }
            // A new-generation sink may enqueue while this command is waiting behind an old
            // Present. Preserve frames for this or a newer generation; drop stale ones.
            let mut latest = self.latest_frame.lock();
            if latest
                .as_ref()
                .is_some_and(|frame| frame.generation < generation)
            {
                *latest = None;
            }
            drop(latest);
            *self.last_frame.lock() = None;
            {
                let mut receipts = self
                    .telem
                    .receipts
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                receipts.generation = generation;
                #[cfg(test)]
                {
                    let hook = self
                        .reset_pause_hook
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .clone();
                    if let Some(hook) = hook {
                        hook();
                    }
                }
                receipts.frame_width = 0;
                receipts.frame_height = 0;
                receipts.direct_copy_1to1 = false;
                receipts.frames_presented = 0;
                receipts.last_capture_pts_us = 0;
            }
            self.present_done.notify_all();
            true
        }

        /// Applies the latest queued `WindowCmd::Rebind` if it is still the requested generation.
        ///
        /// The window thread calls this immediately before it decides to upload and present a
        /// frame already taken from `latest_frame`. A rebind queued between the command drain
        /// and Present therefore linearizes ahead of that Present and supersedes any frame taken
        /// for the old generation, without the manager holding a lock across Present. A stale
        /// rebind command is ignored by `reset_present_receipts`, preserving newer replay frames.
        fn apply_pending_rebind(&self) -> bool {
            match self.cmds.lock().take_rebind() {
                Some(generation) => self.reset_present_receipts(generation),
                None => false,
            }
        }

        /// Commits presentation telemetry for one frame after it was presented.
        ///
        /// Frames from a superseded generation still advance the blocking-presenter sequence so
        /// waiters wake, but they never increment the current generation's receipt counters.
        fn record_present(
            &self,
            frame_generation: u64,
            width: u32,
            height: u32,
            capture_pts_us: u64,
            direct_1to1: bool,
        ) {
            let mut presented = self
                .present_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            {
                let mut receipts = self
                    .telem
                    .receipts
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if receipts.generation == frame_generation {
                    receipts.frame_width = width;
                    receipts.frame_height = height;
                    receipts.direct_copy_1to1 = direct_1to1;
                    if capture_pts_us > 0 {
                        receipts.last_capture_pts_us = capture_pts_us;
                    }
                    receipts.frames_presented = receipts.frames_presented.saturating_add(1);
                }
            }
            let sequence = self.telem.present_sequence.fetch_add(1, Ordering::AcqRel) + 1;
            *presented = sequence;
            self.present_done.notify_all();
        }

        /// Returns whether `frame_generation` may still be presented by the window thread.
        ///
        /// A reused window that rotated generations or a window already in teardown must never
        /// present a frame enqueued for the superseded generation.
        fn frame_can_present(&self, frame_generation: u64) -> bool {
            !self.telem.closed.load(Ordering::Acquire)
                && self.current_generation() == frame_generation
        }

        /// Applies any queued rebind and then decides whether `frame_generation` may present.
        ///
        /// The window thread takes a frame and calls this before `upload_and_present`, so a
        /// frame taken just before a rebind command is applied cannot present after it.
        ///
        /// Residual window accepted by design: a Rebind queued after this check returns (while
        /// the window thread uploads and calls D3D11 Present) is applied on the next loop
        /// iteration because the manager never holds the mailbox lock across Present. The old
        /// frame may therefore finish presenting on screen for one frame; its telemetry keeps the
        /// old applied generation, so the UI (which compares applied telemetry generation and the
        /// actual window binding against the requested generation) never credits it to the new
        /// binding or uses it to open input gating.
        fn frame_may_present(&self, frame_generation: u64) -> bool {
            self.apply_pending_rebind();
            self.frame_can_present(frame_generation)
        }

        /// Retains the most recently presented frame for potential replay into a rebound or
        /// recreated window of the same binding, ignoring frames of a superseded generation.
        fn store_presented_frame(&self, frame: PendingFrame) {
            if self.frame_can_present(frame.generation) {
                *self.last_frame.lock() = Some(frame);
            }
        }

        /// Takes the newest retained frame (unconsumed queued frame preferred over the last
        /// presented frame) for replay into a newly opened, replaced or rebound window.
        fn take_recent_frame(&self) -> Option<PendingFrame> {
            let pending = self.latest_frame.lock().take();
            let presented = self.last_frame.lock().take();
            pending.or(presented)
        }
    }

    /// Maximum time the manager blocks waiting for a window thread to finish teardown.
    const WINDOW_SHUTDOWN_WAIT: Duration = Duration::from_millis(150);
    /// Maximum number of timed-out window threads retained for background reaping.
    ///
    /// This only bounds how many retired threads are kept for reaping and therefore when a
    /// new window thread may be spawned. It does not terminate threads that are already stuck
    /// and is not a hard cap on the total number of window threads.
    const MAX_UNREAPED_WINDOW_THREADS: usize = 16;

    /// One window thread that outlived the bounded join budget and must be reaped later.
    struct RetiredWindowThread {
        display_id: u32,
        join: JoinHandle<()>,
    }

    struct ReaperState {
        threads: std::sync::Mutex<Vec<RetiredWindowThread>>,
        wake: std::sync::Condvar,
    }

    /// Process-wide reaper for window threads that did not exit within the bounded wait.
    static REAPER: OnceLock<Arc<ReaperState>> = OnceLock::new();

    fn reaper_state() -> &'static Arc<ReaperState> {
        REAPER.get_or_init(|| {
            let state = Arc::new(ReaperState {
                threads: std::sync::Mutex::new(Vec::new()),
                wake: std::sync::Condvar::new(),
            });
            let bg = Arc::clone(&state);
            let _ = std::thread::Builder::new()
                .name("prisma-sat-reaper".into())
                .spawn(move || reaper_loop(bg));
            state
        })
    }

    /// Background loop that joins finished retired threads and keeps stuck ones tracked so
    /// the manager refuses to spawn an unbounded number of replacements.
    fn reaper_loop(state: Arc<ReaperState>) {
        loop {
            let mut threads = state
                .threads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut index = 0;
            while index < threads.len() {
                if threads[index].join.is_finished() {
                    let retired = threads.remove(index);
                    drop(threads);
                    let _ = retired.join.join();
                    threads = state
                        .threads
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                } else {
                    index += 1;
                }
            }
            if threads.is_empty() {
                threads = state
                    .wake
                    .wait(threads)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                drop(threads);
            } else {
                let (guard, _) = state
                    .wake
                    .wait_timeout(threads, Duration::from_millis(20))
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                drop(guard);
            }
        }
    }

    /// Hands a thread that outlived the bounded wait to the background reaper.
    fn retire_window_thread(display_id: u32, join: JoinHandle<()>) {
        let state = reaper_state();
        let mut threads = state
            .threads
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        threads.push(RetiredWindowThread { display_id, join });
        state.wake.notify_one();
    }

    /// Waits at most `budget` for a window thread to finish, joining it when it did.
    ///
    /// Returns the join handle when the thread is still running so the caller can hand it to
    /// the background reaper instead of blocking the UI thread.
    fn wait_thread_bounded(join: JoinHandle<()>, budget: Duration) -> Option<JoinHandle<()>> {
        let deadline = Instant::now() + budget;
        while !join.is_finished() {
            if Instant::now() >= deadline {
                return Some(join);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = join.join();
        None
    }

    /// Returns whether a timed-out thread for `display_id` is still waiting to be reaped.
    pub(super) fn window_thread_pending_reap(display_id: u32) -> bool {
        let Some(state) = REAPER.get() else {
            return false;
        };
        let threads = state
            .threads
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        threads
            .iter()
            .any(|retired| retired.display_id == display_id)
    }

    /// Returns how many timed-out window threads currently await background reaping.
    pub(super) fn unreaped_window_thread_count() -> usize {
        let Some(state) = REAPER.get() else {
            return 0;
        };
        let threads = state
            .threads
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        threads.len()
    }

    /// Returns whether a new window thread may be spawned for `display_id` without stacking
    /// unbounded stuck threads behind a previous teardown.
    pub(super) fn window_thread_can_spawn(display_id: u32) -> bool {
        let Some(state) = REAPER.get() else {
            return true;
        };
        let threads = state
            .threads
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        threads.len() < MAX_UNREAPED_WINDOW_THREADS
            && !threads
                .iter()
                .any(|retired| retired.display_id == display_id)
    }

    /// Cancellation guard for one in-progress window-thread startup.
    ///
    /// If the manager stops waiting before the thread reports its HWND (timeout, channel error
    /// or startup error), cancelling or dropping the guard sets the cooperative stop flag, wakes a
    /// window that managed to finish creation, and joins the thread so no hidden or partially
    /// initialized window thread can leak. On success the caller disarms the guard with
    /// [`Self::disarm`].
    pub(super) struct WindowStartupGuard {
        /// Display id used to track a timed-out startup thread for reaping.
        pub(super) display_id: u32,
        /// Cooperative stop flag checked by the window thread.
        pub(super) stop: Arc<AtomicBool>,
        /// Thread handle joined on cancellation.
        pub(super) join: Option<JoinHandle<()>>,
        /// Receives the startup handshake result from the window thread.
        pub(super) ready_rx: mpsc::Receiver<Result<isize, String>>,
        /// HWND reported by the handshake, if already received.
        pub(super) hwnd_raw: Option<isize>,
        /// Whether dropping the guard must still cancel and join the thread.
        pub(super) armed: bool,
    }

    impl WindowStartupGuard {
        /// Posts the shutdown wake message to the HWND when it is already known.
        fn post_shutdown(&self) {
            if let Some(raw) = self.hwnd_raw
                && raw != 0
            {
                let hwnd = HWND(raw as *mut c_void);
                // SAFETY: posting to a possibly-destroyed HWND is harmless and returns an error
                // that is ignored; the stop flag also terminates the loop.
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_SAT_SHUTDOWN, WPARAM(0), LPARAM(0));
                }
            }
        }

        /// Stops the window thread, wakes it when its HWND became available, and waits only a
        /// bounded time before handing a stuck thread to the background reaper.
        fn cancel(&mut self) {
            self.armed = false;
            self.stop.store(true, Ordering::Release);
            if self.hwnd_raw.is_none()
                && let Ok(Ok(raw)) = self.ready_rx.try_recv()
            {
                self.hwnd_raw = Some(raw);
            }
            self.post_shutdown();
            if let Some(join) = self.join.take()
                && let Some(join) = wait_thread_bounded(join, WINDOW_SHUTDOWN_WAIT)
            {
                retire_window_thread(self.display_id, join);
            }
        }

        /// Disarms the guard after a successful handshake and returns the thread handle.
        pub(super) fn disarm(&mut self) -> JoinHandle<()> {
            self.armed = false;
            self.join
                .take()
                .expect("window startup thread handle present")
        }
    }

    impl Drop for WindowStartupGuard {
        fn drop(&mut self) {
            if self.armed {
                self.cancel();
            }
        }
    }

    /// Handle to one running satellite window thread and its shared state.
    struct SatelliteWindowWorker {
        /// Remote display identifier this worker serves.
        display_id: u32,
        /// Media track currently bound to this window.
        track_id: AtomicU32,
        /// Decoder generation of the track currently bound to this window.
        track_generation: AtomicU64,
        /// Local monitor identity and geometry this window was placed on; a different monitor
        /// placement respawns it.
        monitor: LocalMonitorRect,
        /// Raw `HWND` value used to post messages from other threads without sending `HWND`
        /// (which is not `Send`). The window is destroyed before the thread exits.
        hwnd_raw: isize,
        /// Shared mailbox and telemetry for the window.
        mailbox: Arc<SharedFrameMailbox>,
        /// Cooperative shutdown flag checked by the window thread every loop iteration.
        stop: Arc<AtomicBool>,
        /// Join handle of the window thread; taken by `shutdown`.
        join: Mutex<Option<JoinHandle<()>>>,
    }

    impl SatelliteWindowWorker {
        /// Spawns the satellite window thread and waits up to 5 seconds for its HWND.
        ///
        /// Returns an error if the thread cannot be spawned, the creation handshake times out, or
        /// window/D3D11 initialization fails on the window thread. Startup is wrapped in a
        /// cancel-on-drop guard so a timeout or failure never leaves a window thread running.
        fn spawn(
            spec: SatelliteDisplaySpec,
            generation: u64,
            monitor: LocalMonitorRect,
            borderless_fullscreen: bool,
            show_window: bool,
            input_tx: SatelliteEventSender,
            screen_rects: Arc<Mutex<BTreeMap<u32, SatelliteScreenRect>>>,
        ) -> Result<Self, String> {
            let display_id = spec.display_id;
            let track_id = spec.track_id;
            let track_generation = spec.track_generation;
            let mailbox = Arc::new(SharedFrameMailbox::new(
                spec.width,
                spec.height,
                borderless_fullscreen,
                generation,
            ));
            let stop = Arc::new(AtomicBool::new(false));
            let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<isize, String>>(1);

            let mb_bg = Arc::clone(&mailbox);
            let stop_bg = Arc::clone(&stop);
            let rects_bg = Arc::clone(&screen_rects);
            let join = std::thread::Builder::new()
                .name(format!("prisma-sat-{display_id}"))
                .spawn(move || {
                    window_thread_main(
                        spec,
                        monitor,
                        borderless_fullscreen,
                        show_window,
                        input_tx,
                        mb_bg,
                        stop_bg,
                        ready_tx,
                        rects_bg,
                    );
                })
                .map_err(|e| format!("failed to spawn satellite window thread: {e}"))?;

            let mut guard = WindowStartupGuard {
                display_id,
                stop: Arc::clone(&stop),
                join: Some(join),
                ready_rx,
                hwnd_raw: None,
                armed: true,
            };
            let hwnd_raw = match guard.ready_rx.recv_timeout(Duration::from_secs(5)) {
                Ok(Ok(hwnd_raw)) => {
                    guard.hwnd_raw = Some(hwnd_raw);
                    hwnd_raw
                }
                Ok(Err(err)) => return Err(err),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(
                        "satellite window startup timeout: timed out waiting for window"
                            .to_string(),
                    );
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(
                        "satellite window startup failed: window thread exited without reporting"
                            .to_string(),
                    );
                }
            };
            let join = guard.disarm();

            Ok(Self {
                display_id,
                track_id: AtomicU32::new(u32::from(track_id)),
                track_generation: AtomicU64::new(track_generation),
                monitor,
                hwnd_raw,
                mailbox,
                stop,
                join: Mutex::new(Some(join)),
            })
        }

        /// Posts `WM_SAT_WAKE` to the window thread so it re-checks the mailbox.
        ///
        /// Posting is asynchronous and safe from any thread; failure (for example a window that
        /// was already destroyed) is ignored because the window thread also polls on a 1 ms timer.
        fn wake(&self) {
            let hwnd = HWND(self.hwnd_raw as *mut c_void);
            if !hwnd.0.is_null() {
                // SAFETY: `hwnd_raw` came from `CreateWindowExW` on the window thread; posting a
                // message to a possibly-destroyed HWND is harmless and returns an error.
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_SAT_WAKE, WPARAM(0), LPARAM(0));
                }
            }
        }

        /// Copies an RGBA8 frame into the mailbox and wakes the window thread to present it.
        ///
        /// The buffer is copied (and the previous frame's allocation reused when possible), so
        /// `rgba` may be dropped as soon as this returns. Fails fast if the window is closed or
        /// the buffer is shorter than `width * height * 4` bytes. When `expected_generation` is
        /// present, the frame is silently dropped if the window generation rotated since the sink
        /// was handed out. When `wait_for_present` is `true`, blocks until the frame sequence
        /// reaches this frame's sequence number, the window closes, the generation changes, or a
        /// 2 second timeout expires; the timeout is not an error.
        fn present_rgba_sync(
            &self,
            width: u32,
            height: u32,
            rgba: &[u8],
            capture_pts_us: u64,
            wait_for_present: bool,
            expected_generation: Option<u64>,
        ) -> Result<(), String> {
            let needed = (width as usize)
                .checked_mul(height as usize)
                .and_then(|px| px.checked_mul(4))
                .ok_or_else(|| "frame dimension overflow".to_string())?;
            if rgba.len() < needed || width == 0 || height == 0 {
                return Err(format!(
                    "invalid RGBA frame buffer: {} bytes for {}x{}",
                    rgba.len(),
                    width,
                    height
                ));
            }
            if self.stop.load(Ordering::Acquire)
                || self.mailbox.telem.closed.load(Ordering::Acquire)
            {
                return Err(format!("satellite window #{} is closed", self.display_id));
            }

            // Use the manager-assigned generation rather than the still-applied window
            // generation: a new sink may enqueue while its Rebind command waits behind Present.
            let generation = expected_generation.unwrap_or_else(|| self.requested_generation());
            if expected_generation.is_some_and(|expected| expected != self.requested_generation()) {
                // A sink handed out for an earlier window or track generation must never feed
                // the reused window after its requested generation rotated.
                return Ok(());
            }
            let target_seq = self.mailbox.telem.present_sequence.load(Ordering::Acquire) + 1;
            {
                let mut slot = self.mailbox.latest_frame.lock();
                if self.requested_generation() != generation {
                    return Ok(());
                }
                let (track_id, track_generation) = self.track_binding();
                // Recycle either the unconsumed queued frame or the last presented frame so
                // each window keeps at most one retained frame allocation.
                let mut buf = slot
                    .take()
                    .or_else(|| self.mailbox.last_frame.lock().take())
                    .map(|mut old| {
                        old.rgba.clear();
                        old.rgba
                    })
                    .unwrap_or_else(|| Vec::with_capacity(needed));
                buf.extend_from_slice(&rgba[..needed]);
                *slot = Some(PendingFrame {
                    width,
                    height,
                    capture_pts_us,
                    rgba: buf,
                    generation,
                    track_id,
                    track_generation,
                });
            }
            self.wake();

            if wait_for_present {
                let guard = self.mailbox.present_lock.lock().unwrap();
                let _ = self.mailbox.present_done.wait_timeout_while(
                    guard,
                    Duration::from_secs(2),
                    |&mut presented| {
                        presented < target_seq
                            && self.requested_generation() == generation
                            && !self.mailbox.telem.closed.load(Ordering::Acquire)
                    },
                );
            }
            Ok(())
        }

        /// Queues a control command in the mailbox and wakes the window thread.
        fn send_cmd(&self, cmd: WindowCmd) {
            self.mailbox.cmds.lock().push(cmd);
            self.wake();
        }

        /// Returns the generation currently applied by the window thread.
        fn generation(&self) -> u64 {
            self.mailbox.current_generation()
        }

        /// Returns the latest manager-assigned generation, possibly awaiting a `Rebind` command.
        fn requested_generation(&self) -> u64 {
            self.mailbox.requested_generation()
        }

        /// Returns the `(track_id, track_generation)` binding currently attached to this window.
        fn track_binding(&self) -> (u16, u64) {
            (
                self.track_id.load(Ordering::Acquire) as u16,
                self.track_generation.load(Ordering::Acquire),
            )
        }

        /// Updates the track binding tracked for a reused window.
        fn set_track_binding(&self, track_id: u16, track_generation: u64) {
            self.track_id.store(u32::from(track_id), Ordering::Release);
            self.track_generation
                .store(track_generation, Ordering::Release);
        }

        /// Returns a telemetry snapshot of the window's presentation state.
        ///
        /// The generation-scoped receipt block (generation, counters, last frame size, last
        /// capture PTS, direct-copy flag) is copied under one short lock so a concurrent rebind
        /// reset is observed atomically as either the full old block or the full reset block.
        /// Window geometry, tearing, fullscreen and lifecycle are independent atomics;
        /// `swap_effect_flip_discard` is always reported as `true` because the presenter never
        /// creates any other SwapChain effect.
        fn telemetry(&self) -> SwapChainTelemetry {
            let t = &self.mailbox.telem;
            let receipts = self.mailbox.receipts();
            SwapChainTelemetry {
                display_id: self.display_id,
                generation: receipts.generation,
                window_width: t.window_width.load(Ordering::Relaxed),
                window_height: t.window_height.load(Ordering::Relaxed),
                frame_width: receipts.frame_width,
                frame_height: receipts.frame_height,
                allow_tearing: t.allow_tearing.load(Ordering::Relaxed),
                swap_effect_flip_discard: true,
                direct_copy_1to1: receipts.direct_copy_1to1,
                fullscreen: t.fullscreen.load(Ordering::Relaxed),
                frames_presented: receipts.frames_presented,
                last_capture_pts_us: receipts.last_capture_pts_us,
            }
        }

        /// Signals the window thread to exit, marks the window closed and waits only a bounded
        /// time for teardown.
        ///
        /// Marking closed invalidates outstanding frame sinks and wakes blocking presenters
        /// immediately; a thread stuck in D3D11 or a system call is handed to the background
        /// reaper after [`WINDOW_SHUTDOWN_WAIT`] so the UI thread never blocks indefinitely.
        /// Safe to call more than once and through a shared `Arc`.
        fn shutdown(&self) {
            self.stop.store(true, Ordering::Release);
            self.mailbox.telem.closed.store(true, Ordering::Release);
            if let Ok(presented) = self.mailbox.present_lock.lock() {
                let _ = &*presented;
                self.mailbox.present_done.notify_all();
            }
            let hwnd = HWND(self.hwnd_raw as *mut c_void);
            if !hwnd.0.is_null() {
                // SAFETY: same HWND ownership reasoning as `wake`; a failed post is tolerated
                // because the `stop` flag also terminates the loop.
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_SAT_SHUTDOWN, WPARAM(0), LPARAM(0));
                }
            }
            let join = self.join.lock().take();
            if let Some(join) = join
                && let Some(join) = wait_thread_bounded(join, WINDOW_SHUTDOWN_WAIT)
            {
                // The window thread is not the current thread: only the manager (or the last
                // Arc owner) calls shutdown, and the thread never owns a worker handle.
                retire_window_thread(self.display_id, join);
            }
        }
    }

    impl Drop for SatelliteWindowWorker {
        /// Ensures the window thread is joined when the last manager reference is dropped.
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    /// Owned Win32 `HCURSOR` cached by shape hash; destroys the icon when evicted or cleared.
    struct OwnedCursor(HCURSOR);

    impl super::OwnedCursorHandle for OwnedCursor {
        type Raw = HCURSOR;

        fn create(bitmap: &SatelliteCursorBitmap) -> Option<Self> {
            create_win32_hcursor(bitmap).map(Self)
        }

        fn raw(&self) -> HCURSOR {
            self.0
        }
    }

    impl Drop for OwnedCursor {
        fn drop(&mut self) {
            if !self.0.0.is_null() {
                // SAFETY: the handle was created by `create_win32_hcursor` and is owned solely
                // by this cache entry; destroying it exactly once here releases the OS resource.
                unsafe {
                    let _ = DestroyIcon(HICON(self.0.0));
                }
            }
        }
    }

    /// Mutable per-HWND state owned strictly by the window's thread and referenced via `GWLP_USERDATA`.
    struct WndProcState {
        /// Remote display identifier for emitted events and window updates.
        display_id: u32,
        /// Shared mailbox whose current window generation stamps every emitted event.
        mailbox: Arc<SharedFrameMailbox>,
        /// Surface identifier sent with input events; always `display_id as u64`.
        surface_id: u64,
        /// Channel delivering input/focus/fullscreen/close events to the desktop client.
        input_tx: SatelliteEventSender,
        /// Current client-area width in pixels, updated from `WM_SIZE`.
        client_w: u32,
        /// Current client-area height in pixels, updated from `WM_SIZE`.
        client_h: u32,
        /// Width of the last received frame in pixels (0 until the first frame).
        frame_w: u32,
        /// Height of the last received frame in pixels (0 until the first frame).
        frame_h: u32,
        /// Aspect-preserved video rectangle inside the client area as `(x, y, w, h)`.
        viewport: (f32, f32, f32, f32),
        /// Set by `WM_SIZE` and consumed by the message loop to resize the SwapChain.
        resized_dirty: bool,
        /// Set by `Ctrl+Alt+Shift+F` or `WindowCmd::ToggleFullscreen` and consumed by the
        /// message loop.
        toggle_fullscreen_req: bool,
        /// Set by `WM_CLOSE`; the message loop uses it to break and tear down.
        close_req: bool,
        /// Current borderless-fullscreen state.
        fullscreen: bool,
        /// Window placement saved when entering borderless fullscreen, restored on exit.
        saved_placement: WINDOWPLACEMENT,
        /// Set while Ctrl+Alt+Shift+F is held so its F release is swallowed even when the
        /// modifiers are released first.
        fullscreen_hotkey_down: bool,
        /// Most recent pointer position in client pixels, used to anchor the local IME
        /// composition and candidate windows near where the user is typing.
        ime_caret_client: POINT,
        /// Bitmask of pressed mouse buttons that currently hold `SetCapture`.
        buttons_mask: u8,
        /// Visibility, selected handle and 64-entry FIFO shape cache for hardware cursors.
        cursor_state: super::SatelliteCursorState<OwnedCursor>,
        /// Shared map of live sibling satellite viewport rects in virtual-screen coordinates.
        screen_rects: Arc<Mutex<BTreeMap<u32, SatelliteScreenRect>>>,
    }

    impl WndProcState {
        /// Returns the current window generation, which rotates when a reused window switches
        /// track bindings.
        fn generation(&self) -> u64 {
            self.mailbox.current_generation()
        }

        /// Returns the immutable lifecycle number of this window instance.
        fn lifecycle(&self) -> u64 {
            self.mailbox.telem.lifecycle
        }

        /// Recomputes the letterboxed video viewport from the client size and current frame size.
        ///
        /// Falls back to the client size for the frame aspect before the first frame arrives.
        fn recompute_viewport(&mut self) {
            let fw = if self.frame_w > 0 {
                self.frame_w
            } else {
                self.client_w.max(1)
            };
            let fh = if self.frame_h > 0 {
                self.frame_h
            } else {
                self.client_h.max(1)
            };
            self.viewport =
                compute_aspect_viewport(self.client_w.max(1), self.client_h.max(1), fw, fh);
        }

        /// Publishes this window's video viewport in virtual-desktop screen pixels.
        fn publish_screen_rect(&self, hwnd: HWND) {
            let (vx, vy, vw, vh) = self.viewport;
            if vw <= 0.0 || vh <= 0.0 {
                return;
            }
            let mut tl = POINT {
                x: vx.round() as i32,
                y: vy.round() as i32,
            };
            let mut br = POINT {
                x: (vx + vw).round() as i32,
                y: (vy + vh).round() as i32,
            };
            // SAFETY: `hwnd` is live on this thread and both `POINT` pointers are valid stack refs.
            let ok = unsafe {
                ClientToScreen(hwnd, &mut tl).as_bool() && ClientToScreen(hwnd, &mut br).as_bool()
            };
            if ok && br.x > tl.x && br.y > tl.y {
                self.screen_rects.lock().insert(
                    self.display_id,
                    SatelliteScreenRect {
                        surface_id: self.surface_id,
                        left: tl.x,
                        top: tl.y,
                        right: br.x,
                        bottom: br.y,
                    },
                );
            }
        }
    }

    /// D3D11 device plus DXGI flip-model SwapChain presenter bound to one HWND.
    ///
    /// All COM objects are used only from the owning window thread (the immediate context is not
    /// thread-safe); the presenter is created and dropped on that thread.
    struct D3d11FlipPresenter {
        /// D3D11 device with BGRA support.
        device: ID3D11Device,
        /// Immediate device context used for uploads, rendering and copies.
        context: ID3D11DeviceContext,
        /// Flip-discard SwapChain bound to the satellite HWND.
        swapchain: IDXGISwapChain1,
        /// Render target view for the current back buffer, rebuilt after resize.
        rtv: Option<ID3D11RenderTargetView>,
        /// Fullscreen-triangle vertex shader.
        vs: ID3D11VertexShader,
        /// RGBA blit pixel shader.
        ps: ID3D11PixelShader,
        /// Linear-clamp sampler paired with `ps`.
        sampler: ID3D11SamplerState,
        /// Frame staging texture cached as `(width, height, texture, SRV)` and recreated on size
        /// change.
        frame_tex: Option<(u32, u32, ID3D11Texture2D, ID3D11ShaderResourceView)>,
        /// Current SwapChain buffer width in pixels.
        sc_width: u32,
        /// Current SwapChain buffer height in pixels.
        sc_height: u32,
        /// Flags passed when creating and resizing the SwapChain (`ALLOW_TEARING` or 0).
        swapchain_flags: u32,
        /// Whether unlocked tearing presentation is enabled.
        allow_tearing: bool,
    }

    impl D3d11FlipPresenter {
        /// Creates the D3D11 device, flip-discard SwapChain, shaders and sampler for `hwnd`.
        ///
        /// Tries the hardware driver first and falls back to the WARP software rasterizer when
        /// hardware device creation fails. Tearing is enabled only if `IDXGIFactory5` reports
        /// support; Alt+Enter handling is suppressed so fullscreen is controlled solely by
        /// `Ctrl+Alt+Shift+F`.
        fn new(hwnd: HWND, init_w: u32, init_h: u32) -> Result<Self, String> {
            let width = init_w.max(1);
            let height = init_h.max(1);
            let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            let mut device_opt: Option<ID3D11Device> = None;
            let mut context_opt: Option<ID3D11DeviceContext> = None;

            let mut last_err = String::new();
            for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
                // SAFETY: no adapter or software module handle is supplied, the feature-level array
                // outlives the call, and the out pointers refer to stack locals.
                let res = unsafe {
                    D3D11CreateDevice(
                        None,
                        driver,
                        HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        Some(&levels),
                        D3D11_SDK_VERSION,
                        Some(&mut device_opt),
                        None,
                        Some(&mut context_opt),
                    )
                };
                match res {
                    Ok(()) if device_opt.is_some() && context_opt.is_some() => break,
                    Err(e) => last_err = format!("D3D11CreateDevice failed: {e}"),
                    _ => last_err = "D3D11CreateDevice returned None".into(),
                }
            }
            let device = device_opt.ok_or(last_err)?;
            let context =
                context_opt.ok_or_else(|| "missing D3D11 immediate context".to_string())?;

            let dxgi_dev: IDXGIDevice = device
                .cast()
                .map_err(|e| format!("cast IDXGIDevice: {e}"))?;
            // SAFETY: both calls are COM getters on live interfaces owned by `dxgi_dev`/`adapter`
            // and the returned interfaces are immediately wrapped by `windows` smart pointers.
            let adapter: IDXGIAdapter = unsafe { dxgi_dev.GetAdapter() }
                .map_err(|e| format!("IDXGIDevice::GetAdapter: {e}"))?;
            // SAFETY: see above; `GetParent` returns a new reference to the creating factory.
            let factory2: IDXGIFactory2 = unsafe { adapter.GetParent() }
                .map_err(|e| format!("IDXGIAdapter::GetParent(IDXGIFactory2): {e}"))?;

            let allow_tearing = if let Ok(factory5) = factory2.cast::<IDXGIFactory5>() {
                let mut allow = BOOL(0);
                // SAFETY: the feature data buffer points to a live `BOOL` and its byte size matches
                // what `CheckFeatureSupport` expects for `DXGI_FEATURE_PRESENT_ALLOW_TEARING`.
                let ok = unsafe {
                    factory5.CheckFeatureSupport(
                        DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                        (&mut allow as *mut BOOL).cast::<c_void>(),
                        mem::size_of::<BOOL>() as u32,
                    )
                };
                ok.is_ok() && allow.as_bool()
            } else {
                false
            };

            let swapchain_flags = if allow_tearing {
                DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32
            } else {
                0
            };

            let sc_desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                Stereo: BOOL(0),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: swapchain_flags,
            };

            // SAFETY: `device` and `hwnd` are live and owned by the window thread, and the
            // descriptor is fully initialized on the stack.
            let swapchain =
                unsafe { factory2.CreateSwapChainForHwnd(&device, hwnd, &sc_desc, None, None) }
                    .map_err(|e| format!("CreateSwapChainForHwnd(FLIP_DISCARD) failed: {e}"))?;

            // SAFETY: Both handles belong to this thread; suppressing the automatic Alt+Enter
            // fullscreen lets our own borderless fullscreen state stay authoritative.
            unsafe {
                let _ = factory2.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
            }

            let vs_blob = compile_hlsl("VS_FullscreenTri\0", "vs_5_0\0")?;
            let ps_blob = compile_hlsl("PS_BlitRgba\0", "ps_5_0\0")?;
            // SAFETY: the blobs are live fixed-size byte buffers and the slices are only used
            // before `vs_blob`/`ps_blob` are dropped at the end of `new`.
            let vs_bytes = unsafe {
                std::slice::from_raw_parts(
                    vs_blob.GetBufferPointer().cast::<u8>(),
                    vs_blob.GetBufferSize(),
                )
            };
            // SAFETY: same as `vs_bytes`.
            let ps_bytes = unsafe {
                std::slice::from_raw_parts(
                    ps_blob.GetBufferPointer().cast::<u8>(),
                    ps_blob.GetBufferSize(),
                )
            };

            let mut vs: Option<ID3D11VertexShader> = None;
            // SAFETY: `vs_bytes` is a valid compiled shader bytecode slice and `vs` is a live
            // local.
            unsafe { device.CreateVertexShader(vs_bytes, None, Some(&mut vs)) }
                .map_err(|e| format!("CreateVertexShader: {e}"))?;
            let mut ps: Option<ID3D11PixelShader> = None;
            // SAFETY: `ps_bytes` is a valid compiled shader bytecode slice and `ps` is a live
            // local.
            unsafe { device.CreatePixelShader(ps_bytes, None, Some(&mut ps)) }
                .map_err(|e| format!("CreatePixelShader: {e}"))?;

            let samp_desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MipLODBias: 0.0,
                MaxAnisotropy: 1,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                BorderColor: [0.0; 4],
                MinLOD: 0.0,
                MaxLOD: f32::MAX,
            };
            let mut sampler: Option<ID3D11SamplerState> = None;
            // SAFETY: `samp_desc` is fully initialized on the stack and lives for the call.
            unsafe { device.CreateSamplerState(&samp_desc, Some(&mut sampler)) }
                .map_err(|e| format!("CreateSamplerState: {e}"))?;

            let mut presenter = Self {
                device,
                context,
                swapchain,
                rtv: None,
                vs: vs.unwrap(),
                ps: ps.unwrap(),
                sampler: sampler.unwrap(),
                frame_tex: None,
                sc_width: width,
                sc_height: height,
                swapchain_flags,
                allow_tearing,
            };
            presenter.rebuild_rtv()?;
            Ok(presenter)
        }

        /// Recreates the back-buffer render target view, releasing the old one first so the
        /// SwapChain can later be resized.
        fn rebuild_rtv(&mut self) -> Result<(), String> {
            self.rtv = None;
            // SAFETY: buffer index 0 exists for the two-buffer SwapChain and the returned
            // texture is a new reference bound to `backbuf`.
            let backbuf: ID3D11Texture2D = unsafe { self.swapchain.GetBuffer(0) }
                .map_err(|e| format!("IDXGISwapChain1::GetBuffer(0): {e}"))?;
            let mut rtv: Option<ID3D11RenderTargetView> = None;
            // SAFETY: `backbuf` lives for the call and `rtv` is a live local out pointer.
            unsafe {
                self.device
                    .CreateRenderTargetView(&backbuf, None, Some(&mut rtv))
            }
            .map_err(|e| format!("CreateRenderTargetView: {e}"))?;
            self.rtv = rtv;
            Ok(())
        }

        /// Resizes the SwapChain buffers to at least `1x1` when the client area changes,
        /// preserving the tearing flag, and rebuilds the render target view.
        fn resize(&mut self, new_w: u32, new_h: u32) -> Result<(), String> {
            let w = new_w.max(1);
            let h = new_h.max(1);
            if w == self.sc_width && h == self.sc_height && self.rtv.is_some() {
                return Ok(());
            }
            self.rtv = None;
            // SAFETY: the render target binding is cleared and `rtv` dropped before
            // `ResizeBuffers`, satisfying DXGI's requirement that no back-buffer views are live;
            // the SwapChain is owned by this thread and `BufferCount` matches creation (2).
            unsafe {
                self.context.OMSetRenderTargets(None, None);
                self.swapchain.ResizeBuffers(
                    2,
                    w,
                    h,
                    DXGI_FORMAT_R8G8B8A8_UNORM,
                    DXGI_SWAP_CHAIN_FLAG(self.swapchain_flags as i32),
                )
            }
            .map_err(|e| format!("IDXGISwapChain1::ResizeBuffers({w}x{h}) failed: {e}"))?;
            self.sc_width = w;
            self.sc_height = h;
            self.rebuild_rtv()
        }

        /// Ensures the cached staging texture matches `w x h`, creating the `R8G8B8A8_UNORM`
        /// texture and its shader resource view on first use or when the frame size changes.
        fn ensure_frame_tex(&mut self, w: u32, h: u32) -> Result<(), String> {
            if self
                .frame_tex
                .as_ref()
                .is_some_and(|(fw, fh, _, _)| *fw == w && *fh == h)
            {
                return Ok(());
            }
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex: Option<ID3D11Texture2D> = None;
            // SAFETY: `desc` is fully initialized and lives for the call; no initial data is
            // passed.
            unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex)) }
                .map_err(|e| format!("CreateTexture2D(frame {w}x{h}): {e}"))?;
            let tex = tex.unwrap();

            let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_SRV {
                        MostDetailedMip: 0,
                        MipLevels: 1,
                    },
                },
            };
            let mut srv: Option<ID3D11ShaderResourceView> = None;
            // SAFETY: `tex` is a live texture created above and `srv_desc` is fully initialized on
            // the stack for the duration of the call.
            unsafe {
                self.device
                    .CreateShaderResourceView(&tex, Some(&srv_desc), Some(&mut srv))
            }
            .map_err(|e| format!("CreateShaderResourceView(frame): {e}"))?;

            self.frame_tex = Some((w, h, tex, srv.unwrap()));
            Ok(())
        }

        /// Uploads `rgba` (`w x h`) and presents on the Flip-Model SwapChain (`SyncInterval = 0`).
        /// Returns `Ok(true)` when presented via direct 1:1 `CopyResource`, or `Ok(false)` when
        /// rendered via the aspect-preserving textured quad.
        ///
        /// Presents with `DXGI_PRESENT_ALLOW_TEARING` when supported, otherwise with no flags.
        /// Fails if the upload/present COM call reports an error.
        fn upload_and_present(&mut self, w: u32, h: u32, rgba: &[u8]) -> Result<bool, String> {
            self.ensure_frame_tex(w, h)?;
            let (_, _, src_tex, src_srv) = self.frame_tex.as_ref().unwrap().clone();

            // SAFETY: `rgba` is caller-guaranteed to hold at least `w * h * 4` bytes, row pitch
            // `w * 4` matches the `R8G8B8A8_UNORM` texture, and the texture is DEFAULT usage so
            // a non-zero depth pitch is accepted. The clones keep the texture alive.
            unsafe {
                self.context.UpdateSubresource(
                    &src_tex,
                    0,
                    None,
                    rgba.as_ptr().cast::<c_void>(),
                    w * 4,
                    w * h * 4,
                );
            }

            let direct_1to1 = self.sc_width == w && self.sc_height == h;
            if direct_1to1 {
                // SAFETY: buffer 0 is valid and the returned texture is held by `backbuf`.
                let backbuf: ID3D11Texture2D = unsafe { self.swapchain.GetBuffer(0) }
                    .map_err(|e| format!("GetBuffer(0) for 1:1 CopyResource: {e}"))?;
                // SAFETY: both textures are `R8G8B8A8_UNORM` with identical `w x h` dimensions
                // (the `direct_1to1` condition) and are owned by this thread's device.
                unsafe {
                    self.context.CopyResource(&backbuf, &src_tex);
                }
            } else {
                if self.rtv.is_none() {
                    self.rebuild_rtv()?;
                }
                let rtv = self.rtv.as_ref().unwrap().clone();
                let (vx, vy, vw, vh) = compute_aspect_viewport(self.sc_width, self.sc_height, w, h);
                let vp = [D3D11_VIEWPORT {
                    TopLeftX: vx,
                    TopLeftY: vy,
                    Width: vw,
                    Height: vh,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                }];
                // SAFETY: all pipeline objects live in `self`, the viewport/view arrays and
                // color are valid for the duration of each call, and the render target view is
                // unbound again before this block ends so `ResizeBuffers` can proceed later.
                unsafe {
                    self.context
                        .ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 1.0]);
                    let rtvs = [Some(rtv)];
                    self.context.OMSetRenderTargets(Some(&rtvs), None);
                    self.context.RSSetViewports(Some(&vp));
                    self.context
                        .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                    self.context.VSSetShader(&self.vs, None);
                    self.context.PSSetShader(&self.ps, None);
                    let srvs = [Some(src_srv.clone())];
                    self.context.PSSetShaderResources(0, Some(&srvs));
                    let samps = [Some(self.sampler.clone())];
                    self.context.PSSetSamplers(0, Some(&samps));
                    self.context.Draw(3, 0);

                    let clear_srvs: [Option<ID3D11ShaderResourceView>; 1] = [None];
                    self.context.PSSetShaderResources(0, Some(&clear_srvs));
                    self.context.OMSetRenderTargets(None, None);
                }
            }

            let flags = if self.allow_tearing {
                DXGI_PRESENT_ALLOW_TEARING
            } else {
                DXGI_PRESENT(0)
            };
            // SAFETY: `Present` is called on the owning window thread; `SyncInterval = 0` with
            // `ALLOW_TEARING` requires the SwapChain to have been created with that flag, which
            // `allow_tearing` mirrors.
            let hr = unsafe { self.swapchain.Present(0, flags) };
            if hr.is_err() {
                return Err(format!("IDXGISwapChain1::Present(0) failed: {hr:?}"));
            }
            Ok(direct_1to1)
        }
    }

    /// Compiles [`QUAD_HLSL`] for one NUL-terminated entry point and shader target, returning the
    /// bytecode blob or an error string that includes any D3D compiler diagnostic message.
    fn compile_hlsl(entry_nul: &'static str, target_nul: &'static str) -> Result<ID3DBlob, String> {
        let mut blob: Option<ID3DBlob> = None;
        let mut err_blob: Option<ID3DBlob> = None;
        // SAFETY: all string arguments are NUL-terminated and live for the call (`QUAD_HLSL` is
        // a `'static` literal, the name is a static byte string, and the caller guarantees the
        // entry/target strings are NUL-terminated), and the two blob out pointers are live locals.
        let res = unsafe {
            D3DCompile(
                QUAD_HLSL.as_ptr().cast::<c_void>(),
                QUAD_HLSL.len(),
                PCSTR(b"PrismaSatelliteQuad.hlsl\0".as_ptr()),
                None,
                None,
                PCSTR(entry_nul.as_ptr()),
                PCSTR(target_nul.as_ptr()),
                D3DCOMPILE_OPTIMIZATION_LEVEL3,
                0,
                &mut blob,
                Some(&mut err_blob),
            )
        };
        if let Err(e) = res {
            // SAFETY: `b` is a live compiler diagnostic blob; the slice is only borrowed for the
            // duration of the `from_utf8_lossy` copy into an owned `String`.
            let msg = err_blob
                .as_ref()
                .map(|b| unsafe {
                    String::from_utf8_lossy(std::slice::from_raw_parts(
                        b.GetBufferPointer().cast::<u8>(),
                        b.GetBufferSize(),
                    ))
                    .into_owned()
                })
                .unwrap_or_default();
            return Err(format!("D3DCompile satellite shader failed: {e} {msg}"));
        }
        blob.ok_or_else(|| "D3DCompile returned no blob".to_string())
    }

    /// Tears down one initialized window thread: flags telemetry closed, wakes blocking
    /// presenters, releases GPU resources and cached cursors, and destroys the HWND after
    /// detaching `WndProcState` from `GWLP_USERDATA`.
    fn teardown_window(
        hwnd: HWND,
        presenter: D3d11FlipPresenter,
        wnd_state: &mut WndProcState,
        mailbox: &SharedFrameMailbox,
    ) {
        // Teardown order matters: flag closed before waking waiters so blocking presenters stop
        // waiting, then release GPU resources (Allowing Drop of the SwapChain) and finally
        // destroy the window after detaching `WndProcState` from `GWLP_USERDATA`.
        mailbox.telem.closed.store(true, Ordering::Release);
        if let Ok(guard) = mailbox.present_lock.lock() {
            let _ = &*guard;
            mailbox.present_done.notify_all();
        }
        drop(presenter);
        wnd_state.screen_rects.lock().remove(&wnd_state.display_id);
        wnd_state.cursor_state.clear();
        // SAFETY: this thread owns `hwnd`; clearing `GWLP_USERDATA` prevents messages generated
        // during `DestroyWindow` from reaching the soon-to-be-dropped `WndProcState`.
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(hwnd);
        }
    }

    /// Entry point of a satellite window thread: creates the window and presenter, then runs the
    /// message and presentation loop until shutdown.
    ///
    /// Sets per-monitor DPI awareness for this thread, registers the shared window class once,
    /// places the window on `target_monitor`, initializes the presenter before showing the
    /// window, and reports the HWND on `ready_tx`. If startup was cancelled or the handshake
    /// receiver is gone, the thread tears the window down without entering the main loop.
    #[allow(clippy::too_many_arguments)]
    fn window_thread_main(
        mut spec: SatelliteDisplaySpec,
        target_monitor: LocalMonitorRect,
        start_fullscreen: bool,
        show_window: bool,
        input_tx: SatelliteEventSender,
        mailbox: Arc<SharedFrameMailbox>,
        stop: Arc<AtomicBool>,
        ready_tx: mpsc::SyncSender<Result<isize, String>>,
        screen_rects: Arc<Mutex<BTreeMap<u32, SatelliteScreenRect>>>,
    ) {
        // SAFETY: `SetThreadDpiAwarenessContext` only changes the calling thread's DPI awareness
        // and returns the previous context, which is discarded.
        unsafe {
            let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }

        // SAFETY: passing `None` requests the handle of the current executable module.
        let hmod = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let hinstance = HINSTANCE(hmod.0);
        // SAFETY: `IDC_ARROW` is a shared stock system resource and `None` is accepted for the
        // module instance; a null fallback is tolerated by `WNDCLASSEXW`/`SetCursor`.
        let default_arrow = unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() };

        // SAFETY: The class is registered at most once per process, uses the static UTF-16 class
        // name and the live module handle, and its window procedure is `extern "system"`. A
        // duplicate registration error is ignored; existing windows keep using the class.
        REGISTER_SATELLITE_CLASS.call_once(|| unsafe {
            let wc = WNDCLASSEXW {
                cbSize: mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(satellite_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: HICON(ptr::null_mut()),
                hCursor: default_arrow,
                hbrBackground: Default::default(),
                lpszMenuName: PCWSTR::null(),
                lpszClassName: PCWSTR(SATELLITE_CLASS_NAME.as_ptr()),
                hIconSm: HICON(ptr::null_mut()),
            };
            let _ = RegisterClassExW(&wc);
        });

        let target_mon = target_monitor;

        let (style, ex_style, win_x, win_y, outer_w, outer_h, init_cw, init_ch) =
            if start_fullscreen {
                (
                    WS_POPUP,
                    WS_EX_APPWINDOW,
                    target_mon.left,
                    target_mon.top,
                    target_mon.width() as i32,
                    target_mon.height() as i32,
                    target_mon.width(),
                    target_mon.height(),
                )
            } else {
                // Match 1:1 native resolution if it fits inside the target monitor's work area;
                // otherwise fit cleanly inside 90% of the monitor's work area preserving aspect.
                let max_cw = target_mon.work_width();
                let max_ch = target_mon.work_height();
                let (cw, ch) = if spec.width <= max_cw && spec.height <= max_ch {
                    (spec.width.max(320), spec.height.max(200))
                } else {
                    let s = ((max_cw as f32 * 0.9) / spec.width.max(1) as f32)
                        .min((max_ch as f32 * 0.9) / spec.height.max(1) as f32);
                    (
                        ((spec.width as f32 * s).round() as u32).max(320),
                        ((spec.height as f32 * s).round() as u32).max(200),
                    )
                };
                let mut rc = RECT {
                    left: 0,
                    top: 0,
                    right: cw as i32,
                    bottom: ch as i32,
                };
                // SAFETY: `rc` is a live stack `RECT` initialized with the desired client size.
                unsafe {
                    let _ =
                        AdjustWindowRectEx(&mut rc, WS_OVERLAPPEDWINDOW, false, WS_EX_APPWINDOW);
                }
                let ow = (rc.right - rc.left).max(320);
                let oh = (rc.bottom - rc.top).max(200);
                let wx = target_mon.work_left + ((max_cw as i32 - ow).max(0) / 2);
                let wy = target_mon.work_top + ((max_ch as i32 - oh).max(0) / 2);
                (WS_OVERLAPPEDWINDOW, WS_EX_APPWINDOW, wx, wy, ow, oh, cw, ch)
            };

        let mut wnd_state = Box::new(WndProcState {
            display_id: spec.display_id,
            mailbox: Arc::clone(&mailbox),
            surface_id: u64::from(spec.display_id),
            input_tx: input_tx.clone(),
            client_w: init_cw,
            client_h: init_ch,
            frame_w: spec.width,
            frame_h: spec.height,
            viewport: compute_aspect_viewport(init_cw, init_ch, spec.width, spec.height),
            resized_dirty: false,
            toggle_fullscreen_req: false,
            close_req: false,
            fullscreen: start_fullscreen,
            saved_placement: WINDOWPLACEMENT {
                length: mem::size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            },
            fullscreen_hotkey_down: false,
            ime_caret_client: POINT {
                x: (init_cw / 2) as i32,
                y: (init_ch / 2) as i32,
            },
            buttons_mask: 0,
            cursor_state: super::SatelliteCursorState::new(default_arrow),
            screen_rects,
        });

        let title_w = to_utf16_nul(&spec.window_title());
        let state_ptr: *mut WndProcState = &mut *wnd_state;

        // SAFETY: `state_ptr` points to the heap-allocated `WndProcState` that outlives the
        // window, and it is passed through `lpCreateParams` so `WM_NCCREATE` can store it in
        // `GWLP_USERDATA`; `title_w` and the class name are NUL-terminated and outlive the call.
        let hwnd = match unsafe {
            CreateWindowExW(
                ex_style,
                PCWSTR(SATELLITE_CLASS_NAME.as_ptr()),
                PCWSTR(title_w.as_ptr()),
                style,
                win_x,
                win_y,
                outer_w,
                outer_h,
                None,
                None,
                Some(hinstance),
                Some(state_ptr.cast::<c_void>()),
            )
        } {
            Ok(h) if !h.0.is_null() => h,
            Ok(_) => {
                let _ = ready_tx.send(Err("CreateWindowExW returned null HWND".into()));
                return;
            }
            Err(e) => {
                let _ = ready_tx.send(Err(format!("CreateWindowExW failed: {e}")));
                return;
            }
        };

        let mut client_rc = RECT::default();
        // SAFETY: `hwnd` is live and `client_rc` is a valid out pointer on the stack.
        if unsafe { GetClientRect(hwnd, &mut client_rc) }.is_ok() {
            let cw = (client_rc.right - client_rc.left).max(1) as u32;
            let ch = (client_rc.bottom - client_rc.top).max(1) as u32;
            wnd_state.client_w = cw;
            wnd_state.client_h = ch;
            wnd_state.recompute_viewport();
            wnd_state.publish_screen_rect(hwnd);
        }

        let mut presenter =
            match D3d11FlipPresenter::new(hwnd, wnd_state.client_w, wnd_state.client_h) {
                Ok(p) => p,
                Err(e) => {
                    // SAFETY: `hwnd` is live on this thread; clearing `GWLP_USERDATA` before
                    // `DestroyWindow` prevents any later message from dereferencing `wnd_state`.
                    unsafe {
                        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                        let _ = DestroyWindow(hwnd);
                    }
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };

        mailbox
            .telem
            .allow_tearing
            .store(presenter.allow_tearing, Ordering::Relaxed);
        mailbox
            .telem
            .window_width
            .store(wnd_state.client_w, Ordering::Relaxed);
        mailbox
            .telem
            .window_height
            .store(wnd_state.client_h, Ordering::Relaxed);

        if stop.load(Ordering::Acquire) {
            teardown_window(hwnd, presenter, &mut wnd_state, &mailbox);
            let _ = ready_tx.send(Err("satellite window startup cancelled".into()));
            return;
        }
        if show_window {
            // SAFETY: `hwnd` was just created on this thread; `SW_SHOWNOACTIVATE` avoids stealing
            // focus from the main viewer window when a satellite window pops up. Showing only
            // after the presenter exists keeps a failed startup from flashing an empty window.
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
        }
        if ready_tx.send(Ok(hwnd.0 as isize)).is_err() {
            // The manager timed out or dropped the receiver; do not run an unmanaged window.
            teardown_window(hwnd, presenter, &mut wnd_state, &mailbox);
            return;
        }

        // Dedicated low-latency Win32 message + D3D11 Flip-Model presentation loop. It never
        // blocks in `GetMessageW`; instead it drains messages with `PeekMessageW`, presents the
        // latest frame if any, and otherwise sleeps 1 ms so input latency stays bounded.
        let mut msg = MSG::default();
        'main_loop: loop {
            if stop.load(Ordering::Acquire) {
                break;
            }

            // SAFETY: `msg` is a live stack `MSG` and this thread owns the window being pumped;
            // messages for other windows of this thread (none are created here) would also be
            // dispatched, which is harmless.
            while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() } {
                if msg.message == WM_SAT_SHUTDOWN {
                    break 'main_loop;
                }
                // SAFETY: `msg` was populated by `PeekMessageW` above; `DispatchMessageW` sends
                // it to the window procedure and input translation does not require extra state.
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }

            if wnd_state.close_req || stop.load(Ordering::Acquire) {
                break;
            }

            // Drain control commands. Commands are applied before presenting so a resize or
            // cursor update takes effect for the frame handled in this iteration.
            let cmds = mailbox.cmds.lock().take();
            if let Some(new_spec) = cmds.spec {
                if new_spec != spec {
                    spec = new_spec;
                    let new_title = to_utf16_nul(&spec.window_title());
                    // SAFETY: `hwnd` is live on this thread and `new_title` is a NUL-terminated
                    // UTF-16 buffer alive for the duration of the call.
                    unsafe {
                        let _ = SetWindowTextW(hwnd, PCWSTR(new_title.as_ptr()));
                    }
                }
            }
            if let Some(cur) = cmds.cursor {
                apply_cursor_update(hwnd, &mut wnd_state, cur);
            }
            if let Some(vis) = cmds.visible {
                // SAFETY: `hwnd` is live on this thread; hiding a window does not destroy it.
                unsafe {
                    let _ = ShowWindow(hwnd, if vis { SW_SHOW } else { SW_HIDE });
                }
            }
            if cmds.toggle_fullscreen {
                wnd_state.toggle_fullscreen_req = true;
            }
            if let Some(generation) = cmds.rebind {
                // The window thread is the presentation serialization point: it applies the
                // requested generation before taking or presenting any frame, while the manager
                // only revoked the old sink and input gate. A stale queued rebind whose
                // generation was already superseded is ignored inside `reset_present_receipts`,
                // preserving replay frames enqueued for the newer requested generation.
                mailbox.reset_present_receipts(generation);
            }

            if wnd_state.toggle_fullscreen_req {
                wnd_state.toggle_fullscreen_req = false;
                toggle_borderless_fullscreen(hwnd, &mut wnd_state);
                mailbox
                    .telem
                    .fullscreen
                    .store(wnd_state.fullscreen, Ordering::Relaxed);
                input_tx.emit(SatelliteInputEvent::FullscreenToggled {
                    display_id: wnd_state.display_id,
                    generation: wnd_state.generation(),
                    lifecycle: wnd_state.lifecycle(),
                    fullscreen: wnd_state.fullscreen,
                });
            }

            if wnd_state.resized_dirty {
                wnd_state.resized_dirty = false;
                if let Err(e) = presenter.resize(wnd_state.client_w, wnd_state.client_h) {
                    warn!(display_id = wnd_state.display_id, %e, "SwapChain resize failed");
                }
                mailbox
                    .telem
                    .window_width
                    .store(wnd_state.client_w, Ordering::Relaxed);
                mailbox
                    .telem
                    .window_height
                    .store(wnd_state.client_h, Ordering::Relaxed);
            }

            let pending = mailbox.latest_frame.lock().take();
            if let Some(frame) = pending {
                // Apply any rebind queued after the command drain and reject a superseded frame
                // before Present, keeping the generation check serialized with the upload below.
                // A Rebind arriving after this check is deliberately applied next iteration rather
                // than locking the mailbox across Present; its old-generation receipt cannot unlock
                // input or feed the rebound track because the UI requires the requested generation
                // and the actual window binding to match.
                if !mailbox.frame_may_present(frame.generation) {
                    continue;
                }
                if wnd_state.frame_w != frame.width || wnd_state.frame_h != frame.height {
                    wnd_state.frame_w = frame.width;
                    wnd_state.frame_h = frame.height;
                    wnd_state.recompute_viewport();
                    wnd_state.publish_screen_rect(hwnd);
                }
                match presenter.upload_and_present(frame.width, frame.height, &frame.rgba) {
                    Ok(direct_1to1) => {
                        mailbox.record_present(
                            frame.generation,
                            frame.width,
                            frame.height,
                            frame.capture_pts_us,
                            direct_1to1,
                        );
                        mailbox.store_presented_frame(frame);
                    }
                    Err(e) => {
                        warn!(display_id = wnd_state.display_id, %e, "satellite SwapChain present failed");
                    }
                }
            } else {
                // Double-check mailbox state before waiting so a concurrent PostMessageW(WM_SAT_WAKE)
                // or queued command/frame cannot be missed. `MsgWaitForMultipleObjectsEx` wakes
                // immediately on any Win32 message (including WM_SAT_WAKE and mouse/keyboard input)
                // instead of sleeping for a full Windows timer tick.
                if !stop.load(Ordering::Relaxed)
                    && !wnd_state.mailbox.telem.closed.load(Ordering::Relaxed)
                    && mailbox.latest_frame.lock().is_none()
                    && mailbox.cmds.lock().is_empty()
                {
                    // SAFETY: No wait handles passed; waits up to 16 ms for any queued window/input
                    // message on this thread.
                    unsafe {
                        let _ =
                            MsgWaitForMultipleObjectsEx(None, 16, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
                    }
                }
            }
        }

        teardown_window(hwnd, presenter, &mut wnd_state, &mailbox);
    }

    /// Toggles the window between borderless fullscreen on its current monitor and its previous
    /// overlapped placement.
    ///
    /// Entering fullscreen saves the current placement, swaps `WS_OVERLAPPEDWINDOW` for
    /// `WS_POPUP | WS_VISIBLE` and stretches the window over the monitor rectangle; leaving
    /// restores `WS_OVERLAPPEDWINDOW` and reapplies the saved placement. Runs on the window
    /// thread; does not change focus (`SWP_NOACTIVATE`).
    fn toggle_borderless_fullscreen(hwnd: HWND, state: &mut WndProcState) {
        // SAFETY: All calls operate on this thread's live `hwnd` and stack `WINDOWPLACEMENT`/
        // `MONITORINFO` structs whose `length`/`cbSize` fields are initialized before use.
        unsafe {
            if !state.fullscreen {
                state.saved_placement.length = mem::size_of::<WINDOWPLACEMENT>() as u32;
                let _ = GetWindowPlacement(hwnd, &mut state.saved_placement);

                let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                let mut mi = MONITORINFO {
                    cbSize: mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                    // `GWL_STYLE` uses signed `isize` storage; truncating the low 32 bits to
                    // clear/replace style flags is the standard Win32 pattern.
                    let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
                    let fs_style = (style & !(WS_OVERLAPPEDWINDOW.0)) | WS_POPUP.0 | WS_VISIBLE.0;
                    SetWindowLongPtrW(hwnd, GWL_STYLE, fs_style as isize);
                    // `SWP_FRAMECHANGED` makes Windows recalculate the client area for the new
                    // style; coordinates are the monitor rectangle in virtual-screen pixels.
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        mi.rcMonitor.left,
                        mi.rcMonitor.top,
                        mi.rcMonitor.right - mi.rcMonitor.left,
                        mi.rcMonitor.bottom - mi.rcMonitor.top,
                        SWP_NOOWNERZORDER | SWP_FRAMECHANGED | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                    state.fullscreen = true;
                }
            } else {
                let style = (WS_OVERLAPPEDWINDOW | WS_VISIBLE).0;
                SetWindowLongPtrW(hwnd, GWL_STYLE, style as isize);
                let _ = SetWindowPlacement(hwnd, &state.saved_placement);
                // `SetWindowPlacement` restores position/size for the new style; this extra
                // pass forces the non-client frame to recalculate (`SWP_FRAMECHANGED`).
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED | SWP_NOACTIVATE,
                );
                state.fullscreen = false;
            }
        }
    }

    /// Applies a cursor shape/visibility update to the window's cursor state and asks the
    /// window to repaint its cursor immediately.
    ///
    /// Shape handles are kept in the shared 64-entry FIFO cache: a new hash at capacity evicts
    /// only the oldest handle, and a hash that is not cached falls back to the default arrow.
    /// The posted `WM_SETCURSOR` with `HTCLIENT` forces `SetCursor` to run again even if the
    /// mouse has not moved.
    fn apply_cursor_update(hwnd: HWND, state: &mut WndProcState, cur: SatelliteCursorUpdate) {
        state.cursor_state.apply(&cur);
        // Trigger immediate cursor refresh if the pointer is currently inside this window.
        // SAFETY: `hwnd` is live and posting `WM_SETCURSOR` with `HTCLIENT` simply re-runs the
        // window procedure's cursor selection; failure is ignored.
        unsafe {
            let _ = PostMessageW(
                Some(hwnd),
                WM_SETCURSOR,
                WPARAM(hwnd.0 as usize),
                LPARAM(HTCLIENT as isize),
            );
        }
    }

    /// Creates a native 0ms OS hardware `HCURSOR` from an RGBA8 cursor bitmap via `CreateIconIndirect`.
    ///
    /// Returns `None` when the dimensions are zero, the RGBA buffer is too short, or Win32
    /// resource creation fails. The caller owns the returned cursor and must destroy it with
    /// `DestroyIcon`. The temporary color/mask bitmaps are deleted before returning.
    fn create_win32_hcursor(bmp: &SatelliteCursorBitmap) -> Option<HCURSOR> {
        let w = bmp.width as usize;
        let h = bmp.height as usize;
        if w == 0 || h == 0 || bmp.rgba.len() < w.checked_mul(h)?.checked_mul(4)? {
            return None;
        }
        // SAFETY: All GDI structs are initialized on the stack, `bits` points to a DIB section
        // created by `CreateDIBSection` and is written only for `w * h * 4` BGRA bytes, and
        // every GDI object created here is deleted before returning (the returned HCURSOR is a
        // separate handle returned by `CreateIconIndirect`).
        unsafe {
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32), // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = ptr::null_mut();
            let hbm_color =
                CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
            if hbm_color.0.is_null() || bits.is_null() {
                return None;
            }

            // Convert RGBA8 -> BGRA8 for Win32 32bpp ARGB icon bitmap.
            let dst = std::slice::from_raw_parts_mut(bits.cast::<u8>(), w * h * 4);
            for (src_px, dst_px) in bmp.rgba[..w * h * 4]
                .chunks_exact(4)
                .zip(dst.chunks_exact_mut(4))
            {
                dst_px[0] = src_px[2]; // B
                dst_px[1] = src_px[1]; // G
                dst_px[2] = src_px[0]; // R
                dst_px[3] = src_px[3]; // A
            }

            let mask_stride = ((w + 15) / 16) * 2;
            let mask_bytes = vec![0u8; mask_stride * h];
            let hbm_mask = CreateBitmap(
                w as i32,
                h as i32,
                1,
                1,
                Some(mask_bytes.as_ptr().cast::<c_void>()),
            );

            let icon_info = ICONINFO {
                fIcon: BOOL(0), // FALSE = cursor with hotspot
                xHotspot: u32::from(bmp.hotspot_x.min(bmp.width.saturating_sub(1))),
                yHotspot: u32::from(bmp.hotspot_y.min(bmp.height.saturating_sub(1))),
                hbmMask: hbm_mask,
                hbmColor: hbm_color,
            };
            let hicon = CreateIconIndirect(&icon_info).ok();

            let _ = DeleteObject(HGDIOBJ(hbm_color.0));
            if !hbm_mask.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(hbm_mask.0));
            }
            hicon.map(|ic| HCURSOR(ic.0))
        }
    }

    /// Reads the committed IME result string (`GCS_RESULTSTR`) from `himc` as UTF-16 text.
    ///
    /// Queries the byte length first, allocates a buffer of whole UTF-16 units, then reads the
    /// string with the wide IMM32 API. Returns `None` for empty results or IMM error codes.
    ///
    /// # Safety
    ///
    /// `himc` must be a valid input context returned by `ImmGetContext` for the current thread.
    unsafe fn read_ime_result_string(himc: HIMC) -> Option<String> {
        // Defensive cap: a commit fits comfortably in 1 Mi UTF-16 units, while an IME reporting
        // a runaway length must not trigger a multi-gigabyte allocation.
        const MAX_IME_RESULT_UNITS: usize = 1 << 20;
        // SAFETY: `himc` is a valid HIMC owned by the caller, and a null buffer with length 0
        // only queries the required byte length.
        let byte_len = unsafe { ImmGetCompositionStringW(himc, GCS_RESULTSTR, None, 0) };
        let units = ime_utf16_buffer_units(byte_len)?;
        if units == 0 || units > MAX_IME_RESULT_UNITS {
            return None;
        }
        let mut buf = vec![0u16; units];
        // SAFETY: `buf` is writable for `buf.len() * 2` bytes and lives for the duration of the
        // call; IMM32 writes at most that many bytes of UTF-16 code units into it.
        let copied = unsafe {
            ImmGetCompositionStringW(
                himc,
                GCS_RESULTSTR,
                Some(buf.as_mut_ptr().cast::<c_void>()),
                (buf.len() * 2) as u32,
            )
        };
        let text = decode_ime_result_utf16(&buf, copied);
        (!text.is_empty()).then_some(text)
    }

    /// Positions the IME composition and candidate windows near the last pointer position.
    ///
    /// `COMPOSITIONFORM` with `CFS_POINT` takes client coordinates, while `CANDIDATEFORM` with
    /// `CFS_CANDIDATEPOS` takes screen coordinates, so the caret point is converted with
    /// `ClientToScreen` for the candidate window. Failures are ignored and the input context is
    /// always released.
    fn position_ime_windows(hwnd: HWND, state: &WndProcState) {
        let max_x = state.client_w.saturating_sub(1) as i32;
        let max_y = state.client_h.saturating_sub(1) as i32;
        let caret = POINT {
            x: state.ime_caret_client.x.clamp(0, max_x),
            y: state.ime_caret_client.y.clamp(0, max_y),
        };
        // SAFETY: `hwnd` is live on this thread and every input context obtained below is
        // released before returning.
        unsafe {
            let himc = ImmGetContext(hwnd);
            if himc.is_invalid() {
                return;
            }
            let comp = COMPOSITIONFORM {
                dwStyle: CFS_POINT,
                ptCurrentPos: caret,
                rcArea: RECT::default(),
            };
            let _ = ImmSetCompositionWindow(himc, &comp);
            let mut screen = caret;
            if ClientToScreen(hwnd, &mut screen).as_bool() {
                let cand = CANDIDATEFORM {
                    dwIndex: 0,
                    dwStyle: CFS_CANDIDATEPOS,
                    ptCurrentPos: screen,
                    rcArea: RECT::default(),
                };
                let _ = ImmSetCandidateWindow(himc, &cand);
            }
            let _ = ImmReleaseContext(hwnd, himc);
        }
    }

    /// Window procedure for all satellite windows.
    ///
    /// Stores the `WndProcState` pointer passed via `CREATESTRUCTW::lpCreateParams` in
    /// `GWLP_USERDATA` during `WM_NCCREATE`, then forwards input to `input_tx` as
    /// [`SatelliteInputEvent`] values and records window-state requests on `WndProcState` for the
    /// message loop to consume. Pointer positions are normalized against the letterboxed viewport
    /// and tagged with the window's `surface_id`. Committed IME composition strings are
    /// forwarded once as [`InputEvent::UnicodeText`]; `WM_CHAR`/`WM_IME_CHAR` are consumed so
    /// ordinary keystrokes are not injected twice. Only Ctrl+Alt+Shift+F toggles borderless
    /// fullscreen locally; bare F11 and all other keys are forwarded to the remote host.
    ///
    /// # Safety
    ///
    /// Called by Win32 on the thread that owns `hwnd`. `GWLP_USERDATA` must either be null or
    /// point to a live `WndProcState` allocated on the heap by `window_thread_main`; the state is
    /// only cleared right before the window is destroyed.
    unsafe extern "system" fn satellite_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_NCCREATE {
            let cs = lparam.0 as *const CREATESTRUCTW;
            if !cs.is_null() {
                let user_ptr = (*cs).lpCreateParams as isize;
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, user_ptr);
            }
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }

        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WndProcState;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let st = &mut *ptr;

        match msg {
            // Claim the background was erased without painting to avoid flicker while the
            // SwapChain presents frames.
            WM_ERASEBKGND => LRESULT(1),
            WM_SIZE => {
                // `WM_SIZE` packs the new client width and height into the low/high 16 bits of
                // `lParam`; ignore zero/minimized sizes and only flag real changes.
                let cw = (lparam.0 as u32) & 0xFFFF;
                let ch = ((lparam.0 as u32) >> 16) & 0xFFFF;
                if cw > 0 && ch > 0 && (cw != st.client_w || ch != st.client_h) {
                    st.client_w = cw;
                    st.client_h = ch;
                    st.recompute_viewport();
                    st.publish_screen_rect(hwnd);
                    st.resized_dirty = true;
                }
                LRESULT(0)
            }
            WM_MOVE => {
                st.publish_screen_rect(hwnd);
                LRESULT(0)
            }
            // `WM_DPICHANGED` (0x02E0): apply the OS-suggested physical window rect when dragged
            // across monitors with different DPI scaling so `WM_SIZE` updates viewport & SwapChain.
            0x02E0 => {
                let suggested = lparam.0 as *const RECT;
                if !suggested.is_null() {
                    let r = *suggested;
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        r.left,
                        r.top,
                        (r.right - r.left).max(1),
                        (r.bottom - r.top).max(1),
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                LRESULT(0)
            }
            WM_SETCURSOR => {
                let hit_test = (lparam.0 & 0xFFFF) as u32;
                if hit_test == HTCLIENT {
                    let mut pt = POINT::default();
                    let in_video = GetCursorPos(&mut pt).is_ok()
                        && ScreenToClient(hwnd, &mut pt).as_bool()
                        && normalize_viewport_point(pt.x, pt.y, st.viewport, false).is_some();
                    if !in_video {
                        SetCursor(Some(st.cursor_state.default_arrow()));
                    } else if st.cursor_state.visible() {
                        SetCursor(Some(st.cursor_state.current()));
                    } else {
                        SetCursor(None);
                    }
                    return LRESULT(1);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_SETFOCUS => {
                st.input_tx.emit(SatelliteInputEvent::FocusChanged {
                    display_id: st.display_id,
                    generation: st.generation(),
                    lifecycle: st.lifecycle(),
                    focused: true,
                });
                LRESULT(0)
            }
            WM_KILLFOCUS => {
                let held = buttons_from_mask(st.buttons_mask);
                if st.buttons_mask != 0 {
                    st.buttons_mask = 0;
                    let _ = ReleaseCapture();
                }
                for button in held {
                    st.input_tx.emit(SatelliteInputEvent::Input {
                        surface_id: st.surface_id,
                        generation: st.generation(),
                        lifecycle: st.lifecycle(),
                        event: InputEvent::MouseButton {
                            surface_id: st.surface_id,
                            button,
                            pressed: false,
                        },
                    });
                }
                st.fullscreen_hotkey_down = false;
                st.input_tx.emit(SatelliteInputEvent::FocusChanged {
                    display_id: st.display_id,
                    generation: st.generation(),
                    lifecycle: st.lifecycle(),
                    focused: false,
                });
                LRESULT(0)
            }
            WM_CAPTURECHANGED => {
                // Only synthesize button releases when another window stole mouse capture while
                // buttons were still held; our own `ReleaseCapture()` runs after clearing
                // `buttons_mask` to 0 so normal drags stay silent here.
                if lparam.0 as isize != hwnd.0 as isize && st.buttons_mask != 0 {
                    let held = buttons_from_mask(st.buttons_mask);
                    st.buttons_mask = 0;
                    for button in held {
                        st.input_tx.emit(SatelliteInputEvent::Input {
                            surface_id: st.surface_id,
                            generation: st.generation(),
                            lifecycle: st.lifecycle(),
                            event: InputEvent::MouseButton {
                                surface_id: st.surface_id,
                                button,
                                pressed: false,
                            },
                        });
                    }
                }
                LRESULT(0)
            }
            WM_CANCELMODE => {
                if st.buttons_mask != 0 {
                    let held = buttons_from_mask(st.buttons_mask);
                    st.buttons_mask = 0;
                    let _ = ReleaseCapture();
                    for button in held {
                        st.input_tx.emit(SatelliteInputEvent::Input {
                            surface_id: st.surface_id,
                            generation: st.generation(),
                            lifecycle: st.lifecycle(),
                            event: InputEvent::MouseButton {
                                surface_id: st.surface_id,
                                button,
                                pressed: false,
                            },
                        });
                    }
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_MOUSEMOVE => {
                let (x, y) = unpack_point(lparam);
                st.ime_caret_client = POINT { x, y };
                let (vx, vy, vw, vh) = st.viewport;
                let in_viewport = (x as f32) >= vx
                    && (x as f32) <= vx + vw
                    && (y as f32) >= vy
                    && (y as f32) <= vy + vh;
                let mut resolved = None;
                if st.buttons_mask != 0 && !in_viewport {
                    let mut screen_pt = POINT { x, y };
                    if ClientToScreen(hwnd, &mut screen_pt).as_bool() {
                        let siblings = st.screen_rects.lock();
                        resolved = resolve_native_satellite_drag_target(
                            screen_pt.x,
                            screen_pt.y,
                            st.surface_id,
                            &siblings,
                        );
                    }
                }
                if let Some((target_sid, norm_x, norm_y)) = resolved {
                    st.input_tx.emit(SatelliteInputEvent::Input {
                        surface_id: st.surface_id,
                        generation: st.generation(),
                        lifecycle: st.lifecycle(),
                        event: InputEvent::MouseMoveAbsolute {
                            surface_id: target_sid,
                            norm_x,
                            norm_y,
                        },
                    });
                } else if let Some((norm_x, norm_y)) =
                    normalize_viewport_point(x, y, st.viewport, st.buttons_mask != 0)
                {
                    st.input_tx.emit(SatelliteInputEvent::Input {
                        surface_id: st.surface_id,
                        generation: st.generation(),
                        lifecycle: st.lifecycle(),
                        event: InputEvent::MouseMoveAbsolute {
                            surface_id: st.surface_id,
                            norm_x,
                            norm_y,
                        },
                    });
                }
                LRESULT(0)
            }
            WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
            | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
                // Each button owns one bit in `buttons_mask`; mouse capture is taken on the
                // first press and released when the last button goes up so drags outside the
                // client area still deliver `WM_MOUSEMOVE`.
                let (button, bit, pressed) = match msg {
                    WM_LBUTTONDOWN => (MouseButton::Left, 1u8 << 0, true),
                    WM_LBUTTONUP => (MouseButton::Left, 1u8 << 0, false),
                    WM_RBUTTONDOWN => (MouseButton::Right, 1u8 << 1, true),
                    WM_RBUTTONUP => (MouseButton::Right, 1u8 << 1, false),
                    WM_MBUTTONDOWN => (MouseButton::Middle, 1u8 << 2, true),
                    WM_MBUTTONUP => (MouseButton::Middle, 1u8 << 2, false),
                    WM_XBUTTONDOWN | WM_XBUTTONUP => {
                        // `XBUTTON2` (value 2) is the Forward button; `XBUTTON1` (and any
                        // unexpected value) maps to Back.
                        let xbtn = ((wparam.0 >> 16) & 0xFFFF) as u16;
                        let is_down = msg == WM_XBUTTONDOWN;
                        if xbtn == 2 {
                            (MouseButton::Forward, 1u8 << 4, is_down)
                        } else {
                            (MouseButton::Back, 1u8 << 3, is_down)
                        }
                    }
                    _ => unreachable!(),
                };
                if pressed {
                    if st.buttons_mask == 0 {
                        let _ = SetCapture(hwnd);
                    }
                    st.buttons_mask |= bit;
                } else {
                    st.buttons_mask &= !bit;
                    if st.buttons_mask == 0 {
                        let _ = ReleaseCapture();
                    }
                }
                let (x, y) = unpack_point(lparam);
                st.ime_caret_client = POINT { x, y };
                let (vx, vy, vw, vh) = st.viewport;
                let in_viewport = (x as f32) >= vx
                    && (x as f32) <= vx + vw
                    && (y as f32) >= vy
                    && (y as f32) <= vy + vh;
                let mut resolved_target = None;
                if !pressed && !in_viewport {
                    let mut screen_pt = POINT { x, y };
                    if ClientToScreen(hwnd, &mut screen_pt).as_bool() {
                        let siblings = st.screen_rects.lock();
                        resolved_target = resolve_native_satellite_drag_target(
                            screen_pt.x,
                            screen_pt.y,
                            st.surface_id,
                            &siblings,
                        );
                    }
                }
                let button_surface_id = if let Some((target_sid, norm_x, norm_y)) = resolved_target {
                    st.input_tx.emit(SatelliteInputEvent::Input {
                        surface_id: st.surface_id,
                        generation: st.generation(),
                        lifecycle: st.lifecycle(),
                        event: InputEvent::MouseMoveAbsolute {
                            surface_id: target_sid,
                            norm_x,
                            norm_y,
                        },
                    });
                    target_sid
                } else {
                    if let Some((norm_x, norm_y)) =
                        normalize_viewport_point(x, y, st.viewport, true)
                    {
                        st.input_tx.emit(SatelliteInputEvent::Input {
                            surface_id: st.surface_id,
                            generation: st.generation(),
                            lifecycle: st.lifecycle(),
                            event: InputEvent::MouseMoveAbsolute {
                                surface_id: st.surface_id,
                                norm_x,
                                norm_y,
                            },
                        });
                    }
                    st.surface_id
                };
                st.input_tx.emit(SatelliteInputEvent::Input {
                    surface_id: st.surface_id,
                    generation: st.generation(),
                    lifecycle: st.lifecycle(),
                    event: InputEvent::MouseButton {
                        surface_id: button_surface_id,
                        button,
                        pressed,
                    },
                });
                LRESULT(0)
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                // The high word of `wParam` is a signed multiple of `WHEEL_DELTA` (120), converted
                // here to wheel notches reported as a non-pixel-precise scroll.
                let raw_delta = ((wparam.0 >> 16) as i16) as f32 / 120.0;
                let (delta_x, delta_y) = if msg == WM_MOUSEHWHEEL {
                    (raw_delta, 0.0)
                } else {
                    (0.0, raw_delta)
                };
                st.input_tx.emit(SatelliteInputEvent::Input {
                    surface_id: st.surface_id,
                    generation: st.generation(),
                    lifecycle: st.lifecycle(),
                    event: InputEvent::MouseWheel {
                        surface_id: st.surface_id,
                        delta_x,
                        delta_y,
                        is_pixel_precise: false,
                    },
                });
                LRESULT(0)
            }
            WM_IME_STARTCOMPOSITION => {
                // Anchor the local composition window near the pointer; committed text is read
                // in WM_IME_COMPOSITION below.
                position_ime_windows(hwnd, st);
                LRESULT(0)
            }
            WM_IME_COMPOSITION => {
                let flags = lparam.0 as u32;
                if (flags & GCS_RESULTSTR.0) != 0 {
                    // SAFETY: `hwnd` is live on this thread; the input context is released on
                    // every path after it is obtained.
                    unsafe {
                        let himc = ImmGetContext(hwnd);
                        if !himc.is_invalid() {
                            if let Some(text) = read_ime_result_string(himc) {
                                st.input_tx.emit(SatelliteInputEvent::Input {
                                    surface_id: st.surface_id,
                                    generation: st.generation(),
                                    lifecycle: st.lifecycle(),
                                    event: InputEvent::UnicodeText { text },
                                });
                            }
                            let _ = ImmReleaseContext(hwnd, himc);
                        }
                    }
                } else if (flags & GCS_COMPSTR.0) != 0 {
                    // Intermediate preedit updates stay local to the IME UI; only move its
                    // composition/candidate windows so they follow the pointer.
                    position_ime_windows(hwnd, st);
                }
                // Returning 0 without DefWindowProc stops Windows from translating the commit
                // into additional WM_IME_CHAR/WM_CHAR messages (which would double-insert).
                LRESULT(0)
            }
            WM_IME_ENDCOMPOSITION => LRESULT(0),
            // Character messages are intentionally consumed: ordinary keys are already
            // forwarded by scancode via WM_KEYDOWN and IME commits via `UnicodeText` above, so
            // forwarding WM_CHAR/WM_IME_CHAR would duplicate every ASCII keystroke.
            WM_CHAR | WM_IME_CHAR => LRESULT(0),
            WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
                let pressed = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
                // Bit 30 of `lParam` is the previous key state; requiring `pressed && !was_down`
                // stops auto-repeat keystrokes from toggling fullscreen repeatedly.
                let was_down = ((lparam.0 >> 30) & 1) != 0;
                let vk_code = (wparam.0 & 0xFFFF) as u16;
                let scancode = ((lparam.0 >> 16) & 0xFF) as u16;
                let is_extended = ((lparam.0 >> 24) & 1) != 0;

                // `VK_PROCESSKEY` means the local IME consumed this keystroke; forwarding its
                // scancode would leak preedit letters to the remote host as stray input.
                if vk_code == VK_PROCESSKEY.0 {
                    return LRESULT(0);
                }

                // Only Ctrl+Alt+Shift+F toggles borderless 1:1 fullscreen on this satellite
                // screen; bare F11 (and any other key) is forwarded so remote browsers, editors
                // and debuggers receive F11 normally. A flag swallows the matching F release
                // even if the modifiers are released first.
                if vk_code == VK_F.0 {
                    // Once the chord's initial F press was swallowed, swallow every repeat and
                    // the matching release too even if modifiers are released first; otherwise a
                    // repeated F could reach the remote host without a matching key-up.
                    if st.fullscreen_hotkey_down {
                        if !pressed {
                            st.fullscreen_hotkey_down = false;
                        }
                        return LRESULT(0);
                    }
                    let ctrl = (GetAsyncKeyState(i32::from(VK_CONTROL.0)) as u16 & 0x8000) != 0;
                    let alt = (GetAsyncKeyState(i32::from(VK_MENU.0)) as u16 & 0x8000) != 0;
                    let shift = (GetAsyncKeyState(i32::from(VK_SHIFT.0)) as u16 & 0x8000) != 0;
                    if ctrl && alt && shift {
                        if pressed {
                            st.fullscreen_hotkey_down = true;
                            if !was_down {
                                st.toggle_fullscreen_req = true;
                            }
                        }
                        return LRESULT(0);
                    }
                }

                st.input_tx.emit(SatelliteInputEvent::Input {
                    surface_id: st.surface_id,
                    generation: st.generation(),
                    lifecycle: st.lifecycle(),
                    event: InputEvent::KeyboardKey {
                        scancode,
                        vk_code,
                        pressed,
                        is_extended,
                    },
                });
                LRESULT(0)
            }
            WM_CLOSE => {
                // Defer destruction to the message loop (which breaks on `close_req` and runs
                // the full teardown path); notify the manager so it can drop the closed worker.
                st.close_req = true;
                st.input_tx.emit(SatelliteInputEvent::WindowClosed {
                    display_id: st.display_id,
                    generation: st.generation(),
                    lifecycle: st.lifecycle(),
                });
                LRESULT(0)
            }
            WM_DESTROY => LRESULT(0),
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    /// Extracts signed `(x, y)` client coordinates from the `lParam` of a mouse message.
    ///
    /// Each coordinate occupies the low/high 16 bits and must be sign-extended because client
    /// coordinates can be negative while the mouse is captured outside the window.
    #[inline]
    fn unpack_point(lparam: LPARAM) -> (i32, i32) {
        let x = (lparam.0 & 0xFFFF) as i16 as i32;
        let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
        (x, y)
    }

    /// Enumerates active local physical monitors via `EnumDisplayMonitors`, sorted by
    /// `(left, top)` in virtual-screen coordinates.
    ///
    /// Returns an empty vector if Win32 enumeration yields no monitors or fails.
    pub fn enumerate_local_monitors_win32() -> Vec<LocalMonitorRect> {
        /// `EnumDisplayMonitors` callback that appends one [`LocalMonitorRect`] per monitor.
        ///
        /// # Safety
        ///
        /// `lparam` must be a valid pointer to a `Vec<LocalMonitorRect>` that is not aliased
        /// during the enumeration; it is passed by `enumerate_local_monitors_win32` and lives
        /// for the whole call.
        unsafe extern "system" fn enum_cb(
            hmon: HMONITOR,
            _hdc: HDC,
            _rc: *mut RECT,
            lparam: LPARAM,
        ) -> BOOL {
            let list = &mut *(lparam.0 as *mut Vec<LocalMonitorRect>);
            let mut mi = MONITORINFOEXW {
                monitorInfo: MONITORINFO {
                    cbSize: mem::size_of::<MONITORINFOEXW>() as u32,
                    ..Default::default()
                },
                ..Default::default()
            };
            if GetMonitorInfoW(hmon, &mut mi.monitorInfo).as_bool() {
                let info = mi.monitorInfo;
                list.push(LocalMonitorRect {
                    device_id: super::hash_device_name(&mi.szDevice),
                    left: info.rcMonitor.left,
                    top: info.rcMonitor.top,
                    right: info.rcMonitor.right,
                    bottom: info.rcMonitor.bottom,
                    work_left: info.rcWork.left,
                    work_top: info.rcWork.top,
                    work_right: info.rcWork.right,
                    work_bottom: info.rcWork.bottom,
                    is_primary: (info.dwFlags & 1) != 0,
                    os_monitor_index: None,
                });
            }
            BOOL(1)
        }

        let mut monitors: Vec<LocalMonitorRect> = Vec::new();
        // SAFETY: `monitors` is a live stack Vec whose address is passed as `lParam` only for the
        // duration of the synchronous enumeration and is not otherwise borrowed.
        unsafe {
            let _ = EnumDisplayMonitors(
                None,
                None,
                Some(enum_cb),
                LPARAM((&mut monitors as *mut Vec<LocalMonitorRect>) as isize),
            );
        }
        monitors.sort_by_key(|m| (m.left, m.top));
        monitors
    }

    /// Encodes `s` as NUL-terminated UTF-16 for Win32 wide-string APIs.
    fn to_utf16_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Maximum number of retained replay frames across open satellite windows.
    const MAX_REPLAY_FRAMES: usize = 8;
    /// Maximum total retained bytes for replay frames across open satellite windows.
    const MAX_REPLAY_BYTES: usize = 128 * 1024 * 1024;

    /// Multi-monitor native Win32 D3D11 Flip-Model satellite window manager.
    pub struct InnerManager {
        /// Cloned into each spawned satellite window for event delivery.
        input_tx: SatelliteEventSender,
        /// Open satellite windows keyed by remote `display_id`.
        windows: HashMap<u32, Arc<SatelliteWindowWorker>>,
        /// Latest window generation per display shared with previously handed-out frame sinks.
        sink_generations: HashMap<u32, Arc<AtomicU64>>,
        /// Monotonic generator for unique window generations within this manager.
        next_generation: u64,
        /// Whether windows created from now on are shown immediately.
        show_windows: bool,
        /// Most recent frame retained per display so a rebound or recreated window can replay
        /// it immediately when its track binding still matches.
        replay_frames: HashMap<u32, PendingFrame>,
        /// Bindings whose new or rebound window had no matching frame to replay and therefore
        /// need a fresh keyframe from the host, tagged with `(track_id, display_id,
        /// track_generation)` so a later rollback only requests frames for the surviving binding.
        keyframe_requests: Vec<(u16, u32, u64)>,
        /// Virtual-desktop screen rectangles of live native satellite viewports.
        screen_rects: Arc<Mutex<BTreeMap<u32, SatelliteScreenRect>>>,
    }

    struct SyncAdapter<'a, F> {
        inner: &'a mut InnerManager,
        track_for_display: F,
        borderless_fullscreen: bool,
    }

    impl<F: Fn(u32) -> (u16, u64)> super::TopologySyncBackend for SyncAdapter<'_, F> {
        fn window_snapshots(&self) -> Vec<(u32, u64)> {
            self.inner
                .windows
                .iter()
                .map(|(&display_id, worker)| (display_id, worker.generation()))
                .collect()
        }

        fn close_window(&mut self, display_id: u32) {
            self.inner.close_window(display_id);
        }

        fn open_or_update_window(
            &mut self,
            display: &DisplayDescriptor,
            monitor: LocalMonitorRect,
        ) -> Result<WindowUpdate, String> {
            let (track_id, track_generation) = (self.track_for_display)(display.display_id);
            let spec = SatelliteDisplaySpec::from_descriptor(display, track_id, track_generation);
            self.inner
                .open_or_update_window_on(spec, monitor, self.borderless_fullscreen)
        }

        fn restore_rebound_window(&mut self, display_id: u32, previous_binding: (u16, u64)) {
            self.inner
                .restore_rebound_window(display_id, previous_binding);
        }

        fn can_reuse_window(&self, display_id: u32, monitor: LocalMonitorRect) -> bool {
            self.inner.windows.get(&display_id).is_some_and(|existing| {
                super::should_reuse_window(
                    existing.mailbox.telem.closed.load(Ordering::Acquire),
                    existing.monitor.placement(),
                    monitor.placement(),
                )
            })
        }
    }

    impl InnerManager {
        /// Creates an empty manager whose windows are shown on creation.
        pub fn new(input_tx: Sender<SequencedSatelliteEvent>) -> Self {
            Self {
                input_tx: SatelliteEventSender::new(input_tx),
                windows: HashMap::new(),
                sink_generations: HashMap::new(),
                next_generation: 0,
                show_windows: true,
                replay_frames: HashMap::new(),
                keyframe_requests: Vec::new(),
                screen_rects: Arc::new(Mutex::new(BTreeMap::new())),
            }
        }

        pub fn set_event_waker(&mut self, waker: Arc<dyn Fn() + Send + Sync>) {
            self.input_tx.set_waker(waker);
        }

        /// Caches `frame` for replay into `display_id`'s next rebind or recreated window,
        /// keeping the replay cache bounded in entry count and total RGBA bytes.
        ///
        /// A frame larger than the whole byte budget is dropped; otherwise retained frames for
        /// other displays are evicted until both bounds hold. An evicted window simply requests a
        /// fresh keyframe when it is next rebound.
        fn cache_replay_frame(&mut self, display_id: u32, frame: PendingFrame) {
            let frame_bytes = frame.rgba.capacity();
            if frame_bytes > MAX_REPLAY_BYTES {
                self.replay_frames.remove(&display_id);
                return;
            }
            self.replay_frames.insert(display_id, frame);
            let mut total_bytes: usize = self
                .replay_frames
                .values()
                .map(|retained| retained.rgba.capacity())
                .sum();
            while self.replay_frames.len() > MAX_REPLAY_FRAMES || total_bytes > MAX_REPLAY_BYTES {
                let Some(&evicted_id) = self
                    .replay_frames
                    .keys()
                    .find(|&&candidate| candidate != display_id)
                else {
                    break;
                };
                if let Some(removed) = self.replay_frames.remove(&evicted_id) {
                    total_bytes = total_bytes.saturating_sub(removed.rgba.capacity());
                }
            }
        }

        /// Inserts a headless worker for tests so reuse behavior can be exercised without a window.
        #[cfg(test)]
        pub fn test_insert_window(
            &mut self,
            spec: SatelliteDisplaySpec,
            monitor: LocalMonitorRect,
            generation: u64,
            frames_presented: u64,
        ) {
            let mailbox = Arc::new(SharedFrameMailbox::new(
                spec.width,
                spec.height,
                false,
                generation,
            ));
            for _ in 0..frames_presented {
                mailbox.record_present(generation, spec.width, spec.height, 42, false);
            }
            let worker = Arc::new(SatelliteWindowWorker {
                display_id: spec.display_id,
                track_id: AtomicU32::new(u32::from(spec.track_id)),
                track_generation: AtomicU64::new(spec.track_generation),
                monitor,
                hwnd_raw: 0,
                mailbox,
                stop: Arc::new(AtomicBool::new(false)),
                join: Mutex::new(None),
            });
            self.sink_generations
                .insert(spec.display_id, Arc::new(AtomicU64::new(generation)));
            self.windows.insert(spec.display_id, worker);
            self.next_generation = self.next_generation.max(generation);
        }

        /// Returns the current sink generation stored for `display_id`, if the slot exists.
        #[cfg(test)]
        pub fn test_sink_generation(&self, display_id: u32) -> Option<u64> {
            self.sink_generations
                .get(&display_id)
                .map(|generation| generation.load(Ordering::Acquire))
        }

        /// Records a presentation for `display_id` from `frame_generation` without a window thread.
        #[cfg(test)]
        pub fn test_record_present(
            &self,
            display_id: u32,
            frame_generation: u64,
            capture_pts_us: u64,
        ) {
            if let Some(worker) = self.windows.get(&display_id) {
                worker
                    .mailbox
                    .record_present(frame_generation, 1920, 1080, capture_pts_us, false);
            }
        }

        /// Queues a synthetic presented frame for `display_id` bound to the worker's current
        /// generation and track binding, for replay and keyframe tests.
        #[cfg(test)]
        pub fn test_push_frame(
            &self,
            display_id: u32,
            width: u32,
            height: u32,
            capture_pts_us: u64,
        ) -> bool {
            let Some(worker) = self.windows.get(&display_id) else {
                return false;
            };
            let frame = PendingFrame {
                width,
                height,
                capture_pts_us,
                rgba: vec![0u8; (width as usize) * (height as usize) * 4],
                generation: worker.generation(),
                track_id: worker.track_binding().0,
                track_generation: worker.track_binding().1,
            };
            worker.mailbox.store_presented_frame(frame);
            true
        }

        /// Returns `(generation, track_id, track_generation)` of the queued frame for `display_id`.
        #[cfg(test)]
        pub fn test_latest_frame(&self, display_id: u32) -> Option<(u64, u16, u64)> {
            let worker = self.windows.get(&display_id)?;
            let slot = worker.mailbox.latest_frame.lock();
            slot.as_ref()
                .map(|frame| (frame.generation, frame.track_id, frame.track_generation))
        }

        /// Takes the newest retained frame metadata from `display_id`'s mailbox.
        #[cfg(test)]
        pub fn test_take_recent_frame(&self, display_id: u32) -> Option<(u64, u16, u64)> {
            let worker = self.windows.get(&display_id)?;
            worker
                .mailbox
                .take_recent_frame()
                .map(|frame| (frame.generation, frame.track_id, frame.track_generation))
        }

        /// Applies queued generation commands exactly as the headless window thread would.
        #[cfg(test)]
        pub fn test_drain_window_commands(&self, display_id: u32) {
            let Some(worker) = self.windows.get(&display_id) else {
                return;
            };
            let cmds = worker.mailbox.cmds.lock().take();
            if let Some(generation) = cmds.rebind {
                worker.mailbox.reset_present_receipts(generation);
            }
        }

        /// Applies a rebind command for `generation` as a window thread that already drained it
        /// would, without going through the mailbox.
        #[cfg(test)]
        pub fn test_apply_rebind_command(&self, display_id: u32, generation: u64) -> bool {
            self.windows
                .get(&display_id)
                .is_some_and(|worker| worker.mailbox.reset_present_receipts(generation))
        }

        /// Takes the pending rebind generation out of the mailbox without applying it, simulating
        /// a window thread that drained `Rebind` but has not executed it yet.
        #[cfg(test)]
        pub fn test_take_rebind_command(&self, display_id: u32) -> Option<u64> {
            let worker = self.windows.get(&display_id)?;
            worker.mailbox.cmds.lock().take_rebind()
        }

        /// Returns the number of replay frames currently retained by the manager.
        #[cfg(test)]
        pub fn test_replay_cache_len(&self) -> usize {
            self.replay_frames.len()
        }

        /// Returns whether `display_id`'s mailbox would still present `frame_generation`.
        #[cfg(test)]
        pub fn test_frame_can_present(&self, display_id: u32, frame_generation: u64) -> bool {
            self.windows
                .get(&display_id)
                .is_some_and(|worker| worker.mailbox.frame_can_present(frame_generation))
        }

        /// Applies any queued rebind and returns whether `frame_generation` may present now.
        #[cfg(test)]
        pub fn test_frame_may_present(&self, display_id: u32, frame_generation: u64) -> bool {
            self.windows
                .get(&display_id)
                .is_some_and(|worker| worker.mailbox.frame_may_present(frame_generation))
        }

        /// Allocates the next nonzero unique window generation.
        fn allocate_generation(&mut self) -> u64 {
            self.next_generation = self.next_generation.wrapping_add(1);
            if self.next_generation == 0 {
                self.next_generation = 1;
            }
            self.next_generation
        }

        /// Returns the immutable lifecycle number of the window mapped to `display_id`, if any.
        pub fn window_lifecycle(&self, display_id: u32) -> Option<u64> {
            self.windows
                .get(&display_id)
                .map(|worker| worker.mailbox.telem.lifecycle)
        }

        /// Returns and clears the bindings whose windows requested a fresh keyframe since the
        /// last call, sorted and deduplicated.
        pub fn drain_keyframe_requests(&mut self) -> Vec<(u16, u32, u64)> {
            let mut drained = std::mem::take(&mut self.keyframe_requests);
            drained.sort_unstable();
            drained.dedup();
            drained
        }

        /// Returns and clears the display IDs whose windows requested a fresh keyframe since the
        /// last call, sorted ascending and deduplicated.
        pub fn drain_keyframe_displays(&mut self) -> Vec<u32> {
            let mut drained: Vec<u32> = self
                .drain_keyframe_requests()
                .into_iter()
                .map(|(_, display_id, _)| display_id)
                .collect();
            drained.sort_unstable();
            drained.dedup();
            drained
        }

        /// Rebinds a reused window to another track binding, rotating its generation, resetting
        /// present receipts and replaying a retained matching frame or requesting a keyframe.
        fn rebind_window(
            &mut self,
            display_id: u32,
            worker: &Arc<SatelliteWindowWorker>,
            track_id: u16,
            track_generation: u64,
        ) {
            let target_binding = (track_id, track_generation);
            if let Some(frame) = worker.mailbox.take_recent_frame() {
                let matches_target = (frame.track_id, frame.track_generation) == target_binding;
                if matches_target || !self.replay_frames.contains_key(&display_id) {
                    self.cache_replay_frame(display_id, frame);
                }
            }
            let generation = self.allocate_generation();
            let current = self
                .sink_generations
                .entry(display_id)
                .or_insert_with(|| Arc::new(AtomicU64::new(0)));
            // Revoke the old sink immediately and publish the new requested generation so the
            // input gate closes at once (events and applied telemetry still carry the old
            // generation). Applied generation and receipts are rotated only by the window thread
            // when it handles `WindowCmd::Rebind`, keeping rebind ordered with Present.
            current.store(0, Ordering::Release);
            worker
                .mailbox
                .requested_generation
                .store(generation, Ordering::Release);
            worker.set_track_binding(track_id, track_generation);
            worker.send_cmd(WindowCmd::Rebind(generation));
            current.store(generation, Ordering::Release);
            self.replay_or_request_keyframe(display_id, target_binding);
        }

        /// Replays a retained frame into the window's mailbox when its binding matches, or
        /// queues a keyframe request otherwise.
        fn replay_or_request_keyframe(&mut self, display_id: u32, binding: (u16, u64)) {
            let Some(worker) = self.windows.get(&display_id).cloned() else {
                return;
            };
            let replayable = self
                .replay_frames
                .get(&display_id)
                .is_some_and(|frame| (frame.track_id, frame.track_generation) == binding);
            if !replayable {
                self.keyframe_requests
                    .push((binding.0, display_id, binding.1));
                return;
            }
            let Some(mut frame) = self.replay_frames.remove(&display_id) else {
                return;
            };
            frame.generation = worker.requested_generation();
            let mut slot = worker.mailbox.latest_frame.lock();
            // Keep a frame already enqueued by a new-generation sink; replace an empty slot or a
            // stale previous-generation frame so the pending Rebind reset cannot discard the
            // only replayable frame and leave the window blank.
            let keep_existing = slot
                .as_ref()
                .is_some_and(|existing| existing.generation == frame.generation);
            if !keep_existing {
                *slot = Some(frame);
                drop(slot);
                worker.wake();
            }
        }

        /// Restores a window rebound by a failed topology sync back to its previous binding.
        pub(super) fn restore_rebound_window(
            &mut self,
            display_id: u32,
            previous_binding: (u16, u64),
        ) {
            let Some(worker) = self.windows.get(&display_id).cloned() else {
                return;
            };
            if worker.track_binding() != previous_binding {
                self.rebind_window(display_id, &worker, previous_binding.0, previous_binding.1);
            }
        }

        /// Returns the actual `(track_id, track_generation)` binding of `display_id`'s live
        /// window, including a queued Rebind or rollback that the window thread has not applied yet.
        pub fn window_track_binding(&self, display_id: u32) -> Option<(u16, u64)> {
            self.windows
                .get(&display_id)
                .map(|worker| worker.track_binding())
        }

        /// Returns the final manager binding `(track_id, display_id, track_generation)` for
        /// every live window, including a rollback whose Rebind command is still queued.
        pub fn window_track_bindings(&self) -> Vec<(u16, u32, u64)> {
            let mut bindings: Vec<_> = self
                .windows
                .iter()
                .map(|(&display_id, worker)| {
                    let (track_id, track_generation) = worker.track_binding();
                    (track_id, display_id, track_generation)
                })
                .collect();
            bindings.sort_unstable();
            bindings
        }

        /// Sets whether windows spawned after this call become visible immediately.
        ///
        /// Existing windows are unaffected.
        pub fn set_show_windows(&mut self, show: bool) {
            self.show_windows = show;
        }

        /// Creates a satellite window for `spec.display_id` or updates it if one is still open.
        ///
        /// `monitor_slot` is resolved against the current local monitors modulo their count.
        /// If an entry exists, is not closed and already occupies the same monitor identity and
        /// geometry, the window is reused: a changed `(track_id, track_generation)` binding
        /// rotates its window generation and resets present receipts before the spec/title update
        /// is queued. Otherwise the stale entry is shut down and a new window thread is spawned
        /// on the resolved monitor.
        pub fn open_or_update_window(
            &mut self,
            spec: SatelliteDisplaySpec,
            monitor_slot: usize,
            borderless_fullscreen: bool,
        ) -> Result<(), String> {
            let monitors = super::local_monitors();
            let monitor = super::target_monitor_for_slot(&monitors, monitor_slot);
            self.open_or_update_window_on(spec, monitor, borderless_fullscreen)
                .map(|_| ())
        }

        /// Creates or updates a satellite window for `spec` on an explicit local monitor.
        ///
        /// If an entry exists, is not closed and already occupies the same monitor identity and
        /// geometry, the window is reused. When the requested `(track_id, track_generation)`
        /// binding differs from the binding the window was serving, the reused window receives a
        /// fresh nonzero generation, queued old-track frames are dropped and its present receipts
        /// are reset so cumulative counts never leak into the new track's metrics. Otherwise the
        /// stale entry is shut down and a new window thread with a fresh generation is spawned on
        /// `monitor` so a mapping receipt or local monitor change can rebind open windows.
        pub fn open_or_update_window_on(
            &mut self,
            spec: SatelliteDisplaySpec,
            monitor: LocalMonitorRect,
            borderless_fullscreen: bool,
        ) -> Result<WindowUpdate, String> {
            let requested = monitor.placement();
            let requested_binding = (spec.track_id, spec.track_generation);
            if let Some(existing) = self.windows.get(&spec.display_id).cloned() {
                if super::should_reuse_window(
                    existing.mailbox.telem.closed.load(Ordering::Acquire),
                    existing.monitor.placement(),
                    requested,
                ) {
                    let previous_binding = existing.track_binding();
                    let update = if previous_binding != requested_binding {
                        self.rebind_window(
                            spec.display_id,
                            &existing,
                            spec.track_id,
                            spec.track_generation,
                        );
                        WindowUpdate::Rebound { previous_binding }
                    } else {
                        WindowUpdate::Reused
                    };
                    existing.send_cmd(WindowCmd::UpdateSpec(spec));
                    return Ok(update);
                }
            }
            if let Some(old) = self.windows.remove(&spec.display_id) {
                if let Some(frame) = old.mailbox.take_recent_frame() {
                    self.cache_replay_frame(spec.display_id, frame);
                }
                // Retire any sink from the old worker before teardown so it becomes inert.
                if let Some(current) = self.sink_generations.remove(&spec.display_id) {
                    current.store(0, Ordering::Release);
                }
                old.shutdown();
            }
            if !window_thread_can_spawn(spec.display_id) {
                self.replay_frames.remove(&spec.display_id);
                return Err(format!(
                    "satellite window #{} is still shutting down",
                    spec.display_id
                ));
            }
            let generation = self.allocate_generation();
            let worker = match SatelliteWindowWorker::spawn(
                spec.clone(),
                generation,
                monitor,
                borderless_fullscreen,
                self.show_windows,
                self.input_tx.clone(),
                Arc::clone(&self.screen_rects),
            ) {
                Ok(worker) => Arc::new(worker),
                Err(err) => {
                    self.replay_frames.remove(&spec.display_id);
                    return Err(err);
                }
            };
            let current = self
                .sink_generations
                .entry(spec.display_id)
                .or_insert_with(|| Arc::new(AtomicU64::new(0)));
            current.store(generation, Ordering::Release);
            self.windows.insert(spec.display_id, worker);
            self.replay_or_request_keyframe(
                spec.display_id,
                (spec.track_id, spec.track_generation),
            );
            Ok(WindowUpdate::Created)
        }

        /// Reconciles mapped windows with `displays` and rolls back newly created or replaced
        /// windows when a later window fails to open.
        pub fn sync_topology(
            &mut self,
            displays: &[DisplayDescriptor],
            mapping_report: Option<&DisplayMappingReport>,
            track_for_display: impl Fn(u32) -> (u16, u64),
            borderless_fullscreen: bool,
        ) -> Result<(), String> {
            let monitors = super::planned_satellite_monitors(displays, mapping_report);
            let mut adapter = SyncAdapter {
                inner: self,
                track_for_display,
                borderless_fullscreen,
            };
            let result = super::sync_topology_windows(&mut adapter, displays, &monitors);
            // Retained replay frames only serve rollbacks inside this sync transaction; once the
            // topology settles they are released so closed or churned bindings cannot pin frames.
            self.replay_frames.clear();
            result
        }

        /// Returns display IDs whose existing windows the next `sync_topology` will remove,
        /// recreate or rebind to another track or decoder generation, using the same placement
        /// plan as [`super::SatelliteWindowManager::sync_topology`].
        pub fn displays_to_replace_or_remove(
            &self,
            displays: &[DisplayDescriptor],
            mapping_report: Option<&DisplayMappingReport>,
            track_for_display: impl Fn(u32) -> (u16, u64),
        ) -> Vec<u32> {
            let existing: Vec<(u32, super::MonitorPlacement, bool, (u16, u64))> = self
                .windows
                .iter()
                .map(|(&display_id, worker)| {
                    (
                        display_id,
                        worker.monitor.placement(),
                        worker.mailbox.telem.closed.load(Ordering::Acquire),
                        worker.track_binding(),
                    )
                })
                .collect();
            let requested = super::planned_satellite_monitors(displays, mapping_report);
            super::windows_invalidated_by_sync(&existing, displays, &requested, track_for_display)
        }

        /// Forwards a frame to the worker for `display_id` without removing it from the map.
        ///
        /// Returns an error if no window is open for `display_id` or if the worker rejects the
        /// frame (closed window, invalid buffer size, or placement error).
        pub fn present_rgba(
            &self,
            display_id: u32,
            width: u32,
            height: u32,
            rgba: &[u8],
            capture_pts_us: u64,
            wait_for_present: bool,
        ) -> Result<(), String> {
            let worker = self
                .windows
                .get(&display_id)
                .ok_or_else(|| format!("satellite window #{display_id} not open"))?;
            worker.present_rgba_sync(width, height, rgba, capture_pts_us, wait_for_present, None)
        }

        /// Returns a frame sink that asynchronously presents frames to `display_id`'s worker.
        ///
        /// The sink holds an `Arc` to the worker, but closing or replacing a window actively
        /// stops and joins its thread, so an outstanding sink never keeps the window alive; its
        /// generation check merely makes stale sinks inert. The sink is only handed out when the
        /// window's actual `(track_id, track_generation)` binding matches the caller's full
        /// binding triple, so a stale slot generation is never wired to a rebound window. Returns
        /// `None` if no window is open for `display_id` or the binding differs.
        pub fn make_frame_sink_for(
            &self,
            display_id: u32,
            track_id: u16,
            track_generation: u64,
        ) -> Option<RgbaFrameSink> {
            let worker = self.windows.get(&display_id)?;
            if worker.track_binding() != (track_id, track_generation) {
                return None;
            }
            self.make_frame_sink(display_id)
        }

        pub fn make_frame_sink(&self, display_id: u32) -> Option<RgbaFrameSink> {
            let worker = self.windows.get(&display_id)?.clone();
            let generation = worker.requested_generation();
            let binding = worker.track_binding();
            let current = self.sink_generations.get(&display_id)?.clone();
            Some(Arc::new(move |view: RgbaFrameView<'_>| {
                // A sink handed out for an earlier window or track generation must never feed a
                // replaced or rebound window, even before its old worker thread has fully unwound.
                if current.load(Ordering::Acquire) != generation
                    || worker.requested_generation() != generation
                    || worker.track_binding() != binding
                    || view.track_id != binding.0
                {
                    return;
                }
                // The sink signature has no error channel; present failures (for example while the
                // window is closing) are intentionally dropped here.
                let _ = worker.present_rgba_sync(
                    view.width,
                    view.height,
                    view.rgba,
                    view.capture_pts_us,
                    false,
                    Some(generation),
                );
            }))
        }

        /// Returns the generation currently requested for the window mapped to `display_id`,
        /// including a queued `Rebind` not yet applied by the window thread.
        ///
        /// Input gating compares window events and applied telemetry (which carry the applied
        /// generation) against this requested value, so a rebind closes the gate immediately
        /// until the window thread applies it and presents a frame of the new generation.
        pub fn window_generation(&self, display_id: u32) -> Option<u64> {
            self.windows
                .get(&display_id)
                .map(|w| w.requested_generation())
        }

        /// Queues a cursor update for the window matching `cursor.surface_id` (cast to `u32`).
        ///
        /// Updates for unknown displays are silently ignored.
        pub fn update_cursor(&self, cursor: SatelliteCursorUpdate) {
            let did = cursor.surface_id as u32;
            if let Some(worker) = self.windows.get(&did) {
                worker.send_cmd(WindowCmd::UpdateCursor(cursor));
            }
        }

        /// Queues a borderless-fullscreen toggle for `display_id`; ignored if not open.
        pub fn toggle_fullscreen(&self, display_id: u32) {
            if let Some(worker) = self.windows.get(&display_id) {
                worker.send_cmd(WindowCmd::ToggleFullscreen);
            }
        }

        /// Queues a show/hide request for `display_id`; ignored if not open.
        pub fn set_visible(&self, display_id: u32, visible: bool) {
            if let Some(worker) = self.windows.get(&display_id) {
                worker.send_cmd(WindowCmd::SetVisible(visible));
            }
        }

        /// Removes `display_id` from the map and actively stops and joins its window thread.
        ///
        /// Shutdown signals the worker's stop flag directly instead of waiting for outstanding
        /// [`RgbaFrameSink`] references to drop, so replaced or closed windows exit promptly.
        /// Any sink previously handed out for this display is invalidated at the same time.
        pub fn close_window(&mut self, display_id: u32) {
            // Release every cached replay frame and pending keyframe request for the display.
            self.replay_frames.remove(&display_id);
            self.keyframe_requests
                .retain(|&(_, keyed_display_id, _)| keyed_display_id != display_id);
            // Window generations are always nonzero; store zero into the shared token before
            // dropping it so every sink still holding the old Arc becomes inert.
            if let Some(current) = self.sink_generations.remove(&display_id) {
                current.store(0, Ordering::Release);
            }
            if let Some(worker) = self.windows.remove(&display_id) {
                worker.shutdown();
            }
        }

        /// Requests shutdown of every open satellite window and clears the map, replay cache,
        /// sink tokens and pending keyframe requests.
        pub fn close_all(&mut self) {
            let ids: Vec<u32> = self.windows.keys().copied().collect();
            for id in ids {
                self.close_window(id);
            }
            self.replay_frames.clear();
            for (_, current) in self.sink_generations.drain() {
                current.store(0, Ordering::Release);
            }
            self.keyframe_requests.clear();
        }

        /// Returns a telemetry snapshot for `display_id`, or `None` if no such window is mapped.
        pub fn telemetry(&self, display_id: u32) -> Option<SwapChainTelemetry> {
            self.windows.get(&display_id).map(|w| w.telemetry())
        }

        /// Returns the display IDs of mapped windows whose threads have not begun teardown,
        /// sorted ascending.
        pub fn active_display_ids(&self) -> Vec<u32> {
            let mut ids: Vec<u32> = self
                .windows
                .iter()
                .filter(|(_, w)| !w.mailbox.telem.closed.load(Ordering::Acquire))
                .map(|(&id, _)| id)
                .collect();
            ids.sort_unstable();
            ids
        }
    }

    #[cfg(test)]
    mod presentation_tests {
        use super::*;
        use std::sync::mpsc;

        #[test]
        fn present_telemetry_never_observes_new_generation_with_old_receipts() {
            let mailbox = Arc::new(SharedFrameMailbox::new(1920, 1080, false, 5));
            for _ in 0..100 {
                mailbox.record_present(5, 1920, 1080, 42, false);
            }
            let before = mailbox.receipts();
            assert_eq!(
                (
                    before.generation,
                    before.frames_presented,
                    before.last_capture_pts_us,
                    before.frame_width,
                    before.frame_height,
                ),
                (5, 100, 42, 1920, 1080)
            );
            mailbox.requested_generation.store(9, Ordering::Release);

            // Pause the reset after it wrote generation=9 but before it cleared the counters,
            // while it holds the receipts lock, then prove a concurrent reader cannot observe a
            // torn (new generation, old counters) snapshot.
            let (entered_tx, entered_rx) = mpsc::channel::<()>();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let entered_tx = std::sync::Mutex::new(Some(entered_tx));
            let release_rx = std::sync::Mutex::new(release_rx);
            *mailbox
                .reset_pause_hook
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::new(move || {
                if let Some(tx) = entered_tx
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take()
                {
                    let _ = tx.send(());
                }
                let _ = release_rx
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .recv();
            }));
            let reset_mailbox = Arc::clone(&mailbox);
            let reset = std::thread::spawn(move || reset_mailbox.reset_present_receipts(9));
            entered_rx.recv().expect("reset reached pause hook");
            let read_mailbox = Arc::clone(&mailbox);
            let (read_tx, read_rx) = mpsc::channel();
            let reader = std::thread::spawn(move || {
                let receipts = read_mailbox.receipts();
                let _ = read_tx.send((
                    receipts.generation,
                    receipts.frames_presented,
                    receipts.last_capture_pts_us,
                ));
            });
            assert!(
                read_rx.recv_timeout(Duration::from_millis(80)).is_err(),
                "telemetry must block on the reset critical section instead of returning a torn snapshot"
            );
            release_tx.send(()).expect("release reset hook");
            assert!(reset.join().expect("reset thread"));
            let (generation, presented, pts) = read_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("reader completes after reset");
            assert_eq!((generation, presented, pts), (9, 0, 0));
            reader.join().expect("reader thread");
            let after = mailbox.receipts();
            assert_eq!(
                (
                    after.generation,
                    after.frames_presented,
                    after.last_capture_pts_us,
                    after.frame_width,
                    after.frame_height,
                    after.direct_copy_1to1,
                ),
                (9, 0, 0, 0, 0, false)
            );
        }

        #[test]
        fn window_command_mailbox_coalesces_continuous_updates_and_keeps_toggle_parity() {
            let spec = |width: u32| SatelliteDisplaySpec {
                display_id: 10,
                track_id: 7,
                track_generation: 1,
                name: "DISPLAY10".into(),
                width,
                height: 1080,
                refresh_hz: 60,
            };
            let cursor = |x: i32| SatelliteCursorUpdate {
                surface_id: 10,
                x,
                y: 0,
                visible: true,
                shape_hash: 0,
                shape: None,
            };
            let mut mailbox = CommandMailbox::default();
            mailbox.push(WindowCmd::UpdateSpec(spec(640)));
            mailbox.push(WindowCmd::UpdateSpec(spec(1280)));
            mailbox.push(WindowCmd::UpdateCursor(cursor(1)));
            mailbox.push(WindowCmd::UpdateCursor(cursor(2)));
            mailbox.push(WindowCmd::SetVisible(true));
            mailbox.push(WindowCmd::SetVisible(false));
            mailbox.push(WindowCmd::Rebind(2));
            mailbox.push(WindowCmd::Rebind(3));
            mailbox.push(WindowCmd::ToggleFullscreen);
            let drained = mailbox.take();
            assert_eq!(drained.spec.expect("spec").width, 1280);
            assert_eq!(drained.cursor.expect("cursor").x, 2);
            assert_eq!(drained.visible, Some(false));
            assert_eq!(drained.rebind, Some(3));
            assert!(drained.toggle_fullscreen);
            assert!(mailbox.take().spec.is_none());

            let mut parity = CommandMailbox::default();
            parity.push(WindowCmd::ToggleFullscreen);
            parity.push(WindowCmd::ToggleFullscreen);
            assert!(!parity.take().toggle_fullscreen);

            let mut partial = CommandMailbox::default();
            partial.push(WindowCmd::UpdateSpec(spec(1)));
            partial.push(WindowCmd::Rebind(4));
            assert_eq!(partial.take_rebind(), Some(4));
            let remaining = partial.take();
            assert_eq!(remaining.spec.expect("spec").width, 1);
            assert_eq!(remaining.rebind, None);
        }

        #[test]
        fn replay_cache_is_bounded_and_released_on_close_and_after_sync() {
            let (tx, _rx) = mpsc::channel();
            let mut inner = InnerManager::new(tx);
            let monitor = super::super::synthetic_monitor();
            let spec = |display_id: u32, track_generation: u64| SatelliteDisplaySpec {
                display_id,
                track_id: 7,
                track_generation,
                name: format!("DISPLAY{display_id}"),
                width: 1,
                height: 1,
                refresh_hz: 60,
            };

            // Closing a window releases its cached replay frame, sink token and keyframe request.
            inner.test_insert_window(spec(10, 5), monitor, 1, 0);
            assert!(inner.test_push_frame(10, 1, 1, 100));
            inner
                .open_or_update_window_on(spec(10, 3), monitor, false)
                .expect("rebind caches the previous binding frame");
            assert_eq!(inner.test_replay_cache_len(), 1);
            assert!(!inner.drain_keyframe_requests().is_empty());
            inner.test_insert_window(spec(11, 5), monitor, 1, 0);
            assert!(inner.test_push_frame(11, 1, 1, 100));
            inner
                .open_or_update_window_on(spec(11, 3), monitor, false)
                .expect("rebind caches the second display frame");
            assert_eq!(inner.test_replay_cache_len(), 2);
            inner.close_window(11);
            assert_eq!(inner.test_replay_cache_len(), 1);
            assert_eq!(inner.test_sink_generation(11), None);
            assert!(inner.drain_keyframe_requests().is_empty());

            // Rebind churn across many displays keeps the cache bounded.
            for offset in 0..10u32 {
                let display_id = 100 + offset;
                inner.test_insert_window(spec(display_id, 5), monitor, 1, 0);
                assert!(inner.test_push_frame(display_id, 1, 1, 100));
                inner
                    .open_or_update_window_on(spec(display_id, 3), monitor, false)
                    .expect("rebind caches frame before eviction");
            }
            assert_eq!(inner.test_replay_cache_len(), MAX_REPLAY_FRAMES);

            // Closing every window releases the replay cache, sink tokens and keyframe requests.
            inner.close_all();
            assert_eq!(inner.test_replay_cache_len(), 0);
            assert!(inner.sink_generations.is_empty());
            assert!(inner.keyframe_requests.is_empty());

            // A completed topology sync transaction also releases any replay frames left over.
            inner.replay_frames.insert(
                999,
                PendingFrame {
                    width: 1,
                    height: 1,
                    capture_pts_us: 1,
                    rgba: vec![0; 4],
                    generation: 1,
                    track_id: 7,
                    track_generation: 1,
                },
            );
            assert_eq!(inner.test_replay_cache_len(), 1);
            inner
                .sync_topology(&[], None, |_| (7, 1), false)
                .expect("sync with no windows releases retained replay frames");
            assert_eq!(inner.test_replay_cache_len(), 0);
        }
    }
}

/// Outcome of one create/update request inside a topology sync round.
///
/// Rollback uses this outcome instead of comparing window generations, so a reused window whose
/// track binding rotated is restored to its previous binding rather than closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowUpdate {
    /// The existing window was reused without changing its generation or track binding.
    Reused,
    /// The existing window was reused and rebound from `previous_binding`.
    Rebound { previous_binding: (u16, u64) },
    /// A new window replaced or created the display's worker.
    Created,
}

/// Returns whether an existing satellite window worker can be reused for a placement request.
///
/// A worker that is still alive on the same physical monitor identity and geometry only needs
/// its spec/title refreshed; a closed worker, a different monitor identity, or a moved or
/// resized monitor must be replaced so the window covers the current monitor.
fn should_reuse_window(
    existing_closed: bool,
    existing_monitor: MonitorPlacement,
    requested_monitor: MonitorPlacement,
) -> bool {
    !existing_closed && existing_monitor == requested_monitor
}

/// Window-set operations used by the topology sync loop with rollback.
trait TopologySyncBackend {
    /// Returns `(display_id, generation)` for every currently mapped window.
    fn window_snapshots(&self) -> Vec<(u32, u64)>;
    /// Closes the window for `display_id`, actively stopping its thread.
    fn close_window(&mut self, display_id: u32);
    /// Creates or updates the window for `display` on `monitor`.
    fn open_or_update_window(
        &mut self,
        display: &DisplayDescriptor,
        monitor: LocalMonitorRect,
    ) -> Result<WindowUpdate, String>;
    /// Restores a window rebound by this sync round back to its previous track binding.
    fn restore_rebound_window(&mut self, display_id: u32, previous_binding: (u16, u64));
    /// Returns whether `display_id` already has a live window on `monitor` whose worker can be
    /// reused (reused or rebound) instead of created or replaced.
    ///
    /// The conservative default treats every display as needing a create/replace operation; the
    /// real adapter overrides it with `should_reuse_window`, so only backends that can prove reuse
    /// defer the display to the second phase.
    fn can_reuse_window(&self, _display_id: u32, _monitor: LocalMonitorRect) -> bool {
        false
    }
}

/// Rolls back the windows created or rebound by a failed sync round.
fn rollback_topology_windows(
    backend: &mut impl TopologySyncBackend,
    created: &mut Vec<u32>,
    rebound: &mut Vec<(u32, (u16, u64))>,
) {
    for &(display_id, previous_binding) in rebound.iter().rev() {
        backend.restore_rebound_window(display_id, previous_binding);
    }
    created.sort_unstable();
    created.dedup();
    for display_id in created.drain(..) {
        backend.close_window(display_id);
    }
}

/// Reconciles satellite windows with a placement plan and rolls back this call's changes.
///
/// Windows absent from `displays` are closed first. The sync then creates or replaces every
/// display that cannot reuse an existing window before it rebinds any reusable window, so a
/// persistently failing new display cannot make an existing window rebind and roll back on every
/// retry (A -> B -> A storms). If any step fails, every window rebound by this call is restored to
/// its previous binding and every window created by this call is closed again, so a failed sync
/// never leaves partially created visible windows or mixed bindings behind.
fn sync_topology_windows(
    backend: &mut impl TopologySyncBackend,
    displays: &[DisplayDescriptor],
    requested_monitors: &[LocalMonitorRect],
) -> Result<(), String> {
    let before: HashMap<u32, u64> = backend.window_snapshots().into_iter().collect();
    let keep: std::collections::HashSet<u32> =
        displays.iter().map(|display| display.display_id).collect();
    let mut stale: Vec<u32> = before
        .keys()
        .copied()
        .filter(|display_id| !keep.contains(display_id))
        .collect();
    stale.sort_unstable();
    for display_id in stale {
        backend.close_window(display_id);
    }
    let requests: Vec<(&DisplayDescriptor, LocalMonitorRect)> = displays
        .iter()
        .zip(requested_monitors.iter().copied())
        .collect();
    let reusable: Vec<bool> = requests
        .iter()
        .map(|&(display, monitor)| backend.can_reuse_window(display.display_id, monitor))
        .collect();
    let mut created: Vec<u32> = Vec::new();
    let mut rebound: Vec<(u32, (u16, u64))> = Vec::new();
    for phase_requires_reuse in [false, true] {
        for (&(display, monitor), &can_reuse) in requests.iter().zip(reusable.iter()) {
            if can_reuse != phase_requires_reuse {
                continue;
            }
            match backend.open_or_update_window(display, monitor) {
                Ok(WindowUpdate::Reused) => {}
                Ok(WindowUpdate::Created) => created.push(display.display_id),
                Ok(WindowUpdate::Rebound { previous_binding }) => {
                    rebound.push((display.display_id, previous_binding));
                }
                Err(err) => {
                    rollback_topology_windows(backend, &mut created, &mut rebound);
                    return Err(err);
                }
            }
        }
    }
    Ok(())
}

/// Returns the synthetic 1920x1080 fallback monitor used when Win32 enumeration is empty.
pub fn synthetic_monitor() -> LocalMonitorRect {
    LocalMonitorRect {
        device_id: 0,
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
        work_left: 0,
        work_top: 0,
        work_right: 1920,
        work_bottom: 1040,
        is_primary: true,
        os_monitor_index: None,
    }
}

/// Enumerates local monitors with a synthetic 1920x1080 fallback when none are reported.
pub fn local_monitors() -> Vec<LocalMonitorRect> {
    let mut monitors = SatelliteWindowManager::enumerate_local_monitors();
    if monitors.is_empty() {
        monitors.push(synthetic_monitor());
    }
    monitors
}

/// Resolves a monitor slot against `monitors`, wrapping modulo the monitor count.
///
/// Falls back to [`synthetic_monitor`] when `monitors` is empty.
pub fn target_monitor_for_slot(monitors: &[LocalMonitorRect], slot: usize) -> LocalMonitorRect {
    if monitors.is_empty() {
        return synthetic_monitor();
    }
    monitors[slot % monitors.len()]
}

/// Maps each display to the concrete local monitor chosen by the slot planner.
///
/// Slots are resolved against `monitors` in `(left, top)` order: mapping-report geometry binds a
/// display to the matching physical monitor, unmapped displays take the next unused monitor and
/// wrap modulo the local monitor count, and an empty `monitors` list yields the synthetic
/// monitor for every display.
pub fn plan_satellite_monitors(
    displays: &[DisplayDescriptor],
    monitors: &[LocalMonitorRect],
    mapping_report: Option<&DisplayMappingReport>,
) -> Vec<LocalMonitorRect> {
    let monitors = if monitors.is_empty() {
        vec![synthetic_monitor()]
    } else {
        monitors.to_vec()
    };
    let geometry: Vec<(i32, i32, u32, u32)> = monitors
        .iter()
        .map(|monitor| (monitor.left, monitor.top, monitor.width(), monitor.height()))
        .collect();
    crate::ui::display_switch::satellite_monitor_slots(displays, &geometry, mapping_report)
        .into_iter()
        .map(|slot| target_monitor_for_slot(&monitors, slot))
        .collect()
}

/// Computes the concrete local monitors a satellite topology sync would assign to `displays`.
fn planned_satellite_monitors(
    displays: &[DisplayDescriptor],
    mapping_report: Option<&DisplayMappingReport>,
) -> Vec<LocalMonitorRect> {
    let monitors = local_monitors();
    plan_satellite_monitors(displays, &monitors, mapping_report)
}

/// Returns display IDs whose existing satellite windows a sync will remove, recreate or rebind
/// to a different track or decoder generation.
///
/// A window is invalidated when its display left the topology, its worker already closed, its
/// requested local monitor identity or geometry differs from the monitor it currently occupies,
/// or its requested `(track_id, track_generation)` binding differs from the existing window.
/// Displays with no existing window never appear here because they have no sink that needs
/// clearing.
fn windows_invalidated_by_sync(
    existing_windows: &[(u32, MonitorPlacement, bool, (u16, u64))],
    displays: &[DisplayDescriptor],
    requested_monitors: &[LocalMonitorRect],
    track_for_display: impl Fn(u32) -> (u16, u64),
) -> Vec<u32> {
    let keep: std::collections::HashSet<u32> =
        displays.iter().map(|display| display.display_id).collect();
    let mut invalidated: Vec<u32> = existing_windows
        .iter()
        .filter_map(|&(display_id, monitor, closed, bound_track)| {
            if !keep.contains(&display_id) {
                return Some(display_id);
            }
            let Some(display_index) = displays
                .iter()
                .position(|display| display.display_id == display_id)
            else {
                return Some(display_id);
            };
            let Some(requested) = requested_monitors
                .get(display_index)
                .map(LocalMonitorRect::placement)
            else {
                return Some(display_id);
            };
            if !should_reuse_window(closed, monitor, requested) {
                return Some(display_id);
            }
            (track_for_display(display_id) != bound_track).then_some(display_id)
        })
        .collect();
    invalidated.sort_unstable();
    invalidated
}

/// Builds a [`LocalMonitorRect`] from macOS CoreGraphics bounds (logical points) and explicit
/// non-overlapping desktop pixel origin `(pixel_left, pixel_top)` computed by
/// [`crate::local_displays::compute_pixel_desktop_positions`].
///
/// `left/top/right/bottom` carry `(pixel_left, pixel_top, pixel_left + pixel_width, pixel_top + pixel_height)`
/// so `display_switch::satellite_monitor_slots` matches `DisplayMappingReport::entries[].requested`
/// one-to-one, while `work_left/work_top/work_right/work_bottom` carry CoreGraphics logical
/// points (`CGDisplayBounds`) matching `winit`/`egui` `LogicalPosition` and `LogicalSize`.
pub fn build_macos_monitor_rect_with_pixel_origin(
    bounds: &crate::local_displays::LocalDisplayBounds,
    pixel_left: i32,
    pixel_top: i32,
) -> LocalMonitorRect {
    let inset_pt = if bounds.safe_top_inset_pt.is_finite() {
        bounds
            .safe_top_inset_pt
            .clamp(0.0, (bounds.logical_height - 1.0).max(0.0))
    } else {
        0.0
    };
    let work_left = bounds.origin_x.round() as i32;
    let work_top = (bounds.origin_y + inset_pt).round() as i32;
    let px_w = bounds.pixel_width.max(1) as i32;
    let px_h = bounds.pixel_height.max(1) as i32;
    let log_w = bounds.logical_width.round().max(1.0) as i32;
    let log_h = (bounds.logical_height - inset_pt).round().max(1.0) as i32;
    LocalMonitorRect {
        device_id: u64::from(bounds.display_id),
        left: pixel_left,
        top: pixel_top,
        right: pixel_left.saturating_add(px_w),
        bottom: pixel_top.saturating_add(px_h),
        work_left,
        work_top,
        work_right: work_left.saturating_add(log_w),
        work_bottom: work_top.saturating_add(log_h),
        is_primary: bounds.is_primary,
        os_monitor_index: Some(bounds.os_monitor_index),
    }
}

/// Convenience wrapper for single-display tests using logical origin as pixel origin.
#[cfg(test)]
pub fn build_macos_monitor_rect(
    bounds: &crate::local_displays::LocalDisplayBounds,
) -> LocalMonitorRect {
    build_macos_monitor_rect_with_pixel_origin(
        bounds,
        bounds.origin_x.round() as i32,
        bounds.origin_y.round() as i32,
    )
}

/// Cross-platform egui multi-viewport satellite window backend used on macOS and other
/// non-Windows platforms. All viewports share the main `egui_glow::Painter` texture table so
/// remote frames render with zero extra RGBA copies.
pub(crate) mod viewport_backend {
    use super::*;

    /// Queued fullscreen action sent to a viewport-backed satellite window.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ViewportFullscreenAction {
        /// Enter borderless/native fullscreen on the given `winit` monitor index (or current).
        EnterOnMonitor(Option<usize>),
        /// Exit fullscreen back to normal window geometry.
        Exit,
    }

    /// Immutable snapshot of one viewport-backed satellite window for one UI frame.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ViewportWindowSnapshot {
        /// Remote display identifier.
        pub display_id: u32,
        /// Media track carrying this display's video stream.
        pub track_id: u16,
        /// Decoder generation of the bound track.
        pub track_generation: u64,
        /// Rotating generation for binding/input gating.
        pub generation: u64,
        /// Immutable window lifecycle id (changes whenever the window is replaced/moved).
        pub lifecycle: u64,
        /// OS window title.
        pub title: String,
        /// Assigned local physical monitor rectangle (`work_*` holds logical points on macOS).
        pub monitor: LocalMonitorRect,
        /// Whether this viewport is currently fullscreen.
        pub fullscreen: bool,
        /// Whether this viewport should be visible.
        pub visible: bool,
        /// Pending fullscreen command queued by `toggle_fullscreen` or the staggered scheduler.
        pub pending_fullscreen_action: Option<ViewportFullscreenAction>,
    }

    struct ViewportWindowEntry {
        spec: SatelliteDisplaySpec,
        monitor: LocalMonitorRect,
        generation: u64,
        lifecycle: u64,
        fullscreen: bool,
        visible: bool,
        pending_fullscreen_action: Option<ViewportFullscreenAction>,
        pending_style_cmd: Option<(bool, bool, (f32, f32), (f32, f32))>,
        telemetry: SwapChainTelemetry,
        closed: bool,
    }

    /// Platform-neutral state manager backing egui multi-viewport satellite windows.
    pub struct ViewportInnerManager {
        input_tx: SatelliteEventSender,
        windows: HashMap<u32, ViewportWindowEntry>,
        show_windows: bool,
        excluded_monitor_device_id: Option<u64>,
        next_generation: u64,
        next_lifecycle: u64,
        keyframe_requests: Vec<(u16, u32, u64)>,
        #[cfg(test)]
        monitors_override: Option<Vec<LocalMonitorRect>>,
    }

    struct ViewportSyncAdapter<'a, F> {
        inner: &'a mut ViewportInnerManager,
        track_for_display: F,
        borderless_fullscreen: bool,
    }

    impl<F: Fn(u32) -> (u16, u64)> TopologySyncBackend for ViewportSyncAdapter<'_, F> {
        fn window_snapshots(&self) -> Vec<(u32, u64)> {
            self.inner
                .windows
                .iter()
                .map(|(&display_id, entry)| (display_id, entry.generation))
                .collect()
        }

        fn close_window(&mut self, display_id: u32) {
            self.inner.close_window(display_id);
        }

        fn open_or_update_window(
            &mut self,
            display: &DisplayDescriptor,
            monitor: LocalMonitorRect,
        ) -> Result<WindowUpdate, String> {
            let (track_id, track_generation) = (self.track_for_display)(display.display_id);
            let spec = SatelliteDisplaySpec::from_descriptor(display, track_id, track_generation);
            self.inner
                .open_or_update_window_on(spec, monitor, self.borderless_fullscreen)
        }

        fn restore_rebound_window(&mut self, display_id: u32, previous_binding: (u16, u64)) {
            self.inner
                .restore_rebound_window(display_id, previous_binding);
        }

        fn can_reuse_window(&self, display_id: u32, monitor: LocalMonitorRect) -> bool {
            self.inner.windows.get(&display_id).is_some_and(|entry| {
                should_reuse_window(entry.closed, entry.monitor.placement(), monitor.placement())
            })
        }
    }

    impl ViewportInnerManager {
        pub fn new(input_tx: Sender<SequencedSatelliteEvent>) -> Self {
            Self {
                input_tx: SatelliteEventSender::new(input_tx),
                windows: HashMap::new(),
                show_windows: true,
                excluded_monitor_device_id: None,
                next_generation: 1,
                next_lifecycle: 1,
                keyframe_requests: Vec::new(),
                #[cfg(test)]
                monitors_override: None,
            }
        }

        pub fn set_event_waker(&mut self, waker: Arc<dyn Fn() + Send + Sync>) {
            self.input_tx.set_waker(waker);
        }

        #[cfg(test)]
        pub(crate) fn set_monitors_override(&mut self, monitors: Vec<LocalMonitorRect>) {
            self.monitors_override = Some(monitors);
        }

        fn allocate_generation(&mut self) -> u64 {
            let generation = self.next_generation.max(1);
            self.next_generation = generation.wrapping_add(1).max(1);
            generation
        }

        fn allocate_lifecycle(&mut self) -> u64 {
            let lc = self.next_lifecycle.max(1);
            self.next_lifecycle = lc.wrapping_add(1).max(1);
            lc
        }

        pub fn set_excluded_monitor_device_id(&mut self, device_id: Option<u64>) {
            self.excluded_monitor_device_id = device_id;
        }

        fn current_monitors(&self) -> Vec<LocalMonitorRect> {
            let base = {
                #[cfg(test)]
                if let Some(monitors) = &self.monitors_override {
                    monitors.clone()
                } else {
                    local_monitors()
                }
                #[cfg(not(test))]
                {
                    local_monitors()
                }
            };
            if let Some(excluded_id) = self.excluded_monitor_device_id {
                let filtered: Vec<LocalMonitorRect> = base
                    .iter()
                    .copied()
                    .filter(|monitor| monitor.device_id != excluded_id)
                    .collect();
                if !filtered.is_empty() {
                    return filtered;
                }
            }
            base
        }

        pub fn set_show_windows(&mut self, show: bool) {
            self.show_windows = show;
        }

        pub fn open_or_update_window(
            &mut self,
            spec: SatelliteDisplaySpec,
            monitor_slot: usize,
            borderless_fullscreen: bool,
        ) -> Result<(), String> {
            let monitors = self.current_monitors();
            let monitor = target_monitor_for_slot(&monitors, monitor_slot);
            self.open_or_update_window_on(spec, monitor, borderless_fullscreen)
                .map(|_| ())
        }

        fn open_or_update_window_on(
            &mut self,
            spec: SatelliteDisplaySpec,
            monitor: LocalMonitorRect,
            borderless_fullscreen: bool,
        ) -> Result<WindowUpdate, String> {
            let display_id = spec.display_id;
            let can_reuse = self.windows.get(&display_id).is_some_and(|entry| {
                should_reuse_window(entry.closed, entry.monitor.placement(), monitor.placement())
            });
            if can_reuse {
                let same_binding = self.windows.get(&display_id).is_some_and(|entry| {
                    entry.spec.track_id == spec.track_id
                        && entry.spec.track_generation == spec.track_generation
                });
                if same_binding {
                    if let Some(entry) = self.windows.get_mut(&display_id) {
                        entry.spec = spec;
                    }
                    return Ok(WindowUpdate::Reused);
                }
                let next_gen = self.allocate_generation();
                let (previous_binding, new_binding) = {
                    let entry = self
                        .windows
                        .get_mut(&display_id)
                        .expect("reusable window checked above");
                    let prev = (entry.spec.track_id, entry.spec.track_generation);
                    entry.spec = spec;
                    entry.generation = next_gen;
                    entry.telemetry = SwapChainTelemetry {
                        display_id,
                        generation: next_gen,
                        fullscreen: entry.fullscreen,
                        ..Default::default()
                    };
                    (prev, (entry.spec.track_id, entry.spec.track_generation))
                };
                self.keyframe_requests
                    .push((new_binding.0, display_id, new_binding.1));
                return Ok(WindowUpdate::Rebound { previous_binding });
            }

            let generation = self.allocate_generation();
            let lifecycle = self.allocate_lifecycle();
            let binding = (spec.track_id, spec.track_generation);
            let _ = borderless_fullscreen;
            self.windows.insert(
                display_id,
                ViewportWindowEntry {
                    spec,
                    monitor,
                    generation,
                    lifecycle,
                    // Start un-fullscreened so the staggered fullscreen sequencer can promote each
                    // monitor cleanly via `SetMonitor` without concurrent Cocoa transitions.
                    fullscreen: false,
                    visible: self.show_windows,
                    pending_fullscreen_action: None,
                    pending_style_cmd: None,
                    telemetry: SwapChainTelemetry {
                        display_id,
                        generation,
                        fullscreen: false,
                        ..Default::default()
                    },
                    closed: false,
                },
            );
            self.keyframe_requests
                .push((binding.0, display_id, binding.1));
            Ok(WindowUpdate::Created)
        }

        pub(crate) fn restore_rebound_window(
            &mut self,
            display_id: u32,
            previous_binding: (u16, u64),
        ) {
            let next_gen = self.allocate_generation();
            if let Some(entry) = self.windows.get_mut(&display_id) {
                entry.spec.track_id = previous_binding.0;
                entry.spec.track_generation = previous_binding.1;
                entry.generation = next_gen;
                entry.telemetry = SwapChainTelemetry {
                    display_id,
                    generation: next_gen,
                    fullscreen: entry.fullscreen,
                    ..Default::default()
                };
                self.keyframe_requests
                    .retain(|&(_, did, _)| did != display_id);
            }
        }

        pub fn sync_topology(
            &mut self,
            displays: &[DisplayDescriptor],
            mapping_report: Option<&DisplayMappingReport>,
            track_for_display: impl Fn(u32) -> (u16, u64),
            borderless_fullscreen: bool,
        ) -> Result<(), String> {
            let local = self.current_monitors();
            let monitors = plan_satellite_monitors(displays, &local, mapping_report);
            let mut adapter = ViewportSyncAdapter {
                inner: self,
                track_for_display,
                borderless_fullscreen,
            };
            sync_topology_windows(&mut adapter, displays, &monitors)
        }

        pub fn displays_to_replace_or_remove(
            &self,
            displays: &[DisplayDescriptor],
            mapping_report: Option<&DisplayMappingReport>,
            track_for_display: impl Fn(u32) -> (u16, u64),
        ) -> Vec<u32> {
            let existing: Vec<(u32, MonitorPlacement, bool, (u16, u64))> = self
                .windows
                .iter()
                .map(|(&display_id, entry)| {
                    (
                        display_id,
                        entry.monitor.placement(),
                        entry.closed,
                        (entry.spec.track_id, entry.spec.track_generation),
                    )
                })
                .collect();
            let local = self.current_monitors();
            let requested = plan_satellite_monitors(displays, &local, mapping_report);
            windows_invalidated_by_sync(&existing, displays, &requested, track_for_display)
        }

        pub fn toggle_fullscreen(&mut self, display_id: u32) {
            if let Some(entry) = self.windows.get_mut(&display_id) {
                let next_fs = !entry.fullscreen;
                entry.fullscreen = next_fs;
                entry.telemetry.fullscreen = next_fs;
                entry.pending_fullscreen_action = Some(if next_fs {
                    ViewportFullscreenAction::EnterOnMonitor(entry.monitor.os_monitor_index)
                } else {
                    ViewportFullscreenAction::Exit
                });
            }
        }

        pub fn request_fullscreen_action(
            &mut self,
            display_id: u32,
            action: ViewportFullscreenAction,
        ) {
            if let Some(entry) = self.windows.get_mut(&display_id) {
                entry.pending_fullscreen_action = Some(action);
            }
        }

        pub fn set_window_fullscreen_state(&mut self, display_id: u32, fullscreen: bool) {
            if let Some(entry) = self.windows.get_mut(&display_id) {
                entry.fullscreen = fullscreen;
                entry.telemetry.fullscreen = fullscreen;
            }
        }

        pub fn take_pending_fullscreen_action(
            &mut self,
            display_id: u32,
        ) -> Option<ViewportFullscreenAction> {
            self.windows
                .get_mut(&display_id)
                .and_then(|entry| entry.pending_fullscreen_action.take())
        }

        pub fn request_window_style(
            &mut self,
            display_id: u32,
            decorations: bool,
            resizable: bool,
            pos: (f32, f32),
            size: (f32, f32),
        ) {
            if let Some(entry) = self.windows.get_mut(&display_id) {
                entry.pending_style_cmd = Some((decorations, resizable, pos, size));
            }
        }

        pub fn take_pending_window_style(
            &mut self,
            display_id: u32,
        ) -> Option<(bool, bool, (f32, f32), (f32, f32))> {
            self.windows
                .get_mut(&display_id)
                .and_then(|entry| entry.pending_style_cmd.take())
        }

        pub fn set_visible(&mut self, display_id: u32, visible: bool) {
            if let Some(entry) = self.windows.get_mut(&display_id) {
                entry.visible = visible;
            }
        }

        pub fn close_window(&mut self, display_id: u32) {
            if let Some(mut entry) = self.windows.remove(&display_id) {
                entry.closed = true;
            }
            self.keyframe_requests
                .retain(|&(_, did, _)| did != display_id);
        }

        pub fn close_all(&mut self) {
            self.windows.clear();
            self.keyframe_requests.clear();
        }

        pub fn telemetry(&self, display_id: u32) -> Option<SwapChainTelemetry> {
            self.windows.get(&display_id).map(|entry| entry.telemetry)
        }

        pub fn window_track_binding(&self, display_id: u32) -> Option<(u16, u64)> {
            self.windows
                .get(&display_id)
                .map(|entry| (entry.spec.track_id, entry.spec.track_generation))
        }

        pub fn window_track_bindings(&self) -> Vec<(u16, u32, u64)> {
            let mut bindings: Vec<(u16, u32, u64)> = self
                .windows
                .iter()
                .filter(|(_, entry)| !entry.closed)
                .map(|(&display_id, entry)| {
                    (entry.spec.track_id, display_id, entry.spec.track_generation)
                })
                .collect();
            bindings.sort_unstable();
            bindings
        }

        pub fn window_generation(&self, display_id: u32) -> Option<u64> {
            self.windows.get(&display_id).map(|entry| entry.generation)
        }

        pub fn window_lifecycle(&self, display_id: u32) -> Option<u64> {
            self.windows.get(&display_id).map(|entry| entry.lifecycle)
        }

        pub fn drain_keyframe_displays(&mut self) -> Vec<u32> {
            let mut ids: Vec<u32> = self
                .keyframe_requests
                .drain(..)
                .map(|(_, did, _)| did)
                .collect();
            ids.sort_unstable();
            ids.dedup();
            ids
        }

        pub fn drain_keyframe_requests(&mut self) -> Vec<(u16, u32, u64)> {
            std::mem::take(&mut self.keyframe_requests)
        }

        pub fn active_display_ids(&self) -> Vec<u32> {
            let mut ids: Vec<u32> = self
                .windows
                .iter()
                .filter(|(_, entry)| !entry.closed)
                .map(|(&display_id, _)| display_id)
                .collect();
            ids.sort_unstable();
            ids
        }

        pub fn viewport_windows(&self) -> Vec<ViewportWindowSnapshot> {
            let mut list: Vec<ViewportWindowSnapshot> = self
                .windows
                .iter()
                .filter(|(_, entry)| !entry.closed && entry.visible)
                .map(|(&display_id, entry)| ViewportWindowSnapshot {
                    display_id,
                    track_id: entry.spec.track_id,
                    track_generation: entry.spec.track_generation,
                    generation: entry.generation,
                    lifecycle: entry.lifecycle,
                    title: entry.spec.window_title(),
                    monitor: entry.monitor,
                    fullscreen: entry.fullscreen,
                    visible: entry.visible,
                    pending_fullscreen_action: entry.pending_fullscreen_action,
                })
                .collect();
            list.sort_by_key(|snap| snap.display_id);
            list
        }

        #[allow(clippy::too_many_arguments)]
        pub fn record_viewport_present(
            &mut self,
            display_id: u32,
            generation: u64,
            window_w: u32,
            window_h: u32,
            frame_w: u32,
            frame_h: u32,
            capture_pts_us: u64,
        ) {
            let Some(entry) = self.windows.get_mut(&display_id) else {
                return;
            };
            if entry.closed || entry.generation != generation {
                return;
            }
            entry.telemetry.display_id = display_id;
            entry.telemetry.generation = generation;
            entry.telemetry.window_width = window_w;
            entry.telemetry.window_height = window_h;
            entry.telemetry.frame_width = frame_w;
            entry.telemetry.frame_height = frame_h;
            entry.telemetry.direct_copy_1to1 = window_w == frame_w && window_h == frame_h;
            entry.telemetry.fullscreen = entry.fullscreen;
            entry.telemetry.frames_presented = entry.telemetry.frames_presented.saturating_add(1);
            if capture_pts_us > 0 {
                entry.telemetry.last_capture_pts_us = capture_pts_us;
            }
        }

        pub fn emit_viewport_input(
            &self,
            surface_id: u64,
            generation: u64,
            lifecycle: u64,
            event: InputEvent,
        ) {
            self.input_tx.emit(SatelliteInputEvent::Input {
                surface_id,
                generation,
                lifecycle,
                event,
            });
        }

        pub fn emit_viewport_focus(
            &self,
            display_id: u32,
            generation: u64,
            lifecycle: u64,
            focused: bool,
        ) {
            self.input_tx.emit(SatelliteInputEvent::FocusChanged {
                display_id,
                generation,
                lifecycle,
                focused,
            });
        }

        pub fn emit_viewport_closed(&self, display_id: u32, generation: u64, lifecycle: u64) {
            self.input_tx.emit(SatelliteInputEvent::WindowClosed {
                display_id,
                generation,
                lifecycle,
            });
        }

        pub fn emit_viewport_fullscreen_toggled(
            &mut self,
            display_id: u32,
            generation: u64,
            lifecycle: u64,
            fullscreen: bool,
        ) {
            if let Some(entry) = self.windows.get_mut(&display_id)
                && entry.generation == generation
            {
                entry.fullscreen = fullscreen;
                entry.telemetry.fullscreen = fullscreen;
            }
            self.input_tx.emit(SatelliteInputEvent::FullscreenToggled {
                display_id,
                generation,
                lifecycle,
                fullscreen,
            });
        }
    }
}

/// Manages one native Win32 D3D11 Flip-Model SwapChain satellite window per remote display.
///
/// On Windows this delegates to the native Win32 + D3D11 implementation. On macOS and other
/// non-Windows platforms it delegates to [`viewport_backend::ViewportInnerManager`], rendered by
/// `ui.rs` via shared-texture `egui` viewports. Dropping the manager closes every open satellite
/// window.
pub struct SatelliteWindowManager {
    /// Windows-only implementation state.
    #[cfg(windows)]
    inner: imp::InnerManager,
    /// Cross-platform egui multi-viewport satellite backend (used on macOS / non-Windows).
    #[cfg(not(windows))]
    inner: viewport_backend::ViewportInnerManager,
    /// 创建或同步新卫星窗口时是否默认进入无边框全屏。
    borderless_fullscreen: bool,
}

impl SatelliteWindowManager {
    /// Creates a manager that emits window events on `input_tx`.
    ///
    /// No windows are created until [`SatelliteWindowManager::open_or_update_window`] or
    /// [`SatelliteWindowManager::sync_topology`] is called.
    pub fn new(input_tx: Sender<SequencedSatelliteEvent>) -> Self {
        Self {
            #[cfg(windows)]
            inner: imp::InnerManager::new(input_tx),
            #[cfg(not(windows))]
            inner: viewport_backend::ViewportInnerManager::new(input_tx),
            borderless_fullscreen: true,
        }
    }

    pub fn set_event_waker(&mut self, waker: Arc<dyn Fn() + Send + Sync>) {
        self.inner.set_event_waker(waker);
    }

    /// 返回新创建/同步卫星窗口时使用的无边框全屏默认值。
    pub fn borderless_fullscreen(&self) -> bool {
        self.borderless_fullscreen
    }

    /// 设置新创建/同步卫星窗口时是否默认进入无边框全屏。
    pub fn set_borderless_fullscreen(&mut self, borderless: bool) {
        self.borderless_fullscreen = borderless;
    }

    /// 批量将全部活动卫星窗口切换为指定全屏或窗口化状态。
    pub fn apply_fullscreen_to_all(&mut self, fullscreen: bool) {
        let ids = self.active_display_ids();
        for display_id in ids {
            let current = self.telemetry(display_id).is_some_and(|t| t.fullscreen);
            if current != fullscreen {
                self.toggle_fullscreen_mut(display_id);
            }
        }
    }

    /// Inserts a headless worker for tests so reuse behavior can be exercised without a window.
    #[cfg(all(test, windows))]
    pub(crate) fn test_insert_window(
        &mut self,
        spec: SatelliteDisplaySpec,
        monitor: LocalMonitorRect,
        generation: u64,
        frames_presented: u64,
    ) {
        self.inner
            .test_insert_window(spec, monitor, generation, frames_presented);
    }

    /// Reuses or updates a test window on an explicit monitor without creating an HWND.
    #[cfg(all(test, windows))]
    pub(crate) fn test_open_or_update_window_on(
        &mut self,
        spec: SatelliteDisplaySpec,
        monitor: LocalMonitorRect,
        borderless_fullscreen: bool,
    ) -> Result<(), String> {
        self.inner
            .open_or_update_window_on(spec, monitor, borderless_fullscreen)
            .map(|_| ())
    }

    /// Returns the current sink generation stored for `display_id`, if any.
    #[cfg(all(test, windows))]
    pub(crate) fn test_sink_generation(&self, display_id: u32) -> Option<u64> {
        self.inner.test_sink_generation(display_id)
    }

    /// Records a presentation for `display_id` from `frame_generation` without a window thread.
    #[cfg(all(test, windows))]
    pub(crate) fn test_record_present(
        &self,
        display_id: u32,
        frame_generation: u64,
        capture_pts_us: u64,
    ) {
        self.inner
            .test_record_present(display_id, frame_generation, capture_pts_us);
    }

    /// Queues a synthetic presented frame for `display_id` in tests.
    #[cfg(all(test, windows))]
    pub(crate) fn test_push_frame(
        &self,
        display_id: u32,
        width: u32,
        height: u32,
        capture_pts_us: u64,
    ) -> bool {
        self.inner
            .test_push_frame(display_id, width, height, capture_pts_us)
    }

    /// Returns the queued frame metadata for `display_id` in tests.
    #[cfg(all(test, windows))]
    pub(crate) fn test_latest_frame(&self, display_id: u32) -> Option<(u64, u16, u64)> {
        self.inner.test_latest_frame(display_id)
    }

    /// Takes the newest retained frame metadata for `display_id` in tests.
    #[cfg(all(test, windows))]
    pub(crate) fn test_take_recent_frame(&self, display_id: u32) -> Option<(u64, u16, u64)> {
        self.inner.test_take_recent_frame(display_id)
    }

    /// Returns whether `display_id`'s mailbox can present `frame_generation` in tests.
    #[cfg(all(test, windows))]
    pub(crate) fn test_frame_can_present(&self, display_id: u32, frame_generation: u64) -> bool {
        self.inner
            .test_frame_can_present(display_id, frame_generation)
    }

    /// Applies queued rebinds and returns whether `frame_generation` may present in tests.
    #[cfg(all(test, windows))]
    pub(crate) fn test_frame_may_present(&self, display_id: u32, frame_generation: u64) -> bool {
        self.inner
            .test_frame_may_present(display_id, frame_generation)
    }

    /// Applies queued generation commands for a headless test window.
    #[cfg(all(test, windows))]
    pub(crate) fn test_drain_window_commands(&self, display_id: u32) {
        self.inner.test_drain_window_commands(display_id);
    }

    /// Applies a rebind command as an already-drained window thread would.
    #[cfg(all(test, windows))]
    pub(crate) fn test_apply_rebind_command(&self, display_id: u32, generation: u64) -> bool {
        self.inner.test_apply_rebind_command(display_id, generation)
    }

    /// Takes the pending rebind generation without applying it.
    #[cfg(all(test, windows))]
    pub(crate) fn test_take_rebind_command(&self, display_id: u32) -> Option<u64> {
        self.inner.test_take_rebind_command(display_id)
    }

    /// Returns the number of replay frames currently retained.
    #[cfg(all(test, windows))]
    pub(crate) fn test_replay_cache_len(&self) -> usize {
        self.inner.test_replay_cache_len()
    }

    /// Restores a rebound window's previous binding in tests.
    #[cfg(all(test, windows))]
    pub(crate) fn test_restore_rebound_window(
        &mut self,
        display_id: u32,
        previous_binding: (u16, u64),
    ) {
        self.inner
            .restore_rebound_window(display_id, previous_binding);
    }

    /// Controls whether newly created satellite windows immediately show (defaults to `true`).
    pub fn set_show_windows(&mut self, show: bool) {
        self.inner.set_show_windows(show);
    }

    /// Enumerates all active local physical monitors sorted by `(left, top)` position.
    ///
    /// On Windows this returns Win32 `EnumDisplayMonitors` coordinates; on macOS it returns
    /// CoreGraphics monitors with physical pixels in `left/top/right/bottom` and logical points
    /// in `work_left/work_top/work_right/work_bottom`.
    pub fn enumerate_local_monitors() -> Vec<LocalMonitorRect> {
        #[cfg(windows)]
        {
            imp::enumerate_local_monitors_win32()
        }
        #[cfg(target_os = "macos")]
        {
            let bounds = crate::local_displays::enumerate_macos_display_bounds();
            let pixel_positions = crate::local_displays::compute_pixel_desktop_positions(&bounds);
            bounds
                .iter()
                .zip(pixel_positions)
                .map(|(b, (px_left, px_top))| {
                    build_macos_monitor_rect_with_pixel_origin(b, px_left, px_top)
                })
                .collect()
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            Vec::new()
        }
    }

    /// Spawns or updates a satellite window for `spec`, placing it on `monitor_slot`.
    pub fn open_or_update_window(
        &mut self,
        spec: SatelliteDisplaySpec,
        monitor_slot: usize,
        borderless_fullscreen: bool,
    ) -> Result<(), String> {
        self.inner
            .open_or_update_window(spec, monitor_slot, borderless_fullscreen)
    }

    /// Synchronizes open satellite windows against a multi-monitor `DisplayDescriptor` list,
    /// spreading windows across all available local physical monitors.
    pub fn sync_topology(
        &mut self,
        displays: &[DisplayDescriptor],
        mapping_report: Option<&DisplayMappingReport>,
        track_for_display: impl Fn(u32) -> (u16, u64),
        borderless_fullscreen: bool,
    ) -> Result<(), String> {
        self.inner.sync_topology(
            displays,
            mapping_report,
            track_for_display,
            borderless_fullscreen,
        )
    }

    /// Returns the display IDs whose existing satellite windows will be closed, recreated or
    /// rebound to another track or decoder generation by the next
    /// [`SatelliteWindowManager::sync_topology`] call with the same displays, report and track
    /// bindings.
    pub fn displays_to_replace_or_remove(
        &self,
        displays: &[DisplayDescriptor],
        mapping_report: Option<&DisplayMappingReport>,
        track_for_display: impl Fn(u32) -> (u16, u64),
    ) -> Vec<u32> {
        self.inner
            .displays_to_replace_or_remove(displays, mapping_report, track_for_display)
    }

    /// Asynchronously queues a decoded `RGBA8` frame for unlocked Flip-Model SwapChain presentation.
    ///
    /// The frame is copied into the window's mailbox, replacing any not-yet-presented frame.
    /// Returns an error if no window is open for `display_id` or the buffer is invalid; on
    /// non-Windows platforms this is a no-op returning `Ok(())`.
    pub fn present_rgba(
        &self,
        display_id: u32,
        width: u32,
        height: u32,
        rgba: &[u8],
        capture_pts_us: u64,
    ) -> Result<(), String> {
        #[cfg(windows)]
        {
            self.inner
                .present_rgba(display_id, width, height, rgba, capture_pts_us, false)
        }
        #[cfg(not(windows))]
        {
            let _ = (display_id, width, height, rgba, capture_pts_us);
            Ok(())
        }
    }

    /// Presents a decoded `RGBA8` frame and waits for `IDXGISwapChain1::Present(0)` completion.
    ///
    /// Blocks up to 2 seconds for the window thread to present this frame, returning early if the
    /// window closes; a wait timeout still returns `Ok(())`. See
    /// [`SatelliteWindowManager::present_rgba`] for error conditions and non-Windows behavior.
    pub fn present_rgba_blocking(
        &self,
        display_id: u32,
        width: u32,
        height: u32,
        rgba: &[u8],
        capture_pts_us: u64,
    ) -> Result<(), String> {
        #[cfg(windows)]
        {
            self.inner
                .present_rgba(display_id, width, height, rgba, capture_pts_us, true)
        }
        #[cfg(not(windows))]
        {
            let _ = (display_id, width, height, rgba, capture_pts_us);
            Ok(())
        }
    }

    /// Returns an [`RgbaFrameSink`] that forwards frames asynchronously to `display_id`'s
    /// Flip-Model SwapChain.
    ///
    /// Each call copies the frame bytes into the window's mailbox and never blocks on present.
    /// Returns `None` if no window is open for `display_id` or on non-Windows platforms.
    pub fn make_frame_sink(&self, display_id: u32) -> Option<RgbaFrameSink> {
        #[cfg(windows)]
        {
            self.inner.make_frame_sink(display_id)
        }
        #[cfg(not(windows))]
        {
            let _ = display_id;
            None
        }
    }

    /// Returns a frame sink for `display_id`'s window only when its actual track binding still
    /// serves the complete `(track_id, track_generation)` pair, so a track slot whose window was
    /// rebound or rolled back to another track or another decoder generation is explicitly
    /// unwired instead of holding a sink for a mismatched binding.
    ///
    /// Always returns `None` on non-Windows platforms.
    pub fn make_frame_sink_for(
        &self,
        display_id: u32,
        track_id: u16,
        track_generation: u64,
    ) -> Option<RgbaFrameSink> {
        #[cfg(windows)]
        {
            self.inner
                .make_frame_sink_for(display_id, track_id, track_generation)
        }
        #[cfg(not(windows))]
        {
            let _ = (display_id, track_id, track_generation);
            None
        }
    }

    /// Updates hardware `HCURSOR` shape/visibility on the matching satellite window at 0ms lag.
    ///
    /// The window is selected by `cursor.surface_id as u32`; unknown surfaces are ignored, as is
    /// this call on non-Windows platforms.
    pub fn update_cursor(&self, cursor: SatelliteCursorUpdate) {
        #[cfg(windows)]
        self.inner.update_cursor(cursor);
        #[cfg(not(windows))]
        let _ = cursor;
    }

    /// Toggles fullscreen (`Ctrl+Alt+Shift+F`) on `display_id`.
    pub fn toggle_fullscreen(&self, display_id: u32) {
        #[cfg(windows)]
        self.inner.toggle_fullscreen(display_id);
        #[cfg(not(windows))]
        {
            let _ = display_id;
        }
    }

    /// Toggles fullscreen (`Ctrl+Alt+Shift+F`) on `display_id` via mutable access (supports both
    /// native Win32 windows and cross-platform egui viewports).
    pub fn toggle_fullscreen_mut(&mut self, display_id: u32) {
        self.inner.toggle_fullscreen(display_id);
    }

    /// Asks the window for `display_id` to show or hide itself.
    pub fn set_visible(&mut self, display_id: u32, visible: bool) {
        self.inner.set_visible(display_id, visible);
    }

    /// Removes `display_id`'s window from the manager and cleans up its resources.
    pub fn close_window(&mut self, display_id: u32) {
        self.inner.close_window(display_id);
    }

    /// Closes every satellite window managed by this instance.
    pub fn close_all(&mut self) {
        self.inner.close_all();
    }

    /// Returns a presentation telemetry snapshot for `display_id`.
    pub fn telemetry(&self, display_id: u32) -> Option<SwapChainTelemetry> {
        self.inner.telemetry(display_id)
    }

    /// Returns the actual `(track_id, track_generation)` binding of `display_id`'s live window.
    pub fn window_track_binding(&self, display_id: u32) -> Option<(u16, u64)> {
        self.inner.window_track_binding(display_id)
    }

    /// Returns final `(track_id, display_id, track_generation)` bindings for live windows.
    pub fn window_track_bindings(&self) -> Vec<(u16, u32, u64)> {
        self.inner.window_track_bindings()
    }

    /// Returns the generation currently requested for the window mapped to `display_id`.
    pub fn window_generation(&self, display_id: u32) -> Option<u64> {
        self.inner.window_generation(display_id)
    }

    /// Returns the immutable lifecycle number of the window currently mapped to `display_id`.
    pub fn window_lifecycle(&self, display_id: u32) -> Option<u64> {
        self.inner.window_lifecycle(display_id)
    }

    /// Returns and clears display IDs whose new or rebound windows requested a fresh keyframe.
    pub fn drain_keyframe_displays(&mut self) -> Vec<u32> {
        self.inner.drain_keyframe_displays()
    }

    /// Returns and clears the `(track_id, display_id, track_generation)` bindings whose new
    /// or rebound windows requested a fresh keyframe.
    pub fn drain_keyframe_requests(&mut self) -> Vec<(u16, u32, u64)> {
        self.inner.drain_keyframe_requests()
    }

    /// Returns the display IDs of open satellite windows that have not started closing, sorted
    /// ascending.
    pub fn active_display_ids(&self) -> Vec<u32> {
        self.inner.active_display_ids()
    }

    /// Excludes the local monitor currently hosting the ROOT projection window so secondary
    /// egui viewport windows never stack onto the primary screen when no `DisplayMappingReport`
    /// is available (falls back to all monitors on single-display setups).
    #[cfg(not(windows))]
    pub fn set_excluded_monitor_device_id(&mut self, device_id: Option<u64>) {
        self.inner.set_excluded_monitor_device_id(device_id);
    }

    /// Returns active viewport-backed satellite window snapshots (always empty on Windows, which
    /// uses native Win32 D3D11 windows instead).
    pub fn viewport_windows(&self) -> Vec<viewport_backend::ViewportWindowSnapshot> {
        #[cfg(windows)]
        {
            Vec::new()
        }
        #[cfg(not(windows))]
        {
            self.inner.viewport_windows()
        }
    }

    /// Consumes a queued fullscreen action for a viewport-backed satellite window.
    pub fn take_pending_fullscreen_action(
        &mut self,
        display_id: u32,
    ) -> Option<viewport_backend::ViewportFullscreenAction> {
        #[cfg(windows)]
        {
            let _ = display_id;
            None
        }
        #[cfg(not(windows))]
        {
            self.inner.take_pending_fullscreen_action(display_id)
        }
    }

    /// Queues an explicit fullscreen transition action for a viewport-backed satellite window.
    pub fn request_fullscreen_action(
        &mut self,
        display_id: u32,
        action: viewport_backend::ViewportFullscreenAction,
    ) {
        #[cfg(windows)]
        {
            let _ = (display_id, action);
        }
        #[cfg(not(windows))]
        {
            self.inner.request_fullscreen_action(display_id, action);
        }
    }

    /// Queues a window chrome/geometry update for a viewport-backed satellite window.
    pub fn request_window_style(
        &mut self,
        display_id: u32,
        decorations: bool,
        resizable: bool,
        pos: (f32, f32),
        size: (f32, f32),
    ) {
        #[cfg(windows)]
        {
            let _ = (display_id, decorations, resizable, pos, size);
        }
        #[cfg(not(windows))]
        {
            self.inner
                .request_window_style(display_id, decorations, resizable, pos, size);
        }
    }

    /// Consumes a queued window chrome/geometry update for a viewport-backed satellite window.
    pub fn take_pending_window_style(
        &mut self,
        display_id: u32,
    ) -> Option<(bool, bool, (f32, f32), (f32, f32))> {
        #[cfg(windows)]
        {
            let _ = display_id;
            None
        }
        #[cfg(not(windows))]
        {
            self.inner.take_pending_window_style(display_id)
        }
    }

    /// Mirrors the OS-reported fullscreen flag back into a viewport-backed satellite window.
    pub fn set_window_fullscreen_state(&mut self, display_id: u32, fullscreen: bool) {
        #[cfg(windows)]
        {
            let _ = (display_id, fullscreen);
        }
        #[cfg(not(windows))]
        {
            self.inner
                .set_window_fullscreen_state(display_id, fullscreen);
        }
    }

    /// Records a frame presentation on a viewport-backed satellite window.
    #[allow(clippy::too_many_arguments)]
    pub fn record_viewport_present(
        &mut self,
        display_id: u32,
        generation: u64,
        window_w: u32,
        window_h: u32,
        frame_w: u32,
        frame_h: u32,
        capture_pts_us: u64,
    ) {
        #[cfg(windows)]
        {
            let _ = (
                display_id,
                generation,
                window_w,
                window_h,
                frame_w,
                frame_h,
                capture_pts_us,
            );
        }
        #[cfg(not(windows))]
        {
            self.inner.record_viewport_present(
                display_id,
                generation,
                window_w,
                window_h,
                frame_w,
                frame_h,
                capture_pts_us,
            );
        }
    }

    /// Emits an input event from a viewport-backed satellite window.
    pub fn emit_viewport_input(
        &self,
        surface_id: u64,
        generation: u64,
        lifecycle: u64,
        event: InputEvent,
    ) {
        #[cfg(windows)]
        {
            let _ = (surface_id, generation, lifecycle, event);
        }
        #[cfg(not(windows))]
        {
            self.inner
                .emit_viewport_input(surface_id, generation, lifecycle, event);
        }
    }

    /// Emits a focus transition from a viewport-backed satellite window.
    pub fn emit_viewport_focus(
        &self,
        display_id: u32,
        generation: u64,
        lifecycle: u64,
        focused: bool,
    ) {
        #[cfg(windows)]
        {
            let _ = (display_id, generation, lifecycle, focused);
        }
        #[cfg(not(windows))]
        {
            self.inner
                .emit_viewport_focus(display_id, generation, lifecycle, focused);
        }
    }

    /// Emits a window-closed notification from a viewport-backed satellite window.
    pub fn emit_viewport_closed(&self, display_id: u32, generation: u64, lifecycle: u64) {
        #[cfg(windows)]
        {
            let _ = (display_id, generation, lifecycle);
        }
        #[cfg(not(windows))]
        {
            self.inner
                .emit_viewport_closed(display_id, generation, lifecycle);
        }
    }

    /// Emits a fullscreen toggle notification from a viewport-backed satellite window.
    pub fn emit_viewport_fullscreen_toggled(
        &mut self,
        display_id: u32,
        generation: u64,
        lifecycle: u64,
        fullscreen: bool,
    ) {
        #[cfg(windows)]
        {
            let _ = (display_id, generation, lifecycle, fullscreen);
        }
        #[cfg(not(windows))]
        {
            self.inner
                .emit_viewport_fullscreen_toggled(display_id, generation, lifecycle, fullscreen);
        }
    }
}

impl Drop for SatelliteWindowManager {
    /// Closes all remaining satellite windows and joins their threads.
    fn drop(&mut self) {
        self.close_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    #[test]
    fn satellite_title_preserves_low_refresh_and_omits_unknown_refresh() {
        let mut display = DisplayDescriptor {
            display_id: 7,
            name: "Portrait".into(),
            gpu_adapter_name: "test".into(),
            is_primary: false,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x: -1080,
            desktop_y: 0,
            width: 1080,
            height: 1920,
            refresh_hz: 50,
            dpi_scale_percent: 125,
            hdr_enabled: false,
        };
        let title =
            |d: &DisplayDescriptor| SatelliteDisplaySpec::from_descriptor(d, 2, 1).window_title();
        assert_eq!(title(&display), "PrismaDesk Screen #7 — 1080x1920 @ 50Hz");
        display.refresh_hz = 0;
        assert_eq!(title(&display), "PrismaDesk Screen #7 — 1080x1920");
    }

    #[test]
    fn sync_topology_windows_rolls_back_created_and_replaced_windows_on_failure() {
        struct FakeBackend {
            windows: Vec<(u32, u64)>,
            next_generation: u64,
            replace_existing: Vec<u32>,
            fail_on: Option<u32>,
            closed: Vec<u32>,
        }

        impl TopologySyncBackend for FakeBackend {
            fn window_snapshots(&self) -> Vec<(u32, u64)> {
                self.windows.clone()
            }

            fn close_window(&mut self, display_id: u32) {
                self.closed.push(display_id);
                self.windows.retain(|(id, _)| *id != display_id);
            }

            fn open_or_update_window(
                &mut self,
                display: &DisplayDescriptor,
                _monitor: LocalMonitorRect,
            ) -> Result<WindowUpdate, String> {
                if self.fail_on == Some(display.display_id) {
                    return Err(format!("display {} failed", display.display_id));
                }
                if self.replace_existing.contains(&display.display_id)
                    || !self.windows.iter().any(|(id, _)| *id == display.display_id)
                {
                    self.windows.retain(|(id, _)| *id != display.display_id);
                    self.next_generation += 1;
                    self.windows
                        .push((display.display_id, self.next_generation));
                    return Ok(WindowUpdate::Created);
                }
                Ok(WindowUpdate::Reused)
            }

            fn restore_rebound_window(&mut self, _display_id: u32, _previous_binding: (u16, u64)) {}
        }

        let descriptor = |display_id: u32| DisplayDescriptor {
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
        let displays = vec![descriptor(10), descriptor(20), descriptor(30)];

        // Display 50 is removed; 20 is new; 30 fails. The new window for 20 must be closed again
        // while the pre-existing window for 10 keeps its original generation.
        let mut backend = FakeBackend {
            windows: vec![(10, 1), (50, 2)],
            next_generation: 3,
            replace_existing: Vec::new(),
            fail_on: Some(30),
            closed: Vec::new(),
        };
        let monitor = |index: usize| LocalMonitorRect {
            device_id: 10 + index as u64,
            left: index as i32 * 1920,
            top: 0,
            right: (index as i32 + 1) * 1920,
            bottom: 1080,
            work_left: index as i32 * 1920,
            work_top: 0,
            work_right: (index as i32 + 1) * 1920,
            work_bottom: 1040,
            is_primary: index == 0,
            os_monitor_index: None,
        };
        let requested = [monitor(0), monitor(1), monitor(0)];
        let err = sync_topology_windows(&mut backend, &displays, &requested).unwrap_err();
        assert_eq!(err, "display 30 failed");
        assert_eq!(backend.windows, vec![(10, 1)]);
        assert_eq!(backend.closed, vec![50, 20]);

        // A window replaced in this call is also rolled back when a later display fails.
        let mut backend = FakeBackend {
            windows: vec![(10, 1)],
            next_generation: 1,
            replace_existing: vec![10],
            fail_on: Some(20),
            closed: Vec::new(),
        };
        let err = sync_topology_windows(&mut backend, &displays[..2], &requested[..2]).unwrap_err();
        assert_eq!(err, "display 20 failed");
        assert!(backend.windows.is_empty());
        assert_eq!(backend.closed, vec![10]);
    }

    #[test]
    fn sync_topology_windows_restores_rebound_windows_and_closes_only_created_on_failure() {
        struct FakeBackend {
            windows: Vec<(u32, u64)>,
            next_generation: u64,
            rebind: Vec<(u32, (u16, u64))>,
            fail_on: Option<u32>,
            closed: Vec<u32>,
            restored: Vec<(u32, (u16, u64))>,
        }

        impl TopologySyncBackend for FakeBackend {
            fn window_snapshots(&self) -> Vec<(u32, u64)> {
                self.windows.clone()
            }

            fn close_window(&mut self, display_id: u32) {
                self.closed.push(display_id);
                self.windows.retain(|(id, _)| *id != display_id);
            }

            fn open_or_update_window(
                &mut self,
                display: &DisplayDescriptor,
                _monitor: LocalMonitorRect,
            ) -> Result<WindowUpdate, String> {
                if self.fail_on == Some(display.display_id) {
                    return Err(format!("display {} failed", display.display_id));
                }
                if let Some(&(_, previous_binding)) =
                    self.rebind.iter().find(|(id, _)| *id == display.display_id)
                {
                    self.next_generation += 1;
                    let generation = self.next_generation;
                    if let Some(entry) = self
                        .windows
                        .iter_mut()
                        .find(|(id, _)| *id == display.display_id)
                    {
                        entry.1 = generation;
                    } else {
                        self.windows.push((display.display_id, generation));
                    }
                    return Ok(WindowUpdate::Rebound { previous_binding });
                }
                if !self.windows.iter().any(|(id, _)| *id == display.display_id) {
                    self.next_generation += 1;
                    self.windows
                        .push((display.display_id, self.next_generation));
                    return Ok(WindowUpdate::Created);
                }
                Ok(WindowUpdate::Reused)
            }

            fn restore_rebound_window(&mut self, display_id: u32, previous_binding: (u16, u64)) {
                self.restored.push((display_id, previous_binding));
            }
        }

        let descriptor = |display_id: u32| DisplayDescriptor {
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
        let monitor = LocalMonitorRect {
            device_id: 1,
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
            work_left: 0,
            work_top: 0,
            work_right: 1920,
            work_bottom: 1040,
            is_primary: true,
            os_monitor_index: None,
        };
        let displays = vec![descriptor(10), descriptor(20), descriptor(30)];
        let requested = [monitor, monitor, monitor];

        // Display 10 is rebound, 20 is newly created and 30 fails: the created window is closed
        // while the rebound window is restored to its previous binding instead of being closed.
        let mut backend = FakeBackend {
            windows: vec![(10, 1)],
            next_generation: 1,
            rebind: vec![(10, (1, 7))],
            fail_on: Some(30),
            closed: Vec::new(),
            restored: Vec::new(),
        };
        let err = sync_topology_windows(&mut backend, &displays, &requested).unwrap_err();
        assert_eq!(err, "display 30 failed");
        assert_eq!(backend.restored, vec![(10, (1, 7))]);
        assert_eq!(backend.closed, vec![20]);
        assert_eq!(backend.windows, vec![(10, 2)]);
    }

    #[test]
    fn sync_topology_windows_does_not_rebind_reusable_windows_before_new_window_failure() {
        struct FakeBackend {
            windows: Vec<(u32, u64)>,
            next_generation: u64,
            reusable: Vec<u32>,
            rebind: Vec<(u32, (u16, u64))>,
            fail_on: Option<u32>,
            rebound_calls: Vec<u32>,
            restored: Vec<(u32, (u16, u64))>,
            closed: Vec<u32>,
        }

        impl TopologySyncBackend for FakeBackend {
            fn window_snapshots(&self) -> Vec<(u32, u64)> {
                self.windows.clone()
            }

            fn close_window(&mut self, display_id: u32) {
                self.closed.push(display_id);
                self.windows.retain(|(id, _)| *id != display_id);
            }

            fn can_reuse_window(&self, display_id: u32, _monitor: LocalMonitorRect) -> bool {
                self.reusable.contains(&display_id)
                    && self.windows.iter().any(|(id, _)| *id == display_id)
            }

            fn open_or_update_window(
                &mut self,
                display: &DisplayDescriptor,
                _monitor: LocalMonitorRect,
            ) -> Result<WindowUpdate, String> {
                if self.fail_on == Some(display.display_id) {
                    return Err(format!("display {} failed", display.display_id));
                }
                if let Some(&(_, previous_binding)) =
                    self.rebind.iter().find(|(id, _)| *id == display.display_id)
                {
                    self.rebound_calls.push(display.display_id);
                    self.next_generation += 1;
                    if let Some(entry) = self
                        .windows
                        .iter_mut()
                        .find(|(id, _)| *id == display.display_id)
                    {
                        entry.1 = self.next_generation;
                    }
                    return Ok(WindowUpdate::Rebound { previous_binding });
                }
                if let Some(entry) = self
                    .windows
                    .iter_mut()
                    .find(|(id, _)| *id == display.display_id)
                {
                    let _ = entry;
                    return Ok(WindowUpdate::Reused);
                }
                self.next_generation += 1;
                self.windows
                    .push((display.display_id, self.next_generation));
                Ok(WindowUpdate::Created)
            }

            fn restore_rebound_window(&mut self, display_id: u32, previous_binding: (u16, u64)) {
                self.restored.push((display_id, previous_binding));
            }
        }

        let descriptor = |display_id: u32| DisplayDescriptor {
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
        let monitor = LocalMonitorRect {
            device_id: 1,
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
            work_left: 0,
            work_top: 0,
            work_right: 1920,
            work_bottom: 1040,
            is_primary: true,
            os_monitor_index: None,
        };
        let displays = vec![descriptor(10), descriptor(20)];
        let requested = [monitor, monitor];
        let mut backend = FakeBackend {
            windows: vec![(10, 1)],
            next_generation: 1,
            reusable: vec![10],
            rebind: vec![(10, (7, 3))],
            fail_on: Some(20),
            rebound_calls: Vec::new(),
            restored: Vec::new(),
            closed: Vec::new(),
        };

        // Display 20 cannot reuse a window and fails, so reusable display 10 must not be rebound
        // and rolled back on every retry (the A -> B -> A storm).
        let err = sync_topology_windows(&mut backend, &displays, &requested).unwrap_err();
        assert_eq!(err, "display 20 failed");
        assert!(
            backend.rebound_calls.is_empty(),
            "a failed new window must be attempted before rebinding any reusable window"
        );
        assert!(backend.restored.is_empty());
        assert!(backend.closed.is_empty());
        assert_eq!(backend.windows, vec![(10, 1)]);

        // Once the new display succeeds, the reusable window is rebound in the second phase.
        backend.fail_on = None;
        sync_topology_windows(&mut backend, &displays, &requested).unwrap();
        assert_eq!(backend.rebound_calls, vec![10]);
        assert!(backend.restored.is_empty());
        assert_eq!(backend.windows, vec![(10, 3), (20, 2)]);
    }

    #[cfg(windows)]
    #[test]
    fn startup_guard_cancel_and_disarm_control_window_thread_lifetime() {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let finished = Arc::new(AtomicBool::new(false));
        let finished_bg = Arc::clone(&finished);
        let join = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            finished_bg.store(true, Ordering::Release);
        });
        let (_tx, rx) = mpsc::sync_channel::<Result<isize, String>>(1);
        let guard = imp::WindowStartupGuard {
            display_id: 10,
            stop: Arc::clone(&stop),
            join: Some(join),
            ready_rx: rx,
            hwnd_raw: None,
            armed: true,
        };
        // Dropping an armed guard models the startup timeout path: the thread is cancelled and
        // joined instead of leaking.
        drop(guard);
        assert!(stop.load(Ordering::Acquire));
        assert!(finished.load(Ordering::Acquire));

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let join = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
        });
        let (_tx, rx) = mpsc::sync_channel::<Result<isize, String>>(1);
        let mut guard = imp::WindowStartupGuard {
            display_id: 10,
            stop: Arc::clone(&stop),
            join: Some(join),
            ready_rx: rx,
            hwnd_raw: None,
            armed: true,
        };
        let join = guard.disarm();
        drop(guard);
        assert!(
            !stop.load(Ordering::Acquire),
            "disarmed guard must not cancel a live window"
        );
        stop.store(true, Ordering::Release);
        join.join().expect("thread exits after explicit stop");
    }

    #[cfg(windows)]
    #[test]
    fn startup_guard_cancel_is_bounded_and_reaps_stuck_thread() {
        use std::time::{Duration, Instant};

        let display_id = 0x51A7;
        let stop = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let release_bg = Arc::clone(&release);
        let join = std::thread::spawn(move || {
            while !release_bg.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let (_tx, rx) = mpsc::sync_channel::<Result<isize, String>>(1);
        let guard = imp::WindowStartupGuard {
            display_id,
            stop,
            join: Some(join),
            ready_rx: rx,
            hwnd_raw: None,
            armed: true,
        };
        let started = Instant::now();
        drop(guard);
        let elapsed = started.elapsed();
        let pending_before = imp::window_thread_pending_reap(display_id);
        let can_spawn_before = imp::window_thread_can_spawn(display_id);
        let unreaped_before = imp::unreaped_window_thread_count();
        release.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(2);
        while imp::window_thread_pending_reap(display_id) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let pending_after = imp::window_thread_pending_reap(display_id);
        let can_spawn_after = imp::window_thread_can_spawn(display_id);

        assert!(
            elapsed < Duration::from_millis(1500),
            "cancel must wait a bounded time, took {elapsed:?}"
        );
        assert!(pending_before, "stuck thread must be handed to the reaper");
        assert!(unreaped_before >= 1, "reaper must track the stuck thread");
        assert!(
            !can_spawn_before,
            "same display cannot respawn while pending"
        );
        assert!(!pending_after, "reaper joins the thread once it exits");
        assert!(
            can_spawn_after,
            "display can respawn after the thread is reaped"
        );
    }

    #[test]
    fn satellite_events_merge_by_emission_order_across_session_channels() {
        let (tx_c, rx_c) = mpsc::channel();
        let (tx_a, rx_a) = mpsc::channel();
        let (c, a) = (
            SatelliteEventSender::new(tx_c),
            SatelliteEventSender::new(tx_a),
        );
        let focus = |display_id, focused| SatelliteInputEvent::FocusChanged {
            display_id,
            generation: 1,
            lifecycle: 1,
            focused,
        };
        let ctrl = |surface_id| SatelliteInputEvent::Input {
            surface_id,
            generation: 1,
            lifecycle: 1,
            event: InputEvent::KeyboardKey {
                scancode: 0x1D,
                vk_code: 0xA2,
                pressed: true,
                is_extended: false,
            },
        };
        // C precedes A in the tab list, even when A emitted the first events.
        let drain = || {
            drain_satellite_events([(0, &rx_c), (1, &rx_a)])
                .into_iter()
                .map(|(idx, stamped)| (idx, stamped.event))
                .collect::<Vec<_>>()
        };
        a.emit(focus(10, true));
        a.emit(ctrl(10));
        a.emit(focus(10, false));
        c.emit(focus(20, true));
        assert_eq!(
            drain(),
            vec![
                (1, focus(10, true)),
                (1, ctrl(10)),
                (1, focus(10, false)),
                (0, focus(20, true)),
            ]
        );

        c.emit(ctrl(20));
        c.emit(focus(20, false));
        a.emit(focus(10, true));
        assert_eq!(
            drain(),
            vec![(0, ctrl(20)), (0, focus(20, false)), (1, focus(10, true))]
        );
    }

    #[test]
    fn existing_satellite_window_is_reused_only_while_alive_on_the_same_monitor_placement() {
        let placement =
            |device_id: u64, left: i32, top: i32, width: u32, height: u32| MonitorPlacement {
                device_id,
                left,
                top,
                width,
                height,
            };
        let primary = placement(1, 0, 0, 1920, 1080);
        let secondary = placement(2, 1920, 0, 2560, 1440);
        assert!(should_reuse_window(false, primary, primary));
        assert!(should_reuse_window(false, secondary, secondary));
        assert!(!should_reuse_window(false, primary, secondary));
        assert!(!should_reuse_window(true, primary, primary));
        assert!(
            !should_reuse_window(false, primary, placement(1, 0, 1080, 1920, 1080)),
            "a monitor moved to a new origin must respawn its window"
        );
        assert!(
            !should_reuse_window(false, primary, placement(1, 0, 0, 2560, 1440)),
            "a resized monitor must respawn its window"
        );
        assert!(
            !should_reuse_window(false, primary, placement(3, 0, 0, 1920, 1080)),
            "a different physical monitor reusing the same rectangle must respawn"
        );
    }

    #[test]
    fn plan_satellite_monitors_binds_report_geometry_to_monitor_identity_and_falls_back() {
        use prismadesk_proto::{ClientMonitorSpec, DisplayMappingEntry, DisplayMappingStatus};

        let descriptor = |display_id: u32| DisplayDescriptor {
            display_id,
            name: format!("DISPLAY{display_id}"),
            gpu_adapter_name: "test".into(),
            is_primary: display_id == 102,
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
        let monitor = |device_id: u64, left: i32, width: u32, height: u32| LocalMonitorRect {
            device_id,
            left,
            top: 0,
            right: left + width as i32,
            bottom: height as i32,
            work_left: left,
            work_top: 0,
            work_right: left + width as i32,
            work_bottom: height as i32 - 40,
            is_primary: left == 0,
            os_monitor_index: None,
        };
        let displays = vec![descriptor(102), descriptor(101), descriptor(103)];
        let monitors = vec![monitor(11, -1920, 1920, 1080), monitor(22, 0, 2560, 1440)];

        // Without a report, displays take monitors by slice order modulo the monitor count.
        assert_eq!(
            plan_satellite_monitors(&displays, &monitors, None),
            vec![monitors[0], monitors[1], monitors[0]]
        );
        // A report binds each applied display to the monitor with matching geometry while
        // preserving the matched monitor identity (device id) for later reuse checks.
        let spec =
            |display_index: u32, desktop_x: i32, width: u32, height: u32| ClientMonitorSpec {
                display_index,
                desktop_x,
                desktop_y: 0,
                width,
                height,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                is_primary: display_index == 0,
            };
        let report = DisplayMappingReport {
            request_id: 17,
            entries: vec![
                DisplayMappingEntry {
                    display_index: 0,
                    requested: spec(0, -1920, 1920, 1080),
                    applied: Some(displays[1].clone()),
                    status: DisplayMappingStatus::Exact,
                    detail: String::new(),
                },
                DisplayMappingEntry {
                    display_index: 1,
                    requested: spec(1, 0, 2560, 1440),
                    applied: Some(displays[0].clone()),
                    status: DisplayMappingStatus::Degraded,
                    detail: String::new(),
                },
            ],
        };
        let planned = plan_satellite_monitors(&displays, &monitors, Some(&report));
        assert_eq!(planned, vec![monitors[1], monitors[0], monitors[0]]);
        assert_eq!(planned[0].device_id, 22);
        assert_eq!(planned[1].device_id, 11);

        // Empty enumeration falls back to the synthetic 1920x1080 monitor and slot wrapping
        // stays deterministic.
        assert_eq!(
            plan_satellite_monitors(&displays, &[], Some(&report)),
            vec![synthetic_monitor(); 3]
        );
        assert_eq!(target_monitor_for_slot(&monitors, 5), monitors[1]);
        assert_eq!(target_monitor_for_slot(&[], 2), synthetic_monitor());

        // Device-name hashing ignores everything after the first NUL and distinguishes outputs.
        let name_a: Vec<u16> = "\u{5c}?\u{5c}DISPLAY1".encode_utf16().collect();
        let name_b: Vec<u16> = "\u{5c}?\u{5c}DISPLAY2".encode_utf16().collect();
        assert_eq!(hash_device_name(&name_a), hash_device_name(&name_a));
        assert_ne!(hash_device_name(&name_a), hash_device_name(&name_b));
        let mut with_tail = name_a.clone();
        with_tail.extend([0, 0x41]);
        assert_eq!(hash_device_name(&name_a), hash_device_name(&with_tail));
    }

    #[test]
    fn sync_invalidates_only_windows_that_are_removed_closed_or_moved() {
        let descriptor = |display_id: u32| DisplayDescriptor {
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
        let displays = vec![
            descriptor(10),
            descriptor(20),
            descriptor(30),
            descriptor(40),
        ];
        let monitor = |device_id: u64, left: i32, top: i32| LocalMonitorRect {
            device_id,
            left,
            top,
            right: left + 1920,
            bottom: top + 1080,
            work_left: left,
            work_top: top,
            work_right: left + 1920,
            work_bottom: top + 1040,
            is_primary: false,
            os_monitor_index: None,
        };
        let m0 = monitor(1, 0, 0);
        let m1 = monitor(2, 1920, 0);
        let m2 = monitor(3, -1920, 0);
        // 10 stays alive on m0; 20 moves from m1 to m0; 30's worker closed; 50 was removed
        // from the topology; 40 has no existing window yet so there is no sink to clear.
        let unchanged_track = |display_id: u32| (display_id as u16, 1u64);
        let existing = vec![
            (10, m0.placement(), false, (10, 1)),
            (20, m1.placement(), false, (20, 1)),
            (30, m2.placement(), true, (30, 1)),
            (50, m1.placement(), false, (50, 1)),
        ];
        let requested = vec![m0, m0, m2, m0];
        assert_eq!(
            windows_invalidated_by_sync(&existing, &displays, &requested, unchanged_track),
            vec![20, 30, 50]
        );
        assert_eq!(
            windows_invalidated_by_sync(
                &[(10, m0.placement(), false, (10, 1))],
                &displays[..1],
                &[],
                unchanged_track
            ),
            vec![10]
        );
        // Slot reuse compares physical identity and geometry, not just the slot index.
        let only = windows_invalidated_by_sync(
            &[(10, m0.placement(), false, (10, 1))],
            &displays[..1],
            &[monitor(9, 0, 0)],
            unchanged_track,
        );
        assert_eq!(
            only,
            vec![10],
            "another monitor at the same rectangle must respawn the window"
        );
        assert_eq!(
            windows_invalidated_by_sync(
                &[(10, m0.placement(), false, (10, 1))],
                &displays[..1],
                &[monitor(1, 0, 1080)],
                unchanged_track,
            ),
            vec![10],
            "a moved monitor must respawn the window"
        );
        assert!(
            windows_invalidated_by_sync(
                &[(10, m0.placement(), false, (10, 1))],
                &displays[..1],
                &[m0],
                unchanged_track,
            )
            .is_empty(),
            "the same monitor at the same rectangle keeps its window"
        );

        // A reused window whose track id or decoder generation changed is treated as replaced.
        let existing = vec![(10, m0.placement(), false, (1u16, 7u64))];
        assert!(
            windows_invalidated_by_sync(&existing, &displays[..1], &[m0], |_| (1, 7)).is_empty()
        );
        assert_eq!(
            windows_invalidated_by_sync(&existing, &displays[..1], &[m0], |_| (2, 7)),
            vec![10],
            "a replaced track id on the same display must clear the sink and request a keyframe"
        );
        assert_eq!(
            windows_invalidated_by_sync(&existing, &displays[..1], &[m0], |_| (1, 8)),
            vec![10],
            "a rebuilt decoder generation for the same track id must also invalidate the binding"
        );
        assert_eq!(
            windows_invalidated_by_sync(&existing, &displays[..1], &[m0], |_| (1, 0)),
            vec![10],
            "a decoder reset (generation zero) must rebind the retained window and request a keyframe"
        );
    }

    #[cfg(windows)]
    #[test]
    fn reused_window_track_switch_resets_present_receipts_and_ignores_stale_frames() {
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

        let initial = spec(1, 1);
        mgr.inner
            .test_insert_window(initial.clone(), monitor, 1, 600);
        let before = mgr.telemetry(10).expect("window telemetry");
        assert_eq!((before.generation, before.frames_presented), (1, 600));

        // The same track id receives a rebuilt decoder generation while the window is reused:
        // it gets a fresh nonzero generation and its cumulative present count starts at zero.
        mgr.inner
            .open_or_update_window_on(spec(1, 2), monitor, false)
            .expect("reuse window");
        mgr.test_drain_window_commands(10);
        assert_eq!(mgr.active_display_ids(), vec![10]);
        let switched = mgr.telemetry(10).expect("reused window telemetry");
        assert_ne!(switched.generation, 0);
        assert_ne!(switched.generation, before.generation);
        assert_eq!(switched.frames_presented, 0);
        assert_eq!(switched.last_capture_pts_us, 0);
        assert_eq!(mgr.window_generation(10), Some(switched.generation));

        // An in-flight frame tagged with the old generation cannot enter the new receipt.
        mgr.inner.test_record_present(10, before.generation, 77);
        let stale = mgr.telemetry(10).expect("telemetry after stale present");
        assert_eq!(stale.frames_presented, 0);
        assert_eq!(stale.last_capture_pts_us, 0);

        // The first present from the new track counts as exactly one frame.
        mgr.inner.test_record_present(10, switched.generation, 555);
        let first = mgr.telemetry(10).expect("telemetry after new present");
        assert_eq!(first.generation, switched.generation);
        assert_eq!(first.frames_presented, 1);
        assert_eq!(first.last_capture_pts_us, 555);

        // Re-applying the same binding keeps the generation and count intact.
        mgr.inner
            .open_or_update_window_on(spec(1, 2), monitor, false)
            .expect("reuse window again");
        let unchanged = mgr.telemetry(10).expect("unchanged telemetry");
        assert_eq!(unchanged.generation, switched.generation);
        assert_eq!(unchanged.frames_presented, 1);

        // Replacing the track id on the same display also rotates and resets receipts.
        mgr.inner
            .open_or_update_window_on(spec(2, 1), monitor, false)
            .expect("reuse window for replacement track");
        mgr.test_drain_window_commands(10);
        let replaced = mgr.telemetry(10).expect("replacement telemetry");
        assert!(replaced.generation > switched.generation);
        assert_eq!(replaced.frames_presented, 0);
        assert_eq!(replaced.last_capture_pts_us, 0);
    }

    #[cfg(windows)]
    #[test]
    fn rebound_window_replays_cached_frame_when_binding_matches_or_requests_keyframe() {
        let (tx, _rx) = mpsc::channel();
        let mut mgr = SatelliteWindowManager::new(tx);
        let monitor = synthetic_monitor();
        let spec = |track_id: u16, track_generation: u64| SatelliteDisplaySpec {
            display_id: 10,
            track_id,
            track_generation,
            name: "DISPLAY10".into(),
            width: 64,
            height: 64,
            refresh_hz: 60,
        };

        // Seed a headless window bound to (1, 1) and retain one presented frame.
        mgr.inner.test_insert_window(spec(1, 1), monitor, 1, 0);
        assert!(mgr.test_push_frame(10, 64, 64, 123_456));
        assert_eq!(mgr.test_latest_frame(10), None);
        assert_eq!(mgr.test_take_recent_frame(10), Some((1, 1, 1)));

        // Rebinding to a different binding rotates the generation, clears receipts and queues
        // a keyframe request because the cached frame belongs to the previous binding.
        assert!(mgr.test_push_frame(10, 64, 64, 123_456));
        mgr.inner
            .open_or_update_window_on(spec(2, 5), monitor, false)
            .expect("rebind window");
        mgr.test_drain_window_commands(10);
        let rebound_gen = mgr.window_generation(10).expect("window generation");
        assert_ne!(rebound_gen, 1);
        assert_eq!(mgr.test_latest_frame(10), None);
        assert!(!mgr.test_frame_can_present(10, 1));
        assert!(mgr.test_frame_can_present(10, rebound_gen));
        assert_eq!(mgr.telemetry(10).expect("telemetry").frames_presented, 0);
        assert_eq!(mgr.inner.drain_keyframe_requests(), vec![(2, 10, 5)]);
        assert!(mgr.inner.drain_keyframe_requests().is_empty());

        // Restoring the previous binding replays the cached frame under the current generation
        // instead of requesting another keyframe.
        mgr.inner.restore_rebound_window(10, (1, 1));
        mgr.test_drain_window_commands(10);
        let restored_gen = mgr.window_generation(10).expect("restored generation");
        assert_ne!(restored_gen, rebound_gen);
        assert_eq!(mgr.test_latest_frame(10), Some((restored_gen, 1, 1)));
        assert!(mgr.inner.drain_keyframe_displays().is_empty());
        assert!(!mgr.test_frame_can_present(10, rebound_gen));
        assert!(mgr.test_frame_can_present(10, restored_gen));
        assert_eq!(mgr.test_take_recent_frame(10), Some((restored_gen, 1, 1)));

        // Re-applying the same binding keeps the generation and mailbox untouched.
        assert!(mgr.test_push_frame(10, 64, 64, 222));
        mgr.inner
            .open_or_update_window_on(spec(1, 1), monitor, false)
            .expect("reuse unchanged binding");
        assert_eq!(mgr.window_generation(10), Some(restored_gen));
        assert!(mgr.inner.drain_keyframe_displays().is_empty());

        // Rebounding again resets receipts: stale-generation frames are neither retained nor
        // presentable, and the old generation's frame cannot leak into the new binding.
        mgr.inner
            .open_or_update_window_on(spec(3, 9), monitor, false)
            .expect("rebind again");
        mgr.test_drain_window_commands(10);
        let next_gen = mgr.window_generation(10).expect("new generation");
        assert_ne!(next_gen, restored_gen);
        assert_eq!(mgr.test_latest_frame(10), None);
        assert!(mgr.test_take_recent_frame(10).is_none());
        assert!(!mgr.test_frame_can_present(10, restored_gen));
        assert!(mgr.test_frame_can_present(10, next_gen));
        assert_eq!(mgr.inner.drain_keyframe_displays(), vec![10]);
    }

    #[cfg(windows)]
    #[test]
    fn frame_sink_rejects_pixels_from_a_different_track() {
        let (tx, _rx) = mpsc::channel();
        let mut mgr = SatelliteWindowManager::new(tx);
        mgr.inner.test_insert_window(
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
        let sink = mgr.make_frame_sink(10).expect("frame sink");
        let view = |track_id| RgbaFrameView {
            track_id,
            frame_id: 1,
            capture_pts_us: 500,
            width: 1,
            height: 1,
            rgba: &[0, 0, 0, 255],
        };

        sink(view(8));
        assert_eq!(
            mgr.test_latest_frame(10),
            None,
            "a miswired rollback sink must drop track 8 instead of filling track 7's window"
        );
        sink(view(7));
        assert_eq!(mgr.test_latest_frame(10), Some((5, 7, 3)));
    }

    #[cfg(windows)]
    #[test]
    fn track_scoped_frame_sink_and_window_binding_follow_actual_rollback_binding() {
        let (tx, _rx) = mpsc::channel();
        let mut mgr = SatelliteWindowManager::new(tx);
        let monitor = synthetic_monitor();
        let spec = |track_id: u16, track_generation: u64| SatelliteDisplaySpec {
            display_id: 10,
            track_id,
            track_generation,
            name: "DISPLAY10".into(),
            width: 1,
            height: 1,
            refresh_hz: 60,
        };
        mgr.inner.test_insert_window(spec(7, 3), monitor, 5, 0);
        assert_eq!(mgr.window_track_binding(10), Some((7, 3)));
        assert_eq!(mgr.window_track_binding(20), None);
        assert!(
            mgr.make_frame_sink_for(10, 8, 3).is_none(),
            "a track the window is not bound to must not receive a sink"
        );
        assert!(
            mgr.make_frame_sink_for(10, 7, 1).is_none(),
            "a stale track generation must not receive a sink for the same track id"
        );
        assert!(mgr.make_frame_sink_for(10, 7, 3).is_some());
        assert!(mgr.make_frame_sink_for(20, 7, 3).is_none());

        // Rebind to track 8, then roll back to track 7: binding queries and track-scoped sinks
        // always follow the actual manager binding, even while Rebind is still queued.
        mgr.inner
            .open_or_update_window_on(spec(8, 1), monitor, false)
            .expect("rebind to track 8");
        assert_eq!(mgr.window_track_binding(10), Some((8, 1)));
        assert!(mgr.make_frame_sink_for(10, 7, 3).is_none());
        assert!(mgr.make_frame_sink_for(10, 8, 1).is_some());
        mgr.inner.restore_rebound_window(10, (7, 3));
        assert_eq!(mgr.window_track_binding(10), Some((7, 3)));
        assert!(mgr.make_frame_sink_for(10, 8, 1).is_none());
        assert!(mgr.make_frame_sink_for(10, 7, 1).is_none());
        let sink = mgr
            .make_frame_sink_for(10, 7, 3)
            .expect("rollback binding sink");
        let view = |track_id| RgbaFrameView {
            track_id,
            frame_id: 1,
            capture_pts_us: 500,
            width: 1,
            height: 1,
            rgba: &[0, 0, 0, 255],
        };
        sink(view(8));
        assert_eq!(mgr.test_latest_frame(10), None);
        sink(view(7));
        let generation = mgr.window_generation(10).expect("rollback generation");
        assert_eq!(mgr.test_latest_frame(10), Some((generation, 7, 3)));
    }

    #[cfg(windows)]
    #[test]
    fn rebind_command_serializes_present_generation_and_preserves_only_new_frames() {
        let (tx, _rx) = mpsc::channel();
        let mut mgr = SatelliteWindowManager::new(tx);
        let monitor = synthetic_monitor();
        let spec = |track_id: u16, track_generation: u64| SatelliteDisplaySpec {
            display_id: 10,
            track_id,
            track_generation,
            name: "DISPLAY10".into(),
            width: 1,
            height: 1,
            refresh_hz: 60,
        };
        mgr.inner.test_insert_window(spec(1, 1), monitor, 1, 1);
        let old_sink = mgr.make_frame_sink(10).expect("old sink");
        let view = |track_id| RgbaFrameView {
            track_id,
            frame_id: 1,
            capture_pts_us: 500,
            width: 1,
            height: 1,
            rgba: &[0, 0, 0, 255],
        };
        old_sink(view(1));
        assert_eq!(
            mgr.test_take_recent_frame(10),
            Some((1, 1, 1)),
            "the window thread has taken an old-generation frame before rebind"
        );

        mgr.inner
            .open_or_update_window_on(spec(2, 5), monitor, false)
            .expect("queue rebind");
        let rebound_generation = mgr.test_sink_generation(10).expect("requested generation");
        assert_ne!(rebound_generation, 1);
        assert_eq!(
            mgr.window_generation(10),
            Some(rebound_generation),
            "the requested generation closes the input gate before the window thread applies Rebind"
        );
        let applied = mgr
            .telemetry(10)
            .expect("telemetry before rebind is applied");
        assert_eq!(
            (applied.generation, applied.frames_presented),
            (1, 1),
            "the manager must not mutate applied generation or receipts outside the window thread"
        );

        // The new sink may enqueue while Rebind is queued; the command must not clear this frame.
        let new_sink = mgr.make_frame_sink(10).expect("new sink");
        new_sink(view(2));
        assert_eq!(mgr.test_latest_frame(10), Some((rebound_generation, 2, 5)));
        old_sink(view(1));
        assert_eq!(mgr.test_latest_frame(10), Some((rebound_generation, 2, 5)));

        // The window thread took the old frame before the rebind was requested. Its pre-present
        // check must apply the queued Rebind first, rotate generation and receipts, and reject
        // the old frame while preserving the queued new-generation frame.
        assert!(
            !mgr.test_frame_may_present(10, 1),
            "a frame taken before Rebind must not present after the queued rebind is applied"
        );
        assert_eq!(mgr.window_generation(10), Some(rebound_generation));
        let rotated = mgr.telemetry(10).expect("rotated telemetry");
        assert_eq!(rotated.generation, rebound_generation);
        assert_eq!(rotated.frames_presented, 0);
        assert_eq!(rotated.last_capture_pts_us, 0);
        assert_eq!(mgr.test_latest_frame(10), Some((rebound_generation, 2, 5)));
        assert!(!mgr.test_frame_can_present(10, 1));
        assert!(mgr.test_frame_may_present(10, rebound_generation));
    }

    #[cfg(windows)]
    #[test]
    fn queued_rebinds_coalesce_to_latest_and_preserve_its_replayed_frame() {
        let (tx, _rx) = mpsc::channel();
        let mut mgr = SatelliteWindowManager::new(tx);
        let monitor = synthetic_monitor();
        let spec = |track_id: u16, track_generation: u64| SatelliteDisplaySpec {
            display_id: 10,
            track_id,
            track_generation,
            name: "DISPLAY10".into(),
            width: 1,
            height: 1,
            refresh_hz: 60,
        };
        mgr.inner.test_insert_window(spec(1, 1), monitor, 1, 0);
        assert!(mgr.test_push_frame(10, 1, 1, 100));

        // A -> B queues Rebind(2); an immediate rollback B -> A queues Rebind(3) and enqueues
        // the cached track-1 frame under generation 3 before the window thread drains commands.
        mgr.inner
            .open_or_update_window_on(spec(2, 5), monitor, false)
            .expect("rebind to B");
        let rebound_generation = mgr.test_sink_generation(10).expect("B generation");
        mgr.inner.restore_rebound_window(10, (1, 1));
        let final_generation = mgr.test_sink_generation(10).expect("rollback generation");
        assert!(final_generation > rebound_generation);
        assert_eq!(
            mgr.test_latest_frame(10),
            Some((final_generation, 1, 1)),
            "rollback enqueues the cached frame for the final generation before commands drain"
        );

        // Applying both queued rebinds must keep the final-generation replay frame; rotating
        // through the intermediate generation would wrongly discard it.
        mgr.test_drain_window_commands(10);
        assert_eq!(mgr.test_latest_frame(10), Some((final_generation, 1, 1)));
        let telemetry = mgr.telemetry(10).expect("coalesced telemetry");
        assert_eq!(telemetry.generation, final_generation);
        assert_eq!(telemetry.frames_presented, 0);
        assert!(mgr.test_frame_may_present(10, final_generation));
    }

    #[cfg(windows)]
    #[test]
    fn stale_rebind_application_keeps_newer_replayed_frame_after_batch_taken() {
        let (tx, _rx) = mpsc::channel();
        let mut mgr = SatelliteWindowManager::new(tx);
        let monitor = synthetic_monitor();
        let spec = |track_id: u16, track_generation: u64| SatelliteDisplaySpec {
            display_id: 10,
            track_id,
            track_generation,
            name: "DISPLAY10".into(),
            width: 1,
            height: 1,
            refresh_hz: 60,
        };
        mgr.inner.test_insert_window(spec(7, 5), monitor, 1, 0);
        assert!(mgr.test_push_frame(10, 1, 1, 100));

        // Rebind B: (7, 5) -> (7, 3) queues Rebind(B) and caches the frame of the old binding.
        mgr.inner
            .open_or_update_window_on(spec(7, 3), monitor, false)
            .expect("rebind to track generation 3");
        let batch_b = mgr.window_generation(10).expect("B generation");
        assert_eq!(
            mgr.test_take_rebind_command(10),
            Some(batch_b),
            "the window thread drained Rebind(B) into its pending slot before applying it"
        );

        // Rebind C: back to (7, 5) while the drained Rebind(B) is still pending. It queues
        // Rebind(C) and replays the cached frame tagged with the newer requested generation.
        mgr.inner.restore_rebound_window(10, (7, 5));
        let batch_c = mgr.window_generation(10).expect("C generation");
        assert!(batch_c > batch_b);
        assert_eq!(
            mgr.test_latest_frame(10),
            Some((batch_c, 7, 5)),
            "the newer rebind enqueues its replayed frame before any command is applied"
        );

        // The previously drained Rebind(B) is stale: applying it must not reset receipts or
        // discard the frame replayed for Rebind(C).
        assert!(!mgr.test_apply_rebind_command(10, batch_b));
        assert_eq!(
            mgr.test_latest_frame(10),
            Some((batch_c, 7, 5)),
            "a stale batch must not delete the newer generation replay frame"
        );
        assert_eq!(mgr.telemetry(10).expect("telemetry").generation, 1);

        // The queued Rebind(C) still applies cleanly: receipts rotate to C and the replayed
        // frame survives because its generation is not older than C.
        mgr.test_drain_window_commands(10);
        let telemetry = mgr.telemetry(10).expect("telemetry after latest rebind");
        assert_eq!(telemetry.generation, batch_c);
        assert_eq!(telemetry.frames_presented, 0);
        assert_eq!(mgr.test_latest_frame(10), Some((batch_c, 7, 5)));
    }

    #[cfg(windows)]
    #[test]
    fn manual_close_retires_sink_generation_and_removes_the_window() {
        let (tx, _rx) = mpsc::channel();
        let mut mgr = SatelliteWindowManager::new(tx);
        let monitor = synthetic_monitor();
        let spec = SatelliteDisplaySpec {
            display_id: 10,
            track_id: 7,
            track_generation: 1,
            name: "DISPLAY10".into(),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
        };
        mgr.inner.test_insert_window(spec, monitor, 5, 3);
        let sink = mgr.make_frame_sink(10).expect("frame sink for open window");
        assert_eq!(mgr.test_sink_generation(10), Some(5));
        assert_eq!(mgr.window_generation(10), Some(5));

        mgr.close_window(10);
        assert_eq!(
            mgr.test_sink_generation(10),
            None,
            "closing a window releases its sink token so handed-out sinks become inert"
        );
        assert_eq!(mgr.window_generation(10), None);
        assert!(mgr.make_frame_sink(10).is_none());
        // Invoking the retired sink is a silent no-op and cannot reopen or present a frame.
        sink(RgbaFrameView {
            track_id: 7,
            frame_id: 1,
            capture_pts_us: 500,
            width: 1,
            height: 1,
            rgba: &[0, 0, 0, 255],
        });
        assert!(mgr.telemetry(10).is_none());
    }

    #[test]
    fn aspect_viewport_and_pointer_normalization_respect_letterbox_bars() {
        let vp = compute_aspect_viewport(1920, 1200, 3840, 2160);
        assert_eq!(vp, (0.0, 60.0, 1920.0, 1080.0));
        // Inside letterbox black bar (including first pixel past exclusive edge) -> None
        assert_eq!(normalize_viewport_point(960, 20, vp, false), None);
        assert_eq!(normalize_viewport_point(1920, 600, vp, false), None);
        assert_eq!(normalize_viewport_point(960, 1140, vp, false), None);
        // Center of active 16:9 image -> ~ (0.5, 0.5)
        let (nx, ny) = normalize_viewport_point(960, 600, vp, false).unwrap();
        assert!((nx - 0.5).abs() < 1e-3 && (ny - 0.5).abs() < 1e-3);
        // Exact corners reach 0.0 and 1.0 under (vw - 1, vh - 1) mapping.
        assert_eq!(normalize_viewport_point(0, 60, vp, false), Some((0.0, 0.0)));
        assert_eq!(
            normalize_viewport_point(1919, 1139, vp, false),
            Some((1.0, 1.0))
        );
    }

    #[test]
    fn ime_utf16_buffer_units_handles_query_lengths() {
        assert_eq!(ime_utf16_buffer_units(-1), None);
        assert_eq!(ime_utf16_buffer_units(0), Some(0));
        assert_eq!(ime_utf16_buffer_units(6), Some(3));
        // Odd byte counts are defensive: round up so the last byte still has a slot.
        assert_eq!(ime_utf16_buffer_units(5), Some(3));
    }

    #[test]
    fn ime_result_decoder_honors_copied_bytes_and_handles_surrogates() {
        let units = [0x4F60u16, 0x597D, 0xD83D, 0xDE00, 0x0041];
        assert_eq!(decode_ime_result_utf16(&units, 4), "你好");
        assert_eq!(decode_ime_result_utf16(&units, 8), "你好😀");
        // Negative, odd and oversized byte counts never panic or read past the buffer.
        assert_eq!(decode_ime_result_utf16(&units, -4), "");
        assert_eq!(decode_ime_result_utf16(&units, 5), "你好");
        assert_eq!(decode_ime_result_utf16(&units, 99), "你好😀A");
        assert_eq!(decode_ime_result_utf16(&[], 8), "");
        // Unpaired surrogates decode to U+FFFD instead of failing.
        assert_eq!(decode_ime_result_utf16(&[0xD83D], 2), "\u{FFFD}");
    }

    #[test]
    fn satellite_cursor_cache_evicts_only_oldest_and_selects_default_arrow_on_miss() {
        use std::cell::RefCell;

        thread_local! {
            static NEXT_RAW: RefCell<u64> = RefCell::new(0x100);
            static DESTROYED: RefCell<Vec<u64>> = RefCell::new(Vec::new());
        }
        NEXT_RAW.with(|next| *next.borrow_mut() = 0x100);
        DESTROYED.with(|destroyed| destroyed.borrow_mut().clear());

        struct TestCursor(u64);

        impl OwnedCursorHandle for TestCursor {
            type Raw = u64;

            fn create(bitmap: &SatelliteCursorBitmap) -> Option<Self> {
                if bitmap.width == 0 || bitmap.height == 0 {
                    return None;
                }
                let raw = NEXT_RAW.with(|next| {
                    let mut next = next.borrow_mut();
                    let raw = *next;
                    *next += 1;
                    raw
                });
                Some(Self(raw))
            }

            fn raw(&self) -> u64 {
                self.0
            }
        }

        impl Drop for TestCursor {
            fn drop(&mut self) {
                DESTROYED.with(|destroyed| destroyed.borrow_mut().push(self.0));
            }
        }

        let bitmap = |width: u16, height: u16| SatelliteCursorBitmap {
            width,
            height,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba: vec![255; usize::from(width) * usize::from(height) * 4],
        };
        let update = |shape_hash: u64, shape: Option<SatelliteCursorBitmap>, visible: bool| {
            SatelliteCursorUpdate {
                surface_id: 7,
                x: 10,
                y: 20,
                visible,
                shape_hash,
                shape,
            }
        };

        const DEFAULT: u64 = 0x1234;
        let mut state = SatelliteCursorState::<TestCursor>::new(DEFAULT);
        assert!(state.visible());
        assert_eq!(state.current(), DEFAULT);

        // A shapeless update for an unknown hash falls back to the default arrow.
        state.apply(&update(1, None, true));
        assert_eq!(state.current(), DEFAULT);
        assert!(!state.is_cached(1));

        // A bitmap rejected by the handle backend also falls back to the default arrow.
        state.apply(&update(2, Some(bitmap(0, 4)), true));
        assert_eq!(state.current(), DEFAULT);
        assert!(!state.is_cached(2));

        // 64 distinct shapes fill the cache; each becomes the selected handle.
        let mut raws = Vec::new();
        for hash in 100..164u64 {
            state.apply(&update(hash, Some(bitmap(4, 4)), true));
            let raw = state.current();
            assert_ne!(raw, DEFAULT);
            assert!(state.is_cached(hash));
            raws.push(raw);
        }
        assert_eq!(state.cached_len(), 64);

        // A 65th shape evicts exactly the oldest handle (hash 100), not the whole table.
        state.apply(&update(164, Some(bitmap(4, 4)), true));
        assert_eq!(state.cached_len(), 64);
        assert!(!state.is_cached(100));
        assert!(state.is_cached(101));
        assert!(state.is_cached(164));
        let new_raw = state.current();
        DESTROYED.with(|destroyed| {
            assert_eq!(destroyed.borrow().as_slice(), &[raws[0]]);
        });

        // A miss for the evicted hash falls back to the default arrow instead of keeping the
        // previous shape active; a still-cached hash resolves its original handle.
        state.apply(&update(100, None, true));
        assert_eq!(state.current(), DEFAULT);
        state.apply(&update(101, None, true));
        assert_eq!(state.current(), raws[1]);

        // Re-supplying the evicted bitmap caches it again and evicts only the next oldest.
        state.apply(&update(100, Some(bitmap(4, 4)), true));
        assert!(state.is_cached(100));
        assert!(!state.is_cached(101));
        assert!(state.is_cached(102));
        assert_eq!(state.cached_len(), 64);

        // Visibility is tracked independently so a remote-initiated hide still resolves the
        // cached shape and `WM_SETCURSOR` can hide the OS cursor.
        state.apply(&update(164, None, false));
        assert!(!state.visible());
        assert_eq!(state.current(), new_raw);
        state.apply(&update(164, None, true));
        assert!(state.visible());

        // Teardown clears every cached handle and restores the default arrow.
        state.clear();
        assert_eq!(state.cached_len(), 0);
        assert_eq!(state.current(), DEFAULT);
        DESTROYED.with(|destroyed| {
            assert_eq!(destroyed.borrow().len(), 66);
            assert_eq!(destroyed.borrow()[0], raws[0]);
            assert_eq!(destroyed.borrow()[1], raws[1]);
        });
    }

    #[cfg(windows)]
    #[test]
    fn live_satellite_window_creates_flip_discard_swapchain_presents_4k_frame_and_tears_down_cleanly()
     {
        let (tx, _rx) = mpsc::channel();
        let mut mgr = SatelliteWindowManager::new(tx);
        // Keep test window hidden/non-intrusive while still creating a real Win32 HWND + real
        // DXGI_SWAP_EFFECT_FLIP_DISCARD SwapChain on the live RTX 5070 Ti GPU!
        mgr.set_show_windows(false);

        let monitors = SatelliteWindowManager::enumerate_local_monitors();
        println!(
            "enumerated {} local physical monitor(s): {:?}",
            monitors.len(),
            monitors
        );

        let spec = SatelliteDisplaySpec {
            display_id: 2,
            track_id: 1,
            track_generation: 1,
            name: "4K Test Monitor".into(),
            width: 3840,
            height: 2160,
            refresh_hz: 160,
        };
        assert_eq!(
            spec.window_title(),
            "PrismaDesk Screen #2 — 3840x2160 @ 160Hz"
        );

        mgr.open_or_update_window(spec, 0, false)
            .expect("create Win32 satellite window + DXGI FLIP_DISCARD SwapChain");
        assert_eq!(mgr.active_display_ids(), vec![2]);

        // Allocate a test 4K (3840x2160) RGBA8 frame (33,177,600 bytes) and present it cleanly.
        let (w, h) = (3840u32, 2160u32);
        let mut frame_4k = vec![0u8; (w * h * 4) as usize];
        for px in frame_4k.chunks_exact_mut(4).step_by(64) {
            px.copy_from_slice(&[32, 160, 255, 255]);
        }

        mgr.present_rgba_blocking(2, w, h, &frame_4k, 123_456)
            .expect("present 4K 3840x2160 RGBA frame on FLIP_DISCARD SwapChain");

        // Exercise 0ms hardware HCURSOR update via `CreateIconIndirect`
        mgr.update_cursor(SatelliteCursorUpdate {
            surface_id: 2,
            x: 100,
            y: 100,
            visible: true,
            shape_hash: 0xCAFE_BABE,
            shape: Some(SatelliteCursorBitmap {
                width: 16,
                height: 16,
                hotspot_x: 2,
                hotspot_y: 2,
                rgba: vec![255u8; 16 * 16 * 4],
            }),
        });

        let telem = mgr.telemetry(2).expect("SwapChain telemetry");
        println!("4K satellite window SwapChain telemetry: {telem:?}");
        assert!(telem.swap_effect_flip_discard);
        assert!(telem.frames_presented >= 1);
        assert_eq!((telem.frame_width, telem.frame_height), (3840, 2160));
        assert_eq!(telem.last_capture_pts_us, 123_456);

        // Also open a second satellite window at 640x360 fitting 1:1 inside the local monitor
        // work area to verify the zero-shader direct `CopyResource` 1:1 path (`direct_copy_1to1 == true`).
        mgr.open_or_update_window(
            SatelliteDisplaySpec {
                display_id: 3,
                track_id: 2,
                track_generation: 1,
                name: "1:1 Direct Copy Test".into(),
                width: 640,
                height: 360,
                refresh_hz: 160,
            },
            1,
            false,
        )
        .expect("create second satellite window");
        let frame_720 = vec![200u8; 640 * 360 * 4];
        mgr.present_rgba_blocking(3, 640, 360, &frame_720, 654_321)
            .expect("present 1:1 native frame");
        let telem_1to1 = mgr.telemetry(3).expect("1:1 SwapChain telemetry");
        println!("1:1 CopyResource satellite window telemetry: {telem_1to1:?}");
        assert!(telem_1to1.direct_copy_1to1);
        assert!(telem_1to1.frames_presented >= 1);
        assert_eq!(mgr.active_display_ids(), vec![2, 3]);

        mgr.close_all();
        assert!(mgr.active_display_ids().is_empty());
    }

    fn test_desc(id: u32, x: i32, y: i32, w: u32, h: u32) -> DisplayDescriptor {
        DisplayDescriptor {
            display_id: id,
            name: format!("DISPLAY{id}"),
            gpu_adapter_name: "test".into(),
            is_primary: x == 0 && y == 0,
            is_virtual_idd: id >= 100,
            is_seamless_sandbox: false,
            desktop_x: x,
            desktop_y: y,
            width: w,
            height: h,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        }
    }

    #[test]
    fn macos_monitor_rect_maps_three_retina_and_negative_monitors_to_exact_slots() {
        use crate::local_displays::LocalDisplayBounds;
        use prismadesk_proto::{ClientMonitorSpec, DisplayMappingEntry, DisplayMappingStatus};

        let left = build_macos_monitor_rect_with_pixel_origin(
            &LocalDisplayBounds {
                display_id: 2,
                origin_x: -1920.0,
                origin_y: 0.0,
                logical_width: 1920.0,
                logical_height: 1080.0,
                pixel_width: 1920,
                pixel_height: 1080,
                safe_top_inset_pt: 0.0,
                is_primary: false,
                os_monitor_index: 1,
            },
            -1920,
            0,
        );
        let center = build_macos_monitor_rect_with_pixel_origin(
            &LocalDisplayBounds {
                display_id: 1,
                origin_x: 0.0,
                origin_y: 0.0,
                logical_width: 1512.0,
                logical_height: 982.0,
                pixel_width: 3024,
                pixel_height: 1964,
                safe_top_inset_pt: 0.0,
                is_primary: true,
                os_monitor_index: 0,
            },
            0,
            0,
        );
        let right = build_macos_monitor_rect_with_pixel_origin(
            &LocalDisplayBounds {
                display_id: 3,
                origin_x: 1512.0,
                origin_y: 0.0,
                logical_width: 1920.0,
                logical_height: 1080.0,
                pixel_width: 3840,
                pixel_height: 2160,
                safe_top_inset_pt: 0.0,
                is_primary: false,
                os_monitor_index: 2,
            },
            3024,
            0,
        );
        assert_eq!(
            (center.left, center.top, center.width(), center.height()),
            (0, 0, 3024, 1964)
        );
        assert_eq!(center.os_monitor_index, Some(0));
        assert_eq!(right.left, 3024);
        assert_eq!(right.os_monitor_index, Some(2));
        assert_eq!(
            (
                center.work_left,
                center.work_top,
                center.work_width(),
                center.work_height()
            ),
            (0, 0, 1512, 982)
        );
        let monitors = vec![left, center, right];
        let displays = vec![
            test_desc(100, 3024, 0, 3840, 2160),
            test_desc(101, -1920, 0, 1920, 1080),
            test_desc(0, 0, 0, 3024, 1964),
        ];
        let report = DisplayMappingReport {
            request_id: 7,
            entries: vec![
                DisplayMappingEntry {
                    display_index: 0,
                    requested: ClientMonitorSpec {
                        display_index: 0,
                        desktop_x: 0,
                        desktop_y: 0,
                        width: 3024,
                        height: 1964,
                        refresh_hz: 120,
                        dpi_scale_percent: 200,
                        is_primary: true,
                    },
                    applied: Some(displays[2].clone()),
                    status: DisplayMappingStatus::Degraded,
                    detail: "center".into(),
                },
                DisplayMappingEntry {
                    display_index: 1,
                    requested: ClientMonitorSpec {
                        display_index: 1,
                        desktop_x: -1920,
                        desktop_y: 0,
                        width: 1920,
                        height: 1080,
                        refresh_hz: 60,
                        dpi_scale_percent: 100,
                        is_primary: false,
                    },
                    applied: Some(displays[1].clone()),
                    status: DisplayMappingStatus::Exact,
                    detail: "left".into(),
                },
                DisplayMappingEntry {
                    display_index: 2,
                    requested: ClientMonitorSpec {
                        display_index: 2,
                        desktop_x: 3024,
                        desktop_y: 0,
                        width: 3840,
                        height: 2160,
                        refresh_hz: 60,
                        dpi_scale_percent: 200,
                        is_primary: false,
                    },
                    applied: Some(displays[0].clone()),
                    status: DisplayMappingStatus::Degraded,
                    detail: "right".into(),
                },
            ],
        };
        let planned = plan_satellite_monitors(&displays, &monitors, Some(&report));
        assert_eq!(
            planned[0].device_id, 3,
            "display 100 maps to right 4K monitor"
        );
        assert_eq!(
            planned[1].device_id, 2,
            "display 101 maps to left negative monitor"
        );
        assert_eq!(
            planned[2].device_id, 1,
            "display 0 maps to center Retina monitor"
        );
    }

    #[test]
    fn macos_monitor_rect_with_notch_offsets_work_area_and_matches_slots() {
        use crate::local_displays::LocalDisplayBounds;
        use prismadesk_proto::{ClientMonitorSpec, DisplayMappingEntry, DisplayMappingStatus};

        let notched_primary = build_macos_monitor_rect_with_pixel_origin(
            &LocalDisplayBounds {
                display_id: 1,
                origin_x: 0.0,
                origin_y: 0.0,
                logical_width: 1512.0,
                logical_height: 982.0,
                pixel_width: 3024,
                pixel_height: 1890,
                safe_top_inset_pt: 37.0,
                is_primary: true,
                os_monitor_index: 0,
            },
            0,
            0,
        );
        let top_left = build_macos_monitor_rect_with_pixel_origin(
            &LocalDisplayBounds {
                display_id: 2,
                origin_x: -1216.0,
                origin_y: -1080.0,
                logical_width: 1920.0,
                logical_height: 1080.0,
                pixel_width: 1920,
                pixel_height: 1080,
                safe_top_inset_pt: 0.0,
                is_primary: false,
                os_monitor_index: 1,
            },
            -1216,
            -1080,
        );
        let top_right = build_macos_monitor_rect_with_pixel_origin(
            &LocalDisplayBounds {
                display_id: 3,
                origin_x: 704.0,
                origin_y: -1080.0,
                logical_width: 1920.0,
                logical_height: 1080.0,
                pixel_width: 1920,
                pixel_height: 1080,
                safe_top_inset_pt: 0.0,
                is_primary: false,
                os_monitor_index: 2,
            },
            704,
            -1080,
        );
        assert_eq!(notched_primary.work_top, 37);
        assert_eq!(notched_primary.work_height(), 945);
        assert_eq!(notched_primary.work_width(), 1512);
        assert_eq!(notched_primary.height(), 1890);
        assert_eq!(notched_primary.width(), 3024);

        let monitors = vec![notched_primary, top_left, top_right];
        let displays = vec![
            test_desc(223, 0, 0, 3024, 1890),
            test_desc(1, -1216, -1080, 1920, 1080),
            test_desc(224, 704, -1080, 1920, 1080),
        ];
        let report = DisplayMappingReport {
            request_id: 11,
            entries: vec![
                DisplayMappingEntry {
                    display_index: 0,
                    requested: ClientMonitorSpec {
                        display_index: 0,
                        desktop_x: 0,
                        desktop_y: 0,
                        width: 3024,
                        height: 1890,
                        refresh_hz: 120,
                        dpi_scale_percent: 200,
                        is_primary: true,
                    },
                    applied: Some(displays[0].clone()),
                    status: DisplayMappingStatus::Exact,
                    detail: "primary".into(),
                },
                DisplayMappingEntry {
                    display_index: 1,
                    requested: ClientMonitorSpec {
                        display_index: 1,
                        desktop_x: -1216,
                        desktop_y: -1080,
                        width: 1920,
                        height: 1080,
                        refresh_hz: 60,
                        dpi_scale_percent: 100,
                        is_primary: false,
                    },
                    applied: Some(displays[1].clone()),
                    status: DisplayMappingStatus::Exact,
                    detail: "top_left".into(),
                },
                DisplayMappingEntry {
                    display_index: 2,
                    requested: ClientMonitorSpec {
                        display_index: 2,
                        desktop_x: 704,
                        desktop_y: -1080,
                        width: 1920,
                        height: 1080,
                        refresh_hz: 60,
                        dpi_scale_percent: 100,
                        is_primary: false,
                    },
                    applied: Some(displays[2].clone()),
                    status: DisplayMappingStatus::Exact,
                    detail: "top_right".into(),
                },
            ],
        };
        let planned = plan_satellite_monitors(&displays, &monitors, Some(&report));
        assert_eq!(planned[0].device_id, 1);
        assert_eq!(planned[1].device_id, 2);
        assert_eq!(planned[2].device_id, 3);
    }

    #[test]
    fn viewport_backend_sync_rebind_present_fullscreen_and_close_lifecycle() {
        let (tx, _rx) = mpsc::channel();
        let mut mgr = viewport_backend::ViewportInnerManager::new(tx);
        let monitors = vec![
            LocalMonitorRect {
                device_id: 1,
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
                work_left: 0,
                work_top: 0,
                work_right: 1920,
                work_bottom: 1080,
                is_primary: true,
                os_monitor_index: Some(0),
            },
            LocalMonitorRect {
                device_id: 2,
                left: 1920,
                top: 0,
                right: 3840,
                bottom: 1080,
                work_left: 1920,
                work_top: 0,
                work_right: 3840,
                work_bottom: 1080,
                is_primary: false,
                os_monitor_index: Some(1),
            },
            LocalMonitorRect {
                device_id: 3,
                left: -1920,
                top: 0,
                right: 0,
                bottom: 1080,
                work_left: -1920,
                work_top: 0,
                work_right: 0,
                work_bottom: 1080,
                is_primary: false,
                os_monitor_index: Some(2),
            },
        ];
        mgr.set_monitors_override(monitors);
        let displays = vec![
            test_desc(0, 0, 0, 1920, 1080),
            test_desc(100, 1920, 0, 1920, 1080),
            test_desc(101, -1920, 0, 1920, 1080),
        ];
        mgr.sync_topology(&displays, None, |id| ((id % 10 + 1) as u16, 1), false)
            .expect("create 3 viewport windows");
        assert_eq!(mgr.active_display_ids(), vec![0, 100, 101]);
        assert_eq!(mgr.viewport_windows().len(), 3);
        let gen_before = mgr.window_generation(0).unwrap();
        let lc_before = mgr.window_lifecycle(0).unwrap();

        // Rebind track generation rotates generation while preserving lifecycle.
        mgr.sync_topology(&displays, None, |id| ((id % 10 + 1) as u16, 2), false)
            .expect("rebind track generation");
        let gen_after = mgr.window_generation(0).unwrap();
        assert_ne!(gen_after, gen_before);
        assert_eq!(mgr.window_lifecycle(0).unwrap(), lc_before);

        // Stale generation present is ignored; current generation updates telemetry.
        mgr.record_viewport_present(0, gen_before, 1920, 1080, 1920, 1080, 99);
        assert_eq!(mgr.telemetry(0).unwrap().frames_presented, 0);
        mgr.record_viewport_present(0, gen_after, 1920, 1080, 1920, 1080, 500);
        let telem = mgr.telemetry(0).unwrap();
        assert_eq!(telem.frames_presented, 1);
        assert!(telem.direct_copy_1to1);
        assert_eq!(telem.last_capture_pts_us, 500);

        mgr.toggle_fullscreen(0);
        assert_eq!(
            mgr.take_pending_fullscreen_action(0),
            Some(viewport_backend::ViewportFullscreenAction::EnterOnMonitor(
                Some(0)
            ))
        );
        assert_eq!(mgr.take_pending_fullscreen_action(0), None);
        assert!(mgr.telemetry(0).unwrap().fullscreen);
        mgr.set_window_fullscreen_state(0, false);
        assert!(!mgr.telemetry(0).unwrap().fullscreen);

        mgr.close_window(100);
        assert_eq!(mgr.active_display_ids(), vec![0, 101]);
        mgr.close_all();
        assert!(mgr.active_display_ids().is_empty());
    }

    #[test]
    fn viewport_backend_preserves_window_when_same_monitor_and_replaces_on_monitor_move() {
        let (tx, _rx) = mpsc::channel();
        let mut mgr = viewport_backend::ViewportInnerManager::new(tx);
        let mon_a = LocalMonitorRect {
            device_id: 11,
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
            work_left: 0,
            work_top: 0,
            work_right: 1920,
            work_bottom: 1080,
            is_primary: true,
            os_monitor_index: Some(0),
        };
        let mon_b = LocalMonitorRect {
            left: 1920,
            right: 3840,
            work_left: 1920,
            work_right: 3840,
            ..mon_a
        };
        let displays = vec![test_desc(0, 0, 0, 1920, 1080)];
        mgr.set_monitors_override(vec![mon_a]);
        mgr.sync_topology(&displays, None, |_| (1, 1), false)
            .expect("initial window");
        let lc1 = mgr.window_lifecycle(0).unwrap();

        mgr.sync_topology(&displays, None, |_| (1, 1), false)
            .expect("reuse same monitor");
        assert_eq!(mgr.window_lifecycle(0).unwrap(), lc1);

        mgr.set_monitors_override(vec![mon_b]);
        mgr.sync_topology(&displays, None, |_| (1, 1), false)
            .expect("replace on moved monitor");
        assert_ne!(mgr.window_lifecycle(0).unwrap(), lc1);
        assert_eq!(mgr.viewport_windows()[0].monitor.work_left, 1920);
    }

    #[test]
    fn viewport_backend_excludes_root_monitor_without_report_and_keeps_single_display() {
        let mon = |id: u64, x: i32, w: u32, h: u32, primary: bool| LocalMonitorRect {
            device_id: id,
            left: x,
            top: 0,
            right: x + w as i32,
            bottom: h as i32,
            work_left: x,
            work_top: 0,
            work_right: x + w as i32,
            work_bottom: h as i32,
            is_primary: primary,
            os_monitor_index: Some(id as usize),
        };

        // Dual monitor: [Primary(1), Secondary(2)] with no DisplayMappingReport.
        let (tx, _rx) = mpsc::channel();
        let mut dual = viewport_backend::ViewportInnerManager::new(tx);
        dual.set_monitors_override(vec![mon(1, 0, 1920, 1080, true), mon(2, 1920, 2560, 1440, false)]);
        dual.set_excluded_monitor_device_id(Some(1));
        dual.sync_topology(&[test_desc(100, 1920, 0, 2560, 1440)], None, |_| (1, 1), false)
            .expect("dual secondary sync");
        let dual_wins = dual.viewport_windows();
        assert_eq!(dual_wins.len(), 1);
        assert_eq!(dual_wins[0].monitor.device_id, 2);

        // Triple monitor: [Left(1), CenterPrimary(2), Right(3)] with no DisplayMappingReport.
        let (tx3, _rx3) = mpsc::channel();
        let mut triple = viewport_backend::ViewportInnerManager::new(tx3);
        triple.set_monitors_override(vec![
            mon(1, -1920, 1920, 1080, false),
            mon(2, 0, 3024, 1964, true),
            mon(3, 3024, 2560, 1440, false),
        ]);
        triple.set_excluded_monitor_device_id(Some(2));
        triple
            .sync_topology(
                &[
                    test_desc(10, -1920, 0, 1920, 1080),
                    test_desc(30, 3024, 0, 2560, 1440),
                ],
                None,
                |did| (did as u16, 1),
                false,
            )
            .expect("triple secondary sync");
        let triple_wins = triple.viewport_windows();
        assert_eq!(triple_wins.len(), 2);
        let mon_for = |did: u32| {
            triple_wins
                .iter()
                .find(|w| w.display_id == did)
                .expect("window present")
                .monitor
                .device_id
        };
        assert_eq!(mon_for(10), 1);
        assert_eq!(mon_for(30), 3);

        // Single monitor: excluding the only monitor safely falls back instead of returning empty.
        let (tx1, _rx1) = mpsc::channel();
        let mut single = viewport_backend::ViewportInnerManager::new(tx1);
        single.set_monitors_override(vec![mon(1, 0, 1920, 1080, true)]);
        single.set_excluded_monitor_device_id(Some(1));
        single
            .sync_topology(&[test_desc(100, 0, 0, 1920, 1080)], None, |_| (1, 1), false)
            .expect("single monitor fallback");
        let single_wins = single.viewport_windows();
        assert_eq!(single_wins.len(), 1);
        assert_eq!(single_wins[0].monitor.device_id, 1);
    }

    #[test]
    fn buttons_from_mask_expands_all_held_buttons_in_deterministic_order() {
        use prismadesk_proto::MouseButton;

        assert!(buttons_from_mask(0).is_empty());
        assert_eq!(buttons_from_mask(1 << 0), vec![MouseButton::Left]);
        assert_eq!(
            buttons_from_mask((1 << 0) | (1 << 1) | (1 << 3)),
            vec![MouseButton::Left, MouseButton::Right, MouseButton::Back]
        );
        assert_eq!(
            buttons_from_mask(0b1_1111),
            vec![
                MouseButton::Left,
                MouseButton::Right,
                MouseButton::Middle,
                MouseButton::Back,
                MouseButton::Forward,
            ]
        );
    }

    #[test]
    fn native_satellite_drag_target_resolves_across_negative_three_screen_layout() {
        let mut siblings = BTreeMap::new();
        siblings.insert(
            0,
            SatelliteScreenRect {
                surface_id: 0,
                left: -2432,
                top: -2160,
                right: 1408,
                bottom: 0,
            },
        );
        siblings.insert(
            111,
            SatelliteScreenRect {
                surface_id: 111,
                left: 0,
                top: 0,
                right: 3024,
                bottom: 1964,
            },
        );
        siblings.insert(
            112,
            SatelliteScreenRect {
                surface_id: 112,
                left: 1408,
                top: -2160,
                right: 5248,
                bottom: 0,
            },
        );

        let (sid, nx, ny) =
            resolve_native_satellite_drag_target(3328, -1080, 0, &siblings).unwrap();
        assert_eq!(sid, 112);
        assert!((nx - 0.5).abs() < 1e-4);
        assert!((ny - 0.5).abs() < 1e-4);

        let (sid, nx, ny) =
            resolve_native_satellite_drag_target(-512, -1080, 112, &siblings).unwrap();
        assert_eq!(sid, 0);
        assert!((nx - 0.5).abs() < 1e-4);
        assert!((ny - 0.5).abs() < 1e-4);

        let (sid, _, _) = resolve_native_satellite_drag_target(1500, 500, 0, &siblings).unwrap();
        assert_eq!(sid, 111);

        // Outside all screens snaps to the nearest screen edge and clamps coordinates.
        let (sid, nx, ny) = resolve_native_satellite_drag_target(5400, -1080, 0, &siblings).unwrap();
        assert_eq!(sid, 112);
        assert_eq!(nx, 1.0);
        assert!((ny - 0.5).abs() < 1e-4);
    }
}
