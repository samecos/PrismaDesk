//! Video-track configuration, shard headers, display descriptors, and encoder feedback messages.
//!
//! Video payloads travel over `ChannelKind::VideoShard` and begin with the fixed 34-byte
//! [`VideoShardHeader`], followed by the shard payload. Control-plane messages such as
//! [`VideoTrackConfig`], [`VirtualDisplayCommand`], and [`VideoFeedback`] are carried inside
//! `ControlMessage` and serialized with bincode, so field order and enum variant order are part of
//! the compatibility-sensitive wire contract.

use bytes::{Buf, BytesMut};
use serde::{Deserialize, Serialize};

use crate::{ProtoError, display_mapping::ClientMonitorSpec};

/// Hardware video codec negotiated between Windows Host and Client.
///
/// Variant order is serialized by serde and is compatibility-sensitive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VideoCodec {
    /// Primary cross-platform hardware 4:4:4 & Lossless standard (NVENC GM206+, Intel QSV, Apple VideoToolbox).
    Hevc,
    /// Next-gen codec; supports native YUV 4:4:4 on NVIDIA Blackwell (RTX 5070 Ti / RTX 50
    /// series) NVENC.
    Av1,
    /// Legacy compatibility fallback.
    H264,
}

/// Chroma pipeline strategy to guarantee sharp 1:1 subpixel text & UI edges across all GPUs/SoCs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ChromaFormat {
    /// Native single-stream hardware YUV 4:4:4 (HEVC RExt Main 4:4:4 / Blackwell AV1 High 4:4:4).
    Yuv444Native,
    /// Universal 4:4:4 fallback: GPU Compute Shader splits full 4:4:4 into two standard NV12 4:2:0 streams
    /// (Substream 0 = Y + even UV, Substream 1 = odd UV packed in Luma plane), reconstructed in client GPU shader.
    Yuv444DualNv12,
    /// Standard YUV 4:2:0 for low-bandwidth WAN connections.
    Yuv420,
    /// Lossless dirty-tile RGB/BGRA patch for static text/CAD perfection.
    LosslessDirtyTile,
}

/// Color bit depth and dynamic-range class of a video track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ColorBitDepth {
    /// 8-bit standard dynamic range.
    Bit8Sdr,
    /// 10-bit high dynamic range.
    Bit10Hdr,
}

/// Encoder quality and rate-control trade-off for a video track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EncodeQualityMode {
    /// True bit-exact hardware lossless (e.g., NVENC `NV_ENC_TUNING_INFO_LOSSLESS`, CQP=0) for LAN.
    HardwareLossless,
    /// Ultra-low-latency 4:4:4 (P1/P2 preset, low QP, Periodic Intra-Refresh + Static Lossless Tile refinement).
    VisualLossless444,
    /// Bandwidth-adaptive low-latency mode for WAN / Relay.
    AdaptiveWan,
}

/// Negotiated stream profile for a specific display or seamless window track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoTrackConfig {
    /// Logical video track identifier used by shards and feedback for this stream.
    pub track_id: u16,
    /// Identifier of the capture target; display tracks set this to the host display ID.
    pub target_id: u64,
    /// Codec used to encode the track.
    pub codec: VideoCodec,
    /// Chroma format and reconstruction strategy.
    pub chroma: ChromaFormat,
    /// Color bit depth of the encoded stream.
    pub bit_depth: ColorBitDepth,
    /// Encoder quality/rate-control mode.
    pub quality_mode: EncodeQualityMode,
    /// Encoded frame width in pixels.
    pub width: u32,
    /// Encoded frame height in pixels.
    pub height: u32,
    /// Target frame rate in frames per second.
    pub target_fps: u16,
    /// Maximum bitrate in kilobits per second.
    pub max_bitrate_kbps: u32,
    /// Use Periodic Intra-Refresh instead of large IDR keyframes to eliminate UDP burst jitter.
    pub intra_refresh: bool,
}

