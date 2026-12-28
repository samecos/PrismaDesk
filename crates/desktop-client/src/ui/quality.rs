use prismadesk_proto::{ChromaFormat, EncodeQualityMode, VideoCodec, VideoTrackConfig};

/// Rendered actual encoding summary plus an explicit downgrade explanation whenever the active
/// track configuration cannot satisfy the requested quality tier or carries a conflicting flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TrackQualityDisplay {
    pub summary: String,
    pub degradation_note: Option<String>,
}

/// Formats the actual codec, chroma and rate-control tier reported for each active track.
/// A legacy lossless flag is trusted only for the native HEVC 4:4:4 profile that uses QP 0.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn format_track_quality_summary(configs: &[VideoTrackConfig]) -> String {
    format_track_quality_display(None, configs).summary
}

/// Formats both the actual track quality summary and any explicit degradation explanation against
/// the operator's requested quality tier (without altering the wire protocol).
pub(super) fn format_track_quality_display(
    requested: Option<EncodeQualityMode>,
    configs: &[VideoTrackConfig],
) -> TrackQualityDisplay {
    if configs.is_empty() {
        return TrackQualityDisplay {
            summary: "画质档位等待轨道报告".to_string(),
            degradation_note: None,
        };
    }
    let mut unique: Vec<String> = configs.iter().map(format_track_quality).collect();
    unique.sort();
    unique.dedup();
    let summary = if unique.len() == 1 {
        unique.remove(0)
    } else {
        configs
            .iter()
            .map(|config| format!("T{} {}", config.track_id, format_track_quality(config)))
            .collect::<Vec<_>>()
            .join(" | ")
    };

    let degradation_note = detect_degradation_note(requested, configs);
    TrackQualityDisplay {
        summary,
        degradation_note,
    }
}

fn is_true_hardware_lossless(config: &VideoTrackConfig) -> bool {
    config.quality_mode == EncodeQualityMode::HardwareLossless
        && config.codec == VideoCodec::Hevc
        && config.chroma == ChromaFormat::Yuv444Native
}

fn detect_degradation_note(
    requested: Option<EncodeQualityMode>,
    configs: &[VideoTrackConfig],
) -> Option<String> {
    if configs.iter().any(|config| {
        config.quality_mode == EncodeQualityMode::HardwareLossless
            && !is_true_hardware_lossless(config)
    }) {
        return Some(
            "已按非无损展示：旧端上报无损标记，但实际编码/色度不满足原生 HEVC 4:4:4 QP 0"
                .to_string(),
        );
    }

    match requested {
        Some(EncodeQualityMode::HardwareLossless) => {
            if configs.iter().all(is_true_hardware_lossless) {
                None
            } else if configs
                .iter()
                .any(|config| config.chroma == ChromaFormat::Yuv420)
            {
                Some(
                    "已降级：本机偏好真无损，实际回退为 4:2:0 有损编码（编解码或驱动能力不支持原生 HEVC 4:4:4 QP 0）"
                        .to_string(),
                )
            } else if configs
                .iter()
                .any(|config| config.chroma == ChromaFormat::Yuv444DualNv12)
            {
                Some(
                    "已降级：本机偏好真无损，实际使用 Dual-NV12 4:4:4 视觉档（不支持原生 HEVC 4:4:4 QP 0）"
                        .to_string(),
                )
            } else {
                Some(
                    "已降级：本机偏好真无损，实际为非编码无损档位（RGB 往返与有损压缩差异另计）"
                        .to_string(),
                )
            }
        }
        Some(EncodeQualityMode::VisualLossless444) => {
            if configs
                .iter()
                .any(|config| config.chroma == ChromaFormat::Yuv420)
            {
                Some(
                    "已降级：本机偏好 4:4:4，实际回退为 4:2:0 有损编码（受编解码或回退能力限制）"
                        .to_string(),
                )
            } else {
                None
            }
        }
        Some(EncodeQualityMode::AdaptiveWan) | None => None,
    }
}

