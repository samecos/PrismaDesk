//! Video decoding for the connecting side.
//!
//! Each video track gets a dedicated `Decoder` thread fed encoded `EncodedChunk` frames
//! through an `mpsc` channel. The thread decodes and converts each picture into `RGBA8`
//! (`Vec<egui::Color32>`) on the GPU where possible (VideoToolbox + Metal on macOS, Media
//! Foundation + D3D11 HLSL compute shaders on Windows), optionally pushes zero-copy views to a
//! native `RgbaFrameSink` (for D3D11 Flip-Model multi-screen satellite windows and A/V sync
//! tracking), and publishes the newest picture into a `FrameSlot` that the UI thread drains
//! once per frame.
//!
//! Backend selection is per platform:
//!
//! - Windows: Media Foundation (`mf`) first; if it refuses the stream, FFmpeg is used when an
//!   executable is available.
//! - macOS: VideoToolbox first, with FFmpeg as the fallback.
//! - Other targets: FFmpeg directly.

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
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bytes::Bytes;
use parking_lot::Mutex;
use prismadesk_client_core::ClientCodecCapabilitiesSpec;
use prismadesk_proto::{Chroma420Caps, ChromaFormat, VideoCodec};
use tracing::warn;

use crate::host::backend::format_tag;
use crate::viewer::EncodedChunk;

/// Extended encoded frame descriptor carrying optional Dual-NV12 auxiliary chroma bitstream and
/// shared host monotonic `capture_pts_us` for A/V sync and multi-monitor presentation.
#[derive(Debug, Clone)]
pub struct VideoChunk {
    /// Logical video track (monitor or seamless window) this frame belongs to.
    pub track_id: u16,
    /// Host-assigned frame sequence number shared by all chunks of one captured frame.
    pub frame_id: u32,
    /// Encoded access unit: Annex-B for H.264/HEVC, low-overhead OBU stream for AV1.
    pub bitstream: Bytes,
    /// Optional auxiliary (substream 1) bitstream for Dual-NV12 chroma reconstruction.
    pub aux_bitstream: Option<Bytes>,
    /// Host monotonic capture timestamp in microseconds (the A/V sync base); `0` when unknown.
    pub capture_pts_us: u64,
    /// Visible frame width in pixels.
    pub width: u32,
    /// Visible frame height in pixels.
    pub height: u32,
    /// Whether this access unit is a keyframe (IDR).
    pub is_keyframe: bool,
    /// Whether this frame belongs to a periodic intra-refresh wave rather than a keyframe.
    pub is_intra_refresh: bool,
    /// Video codec of `bitstream`.
    pub codec: VideoCodec,
    /// Chroma pipeline strategy used to encode the frame.
    pub chroma: ChromaFormat,
}

impl VideoChunk {
    /// Creates a single-stream frame with zeroed routing metadata, no auxiliary bitstream and
    /// `capture_pts_us` 0.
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

    /// Sets the routing identifiers, optional Dual-NV12 auxiliary bitstream and capture timestamp,
    /// returning the updated frame.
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

    /// Converts this frame into the viewer's [`EncodedChunk`].
    ///
    /// `capture_pts_us` has no field on [`EncodedChunk`] and is dropped here; decode-time
    /// timestamps are carried separately through [`FrameSlot::record_pts_hint`].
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
    /// Converts an [`EncodedChunk`], leaving `capture_pts_us` at `0` because the source chunk does
    /// not carry a capture timestamp.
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
    /// Converts through [`VideoChunk::into_encoded_chunk`].
    fn from(c: VideoChunk) -> Self {
        c.into_encoded_chunk()
    }
}

/// Zero-copy view of a freshly decoded `R8G8B8A8_UNORM` frame delivered on the decoder thread when
/// a picture is published, before the [`ReadyFrame`] is stored in the [`FrameSlot`].
#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub struct RgbaFrameView<'a> {
    /// Track that produced the frame.
    pub track_id: u16,
    /// Host frame identifier of the picture.
    pub frame_id: u32,
    /// Host monotonic capture timestamp in microseconds; `0` when unknown.
    pub capture_pts_us: u64,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Borrowed top-down `RGBA8` bytes, `width * height * 4` long, valid only for the duration of
    /// the sink call.
    pub rgba: &'a [u8],
}

/// Optional per-track / per-decoder frame sink (for example the `SatelliteWindowManager` Flip-Model
/// SwapChain presenter and the `AvSyncClock` video PTS recorder).
///
/// The sink runs synchronously on the decoder thread before the frame is stored in the
/// [`FrameSlot`], so implementations must return quickly and must not block.
pub type RgbaFrameSink = Arc<dyn Fn(RgbaFrameView<'_>) + Send + Sync>;

/// Byte channel order of a [`DecodedFrame`].
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelOrder {
    /// Top-down `BGRA8888` (`width * height * 4` bytes); the fourth byte is ignored and alpha is
    /// treated as opaque.
    Bgra8,
    /// Top-down `RGBA8888` with opaque alpha (`width * height * 4` bytes).
    Rgba8,
}

/// A decoded top-down 32-bpp frame (`width * height * 4` bytes).
#[allow(dead_code)]
pub struct DecodedFrame {
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Packed top-down 32-bpp pixels, at least `width * height * 4` bytes when complete.
    pub pixels: Vec<u8>,
    /// Byte order of each four-byte pixel in `pixels`.
    pub order: PixelOrder,
}

#[allow(dead_code)]
impl DecodedFrame {
    /// Creates a frame whose pixels are in [`PixelOrder::Bgra8`] order.
    pub fn bgra(width: u32, height: u32, pixels: Vec<u8>) -> Self {
        Self {
            width,
            height,
            pixels,
            order: PixelOrder::Bgra8,
        }
    }

    /// Creates a frame whose pixels are in [`PixelOrder::Rgba8`] order.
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
    ///
    /// `RGBA8` frames take a direct byte copy when the buffer holds `width * height * 4` bytes
    /// (valid because the pixels are opaque and `egui::Color32` stores premultiplied RGBA); a
    /// shorter buffer yields an all-black image. `BGRA8` frames are swizzled per pixel with opaque
    /// alpha.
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
            track_id: 0,
            frame_id: 0,
            capture_pts_us: 0,
            width: self.width,
            height: self.height,
            image: Arc::new(egui::ColorImage::new(
                [self.width as usize, self.height as usize],
                pixels,
            )),
            #[cfg(target_os = "macos")]
            gpu_frame: None,
        }
    }
}

#[derive(Debug)]
#[allow(dead_code)]
pub struct RunSubmissionTokens {
    next: u64,
}

#[allow(dead_code)]
impl RunSubmissionTokens {
    /// Starts one run-wide token space shared by Single and Dual submissions.
    pub fn new() -> Self {
        Self { next: 1 }
    }

    /// Allocates a token never reused by later modes or decoder-session rebuilds in this run.
    pub fn allocate(&mut self) -> u64 {
        let token = self.next;
        self.next = self.next.wrapping_add(1);
        token
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(test)]
pub enum DualSubmissionMatch {
    /// Both callbacks belong to the chunk currently being decoded.
    Current,
    /// Both callbacks belong to the same older submission and must use unknown metadata.
    Delayed,
    /// The images belong to different submissions and must never be reconstructed together.
    Mismatch,
}

/// Matches callback tags generated from one shared outer Dual-NV12 submission token.
#[cfg(test)]
pub fn match_dual_submissions(
    primary_submission: u64,
    aux_submission: u64,
    current_submission: u64,
) -> DualSubmissionMatch {
    if primary_submission != aux_submission {
        DualSubmissionMatch::Mismatch
    } else if primary_submission == current_submission {
        DualSubmissionMatch::Current
    } else {
        DualSubmissionMatch::Delayed
    }
}

/// Bounded per-submission pairing cache shared by the Dual-NV12 decoder backends.
///
/// Each substream appends decoded outputs tagged with the submission that produced them (a
/// shared outer token on VideoToolbox, the original `(track_id, frame_id)` key on Media
/// Foundation). A pair is handed out only when both sides delivered an output for the same key,
/// and only then are those two entries removed. Capacity trimming runs after pairing, so a fixed
/// lag between the two decoders cannot evict an entry right before its counterpart arrives in the
/// same cycle. Consecutive cycles without a matched pair are counted so the caller can bound a
/// persistent stall with a rebuild, keyframe request or fallback.
#[allow(dead_code)]
#[derive(Debug)]
pub struct DualPairCache<K, T> {
    /// Unpaired primary-substream outputs in arrival order.
    primary: VecDeque<(K, T)>,
    /// Unpaired auxiliary-substream outputs in arrival order.
    aux: VecDeque<(K, T)>,
    /// Maximum number of unpaired entries retained per side after trimming.
    limit: usize,
    /// Consecutive `note_cycle` calls that reported no matched pair.
    stale_cycles: u32,
    /// Number of consecutive stalled cycles that requests recovery.
    recover_after: u32,
}

impl<K: Copy + PartialEq, T> DualPairCache<K, T> {
    /// Creates an empty cache retaining at most `limit` unpaired entries per side and flagging
    /// recovery after `recover_after` consecutive cycles without a matched pair.
    pub fn new(limit: usize, recover_after: u32) -> Self {
        Self {
            primary: VecDeque::new(),
            aux: VecDeque::new(),
            limit: limit.max(1),
            stale_cycles: 0,
            recover_after: recover_after.max(1),
        }
    }

    /// Appends one primary-substream output without evicting anything.
    ///
    /// Call [`Self::pop_pair`] for every available pair and then [`Self::trim`] so capacity
    /// eviction can never run ahead of pairing.
    pub fn push_primary(&mut self, key: K, item: T) {
        self.primary.push_back((key, item));
    }

    /// Appends one auxiliary-substream output without evicting anything.
    ///
    /// Call [`Self::pop_pair`] for every available pair and then [`Self::trim`].
    pub fn push_aux(&mut self, key: K, item: T) {
        self.aux.push_back((key, item));
    }

