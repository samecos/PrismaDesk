//! Minimal Win32 GDI window that paints the newest decoded BGRA frame.

use std::ffi::c_void;
use std::path::Path;

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{
    GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, DIB_RGB_COLORS, EndPaint, HALFTONE, HBRUSH,
    InvalidateRect, PAINTSTRUCT, RGBQUAD, SRCCOPY, SetBrushOrgEx, SetStretchBltMode, StretchDIBits,
    UpdateWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW,
    DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetClientRect, GetSystemMetrics,
    GetWindowLongPtrW, GetWindowRect, HICON, IDC_ARROW, LoadCursorW, MSG, PM_REMOVE, PeekMessageW,
    PostQuitMessage, RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN, SW_SHOW, SetWindowLongPtrW,
    ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WM_DESTROY, WM_KEYDOWN, WM_NCCREATE, WM_PAINT,
    WM_QUIT, WNDCLASSEXW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};
use windows::core::{PCWSTR, w};

use crate::decoder::DecodedFrame;

const VK_ESCAPE_KEY: u32 = 0x1B;

/// A resizable window showing one remote display. Closing it (Esc or the close button) ends the
/// viewer.
pub struct ViewerWindow {
    hwnd: HWND,
    state: Box<WindowState>,
}

struct WindowState {
    frame: Option<DecodedFrame>,
}

impl ViewerWindow {
    /// Creates the window sized for a `src_width` x `src_height` picture, scaled down to fit
    /// the screen. Must be called on the thread that pumps the messages.
    pub fn create(title: &str, src_width: u32, src_height: u32) -> Result<Self> {
        // SAFETY: plain Win32 calls on the calling thread. `state` outlives the window because
        // `Drop` destroys the window before the Box is freed.
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let hmodule = GetModuleHandleW(None).context("GetModuleHandleW")?;
            let hinstance = HINSTANCE(hmodule.0);
            let class_name = w!("PrismaDeskViewerWindow");
            let window_class = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: HICON::default(),
                hCursor: LoadCursorW(None, IDC_ARROW).context("LoadCursorW")?,
                // No background brush: the picture covers the whole client area, so there is
                // nothing to erase and no flicker.
                hbrBackground: HBRUSH::default(),
                lpszMenuName: PCWSTR::null(),
                lpszClassName: class_name,
                hIconSm: HICON::default(),
            };
            if RegisterClassExW(&window_class) == 0 {
                bail!("RegisterClassExW failed: {:?}", GetLastError());
            }

            let (client_width, client_height) = fit_client_size(src_width, src_height);
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: client_width,
                bottom: client_height,
            };
            let _ = AdjustWindowRectEx(
                &mut rect,
                WS_OVERLAPPEDWINDOW,
                false,
                WINDOW_EX_STYLE::default(),
            );
            let outer_width = rect.right - rect.left;
            let outer_height = rect.bottom - rect.top;
            let x = ((GetSystemMetrics(SM_CXSCREEN) - outer_width) / 2).max(0);
            let y = ((GetSystemMetrics(SM_CYSCREEN) - outer_height) / 2).max(0);

            let title: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
            let mut state = Box::new(WindowState { frame: None });
            let state_ptr: *mut WindowState = &mut *state;
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class_name,
                PCWSTR(title.as_ptr()),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                x,
                y,
                outer_width,
                outer_height,
                None,
                None,
                hmodule,
                Some(state_ptr as *const c_void),
            )
            .context("CreateWindowExW")?;
            if hwnd.0.is_null() {
                bail!("CreateWindowExW returned a null window");
            }
            // WS_VISIBLE already shows the window, but a parent that started this process
            // hidden (scheduled task, hidden shell) makes that first show a no-op.
            let _ = ShowWindow(hwnd, SW_SHOW);
            Ok(Self { hwnd, state })
        }
    }

    /// Window rectangle `(left, top, right, bottom)` in screen pixels.
    pub fn window_rect(&self) -> (i32, i32, i32, i32) {
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        unsafe {
            let _ = GetWindowRect(self.hwnd, &mut rect);
        }
        (rect.left, rect.top, rect.right, rect.bottom)
    }

    /// Stores the frame as the picture to paint and repaints the window.
    pub fn set_frame(&mut self, frame: DecodedFrame) {
        self.state.frame = Some(frame);
        unsafe {
            let _ = InvalidateRect(self.hwnd, None, false);
            let _ = UpdateWindow(self.hwnd);
        }
    }

    /// Processes pending window messages; returns `false` once the window has been closed.
    pub fn pump(&mut self) -> bool {
        unsafe {
            let mut msg = MSG {
                hwnd: HWND::default(),
                message: 0,
                wParam: WPARAM(0),
                lParam: LPARAM(0),
                time: 0,
                pt: POINT::default(),
            };
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    self.hwnd = HWND::default();
                    return false;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        true
    }
}

