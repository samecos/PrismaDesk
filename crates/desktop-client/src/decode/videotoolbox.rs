//! Zero-copy VideoToolbox + Metal hardware decoder for macOS.
//!
//! Supports:
//! - H.264 4:2:0 & High 4:4:4 Predictive (Annex-B -> AVCC)
//! - HEVC 4:2:0 Main, 4:4:4 RExt & 4:4:4 Hardware Lossless (Annex-B -> HVCC)
//! - AV1 4:2:0 Main Profile on Apple Silicon M3/M4/M5+ (Low-overhead OBU -> `av1C` + sanitized OBUs)
//! - Dual-NV12 (`ChromaFormat::Yuv444DualNv12`): two parallel hardware `VTDecompressionSession`s
//!   reconstructed into exact 1:1 subpixel BT.709 Full-Range 4:4:4 `RGBA8` on the GPU via Metal!
//! - Automatic zero-drop handoff to `ffmpeg` for streams VideoToolbox rejects (such as AV1 High
//!   Profile 4:4:4), feeding the newest keyframe (or the triggering chunk) first.
//! - Intra-Refresh & transient-loss resilience via keyframe recovery requests.
//!
//! The entry point is [`run`], which consumes encoded chunks from a channel until it closes or
//! the `stop` flag is set. A primary `VtStreamDecoder` is created from the first chunk that
//! carries parameter sets (H.264/HEVC) or an AV1 sequence header, and a second session is created
//! from `aux_chroma_bitstream` for Dual-NV12 chunks. Sessions are recreated only at keyframe or
//! intra-refresh boundaries when the codec, dimensions, or parameter sets change. Decoded
//! `CVImageBuffer`s are converted from IOSurface-backed textures into `egui::Color32` by
//! [`MetalConverter`] and published to [`FrameSlot`]; failures request a keyframe through the
//! `on_need_keyframe` callback, and repeated failures reset the decoder sessions.
//!
//! When Metal is unavailable the sessions are created for 32BGRA output and copied on the CPU by
//! `copy_bgra_cpu` instead. Capability probes ([`supports_hevc_444_hw`],
//! [`supports_av1_420_hw`], [`supports_av1_444_hw`], [`supports_metal_dual_nv12`]) are cached
//! once per process.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Once, OnceLock};
use std::time::{Duration, Instant};

use objc2_core_foundation::{
    CFBoolean, CFData, CFDictionary, CFMutableDictionary, CFNumber, CFNumberType, CFRetained,
    CFString, CFType,
};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMSampleTimingInfo, CMTime,
    CMVideoFormatDescriptionCreate, CMVideoFormatDescriptionCreateFromH264ParameterSets,
    CMVideoFormatDescriptionCreateFromHEVCParameterSets, kCMBlockBufferAssureMemoryNowFlag,
    kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms,
    kCMSampleAttachmentKey_NotSync, kCMVideoCodecType_AV1, kCMVideoCodecType_H264,
    kCMVideoCodecType_HEVC,
};
use objc2_core_video::{
    CVImageBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow,
    CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_32BGRA,
};
use objc2_metal::MTLCreateSystemDefaultDevice;
use objc2_video_toolbox::{
    VTDecodeFrameFlags, VTDecodeInfoFlags, VTDecompressionOutputCallbackRecord,
    VTDecompressionSession, VTIsHardwareDecodeSupported,
    VTRegisterProfessionalVideoWorkflowVideoDecoders,
    VTRegisterSupplementalVideoDecoderIfAvailable, VTSessionCopyProperty, VTSessionSetProperty,
    kVTDecompressionPropertyKey_RealTime,
    kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
    kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder,
    kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder,
};
use prismadesk_proto::{ChromaFormat, VideoCodec};
use tracing::{debug, info, warn};

use super::metal_csc::{ColorHint, MetalConverter};
use super::{
    DecodeGate, DecodedFrame, DualPairCache, FrameSlot, KeyframeCallback, PeekableChunkReceiver,
    RecvOutcome, RunSubmissionTokens, ffmpeg,
};
use crate::annexb::{
    annex_b_to_avcc, is_aud_or_filler, is_parameter_set, nal_type, parameter_sets,
};
use crate::av1::{self, Av1SequenceInfo};
use crate::viewer::EncodedChunk;

/// High-resolution timescale supporting 60 / 120 / 144 / 160 / 240 Hz without rounding jitter.
///
/// Samples are stamped with a monotonic PTS advancing by 2000 ticks (one 60 Hz frame) per decoded
/// chunk; the values are internal to the session and are not used for A/V sync.
const TIMESCALE: i32 = 120_000;

/// Minimum interval between keyframe recovery requests to avoid flooding the control channel.
const KEYFRAME_REQUEST_COOLDOWN: Duration = Duration::from_millis(120);

/// Maximum consecutive non-keyframe decode errors tolerated before tearing down a single-stream
/// `VTDecompressionSession`. Keeps the session alive across cross-network recovery RTT so RFI
/// frames without parameter sets can still heal in place instead of causing a ~700 ms reset stall.
const SINGLE_MAX_NON_KEYFRAME_ERRORS: u32 = 60;

/// Maximum consecutive non-keyframe decode errors tolerated before rebuilding Dual-NV12 sessions.
const DUAL_MAX_NON_KEYFRAME_ERRORS: u32 = 45;

/// Maximum consecutive superseded intermediate frames decoded with `Frame_DoNotOutputFrame`
/// before forcing a visible output frame.
const MAX_CONSECUTIVE_SKIPPED_OUTPUTS: u32 = 3;

/// Maximum in-flight single-stream asynchronous VideoToolbox decode calls overlapped with Metal.
const MAX_SINGLE_IN_FLIGHT: usize = 2;

/// Maximum number of unpaired Dual-NV12 callback images retained per substream.
const DUAL_PAIR_CACHE_LIMIT: usize = 8;

/// Consecutive Dual-NV12 submissions without a matched pair before requesting a paired rebuild.
const DUAL_PAIR_RECOVERY_AFTER: u32 = 24;

/// Maximum paired rebuilds without progress before handing the stream to FFmpeg (or failing).
const MAX_DUAL_REBUILDS: u32 = 2;

/// Guards one-time process-wide registration of the system VideoToolbox decoders.
static REGISTER_DECODERS: Once = Once::new();

/// Registers the professional video workflow decoders and the supplemental H.264, HEVC, and AV1
/// decoders exactly once per process.
///
/// Registration must happen before capability probes or session creation so the supplemental
/// decoders are available to VideoToolbox.
fn ensure_decoders_registered() {
    // SAFETY: these VideoToolbox functions take no pointers and only register decoders in the
    // current process; `call_once` guarantees they run at most once even under concurrency.
    REGISTER_DECODERS.call_once(|| unsafe {
        VTRegisterProfessionalVideoWorkflowVideoDecoders();
        VTRegisterSupplementalVideoDecoderIfAvailable(kCMVideoCodecType_H264);
        VTRegisterSupplementalVideoDecoderIfAvailable(kCMVideoCodecType_HEVC);
        VTRegisterSupplementalVideoDecoderIfAvailable(kCMVideoCodecType_AV1);
    });
}

/// Returns `true` when this Mac's VideoToolbox hardware decoder natively accepts HEVC RExt 4:4:4.
///
/// The answer is probed once and cached: a minimal 64x64 HEVC RExt Main 4:4:4 VPS/SPS/PPS vector
/// builds a format description and `probe_hw_session` requires a hardware-accelerated session to
/// be created for it. Any failure yields `false`.
pub fn supports_hevc_444_hw() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| {
        ensure_decoders_registered();
        // Minimal 64x64 HEVC RExt Main 4:4:4 VPS / SPS / PPS probe vector.
        const VPS: &[u8] = &[
            64, 1, 12, 1, 255, 255, 4, 8, 0, 0, 3, 0, 158, 8, 0, 0, 3, 0, 0, 30, 149, 152, 9,
        ];
        const SPS: &[u8] = &[
            66, 1, 1, 4, 8, 0, 0, 3, 0, 158, 8, 0, 0, 3, 0, 0, 30, 144, 4, 16, 32, 178, 202, 205,
            36, 153, 94, 2, 208, 16, 0, 0, 3, 0, 16, 0, 0, 3, 1, 224, 128,
        ];
        const PPS: &[u8] = &[68, 1, 193, 114, 134, 12, 66, 36];
        let sets = [VPS.to_vec(), SPS.to_vec(), PPS.to_vec()];
        // SAFETY: the probe slices are complete HEVC parameter-set NAL units that stay alive for
        // the call, and `probe_hw_session` does not retain the returned format description.
        unsafe {
            let Ok(fmt) = nal_format_description(VideoCodec::Hevc, &sets) else {
                return false;
            };
            probe_hw_session(&fmt)
        }
    })
}

/// Returns `true` when this Mac's VideoToolbox hardware decoder natively accepts AV1 Main (4:2:0).
#[allow(dead_code)]
pub fn supports_av1_420_hw() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| {
        ensure_decoders_registered();
        // SAFETY: `VTIsHardwareDecodeSupported` takes a codec type constant and has no pointer
        // preconditions.
        unsafe { VTIsHardwareDecodeSupported(kCMVideoCodecType_AV1) }
    })
}

/// Returns `true` when this Mac's VideoToolbox hardware decoder natively accepts AV1 High (4:4:4).
///
/// Apple M3/M4/M5 hardware AV1 blocks support Main Profile (4:2:0) only; returning `false` here
/// lets RTX 50-series hosts select native hardware HEVC 4:4:4 instead of forcing software AV1 4:4:4.
pub fn supports_av1_444_hw() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| {
        ensure_decoders_registered();
        // SAFETY: `VTIsHardwareDecodeSupported` takes a codec type constant and has no pointer
        // preconditions.
        if unsafe { !VTIsHardwareDecodeSupported(kCMVideoCodecType_AV1) } {
            return false;
        }
        // Minimal AV1 High Profile (seq_profile = 1, 4:4:4) av1C probe vector.
        const AV1C_444: &[u8] = &[129, 33, 0, 0, 10, 7, 56, 102, 39, 251, 59, 96, 128];
        // SAFETY: `AV1C_444` is a complete `av1C` record that stays alive for the call, and
        // `probe_hw_session` does not retain the returned format description.
        unsafe {
            let Ok(fmt) = av1_format_description(AV1C_444, 64, 64) else {
                return false;
            };
            probe_hw_session(&fmt)
        }
    })
}

/// Returns `true` when Metal GPU Dual-NV12 4:4:4 reconstruction + HW 4:2:0 decode are available.
pub fn supports_metal_dual_nv12() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| {
        ensure_decoders_registered();
        // SAFETY: `VTIsHardwareDecodeSupported` takes a codec type constant and has no pointer
        // preconditions.
        MTLCreateSystemDefaultDevice().is_some()
            && unsafe { VTIsHardwareDecodeSupported(kCMVideoCodecType_HEVC) }
    })
}

