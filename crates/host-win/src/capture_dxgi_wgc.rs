//! Zero-copy DXGI Desktop Duplication, WGC Seamless Window capture, multi-monitor enumeration,
//! decoupled Hardware Cursor extraction with `crc32fast` shape caching, and cross-platform
//! synthetic 4K subpixel test-pattern capture backend.

use std::time::{SystemTime, UNIX_EPOCH};

use crc32fast::Hasher as Crc32Hasher;
use prismadesk_proto::{
    CursorFastUpdate, CursorPixelFormat, CursorShapePayload, DirtyRect, DisplayDescriptor,
    DisplayTopology,
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("DXGI / WGC initialization failed: {0}")]
    InitFailed(String),
    #[error("capture target not found: {0:?}")]
    TargetNotFound(CaptureTarget),
    #[error("DXGI output duplication lost (mode change or UAC desktop switch); re-acquire required")]
    AccessLost,
    #[error("Win32 / COM error: {0}")]
    Platform(String),
}

/// Logical capture source: either a full monitor (physical or IDD virtual) or a single Seamless App HWND.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CaptureTarget {
    DesktopDisplay { display_id: u32 },
    SeamlessWindow { hwnd: u64, borderless_win11: bool },
}

/// Zero-copy GPU VRAM texture pointer (on Windows DXGI/WGC) or CPU BGRA buffer (for synthetic tests).
#[derive(Debug, Clone)]
pub enum CapturedPixelSource {
    /// Raw `ID3D11Texture2D*` interface pointer residing in GPU VRAM (zero CPU readback).
    /// Lifetime is owned by the capture backend's persistent staging texture until the next capture tick.
    GpuD3d11Texture {
        raw_texture_ptr: usize,
        raw_device_ptr: usize,
    },
    /// Tightly packed BGRA8888 buffer (`width * height * 4` bytes) for synthetic tests & non-Windows simulation.
    CpuBgra(Vec<u8>),
}

/// Output of one zero-copy capture cycle.
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub surface_id: u64,
    pub width: u32,
    pub height: u32,
    pub frame_seq: u64,
    pub capture_timestamp_us: u64,
    pub dirty_rects: Vec<DirtyRect>,
    /// Decoupled 0ms hardware cursor update extracted directly from DXGI metadata.
    pub cursor_update: Option<CursorFastUpdate>,
    pub pixels: CapturedPixelSource,
}

/// Computes a deterministic 64-bit shape hash using `crc32fast` over cursor metadata + bitmap bytes
/// so cursor bitmaps are transmitted only when the OS cursor icon actually changes!
#[derive(Debug, Default, Clone)]
pub struct CursorShapeCache {
    last_sent_hash: Option<u64>,
    cached_shape_hashes: Vec<u64>,
}

impl CursorShapeCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn hash_shape(shape: &CursorShapePayload) -> u64 {
        let mut h_lo = Crc32Hasher::new();
        h_lo.update(&[shape.format as u8]);
        h_lo.update(&shape.width.to_le_bytes());
        h_lo.update(&shape.height.to_le_bytes());
        h_lo.update(&shape.hotspot_x.to_le_bytes());
        h_lo.update(&shape.hotspot_y.to_le_bytes());
        h_lo.update(&shape.pixels);
        let lo = h_lo.finalize() as u64;

        let mut h_hi = Crc32Hasher::new_with_initial(0x9E37_79B9);
        h_hi.update(&shape.pixels);
        h_hi.update(&shape.width.to_be_bytes());
        h_hi.update(&shape.height.to_be_bytes());
        let hi = h_hi.finalize() as u64;

        (hi << 32) | lo
    }

    /// Builds a `CursorFastUpdate`. If `shape` hashes to the exact same icon as already sent,
    /// `CursorFastUpdate.shape` is automatically omitted (`None`) to keep updates ~32 bytes!
    pub fn build_update(
        &mut self,
        surface_id: u64,
        x: i32,
        y: i32,
        visible: bool,
        new_shape: Option<CursorShapePayload>,
    ) -> CursorFastUpdate {
        match new_shape {
            Some(payload) => {
                let hash = Self::hash_shape(&payload);
                let already_known = self.cached_shape_hashes.contains(&hash);
                self.last_sent_hash = Some(hash);
                if !already_known {
                    if self.cached_shape_hashes.len() >= 64 {
                        self.cached_shape_hashes.remove(0);
                    }
                    self.cached_shape_hashes.push(hash);
                    CursorFastUpdate {
                        surface_id,
                        x,
                        y,
                        visible,
                        shape_hash: hash,
                        shape: Some(payload),
                    }
                } else {
                    CursorFastUpdate {
                        surface_id,
                        x,
                        y,
                        visible,
                        shape_hash: hash,
                        shape: None,
                    }
                }
            }
            None => CursorFastUpdate {
                surface_id,
                x,
                y,
                visible,
                shape_hash: self.last_sent_hash.unwrap_or(0),
                shape: None,
            },
        }
    }

    pub fn clear(&mut self) {
        self.last_sent_hash = None;
        self.cached_shape_hashes.clear();
    }
}

/// Abstract frame capture backend implemented by DXGI/WGC on Windows and synthetic 4K pattern generator for tests.
pub trait FrameCaptureBackend: Send {
    fn enumerate_displays(&self) -> Result<DisplayTopology, CaptureError>;
    fn capture_next_frame(
        &mut self,
        target: CaptureTarget,
        timeout_ms: u32,
    ) -> Result<Option<CapturedFrame>, CaptureError>;
    fn reconfigure_target(&mut self, target: CaptureTarget) -> Result<(), CaptureError>;

    /// Returns a decoupled hardware-cursor update that exists without a new desktop image:
    /// the initial cursor state on a static screen, a pointer-only DXGI frame, or a low-rate
    /// keepalive so a client that missed a UDP cursor packet recovers without mouse movement.
    /// Backends without an independent cursor source return `None`.
    fn take_cursor_update(&mut self, _surface_id: u64) -> Option<CursorFastUpdate> {
        None
    }
}

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

/// Cross-platform synthetic 4K/custom-resolution subpixel ClearType test-pattern generator.
/// Emits alternating 1px high-chroma RGB subpixel stripes, dirty rect metadata, and cached cursor updates
/// so the full streaming, shader, and encoder pipeline can be tested deterministically on macOS & CI.
pub struct SyntheticTestCaptureBackend {
    displays: Vec<DisplayDescriptor>,
    frame_seq: u64,
    cursor_cache: CursorShapeCache,
    active_target: CaptureTarget,
    pattern_width: u32,
    pattern_height: u32,
}

