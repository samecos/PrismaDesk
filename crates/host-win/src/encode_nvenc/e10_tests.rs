//! E10 regression tests for capability-bounded driver profile selection.

use super::*;

fn h264_420_config() -> NvencSessionConfig {
    NvencSessionConfig::negotiate(
        &GpuCapabilityProfile::rtx_5070_ti(),
        &ClientCodecCaps::default(),
        EncodeQualityMode::AdaptiveWan,
        1920,
        1080,
        60,
        40_000,
    )
}

fn av1_444_config() -> NvencSessionConfig {
    NvencSessionConfig::negotiate(
        &GpuCapabilityProfile::rtx_5070_ti(),
        &ClientCodecCaps {
            supports_av1_444_hw: true,
            ..ClientCodecCaps::default()
        },
        EncodeQualityMode::VisualLossless444,
        1920,
        1080,
        60,
        40_000,
    )
}

#[test]
fn e10_create_h264_rejection_has_no_cross_codec_candidate() {
    let config = h264_420_config();
    let candidates = NvencHardwareEncoder::driver_creation_candidates(config.clone(), None)
        .expect("valid H.264");
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].codec, VideoCodec::H264);
    assert_eq!(candidates[0].chroma, ChromaFormat::Yuv420);
    assert!(
        config.fallback_after_first_frame_failure().is_none(),
        "terminal H.264 must not gain an AV1/HEVC retry when the driver rejects it"
    );
}

#[test]
fn e10_create_av1_444_rejection_does_not_substitute_hevc() {
    let config = av1_444_config();
    let err = NvencHardwareEncoder::driver_creation_candidates(config.clone(), Some(false))
        .expect_err("unsupported AV1 4:4:4 must be rejected");
    assert!(matches!(err, EncoderError::InvalidConfig(_)));
    assert_eq!(config.codec, VideoCodec::Av1);
    assert_eq!(config.chroma, ChromaFormat::Yuv444Native);
}

#[test]
fn e10_reconfigure_av1_444_rejection_does_not_substitute_hevc() {
    let config = av1_444_config();
    let err = NvencHardwareEncoder::validate_driver_codec(&config, Some(false))
        .expect_err("reconfigure must not silently change AV1 to HEVC");
    assert!(matches!(err, EncoderError::InvalidConfig(_)));
    NvencHardwareEncoder::validate_driver_codec(&config, Some(true))
        .expect("the requested AV1 profile remains valid when supported");
    assert_eq!(config.codec, VideoCodec::Av1);
    assert_eq!(config.chroma, ChromaFormat::Yuv444Native);
}
