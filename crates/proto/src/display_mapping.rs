//! Display-topology reconciliation messages for mapping client displays onto a host.
//!
//! A controller that sees the [`DISPLAY_RECONCILE_CAPABILITY_SUFFIX`] capability on
//! `AuthResult.host_gpu_name` may send `VirtualDisplayCommand::ReconcileClientDisplays` with one
//! [`ClientMonitorSpec`] per client screen. The host reports per-display outcomes in
//! [`DisplayMappingReport`]; older hosts without the capability continue to receive the legacy
//! `MatchClientDisplays` command. These types are serialized with bincode inside control messages,
//! so field order and enum variant order are part of the wire contract.

use serde::{Deserialize, Serialize};

use crate::HostPlatform;
use crate::video::DisplayDescriptor;

/// Capability suffix carried by the existing `AuthResult.host_gpu_name` field.
///
/// Older hosts omit it, so a new client can fall back to `MatchClientDisplays` without sending an
/// unknown enum variant. The exact suffix is `" + DisplayReconcileV1"`.
pub const DISPLAY_RECONCILE_CAPABILITY_SUFFIX: &str = " + DisplayReconcileV1";

/// Capability token advertising display reconciliation support.
///
/// This is the trailing token of [`DISPLAY_RECONCILE_CAPABILITY_SUFFIX`] and is matched exactly
/// by [`host_supports_display_reconciliation`].
pub const DISPLAY_RECONCILE_CAPABILITY_TOKEN: &str = "DisplayReconcileV1";

/// Capability marker appended to `AuthResult.host_gpu_name` by hosts that accept
/// `VideoFeedback::ClientCodecCapabilitiesV2`.
pub const CLIENT_CODEC_CAPS_V2_MARKER: &str = ";caps=420v2";

/// Capability marker appended to `AuthResult.host_gpu_name` by hosts that accept
/// `VideoFeedback::StreamControl`.
pub const STREAM_CONTROL_V1_MARKER: &str = ";caps=streamctrlv1";

/// Capability marker appended to `AuthResult.host_gpu_name` by hosts that accept
/// `ControlMessage::PasteText` and reply with `ControlMessage::PasteResult`.
pub const CLIPBOARD_PASTE_V1_MARKER: &str = ";caps=clipboardpastev1";

/// Capability marker advertising a Windows host platform explicitly.
pub const HOST_OS_WINDOWS_MARKER: &str = ";caps=os-windows";

/// Capability marker advertising a macOS host platform explicitly.
pub const HOST_OS_MACOS_MARKER: &str = ";caps=os-macos";

/// Capability marker advertising a Linux host platform explicitly.
pub const HOST_OS_LINUX_MARKER: &str = ";caps=os-linux";

/// Appends [`DISPLAY_RECONCILE_CAPABILITY_SUFFIX`] to `gpu_name` to advertise reconciliation
/// support.
///
/// Returns a newly allocated capability-tagged string suitable for `AuthResult.host_gpu_name`.
pub fn with_display_reconcile_capability(gpu_name: &str) -> String {
    format!("{gpu_name}{DISPLAY_RECONCILE_CAPABILITY_SUFFIX}")
}

/// Builds the capability-tagged `AuthResult.host_gpu_name` value.
///
/// Capability markers come first while [`DISPLAY_RECONCILE_CAPABILITY_SUFFIX`] stays at the very
/// end for older clients that detect it with `ends_with`. With `display_reconciliation` disabled
/// the result is `"{gpu_name};caps=420v2;caps=streamctrlv1"`.
pub fn with_host_capabilities(gpu_name: &str, display_reconciliation: bool) -> String {
    let mut tagged = format!("{gpu_name}{CLIENT_CODEC_CAPS_V2_MARKER}{STREAM_CONTROL_V1_MARKER}");
    if display_reconciliation {
        tagged.push_str(DISPLAY_RECONCILE_CAPABILITY_SUFFIX);
    }
    tagged
}

