//! macOS host backend: ScreenCaptureKit capture, VideoToolbox HEVC encoding and CoreGraphics
//! input injection.
//!
//! ScreenCaptureKit pushes the newest frame of a display into a one-slot mailbox from its own
//! dispatch queue; the media thread takes that frame and hands it to VideoToolbox, whose output
//! callback turns the AVCC sample into Annex-B and sends it back over a channel.
//!
//! Compiled only on macOS (`#[cfg(target_os = "macos")]` in `host::mod`). Each configured
//! `display_id` owns one `Track` with an `SCStream` and a `VtEncoder`. Output is always 8-bit SDR
//! 4:2:0 (`ChromaFormat::Yuv420`, `ColorBitDepth::Bit8Sdr`) and reports
//! `EncodeQualityMode::AdaptiveWan`. Legacy clients without a V2 4:2:0 advertisement are sent
//! HEVC only when they advertise native HEVC 4:4:4 hardware decode (`supports_hevc_444_hw`),
//! otherwise H.264. Clients with V2 4:2:0 capabilities are honoured by their explicit bits; a
//! client that declared H.264 4:2:0 undecodable without an HEVC alternative is rejected
//! (VideoToolbox has no AV1 encoder on this path).
//!
//! Entry point: `MacBackend::new`, created on the session's media thread through
//! `host::create_backend`. Screen capture requires the Screen Recording permission and input
//! injection posts `CGEvent`s at `CGEventTapLocation::HIDEventTap`, which requires the
//! Accessibility permission. Optional `HostBackend` capabilities (virtual displays, privacy mode,
//! clipboard, audio, power commands and display reconciliation) use the trait defaults; the cursor
//! is captured into the video frame because the stream enables `showsCursor`.

// Objective-C selectors keep their original names in the protocol implementations below.
#![allow(non_snake_case)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{c_char, c_int, c_void};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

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
    CGDirectDisplayID, CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayMode,
    CGDisplayPixelsHigh, CGDisplayPixelsWide, CGError, CGEvent, CGEventField, CGEventFlags,
    CGEventSource, CGEventSourceStateID, CGEventTapLocation, CGEventType, CGGetActiveDisplayList,
    CGKeyCode, CGMainDisplayID, CGMouseButton, CGScrollEventUnit,
};
use objc2_core_media::{
    CMFormatDescription, CMSampleBuffer, CMTime,
    CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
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
    SCContentFilter, SCDisplay, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamDelegate, SCStreamOutput, SCStreamOutputType, SCWindow,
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

use super::backend::{
    CaptureLifecycle, CaptureStartOutcome, ClientCaps, EncodedFrame, ForcedKeyframeTracker,
    HostBackend, MAX_FORCED_KEYFRAME_SUBMISSIONS, TrackProfile, VideoCaptureError,
    classify_start_wait, format_tag, is_terminal_capture_error, replacement_next_frame_id,
};
use crate::annexb::{avcc_is_keyframe, avcc_to_annex_b};

/// Shared one-slot mailbox between the ScreenCaptureKit output callback and the media thread;
/// holds the newest captured pixel buffer.
type LatestFrame = Arc<StdMutex<Option<CFRetained<CVImageBuffer>>>>;
/// Maximum time `configure_track` waits for ScreenCaptureKit's start completion signal before
/// marking the stream timed out.
const START_CAPTURE_TIMEOUT: Duration = Duration::from_secs(5);
/// Shared lifecycle slot receiving start and stream-stopping `NSError` messages from
/// ScreenCaptureKit; media-thread polls read it without consuming the terminal error.
type ErrorSlot = Arc<StdMutex<CaptureLifecycle>>;

/// Static information about one shareable display, captured at backend creation.
struct DisplayInfo {
    /// CoreGraphics display id; also the wire `display_id` and track target id.
    id: CGDirectDisplayID,
    /// Position and size in global points; remote pointer coordinates are mapped through it.
    bounds: CGRect,
    /// Capture width in pixels, rounded down to an even number for 4:2:0 encoding.
    width: u32,
    /// Capture height in pixels, rounded down to an even number for 4:2:0 encoding.
    height: u32,
    /// Display refresh rate in hertz, defaulting to 60 when the mode reports under 30 Hz.
    refresh_hz: u16,
    /// Pixel width divided by point width times 100, clamped to `50..=400`.
    scale_percent: u16,
    /// ScreenCaptureKit display object used to build the content filter.
    sc_display: Retained<SCDisplay>,
}

/// One configured display: its ScreenCaptureKit stream, frame mailbox and VideoToolbox encoder.
struct Track {
    /// Running `SCStream` capturing the display.
    stream: Retained<SCStream>,
    /// Stream output and delegate object retained for the lifetime of the stream.
    _output: Retained<StreamOutput>,
    /// Mailbox written by the capture queue and drained by the media thread.
    latest: LatestFrame,
    /// Stream lifecycle slot checked on each capture call; a recorded stop error is terminal.
    error: ErrorSlot,
    /// VideoToolbox encoder producing Annex-B frames for this track.
    encoder: VtEncoder,
    /// Frame rate in frames per second used for `CMTime` timestamps.
    fps: u16,
    /// Next presentation timestamp value in frame units (1/`fps` seconds).
    next_pts: i64,
    /// Forced-keyframe request state: armed by `force_keyframe` / `invalidate_reference`,
    /// confirmed only by a real keyframe output, and retried a bounded number of times while a
    /// forced submission is in flight.
    keyframe: ForcedKeyframeTracker,
    /// Most recent image submitted to the encoder, replayed when a keyframe request is pending
    /// and the capture callback has not delivered a new frame yet.
    last_image: Option<CFRetained<CVImageBuffer>>,
    /// Encoder output harvested on a poll whose encode then failed; carried to the next poll so
    /// an already confirmed IDR is not lost.
    ready_frames: Vec<EncodedFrame>,
}

/// Tracked macOS modifier-key state reconstructed from Windows virtual-key events.
#[derive(Default)]
struct Modifiers {
    /// Whether a Shift key (VK `0xA0` / `0xA1`) is currently held.
    shift: bool,
    /// Whether a Control key (VK `0xA2` / `0xA3`) is currently held.
    control: bool,
    /// Whether an Option key (VK `0xA4` / `0xA5`) is currently held.
    alternate: bool,
    /// Whether a Command key (VK `0x5B` / `0x5C`) is currently held.
    command: bool,
}

impl Modifiers {
    /// Converts the tracked modifier state into the `CGEventFlags` attached to injected keyboard
    /// events.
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

/// Requested and actual quality report recorded for one macOS 4:2:0 track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MacQualityReport {
    /// Quality tier requested by the controller.
    pub requested: EncodeQualityMode,
    /// Quality tier reported to the peer.
    pub actual: EncodeQualityMode,
    /// Why the reported tier differs from the request, if it does.
    pub degradation_reason: Option<&'static str>,
}

/// Picks the codec for a macOS 4:2:0 track from the peer capabilities.
///
/// Legacy clients (no V2 `supports_420` advertisement) infer HEVC only from
/// `supports_hevc_444_hw`; AV1 4:4:4 or the Dual-NV12 shader alone never imply HEVC decoding.
/// V2 clients use their explicit per-codec bits and the H.264 4:2:0 choice is checked against
/// that declaration so an H.264-undecodable client is rejected explicitly.
fn select_420_codec(caps: &ClientCaps) -> Result<VideoCodec, String> {
    match caps.supports_420 {
        Some(declared) => {
            if declared.hevc {
                Ok(VideoCodec::Hevc)
            } else if declared.h264 {
                Ok(VideoCodec::H264)
            } else {
                Err(format!(
                    "client declared H.264 4:2:0 undecodable and VideoToolbox has no common 4:2:0 codec: {declared:?}"
                ))
            }
        }
        None if caps.supports_hevc_444_hw => Ok(VideoCodec::Hevc),
        None => Ok(VideoCodec::H264),
    }
}

/// Builds the recorded quality report for one macOS 4:2:0 track.
///
/// VideoToolbox output on this path is always 8-bit 4:2:0, so the reported tier is unified to
/// `AdaptiveWan`; the original request and any downgrade reason are recorded separately.
fn mac_quality_report(requested: EncodeQualityMode) -> MacQualityReport {
    let actual = EncodeQualityMode::AdaptiveWan;
    let degradation_reason = (actual != requested).then_some(
        "macOS VideoToolbox encodes 8-bit 4:2:0; reporting the adaptive tier for a non-adaptive quality request",
    );
    MacQualityReport {
        requested,
        actual,
        degradation_reason,
    }
}

/// Double-click / multi-click time window matching macOS defaults.
const MAC_MULTI_CLICK_INTERVAL: Duration = Duration::from_millis(500);
/// Maximum pointer drift in global points still recognized as a multi-click sequence.
const MAC_MULTI_CLICK_MAX_DELTA_PT: f64 = 4.0;

/// Per-button active hold state carried across `MouseDown -> MouseDragged -> MouseUp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HeldMouseButton {
    /// Non-zero `kCGMouseEventNumber` pairing down, drag and up events for AppKit/WindowServer.
    event_number: i64,
    /// `kCGMouseEventClickState` (1 = single, 2 = double, 3 = triple...) active during this hold.
    click_state: i64,
}

/// Last mouse press recorded for multi-click detection.
#[derive(Debug, Clone, Copy)]
struct LastClick {
    button: MouseButton,
    at: Instant,
    point: CGPoint,
    click_state: i64,
}

