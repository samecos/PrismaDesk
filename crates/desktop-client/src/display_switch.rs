//! Pure display-selection planning, pending-switch state and satellite monitor binding shared by
//! the layout menu, number hotkeys, display-mapping reports, hotplug handling and satellite
//! windows.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use prismadesk_proto::{
    DisplayDescriptor, DisplayMappingReport, DisplayMappingStatus, DisplayTopology,
};

/// How long a switch waits for the target track's first frame before restoring the old selection.
pub const DEFAULT_SWITCH_TIMEOUT: Duration = Duration::from_secs(3);

/// Remote layout selection target (mirrors the UI's `MonitorLayoutMode` without egui).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplaySelection {
    /// Show all preferred remote displays simultaneously.
    Wall,
    /// Show only the remote display with this host display id.
    Single(u32),
}

/// Actual display set currently subscribed on the host session.
///
/// Tracks the real subscription separately from the remote topology and local monitors so a
/// selection only resubscribes when the existing subscription does not already cover what the
/// selection needs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum DisplaySubscription {
    /// No explicit subset has been sent; the host streams every allowed display.
    #[default]
    All,
    /// Explicit non-empty set of display ids last accepted by the host.
    Explicit(BTreeSet<u32>),
}

impl DisplaySubscription {
    /// Builds a subscription state from an active display id list; an empty list means all.
    pub fn from_active_ids(ids: impl IntoIterator<Item = u32>) -> Self {
        let ids: BTreeSet<u32> = ids.into_iter().collect();
        if ids.is_empty() {
            Self::All
        } else {
            Self::Explicit(ids)
        }
    }

    /// Returns whether the desired display set already matches this subscription.
    ///
    /// The implicit [`Self::All`] state only matches the full preferred display set, so
    /// narrowing to a single display still emits a resubscribe while wall/single-focus
    /// selections that already stream the full set do not.
    pub fn matches(&self, desired: &[u32], all_preferred_ids: &[u32]) -> bool {
        match self {
            Self::All => {
                desired.len() == all_preferred_ids.len()
                    && desired
                        .iter()
                        .all(|display_id| all_preferred_ids.contains(display_id))
            }
            Self::Explicit(ids) => {
                let desired: BTreeSet<u32> = desired.iter().copied().collect();
                *ids == desired
            }
        }
    }
}

/// Result of starting a selection switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchStart {
    /// The target track(s) already have a decoded frame; no waiting is needed.
    Ready,
    /// Waiting for the target track's first frame; input is paused meanwhile.
    Waiting,
}

/// Result of polling a pending switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchOutcome {
    /// No switch is pending.
    Idle,
    /// Target first frame has not arrived yet and the timeout has not elapsed.
    StillSwitching,
    /// Target first frame arrived; the new selection is confirmed.
    Completed {
        /// Selection that became ready.
        target: DisplaySelection,
    },
    /// Timed out waiting for the target; restore the previously confirmed selection.
    TimedOut {
        /// Selection that never produced a frame in time.
        target: DisplaySelection,
        /// Previously confirmed selection to restore.
        restore: DisplaySelection,
        /// Whether the switch changed the host subscription and must be reverted.
        resubscribe: bool,
    },
}

#[derive(Debug, Clone)]
struct PendingSwitch {
    target: DisplaySelection,
    wait_displays: Vec<u32>,
    started_at: Instant,
    restore: DisplaySelection,
    resubscribe: bool,
}

/// Pending-switch state machine tracking the confirmed selection, waiting for its first frame and
/// restoring the previous selection on timeout.
#[derive(Debug, Clone)]
pub struct DisplaySwitchState {
    confirmed: DisplaySelection,
    pending: Option<PendingSwitch>,
    timeout: Duration,
}

impl DisplaySwitchState {
    /// Creates an idle state whose confirmed selection is `confirmed`.
    pub fn new(confirmed: DisplaySelection) -> Self {
        Self::with_timeout(confirmed, DEFAULT_SWITCH_TIMEOUT)
    }

