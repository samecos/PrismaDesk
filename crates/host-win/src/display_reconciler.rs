//! Platform-independent reconciliation of a complete client display topology.
//!
//! `reconcile_displays` turns one `ReconcileClientDisplays` request (a list of
//! `ClientMonitorSpec`) into a per-screen `DisplayMappingReport`. The Win32/IDD side effects live
//! behind `DisplayReconcileOps`, so the matching, validation, fallback, reporting and shrink
//! logic can be exercised with an in-memory backend without changing real display settings;
//! `VirtualDisplayController` implements the trait for real hosts.
//!
//! Invariants: each requested monitor is validated and reconciled independently, so a bad screen
//! fails only its own entry; existing outputs are reserved by exact descriptor match, then exact
//! mode match, then virtual preference before any fallback assignment; an IDD create or resize
//! command is reported as `Degraded` rather than `Exact` because OS arrival, layout and capture
//! binding are only confirmed after the caller re-enumerates the OS topology; physical outputs
//! and Seamless sandbox displays are never removed; only unused non-sandbox IDD outputs are
//! removed. There is no fixed monitor-count or resolution ceiling.

use std::collections::BTreeSet;

use prismadesk_proto::{
    ClientMonitorSpec, DisplayDescriptor, DisplayMappingEntry, DisplayMappingReport,
    DisplayMappingStatus,
};

/// Suffix appended to details when an IDD command was accepted but the OS topology is unverified.
const IDD_ARRIVAL_NOTE: &str = "OS arrival/layout/capture are not re-enumerated by this reconciler";
/// Suffix appended to degraded details explaining that OS layout/primary needs a topology re-read.
const OS_REENUMERATION_NOTE: &str = "OS desktop layout/primary changes are not applied by this reconciler; re-enumerate OS topology";

/// Result of attempting a physical mode change. The actual descriptor remains the
/// capturable physical descriptor even when the exact request was rejected.
pub(crate) struct PhysicalModeAttempt {
    /// Capturable physical descriptor after the attempt (unchanged when the mode was rejected).
    pub actual: DisplayDescriptor,
    /// Whether the driver accepted the exact requested mode (width, height, refresh and DPI).
    pub exact_mode: bool,
    /// Human-readable diagnostic included in the report entry.
    pub detail: String,
}

/// Side effects required by the platform-independent reconciliation algorithm.
pub(crate) trait DisplayReconcileOps {
    /// Attempts to apply `requested`'s mode to the physical output `current`.
    ///
    /// Returns the actual capturable descriptor even when the request is rejected; the physical
    /// output must not be removed by this call.
    fn apply_physical_mode(
        &mut self,
        current: &DisplayDescriptor,
        requested: &ClientMonitorSpec,
    ) -> PhysicalModeAttempt;

    /// Resizes the existing virtual output `current` to `requested`'s mode.
    ///
    /// Returns the updated descriptor when the resize command is accepted, or a diagnostic
    /// error string when it fails (the reconciler then tries a fresh replacement).
    fn resize_virtual(
        &mut self,
        current: &DisplayDescriptor,
        requested: &ClientMonitorSpec,
    ) -> Result<DisplayDescriptor, String>;

    /// Creates a new virtual output for `requested`.
    ///
    /// The returned descriptor has a provisional display ID until the caller re-enumerates the
    /// OS topology. Returns a diagnostic error string when no virtual output can be created.
    fn create_virtual(
        &mut self,
        requested: &ClientMonitorSpec,
    ) -> Result<DisplayDescriptor, String>;

    /// Removes an unused virtual output during the shrink phase; a missing display is a no-op.
    fn remove_virtual(&mut self, display_id: u32);
}

/// Returns the provisional capture IDs for a report, in client request order.
///
/// IDs from newly written IDD commands remain provisional until the OS topology is
/// re-enumerated. Failed entries and entries without an applied descriptor are excluded, and
/// duplicate IDs are returned once in first-seen order.
pub fn expected_active_display_ids(report: &DisplayMappingReport) -> Vec<u32> {
    let mut seen = BTreeSet::new();
    report
        .entries
        .iter()
        .filter_map(|entry| entry.applied.as_ref())
        .map(|display| display.display_id)
        .filter(|display_id| seen.insert(*display_id))
        .collect()
}

