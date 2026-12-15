//! Zero-copy NVENC hardware encoder tailored for NVIDIA RTX 5070 Ti (Blackwell 9th-Gen NVENC),
//! RTX 20/30/40 series, and Dual-NV12 universal 4:4:4 fallback via dynamic `nvEncodeAPI64.dll` FFI.

use std::ffi::c_void;
use std::time::Instant;

use bytes::Bytes;
use std::collections::VecDeque;
use prismadesk_proto::{
    ChromaFormat, ColorBitDepth, EncodeQualityMode, VideoCodec, VideoTrackConfig,
};
use thiserror::Error;
use tracing::{debug, error, info, warn};

use crate::capture_dxgi_wgc::{CapturedFrame, CapturedPixelSource};
use crate::nvenc_api::*;

// ============================================================================
// GPU Capability Profile & Blackwell RTX 5070 Ti Negotiation
// ============================================================================

#[derive(Debug, Error)]
pub enum EncoderError {
    #[error("NVENC runtime library unavailable: {0}")]
    NvencLibraryUnavailable(String),
    #[error("NVENC API returned error status code {0}")]
    NvencStatus(u32),
    #[error("NVENC call {call} failed with status {status}: {detail}")]
    NvencCall {
        call: &'static str,
        status: u32,
        detail: String,
    },
    #[error("encoder session not initialized")]
    NotInitialized,
    #[error("invalid encoder configuration: {0}")]
    InvalidConfig(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuVendor {
    Nvidia,
    Intel,
    Amd,
    Software,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvidiaArchitecture {
    /// RTX 50-series (e.g. RTX 5070 Ti, 9th-Gen NVENC: native AV1 YUV 4:4:4 + HEVC 4:4:4 + Lossless!)
    Blackwell,
    /// RTX 40-series (8th-Gen NVENC: AV1 4:2:0 + HEVC 4:4:4 + Lossless)
    AdaLovelace,
    /// RTX 30-series (7th-Gen NVENC: HEVC 4:4:4 + Lossless)
    Ampere,
    /// RTX 20 / GTX 16-series (7th-Gen NVENC: HEVC 4:4:4 + Lossless)
    Turing,
    /// Older NVIDIA GPUs (HEVC 4:4:4 on Maxwell GM206/Pascal+)
    PascalOrOlder,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuCapabilityProfile {
    pub adapter_name: String,
    pub vendor: GpuVendor,
    pub nvidia_arch: Option<NvidiaArchitecture>,
    pub supports_hevc_444: bool,
    pub supports_hevc_lossless: bool,
    pub supports_av1_444: bool,
    pub supports_av1_420: bool,
    pub supports_10bit_hdr: bool,
}

impl GpuCapabilityProfile {
    /// Classifies host GPU encoding capabilities from the DXGI adapter name string.
    pub fn detect_from_adapter_name(name: &str) -> Self {
        let lower = name.to_ascii_lowercase();
        if lower.contains("nvidia") || lower.contains("geforce") || lower.contains("rtx") {
            let arch = if lower.contains("5090")
                || lower.contains("5080")
                || lower.contains("5070")
                || lower.contains("5060")
                || lower.contains("5050")
                || lower.contains("rtx 50")
                || lower.contains("blackwell")
            {
                NvidiaArchitecture::Blackwell
            } else if lower.contains("4090")
                || lower.contains("4080")
                || lower.contains("4070")
                || lower.contains("4060")
                || lower.contains("4050")
                || lower.contains("rtx 40")
            {
                NvidiaArchitecture::AdaLovelace
            } else if lower.contains("3090")
                || lower.contains("3080")
                || lower.contains("3070")
                || lower.contains("3060")
                || lower.contains("3050")
                || lower.contains("rtx 30")
            {
                NvidiaArchitecture::Ampere
            } else if lower.contains("2080")
                || lower.contains("2070")
                || lower.contains("2060")
                || lower.contains("1660")
                || lower.contains("1650")
            {
                NvidiaArchitecture::Turing
            } else {
                NvidiaArchitecture::PascalOrOlder
            };

            return Self {
                adapter_name: name.to_string(),
                vendor: GpuVendor::Nvidia,
                nvidia_arch: Some(arch),
                supports_hevc_444: true,
                supports_hevc_lossless: true,
                supports_av1_444: arch == NvidiaArchitecture::Blackwell,
                supports_av1_420: matches!(
                    arch,
                    NvidiaArchitecture::Blackwell | NvidiaArchitecture::AdaLovelace
                ),
                supports_10bit_hdr: true,
            };
        }

        if lower.contains("intel") || lower.contains("arc") || lower.contains("iris") {
            let is_arc = lower.contains("arc");
            return Self {
                adapter_name: name.to_string(),
                vendor: GpuVendor::Intel,
                nvidia_arch: None,
                supports_hevc_444: is_arc,
                supports_hevc_lossless: false,
                supports_av1_444: false,
                supports_av1_420: is_arc,
                supports_10bit_hdr: true,
            };
        }

        if lower.contains("amd") || lower.contains("radeon") {
            let is_rdna3_plus = lower.contains("7900")
                || lower.contains("7800")
                || lower.contains("7700")
                || lower.contains("7600")
                || lower.contains("9070");
            return Self {
                adapter_name: name.to_string(),
                vendor: GpuVendor::Amd,
                nvidia_arch: None,
                supports_hevc_444: false, // AMD AMF relies on PrismaDesk Dual-NV12 for crisp 4:4:4!
                supports_hevc_lossless: false,
                supports_av1_444: false,
                supports_av1_420: is_rdna3_plus,
                supports_10bit_hdr: true,
            };
        }

        Self {
            adapter_name: name.to_string(),
            vendor: GpuVendor::Software,
            nvidia_arch: None,
            supports_hevc_444: false,
            supports_hevc_lossless: false,
            supports_av1_444: false,
            supports_av1_420: false,
            supports_10bit_hdr: false,
        }
    }

    /// Reference profile for the user's primary RTX 5070 Ti Blackwell workstation GPU.
    pub fn rtx_5070_ti() -> Self {
        Self::detect_from_adapter_name("NVIDIA GeForce RTX 5070 Ti")
    }

    /// Replaces the adapter-name heuristic with what the installed NVENC driver reports.
    pub fn apply_driver_caps(&mut self, caps: &NvencDriverCaps) {
        self.supports_hevc_444 = caps.hevc_444;
        self.supports_hevc_lossless = caps.hevc_lossless;
        self.supports_av1_444 = caps.av1_444;
        self.supports_10bit_hdr = caps.hevc_10bit;
    }
}

/// Capabilities reported by the installed NVENC driver for the host adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NvencDriverCaps {
    pub hevc_444: bool,
    pub hevc_lossless: bool,
    pub hevc_10bit: bool,
    pub av1_444: bool,
}

/// Opens a throwaway NVENC session on `d3d11_device_ptr` and queries `nvEncGetEncodeCaps` for the
/// codecs PrismaDesk negotiates. Returns `None` when NVENC is unavailable.
pub fn probe_nvenc_driver_caps(d3d11_device_ptr: *mut c_void) -> Option<NvencDriverCaps> {
    if d3d11_device_ptr.is_null() {
        return None;
    }
    for api in [NvencApiVersion::SDK_13_1, NvencApiVersion::SDK_13_0] {
        let Ok(lib) = NvencDynamicLibrary::try_load(api) else {
            continue;
        };
        let Ok(handle) = NvencHardwareEncoder::open_session(&lib, api, d3d11_device_ptr) else {
            continue;
        };
        let cap = |codec: NvEncGuid, what: u32| {
            NvencHardwareEncoder::query_cap(&lib, api, handle, codec, what).unwrap_or(0) != 0
        };
        let caps = NvencDriverCaps {
            hevc_444: cap(NV_ENC_CODEC_HEVC_GUID, NV_ENC_CAPS_SUPPORT_YUV444_ENCODE),
            hevc_lossless: cap(NV_ENC_CODEC_HEVC_GUID, NV_ENC_CAPS_SUPPORT_LOSSLESS_ENCODE),
            hevc_10bit: cap(NV_ENC_CODEC_HEVC_GUID, NV_ENC_CAPS_SUPPORT_10BIT_ENCODE),
            av1_444: cap(NV_ENC_CODEC_AV1_GUID, NV_ENC_CAPS_SUPPORT_YUV444_ENCODE),
        };
        if let Some(destroy) = lib.fns.nv_enc_destroy_encoder {
            unsafe { destroy(handle) };
        }
        return Some(caps);
    }
    None
}

/// Client hardware decoder capabilities advertised via `VideoFeedback::ClientCodecCapabilities`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientCodecCaps {
    pub supports_hevc_444_hw: bool,
    pub supports_av1_444_hw: bool,
    pub supports_dual_nv12_shader: bool,
    pub supports_hdr10: bool,
    pub max_refresh_hz: u16,
}

impl Default for ClientCodecCaps {
    fn default() -> Self {
        Self {
            supports_hevc_444_hw: true,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: true,
            supports_hdr10: true,
            max_refresh_hz: 120,
        }
    }
}

/// Complete low-latency NVENC/Dual-NV12 encoder session configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NvencSessionConfig {
    pub codec: VideoCodec,
    pub chroma: ChromaFormat,
    pub bit_depth: ColorBitDepth,
    pub quality_mode: EncodeQualityMode,
    pub width: u32,
    pub height: u32,
    pub target_fps: u16,
    pub max_bitrate_kbps: u32,
    pub preset: NvEncPresetTier,
    pub tuning_info: NvEncTuningInfo,
    /// `3` for native YUV 4:4:4 (`chromaFormatIDC = 3`), `1` for 4:2:0 / Dual-NV12 substreams.
    pub chroma_format_idc: u8,
    /// `Some(0)` in `EncodeQualityMode::HardwareLossless` (`constQP = 0`).
    pub const_qp: Option<u8>,
    /// Strictly 1 (`zeroReorderDelay = 1`) for 0-frame B-frame latency.
    pub zero_reorder_delay: bool,
    /// Periodic Intra-Refresh wave eliminates massive IDR spikes over UDP.
    pub intra_refresh: bool,
    pub intra_refresh_period_frames: u32,
    pub intra_refresh_duration_frames: u32,
    /// True when two independent NV12 hardware encoder instances encode Stream 0 + Stream 1.
    pub dual_nv12_mode: bool,
}

impl NvencSessionConfig {
    /// Negotiates the optimal hardware codec, chroma pipeline, preset, and latency parameters
    /// for the given host GPU (e.g. RTX 5070 Ti Blackwell) and client decoder capabilities.
    pub fn negotiate(
        host_gpu: &GpuCapabilityProfile,
        client: &ClientCodecCaps,
        requested_mode: EncodeQualityMode,
        width: u32,
        height: u32,
        target_fps: u16,
        max_bitrate_kbps: u32,
    ) -> Self {
        // NVENC requires even frame dimensions for every chroma format (and Dual-NV12 splits 2x2
        // blocks), so odd-dimension displays (e.g. 1512x949) are cropped to even automatically.
        let width = width & !1;
        let height = height & !1;
        let clamped_fps = target_fps.min(client.max_refresh_hz.max(30)).max(15);
        let bit_depth = if host_gpu.supports_10bit_hdr && client.supports_hdr10 {
            ColorBitDepth::Bit10Hdr
        } else {
            ColorBitDepth::Bit8Sdr
        };

        match requested_mode {
            EncodeQualityMode::HardwareLossless => {
                if host_gpu.supports_hevc_lossless && client.supports_hevc_444_hw {
                    Self {
                        codec: VideoCodec::Hevc,
                        chroma: ChromaFormat::Yuv444Native,
                        bit_depth: ColorBitDepth::Bit8Sdr,
                        quality_mode: EncodeQualityMode::HardwareLossless,
                        width,
                        height,
                        target_fps: clamped_fps,
                        max_bitrate_kbps,
                        preset: NvEncPresetTier::P1,
                        tuning_info: NvEncTuningInfo::Lossless,
                        chroma_format_idc: 3,
                        const_qp: Some(0),
                        zero_reorder_delay: true,
                        intra_refresh: true,
                        intra_refresh_period_frames: clamped_fps as u32 * 2,
                        intra_refresh_duration_frames: 15,
                        dual_nv12_mode: false,
                    }
                } else if client.supports_dual_nv12_shader {
                    Self::build_dual_nv12(
                        host_gpu,
                        requested_mode,
                        width,
                        height,
                        clamped_fps,
                        max_bitrate_kbps,
                    )
                } else {
                    Self::build_standard_420(
                        VideoCodec::Hevc,
                        requested_mode,
                        width,
                        height,
                        clamped_fps,
                        max_bitrate_kbps,
                    )
                }
            }
            EncodeQualityMode::VisualLossless444 => {
                if host_gpu.supports_av1_444 && client.supports_av1_444_hw {
                    // RTX 5070 Ti (Blackwell) 9th-Gen NVENC Native AV1 YUV 4:4:4!
                    Self {
                        codec: VideoCodec::Av1,
                        chroma: ChromaFormat::Yuv444Native,
                        bit_depth,
                        quality_mode: EncodeQualityMode::VisualLossless444,
                        width,
                        height,
                        target_fps: clamped_fps,
                        max_bitrate_kbps,
                        preset: NvEncPresetTier::P2,
                        tuning_info: NvEncTuningInfo::UltraLowLatency,
                        chroma_format_idc: 3,
                        const_qp: None,
                        zero_reorder_delay: true,
                        intra_refresh: true,
                        intra_refresh_period_frames: clamped_fps as u32 * 2,
                        intra_refresh_duration_frames: 20,
                        dual_nv12_mode: false,
                    }
                } else if host_gpu.supports_hevc_444 && client.supports_hevc_444_hw {
                    Self {
                        codec: VideoCodec::Hevc,
                        chroma: ChromaFormat::Yuv444Native,
                        bit_depth,
                        quality_mode: EncodeQualityMode::VisualLossless444,
                        width,
                        height,
                        target_fps: clamped_fps,
                        max_bitrate_kbps,
                        preset: NvEncPresetTier::P2,
                        tuning_info: NvEncTuningInfo::UltraLowLatency,
                        chroma_format_idc: 3,
                        const_qp: None,
                        zero_reorder_delay: true,
                        intra_refresh: true,
                        intra_refresh_period_frames: clamped_fps as u32 * 2,
                        intra_refresh_duration_frames: 20,
                        dual_nv12_mode: false,
                    }
                } else if client.supports_dual_nv12_shader {
                    Self::build_dual_nv12(
                        host_gpu,
                        requested_mode,
                        width,
                        height,
                        clamped_fps,
                        max_bitrate_kbps,
                    )
                } else {
                    Self::build_standard_420(
                        VideoCodec::Hevc,
                        requested_mode,
                        width,
                        height,
                        clamped_fps,
                        max_bitrate_kbps,
                    )
                }
            }
            EncodeQualityMode::AdaptiveWan => {
                if host_gpu.supports_av1_444 && client.supports_av1_444_hw {
                    Self {
                        codec: VideoCodec::Av1,
                        chroma: ChromaFormat::Yuv444Native,
                        bit_depth: ColorBitDepth::Bit8Sdr,
                        quality_mode: EncodeQualityMode::AdaptiveWan,
                        width,
                        height,
                        target_fps: clamped_fps,
                        max_bitrate_kbps,
                        preset: NvEncPresetTier::P1,
                        tuning_info: NvEncTuningInfo::UltraLowLatency,
                        chroma_format_idc: 3,
                        const_qp: None,
                        zero_reorder_delay: true,
                        intra_refresh: true,
                        intra_refresh_period_frames: clamped_fps as u32,
                        intra_refresh_duration_frames: 15,
                        dual_nv12_mode: false,
                    }
                } else {
                    let codec = if host_gpu.supports_av1_420 {
                        VideoCodec::Av1
                    } else {
                        VideoCodec::Hevc
                    };
                    Self::build_standard_420(
                        codec,
                        EncodeQualityMode::AdaptiveWan,
                        width,
                        height,
                        clamped_fps,
                        max_bitrate_kbps,
                    )
                }
            }
        }
    }

