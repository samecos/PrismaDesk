//! macOS host backend: ScreenCaptureKit capture, VideoToolbox HEVC encoding and CoreGraphics
//! input injection.
//!
//! ScreenCaptureKit pushes the newest frame of a display into a one-slot mailbox from its own
//! dispatch queue; the media thread takes that frame and hands it to VideoToolbox, whose output
//! callback turns the AVCC sample into Annex-B and sends it back over a channel.

// Objective-C selectors keep their original names in the protocol implementations below.
#![allow(non_snake_case)]

use std::collections::BTreeMap;
use std::ffi::{c_char, c_int, c_void};
use std::ptr::{self, NonNull};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use block2::RcBlock;
use bytes::{BufMut, BytesMut};
use dispatch2::{DispatchQueue, DispatchQueueAttr};
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send};
use objc2_core_foundation::{
    CFBoolean, CFDictionary, CFNumber, CFNumberType, CFRetained, CFString, CFType, CGPoint, CGRect,
};
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayMode, CGDisplayPixelsHigh,
    CGDisplayPixelsWide, CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGKeyCode,
    CGMainDisplayID, CGMouseButton, CGScrollEventUnit,
};
use objc2_core_media::{
    CMFormatDescription, CMSampleBuffer, CMTime, CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
    CMVideoFormatDescriptionGetHEVCParameterSetAtIndex, kCMVideoCodecType_H264,
    kCMVideoCodecType_HEVC,
};
use objc2_core_video::{
    CVImageBuffer, kCVImageBufferColorPrimaries_ITU_R_709_2,
    kCVImageBufferTransferFunction_ITU_R_709_2, kCVImageBufferYCbCrMatrix_ITU_R_709_2,
    kCVPixelFormatType_32BGRA,
};
use objc2_foundation::{NSArray, NSError};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamDelegate,
    SCStreamOutput, SCStreamOutputType, SCWindow,
};
use objc2_video_toolbox::{
    VTCompressionSession, VTEncodeInfoFlags, VTSessionSetProperty,
    kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AverageBitRate,
    kVTCompressionPropertyKey_ColorPrimaries, kVTCompressionPropertyKey_ExpectedFrameRate,
    kVTCompressionPropertyKey_MaxKeyFrameInterval, kVTCompressionPropertyKey_ProfileLevel,
    kVTCompressionPropertyKey_RealTime, kVTCompressionPropertyKey_TransferFunction,
    kVTCompressionPropertyKey_YCbCrMatrix, kVTEncodeFrameOptionKey_ForceKeyFrame,
    kVTProfileLevel_HEVC_Main_AutoLevel,
};
use prismadesk_proto::{
    ChromaFormat, ColorBitDepth, DisplayDescriptor, DisplayTopology, EncodeQualityMode, InputEvent,
    MouseButton, VideoCodec,
};
use tracing::{info, warn};

use super::backend::{ClientCaps, EncodedFrame, HostBackend, TrackProfile, format_tag};
use crate::annexb::{avcc_is_keyframe, avcc_to_annex_b};

type LatestFrame = Arc<StdMutex<Option<CFRetained<CVImageBuffer>>>>;
type ErrorSlot = Arc<StdMutex<Option<String>>>;

struct DisplayInfo {
    id: CGDirectDisplayID,
    /// Position and size in global points; remote pointer coordinates are mapped through it.
    bounds: CGRect,
    width: u32,
    height: u32,
    refresh_hz: u16,
    scale_percent: u16,
    sc_display: Retained<SCDisplay>,
}

struct Track {
    stream: Retained<SCStream>,
    _output: Retained<StreamOutput>,
    latest: LatestFrame,
    error: ErrorSlot,
    encoder: VtEncoder,
    fps: u16,
    next_pts: i64,
    force_keyframe: bool,
}

#[derive(Default)]
struct Modifiers {
    shift: bool,
    control: bool,
    alternate: bool,
    command: bool,
}

impl Modifiers {
    fn flags(&self) -> CGEventFlags {
        let mut flags = CGEventFlags::empty();
        if self.shift {
            flags |= CGEventFlags::MaskShift;
        }
        if self.control {
            flags |= CGEventFlags::MaskControl;
        }
        if self.alternate {
            flags |= CGEventFlags::MaskAlternate;
        }
        if self.command {
            flags |= CGEventFlags::MaskCommand;
        }
        flags
    }
}

