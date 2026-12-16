//! Input, cursor, clipboard, and audio messages carried over the multiplexed UDP session.
//!
//! [`CursorFastUpdate`] travels over `ChannelKind::CursorFastPath`, while input batches, clipboard
//! payloads, and audio configuration travel inside `ControlMessage`. [`AudioPacket`] is sent over
//! `ChannelKind::AudioFrame` and shares `capture_pts_us` as the A/V synchronization reference with
//! video shards. These types are serialized with bincode, so field order and enum variant order are
//! compatibility-sensitive.

use serde::{Deserialize, Serialize};

/// Pixel layout of a cursor bitmap stored in [`CursorShapePayload`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CursorPixelFormat {
    /// Pre-multiplied RGBA8888 cursor image.
    Rgba8,
    /// Classic Win32 monochrome AND/XOR mask cursor (for I-beam text cursor invert fidelity).
    MonochromeAndXor,
    /// Masked color RGBA8 + XOR invert bit.
    MaskedColor,
}

/// Sent over `ChannelKind::CursorFastPath` so the client updates the local OS hardware cursor with
/// minimal latency.
///
/// The shape bitmap is omitted (`shape: None`) whenever `shape_hash` matches a cursor already
/// cached by the client; the client then reuses its cached bitmap for that hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorFastUpdate {
    /// Display ID or seamless `window_id` to which coordinates are relative.
    pub surface_id: u64,
    /// Cursor x coordinate relative to `surface_id`.
    pub x: i32,
    /// Cursor y coordinate relative to `surface_id`.
    pub y: i32,
    /// Whether the cursor is currently visible.
    pub visible: bool,
    /// Hash of the cursor shape used for client-side caching.
    pub shape_hash: u64,
    /// Optional shape payload; `None` when the client already has this `shape_hash` cached.
    pub shape: Option<CursorShapePayload>,
}

/// Bitmap and hotspot for a cursor shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorShapePayload {
    /// Pixel format of `pixels`.
    pub format: CursorPixelFormat,
    /// Cursor bitmap width in pixels.
    pub width: u16,
    /// Cursor bitmap height in pixels.
    pub height: u16,
    /// Horizontal hotspot offset in pixels from the bitmap's left edge.
    pub hotspot_x: u16,
    /// Vertical hotspot offset in pixels from the bitmap's top edge.
    pub hotspot_y: u16,
    /// Packed pixel data in `format`.
    pub pixels: Vec<u8>,
}

/// Mouse button identifier used by pointer and button events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    /// Left mouse button.
    Left,
    /// Right mouse button.
    Right,
    /// Middle mouse button.
    Middle,
    /// Back (browser navigation) mouse button.
    Back,
    /// Forward (browser navigation) mouse button.
    Forward,
}

/// Lifecycle phase of a touch or stylus pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TouchPhase {
    /// Pointer made contact.
    Down,
    /// Pointer moved while in contact.
    Move,
    /// Pointer lifted from contact.
    Up,
    /// Pointer gesture was cancelled.
    Cancel,
}

/// Multi-platform input injection events (Desktop mouse/keyboard, Mobile touch, iPad Apple Pencil stylus, IME).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum InputEvent {
    /// Normalized `[0.0, 1.0]` pointer position relative to target monitor or seamless `window_id`.
    MouseMoveAbsolute {
        /// Target display or seamless window surface ID.
        surface_id: u64,
        /// Normalized horizontal position in `[0.0, 1.0]`.
        norm_x: f32,
        /// Normalized vertical position in `[0.0, 1.0]`.
        norm_y: f32,
    },
    /// Raw unaccelerated relative delta (for CAD/3D/FPS camera locking).
    MouseMoveRelative {
        /// Horizontal delta.
        dx: i32,
        /// Vertical delta.
        dy: i32,
    },
    /// Presses or releases a mouse button on a surface.
    MouseButton {
        /// Target display or seamless window surface ID.
        surface_id: u64,
        /// Button being changed.
        button: MouseButton,
        /// `true` for press, `false` for release.
        pressed: bool,
    },
    /// High-precision smooth trackpad / wheel scrolling.
    MouseWheel {
        /// Target display or seamless window surface ID.
        surface_id: u64,
        /// Horizontal scroll delta.
        delta_x: f32,
        /// Vertical scroll delta.
        delta_y: f32,
        /// Whether `delta_x` and `delta_y` are pixel-precise values.
        is_pixel_precise: bool,
    },
    /// Hardware scancode and virtual-key code for layout-independent shortcuts & games.
    KeyboardKey {
        /// Hardware scan code.
        scancode: u16,
        /// Virtual-key code.
        vk_code: u16,
        /// `true` for key down, `false` for key up.
        pressed: bool,
        /// Whether the key is an extended key.
        is_extended: bool,
    },
    /// Direct Unicode text injection (`KEYEVENTF_UNICODE`) for seamless local IME typing on Mac/iOS/Android.
    UnicodeText {
        /// Text to inject as Unicode key events.
        text: String,
    },
    /// Multi-touch finger event for iPad/Android direct-touch mode (`InjectSyntheticPointerInput`).
    TouchPoint {
        /// Target display or seamless window surface ID.
        surface_id: u64,
        /// Identifier distinguishing simultaneous touch pointers.
        pointer_id: u32,
        /// Touch contact phase.
        phase: TouchPhase,
        /// Normalized horizontal position in `[0.0, 1.0]`.
        norm_x: f32,
        /// Normalized vertical position in `[0.0, 1.0]`.
        norm_y: f32,
    },
    /// Stylus / Apple Pencil pressure & tilt event (`PT_PEN`).
    StylusPen {
        /// Target display or seamless window surface ID.
        surface_id: u64,
        /// Stylus contact phase.
        phase: TouchPhase,
        /// Normalized horizontal position in `[0.0, 1.0]`.
        norm_x: f32,
        /// Normalized vertical position in `[0.0, 1.0]`.
        norm_y: f32,
        /// Stylus pressure value.
        pressure: f32,
        /// Horizontal stylus tilt value.
        tilt_x: f32,
        /// Vertical stylus tilt value.
        tilt_y: f32,
        /// Whether the stylus barrel button is pressed.
        barrel_button: bool,
        /// Whether the stylus is in eraser mode.
        eraser: bool,
    },
    /// Atomic fail-safe release of all depressed keys and mouse buttons injected by this session.
    ReleaseAllKeys,
}