/// Probes whether a hardware-accelerated `VTDecompressionSession` can be created for `format`.
///
/// Creates a session that requires hardware decoding with a no-op output callback, invalidates it
/// immediately on success, and returns `false` on any error.
///
/// # Safety
///
/// `format` must be a live `CMFormatDescription` reference for the duration of the call.
unsafe fn probe_hw_session(format: &CMFormatDescription) -> bool {
    /// No-op decompression output callback used only while probing session creation.
    extern "C-unwind" fn noop_cb(
        _refcon: *mut c_void,
        _frame_refcon: *mut c_void,
        _status: i32,
        _flags: VTDecodeInfoFlags,
        _image: *mut CVImageBuffer,
        _pts: CMTime,
        _dur: CMTime,
    ) {
    }
    let req_key: &CFType = kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder;
    let req_val: &CFType = CFBoolean::new(true).as_ref();
    let spec = CFDictionary::from_slices(&[req_key], &[req_val]);
    let record = VTDecompressionOutputCallbackRecord {
        decompressionOutputCallback: Some(noop_cb),
        decompressionOutputRefCon: ptr::null_mut(),
    };
    let mut session_ptr: *mut VTDecompressionSession = ptr::null_mut();
    // SAFETY: `format` is live per the caller contract, the callback record and dictionary are
    // valid for the call, and `session_ptr` is checked for null below.
    let status = VTDecompressionSession::create(
        None,
        format,
        Some(spec.as_ref()),
        None,
        &record,
        NonNull::from(&mut session_ptr),
    );
    if status != 0 || session_ptr.is_null() {
        return false;
    }
    // SAFETY: creation succeeded and returned the non-null owned session reference checked above.
    let session = CFRetained::from_raw(NonNull::new_unchecked(session_ptr));
    session.invalidate();
    true
}

/// Identity of a decoded stream configuration; any change requires recreating the VT session.
#[derive(Clone, PartialEq, Eq)]
enum StreamConfigKey {
    /// H.264/HEVC stream identified by codec, deduplicated parameter sets, and coded size.
    Nal {
        /// Codec of the stream (`H264` or `Hevc`).
        codec: VideoCodec,
        /// Parameter-set NAL units used to build the format description.
        sets: Vec<Vec<u8>>,
        /// Coded width in pixels.
        width: u32,
        /// Coded height in pixels.
        height: u32,
    },
    /// AV1 stream identified by its `av1C` configuration record and coded size.
    Av1 {
        /// ISO-BMFF `av1C` configuration record derived from the sequence header.
        av1c: Vec<u8>,
        /// Coded width in pixels.
        width: u32,
        /// Coded height in pixels.
        height: u32,
    },
}

/// Shared state handed to the VideoToolbox output callback as its `refCon`.
///
/// The decoder keeps the boxed allocation alive for the lifetime of its session and frees it in
/// `VtStreamDecoder`'s `Drop` after the session has been invalidated.
struct CallbackCtx {
    /// Channel used by `vt_decode_callback` to deliver `(submission, result)` pairs, where
    /// the submission tag proves which `decode_frame` call produced the image or error.
    tx: mpsc::Sender<(u64, Result<CFRetained<CVImageBuffer>, i32>)>,
}

/// One active VideoToolbox decompression session bound to a single stream configuration.
///
/// Converts input bitstreams into sample buffers, submits them to the session, and collects frames
/// delivered through the `frames` channel by `vt_decode_callback`. Dropping it waits for
/// asynchronous frames, invalidates the session, and frees the callback context.
struct VtStreamDecoder {
    /// Retained VideoToolbox decompression session.
    session: CFRetained<VTDecompressionSession>,
    /// Format description the session was created from.
    format: CFRetained<CMFormatDescription>,
    /// Stream configuration used to detect when the session must be recreated.
    key: StreamConfigKey,
    /// Colour hint passed to the Metal converter for this stream.
    color_hint: ColorHint,
    /// Whether VideoToolbox selected a hardware decoder for this session.
    hardware: bool,
    /// Heap-allocated callback context used as `decompressionOutputRefCon`.
    ctx: *mut CallbackCtx,
    /// Receiver half of the callback channel carrying `(submission, result)` pairs.
    frames: Receiver<(u64, Result<CFRetained<CVImageBuffer>, i32>)>,
    /// Monotonic presentation timestamp in [`TIMESCALE`] units for the next submitted sample.
    next_pts: i64,
    /// Reusable scratch buffer for AVCC/HVCC/OBU sample conversion.
    sample_scratch: Vec<u8>,
}

/// Newest callback image together with whether this decode call produced it.
#[allow(dead_code)]
struct DecodedImage {
    /// Retained image callback result.
    image: CFRetained<CVImageBuffer>,
    /// True only when the callback carrying this image belongs to this call's own submission.
    from_current_submission: bool,
}

impl VtStreamDecoder {
    /// Creates a decoder from the first chunk of a stream, extracting parameter sets (H.264/HEVC)
    /// or the AV1 sequence header from `bitstream`.
    ///
    /// Returns `Ok(None)` when the chunk does not yet carry the configuration needed to build a
    /// format description (for example a leading delta frame), so the caller can request a
    /// keyframe. `use_metal_iosurface` selects IOSurface-backed output instead of 32BGRA.
    ///
    /// # Errors
    ///
    /// Returns an error when the format description or decompression session cannot be created.
    fn from_chunk(
        codec: VideoCodec,
        bitstream: &[u8],
        width: u32,
        height: u32,
        use_metal_iosurface: bool,
    ) -> Result<Option<Self>, String> {
        ensure_decoders_registered();
        match codec {
            VideoCodec::H264 | VideoCodec::Hevc => {
                let sets = parameter_sets(bitstream, codec);
                if sets.is_empty() {
                    return Ok(None);
                }
                // SAFETY: `sets` holds complete parameter-set NAL units returned by
                // `parameter_sets`, and the returned format description does not borrow them.
                let format = unsafe { nal_format_description(codec, &sets)? };
                let key = StreamConfigKey::Nal {
                    codec,
                    sets,
                    width,
                    height,
                };
                Self::create(format, key, ColorHint::default(), use_metal_iosurface).map(Some)
            }
            VideoCodec::Av1 => {
                let Some(seq) = av1::parse_sequence_header(bitstream) else {
                    return Ok(None);
                };
                let hint = ColorHint {
                    matrix: seq.color_matrix(),
                    range: seq.color_range(),
                };
                Self::from_av1_seq(seq, width, height, hint, use_metal_iosurface).map(Some)
            }
        }
    }

    /// Creates an AV1 decoder from a parsed sequence header.
    ///
    /// `width`/`height` are used when non-zero, otherwise the sequence header's maximum frame
    /// dimensions are used for the format description and configuration key.
    ///
    /// # Errors
    ///
    /// Returns an error when the AV1 format description or decompression session cannot be
    /// created.
    fn from_av1_seq(
        seq: Av1SequenceInfo,
        width: u32,
        height: u32,
        hint: ColorHint,
        use_metal_iosurface: bool,
    ) -> Result<Self, String> {
        let w = if width > 0 { width } else { seq.max_frame_width };
        let h = if height > 0 { height } else { seq.max_frame_height };
        // SAFETY: `seq.av1c` is the sequence header's configuration record and the returned format
        // description does not borrow it after the call.
        let format = unsafe { av1_format_description(&seq.av1c, w, h)? };
        let key = StreamConfigKey::Av1 {
            av1c: seq.av1c,
            width: w,
            height: h,
        };
        Self::create(format, key, hint, use_metal_iosurface)
    }

    /// Creates a hardware-accelerated `VTDecompressionSession` for `format`.
    ///
    /// Requests hardware decoding when available and real-time operation. When
    /// `use_metal_iosurface` is true the output buffers are IOSurface-backed and Metal
    /// compatible with no forced pixel format; otherwise the session is pinned to 32BGRA output
    /// for the CPU fallback path.
    ///
    /// # Errors
    ///
    /// Returns an error when `VTDecompressionSession::create` fails or returns null; the callback
    /// context is released in that case.
    fn create(
        format: CFRetained<CMFormatDescription>,
        key: StreamConfigKey,
        color_hint: ColorHint,
        use_metal_iosurface: bool,
    ) -> Result<Self, String> {
        let (tx, frames) = mpsc::channel();
        let ctx = Box::into_raw(Box::new(CallbackCtx { tx }));
        let record = VTDecompressionOutputCallbackRecord {
            decompressionOutputCallback: Some(vt_decode_callback),
            decompressionOutputRefCon: ctx.cast(),
        };

        // SAFETY: VideoToolbox property-key constants are immutable `CFString` references valid
        // for the process lifetime.
        let hw_key: &CFType = unsafe { kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder };
        let true_val: &CFType = CFBoolean::new(true).as_ref();
        let decoder_spec = CFDictionary::from_slices(&[hw_key], &[true_val]);

        let empty_iosurface = CFDictionary::<CFString, CFType>::from_slices(&[], &[]);
        // SAFETY: `cf_number` only reads the stack `i32` during the call.
        let bgra_num = unsafe { cf_number(kCVPixelFormatType_32BGRA as i32) };
        let attributes = if use_metal_iosurface {
            // SAFETY: pixel-buffer attribute keys are immutable CoreVideo constants valid for the
            // process lifetime.
            let k0: &CFType = unsafe { kCVPixelBufferIOSurfacePropertiesKey };
            let v0: &CFType = empty_iosurface.as_ref();
            // SAFETY: same as above; `kCVPixelBufferMetalCompatibilityKey` is a CoreVideo
            // constant.
            let k1: &CFType = unsafe { kCVPixelBufferMetalCompatibilityKey };
            let v1: &CFType = true_val;
            CFDictionary::from_slices(&[k0, k1], &[v0, v1])
        } else {
            // SAFETY: `kCVPixelBufferPixelFormatTypeKey` is a CoreVideo constant valid for the
            // process lifetime.
            let k0: &CFType = unsafe { kCVPixelBufferPixelFormatTypeKey };
            let v0: &CFType = &*bgra_num;
            CFDictionary::from_slices(&[k0], &[v0])
        };

        let mut session_ptr: *mut VTDecompressionSession = ptr::null_mut();
        // SAFETY: `format`, the decoder specification and attributes dictionaries, and the
        // callback record are all valid for the call; `session_ptr` is a valid out pointer that
        // is checked below, and `ctx` stays alive until the session is dropped or the error path
        // frees it.
        let status = unsafe {
            VTDecompressionSession::create(
                None,
                &format,
                Some(decoder_spec.as_ref()),
                Some(attributes.as_ref()),
                &record,
                NonNull::from(&mut session_ptr),
            )
        };
        if status != 0 || session_ptr.is_null() {
            // SAFETY: `ctx` was created with `Box::into_raw` above and no session took ownership
            // because creation failed.
            unsafe { drop(Box::from_raw(ctx)) };
            return Err(format!("VideoToolbox 解码会话创建失败（OSStatus {status}）"));
        }
        // SAFETY: creation succeeded and returned the non-null owned session reference checked
        // above.
        let session = unsafe { CFRetained::from_raw(NonNull::new_unchecked(session_ptr)) };
        // SAFETY: `session` is live, the property key is a static VideoToolbox constant, and the
        // temporary `CFBoolean` stays alive for the duration of the call.
        unsafe {
            let _ = VTSessionSetProperty(
                &session,
                kVTDecompressionPropertyKey_RealTime,
                Some(CFBoolean::new(true).as_ref()),
            );
        }
        // SAFETY: `session` is live and `query_session_using_hw` only reads a session property.
        let hardware = unsafe { query_session_using_hw(&session) };
        info!(
            hardware,
            metal_iosurface = use_metal_iosurface,
            "VideoToolbox decompression session active"
        );

        Ok(Self {
            session,
            format,
            key,
            color_hint,
            hardware,
            ctx,
            frames,
            next_pts: 0,
            sample_scratch: Vec::with_capacity(64 * 1024),
        })
    }

    /// Returns `true` when `codec`, `width`, `height`, or the parameter sets / `av1C` found in
    /// `bitstream` differ from the configuration this session was created with.
    ///
    /// A chunk without parameter sets or an AV1 sequence header is treated as unchanged, and a
    /// switch between the NAL and AV1 configuration kinds always requires recreation.
    fn needs_recreate(&self, codec: VideoCodec, bitstream: &[u8], width: u32, height: u32) -> bool {
        match (&self.key, codec) {
            (
                StreamConfigKey::Nal {
                    codec: cur_codec,
                    sets: cur_sets,
                    width: cur_w,
                    height: cur_h,
                },
                VideoCodec::H264 | VideoCodec::Hevc,
            ) => {
                if *cur_codec != codec || *cur_w != width || *cur_h != height {
                    return true;
                }
                let found = parameter_sets(bitstream, codec);
                !found.is_empty() && &found != cur_sets
            }
            (
                StreamConfigKey::Av1 {
                    av1c: cur_av1c,
                    width: cur_w,
                    height: cur_h,
                },
                VideoCodec::Av1,
            ) => {
                if *cur_w != width || *cur_h != height {
                    return true;
                }
                if let Some(seq) = av1::parse_sequence_header(bitstream) {
                    &seq.av1c != cur_av1c
                } else {
                    false
                }
            }
            _ => true,
        }
    }