/// Pure, testable description of one macOS CoreGraphics mouse event ready for posting.
#[derive(Debug, Clone, Copy, PartialEq)]
struct PreparedMouseEvent {
    event_type: CGEventType,
    button: CGMouseButton,
    button_number: i64,
    point: CGPoint,
    event_number: i64,
    click_state: i64,
    delta_x: i64,
    delta_y: i64,
    flags: CGEventFlags,
}

/// Thread-safe CoreGraphics input state shared between `MacBackend::inject_input` and its
/// off-lock [`HostBackend::input_fast_path`] handle.
struct MacInputInjector {
    /// Display `(id, global_bounds)` table for mapping normalized surface coordinates to points.
    display_bounds: Vec<(u32, CGRect)>,
    /// When `true`, `point_for` reads live `CGDisplayBounds(id)` so primary/layout swaps align
    /// immediately before the debounced topology poll completes.
    use_live_cg_bounds: bool,
    /// Number of input events injected so far.
    injected: u64,
    /// Last pointer position in global points, updated by mouse-move events and used for button
    /// events.
    last_point: CGPoint,
    /// Tracked modifier-key state applied as event flags to keyboard, mouse and wheel events.
    modifiers: Modifiers,
    /// Active button holds indexed by `[Left, Right, Middle, Back, Forward]`.
    held_buttons: [Option<HeldMouseButton>; 5],
    /// Monotonically increasing non-zero sequence assigned to `kCGMouseEventNumber`.
    next_event_number: i64,
    /// Last press timestamp/location used to compute `kCGMouseEventClickState`.
    last_click: Option<LastClick>,
    /// Windows virtual keys currently held down, released by `ReleaseAllKeys`.
    pressed_keys: BTreeSet<u16>,
}

/// Reuses a per-thread `CGEventSource` so synthesized mouse and keyboard sequences share coherent
/// CoreGraphics session state without sharing non-`Send` CF handles across threads.
fn with_event_source<R>(f: impl FnOnce(Option<&CGEventSource>) -> R) -> R {
    thread_local! {
        static SOURCE: Option<CFRetained<CGEventSource>> =
            CGEventSource::new(CGEventSourceStateID::CombinedSessionState)
                .or_else(|| CGEventSource::new(CGEventSourceStateID::HIDSystemState));
    }
    SOURCE.with(|src| f(src.as_deref()))
}

fn mouse_button_slot(button: MouseButton) -> usize {
    match button {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        MouseButton::Back => 3,
        MouseButton::Forward => 4,
    }
}

fn mouse_button_from_slot(slot: usize) -> MouseButton {
    match slot {
        0 => MouseButton::Left,
        1 => MouseButton::Right,
        2 => MouseButton::Middle,
        3 => MouseButton::Back,
        _ => MouseButton::Forward,
    }
}

fn cg_mouse_button_info(button: MouseButton) -> (CGMouseButton, i64) {
    match button {
        MouseButton::Left => (CGMouseButton::Left, 0),
        MouseButton::Right => (CGMouseButton::Right, 1),
        MouseButton::Middle => (CGMouseButton::Center, 2),
        MouseButton::Back => (CGMouseButton(3), 3),
        MouseButton::Forward => (CGMouseButton(4), 4),
    }
}

fn post_prepared_mouse_event(ev: PreparedMouseEvent) {
    with_event_source(|source| {
        if let Some(event) = CGEvent::new_mouse_event(source, ev.event_type, ev.point, ev.button) {
            CGEvent::set_flags(Some(&event), ev.flags);
            if ev.event_number != 0 {
                CGEvent::set_integer_value_field(
                    Some(&event),
                    CGEventField::MouseEventNumber,
                    ev.event_number,
                );
            }
            if ev.click_state != 0 {
                CGEvent::set_integer_value_field(
                    Some(&event),
                    CGEventField::MouseEventClickState,
                    ev.click_state,
                );
            }
            if ev.button_number >= 2 {
                CGEvent::set_integer_value_field(
                    Some(&event),
                    CGEventField::MouseEventButtonNumber,
                    ev.button_number,
                );
            }
            if ev.delta_x != 0 {
                CGEvent::set_integer_value_field(
                    Some(&event),
                    CGEventField::MouseEventDeltaX,
                    ev.delta_x,
                );
            }
            if ev.delta_y != 0 {
                CGEvent::set_integer_value_field(
                    Some(&event),
                    CGEventField::MouseEventDeltaY,
                    ev.delta_y,
                );
            }
            CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
        }
    });
}

impl MacInputInjector {
    fn new(display_bounds: Vec<(u32, CGRect)>, last_point: CGPoint) -> Self {
        Self {
            display_bounds,
            use_live_cg_bounds: false,
            injected: 0,
            last_point,
            modifiers: Modifiers::default(),
            held_buttons: [None; 5],
            next_event_number: 1,
            last_click: None,
            pressed_keys: BTreeSet::new(),
        }
    }

    fn new_live(display_bounds: Vec<(u32, CGRect)>, last_point: CGPoint) -> Self {
        let mut inj = Self::new(display_bounds, last_point);
        inj.use_live_cg_bounds = true;
        inj
    }

    fn update_display_bounds(&mut self, display_bounds: Vec<(u32, CGRect)>) {
        self.display_bounds = display_bounds;
    }

    fn alloc_event_number(&mut self) -> i64 {
        let num = self.next_event_number;
        self.next_event_number = self.next_event_number.wrapping_add(1);
        if self.next_event_number <= 0 {
            self.next_event_number = 1;
        }
        num
    }

    /// Maps normalized coordinates (`0.0..=1.0`) on the display identified by `surface_id` to a
    /// global point within that display's bounds (`[origin, origin + size - 1]`). Returns `None`
    /// when `surface_id` does not match any known display so input is never redirected elsewhere.
    fn point_for(&self, surface_id: u64, norm_x: f32, norm_y: f32) -> Option<CGPoint> {
        let (id, cached_bounds) = self
            .display_bounds
            .iter()
            .find(|(id, _)| u64::from(*id) == surface_id)?;
        let bounds = if self.use_live_cg_bounds {
            let live = CGDisplayBounds(*id);
            if live.size.width >= 1.0 && live.size.height >= 1.0 {
                live
            } else {
                *cached_bounds
            }
        } else {
            *cached_bounds
        };
        let nx = f64::from(norm_x.clamp(0.0, 1.0));
        let ny = f64::from(norm_y.clamp(0.0, 1.0));
        let span_x = (bounds.size.width - 1.0).max(0.0);
        let span_y = (bounds.size.height - 1.0).max(0.0);
        Some(CGPoint::new(
            bounds.origin.x + nx * span_x,
            bounds.origin.y + ny * span_y,
        ))
    }

    /// Returns the highest-priority currently held button (`Left -> Right -> Middle -> Back ->
    /// Forward`) and its active hold metadata.
    fn primary_held_button(&self) -> Option<(MouseButton, HeldMouseButton)> {
        for (slot, hold) in self.held_buttons.iter().enumerate() {
            if let Some(hold) = *hold {
                return Some((mouse_button_from_slot(slot), hold));
            }
        }
        None
    }

    /// Builds the `MouseMoved` or `*MouseDragged` event for a move to `self.last_point` carrying
    /// `(delta_x, delta_y)`, matching `event_number`, `click_state`, `button_number` and active
    /// modifier flags.
    fn prepare_move_at_last_point(&self, delta_x: i64, delta_y: i64) -> PreparedMouseEvent {
        let flags = self.modifiers.flags();
        if let Some((button, hold)) = self.primary_held_button() {
            let (cg_button, button_number) = cg_mouse_button_info(button);
            let event_type = match button {
                MouseButton::Left => CGEventType::LeftMouseDragged,
                MouseButton::Right => CGEventType::RightMouseDragged,
                MouseButton::Middle | MouseButton::Back | MouseButton::Forward => {
                    CGEventType::OtherMouseDragged
                }
            };
            PreparedMouseEvent {
                event_type,
                button: cg_button,
                button_number,
                point: self.last_point,
                event_number: hold.event_number,
                click_state: hold.click_state,
                delta_x,
                delta_y,
                flags,
            }
        } else {
            PreparedMouseEvent {
                event_type: CGEventType::MouseMoved,
                button: CGMouseButton::Left,
                button_number: 0,
                point: self.last_point,
                event_number: 0,
                click_state: 0,
                delta_x,
                delta_y,
                flags,
            }
        }
    }

    fn prepare_move_abs(
        &mut self,
        surface_id: u64,
        norm_x: f32,
        norm_y: f32,
    ) -> Option<PreparedMouseEvent> {
        let pt = self.point_for(surface_id, norm_x, norm_y)?;
        let delta_x = (pt.x - self.last_point.x).round() as i64;
        let delta_y = (pt.y - self.last_point.y).round() as i64;
        self.last_point = pt;
        Some(self.prepare_move_at_last_point(delta_x, delta_y))
    }

    fn prepare_move_rel(&mut self, dx: i32, dy: i32) -> PreparedMouseEvent {
        self.last_point = CGPoint::new(
            self.last_point.x + f64::from(dx),
            self.last_point.y + f64::from(dy),
        );
        self.prepare_move_at_last_point(i64::from(dx), i64::from(dy))
    }

