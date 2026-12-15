//! NVENC SDK 13.1 ABI (`nvEncodeAPI.h`) definitions for the hardware encoder.
//!
//! Every layout below is pinned by compile-time `size_of` / `offset_of` assertions against values
//! measured with a C probe compiled against the SDK header (x86_64 Windows). C bitfields are
//! represented as plain integers; bit positions are documented on each field (LSB-first, the way
//! MSVC packs them).

use std::ffi::{c_char, c_void};

use libloading::Library;

/// `NVENCAPI_MAJOR_VERSION` / `NVENCAPI_MINOR_VERSION` of the SDK these definitions follow.
pub const NVENCAPI_MAJOR_VERSION: u32 = 13;
pub const NVENCAPI_MINOR_VERSION: u32 = 1;

/// API version advertised to the driver in `NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS::apiVersion`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NvencApiVersion {
    pub major: u32,
    pub minor: u32,
}

impl NvencApiVersion {
    pub const SDK_13_1: Self = Self { major: 13, minor: 1 };
    pub const SDK_13_0: Self = Self { major: 13, minor: 0 };

    pub const fn packed(self) -> u32 {
        self.major | (self.minor << 24)
    }

    /// `NVENCAPI_STRUCT_VERSION(ver)`
    pub const fn struct_version(self, ver: u32) -> u32 {
        self.packed() | (ver << 16) | (0x7 << 28)
    }

    /// Struct version for the structs that carry the SDK 12+ extended-version bit.
    pub const fn struct_version_ex(self, ver: u32) -> u32 {
        self.struct_version(ver) | (1 << 31)
    }
}

/// Sets `value` into bits `[shift, shift + width)` of a packed C bitfield word.
pub const fn set_bits(word: u32, shift: u32, width: u32, value: u32) -> u32 {
    let mask = ((1u32 << width) - 1) << shift;
    (word & !mask) | ((value << shift) & mask)
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NvEncGuid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

pub const NV_ENC_CODEC_H264_GUID: NvEncGuid = NvEncGuid {
    data1: 0x6bc82762,
    data2: 0x4e63,
    data3: 0x4ca4,
    data4: [0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf],
};
pub const NV_ENC_CODEC_HEVC_GUID: NvEncGuid = NvEncGuid {
    data1: 0x790cdc88,
    data2: 0x4522,
    data3: 0x4d7b,
    data4: [0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03],
};
pub const NV_ENC_CODEC_AV1_GUID: NvEncGuid = NvEncGuid {
    data1: 0x0a352289,
    data2: 0x0aa7,
    data3: 0x4759,
    data4: [0x86, 0x2d, 0x5d, 0x15, 0xcd, 0x16, 0xd2, 0x54],
};

pub const NV_ENC_CODEC_PROFILE_AUTOSELECT_GUID: NvEncGuid = NvEncGuid {
    data1: 0xbfd6f8e7,
    data2: 0x233c,
    data3: 0x4341,
    data4: [0x8b, 0x3e, 0x48, 0x18, 0x52, 0x38, 0x03, 0xf4],
};
pub const NV_ENC_H264_PROFILE_HIGH_444_GUID: NvEncGuid = NvEncGuid {
    data1: 0x7ac663cb,
    data2: 0xa598,
    data3: 0x4960,
    data4: [0xb8, 0x44, 0x33, 0x9b, 0x26, 0x1a, 0x7d, 0x52],
};
pub const NV_ENC_HEVC_PROFILE_MAIN_GUID: NvEncGuid = NvEncGuid {
    data1: 0xb514c39a,
    data2: 0xb55b,
    data3: 0x40fa,
    data4: [0x87, 0x8f, 0xf1, 0x25, 0x3b, 0x4d, 0xfd, 0xec],
};
pub const NV_ENC_HEVC_PROFILE_MAIN10_GUID: NvEncGuid = NvEncGuid {
    data1: 0xfa4d2b6c,
    data2: 0x3a5b,
    data3: 0x411a,
    data4: [0x80, 0x18, 0x0a, 0x3f, 0x5e, 0x3c, 0x9b, 0xe5],
};
/// HEVC Format Range Extensions profile (required for native 4:4:4).
pub const NV_ENC_HEVC_PROFILE_FREXT_GUID: NvEncGuid = NvEncGuid {
    data1: 0x51ec32b5,
    data2: 0x1b4c,
    data3: 0x453c,
    data4: [0x9c, 0xbd, 0xb6, 0x16, 0xbd, 0x62, 0x13, 0x41],
};
pub const NV_ENC_AV1_PROFILE_MAIN_GUID: NvEncGuid = NvEncGuid {
    data1: 0x5f2a39f5,
    data2: 0xf14e,
    data3: 0x4f95,
    data4: [0x9a, 0x9e, 0xb7, 0x6d, 0x56, 0x8f, 0xcf, 0x97],
};

pub const NV_ENC_PRESET_P1_GUID: NvEncGuid = NvEncGuid {
    data1: 0xfc0a8d3e,
    data2: 0x45f8,
    data3: 0x4cf8,
    data4: [0x80, 0xc7, 0x29, 0x88, 0x71, 0x59, 0x0e, 0xbf],
};
pub const NV_ENC_PRESET_P2_GUID: NvEncGuid = NvEncGuid {
    data1: 0xf581cfb8,
    data2: 0x88d6,
    data3: 0x4381,
    data4: [0x93, 0xf0, 0xdf, 0x13, 0xf9, 0xc2, 0x7d, 0xab],
};
pub const NV_ENC_PRESET_P3_GUID: NvEncGuid = NvEncGuid {
    data1: 0x36850110,
    data2: 0x3a07,
    data3: 0x441f,
    data4: [0x94, 0xd5, 0x36, 0x70, 0x63, 0x1f, 0x91, 0xf6],
};
pub const NV_ENC_PRESET_P4_GUID: NvEncGuid = NvEncGuid {
    data1: 0x90a7b826,
    data2: 0xdf06,
    data3: 0x4862,
    data4: [0xb9, 0xd2, 0xcd, 0x6d, 0x73, 0xa0, 0x86, 0x81],
};
pub const NV_ENC_PRESET_P5_GUID: NvEncGuid = NvEncGuid {
    data1: 0x21c6e6b4,
    data2: 0x297a,
    data3: 0x4cba,
    data4: [0x99, 0x8f, 0xb6, 0xcb, 0xde, 0x72, 0xad, 0xe3],
};
pub const NV_ENC_PRESET_P6_GUID: NvEncGuid = NvEncGuid {
    data1: 0x8e75c279,
    data2: 0x6299,
    data3: 0x4ab6,
    data4: [0x83, 0x02, 0x0b, 0x21, 0x5a, 0x33, 0x5c, 0xf5],
};
pub const NV_ENC_PRESET_P7_GUID: NvEncGuid = NvEncGuid {
    data1: 0x84848c12,
    data2: 0x6f71,
    data3: 0x4c13,
    data4: [0x93, 0x1b, 0x53, 0xe2, 0x83, 0xf5, 0x79, 0x74],
};

/// `NVENCSTATUS` values.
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

impl NvEncStatus {
    /// Human-readable `NVENCSTATUS` name for diagnostics.
    pub fn name(code: u32) -> &'static str {
        match code {
            0 => "NV_ENC_SUCCESS",
            1 => "NV_ENC_ERR_NO_ENCODE_DEVICE",
            2 => "NV_ENC_ERR_UNSUPPORTED_DEVICE",
            3 => "NV_ENC_ERR_INVALID_ENCODERDEVICE",
            4 => "NV_ENC_ERR_INVALID_DEVICE",
            5 => "NV_ENC_ERR_DEVICE_NOT_EXIST",
            6 => "NV_ENC_ERR_INVALID_PTR",
            7 => "NV_ENC_ERR_INVALID_EVENT",
            8 => "NV_ENC_ERR_INVALID_PARAM",
            9 => "NV_ENC_ERR_INVALID_CALL",
            10 => "NV_ENC_ERR_OUT_OF_MEMORY",
            11 => "NV_ENC_ERR_ENCODER_NOT_INITIALIZED",
            12 => "NV_ENC_ERR_UNSUPPORTED_PARAM",
            13 => "NV_ENC_ERR_LOCK_BUSY",
            14 => "NV_ENC_ERR_NOT_ENOUGH_BUFFER",
            15 => "NV_ENC_ERR_INVALID_VERSION",
            16 => "NV_ENC_ERR_MAP_FAILED",
            17 => "NV_ENC_ERR_NEED_MORE_INPUT",
            18 => "NV_ENC_ERR_ENCODER_BUSY",
            19 => "NV_ENC_ERR_EVENT_NOT_REGISTERED",
            20 => "NV_ENC_ERR_GENERIC",
            21 => "NV_ENC_ERR_INCOMPATIBLE_CLIENT_KEY",
            22 => "NV_ENC_ERR_UNIMPLEMENTED",
            23 => "NV_ENC_ERR_RESOURCE_REGISTER_FAILED",
            24 => "NV_ENC_ERR_RESOURCE_NOT_REGISTERED",
            25 => "NV_ENC_ERR_RESOURCE_NOT_MAPPED",
            _ => "NV_ENC_ERR_UNKNOWN",
        }
    }
}

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvEncTuningInfo {
    Undefined = 0,
    HighQuality = 1,
    LowLatency = 2,
    UltraLowLatency = 3,
    Lossless = 4,
    UltraHighQuality = 5,
}

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvEncPresetTier {
    P1 = 1,
    P2 = 2,
    P3 = 3,
    P4 = 4,
    P5 = 5,
    P6 = 6,
    P7 = 7,
}