    fn build_dual_nv12(
        host_gpu: &GpuCapabilityProfile,
        quality_mode: EncodeQualityMode,
        width: u32,
        height: u32,
        target_fps: u16,
        max_bitrate_kbps: u32,
    ) -> Self {
        let codec = if host_gpu.supports_av1_420 && quality_mode != EncodeQualityMode::HardwareLossless
        {
            VideoCodec::Av1
        } else {
            VideoCodec::Hevc
        };
        Self {
            codec,
            chroma: ChromaFormat::Yuv444DualNv12,
            bit_depth: ColorBitDepth::Bit8Sdr,
            quality_mode,
            width,
            height,
            target_fps,
            max_bitrate_kbps,
            preset: NvEncPresetTier::P1,
            tuning_info: NvEncTuningInfo::UltraLowLatency,
            chroma_format_idc: 1,
            const_qp: None,
            zero_reorder_delay: true,
            intra_refresh: true,
            intra_refresh_period_frames: target_fps as u32 * 2,
            intra_refresh_duration_frames: 20,
            dual_nv12_mode: true,
        }
    }

    fn build_standard_420(
        codec: VideoCodec,
        quality_mode: EncodeQualityMode,
        width: u32,
        height: u32,
        target_fps: u16,
        max_bitrate_kbps: u32,
    ) -> Self {
        Self {
            codec,
            chroma: ChromaFormat::Yuv420,
            bit_depth: ColorBitDepth::Bit8Sdr,
            quality_mode,
            width,
            height,
            target_fps,
            max_bitrate_kbps,
            preset: NvEncPresetTier::P1,
            tuning_info: NvEncTuningInfo::UltraLowLatency,
            chroma_format_idc: 1,
            const_qp: None,
            zero_reorder_delay: true,
            intra_refresh: true,
            intra_refresh_period_frames: target_fps as u32 * 2,
            intra_refresh_duration_frames: 20,
            dual_nv12_mode: false,
        }
    }