    fn prepare_button(
        &mut self,
        button: MouseButton,
        pressed: bool,
        now: Instant,
    ) -> PreparedMouseEvent {
        let slot = mouse_button_slot(button);
        let (cg_button, button_number) = cg_mouse_button_info(button);
        let event_type = match (button, pressed) {
            (MouseButton::Left, true) => CGEventType::LeftMouseDown,
            (MouseButton::Left, false) => CGEventType::LeftMouseUp,
            (MouseButton::Right, true) => CGEventType::RightMouseDown,
            (MouseButton::Right, false) => CGEventType::RightMouseUp,
            (_, true) => CGEventType::OtherMouseDown,
            (_, false) => CGEventType::OtherMouseUp,
        };
        let (event_number, click_state) = if pressed {
            let click_state = match self.last_click {
                Some(prev)
                    if prev.button == button
                        && now.saturating_duration_since(prev.at) <= MAC_MULTI_CLICK_INTERVAL
                        && (self.last_point.x - prev.point.x)
                            .abs()
                            .max((self.last_point.y - prev.point.y).abs())
                            <= MAC_MULTI_CLICK_MAX_DELTA_PT =>
                {
                    prev.click_state.saturating_add(1)
                }
                _ => 1,
            };
            let event_number = self.alloc_event_number();
            self.last_click = Some(LastClick {
                button,
                at: now,
                point: self.last_point,
                click_state,
            });
            self.held_buttons[slot] = Some(HeldMouseButton {
                event_number,
                click_state,
            });
            (event_number, click_state)
        } else {
            let hold = self.held_buttons[slot].take();
            match hold {
                Some(hold) => (hold.event_number, hold.click_state),
                None => (self.alloc_event_number(), 1),
            }
        };
        PreparedMouseEvent {
            event_type,
            button: cg_button,
            button_number,
            point: self.last_point,
            event_number,
            click_state,
            delta_x: 0,
            delta_y: 0,
            flags: self.modifiers.flags(),
        }
    }

    fn prepare_release_all_mouse_buttons(&mut self) -> Vec<PreparedMouseEvent> {
        let mut out = Vec::new();
        for slot in 0..self.held_buttons.len() {
            let Some(hold) = self.held_buttons[slot].take() else {
                continue;
            };
            let button = mouse_button_from_slot(slot);
            let (cg_button, button_number) = cg_mouse_button_info(button);
            let event_type = match button {
                MouseButton::Left => CGEventType::LeftMouseUp,
                MouseButton::Right => CGEventType::RightMouseUp,
                MouseButton::Middle | MouseButton::Back | MouseButton::Forward => {
                    CGEventType::OtherMouseUp
                }
            };
            out.push(PreparedMouseEvent {
                event_type,
                button: cg_button,
                button_number,
                point: self.last_point,
                event_number: hold.event_number,
                click_state: hold.click_state,
                delta_x: 0,
                delta_y: 0,
                flags: self.modifiers.flags(),
            });
        }
        out
    }

    /// Injects one keyboard event for a Windows virtual-key code, updating the tracked modifier
    /// flags for modifier keys and attaching the current flags to the posted `CGEvent`. Unknown
    /// codes are ignored.
    fn key(&mut self, vk_code: u16, pressed: bool) {
        let Some((keycode, modifier)) = mac_keycode(vk_code) else {
            return;
        };
        if pressed {
            self.pressed_keys.insert(vk_code);
        } else {
            self.pressed_keys.remove(&vk_code);
        }
        match modifier {
            ModifierKey::Shift => self.modifiers.shift = pressed,
            ModifierKey::Control => self.modifiers.control = pressed,
            ModifierKey::Alternate => self.modifiers.alternate = pressed,
            ModifierKey::Command => self.modifiers.command = pressed,
            ModifierKey::Plain => {}
        }
        let flags = self.modifiers.flags();
        with_event_source(|source| {
            if let Some(event) = CGEvent::new_keyboard_event(source, keycode, pressed) {
                CGEvent::set_flags(Some(&event), flags);
                CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
            }
        });
    }

    /// Releases every tracked key and clears modifier flags so disconnects or view switches never
    /// leave Cmd/Shift/Ctrl or mouse buttons stuck down on the remote Mac.
    fn release_all_keys(&mut self) {
        let held: Vec<u16> = self.pressed_keys.iter().copied().rev().collect();
        for vk_code in held {
            self.key(vk_code, false);
        }
        self.pressed_keys.clear();
        self.modifiers = Modifiers::default();
        for ev in self.prepare_release_all_mouse_buttons() {
            post_prepared_mouse_event(ev);
        }
    }

    /// Injects `text` as key-down / key-up pairs carrying UTF-16 chunks of at most 20 code units
    /// (macOS truncates longer `CGEventKeyboardSetUnicodeString` strings). Character boundaries
    /// are preserved so surrogate pairs are never split across events; empty text is ignored.
    fn type_text(&self, text: &str) {
        const MAX_UNITS: usize = 20;
        let mut chunk: Vec<u16> = Vec::with_capacity(MAX_UNITS);
        for ch in text.chars() {
            let mut buf = [0u16; 2];
            let units = ch.encode_utf16(&mut buf);
            if !chunk.is_empty() && chunk.len() + units.len() > MAX_UNITS {
                self.post_unicode_chunk(&chunk);
                chunk.clear();
            }
            chunk.extend_from_slice(units);
        }
        if !chunk.is_empty() {
            self.post_unicode_chunk(&chunk);
        }
    }

    /// Posts one key-down / key-up pair carrying a UTF-16 chunk of at most 20 code units.
    fn post_unicode_chunk(&self, utf16: &[u16]) {
        with_event_source(|source| {
            for key_down in [true, false] {
                if let Some(event) = CGEvent::new_keyboard_event(source, 0, key_down) {
                    // SAFETY: `event` is a live keyboard event and `utf16` is a valid slice of
                    // exactly `utf16.len()` UTF-16 code units for the duration of the call.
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
        });
    }

    fn inject_batch(&mut self, events: &[InputEvent]) {
        let now = Instant::now();
        for event in events {
            match event {
                InputEvent::MouseMoveAbsolute {
                    surface_id,
                    norm_x,
                    norm_y,
                } => {
                    if let Some(prepared) = self.prepare_move_abs(*surface_id, *norm_x, *norm_y) {
                        post_prepared_mouse_event(prepared);
                    }
                }
                InputEvent::MouseMoveRelative { dx, dy } => {
                    let prepared = self.prepare_move_rel(*dx, *dy);
                    post_prepared_mouse_event(prepared);
                }
                InputEvent::MouseButton {
                    button, pressed, ..
                } => {
                    let prepared = self.prepare_button(*button, *pressed, now);
                    post_prepared_mouse_event(prepared);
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
                    let flags = self.modifiers.flags();
                    with_event_source(|source| {
                        if let Some(event) = CGEvent::new_scroll_wheel_event2(
                            source,
                            unit,
                            2,
                            delta_y.round() as i32,
                            delta_x.round() as i32,
                            0,
                        ) {
                            CGEvent::set_flags(Some(&event), flags);
                            CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
                        }
                    });
                }
                InputEvent::KeyboardKey {
                    vk_code, pressed, ..
                } => self.key(*vk_code, *pressed),
                InputEvent::UnicodeText { text } => self.type_text(text),
                InputEvent::TouchPoint { .. } | InputEvent::StylusPen { .. } => {
                    warn!("touch and stylus events are not injected on macOS");
                }
                InputEvent::ReleaseAllKeys => self.release_all_keys(),
            }
        }
        self.injected += events.len() as u64;
    }

    fn injected_count(&self) -> u64 {
        self.injected
    }
}

/// macOS `HostBackend` implementation backed by ScreenCaptureKit and VideoToolbox.
pub struct MacBackend {
    /// Shareable displays discovered at construction; pointer coordinates resolve through it.
    displays: Vec<DisplayInfo>,
    /// Cached `DisplayTopology` returned by `HostBackend::topology`.
    topology: DisplayTopology,
    /// Active encoders keyed by `display_id` (one `SCStream` per display).
    tracks: BTreeMap<u32, Track>,
    /// Requested and actual quality tiers recorded by `display_id`.
    quality_reports: BTreeMap<u32, MacQualityReport>,
    /// Lock-independent CoreGraphics input injector shared with `input_fast_path()`.
    input: Arc<StdMutex<MacInputInjector>>,
}

// SAFETY: every method runs on the one media thread that owns the backend. The capture streams
// deliver frames on their own dispatch queue through an Arc<Mutex<..>>, and the encoder context
// is only touched by VideoToolbox's callback while the session is alive.
unsafe impl Send for MacBackend {}

// ---------------------------------------------------------------------------------------------
// ScreenCaptureKit output object
// ---------------------------------------------------------------------------------------------

/// Objective-C instance variables of `StreamOutput`.
struct OutputIvars {
    /// Frame mailbox shared with the `Track`.
    latest: LatestFrame,
    /// Lifecycle slot shared with the `Track`.
    error: ErrorSlot,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "PrismaDeskStreamOutput"]
    #[ivars = OutputIvars]
    /// ScreenCaptureKit output / delegate object bridging Objective-C callbacks into the track's
    /// frame mailbox and error slot.
    struct StreamOutput;

    // SAFETY: `StreamOutput` is an `NSObject` subclass and inherits its `NSObjectProtocol`
    // conformance without adding conflicting protocol methods.
    unsafe impl NSObjectProtocol for StreamOutput {}

    // SAFETY: only `stream:didOutputSampleBuffer:ofType:` is implemented, with the selector and
    // signature required by `SCStreamOutput`; it forwards screen sample buffers to `OutputIvars`.
    unsafe impl SCStreamOutput for StreamOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        // SAFETY: Objective-C invokes this with a live `SCStream`, sample buffer and output type
        // according to `SCStreamOutput`; the method only reads the sample buffer.
        unsafe fn stream_didOutputSampleBuffer_ofType(
            &self,
            _stream: &SCStream,
            sample_buffer: &CMSampleBuffer,
            r#type: SCStreamOutputType,
        ) {
            if r#type != SCStreamOutputType::Screen {
                return;
            }
            // SAFETY: the sample buffer is valid for this callback and `image_buffer` returns a
            // retained pixel buffer, so it stays valid after the callback returns.
            if let Some(image) = unsafe { sample_buffer.image_buffer() }
                && let Ok(mut latest) = self.ivars().latest.lock()
            {
                *latest = Some(image);
            }
        }
    }

    // SAFETY: only `stream:didStopWithError:` is implemented, with the selector and signature
    // required by `SCStreamDelegate`; it records the error message.
    unsafe impl SCStreamDelegate for StreamOutput {
        #[unsafe(method(stream:didStopWithError:))]
        // SAFETY: Objective-C invokes this with a live `SCStream` and `NSError` according to
        // `SCStreamDelegate`; the method only reads the error description.
        unsafe fn stream_didStopWithError(&self, _stream: &SCStream, error: &NSError) {
            if let Ok(mut lifecycle) = self.ivars().error.lock() {
                lifecycle.record_error(error.to_string());
            }
        }
    }
);

