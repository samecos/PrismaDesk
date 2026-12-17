//! E10 regression tests for capability-bounded driver profile selection.

use super::*;
use bytes::Bytes;
use std::sync::{Arc, Mutex};

use crate::capture_dxgi_wgc::{CapturedFrame, CapturedPixelSource};

#[derive(Debug, Clone, PartialEq, Eq)]
enum EncoderEvent {
    Create(VideoCodec, ChromaFormat),
    ForceKeyframe(VideoCodec),
    Encode {
        codec: VideoCodec,
        force_idr: bool,
    },
}

struct MockEncoder {
    config: NvencSessionConfig,
    fail_next_encode: bool,
    fail_after_reconfigure: bool,
    partial_failure_after_reconfigure: bool,
    forced: bool,
    // The attempt counter advances before lazy initialization can fail, like the hardware path.
    frame_counter: u32,
    last_emitted_frame_id: u32,
    fail_after_first_output: bool,
    events: Arc<Mutex<Vec<EncoderEvent>>>,
}

impl MockEncoder {
    fn new(
        config: NvencSessionConfig,
        fail_next_encode: bool,
        events: Arc<Mutex<Vec<EncoderEvent>>>,
    ) -> Self {
        Self {
            config,
            fail_next_encode,
            fail_after_reconfigure: false,
            partial_failure_after_reconfigure: false,
            forced: false,
            frame_counter: 0,
            last_emitted_frame_id: 0,
            fail_after_first_output: false,
            events,
        }
    }

    fn failing_after_reconfigure(mut self) -> Self {
        self.fail_after_reconfigure = true;
        self
    }

    fn partially_failing_after_reconfigure(mut self) -> Self {
        self.partial_failure_after_reconfigure = true;
        self
    }
}

impl VideoEncoderBackend for MockEncoder {
    fn config(&self) -> &NvencSessionConfig {
        &self.config
    }

    fn is_hardware(&self) -> bool {
        true
    }

    fn backend_name(&self) -> &'static str {
        "mock-nvenc"
    }

    fn force_keyframe(&mut self) {
        self.forced = true;
        self.events
            .lock()
            .unwrap()
            .push(EncoderEvent::ForceKeyframe(self.config.codec));
    }

    fn last_frame_id(&self) -> u32 {
        self.last_emitted_frame_id
    }

    fn set_next_frame_id(&mut self, next_frame_id: u32) {
        self.frame_counter = next_frame_id.wrapping_sub(1);
        self.last_emitted_frame_id = self.frame_counter;
    }

    fn reconfigure(&mut self, config: NvencSessionConfig) -> Result<(), EncoderError> {
        self.config = config;
        if self.fail_after_reconfigure {
            self.fail_next_encode = true;
        }
        if self.partial_failure_after_reconfigure {
            self.fail_after_first_output = true;
        }
        Ok(())
    }

    fn encode_frame(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
    ) -> Result<Vec<EncodedFrameOutput>, EncoderError> {
        self.events.lock().unwrap().push(EncoderEvent::Encode {
            codec: self.config.codec,
            force_idr,
        });
        self.frame_counter = self.last_emitted_frame_id.wrapping_add(1);
        let frame_id = self.frame_counter;
        if self.fail_next_encode {
            self.fail_next_encode = false;
            return Err(EncoderError::NvencCall {
                call: "mockLazyInit",
                status: 1,
                detail: "injected lazy initialization failure".into(),
            });
        }
        let is_keyframe = force_idr || self.forced;
        self.forced = false;
        let output = EncodedFrameOutput {
            substream_id: 0,
            frame_id,
            is_keyframe,
            is_intra_refresh: false,
            host_encode_us: 1,
            format_tag: self.config.format_tag(),
            capture_pts_us: frame.capture_timestamp_us,
            bitstream: Bytes::from_static(b"mock"),
        };
        if self.fail_after_first_output {
            self.fail_after_first_output = false;
            self.forced = true;
            return Err(EncoderError::NvencCall {
                call: "mockSecondSubstream",
                status: 1,
                detail: "injected failure after one output".into(),
            });
        }
        self.last_emitted_frame_id = frame_id;
        Ok(vec![output])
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

fn one_shot_encoder(
    initial_config: NvencSessionConfig,
    fallback_fails: bool,
    events: Arc<Mutex<Vec<EncoderEvent>>>,
) -> first_frame_fallback::OneShotEncoder<
    impl FnMut(NvencSessionConfig) -> Result<Box<dyn VideoEncoderBackend>, EncoderError> + Send,
> {
    // The initial mock represents a successful try_create followed by a lazy first-frame failure.
    let initial = Box::new(MockEncoder::new(initial_config, true, events.clone()));
    let factory_events = events;
    let create = move |config: NvencSessionConfig| {
        factory_events
            .lock()
            .unwrap()
            .push(EncoderEvent::Create(config.codec, config.chroma));
        Ok(Box::new(MockEncoder::new(
            config,
            fallback_fails,
            factory_events.clone(),
        )) as Box<dyn VideoEncoderBackend>)
    };
    first_frame_fallback::OneShotEncoder::new(initial, create, false)
}

fn test_frame() -> CapturedFrame {
    CapturedFrame {
        surface_id: 0,
        width: 2,
        height: 2,
        frame_seq: 1,
        capture_timestamp_us: 1,
        dirty_rects: Vec::new(),
        cursor_update: None,
        pixels: CapturedPixelSource::CpuBgra(vec![0; 2 * 2 * 4]),
    }
}

fn h264_420_config() -> NvencSessionConfig {
    NvencSessionConfig::negotiate(
        &GpuCapabilityProfile::rtx_5070_ti(),
        &ClientCodecCaps::default(),
        EncodeQualityMode::AdaptiveWan,
        1920,
        1080,
        60,
        40_000,
    )
}

fn av1_444_config() -> NvencSessionConfig {
    NvencSessionConfig::negotiate(
        &GpuCapabilityProfile::rtx_5070_ti(),
        &ClientCodecCaps {
            supports_av1_444_hw: true,
            ..ClientCodecCaps::default()
        },
        EncodeQualityMode::VisualLossless444,
        1920,
        1080,
        60,
        40_000,
    )
}

fn hevc_420_only_client_config() -> NvencSessionConfig {
    NvencSessionConfig::negotiate(
        &GpuCapabilityProfile::rtx_5070_ti(),
        &ClientCodecCaps {
            supports_420: Some(Chroma420Caps {
                h264: false,
                hevc: true,
                av1: false,
            }),
            ..ClientCodecCaps::default()
        },
        EncodeQualityMode::AdaptiveWan,
        1920,
        1080,
        60,
        40_000,
    )
}

fn legacy_hevc_420_config() -> NvencSessionConfig {
    NvencSessionConfig::negotiate(
        &GpuCapabilityProfile::rtx_5070_ti(),
        &ClientCodecCaps {
            supports_hevc_444_hw: true,
            ..ClientCodecCaps::default()
        },
        EncodeQualityMode::AdaptiveWan,
        1920,
        1080,
        60,
        40_000,
    )
}

fn hevc_444_config() -> NvencSessionConfig {
    NvencSessionConfig::negotiate(
        &GpuCapabilityProfile::rtx_5070_ti(),
        &ClientCodecCaps {
            supports_hevc_444_hw: true,
            ..ClientCodecCaps::default()
        },
        EncodeQualityMode::VisualLossless444,
        1920,
        1080,
        60,
        40_000,
    )
}

#[test]
fn e10_create_h264_rejection_has_no_cross_codec_candidate() {
    let config = h264_420_config();
    let candidates = NvencHardwareEncoder::driver_creation_candidates(config.clone(), None)
        .expect("valid H.264");
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].codec, VideoCodec::H264);
    assert_eq!(candidates[0].chroma, ChromaFormat::Yuv420);
    assert!(
        config.fallback_after_first_frame_failure().is_none(),
        "terminal H.264 must not gain an AV1/HEVC retry when the driver rejects it"
    );
}

#[test]
fn e10_create_av1_444_rejection_does_not_substitute_hevc() {
    let config = av1_444_config();
    let err = NvencHardwareEncoder::driver_creation_candidates(config.clone(), Some(false))
        .expect_err("unsupported AV1 4:4:4 must be rejected");
    assert!(matches!(err, EncoderError::InvalidConfig(_)));
    assert_eq!(config.codec, VideoCodec::Av1);
    assert_eq!(config.chroma, ChromaFormat::Yuv444Native);
}

#[test]
fn e10_reconfigure_av1_444_rejection_does_not_substitute_hevc() {
    let config = av1_444_config();
    let err = NvencHardwareEncoder::validate_driver_codec(&config, Some(false))
        .expect_err("reconfigure must not silently change AV1 to HEVC");
    assert!(matches!(err, EncoderError::InvalidConfig(_)));
    NvencHardwareEncoder::validate_driver_codec(&config, Some(true))
        .expect("the requested AV1 profile remains valid when supported");
    assert_eq!(config.codec, VideoCodec::Av1);
    assert_eq!(config.chroma, ChromaFormat::Yuv444Native);
}

#[test]
fn e10_lazy_first_frame_failure_retries_h264_once_with_forced_idr() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut encoder = one_shot_encoder(av1_444_config(), false, events.clone());

    let outputs = encoder
        .encode_frame(&test_frame(), false)
        .expect("the single H.264 retry produces the current frame");
    assert_eq!(outputs.len(), 1);
    assert!(outputs[0].is_keyframe);
    assert_eq!(encoder.config().codec, VideoCodec::H264);
    assert_eq!(encoder.config().chroma, ChromaFormat::Yuv420);
    let actual = encoder
        .take_fallback_config()
        .expect("the session must be able to re-announce the actual profile");
    assert_eq!(actual.codec, VideoCodec::H264);
    assert_eq!(actual.chroma, ChromaFormat::Yuv420);
    assert_eq!(
        actual.requested_quality_mode,
        EncodeQualityMode::VisualLossless444
    );
    assert!(actual.degradation_reason.is_some());
    assert!(encoder.take_fallback_config().is_none());

    assert_eq!(
        *events.lock().unwrap(),
        vec![
            EncoderEvent::Encode {
                codec: VideoCodec::Av1,
                force_idr: false,
            },
            EncoderEvent::Create(VideoCodec::H264, ChromaFormat::Yuv420),
            EncoderEvent::ForceKeyframe(VideoCodec::H264),
            EncoderEvent::Encode {
                codec: VideoCodec::H264,
                force_idr: true,
            },
        ]
    );
}

#[test]
fn e10_terminal_h264_retry_failure_is_sticky() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut encoder = one_shot_encoder(av1_444_config(), true, events.clone());

    let first = encoder
        .encode_frame(&test_frame(), false)
        .expect_err("the H.264 retry is also injected to fail");
    assert!(matches!(first, EncoderError::TerminalEncoder { .. }));
    assert!(first.is_terminal());
    assert_eq!(encoder.config().codec, VideoCodec::H264);
    assert_eq!(encoder.config().chroma, ChromaFormat::Yuv420);
    assert!(
        encoder.take_fallback_config().is_none(),
        "entering the terminal state must clear the pending fallback configuration"
    );
    let event_count = events.lock().unwrap().len();

    let second = encoder
        .encode_frame(&test_frame(), false)
        .expect_err("a terminal track remains terminal");
    assert!(second.is_terminal());
    let reconfigure = encoder
        .reconfigure(h264_420_config())
        .expect_err("terminal tracks reject rebuild-oriented reconfiguration");
    assert!(reconfigure.is_terminal());
    let events = events.lock().unwrap();
    assert_eq!(events.len(), event_count, "no call may rebuild or re-encode");
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, EncoderEvent::Create(..)))
            .count(),
        1,
        "exactly one compatibility encoder is created"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, EncoderEvent::Encode { .. }))
            .count(),
        2,
        "only the initial encode and its single retry reach a backend"
    );
}

#[test]
fn e10_direct_h264_first_frame_failure_never_recreates() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut encoder = one_shot_encoder(h264_420_config(), false, events.clone());

    let err = encoder
        .encode_frame(&test_frame(), false)
        .expect_err("terminal H.264 has no further codec candidate");
    assert!(err.is_terminal());
    assert_eq!(
        *events.lock().unwrap(),
        vec![EncoderEvent::Encode {
            codec: VideoCodec::H264,
            force_idr: false,
        }]
    );
}

#[test]
fn e10_hevc_420_only_client_first_frame_failure_is_terminal_without_h264_fallback() {
    let config = hevc_420_only_client_config();
    assert_eq!(config.codec, VideoCodec::Hevc);
    assert_eq!(config.chroma, ChromaFormat::Yuv420);
    assert!(
        !config.allow_h264_fallback,
        "a client that declared H.264 4:2:0 undecodable must not allow the H.264 retry"
    );
    assert!(
        config.fallback_after_first_frame_failure().is_none(),
        "the negotiated HEVC 4:2:0 profile has no compatibility retry"
    );

    let events = Arc::new(Mutex::new(Vec::new()));
    let mut encoder = one_shot_encoder(config.clone(), false, events.clone());

    let err = encoder
        .encode_frame(&test_frame(), false)
        .expect_err("the first-frame failure is terminal without an H.264 retry");
    assert!(matches!(err, EncoderError::TerminalEncoder { .. }));
    assert!(err.is_terminal());
    assert_eq!(encoder.config().codec, VideoCodec::Hevc);
    assert_eq!(encoder.config().chroma, ChromaFormat::Yuv420);
    assert!(encoder.take_fallback_config().is_none());
    assert_eq!(
        *events.lock().unwrap(),
        vec![EncoderEvent::Encode {
            codec: VideoCodec::Hevc,
            force_idr: false,
        }],
        "no fallback encoder may be created"
    );

    let second = encoder
        .encode_frame(&test_frame(), false)
        .expect_err("a terminal track remains terminal");
    assert!(second.is_terminal());
    let reconfigure = encoder
        .reconfigure(h264_420_config())
        .expect_err("terminal tracks reject rebuild-oriented reconfiguration");
    assert!(reconfigure.is_terminal());
    assert_eq!(
        events.lock().unwrap().len(),
        1,
        "no call may rebuild or re-encode"
    );
}