/// Reconciles every requested display independently and returns one entry per request.
///
/// Client display_index is only a request-local correlation key. Existing host outputs
/// are reserved by exact descriptor matches first, then exact mode matches, and only then
/// by their current virtual/physical availability. No client index is interpreted as a
/// long-lived host display ID.
///
/// Validation failures fail only their own screen. Existing outputs are matched in request
/// order; a display freed by an earlier replacement may be reassigned to a later request that
/// had no initial assignment. Matched displays are reused, resized, or physically reprogrammed;
/// when a physical mode is rejected the reconciler tries an IDD replacement and otherwise keeps
/// the actual physical output as a degraded result. Requests without any output try a new IDD
/// monitor, which is reported as `Degraded` until the OS topology is re-enumerated. Finally,
/// unused non-sandbox IDD outputs from `initial_displays` are removed.
pub(crate) fn reconcile_displays(
    initial_displays: &[DisplayDescriptor],
    request_id: u64,
    requested: &[ClientMonitorSpec],
    ops: &mut dyn DisplayReconcileOps,
) -> DisplayMappingReport {
    let validation = validate_requests(requested);
    // Seamless sandbox displays are internal and never assigned to client requests.
    let mut available: Vec<DisplayDescriptor> = initial_displays
        .iter()
        .filter(|display| !display.is_seamless_sandbox)
        .cloned()
        .collect();
    let mut assignments = assign_existing_displays(requested, &validation, &available);

    let mut entries = Vec::with_capacity(requested.len());
    let mut active_host_ids = BTreeSet::new();
    let mut released_available = BTreeSet::new();

    for (request_position, spec) in requested.iter().enumerate() {
        if let Some(error) = &validation[request_position] {
            entries.push(DisplayMappingEntry {
                display_index: spec.display_index,
                requested: spec.clone(),
                applied: None,
                status: DisplayMappingStatus::Failed,
                detail: error.clone(),
            });
            continue;
        }

        // Outputs freed by an earlier replacement are offered only to requests that found no
        // available output during the initial assignment pass.
        let assignment = match assignments[request_position] {
            Some(index) => Some(index),
            None => take_released_display(&mut released_available, &available, spec).map(|index| {
                assignments[request_position] = Some(index);
                index
            }),
        };
        let (applied, detail, force_degraded) = match assignment {
            Some(available_index) => {
                let current = available[available_index].clone();
                if descriptor_matches(spec, &current) {
                    (
                        Some(current.clone()),
                        format!(
                            "reused existing host display {} with exact position and mode",
                            current.display_id
                        ),
                        false,
                    )
                } else if mode_matches(spec, &current) {
                    (
                        Some(current.clone()),
                        format!(
                            "reused existing host display {} with exact mode; {OS_REENUMERATION_NOTE}",
                            current.display_id
                        ),
                        false,
                    )
                } else if current.is_virtual_idd {
                    let previous_id = current.display_id;
                    let outcome = reconcile_existing_virtual(ops, current, spec);
                    // A replacement with a new display ID leaves the old virtual output free.
                    if outcome
                        .0
                        .as_ref()
                        .is_some_and(|display| display.display_id != previous_id)
                    {
                        released_available.insert(available_index);
                    }
                    outcome
                } else {
                    // Physical rejection falls back to an IDD replacement; if that also fails,
                    // the actual physical descriptor is kept as a degraded mapping.
                    let attempt = ops.apply_physical_mode(&current, spec);
                    available[available_index] = attempt.actual.clone();
                    if attempt.exact_mode && mode_matches(spec, &attempt.actual) {
                        (
                            Some(attempt.actual),
                            format!(
                                "applied exact physical mode on host display {}; {}",
                                current.display_id, attempt.detail
                            ),
                            false,
                        )
                    } else if resolution_matches(spec, &attempt.actual) {
                        let physical_detail = if attempt.detail.is_empty() {
                            format!(
                                "physical host display {} already matches requested resolution {}x{}; reusing it instead of creating a duplicate virtual display",
                                current.display_id, attempt.actual.width, attempt.actual.height
                            )
                        } else {
                            format!(
                                "{}; reusing physical host display {} with matching resolution {}x{} instead of creating a duplicate virtual display",
                                attempt.detail,
                                current.display_id,
                                attempt.actual.width,
                                attempt.actual.height
                            )
                        };
                        (Some(attempt.actual), physical_detail, true)
                    } else {
                        let physical_detail = if attempt.detail.is_empty() {
                            format!(
                                "physical host display {} did not accept the exact requested mode",
                                current.display_id
                            )
                        } else {
                            attempt.detail
                        };
                        match create_virtual_with_note(ops, spec, physical_detail) {
                            Ok((created, detail)) => {
                                // The displaced physical output is free for a later request.
                                released_available.insert(available_index);
                                (Some(created), detail, true)
                            }
                            Err(detail) => (Some(attempt.actual), detail, true),
                        }
                    }
                }
            }
            None => match create_virtual_with_note(
                ops,
                spec,
                "no unused capturable host output was available".to_string(),
            ) {
                Ok((created, detail)) => (Some(created), detail, true),
                Err(detail) => (None, detail, true),
            },
        };

        if let Some(display) = &applied {
            active_host_ids.insert(display.display_id);
        }
        // `force_degraded` marks IDD commands whose OS arrival/layout is still unverified.
        entries.push(mapping_entry(spec, applied, detail, force_degraded));
    }

    // The request describes the complete target topology. Remove only unused,
    // non-sandbox IDD outputs; physical outputs and Seamless sandbox displays stay put.
    for display in initial_displays.iter().filter(|display| {
        display.is_virtual_idd
            && !display.is_seamless_sandbox
            && !active_host_ids.contains(&display.display_id)
    }) {
        ops.remove_virtual(display.display_id);
    }

    DisplayMappingReport {
        request_id,
        entries,
    }
}

