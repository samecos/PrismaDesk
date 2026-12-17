//! F06 regression tests for production video encoder backend selection.

use super::*;
use prismadesk_proto::EncodeQualityMode;

fn test_config() -> NvencSessionConfig {
    NvencSessionConfig::negotiate(
        &GpuCapabilityProfile::rtx_5070_ti(),
        &ClientCodecCaps::default(),
        EncodeQualityMode::VisualLossless444,
        640,
        360,
        60,
        20_000,
    )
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

#[test]
fn production_encoder_factory_never_returns_the_synthetic_test_encoder() {
    let encoder = create_best_encoder(test_config(), std::ptr::null_mut());
    assert!(!encoder.is_hardware());
    assert_ne!(
        encoder.backend_name(),
        "synthetic",
        "production backend selection must not fabricate a synthetic test encoder"
    );
}

#[test]
fn production_checked_factory_reports_missing_device_as_an_error() {
    let err = create_best_encoder_checked(test_config(), std::ptr::null_mut(), false)
        .err()
        .expect("production selection must fail without a D3D11 device");
    let message = err.to_string();
    assert!(
        message.contains("NVENC") || message.contains("D3D11"),
        "unexpected encoder error: {message}"
    );
}

#[test]
fn explicit_test_mode_can_still_select_the_synthetic_encoder() {
    let encoder = create_best_encoder_checked(test_config(), std::ptr::null_mut(), true)
        .expect("explicit test mode may use the synthetic encoder");
    assert!(!encoder.is_hardware());
    assert_eq!(encoder.backend_name(), "synthetic");
}

#[test]
fn production_placeholder_encoder_returns_errors_instead_of_synthetic_payloads() {
    let mut encoder = create_best_encoder(test_config(), std::ptr::null_mut());
    assert!(!encoder.is_hardware());
    assert_eq!(encoder.backend_name(), "unavailable");
    assert!(encoder.encode_frame(&test_frame(), false).is_err());
    assert!(encoder.reconfigure(test_config()).is_err());
    assert!(matches!(
        encoder.invalidate_reference_frames(1, 0),
        Ok(false)
    ));
}