    /// Removes and returns the oldest primary output whose key also exists on the auxiliary
    /// side, paired with the oldest auxiliary output carrying that key.
    pub fn pop_pair(&mut self) -> Option<(K, T, T)> {
        let (primary_index, aux_index, key) = self
            .primary
            .iter()
            .enumerate()
            .find_map(|(primary_index, (key, _))| {
                self.aux
                    .iter()
                    .position(|(candidate, _)| candidate == key)
                    .map(|aux_index| (primary_index, aux_index, *key))
            })?;
        let (_, primary) = self.primary.remove(primary_index)?;
        let (_, aux) = self.aux.remove(aux_index)?;
        Some((key, primary, aux))
    }

    /// Drops the oldest entries beyond the per-side bound.
    ///
    /// Runs after [`Self::pop_pair`] has drained every matching pair, so remaining keys are
    /// disjoint between the two sides and evicting an entry cannot orphan a queued counterpart.
    pub fn trim(&mut self) {
        while self.primary.len() > self.limit {
            self.primary.pop_front();
        }
        while self.aux.len() > self.limit {
            self.aux.pop_front();
        }
    }

    /// Records the outcome of one Dual-NV12 submission cycle and returns `true` when
    /// `recover_after` consecutive cycles produced no matched pair.
    pub fn note_cycle(&mut self, paired: bool) -> bool {
        if paired {
            self.stale_cycles = 0;
            false
        } else {
            self.stale_cycles = self.stale_cycles.saturating_add(1);
            self.stale_cycles >= self.recover_after
        }
    }

    /// Drops every queued output and resets the stalled-cycle counter after a paired rebuild.
    #[allow(dead_code)]
    pub fn clear(&mut self) {
        self.primary.clear();
        self.aux.clear();
        self.stale_cycles = 0;
    }

    /// Returns the number of `(primary, auxiliary)` unpaired entries currently retained.
    #[allow(dead_code)]
    pub fn pending(&self) -> (usize, usize) {
        (self.primary.len(), self.aux.len())
    }
}

/// Maximum number of hot pixel buffers kept in each [`FrameSlot`] recycle pool.
const FRAME_RECYCLE_POOL_CAPACITY: usize = 4;

/// Shared zero-sized placeholder image used when a macOS frame is published strictly as a
/// zero-copy IOSurface texture (avoids per-frame heap allocation).
#[cfg(target_os = "macos")]
fn empty_color_image() -> Arc<egui::ColorImage> {
    static EMPTY: std::sync::OnceLock<Arc<egui::ColorImage>> = std::sync::OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(egui::ColorImage::new([0, 0], Vec::new()))))
}

/// Ready-to-upload frame prepared off the UI thread.
pub struct ReadyFrame {
    /// Logical video track that produced these pixels.
    pub track_id: u16,
    /// Host frame sequence number associated with these pixels, or `0` when unknown.
    pub frame_id: u32,
    /// Host capture timestamp associated with these pixels, or `0` when unknown.
    pub capture_pts_us: u64,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Shared pixels ready for `egui` upload, laid out as `width` by `height`.
    pub image: Arc<egui::ColorImage>,
    /// Optional zero-copy IOSurface-backed Metal texture on macOS (`image` is empty when set).
    #[cfg(target_os = "macos")]
    pub gpu_frame: Option<Arc<metal_csc::MacIoSurfaceFrame>>,
}

impl ReadyFrame {
    /// Returns CPU `ColorImage` pixels, reading back from `gpu_frame` only when needed (such as
    /// smoke PPM export, takeover replay, or an attached `RgbaFrameSink`).
    pub fn materialize_color_image(&self) -> Arc<egui::ColorImage> {
        if !self.image.pixels().is_empty() {
            return Arc::clone(&self.image);
        }
        #[cfg(target_os = "macos")]
        if let Some(gpu) = &self.gpu_frame
            && let Some(img) = gpu.to_color_image()
        {
            return Arc::new(img);
        }
        Arc::clone(&self.image)
    }
}

/// Live decoder backend telemetry shown in the toolbar and smoke logs.
#[derive(Debug, Clone, Default)]
pub struct DecoderInfo {
    /// Human-readable backend description shown in the toolbar and smoke logs.
    pub backend: String,
    /// Whether decoding ran on a hardware/GPU path.
    pub hardware: bool,
    /// Description of the pixel format produced by the backend.
    pub pixel_format: String,
    /// Duration of the most recent decode step in microseconds.
    pub last_decode_us: u32,
}

/// Callback invoked by a decoder when it needs an immediate keyframe.
///
/// Receives `(track_id, damaged_frame_id)` and is typically wired to send
/// `InvalidateReferenceFrame` plus `RequestKeyframe` feedback to the host. Backends may rate-limit
/// repeated calls.
pub type KeyframeCallback = Arc<dyn Fn(u16, u32) + Send + Sync>;

/// Newest decoded frame plus decoder health, shared between the decoder thread and the UI.
pub struct FrameSlot {
    /// Newest prepared frame not yet drained by the UI.
    frame: Mutex<Option<ReadyFrame>>,
    /// Most recent fatal decoder error, if any.
    error: Mutex<Option<String>>,
    /// Static backend metadata; the live decode duration is stored separately.
    info: Mutex<DecoderInfo>,
    /// Optional zero-copy sink invoked on every publish.
    sink: Mutex<Option<RgbaFrameSink>>,
    /// Bounded FIFO of `(track_id, frame_id, capture_pts_us)` hints for decoded frames.
    pts_hints: Mutex<VecDeque<(u16, u32, u64)>>,
    /// Hot `Arc<egui::ColorImage>` pool avoiding per-frame 4K `mach_vm_allocate`/TLB churn.
    recycle_pool: Mutex<Vec<Arc<egui::ColorImage>>>,
    /// macOS zero-copy IOSurface toggle; off by default so headless unit tests keep CPU output.
    #[cfg(target_os = "macos")]
    gpu_surface_enabled: AtomicBool,
    /// FIFO ring of hot `MacIoSurfaceFrame` handles to keep at least 3 frames of GL safety slack.
    #[cfg(target_os = "macos")]
    gpu_recycle_pool: Mutex<VecDeque<Arc<metal_csc::MacIoSurfaceFrame>>>,
    /// Number of frames published since creation.
    decoded: AtomicU64,
    /// Duration of the most recent decode step in microseconds.
    last_decode_us: AtomicU32,
    /// Legacy telemetry mirror of the most recently published capture timestamp, including zero.
    /// Uploaded frames must use [`ReadyFrame::capture_pts_us`] instead.
    last_capture_pts_us: AtomicU64,
    /// Optional UI wake-up callback invoked after a publish or error.
    repaint: Option<Box<dyn Fn() + Send + Sync>>,
}

impl FrameSlot {
    /// Creates an empty slot with an optional UI repaint callback.
    pub fn new(repaint: Option<Box<dyn Fn() + Send + Sync>>) -> Arc<Self> {
        Arc::new(Self {
            frame: Mutex::new(None),
            error: Mutex::new(None),
            info: Mutex::new(DecoderInfo::default()),
            sink: Mutex::new(None),
            pts_hints: Mutex::new(VecDeque::with_capacity(64)),
            recycle_pool: Mutex::new(Vec::with_capacity(FRAME_RECYCLE_POOL_CAPACITY)),
            #[cfg(target_os = "macos")]
            gpu_surface_enabled: AtomicBool::new(false),
            #[cfg(target_os = "macos")]
            gpu_recycle_pool: Mutex::new(VecDeque::with_capacity(FRAME_RECYCLE_POOL_CAPACITY)),
            decoded: AtomicU64::new(0),
            last_decode_us: AtomicU32::new(0),
            last_capture_pts_us: AtomicU64::new(0),
            repaint,
        })
    }

    /// Checks out a resident `Arc<egui::ColorImage>` from the hot pool for in-place GPU readback
    /// via `ColorImage::pixels_mut()` when `strong_count == 1` and pixel count matches.
    #[allow(dead_code)]
    pub fn checkout_image(&self, width: u32, height: u32) -> Option<egui::ColorImage> {
        let expected = (width as usize).checked_mul(height as usize)?;
        let mut pool = self.recycle_pool.lock();
        let pos = pool
            .iter()
            .position(|img| Arc::strong_count(img) == 1 && img.pixels().len() == expected)?;
        let recycled = pool.swap_remove(pos);
        Arc::try_unwrap(recycled).ok()
    }

    /// Enables or disables zero-copy IOSurface frame publishing on macOS.
    #[cfg(target_os = "macos")]
    pub fn set_gpu_surface_enabled(&self, enabled: bool) {
        self.gpu_surface_enabled.store(enabled, Ordering::Release);
    }

    /// Returns whether zero-copy IOSurface frame publishing is currently enabled on macOS.
    #[cfg(target_os = "macos")]
    pub fn gpu_surface_enabled(&self) -> bool {
        self.gpu_surface_enabled.load(Ordering::Acquire)
    }

    /// Checks out the oldest exclusively owned `MacIoSurfaceFrame` matching `(width, height)`.
    ///
    /// Stale entries with mismatched dimensions are dropped immediately after resolution changes.
    #[cfg(target_os = "macos")]
    pub fn checkout_gpu_frame(
        &self,
        width: u32,
        height: u32,
    ) -> Option<Arc<metal_csc::MacIoSurfaceFrame>> {
        let mut pool = self.gpu_recycle_pool.lock();
        pool.retain(|frame| frame.width() == width && frame.height() == height);
        let pos = pool.iter().position(|frame| Arc::strong_count(frame) == 1)?;
        pool.remove(pos)
    }

    /// Returns a `MacIoSurfaceFrame` to the tail of the FIFO recycle ring when spare capacity
    /// remains and no extra unexpected owners retain it.
    #[cfg(target_os = "macos")]
    pub fn recycle_gpu_frame(&self, frame: Arc<metal_csc::MacIoSurfaceFrame>) {
        if frame.width() == 0 || frame.height() == 0 {
            return;
        }
        let mut pool = self.gpu_recycle_pool.lock();
        if pool.len() < FRAME_RECYCLE_POOL_CAPACITY && Arc::strong_count(&frame) <= 2 {
            pool.push_back(frame);
        }
    }

