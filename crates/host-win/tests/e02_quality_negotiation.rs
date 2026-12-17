use prismadesk_host::{
    ClientCodecCaps, GpuCapabilityProfile, NvEncPresetTier, NvEncTuningInfo, NvencSessionConfig,
};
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
        supports_420: None,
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
fn gdi_h264_420_lossless_requests_report_adaptive() {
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
        EncodeQualityMode::AdaptiveWan
    );
}

#[test]
fn visual_lossless_420_reports_adaptive_with_reason_for_all_codecs() {
    for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
        assert_eq!(
            NvencSessionConfig::actual_quality_mode(
                codec,
                ChromaFormat::Yuv420,
                EncodeQualityMode::VisualLossless444,
            ),
            EncodeQualityMode::AdaptiveWan,
            "{codec:?}"
        );

        let track = VideoTrackConfig {
            track_id: 1,
            target_id: 1,
            codec,
            chroma: ChromaFormat::Yuv420,
            bit_depth: ColorBitDepth::Bit8Sdr,
            quality_mode: EncodeQualityMode::VisualLossless444,
            width: 1920,
            height: 1080,
            target_fps: 60,
            max_bitrate_kbps: 40_000,
            intra_refresh: true,
        };
        let degraded = NvencSessionConfig::from_track_config(&track);
        assert_eq!(
            degraded.quality_mode,
            EncodeQualityMode::AdaptiveWan,
            "{codec:?}"
        );
        assert_eq!(
            degraded.requested_quality_mode,
            EncodeQualityMode::VisualLossless444,
            "{codec:?}"
        );
        assert!(
            degraded
                .degradation_reason
                .is_some_and(|reason| reason.contains("4:4:4") && reason.contains("adaptive")),
            "{codec:?}: expected an explicit degradation reason"
        );
        assert_eq!(degraded.preset, NvEncPresetTier::P1, "{codec:?}");
        assert_eq!(
            degraded.tuning_info,
            NvEncTuningInfo::UltraLowLatency,
            "{codec:?}"
        );
        assert_eq!(degraded.const_qp, None, "{codec:?}");
        assert_eq!(degraded.chroma_format_idc, 1, "{codec:?}");
        assert!(!degraded.dual_nv12_mode, "{codec:?}");

        // The reported tier must match the settings actually applied on the 4:2:0 path.
        let adaptive = NvencSessionConfig::from_track_config(&VideoTrackConfig {
            quality_mode: EncodeQualityMode::AdaptiveWan,
            ..track
        });
        assert_eq!(degraded.preset, adaptive.preset, "{codec:?}");
        assert_eq!(degraded.tuning_info, adaptive.tuning_info, "{codec:?}");
        assert_eq!(degraded.const_qp, adaptive.const_qp, "{codec:?}");
        assert_eq!(
            degraded.chroma_format_idc, adaptive.chroma_format_idc,
            "{codec:?}"
        );
        assert_eq!(
            degraded.dual_nv12_mode, adaptive.dual_nv12_mode,
            "{codec:?}"
        );
    }
}

#[test]
fn visual_lossless_420_negotiation_reports_adaptive_and_keeps_request() {
    let cfg = NvencSessionConfig::negotiate(
        &GpuCapabilityProfile::rtx_5070_ti(),
        &ClientCodecCaps::default(),
        EncodeQualityMode::VisualLossless444,
        1920,
        1080,
        60,
        40_000,
    );
    assert_eq!(cfg.codec, VideoCodec::H264);
    assert_eq!(cfg.chroma, ChromaFormat::Yuv420);
    assert_eq!(cfg.quality_mode, EncodeQualityMode::AdaptiveWan);
    assert_eq!(
        cfg.requested_quality_mode,
        EncodeQualityMode::VisualLossless444
    );
    assert!(
        cfg.degradation_reason
            .is_some_and(|reason| reason.contains("4:2:0") && reason.contains("4:4:4"))
    );
    assert_eq!(cfg.const_qp, None);
    assert_eq!(cfg.tuning_info, NvEncTuningInfo::UltraLowLatency);
}