/// Fixed 34-byte binary header prefixed to each `ChannelKind::VideoShard` payload.
///
/// All integer fields are encoded big-endian in declaration order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoShardHeader {
    /// Logical monitor track or seamless window track ID.
    pub track_id: u16,
    /// 0 = Primary stream (or Native 4:4:4), 1 = Chroma auxiliary stream (Dual-NV12), 2 = Static Lossless Tile.
    pub substream_id: u8,
    /// Bit 0: Keyframe/IDR, Bit 1: Intra-refresh wave, Bit 2: End-of-frame marker, Bit 3: Parity (FEC) shard.
    pub frame_flags: u8,
    /// Frame identifier shared by all shards of one captured frame.
    pub frame_id: u32,
    /// Index of this shard within `[0, data_shards + parity_shards)`.
    pub shard_index: u16,
    /// Total data shards in this FEC group/frame.
    pub data_shards: u16,
    /// Total Reed-Solomon / GF(256) parity shards in this FEC group/frame.
    pub parity_shards: u16,
    /// Index of the FEC block this shard belongs to (`0` for frames that fit one block).
    pub fec_block_index: u8,
    /// Number of FEC blocks the frame is split into (`1` for frames that fit one block).
    pub fec_block_count: u8,
    /// Total data shards across all FEC blocks of the frame.
    pub frame_data_shards: u16,
    /// Exact byte length of this shard's unpadded data (needed for last data shard in FEC block).
    pub payload_len: u16,
    /// Frame capture-to-encode latency on Host GPU in microseconds.
    pub host_encode_us: u32,
    /// Codec + Chroma compact descriptor (`(codec as u8) << 4 | (chroma as u8)`).
    pub format_tag: u16,
    /// Shared host monotonic capture presentation timestamp in microseconds (for A/V & multi-monitor sync).
    pub capture_pts_us: u64,
}

impl VideoShardHeader {
    /// Encoded size of [`VideoShardHeader`] in bytes.
    pub const LEN: usize = 34;
    /// This shard belongs to a keyframe/IDR frame.
    pub const FLAG_KEYFRAME: u8 = 1 << 0;
    /// This shard belongs to an intra-refresh wave.
    pub const FLAG_INTRA_REFRESH: u8 = 1 << 1;
    /// This shard marks the end of the frame.
    pub const FLAG_END_OF_FRAME: u8 = 1 << 2;
    /// This shard is a Reed-Solomon/GF(256) FEC parity shard.
    pub const FLAG_FEC_PARITY: u8 = 1 << 3;

    /// Returns `true` if [`FLAG_FEC_PARITY`](Self::FLAG_FEC_PARITY) is set.
    pub fn is_parity(&self) -> bool {
        (self.frame_flags & Self::FLAG_FEC_PARITY) != 0
    }

    /// Returns `true` if [`FLAG_KEYFRAME`](Self::FLAG_KEYFRAME) is set.
    pub fn is_keyframe(&self) -> bool {
        (self.frame_flags & Self::FLAG_KEYFRAME) != 0
    }

    /// Encodes the 34-byte big-endian shard header into a stack array without heap allocation.
    pub fn encode_to_array(&self) -> [u8; Self::LEN] {
        // Wire layout (big-endian): track_id u16 | substream_id u8 | frame_flags u8 |
        // frame_id u32 | shard_index u16 | data_shards u16 | parity_shards u16 |
        // fec_block_index u8 | fec_block_count u8 | frame_data_shards u16 |
        // payload_len u16 | host_encode_us u32 | format_tag u16 | capture_pts_us u64.
        let mut buf = [0u8; Self::LEN];
        buf[0..2].copy_from_slice(&self.track_id.to_be_bytes());
        buf[2] = self.substream_id;
        buf[3] = self.frame_flags;
        buf[4..8].copy_from_slice(&self.frame_id.to_be_bytes());
        buf[8..10].copy_from_slice(&self.shard_index.to_be_bytes());
        buf[10..12].copy_from_slice(&self.data_shards.to_be_bytes());
        buf[12..14].copy_from_slice(&self.parity_shards.to_be_bytes());
        buf[14] = self.fec_block_index;
        buf[15] = self.fec_block_count;
        buf[16..18].copy_from_slice(&self.frame_data_shards.to_be_bytes());
        buf[18..20].copy_from_slice(&self.payload_len.to_be_bytes());
        buf[20..24].copy_from_slice(&self.host_encode_us.to_be_bytes());
        buf[24..26].copy_from_slice(&self.format_tag.to_be_bytes());
        buf[26..34].copy_from_slice(&self.capture_pts_us.to_be_bytes());
        buf
    }