/// Builds the extended capability-tagged `AuthResult.host_gpu_name` value including optional
/// `clipboardpastev1` and explicit host platform markers.
///
/// Keeps [`DISPLAY_RECONCILE_CAPABILITY_SUFFIX`] at the very end for compatibility with legacy
/// clients that check it with `ends_with`.
pub fn with_host_capabilities_ext(
    gpu_name: &str,
    display_reconciliation: bool,
    clipboard_paste_v1: bool,
    platform: Option<HostPlatform>,
) -> String {
    let mut tagged = format!("{gpu_name}{CLIENT_CODEC_CAPS_V2_MARKER}{STREAM_CONTROL_V1_MARKER}");
    if clipboard_paste_v1 {
        tagged.push_str(CLIPBOARD_PASTE_V1_MARKER);
    }
    if let Some(os) = platform {
        match os {
            HostPlatform::Windows => tagged.push_str(HOST_OS_WINDOWS_MARKER),
            HostPlatform::MacOs => tagged.push_str(HOST_OS_MACOS_MARKER),
            HostPlatform::Linux => tagged.push_str(HOST_OS_LINUX_MARKER),
        }
    }
    if display_reconciliation {
        tagged.push_str(DISPLAY_RECONCILE_CAPABILITY_SUFFIX);
    }
    tagged
}

/// Splits `host_gpu_name` into non-empty capability tokens separated by `;` or whitespace.
pub fn host_capability_tokens(host_gpu_name: &str) -> impl Iterator<Item = &str> {
    host_gpu_name
        .split(|c: char| c == ';' || c.is_whitespace())
        .filter(|token| !token.is_empty())
}

/// Returns whether `host_gpu_name` carries the exact [`DISPLAY_RECONCILE_CAPABILITY_TOKEN`].
pub fn host_supports_display_reconciliation(host_gpu_name: &str) -> bool {
    host_capability_tokens(host_gpu_name).any(|token| token == DISPLAY_RECONCILE_CAPABILITY_TOKEN)
}

/// Returns whether `host_gpu_name` carries the exact `caps=420v2` capability token.
pub fn host_supports_client_codec_caps_v2(host_gpu_name: &str) -> bool {
    let Some(token) = CLIENT_CODEC_CAPS_V2_MARKER.strip_prefix(';') else {
        return false;
    };
    host_capability_tokens(host_gpu_name).any(|candidate| candidate == token)
}

/// Returns whether `host_gpu_name` carries the exact `caps=streamctrlv1` capability token.
pub fn host_supports_stream_control_v1(host_gpu_name: &str) -> bool {
    let Some(token) = STREAM_CONTROL_V1_MARKER.strip_prefix(';') else {
        return false;
    };
    host_capability_tokens(host_gpu_name).any(|candidate| candidate == token)
}

/// Returns whether `host_gpu_name` carries the exact `caps=clipboardpastev1` capability token.
pub fn host_supports_clipboard_paste_v1(host_gpu_name: &str) -> bool {
    let Some(token) = CLIPBOARD_PASTE_V1_MARKER.strip_prefix(';') else {
        return false;
    };
    host_capability_tokens(host_gpu_name).any(|candidate| candidate == token)
}

/// Returns the explicitly advertised host platform from `host_gpu_name`, if any.
///
/// Never infers a platform from GPU adapter names or device labels.
pub fn host_declared_platform(host_gpu_name: &str) -> Option<HostPlatform> {
    let win_tok = HOST_OS_WINDOWS_MARKER.strip_prefix(';')?;
    let mac_tok = HOST_OS_MACOS_MARKER.strip_prefix(';')?;
    let linux_tok = HOST_OS_LINUX_MARKER.strip_prefix(';')?;
    for token in host_capability_tokens(host_gpu_name) {
        if token == win_tok {
            return Some(HostPlatform::Windows);
        }
        if token == mac_tok {
            return Some(HostPlatform::MacOs);
        }
        if token == linux_tok {
            return Some(HostPlatform::Linux);
        }
    }
    None
}

/// One client's requested member of the complete target display topology.
///
/// Coordinates are signed virtual-desktop coordinates, so negative origins are valid.
/// Each client monitor has its own mode and DPI scale. The client's monitor count and
/// layout can differ from the host's physical outputs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientMonitorSpec {
    /// Client display index identifying this requested monitor.
    pub display_index: u32,
    /// Horizontal desktop position in signed virtual-desktop coordinates.
    pub desktop_x: i32,
    /// Vertical desktop position in signed virtual-desktop coordinates.
    pub desktop_y: i32,
    /// Requested display width in pixels.
    pub width: u32,
    /// Requested display height in pixels.
    pub height: u32,
    /// Requested refresh rate in hertz.
    pub refresh_hz: u16,
    /// Requested DPI scaling percentage (100 = 100%).
    pub dpi_scale_percent: u16,
    /// Whether this display should be the primary display.
    pub is_primary: bool,
}