    /// Publishes a zero-copy IOSurface frame on macOS without allocating or copying CPU pixels.
    ///
    /// If an optional `RgbaFrameSink` is attached, pixels are materialized on demand for the sink;
    /// on the normal macOS UI path the sink is `None` and zero CPU pixel bytes are touched.
    #[cfg(target_os = "macos")]
    pub fn publish_gpu_frame_with_meta(
        &self,
        track_id: u16,
        frame_id: u32,
        capture_pts_us: u64,
        frame: Arc<metal_csc::MacIoSurfaceFrame>,
    ) {
        let ready = ReadyFrame {
            track_id,
            frame_id,
            capture_pts_us,
            width: frame.width(),
            height: frame.height(),
            image: empty_color_image(),
            gpu_frame: Some(frame),
        };
        self.publish_ready_with_meta(track_id, frame_id, capture_pts_us, ready);
    }

    /// Publishes an already-populated `egui::ColorImage` in O(1) zero-copy while recycling any
    /// superseded frame back into the hot pool.
    #[allow(dead_code)]
    pub fn publish_color_image_with_meta(
        &self,
        track_id: u16,
        frame_id: u32,
        capture_pts_us: u64,
        width: u32,
        height: u32,
        image: egui::ColorImage,
    ) {
        let ready = ReadyFrame {
            track_id,
            frame_id,
            capture_pts_us,
            width,
            height,
            image: Arc::new(image),
            #[cfg(target_os = "macos")]
            gpu_frame: None,
        };
        self.publish_ready_with_meta(track_id, frame_id, capture_pts_us, ready);
    }

    /// Returns a shared image handle to the hot recycle pool when it is uncontested or about to
    /// drop its last external reference (`strong_count <= 2`) and the pool has spare capacity.
    pub fn recycle_image(&self, image: Arc<egui::ColorImage>) {
        if image.pixels().is_empty() {
            return;
        }
        let mut pool = self.recycle_pool.lock();
        if pool.len() < FRAME_RECYCLE_POOL_CAPACITY && Arc::strong_count(&image) <= 2 {
            pool.push(image);
        }
    }

    /// Installs or clears the optional zero-copy `RGBA8` frame sink (for example for D3D11
    /// Flip-Model satellite windows and the `AvSyncClock` presentation timestamp tracker).
    /// Installing a sink replaces the previous one.
    #[allow(dead_code)]
    pub fn set_rgba_sink(&self, sink: Option<RgbaFrameSink>) {
        *self.sink.lock() = sink;
    }

    /// Associates a shared host monotonic `capture_pts_us` with `(track_id, frame_id)`.
    ///
    /// Zero timestamps are ignored. The hint queue is bounded to 128 entries and evicts the
    /// oldest entry when full.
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

    /// Looks up and removes the oldest hint matching `(track_id, frame_id)`, returning its
    /// `capture_pts_us` or `0` when no hint is queued.
    ///
    /// Entries ahead of the match are left in the queue.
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

    /// Returns the most recently published capture timestamp, including `0` for unknown.
    ///
    /// Legacy smoke telemetry only; frame consumers must use the timestamp carried by
    /// [`ReadyFrame`] so pixels and time cannot come from different publications.
    #[allow(dead_code)]
    pub fn last_capture_pts_us(&self) -> u64 {
        self.last_capture_pts_us.load(Ordering::Relaxed)
    }

    /// Converts `frame` and publishes it with zeroed stream metadata.
    ///
    /// Equivalent to [`Self::publish_color32_with_meta`] with `track_id`, `frame_id` and
    /// `capture_pts_us` all `0`.
    #[allow(dead_code)]
    pub fn publish(&self, frame: DecodedFrame) {
        self.publish_with_meta(0, 0, 0, frame);
    }

    /// Converts `frame` and publishes it with stream metadata.
    ///
    /// The frame retains its own `capture_pts_us`, including `0` for unknown. The optional sink
    /// observes the same metadata before the newest frame replaces the old.
    #[allow(dead_code)]
    pub fn publish_with_meta(
        &self,
        track_id: u16,
        frame_id: u32,
        capture_pts_us: u64,
        frame: DecodedFrame,
    ) {
        self.publish_ready_with_meta(
            track_id,
            frame_id,
            capture_pts_us,
            frame.into_ready(),
        );
    }

    /// Publishes an already-aligned `RGBA8` (`Vec<egui::Color32>`) buffer in O(1) with zero copies
    /// and zeroed stream metadata.
    #[allow(dead_code)]
    pub fn publish_color32(&self, width: u32, height: u32, pixels: Vec<egui::Color32>) {
        self.publish_color32_with_meta(0, 0, 0, width, height, pixels);
    }

    /// Publishes an `RGBA8` (`Vec<egui::Color32>`) buffer with stream metadata, notifying any
    /// attached [`RgbaFrameSink`] before storing the [`ReadyFrame`] in O(1) zero-copy.
    ///
    /// The sink is called first, then the previously stored frame is replaced (unread frames are
    /// dropped), the decoded counter is incremented and the repaint callback is invoked. The stored
    /// frame and sink observe the same metadata, including an unknown (`0`) timestamp.
    pub fn publish_color32_with_meta(
        &self,
        track_id: u16,
        frame_id: u32,
        capture_pts_us: u64,
        width: u32,
        height: u32,
        pixels: Vec<egui::Color32>,
    ) {
        let ready = ReadyFrame {
            track_id,
            frame_id,
            capture_pts_us,
            width,
            height,
            image: Arc::new(egui::ColorImage::new(
                [width as usize, height as usize],
                pixels,
            )),
            #[cfg(target_os = "macos")]
            gpu_frame: None,
        };
        self.publish_ready_with_meta(track_id, frame_id, capture_pts_us, ready);
    }

    /// Shared publication path for converted and already-aligned frames.
    fn publish_ready_with_meta(
        &self,
        track_id: u16,
        frame_id: u32,
        capture_pts_us: u64,
        mut ready: ReadyFrame,
    ) {
        ready.track_id = track_id;
        ready.frame_id = frame_id;
        ready.capture_pts_us = capture_pts_us;
        self.last_capture_pts_us
            .store(capture_pts_us, Ordering::Relaxed);
        if let Some(sink) = self.sink.lock().clone() {
            let materialized = ready.materialize_color_image();
            sink(RgbaFrameView {
                track_id,
                frame_id,
                capture_pts_us,
                width: ready.width,
                height: ready.height,
                rgba: color32_as_rgba(materialized.pixels()),
            });
        }
        let replaced = self.frame.lock().replace(ready);
        if let Some(old) = replaced {
            #[cfg(target_os = "macos")]
            if let Some(old_gpu) = old.gpu_frame {
                self.recycle_gpu_frame(old_gpu);
            }
            self.recycle_image(old.image);
        }
        self.decoded.fetch_add(1, Ordering::Relaxed);
        if let Some(repaint) = &self.repaint {
            repaint();
        }
    }

    /// Replaces the backend description and pixel format shown in the toolbar and smoke logs.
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

    /// Records the duration of the most recent decode step in microseconds.
    pub fn record_decode_us(&self, decode_us: u32) {
        self.last_decode_us.store(decode_us, Ordering::Relaxed);
    }

    /// Returns a snapshot of the backend metadata including the latest decode duration.
    pub fn decoder_info(&self) -> DecoderInfo {
        let mut info = self.info.lock().clone();
        info.last_decode_us = self.last_decode_us.load(Ordering::Relaxed);
        info
    }

    /// Takes the newest decoded frame, if one arrived since the last call.
    pub fn take(&self) -> Option<ReadyFrame> {
        self.frame.lock().take()
    }

    /// Discards an unread frame while restarting a decoder process without resetting counters.
    /// Normal end-of-input must not call this: the UI may still take the final flushed picture.
    pub fn discard_pending_frame(&self) {
        *self.frame.lock() = None;
    }

    /// Stores an error message for display and notifies the UI through the repaint callback.
    pub fn set_error(&self, message: impl Into<String>) {
        *self.error.lock() = Some(message.into());
        if let Some(repaint) = &self.repaint {
            repaint();
        }
    }

    /// Returns a clone of the stored error message, if any.
    pub fn error(&self) -> Option<String> {
        self.error.lock().clone()
    }

    /// Returns the number of frames published since the slot was created.
    pub fn decoded(&self) -> u64 {
        self.decoded.load(Ordering::Relaxed)
    }
}

/// A running decoder thread. Dropping it stops the thread.
pub struct Decoder {
    /// Shared frame slot written by the decoder thread and drained by the UI.
    slot: Arc<FrameSlot>,
    /// Set to `true` by [`Self::stop`] so the decoder loop exits.
    stop: Arc<AtomicBool>,
    /// Sender for push-mode decoders; `None` when the caller owns the receiver.
    tx: Option<Sender<EncodedChunk>>,
    /// Handle to the background `prisma-decoder` thread.
    thread: Option<JoinHandle<()>>,
}

impl Decoder {
    /// Starts decoding frames arriving on `rx`.
    ///
    /// The backend is chosen by platform: VideoToolbox + Metal on macOS, Media Foundation + D3D11
    /// compute shaders on Windows, and `ffmpeg` elsewhere. On Windows and macOS `ffmpeg` is used
    /// only when the native backend rejects the stream; `ffmpeg` is the optional path to the
    /// fallback executable. No keyframe recovery callback is installed.
    #[allow(dead_code)]
    pub fn spawn(
        rx: impl Into<ChunkReceiver>,
        ffmpeg: Option<PathBuf>,
        repaint: Option<Box<dyn Fn() + Send + Sync>>,
    ) -> Self {
        Self::spawn_with_recovery(rx, ffmpeg, repaint, None)
    }

