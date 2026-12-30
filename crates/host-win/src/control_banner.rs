//! Topmost "remote control in progress" indicator banner on the controlled desktop.
//!
//! When at least one remote-control session has passed authentication, the host shows a
//! click-through, non-activating tool window at the top-center of the primary monitor reading
//! "PrismaDesk 正在被远程控制" together with the peer label (or the merged session count). This is
//! the anti-silent-control safeguard: a local user sitting at the machine can always see that
//! the desktop is under remote control.
//!
//! Architecture:
//! - [`BannerState`] is the pure, platform-independent state: the set of active authenticated
//!   sessions (`session_id -> peer label`) and the text/visibility derived from it.
//! - [`show_control_banner`] / [`hide_control_banner`] and [`ControlBannerGuard`] form the
//!   thread-safe, idempotent management layer. The guard removes its session entry on drop, so
//!   every session-loop exit path (normal close, rejected authentication, preemption, task abort)
//!   releases its banner reference.
//! - On Windows, a dedicated `prisma-control-banner` thread owns a `WS_POPUP` window, paints it
//!   with GDI in `WM_PAINT` and runs its own message loop. The window carries `WS_EX_TOPMOST |
//!   WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT`: it never takes
//!   focus and lets mouse input pass through to the desktop underneath. Window creation or paint
//!   failures degrade quietly (the banner is simply not shown) and never panic, including on a
//!   non-interactive desktop (Session 0) where `CreateWindowExW` fails.
//! - The banner is informational only. It has no click-to-disconnect control: it is intentionally
//!   click-through so it cannot interfere with remote or local input.
//!
//! The banner is only shown for authenticated sessions; callers must not invoke
//! [`show_control_banner`] before authentication succeeds. Native banner window creation is
//! disabled by default so remote-controlled sessions never overlay a red bar on the desktop or
//! captured stream; unit tests never create real windows (`cfg!(test)` disables the worker), and
//! users who explicitly want the local indicator can set `PRISMADESK_ENABLE_CONTROL_BANNER=1`
//! (unless `PRISMADESK_DISABLE_CONTROL_BANNER=1` is also set). When created, the window marks
//! itself `WDA_EXCLUDEFROMCAPTURE` so it never leaks into captured frames.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use parking_lot::Mutex;

/// Banner title prefix; the generated text always starts with this phrase.
const BANNER_TITLE: &str = "PrismaDesk 正在被远程控制";
/// Maximum number of characters kept from a peer label shown in the banner.
const MAX_PEER_LABEL_CHARS: usize = 48;
/// Maximum number of peer labels enumerated when several sessions are active.
const MAX_LISTED_PEERS: usize = 3;

/// Normalises a peer label for display: control characters become spaces, whitespace runs
/// collapse to one space, surrounding whitespace is trimmed, and the result is capped at
/// [`MAX_PEER_LABEL_CHARS`] characters.
fn normalize_peer_label(peer: &str) -> String {
    peer.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_PEER_LABEL_CHARS)
        .collect::<String>()
        .trim()
        .to_string()
}

/// One active authenticated session in the banner state.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BannerEntry {
    /// Normalised peer label shown in the banner.
    peer: String,
    /// Number of live `show` references (guards); the session stays visible while this is > 0.
    guards: u32,
}

/// Pure state of the control banner: the active authenticated sessions and their peer labels.
///
/// Keyed by session id (ordered) so repeated `show` calls for the same session are idempotent and
/// the merged text is deterministic regardless of thread interleaving. Each `show` takes one
/// reference and each `hide` releases one, so dropping one of several guards for the same session
/// never hides a session that is still held by another guard.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct BannerState {
    /// Active authenticated sessions: `session_id -> peer label + guard reference count`.
    sessions: BTreeMap<u64, BannerEntry>,
}

impl BannerState {
    /// Creates an empty state (banner hidden).
    fn new() -> Self {
        Self::default()
    }

    /// Adds or updates the peer label of `session_id`; never counts the same session twice.
    ///
    /// Each call acquires one guard reference for the session.
    fn show(&mut self, session_id: u64, peer: &str) {
        let label = normalize_peer_label(peer);
        match self.sessions.get_mut(&session_id) {
            Some(entry) => {
                entry.peer = label;
                entry.guards = entry.guards.saturating_add(1);
            }
            None => {
                self.sessions.insert(
                    session_id,
                    BannerEntry {
                        peer: label,
                        guards: 1,
                    },
                );
            }
        }
    }

    /// Releases one guard reference for `session_id`; returns whether the session entry was
    /// removed (the last reference was released). Unknown sessions return `false`.
    fn hide(&mut self, session_id: u64) -> bool {
        let Some(entry) = self.sessions.get_mut(&session_id) else {
            return false;
        };
        if entry.guards > 1 {
            entry.guards -= 1;
            return false;
        }
        self.sessions.remove(&session_id);
        true
    }

    /// Whether at least one authenticated session is active (the banner should be visible).
    fn is_visible(&self) -> bool {
        !self.sessions.is_empty()
    }

    /// Number of active authenticated sessions represented in the banner.
    fn session_count(&self) -> usize {
        self.sessions.len()
    }

