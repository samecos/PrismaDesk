//! Input, cursor, clipboard, and audio messages carried over the multiplexed UDP session.
//!
//! [`CursorFastUpdate`] travels over `ChannelKind::CursorFastPath`, while input batches, clipboard
//! payloads, and audio configuration travel inside `ControlMessage`. [`AudioPacket`] is sent over
//! `ChannelKind::AudioFrame` and shares `capture_pts_us` as the A/V synchronization reference with
//! video shards. These types are serialized with bincode, so field order and enum variant order are
//! compatibility-sensitive.

use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::{ProtoError, encode_bincode};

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

/// Outcome returned by a host for `ControlMessage::PasteText`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PasteTextStatus {
    /// Text was written to the remote clipboard and a full `Ctrl+V` chord was injected.
    Injected,
    /// Writing plain text to the remote clipboard failed explicitly; no paste key was injected.
    WriteFailed,
    /// Writing plain text to the remote clipboard had an unknown outcome; no paste key was injected.
    WriteUnknown,
    /// Foreground window, clipboard sequence, or emergency-release epoch changed after writing; no
    /// paste key was injected.
    TargetChanged,
    /// Plain text was written to the clipboard, but injecting `Ctrl+V` failed (held keys cleared).
    InjectFailed,
    /// Request was rejected (unauthenticated, empty/oversized/NUL text, unavailable input, or
    /// unsupported backend).
    Rejected,
}

/// Host operating system explicitly advertised in `AuthResult.host_gpu_name` capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostPlatform {
    /// Microsoft Windows host.
    Windows,
    /// Apple macOS host.
    MacOs,
    /// Linux host.
    Linux,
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
    /// Capture-stream generation. Zero means a legacy sender without generation information;
    /// values of at least one identify the capture stream that produced the packet. Legacy
    /// receivers ignore this trailing field and therefore do not provide generation isolation.
    #[serde(with = "generation_le")]
    pub generation: u32,
}

