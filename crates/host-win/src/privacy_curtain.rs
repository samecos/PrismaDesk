//! Local host privacy mode: curtain windows, physical input lockout, and speaker mute.
//!
//! [`PrivacyCurtainController`] is the entry point. Its `apply` method forwards
//! [`PrivacyModeConfig`] to a dedicated Win32 worker thread that owns all Win32 state:
//! - A borderless topmost pitch-black layered `HWND` per monitor, marked with
//!   `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE = 0x11)` so local onlookers see black
//!   while DXGI Desktop Duplication and Windows Graphics Capture still capture the live desktop.
//! - Physical host keyboard and mouse lockout through `WH_KEYBOARD_LL` and `WH_MOUSE_LL` low-level
//!   hooks on that worker thread, passing through remote input stamped with
//!   `dwExtraInfo == PRISMA_INJECTED_MAGIC` and providing the emergency local failsafe chord in
//!   [`FailsafeChordDetector`] (`LCtrl + LAlt + RCtrl` or 4 rapid `Pause/Break` presses).
//! - Optional local speaker mute through `IAudioEndpointVolume`, remembering the original mute
//state
//!   and restoring it when disabled or torn down.
//!
//! Curtain windows use `WS_EX_TRANSPARENT`, `WS_EX_NOACTIVATE`, and `WS_EX_TOOLWINDOW` so they do
//! not activate or intercept mouse input, and alpha 254 avoids DWM occlusion-culling of the desktop
//! underneath. Dropping [`PrivacyCurtainController`] or its worker handle shuts the Win32 thread
//! down, unhooks input, restores speaker mute, and destroys every curtain window. On non-Windows
//! targets the controller is permanently in `dry_run` mode and only reports simulated status.

use std::time::{Duration, Instant};

/// Magic `dwExtraInfo` tag stamped onto every PrismaDesk `SendInput` event (`"PRISMAIN"` in ASCII).
/// Low-level `WH_KEYBOARD_LL` / `WH_MOUSE_LL` hooks inspect `dwExtraInfo` against this constant
/// so remote controller input passes through 100% while local physical host input is blocked.
pub const PRISMA_INJECTED_MAGIC: usize = 0x5052_4953_4D41_494E;

/// Win32 `WDA_EXCLUDEFROMCAPTURE` (`0x00000011`, Windows 10 2004+ / Windows 11).
/// Instructs DWM to display the window on physical monitors while completely omitting it from
/// DXGI Output Duplication and Windows Graphics Capture surfaces.
pub const WDA_EXCLUDEFROMCAPTURE_VALUE: u32 = 0x0000_0011;

/// Pure, deterministic filter deciding whether a low-level Win32 keyboard or mouse hook event
/// should be blocked (`LRESULT(1)`) or passed through (`CallNextHookEx`).
///
/// Returns `true` only when blocking is enabled and the event was not injected by PrismaDesk
/// (`dw_extra_info != PRISMA_INJECTED_MAGIC`); injected remote input always passes through.
#[inline]
pub fn should_block_host_ll_input(block_enabled: bool, dw_extra_info: usize) -> bool {
    block_enabled && dw_extra_info != PRISMA_INJECTED_MAGIC
}

/// Requested Host Privacy Mode state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PrivacyModeConfig {
    /// Cover all physical monitors with pitch-black `WDA_EXCLUDEFROMCAPTURE` topmost curtains.
    pub blank_physical_monitors: bool,
    /// Block local physical keyboard & mouse while passing `PRISMA_INJECTED_MAGIC` remote input.
    pub block_physical_input: bool,
    /// Mute default local render endpoint (`IAudioEndpointVolume::SetMute(true)`), restoring original
    /// mute state on disable or `Drop`.
    ///
    /// Note: On drivers that apply `IAudioEndpointVolume` master mute in software APO before the
    /// loopback tap rather than in hardware DAC amplification,WASAPI render loopback may also be
    /// attenuated while `mute_local_speakers` is active; callers can toggle `mute_local_speakers`
    /// independently of `blank_physical_monitors` and `block_physical_input`.
    pub mute_local_speakers: bool,
}

impl PrivacyModeConfig {
    /// Returns `true` if any of the three privacy features is enabled.
    pub fn any_enabled(&self) -> bool {
        self.blank_physical_monitors || self.block_physical_input || self.mute_local_speakers
    }
}

/// Distinguishes a measured result (including partial success) from a definite failure
/// before any effects were installed, and from an unavailable or stale observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PrivacyEvidence {
    /// A live worker observation or a deterministic dry run.
    #[default]
    Observed,
    /// The worker could not start; no effects were installed.
    Failed,
    /// No timely evidence. Never encode component counts as verified.
    Unconfirmed,
}

/// Live applied Privacy Mode status reported back to the client via `ControlMessage::PrivacyModeStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PrivacyModeAppliedStatus {
    /// Whether the component readings can be used as evidence.
    pub evidence: PrivacyEvidence,
    /// True only when every feature in the latest request was actually applied.
    pub active: bool,
    /// Number of live curtain windows currently covering monitors.
    pub curtain_monitors: u32,
    /// True when both low-level input hooks are installed and blocking is enabled.
    pub physical_input_blocked: bool,
    /// True when the local render endpoint is muted by this controller.
    pub local_speakers_muted: bool,
}

impl PrivacyModeAppliedStatus {
    #[cfg(any(windows, test))]
    fn unconfirmed() -> Self {
        Self {
            evidence: PrivacyEvidence::Unconfirmed,
            ..Self::default()
        }
    }
}

/// Returns whether the latest privacy request is completely applied, not merely partially active.
pub fn privacy_mode_request_fully_applied(
    config: PrivacyModeConfig,
    physical_monitors: u32,
    status: PrivacyModeAppliedStatus,
) -> bool {
    status.evidence == PrivacyEvidence::Observed
        && config.any_enabled()
        && (!config.blank_physical_monitors
            || (physical_monitors > 0 && status.curtain_monitors == physical_monitors))
        && (!config.block_physical_input || status.physical_input_blocked)
        && (!config.mute_local_speakers || status.local_speakers_muted)
}

/// Emergency local physical failsafe chord detector:
/// Triggers if the local user either:
/// 1. Holds `LCtrl` (`0xA2`) + `LAlt` (`0xA4`) + `RCtrl` (`0xA3`) simultaneously, OR
/// 2. Presses `VK_PAUSE` (`0x13`) 4 times within 2 seconds.
#[derive(Debug)]
pub struct FailsafeChordDetector {
    /// Whether the left Ctrl key is currently held.
    lctrl_down: bool,
    /// Whether the left Alt key is currently held.
    lalt_down: bool,
    /// Whether the right Ctrl key is currently held.
    rctrl_down: bool,
    /// Ring buffer of timestamps for the last four `VK_PAUSE` key-down events.
    pause_presses: [Option<Instant>; 4],
    /// Index of the next slot to overwrite in `pause_presses`.
    pause_idx: usize,
}

