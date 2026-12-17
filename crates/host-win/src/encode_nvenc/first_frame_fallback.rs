use prismadesk_proto::{ChromaFormat, VideoCodec};

use super::NvencSessionConfig;

/// Returns the single compatibility retry after the negotiated stream cannot produce a first
/// frame. H.264 4:2:0 is the terminal profile: a failure there is returned to the caller instead
/// of starting another codec/rebuild cycle.
pub(super) fn once(config: &NvencSessionConfig) -> Option<NvencSessionConfig> {
    if config.codec == VideoCodec::H264 && config.chroma == ChromaFormat::Yuv420 {
        return None;
    }
    let mut fallback = NvencSessionConfig::build_standard_420(
        VideoCodec::H264,
        config.requested_quality_mode,
        config.width,
        config.height,
        config.target_fps,
        config.max_bitrate_kbps,
    );
    fallback.degradation_reason = Some(
        "first frame setup failed for the negotiated codec/chroma; retrying once with H.264 4:2:0",
    );
    Some(fallback)
}
