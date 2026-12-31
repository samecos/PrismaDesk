//! Hardware NVENC and synthetic encoder backends for the host video pipeline.
//!
//! `NvencHardwareEncoder` feeds captured D3D11 textures to NVIDIA NVENC loaded dynamically through
//! `nvenc_api`: native HEVC/AV1 4:4:4 (including hardware lossless) when the driver supports it,
//! or Dual-NV12 where a D3D11 compute shader splits each 2x2 chroma block into two NV12
//! substreams (`substream_id` 0/1) encoded by two independent NVENC sessions. NVENC and the 2x2
//! split require even dimensions, so odd-sized capture surfaces are cropped or shader-clamped to
//! the configured even encoder size.
//!
//! `NvencSessionConfig::negotiate` chooses codec, chroma pipeline, preset and latency settings
//! from host GPU capabilities (`GpuCapabilityProfile`, optionally confirmed by
//! `probe_nvenc_driver_caps`) and client decoder capabilities (`ClientCodecCaps`).
//! `create_best_encoder_checked` is the production entry point used by `host-win`; it returns a
//! concrete error when no D3D11 device or NVENC session is available and only returns
//! `SyntheticVideoEncoder` (deterministic non-decodable test bitstreams) when the caller
//! explicitly opts into test mode. `create_best_encoder` likewise never fabricates synthetic
//! payloads for production callers.
//!
//! Each screen or window is one `track_id` with its own encoder. The encoder is `Send` but not
//! `Sync`: every call takes `&mut self` and must run on the thread that owns the track's
//! capture/encode loop, which is also the only thread that touches the NVENC handles and the
//! D3D11 textures registered with them. Frame ids are 1-based and contiguous per encoder track;
//! NVENC receives them as 0-based `frame_idx` values.
//!
//! Dual-NV12 and the crop texture are Windows-only (`#[cfg(windows)]`); on other platforms the
//! NVENC backend rejects Dual-NV12 configurations and callers must select a decodable fallback or
//! report the encoder failure.

use std::ffi::c_void;
use std::time::Instant;

use bytes::Bytes;
use std::collections::VecDeque;
use prismadesk_proto::{
    Chroma420Caps, ChromaFormat, ColorBitDepth, EncodeQualityMode, VideoCodec, VideoTrackConfig,
};
use thiserror::Error;
use tracing::{debug, error, info, warn};

use crate::capture_dxgi_wgc::{CapturedFrame, CapturedPixelSource};
use crate::nvenc_api::*;

mod first_frame_fallback;

// ============================================================================
// GPU Capability Profile & Blackwell RTX 5070 Ti Negotiation
// ============================================================================

#[derive(Debug, Error)]
/// Errors returned while creating, configuring or driving an encoder backend.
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
    #[error("terminal encoder failure; no further automatic rebuild is allowed: {reason}")]
    TerminalEncoder {
        /// Why the bounded compatibility path became terminal.
        reason: String,
    },
}

impl EncoderError {
    /// Returns true when retrying the same track cannot produce a decodable frame.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::TerminalEncoder { .. })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// GPU vendor classified from the DXGI adapter description.
pub enum GpuVendor {
    /// NVIDIA adapter; candidate for the NVENC hardware path.
    Nvidia,
    /// Intel adapter; only Arc is marked as supporting 4:4:4 and AV1 4:2:0.
    Intel,
    /// AMD adapter; relies on Dual-NV12 for 4:4:4 output.
    Amd,
    /// Unrecognized or software adapter; no hardware capabilities.
    Software,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// NVIDIA GPU generation used to derive native codec/chroma capabilities from the adapter name.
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
/// Encoding capabilities associated with a host GPU, initially inferred from the adapter name.
pub struct GpuCapabilityProfile {
    /// DXGI adapter description this profile was derived from.
    pub adapter_name: String,
    /// Vendor inferred from the adapter name.
    pub vendor: GpuVendor,
    /// NVIDIA generation for NVIDIA adapters, `None` for other vendors.
    pub nvidia_arch: Option<NvidiaArchitecture>,
    /// Whether HEVC 4:4:4 encoding is considered available.
    pub supports_hevc_444: bool,
    /// Whether HEVC lossless (`constQP = 0`) is considered available.
    pub supports_hevc_lossless: bool,
    /// Whether native AV1 4:4:4 encoding is considered available.
    pub supports_av1_444: bool,
    /// Whether the NVENC driver confirmed HEVC 4:2:0 encoding support.
    pub supports_hevc_420: bool,
    /// Whether the NVENC driver confirmed AV1 4:2:0 encoding support.
    pub supports_av1_420: bool,
    /// Whether 10-bit HDR input is considered available.
    pub supports_10bit_hdr: bool,
}

impl GpuCapabilityProfile {
    /// Classifies host GPU encoding capabilities from the DXGI adapter name string.
    ///
    /// This is a name-based heuristic (model numbers and vendor keywords) for 4:4:4/lossless/HDR
    /// guesses; production callers must replace these guesses with `probe_nvenc_driver_caps` and
    /// `apply_driver_caps`. The probe always returns `Some`: when the driver probe cannot run it
    /// returns all-false capabilities, which clears every name-inferred enhanced bit. The 4:2:0
    /// codec bits (`supports_hevc_420` and `supports_av1_420`) are never inferred from the
    /// adapter name: they stay false until the driver probe confirms them.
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
                supports_hevc_420: false,
                supports_av1_420: false,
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
                supports_hevc_420: false,
                supports_av1_420: false,
                supports_10bit_hdr: true,
            };
        }

        if lower.contains("amd") || lower.contains("radeon") {
            return Self {
                adapter_name: name.to_string(),
                vendor: GpuVendor::Amd,
                nvidia_arch: None,
                supports_hevc_444: false, // AMD AMF relies on PrismaDesk Dual-NV12 for crisp 4:4:4!
                supports_hevc_lossless: false,
                supports_av1_444: false,
                supports_hevc_420: false,
                supports_av1_420: false,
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
            supports_hevc_420: false,
            supports_av1_420: false,
            supports_10bit_hdr: false,
        }
    }

    /// Reference profile for the user's primary RTX 5070 Ti Blackwell workstation GPU.
    ///
    /// Models a workstation whose NVENC driver reported its capabilities through
    /// `probe_nvenc_driver_caps`: the 4:2:0 codec bits come from confirmed driver support,
    /// not from the adapter name.
    pub fn rtx_5070_ti() -> Self {
        let mut profile = Self::detect_from_adapter_name("NVIDIA GeForce RTX 5070 Ti");
        profile.apply_driver_caps(&NvencDriverCaps {
            hevc_444: true,
            hevc_lossless: true,
            hevc_10bit: true,
            av1_444: true,
            hevc_420: true,
            av1_420: true,
        });
        profile
    }

    /// Replaces the adapter-name capability flags with what the installed NVENC driver reports.
    ///
    /// Updates the HEVC 4:4:4/lossless, AV1 4:4:4, the confirmed HEVC/AV1 4:2:0 codec bits and
    /// 10-bit HDR. Adapter names never establish 4:2:0 support. Applying `NvencDriverCaps::default()`
    /// (the probe's conservative result when the driver probe fails) clears every unconfirmed
    /// enhanced capability inferred from the adapter name.
    pub fn apply_driver_caps(&mut self, caps: &NvencDriverCaps) {
        self.supports_hevc_444 = caps.hevc_444;
        self.supports_hevc_lossless = caps.hevc_lossless;
        self.supports_av1_444 = caps.av1_444;
        self.supports_hevc_420 = caps.hevc_420;
        self.supports_av1_420 = caps.av1_420;
        self.supports_10bit_hdr = caps.hevc_10bit;
    }
}

/// Capabilities reported by the installed NVENC driver for the host adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NvencDriverCaps {
    /// Driver reports HEVC 4:4:4 encoding support.
    pub hevc_444: bool,
    /// Driver reports HEVC lossless encoding support.
    pub hevc_lossless: bool,
    /// Driver reports HEVC 10-bit encoding support.
    pub hevc_10bit: bool,
    /// Driver reports AV1 4:4:4 encoding support.
    pub av1_444: bool,
    /// Driver reports HEVC 4:2:0 encoding support.
    pub hevc_420: bool,
    /// Driver reports AV1 4:2:0 encoding support.
    pub av1_420: bool,
}

/// Minimum even dimensions used for the one-shot 4:2:0 initialization probe.
const NVENC_420_PROBE_WIDTH: u32 = 256;
/// Minimum height for the one-shot 4:2:0 initialization probe (see `NVENC_420_PROBE_WIDTH`).
const NVENC_420_PROBE_HEIGHT: u32 = 256;
/// Probe frame rate advertised in `NV_ENC_INITIALIZE_PARAMS`.
const NVENC_420_PROBE_FPS: u32 = 30;
/// Low bitrate advertised in `NV_ENC_INITIALIZE_PARAMS` for the throwaway probe session.
const NVENC_420_PROBE_BITRATE_BPS: u32 = 4_000_000;
/// Upper bound on entries returned by NVENC GUID / input-format / preset enumeration queries.
const NVENC_420_PROBE_MAX_ENTRIES: u32 = 64;
/// Input buffer formats the production 4:2:0 paths register with NVENC, and therefore the
/// formats the 4:2:0 capability probe must find in `nvEncGetInputFormats`.
///
/// Single-stream 4:2:0 (and native 4:4:4) sessions register the captured BGRA surface as
/// `Argb`; Dual-NV12 substreams register the compute shader's `Nv12` textures. Both paths
/// consume the same `hevc_420`/`av1_420` capability bits, so both formats are required before
/// a codec's 4:2:0 capability can be confirmed. `NV_ENC_INITIALIZE_PARAMS::bufferFormat` is
/// documented as "Used only when DX12 interface type is used", so it cannot stand in for this
/// D3D11 input-format check.
const NVENC_420_PROBE_REQUIRED_INPUT_FORMATS: [NvEncBufferFormat; 2] =
    [NvEncBufferFormat::Argb, NvEncBufferFormat::Nv12];

/// Why a codec failed the direct capability/4:2:0 probe; every variant maps to `false`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Nvenc420ProbeFailure {
    /// A required NVENC entry point is missing from the loaded function table.
    MissingApi(&'static str),
    /// `nvEncGetEncodeGUIDCount` or `nvEncGetEncodeGUIDs` returned a non-success status.
    CodecGuidQueryFailed(u32),
    /// The driver did not enumerate the target codec GUID.
    CodecGuidMissing,
    /// `nvEncGetEncodePresetCount` or `nvEncGetEncodePresetGuids` returned a non-success status.
    PresetGuidQueryFailed(u32),
    /// The driver did not enumerate the preset GUID required for this probe.
    PresetUnsupported(NvEncGuid),
    /// `nvEncGetInputFormatCount` or `nvEncGetInputFormats` returned a non-success status.
    InputFormatQueryFailed(u32),
    /// The target codec does not accept an input format the production path registers.
    InputFormatUnsupported(NvEncBufferFormat),
    /// The throwaway initialization session could not be opened on the D3D11 device.
    SessionOpenFailed,
    /// `nvEncGetEncodePresetConfigEx` failed for the probe codec.
    PresetConfigFailed(u32),
    /// `nvEncInitializeEncoder` failed for the Main-profile probe configuration.
    InitializeFailed(u32),
    /// The probe was called for a codec other than HEVC or AV1 4:2:0.
    UnsupportedCodec,
}

/// Pure decision logic for one codec's direct 4:2:0 probe.
///
/// The injected closures provide the session evidence in the order the NVENC programming guide
/// requires: enumerate and match the codec GUID first, enumerate the codec's preset GUIDs and
/// confirm the `P1` preset the probe initializes with, enumerate the input buffer formats and
/// confirm every format the production 4:2:0 paths register (`Argb` for single-stream, `Nv12`
/// for Dual-NV12 substreams), and only then run the one-shot Main-profile initialization. A
/// failed or missing prerequisite stops the remaining steps, so a codec that was not enumerated
/// receives neither a preset/input-format query nor an initialization call.
fn confirm_420_codec_probe<FG, FP, FF, FI>(
    codec_guid: NvEncGuid,
    main_profile_guid: NvEncGuid,
    list_encode_guids: FG,
    list_preset_guids: FP,
    list_input_formats: FF,
    initialize_main_profile: FI,
) -> Result<(), Nvenc420ProbeFailure>
where
    FG: FnOnce() -> Result<Vec<NvEncGuid>, Nvenc420ProbeFailure>,
    FP: FnOnce(NvEncGuid) -> Result<Vec<NvEncGuid>, Nvenc420ProbeFailure>,
    FF: FnOnce(NvEncGuid) -> Result<Vec<u32>, Nvenc420ProbeFailure>,
    FI: FnOnce(NvEncGuid, NvEncGuid) -> Result<(), Nvenc420ProbeFailure>,
{
    let encode_guids = list_encode_guids()?;
    if !encode_guids.contains(&codec_guid) {
        return Err(Nvenc420ProbeFailure::CodecGuidMissing);
    }
    let preset_guids = list_preset_guids(codec_guid)?;
    if !preset_guids.contains(&NV_ENC_PRESET_P1_GUID) {
        return Err(Nvenc420ProbeFailure::PresetUnsupported(
            NV_ENC_PRESET_P1_GUID,
        ));
    }
    let input_formats = list_input_formats(codec_guid)?;
    for format in NVENC_420_PROBE_REQUIRED_INPUT_FORMATS {
        if !input_formats.contains(&(format as u32)) {
            return Err(Nvenc420ProbeFailure::InputFormatUnsupported(format));
        }
    }
    initialize_main_profile(codec_guid, main_profile_guid)
}

/// Enumerates the codec GUIDs accepted by the driver session; failures are returned, not hidden.
fn query_nvenc_encode_guids(
    lib: &NvencDynamicLibrary,
    handle: *mut c_void,
) -> Result<Vec<NvEncGuid>, Nvenc420ProbeFailure> {
    let count_fn = lib
        .fns
        .nv_enc_get_encode_guid_count
        .ok_or(Nvenc420ProbeFailure::MissingApi("nvEncGetEncodeGUIDCount"))?;
    let list_fn = lib
        .fns
        .nv_enc_get_encode_guids
        .ok_or(Nvenc420ProbeFailure::MissingApi("nvEncGetEncodeGUIDs"))?;
    let mut count = 0u32;
    // SAFETY: `handle` is a live NVENC session and `count` is a valid out pointer.
    let status = unsafe { count_fn(handle, &mut count) };
    if status != NvEncStatus::Success as u32 {
        return Err(Nvenc420ProbeFailure::CodecGuidQueryFailed(status));
    }
    let capacity = count.min(NVENC_420_PROBE_MAX_ENTRIES);
    if capacity == 0 {
        return Ok(Vec::new());
    }
    let mut guids = vec![NvEncGuid::default(); capacity as usize];
    let mut written = 0u32;
    // SAFETY: `guids` provides `capacity` entries and `written` is a valid out pointer.
    let status = unsafe { list_fn(handle, guids.as_mut_ptr(), capacity, &mut written) };
    if status != NvEncStatus::Success as u32 {
        return Err(Nvenc420ProbeFailure::CodecGuidQueryFailed(status));
    }
    guids.truncate(written.min(capacity) as usize);
    Ok(guids)
}

