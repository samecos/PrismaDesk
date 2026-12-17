use prismadesk_host::{ClientCodecCaps, GpuCapabilityProfile, NvencSessionConfig};
use prismadesk_proto::{
    Chroma420Caps, ChromaFormat, ColorBitDepth, EncodeQualityMode, VideoCodec, VideoTrackConfig,
};

#[derive(Clone, Copy)]
struct ClientProfile {
    name: &'static str,
    hevc_444: bool,
    av1_444: bool,
    dual_nv12: bool,
    supports_420: Option<Chroma420Caps>,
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
            supports_420: profile.supports_420,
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
            supports_420: Some(Chroma420Caps {
                h264: true,
                hevc: false,
                av1: false,
            }),
        },
        ClientProfile {
            name: "H264 Dual-NV12",
            hevc_444: false,
            av1_444: false,
            dual_nv12: true,
            supports_420: Some(Chroma420Caps {
                h264: true,
                hevc: false,
                av1: false,
            }),
        },
        ClientProfile {
            name: "HEVC 420 only",
            hevc_444: false,
            av1_444: false,
            dual_nv12: false,
            supports_420: Some(Chroma420Caps {
                h264: false,
                hevc: true,
                av1: false,
            }),
        },
        ClientProfile {
            name: "native 444",
            hevc_444: true,
            av1_444: true,
            dual_nv12: true,
            supports_420: None,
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
                "{} | {mode:?} => {:?} | {:?} | actual {:?} | reason {:?}",
                profile.name, cfg.codec, cfg.chroma, cfg.quality_mode, cfg.degradation_reason
            );
            assert_eq!(cfg.requested_quality_mode, mode);
            match profile.name {
                "H264 only" => {
                    assert_eq!(cfg.codec, VideoCodec::H264, "{} / {mode:?}", profile.name);
                    assert_eq!(cfg.chroma, ChromaFormat::Yuv420, "{} / {mode:?}", profile.name);
                    assert!(!cfg.dual_nv12_mode);
                    assert_eq!(cfg.quality_mode, EncodeQualityMode::AdaptiveWan);
                    if mode == EncodeQualityMode::AdaptiveWan {
                        assert_eq!(cfg.degradation_reason, None);
                    } else {
                        assert!(
                            cfg.degradation_reason.is_some(),
                            "{} / {mode:?}",
                            profile.name
                        );
                    }
                }
                "H264 Dual-NV12" => {
                    assert_eq!(cfg.codec, VideoCodec::H264, "{} / {mode:?}", profile.name);
                    assert_eq!(
                        cfg.chroma,
                        ChromaFormat::Yuv444DualNv12,
                        "{} / {mode:?}",
                        profile.name
                    );
                    assert!(cfg.dual_nv12_mode);
                    let expected = if mode == EncodeQualityMode::HardwareLossless {
                        EncodeQualityMode::VisualLossless444
                    } else {
                        mode
                    };
                    assert_eq!(cfg.quality_mode, expected, "{} / {mode:?}", profile.name);
                    if mode == EncodeQualityMode::HardwareLossless {
                        assert!(cfg.degradation_reason.is_some());
                    } else {
                        assert_eq!(cfg.degradation_reason, None);
                    }
                }
                "HEVC 420 only" => {
                    assert_eq!(cfg.codec, VideoCodec::Hevc, "{} / {mode:?}", profile.name);
                    assert_ne!(cfg.codec, VideoCodec::H264, "{} / {mode:?}", profile.name);
                    assert_eq!(cfg.chroma, ChromaFormat::Yuv420, "{} / {mode:?}", profile.name);
                    assert!(!cfg.dual_nv12_mode);
                    assert_eq!(cfg.quality_mode, EncodeQualityMode::AdaptiveWan);
                    if mode == EncodeQualityMode::AdaptiveWan {
                        assert_eq!(cfg.degradation_reason, None);
                    } else {
                        assert!(
                            cfg.degradation_reason
                                .is_some_and(|reason| reason.contains("4:2:0")),
                            "{} / {mode:?}: expected an explicit 4:2:0 fallback reason",
                            profile.name
                        );
                    }
                }
                "native 444" => {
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
                    assert_eq!(cfg.degradation_reason, None);
                }
                other => panic!("unexpected profile {other}"),
            }
        }
    }
}