impl StreamOutput {
    /// Allocates an instance with the shared frame mailbox and error slot and initializes it via
    /// `NSObject`'s `-init`.
    fn new(latest: LatestFrame, error: ErrorSlot) -> Retained<Self> {
        let this = Self::alloc().set_ivars(OutputIvars { latest, error });
        // SAFETY: `this` is a freshly allocated `StreamOutput` whose ivars were just set;
        // `-[NSObject init]` is safe on it and returns the initialized retained object.
        unsafe { msg_send![super(this), init] }
    }
}

// ---------------------------------------------------------------------------------------------
// VideoToolbox encoder
// ---------------------------------------------------------------------------------------------

/// Callback context for one `VTCompressionSession`; owned by `VtEncoder` as a leaked `Box`.
struct EncoderCtx {
    /// Channel delivering finished Annex-B frames from the VideoToolbox callback thread to the
    /// media thread.
    tx: std_mpsc::Sender<EncodedFrame>,
    /// Next frame id assigned by the callback (inherited across same-track replacements).
    next_frame_id: u32,
    /// Last successfully emitted frame id, shared atomically with the media thread.
    last_frame_id: Arc<AtomicU32>,
    /// Codec of the session, used by the callback to parse AVCC and parameter sets.
    codec: VideoCodec,
}

/// Thin owner of a `VTCompressionSession` plus its callback context and frame receiver.
struct VtEncoder {
    /// The compression session; invalidated in `Drop`.
    session: CFRetained<VTCompressionSession>,
    /// Leaked `Box<EncoderCtx>` handed to VideoToolbox as the callback context.
    ctx: *mut EncoderCtx,
    /// Receiver for frames sent by the callback.
    frames: std_mpsc::Receiver<EncodedFrame>,
    /// Last successful callback output, retained when this encoder is replaced.
    last_frame_id: Arc<AtomicU32>,
}

impl VtEncoder {
    /// Creates a real-time VideoToolbox compression session for `width` x `height` at `fps` and
    /// `kbps` kbit/s using `codec` (AV1 falls back to H.264 because VideoToolbox has no AV1
    /// encoder on this path).
    ///
    /// Frame reordering is disabled for low latency; HEVC uses the Main AutoLevel profile; the
    /// session is tagged with BT.709 color primaries, transfer function and matrix (tag failures
    /// are ignored). The leaked `EncoderCtx` is registered as the callback context.
    ///
    /// # Errors
    ///
    /// Returns an error string containing the `OSStatus` when session creation fails.
    fn new(
        width: u32,
        height: u32,
        fps: u16,
        kbps: u32,
        codec: VideoCodec,
        first_frame_id: u32,
    ) -> Result<Self, String> {
        let (tx, frames) = std_mpsc::channel();
        let last_frame_id = Arc::new(AtomicU32::new(first_frame_id.wrapping_sub(1)));
        let ctx = Box::into_raw(Box::new(EncoderCtx {
            tx,
            next_frame_id: first_frame_id,
            last_frame_id: Arc::clone(&last_frame_id),
            codec,
        }));
        let cm_codec = match codec {
            VideoCodec::Hevc => kCMVideoCodecType_HEVC,
            // VideoToolbox has no AV1 encoder for this path; H.264 is the universal fallback.
            VideoCodec::H264 | VideoCodec::Av1 => kCMVideoCodecType_H264,
        };
        let mut session_ptr: *mut VTCompressionSession = ptr::null_mut();
        // SAFETY: `ctx` is a leaked `Box<EncoderCtx>` that stays valid until `VtEncoder::drop`
        // invalidates the session and reclaims it; `vt_encode_callback` matches the expected
        // callback signature and `session_ptr` is a valid out pointer.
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
            // SAFETY: session creation failed, so no callback was registered and `ctx` is still
            // owned exclusively by this function; reclaim the leaked box.
            unsafe { drop(Box::from_raw(ctx)) };
            return Err(format!("VideoToolbox 编码器创建失败（OSStatus {status}）"));
        }
        // SAFETY: creation succeeded and returned a non-null, +1 retained session reference.
        let session = unsafe { CFRetained::from_raw(NonNull::new_unchecked(session_ptr)) };
        // SAFETY: `session` is a live compression session and each key is a valid VideoToolbox
        // property key; property-set failures are intentionally ignored for color tags.
        unsafe {
            set_bool(&session, kVTCompressionPropertyKey_RealTime, true);
            set_bool(
                &session,
                kVTCompressionPropertyKey_AllowFrameReordering,
                false,
            );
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
            set_i32(
                &session,
                kVTCompressionPropertyKey_ExpectedFrameRate,
                fps as i32,
            );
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
        Ok(Self {
            session,
            ctx,
            frames,
            last_frame_id,
        })
    }

    /// Returns the last frame successfully emitted by the callback.
    fn last_frame_id(&self) -> u32 {
        self.last_frame_id.load(Ordering::Acquire)
    }

    /// Updates average bitrate and expected frame rate on the live `VTCompressionSession` without
    /// rebuilding the encoder or interrupting the stream.
    fn update_rate(&self, fps: u16, kbps: u32) {
        let fps = fps.clamp(15, 120);
        let kbps = kbps.clamp(1_000, 500_000);
        // SAFETY: `self.session` is a live VideoToolbox compression session and each key is a
        // valid process-lifetime CoreFoundation property constant.
        unsafe {
            set_i32(
                &self.session,
                kVTCompressionPropertyKey_AverageBitRate,
                (kbps as i32).saturating_mul(1000),
            );
            set_i32(
                &self.session,
                kVTCompressionPropertyKey_ExpectedFrameRate,
                fps as i32,
            );
            set_i32(
                &self.session,
                kVTCompressionPropertyKey_MaxKeyFrameInterval,
                fps as i32 * 2,
            );
        }
    }

    /// Submits `image` to the compression session with timestamp `pts` and `duration`,
    /// optionally forcing a keyframe via `kVTEncodeFrameOptionKey_ForceKeyFrame`.
    ///
    /// Output arrives asynchronously through the callback into `self.frames`.
    ///
    /// # Errors
    ///
    /// Returns an error string containing the `OSStatus` when `encode_frame` fails.
    fn encode(
        &mut self,
        image: &CVImageBuffer,
        pts: CMTime,
        duration: CMTime,
        force_keyframe: bool,
    ) -> Result<(), String> {
        let properties = force_keyframe.then(|| {
            // SAFETY: the frame-option key is a process-lifetime CoreFoundation string constant.
            let key: &CFType = unsafe { kVTEncodeFrameOptionKey_ForceKeyFrame };
            let value: &CFType = CFBoolean::new(true).as_ref();
            CFDictionary::from_slices(&[key], &[value])
        });
        let frame_properties = properties.as_ref().map(|d| d.as_ref());
        // SAFETY: `self.session` is a live session, `image` is valid for the call, and
        // `frame_properties` (if any) outlives the call.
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
        // SAFETY: after `invalidate()` VideoToolbox makes no further callbacks, so the leaked
        // callback context can be reclaimed.
        unsafe {
            self.session.invalidate();
            drop(Box::from_raw(self.ctx));
        }
    }
}

/// Sets a boolean VideoToolbox session property; property-set failures are ignored.
///
/// # Safety
///
/// `session` must be a live `VTCompressionSession` and `key` a valid property key.
unsafe fn set_bool(session: &VTCompressionSession, key: &CFString, value: bool) {
    VTSessionSetProperty(session, key, Some(CFBoolean::new(value).as_ref()));
}

/// Sets an `i32` VideoToolbox session property, skipping the call if `CFNumber` creation fails.
///
/// # Safety
///
/// `session` must be a live `VTCompressionSession` and `key` a valid property key.
unsafe fn set_i32(session: &VTCompressionSession, key: &CFString, value: i32) {
    if let Some(number) = CFNumber::new(
        None,
        CFNumberType::SInt32Type,
        (&value as *const i32).cast(),
    ) {
        VTSessionSetProperty(session, key, Some(&*number));
    }
}