    /// Creates an idle state with a custom timeout (used by deterministic tests).
    pub fn with_timeout(confirmed: DisplaySelection, timeout: Duration) -> Self {
        Self {
            confirmed,
            pending: None,
            timeout,
        }
    }

    /// Returns the last selection whose target track(s) produced frames.
    pub fn confirmed(&self) -> DisplaySelection {
        self.confirmed
    }

    /// Returns `true` while waiting for a target track's first frame.
    pub fn is_switching(&self) -> bool {
        self.pending.is_some()
    }

    /// Returns `true` while remote input must be paused to avoid sending it to the wrong screen.
    pub fn is_input_paused(&self) -> bool {
        self.is_switching()
    }

    /// Returns the pending switch target, if any.
    pub fn pending_target(&self) -> Option<DisplaySelection> {
        self.pending.as_ref().map(|pending| pending.target)
    }

    /// Returns the display ids whose first frame the pending switch is waiting for.
    #[allow(dead_code)]
    pub fn pending_wait_displays(&self) -> Option<&[u32]> {
        self.pending
            .as_ref()
            .map(|pending| pending.wait_displays.as_slice())
    }

    /// Starts (or replaces) a pending switch to `target`.
    ///
    /// When every display in `wait_displays` is already in `arrived`, the target is confirmed
    /// immediately and no input pause is entered.
    pub fn start(
        &mut self,
        target: DisplaySelection,
        wait_displays: Vec<u32>,
        arrived: &[u32],
        resubscribe: bool,
        now: Instant,
    ) -> SwitchStart {
        if switch_ready(&wait_displays, arrived) {
            self.confirmed = target;
            self.pending = None;
            return SwitchStart::Ready;
        }
        let restore = self.confirmed;
        self.pending = Some(PendingSwitch {
            target,
            wait_displays,
            started_at: now,
            restore,
            resubscribe,
        });
        SwitchStart::Waiting
    }

    /// Polls the pending switch for target first frames and timeout expiry.
    pub fn observe(&mut self, arrived: &[u32], now: Instant) -> SwitchOutcome {
        let Some(pending) = self.pending.as_ref() else {
            return SwitchOutcome::Idle;
        };
        if switch_ready(&pending.wait_displays, arrived) {
            let pending = self.pending.take().expect("pending switch present");
            self.confirmed = pending.target;
            return SwitchOutcome::Completed {
                target: pending.target,
            };
        }
        if now.saturating_duration_since(pending.started_at) >= self.timeout {
            let pending = self.pending.take().expect("pending switch present");
            return SwitchOutcome::TimedOut {
                target: pending.target,
                restore: pending.restore,
                resubscribe: pending.resubscribe,
            };
        }
        SwitchOutcome::StillSwitching
    }

    /// Drops a pending switch without changing the confirmed selection.
    #[allow(dead_code)]
    pub fn cancel(&mut self) {
        self.pending = None;
    }
}

/// Returns the preferred displays ordered spatially by signed `(desktop_y, desktop_x, id)`.
///
/// This is the single ordering shared by the layout menu, number hotkeys and hotplug fallback.
pub fn ordered_preferred_displays(
    topology: &DisplayTopology,
    preferred_ids: &[u32],
) -> Vec<DisplayDescriptor> {
    let mut displays: Vec<DisplayDescriptor> = topology
        .displays
        .iter()
        .filter(|display| {
            !display.is_seamless_sandbox && preferred_ids.contains(&display.display_id)
        })
        .cloned()
        .collect();
    displays.sort_by_key(|display| (display.desktop_y, display.desktop_x, display.display_id));
    displays
}

/// Returns the display ids of [`ordered_preferred_displays`] in the same order.
pub fn ordered_preferred_ids(topology: &DisplayTopology, preferred_ids: &[u32]) -> Vec<u32> {
    ordered_preferred_displays(topology, preferred_ids)
        .into_iter()
        .map(|display| display.display_id)
        .collect()
}

