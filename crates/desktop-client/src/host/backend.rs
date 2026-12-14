//! Platform boundary of the host side: screen capture, video encoding and input injection.
//!
//! Everything above this trait (signaling, session protocol, FEC, retransmission) is shared by
//! all platforms; Windows and macOS each provide one implementation.

use bytes::Bytes;
use prismadesk_proto::{
    ChromaFormat, ColorBitDepth, CursorFastUpdate, DisplayTopology, EncodeQualityMode, InputEvent,
    VideoCodec,
};

/// Decoder capabilities the connecting side advertises.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientCaps {
    pub supports_hevc_444_hw: bool,
    pub supports_av1_444_hw: bool,
    pub supports_dual_nv12_shader: bool,
    pub supports_hdr10: bool,
    pub max_refresh_hz: u16,
}

impl Default for ClientCaps {
    /// Conservative until the peer states what it can decode.
    fn default() -> Self {
        Self {
            supports_hevc_444_hw: false,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: false,
            supports_hdr10: false,
            max_refresh_hz: 60,
        }
    }
}

/// What one display's encoder is configured to produce; sent to the peer as `VideoTrackConfig`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackProfile {
    pub codec: VideoCodec,
    pub chroma: ChromaFormat,
    pub bit_depth: ColorBitDepth,
    pub quality_mode: EncodeQualityMode,
    pub width: u32,
    pub height: u32,
    pub target_fps: u16,
    pub max_bitrate_kbps: u32,
    pub intra_refresh: bool,
}

/// One encoded frame of one display. Dual-NV12 produces two of these (substream 0 and 1).
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub substream_id: u8,
    pub frame_id: u32,
    pub is_keyframe: bool,
    pub is_intra_refresh: bool,
    pub host_encode_us: u32,
    /// `(codec << 4) | chroma` as carried in `VideoShardHeader::format_tag`.
    pub format_tag: u16,
    /// Annex-B bitstream (start-code delimited) for H.264 / HEVC.
    pub bitstream: Bytes,
}

/// Wire `format_tag` for a codec / chroma pair.
pub fn format_tag(codec: VideoCodec, chroma: ChromaFormat) -> u16 {
    let c: u16 = match codec {
        VideoCodec::Hevc => 0,
        VideoCodec::Av1 => 1,
        VideoCodec::H264 => 2,
    };
    let ch: u16 = match chroma {
        ChromaFormat::Yuv444Native => 0,
        ChromaFormat::Yuv444DualNv12 => 1,
        ChromaFormat::Yuv420 => 2,
        ChromaFormat::LosslessDirtyTile => 3,
    };
    (c << 4) | ch
}

/// Capture + encode + input for the machine this client runs on.
///
/// All methods run on one dedicated media thread, so implementations need not be `Sync` and may
/// keep thread-affine GPU objects.
pub trait HostBackend: Send {
    /// Human-readable encoder / GPU name shown on the connecting side.
    fn name(&self) -> String;

    /// Displays that can be streamed.
    fn topology(&self) -> DisplayTopology;

    /// Creates the encoder for `display_id`, or reconfigures it when it already exists.
    /// `caps` is what the peer can decode; the result is what was actually chosen.
    fn configure_track(
        &mut self,
        display_id: u32,
        caps: ClientCaps,
        quality: EncodeQualityMode,
        target_fps: u16,
        max_bitrate_kbps: u32,
    ) -> Result<TrackProfile, String>;

    /// Drops the encoder of `display_id`.
    fn close_track(&mut self, display_id: u32);

    /// Captures the newest frame of `display_id` and encodes it. An empty result means the
    /// screen did not change within `timeout_ms`.
    fn capture_and_encode(
        &mut self,
        display_id: u32,
        timeout_ms: u32,
    ) -> Result<Vec<EncodedFrame>, String>;

    /// Takes the newest 0ms fast-path cursor update for `display_id`, if any.
    fn take_cursor(&mut self, _display_id: u32) -> Option<CursorFastUpdate> {
        None
    }

    /// Makes the next encoded frame of `display_id` a keyframe.
    fn force_keyframe(&mut self, display_id: u32);

    /// Asks the encoder to stop referencing `damaged_frame_id` (peer lost it).
    fn invalidate_reference(&mut self, display_id: u32, damaged_frame_id: u32, last_good_frame_id: u32);

    /// Injects remote mouse / keyboard events into the local desktop session.
    fn inject_input(&mut self, events: &[InputEvent]) -> Result<(), String>;

    /// How many input events have been injected so far (diagnostics).
    fn injected_input_count(&self) -> u64 {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_tags_match_the_wire_layout() {
        assert_eq!(format_tag(VideoCodec::Hevc, ChromaFormat::Yuv420), 2);
        assert_eq!(format_tag(VideoCodec::H264, ChromaFormat::Yuv420), 0x22);
        assert_eq!(format_tag(VideoCodec::Av1, ChromaFormat::Yuv444Native), 0x10);
        assert_eq!(format_tag(VideoCodec::Hevc, ChromaFormat::Yuv444DualNv12), 1);
    }
}
