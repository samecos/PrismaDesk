//! F06 regression tests for production track backend selection and reconfiguration.

use super::*;
use crate::capture_dxgi_wgc::CapturedFrame;
use crate::encode_nvenc::ReferenceInvalidationRecord;

struct FailingReconfigureEncoder {
    config: NvencSessionConfig,
}

impl VideoEncoderBackend for FailingReconfigureEncoder {
    fn config(&self) -> &NvencSessionConfig {
        &self.config
    }

    fn reconfigure(&mut self, _config: NvencSessionConfig) -> Result<(), EncoderError> {
        Err(EncoderError::InvalidConfig(
            "simulated reconfigure failure".into(),
        ))
    }

    fn encode_frame(
        &mut self,
        _frame: &CapturedFrame,
        _force_idr: bool,
    ) -> Result<Vec<EncodedFrameOutput>, EncoderError> {
        Err(EncoderError::InvalidConfig(
            "simulated encoder unavailable".into(),
        ))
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

#[test]
fn production_engine_without_driver_rejects_synthetic_track() {
    let mut engine = HostSessionEngine::new_synthetic_rtx5070ti(HostConfig::default(), 640, 360)
        .expect("test-mode engine");
    assert_eq!(engine.track_ids(), vec![1]);
    engine.tracks.clear();
    // Simulate the production path where a capture device exists but the NVENC driver is missing.
    engine.d3d11_device = Some(std::ptr::null_mut());
    let actions = engine.ensure_tracks();
    assert!(
        engine.tracks.is_empty(),
        "production must not create a synthetic video track: {:?}",
        engine.track_ids()
    );
    assert!(
        actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            }) if reason.contains("encoder") || reason.contains("NVENC")
        )),
        "client must receive a concrete encoder failure, got {actions:?}"
    );
    assert!(
        actions
            .iter()
            .any(|action| matches!(action, SessionOutboundAction::CloseSession))
    );
}

#[test]
fn explicit_test_mode_engine_still_creates_synthetic_track() {
    let engine = HostSessionEngine::new_synthetic_rtx5070ti(HostConfig::default(), 640, 360)
        .expect("test-mode engine");
    assert_eq!(engine.track_ids(), vec![1]);
    assert!(!engine.all_tracks_hardware());
}

#[test]
fn track_resize_reconfigure_failure_is_reported_and_closes_session() {
    let mut engine = HostSessionEngine::new_synthetic_rtx5070ti(HostConfig::default(), 640, 360)
        .expect("test-mode engine");
    let track_id = engine.track_ids()[0];
    let cfg = engine
        .track_encoder(track_id)
        .expect("initial track")
        .config()
        .clone();
    engine.tracks.get_mut(&track_id).expect("track").encoder =
        Box::new(FailingReconfigureEncoder { config: cfg });
    let mut topology = engine.virtual_display.topology().clone();
    topology.displays[0].width = 800;
    topology.displays[0].height = 600;
    engine.virtual_display.commit_display_topology(topology);
    let actions = engine.ensure_tracks();
    assert!(
        actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            }) if reason.contains("simulated reconfigure failure")
        )),
        "reconfigure failure must reach the client, got {actions:?}"
    );
    assert!(
        actions
            .iter()
            .any(|action| matches!(action, SessionOutboundAction::CloseSession))
    );
}
