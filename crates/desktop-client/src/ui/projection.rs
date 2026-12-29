//! The same per-monitor editor is used before connecting and on a live desktop.

use super::{DesktopApp, SessionId, ViewerSession, config};
use crate::config::{AppConfig, SessionLaunchMode};
use crate::display_profile::{DisplayProfile, MonitorMode};
use crate::local_displays::{LocalDisplay, enumerate_local_displays};
use prismadesk_client_core::SessionConnectionState;
use prismadesk_proto::{DisplayMappingEntry, DisplayMappingReport, DisplayMappingStatus};
use std::time::{Duration, Instant};

pub(super) struct Editor {
    /// None edits the settings page draft. Otherwise only this device's entry is saved.
    device: Option<String>,
    session: Option<SessionId>,
    title: String,
    inherit: bool,
    profile: DisplayProfile,
    screens: Result<Vec<LocalDisplay>, String>,
    submitted: Option<(u64, Instant)>,
    error: Option<String>,
}

#[derive(PartialEq)]
enum Action {
    None,
    Cancel,
    Save,
    Apply,
}

impl Editor {
    pub(super) fn defaults(cfg: &AppConfig) -> Self {
        let mut profile = cfg.default_display_profile();
        profile.launch_mode = Some(cfg.session_launch_mode);
        Self {
            device: None,
            session: None,
            title: "默认投射设置".into(),
            inherit: false,
            profile,
            screens: enumerate_local_displays(),
            submitted: None,
            error: None,
        }
    }

    pub(super) fn device(
        cfg: &AppConfig,
        key: &str,
        label: &str,
        session: Option<SessionId>,
    ) -> Self {
        let name = if label.trim().is_empty() { key } else { label };
        Self {
            device: Some(key.to_owned()),
            session,
            title: format!("投射设置 · {name}"),
            inherit: !cfg.device_display_profiles.contains_key(key),
            profile: cfg.display_profile(key),
            ..Self::defaults(cfg)
        }
    }

    fn write_to(&self, cfg: &mut AppConfig) {
        if let Some(key) = &self.device {
            if self.inherit {
                cfg.device_display_profiles.remove(key);
            } else {
                cfg.device_display_profiles
                    .insert(key.clone(), self.profile.clone());
            }
        } else {
            cfg.match_client_resolution = self.profile.auto_match;
            cfg.display_modes = self.profile.monitors.clone();
            if let Some(mode) = self.profile.launch_mode {
                cfg.session_launch_mode = mode;
            }
        }
    }