impl NvEncPresetTier {
    pub fn guid(self) -> NvEncGuid {
        match self {
            Self::P1 => NV_ENC_PRESET_P1_GUID,
            Self::P2 => NV_ENC_PRESET_P2_GUID,
            Self::P3 => NV_ENC_PRESET_P3_GUID,
            Self::P4 => NV_ENC_PRESET_P4_GUID,
            Self::P5 => NV_ENC_PRESET_P5_GUID,
            Self::P6 => NV_ENC_PRESET_P6_GUID,
            Self::P7 => NV_ENC_PRESET_P7_GUID,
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

/// `NV_ENC_BUFFER_FORMAT`. `Argb` is 8-bit BGRA in memory (DXGI `B8G8R8A8`).
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvEncBufferFormat {
    Undefined = 0x0000_0000,
    Nv12 = 0x0000_0001,
    Yv12 = 0x0000_0010,
    Iyuv = 0x0000_0100,
    Yuv444 = 0x0000_1000,
    Yuv420_10Bit = 0x0001_0000,
    Yuv444_10Bit = 0x0010_0000,
    Argb = 0x0100_0000,
    Argb10 = 0x0200_0000,
    Ayuv = 0x0400_0000,
    Abgr = 0x1000_0000,
    Abgr10 = 0x2000_0000,
}

/// `NV_ENC_BUFFER_USAGE`
pub const NV_ENC_INPUT_IMAGE: u32 = 0;

/// `NV_ENC_PARAMS_RC_MODE`
pub const NV_ENC_PARAMS_RC_CONSTQP: u32 = 0;
pub const NV_ENC_PARAMS_RC_VBR: u32 = 1;
pub const NV_ENC_PARAMS_RC_CBR: u32 = 2;

/// `NV_ENC_PIC_TYPE`
pub const NV_ENC_PIC_TYPE_P: u32 = 0x0;
pub const NV_ENC_PIC_TYPE_B: u32 = 0x1;
pub const NV_ENC_PIC_TYPE_I: u32 = 0x2;
pub const NV_ENC_PIC_TYPE_IDR: u32 = 0x3;
pub const NV_ENC_PIC_TYPE_INTRA_REFRESH: u32 = 0x6;
/// Required in `NV_ENC_PIC_PARAMS::pictureType` when the encoder decides picture types (`enablePTD`).
pub const NV_ENC_PIC_TYPE_UNKNOWN: u32 = 0xFF;

/// `NV_ENC_PIC_FLAGS`
pub const NV_ENC_PIC_FLAG_FORCEINTRA: u32 = 0x1;
pub const NV_ENC_PIC_FLAG_FORCEIDR: u32 = 0x2;
pub const NV_ENC_PIC_FLAG_OUTPUT_SPSPPS: u32 = 0x4;

/// `NV_ENC_PIC_STRUCT_FRAME`
pub const NV_ENC_PIC_STRUCT_FRAME: u32 = 0x01;
/// `NV_ENC_PARAMS_FRAME_FIELD_MODE_FRAME`
pub const NV_ENC_PARAMS_FRAME_FIELD_MODE_FRAME: u32 = 0x01;
/// `NV_ENC_BIT_DEPTH_8`
pub const NV_ENC_BIT_DEPTH_8: u32 = 8;

/// `NV_ENC_CAP` values used for capability probing.
pub const NV_ENC_CAPS_SUPPORTED_RATECONTROL_MODES: u32 = 1;
pub const NV_ENC_CAPS_WIDTH_MAX: u32 = 16;
pub const NV_ENC_CAPS_HEIGHT_MAX: u32 = 17;
pub const NV_ENC_CAPS_SUPPORT_DYN_RES_CHANGE: u32 = 19;
pub const NV_ENC_CAPS_SUPPORT_INTRA_REFRESH: u32 = 25;
pub const NV_ENC_CAPS_SUPPORT_REF_PIC_INVALIDATION: u32 = 28;
pub const NV_ENC_CAPS_SUPPORT_YUV444_ENCODE: u32 = 33;
pub const NV_ENC_CAPS_SUPPORT_LOSSLESS_ENCODE: u32 = 34;
pub const NV_ENC_CAPS_SUPPORT_10BIT_ENCODE: u32 = 39;
pub const NV_ENC_CAPS_NUM_ENCODER_ENGINES: u32 = 49;

/// Bit layout of `NV_ENC_RC_PARAMS` flags (bit 0 = `enableMinQP`).
pub mod rc_flags {
    pub const ENABLE_MIN_QP: u32 = 1 << 0;
    pub const ENABLE_MAX_QP: u32 = 1 << 1;
    pub const ENABLE_INITIAL_RC_QP: u32 = 1 << 2;
    pub const ENABLE_AQ: u32 = 1 << 3;
    pub const ENABLE_LOOKAHEAD: u32 = 1 << 5;
    pub const DISABLE_IADAPT: u32 = 1 << 6;
    pub const DISABLE_BADAPT: u32 = 1 << 7;
    pub const ENABLE_TEMPORAL_AQ: u32 = 1 << 8;
    pub const ZERO_REORDER_DELAY: u32 = 1 << 9;
    pub const ENABLE_NON_REF_P: u32 = 1 << 10;
    pub const STRICT_GOP_TARGET: u32 = 1 << 11;
    pub const AQ_STRENGTH_SHIFT: u32 = 12;
    pub const ENABLE_EXT_LOOKAHEAD: u32 = 1 << 16;
}

/// Bit layout of `NV_ENC_CONFIG_HEVC` flags (bit 0 = `useConstrainedIntraPred`).
pub mod hevc_flags {
    pub const USE_CONSTRAINED_INTRA_PRED: u32 = 1 << 0;
    pub const DISABLE_DEBLOCK_ACROSS_SLICE_BOUNDARY: u32 = 1 << 1;
    pub const OUTPUT_BUFFERING_PERIOD_SEI: u32 = 1 << 2;
    pub const OUTPUT_PICTURE_TIMING_SEI: u32 = 1 << 3;
    pub const OUTPUT_AUD: u32 = 1 << 4;
    pub const ENABLE_LTR: u32 = 1 << 5;
    pub const DISABLE_SPS_PPS: u32 = 1 << 6;
    pub const REPEAT_SPS_PPS: u32 = 1 << 7;
    pub const ENABLE_INTRA_REFRESH: u32 = 1 << 8;
    /// `chromaFormatIDC` occupies bits 9..=10 (2 bits).
    pub const CHROMA_FORMAT_IDC_SHIFT: u32 = 9;
    pub const CHROMA_FORMAT_IDC_MASK: u32 = 0b11;
}

/// Bit layout of `NV_ENC_CONFIG_AV1` flags (bit 0 = `outputAnnexBFormat`).
pub mod av1_flags {
    pub const OUTPUT_ANNEX_B_FORMAT: u32 = 1 << 0;
    pub const ENABLE_TIMING_INFO: u32 = 1 << 1;
    pub const ENABLE_DECODER_MODEL_INFO: u32 = 1 << 2;
    pub const ENABLE_FRAME_ID_NUMBERS: u32 = 1 << 3;
    pub const DISABLE_SEQ_HDR: u32 = 1 << 4;
    pub const REPEAT_SEQ_HDR: u32 = 1 << 5;
    pub const ENABLE_INTRA_REFRESH: u32 = 1 << 6;
    /// `chromaFormatIDC` occupies bits 7..=8 (2 bits).
    pub const CHROMA_FORMAT_IDC_SHIFT: u32 = 7;
    pub const CHROMA_FORMAT_IDC_MASK: u32 = 0b11;
}

/// Bit layout of `NV_ENC_CONFIG_H264` flags (bit 0 = `enableTemporalSVC`).
pub mod h264_flags {
    pub const DISABLE_SPS_PPS: u32 = 1 << 7;
    pub const ENABLE_INTRA_REFRESH: u32 = 1 << 10;
    pub const REPEAT_SPS_PPS: u32 = 1 << 12;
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

impl NvEncOpenEncodeSessionExParams {
    pub fn new(api: NvencApiVersion, device: *mut c_void) -> Self {
        let mut params: Self = unsafe { std::mem::zeroed() };
        params.version = api.struct_version(1);
        params.device_type = NvEncDeviceType::DirectX as u32;
        params.device = device;
        params.api_version = api.packed();
        params
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NvEncCapsParam {
    pub version: u32,
    pub caps_to_query: u32,
    pub reserved: [u32; 62],
}

impl NvEncCapsParam {
    pub fn new(api: NvencApiVersion, caps_to_query: u32) -> Self {
        let mut params: Self = unsafe { std::mem::zeroed() };
        params.version = api.struct_version(1);
        params.caps_to_query = caps_to_query;
        params
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct NvEncQp {
    pub qp_inter_p: u32,
    pub qp_inter_b: u32,
    pub qp_intra: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NvEncRcParams {
    pub version: u32,
    pub rate_control_mode: u32,
    pub const_qp: NvEncQp,
    pub average_bit_rate: u32,
    pub max_bit_rate: u32,
    pub vbv_buffer_size: u32,
    pub vbv_initial_delay: u32,
    /// Packed bitfield, see `rc_flags`.
    pub flags: u32,
    pub min_qp: NvEncQp,
    pub max_qp: NvEncQp,
    pub initial_rc_qp: NvEncQp,
    pub temporal_layer_idx_mask: u32,
    pub temporal_layer_qp: [u8; 8],
    pub target_quality: u8,
    pub target_quality_lsb: u8,
    pub lookahead_depth: u16,
    pub low_delay_key_frame_scale: u8,
    pub y_dc_qp_index_offset: i8,
    pub u_dc_qp_index_offset: i8,
    pub v_dc_qp_index_offset: i8,
    pub qp_map_mode: u32,
    pub multi_pass: u32,
    pub alpha_layer_bitrate_ratio: u32,
    pub cb_qp_index_offset: i8,
    pub cr_qp_index_offset: i8,
    pub reserved2: u16,
    pub lookahead_level: u32,
    pub view_bitrate_ratios: [u8; 7],
    pub reserved3: u8,
    pub reserved1: u32,
}

impl NvEncRcParams {
    pub fn new(api: NvencApiVersion) -> Self {
        let mut params: Self = unsafe { std::mem::zeroed() };
        params.version = api.struct_version(1);
        params
    }
}

/// `NV_ENC_CONFIG_H264_VUI_PARAMETERS` (shared by HEVC as `NV_ENC_CONFIG_HEVC_VUI_PARAMETERS`).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NvEncVuiParameters {
    pub overscan_info_present_flag: u32,
    pub overscan_info: u32,
    pub video_signal_type_present_flag: u32,
    pub video_format: u32,
    pub video_full_range_flag: u32,
    pub colour_description_present_flag: u32,
    pub colour_primaries: u32,
    pub transfer_characteristics: u32,
    pub colour_matrix: u32,
    pub chroma_sample_location_flag: u32,
    pub chroma_sample_location_top: u32,
    pub chroma_sample_location_bot: u32,
    pub bitstream_restriction_flag: u32,
    pub timing_info_present_flag: u32,
    pub num_unit_in_ticks: u32,
    pub time_scale: u32,
    pub reserved: [u32; 12],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NvEncConfigH264 {
    /// Packed bitfield, see `h264_flags`.
    pub flags: u32,
    pub level: u32,
    pub idr_period: u32,
    pub separate_colour_plane_flag: u32,
    pub disable_deblocking_filter_idc: u32,
    pub num_temporal_layers: u32,
    pub sps_id: u32,
    pub pps_id: u32,
    pub adaptive_transform_mode: u32,
    pub fmo_mode: u32,
    pub bdirect_mode: u32,
    pub entropy_coding_mode: u32,
    pub stereo_mode: u32,
    pub intra_refresh_period: u32,
    pub intra_refresh_cnt: u32,
    pub max_num_ref_frames: u32,
    pub slice_mode: u32,
    pub slice_mode_data: u32,
    pub h264_vui_parameters: NvEncVuiParameters,
    pub ltr_num_frames: u32,
    pub ltr_trust_mode: u32,
    pub chroma_format_idc: u32,
    pub max_temporal_layers: u32,
    pub use_b_frames_as_ref: u32,
    pub num_ref_l0: u32,
    pub num_ref_l1: u32,
    pub output_bit_depth: u32,
    pub input_bit_depth: u32,
    pub tf_level: u32,
    pub reserved1: [u32; 264],
    pub reserved2: [*mut c_void; 64],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NvEncConfigHevc {
    pub level: u32,
    pub tier: u32,
    pub min_cu_size: u32,
    pub max_cu_size: u32,
    /// Packed bitfield, see `hevc_flags`.
    pub flags: u32,
    pub idr_period: u32,
    pub intra_refresh_period: u32,
    pub intra_refresh_cnt: u32,
    pub max_num_ref_frames_in_dpb: u32,
    pub ltr_num_frames: u32,
    pub vps_id: u32,
    pub sps_id: u32,
    pub pps_id: u32,
    pub slice_mode: u32,
    pub slice_mode_data: u32,
    pub max_temporal_layers_minus1: u32,
    pub hevc_vui_parameters: NvEncVuiParameters,
    pub ltr_trust_mode: u32,
    pub use_b_frames_as_ref: u32,
    pub num_ref_l0: u32,
    pub num_ref_l1: u32,
    pub tf_level: u32,
    pub disable_deblocking_filter_idc: u32,
    pub output_bit_depth: u32,
    pub input_bit_depth: u32,
    pub num_temporal_layers: u32,
    pub num_views: u32,
    pub reserved1: [u32; 208],
    pub reserved2: [*mut c_void; 64],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NvEncConfigAv1 {
    pub level: u32,
    pub tier: u32,
    pub min_part_size: u32,
    pub max_part_size: u32,
    /// Packed bitfield, see `av1_flags`.
    pub flags: u32,
    pub idr_period: u32,
    pub intra_refresh_period: u32,
    pub intra_refresh_cnt: u32,
    pub max_num_ref_frames_in_dpb: u32,
    pub num_tile_columns: u32,
    pub num_tile_rows: u32,
    pub reserved2: u32,
    pub tile_widths: *mut u32,
    pub tile_heights: *mut u32,
    pub max_temporal_layers_minus1: u32,
    pub color_primaries: u32,
    pub transfer_characteristics: u32,
    pub matrix_coefficients: u32,
    pub color_range: u32,
    pub chroma_sample_position: u32,
    pub use_b_frames_as_ref: u32,
    pub film_grain_params: *mut c_void,
    pub num_fwd_refs: u32,
    pub num_bwd_refs: u32,
    pub output_bit_depth: u32,
    pub input_bit_depth: u32,
    pub ltr_num_frames: u32,
    pub num_temporal_layers: u32,
    pub tf_level: u32,
    pub reserved1: [u32; 230],
    pub reserved3: [*mut c_void; 62],
}

/// `NV_ENC_CODEC_CONFIG`
#[repr(C)]
#[derive(Clone, Copy)]
pub union NvEncCodecConfig {
    pub h264: NvEncConfigH264,
    pub hevc: NvEncConfigHevc,
    pub av1: NvEncConfigAv1,
    pub reserved: [u32; 448],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct NvEncConfig {
    pub version: u32,
    pub profile_guid: NvEncGuid,
    pub gop_length: u32,
    pub frame_interval_p: i32,
    pub mono_chrome_encoding: u32,
    pub frame_field_mode: u32,
    pub mv_precision: u32,
    pub rc_params: NvEncRcParams,
    pub encode_codec_config: NvEncCodecConfig,
    pub reserved: [u32; 278],
    pub reserved2: [*mut c_void; 64],
}

impl NvEncConfig {
    pub fn new(api: NvencApiVersion) -> Self {
        let mut config: Self = unsafe { std::mem::zeroed() };
        config.version = api.struct_version_ex(9);
        config
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct NvEncPresetConfig {
    pub version: u32,
    pub reserved: u32,
    pub preset_cfg: NvEncConfig,
    pub reserved1: [u32; 256],
    pub reserved2: [*mut c_void; 64],
}

impl NvEncPresetConfig {
    pub fn new(api: NvencApiVersion) -> Self {
        let mut config: Self = unsafe { std::mem::zeroed() };
        config.version = api.struct_version_ex(5);
        config.preset_cfg.version = api.struct_version_ex(9);
        config
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct NvEncExternalMeHintCountsPerBlockType {
    /// Packed bitfield (counts per block type); zero = no external ME hints.
    pub counts: u32,
    pub reserved1: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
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
    /// Packed bitfield (bit 0 `reportSliceOffsets` ... bit 4 `enableWeightedPrediction`).
    pub flags: u32,
    pub priv_data_size: u32,
    pub reserved: u32,
    pub priv_data: *mut c_void,
    pub encode_config: *mut NvEncConfig,
    pub max_encode_width: u32,
    pub max_encode_height: u32,
    pub max_me_hint_counts_per_block: [NvEncExternalMeHintCountsPerBlockType; 2],
    pub tuning_info: u32,
    pub buffer_format: u32,
    pub num_state_buffers: u32,
    pub output_stats_level: u32,
    pub reserved1: [u32; 284],
    pub reserved2: [*mut c_void; 64],
}

impl NvEncInitializeParams {
    pub fn new(api: NvencApiVersion) -> Self {
        let mut params: Self = unsafe { std::mem::zeroed() };
        params.version = api.struct_version_ex(7);
        params
    }
}

/// `NV_ENC_CODEC_PIC_PARAMS` (codec-specific per-picture parameters; unused by this encoder).
#[repr(C)]
#[derive(Clone, Copy)]
pub union NvEncCodecPicParams {
    pub reserved: [u64; 193],
}

#[repr(C)]
#[derive(Clone, Copy)]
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
    pub codec_pic_params: NvEncCodecPicParams,
    pub me_hint_counts_per_block: [NvEncExternalMeHintCountsPerBlockType; 2],
    pub me_external_hints: *mut c_void,
    pub reserved2: [u32; 7],
    pub reserved5: [*mut c_void; 2],
    pub qp_delta_map: *mut i8,
    pub qp_delta_map_size: u32,
    pub reserved_bit_fields: u32,
    pub me_hint_ref_pic_dist: [u16; 2],
    pub diff_pic_num_hint: i32,
    pub alpha_buffer: *mut c_void,
    pub me_external_sb_hints: *mut c_void,
    pub me_sb_hints_count: u32,
    pub state_buffer_idx: u32,
    pub output_recon_buffer: *mut c_void,
    pub reserved3: [u32; 284],
    pub reserved6: [*mut c_void; 57],
}

impl NvEncPicParams {
    pub fn new(api: NvencApiVersion) -> Self {
        let mut params: Self = unsafe { std::mem::zeroed() };
        params.version = api.struct_version_ex(7);
        params.picture_struct = NV_ENC_PIC_STRUCT_FRAME;
        params
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct NvEncLockBitstream {
    pub version: u32,
    /// Packed bitfield (bit 0 `doNotWait`, bit 1 `ltrFrame`, bit 2 `getRCStats`).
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
    pub temporal_id: u32,
    pub intra_mb_count: u32,
    pub inter_mb_count: u32,
    pub average_mvx: i32,
    pub average_mvy: i32,
    pub alpha_layer_size_in_bytes: u32,
    pub output_stats_ptr_size: u32,
    pub reserved: u32,
    pub output_stats_ptr: *mut c_void,
    pub frame_idx_display: u32,
    pub reserved1: [u32; 219],
    pub reserved2: [*mut c_void; 63],
    pub reserved_internal: [u32; 8],
}

impl NvEncLockBitstream {
    pub fn new(api: NvencApiVersion) -> Self {
        let mut params: Self = unsafe { std::mem::zeroed() };
        params.version = api.struct_version_ex(2);
        params
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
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

impl NvEncMapInputResource {
    pub fn new(api: NvencApiVersion) -> Self {
        let mut params: Self = unsafe { std::mem::zeroed() };
        params.version = api.struct_version(4);
        params
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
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
    pub p_input_fence_point: *mut c_void,
    pub chroma_offset: [u32; 2],
    pub chroma_offset_in: [u32; 2],
    pub reserved1: [u32; 244],
    pub reserved2: [*mut c_void; 61],
}

impl NvEncRegisterResource {
    pub fn new(api: NvencApiVersion) -> Self {
        let mut params: Self = unsafe { std::mem::zeroed() };
        params.version = api.struct_version(5);
        params.resource_type = NvEncInputResourceType::DirectX as u32;
        params.buffer_usage = NV_ENC_INPUT_IMAGE;
        params
    }
}

/// `NV_ENC_CREATE_INPUT_BUFFER` (system-memory input buffer).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NvEncCreateInputBuffer {
    pub version: u32,
    pub width: u32,
    pub height: u32,
    pub memory_heap: u32,
    pub buffer_fmt: u32,
    pub reserved: u32,
    pub input_buffer: *mut c_void,
    pub p_sys_mem_buffer: *mut c_void,
    pub reserved1: [u32; 58],
    pub reserved2: [*mut c_void; 63],
}

impl NvEncCreateInputBuffer {
    pub fn new(api: NvencApiVersion) -> Self {
        let mut params: Self = unsafe { std::mem::zeroed() };
        params.version = api.struct_version(2);
        params
    }
}

/// `NV_ENC_CREATE_BITSTREAM_BUFFER` (output buffer for `nvEncEncodePicture`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NvEncCreateBitstreamBuffer {
    pub version: u32,
    pub size: u32,
    pub memory_heap: u32,
    pub reserved: u32,
    pub bitstream_buffer: *mut c_void,
    pub bitstream_buffer_ptr: *mut c_void,
    pub reserved1: [u32; 58],
    pub reserved2: [*mut c_void; 64],
}

impl NvEncCreateBitstreamBuffer {
    pub fn new(api: NvencApiVersion) -> Self {
        let mut params: Self = unsafe { std::mem::zeroed() };
        params.version = api.struct_version(1);
        params
    }
}

/// `NV_ENC_LOCK_INPUT_BUFFER`
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NvEncLockInputBuffer {
    pub version: u32,
    /// Packed bitfield (bit 0 `doNotWait`).
    pub flags: u32,
    pub input_buffer: *mut c_void,
    pub buffer_data_ptr: *mut c_void,
    pub pitch: u32,
    pub reserved1: [u32; 251],
    pub reserved2: [*mut c_void; 64],
}

impl NvEncLockInputBuffer {
    pub fn new(api: NvencApiVersion) -> Self {
        let mut params: Self = unsafe { std::mem::zeroed() };
        params.version = api.struct_version(1);
        params
    }
}

pub type PfnNvEncOpenEncodeSession =
    unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> u32;
pub type PfnNvEncCreateInputBuffer =
    unsafe extern "system" fn(*mut c_void, *mut NvEncCreateInputBuffer) -> u32;
pub type PfnNvEncCreateBitstreamBuffer =
    unsafe extern "system" fn(*mut c_void, *mut NvEncCreateBitstreamBuffer) -> u32;
pub type PfnNvEncDestroyBuffer = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type PfnNvEncLockInputBuffer =
    unsafe extern "system" fn(*mut c_void, *mut NvEncLockInputBuffer) -> u32;
pub type PfnNvEncOpenEncodeSessionEx =
    unsafe extern "system" fn(*mut NvEncOpenEncodeSessionExParams, *mut *mut c_void) -> u32;
pub type PfnNvEncGetEncodeCaps =
    unsafe extern "system" fn(*mut c_void, NvEncGuid, *mut NvEncCapsParam, *mut i32) -> u32;
pub type PfnNvEncGetEncodePresetConfigEx = unsafe extern "system" fn(
    *mut c_void,
    NvEncGuid,
    NvEncGuid,
    u32,
    *mut NvEncPresetConfig,
) -> u32;
pub type PfnNvEncInitializeEncoder =
    unsafe extern "system" fn(*mut c_void, *mut NvEncInitializeParams) -> u32;
pub type PfnNvEncRegisterResource =
    unsafe extern "system" fn(*mut c_void, *mut NvEncRegisterResource) -> u32;
pub type PfnNvEncUnregisterResource = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type PfnNvEncMapInputResource =
    unsafe extern "system" fn(*mut c_void, *mut NvEncMapInputResource) -> u32;
pub type PfnNvEncUnmapInputResource = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type PfnNvEncEncodePicture = unsafe extern "system" fn(*mut c_void, *mut NvEncPicParams) -> u32;
pub type PfnNvEncLockBitstream =
    unsafe extern "system" fn(*mut c_void, *mut NvEncLockBitstream) -> u32;
pub type PfnNvEncUnlockBitstream = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
pub type PfnNvEncInvalidateRefFrames = unsafe extern "system" fn(*mut c_void, u64) -> u32;
pub type PfnNvEncDestroyEncoder = unsafe extern "system" fn(*mut c_void) -> u32;
pub type PfnNvEncGetLastErrorString = unsafe extern "system" fn(*mut c_void) -> *const c_char;

/// `NV_ENCODE_API_FUNCTION_LIST` in SDK entry order.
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
    pub nv_enc_get_encode_caps: Option<PfnNvEncGetEncodeCaps>,
    pub nv_enc_get_encode_preset_count: *mut c_void,
    pub nv_enc_get_encode_preset_guids: *mut c_void,
    pub nv_enc_get_encode_preset_config: *mut c_void,
    pub nv_enc_initialize_encoder: Option<PfnNvEncInitializeEncoder>,
    pub nv_enc_create_input_buffer: Option<PfnNvEncCreateInputBuffer>,
    pub nv_enc_destroy_input_buffer: Option<PfnNvEncDestroyBuffer>,
    pub nv_enc_create_bitstream_buffer: Option<PfnNvEncCreateBitstreamBuffer>,
    pub nv_enc_destroy_bitstream_buffer: Option<PfnNvEncDestroyBuffer>,
    pub nv_enc_encode_picture: Option<PfnNvEncEncodePicture>,
    pub nv_enc_lock_bitstream: Option<PfnNvEncLockBitstream>,
    pub nv_enc_unlock_bitstream: Option<PfnNvEncUnlockBitstream>,
    pub nv_enc_lock_input_buffer: Option<PfnNvEncLockInputBuffer>,
    pub nv_enc_unlock_input_buffer: Option<PfnNvEncDestroyBuffer>,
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
    pub nv_enc_get_last_error_string: Option<PfnNvEncGetLastErrorString>,
    pub nv_enc_set_io_cuda_streams: *mut c_void,
    pub nv_enc_get_encode_preset_config_ex: Option<PfnNvEncGetEncodePresetConfigEx>,
    pub nv_enc_get_sequence_param_ex: *mut c_void,
    pub nv_enc_restore_encoder_state: *mut c_void,
    pub nv_enc_lookahead_picture: *mut c_void,
    pub reserved2: [*mut c_void; 275],
}

impl NvEncodeApiFunctionList {
    pub fn new(api: NvencApiVersion) -> Self {
        let mut list: Self = unsafe { std::mem::zeroed() };
        list.version = api.struct_version(2);
        list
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
    /// Loads the driver library and resolves the function table. `api` only selects the
    /// `NV_ENCODE_API_FUNCTION_LIST` struct version; the driver fills the table itself.
    pub fn try_load(api: NvencApiVersion) -> Result<Self, String> {
        let lib_name = if cfg!(windows) {
            "nvEncodeAPI64.dll"
        } else {
            "libnvidia-encode.so.1"
        };
        let library =
            unsafe { Library::new(lib_name) }.map_err(|e| format!("{lib_name}: {e}"))?;
        let mut fns = NvEncodeApiFunctionList::new(api);
        let status = unsafe {
            let create_fn: libloading::Symbol<'_, PfnNvEncodeApiCreateInstance> = library
                .get(b"NvEncodeAPICreateInstance\0")
                .map_err(|e| e.to_string())?;
            create_fn(&mut fns)
        };
        if status != NvEncStatus::Success as u32 {
            return Err(format!(
                "NvEncodeAPICreateInstance failed: {} ({status})",
                NvEncStatus::name(status)
            ));
        }
        Ok(Self {
            _library: library,
            fns,
        })
    }
}

// Layout lock: values measured with a C probe against nvEncodeAPI.h (SDK 13.1, x86_64 Windows).
const _: () = {
    use std::mem::{offset_of, size_of};

    assert!(size_of::<NvEncOpenEncodeSessionExParams>() == 1552);
    assert!(offset_of!(NvEncOpenEncodeSessionExParams, device) == 8);
    assert!(offset_of!(NvEncOpenEncodeSessionExParams, api_version) == 24);

    assert!(size_of::<NvEncCapsParam>() == 256);

    assert!(size_of::<NvEncInitializeParams>() == 1800);
    assert!(offset_of!(NvEncInitializeParams, priv_data_size) == 72);
    assert!(offset_of!(NvEncInitializeParams, priv_data) == 80);
    assert!(offset_of!(NvEncInitializeParams, encode_config) == 88);
    assert!(offset_of!(NvEncInitializeParams, max_me_hint_counts_per_block) == 104);
    assert!(offset_of!(NvEncInitializeParams, tuning_info) == 136);
    assert!(offset_of!(NvEncInitializeParams, buffer_format) == 140);

    assert!(size_of::<NvEncRcParams>() == 128);
    assert!(offset_of!(NvEncRcParams, const_qp) == 8);
    assert!(offset_of!(NvEncRcParams, min_qp) == 40);
    assert!(offset_of!(NvEncRcParams, temporal_layer_qp) == 80);
    assert!(offset_of!(NvEncRcParams, lookahead_depth) == 90);
    assert!(offset_of!(NvEncRcParams, qp_map_mode) == 96);
    assert!(offset_of!(NvEncRcParams, multi_pass) == 100);
    assert!(offset_of!(NvEncRcParams, lookahead_level) == 112);
    assert!(offset_of!(NvEncRcParams, reserved1) == 124);

    assert!(size_of::<NvEncVuiParameters>() == 112);
    assert!(size_of::<NvEncConfigH264>() == 1792);
    assert!(size_of::<NvEncConfigHevc>() == 1560);
    assert!(size_of::<NvEncConfigAv1>() == 1552);
    assert!(size_of::<NvEncCodecConfig>() == 1792);
    assert!(offset_of!(NvEncConfigH264, intra_refresh_period) == 52);
    assert!(offset_of!(NvEncConfigH264, h264_vui_parameters) == 72);
    assert!(offset_of!(NvEncConfigH264, chroma_format_idc) == 192);
    assert!(offset_of!(NvEncConfigH264, reserved1) == 224);
    assert!(offset_of!(NvEncConfigHevc, idr_period) == 20);
    assert!(offset_of!(NvEncConfigHevc, intra_refresh_period) == 24);
    assert!(offset_of!(NvEncConfigHevc, hevc_vui_parameters) == 64);
    assert!(offset_of!(NvEncConfigHevc, output_bit_depth) == 200);
    assert!(offset_of!(NvEncConfigHevc, reserved1) == 216);
    assert!(offset_of!(NvEncConfigAv1, idr_period) == 20);
    assert!(offset_of!(NvEncConfigAv1, color_primaries) == 68);
    assert!(offset_of!(NvEncConfigAv1, output_bit_depth) == 112);
    assert!(offset_of!(NvEncConfigAv1, reserved1) == 132);

    assert!(size_of::<NvEncConfig>() == 3584);
    assert!(offset_of!(NvEncConfig, profile_guid) == 4);
    assert!(offset_of!(NvEncConfig, gop_length) == 20);
    assert!(offset_of!(NvEncConfig, frame_interval_p) == 24);
    assert!(offset_of!(NvEncConfig, mono_chrome_encoding) == 28);
    assert!(offset_of!(NvEncConfig, frame_field_mode) == 32);
    assert!(offset_of!(NvEncConfig, mv_precision) == 36);
    assert!(offset_of!(NvEncConfig, rc_params) == 40);
    assert!(offset_of!(NvEncConfig, encode_codec_config) == 168);

    assert!(size_of::<NvEncPresetConfig>() == 5128);
    assert!(offset_of!(NvEncPresetConfig, preset_cfg) == 8);

    assert!(size_of::<NvEncCodecPicParams>() == 1544);
    assert!(size_of::<NvEncPicParams>() == 3360);
    assert!(offset_of!(NvEncPicParams, input_buffer) == 40);
    assert!(offset_of!(NvEncPicParams, codec_pic_params) == 80);
    assert!(offset_of!(NvEncPicParams, me_hint_counts_per_block) == 1624);
    assert!(offset_of!(NvEncPicParams, reserved2) == 1664);
    assert!(offset_of!(NvEncPicParams, reserved5) == 1696);
    assert!(offset_of!(NvEncPicParams, qp_delta_map) == 1712);
    assert!(offset_of!(NvEncPicParams, me_hint_ref_pic_dist) == 1728);
    assert!(offset_of!(NvEncPicParams, diff_pic_num_hint) == 1732);
    assert!(offset_of!(NvEncPicParams, alpha_buffer) == 1736);
    assert!(offset_of!(NvEncPicParams, reserved3) == 1768);

    assert!(size_of::<NvEncLockBitstream>() == 1544);
    assert!(offset_of!(NvEncLockBitstream, output_bitstream) == 8);
    assert!(offset_of!(NvEncLockBitstream, frame_idx) == 24);
    assert!(offset_of!(NvEncLockBitstream, bitstream_size_in_bytes) == 36);
    assert!(offset_of!(NvEncLockBitstream, output_time_stamp) == 40);
    assert!(offset_of!(NvEncLockBitstream, bitstream_buffer_ptr) == 56);
    assert!(offset_of!(NvEncLockBitstream, picture_type) == 64);
    assert!(offset_of!(NvEncLockBitstream, reserved1) == 132);
    assert!(offset_of!(NvEncLockBitstream, reserved2) == 1008);
    assert!(offset_of!(NvEncLockBitstream, reserved_internal) == 1512);

    assert!(size_of::<NvEncCreateBitstreamBuffer>() == 776);
    assert!(offset_of!(NvEncCreateBitstreamBuffer, bitstream_buffer) == 16);
    assert!(size_of::<NvEncCreateInputBuffer>() == 776);
    assert!(offset_of!(NvEncCreateInputBuffer, input_buffer) == 24);
    assert!(size_of::<NvEncLockInputBuffer>() == 1544);
    assert!(offset_of!(NvEncLockInputBuffer, buffer_data_ptr) == 16);

    assert!(size_of::<NvEncMapInputResource>() == 1544);
    assert!(offset_of!(NvEncMapInputResource, mapped_resource) == 24);
    assert!(offset_of!(NvEncMapInputResource, mapped_buffer_fmt) == 32);

    assert!(size_of::<NvEncRegisterResource>() == 1536);
    assert!(offset_of!(NvEncRegisterResource, resource_to_register) == 24);
    assert!(offset_of!(NvEncRegisterResource, registered_resource) == 32);
    assert!(offset_of!(NvEncRegisterResource, buffer_format) == 40);
    assert!(offset_of!(NvEncRegisterResource, p_input_fence_point) == 48);
    assert!(offset_of!(NvEncRegisterResource, reserved1) == 72);

    assert!(size_of::<NvEncodeApiFunctionList>() == 2552);
    assert!(offset_of!(NvEncodeApiFunctionList, nv_enc_encode_picture) == 136);
    assert!(offset_of!(NvEncodeApiFunctionList, nv_enc_lock_bitstream) == 144);
    assert!(offset_of!(NvEncodeApiFunctionList, nv_enc_open_encode_session_ex) == 240);
    assert!(offset_of!(NvEncodeApiFunctionList, nv_enc_get_encode_preset_config_ex) == 320);
    assert!(offset_of!(NvEncodeApiFunctionList, reserved2) == 352);
};
