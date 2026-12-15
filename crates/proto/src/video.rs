use bytes::{Buf, BufMut, BytesMut};
use serde::{Deserialize, Serialize};

use crate::{ProtoError, display_mapping::ClientMonitorSpec};

/// Hardware video codec negotiated between Windows Host and Client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VideoCodec {
    /// Primary cross-platform hardware 4:4:4 & Lossless standard (NVENC GM206+, Intel QSV, Apple VideoToolbox).
    Hevc,
    /// Next-gen codec; supports native YUV 4:4:4 on NVIDIA Blackwell (RTX 5070 Ti / RTX 50 series) NVENC!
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ColorBitDepth {
    Bit8Sdr,
    Bit10Hdr,
}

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
    pub track_id: u16,
    pub target_id: u64,
    pub codec: VideoCodec,
    pub chroma: ChromaFormat,
    pub bit_depth: ColorBitDepth,
    pub quality_mode: EncodeQualityMode,
    pub width: u32,
    pub height: u32,
    pub target_fps: u16,
    pub max_bitrate_kbps: u32,
    /// Use Periodic Intra-Refresh instead of large IDR keyframes to eliminate UDP burst jitter.
    pub intra_refresh: bool,
}

/// Fixed 34-byte binary header prepended to each `ChannelKind::VideoShard` payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoShardHeader {
    /// Logical monitor track or seamless window track ID.
    pub track_id: u16,
    /// 0 = Primary stream (or Native 4:4:4), 1 = Chroma auxiliary stream (Dual-NV12), 2 = Static Lossless Tile.
    pub substream_id: u8,
    /// Bit 0: Keyframe/IDR, Bit 1: Intra-refresh wave, Bit 2: End-of-frame marker, Bit 3: Parity (FEC) shard.
    pub frame_flags: u8,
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
    pub const LEN: usize = 34;
    pub const FLAG_KEYFRAME: u8 = 1 << 0;
    pub const FLAG_INTRA_REFRESH: u8 = 1 << 1;
    pub const FLAG_END_OF_FRAME: u8 = 1 << 2;
    pub const FLAG_FEC_PARITY: u8 = 1 << 3;

    pub fn is_parity(&self) -> bool {
        (self.frame_flags & Self::FLAG_FEC_PARITY) != 0
    }

    pub fn is_keyframe(&self) -> bool {
        (self.frame_flags & Self::FLAG_KEYFRAME) != 0
    }

    pub fn encode(&self, dst: &mut BytesMut) {
        dst.reserve(Self::LEN);
        dst.put_u16(self.track_id);
        dst.put_u8(self.substream_id);
        dst.put_u8(self.frame_flags);
        dst.put_u32(self.frame_id);
        dst.put_u16(self.shard_index);
        dst.put_u16(self.data_shards);
        dst.put_u16(self.parity_shards);
        dst.put_u8(self.fec_block_index);
        dst.put_u8(self.fec_block_count);
        dst.put_u16(self.frame_data_shards);
        dst.put_u16(self.payload_len);
        dst.put_u32(self.host_encode_us);
        dst.put_u16(self.format_tag);
        dst.put_u64(self.capture_pts_us);
    }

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirtyRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Physical or IDD Virtual Display descriptor on the Windows Host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayDescriptor {
    pub display_id: u32,
    pub name: String,
    pub gpu_adapter_name: String,
    pub is_primary: bool,
    /// True if backed by PrismaDesk's Indirect Display Driver (IDD) virtual monitor.
    pub is_virtual_idd: bool,
    /// True if reserved as an offscreen sandbox monitor for Seamless RemoteApp isolation.
    pub is_seamless_sandbox: bool,
    pub desktop_x: i32,
    pub desktop_y: i32,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
    pub dpi_scale_percent: u16,
    pub hdr_enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayTopology {
    pub displays: Vec<DisplayDescriptor>,
    /// Whether physical host monitors are currently blanked for remote privacy mode.
    pub privacy_blank_screen: bool,
}

/// Desired client-side display geometry & refresh rate to match on the Host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientDisplaySpec {
    pub display_index: u32,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
    pub dpi_scale_percent: u16,
}

/// Client request to dynamically plug/resize/unplug a virtual display (e.g. matching iPad Pro 2732x2048 @ 120Hz
/// or a heterogeneous set of desktop screens) and configure Host Privacy Mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VirtualDisplayCommand {
    CreateMonitor {
        width: u32,
        height: u32,
        refresh_hz: u16,
        dpi_scale_percent: u16,
        hdr: bool,
        for_seamless_sandbox: bool,
    },
    ResizeMonitor {
        display_id: u32,
        width: u32,
        height: u32,
        refresh_hz: u16,
        dpi_scale_percent: u16,
    },
    RemoveMonitor {
        display_id: u32,
    },
    SetPrivacyBlankPhysicalMonitors {
        enabled: bool,
    },
    /// Full Host Privacy Mode: `WDA_EXCLUDEFROMCAPTURE` black curtain overlays across physical screens,
    /// physical host keyboard/mouse lockout (`PRISMA_INJECTED_MAGIC` pass-through), and optional local mute.
    SetPrivacyMode {
        blank_physical_monitors: bool,
        block_physical_input: bool,
        mute_local_speakers: bool,
    },
    /// Match Host display modes (resolution & refresh rate, e.g. 3840x2160 @ 160Hz) to the Client's screens,
    /// restoring the Host's original modes automatically when the session ends if `restore_on_disconnect` is true.
    MatchClientDisplays {
        specs: Vec<ClientDisplaySpec>,
        restore_on_disconnect: bool,
    },
    /// Replace the host topology with this complete client target topology.
    ///
    /// Each display has an independent position and mode. Signed coordinates permit
    /// negative desktop origins, and neither monitor count nor resolution is capped at
    /// four displays or 4K. The host reports actual per-display capability or driver
    /// failures through DisplayMappingReport instead of silently imposing such limits.
    ReconcileClientDisplays {
        request_id: u64,
        displays: Vec<ClientMonitorSpec>,
        restore_on_disconnect: bool,
    },
}

/// Client -> Host real-time decoder feedback (Selective NACK & Reference Frame Invalidation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoFeedback {
    /// Request immediate retransmission of missing shards before FEC recovery window expires.
    SelectiveNack {
        track_id: u16,
        frame_id: u32,
        missing_shards: Vec<u16>,
    },
    /// Substream-aware Selective NACK (disambiguates Dual-NV12 substream 0 vs substream 1).
    SelectiveNackSubstream {
        track_id: u16,
        substream_id: u8,
        frame_id: u32,
        missing_shards: Vec<u16>,
    },
    /// Explicitly request an immediate IDR keyframe for `track_id`.
    RequestKeyframe { track_id: u16 },
    /// Notify NVENC/QSV to invalidate damaged reference frames (`nvEncInvalidateRefFrames`)
    /// and encode a clean predicted frame from an earlier known-good reference without full IDR stall.
    InvalidateReferenceFrame {
        track_id: u16,
        damaged_frame_id: u32,
        last_good_frame_id: u32,
    },
    /// Receiver decoder capability advertisement.
    ClientCodecCapabilities {
        supports_hevc_444_hw: bool,
        supports_av1_444_hw: bool,
        supports_dual_nv12_shader: bool,
        supports_hdr10: bool,
        max_refresh_hz: u16,
    },
}