/// Enumerates the input buffer formats accepted by `codec_guid`; failures are returned.
fn query_nvenc_input_formats(
    lib: &NvencDynamicLibrary,
    handle: *mut c_void,
    codec_guid: NvEncGuid,
) -> Result<Vec<u32>, Nvenc420ProbeFailure> {
    let count_fn = lib
        .fns
        .nv_enc_get_input_format_count
        .ok_or(Nvenc420ProbeFailure::MissingApi("nvEncGetInputFormatCount"))?;
    let list_fn = lib
        .fns
        .nv_enc_get_input_formats
        .ok_or(Nvenc420ProbeFailure::MissingApi("nvEncGetInputFormats"))?;
    let mut count = 0u32;
    // SAFETY: `handle` is a live NVENC session and `count` is a valid out pointer.
    let status = unsafe { count_fn(handle, codec_guid, &mut count) };
    if status != NvEncStatus::Success as u32 {
        return Err(Nvenc420ProbeFailure::InputFormatQueryFailed(status));
    }
    let capacity = count.min(NVENC_420_PROBE_MAX_ENTRIES);
    if capacity == 0 {
        return Ok(Vec::new());
    }
    let mut formats = vec![0u32; capacity as usize];
    let mut written = 0u32;
    // SAFETY: `formats` provides `capacity` u32 entries matching `NV_ENC_BUFFER_FORMAT`, and
    // `written` is a valid out pointer.
    let status = unsafe {
        list_fn(
            handle,
            codec_guid,
            formats.as_mut_ptr(),
            capacity,
            &mut written,
        )
    };
    if status != NvEncStatus::Success as u32 {
        return Err(Nvenc420ProbeFailure::InputFormatQueryFailed(status));
    }
    formats.truncate(written.min(capacity) as usize);
    Ok(formats)
}

/// Enumerates the preset GUIDs the driver supports for `codec_guid`; failures are returned.
fn query_nvenc_preset_guids(
    lib: &NvencDynamicLibrary,
    handle: *mut c_void,
    codec_guid: NvEncGuid,
) -> Result<Vec<NvEncGuid>, Nvenc420ProbeFailure> {
    let count_fn =
        lib.fns
            .nv_enc_get_encode_preset_count
            .ok_or(Nvenc420ProbeFailure::MissingApi(
                "nvEncGetEncodePresetCount",
            ))?;
    let list_fn =
        lib.fns
            .nv_enc_get_encode_preset_guids
            .ok_or(Nvenc420ProbeFailure::MissingApi(
                "nvEncGetEncodePresetGuids",
            ))?;
    let mut count = 0u32;
    // SAFETY: `handle` is a live NVENC session and `count` is a valid out pointer.
    let status = unsafe { count_fn(handle, codec_guid, &mut count) };
    if status != NvEncStatus::Success as u32 {
        return Err(Nvenc420ProbeFailure::PresetGuidQueryFailed(status));
    }
    let capacity = count.min(NVENC_420_PROBE_MAX_ENTRIES);
    if capacity == 0 {
        return Ok(Vec::new());
    }
    let mut guids = vec![NvEncGuid::default(); capacity as usize];
    let mut written = 0u32;
    // SAFETY: `guids` provides `capacity` entries, `written` is a valid out pointer, and
    // `codec_guid` is the codec whose supported preset GUIDs are enumerated.
    let status = unsafe {
        list_fn(
            handle,
            codec_guid,
            guids.as_mut_ptr(),
            capacity,
            &mut written,
        )
    };
    if status != NvEncStatus::Success as u32 {
        return Err(Nvenc420ProbeFailure::PresetGuidQueryFailed(status));
    }
    guids.truncate(written.min(capacity) as usize);
    Ok(guids)
}

/// Runs a real `nvEncInitializeEncoder` probe in a throwaway session for a codec whose GUID,
/// `P1` preset and required input formats were already confirmed on the shared query session,
/// then destroys the throwaway session.
///
/// The throwaway session initializes at minimal legal dimensions on the D3D11 device.
/// `NV_ENC_INITIALIZE_PARAMS::bufferFormat` is documented as "Used only when DX12 interface type
/// is used"; on D3D11 it neither registers nor validates the input texture, so it only carries
/// the single-stream production input format (`Argb`) and is not an input-registration test.
/// Confirming the first real D3D11 registration and encode is left to the production frame path.
fn initialize_nvenc_420_probe(
    lib: &NvencDynamicLibrary,
    api: NvencApiVersion,
    d3d11_device_ptr: *mut c_void,
    codec: VideoCodec,
    codec_guid: NvEncGuid,
    main_profile_guid: NvEncGuid,
) -> Result<(), Nvenc420ProbeFailure> {
    let preset_fn =
        lib.fns
            .nv_enc_get_encode_preset_config_ex
            .ok_or(Nvenc420ProbeFailure::MissingApi(
                "nvEncGetEncodePresetConfigEx",
            ))?;
    let initialize_fn = lib
        .fns
        .nv_enc_initialize_encoder
        .ok_or(Nvenc420ProbeFailure::MissingApi("nvEncInitializeEncoder"))?;
    let destroy_fn = lib
        .fns
        .nv_enc_destroy_encoder
        .ok_or(Nvenc420ProbeFailure::MissingApi("nvEncDestroyEncoder"))?;
    let handle = NvencHardwareEncoder::open_session(lib, api, d3d11_device_ptr)
        .map_err(|_| Nvenc420ProbeFailure::SessionOpenFailed)?;
    let result = (|| {
        let tuning_info = NvEncTuningInfo::UltraLowLatency as u32;
        let mut preset = NvEncPresetConfig::new(api);
        // The preset GUIDs were enumerated for this codec before P1 was confirmed; only a codec
        // that enumerated P1 reaches this throwaway preset-config query.
        // SAFETY: Calls an NVENC entry point with the live probe handle and valid stack pointers.
        let status = unsafe {
            preset_fn(
                handle,
                codec_guid,
                NV_ENC_PRESET_P1_GUID,
                tuning_info,
                &mut preset,
            )
        };
        if status != NvEncStatus::Success as u32 {
            return Err(Nvenc420ProbeFailure::PresetConfigFailed(status));
        }
        let mut cfg = preset.preset_cfg;
        cfg.profile_guid = main_profile_guid;
        cfg.frame_field_mode = NV_ENC_PARAMS_FRAME_FIELD_MODE_FRAME;
        cfg.frame_interval_p = 1;
        cfg.rc_params.version = api.struct_version(1);
        cfg.rc_params.rate_control_mode = NV_ENC_PARAMS_RC_CBR;
        cfg.rc_params.average_bit_rate = NVENC_420_PROBE_BITRATE_BPS;
        cfg.rc_params.max_bit_rate = NVENC_420_PROBE_BITRATE_BPS;
        cfg.rc_params.flags |= rc_flags::ZERO_REORDER_DELAY;
        match codec {
            VideoCodec::Hevc => {
                // SAFETY: `codec` selects the HEVC union member of the preset configuration.
                let hevc = unsafe { &mut cfg.encode_codec_config.hevc };
                hevc.flags = set_bits(hevc.flags, hevc_flags::CHROMA_FORMAT_IDC_SHIFT, 2, 1);
                hevc.flags &= !hevc_flags::ENABLE_INTRA_REFRESH;
                hevc.output_bit_depth = NV_ENC_BIT_DEPTH_8;
                hevc.input_bit_depth = NV_ENC_BIT_DEPTH_8;
            }
            VideoCodec::Av1 => {
                // SAFETY: `codec` selects the AV1 union member of the preset configuration.
                let av1 = unsafe { &mut cfg.encode_codec_config.av1 };
                av1.flags = set_bits(av1.flags, av1_flags::CHROMA_FORMAT_IDC_SHIFT, 2, 1);
                av1.flags &= !av1_flags::ENABLE_INTRA_REFRESH;
                av1.output_bit_depth = NV_ENC_BIT_DEPTH_8;
                av1.input_bit_depth = NV_ENC_BIT_DEPTH_8;
            }
            VideoCodec::H264 => return Err(Nvenc420ProbeFailure::UnsupportedCodec),
        }
        let mut init = NvEncInitializeParams::new(api);
        init.encode_guid = codec_guid;
        init.preset_guid = NV_ENC_PRESET_P1_GUID;
        init.encode_width = NVENC_420_PROBE_WIDTH;
        init.encode_height = NVENC_420_PROBE_HEIGHT;
        init.dar_width = NVENC_420_PROBE_WIDTH;
        init.dar_height = NVENC_420_PROBE_HEIGHT;
        init.frame_rate_num = NVENC_420_PROBE_FPS;
        init.frame_rate_den = 1;
        init.enable_encode_async = 0;
        init.enable_ptd = 1;
        init.encode_config = &mut cfg;
        init.max_encode_width = NVENC_420_PROBE_WIDTH;
        init.max_encode_height = NVENC_420_PROBE_HEIGHT;
        init.tuning_info = tuning_info;
        // Ignored for D3D11 (SDK: "Used only when DX12 interface type is used"); matches the
        // single-stream production initialization format. Input-format support is established
        // separately from the nvEncGetInputFormats evidence.
        init.buffer_format = NvEncBufferFormat::Argb as u32;
        // SAFETY: Calls an NVENC entry point with the live probe handle and a valid stack config.
        let status = unsafe { initialize_fn(handle, &mut init) };
        if status != NvEncStatus::Success as u32 {
            return Err(Nvenc420ProbeFailure::InitializeFailed(status));
        }
        Ok(())
    })();
    // SAFETY: `handle` is the live probe session created above; it is destroyed on every path.
    // The destroy status is intentionally ignored. If a driver refuses to destroy, a residual
    // session can remain and the "one probe session at a time" assumption does not hold.
    unsafe { destroy_fn(handle) };
    result
}

/// Shared-session evidence collected for one NVENC codec in SDK query order.
#[derive(Debug, Clone)]
struct NvencCodecEvidence {
    /// Preset GUIDs enumerated for the codec.
    preset_guids: Result<Vec<NvEncGuid>, Nvenc420ProbeFailure>,
    /// Input buffer formats enumerated for the codec.
    input_formats: Result<Vec<u32>, Nvenc420ProbeFailure>,
    /// `NV_ENC_CAPS_SUPPORT_YUV444_ENCODE` (false when not queried or the query failed).
    supports_yuv444: bool,
    /// `NV_ENC_CAPS_SUPPORT_LOSSLESS_ENCODE` (false when not queried or the query failed).
    supports_lossless: bool,
    /// `NV_ENC_CAPS_SUPPORT_10BIT_ENCODE` (false when not queried or the query failed).
    supports_10bit: bool,
}

impl NvencCodecEvidence {
    /// Evidence for a codec the driver did not enumerate: every capability stays unconfirmed.
    fn not_enumerated() -> Self {
        Self {
            preset_guids: Err(Nvenc420ProbeFailure::CodecGuidMissing),
            input_formats: Err(Nvenc420ProbeFailure::CodecGuidMissing),
            supports_yuv444: false,
            supports_lossless: false,
            supports_10bit: false,
        }
    }

    /// True when preset enumeration succeeded and lists `preset`.
    fn supports_preset(&self, preset: NvEncGuid) -> bool {
        matches!(&self.preset_guids, Ok(guids) if guids.contains(&preset))
    }

    /// True when input-format enumeration succeeded and lists `format`.
    fn supports_input_format(&self, format: NvEncBufferFormat) -> bool {
        matches!(&self.input_formats, Ok(formats) if formats.contains(&(format as u32)))
    }
}

/// Evidence gathered by the shared probe session for the codecs PrismaDesk probes.
struct NvencProbeEvidence {
    /// Codec GUIDs the driver enumerated (recorded once, before any per-codec query).
    encode_guids: Vec<NvEncGuid>,
    /// HEVC evidence; all-false when the driver did not enumerate the HEVC GUID.
    hevc: NvencCodecEvidence,
    /// AV1 evidence; all-false when the driver did not enumerate the AV1 GUID.
    av1: NvencCodecEvidence,
}

/// Runs the shared-session queries for one enumerated codec in NVENC programming guide order:
/// preset GUID enumeration (3.3.1) and `P1` tier confirmation, input-format enumeration (3.5),
/// then `nvEncGetEncodeCaps` queries (3.6). A failed or incomplete prerequisite stops the
/// remaining queries and leaves every affected capability `false`.
fn query_codec_evidence<FP, FF, FC>(
    codec_guid: NvEncGuid,
    mut list_preset_guids: FP,
    mut list_input_formats: FF,
    mut query_cap: FC,
) -> NvencCodecEvidence
where
    FP: FnMut() -> Result<Vec<NvEncGuid>, Nvenc420ProbeFailure>,
    FF: FnMut() -> Result<Vec<u32>, Nvenc420ProbeFailure>,
    FC: FnMut(u32) -> Option<i32>,
{
    let mut evidence = NvencCodecEvidence::not_enumerated();
    let preset_guids = match list_preset_guids() {
        Ok(guids) => guids,
        Err(failure) => {
            warn!(
                ?codec_guid,
                ?failure,
                "NVENC preset GUID enumeration failed; reporting this codec's capabilities unsupported"
            );
            evidence.preset_guids = Err(failure);
            return evidence;
        }
    };
    evidence.preset_guids = Ok(preset_guids);
    if !evidence.supports_preset(NV_ENC_PRESET_P1_GUID) {
        warn!(
            ?codec_guid,
            "NVENC driver did not enumerate the P1 preset for this codec; reporting its capabilities unsupported"
        );
        return evidence;
    }
    let input_formats = match list_input_formats() {
        Ok(formats) => formats,
        Err(failure) => {
            warn!(
                ?codec_guid,
                ?failure,
                "NVENC input-format enumeration failed; reporting this codec's capabilities unsupported"
            );
            evidence.input_formats = Err(failure);
            return evidence;
        }
    };
    evidence.input_formats = Ok(input_formats);
    evidence.supports_yuv444 = query_cap(NV_ENC_CAPS_SUPPORT_YUV444_ENCODE).unwrap_or(0) != 0;
    evidence.supports_lossless = query_cap(NV_ENC_CAPS_SUPPORT_LOSSLESS_ENCODE).unwrap_or(0) != 0;
    evidence.supports_10bit = query_cap(NV_ENC_CAPS_SUPPORT_10BIT_ENCODE).unwrap_or(0) != 0;
    evidence
}

/// Enumerates codec GUIDs once (SDK guide 3.2), then runs the per-codec queries only for the
/// codecs the driver enumerated. A codec GUID the driver did not enumerate never reaches a
/// preset, input-format or capability query. Returns `Err` only when the codec GUID list itself
/// cannot be enumerated.
fn collect_probe_evidence<FG, FP, FF, FC>(
    mut list_encode_guids: FG,
    mut list_preset_guids: FP,
    mut list_input_formats: FF,
    mut query_cap: FC,
) -> Result<NvencProbeEvidence, Nvenc420ProbeFailure>
where
    FG: FnMut() -> Result<Vec<NvEncGuid>, Nvenc420ProbeFailure>,
    FP: FnMut(NvEncGuid) -> Result<Vec<NvEncGuid>, Nvenc420ProbeFailure>,
    FF: FnMut(NvEncGuid) -> Result<Vec<u32>, Nvenc420ProbeFailure>,
    FC: FnMut(NvEncGuid, u32) -> Option<i32>,
{
    let encode_guids = list_encode_guids()?;
    let mut evidence = NvencProbeEvidence {
        encode_guids: encode_guids.clone(),
        hevc: NvencCodecEvidence::not_enumerated(),
        av1: NvencCodecEvidence::not_enumerated(),
    };
    for (codec_guid, slot) in [
        (NV_ENC_CODEC_HEVC_GUID, &mut evidence.hevc),
        (NV_ENC_CODEC_AV1_GUID, &mut evidence.av1),
    ] {
        if !encode_guids.contains(&codec_guid) {
            info!(
                ?codec_guid,
                "NVENC driver did not enumerate this codec; reporting its capabilities unsupported"
            );
            continue;
        }
        *slot = query_codec_evidence(
            codec_guid,
            || list_preset_guids(codec_guid),
            || list_input_formats(codec_guid),
            |cap| query_cap(codec_guid, cap),
        );
    }
    Ok(evidence)
}

/// Produces `true` only when a throwaway Main-profile initialization succeeds for a 4:2:0 codec,
/// after re-checking the enumerated codec GUID, `P1` preset and required production input formats.
fn probe_420_codec(
    codec: VideoCodec,
    codec_guid: NvEncGuid,
    main_profile_guid: NvEncGuid,
    encode_guids: &[NvEncGuid],
    evidence: &NvencCodecEvidence,
    initialize: impl FnOnce(NvEncGuid, NvEncGuid) -> Result<(), Nvenc420ProbeFailure>,
) -> bool {
    let result = confirm_420_codec_probe(
        codec_guid,
        main_profile_guid,
        || Ok(encode_guids.to_vec()),
        |_guid| evidence.preset_guids.clone(),
        |_guid| evidence.input_formats.clone(),
        initialize,
    );
    match result {
        Ok(()) => true,
        Err(failure) => {
            warn!(
                ?codec,
                ?failure,
                "NVENC 4:2:0 capability probe failed; reporting codec unsupported"
            );
            false
        }
    }
}

