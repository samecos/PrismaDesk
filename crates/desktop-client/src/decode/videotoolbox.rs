//! Zero-copy VideoToolbox + Metal hardware decoder for macOS.
//!
//! Supports:
//! - H.264 4:2:0 & High 4:4:4 Predictive (Annex-B -> AVCC)
//! - HEVC 4:2:0 Main, 4:4:4 RExt & 4:4:4 Hardware Lossless (Annex-B -> HVCC)
//! - AV1 4:2:0 Main Profile on Apple Silicon M3/M4/M5+ (Low-overhead OBU -> `av1C` + sanitized OBUs)
//! - Dual-NV12 (`ChromaFormat::Yuv444DualNv12`): two parallel hardware `VTDecompressionSession`s
//!   reconstructed into exact 1:1 subpixel BT.709 Full-Range 4:4:4 `RGBA8` on the GPU via Metal!
//! - Automatic zero-drop handoff (preserving the triggering keyframe) to `ffmpeg` for streams
//!   VideoToolbox rejects (such as AV1 High Profile 4:4:4).
//! - Intra-Refresh & transient-loss resilience via keyframe recovery requests.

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
use tracing::{info, warn};

use super::metal_csc::{ColorHint, MetalConverter};
use super::{DecodedFrame, FrameSlot, KeyframeCallback, RECV_POLL, ffmpeg};
use crate::annexb::{annex_b_to_avcc, is_parameter_set, nal_type, parameter_sets};
use crate::av1::{self, Av1SequenceInfo};
use crate::viewer::EncodedChunk;

/// High-resolution timescale supporting 60 / 120 / 144 / 160 / 240 Hz without rounding jitter.
const TIMESCALE: i32 = 120_000;

/// Minimum interval between keyframe recovery requests to avoid flooding the control channel.
const KEYFRAME_REQUEST_COOLDOWN: Duration = Duration::from_millis(250);

static REGISTER_DECODERS: Once = Once::new();

fn ensure_decoders_registered() {
    REGISTER_DECODERS.call_once(|| unsafe {
        VTRegisterProfessionalVideoWorkflowVideoDecoders();
        VTRegisterSupplementalVideoDecoderIfAvailable(kCMVideoCodecType_H264);
        VTRegisterSupplementalVideoDecoderIfAvailable(kCMVideoCodecType_HEVC);
        VTRegisterSupplementalVideoDecoderIfAvailable(kCMVideoCodecType_AV1);
    });
}

/// Returns `true` when this Mac's VideoToolbox hardware decoder natively accepts HEVC RExt 4:4:4.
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
        if unsafe { !VTIsHardwareDecodeSupported(kCMVideoCodecType_AV1) } {
            return false;
        }
        // Minimal AV1 High Profile (seq_profile = 1, 4:4:4) av1C probe vector.
        const AV1C_444: &[u8] = &[129, 33, 0, 0, 10, 7, 56, 102, 39, 251, 59, 96, 128];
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
        MTLCreateSystemDefaultDevice().is_some()
            && unsafe { VTIsHardwareDecodeSupported(kCMVideoCodecType_HEVC) }
    })
}

unsafe fn probe_hw_session(format: &CMFormatDescription) -> bool {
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
    let session = CFRetained::from_raw(NonNull::new_unchecked(session_ptr));
    session.invalidate();
    true
}

#[derive(Clone, PartialEq, Eq)]
enum StreamConfigKey {
    Nal {
        codec: VideoCodec,
        sets: Vec<Vec<u8>>,
        width: u32,
        height: u32,
    },
    Av1 {
        av1c: Vec<u8>,
        width: u32,
        height: u32,
    },
}

struct CallbackCtx {
    tx: mpsc::Sender<Result<CFRetained<CVImageBuffer>, i32>>,
}

struct VtStreamDecoder {
    session: CFRetained<VTDecompressionSession>,
    format: CFRetained<CMFormatDescription>,
    key: StreamConfigKey,
    color_hint: ColorHint,
    hardware: bool,
    ctx: *mut CallbackCtx,
    frames: Receiver<Result<CFRetained<CVImageBuffer>, i32>>,
    next_pts: i64,
    sample_scratch: Vec<u8>,
}

impl VtStreamDecoder {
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