// Keep the generation tail fixed-width even though the standard bincode config uses varints.
mod generation_le {
    pub fn serialize<S>(value: &u32, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serde::Serialize::serialize(&value.to_le_bytes(), serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<u32, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let bytes = <[u8; 4] as serde::Deserialize>::deserialize(deserializer)?;
        Ok(u32::from_le_bytes(bytes))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct LegacyAudioPacketPrefix {
    sequence: u32,
    codec: AudioCodec,
    scope: AudioCaptureScope,
    sample_rate_hz: u32,
    channels: u8,
    frame_duration_us: u32,
    capture_pts_us: u64,
    payload: Vec<u8>,
}

/// Encodes an audio packet as its legacy prefix followed by a four-byte little-endian generation.
///
/// # Errors
///
/// Returns [`ProtoError::Encode`] if serialization fails.
pub fn encode_audio_packet(packet: &AudioPacket) -> Result<Bytes, ProtoError> {
    encode_bincode(packet)
}

/// Decodes a strict legacy audio prefix followed by either no tail or a four-byte generation.
///
/// Generation zero denotes a legacy sender. A legacy receiver ignores the four-byte tail when
/// decoding the old prefix, so it remains wire-compatible but cannot isolate old generations.
/// Truncated prefixes, partial generations, and all other tail lengths are errors; no decode
/// failure is reinterpreted as a legacy packet.
///
/// # Errors
///
/// Returns [`ProtoError::Decode`] for a malformed prefix or an invalid generation tail length.
pub fn decode_audio_packet(bytes: &[u8]) -> Result<AudioPacket, ProtoError> {
    let (prefix, consumed): (LegacyAudioPacketPrefix, usize) =
        bincode::serde::decode_from_slice(bytes, bincode::config::standard())
            .map_err(|e| ProtoError::Decode(e.to_string()))?;
    let tail = &bytes[consumed..];
    let generation = match tail.len() {
        0 => 0,
        4 => u32::from_le_bytes(tail.try_into().expect("four-byte generation tail")),
        other => {
            return Err(ProtoError::Decode(format!(
                "invalid audio generation tail length: {other}"
            )));
        }
    };
    Ok(AudioPacket {
        sequence: prefix.sequence,
        codec: prefix.codec,
        scope: prefix.scope,
        sample_rate_hz: prefix.sample_rate_hz,
        channels: prefix.channels,
        frame_duration_us: prefix.frame_duration_us,
        capture_pts_us: prefix.capture_pts_us,
        payload: prefix.payload,
        generation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode_bincode;

    // Hand-encoded with the legacy field order and bincode standard varint prefix encoding.
    const LEGACY_PACKET: &[u8] = &[
        0x07, 0x01, 0x01, 0x2a, 0xfb, 0x80, 0xbb, 0x02, 0xfb, 0x10, 0x27, 0xfc, 0x40, 0xe2, 0x01,
        0x00, 0x03, 0x11, 0x22, 0x33,
    ];

    fn expected_prefix() -> LegacyAudioPacketPrefix {
        LegacyAudioPacketPrefix {
            sequence: 7,
            codec: AudioCodec::PcmI16Lossless,
            scope: AudioCaptureScope::ProcessIsolated { root_pid: 42 },
            sample_rate_hz: 48_000,
            channels: 2,
            frame_duration_us: 10_000,
            capture_pts_us: 123_456,
            payload: vec![0x11, 0x22, 0x33],
        }
    }

    fn expected_packet(generation: u32) -> AudioPacket {
        let prefix = expected_prefix();
        AudioPacket {
            sequence: prefix.sequence,
            codec: prefix.codec,
            scope: prefix.scope,
            sample_rate_hz: prefix.sample_rate_hz,
            channels: prefix.channels,
            frame_duration_us: prefix.frame_duration_us,
            capture_pts_us: prefix.capture_pts_us,
            payload: prefix.payload,
            generation,
        }
    }

    #[test]
    fn legacy_fixed_audio_fixture_decodes_with_generation_zero() {
        let decoded = decode_audio_packet(LEGACY_PACKET).expect("decode legacy fixture");
        assert_eq!(decoded, expected_packet(0));
    }

    #[test]
    fn new_audio_fixture_is_legacy_prefix_plus_fixed_generation_tail() {
        let packet = expected_packet(0x0102_0304);
        let encoded = encode_audio_packet(&packet).expect("encode new fixture");
        assert_eq!(&encoded[..LEGACY_PACKET.len()], LEGACY_PACKET);
        assert_eq!(
            &encoded[LEGACY_PACKET.len()..],
            &0x0102_0304_u32.to_le_bytes()
        );

        let legacy: LegacyAudioPacketPrefix =
            decode_bincode(&encoded).expect("legacy decoder ignores generation tail");
        assert_eq!(legacy, expected_prefix());
        assert_eq!(
            decode_audio_packet(&encoded).expect("decode new fixture"),
            packet
        );
    }

    #[test]
    fn audio_generation_zero_roundtrip_uses_explicit_zero_tail() {
        let packet = expected_packet(0);
        let encoded = encode_audio_packet(&packet).expect("encode generation zero");
        assert_eq!(encoded.len(), LEGACY_PACKET.len() + 4);
        assert_eq!(&encoded[LEGACY_PACKET.len()..], &[0; 4]);
        assert_eq!(
            decode_audio_packet(&encoded).expect("decode generation zero"),
            packet
        );
    }

    #[test]
    fn malformed_audio_truncation_and_tail_garbage_are_rejected() {
        for end in 0..LEGACY_PACKET.len() {
            assert!(
                decode_audio_packet(&LEGACY_PACKET[..end]).is_err(),
                "truncated legacy prefix at {end} must fail"
            );
        }

        let generation = 0x0102_0304_u32.to_le_bytes();
        for tail_len in 1..4 {
            let mut truncated = LEGACY_PACKET.to_vec();
            truncated.extend_from_slice(&generation[..tail_len]);
            assert!(
                decode_audio_packet(&truncated).is_err(),
                "partial generation of {tail_len} bytes must fail"
            );
        }

        let encoded = encode_audio_packet(&expected_packet(9)).expect("encode new packet");
        for garbage_len in [1, 2, 3, 5, 8] {
            let mut legacy_with_garbage = LEGACY_PACKET.to_vec();
            legacy_with_garbage.extend(std::iter::repeat_n(0xa5, garbage_len));
            assert!(
                decode_audio_packet(&legacy_with_garbage).is_err(),
                "legacy prefix with {garbage_len} garbage bytes must fail"
            );

            let mut new_with_garbage = encoded.to_vec();
            new_with_garbage.extend(std::iter::repeat_n(0xa5, garbage_len));
            assert!(
                decode_audio_packet(&new_with_garbage).is_err(),
                "new packet with {garbage_len} garbage bytes must fail"
            );
        }
    }
}