/// Derives the final capability flags from shared-session evidence and the per-codec 4:2:0
/// throwaway initialization results. Native 4:4:4, lossless and 10-bit bits require the preset
/// tiers and the `Argb` input format their single-stream sessions register; the 4:2:0 bits come
/// from `probe_420`, which additionally requires the `Nv12` Dual-NV12 input format and a
/// successful Main-profile initialization.
fn driver_caps_from_evidence(
    evidence: &NvencProbeEvidence,
    mut probe_420: impl FnMut(VideoCodec, NvEncGuid, NvEncGuid, &NvencCodecEvidence) -> bool,
) -> NvencDriverCaps {
    let hevc = &evidence.hevc;
    let av1 = &evidence.av1;
    let hevc_p1 = hevc.supports_preset(NV_ENC_PRESET_P1_GUID);
    let av1_p1 = av1.supports_preset(NV_ENC_PRESET_P1_GUID);
    let hevc_native_input = hevc.supports_input_format(NvEncBufferFormat::Argb);
    let av1_native_input = av1.supports_input_format(NvEncBufferFormat::Argb);
    NvencDriverCaps {
        // Native 4:4:4 profiles request both P1 (hardware lossless) and P2 (visual lossless);
        // single-stream sessions register the capture surface as Argb.
        hevc_444: hevc_p1
            && hevc.supports_preset(NV_ENC_PRESET_P2_GUID)
            && hevc_native_input
            && hevc.supports_yuv444,
        hevc_lossless: hevc_p1 && hevc_native_input && hevc.supports_lossless,
        hevc_10bit: hevc_p1 && hevc_native_input && hevc.supports_10bit,
        av1_444: av1_p1
            && av1.supports_preset(NV_ENC_PRESET_P2_GUID)
            && av1_native_input
            && av1.supports_yuv444,
        hevc_420: probe_420(
            VideoCodec::Hevc,
            NV_ENC_CODEC_HEVC_GUID,
            NV_ENC_HEVC_PROFILE_MAIN_GUID,
            hevc,
        ),
        av1_420: probe_420(
            VideoCodec::Av1,
            NV_ENC_CODEC_AV1_GUID,
            NV_ENC_AV1_PROFILE_MAIN_GUID,
            av1,
        ),
    }
}

/// Attempts the full NVENC capability probe, trying API 13.1 and then 13.0. Returns `Err` with
/// every recorded reason when no API version could enumerate the codec GUIDs on an opened session.
fn probe_nvenc_driver_caps_inner(d3d11_device_ptr: *mut c_void) -> Result<NvencDriverCaps, String> {
    if d3d11_device_ptr.is_null() {
        return Err("no D3D11 device pointer was provided".into());
    }
    let mut failures: Vec<String> = Vec::new();
    for api in [NvencApiVersion::SDK_13_1, NvencApiVersion::SDK_13_0] {
        let api_name = format!("{}.{}", api.major, api.minor);
        let lib = match NvencDynamicLibrary::try_load(api) {
            Ok(lib) => lib,
            Err(err) => {
                failures.push(format!("NVENC API {api_name} library load failed: {err}"));
                continue;
            }
        };
        let Some(destroy) = lib.fns.nv_enc_destroy_encoder else {
            failures.push(format!(
                "NVENC API {api_name}: nvEncDestroyEncoder is unavailable"
            ));
            continue;
        };
        let handle = match NvencHardwareEncoder::open_session(&lib, api, d3d11_device_ptr) {
            Ok(handle) => handle,
            Err(err) => {
                failures.push(format!(
                    "NVENC API {api_name}: nvEncOpenEncodeSessionEx failed: {err}"
                ));
                continue;
            }
        };

        // SDK order on the shared query session: enumerate codec GUIDs once (3.2), then presets
        // (3.3.1), input formats (3.5) and capabilities (3.6) only for the enumerated codecs.
        let evidence = match collect_probe_evidence(
            || query_nvenc_encode_guids(&lib, handle),
            |codec_guid| query_nvenc_preset_guids(&lib, handle, codec_guid),
            |codec_guid| query_nvenc_input_formats(&lib, handle, codec_guid),
            |codec_guid, cap| match NvencHardwareEncoder::query_cap(
                &lib, api, handle, codec_guid, cap,
            ) {
                Some(value) => Some(value),
                None => {
                    warn!(
                        ?codec_guid,
                        cap, "NVENC capability query failed; reporting that capability unsupported"
                    );
                    None
                }
            },
        ) {
            Ok(evidence) => evidence,
            Err(failure) => {
                // SAFETY: `handle` is the live query session opened above and not yet destroyed.
                // The destroy status is intentionally ignored; see the note at the shared-session
                // destroy below.
                unsafe { destroy(handle) };
                failures.push(format!(
                    "NVENC API {api_name}: codec GUID enumeration failed: {failure:?}"
                ));
                continue;
            }
        };
        // Finish every query on the shared session before any throwaway initialization session is
        // opened. Destroying the shared handle first keeps the probe's peak concurrent NVENC
        // session count at one, avoiding false negatives near the driver's per-process session
        // limit.
        // SAFETY: `handle` is the live shared query session opened above; the codec probes below
        // open their own throwaway sessions only after this handle is destroyed.
        // The destroy status is intentionally ignored: if the driver fails to destroy the shared
        // handle, a residual session can make the peak-concurrency claim above untrue.
        unsafe { destroy(handle) };

        let caps = driver_caps_from_evidence(
            &evidence,
            |codec, codec_guid, main_profile_guid, codec_evidence| {
                probe_420_codec(
                    codec,
                    codec_guid,
                    main_profile_guid,
                    &evidence.encode_guids,
                    codec_evidence,
                    |guid, profile_guid| {
                        initialize_nvenc_420_probe(
                            &lib,
                            api,
                            d3d11_device_ptr,
                            codec,
                            guid,
                            profile_guid,
                        )
                    },
                )
            },
        );
        return Ok(caps);
    }
    Err(format!(
        "no NVENC API version could complete the capability queries ({})",
        failures.join("; ")
    ))
}

/// Opens a throwaway NVENC session on `d3d11_device_ptr` (`ID3D11Device*`) and returns the
/// driver-confirmed encoding capabilities consumed by `GpuCapabilityProfile::apply_driver_caps`.
///
/// The probe always returns `Some`. Queries follow the NVENC programming guide order: codec GUID
/// enumeration and validation, preset GUID enumeration and tier confirmation (`P1`, plus `P2`
/// for native 4:4:4), input-format enumeration, `nvEncGetEncodeCaps` queries, and finally a
/// one-shot Main-profile initialization per 4:2:0 codec in a separate throwaway session. A
/// capability is `true` only when every step it depends on succeeded:
/// - `hevc_444` / `av1_444`: codec GUID enumerated, `P1` and `P2` presets enumerated, `Argb`
///   input format accepted, `NV_ENC_CAPS_SUPPORT_YUV444_ENCODE` non-zero.
/// - `hevc_lossless` / `hevc_10bit`: HEVC GUID enumerated, `P1` preset enumerated, `Argb` input
///   format accepted, the matching capability non-zero.
/// - `hevc_420` / `av1_420`: codec GUID enumerated, `P1` preset enumerated, both input formats
///   the production 4:2:0 paths register (`Argb` for single-stream, `Nv12` for Dual-NV12
///   substreams) enumerated, and the throwaway Main-profile initialization succeeds.
///
/// When the device pointer is null, neither NVENC API 13.1 nor 13.0 can be loaded, no session can
/// be opened, or codec GUID enumeration fails, every failure is logged explicitly and the probe
/// returns `Some(NvencDriverCaps::default())` (every capability `false`). Callers therefore
/// overwrite adapter-name heuristics with a conservative profile instead of keeping inferred
/// 4:4:4/lossless/10-bit capabilities. Tries NVENC API 13.1 and then 13.0 and destroys every
/// probe handle before returning; the destroy status is ignored, so a driver that refuses to
/// destroy can leave a residual session behind.
///
/// Limits: the probe validates codec/preset/input-format support and throwaway Main-profile
/// initialization only. It does not register a D3D11 input texture or encode a frame, so it must
/// not be treated as a full end-to-end validation of the production single-stream or Dual-NV12
/// encode path; the first real encode and the session's post-creation checks remain the final
/// gate.
pub fn probe_nvenc_driver_caps(d3d11_device_ptr: *mut c_void) -> Option<NvencDriverCaps> {
    match probe_nvenc_driver_caps_inner(d3d11_device_ptr) {
        Ok(caps) => Some(caps),
        Err(reason) => {
            warn!(
                reason = %reason,
                "NVENC capability probe failed; reporting every unconfirmed hardware capability as unsupported"
            );
            Some(NvencDriverCaps::default())
        }
    }
}

/// Client hardware decoder capabilities advertised via `VideoFeedback::ClientCodecCapabilities`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientCodecCaps {
    /// Client can decode HEVC 4:4:4 in hardware.
    pub supports_hevc_444_hw: bool,
    /// Client can decode AV1 4:4:4 in hardware.
    pub supports_av1_444_hw: bool,
    /// Client can reconstruct 4:4:4 from two NV12 substreams in its GPU shader.
    pub supports_dual_nv12_shader: bool,
    /// Client can display HDR10 (10-bit) video.
    pub supports_hdr10: bool,
    /// Client display refresh cap in Hz used to clamp `NvencSessionConfig::target_fps`.
    pub max_refresh_hz: u16,
    /// Per-codec 4:2:0 decode capability from `ClientCodecCapabilitiesV2`; `None` for legacy
    /// clients that did not declare it.
    pub supports_420: Option<Chroma420Caps>,
}

/// Degradation reason recorded when the client's declared 4:2:0 decoders and the host encoder
/// share no codec.
const NO_COMMON_420_CODEC_REASON: &str =
    "client 4:2:0 decode capabilities and host encoder capabilities have no codec in common; using H.264 4:2:0";

/// Records the 8-bit SDR downgrade without discarding an existing profile degradation.
/// Reasons remain static strings because session quality reports borrow them for the track lifetime.
fn record_hdr10_downgrade(reason: &mut Option<&'static str>) {
    *reason = Some(match reason.take() {
        None => "HDR10 is not advertised; encoding 8-bit SDR",
        Some(existing) if existing.contains("visual-lossless") => {
            "visual-lossless codec/chroma degradation; HDR10 is not advertised; encoding 8-bit SDR"
        }
        Some(existing) if existing.contains("lossless") => {
            "HEVC 4:4:4 lossless codec/chroma degradation; HDR10 is not advertised; encoding 8-bit SDR"
        }
        Some(existing) if existing == NO_COMMON_420_CODEC_REASON => {
            "client and host have no common 4:2:0 codec; using H.264 4:2:0; HDR10 is not advertised; encoding 8-bit SDR"
        }
        Some(_) => "codec/chroma degradation; HDR10 is not advertised; encoding 8-bit SDR",
    });
}

/// Default capabilities for a client that has not advertised any: only the mutually known H.264
/// 4:2:0 compatibility path, up to 120 Hz.
impl Default for ClientCodecCaps {
    fn default() -> Self {
        Self {
            supports_hevc_444_hw: false,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: false,
            supports_hdr10: false,
            max_refresh_hz: 120,
            supports_420: None,
        }
    }
}

/// Complete low-latency NVENC/Dual-NV12 encoder session configuration.
///
/// Equality compares every stream configuration field and deliberately ignores the private
/// fallback cursor, so moving the cursor is never mistaken for a configuration change.
#[derive(Debug, Clone)]
pub struct NvencSessionConfig {
    /// Video codec negotiated for this track.
    pub codec: VideoCodec,
    /// Chroma pipeline: native 4:4:4, 4:2:0 or Dual-NV12.
    pub chroma: ChromaFormat,
    /// Colour bit depth; every negotiated and track-configured stream is `Bit8Sdr` because
    /// 10-bit HDR is not advertised.
    pub bit_depth: ColorBitDepth,
    /// Quality/latency mode requested by the controller, retained across fallback.
    pub requested_quality_mode: EncodeQualityMode,
    /// Actual quality/rate-control mode after codec and chroma negotiation.
    pub quality_mode: EncodeQualityMode,
    /// Why the actual mode differs from the requested quality mode.
    pub degradation_reason: Option<&'static str>,
    /// Encoder width in pixels; even (negotiation clears the low bit).
    pub width: u32,
    /// Encoder height in pixels; even.
    pub height: u32,
    /// Target frame rate in frames per second (clamped between 15 and the client's refresh cap).
    pub target_fps: u16,
    /// Bitrate target/ceiling in kilobits per second; ignored in constant-QP mode.
    pub max_bitrate_kbps: u32,
    /// NVENC preset tier (`P1` or `P2`).
    pub preset: NvEncPresetTier,
    /// NVENC tuning hint (`Lossless` or `UltraLowLatency`).
    pub tuning_info: NvEncTuningInfo,
    /// `3` for native YUV 4:4:4 (`chromaFormatIDC = 3`), `1` for 4:2:0 / Dual-NV12 substreams.
    pub chroma_format_idc: u8,
    /// `Some(0)` in `EncodeQualityMode::HardwareLossless` (`constQP = 0`).
    pub const_qp: Option<u8>,
    /// Strictly 1 (`zeroReorderDelay = 1`) for 0-frame B-frame latency.
    pub zero_reorder_delay: bool,
    /// Periodic Intra-Refresh wave eliminates massive IDR spikes over UDP.
    pub intra_refresh: bool,
    /// Period between intra-refresh wave starts, in frames.
    pub intra_refresh_period_frames: u32,
    /// Number of frames over which an intra-refresh wave spans.
    pub intra_refresh_duration_frames: u32,
    /// True when two independent NV12 hardware encoder instances encode Stream 0 + Stream 1.
    pub dual_nv12_mode: bool,
    /// Whether a first-frame failure may retry once with H.264 4:2:0.
    ///
    /// Internal negotiation policy (not part of `VideoTrackConfig`): false when the client
    /// declared H.264 4:2:0 undecodable, so the track becomes terminal instead of switching to
    /// a stream the client cannot decode. Legacy clients that did not advertise per-codec 4:2:0
    /// capabilities keep the single H.264 compatibility retry.
    pub allow_h264_fallback: bool,
    /// Ordered single-stream 4:2:0 codecs in the client/host capability intersection, most
    /// preferred first.
    ///
    /// Populated by `negotiate` for single-stream 4:2:0 profiles and, for V2 clients with per-codec
    /// 4:2:0 capabilities, for native 4:4:4 and Dual-NV12 profiles as well; empty for legacy
    /// clients without per-codec 4:2:0 capabilities and for `from_track_config` profiles, which
    /// keep the fixed H.264 4:2:0 compatibility retry. The first-frame fallback chain walks this
    /// list in order (an active single-stream 4:2:0 stream skips its own codec) so a failed stream
    /// lands on the next mutually confirmed 4:2:0 profile.
    pub negotiated_420_chain: Vec<VideoCodec>,
    /// Index of the next candidate in `negotiated_420_chain` that has not been tried yet.
    ///
    /// Internal negotiation progress; starts at 0 and advances as first-frame fallbacks consume
    /// confirmed candidates. Ignored while the chain is empty.
    negotiated_420_next_index: usize,
}

