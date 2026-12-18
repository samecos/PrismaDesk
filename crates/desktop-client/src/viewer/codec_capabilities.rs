use prismadesk_client_core::ClientCodecCapabilitiesSpec;
use prismadesk_proto::Chroma420Caps;

use crate::decode::{DecodeSupport, Decoder420Probe};

/// Maps probed Windows decode support onto the legacy capability wire fields and the per-codec
/// 4:2:0 capability advertisement.
///
/// Native 4:4:4 is therefore advertised only for the known FFmpeg path, while the Dual-NV12 bit
/// means that two H.264 NV12 substreams can be decoded and reconstructed by the D3D11 shader.
///
/// When FFmpeg is available it decodes all three 4:2:0 codecs in software, so `supports_420`
/// stays `None` and both legacy and V2 hosts keep the legacy-compatible advertisement. Without
/// FFmpeg only `DecodeSupport::Supported` codecs are explicitly declared. Confirmed support is
/// checked across all three codecs first: with any confirmed codec, `Unsupported` and `Unknown`
/// are both false; with no confirmed codec, H.264 keeps the legacy optimistic assumption only
/// for `Unknown`, while HEVC and AV1 stay false even when their probe is `Unknown` (and
/// `Unsupported` is always false). The legacy host compatibility policy lives in the legacy
/// fields and in the `None` inference; explicit V2 bits are emitted whenever they differ from
/// that inference.
///
/// A `DecodeSupport::Supported` probe only proves the Media Foundation decoder could be
/// enumerated and activated while probing; it does not guarantee that a later `attach`,
/// input/output media type negotiation or decode succeeds.
pub(super) fn non_macos(
    max_fps: u16,
    has_ffmpeg: bool,
    hw_h264_dual_nv12: bool,
    force_ffmpeg_444: bool,
    decoder_420: Option<Decoder420Probe>,
) -> ClientCodecCapabilitiesSpec {
    let software_444 = cfg!(windows) && has_ffmpeg && (!hw_h264_dual_nv12 || force_ffmpeg_444);
    let supports_420 = if has_ffmpeg {
        // FFmpeg decodes H.264/HEVC/AV1 4:2:0 in software whenever it is available.
        None
    } else {
        decoder_420.and_then(|probe| {
            let declared = declared_420_caps(probe);
            // A V2 host infers these bits from the legacy advertisement when `supports_420` is
            // `None`; keep the legacy advertisement only while it already yields the same bits.
            let legacy_inferred = Chroma420Caps {
                h264: true,
                hevc: software_444,
                av1: software_444,
            };
            (declared != legacy_inferred).then_some(declared)
        })
    };
    let caps = ClientCodecCapabilitiesSpec {
        supports_hevc_444_hw: software_444,
        supports_av1_444_hw: software_444,
        supports_dual_nv12_shader: hw_h264_dual_nv12,
        supports_hdr10: false,
        max_refresh_hz: max_fps.clamp(15, 360),
        supports_420,
    };
    caps
}