/// Asymmetric clipboard security policy enforced on the Controller Client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ClipboardPolicy {
    /// Clipboard synchronization disabled in both directions.
    Disabled,
    /// Client can push local clipboard to Host; Host cannot modify Client clipboard.
    ClientToHostOnly,
    /// Host announces clipboard availability via `ClipboardOffer`, and Client only pulls on explicit operator action.
    ExplicitPullFromHost,
    /// Automatic two-way sanitized clipboard synchronization (Text/HTML/PNG within size limit).
    #[default]
    Bidirectional,
}

/// Clipboard format advertised in clipboard offers and requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ClipboardFormatKind {
    /// UTF-8 plain text.
    PlainText,
    /// HTML markup.
    Html,
    /// PNG-encoded image bytes.
    ImagePng,
}

/// Clipboard data transferred between client and host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardPayload {
    /// Plain-text clipboard content.
    PlainText(String),
    /// HTML clipboard content.
    Html(String),
    /// PNG image bytes.
    ImagePng(Vec<u8>),
    /// Virtual file drop list metadata (actual bytes streamed on demand).
    FileDropOffer {
        /// Identifier correlating the file offer and transfer.
        transfer_id: u64,
        /// Metadata for each offered file.
        files: Vec<DroppedFileMeta>,
    },
}

/// Metadata for one file in a [`ClipboardPayload::FileDropOffer`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DroppedFileMeta {
    /// Path relative to the drop root.
    pub relative_path: String,
    /// File size in bytes.
    pub size_bytes: u64,
}

/// Audio encoding carried by [`AudioPacket`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioCodec {
    /// Low-latency Opus (5ms/10ms frames, 128-256kbps stereo or 5.1 surround).
    Opus,
    /// Uncompressed 16-bit PCM for bit-exact LAN studio audio.
    PcmI16Lossless,
}

/// Source of captured audio for an [`AudioPacket`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioCaptureScope {
    /// WASAPI default render endpoint loopback (with virtual endpoint fallback when headless).
    SystemGlobal,
    /// Windows 10/11 WASAPI Process Loopback (`AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS`) for Seamless
    /// App mode.
    ProcessIsolated {
        /// Root process ID whose process-tree audio is captured.
        root_pid: u32,
    },
    /// Reverse audio: Client microphone -> Host virtual microphone.
    ClientMicrophoneReverse,
}

/// Audio packet carried over `ChannelKind::AudioFrame`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioPacket {
    /// Sequence number of this audio packet.
    pub sequence: u32,
    /// Encoding of `payload`.
    pub codec: AudioCodec,
    /// Capture scope that produced this packet.
    pub scope: AudioCaptureScope,
    /// Sample rate in hertz.
    pub sample_rate_hz: u32,
    /// Number of interleaved audio channels.
    pub channels: u8,
    /// Duration of this audio frame in microseconds.
    pub frame_duration_us: u32,
    /// Shared host monotonic capture presentation timestamp in microseconds (locked to `VideoShardHeader.capture_pts_us`).
    pub capture_pts_us: u64,
    /// Encoded audio bytes. For `PcmI16Lossless`, interleaved little-endian 16-bit PCM samples.
    pub payload: Vec<u8>,
}