pub struct MacBackend {
    displays: Vec<DisplayInfo>,
    topology: DisplayTopology,
    tracks: BTreeMap<u32, Track>,
    injected: u64,
    last_point: CGPoint,
    modifiers: Modifiers,
}

// SAFETY: every method runs on the one media thread that owns the backend. The capture streams
// deliver frames on their own dispatch queue through an Arc<Mutex<..>>, and the encoder context
// is only touched by VideoToolbox's callback while the session is alive.
unsafe impl Send for MacBackend {}

// ---------------------------------------------------------------------------------------------
// ScreenCaptureKit output object
// ---------------------------------------------------------------------------------------------

struct OutputIvars {
    latest: LatestFrame,
    error: ErrorSlot,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "PrismaDeskStreamOutput"]
    #[ivars = OutputIvars]
    struct StreamOutput;

    unsafe impl NSObjectProtocol for StreamOutput {}

    unsafe impl SCStreamOutput for StreamOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        unsafe fn stream_didOutputSampleBuffer_ofType(
            &self,
            _stream: &SCStream,
            sample_buffer: &CMSampleBuffer,
            r#type: SCStreamOutputType,
        ) {
            if r#type != SCStreamOutputType::Screen {
                return;
            }
            // The returned pixel buffer is retained, so it stays valid after this callback.
            if let Some(image) = unsafe { sample_buffer.image_buffer() }
                && let Ok(mut latest) = self.ivars().latest.lock()
            {
                *latest = Some(image);
            }
        }
    }

    unsafe impl SCStreamDelegate for StreamOutput {
        #[unsafe(method(stream:didStopWithError:))]
        unsafe fn stream_didStopWithError(&self, _stream: &SCStream, error: &NSError) {
            if let Ok(mut slot) = self.ivars().error.lock() {
                *slot = Some(error.to_string());
            }
        }
    }
);

impl StreamOutput {
    fn new(latest: LatestFrame, error: ErrorSlot) -> Retained<Self> {
        let this = Self::alloc().set_ivars(OutputIvars { latest, error });
        unsafe { msg_send![super(this), init] }
    }
}

// ---------------------------------------------------------------------------------------------
// VideoToolbox encoder
// ---------------------------------------------------------------------------------------------

struct EncoderCtx {
    tx: std_mpsc::Sender<EncodedFrame>,
    next_frame_id: u32,
    codec: VideoCodec,
}

struct VtEncoder {
    session: CFRetained<VTCompressionSession>,
    /// Leaked Box<EncoderCtx> handed to VideoToolbox as the callback context.
    ctx: *mut EncoderCtx,
    frames: std_mpsc::Receiver<EncodedFrame>,
}

impl VtEncoder {
    fn new(
        width: u32,
        height: u32,
        fps: u16,
        kbps: u32,
        codec: VideoCodec,
    ) -> Result<Self, String> {
        let (tx, frames) = std_mpsc::channel();
        let ctx = Box::into_raw(Box::new(EncoderCtx {
            tx,
            next_frame_id: 1,
            codec,
        }));
        let cm_codec = match codec {
            VideoCodec::Hevc => kCMVideoCodecType_HEVC,
            // VideoToolbox has no AV1 encoder for this path; H.264 is the universal fallback.
            VideoCodec::H264 | VideoCodec::Av1 => kCMVideoCodecType_H264,
        };
        let mut session_ptr: *mut VTCompressionSession = ptr::null_mut();
        let status = unsafe {
            VTCompressionSession::create(
                None,
                width as i32,
                height as i32,
                cm_codec,
                None,
                None,
                None,
                Some(vt_encode_callback),
                ctx.cast(),
                NonNull::from(&mut session_ptr),
            )
        };
        if status != 0 || session_ptr.is_null() {
            unsafe { drop(Box::from_raw(ctx)) };
            return Err(format!("VideoToolbox 编码器创建失败（OSStatus {status}）"));
        }
        let session = unsafe { CFRetained::from_raw(NonNull::new_unchecked(session_ptr)) };
        unsafe {
            set_bool(&session, kVTCompressionPropertyKey_RealTime, true);
            set_bool(&session, kVTCompressionPropertyKey_AllowFrameReordering, false);
            if codec == VideoCodec::Hevc {
                VTSessionSetProperty(
                    &session,
                    kVTCompressionPropertyKey_ProfileLevel,
                    Some(kVTProfileLevel_HEVC_Main_AutoLevel.as_ref()),
                );
            }
            set_i32(
                &session,
                kVTCompressionPropertyKey_AverageBitRate,
                (kbps as i32).saturating_mul(1000),
            );
            set_i32(&session, kVTCompressionPropertyKey_ExpectedFrameRate, fps as i32);
            set_i32(
                &session,
                kVTCompressionPropertyKey_MaxKeyFrameInterval,
                fps as i32 * 2,
            );
            let _ = VTSessionSetProperty(
                &session,
                kVTCompressionPropertyKey_ColorPrimaries,
                Some(kCVImageBufferColorPrimaries_ITU_R_709_2.as_ref()),
            );
            let _ = VTSessionSetProperty(
                &session,
                kVTCompressionPropertyKey_TransferFunction,
                Some(kCVImageBufferTransferFunction_ITU_R_709_2.as_ref()),
            );
            let _ = VTSessionSetProperty(
                &session,
                kVTCompressionPropertyKey_YCbCrMatrix,
                Some(kCVImageBufferYCbCrMatrix_ITU_R_709_2.as_ref()),
            );
        }
        Ok(Self { session, ctx, frames })
    }

