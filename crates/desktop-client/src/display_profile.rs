//! Per-screen overrides for the host display modes requested by the controller.

use std::collections::BTreeMap;
use std::ops::RangeInclusive;

use prismadesk_proto::ClientMonitorSpec;
use serde::{Deserialize, Serialize};

use crate::config::SessionLaunchMode;
use crate::local_displays::{LocalDisplay, LocalDisplayBounds, compute_pixel_desktop_positions};

/// Settings for one remote desktop. A manual match also uses these overrides.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DisplayProfile {
    /// Request a match immediately after connecting.
    pub auto_match: bool,
    /// Overrides keyed by the local system display identifier, independent of layout order.
    pub monitors: BTreeMap<String, MonitorMode>,
    /// 单设备连接后的启动呈现模式覆盖；为 `None` 时跟随全局设置。
    pub launch_mode: Option<SessionLaunchMode>,
}

/// Each unspecified setting follows the corresponding local display.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MonitorMode {
    /// Requested host refresh rate, independent of the video frame rate cap.
    pub refresh_hz: Option<u16>,
    /// Requested desktop size in pixels, as `[width, height]`.
    pub resolution: Option<[u32; 2]>,
    /// Requested host scaling percentage.
    pub dpi_scale_percent: Option<u16>,
}

impl MonitorMode {
    // Keep custom settings within the host display reconciler's validate_geometry limits.
    pub const REFRESH_HZ: RangeInclusive<u16> = 24..=360;
    pub const WIDTH: RangeInclusive<u32> = 640..=7680;
    pub const HEIGHT: RangeInclusive<u32> = 480..=4320;
    pub const DPI_SCALE_PERCENT: RangeInclusive<u16> = 100..=400;

    fn validated(self) -> Self {
        Self {
            refresh_hz: self.refresh_hz.filter(|hz| Self::REFRESH_HZ.contains(hz)),
            resolution: self
                .resolution
                .filter(|[w, h]| Self::WIDTH.contains(w) && Self::HEIGHT.contains(h)),
            dpi_scale_percent: self
                .dpi_scale_percent
                .filter(|dpi| Self::DPI_SCALE_PERCENT.contains(dpi)),
        }
    }
}

impl DisplayProfile {
    /// Discard invalid fields and empty entries, retaining settings for unplugged monitors.
    pub fn normalize(&mut self) {
        self.monitors.retain(|_, mode| {
            *mode = mode.validated();
            *mode != MonitorMode::default()
        });
    }

    /// Return the usable overrides for this local display.
    pub fn mode(&self, device_key: &str) -> MonitorMode {
        self.monitors
            .get(device_key)
            .copied()
            .unwrap_or_default()
            .validated()
    }