    pub fn from_track_config(track: &VideoTrackConfig) -> Self {
        let is_lossless = track.quality_mode == EncodeQualityMode::HardwareLossless;
        let is_444 = track.chroma == ChromaFormat::Yuv444Native;
        let is_dual = track.chroma == ChromaFormat::Yuv444DualNv12;
        Self {
            codec: track.codec,
            chroma: track.chroma,
            bit_depth: track.bit_depth,
            quality_mode: track.quality_mode,
            width: track.width,
            height: track.height,
            target_fps: track.target_fps,
            max_bitrate_kbps: track.max_bitrate_kbps,
            preset: if is_lossless || track.quality_mode == EncodeQualityMode::AdaptiveWan {
                NvEncPresetTier::P1
            } else {
                NvEncPresetTier::P2
            },
            tuning_info: if is_lossless {
                NvEncTuningInfo::Lossless
            } else {
                NvEncTuningInfo::UltraLowLatency
            },
            chroma_format_idc: if is_444 { 3 } else { 1 },
            const_qp: if is_lossless { Some(0) } else { None },
            zero_reorder_delay: true,
            intra_refresh: track.intra_refresh,
            intra_refresh_period_frames: track.target_fps.max(30) as u32 * 2,
            intra_refresh_duration_frames: 20,
            dual_nv12_mode: is_dual,
        }
    }

    pub fn codec_guid(&self) -> NvEncGuid {
        match self.codec {
            VideoCodec::Hevc => NV_ENC_CODEC_HEVC_GUID,
            VideoCodec::Av1 => NV_ENC_CODEC_AV1_GUID,
            VideoCodec::H264 => NV_ENC_CODEC_H264_GUID,
        }
    }

    pub fn buffer_format(&self) -> NvEncBufferFormat {
        match (self.chroma, self.bit_depth) {
            (ChromaFormat::Yuv444Native, ColorBitDepth::Bit10Hdr) => {
                NvEncBufferFormat::Yuv444_10Bit
            }
            (ChromaFormat::Yuv444Native, ColorBitDepth::Bit8Sdr) => NvEncBufferFormat::Yuv444,
            _ => NvEncBufferFormat::Nv12,
        }
    }

    /// Encodes `(codec << 4) | chroma` into `VideoShardHeader.format_tag`.
    pub fn format_tag(&self) -> u16 {
        let c = match self.codec {
            VideoCodec::Hevc => 0u16,
            VideoCodec::Av1 => 1u16,
            VideoCodec::H264 => 2u16,
        };
        let ch = match self.chroma {
            ChromaFormat::Yuv444Native => 0u16,
            ChromaFormat::Yuv444DualNv12 => 1u16,
            ChromaFormat::Yuv420 => 2u16,
            ChromaFormat::LosslessDirtyTile => 3u16,
        };
        (c << 4) | ch
    }
}

/// Output of encoding a single captured frame (one substream for native 4:4:4/4:2:0,
/// or two substreams `0` & `1` for Dual-NV12 chroma split).
#[derive(Debug, Clone)]
pub struct EncodedFrameOutput {
    pub substream_id: u8,
    pub frame_id: u32,
    pub is_keyframe: bool,
    pub is_intra_refresh: bool,
    pub host_encode_us: u32,
    pub format_tag: u16,
    pub capture_pts_us: u64,
    pub bitstream: Bytes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReferenceInvalidationRecord {
    pub damaged_frame_id: u32,
    pub last_good_frame_id: u32,
}

pub trait VideoEncoderBackend: Send {
    fn config(&self) -> &NvencSessionConfig;
    /// True when frames are encoded by the GPU hardware encoder rather than the synthetic test encoder.
    fn is_hardware(&self) -> bool {
        false
    }
    fn backend_name(&self) -> &'static str {
        "synthetic"
    }
    /// Marks the next encoded frame to emit an immediate clean IDR + SPS/PPS (or AV1 Sequence Header)
    /// without destroying/reinitializing the NVENC session.
    fn force_keyframe(&mut self) {}
    /// Latest 1-based `frame_id` emitted by this encoder track (`0` before first frame).
    fn last_frame_id(&self) -> u32 {
        0
    }
    fn reconfigure(&mut self, config: NvencSessionConfig) -> Result<(), EncoderError>;
    fn encode_frame(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
    ) -> Result<Vec<EncodedFrameOutput>, EncoderError>;
    fn invalidate_reference_frames(
        &mut self,
        damaged_frame_id: u32,
        last_good_frame_id: u32,
    ) -> Result<(), EncoderError>;
    fn last_invalidation(&self) -> Option<ReferenceInvalidationRecord>;
}

/// Real NVENC hardware encoder: zero-copy D3D11 texture -> NVENC (native HEVC / AV1 4:4:4,
/// hardware lossless or ultra-low-latency). The capture surface is registered and mapped once and
/// reused for every later frame; `nvEncEncodePicture` + `nvEncLockBitstream` yield the bitstream.
pub struct NvencHardwareEncoder {
    lib: NvencDynamicLibrary,
    api: NvencApiVersion,
    device: *mut c_void,
    config: NvencSessionConfig,
    /// One session for native 4:4:4; two (substream 0 and 1) for Dual-NV12.
    sessions: Vec<NvencSession>,
    #[cfg(windows)]
    converter: Option<crate::gpu_shader::d3d11::D3D11ColorSpaceConverter>,
    /// Cached even-dimension crop texture for odd-sized capture surfaces (`CopySubresourceRegion`).
    #[cfg(windows)]
    crop_tex: Option<(
        windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
        u32,
        u32,
    )>,
    frame_counter: u32,
    force_idr_next: bool,
    /// Recent `(frame_id, input timestamp)` pairs: `nvEncInvalidateRefFrames` identifies frames by
    /// the timestamp passed to `nvEncEncodePicture`, not by the protocol's frame id.
    frame_timestamps: VecDeque<(u32, u64)>,
    last_invalidation: Option<ReferenceInvalidationRecord>,
    /// Whether the driver reported AV1 4:4:4 support (probed lazily, reused on reconfigure).
    av1_444_supported: Option<bool>,
}

struct NvencSession {
    handle: *mut c_void,
    width: u32,
    height: u32,
    input: Option<RegisteredInput>,
    /// Output buffer from `nvEncCreateBitstreamBuffer`; the driver rejects a null `outputBitstream`.
    bitstream_buffer: *mut c_void,
}

struct RegisteredInput {
    texture: usize,
    registered: *mut c_void,
    mapped: *mut c_void,
}

/// Encoder capabilities reported by `nvEncGetEncodeCaps` for the negotiated codec.
#[derive(Debug, Clone, Copy)]
struct NvencCaps {
    width_max: i32,
    height_max: i32,
    yuv444: bool,
    lossless: bool,
    intra_refresh: bool,
    ref_pic_invalidation: bool,
    engines: i32,
}

impl NvencSession {
    fn release_input(&mut self, lib: &NvencDynamicLibrary) {
        if let Some(input) = self.input.take() {
            if let Some(unmap) = lib.fns.nv_enc_unmap_input_resource {
                unsafe { unmap(self.handle, input.mapped) };
            }
            if let Some(unregister) = lib.fns.nv_enc_unregister_resource {
                unsafe { unregister(self.handle, input.registered) };
            }
        }
    }