    fn encode(
        &mut self,
        image: &CVImageBuffer,
        pts: CMTime,
        duration: CMTime,
        force_keyframe: bool,
    ) -> Result<(), String> {
        let properties = force_keyframe.then(|| {
            let key: &CFType = unsafe { kVTEncodeFrameOptionKey_ForceKeyFrame };
            let value: &CFType = CFBoolean::new(true).as_ref();
            CFDictionary::from_slices(&[key], &[value])
        });
        let frame_properties = properties.as_ref().map(|d| d.as_ref());
        let status = unsafe {
            self.session.encode_frame(
                image,
                pts,
                duration,
                frame_properties,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        if status != 0 {
            return Err(format!("VideoToolbox 编码失败（OSStatus {status}）"));
        }
        Ok(())
    }
}

impl Drop for VtEncoder {
    fn drop(&mut self) {
        // After invalidate() VideoToolbox makes no further callbacks, so the context can go.
        unsafe {
            self.session.invalidate();
            drop(Box::from_raw(self.ctx));
        }
    }
}

unsafe fn set_bool(session: &VTCompressionSession, key: &CFString, value: bool) {
    VTSessionSetProperty(session, key, Some(CFBoolean::new(value).as_ref()));
}

unsafe fn set_i32(session: &VTCompressionSession, key: &CFString, value: i32) {
    if let Some(number) = CFNumber::new(None, CFNumberType::SInt32Type, (&value as *const i32).cast()) {
        VTSessionSetProperty(session, key, Some(&*number));
    }
}

/// VideoToolbox output callback: runs on VideoToolbox's own thread.
unsafe extern "C-unwind" fn vt_encode_callback(
    refcon: *mut c_void,
    _source_frame_refcon: *mut c_void,
    status: i32,
    _info_flags: VTEncodeInfoFlags,
    sample_buffer: *mut CMSampleBuffer,
) {
    if refcon.is_null() || status != 0 || sample_buffer.is_null() {
        return;
    }
    let ctx = unsafe { &mut *refcon.cast::<EncoderCtx>() };
    let sample = unsafe { &*sample_buffer };
    let frame_id = ctx.next_frame_id;
    ctx.next_frame_id = ctx.next_frame_id.wrapping_add(1);
    if let Some(frame) = unsafe { annex_b_frame(sample, frame_id, ctx.codec) } {
        let _ = ctx.tx.send(frame);
    }
}

/// Turns one compressed AVCC sample into an Annex-B frame, with the parameter sets in front of
/// every keyframe so a decoder can start on it.
unsafe fn annex_b_frame(
    sample: &CMSampleBuffer,
    frame_id: u32,
    codec: VideoCodec,
) -> Option<EncodedFrame> {
    let block = sample.data_buffer()?;
    let mut data_ptr: *mut c_char = ptr::null_mut();
    let mut length = 0usize;
    let mut total = 0usize;
    if block.data_pointer(0, &mut length, &mut total, &mut data_ptr) != 0
        || data_ptr.is_null()
        || length == 0
    {
        return None;
    }
    let avcc = unsafe { std::slice::from_raw_parts(data_ptr.cast::<u8>(), length) };
    // Taken from the bitstream itself: VideoToolbox marks sync samples by the IRAP NAL type.
    let is_keyframe = avcc_is_keyframe(avcc, codec);

    let mut out = BytesMut::with_capacity(avcc.len() + 256);
    if is_keyframe
        && let Some(description) = sample.format_description()
    {
        let sets = match codec {
            VideoCodec::Hevc => unsafe { hevc_parameter_sets(&description) },
            _ => unsafe { h264_parameter_sets(&description) },
        };
        for set in sets {
            out.put_slice(&[0, 0, 0, 1]);
            out.put_slice(&set);
        }
    }
    if !avcc_to_annex_b(avcc, &mut out) {
        return None;
    }
    Some(EncodedFrame {
        substream_id: 0,
        frame_id,
        is_keyframe,
        is_intra_refresh: false,
        host_encode_us: 1,
        format_tag: format_tag(codec, ChromaFormat::Yuv420),
        bitstream: out.freeze(),
    })
}

/// Copies the SPS / PPS out of a format description.
unsafe fn h264_parameter_sets(description: &CMFormatDescription) -> Vec<Vec<u8>> {
    let mut sets = Vec::new();
    let mut count = 0usize;
    if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        description,
        0,
        ptr::null_mut(),
        ptr::null_mut(),
        &mut count,
        ptr::null_mut(),
    ) != 0
    {
        return sets;
    }
    for index in 0..count {
        let mut data: *const u8 = ptr::null();
        let mut size = 0usize;
        let mut total = 0usize;
        let mut header_length: c_int = 0;
        if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
            description,
            index,
            &mut data,
            &mut size,
            &mut total,
            &mut header_length,
        ) == 0
            && !data.is_null()
            && size > 0
        {
            sets.push(unsafe { std::slice::from_raw_parts(data, size) }.to_vec());
        }
    }
    sets
}