/// VideoToolbox output callback: runs on VideoToolbox's own thread.
///
/// # Safety
///
/// `refcon` must point to the live `EncoderCtx` registered for the session, and
/// `sample_buffer` must follow VideoToolbox's callback contract. Null pointers, non-zero status
/// and null sample buffers are ignored.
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
    // SAFETY: `refcon` is the leaked `EncoderCtx` of the live session (checked non-null above),
    // and VideoToolbox does not invoke this callback concurrently for one session.
    let ctx = unsafe { &mut *refcon.cast::<EncoderCtx>() };
    // SAFETY: `sample_buffer` was checked non-null and is valid for the duration of the callback.
    let sample = unsafe { &*sample_buffer };
    let frame_id = ctx.next_frame_id;
    ctx.next_frame_id = ctx.next_frame_id.wrapping_add(1);
    // SAFETY: `sample` is a valid sample buffer and the codec matches the session's format.
    if let Some(frame) = unsafe { annex_b_frame(sample, frame_id, ctx.codec) } {
        ctx.last_frame_id.store(frame_id, Ordering::Release);
        let _ = ctx.tx.send(frame);
    }
}

/// Turns one compressed AVCC sample into an Annex-B frame, with the parameter sets in front of
/// every keyframe so a decoder can start on it.
///
/// Metadata is filled from the sample: keyframe detection comes from the bitstream's own NAL
/// types, `substream_id` is always `0`, `is_intra_refresh` is always `false`, and the format
/// tag is 4:2:0 for `codec`. Returns `None` when the data buffer or AVCC conversion fails.
///
/// # Safety
///
/// `sample` must be a valid `CMSampleBuffer` containing a compressed video sample buffer for the
/// duration of the call.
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
    // SAFETY: the block buffer returned a non-null pointer and `length` valid bytes, and
    // `block` stays alive for the duration of this call.
    let avcc = unsafe { std::slice::from_raw_parts(data_ptr.cast::<u8>(), length) };
    // Taken from the bitstream itself: VideoToolbox marks sync samples by the IRAP NAL type.
    let is_keyframe = avcc_is_keyframe(avcc, codec);

    let mut out = BytesMut::with_capacity(avcc.len() + 256);
    if is_keyframe && let Some(description) = sample.format_description() {
        let sets = match codec {
            // SAFETY: `description` is a live format description owned by the sample buffer.
            VideoCodec::Hevc => unsafe { hevc_parameter_sets(&description) },
            // SAFETY: `description` is a live format description owned by the sample buffer.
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

/// Copies the SPS / PPS parameter sets out of an H.264 format description, in index order.
///
/// Returns an empty list when the parameter set count query fails.
///
/// # Safety
///
/// `description` must be a valid H.264 `CMFormatDescription` for the duration of the call.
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
            // SAFETY: CoreMedia returned a non-null pointer and valid byte count for this
            // parameter set while `description` is alive.
            sets.push(unsafe { std::slice::from_raw_parts(data, size) }.to_vec());
        }
    }
    sets
}

/// Copies the VPS / SPS / PPS parameter sets out of an HEVC format description, in index order.
///
/// Returns an empty list when the parameter set count query fails.
///
/// # Safety
///
/// `description` must be a valid HEVC `CMFormatDescription` for the duration of the call.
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
            // SAFETY: CoreMedia returned a non-null pointer and valid byte count for this
            // parameter set while `description` is alive.
            sets.push(unsafe { std::slice::from_raw_parts(data, size) }.to_vec());
        }
    }
    sets
}

// ---------------------------------------------------------------------------------------------
// Backend
// ---------------------------------------------------------------------------------------------

/// Asks ScreenCaptureKit for the shareable displays; blocks until the completion handler runs.
///
/// Excludes desktop windows and includes only on-screen windows, then waits up to 10 seconds on a
/// channel for the completion handler. Error strings are user-facing Chinese messages.
///
/// # Errors
///
/// Returns an error message when ScreenCaptureKit reports an error (for example missing Screen
/// Recording permission), returns a null content object, or does not answer within 10 seconds.
fn shareable_content() -> Result<Retained<SCShareableContent>, String> {
    let (tx, rx) = std_mpsc::channel();
    let handler = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            let result = if content.is_null() {
                let reason = if error.is_null() {
                    "未知错误".to_string()
                } else {
                    // SAFETY: `error` was checked non-null and is valid for this callback.
                    unsafe { (*error).to_string() }
                };
                Err(format!(
                    "无法获取屏幕内容（需要在系统设置里授予“屏幕录制”权限）：{reason}"
                ))
            } else {
                // SAFETY: `content` was checked non-null; `retain` returns a +1 reference owned by
                // the returned `Retained`.
                unsafe { Retained::retain(content) }.ok_or_else(|| "屏幕内容为空".to_string())
            };
            let _ = tx.send(result);
        },
    );
    // SAFETY: the completion handler block is valid for the call; ScreenCaptureKit retains it and
    // invokes it asynchronously on its own queue.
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

/// Queries one CoreGraphics display's logical bounds, even-rounded backing pixels, refresh rate,
/// and backing scale percentage.
fn query_cg_display_geometry(id: CGDirectDisplayID) -> Option<(CGRect, u32, u32, u16, u16)> {
    let bounds = CGDisplayBounds(id);
    let (raw_w, raw_h, refresh_hz) = match CGDisplayCopyDisplayMode(id) {
        Some(mode) => {
            let pw = CGDisplayMode::pixel_width(Some(&mode)) as u32;
            let ph = CGDisplayMode::pixel_height(Some(&mode)) as u32;
            let hz = CGDisplayMode::refresh_rate(Some(&mode)).round() as u16;
            (
                if pw >= 16 {
                    pw
                } else {
                    CGDisplayPixelsWide(id) as u32
                },
                if ph >= 16 {
                    ph
                } else {
                    CGDisplayPixelsHigh(id) as u32
                },
                if hz >= 30 { hz } else { 60 },
            )
        }
        None => (
            CGDisplayPixelsWide(id) as u32,
            CGDisplayPixelsHigh(id) as u32,
            60,
        ),
    };
    // HEVC / H.264 4:2:0 needs even dimensions.
    let width = raw_w & !1;
    let height = raw_h & !1;
    if width < 16 || height < 16 {
        return None;
    }
    let scale_percent = ((width as f64 / bounds.size.width.max(1.0)) * 100.0)
        .round()
        .clamp(50.0, 400.0) as u16;
    Some((bounds, width, height, refresh_hz, scale_percent))
}

/// Builds a unified non-overlapping pixel-coordinate `DisplayTopology` from CoreGraphics
/// display entries so initial `MacBackend::topology()` and polled snapshots agree identically.
fn build_macos_topology(
    entries: &[(CGDirectDisplayID, CGRect, u32, u32, u16, u16)],
    main: CGDirectDisplayID,
) -> DisplayTopology {
    let bounds_list: Vec<crate::local_displays::LocalDisplayBounds> = entries
        .iter()
        .enumerate()
        .map(|(os_monitor_index, &(id, bounds, width, height, _, _))| {
            crate::local_displays::LocalDisplayBounds {
                display_id: id,
                origin_x: bounds.origin.x,
                origin_y: bounds.origin.y,
                logical_width: bounds.size.width.max(1.0),
                logical_height: bounds.size.height.max(1.0),
                pixel_width: width,
                pixel_height: height,
                safe_top_inset_pt: 0.0,
                is_primary: id == main,
                os_monitor_index,
            }
        })
        .collect();
    let pixel_positions = crate::local_displays::compute_pixel_desktop_positions(&bounds_list);
    DisplayTopology {
        displays: entries
            .iter()
            .zip(pixel_positions)
            .map(
                |(&(id, _, width, height, refresh_hz, scale_percent), (desktop_x, desktop_y))| {
                    DisplayDescriptor {
                        display_id: id,
                        name: format!("显示器 {id}"),
                        gpu_adapter_name: "Apple VideoToolbox".into(),
                        is_primary: id == main,
                        is_virtual_idd: false,
                        is_seamless_sandbox: false,
                        desktop_x,
                        desktop_y,
                        width,
                        height,
                        refresh_hz,
                        dpi_scale_percent: scale_percent,
                        hdr_enabled: false,
                    }
                },
            )
            .collect(),
        privacy_blank_screen: false,
    }
}

/// Lightweight CoreGraphics-only topology read used by 500 ms hotplug/primary-swap polling without
/// invoking blocking `SCShareableContent`.
fn query_macos_cg_displays() -> Result<(DisplayTopology, Vec<(u32, CGRect)>), String> {
    let mut display_count = 0_u32;
    // SAFETY: null list with count 0 requests the active display count from CoreGraphics.
    let status = unsafe { CGGetActiveDisplayList(0, ptr::null_mut(), &mut display_count) };
    if status != CGError::Success {
        return Err(format!(
            "CGGetActiveDisplayList count failed with error {}",
            status.0
        ));
    }
    if display_count == 0 {
        return Err("没有可捕获的显示器".into());
    }
    let mut display_ids = vec![0_u32; display_count as usize];
    let mut returned = 0_u32;
    // SAFETY: `display_ids` has capacity for `display_count` elements.
    let status =
        unsafe { CGGetActiveDisplayList(display_count, display_ids.as_mut_ptr(), &mut returned) };
    if status != CGError::Success {
        return Err(format!(
            "CGGetActiveDisplayList fetch failed with error {}",
            status.0
        ));
    }
    display_ids.truncate((returned as usize).min(display_ids.len()));
    let main = CGMainDisplayID();
    let mut entries = Vec::with_capacity(display_ids.len());
    let mut bounds_out = Vec::with_capacity(display_ids.len());
    for id in display_ids {
        if let Some((bounds, width, height, refresh_hz, scale_percent)) =
            query_cg_display_geometry(id)
        {
            entries.push((id, bounds, width, height, refresh_hz, scale_percent));
            bounds_out.push((id, bounds));
        }
    }
    if entries.is_empty() {
        return Err("没有可捕获的显示器".into());
    }
    Ok((build_macos_topology(&entries, main), bounds_out))
}