/// Picks the initial single display: the primary non-sandbox display, otherwise the first
/// non-sandbox display in signed spatial order.
pub fn initial_single_display(topology: &DisplayTopology) -> Option<u32> {
    topology
        .displays
        .iter()
        .find(|display| display.is_primary && !display.is_seamless_sandbox)
        .map(|display| display.display_id)
        .or_else(|| {
            let mut displays: Vec<&DisplayDescriptor> = topology
                .displays
                .iter()
                .filter(|display| !display.is_seamless_sandbox)
                .collect();
            displays
                .sort_by_key(|display| (display.desktop_y, display.desktop_x, display.display_id));
            displays.first().map(|display| display.display_id)
        })
}

/// Resolves a numeric layout slot (`0` = wall, `1..=N` = single display) against the ordered
/// preferred display ids.
pub fn selection_for_slot(ordered_preferred_ids: &[u32], slot_num: u8) -> Option<DisplaySelection> {
    if slot_num == 0 {
        return Some(DisplaySelection::Wall);
    }
    let index = usize::from(slot_num).checked_sub(1)?;
    ordered_preferred_ids
        .get(index)
        .copied()
        .map(DisplaySelection::Single)
}

/// Returns the displays whose first frame a selection must wait for.
pub fn wait_displays_for(selection: DisplaySelection, ordered_preferred_ids: &[u32]) -> Vec<u32> {
    match selection {
        DisplaySelection::Wall => ordered_preferred_ids.to_vec(),
        DisplaySelection::Single(display_id) => vec![display_id],
    }
}

/// Returns the `active_display_ids` payload to send for `selection`, or `None` when the actual
/// `subscription` already matches the desired display set.
///
/// In simultaneous wall mode a single-screen selection is only a focus change, so it still needs
/// the full ordered preferred set; if a newly hotplugged display is missing from the actual
/// subscription, that missing display is added by resubscribing the desired set. In single mode
/// only the selected display is requested, narrowing a wall subscription when needed. An empty
/// desired set or an identical existing subscription emits no `SwitchViewMode`.
pub fn switch_subscription(
    selection: DisplaySelection,
    all_at_once: bool,
    ordered_preferred_ids: &[u32],
    subscription: &DisplaySubscription,
) -> Option<Vec<u32>> {
    let desired: Vec<u32> = match selection {
        DisplaySelection::Wall => ordered_preferred_ids.to_vec(),
        DisplaySelection::Single(display_id) => {
            if all_at_once {
                ordered_preferred_ids.to_vec()
            } else {
                vec![display_id]
            }
        }
    };
    if desired.is_empty() || subscription.matches(&desired, ordered_preferred_ids) {
        return None;
    }
    Some(desired)
}

/// Returns `true` when every awaited display id has an arrived first frame.
pub fn switch_ready(wait_displays: &[u32], arrived: &[u32]) -> bool {
    wait_displays
        .iter()
        .all(|display_id| arrived.contains(display_id))
}

/// Adjusts a selection after hotplug or reconciliation changed the usable display ids.
///
/// Returns `None` when the selection is still valid (or is the wall); returns the replacement
/// single display, or the wall when no preferred display remains.
pub fn reconcile_selection_on_topology(
    selection: DisplaySelection,
    usable_ordered_ids: &[u32],
) -> Option<DisplaySelection> {
    match selection {
        DisplaySelection::Wall => None,
        DisplaySelection::Single(display_id) if usable_ordered_ids.contains(&display_id) => None,
        DisplaySelection::Single(_) => Some(
            usable_ordered_ids
                .first()
                .copied()
                .map(DisplaySelection::Single)
                .unwrap_or(DisplaySelection::Wall),
        ),
    }
}