/// Per-monitor outcome of applying a requested display topology.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DisplayMappingStatus {
    /// The requested position and complete display mode were applied.
    Exact,
    /// A display was mapped, but the applied position or mode differs from the request.
    Degraded,
    /// No requested mapping could be applied for this display.
    Failed,
}

/// Reconciliation outcome for one requested monitor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayMappingEntry {
    /// Client display index this outcome corresponds to.
    pub display_index: u32,
    /// The original requested specification.
    pub requested: ClientMonitorSpec,
    /// The actual host descriptor when available; normally `None` for a failed mapping.
    pub applied: Option<DisplayDescriptor>,
    /// Per-display mapping status.
    pub status: DisplayMappingStatus,
    /// Human-readable capability, driver, or platform diagnostic for this display.
    pub detail: String,
}

/// Host result for one complete ReconcileClientDisplays request.
///
/// Each requested monitor gets an Exact, Degraded, or Failed outcome. The applied
/// descriptor and diagnostic reflect the host's actual output and driver capabilities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayMappingReport {
    /// Request identifier echoed from the `ReconcileClientDisplays` command.
    pub request_id: u64,
    /// Per-monitor reconciliation outcomes, one per requested display.
    pub entries: Vec<DisplayMappingEntry>,
}

impl DisplayMappingReport {
    /// Builds a failure reply when reconciliation cannot be executed at all.
    ///
    /// Every requested monitor is returned with status [`DisplayMappingStatus::Failed`], no applied
    /// descriptor, and the same `detail`. Keeping the request ID lets the controller distinguish an
    /// execution failure from a lost response.
    pub fn failed(
        request_id: u64,
        requested: &[ClientMonitorSpec],
        detail: impl Into<String>,
    ) -> Self {
        let detail = detail.into();
        Self {
            request_id,
            entries: requested
                .iter()
                .map(|requested| DisplayMappingEntry {
                    display_index: requested.display_index,
                    requested: requested.clone(),
                    applied: None,
                    status: DisplayMappingStatus::Failed,
                    detail: detail.clone(),
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde::{Serialize, de::DeserializeOwned};

    use super::*;
    use crate::{
        ClientDisplaySpec, ControlMessage, VirtualDisplayCommand, decode_bincode, encode_bincode,
    };
    use std::fmt::Debug;

    /// Bincode baseline for `VirtualDisplayCommand::MatchClientDisplays` with two displays.
    ///
    /// The leading `5` is the variant discriminant; the test guards the legacy encoding against
    /// variant reordering or field-layout changes.
    const LEGACY_MATCH_CLIENT_DISPLAYS_BINCODE: &[u8] = &[
        5, 2, 0, 251, 128, 7, 251, 56, 4, 60, 100, 1, 251, 0, 15, 251, 112, 8, 144, 150, 1,
    ];

    fn sample_monitors(count: usize) -> Vec<ClientMonitorSpec> {
        (0..count)
            .map(|index| {
                let index_u32 = index as u32;
                ClientMonitorSpec {
                    display_index: index_u32,
                    desktop_x: index as i32 * 1920 - 5760,
                    desktop_y: if index % 2 == 0 {
                        -(240 + index as i32)
                    } else {
                        (index * 1080) as i32
                    },
                    width: 1280 + index_u32 * 521,
                    height: if index % 2 == 0 {
                        720 + index_u32 * 317
                    } else {
                        2160 + index_u32 * 113
                    },
                    refresh_hz: [60, 75, 90, 120, 144, 165, 240][index % 7],
                    dpi_scale_percent: [100, 125, 150, 175, 200, 225, 250][index % 7],
                    is_primary: index == 0,
                }
            })
            .collect()
    }

    fn applied_display(requested: &ClientMonitorSpec, degraded: bool) -> DisplayDescriptor {
        DisplayDescriptor {
            display_id: 9000 + requested.display_index,
            name: format!("PrismaDesk IDD {}", requested.display_index),
            gpu_adapter_name: "PrismaDesk test adapter".to_owned(),
            is_primary: requested.is_primary,
            is_virtual_idd: true,
            is_seamless_sandbox: false,
            desktop_x: requested.desktop_x + if degraded { 17 } else { 0 },
            desktop_y: requested.desktop_y,
            width: requested.width - if degraded { 32 } else { 0 },
            height: requested.height,
            refresh_hz: requested.refresh_hz - if degraded { 1 } else { 0 },
            dpi_scale_percent: requested.dpi_scale_percent,
            hdr_enabled: requested.width > 3840,
        }
    }

    fn sample_report(
        request_id: u64,
        displays: &[ClientMonitorSpec],
        status_offset: usize,
    ) -> DisplayMappingReport {
        let statuses = [
            DisplayMappingStatus::Exact,
            DisplayMappingStatus::Degraded,
            DisplayMappingStatus::Failed,
        ];
        DisplayMappingReport {
            request_id,
            entries: displays
                .iter()
                .enumerate()
                .map(|(index, requested)| {
                    let status = statuses[(index + status_offset) % statuses.len()];
                    let (applied, detail) = match status {
                        DisplayMappingStatus::Exact => (
                            Some(applied_display(requested, false)),
                            "requested position and mode applied".to_owned(),
                        ),
                        DisplayMappingStatus::Degraded => (
                            Some(applied_display(requested, true)),
                            "closest supported position and mode applied".to_owned(),
                        ),
                        DisplayMappingStatus::Failed => (
                            None,
                            "display driver rejected the requested mode".to_owned(),
                        ),
                    };
                    DisplayMappingEntry {
                        display_index: requested.display_index,
                        requested: requested.clone(),
                        applied,
                        status,
                        detail,
                    }
                })
                .collect(),
        }
    }

    fn assert_json_roundtrip<T>(value: &T)
    where
        T: Serialize + DeserializeOwned + PartialEq + Debug,
    {
        let json = serde_json::to_string(value).expect("encode JSON");
        let decoded: T = serde_json::from_str(&json).expect("decode JSON");
        assert_eq!(&decoded, value);
    }

    fn assert_bincode_roundtrip<T>(value: &T)
    where
        T: Serialize + DeserializeOwned + PartialEq + Debug,
    {
        let encoded = encode_bincode(value).expect("encode bincode");
        let decoded: T = decode_bincode(&encoded).expect("decode bincode");
        assert_eq!(&decoded, value);
    }

    #[test]
    fn reconcile_roundtrips_json_and_bincode_for_1_3_7_12_heterogeneous_screens() {
        for count in [1_usize, 3, 7, 12] {
            let displays = sample_monitors(count);
            assert!(displays.iter().any(|display| display.desktop_x < 0));
            assert!(displays.iter().any(|display| display.desktop_y < 0));
            if count == 12 {
                assert!(displays.iter().any(|display| display.width > 3840));
            }

            let command = VirtualDisplayCommand::ReconcileClientDisplays {
                request_id: 0x9000_0000 + count as u64,
                displays,
                restore_on_disconnect: count % 2 == 1,
            };
            assert_json_roundtrip(&command);
            assert_bincode_roundtrip(&command);

            let control = ControlMessage::VirtualDisplay(command);
            assert!(control.is_client_to_host_only());
            assert!(!control.is_host_to_client_allowed());
            assert!(control.requires_authenticated_session());
        }
    }

    #[test]
    fn mapping_report_roundtrips_json_and_bincode_with_per_display_outcomes() {
        for count in [1_usize, 3, 7, 12] {
            let displays = sample_monitors(count);
            for status_offset in 0..3 {
                let report = sample_report(
                    0xA000_0000 + (count * 10 + status_offset) as u64,
                    &displays,
                    status_offset,
                );
                if count == 1 {
                    assert_eq!(
                        report.entries[0].status,
                        [
                            DisplayMappingStatus::Exact,
                            DisplayMappingStatus::Degraded,
                            DisplayMappingStatus::Failed,
                        ][status_offset]
                    );
                }

                let message = ControlMessage::DisplayMappingReport(report);
                assert_json_roundtrip(&message);
                assert_bincode_roundtrip(&message);
                assert!(message.is_host_to_client_allowed());
                assert!(!message.is_client_to_host_only());
                assert!(message.requires_authenticated_session());
            }
        }
    }

    #[test]
    fn failed_report_preserves_request_and_every_requested_monitor() {
        let requested = sample_monitors(7);
        let report = DisplayMappingReport::failed(77, &requested, "driver unavailable");
        assert_eq!(report.request_id, 77);
        assert_eq!(report.entries.len(), 7);
        assert!(
            report
                .entries
                .iter()
                .all(|entry| entry.status == DisplayMappingStatus::Failed
                    && entry.applied.is_none()
                    && entry.detail == "driver unavailable")
        );
        assert_bincode_roundtrip(&ControlMessage::DisplayMappingReport(report));
    }

    #[test]
    fn legacy_match_client_displays_bincode_layout_is_unchanged() {
        let legacy = VirtualDisplayCommand::MatchClientDisplays {
            specs: vec![
                ClientDisplaySpec {
                    display_index: 0,
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                    dpi_scale_percent: 100,
                },
                ClientDisplaySpec {
                    display_index: 1,
                    width: 3840,
                    height: 2160,
                    refresh_hz: 144,
                    dpi_scale_percent: 150,
                },
            ],
            restore_on_disconnect: true,
        };

        assert_eq!(
            encode_bincode(&legacy)
                .expect("encode legacy command")
                .as_ref(),
            LEGACY_MATCH_CLIENT_DISPLAYS_BINCODE
        );
        let decoded: VirtualDisplayCommand = decode_bincode(LEGACY_MATCH_CLIENT_DISPLAYS_BINCODE)
            .expect("decode legacy byte baseline");
        assert_eq!(decoded, legacy);
    }

    #[test]
    fn host_capability_markers_roundtrip_through_shared_parser() {
        assert!(DISPLAY_RECONCILE_CAPABILITY_SUFFIX.ends_with(DISPLAY_RECONCILE_CAPABILITY_TOKEN));
        assert!(
            host_capability_tokens(DISPLAY_RECONCILE_CAPABILITY_SUFFIX)
                .any(|token| token == DISPLAY_RECONCILE_CAPABILITY_TOKEN)
        );

        let gpu = "NVIDIA GeForce RTX 4090";
        let full = with_host_capabilities(gpu, true);
        assert_eq!(
            full,
            format!("{gpu};caps=420v2;caps=streamctrlv1 + DisplayReconcileV1")
        );
        assert!(full.ends_with(DISPLAY_RECONCILE_CAPABILITY_SUFFIX));
        assert!(host_supports_display_reconciliation(&full));
        assert!(host_supports_client_codec_caps_v2(&full));
        assert!(host_supports_stream_control_v1(&full));

        // Marker in the opposite order is still recognized by both parsers.
        let marker_after_suffix =
            format!("{gpu} + DisplayReconcileV1;caps=420v2;caps=streamctrlv1");
        assert!(host_supports_display_reconciliation(&marker_after_suffix));
        assert!(host_supports_client_codec_caps_v2(&marker_after_suffix));
        assert!(host_supports_stream_control_v1(&marker_after_suffix));

        // Without display reconciliation only the V2 and StreamControl markers are advertised.
        let v2_only = with_host_capabilities(gpu, false);
        assert_eq!(v2_only, format!("{gpu};caps=420v2;caps=streamctrlv1"));
        assert!(!host_supports_display_reconciliation(&v2_only));
        assert!(host_supports_client_codec_caps_v2(&v2_only));
        assert!(host_supports_stream_control_v1(&v2_only));

        // Legacy reconciliation-only hosts remain recognized.
        let legacy = with_display_reconcile_capability(gpu);
        assert_eq!(legacy, format!("{gpu} + DisplayReconcileV1"));
        assert!(host_supports_display_reconciliation(&legacy));
        assert!(!host_supports_client_codec_caps_v2(&legacy));
        assert!(!host_supports_stream_control_v1(&legacy));

        // Plain GPU names advertise no capability.
        assert!(!host_supports_display_reconciliation(gpu));
        assert!(!host_supports_client_codec_caps_v2(gpu));
        assert!(!host_supports_stream_control_v1(gpu));
        assert!(!host_supports_display_reconciliation(""));
        assert!(!host_supports_client_codec_caps_v2(""));
        assert!(!host_supports_stream_control_v1(""));
    }

    #[test]
    fn host_capability_parser_rejects_partial_and_embedded_tokens() {
        let gpu = "NVIDIA GeForce RTX 4090";
        for capability in [
            "caps=420v20",
            "caps=420v2-beta",
            "420v2",
            "notcaps=420v2",
            "caps=420v20;caps=420v2-beta",
        ] {
            let tagged = format!("{gpu};{capability}");
            assert!(
                !host_supports_client_codec_caps_v2(&tagged),
                "unexpected V2 match: {tagged}"
            );
        }
        for capability in [
            "NotDisplayReconcileV1",
            "DisplayReconcileV10",
            "DisplayReconcileV1x",
        ] {
            let tagged = format!("{gpu};{capability}");
            assert!(
                !host_supports_display_reconciliation(&tagged),
                "unexpected reconciliation match: {tagged}"
            );
        }
        assert!(!host_supports_display_reconciliation(
            "NVIDIA NotDisplayReconcileV1"
        ));
        assert!(!host_supports_display_reconciliation(
            "NVIDIA DisplayReconcileV10"
        ));
        for capability in [
            "caps=streamctrlv10",
            "caps=streamctrlv1-beta",
            "streamctrlv1",
            "notcaps=streamctrlv1",
        ] {
            let tagged = format!("{gpu};{capability}");
            assert!(
                !host_supports_stream_control_v1(&tagged),
                "unexpected streamctrl match: {tagged}"
            );
        }
        assert!(!host_supports_client_codec_caps_v2(
            "NVIDIA GeForce RTX 4090 420v2"
        ));
    }

    #[test]
    fn host_capability_parser_handles_spaces_and_semicolons_in_gpu_names() {
        for gpu in [
            "NVIDIA GeForce RTX 4090",
            "AMD Radeon RX 7900 XTX",
            "Intel(R) UHD Graphics; Secondary Adapter",
            "GPU; with; semicolons",
        ] {
            let full = with_host_capabilities(gpu, true);
            assert!(full.starts_with(gpu));
            assert!(full.ends_with(DISPLAY_RECONCILE_CAPABILITY_SUFFIX));
            assert!(host_supports_display_reconciliation(&full), "{gpu}");
            assert!(host_supports_client_codec_caps_v2(&full), "{gpu}");

            let v2_only = with_host_capabilities(gpu, false);
            assert!(v2_only.starts_with(gpu));
            assert!(!host_supports_display_reconciliation(&v2_only), "{gpu}");
            assert!(host_supports_client_codec_caps_v2(&v2_only), "{gpu}");
        }

        let tokens: Vec<&str> =
            host_capability_tokens("  ;NVIDIA  GeForce;\tcaps=420v2; ").collect();
        assert_eq!(tokens, vec!["NVIDIA", "GeForce", "caps=420v2"]);
        assert_eq!(host_capability_tokens(";;  ").count(), 0);
    }

    #[test]
    fn extended_capabilities_advertise_clipboard_paste_and_platform_with_legacy_suffix_last() {
        let gpu = "NVIDIA GeForce RTX 4090";
        let full = with_host_capabilities_ext(gpu, true, true, Some(HostPlatform::Windows));
        assert_eq!(
            full,
            format!(
                "{gpu}{CLIENT_CODEC_CAPS_V2_MARKER}{STREAM_CONTROL_V1_MARKER}{CLIPBOARD_PASTE_V1_MARKER}{HOST_OS_WINDOWS_MARKER}{DISPLAY_RECONCILE_CAPABILITY_SUFFIX}"
            )
        );
        assert!(full.ends_with(DISPLAY_RECONCILE_CAPABILITY_SUFFIX));
        assert!(host_supports_client_codec_caps_v2(&full));
        assert!(host_supports_stream_control_v1(&full));
        assert!(host_supports_display_reconciliation(&full));
        assert!(host_supports_clipboard_paste_v1(&full));
        assert_eq!(host_declared_platform(&full), Some(HostPlatform::Windows));

        let mac = with_host_capabilities_ext("Apple M4", false, false, Some(HostPlatform::MacOs));
        assert!(!host_supports_clipboard_paste_v1(&mac));
        assert_eq!(host_declared_platform(&mac), Some(HostPlatform::MacOs));

        // Legacy names or spoofed substrings must never match.
        for bad in [
            "Windows RTX 4090",
            "GPU;caps=clipboardpastev10",
            "GPU;notcaps=clipboardpastev1",
            "GPU;caps=clipboardpastev1-beta",
            "GPU;caps=os-windows11",
            "GPU;notcaps=os-windows",
            "GPU;os-macos",
        ] {
            assert!(
                !host_supports_clipboard_paste_v1(bad),
                "unexpected match: {bad}"
            );
            assert_eq!(
                host_declared_platform(bad),
                None,
                "unexpected os match: {bad}"
            );
        }
    }
}
