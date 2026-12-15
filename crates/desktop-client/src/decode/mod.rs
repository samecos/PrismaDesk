//! Video decoding for the connecting side.
//!
//! The network callback hands encoded frames to a decoder thread; the thread decodes and converts
//! each picture into `RGBA8` (`Vec<egui::Color32>`) on the GPU (Metal on macOS, D3D11 HLSL Compute
//! Shaders on Windows) off the UI thread, optionally pushes zero-copy views to a native
//! [`RgbaFrameSink`] (for D3D11 Flip-Model multi-screen satellite windows and A/V sync tracking),
//! and publishes the newest picture into a [`FrameSlot`] that the UI thread drains once per frame.

#[cfg(windows)]
pub mod d3d11_csc;
pub mod ffmpeg;
#[cfg(target_os = "macos")]
pub mod metal_csc;
#[cfg(windows)]
pub mod mf;
#[cfg(target_os = "macos")]
pub mod videotoolbox;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

use bytes::Bytes;
use parking_lot::Mutex;
use prismadesk_proto::{ChromaFormat, VideoCodec};
#[cfg(windows)]
use tracing::warn;

use crate::viewer::EncodedChunk;

/// Extended encoded frame descriptor carrying optional Dual-NV12 auxiliary chroma bitstream and
/// shared host monotonic `capture_pts_us` for A/V sync and multi-monitor presentation.
#[derive(Debug, Clone)]
pub struct VideoChunk {
    pub track_id: u16,
    pub frame_id: u32,
    pub bitstream: Bytes,
    pub aux_bitstream: Option<Bytes>,
    pub capture_pts_us: u64,
    pub width: u32,
    pub height: u32,
    pub is_keyframe: bool,
    pub is_intra_refresh: bool,
    pub codec: VideoCodec,
    pub chroma: ChromaFormat,
}

impl VideoChunk {
    #[allow(dead_code)]
    pub fn new(
        bitstream: Bytes,
        codec: VideoCodec,
        chroma: ChromaFormat,
        width: u32,
        height: u32,
        is_keyframe: bool,
    ) -> Self {
        Self {
            track_id: 0,
            frame_id: 0,
            bitstream,
            aux_bitstream: None,
            capture_pts_us: 0,
            width,
            height,
            is_keyframe,
            is_intra_refresh: false,
            codec,
            chroma,
        }
    }

    #[allow(dead_code)]
    pub fn with_aux_and_pts(
        mut self,
        track_id: u16,
        frame_id: u32,
        aux_bitstream: Option<Bytes>,
        capture_pts_us: u64,
    ) -> Self {
        self.track_id = track_id;
        self.frame_id = frame_id;
        self.aux_bitstream = aux_bitstream;
        self.capture_pts_us = capture_pts_us;
        self
    }

    pub fn into_encoded_chunk(self) -> EncodedChunk {
        EncodedChunk {
            track_id: self.track_id,
            frame_id: self.frame_id,
            bitstream: self.bitstream,
            aux_chroma_bitstream: self.aux_bitstream,
            width: self.width,
            height: self.height,
            is_keyframe: self.is_keyframe,
            is_intra_refresh: self.is_intra_refresh,
            codec: self.codec,
            chroma: self.chroma,
        }
    }
}

impl From<EncodedChunk> for VideoChunk {
    fn from(c: EncodedChunk) -> Self {
        Self {
            track_id: c.track_id,
            frame_id: c.frame_id,
            bitstream: c.bitstream,
            aux_bitstream: c.aux_chroma_bitstream,
            capture_pts_us: 0,
            width: c.width,
            height: c.height,
            is_keyframe: c.is_keyframe,
            is_intra_refresh: c.is_intra_refresh,
            codec: c.codec,
            chroma: c.chroma,
        }
    }
}

impl From<VideoChunk> for EncodedChunk {
    fn from(c: VideoChunk) -> Self {
        c.into_encoded_chunk()
    }
}

/// Zero-copy view of a freshly decoded `R8G8B8A8_UNORM` frame delivered on the decoder thread
/// before moving ownership into `egui::ColorImage`.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub struct RgbaFrameView<'a> {
    pub track_id: u16,
    pub frame_id: u32,
    pub capture_pts_us: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: &'a [u8],
}

/// Optional per-track / per-decoder frame sink (e.g., `SatelliteWindowManager` Flip-Model SwapChain
/// presenter and `AvSyncClock` video PTS recorder).
pub type RgbaFrameSink = Arc<dyn Fn(RgbaFrameView<'_>) + Send + Sync>;

/// Byte channel order of a [`DecodedFrame`].
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelOrder {
    /// Top-down `BGRA8888` (`width * height * 4` bytes).
    Bgra8,
    /// Top-down `RGBA8888` with opaque alpha (`width * height * 4` bytes).
    Rgba8,
}

/// A decoded top-down 32-bpp frame (`width * height * 4` bytes).
#[allow(dead_code)]
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    pub order: PixelOrder,
}