    fn destroy(&mut self, lib: &NvencDynamicLibrary) {
        self.release_input(lib);
        if let Some(destroy_bs) = lib.fns.nv_enc_destroy_bitstream_buffer {
            unsafe { destroy_bs(self.handle, self.bitstream_buffer) };
        }
        if let Some(destroy) = lib.fns.nv_enc_destroy_encoder {
            unsafe { destroy(self.handle) };
        }
    }
}

// SAFETY: NVENC handles are only used through `&mut self` on the host's encode path.
unsafe impl Send for NvencHardwareEncoder {}

impl NvencHardwareEncoder {
    /// Opens a real NVENC session on `d3d11_device_ptr` (`ID3D11Device*`).
    pub fn try_create(
        config: NvencSessionConfig,
        d3d11_device_ptr: *mut c_void,
    ) -> Result<Self, EncoderError> {
        if d3d11_device_ptr.is_null() {
            return Err(EncoderError::NotInitialized);
        }
        #[cfg(not(windows))]
        if config.dual_nv12_mode {
            return Err(EncoderError::InvalidConfig(
                "Dual-NV12 needs the D3D11 GPU chroma-split shader (Windows only)".into(),
            ));
        }

        // The adapter-name heuristic can be ahead of the driver: fall back to HEVC 4:4:4 when
        // AV1 4:4:4 is not actually available.
        let mut config = config;
        let mut av1_444_supported = None;
        if config.codec == VideoCodec::Av1 && config.chroma == ChromaFormat::Yuv444Native {
            let supported =
                probe_nvenc_driver_caps(d3d11_device_ptr).map(|c| c.av1_444).unwrap_or(false);
            av1_444_supported = Some(supported);
            if !supported {
                warn!("driver does not support AV1 4:4:4 encoding; using HEVC 4:4:4 instead");
                config.codec = VideoCodec::Hevc;
            }
        }

        // 4:2:0 streams may use either codec; if the driver refuses the negotiated one (for
        // example AV1 on an older driver), retry with the other before giving up on hardware.
        let mut candidates = vec![config];
        if candidates[0].chroma == ChromaFormat::Yuv420 {
            let mut alt = candidates[0].clone();
            alt.codec = if alt.codec == VideoCodec::Av1 {
                VideoCodec::Hevc
            } else {
                VideoCodec::Av1
            };
            candidates.push(alt);
        }

        let mut last_err = EncoderError::NotInitialized;
        for candidate in candidates {
            for api in [NvencApiVersion::SDK_13_1, NvencApiVersion::SDK_13_0] {
                let lib = match NvencDynamicLibrary::try_load(api) {
                    Ok(lib) => lib,
                    Err(err) => {
                        last_err = EncoderError::NvencLibraryUnavailable(err);
                        continue;
                    }
                };
                let handle = match Self::open_session(&lib, api, d3d11_device_ptr) {
                    Ok(handle) => handle,
                    Err(err) => {
                        debug!(api = api.major, api_minor = api.minor, "nvEncOpenEncodeSessionEx rejected: {err}");
                        last_err = err;
                        continue;
                    }
                };
                let caps = match Self::validate_caps(&lib, api, handle, &candidate) {
                    Ok(caps) => caps,
                    Err(err) => {
                        if let Some(destroy) = lib.fns.nv_enc_destroy_encoder {
                            unsafe { destroy(handle) };
                        }
                        debug!(codec = ?candidate.codec, "codec rejected: {err}");
                        last_err = err;
                        continue;
                    }
                };
                info!(
                    api = %format!("{}.{}", api.major, api.minor),
                    codec = ?candidate.codec,
                    max_width = caps.width_max,
                    max_height = caps.height_max,
                    yuv444 = caps.yuv444,
                    lossless = caps.lossless,
                    intra_refresh = caps.intra_refresh,
                    ref_pic_invalidation = caps.ref_pic_invalidation,
                    engines = caps.engines,
                    "NVENC session opened"
                );
                if let Some(destroy) = lib.fns.nv_enc_destroy_encoder {
                    unsafe { destroy(handle) };
                }
                return Ok(Self {
                    lib,
                    api,
                    device: d3d11_device_ptr,
                    config: candidate,
                    sessions: Vec::new(),
                    #[cfg(windows)]
                    converter: None,
                    #[cfg(windows)]
                    crop_tex: None,
                    frame_counter: 0,
                    force_idr_next: false,
                    frame_timestamps: VecDeque::new(),
                    last_invalidation: None,
                    av1_444_supported,
                });
            }
        }
        Err(last_err)
    }

    fn open_session(
        lib: &NvencDynamicLibrary,
        api: NvencApiVersion,
        d3d11_device_ptr: *mut c_void,
    ) -> Result<*mut c_void, EncoderError> {
        let open_ex = lib
            .fns
            .nv_enc_open_encode_session_ex
            .ok_or(EncoderError::NotInitialized)?;
        let mut open_params = NvEncOpenEncodeSessionExParams::new(api, d3d11_device_ptr);
        let mut handle: *mut c_void = std::ptr::null_mut();
        let st = unsafe { open_ex(&mut open_params, &mut handle) };
        if st != NvEncStatus::Success as u32 || handle.is_null() {
            return Err(EncoderError::NvencStatus(st));
        }
        Ok(handle)
    }

    fn query_cap(
        lib: &NvencDynamicLibrary,
        api: NvencApiVersion,
        handle: *mut c_void,
        codec: NvEncGuid,
        cap: u32,
    ) -> Option<i32> {
        let query = lib.fns.nv_enc_get_encode_caps?;
        let mut params = NvEncCapsParam::new(api, cap);
        let mut value = 0i32;
        let st = unsafe { query(handle, codec, &mut params, &mut value) };
        (st == NvEncStatus::Success as u32).then_some(value)
    }

    fn validate_caps(
        lib: &NvencDynamicLibrary,
        api: NvencApiVersion,
        handle: *mut c_void,
        config: &NvencSessionConfig,
    ) -> Result<NvencCaps, EncoderError> {
        let codec = config.codec_guid();
        let caps = NvencCaps {
            width_max: Self::query_cap(lib, api, handle, codec, NV_ENC_CAPS_WIDTH_MAX)
                .unwrap_or(0),
            height_max: Self::query_cap(lib, api, handle, codec, NV_ENC_CAPS_HEIGHT_MAX)
                .unwrap_or(0),
            yuv444: Self::query_cap(lib, api, handle, codec, NV_ENC_CAPS_SUPPORT_YUV444_ENCODE)
                .unwrap_or(0)
                != 0,
            lossless: Self::query_cap(lib, api, handle, codec, NV_ENC_CAPS_SUPPORT_LOSSLESS_ENCODE)
                .unwrap_or(0)
                != 0,
            intra_refresh: Self::query_cap(
                lib,
                api,
                handle,
                codec,
                NV_ENC_CAPS_SUPPORT_INTRA_REFRESH,
            )
            .unwrap_or(0)
                != 0,
            ref_pic_invalidation: Self::query_cap(
                lib,
                api,
                handle,
                codec,
                NV_ENC_CAPS_SUPPORT_REF_PIC_INVALIDATION,
            )
            .unwrap_or(0)
                != 0,
            engines: Self::query_cap(lib, api, handle, codec, NV_ENC_CAPS_NUM_ENCODER_ENGINES)
                .unwrap_or(0),
        };
        if config.chroma == ChromaFormat::Yuv444Native && !caps.yuv444 {
            return Err(EncoderError::InvalidConfig(format!(
                "driver does not support native 4:4:4 encoding for {:?}",
                config.codec
            )));
        }
        if config.const_qp == Some(0) && !caps.lossless {
            return Err(EncoderError::InvalidConfig(format!(
                "driver does not support lossless encoding for {:?}",
                config.codec
            )));
        }
        Ok(caps)
    }

