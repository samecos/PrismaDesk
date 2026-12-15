//! Native Win32 + D3D11 / DXGI 1.2+ Flip-Model 1:1 4K 160Hz+ Multi-Screen Satellite Windows.
//!
//! Spawns one lightweight native Win32 window per remote `display_id` / `track_id` positioned
//! automatically across local physical monitors (`EnumDisplayMonitors`), backed by a
//! `DXGI_SWAP_EFFECT_FLIP_DISCARD` SwapChain running unlocked (`SyncInterval = 0` +
//! `DXGI_PRESENT_ALLOW_TEARING` when `IDXGIFactory5` reports tearing support) for zero-judder
//! 160Hz / 240Hz / 360Hz presentation, 0ms hardware `HCURSOR` rendering (`CreateIconIndirect`),
//! and per-screen `surface_id`-tagged mouse & keyboard capture.

#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::Sender;

use prismadesk_proto::{DisplayDescriptor, InputEvent};

use crate::decode::{RgbaFrameSink, RgbaFrameView};

/// Specification for one remote display satellite window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SatelliteDisplaySpec {
    pub display_id: u32,
    pub track_id: u16,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
}

impl SatelliteDisplaySpec {
    pub fn window_title(&self) -> String {
        format!(
            "PrismaDesk Screen #{} — {}x{} @ {}Hz",
            self.display_id, self.width, self.height, self.refresh_hz
        )
    }

    pub fn from_descriptor(desc: &DisplayDescriptor, track_id: u16) -> Self {
        Self {
            display_id: desc.display_id,
            track_id,
            name: desc.name.clone(),
            width: desc.width.max(1),
            height: desc.height.max(1),
            refresh_hz: desc.refresh_hz.max(60),
        }
    }
}

/// Decoded RGBA8888 cursor shape bitmap for hardware Win32 `HCURSOR` creation.
#[derive(Debug, Clone)]
pub struct SatelliteCursorBitmap {
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub rgba: Vec<u8>,
}

/// Fast-path cursor update routed to the matching satellite window.
#[derive(Debug, Clone)]
pub struct SatelliteCursorUpdate {
    pub surface_id: u64,
    pub x: i32,
    pub y: i32,
    pub visible: bool,
    pub shape_hash: u64,
    pub shape: Option<SatelliteCursorBitmap>,
}

/// Local physical monitor geometry discovered via `EnumDisplayMonitors`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalMonitorRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub work_left: i32,
    pub work_top: i32,
    pub work_right: i32,
    pub work_bottom: i32,
    pub is_primary: bool,
}

impl LocalMonitorRect {
    pub fn width(&self) -> u32 {
        (self.right - self.left).max(1) as u32
    }

    pub fn height(&self) -> u32 {
        (self.bottom - self.top).max(1) as u32
    }

    pub fn work_width(&self) -> u32 {
        (self.work_right - self.work_left).max(1) as u32
    }

    pub fn work_height(&self) -> u32 {
        (self.work_bottom - self.work_top).max(1) as u32
    }
}

/// Events emitted by satellite windows back to the session controller.
#[derive(Debug, Clone, PartialEq)]
pub enum SatelliteInputEvent {
    /// Mouse move / button / wheel / scancode tagged with `surface_id` (`display_id as u64`).
    Input { surface_id: u64, event: InputEvent },
    /// User toggled borderless fullscreen (`F11`) on a satellite window.
    FullscreenToggled { display_id: u32, fullscreen: bool },
    /// User closed a satellite window.
    WindowClosed { display_id: u32 },
    /// Focus entered or left a satellite window.
    FocusChanged { display_id: u32, focused: bool },
}

/// Live DXGI SwapChain presentation telemetry for a satellite window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SwapChainTelemetry {
    pub display_id: u32,
    pub window_width: u32,
    pub window_height: u32,
    pub frame_width: u32,
    pub frame_height: u32,
    pub allow_tearing: bool,
    pub swap_effect_flip_discard: bool,
    pub direct_copy_1to1: bool,
    pub fullscreen: bool,
    pub frames_presented: u64,
    pub last_capture_pts_us: u64,
}