    /// Appends the 34-byte big-endian shard header to `dst`.
    pub fn encode(&self, dst: &mut BytesMut) {
        dst.extend_from_slice(&self.encode_to_array());
    }

    /// Decodes a shard header from the first [`LEN`](Self::LEN) bytes of `src`.
    ///
    /// The encoded fields are big-endian; bytes after the header are ignored.
    ///
    /// # Errors
    ///
    /// Returns [`ProtoError::BufferTooShort`] when `src` is shorter than 34 bytes.
    pub fn decode(mut src: &[u8]) -> Result<Self, ProtoError> {
        if src.len() < Self::LEN {
            return Err(ProtoError::BufferTooShort {
                expected: Self::LEN,
                actual: src.len(),
            });
        }
        Ok(Self {
            track_id: src.get_u16(),
            substream_id: src.get_u8(),
            frame_flags: src.get_u8(),
            frame_id: src.get_u32(),
            shard_index: src.get_u16(),
            data_shards: src.get_u16(),
            parity_shards: src.get_u16(),
            fec_block_index: src.get_u8(),
            fec_block_count: src.get_u8(),
            frame_data_shards: src.get_u16(),
            payload_len: src.get_u16(),
            host_encode_us: src.get_u32(),
            format_tag: src.get_u16(),
            capture_pts_us: src.get_u64(),
        })
    }
}

/// Dirty rectangle in signed surface pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirtyRect {
    /// Horizontal origin of the dirty region in pixels.
    pub x: i32,
    /// Vertical origin of the dirty region in pixels.
    pub y: i32,
    /// Width of the dirty region in pixels.
    pub width: u32,
    /// Height of the dirty region in pixels.
    pub height: u32,
}

/// Physical or IDD Virtual Display descriptor on the Windows Host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayDescriptor {
    /// Host-assigned display identifier.
    pub display_id: u32,
    /// Human-readable display name.
    pub name: String,
    /// Name of the GPU adapter driving the display.
    pub gpu_adapter_name: String,
    /// Whether this display is the host's primary display.
    pub is_primary: bool,
    /// True if backed by PrismaDesk's Indirect Display Driver (IDD) virtual monitor.
    pub is_virtual_idd: bool,
    /// True if reserved as an offscreen sandbox monitor for Seamless RemoteApp isolation.
    pub is_seamless_sandbox: bool,
    /// Horizontal position in signed virtual-desktop coordinates.
    pub desktop_x: i32,
    /// Vertical position in signed virtual-desktop coordinates.
    pub desktop_y: i32,
    /// Display width in pixels.
    pub width: u32,
    /// Display height in pixels.
    pub height: u32,
    /// Refresh rate in hertz.
    pub refresh_hz: u16,
    /// DPI scaling percentage (100 = 100%).
    pub dpi_scale_percent: u16,
    /// Whether HDR is enabled for this display.
    pub hdr_enabled: bool,
}

/// Current display topology reported by the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayTopology {
    /// Displays included in the topology.
    pub displays: Vec<DisplayDescriptor>,
    /// Whether physical host monitors are currently blanked for remote privacy mode.
    pub privacy_blank_screen: bool,
}

/// Desired client-side display geometry & refresh rate to match on the Host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientDisplaySpec {
    /// Client display index identifying the requested display.
    pub display_index: u32,
    /// Requested display width in pixels.
    pub width: u32,
    /// Requested display height in pixels.
    pub height: u32,
    /// Requested refresh rate in hertz.
    pub refresh_hz: u16,
    /// Requested DPI scaling percentage (100 = 100%).
    pub dpi_scale_percent: u16,
}