impl PartialEq for NvencSessionConfig {
    fn eq(&self, other: &Self) -> bool {
        // Destructure every field so adding a configuration field without deciding whether it
        // participates in equality is a compile error. `negotiated_420_next_index` is internal
        // fallback progress, not stream configuration: `reconfigure` and host lanes compare
        // configurations with `==`, so advancing the cursor must not look like a change.
        let Self {
            codec,
            chroma,
            bit_depth,
            requested_quality_mode,
            quality_mode,
            degradation_reason,
            width,
            height,
            target_fps,
            max_bitrate_kbps,
            preset,
            tuning_info,
            chroma_format_idc,
            const_qp,
            zero_reorder_delay,
            intra_refresh,
            intra_refresh_period_frames,
            intra_refresh_duration_frames,
            dual_nv12_mode,
            allow_h264_fallback,
            negotiated_420_chain,
            negotiated_420_next_index: _,
        } = self;
        *codec == other.codec
            && *chroma == other.chroma
            && *bit_depth == other.bit_depth
            && *requested_quality_mode == other.requested_quality_mode
            && *quality_mode == other.quality_mode
            && *degradation_reason == other.degradation_reason
            && *width == other.width
            && *height == other.height
            && *target_fps == other.target_fps
            && *max_bitrate_kbps == other.max_bitrate_kbps
            && *preset == other.preset
            && *tuning_info == other.tuning_info
            && *chroma_format_idc == other.chroma_format_idc
            && *const_qp == other.const_qp
            && *zero_reorder_delay == other.zero_reorder_delay
            && *intra_refresh == other.intra_refresh
            && *intra_refresh_period_frames == other.intra_refresh_period_frames
            && *intra_refresh_duration_frames == other.intra_refresh_duration_frames
            && *dual_nv12_mode == other.dual_nv12_mode
            && *allow_h264_fallback == other.allow_h264_fallback
            && *negotiated_420_chain == other.negotiated_420_chain
    }
}

impl Eq for NvencSessionConfig {}

impl NvencSessionConfig {
    /// Negotiates the optimal hardware codec, chroma pipeline, preset, and latency parameters
    /// for the given host GPU (e.g. RTX 5070 Ti Blackwell) and client decoder capabilities.
    ///
    /// Width and height are rounded down to even values and `target_fps` is clamped to
    /// `15..=max(client.max_refresh_hz, 30)`. Native HEVC/AV1 4:4:4 requires its explicit
    /// client capability. Every other lossless/visual fallback uses H.264 Dual-NV12 when the
    /// shader is available and H.264 4:2:0 otherwise. Adaptive mode can use AV1/HEVC 4:2:0 only
    /// when the corresponding native codec capability is explicit; the shader bit alone never
    /// implies single-stream AV1 or HEVC decoding. Clients that advertise per-codec 4:2:0
    /// capabilities (`supports_420`) instead negotiate the intersection of their declared
    /// decoders and the host's driver-confirmed encoders; an empty intersection falls back to
    /// H.264 4:2:0 with an explicit degradation reason. Single-stream 4:2:0 profiles, plus
    /// native 4:4:4 and Dual-NV12 profiles for V2 clients with per-codec 4:2:0 capabilities,
    /// remember the ordered intersection in `negotiated_420_chain` so a first-frame failure can
    /// walk the next mutually confirmed codec instead of only the fixed H.264 4:2:0 baseline.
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
        // Cap at the client's refresh rate (never below 30 Hz) and clamp to a 15 fps floor.
        let clamped_fps = target_fps.min(client.max_refresh_hz.max(30)).max(15);
        // 10-bit HDR is not advertised: every encoded stream is 8-bit SDR. Preserve both the
        // codec/chroma and HDR facts when a client advertising HDR10 needs more than one downgrade.

