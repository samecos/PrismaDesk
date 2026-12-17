use prismadesk_proto::{ChromaFormat, EncodeQualityMode, VideoCodec, VideoTrackConfig};

/// Formats the actual codec, chroma and rate-control tier reported for each active track.
/// A legacy lossless flag is trusted only for the native HEVC 4:4:4 profile that uses QP 0.
pub(super) fn format_track_quality_summary(configs: &[VideoTrackConfig]) -> String {
    if configs.is_empty() {
        return "画质档位等待轨道报告".to_string();
    }
    let mut unique: Vec<String> = configs.iter().map(format_track_quality).collect();
    unique.sort();
    unique.dedup();
    if unique.len() == 1 {
        return unique.remove(0);
    }
    configs
        .iter()
        .map(|config| format!("T{} {}", config.track_id, format_track_quality(config)))
        .collect::<Vec<_>>()
        .join(" | ")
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
}
