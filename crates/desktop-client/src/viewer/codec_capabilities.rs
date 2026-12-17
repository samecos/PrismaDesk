use prismadesk_client_core::ClientCodecCapabilitiesSpec;
use prismadesk_proto::Chroma420Caps;

use crate::decode::{DecodeSupport, Decoder420Probe};

/// Maps probed Windows decode support onto the legacy capability wire fields and, only when
/// H.264 4:2:0 is conclusively undecodable, the per-codec 4:2:0 capability advertisement.
///
/// Native 4:4:4 is therefore advertised only for the known FFmpeg path, while the Dual-NV12 bit
/// means that two H.264 NV12 substreams can be decoded and reconstructed by the D3D11 shader.
/// `supports_420` stays `None` whenever H.264 4:2:0 is known or conservatively assumed decodable
/// (including an `Unknown` probe result), so compatible clients keep sending only the legacy
/// advertisement.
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
        match decoder_420 {
            Some(probe) if probe.h264 == DecodeSupport::Unsupported => {
                let has_confirmed_codec = [probe.hevc, probe.av1]
                    .into_iter()
                    .any(|support| support == DecodeSupport::Supported);
                let declare = |support| match support {
                    DecodeSupport::Supported => true,
                    DecodeSupport::Unsupported => false,
                    // Once another codec is confirmed, do not let an unknown codec win negotiation.
                    // With no confirmed alternative, preserve the legacy optimistic advertisement.
                    DecodeSupport::Unknown => !has_confirmed_codec,
                };
                Some(Chroma420Caps {
                    h264: false,
                    hevc: declare(probe.hevc),
                    av1: declare(probe.av1),
                })
            }
            // H.264 decodable, or the probe is inconclusive: stay on the legacy advertisement.
            _ => None,
        }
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

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::decode::DecodeSupport::{Supported, Unknown, Unsupported};
    use crate::decode::Decoder420Probe;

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
    fn e10_windows_supports_420_is_declared_only_when_h264_420_is_undecodable() {
        // An inconclusive probe stays conservative (legacy advertisement only).
        assert_eq!(non_macos(60, false, false, false, None).supports_420, None);
        // H.264 4:2:0 decodable keeps the legacy-only advertisement.
        assert_eq!(
            non_macos(60, false, false, false, probe(Supported, Unsupported, Unsupported)).supports_420,
            None
        );
        // FFmpeg covers H.264 4:2:0 even when Media Foundation reports no H.264 decoder.
        assert_eq!(
            non_macos(60, true, false, false, probe(Unsupported, Supported, Unsupported)).supports_420,
            None
        );
        // Only a conclusive missing H.264 4:2:0 decoder declares the extended advertisement; the
        // HEVC and AV1 bits come from the same probe.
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
        // An Unknown H.264 result is treated like Supported: no V2 advertisement is sent.
        let unknown_h264 = non_macos(60, false, false, false, probe(Unknown, Unsupported, Unknown));
        assert_eq!(unknown_h264.supports_420, None);

        // Under a conclusive H.264 absence, Unknown HEVC/AV1 stay conservatively supported.
        let unknown_other = non_macos(60, false, false, false, probe(Unsupported, Unknown, Unknown));
        assert_eq!(
            unknown_other.supports_420,
            Some(Chroma420Caps {
                h264: false,
                hevc: true,
                av1: true,
            })
        );

        let mixed = non_macos(60, false, false, false, probe(Unsupported, Unsupported, Unknown));
        assert_eq!(
            mixed.supports_420,
            Some(Chroma420Caps {
                h264: false,
                hevc: false,
                av1: true,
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
}