    fn last_error(lib: &NvencDynamicLibrary, handle: *mut c_void) -> String {
        let Some(get_last_error) = lib.fns.nv_enc_get_last_error_string else {
            return String::new();
        };
        let ptr = unsafe { get_last_error(handle) };
        if ptr.is_null() {
            return String::new();
        }
        unsafe { std::ffi::CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned()
    }

    fn call_failed(
        lib: &NvencDynamicLibrary,
        handle: *mut c_void,
        call: &'static str,
        status: u32,
    ) -> EncoderError {
        EncoderError::NvencCall {
            call,
            status,
            detail: Self::last_error(lib, handle),
        }
    }

    /// Opens a session and initializes the encoder for `width` x `height` with the current profile.
    fn initialize_session(
        &self,
        width: u32,
        height: u32,
        input_format: NvEncBufferFormat,
    ) -> Result<NvencSession, EncoderError> {
        let cfg = &self.config;
        let fns = &self.lib.fns;
        let preset_fn = fns
            .nv_enc_get_encode_preset_config_ex
            .ok_or(EncoderError::NotInitialized)?;
        let init_fn = fns
            .nv_enc_initialize_encoder
            .ok_or(EncoderError::NotInitialized)?;

        let handle = Self::open_session(&self.lib, self.api, self.device)?;

        let mut preset = NvEncPresetConfig::new(self.api);
        let st = unsafe {
            preset_fn(
                handle,
                cfg.codec_guid(),
                cfg.preset.guid(),
                cfg.tuning_info as u32,
                &mut preset,
            )
        };
        if st != NvEncStatus::Success as u32 {
            let err = Self::call_failed(&self.lib, handle, "nvEncGetEncodePresetConfigEx", st);
            if let Some(destroy) = fns.nv_enc_destroy_encoder {
                unsafe { destroy(handle) };
            }
            return Err(err);
        }

        let mut enc = preset.preset_cfg;
        self.apply_overrides(&mut enc);

        let mut init = NvEncInitializeParams::new(self.api);
        init.encode_guid = cfg.codec_guid();
        init.preset_guid = cfg.preset.guid();
        init.encode_width = width;
        init.encode_height = height;
        init.dar_width = width;
        init.dar_height = height;
        init.frame_rate_num = cfg.target_fps.max(1) as u32;
        init.frame_rate_den = 1;
        init.enable_encode_async = 0;
        init.enable_ptd = 1;
        init.encode_config = &mut enc;
        init.max_encode_width = width;
        init.max_encode_height = height;
        init.tuning_info = cfg.tuning_info as u32;
        init.buffer_format = input_format as u32;

        let st = unsafe { init_fn(handle, &mut init) };
        if st != NvEncStatus::Success as u32 {
            let err = Self::call_failed(&self.lib, handle, "nvEncInitializeEncoder", st);
            if let Some(destroy) = fns.nv_enc_destroy_encoder {
                unsafe { destroy(handle) };
            }
            return Err(err);
        }

        info!(
            codec = ?cfg.codec,
            chroma = ?cfg.chroma,
            chroma_format_idc = cfg.chroma_format_idc,
            width,
            height,
            fps = cfg.target_fps,
            tuning = ?cfg.tuning_info,
            preset = ?cfg.preset,
            lossless = cfg.const_qp == Some(0),
            "initialized hardware NVENC encoder"
        );
        // The driver requires an explicit output buffer on every `nvEncEncodePicture` call.
        let create_bitstream = fns
            .nv_enc_create_bitstream_buffer
            .ok_or(EncoderError::NotInitialized)?;
        let mut create_bs = NvEncCreateBitstreamBuffer::new(self.api);
        let st = unsafe { create_bitstream(handle, &mut create_bs) };
        if st != NvEncStatus::Success as u32 || create_bs.bitstream_buffer.is_null() {
            let err = Self::call_failed(&self.lib, handle, "nvEncCreateBitstreamBuffer", st);
            if let Some(destroy) = fns.nv_enc_destroy_encoder {
                unsafe { destroy(handle) };
            }
            return Err(err);
        }

        Ok(NvencSession {
            handle,
            width,
            height,
            input: None,
            bitstream_buffer: create_bs.bitstream_buffer,
        })
    }

    /// Applies the PrismaDesk profile on top of the driver's preset configuration.
    fn apply_overrides(&self, enc: &mut NvEncConfig) {
        let cfg = &self.config;
        let lossless = cfg.const_qp == Some(0);

        enc.frame_field_mode = NV_ENC_PARAMS_FRAME_FIELD_MODE_FRAME;
        enc.frame_interval_p = 1; // no B-frames: zero reordering latency
        enc.rc_params.version = self.api.struct_version(1);

        if let Some(qp) = cfg.const_qp {
            enc.rc_params.rate_control_mode = NV_ENC_PARAMS_RC_CONSTQP;
            enc.rc_params.const_qp = NvEncQp {
                qp_inter_p: qp as u32,
                qp_inter_b: qp as u32,
                qp_intra: qp as u32,
            };
            enc.rc_params.average_bit_rate = 0;
            enc.rc_params.max_bit_rate = 0;
            enc.rc_params.flags &= !(rc_flags::ENABLE_AQ
                | rc_flags::ENABLE_TEMPORAL_AQ
                | rc_flags::ENABLE_LOOKAHEAD
                | rc_flags::ENABLE_EXT_LOOKAHEAD);
        } else {
            let bitrate = cfg.max_bitrate_kbps.saturating_mul(1000);
            enc.rc_params.rate_control_mode = match cfg.quality_mode {
                EncodeQualityMode::AdaptiveWan => NV_ENC_PARAMS_RC_CBR,
                _ => NV_ENC_PARAMS_RC_VBR,
            };
            enc.rc_params.average_bit_rate = bitrate;
            enc.rc_params.max_bit_rate = bitrate;
        }
        if cfg.zero_reorder_delay {
            enc.rc_params.flags |= rc_flags::ZERO_REORDER_DELAY;
        }

        let intra_refresh = cfg.intra_refresh && !lossless;
        match cfg.codec {
            VideoCodec::Hevc => {
                enc.profile_guid = if cfg.chroma_format_idc == 3 {
                    NV_ENC_HEVC_PROFILE_FREXT_GUID
                } else {
                    NV_ENC_HEVC_PROFILE_MAIN_GUID
                };
                // SAFETY: the union member is selected by the codec negotiated for this session.
                let hevc = unsafe { &mut enc.encode_codec_config.hevc };
                let mut flags = hevc.flags;
                flags = set_bits(
                    flags,
                    hevc_flags::CHROMA_FORMAT_IDC_SHIFT,
                    2,
                    cfg.chroma_format_idc as u32,
                );
                if intra_refresh {
                    flags |= hevc_flags::ENABLE_INTRA_REFRESH;
                    hevc.intra_refresh_period = cfg.intra_refresh_period_frames.max(1);
                    hevc.intra_refresh_cnt = cfg.intra_refresh_duration_frames.max(1);
                } else {
                    flags &= !hevc_flags::ENABLE_INTRA_REFRESH;
                }
                flags |= hevc_flags::REPEAT_SPS_PPS;
                hevc.flags = flags;
                hevc.output_bit_depth = NV_ENC_BIT_DEPTH_8;
                hevc.input_bit_depth = NV_ENC_BIT_DEPTH_8;
                Self::apply_bt709_vui(&mut hevc.hevc_vui_parameters, cfg.dual_nv12_mode);
            }
            VideoCodec::Av1 => {
                enc.profile_guid = NV_ENC_AV1_PROFILE_MAIN_GUID;
                // SAFETY: the union member is selected by the codec negotiated for this session.
                let av1 = unsafe { &mut enc.encode_codec_config.av1 };
                let mut flags = av1.flags;
                // Low-overhead OBU with temporal delimiters (what VideoToolbox and MediaCodec take).
                // D3D11VA on a Windows client needs Annex-B instead: set OUTPUT_ANNEX_B_FORMAT then.
                flags &= !av1_flags::OUTPUT_ANNEX_B_FORMAT;
                flags = set_bits(
                    flags,
                    av1_flags::CHROMA_FORMAT_IDC_SHIFT,
                    2,
                    cfg.chroma_format_idc as u32,
                );
                if intra_refresh {
                    flags |= av1_flags::ENABLE_INTRA_REFRESH;
                    av1.intra_refresh_period = cfg.intra_refresh_period_frames.max(1);
                    av1.intra_refresh_cnt = cfg.intra_refresh_duration_frames.max(1);
                } else {
                    flags &= !av1_flags::ENABLE_INTRA_REFRESH;
                }
                flags |= av1_flags::REPEAT_SEQ_HDR;
                av1.flags = flags;
                av1.output_bit_depth = NV_ENC_BIT_DEPTH_8;
                av1.input_bit_depth = NV_ENC_BIT_DEPTH_8;
                av1.color_primaries = 1; // BT.709
                av1.transfer_characteristics = 1; // BT.709
                av1.matrix_coefficients = 1; // BT.709
                av1.color_range = u32::from(cfg.dual_nv12_mode);
            }
            VideoCodec::H264 => {
                enc.profile_guid = if cfg.chroma_format_idc == 3 {
                    NV_ENC_H264_PROFILE_HIGH_444_GUID
                } else {
                    NV_ENC_CODEC_PROFILE_AUTOSELECT_GUID
                };
                // SAFETY: the union member is selected by the codec negotiated for this session.
                let h264 = unsafe { &mut enc.encode_codec_config.h264 };
                let mut flags = h264.flags;
                if intra_refresh {
                    flags |= h264_flags::ENABLE_INTRA_REFRESH;
                    h264.intra_refresh_period = cfg.intra_refresh_period_frames.max(1);
                    h264.intra_refresh_cnt = cfg.intra_refresh_duration_frames.max(1);
                } else {
                    flags &= !h264_flags::ENABLE_INTRA_REFRESH;
                }
                flags |= h264_flags::REPEAT_SPS_PPS;
                h264.flags = flags;
                h264.chroma_format_idc = cfg.chroma_format_idc as u32;
                h264.output_bit_depth = NV_ENC_BIT_DEPTH_8;
                h264.input_bit_depth = NV_ENC_BIT_DEPTH_8;
                Self::apply_bt709_vui(&mut h264.h264_vui_parameters, cfg.dual_nv12_mode);
            }
        }
    }

    /// Signals BT.709 limited-range colour in the VUI, matching the desktop capture colour space.
    fn apply_bt709_vui(vui: &mut NvEncVuiParameters, full_range: bool) {
        vui.video_signal_type_present_flag = 1;
        vui.video_format = 5; // unspecified
        // Dual-NV12 surfaces carry full-range YUV (see bgra_to_dual_nv12.hlsl); native 4:4:4 is limited.
        vui.video_full_range_flag = u32::from(full_range);
        vui.colour_description_present_flag = 1;
        vui.colour_primaries = 1; // BT.709
        vui.transfer_characteristics = 1; // BT.709
        vui.colour_matrix = 1; // BT.709
    }

    fn register_and_map(
        lib: &NvencDynamicLibrary,
        api: NvencApiVersion,
        handle: *mut c_void,
        texture: usize,
        width: u32,
        height: u32,
        format: NvEncBufferFormat,
    ) -> Result<RegisteredInput, EncoderError> {
        let register = lib
            .fns
            .nv_enc_register_resource
            .ok_or(EncoderError::NotInitialized)?;
        let map = lib
            .fns
            .nv_enc_map_input_resource
            .ok_or(EncoderError::NotInitialized)?;

        let mut reg = NvEncRegisterResource::new(api);
        reg.width = width;
        reg.height = height;
        reg.pitch = 0;
        reg.sub_resource_index = 0;
        reg.resource_to_register = texture as *mut c_void;
        reg.buffer_format = format as u32;
        let st = unsafe { register(handle, &mut reg) };
        if st != NvEncStatus::Success as u32 || reg.registered_resource.is_null() {
            return Err(Self::call_failed(lib, handle, "nvEncRegisterResource", st));
        }

        let mut map_params = NvEncMapInputResource::new(api);
        map_params.registered_resource = reg.registered_resource;
        map_params.mapped_buffer_fmt = NvEncBufferFormat::Argb as u32;
        let st = unsafe { map(handle, &mut map_params) };
        if st != NvEncStatus::Success as u32 || map_params.mapped_resource.is_null() {
            if let Some(unregister) = lib.fns.nv_enc_unregister_resource {
                unsafe { unregister(handle, reg.registered_resource) };
            }
            return Err(Self::call_failed(lib, handle, "nvEncMapInputResource", st));
        }

        Ok(RegisteredInput {
            texture,
            registered: reg.registered_resource,
            mapped: map_params.mapped_resource,
        })
    }

    /// Makes sure session slot exists for the given size and its input surface is registered
    /// and mapped; returns the mapped input resource.
    fn ensure_session_input(
        &mut self,
        slot: usize,
        texture: usize,
        width: u32,
        height: u32,
        format: NvEncBufferFormat,
    ) -> Result<*mut c_void, EncoderError> {
        let needs_new = match self.sessions.get(slot) {
            Some(session) => session.width != width || session.height != height,
            None => true,
        };
        if needs_new {
            let session = self.initialize_session(width, height, format)?;
            match self.sessions.get_mut(slot) {
                Some(existing) => {
                    let mut old = std::mem::replace(existing, session);
                    old.destroy(&self.lib);
                }
                None => self.sessions.push(session),
            }
        }

        let api = self.api;
        let session = self
            .sessions
            .get_mut(slot)
            .expect("session initialized above");
        if session.input.as_ref().map(|input| input.texture) != Some(texture) {
            session.release_input(&self.lib);
            session.input = Some(Self::register_and_map(
                &self.lib,
                api,
                session.handle,
                texture,
                width,
                height,
                format,
            )?);
        }
        Ok(session
            .input
            .as_ref()
            .expect("input registered above")
            .mapped)
    }

    /// Runs the Dual-NV12 compute shader on the capture surface; returns the two NV12 textures.
    #[cfg(windows)]
    fn split_dual_nv12(
        &mut self,
        texture: usize,
        width: u32,
        height: u32,
    ) -> Result<(usize, usize), EncoderError> {
        use crate::gpu_shader::d3d11::D3D11ColorSpaceConverter;
        use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
        use windows::core::Interface;

        if width % 2 != 0 || height % 2 != 0 {
            return Err(EncoderError::InvalidConfig(format!(
                "Dual-NV12 needs even dimensions, got {width}x{height}"
            )));
        }
        if self.converter.is_none() {
            let (device, context) = unsafe {
                let borrowed = ID3D11Device::from_raw(self.device);
                let device = borrowed.clone();
                std::mem::forget(borrowed);
                let context = device.GetImmediateContext().map_err(|e| {
                    EncoderError::InvalidConfig(format!("GetImmediateContext: {e}"))
                })?;
                (device, context)
            };
            self.converter = Some(
                D3D11ColorSpaceConverter::new(device, context)
                    .map_err(|e| EncoderError::InvalidConfig(e.to_string()))?,
            );
        }
        let converter = self.converter.as_mut().expect("converter created above");
        let src = unsafe {
            let borrowed = ID3D11Texture2D::from_raw(texture as *mut c_void);
            let owned = borrowed.clone();
            std::mem::forget(borrowed);
            owned
        };
        let targets = converter
            .dispatch_bgra_to_dual_nv12(&src, width, height)
            .map_err(|e| EncoderError::InvalidConfig(e.to_string()))?;
        Ok((
            targets.stream0_nv12.as_raw() as usize,
            targets.stream1_nv12.as_raw() as usize,
        ))
    }

    /// GPU-to-GPU crops the top-left `enc_w x enc_h` region of an odd-sized capture texture into a
    /// cached even-sized texture so NVENC always receives even dimensions.
    #[cfg(windows)]
    fn crop_to_even(
        &mut self,
        texture: usize,
        _src_w: u32,
        _src_h: u32,
        enc_w: u32,
        enc_h: u32,
    ) -> Result<usize, EncoderError> {
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11DeviceContext,
            ID3D11Texture2D,
        };
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
        };
        use windows::core::Interface;