/// Finds and consumes a released display for `requested`, if one is available.
///
/// Candidates are ranked with the same five-pass priority as `assign_existing_displays`: exact
/// descriptor, exact mode, virtual IDD, matching pixel resolution, then any. Returns the index
/// into `available`.
fn take_released_display(
    released: &mut BTreeSet<usize>,
    available: &[DisplayDescriptor],
    requested: &ClientMonitorSpec,
) -> Option<usize> {
    let selected = (0..5).find_map(|pass| {
        released.iter().copied().find(|index| {
            let display = &available[*index];
            match pass {
                0 => descriptor_matches(requested, display),
                1 => mode_matches(requested, display),
                2 => display.is_virtual_idd,
                3 => resolution_matches(requested, display),
                _ => true,
            }
        })
    });
    if let Some(index) = selected {
        released.remove(&index);
    }
    selected
}

/// Resizes an existing virtual output or falls back to a new IDD replacement.
///
/// Returns `(applied, detail, force_degraded)` and always marks the result degraded because OS
/// arrival, layout and capture binding are not re-enumerated here. When the resize command
/// fails and creation also fails, the original capturable descriptor is kept as the applied
/// output.
fn reconcile_existing_virtual(
    ops: &mut dyn DisplayReconcileOps,
    current: DisplayDescriptor,
    spec: &ClientMonitorSpec,
) -> (Option<DisplayDescriptor>, String, bool) {
    match ops.resize_virtual(&current, spec) {
        Ok(resized) => (
            Some(resized),
            format!(
                "IDD resize command accepted for host display {}; {IDD_ARRIVAL_NOTE}",
                current.display_id
            ),
            true,
        ),
        Err(resize_error) => {
            let note = format!(
                "failed to resize existing IDD host display {}: {resize_error}",
                current.display_id
            );
            match create_virtual_with_note(ops, spec, note) {
                Ok((created, detail)) => (Some(created), detail, true),
                Err(detail) => (Some(current), detail, true),
            }
        }
    }
}

/// Creates a virtual output and appends the given context to either outcome's detail.
///
/// On success the detail records that the IDD create command was accepted for the requested
/// mode and that OS arrival/layout/capture are not verified yet; on failure the string chains
/// the original note with the creation error.
fn create_virtual_with_note(
    ops: &mut dyn DisplayReconcileOps,
    spec: &ClientMonitorSpec,
    note: String,
) -> Result<(DisplayDescriptor, String), String> {
    match ops.create_virtual(spec) {
        Ok(created) => Ok((
            created,
            format!("{note}; IDD create command accepted for requested mode; {IDD_ARRIVAL_NOTE}"),
        )),
        Err(error) => Err(format!(
            "{note}; IDD creation failed: {error}; no exact virtual replacement was accepted"
        )),
    }
}

/// Builds a report entry, deriving its status and appending degraded diagnostics.
///
/// A missing applied descriptor is `Failed`; a non-degraded descriptor that fully matches the
/// request is `Exact`; everything else is `Degraded`. Degraded entries list requested/applied
/// differences and always carry the OS re-enumeration note once.
fn mapping_entry(
    spec: &ClientMonitorSpec,
    applied: Option<DisplayDescriptor>,
    mut detail: String,
    force_degraded: bool,
) -> DisplayMappingEntry {
    let status = match &applied {
        None => DisplayMappingStatus::Failed,
        Some(actual) if !force_degraded && descriptor_matches(spec, actual) => {
            DisplayMappingStatus::Exact
        }
        Some(_) => DisplayMappingStatus::Degraded,
    };

    if status == DisplayMappingStatus::Degraded {
        if let Some(actual) = &applied {
            detail.push_str(&format!(
                "; requested/applied differences: {}",
                describe_differences(spec, actual)
            ));
        }
        // Avoid repeating the note when a branch already appended it.
        if !detail.contains("re-enumerate OS topology") {
            detail.push_str("; ");
            detail.push_str(OS_REENUMERATION_NOTE);
        }
    }

    DisplayMappingEntry {
        display_index: spec.display_index,
        requested: spec.clone(),
        applied,
        status,
        detail,
    }
}