impl Default for FailsafeChordDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl FailsafeChordDetector {
    /// Virtual-key code of `VK_PAUSE` (Pause/Break), used for the four-press failsafe.
    pub const VK_PAUSE_CODE: u32 = 0x13;
    /// Virtual-key code of the left Ctrl key.
    pub const VK_LCONTROL_CODE: u32 = 0xA2;
    /// Virtual-key code of the right Ctrl key.
    pub const VK_RCONTROL_CODE: u32 = 0xA3;
    /// Virtual-key code of the left Alt key (`VK_LMENU`).
    pub const VK_LMENU_CODE: u32 = 0xA4;

    /// Creates a detector with no keys held and no Pause presses recorded.
    pub const fn new() -> Self {
        Self {
            lctrl_down: false,
            lalt_down: false,
            rctrl_down: false,
            pause_presses: [None, None, None, None],
            pause_idx: 0,
        }
    }

    /// Clears held-modifier state and Pause press history.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Feeds a physical key transition and returns `true` if the emergency unlock chord fired.
    ///
    /// Tracks left Ctrl/Alt and right Ctrl on both down and up transitions and fires when all three
    /// are down at once. Each `VK_PAUSE` key-down records a timestamp in a four-slot ring and fires
    /// when the oldest of four recorded presses is at most 2 seconds older than the newest. Firing
    /// resets the detector before returning.
    pub fn on_key_event(&mut self, vk_code: u32, is_key_down: bool, now: Instant) -> bool {
        match vk_code {
            Self::VK_LCONTROL_CODE => self.lctrl_down = is_key_down,
            Self::VK_LMENU_CODE => self.lalt_down = is_key_down,
            Self::VK_RCONTROL_CODE => self.rctrl_down = is_key_down,
            Self::VK_PAUSE_CODE if is_key_down => {
                self.pause_presses[self.pause_idx] = Some(now);
                self.pause_idx = (self.pause_idx + 1) % 4;
                if let (Some(oldest), Some(newest)) = (
                    self.pause_presses[self.pause_idx],
                    self.pause_presses[(self.pause_idx + 3) % 4],
                ) && newest.saturating_duration_since(oldest) <= Duration::from_secs(2)
                {
                    self.reset();
                    return true;
                }
            }
            _ => {}
        }

        if self.lctrl_down && self.lalt_down && self.rctrl_down {
            self.reset();
            return true;
        }
        false
    }
}

/// Manages the dedicated Win32 GUI/hook thread for Privacy Mode curtains, physical input lockout,
/// and local speaker mute. Unconditionally restores all host state when dropped.
///
/// The worker thread is spawned lazily on the first `apply` that enables a feature and shut down
/// again when all features are disabled. On non-Windows targets `dry_run` is always true.
pub struct PrivacyCurtainController {
    /// When true, `apply` simulates the status without spawning the Win32 worker.
    dry_run: bool,
    /// Most recently requested configuration.
    current_config: PrivacyModeConfig,
    /// Last status returned by the worker (or simulated in `dry_run` mode).
    last_status: PrivacyModeAppliedStatus,
    /// Handle to the Win32 worker thread while at least one feature is enabled.
    #[cfg(windows)]
    worker: Option<win32_impl::CurtainWorkerHandle>,
}

impl Default for PrivacyCurtainController {
    fn default() -> Self {
        Self::new()
    }
}

impl PrivacyCurtainController {
    /// Creates a controller with all privacy features disabled; `dry_run` is on for non-Windows.
    pub fn new() -> Self {
        Self {
            dry_run: !cfg!(windows),
            current_config: PrivacyModeConfig::default(),
            last_status: PrivacyModeAppliedStatus::default(),
            #[cfg(windows)]
            worker: None,
        }
    }

    /// Sets `dry_run` mode and returns the updated controller, forcing it on for non-Windows.
    ///
    /// Switching from live operation into `dry_run` first calls `disable_all` so curtains, hooks,
    /// and speaker mute are torn down before the worker stops being used.
    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        if dry_run && !self.dry_run {
            self.disable_all();
        }
        self.dry_run = dry_run || !cfg!(windows);
        self
    }

    /// Returns whether the controller simulates privacy status without a Win32 worker.
    pub fn is_dry_run(&self) -> bool {
        self.dry_run
    }

    /// Includes the worker's local emergency reset when merging a legacy blank-only command.
    pub fn config(&self) -> PrivacyModeConfig {
        #[cfg(windows)]
        if let Some(worker) = &self.worker {
            return worker.config();
        }
        self.current_config
    }

    /// Reads a fresh worker sample without blocking the media loop. Never reuse an old success
    /// when an active worker has stopped responding.
    pub fn status(&self) -> PrivacyModeAppliedStatus {
        #[cfg(windows)]
        if let Some(worker) = &self.worker {
            return worker.query_status();
        }
        self.last_status
    }

    /// Applies the configuration, keeping a timeout distinct from a confirmed all-off result.
    pub fn apply(&mut self, config: PrivacyModeConfig) -> PrivacyModeAppliedStatus {
        self.current_config = config;
        if self.dry_run {
            self.last_status = PrivacyModeAppliedStatus {
                evidence: PrivacyEvidence::Observed,
                active: config.any_enabled(),
                curtain_monitors: u32::from(config.blank_physical_monitors),
                physical_input_blocked: config.block_physical_input,
                local_speakers_muted: config.mute_local_speakers,
            };
            return self.last_status;
        }

        #[cfg(windows)]
        {
            if !config.any_enabled() {
                let confirmed = self
                    .worker
                    .take()
                    .is_none_or(|mut worker| worker.shutdown());
                self.last_status = if confirmed {
                    PrivacyModeAppliedStatus::default()
                } else {
                    PrivacyModeAppliedStatus::unconfirmed()
                };
                return self.last_status;
            }

            if self.worker.is_none() {
                match win32_impl::CurtainWorkerHandle::spawn() {
                    Ok(handle) => self.worker = Some(handle),
                    Err((evidence, err)) => {
                        tracing::error!("failed to spawn Win32 privacy curtain thread: {err}");
                        self.last_status = PrivacyModeAppliedStatus {
                            evidence,
                            ..PrivacyModeAppliedStatus::default()
                        };
                        return self.last_status;
                    }
                }
            }
            if let Some(worker) = self.worker.as_ref() {
                self.last_status = worker.apply(config);
            }
        }
        self.last_status
    }

    /// Immediately disables all curtains, physical input hooks, and speaker mute, shutting down
    /// the Win32 helper thread cleanly.
    pub fn disable_all(&mut self) -> PrivacyModeAppliedStatus {
        self.apply(PrivacyModeConfig::default())
    }

    /// Queries the live Win32 thread for each active curtain `(HWND as isize, GetWindowDisplayAffinity)`.
    /// Used by automated Win32 integration tests to prove `WDA_EXCLUDEFROMCAPTURE == 0x11` on live HWNDs.
    pub fn active_curtain_hwnds_and_affinity(&self) -> Vec<(isize, u32)> {
        #[cfg(windows)]
        if !self.dry_run
            && let Some(worker) = self.worker.as_ref()
        {
            return worker.query_curtains();
        }
        Vec::new()
    }
}