/// Copies the VPS / SPS / PPS out of a format description.
unsafe fn hevc_parameter_sets(description: &CMFormatDescription) -> Vec<Vec<u8>> {
    let mut sets = Vec::new();
    let mut count = 0usize;
    if CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
        description,
        0,
        ptr::null_mut(),
        ptr::null_mut(),
        &mut count,
        ptr::null_mut(),
    ) != 0
    {
        return sets;
    }
    for index in 0..count {
        let mut data: *const u8 = ptr::null();
        let mut size = 0usize;
        let mut total = 0usize;
        let mut header_length: c_int = 0;
        if CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
            description,
            index,
            &mut data,
            &mut size,
            &mut total,
            &mut header_length,
        ) == 0
            && !data.is_null()
            && size > 0
        {
            sets.push(unsafe { std::slice::from_raw_parts(data, size) }.to_vec());
        }
    }
    sets
}

// ---------------------------------------------------------------------------------------------
// Backend
// ---------------------------------------------------------------------------------------------

/// Asks ScreenCaptureKit for the shareable displays; blocks until the completion handler runs.
fn shareable_content() -> Result<Retained<SCShareableContent>, String> {
    let (tx, rx) = std_mpsc::channel();
    let handler = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        let result = if content.is_null() {
            let reason = if error.is_null() {
                "未知错误".to_string()
            } else {
                unsafe { (*error).to_string() }
            };
            Err(format!("无法获取屏幕内容（需要在系统设置里授予“屏幕录制”权限）：{reason}"))
        } else {
            unsafe { Retained::retain(content) }.ok_or_else(|| "屏幕内容为空".to_string())
        };
        let _ = tx.send(result);
    });
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            false,
            true,
            &handler,
        );
    }
    rx.recv_timeout(Duration::from_secs(10))
        .map_err(|_| "获取屏幕内容超时".to_string())?
}