#[test]
fn e10_reconfigure_after_fallback_grants_a_fresh_single_retry() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let initial = MockEncoder::new(av1_444_config(), true, events.clone());
    let factory_events = events.clone();
    let create = move |config: NvencSessionConfig| {
        factory_events
            .lock()
            .unwrap()
            .push(EncoderEvent::Create(config.codec, config.chroma));
        Ok(Box::new(
            MockEncoder::new(config, false, factory_events.clone()).failing_after_reconfigure(),
        ) as Box<dyn VideoEncoderBackend>)
    };
    let mut encoder = first_frame_fallback::OneShotEncoder::new(Box::new(initial), create, false);

    let first = encoder
        .encode_frame(&test_frame(), false)
        .expect("the first configuration uses its single H.264 4:2:0 retry");
    assert_eq!(first.len(), 1);
    assert_eq!(encoder.config().codec, VideoCodec::H264);
    assert_eq!(encoder.config().chroma, ChromaFormat::Yuv420);
    assert!(encoder.take_fallback_config().is_some());

    let new_config = hevc_444_config();
    assert_eq!(new_config.codec, VideoCodec::Hevc);
    assert_eq!(new_config.chroma, ChromaFormat::Yuv444Native);
    assert!(new_config.allow_h264_fallback);
    encoder
        .reconfigure(new_config)
        .expect("a non-terminal track accepts a new configuration");

    let second = encoder
        .encode_frame(&test_frame(), false)
        .expect("the new configuration gets its own single H.264 4:2:0 retry");
    assert_eq!(second.len(), 1);
    assert!(second[0].is_keyframe);
    assert_eq!(encoder.config().codec, VideoCodec::H264);
    assert_eq!(encoder.config().chroma, ChromaFormat::Yuv420);
    assert!(encoder.take_fallback_config().is_some());
    assert!(encoder.take_fallback_config().is_none());

    let third = encoder
        .encode_frame(&test_frame(), false)
        .expect("the replacement encoder keeps encoding");
    assert_eq!(third.len(), 1);

    assert_eq!(
        *events.lock().unwrap(),
        vec![
            EncoderEvent::Encode {
                codec: VideoCodec::Av1,
                force_idr: false,
            },
            EncoderEvent::Create(VideoCodec::H264, ChromaFormat::Yuv420),
            EncoderEvent::ForceKeyframe(VideoCodec::H264),
            EncoderEvent::Encode {
                codec: VideoCodec::H264,
                force_idr: true,
            },
            EncoderEvent::Encode {
                codec: VideoCodec::Hevc,
                force_idr: false,
            },
            EncoderEvent::Create(VideoCodec::H264, ChromaFormat::Yuv420),
            EncoderEvent::ForceKeyframe(VideoCodec::H264),
            EncoderEvent::Encode {
                codec: VideoCodec::H264,
                force_idr: true,
            },
            EncoderEvent::Encode {
                codec: VideoCodec::H264,
                force_idr: false,
            },
        ]
    );
}

#[test]
fn e10_reconfigure_after_eager_fallback_grants_a_fresh_single_retry() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let initial =
        MockEncoder::new(h264_420_config(), false, events.clone()).failing_after_reconfigure();
    let factory_events = events.clone();
    let create = move |config: NvencSessionConfig| {
        factory_events
            .lock()
            .unwrap()
            .push(EncoderEvent::Create(config.codec, config.chroma));
        Ok(Box::new(
            MockEncoder::new(config, false, factory_events.clone()).failing_after_reconfigure(),
        ) as Box<dyn VideoEncoderBackend>)
    };
    // retry_used == true mirrors a track created through the eager H.264 4:2:0 fallback path.
    let mut encoder = first_frame_fallback::OneShotEncoder::new(Box::new(initial), create, true);

    let first = encoder
        .encode_frame(&test_frame(), false)
        .expect("the eagerly created H.264 4:2:0 encoder produces the first frame");
    assert_eq!(first.len(), 1);
    assert!(encoder.take_fallback_config().is_none());

    encoder
        .reconfigure(av1_444_config())
        .expect("a non-terminal track accepts a new configuration");

    let retried = encoder
        .encode_frame(&test_frame(), false)
        .expect("the reconfigured track gets a fresh H.264 4:2:0 retry");
    assert_eq!(retried.len(), 1);
    assert!(retried[0].is_keyframe);
    assert_eq!(encoder.config().codec, VideoCodec::H264);
    assert_eq!(encoder.config().chroma, ChromaFormat::Yuv420);
    assert!(encoder.take_fallback_config().is_some());

    let third = encoder
        .encode_frame(&test_frame(), false)
        .expect("the replacement encoder keeps encoding");
    assert_eq!(third.len(), 1);

    assert_eq!(
        *events.lock().unwrap(),
        vec![
            EncoderEvent::Encode {
                codec: VideoCodec::H264,
                force_idr: false,
            },
            EncoderEvent::Encode {
                codec: VideoCodec::Av1,
                force_idr: false,
            },
            EncoderEvent::Create(VideoCodec::H264, ChromaFormat::Yuv420),
            EncoderEvent::ForceKeyframe(VideoCodec::H264),
            EncoderEvent::Encode {
                codec: VideoCodec::H264,
                force_idr: true,
            },
            EncoderEvent::Encode {
                codec: VideoCodec::H264,
                force_idr: false,
            },
        ]
    );
}

#[test]
fn e10_legacy_hevc_420_first_frame_failure_retries_h264_once() {
    let config = legacy_hevc_420_config();
    assert_eq!(config.codec, VideoCodec::Hevc);
    assert_eq!(config.chroma, ChromaFormat::Yuv420);
    assert!(config.allow_h264_fallback);

    let events = Arc::new(Mutex::new(Vec::new()));
    let mut encoder = one_shot_encoder(config, false, events.clone());

    let outputs = encoder
        .encode_frame(&test_frame(), false)
        .expect("the legacy client keeps its single H.264 4:2:0 retry");
    assert_eq!(outputs.len(), 1);
    assert!(outputs[0].is_keyframe);
    assert_eq!(encoder.config().codec, VideoCodec::H264);
    assert_eq!(encoder.config().chroma, ChromaFormat::Yuv420);
    assert!(encoder.take_fallback_config().is_some());
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            EncoderEvent::Encode {
                codec: VideoCodec::Hevc,
                force_idr: false,
            },
            EncoderEvent::Create(VideoCodec::H264, ChromaFormat::Yuv420),
            EncoderEvent::ForceKeyframe(VideoCodec::H264),
            EncoderEvent::Encode {
                codec: VideoCodec::H264,
                force_idr: true,
            },
        ]
    );
}

#[test]
fn e10_known_undecodable_flags_only_refused_h264_420() {
    let no_common = NvencSessionConfig::negotiate(
        &GpuCapabilityProfile::rtx_5070_ti(),
        &ClientCodecCaps {
            supports_420: Some(Chroma420Caps {
                h264: false,
                hevc: false,
                av1: false,
            }),
            ..ClientCodecCaps::default()
        },
        EncodeQualityMode::AdaptiveWan,
        1920,
        1080,
        60,
        40_000,
    );
    assert_eq!(no_common.codec, VideoCodec::H264);
    assert_eq!(no_common.chroma, ChromaFormat::Yuv420);
    assert!(!no_common.allow_h264_fallback);
    assert!(no_common.is_known_undecodable());

    let legacy = h264_420_config();
    assert!(legacy.allow_h264_fallback);
    assert!(!legacy.is_known_undecodable());

    let mut refused = h264_420_config();
    refused.allow_h264_fallback = false;
    assert!(refused.is_known_undecodable());

    let mut dual = h264_420_config();
    dual.chroma = ChromaFormat::Yuv444DualNv12;
    dual.dual_nv12_mode = true;
    dual.allow_h264_fallback = false;
    assert!(!dual.is_known_undecodable());

    let mut hevc = hevc_420_only_client_config();
    assert_eq!(hevc.codec, VideoCodec::Hevc);
    assert!(!hevc.allow_h264_fallback);
    assert!(!hevc.is_known_undecodable());
    hevc.codec = VideoCodec::H264;
    assert!(hevc.is_known_undecodable());
}

#[test]
fn e10_one_shot_retry_continues_frame_ids_from_the_previous_encoder() {
    let events = Arc::new(Mutex::new(Vec::new()));
    // The original encoder succeeds until reconfigure re-arms the lazy first-frame path;
    // its next encode then fails and triggers the single H.264 4:2:0 replacement.
    let initial =
        MockEncoder::new(av1_444_config(), false, events.clone()).failing_after_reconfigure();
    let factory_events = events.clone();
    let create = move |config: NvencSessionConfig| {
        factory_events
            .lock()
            .unwrap()
            .push(EncoderEvent::Create(config.codec, config.chroma));
        Ok(Box::new(MockEncoder::new(config, false, factory_events.clone()))
            as Box<dyn VideoEncoderBackend>)
    };
    let mut encoder =
        first_frame_fallback::OneShotEncoder::new(Box::new(initial), create, false);

    let frame = test_frame();
    assert_eq!(encoder.encode_frame(&frame, false).unwrap()[0].frame_id, 1);
    assert_eq!(encoder.encode_frame(&frame, false).unwrap()[0].frame_id, 2);
    assert_eq!(encoder.last_frame_id(), 2);

    encoder.reconfigure(av1_444_config()).unwrap();
    let outputs = encoder
        .encode_frame(&frame, false)
        .expect("the single H.264 retry succeeds");
    assert_eq!(
        outputs[0].frame_id, 3,
        "the replacement must continue at old last_frame_id + 1"
    );
    assert_eq!(encoder.last_frame_id(), 3);

    let next = encoder
        .encode_frame(&frame, false)
        .expect("the replacement keeps encoding");
    assert_eq!(next[0].frame_id, 4, "ids stay contiguous after the swap");
}

#[test]
fn e10_partial_failure_fallback_uses_last_returned_id_and_forces_idr() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let initial = MockEncoder::new(av1_444_config(), false, events.clone())
        .partially_failing_after_reconfigure();
    let factory_events = events.clone();
    let create = move |config: NvencSessionConfig| {
        Ok(
            Box::new(MockEncoder::new(config, false, factory_events.clone()))
                as Box<dyn VideoEncoderBackend>,
        )
    };
    let mut encoder = first_frame_fallback::OneShotEncoder::new(Box::new(initial), create, false);
    assert_eq!(
        encoder.encode_frame(&test_frame(), false).unwrap()[0].frame_id,
        1
    );
    assert_eq!(
        encoder.encode_frame(&test_frame(), false).unwrap()[0].frame_id,
        2
    );

    encoder.reconfigure(av1_444_config()).unwrap();
    let outputs = encoder
        .encode_frame(&test_frame(), false)
        .expect("the partial failure falls back to a complete H.264 output");
    assert_eq!(outputs[0].frame_id, 3);
    assert!(outputs[0].is_keyframe);
    assert_eq!(encoder.last_frame_id(), 3);
}

#[test]
fn e10_first_frame_preincrement_failure_still_emits_frame_one_after_fallback() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut encoder = one_shot_encoder(av1_444_config(), false, events);
    let outputs = encoder
        .encode_frame(&test_frame(), false)
        .expect("the H.264 retry succeeds");
    assert_eq!(outputs[0].frame_id, 1);
    assert_eq!(encoder.last_frame_id(), 1);
}

#[test]
fn e10_failed_attempts_reuse_unreturned_ids_and_partial_retry_is_keyframe() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut encoder = MockEncoder::new(h264_420_config(), false, events);
    assert_eq!(
        encoder.encode_frame(&test_frame(), false).unwrap()[0].frame_id,
        1
    );
    encoder.fail_next_encode = true;
    assert!(encoder.encode_frame(&test_frame(), false).is_err());
    assert_eq!(encoder.last_frame_id(), 1);
    assert_eq!(
        encoder.encode_frame(&test_frame(), false).unwrap()[0].frame_id,
        2
    );

    encoder.fail_after_first_output = true;
    assert!(encoder.encode_frame(&test_frame(), false).is_err());
    assert_eq!(encoder.last_frame_id(), 2);
    // A failed IDR attempt must not consume the recovery request before a successful output.
    encoder.fail_next_encode = true;
    assert!(encoder.encode_frame(&test_frame(), false).is_err());
    assert_eq!(encoder.last_frame_id(), 2);
    let retry = encoder
        .encode_frame(&test_frame(), false)
        .expect("the partial frame is retried as an independent frame");
    assert_eq!(retry[0].frame_id, 3);
    assert!(retry[0].is_keyframe);
    assert_eq!(encoder.last_frame_id(), 3);
}

#[test]
fn e10_backends_apply_next_frame_id_for_replacement_encoders() {
    let frame = test_frame();
    let mut synthetic = SyntheticVideoEncoder::new(h264_420_config());
    assert_eq!(synthetic.encode_frame(&frame, false).unwrap()[0].frame_id, 1);
    assert_eq!(synthetic.last_frame_id(), 1);
    synthetic.set_next_frame_id(10);
    assert_eq!(synthetic.last_frame_id(), 9);
    assert_eq!(synthetic.encode_frame(&frame, false).unwrap()[0].frame_id, 10);

    let mut unavailable = create_best_encoder(h264_420_config(), std::ptr::null_mut());
    assert_eq!(unavailable.last_frame_id(), 0);
    unavailable.set_next_frame_id(12);
    assert_eq!(unavailable.last_frame_id(), 0);
    assert!(unavailable.encode_frame(&frame, false).is_err());
    assert_eq!(unavailable.last_frame_id(), 0);
}

#[test]
fn e10_hardware_lossless_requires_host_hevc_444_support() {
    let mut host = GpuCapabilityProfile::rtx_5070_ti();
    host.supports_hevc_444 = false;
    assert!(host.supports_hevc_lossless);
    let client = ClientCodecCaps {
        supports_hevc_444_hw: true,
        ..ClientCodecCaps::default()
    };
    let cfg = NvencSessionConfig::negotiate(
        &host,
        &client,
        EncodeQualityMode::HardwareLossless,
        1920,
        1080,
        60,
        40_000,
    );
    assert_eq!(cfg.codec, VideoCodec::H264);
    assert_eq!(cfg.chroma, ChromaFormat::Yuv420);
    assert_eq!(cfg.quality_mode, EncodeQualityMode::AdaptiveWan);
    assert_eq!(cfg.const_qp, None);
    assert_eq!(cfg.tuning_info, NvEncTuningInfo::UltraLowLatency);
    assert!(cfg.degradation_reason.is_some());
}