    /// Builds the banner text, or `None` when no session is active.
    ///
    /// Single session: `PrismaDesk 正在被远程控制 · peer-a`. Several sessions merge into one
    /// banner that shows the session count and up to [`MAX_LISTED_PEERS`] peer labels:
    /// `PrismaDesk 正在被远程控制 · 2 个会话：peer-a、peer-b`. Sessions without a usable peer label
    /// fall back to `会话 #<id>`.
    fn text(&self) -> Option<String> {
        let count = self.session_count();
        if count == 0 {
            return None;
        }
        let labels: Vec<String> = self
            .sessions
            .iter()
            .map(|(session_id, entry)| {
                if entry.peer.is_empty() {
                    format!("会话 #{session_id}")
                } else {
                    entry.peer.clone()
                }
            })
            .collect();
        if count == 1 {
            return Some(format!("{BANNER_TITLE} · {}", labels[0]));
        }
        let listed = labels
            .iter()
            .take(MAX_LISTED_PEERS)
            .cloned()
            .collect::<Vec<_>>()
            .join("、");
        if count > MAX_LISTED_PEERS {
            Some(format!("{BANNER_TITLE} · {count} 个会话：{listed} 等"))
        } else {
            Some(format!("{BANNER_TITLE} · {count} 个会话：{listed}"))
        }
    }
}

/// RAII guard returned by [`show_control_banner`]; dropping it removes the session from the banner
/// (and hides the window once the last session is gone).
#[derive(Debug)]
#[must_use = "dropping the guard immediately removes this session from the banner"]
pub struct ControlBannerGuard {
    /// Wire session id this guard keeps registered while alive.
    session_id: u64,
}

impl ControlBannerGuard {
    /// Returns the session id this guard keeps visible in the banner.
    pub fn session_id(&self) -> u64 {
        self.session_id
    }
}

impl Drop for ControlBannerGuard {
    fn drop(&mut self) {
        hide_control_banner(self.session_id);
    }
}

/// Global banner manager: pure session state plus (on Windows) the native worker thread.
struct BannerManager {
    /// Active authenticated sessions and derived text.
    state: BannerState,
    /// Native window worker while the banner is visible; `None` when hidden or unavailable.
    #[cfg(windows)]
    worker: Option<platform::BannerWorker>,
}

impl BannerManager {
    /// Creates an empty manager (banner hidden, no worker thread).
    fn new() -> Self {
        Self {
            state: BannerState::new(),
            #[cfg(windows)]
            worker: None,
        }
    }

    /// Reconciles the native window with `self.state` after a state change.
    fn sync(&mut self, text_changed: bool) {
        #[cfg(windows)]
        {
            self.sync_native(text_changed);
        }
        #[cfg(not(windows))]
        {
            let _ = text_changed;
        }
    }

    /// Windows side of [`Self::sync`]: starts the worker on first visibility, updates its text,
    /// or shuts it down (hiding and destroying the window) when the last session ends.
    #[cfg(windows)]
    fn sync_native(&mut self, text_changed: bool) {
        match self.state.text() {
            Some(text) => {
                if let Some(worker) = self.worker.as_ref() {
                    if text_changed {
                        worker.update_text(text);
                    }
                } else if window_creation_enabled() {
                    self.worker = platform::BannerWorker::spawn(text);
                }
            }
            None => {
                if let Some(mut worker) = self.worker.take() {
                    worker.shutdown();
                }
            }
        }
    }
}

/// Process-wide banner manager guarded by a short-lived mutex.
static BANNER_MANAGER: LazyLock<Mutex<BannerManager>> =
    LazyLock::new(|| Mutex::new(BannerManager::new()));

/// Returns whether an environment flag string enables an opt-in or opt-out switch.
#[cfg(any(windows, test))]
fn is_truthy_env_flag(value: Option<&str>) -> bool {
    value
        .map(str::trim)
        .is_some_and(|trimmed| trimmed == "1" || trimmed.eq_ignore_ascii_case("true"))
}

/// Evaluates whether the native control banner window is opted in.
///
/// The banner window defaults to disabled; it is created only when
/// `PRISMADESK_ENABLE_CONTROL_BANNER` is truthy (`1`/`true`, case-insensitive) and
/// `PRISMADESK_DISABLE_CONTROL_BANNER` is not truthy.
#[cfg(any(windows, test))]
fn parse_banner_window_opt_in(enable: Option<&str>, disable: Option<&str>) -> bool {
    if is_truthy_env_flag(disable) {
        return false;
    }
    is_truthy_env_flag(enable)
}

/// Returns whether the native banner window may be created.
///
/// Disabled by default (and always disabled in unit tests) so remote-controlled desktops stay
/// free of the top red bar. Users may explicitly opt in with `PRISMADESK_ENABLE_CONTROL_BANNER=1`
/// or `true`; `PRISMADESK_DISABLE_CONTROL_BANNER=1` or `true` always takes precedence.
#[cfg(windows)]
fn window_creation_enabled() -> bool {
    if cfg!(test) {
        return false;
    }
    let enable = std::env::var_os("PRISMADESK_ENABLE_CONTROL_BANNER")
        .map(|value| value.to_string_lossy().into_owned());
    let disable = std::env::var_os("PRISMADESK_DISABLE_CONTROL_BANNER")
        .map(|value| value.to_string_lossy().into_owned());
    parse_banner_window_opt_in(enable.as_deref(), disable.as_deref())
}