    /// Decodes a single bitstream unit and returns the newest `CVImageBuffer` emitted by VT.
    ///
    /// H.264/HEVC Annex-B input is converted to AVCC with parameter sets stripped (they belong in
    /// the format description); AV1 input is sanitized for VideoToolbox. The sample is submitted
    /// with a monotonic PTS advancing by 2000 ticks per call (60 Hz nominal at [`TIMESCALE`]) and
    /// a unique `sourceFrameRefCon` submission tag, then all pending callback results are drained:
    /// the last successful buffer wins, and a callback OSStatus error is returned only when no
    /// frame arrived. The returned image records whether that newest result carries this call's
    /// submission tag; a frame produced by an earlier submission is never attributed to the
    /// current chunk.
    ///
    /// # Errors
    ///
    /// Returns an error when the sample buffer cannot be created, `decode_frame` returns a
    /// non-zero OSStatus, or the callback reported an error without producing a frame.
    #[allow(dead_code)]
    fn decode_image(
        &mut self,
        codec: VideoCodec,
        bitstream: &[u8],
        is_keyframe: bool,
        submission: u64,
        flags: VTDecodeFrameFlags,
    ) -> Result<Option<DecodedImage>, String> {
        if !self.submit_sample(codec, bitstream, is_keyframe, submission, flags)? {
            return Ok(None);
        }
        if flags.contains(VTDecodeFrameFlags::Frame_DoNotOutputFrame) {
            return Ok(None);
        }
        let Some((tag, image)) = self.drain_callbacks()?.pop() else {
            return Ok(None);
        };
        Ok(Some(DecodedImage {
            image,
            from_current_submission: tag == submission,
        }))
    }

    /// Submits one Dual-NV12 substream sample with explicit decode flags and returns every
    /// callback image delivered since submission, each tagged with the shared submission token
    /// that produced it.
    ///
    /// # Errors
    ///
    /// Returns an error when the sample buffer cannot be created, `decode_frame` returns a
    /// non-zero OSStatus, or a callback reported an error without delivering any image.
    #[allow(dead_code)]
    fn decode_images_with_submission(
        &mut self,
        codec: VideoCodec,
        bitstream: &[u8],
        is_keyframe: bool,
        submission: u64,
    ) -> Result<Vec<(u64, CFRetained<CVImageBuffer>)>, String> {
        if !self.submit_sample(
            codec,
            bitstream,
            is_keyframe,
            submission,
            VTDecodeFrameFlags(0),
        )? {
            return Ok(Vec::new());
        }
        self.drain_callbacks()
    }

    /// Converts one access unit, tags it with `submission` and submits it to the session without
    /// draining callback results. Returns `Ok(false)` when the access unit carries no decodable
    /// sample so no callback will be produced.
    fn submit_sample(
        &mut self,
        codec: VideoCodec,
        bitstream: &[u8],
        is_keyframe: bool,
        submission: u64,
        flags: VTDecodeFrameFlags,
    ) -> Result<bool, String> {
        self.sample_scratch.clear();
        let converted = match codec {
            VideoCodec::H264 | VideoCodec::Hevc => {
                annex_b_to_avcc(bitstream, &mut self.sample_scratch, |nal| {
                    let nt = nal_type(nal, codec);
                    is_parameter_set(nt, codec) || is_aud_or_filler(nt, codec)
                })
            }
            VideoCodec::Av1 => av1::sanitize_sample_for_vt(bitstream, &mut self.sample_scratch),
        };
        if !converted || self.sample_scratch.is_empty() {
            return Ok(false);
        }

        // SAFETY: `self.sample_scratch` is non-empty and alive for the call; `sample_buffer`
        // copies the bytes into a new block buffer and returns an owned sample buffer.
        let sample = unsafe { self.sample_buffer(&self.sample_scratch, is_keyframe) }
            .ok_or_else(|| "无法创建 CMSampleBuffer".to_string())?;
        // Tag this submission so the callback can prove which decode call produced a frame.
        // The pointer is an opaque integer tag that is never dereferenced.
        let submission_tag =
            ptr::without_provenance_mut(usize::try_from(submission).unwrap_or(usize::MAX));
        // SAFETY: the session is live, `sample` is a valid one-sample buffer matching the
        // session's format, and the source-frame refcon is only stored and passed back to the
        // callback as an opaque tag without being dereferenced; the final null out pointer
        // disables info flags.
        let status = unsafe {
            self.session
                .decode_frame(&sample, flags, submission_tag, ptr::null_mut())
        };
        self.next_pts += 2_000; // 60 fps nominal step at TIMESCALE = 120_000
        if status != 0 {
            return Err(format!("VideoToolbox 解码失败（OSStatus {status}）"));
        }
        Ok(true)
    }

    /// Drains every pending callback result from this session in arrival order.
    ///
    /// Returns the successful images together with their submission tags. A callback OSStatus
    /// error is returned only when no image arrived during the same drain; otherwise the
    /// delivered images win, matching the historical newest-frame behavior.
    fn drain_callbacks(&mut self) -> Result<Vec<(u64, CFRetained<CVImageBuffer>)>, String> {
        let mut images = Vec::new();
        let mut last_err = None;
        while let Ok((tag, item)) = self.frames.try_recv() {
            match item {
                Ok(buf) => images.push((tag, buf)),
                Err(code) => last_err = Some(code),
            }
        }
        if images.is_empty()
            && let Some(code) = last_err
        {
            return Err(format!("VideoToolbox 回调错误（OSStatus {code}）"));
        }
        Ok(images)
    }

    /// Waits until all asynchronous decode calls submitted to this session have completed.
    fn flush_async(&mut self) {
        // SAFETY: `self.session` is live for the lifetime of `VtStreamDecoder`.
        unsafe {
            self.session.wait_for_asynchronous_frames();
        }
    }