/// Client request to create/resize/remove virtual displays, configure Host Privacy Mode, or map
/// client display modes and layout onto the Host.
///
/// Variant order is part of the bincode wire contract: new variants must be appended so existing
/// discriminants, including `MatchClientDisplays`, remain unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VirtualDisplayCommand {
    /// Creates a host virtual display with the requested mode.
    CreateMonitor {
        /// Display width in pixels.
        width: u32,
        /// Display height in pixels.
        height: u32,
        /// Refresh rate in hertz.
        refresh_hz: u16,
        /// DPI scaling percentage (100 = 100%).
        dpi_scale_percent: u16,
        /// Whether HDR should be enabled.
        hdr: bool,
        /// Whether the monitor is reserved as a seamless-app sandbox.
        for_seamless_sandbox: bool,
    },
    /// Resizes an existing host virtual display to a new mode.
    ResizeMonitor {
        /// Host display identifier to resize.
        display_id: u32,
        /// New display width in pixels.
        width: u32,
        /// New display height in pixels.
        height: u32,
        /// New refresh rate in hertz.
        refresh_hz: u16,
        /// New DPI scaling percentage (100 = 100%).
        dpi_scale_percent: u16,
    },
    /// Removes a host virtual display.
    RemoveMonitor {
        /// Host display identifier to remove.
        display_id: u32,
    },
    /// Enables or disables blanking of physical host monitors.
    SetPrivacyBlankPhysicalMonitors {
        /// Whether physical host monitors should be blanked.
        enabled: bool,
    },
    /// Full Host Privacy Mode: `WDA_EXCLUDEFROMCAPTURE` black curtain overlays across physical screens,
    /// physical host keyboard/mouse lockout (`PRISMA_INJECTED_MAGIC` pass-through), and optional local mute.
    SetPrivacyMode {
        /// Whether physical monitors are blanked from capture.
        blank_physical_monitors: bool,
        /// Whether physical keyboard and mouse input is blocked.
        block_physical_input: bool,
        /// Whether local host speakers are muted.
        mute_local_speakers: bool,
    },
    /// Legacy request to match host output modes to client screens in list order.
    /// This command has no layout fields or per-screen mapping report.
    MatchClientDisplays {
        /// Desired modes for the client's displays.
        specs: Vec<ClientDisplaySpec>,
        /// Restore the host's original display modes when the session ends.
        restore_on_disconnect: bool,
    },
    /// Request a mapping from the client's full layout to available host outputs.
    ///
    /// Each display has an independent mode and signed position. The host can use
    /// physical or virtual outputs and reports the actual result for each screen in
    /// `DisplayMappingReport`.
    ReconcileClientDisplays {
        /// Request identifier echoed in the resulting `DisplayMappingReport`.
        request_id: u64,
        /// Complete target display topology.
        displays: Vec<ClientMonitorSpec>,
        /// Restore the host's original topology when the session ends.
        restore_on_disconnect: bool,
    },
}

/// Per-codec 4:2:0 decode capability declared by a client that cannot rely on the H.264 baseline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Chroma420Caps {
    /// Client can decode H.264 4:2:0.
    pub h264: bool,
    /// Client can decode HEVC 4:2:0.
    pub hevc: bool,
    /// Client can decode AV1 4:2:0.
    pub av1: bool,
}

