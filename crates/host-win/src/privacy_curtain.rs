//! True Win32 Host Privacy Mode Controller:
//! - Borderless topmost pitch-black curtain overlay `HWND` per monitor excluded from DXGI/WGC
//!   screen capture via `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE = 0x11)`, so
//!   local onlookers see pitch black while DXGI Desktop Duplication captures the live desktop!
//! - Physical host keyboard & mouse lockout via `WH_KEYBOARD_LL` and `WH_MOUSE_LL` low-level hooks
//!   on a dedicated Win32 message-pump thread, passing through remote input stamped with
//!   `dwExtraInfo == PRISMA_INJECTED_MAGIC` and providing an emergency local physical failsafe chord
//!   (`LCtrl + LAlt + RCtrl` or 4 rapid `Pause/Break` presses).
//! - Optional local speaker mute via `IAudioEndpointVolume` with automatic pre-session state restore.
//! - Bulletproof `Drop` fail-safe tearing down all curtain windows, unhooking input hooks,
//!   restoring local speaker mute state, and joining the Win32 thread cleanly.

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
    pub fn any_enabled(&self) -> bool {
        self.blank_physical_monitors || self.block_physical_input || self.mute_local_speakers
    }
}

/// Live applied Privacy Mode status reported back to the client via `ControlMessage::PrivacyModeStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PrivacyModeAppliedStatus {
    pub active: bool,
    pub curtain_monitors: u32,
    pub physical_input_blocked: bool,
    pub local_speakers_muted: bool,
}

/// Emergency local physical failsafe chord detector:
/// Triggers if the local user either:
/// 1. Holds `LCtrl` (`0xA2`) + `LAlt` (`0xA4`) + `RCtrl` (`0xA3`) simultaneously, OR
/// 2. Presses `VK_PAUSE` (`0x13`) 4 times within 2 seconds.
#[derive(Debug)]
pub struct FailsafeChordDetector {
    lctrl_down: bool,
    lalt_down: bool,
    rctrl_down: bool,
    pause_presses: [Option<Instant>; 4],
    pause_idx: usize,
}

impl Default for FailsafeChordDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl FailsafeChordDetector {
    pub const VK_PAUSE_CODE: u32 = 0x13;
    pub const VK_LCONTROL_CODE: u32 = 0xA2;
    pub const VK_RCONTROL_CODE: u32 = 0xA3;
    pub const VK_LMENU_CODE: u32 = 0xA4;