    fn from_av1_seq(
        seq: Av1SequenceInfo,
        width: u32,
        height: u32,
        hint: ColorHint,
        use_metal_iosurface: bool,
    ) -> Result<Self, String> {
        let w = if width > 0 { width } else { seq.max_frame_width };
        let h = if height > 0 { height } else { seq.max_frame_height };
        let format = unsafe { av1_format_description(&seq.av1c, w, h)? };
        let key = StreamConfigKey::Av1 {
            av1c: seq.av1c,
            width: w,
            height: h,
        };
        Self::create(format, key, hint, use_metal_iosurface)
    }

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

        let hw_key: &CFType = unsafe { kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder };
        let true_val: &CFType = CFBoolean::new(true).as_ref();
        let decoder_spec = CFDictionary::from_slices(&[hw_key], &[true_val]);

        let empty_iosurface = CFDictionary::<CFString, CFType>::from_slices(&[], &[]);
        let bgra_num = unsafe { cf_number(kCVPixelFormatType_32BGRA as i32) };
        let attributes = if use_metal_iosurface {
            let k0: &CFType = unsafe { kCVPixelBufferIOSurfacePropertiesKey };
            let v0: &CFType = empty_iosurface.as_ref();
            let k1: &CFType = unsafe { kCVPixelBufferMetalCompatibilityKey };
            let v1: &CFType = true_val;
            CFDictionary::from_slices(&[k0, k1], &[v0, v1])
        } else {
            let k0: &CFType = unsafe { kCVPixelBufferPixelFormatTypeKey };
            let v0: &CFType = &*bgra_num;
            CFDictionary::from_slices(&[k0], &[v0])
        };

        let mut session_ptr: *mut VTDecompressionSession = ptr::null_mut();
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
            unsafe { drop(Box::from_raw(ctx)) };
            return Err(format!("VideoToolbox 解码会话创建失败（OSStatus {status}）"));
        }
        let session = unsafe { CFRetained::from_raw(NonNull::new_unchecked(session_ptr)) };
        unsafe {
            let _ = VTSessionSetProperty(
                &session,
                kVTDecompressionPropertyKey_RealTime,
                Some(CFBoolean::new(true).as_ref()),
            );
        }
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
    fn decode_image(
        &mut self,
        codec: VideoCodec,
        bitstream: &[u8],
        is_keyframe: bool,
    ) -> Result<Option<CFRetained<CVImageBuffer>>, String> {
        self.sample_scratch.clear();
        let converted = match codec {
            VideoCodec::H264 | VideoCodec::Hevc => {
                annex_b_to_avcc(bitstream, &mut self.sample_scratch, |nal| {
                    is_parameter_set(nal_type(nal, codec), codec)
                })
            }
            VideoCodec::Av1 => av1::sanitize_sample_for_vt(bitstream, &mut self.sample_scratch),
        };
        if !converted || self.sample_scratch.is_empty() {
            return Ok(None);
        }

        let sample = unsafe { self.sample_buffer(&self.sample_scratch, is_keyframe) }
            .ok_or_else(|| "无法创建 CMSampleBuffer".to_string())?;
        let status = unsafe {
            self.session.decode_frame(
                &sample,
                VTDecodeFrameFlags(0),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        self.next_pts += 2_000; // 60 fps nominal step at TIMESCALE = 120_000
        if status != 0 {
            return Err(format!("VideoToolbox 解码失败（OSStatus {status}）"));
        }

        let mut newest = None;
        let mut last_err = None;
        while let Ok(item) = self.frames.try_recv() {
            match item {
                Ok(buf) => newest = Some(buf),
                Err(code) => last_err = Some(code),
            }
        }
        if newest.is_none()
            && let Some(code) = last_err
        {
            return Err(format!("VideoToolbox 回调错误（OSStatus {code}）"));
        }
        Ok(newest)
    }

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
        let block = CFRetained::from_raw(NonNull::new_unchecked(block_ptr));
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
        unsafe {
            self.session.wait_for_asynchronous_frames();
            self.session.invalidate();
            drop(Box::from_raw(self.ctx));
        }
    }
}