fn format_track_quality(config: &VideoTrackConfig) -> String {
    let codec = match config.codec {
        VideoCodec::Hevc => "HEVC",
        VideoCodec::Av1 => "AV1",
        VideoCodec::H264 => "H.264",
    };
    let chroma = match config.chroma {
        ChromaFormat::Yuv444Native => "4:4:4",
        ChromaFormat::Yuv444DualNv12 => "Dual-NV12 4:4:4",
        ChromaFormat::Yuv420 => "4:2:0",
        ChromaFormat::LosslessDirtyTile => "RGB 补丁",
    };
    let tier = match config.quality_mode {
        EncodeQualityMode::HardwareLossless
            if config.codec == VideoCodec::Hevc && config.chroma == ChromaFormat::Yuv444Native =>
        {
            "编码无损 QP 0（RGB 往返误差另计）"
        }
        EncodeQualityMode::HardwareLossless => "非无损（旧端无损报告与编码/色度冲突）",
        EncodeQualityMode::VisualLossless444 => "视觉档（非编码无损）",
        EncodeQualityMode::AdaptiveWan => "自适应有损",
    };
    format!("{codec} {chroma} · {tier}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use prismadesk_proto::ColorBitDepth;

    fn track(
        track_id: u16,
        codec: VideoCodec,
        chroma: ChromaFormat,
        quality: EncodeQualityMode,
    ) -> VideoTrackConfig {
        VideoTrackConfig {
            track_id,
            target_id: u64::from(track_id),
            codec,
            chroma,
            bit_depth: ColorBitDepth::Bit8Sdr,
            quality_mode: quality,
            width: 1920,
            height: 1080,
            target_fps: 60,
            max_bitrate_kbps: 70_000,
            intra_refresh: true,
        }
    }

    #[test]
    fn ui_quality_label_requires_actual_native_hevc_lossless() {
        let native = track(
            1,
            VideoCodec::Hevc,
            ChromaFormat::Yuv444Native,
            EncodeQualityMode::HardwareLossless,
        );
        assert_eq!(
            format_track_quality(&native),
            "HEVC 4:4:4 · 编码无损 QP 0（RGB 往返误差另计）"
        );

        let conflicting = track(
            1,
            VideoCodec::H264,
            ChromaFormat::Yuv444Native,
            EncodeQualityMode::HardwareLossless,
        );
        assert!(format_track_quality(&conflicting).contains("非无损"));
    }

    #[test]
    fn ui_quality_label_marks_dual_420_and_gdi_as_lossy() {
        let dual = track(
            1,
            VideoCodec::Hevc,
            ChromaFormat::Yuv444DualNv12,
            EncodeQualityMode::VisualLossless444,
        );
        assert_eq!(
            format_track_quality(&dual),
            "HEVC Dual-NV12 4:4:4 · 视觉档（非编码无损）"
        );

        let legacy_dual = VideoTrackConfig {
            quality_mode: EncodeQualityMode::HardwareLossless,
            ..dual
        };
        assert!(format_track_quality(&legacy_dual).contains("旧端无损报告与编码/色度冲突"));

        let gdi = track(
            1,
            VideoCodec::H264,
            ChromaFormat::Yuv420,
            EncodeQualityMode::AdaptiveWan,
        );
        assert_eq!(format_track_quality(&gdi), "H.264 4:2:0 · 自适应有损");
    }

    #[test]
    fn ui_quality_summary_dedups_and_distinguishes_tracks() {
        let native = track(
            1,
            VideoCodec::Hevc,
            ChromaFormat::Yuv444Native,
            EncodeQualityMode::HardwareLossless,
        );
        let mut second = native.clone();
        second.track_id = 2;
        assert_eq!(
            format_track_quality_summary(&[native.clone(), second]),
            format_track_quality(&native)
        );

        let dual = track(
            2,
            VideoCodec::Hevc,
            ChromaFormat::Yuv444DualNv12,
            EncodeQualityMode::VisualLossless444,
        );
        let summary = format_track_quality_summary(&[native, dual]);
        assert!(summary.contains("T1 HEVC 4:4:4"));
        assert!(summary.contains("T2 HEVC Dual-NV12 4:4:4"));
    }

    #[test]
    fn e02_ui_quality_display_surfaces_degradation_reason_for_lossless_and_444_fallbacks() {
        let native_lossless = track(
            1,
            VideoCodec::Hevc,
            ChromaFormat::Yuv444Native,
            EncodeQualityMode::HardwareLossless,
        );
        let native_view = format_track_quality_display(
            Some(EncodeQualityMode::HardwareLossless),
            std::slice::from_ref(&native_lossless),
        );
        assert!(native_view.summary.contains("编码无损 QP 0"));
        assert_eq!(native_view.degradation_note, None);

        let dual_fallback = track(
            1,
            VideoCodec::Hevc,
            ChromaFormat::Yuv444DualNv12,
            EncodeQualityMode::VisualLossless444,
        );
        let dual_view = format_track_quality_display(
            Some(EncodeQualityMode::HardwareLossless),
            std::slice::from_ref(&dual_fallback),
        );
        assert!(
            dual_view.summary.contains("非编码无损")
                && !dual_view.summary.contains("编码无损 QP 0"),
            "Dual-NV12 summary must explicitly mark non-lossless: {}",
            dual_view.summary
        );
        assert!(
            dual_view
                .degradation_note
                .as_deref()
                .is_some_and(|note| note.contains("已降级") && note.contains("Dual-NV12")),
            "Dual-NV12 fallback from lossless must surface a clear downgrade reason: {dual_view:?}"
        );

        let gdi_420 = track(
            1,
            VideoCodec::H264,
            ChromaFormat::Yuv420,
            EncodeQualityMode::AdaptiveWan,
        );
        let gdi_from_lossless = format_track_quality_display(
            Some(EncodeQualityMode::HardwareLossless),
            std::slice::from_ref(&gdi_420),
        );
        assert!(
            gdi_from_lossless
                .degradation_note
                .as_deref()
                .is_some_and(|note| note.contains("已降级") && note.contains("4:2:0")),
            "4:2:0/GDI fallback from lossless must explain the downgrade: {gdi_from_lossless:?}"
        );

        let gdi_from_444 = format_track_quality_display(
            Some(EncodeQualityMode::VisualLossless444),
            std::slice::from_ref(&gdi_420),
        );
        assert!(
            gdi_from_444
                .degradation_note
                .as_deref()
                .is_some_and(|note| note.contains("已降级") && note.contains("4:2:0")),
            "4:2:0 fallback from 4:4:4 must explain the downgrade: {gdi_from_444:?}"
        );

        let adaptive_match = format_track_quality_display(
            Some(EncodeQualityMode::AdaptiveWan),
            std::slice::from_ref(&gdi_420),
        );
        assert_eq!(
            adaptive_match.degradation_note, None,
            "an adaptive request satisfied by 4:2:0 adaptive must not claim downgrade"
        );

        let legacy_conflict = track(
            1,
            VideoCodec::Hevc,
            ChromaFormat::Yuv420,
            EncodeQualityMode::HardwareLossless,
        );
        let conflict_view =
            format_track_quality_display(Some(EncodeQualityMode::AdaptiveWan), &[legacy_conflict]);
        assert!(conflict_view.summary.contains("非无损"));
        assert!(
            conflict_view
                .degradation_note
                .as_deref()
                .is_some_and(|note| note.contains("非无损") && note.contains("旧端上报无损标记")),
            "legacy conflicting lossless flag must surface explanation even without lossless request"
        );
    }
}
