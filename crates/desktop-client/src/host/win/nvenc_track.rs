//! First-frame compatibility fallback for NVENC tracks of the Windows desktop host.
//!
//! NVENC creates its hardware session lazily on the first encode. When that first encode fails
//! for the negotiated codec/chroma (for example an HEVC/AV1 4:4:4 or Dual-NV12 stream the
//! driver refuses), the track gets exactly one retry with the universally decodable H.264 4:2:0
//! profile. The retry forces an IDR and exposes the actual profile so the session can announce
//! it with `ConfigureVideoTrack`. If H.264 4:2:0 also fails, the track enters a terminal state:
//! later calls return the same distinguishable error and never rebuild the encoder again.
//! Clients that declared H.264 4:2:0 undecodable skip the retry: their first-frame failure is
//! immediately terminal, so no H.264 stream is ever created for them.

use prismadesk_host::capture_dxgi_wgc::CapturedFrame;
use prismadesk_host::encode_nvenc::{
    EncodedFrameOutput, EncoderError, NvencSessionConfig, VideoEncoderBackend,
};
use tracing::warn;

use super::{
    TrackQualityReport, normalize_actual_quality, track_profile_from_config, track_quality_report,
};
use crate::host::backend::TrackProfile;

/// Marker prefix of the terminal error returned when the H.264 4:2:0 compatibility profile
/// cannot encode its first frame either. The session layer must report this error to the peer
/// and stop the track instead of retrying the same configuration.
pub const TERMINAL_VIDEO_ENCODE_PREFIX: &str = "terminal video encode failure";

/// Reason recorded when the track would only produce H.264 4:2:0 for a client that declared
/// H.264 4:2:0 undecodable because no common 4:2:0 codec is available.
pub const UNDECODABLE_H264_420_REASON: &str =
    "client declared H.264 4:2:0 undecodable and no common 4:2:0 codec is available";

/// Returns whether `message` is the terminal first-frame compatibility error of a video track.
#[allow(dead_code)]
pub fn is_terminal_video_error(message: &str) -> bool {
    message.starts_with(TERMINAL_VIDEO_ENCODE_PREFIX)
}

/// Result of encoding one captured frame through [`NvencTrack::encode_frame`].
#[derive(Debug)]
pub(crate) struct EncodeStep {
    /// Encoder output for the captured frame.
    pub outputs: Vec<EncodedFrameOutput>,
    /// True when this call replaced the encoder with the single H.264 4:2:0 retry.
    pub fallback_applied: bool,
}

/// NVENC track state that owns the encoder plus the single first-frame compatibility retry.
pub(crate) struct NvencTrack {
    /// Active hardware encoder.
    encoder: Box<dyn VideoEncoderBackend>,
    /// True until the first non-empty encoder output is observed.
    awaiting_first_frame: bool,
    /// True once the single H.264 4:2:0 retry was attempted for the current configuration.
    fallback_attempted: bool,
    /// Terminal error returned after H.264 4:2:0 also failed; short-circuits every later call.
    terminal_error: Option<String>,
    /// Actual profile that the session must re-announce via `ConfigureVideoTrack`.
    pending_profile_update: Option<TrackProfile>,
}

impl NvencTrack {
    /// Wraps a freshly created hardware encoder.
    pub(crate) fn new(encoder: Box<dyn VideoEncoderBackend>) -> Self {
        Self {
            encoder,
            awaiting_first_frame: true,
            fallback_attempted: false,
            terminal_error: None,
            pending_profile_update: None,
        }
    }

    /// Returns the configuration the active encoder applies.
    pub(crate) fn config(&self) -> &NvencSessionConfig {
        self.encoder.config()
    }

    /// Latest 1-based frame id emitted by the active encoder (`0` before the first frame).
    pub(crate) fn last_frame_id(&self) -> u32 {
        self.encoder.last_frame_id()
    }

    /// Returns the active encoder for operations outside the first-frame fallback.
    pub(crate) fn encoder_mut(&mut self) -> &mut dyn VideoEncoderBackend {
        self.encoder.as_mut()
    }

    /// Applies a controller-driven configuration and re-arms the single first-frame retry.
    ///
    /// Terminal tracks stay terminal: a terminal encoder error is returned with
    /// [`TERMINAL_VIDEO_ENCODE_PREFIX`] so the session layer stops only this track.
    ///
    /// # Errors
    ///
    /// Returns the encoder reconfiguration error, or the terminal track error once terminal.
    pub(crate) fn reconfigure(&mut self, cfg: NvencSessionConfig) -> Result<(), String> {
        if let Some(error) = &self.terminal_error {
            return Err(error.clone());
        }
        if let Err(err) = self.encoder.reconfigure(cfg) {
            if err.is_terminal() {
                return Err(self.enter_terminal(format!("NVENC reconfigure: {err}")));
            }
            return Err(format!("NVENC reconfigure: {err}"));
        }
        self.awaiting_first_frame = true;
        self.fallback_attempted = false;
        self.terminal_error = None;
        self.pending_profile_update = None;
        Ok(())
    }

    /// Updates target frame rate and bitrate in-place via `nvEncReconfigureEncoder` without
    /// tearing down the hardware session or re-arming the first-frame fallback path.
    pub(crate) fn update_rate_in_place(&mut self, target_fps: u16, max_bitrate_kbps: u32) -> bool {
        if self.terminal_error.is_some() || self.awaiting_first_frame {
            return false;
        }
        self.encoder
            .update_rate_in_place(target_fps, max_bitrate_kbps)
    }

    /// Returns the requested and actual quality tiers of the active configuration.
    pub(crate) fn quality_report(&self) -> TrackQualityReport {
        let cfg = self.encoder.config();
        track_quality_report(
            cfg.requested_quality_mode,
            cfg.codec,
            cfg.chroma,
            cfg.degradation_reason,
        )
    }

    /// Returns the actual profile of the active configuration.
    pub(crate) fn profile(&self) -> TrackProfile {
        track_profile_from_config(self.encoder.config())
    }

    /// Takes the pending profile that must be re-announced after a first-frame fallback.
    pub(crate) fn take_profile_update(&mut self) -> Option<TrackProfile> {
        self.pending_profile_update.take()
    }