        let mut config = match requested_mode {
            EncodeQualityMode::HardwareLossless => {
                if host_gpu.supports_hevc_444
                    && host_gpu.supports_hevc_lossless
                    && client.supports_hevc_444_hw
                {
                    Self {
                        codec: VideoCodec::Hevc,
                        chroma: ChromaFormat::Yuv444Native,
                        bit_depth: ColorBitDepth::Bit8Sdr,
                        requested_quality_mode: EncodeQualityMode::HardwareLossless,
                        quality_mode: EncodeQualityMode::HardwareLossless,
                        degradation_reason: None,
                        width,
                        height,
                        target_fps: clamped_fps,
                        max_bitrate_kbps,
                        preset: NvEncPresetTier::P1,
                        tuning_info: NvEncTuningInfo::Lossless,
                        chroma_format_idc: 3,
                        const_qp: Some(0),
                        zero_reorder_delay: true,
                        // Hardware-lossless uses constQP = 0; `apply_overrides` disables intra
                        // refresh for lossless sessions, so report what is actually applied.
                        intra_refresh: false,
                        intra_refresh_period_frames: clamped_fps as u32 * 2,
                        intra_refresh_duration_frames: 15,
                        dual_nv12_mode: false,
                        allow_h264_fallback: true,
                        negotiated_420_chain: Vec::new(),
                        negotiated_420_next_index: 0,
                    }
                } else if client.supports_dual_nv12_shader {
                    match client.supports_420 {
                        Some(caps) => Self::build_negotiated_dual(
                            host_gpu,
                            caps,
                            requested_mode,
                            width,
                            height,
                            clamped_fps,
                            max_bitrate_kbps,
                        ),
                        None => {
                            let mut config = Self::build_dual_nv12(
                                host_gpu,
                                requested_mode,
                                width,
                                height,
                                clamped_fps,
                                max_bitrate_kbps,
                            );
                            // The shader bit does not advertise AV1/HEVC decode. Both substreams
                            // use the universally available H.264 decoder unless native 4:4:4 was
                            // selected above.
                            config.codec = VideoCodec::H264;
                            config
                        }
                    }
                } else {
                    match client.supports_420 {
                        Some(caps) => Self::build_negotiated_420(
                            host_gpu,
                            caps,
                            requested_mode,
                            width,
                            height,
                            clamped_fps,
                            max_bitrate_kbps,
                        ),
                        None => Self::build_standard_420(
                            VideoCodec::H264,
                            requested_mode,
                            width,
                            height,
                            clamped_fps,
                            max_bitrate_kbps,
                        ),
                    }
                }
            }
            EncodeQualityMode::VisualLossless444 => {
                if host_gpu.supports_av1_444 && client.supports_av1_444_hw {
                    // RTX 5070 Ti (Blackwell) 9th-Gen NVENC Native AV1 YUV 4:4:4!
                    Self {
                        codec: VideoCodec::Av1,
                        chroma: ChromaFormat::Yuv444Native,
                        bit_depth: ColorBitDepth::Bit8Sdr,
                        requested_quality_mode: EncodeQualityMode::VisualLossless444,
                        quality_mode: EncodeQualityMode::VisualLossless444,
                        degradation_reason: None,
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
                        allow_h264_fallback: true,
                        negotiated_420_chain: Vec::new(),
                        negotiated_420_next_index: 0,
                    }
                } else if host_gpu.supports_hevc_444 && client.supports_hevc_444_hw {
                    Self {
                        codec: VideoCodec::Hevc,
                        chroma: ChromaFormat::Yuv444Native,
                        bit_depth: ColorBitDepth::Bit8Sdr,
                        requested_quality_mode: EncodeQualityMode::VisualLossless444,
                        quality_mode: EncodeQualityMode::VisualLossless444,
                        degradation_reason: None,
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
                        allow_h264_fallback: true,
                        negotiated_420_chain: Vec::new(),
                        negotiated_420_next_index: 0,
                    }
                } else if client.supports_dual_nv12_shader {
                    match client.supports_420 {
                        Some(caps) => Self::build_negotiated_dual(
                            host_gpu,
                            caps,
                            requested_mode,
                            width,
                            height,
                            clamped_fps,
                            max_bitrate_kbps,
                        ),
                        None => {
                            let mut config = Self::build_dual_nv12(
                                host_gpu,
                                requested_mode,
                                width,
                                height,
                                clamped_fps,
                                max_bitrate_kbps,
                            );
                            // The shader bit does not advertise AV1/HEVC decode. Both substreams
                            // use the universally available H.264 decoder unless native 4:4:4 was
                            // selected above.
                            config.codec = VideoCodec::H264;
                            config
                        }
                    }
                } else {
                    match client.supports_420 {
                        Some(caps) => Self::build_negotiated_420(
                            host_gpu,
                            caps,
                            requested_mode,
                            width,
                            height,
                            clamped_fps,
                            max_bitrate_kbps,
                        ),
                        None => Self::build_standard_420(
                            VideoCodec::H264,
                            requested_mode,
                            width,
                            height,
                            clamped_fps,
                            max_bitrate_kbps,
                        ),
                    }
                }
            }
            EncodeQualityMode::AdaptiveWan => {
                if host_gpu.supports_av1_444 && client.supports_av1_444_hw {
                    Self {
                        codec: VideoCodec::Av1,
                        chroma: ChromaFormat::Yuv444Native,
                        bit_depth: ColorBitDepth::Bit8Sdr,
                        requested_quality_mode: EncodeQualityMode::AdaptiveWan,
                        quality_mode: EncodeQualityMode::AdaptiveWan,
                        degradation_reason: None,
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
                        allow_h264_fallback: true,
                        negotiated_420_chain: Vec::new(),
                        negotiated_420_next_index: 0,
                    }
                } else if client.supports_dual_nv12_shader
                    && !client.supports_hevc_444_hw
                    && !client.supports_av1_444_hw
                {
                    match client.supports_420 {
                        Some(caps) => Self::build_negotiated_dual(
                            host_gpu,
                            caps,
                            requested_mode,
                            width,
                            height,
                            clamped_fps,
                            max_bitrate_kbps,
                        ),
                        None => {
                            let mut config = Self::build_dual_nv12(
                                host_gpu,
                                requested_mode,
                                width,
                                height,
                                clamped_fps,
                                max_bitrate_kbps,
                            );
                            config.codec = VideoCodec::H264;
                            config
                        }
                    }
                } else {
                    match client.supports_420 {
                        Some(caps) => Self::build_negotiated_420(
                            host_gpu,
                            caps,
                            requested_mode,
                            width,
                            height,
                            clamped_fps,
                            max_bitrate_kbps,
                        ),
                        None => {
                            let codec = if host_gpu.supports_av1_420 && client.supports_av1_444_hw
                            {
                                VideoCodec::Av1
                            } else if host_gpu.supports_hevc_420 && client.supports_hevc_444_hw {
                                VideoCodec::Hevc
                            } else {
                                VideoCodec::H264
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
        };

        // V2 clients advertise per-codec 4:2:0 decode capabilities. Native 4:4:4 profiles keep the
        // complete ordered 4:2:0 intersection so a first-frame failure can fall through the
        // mutually confirmed codecs instead of jumping straight to the fixed H.264 baseline.
        // Legacy clients have no intersection metadata and keep the fixed compatibility retry.
        if config.chroma == ChromaFormat::Yuv444Native {
            if let Some(caps) = client.supports_420 {
                config.negotiated_420_chain = Self::intersect_420_codecs(
                    host_gpu,
                    caps,
                    Self::preference_420(requested_mode),
                );
                config.negotiated_420_next_index = 0;
            }
        }

        if client.supports_hdr10 {
            record_hdr10_downgrade(&mut config.degradation_reason);
        }
        // The H.264 4:2:0 retry is only valid when the client can decode it; legacy clients
        // without per-codec 4:2:0 capabilities keep the historical compatibility retry.
        config.allow_h264_fallback = client.supports_420.map_or(true, |caps| caps.h264);
        config
    }

    /// Returns true when the client explicitly declared it cannot decode the only stream this
    /// configuration would produce: H.264 4:2:0 with `allow_h264_fallback == false` (the client
    /// advertised per-codec 4:2:0 capabilities with `h264 == false` and no common 4:2:0 codec was
    /// found). Hosts must reject such a track with an explicit error instead of streaming video
    /// the client cannot decode. Legacy clients without 4:2:0 capability advertisement, and
    /// clients that only refused non-H.264 codecs, are never reported here.
    pub fn is_known_undecodable(&self) -> bool {
        !self.allow_h264_fallback
            && self.codec == VideoCodec::H264
            && self.chroma == ChromaFormat::Yuv420
    }

    /// Returns whether the host encoder can produce `codec` in 4:2:0.
    ///
    /// H.264 4:2:0 is the protocol baseline on every NVENC generation. HEVC and AV1 4:2:0
    /// require a real host capability bit confirmed by `probe_nvenc_driver_caps`; without that
    /// bit they are treated as unsupported. Adapter names never establish 4:2:0 support.
    fn host_can_encode_420(host_gpu: &GpuCapabilityProfile, codec: VideoCodec) -> bool {
        match codec {
            VideoCodec::H264 => true,
            VideoCodec::Hevc => host_gpu.supports_hevc_420,
            VideoCodec::Av1 => host_gpu.supports_av1_420,
        }
    }

    /// Returns whether the client declared that it can decode `codec` in 4:2:0.
    fn client_can_decode_420(caps: Chroma420Caps, codec: VideoCodec) -> bool {
        match codec {
            VideoCodec::H264 => caps.h264,
            VideoCodec::Hevc => caps.hevc,
            VideoCodec::Av1 => caps.av1,
        }
    }

    /// Returns the ordered single-stream 4:2:0 intersection of `preference`: codecs the client
    /// declared decodable and the host confirmed it can encode in 4:2:0.
    fn intersect_420_codecs(
        host_gpu: &GpuCapabilityProfile,
        caps: Chroma420Caps,
        preference: &[VideoCodec],
    ) -> Vec<VideoCodec> {
        preference
            .iter()
            .copied()
            .filter(|&codec| {
                Self::host_can_encode_420(host_gpu, codec)
                    && Self::client_can_decode_420(caps, codec)
            })
            .collect()
    }

    /// Codec preference order for single-stream 4:2:0 fallback intersections.
    fn preference_420(requested_mode: EncodeQualityMode) -> &'static [VideoCodec] {
        match requested_mode {
            EncodeQualityMode::AdaptiveWan => {
                &[VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264]
            }
            EncodeQualityMode::VisualLossless444 | EncodeQualityMode::HardwareLossless => {
                &[VideoCodec::Hevc, VideoCodec::H264, VideoCodec::Av1]
            }
        }
    }

    /// Builds a single-stream 4:2:0 configuration for a client with per-codec 4:2:0 caps.
    ///
    /// The codec is the first entry of the tier preference (`AdaptiveWan`: AV1, HEVC, H.264;
    /// lossless/visual-lossless 4:2:0 fallback: HEVC, H.264, AV1) present in the intersection of
    /// client-declared decoders and driver-confirmed host encoders. The complete ordered
    /// intersection is recorded in `negotiated_420_chain` so later first-frame fallbacks walk
    /// the confirmed codecs instead of jumping straight to the fixed H.264 baseline. An empty
    /// intersection still emits the terminal H.264 4:2:0 stream with an explicit degradation
    /// reason and a warning log.
    fn build_negotiated_420(
        host_gpu: &GpuCapabilityProfile,
        caps: Chroma420Caps,
        requested_mode: EncodeQualityMode,
        width: u32,
        height: u32,
        target_fps: u16,
        max_bitrate_kbps: u32,
    ) -> Self {
        let chain =
            Self::intersect_420_codecs(host_gpu, caps, Self::preference_420(requested_mode));
        match chain.first().copied() {
            Some(codec) => {
                let mut config = Self::build_standard_420(
                    codec,
                    requested_mode,
                    width,
                    height,
                    target_fps,
                    max_bitrate_kbps,
                );
                config.negotiated_420_chain = chain;
                config
            }
            None => {
                warn!(
                    ?caps,
                    host_av1_420 = host_gpu.supports_av1_420,
                    "client 4:2:0 decode capabilities and host encoder capabilities have no codec in common; using H.264 4:2:0"
                );
                let mut config = Self::build_standard_420(
                    VideoCodec::H264,
                    requested_mode,
                    width,
                    height,
                    target_fps,
                    max_bitrate_kbps,
                );
                config.degradation_reason = Some(NO_COMMON_420_CODEC_REASON);
                config
            }
        }
    }

    /// Builds a Dual-NV12 configuration for a client with per-codec 4:2:0 caps.
    ///
    /// Substream codecs use the H.264, HEVC, AV1 preference inside the client/host 4:2:0
    /// intersection; when the intersection is empty the single-stream 4:2:0 rule applies.
    fn build_negotiated_dual(
        host_gpu: &GpuCapabilityProfile,
        caps: Chroma420Caps,
        requested_mode: EncodeQualityMode,
        width: u32,
        height: u32,
        target_fps: u16,
        max_bitrate_kbps: u32,
    ) -> Self {
        let preference = [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1];
        let chain = Self::intersect_420_codecs(host_gpu, caps, &preference);
        match chain.first().copied() {
            Some(codec) => {
                let mut config = Self::build_dual_nv12(
                    host_gpu,
                    requested_mode,
                    width,
                    height,
                    target_fps,
                    max_bitrate_kbps,
                );
                config.codec = codec;
                config.negotiated_420_chain = chain;
                config.negotiated_420_next_index = 0;
                config
            }
            None => Self::build_negotiated_420(
                host_gpu,
                caps,
                requested_mode,
                width,
                height,
                target_fps,
                max_bitrate_kbps,
            ),
        }
    }

    /// Returns the next fallback after a first-frame setup failure.
    ///
    /// A profile negotiated from the client/host intersection advances through the remaining
    /// mutually confirmed single-stream 4:2:0 candidates in `negotiated_420_chain`; native 4:4:4
    /// and Dual-NV12 include the same codec because the single-stream 4:2:0 configuration differs.
    /// Otherwise this returns the one-shot H.264 4:2:0 compatibility retry when the client can
    /// decode it and H.264 4:2:0 was not already part of the walked intersection. Returns `None`
    /// when the current profile is already terminal (the last chain member or H.264 4:2:0) or the
    /// client declared H.264 4:2:0 undecodable. The returned configuration carries an explicit
    /// fallback reason.
    pub fn fallback_after_first_frame_failure(&self) -> Option<Self> {
        first_frame_fallback::once(self)
    }

    /// Builds a Dual-NV12 configuration (two NV12 substreams, 8-bit 4:2:0) with low-latency
    /// settings and a `chroma_format_idc` of 1.
    ///
    /// Uses AV1 4:2:0 when the host supports it except in `HardwareLossless`, where HEVC is used.
    fn build_dual_nv12(
        host_gpu: &GpuCapabilityProfile,
        requested_mode: EncodeQualityMode,
        width: u32,
        height: u32,
        target_fps: u16,
        max_bitrate_kbps: u32,
    ) -> Self {
        // Hardware lossless Dual-NV12 stays on HEVC; other modes use AV1 4:2:0 when available.
        let codec =
            if host_gpu.supports_av1_420 && requested_mode != EncodeQualityMode::HardwareLossless {
                VideoCodec::Av1
            } else {
                VideoCodec::Hevc
            };
        let quality_mode =
            Self::actual_quality_mode(codec, ChromaFormat::Yuv444DualNv12, requested_mode);
        let degradation_reason = (quality_mode != requested_mode).then_some(
            "native HEVC 4:4:4 const-QP-0 lossless is unavailable; using Dual-NV12 with low-latency rate control",
        );
        Self {
            codec,
            chroma: ChromaFormat::Yuv444DualNv12,
            bit_depth: ColorBitDepth::Bit8Sdr,
            requested_quality_mode: requested_mode,
            quality_mode,
            degradation_reason,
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
            allow_h264_fallback: true,
            negotiated_420_chain: Vec::new(),
            negotiated_420_next_index: 0,
        }
    }

    /// Builds a single-stream 8-bit 4:2:0 configuration for `codec` with low-latency settings and a
    /// `chroma_format_idc` of 1.
    fn build_standard_420(
        codec: VideoCodec,
        requested_mode: EncodeQualityMode,
        width: u32,
        height: u32,
        target_fps: u16,
        max_bitrate_kbps: u32,
    ) -> Self {
        let quality_mode = Self::actual_quality_mode(codec, ChromaFormat::Yuv420, requested_mode);
        let degradation_reason = (quality_mode != requested_mode).then_some(match requested_mode {
            EncodeQualityMode::VisualLossless444 => {
                "visual-lossless 4:4:4 requires 4:4:4 chroma; using 4:2:0 with low-latency rate control"
            }
            _ => {
                "native HEVC 4:4:4 const-QP-0 lossless is unavailable; using 4:2:0 with low-latency rate control"
            }
        });
        Self {
            codec,
            chroma: ChromaFormat::Yuv420,
            bit_depth: ColorBitDepth::Bit8Sdr,
            requested_quality_mode: requested_mode,
            quality_mode,
            degradation_reason,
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
            allow_h264_fallback: true,
            negotiated_420_chain: Vec::new(),
            negotiated_420_next_index: 0,
        }
    }

    /// Returns the actual rate-control tier representable by a codec/chroma pair.
    ///
    /// `AdaptiveWan` stays adaptive for every codec/chroma. `VisualLossless444` is retained only
    /// for native 4:4:4 and Dual-NV12; single-stream 4:2:0 is the adaptive lossy tier for any
    /// codec. `HardwareLossless` is retained only for native HEVC 4:4:4, while other 4:4:4
    /// paths report `VisualLossless444` and 4:2:0 reports `AdaptiveWan`.
    pub fn actual_quality_mode(
        codec: VideoCodec,
        chroma: ChromaFormat,
        requested_mode: EncodeQualityMode,
    ) -> EncodeQualityMode {
        match requested_mode {
            EncodeQualityMode::AdaptiveWan => EncodeQualityMode::AdaptiveWan,
            EncodeQualityMode::VisualLossless444 => match chroma {
                ChromaFormat::Yuv444Native | ChromaFormat::Yuv444DualNv12 => {
                    EncodeQualityMode::VisualLossless444
                }
                ChromaFormat::Yuv420 | ChromaFormat::LosslessDirtyTile => {
                    EncodeQualityMode::AdaptiveWan
                }
            },
            EncodeQualityMode::HardwareLossless => match (codec, chroma) {
                (VideoCodec::Hevc, ChromaFormat::Yuv444Native) => {
                    EncodeQualityMode::HardwareLossless
                }
                (_, ChromaFormat::Yuv444Native | ChromaFormat::Yuv444DualNv12) => {
                    EncodeQualityMode::VisualLossless444
                }
                _ => EncodeQualityMode::AdaptiveWan,
            },
        }
    }

    /// Converts a controller-supplied `VideoTrackConfig` into encoder settings.
    ///
    /// Applies the same preset/tuning split as `negotiate`: only an actual native HEVC 4:4:4
    /// `HardwareLossless` profile gets `Lossless` tuning and `constQP = 0`. Lossy profiles use
    /// `UltraLowLatency`; `AdaptiveWan` uses `P1`. The frame dimensions are used as supplied.
    pub fn from_track_config(track: &VideoTrackConfig) -> Self {
        // Mirror the preset/tuning/lossless choices made by `negotiate`.
        let quality_mode = Self::actual_quality_mode(track.codec, track.chroma, track.quality_mode);
        let is_lossless = quality_mode == EncodeQualityMode::HardwareLossless;
        let mut degradation_reason =
            (quality_mode != track.quality_mode).then_some(match track.quality_mode {
                EncodeQualityMode::VisualLossless444 => {
                    "reported chroma cannot provide visual-lossless 4:4:4; using the adaptive low-latency tier"
                }
                _ => "reported codec/chroma cannot provide HEVC 4:4:4 const-QP-0 lossless",
            });
        if track.bit_depth == ColorBitDepth::Bit10Hdr {
            record_hdr10_downgrade(&mut degradation_reason);
        }
        let is_444 = track.chroma == ChromaFormat::Yuv444Native;
        let is_dual = track.chroma == ChromaFormat::Yuv444DualNv12;
        Self {
            codec: track.codec,
            chroma: track.chroma,
            bit_depth: ColorBitDepth::Bit8Sdr,
            requested_quality_mode: track.quality_mode,
            quality_mode,
            degradation_reason,
            width: track.width,
            height: track.height,
            target_fps: track.target_fps,
            max_bitrate_kbps: track.max_bitrate_kbps,
            preset: if is_lossless || quality_mode == EncodeQualityMode::AdaptiveWan {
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
            // Lossless sessions run with constQP = 0 and `apply_overrides` disables intra
            // refresh there, so the reported profile must say false.
            intra_refresh: track.intra_refresh && !is_lossless,
            intra_refresh_period_frames: track.target_fps.max(30) as u32 * 2,
            intra_refresh_duration_frames: 20,
            dual_nv12_mode: is_dual,
            allow_h264_fallback: true,
            negotiated_420_chain: Vec::new(),
            negotiated_420_next_index: 0,
        }
    }

    /// Returns the NVENC codec GUID for the configured `VideoCodec`.
    pub fn codec_guid(&self) -> NvEncGuid {
        match self.codec {
            VideoCodec::Hevc => NV_ENC_CODEC_HEVC_GUID,
            VideoCodec::Av1 => NV_ENC_CODEC_AV1_GUID,
            VideoCodec::H264 => NV_ENC_CODEC_H264_GUID,
        }
    }

    /// Maps the configured chroma and bit depth to an `NvEncBufferFormat`.
    ///
    /// Native 4:4:4 maps to 8-bit or 10-bit YUV 4:4:4; everything else (including Dual-NV12) maps
    /// to NV12.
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
    ///
    /// Codec values are HEVC `0`, AV1 `1`, H.264 `2`; chroma values are native 4:4:4 `0`,
    /// Dual-NV12 `1`, 4:2:0 `2` and lossless dirty tile `3`.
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
    /// `0` for single-stream output and Dual-NV12 stream 0; `1` for Dual-NV12 stream 1.
    pub substream_id: u8,
    /// 1-based contiguous id of the captured frame within this encoder track.
    pub frame_id: u32,
    /// True when the picture is an IDR/I keyframe.
    pub is_keyframe: bool,
    /// True when the picture is an intra-refresh wave frame.
    pub is_intra_refresh: bool,
    /// Wall-clock encode time in microseconds (at least 1).
    pub host_encode_us: u32,
    /// Packed codec/chroma tag from `NvencSessionConfig::format_tag`.
    pub format_tag: u16,
    /// Capture timestamp in microseconds from `CapturedFrame::capture_timestamp_us`.
    pub capture_pts_us: u64,
    /// Encoded bitstream bytes, or synthetic test payload for the synthetic backend.
    pub bitstream: Bytes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Last reference-frame invalidation reported by the client for this encoder track.
pub struct ReferenceInvalidationRecord {
    /// 1-based id of the first frame damaged in transit.
    pub damaged_frame_id: u32,
    /// 1-based id of the last frame the client decoded cleanly.
    pub last_good_frame_id: u32,
}

/// Per-track video encoder abstraction shared by the host capture loop and tests.
///
/// Implementations are `Send` so a track can move between threads, but every method takes
/// `&mut self`, so calls are serialized on the thread that owns the track.
pub trait VideoEncoderBackend: Send {
    /// Returns the active encoder configuration.
    fn config(&self) -> &NvencSessionConfig;
    /// Takes the actual configuration produced by a one-shot compatibility fallback.
    ///
    /// The session layer must re-announce this configuration with `ConfigureVideoTrack` before
    /// relying on the returned frame. Backends that never change configuration return `None`.
    fn take_fallback_config(&mut self) -> Option<NvencSessionConfig> {
        None
    }
    /// True when frames are encoded by the GPU hardware encoder rather than the synthetic test encoder.
    fn is_hardware(&self) -> bool {
        false
    }
    /// Short backend name for logs (`nvenc-hardware` or `synthetic`).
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
    /// Sets the 1-based `frame_id` the next `encode_frame` call must emit.
    ///
    /// Replacement encoders use this after an earlier backend already emitted frames on the same
    /// track so frame ids stay continuous across the swap.
    fn set_next_frame_id(&mut self, _next: u32) {}
    /// Applies a new encoder configuration.
    ///
    /// Hardware implementations tear down existing NVENC sessions so they are recreated lazily on
    /// the next encoded frame; the frame counter is not reset.
    ///
    /// # Errors
    /// Returns `EncoderError::InvalidConfig` when the configuration is rejected (for example
    /// zero dimensions for the synthetic backend).
    fn reconfigure(&mut self, config: NvencSessionConfig) -> Result<(), EncoderError>;
    /// Updates bitrate and/or frame rate in-place without destroying the active encoder session or
    /// forcing a client decoder reset.
    ///
    /// Returns `true` when the active session accepted the live rate-control update, or `false`
    /// when the caller must fall back to a full [`Self::reconfigure`].
    fn update_rate_in_place(&mut self, _target_fps: u16, _max_bitrate_kbps: u32) -> bool {
        false
    }
    /// Encodes one captured frame and returns one output per substream (two for Dual-NV12).
    ///
    /// When `force_idr` is true (or `force_keyframe` was called), the next frame is emitted as an
    /// immediate keyframe with headers. Blocking: performs the hardware encode synchronously.
    ///
    /// # Errors
    /// Returns `EncoderError` when the frame does not contain a usable GPU texture, the driver
    /// rejects the encode, or required NVENC entry points are missing.
    fn encode_frame(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
    ) -> Result<Vec<EncodedFrameOutput>, EncoderError>;
    /// Records a client-reported damaged frame and asks the encoder to invalidate its reference
    /// frames.
    ///
    /// Returns `Ok(true)` when the invalidation was actually executed, `Ok(false)` when it could
    /// not be executed (missing entry point, frame outside the timestamp window, no active session
    /// or driver failure) so callers can request a rate-limited fallback keyframe, and `Err` for
    /// backend-level failures.
    fn invalidate_reference_frames(
        &mut self,
        damaged_frame_id: u32,
        last_good_frame_id: u32,
    ) -> Result<bool, EncoderError>;
    /// Returns the last invalidation request recorded by this encoder, if any.
    fn last_invalidation(&self) -> Option<ReferenceInvalidationRecord>;
}

/// Real NVENC hardware encoder: zero-copy D3D11 texture input to NVENC (native HEVC / AV1 4:4:4,
/// hardware lossless or ultra-low-latency). The input surface is registered and mapped lazily and
/// re-registered only when the texture pointer or session size changes; `nvEncEncodePicture` +
/// `nvEncLockBitstream` yield the bitstream for each frame.
pub struct NvencHardwareEncoder {
    /// Dynamically loaded NVENC library and function table.
    lib: NvencDynamicLibrary,
    /// NVENC API version used for every session opened by this encoder.
    api: NvencApiVersion,
    /// Opaque `ID3D11Device*` shared with the capture backend; not owned by the encoder.
    device: *mut c_void,
    /// Active encoder configuration.
    config: NvencSessionConfig,
    /// One session for native 4:4:4; two (substream 0 and 1) for Dual-NV12.
    sessions: Vec<NvencSession>,
    #[cfg(windows)]
    /// Dual-NV12 BGRA-to-NV12 compute-shader converter, created lazily on first split.
    converter: Option<crate::gpu_shader::d3d11::D3D11ColorSpaceConverter>,
    /// Cached even-dimension crop texture for odd-sized capture surfaces (`CopySubresourceRegion`).
    #[cfg(windows)]
    crop_tex: Option<(
        windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
        u32,
        u32,
    )>,
    /// Last 1-based frame id returned as a complete output set (`0` before the first return).
    /// Driver-only partial output from a failed call never advances this wire-level position.
    last_emitted_frame_id: u32,
    /// Set by `force_keyframe` or partial output; cleared only after a complete output returns.
    force_idr_next: bool,
    /// Recent `(frame_id, input timestamp)` pairs: `nvEncInvalidateRefFrames` identifies frames by
    /// the timestamp passed to `nvEncEncodePicture`, not by the protocol's frame id.
    frame_timestamps: VecDeque<(u32, u64)>,
    /// Last invalidation request recorded for `last_invalidation`.
    last_invalidation: Option<ReferenceInvalidationRecord>,
    /// Whether the driver reported AV1 4:4:4 support (probed lazily, reused on reconfigure).
    av1_444_supported: Option<bool>,
}

/// One initialized NVENC encoder handle together with its input and output resources.
struct NvencSession {
    /// Encoder handle returned by `nvEncOpenEncodeSessionEx`.
    handle: *mut c_void,
    /// Session encode width in pixels.
    width: u32,
    /// Session encode height in pixels.
    height: u32,
    /// Retained initialization parameters (without dangling `encode_config`) for in-place
    /// `nvEncReconfigureEncoder` rate updates.
    init_params: NvEncInitializeParams,
    /// Retained `NvEncConfig` snapshot updated on in-place rate-control changes.
    encode_config: NvEncConfig,
    /// Registered and mapped input surface, if one has been bound.
    input: Option<RegisteredInput>,
    /// Output buffer from `nvEncCreateBitstreamBuffer`; the driver rejects a null `outputBitstream`.
    bitstream_buffer: *mut c_void,
}

/// A capture texture registered with one NVENC session, plus its mapped handle.
struct RegisteredInput {
    /// Raw texture pointer (`usize`) registered with this session; detects surface changes.
    texture: usize,
    /// Registration handle returned by `nvEncRegisterResource`.
    registered: *mut c_void,
    /// Mapped handle returned by `nvEncMapInputResource`, passed to `nvEncEncodePicture`.
    mapped: *mut c_void,
}

/// Encoder capabilities reported by `nvEncGetEncodeCaps` for the negotiated codec.
#[derive(Debug, Clone, Copy)]
struct NvencCaps {
    /// Maximum supported width in pixels.
    width_max: i32,
    /// Maximum supported height in pixels.
    height_max: i32,
    /// Native 4:4:4 encoding is supported.
    yuv444: bool,
    /// Lossless encoding is supported.
    lossless: bool,
    /// Intra refresh is supported.
    intra_refresh: bool,
    /// Reference picture invalidation is supported.
    ref_pic_invalidation: bool,
    /// Number of encoder engines reported by the driver.
    engines: i32,
}

impl NvencSession {
    /// Unmaps and unregisters the session's input surface, if one is registered.
    fn release_input(&mut self, lib: &NvencDynamicLibrary) {
        if let Some(input) = self.input.take() {
            if let Some(unmap) = lib.fns.nv_enc_unmap_input_resource {
                // SAFETY: Calls an NVENC entry point with the live session handle and pointers to
                // valid stack parameter blocks created by this encoder.
                unsafe { unmap(self.handle, input.mapped) };
            }
            if let Some(unregister) = lib.fns.nv_enc_unregister_resource {
                // SAFETY: Calls an NVENC entry point with the live session handle and pointers to
                // valid stack parameter blocks created by this encoder.
                unsafe { unregister(self.handle, input.registered) };
            }
        }
    }

    /// Releases the input surface, bitstream buffer and encoder handle.
    ///
    /// Must be called while `lib` is still loaded; ignoring driver errors keeps destruction
    /// infallible during teardown.
    fn destroy(&mut self, lib: &NvencDynamicLibrary) {
        self.release_input(lib);
        if let Some(destroy_bs) = lib.fns.nv_enc_destroy_bitstream_buffer {
            // SAFETY: Calls an NVENC entry point with the live session handle and pointers to valid
            // stack parameter blocks created by this encoder.
            unsafe { destroy_bs(self.handle, self.bitstream_buffer) };
        }
        if let Some(destroy) = lib.fns.nv_enc_destroy_encoder {
            // SAFETY: Calls an NVENC entry point with the live session handle and pointers to valid
            // stack parameter blocks created by this encoder.
            unsafe { destroy(self.handle) };
        }
    }
}

// SAFETY: NVENC handles are only used through `&mut self` on the host's encode path.
unsafe impl Send for NvencHardwareEncoder {}

/// Copyable per-session NVENC encode descriptor used to drive Dual-NV12 substreams concurrently
/// across `std::thread::scope` without sharing `&NvencHardwareEncoder`.
#[derive(Clone, Copy)]
struct NvencEncodeJob {
    slot: usize,
    handle_addr: usize,
    bitstream_addr: usize,
    mapped_addr: usize,
    width: u32,
    height: u32,
    api: NvencApiVersion,
    frame_id: u32,
    timestamp_us: u64,
    input_duration: u64,
    force_idr: bool,
    format: NvEncBufferFormat,
    encode_picture: PfnNvEncEncodePicture,
    lock_bitstream: PfnNvEncLockBitstream,
    unlock_bitstream: PfnNvEncUnlockBitstream,
    get_last_error: Option<PfnNvEncGetLastErrorString>,
}

impl NvencEncodeJob {
    fn format_error(&self, call: &'static str, status: u32) -> EncoderError {
        let detail = if let Some(get_last_error) = self.get_last_error {
            // SAFETY: `self.handle_addr` is a live NVENC session handle for the duration of the
            // scoped encode call.
            let ptr = unsafe { get_last_error(self.handle_addr as *mut c_void) };
            if ptr.is_null() {
                String::new()
            } else {
                // SAFETY: `nvEncGetLastErrorString` returns a NUL-terminated driver string.
                unsafe { std::ffi::CStr::from_ptr(ptr) }
                    .to_string_lossy()
                    .into_owned()
            }
        } else {
            String::new()
        };
        EncoderError::NvencCall {
            call,
            status,
            detail,
        }
    }

    fn execute(self) -> Result<(Bytes, u32, u32), EncodeOneError> {
        let handle = self.handle_addr as *mut c_void;
        let bitstream_buffer = self.bitstream_addr as *mut c_void;
        let mapped = self.mapped_addr as *mut c_void;

        let mut pic = NvEncPicParams::new(self.api);
        pic.input_width = self.width;
        pic.input_height = self.height;
        pic.input_pitch = 0;
        pic.encode_pic_flags = if self.force_idr {
            NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS
        } else {
            0
        };
        // NVENC frame indices are 0-based and gapless; the protocol frame id stays 1-based.
        pic.frame_idx = self.frame_id.wrapping_sub(1);
        pic.input_time_stamp = self.timestamp_us;
        pic.input_duration = self.input_duration;
        pic.input_buffer = mapped;
        pic.output_bitstream = bitstream_buffer;
        pic.buffer_fmt = self.format as u32;
        pic.picture_type = NV_ENC_PIC_TYPE_UNKNOWN; // enablePTD: the encoder picks I/P
        // SAFETY: `handle` is a live NVENC session handle exclusively driven by this job during
        // `encode_frame`; `pic` stays alive for the synchronous driver call.
        let st = unsafe { (self.encode_picture)(handle, &mut pic) };
        if st != NvEncStatus::Success as u32 {
            return Err(self.format_error("nvEncEncodePicture", st).into());
        }

        let mut lock = NvEncLockBitstream::new(self.api);
        lock.output_bitstream = bitstream_buffer;
        lock.frame_idx = self.frame_id.wrapping_sub(1);
        // SAFETY: matches the successful `nvEncEncodePicture` on the same session handle.
        let st = unsafe { (self.lock_bitstream)(handle, &mut lock) };
        if st != NvEncStatus::Success as u32 {
            return Err(EncodeOneError {
                error: self.format_error("nvEncLockBitstream", st),
                picture_submitted: true,
            });
        }
        let size = lock.bitstream_size_in_bytes as usize;
        let bitstream = if size == 0 || lock.bitstream_buffer_ptr.is_null() {
            Bytes::new()
        } else {
            // SAFETY: driver exposes `size` bytes until `nvEncUnlockBitstream`.
            Bytes::copy_from_slice(unsafe {
                std::slice::from_raw_parts(lock.bitstream_buffer_ptr as *const u8, size)
            })
        };
        let picture_type = lock.picture_type;
        let frame_avg_qp = lock.frame_avg_qp;
        // SAFETY: unlocks the bitstream buffer locked immediately above.
        let _ = unsafe { (self.unlock_bitstream)(handle, lock.output_bitstream) };
        Ok((bitstream, picture_type, frame_avg_qp))
    }
}

/// Failure from [`NvencHardwareEncoder::encode_one`], remembering whether `nvEncEncodePicture`
/// already accepted the frame before a later step failed.
struct EncodeOneError {
    /// Underlying error reported to the caller.
    error: EncoderError,
    /// Whether `nvEncEncodePicture` succeeded before the failure.
    picture_submitted: bool,
}

impl From<EncoderError> for EncodeOneError {
    fn from(error: EncoderError) -> Self {
        Self {
            error,
            picture_submitted: false,
        }
    }
}

impl NvencHardwareEncoder {
    /// Rejects a driver-unsupported codec without changing the negotiated codec or chroma.
    fn validate_driver_codec(
        config: &NvencSessionConfig,
        av1_444_supported: Option<bool>,
    ) -> Result<(), EncoderError> {
        if config.codec == VideoCodec::Av1
            && config.chroma == ChromaFormat::Yuv444Native
            && av1_444_supported == Some(false)
        {
            return Err(EncoderError::InvalidConfig(
                "driver does not support requested AV1 4:4:4; another codec requires client negotiation".into(),
            ));
        }
        Ok(())
    }

    /// Returns only the requested profile. API-version retries never change codec or chroma.
    fn driver_creation_candidates(
        config: NvencSessionConfig,
        av1_444_supported: Option<bool>,
    ) -> Result<Vec<NvencSessionConfig>, EncoderError> {
        Self::validate_driver_codec(&config, av1_444_supported)?;
        Ok(vec![config])
    }
    /// Opens a real NVENC session on `d3d11_device_ptr` (`ID3D11Device*`).
    ///
    /// Rejects a requested AV1 4:4:4 profile when the driver does not support it. The driver layer
    /// never substitutes another codec because only the negotiation layer knows the client's
    /// decoding capabilities. The validation handle is destroyed immediately; actual encoding
    /// sessions are created lazily per substream on the first encoded frame.
    ///
    /// # Errors
    /// Returns `NotInitialized` for a null device pointer, `InvalidConfig` on non-Windows for
    /// Dual-NV12, or the last library/session/capability error when no candidate is accepted.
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

        // The adapter-name heuristic can be ahead of the driver. Probe AV1 4:4:4 once, but never
        // turn a rejected codec into a different codec at this layer.
        let mut av1_444_supported = None;
        if config.codec == VideoCodec::Av1 && config.chroma == ChromaFormat::Yuv444Native {
            av1_444_supported = Some(
                probe_nvenc_driver_caps(d3d11_device_ptr)
                    .map(|c| c.av1_444)
                    .unwrap_or(false),
            );
        }
        let candidates = Self::driver_creation_candidates(config, av1_444_supported)?;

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
                            // SAFETY: Calls an NVENC entry point with the live session handle and
                            // pointers to valid stack parameter blocks created by this encoder.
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
                    // SAFETY: Calls an NVENC entry point with the live session handle and pointers
                    // to valid stack parameter blocks created by this encoder.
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
                    last_emitted_frame_id: 0,
                    force_idr_next: false,
                    frame_timestamps: VecDeque::new(),
                    last_invalidation: None,
                    av1_444_supported,
                });
            }
        }
        Err(last_err)
    }