/// Computes an aspect-preserving `(x, y, width, height)` viewport inside `(win_w, win_h)`.
pub fn compute_aspect_viewport(win_w: u32, win_h: u32, frame_w: u32, frame_h: u32) -> (f32, f32, f32, f32) {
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
    if !clamp_outside && (fx < vx || fx > vx + vw || fy < vy || fy > vy + vh) {
        return None;
    }
    let nx = ((fx - vx) / vw).clamp(0.0, 1.0);
    let ny = ((fy - vy) / vh).clamp(0.0, 1.0);
    Some((nx, ny))
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::c_void;
    use std::mem;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use std::sync::{Once, mpsc};
    use std::thread::JoinHandle;
    use std::time::Duration;

    use parking_lot::Mutex;
    use prismadesk_proto::MouseButton;
    use tracing::warn;
    use windows::Win32::Foundation::{BOOL, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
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
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
        DeleteObject, EnumDisplayMonitors, GetMonitorInfoW, HDC, HGDIOBJ, HMONITOR,
        MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, ReleaseCapture, SetCapture, VK_CONTROL, VK_F11, VK_MENU, VK_SHIFT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AdjustWindowRectEx, CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, CreateIconIndirect,
        CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyWindow, DispatchMessageW,
        GWL_STYLE, GWLP_USERDATA, GetClientRect, GetWindowLongPtrW, GetWindowPlacement, HCURSOR,
        HICON, HTCLIENT, ICONINFO, IDC_ARROW, LoadCursorW, MSG, PM_REMOVE, PeekMessageW,
        PostMessageW, RegisterClassExW, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE, SWP_FRAMECHANGED,
        SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOZORDER, SetCursor, SetWindowLongPtrW,
        SetWindowPlacement, SetWindowPos, SetWindowTextW, ShowWindow, TranslateMessage,
        WINDOWPLACEMENT, WM_APP, WM_CLOSE, WM_DESTROY,
        WM_ERASEBKGND, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP,
        WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCCREATE,
        WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_SETFOCUS, WM_SIZE, WM_SYSKEYDOWN,
        WM_SYSKEYUP, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSEXW, WS_EX_APPWINDOW,
        WS_OVERLAPPEDWINDOW, WS_POPUP, WS_VISIBLE,
    };
    use windows::core::{Interface, PCSTR, PCWSTR};

    const WM_SAT_WAKE: u32 = WM_APP + 0x51;
    const WM_SAT_SHUTDOWN: u32 = WM_APP + 0x52;

    static REGISTER_SATELLITE_CLASS: Once = Once::new();

    const SATELLITE_CLASS_NAME: &[u16] = &[
        b'P' as u16, b'r' as u16, b'i' as u16, b's' as u16, b'm' as u16, b'a' as u16,
        b'D' as u16, b'e' as u16, b's' as u16, b'k' as u16, b'S' as u16, b'a' as u16,
        b't' as u16, b'W' as u16, b'n' as u16, b'd' as u16, 0,
    ];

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

    struct PendingFrame {
        width: u32,
        height: u32,
        capture_pts_us: u64,
        rgba: Vec<u8>,
    }

    enum WindowCmd {
        UpdateSpec(SatelliteDisplaySpec),
        ToggleFullscreen,
        SetVisible(bool),
        UpdateCursor(SatelliteCursorUpdate),
    }

    struct SharedTelemetry {
        window_width: AtomicU32,
        window_height: AtomicU32,
        frame_width: AtomicU32,
        frame_height: AtomicU32,
        allow_tearing: AtomicBool,
        direct_copy_1to1: AtomicBool,
        fullscreen: AtomicBool,
        frames_presented: AtomicU64,
        last_capture_pts_us: AtomicU64,
        closed: AtomicBool,
    }

    struct SharedFrameMailbox {
        latest_frame: Mutex<Option<PendingFrame>>,
        cmds: Mutex<Vec<WindowCmd>>,
        present_done: std::sync::Condvar,
        present_lock: std::sync::Mutex<u64>,
        telem: SharedTelemetry,
    }

    struct SatelliteWindowWorker {
        display_id: u32,
        hwnd_raw: isize,
        mailbox: Arc<SharedFrameMailbox>,
        stop: Arc<AtomicBool>,
        join: Option<JoinHandle<()>>,
    }

    impl SatelliteWindowWorker {
        fn spawn(
            spec: SatelliteDisplaySpec,
            monitor_slot: usize,
            borderless_fullscreen: bool,
            show_window: bool,
            input_tx: Sender<SatelliteInputEvent>,
        ) -> Result<Self, String> {
            let display_id = spec.display_id;
            let mailbox = Arc::new(SharedFrameMailbox {
                latest_frame: Mutex::new(None),
                cmds: Mutex::new(Vec::new()),
                present_done: std::sync::Condvar::new(),
                present_lock: std::sync::Mutex::new(0),
                telem: SharedTelemetry {
                    window_width: AtomicU32::new(spec.width),
                    window_height: AtomicU32::new(spec.height),
                    frame_width: AtomicU32::new(0),
                    frame_height: AtomicU32::new(0),
                    allow_tearing: AtomicBool::new(false),
                    direct_copy_1to1: AtomicBool::new(false),
                    fullscreen: AtomicBool::new(borderless_fullscreen),
                    frames_presented: AtomicU64::new(0),
                    last_capture_pts_us: AtomicU64::new(0),
                    closed: AtomicBool::new(false),
                },
            });
            let stop = Arc::new(AtomicBool::new(false));
            let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<isize, String>>(1);

            let mb_bg = Arc::clone(&mailbox);
            let stop_bg = Arc::clone(&stop);
            let join = std::thread::Builder::new()
                .name(format!("prisma-sat-{display_id}"))
                .spawn(move || {
                    window_thread_main(
                        spec,
                        monitor_slot,
                        borderless_fullscreen,
                        show_window,
                        input_tx,
                        mb_bg,
                        stop_bg,
                        ready_tx,
                    );
                })
                .map_err(|e| format!("failed to spawn satellite window thread: {e}"))?;

            let hwnd_raw = ready_rx
                .recv_timeout(Duration::from_secs(5))
                .map_err(|e| format!("satellite window startup timeout: {e}"))??;

            Ok(Self {
                display_id,
                hwnd_raw,
                mailbox,
                stop,
                join: Some(join),
            })
        }

        fn wake(&self) {
            let hwnd = HWND(self.hwnd_raw as *mut c_void);
            if !hwnd.0.is_null() {
                unsafe {
                    let _ = PostMessageW(hwnd, WM_SAT_WAKE, WPARAM(0), LPARAM(0));
                }
            }
        }

        fn present_rgba_sync(
            &self,
            width: u32,
            height: u32,
            rgba: &[u8],
            capture_pts_us: u64,
            wait_for_present: bool,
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
            if self.mailbox.telem.closed.load(Ordering::Acquire) {
                return Err(format!("satellite window #{} is closed", self.display_id));
            }

            let target_seq = self
                .mailbox
                .telem
                .frames_presented
                .load(Ordering::Acquire)
                + 1;
            {
                let mut slot = self.mailbox.latest_frame.lock();
                let mut buf = slot
                    .take()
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
                            && !self.mailbox.telem.closed.load(Ordering::Acquire)
                    },
                );
            }
            Ok(())
        }

        fn send_cmd(&self, cmd: WindowCmd) {
            self.mailbox.cmds.lock().push(cmd);
            self.wake();
        }

        fn telemetry(&self) -> SwapChainTelemetry {
            let t = &self.mailbox.telem;
            SwapChainTelemetry {
                display_id: self.display_id,
                window_width: t.window_width.load(Ordering::Relaxed),
                window_height: t.window_height.load(Ordering::Relaxed),
                frame_width: t.frame_width.load(Ordering::Relaxed),
                frame_height: t.frame_height.load(Ordering::Relaxed),
                allow_tearing: t.allow_tearing.load(Ordering::Relaxed),
                swap_effect_flip_discard: true,
                direct_copy_1to1: t.direct_copy_1to1.load(Ordering::Relaxed),
                fullscreen: t.fullscreen.load(Ordering::Relaxed),
                frames_presented: t.frames_presented.load(Ordering::Acquire),
                last_capture_pts_us: t.last_capture_pts_us.load(Ordering::Relaxed),
            }
        }

        fn shutdown(&mut self) {
            self.stop.store(true, Ordering::Release);
            let hwnd = HWND(self.hwnd_raw as *mut c_void);
            if !hwnd.0.is_null() {
                unsafe {
                    let _ = PostMessageW(hwnd, WM_SAT_SHUTDOWN, WPARAM(0), LPARAM(0));
                }
            }
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    impl Drop for SatelliteWindowWorker {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    /// Mutable per-HWND state owned strictly by the window's thread and referenced via `GWLP_USERDATA`.
    struct WndProcState {
        display_id: u32,
        surface_id: u64,
        input_tx: Sender<SatelliteInputEvent>,
        client_w: u32,
        client_h: u32,
        frame_w: u32,
        frame_h: u32,
        viewport: (f32, f32, f32, f32),
        resized_dirty: bool,
        toggle_fullscreen_req: bool,
        close_req: bool,
        fullscreen: bool,
        saved_placement: WINDOWPLACEMENT,
        buttons_mask: u8,
        cursor_visible: bool,
        current_cursor: HCURSOR,
        default_arrow: HCURSOR,
        cursor_cache: HashMap<u64, HCURSOR>,
    }

    impl WndProcState {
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

        fn destroy_cached_cursors(&mut self) {
            for (_, hcur) in self.cursor_cache.drain() {
                if !hcur.0.is_null() {
                    unsafe {
                        let _ = DestroyIcon(HICON(hcur.0));
                    }
                }
            }
            self.current_cursor = self.default_arrow;
        }
    }

    struct D3d11FlipPresenter {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        swapchain: IDXGISwapChain1,
        rtv: Option<ID3D11RenderTargetView>,
        vs: ID3D11VertexShader,
        ps: ID3D11PixelShader,
        sampler: ID3D11SamplerState,
        frame_tex: Option<(u32, u32, ID3D11Texture2D, ID3D11ShaderResourceView)>,
        sc_width: u32,
        sc_height: u32,
        swapchain_flags: u32,
        allow_tearing: bool,
    }

    impl D3d11FlipPresenter {
        fn new(hwnd: HWND, init_w: u32, init_h: u32) -> Result<Self, String> {
            let width = init_w.max(1);
            let height = init_h.max(1);
            let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            let mut device_opt: Option<ID3D11Device> = None;
            let mut context_opt: Option<ID3D11DeviceContext> = None;

            let mut last_err = String::new();
            for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
                let res = unsafe {
                    D3D11CreateDevice(
                        None,
                        driver,
                        None,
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
            let context = context_opt.ok_or_else(|| "missing D3D11 immediate context".to_string())?;

            let dxgi_dev: IDXGIDevice = device
                .cast()
                .map_err(|e| format!("cast IDXGIDevice: {e}"))?;
            let adapter: IDXGIAdapter = unsafe { dxgi_dev.GetAdapter() }
                .map_err(|e| format!("IDXGIDevice::GetAdapter: {e}"))?;
            let factory2: IDXGIFactory2 = unsafe { adapter.GetParent() }
                .map_err(|e| format!("IDXGIAdapter::GetParent(IDXGIFactory2): {e}"))?;

            let allow_tearing = if let Ok(factory5) = factory2.cast::<IDXGIFactory5>() {
                let mut allow = BOOL(0);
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

            let swapchain = unsafe {
                factory2.CreateSwapChainForHwnd(&device, hwnd, &sc_desc, None, None)
            }
            .map_err(|e| format!("CreateSwapChainForHwnd(FLIP_DISCARD) failed: {e}"))?;

            unsafe {
                let _ = factory2.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
            }

            let vs_blob = compile_hlsl("VS_FullscreenTri\0", "vs_5_0\0")?;
            let ps_blob = compile_hlsl("PS_BlitRgba\0", "ps_5_0\0")?;
            let vs_bytes = unsafe {
                std::slice::from_raw_parts(
                    vs_blob.GetBufferPointer().cast::<u8>(),
                    vs_blob.GetBufferSize(),
                )
            };
            let ps_bytes = unsafe {
                std::slice::from_raw_parts(
                    ps_blob.GetBufferPointer().cast::<u8>(),
                    ps_blob.GetBufferSize(),
                )
            };

            let mut vs: Option<ID3D11VertexShader> = None;
            unsafe { device.CreateVertexShader(vs_bytes, None, Some(&mut vs)) }
                .map_err(|e| format!("CreateVertexShader: {e}"))?;
            let mut ps: Option<ID3D11PixelShader> = None;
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

        fn rebuild_rtv(&mut self) -> Result<(), String> {
            self.rtv = None;
            let backbuf: ID3D11Texture2D = unsafe { self.swapchain.GetBuffer(0) }
                .map_err(|e| format!("IDXGISwapChain1::GetBuffer(0): {e}"))?;
            let mut rtv: Option<ID3D11RenderTargetView> = None;
            unsafe {
                self.device
                    .CreateRenderTargetView(&backbuf, None, Some(&mut rtv))
            }
            .map_err(|e| format!("CreateRenderTargetView: {e}"))?;
            self.rtv = rtv;
            Ok(())
        }

        fn resize(&mut self, new_w: u32, new_h: u32) -> Result<(), String> {
            let w = new_w.max(1);
            let h = new_h.max(1);
            if w == self.sc_width && h == self.sc_height && self.rtv.is_some() {
                return Ok(());
            }
            self.rtv = None;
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
        fn upload_and_present(&mut self, w: u32, h: u32, rgba: &[u8]) -> Result<bool, String> {
            self.ensure_frame_tex(w, h)?;
            let (_, _, src_tex, src_srv) = self.frame_tex.as_ref().unwrap().clone();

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
                let backbuf: ID3D11Texture2D = unsafe { self.swapchain.GetBuffer(0) }
                    .map_err(|e| format!("GetBuffer(0) for 1:1 CopyResource: {e}"))?;
                unsafe {
                    self.context.CopyResource(&backbuf, &src_tex);
                }
            } else {
                if self.rtv.is_none() {
                    self.rebuild_rtv()?;
                }
                let rtv = self.rtv.as_ref().unwrap().clone();
                let (vx, vy, vw, vh) =
                    compute_aspect_viewport(self.sc_width, self.sc_height, w, h);
                let vp = [D3D11_VIEWPORT {
                    TopLeftX: vx,
                    TopLeftY: vy,
                    Width: vw,
                    Height: vh,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                }];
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
            let hr = unsafe { self.swapchain.Present(0, flags) };
            if hr.is_err() {
                return Err(format!("IDXGISwapChain1::Present(0) failed: {hr:?}"));
            }
            Ok(direct_1to1)
        }
    }

    fn compile_hlsl(entry_nul: &'static str, target_nul: &'static str) -> Result<ID3DBlob, String> {
        let mut blob: Option<ID3DBlob> = None;
        let mut err_blob: Option<ID3DBlob> = None;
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

    #[allow(clippy::too_many_arguments)]
    fn window_thread_main(
        mut spec: SatelliteDisplaySpec,
        monitor_slot: usize,
        start_fullscreen: bool,
        show_window: bool,
        input_tx: Sender<SatelliteInputEvent>,
        mailbox: Arc<SharedFrameMailbox>,
        stop: Arc<AtomicBool>,
        ready_tx: mpsc::SyncSender<Result<isize, String>>,
    ) {
        unsafe {
            let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }

        let hmod = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let hinstance = HINSTANCE(hmod.0);
        let default_arrow = unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() };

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

        let monitors = enumerate_local_monitors_win32();
        let target_mon = if !monitors.is_empty() {
            monitors[monitor_slot % monitors.len()]
        } else {
            LocalMonitorRect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
                work_left: 0,
                work_top: 0,
                work_right: 1920,
                work_bottom: 1040,
                is_primary: true,
            }
        };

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
                unsafe {
                    let _ = AdjustWindowRectEx(&mut rc, WS_OVERLAPPEDWINDOW, false, WS_EX_APPWINDOW);
                }
                let ow = (rc.right - rc.left).max(320);
                let oh = (rc.bottom - rc.top).max(200);
                let wx = target_mon.work_left + ((max_cw as i32 - ow).max(0) / 2);
                let wy = target_mon.work_top + ((max_ch as i32 - oh).max(0) / 2);
                (WS_OVERLAPPEDWINDOW, WS_EX_APPWINDOW, wx, wy, ow, oh, cw, ch)
            };

        let mut wnd_state = Box::new(WndProcState {
            display_id: spec.display_id,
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
            buttons_mask: 0,
            cursor_visible: true,
            current_cursor: default_arrow,
            default_arrow,
            cursor_cache: HashMap::new(),
        });

        let title_w = to_utf16_nul(&spec.window_title());
        let state_ptr: *mut WndProcState = &mut *wnd_state;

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
                HWND(ptr::null_mut()),
                None,
                hinstance,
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

        if show_window {
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
        }

        let mut client_rc = RECT::default();
        if unsafe { GetClientRect(hwnd, &mut client_rc) }.is_ok() {
            let cw = (client_rc.right - client_rc.left).max(1) as u32;
            let ch = (client_rc.bottom - client_rc.top).max(1) as u32;
            wnd_state.client_w = cw;
            wnd_state.client_h = ch;
            wnd_state.recompute_viewport();
        }

        let mut presenter = match D3d11FlipPresenter::new(hwnd, wnd_state.client_w, wnd_state.client_h) {
            Ok(p) => p,
            Err(e) => {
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

        let _ = ready_tx.send(Ok(hwnd.0 as isize));

        // Dedicated low-latency Win32 message + D3D11 Flip-Model presentation loop.
        let mut msg = MSG::default();
        'main_loop: loop {
            if stop.load(Ordering::Acquire) {
                break;
            }

            while unsafe { PeekMessageW(&mut msg, HWND(ptr::null_mut()), 0, 0, PM_REMOVE).as_bool() } {
                if msg.message == WM_SAT_SHUTDOWN {
                    break 'main_loop;
                }
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }

            if wnd_state.close_req || stop.load(Ordering::Acquire) {
                break;
            }

            // Drain control commands
            let cmds: Vec<WindowCmd> = mailbox.cmds.lock().drain(..).collect();
            for cmd in cmds {
                match cmd {
                    WindowCmd::UpdateSpec(new_spec) => {
                        if new_spec != spec {
                            spec = new_spec;
                            let new_title = to_utf16_nul(&spec.window_title());
                            unsafe {
                                let _ = SetWindowTextW(hwnd, PCWSTR(new_title.as_ptr()));
                            }
                        }
                    }
                    WindowCmd::ToggleFullscreen => {
                        wnd_state.toggle_fullscreen_req = true;
                    }
                    WindowCmd::SetVisible(vis) => unsafe {
                        let _ = ShowWindow(hwnd, if vis { SW_SHOW } else { SW_HIDE });
                    },
                    WindowCmd::UpdateCursor(cur) => {
                        apply_cursor_update(hwnd, &mut wnd_state, cur);
                    }
                }
            }

            if wnd_state.toggle_fullscreen_req {
                wnd_state.toggle_fullscreen_req = false;
                toggle_borderless_fullscreen(hwnd, &mut wnd_state);
                mailbox
                    .telem
                    .fullscreen
                    .store(wnd_state.fullscreen, Ordering::Relaxed);
                let _ = input_tx.send(SatelliteInputEvent::FullscreenToggled {
                    display_id: wnd_state.display_id,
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
                if wnd_state.frame_w != frame.width || wnd_state.frame_h != frame.height {
                    wnd_state.frame_w = frame.width;
                    wnd_state.frame_h = frame.height;
                    wnd_state.recompute_viewport();
                }
                match presenter.upload_and_present(frame.width, frame.height, &frame.rgba) {
                    Ok(direct_1to1) => {
                        mailbox
                            .telem
                            .frame_width
                            .store(frame.width, Ordering::Relaxed);
                        mailbox
                            .telem
                            .frame_height
                            .store(frame.height, Ordering::Relaxed);
                        mailbox
                            .telem
                            .direct_copy_1to1
                            .store(direct_1to1, Ordering::Relaxed);
                        if frame.capture_pts_us > 0 {
                            mailbox
                                .telem
                                .last_capture_pts_us
                                .store(frame.capture_pts_us, Ordering::Relaxed);
                        }
                        let new_count = mailbox
                            .telem
                            .frames_presented
                            .fetch_add(1, Ordering::AcqRel)
                            + 1;
                        if let Ok(mut guard) = mailbox.present_lock.lock() {
                            *guard = new_count;
                            mailbox.present_done.notify_all();
                        }
                    }
                    Err(e) => {
                        warn!(display_id = wnd_state.display_id, %e, "satellite SwapChain present failed");
                    }
                }
            } else {
                // Sleep briefly until woken by `PostMessageW(WM_SAT_WAKE)` or OS input message.
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        mailbox.telem.closed.store(true, Ordering::Release);
        if let Ok(guard) = mailbox.present_lock.lock() {
            let _ = &*guard;
            mailbox.present_done.notify_all();
        }
        drop(presenter);
        wnd_state.destroy_cached_cursors();
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(hwnd);
        }
    }

    fn toggle_borderless_fullscreen(hwnd: HWND, state: &mut WndProcState) {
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
                    let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
                    let fs_style =
                        (style & !(WS_OVERLAPPEDWINDOW.0)) | WS_POPUP.0 | WS_VISIBLE.0;
                    SetWindowLongPtrW(hwnd, GWL_STYLE, fs_style as isize);
                    let _ = SetWindowPos(
                        hwnd,
                        HWND(ptr::null_mut()),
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
                let _ = SetWindowPos(
                    hwnd,
                    HWND(ptr::null_mut()),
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

    fn apply_cursor_update(hwnd: HWND, state: &mut WndProcState, cur: SatelliteCursorUpdate) {
        state.cursor_visible = cur.visible;
        if let Some(bmp) = cur.shape {
            if !state.cursor_cache.contains_key(&cur.shape_hash)
                && let Some(hcur) = create_win32_hcursor(&bmp)
            {
                if state.cursor_cache.len() >= 64 {
                    state.destroy_cached_cursors();
                }
                state.cursor_cache.insert(cur.shape_hash, hcur);
            }
        }
        if let Some(&cached) = state.cursor_cache.get(&cur.shape_hash) {
            state.current_cursor = cached;
        }
        // Trigger immediate cursor refresh if the pointer is currently inside this window.
        unsafe {
            let _ = PostMessageW(
                hwnd,
                WM_SETCURSOR,
                WPARAM(hwnd.0 as usize),
                LPARAM(HTCLIENT as isize),
            );
        }
    }

    /// Creates a native 0ms OS hardware `HCURSOR` from an RGBA8 cursor bitmap via `CreateIconIndirect`.
    fn create_win32_hcursor(bmp: &SatelliteCursorBitmap) -> Option<HCURSOR> {
        let w = bmp.width as usize;
        let h = bmp.height as usize;
        if w == 0 || h == 0 || bmp.rgba.len() < w.checked_mul(h)?.checked_mul(4)? {
            return None;
        }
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
                CreateDIBSection(HDC(ptr::null_mut()), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
                    .ok()?;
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
            WM_ERASEBKGND => LRESULT(1),
            WM_SIZE => {
                let cw = (lparam.0 as u32) & 0xFFFF;
                let ch = ((lparam.0 as u32) >> 16) & 0xFFFF;
                if cw > 0 && ch > 0 && (cw != st.client_w || ch != st.client_h) {
                    st.client_w = cw;
                    st.client_h = ch;
                    st.recompute_viewport();
                    st.resized_dirty = true;
                }
                LRESULT(0)
            }
            WM_SETCURSOR => {
                let hit_test = (lparam.0 & 0xFFFF) as u32;
                if hit_test == HTCLIENT {
                    if st.cursor_visible {
                        SetCursor(st.current_cursor);
                    } else {
                        SetCursor(HCURSOR(ptr::null_mut()));
                    }
                    return LRESULT(1);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_SETFOCUS => {
                let _ = st.input_tx.send(SatelliteInputEvent::FocusChanged {
                    display_id: st.display_id,
                    focused: true,
                });
                LRESULT(0)
            }
            WM_KILLFOCUS => {
                st.buttons_mask = 0;
                let _ = st.input_tx.send(SatelliteInputEvent::FocusChanged {
                    display_id: st.display_id,
                    focused: false,
                });
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let (x, y) = unpack_point(lparam);
                if let Some((norm_x, norm_y)) =
                    normalize_viewport_point(x, y, st.viewport, st.buttons_mask != 0)
                {
                    let _ = st.input_tx.send(SatelliteInputEvent::Input {
                        surface_id: st.surface_id,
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
                let (button, bit, pressed) = match msg {
                    WM_LBUTTONDOWN => (MouseButton::Left, 1u8 << 0, true),
                    WM_LBUTTONUP => (MouseButton::Left, 1u8 << 0, false),
                    WM_RBUTTONDOWN => (MouseButton::Right, 1u8 << 1, true),
                    WM_RBUTTONUP => (MouseButton::Right, 1u8 << 1, false),
                    WM_MBUTTONDOWN => (MouseButton::Middle, 1u8 << 2, true),
                    WM_MBUTTONUP => (MouseButton::Middle, 1u8 << 2, false),
                    WM_XBUTTONDOWN | WM_XBUTTONUP => {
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
                if let Some((norm_x, norm_y)) = normalize_viewport_point(x, y, st.viewport, true) {
                    let _ = st.input_tx.send(SatelliteInputEvent::Input {
                        surface_id: st.surface_id,
                        event: InputEvent::MouseMoveAbsolute {
                            surface_id: st.surface_id,
                            norm_x,
                            norm_y,
                        },
                    });
                }
                let _ = st.input_tx.send(SatelliteInputEvent::Input {
                    surface_id: st.surface_id,
                    event: InputEvent::MouseButton {
                        surface_id: st.surface_id,
                        button,
                        pressed,
                    },
                });
                LRESULT(0)
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                let raw_delta = ((wparam.0 >> 16) as i16) as f32 / 120.0;
                let (delta_x, delta_y) = if msg == WM_MOUSEHWHEEL {
                    (raw_delta, 0.0)
                } else {
                    (0.0, raw_delta)
                };
                let _ = st.input_tx.send(SatelliteInputEvent::Input {
                    surface_id: st.surface_id,
                    event: InputEvent::MouseWheel {
                        surface_id: st.surface_id,
                        delta_x,
                        delta_y,
                        is_pixel_precise: false,
                    },
                });
                LRESULT(0)
            }
            WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
                let pressed = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
                let was_down = ((lparam.0 >> 30) & 1) != 0;
                let vk_code = (wparam.0 & 0xFFFF) as u16;
                let scancode = ((lparam.0 >> 16) & 0xFF) as u16;
                let is_extended = ((lparam.0 >> 24) & 1) != 0;

                // Unmodified F11 toggles borderless 1:1 fullscreen on this satellite screen.
                if vk_code == VK_F11.0 {
                    let ctrl = (GetAsyncKeyState(i32::from(VK_CONTROL.0)) as u16 & 0x8000) != 0;
                    let alt = (GetAsyncKeyState(i32::from(VK_MENU.0)) as u16 & 0x8000) != 0;
                    let shift = (GetAsyncKeyState(i32::from(VK_SHIFT.0)) as u16 & 0x8000) != 0;
                    if !ctrl && !alt && !shift {
                        if pressed && !was_down {
                            st.toggle_fullscreen_req = true;
                        }
                        return LRESULT(0);
                    }
                }

                let _ = st.input_tx.send(SatelliteInputEvent::Input {
                    surface_id: st.surface_id,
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
                st.close_req = true;
                let _ = st.input_tx.send(SatelliteInputEvent::WindowClosed {
                    display_id: st.display_id,
                });
                LRESULT(0)
            }
            WM_DESTROY => LRESULT(0),
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    #[inline]
    fn unpack_point(lparam: LPARAM) -> (i32, i32) {
        let x = (lparam.0 & 0xFFFF) as i16 as i32;
        let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
        (x, y)
    }

    pub fn enumerate_local_monitors_win32() -> Vec<LocalMonitorRect> {
        unsafe extern "system" fn enum_cb(
            hmon: HMONITOR,
            _hdc: HDC,
            _rc: *mut RECT,
            lparam: LPARAM,
        ) -> BOOL {
            let list = &mut *(lparam.0 as *mut Vec<LocalMonitorRect>);
            let mut mi = MONITORINFO {
                cbSize: mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                list.push(LocalMonitorRect {
                    left: mi.rcMonitor.left,
                    top: mi.rcMonitor.top,
                    right: mi.rcMonitor.right,
                    bottom: mi.rcMonitor.bottom,
                    work_left: mi.rcWork.left,
                    work_top: mi.rcWork.top,
                    work_right: mi.rcWork.right,
                    work_bottom: mi.rcWork.bottom,
                    is_primary: (mi.dwFlags & 1) != 0,
                });
            }
            BOOL(1)
        }

        let mut monitors: Vec<LocalMonitorRect> = Vec::new();
        unsafe {
            let _ = EnumDisplayMonitors(
                HDC(ptr::null_mut()),
                None,
                Some(enum_cb),
                LPARAM((&mut monitors as *mut Vec<LocalMonitorRect>) as isize),
            );
        }
        monitors.sort_by_key(|m| (m.left, m.top));
        monitors
    }

    fn to_utf16_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Multi-monitor native Win32 D3D11 Flip-Model satellite window manager.
    pub struct InnerManager {
        input_tx: Sender<SatelliteInputEvent>,
        windows: HashMap<u32, Arc<SatelliteWindowWorker>>,
        show_windows: bool,
    }

    impl InnerManager {
        pub fn new(input_tx: Sender<SatelliteInputEvent>) -> Self {
            Self {
                input_tx,
                windows: HashMap::new(),
                show_windows: true,
            }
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
            if let Some(existing) = self.windows.get(&spec.display_id) {
                if !existing.mailbox.telem.closed.load(Ordering::Acquire) {
                    existing.send_cmd(WindowCmd::UpdateSpec(spec));
                    return Ok(());
                }
            }
            self.windows.remove(&spec.display_id);
            let worker = Arc::new(SatelliteWindowWorker::spawn(
                spec.clone(),
                monitor_slot,
                borderless_fullscreen,
                self.show_windows,
                self.input_tx.clone(),
            )?);
            self.windows.insert(spec.display_id, worker);
            Ok(())
        }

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
            worker.present_rgba_sync(width, height, rgba, capture_pts_us, wait_for_present)
        }

        pub fn make_frame_sink(&self, display_id: u32) -> Option<RgbaFrameSink> {
            let worker = self.windows.get(&display_id)?.clone();
            Some(Arc::new(move |view: RgbaFrameView<'_>| {
                let _ = worker.present_rgba_sync(
                    view.width,
                    view.height,
                    view.rgba,
                    view.capture_pts_us,
                    false,
                );
            }))
        }

        pub fn update_cursor(&self, cursor: SatelliteCursorUpdate) {
            let did = cursor.surface_id as u32;
            if let Some(worker) = self.windows.get(&did) {
                worker.send_cmd(WindowCmd::UpdateCursor(cursor));
            }
        }

        pub fn toggle_fullscreen(&self, display_id: u32) {
            if let Some(worker) = self.windows.get(&display_id) {
                worker.send_cmd(WindowCmd::ToggleFullscreen);
            }
        }

        pub fn set_visible(&self, display_id: u32, visible: bool) {
            if let Some(worker) = self.windows.get(&display_id) {
                worker.send_cmd(WindowCmd::SetVisible(visible));
            }
        }

        pub fn close_window(&mut self, display_id: u32) {
            if let Some(worker) = self.windows.remove(&display_id)
                && let Ok(mut owned) = Arc::try_unwrap(worker)
            {
                owned.shutdown();
            }
        }

        pub fn close_all(&mut self) {
            let ids: Vec<u32> = self.windows.keys().copied().collect();
            for id in ids {
                self.close_window(id);
            }
        }

        pub fn telemetry(&self, display_id: u32) -> Option<SwapChainTelemetry> {
            self.windows.get(&display_id).map(|w| w.telemetry())
        }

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
}

/// Manages one native Win32 D3D11 Flip-Model SwapChain satellite window per remote display.
pub struct SatelliteWindowManager {
    #[cfg(windows)]
    inner: imp::InnerManager,
    #[cfg(not(windows))]
    _input_tx: Sender<SatelliteInputEvent>,
}

impl SatelliteWindowManager {
    pub fn new(input_tx: Sender<SatelliteInputEvent>) -> Self {
        Self {
            #[cfg(windows)]
            inner: imp::InnerManager::new(input_tx),
            #[cfg(not(windows))]
            _input_tx: input_tx,
        }
    }

    /// Controls whether newly created satellite windows immediately call `ShowWindow` (defaults to `true`).
    pub fn set_show_windows(&mut self, show: bool) {
        #[cfg(windows)]
        self.inner.set_show_windows(show);
        #[cfg(not(windows))]
        let _ = show;
    }

    /// Enumerates all active local physical monitors sorted left-to-right.
    pub fn enumerate_local_monitors() -> Vec<LocalMonitorRect> {
        #[cfg(windows)]
        {
            imp::enumerate_local_monitors_win32()
        }
        #[cfg(not(windows))]
        {
            Vec::new()
        }
    }

    /// Spawns or updates a native satellite window for `spec`, placing it on `monitor_slot`.
    pub fn open_or_update_window(
        &mut self,
        spec: SatelliteDisplaySpec,
        monitor_slot: usize,
        borderless_fullscreen: bool,
    ) -> Result<(), String> {
        #[cfg(windows)]
        {
            self.inner
                .open_or_update_window(spec, monitor_slot, borderless_fullscreen)
        }
        #[cfg(not(windows))]
        {
            let _ = (spec, monitor_slot, borderless_fullscreen);
            Ok(())
        }
    }

    /// Synchronizes open satellite windows against a multi-monitor `DisplayDescriptor` list,
    /// spreading windows across all available local physical monitors.
    pub fn sync_topology(
        &mut self,
        displays: &[DisplayDescriptor],
        track_for_display: impl Fn(u32) -> u16,
        borderless_fullscreen: bool,
    ) -> Result<(), String> {
        let keep: std::collections::HashSet<u32> =
            displays.iter().map(|d| d.display_id).collect();
        for existing in self.active_display_ids() {
            if !keep.contains(&existing) {
                self.close_window(existing);
            }
        }
        for (slot, desc) in displays.iter().enumerate() {
            let spec = SatelliteDisplaySpec::from_descriptor(desc, track_for_display(desc.display_id));
            self.open_or_update_window(spec, slot, borderless_fullscreen)?;
        }
        Ok(())
    }

    /// Asynchronously queues a decoded `RGBA8` frame for unlocked Flip-Model SwapChain presentation.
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

    /// Returns a zero-copy [`RgbaFrameSink`] wired directly to `display_id`'s Flip-Model SwapChain.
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

    /// Updates hardware `HCURSOR` shape/visibility on the matching satellite window at 0ms lag.
    pub fn update_cursor(&self, cursor: SatelliteCursorUpdate) {
        #[cfg(windows)]
        self.inner.update_cursor(cursor);
        #[cfg(not(windows))]
        let _ = cursor;
    }

    /// Toggles borderless fullscreen (`F11`) on `display_id`.
    pub fn toggle_fullscreen(&self, display_id: u32) {
        #[cfg(windows)]
        self.inner.toggle_fullscreen(display_id);
        #[cfg(not(windows))]
        let _ = display_id;
    }

    pub fn set_visible(&self, display_id: u32, visible: bool) {
        #[cfg(windows)]
        self.inner.set_visible(display_id, visible);
        #[cfg(not(windows))]
        let _ = (display_id, visible);
    }

    pub fn close_window(&mut self, display_id: u32) {
        #[cfg(windows)]
        self.inner.close_window(display_id);
        #[cfg(not(windows))]
        let _ = display_id;
    }

    pub fn close_all(&mut self) {
        #[cfg(windows)]
        self.inner.close_all();
    }

    pub fn telemetry(&self, display_id: u32) -> Option<SwapChainTelemetry> {
        #[cfg(windows)]
        {
            self.inner.telemetry(display_id)
        }
        #[cfg(not(windows))]
        {
            let _ = display_id;
            None
        }
    }

    pub fn active_display_ids(&self) -> Vec<u32> {
        #[cfg(windows)]
        {
            self.inner.active_display_ids()
        }
        #[cfg(not(windows))]
        {
            Vec::new()
        }
    }
}

impl Drop for SatelliteWindowManager {
    fn drop(&mut self) {
        self.close_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn aspect_viewport_and_pointer_normalization_respect_letterbox_bars() {
        let vp = compute_aspect_viewport(1920, 1200, 3840, 2160);
        assert_eq!(vp, (0.0, 60.0, 1920.0, 1080.0));
        // Inside letterbox black bar -> None when unclamped
        assert_eq!(normalize_viewport_point(960, 20, vp, false), None);
        // Center of active 16:9 image -> (0.5, 0.5)
        let (nx, ny) = normalize_viewport_point(960, 600, vp, false).unwrap();
        assert!((nx - 0.5).abs() < 1e-4 && (ny - 0.5).abs() < 1e-4);
    }

    #[cfg(windows)]
    #[test]
    fn satellite_window_creates_flip_discard_swapchain_presents_4k_frame_and_tears_down_cleanly() {
        let (tx, _rx) = mpsc::channel();
        let mut mgr = SatelliteWindowManager::new(tx);
        // Keep test window hidden/non-intrusive while still creating a real Win32 HWND + real
        // DXGI_SWAP_EFFECT_FLIP_DISCARD SwapChain on the live RTX 5070 Ti GPU!
        mgr.set_show_windows(false);

        let monitors = SatelliteWindowManager::enumerate_local_monitors();
        println!("enumerated {} local physical monitor(s): {:?}", monitors.len(), monitors);

        let spec = SatelliteDisplaySpec {
            display_id: 2,
            track_id: 1,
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
}