#[test]
fn e10_negotiation_never_advertises_10bit_hdr_and_records_the_downgrade() {
    let host = GpuCapabilityProfile::rtx_5070_ti();
    let client_hdr = ClientCodecCaps {
        supports_av1_444_hw: true,
        supports_hdr10: true,
        ..ClientCodecCaps::default()
    };
    let cfg = NvencSessionConfig::negotiate(
        &host,
        &client_hdr,
        EncodeQualityMode::VisualLossless444,
        1920,
        1080,
        60,
        40_000,
    );
    assert_eq!(cfg.codec, VideoCodec::Av1);
    assert_eq!(cfg.chroma, ChromaFormat::Yuv444Native);
    assert_eq!(cfg.bit_depth, ColorBitDepth::Bit8Sdr);
    assert!(cfg
        .degradation_reason
        .is_some_and(|reason| reason.contains("HDR10") && reason.contains("8-bit")));

    // Codec/chroma and HDR degradation facts remain visible together.
    let legacy_hdr = ClientCodecCaps {
        supports_hdr10: true,
        ..ClientCodecCaps::default()
    };
    let degraded = NvencSessionConfig::negotiate(
        &host,
        &legacy_hdr,
        EncodeQualityMode::VisualLossless444,
        1920,
        1080,
        60,
        40_000,
    );
    assert_eq!(degraded.codec, VideoCodec::H264);
    assert_eq!(degraded.bit_depth, ColorBitDepth::Bit8Sdr);
    assert!(degraded.degradation_reason.is_some_and(|reason| {
        reason.contains("visual-lossless")
            && reason.contains("HDR10")
            && reason.contains("8-bit SDR")
    }));

    // Track configs requesting 10-bit HDR are normalized to 8-bit SDR with a reason.
    let track_cfg = NvencSessionConfig::from_track_config(&prismadesk_proto::VideoTrackConfig {
        track_id: 1,
        target_id: 1,
        codec: VideoCodec::H264,
        chroma: ChromaFormat::Yuv420,
        bit_depth: ColorBitDepth::Bit10Hdr,
        quality_mode: EncodeQualityMode::AdaptiveWan,
        width: 1920,
        height: 1080,
        target_fps: 60,
        max_bitrate_kbps: 40_000,
        intra_refresh: false,
    });
    assert_eq!(track_cfg.bit_depth, ColorBitDepth::Bit8Sdr);
    assert!(track_cfg
        .degradation_reason
        .is_some_and(|reason| reason.contains("HDR10")));
}

#[test]
fn e10_lossless_profiles_report_intra_refresh_false() {
    let client = ClientCodecCaps {
        supports_hevc_444_hw: true,
        ..ClientCodecCaps::default()
    };
    let cfg = NvencSessionConfig::negotiate(
        &GpuCapabilityProfile::rtx_5070_ti(),
        &client,
        EncodeQualityMode::HardwareLossless,
        1920,
        1080,
        60,
        40_000,
    );
    assert_eq!(cfg.codec, VideoCodec::Hevc);
    assert_eq!(cfg.chroma, ChromaFormat::Yuv444Native);
    assert_eq!(cfg.quality_mode, EncodeQualityMode::HardwareLossless);
    assert!(!cfg.intra_refresh);

    let track = prismadesk_proto::VideoTrackConfig {
        track_id: 1,
        target_id: 1,
        codec: VideoCodec::Hevc,
        chroma: ChromaFormat::Yuv444Native,
        bit_depth: ColorBitDepth::Bit8Sdr,
        quality_mode: EncodeQualityMode::HardwareLossless,
        width: 1920,
        height: 1080,
        target_fps: 60,
        max_bitrate_kbps: 40_000,
        intra_refresh: true,
    };
    let from_track = NvencSessionConfig::from_track_config(&track);
    assert_eq!(from_track.quality_mode, EncodeQualityMode::HardwareLossless);
    assert!(!from_track.intra_refresh);

    let adaptive = NvencSessionConfig::from_track_config(&prismadesk_proto::VideoTrackConfig {
        codec: VideoCodec::H264,
        chroma: ChromaFormat::Yuv420,
        quality_mode: EncodeQualityMode::AdaptiveWan,
        ..track
    });
    assert_eq!(adaptive.quality_mode, EncodeQualityMode::AdaptiveWan);
    assert!(adaptive.intra_refresh);
}

/// Client wire capabilities only carry bools: the host cannot tell a codec confirmed by the
/// decoder probe from an inconclusive `Unknown` probe that the desktop client conservatively
/// declares as supported (`Chroma420Caps { hevc: true, av1: true }` from
/// `h264: Unsupported, hevc: Supported, av1: Unknown`).
fn h264_unsupported_hevc_confirmed_av1_unknown_client() -> ClientCodecCaps {
    ClientCodecCaps {
        supports_420: Some(Chroma420Caps {
            h264: false,
            hevc: true,
            av1: true,
        }),
        ..ClientCodecCaps::default()
    }
}

#[test]
fn e10_host_420_capability_bits_require_driver_confirmation() {
    // Adapter names never establish HEVC 4:2:0 or AV1 4:2:0 support.
    for adapter in [
        "NVIDIA GeForce RTX 5070 Ti",
        "NVIDIA GeForce RTX 4090",
        "Intel Arc A770",
        "AMD Radeon RX 7900 XTX",
    ] {
        let profile = GpuCapabilityProfile::detect_from_adapter_name(adapter);
        assert!(!profile.supports_hevc_420, "{adapter}");
        assert!(!profile.supports_av1_420, "{adapter}");
    }

    let mut host = GpuCapabilityProfile::detect_from_adapter_name("NVIDIA GeForce RTX 5070 Ti");
    let hevc_only = ClientCodecCaps {
        supports_420: Some(Chroma420Caps {
            h264: false,
            hevc: true,
            av1: false,
        }),
        ..ClientCodecCaps::default()
    };

    // Without the real HEVC 4:2:0 host bit, HEVC is treated as unsupported.
    let unconfirmed = NvencSessionConfig::negotiate(
        &host,
        &hevc_only,
        EncodeQualityMode::AdaptiveWan,
        1920,
        1080,
        60,
        40_000,
    );
    assert_eq!(unconfirmed.codec, VideoCodec::H264);
    assert_eq!(unconfirmed.chroma, ChromaFormat::Yuv420);
    assert!(unconfirmed.is_known_undecodable());
    assert!(
        unconfirmed
            .degradation_reason
            .is_some_and(|reason| reason.contains("no codec in common"))
    );

    // A driver probe confirms HEVC 4:2:0 while leaving AV1 4:2:0 unconfirmed.
    host.apply_driver_caps(&NvencDriverCaps {
        hevc_444: true,
        hevc_lossless: true,
        hevc_10bit: false,
        av1_444: false,
        hevc_420: true,
        av1_420: false,
    });
    assert!(host.supports_hevc_420);
    assert!(!host.supports_av1_420);
    let confirmed = NvencSessionConfig::negotiate(
        &host,
        &hevc_only,
        EncodeQualityMode::AdaptiveWan,
        1920,
        1080,
        60,
        40_000,
    );
    assert_eq!(confirmed.codec, VideoCodec::Hevc);
    assert_eq!(confirmed.chroma, ChromaFormat::Yuv420);
    assert!(!confirmed.allow_h264_fallback);
    assert_eq!(confirmed.negotiated_420_chain, vec![VideoCodec::Hevc]);

    // AV1-only clients never get AV1 from the adapter name or an unconfirmed host bit.
    let av1_only = ClientCodecCaps {
        supports_420: Some(Chroma420Caps {
            h264: false,
            hevc: false,
            av1: true,
        }),
        ..ClientCodecCaps::default()
    };
    let no_av1 = NvencSessionConfig::negotiate(
        &host,
        &av1_only,
        EncodeQualityMode::AdaptiveWan,
        1920,
        1080,
        60,
        40_000,
    );
    assert_eq!(no_av1.codec, VideoCodec::H264);
    assert_eq!(no_av1.chroma, ChromaFormat::Yuv420);
    assert!(no_av1.is_known_undecodable());

    host.apply_driver_caps(&NvencDriverCaps {
        hevc_420: true,
        av1_420: true,
        ..NvencDriverCaps::default()
    });
    assert!(host.supports_av1_420);
    let with_av1 = NvencSessionConfig::negotiate(
        &host,
        &av1_only,
        EncodeQualityMode::AdaptiveWan,
        1920,
        1080,
        60,
        40_000,
    );
    assert_eq!(with_av1.codec, VideoCodec::Av1);
    assert_eq!(with_av1.chroma, ChromaFormat::Yuv420);
    assert_eq!(with_av1.negotiated_420_chain, vec![VideoCodec::Av1]);
}

#[test]
fn e10_420_fallback_chain_lands_on_confirmed_hevc_when_av1_is_unknown() {
    let host = GpuCapabilityProfile::rtx_5070_ti();
    let client = h264_unsupported_hevc_confirmed_av1_unknown_client();

    // AdaptiveWan prefers AV1 first because the client declared AV1 4:2:0 (its wire bool cannot
    // express "Unknown"); a first-frame failure must then advance to the HEVC 4:2:0 profile
    // confirmed by both sides.
    let adaptive = NvencSessionConfig::negotiate(
        &host,
        &client,
        EncodeQualityMode::AdaptiveWan,
        1920,
        1080,
        60,
        40_000,
    );
    assert_eq!(adaptive.codec, VideoCodec::Av1);
    assert_eq!(adaptive.chroma, ChromaFormat::Yuv420);
    assert!(!adaptive.allow_h264_fallback);
    assert_eq!(
        adaptive.negotiated_420_chain,
        vec![VideoCodec::Av1, VideoCodec::Hevc]
    );
    let hevc_fallback = adaptive
        .fallback_after_first_frame_failure()
        .expect("AV1 failure must fall back to the confirmed HEVC 4:2:0 codec");
    assert_eq!(hevc_fallback.codec, VideoCodec::Hevc);
    assert_eq!(hevc_fallback.chroma, ChromaFormat::Yuv420);
    assert!(!hevc_fallback.allow_h264_fallback);
    assert!(!hevc_fallback.dual_nv12_mode);
    assert_eq!(
        hevc_fallback.requested_quality_mode,
        EncodeQualityMode::AdaptiveWan
    );
    assert!(
        hevc_fallback
            .degradation_reason
            .is_some_and(|reason| reason.contains("first frame") && reason.contains("confirmed"))
    );
    assert!(
        hevc_fallback.fallback_after_first_frame_failure().is_none(),
        "HEVC is the last confirmed member; the client refused H.264 4:2:0"
    );

    // Visual-lossless and hardware-lossless tiers already prefer the confirmed HEVC 4:2:0.
    for mode in [
        EncodeQualityMode::VisualLossless444,
        EncodeQualityMode::HardwareLossless,
    ] {
        let cfg = NvencSessionConfig::negotiate(&host, &client, mode, 1920, 1080, 60, 40_000);
        assert_eq!(cfg.codec, VideoCodec::Hevc, "{mode:?}");
        assert_eq!(cfg.chroma, ChromaFormat::Yuv420, "{mode:?}");
        assert!(!cfg.allow_h264_fallback, "{mode:?}");
        assert_eq!(
            cfg.negotiated_420_chain,
            vec![VideoCodec::Hevc, VideoCodec::Av1],
            "{mode:?}"
        );
    }

    // End-to-end through the first-frame fallback wrapper: the initial AV1 4:2:0 session fails
    // and the replacement HEVC 4:2:0 encoder emits the first frame.
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut encoder = one_shot_encoder(adaptive.clone(), false, events.clone());
    let outputs = encoder
        .encode_frame(&test_frame(), false)
        .expect("the confirmed HEVC 4:2:0 fallback produces the first frame");
    assert_eq!(outputs.len(), 1);
    assert!(outputs[0].is_keyframe);
    assert_eq!(encoder.config().codec, VideoCodec::Hevc);
    assert_eq!(encoder.config().chroma, ChromaFormat::Yuv420);
    assert!(!encoder.config().allow_h264_fallback);
    let announced = encoder
        .take_fallback_config()
        .expect("the HEVC fallback configuration must be re-announced");
    assert_eq!(announced.codec, VideoCodec::Hevc);
    assert_eq!(announced.chroma, ChromaFormat::Yuv420);
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            EncoderEvent::Encode {
                codec: VideoCodec::Av1,
                force_idr: false,
            },
            EncoderEvent::Create(VideoCodec::Hevc, ChromaFormat::Yuv420),
            EncoderEvent::ForceKeyframe(VideoCodec::Hevc),
            EncoderEvent::Encode {
                codec: VideoCodec::Hevc,
                force_idr: true,
            },
        ]
    );

    // When the confirmed HEVC fallback also fails, the track becomes terminal without
    // attempting the H.264 baseline the client refused.
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut failing = one_shot_encoder(adaptive, true, events.clone());
    let err = failing
        .encode_frame(&test_frame(), false)
        .expect_err("the confirmed HEVC fallback is injected to fail as well");
    assert!(err.is_terminal());
    assert_eq!(failing.config().codec, VideoCodec::Hevc);
    assert!(failing.take_fallback_config().is_none());
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            EncoderEvent::Encode {
                codec: VideoCodec::Av1,
                force_idr: false,
            },
            EncoderEvent::Create(VideoCodec::Hevc, ChromaFormat::Yuv420),
            EncoderEvent::ForceKeyframe(VideoCodec::Hevc),
            EncoderEvent::Encode {
                codec: VideoCodec::Hevc,
                force_idr: true,
            },
        ],
        "no H.264 encoder may be created for a client that declared H.264 4:2:0 undecodable"
    );
}

