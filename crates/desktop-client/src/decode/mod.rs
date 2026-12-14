//! Video decoding for the connecting side.
//!
//! The network callback only hands encoded frames to a decoder thread; the thread publishes the
//! newest decoded picture into a [`FrameSlot`] that the UI thread drains once per frame.

pub mod ffmpeg;
#[cfg(windows)]
pub mod mf;
#[cfg(target_os = "macos")]
pub mod videotoolbox;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::thread::JoinHandle;
use std::time::Duration;

use parking_lot::Mutex;
#[cfg(windows)]
use tracing::warn;

use crate::viewer::EncodedChunk;

/// A decoded top-down BGRA8888 frame (`width * height * 4` bytes).
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// Newest decoded frame plus decoder health, shared between the decoder thread and the UI.
pub struct FrameSlot {
    frame: Mutex<Option<DecodedFrame>>,
    error: Mutex<Option<String>>,
    decoded: AtomicU64,
    repaint: Option<Box<dyn Fn() + Send + Sync>>,
}

impl FrameSlot {
    pub fn new(repaint: Option<Box<dyn Fn() + Send + Sync>>) -> Arc<Self> {
        Arc::new(Self {
            frame: Mutex::new(None),
            error: Mutex::new(None),
            decoded: AtomicU64::new(0),
            repaint,
        })
    }

    pub fn publish(&self, frame: DecodedFrame) {
        *self.frame.lock() = Some(frame);
        self.decoded.fetch_add(1, Ordering::Relaxed);
        if let Some(repaint) = &self.repaint {
            repaint();
        }
    }

    /// Takes the newest decoded frame, if one arrived since the last call.
    pub fn take(&self) -> Option<DecodedFrame> {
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
    /// Starts decoding frames from `rx`. On Windows the machine's own decoders come first and
    /// `ffmpeg` is only the last resort; elsewhere `ffmpeg` is the decoder (macOS: VideoToolbox).
    pub fn spawn(
        rx: Receiver<EncodedChunk>,
        ffmpeg: Option<PathBuf>,
        repaint: Option<Box<dyn Fn() + Send + Sync>>,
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
                    videotoolbox::run(rx, slot, stop, ffmpeg);
                    #[cfg(windows)]
                    {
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
                    ffmpeg::run(rx, slot, stop, ffmpeg, None);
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
        slot.publish(DecodedFrame { width: 2, height: 1, pixels: vec![1; 8] });
        slot.publish(DecodedFrame { width: 2, height: 1, pixels: vec![2; 8] });
        assert_eq!(slot.take().unwrap().pixels[0], 2);
        assert!(slot.take().is_none());
        assert_eq!(slot.decoded(), 2);
        assert!(slot.error().is_none());
        slot.set_error("boom");
        assert_eq!(slot.error().as_deref(), Some("boom"));
    }
}