/// Formats the layout and mode differences between `requested` and `actual`.
///
/// Reports desktop position, mode (size, refresh, DPI) and primary-flag mismatches in that
/// order; returns a generic phrase when the descriptor appears to match.
fn describe_differences(requested: &ClientMonitorSpec, actual: &DisplayDescriptor) -> String {
    let mut differences = Vec::new();
    if requested.desktop_x != actual.desktop_x || requested.desktop_y != actual.desktop_y {
        differences.push(format!(
            "position ({},{}) != ({},{})",
            actual.desktop_x, actual.desktop_y, requested.desktop_x, requested.desktop_y
        ));
    }
    if requested.width != actual.width
        || requested.height != actual.height
        || requested.refresh_hz != actual.refresh_hz
        || requested.dpi_scale_percent != actual.dpi_scale_percent
    {
        differences.push(format!(
            "mode {}x{}@{}Hz/{}% != {}x{}@{}Hz/{}%",
            actual.width,
            actual.height,
            actual.refresh_hz,
            actual.dpi_scale_percent,
            requested.width,
            requested.height,
            requested.refresh_hz,
            requested.dpi_scale_percent
        ));
    }
    if requested.is_primary != actual.is_primary {
        differences.push(format!(
            "primary {} != {}",
            actual.is_primary, requested.is_primary
        ));
    }
    if differences.is_empty() {
        "exact mode change was not accepted".to_string()
    } else {
        differences.join(", ")
    }
}

/// Returns `true` when position, mode and primary flag all match the request.
fn descriptor_matches(requested: &ClientMonitorSpec, actual: &DisplayDescriptor) -> bool {
    mode_matches(requested, actual)
        && requested.desktop_x == actual.desktop_x
        && requested.desktop_y == actual.desktop_y
        && requested.is_primary == actual.is_primary
}

/// Returns `true` when width, height, refresh rate and DPI scale match; position and primary
/// are ignored.
fn mode_matches(requested: &ClientMonitorSpec, actual: &DisplayDescriptor) -> bool {
    requested.width == actual.width
        && requested.height == actual.height
        && requested.refresh_hz == actual.refresh_hz
        && requested.dpi_scale_percent == actual.dpi_scale_percent
}

/// Returns `true` when pixel dimensions (`width` and `height`) match, ignoring refresh rate,
/// DPI scale, position and primary flag.
fn resolution_matches(requested: &ClientMonitorSpec, actual: &DisplayDescriptor) -> bool {
    requested.width == actual.width && requested.height == actual.height
}

/// Reserves existing displays for valid requests in five priority passes.
///
/// Passes try exact descriptor match, exact mode match, virtual IDD preference, matching pixel
/// resolution, then any output. Every pass scans all requests, so an exact match reserves its
/// output before a later fallback can consume it. Returns one optional index into `available` per
/// request.
fn assign_existing_displays(
    requested: &[ClientMonitorSpec],
    validation: &[Option<String>],
    available: &[DisplayDescriptor],
) -> Vec<Option<usize>> {
    let mut assignments = vec![None; requested.len()];
    let mut used = BTreeSet::new();

    // Reserve every exact match before any fallback assignment can consume an output
    // needed by a later request. Virtual outputs are preferred for non-exact resizing.
    for pass in 0..5 {
        for (request_position, spec) in requested.iter().enumerate() {
            if validation[request_position].is_some() || assignments[request_position].is_some() {
                continue;
            }
            let candidate = available.iter().enumerate().position(|(index, display)| {
                !used.contains(&index)
                    && match pass {
                        0 => descriptor_matches(spec, display),
                        1 => mode_matches(spec, display),
                        2 => display.is_virtual_idd,
                        3 => resolution_matches(spec, display),
                        _ => true,
                    }
            });
            if let Some(index) = candidate {
                assignments[request_position] = Some(index);
                used.insert(index);
            }
        }
    }

    assignments
}

/// Validates every request, returning a per-request error message.
///
/// A duplicate `display_index` fails the later duplicate while the first occurrence remains
/// eligible; otherwise the monitor geometry and coordinates are validated.
fn validate_requests(requested: &[ClientMonitorSpec]) -> Vec<Option<String>> {
    let mut seen_indices = BTreeSet::new();
    requested
        .iter()
        .map(|spec| {
            // Only the first occurrence of a display_index is eligible for mapping.
            if !seen_indices.insert(spec.display_index) {
                return Some(format!(
                    "duplicate display_index {}; only the first occurrence is eligible for mapping",
                    spec.display_index
                ));
            }
            validate_geometry(spec)
        })
        .collect()
}