#[test]
fn e10_420_preferences_use_the_client_host_intersection() {
    let all_420 = Some(Chroma420Caps {
        h264: true,
        hevc: true,
        av1: true,
    });
    let single = ClientProfile {
        name: "all 420",
        hevc_444: false,
        av1_444: false,
        dual_nv12: false,
        supports_420: all_420,
    };

    // AdaptiveWan single-stream 4:2:0 prefers AV1 -> HEVC -> H.264.
    let adaptive = negotiate(single, EncodeQualityMode::AdaptiveWan);
    assert_eq!(adaptive.codec, VideoCodec::Av1);
    assert_eq!(adaptive.chroma, ChromaFormat::Yuv420);

    // Lossless/visual-lossless 4:2:0 fallback prefers HEVC -> H.264 -> AV1.
    let lossless_420 = negotiate(single, EncodeQualityMode::HardwareLossless);
    assert_eq!(lossless_420.codec, VideoCodec::Hevc);
    assert_eq!(lossless_420.chroma, ChromaFormat::Yuv420);

    // Dual-NV12 substreams prefer H.264 -> HEVC -> AV1 inside the intersection.
    let dual = negotiate(
        ClientProfile {
            dual_nv12: true,
            ..single
        },
        EncodeQualityMode::VisualLossless444,
    );
    assert_eq!(dual.codec, VideoCodec::H264);
    assert_eq!(dual.chroma, ChromaFormat::Yuv444DualNv12);
    assert!(dual.dual_nv12_mode);

    let dual_hevc = negotiate(
        ClientProfile {
            name: "dual hevc",
            hevc_444: false,
            av1_444: false,
            dual_nv12: true,
            supports_420: Some(Chroma420Caps {
                h264: false,
                hevc: true,
                av1: true,
            }),
        },
        EncodeQualityMode::VisualLossless444,
    );
    assert_eq!(dual_hevc.codec, VideoCodec::Hevc);
    assert_eq!(dual_hevc.chroma, ChromaFormat::Yuv444DualNv12);
    assert!(dual_hevc.dual_nv12_mode);
}

#[test]
fn e10_empty_420_intersection_falls_back_to_h264_with_explicit_reason() {
    let caps = Some(Chroma420Caps {
        h264: false,
        hevc: false,
        av1: false,
    });
    let profile = ClientProfile {
        name: "no common 420",
        hevc_444: false,
        av1_444: false,
        dual_nv12: false,
        supports_420: caps,
    };
    for mode in [
        EncodeQualityMode::HardwareLossless,
        EncodeQualityMode::VisualLossless444,
        EncodeQualityMode::AdaptiveWan,
    ] {
        let cfg = negotiate(profile, mode);
        assert_eq!(cfg.codec, VideoCodec::H264, "{mode:?}");
        assert_eq!(cfg.chroma, ChromaFormat::Yuv420, "{mode:?}");
        assert!(!cfg.dual_nv12_mode, "{mode:?}");
        assert_eq!(cfg.quality_mode, EncodeQualityMode::AdaptiveWan, "{mode:?}");
        assert!(
            cfg.degradation_reason
                .is_some_and(|reason| reason.contains("no codec in common")),
            "{mode:?}: {:?}",
            cfg.degradation_reason
        );
    }

    // A dual-shader client with an empty substream intersection falls back to single-stream 4:2:0.
    let dual = negotiate(
        ClientProfile {
            dual_nv12: true,
            ..profile
        },
        EncodeQualityMode::VisualLossless444,
    );
    assert_eq!(dual.codec, VideoCodec::H264);
    assert_eq!(dual.chroma, ChromaFormat::Yuv420);
    assert!(!dual.dual_nv12_mode);
    assert!(
        dual.degradation_reason
            .is_some_and(|reason| reason.contains("no codec in common"))
    );
}