impl MacBackend {
    /// Returns the recorded quality report for `display_id`, if its track is active.
    ///
    /// The peer-facing profile always reports `AdaptiveWan`; this keeps the controller's
    /// requested tier and any degradation reason available for diagnostics and tests.
    #[allow(dead_code)]
    pub fn quality_report(&self, display_id: u32) -> Option<MacQualityReport> {
        self.quality_reports.get(&display_id).copied()
    }

    /// Discovers shareable displays through ScreenCaptureKit and builds the backend.
    ///
    /// Each display's pixel size comes from its `CGDisplayMode` (falling back to
    /// `CGDisplayPixelsWide` / `CGDisplayPixelsHigh`), rounded down to even values for 4:2:0
    /// encoding; displays whose resulting width or height is below 16 pixels are skipped.
    /// Refresh rates under 30 Hz fall back to 60 Hz, and the scale percentage is clamped to
    /// `50..=400`.
    ///
    /// # Errors
    ///
    /// Returns an error message when shareable content cannot be fetched or no display survives
    /// discovery.
    pub fn new() -> Result<Self, String> {
        let content = shareable_content()?;
        // SAFETY: `content` is a retained `SCShareableContent`; reading its display list does not
        // invalidate it.
        let sc_displays = unsafe { content.displays() };
        let main = CGMainDisplayID();
        let mut displays = Vec::new();
        for index in 0..sc_displays.count() {
            let sc_display = sc_displays.objectAtIndex(index);
            // SAFETY: `sc_display` is an element of the live `sc_displays` array.
            let id = unsafe { sc_display.displayID() };
            let Some((bounds, width, height, refresh_hz, scale_percent)) =
                query_cg_display_geometry(id)
            else {
                continue;
            };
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

        let entries: Vec<_> = displays
            .iter()
            .map(|d| {
                (
                    d.id,
                    d.bounds,
                    d.width,
                    d.height,
                    d.refresh_hz,
                    d.scale_percent,
                )
            })
            .collect();
        let topology = build_macos_topology(&entries, main);
        let last_point = displays
            .iter()
            .find(|d| d.id == main)
            .or_else(|| displays.first())
            .map(|d| d.bounds.origin)
            .unwrap_or(CGPoint::ZERO);
        let display_bounds: Vec<(u32, CGRect)> =
            displays.iter().map(|d| (d.id, d.bounds)).collect();
        let input = Arc::new(StdMutex::new(MacInputInjector::new_live(
            display_bounds,
            last_point,
        )));
        info!(
            displays = displays.len(),
            "host backend: ScreenCaptureKit + VideoToolbox"
        );
        Ok(Self {
            displays,
            topology,
            tracks: BTreeMap::new(),
            quality_reports: BTreeMap::new(),
            input,
        })
    }
}

impl HostBackend for MacBackend {
    fn name(&self) -> String {
        "Apple VideoToolbox（硬件编码）".into()
    }

    fn host_platform(&self) -> Option<prismadesk_proto::HostPlatform> {
        Some(prismadesk_proto::HostPlatform::MacOs)
    }

    fn topology(&self) -> DisplayTopology {
        self.topology.clone()
    }

    fn enumerate_physical_topology(&mut self) -> Result<DisplayTopology, String> {
        query_macos_cg_displays().map(|(topo, _)| topo)
    }