#[test]
fn e10_420_fallback_chain_walks_confirmed_codecs_before_baseline() {
    let host = GpuCapabilityProfile::rtx_5070_ti();
    let all_420 = ClientCodecCaps {
        supports_420: Some(Chroma420Caps {
            h264: true,
            hevc: true,
            av1: true,
        }),
        ..ClientCodecCaps::default()
    };
    let config = NvencSessionConfig::negotiate(
        &host,
        &all_420,
        EncodeQualityMode::AdaptiveWan,
        1920,
        1080,
        60,
        40_000,
    );
    assert_eq!(config.codec, VideoCodec::Av1);
    assert_eq!(config.chroma, ChromaFormat::Yuv420);
    assert_eq!(
        config.negotiated_420_chain,
        vec![VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264]
    );
    let hevc = config
        .fallback_after_first_frame_failure()
        .expect("AV1 failure retries the confirmed HEVC 4:2:0 before the baseline");
    assert_eq!(hevc.codec, VideoCodec::Hevc);
    assert_eq!(hevc.chroma, ChromaFormat::Yuv420);
    assert!(hevc.allow_h264_fallback);
    let h264 = hevc
        .fallback_after_first_frame_failure()
        .expect("HEVC failure finally retries the H.264 4:2:0 baseline");
    assert_eq!(h264.codec, VideoCodec::H264);
    assert_eq!(h264.chroma, ChromaFormat::Yuv420);
    assert!(
        h264.degradation_reason
            .is_some_and(|reason| reason.contains("first frame") && reason.contains("H.264 4:2:0"))
    );
    assert!(h264.fallback_after_first_frame_failure().is_none());

    // End-to-end: AV1 fails, the HEVC replacement also fails, and the H.264 baseline emits the
    // first frame with the frame id and keyframe semantics of a single swap.
    let events = Arc::new(Mutex::new(Vec::new()));
    let initial = Box::new(MockEncoder::new(config, true, events.clone()));
    let factory_events = events.clone();
    let create = move |config: NvencSessionConfig| {
        factory_events
            .lock()
            .unwrap()
            .push(EncoderEvent::Create(config.codec, config.chroma));
        let fail = config.codec == VideoCodec::Hevc;
        Ok(
            Box::new(MockEncoder::new(config, fail, factory_events.clone()))
                as Box<dyn VideoEncoderBackend>,
        )
    };
    let mut encoder = first_frame_fallback::OneShotEncoder::new(initial, create, false);
    let outputs = encoder
        .encode_frame(&test_frame(), false)
        .expect("the H.264 baseline retry produces the first frame");
    assert_eq!(outputs.len(), 1);
    assert!(outputs[0].is_keyframe);
    assert_eq!(outputs[0].frame_id, 1);
    assert_eq!(encoder.config().codec, VideoCodec::H264);
    assert_eq!(encoder.config().chroma, ChromaFormat::Yuv420);
    let announced = encoder
        .take_fallback_config()
        .expect("the final fallback configuration must be re-announced");
    assert_eq!(announced.codec, VideoCodec::H264);
    assert_eq!(announced.chroma, ChromaFormat::Yuv420);
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            EncoderEvent::Encode {
                codec: VideoCodec::Av1,
                force_idr: false,
            },
            EncoderEvent::Create(VideoCodec::Hevc, ChromaFormat::Yuv420),
            EncoderEvent::ForceKeyframe(VideoCodec::Hevc),
            EncoderEvent::Encode {
                codec: VideoCodec::Hevc,
                force_idr: true,
            },
            EncoderEvent::Create(VideoCodec::H264, ChromaFormat::Yuv420),
            EncoderEvent::ForceKeyframe(VideoCodec::H264),
            EncoderEvent::Encode {
                codec: VideoCodec::H264,
                force_idr: true,
            },
        ]
    );
    let next = encoder
        .encode_frame(&test_frame(), false)
        .expect("the H.264 replacement keeps encoding");
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].frame_id, 2);
}

#[test]
fn e10_legacy_adaptive_requires_confirmed_host_hevc_420_bit() {
    let unconfirmed_host =
        GpuCapabilityProfile::detect_from_adapter_name("NVIDIA GeForce RTX 5070 Ti");
    assert!(!unconfirmed_host.supports_hevc_420);
    let legacy_hevc_client = ClientCodecCaps {
        supports_hevc_444_hw: true,
        ..ClientCodecCaps::default()
    };
    assert_eq!(legacy_hevc_client.supports_420, None);

    let cfg = NvencSessionConfig::negotiate(
        &unconfirmed_host,
        &legacy_hevc_client,
        EncodeQualityMode::AdaptiveWan,
        1920,
        1080,
        60,
        40_000,
    );
    assert_eq!(cfg.codec, VideoCodec::H264);
    assert_eq!(cfg.chroma, ChromaFormat::Yuv420);
    assert!(!cfg.dual_nv12_mode);
    assert!(cfg.allow_h264_fallback);

    let confirmed_host = GpuCapabilityProfile::rtx_5070_ti();
    let confirmed = NvencSessionConfig::negotiate(
        &confirmed_host,
        &legacy_hevc_client,
        EncodeQualityMode::AdaptiveWan,
        1920,
        1080,
        60,
        40_000,
    );
    assert_eq!(confirmed.codec, VideoCodec::Hevc);
    assert_eq!(confirmed.chroma, ChromaFormat::Yuv420);
}

#[test]
fn e10_420_probe_requires_guid_preset_input_formats_and_initialization() {
    let hevc_guid = NV_ENC_CODEC_HEVC_GUID;
    let hevc_main = NV_ENC_HEVC_PROFILE_MAIN_GUID;
    let nv12 = NvEncBufferFormat::Nv12 as u32;
    let argb = NvEncBufferFormat::Argb as u32;
    let yuv444 = NvEncBufferFormat::Yuv444 as u32;
    let p1 = vec![NV_ENC_PRESET_P1_GUID, NV_ENC_PRESET_P2_GUID];

    // Codec GUID missing: preset, input-format and initialization steps must not run.
    let preset_called = std::cell::Cell::new(false);
    let input_called = std::cell::Cell::new(false);
    let init_called = std::cell::Cell::new(false);
    let missing_guid = confirm_420_codec_probe(
        hevc_guid,
        hevc_main,
        || Ok(vec![NV_ENC_CODEC_AV1_GUID]),
        |_| {
            preset_called.set(true);
            Ok(p1.clone())
        },
        |_| {
            input_called.set(true);
            Ok(vec![argb, nv12])
        },
        |_, _| {
            init_called.set(true);
            Ok(())
        },
    );
    assert_eq!(missing_guid, Err(Nvenc420ProbeFailure::CodecGuidMissing));
    assert!(!preset_called.get());
    assert!(!input_called.get());
    assert!(!init_called.get());

    // Codec GUID enumeration failed: no later step runs.
    let guid_query_failed = confirm_420_codec_probe(
        hevc_guid,
        hevc_main,
        || Err(Nvenc420ProbeFailure::CodecGuidQueryFailed(8)),
        |_| panic!("preset GUIDs must not be queried after a failed codec GUID query"),
        |_| panic!("input formats must not be queried after a failed codec GUID query"),
        |_, _| panic!("initialization must not run after a failed codec GUID query"),
    );
    assert_eq!(
        guid_query_failed,
        Err(Nvenc420ProbeFailure::CodecGuidQueryFailed(8))
    );

    // Preset enumeration failed: input formats and initialization must not run.
    let preset_query_failed = confirm_420_codec_probe(
        hevc_guid,
        hevc_main,
        || Ok(vec![hevc_guid]),
        |guid| {
            assert_eq!(guid, hevc_guid);
            Err(Nvenc420ProbeFailure::PresetGuidQueryFailed(8))
        },
        |_| panic!("input formats must not be queried after a failed preset GUID query"),
        |_, _| panic!("initialization must not run after a failed preset GUID query"),
    );
    assert_eq!(
        preset_query_failed,
        Err(Nvenc420ProbeFailure::PresetGuidQueryFailed(8))
    );

    // The driver enumerates P2 but not the P1 preset the probe initializes with.
    let p1_missing = confirm_420_codec_probe(
        hevc_guid,
        hevc_main,
        || Ok(vec![hevc_guid]),
        |_| Ok(vec![NV_ENC_PRESET_P2_GUID]),
        |_| panic!("input formats must not be queried without a supported P1 preset"),
        |_, _| panic!("initialization must not run without a supported P1 preset"),
    );
    assert_eq!(
        p1_missing,
        Err(Nvenc420ProbeFailure::PresetUnsupported(
            NV_ENC_PRESET_P1_GUID
        ))
    );

    // Input-format enumeration failed: initialization must not run.
    let format_query_failed = confirm_420_codec_probe(
        hevc_guid,
        hevc_main,
        || Ok(vec![hevc_guid]),
        |_| Ok(p1.clone()),
        |_| Err(Nvenc420ProbeFailure::InputFormatQueryFailed(8)),
        |_, _| panic!("initialization must not run after a failed input-format query"),
    );
    assert_eq!(
        format_query_failed,
        Err(Nvenc420ProbeFailure::InputFormatQueryFailed(8))
    );

    // NV12 only: the production single-stream path registers its capture texture as Argb.
    let init_called = std::cell::Cell::new(false);
    let argb_missing = confirm_420_codec_probe(
        hevc_guid,
        hevc_main,
        || Ok(vec![hevc_guid]),
        |_| Ok(p1.clone()),
        |_| Ok(vec![nv12, yuv444]),
        |_, _| {
            init_called.set(true);
            Ok(())
        },
    );
    assert_eq!(
        argb_missing,
        Err(Nvenc420ProbeFailure::InputFormatUnsupported(
            NvEncBufferFormat::Argb
        ))
    );
    assert!(!init_called.get());

    // Argb only: Dual-NV12 substreams register NV12 textures.
    let init_called = std::cell::Cell::new(false);
    let nv12_missing = confirm_420_codec_probe(
        hevc_guid,
        hevc_main,
        || Ok(vec![hevc_guid]),
        |_| Ok(p1.clone()),
        |_| Ok(vec![argb, yuv444]),
        |_, _| {
            init_called.set(true);
            Ok(())
        },
    );
    assert_eq!(
        nv12_missing,
        Err(Nvenc420ProbeFailure::InputFormatUnsupported(
            NvEncBufferFormat::Nv12
        ))
    );
    assert!(!init_called.get());

    // Main-profile initialization failure.
    let mut initialized_with = None;
    let init_failed = confirm_420_codec_probe(
        hevc_guid,
        hevc_main,
        || Ok(vec![hevc_guid]),
        |_| Ok(p1.clone()),
        |_| Ok(vec![argb, nv12]),
        |guid, profile_guid| {
            initialized_with = Some((guid, profile_guid));
            Err(Nvenc420ProbeFailure::InitializeFailed(8))
        },
    );
    assert_eq!(init_failed, Err(Nvenc420ProbeFailure::InitializeFailed(8)));
    assert_eq!(initialized_with, Some((hevc_guid, hevc_main)));

    // All evidence present: AV1 with its Main profile GUID is confirmed in SDK order.
    let order = std::cell::RefCell::new(Vec::new());
    let mut initialized_with = None;
    let confirmed = confirm_420_codec_probe(
        NV_ENC_CODEC_AV1_GUID,
        NV_ENC_AV1_PROFILE_MAIN_GUID,
        || {
            order.borrow_mut().push("codec-guids");
            Ok(vec![hevc_guid, NV_ENC_CODEC_AV1_GUID])
        },
        |guid| {
            order.borrow_mut().push("preset-guids");
            assert_eq!(guid, NV_ENC_CODEC_AV1_GUID);
            Ok(p1.clone())
        },
        |guid| {
            order.borrow_mut().push("input-formats");
            assert_eq!(guid, NV_ENC_CODEC_AV1_GUID);
            Ok(vec![argb, nv12])
        },
        |guid, profile_guid| {
            order.borrow_mut().push("initialize");
            initialized_with = Some((guid, profile_guid));
            Ok(())
        },
    );
    assert_eq!(confirmed, Ok(()));
    assert_eq!(
        &order.borrow()[..],
        ["codec-guids", "preset-guids", "input-formats", "initialize"].as_slice()
    );
    assert_eq!(
        initialized_with,
        Some((NV_ENC_CODEC_AV1_GUID, NV_ENC_AV1_PROFILE_MAIN_GUID))
    );
}

#[test]
fn e10_probe_evidence_enumerates_codec_guids_before_per_codec_queries() {
    let p1 = [NV_ENC_PRESET_P1_GUID, NV_ENC_PRESET_P2_GUID];
    let formats = [
        NvEncBufferFormat::Argb as u32,
        NvEncBufferFormat::Nv12 as u32,
    ];

    // Only AV1 is enumerated: HEVC must never receive a preset, input-format or capability
    // query, and codec GUID enumeration runs exactly once before all per-codec queries.
    let calls = std::cell::RefCell::new(Vec::new());
    let evidence = collect_probe_evidence(
        || {
            calls.borrow_mut().push("encode-guids".to_string());
            Ok(vec![NV_ENC_CODEC_AV1_GUID])
        },
        |codec_guid| {
            calls.borrow_mut().push(format!(
                "preset-guids:{}",
                codec_guid == NV_ENC_CODEC_AV1_GUID
            ));
            Ok(p1.to_vec())
        },
        |codec_guid| {
            calls.borrow_mut().push(format!(
                "input-formats:{}",
                codec_guid == NV_ENC_CODEC_AV1_GUID
            ));
            Ok(formats.to_vec())
        },
        |codec_guid, cap| {
            calls.borrow_mut().push(format!(
                "cap:{}:{}",
                codec_guid == NV_ENC_CODEC_AV1_GUID,
                cap
            ));
            Some(1)
        },
    )
    .expect("codec GUID enumeration succeeds");
    assert_eq!(
        *calls.borrow(),
        vec![
            "encode-guids".to_string(),
            "preset-guids:true".to_string(),
            "input-formats:true".to_string(),
            format!("cap:true:{}", NV_ENC_CAPS_SUPPORT_YUV444_ENCODE),
            format!("cap:true:{}", NV_ENC_CAPS_SUPPORT_LOSSLESS_ENCODE),
            format!("cap:true:{}", NV_ENC_CAPS_SUPPORT_10BIT_ENCODE),
        ]
    );
    assert_eq!(evidence.encode_guids, vec![NV_ENC_CODEC_AV1_GUID]);
    assert_eq!(
        evidence.hevc.preset_guids,
        Err(Nvenc420ProbeFailure::CodecGuidMissing)
    );
    assert!(
        !evidence.hevc.supports_yuv444
            && !evidence.hevc.supports_lossless
            && !evidence.hevc.supports_10bit
    );
    assert!(
        evidence.av1.supports_yuv444
            && evidence.av1.supports_lossless
            && evidence.av1.supports_10bit
    );
    assert!(evidence.av1.supports_preset(NV_ENC_PRESET_P1_GUID));
    assert!(evidence.av1.supports_input_format(NvEncBufferFormat::Argb));
    assert!(evidence.av1.supports_input_format(NvEncBufferFormat::Nv12));

    // A failed codec GUID enumeration stops before any per-codec query.
    let calls = std::cell::RefCell::new(Vec::new());
    let failed = collect_probe_evidence(
        || {
            calls.borrow_mut().push("encode-guids".to_string());
            Err(Nvenc420ProbeFailure::CodecGuidQueryFailed(8))
        },
        |_| panic!("no preset query may follow a failed codec GUID enumeration"),
        |_| panic!("no input-format query may follow a failed codec GUID enumeration"),
        |_, _| panic!("no capability query may follow a failed codec GUID enumeration"),
    );
    assert_eq!(
        failed.err(),
        Some(Nvenc420ProbeFailure::CodecGuidQueryFailed(8))
    );
    assert_eq!(*calls.borrow(), vec!["encode-guids".to_string()]);
}