    /// Waits up to `timeout` for the next callback item produced by an asynchronous decode call.
    fn recv_callback_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<(u64, Result<CFRetained<CVImageBuffer>, i32>)>, ()> {
        match self.frames.recv_timeout(timeout) {
            Ok(item) => Ok(Some(item)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(()),
        }
    }

    /// Wraps `sample_bytes` in a `CMBlockBuffer` and a one-sample `CMSampleBuffer` with the
    /// session's format description and the next monotonic PTS.
    ///
    /// When `is_keyframe` is false, the `kCMSampleAttachmentKey_NotSync` attachment is set on
    /// the sample so VideoToolbox treats it as a non-sync frame. Returns `None` when any
    /// CoreMedia creation step fails.
    ///
    /// # Safety
    ///
    /// `self` must stay alive for the duration of the call; the bytes are copied into the block
    /// buffer, so the returned sample does not borrow `sample_bytes`.
    unsafe fn sample_buffer(
        &self,
        sample_bytes: &[u8],
        is_keyframe: bool,
    ) -> Option<CFRetained<CMSampleBuffer>> {
        let mut block_ptr: *mut CMBlockBuffer = ptr::null_mut();
        let status = CMBlockBuffer::create_with_memory_block(
            None,
            ptr::null_mut(),
            sample_bytes.len(),
            None,
            ptr::null(),
            0,
            sample_bytes.len(),
            kCMBlockBufferAssureMemoryNowFlag,
            NonNull::from(&mut block_ptr),
        );
        if status != 0 || block_ptr.is_null() {
            return None;
        }
        // SAFETY: block buffer creation succeeded and `block_ptr` was checked non-null, so it is
        // an owned CoreMedia reference.
        let block = CFRetained::from_raw(NonNull::new_unchecked(block_ptr));
        // SAFETY: the slice pointer is non-null and valid for `sample_bytes.len()` bytes for the
        // duration of the `replace_data_bytes` call.
        let source = NonNull::new_unchecked(sample_bytes.as_ptr().cast_mut().cast::<c_void>());
        if CMBlockBuffer::replace_data_bytes(source, &block, 0, sample_bytes.len()) != 0 {
            return None;
        }

        let pts = CMTime::new(self.next_pts, TIMESCALE);
        let timing = CMSampleTimingInfo {
            duration: CMTime::new(2_000, TIMESCALE),
            presentationTimeStamp: pts,
            decodeTimeStamp: pts,
        };
        let sample_size = sample_bytes.len();
        let mut sample_ptr: *mut CMSampleBuffer = ptr::null_mut();
        let status = CMSampleBuffer::create_ready(
            None,
            Some(&*block),
            Some(&*self.format),
            1,
            1,
            &timing,
            1,
            &sample_size,
            NonNull::from(&mut sample_ptr),
        );
        if status != 0 || sample_ptr.is_null() {
            return None;
        }
        // SAFETY: sample buffer creation succeeded and `sample_ptr` was checked non-null.
        let sample = CFRetained::from_raw(NonNull::new_unchecked(sample_ptr));
        if !is_keyframe
            && let Some(attachments) = sample.sample_attachments_array(true)
        {
            let raw = attachments.value_at_index(0);
            if let Some(raw) = NonNull::new(raw.cast_mut().cast::<CFMutableDictionary>()) {
                let dictionary = CFRetained::retain(raw);
                CFMutableDictionary::set_value(
                    Some(&dictionary),
                    (kCMSampleAttachmentKey_NotSync as *const CFString).cast(),
                    (CFBoolean::new(true) as *const CFBoolean).cast(),
                );
            }
        }
        Some(sample)
    }
}

impl Drop for VtStreamDecoder {
    fn drop(&mut self) {
        // SAFETY: `session` is a live owned session; waiting for asynchronous frames and
        // invalidating it drains every pending callback before `ctx` is freed, so the callback
        // cannot observe a dangling `CallbackCtx`. `ctx` came from `Box::into_raw` in `create`.
        unsafe {
            self.session.wait_for_asynchronous_frames();
            self.session.invalidate();
            drop(Box::from_raw(self.ctx));
        }
    }
}

/// Reads `kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder` from `session` and
/// returns it as a boolean, defaulting to `false` when the property is unavailable.
///
/// # Safety
///
/// `session` must be a live `VTDecompressionSession` reference.
unsafe fn query_session_using_hw(session: &VTDecompressionSession) -> bool {
    let mut prop_out: *const CFBoolean = ptr::null();
    // SAFETY: `session` is live per the caller contract, the key is a static VideoToolbox
    // constant, and `prop_out` is a valid out pointer checked for null below.
    let status = VTSessionCopyProperty(
        session,
        kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
        None,
        (&mut prop_out as *mut *const CFBoolean).cast(),
    );
    if status != 0 || prop_out.is_null() {
        return false;
    }
    // SAFETY: `VTSessionCopyProperty` returned success and a non-null retained property reference
    // that `CFRetained` adopts.
    let retained = CFRetained::from_raw(NonNull::new_unchecked(prop_out.cast_mut()));
    retained.as_bool()
}

/// Wraps a signed 32-bit integer in a Core Foundation `CFNumber`.
///
/// # Safety
///
/// This function is marked `unsafe` only for FFI uniformity; its single precondition is that the
/// stack `value` pointer passed to CoreFoundation stays valid, which it is for this call.
///
/// # Panics
///
/// Panics if `CFNumber` creation fails and returns `None`.
unsafe fn cf_number(value: i32) -> CFRetained<CFNumber> {
    CFNumber::new(None, CFNumberType::SInt32Type, (&value as *const i32).cast()).expect("CFNumber")
}

/// Builds a video format description from H.264 (SPS, PPS) or HEVC (VPS, SPS, PPS) parameter sets.
///
/// Non-HEVC codecs use `CMVideoFormatDescriptionCreateFromH264ParameterSets`; all codecs use a
/// 4-byte NAL length prefix.
///
/// # Errors
///
/// Returns an error when CoreMedia fails to create the format description.
///
/// # Safety
///
/// Every slice in `sets` must contain a complete parameter-set NAL unit and stay alive for the
/// duration of the call.
unsafe fn nal_format_description(
    codec: VideoCodec,
    sets: &[Vec<u8>],
) -> Result<CFRetained<CMFormatDescription>, String> {
    let mut pointers: Vec<*const u8> = sets.iter().map(|set| set.as_ptr()).collect();
    let mut sizes: Vec<usize> = sets.iter().map(|set| set.len()).collect();
    let mut out: *const CMFormatDescription = ptr::null();
    // SAFETY: the pointers and sizes arrays describe `sets` which is alive for the call, and
    // `out` is a valid out pointer checked for null below.
    let status = match codec {
        VideoCodec::Hevc => CMVideoFormatDescriptionCreateFromHEVCParameterSets(
            None,
            sets.len(),
            NonNull::new_unchecked(pointers.as_mut_ptr().cast()),
            NonNull::new_unchecked(sizes.as_mut_ptr()),
            4,
            None,
            NonNull::from(&mut out),
        ),
        _ => CMVideoFormatDescriptionCreateFromH264ParameterSets(
            None,
            sets.len(),
            NonNull::new_unchecked(pointers.as_mut_ptr().cast()),
            NonNull::new_unchecked(sizes.as_mut_ptr()),
            4,
            NonNull::from(&mut out),
        ),
    };
    if status != 0 || out.is_null() {
        return Err(format!("无法创建视频格式描述（OSStatus {status}）"));
    }
    Ok(CFRetained::from_raw(NonNull::new_unchecked(out.cast_mut())))
}

/// Builds an `'av01'` `CMFormatDescription` carrying the ISO-BMFF `av1C` extension atom.
///
/// Dimensions are clamped to at least 16x16.
///
/// # Errors
///
/// Returns an error when CoreMedia fails to create the format description.
///
/// # Safety
///
/// `av1c` must be a valid AV1 configuration record; it is copied into a `CFData` and is not
/// referenced after the call.
unsafe fn av1_format_description(
    av1c: &[u8],
    width: u32,
    height: u32,
) -> Result<CFRetained<CMFormatDescription>, String> {
    let av1c_data = CFData::from_bytes(av1c);
    let av1c_key = CFString::from_static_str("av1C");
    let atoms = CFDictionary::from_slices(
        &[av1c_key.as_ref() as &CFType],
        &[av1c_data.as_ref() as &CFType],
    );
    let ext_key: &CFType = kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms;
    let ext_val: &CFType = atoms.as_ref();
    let extensions = CFDictionary::from_slices(&[ext_key], &[ext_val]);

    let mut out: *const CMFormatDescription = ptr::null();
    // SAFETY: the extension dictionary is alive for the call and `out` is a valid out pointer
    // checked for null below.
    let status = CMVideoFormatDescriptionCreate(
        None,
        kCMVideoCodecType_AV1,
        width.max(16) as i32,
        height.max(16) as i32,
        Some(extensions.as_ref()),
        NonNull::from(&mut out),
    );
    if status != 0 || out.is_null() {
        return Err(format!("无法创建 AV1 视频格式描述（OSStatus {status}）"));
    }
    Ok(CFRetained::from_raw(NonNull::new_unchecked(out.cast_mut())))
}

/// VideoToolbox output callback: retains the `CVImageBuffer` in O(1) with zero CPU pixel copying.
///
/// A non-zero `status` is forwarded as `Err(status)`; otherwise the image buffer is retained and
/// sent as `Ok`. Send failures are ignored because the receiver may already be dropped during
/// teardown.
///
/// # Safety
///
/// `refcon` must be the `decompressionOutputRefCon` installed at session creation, pointing to a
/// live `CallbackCtx` that outlives all callbacks. `image` may be null and, when non-null, is
/// only borrowed for the duration of the callback.
unsafe extern "C-unwind" fn vt_decode_callback(
    refcon: *mut c_void,
    source_frame_refcon: *mut c_void,
    status: i32,
    _info_flags: VTDecodeInfoFlags,
    image: *mut CVImageBuffer,
    _pts: CMTime,
    _dts: CMTime,
) {
    if refcon.is_null() {
        return;
    }
    // SAFETY: `refcon` is checked non-null and points to the live `CallbackCtx` installed as the
    // session's output refcon. The source-frame refcon is an opaque submission tag we passed in.
    let ctx = &*(refcon as *const CallbackCtx);
    let submission = source_frame_refcon as usize as u64;
    if status != 0 {
        let _ = ctx.tx.send((submission, Err(status)));
        return;
    }
    if let Some(nn) = NonNull::new(image) {
        // SAFETY: VideoToolbox passes a valid `CVImageBuffer` for the duration of the callback;
        // retaining it takes an owned reference before returning.
        let retained = CFRetained::retain(nn);
        let _ = ctx.tx.send((submission, Ok(retained)));
    }
}

/// CPU fallback copy used only if Metal is completely unavailable (e.g. headless VM without GPU).
///
/// Copies a `32BGRA` `CVImageBuffer` into a tightly packed BGRA [`DecodedFrame`]
/// (`PixelOrder::Bgra8`)
/// cropped to `clean_w x clean_h` (`0` selects the full buffer dimension). Returns `None` when the
/// buffer is not 32BGRA or cannot be locked; a null base address yields a zero-filled frame.
///
/// # Safety
///
/// `buffer` must be a live `CVImageBuffer`; it is locked read-only for the copy and unlocked
/// before returning.
unsafe fn copy_bgra_cpu(buffer: &CVImageBuffer, clean_w: u32, clean_h: u32) -> Option<DecodedFrame> {
    if CVPixelBufferGetPixelFormatType(buffer) != kCVPixelFormatType_32BGRA {
        return None;
    }
    // SAFETY: `buffer` is a live pixel buffer per the caller contract and the lock status is
    // checked before any pixel is read.
    if CVPixelBufferLockBaseAddress(buffer, CVPixelBufferLockFlags::ReadOnly) != 0 {
        return None;
    }
    let buf_w = CVPixelBufferGetWidth(buffer);
    let buf_h = CVPixelBufferGetHeight(buffer);
    let width = if clean_w > 0 { (clean_w as usize).min(buf_w) } else { buf_w };
    let height = if clean_h > 0 { (clean_h as usize).min(buf_h) } else { buf_h };
    let stride = CVPixelBufferGetBytesPerRow(buffer);
    let base = CVPixelBufferGetBaseAddress(buffer).cast::<u8>();
    let mut pixels = vec![0u8; width * height * 4];
    if !base.is_null() {
        for row in 0..height {
            // SAFETY: the buffer is locked, `base` is non-null, and `width`/`height` were clamped
            // to the buffer dimensions; both regions are distinct (new `Vec` vs. locked buffer)
            // and each row copies `width * 4` bytes.
            ptr::copy_nonoverlapping(
                base.add(row * stride),
                pixels.as_mut_ptr().add(row * width * 4),
                width * 4,
            );
        }
    }
    CVPixelBufferUnlockBaseAddress(buffer, CVPixelBufferLockFlags::ReadOnly);
    Some(DecodedFrame::bgra(width as u32, height as u32, pixels))
}

/// Formats a CoreVideo pixel format code as ASCII FourCC glyphs when printable, otherwise hex.
fn fourcc_label(code: u32) -> String {
    let bytes = code.to_be_bytes();
    if bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        format!("0x{code:08x}")
    }
}

/// Decodes frames from `rx` until the channel closes or `stop` is set.
///
/// Creates a [`MetalConverter`] once at startup; if Metal is unavailable it logs a warning and
/// uses VideoToolbox 32BGRA output copied on the CPU. For each received chunk it:
///
/// - records keyframes in `newest_keyframe` so a later FFmpeg handoff does not lose the decode
///   reference frame;
/// - clears the auxiliary session for non-Dual-NV12 chunks, and rejects Dual-NV12 chunks without
///   Metal by requesting a keyframe (they cannot be reconstructed on the CPU path);
/// - creates or recreates the primary (and, for Dual-NV12, auxiliary) session only at keyframe or
///   intra-refresh boundaries when `VtStreamDecoder::needs_recreate` reports a codec, size, or
///   parameter-set change;
/// - decodes the chunk, converts the resulting `CVImageBuffer` on the GPU, and publishes the
///   pixels into `slot` with decoder telemetry and elapsed decode time.
///
/// Dual-NV12 callback outputs are retained in a bounded per-submission cache (at most
/// `DUAL_PAIR_CACHE_LIMIT` unpaired images per substream); only outputs carrying the same shared
/// submission token are paired and removed, and capacity trimming runs after pairing. A matched
/// pair from an older submission keeps its logical track while its frame id and timestamp are
/// published as unknown (`0`). After `DUAL_PAIR_RECOVERY_AFTER` consecutive submissions without
/// a matched pair, both sessions are rebuilt together and a keyframe is requested; once
/// `MAX_DUAL_REBUILDS` rebuilds make no progress the stream is handed to [`ffmpeg::run`] when
/// `ffmpeg_path` is set, otherwise an error is reported on `slot`.
///
/// Keyframe requests are delivered through `on_need_keyframe` and rate-limited by
/// `KEYFRAME_REQUEST_COOLDOWN`. Decode errors request a keyframe and increment counters:
/// Dual-NV12 resets both sessions after 3 consecutive errors, the single-stream primary session is
/// reset after 4 consecutive errors, and 2 keyframe decode failures with `ffmpeg_path` set hand
/// the stream to [`ffmpeg::run`] with `newest_keyframe.or(Some(chunk))` fed first. If session
/// primary session creation rejects the stream, it also hands off to FFmpeg when available,
/// otherwise reports the error on `slot` and returns. A single-stream Metal CSC conversion
/// failure disables Metal for the rest of the run and resets the primary session; a Dual-NV12
/// conversion failure only logs a warning.
///
/// Frames whose format the client did not declare decodable are dropped before any session is
/// created. Blocks the calling decoder thread; receives with [`super::RECV_POLL`] timeouts so
/// `stop` is honoured.
/// Returns `true` when `candidate` is strictly newer than `reference` under wrapping `u32` order.
#[inline]
fn is_newer_frame_id(candidate: u32, reference: u32) -> bool {
    candidate != reference && candidate.wrapping_sub(reference) < (u32::MAX / 2)
}

#[derive(Debug, Clone)]
struct PendingSingleFrame {
    submission: u64,
    track_id: u16,
    frame_id: u32,
    width: u32,
    height: u32,
    codec: VideoCodec,
    chroma: ChromaFormat,
    submitted_at: Instant,
}