/// Shows (or updates) the anti-silent-control banner for an authenticated session.
///
/// `session_id` is the idempotent key: repeated calls with the same id update the peer label
/// without increasing the session count. Multiple concurrent sessions merge into one banner that
/// displays the session count and peer labels. The returned [`ControlBannerGuard`] removes this
/// session when dropped; dropping the last guard hides the banner and shuts down the worker
/// thread. Safe to call from any thread; the session loop is never blocked on window creation.
pub fn show_control_banner(session_id: u64, peer: &str) -> ControlBannerGuard {
    let guard = ControlBannerGuard { session_id };
    let mut manager = BANNER_MANAGER.lock();
    let previous = manager.state.text();
    manager.state.show(session_id, peer);
    let desired = manager.state.text();
    manager.sync(previous != desired);
    guard
}

/// Removes `session_id` from the banner state. Idempotent: hiding an unknown or already hidden
/// session is a no-op. When the last session is removed the banner is hidden and the worker
/// thread destroys its window and exits.
pub fn hide_control_banner(session_id: u64) {
    let mut manager = BANNER_MANAGER.lock();
    if !manager.state.is_visible() {
        return;
    }
    let previous = manager.state.text();
    if !manager.state.hide(session_id) {
        return;
    }
    let desired = manager.state.text();
    manager.sync(previous != desired);
}

#[cfg(windows)]
mod platform {
    //! Windows worker thread that owns the banner window, its GDI paint loop and its message
    //! loop. The manager communicates with it through a small mutex-guarded shared block and
    //! `PostThreadMessageW` wake-ups.

    use std::sync::{Arc, Once, mpsc};
    use std::thread::JoinHandle;
    use std::time::Duration;