#[test]
fn e10_probe_evidence_failed_prerequisites_stop_later_queries() {
    let p1 = [NV_ENC_PRESET_P1_GUID, NV_ENC_PRESET_P2_GUID];
    let formats = [
        NvEncBufferFormat::Argb as u32,
        NvEncBufferFormat::Nv12 as u32,
    ];

    // HEVC preset enumeration fails: no input-format or capability query for HEVC, while the
    // enumerated AV1 codec is still fully queried.
    let hevc_calls = std::cell::RefCell::new(Vec::new());
    let evidence = collect_probe_evidence(
        || Ok(vec![NV_ENC_CODEC_HEVC_GUID, NV_ENC_CODEC_AV1_GUID]),
        |codec_guid| {
            if codec_guid == NV_ENC_CODEC_HEVC_GUID {
                hevc_calls.borrow_mut().push("preset-guids");
                Err(Nvenc420ProbeFailure::PresetGuidQueryFailed(8))
            } else {
                Ok(p1.to_vec())
            }
        },
        |codec_guid| {
            if codec_guid == NV_ENC_CODEC_HEVC_GUID {
                hevc_calls.borrow_mut().push("input-formats");
            }
            Ok(formats.to_vec())
        },
        |codec_guid, _cap| {
            if codec_guid == NV_ENC_CODEC_HEVC_GUID {
                hevc_calls.borrow_mut().push("cap");
            }
            Some(1)
        },
    )
    .expect("codec GUID enumeration succeeds");
    assert_eq!(*hevc_calls.borrow(), vec!["preset-guids"]);
    assert_eq!(
        evidence.hevc.preset_guids,
        Err(Nvenc420ProbeFailure::PresetGuidQueryFailed(8))
    );
    assert!(
        !evidence.hevc.supports_yuv444
            && !evidence.hevc.supports_lossless
            && !evidence.hevc.supports_10bit
    );
    assert!(evidence.av1.supports_preset(NV_ENC_PRESET_P1_GUID));
    assert!(evidence.av1.supports_yuv444);

    // P1 missing from the codec's enumerated preset list: no input-format or capability query.
    let calls = std::cell::RefCell::new(Vec::new());
    let evidence = collect_probe_evidence(
        || Ok(vec![NV_ENC_CODEC_AV1_GUID]),
        |_| {
            calls.borrow_mut().push("preset-guids");
            Ok(vec![NV_ENC_PRESET_P2_GUID])
        },
        |_| {
            calls.borrow_mut().push("input-formats");
            Ok(formats.to_vec())
        },
        |_, _| {
            calls.borrow_mut().push("cap");
            Some(1)
        },
    )
    .expect("codec GUID enumeration succeeds");
    assert_eq!(*calls.borrow(), vec!["preset-guids"]);
    assert!(matches!(
        evidence.av1.preset_guids,
        Ok(ref guids) if guids == &[NV_ENC_PRESET_P2_GUID]
    ));
    assert!(!evidence.av1.supports_preset(NV_ENC_PRESET_P1_GUID));
    assert_eq!(
        evidence.av1.input_formats,
        Err(Nvenc420ProbeFailure::CodecGuidMissing)
    );
    assert!(!evidence.av1.supports_yuv444);

    // Input-format enumeration fails after presets succeeded: capability queries never run.
    let calls = std::cell::RefCell::new(Vec::new());
    let evidence = collect_probe_evidence(
        || Ok(vec![NV_ENC_CODEC_HEVC_GUID]),
        |_| {
            calls.borrow_mut().push("preset-guids");
            Ok(p1.to_vec())
        },
        |_| {
            calls.borrow_mut().push("input-formats");
            Err(Nvenc420ProbeFailure::InputFormatQueryFailed(8))
        },
        |_, _| {
            calls.borrow_mut().push("cap");
            Some(1)
        },
    )
    .expect("codec GUID enumeration succeeds");
    assert_eq!(*calls.borrow(), vec!["preset-guids", "input-formats"]);
    assert!(evidence.hevc.supports_preset(NV_ENC_PRESET_P1_GUID));
    assert_eq!(
        evidence.hevc.input_formats,
        Err(Nvenc420ProbeFailure::InputFormatQueryFailed(8))
    );
    assert!(
        !evidence.hevc.supports_yuv444
            && !evidence.hevc.supports_lossless
            && !evidence.hevc.supports_10bit
    );

    // A failing capability query reports only that capability as false.
    let evidence = collect_probe_evidence(
        || Ok(vec![NV_ENC_CODEC_HEVC_GUID]),
        |_| Ok(p1.to_vec()),
        |_| Ok(formats.to_vec()),
        |_, cap| match cap {
            NV_ENC_CAPS_SUPPORT_YUV444_ENCODE => Some(1),
            NV_ENC_CAPS_SUPPORT_LOSSLESS_ENCODE => None,
            _ => Some(1),
        },
    )
    .expect("codec GUID enumeration succeeds");
    assert!(evidence.hevc.supports_yuv444);
    assert!(!evidence.hevc.supports_lossless);
    assert!(evidence.hevc.supports_10bit);
}

fn evidence_with(
    presets: Vec<NvEncGuid>,
    formats: Vec<NvEncBufferFormat>,
    yuv444: bool,
    lossless: bool,
    ten_bit: bool,
) -> NvencCodecEvidence {
    NvencCodecEvidence {
        preset_guids: Ok(presets),
        input_formats: Ok(formats.iter().map(|format| *format as u32).collect()),
        supports_yuv444: yuv444,
        supports_lossless: lossless,
        supports_10bit: ten_bit,
    }
}

fn evidence_driver_caps(
    evidence: &NvencProbeEvidence,
) -> (NvencDriverCaps, Vec<(VideoCodec, NvEncGuid, NvEncGuid)>) {
    let probes = std::cell::RefCell::new(Vec::new());
    let caps = driver_caps_from_evidence(
        evidence,
        |codec, codec_guid, profile_guid, codec_evidence| {
            probes.borrow_mut().push((codec, codec_guid, profile_guid));
            confirm_420_codec_probe(
                codec_guid,
                profile_guid,
                || Ok(evidence.encode_guids.clone()),
                |_| codec_evidence.preset_guids.clone(),
                |_| codec_evidence.input_formats.clone(),
                |_, _| Ok(()),
            )
            .is_ok()
        },
    );
    (caps, probes.into_inner())
}

#[test]
fn e10_driver_caps_require_guid_preset_and_production_input_formats() {
    let p1 = vec![NV_ENC_PRESET_P1_GUID];
    let p1_p2 = vec![NV_ENC_PRESET_P1_GUID, NV_ENC_PRESET_P2_GUID];
    let both_formats = vec![NvEncBufferFormat::Argb, NvEncBufferFormat::Nv12];

    // Full evidence: every capability and both 4:2:0 throwaway probes are enabled.
    let complete = NvencProbeEvidence {
        encode_guids: vec![NV_ENC_CODEC_HEVC_GUID, NV_ENC_CODEC_AV1_GUID],
        hevc: evidence_with(p1_p2.clone(), both_formats.clone(), true, true, true),
        av1: evidence_with(p1_p2.clone(), both_formats.clone(), true, false, false),
    };
    let (caps, probes) = evidence_driver_caps(&complete);
    assert_eq!(
        caps,
        NvencDriverCaps {
            hevc_444: true,
            hevc_lossless: true,
            hevc_10bit: true,
            av1_444: true,
            hevc_420: true,
            av1_420: true,
        }
    );
    assert_eq!(
        probes,
        vec![
            (
                VideoCodec::Hevc,
                NV_ENC_CODEC_HEVC_GUID,
                NV_ENC_HEVC_PROFILE_MAIN_GUID
            ),
            (
                VideoCodec::Av1,
                NV_ENC_CODEC_AV1_GUID,
                NV_ENC_AV1_PROFILE_MAIN_GUID
            ),
        ]
    );

    // Missing Argb: single-stream 4:4:4/lossless/10-bit and both 4:2:0 paths stay disabled even
    // though the capability queries returned true.
    let nv12_only = NvencProbeEvidence {
        encode_guids: vec![NV_ENC_CODEC_HEVC_GUID, NV_ENC_CODEC_AV1_GUID],
        hevc: evidence_with(
            p1_p2.clone(),
            vec![NvEncBufferFormat::Nv12],
            true,
            true,
            true,
        ),
        av1: evidence_with(
            p1_p2.clone(),
            vec![NvEncBufferFormat::Nv12],
            true,
            false,
            false,
        ),
    };
    let (caps, _) = evidence_driver_caps(&nv12_only);
    assert_eq!(caps, NvencDriverCaps::default());

    // Missing P2: native 4:4:4 stays disabled, while P1-only capabilities and 4:2:0 still pass.
    let no_p2 = NvencProbeEvidence {
        encode_guids: vec![NV_ENC_CODEC_HEVC_GUID, NV_ENC_CODEC_AV1_GUID],
        hevc: evidence_with(p1.clone(), both_formats.clone(), true, true, true),
        av1: evidence_with(p1.clone(), both_formats.clone(), true, false, false),
    };
    let (caps, _) = evidence_driver_caps(&no_p2);
    assert_eq!(
        caps,
        NvencDriverCaps {
            hevc_444: false,
            hevc_lossless: true,
            hevc_10bit: true,
            av1_444: false,
            hevc_420: true,
            av1_420: true,
        }
    );

    // Codec not enumerated: its evidence is all-false, so neither native nor 4:2:0 bits enable.
    let av1_absent = NvencProbeEvidence {
        encode_guids: vec![NV_ENC_CODEC_HEVC_GUID],
        hevc: evidence_with(p1_p2, both_formats, true, true, true),
        av1: NvencCodecEvidence::not_enumerated(),
    };
    let (caps, _) = evidence_driver_caps(&av1_absent);
    assert!(!caps.av1_444);
    assert!(!caps.av1_420);
    assert!(caps.hevc_444 && caps.hevc_lossless && caps.hevc_10bit && caps.hevc_420);
}

#[test]
fn e10_failed_probe_reports_conservative_caps_that_clear_name_inferred_bits() {
    // The probe must always return Some so callers apply the driver result unconditionally.
    let caps = probe_nvenc_driver_caps(std::ptr::null_mut())
        .expect("a failed probe must still return conservative capabilities");
    assert_eq!(caps, NvencDriverCaps::default());
    assert!(!caps.hevc_444 && !caps.hevc_lossless && !caps.hevc_10bit);
    assert!(!caps.av1_444 && !caps.hevc_420 && !caps.av1_420);

    for adapter in ["NVIDIA GeForce RTX 5070 Ti", "Intel Arc A770"] {
        let mut gpu = GpuCapabilityProfile::detect_from_adapter_name(adapter);
        assert!(
            gpu.supports_hevc_444,
            "precondition: the adapter-name heuristic infers HEVC 4:4:4 for {adapter}"
        );
        assert!(gpu.supports_10bit_hdr, "{adapter}");
        gpu.apply_driver_caps(&caps);
        assert!(!gpu.supports_hevc_444, "{adapter}");
        assert!(!gpu.supports_hevc_lossless, "{adapter}");
        assert!(!gpu.supports_av1_444, "{adapter}");
        assert!(!gpu.supports_hevc_420, "{adapter}");
        assert!(!gpu.supports_av1_420, "{adapter}");
        assert!(!gpu.supports_10bit_hdr, "{adapter}");
    }

    // A Blackwell name-inferred profile downgraded by the conservative probe must not select
    // native 4:4:4 or HEVC/AV1 4:2:0; a legacy client lands on H.264 4:2:0 in every mode.
    let mut gpu = GpuCapabilityProfile::detect_from_adapter_name("NVIDIA GeForce RTX 5070 Ti");
    assert!(gpu.supports_av1_444 && gpu.supports_hevc_444 && gpu.supports_hevc_lossless);
    gpu.apply_driver_caps(&caps);
    for mode in [
        EncodeQualityMode::HardwareLossless,
        EncodeQualityMode::VisualLossless444,
        EncodeQualityMode::AdaptiveWan,
    ] {
        let cfg = NvencSessionConfig::negotiate(
            &gpu,
            &ClientCodecCaps::default(),
            mode,
            1920,
            1080,
            60,
            40_000,
        );
        assert_eq!(cfg.codec, VideoCodec::H264, "{mode:?}");
        assert_eq!(cfg.chroma, ChromaFormat::Yuv420, "{mode:?}");
        assert!(!cfg.dual_nv12_mode, "{mode:?}");
    }
}

