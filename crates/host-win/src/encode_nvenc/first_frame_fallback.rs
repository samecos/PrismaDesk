use prismadesk_proto::{ChromaFormat, VideoCodec};
use tracing::warn;

use crate::capture_dxgi_wgc::CapturedFrame;

use super::{
    EncodedFrameOutput, EncoderError, NvencSessionConfig, ReferenceInvalidationRecord,
    VideoEncoderBackend,
};

/// Returns the single compatibility retry after the negotiated stream cannot produce a first
/// frame. H.264 4:2:0 is the terminal profile: a failure there is returned to the caller instead
/// of starting another codec/rebuild cycle. A configuration whose client declared H.264 4:2:0
/// undecodable has no retry either, because the client could not decode the fallback stream.
pub(super) fn once(config: &NvencSessionConfig) -> Option<NvencSessionConfig> {
    if !config.allow_h264_fallback {
        return None;
    }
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

/// Adds one H.264 4:2:0 retry to failures that occur during lazy first-frame initialization.
///
/// H.264 4:2:0 is the protocol compatibility baseline, including clients that sent no capability
/// advertisement. The factory only creates real hardware backends in production; test factories
/// can inject deterministic backends without making synthetic production output available.
pub(super) struct OneShotEncoder<F>
where
    F: FnMut(NvencSessionConfig) -> Result<Box<dyn VideoEncoderBackend>, EncoderError> + Send,
{
    encoder: Box<dyn VideoEncoderBackend>,
    create: F,
    retry_used: bool,
    first_frame_pending: bool,
    terminal_reason: Option<String>,
    pending_fallback_config: Option<NvencSessionConfig>,
}

impl<F> OneShotEncoder<F>
where
    F: FnMut(NvencSessionConfig) -> Result<Box<dyn VideoEncoderBackend>, EncoderError> + Send,
{
    pub(super) fn new(
        encoder: Box<dyn VideoEncoderBackend>,
        create: F,
        retry_used: bool,
    ) -> Self {
        Self {
            encoder,
            create,
            retry_used,
            first_frame_pending: true,
            terminal_reason: None,
            pending_fallback_config: None,
        }
    }

    fn stored_terminal_error(&self) -> EncoderError {
        EncoderError::TerminalEncoder {
            reason: self
                .terminal_reason
                .clone()
                .unwrap_or_else(|| "encoder is terminal".into()),
        }
    }

    fn fail_terminal(&mut self, reason: String) -> EncoderError {
        self.first_frame_pending = false;
        self.pending_fallback_config = None;
        self.terminal_reason = Some(reason.clone());
        EncoderError::TerminalEncoder { reason }
    }

    fn retry_first_frame(
        &mut self,
        frame: &CapturedFrame,
        initial_config: NvencSessionConfig,
        first_err: EncoderError,
    ) -> Result<Vec<EncodedFrameOutput>, EncoderError> {
        if self.retry_used {
            return Err(self.fail_terminal(format!(
                "the track already used its H.264 4:2:0 compatibility retry: {first_err}"
            )));
        }
        let Some(fallback_config) = initial_config.fallback_after_first_frame_failure() else {
            let reason = if initial_config.allow_h264_fallback {
                format!("terminal H.264 4:2:0 could not encode its first frame: {first_err}")
            } else {
                format!(
                    "first frame failed for negotiated {:?} {:?}; client cannot decode H.264 4:2:0: {first_err}",
                    initial_config.codec, initial_config.chroma
                )
            };
            return Err(self.fail_terminal(reason));
        };
        self.retry_used = true;
        warn!(
            error = %first_err,
            reason = fallback_config.degradation_reason,
            "lazy first-frame initialization failed; applying the single H.264 compatibility retry"
        );
        // The replacement encoder starts at the frame id the old backend would have used next,
        // so ids stay continuous across the swap.
        let next_frame_id = self.encoder.last_frame_id().wrapping_add(1);
        let mut fallback = match (self.create)(fallback_config.clone()) {
            Ok(encoder) => encoder,
            Err(fallback_err) => {
                return Err(self.fail_terminal(format!(
                    "H.264 4:2:0 creation failed after {initial_config:?} failed with {first_err}: {fallback_err}"
                )));
            }
        };
        fallback.set_next_frame_id(next_frame_id);
        fallback.force_keyframe();
        self.pending_fallback_config = Some(fallback_config);
        let result = fallback.encode_frame(frame, true);
        self.encoder = fallback;
        match result {
            Ok(outputs) => {
                self.first_frame_pending = false;
                Ok(outputs)
            }
            Err(fallback_err) => Err(self.fail_terminal(format!(
                "H.264 4:2:0 first-frame retry failed after {first_err}: {fallback_err}"
            ))),
        }
    }
}

impl<F> VideoEncoderBackend for OneShotEncoder<F>
where
    F: FnMut(NvencSessionConfig) -> Result<Box<dyn VideoEncoderBackend>, EncoderError> + Send,
{
    fn config(&self) -> &NvencSessionConfig {
        self.encoder.config()
    }

    fn take_fallback_config(&mut self) -> Option<NvencSessionConfig> {
        self.pending_fallback_config.take()
    }

    fn is_hardware(&self) -> bool {
        self.encoder.is_hardware()
    }

    fn backend_name(&self) -> &'static str {
        self.encoder.backend_name()
    }

    fn force_keyframe(&mut self) {
        if self.terminal_reason.is_none() {
            self.encoder.force_keyframe();
        }
    }

    fn last_frame_id(&self) -> u32 {
        self.encoder.last_frame_id()
    }

    fn set_next_frame_id(&mut self, next_frame_id: u32) {
        if self.terminal_reason.is_none() {
            self.encoder.set_next_frame_id(next_frame_id);
        }
    }

    fn reconfigure(&mut self, config: NvencSessionConfig) -> Result<(), EncoderError> {
        if self.terminal_reason.is_some() {
            return Err(self.stored_terminal_error());
        }
        self.encoder.reconfigure(config)?;
        // A new configuration starts with its own single first-frame compatibility retry.
        self.first_frame_pending = true;
        self.pending_fallback_config = None;
        self.retry_used = false;
        Ok(())
    }

    fn encode_frame(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
    ) -> Result<Vec<EncodedFrameOutput>, EncoderError> {
        if self.terminal_reason.is_some() {
            return Err(self.stored_terminal_error());
        }
        if !self.first_frame_pending {
            return self.encoder.encode_frame(frame, force_idr);
        }
        let initial_config = self.encoder.config().clone();
        match self.encoder.encode_frame(frame, force_idr) {
            Ok(outputs) => {
                self.first_frame_pending = false;
                Ok(outputs)
            }
            Err(first_err) => self.retry_first_frame(frame, initial_config, first_err),
        }
    }

    fn invalidate_reference_frames(
        &mut self,
        damaged_frame_id: u32,
        last_good_frame_id: u32,
    ) -> Result<bool, EncoderError> {
        if self.terminal_reason.is_some() {
            return Ok(false);
        }
        self.encoder
            .invalidate_reference_frames(damaged_frame_id, last_good_frame_id)
    }

    fn last_invalidation(&self) -> Option<ReferenceInvalidationRecord> {
        self.encoder.last_invalidation()
    }
}