    /// Like [`Self::spawn`], with an optional keyframe recovery callback invoked when the decoder
    /// needs an immediate keyframe for the stream.
    pub fn spawn_with_recovery(
        rx: impl Into<ChunkReceiver>,
        ffmpeg: Option<PathBuf>,
        repaint: Option<Box<dyn Fn() + Send + Sync>>,
        on_need_keyframe: Option<KeyframeCallback>,
    ) -> Self {
        Self::spawn_internal(rx.into(), None, ffmpeg, repaint, on_need_keyframe, None)
    }

    /// Starts a decoder with one connection's immutable advertised capability snapshot.
    /// Every backend and fallback handoff receives this same snapshot.
    pub fn spawn_with_recovery_and_capabilities(
        rx: impl Into<ChunkReceiver>,
        ffmpeg: Option<PathBuf>,
        repaint: Option<Box<dyn Fn() + Send + Sync>>,
        on_need_keyframe: Option<KeyframeCallback>,
        declared: Option<ClientCodecCapabilitiesSpec>,
    ) -> Self {
        Self::spawn_internal(rx.into(), None, ffmpeg, repaint, on_need_keyframe, declared)
    }

    /// Spawns a push-driven decoder instance (for example per-display satellite track decoders)
    /// accepting frames via [`Self::send`] and [`Self::send_ex`].
    ///
    /// The decoder owns the receiving end of an internal channel; dropping the returned value or
    /// calling [`Self::stop`] closes the channel and joins the thread.
    #[allow(dead_code)]
    pub fn spawn_push(
        ffmpeg: Option<PathBuf>,
        repaint: Option<Box<dyn Fn() + Send + Sync>>,
        on_need_keyframe: Option<KeyframeCallback>,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        Self::spawn_internal(rx.into(), Some(tx), ffmpeg, repaint, on_need_keyframe, None)
    }