#[allow(dead_code)]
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
    sink: Mutex<Option<RgbaFrameSink>>,
    pts_hints: Mutex<VecDeque<(u16, u32, u64)>>,
    decoded: AtomicU64,
    last_decode_us: AtomicU32,
    last_capture_pts_us: AtomicU64,
    repaint: Option<Box<dyn Fn() + Send + Sync>>,
}

impl FrameSlot {
    pub fn new(repaint: Option<Box<dyn Fn() + Send + Sync>>) -> Arc<Self> {
        Arc::new(Self {
            frame: Mutex::new(None),
            error: Mutex::new(None),
            info: Mutex::new(DecoderInfo::default()),
            sink: Mutex::new(None),
            pts_hints: Mutex::new(VecDeque::with_capacity(64)),
            decoded: AtomicU64::new(0),
            last_decode_us: AtomicU32::new(0),
            last_capture_pts_us: AtomicU64::new(0),
            repaint,
        })
    }

    /// Installs or clears an optional zero-copy `RGBA8` frame sink (e.g., for D3D11 Flip-Model
    /// satellite windows and `AvSyncClock` presentation timestamp tracking).
    #[allow(dead_code)]
    pub fn set_rgba_sink(&self, sink: Option<RgbaFrameSink>) {
        *self.sink.lock() = sink;
    }

    /// Associates a shared host monotonic `capture_pts_us` with `(track_id, frame_id)`.
    #[allow(dead_code)]
    pub fn record_pts_hint(&self, track_id: u16, frame_id: u32, capture_pts_us: u64) {
        if capture_pts_us == 0 {
            return;
        }
        let mut q = self.pts_hints.lock();
        if q.len() >= 128 {
            q.pop_front();
        }
        q.push_back((track_id, frame_id, capture_pts_us));
    }

    /// Looks up (and drains older entries up to) `(track_id, frame_id)`.
    pub fn lookup_pts_hint(&self, track_id: u16, frame_id: u32) -> u64 {
        let mut q = self.pts_hints.lock();
        if let Some(pos) = q
            .iter()
            .position(|&(t, f, _)| t == track_id && f == frame_id)
        {
            let (_, _, pts) = q.remove(pos).unwrap();
            return pts;
        }
        0
    }

    #[allow(dead_code)]
    pub fn last_capture_pts_us(&self) -> u64 {
        self.last_capture_pts_us.load(Ordering::Relaxed)
    }

    #[allow(dead_code)]
    pub fn publish(&self, frame: DecodedFrame) {
        let ready = frame.into_ready();
        if let Some(sink) = self.sink.lock().clone() {
            sink(RgbaFrameView {
                track_id: 0,
                frame_id: 0,
                capture_pts_us: 0,
                width: ready.width,
                height: ready.height,
                rgba: color32_as_rgba(ready.image.pixels()),
            });
        }
        *self.frame.lock() = Some(ready);
        self.decoded.fetch_add(1, Ordering::Relaxed);
        if let Some(repaint) = &self.repaint {
            repaint();
        }
    }

    /// Publishes an already-aligned `RGBA8` (`Vec<egui::Color32>`) buffer in O(1) with zero copies.
    #[allow(dead_code)]
    pub fn publish_color32(&self, width: u32, height: u32, pixels: Vec<egui::Color32>) {
        self.publish_color32_with_meta(0, 0, 0, width, height, pixels);
    }

    /// Publishes an `RGBA8` (`Vec<egui::Color32>`) buffer with stream metadata, notifying any
    /// attached [`RgbaFrameSink`] before storing the [`ReadyFrame`] in O(1) zero-copy.
    pub fn publish_color32_with_meta(
        &self,
        track_id: u16,
        frame_id: u32,
        capture_pts_us: u64,
        width: u32,
        height: u32,
        pixels: Vec<egui::Color32>,
    ) {
        if capture_pts_us > 0 {
            self.last_capture_pts_us
                .store(capture_pts_us, Ordering::Relaxed);
        }
        let ready = ReadyFrame {
            width,
            height,
            image: egui::ColorImage::new([width as usize, height as usize], pixels),
        };
        if let Some(sink) = self.sink.lock().clone() {
            sink(RgbaFrameView {
                track_id,
                frame_id,
                capture_pts_us,
                width,
                height,
                rgba: color32_as_rgba(ready.image.pixels()),
            });
        }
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
    tx: Option<Sender<EncodedChunk>>,
    thread: Option<JoinHandle<()>>,
}

impl Decoder {
    /// Starts decoding frames from `rx`. On macOS VideoToolbox + Metal come first; on Windows
    /// Media Foundation + D3D11 Compute Shaders come first; `ffmpeg` is the fallback for streams
    /// native hardware rejects.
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
        Self::spawn_internal(rx, None, ffmpeg, repaint, on_need_keyframe)
    }