#[test]
fn e10_host_av1_420_support_bounds_the_intersection() {
    let caps = Some(Chroma420Caps {
        h264: false,
        hevc: false,
        av1: true,
    });
    let profile = ClientProfile {
        name: "AV1 420 only",
        hevc_444: false,
        av1_444: false,
        dual_nv12: false,
        supports_420: caps,
    };
    let av1 = negotiate(profile, EncodeQualityMode::AdaptiveWan);
    assert_eq!(av1.codec, VideoCodec::Av1);
    assert_eq!(av1.chroma, ChromaFormat::Yuv420);

    // Pascal has no AV1 4:2:0 encoder: the empty intersection degrades to H.264 with a reason.
    let pascal = GpuCapabilityProfile::detect_from_adapter_name("NVIDIA GeForce GTX 1080");
    let cfg = NvencSessionConfig::negotiate(
        &pascal,
        &ClientCodecCaps {
            supports_420: caps,
            ..ClientCodecCaps::default()
        },
        EncodeQualityMode::AdaptiveWan,
        1920,
        1080,
        60,
        40_000,
    );
    assert_eq!(cfg.codec, VideoCodec::H264);
    assert_eq!(cfg.chroma, ChromaFormat::Yuv420);
    assert!(
        cfg.degradation_reason
            .is_some_and(|reason| reason.contains("no codec in common"))
    );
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
            supports_420: None,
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

#[test]
fn e10_h264_undecodable_client_disables_first_frame_fallback_on_every_path() {
    let hevc_only = Some(Chroma420Caps {
        h264: false,
        hevc: true,
        av1: false,
    });
    let modes = [
        EncodeQualityMode::HardwareLossless,
        EncodeQualityMode::VisualLossless444,
        EncodeQualityMode::AdaptiveWan,
    ];

    // Single-stream HEVC 4:2:0.
    let single = ClientProfile {
        name: "HEVC 420 only",
        hevc_444: false,
        av1_444: false,
        dual_nv12: false,
        supports_420: hevc_only,
    };
    for mode in modes {
        let cfg = negotiate(single, mode);
        assert_eq!(cfg.codec, VideoCodec::Hevc, "{mode:?}");
        assert_eq!(cfg.chroma, ChromaFormat::Yuv420, "{mode:?}");
        assert!(!cfg.allow_h264_fallback, "{mode:?}");
        assert!(
            cfg.fallback_after_first_frame_failure().is_none(),
            "a client that cannot decode H.264 has no first-frame retry / {mode:?}"
        );
    }

    // Dual-NV12 substream path.
    let dual = ClientProfile {
        dual_nv12: true,
        ..single
    };
    for mode in modes {
        let cfg = negotiate(dual, mode);
        assert_eq!(cfg.codec, VideoCodec::Hevc, "{mode:?}");
        assert_eq!(cfg.chroma, ChromaFormat::Yuv444DualNv12, "{mode:?}");
        assert!(cfg.dual_nv12_mode, "{mode:?}");
        assert!(!cfg.allow_h264_fallback, "{mode:?}");
        // Dual-NV12 HEVC and single-stream HEVC 4:2:0 are distinct pipelines; the confirmed
        // 4:2:0 codec is tried instead of H.264, and the chain is terminal because H.264 is refused.
        let fallback = cfg
            .fallback_after_first_frame_failure()
            .expect("dual-NV12 HEVC falls back to the confirmed HEVC 4:2:0 profile");
        assert_eq!(fallback.codec, VideoCodec::Hevc, "{mode:?}");
        assert_eq!(fallback.chroma, ChromaFormat::Yuv420, "{mode:?}");
        assert!(!fallback.dual_nv12_mode, "{mode:?}");
        assert!(!fallback.allow_h264_fallback, "{mode:?}");
        assert_ne!(
            fallback.codec,
            VideoCodec::H264,
            "a client that cannot decode H.264 must never receive an H.264 fallback / {mode:?}"
        );
        assert!(
            fallback.fallback_after_first_frame_failure().is_none(),
            "the confirmed HEVC 4:2:0 fallback is terminal without H.264 / {mode:?}"
        );
    }

    // Native 4:4:4 path.
    let native = ClientProfile {
        name: "native 444 without H264",
        hevc_444: true,
        av1_444: true,
        dual_nv12: false,
        supports_420: hevc_only,
    };
    for mode in modes {
        let cfg = negotiate(native, mode);
        assert_eq!(cfg.chroma, ChromaFormat::Yuv444Native, "{mode:?}");
        assert!(!cfg.allow_h264_fallback, "{mode:?}");
        // Native 4:4:4 (HEVC lossless or AV1) and single-stream HEVC 4:2:0 differ in chroma,
        // profile/QP and rate control, so the confirmed HEVC 4:2:0 profile is the first-frame
        // fallback for every mode; H.264 remains forbidden and the chain is terminal after HEVC.
        let fallback = cfg
            .fallback_after_first_frame_failure()
            .expect("native 4:4:4 falls back to the confirmed HEVC 4:2:0 profile");
        assert_eq!(fallback.codec, VideoCodec::Hevc, "{mode:?}");
        assert_eq!(fallback.chroma, ChromaFormat::Yuv420, "{mode:?}");
        assert!(!fallback.dual_nv12_mode, "{mode:?}");
        assert!(!fallback.allow_h264_fallback, "{mode:?}");
        assert_ne!(
            fallback.codec,
            VideoCodec::H264,
            "native 4:4:4 must never receive an H.264 fallback for this client / {mode:?}"
        );
        assert!(
            fallback.fallback_after_first_frame_failure().is_none(),
            "the confirmed HEVC 4:2:0 fallback is terminal without H.264 / {mode:?}"
        );
    }
}

#[test]
fn e10_legacy_client_keeps_h264_first_frame_fallback() {
    let legacy = ClientProfile {
        name: "legacy native 444",
        hevc_444: true,
        av1_444: true,
        dual_nv12: true,
        supports_420: None,
    };
    for mode in [
        EncodeQualityMode::HardwareLossless,
        EncodeQualityMode::VisualLossless444,
        EncodeQualityMode::AdaptiveWan,
    ] {
        let cfg = negotiate(legacy, mode);
        assert_eq!(cfg.chroma, ChromaFormat::Yuv444Native, "{mode:?}");
        assert!(cfg.allow_h264_fallback, "{mode:?}");
        let fallback = cfg
            .fallback_after_first_frame_failure()
            .expect("legacy clients keep the single H.264 4:2:0 retry");
        assert_eq!(fallback.codec, VideoCodec::H264, "{mode:?}");
        assert_eq!(fallback.chroma, ChromaFormat::Yuv420, "{mode:?}");
        assert!(fallback.allow_h264_fallback, "{mode:?}");
        assert!(
            fallback.fallback_after_first_frame_failure().is_none(),
            "the terminal H.264 profile must not trigger another rebuild / {mode:?}"
        );
    }
}

#[test]
fn e10_from_track_config_keeps_h264_fallback_enabled() {
    for (codec, chroma) in [
        (VideoCodec::Hevc, ChromaFormat::Yuv420),
        (VideoCodec::Hevc, ChromaFormat::Yuv444Native),
        (VideoCodec::Hevc, ChromaFormat::Yuv444DualNv12),
        (VideoCodec::Av1, ChromaFormat::Yuv444Native),
        (VideoCodec::H264, ChromaFormat::Yuv420),
    ] {
        let cfg = NvencSessionConfig::from_track_config(&VideoTrackConfig {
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
        });
        assert!(cfg.allow_h264_fallback, "{codec:?}/{chroma:?}");
        if (codec, chroma) != (VideoCodec::H264, ChromaFormat::Yuv420) {
            let fallback = cfg
                .fallback_after_first_frame_failure()
                .unwrap_or_else(|| panic!("{codec:?}/{chroma:?} must keep the legacy fallback"));
            assert_eq!(fallback.codec, VideoCodec::H264);
            assert_eq!(fallback.chroma, ChromaFormat::Yuv420);
        }
    }
}

#[test]
fn e10_known_undecodable_only_flags_h264_420_for_clients_that_refused_it() {
    let no_common = Some(Chroma420Caps {
        h264: false,
        hevc: false,
        av1: false,
    });
    let refused = negotiate(
        ClientProfile {
            name: "no common 420",
            hevc_444: false,
            av1_444: false,
            dual_nv12: false,
            supports_420: no_common,
        },
        EncodeQualityMode::AdaptiveWan,
    );
    assert_eq!(refused.codec, VideoCodec::H264);
    assert_eq!(refused.chroma, ChromaFormat::Yuv420);
    assert!(!refused.allow_h264_fallback);
    assert!(refused.is_known_undecodable());

    // AV1-only clients cannot receive the H.264 stream when the host lacks an AV1 4:2:0 encoder.
    let pascal = GpuCapabilityProfile::detect_from_adapter_name("NVIDIA GeForce GTX 1080");
    let av1_only = NvencSessionConfig::negotiate(
        &pascal,
        &ClientCodecCaps {
            supports_420: Some(Chroma420Caps {
                h264: false,
                hevc: false,
                av1: true,
            }),
            ..ClientCodecCaps::default()
        },
        EncodeQualityMode::AdaptiveWan,
        1920,
        1080,
        60,
        40_000,
    );
    assert_eq!(av1_only.codec, VideoCodec::H264);
    assert_eq!(av1_only.chroma, ChromaFormat::Yuv420);
    assert!(av1_only.is_known_undecodable());

    // Legacy clients and clients that only refused non-H.264 codecs are unaffected.
    let legacy = negotiate(
        ClientProfile {
            name: "legacy",
            hevc_444: false,
            av1_444: false,
            dual_nv12: false,
            supports_420: None,
        },
        EncodeQualityMode::AdaptiveWan,
    );
    assert_eq!(legacy.codec, VideoCodec::H264);
    assert_eq!(legacy.chroma, ChromaFormat::Yuv420);
    assert!(legacy.allow_h264_fallback);
    assert!(!legacy.is_known_undecodable());

    let hevc_only = Some(Chroma420Caps {
        h264: false,
        hevc: true,
        av1: false,
    });
    let hevc = negotiate(
        ClientProfile {
            name: "HEVC 420 only",
            hevc_444: false,
            av1_444: false,
            dual_nv12: false,
            supports_420: hevc_only,
        },
        EncodeQualityMode::AdaptiveWan,
    );
    assert_eq!(hevc.codec, VideoCodec::Hevc);
    assert_eq!(hevc.chroma, ChromaFormat::Yuv420);
    assert!(!hevc.allow_h264_fallback);
    assert!(!hevc.is_known_undecodable());
}