/// Client -> Host real-time decoder feedback (Selective NACK & Reference Frame Invalidation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoFeedback {
    /// Request immediate retransmission of missing shards before FEC recovery window expires.
    SelectiveNack {
        /// Track containing the missing shards.
        track_id: u16,
        /// Frame containing the missing shards.
        frame_id: u32,
        /// Shard indices to retransmit.
        missing_shards: Vec<u16>,
    },
    /// Substream-aware Selective NACK (disambiguates Dual-NV12 substream 0 vs substream 1).
    SelectiveNackSubstream {
        /// Track containing the missing shards.
        track_id: u16,
        /// Substream with missing shards (`0` primary, `1` Dual-NV12 auxiliary, `2` lossless tile).
        substream_id: u8,
        /// Frame containing the missing shards.
        frame_id: u32,
        /// Shard indices to retransmit.
        missing_shards: Vec<u16>,
    },
    /// Explicitly request an immediate IDR keyframe for `track_id`.
    RequestKeyframe {
        /// Track that must emit an IDR keyframe.
        track_id: u16,
    },
    /// Notify NVENC/QSV to invalidate damaged reference frames (`nvEncInvalidateRefFrames`)
    /// and encode a clean predicted frame from an earlier known-good reference without full IDR stall.
    InvalidateReferenceFrame {
        /// Track containing the damaged reference.
        track_id: u16,
        /// Frame identifier that was damaged.
        damaged_frame_id: u32,
        /// Earlier known-good reference frame identifier.
        last_good_frame_id: u32,
    },
    /// Receiver decoder capability advertisement.
    ClientCodecCapabilities {
        /// Whether the client supports hardware HEVC 4:4:4 decoding.
        supports_hevc_444_hw: bool,
        /// Whether the client supports hardware AV1 4:4:4 decoding.
        supports_av1_444_hw: bool,
        /// Whether the client can reconstruct Dual-NV12 4:4:4 with a GPU shader.
        supports_dual_nv12_shader: bool,
        /// Whether the client supports HDR10 output.
        supports_hdr10: bool,
        /// Maximum display refresh rate supported by the client in hertz.
        max_refresh_hz: u16,
    },
    /// Extended decoder capability advertisement carrying per-codec 4:2:0 decode support.
    ClientCodecCapabilitiesV2 {
        /// Whether the client supports hardware HEVC 4:4:4 decoding.
        supports_hevc_444_hw: bool,
        /// Whether the client supports hardware AV1 4:4:4 decoding.
        supports_av1_444_hw: bool,
        /// Whether the client can reconstruct Dual-NV12 4:4:4 with a GPU shader.
        supports_dual_nv12_shader: bool,
        /// Whether the client supports HDR10 output.
        supports_hdr10: bool,
        /// Maximum display refresh rate supported by the client in hertz.
        max_refresh_hz: u16,
        /// Per-codec 4:2:0 decode support declared by the client.
        supports_420: Chroma420Caps,
    },
    /// Dynamic controller-driven bitrate budget, frame-rate cap, and chroma preference (`;caps=streamctrlv1`).
    StreamControl {
        /// Total net video encoder bitrate budget across active tracks in kbps (`0` = host default).
        max_total_bitrate_kbps: u32,
        /// Target maximum frame rate in Hz (`0` = use capability refresh ceiling).
        target_fps: u16,
        /// Requested encode quality tier.
        quality_mode: EncodeQualityMode,
        /// Prefer 4:2:0 chroma subsampling even when 4:4:4 hardware is available.
        prefer_yuv420: bool,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ControlMessage, decode_bincode, encode_bincode};

    #[test]
    fn client_codec_capabilities_v2_roundtrips_and_is_appended_last() {
        let legacy = VideoFeedback::ClientCodecCapabilities {
            supports_hevc_444_hw: true,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: true,
            supports_hdr10: false,
            max_refresh_hz: 120,
        };
        let legacy_bytes = encode_bincode(&legacy).expect("encode legacy capabilities");
        // `ClientCodecCapabilities` stays at variant index 4; appending V2 after it cannot
        // renumber any existing feedback message.
        assert_eq!(legacy_bytes[0], 4);
        assert_eq!(
            decode_bincode::<VideoFeedback>(&legacy_bytes).expect("decode legacy capabilities"),
            legacy
        );

        let extended = VideoFeedback::ClientCodecCapabilitiesV2 {
            supports_hevc_444_hw: false,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: false,
            supports_hdr10: false,
            max_refresh_hz: 144,
            supports_420: Chroma420Caps {
                h264: false,
                hevc: true,
                av1: false,
            },
        };
        let bytes = encode_bincode(&extended).expect("encode extended capabilities");
        assert_eq!(bytes[0], 5);
        assert_eq!(
            decode_bincode::<VideoFeedback>(&bytes).expect("decode extended capabilities"),
            extended
        );

        // Same Client -> Host direction as the legacy advertisement.
        let control = ControlMessage::VideoFeedback(extended);
        assert!(control.is_client_to_host_only());
        assert!(!control.is_host_to_client_allowed());
        assert!(control.requires_authenticated_session());
    }

    #[test]
    fn stream_control_roundtrips_at_appended_discriminant_6() {
        let msg = VideoFeedback::StreamControl {
            max_total_bitrate_kbps: 14_787,
            target_fps: 60,
            quality_mode: EncodeQualityMode::AdaptiveWan,
            prefer_yuv420: true,
        };
        let bytes = encode_bincode(&msg).expect("encode stream control");
        assert_eq!(bytes[0], 6);
        assert_eq!(
            decode_bincode::<VideoFeedback>(&bytes).expect("decode stream control"),
            msg
        );
        let control = ControlMessage::VideoFeedback(msg);
        assert!(control.is_client_to_host_only());
        assert!(!control.is_host_to_client_allowed());
        assert!(control.requires_authenticated_session());
    }
}
