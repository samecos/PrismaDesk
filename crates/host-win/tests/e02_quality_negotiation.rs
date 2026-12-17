use prismadesk_host::{ClientCodecCaps, GpuCapabilityProfile, NvEncTuningInfo, NvencSessionConfig};
use prismadesk_proto::{
    ChromaFormat, ColorBitDepth, EncodeQualityMode, VideoCodec, VideoTrackConfig,
};

fn caps(native_hevc_444: bool, dual_nv12: bool) -> ClientCodecCaps {
    ClientCodecCaps {
        supports_hevc_444_hw: native_hevc_444,
        supports_av1_444_hw: false,
        supports_dual_nv12_shader: dual_nv12,
        supports_hdr10: false,
        max_refresh_hz: 120,
    }
}

fn negotiate(client: &ClientCodecCaps) -> NvencSessionConfig {
    NvencSessionConfig::negotiate(
        &GpuCapabilityProfile::rtx_5070_ti(),
        client,
        EncodeQualityMode::HardwareLossless,
        1920,
        1080,
        60,
        70_000,
    )
}

#[test]
fn hardware_lossless_capability_matrix_reports_actual_encoding() {
    let native = negotiate(&caps(true, true));
    assert_eq!(native.codec, VideoCodec::Hevc);
    assert_eq!(native.chroma, ChromaFormat::Yuv444Native);
    assert_eq!(native.quality_mode, EncodeQualityMode::HardwareLossless);
    assert_eq!(
        native.requested_quality_mode,
        EncodeQualityMode::HardwareLossless
    );
    assert_eq!(native.degradation_reason, None);
    assert_eq!(native.const_qp, Some(0));
    assert_eq!(native.tuning_info, NvEncTuningInfo::Lossless);

    let dual = negotiate(&caps(false, true));
    assert_eq!(dual.chroma, ChromaFormat::Yuv444DualNv12);
    assert_eq!(dual.quality_mode, EncodeQualityMode::VisualLossless444);
    assert_eq!(
        dual.requested_quality_mode,
        EncodeQualityMode::HardwareLossless
    );
    assert!(
        dual.degradation_reason
            .is_some_and(|r| r.contains("Dual-NV12"))
    );
    assert_eq!(dual.const_qp, None);
    assert_eq!(dual.tuning_info, NvEncTuningInfo::UltraLowLatency);

    let single_420 = negotiate(&caps(false, false));
    assert_eq!(single_420.chroma, ChromaFormat::Yuv420);
    assert_eq!(single_420.quality_mode, EncodeQualityMode::AdaptiveWan);
    assert_eq!(
        single_420.requested_quality_mode,
        EncodeQualityMode::HardwareLossless
    );
    assert!(
        single_420
            .degradation_reason
            .is_some_and(|r| r.contains("4:2:0"))
    );
    assert_eq!(single_420.const_qp, None);
    assert_eq!(single_420.tuning_info, NvEncTuningInfo::UltraLowLatency);
}

#[test]
fn lossy_track_profiles_do_not_reenable_lossless_qp() {
    for (codec, chroma, expected_quality) in [
        (
            VideoCodec::Hevc,
            ChromaFormat::Yuv444DualNv12,
            EncodeQualityMode::VisualLossless444,
        ),
        (
            VideoCodec::Hevc,
            ChromaFormat::Yuv420,
            EncodeQualityMode::AdaptiveWan,
        ),
        (
            VideoCodec::H264,
            ChromaFormat::Yuv420,
            EncodeQualityMode::AdaptiveWan,
        ),
    ] {
        let track = VideoTrackConfig {
            track_id: 1,
            target_id: 1,
            codec,
            chroma,
            bit_depth: ColorBitDepth::Bit8Sdr,
            quality_mode: EncodeQualityMode::HardwareLossless,
            width: 1920,
            height: 1080,
            target_fps: 60,
            max_bitrate_kbps: 70_000,
            intra_refresh: true,
        };
        let cfg = NvencSessionConfig::from_track_config(&track);
        assert_eq!(cfg.quality_mode, expected_quality, "{codec:?}/{chroma:?}");
        assert_eq!(
            cfg.requested_quality_mode,
            EncodeQualityMode::HardwareLossless
        );
        assert!(cfg.degradation_reason.is_some(), "{codec:?}/{chroma:?}");
        assert_eq!(cfg.const_qp, None, "{codec:?}/{chroma:?}");
        assert_eq!(
            cfg.tuning_info,
            NvEncTuningInfo::UltraLowLatency,
            "{codec:?}/{chroma:?}"
        );
    }
}

#[test]
fn gdi_h264_420_lossless_request_reports_adaptive_lossy() {
    assert_eq!(
        NvencSessionConfig::actual_quality_mode(
            VideoCodec::H264,
            ChromaFormat::Yuv420,
            EncodeQualityMode::HardwareLossless,
        ),
        EncodeQualityMode::AdaptiveWan
    );
    assert_eq!(
        NvencSessionConfig::actual_quality_mode(
            VideoCodec::H264,
            ChromaFormat::Yuv420,
            EncodeQualityMode::VisualLossless444,
        ),
        EncodeQualityMode::VisualLossless444
    );
}
