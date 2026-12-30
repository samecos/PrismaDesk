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
/// `NVENCAPI_MINOR_VERSION` of the SDK these definitions follow.
pub const NVENCAPI_MINOR_VERSION: u32 = 1;

/// API version advertised to the driver in `NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS::apiVersion`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Encoded NVENC API version advertised to the driver in parameter blocks.
pub struct NvencApiVersion {
    /// `NVENCAPI_MAJOR_VERSION` component.
    pub major: u32,
    /// `NVENCAPI_MINOR_VERSION` component.
    pub minor: u32,
}

impl NvencApiVersion {
    /// SDK 13.1 version pair; tried first when opening a session.
    pub const SDK_13_1: Self = Self { major: 13, minor: 1 };
    /// SDK 13.0 version pair; fallback when 13.1 is rejected.
    pub const SDK_13_0: Self = Self { major: 13, minor: 0 };

    /// Packs `major` and `minor` into the `NVENCAPI_VERSION` word (`major | minor << 24`).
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
/// 16-byte GUID matching the SDK `GUID` layout.
pub struct NvEncGuid {
    /// First GUID word.
    pub data1: u32,
    /// Second GUID word.
    pub data2: u16,
    /// Third GUID word.
    pub data3: u16,
    /// Final 8 GUID bytes.
    pub data4: [u8; 8],
}

/// H.264 codec GUID (`NV_ENC_CODEC_H264_GUID`).
pub const NV_ENC_CODEC_H264_GUID: NvEncGuid = NvEncGuid {
    data1: 0x6bc82762,
    data2: 0x4e63,
    data3: 0x4ca4,
    data4: [0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf],
};
/// HEVC codec GUID (`NV_ENC_CODEC_HEVC_GUID`).
pub const NV_ENC_CODEC_HEVC_GUID: NvEncGuid = NvEncGuid {
    data1: 0x790cdc88,
    data2: 0x4522,
    data3: 0x4d7b,
    data4: [0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03],
};
/// AV1 codec GUID (`NV_ENC_CODEC_AV1_GUID`).
pub const NV_ENC_CODEC_AV1_GUID: NvEncGuid = NvEncGuid {
    data1: 0x0a352289,
    data2: 0x0aa7,
    data3: 0x4759,
    data4: [0x86, 0x2d, 0x5d, 0x15, 0xcd, 0x16, 0xd2, 0x54],
};

/// Auto-select profile GUID (`NV_ENC_CODEC_PROFILE_AUTOSELECT_GUID`).
pub const NV_ENC_CODEC_PROFILE_AUTOSELECT_GUID: NvEncGuid = NvEncGuid {
    data1: 0xbfd6f8e7,
    data2: 0x233c,
    data3: 0x4341,
    data4: [0x8b, 0x3e, 0x48, 0x18, 0x52, 0x38, 0x03, 0xf4],
};
/// H.264 High 4:4:4 profile GUID.
pub const NV_ENC_H264_PROFILE_HIGH_444_GUID: NvEncGuid = NvEncGuid {
    data1: 0x7ac663cb,
    data2: 0xa598,
    data3: 0x4960,
    data4: [0xb8, 0x44, 0x33, 0x9b, 0x26, 0x1a, 0x7d, 0x52],
};
/// HEVC Main profile GUID.
pub const NV_ENC_HEVC_PROFILE_MAIN_GUID: NvEncGuid = NvEncGuid {
    data1: 0xb514c39a,
    data2: 0xb55b,
    data3: 0x40fa,
    data4: [0x87, 0x8f, 0xf1, 0x25, 0x3b, 0x4d, 0xfd, 0xec],
};
/// HEVC Main 10 profile GUID.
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
/// AV1 Main profile GUID.
pub const NV_ENC_AV1_PROFILE_MAIN_GUID: NvEncGuid = NvEncGuid {
    data1: 0x5f2a39f5,
    data2: 0xf14e,
    data3: 0x4f95,
    data4: [0x9a, 0x9e, 0xb7, 0x6d, 0x56, 0x8f, 0xcf, 0x97],
};

/// Preset GUID for tier `P1`.
pub const NV_ENC_PRESET_P1_GUID: NvEncGuid = NvEncGuid {
    data1: 0xfc0a8d3e,
    data2: 0x45f8,
    data3: 0x4cf8,
    data4: [0x80, 0xc7, 0x29, 0x88, 0x71, 0x59, 0x0e, 0xbf],
};
/// Preset GUID for tier `P2`.
pub const NV_ENC_PRESET_P2_GUID: NvEncGuid = NvEncGuid {
    data1: 0xf581cfb8,
    data2: 0x88d6,
    data3: 0x4381,
    data4: [0x93, 0xf0, 0xdf, 0x13, 0xf9, 0xc2, 0x7d, 0xab],
};
/// Preset GUID for tier `P3`.
pub const NV_ENC_PRESET_P3_GUID: NvEncGuid = NvEncGuid {
    data1: 0x36850110,
    data2: 0x3a07,
    data3: 0x441f,
    data4: [0x94, 0xd5, 0x36, 0x70, 0x63, 0x1f, 0x91, 0xf6],
};
/// Preset GUID for tier `P4`.
pub const NV_ENC_PRESET_P4_GUID: NvEncGuid = NvEncGuid {
    data1: 0x90a7b826,
    data2: 0xdf06,
    data3: 0x4862,
    data4: [0xb9, 0xd2, 0xcd, 0x6d, 0x73, 0xa0, 0x86, 0x81],
};
/// Preset GUID for tier `P5`.
pub const NV_ENC_PRESET_P5_GUID: NvEncGuid = NvEncGuid {
    data1: 0x21c6e6b4,
    data2: 0x297a,
    data3: 0x4cba,
    data4: [0x99, 0x8f, 0xb6, 0xcb, 0xde, 0x72, 0xad, 0xe3],
};
/// Preset GUID for tier `P6`.
pub const NV_ENC_PRESET_P6_GUID: NvEncGuid = NvEncGuid {
    data1: 0x8e75c279,
    data2: 0x6299,
    data3: 0x4ab6,
    data4: [0x83, 0x02, 0x0b, 0x21, 0x5a, 0x33, 0x5c, 0xf5],
};
/// Preset GUID for tier `P7`.
pub const NV_ENC_PRESET_P7_GUID: NvEncGuid = NvEncGuid {
    data1: 0x84848c12,
    data2: 0x6f71,
    data3: 0x4c13,
    data4: [0x93, 0x1b, 0x53, 0xe2, 0x83, 0xf5, 0x79, 0x74],
};

/// `NVENCSTATUS` values.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// `NVENCSTATUS` return codes; the variants match the SDK numeric values.
pub enum NvEncStatus {
    /// `NV_ENC_SUCCESS`.
    Success = 0,
    /// `NV_ENC_ERR_NO_ENCODE_DEVICE`.
    NoEncodeDevice = 1,
    /// `NV_ENC_ERR_UNSUPPORTED_DEVICE`.
    UnsupportedDevice = 2,
    /// `NV_ENC_ERR_INVALID_ENCODER_DEVICE`.
    InvalidEncoderDevice = 3,
    /// `NV_ENC_ERR_INVALID_DEVICE`.
    InvalidDevice = 4,
    /// `NV_ENC_ERR_DEVICE_NOT_EXIST`.
    DeviceNotExist = 5,
    /// `NV_ENC_ERR_INVALID_PTR`.
    InvalidPtr = 6,
    /// `NV_ENC_ERR_INVALID_EVENT`.
    InvalidEvent = 7,
    /// `NV_ENC_ERR_INVALID_PARAM`.
    InvalidParam = 8,
    /// `NV_ENC_ERR_INVALID_CALL`.
    InvalidCall = 9,
    /// `NV_ENC_ERR_OUT_OF_MEMORY`.
    OutOfMemory = 10,
    /// `NV_ENC_ERR_ENCODER_NOT_INITIALIZED`.
    EncoderNotInitialized = 11,
    /// `NV_ENC_ERR_UNSUPPORTED_PARAM`.
    UnsupportedParam = 12,
    /// `NV_ENC_ERR_LOCK_BUSY`.
    LockBusy = 13,
    /// `NV_ENC_ERR_NOT_ENOUGH_BUFFER`.
    NotEnoughBuffer = 14,
    /// `NV_ENC_ERR_INVALID_VERSION`.
    InvalidVersion = 15,
    /// `NV_ENC_ERR_MAP_FAILED`.
    MapFailed = 16,
    /// `NV_ENC_ERR_NEED_MORE_INPUT`.
    NeedMoreInput = 17,
    /// `NV_ENC_ERR_ENCODER_BUSY`.
    EncoderBusy = 18,
    /// `NV_ENC_ERR_EVENT_NOT_REGISTERED`.
    EventNotRegistered = 19,
    /// `NV_ENC_ERR_GENERIC`.
    Generic = 20,
    /// `NV_ENC_ERR_INCOMPATIBLE_CLIENT_KEY`.
    IncompatibleClientKey = 21,
    /// `NV_ENC_ERR_UNIMPLEMENTED`.
    Unimplemented = 22,
    /// `NV_ENC_ERR_RESOURCE_REGISTER_FAILED`.
    ResourceRegisterFailed = 23,
    /// `NV_ENC_ERR_RESOURCE_NOT_REGISTERED`.
    ResourceNotRegistered = 24,
    /// `NV_ENC_ERR_RESOURCE_NOT_MAPPED`.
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
/// `NV_ENC_TUNING_INFO` values passed to preset lookup and encoder initialization.
pub enum NvEncTuningInfo {
    /// `NV_ENC_TUNING_INFO_UNDEFINED`.
    Undefined = 0,
    /// `NV_ENC_TUNING_INFO_HIGHQUALITY`.
    HighQuality = 1,
    /// `NV_ENC_TUNING_INFO_LOWLATENCY`.
    LowLatency = 2,
    /// `NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY`; used for streaming profiles.
    UltraLowLatency = 3,
    /// `NV_ENC_TUNING_INFO_LOSSLESS`; used for `HardwareLossless`.
    Lossless = 4,
    /// `NV_ENC_TUNING_INFO_ULTRAHIGHQUALITY`.
    UltraHighQuality = 5,
}

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// NVENC preset tier (`P1`..`P7`); `encode_nvenc` uses `P1` for low-latency/lossless
/// profiles and `P2` for visual-lossless 4:4:4 profiles.
pub enum NvEncPresetTier {
    /// Preset tier `P1` (`NV_ENC_PRESET_P1_GUID`); fastest preset, used for low latency.
    P1 = 1,
    /// Preset tier `P2` (`NV_ENC_PRESET_P2_GUID`); used for visual-lossless 4:4:4.
    P2 = 2,
    /// Preset tier `P3` (`NV_ENC_PRESET_P3_GUID`).
    P3 = 3,
    /// Preset tier `P4` (`NV_ENC_PRESET_P4_GUID`).
    P4 = 4,
    /// Preset tier `P5` (`NV_ENC_PRESET_P5_GUID`).
    P5 = 5,
    /// Preset tier `P6` (`NV_ENC_PRESET_P6_GUID`).
    P6 = 6,
    /// Preset tier `P7` (`NV_ENC_PRESET_P7_GUID`).
    P7 = 7,
}

impl NvEncPresetTier {
    /// Returns the preset GUID matching this tier.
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
/// `NV_ENC_DEVICE_TYPE`; the encoder only opens sessions on `DirectX` devices.
pub enum NvEncDeviceType {
    /// `NV_ENC_DEVICE_TYPE_DIRECTX`.
    DirectX = 0,
    /// `NV_ENC_DEVICE_TYPE_CUDA`.
    Cuda = 1,
    /// `NV_ENC_DEVICE_TYPE_OPENGL`.
    OpenGl = 2,
}

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// `NV_ENC_INPUT_RESOURCE_TYPE`; the encoder registers resources as `DirectX` textures.
pub enum NvEncInputResourceType {
    /// `NV_ENC_INPUT_RESOURCE_TYPE_DIRECT_X`.
    DirectX = 0,
    /// `NV_ENC_INPUT_RESOURCE_TYPE_CUDA_DEVICE_PTR`.
    CudaDevicePtr = 1,
    /// `NV_ENC_INPUT_RESOURCE_TYPE_CUDA_ARRAY`.
    CudaArray = 2,
    /// `NV_ENC_INPUT_RESOURCE_TYPE_OPEN_GL_TEX`.
    OpenGlTex = 3,
}

/// `NV_ENC_BUFFER_FORMAT`. `Argb` is 8-bit BGRA in memory (DXGI `B8G8R8A8`).
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvEncBufferFormat {
    /// `NV_ENC_BUFFER_FORMAT_UNDEFINED`.
    Undefined = 0x0000_0000,
    /// `NV_ENC_BUFFER_FORMAT_NV12`; used for the two Dual-NV12 substreams.
    Nv12 = 0x0000_0001,
    /// `NV_ENC_BUFFER_FORMAT_YV12`.
    Yv12 = 0x0000_0010,
    /// `NV_ENC_BUFFER_FORMAT_IYUV`.
    Iyuv = 0x0000_0100,
    /// `NV_ENC_BUFFER_FORMAT_YUV444`; 8-bit native 4:4:4.
    Yuv444 = 0x0000_1000,
    /// `NV_ENC_BUFFER_FORMAT_YUV420_10BIT`.
    Yuv420_10Bit = 0x0001_0000,
    /// `NV_ENC_BUFFER_FORMAT_YUV444_10BIT`.
    Yuv444_10Bit = 0x0010_0000,
    /// `NV_ENC_BUFFER_FORMAT_ARGB`; 8-bit BGRA in memory (DXGI `B8G8R8A8`).
    Argb = 0x0100_0000,
    /// `NV_ENC_BUFFER_FORMAT_ARGB10`.
    Argb10 = 0x0200_0000,
    /// `NV_ENC_BUFFER_FORMAT_AYUV`.
    Ayuv = 0x0400_0000,
    /// `NV_ENC_BUFFER_FORMAT_ABGR`.
    Abgr = 0x1000_0000,
    /// `NV_ENC_BUFFER_FORMAT_ABGR10`.
    Abgr10 = 0x2000_0000,
}

/// `NV_ENC_BUFFER_USAGE`
pub const NV_ENC_INPUT_IMAGE: u32 = 0;

/// `NV_ENC_PARAMS_RC_MODE`
pub const NV_ENC_PARAMS_RC_CONSTQP: u32 = 0;
/// Variable-bitrate rate control.
pub const NV_ENC_PARAMS_RC_VBR: u32 = 1;
/// Constant-bitrate rate control (used for `AdaptiveWan`).
pub const NV_ENC_PARAMS_RC_CBR: u32 = 2;

/// `NV_ENC_PIC_TYPE`
pub const NV_ENC_PIC_TYPE_P: u32 = 0x0;
/// `NV_ENC_PIC_TYPE_B`.
pub const NV_ENC_PIC_TYPE_B: u32 = 0x1;
/// `NV_ENC_PIC_TYPE_I`.
pub const NV_ENC_PIC_TYPE_I: u32 = 0x2;
/// `NV_ENC_PIC_TYPE_IDR`.
pub const NV_ENC_PIC_TYPE_IDR: u32 = 0x3;
/// `NV_ENC_PIC_TYPE_INTRA_REFRESH`.
pub const NV_ENC_PIC_TYPE_INTRA_REFRESH: u32 = 0x6;
/// Required in `NV_ENC_PIC_PARAMS::pictureType` when the encoder decides picture types (`enablePTD`).
pub const NV_ENC_PIC_TYPE_UNKNOWN: u32 = 0xFF;

/// `NV_ENC_PIC_FLAGS`
pub const NV_ENC_PIC_FLAG_FORCEINTRA: u32 = 0x1;
/// Force an IDR picture (used with `OUTPUT_SPSPPS` on keyframe requests).
pub const NV_ENC_PIC_FLAG_FORCEIDR: u32 = 0x2;
/// Emit SPS/PPS (or sequence header) with the picture.
pub const NV_ENC_PIC_FLAG_OUTPUT_SPSPPS: u32 = 0x4;

/// `NV_ENC_PIC_STRUCT_FRAME`
pub const NV_ENC_PIC_STRUCT_FRAME: u32 = 0x01;
/// `NV_ENC_PARAMS_FRAME_FIELD_MODE_FRAME`
pub const NV_ENC_PARAMS_FRAME_FIELD_MODE_FRAME: u32 = 0x01;
/// `NV_ENC_BIT_DEPTH_8`
pub const NV_ENC_BIT_DEPTH_8: u32 = 8;

/// `NV_ENC_CAP` values used for capability probing.
pub const NV_ENC_CAPS_SUPPORTED_RATECONTROL_MODES: u32 = 1;
/// Capability id for maximum width.
pub const NV_ENC_CAPS_WIDTH_MAX: u32 = 16;
/// Capability id for maximum height.
pub const NV_ENC_CAPS_HEIGHT_MAX: u32 = 17;
/// Capability id for dynamic resolution change.
pub const NV_ENC_CAPS_SUPPORT_DYN_RES_CHANGE: u32 = 19;
/// Capability id for intra refresh.
pub const NV_ENC_CAPS_SUPPORT_INTRA_REFRESH: u32 = 25;
/// Capability id for reference picture invalidation.
pub const NV_ENC_CAPS_SUPPORT_REF_PIC_INVALIDATION: u32 = 28;
/// Capability id for 4:4:4 encoding.
pub const NV_ENC_CAPS_SUPPORT_YUV444_ENCODE: u32 = 33;
/// Capability id for lossless encoding.
pub const NV_ENC_CAPS_SUPPORT_LOSSLESS_ENCODE: u32 = 34;
/// Capability id for 10-bit encoding.
pub const NV_ENC_CAPS_SUPPORT_10BIT_ENCODE: u32 = 39;
/// Capability id for the number of encoder engines.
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
/// `NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS`: arguments to `nvEncOpenEncodeSessionEx`.
pub struct NvEncOpenEncodeSessionExParams {
    /// Struct version (`NVENCAPI_STRUCT_VERSION(1)`), set by `new`.
    pub version: u32,
    /// Device type; `new` sets `DirectX`.
    pub device_type: u32,
    /// Opaque `ID3D11Device*` the encoder runs on.
    pub device: *mut c_void,
    /// Reserved; must stay null.
    pub reserved: *mut c_void,
    /// Packed API version from `NvencApiVersion::packed`.
    pub api_version: u32,
    /// Reserved padding; left zero.
    pub reserved1: [u32; 253],
    /// Reserved padding; left zero.
    pub reserved2: [*mut c_void; 64],
}

impl NvEncOpenEncodeSessionExParams {
    pub fn new(api: NvencApiVersion, device: *mut c_void) -> Self {
        // SAFETY: Plain C POD parameter struct; an all-zero value is a valid initial state.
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
/// `NV_ENC_CAPS_PARAM`: identifies the capability queried by `nvEncGetEncodeCaps`.
pub struct NvEncCapsParam {
    /// Struct version, set by `new`.
    pub version: u32,
    /// `NV_ENC_CAPS_*` identifier to query.
    pub caps_to_query: u32,
    /// Reserved padding; left zero.
    pub reserved: [u32; 62],
}

impl NvEncCapsParam {
    pub fn new(api: NvencApiVersion, caps_to_query: u32) -> Self {
        // SAFETY: Plain C POD parameter struct; an all-zero value is a valid initial state.
        let mut params: Self = unsafe { std::mem::zeroed() };
        params.version = api.struct_version(1);
        params.caps_to_query = caps_to_query;
        params
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
/// `NV_ENC_QP`: per-picture-type quantizer values.
pub struct NvEncQp {
    /// QP for inter-coded P frames.
    pub qp_inter_p: u32,
    /// QP for inter-coded B frames.
    pub qp_inter_b: u32,
    /// QP for intra-coded I frames.
    pub qp_intra: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
/// `NV_ENC_RC_PARAMS`: rate-control settings embedded in `NvEncConfig`.
pub struct NvEncRcParams {
    /// Struct version, set to `NVENCAPI_STRUCT_VERSION(1)`.
    pub version: u32,
    /// One of the `NV_ENC_PARAMS_RC_*` modes.
    pub rate_control_mode: u32,
    /// Per-picture-type QP values used in constant-QP mode.
    pub const_qp: NvEncQp,
    /// Average/target bitrate in bits per second (0 in constant-QP mode).
    pub average_bit_rate: u32,
    /// Maximum bitrate in bits per second (0 in constant-QP mode).
    pub max_bit_rate: u32,
    /// `NV_ENC_RC_PARAMS` member; left at the zero or preset default.
    pub vbv_buffer_size: u32,
    /// `NV_ENC_RC_PARAMS` member; left at the zero or preset default.
    pub vbv_initial_delay: u32,
    /// Packed bitfield, see `rc_flags`.
    pub flags: u32,
    /// Minimum QP clamp; left at the preset value.
    pub min_qp: NvEncQp,
    /// Maximum QP clamp; left at the preset value.
    pub max_qp: NvEncQp,
    /// Initial RC QP; left at the preset value.
    pub initial_rc_qp: NvEncQp,
    /// `NV_ENC_RC_PARAMS` member; left at the zero or preset default.
    pub temporal_layer_idx_mask: u32,
    /// `NV_ENC_RC_PARAMS` member; left at the zero or preset default.
    pub temporal_layer_qp: [u8; 8],
    /// `NV_ENC_RC_PARAMS` member; left at the zero or preset default.
    pub target_quality: u8,
    /// `NV_ENC_RC_PARAMS` member; left at the zero or preset default.
    pub target_quality_lsb: u8,
    /// `NV_ENC_RC_PARAMS` member; left at the zero or preset default.
    pub lookahead_depth: u16,
    /// `NV_ENC_RC_PARAMS` member; left at the zero or preset default.
    pub low_delay_key_frame_scale: u8,
    /// `NV_ENC_RC_PARAMS` member; left at the zero or preset default.
    pub y_dc_qp_index_offset: i8,
    /// `NV_ENC_RC_PARAMS` member; left at the zero or preset default.
    pub u_dc_qp_index_offset: i8,
    /// `NV_ENC_RC_PARAMS` member; left at the zero or preset default.
    pub v_dc_qp_index_offset: i8,
    /// `NV_ENC_RC_PARAMS` member; left at the zero or preset default.
    pub qp_map_mode: u32,
    /// `NV_ENC_RC_PARAMS` member; left at the zero or preset default.
    pub multi_pass: u32,
    /// `NV_ENC_RC_PARAMS` member; left at the zero or preset default.
    pub alpha_layer_bitrate_ratio: u32,
    /// `NV_ENC_RC_PARAMS` member; left at the zero or preset default.
    pub cb_qp_index_offset: i8,
    /// `NV_ENC_RC_PARAMS` member; left at the zero or preset default.
    pub cr_qp_index_offset: i8,
    /// `NV_ENC_RC_PARAMS` member; left at the zero or preset default.
    pub reserved2: u16,
    /// `NV_ENC_RC_PARAMS` member; left at the zero or preset default.
    pub lookahead_level: u32,
    /// `NV_ENC_RC_PARAMS` member; left at the zero or preset default.
    pub view_bitrate_ratios: [u8; 7],
    /// `NV_ENC_RC_PARAMS` member; left at the zero or preset default.
    pub reserved3: u8,
    /// `NV_ENC_RC_PARAMS` member; left at the zero or preset default.
    pub reserved1: u32,
}

impl NvEncRcParams {
    pub fn new(api: NvencApiVersion) -> Self {
        // SAFETY: Plain C POD parameter struct; an all-zero value is a valid initial state.
        let mut params: Self = unsafe { std::mem::zeroed() };
        params.version = api.struct_version(1);
        params
    }
}

/// `NV_ENC_CONFIG_H264_VUI_PARAMETERS` (shared by HEVC as `NV_ENC_CONFIG_HEVC_VUI_PARAMETERS`).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NvEncVuiParameters {
    /// `NV_ENC_CONFIG_H264_VUI_PARAMETERS` member; left at the zero or preset default.
    pub overscan_info_present_flag: u32,
    /// `NV_ENC_CONFIG_H264_VUI_PARAMETERS` member; left at the zero or preset default.
    pub overscan_info: u32,
    /// Set to 1 by `apply_bt709_vui`.
    pub video_signal_type_present_flag: u32,
    /// Set to 5 (unspecified) by `apply_bt709_vui`.
    pub video_format: u32,
    /// 1 for full-range YUV (Dual-NV12), 0 for limited range.
    pub video_full_range_flag: u32,
    /// Set to 1 by `apply_bt709_vui`.
    pub colour_description_present_flag: u32,
    /// BT.709 colour primaries code (1).
    pub colour_primaries: u32,
    /// BT.709 transfer characteristics code (1).
    pub transfer_characteristics: u32,
    /// BT.709 colour matrix code (1).
    pub colour_matrix: u32,
    /// `NV_ENC_CONFIG_H264_VUI_PARAMETERS` member; left at the zero or preset default.
    pub chroma_sample_location_flag: u32,
    /// `NV_ENC_CONFIG_H264_VUI_PARAMETERS` member; left at the zero or preset default.
    pub chroma_sample_location_top: u32,
    /// `NV_ENC_CONFIG_H264_VUI_PARAMETERS` member; left at the zero or preset default.
    pub chroma_sample_location_bot: u32,
    /// `NV_ENC_CONFIG_H264_VUI_PARAMETERS` member; left at the zero or preset default.
    pub bitstream_restriction_flag: u32,
    /// `NV_ENC_CONFIG_H264_VUI_PARAMETERS` member; left at the zero or preset default.
    pub timing_info_present_flag: u32,
    /// `NV_ENC_CONFIG_H264_VUI_PARAMETERS` member; left at the zero or preset default.
    pub num_unit_in_ticks: u32,
    /// `NV_ENC_CONFIG_H264_VUI_PARAMETERS` member; left at the zero or preset default.
    pub time_scale: u32,
    /// `NV_ENC_CONFIG_H264_VUI_PARAMETERS` member; left at the zero or preset default.
    pub reserved: [u32; 12],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
/// `NV_ENC_CONFIG_H264`: H.264 codec block of `NvEncCodecConfig`.
pub struct NvEncConfigH264 {
    /// Packed bitfield, see `h264_flags`.
    pub flags: u32,
    /// `NV_ENC_CONFIG_H264` member; left at the zero or preset default.
    pub level: u32,
    /// `NV_ENC_CONFIG_H264` member; left at the zero or preset default.
    pub idr_period: u32,
    /// `NV_ENC_CONFIG_H264` member; left at the zero or preset default.
    pub separate_colour_plane_flag: u32,
    /// `NV_ENC_CONFIG_H264` member; left at the zero or preset default.
    pub disable_deblocking_filter_idc: u32,
    /// `NV_ENC_CONFIG_H264` member; left at the zero or preset default.
    pub num_temporal_layers: u32,
    /// `NV_ENC_CONFIG_H264` member; left at the zero or preset default.
    pub sps_id: u32,
    /// `NV_ENC_CONFIG_H264` member; left at the zero or preset default.
    pub pps_id: u32,
    /// `NV_ENC_CONFIG_H264` member; left at the zero or preset default.
    pub adaptive_transform_mode: u32,
    /// `NV_ENC_CONFIG_H264` member; left at the zero or preset default.
    pub fmo_mode: u32,
    /// `NV_ENC_CONFIG_H264` member; left at the zero or preset default.
    pub bdirect_mode: u32,
    /// `NV_ENC_CONFIG_H264` member; left at the zero or preset default.
    pub entropy_coding_mode: u32,
    /// `NV_ENC_CONFIG_H264` member; left at the zero or preset default.
    pub stereo_mode: u32,
    /// Intra-refresh period in frames when intra refresh is enabled.
    pub intra_refresh_period: u32,
    /// Number of frames the intra-refresh wave spans.
    pub intra_refresh_cnt: u32,
    /// `NV_ENC_CONFIG_H264` member; left at the zero or preset default.
    pub max_num_ref_frames: u32,
    /// `NV_ENC_CONFIG_H264` member; left at the zero or preset default.
    pub slice_mode: u32,
    /// `NV_ENC_CONFIG_H264` member; left at the zero or preset default.
    pub slice_mode_data: u32,
    /// VUI block filled by `apply_bt709_vui`.
    pub h264_vui_parameters: NvEncVuiParameters,
    /// `NV_ENC_CONFIG_H264` member; left at the zero or preset default.
    pub ltr_num_frames: u32,
    /// `NV_ENC_CONFIG_H264` member; left at the zero or preset default.
    pub ltr_trust_mode: u32,
    /// `3` for native 4:4:4, `1` for 4:2:0.
    pub chroma_format_idc: u32,
    /// `NV_ENC_CONFIG_H264` member; left at the zero or preset default.
    pub max_temporal_layers: u32,
    /// `NV_ENC_CONFIG_H264` member; left at the zero or preset default.
    pub use_b_frames_as_ref: u32,
    /// `NV_ENC_CONFIG_H264` member; left at the zero or preset default.
    pub num_ref_l0: u32,
    /// `NV_ENC_CONFIG_H264` member; left at the zero or preset default.
    pub num_ref_l1: u32,
    /// Output bit depth (`NV_ENC_BIT_DEPTH_8`).
    pub output_bit_depth: u32,
    /// Input bit depth (`NV_ENC_BIT_DEPTH_8`).
    pub input_bit_depth: u32,
    /// `NV_ENC_CONFIG_H264` member; left at the zero or preset default.
    pub tf_level: u32,
    /// `NV_ENC_CONFIG_H264` member; left at the zero or preset default.
    pub reserved1: [u32; 264],
    /// `NV_ENC_CONFIG_H264` member; left at the zero or preset default.
    pub reserved2: [*mut c_void; 64],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
/// `NV_ENC_CONFIG_HEVC`: HEVC codec block of `NvEncCodecConfig`.
pub struct NvEncConfigHevc {
    /// `NV_ENC_CONFIG_HEVC` member; left at the zero or preset default.
    pub level: u32,
    /// `NV_ENC_CONFIG_HEVC` member; left at the zero or preset default.
    pub tier: u32,
    /// `NV_ENC_CONFIG_HEVC` member; left at the zero or preset default.
    pub min_cu_size: u32,
    /// `NV_ENC_CONFIG_HEVC` member; left at the zero or preset default.
    pub max_cu_size: u32,
    /// Packed bitfield, see `hevc_flags`.
    pub flags: u32,
    /// `NV_ENC_CONFIG_HEVC` member; left at the zero or preset default.
    pub idr_period: u32,
    /// Intra-refresh period in frames when intra refresh is enabled.
    pub intra_refresh_period: u32,
    /// Number of frames the intra-refresh wave spans.
    pub intra_refresh_cnt: u32,
    /// `NV_ENC_CONFIG_HEVC` member; left at the zero or preset default.
    pub max_num_ref_frames_in_dpb: u32,
    /// `NV_ENC_CONFIG_HEVC` member; left at the zero or preset default.
    pub ltr_num_frames: u32,
    /// `NV_ENC_CONFIG_HEVC` member; left at the zero or preset default.
    pub vps_id: u32,
    /// `NV_ENC_CONFIG_HEVC` member; left at the zero or preset default.
    pub sps_id: u32,
    /// `NV_ENC_CONFIG_HEVC` member; left at the zero or preset default.
    pub pps_id: u32,
    /// `NV_ENC_CONFIG_HEVC` member; left at the zero or preset default.
    pub slice_mode: u32,
    /// `NV_ENC_CONFIG_HEVC` member; left at the zero or preset default.
    pub slice_mode_data: u32,
    /// `NV_ENC_CONFIG_HEVC` member; left at the zero or preset default.
    pub max_temporal_layers_minus1: u32,
    /// VUI block filled by `apply_bt709_vui`.
    pub hevc_vui_parameters: NvEncVuiParameters,
    /// `NV_ENC_CONFIG_HEVC` member; left at the zero or preset default.
    pub ltr_trust_mode: u32,
    /// `NV_ENC_CONFIG_HEVC` member; left at the zero or preset default.
    pub use_b_frames_as_ref: u32,
    /// `NV_ENC_CONFIG_HEVC` member; left at the zero or preset default.
    pub num_ref_l0: u32,
    /// `NV_ENC_CONFIG_HEVC` member; left at the zero or preset default.
    pub num_ref_l1: u32,
    /// `NV_ENC_CONFIG_HEVC` member; left at the zero or preset default.
    pub tf_level: u32,
    /// `NV_ENC_CONFIG_HEVC` member; left at the zero or preset default.
    pub disable_deblocking_filter_idc: u32,
    /// Output bit depth (`NV_ENC_BIT_DEPTH_8`).
    pub output_bit_depth: u32,
    /// Input bit depth (`NV_ENC_BIT_DEPTH_8`).
    pub input_bit_depth: u32,
    /// `NV_ENC_CONFIG_HEVC` member; left at the zero or preset default.
    pub num_temporal_layers: u32,
    /// `NV_ENC_CONFIG_HEVC` member; left at the zero or preset default.
    pub num_views: u32,
    /// `NV_ENC_CONFIG_HEVC` member; left at the zero or preset default.
    pub reserved1: [u32; 208],
    /// `NV_ENC_CONFIG_HEVC` member; left at the zero or preset default.
    pub reserved2: [*mut c_void; 64],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
/// `NV_ENC_CONFIG_AV1`: AV1 codec block of `NvEncCodecConfig`.
pub struct NvEncConfigAv1 {
    /// `NV_ENC_CONFIG_AV1` member; left at the zero or preset default.
    pub level: u32,
    /// `NV_ENC_CONFIG_AV1` member; left at the zero or preset default.
    pub tier: u32,
    /// `NV_ENC_CONFIG_AV1` member; left at the zero or preset default.
    pub min_part_size: u32,
    /// `NV_ENC_CONFIG_AV1` member; left at the zero or preset default.
    pub max_part_size: u32,
    /// Packed bitfield, see `av1_flags`.
    pub flags: u32,
    /// `NV_ENC_CONFIG_AV1` member; left at the zero or preset default.
    pub idr_period: u32,
    /// Intra-refresh period in frames when intra refresh is enabled.
    pub intra_refresh_period: u32,
    /// Number of frames the intra-refresh wave spans.
    pub intra_refresh_cnt: u32,
    /// `NV_ENC_CONFIG_AV1` member; left at the zero or preset default.
    pub max_num_ref_frames_in_dpb: u32,
    /// `NV_ENC_CONFIG_AV1` member; left at the zero or preset default.
    pub num_tile_columns: u32,
    /// `NV_ENC_CONFIG_AV1` member; left at the zero or preset default.
    pub num_tile_rows: u32,
    /// `NV_ENC_CONFIG_AV1` member; left at the zero or preset default.
    pub reserved2: u32,
    /// `NV_ENC_CONFIG_AV1` member; left at the zero or preset default.
    pub tile_widths: *mut u32,
    /// `NV_ENC_CONFIG_AV1` member; left at the zero or preset default.
    pub tile_heights: *mut u32,
    /// `NV_ENC_CONFIG_AV1` member; left at the zero or preset default.
    pub max_temporal_layers_minus1: u32,
    /// BT.709 colour primaries code (1).
    pub color_primaries: u32,
    /// BT.709 transfer characteristics code (1).
    pub transfer_characteristics: u32,
    /// BT.709 matrix coefficients code (1).
    pub matrix_coefficients: u32,
    /// 1 for full range (Dual-NV12), 0 for limited range.
    pub color_range: u32,
    /// `NV_ENC_CONFIG_AV1` member; left at the zero or preset default.
    pub chroma_sample_position: u32,
    /// `NV_ENC_CONFIG_AV1` member; left at the zero or preset default.
    pub use_b_frames_as_ref: u32,
    /// `NV_ENC_CONFIG_AV1` member; left at the zero or preset default.
    pub film_grain_params: *mut c_void,
    /// `NV_ENC_CONFIG_AV1` member; left at the zero or preset default.
    pub num_fwd_refs: u32,
    /// `NV_ENC_CONFIG_AV1` member; left at the zero or preset default.
    pub num_bwd_refs: u32,
    /// Output bit depth (`NV_ENC_BIT_DEPTH_8`).
    pub output_bit_depth: u32,
    /// Input bit depth (`NV_ENC_BIT_DEPTH_8`).
    pub input_bit_depth: u32,
    /// `NV_ENC_CONFIG_AV1` member; left at the zero or preset default.
    pub ltr_num_frames: u32,
    /// `NV_ENC_CONFIG_AV1` member; left at the zero or preset default.
    pub num_temporal_layers: u32,
    /// `NV_ENC_CONFIG_AV1` member; left at the zero or preset default.
    pub tf_level: u32,
    /// `NV_ENC_CONFIG_AV1` member; left at the zero or preset default.
    pub reserved1: [u32; 230],
    /// `NV_ENC_CONFIG_AV1` member; left at the zero or preset default.
    pub reserved3: [*mut c_void; 62],
}

/// `NV_ENC_CODEC_CONFIG`
#[repr(C)]
#[derive(Clone, Copy)]
pub union NvEncCodecConfig {
    /// H.264 configuration; used when the session codec is H.264.
    pub h264: NvEncConfigH264,
    /// HEVC configuration; used when the session codec is HEVC.
    pub hevc: NvEncConfigHevc,
    /// AV1 configuration; used when the session codec is AV1.
    pub av1: NvEncConfigAv1,
    /// Reserved padding sizing the union.
    pub reserved: [u32; 448],
}

#[repr(C)]
#[derive(Clone, Copy)]
/// `NV_ENC_CONFIG`: top-level encoder configuration filled by `apply_overrides`.
pub struct NvEncConfig {
    /// Struct version (`struct_version_ex(9)`), set by `new`.
    pub version: u32,
    /// Codec profile GUID; replaced by `apply_overrides`.
    pub profile_guid: NvEncGuid,
    /// GOP length in frames; left at the preset value.
    pub gop_length: u32,
    /// Distance between P frames; set to 1 (no B frames).
    pub frame_interval_p: i32,
    /// `NV_ENC_CONFIG` member; left at the zero or preset default.
    pub mono_chrome_encoding: u32,
    /// `NV_ENC_PARAMS_FRAME_FIELD_MODE_FRAME` (progressive).
    pub frame_field_mode: u32,
    /// `NV_ENC_CONFIG` member; left at the zero or preset default.
    pub mv_precision: u32,
    /// Rate-control block, overridden per session.
    pub rc_params: NvEncRcParams,
    /// Codec-specific block matching the configured codec.
    pub encode_codec_config: NvEncCodecConfig,
    /// Reserved padding; left at the preset value.
    pub reserved: [u32; 278],
    /// Reserved padding; left null.
    pub reserved2: [*mut c_void; 64],
}

impl NvEncConfig {
    pub fn new(api: NvencApiVersion) -> Self {
        // SAFETY: Plain C POD parameter struct; an all-zero value is a valid initial state.
        let mut config: Self = unsafe { std::mem::zeroed() };
        config.version = api.struct_version_ex(9);
        config
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
/// `NV_ENC_PRESET_CONFIG`: output of `nvEncGetEncodePresetConfigEx`.
pub struct NvEncPresetConfig {
    /// Struct version (`struct_version_ex(5)`), set by `new`.
    pub version: u32,
    /// Reserved; left zero.
    pub reserved: u32,
    /// Preset configuration filled by `nvEncGetEncodePresetConfigEx`.
    pub preset_cfg: NvEncConfig,
    /// Reserved padding; left zero.
    pub reserved1: [u32; 256],
    /// Reserved padding; left null.
    pub reserved2: [*mut c_void; 64],
}

impl NvEncPresetConfig {
    pub fn new(api: NvencApiVersion) -> Self {
        // SAFETY: Plain C POD parameter struct; an all-zero value is a valid initial state.
        let mut config: Self = unsafe { std::mem::zeroed() };
        config.version = api.struct_version_ex(5);
        config.preset_cfg.version = api.struct_version_ex(9);
        config
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
/// `NV_ENC_EXTERNAL_ME_HINT_COUNTS_PER_BLOCKTYPE`; zeroed and unused here.
pub struct NvEncExternalMeHintCountsPerBlockType {
    /// Packed bitfield (counts per block type); zero = no external ME hints.
    pub counts: u32,
    /// Reserved padding; left zero.
    pub reserved1: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
/// `NV_ENC_INITIALIZE_PARAMS`: arguments to `nvEncInitializeEncoder`.
pub struct NvEncInitializeParams {
    /// Struct version (`struct_version_ex(7)`), set by `new`.
    pub version: u32,
    /// Codec GUID being initialized.
    pub encode_guid: NvEncGuid,
    /// Preset GUID from `NvencSessionConfig::preset`.
    pub preset_guid: NvEncGuid,
    /// Encoded picture width in pixels (even).
    pub encode_width: u32,
    /// Encoded picture height in pixels (even).
    pub encode_height: u32,
    /// Display aspect ratio width; set equal to `encode_width`.
    pub dar_width: u32,
    /// Display aspect ratio height; set equal to `encode_height`.
    pub dar_height: u32,
    /// Frame rate numerator (frames per second).
    pub frame_rate_num: u32,
    /// Frame rate denominator; set to 1.
    pub frame_rate_den: u32,
    /// 0: synchronous encoding on the calling thread.
    pub enable_encode_async: u32,
    /// 1: the encoder chooses picture types.
    pub enable_ptd: u32,
    /// Packed bitfield (bit 0 `reportSliceOffsets` ... bit 4 `enableWeightedPrediction`).
    pub flags: u32,
    /// Private data size; left zero (no private data).
    pub priv_data_size: u32,
    /// Reserved; left zero.
    pub reserved: u32,
    /// Private data pointer; left null.
    pub priv_data: *mut c_void,
    /// Points at the `NvEncConfig` filled by `apply_overrides`.
    pub encode_config: *mut NvEncConfig,
    /// Maximum encode width; set to the session width.
    pub max_encode_width: u32,
    /// Maximum encode height; set to the session height.
    pub max_encode_height: u32,
    /// External motion-estimation hints; left zero.
    pub max_me_hint_counts_per_block: [NvEncExternalMeHintCountsPerBlockType; 2],
    /// `NV_ENC_TUNING_INFO` value from the session config.
    pub tuning_info: u32,
    /// Input surface format (`NvEncBufferFormat` as `u32`).
    pub buffer_format: u32,
    /// State buffer count; left zero.
    pub num_state_buffers: u32,
    /// Output statistics level; left zero.
    pub output_stats_level: u32,
    /// Reserved padding; left zero.
    pub reserved1: [u32; 284],
    /// Reserved padding; left null.
    pub reserved2: [*mut c_void; 64],
}

impl NvEncInitializeParams {
    pub fn new(api: NvencApiVersion) -> Self {
        // SAFETY: Plain C POD parameter struct; an all-zero value is a valid initial state.
        let mut params: Self = unsafe { std::mem::zeroed() };
        params.version = api.struct_version_ex(7);
        params
    }
}

/// Bitfield flags for [`NvEncReconfigureParams::flags`].
#[allow(dead_code)]
pub mod reconfigure_flags {
    /// Reset internal rate-control and encoder state (usually paired with `FORCE_IDR`).
    pub const RESET_ENCODER: u32 = 1 << 0;
    /// Force the next picture to be encoded as an IDR keyframe.
    pub const FORCE_IDR: u32 = 1 << 1;
}

#[repr(C)]
#[derive(Clone, Copy)]
/// `NV_ENC_RECONFIGURE_PARAMS`: arguments to `nvEncReconfigureEncoder` for live in-place
/// bitrate/frame-rate updates without tearing down the active NVENC session.
pub struct NvEncReconfigureParams {
    /// Struct version (`struct_version_ex(1)`), set by `new`.
    pub version: u32,
    /// Updated encoder initialization parameters (`encode_config` points at live `NvEncConfig`).
    pub re_init_encode_params: NvEncInitializeParams,
    /// Packed bitfield (bit 0 = `resetEncoder`, bit 1 = `forceIDR`, bits 2..31 = `reserved1`).
    pub flags: u32,
}

impl NvEncReconfigureParams {
    pub fn new(api: NvencApiVersion, re_init_encode_params: NvEncInitializeParams) -> Self {
        Self {
            version: api.struct_version_ex(1),
            re_init_encode_params,
            flags: 0,
        }
    }
}

/// `NV_ENC_CODEC_PIC_PARAMS` (codec-specific per-picture parameters; unused by this encoder).
#[repr(C)]
#[derive(Clone, Copy)]
pub union NvEncCodecPicParams {
    /// Reserved bytes; the encoder supplies no codec-specific per-picture block.
    pub reserved: [u64; 193],
}

#[repr(C)]
#[derive(Clone, Copy)]
/// `NV_ENC_PIC_PARAMS`: per-frame parameters for `nvEncEncodePicture`.
pub struct NvEncPicParams {
    /// Struct version (`struct_version_ex(7)`), set by `new`.
    pub version: u32,
    /// Input width in pixels; set to the NVENC session width.
    pub input_width: u32,
    /// Input height in pixels; set to the NVENC session height.
    pub input_height: u32,
    /// Input line pitch; 0 for registered D3D11 resources.
    pub input_pitch: u32,
    /// `NV_ENC_PIC_FLAG_FORCEIDR | OUTPUT_SPSPPS` for forced keyframes, else 0.
    pub encode_pic_flags: u32,
    /// 0-based NVENC frame index (protocol `frame_id` minus one).
    pub frame_idx: u32,
    /// Frame timestamp in microseconds; also identifies the frame for invalidation.
    pub input_time_stamp: u64,
    /// Frame duration in microseconds (`1_000_000 / fps`).
    pub input_duration: u64,
    /// Mapped input resource from `nvEncMapInputResource`.
    pub input_buffer: *mut c_void,
    /// Bitstream buffer from `nvEncCreateBitstreamBuffer`.
    pub output_bitstream: *mut c_void,
    /// Unused (encoding is synchronous).
    pub completion_event: *mut c_void,
    /// Input surface format (`NvEncBufferFormat` as `u32`).
    pub buffer_fmt: u32,
    /// `NV_ENC_PIC_STRUCT_FRAME`, set by `new`.
    pub picture_struct: u32,
    /// `NV_ENC_PIC_TYPE_UNKNOWN` when `enable_ptd` lets the encoder decide.
    pub picture_type: u32,
    /// Codec-specific overrides; left zero.
    pub codec_pic_params: NvEncCodecPicParams,
    /// External ME hint counts; left zero.
    pub me_hint_counts_per_block: [NvEncExternalMeHintCountsPerBlockType; 2],
    /// External ME hints pointer; left null.
    pub me_external_hints: *mut c_void,
    /// Reserved; left zero.
    pub reserved2: [u32; 7],
    /// Reserved; left null.
    pub reserved5: [*mut c_void; 2],
    /// QP delta map pointer; left null.
    pub qp_delta_map: *mut i8,
    /// QP delta map size; left zero.
    pub qp_delta_map_size: u32,
    /// Reserved; left zero.
    pub reserved_bit_fields: u32,
    /// Reference picture distance hints; left zero.
    pub me_hint_ref_pic_dist: [u16; 2],
    /// Picture number hint; left zero.
    pub diff_pic_num_hint: i32,
    /// Alpha layer buffer pointer; left null.
    pub alpha_buffer: *mut c_void,
    /// External SB hints pointer; left null.
    pub me_external_sb_hints: *mut c_void,
    /// External SB hint count; left zero.
    pub me_sb_hints_count: u32,
    /// State buffer index; left zero.
    pub state_buffer_idx: u32,
    /// Reconstruction buffer pointer; left null.
    pub output_recon_buffer: *mut c_void,
    /// Reserved padding; left zero.
    pub reserved3: [u32; 284],
    /// Reserved padding; left null.
    pub reserved6: [*mut c_void; 57],
}

impl NvEncPicParams {
    pub fn new(api: NvencApiVersion) -> Self {
        // SAFETY: Plain C POD parameter struct; an all-zero value is a valid initial state.
        let mut params: Self = unsafe { std::mem::zeroed() };
        params.version = api.struct_version_ex(7);
        params.picture_struct = NV_ENC_PIC_STRUCT_FRAME;
        params
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
/// `NV_ENC_LOCK_BITSTREAM`: input/output of `nvEncLockBitstream`.
pub struct NvEncLockBitstream {
    /// Struct version (`struct_version_ex(2)`), set by `new`.
    pub version: u32,
    /// Packed bitfield (bit 0 `doNotWait`, bit 1 `ltrFrame`, bit 2 `getRCStats`).
    pub flags: u32,
    /// Bitstream buffer handle to lock (from the NVENC session).
    pub output_bitstream: *mut c_void,
    /// Slice offsets output pointer; left null.
    pub slice_offsets: *mut u32,
    /// 0-based NVENC frame index being locked.
    pub frame_idx: u32,
    /// Hardware error status filled by the driver.
    pub hw_encode_status: u32,
    /// Number of slices filled by the driver.
    pub num_slices: u32,
    /// Size in bytes of the encoded bitstream.
    pub bitstream_size_in_bytes: u32,
    /// Frame timestamp filled by the driver; left zero on input.
    pub output_time_stamp: u64,
    /// Frame duration filled by the driver; left zero on input.
    pub output_duration: u64,
    /// CPU pointer to the locked bitstream bytes.
    pub bitstream_buffer_ptr: *mut c_void,
    /// `NV_ENC_PIC_TYPE_*` of the encoded picture.
    pub picture_type: u32,
    /// Picture structure filled by the driver.
    pub picture_struct: u32,
    /// Average QP of the encoded frame.
    pub frame_avg_qp: u32,
    /// Frame SATD filled by the driver.
    pub frame_satd: u32,
    /// Long-term reference frame index; unused.
    pub ltr_frame_idx: u32,
    /// Long-term reference bitmap; unused.
    pub ltr_frame_bitmap: u32,
    /// Temporal layer id; unused.
    pub temporal_id: u32,
    /// Intra macroblock count; unused.
    pub intra_mb_count: u32,
    /// Inter macroblock count; unused.
    pub inter_mb_count: u32,
    /// Average motion vector X; unused.
    pub average_mvx: i32,
    /// Average motion vector Y; unused.
    pub average_mvy: i32,
    /// Alpha layer size; unused.
    pub alpha_layer_size_in_bytes: u32,
    /// Output stats buffer size; unused.
    pub output_stats_ptr_size: u32,
    /// Reserved; left zero.
    pub reserved: u32,
    /// Output stats pointer; left null.
    pub output_stats_ptr: *mut c_void,
    /// Display order frame index; unused.
    pub frame_idx_display: u32,
    /// Reserved padding; left zero.
    pub reserved1: [u32; 219],
    /// Reserved padding; left null.
    pub reserved2: [*mut c_void; 63],
    /// Reserved internal fields; left zero.
    pub reserved_internal: [u32; 8],
}

impl NvEncLockBitstream {
    pub fn new(api: NvencApiVersion) -> Self {
        // SAFETY: Plain C POD parameter struct; an all-zero value is a valid initial state.
        let mut params: Self = unsafe { std::mem::zeroed() };
        params.version = api.struct_version_ex(2);
        params
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
/// `NV_ENC_MAP_INPUT_RESOURCE`: arguments to `nvEncMapInputResource`.
pub struct NvEncMapInputResource {
    /// Struct version (`NVENCAPI_STRUCT_VERSION(4)`), set by `new`.
    pub version: u32,
    /// Subresource index; left zero.
    pub sub_resource_index: u32,
    /// Input resource; left null (mapped via `registered_resource`).
    pub input_resource: *mut c_void,
    /// Registration handle from `nvEncRegisterResource`.
    pub registered_resource: *mut c_void,
    /// Opaque mapped input passed to `NvEncPicParams::input_buffer`.
    pub mapped_resource: *mut c_void,
    /// Format the mapped resource is exposed in (`Argb` here).
    pub mapped_buffer_fmt: u32,
    /// Reserved padding; left zero.
    pub reserved1: [u32; 251],
    /// Reserved padding; left null.
    pub reserved2: [*mut c_void; 63],
}

impl NvEncMapInputResource {
    pub fn new(api: NvencApiVersion) -> Self {
        // SAFETY: Plain C POD parameter struct; an all-zero value is a valid initial state.
        let mut params: Self = unsafe { std::mem::zeroed() };
        params.version = api.struct_version(4);
        params
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
/// `NV_ENC_REGISTER_RESOURCE`: arguments to `nvEncRegisterResource`.
pub struct NvEncRegisterResource {
    /// Struct version (`NVENCAPI_STRUCT_VERSION(5)`), set by `new`.
    pub version: u32,
    /// Device resource type; `new` sets `DirectX`.
    pub resource_type: u32,
    /// Surface width in pixels.
    pub width: u32,
    /// Surface height in pixels.
    pub height: u32,
    /// Line pitch; 0 for D3D11 textures.
    pub pitch: u32,
    /// Subresource index; 0.
    pub sub_resource_index: u32,
    /// Opaque `ID3D11Texture2D*` being registered.
    pub resource_to_register: *mut c_void,
    /// Output registration handle.
    pub registered_resource: *mut c_void,
    /// Format of the registered surface (`NvEncBufferFormat` as `u32`).
    pub buffer_format: u32,
    /// `NV_ENC_INPUT_IMAGE`, set by `new`.
    pub buffer_usage: u32,
    /// Input fence point; left null.
    pub p_input_fence_point: *mut c_void,
    /// Chroma plane offsets; left zero.
    pub chroma_offset: [u32; 2],
    /// Input chroma plane offsets; left zero.
    pub chroma_offset_in: [u32; 2],
    /// Reserved padding; left zero.
    pub reserved1: [u32; 244],
    /// Reserved padding; left null.
    pub reserved2: [*mut c_void; 61],
}

impl NvEncRegisterResource {
    pub fn new(api: NvencApiVersion) -> Self {
        // SAFETY: Plain C POD parameter struct; an all-zero value is a valid initial state.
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
    /// Struct version (`NVENCAPI_STRUCT_VERSION(2)`), set by `new`.
    pub version: u32,
    /// Input buffer width in pixels; left zero.
    pub width: u32,
    /// Input buffer height in pixels; left zero.
    pub height: u32,
    /// Memory heap selection; left zero.
    pub memory_heap: u32,
    /// Buffer format; left zero.
    pub buffer_fmt: u32,
    /// Reserved; left zero.
    pub reserved: u32,
    /// Output input-buffer handle.
    pub input_buffer: *mut c_void,
    /// Mapped system-memory pointer; left null.
    pub p_sys_mem_buffer: *mut c_void,
    /// Reserved padding; left zero.
    pub reserved1: [u32; 58],
    /// Reserved padding; left null.
    pub reserved2: [*mut c_void; 63],
}

impl NvEncCreateInputBuffer {
    pub fn new(api: NvencApiVersion) -> Self {
        // SAFETY: Plain C POD parameter struct; an all-zero value is a valid initial state.
        let mut params: Self = unsafe { std::mem::zeroed() };
        params.version = api.struct_version(2);
        params
    }
}

/// `NV_ENC_CREATE_BITSTREAM_BUFFER` (output buffer for `nvEncEncodePicture`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NvEncCreateBitstreamBuffer {
    /// Struct version (`NVENCAPI_STRUCT_VERSION(1)`), set by `new`.
    pub version: u32,
    /// Requested size in bytes; left zero (driver default).
    pub size: u32,
    /// Memory heap selection; left zero.
    pub memory_heap: u32,
    /// Reserved; left zero.
    pub reserved: u32,
    /// Output buffer handle used by `nvEncEncodePicture` and `nvEncLockBitstream`.
    pub bitstream_buffer: *mut c_void,
    /// Mapped bitstream pointer; not used (bitstream is locked per frame).
    pub bitstream_buffer_ptr: *mut c_void,
    /// Reserved padding; left zero.
    pub reserved1: [u32; 58],
    /// Reserved padding; left null.
    pub reserved2: [*mut c_void; 64],
}

impl NvEncCreateBitstreamBuffer {
    pub fn new(api: NvencApiVersion) -> Self {
        // SAFETY: Plain C POD parameter struct; an all-zero value is a valid initial state.
        let mut params: Self = unsafe { std::mem::zeroed() };
        params.version = api.struct_version(1);
        params
    }
}

/// `NV_ENC_LOCK_INPUT_BUFFER`
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NvEncLockInputBuffer {
    /// Struct version (`NVENCAPI_STRUCT_VERSION(1)`), set by `new`.
    pub version: u32,
    /// Packed bitfield (bit 0 `doNotWait`).
    pub flags: u32,
    /// Input buffer handle to lock.
    pub input_buffer: *mut c_void,
    /// Locked CPU data pointer filled by the driver.
    pub buffer_data_ptr: *mut c_void,
    /// Line pitch filled by the driver.
    pub pitch: u32,
    /// Reserved padding; left zero.
    pub reserved1: [u32; 251],
    /// Reserved padding; left null.
    pub reserved2: [*mut c_void; 64],
}

impl NvEncLockInputBuffer {
    pub fn new(api: NvencApiVersion) -> Self {
        // SAFETY: Plain C POD parameter struct; an all-zero value is a valid initial state.
        let mut params: Self = unsafe { std::mem::zeroed() };
        params.version = api.struct_version(1);
        params
    }
}

/// Signature of `nvEncOpenEncodeSession`.
pub type PfnNvEncOpenEncodeSession =
    unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> u32;
/// Signature of `nvEncGetEncodeGUIDCount`.
pub type PfnNvEncGetEncodeGuidCount = unsafe extern "system" fn(*mut c_void, *mut u32) -> u32;
/// Signature of `nvEncGetEncodeGUIDs`.
pub type PfnNvEncGetEncodeGuids =
    unsafe extern "system" fn(*mut c_void, *mut NvEncGuid, u32, *mut u32) -> u32;
/// Signature of `nvEncGetInputFormatCount`.
pub type PfnNvEncGetInputFormatCount =
    unsafe extern "system" fn(*mut c_void, NvEncGuid, *mut u32) -> u32;
/// Signature of `nvEncGetInputFormats`.
pub type PfnNvEncGetInputFormats =
    unsafe extern "system" fn(*mut c_void, NvEncGuid, *mut u32, u32, *mut u32) -> u32;
/// Signature of `nvEncCreateInputBuffer`.
pub type PfnNvEncCreateInputBuffer =
    unsafe extern "system" fn(*mut c_void, *mut NvEncCreateInputBuffer) -> u32;
/// Signature of `nvEncCreateBitstreamBuffer`.
pub type PfnNvEncCreateBitstreamBuffer =
    unsafe extern "system" fn(*mut c_void, *mut NvEncCreateBitstreamBuffer) -> u32;
/// Signature of buffer destructors (`nvEncDestroyInputBuffer` / `nvEncDestroyBitstreamBuffer`).
pub type PfnNvEncDestroyBuffer = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
/// Signature of `nvEncLockInputBuffer`.
pub type PfnNvEncLockInputBuffer =
    unsafe extern "system" fn(*mut c_void, *mut NvEncLockInputBuffer) -> u32;
/// Signature of `nvEncOpenEncodeSessionEx`.
pub type PfnNvEncOpenEncodeSessionEx =
    unsafe extern "system" fn(*mut NvEncOpenEncodeSessionExParams, *mut *mut c_void) -> u32;
/// Signature of `nvEncGetEncodeCaps`.
pub type PfnNvEncGetEncodeCaps =
    unsafe extern "system" fn(*mut c_void, NvEncGuid, *mut NvEncCapsParam, *mut i32) -> u32;
/// Signature of `nvEncGetEncodePresetCount`.
pub type PfnNvEncGetEncodePresetCount =
    unsafe extern "system" fn(*mut c_void, NvEncGuid, *mut u32) -> u32;
/// Signature of `nvEncGetEncodePresetGuids`.
pub type PfnNvEncGetEncodePresetGuids =
    unsafe extern "system" fn(*mut c_void, NvEncGuid, *mut NvEncGuid, u32, *mut u32) -> u32;
/// Signature of `nvEncGetEncodePresetConfigEx`.
pub type PfnNvEncGetEncodePresetConfigEx = unsafe extern "system" fn(
    *mut c_void,
    NvEncGuid,
    NvEncGuid,
    u32,
    *mut NvEncPresetConfig,
) -> u32;
/// Signature of `nvEncInitializeEncoder`.
pub type PfnNvEncInitializeEncoder =
    unsafe extern "system" fn(*mut c_void, *mut NvEncInitializeParams) -> u32;
/// Signature of `nvEncRegisterResource`.
pub type PfnNvEncRegisterResource =
    unsafe extern "system" fn(*mut c_void, *mut NvEncRegisterResource) -> u32;
/// Signature of `nvEncUnregisterResource`.
pub type PfnNvEncUnregisterResource = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
/// Signature of `nvEncMapInputResource`.
pub type PfnNvEncMapInputResource =
    unsafe extern "system" fn(*mut c_void, *mut NvEncMapInputResource) -> u32;
/// Signature of `nvEncUnmapInputResource`.
pub type PfnNvEncUnmapInputResource = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
/// Signature of `nvEncEncodePicture`.
pub type PfnNvEncEncodePicture = unsafe extern "system" fn(*mut c_void, *mut NvEncPicParams) -> u32;
/// Signature of `nvEncLockBitstream`.
pub type PfnNvEncLockBitstream =
    unsafe extern "system" fn(*mut c_void, *mut NvEncLockBitstream) -> u32;
/// Signature of `nvEncUnlockBitstream`.
pub type PfnNvEncUnlockBitstream = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
/// Signature of `nvEncInvalidateRefFrames` (takes the frame timestamp in microseconds).
pub type PfnNvEncInvalidateRefFrames = unsafe extern "system" fn(*mut c_void, u64) -> u32;
/// Signature of `nvEncReconfigureEncoder` for live in-place rate-control reconfiguration.
pub type PfnNvEncReconfigureEncoder =
    unsafe extern "system" fn(*mut c_void, *mut NvEncReconfigureParams) -> u32;
/// Signature of `nvEncDestroyEncoder`.
pub type PfnNvEncDestroyEncoder = unsafe extern "system" fn(*mut c_void) -> u32;
/// Signature of `nvEncGetLastErrorString` (returns a NUL-terminated message).
pub type PfnNvEncGetLastErrorString = unsafe extern "system" fn(*mut c_void) -> *const c_char;

/// `NV_ENCODE_API_FUNCTION_LIST` in SDK entry order.
#[repr(C)]
pub struct NvEncodeApiFunctionList {
    /// Struct version (`NVENCAPI_STRUCT_VERSION(2)`), set by `new`.
    pub version: u32,
    /// Reserved; left zero.
    pub reserved: u32,
    /// `nvEncopenEncodeSession` entry point; `None` when the driver does not export it.
    pub nv_enc_open_encode_session: Option<PfnNvEncOpenEncodeSession>,
    /// `nvEncGetEncodeGUIDCount` entry point; `None` when the driver does not export it.
    pub nv_enc_get_encode_guid_count: Option<PfnNvEncGetEncodeGuidCount>,
    /// Unused table slot for `nvEncGetEncodeProfileGUIDCount`; kept for layout.
    pub nv_enc_get_encode_profile_guid_count: *mut c_void,
    /// Unused table slot for `nvEncGetEncodeProfileGUIDs`; kept for layout.
    pub nv_enc_get_encode_profile_guids: *mut c_void,
    /// `nvEncGetEncodeGUIDs` entry point; `None` when the driver does not export it.
    pub nv_enc_get_encode_guids: Option<PfnNvEncGetEncodeGuids>,
    /// `nvEncGetInputFormatCount` entry point; `None` when the driver does not export it.
    pub nv_enc_get_input_format_count: Option<PfnNvEncGetInputFormatCount>,
    /// `nvEncGetInputFormats` entry point; `None` when the driver does not export it.
    pub nv_enc_get_input_formats: Option<PfnNvEncGetInputFormats>,
    /// `nvEncgetEncodeCaps` entry point; `None` when the driver does not export it.
    pub nv_enc_get_encode_caps: Option<PfnNvEncGetEncodeCaps>,
    /// `nvEncGetEncodePresetCount` entry point; `None` when the driver does not export it.
    pub nv_enc_get_encode_preset_count: Option<PfnNvEncGetEncodePresetCount>,
    /// `nvEncGetEncodePresetGuids` entry point; `None` when the driver does not export it.
    pub nv_enc_get_encode_preset_guids: Option<PfnNvEncGetEncodePresetGuids>,
    /// Unused table slot for `nvEncgetEncodePresetConfig`; kept for layout.
    pub nv_enc_get_encode_preset_config: *mut c_void,
    /// `nvEncinitializeEncoder` entry point; `None` when the driver does not export it.
    pub nv_enc_initialize_encoder: Option<PfnNvEncInitializeEncoder>,
    /// `nvEnccreateInputBuffer` entry point; `None` when the driver does not export it.
    pub nv_enc_create_input_buffer: Option<PfnNvEncCreateInputBuffer>,
    /// `nvEncdestroyInputBuffer` entry point; `None` when the driver does not export it.
    pub nv_enc_destroy_input_buffer: Option<PfnNvEncDestroyBuffer>,
    /// `nvEnccreateBitstreamBuffer` entry point; `None` when the driver does not export it.
    pub nv_enc_create_bitstream_buffer: Option<PfnNvEncCreateBitstreamBuffer>,
    /// `nvEncdestroyBitstreamBuffer` entry point; `None` when the driver does not export it.
    pub nv_enc_destroy_bitstream_buffer: Option<PfnNvEncDestroyBuffer>,
    /// `nvEncencodePicture` entry point; `None` when the driver does not export it.
    pub nv_enc_encode_picture: Option<PfnNvEncEncodePicture>,
    /// `nvEnclockBitstream` entry point; `None` when the driver does not export it.
    pub nv_enc_lock_bitstream: Option<PfnNvEncLockBitstream>,
    /// `nvEncunlockBitstream` entry point; `None` when the driver does not export it.
    pub nv_enc_unlock_bitstream: Option<PfnNvEncUnlockBitstream>,
    /// `nvEnclockInputBuffer` entry point; `None` when the driver does not export it.
    pub nv_enc_lock_input_buffer: Option<PfnNvEncLockInputBuffer>,
    /// `nvEncunlockInputBuffer` entry point; `None` when the driver does not export it.
    pub nv_enc_unlock_input_buffer: Option<PfnNvEncDestroyBuffer>,
    /// Unused table slot for `nvEncgetEncodeStats`; kept for layout.
    pub nv_enc_get_encode_stats: *mut c_void,
    /// Unused table slot for `nvEncgetSequenceParams`; kept for layout.
    pub nv_enc_get_sequence_params: *mut c_void,
    /// Unused table slot for `nvEncregisterAsyncEvent`; kept for layout.
    pub nv_enc_register_async_event: *mut c_void,
    /// Unused table slot for `nvEncunregisterAsyncEvent`; kept for layout.
    pub nv_enc_unregister_async_event: *mut c_void,
    /// `nvEncmapInputResource` entry point; `None` when the driver does not export it.
    pub nv_enc_map_input_resource: Option<PfnNvEncMapInputResource>,
    /// `nvEncunmapInputResource` entry point; `None` when the driver does not export it.
    pub nv_enc_unmap_input_resource: Option<PfnNvEncUnmapInputResource>,
    /// `nvEncdestroyEncoder` entry point; `None` when the driver does not export it.
    pub nv_enc_destroy_encoder: Option<PfnNvEncDestroyEncoder>,
    /// `nvEncinvalidateRefFrames` entry point; `None` when the driver does not export it.
    pub nv_enc_invalidate_ref_frames: Option<PfnNvEncInvalidateRefFrames>,
    /// `nvEncopenEncodeSessionEx` entry point; `None` when the driver does not export it.
    pub nv_enc_open_encode_session_ex: Option<PfnNvEncOpenEncodeSessionEx>,
    /// `nvEncregisterResource` entry point; `None` when the driver does not export it.
    pub nv_enc_register_resource: Option<PfnNvEncRegisterResource>,
    /// `nvEncunregisterResource` entry point; `None` when the driver does not export it.
    pub nv_enc_unregister_resource: Option<PfnNvEncUnregisterResource>,
    /// `nvEncReconfigureEncoder` entry point for live bitrate/FPS reconfiguration; `None` when
    /// the driver does not export it.
    pub nv_enc_reconfigure_encoder: Option<PfnNvEncReconfigureEncoder>,
    /// Reserved slot; left null.
    pub reserved1: *mut c_void,
    /// Unused table slot for `nvEnccreateMvBuffer`; kept for layout.
    pub nv_enc_create_mv_buffer: *mut c_void,
    /// Unused table slot for `nvEncdestroyMvBuffer`; kept for layout.
    pub nv_enc_destroy_mv_buffer: *mut c_void,
    /// Unused table slot for `nvEncrunMotionEstimationOnly`; kept for layout.
    pub nv_enc_run_motion_estimation_only: *mut c_void,
    /// `nvEncgetLastErrorString` entry point; `None` when the driver does not export it.
    pub nv_enc_get_last_error_string: Option<PfnNvEncGetLastErrorString>,
    /// Unused table slot for `nvEncsetIoCudaStreams`; kept for layout.
    pub nv_enc_set_io_cuda_streams: *mut c_void,
    /// `nvEncgetEncodePresetConfigEx` entry point; `None` when the driver does not export it.
    pub nv_enc_get_encode_preset_config_ex: Option<PfnNvEncGetEncodePresetConfigEx>,
    /// Unused table slot for `nvEncgetSequenceParamEx`; kept for layout.
    pub nv_enc_get_sequence_param_ex: *mut c_void,
    /// Unused table slot for `nvEncrestoreEncoderState`; kept for layout.
    pub nv_enc_restore_encoder_state: *mut c_void,
    /// Unused table slot for `nvEnclookaheadPicture`; kept for layout.
    pub nv_enc_lookahead_picture: *mut c_void,
    /// Reserved table tail; left null.
    pub reserved2: [*mut c_void; 275],
}

impl NvEncodeApiFunctionList {
    /// Creates a zeroed function table with its `version` set for `api`.
    pub fn new(api: NvencApiVersion) -> Self {
        // SAFETY: Plain C POD parameter struct; an all-zero value is a valid initial state.
        let mut list: Self = unsafe { std::mem::zeroed() };
        list.version = api.struct_version(2);
        list
    }
}

/// Signature of `NvEncodeAPICreateInstance`, the exported table initializer.
pub type PfnNvEncodeApiCreateInstance =
    unsafe extern "system" fn(*mut NvEncodeApiFunctionList) -> u32;

/// Dynamically loaded `nvEncodeAPI64.dll` handle and resolved NVENC function table.
pub struct NvencDynamicLibrary {
    _library: Library,
    /// Function table filled by `NvEncodeAPICreateInstance`.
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
            // SAFETY: Loading a shared library has no preconditions beyond the platform loader.
            unsafe { Library::new(lib_name) }.map_err(|e| format!("{lib_name}: {e}"))?;
        let mut fns = NvEncodeApiFunctionList::new(api);
        // SAFETY: `library` stays loaded and `fns` carries the version word the driver expects.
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

/// Compile-time layout assertions measured with a C probe against nvEncodeAPI.h
/// (SDK 13.1, x86_64 Windows).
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

    assert!(size_of::<NvEncReconfigureParams>() == 1816);
    assert!(offset_of!(NvEncReconfigureParams, version) == 0);
    assert!(offset_of!(NvEncReconfigureParams, re_init_encode_params) == 8);
    assert!(offset_of!(NvEncReconfigureParams, flags) == 1808);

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