#[test]
fn adaptive_wan_stays_adaptive_for_every_codec_and_chroma() {
    for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
        for chroma in [
            ChromaFormat::Yuv444Native,
            ChromaFormat::Yuv444DualNv12,
            ChromaFormat::Yuv420,
            ChromaFormat::LosslessDirtyTile,
        ] {
            assert_eq!(
                NvencSessionConfig::actual_quality_mode(
                    codec,
                    chroma,
                    EncodeQualityMode::AdaptiveWan,
                ),
                EncodeQualityMode::AdaptiveWan,
                "{codec:?}/{chroma:?}"
            );
            let track = VideoTrackConfig {
                track_id: 1,
                target_id: 1,
                codec,
                chroma,
                bit_depth: ColorBitDepth::Bit8Sdr,
                quality_mode: EncodeQualityMode::AdaptiveWan,
                width: 1920,
                height: 1080,
                target_fps: 60,
                max_bitrate_kbps: 40_000,
                intra_refresh: true,
            };
            let cfg = NvencSessionConfig::from_track_config(&track);
            assert_eq!(
                cfg.quality_mode,
                EncodeQualityMode::AdaptiveWan,
                "{codec:?}/{chroma:?}"
            );
            assert_eq!(
                cfg.requested_quality_mode,
                EncodeQualityMode::AdaptiveWan,
                "{codec:?}/{chroma:?}"
            );
            assert_eq!(cfg.degradation_reason, None, "{codec:?}/{chroma:?}");
        }
    }
}

#[test]
fn visual_lossless_444_stays_visual_lossless_for_444_chroma() {
    for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
        for chroma in [ChromaFormat::Yuv444Native, ChromaFormat::Yuv444DualNv12] {
            assert_eq!(
                NvencSessionConfig::actual_quality_mode(
                    codec,
                    chroma,
                    EncodeQualityMode::VisualLossless444,
                ),
                EncodeQualityMode::VisualLossless444,
                "{codec:?}/{chroma:?}"
            );
            let track = VideoTrackConfig {
                track_id: 1,
                target_id: 1,
                codec,
                chroma,
                bit_depth: ColorBitDepth::Bit8Sdr,
                quality_mode: EncodeQualityMode::VisualLossless444,
                width: 1920,
                height: 1080,
                target_fps: 60,
                max_bitrate_kbps: 40_000,
                intra_refresh: true,
            };
            let cfg = NvencSessionConfig::from_track_config(&track);
            assert_eq!(
                cfg.quality_mode,
                EncodeQualityMode::VisualLossless444,
                "{codec:?}/{chroma:?}"
            );
            assert_eq!(
                cfg.requested_quality_mode,
                EncodeQualityMode::VisualLossless444,
                "{codec:?}/{chroma:?}"
            );
            assert_eq!(cfg.degradation_reason, None, "{codec:?}/{chroma:?}");
        }
    }

    // Negotiation keeps native HEVC 4:4:4 and Dual-NV12 at the visual tier with no reason.
    let native = NvencSessionConfig::negotiate(
        &GpuCapabilityProfile::rtx_5070_ti(),
        &caps(true, true),
        EncodeQualityMode::VisualLossless444,
        1920,
        1080,
        60,
        40_000,
    );
    assert_eq!(native.codec, VideoCodec::Hevc);
    assert_eq!(native.chroma, ChromaFormat::Yuv444Native);
    assert_eq!(native.quality_mode, EncodeQualityMode::VisualLossless444);
    assert_eq!(native.degradation_reason, None);

    let dual = NvencSessionConfig::negotiate(
        &GpuCapabilityProfile::rtx_5070_ti(),
        &caps(false, true),
        EncodeQualityMode::VisualLossless444,
        1920,
        1080,
        60,
        40_000,
    );
    assert_eq!(dual.codec, VideoCodec::H264);
    assert_eq!(dual.chroma, ChromaFormat::Yuv444DualNv12);
    assert_eq!(dual.quality_mode, EncodeQualityMode::VisualLossless444);
    assert_eq!(dual.degradation_reason, None);
}