impl SyntheticTestCaptureBackend {
    pub fn new(width: u32, height: u32, gpu_adapter_name: impl Into<String>) -> Self {
        let gpu = gpu_adapter_name.into();
        let primary = DisplayDescriptor {
            display_id: 0,
            name: r"\\.\DISPLAY1".into(),
            gpu_adapter_name: gpu,
            is_primary: true,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x: 0,
            desktop_y: 0,
            width,
            height,
            refresh_hz: 120,
            dpi_scale_percent: 150,
            hdr_enabled: false,
        };
        Self {
            displays: vec![primary],
            frame_seq: 0,
            cursor_cache: CursorShapeCache::new(),
            active_target: CaptureTarget::DesktopDisplay { display_id: 0 },
            pattern_width: width,
            pattern_height: height,
        }
    }

    /// Multi-display variant: one `DisplayDescriptor` per `(width, height)` entry (ids `0..n`),
    /// arranged left to right in the virtual desktop.
    pub fn new_multi(sizes: &[(u32, u32)], gpu_adapter_name: impl Into<String>) -> Self {
        let gpu = gpu_adapter_name.into();
        let mut desktop_x = 0i32;
        let displays = sizes
            .iter()
            .enumerate()
            .map(|(index, &(width, height))| {
                let descriptor = DisplayDescriptor {
                    display_id: index as u32,
                    name: format!(r"\\.\DISPLAY{}", index + 1),
                    gpu_adapter_name: gpu.clone(),
                    is_primary: index == 0,
                    is_virtual_idd: false,
                    is_seamless_sandbox: false,
                    desktop_x,
                    desktop_y: 0,
                    width,
                    height,
                    refresh_hz: 120,
                    dpi_scale_percent: 150,
                    hdr_enabled: false,
                };
                desktop_x += width as i32;
                descriptor
            })
            .collect();
        let (pattern_width, pattern_height) = sizes.first().copied().unwrap_or((1920, 1080));
        Self {
            displays,
            frame_seq: 0,
            cursor_cache: CursorShapeCache::new(),
            active_target: CaptureTarget::DesktopDisplay { display_id: 0 },
            pattern_width,
            pattern_height,
        }
    }

    pub fn new_4k_rtx5070ti() -> Self {
        Self::new(3840, 2160, "NVIDIA GeForce RTX 5070 Ti")
    }

    /// Generates a compact high-contrast subpixel test pattern in BGRA8 format.
    pub fn generate_subpixel_bgra(width: u32, height: u32, frame_seq: u64) -> Vec<u8> {
        let w = width as usize;
        let h = height as usize;
        let mut buf = vec![0u8; w * h * 4];
        let shift = (frame_seq % 16) as usize;
        for y in 0..h {
            for x in 0..w {
                let idx = (y * w + x) * 4;
                // 1px alternating R/G/B subpixel bars on dark editor background (worst-case for 4:2:0!)
                let (r, g, b) = match (x + shift) % 6 {
                    0 => (240u8, 32u8, 32u8),
                    1 => (32u8, 240u8, 32u8),
                    2 => (32u8, 128u8, 250u8),
                    3 => (245u8, 245u8, 245u8),
                    4 => (24u8, 24u8, 28u8),
                    _ => (250u8, 200u8, 40u8),
                };
                buf[idx] = b;
                buf[idx + 1] = g;
                buf[idx + 2] = r;
                buf[idx + 3] = 255;
            }
        }
        buf
    }

    fn default_arrow_cursor() -> CursorShapePayload {
        // 4x4 synthetic RGBA8 pointer shape
        let mut pixels = vec![0u8; 4 * 4 * 4];
        for i in 0..16 {
            pixels[i * 4] = 255;
            pixels[i * 4 + 1] = 255;
            pixels[i * 4 + 2] = 255;
            pixels[i * 4 + 3] = if i % 4 <= i / 4 { 255 } else { 0 };
        }
        CursorShapePayload {
            format: CursorPixelFormat::Rgba8,
            width: 4,
            height: 4,
            hotspot_x: 0,
            hotspot_y: 0,
            pixels,
        }
    }
}

impl FrameCaptureBackend for SyntheticTestCaptureBackend {
    fn enumerate_displays(&self) -> Result<DisplayTopology, CaptureError> {
        Ok(DisplayTopology {
            displays: self.displays.clone(),
            privacy_blank_screen: false,
        })
    }

    fn capture_next_frame(
        &mut self,
        target: CaptureTarget,
        _timeout_ms: u32,
    ) -> Result<Option<CapturedFrame>, CaptureError> {
        self.active_target = target;
        self.frame_seq += 1;

        let (surface_id, width, height) = match target {
            CaptureTarget::DesktopDisplay { display_id } => {
                let d = self
                    .displays
                    .iter()
                    .find(|d| d.display_id == display_id)
                    .unwrap_or(&self.displays[0]);
                (display_id as u64, self.pattern_width.min(d.width), self.pattern_height.min(d.height))
            }
            CaptureTarget::SeamlessWindow { hwnd, .. } => {
                (hwnd, self.pattern_width.min(1280), self.pattern_height.min(720))
            }
        };

        let bgra = Self::generate_subpixel_bgra(width, height, self.frame_seq);
        let cursor_x = ((self.frame_seq * 17) % width.max(1) as u64) as i32;
        let cursor_y = ((self.frame_seq * 11) % height.max(1) as u64) as i32;

        // First frame supplies cursor bitmap; subsequent frames pass same shape so cache omits bitmap!
        let cursor_update = Some(self.cursor_cache.build_update(
            surface_id,
            cursor_x,
            cursor_y,
            true,
            Some(Self::default_arrow_cursor()),
        ));

        Ok(Some(CapturedFrame {
            surface_id,
            width,
            height,
            frame_seq: self.frame_seq,
            capture_timestamp_us: now_us(),
            dirty_rects: vec![DirtyRect {
                x: 0,
                y: 0,
                width,
                height,
            }],
            cursor_update,
            pixels: CapturedPixelSource::CpuBgra(bgra),
        }))
    }

    fn reconfigure_target(&mut self, target: CaptureTarget) -> Result<(), CaptureError> {
        self.active_target = target;
        Ok(())
    }
}

/// Configuration for Windows Graphics Capture (WGC) Seamless RemoteApp single-window capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WgcWindowCaptureConfig {
    pub hwnd: u64,
    /// On Windows 11 21H2+, disables the yellow capture border via `GraphicsCaptureSession::SetIsBorderRequired(false)`.
    pub disable_win11_yellow_border: bool,
    /// Hide cursor in video stream because PrismaDesk delivers hardware cursor over 0ms `CursorFastPath`.
    pub capture_cursor_in_video: bool,
}

