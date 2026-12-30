use prismadesk_proto::{ChromaFormat, VideoCodec};
use tracing::warn;

use crate::capture_dxgi_wgc::CapturedFrame;

use super::{
    EncodedFrameOutput, EncoderError, NvencSessionConfig, ReferenceInvalidationRecord,
    VideoEncoderBackend,
};

/// Advances through the confirmed single-stream 4:2:0 intersection from the cursor.
///
/// Only an active single-stream 4:2:0 stream skips its own codec (retrying the identical stream
/// would be pointless). Native 4:4:4 and Dual-NV12 fall back to the single-stream 4:2:0 profile
/// even for the same codec because chroma, lossless/QP settings and the dual-session pipeline
/// make it a distinct configuration.
fn next_confirmed_420_fallback(config: &NvencSessionConfig) -> Option<NvencSessionConfig> {
    let chain = &config.negotiated_420_chain;
    let mut next_index = config.negotiated_420_next_index;
    let skips_active_codec = config.chroma == ChromaFormat::Yuv420 && !config.dual_nv12_mode;
    while let Some(&codec) = chain.get(next_index) {
        next_index += 1;
        if skips_active_codec && codec == config.codec {
            continue;
        }
        let mut fallback = NvencSessionConfig::build_standard_420(
            codec,
            config.requested_quality_mode,
            config.width,
            config.height,
            config.target_fps,
            config.max_bitrate_kbps,
        );
        fallback.allow_h264_fallback = config.allow_h264_fallback;
        fallback.negotiated_420_chain = chain.clone();
        fallback.negotiated_420_next_index = next_index;
        fallback.degradation_reason = Some(if codec == VideoCodec::H264 {
            "first frame setup failed for the negotiated 4:2:0 codec; retrying once with H.264 4:2:0"
        } else {
            "first frame setup failed for the negotiated 4:2:0 codec; retrying with the next codec confirmed by both sides"
        });
        return Some(fallback);
    }
    None
}