#[test]
fn e10_native_444_falls_back_to_confirmed_420_chain() {
    let host = GpuCapabilityProfile::rtx_5070_ti();
    let client = ClientCodecCaps {
        supports_av1_444_hw: true,
        supports_420: Some(Chroma420Caps {
            h264: false,
            hevc: true,
            av1: false,
        }),
        ..ClientCodecCaps::default()
    };
    for mode in [
        EncodeQualityMode::VisualLossless444,
        EncodeQualityMode::AdaptiveWan,
    ] {
        let config = NvencSessionConfig::negotiate(&host, &client, mode, 1920, 1080, 60, 40_000);
        assert_eq!(config.codec, VideoCodec::Av1, "{mode:?}");
        assert_eq!(config.chroma, ChromaFormat::Yuv444Native, "{mode:?}");
        assert!(!config.allow_h264_fallback, "{mode:?}");
        assert_eq!(
            config.negotiated_420_chain,
            vec![VideoCodec::Hevc],
            "{mode:?}"
        );

        let fallback = config
            .fallback_after_first_frame_failure()
            .expect("native AV1 4:4:4 must fall back to confirmed HEVC 4:2:0");
        assert_eq!(fallback.codec, VideoCodec::Hevc, "{mode:?}");
        assert_eq!(fallback.chroma, ChromaFormat::Yuv420, "{mode:?}");
        assert!(!fallback.dual_nv12_mode, "{mode:?}");
        assert!(!fallback.allow_h264_fallback, "{mode:?}");
        assert_eq!(fallback.requested_quality_mode, mode, "{mode:?}");
        assert!(
            fallback.degradation_reason.is_some_and(
                |reason| reason.contains("first frame") && reason.contains("confirmed")
            )
        );
        assert!(
            fallback.fallback_after_first_frame_failure().is_none(),
            "HEVC is the last confirmed candidate and H.264 is refused / {mode:?}"
        );
    }

    // Native HEVC 4:4:4 lossless falls back to HEVC 4:2:0: the single-stream 4:2:0 profile is a
    // distinct configuration (chroma, lossless tuning and QP all differ), so the confirmed chain
    // is not skipped just because the codec GUID matches.
    let native_hevc_client = ClientCodecCaps {
        supports_hevc_444_hw: true,
        supports_420: Some(Chroma420Caps {
            h264: false,
            hevc: true,
            av1: false,
        }),
        ..ClientCodecCaps::default()
    };
    let lossless = NvencSessionConfig::negotiate(
        &host,
        &native_hevc_client,
        EncodeQualityMode::HardwareLossless,
        1920,
        1080,
        60,
        40_000,
    );
    assert_eq!(lossless.codec, VideoCodec::Hevc);
    assert_eq!(lossless.chroma, ChromaFormat::Yuv444Native);
    assert_eq!(lossless.negotiated_420_chain, vec![VideoCodec::Hevc]);
    let lossless_fallback = lossless
        .fallback_after_first_frame_failure()
        .expect("native HEVC 4:4:4 lossless falls back to confirmed HEVC 4:2:0");
    assert_eq!(lossless_fallback.codec, VideoCodec::Hevc);
    assert_eq!(lossless_fallback.chroma, ChromaFormat::Yuv420);
    assert!(!lossless_fallback.dual_nv12_mode);
    assert_eq!(
        lossless_fallback.quality_mode,
        EncodeQualityMode::AdaptiveWan
    );
    assert_eq!(lossless_fallback.const_qp, None);
    assert_eq!(
        lossless_fallback.tuning_info,
        NvEncTuningInfo::UltraLowLatency
    );
    assert!(!lossless_fallback.allow_h264_fallback);
    assert!(
        lossless_fallback
            .degradation_reason
            .is_some_and(|reason| reason.contains("first frame") && reason.contains("confirmed"))
    );
    assert!(
        lossless_fallback
            .fallback_after_first_frame_failure()
            .is_none()
    );

    // The full ordered native intersection is tried: AV1 4:4:4 first falls back to AV1 4:2:0,
    // then to the next confirmed codec.
    let native_av1_all = ClientCodecCaps {
        supports_av1_444_hw: true,
        supports_420: Some(Chroma420Caps {
            h264: false,
            hevc: true,
            av1: true,
        }),
        ..ClientCodecCaps::default()
    };
    let native_av1 = NvencSessionConfig::negotiate(
        &host,
        &native_av1_all,
        EncodeQualityMode::AdaptiveWan,
        1920,
        1080,
        60,
        40_000,
    );
    assert_eq!(native_av1.codec, VideoCodec::Av1);
    assert_eq!(native_av1.chroma, ChromaFormat::Yuv444Native);
    assert_eq!(
        native_av1.negotiated_420_chain,
        vec![VideoCodec::Av1, VideoCodec::Hevc]
    );
    let av1_420 = native_av1
        .fallback_after_first_frame_failure()
        .expect("native AV1 4:4:4 first falls back to confirmed AV1 4:2:0");
    assert_eq!(av1_420.codec, VideoCodec::Av1);
    assert_eq!(av1_420.chroma, ChromaFormat::Yuv420);
    assert!(!av1_420.dual_nv12_mode);
    let hevc_420 = av1_420
        .fallback_after_first_frame_failure()
        .expect("AV1 4:2:0 failure advances to confirmed HEVC 4:2:0");
    assert_eq!(hevc_420.codec, VideoCodec::Hevc);
    assert_eq!(hevc_420.chroma, ChromaFormat::Yuv420);
    assert!(hevc_420.fallback_after_first_frame_failure().is_none());

    // End-to-end: the wrapper announces the confirmed HEVC 4:2:0 profile it landed on.
    let config = NvencSessionConfig::negotiate(
        &host,
        &client,
        EncodeQualityMode::AdaptiveWan,
        1920,
        1080,
        60,
        40_000,
    );
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut encoder = one_shot_encoder(config, false, events.clone());
    let outputs = encoder
        .encode_frame(&test_frame(), false)
        .expect("the confirmed HEVC 4:2:0 fallback produces the first frame");
    assert_eq!(outputs.len(), 1);
    assert!(outputs[0].is_keyframe);
    assert_eq!(outputs[0].frame_id, 1);
    assert_eq!(encoder.config().codec, VideoCodec::Hevc);
    assert_eq!(encoder.config().chroma, ChromaFormat::Yuv420);
    let announced = encoder
        .take_fallback_config()
        .expect("the confirmed HEVC 4:2:0 fallback must be announced");
    assert_eq!(announced.codec, VideoCodec::Hevc);
    assert_eq!(announced.chroma, ChromaFormat::Yuv420);
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            EncoderEvent::Encode {
                codec: VideoCodec::Av1,
                force_idr: false,
            },
            EncoderEvent::Create(VideoCodec::Hevc, ChromaFormat::Yuv420),
            EncoderEvent::ForceKeyframe(VideoCodec::Hevc),
            EncoderEvent::Encode {
                codec: VideoCodec::Hevc,
                force_idr: true,
            },
        ]
    );
}

#[test]
fn e10_dual_nv12_falls_back_through_confirmed_420_chain() {
    let host = GpuCapabilityProfile::rtx_5070_ti();
    let client = ClientCodecCaps {
        supports_dual_nv12_shader: true,
        supports_420: Some(Chroma420Caps {
            h264: false,
            hevc: true,
            av1: true,
        }),
        ..ClientCodecCaps::default()
    };
    for mode in [
        EncodeQualityMode::HardwareLossless,
        EncodeQualityMode::VisualLossless444,
        EncodeQualityMode::AdaptiveWan,
    ] {
        let config = NvencSessionConfig::negotiate(&host, &client, mode, 1920, 1080, 60, 40_000);
        assert_eq!(config.codec, VideoCodec::Hevc, "{mode:?}");
        assert_eq!(config.chroma, ChromaFormat::Yuv444DualNv12, "{mode:?}");
        assert!(config.dual_nv12_mode, "{mode:?}");
        assert!(!config.allow_h264_fallback, "{mode:?}");
        assert_eq!(
            config.negotiated_420_chain,
            vec![VideoCodec::Hevc, VideoCodec::Av1],
            "{mode:?}"
        );

        let hevc = config
            .fallback_after_first_frame_failure()
            .expect("dual-NV12 HEVC falls back to single-stream HEVC 4:2:0 first");
        assert_eq!(hevc.codec, VideoCodec::Hevc, "{mode:?}");
        assert_eq!(hevc.chroma, ChromaFormat::Yuv420, "{mode:?}");
        assert!(!hevc.dual_nv12_mode, "{mode:?}");
        assert!(!hevc.allow_h264_fallback, "{mode:?}");
        assert_eq!(hevc.requested_quality_mode, mode, "{mode:?}");
        assert!(
            hevc.degradation_reason.is_some_and(
                |reason| reason.contains("first frame") && reason.contains("confirmed")
            )
        );

        let av1 = hevc
            .fallback_after_first_frame_failure()
            .expect("single-stream HEVC 4:2:0 failure advances to confirmed AV1 4:2:0");
        assert_eq!(av1.codec, VideoCodec::Av1, "{mode:?}");
        assert_eq!(av1.chroma, ChromaFormat::Yuv420, "{mode:?}");
        assert!(!av1.dual_nv12_mode, "{mode:?}");
        assert!(!av1.allow_h264_fallback, "{mode:?}");
        assert!(
            av1.degradation_reason.is_some_and(
                |reason| reason.contains("first frame") && reason.contains("confirmed")
            )
        );
        assert!(
            av1.fallback_after_first_frame_failure().is_none(),
            "AV1 is the last confirmed candidate and H.264 is refused / {mode:?}"
        );
    }

    // With H.264 confirmed, the single-stream 4:2:0 profile is already part of the ordered
    // intersection: it is tried once in preference order and not retried as a fixed baseline.
    let all_420 = ClientCodecCaps {
        supports_dual_nv12_shader: true,
        supports_420: Some(Chroma420Caps {
            h264: true,
            hevc: true,
            av1: true,
        }),
        ..ClientCodecCaps::default()
    };
    let dual_h264 = NvencSessionConfig::negotiate(
        &host,
        &all_420,
        EncodeQualityMode::AdaptiveWan,
        1920,
        1080,
        60,
        40_000,
    );
    assert_eq!(dual_h264.codec, VideoCodec::H264);
    assert_eq!(dual_h264.chroma, ChromaFormat::Yuv444DualNv12);
    assert_eq!(
        dual_h264.negotiated_420_chain,
        vec![VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1]
    );
    let h264_stream = dual_h264
        .fallback_after_first_frame_failure()
        .expect("dual-NV12 H.264 failure first moves to single-stream H.264 4:2:0");
    assert_eq!(h264_stream.codec, VideoCodec::H264);
    assert_eq!(h264_stream.chroma, ChromaFormat::Yuv420);
    assert!(!h264_stream.dual_nv12_mode);
    assert!(h264_stream.allow_h264_fallback);
    let hevc = h264_stream
        .fallback_after_first_frame_failure()
        .expect("H.264 4:2:0 failure advances to the confirmed HEVC 4:2:0");
    assert_eq!(hevc.codec, VideoCodec::Hevc);
    assert_eq!(hevc.chroma, ChromaFormat::Yuv420);
    let av1 = hevc
        .fallback_after_first_frame_failure()
        .expect("HEVC failure advances to the confirmed AV1 4:2:0");
    assert_eq!(av1.codec, VideoCodec::Av1);
    assert_eq!(av1.chroma, ChromaFormat::Yuv420);
    assert!(
        av1.fallback_after_first_frame_failure().is_none(),
        "the intersection is exhausted and H.264 4:2:0 was already tried in chain order"
    );
}

#[test]
fn e10_lazy_chain_create_failure_advances_to_next_confirmed_codec() {
    let host = GpuCapabilityProfile::rtx_5070_ti();
    let all_420 = ClientCodecCaps {
        supports_420: Some(Chroma420Caps {
            h264: true,
            hevc: true,
            av1: true,
        }),
        ..ClientCodecCaps::default()
    };
    let config = NvencSessionConfig::negotiate(
        &host,
        &all_420,
        EncodeQualityMode::AdaptiveWan,
        1920,
        1080,
        60,
        40_000,
    );
    assert_eq!(
        config.negotiated_420_chain,
        vec![VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264]
    );

    let events = Arc::new(Mutex::new(Vec::new()));
    let initial = Box::new(MockEncoder::new(config, true, events.clone()));
    let factory_events = events.clone();
    let create = move |config: NvencSessionConfig| {
        factory_events
            .lock()
            .unwrap()
            .push(EncoderEvent::Create(config.codec, config.chroma));
        if config.codec == VideoCodec::Hevc {
            return Err(EncoderError::NvencCall {
                call: "mockCreate",
                status: 1,
                detail: "injected HEVC 4:2:0 creation failure".into(),
            });
        }
        Ok(
            Box::new(MockEncoder::new(config, false, factory_events.clone()))
                as Box<dyn VideoEncoderBackend>,
        )
    };
    let mut encoder = first_frame_fallback::OneShotEncoder::new(initial, create, false);
    let outputs = encoder
        .encode_frame(&test_frame(), false)
        .expect("HEVC creation failure must advance to the confirmed H.264 4:2:0 candidate");
    assert_eq!(outputs.len(), 1);
    assert!(outputs[0].is_keyframe);
    assert_eq!(outputs[0].frame_id, 1);
    assert_eq!(encoder.last_frame_id(), 1);
    assert_eq!(encoder.config().codec, VideoCodec::H264);
    assert_eq!(encoder.config().chroma, ChromaFormat::Yuv420);
    let announced = encoder
        .take_fallback_config()
        .expect("only the candidate that actually produced the frame is announced");
    assert_eq!(announced.codec, VideoCodec::H264);
    assert_eq!(announced.chroma, ChromaFormat::Yuv420);
    assert!(encoder.take_fallback_config().is_none());
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            EncoderEvent::Encode {
                codec: VideoCodec::Av1,
                force_idr: false,
            },
            EncoderEvent::Create(VideoCodec::Hevc, ChromaFormat::Yuv420),
            EncoderEvent::Create(VideoCodec::H264, ChromaFormat::Yuv420),
            EncoderEvent::ForceKeyframe(VideoCodec::H264),
            EncoderEvent::Encode {
                codec: VideoCodec::H264,
                force_idr: true,
            },
        ]
    );
}

#[test]
fn e10_lazy_chain_create_failures_end_terminal_and_sticky() {
    let host = GpuCapabilityProfile::rtx_5070_ti();
    let all_420 = ClientCodecCaps {
        supports_420: Some(Chroma420Caps {
            h264: true,
            hevc: true,
            av1: true,
        }),
        ..ClientCodecCaps::default()
    };
    let config = NvencSessionConfig::negotiate(
        &host,
        &all_420,
        EncodeQualityMode::AdaptiveWan,
        1920,
        1080,
        60,
        40_000,
    );

    let events = Arc::new(Mutex::new(Vec::new()));
    let initial = Box::new(MockEncoder::new(config, true, events.clone()));
    let factory_events = events.clone();
    let create = move |config: NvencSessionConfig| {
        factory_events
            .lock()
            .unwrap()
            .push(EncoderEvent::Create(config.codec, config.chroma));
        Err(EncoderError::NvencCall {
            call: "mockCreate",
            status: 1,
            detail: format!("injected {:?} creation failure", config.codec),
        })
    };
    let mut encoder = first_frame_fallback::OneShotEncoder::new(initial, create, false);
    let err = encoder
        .encode_frame(&test_frame(), false)
        .expect_err("every remaining candidate fails creation");
    assert!(matches!(err, EncoderError::TerminalEncoder { .. }));
    assert!(err.is_terminal());
    assert!(encoder.take_fallback_config().is_none());
    let event_count = events.lock().unwrap().len();
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            EncoderEvent::Encode {
                codec: VideoCodec::Av1,
                force_idr: false,
            },
            EncoderEvent::Create(VideoCodec::Hevc, ChromaFormat::Yuv420),
            EncoderEvent::Create(VideoCodec::H264, ChromaFormat::Yuv420),
        ]
    );

    let second = encoder
        .encode_frame(&test_frame(), false)
        .expect_err("a terminal track remains terminal");
    assert!(second.is_terminal());
    let reconfigure = encoder
        .reconfigure(h264_420_config())
        .expect_err("terminal tracks reject rebuild-oriented reconfiguration");
    assert!(reconfigure.is_terminal());
    assert_eq!(
        events.lock().unwrap().len(),
        event_count,
        "no call may create or encode after the terminal state"
    );
}