    fn controls(
        &mut self,
        ui: &mut egui::Ui,
        cfg: &AppConfig,
        live: Option<&ViewerSession>,
        mut report: Option<&DisplayMappingReport>,
        waiting: bool,
    ) {
        if self.device.is_some() {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .selectable_value(&mut self.inherit, true, "使用默认设置")
                    .clicked()
                {
                    self.profile = cfg.default_display_profile();
                }
                ui.selectable_value(&mut self.inherit, false, "自定义");
                ui.small("修改参数会为此设备单独保存。");
            });
        }
        let before = self.profile.clone();
        ui.checkbox(&mut self.profile.auto_match, "连接时自动匹配本机屏幕");
        if !self.profile.auto_match {
            ui.small("连接时保留远端布局。可在会话中手动匹配，立即应用以下参数。");
        }
        ui.horizontal_wrapped(|ui| {
            ui.label("连接后启动视图");
            let selected = self
                .profile
                .launch_mode
                .map_or("跟随全局默认", SessionLaunchMode::label);
            egui::ComboBox::from_id_salt("projection-launch-mode")
                .selected_text(selected)
                .show_ui(ui, |ui| {
                    if self.device.is_some() {
                        ui.selectable_value(&mut self.profile.launch_mode, None, "跟随全局默认");
                    }
                    for mode in SessionLaunchMode::ALL {
                        ui.selectable_value(
                            &mut self.profile.launch_mode,
                            Some(mode),
                            mode.label(),
                        )
                        .on_hover_text(mode.description());
                    }
                });
        });
        ui.horizontal_wrapped(|ui| {
            ui.strong("被控端显示参数");
            if ui.small_button("重新检测").clicked() {
                self.screens = enumerate_local_displays();
                report = None;
            }
            if ui.small_button("全部跟随本机").clicked() {
                self.profile.monitors.clear();
            }
        });
        match &self.screens {
            Err(err) => {
                ui.colored_label(
                    ui.visuals().error_fg_color,
                    format!("无法读取本机屏幕 · {err}"),
                );
            }
            Ok(screens) => {
                for display in screens {
                    ui.push_id(&display.device_key, |ui| {
                        let entry = report.filter(|_| !waiting).and_then(|r| {
                            r.entries
                                .iter()
                                .find(|e| e.display_index == display.display_index)
                        });
                        monitor_row(ui, display, &mut self.profile, screens, entry, live);
                    });
                }
            }
        }
        self.profile.normalize();
        if self.profile != before {
            self.inherit = false;
            self.error = None;
        }
        ui.small(format!(
            "只请求调整被控端。视频帧率另受双方编码、解码和网络限制，本机设置上限为 {} fps。",
            cfg.max_fps
        ));
        if self.device.is_none() {
            ui.small("点「完成」后，请在设置页保存并应用。");
        } else if self.session.is_some() {
            if live.is_none() {
                ui.label("此会话已断开，仍可保存下次使用的设置。");
            } else if live.is_some_and(|v| !v.session.supports_display_reconciliation()) {
                ui.label("此被控端使用旧版协议，不提供逐屏回执。");
            } else if report.is_none() && !waiting {
                ui.label("当前没有有效的逐屏匹配结果。更换本机屏幕后请点「重新检测」。");
            }
        }
    }

    fn show(
        &mut self,
        ctx: &egui::Context,
        cfg: &AppConfig,
        live: Option<&ViewerSession>,
    ) -> Action {
        let report = live.and_then(|v| v.projection_report(self.screens.as_ref().ok()?));
        let waiting = self
            .submitted
            .is_some_and(|(id, _)| id != 0 && !report.as_ref().is_some_and(|r| r.request_id == id));
        let timed_out = waiting
            && self
                .submitted
                .is_some_and(|(_, at)| at.elapsed() > Duration::from_secs(12));
        let modal = egui::Modal::new(egui::Id::unique("projection-settings")).show(ctx, |ui| {
            let size = ctx.content_rect().size();
            ui.set_width((size.x - 48.0).clamp(240.0, 620.0));
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 7.0);
            ui.heading(&self.title);
            ui.separator();
            egui::ScrollArea::vertical()
                .max_height((size.y - 184.0).max(110.0))
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    self.controls(ui, cfg, live, report.as_ref(), waiting);
                });
            ui.separator();
            if let Some(err) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, err);
            } else if live.is_some()
                && let Some((id, _)) = self.submitted
            {
                if id == 0 {
                    ui.label("已保存并发送匹配请求，无法确认实际模式。");
                } else if timed_out {
                    ui.label("已保存，尚未收到有效回执。可以重试。");
                } else if waiting {
                    ui.label("已保存，正在等待被控端确认…");
                } else {
                    ui.label("已收到被控端回执，请查看各屏的实际模式。");
                }
            }
            let mut action = Action::None;
            ui.horizontal_wrapped(|ui| {
                if self.session.is_some()
                    && ui
                        .add_enabled(
                            live.is_some() && self.screens.is_ok() && (!waiting || timed_out),
                            egui::Button::new("保存并立即匹配"),
                        )
                        .on_hover_text("只匹配当前这台设备，断开后请求恢复原布局")
                        .clicked()
                {
                    action = Action::Apply;
                }
                let save = if self.device.is_none() {
                    "完成"
                } else if self.session.is_some() {
                    "仅保存"
                } else {
                    "保存"
                };
                if ui.button(save).clicked() {
                    action = Action::Save;
                }
                if ui
                    .button(if self.submitted.is_some() {
                        "关闭"
                    } else {
                        "取消"
                    })
                    .clicked()
                {
                    action = Action::Cancel;
                }
            });
            action
        });
        if modal.should_close() {
            Action::Cancel
        } else {
            modal.inner
        }
    }
}

