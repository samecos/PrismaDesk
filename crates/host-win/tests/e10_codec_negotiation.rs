use prismadesk_host::{ClientCodecCaps, GpuCapabilityProfile, NvencSessionConfig};
use prismadesk_proto::{ChromaFormat, EncodeQualityMode, VideoCodec};

#[derive(Clone, Copy)]
struct ClientProfile {
    name: &'static str,
    hevc_444: bool,
    av1_444: bool,
    dual_nv12: bool,
}

fn negotiate(profile: ClientProfile, mode: EncodeQualityMode) -> NvencSessionConfig {
    NvencSessionConfig::negotiate(
        &GpuCapabilityProfile::rtx_5070_ti(),
        &ClientCodecCaps {
            supports_hevc_444_hw: profile.hevc_444,
            supports_av1_444_hw: profile.av1_444,
            supports_dual_nv12_shader: profile.dual_nv12,
            supports_hdr10: false,
            max_refresh_hz: 120,
        },
        mode,
        1920,
        1080,
        60,
        40_000,
    )
}

#[test]
fn e10_capability_matrix_selects_decodable_first_frame() {
    let profiles = [
        ClientProfile {
            name: "H264 only",
            hevc_444: false,
            av1_444: false,
            dual_nv12: false,
        },
        ClientProfile {
            name: "H264 Dual-NV12",
            hevc_444: false,
            av1_444: false,
            dual_nv12: true,
        },
        // The legacy wire cannot distinguish HEVC 4:2:0-only from H.264-only. Both must therefore
        // use the mutually known H.264 profile instead of guessing from the shader bit.
        ClientProfile {
            name: "HEVC 420 on legacy wire",
            hevc_444: false,
            av1_444: false,
            dual_nv12: false,
        },
        ClientProfile {
            name: "native 444",
            hevc_444: true,
            av1_444: true,
            dual_nv12: true,
        },
    ];
    let modes = [
        EncodeQualityMode::HardwareLossless,
        EncodeQualityMode::VisualLossless444,
        EncodeQualityMode::AdaptiveWan,
    ];

    for profile in profiles {
        for mode in modes {
            let cfg = negotiate(profile, mode);
            println!(
                "{} | {mode:?} => {:?} | {:?} | actual {:?}",
                profile.name, cfg.codec, cfg.chroma, cfg.quality_mode
            );
            assert_eq!(cfg.requested_quality_mode, mode);
            match (profile.hevc_444 || profile.av1_444, profile.dual_nv12) {
                (false, false) => {
                    assert_eq!(cfg.codec, VideoCodec::H264, "{} / {mode:?}", profile.name);
                    assert_eq!(
                        cfg.chroma,
                        ChromaFormat::Yuv420,
                        "{} / {mode:?}",
                        profile.name
                    );
                    assert!(!cfg.dual_nv12_mode);
                }
                (false, true) => {
                    assert_eq!(cfg.codec, VideoCodec::H264, "{} / {mode:?}", profile.name);
                    assert_eq!(
                        cfg.chroma,
                        ChromaFormat::Yuv444DualNv12,
                        "{} / {mode:?}",
                        profile.name
                    );
                    assert!(cfg.dual_nv12_mode);
                }
                (true, _) => {
                    assert_eq!(
                        cfg.chroma,
                        ChromaFormat::Yuv444Native,
                        "{} / {mode:?}",
                        profile.name
                    );
                    let expected = if mode == EncodeQualityMode::HardwareLossless {
                        VideoCodec::Hevc
                    } else {
                        VideoCodec::Av1
                    };
                    assert_eq!(cfg.codec, expected, "{} / {mode:?}", profile.name);
                }
            }
        }
    }
}

#[test]
fn e10_legacy_client_without_capabilities_gets_h264() {
    for mode in [
        EncodeQualityMode::HardwareLossless,
        EncodeQualityMode::VisualLossless444,
        EncodeQualityMode::AdaptiveWan,
    ] {
        let cfg = NvencSessionConfig::negotiate(
            &GpuCapabilityProfile::rtx_5070_ti(),
            &ClientCodecCaps::default(),
            mode,
            1920,
            1080,
            60,
            40_000,
        );
        assert_eq!(cfg.codec, VideoCodec::H264, "legacy / {mode:?}");
        assert_eq!(cfg.chroma, ChromaFormat::Yuv420, "legacy / {mode:?}");
        assert!(!cfg.dual_nv12_mode);
    }
}

#[test]
fn e10_first_frame_failure_falls_back_once_with_a_reason() {
    let dual = negotiate(
        ClientProfile {
            name: "H264 Dual-NV12",
            hevc_444: false,
            av1_444: false,
            dual_nv12: true,
        },
        EncodeQualityMode::AdaptiveWan,
    );
    let fallback = dual
        .fallback_after_first_frame_failure()
        .expect("the incompatible stream gets one compatibility retry");
    assert_eq!(fallback.codec, VideoCodec::H264);
    assert_eq!(fallback.chroma, ChromaFormat::Yuv420);
    assert!(!fallback.dual_nv12_mode);
    assert_eq!(
        fallback.requested_quality_mode,
        EncodeQualityMode::AdaptiveWan
    );
    assert!(
        fallback
            .degradation_reason
            .is_some_and(|reason| reason.contains("first frame") && reason.contains("once"))
    );
    assert!(
        fallback.fallback_after_first_frame_failure().is_none(),
        "the terminal H.264 profile must not trigger another rebuild"
    );
}
