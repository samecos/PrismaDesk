//! VideoToolbox decoder for the connecting side on macOS: Annex-B H.264 / HEVC in, BGRA out.
//!
//! VideoToolbox wants AVCC samples and a format description built from the parameter sets, so a
//! new session is created on every keyframe whose parameter sets (or frame size) changed. Streams
//! VideoToolbox cannot take (AV1) are handed to the FFmpeg decoder.

use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};

use objc2_core_foundation::{
    CFBoolean, CFDictionary, CFMutableDictionary, CFNumber, CFNumberType, CFRetained, CFString, CFType,
};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMSampleTimingInfo, CMTime,
    CMVideoFormatDescriptionCreateFromH264ParameterSets,
    CMVideoFormatDescriptionCreateFromHEVCParameterSets, kCMBlockBufferAssureMemoryNowFlag,
    kCMSampleAttachmentKey_NotSync,
};
use objc2_core_video::{
    CVImageBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow,
    CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_32BGRA,
};
use objc2_video_toolbox::{
    VTDecodeFrameFlags, VTDecodeInfoFlags, VTDecompressionOutputCallbackRecord,
    VTDecompressionSession,
};
use prismadesk_proto::VideoCodec;
use tracing::{info, warn};

use super::{DecodedFrame, FrameSlot, RECV_POLL, ffmpeg};
use crate::annexb::{annex_b_to_avcc, is_parameter_set, nal_type, parameter_sets};
use crate::viewer::EncodedChunk;

/// Presentation timescale of the synthetic timestamps given to VideoToolbox.
const TIMESCALE: i32 = 60;

struct DecoderCtx {
    tx: mpsc::Sender<(Vec<u8>, u32, u32)>,
}

struct VtDecoder {
    session: CFRetained<VTDecompressionSession>,
    format: CFRetained<CMFormatDescription>,
    /// Leaked Box<DecoderCtx> handed to VideoToolbox as the callback context.
    ctx: *mut DecoderCtx,
    frames: Receiver<(Vec<u8>, u32, u32)>,
    next_pts: i64,
}