    /// Encodes one captured frame, applying the single H.264 4:2:0 retry after a first-frame
    /// failure.
    ///
    /// `create_encoder` builds a fresh hardware encoder for the compatibility configuration.
    /// The retry forces an IDR and the replacement's actual profile is queued for
    /// `ConfigureVideoTrack`. Once the terminal H.264 4:2:0 profile also fails, the returned
    /// error matches [`is_terminal_video_error`] and no later call rebuilds the encoder.
    ///
    /// # Errors
    ///
    /// Returns the encoder failure, or the terminal compatibility error once H.264 4:2:0 failed.
    pub(crate) fn encode_frame<F>(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
        create_encoder: F,
    ) -> Result<EncodeStep, String>
    where
        F: FnOnce(NvencSessionConfig) -> Box<dyn VideoEncoderBackend>,
    {
        if let Some(error) = &self.terminal_error {
            return Err(error.clone());
        }
        if self.encoder.config().is_known_undecodable() {
            return Err(self.enter_terminal(UNDECODABLE_H264_420_REASON.to_string()));
        }
        let requested_codec = self.encoder.config().codec;
        let requested_chroma = self.encoder.config().chroma;
        let requested_quality = self.encoder.config().requested_quality_mode;
        match self.encoder.encode_frame(frame, force_idr) {
            Ok(outputs) => {
                if !outputs.is_empty() {
                    self.awaiting_first_frame = false;
                }
                if let Some(actual) = self.encoder.take_fallback_config() {
                    // The encoder crate owns a lazy first-frame retry when the hardware encoder is
                    // wrapped by OneShotEncoder; surface its actual configuration once so the
                    // session can send ConfigureVideoTrack before relying on these frames.
                    self.fallback_attempted = true;
                    let report = track_quality_report(
                        actual.requested_quality_mode,
                        actual.codec,
                        actual.chroma,
                        actual.degradation_reason,
                    );
                    warn!(
                        requested_codec = ?requested_codec,
                        requested_chroma = ?requested_chroma,
                        requested_quality = ?requested_quality,
                        actual_codec = ?actual.codec,
                        actual_chroma = ?actual.chroma,
                        actual_quality = ?report.actual,
                        reason = report.degradation_reason,
                        "encoder applied its lazy first-frame fallback; re-announcing the actual profile"
                    );
                    self.pending_profile_update = Some(track_profile_from_config(&actual));
                    return Ok(EncodeStep {
                        outputs,
                        fallback_applied: true,
                    });
                }
                Ok(EncodeStep {
                    outputs,
                    fallback_applied: false,
                })
            }
            Err(first_err) => {
                if first_err.is_terminal() {
                    // The inner one-shot encoder already exhausted its single H.264 retry or is
                    // otherwise terminal; never create a second H.264 encoder here.
                    return Err(self.enter_terminal(format!("NVENC encode: {first_err}")));
                }
                if !self.awaiting_first_frame {
                    return Err(format!("NVENC encode: {first_err}"));
                }
                self.retry_with_h264_420(frame, first_err, create_encoder)
            }
        }
    }

    /// Performs the single H.264 4:2:0 retry, or enters the terminal state when the active
    /// profile is already terminal, H.264 4:2:0 is disallowed for the client, or the retry also
    /// fails.
    fn retry_with_h264_420<F>(
        &mut self,
        frame: &CapturedFrame,
        first_err: EncoderError,
        create_encoder: F,
    ) -> Result<EncodeStep, String>
    where
        F: FnOnce(NvencSessionConfig) -> Box<dyn VideoEncoderBackend>,
    {
        let fallback = if self.fallback_attempted {
            None
        } else {
            self.encoder.config().fallback_after_first_frame_failure()
        };
        let Some(fallback) = fallback else {
            let detail = if self.encoder.config().allow_h264_fallback {
                format!("H.264 4:2:0 first frame failed: {first_err}")
            } else {
                format!(
                    "first frame failed for negotiated {:?} {:?}; client cannot decode H.264 4:2:0: {first_err}",
                    self.encoder.config().codec,
                    self.encoder.config().chroma
                )
            };
            return Err(self.enter_terminal(detail));
        };
        self.fallback_attempted = true;
        // Keep the desktop host's actual-tier rule even if the encoder crate's helper still
        // reports the requested tier for a 4:2:0 fallback.
        let fallback = normalize_actual_quality(fallback);
        warn!(
            codec = ?self.encoder.config().codec,
            chroma = ?self.encoder.config().chroma,
            error = %first_err,
            reason = fallback.degradation_reason,
            "first NVENC frame failed; retrying once with H.264 4:2:0"
        );
        // Continue frame ids from the replaced encoder so the peer never sees a gap.
        let next_frame_id = self.encoder.last_frame_id().wrapping_add(1);
        let mut replacement = create_encoder(fallback);
        if !replacement.is_hardware() {
            return Err(self.enter_terminal(format!(
                "H.264 4:2:0 encoder unavailable after first-frame failure: {first_err}"
            )));
        }
        replacement.set_next_frame_id(next_frame_id);
        replacement.force_keyframe();
        match replacement.encode_frame(frame, true) {
            Ok(outputs) => {
                self.encoder = replacement;
                if !outputs.is_empty() {
                    self.awaiting_first_frame = false;
                }
                self.pending_profile_update =
                    Some(track_profile_from_config(self.encoder.config()));
                let report = self.quality_report();
                warn!(
                    codec = ?self.encoder.config().codec,
                    chroma = ?self.encoder.config().chroma,
                    actual_quality = ?report.actual,
                    reason = report.degradation_reason,
                    "NVENC track switched to H.264 4:2:0 after first-frame failure"
                );
                Ok(EncodeStep {
                    outputs,
                    fallback_applied: true,
                })
            }
            Err(second_err) => Err(self.enter_terminal(format!(
                "H.264 4:2:0 compatibility retry failed: {second_err}"
            ))),
        }
    }