    pub const fn new() -> Self {
        Self {
            lctrl_down: false,
            lalt_down: false,
            rctrl_down: false,
            pause_presses: [None, None, None, None],
            pause_idx: 0,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Feeds a physical key transition and returns `true` if the emergency unlock chord fired.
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
pub struct PrivacyCurtainController {
    dry_run: bool,
    current_config: PrivacyModeConfig,
    last_status: PrivacyModeAppliedStatus,
    #[cfg(windows)]
    worker: Option<win32_impl::CurtainWorkerHandle>,
}

impl Default for PrivacyCurtainController {
    fn default() -> Self {
        Self::new()
    }
}

impl PrivacyCurtainController {
    pub fn new() -> Self {
        Self {
            dry_run: !cfg!(windows),
            current_config: PrivacyModeConfig::default(),
            last_status: PrivacyModeAppliedStatus::default(),
            #[cfg(windows)]
            worker: None,
        }
    }

    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        if dry_run && !self.dry_run {
            self.disable_all();
        }
        self.dry_run = dry_run || !cfg!(windows);
        self
    }

    pub fn is_dry_run(&self) -> bool {
        self.dry_run
    }

    pub fn config(&self) -> PrivacyModeConfig {
        self.current_config
    }

    pub fn status(&self) -> PrivacyModeAppliedStatus {
        #[cfg(windows)]
        if !self.dry_run
            && let Some(worker) = self.worker.as_ref()
            && let Some(live) = worker.query_status()
        {
            return live;
        }
        self.last_status
    }

    /// Applies `config` on the dedicated Win32 GUI/hook thread (or simulates in `dry_run` mode)
    /// and returns the verified applied status.
    pub fn apply(&mut self, config: PrivacyModeConfig) -> PrivacyModeAppliedStatus {
        self.current_config = config;
        if self.dry_run {
            let status = PrivacyModeAppliedStatus {
                active: config.any_enabled(),
                curtain_monitors: u32::from(config.blank_physical_monitors),
                physical_input_blocked: config.block_physical_input,
                local_speakers_muted: config.mute_local_speakers,
            };
            self.last_status = status;
            return status;
        }

        #[cfg(windows)]
        {
            if !config.any_enabled() {
                if let Some(mut worker) = self.worker.take() {
                    worker.shutdown();
                }
                self.last_status = PrivacyModeAppliedStatus::default();
                return self.last_status;
            }

            if self.worker.is_none() {
                match win32_impl::CurtainWorkerHandle::spawn() {
                    Ok(handle) => self.worker = Some(handle),
                    Err(err) => {
                        tracing::error!("failed to spawn Win32 privacy curtain thread: {err}");
                        self.last_status = PrivacyModeAppliedStatus::default();
                        return self.last_status;
                    }
                }
            }

            if let Some(worker) = self.worker.as_ref() {
                let status = worker.apply(config);
                self.last_status = status;
                return status;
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
        #[cfg(windows)]
        if let Some(mut worker) = self.worker.take() {
            worker.shutdown();
        }
    }
}

#[cfg(windows)]
mod win32_impl {
    use std::collections::VecDeque;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Once, mpsc};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use parking_lot::Mutex;
    use tracing::{debug, info, warn};
    use windows::Win32::Foundation::{BOOL, COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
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
        FailsafeChordDetector, PrivacyModeAppliedStatus, PrivacyModeConfig,
        WDA_EXCLUDEFROMCAPTURE_VALUE, should_block_host_ll_input,
    };

    const WM_CURTAIN_WAKE: u32 = WM_APP + 0x41;
    const WM_CURTAIN_EMERGENCY_UNLOCK: u32 = WM_APP + 0x42;

    static LL_BLOCK_ENABLED: AtomicBool = AtomicBool::new(false);
    static ACTIVE_HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);
    static FAILSAFE_STATE: Mutex<FailsafeChordDetector> =
        Mutex::new(FailsafeChordDetector::new());
    static REGISTER_CLASS_ONCE: Once = Once::new();

    const CURTAIN_CLASS_NAME: &[u16] = &[
        b'P' as u16, b'r' as u16, b'i' as u16, b's' as u16, b'm' as u16, b'a' as u16,
        b'P' as u16, b'r' as u16, b'i' as u16, b'v' as u16, b'a' as u16, b'c' as u16,
        b'y' as u16, b'C' as u16, b'u' as u16, b'r' as u16, b't' as u16, b'a' as u16,
        b'i' as u16, b'n' as u16, 0,
    ];

    enum WorkerCmd {
        Apply {
            config: PrivacyModeConfig,
            reply: mpsc::SyncSender<PrivacyModeAppliedStatus>,
        },
        QueryCurtains {
            reply: mpsc::SyncSender<Vec<(isize, u32)>>,
        },
        QueryStatus {
            reply: mpsc::SyncSender<PrivacyModeAppliedStatus>,
        },
        Shutdown {
            reply: mpsc::SyncSender<()>,
        },
    }

    pub(super) struct CurtainWorkerHandle {
        thread_id: u32,
        queue: Arc<Mutex<VecDeque<WorkerCmd>>>,
        join: Option<JoinHandle<()>>,
    }

    impl CurtainWorkerHandle {
        pub fn spawn() -> Result<Self, String> {
            let queue = Arc::new(Mutex::new(VecDeque::<WorkerCmd>::new()));
            let queue_bg = Arc::clone(&queue);
            let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<u32, String>>(1);

            let join = std::thread::Builder::new()
                .name("prisma-privacy-curtain".into())
                .spawn(move || {
                    worker_thread_main(queue_bg, ready_tx);
                })
                .map_err(|e| format!("spawn thread: {e}"))?;

            let thread_id = ready_rx
                .recv_timeout(Duration::from_secs(3))
                .map_err(|e| format!("privacy thread startup timeout: {e}"))??;

            Ok(Self {
                thread_id,
                queue,
                join: Some(join),
            })
        }

        fn wake(&self) {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_CURTAIN_WAKE, WPARAM(0), LPARAM(0));
            }
        }

        pub fn apply(&self, config: PrivacyModeConfig) -> PrivacyModeAppliedStatus {
            let (tx, rx) = mpsc::sync_channel(1);
            self.queue.lock().push_back(WorkerCmd::Apply {
                config,
                reply: tx,
            });
            self.wake();
            rx.recv_timeout(Duration::from_secs(3)).unwrap_or_default()
        }

        pub fn query_curtains(&self) -> Vec<(isize, u32)> {
            let (tx, rx) = mpsc::sync_channel(1);
            self.queue
                .lock()
                .push_back(WorkerCmd::QueryCurtains { reply: tx });
            self.wake();
            rx.recv_timeout(Duration::from_secs(2)).unwrap_or_default()
        }

        pub fn query_status(&self) -> Option<PrivacyModeAppliedStatus> {
            let (tx, rx) = mpsc::sync_channel(1);
            self.queue
                .lock()
                .push_back(WorkerCmd::QueryStatus { reply: tx });
            self.wake();
            rx.recv_timeout(Duration::from_millis(500)).ok()
        }

        pub fn shutdown(&mut self) {
            // Immediately clear atomic hook block before even waiting for thread wakeup!
            LL_BLOCK_ENABLED.store(false, Ordering::SeqCst);
            let (tx, rx) = mpsc::sync_channel(1);
            self.queue
                .lock()
                .push_back(WorkerCmd::Shutdown { reply: tx });
            self.wake();
            let _ = rx.recv_timeout(Duration::from_secs(2));
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    impl Drop for CurtainWorkerHandle {
        fn drop(&mut self) {
            if self.join.is_some() {
                self.shutdown();
            }
        }
    }

    struct SpeakerMuteGuard {
        saved_original_mute: Option<bool>,
        currently_muted_by_us: bool,
    }

    impl SpeakerMuteGuard {
        fn new() -> Self {
            Self {
                saved_original_mute: None,
                currently_muted_by_us: false,
            }
        }

        fn open_endpoint_volume() -> Option<IAudioEndpointVolume> {
            unsafe {
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
                let device = enumerator
                    .GetDefaultAudioEndpoint(eRender, eConsole)
                    .ok()?;
                device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None).ok()
            }
        }

        fn set_muted(&mut self, want_mute: bool) -> bool {
            if want_mute {
                if self.currently_muted_by_us {
                    return true;
                }
                let Some(vol) = Self::open_endpoint_volume() else {
                    warn!("no default audio render endpoint found for Privacy Mode speaker mute");
                    return false;
                };
                unsafe {
                    if self.saved_original_mute.is_none() {
                        let orig = vol.GetMute().map(bool::from).unwrap_or(false);
                        self.saved_original_mute = Some(orig);
                    }
                    match vol.SetMute(BOOL::from(true), std::ptr::null()) {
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

        fn restore(&mut self) {
            if let Some(orig_muted) = self.saved_original_mute.take()
                && !orig_muted
                && let Some(vol) = Self::open_endpoint_volume()
            {
                unsafe {
                    if let Err(err) = vol.SetMute(BOOL::from(false), std::ptr::null()) {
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

    struct WorkerState {
        curtain_hwnds: Vec<HWND>,
        kb_hook: Option<HHOOK>,
        mouse_hook: Option<HHOOK>,
        speaker_mute: SpeakerMuteGuard,
        black_brush: HBRUSH,
        desired: PrivacyModeConfig,
    }

    impl WorkerState {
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

        fn current_status(&self) -> PrivacyModeAppliedStatus {
            self.current_status_with_mute(self.speaker_mute.currently_muted_by_us)
        }

        fn current_status_with_mute(&self, muted: bool) -> PrivacyModeAppliedStatus {
            let valid_curtains = self
                .curtain_hwnds
                .iter()
                .filter(|&&h| unsafe { IsWindow(h).as_bool() })
                .count() as u32;
            let hooks_active = self.kb_hook.is_some()
                && self.mouse_hook.is_some()
                && LL_BLOCK_ENABLED.load(Ordering::SeqCst);
            PrivacyModeAppliedStatus {
                active: valid_curtains > 0 || hooks_active || muted,
                curtain_monitors: valid_curtains,
                physical_input_blocked: hooks_active,
                local_speakers_muted: muted,
            }
        }

        fn query_curtains(&self) -> Vec<(isize, u32)> {
            let mut out = Vec::with_capacity(self.curtain_hwnds.len());
            for &hwnd in &self.curtain_hwnds {
                if unsafe { IsWindow(hwnd).as_bool() } {
                    let mut affinity = 0u32;
                    let _ = unsafe { GetWindowDisplayAffinity(hwnd, &mut affinity) };
                    out.push((hwnd.0 as isize, affinity));
                }
            }
            out
        }

        fn rebuild_curtain_windows(&mut self) {
            self.destroy_curtain_windows();
            let rects = enumerate_monitor_rects();
            let hinstance = unsafe { GetModuleHandleW(None).unwrap_or_default() };

            for rect in rects {
                let width = (rect.right - rect.left).max(1);
                let height = (rect.bottom - rect.top).max(1);
                let ex_style = WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_LAYERED
                    | WS_EX_TRANSPARENT;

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
                        HWND(std::ptr::null_mut()),
                        None,
                        hinstance,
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
                        HWND_TOPMOST,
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

        fn destroy_curtain_windows(&mut self) {
            for hwnd in self.curtain_hwnds.drain(..) {
                unsafe {
                    if IsWindow(hwnd).as_bool() {
                        let _ = DestroyWindow(hwnd);
                    }
                }
            }
        }

        fn install_input_hooks(&mut self, thread_id: u32) {
            FAILSAFE_STATE.lock().reset();
            ACTIVE_HOOK_THREAD_ID.store(thread_id, Ordering::SeqCst);

            let hmod = unsafe { GetModuleHandleW(None).unwrap_or_default() };
            if self.kb_hook.is_none() {
                match unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), hmod, 0) }
                {
                    Ok(h) => self.kb_hook = Some(h),
                    Err(err) => warn!("SetWindowsHookExW(WH_KEYBOARD_LL) failed: {err}"),
                }
            }
            if self.mouse_hook.is_none() {
                match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(ll_mouse_proc), hmod, 0) } {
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

        fn remove_input_hooks(&mut self) {
            LL_BLOCK_ENABLED.store(false, Ordering::SeqCst);
            FAILSAFE_STATE.lock().reset();
            if let Some(h) = self.kb_hook.take() {
                unsafe {
                    let _ = UnhookWindowsHookEx(h);
                }
            }
            if let Some(h) = self.mouse_hook.take() {
                unsafe {
                    let _ = UnhookWindowsHookEx(h);
                }
            }
        }

        fn teardown_all(&mut self) {
            self.remove_input_hooks();
            self.destroy_curtain_windows();
            self.speaker_mute.restore();
            if !self.black_brush.is_invalid() {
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

    fn ensure_curtain_window_class(black_brush: HBRUSH) {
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
                let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
                if !hdc.is_invalid() {
                    let brush = unsafe { CreateSolidBrush(COLORREF(0x0000_0000)) };
                    let _ = unsafe { FillRect(hdc, &ps.rcPaint, brush) };
                    let _ = unsafe { DeleteObject(HGDIOBJ(brush.0)) };
                }
                let _ = unsafe { EndPaint(hwnd, &ps) };
                LRESULT(0)
            }
            WM_DISPLAYCHANGE => {
                let tid = ACTIVE_HOOK_THREAD_ID.load(Ordering::SeqCst);
                if tid != 0 {
                    unsafe {
                        let _ = PostThreadMessageW(tid, WM_DISPLAYCHANGE, wparam, lparam);
                    }
                }
                LRESULT(0)
            }
            WM_DESTROY => LRESULT(0),
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    unsafe extern "system" fn ll_keyboard_proc(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if code >= 0 && lparam.0 != 0 {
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
                    return unsafe { CallNextHookEx(None, code, wparam, lparam) };
                }
                return LRESULT(1);
            }
        }
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    unsafe extern "system" fn ll_mouse_proc(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if code >= 0 && lparam.0 != 0 {
            let ms = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            let block_enabled = LL_BLOCK_ENABLED.load(Ordering::Relaxed);
            if should_block_host_ll_input(block_enabled, ms.dwExtraInfo) {
                return LRESULT(1);
            }
        }
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    fn enumerate_monitor_rects() -> Vec<RECT> {
        unsafe extern "system" fn enum_proc(
            hmon: HMONITOR,
            _hdc: HDC,
            _lprect: *mut RECT,
            lparam: LPARAM,
        ) -> BOOL {
            let rects = unsafe { &mut *(lparam.0 as *mut Vec<RECT>) };
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if unsafe { GetMonitorInfoW(hmon, &mut mi).as_bool() } {
                rects.push(mi.rcMonitor);
            }
            BOOL::from(true)
        }

        let mut rects: Vec<RECT> = Vec::new();
        unsafe {
            let _ = EnumDisplayMonitors(
                HDC(std::ptr::null_mut()),
                None,
                Some(enum_proc),
                LPARAM(&mut rects as *mut Vec<RECT> as isize),
            );
        }
        rects
    }

    fn worker_thread_main(
        queue: Arc<Mutex<VecDeque<WorkerCmd>>>,
        ready_tx: mpsc::SyncSender<Result<u32, String>>,
    ) {
        unsafe {
            let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        let com_init = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

        // Force Win32 message queue creation BEFORE publishing our thread ID so `PostThreadMessageW`
        // can never race with queue initialization.
        let mut msg = MSG::default();
        unsafe {
            let _ = PeekMessageW(
                &mut msg,
                HWND(std::ptr::null_mut()),
                WM_USER,
                WM_USER,
                PM_NOREMOVE,
            );
        }
        let thread_id = unsafe { GetCurrentThreadId() };
        ACTIVE_HOOK_THREAD_ID.store(thread_id, Ordering::SeqCst);

        let black_brush = unsafe { CreateSolidBrush(COLORREF(0x0000_0000)) };
        ensure_curtain_window_class(black_brush);

        let mut state = WorkerState::new(black_brush);
        let _ = ready_tx.send(Ok(thread_id));

        let mut shutdown_ack: Option<mpsc::SyncSender<()>> = None;

        'pump: loop {
            // Drain all queued commands before blocking in `GetMessageW`
            loop {
                let next_cmd = queue.lock().pop_front();
                let Some(cmd) = next_cmd else {
                    break;
                };
                match cmd {
                    WorkerCmd::Apply { config, reply } => {
                        let st = state.apply(config, thread_id);
                        let _ = reply.send(st);
                    }
                    WorkerCmd::QueryCurtains { reply } => {
                        let _ = reply.send(state.query_curtains());
                    }
                    WorkerCmd::QueryStatus { reply } => {
                        let _ = reply.send(state.current_status());
                    }
                    WorkerCmd::Shutdown { reply } => {
                        state.teardown_all();
                        shutdown_ack = Some(reply);
                        unsafe { PostQuitMessage(0) };
                        break 'pump;
                    }
                }
            }

            let ret = unsafe { GetMessageW(&mut msg, HWND(std::ptr::null_mut()), 0, 0) };
            if ret.0 <= 0 {
                break;
            }
            if msg.hwnd.0.is_null() {
                match msg.message {
                    WM_CURTAIN_WAKE => continue,
                    WM_CURTAIN_EMERGENCY_UNLOCK => {
                        state.apply(PrivacyModeConfig::default(), thread_id);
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
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        state.teardown_all();
        if com_init.is_ok() {
            unsafe { CoUninitialize() };
        }
        let _ = std::ptr::null::<c_void>();
        if let Some(ack) = shutdown_ack {
            let _ = ack.send(());
        }
    }
}
