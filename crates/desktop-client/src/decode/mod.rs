//! Video decoding for the connecting side.
//!
//! The network callback only hands encoded frames to a decoder thread; the thread converts each
//! decoded picture into an [`egui::ColorImage`] off the UI thread and publishes the newest picture
//! into a [`FrameSlot`] that the UI thread drains once per frame.

pub mod ffmpeg;
#[cfg(target_os = "macos")]
pub mod metal_csc;
#[cfg(windows)]
pub mod mf;
#[cfg(target_os = "macos")]
pub mod videotoolbox;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::thread::JoinHandle;
use std::time::Duration;

use parking_lot::Mutex;
#[cfg(windows)]
use tracing::warn;

use crate::viewer::EncodedChunk;

/// Byte channel order of a [`DecodedFrame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelOrder {
    /// Top-down `BGRA8888` (`width * height * 4` bytes).
    Bgra8,
    /// Top-down `RGBA8888` with opaque alpha (`width * height * 4` bytes).
    Rgba8,
}

/// A decoded top-down 32-bpp frame (`width * height * 4` bytes).
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    pub order: PixelOrder,
}

impl DecodedFrame {
    pub fn bgra(width: u32, height: u32, pixels: Vec<u8>) -> Self {
        Self {
            width,
            height,
            pixels,
            order: PixelOrder::Bgra8,
        }
    }

    pub fn rgba(width: u32, height: u32, pixels: Vec<u8>) -> Self {
        Self {
            width,
            height,
            pixels,
            order: PixelOrder::Rgba8,
        }
    }

    /// Converts the decoded byte buffer into an [`egui::ColorImage`] on the decoder thread so the
    /// UI main thread never stalls on per-pixel conversion.
    pub fn into_ready(mut self) -> ReadyFrame {
        let count = (self.width as usize).saturating_mul(self.height as usize);
        let pixels: Vec<egui::Color32> = match self.order {
            PixelOrder::Rgba8 => {
                let byte_len = count.saturating_mul(4);
                if self.pixels.len() >= byte_len && byte_len > 0 {
                    let mut out = Vec::<egui::Color32>::with_capacity(count);
                    // SAFETY: `egui::Color32` is `#[repr(C, align(4))]` wrapping `[u8; 4]` in
                    // premultiplied RGBA order, and `Rgba8` frames always carry opaque alpha = 255.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            self.pixels.as_ptr(),
                            out.as_mut_ptr().cast::<u8>(),
                            byte_len,
                        );
                        out.set_len(count);
                    }
                    out
                } else {
                    vec![egui::Color32::BLACK; count]
                }
            }
            PixelOrder::Bgra8 => self
                .pixels
                .chunks_exact(4)
                .take(count)
                .map(|px| egui::Color32::from_rgba_premultiplied(px[2], px[1], px[0], 255))
                .collect(),
        };
        self.pixels.clear();
        ReadyFrame {
            width: self.width,
            height: self.height,
            image: egui::ColorImage::new([self.width as usize, self.height as usize], pixels),
        }
    }
}

/// Ready-to-upload frame prepared off the UI thread.
pub struct ReadyFrame {
    pub width: u32,
    pub height: u32,
    pub image: egui::ColorImage,
}

/// Live decoder backend telemetry shown in the toolbar and smoke logs.
#[derive(Debug, Clone, Default)]
pub struct DecoderInfo {
    pub backend: String,
    pub hardware: bool,
    pub pixel_format: String,
    pub last_decode_us: u32,
}

/// Callback invoked by a decoder when it needs an immediate keyframe `(track_id, damaged_frame_id)`.
pub type KeyframeCallback = Arc<dyn Fn(u16, u32) + Send + Sync>;

/// Newest decoded frame plus decoder health, shared between the decoder thread and the UI.
pub struct FrameSlot {
    frame: Mutex<Option<ReadyFrame>>,
    error: Mutex<Option<String>>,
    info: Mutex<DecoderInfo>,
    decoded: AtomicU64,
    last_decode_us: AtomicU32,
    repaint: Option<Box<dyn Fn() + Send + Sync>>,
}

impl FrameSlot {
    pub fn new(repaint: Option<Box<dyn Fn() + Send + Sync>>) -> Arc<Self> {
        Arc::new(Self {
            frame: Mutex::new(None),
            error: Mutex::new(None),
            info: Mutex::new(DecoderInfo::default()),
            decoded: AtomicU64::new(0),
            last_decode_us: AtomicU32::new(0),
            repaint,
        })
    }

    pub fn publish(&self, frame: DecodedFrame) {
        let ready = frame.into_ready();
        *self.frame.lock() = Some(ready);
        self.decoded.fetch_add(1, Ordering::Relaxed);
        if let Some(repaint) = &self.repaint {
            repaint();
        }
    }

    /// Publishes an already-aligned `RGBA8` (`Vec<egui::Color32>`) buffer in O(1) with zero copies.
    pub fn publish_color32(&self, width: u32, height: u32, pixels: Vec<egui::Color32>) {
        let ready = ReadyFrame {
            width,
            height,
            image: egui::ColorImage::new([width as usize, height as usize], pixels),
        };
        *self.frame.lock() = Some(ready);
        self.decoded.fetch_add(1, Ordering::Relaxed);
        if let Some(repaint) = &self.repaint {
            repaint();
        }
    }