impl Drop for ViewerWindow {
    fn drop(&mut self) {
        if !self.hwnd.0.is_null() {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let create = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
            // DefWindowProc takes the caption from the create struct; returning TRUE here
            // instead leaves the window without a title.
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowState;
        match msg {
            WM_PAINT => {
                if !state.is_null() {
                    paint(hwnd, &*state);
                }
                LRESULT(0)
            }
            WM_KEYDOWN if wparam.0 as u32 == VK_ESCAPE_KEY => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

unsafe fn paint(hwnd: HWND, state: &WindowState) {
    unsafe {
        let mut paint_struct = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut paint_struct);
        if let Some(frame) = state.frame.as_ref() {
            let mut client = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            let _ = GetClientRect(hwnd, &mut client);
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: frame.width as i32,
                    // Negative height = top-down rows, matching FFmpeg's `bgra` layout.
                    biHeight: -(frame.height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    biSizeImage: frame.pixels.len() as u32,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [RGBQUAD::default(); 1],
            };
            SetStretchBltMode(hdc, HALFTONE);
            let _ = SetBrushOrgEx(hdc, 0, 0, None);
            StretchDIBits(
                hdc,
                0,
                0,
                client.right - client.left,
                client.bottom - client.top,
                0,
                0,
                frame.width as i32,
                frame.height as i32,
                Some(frame.pixels.as_ptr() as *const c_void),
                &info,
                DIB_RGB_COLORS,
                SRCCOPY,
            );
        }
        let _ = EndPaint(hwnd, &paint_struct);
    }
}

/// Largest 1:1 client size that still fits 85% of the primary screen.
fn fit_client_size(src_width: u32, src_height: u32) -> (i32, i32) {
    let screen_width = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(1);
    let screen_height = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(1);
    let max_width = screen_width * 85 / 100;
    let max_height = screen_height * 85 / 100;
    let scale = (max_width as f64 / src_width.max(1) as f64)
        .min(max_height as f64 / src_height.max(1) as f64)
        .min(1.0);
    (
        ((src_width as f64) * scale) as i32,
        ((src_height as f64) * scale) as i32,
    )
}

/// Writes a decoded frame as a 32-bit bottom-up BMP (what GDI calls BI_RGB).
pub fn write_bmp(path: &Path, frame: &DecodedFrame) -> std::io::Result<()> {
    std::fs::write(path, encode_bmp(frame))
}

/// Encodes a decoded frame as a 32-bit bottom-up BMP (what GDI calls BI_RGB).
fn encode_bmp(frame: &DecodedFrame) -> Vec<u8> {
    const FILE_HEADER: usize = 14;
    const INFO_HEADER: usize = 40;
    let row_bytes = frame.width as usize * 4;
    let image_bytes = row_bytes * frame.height as usize;
    let mut out = Vec::with_capacity(FILE_HEADER + INFO_HEADER + image_bytes);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&((FILE_HEADER + INFO_HEADER + image_bytes) as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&((FILE_HEADER + INFO_HEADER) as u32).to_le_bytes());
    out.extend_from_slice(&(INFO_HEADER as u32).to_le_bytes());
    out.extend_from_slice(&(frame.width as i32).to_le_bytes());
    out.extend_from_slice(&(frame.height as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(image_bytes as u32).to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for row in (0..frame.height as usize).rev() {
        out.extend_from_slice(&frame.pixels[row * row_bytes..(row + 1) * row_bytes]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowTextW, SW_HIDE};

    #[test]
    fn window_keeps_its_title() {
        let window = ViewerWindow::create("PrismaDesk Viewer - unit test", 640, 360)
            .expect("create viewer window");
        unsafe {
            let _ = ShowWindow(window.hwnd, SW_HIDE);
        }
        let mut buffer = [0u16; 128];
        // SAFETY: the buffer is valid for `buffer.len()` UTF-16 units.
        let len = unsafe { GetWindowTextW(window.hwnd, &mut buffer) } as usize;
        assert_eq!(
            String::from_utf16_lossy(&buffer[..len]),
            "PrismaDesk Viewer - unit test"
        );
    }

    #[test]
    fn bmp_is_32_bit_bottom_up() {
        let frame = DecodedFrame {
            width: 2,
            height: 2,
            pixels: vec![
                1, 2, 3, 4, 5, 6, 7, 8, // top row
                9, 10, 11, 12, 13, 14, 15, 16, // bottom row
            ],
        };
        let bmp = encode_bmp(&frame);
        let u32_at =
            |offset: usize| u32::from_le_bytes(bmp[offset..offset + 4].try_into().unwrap());
        let i32_at =
            |offset: usize| i32::from_le_bytes(bmp[offset..offset + 4].try_into().unwrap());
        assert_eq!(&bmp[0..2], b"BM");
        assert_eq!(u32_at(2), 54 + 16, "file size");
        assert_eq!(u32_at(10), 54, "pixel data offset");
        assert_eq!(i32_at(18), 2, "width");
        assert_eq!(i32_at(22), 2, "positive height = bottom-up rows");
        assert_eq!(u16::from_le_bytes(bmp[28..30].try_into().unwrap()), 32);
        assert_eq!(&bmp[54..62], &[9, 10, 11, 12, 13, 14, 15, 16]);
        assert_eq!(&bmp[62..70], &[1, 2, 3, 4, 5, 6, 7, 8]);
    }
}