    use parking_lot::Mutex;
    use tracing::debug;
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush,
        DEFAULT_CHARSET, DEFAULT_PITCH, DT_CALCRECT, DT_CENTER, DT_END_ELLIPSIS, DT_NOPREFIX,
        DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW, EndPaint, FF_DONTCARE, FW_SEMIBOLD,
        FillRect, GetDC, GetMonitorInfoW, HFONT, HGDIOBJ, InvalidateRect, MONITOR_DEFAULTTOPRIMARY,
        MONITORINFO, MonitorFromPoint, OUT_DEFAULT_PRECIS, PAINTSTRUCT, ReleaseDC, SelectObject,
        SetBkMode, SetTextColor, TRANSPARENT, UpdateWindow,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForSystem, SetThreadDpiAwarenessContext,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
        GetClientRect, GetMessageW, GetSystemMetrics, HWND_TOPMOST, IsWindow, LWA_ALPHA, MSG,
        PostThreadMessageW, RegisterClassExW, SM_CXSCREEN, SW_HIDE, SW_SHOWNOACTIVATE,
        SWP_NOACTIVATE, SWP_SHOWWINDOW, SetLayeredWindowAttributes, SetWindowDisplayAffinity,
        SetWindowPos, ShowWindow, TranslateMessage, WINDOW_DISPLAY_AFFINITY, WM_APP, WM_DESTROY,
        WM_ERASEBKGND, WM_PAINT, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };
    use windows::core::PCWSTR;

    use super::BANNER_TITLE;

    /// Private thread message posted by the manager to wake the worker loop.
    const WM_BANNER_WAKE: u32 = WM_APP + 0x71;
    /// Opacity of the layered banner window (0..=255); slightly translucent so it reads as an
    /// overlay while keeping the text crisp.
    const BANNER_ALPHA: u8 = 230;
    /// Base banner height at 96 DPI, in pixels.
    const BASE_BANNER_HEIGHT: i32 = 40;
    /// Base font character height at 96 DPI, in pixels (negative = character height).
    const BASE_FONT_HEIGHT: i32 = 16;
    /// Base horizontal text padding at 96 DPI, in pixels.
    const BASE_H_PADDING: i32 = 24;
    /// Base vertical text padding at 96 DPI, in pixels.
    const BASE_V_PADDING: i32 = 6;
    /// Base top margin below the primary monitor's top edge at 96 DPI, in pixels.
    const BASE_TOP_MARGIN: i32 = 12;
    /// Base minimum banner width at 96 DPI, in pixels.
    const BASE_MIN_WIDTH: i32 = 280;
    /// Base gap kept from the monitor's left/right edges at 96 DPI, in pixels.
    const BASE_SCREEN_MARGIN: i32 = 24;
    /// Banner background fill: RGB(0xB9, 0x1C, 0x1C) encoded as COLORREF (0x00BBGGRR).
    const BANNER_BG_COLORREF: COLORREF = COLORREF(0x001C_1CB9);
    /// Banner text color (white).
    const BANNER_TEXT_COLORREF: COLORREF = COLORREF(0x00FF_FFFF);

    /// NUL-terminated UTF-16 window class name `PrismaControlBanner`.
    const BANNER_CLASS_NAME: &[u16] = &[
        b'P' as u16,
        b'r' as u16,
        b'i' as u16,
        b's' as u16,
        b'm' as u16,
        b'a' as u16,
        b'C' as u16,
        b'o' as u16,
        b'n' as u16,
        b't' as u16,
        b'r' as u16,
        b'o' as u16,
        b'l' as u16,
        b'B' as u16,
        b'a' as u16,
        b'n' as u16,
        b'n' as u16,
        b'e' as u16,
        b'r' as u16,
        0,
    ];
    /// NUL-terminated UTF-16 font face `Microsoft YaHei UI` (falls back to the system font if
    /// the face is unavailable).
    const BANNER_FONT_FACE: &[u16] = &[
        b'M' as u16,
        b'i' as u16,
        b'c' as u16,
        b'r' as u16,
        b'o' as u16,
        b's' as u16,
        b'o' as u16,
        b'f' as u16,
        b't' as u16,
        b' ' as u16,
        b'Y' as u16,
        b'a' as u16,
        b'H' as u16,
        b'e' as u16,
        b'i' as u16,
        b' ' as u16,
        b'U' as u16,
        b'I' as u16,
        0,
    ];

    /// Ensures the banner window class is registered at most once per process.
    static REGISTER_CLASS_ONCE: Once = Once::new();

    /// Per-window paint state; only the single banner window owned by the worker thread uses it.
    struct WindowState {
        /// Window handle this state belongs to; guards against stale windows.
        hwnd: HWND,
        /// Banner font, or `None` when `CreateFontW` failed (paint falls back to the default).
        font: Option<HFONT>,
        /// Text currently displayed.
        text: String,
        /// DPI used for padding/font scaling.
        dpi: u32,
    }

    // SAFETY: `WindowState` only holds plain Win32 handle values (HWND/HFONT) that are read and
    // used exclusively by the single banner worker thread that created them. The mutex provides
    // Sync for the process-wide slot; handles never cross threads while live.
    unsafe impl Send for WindowState {}

    /// The single live banner window's paint state, guarded by a short-lived mutex.
    static WINDOW_STATE: Mutex<Option<WindowState>> = Mutex::new(None);

    /// Desired state shared between the manager and the worker thread.
    struct BannerShared {
        /// Latest text to draw, or `None` before the first update.
        text: Option<String>,
        /// Set once by the manager during shutdown; the worker exits when it observes this.
        stop: bool,
        /// Win32 thread id of the worker, published after its message queue exists (`0` before).
        thread_id: u32,
    }

    /// Handle to the dedicated banner worker thread.
    pub(super) struct BannerWorker {
        /// State shared with the worker thread.
        shared: Arc<Mutex<BannerShared>>,
        /// Disconnected by the worker thread on exit, used as a bounded join barrier.
        exit_rx: mpsc::Receiver<()>,
        /// Join handle while the worker thread is running.
        join: Option<JoinHandle<()>>,
    }

    impl BannerWorker {
        /// Spawns the `prisma-control-banner` thread without waiting for window creation.
        ///
        /// Returns `None` if the OS thread cannot be created; the banner then quietly stays
        /// hidden. Window creation itself happens on the worker thread and fails quietly there.
        pub(super) fn spawn(text: String) -> Option<Self> {
            let shared = Arc::new(Mutex::new(BannerShared {
                text: Some(text),
                stop: false,
                thread_id: 0,
            }));
            // Dropping `exit_tx` when the worker closure ends disconnects `exit_rx`.
            let (exit_tx, exit_rx) = mpsc::sync_channel::<()>(1);
            let shared_bg = Arc::clone(&shared);
            let join = std::thread::Builder::new()
                .name("prisma-control-banner".into())
                .spawn(move || {
                    let _exit_guard = exit_tx;
                    worker_thread_main(&shared_bg);
                })
                .map_err(|err| debug!("control banner thread spawn failed: {err}"))
                .ok()?;
            Some(Self {
                shared,
                exit_rx,
                join: Some(join),
            })
        }

        /// Publishes new banner text and wakes the worker loop. A no-op after shutdown began.
        pub(super) fn update_text(&self, text: String) {
            let thread_id = {
                let mut shared = self.shared.lock();
                if shared.stop {
                    return;
                }
                shared.text = Some(text);
                shared.thread_id
            };
            if thread_id != 0 {
                post_wake(thread_id);
            }
        }

        /// Asks the worker to destroy its window and exit, waiting at most 500 ms for it.
        ///
        /// Safe to call more than once; the join handle is taken on the first call. If the worker
        /// does not acknowledge within the timeout the thread is detached so the host session
        /// loop can never be blocked by a stuck window thread.
        pub(super) fn shutdown(&mut self) {
            let thread_id = {
                let mut shared = self.shared.lock();
                shared.stop = true;
                shared.thread_id
            };
            if thread_id != 0 {
                post_wake(thread_id);
            }
            match self.exit_rx.recv_timeout(Duration::from_millis(500)) {
                // The worker never sends; channel disconnect (or a stray value) means it ended.
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if let Some(join) = self.join.take() {
                        let _ = join.join();
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    debug!("control banner worker did not exit within 500 ms; detaching thread");
                    let _ = self.join.take();
                }
            }
        }
    }

    impl Drop for BannerWorker {
        fn drop(&mut self) {
            if self.join.is_some() {
                self.shutdown();
            }
        }
    }

    /// Posts `WM_BANNER_WAKE` to the worker thread; a failed post is harmless.
    fn post_wake(thread_id: u32) {
        // SAFETY: Posting a thread message has no pointer preconditions. `thread_id` is
        // published by the worker only after its message queue exists (CreateWindowExW), and
        // the worker only detaches after shutdown has been requested under the shared mutex.
        unsafe {
            let _ = PostThreadMessageW(thread_id, WM_BANNER_WAKE, WPARAM(0), LPARAM(0));
        }
    }

    /// Scales a 96-DPI base length to `dpi`.
    fn scale_px(base: i32, dpi: u32) -> i32 {
        ((i64::from(base) * i64::from(dpi)) / 96) as i32
    }

    /// Returns the primary monitor's DPI clamped to a sane range (`96` when unavailable).
    fn current_dpi() -> u32 {
        // SAFETY: `GetDpiForSystem` takes no pointers and returns 0 when unavailable.
        let dpi = unsafe { GetDpiForSystem() };
        if dpi == 0 { 96 } else { dpi.clamp(96, 480) }
    }

    /// Returns `(left, top, width)` of the primary monitor in physical pixels, falling back to
    /// the primary screen metrics if monitor enumeration fails.
    fn primary_monitor_rect() -> (i32, i32, i32) {
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: MonitorFromPoint takes a plain POINT and flag; the returned handle is only used
        // for the immediate GetMonitorInfoW call with a properly sized MONITORINFO.
        let hmon = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
        let ok = unsafe { GetMonitorInfoW(hmon, &mut info) }.as_bool();
        if ok {
            let width = (info.rcMonitor.right - info.rcMonitor.left).max(1);
            (info.rcMonitor.left, info.rcMonitor.top, width)
        } else {
            // SAFETY: GetSystemMetrics takes a plain index and returns 0 on failure.
            (0, 0, unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(1))
        }
    }

    /// Creates the scaled banner font; returns `None` when GDI refuses the request.
    fn create_banner_font(dpi: u32) -> Option<HFONT> {
        let height = scale_px(BASE_FONT_HEIGHT, dpi).max(1);
        // SAFETY: All arguments are plain values or a pointer to a static NUL-terminated UTF-16
        // string; the returned handle is owned by the caller and deleted on cleanup.
        let font = unsafe {
            CreateFontW(
                -height,
                0,
                0,
                0,
                FW_SEMIBOLD.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
                PCWSTR(BANNER_FONT_FACE.as_ptr()),
            )
        };
        if font.0.is_null() { None } else { Some(font) }
    }

    /// Measures the text with `DrawTextW(DT_CALCRECT)` and returns `(width, height)` of the
    /// banner box, clamped to the primary monitor width.
    fn measure_banner_box(
        text: &str,
        font: Option<HFONT>,
        dpi: u32,
        monitor_width: i32,
    ) -> (i32, i32) {
        let hpad = scale_px(BASE_H_PADDING, dpi);
        let vpad = scale_px(BASE_V_PADDING, dpi);
        let mut text_width = 0i32;
        let mut text_height = 0i32;
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        // SAFETY: GetDC(None) returns the screen DC, which is released with ReleaseDC before
        // returning; the font is only selected for the duration of the measurement.
        let hdc = unsafe { GetDC(None) };
        if !hdc.is_invalid() {
            let mut rc = RECT::default();
            let previous = match font {
                // SAFETY: `hdc` is a valid DC and `font` is a live HFONT owned by the window state.
                Some(font) => unsafe { SelectObject(hdc, HGDIOBJ(font.0)) },
                None => HGDIOBJ(std::ptr::null_mut()),
            };
            // SAFETY: `wide` is a valid mutable UTF-16 buffer and `rc` is a valid out pointer.
            unsafe {
                DrawTextW(
                    hdc,
                    &mut wide,
                    &mut rc,
                    DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
                );
            }
            if font.is_some() && !previous.is_invalid() {
                // SAFETY: Restores the previous object of the same DC.
                unsafe {
                    let _ = SelectObject(hdc, previous);
                }
            }
            text_width = rc.right - rc.left;
            text_height = rc.bottom - rc.top;
            // SAFETY: Releases the screen DC acquired above on the same thread.
            unsafe {
                let _ = ReleaseDC(None, hdc);
            }
        }
        let scaled_height = scale_px(BASE_BANNER_HEIGHT, dpi);
        let height = (text_height + 2 * vpad).max(scaled_height).max(1);
        let screen_margin = scale_px(BASE_SCREEN_MARGIN, dpi);
        let max_width = (monitor_width - 2 * screen_margin).max(1);
        let min_width = scale_px(BASE_MIN_WIDTH, dpi).min(max_width);
        let width = (text_width + 2 * hpad).clamp(min_width, max_width);
        (width, height)
    }

    /// Registers the banner window class once per process.
    fn ensure_banner_window_class() {
        REGISTER_CLASS_ONCE.call_once(|| {
            // SAFETY: GetModuleHandleW(None) returns the current module handle or null (mapped to
            // a default handle); the WNDCLASSEXW only references static data and plain values.
            unsafe {
                let hinstance = GetModuleHandleW(None).unwrap_or_default();
                let wc = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    style: CS_HREDRAW | CS_VREDRAW,
                    lpfnWndProc: Some(banner_wnd_proc),
                    hInstance: hinstance.into(),
                    lpszClassName: PCWSTR(BANNER_CLASS_NAME.as_ptr()),
                    ..Default::default()
                };
                let _ = RegisterClassExW(&wc);
            }
        });
    }

    /// Entry point of the `prisma-control-banner` worker thread.
    ///
    /// Creates the layered popup window on the primary monitor's top-center, shows it without
    /// activating, pumps messages until asked to stop, then destroys the window and exits. Any
    /// failure returns quietly, leaving no window behind.
    fn worker_thread_main(shared: &Arc<Mutex<BannerShared>>) {
        // SAFETY: Only changes the calling (worker) thread's DPI awareness for the banner's
        // lifetime; the context constant is defined by the OS.
        unsafe {
            let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        ensure_banner_window_class();

        let dpi = current_dpi();
        let (monitor_left, monitor_top, monitor_width) = primary_monitor_rect();
        let initial_text = shared
            .lock()
            .text
            .clone()
            .unwrap_or_else(|| BANNER_TITLE.to_string());
        let font = create_banner_font(dpi);
        let (width, height) = measure_banner_box(&initial_text, font, dpi, monitor_width);
        let x = monitor_left + (monitor_width - width) / 2;
        let y = monitor_top + scale_px(BASE_TOP_MARGIN, dpi);
        // SAFETY: GetModuleHandleW(None) returns the current module handle or null.
        let hinstance = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let ex_style =
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT;
        // SAFETY: All window parameters are plain values or static strings; the class was
        // registered on this thread above. CreateWindowExW fails cleanly (no window) on a
        // non-interactive desktop (Session 0) or when class registration failed.
        let hwnd = match unsafe {
            CreateWindowExW(
                ex_style,
                PCWSTR(BANNER_CLASS_NAME.as_ptr()),
                PCWSTR(BANNER_CLASS_NAME.as_ptr()),
                WS_POPUP,
                x,
                y,
                width,
                height,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
        } {
            Ok(hwnd) if !hwnd.0.is_null() => hwnd,
            Ok(_) => {
                debug!("control banner CreateWindowExW returned a null window; not showing banner");
                delete_font(font);
                return;
            }
            Err(err) => {
                debug!(%err, "control banner CreateWindowExW failed; not showing banner");
                delete_font(font);
                return;
            }
        };

        // Publish the window's paint state before showing it so the first WM_PAINT draws.
        {
            let mut slot = WINDOW_STATE.lock();
            *slot = Some(WindowState {
                hwnd,
                font,
                text: initial_text.clone(),
                dpi,
            });
        }

        // Publish the thread id and observe an early shutdown request atomically with it: either
        // the manager sees the id (and posts a wake) or we see `stop` here.
        // SAFETY: GetCurrentThreadId takes no arguments and always succeeds for the caller.
        let thread_id = unsafe { GetCurrentThreadId() };
        let stop_requested = {
            let mut shared = shared.lock();
            shared.thread_id = thread_id;
            shared.stop
        };
        if stop_requested {
            cleanup_banner_window(hwnd);
            return;
        }

        // SAFETY: hwnd is a live layered window created on this thread. Alpha 230 keeps the banner
        // readable; WS_EX_TRANSPARENT on a layered window makes it click-through.
        unsafe {
            if let Err(err) = SetLayeredWindowAttributes(hwnd, COLORREF(0), BANNER_ALPHA, LWA_ALPHA)
            {
                debug!(%err, "control banner SetLayeredWindowAttributes failed");
            }
            if let Err(err) = SetWindowDisplayAffinity(
                hwnd,
                WINDOW_DISPLAY_AFFINITY(crate::privacy_curtain::WDA_EXCLUDEFROMCAPTURE_VALUE),
            ) {
                debug!(%err, "control banner SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) failed");
            }
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            if let Err(err) = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                width,
                height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            ) {
                debug!(%err, "control banner SetWindowPos failed");
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
            let _ = UpdateWindow(hwnd);
        }

        let mut msg = MSG::default();
        loop {
            // SAFETY: `msg` is a valid out pointer; `None` retrieves both window and thread
            // messages for this thread. A return of 0 (WM_QUIT) or -1 (error) ends the loop.
            let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
            if ret.0 <= 0 {
                break;
            }
            if msg.message == WM_BANNER_WAKE {
                let (stop, text) = {
                    let shared = shared.lock();
                    (shared.stop, shared.text.clone())
                };
                if stop {
                    break;
                }
                if let Some(text) = text {
                    apply_banner_text(hwnd, &text);
                }
                continue;
            }
            // SAFETY: `msg` was filled by GetMessageW above and belongs to this thread.
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        cleanup_banner_window(hwnd);
    }

    /// Updates the banner text and repositions/resizes the window at the primary monitor's
    /// top-center, then repaints. No-op if the window is already gone.
    fn apply_banner_text(hwnd: HWND, text: &str) {
        let (font, dpi) = {
            let slot = WINDOW_STATE.lock();
            match slot.as_ref().filter(|state| state.hwnd == hwnd) {
                Some(state) => (state.font, state.dpi),
                None => return,
            }
        };
        let (monitor_left, monitor_top, monitor_width) = primary_monitor_rect();
        let (width, height) = measure_banner_box(text, font, dpi, monitor_width);
        let x = monitor_left + (monitor_width - width) / 2;
        let y = monitor_top + scale_px(BASE_TOP_MARGIN, dpi);
        {
            let mut slot = WINDOW_STATE.lock();
            match slot.as_mut().filter(|state| state.hwnd == hwnd) {
                Some(state) => {
                    state.text.clear();
                    state.text.push_str(text);
                }
                None => return,
            }
        }
        // SAFETY: hwnd is the live banner window owned by this thread; all parameters are plain
        // values. SWP_NOACTIVATE + SWP_SHOWWINDOW updates and shows without taking focus.
        unsafe {
            if let Err(err) = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                width,
                height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            ) {
                debug!(%err, "control banner SetWindowPos failed");
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
            let _ = UpdateWindow(hwnd);
        }
    }

    /// Reclaims the window state, destroys the window and deletes the font. Runs on the worker
    /// thread that owns the window.
    fn cleanup_banner_window(hwnd: HWND) {
        let state = {
            let mut slot = WINDOW_STATE.lock();
            if slot.as_ref().is_some_and(|state| state.hwnd == hwnd) {
                slot.take()
            } else {
                None
            }
        };
        // SAFETY: hwnd was created on this thread; IsWindow only inspects the handle value and
        // DestroyWindow is called on the owning thread.
        if unsafe { IsWindow(Some(hwnd)).as_bool() } {
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
                let _ = DestroyWindow(hwnd);
            }
        }
        if let Some(state) = state {
            delete_font(state.font);
        }
    }

    /// Deletes a font handle if it is valid.
    fn delete_font(font: Option<HFONT>) {
        if let Some(font) = font {
            // SAFETY: font was created by CreateFontW and is not used afterwards.
            unsafe {
                let _ = DeleteObject(HGDIOBJ(font.0));
            }
        }
    }

    /// Paints the banner background and centered single-line text in `WM_PAINT`.
    ///
    /// Any GDI failure simply leaves the window blank or partially drawn; nothing panics.
    fn paint_banner(hwnd: HWND) {
        let mut ps = PAINTSTRUCT::default();
        // SAFETY: hwnd is the live banner window being painted on its owning thread and ps is a
        // valid out pointer.
        let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
        if !hdc.is_invalid() {
            {
                let slot = WINDOW_STATE.lock();
                if let Some(state) = slot.as_ref().filter(|state| state.hwnd == hwnd) {
                    // SAFETY: hdc is valid until EndPaint; the brush is created and deleted here.
                    let brush = unsafe { CreateSolidBrush(BANNER_BG_COLORREF) };
                    if !brush.is_invalid() {
                        // SAFETY: Valid DC, paint rect and brush for the duration of the call.
                        unsafe {
                            let _ = FillRect(hdc, &ps.rcPaint, brush);
                            let _ = DeleteObject(HGDIOBJ(brush.0));
                        }
                    }
                    let mut wide: Vec<u16> = state.text.encode_utf16().collect();
                    let mut rc = RECT::default();
                    // SAFETY: rc is a valid out pointer for the client rectangle.
                    let has_client = unsafe { GetClientRect(hwnd, &mut rc) }.is_ok();
                    if has_client && !wide.is_empty() {
                        let pad = scale_px(BASE_H_PADDING, state.dpi);
                        rc.left += pad;
                        rc.right = (rc.right - pad).max(rc.left);
                        // SAFETY: hdc is valid, wide is a valid mutable slice of UTF-16 code
                        // units, and rc is a valid RECT used for the text layout.
                        unsafe {
                            let _ = SetBkMode(hdc, TRANSPARENT);
                            let _ = SetTextColor(hdc, BANNER_TEXT_COLORREF);
                            let old_font = match state.font {
                                Some(font) => {
                                    let old = SelectObject(hdc, HGDIOBJ(font.0));
                                    if old.is_invalid() { None } else { Some(old) }
                                }
                                None => None,
                            };
                            DrawTextW(
                                hdc,
                                &mut wide,
                                &mut rc,
                                DT_CENTER
                                    | DT_VCENTER
                                    | DT_SINGLELINE
                                    | DT_NOPREFIX
                                    | DT_END_ELLIPSIS,
                            );
                            if let Some(old) = old_font {
                                let _ = SelectObject(hdc, old);
                            }
                        }
                    }
                }
            }
            // SAFETY: EndPaint matches the BeginPaint call above with the same ps.
            let _ = unsafe { EndPaint(hwnd, &ps) };
        }
    }

    /// Window procedure for the banner window. Suppresses background erase (WM_PAINT fills the
    /// whole client area), paints on WM_PAINT and defers everything else to DefWindowProcW.
    unsafe extern "system" fn banner_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                paint_banner(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => LRESULT(0),
            // SAFETY: Unhandled messages are forwarded with the exact parameters from Windows.
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_stays_hidden_until_first_show_and_shows_peer_label() {
        let mut state = BannerState::new();
        assert!(!state.is_visible());
        assert_eq!(state.session_count(), 0);
        assert_eq!(state.text(), None);

        state.show(7, "peer-a");
        assert!(state.is_visible());
        assert_eq!(state.session_count(), 1);
        assert_eq!(
            state.text().as_deref(),
            Some("PrismaDesk 正在被远程控制 · peer-a")
        );
    }

    #[test]
    fn repeated_show_for_same_session_is_idempotent_and_updates_label() {
        let mut state = BannerState::new();
        state.show(1, "peer-a");
        state.show(1, "peer-a");
        assert_eq!(state.session_count(), 1);
        assert_eq!(
            state.text().as_deref(),
            Some("PrismaDesk 正在被远程控制 · peer-a")
        );

        // Same session id with a new label replaces the label without adding a session.
        state.show(1, "peer-renamed");
        assert_eq!(state.session_count(), 1);
        assert_eq!(
            state.text().as_deref(),
            Some("PrismaDesk 正在被远程控制 · peer-renamed")
        );
    }

    #[test]
    fn multiple_sessions_merge_into_one_counted_banner() {
        let mut state = BannerState::new();
        state.show(1, "peer-a");
        state.show(2, "peer-b");
        assert_eq!(state.session_count(), 2);
        let text = state.text().expect("banner text for two sessions");
        assert!(text.starts_with("PrismaDesk 正在被远程控制"));
        assert!(text.contains("2 个会话"));
        assert!(text.contains("peer-a"));
        assert!(text.contains("peer-b"));

        state.show(3, "peer-c");
        state.show(4, "peer-d");
        let merged = state.text().expect("banner text for four sessions");
        assert!(merged.contains("4 个会话"));
        assert!(merged.contains("peer-a"));
        assert!(merged.contains("peer-b"));
        assert!(merged.contains("peer-c"));
        assert!(
            !merged.contains("peer-d"),
            "labels beyond the listing cap collapse into the trailing 等 marker"
        );
        assert!(merged.ends_with(" 等"));
    }

    #[test]
    fn hide_removes_only_its_session_and_last_hide_hides_banner() {
        let mut state = BannerState::new();
        state.show(10, "peer-a");
        state.show(20, "peer-b");

        assert!(state.hide(10));
        assert_eq!(state.session_count(), 1);
        assert_eq!(
            state.text().as_deref(),
            Some("PrismaDesk 正在被远程控制 · peer-b")
        );

        // Hiding an unknown or already hidden session is a no-op.
        assert!(!state.hide(10));
        assert!(!state.hide(999));
        assert_eq!(state.session_count(), 1);

        assert!(state.hide(20));
        assert!(!state.is_visible());
        assert_eq!(state.session_count(), 0);
        assert_eq!(state.text(), None);

        // Showing again after the last hide works (new worker/window lifecycle on Windows).
        state.show(30, "peer-c");
        assert_eq!(
            state.text().as_deref(),
            Some("PrismaDesk 正在被远程控制 · peer-c")
        );
    }

    #[test]
    fn empty_or_control_peer_labels_fall_back_to_session_id() {
        let mut state = BannerState::new();
        state.show(42, "   ");
        assert_eq!(
            state.text().as_deref(),
            Some("PrismaDesk 正在被远程控制 · 会话 #42")
        );

        state.show(42, "peer\n\t-a");
        assert_eq!(
            state.text().as_deref(),
            Some("PrismaDesk 正在被远程控制 · peer -a")
        );

        let long_peer = "x".repeat(200);
        state.show(42, &long_peer);
        let text = state.text().expect("banner text");
        assert_eq!(
            text.chars().filter(|c| *c == 'x').count(),
            MAX_PEER_LABEL_CHARS
        );
    }

    #[test]
    fn global_show_hide_is_idempotent_and_windowless_in_unit_tests() {
        // In cfg(test) the native worker never starts, so this exercises the global manager
        // path (locking, reference counting, guard drop) without creating any window.
        let first = show_control_banner(0xB1, "peer-a");
        assert_eq!(first.session_id(), 0xB1);
        let duplicate = show_control_banner(0xB1, "peer-a");
        {
            let manager = BANNER_MANAGER.lock();
            assert_eq!(manager.state.session_count(), 1);
            assert_eq!(
                manager.state.text().as_deref(),
                Some("PrismaDesk 正在被远程控制 · peer-a")
            );
            #[cfg(windows)]
            assert!(
                manager.worker.is_none(),
                "unit tests must not create a real window"
            );
        }
        drop(duplicate);
        // The first guard still keeps the session visible.
        {
            let manager = BANNER_MANAGER.lock();
            assert_eq!(manager.state.session_count(), 1);
        }
        drop(first);
        {
            let manager = BANNER_MANAGER.lock();
            assert!(!manager.state.is_visible());
            assert_eq!(manager.state.text(), None);
        }
        // Hiding an already hidden session is a harmless no-op.
        hide_control_banner(0xB1);
    }

    #[test]
    fn parse_banner_window_opt_in_defaults_off_and_honors_disable_precedence() {
        assert!(!parse_banner_window_opt_in(None, None));
        assert!(!parse_banner_window_opt_in(Some(""), None));
        assert!(!parse_banner_window_opt_in(Some("0"), None));
        assert!(!parse_banner_window_opt_in(Some("false"), None));
        assert!(parse_banner_window_opt_in(Some("1"), None));
        assert!(parse_banner_window_opt_in(Some(" true "), None));
        assert!(parse_banner_window_opt_in(Some("TRUE"), Some("0")));
        assert!(!parse_banner_window_opt_in(Some("1"), Some("1")));
        assert!(!parse_banner_window_opt_in(Some("true"), Some("TRUE")));
        assert!(!parse_banner_window_opt_in(None, Some("1")));
    }
}