fn monitor_row(
    ui: &mut egui::Ui,
    display: &LocalDisplay,
    profile: &mut DisplayProfile,
    screens: &[LocalDisplay],
    entry: Option<&DisplayMappingEntry>,
    live: Option<&ViewerSession>,
) {
    let mut mode = profile.mode(&display.device_key);
    let mut sync_hz = false;
    ui.group(|ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.strong(format!(
                "屏幕 {}{}",
                display.display_index + 1,
                if display.is_primary { " · 主屏" } else { "" }
            ));
            ui.label(format!(
                "本机 {}×{} · {} Hz · {}%",
                display.width, display.height, display.refresh_hz, display.dpi_scale_percent
            ));
            if screens.len() > 1 {
                let label = mode.refresh_hz.map_or_else(
                    || "全部跟随各屏刷新率".into(),
                    |hz| format!("全部设为 {hz} Hz"),
                );
                sync_hz = ui.small_button(label).clicked();
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.label("刷新率 (Hz)");
            ui.selectable_value(&mut mode.refresh_hz, None, "跟随本机");
            for hz in [60, 75, 90, 120, 144, 160, 165, 240] {
                ui.selectable_value(&mut mode.refresh_hz, Some(hz), hz.to_string());
            }
            if let Some(hz) = &mut mode.refresh_hz {
                ui.add(
                    egui::DragValue::new(hz)
                        .range(MonitorMode::REFRESH_HZ)
                        .suffix(" Hz"),
                )
                .on_hover_text("拖动或点击输入 24–360 Hz");
            } else if ui.button("自定义 Hz").clicked() {
                mode.refresh_hz = Some(display.refresh_hz.clamp(
                    *MonitorMode::REFRESH_HZ.start(),
                    *MonitorMode::REFRESH_HZ.end(),
                ));
            }
        });
        if mode.refresh_hz.is_none() && !MonitorMode::REFRESH_HZ.contains(&display.refresh_hz) {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                "本机刷新率超出 Windows 被控端支持的范围，请选择 24–360 Hz。",
            );
        }
        ui.horizontal_wrapped(|ui| {
            ui.label("分辨率");
            let size = |[w, h]: [u32; 2]| format!("{w}×{h}");
            egui::ComboBox::from_id_salt("resolution")
                .width(116.0)
                .selected_text(mode.resolution.map_or_else(|| "跟随本机".into(), size))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut mode.resolution, None, "跟随本机");
                    for [w, h] in [
                        [1280, 720],
                        [1600, 900],
                        [1920, 1080],
                        [1920, 1200],
                        [2560, 1440],
                        [2560, 1600],
                        [3440, 1440],
                        [3840, 2160],
                    ] {
                        let pixels = if display.width < display.height {
                            [h, w]
                        } else {
                            [w, h]
                        };
                        ui.selectable_value(&mut mode.resolution, Some(pixels), size(pixels));
                    }
                });
            ui.label("缩放");
            egui::ComboBox::from_id_salt("scaling")
                .selected_text(
                    mode.dpi_scale_percent
                        .map_or_else(|| "跟随本机".into(), |p| format!("{p}%")),
                )
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut mode.dpi_scale_percent, None, "跟随本机");
                    for dpi in [100, 125, 150, 175, 200, 225, 250, 300, 350, 400] {
                        ui.selectable_value(
                            &mut mode.dpi_scale_percent,
                            Some(dpi),
                            format!("{dpi}%"),
                        );
                    }
                });
            if ui.small_button("重置此屏").clicked() {
                mode = MonitorMode::default();
            }
        });
        if let Some(entry) = entry {
            let fps = live.and_then(|v| {
                let id = u64::from(entry.applied.as_ref()?.display_id);
                v.session
                    .active_track_ids()
                    .into_iter()
                    .filter_map(|tid| v.session.track_config(tid))
                    .find(|t| t.target_id == id)
                    .map(|t| t.target_fps)
            });
            let color = match entry.status {
                DisplayMappingStatus::Exact => ui.visuals().strong_text_color(),
                DisplayMappingStatus::Degraded => ui.visuals().warn_fg_color,
                DisplayMappingStatus::Failed => ui.visuals().error_fg_color,
            };
            ui.colored_label(color, receipt_text(entry, fps))
                .on_hover_text(&entry.detail);
        }
    });
    profile.monitors.insert(display.device_key.clone(), mode);
    if sync_hz {
        for screen in screens {
            profile
                .monitors
                .entry(screen.device_key.clone())
                .or_default()
                .refresh_hz = mode.refresh_hz;
        }
    }
}

fn receipt_text(entry: &DisplayMappingEntry, fps: Option<u16>) -> String {
    let status = match entry.status {
        DisplayMappingStatus::Exact => "精确匹配",
        DisplayMappingStatus::Degraded => "已降级",
        DisplayMappingStatus::Failed => "匹配失败",
    };
    let requested = &entry.requested;
    let mut text = format!(
        "上次请求 {}×{} · {} Hz · {}%　{status}",
        requested.width, requested.height, requested.refresh_hz, requested.dpi_scale_percent
    );
    if let Some(actual) = &entry.applied {
        text.push_str(&format!(
            "\n远端实际 {}×{} · {} Hz · {}%",
            actual.width, actual.height, actual.refresh_hz, actual.dpi_scale_percent
        ));
        if let Some(fps) = fps {
            text.push_str(&format!("　编码目标 {fps} fps"));
        }
    }
    text
}

impl DesktopApp {
    pub(super) fn edit_active_projection(&mut self) {
        let Some(viewer) = self.sessions.get(self.active_session_idx) else {
            return;
        };
        let editor = Editor::device(
            &self.cfg,
            &viewer.remote.display_profile_key(),
            &viewer.label,
            Some(viewer.session_id),
        );
        self.release_captured_modifiers();
        self.projection_editor = Some(editor);
    }