/// Assigns one local monitor slot to each remote display for satellite window placement.
///
/// Mapping-report entries are preferred: a remote `applied.display_id` is bound to the local
/// monitor whose `(left, top, width, height)` matches the report entry's requested client
/// geometry, which stays correct with negative virtual-desktop origins and with fewer local
/// monitors than remote screens. Unmapped displays (or reports whose geometry no longer matches
/// after a local hotplug) take the first unused monitor and wrap modulo the monitor count.
pub fn satellite_monitor_slots(
    displays: &[DisplayDescriptor],
    local_monitors: &[(i32, i32, u32, u32)],
    report: Option<&DisplayMappingReport>,
) -> Vec<usize> {
    let monitor_count = local_monitors.len();
    if monitor_count == 0 {
        return (0..displays.len()).collect();
    }
    let mut slots: Vec<Option<usize>> = vec![None; displays.len()];
    let mut used = vec![false; monitor_count];
    if let Some(report) = report {
        for (display_index, slot) in slots.iter_mut().enumerate() {
            let display_id = displays[display_index].display_id;
            let Some(entry) = report.entries.iter().find(|entry| {
                entry.status != DisplayMappingStatus::Failed
                    && entry
                        .applied
                        .as_ref()
                        .is_some_and(|applied| applied.display_id == display_id)
            }) else {
                continue;
            };
            if let Some(monitor_index) =
                local_monitors
                    .iter()
                    .position(|&(left, top, width, height)| {
                        left == entry.requested.desktop_x
                            && top == entry.requested.desktop_y
                            && width == entry.requested.width
                            && height == entry.requested.height
                    })
            {
                *slot = Some(monitor_index);
                used[monitor_index] = true;
            }
        }
    }
    let mut next_free = 0usize;
    for (display_index, slot) in slots.iter_mut().enumerate() {
        if slot.is_some() {
            continue;
        }
        while next_free < monitor_count && used[next_free] {
            next_free += 1;
        }
        let chosen = if next_free < monitor_count {
            let chosen = next_free;
            next_free += 1;
            chosen
        } else {
            display_index % monitor_count
        };
        used[chosen] = true;
        *slot = Some(chosen);
    }
    slots.into_iter().map(|slot| slot.unwrap_or(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use prismadesk_proto::{ClientMonitorSpec, DisplayMappingEntry, DisplayTopology};

    fn descriptor(
        display_id: u32,
        is_primary: bool,
        is_seamless_sandbox: bool,
        desktop_x: i32,
        desktop_y: i32,
        width: u32,
        height: u32,
    ) -> DisplayDescriptor {
        DisplayDescriptor {
            display_id,
            name: format!("DISPLAY{display_id}"),
            gpu_adapter_name: "test".into(),
            is_primary,
            is_virtual_idd: false,
            is_seamless_sandbox,
            desktop_x,
            desktop_y,
            width,
            height,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        }
    }

    fn topology(displays: Vec<DisplayDescriptor>) -> DisplayTopology {
        DisplayTopology {
            displays,
            privacy_blank_screen: false,
        }
    }

    fn spec(
        display_index: u32,
        desktop_x: i32,
        desktop_y: i32,
        width: u32,
        height: u32,
    ) -> ClientMonitorSpec {
        ClientMonitorSpec {
            display_index,
            desktop_x,
            desktop_y,
            width,
            height,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            is_primary: display_index == 0,
        }
    }

    #[test]
    fn signed_spatial_order_drives_menu_and_hotkey_slot_numbers() {
        // Three remote screens with a negative-origin screen and an excluded sandbox display.
        let topo = topology(vec![
            descriptor(40, false, false, 1920, 0, 1920, 1080),
            descriptor(10, false, false, 0, 0, 2560, 1440),
            descriptor(30, false, true, -3840, 0, 1280, 720), // seamless sandbox
            descriptor(20, true, false, -1920, -1080, 1920, 1080),
        ]);
        let preferred = vec![40, 10, 20, 30];
        let ordered = ordered_preferred_displays(&topo, &preferred);
        assert_eq!(
            ordered.iter().map(|d| d.display_id).collect::<Vec<_>>(),
            vec![20, 10, 40],
            "sorted by signed (desktop_y, desktop_x) and sandbox filtered"
        );
        let ids = ordered_preferred_ids(&topo, &preferred);
        assert_eq!(ids, vec![20, 10, 40]);

        // The menu item #2 and hotkey 2 resolve through the same ordered id list.
        assert_eq!(selection_for_slot(&ids, 0), Some(DisplaySelection::Wall));
        assert_eq!(
            selection_for_slot(&ids, 2),
            Some(DisplaySelection::Single(10))
        );
        assert_eq!(selection_for_slot(&ids, 4), None);
        assert_eq!(
            wait_displays_for(DisplaySelection::Single(10), &ids),
            vec![10]
        );
        assert_eq!(
            wait_displays_for(DisplaySelection::Wall, &ids),
            vec![20, 10, 40]
        );
    }

    #[test]
    fn menu_and_hotkey_share_identical_subscription_and_target_plans() {
        let topo = topology(vec![
            descriptor(10, true, false, 0, 0, 1920, 1080),
            descriptor(20, false, false, 1920, 0, 1920, 1080),
            descriptor(30, false, false, -1920, 0, 1920, 1080),
        ]);
        let ids = ordered_preferred_ids(&topo, &[10, 20, 30]);
        assert_eq!(ids, vec![30, 10, 20]);

        // Slot 2 -> second spatially ordered display (id 10).
        let hotkey_slot2 = selection_for_slot(&ids, 2).unwrap();
        let menu_slot2 = DisplaySelection::Single(ids[1]);
        assert_eq!(hotkey_slot2, menu_slot2);
        let wall_subscription = DisplaySubscription::All;
        let single_subscription = DisplaySubscription::from_active_ids([10]);
        assert_eq!(
            switch_subscription(hotkey_slot2, false, &ids, &wall_subscription),
            Some(vec![10]),
            "single mode narrows a full-wall subscription down to the selected display"
        );
        assert_eq!(
            switch_subscription(hotkey_slot2, false, &ids, &single_subscription),
            None
        );
        assert_eq!(
            switch_subscription(
                hotkey_slot2,
                false,
                &ids,
                &DisplaySubscription::from_active_ids([20])
            ),
            Some(vec![10])
        );
        // Simultaneous wall mode single selection focuses one tile but still needs all preferred
        // ids, resubscribing when the actual subscription is missing a hotplugged display.
        assert_eq!(
            switch_subscription(hotkey_slot2, true, &ids, &wall_subscription),
            None
        );
        assert_eq!(
            switch_subscription(
                hotkey_slot2,
                true,
                &ids,
                &DisplaySubscription::from_active_ids([30, 10])
            ),
            Some(vec![30, 10, 20])
        );

        // Slot 0 -> wall restores every preferred display in the same order.
        let wall = selection_for_slot(&ids, 0).unwrap();
        assert_eq!(wall, DisplaySelection::Wall);
        assert_eq!(
            switch_subscription(wall, false, &ids, &single_subscription),
            Some(vec![30, 10, 20])
        );
        assert_eq!(
            switch_subscription(wall, true, &ids, &single_subscription),
            Some(vec![30, 10, 20])
        );
        assert_eq!(
            switch_subscription(wall, true, &ids, &wall_subscription),
            None
        );
        assert_eq!(
            switch_subscription(wall, false, &[], &single_subscription),
            None,
            "an empty preferred display set never emits a subscription"
        );
    }

    #[test]
    fn subscription_diff_resubscribes_when_actual_set_differs_from_desired_set() {
        let preferred = [10, 20, 30];
        let actual = DisplaySubscription::from_active_ids([10, 20]);
        assert!(actual.matches(&[20, 10], &preferred));
        assert!(!actual.matches(&[10, 20, 30], &preferred));
        assert!(!actual.matches(&[20], &preferred));
        assert!(DisplaySubscription::All.matches(&[10, 20, 30], &preferred));
        assert!(
            !DisplaySubscription::All.matches(&[10], &preferred),
            "narrowing from the implicit full subscription to one display is a real diff"
        );
        assert_eq!(DisplaySubscription::from_active_ids([]), DisplaySubscription::All);

        // Hotplug added display 30 while the host still streams only [10, 20].
        assert_eq!(
            switch_subscription(DisplaySelection::Wall, true, &preferred, &actual),
            Some(vec![10, 20, 30])
        );
        // Simultaneous wall mode single focus must also resubscribe when 30 is missing.
        assert_eq!(
            switch_subscription(DisplaySelection::Single(10), true, &preferred, &actual),
            Some(vec![10, 20, 30])
        );
        // Single mode narrows a wider real subscription down to the selected display.
        assert_eq!(
            switch_subscription(DisplaySelection::Single(20), false, &preferred, &actual),
            Some(vec![20])
        );
        // A single selection that already matches the real subscription emits nothing.
        let single = DisplaySubscription::from_active_ids([20]);
        assert_eq!(
            switch_subscription(DisplaySelection::Single(20), false, &preferred, &single),
            None
        );
        assert_eq!(
            switch_subscription(DisplaySelection::Single(30), false, &preferred, &actual),
            Some(vec![30])
        );
        // Wall mode skips a resubscribe when the host already streams the identical full set,
        // including single-focus mode on a one-display host.
        let full = DisplaySubscription::from_active_ids(preferred);
        assert_eq!(
            switch_subscription(DisplaySelection::Wall, false, &preferred, &full),
            None
        );
        assert_eq!(
            switch_subscription(
                DisplaySelection::Single(10),
                false,
                &[10],
                &DisplaySubscription::All
            ),
            None
        );
    }

    #[test]
    fn mapped_subset_of_three_remote_screens_for_two_local_monitors_keeps_slot_order() {
        // Host topology has three remote screens; reconciliation mapped only 2 onto local screens.
        let topo = topology(vec![
            descriptor(11, false, false, -1920, 0, 1920, 1080),
            descriptor(12, true, false, 0, 0, 2560, 1440),
            descriptor(13, false, false, 2560, 0, 1920, 1080),
        ]);
        let mapped = vec![13, 11];
        let ids = ordered_preferred_ids(&topo, &mapped);
        assert_eq!(ids, vec![11, 13]);
        assert_eq!(
            selection_for_slot(&ids, 2),
            Some(DisplaySelection::Single(13))
        );
        assert_eq!(
            wait_displays_for(DisplaySelection::Wall, &ids),
            vec![11, 13]
        );
    }

    #[test]
    fn initial_single_display_prefers_primary_non_sandbox_then_spatial_first() {
        let with_primary = topology(vec![
            descriptor(10, false, false, 1920, 0, 1920, 1080),
            descriptor(20, true, false, 0, 0, 1920, 1080),
            descriptor(30, true, true, 0, 0, 1280, 720),
        ]);
        assert_eq!(initial_single_display(&with_primary), Some(20));

        let no_primary = topology(vec![
            descriptor(10, false, false, 1920, 0, 1920, 1080),
            descriptor(20, false, false, -1920, 0, 1920, 1080),
        ]);
        assert_eq!(initial_single_display(&no_primary), Some(20));

        let sandbox_only = topology(vec![descriptor(30, true, true, 0, 0, 1280, 720)]);
        assert_eq!(initial_single_display(&sandbox_only), None);
    }

    #[test]
    fn pending_switch_pauses_input_until_first_frame_and_completes() {
        let t0 = Instant::now();
        let mut state =
            DisplaySwitchState::with_timeout(DisplaySelection::Single(10), Duration::from_secs(3));
        let start = state.start(DisplaySelection::Single(20), vec![20], &[10], true, t0);
        assert_eq!(start, SwitchStart::Waiting);
        assert!(state.is_switching());
        assert!(state.is_input_paused());
        assert_eq!(state.pending_target(), Some(DisplaySelection::Single(20)));

        // Old display frames do not complete the switch.
        assert_eq!(
            state.observe(&[10], t0 + Duration::from_millis(500)),
            SwitchOutcome::StillSwitching
        );
        assert!(state.is_input_paused());

        // Target first frame arrives -> completed and input resumes.
        assert_eq!(
            state.observe(&[10, 20], t0 + Duration::from_millis(900)),
            SwitchOutcome::Completed {
                target: DisplaySelection::Single(20)
            }
        );
        assert!(!state.is_switching());
        assert!(!state.is_input_paused());
        assert_eq!(state.confirmed(), DisplaySelection::Single(20));
        assert_eq!(
            state.observe(&[20], t0 + Duration::from_secs(4)),
            SwitchOutcome::Idle
        );
    }

    #[test]
    fn pending_switch_times_out_and_restores_previous_selection() {
        let t0 = Instant::now();
        let mut state =
            DisplaySwitchState::with_timeout(DisplaySelection::Single(10), Duration::from_secs(3));
        state.start(DisplaySelection::Wall, vec![10, 20], &[10], true, t0);
        assert_eq!(
            state.observe(&[10], t0 + Duration::from_millis(2999)),
            SwitchOutcome::StillSwitching
        );
        assert_eq!(
            state.observe(&[10], t0 + Duration::from_secs(3)),
            SwitchOutcome::TimedOut {
                target: DisplaySelection::Wall,
                restore: DisplaySelection::Single(10),
                resubscribe: true,
            }
        );
        assert!(!state.is_switching());
        assert!(!state.is_input_paused());
        assert_eq!(state.confirmed(), DisplaySelection::Single(10));
    }

    #[test]
    fn switch_to_already_decoded_target_does_not_pause_and_replacement_keeps_original_restore() {
        let t0 = Instant::now();
        let mut state = DisplaySwitchState::new(DisplaySelection::Single(10));
        assert_eq!(
            state.start(DisplaySelection::Wall, vec![10, 20], &[10, 20], true, t0),
            SwitchStart::Ready
        );
        assert!(!state.is_switching());
        assert_eq!(state.confirmed(), DisplaySelection::Wall);

        // Replacing a pending target keeps the original confirmed selection for timeout restore.
        let mut state =
            DisplaySwitchState::with_timeout(DisplaySelection::Single(10), Duration::from_secs(3));
        state.start(DisplaySelection::Single(20), vec![20], &[], true, t0);
        state.start(DisplaySelection::Single(30), vec![30], &[], false, t0);
        assert_eq!(
            state.observe(&[], t0 + Duration::from_secs(3)),
            SwitchOutcome::TimedOut {
                target: DisplaySelection::Single(30),
                restore: DisplaySelection::Single(10),
                resubscribe: false,
            }
        );
    }

    #[test]
    fn hotplug_reconcile_keeps_live_selection_and_falls_back_spatially() {
        let ids = vec![30, 10, 20];
        assert_eq!(
            reconcile_selection_on_topology(DisplaySelection::Single(10), &ids),
            None
        );
        assert_eq!(
            reconcile_selection_on_topology(DisplaySelection::Wall, &[]),
            None
        );
        assert_eq!(
            reconcile_selection_on_topology(DisplaySelection::Single(20), &[30, 10]),
            Some(DisplaySelection::Single(30))
        );
        assert_eq!(
            reconcile_selection_on_topology(DisplaySelection::Single(20), &[]),
            Some(DisplaySelection::Wall)
        );
    }

    #[test]
    fn satellite_slots_prefer_mapping_report_geometry_with_negative_origins_and_hotplug_fallback() {
        let displays = vec![
            descriptor(102, true, false, 0, 0, 2560, 1440),
            descriptor(101, false, false, -1920, 0, 1920, 1080),
            descriptor(103, false, false, 2560, 0, 1920, 1080),
        ];
        // Local monitors sorted by (left, top): monitor 0 is the negative-origin left screen,
        // monitor 1 is the primary screen.
        let monitors = vec![(-1920, 0, 1920, 1080), (0, 0, 2560, 1440)];
        let report = DisplayMappingReport {
            request_id: 9,
            entries: vec![
                DisplayMappingEntry {
                    display_index: 0,
                    requested: spec(0, 0, 0, 2560, 1440),
                    applied: Some(displays[0].clone()),
                    status: DisplayMappingStatus::Exact,
                    detail: String::new(),
                },
                DisplayMappingEntry {
                    display_index: 1,
                    requested: spec(1, -1920, 0, 1920, 1080),
                    applied: Some(displays[1].clone()),
                    status: DisplayMappingStatus::Degraded,
                    detail: String::new(),
                },
            ],
        };

        // Display 102 must bind to local monitor 1 (primary geometry) and display 101 to monitor
        // 0, regardless of their order in the satellite slice.
        let slots = satellite_monitor_slots(&displays, &monitors, Some(&report));
        assert_eq!(slots, vec![1, 0, 0]);

        // Without a report, slots follow slice order modulo local monitor count.
        assert_eq!(
            satellite_monitor_slots(&displays, &monitors, None),
            vec![0, 1, 0]
        );

        // Local hotplug removed the primary monitor: the old report geometry no longer matches
        // and placement falls back without panicking.
        let remaining = vec![(-1920, 0, 1920, 1080)];
        assert_eq!(
            satellite_monitor_slots(&displays, &remaining, Some(&report)),
            vec![0, 0, 0]
        );
        // No local monitors (non-Windows or headless) keeps deterministic slice slots.
        assert_eq!(
            satellite_monitor_slots(&displays, &[], Some(&report)),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn initial_single_then_slot_2_and_slot_0_keep_subscription_frames_and_input_in_sync() {
        let topo = topology(vec![
            descriptor(10, true, false, -1920, 0, 2560, 1440),
            descriptor(20, false, false, 0, 0, 1920, 1080),
            descriptor(30, false, false, 2560, 0, 1920, 1080),
        ]);
        let preferred = vec![30, 10, 20];
        let ids = ordered_preferred_ids(&topo, &preferred);
        assert_eq!(ids, vec![10, 20, 30]);

        // Initial single-screen selection is the primary display with input active.
        let initial_id = initial_single_display(&topo).unwrap();
        assert_eq!(initial_id, 10);
        let t0 = Instant::now();
        let mut state = DisplaySwitchState::with_timeout(
            DisplaySelection::Single(initial_id),
            Duration::from_secs(3),
        );
        assert!(!state.is_input_paused());

        // Both the layout menu and hotkey 2 resolve to the secondary display in spatial order.
        let slot2 = selection_for_slot(&ids, 2).unwrap();
        assert_eq!(slot2, DisplaySelection::Single(20));
        let slot2_sub = switch_subscription(
            slot2,
            false,
            &ids,
            &DisplaySubscription::from_active_ids([10]),
        );
        assert_eq!(slot2_sub, Some(vec![20]));
        assert_eq!(
            state.start(
                slot2,
                wait_displays_for(slot2, &ids),
                &[10],
                slot2_sub.is_some(),
                t0
            ),
            SwitchStart::Waiting
        );
        assert!(state.is_input_paused());
        // The old display's frame must not complete the switch; the target's first frame does.
        assert_eq!(
            state.observe(&[10], t0 + Duration::from_millis(50)),
            SwitchOutcome::StillSwitching
        );
        assert_eq!(
            state.observe(&[10, 20], t0 + Duration::from_millis(120)),
            SwitchOutcome::Completed { target: slot2 }
        );
        assert!(!state.is_input_paused());
        assert_eq!(state.confirmed(), DisplaySelection::Single(20));

        // Hotkey 0 restores the wall: subscription covers every preferred display in slot order
        // and input waits until all wall tracks have produced a frame.
        let wall = selection_for_slot(&ids, 0).unwrap();
        assert_eq!(wall, DisplaySelection::Wall);
        let wall_sub = switch_subscription(
            wall,
            false,
            &ids,
            &DisplaySubscription::from_active_ids([20]),
        );
        assert_eq!(wall_sub, Some(ids.clone()));
        assert_eq!(
            state.start(
                wall,
                wait_displays_for(wall, &ids),
                &[10, 20],
                wall_sub.is_some(),
                t0 + Duration::from_millis(200)
            ),
            SwitchStart::Waiting
        );
        assert!(state.is_input_paused());
        assert_eq!(
            state.observe(&[10, 20], t0 + Duration::from_secs(1)),
            SwitchOutcome::StillSwitching
        );
        assert_eq!(
            state.observe(&[10, 20, 30], t0 + Duration::from_secs(2)),
            SwitchOutcome::Completed {
                target: DisplaySelection::Wall
            }
        );
        assert!(!state.is_input_paused());
        assert_eq!(state.confirmed(), DisplaySelection::Wall);
    }
}