    /// Records and returns the distinguishable terminal error.
    fn enter_terminal(&mut self, detail: String) -> String {
        let message = format!("{TERMINAL_VIDEO_ENCODE_PREFIX}: {detail}");
        self.terminal_error = Some(message.clone());
        message
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use bytes::Bytes;
    use prismadesk_host::capture_dxgi_wgc::CapturedPixelSource;
    use prismadesk_host::encode_nvenc::{
        ClientCodecCaps, GpuCapabilityProfile, ReferenceInvalidationRecord,
        wrap_with_first_frame_fallback,
    };
    use prismadesk_proto::{
        Chroma420Caps, ChromaFormat, ColorBitDepth, EncodeQualityMode, VideoCodec,
    };

    use super::*;
    use crate::host::backend::{ClientCaps, format_tag};
    use crate::host::win::{baseline_codec, track_quality_report};

    #[derive(Default)]
    struct FakeCalls {
        encode_calls: usize,
        forced_ids: Vec<bool>,
        force_keyframe_calls: usize,
        reconfigure_calls: usize,
        failures_left: usize,
        partial_failures_left: usize,
        terminal_reconfigure: bool,
        reject_reconfigure: bool,
    }

    struct FakeEncoder {
        cfg: NvencSessionConfig,
        hardware: bool,
        calls: Arc<Mutex<FakeCalls>>,
        next_frame_id: u32,
        last_emitted_frame_id: u32,
    }

    impl FakeEncoder {
        fn new(cfg: NvencSessionConfig, calls: Arc<Mutex<FakeCalls>>) -> Self {
            Self {
                cfg,
                hardware: true,
                calls,
                next_frame_id: 1,
                last_emitted_frame_id: 0,
            }
        }

        fn synthetic(mut self) -> Self {
            self.hardware = false;
            self
        }
    }

    impl VideoEncoderBackend for FakeEncoder {
        fn config(&self) -> &NvencSessionConfig {
            &self.cfg
        }

        fn is_hardware(&self) -> bool {
            self.hardware
        }

        fn force_keyframe(&mut self) {
            self.calls.lock().unwrap().force_keyframe_calls += 1;
        }

        fn reconfigure(&mut self, config: NvencSessionConfig) -> Result<(), EncoderError> {
            let mut calls = self.calls.lock().unwrap();
            calls.reconfigure_calls += 1;
            if calls.terminal_reconfigure {
                return Err(EncoderError::TerminalEncoder {
                    reason: "injected terminal reconfigure".into(),
                });
            }
            if calls.reject_reconfigure {
                return Err(EncoderError::InvalidConfig(
                    "injected invalid reconfigure".into(),
                ));
            }
            drop(calls);
            self.cfg = config;
            Ok(())
        }

        fn last_frame_id(&self) -> u32 {
            self.last_emitted_frame_id
        }

        fn set_next_frame_id(&mut self, next_frame_id: u32) {
            self.next_frame_id = next_frame_id;
            self.last_emitted_frame_id = next_frame_id.wrapping_sub(1);
        }

        fn encode_frame(
            &mut self,
            _frame: &CapturedFrame,
            force_idr: bool,
        ) -> Result<Vec<EncodedFrameOutput>, EncoderError> {
            // Reserve the attempt id before the failure point, mirroring lazy NVENC startup.
            let frame_id = self.last_emitted_frame_id.wrapping_add(1);
            self.next_frame_id = frame_id;
            let mut calls = self.calls.lock().unwrap();
            calls.encode_calls += 1;
            calls.forced_ids.push(force_idr);
            if calls.failures_left > 0 {
                calls.failures_left -= 1;
                return Err(EncoderError::NotInitialized);
            }
            if calls.partial_failures_left > 0 {
                calls.partial_failures_left -= 1;
                return Err(EncoderError::NvencCall {
                    call: "fakeSecondSubstream",
                    status: 1,
                    detail: "injected unreturned partial output".into(),
                });
            }
            self.last_emitted_frame_id = frame_id;
            self.next_frame_id = frame_id.wrapping_add(1);
            Ok(vec![EncodedFrameOutput {
                substream_id: 0,
                frame_id,
                is_keyframe: force_idr,
                is_intra_refresh: false,
                host_encode_us: 10,
                format_tag: format_tag(self.cfg.codec, self.cfg.chroma),
                capture_pts_us: 1,
                bitstream: Bytes::from_static(&[0, 0, 0, 1]),
            }])
        }

        fn invalidate_reference_frames(
            &mut self,
            _damaged_frame_id: u32,
            _last_good_frame_id: u32,
        ) -> Result<bool, EncoderError> {
            Ok(false)
        }

        fn last_invalidation(&self) -> Option<ReferenceInvalidationRecord> {
            None
        }
    }

    fn frame() -> CapturedFrame {
        CapturedFrame {
            surface_id: 0,
            width: 1920,
            height: 1080,
            frame_seq: 1,
            capture_timestamp_us: 1,
            dirty_rects: Vec::new(),
            cursor_update: None,
            pixels: CapturedPixelSource::CpuBgra(Vec::new()),
        }
    }

    fn client_caps(
        hevc_444: bool,
        av1_444: bool,
        dual_nv12_shader: bool,
    ) -> (ClientCodecCaps, ClientCaps) {
        (
            ClientCodecCaps {
                supports_hevc_444_hw: hevc_444,
                supports_av1_444_hw: av1_444,
                supports_dual_nv12_shader: dual_nv12_shader,
                supports_hdr10: false,
                max_refresh_hz: 60,
                supports_420: None,
            },
            ClientCaps {
                supports_hevc_444_hw: hevc_444,
                supports_av1_444_hw: av1_444,
                supports_dual_nv12_shader: dual_nv12_shader,
                supports_hdr10: false,
                max_refresh_hz: 60,
                supports_420: None,
            },
        )
    }

    fn negotiated_config(
        quality: EncodeQualityMode,
        hevc_444: bool,
        av1_444: bool,
        dual_nv12_shader: bool,
    ) -> NvencSessionConfig {
        let host = GpuCapabilityProfile::rtx_5070_ti();
        let (codec_caps, client) = client_caps(hevc_444, av1_444, dual_nv12_shader);
        baseline_codec(
            NvencSessionConfig::negotiate(&host, &codec_caps, quality, 1920, 1080, 60, 20_000),
            &client,
        )
    }

    fn hevc_444_config() -> NvencSessionConfig {
        negotiated_config(EncodeQualityMode::VisualLossless444, true, false, false)
    }

    fn av1_444_config() -> NvencSessionConfig {
        negotiated_config(EncodeQualityMode::VisualLossless444, true, true, false)
    }

    fn dual_nv12_config() -> NvencSessionConfig {
        negotiated_config(EncodeQualityMode::AdaptiveWan, false, false, true)
    }

    #[test]
    fn first_frame_failure_retries_once_with_h264_420_forced_idr_and_exposes_profile() {
        let initial_cfg = hevc_444_config();
        assert_eq!(initial_cfg.codec, VideoCodec::Hevc);
        assert_eq!(initial_cfg.chroma, ChromaFormat::Yuv444Native);

        let original_calls = Arc::new(Mutex::new(FakeCalls {
            failures_left: 1,
            ..FakeCalls::default()
        }));
        let replacement_calls = Arc::new(Mutex::new(FakeCalls::default()));
        let mut track = NvencTrack::new(Box::new(FakeEncoder::new(
            initial_cfg.clone(),
            original_calls.clone(),
        )));

        let factory_calls = Arc::new(Mutex::new(Vec::<NvencSessionConfig>::new()));
        let factory = {
            let factory_calls = factory_calls.clone();
            let replacement_calls = replacement_calls.clone();
            move |cfg: NvencSessionConfig| -> Box<dyn VideoEncoderBackend> {
                factory_calls.lock().unwrap().push(cfg.clone());
                Box::new(FakeEncoder::new(cfg, replacement_calls.clone()))
            }
        };
        let step = track
            .encode_frame(&frame(), false, factory)
            .expect("the single H.264 4:2:0 retry must succeed");
        assert!(step.fallback_applied);
        assert_eq!(step.outputs.len(), 1);
        assert_eq!(step.outputs[0].frame_id, 1);
        assert!(step.outputs[0].is_keyframe, "the retry must force an IDR");

        // Original encoder was attempted exactly once and never reconfigured.
        {
            let calls = original_calls.lock().unwrap();
            assert_eq!(calls.encode_calls, 1);
            assert_eq!(calls.reconfigure_calls, 0);
            assert_eq!(calls.force_keyframe_calls, 0);
        }
        // Exactly one replacement was created with H.264 4:2:0 and the original request kept.
        {
            let created = factory_calls.lock().unwrap();
            assert_eq!(created.len(), 1);
            let cfg = &created[0];
            assert_eq!(cfg.codec, VideoCodec::H264);
            assert_eq!(cfg.chroma, ChromaFormat::Yuv420);
            assert!(!cfg.dual_nv12_mode);
            assert_eq!(cfg.chroma_format_idc, 1);
            assert_eq!(cfg.const_qp, None);
            assert_eq!(cfg.width, initial_cfg.width);
            assert_eq!(cfg.height, initial_cfg.height);
            assert_eq!(cfg.target_fps, initial_cfg.target_fps);
            assert_eq!(cfg.max_bitrate_kbps, initial_cfg.max_bitrate_kbps);
            assert_eq!(
                cfg.requested_quality_mode,
                EncodeQualityMode::VisualLossless444
            );
            assert_eq!(cfg.quality_mode, EncodeQualityMode::AdaptiveWan);
            assert!(
                cfg.degradation_reason
                    .is_some_and(|reason| reason.contains("first frame"))
            );
        }
        // Retry forced IDR both through force_keyframe and the encode call.
        {
            let calls = replacement_calls.lock().unwrap();
            assert_eq!(calls.encode_calls, 1);
            assert_eq!(calls.forced_ids, vec![true]);
            assert_eq!(calls.force_keyframe_calls, 1);
        }

        // Actual config and quality report expose the compatibility profile.
        assert_eq!(track.config().codec, VideoCodec::H264);
        assert_eq!(track.config().chroma, ChromaFormat::Yuv420);
        let report = track.quality_report();
        assert_eq!(report.requested, EncodeQualityMode::VisualLossless444);
        assert_eq!(report.actual, EncodeQualityMode::AdaptiveWan);
        assert!(report.degradation_reason.is_some());

        // The resulting profile is announced once.
        let profile = track
            .take_profile_update()
            .expect("fallback must expose the actual profile for ConfigureVideoTrack");
        assert_eq!(profile.codec, VideoCodec::H264);
        assert_eq!(profile.chroma, ChromaFormat::Yuv420);
        assert_eq!(profile.quality_mode, EncodeQualityMode::AdaptiveWan);
        assert_eq!(profile.bit_depth, ColorBitDepth::Bit8Sdr);
        assert_eq!(profile.width, initial_cfg.width);
        assert_eq!(profile.height, initial_cfg.height);
        assert_eq!(profile.target_fps, initial_cfg.target_fps);
        assert_eq!(profile.max_bitrate_kbps, initial_cfg.max_bitrate_kbps);
        assert!(track.take_profile_update().is_none());

        // The following frame uses the replacement encoder without another rebuild.
        let next = track
            .encode_frame(&frame(), false, |_| panic!("no second rebuild may happen"))
            .expect("the replacement encoder keeps encoding");
        assert!(!next.fallback_applied);
        assert_eq!(replacement_calls.lock().unwrap().encode_calls, 2);
        assert_eq!(factory_calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn terminal_h264_retry_failure_is_distinguishable_and_never_rebuilds_again() {
        let initial_cfg = dual_nv12_config();
        assert_eq!(initial_cfg.codec, VideoCodec::H264);
        assert_eq!(initial_cfg.chroma, ChromaFormat::Yuv444DualNv12);

        let original_calls = Arc::new(Mutex::new(FakeCalls {
            failures_left: 1,
            ..FakeCalls::default()
        }));
        let replacement_calls = Arc::new(Mutex::new(FakeCalls {
            failures_left: 1,
            ..FakeCalls::default()
        }));
        let mut track = NvencTrack::new(Box::new(FakeEncoder::new(
            initial_cfg,
            original_calls.clone(),
        )));
        let factory_calls = Arc::new(Mutex::new(0usize));
        let factory = {
            let factory_calls = factory_calls.clone();
            let replacement_calls = replacement_calls.clone();
            move |cfg: NvencSessionConfig| -> Box<dyn VideoEncoderBackend> {
                *factory_calls.lock().unwrap() += 1;
                Box::new(FakeEncoder::new(cfg, replacement_calls.clone()))
            }
        };

        let error = track
            .encode_frame(&frame(), false, factory)
            .expect_err("a terminal H.264 4:2:0 failure must be reported");
        assert!(is_terminal_video_error(&error), "unexpected error: {error}");
        assert_eq!(*factory_calls.lock().unwrap(), 1);
        {
            let calls = replacement_calls.lock().unwrap();
            assert_eq!(calls.encode_calls, 1);
            assert_eq!(calls.forced_ids, vec![true]);
        }
        assert!(track.take_profile_update().is_none());

        // Every later call returns the same terminal error without encoding or rebuilding again.
        for _ in 0..3 {
            let again = track
                .encode_frame(&frame(), false, |_| {
                    panic!("terminal track must not rebuild")
                })
                .expect_err("terminal state must stay failed");
            assert!(is_terminal_video_error(&again));
            assert_eq!(again, error);
        }
        assert_eq!(*factory_calls.lock().unwrap(), 1);
        assert_eq!(original_calls.lock().unwrap().encode_calls, 1);
        assert_eq!(replacement_calls.lock().unwrap().encode_calls, 1);
    }

    #[test]
    fn terminal_h264_420_first_frame_failure_never_builds_a_fallback() {
        let cfg = negotiated_config(EncodeQualityMode::VisualLossless444, false, false, false);
        assert_eq!(cfg.codec, VideoCodec::H264);
        assert_eq!(cfg.chroma, ChromaFormat::Yuv420);
        let calls = Arc::new(Mutex::new(FakeCalls {
            failures_left: 1,
            ..FakeCalls::default()
        }));
        let mut track = NvencTrack::new(Box::new(FakeEncoder::new(cfg, calls.clone())));

        let error = track
            .encode_frame(&frame(), false, |_| {
                panic!("terminal H.264 must not rebuild")
            })
            .expect_err("terminal failure must be reported");
        assert!(is_terminal_video_error(&error), "unexpected error: {error}");
        assert_eq!(calls.lock().unwrap().encode_calls, 1);
        assert!(track.take_profile_update().is_none());

        let again = track
            .encode_frame(&frame(), false, |_| {
                panic!("terminal H.264 must not rebuild")
            })
            .expect_err("terminal state must stay failed");
        assert_eq!(again, error);
        assert_eq!(calls.lock().unwrap().encode_calls, 1);
    }

    #[test]
    fn non_hardware_fallback_encoder_is_terminal_and_not_retried() {
        let initial_cfg = av1_444_config();
        assert_eq!(initial_cfg.codec, VideoCodec::Av1);
        let original_calls = Arc::new(Mutex::new(FakeCalls {
            failures_left: 1,
            ..FakeCalls::default()
        }));
        let mut track = NvencTrack::new(Box::new(FakeEncoder::new(
            initial_cfg,
            original_calls.clone(),
        )));
        let factory_calls = Arc::new(Mutex::new(0usize));
        let factory = {
            let factory_calls = factory_calls.clone();
            move |cfg: NvencSessionConfig| -> Box<dyn VideoEncoderBackend> {
                *factory_calls.lock().unwrap() += 1;
                Box::new(
                    FakeEncoder::new(cfg, Arc::new(Mutex::new(FakeCalls::default()))).synthetic(),
                )
            }
        };

        let error = track
            .encode_frame(&frame(), false, factory)
            .expect_err("a synthetic fallback encoder is not a usable compatibility path");
        assert!(is_terminal_video_error(&error));
        assert_eq!(*factory_calls.lock().unwrap(), 1);
        assert!(track.take_profile_update().is_none());

        let again = track
            .encode_frame(&frame(), false, |_| {
                panic!("terminal track must not rebuild")
            })
            .expect_err("terminal state must stay failed");
        assert_eq!(again, error);
        assert_eq!(*factory_calls.lock().unwrap(), 1);
        assert_eq!(original_calls.lock().unwrap().encode_calls, 1);
    }

    #[test]
    fn later_failures_after_first_output_do_not_rebuild_and_reconfigure_rearms_once() {
        let cfg = hevc_444_config();
        let calls = Arc::new(Mutex::new(FakeCalls::default()));
        let mut track = NvencTrack::new(Box::new(FakeEncoder::new(cfg.clone(), calls.clone())));

        // The first frame succeeds, so the single fallback is disarmed.
        let first = track
            .encode_frame(&frame(), false, |_| {
                panic!("healthy track must not rebuild")
            })
            .expect("first frame succeeds");
        assert!(!first.fallback_applied);

        // A later failure is an ordinary error handled by the session failure budget.
        calls.lock().unwrap().failures_left = 1;
        let error = track
            .encode_frame(&frame(), false, |_| {
                panic!("later failure must not rebuild")
            })
            .expect_err("later failure must surface as an error");
        assert!(!is_terminal_video_error(&error));
        assert!(error.starts_with("NVENC encode:"));
        assert_eq!(calls.lock().unwrap().encode_calls, 2);

        // A controller-driven reconfigure re-arms exactly one compatibility retry.
        track
            .reconfigure(cfg)
            .expect("reconfigure back to the negotiated profile");
        calls.lock().unwrap().failures_left = 1;
        let replacement_calls = Arc::new(Mutex::new(FakeCalls::default()));
        let factory_calls = Arc::new(Mutex::new(0usize));
        let factory = {
            let factory_calls = factory_calls.clone();
            let replacement_calls = replacement_calls.clone();
            move |cfg: NvencSessionConfig| -> Box<dyn VideoEncoderBackend> {
                *factory_calls.lock().unwrap() += 1;
                Box::new(FakeEncoder::new(cfg, replacement_calls.clone()))
            }
        };
        let step = track
            .encode_frame(&frame(), false, factory)
            .expect("the re-armed retry succeeds once");
        assert!(step.fallback_applied);
        assert_eq!(*factory_calls.lock().unwrap(), 1);
        assert_eq!(track.config().codec, VideoCodec::H264);
        assert_eq!(track.config().chroma, ChromaFormat::Yuv420);
        assert!(track.take_profile_update().is_some());

        let later = track
            .encode_frame(&frame(), false, |_| panic!("no second rebuild may happen"))
            .expect("replacement keeps encoding");
        assert!(!later.fallback_applied);
        assert_eq!(*factory_calls.lock().unwrap(), 1);
    }

    #[test]
    fn first_frame_fallback_only_ever_selects_h264_420() {
        let mut hevc_420 = hevc_444_config();
        hevc_420.chroma = ChromaFormat::Yuv420;
        hevc_420.chroma_format_idc = 1;
        hevc_420.dual_nv12_mode = false;
        hevc_420.quality_mode = EncodeQualityMode::AdaptiveWan;

        let mut av1_420 = av1_444_config();
        av1_420.chroma = ChromaFormat::Yuv420;
        av1_420.chroma_format_idc = 1;
        av1_420.dual_nv12_mode = false;
        av1_420.quality_mode = EncodeQualityMode::AdaptiveWan;

        let hw_lossless =
            negotiated_config(EncodeQualityMode::HardwareLossless, true, false, false);
        assert_eq!(hw_lossless.codec, VideoCodec::Hevc);
        assert_eq!(hw_lossless.chroma, ChromaFormat::Yuv444Native);

        let configs = [
            hevc_444_config(),
            av1_444_config(),
            dual_nv12_config(),
            hevc_420,
            av1_420,
            hw_lossless,
        ];
        for initial in configs {
            assert_ne!(
                (initial.codec, initial.chroma),
                (VideoCodec::H264, ChromaFormat::Yuv420),
                "test inputs must start above the terminal compatibility profile"
            );
            let original_calls = Arc::new(Mutex::new(FakeCalls {
                failures_left: 1,
                ..FakeCalls::default()
            }));
            let replacement_calls = Arc::new(Mutex::new(FakeCalls::default()));
            let mut track =
                NvencTrack::new(Box::new(FakeEncoder::new(initial.clone(), original_calls)));
            let factory_calls = Arc::new(Mutex::new(Vec::<NvencSessionConfig>::new()));
            let factory = {
                let factory_calls = factory_calls.clone();
                let replacement_calls = replacement_calls.clone();
                move |cfg: NvencSessionConfig| -> Box<dyn VideoEncoderBackend> {
                    factory_calls.lock().unwrap().push(cfg.clone());
                    Box::new(FakeEncoder::new(cfg, replacement_calls.clone()))
                }
            };
            let step = track
                .encode_frame(&frame(), false, factory)
                .expect("compatibility retry must succeed");
            assert!(step.fallback_applied);
            let created = factory_calls.lock().unwrap();
            assert_eq!(created.len(), 1);
            assert_eq!(created[0].codec, VideoCodec::H264);
            assert_eq!(created[0].chroma, ChromaFormat::Yuv420);
            assert_eq!(created[0].bit_depth, ColorBitDepth::Bit8Sdr);
            assert!(!created[0].dual_nv12_mode);
            assert_eq!(
                created[0].requested_quality_mode,
                initial.requested_quality_mode
            );
            assert_eq!(
                created[0].quality_mode,
                track_quality_report(
                    initial.requested_quality_mode,
                    VideoCodec::H264,
                    ChromaFormat::Yuv420,
                    None,
                )
                .actual
            );
            assert_eq!(track.config().codec, VideoCodec::H264);
            assert_eq!(track.config().chroma, ChromaFormat::Yuv420);
        }
    }

    #[test]
    fn h264_undecodable_config_first_frame_failure_is_terminal_without_fallback_encoder() {
        let host = GpuCapabilityProfile::rtx_5070_ti();
        let hevc_420 = Chroma420Caps {
            h264: false,
            hevc: true,
            av1: false,
        };
        let codec_caps = ClientCodecCaps {
            supports_hevc_444_hw: false,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: false,
            supports_hdr10: false,
            max_refresh_hz: 60,
            supports_420: Some(hevc_420),
        };
        let client = ClientCaps {
            supports_hevc_444_hw: false,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: false,
            supports_hdr10: false,
            max_refresh_hz: 60,
            supports_420: Some(hevc_420),
        };
        let cfg = baseline_codec(
            NvencSessionConfig::negotiate(
                &host,
                &codec_caps,
                EncodeQualityMode::AdaptiveWan,
                1920,
                1080,
                60,
                20_000,
            ),
            &client,
        );
        assert_eq!(cfg.codec, VideoCodec::Hevc);
        assert_eq!(cfg.chroma, ChromaFormat::Yuv420);
        assert!(!cfg.allow_h264_fallback);

        // baseline_codec rewrites the profile without clearing the negotiation flag.
        let mut rewritten = cfg.clone();
        rewritten.codec = VideoCodec::H264;
        rewritten.chroma = ChromaFormat::Yuv444DualNv12;
        rewritten.dual_nv12_mode = true;
        let repaired = baseline_codec(
            rewritten,
            &ClientCaps {
                supports_dual_nv12_shader: true,
                ..client
            },
        );
        assert_eq!(repaired.codec, VideoCodec::Hevc);
        assert_eq!(repaired.chroma, ChromaFormat::Yuv444DualNv12);
        assert!(!repaired.allow_h264_fallback);

        let calls = Arc::new(Mutex::new(FakeCalls {
            failures_left: 1,
            ..FakeCalls::default()
        }));
        let mut track = NvencTrack::new(Box::new(FakeEncoder::new(cfg, calls.clone())));

        let error = track
            .encode_frame(&frame(), false, |_| {
                panic!("a client that cannot decode H.264 must not get an H.264 fallback encoder")
            })
            .expect_err("the first-frame failure must be terminal without a fallback");
        assert!(is_terminal_video_error(&error), "unexpected error: {error}");
        assert_eq!(track.config().codec, VideoCodec::Hevc);
        assert_eq!(track.config().chroma, ChromaFormat::Yuv420);
        assert!(track.take_profile_update().is_none());
        assert_eq!(calls.lock().unwrap().encode_calls, 1);

        let again = track
            .encode_frame(&frame(), false, |_| {
                panic!("terminal track must not rebuild")
            })
            .expect_err("terminal state must stay failed");
        assert_eq!(again, error);
        assert_eq!(calls.lock().unwrap().encode_calls, 1);
    }

    #[test]
    fn allow_h264_fallback_true_preserves_single_hevc_to_h264_retry() {
        let host = GpuCapabilityProfile::rtx_5070_ti();
        let legacy_codec_caps = ClientCodecCaps {
            supports_hevc_444_hw: true,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: false,
            supports_hdr10: false,
            max_refresh_hz: 60,
            supports_420: None,
        };
        let legacy_client = ClientCaps {
            supports_hevc_444_hw: true,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: false,
            supports_hdr10: false,
            max_refresh_hz: 60,
            supports_420: None,
        };
        let cfg = baseline_codec(
            NvencSessionConfig::negotiate(
                &host,
                &legacy_codec_caps,
                EncodeQualityMode::AdaptiveWan,
                1920,
                1080,
                60,
                20_000,
            ),
            &legacy_client,
        );
        assert_eq!(cfg.codec, VideoCodec::Hevc);
        assert_eq!(cfg.chroma, ChromaFormat::Yuv420);
        assert!(cfg.allow_h264_fallback);

        let original_calls = Arc::new(Mutex::new(FakeCalls {
            failures_left: 1,
            ..FakeCalls::default()
        }));
        let replacement_calls = Arc::new(Mutex::new(FakeCalls::default()));
        let mut track = NvencTrack::new(Box::new(FakeEncoder::new(cfg, original_calls)));

        let factory_calls = Arc::new(Mutex::new(Vec::<NvencSessionConfig>::new()));
        let factory = {
            let factory_calls = factory_calls.clone();
            let replacement_calls = replacement_calls.clone();
            move |cfg: NvencSessionConfig| -> Box<dyn VideoEncoderBackend> {
                factory_calls.lock().unwrap().push(cfg.clone());
                Box::new(FakeEncoder::new(cfg, replacement_calls.clone()))
            }
        };
        let step = track
            .encode_frame(&frame(), false, factory)
            .expect("the legacy client keeps its single H.264 4:2:0 retry");
        assert!(step.fallback_applied);
        assert_eq!(step.outputs.len(), 1);
        assert!(step.outputs[0].is_keyframe);
        let created = factory_calls.lock().unwrap();
        assert_eq!(created.len(), 1);
        assert_eq!(created[0].codec, VideoCodec::H264);
        assert_eq!(created[0].chroma, ChromaFormat::Yuv420);
        assert_eq!(track.config().codec, VideoCodec::H264);
        assert_eq!(track.config().chroma, ChromaFormat::Yuv420);
        let profile = track
            .take_profile_update()
            .expect("the fallback profile must be re-announced");
        assert_eq!(profile.codec, VideoCodec::H264);
        assert_eq!(profile.chroma, ChromaFormat::Yuv420);
        assert_eq!(replacement_calls.lock().unwrap().encode_calls, 1);
    }

    #[test]
    fn inner_one_shot_fallback_is_surfaced_once_by_the_desktop_track() {
        let initial_cfg = av1_444_config();
        assert_eq!(initial_cfg.codec, VideoCodec::Av1);
        assert_eq!(initial_cfg.chroma, ChromaFormat::Yuv444Native);
        assert!(initial_cfg.allow_h264_fallback);

        let original_calls = Arc::new(Mutex::new(FakeCalls {
            failures_left: 1,
            ..FakeCalls::default()
        }));
        let replacement_calls = Arc::new(Mutex::new(FakeCalls::default()));
        let factory_calls = Arc::new(Mutex::new(Vec::<NvencSessionConfig>::new()));
        let create = {
            let factory_calls = factory_calls.clone();
            let replacement_calls = replacement_calls.clone();
            move |cfg: NvencSessionConfig| -> Result<Box<dyn VideoEncoderBackend>, EncoderError> {
                factory_calls.lock().unwrap().push(cfg.clone());
                Ok(Box::new(FakeEncoder::new(cfg, replacement_calls.clone())))
            }
        };
        let inner = wrap_with_first_frame_fallback(
            Box::new(FakeEncoder::new(initial_cfg.clone(), original_calls.clone())),
            create,
        );
        let mut track = NvencTrack::new(inner);

        let step = track
            .encode_frame(&frame(), false, |_| {
                panic!("the desktop track must not create a second fallback encoder")
            })
            .expect("the inner H.264 4:2:0 retry produces the first frame");
        assert!(step.fallback_applied);
        assert_eq!(step.outputs.len(), 1);
        assert!(step.outputs[0].is_keyframe);
        assert_eq!(
            step.outputs[0].format_tag,
            format_tag(VideoCodec::H264, ChromaFormat::Yuv420)
        );

        // Exactly one inner compatibility encoder was created for the failed original config.
        {
            let created = factory_calls.lock().unwrap();
            assert_eq!(created.len(), 1);
            assert_eq!(created[0].codec, VideoCodec::H264);
            assert_eq!(created[0].chroma, ChromaFormat::Yuv420);
            assert_eq!(
                created[0].requested_quality_mode,
                EncodeQualityMode::VisualLossless444
            );
        }
        assert_eq!(original_calls.lock().unwrap().encode_calls, 1);
        {
            let calls = replacement_calls.lock().unwrap();
            assert_eq!(calls.encode_calls, 1);
            assert_eq!(calls.forced_ids, vec![true]);
            assert_eq!(calls.force_keyframe_calls, 1);
        }
        assert_eq!(track.config().codec, VideoCodec::H264);
        assert_eq!(track.config().chroma, ChromaFormat::Yuv420);

        // The desktop wrapper exposes the actual profile exactly once.
        let profile = track
            .take_profile_update()
            .expect("the inner fallback must queue ConfigureVideoTrack");
        assert_eq!(profile.codec, VideoCodec::H264);
        assert_eq!(profile.chroma, ChromaFormat::Yuv420);
        assert_eq!(profile.quality_mode, EncodeQualityMode::AdaptiveWan);
        assert_eq!(profile.width, initial_cfg.width);
        assert_eq!(profile.height, initial_cfg.height);
        assert!(track.take_profile_update().is_none());

        let report = track.quality_report();
        assert_eq!(report.requested, EncodeQualityMode::VisualLossless444);
        assert_eq!(report.actual, EncodeQualityMode::AdaptiveWan);
        assert!(report.degradation_reason.is_some());

        let next = track
            .encode_frame(&frame(), false, |_| panic!("no second rebuild may happen"))
            .expect("the inner replacement encoder keeps encoding");
        assert!(!next.fallback_applied);
        assert_eq!(replacement_calls.lock().unwrap().encode_calls, 2);
        assert_eq!(factory_calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn inner_terminal_fallback_failure_is_not_retried_by_the_desktop_track() {
        let initial_cfg = av1_444_config();
        let original_calls = Arc::new(Mutex::new(FakeCalls {
            failures_left: 1,
            ..FakeCalls::default()
        }));
        let replacement_calls = Arc::new(Mutex::new(FakeCalls {
            failures_left: 1,
            ..FakeCalls::default()
        }));
        let factory_calls = Arc::new(Mutex::new(0usize));
        let create = {
            let factory_calls = factory_calls.clone();
            let replacement_calls = replacement_calls.clone();
            move |cfg: NvencSessionConfig| -> Result<Box<dyn VideoEncoderBackend>, EncoderError> {
                *factory_calls.lock().unwrap() += 1;
                Ok(Box::new(FakeEncoder::new(cfg, replacement_calls.clone())))
            }
        };
        let inner = wrap_with_first_frame_fallback(
            Box::new(FakeEncoder::new(initial_cfg, original_calls.clone())),
            create,
        );
        let mut track = NvencTrack::new(inner);

        let error = track
            .encode_frame(&frame(), false, |_| {
                panic!("the inner terminal encoder must not get a second H.264 retry")
            })
            .expect_err("the inner H.264 4:2:0 retry failure is terminal");
        assert!(is_terminal_video_error(&error), "unexpected error: {error}");
        assert_eq!(*factory_calls.lock().unwrap(), 1);
        assert_eq!(original_calls.lock().unwrap().encode_calls, 1);
        assert_eq!(replacement_calls.lock().unwrap().encode_calls, 1);
        assert!(track.take_profile_update().is_none());

        for _ in 0..2 {
            let again = track
                .encode_frame(&frame(), false, |_| {
                    panic!("terminal track must not rebuild")
                })
                .expect_err("terminal state must stay failed");
            assert_eq!(again, error);
        }
        assert_eq!(*factory_calls.lock().unwrap(), 1);
        assert_eq!(original_calls.lock().unwrap().encode_calls, 1);
        assert_eq!(replacement_calls.lock().unwrap().encode_calls, 1);
    }

    #[test]
    fn known_undecodable_h264_420_config_is_terminal_before_any_encode() {
        let host = GpuCapabilityProfile::rtx_5070_ti();
        let no_common_420 = Chroma420Caps {
            h264: false,
            hevc: false,
            av1: false,
        };
        let cfg = NvencSessionConfig::negotiate(
            &host,
            &ClientCodecCaps {
                supports_420: Some(no_common_420),
                ..ClientCodecCaps::default()
            },
            EncodeQualityMode::AdaptiveWan,
            1920,
            1080,
            60,
            20_000,
        );
        assert_eq!(cfg.codec, VideoCodec::H264);
        assert_eq!(cfg.chroma, ChromaFormat::Yuv420);
        assert!(cfg.is_known_undecodable());

        let calls = Arc::new(Mutex::new(FakeCalls::default()));
        let mut track = NvencTrack::new(Box::new(FakeEncoder::new(cfg, calls.clone())));
        let error = track
            .encode_frame(&frame(), false, |_| {
                panic!("an undecodable configuration must not create an encoder")
            })
            .expect_err("the known-undecodable stream must be refused");
        assert!(is_terminal_video_error(&error), "unexpected error: {error}");
        assert!(error.contains(UNDECODABLE_H264_420_REASON), "unexpected error: {error}");
        assert_eq!(calls.lock().unwrap().encode_calls, 0, "no frame may be encoded");
        assert!(track.take_profile_update().is_none());

        let again = track
            .encode_frame(&frame(), false, |_| {
                panic!("terminal track must not rebuild")
            })
            .expect_err("terminal state must stay failed");
        assert_eq!(again, error);
        assert_eq!(calls.lock().unwrap().encode_calls, 0);
    }

    #[test]
    fn reconfigured_inner_one_shot_gets_a_fresh_single_fallback_budget() {
        let initial_cfg = av1_444_config();
        assert!(initial_cfg.allow_h264_fallback);

        let original_calls = Arc::new(Mutex::new(FakeCalls {
            failures_left: 1,
            ..FakeCalls::default()
        }));
        let replacement_calls = Arc::new(Mutex::new(FakeCalls::default()));
        let factory_calls = Arc::new(Mutex::new(Vec::<NvencSessionConfig>::new()));
        let create = {
            let factory_calls = factory_calls.clone();
            let replacement_calls = replacement_calls.clone();
            move |cfg: NvencSessionConfig| -> Result<Box<dyn VideoEncoderBackend>, EncoderError> {
                factory_calls.lock().unwrap().push(cfg.clone());
                Ok(Box::new(FakeEncoder::new(cfg, replacement_calls.clone())))
            }
        };
        let inner = wrap_with_first_frame_fallback(
            Box::new(FakeEncoder::new(initial_cfg.clone(), original_calls.clone())),
            create,
        );
        let mut track = NvencTrack::new(inner);

        let first = track
            .encode_frame(&frame(), false, |_| {
                panic!("the inner encoder owns the fallback")
            })
            .expect("the initial configuration uses its single H.264 4:2:0 retry");
        assert!(first.fallback_applied);
        assert_eq!(factory_calls.lock().unwrap().len(), 1);
        assert_eq!(original_calls.lock().unwrap().encode_calls, 1);
        assert_eq!(replacement_calls.lock().unwrap().encode_calls, 1);
        assert!(track.take_profile_update().is_some());

        let new_cfg = hevc_444_config();
        assert_eq!(new_cfg.codec, VideoCodec::Hevc);
        assert_eq!(new_cfg.chroma, ChromaFormat::Yuv444Native);
        assert!(new_cfg.allow_h264_fallback);
        track
            .reconfigure(new_cfg)
            .expect("a non-terminal track accepts a new configuration");
        assert!(track.take_profile_update().is_none());

        // The new configuration's first frame fails; it must get exactly one fresh H.264 4:2:0
        // retry instead of failing terminally on the spent inner budget.
        replacement_calls.lock().unwrap().failures_left = 1;
        let retried = track
            .encode_frame(&frame(), false, |_| {
                panic!("the inner encoder owns the re-armed fallback")
            })
            .expect("the reconfigured track gets a fresh single H.264 4:2:0 retry");
        assert!(retried.fallback_applied);
        assert_eq!(retried.outputs.len(), 1);
        assert!(retried.outputs[0].is_keyframe);
        assert_eq!(
            retried.outputs[0].format_tag,
            format_tag(VideoCodec::H264, ChromaFormat::Yuv420)
        );
        {
            let created = factory_calls.lock().unwrap();
            assert_eq!(created.len(), 2);
            assert_eq!(created[1].codec, VideoCodec::H264);
            assert_eq!(created[1].chroma, ChromaFormat::Yuv420);
        }
        {
            let calls = replacement_calls.lock().unwrap();
            assert_eq!(calls.encode_calls, 3);
            assert_eq!(calls.forced_ids, vec![true, false, true]);
            assert_eq!(calls.force_keyframe_calls, 2);
        }
        let profile = track
            .take_profile_update()
            .expect("the fresh fallback profile must be re-announced");
        assert_eq!(profile.codec, VideoCodec::H264);
        assert_eq!(profile.chroma, ChromaFormat::Yuv420);
        assert!(track.take_profile_update().is_none());

        let next = track
            .encode_frame(&frame(), false, |_| {
                panic!("no second rebuild may happen")
            })
            .expect("the replacement encoder keeps encoding");
        assert!(!next.fallback_applied);
        assert_eq!(factory_calls.lock().unwrap().len(), 2);
        assert_eq!(replacement_calls.lock().unwrap().encode_calls, 4);
    }

    #[test]
    fn terminal_inner_one_shot_stays_terminal_through_desktop_reconfigure() {
        let initial_cfg = av1_444_config();
        let original_calls = Arc::new(Mutex::new(FakeCalls {
            failures_left: 1,
            ..FakeCalls::default()
        }));
        let replacement_calls = Arc::new(Mutex::new(FakeCalls {
            failures_left: 1,
            ..FakeCalls::default()
        }));
        let factory_calls = Arc::new(Mutex::new(0usize));
        let create = {
            let factory_calls = factory_calls.clone();
            let replacement_calls = replacement_calls.clone();
            move |cfg: NvencSessionConfig| -> Result<Box<dyn VideoEncoderBackend>, EncoderError> {
                *factory_calls.lock().unwrap() += 1;
                Ok(Box::new(FakeEncoder::new(cfg, replacement_calls.clone())))
            }
        };
        let inner = wrap_with_first_frame_fallback(
            Box::new(FakeEncoder::new(initial_cfg, original_calls.clone())),
            create,
        );
        let mut track = NvencTrack::new(inner);

        let error = track
            .encode_frame(&frame(), false, |_| {
                panic!("the inner encoder owns the fallback")
            })
            .expect_err("the failed H.264 4:2:0 retry is terminal");
        assert!(is_terminal_video_error(&error), "unexpected error: {error}");
        assert_eq!(*factory_calls.lock().unwrap(), 1);

        let reconfigure = track
            .reconfigure(hevc_444_config())
            .expect_err("a terminal encoder track must not be revived by reconfigure");
        assert!(
            is_terminal_video_error(&reconfigure),
            "unexpected error: {reconfigure}"
        );
        assert!(reconfigure.starts_with(TERMINAL_VIDEO_ENCODE_PREFIX));
        assert_eq!(reconfigure, error);

        for _ in 0..2 {
            let again = track
                .encode_frame(&frame(), false, |_| {
                    panic!("terminal track must not rebuild")
                })
                .expect_err("terminal state must stay failed");
            assert_eq!(again, error);
        }
        assert_eq!(*factory_calls.lock().unwrap(), 1);
        assert_eq!(original_calls.lock().unwrap().encode_calls, 1);
        assert_eq!(replacement_calls.lock().unwrap().encode_calls, 1);
        assert!(track.take_profile_update().is_none());
    }

    #[test]
    fn reconfigure_terminal_error_from_encoder_keeps_terminal_prefix_and_sticks() {
        let cfg = av1_444_config();
        let calls = Arc::new(Mutex::new(FakeCalls {
            terminal_reconfigure: true,
            ..FakeCalls::default()
        }));
        let mut track = NvencTrack::new(Box::new(FakeEncoder::new(cfg, calls.clone())));

        let error = track
            .reconfigure(hevc_444_config())
            .expect_err("a terminal reconfigure error must be reported");
        assert!(
            error.starts_with(TERMINAL_VIDEO_ENCODE_PREFIX),
            "unexpected error: {error}"
        );
        assert!(is_terminal_video_error(&error));
        assert!(
            error.contains("NVENC reconfigure"),
            "unexpected error: {error}"
        );
        assert!(
            error.contains("injected terminal reconfigure"),
            "unexpected error: {error}"
        );
        assert_eq!(calls.lock().unwrap().reconfigure_calls, 1);

        for _ in 0..2 {
            let again = track
                .encode_frame(&frame(), false, |_| {
                    panic!("terminal track must not rebuild")
                })
                .expect_err("terminal state must stay failed");
            assert_eq!(again, error);
        }
        assert_eq!(calls.lock().unwrap().encode_calls, 0);
        let reconfigure_again = track
            .reconfigure(hevc_444_config())
            .expect_err("terminal tracks reject later reconfiguration");
        assert_eq!(reconfigure_again, error);
        assert_eq!(calls.lock().unwrap().reconfigure_calls, 1);
    }

    #[test]
    fn reconfigure_non_terminal_error_stays_a_plain_track_error() {
        let cfg = hevc_444_config();
        let calls = Arc::new(Mutex::new(FakeCalls {
            reject_reconfigure: true,
            ..FakeCalls::default()
        }));
        let mut track = NvencTrack::new(Box::new(FakeEncoder::new(cfg, calls.clone())));

        let error = track
            .reconfigure(av1_444_config())
            .expect_err("the rejected reconfigure must be reported");
        assert!(
            !is_terminal_video_error(&error),
            "unexpected error: {error}"
        );
        assert!(
            error.starts_with("NVENC reconfigure:"),
            "unexpected error: {error}"
        );
        assert!(
            error.contains("injected invalid reconfigure"),
            "unexpected error: {error}"
        );
        assert_eq!(calls.lock().unwrap().reconfigure_calls, 1);

        let step = track
            .encode_frame(&frame(), false, |_| {
                panic!("a rejected reconfigure must not rebuild")
            })
            .expect("a non-terminal reconfigure error does not make the track terminal");
        assert!(!step.fallback_applied);
        assert_eq!(calls.lock().unwrap().encode_calls, 1);
        assert_eq!(track.config().codec, VideoCodec::Hevc);
    }

    #[test]
    fn fallback_replacement_continues_frame_ids_from_the_old_encoder() {
        let initial_cfg = hevc_444_config();
        let calls = Arc::new(Mutex::new(FakeCalls::default()));
        let mut track =
            NvencTrack::new(Box::new(FakeEncoder::new(initial_cfg.clone(), calls.clone())));

        let first = track
            .encode_frame(&frame(), false, |_| {
                panic!("healthy track must not rebuild")
            })
            .expect("the first frame succeeds");
        assert_eq!(first.outputs[0].frame_id, 1);
        assert!(!first.fallback_applied);

        // Reconfigure re-arms first-frame handling while keeping the old frame counter.
        track
            .reconfigure(initial_cfg)
            .expect("a non-terminal track accepts a reconfigure");
        calls.lock().unwrap().partial_failures_left = 1;

        let replacement_calls = Arc::new(Mutex::new(FakeCalls::default()));
        let factory = {
            let replacement_calls = replacement_calls.clone();
            move |cfg: NvencSessionConfig| -> Box<dyn VideoEncoderBackend> {
                Box::new(FakeEncoder::new(cfg, replacement_calls.clone()))
            }
        };
        let step = track
            .encode_frame(&frame(), false, factory)
            .expect("the single H.264 retry succeeds");
        assert!(step.fallback_applied);
        assert_eq!(
            step.outputs[0].frame_id, 2,
            "an unreturned partial attempt must not consume a wire frame id"
        );
        assert!(
            step.outputs[0].is_keyframe,
            "the replacement must restart the reference chain with IDR"
        );

        let next = track
            .encode_frame(&frame(), false, |_| {
                panic!("no second rebuild may happen")
            })
            .expect("the replacement keeps encoding");
        assert_eq!(next.outputs[0].frame_id, 3);
        assert_eq!(replacement_calls.lock().unwrap().encode_calls, 2);
    }
}