    fn apply_physical_topology(&mut self, topology: DisplayTopology) {
        let live_ids: BTreeSet<u32> = topology.displays.iter().map(|d| d.display_id).collect();
        self.displays.retain(|d| live_ids.contains(&d.id));
        for info in &mut self.displays {
            if let Some((bounds, width, height, refresh_hz, scale_percent)) =
                query_cg_display_geometry(info.id)
            {
                info.bounds = bounds;
                info.width = width;
                info.height = height;
                info.refresh_hz = refresh_hz;
                info.scale_percent = scale_percent;
            }
        }
        let has_new_display = live_ids
            .iter()
            .any(|id| !self.displays.iter().any(|d| d.id == *id));
        if has_new_display && let Ok(content) = shareable_content() {
            // SAFETY: `content` is a retained `SCShareableContent`.
            let sc_displays = unsafe { content.displays() };
            for index in 0..sc_displays.count() {
                let sc_display = sc_displays.objectAtIndex(index);
                // SAFETY: `sc_display` is owned by `sc_displays`.
                let id = unsafe { sc_display.displayID() };
                if !live_ids.contains(&id) || self.displays.iter().any(|d| d.id == id) {
                    continue;
                }
                if let Some((bounds, width, height, refresh_hz, scale_percent)) =
                    query_cg_display_geometry(id)
                {
                    self.displays.push(DisplayInfo {
                        id,
                        bounds,
                        width,
                        height,
                        refresh_hz,
                        scale_percent,
                        sc_display,
                    });
                }
            }
        }
        let updated_bounds: Vec<(u32, CGRect)> =
            self.displays.iter().map(|d| (d.id, d.bounds)).collect();
        if let Ok(mut guard) = self.input.lock() {
            guard.update_display_bounds(updated_bounds);
        }
        self.topology = topology;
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
        let codec = select_420_codec(&caps)?;
        let quality_report = mac_quality_report(quality);
        if quality_report.actual != quality_report.requested {
            warn!(
                display_id,
                requested_quality = ?quality_report.requested,
                actual_quality = ?quality_report.actual,
                reason = quality_report.degradation_reason,
                "video quality request degraded on macOS 4:2:0 track"
            );
        }
        let next_frame_id = replacement_next_frame_id(
            self.tracks
                .get(&display_id)
                .map(|track| track.encoder.last_frame_id()),
        );
        let encoder = VtEncoder::new(
            info.width,
            info.height,
            fps,
            max_bitrate_kbps,
            codec,
            next_frame_id,
        )?;

        let latest: LatestFrame = Arc::new(StdMutex::new(None));
        let error: ErrorSlot = Arc::new(StdMutex::new(CaptureLifecycle::default()));
        let output = StreamOutput::new(Arc::clone(&latest), Arc::clone(&error));
        // SAFETY: `alloc()` returns a fresh uninitialized `SCContentFilter`; `initWithDisplay`
        // consumes it, `info.sc_display` is alive in `self.displays`, and the empty `NSArray` is
        // valid for the call.
        let filter = unsafe {
            SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                &info.sc_display,
                &NSArray::from_slice(&[] as &[&SCWindow]),
            )
        };
        // SAFETY: `new()` returns a fresh default `SCStreamConfiguration` retained object.
        let config = unsafe { SCStreamConfiguration::new() };
        // SAFETY: `config` was just created and is not shared yet; all setters take valid values.
        unsafe {
            config.setWidth(info.width as usize);
            config.setHeight(info.height as usize);
            config.setPixelFormat(kCVPixelFormatType_32BGRA);
            config.setMinimumFrameInterval(CMTime::new(1, fps as i32));
            config.setQueueDepth(3);
            config.setShowsCursor(true);
        }
        let queue = DispatchQueue::new("com.prismadesk.capture", DispatchQueueAttr::SERIAL);
        // SAFETY: `alloc()` returns a fresh uninitialized `SCStream`; init consumes it, and
        // `filter`, `config` and `output` are live for the call.
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &config,
                Some(ProtocolObject::from_ref(&*output)),
            )
        };
        // SAFETY: `stream` is freshly initialized, `output` implements `SCStreamOutput`, and the
        // serial `queue` is valid for the registration.
        unsafe {
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*output),
                    SCStreamOutputType::Screen,
                    Some(&queue),
                )
                .map_err(|err| format!("添加屏幕输出失败：{err}"))?;
        }
        let (start_tx, start_rx) = std_mpsc::channel::<Result<(), String>>();
        {
            let lifecycle = Arc::clone(&error);
            let started = RcBlock::new(move |err: *mut NSError| {
                if err.is_null() {
                    let _ = start_tx.send(Ok(()));
                    return;
                }
                // SAFETY: `err` was checked non-null and is valid for this callback.
                let reason = unsafe { (*err).to_string() };
                if let Ok(mut state) = lifecycle.lock() {
                    state.record_error(reason.clone());
                }
                let _ = start_tx.send(Err(reason));
            });
            // SAFETY: `stream` is initialized and the completion handler block is valid for the
            // call; ScreenCaptureKit copies the block and invokes it asynchronously.
            unsafe { stream.startCaptureWithCompletionHandler(Some(&started)) };
        }
        match classify_start_wait(start_rx.recv_timeout(START_CAPTURE_TIMEOUT)) {
            CaptureStartOutcome::Started => {}
            CaptureStartOutcome::Failed(err) => {
                return Err(format!(
                    "启动屏幕采集失败（需要在系统设置里授予“屏幕录制”权限）：{err}"
                ));
            }
            CaptureStartOutcome::TimedOut => {
                // Do not sleep-sample or assume success: mark the shared lifecycle timed out so
                // the first media poll reports a terminal error instead of empty frames, while a
                // late start error recorded before that poll stays observable.
                if let Ok(mut state) = error.lock() {
                    state.mark_start_timed_out();
                }
            }
            CaptureStartOutcome::Disconnected => {
                return Err("启动屏幕采集失败：启动完成回调通道已关闭".into());
            }
        }

        let profile = TrackProfile {
            codec,
            chroma: ChromaFormat::Yuv420,
            bit_depth: ColorBitDepth::Bit8Sdr,
            // macOS always produces 8-bit 4:2:0 on this path; report the unified adaptive tier
            // and keep the requested tier plus degradation reason in `quality_reports`.
            quality_mode: quality_report.actual,
            width: info.width,
            height: info.height,
            target_fps: fps,
            max_bitrate_kbps,
            intra_refresh: false,
        };
        self.quality_reports.insert(display_id, quality_report);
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
                keyframe: ForcedKeyframeTracker::initially_requested(),
                last_image: None,
                ready_frames: Vec::new(),
            },
        );
        Ok(profile)
    }

    fn close_track(&mut self, display_id: u32) {
        self.quality_reports.remove(&display_id);
        if let Some(track) = self.tracks.remove(&display_id) {
            // SAFETY: `track.stream` is a live stream owned by this track; a `None` completion
            // handler is allowed.
            unsafe { track.stream.stopCaptureWithCompletionHandler(None) };
            drop(track);
        }
    }

    fn update_track_rate(
        &mut self,
        display_id: u32,
        target_fps: u16,
        max_bitrate_kbps: u32,
    ) -> bool {
        let fps = target_fps.clamp(15, 120);
        let Some(track) = self.tracks.get(&display_id) else {
            return false;
        };
        // `SCStream` fixes its capture interval on creation; only pure bitrate updates run
        // in-place so an explicit FPS change still reconfigures ScreenCaptureKit cleanly.
        if track.fps != fps {
            return false;
        }
        track.encoder.update_rate(fps, max_bitrate_kbps);
        true
    }

    fn capture_and_encode(
        &mut self,
        display_id: u32,
        timeout_ms: u32,
    ) -> Result<Vec<EncodedFrame>, VideoCaptureError> {
        // Capture is callback-driven; `timeout_ms` bounds how long a poll waits for
        // asynchronous encoder output once a frame was submitted, so a high-refresh poll never
        // blocks past its scheduler budget.
        let track = self
            .tracks
            .get_mut(&display_id)
            .ok_or_else(|| format!("显示器 {display_id} 没有编码器"))?;
        if let Some(err) = track
            .error
            .lock()
            .ok()
            .and_then(|mut state| state.poll_terminal_error())
        {
            return Err(VideoCaptureError::Failed(err));
        }

        // Drain completed encoder output before inspecting the capture mailbox. Empty capture
        // rounds (static desktop) must still deliver late callbacks, such as the IDR of an
        // earlier forced submission, instead of leaving them queued forever.
        let mut frames = std::mem::take(&mut track.ready_frames);
        while let Ok(frame) = track.encoder.frames.try_recv() {
            track.keyframe.observe_output(frame.is_keyframe);
            frames.push(frame);
        }

        let fresh = track
            .latest
            .lock()
            .ok()
            .and_then(|mut latest| latest.take());
        let submit_forced = track.keyframe.should_submit_forced();
        let image = match fresh {
            Some(image) => {
                // Retain the newest image so a pending keyframe request can be answered on a
                // static desktop without waiting for another ScreenCaptureKit callback.
                track.last_image = Some(image.clone());
                Some(image)
            }
            None if submit_forced => track.last_image.clone(),
            // No new image and no forced frame to submit: any drained output (including a late
            // IDR) is returned below.
            None => None,
        };

        let mut submitted = false;
        if let Some(image) = image {
            // SAFETY: constructs `CMTime` values from the frame counter and a non-zero timescale
            // (`fps` is clamped to `15..=120` in `configure_track`).
            let pts = unsafe { CMTime::new(track.next_pts, track.fps as i32) };
            let duration = unsafe { CMTime::new(1, track.fps as i32) };
            track.next_pts += 1;
            let force = submit_forced;
            if let Err(err) = track.encoder.encode(&image, pts, duration, force) {
                if force {
                    // The encoder rejected the forced frame: keep the request armed so a later
                    // poll submits it again instead of silently dropping it.
                    track.keyframe.submission_failed();
                }
                // Preserve frames harvested before the failed encode for the next poll.
                track.ready_frames = frames;
                return Err(VideoCaptureError::Failed(err));
            }
            drop(image);
            if force {
                // The forced frame is in flight; only a real keyframe output confirms it.
                track.keyframe.forced_submitted();
            }
            submitted = true;
        }

        // VideoToolbox delivers asynchronously. A poll that submitted a frame, or an in-flight
        // forced request with no retry budget left, waits up to `timeout_ms`; every other poll
        // has already harvested completed output without blocking.
        if submitted || track.keyframe.is_in_flight() {
            let wait = Duration::from_millis(u64::from(timeout_ms));
            if let Ok(frame) = track.encoder.frames.recv_timeout(wait) {
                track.keyframe.observe_output(frame.is_keyframe);
                frames.push(frame);
            }
            while let Ok(frame) = track.encoder.frames.try_recv() {
                track.keyframe.observe_output(frame.is_keyframe);
                frames.push(frame);
            }
        }
        if track.keyframe.settle_unconfirmed() {
            warn!(
                display_id,
                "forced keyframe request exhausted after {MAX_FORCED_KEYFRAME_SUBMISSIONS} \
                 forced submissions without a confirming keyframe output"
            );
        }
        Ok(frames)
    }

    fn is_terminal_video_error(&self, message: &str) -> bool {
        is_terminal_capture_error(message)
    }

    fn force_keyframe(&mut self, display_id: u32) {
        if let Some(track) = self.tracks.get_mut(&display_id) {
            track.keyframe.request();
        }
    }

    fn invalidate_reference(
        &mut self,
        display_id: u32,
        _damaged_frame_id: u32,
        _last_good_frame_id: u32,
    ) {
        // VideoToolbox has no reference invalidation; the next frame is sent as a keyframe.
        self.force_keyframe(display_id);
    }

    fn inject_input(&mut self, events: &[InputEvent]) -> Result<(), String> {
        let mut guard = self
            .input
            .lock()
            .map_err(|_| "macOS input injector mutex poisoned".to_string())?;
        guard.inject_batch(events);
        Ok(())
    }

    fn input_fast_path(
        &self,
    ) -> Option<Arc<dyn Fn(&[InputEvent]) -> Result<(), String> + Send + Sync>> {
        let input = Arc::clone(&self.input);
        Some(Arc::new(move |events: &[InputEvent]| {
            let mut guard = input
                .lock()
                .map_err(|_| "macOS input injector mutex poisoned".to_string())?;
            guard.inject_batch(events);
            Ok(())
        }))
    }

    fn injected_input_count(&self) -> u64 {
        self.input
            .lock()
            .map(|guard| guard.injected_count())
            .unwrap_or(0)
    }
}

/// Role of a mapped virtual key in modifier-state tracking.
enum ModifierKey {
    /// Non-modifier key.
    Plain,
    /// Shift key; updates `Modifiers::shift`.
    Shift,
    /// Control key; updates `Modifiers::control`.
    Control,
    /// Option key; updates `Modifiers::alternate`.
    Alternate,
    /// Command key; updates `Modifiers::command`.
    Command,
}

