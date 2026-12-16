//! Display-topology reconciliation messages for mapping client displays onto a host.
//!
//! A controller that sees the [`DISPLAY_RECONCILE_CAPABILITY_SUFFIX`] capability on
//! `AuthResult.host_gpu_name` may send `VirtualDisplayCommand::ReconcileClientDisplays` with one
//! [`ClientMonitorSpec`] per client screen. The host reports per-display outcomes in
//! [`DisplayMappingReport`]; older hosts without the capability continue to receive the legacy
//! `MatchClientDisplays` command. These types are serialized with bincode inside control messages,
//! so field order and enum variant order are part of the wire contract.

use serde::{Deserialize, Serialize};

use crate::video::DisplayDescriptor;

/// Capability suffix carried by the existing `AuthResult.host_gpu_name` field.
///
/// Older hosts omit it, so a new client can fall back to `MatchClientDisplays` without sending an
/// unknown enum variant. The exact suffix is `" + DisplayReconcileV1"`.
pub const DISPLAY_RECONCILE_CAPABILITY_SUFFIX: &str = " + DisplayReconcileV1";

/// Appends [`DISPLAY_RECONCILE_CAPABILITY_SUFFIX`] to `gpu_name` to advertise reconciliation
/// support.
///
/// Returns a newly allocated capability-tagged string suitable for `AuthResult.host_gpu_name`.
pub fn with_display_reconcile_capability(gpu_name: &str) -> String {
    format!("{gpu_name}{DISPLAY_RECONCILE_CAPABILITY_SUFFIX}")
}

/// One client's requested member of the complete target display topology.
///
/// Coordinates are signed virtual-desktop coordinates, so negative origins are valid.
/// Every monitor has an independent mode and DPI scale. The protocol deliberately has
/// no fixed monitor-count or resolution ceiling: it is not limited to four screens or 4K.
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
/// Entries report per-display Exact, Degraded, or Failed outcomes. Actual display-driver
/// and platform capability failures are represented here rather than hidden by clamping
/// the request or imposing a protocol-level four-display/4K limit.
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
}