/// Converts and publishes one single-stream decoded `CVImageBuffer` (preferring macOS zero-copy
/// IOSurface output when enabled on `slot`).
#[allow(clippy::too_many_arguments)]
fn publish_single_image(
    metal: &mut Option<MetalConverter>,
    slot: &Arc<FrameSlot>,
    hardware: bool,
    color_hint: ColorHint,
    meta: &PendingSingleFrame,
    img: &CVImageBuffer,
    from_current_submission: bool,
    vt_us: u32,
) -> Result<(), String> {
    let (publish_track, publish_frame, capture_pts_us) = if from_current_submission {
        (
            meta.track_id,
            meta.frame_id,
            slot.lookup_pts_hint(meta.track_id, meta.frame_id),
        )
    } else {
        // Delayed or unmatched picture keeps its track id while leaving frame id / PTS unknown.
        (meta.track_id, 0, 0)
    };
    let pf_code = CVPixelBufferGetPixelFormatType(img);
    if let Some(conv) = metal.as_mut() {
        let csc_started = Instant::now();
        let mode_label = format!(
            "VideoToolbox {} + Metal ({:?}/{:?})",
            if hardware { "硬解" } else { "解码" },
            meta.codec,
            meta.chroma
        );
        if slot.gpu_surface_enabled() {
            let gpu_target = slot
                .checkout_gpu_frame(meta.width, meta.height)
                .map(Ok)
                .unwrap_or_else(|| conv.allocate_iosurface_frame(meta.width, meta.height).map(Arc::new));
            match gpu_target.and_then(|target| {
                conv.convert_single_to_iosurface(
                    img,
                    meta.width,
                    meta.height,
                    color_hint,
                    &target,
                )
                .map(|()| target)
            }) {
                Ok(target) => {
                    let csc_us = csc_started.elapsed().as_micros() as u32;
                    let total_us = meta.submitted_at.elapsed().as_micros() as u32;
                    debug!(
                        track_id = meta.track_id,
                        frame_id = meta.frame_id,
                        width = meta.width,
                        height = meta.height,
                        pf = fourcc_label(pf_code),
                        vt_us,
                        csc_us,
                        total_us,
                        zerocopy = true,
                        "VideoToolbox frame timing"
                    );
                    slot.set_decoder_info(mode_label, hardware, fourcc_label(pf_code));
                    slot.record_decode_us(total_us);
                    slot.publish_gpu_frame_with_meta(
                        publish_track,
                        publish_frame,
                        capture_pts_us,
                        target,
                    );
                    return Ok(());
                }
                Err(err) => {
                    warn!("macOS zero-copy Metal IOSurface output failed ({err}); falling back to CPU ColorImage");
                }
            }
        }
        let conv_res = if let Some(mut recycled) = slot.checkout_image(meta.width, meta.height) {
            conv.convert_single_into_color32_slice(
                img,
                meta.width,
                meta.height,
                color_hint,
                recycled.pixels_mut(),
            )
            .map(|()| recycled)
        } else {
            let mut pixels = Vec::new();
            conv.convert_single_into_color32(
                img,
                meta.width,
                meta.height,
                color_hint,
                &mut pixels,
            )
            .map(|()| egui::ColorImage::new([meta.width as usize, meta.height as usize], pixels))
        };
        let csc_us = csc_started.elapsed().as_micros() as u32;
        let color_image = conv_res?;
        let total_us = meta.submitted_at.elapsed().as_micros() as u32;
        debug!(
            track_id = meta.track_id,
            frame_id = meta.frame_id,
            width = meta.width,
            height = meta.height,
            pf = fourcc_label(pf_code),
            vt_us,
            csc_us,
            total_us,
            zerocopy = false,
            "VideoToolbox frame timing"
        );
        slot.set_decoder_info(mode_label, hardware, fourcc_label(pf_code));
        slot.record_decode_us(total_us);
        slot.publish_color_image_with_meta(
            publish_track,
            publish_frame,
            capture_pts_us,
            meta.width,
            meta.height,
            color_image,
        );
        Ok(())
    } else if let Some(frame) = unsafe { copy_bgra_cpu(img, meta.width, meta.height) } {
        slot.record_decode_us(meta.submitted_at.elapsed().as_micros() as u32);
        slot.publish_with_meta(publish_track, publish_frame, capture_pts_us, frame);
        Ok(())
    } else {
        Ok(())
    }
}

/// Converts and publishes one Dual-NV12 reconstructed pair (preferring macOS zero-copy IOSurface
/// output when enabled on `slot`).
#[allow(clippy::too_many_arguments)]
fn publish_dual_image_pair(
    conv: &mut MetalConverter,
    slot: &Arc<FrameSlot>,
    hardware: bool,
    publish_track: u16,
    publish_frame: u32,
    capture_pts_us: u64,
    width: u32,
    height: u32,
    pri_image: &CVImageBuffer,
    aux_image: &CVImageBuffer,
    started: Instant,
) -> Result<(), String> {
    let pf = fourcc_label(CVPixelBufferGetPixelFormatType(pri_image));
    let label = format!(
        "VideoToolbox {} + Metal Dual-NV12 4:4:4",
        if hardware { "硬解" } else { "解码" }
    );
    if slot.gpu_surface_enabled() {
        let gpu_target = slot
            .checkout_gpu_frame(width, height)
            .map(Ok)
            .unwrap_or_else(|| conv.allocate_iosurface_frame(width, height).map(Arc::new));
        match gpu_target.and_then(|target| {
            conv.convert_dual_nv12_to_iosurface(pri_image, aux_image, width, height, &target)
                .map(|()| target)
        }) {
            Ok(target) => {
                slot.set_decoder_info(label, hardware, pf);
                slot.record_decode_us(started.elapsed().as_micros() as u32);
                slot.publish_gpu_frame_with_meta(
                    publish_track,
                    publish_frame,
                    capture_pts_us,
                    target,
                );
                return Ok(());
            }
            Err(err) => {
                warn!("macOS zero-copy Dual-NV12 IOSurface output failed ({err}); falling back to CPU ColorImage");
            }
        }
    }
    let color_image = if let Some(mut recycled) = slot.checkout_image(width, height) {
        conv.convert_dual_nv12_into_color32_slice(
            pri_image,
            aux_image,
            width,
            height,
            recycled.pixels_mut(),
        )
        .map(|()| recycled)
    } else {
        let mut pixels = Vec::new();
        conv.convert_dual_nv12_into_color32(pri_image, aux_image, width, height, &mut pixels)
            .map(|()| egui::ColorImage::new([width as usize, height as usize], pixels))
    }?;
    slot.set_decoder_info(label, hardware, pf);
    slot.record_decode_us(started.elapsed().as_micros() as u32);
    slot.publish_color_image_with_meta(
        publish_track,
        publish_frame,
        capture_pts_us,
        width,
        height,
        color_image,
    );
    Ok(())
}

/// Resolves the submission metadata matching `tag` from `in_flight`, dropping older unmatched tags.
fn pop_matching_pending(
    in_flight: &mut VecDeque<PendingSingleFrame>,
    tag: u64,
    fallback: &PendingSingleFrame,
) -> (PendingSingleFrame, bool) {
    if let Some(pos) = in_flight.iter().position(|item| item.submission == tag) {
        let mut matched = None;
        for _ in 0..=pos {
            matched = in_flight.pop_front();
        }
        if let Some(meta) = matched {
            return (meta, true);
        }
    }
    // Remove strictly older entries superseded by this callback tag.
    while in_flight
        .front()
        .is_some_and(|item| item.submission < tag)
    {
        in_flight.pop_front();
    }
    (fallback.clone(), false)
}

/// Flushes asynchronous single-stream frames and publishes the newest picture before closing.
fn flush_single_session_and_publish(
    pri_dec: &mut VtStreamDecoder,
    in_flight: &mut VecDeque<PendingSingleFrame>,
    metal: &mut Option<MetalConverter>,
    slot: &Arc<FrameSlot>,
    session_emitted_frame: &mut bool,
) {
    if in_flight.is_empty() {
        return;
    }
    pri_dec.flush_async();
    let fallback = in_flight.back().cloned();
    if let (Ok(mut images), Some(fallback)) = (pri_dec.drain_callbacks(), fallback)
        && let Some((tag, img)) = images.pop()
    {
        let (meta, matched) = pop_matching_pending(in_flight, tag, &fallback);
        let vt_us = meta.submitted_at.elapsed().as_micros() as u32;
        if publish_single_image(
            metal,
            slot,
            pri_dec.hardware,
            pri_dec.color_hint,
            &meta,
            &img,
            matched,
            vt_us,
        )
        .is_ok()
        {
            *session_emitted_frame = true;
        }
    }
    in_flight.clear();
}