    /// Build a complete match request. Only custom values are bounded, never OS-reported modes.
    pub fn specs(&self, local: &[LocalDisplay]) -> Vec<ClientMonitorSpec> {
        let mut specs = Vec::with_capacity(local.len());
        let mut resized = false;
        for display in local {
            let mode = self.mode(&display.device_key);
            let native = [display.width, display.height];
            let [width, height] = mode.resolution.unwrap_or(native);
            resized |= [width, height] != native;
            specs.push(ClientMonitorSpec {
                display_index: display.display_index,
                desktop_x: display.desktop_x,
                desktop_y: display.desktop_y,
                width,
                height,
                refresh_hz: mode.refresh_hz.unwrap_or(display.refresh_hz),
                dpi_scale_percent: mode.dpi_scale_percent.unwrap_or(display.dpi_scale_percent),
                is_primary: display.is_primary,
            });
        }
        if resized {
            // Preserve adjacency using the original desktop as logical bounds and the
            // requested resolutions as pixel sizes. A refresh-only edit never moves a screen.
            let bounds: Vec<_> = local
                .iter()
                .zip(&specs)
                .enumerate()
                .map(|(i, (display, spec))| LocalDisplayBounds {
                    display_id: display.display_index,
                    origin_x: f64::from(display.desktop_x),
                    origin_y: f64::from(display.desktop_y),
                    logical_width: f64::from(display.width),
                    logical_height: f64::from(display.height),
                    pixel_width: spec.width,
                    pixel_height: spec.height,
                    safe_top_inset_pt: 0.0,
                    is_primary: display.is_primary,
                    os_monitor_index: i,
                })
                .collect();
            for (spec, position) in specs
                .iter_mut()
                .zip(compute_pixel_desktop_positions(&bounds))
            {
                (spec.desktop_x, spec.desktop_y) = position;
            }
        }
        specs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(index: u32, x: i32) -> LocalDisplay {
        LocalDisplay {
            device_key: format!("panel-{index}"),
            display_index: index,
            desktop_x: x,
            desktop_y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 59,
            dpi_scale_percent: 125,
            is_primary: index == 0,
        }
    }

    fn panel(profile: &mut DisplayProfile, index: u32) -> &mut MonitorMode {
        profile
            .monitors
            .entry(format!("panel-{index}"))
            .or_default()
    }

    #[test]
    fn refresh_only_keeps_signed_layout_and_matches_by_device_key() {
        let portrait = LocalDisplay {
            width: 1080,
            height: 1920,
            desktop_y: -149,
            ..display(1, -1080)
        };
        let local = [portrait, display(0, 0)];
        let mut profile = DisplayProfile::default();
        panel(&mut profile, 0).refresh_hz = Some(144);
        panel(&mut profile, 1).refresh_hz = Some(75);
        panel(&mut profile, 2).refresh_hz = Some(240);
        let specs = profile.specs(&local);
        assert_eq!(specs.len(), 2);
        assert_eq!((specs[0].refresh_hz, specs[1].refresh_hz), (75, 144));
        assert_eq!((specs[0].desktop_x, specs[0].desktop_y), (-1080, -149));
        assert_eq!((specs[0].width, specs[0].height), (1080, 1920));
        assert_eq!(specs[0].dpi_scale_percent, 125);
        assert!(!specs[0].is_primary && specs[1].is_primary);
    }

    #[test]
    fn reordering_monitors_preserves_the_target_of_a_saved_mode() {
        let mut profile = DisplayProfile::default();
        panel(&mut profile, 1).refresh_hz = Some(120);
        let mut local = [display(0, 0), display(1, 1920)];
        assert_eq!(profile.specs(&local)[1].refresh_hz, 120);
        let [primary, second] = &mut local;
        std::mem::swap(&mut primary.device_key, &mut second.device_key);
        let specs = profile.specs(&local);
        assert_eq!((specs[0].display_index, specs[0].refresh_hz), (0, 120));
        assert_eq!((specs[1].display_index, specs[1].refresh_hz), (1, 59));
    }

    #[test]
    fn resized_monitors_stay_flush_on_both_sides_of_primary() {
        let local = [display(0, 0), display(1, -1920), display(2, 1920)];
        let mut profile = DisplayProfile::default();
        panel(&mut profile, 0).resolution = Some([3840, 2160]);
        panel(&mut profile, 1).resolution = Some([1440, 2560]);
        panel(&mut profile, 2).dpi_scale_percent = Some(150);
        let specs = profile.specs(&local);
        assert_eq!((specs[0].desktop_x, specs[0].desktop_y), (0, 0));
        assert_eq!((specs[1].desktop_x, specs[1].height), (-1440, 2560));
        assert_eq!(
            (specs[2].desktop_x, specs[2].dpi_scale_percent),
            (3840, 150)
        );
        assert!(specs.iter().all(|spec| spec.refresh_hz == 59));
    }

    #[test]
    fn invalid_overrides_fall_back_individually_without_clamping_native_modes() {
        let local = [LocalDisplay {
            refresh_hz: 480,
            ..display(0, 0)
        }];
        let mut profile: DisplayProfile = serde_json::from_str(
            r#"{
            "auto_match": true,
            "monitors": {
                "panel-0": {"refresh_hz": 361, "resolution": [640, 479], "dpi_scale_percent": 200},
                "panel-1": {"refresh_hz": 23, "dpi_scale_percent": 401},
                "panel-2": {},
                "panel-3": {"refresh_hz": 24, "resolution": [7680, 4320]}
            }
        }"#,
        )
        .unwrap();
        let specs = profile.specs(&local);
        assert_eq!(specs[0].refresh_hz, 480);
        assert_eq!((specs[0].width, specs[0].height), (1920, 1080));
        assert_eq!(specs[0].dpi_scale_percent, 200);
        profile.normalize();
        assert!(profile.auto_match);
        assert_eq!(profile.monitors.len(), 2);
        assert_eq!(profile.mode("panel-3").refresh_hz, Some(24));
        assert_eq!(profile.mode("panel-3").resolution, Some([7680, 4320]));
        assert_eq!(profile.specs(&local), specs);
        let json = serde_json::to_string(&profile).unwrap();
        assert_eq!(
            serde_json::from_str::<DisplayProfile>(&json).unwrap(),
            profile
        );
    }
}
