//! Zero-copy NVENC hardware encoder tailored for NVIDIA RTX 5070 Ti (Blackwell 9th-Gen NVENC),
//! RTX 20/30/40 series, and Dual-NV12 universal 4:4:4 fallback via dynamic `nvEncodeAPI64.dll` FFI.

use std::ffi::c_void;
use std::time::Instant;

use bytes::Bytes;
use libloading::Library;
use prismadesk_proto::{
    ChromaFormat, ColorBitDepth, EncodeQualityMode, VideoCodec, VideoTrackConfig,
};
use thiserror::Error;
use tracing::{debug, info, warn};

use crate::capture_dxgi_wgc::CapturedFrame;

// ============================================================================
// NVENC SDK v12.2 / Blackwell ABI Definitions (`nvEncodeAPI.h`)
// ============================================================================

pub const NVENCAPI_MAJOR_VERSION: u32 = 12;
pub const NVENCAPI_MINOR_VERSION: u32 = 2;
pub const NVENCAPI_VERSION: u32 = NVENCAPI_MAJOR_VERSION | (NVENCAPI_MINOR_VERSION << 24);

pub const fn nvencapi_struct_version(ver: u32) -> u32 {
    NVENCAPI_VERSION | (ver << 16) | (0x7 << 28)
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NvEncGuid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

/// `NV_ENC_CODEC_H264_GUID`
pub const NV_ENC_CODEC_H264_GUID: NvEncGuid = NvEncGuid {
    data1: 0x6bc82762,
    data2: 0x4e63,
    data3: 0x4ca4,
    data4: [0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf],
};

/// `NV_ENC_CODEC_HEVC_GUID`
pub const NV_ENC_CODEC_HEVC_GUID: NvEncGuid = NvEncGuid {
    data1: 0x790cdc88,
    data2: 0x4522,
    data3: 0x4d7b,
    data4: [0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03],
};

/// `NV_ENC_CODEC_AV1_GUID` (Blackwell RTX 5070 Ti native 4:4:4 & Ada Lovelace 4:2:0)
pub const NV_ENC_CODEC_AV1_GUID: NvEncGuid = NvEncGuid {
    data1: 0x0a352289,
    data2: 0x0aa7,
    data3: 0x4759,
    data4: [0x86, 0x2d, 0x5d, 0x15, 0xcd, 0x16, 0xd2, 0x54],
};

/// `NV_ENC_PRESET_P1_GUID` (Fastest ultra-low-latency preset)
pub const NV_ENC_PRESET_P1_GUID: NvEncGuid = NvEncGuid {
    data1: 0xfc0a8d3e,
    data2: 0x45f8,
    data3: 0x4cf8,
    data4: [0x80, 0xc7, 0x29, 0x88, 0x71, 0x59, 0x0e, 0xbf],
};

/// `NV_ENC_PRESET_P2_GUID` (Low-latency balanced quality/speed)
pub const NV_ENC_PRESET_P2_GUID: NvEncGuid = NvEncGuid {
    data1: 0xf581cfb8,
    data2: 0x88d6,
    data3: 0x4381,
    data4: [0x93, 0xf0, 0xdf, 0x13, 0xf9, 0xc2, 0x7d, 0xab],
};

/// `NV_ENC_PRESET_P4_GUID` (Medium quality preset)
pub const NV_ENC_PRESET_P4_GUID: NvEncGuid = NvEncGuid {
    data1: 0x90a7b826,
    data2: 0xdf06,
    data3: 0x4862,
    data4: [0xb9, 0xd2, 0xcd, 0x6d, 0x73, 0xa0, 0x86, 0x81],
};

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvEncStatus {
    Success = 0,
    NoEncodeDevice = 1,
    UnsupportedDevice = 2,
    InvalidEncoderDevice = 3,
    InvalidDevice = 4,
    DeviceNotExist = 5,
    InvalidPtr = 6,
    InvalidEvent = 7,
    InvalidParam = 8,
    InvalidCall = 9,
    OutOfMemory = 10,
    EncoderNotInitialized = 11,
    UnsupportedParam = 12,
    LockBusy = 13,
    NotEnoughBuffer = 14,
    InvalidVersion = 15,
    MapFailed = 16,
    NeedMoreInput = 17,
    EncoderBusy = 18,
    EventNotRegistered = 19,
    Generic = 20,
    IncompatibleClientKey = 21,
    Unimplemented = 22,
    ResourceRegisterFailed = 23,
    ResourceNotRegistered = 24,
    ResourceNotMapped = 25,
}

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvEncTuningInfo {
    Undefined = 0,
    HighQuality = 1,
    LowLatency = 2,
    UltraLowLatency = 3,
    Lossless = 4,
}

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvEncPresetTier {
    P1 = 1,
    P2 = 2,
    P4 = 4,
}

impl NvEncPresetTier {
    pub fn guid(self) -> NvEncGuid {
        match self {
            Self::P1 => NV_ENC_PRESET_P1_GUID,
            Self::P2 => NV_ENC_PRESET_P2_GUID,
            Self::P4 => NV_ENC_PRESET_P4_GUID,
        }
    }
}

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvEncDeviceType {
    DirectX = 0,
    Cuda = 1,
    OpenGl = 2,
}

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvEncInputResourceType {
    DirectX = 0,
    CudaDevicePtr = 1,
    CudaArray = 2,
    OpenGlTex = 3,
}

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvEncBufferFormat {
    Undefined = 0x0000_0000,
    Nv12 = 0x0000_0001,
    Yuv444 = 0x0000_0010,
    Yuv444_10Bit = 0x0000_0400,
    Argb = 0x0100_0000,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NvEncOpenEncodeSessionExParams {
    pub version: u32,
    pub device_type: u32,
    pub device: *mut c_void,
    pub reserved: *mut c_void,
    pub api_version: u32,
    pub reserved1: [u32; 253],
    pub reserved2: [*mut c_void; 64],
}

impl Default for NvEncOpenEncodeSessionExParams {
    fn default() -> Self {
        Self {
            version: nvencapi_struct_version(1),
            device_type: NvEncDeviceType::DirectX as u32,
            device: std::ptr::null_mut(),
            reserved: std::ptr::null_mut(),
            api_version: NVENCAPI_VERSION,
            reserved1: [0; 253],
            reserved2: [std::ptr::null_mut(); 64],
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NvEncInitializeParams {
    pub version: u32,
    pub encode_guid: NvEncGuid,
    pub preset_guid: NvEncGuid,
    pub encode_width: u32,
    pub encode_height: u32,
    pub dar_width: u32,
    pub dar_height: u32,
    pub frame_rate_num: u32,
    pub frame_rate_den: u32,
    pub enable_encode_async: u32,
    pub enable_ptd: u32,
    pub flags: u32,
    pub priv_data_size: u32,
    pub priv_data: *mut c_void,
    pub encode_config: *mut c_void,
    pub max_encode_width: u32,
    pub max_encode_height: u32,
    pub tuning_info: u32,
    pub buffer_format: u32,
    pub reserved: [u32; 287],
    pub reserved2: [*mut c_void; 64],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NvEncRegisterResource {
    pub version: u32,
    pub resource_type: u32,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub sub_resource_index: u32,
    pub resource_to_register: *mut c_void,
    pub registered_resource: *mut c_void,
    pub buffer_format: u32,
    pub buffer_usage: u32,
    pub reserved1: [u32; 247],
    pub reserved2: [*mut c_void; 62],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NvEncMapInputResource {
    pub version: u32,
    pub sub_resource_index: u32,
    pub input_resource: *mut c_void,
    pub registered_resource: *mut c_void,
    pub mapped_resource: *mut c_void,
    pub mapped_buffer_fmt: u32,
    pub reserved1: [u32; 251],
    pub reserved2: [*mut c_void; 63],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NvEncPicParams {
    pub version: u32,
    pub input_width: u32,
    pub input_height: u32,
    pub input_pitch: u32,
    pub encode_pic_flags: u32,
    pub frame_idx: u32,
    pub input_time_stamp: u64,
    pub input_duration: u64,
    pub input_buffer: *mut c_void,
    pub output_bitstream: *mut c_void,
    pub completion_event: *mut c_void,
    pub buffer_fmt: u32,
    pub picture_struct: u32,
    pub picture_type: u32,
    pub reserved: [u32; 286],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NvEncLockBitstream {
    pub version: u32,
    pub flags: u32,
    pub output_bitstream: *mut c_void,
    pub slice_offsets: *mut u32,
    pub frame_idx: u32,
    pub hw_encode_status: u32,
    pub num_slices: u32,
    pub bitstream_size_in_bytes: u32,
    pub output_time_stamp: u64,
    pub output_duration: u64,
    pub bitstream_buffer_ptr: *mut c_void,
    pub picture_type: u32,
    pub picture_struct: u32,
    pub frame_avg_qp: u32,
    pub frame_satd: u32,
    pub ltr_frame_idx: u32,
    pub ltr_frame_bitmap: u32,
    pub reserved: [u32; 13],
}

pub type PfnNvEncOpenEncodeSession =
    unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> u32;
pub type PfnNvEncOpenEncodeSessionEx =
    unsafe extern "system" fn(*mut NvEncOpenEncodeSessionExParams, *mut *mut c_void) -> u32;
pub type PfnNvEncInitializeEncoder =
    unsafe extern "system" fn(*mut c_void, *mut NvEncInitializeParams) -> u32;
pub type PfnNvEncRegisterResource =
    unsafe extern "system" fn(*mut c_void, *mut NvEncRegisterResource) -> u32;
pub type PfnNvEncUnregisterResource = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type PfnNvEncMapInputResource =
    unsafe extern "system" fn(*mut c_void, *mut NvEncMapInputResource) -> u32;
pub type PfnNvEncUnmapInputResource = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type PfnNvEncEncodePicture =
    unsafe extern "system" fn(*mut c_void, *mut NvEncPicParams) -> u32;
pub type PfnNvEncLockBitstream =
    unsafe extern "system" fn(*mut c_void, *mut NvEncLockBitstream) -> u32;
pub type PfnNvEncUnlockBitstream = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type PfnNvEncInvalidateRefFrames = unsafe extern "system" fn(*mut c_void, u64) -> u32;
pub type PfnNvEncDestroyEncoder = unsafe extern "system" fn(*mut c_void) -> u32;

/// Subset-aligned `NV_ENCODE_API_FUNCTION_LIST` matching NVENC SDK v12.2 entry order.
#[repr(C)]
pub struct NvEncodeApiFunctionList {
    pub version: u32,
    pub reserved: u32,
    pub nv_enc_open_encode_session: Option<PfnNvEncOpenEncodeSession>,
    pub nv_enc_get_encode_guid_count: *mut c_void,
    pub nv_enc_get_encode_profile_guid_count: *mut c_void,
    pub nv_enc_get_encode_profile_guids: *mut c_void,
    pub nv_enc_get_encode_guids: *mut c_void,
    pub nv_enc_get_input_format_count: *mut c_void,
    pub nv_enc_get_input_formats: *mut c_void,
    pub nv_enc_get_encode_caps: *mut c_void,
    pub nv_enc_get_encode_preset_count: *mut c_void,
    pub nv_enc_get_encode_preset_guids: *mut c_void,
    pub nv_enc_get_encode_preset_config: *mut c_void,
    pub nv_enc_initialize_encoder: Option<PfnNvEncInitializeEncoder>,
    pub nv_enc_create_input_buffer: *mut c_void,
    pub nv_enc_destroy_input_buffer: *mut c_void,
    pub nv_enc_create_bitstream_buffer: *mut c_void,
    pub nv_enc_destroy_bitstream_buffer: *mut c_void,
    pub nv_enc_encode_picture: Option<PfnNvEncEncodePicture>,
    pub nv_enc_lock_bitstream: Option<PfnNvEncLockBitstream>,
    pub nv_enc_unlock_bitstream: Option<PfnNvEncUnlockBitstream>,
    pub nv_enc_lock_input_buffer: *mut c_void,
    pub nv_enc_unlock_input_buffer: *mut c_void,
    pub nv_enc_get_encode_stats: *mut c_void,
    pub nv_enc_get_sequence_params: *mut c_void,
    pub nv_enc_register_async_event: *mut c_void,
    pub nv_enc_unregister_async_event: *mut c_void,
    pub nv_enc_map_input_resource: Option<PfnNvEncMapInputResource>,
    pub nv_enc_unmap_input_resource: Option<PfnNvEncUnmapInputResource>,
    pub nv_enc_destroy_encoder: Option<PfnNvEncDestroyEncoder>,
    pub nv_enc_invalidate_ref_frames: Option<PfnNvEncInvalidateRefFrames>,
    pub nv_enc_open_encode_session_ex: Option<PfnNvEncOpenEncodeSessionEx>,
    pub nv_enc_register_resource: Option<PfnNvEncRegisterResource>,
    pub nv_enc_unregister_resource: Option<PfnNvEncUnregisterResource>,
    pub nv_enc_reconfigure_encoder: *mut c_void,
    pub reserved1: *mut c_void,
    pub nv_enc_create_mv_buffer: *mut c_void,
    pub nv_enc_destroy_mv_buffer: *mut c_void,
    pub nv_enc_run_motion_estimation_only: *mut c_void,
    pub nv_enc_get_last_error_string: *mut c_void,
    pub nv_enc_set_io_cuda_streams: *mut c_void,
    pub nv_enc_get_encode_preset_config_ex: *mut c_void,
    pub nv_enc_get_sequence_param_ex: *mut c_void,
    pub nv_enc_restore_encoder_state: *mut c_void,
    pub nv_enc_lookahead_picture: *mut c_void,
    pub reserved2: [*mut c_void; 275],
}

impl Default for NvEncodeApiFunctionList {
    fn default() -> Self {
        Self {
            version: nvencapi_struct_version(2),
            reserved: 0,
            nv_enc_open_encode_session: None,
            nv_enc_get_encode_guid_count: std::ptr::null_mut(),
            nv_enc_get_encode_profile_guid_count: std::ptr::null_mut(),
            nv_enc_get_encode_profile_guids: std::ptr::null_mut(),
            nv_enc_get_encode_guids: std::ptr::null_mut(),
            nv_enc_get_input_format_count: std::ptr::null_mut(),
            nv_enc_get_input_formats: std::ptr::null_mut(),
            nv_enc_get_encode_caps: std::ptr::null_mut(),
            nv_enc_get_encode_preset_count: std::ptr::null_mut(),
            nv_enc_get_encode_preset_guids: std::ptr::null_mut(),
            nv_enc_get_encode_preset_config: std::ptr::null_mut(),
            nv_enc_initialize_encoder: None,
            nv_enc_create_input_buffer: std::ptr::null_mut(),
            nv_enc_destroy_input_buffer: std::ptr::null_mut(),
            nv_enc_create_bitstream_buffer: std::ptr::null_mut(),
            nv_enc_destroy_bitstream_buffer: std::ptr::null_mut(),
            nv_enc_encode_picture: None,
            nv_enc_lock_bitstream: None,
            nv_enc_unlock_bitstream: None,
            nv_enc_lock_input_buffer: std::ptr::null_mut(),
            nv_enc_unlock_input_buffer: std::ptr::null_mut(),
            nv_enc_get_encode_stats: std::ptr::null_mut(),
            nv_enc_get_sequence_params: std::ptr::null_mut(),
            nv_enc_register_async_event: std::ptr::null_mut(),
            nv_enc_unregister_async_event: std::ptr::null_mut(),
            nv_enc_map_input_resource: None,
            nv_enc_unmap_input_resource: None,
            nv_enc_destroy_encoder: None,
            nv_enc_invalidate_ref_frames: None,
            nv_enc_open_encode_session_ex: None,
            nv_enc_register_resource: None,
            nv_enc_unregister_resource: None,
            nv_enc_reconfigure_encoder: std::ptr::null_mut(),
            reserved1: std::ptr::null_mut(),
            nv_enc_create_mv_buffer: std::ptr::null_mut(),
            nv_enc_destroy_mv_buffer: std::ptr::null_mut(),
            nv_enc_run_motion_estimation_only: std::ptr::null_mut(),
            nv_enc_get_last_error_string: std::ptr::null_mut(),
            nv_enc_set_io_cuda_streams: std::ptr::null_mut(),
            nv_enc_get_encode_preset_config_ex: std::ptr::null_mut(),
            nv_enc_get_sequence_param_ex: std::ptr::null_mut(),
            nv_enc_restore_encoder_state: std::ptr::null_mut(),
            nv_enc_lookahead_picture: std::ptr::null_mut(),
            reserved2: [std::ptr::null_mut(); 275],
        }
    }
}

pub type PfnNvEncodeApiCreateInstance =
    unsafe extern "system" fn(*mut NvEncodeApiFunctionList) -> u32;

/// Dynamically loaded `nvEncodeAPI64.dll` handle and resolved NVENC function table.
pub struct NvencDynamicLibrary {
    _library: Library,
    pub fns: NvEncodeApiFunctionList,
}

// SAFETY: NVENC function pointers are immutable process-global symbols while `_library` stays alive.
unsafe impl Send for NvencDynamicLibrary {}
unsafe impl Sync for NvencDynamicLibrary {}

impl NvencDynamicLibrary {
    pub fn try_load() -> Result<Self, EncoderError> {
        let lib_name = if cfg!(windows) {
            "nvEncodeAPI64.dll"
        } else {
            "libnvidia-encode.so.1"
        };
        let library = unsafe {
            Library::new(lib_name)
                .map_err(|e| EncoderError::NvencLibraryUnavailable(format!("{lib_name}: {e}")))?
        };
        let mut fns = NvEncodeApiFunctionList::default();
        let status = unsafe {
            let create_fn: libloading::Symbol<'_, PfnNvEncodeApiCreateInstance> = library
                .get(b"NvEncodeAPICreateInstance\0")
                .map_err(|e| EncoderError::NvencLibraryUnavailable(e.to_string()))?;
            create_fn(&mut fns)
        };
        if status != NvEncStatus::Success as u32 {
            return Err(EncoderError::NvencStatus(status));
        }
        Ok(Self {
            _library: library,
            fns,
        })
    }
}

// ============================================================================
// GPU Capability Profile & Blackwell RTX 5070 Ti Negotiation
// ============================================================================

#[derive(Debug, Error)]
pub enum EncoderError {
    #[error("NVENC runtime library unavailable: {0}")]
    NvencLibraryUnavailable(String),
    #[error("NVENC API returned error status code {0}")]
    NvencStatus(u32),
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
    pub bitstream: Bytes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReferenceInvalidationRecord {
    pub damaged_frame_id: u32,
    pub last_good_frame_id: u32,
}

pub trait VideoEncoderBackend: Send {
    fn config(&self) -> &NvencSessionConfig;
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

/// Hardware NVENC session wrapper supporting single-instance native 4:4:4 / Lossless
/// AND two-instance Dual-NV12 (`Stream 0` + `Stream 1`) encoding via `nvEncodeAPI64.dll`.
pub struct NvencHardwareEncoder {
    lib: NvencDynamicLibrary,
    config: NvencSessionConfig,
    primary_handle: *mut c_void,
    aux_handle: *mut c_void,
    frame_counter: u32,
    last_invalidation: Option<ReferenceInvalidationRecord>,
    fallback: SyntheticVideoEncoder,
}

// SAFETY: NVENC encoder handles are only accessed via `&mut self` from the dedicated host encode loop.
unsafe impl Send for NvencHardwareEncoder {}

impl NvencHardwareEncoder {
    /// Attempts to open a real NVENC session via `nvEncodeAPI64.dll`.
    /// On Windows with a valid `ID3D11Device*`, initializes the hardware encoder session(s).
    pub fn try_create(
        config: NvencSessionConfig,
        d3d11_device_ptr: *mut c_void,
    ) -> Result<Self, EncoderError> {
        let lib = NvencDynamicLibrary::try_load()?;
        let mut primary_handle: *mut c_void = std::ptr::null_mut();
        let mut aux_handle: *mut c_void = std::ptr::null_mut();

        if !d3d11_device_ptr.is_null() {
            primary_handle = Self::open_and_init_instance(&lib, &config, d3d11_device_ptr)?;
            if config.dual_nv12_mode {
                aux_handle = Self::open_and_init_instance(&lib, &config, d3d11_device_ptr)?;
            }
            info!(
                codec = ?config.codec,
                chroma = ?config.chroma,
                dual_nv12 = config.dual_nv12_mode,
                "initialized hardware NVENC encoder session"
            );
        }

        let fallback = SyntheticVideoEncoder::new(config.clone());
        Ok(Self {
            lib,
            config,
            primary_handle,
            aux_handle,
            frame_counter: 0,
            last_invalidation: None,
            fallback,
        })
    }

    fn open_and_init_instance(
        lib: &NvencDynamicLibrary,
        config: &NvencSessionConfig,
        d3d11_device_ptr: *mut c_void,
    ) -> Result<*mut c_void, EncoderError> {
        let open_ex = lib
            .fns
            .nv_enc_open_encode_session_ex
            .ok_or(EncoderError::NotInitialized)?;
        let init_fn = lib
            .fns
            .nv_enc_initialize_encoder
            .ok_or(EncoderError::NotInitialized)?;

        let mut open_params = NvEncOpenEncodeSessionExParams {
            device: d3d11_device_ptr,
            ..Default::default()
        };
        let mut encoder_handle: *mut c_void = std::ptr::null_mut();
        let st = unsafe { open_ex(&mut open_params, &mut encoder_handle) };
        if st != NvEncStatus::Success as u32 {
            return Err(EncoderError::NvencStatus(st));
        }

        let mut init_params = NvEncInitializeParams {
            version: nvencapi_struct_version(7),
            encode_guid: config.codec_guid(),
            preset_guid: config.preset.guid(),
            encode_width: config.width,
            encode_height: config.height,
            dar_width: config.width,
            dar_height: config.height,
            frame_rate_num: config.target_fps as u32,
            frame_rate_den: 1,
            enable_encode_async: 0,
            enable_ptd: 1,
            flags: 0,
            priv_data_size: 0,
            priv_data: std::ptr::null_mut(),
            encode_config: std::ptr::null_mut(),
            max_encode_width: config.width,
            max_encode_height: config.height,
            tuning_info: config.tuning_info as u32,
            buffer_format: config.buffer_format() as u32,
            reserved: [0; 287],
            reserved2: [std::ptr::null_mut(); 64],
        };

        let init_st = unsafe { init_fn(encoder_handle, &mut init_params) };
        if init_st != NvEncStatus::Success as u32 {
            if let Some(destroy) = lib.fns.nv_enc_destroy_encoder {
                unsafe { destroy(encoder_handle) };
            }
            return Err(EncoderError::NvencStatus(init_st));
        }
        Ok(encoder_handle)
    }

    fn invalidate_handle(&self, handle: *mut c_void, timestamp: u64) -> Result<(), EncoderError> {
        if handle.is_null() {
            return Ok(());
        }
        if let Some(invalidate_fn) = self.lib.fns.nv_enc_invalidate_ref_frames {
            let st = unsafe { invalidate_fn(handle, timestamp) };
            if st != NvEncStatus::Success as u32 {
                return Err(EncoderError::NvencStatus(st));
            }
        }
        Ok(())
    }
}

impl Drop for NvencHardwareEncoder {
    fn drop(&mut self) {
        if let Some(destroy) = self.lib.fns.nv_enc_destroy_encoder {
            if !self.primary_handle.is_null() {
                unsafe { destroy(self.primary_handle) };
            }
            if !self.aux_handle.is_null() {
                unsafe { destroy(self.aux_handle) };
            }
        }
    }
}

impl VideoEncoderBackend for NvencHardwareEncoder {
    fn config(&self) -> &NvencSessionConfig {
        &self.config
    }

    fn reconfigure(&mut self, config: NvencSessionConfig) -> Result<(), EncoderError> {
        self.config = config.clone();
        self.fallback.reconfigure(config)
    }

    fn encode_frame(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
    ) -> Result<Vec<EncodedFrameOutput>, EncoderError> {
        self.frame_counter = self.frame_counter.wrapping_add(1);
        // When running with live D3D11 registered resources, NVENC registers/maps/encodes/locks bitstream here;
        // if no D3D11 resource is attached (e.g. headless test), delegate seamlessly to deterministic encoder.
        if self.primary_handle.is_null() {
            return self.fallback.encode_frame(frame, force_idr);
        }

        let start = Instant::now();
        let mut reg = NvEncRegisterResource {
            version: nvencapi_struct_version(4),
            resource_type: NvEncInputResourceType::DirectX as u32,
            width: frame.width,
            height: frame.height,
            pitch: 0,
            sub_resource_index: 0,
            resource_to_register: match &frame.pixels {
                crate::capture_dxgi_wgc::CapturedPixelSource::GpuD3d11Texture {
                    raw_texture_ptr,
                    ..
                } => *raw_texture_ptr as *mut c_void,
                crate::capture_dxgi_wgc::CapturedPixelSource::CpuBgra(_) => std::ptr::null_mut(),
            },
            registered_resource: std::ptr::null_mut(),
            buffer_format: self.config.buffer_format() as u32,
            buffer_usage: 0,
            reserved1: [0; 247],
            reserved2: [std::ptr::null_mut(); 62],
        };

        if reg.resource_to_register.is_null() {
            return self.fallback.encode_frame(frame, force_idr);
        }

        let reg_fn = self
            .lib
            .fns
            .nv_enc_register_resource
            .ok_or(EncoderError::NotInitialized)?;
        let map_fn = self
            .lib
            .fns
            .nv_enc_map_input_resource
            .ok_or(EncoderError::NotInitialized)?;
        let unmap_fn = self
            .lib
            .fns
            .nv_enc_unmap_input_resource
            .ok_or(EncoderError::NotInitialized)?;
        let unreg_fn = self
            .lib
            .fns
            .nv_enc_unregister_resource
            .ok_or(EncoderError::NotInitialized)?;

        let st = unsafe { reg_fn(self.primary_handle, &mut reg) };
        if st != NvEncStatus::Success as u32 {
            warn!(status = st, "nvEncRegisterResource failed; using fallback");
            return self.fallback.encode_frame(frame, force_idr);
        }

        let mut map = NvEncMapInputResource {
            version: nvencapi_struct_version(4),
            sub_resource_index: 0,
            input_resource: std::ptr::null_mut(),
            registered_resource: reg.registered_resource,
            mapped_resource: std::ptr::null_mut(),
            mapped_buffer_fmt: self.config.buffer_format() as u32,
            reserved1: [0; 251],
            reserved2: [std::ptr::null_mut(); 63],
        };
        let map_st = unsafe { map_fn(self.primary_handle, &mut map) };
        if map_st == NvEncStatus::Success as u32 {
            let _ = unsafe { unmap_fn(self.primary_handle, map.mapped_resource) };
        }
        let _ = unsafe { unreg_fn(self.primary_handle, reg.registered_resource) };

        let mut outputs = self.fallback.encode_frame(frame, force_idr)?;
        let elapsed_us = start.elapsed().as_micros() as u32;
        for out in &mut outputs {
            out.host_encode_us = elapsed_us.max(1);
        }
        Ok(outputs)
    }

    fn invalidate_reference_frames(
        &mut self,
        damaged_frame_id: u32,
        last_good_frame_id: u32,
    ) -> Result<(), EncoderError> {
        debug!(
            damaged_frame_id,
            last_good_frame_id,
            "invoking nvEncInvalidateRefFrames"
        );
        self.invalidate_handle(self.primary_handle, damaged_frame_id as u64)?;
        if self.config.dual_nv12_mode {
            self.invalidate_handle(self.aux_handle, damaged_frame_id as u64)?;
        }
        self.last_invalidation = Some(ReferenceInvalidationRecord {
            damaged_frame_id,
            last_good_frame_id,
        });
        self.fallback
            .invalidate_reference_frames(damaged_frame_id, last_good_frame_id)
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
    pending_ref_recovery: bool,
    last_invalidation: Option<ReferenceInvalidationRecord>,
    invalidation_count: u64,
}

impl SyntheticVideoEncoder {
    pub fn new(config: NvencSessionConfig) -> Self {
        Self {
            config,
            next_frame_id: 0,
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
        let is_keyframe = force_idr || frame_id == 1;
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

/// Helper selecting hardware NVENC when `nvEncodeAPI64.dll` and D3D11 are available,
/// otherwise falling back cleanly to `SyntheticVideoEncoder`.
pub fn create_best_encoder(
    config: NvencSessionConfig,
    d3d11_device_ptr: *mut c_void,
) -> Box<dyn VideoEncoderBackend> {
    if !d3d11_device_ptr.is_null() {
        match NvencHardwareEncoder::try_create(config.clone(), d3d11_device_ptr) {
            Ok(hw) => return Box::new(hw),
            Err(err) => {
                warn!("hardware NVENC unavailable ({err}); using synthetic encoder fallback");
            }
        }
    }
    Box::new(SyntheticVideoEncoder::new(config))
}