    /// Opens an NVENC encode session for a DirectX device with `nvEncOpenEncodeSessionEx`.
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
        // SAFETY: Calls an NVENC entry point with the live session handle and pointers to valid
        // stack parameter blocks created by this encoder.
        let st = unsafe { open_ex(&mut open_params, &mut handle) };
        if st != NvEncStatus::Success as u32 || handle.is_null() {
            return Err(EncoderError::NvencStatus(st));
        }
        Ok(handle)
    }

    /// Queries one `NV_ENC_CAPS_*` value for `codec`.
    ///
    /// Returns `None` when the entry point is absent or the call returns a non-success status.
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
        // SAFETY: Calls an NVENC entry point with the live session handle and pointers to valid
        // stack parameter blocks created by this encoder.
        let st = unsafe { query(handle, codec, &mut params, &mut value) };
        (st == NvEncStatus::Success as u32).then_some(value)
    }

    /// Queries the capability flags for the candidate codec and rejects unsupported configurations.
    ///
    /// # Errors
    /// Returns `InvalidConfig` when native 4:4:4 was requested without 4:4:4 support, or
    /// constant-QP
    /// lossless was requested without lossless support.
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

    /// Returns the driver's last-error string for `handle`, or an empty string when unavailable.
    fn last_error(lib: &NvencDynamicLibrary, handle: *mut c_void) -> String {
        let Some(get_last_error) = lib.fns.nv_enc_get_last_error_string else {
            return String::new();
        };
        // SAFETY: Calls an NVENC entry point with the live session handle and pointers to valid
        // stack parameter blocks created by this encoder.
        let ptr = unsafe { get_last_error(handle) };
        if ptr.is_null() {
            return String::new();
        }
        // SAFETY: `nvEncGetLastErrorString` returns a NUL-terminated string owned by the driver.
        unsafe { std::ffi::CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned()
    }

    /// Builds an `EncoderError::NvencCall` carrying the driver's last-error detail.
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
    ///
    /// Fetches the preset configuration via `nvEncGetEncodePresetConfigEx`, applies PrismaDesk
    /// overrides, initializes synchronously (`enable_encode_async = 0`, `enable_ptd = 1`) and
    /// creates
    /// one bitstream buffer. The session handle is destroyed if any step fails.
    ///
    /// # Errors
    /// Returns `EncoderError::NotInitialized` when a required entry point is missing, or
    /// `EncoderError::NvencCall` with the driver detail when a call fails.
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
        // SAFETY: Calls an NVENC entry point with the live session handle and pointers to valid
        // stack parameter blocks created by this encoder.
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
                // SAFETY: Calls an NVENC entry point with the live session handle and pointers to
                // valid stack parameter blocks created by this encoder.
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

        // SAFETY: Calls an NVENC entry point with the live session handle and pointers to valid
        // stack parameter blocks created by this encoder.
        let st = unsafe { init_fn(handle, &mut init) };
        if st != NvEncStatus::Success as u32 {
            let err = Self::call_failed(&self.lib, handle, "nvEncInitializeEncoder", st);
            if let Some(destroy) = fns.nv_enc_destroy_encoder {
                // SAFETY: Calls an NVENC entry point with the live session handle and pointers to
                // valid stack parameter blocks created by this encoder.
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
        // SAFETY: Calls an NVENC entry point with the live session handle and pointers to valid
        // stack parameter blocks created by this encoder.
        let st = unsafe { create_bitstream(handle, &mut create_bs) };
        if st != NvEncStatus::Success as u32 || create_bs.bitstream_buffer.is_null() {
            let err = Self::call_failed(&self.lib, handle, "nvEncCreateBitstreamBuffer", st);
            if let Some(destroy) = fns.nv_enc_destroy_encoder {
                // SAFETY: Calls an NVENC entry point with the live session handle and pointers to
                // valid stack parameter blocks created by this encoder.
                unsafe { destroy(handle) };
            }
            return Err(err);
        }

        let mut saved_init = init;
        saved_init.encode_config = std::ptr::null_mut();

        Ok(NvencSession {
            handle,
            width,
            height,
            init_params: saved_init,
            encode_config: enc,
            input: None,
            bitstream_buffer: create_bs.bitstream_buffer,
        })
    }

    /// Applies the PrismaDesk profile on top of the driver's preset configuration.
    ///
    /// Forces progressive frames with no B-frames (`frame_interval_p = 1`), selects constant-QP
    /// (`constQP`) or capped low-latency VBR rate control (targeting `average_bit_rate` with
    /// `+45%` peak headroom to stay within `±50%` of the wire budget while keeping crisp motion),
    /// enables spatial AQ for text clarity, sets `zero_reorder_delay`, configures periodic intra
    /// refresh and BT.709 VUI, and patches the flags and chroma format of the selected codec block.
    fn apply_rc_overrides(rc: &mut NvEncRcParams, api: NvencApiVersion, cfg: &NvencSessionConfig) {
        rc.version = api.struct_version(1);
        if let Some(qp) = cfg.const_qp {
            rc.rate_control_mode = NV_ENC_PARAMS_RC_CONSTQP;
            rc.const_qp = NvEncQp {
                qp_inter_p: qp as u32,
                qp_inter_b: qp as u32,
                qp_intra: qp as u32,
            };
            rc.average_bit_rate = 0;
            rc.max_bit_rate = 0;
            rc.flags &= !(rc_flags::ENABLE_AQ
                | rc_flags::ENABLE_TEMPORAL_AQ
                | rc_flags::ENABLE_LOOKAHEAD
                | rc_flags::ENABLE_EXT_LOOKAHEAD);
        } else {
            let avg_bps = u64::from(cfg.max_bitrate_kbps).saturating_mul(1_000);
            let low_bitrate_constrained =
                cfg.quality_mode == EncodeQualityMode::AdaptiveWan || cfg.max_bitrate_kbps <= 50_000;
            // Capped low-latency VBR targets `avg_bps` while granting +45% burst headroom on
            // constrained WAN tiers (matching ±50% wire tolerance without starving fast scrolls or
            // crushing text with a 2-frame CBR clamp).
            let max_bps = if low_bitrate_constrained {
                avg_bps.saturating_mul(145) / 100
            } else {
                avg_bps.saturating_mul(125) / 100
            };
            let avg_u32 = avg_bps.min(u64::from(u32::MAX)) as u32;
            let max_u32 = max_bps.max(avg_bps).min(u64::from(u32::MAX)) as u32;
            rc.rate_control_mode = NV_ENC_PARAMS_RC_VBR;
            rc.average_bit_rate = avg_u32;
            rc.max_bit_rate = max_u32;
            let fps = u64::from(cfg.target_fps.max(15));
            let burst_frames: u64 = 4;
            let vbv_bits = (avg_bps.saturating_mul(burst_frames) / fps)
                .clamp(128_000, max_bps.max(128_000))
                .min(u64::from(u32::MAX)) as u32;
            rc.vbv_buffer_size = vbv_bits;
            rc.vbv_initial_delay = vbv_bits;
            if low_bitrate_constrained {
                rc.low_delay_key_frame_scale = 2;
            }
            // Spatial AQ sharpens UI text and thin edges with negligible latency cost.
            rc.flags |= rc_flags::ENABLE_AQ;
            rc.flags = set_bits(rc.flags, rc_flags::AQ_STRENGTH_SHIFT, 4, 6);
        }
        if cfg.zero_reorder_delay {
            rc.flags |= rc_flags::ZERO_REORDER_DELAY;
        }
    }

    fn apply_overrides(&self, enc: &mut NvEncConfig) {
        let cfg = &self.config;
        let lossless = cfg.const_qp == Some(0);

        enc.frame_field_mode = NV_ENC_PARAMS_FRAME_FIELD_MODE_FRAME;
        enc.frame_interval_p = 1; // no B-frames: zero reordering latency
        Self::apply_rc_overrides(&mut enc.rc_params, self.api, cfg);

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

    /// Fills BT.709 VUI colour signalling: `full_range` selects full-range YUV (Dual-NV12) or
    /// limited-range YUV (native 4:4:4).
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

    /// Registers a D3D11 texture with an NVENC session and maps it as an input resource.
    ///
    /// Registers subresource 0 with pitch 0 and the requested buffer format, then maps it
    /// (requesting
    /// the `Argb` mapped format). On map failure the registration is undone before returning the
    /// error.
    ///
    /// # Errors
    /// Returns `NotInitialized` when register/map entry points are missing, or `NvencCall` for a
    /// failed driver call.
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
        // SAFETY: Calls an NVENC entry point with the live session handle and pointers to valid
        // stack parameter blocks created by this encoder.
        let st = unsafe { register(handle, &mut reg) };
        if st != NvEncStatus::Success as u32 || reg.registered_resource.is_null() {
            return Err(Self::call_failed(lib, handle, "nvEncRegisterResource", st));
        }

        let mut map_params = NvEncMapInputResource::new(api);
        map_params.registered_resource = reg.registered_resource;
        map_params.mapped_buffer_fmt = NvEncBufferFormat::Argb as u32;
        // SAFETY: Calls an NVENC entry point with the live session handle and pointers to valid
        // stack parameter blocks created by this encoder.
        let st = unsafe { map(handle, &mut map_params) };
        if st != NvEncStatus::Success as u32 || map_params.mapped_resource.is_null() {
            if let Some(unregister) = lib.fns.nv_enc_unregister_resource {
                // SAFETY: Calls an NVENC entry point with the live session handle and pointers to
                // valid stack parameter blocks created by this encoder.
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
    ///
    /// Creates or replaces the session when the slot is missing or its size changed (destroying the
    /// previous session), then re-registers the input only when the texture pointer changed.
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

    #[cfg(windows)]
    /// Runs the Dual-NV12 compute shader on the capture surface and returns the two NV12 textures.
    ///
    /// Returns `(stream0_nv12, stream1_nv12)` raw texture pointers. The shader converter is created
    /// on first use. Requires even dimensions.
    ///
    /// # Errors
    /// Returns `InvalidConfig` for odd dimensions or when the D3D11 converter/dispatch fails.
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
            // SAFETY: `self.device` is a live `ID3D11Device*` owned by the capture backend;
            // `from_raw` + `clone` + `forget` produces an owned reference without consuming the
            // backend's.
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
        // SAFETY: `texture` is a live `ID3D11Texture2D*`; cloning and forgetting the borrowed
        // wrapper keeps the capture backend's COM reference intact.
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

    #[cfg(windows)]
    /// GPU-to-GPU crops the top-left `enc_w x enc_h` region of an odd-sized capture texture into a
    /// cached even-sized texture so NVENC always receives even dimensions.
    ///
    /// The crop texture is a BGRA8 `D3D11_USAGE_DEFAULT` texture copied with
    /// `CopySubresourceRegion` and recreated only when the target size changes. Returns its raw
    /// pointer as `usize`.
    ///
    /// # Errors
    /// Returns `InvalidConfig` when the immediate context or texture creation fails.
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
            // SAFETY: `self.device` is a live `ID3D11Device*` owned by the capture backend;
            // `from_raw` + `clone` + `forget` produces an owned reference without consuming the
            // backend's.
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
            // SAFETY: `device` is a valid D3D11 device borrowed from `self.device`; the descriptor
            // and out pointer are valid for the duration of the call.
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) }
                .map_err(|e| EncoderError::InvalidConfig(format!("CreateTexture2D(crop): {e}")))?;
            let tex = tex.ok_or_else(|| {
                EncoderError::InvalidConfig("CreateTexture2D(crop) returned null".into())
            })?;
            let _ = context;
            self.crop_tex = Some((tex, enc_w, enc_h));
        }
        let (dst, _, _) = self.crop_tex.as_ref().expect("crop texture created above");
        // SAFETY: The borrowed `ID3D11Texture2D` and `ID3D11Device` pointers are live COM
        // interfaces owned by the capture backend for this call; each wrapper is cloned and
        // forgotten so no reference count is released here.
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

    /// Encodes the mapped input of one session and returns `(bitstream, picture_type, average_qp)`.
    ///
    /// Passes `frame_id - 1` as NVENC `frame_idx`, the capture timestamp in microseconds and a
    /// frame
    /// duration of `1_000_000 / target_fps`. `force_idr` sets
    /// `NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS`; otherwise the encoder picks the
    /// picture type (`picture_type = NV_ENC_PIC_TYPE_UNKNOWN`). The locked bitstream is copied into
    /// a `Bytes` buffer and unlocked before returning (empty when the driver reports size 0).
    ///
    /// # Errors
    /// Returns an [`EncodeOneError`] wrapping `NotInitialized` for missing entry points or
    /// `NvencCall` when `nvEncEncodePicture` or `nvEncLockBitstream` fails.
    fn build_encode_job(
        &self,
        slot: usize,
        mapped: *mut c_void,
        frame_id: u32,
        timestamp_us: u64,
        force_idr: bool,
        format: NvEncBufferFormat,
    ) -> Result<NvencEncodeJob, EncoderError> {
        let session = self.sessions.get(slot).expect("session exists");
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
        Ok(NvencEncodeJob {
            slot,
            handle_addr: session.handle as usize,
            bitstream_addr: session.bitstream_buffer as usize,
            mapped_addr: mapped as usize,
            width: session.width,
            height: session.height,
            api: self.api,
            frame_id,
            timestamp_us,
            input_duration: 1_000_000 / self.config.target_fps.max(1) as u64,
            force_idr,
            format,
            encode_picture,
            lock_bitstream,
            unlock_bitstream,
            get_last_error: self.lib.fns.nv_enc_get_last_error_string,
        })
    }

    #[allow(dead_code)]
    fn encode_one(
        &self,
        slot: usize,
        mapped: *mut c_void,
        frame_id: u32,
        timestamp_us: u64,
        force_idr: bool,
        format: NvEncBufferFormat,
    ) -> Result<(Bytes, u32, u32), EncodeOneError> {
        let job = self
            .build_encode_job(slot, mapped, frame_id, timestamp_us, force_idr, format)?;
        job.execute()
    }

    /// Encodes one captured GPU texture and returns one output per substream.
    ///
    /// Refuses non-D3D11 input. Clamps/crops the frame to the configured even encoder size, splits
    /// Dual-NV12 through the compute shader on Windows, ensures the session input is registered and
    /// mapped, then encodes each substream with the same frame id and timestamp. Increments the
    /// 1-based frame counter, sets `host_encode_us` to the elapsed wall-clock time (minimum 1 us)
    /// and
    /// records `(frame_id, capture_timestamp_us)` in the 256-entry `frame_timestamps` window.
    ///
    /// # Errors
    /// Returns `InvalidConfig` for non-texture input, odd Dual-NV12 dimensions or Dual-NV12 on
    /// non-Windows, or `NvencCall` when encoding fails.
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
        let force_idr = force_idr || self.force_idr_next;

        // Only complete output sets returned to the caller advance the wire sequence. Every
        // failed attempt therefore retries an id that no client could have received.
        let frame_id = self.last_emitted_frame_id.wrapping_add(1);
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

        let mut jobs = Vec::with_capacity(inputs.len());
        for (slot, (input_texture, format)) in inputs.into_iter().enumerate() {
            let mapped = match self.ensure_session_input(slot, input_texture, enc_w, enc_h, format)
            {
                Ok(mapped) => mapped,
                Err(err) => {
                    if !jobs.is_empty() {
                        self.force_idr_next = true;
                    }
                    return Err(err);
                }
            };
            let job = match self.build_encode_job(
                slot,
                mapped,
                frame_id,
                frame.capture_timestamp_us,
                force_idr,
                format,
            ) {
                Ok(job) => job,
                Err(err) => {
                    if !jobs.is_empty() {
                        self.force_idr_next = true;
                    }
                    return Err(err);
                }
            };
            jobs.push(job);
        }

        // Dispatch Dual-NV12 substreams concurrently across dual NVENC engines (e.g. RTX 5070 Ti).
        let encoded_results: Vec<(usize, Result<(Bytes, u32, u32), EncodeOneError>)> =
            if jobs.len() == 2 {
                let job0 = jobs[0];
                let job1 = jobs[1];
                std::thread::scope(|scope| {
                    let aux = scope.spawn(move || job1.execute());
                    let pri_res = job0.execute();
                    let aux_res = aux.join().unwrap_or_else(|_| {
                        Err(EncodeOneError {
                            error: EncoderError::InvalidConfig(
                                "Dual-NV12 worker thread panicked".into(),
                            ),
                            picture_submitted: true,
                        })
                    });
                    vec![(job0.slot, pri_res), (job1.slot, aux_res)]
                })
            } else {
                jobs.into_iter()
                    .map(|job| (job.slot, job.execute()))
                    .collect()
            };

        let mut any_submitted = false;
        let mut any_ok = false;
        let mut first_err: Option<EncoderError> = None;
        let mut outputs = Vec::with_capacity(encoded_results.len());
        for (slot, result) in encoded_results {
            match result {
                Ok((bitstream, picture_type, frame_avg_qp)) => {
                    any_ok = true;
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
                Err(err) => {
                    any_submitted |= err.picture_submitted;
                    if first_err.is_none() {
                        first_err = Some(err.error);
                    }
                }
            }
        }
        if let Some(err) = first_err {
            if any_submitted || any_ok {
                // Retain recovery IDR whenever either substream may have updated its DPB.
                self.force_idr_next = true;
            }
            return Err(err);
        }

        let elapsed_us = start.elapsed().as_micros() as u32;
        for output in &mut outputs {
            output.host_encode_us = elapsed_us.max(1);
        }
        self.frame_timestamps
            // Track recent timestamps for nvEncInvalidateRefFrames, bounded to 256 frames.
            .push_back((frame_id, frame.capture_timestamp_us));
        if self.frame_timestamps.len() > 256 {
            self.frame_timestamps.pop_front();
        }
        // This is the sole wire-id commit point: every configured substream has succeeded and the
        // complete vector is about to be returned to the packetizer. A recovery IDR request remains
        // pending across earlier failed attempts and is cleared only together with this commit.
        self.last_emitted_frame_id = frame_id;
        self.force_idr_next = false;
        Ok(outputs)
    }
}

// Sessions are destroyed while the NVENC library is still loaded; callers drop encoders
// before the D3D11 device (see `HostSessionEngine` field ordering).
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
        self.last_emitted_frame_id
    }

    fn set_next_frame_id(&mut self, next_frame_id: u32) {
        let previous_frame_id = next_frame_id.wrapping_sub(1);
        self.last_emitted_frame_id = previous_frame_id;
        // Timestamps are keyed by frame id; drop entries from before the rebase.
        self.frame_timestamps.clear();
    }

    /// Probes and caches driver AV1 4:4:4 support when needed, rejects an unsupported requested
    /// codec, and destroys existing sessions when the configuration changed so they are recreated
    /// on the next frame.
    fn reconfigure(&mut self, config: NvencSessionConfig) -> Result<(), EncoderError> {
        if config.codec == VideoCodec::Av1 && config.chroma == ChromaFormat::Yuv444Native {
            // Probe AV1 4:4:4 driver support at most once and reuse the result on later
            // reconfigures.
            if self.av1_444_supported.is_none() {
                self.av1_444_supported = Some(
                    probe_nvenc_driver_caps(self.device)
                        .map(|c| c.av1_444)
                        .unwrap_or(false),
                );
            }
        }
        Self::validate_driver_codec(&config, self.av1_444_supported)?;
        if config != self.config {
            // Destroy sessions so they are recreated with the new config on the next frame.
            for mut old in std::mem::take(&mut self.sessions) {
                old.destroy(&self.lib);
            }
            self.config = config;
        }
        Ok(())
    }

    fn update_rate_in_place(&mut self, target_fps: u16, max_bitrate_kbps: u32) -> bool {
        if self.config.const_qp.is_some() {
            return false;
        }
        let target_fps = target_fps.clamp(15, 360);
        let max_bitrate_kbps = max_bitrate_kbps.clamp(1_000, 500_000);
        if self.config.target_fps == target_fps && self.config.max_bitrate_kbps == max_bitrate_kbps
        {
            return true;
        }
        let mut next = self.config.clone();
        next.target_fps = target_fps;
        next.max_bitrate_kbps = max_bitrate_kbps;
        if self.sessions.is_empty() {
            self.config = next;
            return true;
        }
        let Some(reconf_fn) = self.lib.fns.nv_enc_reconfigure_encoder else {
            return false;
        };
        let mut updated_configs = Vec::with_capacity(self.sessions.len());
        for session in &self.sessions {
            let mut enc = session.encode_config;
            Self::apply_rc_overrides(&mut enc.rc_params, self.api, &next);
            let mut init = session.init_params;
            init.frame_rate_num = next.target_fps.max(1) as u32;
            init.frame_rate_den = 1;
            init.encode_config = &mut enc;
            let mut params = NvEncReconfigureParams::new(self.api, init);
            // SAFETY: `session.handle` is a live NVENC handle and `params` / `enc` stay alive for
            // the duration of the synchronous driver call.
            let st = unsafe { reconf_fn(session.handle, &mut params) };
            if st != NvEncStatus::Success as u32 {
                let err = Self::call_failed(&self.lib, session.handle, "nvEncReconfigureEncoder", st);
                debug!("live NVENC bitrate reconfigure rejected ({err}); falling back to rebuild");
                return false;
            }
            updated_configs.push((enc, {
                let mut saved = init;
                saved.encode_config = std::ptr::null_mut();
                saved
            }));
        }
        for (session, (enc, saved_init)) in self.sessions.iter_mut().zip(updated_configs) {
            session.encode_config = enc;
            session.init_params = saved_init;
        }
        self.config = next;
        true
    }

    fn encode_frame(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
    ) -> Result<Vec<EncodedFrameOutput>, EncoderError> {
        NvencHardwareEncoder::encode_frame(self, frame, force_idr)
    }

    /// Records the invalidation and calls `nvEncInvalidateRefFrames` with the remembered timestamp
    /// of
    /// `damaged_frame_id` on every active session.
    ///
    /// Returns `Ok(true)` only when every active session accepted the call. Missing entry points,
    /// frames outside the timestamp window, an empty session set and driver failures are logged
    /// and reported as `Ok(false)` so callers can request a rate-limited fallback keyframe.
    fn invalidate_reference_frames(
        &mut self,
        damaged_frame_id: u32,
        last_good_frame_id: u32,
    ) -> Result<bool, EncoderError> {
        // Record the request even when the driver call is skipped or fails.
        self.last_invalidation = Some(ReferenceInvalidationRecord {
            damaged_frame_id,
            last_good_frame_id,
        });
        let Some(invalidate) = self.lib.fns.nv_enc_invalidate_ref_frames else {
            warn!(
                damaged_frame_id,
                "nvEncInvalidateRefFrames entry point is unavailable; requesting a fallback keyframe"
            );
            return Ok(false);
        };
        let Some((_, timestamp)) = self
            .frame_timestamps
            .iter()
            .find(|(id, _)| *id == damaged_frame_id)
        else {
            warn!(
                damaged_frame_id,
                "damaged frame is outside the encoder's timestamp window; requesting a fallback keyframe"
            );
            return Ok(false);
        };
        if self.sessions.is_empty() {
            warn!(
                damaged_frame_id,
                "no active NVENC session can invalidate reference frames; requesting a fallback keyframe"
            );
            return Ok(false);
        }
        let mut all_executed = true;
        for session in &self.sessions {
            // SAFETY: Calls an NVENC entry point with the live session handle and pointers to valid
            // stack parameter blocks created by this encoder.
            let st = unsafe { invalidate(session.handle, *timestamp) };
            if st != NvEncStatus::Success as u32 {
                warn!(
                    damaged_frame_id,
                    status = st,
                    "nvEncInvalidateRefFrames failed; requesting a fallback keyframe"
                );
                all_executed = false;
            }
        }
        Ok(all_executed)
    }

    fn last_invalidation(&self) -> Option<ReferenceInvalidationRecord> {
        self.last_invalidation
    }
}