unsafe fn query_session_using_hw(session: &VTDecompressionSession) -> bool {
    let mut prop_out: *const CFBoolean = ptr::null();
    let status = VTSessionCopyProperty(
        session,
        kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
        None,
        (&mut prop_out as *mut *const CFBoolean).cast(),
    );
    if status != 0 || prop_out.is_null() {
        return false;
    }
    let retained = CFRetained::from_raw(NonNull::new_unchecked(prop_out.cast_mut()));
    retained.as_bool()
}

unsafe fn cf_number(value: i32) -> CFRetained<CFNumber> {
    CFNumber::new(None, CFNumberType::SInt32Type, (&value as *const i32).cast()).expect("CFNumber")
}

/// Builds a video format description from H.264 (SPS, PPS) or HEVC (VPS, SPS, PPS) parameter sets.
unsafe fn nal_format_description(
    codec: VideoCodec,
    sets: &[Vec<u8>],
) -> Result<CFRetained<CMFormatDescription>, String> {
    let mut pointers: Vec<*const u8> = sets.iter().map(|set| set.as_ptr()).collect();
    let mut sizes: Vec<usize> = sets.iter().map(|set| set.len()).collect();
    let mut out: *const CMFormatDescription = ptr::null();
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
unsafe extern "C-unwind" fn vt_decode_callback(
    refcon: *mut c_void,
    _source_frame_refcon: *mut c_void,
    status: i32,
    _info_flags: VTDecodeInfoFlags,
    image: *mut CVImageBuffer,
    _pts: CMTime,
    _dts: CMTime,
) {
    if refcon.is_null() {
        return;
    }
    let ctx = &*(refcon as *const CallbackCtx);
    if status != 0 {
        let _ = ctx.tx.send(Err(status));
        return;
    }
    if let Some(nn) = NonNull::new(image) {
        let retained = CFRetained::retain(nn);
        let _ = ctx.tx.send(Ok(retained));
    }
}

/// CPU fallback copy used only if Metal is completely unavailable (e.g. headless VM without GPU).
unsafe fn copy_bgra_cpu(buffer: &CVImageBuffer, clean_w: u32, clean_h: u32) -> Option<DecodedFrame> {
    if CVPixelBufferGetPixelFormatType(buffer) != kCVPixelFormatType_32BGRA {
        return None;
    }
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

fn fourcc_label(code: u32) -> String {
    let bytes = code.to_be_bytes();
    if bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        format!("0x{code:08x}")
    }
}

/// Decodes frames from `rx` until the channel closes or `stop` is set.
pub fn run(
    rx: Receiver<EncodedChunk>,
    slot: Arc<FrameSlot>,
    stop: Arc<AtomicBool>,
    ffmpeg_path: Option<PathBuf>,
    on_need_keyframe: Option<KeyframeCallback>,
) {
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
    let mut consecutive_errors: u32 = 0;
    let mut keyframe_create_failures: u32 = 0;
    let mut last_kf_request: Option<Instant> = None;

    let request_kf = |track_id: u16, frame_id: u32, last_req: &mut Option<Instant>| {
        let should_send = last_req.is_none_or(|at| at.elapsed() >= KEYFRAME_REQUEST_COOLDOWN);
        if should_send {
            *last_req = Some(Instant::now());
            if let Some(cb) = &on_need_keyframe {
                cb(track_id, frame_id);
            }
        }
    };

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let chunk = match rx.recv_timeout(RECV_POLL) {
            Ok(chunk) => chunk,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };

        if chunk.is_keyframe {
            newest_keyframe = Some(chunk.clone());
        }

        let is_dual = chunk.chroma == ChromaFormat::Yuv444DualNv12 && chunk.aux_chroma_bitstream.is_some();
        if !is_dual {
            aux = None;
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
                    consecutive_errors = 0;
                    keyframe_create_failures = 0;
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
                        ffmpeg::run(rx, slot, stop, ffmpeg_path, primed);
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

        if is_dual {
            let Some(aux_dec) = aux.as_mut() else {
                continue;
            };
            let Some(aux_bytes) = chunk.aux_chroma_bitstream.as_ref() else {
                continue;
            };
            match (
                pri_dec.decode_image(chunk.codec, &chunk.bitstream, chunk.is_keyframe),
                aux_dec.decode_image(chunk.codec, aux_bytes, chunk.is_keyframe),
            ) {
                (Ok(Some(pri_img)), Ok(Some(aux_img))) => {
                    consecutive_errors = 0;
                    let conv = metal.as_mut().expect("checked above");
                    match conv.convert_dual_nv12_color32(
                        &pri_img,
                        &aux_img,
                        chunk.width,
                        chunk.height,
                    ) {
                        Ok(pixels) => {
                            let pf = fourcc_label(CVPixelBufferGetPixelFormatType(&pri_img));
                            slot.set_decoder_info(
                                format!(
                                    "VideoToolbox {} + Metal Dual-NV12 4:4:4",
                                    if pri_dec.hardware && aux_dec.hardware { "硬解" } else { "解码" }
                                ),
                                pri_dec.hardware && aux_dec.hardware,
                                pf,
                            );
                            slot.record_decode_us(started.elapsed().as_micros() as u32);
                            slot.publish_color32(chunk.width, chunk.height, pixels);
                        }
                        Err(err) => {
                            warn!("Metal Dual-NV12 conversion failed: {err}");
                        }
                    }
                }
                (Err(err), _) | (_, Err(err)) => {
                    consecutive_errors += 1;
                    warn!(consecutive_errors, "VideoToolbox Dual-NV12 decode failed: {err}");
                    request_kf(chunk.track_id, chunk.frame_id, &mut last_kf_request);
                    if consecutive_errors >= 3 {
                        primary = None;
                        aux = None;
                    }
                }
                _ => {}
            }
            continue;
        }

        match pri_dec.decode_image(chunk.codec, &chunk.bitstream, chunk.is_keyframe) {
            Ok(Some(img)) => {
                consecutive_errors = 0;
                keyframe_create_failures = 0;
                let pf_code = CVPixelBufferGetPixelFormatType(&img);
                if let Some(conv) = metal.as_mut() {
                    match conv.convert_single_color32(
                        &img,
                        chunk.width,
                        chunk.height,
                        pri_dec.color_hint,
                    ) {
                        Ok(pixels) => {
                            slot.set_decoder_info(
                                format!(
                                    "VideoToolbox {} + Metal ({:?}/{:?})",
                                    if pri_dec.hardware { "硬解" } else { "解码" },
                                    chunk.codec,
                                    chunk.chroma
                                ),
                                pri_dec.hardware,
                                fourcc_label(pf_code),
                            );
                            slot.record_decode_us(started.elapsed().as_micros() as u32);
                            slot.publish_color32(chunk.width, chunk.height, pixels);
                        }
                        Err(err) => {
                            warn!("Metal CSC failed ({err}); falling back to 32BGRA VT session");
                            metal = None;
                            primary = None;
                            request_kf(chunk.track_id, chunk.frame_id, &mut last_kf_request);
                        }
                    }
                } else if let Some(frame) = unsafe { copy_bgra_cpu(&img, chunk.width, chunk.height) } {
                    slot.record_decode_us(started.elapsed().as_micros() as u32);
                    slot.publish(frame);
                }
            }
            Ok(None) => {}
            Err(err) => {
                consecutive_errors += 1;
                if chunk.is_keyframe {
                    keyframe_create_failures += 1;
                }
                warn!(
                    consecutive_errors,
                    keyframe_create_failures,
                    is_keyframe = chunk.is_keyframe,
                    "VideoToolbox decode failed: {err}"
                );
                // If even keyframes fail in VideoToolbox, hand the stream to FFmpeg immediately.
                if keyframe_create_failures >= 2 && ffmpeg_path.is_some() {
                    warn!("VideoToolbox failed on keyframes repeatedly; switching to FFmpeg");
                    let primed = newest_keyframe.or(Some(chunk));
                    ffmpeg::run(rx, slot, stop, ffmpeg_path, primed);
                    return;
                }
                request_kf(chunk.track_id, chunk.frame_id, &mut last_kf_request);
                // Keep the session alive across single P-frame glitches on Intra-Refresh streams;
                // only tear down after repeated consecutive errors.
                if consecutive_errors >= 4 {
                    primary = None;
                }
            }
        }
    }
}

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

        run(rx, Arc::clone(&slot), stop, crate::decode::find_ffmpeg(""), None);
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

        run(rx, Arc::clone(&slot), stop, crate::decode::find_ffmpeg(""), None);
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

        run(rx, Arc::clone(&slot), stop, crate::decode::find_ffmpeg(""), None);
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
}