impl MacBackend {
    pub fn new() -> Result<Self, String> {
        let content = shareable_content()?;
        let sc_displays = unsafe { content.displays() };
        let main = CGMainDisplayID();
        let mut displays = Vec::new();
        for index in 0..sc_displays.count() {
            let sc_display = sc_displays.objectAtIndex(index);
            let id = unsafe { sc_display.displayID() };
            let bounds = CGDisplayBounds(id);
            let (raw_w, raw_h, refresh_hz) = match CGDisplayCopyDisplayMode(id) {
                Some(mode) => {
                    let pw = CGDisplayMode::pixel_width(Some(&mode)) as u32;
                    let ph = CGDisplayMode::pixel_height(Some(&mode)) as u32;
                    let hz = CGDisplayMode::refresh_rate(Some(&mode)).round() as u16;
                    (
                        if pw >= 16 { pw } else { CGDisplayPixelsWide(id) as u32 },
                        if ph >= 16 { ph } else { CGDisplayPixelsHigh(id) as u32 },
                        if hz >= 30 { hz } else { 60 },
                    )
                }
                None => (CGDisplayPixelsWide(id) as u32, CGDisplayPixelsHigh(id) as u32, 60),
            };
            // HEVC / H.264 4:2:0 needs even dimensions.
            let width = raw_w & !1;
            let height = raw_h & !1;
            if width < 16 || height < 16 {
                continue;
            }
            let scale_percent = ((width as f64 / bounds.size.width.max(1.0)) * 100.0)
                .round()
                .clamp(50.0, 400.0) as u16;
            displays.push(DisplayInfo {
                id,
                bounds,
                width,
                height,
                refresh_hz,
                scale_percent,
                sc_display,
            });
        }
        if displays.is_empty() {
            return Err("没有可捕获的显示器".into());
        }

        let topology = DisplayTopology {
            displays: displays
                .iter()
                .map(|d| DisplayDescriptor {
                    display_id: d.id,
                    name: format!("显示器 {}", d.id),
                    gpu_adapter_name: "Apple VideoToolbox".into(),
                    is_primary: d.id == main,
                    is_virtual_idd: false,
                    is_seamless_sandbox: false,
                    desktop_x: d.bounds.origin.x.round() as i32,
                    desktop_y: d.bounds.origin.y.round() as i32,
                    width: d.width,
                    height: d.height,
                    refresh_hz: d.refresh_hz,
                    dpi_scale_percent: d.scale_percent,
                    hdr_enabled: false,
                })
                .collect(),
            privacy_blank_screen: false,
        };
        let last_point = displays
            .iter()
            .find(|d| d.id == main)
            .or_else(|| displays.first())
            .map(|d| d.bounds.origin)
            .unwrap_or(CGPoint::ZERO);
        info!(displays = displays.len(), "host backend: ScreenCaptureKit + VideoToolbox");
        Ok(Self {
            displays,
            topology,
            tracks: BTreeMap::new(),
            injected: 0,
            last_point,
            modifiers: Modifiers::default(),
        })
    }

    fn point_for(&self, surface_id: u64, norm_x: f32, norm_y: f32) -> CGPoint {
        let display = self
            .displays
            .iter()
            .find(|d| d.id as u64 == surface_id)
            .or_else(|| self.displays.iter().find(|d| d.id == CGMainDisplayID()))
            .or_else(|| self.displays.first());
        let Some(display) = display else {
            return CGPoint::ZERO;
        };
        let nx = f64::from(norm_x.clamp(0.0, 1.0));
        let ny = f64::from(norm_y.clamp(0.0, 1.0));
        CGPoint::new(
            display.bounds.origin.x + nx * display.bounds.size.width,
            display.bounds.origin.y + ny * display.bounds.size.height,
        )
    }

    fn post_mouse(&self, event_type: CGEventType, button: CGMouseButton) {
        if let Some(event) = CGEvent::new_mouse_event(None, event_type, self.last_point, button) {
            CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
        }
    }

    fn key(&mut self, vk_code: u16, pressed: bool) {
        let Some((keycode, modifier)) = mac_keycode(vk_code) else {
            return;
        };
        match modifier {
            ModifierKey::Shift => self.modifiers.shift = pressed,
            ModifierKey::Control => self.modifiers.control = pressed,
            ModifierKey::Alternate => self.modifiers.alternate = pressed,
            ModifierKey::Command => self.modifiers.command = pressed,
            ModifierKey::Plain => {}
        }
        if let Some(event) = CGEvent::new_keyboard_event(None, keycode, pressed) {
            CGEvent::set_flags(Some(&event), self.modifiers.flags());
            CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
        }
    }