    pub(super) fn draw_projection_editor(&mut self, ctx: &egui::Context) {
        let Some(mut editor) = self.projection_editor.take() else {
            return;
        };
        // Bind the dialog to the originating session, even if a reconnect changes the active tab.
        let live = self
            .sessions
            .iter()
            .find(|v| {
                Some(v.session_id) == editor.session
                    && v.remote.session.stats().state == SessionConnectionState::Connected
            })
            .map(|v| &v.remote);
        let settings = if editor.device.is_none() {
            &self.draft
        } else {
            &self.cfg
        };
        match editor.show(ctx, settings, live) {
            Action::Cancel => return,
            Action::None => {}
            action => {
                if editor.device.is_none() {
                    editor.write_to(&mut self.draft);
                    return;
                }
                let mut updated = self.cfg.clone();
                editor.write_to(&mut updated);
                if let Err(err) = config::save(&updated, &self.cfg_path) {
                    editor.error = Some(format!("保存投射设置失败 · {err}"));
                } else {
                    self.cfg = updated;
                    editor.write_to(&mut self.draft);
                    if action == Action::Save {
                        self.notify("已保存此设备的投射设置", false);
                        return;
                    }
                    if let Some(remote) = live {
                        editor.error = None;
                        match remote.reconcile_local_displays(&editor.profile) {
                            Ok((id, screens)) => {
                                editor.screens = Ok(screens);
                                editor.submitted = Some((id, Instant::now()));
                            }
                            Err(err) => {
                                editor.error = Some(format!("已保存，发送匹配请求失败 · {err}"))
                            }
                        }
                    }
                }
            }
        }
        self.projection_editor = Some(editor);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prismadesk_proto::{DisplayDescriptor, DisplayMappingReport};

    fn screen(index: u32) -> LocalDisplay {
        LocalDisplay {
            device_key: format!("screen-{index}"),
            display_index: index,
            desktop_x: index as i32 * 1920,
            desktop_y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            is_primary: index == 0,
        }
    }

    #[test]
    fn degraded_receipt_distinguishes_requested_actual_and_encoder_rate() {
        let mut specs = DisplayProfile::default().specs(&[screen(0)]);
        specs[0].refresh_hz = 144;
        let mut report = DisplayMappingReport::failed(3, &specs, "unavailable");
        let entry = &mut report.entries[0];
        let text = receipt_text(entry, None);
        assert!(text.contains("匹配失败") && !text.contains("远端实际"));
        entry.status = DisplayMappingStatus::Degraded;
        entry.applied = Some(DisplayDescriptor {
            display_id: 91,
            name: String::new(),
            gpu_adapter_name: String::new(),
            is_primary: true,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x: 0,
            desktop_y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 120,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        });
        let text = receipt_text(entry, Some(60));
        assert!(text.contains("已降级"));
        assert!(text.contains("上次请求 1920×1080 · 144 Hz"));
        assert!(text.contains("远端实际 1920×1080 · 120 Hz"));
        assert!(text.contains("编码目标 60 fps"));
    }

    #[test]
    fn clicking_a_refresh_preset_edits_only_that_screen_and_can_return_to_defaults() {
        // Real egui pointer input, without a native window, display enumeration or host session.
        let ctx = egui::Context::default();
        let mut cfg = AppConfig::default();
        let mut editor = Editor {
            device: Some("office".into()),
            session: None,
            title: "Test".into(),
            inherit: true,
            profile: cfg.default_display_profile(),
            screens: Ok(vec![screen(0), screen(1)]),
            submitted: None,
            error: None,
        };
        let click = |editor: &mut Editor, cfg: &AppConfig, label: &str, nth: usize| {
            let mut frame = |events| {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(960.0, 720.0),
                    )),
                    events,
                    ..Default::default()
                };
                let mut output = ctx.run_ui(input, |ui| {
                    editor.show(ui.ctx(), cfg, None);
                });
                output.textures_delta.clear();
                output.shapes
            };
            frame(vec![]);
            frame(vec![]);
            let pos = frame(vec![])
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.text() == label => {
                        Some(t.visual_bounding_rect().center())
                    }
                    _ => None,
                })
                .nth(nth)
                .expect("visible option");
            for pressed in [true, false] {
                frame(vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ]);
            }
        };
        click(&mut editor, &cfg, "144", 1);
        assert!(!editor.inherit);
        assert_eq!(editor.profile.mode("screen-0").refresh_hz, None);
        assert_eq!(editor.profile.mode("screen-1").refresh_hz, Some(144));
        assert!(cfg.device_display_profiles.is_empty());
        click(&mut editor, &cfg, "全部设为 144 Hz", 0);
        editor.write_to(&mut cfg);
        assert_eq!(
            cfg.display_profile("office").mode("screen-0").refresh_hz,
            Some(144)
        );
        assert!(cfg.display_profile("home").monitors.is_empty());
        click(&mut editor, &cfg, "使用默认设置", 0);
        editor.write_to(&mut cfg);
        assert!(cfg.device_display_profiles.is_empty());
    }
}