pub fn run(
    rx: impl Into<super::ChunkReceiver>,
    slot: Arc<FrameSlot>,
    stop: Arc<AtomicBool>,
    ffmpeg_path: Option<PathBuf>,
    on_need_keyframe: Option<KeyframeCallback>,
    declared: Option<prismadesk_client_core::ClientCodecCapabilitiesSpec>,
) {
    let mut rx = PeekableChunkReceiver::new(rx.into());
    let mut metal = match MetalConverter::new() {
        Ok(converter) => Some(converter),
        Err(err) => {
            warn!("Metal CSC unavailable ({err}); falling back to VideoToolbox 32BGRA CPU readback");
            None
        }
    };
    let use_metal_iosurface = metal.is_some();

    let mut primary: Option<VtStreamDecoder> = None;
    let mut aux: Option<VtStreamDecoder> = None;
    let mut newest_keyframe: Option<EncodedChunk> = None;
    let mut submission_tokens = RunSubmissionTokens::new();
    let mut dual_pairs: DualPairCache<u64, CFRetained<CVImageBuffer>> =
        DualPairCache::new(DUAL_PAIR_CACHE_LIMIT, DUAL_PAIR_RECOVERY_AFTER);
    let mut dual_rebuilds: u32 = 0;
    let mut consecutive_errors: u32 = 0;
    let mut keyframe_create_failures: u32 = 0;
    let mut last_kf_request: Option<Instant> = None;
    let mut last_submitted_frame_id: Option<u32> = None;
    let mut session_emitted_frame = false;
    let mut skipped_outputs: u32 = 0;
    let mut in_flight: VecDeque<PendingSingleFrame> = VecDeque::with_capacity(MAX_SINGLE_IN_FLIGHT);

    let request_kf = |track_id: u16, frame_id: u32, last_req: &mut Option<Instant>| {
        let should_send = last_req.is_none_or(|at| at.elapsed() >= KEYFRAME_REQUEST_COOLDOWN);
        if should_send {
            *last_req = Some(Instant::now());
            if let Some(cb) = &on_need_keyframe {
                cb(track_id, frame_id);
            }
        }
    };

    let mut gate = DecodeGate::from_capabilities(declared);
    loop {
        let chunk = match rx.recv_allowed(&stop, &mut gate) {
            RecvOutcome::Chunk(chunk) => chunk,
            RecvOutcome::Disconnected => {
                if let Some(pri_dec) = primary.as_mut() {
                    flush_single_session_and_publish(
                        pri_dec,
                        &mut in_flight,
                        &mut metal,
                        &slot,
                        &mut session_emitted_frame,
                    );
                }
                break;
            }
            RecvOutcome::Stopped => {
                if let Some(pri_dec) = primary.as_mut() {
                    pri_dec.flush_async();
                }
                in_flight.clear();
                break;
            }
        };

        if chunk.is_keyframe {
            newest_keyframe = Some(chunk.clone());
        }

        let is_dual = chunk.chroma == ChromaFormat::Yuv444DualNv12 && chunk.aux_chroma_bitstream.is_some();
        if !is_dual {
            aux = None;
            dual_pairs.clear();
        }
        if is_dual && metal.is_none() {
            warn!("Dual-NV12 requires Metal GPU shader; requesting keyframe / handing back");
            request_kf(chunk.track_id, chunk.frame_id, &mut last_kf_request);
            continue;
        }

        let started = Instant::now();

        // (Re)create primary VideoToolbox session when uninitialized or stream config changed.
        let need_primary_init = match primary.as_ref() {
            None => true,
            Some(dec) => {
                (chunk.is_keyframe || chunk.is_intra_refresh)
                    && dec.needs_recreate(chunk.codec, &chunk.bitstream, chunk.width, chunk.height)
            }
        };

        if need_primary_init {
            if let Some(old_dec) = primary.as_mut() {
                flush_single_session_and_publish(
                    old_dec,
                    &mut in_flight,
                    &mut metal,
                    &slot,
                    &mut session_emitted_frame,
                );
            }
            in_flight.clear();
            match VtStreamDecoder::from_chunk(
                chunk.codec,
                &chunk.bitstream,
                chunk.width,
                chunk.height,
                use_metal_iosurface,
            ) {
                Ok(Some(fresh)) => {
                    let mode_label = if is_dual {
                        format!("VideoToolbox {} + Metal Dual-NV12 4:4:4", if fresh.hardware { "硬解" } else { "解码" })
                    } else if use_metal_iosurface {
                        format!("VideoToolbox {} + Metal ({:?}/{:?})", if fresh.hardware { "硬解" } else { "解码" }, chunk.codec, chunk.chroma)
                    } else {
                        format!("VideoToolbox ({:?}/{:?})", chunk.codec, chunk.chroma)
                    };
                    slot.set_decoder_info(mode_label, fresh.hardware, "IOSurface");
                    primary = Some(fresh);
                    dual_pairs.clear();
                    consecutive_errors = 0;
                    keyframe_create_failures = 0;
                    last_submitted_frame_id = None;
                    session_emitted_frame = false;
                    skipped_outputs = 0;
                }
                Ok(None) => {
                    // Non-keyframe arrived before any parameter sets / sequence header: ask host for IDR!
                    if primary.is_none() {
                        request_kf(chunk.track_id, chunk.frame_id, &mut last_kf_request);
                    }
                }
                Err(err) => {
                    warn!(
                        codec = ?chunk.codec,
                        chroma = ?chunk.chroma,
                        "VideoToolbox rejected stream ({err}); handing stream to FFmpeg with keyframe intact"
                    );
                    if ffmpeg_path.is_some() {
                        let primed = newest_keyframe.or(Some(chunk));
                        ffmpeg::run(rx.into_inner(), slot, stop, ffmpeg_path, primed, declared);
                        return;
                    } else {
                        slot.set_error(format!("{err}，且未安装 ffmpeg"));
                        return;
                    }
                }
            }
        }

        // (Re)create auxiliary VideoToolbox session for Dual-NV12 chroma substream.
        if is_dual
            && let Some(aux_bytes) = chunk.aux_chroma_bitstream.as_ref()
        {
            let need_aux_init = match aux.as_ref() {
                None => true,
                Some(dec) => {
                    (chunk.is_keyframe || chunk.is_intra_refresh)
                        && dec.needs_recreate(chunk.codec, aux_bytes, chunk.width, chunk.height)
                }
            };
            if need_aux_init {
                match VtStreamDecoder::from_chunk(
                    chunk.codec,
                    aux_bytes,
                    chunk.width,
                    chunk.height,
                    true,
                ) {
                    Ok(Some(fresh)) => {
                        aux = Some(fresh);
                        dual_pairs.clear();
                        last_submitted_frame_id = None;
                        session_emitted_frame = false;
                        skipped_outputs = 0;
                    }
                    Ok(None) => {
                        if aux.is_none() {
                            request_kf(chunk.track_id, chunk.frame_id, &mut last_kf_request);
                        }
                    }
                    Err(err) => {
                        warn!("VideoToolbox aux Dual-NV12 session creation failed: {err}");
                        request_kf(chunk.track_id, chunk.frame_id, &mut last_kf_request);
                        continue;
                    }
                }
            }
        }

        let Some(pri_dec) = primary.as_mut() else {
            continue;
        };

        // Guard against stale non-keyframe chunks rewinding the active VT DPB reference chain.
        if !chunk.is_keyframe
            && chunk.frame_id != 0
            && !need_primary_init
            && last_submitted_frame_id
                .is_some_and(|last| !is_newer_frame_id(chunk.frame_id, last))
        {
            debug!(
                track_id = chunk.track_id,
                frame_id = chunk.frame_id,
                last_submitted = last_submitted_frame_id.unwrap_or(0),
                "skipping stale non-keyframe chunk before VideoToolbox submission"
            );
            continue;
        }
        if chunk.frame_id != 0 {
            last_submitted_frame_id = Some(chunk.frame_id);
        }

        if is_dual {
            if !in_flight.is_empty() {
                flush_single_session_and_publish(
                    pri_dec,
                    &mut in_flight,
                    &mut metal,
                    &slot,
                    &mut session_emitted_frame,
                );
            }
            let Some(aux_dec) = aux.as_mut() else {
                continue;
            };
            let Some(aux_bytes) = chunk.aux_chroma_bitstream.as_ref() else {
                continue;
            };
            let track_id = chunk.track_id;
            let frame_id = chunk.frame_id;
            let (width, height) = (chunk.width, chunk.height);
            let dual_submission = submission_tokens.allocate();
            // Submit primary asynchronously so both NV12 streams decode concurrently across the
            // Apple Silicon media engines while aux runs synchronously on the calling thread.
            let pri_submit = pri_dec.submit_sample(
                chunk.codec,
                &chunk.bitstream,
                chunk.is_keyframe,
                dual_submission,
                VTDecodeFrameFlags::Frame_EnableAsynchronousDecompression,
            );
            let aux_submit = aux_dec.submit_sample(
                chunk.codec,
                aux_bytes,
                chunk.is_keyframe,
                dual_submission,
                VTDecodeFrameFlags(0),
            );
            let primary_result = match pri_submit {
                Ok(true) => {
                    // SAFETY: `pri_dec.session` is live; waits for the async primary decode
                    // overlapped with `aux_submit` before draining its callback channel.
                    unsafe { pri_dec.session.wait_for_asynchronous_frames() };
                    pri_dec.drain_callbacks()
                }
                Ok(false) => Ok(Vec::new()),
                Err(err) => Err(err),
            };
            let aux_result = match aux_submit {
                Ok(true) => aux_dec.drain_callbacks(),
                Ok(false) => Ok(Vec::new()),
                Err(err) => Err(err),
            };
            let mut decode_error = None;
            match primary_result {
                Ok(images) => {
                    for (submission, image) in images {
                        dual_pairs.push_primary(submission, image);
                    }
                }
                Err(err) => decode_error = Some(err),
            }
            match aux_result {
                Ok(images) => {
                    for (submission, image) in images {
                        dual_pairs.push_aux(submission, image);
                    }
                }
                Err(err) => decode_error = decode_error.or(Some(err)),
            }
            if let Some(err) = decode_error {
                consecutive_errors += 1;
                let will_reset = chunk.is_keyframe || consecutive_errors >= DUAL_MAX_NON_KEYFRAME_ERRORS;
                if consecutive_errors == 1 || will_reset {
                    warn!(
                        track_id,
                        frame_id,
                        consecutive_errors,
                        is_keyframe = chunk.is_keyframe,
                        will_reset,
                        "VideoToolbox Dual-NV12 decode failed: {err}"
                    );
                } else {
                    debug!(
                        track_id,
                        frame_id,
                        consecutive_errors,
                        "VideoToolbox Dual-NV12 decode failed while awaiting recovery: {err}"
                    );
                }
                request_kf(track_id, frame_id, &mut last_kf_request);
                if will_reset {
                    primary = None;
                    aux = None;
                    dual_pairs.clear();
                    last_submitted_frame_id = None;
                    session_emitted_frame = false;
                    skipped_outputs = 0;
                    continue;
                }
            } else {
                consecutive_errors = 0;
            }

            // Match only outputs proven to belong to the same shared submission; matched entries
            // are removed from the cache, and only then are over-capacity entries trimmed.
            let mut paired_any = false;
            while let Some((submission, pri_image, aux_image)) = dual_pairs.pop_pair() {
                paired_any = true;
                let (publish_track, publish_frame, capture_pts_us) = if submission == dual_submission {
                    (
                        track_id,
                        frame_id,
                        slot.lookup_pts_hint(track_id, frame_id),
                    )
                } else {
                    // A matched older submission is still this track's picture; its frame id and
                    // timestamp are not proven, so they stay unknown (0).
                    (track_id, 0, 0)
                };
                let conv = metal.as_mut().expect("checked above");
                match publish_dual_image_pair(
                    conv,
                    &slot,
                    pri_dec.hardware && aux_dec.hardware,
                    publish_track,
                    publish_frame,
                    capture_pts_us,
                    width,
                    height,
                    &pri_image,
                    &aux_image,
                    started,
                ) {
                    Ok(()) => {
                        session_emitted_frame = true;
                    }
                    Err(err) => {
                        warn!("Metal Dual-NV12 conversion failed: {err}");
                    }
                }
            }
            dual_pairs.trim();

            if paired_any {
                dual_rebuilds = 0;
            }
            if dual_pairs.note_cycle(paired_any) {
                // Persistent mismatch: drop both sessions together and request a keyframe so the
                // next pair starts from aligned submissions. Rebuilds are bounded per stall; once
                // exhausted, hand the stream to FFmpeg (or report the error) instead of stalling.
                dual_pairs.clear();
                primary = None;
                aux = None;
                last_submitted_frame_id = None;
                session_emitted_frame = false;
                skipped_outputs = 0;
                dual_rebuilds = dual_rebuilds.saturating_add(1);
                if dual_rebuilds > MAX_DUAL_REBUILDS {
                    let reason = "VideoToolbox Dual-NV12 两路输出持续无法配对";
                    if ffmpeg_path.is_some() {
                        warn!("{reason}; switching to FFmpeg");
                        let primed = newest_keyframe.or(Some(chunk));
                        ffmpeg::run(rx.into_inner(), slot, stop, ffmpeg_path, primed, declared);
                        return;
                    } else {
                        slot.set_error(format!("{reason}，且未安装 ffmpeg"));
                        return;
                    }
                }
                warn!(
                    dual_rebuilds,
                    submission = dual_submission,
                    "VideoToolbox Dual-NV12 outputs stalled; rebuilding both sessions and requesting a keyframe"
                );
                request_kf(track_id, frame_id, &mut last_kf_request);
            }
            continue;
        }

        // Decode-All, Convert-Latest with bounded async VideoToolbox pipelining:
        // keep up to `MAX_SINGLE_IN_FLIGHT` decodes overlapping across the media engine and Metal
        // CSC without adding artificial queueing latency when no newer frame is queued.
        let skip_output = session_emitted_frame
            && !need_primary_init
            && skipped_outputs < MAX_CONSECUTIVE_SKIPPED_OUTPUTS
            && rx.has_pending_allowed(&mut gate);
        let decode_flags = if skip_output {
            VTDecodeFrameFlags::Frame_EnableAsynchronousDecompression
                | VTDecodeFrameFlags::Frame_DoNotOutputFrame
        } else {
            VTDecodeFrameFlags::Frame_EnableAsynchronousDecompression
        };
        let single_submission = submission_tokens.allocate();
        let submit_res = pri_dec.submit_sample(
            chunk.codec,
            &chunk.bitstream,
            chunk.is_keyframe,
            single_submission,
            decode_flags,
        );
        let drain_result: Result<Vec<(u64, CFRetained<CVImageBuffer>)>, String> = match submit_res {
            Ok(false) => Ok(Vec::new()),
            Ok(true) => {
                if skip_output {
                    skipped_outputs = skipped_outputs.saturating_add(1);
                } else {
                    in_flight.push_back(PendingSingleFrame {
                        submission: single_submission,
                        track_id: chunk.track_id,
                        frame_id: chunk.frame_id,
                        width: chunk.width,
                        height: chunk.height,
                        codec: chunk.codec,
                        chroma: chunk.chroma,
                        submitted_at: started,
                    });
                }
                let mut collected = pri_dec.drain_callbacks();
                if let Ok(ref mut images) = collected
                    && images.is_empty()
                    && !in_flight.is_empty()
                {
                    if in_flight.len() < MAX_SINGLE_IN_FLIGHT && rx.has_pending_allowed(&mut gate) {
                        // Let the next queued frame overlap inside VideoToolbox immediately.
                        continue;
                    }
                    let mut callback_err: Option<i32> = None;
                    while images.is_empty() && callback_err.is_none() {
                        if stop.load(Ordering::Relaxed) {
                            pri_dec.flush_async();
                            in_flight.clear();
                            return;
                        }
                        match pri_dec.recv_callback_timeout(Duration::from_millis(2)) {
                            Ok(Some((tag, Ok(buf)))) => {
                                images.push((tag, buf));
                                if let Ok(more) = pri_dec.drain_callbacks() {
                                    images.extend(more);
                                }
                            }
                            Ok(Some((_, Err(code)))) => callback_err = Some(code),
                            Ok(None) => {}
                            Err(()) => break,
                        }
                    }
                    if images.is_empty()
                        && let Some(code) = callback_err
                    {
                        collected = Err(format!("VideoToolbox 回调错误（OSStatus {code}）"));
                    }
                }
                collected
            }
            Err(err) => Err(err),
        };
        match drain_result {
            Ok(mut images) => {
                if let Some((tag, img)) = images.pop() {
                    consecutive_errors = 0;
                    keyframe_create_failures = 0;
                    skipped_outputs = 0;
                    let fallback = PendingSingleFrame {
                        submission: single_submission,
                        track_id: chunk.track_id,
                        frame_id: chunk.frame_id,
                        width: chunk.width,
                        height: chunk.height,
                        codec: chunk.codec,
                        chroma: chunk.chroma,
                        submitted_at: started,
                    };
                    let (meta, matched) = pop_matching_pending(&mut in_flight, tag, &fallback);
                    let vt_us = meta.submitted_at.elapsed().as_micros() as u32;

                    // Overlap next queued single-stream frame on the VT engine while Metal converts `img`.
                    if in_flight.len() < MAX_SINGLE_IN_FLIGHT
                        && !stop.load(Ordering::Relaxed)
                        && let Some(next) = rx.peek_allowed(&mut gate)
                    {
                        let next_is_dual = next.chroma == ChromaFormat::Yuv444DualNv12
                            && next.aux_chroma_bitstream.is_some();
                        let next_needs_recreate = (next.is_keyframe || next.is_intra_refresh)
                            && pri_dec.needs_recreate(
                                next.codec,
                                &next.bitstream,
                                next.width,
                                next.height,
                            );
                        let next_stale = !next.is_keyframe
                            && next.frame_id != 0
                            && last_submitted_frame_id
                                .is_some_and(|last| !is_newer_frame_id(next.frame_id, last));
                        if !next_is_dual && !next_needs_recreate && !next_stale {
                            if let RecvOutcome::Chunk(prefetched) =
                                rx.recv_allowed(&stop, &mut gate)
                            {
                                if prefetched.is_keyframe {
                                    newest_keyframe = Some(prefetched.clone());
                                }
                                if prefetched.frame_id != 0 {
                                    last_submitted_frame_id = Some(prefetched.frame_id);
                                }
                                let sub = submission_tokens.allocate();
                                let next_started = Instant::now();
                                if let Ok(true) = pri_dec.submit_sample(
                                    prefetched.codec,
                                    &prefetched.bitstream,
                                    prefetched.is_keyframe,
                                    sub,
                                    VTDecodeFrameFlags::Frame_EnableAsynchronousDecompression,
                                ) {
                                    in_flight.push_back(PendingSingleFrame {
                                        submission: sub,
                                        track_id: prefetched.track_id,
                                        frame_id: prefetched.frame_id,
                                        width: prefetched.width,
                                        height: prefetched.height,
                                        codec: prefetched.codec,
                                        chroma: prefetched.chroma,
                                        submitted_at: next_started,
                                    });
                                }
                            }
                        }
                    }

                    match publish_single_image(
                        &mut metal,
                        &slot,
                        pri_dec.hardware,
                        pri_dec.color_hint,
                        &meta,
                        &img,
                        matched,
                        vt_us,
                    ) {
                        Ok(()) => {
                            session_emitted_frame = true;
                        }
                        Err(err) => {
                            warn!("Metal CSC failed ({err}); falling back to 32BGRA VT session");
                            pri_dec.flush_async();
                            in_flight.clear();
                            metal = None;
                            primary = None;
                            last_submitted_frame_id = None;
                            session_emitted_frame = false;
                            skipped_outputs = 0;
                            request_kf(meta.track_id, meta.frame_id, &mut last_kf_request);
                        }
                    }
                }
            }
            Err(err) => {
                pri_dec.flush_async();
                in_flight.clear();
                consecutive_errors += 1;
                if chunk.is_keyframe {
                    keyframe_create_failures += 1;
                }
                let will_reset =
                    chunk.is_keyframe || consecutive_errors >= SINGLE_MAX_NON_KEYFRAME_ERRORS;
                if consecutive_errors == 1 || chunk.is_keyframe || will_reset {
                    warn!(
                        track_id = chunk.track_id,
                        frame_id = chunk.frame_id,
                        consecutive_errors,
                        keyframe_create_failures,
                        is_keyframe = chunk.is_keyframe,
                        will_reset,
                        "VideoToolbox decode failed: {err}"
                    );
                } else {
                    debug!(
                        track_id = chunk.track_id,
                        frame_id = chunk.frame_id,
                        consecutive_errors,
                        "VideoToolbox decode failed while awaiting recovery: {err}"
                    );
                }
                // If even keyframes fail in VideoToolbox, hand the stream to FFmpeg immediately.
                if keyframe_create_failures >= 2 && ffmpeg_path.is_some() {
                    warn!("VideoToolbox failed on keyframes repeatedly; switching to FFmpeg");
                    let primed = newest_keyframe.or(Some(chunk));
                    ffmpeg::run(rx.into_inner(), slot, stop, ffmpeg_path, primed, declared);
                    return;
                }
                request_kf(chunk.track_id, chunk.frame_id, &mut last_kf_request);
                // Keep the session alive across non-keyframe errors so cross-network RFI recovery
                // frames without repeated parameter sets can heal cleanly without a ~700 ms reset.
                if will_reset {
                    primary = None;
                    last_submitted_frame_id = None;
                    session_emitted_frame = false;
                    skipped_outputs = 0;
                }
            }
        }
    }
}