    fn type_text(&self, text: &str) {
        // One key-down / key-up pair carrying the whole text as its Unicode string.
        let utf16: Vec<u16> = text.encode_utf16().collect();
        if utf16.is_empty() {
            return;
        }
        for key_down in [true, false] {
            if let Some(event) = CGEvent::new_keyboard_event(None, 0, key_down) {
                unsafe {
                    CGEvent::keyboard_set_unicode_string(
                        Some(&event),
                        utf16.len() as _,
                        utf16.as_ptr(),
                    );
                }
                CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
            }
        }
    }
}

impl HostBackend for MacBackend {
    fn name(&self) -> String {
        "Apple VideoToolbox（硬件编码）".into()
    }

    fn topology(&self) -> DisplayTopology {
        self.topology.clone()
    }

    fn configure_track(
        &mut self,
        display_id: u32,
        caps: ClientCaps,
        quality: EncodeQualityMode,
        target_fps: u16,
        max_bitrate_kbps: u32,
    ) -> Result<TrackProfile, String> {
        let info = self
            .displays
            .iter()
            .find(|d| d.id == display_id)
            .ok_or_else(|| format!("没有显示器 {display_id}"))?;
        let fps = target_fps.clamp(15, 120);
        // A client that cannot decode native 4:4:4 gets H.264 4:2:0: a Windows client without
        // ffmpeg has no HEVC decoder unless a store extension is installed.
        let codec = if caps.supports_hevc_444_hw
            || caps.supports_av1_444_hw
            || caps.supports_dual_nv12_shader
        {
            VideoCodec::Hevc
        } else {
            VideoCodec::H264
        };
        let encoder = VtEncoder::new(info.width, info.height, fps, max_bitrate_kbps, codec)?;

        let latest: LatestFrame = Arc::new(StdMutex::new(None));
        let error: ErrorSlot = Arc::new(StdMutex::new(None));
        let output = StreamOutput::new(Arc::clone(&latest), Arc::clone(&error));
        let filter = unsafe {
            SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                &info.sc_display,
                &NSArray::from_slice(&[] as &[&SCWindow]),
            )
        };
        let config = unsafe { SCStreamConfiguration::new() };
        unsafe {
            config.setWidth(info.width as usize);
            config.setHeight(info.height as usize);
            config.setPixelFormat(kCVPixelFormatType_32BGRA);
            config.setMinimumFrameInterval(CMTime::new(1, fps as i32));
            config.setQueueDepth(3);
            config.setShowsCursor(true);
        }
        let queue = DispatchQueue::new("com.prismadesk.capture", DispatchQueueAttr::SERIAL);
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &config,
                Some(ProtocolObject::from_ref(&*output)),
            )
        };
        unsafe {
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*output),
                    SCStreamOutputType::Screen,
                    Some(&queue),
                )
                .map_err(|err| format!("添加屏幕输出失败：{err}"))?;
        }
        let start_error: ErrorSlot = Arc::new(StdMutex::new(None));
        {
            let slot = Arc::clone(&start_error);
            let started = RcBlock::new(move |err: *mut NSError| {
                if !err.is_null()
                    && let Ok(mut slot) = slot.lock()
                {
                    *slot = Some(unsafe { (*err).to_string() });
                }
            });
            unsafe { stream.startCaptureWithCompletionHandler(Some(&started)) };
        }
        // The completion handler runs asynchronously; give a start failure time to arrive.
        std::thread::sleep(Duration::from_millis(150));
        if let Some(err) = start_error.lock().ok().and_then(|mut slot| slot.take()) {
            return Err(format!("启动屏幕采集失败（需要在系统设置里授予“屏幕录制”权限）：{err}"));
        }

        let profile = TrackProfile {
            codec,
            chroma: ChromaFormat::Yuv420,
            bit_depth: ColorBitDepth::Bit8Sdr,
            quality_mode: quality,
            width: info.width,
            height: info.height,
            target_fps: fps,
            max_bitrate_kbps,
            intra_refresh: false,
        };
        self.tracks.insert(
            display_id,
            Track {
                stream,
                _output: output,
                latest,
                error,
                encoder,
                fps,
                next_pts: 0,
                force_keyframe: true,
            },
        );
        Ok(profile)
    }

    fn close_track(&mut self, display_id: u32) {
        if let Some(track) = self.tracks.remove(&display_id) {
            unsafe { track.stream.stopCaptureWithCompletionHandler(None) };
            drop(track);
        }
    }

    fn capture_and_encode(
        &mut self,
        display_id: u32,
        _timeout_ms: u32,
    ) -> Result<Vec<EncodedFrame>, String> {
        let track = self
            .tracks
            .get_mut(&display_id)
            .ok_or_else(|| format!("显示器 {display_id} 没有编码器"))?;
        if let Some(err) = track.error.lock().ok().and_then(|mut slot| slot.take()) {
            return Err(format!("屏幕采集已停止：{err}"));
        }
        let Some(image) = track.latest.lock().ok().and_then(|mut latest| latest.take()) else {
            return Ok(Vec::new());
        };
        let pts = unsafe { CMTime::new(track.next_pts, track.fps as i32) };
        let duration = unsafe { CMTime::new(1, track.fps as i32) };
        track.next_pts += 1;
        let force = std::mem::take(&mut track.force_keyframe);
        track.encoder.encode(&image, pts, duration, force)?;
        drop(image);

        // VideoToolbox delivers asynchronously; wait briefly for this frame's output.
        let mut frames = Vec::new();
        if let Ok(first) = track.encoder.frames.recv_timeout(Duration::from_millis(20)) {
            frames.push(first);
        }
        while let Ok(frame) = track.encoder.frames.try_recv() {
            frames.push(frame);
        }
        Ok(frames)
    }

    fn force_keyframe(&mut self, display_id: u32) {
        if let Some(track) = self.tracks.get_mut(&display_id) {
            track.force_keyframe = true;
        }
    }

    fn invalidate_reference(&mut self, display_id: u32, _damaged_frame_id: u32, _last_good_frame_id: u32) {
        // VideoToolbox has no reference invalidation; the next frame is sent as a keyframe.
        self.force_keyframe(display_id);
    }

    fn inject_input(&mut self, events: &[InputEvent]) -> Result<(), String> {
        for event in events {
            match event {
                InputEvent::MouseMoveAbsolute {
                    surface_id,
                    norm_x,
                    norm_y,
                } => {
                    self.last_point = self.point_for(*surface_id, *norm_x, *norm_y);
                    self.post_mouse(CGEventType::MouseMoved, CGMouseButton::Left);
                }
                InputEvent::MouseMoveRelative { dx, dy } => {
                    self.last_point = CGPoint::new(
                        self.last_point.x + f64::from(*dx),
                        self.last_point.y + f64::from(*dy),
                    );
                    self.post_mouse(CGEventType::MouseMoved, CGMouseButton::Left);
                }
                InputEvent::MouseButton { button, pressed, .. } => {
                    let (event_type, cg_button) = match (button, pressed) {
                        (MouseButton::Left, true) => (CGEventType::LeftMouseDown, CGMouseButton::Left),
                        (MouseButton::Left, false) => (CGEventType::LeftMouseUp, CGMouseButton::Left),
                        (MouseButton::Right, true) => (CGEventType::RightMouseDown, CGMouseButton::Right),
                        (MouseButton::Right, false) => (CGEventType::RightMouseUp, CGMouseButton::Right),
                        (_, true) => (CGEventType::OtherMouseDown, CGMouseButton::Center),
                        (_, false) => (CGEventType::OtherMouseUp, CGMouseButton::Center),
                    };
                    self.post_mouse(event_type, cg_button);
                }
                InputEvent::MouseWheel {
                    delta_x,
                    delta_y,
                    is_pixel_precise,
                    ..
                } => {
                    let unit = if *is_pixel_precise {
                        CGScrollEventUnit::Pixel
                    } else {
                        CGScrollEventUnit::Line
                    };
                    if let Some(event) = CGEvent::new_scroll_wheel_event2(
                        None,
                        unit,
                        2,
                        delta_y.round() as i32,
                        delta_x.round() as i32,
                        0,
                    ) {
                        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
                    }
                }
                InputEvent::KeyboardKey {
                    vk_code, pressed, ..
                } => self.key(*vk_code, *pressed),
                InputEvent::UnicodeText { text } => self.type_text(text),
                InputEvent::TouchPoint { .. } | InputEvent::StylusPen { .. } => {
                    warn!("touch and stylus events are not injected on macOS");
                }
                InputEvent::ReleaseAllKeys => {}
            }
        }
        self.injected += events.len() as u64;
        Ok(())
    }

    fn injected_input_count(&self) -> u64 {
        self.injected
    }
}