impl Drop for PrivacyCurtainController {
    fn drop(&mut self) {
        // Tear down the worker (curtains, hooks, speaker mute) before the controller disappears.
        #[cfg(windows)]
        if let Some(mut worker) = self.worker.take() {
            worker.shutdown();
        }
    }
}

#[cfg(windows)]
mod win32_impl {
    //! Windows-only privacy curtain worker: owns the GUI/hook thread, curtain windows, low-level
    //! input hooks, and the COM speaker-mute endpoint.

    use std::collections::VecDeque;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Once, mpsc};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use parking_lot::Mutex;
    use tracing::{debug, info, warn};
    use windows::core::BOOL;
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, EnumDisplayMonitors, FillRect,
        GetMonitorInfoW, HBRUSH, HDC, HGDIOBJ, HMONITOR, MONITORINFO, PAINTSTRUCT,
    };
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::Media::Audio::{
        IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CS_HREDRAW, CS_VREDRAW, CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow,
        DispatchMessageW, GetMessageW, GetWindowDisplayAffinity, HHOOK, HWND_TOPMOST, IsWindow,
        KBDLLHOOKSTRUCT, LWA_ALPHA, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, PeekMessageW,
        PostQuitMessage, PostThreadMessageW, RegisterClassExW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
        SWP_SHOWWINDOW, SetLayeredWindowAttributes, SetWindowDisplayAffinity, SetWindowPos,
        SetWindowsHookExW, ShowWindow, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL,
        WH_MOUSE_LL, WINDOW_DISPLAY_AFFINITY, WM_APP, WM_DESTROY, WM_DISPLAYCHANGE, WM_ERASEBKGND,
        WM_KEYUP, WM_PAINT, WM_SYSKEYUP, WM_USER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };
    use windows::core::PCWSTR;

    use super::{
        FailsafeChordDetector, PrivacyEvidence, PrivacyModeAppliedStatus, PrivacyModeConfig,
        WDA_EXCLUDEFROMCAPTURE_VALUE, should_block_host_ll_input,
    };

    /// Private window message posted to the worker thread to wake its message loop and drain the
    /// command queue.
    const WM_CURTAIN_WAKE: u32 = WM_APP + 0x41;
    /// Private window message posted by the failsafe chord to disable Privacy Mode on the worker.
    const WM_CURTAIN_EMERGENCY_UNLOCK: u32 = WM_APP + 0x42;

    /// Whether the low-level hooks currently swallow non-injected input; read by hooks and cleared
    /// synchronously by the controller thread on shutdown.
    static LL_BLOCK_ENABLED: AtomicBool = AtomicBool::new(false);
    /// Win32 thread id of the worker thread; used to post thread messages to it.
    static ACTIVE_HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);
    /// Failsafe chord detector shared between the keyboard hook and the worker thread.
    static FAILSAFE_STATE: Mutex<FailsafeChordDetector> =
        Mutex::new(FailsafeChordDetector::new());
    /// Ensures the curtain window class is registered at most once per process.
    static REGISTER_CLASS_ONCE: Once = Once::new();

    /// NUL-terminated UTF-16 window class name `PrismaPrivacyCurtain`.
    const CURTAIN_CLASS_NAME: &[u16] = &[
        b'P' as u16, b'r' as u16, b'i' as u16, b's' as u16, b'm' as u16, b'a' as u16,
        b'P' as u16, b'r' as u16, b'i' as u16, b'v' as u16, b'a' as u16, b'c' as u16,
        b'y' as u16, b'C' as u16, b'u' as u16, b'r' as u16, b't' as u16, b'a' as u16,
        b'i' as u16, b'n' as u16, 0,
    ];

    /// Command sent to the worker thread through its shared queue.
    enum WorkerCmd {
        /// Applies a configuration on the worker thread and returns the verified status.
        Apply {
            /// Requested privacy configuration.
            config: PrivacyModeConfig,
            /// Reply channel that receives the applied status.
            reply: mpsc::SyncSender<PrivacyModeAppliedStatus>,
        },
        /// Asks for each live curtain `(HWND as isize, GetWindowDisplayAffinity value)`.
        QueryCurtains {
            /// Reply channel that receives the live curtain list.
            reply: mpsc::SyncSender<Vec<(isize, u32)>>,
        },
        /// Tears down all state, exits the message loop, and acknowledges shutdown.
        Shutdown {
            /// Reply channel signaled after teardown.
            reply: mpsc::SyncSender<()>,
        },
    }

    /// The worker publishes its own samples, including changes with no waiting caller.
    #[derive(Clone, Copy)]
    struct WorkerSample {
        config: PrivacyModeConfig,
        status: PrivacyModeAppliedStatus,
        observed_at: Instant,
    }

    impl WorkerSample {
        fn fresh_status(&self, now: Instant) -> PrivacyModeAppliedStatus {
            if now.saturating_duration_since(self.observed_at) >= Duration::from_millis(500) {
                PrivacyModeAppliedStatus::unconfirmed()
            } else {
                self.status
            }
        }
    }

    #[test]
    fn privacy_stalled_worker_cannot_renew_a_verified_success() {
        let observed_at = Instant::now();
        let sample = WorkerSample {
            config: PrivacyModeConfig::default(),
            status: PrivacyModeAppliedStatus {
                active: true,
                curtain_monitors: 2,
                physical_input_blocked: true,
                ..PrivacyModeAppliedStatus::default()
            },
            observed_at,
        };
        assert!(sample.fresh_status(observed_at).active);
        let stale = sample.fresh_status(observed_at + Duration::from_millis(500));
        assert_eq!(stale, PrivacyModeAppliedStatus::unconfirmed());
    }

    /// Handle to the dedicated Win32 privacy worker thread and its command queue.
    pub(super) struct CurtainWorkerHandle {
        /// Win32 thread id of the worker, captured after its message queue exists.
        thread_id: u32,
        /// Commands drained by the worker before it blocks in `GetMessageW`.
        queue: Arc<Mutex<VecDeque<WorkerCmd>>>,
        sample: Arc<Mutex<Option<WorkerSample>>>,
        /// Join handle for the worker thread while it is running.
        join: Option<JoinHandle<()>>,
    }

    impl CurtainWorkerHandle {
        /// Spawns the `prisma-privacy-curtain` thread and waits up to 3 seconds for it to publish
        /// its thread id.
        ///
        /// Returns an error string if the OS thread cannot be spawned, the worker fails
        /// initialization, or the startup reply times out.
        pub fn spawn() -> Result<Self, (PrivacyEvidence, String)> {
            let queue = Arc::new(Mutex::new(VecDeque::<WorkerCmd>::new()));
            let queue_bg = Arc::clone(&queue);
            let sample = Arc::new(Mutex::new(None));
            let worker_sample = Arc::clone(&sample);
            let (ready_tx, ready_rx) = mpsc::sync_channel(0);
            let join = std::thread::Builder::new()
                .name("prisma-privacy-curtain".into())
                .spawn(move || worker_thread_main(queue_bg, worker_sample, ready_tx))
                .map_err(|e| (PrivacyEvidence::Failed, format!("spawn thread: {e}")))?;

            let thread_id = ready_rx.recv_timeout(Duration::from_secs(3)).map_err(|e| {
                (
                    PrivacyEvidence::Unconfirmed,
                    format!("privacy thread startup: {e}"),
                )
            })?;

            Ok(Self {
                thread_id,
                queue,
                sample,
                join: Some(join),
            })
        }

        /// Wakes the worker message loop so it drains queued commands; a no-op if the thread has
        /// already exited.
        fn wake(&self) {
            // SAFETY: Posting a thread message requires no open handles or window validity; the
            // thread id was published by the worker after its message queue was created.
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_CURTAIN_WAKE, WPARAM(0), LPARAM(0));
            }
        }

        /// Enqueues `config` and waits up to 3 seconds for the applied status.
        ///
        /// A late apply can still take effect, so the timeout is not a negative result.
        pub fn apply(&self, config: PrivacyModeConfig) -> PrivacyModeAppliedStatus {
            let (tx, rx) = mpsc::sync_channel(1);
            self.queue.lock().push_back(WorkerCmd::Apply {
                config,
                reply: tx,
            });
            self.wake();
            rx.recv_timeout(Duration::from_secs(3))
                .unwrap_or_else(|_| PrivacyModeAppliedStatus::unconfirmed())
        }

        /// Queries the worker for live curtain windows and their display affinity, waiting up to
        /// 2 seconds and returning an empty list on timeout.
        pub fn query_curtains(&self) -> Vec<(isize, u32)> {
            let (tx, rx) = mpsc::sync_channel(1);
            self.queue
                .lock()
                .push_back(WorkerCmd::QueryCurtains { reply: tx });
            self.wake();
            rx.recv_timeout(Duration::from_secs(2)).unwrap_or_default()
        }

        /// Request the next sample without blocking capture or piling up reply channels.
        pub fn query_status(&self) -> PrivacyModeAppliedStatus {
            self.wake();
            self.sample
                .lock()
                .as_ref()
                .map(|sample| sample.fresh_status(Instant::now()))
                .unwrap_or_else(PrivacyModeAppliedStatus::unconfirmed)
        }

        pub fn config(&self) -> PrivacyModeConfig {
            self.sample
                .lock()
                .as_ref()
                .map(|s| s.config)
                .unwrap_or_default()
        }

        /// Disables input blocking immediately, asks the worker to tear down, waits up to 2
        /// seconds for the acknowledgement, and joins the thread.
        ///
        /// The join itself has no timeout and blocks until the worker exits. Safe to call more
        /// than once; the join handle is taken on the first call.
        pub fn shutdown(&mut self) -> bool {
            // Immediately clear atomic hook block before even waiting for thread wakeup!
            LL_BLOCK_ENABLED.store(false, Ordering::SeqCst);
            let (tx, rx) = mpsc::sync_channel(1);
            self.queue
                .lock()
                .push_back(WorkerCmd::Shutdown { reply: tx });
            self.wake();
            let acknowledged = rx.recv_timeout(Duration::from_secs(2)).is_ok();
            let joined = self.join.take().is_none_or(|join| join.join().is_ok());
            acknowledged && joined
        }
    }

    impl Drop for CurtainWorkerHandle {
        fn drop(&mut self) {
            // Shut down the worker if the handle is dropped without an explicit shutdown.
            if self.join.is_some() {
                self.shutdown();
            }
        }
    }

    /// Tracks and restores the default render endpoint's mute state for Privacy Mode.
    struct SpeakerMuteGuard {
        /// Mute state read just before this guard first muted the endpoint; `None` until then.
        saved_original_mute: Option<bool>,
        /// Whether the endpoint is currently muted because of this guard.
        currently_muted_by_us: bool,
    }

    impl SpeakerMuteGuard {
        /// Creates a guard with no saved state and no active mute.
        fn new() -> Self {
            Self {
                saved_original_mute: None,
                currently_muted_by_us: false,
            }
        }

        /// Opens the default render console endpoint's `IAudioEndpointVolume`.
        ///
        /// Must run on the worker thread, which initializes COM as apartment-threaded. Returns
        /// `None` if COM instance creation, endpoint lookup, or interface activation fails.
        fn open_endpoint_volume() -> Option<IAudioEndpointVolume> {
            // SAFETY: `CoCreateInstance` is called on a COM-initialized thread and returns
            // reference-counted COM interface pointers managed by the `windows` crate.
            unsafe {
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
                let device = enumerator
                    .GetDefaultAudioEndpoint(eRender, eConsole)
                    .ok()?;
                device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None).ok()
            }
        }

        /// Mutes or restores the default render endpoint and returns whether it is muted by this
        /// guard after the call.
        ///
        /// The first mute saves the original mute state; calling with `false` restores it. Returns
        /// `false` if no endpoint is available or `SetMute` fails.
        fn set_muted(&mut self, want_mute: bool) -> bool {
            if want_mute {
                if self.currently_muted_by_us {
                    return true;
                }
                let Some(vol) = Self::open_endpoint_volume() else {
                    warn!("no default audio render endpoint found for Privacy Mode speaker mute");
                    return false;
                };
                // SAFETY: `vol` is a valid activated endpoint interface and a null event-context
                // pointer is accepted by `GetMute`/`SetMute`.
                unsafe {
                    if self.saved_original_mute.is_none() {
                        let orig = vol.GetMute().map(bool::from).unwrap_or(false);
                        self.saved_original_mute = Some(orig);
                    }
                    match vol.SetMute(true, std::ptr::null()) {
                        Ok(()) => {
                            self.currently_muted_by_us = true;
                            info!("muted local physical speakers for Privacy Mode");
                            true
                        }
                        Err(err) => {
                            warn!("IAudioEndpointVolume::SetMute(true) failed: {err}");
                            false
                        }
                    }
                }
            } else {
                self.restore();
                false
            }
        }

        /// Restores the endpoint to unmuted if this guard muted it and it was originally unmuted.
        ///
        /// Clears saved state regardless, so a later mute captures a fresh original state.
        fn restore(&mut self) {
            if let Some(orig_muted) = self.saved_original_mute.take()
                && !orig_muted
                && let Some(vol) = Self::open_endpoint_volume()
            {
                // SAFETY: `vol` is a valid activated endpoint interface and a null event-context
                // pointer is accepted by `SetMute`.
                unsafe {
                    if let Err(err) = vol.SetMute(false, std::ptr::null()) {
                        warn!("failed to restore local speaker mute state: {err}");
                    } else {
                        info!("restored local physical speakers to unmuted state");
                    }
                }
            }
            self.currently_muted_by_us = false;
        }
    }

    impl Drop for SpeakerMuteGuard {
        fn drop(&mut self) {
            self.restore();
        }
    }

    /// Win32 state owned by the worker thread.
    struct WorkerState {
        /// Handles of the curtain overlay windows created by this worker.
        curtain_hwnds: Vec<HWND>,
        /// Installed `WH_KEYBOARD_LL` hook, if any.
        kb_hook: Option<HHOOK>,
        /// Installed `WH_MOUSE_LL` hook, if any.
        mouse_hook: Option<HHOOK>,
        /// Speaker mute tracker whose drop restores the original endpoint state.
        speaker_mute: SpeakerMuteGuard,
        /// Solid black GDI brush used as the curtain class background and deleted on teardown.
        black_brush: HBRUSH,
        /// Most recently applied configuration, consulted on `WM_DISPLAYCHANGE`.
        desired: PrivacyModeConfig,
    }

    impl WorkerState {
        /// Creates worker state with no windows, no hooks, and no active speaker mute.
        fn new(black_brush: HBRUSH) -> Self {
            Self {
                curtain_hwnds: Vec::new(),
                kb_hook: None,
                mouse_hook: None,
                speaker_mute: SpeakerMuteGuard::new(),
                black_brush,
                desired: PrivacyModeConfig::default(),
            }
        }

        /// Applies all three privacy features on the worker thread and returns the verified status.
        ///
        /// Curtain windows are rebuilt from scratch when blanking is requested, hooks are installed
        /// only when both low-level hooks succeed, and speaker mute is applied last.
        fn apply(&mut self, cfg: PrivacyModeConfig, thread_id: u32) -> PrivacyModeAppliedStatus {
            self.desired = cfg;

            // 1. Curtain overlay windows across all active physical monitors
            if cfg.blank_physical_monitors {
                self.rebuild_curtain_windows();
            } else {
                self.destroy_curtain_windows();
            }

            // 2. Physical host keyboard/mouse lockout hooks
            if cfg.block_physical_input {
                self.install_input_hooks(thread_id);
            } else {
                self.remove_input_hooks();
            }

            // 3. Optional local speaker mute
            let muted = self.speaker_mute.set_muted(cfg.mute_local_speakers);

            self.current_status_with_mute(muted)
        }

        /// Returns the current status using the guard's live mute flag.
        fn current_status(&self) -> PrivacyModeAppliedStatus {
            self.current_status_with_mute(self.speaker_mute.currently_muted_by_us)
        }

        /// Builds the applied status, counting only curtain windows that still exist and requiring
        /// both hooks plus the atomic block flag to report input blocking.
        fn current_status_with_mute(&self, muted: bool) -> PrivacyModeAppliedStatus {
            // SAFETY: `IsWindow` only inspects the handle value and is safe for stale handles.
            let valid_curtains = self
                .curtain_hwnds
                .iter()
                .filter(|&&h| unsafe { IsWindow(Some(h)).as_bool() })
                .count() as u32;
            let hooks_active = self.kb_hook.is_some()
                && self.mouse_hook.is_some()
                && LL_BLOCK_ENABLED.load(Ordering::SeqCst);
            PrivacyModeAppliedStatus {
                evidence: PrivacyEvidence::Observed,
                active: valid_curtains > 0 || hooks_active || muted,
                curtain_monitors: valid_curtains,
                physical_input_blocked: hooks_active,
                local_speakers_muted: muted,
            }
        }

        /// Returns `(HWND as isize, display affinity)` for each curtain window that still exists.
        fn query_curtains(&self) -> Vec<(isize, u32)> {
            let mut out = Vec::with_capacity(self.curtain_hwnds.len());
            for &hwnd in &self.curtain_hwnds {
                // SAFETY: `IsWindow` only inspects the handle value.
                if unsafe { IsWindow(Some(hwnd)).as_bool() } {
                    let mut affinity = 0u32;
                    // SAFETY: `hwnd` is a live window and `affinity` is a valid out pointer.
                    let _ = unsafe { GetWindowDisplayAffinity(hwnd, &mut affinity) };
                    out.push((hwnd.0 as isize, affinity));
                }
            }
            out
        }

        /// Destroys existing curtains and creates one `WDA_EXCLUDEFROMCAPTURE` window per monitor.
        ///
        /// A window is kept only if `SetLayeredWindowAttributes` and
        /// `SetWindowDisplayAffinity(0x11)` succeed and reading the affinity back reports
        /// `0x11`; otherwise it is destroyed so a capturable black window never reaches the stream.
        fn rebuild_curtain_windows(&mut self) {
            self.destroy_curtain_windows();
            let rects = enumerate_monitor_rects();
            // SAFETY: `GetModuleHandleW(None)` returns the current module handle or null, which
            // the wrapper converts to a default (null) handle.
            let hinstance = unsafe { GetModuleHandleW(None).unwrap_or_default() };

            for rect in rects {
                let width = (rect.right - rect.left).max(1);
                let height = (rect.bottom - rect.top).max(1);
                let ex_style = WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_LAYERED
                    | WS_EX_TRANSPARENT;

                // SAFETY: All window parameters are plain values and the class was registered on
                // this thread before any curtain is created; the previous window is created on the
                // worker thread whose message loop owns it.
                let hwnd_res = unsafe {
                    CreateWindowExW(
                        ex_style,
                        PCWSTR(CURTAIN_CLASS_NAME.as_ptr()),
                        PCWSTR(CURTAIN_CLASS_NAME.as_ptr()),
                        WS_POPUP,
                        rect.left,
                        rect.top,
                        width,
                        height,
                        None,
                        None,
                        Some(hinstance.into()),
                        None,
                    )
                };

                let Ok(hwnd) = hwnd_res else {
                    warn!("CreateWindowExW for privacy curtain failed: {hwnd_res:?}");
                    continue;
                };
                if hwnd.0.is_null() {
                    continue;
                }

                // SAFETY: `hwnd` was just created on this thread; all pointers passed to the GDI
                // and DWM calls are null or point to stack locals alive for the call.
                unsafe {
                    // Use alpha = 254 (99.6% opaque pitch-black: max physical bleed <= 1/255 LSB!)
                    // instead of 255 so Windows 11 DWM does NOT occlusion-cull the desktop windows
                    // underneath! With alpha == 255 fullscreen, DWM marks the monitor 100% occluded
                    // and skips rendering underlying windows, yielding a black clear-buffer even with
                    // WDA_EXCLUDEFROMCAPTURE. With alpha == 254 + WDA_EXCLUDEFROMCAPTURE (0x11),
                    // physical monitors show pitch black while DXGI captures the full live desktop!
                    let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0x0000_0000), 254, LWA_ALPHA);
                    if let Err(err) = SetWindowDisplayAffinity(
                        hwnd,
                        WINDOW_DISPLAY_AFFINITY(WDA_EXCLUDEFROMCAPTURE_VALUE),
                    ) {
                        warn!("SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) failed: {err}");
                        let _ = DestroyWindow(hwnd);
                        continue;
                    }

                    let mut verified_affinity = 0u32;
                    if GetWindowDisplayAffinity(hwnd, &mut verified_affinity).is_err()
                        || verified_affinity != WDA_EXCLUDEFROMCAPTURE_VALUE
                    {
                        warn!(
                            verified_affinity,
                            "curtain window did not report WDA_EXCLUDEFROMCAPTURE (0x11); destroying to avoid black stream"
                        );
                        let _ = DestroyWindow(hwnd);
                        continue;
                    }

                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOPMOST),
                        rect.left,
                        rect.top,
                        width,
                        height,
                        SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                }

                debug!(
                    hwnd = hwnd.0 as isize,
                    x = rect.left,
                    y = rect.top,
                    width,
                    height,
                    "created WDA_EXCLUDEFROMCAPTURE (0x11) black privacy curtain window"
                );
                self.curtain_hwnds.push(hwnd);
            }
        }

        /// Destroys every tracked curtain window that still exists and clears the list.
        fn destroy_curtain_windows(&mut self) {
            for hwnd in self.curtain_hwnds.drain(..) {
                // SAFETY: `DestroyWindow` is called on the thread that created the window, after
                // checking that the handle still refers to a live window.
                unsafe {
                    if IsWindow(Some(hwnd)).as_bool() {
                        let _ = DestroyWindow(hwnd);
                    }
                }
            }
        }

        /// Installs global `WH_KEYBOARD_LL` and `WH_MOUSE_LL` hooks if not already present.
        ///
        /// The hooks are bound to the worker thread (`thread_id` is stored so procedures can post
        /// messages back) and their callbacks run through its message loop. Blocking is enabled in
        /// `LL_BLOCK_ENABLED` only when both hooks are installed; otherwise any partial hook is
        /// removed immediately.
        fn install_input_hooks(&mut self, thread_id: u32) {
            FAILSAFE_STATE.lock().reset();
            ACTIVE_HOOK_THREAD_ID.store(thread_id, Ordering::SeqCst);

            // SAFETY: `GetModuleHandleW(None)` returns the current module handle or null, mapped to
            // a default (null) handle by the wrapper.
            let hmod = unsafe { GetModuleHandleW(None).unwrap_or_default() };
            if self.kb_hook.is_none() {
                // SAFETY: The callback is a valid `extern "system"` function and the module handle
                // stays valid for the process lifetime; thread id 0 installs a global hook.
                match unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), Some(hmod.into()), 0) }
                {
                    Ok(h) => self.kb_hook = Some(h),
                    Err(err) => warn!("SetWindowsHookExW(WH_KEYBOARD_LL) failed: {err}"),
                }
            }
            if self.mouse_hook.is_none() {
                // SAFETY: The callback is a valid `extern "system"` function and the module handle
                // stays valid for the process lifetime; thread id 0 installs a global hook.
                match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(ll_mouse_proc), Some(hmod.into()), 0) } {
                    Ok(h) => self.mouse_hook = Some(h),
                    Err(err) => warn!("SetWindowsHookExW(WH_MOUSE_LL) failed: {err}"),
                }
            }
            let active = self.kb_hook.is_some() && self.mouse_hook.is_some();
            LL_BLOCK_ENABLED.store(active, Ordering::SeqCst);
            if !active {
                self.remove_input_hooks();
            }
        }

        /// Disables blocking, resets the failsafe detector, and unhooks any installed hooks.
        fn remove_input_hooks(&mut self) {
            LL_BLOCK_ENABLED.store(false, Ordering::SeqCst);
            FAILSAFE_STATE.lock().reset();
            if let Some(h) = self.kb_hook.take() {
                // SAFETY: `h` is a hook handle previously returned by `SetWindowsHookExW` and owned
                // by this state.
                unsafe {
                    let _ = UnhookWindowsHookEx(h);
                }
            }
            if let Some(h) = self.mouse_hook.take() {
                // SAFETY: `h` is a hook handle previously returned by `SetWindowsHookExW` and owned
                // by this state.
                unsafe {
                    let _ = UnhookWindowsHookEx(h);
                }
            }
        }

        /// Removes all host-side effects: hooks, curtain windows, speaker mute, and the black
        /// brush.
        ///
        /// Idempotent: each resource is taken or invalidated so a second call is a no-op.
        fn teardown_all(&mut self) {
            self.remove_input_hooks();
            self.destroy_curtain_windows();
            self.speaker_mute.restore();
            if !self.black_brush.is_invalid() {
                // SAFETY: `black_brush` is a GDI brush created by `CreateSolidBrush` and owned by
                // this state; it is invalidated immediately after deletion.
                unsafe {
                    let _ = DeleteObject(HGDIOBJ(self.black_brush.0));
                }
                self.black_brush = HBRUSH(std::ptr::null_mut());
            }
        }
    }

    impl Drop for WorkerState {
        fn drop(&mut self) {
            self.teardown_all();
        }
    }

    /// Registers the curtain window class once per process with `black_brush` as its background.
    ///
    /// The class uses `curtain_wnd_proc`, redraw styles, and `CURTAIN_CLASS_NAME`; registration
    /// errors are ignored because window creation later reports failure.
    fn ensure_curtain_window_class(black_brush: HBRUSH) {
        // SAFETY: All pointers in `WNDCLASSEXW` point to static wide strings or live module data
        // and the brush is owned by the caller for the process lifetime.
        REGISTER_CLASS_ONCE.call_once(|| unsafe {
            let hinstance = GetModuleHandleW(None).unwrap_or_default();
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(curtain_wnd_proc),
                hInstance: hinstance.into(),
                hbrBackground: black_brush,
                lpszClassName: PCWSTR(CURTAIN_CLASS_NAME.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);
        });
    }

    /// Window procedure for privacy curtain windows, called by Windows on the worker thread.
    ///
    /// Suppresses background erase (`WM_ERASEBKGND` returns 1), fills the paint rectangle black,
    /// re-posts `WM_DISPLAYCHANGE` as a thread message to the worker's thread id, and defers all
    /// other messages to `DefWindowProcW`.
    unsafe extern "system" fn curtain_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                // SAFETY: `hwnd` is the window being painted and `ps` is a valid out pointer.
                let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
                if !hdc.is_invalid() {
                    // SAFETY: Creates a temporary black GDI brush; it is deleted after `FillRect`.
                    let brush = unsafe { CreateSolidBrush(COLORREF(0x0000_0000)) };
                    // SAFETY: `hdc` and `brush` are valid GDI handles and `rcPaint` belongs to
                    // `ps`.
                    let _ = unsafe { FillRect(hdc, &ps.rcPaint, brush) };
                    // SAFETY: `brush` was created above and is not used afterwards.
                    let _ = unsafe { DeleteObject(HGDIOBJ(brush.0)) };
                }
                // SAFETY: `EndPaint` matches the `BeginPaint` call above with the same `ps`.
                let _ = unsafe { EndPaint(hwnd, &ps) };
                LRESULT(0)
            }
            WM_DISPLAYCHANGE => {
                let tid = ACTIVE_HOOK_THREAD_ID.load(Ordering::SeqCst);
                if tid != 0 {
                    // SAFETY: Posting a thread message has no pointer preconditions; the worker
                    // thread id was published after its message queue existed.
                    unsafe {
                        let _ = PostThreadMessageW(tid, WM_DISPLAYCHANGE, wparam, lparam);
                    }
                }
                LRESULT(0)
            }
            WM_DESTROY => LRESULT(0),
            // SAFETY: Message parameters come from Windows for this window procedure.
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    /// Low-level `WH_KEYBOARD_LL` hook callback, invoked on the worker thread's message loop.
    ///
    /// Events with `code < 0` or a null `lparam` pass through. When blocking is enabled and the
    /// event was not injected by PrismaDesk, key transitions feed the failsafe detector; once the
    /// failsafe chord fires, blocking is cleared, `WM_CURTAIN_EMERGENCY_UNLOCK` is posted to the
    /// worker, and the triggering event is passed through. Other blocked events return
    /// `LRESULT(1)` to discard them.
    unsafe extern "system" fn ll_keyboard_proc(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if code >= 0 && lparam.0 != 0 {
            // SAFETY: Windows passes a non-null pointer to `KBDLLHOOKSTRUCT` in `lparam` when
            // `code >= 0`; the reference does not outlive the callback.
            let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            let block_enabled = LL_BLOCK_ENABLED.load(Ordering::Relaxed);
            if should_block_host_ll_input(block_enabled, kb.dwExtraInfo) {
                let msg = wparam.0 as u32;
                let is_key_down = msg != WM_KEYUP && msg != WM_SYSKEYUP;
                if FAILSAFE_STATE
                    .lock()
                    .on_key_event(kb.vkCode, is_key_down, Instant::now())
                {
                    LL_BLOCK_ENABLED.store(false, Ordering::SeqCst);
                    let tid = ACTIVE_HOOK_THREAD_ID.load(Ordering::SeqCst);
                    if tid != 0 {
                        // SAFETY: Posting a thread message has no pointer preconditions; the
                        // worker thread id is published and owns the message queue.
                        unsafe {
                            let _ = PostThreadMessageW(
                                tid,
                                WM_CURTAIN_EMERGENCY_UNLOCK,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                    warn!("emergency local physical failsafe chord triggered; disabling Privacy Mode");
                    // SAFETY: Passes the unmodified hook parameters to the next hook in the chain.
                    return unsafe { CallNextHookEx(None, code, wparam, lparam) };
                }
                return LRESULT(1);
            }
        }
        // SAFETY: Passes the unmodified hook parameters to the next hook in the chain.
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    /// Low-level `WH_MOUSE_LL` hook callback, invoked on the worker thread's message loop.
    ///
    /// Discards (`LRESULT(1)`) mouse events when blocking is enabled and the event's
    /// `dwExtraInfo` is not `PRISMA_INJECTED_MAGIC`; all other events pass to the next hook. Unlike
    /// the keyboard hook it has no failsafe chord handling.
    unsafe extern "system" fn ll_mouse_proc(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if code >= 0 && lparam.0 != 0 {
            // SAFETY: Windows passes a non-null pointer to `MSLLHOOKSTRUCT` in `lparam` when
            // `code >= 0`; the reference does not outlive the callback.
            let ms = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            let block_enabled = LL_BLOCK_ENABLED.load(Ordering::Relaxed);
            if should_block_host_ll_input(block_enabled, ms.dwExtraInfo) {
                return LRESULT(1);
            }
        }
        // SAFETY: Passes the unmodified hook parameters to the next hook in the chain.
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    /// Returns the `rcMonitor` rectangle of every active monitor in virtual-screen coordinates.
    ///
    /// Enumerates monitors synchronously with `EnumDisplayMonitors` and collects rectangles through
    /// the nested callback; an enumeration error yields an empty list.
    fn enumerate_monitor_rects() -> Vec<RECT> {
        /// `EnumDisplayMonitors` callback that appends `MONITORINFO::rcMonitor` to the `Vec<RECT>`
        /// passed through `lparam` and returns `true` to continue enumeration.
        unsafe extern "system" fn enum_proc(
            hmon: HMONITOR,
            _hdc: HDC,
            _lprect: *mut RECT,
            lparam: LPARAM,
        ) -> BOOL {
            // SAFETY: `enumerate_monitor_rects` passes a pointer to its stack `Vec<RECT>` as
            // `lparam`, and enumeration is synchronous within that call.
            let rects = unsafe { &mut *(lparam.0 as *mut Vec<RECT>) };
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            // SAFETY: `hmon` comes from the enumeration callback and `mi.cbSize` is initialized.
            if unsafe { GetMonitorInfoW(hmon, &mut mi).as_bool() } {
                rects.push(mi.rcMonitor);
            }
            BOOL::from(true)
        }

        let mut rects: Vec<RECT> = Vec::new();
        // SAFETY: The callback is valid and `rects` stays alive until `EnumDisplayMonitors`
        // returns.
        unsafe {
            let _ = EnumDisplayMonitors(
                None,
                None,
                Some(enum_proc),
                LPARAM(&mut rects as *mut Vec<RECT> as isize),
            );
        }
        rects
    }

    /// Entry point of the `prisma-privacy-curtain` worker thread.
    ///
    /// Sets per-monitor-v2 DPI awareness so monitor rectangles are physical pixels, initializes COM
    /// as apartment-threaded for the audio endpoint, creates the Win32 message queue before
    /// publishing the thread id, registers the curtain window class, then loops draining queued
    /// commands and dispatching thread/window messages until shutdown. All host state is torn down
    /// before COM is uninitialized and the shutdown reply is sent.
    fn worker_thread_main(
        queue: Arc<Mutex<VecDeque<WorkerCmd>>>,
        sample: Arc<Mutex<Option<WorkerSample>>>,
        ready_tx: mpsc::SyncSender<u32>,
    ) {
        // SAFETY: Thread-scoped DPI awareness call with no pointers or cross-thread state.
        unsafe {
            let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        // SAFETY: Standard apartment-threaded COM initialization on this worker thread; balanced by
        // `CoUninitialize` at the end when it succeeded.
        let com_init = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

        // Force Win32 message queue creation BEFORE publishing our thread ID so `PostThreadMessageW`
        // can never race with queue initialization.
        let mut msg = MSG::default();
        // SAFETY: `msg` is a valid out pointer and `PM_NOREMOVE` only forces queue creation.
        unsafe {
            let _ = PeekMessageW(
                &mut msg,
                None,
                WM_USER,
                WM_USER,
                PM_NOREMOVE,
            );
        }
        // SAFETY: `GetCurrentThreadId` takes no arguments and has no preconditions.
        let thread_id = unsafe { GetCurrentThreadId() };
        ACTIVE_HOOK_THREAD_ID.store(thread_id, Ordering::SeqCst);

        // SAFETY: Creates an owned GDI brush that `WorkerState` deletes during teardown.
        let black_brush = unsafe { CreateSolidBrush(COLORREF(0x0000_0000)) };
        ensure_curtain_window_class(black_brush);

        let mut state = WorkerState::new(black_brush);
        let publish = |config, status| {
            *sample.lock() = Some(WorkerSample {
                config,
                status,
                observed_at: Instant::now(),
            });
        };

        let mut shutdown_ack: Option<mpsc::SyncSender<()>> = None;

        // A startup timeout drops the receiver. Do not leave an orphaned message pump behind.
        let started = ready_tx.send(thread_id).is_ok();
        'pump: while started {
            // Drain all queued commands before blocking in `GetMessageW`
            loop {
                let next_cmd = queue.lock().pop_front();
                let Some(cmd) = next_cmd else {
                    break;
                };
                match cmd {
                    WorkerCmd::Apply { config, reply } => {
                        let st = state.apply(config, thread_id);
                        publish(config, st);
                        let _ = reply.send(st);
                    }
                    WorkerCmd::QueryCurtains { reply } => {
                        let _ = reply.send(state.query_curtains());
                    }
                    WorkerCmd::Shutdown { reply } => {
                        state.teardown_all();
                        shutdown_ack = Some(reply);
                        // SAFETY: `PostQuitMessage` posts `WM_QUIT` to this thread's own queue.
                        unsafe { PostQuitMessage(0) };
                        break 'pump;
                    }
                }
            }

            // Also sample after wakeups, display rebuilds and window destruction, even when
            // no request is pending. A stalled pump can never renew a successful observation.
            publish(state.desired, state.current_status());
            // SAFETY: `msg` is a valid out pointer; `GetMessageW` blocks until a thread or window
            // message arrives. Return value > 0 is a message, 0 is `WM_QUIT`, -1 an error.
            let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
            if ret.0 <= 0 {
                break;
            }
            if msg.hwnd.0.is_null() {
                match msg.message {
                    WM_CURTAIN_WAKE => continue,
                    WM_CURTAIN_EMERGENCY_UNLOCK => {
                        let off = state.apply(PrivacyModeConfig::default(), thread_id);
                        publish(state.desired, off);
                        continue;
                    }
                    WM_DISPLAYCHANGE => {
                        if state.desired.blank_physical_monitors {
                            state.rebuild_curtain_windows();
                        }
                        continue;
                    }
                    _ => {}
                }
            }
            // SAFETY: `msg` was populated by `GetMessageW` and refers to a live window on this
            // thread; failing `TranslateMessage` is ignored.
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        state.teardown_all();
        *sample.lock() = None;
        if com_init.is_ok() {
            // SAFETY: Matches the successful `CoInitializeEx` call on this same thread.
            unsafe { CoUninitialize() };
        }
        let _ = std::ptr::null::<c_void>();
        if let Some(ack) = shutdown_ack {
            let _ = ack.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn privacy_full_request_rejects_partial_curtains_and_hook_failure() {
        let config = PrivacyModeConfig {
            blank_physical_monitors: true,
            block_physical_input: true,
            mute_local_speakers: false,
        };
        let partial = PrivacyModeAppliedStatus {
            evidence: PrivacyEvidence::Observed,
            active: true,
            curtain_monitors: 1,
            physical_input_blocked: true,
            local_speakers_muted: false,
        };
        assert!(!privacy_mode_request_fully_applied(config, 2, partial));

        let hook_failed = PrivacyModeAppliedStatus {
            curtain_monitors: 2,
            physical_input_blocked: false,
            ..partial
        };
        assert!(!privacy_mode_request_fully_applied(config, 2, hook_failed));

        let mute_only = PrivacyModeAppliedStatus {
            evidence: PrivacyEvidence::Observed,
            active: true,
            curtain_monitors: 0,
            physical_input_blocked: false,
            local_speakers_muted: true,
        };
        assert!(!privacy_mode_request_fully_applied(config, 2, mute_only));

        let complete = PrivacyModeAppliedStatus {
            physical_input_blocked: true,
            ..hook_failed
        };
        assert!(privacy_mode_request_fully_applied(config, 2, complete));
    }
}