/// VideoToolbox + Metal decoding tests driven by ffmpeg-encoded synthetic streams.
///
/// These tests require macOS VideoToolbox/Metal and an `ffmpeg` binary; tests that encode with
/// ffmpeg return early when ffmpeg is not found.
#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use std::process::{Command, Stdio};

    /// Encodes a deterministic 1px red/blue vertical stripe + color-bar pattern with `ffmpeg`
    /// so we can measure exact end-to-end hardware VideoToolbox + Metal RGBA8 decoding fidelity.
    fn synthetic_rgba_pattern(width: usize, height: usize) -> Vec<u8> {
        let mut rgba = vec![0u8; width * height * 4];
        for y in 0..height {
            for x in 0..width {
                let idx = (y * width + x) * 4;
                let (r, g, b) = if y < height / 2 {
                    // Top half: 1px alternating pure Red / pure Blue stripes (ultimate 4:4:4 test!)
                    if x % 2 == 0 {
                        (240, 20, 20)
                    } else {
                        (20, 40, 240)
                    }
                } else if x < width / 3 {
                    (235, 235, 235)
                } else if x < 2 * width / 3 {
                    (20, 200, 50)
                } else {
                    (25, 25, 25)
                };
                rgba[idx] = r;
                rgba[idx + 1] = g;
                rgba[idx + 2] = b;
                rgba[idx + 3] = 255;
            }
        }
        rgba
    }

    fn encode_single_frame_with_ffmpeg(
        rgba: &[u8],
        width: u32,
        height: u32,
        args: &[&str],
    ) -> Option<Vec<u8>> {
        let ffmpeg = crate::decode::find_ffmpeg("")?;
        let mut base_args = vec![
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "-s",
            Box::leak(format!("{width}x{height}").into_boxed_str()),
            "-r",
            "30",
            "-i",
            "pipe:0",
            "-frames:v",
            "1",
        ];
        base_args.extend_from_slice(args);
        base_args.push("pipe:1");

        let mut child = Command::new(ffmpeg)
            .args(&base_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .ok()?;
        {
            use std::io::Write;
            child.stdin.take()?.write_all(rgba).ok()?;
        }
        let out = child.wait_with_output().ok()?;
        (out.status.success() && !out.stdout.is_empty()).then_some(out.stdout)
    }

    #[test]
    fn runtime_capability_probes_report_apple_silicon_hardware_support() {
        let hevc_444 = supports_hevc_444_hw();
        let av1_420 = supports_av1_420_hw();
        let av1_444 = supports_av1_444_hw();
        let dual_nv12 = supports_metal_dual_nv12();
        println!(
            "Apple VideoToolbox probes: hevc_444_hw={hevc_444} av1_420_hw={av1_420} av1_444_hw={av1_444} metal_dual_nv12={dual_nv12}"
        );
        assert!(dual_nv12, "Apple Silicon Mac must support Metal Dual-NV12");
        assert!(hevc_444, "Apple Silicon Mac must support HEVC 4:4:4 RExt hardware decode");
    }

    #[test]
    fn videotoolbox_metal_decodes_hevc_444_lossless_with_subpixel_precision() {
        let (w, h) = (128u32, 96u32);
        let src = synthetic_rgba_pattern(w as usize, h as usize);
        let Some(bitstream) = encode_single_frame_with_ffmpeg(
            &src,
            w,
            h,
            &[
                "-vf",
                "scale=in_color_matrix=bt709:out_color_matrix=bt709,format=yuv444p",
                "-colorspace",
                "bt709",
                "-color_primaries",
                "bt709",
                "-color_trc",
                "bt709",
                "-c:v",
                "libx265",
                "-x265-params",
                "lossless=1:repeat-headers=1",
                "-f",
                "hevc",
            ],
        ) else {
            return;
        };

        let (tx, rx) = mpsc::channel();
        let slot = FrameSlot::new(None);
        let stop = Arc::new(AtomicBool::new(false));
        tx.send(EncodedChunk {
            track_id: 1,
            frame_id: 1,
            bitstream: Bytes::from(bitstream),
            aux_chroma_bitstream: None,
            width: w,
            height: h,
            is_keyframe: true,
            is_intra_refresh: false,
            codec: VideoCodec::Hevc,
            chroma: ChromaFormat::Yuv444Native,
        })
        .unwrap();
        drop(tx);

        run(rx, Arc::clone(&slot), stop, crate::decode::find_ffmpeg(""), None, None);
        let ready = slot.take().expect("HEVC 4:4:4 lossless frame decoded");
        let info = slot.decoder_info();
        println!("HEVC 4:4:4 Lossless info: {info:?}");
        assert!(info.hardware, "HEVC 4:4:4 lossless should use hardware VT");

        // Check 1px alternating Red / Blue stripes stay sharply separated (zero 4:2:0 chroma bleed!)
        let decoded = ready.image.as_raw();
        let red_px = &decoded[(10 * w as usize + 10) * 4..][..4];
        let blue_px = &decoded[(10 * w as usize + 11) * 4..][..4];
        assert!(
            red_px[0] > 220 && red_px[2] < 40,
            "1px even stripe must stay pure red, got {red_px:?}"
        );
        assert!(
            blue_px[2] > 220 && blue_px[0] < 40,
            "1px odd stripe must stay pure blue, got {blue_px:?}"
        );
    }

    #[test]
    fn videotoolbox_metal_decodes_hevc_444_with_trailing_fec_zeros_and_aud() {
        let (w, h) = (128u32, 96u32);
        let src = synthetic_rgba_pattern(w as usize, h as usize);
        let Some(encoded) = encode_single_frame_with_ffmpeg(
            &src,
            w,
            h,
            &[
                "-vf",
                "scale=in_color_matrix=bt709:out_color_matrix=bt709,format=yuv444p",
                "-colorspace",
                "bt709",
                "-color_primaries",
                "bt709",
                "-color_trc",
                "bt709",
                "-c:v",
                "libx265",
                "-x265-params",
                "lossless=1:repeat-headers=1:aud=1",
                "-f",
                "hevc",
            ],
        ) else {
            return;
        };

        // Prepend an explicit HEVC AUD and append 53 bytes of GF(256) FEC zero padding.
        let mut bitstream = vec![0, 0, 0, 1, 0x46, 0x01, 0x50];
        bitstream.extend_from_slice(&encoded);
        bitstream.extend_from_slice(&[0u8; 53]);

        let (tx, rx) = mpsc::channel();
        let slot = FrameSlot::new(None);
        let stop = Arc::new(AtomicBool::new(false));
        tx.send(EncodedChunk {
            track_id: 1,
            frame_id: 1,
            bitstream: Bytes::from(bitstream),
            aux_chroma_bitstream: None,
            width: w,
            height: h,
            is_keyframe: true,
            is_intra_refresh: false,
            codec: VideoCodec::Hevc,
            chroma: ChromaFormat::Yuv444Native,
        })
        .unwrap();
        drop(tx);

        run(rx, Arc::clone(&slot), stop, crate::decode::find_ffmpeg(""), None, None);
        let ready = slot
            .take()
            .expect("HEVC 4:4:4 frame with AUD + FEC trailing zeros must decode cleanly");
        assert!(slot.error().is_none());
        let decoded = ready.image.as_raw();
        let red_px = &decoded[(10 * w as usize + 10) * 4..][..4];
        let blue_px = &decoded[(10 * w as usize + 11) * 4..][..4];
        assert!(
            red_px[0] > 220 && red_px[2] < 40,
            "1px even stripe must stay pure red, got {red_px:?}"
        );
        assert!(
            blue_px[2] > 220 && blue_px[0] < 40,
            "1px odd stripe must stay pure blue, got {blue_px:?}"
        );
    }

    #[test]
    fn videotoolbox_metal_decodes_av1_420_hardware_obus_with_trailing_fec_zeros() {
        if !supports_av1_420_hw() {
            return;
        }
        let (w, h) = (320u32, 240u32);
        let src = synthetic_rgba_pattern(w as usize, h as usize);
        let Some(mut bitstream) = encode_single_frame_with_ffmpeg(
            &src,
            w,
            h,
            &[
                "-vf",
                "scale=in_color_matrix=bt709:out_color_matrix=bt709,format=yuv420p",
                "-colorspace",
                "bt709",
                "-c:v",
                "libsvtav1",
                "-f",
                "obu",
            ],
        ) else {
            return;
        };
        // Simulate GF(256) FEC trailing zero padding on the last reconstructed shard.
        bitstream.extend_from_slice(&[0u8; 37]);

        let (tx, rx) = mpsc::channel();
        let slot = FrameSlot::new(None);
        let stop = Arc::new(AtomicBool::new(false));
        tx.send(EncodedChunk {
            track_id: 1,
            frame_id: 1,
            bitstream: Bytes::from(bitstream),
            aux_chroma_bitstream: None,
            width: w,
            height: h,
            is_keyframe: true,
            is_intra_refresh: false,
            codec: VideoCodec::Av1,
            chroma: ChromaFormat::Yuv420,
        })
        .unwrap();
        drop(tx);

        run(rx, Arc::clone(&slot), stop, crate::decode::find_ffmpeg(""), None, None);
        let ready = slot.take().expect("AV1 4:2:0 OBU frame decoded in hardware");
        let info = slot.decoder_info();
        println!("AV1 4:2:0 HW info: {info:?}");
        assert!(info.hardware, "AV1 4:2:0 must use Apple Silicon hardware VT");
        assert_eq!(ready.image.resolution(), [w as usize, h as usize]);
    }

    #[test]
    fn videotoolbox_metal_decodes_dual_nv12_stream_to_subpixel_444() {
        let (w, h) = (128u32, 96u32);
        let src = synthetic_rgba_pattern(w as usize, h as usize);

        // Pack `src` into two Full-Range BT.709 NV12 surfaces matching `bgra_to_dual_nv12.hlsl`.
        let to_yuv_full_bt709 = |r: f32, g: f32, b: f32| -> (u8, u8, u8) {
            let rf = r / 255.0;
            let gf = g / 255.0;
            let bf = b / 255.0;
            let y = (0.2126 * rf + 0.7152 * gf + 0.0722 * bf).clamp(0.0, 1.0);
            let u = (-0.11457211 * rf - 0.38542789 * gf + 0.5 * bf + 0.5).clamp(0.0, 1.0);
            let v = (0.5 * rf - 0.45415291 * gf - 0.04584709 * bf + 0.5).clamp(0.0, 1.0);
            (
                (y * 255.0 + 0.5) as u8,
                (u * 255.0 + 0.5) as u8,
                (v * 255.0 + 0.5) as u8,
            )
        };

        let (wu, hu) = (w as usize, h as usize);
        let mut pri_nv12 = vec![0u8; wu * hu * 3 / 2];
        let mut aux_nv12 = vec![0u8; wu * hu * 3 / 2];
        for by in 0..(hu / 2) {
            for bx in 0..(wu / 2) {
                let px = |dx: usize, dy: usize| {
                    let i = ((by * 2 + dy) * wu + (bx * 2 + dx)) * 4;
                    to_yuv_full_bt709(src[i] as f32, src[i + 1] as f32, src[i + 2] as f32)
                };
                let (y00, u00, v00) = px(0, 0);
                let (y10, u10, v10) = px(1, 0);
                let (y01, u01, v01) = px(0, 1);
                let (y11, u11, v11) = px(1, 1);

                pri_nv12[(by * 2) * wu + bx * 2] = y00;
                pri_nv12[(by * 2) * wu + bx * 2 + 1] = y10;
                pri_nv12[(by * 2 + 1) * wu + bx * 2] = y01;
                pri_nv12[(by * 2 + 1) * wu + bx * 2 + 1] = y11;
                pri_nv12[wu * hu + by * wu + bx * 2] = u00;
                pri_nv12[wu * hu + by * wu + bx * 2 + 1] = v00;

                aux_nv12[(by * 2) * wu + bx * 2] = u10;
                aux_nv12[(by * 2) * wu + bx * 2 + 1] = v10;
                aux_nv12[(by * 2 + 1) * wu + bx * 2] = u01;
                aux_nv12[(by * 2 + 1) * wu + bx * 2 + 1] = v01;
                aux_nv12[wu * hu + by * wu + bx * 2] = u11;
                aux_nv12[wu * hu + by * wu + bx * 2 + 1] = v11;
            }
        }

        let encode_nv12 = |nv12: &[u8]| -> Option<Vec<u8>> {
            let ffmpeg = crate::decode::find_ffmpeg("")?;
            let mut child = Command::new(ffmpeg)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-f",
                    "rawvideo",
                    "-pix_fmt",
                    "nv12",
                    "-color_range",
                    "pc",
                    "-colorspace",
                    "bt709",
                    "-s",
                    &format!("{w}x{h}"),
                    "-r",
                    "30",
                    "-i",
                    "pipe:0",
                    "-frames:v",
                    "1",
                    "-c:v",
                    "libx265",
                    "-x265-params",
                    "qp=4:range=full:colormatrix=bt709:repeat-headers=1",
                    "-f",
                    "hevc",
                    "pipe:1",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .ok()?;
            {
                use std::io::Write;
                child.stdin.take()?.write_all(nv12).ok()?;
            }
            let out = child.wait_with_output().ok()?;
            (out.status.success() && !out.stdout.is_empty()).then_some(out.stdout)
        };

        let (Some(pri_bs), Some(aux_bs)) = (encode_nv12(&pri_nv12), encode_nv12(&aux_nv12)) else {
            return;
        };

        let (tx, rx) = mpsc::channel();
        let slot = FrameSlot::new(None);
        let stop = Arc::new(AtomicBool::new(false));
        tx.send(EncodedChunk {
            track_id: 1,
            frame_id: 1,
            bitstream: Bytes::from(pri_bs),
            aux_chroma_bitstream: Some(Bytes::from(aux_bs)),
            width: w,
            height: h,
            is_keyframe: true,
            is_intra_refresh: false,
            codec: VideoCodec::Hevc,
            chroma: ChromaFormat::Yuv444DualNv12,
        })
        .unwrap();
        drop(tx);

        run(rx, Arc::clone(&slot), stop, crate::decode::find_ffmpeg(""), None, None);
        let ready = slot.take().expect("Dual-NV12 frame decoded");
        let info = slot.decoder_info();
        println!("Dual-NV12 HW + Metal info: {info:?}");
        assert!(info.hardware);

        let decoded = ready.image.as_raw();
        let red_px = &decoded[(10 * wu + 10) * 4..][..4];
        let blue_px = &decoded[(10 * wu + 11) * 4..][..4];
        assert!(
            red_px[0] > 210 && red_px[2] < 50,
            "Dual-NV12 1px even stripe must stay red, got {red_px:?}"
        );
        assert!(
            blue_px[2] > 210 && blue_px[0] < 50,
            "Dual-NV12 1px odd stripe must stay blue, got {blue_px:?}"
        );
    }

    #[test]
    fn macos_zerocopy_videotoolbox_async_hevc_444_preserves_subpixels() {
        let (w, h) = (128u32, 96u32);
        let src = synthetic_rgba_pattern(w as usize, h as usize);
        let Some(bitstream) = encode_single_frame_with_ffmpeg(
            &src,
            w,
            h,
            &[
                "-vf",
                "scale=in_color_matrix=bt709:out_color_matrix=bt709,format=yuv444p",
                "-colorspace",
                "bt709",
                "-color_primaries",
                "bt709",
                "-color_trc",
                "bt709",
                "-c:v",
                "libx265",
                "-x265-params",
                "qp=4:colormatrix=bt709:repeat-headers=1",
                "-f",
                "hevc",
            ],
        ) else {
            return;
        };

        let (tx, rx) = mpsc::channel();
        let slot = FrameSlot::new(None);
        slot.set_gpu_surface_enabled(true);
        let stop = Arc::new(AtomicBool::new(false));
        let bs = Bytes::from(bitstream);
        for frame_id in 1..=4u32 {
            tx.send(EncodedChunk {
                track_id: 1,
                frame_id,
                bitstream: bs.clone(),
                aux_chroma_bitstream: None,
                width: w,
                height: h,
                is_keyframe: true,
                is_intra_refresh: false,
                codec: VideoCodec::Hevc,
                chroma: ChromaFormat::Yuv444Native,
            })
            .unwrap();
        }
        drop(tx);

        run(rx, Arc::clone(&slot), stop, crate::decode::find_ffmpeg(""), None, None);
        let ready = slot.take().expect("async HEVC 4:4:4 zero-copy frame decoded");
        assert!(ready.gpu_frame.is_some(), "expected zero-copy IOSurface frame");
        assert!(ready.image.pixels().is_empty(), "expected empty CPU placeholder");
        let img = ready.materialize_color_image();
        let decoded = img.as_raw();
        let wu = w as usize;
        let red_px = &decoded[(10 * wu + 10) * 4..][..4];
        let blue_px = &decoded[(10 * wu + 11) * 4..][..4];
        assert!(
            red_px[0] > 200 && red_px[2] < 60,
            "async zero-copy 1px even stripe must stay red, got {red_px:?}"
        );
        assert!(
            blue_px[2] > 200 && blue_px[0] < 60,
            "async zero-copy 1px odd stripe must stay blue, got {blue_px:?}"
        );
    }
}