/// Returns the fixed H.264 4:2:0 compatibility retry for profiles without remaining confirmed
/// chain candidates. H.264 4:2:0 itself is terminal, and clients that declared it undecodable
/// never receive it. When H.264 4:2:0 was already part of the confirmed intersection walked
/// above, it is not tried a second time as a separate compatibility baseline.
fn fixed_h264_fallback(config: &NvencSessionConfig) -> Option<NvencSessionConfig> {
    if !config.allow_h264_fallback {
        return None;
    }
    if config.codec == VideoCodec::H264 && config.chroma == ChromaFormat::Yuv420 {
        return None;
    }
    if config.negotiated_420_chain.contains(&VideoCodec::H264) {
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
    fallback.allow_h264_fallback = config.allow_h264_fallback;
    // Keep the exhausted intersection metadata so the fixed baseline remains terminal.
    fallback.negotiated_420_chain = config.negotiated_420_chain.clone();
    fallback.negotiated_420_next_index = fallback.negotiated_420_chain.len();
    fallback.degradation_reason = Some(
        "first frame setup failed for the negotiated codec/chroma; retrying once with H.264 4:2:0",
    );
    Some(fallback)
}

/// Returns the next fallback after the negotiated stream cannot produce a first frame.
///
/// A configuration negotiated from the client/host 4:2:0 intersection (single-stream 4:2:0 and,
/// for V2 clients, native 4:4:4 or Dual-NV12 as well) advances through the remaining confirmed
/// codecs in `negotiated_420_chain`. The fixed H.264 4:2:0 compatibility retry is used only once
/// the confirmed intersection is exhausted or when no intersection metadata exists (legacy
/// clients and `from_track_config`). A configuration whose client declared H.264 4:2:0
/// undecodable has no fixed retry either, because the client could not decode the fallback
/// stream.
pub(super) fn once(config: &NvencSessionConfig) -> Option<NvencSessionConfig> {
    next_confirmed_420_fallback(config).or_else(|| fixed_h264_fallback(config))
}

/// Adds the first-frame fallback chain to failures that occur during lazy first-frame
/// initialization.
///
/// A configuration with a client/host 4:2:0 intersection (single-stream 4:2:0 and, for V2
/// clients, native 4:4:4 or Dual-NV12) retries each next mutually confirmed codec once; legacy
/// profiles without per-codec 4:2:0 capabilities, including clients that sent no capability
/// advertisement, and `from_track_config` profiles keep the H.264 4:2:0 protocol compatibility
/// baseline. The factory only creates real hardware backends in production; test factories can
/// inject deterministic backends without making synthetic production output available.
pub(super) struct OneShotEncoder<F>
where
    F: FnMut(NvencSessionConfig) -> Result<Box<dyn VideoEncoderBackend>, EncoderError> + Send,
{
    /// Active backend. `None` after a failed backend was released to retry a successor, and in
    /// the terminal state, so a failed encoder and its driver sessions are never kept alive while
    /// another encoder is created.
    encoder: Option<Box<dyn VideoEncoderBackend>>,
    create: F,
    /// Configuration of the active or last-attempted backend; retained as inert metadata after
    /// the backend has been released so `config()` keeps reporting the last attempted profile.
    config: NvencSessionConfig,
    /// Backend identity and last invalidation of the active or last-attempted backend, retained
    /// as metadata after its release.
    is_hardware: bool,
    backend_name: &'static str,
    last_invalidation: Option<ReferenceInvalidationRecord>,
    /// 1-based id of the last complete frame returned through this wrapper.
    last_frame_id: u32,
    retry_blocked: bool,
    first_frame_pending: bool,
    terminal_reason: Option<String>,
    pending_fallback_config: Option<NvencSessionConfig>,
}

impl<F> OneShotEncoder<F>
where
    F: FnMut(NvencSessionConfig) -> Result<Box<dyn VideoEncoderBackend>, EncoderError> + Send,
{
    pub(super) fn new(encoder: Box<dyn VideoEncoderBackend>, create: F, retry_used: bool) -> Self {
        let config = encoder.config().clone();
        let is_hardware = encoder.is_hardware();
        let backend_name = encoder.backend_name();
        let last_invalidation = encoder.last_invalidation();
        let last_frame_id = encoder.last_frame_id();
        Self {
            encoder: Some(encoder),
            create,
            config,
            is_hardware,
            backend_name,
            last_invalidation,
            last_frame_id,
            retry_blocked: retry_used,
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

    /// Makes `encoder` the active backend and refreshes the retained metadata from it.
    fn adopt_backend(&mut self, encoder: Box<dyn VideoEncoderBackend>) {
        self.config = encoder.config().clone();
        self.is_hardware = encoder.is_hardware();
        self.backend_name = encoder.backend_name();
        self.last_invalidation = encoder.last_invalidation();
        self.last_frame_id = encoder.last_frame_id();
        self.encoder = Some(encoder);
    }

    /// Records the terminal state and releases every backend still held so a terminal track keeps
    /// only inert metadata (configuration, frame-id position, backend identity, error reason).
    fn fail_terminal(&mut self, reason: String) -> EncoderError {
        self.encoder = None;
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
        // The replacement encoder starts at the frame id the old backend would have used next,
        // so ids stay continuous across the swap. Capture that position and the failed
        // configuration first, then release the failed backend (and with it every NVENC session
        // it still holds) BEFORE creating any successor: near the driver's session limit a
        // successor can only open its sessions after the failed encoder has let go of them.
        let next_frame_id = self.last_frame_id.wrapping_add(1);
        self.encoder = None;
        let initial_error = first_err.to_string();
        let mut failed_config = initial_config;
        let mut last_err = initial_error.clone();
        let mut retries = 0usize;
        loop {
            // A previously consumed compatibility retry still allows the remaining confirmed
            // chain candidates; it only suppresses the fixed H.264 baseline.
            let next_fallback = if self.retry_blocked {
                next_confirmed_420_fallback(&failed_config)
            } else {
                failed_config.fallback_after_first_frame_failure()
            };
            let Some(fallback_config) = next_fallback else {
                let reason = if retries == 0 {
                    if self.retry_blocked {
                        format!(
                            "the track already used its H.264 4:2:0 compatibility retry: {first_err}"
                        )
                    } else if failed_config.allow_h264_fallback {
                        format!("terminal H.264 4:2:0 could not encode its first frame: {last_err}")
                    } else {
                        format!(
                            "first frame failed for negotiated {:?} {:?}; client cannot decode H.264 4:2:0: {last_err}",
                            failed_config.codec, failed_config.chroma
                        )
                    }
                } else if failed_config.codec == VideoCodec::H264
                    && failed_config.chroma == ChromaFormat::Yuv420
                {
                    format!(
                        "H.264 4:2:0 first-frame retry failed after {initial_error}: {last_err}"
                    )
                } else {
                    format!(
                        "first-frame fallback chain exhausted at {:?} {:?} after {initial_error}: {last_err}",
                        failed_config.codec, failed_config.chroma
                    )
                };
                self.config = failed_config;
                return Err(self.fail_terminal(reason));
            };
            retries += 1;
            warn!(
                error = %last_err,
                codec = ?fallback_config.codec,
                chroma = ?fallback_config.chroma,
                reason = fallback_config.degradation_reason,
                "lazy first-frame initialization failed; applying the next negotiated fallback"
            );
            let mut fallback = match (self.create)(fallback_config.clone()) {
                Ok(encoder) => encoder,
                Err(fallback_err) => {
                    // A candidate that cannot be created is recorded and skipped so the rest of
                    // the confirmed chain is still tried before the track becomes terminal.
                    self.pending_fallback_config = None;
                    last_err = format!(
                        "{:?} {:?} fallback creation failed after {:?} {:?}: {fallback_err}",
                        fallback_config.codec,
                        fallback_config.chroma,
                        failed_config.codec,
                        failed_config.chroma
                    );
                    failed_config = fallback_config;
                    self.config = failed_config.clone();
                    continue;
                }
            };
            fallback.set_next_frame_id(next_frame_id);
            fallback.force_keyframe();
            self.pending_fallback_config = Some(fallback_config.clone());
            let result = fallback.encode_frame(frame, true);
            match result {
                Ok(outputs) => {
                    self.adopt_backend(fallback);
                    self.first_frame_pending = false;
                    return Ok(outputs);
                }
                Err(fallback_err) => {
                    self.pending_fallback_config = None;
                    failed_config = fallback_config;
                    self.config = failed_config.clone();
                    last_err = fallback_err.to_string();
                    // The failed candidate must not keep its sessions alive while the next
                    // candidate is created.
                    drop(fallback);
                }
            }
        }
    }
}

impl<F> VideoEncoderBackend for OneShotEncoder<F>
where
    F: FnMut(NvencSessionConfig) -> Result<Box<dyn VideoEncoderBackend>, EncoderError> + Send,
{
    fn config(&self) -> &NvencSessionConfig {
        &self.config
    }

    fn take_fallback_config(&mut self) -> Option<NvencSessionConfig> {
        self.pending_fallback_config.take()
    }

    fn is_hardware(&self) -> bool {
        self.is_hardware
    }

    fn backend_name(&self) -> &'static str {
        self.backend_name
    }

    fn force_keyframe(&mut self) {
        if self.terminal_reason.is_none() {
            if let Some(encoder) = self.encoder.as_mut() {
                encoder.force_keyframe();
            }
        }
    }

    fn last_frame_id(&self) -> u32 {
        self.last_frame_id
    }

    fn set_next_frame_id(&mut self, next_frame_id: u32) {
        if self.terminal_reason.is_none() {
            if let Some(encoder) = self.encoder.as_mut() {
                encoder.set_next_frame_id(next_frame_id);
                let last_frame_id = encoder.last_frame_id();
                self.last_frame_id = last_frame_id;
            }
        }
    }

    fn reconfigure(&mut self, config: NvencSessionConfig) -> Result<(), EncoderError> {
        if self.terminal_reason.is_some() {
            return Err(self.stored_terminal_error());
        }
        let encoder = self
            .encoder
            .as_mut()
            .expect("active backend exists while non-terminal");
        encoder.reconfigure(config.clone())?;
        self.config = config;
        // A new configuration starts with its own fresh first-frame fallback chain.
        self.first_frame_pending = true;
        self.pending_fallback_config = None;
        self.retry_blocked = false;
        Ok(())
    }

    fn update_rate_in_place(&mut self, target_fps: u16, max_bitrate_kbps: u32) -> bool {
        if self.terminal_reason.is_some() || self.first_frame_pending {
            return false;
        }
        let Some(encoder) = self.encoder.as_mut() else {
            return false;
        };
        if encoder.update_rate_in_place(target_fps, max_bitrate_kbps) {
            self.config = encoder.config().clone();
            true
        } else {
            false
        }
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
            let encoder = self
                .encoder
                .as_mut()
                .expect("active backend exists while non-terminal");
            let (result, last_frame_id) = {
                let result = encoder.encode_frame(frame, force_idr);
                (result, encoder.last_frame_id())
            };
            self.last_frame_id = last_frame_id;
            return result;
        }
        let initial_config = self.config.clone();
        let (result, last_frame_id) = {
            let encoder = self
                .encoder
                .as_mut()
                .expect("active backend exists while non-terminal");
            let result = encoder.encode_frame(frame, force_idr);
            (result, encoder.last_frame_id())
        };
        match result {
            Ok(outputs) => {
                self.last_frame_id = last_frame_id;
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
        let Some(encoder) = self.encoder.as_mut() else {
            return Ok(false);
        };
        let result = encoder.invalidate_reference_frames(damaged_frame_id, last_good_frame_id);
        self.last_invalidation = encoder.last_invalidation();
        result
    }

    fn last_invalidation(&self) -> Option<ReferenceInvalidationRecord> {
        self.last_invalidation
    }
}
