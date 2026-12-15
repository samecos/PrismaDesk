use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CursorPixelFormat {
    /// Pre-multiplied RGBA8888 cursor image.
    Rgba8,
    /// Classic Win32 monochrome AND/XOR mask cursor (for I-beam text cursor invert fidelity).
    MonochromeAndXor,
    /// Masked color RGBA8 + XOR invert bit.
    MaskedColor,
}

/// Sent over `ChannelKind::CursorFastPath` so the client updates local OS hardware cursor at 0ms lag.
/// Shape bitmap is omitted (`shape_bitmap: None`) whenever `shape_hash` matches the client's cached cursor!
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorFastUpdate {
    /// Display ID or seamless `window_id` to which coordinates are relative.
    pub surface_id: u64,
    pub x: i32,
    pub y: i32,
    pub visible: bool,
    pub shape_hash: u64,
    pub shape: Option<CursorShapePayload>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorShapePayload {
    pub format: CursorPixelFormat,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub pixels: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TouchPhase {
    Down,
    Move,
    Up,
    Cancel,
}

/// Multi-platform input injection events (Desktop mouse/keyboard, Mobile touch, iPad Apple Pencil stylus, IME).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum InputEvent {
    /// Normalized `[0.0, 1.0]` pointer position relative to target monitor or seamless `window_id`.
    MouseMoveAbsolute {
        surface_id: u64,
        norm_x: f32,
        norm_y: f32,
    },
    /// Raw unaccelerated relative delta (for CAD/3D/FPS camera locking).
    MouseMoveRelative {
        dx: i32,
        dy: i32,
    },
    MouseButton {
        surface_id: u64,
        button: MouseButton,
        pressed: bool,
    },
    /// High-precision smooth trackpad / wheel scrolling.
    MouseWheel {
        surface_id: u64,
        delta_x: f32,
        delta_y: f32,
        is_pixel_precise: bool,
    },
    /// Hardware scancode + USB HID usage for layout-independent shortcuts & games.
    KeyboardKey {
        scancode: u16,
        vk_code: u16,
        pressed: bool,
        is_extended: bool,
    },
    /// Direct Unicode text injection (`KEYEVENTF_UNICODE`) for seamless local IME typing on Mac/iOS/Android.
    UnicodeText {
        text: String,
    },
    /// Multi-touch finger event for iPad/Android direct-touch mode (`InjectSyntheticPointerInput`).
    TouchPoint {
        surface_id: u64,
        pointer_id: u32,
        phase: TouchPhase,
        norm_x: f32,
        norm_y: f32,
    },
    /// Stylus / Apple Pencil pressure & tilt event (`PT_PEN`).
    StylusPen {
        surface_id: u64,
        phase: TouchPhase,
        norm_x: f32,
        norm_y: f32,
        pressure: f32,
        tilt_x: f32,
        tilt_y: f32,
        barrel_button: bool,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ClipboardFormatKind {
    PlainText,
    Html,
    ImagePng,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardPayload {
    PlainText(String),
    Html(String),
    ImagePng(Vec<u8>),
    /// Virtual file drop list metadata (actual bytes streamed on demand).
    FileDropOffer {
        transfer_id: u64,
        files: Vec<DroppedFileMeta>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DroppedFileMeta {
    pub relative_path: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioCodec {
    /// Low-latency Opus (5ms/10ms frames, 128-256kbps stereo or 5.1 surround).
    Opus,
    /// Uncompressed 16-bit/32-bit PCM for bit-exact LAN studio audio.
    PcmI16Lossless,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioCaptureScope {
    /// WASAPI default render endpoint loopback (with virtual endpoint fallback when headless).
    SystemGlobal,
    /// Windows 10/11 WASAPI Process Loopback (`AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS`) for Seamless App mode!
    ProcessIsolated { root_pid: u32 },
    /// Reverse audio: Client microphone -> Host virtual microphone.
    ClientMicrophoneReverse,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioPacket {
    pub sequence: u32,
    pub codec: AudioCodec,
    pub scope: AudioCaptureScope,
    pub sample_rate_hz: u32,
    pub channels: u8,
    pub frame_duration_us: u32,
    /// Shared host monotonic capture presentation timestamp in microseconds (locked to `VideoShardHeader.capture_pts_us`).
    pub capture_pts_us: u64,
    pub payload: Vec<u8>,
}