        let need_new = self
            .crop_tex
            .as_ref()
            .is_none_or(|(_, w, h)| *w != enc_w || *h != enc_h);
        if need_new {
            let (device, context) = unsafe {
                let borrowed = ID3D11Device::from_raw(self.device);
                let device = borrowed.clone();
                std::mem::forget(borrowed);
                let context = device
                    .GetImmediateContext()
                    .map_err(|e| EncoderError::InvalidConfig(format!("GetImmediateContext: {e}")))?;
                (device, context)
            };
            let desc = D3D11_TEXTURE2D_DESC {
                Width: enc_w,
                Height: enc_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: 0,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex: Option<ID3D11Texture2D> = None;
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) }
                .map_err(|e| EncoderError::InvalidConfig(format!("CreateTexture2D(crop): {e}")))?;
            let tex = tex.ok_or_else(|| {
                EncoderError::InvalidConfig("CreateTexture2D(crop) returned null".into())
            })?;
            let _ = context;
            self.crop_tex = Some((tex, enc_w, enc_h));
        }
        let (dst, _, _) = self.crop_tex.as_ref().expect("crop texture created above");
        unsafe {
            let src_borrowed = ID3D11Texture2D::from_raw(texture as *mut c_void);
            let src = src_borrowed.clone();
            std::mem::forget(src_borrowed);
            let borrowed_dev = ID3D11Device::from_raw(self.device);
            let device = borrowed_dev.clone();
            std::mem::forget(borrowed_dev);
            let context: ID3D11DeviceContext = device
                .GetImmediateContext()
                .map_err(|e| EncoderError::InvalidConfig(format!("GetImmediateContext: {e}")))?;
            context.CopySubresourceRegion(dst, 0, 0, 0, 0, &src, 0, None);
        }
        Ok(dst.as_raw() as usize)
    }

    /// Encodes the mapped input of one session; returns (bitstream, picture type, average QP).
    fn encode_one(
        &self,
        slot: usize,
        mapped: *mut c_void,
        frame_id: u32,
        timestamp_us: u64,
        force_idr: bool,
        format: NvEncBufferFormat,
    ) -> Result<(Bytes, u32, u32), EncoderError> {
        let session = self.sessions.get(slot).expect("session exists");
        let handle = session.handle;
        let bitstream_buffer = session.bitstream_buffer;
        let api = self.api;
        let encode_picture = self
            .lib
            .fns
            .nv_enc_encode_picture
            .ok_or(EncoderError::NotInitialized)?;
        let lock_bitstream = self
            .lib
            .fns
            .nv_enc_lock_bitstream
            .ok_or(EncoderError::NotInitialized)?;
        let unlock_bitstream = self
            .lib
            .fns
            .nv_enc_unlock_bitstream
            .ok_or(EncoderError::NotInitialized)?;

        let mut pic = NvEncPicParams::new(api);
        pic.input_width = session.width;
        pic.input_height = session.height;
        pic.input_pitch = 0;
        pic.encode_pic_flags = if force_idr {
            NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS
        } else {
            0
        };
        // NVENC frame indices are 0-based and gapless; the protocol frame id stays 1-based.
        pic.frame_idx = frame_id.wrapping_sub(1);
        pic.input_time_stamp = timestamp_us;
        pic.input_duration = 1_000_000 / self.config.target_fps.max(1) as u64;
        pic.input_buffer = mapped;
        pic.output_bitstream = bitstream_buffer;
        pic.buffer_fmt = format as u32;
        pic.picture_type = NV_ENC_PIC_TYPE_UNKNOWN; // enablePTD: the encoder picks I/P
        let st = unsafe { encode_picture(handle, &mut pic) };
        if st != NvEncStatus::Success as u32 {
            return Err(Self::call_failed(
                &self.lib,
                handle,
                "nvEncEncodePicture",
                st,
            ));
        }

        let mut lock = NvEncLockBitstream::new(api);
        lock.output_bitstream = bitstream_buffer;
        lock.frame_idx = frame_id.wrapping_sub(1);
        let st = unsafe { lock_bitstream(handle, &mut lock) };
        if st != NvEncStatus::Success as u32 {
            return Err(Self::call_failed(
                &self.lib,
                handle,
                "nvEncLockBitstream",
                st,
            ));
        }
        let size = lock.bitstream_size_in_bytes as usize;
        let bitstream = if size == 0 || lock.bitstream_buffer_ptr.is_null() {
            Bytes::new()
        } else {
            Bytes::copy_from_slice(unsafe {
                std::slice::from_raw_parts(lock.bitstream_buffer_ptr as *const u8, size)
            })
        };
        let picture_type = lock.picture_type;
        let frame_avg_qp = lock.frame_avg_qp;
        let _ = unsafe { unlock_bitstream(handle, lock.output_bitstream) };
        Ok((bitstream, picture_type, frame_avg_qp))
    }

    fn encode_frame(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
    ) -> Result<Vec<EncodedFrameOutput>, EncoderError> {
        let texture = match &frame.pixels {
            CapturedPixelSource::GpuD3d11Texture {
                raw_texture_ptr, ..
            } if *raw_texture_ptr != 0 => *raw_texture_ptr,
            _ => {
                return Err(EncoderError::InvalidConfig(
                    "hardware encoder requires a D3D11 texture input".into(),
                ));
            }
        };
        let (width, height) = (frame.width, frame.height);
        let start = Instant::now();
        let force_idr = force_idr || std::mem::replace(&mut self.force_idr_next, false);

        self.frame_counter = self.frame_counter.wrapping_add(1);
        let frame_id = self.frame_counter;
        let format_tag = self.config.format_tag();

        // NVENC (and Dual-NV12 2x2 chroma blocks) require even dimensions: crop odd capture
        // surfaces (e.g. 1512x949) to the configured even encoder size instead of failing.
        let enc_w = width.min(self.config.width.max(2)) & !1;
        let enc_h = height.min(self.config.height.max(2)) & !1;

        #[cfg(windows)]
        let dual_inputs = if self.config.dual_nv12_mode {
            // The compute shader reads only the top-left `enc_w x enc_h` region of the source SRV,
            // so no intermediate crop copy is needed for Dual-NV12.
            Some(self.split_dual_nv12(texture, enc_w, enc_h)?)
        } else {
            None
        };
        #[cfg(not(windows))]
        let dual_inputs: Option<(usize, usize)> = None;

        #[cfg(windows)]
        let argb_input = if dual_inputs.is_none() && (enc_w != width || enc_h != height) {
            self.crop_to_even(texture, width, height, enc_w, enc_h)?
        } else {
            texture
        };
        #[cfg(not(windows))]
        let argb_input = texture;

        let inputs: Vec<(usize, NvEncBufferFormat)> = match dual_inputs {
            Some((stream0, stream1)) => vec![
                (stream0, NvEncBufferFormat::Nv12),
                (stream1, NvEncBufferFormat::Nv12),
            ],
            None => {
                #[cfg(not(windows))]
                if self.config.dual_nv12_mode {
                    return Err(EncoderError::InvalidConfig(
                        "Dual-NV12 GPU split is only available on Windows".into(),
                    ));
                }
                vec![(argb_input, NvEncBufferFormat::Argb)]
            }
        };

        let mut outputs = Vec::with_capacity(inputs.len());
        for (slot, (input_texture, format)) in inputs.into_iter().enumerate() {
            let mapped = self.ensure_session_input(slot, input_texture, enc_w, enc_h, format)?;
            let (bitstream, picture_type, frame_avg_qp) = self.encode_one(
                slot,
                mapped,
                frame_id,
                frame.capture_timestamp_us,
                force_idr,
                format,
            )?;
            debug!(
                frame_id,
                substream = slot,
                bytes = bitstream.len(),
                picture_type,
                frame_avg_qp,
                "encoded frame with NVENC"
            );
            outputs.push(EncodedFrameOutput {
                substream_id: slot as u8,
                frame_id,
                is_keyframe: matches!(picture_type, NV_ENC_PIC_TYPE_IDR | NV_ENC_PIC_TYPE_I),
                is_intra_refresh: picture_type == NV_ENC_PIC_TYPE_INTRA_REFRESH,
                host_encode_us: 0,
                format_tag,
                capture_pts_us: frame.capture_timestamp_us,
                bitstream,
            });
        }

        let elapsed_us = start.elapsed().as_micros() as u32;
        for output in &mut outputs {
            output.host_encode_us = elapsed_us.max(1);
        }
        self.frame_timestamps
            .push_back((frame_id, frame.capture_timestamp_us));
        if self.frame_timestamps.len() > 256 {
            self.frame_timestamps.pop_front();
        }
        Ok(outputs)
    }
}