/// Deterministic cross-platform fallback encoder that emits non-decodable test bitstreams.
/// Used by `create_best_encoder` when no D3D11 device or NVENC session is available (headless,
/// non-Windows or driver failure). Emits codec-tagged payloads, honors Dual-NV12 by emitting
/// substream 0 and 1, and records reference invalidation without stalling on full IDR keyframes.
pub struct SyntheticVideoEncoder {
    /// Active encoder configuration.
    config: NvencSessionConfig,
    /// Last emitted 1-based frame id.
    next_frame_id: u32,
    /// Set by `force_keyframe`; consumed by the next encoded frame.
    force_idr_next: bool,
    /// Set by `invalidate_reference_frames`; marks the next frame as reference recovery.
    pending_ref_recovery: bool,
    /// Last invalidation request recorded for `last_invalidation`.
    last_invalidation: Option<ReferenceInvalidationRecord>,
    /// Number of invalidation requests recorded, exposed for tests.
    invalidation_count: u64,
}

impl SyntheticVideoEncoder {
    /// Creates a synthetic encoder with the given configuration and no frames emitted yet.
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

    /// Returns how many `invalidate_reference_frames` calls have been recorded.
    pub fn invalidation_count(&self) -> u64 {
        self.invalidation_count
    }

    /// Builds a deterministic test packet for one substream.
    ///
    /// Layout: codec prefix (Annex-B start code for HEVC/H.264, OBU header bytes for AV1),
    /// big-endian
    /// `frame_id`, `substream_id`, `chroma_format_idc`, reference-recovery flag, big-endian width
    /// and
    /// height, then 1024 payload bytes sampled from BGRA pixels or derived from the frame id.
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