#[test]
fn e10_eager_fallback_continues_confirmed_chain_after_lazy_failure() {
    let host = GpuCapabilityProfile::rtx_5070_ti();
    let all_420 = ClientCodecCaps {
        supports_420: Some(Chroma420Caps {
            h264: true,
            hevc: true,
            av1: true,
        }),
        ..ClientCodecCaps::default()
    };
    let initial_config = NvencSessionConfig::negotiate(
        &host,
        &all_420,
        EncodeQualityMode::AdaptiveWan,
        1920,
        1080,
        60,
        40_000,
    );
    let eager_fallback = initial_config
        .fallback_after_first_frame_failure()
        .expect("an eager AV1 creation failure first moves to the confirmed HEVC 4:2:0");
    assert_eq!(eager_fallback.codec, VideoCodec::Hevc);
    assert_eq!(eager_fallback.chroma, ChromaFormat::Yuv420);

    let events = Arc::new(Mutex::new(Vec::new()));
    // HEVC was created eagerly but fails its lazy first-frame initialization.
    let hevc_encoder = Box::new(MockEncoder::new(
        eager_fallback.clone(),
        true,
        events.clone(),
    ));
    let factory_events = events.clone();
    let create = move |config: NvencSessionConfig| {
        factory_events
            .lock()
            .unwrap()
            .push(EncoderEvent::Create(config.codec, config.chroma));
        Ok(
            Box::new(MockEncoder::new(config, false, factory_events.clone()))
                as Box<dyn VideoEncoderBackend>,
        )
    };
    // retry_used == true mirrors create_best_encoder_checked wrapping an eagerly created fallback.
    let mut encoder = first_frame_fallback::OneShotEncoder::new(hevc_encoder, create, true);
    let outputs = encoder
        .encode_frame(&test_frame(), false)
        .expect("the lazy HEVC failure must still advance to the confirmed H.264 4:2:0 candidate");
    assert_eq!(outputs.len(), 1);
    assert!(outputs[0].is_keyframe);
    assert_eq!(outputs[0].frame_id, 1);
    assert_eq!(encoder.last_frame_id(), 1);
    assert_eq!(encoder.config().codec, VideoCodec::H264);
    assert_eq!(encoder.config().chroma, ChromaFormat::Yuv420);
    let announced = encoder
        .take_fallback_config()
        .expect("the confirmed H.264 4:2:0 fallback must be announced");
    assert_eq!(announced.codec, VideoCodec::H264);
    assert_eq!(announced.chroma, ChromaFormat::Yuv420);
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            EncoderEvent::Encode {
                codec: VideoCodec::Hevc,
                force_idr: false,
            },
            EncoderEvent::Create(VideoCodec::H264, ChromaFormat::Yuv420),
            EncoderEvent::ForceKeyframe(VideoCodec::H264),
            EncoderEvent::Encode {
                codec: VideoCodec::H264,
                force_idr: true,
            },
        ]
    );
}

#[test]
fn e10_eager_chain_terminates_at_confirmed_tail() {
    let host = GpuCapabilityProfile::rtx_5070_ti();
    let all_420 = ClientCodecCaps {
        supports_420: Some(Chroma420Caps {
            h264: true,
            hevc: true,
            av1: true,
        }),
        ..ClientCodecCaps::default()
    };
    let initial_config = NvencSessionConfig::negotiate(
        &host,
        &all_420,
        EncodeQualityMode::AdaptiveWan,
        1920,
        1080,
        60,
        40_000,
    );
    let eager_fallback = initial_config
        .fallback_after_first_frame_failure()
        .expect("the eager AV1 creation failure first moves to the confirmed HEVC 4:2:0");

    let events = Arc::new(Mutex::new(Vec::new()));
    let hevc_encoder = Box::new(MockEncoder::new(eager_fallback, true, events.clone()));
    let factory_events = events.clone();
    let create = move |config: NvencSessionConfig| {
        factory_events
            .lock()
            .unwrap()
            .push(EncoderEvent::Create(config.codec, config.chroma));
        Ok(
            Box::new(MockEncoder::new(config, true, factory_events.clone()))
                as Box<dyn VideoEncoderBackend>,
        )
    };
    let mut encoder = first_frame_fallback::OneShotEncoder::new(hevc_encoder, create, true);
    let err = encoder
        .encode_frame(&test_frame(), false)
        .expect_err("the final confirmed H.264 candidate is also injected to fail");
    assert!(err.is_terminal());
    assert!(encoder.take_fallback_config().is_none());
    let event_count = events.lock().unwrap().len();
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            EncoderEvent::Encode {
                codec: VideoCodec::Hevc,
                force_idr: false,
            },
            EncoderEvent::Create(VideoCodec::H264, ChromaFormat::Yuv420),
            EncoderEvent::ForceKeyframe(VideoCodec::H264),
            EncoderEvent::Encode {
                codec: VideoCodec::H264,
                force_idr: true,
            },
        ],
        "the chain ends at the confirmed tail without another rebuild"
    );
    let second = encoder
        .encode_frame(&test_frame(), false)
        .expect_err("a terminal track remains terminal");
    assert!(second.is_terminal());
    let reconfigure = encoder
        .reconfigure(h264_420_config())
        .expect_err("terminal tracks reject rebuild-oriented reconfiguration");
    assert!(reconfigure.is_terminal());
    assert_eq!(events.lock().unwrap().len(), event_count);
}

#[test]
fn e10_config_equality_ignores_fallback_cursor_but_compares_real_fields() {
    let host = GpuCapabilityProfile::rtx_5070_ti();
    let all_420 = ClientCodecCaps {
        supports_420: Some(Chroma420Caps {
            h264: true,
            hevc: true,
            av1: true,
        }),
        ..ClientCodecCaps::default()
    };
    let config = NvencSessionConfig::negotiate(
        &host,
        &all_420,
        EncodeQualityMode::AdaptiveWan,
        1920,
        1080,
        60,
        40_000,
    );
    assert_eq!(
        config.negotiated_420_chain,
        vec![VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264]
    );
    assert_eq!(config.negotiated_420_next_index, 0);

    let mut advanced = config.clone();
    advanced.negotiated_420_next_index = 2;
    assert_eq!(
        config, advanced,
        "moving the private fallback cursor is progress, not a configuration change"
    );
    assert_eq!(
        advanced, config,
        "configuration equality must stay symmetric when only the cursor differs"
    );
    assert!(
        !(config != advanced),
        "a cursor-only change must not be detected as a configuration change"
    );

    let assert_differs = |label: &str, mutate: &dyn Fn(&mut NvencSessionConfig)| {
        let mut changed = config.clone();
        mutate(&mut changed);
        assert_ne!(
            config, changed,
            "{label} must participate in configuration equality"
        );
        assert_ne!(changed, config, "{label} inequality must stay symmetric");
    };
    assert_differs("codec", &|c| {
        c.codec = if c.codec == VideoCodec::Av1 {
            VideoCodec::Hevc
        } else {
            VideoCodec::Av1
        }
    });
    assert_differs("chroma", &|c| c.chroma = ChromaFormat::Yuv444DualNv12);
    assert_differs("bit_depth", &|c| c.bit_depth = ColorBitDepth::Bit10Hdr);
    assert_differs("requested_quality_mode", &|c| {
        c.requested_quality_mode = EncodeQualityMode::HardwareLossless
    });
    assert_differs("quality_mode", &|c| {
        c.quality_mode = EncodeQualityMode::VisualLossless444
    });
    assert_differs("degradation_reason", &|c| {
        c.degradation_reason = Some("changed degradation reason")
    });
    assert_differs("width", &|c| c.width += 2);
    assert_differs("height", &|c| c.height += 2);
    assert_differs("target_fps", &|c| c.target_fps += 1);
    assert_differs("max_bitrate_kbps", &|c| c.max_bitrate_kbps += 1);
    assert_differs("preset", &|c| {
        c.preset = if c.preset == NvEncPresetTier::P1 {
            NvEncPresetTier::P2
        } else {
            NvEncPresetTier::P1
        }
    });
    assert_differs("tuning_info", &|c| {
        c.tuning_info = if c.tuning_info == NvEncTuningInfo::UltraLowLatency {
            NvEncTuningInfo::Lossless
        } else {
            NvEncTuningInfo::UltraLowLatency
        }
    });
    assert_differs("chroma_format_idc", &|c| {
        c.chroma_format_idc = if c.chroma_format_idc == 1 { 3 } else { 1 }
    });
    assert_differs("const_qp", &|c| {
        c.const_qp = if c.const_qp.is_none() { Some(0) } else { None }
    });
    assert_differs("zero_reorder_delay", &|c| {
        c.zero_reorder_delay = !c.zero_reorder_delay
    });
    assert_differs("intra_refresh", &|c| c.intra_refresh = !c.intra_refresh);
    assert_differs("intra_refresh_period_frames", &|c| {
        c.intra_refresh_period_frames += 1
    });
    assert_differs("intra_refresh_duration_frames", &|c| {
        c.intra_refresh_duration_frames += 1
    });
    assert_differs("dual_nv12_mode", &|c| c.dual_nv12_mode = !c.dual_nv12_mode);
    assert_differs("allow_h264_fallback", &|c| {
        c.allow_h264_fallback = !c.allow_h264_fallback
    });
    assert_differs("negotiated_420_chain", &|c| {
        c.negotiated_420_chain.push(VideoCodec::Av1)
    });
}

#[test]
fn e10_production_eager_orchestration_continues_confirmed_chain_after_lazy_failure() {
    let host = GpuCapabilityProfile::rtx_5070_ti();
    let all_420 = ClientCodecCaps {
        supports_420: Some(Chroma420Caps {
            h264: true,
            hevc: true,
            av1: true,
        }),
        ..ClientCodecCaps::default()
    };
    let config = NvencSessionConfig::negotiate(
        &host,
        &all_420,
        EncodeQualityMode::AdaptiveWan,
        1920,
        1080,
        60,
        40_000,
    );
    assert_eq!(
        config.negotiated_420_chain,
        vec![VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264]
    );

    let events = Arc::new(Mutex::new(Vec::new()));
    let factory_events = events.clone();
    let create = move |config: NvencSessionConfig| {
        factory_events
            .lock()
            .unwrap()
            .push(EncoderEvent::Create(config.codec, config.chroma));
        match config.codec {
            // The negotiated AV1 4:2:0 profile fails eagerly before any frame is encoded.
            VideoCodec::Av1 => Err(EncoderError::NvencCall {
                call: "mockCreate",
                status: 1,
                detail: "injected AV1 4:2:0 creation failure".into(),
            }),
            // HEVC opens eagerly but fails its lazy first-frame initialization.
            VideoCodec::Hevc => Ok(
                Box::new(MockEncoder::new(config, true, factory_events.clone()))
                    as Box<dyn VideoEncoderBackend>,
            ),
            // The next confirmed chain candidate is created lazily after the HEVC first-frame
            // failure and produces the frame.
            VideoCodec::H264 => Ok(
                Box::new(MockEncoder::new(config, false, factory_events.clone()))
                    as Box<dyn VideoEncoderBackend>,
            ),
        }
    };

    // The same eager orchestration helper that `create_best_encoder_checked` calls with the real
    // NVENC/D3D11 factory wraps the eagerly created HEVC fallback in the lazy first-frame chain.
    let mut encoder = create_best_encoder_with_factory(config, false, create)
        .expect("the eager HEVC fallback opens after AV1 creation fails");
    assert_eq!(encoder.config().codec, VideoCodec::Hevc);
    assert_eq!(encoder.config().chroma, ChromaFormat::Yuv420);

    let outputs = encoder
        .encode_frame(&test_frame(), false)
        .expect("the lazy HEVC failure must continue along the confirmed chain to H.264 4:2:0");
    assert_eq!(outputs.len(), 1);
    assert!(outputs[0].is_keyframe);
    assert_eq!(outputs[0].frame_id, 1);
    assert_eq!(encoder.last_frame_id(), 1);
    assert_eq!(encoder.config().codec, VideoCodec::H264);
    assert_eq!(encoder.config().chroma, ChromaFormat::Yuv420);
    let announced = encoder
        .take_fallback_config()
        .expect("only the candidate that produced the frame is announced");
    assert_eq!(announced.codec, VideoCodec::H264);
    assert_eq!(announced.chroma, ChromaFormat::Yuv420);
    assert!(encoder.take_fallback_config().is_none());

    let second = encoder
        .encode_frame(&test_frame(), false)
        .expect("subsequent frames stay on the confirmed H.264 4:2:0 encoder");
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].frame_id, 2);
    assert!(!second[0].is_keyframe);
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            EncoderEvent::Create(VideoCodec::Av1, ChromaFormat::Yuv420),
            EncoderEvent::Create(VideoCodec::Hevc, ChromaFormat::Yuv420),
            EncoderEvent::Encode {
                codec: VideoCodec::Hevc,
                force_idr: false,
            },
            EncoderEvent::Create(VideoCodec::H264, ChromaFormat::Yuv420),
            EncoderEvent::ForceKeyframe(VideoCodec::H264),
            EncoderEvent::Encode {
                codec: VideoCodec::H264,
                force_idr: true,
            },
            EncoderEvent::Encode {
                codec: VideoCodec::H264,
                force_idr: false,
            },
        ]
    );
}

#[test]
fn e10_production_eager_multi_hop_create_failures_return_last_error() {
    let host = GpuCapabilityProfile::rtx_5070_ti();
    let all_420 = ClientCodecCaps {
        supports_420: Some(Chroma420Caps {
            h264: true,
            hevc: true,
            av1: true,
        }),
        ..ClientCodecCaps::default()
    };
    let config = NvencSessionConfig::negotiate(
        &host,
        &all_420,
        EncodeQualityMode::AdaptiveWan,
        1920,
        1080,
        60,
        40_000,
    );
    let chain = config.negotiated_420_chain.clone();
    assert_eq!(
        chain,
        vec![VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264]
    );

    let events = Arc::new(Mutex::new(Vec::new()));
    let factory_events = events.clone();
    let create = move |config: NvencSessionConfig| {
        factory_events
            .lock()
            .unwrap()
            .push(EncoderEvent::Create(config.codec, config.chroma));
        Err(EncoderError::NvencCall {
            call: "mockCreate",
            status: 1,
            detail: format!("injected {:?} creation failure", config.codec),
        })
    };

    let err = create_best_encoder_with_factory(config, false, create)
        .err()
        .expect("every eager candidate fails creation");
    match &err {
        EncoderError::NvencCall {
            call,
            status,
            detail,
        } => {
            assert_eq!(*call, "mockCreate");
            assert_eq!(*status, 1);
            assert_eq!(detail, "injected H264 creation failure");
        }
        other => panic!("expected the last NvencCall error, got {other:?}"),
    }
    assert!(!err.is_terminal());
    let recorded = events.lock().unwrap();
    assert_eq!(recorded.len(), chain.len());
    assert_eq!(
        *recorded,
        chain
            .iter()
            .map(|&codec| EncoderEvent::Create(codec, ChromaFormat::Yuv420))
            .collect::<Vec<_>>(),
        "the factory is called once per chain entry and no encoder session is retained after failure"
    );
}