impl Drop for NvencHardwareEncoder {
    fn drop(&mut self) {
        for mut session in std::mem::take(&mut self.sessions) {
            session.destroy(&self.lib);
        }
    }
}

impl VideoEncoderBackend for NvencHardwareEncoder {
    fn config(&self) -> &NvencSessionConfig {
        &self.config
    }

    fn is_hardware(&self) -> bool {
        true
    }

    fn backend_name(&self) -> &'static str {
        "nvenc-hardware"
    }

    fn force_keyframe(&mut self) {
        self.force_idr_next = true;
    }

    fn last_frame_id(&self) -> u32 {
        self.frame_counter
    }

    fn reconfigure(&mut self, config: NvencSessionConfig) -> Result<(), EncoderError> {
        let mut config = config;
        if config.codec == VideoCodec::Av1 && config.chroma == ChromaFormat::Yuv444Native {
            if self.av1_444_supported.is_none() {
                self.av1_444_supported = Some(
                    probe_nvenc_driver_caps(self.device)
                        .map(|c| c.av1_444)
                        .unwrap_or(false),
                );
            }
            if self.av1_444_supported == Some(false) {
                warn!("driver does not support AV1 4:4:4 encoding; using HEVC 4:4:4 instead");
                config.codec = VideoCodec::Hevc;
            }
        }
        if config != self.config {
            for mut old in std::mem::take(&mut self.sessions) {
                old.destroy(&self.lib);
            }
            self.config = config;
        }
        Ok(())
    }

    fn encode_frame(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
    ) -> Result<Vec<EncodedFrameOutput>, EncoderError> {
        NvencHardwareEncoder::encode_frame(self, frame, force_idr)
    }

    fn invalidate_reference_frames(
        &mut self,
        damaged_frame_id: u32,
        last_good_frame_id: u32,
    ) -> Result<(), EncoderError> {
        self.last_invalidation = Some(ReferenceInvalidationRecord {
            damaged_frame_id,
            last_good_frame_id,
        });
        let Some(invalidate) = self.lib.fns.nv_enc_invalidate_ref_frames else {
            return Ok(());
        };
        let Some((_, timestamp)) = self
            .frame_timestamps
            .iter()
            .find(|(id, _)| *id == damaged_frame_id)
        else {
            warn!(
                damaged_frame_id,
                "damaged frame is outside the encoder's timestamp window; skipping nvEncInvalidateRefFrames"
            );
            return Ok(());
        };
        for session in &self.sessions {
            let st = unsafe { invalidate(session.handle, *timestamp) };
            if st != NvEncStatus::Success as u32 {
                warn!(
                    damaged_frame_id,
                    status = st,
                    "nvEncInvalidateRefFrames failed; the next periodic intra refresh will recover"
                );
            }
        }
        Ok(())
    }

    fn last_invalidation(&self) -> Option<ReferenceInvalidationRecord> {
        self.last_invalidation
    }
}