    fn set_next_frame_id(&mut self, next_frame_id: u32) {
        // `next_frame_id` stores the last emitted id; `encode_frame` increments it first.
        self.next_frame_id = next_frame_id.wrapping_sub(1);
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

    fn update_rate_in_place(&mut self, target_fps: u16, max_bitrate_kbps: u32) -> bool {
        if self.config.const_qp.is_some() {
            return false;
        }
        self.config.target_fps = target_fps.clamp(15, 360);
        self.config.max_bitrate_kbps = max_bitrate_kbps.clamp(1_000, 500_000);
        true
    }

    /// Emits deterministic synthetic packets for substream 0, plus substream 1 in Dual-NV12 mode.
    ///
    /// The first frame and any frame after `force_keyframe`/`force_idr` are marked as keyframes;
    /// timestamps pass through unchanged and the simulated encode time is at least 150 us.
    fn encode_frame(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
    ) -> Result<Vec<EncodedFrameOutput>, EncoderError> {
        let start = Instant::now();
        self.next_frame_id = self.next_frame_id.wrapping_add(1);
        let frame_id = self.next_frame_id;
        // First frame and forced frames are keyframes; `pending_ref_recovery` only flags a recovery
        // frame.
        let forced = std::mem::replace(&mut self.force_idr_next, false);
        let is_keyframe = force_idr || forced || frame_id == 1;
        let is_ref_recovery = self.pending_ref_recovery;
        self.pending_ref_recovery = false;

        // Mirror periodic intra refresh: the first `duration` frames of every `period` frames,
        // plus the frame immediately after a reference invalidation.
        let is_intra_refresh = self.config.intra_refresh
            && (is_ref_recovery
                || (self.config.intra_refresh_period_frames > 0
                    && frame_id % self.config.intra_refresh_period_frames
                        < self.config.intra_refresh_duration_frames));

        let format_tag = self.config.format_tag();
        let primary_bytes =
            self.build_packet_bytes(frame, 0, frame_id, is_keyframe, is_ref_recovery);
        // Report a non-zero simulated encode time (floor 150 us) for host metrics.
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

    /// Records the invalidation and flags the next frame as a reference-recovery picture.
    fn invalidate_reference_frames(
        &mut self,
        damaged_frame_id: u32,
        last_good_frame_id: u32,
    ) -> Result<bool, EncoderError> {
        // Record the request even when the driver call is skipped or fails.
        self.last_invalidation = Some(ReferenceInvalidationRecord {
            damaged_frame_id,
            last_good_frame_id,
        });
        self.invalidation_count += 1;
        self.pending_ref_recovery = true;
        Ok(true)
    }

    fn last_invalidation(&self) -> Option<ReferenceInvalidationRecord> {
        self.last_invalidation
    }
}

/// Wraps `encoder` in the production lazy first-frame fallback chain.
///
/// `create` builds each replacement encoder after the lazy first-frame initialization of
/// `encoder` fails: a configuration with a confirmed 4:2:0 chain (single-stream 4:2:0 and, for
/// V2 clients, native 4:4:4 or Dual-NV12) first walks the mutually confirmed codecs recorded in
/// `negotiated_420_chain`; legacy and `from_track_config` profiles keep the fixed H.264 4:2:0
/// compatibility baseline. Production code reaches the same wrapper through
/// [`create_best_encoder_checked`]; this constructor lets host-side wrappers and tests exercise
/// the real fallback with an injected backend and factory.
pub fn wrap_with_first_frame_fallback<F>(
    encoder: Box<dyn VideoEncoderBackend>,
    create: F,
) -> Box<dyn VideoEncoderBackend>
where
    F: FnMut(NvencSessionConfig) -> Result<Box<dyn VideoEncoderBackend>, EncoderError>
        + Send
        + 'static,
{
    Box::new(first_frame_fallback::OneShotEncoder::new(
        encoder, create, false,
    ))
}

/// Selects the hardware NVENC encoder when `nvEncodeAPI64.dll` and a D3D11 device are available.
///
/// The synthetic test encoder (deterministic test bitstreams, NOT decodable video) is only
/// returned when `allow_synthetic_test` is explicitly true. Production callers receive a concrete
/// `EncoderError` instead of a synthetic payload generator.
/// Runs the production eager creation and fallback orchestration with the supplied factory.
///
/// Production [`create_best_encoder_checked`] calls this with the real NVENC/D3D11 factory.
/// Splitting out the factory lets tests drive the exact same eager fallback loop and lazy
/// first-frame wrapper with deterministic in-memory backends.
fn create_best_encoder_with_factory<F>(
    config: NvencSessionConfig,
    allow_synthetic_test: bool,
    mut create: F,
) -> Result<Box<dyn VideoEncoderBackend>, EncoderError>
where
    F: FnMut(NvencSessionConfig) -> Result<Box<dyn VideoEncoderBackend>, EncoderError>
        + Send
        + 'static,
{
    match create(config.clone()) {
        Ok(encoder) => Ok(Box::new(first_frame_fallback::OneShotEncoder::new(
            encoder, create, false,
        ))),
        Err(first_err) => {
            // Bounded fallback chain: an encoder setup failure may be specific to the negotiated
            // profile, so the next codec confirmed by both sides is tried before the terminal
            // outcome (legacy profiles end at H.264 4:2:0).
            let mut config = config;
            let mut err = first_err;
            loop {
                let Some(fallback) = config.fallback_after_first_frame_failure() else {
                    if allow_synthetic_test {
                        error!(
                            "hardware NVENC unavailable ({err}); using the explicit synthetic test encoder - the stream will NOT be decodable video"
                        );
                        return Ok(Box::new(SyntheticVideoEncoder::new(config)));
                    }
                    error!("hardware NVENC encoder unavailable: {err}");
                    return Err(err);
                };
                warn!(
                    error = %err,
                    codec = ?fallback.codec,
                    chroma = ?fallback.chroma,
                    reason = fallback.degradation_reason,
                    "first encoder setup failed; applying the next negotiated encoder fallback"
                );
                match create(fallback.clone()) {
                    Ok(encoder) => {
                        return Ok(Box::new(first_frame_fallback::OneShotEncoder::new(
                            encoder, create, false,
                        )));
                    }
                    Err(next_err) => {
                        config = fallback;
                        err = next_err;
                    }
                }
            }
        }
    }
}

pub fn create_best_encoder_checked(
    config: NvencSessionConfig,
    d3d11_device_ptr: *mut c_void,
    allow_synthetic_test: bool,
) -> Result<Box<dyn VideoEncoderBackend>, EncoderError> {
    if d3d11_device_ptr.is_null() {
        if allow_synthetic_test {
            warn!("no D3D11 device available; using the explicit synthetic test encoder");
            return Ok(Box::new(SyntheticVideoEncoder::new(config)));
        }
        return Err(EncoderError::NvencLibraryUnavailable(
            "hardware NVENC encoder unavailable: no D3D11 device".into(),
        ));
    }

    // Capture the pointer as an integer so the factory remains Send; it is used only on the track's
    // encoder thread, matching NvencHardwareEncoder's existing thread-affinity contract.
    let device = d3d11_device_ptr as usize;
    let create = move |config| {
        NvencHardwareEncoder::try_create(config, device as *mut c_void)
            .map(|encoder| Box::new(encoder) as Box<dyn VideoEncoderBackend>)
    };
    create_best_encoder_with_factory(config, allow_synthetic_test, create)
}

/// Selects the hardware NVENC encoder when `nvEncodeAPI64.dll` and a D3D11 device are available.
///
/// Production callers never receive the synthetic test encoder: when hardware encoding cannot be
/// created the returned backend reports `is_hardware() == false` and fails encoding with the
/// concrete error, so callers such as the desktop backend fall back to a decodable software path
/// instead of streaming synthetic payloads. Use [`create_best_encoder_checked`] with an explicit
/// test mode to opt into the synthetic encoder.
pub fn create_best_encoder(
    config: NvencSessionConfig,
    d3d11_device_ptr: *mut c_void,
) -> Box<dyn VideoEncoderBackend> {
    match create_best_encoder_checked(config.clone(), d3d11_device_ptr, false) {
        Ok(encoder) => encoder,
        Err(err) => Box::new(UnavailableEncoder {
            config,
            error: err.to_string(),
        }),
    }
}

/// Backend placeholder returned by [`create_best_encoder`] when hardware NVENC is unavailable.
///
/// It never produces synthetic payloads: `is_hardware()` is false and `encode_frame` returns the
/// stored concrete error.
struct UnavailableEncoder {
    config: NvencSessionConfig,
    error: String,
}

impl VideoEncoderBackend for UnavailableEncoder {
    fn config(&self) -> &NvencSessionConfig {
        &self.config
    }

    fn backend_name(&self) -> &'static str {
        "unavailable"
    }

    fn last_frame_id(&self) -> u32 {
        0
    }

    fn set_next_frame_id(&mut self, _next_frame_id: u32) {}

    fn reconfigure(&mut self, _config: NvencSessionConfig) -> Result<(), EncoderError> {
        Err(EncoderError::NvencLibraryUnavailable(self.error.clone()))
    }

    fn encode_frame(
        &mut self,
        _frame: &CapturedFrame,
        _force_idr: bool,
    ) -> Result<Vec<EncodedFrameOutput>, EncoderError> {
        Err(EncoderError::NvencLibraryUnavailable(self.error.clone()))
    }

    fn invalidate_reference_frames(
        &mut self,
        _damaged_frame_id: u32,
        _last_good_frame_id: u32,
    ) -> Result<bool, EncoderError> {
        Ok(false)
    }

    fn last_invalidation(&self) -> Option<ReferenceInvalidationRecord> {
        None
    }
}

#[cfg(test)]
mod e10_tests;
#[cfg(test)]
mod f06_tests;

#[cfg(test)]
mod rc_tests {
    use super::*;

    #[test]
    fn constrained_low_bitrate_uses_capped_vbr_with_45_percent_headroom_and_aq() {
        let gpu = GpuCapabilityProfile::rtx_5070_ti();
        let caps = ClientCodecCaps {
            supports_hevc_444_hw: false,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: false,
            supports_hdr10: false,
            max_refresh_hz: 60,
            supports_420: Some(Chroma420Caps {
                h264: true,
                hevc: true,
                av1: true,
            }),
        };
        let cfg = NvencSessionConfig::negotiate(
            &gpu,
            &caps,
            EncodeQualityMode::AdaptiveWan,
            1920,
            1080,
            60,
            16_000,
        );
        // SAFETY: POD struct zero-init for parameter verification only.
        let mut rc: NvEncRcParams = unsafe { std::mem::zeroed() };
        NvencHardwareEncoder::apply_rc_overrides(&mut rc, NvencApiVersion::SDK_13_1, &cfg);
        assert_eq!(rc.rate_control_mode, NV_ENC_PARAMS_RC_VBR);
        assert_eq!(rc.average_bit_rate, 16_000_000);
        assert_eq!(rc.max_bit_rate, 23_200_000);
        assert_eq!(rc.vbv_buffer_size, 1_066_666);
        assert_eq!(rc.vbv_initial_delay, 1_066_666);
        assert_eq!(rc.low_delay_key_frame_scale, 2);
        assert_ne!(rc.flags & rc_flags::ZERO_REORDER_DELAY, 0);
        assert_ne!(rc.flags & rc_flags::ENABLE_AQ, 0);
        assert_eq!((rc.flags >> rc_flags::AQ_STRENGTH_SHIFT) & 0xF, 6);
    }

    #[test]
    fn synthetic_encoder_updates_rate_in_place_without_const_qp() {
        let gpu = GpuCapabilityProfile::rtx_5070_ti();
        let caps = ClientCodecCaps {
            supports_hevc_444_hw: false,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: false,
            supports_hdr10: false,
            max_refresh_hz: 120,
            supports_420: Some(Chroma420Caps {
                h264: true,
                hevc: true,
                av1: true,
            }),
        };
        let cfg = NvencSessionConfig::negotiate(
            &gpu,
            &caps,
            EncodeQualityMode::AdaptiveWan,
            2560,
            1440,
            120,
            16_000,
        );
        let mut enc = SyntheticVideoEncoder::new(cfg);
        assert!(enc.update_rate_in_place(144, 20_000));
        assert_eq!(enc.config().target_fps, 144);
        assert_eq!(enc.config().max_bitrate_kbps, 20_000);
    }
}