/// Shared pool modelling a driver with a fixed NVENC session capacity.
///
/// Sessions are acquired lazily on the first encode and returned in `Drop`, mirroring how the
/// hardware backend owns and releases its driver sessions. When a dual-NV12 backend opens slot 0
/// and is denied slot 1, it keeps slot 0 alive until dropped, so tests can assert that the
/// partially initialized backend is destroyed before a successor is created.
struct FakeSessionPool {
    capacity: u32,
    in_use: u32,
    log: Vec<String>,
}

impl FakeSessionPool {
    fn new(capacity: u32) -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            capacity,
            in_use: 0,
            log: Vec::new(),
        }))
    }
}

/// Fake hardware backend that opens a fixed number of sessions (two for Dual-NV12, one for
/// single-stream) from a shared capacity-limited pool and releases them when dropped.
struct CapacityBackend {
    config: NvencSessionConfig,
    label: String,
    sessions_required: u32,
    sessions_held: u32,
    fail_first_encode: bool,
    forced: bool,
    frame_counter: u32,
    last_emitted_frame_id: u32,
    pool: Arc<Mutex<FakeSessionPool>>,
    events: Arc<Mutex<Vec<EncoderEvent>>>,
}

impl VideoEncoderBackend for CapacityBackend {
    fn config(&self) -> &NvencSessionConfig {
        &self.config
    }

    fn is_hardware(&self) -> bool {
        true
    }

    fn backend_name(&self) -> &'static str {
        "capacity-fake-nvenc"
    }

    fn force_keyframe(&mut self) {
        self.forced = true;
        self.events
            .lock()
            .unwrap()
            .push(EncoderEvent::ForceKeyframe(self.config.codec));
    }

    fn last_frame_id(&self) -> u32 {
        self.last_emitted_frame_id
    }

    fn set_next_frame_id(&mut self, next_frame_id: u32) {
        self.frame_counter = next_frame_id.wrapping_sub(1);
        self.last_emitted_frame_id = self.frame_counter;
    }

    fn reconfigure(&mut self, _config: NvencSessionConfig) -> Result<(), EncoderError> {
        Err(EncoderError::InvalidConfig(
            "the capacity fake only models negotiated configuration".into(),
        ))
    }

    fn encode_frame(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
    ) -> Result<Vec<EncodedFrameOutput>, EncoderError> {
        self.events.lock().unwrap().push(EncoderEvent::Encode {
            codec: self.config.codec,
            force_idr,
        });
        self.frame_counter = self.last_emitted_frame_id.wrapping_add(1);
        let frame_id = self.frame_counter;
        // Lazy session acquisition on the first encode, matching the hardware backend.
        while self.sessions_held < self.sessions_required {
            let slot = self.sessions_held;
            let opened = {
                let mut pool = self.pool.lock().unwrap();
                if pool.in_use >= pool.capacity {
                    let in_use = pool.in_use;
                    pool.log.push(format!(
                        "open-denied:{}:slot{slot}:in_use={in_use}",
                        self.label
                    ));
                    false
                } else {
                    pool.in_use += 1;
                    pool.log.push(format!("open:{}:slot{slot}", self.label));
                    true
                }
            };
            if !opened {
                // Keep the already-opened slots (if any) until this backend is dropped.
                return Err(EncoderError::NvencCall {
                    call: "nvEncOpenEncodeSessionEx",
                    status: 1,
                    detail: format!("injected session capacity limit for {}", self.label),
                });
            }
            self.sessions_held += 1;
        }
        if self.fail_first_encode {
            self.fail_first_encode = false;
            return Err(EncoderError::NvencCall {
                call: "nvEncInitializeEncoder",
                status: 1,
                detail: format!("injected first-frame setup failure for {}", self.label),
            });
        }
        let is_keyframe = force_idr || self.forced;
        self.forced = false;
        self.last_emitted_frame_id = frame_id;
        let substreams = if self.config.dual_nv12_mode { 2 } else { 1 };
        let outputs = (0..substreams)
            .map(|substream_id| EncodedFrameOutput {
                substream_id,
                frame_id,
                is_keyframe,
                is_intra_refresh: false,
                host_encode_us: 1,
                format_tag: self.config.format_tag(),
                capture_pts_us: frame.capture_timestamp_us,
                bitstream: Bytes::from_static(b"capacity-fake"),
            })
            .collect();
        Ok(outputs)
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

impl Drop for CapacityBackend {
    fn drop(&mut self) {
        let mut pool = self.pool.lock().unwrap();
        pool.in_use -= self.sessions_held;
        pool.log.push(format!(
            "drop:{}:released={}",
            self.label, self.sessions_held
        ));
    }
}

/// Builds a factory that records every create/drop with the pool occupancy at that instant.
fn capacity_factory(
    pool: Arc<Mutex<FakeSessionPool>>,
    events: Arc<Mutex<Vec<EncoderEvent>>>,
    fail_first_encode: bool,
) -> impl FnMut(NvencSessionConfig) -> Result<Box<dyn VideoEncoderBackend>, EncoderError> + Send + 'static
{
    move |config: NvencSessionConfig| {
        let label = format!("{:?}/{:?}", config.codec, config.chroma);
        {
            let mut pool = pool.lock().unwrap();
            let in_use = pool.in_use;
            pool.log.push(format!("create:{label}:in_use={in_use}"));
        }
        events
            .lock()
            .unwrap()
            .push(EncoderEvent::Create(config.codec, config.chroma));
        let sessions_required = if config.dual_nv12_mode { 2 } else { 1 };
        Ok(Box::new(CapacityBackend {
            config,
            label,
            sessions_required,
            sessions_held: 0,
            fail_first_encode,
            forced: false,
            frame_counter: 0,
            last_emitted_frame_id: 0,
            pool: pool.clone(),
            events: events.clone(),
        }) as Box<dyn VideoEncoderBackend>)
    }
}

#[test]
fn e10_failed_dual_partial_session_is_released_before_single_stream_successor() {
    let host = GpuCapabilityProfile::rtx_5070_ti();
    let client = ClientCodecCaps {
        supports_dual_nv12_shader: true,
        supports_420: Some(Chroma420Caps {
            h264: false,
            hevc: true,
            av1: false,
        }),
        ..ClientCodecCaps::default()
    };
    let config = NvencSessionConfig::negotiate(
        &host,
        &client,
        EncodeQualityMode::VisualLossless444,
        1920,
        1080,
        60,
        40_000,
    );
    assert_eq!(config.codec, VideoCodec::Hevc);
    assert_eq!(config.chroma, ChromaFormat::Yuv444DualNv12);
    assert!(config.dual_nv12_mode);
    assert!(!config.allow_h264_fallback);
    assert_eq!(config.negotiated_420_chain, vec![VideoCodec::Hevc]);

    let pool = FakeSessionPool::new(1);
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut encoder = create_best_encoder_with_factory(
        config,
        false,
        capacity_factory(pool.clone(), events.clone(), false),
    )
    .expect("the initial dual-NV12 backend is created lazily");

    // The dual-NV12 backend opens slot 0, is denied slot 1 (capacity 1) and fails its first
    // frame while still holding slot 0. The wrapper must destroy it before creating the
    // single-stream HEVC 4:2:0 successor, which then opens the only slot and produces the frame.
    let first = encoder
        .encode_frame(&test_frame(), false)
        .expect("the single-stream successor produces the first frame after the release");
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].substream_id, 0);
    assert_eq!(first[0].frame_id, 1);
    assert!(first[0].is_keyframe);
    assert_eq!(encoder.last_frame_id(), 1);
    assert_eq!(encoder.config().codec, VideoCodec::Hevc);
    assert_eq!(encoder.config().chroma, ChromaFormat::Yuv420);
    assert!(!encoder.config().dual_nv12_mode);
    let announced = encoder
        .take_fallback_config()
        .expect("the single-stream successor must be announced");
    assert_eq!(announced.codec, VideoCodec::Hevc);
    assert_eq!(announced.chroma, ChromaFormat::Yuv420);
    assert_eq!(
        announced.requested_quality_mode,
        EncodeQualityMode::VisualLossless444
    );
    assert!(announced.degradation_reason.is_some());
    assert!(encoder.take_fallback_config().is_none());

    let expected_log = vec![
        "create:Hevc/Yuv444DualNv12:in_use=0",
        "open:Hevc/Yuv444DualNv12:slot0",
        "open-denied:Hevc/Yuv444DualNv12:slot1:in_use=1",
        "drop:Hevc/Yuv444DualNv12:released=1",
        "create:Hevc/Yuv420:in_use=0",
        "open:Hevc/Yuv420:slot0",
    ]
    .into_iter()
    .map(String::from)
    .collect::<Vec<_>>();
    {
        let pool = pool.lock().unwrap();
        assert_eq!(
            pool.log, expected_log,
            "the partially initialized dual-NV12 backend must be dropped before the successor is created"
        );
        assert_eq!(
            pool.in_use, 1,
            "only the adopted single-stream successor holds its session"
        );
    }

    let second = encoder
        .encode_frame(&test_frame(), false)
        .expect("subsequent frames stay on the adopted single-stream backend");
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].frame_id, 2);
    assert!(!second[0].is_keyframe);
    assert_eq!(encoder.last_frame_id(), 2);
    {
        let pool = pool.lock().unwrap();
        assert_eq!(
            pool.log, expected_log,
            "later frames open no additional sessions"
        );
        assert_eq!(pool.in_use, 1);
    }

    assert_eq!(
        *events.lock().unwrap(),
        vec![
            EncoderEvent::Create(VideoCodec::Hevc, ChromaFormat::Yuv444DualNv12),
            EncoderEvent::Encode {
                codec: VideoCodec::Hevc,
                force_idr: false,
            },
            EncoderEvent::Create(VideoCodec::Hevc, ChromaFormat::Yuv420),
            EncoderEvent::ForceKeyframe(VideoCodec::Hevc),
            EncoderEvent::Encode {
                codec: VideoCodec::Hevc,
                force_idr: true,
            },
            EncoderEvent::Encode {
                codec: VideoCodec::Hevc,
                force_idr: false,
            },
        ]
    );

    drop(encoder);
    let pool = pool.lock().unwrap();
    assert_eq!(
        pool.in_use, 0,
        "dropping the track releases the successor session"
    );
    assert_eq!(pool.log.len(), expected_log.len() + 1);
    assert_eq!(
        pool.log.last().map(String::as_str),
        Some("drop:Hevc/Yuv420:released=1")
    );
}

#[test]
fn e10_terminal_fallback_chain_releases_every_failed_backend_session() {
    let host = GpuCapabilityProfile::rtx_5070_ti();
    let all_420 = ClientCodecCaps {
        supports_420: Some(Chroma420Caps {
            h264: true,
            hevc: true,
            av1: true,
        }),
        ..ClientCodecCaps::default()
    };
    let config = NvencSessionConfig::negotiate(
        &host,
        &all_420,
        EncodeQualityMode::AdaptiveWan,
        1920,
        1080,
        60,
        40_000,
    );
    assert_eq!(config.codec, VideoCodec::Av1);
    assert_eq!(config.chroma, ChromaFormat::Yuv420);
    assert_eq!(
        config.negotiated_420_chain,
        vec![VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264]
    );

    let pool = FakeSessionPool::new(1);
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut encoder = create_best_encoder_with_factory(
        config,
        false,
        capacity_factory(pool.clone(), events.clone(), true),
    )
    .expect("the initial AV1 backend is created lazily");
    assert_eq!(
        pool.lock()
            .unwrap()
            .log
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["create:Av1/Yuv420:in_use=0"],
        "creating the initial backend opens no driver sessions yet"
    );

    let err = encoder
        .encode_frame(&test_frame(), false)
        .expect_err("every confirmed candidate fails its first frame");
    assert!(matches!(err, EncoderError::TerminalEncoder { .. }));
    assert!(err.is_terminal());
    assert_eq!(encoder.config().codec, VideoCodec::H264);
    assert_eq!(encoder.config().chroma, ChromaFormat::Yuv420);
    assert_eq!(encoder.last_frame_id(), 0);
    assert!(encoder.take_fallback_config().is_none());

    let expected_log = vec![
        "create:Av1/Yuv420:in_use=0",
        "open:Av1/Yuv420:slot0",
        "drop:Av1/Yuv420:released=1",
        "create:Hevc/Yuv420:in_use=0",
        "open:Hevc/Yuv420:slot0",
        "drop:Hevc/Yuv420:released=1",
        "create:H264/Yuv420:in_use=0",
        "open:H264/Yuv420:slot0",
        "drop:H264/Yuv420:released=1",
    ]
    .into_iter()
    .map(String::from)
    .collect::<Vec<_>>();
    {
        let pool = pool.lock().unwrap();
        assert_eq!(
            pool.log, expected_log,
            "each failed candidate must drop its session before the next candidate is created"
        );
        assert_eq!(
            pool.in_use, 0,
            "the terminal wrapper must not keep any backend session alive"
        );
    }

    let event_count = events.lock().unwrap().len();
    let second = encoder
        .encode_frame(&test_frame(), false)
        .expect_err("a terminal track remains terminal");
    assert!(second.is_terminal());
    let reconfigure = encoder
        .reconfigure(h264_420_config())
        .expect_err("terminal tracks reject rebuild-oriented reconfiguration");
    assert!(reconfigure.is_terminal());
    assert_eq!(
        events.lock().unwrap().len(),
        event_count,
        "terminal calls must not reach any backend"
    );
    {
        let pool = pool.lock().unwrap();
        assert_eq!(pool.log, expected_log);
        assert_eq!(pool.in_use, 0);
    }

    assert_eq!(
        *events.lock().unwrap(),
        vec![
            EncoderEvent::Create(VideoCodec::Av1, ChromaFormat::Yuv420),
            EncoderEvent::Encode {
                codec: VideoCodec::Av1,
                force_idr: false,
            },
            EncoderEvent::Create(VideoCodec::Hevc, ChromaFormat::Yuv420),
            EncoderEvent::ForceKeyframe(VideoCodec::Hevc),
            EncoderEvent::Encode {
                codec: VideoCodec::Hevc,
                force_idr: true,
            },
            EncoderEvent::Create(VideoCodec::H264, ChromaFormat::Yuv420),
            EncoderEvent::ForceKeyframe(VideoCodec::H264),
            EncoderEvent::Encode {
                codec: VideoCodec::H264,
                force_idr: true,
            },
        ]
    );

    drop(encoder);
    let pool = pool.lock().unwrap();
    assert_eq!(pool.in_use, 0);
    assert_eq!(
        pool.log, expected_log,
        "dropping the terminal wrapper must not release any session twice"
    );
}