/// Deterministic cross-platform encoder fallback for macOS testing and headless host simulation.
/// Produces Annex-B/OBU-tagged test bitstreams, honors Dual-NV12 (emitting substream 0 & 1),
/// and tracks `VideoFeedback::InvalidateReferenceFrame` without stalling on full IDR keyframes.
pub struct SyntheticVideoEncoder {
    config: NvencSessionConfig,
    next_frame_id: u32,
    force_idr_next: bool,
    pending_ref_recovery: bool,
    last_invalidation: Option<ReferenceInvalidationRecord>,
    invalidation_count: u64,
}

impl SyntheticVideoEncoder {
    pub fn new(config: NvencSessionConfig) -> Self {
        Self {
            config,
            next_frame_id: 0,
            force_idr_next: false,
            pending_ref_recovery: false,
            last_invalidation: None,
            invalidation_count: 0,
        }
    }

    pub fn invalidation_count(&self) -> u64 {
        self.invalidation_count
    }

    fn build_packet_bytes(
        &self,
        frame: &CapturedFrame,
        substream_id: u8,
        frame_id: u32,
        is_keyframe: bool,
        is_ref_recovery: bool,
    ) -> Bytes {
        let mut out = Vec::with_capacity(2048);
        // Codec-appropriate bitstream prefix (HEVC/H264 Annex-B start code or AV1 OBU header)
        match self.config.codec {
            VideoCodec::Hevc => {
                out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                let nal_type: u8 = if is_keyframe { 19 } else { 1 };
                out.push(nal_type << 1);
                out.push(0x01);
            }
            VideoCodec::Av1 => {
                // OBU_TEMPORAL_DELIMITER + OBU_FRAME marker
                out.extend_from_slice(&[0x12, 0x00, 0x32, 0x08]);
            }
            VideoCodec::H264 => {
                out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                out.push(if is_keyframe { 0x65 } else { 0x41 });
            }
        }
        out.extend_from_slice(&frame_id.to_be_bytes());
        out.push(substream_id);
        out.push(self.config.chroma_format_idc);
        out.push(if is_ref_recovery { 1 } else { 0 });
        out.extend_from_slice(&frame.width.to_be_bytes());
        out.extend_from_slice(&frame.height.to_be_bytes());

        // Deterministic payload bytes sampled from captured pixels or synthetic entropy
        match &frame.pixels {
            crate::capture_dxgi_wgc::CapturedPixelSource::CpuBgra(raw) if !raw.is_empty() => {
                let stride = (raw.len() / 1024).max(1);
                for idx in (0..raw.len()).step_by(stride).take(1024) {
                    out.push(raw[idx] ^ substream_id);
                }
            }
            _ => {
                for i in 0..1024u16 {
                    out.push(((i.wrapping_mul(31) ^ (frame_id as u16)) & 0xFF) as u8);
                }
            }
        }

        Bytes::from(out)
    }
}

impl VideoEncoderBackend for SyntheticVideoEncoder {
    fn config(&self) -> &NvencSessionConfig {
        &self.config
    }

    fn force_keyframe(&mut self) {
        self.force_idr_next = true;
    }

    fn last_frame_id(&self) -> u32 {
        self.next_frame_id
    }

    fn reconfigure(&mut self, config: NvencSessionConfig) -> Result<(), EncoderError> {
        if config.width == 0 || config.height == 0 {
            return Err(EncoderError::InvalidConfig(
                "encoder width and height must be non-zero".into(),
            ));
        }
        self.config = config;
        Ok(())
    }

    fn encode_frame(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
    ) -> Result<Vec<EncodedFrameOutput>, EncoderError> {
        let start = Instant::now();
        self.next_frame_id = self.next_frame_id.wrapping_add(1);
        let frame_id = self.next_frame_id;
        let forced = std::mem::replace(&mut self.force_idr_next, false);
        let is_keyframe = force_idr || forced || frame_id == 1;
        let is_ref_recovery = self.pending_ref_recovery;
        self.pending_ref_recovery = false;

        let is_intra_refresh = self.config.intra_refresh
            && (is_ref_recovery
                || (self.config.intra_refresh_period_frames > 0
                    && frame_id % self.config.intra_refresh_period_frames
                        < self.config.intra_refresh_duration_frames));

        let format_tag = self.config.format_tag();
        let primary_bytes =
            self.build_packet_bytes(frame, 0, frame_id, is_keyframe, is_ref_recovery);
        let encode_us = start.elapsed().as_micros().max(150) as u32;

        let mut outputs = vec![EncodedFrameOutput {
            substream_id: 0,
            frame_id,
            is_keyframe,
            is_intra_refresh,
            host_encode_us: encode_us,
            format_tag,
            capture_pts_us: frame.capture_timestamp_us,
            bitstream: primary_bytes,
        }];

        if self.config.dual_nv12_mode {
            let aux_bytes =
                self.build_packet_bytes(frame, 1, frame_id, is_keyframe, is_ref_recovery);
            outputs.push(EncodedFrameOutput {
                substream_id: 1,
                frame_id,
                is_keyframe,
                is_intra_refresh,
                host_encode_us: encode_us,
                format_tag,
                capture_pts_us: frame.capture_timestamp_us,
                bitstream: aux_bytes,
            });
        }

        Ok(outputs)
    }

    fn invalidate_reference_frames(
        &mut self,
        damaged_frame_id: u32,
        last_good_frame_id: u32,
    ) -> Result<(), EncoderError> {
        self.last_invalidation = Some(ReferenceInvalidationRecord {
            damaged_frame_id,
            last_good_frame_id,
        });
        self.invalidation_count += 1;
        self.pending_ref_recovery = true;
        Ok(())
    }

    fn last_invalidation(&self) -> Option<ReferenceInvalidationRecord> {
        self.last_invalidation
    }
}

/// Selects the hardware NVENC encoder when `nvEncodeAPI64.dll` and a D3D11 device are available,
/// otherwise falls back to `SyntheticVideoEncoder` (test bitstreams, NOT decodable video).
pub fn create_best_encoder(
    config: NvencSessionConfig,
    d3d11_device_ptr: *mut c_void,
) -> Box<dyn VideoEncoderBackend> {
    if d3d11_device_ptr.is_null() {
        warn!("no D3D11 device available; using the synthetic test encoder");
        return Box::new(SyntheticVideoEncoder::new(config));
    }
    match NvencHardwareEncoder::try_create(config.clone(), d3d11_device_ptr) {
        Ok(hw) => Box::new(hw),
        Err(err) => {
            error!(
                "hardware NVENC unavailable ({err}); using the synthetic test encoder - the stream will NOT be decodable video"
            );
            Box::new(SyntheticVideoEncoder::new(config))
        }
    }
}