enum ModifierKey {
    Plain,
    Shift,
    Control,
    Alternate,
    Command,
}

/// Windows virtual-key code -> macOS virtual key code (ANSI layout) and modifier role.
fn mac_keycode(vk: u16) -> Option<(CGKeyCode, ModifierKey)> {
    use ModifierKey::{Alternate, Command, Control, Plain, Shift};
    let (code, modifier) = match vk {
        0x41..=0x5A => {
            const LETTERS: [u16; 26] = [
                0, 11, 8, 2, 14, 3, 5, 4, 34, 38, 40, 37, 46, 45, 31, 35, 12, 15, 1, 17, 32, 9, 13,
                7, 16, 6,
            ];
            (LETTERS[(vk - 0x41) as usize], Plain)
        }
        0x30..=0x39 => {
            const DIGITS: [u16; 10] = [29, 18, 19, 20, 21, 23, 22, 26, 28, 25];
            (DIGITS[(vk - 0x30) as usize], Plain)
        }
        0x70..=0x7B => {
            const FUNCTION: [u16; 12] = [122, 120, 99, 118, 96, 97, 98, 100, 101, 109, 103, 111];
            (FUNCTION[(vk - 0x70) as usize], Plain)
        }
        0x0D => (36, Plain),  // Return
        0x09 => (48, Plain),  // Tab
        0x20 => (49, Plain),  // Space
        0x08 => (51, Plain),  // Delete (backspace)
        0x2E => (117, Plain), // Forward delete
        0x2D => (114, Plain), // Insert -> Help
        0x1B => (53, Plain),  // Escape
        0x25 => (123, Plain), // Left
        0x26 => (126, Plain), // Up
        0x27 => (124, Plain), // Right
        0x28 => (125, Plain), // Down
        0x24 => (115, Plain), // Home
        0x23 => (119, Plain), // End
        0x21 => (116, Plain), // Page Up
        0x22 => (121, Plain), // Page Down
        0x14 => (57, Plain),  // Caps Lock
        0xBD => (27, Plain),  // -
        0xBB => (24, Plain),  // =
        0xDB => (33, Plain),  // [
        0xDD => (30, Plain),  // ]
        0xDC => (42, Plain),  // backslash
        0xBA => (41, Plain),  // ;
        0xDE => (39, Plain),  // '
        0xC0 => (50, Plain),  // backtick
        0xBC => (43, Plain),  // ,
        0xBE => (47, Plain),  // .
        0xBF => (44, Plain),  // /
        0xA0 => (56, Shift),
        0xA1 => (60, Shift),
        0xA2 => (59, Control),
        0xA3 => (62, Control),
        0xA4 => (58, Alternate),
        0xA5 => (61, Alternate),
        0x5B => (55, Command),
        0x5C => (54, Command),
        _ => return None,
    };
    Some((code, modifier))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_virtual_keys_map_to_distinct_macos_key_codes() {
        let mut seen = std::collections::HashSet::new();
        for vk in (0x41..=0x5A).chain(0x30..=0x39).chain(0x70..=0x7B) {
            let (code, _) = mac_keycode(vk).expect("mapped");
            assert!(seen.insert(code), "key code {code} used twice for vk {vk:#x}");
        }
        assert_eq!(mac_keycode(0x41).unwrap().0, 0); // A
        assert_eq!(mac_keycode(0x5A).unwrap().0, 6); // Z
        assert_eq!(mac_keycode(0x30).unwrap().0, 29); // 0
        assert_eq!(mac_keycode(0x0D).unwrap().0, 36); // Return
        assert!(matches!(mac_keycode(0xA0).unwrap().1, ModifierKey::Shift));
        assert!(matches!(mac_keycode(0x5B).unwrap().1, ModifierKey::Command));
        assert!(mac_keycode(0x07).is_none());
    }
}
