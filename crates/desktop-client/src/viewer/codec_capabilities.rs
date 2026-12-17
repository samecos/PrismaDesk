use prismadesk_client_core::ClientCodecCapabilitiesSpec;

/// Maps probed Windows decode support onto the unchanged legacy capability wire fields.
///
/// The wire has no HEVC/AV1 4:2:0-only bits. Native 4:4:4 is therefore advertised only for the
/// known FFmpeg path, while the Dual-NV12 bit means that two H.264 NV12 substreams can be decoded
/// and reconstructed by the D3D11 shader.
pub(super) fn non_macos(
    max_fps: u16,
    has_ffmpeg: bool,
    hw_h264_dual_nv12: bool,
    force_ffmpeg_444: bool,
) -> ClientCodecCapabilitiesSpec {
    let software_444 = cfg!(windows) && has_ffmpeg && (!hw_h264_dual_nv12 || force_ffmpeg_444);
    ClientCodecCapabilitiesSpec {
        supports_hevc_444_hw: software_444,
        supports_av1_444_hw: software_444,
        supports_dual_nv12_shader: hw_h264_dual_nv12,
        supports_hdr10: false,
        max_refresh_hz: max_fps.clamp(15, 360),
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn e10_windows_wire_capabilities_do_not_infer_single_stream_decoders() {
        let h264_only = non_macos(60, false, false, false);
        assert!(!h264_only.supports_hevc_444_hw);
        assert!(!h264_only.supports_av1_444_hw);
        assert!(!h264_only.supports_dual_nv12_shader);

        let h264_dual = non_macos(60, false, true, false);
        assert!(!h264_dual.supports_hevc_444_hw);
        assert!(!h264_dual.supports_av1_444_hw);
        assert!(h264_dual.supports_dual_nv12_shader);

        let native_444 = non_macos(60, true, false, false);
        assert!(native_444.supports_hevc_444_hw);
        assert!(native_444.supports_av1_444_hw);
        assert!(!native_444.supports_dual_nv12_shader);

        let forced_ffmpeg = non_macos(60, true, true, true);
        assert!(forced_ffmpeg.supports_hevc_444_hw);
        assert!(forced_ffmpeg.supports_av1_444_hw);
        assert!(forced_ffmpeg.supports_dual_nv12_shader);
        assert_eq!(non_macos(5, false, false, false).max_refresh_hz, 15);
        assert_eq!(non_macos(500, false, false, false).max_refresh_hz, 360);
    }
}