    pub fn set_decoder_info(
        &self,
        backend: impl Into<String>,
        hardware: bool,
        pixel_format: impl Into<String>,
    ) {
        let mut info = self.info.lock();
        info.backend = backend.into();
        info.hardware = hardware;
        info.pixel_format = pixel_format.into();
    }

    pub fn record_decode_us(&self, decode_us: u32) {
        self.last_decode_us.store(decode_us, Ordering::Relaxed);
    }

    pub fn decoder_info(&self) -> DecoderInfo {
        let mut info = self.info.lock().clone();
        info.last_decode_us = self.last_decode_us.load(Ordering::Relaxed);
        info
    }

    /// Takes the newest decoded frame, if one arrived since the last call.
    pub fn take(&self) -> Option<ReadyFrame> {
        self.frame.lock().take()
    }

    pub fn set_error(&self, message: impl Into<String>) {
        *self.error.lock() = Some(message.into());
        if let Some(repaint) = &self.repaint {
            repaint();
        }
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().clone()
    }

    pub fn decoded(&self) -> u64 {
        self.decoded.load(Ordering::Relaxed)
    }
}

/// A running decoder thread. Dropping it stops the thread.
pub struct Decoder {
    slot: Arc<FrameSlot>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Decoder {
    /// Starts decoding frames from `rx`. On macOS VideoToolbox + Metal come first; on Windows
    /// Media Foundation comes first; `ffmpeg` is the fallback for streams native hardware rejects.
    #[allow(dead_code)]
    pub fn spawn(
        rx: Receiver<EncodedChunk>,
        ffmpeg: Option<PathBuf>,
        repaint: Option<Box<dyn Fn() + Send + Sync>>,
    ) -> Self {
        Self::spawn_with_recovery(rx, ffmpeg, repaint, None)
    }

    pub fn spawn_with_recovery(
        rx: Receiver<EncodedChunk>,
        ffmpeg: Option<PathBuf>,
        repaint: Option<Box<dyn Fn() + Send + Sync>>,
        on_need_keyframe: Option<KeyframeCallback>,
    ) -> Self {
        let slot = FrameSlot::new(repaint);
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let slot = Arc::clone(&slot);
            let stop = Arc::clone(&stop);
            std::thread::Builder::new()
                .name("prisma-decoder".into())
                .spawn(move || {
                    #[cfg(target_os = "macos")]
                    videotoolbox::run(rx, slot, stop, ffmpeg, on_need_keyframe);
                    #[cfg(windows)]
                    {
                        let _ = &on_need_keyframe;
                        match mf::run(rx, Arc::clone(&slot), Arc::clone(&stop)) {
                            Ok(()) => {}
                            Err(handback) => {
                                if ffmpeg.is_some() {
                                    warn!(
                                        reason = %handback.reason,
                                        "Media Foundation decoder cannot take this stream; using ffmpeg"
                                    );
                                    ffmpeg::run(handback.rx, slot, stop, ffmpeg, handback.primed);
                                } else {
                                    slot.set_error(format!(
                                        "{}，且没有找到 ffmpeg",
                                        handback.reason
                                    ));
                                }
                            }
                        }
                    }
                    #[cfg(not(any(windows, target_os = "macos")))]
                    {
                        let _ = &on_need_keyframe;
                        ffmpeg::run(rx, slot, stop, ffmpeg, None);
                    }
                })
                .ok()
        };
        if thread.is_none() {
            slot.set_error("无法启动解码线程");
        }
        Self { slot, stop, thread }
    }

    pub fn slot(&self) -> &Arc<FrameSlot> {
        &self.slot
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Locates the `ffmpeg` executable: the configured path, then `PATH`, then the usual install
/// locations of each platform.
pub fn find_ffmpeg(configured: &str) -> Option<PathBuf> {
    let configured = configured.trim();
    if !configured.is_empty() {
        let path = PathBuf::from(configured);
        return path.is_file().then_some(path);
    }
    let exe = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(exe);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let common: &[&str] = if cfg!(windows) {
        &[
            r"C:\ProgramData\chocolatey\bin\ffmpeg.exe",
            r"C:\Program Files\ffmpeg\bin\ffmpeg.exe",
            r"C:\ffmpeg\bin\ffmpeg.exe",
        ]
    } else {
        &[
            "/opt/homebrew/bin/ffmpeg",
            "/usr/local/bin/ffmpeg",
            "/opt/local/bin/ffmpeg",
        ]
    };
    common
        .iter()
        .map(PathBuf::from)
        .find(|candidate| candidate.is_file())
}

/// How long a decoder waits for the next encoded frame before re-checking the stop flag.
pub const RECV_POLL: Duration = Duration::from_millis(100);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_keeps_only_the_newest_frame_and_reports_errors() {
        let slot = FrameSlot::new(None);
        slot.publish(DecodedFrame::rgba(2, 1, vec![10, 20, 30, 255, 40, 50, 60, 255]));
        slot.publish(DecodedFrame::bgra(2, 1, vec![1, 2, 3, 0, 4, 5, 6, 255]));
        let ready = slot.take().unwrap();
        assert_eq!(ready.image.as_raw()[0..4], [3, 2, 1, 255]);
        assert!(slot.take().is_none());
        assert_eq!(slot.decoded(), 2);
        assert!(slot.error().is_none());
        slot.set_error("boom");
        assert_eq!(slot.error().as_deref(), Some("boom"));
    }
}