impl VtDecoder {
    fn new(codec: VideoCodec, sets: &[Vec<u8>], width: u32, height: u32) -> Result<Self, String> {
        let format = unsafe { format_description(codec, sets)? };
        let (tx, frames) = mpsc::channel();
        let ctx = Box::into_raw(Box::new(DecoderCtx { tx }));
        let record = VTDecompressionOutputCallbackRecord {
            decompressionOutputCallback: Some(vt_decode_callback),
            decompressionOutputRefCon: ctx.cast(),
        };
        let pixel_format = unsafe { cf_number(kCVPixelFormatType_32BGRA as i32) };
        let format_key: &CFType = unsafe { kCVPixelBufferPixelFormatTypeKey };
        let format_value: &CFType = &*pixel_format;
        let attributes = CFDictionary::from_slices(&[format_key], &[format_value]);
        let mut session_ptr: *mut VTDecompressionSession = ptr::null_mut();
        let status = unsafe {
            VTDecompressionSession::create(
                None,
                &format,
                None,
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
        info!(?codec, width, height, sets = sets.len(), "VideoToolbox decoder session created");
        Ok(Self {
            session,
            format,
            ctx,
            frames,
            next_pts: 0,
        })
    }

    /// Decodes one frame synchronously and returns the picture it produced, if any.
    fn decode(&mut self, chunk: &EncodedChunk) -> Result<Option<DecodedFrame>, String> {
        let mut avcc = Vec::with_capacity(chunk.bitstream.len());
        let codec = chunk.codec;
        // Parameter sets belong in the format description, not in the sample.
        let converted = annex_b_to_avcc(&chunk.bitstream, &mut avcc, |nal| {
            is_parameter_set(nal_type(nal, codec), codec)
        });
        if !converted {
            return Ok(None);
        }
        let sample = unsafe { self.sample_buffer(&avcc, chunk.is_keyframe) }
            .ok_or_else(|| "无法创建 CMSampleBuffer".to_string())?;
        let status = unsafe {
            self.session
                .decode_frame(&sample, VTDecodeFrameFlags(0), ptr::null_mut(), ptr::null_mut())
        };
        self.next_pts += 1;
        if status != 0 {
            return Err(format!("VideoToolbox 解码失败（OSStatus {status}）"));
        }
        Ok(self.frames.try_recv().ok().map(|(pixels, width, height)| DecodedFrame {
            width,
            height,
            pixels,
        }))
    }

    unsafe fn sample_buffer(&self, avcc: &[u8], is_keyframe: bool) -> Option<CFRetained<CMSampleBuffer>> {
        let mut block_ptr: *mut CMBlockBuffer = ptr::null_mut();
        let status = CMBlockBuffer::create_with_memory_block(
            None,
            ptr::null_mut(),
            avcc.len(),
            None,
            ptr::null(),
            0,
            avcc.len(),
            kCMBlockBufferAssureMemoryNowFlag,
            NonNull::from(&mut block_ptr),
        );
        if status != 0 || block_ptr.is_null() {
            return None;
        }
        let block = CFRetained::from_raw(NonNull::new_unchecked(block_ptr));
        let source = NonNull::new_unchecked(avcc.as_ptr().cast_mut().cast::<c_void>());
        if CMBlockBuffer::replace_data_bytes(source, &block, 0, avcc.len()) != 0 {
            return None;
        }

        let pts = unsafe { CMTime::new(self.next_pts, TIMESCALE) };
        let timing = CMSampleTimingInfo {
            duration: unsafe { CMTime::new(1, TIMESCALE) },
            presentationTimeStamp: pts,
            decodeTimeStamp: pts,
        };
        let mut sample_ptr: *mut CMSampleBuffer = ptr::null_mut();
        let status = CMSampleBuffer::create_ready(
            None,
            Some(&*block),
            Some(&*self.format),
            1,
            1,
            &timing,
            0,
            ptr::null(),
            NonNull::from(&mut sample_ptr),
        );
        if status != 0 || sample_ptr.is_null() {
            return None;
        }
        let sample = CFRetained::from_raw(NonNull::new_unchecked(sample_ptr));
        if !is_keyframe
            && let Some(attachments) = sample.sample_attachments_array(true)
        {
            // Tell VideoToolbox this sample is not a sync sample. The attachment dictionary is
            // owned by the sample buffer and is mutable even though the binding types it as opaque.
            let raw = unsafe { attachments.value_at_index(0) };
            if let Some(raw) = NonNull::new(raw.cast_mut().cast::<CFMutableDictionary>()) {
                let dictionary = unsafe { CFRetained::retain(raw) };
                unsafe {
                    CFMutableDictionary::set_value(
                        Some(&dictionary),
                        (kCMSampleAttachmentKey_NotSync as *const CFString).cast(),
                        (CFBoolean::new(true) as *const CFBoolean).cast(),
                    );
                }
            }
        }
        Some(sample)
    }
}

impl Drop for VtDecoder {
    fn drop(&mut self) {
        unsafe {
            self.session.wait_for_asynchronous_frames();
            self.session.invalidate();
            drop(Box::from_raw(self.ctx));
        }
    }
}

unsafe fn cf_number(value: i32) -> CFRetained<CFNumber> {
    CFNumber::new(None, CFNumberType::SInt32Type, (&value as *const i32).cast()).expect("CFNumber")
}

/// Builds a video format description from H.264 (SPS, PPS) or HEVC (VPS, SPS, PPS) parameter sets.
unsafe fn format_description(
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

/// VideoToolbox output callback: copies the decoded BGRA picture out of the pixel buffer.
unsafe extern "C-unwind" fn vt_decode_callback(
    refcon: *mut c_void,
    _source_frame_refcon: *mut c_void,
    status: i32,
    _info_flags: VTDecodeInfoFlags,
    image: *mut CVImageBuffer,
    _pts: CMTime,
    _dts: CMTime,
) {
    if refcon.is_null() || status != 0 || image.is_null() {
        return;
    }
    let ctx = unsafe { &*(refcon as *const DecoderCtx) };
    let buffer = unsafe { &*image };
    unsafe {
        if CVPixelBufferGetPixelFormatType(buffer) != kCVPixelFormatType_32BGRA {
            return;
        }
        if CVPixelBufferLockBaseAddress(buffer, CVPixelBufferLockFlags::ReadOnly) != 0 {
            return;
        }
        let width = CVPixelBufferGetWidth(buffer);
        let height = CVPixelBufferGetHeight(buffer);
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
        let _ = ctx.tx.send((pixels, width as u32, height as u32));
    }
}

/// Decodes frames from `rx` until the channel closes or `stop` is set.
pub fn run(
    rx: Receiver<EncodedChunk>,
    slot: Arc<FrameSlot>,
    stop: Arc<AtomicBool>,
    ffmpeg_path: Option<PathBuf>,
) {
    let rx = rx;
    let mut decoder: Option<VtDecoder> = None;
    let mut sets: Vec<Vec<u8>> = Vec::new();
    let mut size = (0u32, 0u32);

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let chunk = match rx.recv_timeout(RECV_POLL) {
            Ok(chunk) => chunk,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };

        if chunk.codec == VideoCodec::Av1 {
            warn!("AV1 stream: VideoToolbox cannot decode it here; handing the stream to FFmpeg");
            ffmpeg::run(rx, slot, stop, ffmpeg_path, None);
            return;
        }

        if chunk.is_keyframe {
            let found = parameter_sets(&chunk.bitstream, chunk.codec);
            let stale = decoder.is_none() || found != sets || size != (chunk.width, chunk.height);
            if stale && !found.is_empty() {
                match VtDecoder::new(chunk.codec, &found, chunk.width, chunk.height) {
                    Ok(fresh) => {
                        decoder = Some(fresh);
                        sets = found;
                        size = (chunk.width, chunk.height);
                    }
                    Err(err) => {
                        warn!("VideoToolbox decoder unavailable ({err}); handing the stream to FFmpeg");
                        ffmpeg::run(rx, slot, stop, ffmpeg_path, Some(chunk));
                        return;
                    }
                }
            }
        }

        let Some(active) = decoder.as_mut() else {
            continue;
        };
        match active.decode(&chunk) {
            Ok(Some(frame)) => slot.publish(frame),
            Ok(None) => {}
            Err(err) => {
                // Wait for the next keyframe to start a fresh session.
                warn!("VideoToolbox decode failed: {err}");
                decoder = None;
            }
        }
    }
}