    /// Spawns the `prisma-decoder` thread and selects the platform backend.
    ///
    /// On Windows the Media Foundation backend runs first and hands the channel back when it
    /// cannot take the stream; if an FFmpeg path is available the handback is passed to
    /// `ffmpeg::run`, otherwise the error is published to the slot. On macOS VideoToolbox handles
    /// its own fallback. Other targets use FFmpeg directly. When the OS thread cannot be created
    /// the error is published to the slot and no thread handle is stored.
    fn spawn_internal(
        rx: ChunkReceiver,
        tx: Option<Sender<EncodedChunk>>,
        ffmpeg: Option<PathBuf>,
        repaint: Option<Box<dyn Fn() + Send + Sync>>,
        on_need_keyframe: Option<KeyframeCallback>,
        declared: Option<ClientCodecCapabilitiesSpec>,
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
                    promote_decoder_thread_qos();
                    #[cfg(target_os = "macos")]
                    videotoolbox::run(rx, slot, stop, ffmpeg, on_need_keyframe, declared);
                    #[cfg(windows)]
                    {
                        match mf::run_with_recovery(
                            rx,
                            Arc::clone(&slot),
                            Arc::clone(&stop),
                            on_need_keyframe,
                            declared,
                        ) {
                            Ok(()) => {}
                            Err(handback) => {
                                // Media Foundation refused the stream; hand its still-open channel
                                // and newest keyframe to FFmpeg.
                                if ffmpeg.is_some() {
                                    warn!(
                                        reason = %handback.reason,
                                        "Media Foundation decoder cannot take this stream; using ffmpeg"
                                    );
                                    ffmpeg::run(
                                        handback.rx,
                                        slot,
                                        stop,
                                        ffmpeg,
                                        handback.primed,
                                        declared,
                                    );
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
                        ffmpeg::run(rx, slot, stop, ffmpeg, None, declared);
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

    /// Sends an [`EncodedChunk`] to a push-mode decoder created with [`Self::spawn_push`].
    ///
    /// # Errors
    ///
    /// Returns an error string when the decoder was spawned with an external receiver or when the
    /// decoder thread has already exited and closed the channel.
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
    /// push-mode decoder created with [`Self::spawn_push`].
    ///
    /// A nonzero `capture_pts_us` is recorded as a [`FrameSlot`] PTS hint before conversion,
    /// because [`EncodedChunk`] itself carries no capture timestamp.
    #[allow(dead_code)]
    pub fn send_ex(&self, chunk: VideoChunk) -> Result<(), String> {
        if chunk.capture_pts_us > 0 {
            self.slot
                .record_pts_hint(chunk.track_id, chunk.frame_id, chunk.capture_pts_us);
        }
        self.send(chunk.into_encoded_chunk())
    }

    /// Returns the shared frame slot that this decoder publishes into.
    pub fn slot(&self) -> &Arc<FrameSlot> {
        &self.slot
    }

    /// Stops the decoder thread and blocks until it exits.
    ///
    /// Drops the push-mode sender (if any), sets the stop flag and joins the thread. Calling it
    /// more than once is harmless.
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
///
/// Always returns `false` on other platforms.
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

/// Three-state result of probing one codec's 4:2:0 decoder support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum DecodeSupport {
    /// A Media Foundation decoder could be enumerated and activated while probing. This does
    /// not guarantee that a later `attach`, input/output media type negotiation or decode
    /// succeeds.
    Supported,
    /// Enumeration succeeded and conclusively found no decoder.
    Unsupported,
    /// Probing failed (enumeration, activation, or platform initialisation failure); the result
    /// is inconclusive. V2 advertisement declares it as supported only for H.264 when no codec
    /// is confirmed `Supported`; unknown HEVC/AV1 stay false, and any confirmed codec makes
    /// unknown H.264 false as well.
    Unknown,
}

/// Media Foundation probe of per-codec 4:2:0 decoder availability.
///
/// Each codec carries its own three-state result. `None` from [`probe_420_decoders`] still means
/// the platform has no probe (non-Windows); callers keep the legacy-compatible advertisement in
/// that case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub struct Decoder420Probe {
    /// Media Foundation H.264 4:2:0 decode support.
    pub h264: DecodeSupport,
    /// Media Foundation HEVC 4:2:0 decode support.
    pub hevc: DecodeSupport,
    /// Media Foundation AV1 4:2:0 decode support.
    pub av1: DecodeSupport,
}

/// Probes the platform decoder for per-codec 4:2:0 support.
///
/// Returns `None` on targets without a Media Foundation probe (non-Windows). On Windows every
/// codec has an explicit [`DecodeSupport`] state; transient failures stay [`DecodeSupport::Unknown`]
/// and are not cached. A `Supported` result only proves probe-time enumeration/activation.
#[allow(dead_code)]
pub fn probe_420_decoders() -> Option<Decoder420Probe> {
    #[cfg(windows)]
    {
        mf::probe_420_decoders()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Returns the decode-capability view actually advertised to one authenticated host.
///
/// A missing host name or one without the V2 capability marker selects legacy inference because
/// explicit V2 bits were not sent. V2 hosts are gated by the explicit bits verbatim.
pub(crate) fn decode_capabilities_for_host(
    mut spec: ClientCodecCapabilitiesSpec,
    host_gpu_name: Option<&str>,
) -> ClientCodecCapabilitiesSpec {
    let host_supports_v2 =
        host_gpu_name.is_some_and(prismadesk_proto::host_supports_client_codec_caps_v2);
    if !host_supports_v2 {
        spec.supports_420 = None;
    }
    spec
}

/// Decode-side snapshot of the capabilities this client advertised to the host.
///
/// Mirrors the host negotiator's view of the same bits, so the decode gate drops exactly the
/// formats the host could have been told this client cannot decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeclaredDecodeCaps {
    /// Whether the client declared native HEVC 4:4:4 hardware decode.
    supports_hevc_444_hw: bool,
    /// Whether the client declared native AV1 4:4:4 hardware decode.
    supports_av1_444_hw: bool,
    /// Whether the client declared GPU Dual-NV12 reconstruction.
    supports_dual_nv12_shader: bool,
    /// Explicit V2 per-codec 4:2:0 bits; `None` for the legacy advertisement.
    supports_420: Option<Chroma420Caps>,
}

impl DeclaredDecodeCaps {
    /// Builds the decode-side snapshot from a capability advertisement.
    pub fn from_spec(spec: ClientCodecCapabilitiesSpec) -> Self {
        Self {
            supports_hevc_444_hw: spec.supports_hevc_444_hw,
            supports_av1_444_hw: spec.supports_av1_444_hw,
            supports_dual_nv12_shader: spec.supports_dual_nv12_shader,
            supports_420: spec.supports_420,
        }
    }

    /// Whether the client declared `codec` decodable in single-stream 4:2:0.
    ///
    /// Explicit V2 bits are used verbatim, so unknown HEVC/AV1 are never inferred as supported.
    /// Legacy clients (no V2 advertisement) infer HEVC/AV1 4:2:0 from their native 4:4:4 bits,
    /// exactly like the host backend.
    fn decodes_420(&self, codec: VideoCodec) -> bool {
        match self.supports_420 {
            Some(declared) => match codec {
                VideoCodec::H264 => declared.h264,
                VideoCodec::Hevc => declared.hevc,
                VideoCodec::Av1 => declared.av1,
            },
            None => match codec {
                VideoCodec::H264 => true,
                VideoCodec::Hevc => self.supports_hevc_444_hw,
                VideoCodec::Av1 => self.supports_av1_444_hw,
            },
        }
    }

    /// Whether the client declared it can decode `(codec, chroma)`.
    fn allows(&self, codec: VideoCodec, chroma: ChromaFormat) -> bool {
        match (codec, chroma) {
            (VideoCodec::H264, ChromaFormat::Yuv420) => self.decodes_420(VideoCodec::H264),
            (VideoCodec::Hevc, ChromaFormat::Yuv420) => self.decodes_420(VideoCodec::Hevc),
            (VideoCodec::Av1, ChromaFormat::Yuv420) => self.decodes_420(VideoCodec::Av1),
            (VideoCodec::Hevc, ChromaFormat::Yuv444Native) => self.supports_hevc_444_hw,
            (VideoCodec::Av1, ChromaFormat::Yuv444Native) => self.supports_av1_444_hw,
            (
                codec @ (VideoCodec::H264 | VideoCodec::Hevc | VideoCodec::Av1),
                ChromaFormat::Yuv444DualNv12,
            ) => self.supports_dual_nv12_shader && self.decodes_420(codec),
            _ => false,
        }
    }

    /// Whether the client declared it can decode the wire format encoded as `format_tag`.
    ///
    /// The high nibble is the codec (`0 = HEVC`, `1 = AV1`, `2 = H.264`) and the low nibble the
    /// chroma pipeline (`0 = Native`, `1 = Dual-NV12`, `2 = 4:2:0`, `3 = LosslessDirtyTile`), as
    /// pinned by `host::backend::format_tag`. Unknown nibbles are rejected conservatively.
    pub fn allows_format_tag(&self, format_tag: u16) -> bool {
        let codec = match format_tag >> 4 {
            0 => VideoCodec::Hevc,
            1 => VideoCodec::Av1,
            2 => VideoCodec::H264,
            _ => return false,
        };
        let chroma = match format_tag & 0x0f {
            0 => ChromaFormat::Yuv444Native,
            1 => ChromaFormat::Yuv444DualNv12,
            2 => ChromaFormat::Yuv420,
            3 => ChromaFormat::LosslessDirtyTile,
            _ => return false,
        };
        self.allows(codec, chroma)
    }
}

/// Minimum interval between warnings about frames dropped by a [`DecodeGate`].
pub const DROPPED_FORMAT_WARN_INTERVAL: Duration = Duration::from_secs(2);

/// Drops encoded frames whose `(codec, chroma)` format was not declared decodable.
///
/// Dropping happens before any decoder session is created, so an incompatible format neither
/// allocates a decoder nor terminates the decode thread. The gate re-checks every frame, so
/// once a track is reconfigured to a decodable format the same decoder loop resumes decoding.
#[derive(Debug)]
pub struct DecodeGate {
    /// Capabilities advertised by the viewer; `None` allows every format.
    declared: Option<DeclaredDecodeCaps>,
    /// Total frames rejected by this gate.
    dropped: u64,
    /// Number of warnings emitted so far (rate-limited by `warn_interval`).
    warnings: u64,
    /// When the most recent warning was emitted.
    last_warn: Option<Instant>,
    /// Minimum interval between warnings; zero warns on every dropped frame.
    warn_interval: Duration,
}

impl DecodeGate {
    /// Creates a gate from one connection's immutable capability snapshot.
    /// `None` retains the legacy permissive behavior for direct decoder users without a declaration.
    pub fn from_capabilities(declared: Option<ClientCodecCapabilitiesSpec>) -> Self {
        Self::new(
            declared.map(DeclaredDecodeCaps::from_spec),
            DROPPED_FORMAT_WARN_INTERVAL,
        )
    }

    /// Creates a gate with explicit capabilities and warning interval.
    fn new(declared: Option<DeclaredDecodeCaps>, warn_interval: Duration) -> Self {
        Self {
            declared,
            dropped: 0,
            warnings: 0,
            last_warn: None,
            warn_interval,
        }
    }

    /// Creates the legacy permissive gate used before a connection publishes its capabilities.
    pub(crate) fn permissive() -> Self {
        Self::new(None, DROPPED_FORMAT_WARN_INTERVAL)
    }

    /// Replaces the advertised snapshot used by this gate.
    pub(crate) fn set_declared(&mut self, spec: ClientCodecCapabilitiesSpec) {
        self.declared = Some(DeclaredDecodeCaps::from_spec(spec));
    }

    /// Returns `true` when `chunk` may be handed to the decoder.
    pub fn accepts(&mut self, chunk: &EncodedChunk) -> bool {
        self.accepts_with_format_tag(chunk, format_tag(chunk.codec, chunk.chroma))
    }

    /// Returns `true` when the original wire `format_tag` is declared decodable.
    ///
    /// The viewer passes the unmodified shard tag here so tolerant legacy parsing cannot turn an
    /// unknown nibble into a supported codec that bypasses this gate. Direct decoder callers
    /// without a wire tag retain the historical enum-derived check through `accepts`. Drops are
    /// counted and warned at the same rate regardless of which entry point rejected the frame.
    pub fn accepts_with_format_tag(&mut self, chunk: &EncodedChunk, tag: u16) -> bool {
        let Some(declared) = self.declared else {
            return true;
        };
        if declared.allows_format_tag(tag) {
            return true;
        }
        self.reject(chunk, tag)
    }

    /// Validates both original tags of a Dual-NV12 pair and requires matching codec/chroma.
    /// Without a declaration this retains the legacy tolerant pairing behavior.
    pub fn accepts_dual_with_format_tags(
        &mut self,
        chunk: &EncodedChunk,
        primary_tag: u16,
        aux_tag: u16,
    ) -> bool {
        let Some(declared) = self.declared else {
            return true;
        };
        let primary_allowed = declared.allows_format_tag(primary_tag);
        let aux_allowed = declared.allows_format_tag(aux_tag);
        if chunk.chroma == ChromaFormat::Yuv444DualNv12
            && primary_tag == aux_tag
            && primary_allowed
            && aux_allowed
        {
            return true;
        }
        self.reject(chunk, if primary_allowed { aux_tag } else { primary_tag })
    }

    /// Counts and reports a rejected frame, returning `false` for the call site.
    fn reject(&mut self, chunk: &EncodedChunk, tag: u16) -> bool {
        self.dropped = self.dropped.saturating_add(1);
        let due = self
            .last_warn
            .is_none_or(|at| at.elapsed() >= self.warn_interval);
        if due {
            self.last_warn = Some(Instant::now());
            self.warnings = self.warnings.saturating_add(1);
            let tag_hex = format!("0x{tag:02x}");
            warn!(
                track_id = chunk.track_id,
                frame_id = chunk.frame_id,
                codec = ?chunk.codec,
                chroma = ?chunk.chroma,
                format_tag = %tag_hex,
                dropped_frames = self.dropped,
                "dropping encoded frame in a format the client declared undecodable; waiting for a compatible stream"
            );
        }
        false
    }

    /// Number of frames dropped so far.
    #[cfg(test)]
    fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Number of warnings emitted so far.
    #[cfg(test)]
    fn warnings(&self) -> u64 {
        self.warnings
    }
}

/// Outcome of [`recv_allowed`].
#[derive(Debug)]
pub enum RecvOutcome {
    /// Next frame whose format the client declared decodable.
    Chunk(EncodedChunk),
    /// The decoder stop flag was set.
    Stopped,
    /// The sender side of the channel was dropped.
    Disconnected,
}

/// Unified encoded-frame receiver backed either by a standard `mpsc::Receiver` (legacy/push/test
/// paths) or directly by a bounded `SyncVideoConsumer` (production zero-wait wakeups).
pub enum ChunkReceiver {
    Channel(Receiver<EncodedChunk>),
    Bounded(crate::viewer::media_flow::SyncVideoConsumer<EncodedChunk>),
}

impl From<Receiver<EncodedChunk>> for ChunkReceiver {
    fn from(rx: Receiver<EncodedChunk>) -> Self {
        Self::Channel(rx)
    }
}

impl ChunkReceiver {
    pub fn recv_timeout(&self, timeout: Duration) -> Result<EncodedChunk, RecvTimeoutError> {
        match self {
            Self::Channel(rx) => rx.recv_timeout(timeout),
            Self::Bounded(consumer) => consumer.recv_timeout(timeout),
        }
    }

    #[allow(dead_code)]
    pub fn try_recv(&self) -> Result<EncodedChunk, std::sync::mpsc::TryRecvError> {
        match self {
            Self::Channel(rx) => rx.try_recv(),
            Self::Bounded(consumer) => consumer.try_recv(),
        }
    }

    #[cfg(test)]
    pub fn try_iter(&self) -> std::vec::IntoIter<EncodedChunk> {
        let mut items = Vec::new();
        while let Ok(item) = self.try_recv() {
            items.push(item);
        }
        items.into_iter()
    }
}

/// Promotes the calling macOS decoder thread to `QOS_CLASS_USER_INTERACTIVE` so Apple Silicon
/// schedules VideoToolbox + Metal conversion on high-performance P-cores.
#[cfg(target_os = "macos")]
fn promote_decoder_thread_qos() {
    const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
    }
    // SAFETY: `pthread_set_qos_class_self_np` only adjusts the calling thread's QoS hint and takes
    // scalar parameters with no pointer preconditions.
    let _ = unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
}

/// Single-frame lookahead wrapper over [`ChunkReceiver`] so decoders can detect queued backlog
/// in O(1) and skip redundant GPU color conversion / readback on superseded intermediate frames.
#[cfg(target_os = "macos")]
pub(crate) struct PeekableChunkReceiver {
    rx: ChunkReceiver,
    prefetched: Option<EncodedChunk>,
}

#[cfg(target_os = "macos")]
impl PeekableChunkReceiver {
    pub(crate) fn new(rx: ChunkReceiver) -> Self {
        Self {
            rx,
            prefetched: None,
        }
    }

    pub(crate) fn recv_allowed(
        &mut self,
        stop: &AtomicBool,
        gate: &mut DecodeGate,
    ) -> RecvOutcome {
        if let Some(chunk) = self.prefetched.take() {
            return if stop.load(Ordering::Relaxed) {
                RecvOutcome::Stopped
            } else {
                RecvOutcome::Chunk(chunk)
            };
        }
        recv_allowed(&self.rx, stop, gate)
    }

    pub(crate) fn peek_allowed(&mut self, gate: &mut DecodeGate) -> Option<&EncodedChunk> {
        if self.has_pending_allowed(gate) {
            self.prefetched.as_ref()
        } else {
            None
        }
    }

    pub(crate) fn has_pending_allowed(&mut self, gate: &mut DecodeGate) -> bool {
        if self.prefetched.is_some() {
            return true;
        }
        loop {
            match self.rx.try_recv() {
                Ok(chunk) if gate.accepts(&chunk) => {
                    self.prefetched = Some(chunk);
                    return true;
                }
                Ok(_) => continue,
                Err(_) => return false,
            }
        }
    }

    pub(crate) fn into_inner(self) -> ChunkReceiver {
        self.rx
    }
}

/// Waits for the next encoded chunk that passes `gate`.
///
/// Polls the receiver with [`RECV_POLL`] so the stop flag is observed within that interval.
/// Chunks rejected by the gate are discarded in place, keeping the decoder thread alive for a
/// later reconfiguration to a decodable format.
pub fn recv_allowed(
    rx: &ChunkReceiver,
    stop: &AtomicBool,
    gate: &mut DecodeGate,
) -> RecvOutcome {
    loop {
        if stop.load(Ordering::Relaxed) {
            return RecvOutcome::Stopped;
        }
        match rx.recv_timeout(RECV_POLL) {
            Ok(chunk) if gate.accepts(&chunk) => return RecvOutcome::Chunk(chunk),
            Ok(_) => continue,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return RecvOutcome::Disconnected,
        }
    }
}

/// Locates the `ffmpeg` executable used as the fallback decoder.
///
/// When `configured` is non-empty only that path is checked, and `None` is returned when it is
/// not an existing file. Otherwise `PATH` is searched first, followed by platform-specific common
/// install locations.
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
/// Reinterprets an `egui::Color32` slice as its packed `RGBA8` byte view (`4 * len` bytes).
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
        assert_eq!(
            (ready.track_id, ready.frame_id, ready.capture_pts_us),
            (3, 42, 777_888)
        );
        assert_eq!(ready.image.as_raw()[0..4], [9, 8, 7, 255]);
        assert!(slot.take().is_none());
        assert_eq!(slot.decoded(), 3);
        assert!(slot.error().is_none());
        slot.set_error("boom");
        assert_eq!(slot.error().as_deref(), Some("boom"));
    }

    fn chunk(codec: VideoCodec, chroma: ChromaFormat) -> EncodedChunk {
        EncodedChunk {
            track_id: 1,
            frame_id: 1,
            bitstream: Bytes::from_static(&[0, 0, 0, 1, 0x40, 0x01]),
            aux_chroma_bitstream: None,
            width: 64,
            height: 64,
            is_keyframe: true,
            is_intra_refresh: false,
            codec,
            chroma,
        }
    }

    fn declared(
        supports_hevc_444_hw: bool,
        supports_av1_444_hw: bool,
        supports_dual_nv12_shader: bool,
        supports_420: Option<Chroma420Caps>,
    ) -> Option<DeclaredDecodeCaps> {
        Some(DeclaredDecodeCaps::from_spec(ClientCodecCapabilitiesSpec {
            supports_hevc_444_hw,
            supports_av1_444_hw,
            supports_dual_nv12_shader,
            supports_hdr10: false,
            max_refresh_hz: 120,
            supports_420,
        }))
    }

    #[test]
    fn decode_gate_matches_declared_formats_by_wire_format_tag() {
        let legacy = declared(false, false, false, None).expect("declared");
        assert!(legacy.allows_format_tag(format_tag(VideoCodec::H264, ChromaFormat::Yuv420)));
        assert!(!legacy.allows_format_tag(format_tag(VideoCodec::Hevc, ChromaFormat::Yuv420)));
        assert!(!legacy.allows_format_tag(format_tag(VideoCodec::Av1, ChromaFormat::Yuv420)));
        assert!(!legacy.allows_format_tag(format_tag(VideoCodec::Hevc, ChromaFormat::Yuv444Native)));
        assert!(!legacy.allows_format_tag(0x20)); // H.264 native 4:4:4 is never advertised
        assert!(!legacy.allows_format_tag(0x21)); // Dual-NV12 needs the shader bit
        assert!(!legacy.allows_format_tag(0xff)); // unknown codec/chroma nibbles

        let legacy_dual = declared(false, false, true, None).expect("declared");
        assert!(legacy_dual.allows_format_tag(0x21)); // H.264 Dual-NV12
        assert!(legacy_dual.allows_format_tag(0x22)); // H.264 4:2:0 always remains decodable
        assert!(!legacy_dual.allows_format_tag(0x01)); // HEVC Dual-NV12 needs HEVC 4:2:0
        assert!(!legacy_dual.allows_format_tag(0x11)); // AV1 Dual-NV12 needs AV1 4:2:0

        let legacy_hevc = declared(true, false, false, None).expect("declared");
        assert!(legacy_hevc.allows_format_tag(0x02)); // HEVC 4:2:0 inferred from 4:4:4
        assert!(legacy_hevc.allows_format_tag(0x00)); // HEVC native 4:4:4
        assert!(!legacy_hevc.allows_format_tag(0x12)); // AV1 4:2:0 stays unsupported

        let v2_hevc = declared(
            false,
            false,
            false,
            Some(Chroma420Caps {
                h264: false,
                hevc: true,
                av1: false,
            }),
        )
        .expect("declared");
        assert!(v2_hevc.allows_format_tag(0x02));
        assert!(!v2_hevc.allows_format_tag(0x22));
        assert!(!v2_hevc.allows_format_tag(0x12));
        assert!(!v2_hevc.allows_format_tag(0x20)); // H.264 native 4:4:4 is never advertised
        assert!(!v2_hevc.allows_format_tag(0x00));

        let v2_none = declared(
            false,
            false,
            false,
            Some(Chroma420Caps {
                h264: false,
                hevc: false,
                av1: false,
            }),
        )
        .expect("declared");
        assert!(!v2_none.allows_format_tag(0x22));
        assert!(!v2_none.allows_format_tag(0x02));
        assert!(!v2_none.allows_format_tag(0x12));
    }

    #[test]
    fn decode_gate_host_views_match_legacy_and_v2_advertisements() {
        let spec = ClientCodecCapabilitiesSpec {
            supports_hevc_444_hw: true,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: true,
            supports_hdr10: false,
            max_refresh_hz: 120,
            supports_420: Some(Chroma420Caps {
                h264: false,
                hevc: false,
                av1: true,
            }),
        };
        let legacy_spec = decode_capabilities_for_host(spec, Some("Legacy GPU"));
        let v2_spec = decode_capabilities_for_host(spec, Some("Test GPU;caps=420v2"));
        assert_eq!(legacy_spec.supports_420, None);
        assert_eq!(v2_spec, spec);

        let cases = [
            (VideoCodec::H264, ChromaFormat::Yuv420, true, false),
            (VideoCodec::Hevc, ChromaFormat::Yuv420, true, false),
            (VideoCodec::Av1, ChromaFormat::Yuv420, false, true),
            (
                VideoCodec::H264,
                ChromaFormat::Yuv444DualNv12,
                true,
                false,
            ),
            (
                VideoCodec::Hevc,
                ChromaFormat::Yuv444DualNv12,
                true,
                false,
            ),
            (
                VideoCodec::Av1,
                ChromaFormat::Yuv444DualNv12,
                false,
                true,
            ),
            (
                VideoCodec::H264,
                ChromaFormat::Yuv444Native,
                false,
                false,
            ),
            (
                VideoCodec::Hevc,
                ChromaFormat::Yuv444Native,
                true,
                true,
            ),
            (
                VideoCodec::Av1,
                ChromaFormat::Yuv444Native,
                false,
                false,
            ),
        ];
        for (codec, chroma, legacy_expected, v2_expected) in cases {
            let frame = chunk(codec, chroma);
            let mut legacy = DecodeGate::from_capabilities(Some(legacy_spec));
            let mut v2 = DecodeGate::from_capabilities(Some(v2_spec));
            assert_eq!(
                legacy.accepts(&frame),
                legacy_expected,
                "legacy gate mismatch for {codec:?} {chroma:?}"
            );
            assert_eq!(
                v2.accepts(&frame),
                v2_expected,
                "V2 gate mismatch for {codec:?} {chroma:?}"
            );
        }
    }

    #[test]
    fn decode_gate_host_view_without_explicit_bits_preserves_legacy_inference() {
        let spec = ClientCodecCapabilitiesSpec {
            supports_hevc_444_hw: true,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: true,
            supports_hdr10: false,
            max_refresh_hz: 120,
            supports_420: None,
        };
        for host in [None, Some("Legacy GPU"), Some("Test GPU;caps=420v2")] {
            let view = decode_capabilities_for_host(spec, host);
            assert_eq!(view, spec, "host view changed for {host:?}");
            for (codec, chroma, expected) in [
                (VideoCodec::H264, ChromaFormat::Yuv420, true),
                (VideoCodec::Hevc, ChromaFormat::Yuv420, true),
                (VideoCodec::Av1, ChromaFormat::Yuv420, false),
                (VideoCodec::H264, ChromaFormat::Yuv444DualNv12, true),
                (VideoCodec::Hevc, ChromaFormat::Yuv444DualNv12, true),
                (VideoCodec::Av1, ChromaFormat::Yuv444DualNv12, false),
                (VideoCodec::H264, ChromaFormat::Yuv444Native, false),
                (VideoCodec::Hevc, ChromaFormat::Yuv444Native, true),
                (VideoCodec::Av1, ChromaFormat::Yuv444Native, false),
            ] {
                let mut gate = DecodeGate::from_capabilities(Some(view));
                assert_eq!(
                    gate.accepts(&chunk(codec, chroma)),
                    expected,
                    "legacy inference mismatch for {host:?} {codec:?} {chroma:?}"
                );
            }
        }
    }

    #[test]
    fn decode_gate_re_evaluates_host_view_before_auth_and_across_reconnects() {
        let spec = ClientCodecCapabilitiesSpec {
            supports_hevc_444_hw: false,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: true,
            supports_hdr10: false,
            max_refresh_hz: 60,
            supports_420: Some(Chroma420Caps {
                h264: false,
                hevc: true,
                av1: false,
            }),
        };
        let h264 = chunk(VideoCodec::H264, ChromaFormat::Yuv420);
        let h264_dual = chunk(VideoCodec::H264, ChromaFormat::Yuv444DualNv12);
        let hevc = chunk(VideoCodec::Hevc, ChromaFormat::Yuv420);
        let v2 = Some("Test GPU;caps=420v2");

        let mut gate = DecodeGate::permissive();
        assert!(gate.accepts(&h264), "pre-auth must allow H.264");
        assert!(gate.accepts(&h264_dual), "pre-auth must allow Dual-NV12");
        assert!(gate.accepts(&hevc), "pre-auth must allow HEVC");

        for (host, h264_expected, hevc_expected) in [
            (v2, false, true),
            (Some("Legacy GPU"), true, false),
            (v2, false, true),
        ] {
            gate.set_declared(decode_capabilities_for_host(spec, host));
            assert_eq!(gate.accepts(&h264), h264_expected, "H.264 for {host:?}");
            assert_eq!(
                gate.accepts(&h264_dual),
                h264_expected,
                "H.264 Dual-NV12 for {host:?}"
            );
            assert_eq!(gate.accepts(&hevc), hevc_expected, "HEVC for {host:?}");
        }

        gate = DecodeGate::permissive();
        assert!(gate.accepts(&h264), "reconnect must reset H.264");
        assert!(gate.accepts(&h264_dual), "reconnect must reset Dual-NV12");
        assert!(gate.accepts(&hevc), "reconnect must reset HEVC");
    }

    #[test]
    fn decode_gate_drops_undecodable_frames_keeps_the_loop_alive_and_resumes_after_reconfiguration() {
        let caps = declared(
            false,
            false,
            false,
            Some(Chroma420Caps {
                h264: false,
                hevc: true,
                av1: false,
            }),
        );
        let mut gate = DecodeGate::new(caps, DROPPED_FORMAT_WARN_INTERVAL);
        let (tx, rx) = mpsc::channel();
        let rx = ChunkReceiver::from(rx);
        let stop = AtomicBool::new(false);

        tx.send(chunk(VideoCodec::H264, ChromaFormat::Yuv420)).unwrap();
        tx.send(chunk(VideoCodec::Av1, ChromaFormat::Yuv420)).unwrap();
        tx.send(chunk(VideoCodec::Hevc, ChromaFormat::Yuv420)).unwrap();

        match recv_allowed(&rx, &stop, &mut gate) {
            RecvOutcome::Chunk(got) => {
                assert_eq!(got.codec, VideoCodec::Hevc);
                assert_eq!(got.chroma, ChromaFormat::Yuv420);
            }
            _ => panic!("the first decodable frame must be delivered"),
        }
        assert_eq!(gate.dropped(), 2, "undecodable frames must be discarded");
        assert_eq!(gate.warnings(), 1, "drops are reported by one rate-limited warning");

        // Undecodable frames keep being dropped without exiting the decoder thread, and once the
        // track is reconfigured to a decodable format the same loop resumes decoding.
        tx.send(chunk(VideoCodec::Av1, ChromaFormat::Yuv420)).unwrap();
        tx.send(chunk(VideoCodec::Hevc, ChromaFormat::Yuv420)).unwrap();
        match recv_allowed(&rx, &stop, &mut gate) {
            RecvOutcome::Chunk(got) => assert_eq!(got.codec, VideoCodec::Hevc),
            _ => panic!("decoding must resume once an allowed format arrives"),
        }
        assert_eq!(gate.dropped(), 3);
        assert_eq!(gate.warnings(), 1, "a second drop within the interval must not warn again");

        drop(tx);
        assert!(matches!(
            recv_allowed(&rx, &stop, &mut gate),
            RecvOutcome::Disconnected
        ));
    }

    #[test]
    fn decode_gate_emits_rate_limited_warnings_and_honours_stop() {
        let caps = declared(
            false,
            false,
            false,
            Some(Chroma420Caps {
                h264: false,
                hevc: false,
                av1: false,
            }),
        );
        let mut gate = DecodeGate::new(caps, Duration::ZERO);
        for _ in 0..3 {
            assert!(!gate.accepts(&chunk(VideoCodec::H264, ChromaFormat::Yuv420)));
        }
        assert_eq!(gate.dropped(), 3);
        assert_eq!(gate.warnings(), 3, "zero interval allows every drop to warn");

        let (tx, rx) = mpsc::channel();
        let rx = ChunkReceiver::from(rx);
        tx.send(chunk(VideoCodec::H264, ChromaFormat::Yuv420)).unwrap();
        let stop = AtomicBool::new(true);
        assert!(matches!(
            recv_allowed(&rx, &stop, &mut gate),
            RecvOutcome::Stopped
        ));
    }

    #[test]
    fn decode_gate_rejects_an_unknown_original_tag_instead_of_its_h264_alias() {
        let caps = declared(false, false, false, None);
        let mut gate = DecodeGate::new(caps, DROPPED_FORMAT_WARN_INTERVAL);
        let aliased = chunk(VideoCodec::H264, ChromaFormat::Yuv420);
        assert!(!gate.accepts_with_format_tag(&aliased, 0x32));
        assert_eq!(gate.dropped(), 1);
        assert!(gate.accepts_with_format_tag(&aliased, 0x22));

        let mut legacy = DecodeGate::new(None, DROPPED_FORMAT_WARN_INTERVAL);
        assert!(legacy.accepts_with_format_tag(&aliased, 0x32));
    }

    #[test]
    fn decode_gate_requires_matching_declared_dual_nv12_raw_tags() {
        let caps = declared(true, false, true, None);
        let mut gate = DecodeGate::new(caps, DROPPED_FORMAT_WARN_INTERVAL);
        let dual = chunk(VideoCodec::H264, ChromaFormat::Yuv444DualNv12);
        assert!(gate.accepts_dual_with_format_tags(&dual, 0x21, 0x21));
        assert!(!gate.accepts_dual_with_format_tags(&dual, 0x21, 0x32));
        assert!(!gate.accepts_dual_with_format_tags(&dual, 0x21, 0x01));
        assert_eq!(gate.dropped(), 2);

        let mut legacy = DecodeGate::new(None, DROPPED_FORMAT_WARN_INTERVAL);
        assert!(legacy.accepts_dual_with_format_tags(&dual, 0x21, 0x32));
    }

    #[test]
    fn decode_gate_without_a_declaration_allows_every_format() {
        let mut gate = DecodeGate::new(None, DROPPED_FORMAT_WARN_INTERVAL);
        assert!(gate.accepts(&chunk(VideoCodec::H264, ChromaFormat::Yuv420)));
        assert!(gate.accepts(&chunk(VideoCodec::Av1, ChromaFormat::Yuv444Native)));
        assert_eq!(gate.dropped(), 0);
    }

    #[test]
    fn run_tokens_keep_single_dual_and_rebuild_callbacks_distinct() {
        let mut tokens = RunSubmissionTokens::new();
        let single = tokens.allocate();
        let dual = tokens.allocate();
        assert_ne!(single, dual);
        assert_eq!(
            match_dual_submissions(single, dual, dual),
            DualSubmissionMatch::Mismatch,
            "a delayed Single callback cannot collide with the first Dual submission"
        );

        let single_after_dual = tokens.allocate();
        assert_ne!(dual, single_after_dual);
        assert_eq!(
            match_dual_submissions(dual, dual, single_after_dual),
            DualSubmissionMatch::Delayed,
            "a delayed Dual callback stays unknown after returning to Single"
        );

        let rebuilt = tokens.allocate();
        assert!(rebuilt > single_after_dual);
        assert_eq!(
            match_dual_submissions(single_after_dual, rebuilt, rebuilt),
            DualSubmissionMatch::Mismatch,
            "single-side rebuild does not restart the run token space"
        );
        assert_eq!(
            match_dual_submissions(rebuilt, rebuilt, rebuilt),
            DualSubmissionMatch::Current
        );
    }

    #[test]
    fn dual_submission_pairing_recovers_after_a_single_decoder_rebuild() {
        assert_eq!(
            match_dual_submissions(40, 41, 41),
            DualSubmissionMatch::Mismatch,
            "a stale callback from the surviving decoder cannot pair with the rebuilt side"
        );
        assert_eq!(
            match_dual_submissions(41, 40, 41),
            DualSubmissionMatch::Mismatch
        );
        assert_eq!(
            match_dual_submissions(41, 41, 41),
            DualSubmissionMatch::Current,
            "the shared outer token realigns both sides immediately"
        );
        assert_eq!(
            match_dual_submissions(42, 42, 42),
            DualSubmissionMatch::Current,
            "subsequent chunks do not inherit a per-decoder counter offset"
        );
    }

    #[test]
    fn dual_submission_pairing_rejects_reordered_callbacks_and_marks_matching_delay() {
        assert_eq!(
            match_dual_submissions(20, 20, 21),
            DualSubmissionMatch::Delayed,
            "matching delayed images may only publish unknown metadata"
        );
        assert_eq!(
            match_dual_submissions(20, 21, 21),
            DualSubmissionMatch::Mismatch,
            "reordered callbacks from different submissions are dropped"
        );
        assert_eq!(
            match_dual_submissions(21, 21, 21),
            DualSubmissionMatch::Current
        );
    }

    #[test]
    fn dual_pair_cache_pairs_a_fixed_eight_frame_offset_before_trimming() {
        let mut cache = DualPairCache::new(8, 24);
        let mut total_pairs = 0u64;
        let mut last_key = 0u64;
        for submission in 1u64..=16 {
            cache.push_primary(submission, submission);
            if submission > 8 {
                cache.push_aux(submission - 8, submission - 8);
            }
            let mut paired = false;
            while let Some((key, primary, aux)) = cache.pop_pair() {
                assert_eq!(key, primary);
                assert_eq!(key, aux);
                assert!(key > last_key);
                last_key = key;
                total_pairs += 1;
                paired = true;
            }
            cache.trim();
            let (primary_pending, aux_pending) = cache.pending();
            assert!(primary_pending <= 8 && aux_pending <= 8);
            assert!(
                !cache.note_cycle(paired),
                "an eight-frame primary lead still pairs every delayed auxiliary frame"
            );
        }
        assert_eq!(total_pairs, 8, "frames 1..=8 must pair with the lagging auxiliary side");
        assert_eq!(cache.pending(), (8, 0), "frames 9..=16 stay queued within the bound");
    }

    #[test]
    fn dual_pair_cache_pairs_by_key_then_trims_oldest_unpaired_entries() {
        let mut cache = DualPairCache::new(4, 3);
        cache.push_primary(1, "p1");
        cache.push_primary(2, "p2");
        cache.push_aux(2, "a2");
        cache.push_aux(1, "a1");
        assert_eq!(cache.pop_pair(), Some((1, "p1", "a1")));
        assert_eq!(cache.pop_pair(), Some((2, "p2", "a2")));
        assert_eq!(cache.pop_pair(), None);
        cache.trim();
        assert_eq!(cache.pending(), (0, 0));

        // The burst is paired first and trimmed only afterwards, oldest entries first.
        let mut burst = DualPairCache::<u32, u32>::new(4, 3);
        for key in 1..=6 {
            burst.push_primary(key, key);
        }
        burst.push_aux(6, 6);
        assert_eq!(
            burst.pop_pair(),
            Some((6, 6, 6)),
            "pairing must run before capacity eviction"
        );
        burst.trim();
        assert_eq!(burst.pending(), (4, 0));
        assert_eq!(burst.pop_pair(), None, "trimmed keys cannot pair with stale entries");

        burst.push_aux(61, 61);
        burst.push_aux(62, 62);
        burst.push_primary(61, 61);
        assert_eq!(burst.pop_pair(), Some((61, 61, 61)));
        burst.trim();
        assert_eq!(burst.pending(), (4, 1));
    }

    #[test]
    fn dual_pair_cache_flags_recovery_only_after_consecutive_unpaired_cycles() {
        let mut cache = DualPairCache::new(2, 3);
        assert!(!cache.note_cycle(false));
        assert!(!cache.note_cycle(false));
        assert!(
            cache.note_cycle(false),
            "the third consecutive stalled cycle requests recovery"
        );

        cache.push_primary(7, 7);
        cache.push_aux(7, 7);
        let paired = cache.pop_pair().is_some();
        assert!(paired);
        assert!(!cache.note_cycle(paired), "a matched pair resets the stall counter");
        assert!(!cache.note_cycle(false));

        cache.push_primary(1, 1);
        cache.push_primary(2, 2);
        cache.push_primary(3, 3);
        cache.trim();
        assert_eq!(cache.pending(), (2, 0), "unpaired entries stay bounded");
        assert!(!cache.note_cycle(false));
        assert!(cache.note_cycle(false), "stall counting continues from the reset");

        cache.clear();
        assert_eq!(cache.pending(), (0, 0));
        assert!(!cache.note_cycle(false), "clear resets the stall counter");
    }

    #[test]
    fn decode_gates_keep_connection_capability_snapshots_isolated() {
        let hevc = ClientCodecCapabilitiesSpec {
            supports_hevc_444_hw: true,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: false,
            supports_hdr10: false,
            max_refresh_hz: 60,
            supports_420: None,
        };
        let av1 = ClientCodecCapabilitiesSpec {
            supports_hevc_444_hw: false,
            supports_av1_444_hw: true,
            ..hevc
        };
        let mut first = DecodeGate::from_capabilities(Some(hevc));
        let mut second = DecodeGate::from_capabilities(Some(av1));
        assert!(first.accepts(&chunk(VideoCodec::Hevc, ChromaFormat::Yuv444Native)));
        assert!(!first.accepts(&chunk(VideoCodec::Av1, ChromaFormat::Yuv444Native)));
        assert!(!second.accepts(&chunk(VideoCodec::Hevc, ChromaFormat::Yuv444Native)));
        assert!(second.accepts(&chunk(VideoCodec::Av1, ChromaFormat::Yuv444Native)));
        assert!(first.accepts(&chunk(VideoCodec::Hevc, ChromaFormat::Yuv444Native)));
        assert!(DecodeGate::from_capabilities(None)
            .accepts(&chunk(VideoCodec::Av1, ChromaFormat::Yuv444Native)));
    }

    #[test]
    fn publish_with_meta_binds_each_frame_to_its_own_ids_and_pts() {
        let slot = FrameSlot::new(None);
        let views = Arc::new(Mutex::new(Vec::new()));
        let sink_views = Arc::clone(&views);
        slot.set_rgba_sink(Some(Arc::new(move |view| {
            sink_views.lock().push((
                view.track_id,
                view.frame_id,
                view.capture_pts_us,
                view.rgba.to_vec(),
            ));
        })));
        slot.record_pts_hint(9, 90, 777);

        assert_eq!(slot.lookup_pts_hint(9, 91), 0, "a miss returns unknown");
        slot.publish_with_meta(
            9,
            91,
            0,
            DecodedFrame::bgra(1, 1, vec![1, 2, 3, 255]),
        );
        assert_eq!(slot.last_capture_pts_us(), 0);

        let matched_pts = slot.lookup_pts_hint(9, 90);
        assert_eq!(matched_pts, 777, "a miss leaves other hints intact");
        slot.publish_with_meta(
            9,
            90,
            matched_pts,
            DecodedFrame::bgra(1, 1, vec![4, 5, 6, 255]),
        );
        assert_eq!(slot.last_capture_pts_us(), 777);
        slot.publish_with_meta(
            9,
            92,
            0,
            DecodedFrame::rgba(1, 1, vec![7, 8, 9, 255]),
        );
        assert_eq!(slot.last_capture_pts_us(), 0);
        let ready = slot.take().expect("latest ready frame");
        assert_eq!(
            (ready.track_id, ready.frame_id, ready.capture_pts_us),
            (9, 92, 0)
        );

        let views = views.lock();
        assert_eq!(views.len(), 3);
        assert_eq!(views[0].0, 9);
        assert_eq!(views[0].1, 91);
        assert_eq!(views[0].2, 0);
        assert_eq!(views[0].3, vec![3, 2, 1, 255]);
        assert_eq!((views[1].0, views[1].1, views[1].2), (9, 90, 777));
        assert_eq!((views[2].0, views[2].1, views[2].2), (9, 92, 0));
        assert_eq!(slot.decoded(), 3);
    }

    #[test]
    fn frame_slot_recycle_pool_reuses_resident_backing_buffer_in_place() {
        let slot = FrameSlot::new(None);
        let img = egui::ColorImage::filled([16, 16], egui::Color32::WHITE);
        let orig_ptr = img.pixels().as_ptr();

        slot.publish_color_image_with_meta(1, 10, 100, 16, 16, img);
        let ready = slot.take().expect("published image");

        // While an OpenGL texture delta still holds a clone, the image may enter the pool
        // (`strong_count == 2`) but must not be checked out for in-place overwrite.
        let pending_gl_delta = Arc::clone(&ready.image);
        slot.recycle_image(ready.image);
        assert!(slot.checkout_image(16, 16).is_none());

        drop(pending_gl_delta);
        let reused = slot
            .checkout_image(16, 16)
            .expect("resident image reused after delta release");
        assert_eq!(reused.pixels().as_ptr(), orig_ptr);

        // Overwriting an unread frame automatically returns its backing buffer to the pool.
        slot.publish_color_image_with_meta(1, 11, 116, 16, 16, reused);
        let replacement = egui::ColorImage::filled([16, 16], egui::Color32::BLACK);
        slot.publish_color_image_with_meta(1, 12, 132, 16, 16, replacement);
        let recycled_again = slot
            .checkout_image(16, 16)
            .expect("superseded unread image returned to pool");
        assert_eq!(recycled_again.pixels().as_ptr(), orig_ptr);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn frame_slot_gpu_recycle_pool_is_fifo_and_drops_mismatched_sizes() {
        let conv = metal_csc::MetalConverter::new().expect("MetalConverter::new");
        let slot = FrameSlot::new(None);
        slot.set_gpu_surface_enabled(true);
        assert!(slot.gpu_surface_enabled());

        let f1 = Arc::new(conv.allocate_iosurface_frame(16, 16).expect("f1"));
        let f2 = Arc::new(conv.allocate_iosurface_frame(16, 16).expect("f2"));
        let id1 = f1.surface_id();
        let id2 = f2.surface_id();

        slot.publish_gpu_frame_with_meta(1, 1, 10, f1);
        // Publishing f2 overwrites unread f1, returning f1 to the FIFO pool tail.
        slot.publish_gpu_frame_with_meta(1, 2, 20, f2);
        let ready = slot.take().expect("f2 ready");
        assert_eq!(ready.gpu_frame.as_ref().unwrap().surface_id(), id2);
        assert!(ready.image.pixels().is_empty());

        // While GL holds an extra clone of f2, f2 enters the pool (`strong_count == 2`) but cannot
        // be checked out for overwrite.
        let f2_ref = ready.gpu_frame.unwrap();
        let gl_holder = Arc::clone(&f2_ref);
        slot.recycle_gpu_frame(f2_ref);
        assert_eq!(slot.checkout_gpu_frame(16, 16).unwrap().surface_id(), id1);
        assert!(slot.checkout_gpu_frame(16, 16).is_none());

        drop(gl_holder);
        assert_eq!(slot.checkout_gpu_frame(16, 16).unwrap().surface_id(), id2);

        // Requesting a different size drops stale entries from the pool.
        let f3 = Arc::new(conv.allocate_iosurface_frame(16, 16).expect("f3"));
        slot.recycle_gpu_frame(f3);
        assert!(slot.checkout_gpu_frame(32, 32).is_none());
        assert!(slot.checkout_gpu_frame(16, 16).is_none());
    }
}