/// Validates mode ranges, DPI scale and signed coordinate overflow for one monitor request.
///
/// Width `640..=7680`, height `480..=4320`, refresh `24..=360` Hz and DPI `100..=400`% are
/// accepted; negative positions are valid, but the right and bottom edges must fit in `i32`.
fn validate_geometry(spec: &ClientMonitorSpec) -> Option<String> {
    if !(640..=7680).contains(&spec.width)
        || !(480..=4320).contains(&spec.height)
        || !(24..=360).contains(&spec.refresh_hz)
    {
        return Some(format!(
            "invalid monitor geometry {}x{}@{}Hz; supported range is 640..=7680 x 480..=4320 at 24..=360Hz",
            spec.width, spec.height, spec.refresh_hz
        ));
    }
    if !(100..=400).contains(&spec.dpi_scale_percent) {
        return Some(format!(
            "invalid DPI scale {}%; supported range is 100..=400%",
            spec.dpi_scale_percent
        ));
    }

    let right = i64::from(spec.desktop_x) + i64::from(spec.width);
    let bottom = i64::from(spec.desktop_y) + i64::from(spec.height);
    if right > i64::from(i32::MAX) || bottom > i64::from(i32::MAX) {
        return Some(format!(
            "invalid desktop rectangle: position ({},{}) and size {}x{} overflow signed OS coordinates",
            spec.desktop_x, spec.desktop_y, spec.width, spec.height
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(
        display_index: u32,
        desktop_x: i32,
        desktop_y: i32,
        width: u32,
        height: u32,
        refresh_hz: u16,
        dpi_scale_percent: u16,
        is_primary: bool,
    ) -> ClientMonitorSpec {
        ClientMonitorSpec {
            display_index,
            desktop_x,
            desktop_y,
            width,
            height,
            refresh_hz,
            dpi_scale_percent,
            is_primary,
        }
    }

    fn host_display(
        display_id: u32,
        requested: &ClientMonitorSpec,
        is_virtual_idd: bool,
        is_seamless_sandbox: bool,
    ) -> DisplayDescriptor {
        DisplayDescriptor {
            display_id,
            name: format!("test-display-{display_id}"),
            gpu_adapter_name: if is_virtual_idd {
                "PrismaDesk test IDD".to_string()
            } else {
                "test physical adapter".to_string()
            },
            is_primary: requested.is_primary,
            is_virtual_idd,
            is_seamless_sandbox,
            desktop_x: requested.desktop_x,
            desktop_y: requested.desktop_y,
            width: requested.width,
            height: requested.height,
            refresh_hz: requested.refresh_hz,
            dpi_scale_percent: requested.dpi_scale_percent,
            hdr_enabled: false,
        }
    }

    fn apply_mode(actual: &mut DisplayDescriptor, requested: &ClientMonitorSpec) {
        actual.width = requested.width;
        actual.height = requested.height;
        actual.refresh_hz = requested.refresh_hz;
        actual.dpi_scale_percent = requested.dpi_scale_percent;
    }

    #[derive(Default)]
    struct FakeOps {
        idd_available: bool,
        os_applies_layout: bool,
        reject_physical: BTreeSet<u32>,
        fail_virtual_resize: BTreeSet<u32>,
        next_virtual_id: u32,
        create_budget: Option<usize>,
        created: Vec<ClientMonitorSpec>,
        removed: Vec<u32>,
        physical_attempts: Vec<u32>,
        virtual_resize_attempts: Vec<u32>,
    }

    impl FakeOps {
        fn new(idd_available: bool, os_applies_layout: bool) -> Self {
            Self {
                idd_available,
                os_applies_layout,
                next_virtual_id: 100,
                ..Self::default()
            }
        }

        fn apply_fake_layout(&self, actual: &mut DisplayDescriptor, requested: &ClientMonitorSpec) {
            if self.os_applies_layout {
                actual.desktop_x = requested.desktop_x;
                actual.desktop_y = requested.desktop_y;
                actual.is_primary = requested.is_primary;
            }
        }
    }

    impl DisplayReconcileOps for FakeOps {
        fn apply_physical_mode(
            &mut self,
            current: &DisplayDescriptor,
            requested: &ClientMonitorSpec,
        ) -> PhysicalModeAttempt {
            self.physical_attempts.push(current.display_id);
            let mut actual = current.clone();
            if self.reject_physical.contains(&current.display_id) {
                return PhysicalModeAttempt {
                    actual,
                    exact_mode: false,
                    detail: format!(
                        "simulated EDID rejection on physical host display {}",
                        current.display_id
                    ),
                };
            }
            apply_mode(&mut actual, requested);
            self.apply_fake_layout(&mut actual, requested);
            PhysicalModeAttempt {
                actual,
                exact_mode: true,
                detail: "simulated physical mode accepted".to_string(),
            }
        }

        fn resize_virtual(
            &mut self,
            current: &DisplayDescriptor,
            requested: &ClientMonitorSpec,
        ) -> Result<DisplayDescriptor, String> {
            self.virtual_resize_attempts.push(current.display_id);
            if !self.idd_available || self.fail_virtual_resize.contains(&current.display_id) {
                return Err("simulated IDD resize failure".to_string());
            }
            let mut actual = current.clone();
            apply_mode(&mut actual, requested);
            self.apply_fake_layout(&mut actual, requested);
            Ok(actual)
        }

        fn create_virtual(
            &mut self,
            requested: &ClientMonitorSpec,
        ) -> Result<DisplayDescriptor, String> {
            if !self.idd_available
                || self
                    .create_budget
                    .is_some_and(|budget| self.created.len() >= budget)
            {
                return Err("simulated missing IDD driver".to_string());
            }
            let display_id = self.next_virtual_id;
            self.next_virtual_id += 1;
            self.created.push(requested.clone());
            let mut actual = host_display(display_id, requested, true, false);
            if !self.os_applies_layout {
                actual.desktop_x = 0;
                actual.desktop_y = 0;
                actual.is_primary = false;
            }
            Ok(actual)
        }

        fn remove_virtual(&mut self, display_id: u32) {
            self.removed.push(display_id);
        }
    }

    fn heterogeneous_specs(count: usize) -> Vec<ClientMonitorSpec> {
        let widths = [
            1280, 1920, 2560, 3440, 5120, 1600, 2880, 3840, 4320, 2048, 3000, 1440,
        ];
        let heights = [
            720, 1080, 1440, 1440, 2160, 1200, 1800, 2160, 2160, 1536, 2000, 900,
        ];
        let refresh = [60, 75, 90, 120, 144, 165, 240];
        let dpi = [100, 125, 150, 175, 200, 225, 250];
        (0..count)
            .map(|index| {
                spec(
                    1000 + index as u32,
                    index as i32 * 1731 - 5000,
                    if index % 2 == 0 {
                        -(index as i32 * 941 + 200)
                    } else {
                        index as i32 * 1200
                    },
                    widths[index],
                    heights[index],
                    refresh[index % refresh.len()],
                    dpi[index % dpi.len()],
                    index == 0,
                )
            })
            .collect()
    }

    #[test]
    fn reconciles_1_3_7_12_heterogeneous_topologies_without_fixed_cap() {
        for count in [1_usize, 3, 7, 12] {
            let requested = heterogeneous_specs(count);
            let mut ops = FakeOps::new(true, true);
            let report = reconcile_displays(&[], 0x5000 + count as u64, &requested, &mut ops);

            assert_eq!(report.request_id, 0x5000 + count as u64);
            assert_eq!(report.entries.len(), count);
            assert_eq!(ops.created.len(), count);
            assert!(
                report
                    .entries
                    .iter()
                    .all(|entry| entry.status == DisplayMappingStatus::Degraded)
            );
            assert_eq!(expected_active_display_ids(&report).len(), count);
            for (entry, requested) in report.entries.iter().zip(&requested) {
                assert_eq!(entry.display_index, requested.display_index);
                let applied = entry.applied.as_ref().expect("applied display");
                assert!(applied.is_virtual_idd);
                assert!(descriptor_matches(requested, applied));
                assert!(
                    entry
                        .detail
                        .contains("OS arrival/layout/capture are not re-enumerated")
                );
                assert!(entry.detail.contains("re-enumerated"));
            }
        }
    }

    #[test]
    fn single_client_screen_reuses_matching_host_output_without_touching_other_monitors() {
        let primary = spec(0, 0, 0, 2560, 1440, 144, 125, true);
        let portrait = spec(1, -1080, 0, 1080, 1920, 60, 100, false);
        // The first host output has the same ID as the client's screen index, but
        // the second output is the actual match. Neither requires a mode change.
        let initial = [
            host_display(0, &portrait, false, false),
            host_display(7, &primary, false, false),
        ];
        let mut ops = FakeOps::new(false, false);
        let report = reconcile_displays(&initial, 1, &[primary], &mut ops);

        assert_eq!(report.entries.len(), 1);
        assert_eq!(report.entries[0].status, DisplayMappingStatus::Exact);
        assert_eq!(expected_active_display_ids(&report), vec![7]);
        assert!(ops.physical_attempts.is_empty());
        assert!(ops.created.is_empty());
        assert!(ops.removed.is_empty());
    }

    #[test]
    fn shrink_and_empty_requests_remove_only_unused_non_sandbox_virtuals() {
        let requested = heterogeneous_specs(3);
        let initial = vec![
            host_display(7, &requested[0], false, false),
            host_display(100, &requested[1], true, false),
            host_display(101, &requested[2], true, false),
            host_display(900, &requested[2], true, true),
        ];
        let mut ops = FakeOps::new(true, true);
        let report = reconcile_displays(&initial, 1, &requested[..1], &mut ops);

        assert_eq!(report.entries.len(), 1);
        assert_eq!(report.entries[0].status, DisplayMappingStatus::Exact);
        assert_eq!(expected_active_display_ids(&report), vec![7]);
        assert_eq!(ops.removed, vec![100, 101]);
        assert!(!ops.removed.contains(&900));

        let mut ops = FakeOps::new(true, true);
        let empty = reconcile_displays(&initial, 2, &[], &mut ops);
        assert!(empty.entries.is_empty());
        assert!(expected_active_display_ids(&empty).is_empty());
        assert_eq!(ops.removed, vec![100, 101]);
    }

    #[test]
    fn physical_rejection_uses_exact_idd_replacement() {
        let current_spec = spec(0, 0, 0, 1920, 1080, 60, 100, true);
        let requested = spec(42, -2560, -300, 2560, 1440, 120, 150, true);
        let initial = vec![host_display(3, &current_spec, false, false)];
        let mut ops = FakeOps::new(true, true);
        ops.reject_physical.insert(3);

        let report = reconcile_displays(&initial, 9, &[requested.clone()], &mut ops);
        let entry = &report.entries[0];
        assert_eq!(entry.status, DisplayMappingStatus::Degraded);
        let applied = entry.applied.as_ref().expect("IDD replacement");
        assert!(applied.is_virtual_idd);
        assert_ne!(applied.display_id, requested.display_index);
        assert!(descriptor_matches(&requested, applied));
        assert_eq!(ops.physical_attempts, vec![3]);
        assert_eq!(ops.created, vec![requested]);
        assert!(entry.detail.contains("simulated EDID rejection"));
        assert!(
            entry
                .detail
                .contains("OS arrival/layout/capture are not re-enumerated")
        );
    }

    #[test]
    fn idd_replacement_releases_physical_fallback_for_a_later_request() {
        let current_spec = spec(0, 0, 0, 1920, 1080, 60, 100, true);
        let requested = vec![
            spec(10, -2560, 0, 2560, 1440, 120, 150, true),
            spec(11, 0, 1440, 1280, 720, 60, 100, false),
        ];
        let initial = vec![host_display(0, &current_spec, false, false)];
        let mut ops = FakeOps::new(true, true);
        ops.reject_physical.insert(0);
        ops.create_budget = Some(1);

        let report = reconcile_displays(&initial, 18, &requested, &mut ops);
        assert_eq!(report.entries[0].status, DisplayMappingStatus::Degraded);
        assert_eq!(report.entries[1].status, DisplayMappingStatus::Degraded);
        assert_eq!(
            report.entries[1]
                .applied
                .as_ref()
                .expect("released physical fallback")
                .display_id,
            0
        );
        assert_eq!(ops.physical_attempts, vec![0, 0]);
        assert_eq!(ops.created.len(), 1);
        assert_eq!(expected_active_display_ids(&report), vec![100, 0]);
    }

    #[test]
    fn physical_rejection_without_idd_is_degraded_not_failed() {
        let current_spec = spec(0, 0, 0, 1920, 1080, 60, 100, true);
        let requested = spec(4, 0, 0, 2560, 1440, 120, 150, true);
        let initial = vec![host_display(0, &current_spec, false, false)];
        let mut ops = FakeOps::new(false, false);
        ops.reject_physical.insert(0);

        let report = reconcile_displays(&initial, 10, &[requested], &mut ops);
        let entry = &report.entries[0];
        assert_eq!(entry.status, DisplayMappingStatus::Degraded);
        let applied = entry.applied.as_ref().expect("physical fallback");
        assert_eq!(applied.display_id, 0);
        assert_eq!(
            (applied.width, applied.height, applied.refresh_hz),
            (1920, 1080, 60)
        );
        assert_eq!(expected_active_display_ids(&report), vec![0]);
        assert!(entry.detail.contains("IDD creation failed"));

        let requested = heterogeneous_specs(1);
        let mut ops = FakeOps::new(false, false);
        let no_output = reconcile_displays(&[], 11, &requested, &mut ops);
        assert_eq!(no_output.entries[0].status, DisplayMappingStatus::Failed);
        assert!(no_output.entries[0].applied.is_none());
        assert!(expected_active_display_ids(&no_output).is_empty());
    }

    #[test]
    fn one_missing_idd_failure_does_not_hide_other_results() {
        let requested = heterogeneous_specs(2);
        let initial = vec![host_display(8, &requested[0], false, false)];
        let mut ops = FakeOps::new(false, false);

        let report = reconcile_displays(&initial, 12, &requested, &mut ops);
        assert_eq!(report.entries.len(), 2);
        assert_eq!(report.entries[0].status, DisplayMappingStatus::Exact);
        assert_eq!(report.entries[1].status, DisplayMappingStatus::Failed);
        assert!(report.entries[1].applied.is_none());
        assert_eq!(expected_active_display_ids(&report), vec![8]);
    }

    #[test]
    fn duplicate_display_index_is_rejected_without_blocking_other_screens() {
        let mut requested = heterogeneous_specs(3);
        requested[1].display_index = requested[0].display_index;
        let mut ops = FakeOps::new(true, true);

        let report = reconcile_displays(&[], 13, &requested, &mut ops);
        assert_eq!(report.entries.len(), 3);
        assert_eq!(report.entries[0].status, DisplayMappingStatus::Degraded);
        assert_eq!(report.entries[1].status, DisplayMappingStatus::Failed);
        assert!(report.entries[1].detail.contains("duplicate display_index"));
        assert!(report.entries[1].applied.is_none());
        assert_eq!(report.entries[2].status, DisplayMappingStatus::Degraded);
        assert_eq!(expected_active_display_ids(&report).len(), 2);
        assert_eq!(ops.created.len(), 2);
    }

    #[test]
    fn invalid_geometry_dpi_and_coordinate_overflow_are_per_display_failures() {
        let valid = spec(1, 0, 0, 1920, 1080, 60, 100, true);
        let invalid_width = spec(2, 1920, 0, 639, 1080, 60, 100, false);
        let invalid_hz = spec(3, 3840, 0, 1920, 1080, 0, 100, false);
        let invalid_dpi = spec(4, 5760, 0, 1920, 1080, 60, 0, false);
        let overflow = spec(5, i32::MAX, 0, 1920, 1080, 60, 100, false);
        let requested = vec![invalid_width, valid, invalid_hz, invalid_dpi, overflow];
        let mut ops = FakeOps::new(true, true);

        let report = reconcile_displays(&[], 14, &requested, &mut ops);
        let statuses: Vec<DisplayMappingStatus> =
            report.entries.iter().map(|entry| entry.status).collect();
        assert_eq!(
            statuses,
            vec![
                DisplayMappingStatus::Failed,
                DisplayMappingStatus::Degraded,
                DisplayMappingStatus::Failed,
                DisplayMappingStatus::Failed,
                DisplayMappingStatus::Failed,
            ]
        );
        assert_eq!(ops.created.len(), 1);
        assert_eq!(expected_active_display_ids(&report).len(), 1);
    }

    #[test]
    fn negative_vertical_layout_is_not_reflowed_or_reported_as_applied() {
        let current_spec = spec(0, 5000, 0, 2560, 1440, 120, 150, false);
        let requested = spec(70, -2560, -1440, 2560, 1440, 120, 150, false);
        let initial = vec![host_display(100, &current_spec, true, false)];
        let mut ops = FakeOps::new(true, false);

        let report = reconcile_displays(&initial, 15, &[requested], &mut ops);
        let entry = &report.entries[0];
        assert_eq!(entry.status, DisplayMappingStatus::Degraded);
        let applied = entry.applied.as_ref().expect("existing virtual output");
        assert_eq!((applied.desktop_x, applied.desktop_y), (5000, 0));
        assert!(ops.virtual_resize_attempts.is_empty());
        assert!(ops.created.is_empty());
        assert!(entry.detail.contains("re-enumerate OS topology"));
    }

    #[test]
    fn multiple_requested_primaries_cannot_all_be_reported_exact() {
        let requested = vec![
            spec(0, 0, 0, 1920, 1080, 60, 100, true),
            spec(1, 1920, 0, 1280, 720, 60, 100, true),
        ];
        let mut second_actual = requested[1].clone();
        second_actual.is_primary = false;
        let initial = vec![
            host_display(0, &requested[0], false, false),
            host_display(1, &second_actual, false, false),
        ];
        let mut ops = FakeOps::new(true, false);

        let report = reconcile_displays(&initial, 16, &requested, &mut ops);
        assert_eq!(report.entries[0].status, DisplayMappingStatus::Exact);
        assert_eq!(report.entries[1].status, DisplayMappingStatus::Degraded);
        assert!(report.entries[1].detail.contains("primary false != true"));
        assert!(ops.physical_attempts.is_empty());
    }

    #[test]
    fn failed_virtual_resize_can_fall_back_without_losing_old_capture() {
        let current_spec = spec(0, 0, 0, 1920, 1080, 60, 100, true);
        let requested = spec(0, 0, 0, 2560, 1440, 120, 150, true);
        let initial = vec![host_display(100, &current_spec, true, false)];
        let mut ops = FakeOps::new(false, false);
        ops.fail_virtual_resize.insert(100);

        let report = reconcile_displays(&initial, 17, &[requested], &mut ops);
        assert_eq!(report.entries[0].status, DisplayMappingStatus::Degraded);
        assert_eq!(
            report.entries[0]
                .applied
                .as_ref()
                .expect("old capturable IDD")
                .display_id,
            100
        );
        assert!(ops.removed.is_empty());
        assert_eq!(expected_active_display_ids(&report), vec![100]);
    }

    #[test]
    fn same_resolution_physical_display_is_reused_without_spawning_extra_idd_screen() {
        let physical_spec = spec(0, 0, 0, 3840, 2160, 60, 150, true);
        let initial = vec![host_display(1, &physical_spec, false, false)];
        let requested = vec![
            spec(0, 0, 0, 3024, 1964, 120, 200, true),
            spec(1, -2432, -2160, 3840, 2160, 160, 200, false),
            spec(2, 1408, -2160, 3840, 2160, 160, 200, false),
        ];
        let mut ops = FakeOps::new(true, true);
        ops.reject_physical.insert(1);

        let report = reconcile_displays(&initial, 42, &requested, &mut ops);
        assert_eq!(report.entries.len(), 3);
        assert_eq!(
            ops.created.len(),
            2,
            "physical 3840x2160 must satisfy one 3840x2160 request instead of spawning 3 IDD screens"
        );
        let active_ids = expected_active_display_ids(&report);
        assert_eq!(active_ids.len(), 3);
        assert!(active_ids.contains(&1));
        assert_eq!(report.entries[1].status, DisplayMappingStatus::Degraded);
        assert_eq!(
            report.entries[1]
                .applied
                .as_ref()
                .expect("reused physical")
                .display_id,
            1
        );
        assert!(
            report.entries[1]
                .detail
                .contains("reusing physical host display 1 with matching resolution 3840x2160")
        );
        assert!(ops.removed.is_empty());
    }
}