/// Maps a Windows virtual-key code to its macOS virtual key code (ANSI layout) and modifier role.
///
/// Covers ASCII letters, digits, F1-F12, common editing/navigation/punctuation keys and the
/// left/right modifier keys; returns `None` for unmapped codes.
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
        0x10 => (56, Shift),     // generic VK_SHIFT
        0x11 => (59, Control),   // generic VK_CONTROL
        0x12 => (58, Alternate), // generic VK_MENU (Alt)
        0x5B => (55, Command),
        0x5C => (54, Command),
        0x60..=0x69 => {
            const NUMPAD_DIGITS: [u16; 10] = [82, 83, 84, 85, 86, 87, 88, 89, 91, 92];
            (NUMPAD_DIGITS[(vk - 0x60) as usize], Plain)
        }
        0x6A => (67, Plain), // keypad *
        0x6B => (69, Plain), // keypad +
        0x6D => (78, Plain), // keypad -
        0x6E => (65, Plain), // keypad .
        0x6F => (75, Plain), // keypad /
        0x90 => (71, Plain), // Num Lock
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
            assert!(
                seen.insert(code),
                "key code {code} used twice for vk {vk:#x}"
            );
        }
        assert_eq!(mac_keycode(0x41).unwrap().0, 0); // A
        assert_eq!(mac_keycode(0x5A).unwrap().0, 6); // Z
        assert_eq!(mac_keycode(0x30).unwrap().0, 29); // 0
        assert_eq!(mac_keycode(0x0D).unwrap().0, 36); // Return
        assert!(matches!(mac_keycode(0xA0).unwrap().1, ModifierKey::Shift));
        assert!(matches!(mac_keycode(0x5B).unwrap().1, ModifierKey::Command));
        assert!(mac_keycode(0x07).is_none());
    }

    use prismadesk_proto::Chroma420Caps;

    fn caps_with_420(supports_420: Option<Chroma420Caps>) -> ClientCaps {
        ClientCaps {
            supports_420,
            ..ClientCaps::default()
        }
    }

    #[test]
    fn legacy_capabilities_only_infer_hevc_from_supports_hevc_444_hw() {
        assert_eq!(
            select_420_codec(&ClientCaps::default()).expect("legacy default picks H.264"),
            VideoCodec::H264
        );
        let av1_only = ClientCaps {
            supports_av1_444_hw: true,
            ..ClientCaps::default()
        };
        assert_eq!(
            select_420_codec(&av1_only).expect("AV1 4:4:4 alone does not imply HEVC"),
            VideoCodec::H264
        );
        let dual_only = ClientCaps {
            supports_dual_nv12_shader: true,
            ..ClientCaps::default()
        };
        assert_eq!(
            select_420_codec(&dual_only).expect("Dual-NV12 alone does not imply HEVC"),
            VideoCodec::H264
        );
        let hevc = ClientCaps {
            supports_hevc_444_hw: true,
            ..ClientCaps::default()
        };
        assert_eq!(
            select_420_codec(&hevc).expect("legacy HEVC 4:4:4 implies HEVC 4:2:0"),
            VideoCodec::Hevc
        );
    }

    #[test]
    fn v2_420_capabilities_choose_explicitly_and_reject_h264_undecodable_clients() {
        let hevc = caps_with_420(Some(Chroma420Caps {
            h264: false,
            hevc: true,
            av1: false,
        }));
        assert_eq!(
            select_420_codec(&hevc).expect("HEVC declared decodable"),
            VideoCodec::Hevc
        );

        let h264 = caps_with_420(Some(Chroma420Caps {
            h264: true,
            hevc: false,
            av1: true,
        }));
        assert_eq!(
            select_420_codec(&h264).expect("H.264 declared decodable"),
            VideoCodec::H264
        );

        let none = caps_with_420(Some(Chroma420Caps {
            h264: false,
            hevc: false,
            av1: true,
        }));
        let err = select_420_codec(&none).expect_err("no common VideoToolbox 4:2:0 codec");
        assert!(err.contains("H.264 4:2:0"), "unexpected error: {err}");
    }

    #[test]
    fn mac_quality_report_records_requested_actual_and_degradation_reason() {
        let adaptive = mac_quality_report(EncodeQualityMode::AdaptiveWan);
        assert_eq!(adaptive.requested, EncodeQualityMode::AdaptiveWan);
        assert_eq!(adaptive.actual, EncodeQualityMode::AdaptiveWan);
        assert_eq!(adaptive.degradation_reason, None);

        for requested in [
            EncodeQualityMode::HardwareLossless,
            EncodeQualityMode::VisualLossless444,
        ] {
            let report = mac_quality_report(requested);
            assert_eq!(report.requested, requested);
            assert_eq!(report.actual, EncodeQualityMode::AdaptiveWan);
            assert!(report.degradation_reason.is_some());
        }
    }

    #[test]
    fn mac_input_drag_sequence_shares_event_number_click_state_deltas_and_modifiers() {
        use objc2_core_foundation::CGSize;

        let bounds = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(1001.0, 501.0));
        let mut inj = MacInputInjector::new(vec![(1, bounds)], CGPoint::new(0.0, 0.0));
        let t0 = Instant::now();

        // Hover to (100, 100), press Shift + Left, drag to (250, 140), then release.
        let mv0 = inj.prepare_move_abs(1, 0.1, 0.2).expect("display 1 mapped");
        assert_eq!(mv0.event_type, CGEventType::MouseMoved);
        assert_eq!(mv0.event_number, 0);
        assert_eq!(mv0.click_state, 0);
        assert_eq!((mv0.delta_x, mv0.delta_y), (100, 100));

        inj.modifiers.shift = true;
        let down = inj.prepare_button(MouseButton::Left, true, t0);
        assert_eq!(down.event_type, CGEventType::LeftMouseDown);
        assert_eq!(down.button, CGMouseButton::Left);
        assert_eq!(down.button_number, 0);
        assert_ne!(down.event_number, 0);
        assert_eq!(down.click_state, 1);
        assert_eq!(down.flags, CGEventFlags::MaskShift);

        let drag1 = inj
            .prepare_move_abs(1, 0.25, 0.28)
            .expect("drag move mapped");
        assert_eq!(drag1.event_type, CGEventType::LeftMouseDragged);
        assert_eq!(drag1.button, CGMouseButton::Left);
        assert_eq!(
            drag1.event_number, down.event_number,
            "drag must carry the exact kCGMouseEventNumber from MouseDown"
        );
        assert_eq!(drag1.click_state, 1);
        assert_eq!((drag1.delta_x, drag1.delta_y), (150, 40));
        assert_eq!(drag1.flags, CGEventFlags::MaskShift);

        let drag2 = inj.prepare_move_rel(12, -8);
        assert_eq!(drag2.event_type, CGEventType::LeftMouseDragged);
        assert_eq!(drag2.event_number, down.event_number);
        assert_eq!((drag2.delta_x, drag2.delta_y), (12, -8));

        let up = inj.prepare_button(MouseButton::Left, false, t0 + Duration::from_millis(80));
        assert_eq!(up.event_type, CGEventType::LeftMouseUp);
        assert_eq!(up.event_number, down.event_number);
        assert_eq!(up.click_state, 1);
        assert_eq!(up.flags, CGEventFlags::MaskShift);

        // Moving after release returns to plain MouseMoved.
        let after = inj.prepare_move_rel(5, 0);
        assert_eq!(after.event_type, CGEventType::MouseMoved);
        assert_eq!(after.event_number, 0);
        assert_eq!(after.click_state, 0);

        // Double-click (within 500ms and <= 4pt) increments click_state to 2 and carries it through
        // a word-selection drag; a later press after the timeout resets to 1.
        inj.modifiers.shift = false;
        let t_click = t0 + Duration::from_secs(2);
        let c1 = inj.prepare_button(MouseButton::Left, true, t_click);
        assert_eq!(c1.click_state, 1);
        let _ = inj.prepare_button(
            MouseButton::Left,
            false,
            t_click + Duration::from_millis(40),
        );
        let c2 = inj.prepare_button(
            MouseButton::Left,
            true,
            t_click + Duration::from_millis(180),
        );
        assert_eq!(c2.click_state, 2);
        assert_ne!(c2.event_number, c1.event_number);
        let dbl_drag = inj.prepare_move_rel(20, 0);
        assert_eq!(dbl_drag.event_type, CGEventType::LeftMouseDragged);
        assert_eq!(dbl_drag.click_state, 2);
        assert_eq!(dbl_drag.event_number, c2.event_number);
        let _ = inj.prepare_button(
            MouseButton::Left,
            false,
            t_click + Duration::from_millis(240),
        );
        let c3 = inj.prepare_button(MouseButton::Left, true, t_click + Duration::from_secs(1));
        assert_eq!(c3.click_state, 1);
        let _ = inj.prepare_button(
            MouseButton::Left,
            false,
            t_click + Duration::from_millis(1040),
        );

        // Back/Forward buttons carry distinct button numbers (3 and 4) across drag and release-all.
        let back_down =
            inj.prepare_button(MouseButton::Back, true, t_click + Duration::from_secs(3));
        assert_eq!(back_down.event_type, CGEventType::OtherMouseDown);
        assert_eq!(back_down.button, CGMouseButton(3));
        assert_eq!(back_down.button_number, 3);
        let back_drag = inj.prepare_move_rel(4, 2);
        assert_eq!(back_drag.event_type, CGEventType::OtherMouseDragged);
        assert_eq!(back_drag.button, CGMouseButton(3));
        assert_eq!(back_drag.button_number, 3);
        assert_eq!(back_drag.event_number, back_down.event_number);

        let fwd_down =
            inj.prepare_button(MouseButton::Forward, true, t_click + Duration::from_secs(3));
        assert_eq!(fwd_down.button, CGMouseButton(4));
        assert_eq!(fwd_down.button_number, 4);

        let released = inj.prepare_release_all_mouse_buttons();
        assert_eq!(released.len(), 2);
        assert_eq!(released[0].event_type, CGEventType::OtherMouseUp);
        assert_eq!(released[0].button_number, 3);
        assert_eq!(released[0].event_number, back_down.event_number);
        assert_eq!(released[1].event_type, CGEventType::OtherMouseUp);
        assert_eq!(released[1].button_number, 4);
        assert_eq!(released[1].event_number, fwd_down.event_number);
        assert!(inj.prepare_release_all_mouse_buttons().is_empty());
    }

    #[test]
    fn mac_input_tracks_new_global_coordinates_after_primary_swap() {
        use objc2_core_foundation::CGSize;

        let mut inj = MacInputInjector::new(
            vec![
                (
                    1,
                    CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(1920.0, 1080.0)),
                ),
                (
                    2,
                    CGRect::new(CGPoint::new(1920.0, 0.0), CGSize::new(2560.0, 1440.0)),
                ),
            ],
            CGPoint::new(0.0, 0.0),
        );
        let mv1 = inj.prepare_move_abs(1, 0.0, 0.0).unwrap();
        let mv2 = inj.prepare_move_abs(2, 0.0, 0.0).unwrap();
        assert_eq!((mv1.point.x, mv1.point.y), (0.0, 0.0));
        assert_eq!((mv2.point.x, mv2.point.y), (1920.0, 0.0));

        // User swaps primary to display 2: display 1 moves left to (-1920, 0).
        inj.update_display_bounds(vec![
            (
                1,
                CGRect::new(CGPoint::new(-1920.0, 0.0), CGSize::new(1920.0, 1080.0)),
            ),
            (
                2,
                CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(2560.0, 1440.0)),
            ),
        ]);
        let mv1_after = inj.prepare_move_abs(1, 0.0, 0.0).unwrap();
        let mv2_after = inj.prepare_move_abs(2, 0.0, 0.0).unwrap();
        assert_eq!((mv1_after.point.x, mv1_after.point.y), (-1920.0, 0.0));
        assert_eq!((mv2_after.point.x, mv2_after.point.y), (0.0, 0.0));
    }
}