/// Computes the explicit per-codec 4:2:0 bits from one probe snapshot.
///
/// Only `Supported` is unconditionally true and `Unsupported` is always false. With any
/// confirmed support, `Unknown` is false for all codecs. With no confirmed support, only
/// `Unknown` H.264 keeps the legacy optimistic assumption; `Unknown` HEVC and AV1 stay false
/// so the V2 advertisement never claims a codec whose probing was inconclusive.
fn declared_420_caps(probe: Decoder420Probe) -> Chroma420Caps {
    let has_confirmed_support = [probe.h264, probe.hevc, probe.av1]
        .into_iter()
        .any(|support| support == DecodeSupport::Supported);
    Chroma420Caps {
        h264: probe.h264 == DecodeSupport::Supported
            || (probe.h264 == DecodeSupport::Unknown && !has_confirmed_support),
        hevc: probe.hevc == DecodeSupport::Supported,
        av1: probe.av1 == DecodeSupport::Supported,
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::decode::DecodeSupport::{Supported, Unknown, Unsupported};
    use crate::decode::{DecodeGate, Decoder420Probe, decode_capabilities_for_host};
    use crate::viewer::EncodedChunk;
    use prismadesk_proto::{ChromaFormat, VideoCodec};

    fn probe(
        h264: DecodeSupport,
        hevc: DecodeSupport,
        av1: DecodeSupport,
    ) -> Option<Decoder420Probe> {
        Some(Decoder420Probe { h264, hevc, av1 })
    }

    #[test]
    fn e10_windows_wire_capabilities_do_not_infer_single_stream_decoders() {
        let h264_only = non_macos(60, false, false, false, probe(Supported, Unsupported, Unsupported));
        assert!(!h264_only.supports_hevc_444_hw);
        assert!(!h264_only.supports_av1_444_hw);
        assert!(!h264_only.supports_dual_nv12_shader);
        assert_eq!(h264_only.supports_420, None);

        let h264_dual = non_macos(60, false, true, false, probe(Supported, Unsupported, Unsupported));
        assert!(!h264_dual.supports_hevc_444_hw);
        assert!(!h264_dual.supports_av1_444_hw);
        assert!(h264_dual.supports_dual_nv12_shader);
        assert_eq!(h264_dual.supports_420, None);

        let native_444 = non_macos(60, true, false, false, probe(Unsupported, Unsupported, Unsupported));
        assert!(native_444.supports_hevc_444_hw);
        assert!(native_444.supports_av1_444_hw);
        assert!(!native_444.supports_dual_nv12_shader);
        assert_eq!(native_444.supports_420, None);

        let forced_ffmpeg = non_macos(60, true, true, true, probe(Unsupported, Unsupported, Unsupported));
        assert!(forced_ffmpeg.supports_hevc_444_hw);
        assert!(forced_ffmpeg.supports_av1_444_hw);
        assert!(forced_ffmpeg.supports_dual_nv12_shader);
        assert_eq!(forced_ffmpeg.supports_420, None);
        assert_eq!(non_macos(5, false, false, false, None).max_refresh_hz, 15);
        assert_eq!(non_macos(500, false, false, false, None).max_refresh_hz, 360);
    }

    #[test]
    fn e10_windows_supports_420_is_declared_only_when_it_differs_from_the_legacy_inference() {
        // No probe at all keeps the legacy advertisement.
        assert_eq!(non_macos(60, false, false, false, None).supports_420, None);
        // Confirmed H.264-only support matches the legacy-compatible inference, so the legacy
        // advertisement is kept unchanged.
        assert_eq!(
            non_macos(60, false, false, false, probe(Supported, Unsupported, Unsupported)).supports_420,
            None
        );
        // FFmpeg covers every 4:2:0 codec even when Media Foundation reports no decoder.
        assert_eq!(
            non_macos(60, true, false, false, probe(Unsupported, Supported, Unsupported)).supports_420,
            None
        );
        // A conclusive missing H.264 4:2:0 decoder declares explicit bits; HEVC and AV1 come from
        // the same probe.
        let hevc_only = non_macos(60, false, false, false, probe(Unsupported, Supported, Unsupported));
        assert_eq!(
            hevc_only.supports_420,
            Some(Chroma420Caps {
                h264: false,
                hevc: true,
                av1: false,
            })
        );
        assert!(!hevc_only.supports_hevc_444_hw);
        assert!(!hevc_only.supports_av1_444_hw);
        let av1_only = non_macos(60, false, false, false, probe(Unsupported, Unsupported, Supported));
        assert_eq!(
            av1_only.supports_420,
            Some(Chroma420Caps {
                h264: false,
                hevc: false,
                av1: true,
            })
        );
    }

    #[test]
    fn e10_windows_unknown_probe_results_stay_conservative() {
        // With no confirmed codec anywhere, an Unknown H.264 result keeps the legacy optimistic
        // assumption, while Unknown HEVC and AV1 are never declared as supported.
        let unknown_all = non_macos(60, false, false, false, probe(Unknown, Unknown, Unknown));
        assert_eq!(
            unknown_all.supports_420, None,
            "unknown HEVC/AV1 must stay false on the legacy fallback"
        );
        let unknown_h264 = non_macos(60, false, false, false, probe(Unknown, Unsupported, Unknown));
        assert_eq!(
            unknown_h264.supports_420, None,
            "unknown H.264 keeps legacy H.264 support and does not promote unknown AV1"
        );

        // Under a conclusive H.264 absence, Unknown HEVC/AV1 stay unsupported.
        let unknown_other = non_macos(60, false, false, false, probe(Unsupported, Unknown, Unknown));
        assert_eq!(
            unknown_other.supports_420,
            Some(Chroma420Caps {
                h264: false,
                hevc: false,
                av1: false,
            })
        );

        let mixed = non_macos(60, false, false, false, probe(Unsupported, Unsupported, Unknown));
        assert_eq!(
            mixed.supports_420,
            Some(Chroma420Caps {
                h264: false,
                hevc: false,
                av1: false,
            })
        );

        // A confirmed codec makes an unknown alternative unsupported on the boolean wire.
        let confirmed_hevc = non_macos(
            60,
            false,
            false,
            false,
            probe(Unsupported, Supported, Unknown),
        );
        assert_eq!(
            confirmed_hevc.supports_420,
            Some(Chroma420Caps {
                h264: false,
                hevc: true,
                av1: false,
            })
        );
        let confirmed_av1 = non_macos(
            60,
            false,
            false,
            false,
            probe(Unsupported, Unknown, Supported),
        );
        assert_eq!(
            confirmed_av1.supports_420,
            Some(Chroma420Caps {
                h264: false,
                hevc: false,
                av1: true,
            })
        );
    }

    #[test]
    fn e10_windows_v2_420_bits_never_declare_unknown_hevc_or_av1() {
        let levels = [Supported, Unsupported, Unknown];
        let legacy_inferred = Chroma420Caps {
            h264: true,
            hevc: false,
            av1: false,
        };
        for &h264 in &levels {
            for &hevc in &levels {
                for &av1 in &levels {
                    let caps = non_macos(
                        60,
                        false,
                        false,
                        false,
                        Some(Decoder420Probe { h264, hevc, av1 }),
                    );
                    let has_confirmed = [h264, hevc, av1]
                        .into_iter()
                        .any(|support| support == Supported);
                    let effective = caps.supports_420.unwrap_or(legacy_inferred);
                    let expected_h264 = h264 == Supported || (h264 == Unknown && !has_confirmed);
                    assert_eq!(
                        effective,
                        Chroma420Caps {
                            h264: expected_h264,
                            hevc: hevc == Supported,
                            av1: av1 == Supported,
                        },
                        "unexpected effective 4:2:0 bits for ({h264:?}, {hevc:?}, {av1:?})"
                    );
                    if let Some(explicit) = caps.supports_420 {
                        assert!(
                            !explicit.h264 || h264 == Supported,
                            "explicit H.264 true requires confirmed support for ({h264:?}, {hevc:?}, {av1:?})"
                        );
                        assert!(
                            !explicit.hevc || hevc == Supported,
                            "explicit HEVC true requires confirmed support for ({h264:?}, {hevc:?}, {av1:?})"
                        );
                        assert!(
                            !explicit.av1 || av1 == Supported,
                            "explicit AV1 true requires confirmed support for ({h264:?}, {hevc:?}, {av1:?})"
                        );
                    }
                    assert_eq!(
                        caps.supports_420,
                        (effective != legacy_inferred).then_some(effective),
                        "legacy-compatible bits must stay on the None fallback"
                    );
                    assert!(!caps.supports_hevc_444_hw);
                    assert!(!caps.supports_av1_444_hw);
                }
            }
        }
    }

    #[test]
    fn legacy_host_gate_ignores_unsent_v2_bits_for_unknown_h264_with_confirmed_hevc() {
        let spec = non_macos(
            60,
            false,
            true,
            false,
            probe(Unknown, Supported, Unsupported),
        );
        assert_eq!(
            spec.supports_420,
            Some(Chroma420Caps {
                h264: false,
                hevc: true,
                av1: false,
            })
        );
        let accepts = |capabilities, codec, chroma| {
            let chunk = EncodedChunk {
                track_id: 1,
                frame_id: 1,
                bitstream: Vec::new().into(),
                aux_chroma_bitstream: None,
                width: 64,
                height: 64,
                is_keyframe: true,
                is_intra_refresh: false,
                codec,
                chroma,
            };
            DecodeGate::from_capabilities(Some(capabilities)).accepts(&chunk)
        };

        let legacy = decode_capabilities_for_host(spec, Some("Legacy GPU"));
        assert!(accepts(legacy, VideoCodec::H264, ChromaFormat::Yuv420));
        assert!(accepts(
            legacy,
            VideoCodec::H264,
            ChromaFormat::Yuv444DualNv12
        ));

        let v2 = decode_capabilities_for_host(spec, Some("Test GPU;caps=420v2"));
        assert!(!accepts(v2, VideoCodec::H264, ChromaFormat::Yuv420));
        assert!(!accepts(v2, VideoCodec::H264, ChromaFormat::Yuv444DualNv12));
        assert!(accepts(v2, VideoCodec::Hevc, ChromaFormat::Yuv420));
    }

    #[test]
    fn e10_windows_unknown_h264_does_not_override_confirmed_hevc_or_av1() {
        // The reported defect: H.264 probe inconclusive while HEVC is confirmed and no FFmpeg is
        // installed. V2 hosts must receive explicit bits with h264=false and hevc=true instead of
        // inheriting the legacy h264=true inference while HEVC follows the native 4:4:4 bit.
        let hevc_confirmed =
            non_macos(60, false, false, false, probe(Unknown, Supported, Unsupported));
        assert_eq!(
            hevc_confirmed.supports_420,
            Some(Chroma420Caps {
                h264: false,
                hevc: true,
                av1: false,
            })
        );
        let av1_confirmed =
            non_macos(60, false, false, false, probe(Unknown, Unsupported, Supported));
        assert_eq!(
            av1_confirmed.supports_420,
            Some(Chroma420Caps {
                h264: false,
                hevc: false,
                av1: true,
            })
        );
        // Confirmed H.264 keeps the legacy advertisement only while the explicit bits match the
        // legacy-compatible inference; an additional confirmed codec is declared explicitly.
        let h264_and_hevc =
            non_macos(60, false, false, false, probe(Supported, Supported, Unknown));
        assert_eq!(
            h264_and_hevc.supports_420,
            Some(Chroma420Caps {
                h264: true,
                hevc: true,
                av1: false,
            })
        );
        let h264_and_unknown =
            non_macos(60, false, false, false, probe(Supported, Unsupported, Unknown));
        assert_eq!(
            h264_and_unknown.supports_420, None,
            "confirmed wins: the unknown AV1 codec is not declared and legacy bits still match"
        );
        // FFmpeg stays on the legacy-compatible advertisement for every probe combination.
        assert_eq!(
            non_macos(60, true, false, false, probe(Unknown, Supported, Unsupported)).supports_420,
            None
        );
    }
}