#[cfg(windows)]
pub mod windows_dxgi {
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::ffi::c_void;

    use prismadesk_proto::{
        CursorFastUpdate, CursorPixelFormat, CursorShapePayload, DirtyRect, DisplayDescriptor,
        DisplayTopology,
    };
    use tracing::{debug, info, warn};
    use windows::Graphics::Capture::GraphicsCaptureSession;
    use windows::Win32::Foundation::{HMODULE, LUID, POINT, RECT};
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device,
        ID3D11DeviceContext, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_MORE_DATA, DXGI_ERROR_WAIT_TIMEOUT,
        DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
        DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
        DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1,
        IDXGIOutputDuplication, IDXGIResource,
    };
    use windows::Win32::Graphics::Gdi::{
        BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DEVMODEW, DIB_RGB_COLORS,
        DeleteDC, DeleteObject, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS,
        EnumDisplaySettingsExW, GetDIBits, GetObjectW, HGDIOBJ, HMONITOR,
        MONITOR_DEFAULTTONEAREST, MonitorFromRect,
    };
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
        SetProcessDpiAwarenessContext,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CURSOR_SHOWING, CURSORINFO, CURSORINFO_FLAGS, GetCursorInfo, GetCursorPos, GetIconInfo,
        HCURSOR, HICON, ICONINFO,
    };
    use windows::core::{Interface, PCWSTR};

    use super::{
        CaptureError, CaptureTarget, CapturedFrame, CapturedPixelSource, CursorShapeCache,
        FrameCaptureBackend, WgcWindowCaptureConfig, now_us,
    };

    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenInputDesktop(flags: u32, inherit: i32, desired_access: u32) -> *mut c_void;
        fn SetThreadDesktop(desktop: *mut c_void) -> i32;
        fn CloseDesktop(desktop: *mut c_void) -> i32;
    }

    /// Re-binds the calling thread onto the active input desktop (`WinSta0\Default` or
    /// `WinSta0\Winlogon`) so DXGI `DuplicateOutput` seamlessly follows Lock Screen, Login, and
    /// UAC transitions without disconnecting.
    fn sync_thread_to_input_desktop() {
        const GENERIC_ALL: u32 = 0x1000_0000;
        const DESKTOP_SWITCHDESKTOP: u32 = 0x0100;
        unsafe {
            let desk = OpenInputDesktop(0, 0, GENERIC_ALL | DESKTOP_SWITCHDESKTOP);
            if !desk.is_null() {
                let _ = SetThreadDesktop(desk);
                let _ = CloseDesktop(desk);
            }
        }
    }

    /// Extracts an `HCURSOR` icon into the wire cursor format via `GetIconInfo` + `GetDIBits`.
    /// Color cursors become RGBA8 (icon alpha, AND mask applied); classic monochrome cursors are
    /// passed through as raw AND/XOR mask rows.
    fn read_cursor_icon_shape(cursor: HCURSOR) -> Option<CursorShapePayload> {
        unsafe {
            let mut icon = ICONINFO::default();
            if GetIconInfo(HICON(cursor.0), &mut icon).is_err() {
                return None;
            }
            let has_color = !icon.hbmColor.is_invalid();
            let source = if has_color { icon.hbmColor } else { icon.hbmMask };
            let mut bm = BITMAP::default();
            let got = GetObjectW(
                HGDIOBJ(source.0),
                std::mem::size_of::<BITMAP>() as i32,
                Some(&mut bm as *mut BITMAP as *mut c_void),
            ) != 0;

            let mut result = None;
            if got && bm.bmWidth > 0 && bm.bmHeight > 0 {
                let width = bm.bmWidth as u32;
                let rows = bm.bmHeight as u32;
                // A null HDC means "compatible with the current screen".
                let hdc = CreateCompatibleDC(None);
                if !hdc.is_invalid() {
                    let mut bmi = BITMAPINFO::default();
                    bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
                    bmi.bmiHeader.biWidth = width as i32;
                    bmi.bmiHeader.biHeight = -(rows as i32); // top-down rows
                    bmi.bmiHeader.biPlanes = 1;
                    bmi.bmiHeader.biBitCount = 32;
                    bmi.bmiHeader.biCompression = 0; // BI_RGB

                    let mut color = vec![0u8; (width * rows * 4) as usize];
                    let color_lines = if has_color {
                        GetDIBits(
                            hdc,
                            icon.hbmColor,
                            0,
                            rows,
                            Some(color.as_mut_ptr() as *mut c_void),
                            &mut bmi,
                            DIB_RGB_COLORS,
                        )
                    } else {
                        0
                    };

                    bmi.bmiHeader.biBitCount = 1;
                    let mask_stride = width.div_ceil(32) * 4;
                    let mut mask = vec![0u8; (mask_stride * rows) as usize];
                    let mask_lines = GetDIBits(
                        hdc,
                        icon.hbmMask,
                        0,
                        rows,
                        Some(mask.as_mut_ptr() as *mut c_void),
                        &mut bmi,
                        DIB_RGB_COLORS,
                    );

                    if has_color && color_lines > 0 && mask_lines > 0 {
                        let mut rgba = Vec::with_capacity((width * rows * 4) as usize);
                        for y in 0..rows {
                            for x in 0..width {
                                let i = ((y * width + x) * 4) as usize;
                                let mask_bit =
                                    (mask[(y * mask_stride + x / 8) as usize] >> (7 - (x % 8))) & 1;
                                let alpha = color[i + 3];
                                // AND = 1 means "keep the screen" (transparent); alpha = 0 with
                                // AND = 0 is the legacy XOR/invert pixel, rendered as opaque black.
                                if alpha == 0 && mask_bit == 0 {
                                    rgba.extend_from_slice(&[0, 0, 0, 255]);
                                } else {
                                    rgba.extend_from_slice(&[color[i + 2], color[i + 1], color[i], alpha]);
                                }
                            }
                        }
                        result = Some(CursorShapePayload {
                            format: CursorPixelFormat::Rgba8,
                            width: width.min(u16::MAX as u32) as u16,
                            height: rows.min(u16::MAX as u32) as u16,
                            hotspot_x: icon.xHotspot.min(u16::MAX as u32) as u16,
                            hotspot_y: icon.yHotspot.min(u16::MAX as u32) as u16,
                            pixels: rgba,
                        });
                    } else if !has_color && mask_lines > 0 {
                        // Monochrome cursor: hbmMask stacks the AND rows above the XOR rows.
                        result = Some(CursorShapePayload {
                            format: CursorPixelFormat::MonochromeAndXor,
                            width: width.min(u16::MAX as u32) as u16,
                            height: (rows / 2).min(u16::MAX as u32) as u16,
                            hotspot_x: icon.xHotspot.min(u16::MAX as u32) as u16,
                            hotspot_y: icon.yHotspot.min(u16::MAX as u32) as u16,
                            pixels: mask,
                        });
                    }
                    let _ = DeleteDC(hdc);
                }
            }

            // GetIconInfo hands ownership of both bitmaps to the caller.
            let _ = DeleteObject(HGDIOBJ(icon.hbmMask.0));
            let _ = DeleteObject(HGDIOBJ(icon.hbmColor.0));
            result
        }
    }

    /// Per-session cursor fast-path state (one mouse cursor spans the whole desktop).
    struct CursorState {
        cache: CursorShapeCache,
        ever_sent: bool,
        shape_ever_sent: bool,
        last_sent_us: u64,
    }

    impl CursorState {
        fn new() -> Self {
            Self {
                cache: CursorShapeCache::new(),
                ever_sent: false,
                shape_ever_sent: false,
                last_sent_us: 0,
            }
        }
    }

    /// Independent capture state of one display.
    struct OutputCapture {
        duplication: IDXGIOutputDuplication,
        /// Populated only when this output lives on a different DXGI adapter than `self.device`
        /// (e.g. an indirect virtual display adapter paired with an NVIDIA discrete encoder GPU).
        foreign_adapter: Option<(ID3D11Device, ID3D11DeviceContext, Option<ID3D11Texture2D>)>,
        persistent_tex: Option<ID3D11Texture2D>,
        persistent_size: (u32, u32),
        frame_seq: u64,
        pointer_shape_buf: Vec<u8>,
        dirty_rect_buf: Vec<RECT>,
    }

    impl OutputCapture {
        fn ensure_texture(
            &mut self,
            device: &ID3D11Device,
            width: u32,
            height: u32,
        ) -> Result<(), CaptureError> {
            if self.persistent_tex.is_some() && self.persistent_size == (width, height) {
                return Ok(());
            }
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let tex = unsafe {
                let mut t = None;
                device
                    .CreateTexture2D(&desc, None, Some(&mut t))
                    .map_err(|e| CaptureError::Platform(format!("CreateTexture2D VRAM copy: {e}")))?;
                t.ok_or_else(|| CaptureError::Platform("null persistent VRAM texture".into()))?
            };
            self.persistent_tex = Some(tex);
            self.persistent_size = (width, height);
            Ok(())
        }
    }

    /// Real Windows zero-copy DXGI Output Duplication capture engine: one independent
    /// duplication and persistent VRAM texture per display, so every output can be its own track.
    pub struct DxgiWgcCaptureBackend {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        primary_luid: LUID,
        outputs: BTreeMap<u32, OutputCapture>,
        /// Desktop rectangle per display id (from the last enumeration), for cursor surface lookup.
        display_rects: RefCell<Vec<(u32, RECT)>>,
        /// Time of the last bind-failure warning per display, to keep logs readable.
        bind_failures: BTreeMap<u32, std::time::Instant>,
        wgc_config: Option<WgcWindowCaptureConfig>,
        cursor: CursorState,
        /// Cursor updates from pointer-only frames, keyed by display id.
        pending_cursors: BTreeMap<u32, CursorFastUpdate>,
    }

    // SAFETY: D3D11 device & immediate context access is serialized via `&mut self` on the capture thread.
    unsafe impl Send for DxgiWgcCaptureBackend {}

    impl DxgiWgcCaptureBackend {
        pub fn new(initial_display_id: u32) -> Result<Self, CaptureError> {
            let _ = unsafe {
                SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
            };
            sync_thread_to_input_desktop();

            let factory: IDXGIFactory1 = unsafe {
                CreateDXGIFactory1()
                    .map_err(|e| CaptureError::InitFailed(format!("CreateDXGIFactory1: {e}")))?
            };

            // Pick the NVIDIA hardware encoder GPU (`0x10DE`) first (preferring one with outputs),
            // otherwise the adapter with outputs and largest VRAM, falling back to adapter 0.
            let mut best_adapter: Option<(IDXGIAdapter1, LUID, u32)> = None;
            let mut idx = 0u32;
            while let Ok(candidate) = unsafe { factory.EnumAdapters1(idx) } {
                if let Ok(desc) = unsafe { candidate.GetDesc1() } {
                    let has_outputs = unsafe { candidate.EnumOutputs(0) }.is_ok();
                    let is_nvidia = desc.VendorId == 0x10DE;
                    let vram_mb = (desc.DedicatedVideoMemory / (1024 * 1024)).min(0xFFFF) as u32;
                    let score = (u32::from(is_nvidia) << 24)
                        | (u32::from(has_outputs) << 20)
                        | vram_mb;
                    if best_adapter.as_ref().is_none_or(|(_, _, s)| score > *s) {
                        best_adapter = Some((candidate, desc.AdapterLuid, score));
                    }
                }
                idx += 1;
            }

            let (adapter, primary_luid) = match best_adapter {
                Some((a, luid, _)) => (a, luid),
                None => {
                    let a = unsafe {
                        factory
                            .EnumAdapters1(0)
                            .map_err(|e| CaptureError::InitFailed(format!("EnumAdapters1(0): {e}")))?
                    };
                    let luid = unsafe { a.GetDesc1() }.map(|d| d.AdapterLuid).unwrap_or_default();
                    (a, luid)
                }
            };

            let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            unsafe {
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .map_err(|e| CaptureError::InitFailed(format!("D3D11CreateDevice: {e}")))?;
            }

            let device =
                device.ok_or_else(|| CaptureError::InitFailed("null ID3D11Device".into()))?;
            let context = context
                .ok_or_else(|| CaptureError::InitFailed("null ID3D11DeviceContext".into()))?;

            let mut backend = Self {
                device,
                context,
                primary_luid,
                outputs: BTreeMap::new(),
                display_rects: RefCell::new(Vec::new()),
                bind_failures: BTreeMap::new(),
                wgc_config: None,
                cursor: CursorState::new(),
                pending_cursors: BTreeMap::new(),
            };

            if let Err(err) = backend.bind_dxgi_output(initial_display_id) {
                warn!("initial DXGI output bind deferred: {err}");
            }
            Ok(backend)
        }

        pub fn d3d11_device(&self) -> &ID3D11Device {
            &self.device
        }

        pub fn d3d11_context(&self) -> &ID3D11DeviceContext {
            &self.context
        }

        /// Copies a GPU VRAM `CapturedFrame` texture into a CPU BGRA8 buffer (`width * height * 4`)
        /// via a temporary D3D11 staging texture (used by automated Win32 Privacy Curtain verification).
        pub fn readback_captured_frame_bgra(
            &self,
            frame: &CapturedFrame,
        ) -> Result<Vec<u8>, CaptureError> {
            match &frame.pixels {
                CapturedPixelSource::CpuBgra(buf) => Ok(buf.clone()),
                CapturedPixelSource::GpuD3d11Texture {
                    raw_texture_ptr, ..
                } => {
                    if *raw_texture_ptr == 0 {
                        return Err(CaptureError::Platform("null GPU texture pointer".into()));
                    }
                    let src_tex = unsafe {
                        let borrowed = ID3D11Texture2D::from_raw(*raw_texture_ptr as *mut c_void);
                        let owned = borrowed.clone();
                        std::mem::forget(borrowed);
                        owned
                    };
                    let sdesc = D3D11_TEXTURE2D_DESC {
                        Width: frame.width,
                        Height: frame.height,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_STAGING,
                        BindFlags: 0,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        MiscFlags: 0,
                    };
                    let mut staging = None;
                    unsafe { self.device.CreateTexture2D(&sdesc, None, Some(&mut staging)) }
                        .map_err(|e| CaptureError::Platform(format!("CreateTexture2D staging: {e}")))?;
                    let staging = staging.ok_or_else(|| {
                        CaptureError::Platform("null readback staging texture".into())
                    })?;
                    unsafe {
                        self.context.CopyResource(&staging, &src_tex);
                    }
                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    unsafe {
                        self.context
                            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    }
                    .map_err(|e| CaptureError::Platform(format!("Map staging: {e}")))?;

                    let row_bytes = (frame.width as usize) * 4;
                    let pitch = mapped.RowPitch as usize;
                    let base = mapped.pData as *const u8;
                    let mut bgra = Vec::with_capacity(row_bytes * (frame.height as usize));
                    for y in 0..(frame.height as usize) {
                        let row =
                            unsafe { std::slice::from_raw_parts(base.add(y * pitch), row_bytes) };
                        bgra.extend_from_slice(row);
                    }
                    unsafe {
                        self.context.Unmap(&staging, 0);
                    }
                    Ok(bgra)
                }
            }
        }
    }

    /// Queries real physical pixel resolution, native refresh rate (`Hz`, supporting 160Hz–360Hz+),
    /// and effective per-monitor DPI scale (`100`–`500`%) for a Win32 display device (e.g. `\\.\DISPLAY1`).
    pub fn query_win32_display_mode_and_dpi(
        device_name: &str,
        fallback_rect: Option<RECT>,
        monitor_hint: Option<HMONITOR>,
    ) -> Option<(u32, u32, u16, u16)> {
        let wide_name: Vec<u16> = device_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let ok = unsafe {
            EnumDisplaySettingsExW(
                PCWSTR(wide_name.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut dm,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
            .as_bool()
        };
        if !ok && fallback_rect.is_none() {
            return None;
        }

        let (pos_x, pos_y) = if ok {
            unsafe {
                let p = dm.Anonymous1.Anonymous2.dmPosition;
                (p.x, p.y)
            }
        } else if let Some(r) = fallback_rect {
            (r.left, r.top)
        } else {
            (0, 0)
        };

        let width = if ok && dm.dmPelsWidth > 0 {
            dm.dmPelsWidth
        } else {
            let r = fallback_rect?;
            (r.right - r.left).max(1) as u32
        };

        let height = if ok && dm.dmPelsHeight > 0 {
            dm.dmPelsHeight
        } else {
            let r = fallback_rect?;
            (r.bottom - r.top).max(1) as u32
        };

        let refresh_hz = if ok && dm.dmDisplayFrequency > 1 {
            dm.dmDisplayFrequency.min(1000) as u16
        } else {
            60
        };

        let probe_rect = fallback_rect.unwrap_or(RECT {
            left: pos_x,
            top: pos_y,
            right: pos_x + width as i32,
            bottom: pos_y + height as i32,
        });
        let hmon = match monitor_hint {
            Some(m) if !m.is_invalid() => m,
            _ => unsafe { MonitorFromRect(&probe_rect, MONITOR_DEFAULTTONEAREST) },
        };

        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        let dpi_scale_percent = if !hmon.is_invalid()
            && unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.is_ok()
            && dpi_x > 0
        {
            ((dpi_x * 100 + 48) / 96).clamp(100, 500) as u16
        } else {
            100
        };

        Some((width, height, refresh_hz, dpi_scale_percent))
    }

    impl CursorState {
        /// Low-rate cursor keepalive (4 Hz) so a client that joined late or lost a UDP cursor
        /// packet re-synchronizes position and shape without waiting for the mouse to move.
        const KEEPALIVE_INTERVAL_US: u64 = 250_000;

        fn keepalive_due(&self) -> bool {
            now_us().saturating_sub(self.last_sent_us) >= Self::KEEPALIVE_INTERVAL_US
        }

        fn finish(
            &mut self,
            surface_id: u64,
            x: i32,
            y: i32,
            visible: bool,
            shape: Option<CursorShapePayload>,
        ) -> CursorFastUpdate {
            if shape.is_some() {
                self.shape_ever_sent = true;
            }
            self.ever_sent = true;
            self.last_sent_us = now_us();
            self.cache
                .build_update(surface_id, x, y, visible, shape)
        }

        /// Reads the current pointer shape from an acquired DXGI frame. Must run between
        /// `AcquireNextFrame` and `ReleaseFrame`; `hint_size` is `PointerShapeBufferSize`.
        fn read_dxgi_pointer_shape(
            dupl: &IDXGIOutputDuplication,
            hint_size: u32,
            buf: &mut Vec<u8>,
        ) -> Option<CursorShapePayload> {
            // The first shape read of a session has no DXGI size hint, so start with a
            // 256x256x4 buffer and grow once if DXGI reports DXGI_ERROR_MORE_DATA.
            let mut capacity = (hint_size as usize).max(256 * 256 * 4);
            for _ in 0..2 {
                buf.resize(capacity, 0);
                let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
                let mut required = 0u32;
                let res = unsafe {
                    dupl.GetFramePointerShape(
                        buf.len() as u32,
                        buf.as_mut_ptr() as *mut c_void,
                        &mut required,
                        &mut shape_info,
                    )
                };
                match res {
                    Ok(()) => {
                        let format = match shape_info.Type {
                            t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 => {
                                CursorPixelFormat::MonochromeAndXor
                            }
                            t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 => {
                                CursorPixelFormat::MaskedColor
                            }
                            t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32 => {
                                CursorPixelFormat::Rgba8
                            }
                            _ => CursorPixelFormat::Rgba8,
                        };
                        let width = shape_info.Width as u16;
                        let height = shape_info.Height as u16;
                        let expected = match format {
                            CursorPixelFormat::MonochromeAndXor => {
                                ((width as usize + 31) / 32) * 4 * (height as usize) * 2
                            }
                            _ => (width as usize) * (height as usize) * 4,
                        };
                        let len = if required > 0 {
                            required as usize
                        } else {
                            expected
                        }
                        .min(buf.len());
                        let raw = &buf[..len];
                        let pixels = match format {
                            // DXGI delivers 32bpp pointers as BGRA; the wire format is RGBA8.
                            CursorPixelFormat::Rgba8 | CursorPixelFormat::MaskedColor => {
                                let mut rgba = raw.to_vec();
                                for px in rgba.chunks_exact_mut(4) {
                                    px.swap(0, 2);
                                }
                                rgba
                            }
                            CursorPixelFormat::MonochromeAndXor => raw.to_vec(),
                        };
                        return Some(CursorShapePayload {
                            format,
                            width,
                            height,
                            hotspot_x: shape_info.HotSpot.x.max(0) as u16,
                            hotspot_y: shape_info.HotSpot.y.max(0) as u16,
                            pixels,
                        });
                    }
                    Err(err) if err.code() == DXGI_ERROR_MORE_DATA => {
                        capacity = (required as usize).max(capacity * 2);
                    }
                    Err(err) => {
                        debug!("GetFramePointerShape failed: {err}");
                        return None;
                    }
                }
            }
            None
        }

        /// Reads the live cursor from Win32 for the cases where DXGI has no acquired frame to read
        /// metadata from (static desktop at session start, or a keepalive tick).
        fn read_win32_cursor(with_shape: bool) -> Option<(i32, i32, bool, Option<CursorShapePayload>)> {
            let mut pos = POINT::default();
            if unsafe { GetCursorPos(&mut pos) }.is_err() {
                return None;
            }
            let mut info = CURSORINFO {
                cbSize: std::mem::size_of::<CURSORINFO>() as u32,
                flags: CURSORINFO_FLAGS(0),
                hCursor: HCURSOR(std::ptr::null_mut()),
                ptScreenPos: POINT::default(),
            };
            let visible = unsafe { GetCursorInfo(&mut info) }.is_ok()
                && (info.flags.0 & CURSOR_SHOWING.0) != 0;
            let shape = if with_shape && !info.hCursor.is_invalid() {
                read_cursor_icon_shape(info.hCursor)
            } else {
                None
            };
            Some((pos.x, pos.y, visible, shape))
        }

        /// Builds the cursor fast-path update for one acquired DXGI frame.
        fn extract(
            &mut self,
            dupl: &IDXGIOutputDuplication,
            frame_info: &DXGI_OUTDUPL_FRAME_INFO,
            surface_id: u64,
            is_desktop: bool,
            buf: &mut Vec<u8>,
        ) -> Option<CursorFastUpdate> {
            if frame_info.LastMouseUpdateTime != 0 {
                let want_shape = frame_info.PointerShapeBufferSize > 0 || !self.shape_ever_sent;
                let mut shape = if want_shape {
                    Self::read_dxgi_pointer_shape(dupl, frame_info.PointerShapeBufferSize, buf)
                } else {
                    None
                };
                if shape.is_none() && !self.shape_ever_sent {
                    shape = Self::read_win32_cursor(true).and_then(|snap| snap.3);
                }
                return Some(self.finish(
                    surface_id,
                    frame_info.PointerPosition.Position.x,
                    frame_info.PointerPosition.Position.y,
                    frame_info.PointerPosition.Visible.as_bool(),
                    shape,
                ));
            }

            if is_desktop && (!self.ever_sent || self.keepalive_due()) {
                let (x, y, visible, shape) = Self::read_win32_cursor(!self.shape_ever_sent)?;
                return Some(self.finish(surface_id, x, y, visible, shape));
            }
            None
        }

    }

    impl DxgiWgcCaptureBackend {
        /// Configures Win11 borderless WGC capture parameters for a single Seamless RemoteApp window.
        pub fn configure_wgc_window(&mut self, cfg: WgcWindowCaptureConfig) -> Result<(), CaptureError> {
            let wgc_supported = GraphicsCaptureSession::IsSupported().unwrap_or(false);
            info!(
                hwnd = cfg.hwnd,
                borderless = cfg.disable_win11_yellow_border,
                wgc_supported,
                "configured WGC seamless window capture target"
            );
            self.wgc_config = Some(cfg);
            Ok(())
        }

        fn bind_dxgi_output(&mut self, display_id: u32) -> Result<(), CaptureError> {
            if self.outputs.contains_key(&display_id) {
                return Ok(());
            }
            sync_thread_to_input_desktop();
            let factory: IDXGIFactory1 = unsafe {
                CreateDXGIFactory1()
                    .map_err(|e| CaptureError::Platform(format!("CreateDXGIFactory1: {e}")))?
            };

            let mut current_id = 0u32;
            let mut adapter_idx = 0u32;
            while let Ok(adapter) = unsafe { factory.EnumAdapters1(adapter_idx) } {
                let adapter_luid = unsafe { adapter.GetDesc1() }
                    .map(|d| d.AdapterLuid)
                    .unwrap_or_default();
                let same_adapter = adapter_luid.LowPart == self.primary_luid.LowPart
                    && adapter_luid.HighPart == self.primary_luid.HighPart;
                let mut output_idx = 0u32;
                while let Ok(output) = unsafe { adapter.EnumOutputs(output_idx) } {
                    if current_id == display_id {
                        let output1: IDXGIOutput1 = output.cast().map_err(|e| {
                            CaptureError::Platform(format!("cast IDXGIOutput1: {e}"))
                        })?;
                        let (dupl, foreign_adapter) = if same_adapter {
                            let d = unsafe {
                                output1.DuplicateOutput(&self.device).map_err(|e| {
                                    CaptureError::Platform(format!(
                                        "DuplicateOutput(display {display_id}): {e}"
                                    ))
                                })?
                            };
                            (d, None)
                        } else {
                            let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
                            let mut f_dev: Option<ID3D11Device> = None;
                            let mut f_ctx: Option<ID3D11DeviceContext> = None;
                            unsafe {
                                D3D11CreateDevice(
                                    &adapter,
                                    D3D_DRIVER_TYPE_UNKNOWN,
                                    HMODULE::default(),
                                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                                    Some(&feature_levels),
                                    D3D11_SDK_VERSION,
                                    Some(&mut f_dev),
                                    None,
                                    Some(&mut f_ctx),
                                )
                                .map_err(|e| {
                                    CaptureError::Platform(format!(
                                        "D3D11CreateDevice(foreign display {display_id}): {e}"
                                    ))
                                })?;
                            }
                            let f_dev = f_dev.ok_or_else(|| {
                                CaptureError::Platform("null foreign ID3D11Device".into())
                            })?;
                            let f_ctx = f_ctx.ok_or_else(|| {
                                CaptureError::Platform("null foreign ID3D11DeviceContext".into())
                            })?;
                            let d = unsafe {
                                output1.DuplicateOutput(&f_dev).map_err(|e| {
                                    CaptureError::Platform(format!(
                                        "DuplicateOutput(foreign display {display_id}): {e}"
                                    ))
                                })?
                            };
                            (d, Some((f_dev, f_ctx, None)))
                        };
                        self.outputs.insert(
                            display_id,
                            OutputCapture {
                                duplication: dupl,
                                foreign_adapter,
                                persistent_tex: None,
                                persistent_size: (0, 0),
                                frame_seq: 0,
                                pointer_shape_buf: Vec::new(),
                                dirty_rect_buf: Vec::new(),
                            },
                        );
                        self.bind_failures.remove(&display_id);
                        debug!(display_id, same_adapter, "bound IDXGIOutputDuplication");
                        return Ok(());
                    }
                    current_id += 1;
                    output_idx += 1;
                }
                adapter_idx += 1;
            }

            Err(CaptureError::TargetNotFound(
                CaptureTarget::DesktopDisplay { display_id },
            ))
        }

        /// Logs an output that cannot be duplicated at most once every 5 seconds per display.
        fn note_bind_failure(&mut self, display_id: u32, err: &CaptureError) {
            let now = std::time::Instant::now();
            let recently_logged = self
                .bind_failures
                .get(&display_id)
                .is_some_and(|at| now.duration_since(*at).as_secs() < 5);
            if !recently_logged {
                warn!(display_id, "DXGI output unavailable: {err}");
                self.bind_failures.insert(display_id, now);
            }
        }
    }

    impl FrameCaptureBackend for DxgiWgcCaptureBackend {
        fn enumerate_displays(&self) -> Result<DisplayTopology, CaptureError> {
            let factory: IDXGIFactory1 = unsafe {
                CreateDXGIFactory1()
                    .map_err(|e| CaptureError::Platform(format!("CreateDXGIFactory1: {e}")))?
            };

            self.display_rects.borrow_mut().clear();
            let mut displays = Vec::new();
            let mut display_id = 0u32;
            let mut adapter_idx = 0u32;

            while let Ok(adapter) = unsafe { factory.EnumAdapters1(adapter_idx) } {
                let adapter_desc = unsafe { adapter.GetDesc1() }.ok();
                let gpu_name = adapter_desc
                    .map(|d| {
                        let end = d
                            .Description
                            .iter()
                            .position(|&c| c == 0)
                            .unwrap_or(d.Description.len());
                        String::from_utf16_lossy(&d.Description[..end])
                    })
                    .unwrap_or_else(|| "Unknown GPU".into());

                let mut output_idx = 0u32;
                while let Ok(output) = unsafe { adapter.EnumOutputs(output_idx) } {
                    if let Ok(desc) = unsafe { output.GetDesc() } {
                        let name_end = desc
                            .DeviceName
                            .iter()
                            .position(|&c| c == 0)
                            .unwrap_or(desc.DeviceName.len());
                        let name = String::from_utf16_lossy(&desc.DeviceName[..name_end]);
                        let rect = desc.DesktopCoordinates;
                        let fallback_w = (rect.right - rect.left).max(1) as u32;
                        let fallback_h = (rect.bottom - rect.top).max(1) as u32;
                        let (width, height, refresh_hz, dpi_scale_percent) =
                            query_win32_display_mode_and_dpi(&name, Some(rect), Some(desc.Monitor))
                                .unwrap_or((fallback_w, fallback_h, 60, 100));
                        let is_primary = rect.left == 0 && rect.top == 0;
                        let is_virtual_idd = gpu_name.contains("PrismaDesk")
                            || gpu_name.contains("Indirect")
                            || gpu_name.contains("IddSample");

                        displays.push(DisplayDescriptor {
                            display_id,
                            name,
                            gpu_adapter_name: gpu_name.clone(),
                            is_primary,
                            is_virtual_idd,
                            is_seamless_sandbox: false,
                            desktop_x: rect.left,
                            desktop_y: rect.top,
                            width,
                            height,
                            refresh_hz,
                            dpi_scale_percent,
                            hdr_enabled: false,
                        });
                        self.display_rects.borrow_mut().push((display_id, rect));
                        display_id += 1;
                    }
                    output_idx += 1;
                }
                adapter_idx += 1;
            }

            Ok(DisplayTopology {
                displays,
                privacy_blank_screen: false,
            })
        }

        fn capture_next_frame(
            &mut self,
            target: CaptureTarget,
            timeout_ms: u32,
        ) -> Result<Option<CapturedFrame>, CaptureError> {
            // WGC window capture is not implemented: a window target falls back to the primary output.
            let (display_id, surface_id, is_desktop) = match target {
                CaptureTarget::DesktopDisplay { display_id } => {
                    (display_id, display_id as u64, true)
                }
                CaptureTarget::SeamlessWindow { hwnd, .. } => (0, hwnd, false),
            };

            if !self.outputs.contains_key(&display_id) {
                if let Err(err) = self.bind_dxgi_output(display_id) {
                    self.note_bind_failure(display_id, &err);
                    return Ok(None);
                }
            }

            let Self {
                outputs,
                device,
                context,
                cursor,
                pending_cursors,
                ..
            } = self;
            let Some(out) = outputs.get_mut(&display_id) else {
                return Ok(None);
            };

            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut desktop_res: Option<IDXGIResource> = None;

            let acquire_res = unsafe {
                out.duplication
                    .AcquireNextFrame(timeout_ms, &mut frame_info, &mut desktop_res)
            };
            if let Err(err) = acquire_res {
                if err.code() == DXGI_ERROR_WAIT_TIMEOUT {
                    // The desktop is static: no new frame, but the 0ms hardware-cursor fast path
                    // must still emit its 4 Hz keepalive so a remote client never loses the cursor.
                    let idle_info = DXGI_OUTDUPL_FRAME_INFO::default();
                    if let Some(cursor_update) = cursor.extract(
                        &out.duplication,
                        &idle_info,
                        surface_id,
                        is_desktop,
                        &mut out.pointer_shape_buf,
                    ) {
                        pending_cursors.insert(display_id, cursor_update);
                    }
                    return Ok(None);
                }
                if err.code() == DXGI_ERROR_ACCESS_LOST {
                    // Mode change / UAC desktop switch: drop this duplication; the next tick re-binds.
                    outputs.remove(&display_id);
                    debug!(display_id, "DXGI output duplication lost; will re-bind");
                    return Ok(None);
                }
                return Err(CaptureError::Platform(format!(
                    "AcquireNextFrame(display {display_id}): {err}"
                )));
            }

            // Extract dirty rects directly from DXGI metadata
            let mut dirty_rects = Vec::new();
            if frame_info.TotalMetadataBufferSize > 0 {
                let needed_rects =
                    (frame_info.TotalMetadataBufferSize as usize) / std::mem::size_of::<RECT>() + 1;
                out.dirty_rect_buf.resize(needed_rects, RECT::default());
                let mut required_bytes = 0u32;
                let ok = unsafe {
                    out.duplication.GetFrameDirtyRects(
                        (out.dirty_rect_buf.len() * std::mem::size_of::<RECT>()) as u32,
                        out.dirty_rect_buf.as_mut_ptr(),
                        &mut required_bytes,
                    )
                };
                if ok.is_ok() {
                    let count = (required_bytes as usize) / std::mem::size_of::<RECT>();
                    for r in &out.dirty_rect_buf[..count] {
                        dirty_rects.push(DirtyRect {
                            x: r.left,
                            y: r.top,
                            width: (r.right - r.left).max(0) as u32,
                            height: (r.bottom - r.top).max(0) as u32,
                        });
                    }
                }
            }

            // Decoupled hardware cursor: event-driven on pointer updates, plus the initial
            // state and a 4 Hz keepalive while the pointer is idle.
            let cursor_update = cursor.extract(
                &out.duplication,
                &frame_info,
                surface_id,
                is_desktop,
                &mut out.pointer_shape_buf,
            );

            // GPU-to-GPU zero-copy clone of the acquired desktop texture into this output's
            // persistent VRAM texture. Per DXGI docs, `AcquireNextFrame` still populates
            // `desktop_res` on pointer-only updates (`LastPresentTime == 0`), in which case the
            // surface has no new desktop image (and is blank right after `DuplicateOutput`).
            let mut out_frame = None;
            let has_desktop_image = frame_info.LastPresentTime != 0;
            if has_desktop_image
                && let Some(res) = desktop_res
            {
                if let Ok(src_tex) = res.cast::<ID3D11Texture2D>() {
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    unsafe { src_tex.GetDesc(&mut desc) };
                    out.ensure_texture(device, desc.Width, desc.Height)?;
                    let mut copied_ok = false;
                    if let Some((f_dev, f_ctx, staging_slot)) = out.foreign_adapter.as_mut() {
                        // Cross-adapter transfer (e.g. indirect virtual display -> NVIDIA NVENC GPU).
                        let need_staging = staging_slot.as_ref().is_none_or(|st| {
                            let mut sd = D3D11_TEXTURE2D_DESC::default();
                            unsafe { st.GetDesc(&mut sd) };
                            sd.Width != desc.Width || sd.Height != desc.Height
                        });
                        if need_staging {
                            let sdesc = D3D11_TEXTURE2D_DESC {
                                Width: desc.Width,
                                Height: desc.Height,
                                MipLevels: 1,
                                ArraySize: 1,
                                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                                Usage: D3D11_USAGE_STAGING,
                                BindFlags: 0,
                                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                                MiscFlags: 0,
                            };
                            let mut new_st = None;
                            if unsafe { f_dev.CreateTexture2D(&sdesc, None, Some(&mut new_st)) }.is_ok() {
                                *staging_slot = new_st;
                            }
                        }
                        if let (Some(staging), Some(dst_tex)) =
                            (staging_slot.as_ref(), out.persistent_tex.as_ref())
                        {
                            unsafe {
                                f_ctx.CopyResource(staging, &src_tex);
                                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                                if f_ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).is_ok() {
                                    context.UpdateSubresource(
                                        dst_tex,
                                        0,
                                        None,
                                        mapped.pData,
                                        mapped.RowPitch,
                                        mapped.RowPitch * desc.Height,
                                    );
                                    f_ctx.Unmap(staging, 0);
                                    copied_ok = true;
                                }
                            }
                        }
                    } else if let Some(dst_tex) = out.persistent_tex.as_ref() {
                        unsafe {
                            context.CopyResource(dst_tex, &src_tex);
                        }
                        copied_ok = true;
                    }
                    if copied_ok
                        && let Some(dst_tex) = out.persistent_tex.as_ref()
                    {
                        out.frame_seq += 1;
                        out_frame = Some(CapturedFrame {
                            surface_id,
                            width: desc.Width,
                            height: desc.Height,
                            frame_seq: out.frame_seq,
                            capture_timestamp_us: now_us(),
                            dirty_rects,
                            cursor_update: cursor_update.clone(),
                            pixels: CapturedPixelSource::GpuD3d11Texture {
                                raw_texture_ptr: dst_tex.as_raw() as usize,
                                raw_device_ptr: device.as_raw() as usize,
                            },
                        });
                    }
                }
            }

            let _ = unsafe { out.duplication.ReleaseFrame() };
            if out_frame.is_none() {
                if let Some(cursor) = cursor_update {
                    // Pointer-only frame (desktop image unchanged): keep it for `take_cursor_update`.
                    pending_cursors.insert(display_id, cursor);
                }
            }
            Ok(out_frame)
        }

        fn reconfigure_target(&mut self, target: CaptureTarget) -> Result<(), CaptureError> {
            match target {
                CaptureTarget::DesktopDisplay { display_id } => {
                    self.wgc_config = None;
                    self.bind_dxgi_output(display_id)
                }
                CaptureTarget::SeamlessWindow {
                    hwnd,
                    borderless_win11,
                } => self.configure_wgc_window(WgcWindowCaptureConfig {
                    hwnd,
                    disable_win11_yellow_border: borderless_win11,
                    capture_cursor_in_video: false,
                }),
            }
        }

        fn take_cursor_update(&mut self, surface_id: u64) -> Option<CursorFastUpdate> {
            let display_id = surface_id as u32;
            if let Some(pending) = self.pending_cursors.remove(&display_id) {
                return Some(pending);
            }
            if self.cursor.ever_sent && !self.cursor.keepalive_due() {
                return None;
            }
            let (x, y, visible, shape) =
                CursorState::read_win32_cursor(!self.cursor.shape_ever_sent)?;
            // One cursor spans the desktop: the update belongs to the display under the pointer.
            let surface = self
                .display_rects
                .borrow()
                .iter()
                .find(|(_, r)| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
                .map(|(id, _)| *id as u64)
                .unwrap_or(surface_id);
            Some(self.cursor.finish(surface, x, y, visible, shape))
        }
    }
}