    /// Spawns a push-driven decoder instance (ideal for per-display satellite track decoders)
    /// accepting frames via [`Self::send`] and [`Self::send_ex`].
    #[allow(dead_code)]
    pub fn spawn_push(
        ffmpeg: Option<PathBuf>,
        repaint: Option<Box<dyn Fn() + Send + Sync>>,
        on_need_keyframe: Option<KeyframeCallback>,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        Self::spawn_internal(rx, Some(tx), ffmpeg, repaint, on_need_keyframe)
    }

    fn spawn_internal(
        rx: Receiver<EncodedChunk>,
        tx: Option<Sender<EncodedChunk>>,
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
                        match mf::run_with_recovery(
                            rx,
                            Arc::clone(&slot),
                            Arc::clone(&stop),
                            on_need_keyframe,
                        ) {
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
        Self {
            slot,
            stop,
            tx,
            thread,
        }
    }

    /// Sends an [`EncodedChunk`] to a push-mode [`Decoder::spawn_push`] instance.
    #[allow(dead_code)]
    pub fn send(&self, chunk: EncodedChunk) -> Result<(), String> {
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| "Decoder was spawned with external Receiver; use its Sender".to_string())?;
        tx.send(chunk)
            .map_err(|_| "decoder channel closed".to_string())
    }

    /// Sends an extended [`VideoChunk`] (including `aux_bitstream` and `capture_pts_us`) to a
    /// push-mode [`Decoder::spawn_push`] instance.
    #[allow(dead_code)]
    pub fn send_ex(&self, chunk: VideoChunk) -> Result<(), String> {
        if chunk.capture_pts_us > 0 {
            self.slot
                .record_pts_hint(chunk.track_id, chunk.frame_id, chunk.capture_pts_us);
        }
        self.send(chunk.into_encoded_chunk())
    }

    pub fn slot(&self) -> &Arc<FrameSlot> {
        &self.slot
    }

    pub fn stop(&mut self) {
        self.tx = None;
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

/// Returns `true` on Windows when Media Foundation hardware decode + D3D11 Compute Shader
/// Dual-NV12 4:4:4 reconstruction (`CS_DualNv12To444Rgba`) are supported on the local GPU.
#[allow(dead_code)]
pub fn supports_d3d11_dual_nv12() -> bool {
    #[cfg(windows)]
    {
        mf::supports_d3d11_dual_nv12()
    }
    #[cfg(not(windows))]
    {
        false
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
            "/usr/local/bin/ffmpeg",
        ]
    };
    common
        .iter()
        .map(PathBuf::from)
        .find(|candidate| candidate.is_file())
}

/// How long a decoder waits for the next encoded frame before re-checking the stop flag.
pub const RECV_POLL: Duration = Duration::from_millis(100);

#[inline]
fn color32_as_rgba(pixels: &[egui::Color32]) -> &[u8] {
    // SAFETY: `egui::Color32` is `#[repr(C, align(4))]` wrapping `[u8; 4]`.
    unsafe { std::slice::from_raw_parts(pixels.as_ptr().cast::<u8>(), pixels.len() * 4) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn slot_keeps_only_the_newest_frame_and_reports_errors() {
        let slot = FrameSlot::new(None);
        let sink_calls = Arc::new(AtomicUsize::new(0));
        let sink_pts = Arc::new(AtomicU64::new(0));
        {
            let sink_calls = Arc::clone(&sink_calls);
            let sink_pts = Arc::clone(&sink_pts);
            slot.set_rgba_sink(Some(Arc::new(move |view| {
                sink_calls.fetch_add(1, Ordering::Relaxed);
                sink_pts.store(view.capture_pts_us, Ordering::Relaxed);
                assert_eq!(view.rgba.len(), (view.width * view.height * 4) as usize);
            })));
        }

        slot.publish(DecodedFrame::rgba(2, 1, vec![10, 20, 30, 255, 40, 50, 60, 255]));
        slot.publish(DecodedFrame::bgra(2, 1, vec![1, 2, 3, 0, 4, 5, 6, 255]));
        slot.publish_color32_with_meta(
            3,
            42,
            777_888,
            2,
            1,
            vec![
                egui::Color32::from_rgba_premultiplied(9, 8, 7, 255),
                egui::Color32::from_rgba_premultiplied(6, 5, 4, 255),
            ],
        );
        assert_eq!(sink_calls.load(Ordering::Relaxed), 3);
        assert_eq!(sink_pts.load(Ordering::Relaxed), 777_888);
        assert_eq!(slot.last_capture_pts_us(), 777_888);

        let ready = slot.take().unwrap();
        assert_eq!(ready.image.as_raw()[0..4], [9, 8, 7, 255]);
        assert!(slot.take().is_none());
        assert_eq!(slot.decoded(), 3);
        assert!(slot.error().is_none());
        slot.set_error("boom");
        assert_eq!(slot.error().as_deref(), Some("boom"));
    }
}
