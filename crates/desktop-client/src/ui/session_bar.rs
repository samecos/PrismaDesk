//! 纯净远程会话视图的顶部悬浮连接栏（Connection Bar）与四大交互浮层。
//!
//! 统一窗口内纯净视图与真·全屏沉浸模式的操控体验，移除旧版三排工程工具栏：
//! - `SessionPopover::Sessions`：多会话切换、新建连接、多机同步输入广播开关。
//! - `SessionPopover::ConnectionInfo`：路由/加密、延迟/FPS/码率、无损与降级原因、音频遥测、逐轨 OSD 开关与脱敏报告。
//! - `SessionPopover::Display`：屏幕墙/单屏切换、适应/1:1、多屏纯净投送与呈现模式、匹配本机屏幕。
//! - `SessionPopover::Actions`：系统组合键、剪贴板策略与拉推、释放键鼠捕获。

use std::collections::BTreeMap;
use std::hash::Hash;
use std::sync::atomic::Ordering;
use std::time::Instant;

use egui::{Align2, Color32, CornerRadius, Margin, RichText, Stroke, Vec2};
use prismadesk_client_core::session::SessionStats;
use prismadesk_proto::{
    ClipboardPolicy, ControlMessage, EncodeQualityMode, HostPowerCommand, VideoTrackConfig,
};

use super::display_switch::{self, DisplaySelection};
use super::viewer::bandwidth::{
    BandwidthStatusSnapshot, estimate_wire_mbps, mbps_to_mbytes_per_sec,
};
use super::viewer::connection_recovery::{ConnectionPhase, failure_advice};
use super::viewer::track_metrics::{TrackMetricsSnapshot, redacted_report};
use super::{
    DesktopApp, MonitorLayoutMode, Page, PrivacyModePhase, RecoveryPanelAction, ScaleMode,
    SystemChord, Viewer, apply_display_selection, can_cancel_auto_retry, clipboard_policy_combo,
    collect_viewer_tile_specs, display_mode_label, format_route_tier_badge,
    format_track_metrics_line, humanize_disconnect_reason, pin_bar_top_offset, quality, theme,
};
use crate::config::{
    AppConfig, BandwidthProfile, KeyboardMappingMode, MAX_REMOTE_BANDWIDTH_CAP_MBPS,
    MIN_REMOTE_BANDWIDTH_CAP_MBPS, ProjectionDisplayMode,
};
use crate::input_target::{ControlOwnership, SessionId, WindowInstance};

/// Action clicked on the shared control-ownership capsule shown in main and satellite bars.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OwnershipPillAction {
    Engage,
    Release,
}

/// Renders the shared control-ownership status capsule (`键鼠在 Mac` / `正在控制 ...` / `菜单打开 · 已暂停`).
pub(super) fn draw_control_ownership_pill(
    ui: &mut egui::Ui,
    ownership: ControlOwnership,
    target_label: &str,
    screen_ordinal: usize,
) -> Option<OwnershipPillAction> {
    let mut action = None;
    match ownership {
        ControlOwnership::LocalMac => {
            ui.label(
                RichText::new("键鼠在 Mac")
                    .color(theme::TEXT_SECONDARY)
                    .size(12.0),
            );
            if ui
                .small_button("接管")
                .on_hover_text("将键鼠控制权切换到当前就绪的远端画面（不会发送鼠标点击）")
                .clicked()
            {
                action = Some(OwnershipPillAction::Engage);
            }
        }
        ControlOwnership::RemoteActive(_) => {
            ui.label(
                RichText::new(format!("正在控制 {target_label} · 屏 {screen_ordinal}"))
                    .color(Color32::from_rgb(100, 215, 255))
                    .strong()
                    .size(12.0),
            );
            if ui
                .small_button("交还 Mac")
                .on_hover_text("立即释放所有远端按键并将键鼠交还给 Mac（Ctrl+Alt+Shift+Esc）")
                .clicked()
            {
                action = Some(OwnershipPillAction::Release);
            }
        }
        ControlOwnership::MenuPaused => {
            ui.label(
                RichText::new("菜单打开 · 已暂停")
                    .color(theme::STATUS_WARN)
                    .size(12.0),
            );
            if ui
                .small_button("交还 Mac")
                .on_hover_text("立即取消菜单恢复并把键鼠交还给 Mac（Ctrl+Alt+Shift+Esc）")
                .clicked()
            {
                action = Some(OwnershipPillAction::Release);
            }
        }
    }
    action
}

/// 单屏顶部悬浮栏实时信息快照（主屏与全部副屏共用同一套口径与配色）。
#[derive(Debug, Clone, PartialEq)]
pub(super) struct DisplayRealtimeTelemetry {
    pub screen_label: String,
    pub fps: f32,
    pub rtt_ms: f64,
    pub quality_short: &'static str,
    pub quality_degraded: bool,
    pub quality_summary: String,
    pub degradation_note: Option<String>,
    pub bandwidth_short: String,
    pub is_wan: bool,
    pub wire_budget_kbps: Option<u32>,
    pub video_bitrate_mbps: f32,
    pub est_wire_mbps: f32,
}

impl DisplayRealtimeTelemetry {
    pub(super) fn signal_color(&self) -> Color32 {
        if self.rtt_ms < 25.0 {
            theme::STATUS_ONLINE
        } else if self.rtt_ms < 75.0 {
            theme::STATUS_WARN
        } else {
            theme::STATUS_ERR
        }
    }

    pub(super) fn metrics_text(&self) -> String {
        format!(
            "● {:.0} fps · {:.0}ms · {}{}",
            self.fps,
            self.rtt_ms,
            self.quality_short,
            if self.quality_degraded { " ⚠" } else { "" }
        )
    }

    pub(super) fn hover_tooltip(&self, include_click_hint: bool) -> String {
        let mut lines = Vec::new();
        if !self.screen_label.is_empty() {
            lines.push(format!("当前画面：{}", self.screen_label));
        }
        lines.push(format!(
            "实时帧率：{:.0} fps · RTT：{:.0} ms",
            self.fps, self.rtt_ms
        ));
        lines.push(format!("实际编码：{}", self.quality_summary));
        lines.push(format!(
            "净视频：{:.1} Mbps ({:.2} MB/s) · 估算总上行：{:.1} Mbps ({:.2} MB/s)",
            self.video_bitrate_mbps,
            mbps_to_mbytes_per_sec(self.video_bitrate_mbps),
            self.est_wire_mbps,
            mbps_to_mbytes_per_sec(self.est_wire_mbps),
        ));
        if let Some(note) = &self.degradation_note {
            lines.push(format!("⚠ {note}"));
        }
        if include_click_hint {
            lines.push("点击查看加密链路、画质降级说明、解码与逐轨指标".to_string());
        }
        lines.join("\n")
    }

    pub(super) fn bandwidth_tooltip(&self, interactive: bool) -> String {
        let link = if self.is_wan {
            "广域网 / Tailscale 隧道"
        } else {
            "物理局域网直连"
        };
        let budget = match self.wire_budget_kbps {
            Some(kbps) => format!(
                "{} Mbps（允许 ±50% 弹性波动）",
                (kbps as f32 / 1000.0).round() as u32
            ),
            None => "不限流原画".to_string(),
        };
        let mut lines = vec![
            format!("链路：{link} · 目标：{budget}"),
            format!(
                "净视频实收：{:.1} Mbps ({:.2} MB/s) · 估算总上行：{:.1} Mbps ({:.2} MB/s)",
                self.video_bitrate_mbps,
                mbps_to_mbytes_per_sec(self.video_bitrate_mbps),
                self.est_wire_mbps,
                mbps_to_mbytes_per_sec(self.est_wire_mbps),
            ),
        ];
        if interactive {
            lines.push("点击实时调节目标带宽、4:2:0/4:4:4 真彩与最高 360 fps 刷新率".to_string());
        }
        lines.join("\n")
    }
}

/// 统一顶部悬浮实时信息栏外框样式（主屏与副屏完全一致）。
pub(super) fn session_bar_frame(broadcast_input: bool) -> egui::Frame {
    let border_color = if broadcast_input {
        Color32::from_rgb(255, 190, 64)
    } else {
        Color32::from_rgba_unmultiplied(88, 190, 255, 125)
    };
    egui::Frame::new()
        .fill(Color32::from_rgba_unmultiplied(18, 22, 30, 234))
        .stroke(Stroke::new(
            if broadcast_input { 1.5 } else { 1.0 },
            border_color,
        ))
        .corner_radius(CornerRadius::same(18))
        .inner_margin(Margin::symmetric(10, 6))
}

/// 从单轨指标中提取面向用户的有效实时帧率，避免多轨累加的 `stats.fps` 污染单屏显示。
pub(super) fn effective_track_fps(metrics: &TrackMetricsSnapshot) -> f32 {
    if metrics.submitted.total > 0 {
        metrics.submitted.fps
    } else if metrics.has_present_receipt {
        metrics.presented.fps
    } else {
        metrics.received.fps
    }
}

/// 格式化单屏标签（例如 `屏 #1 (3840×2160)`），自动过滤 `(1, 1)` 等占位分辨率。
pub(super) fn format_display_screen_label(
    ordinal: Option<usize>,
    display_id: u32,
    resolution: Option<(u32, u32)>,
) -> String {
    let num = ordinal.unwrap_or(display_id as usize);
    match resolution.filter(|&(w, h)| w > 1 && h > 1) {
        Some((w, h)) => format!("屏 #{num} ({w}×{h})"),
        None => format!("屏 #{num}"),
    }
}

/// 格式化顶部栏带宽胶囊短标签。
pub(super) fn format_bandwidth_tag(
    profile: BandwidthProfile,
    wire_budget_kbps: Option<u32>,
) -> String {
    match wire_budget_kbps {
        Some(kbps) => {
            let mbps = (kbps as f32 / 1000.0).round() as u32;
            let prefix = if profile == BandwidthProfile::Auto {
                "自动"
            } else {
                ""
            };
            format!("{prefix}{mbps}M")
        }
        None => "原画".to_string(),
    }
}

/// 主屏与副屏统一的隐私遮罩短标签（完整覆盖 6 种回报状态）。
pub(super) fn short_privacy_label(phase: PrivacyModePhase) -> &'static str {
    match phase {
        PrivacyModePhase::Off => "🕶",
        PrivacyModePhase::Pending => "🕶 待确认",
        PrivacyModePhase::Partial => "🕶 部分",
        PrivacyModePhase::Active => "🕶 已遮罩",
        PrivacyModePhase::Failed => "🕶 失败",
        PrivacyModePhase::Unconfirmed => "🕶 未确认",
    }
}

/// 为指定显示器/轨道构造统一实时信息快照。
#[allow(clippy::too_many_arguments)]
pub(super) fn build_display_telemetry_for_track(
    display_id: u32,
    resolution_hint: Option<(u32, u32)>,
    ordered_display_ids: &[u32],
    topology_sizes: &BTreeMap<u32, (u32, u32)>,
    track_metrics: Option<&TrackMetricsSnapshot>,
    track_config: Option<VideoTrackConfig>,
    fallback_track_configs: &[VideoTrackConfig],
    requested_quality: EncodeQualityMode,
    stats: &SessionStats,
    bw_status: &BandwidthStatusSnapshot,
    bandwidth_profile: BandwidthProfile,
    audio_enabled: bool,
    is_single_track_session: bool,
) -> DisplayRealtimeTelemetry {
    let ordinal = ordered_display_ids
        .iter()
        .position(|&id| id == display_id)
        .map(|i| i + 1);
    let resolved_res = resolution_hint
        .filter(|&(w, h)| w > 1 && h > 1)
        .or_else(|| topology_sizes.get(&display_id).copied())
        .filter(|&(w, h)| w > 1 && h > 1);
    let screen_label = format_display_screen_label(ordinal, display_id, resolved_res);
    let fps = track_metrics.map(effective_track_fps).unwrap_or_else(|| {
        if is_single_track_session {
            stats.fps
        } else {
            0.0
        }
    });
    let configs_vec: Vec<VideoTrackConfig>;
    let configs_slice: &[VideoTrackConfig] = match track_config {
        Some(cfg) => {
            configs_vec = vec![cfg];
            &configs_vec
        }
        None => fallback_track_configs,
    };
    let qd = quality::format_track_quality_display(Some(requested_quality), configs_slice);
    let quality_short = short_quality_label(&qd.summary);
    let quality_degraded = qd.degradation_note.is_some();
    let bandwidth_short = format_bandwidth_tag(bandwidth_profile, bw_status.wire_budget_kbps);
    let est_wire_mbps = estimate_wire_mbps(stats.bitrate_mbps, audio_enabled, bw_status.is_wan);

    DisplayRealtimeTelemetry {
        screen_label,
        fps,
        rtt_ms: stats.rtt_ms,
        quality_short,
        quality_degraded,
        quality_summary: qd.summary,
        degradation_note: qd.degradation_note,
        bandwidth_short,
        is_wan: bw_status.is_wan,
        wire_budget_kbps: bw_status.wire_budget_kbps,
        video_bitrate_mbps: stats.bitrate_mbps,
        est_wire_mbps,
    }
}

/// 构造主屏顶部实时信息快照；单屏或投送主屏时直接委托 `build_display_telemetry_for_track`。
pub(super) fn build_main_window_telemetry(
    viewer: &Viewer,
    cfg: &AppConfig,
) -> DisplayRealtimeTelemetry {
    let stats = viewer.remote.session.stats();
    let bw_status = viewer.remote.bandwidth_status(cfg, viewer.audio_enabled);
    let requested_quality = cfg.quality_mode();
    let bandwidth_profile = cfg.bandwidth_profile;
    let topology = viewer.remote.session.topology();
    let (ordered_display_ids, topology_sizes): (Vec<u32>, BTreeMap<u32, (u32, u32)>) =
        match topology.as_ref() {
            Some(topo) => {
                let preferred_ids = viewer.remote.preferred_display_ids(topo);
                let ordered = display_switch::ordered_preferred_displays(topo, &preferred_ids);
                let ids = ordered.iter().map(|d| d.display_id).collect();
                let sizes = topo
                    .displays
                    .iter()
                    .map(|d| (d.display_id, (d.width, d.height)))
                    .collect();
                (ids, sizes)
            }
            None => (Vec::new(), BTreeMap::new()),
        };
    let active_track_ids = viewer.remote.session.active_track_ids();
    let fallback_track_configs: Vec<VideoTrackConfig> = active_track_ids
        .iter()
        .filter_map(|&tid| viewer.remote.session.track_config(tid))
        .collect();
    let is_single_track_session = active_track_ids.len() <= 1;
    let tile_specs = collect_viewer_tile_specs(viewer);

    if tile_specs.len() == 1 {
        let tile = &tile_specs[0];
        let track_metrics = viewer.remote.tracks.track_metrics(tile.track_id);
        let track_config = viewer.remote.session.track_config(tile.track_id);
        return build_display_telemetry_for_track(
            tile.display_id,
            Some((tile.width, tile.height)),
            &ordered_display_ids,
            &topology_sizes,
            track_metrics.as_ref(),
            track_config,
            &fallback_track_configs,
            requested_quality,
            &stats,
            &bw_status,
            bandwidth_profile,
            viewer.audio_enabled,
            is_single_track_session,
        );
    }

    if tile_specs.len() > 1 {
        let mut max_fps: Option<f32> = None;
        let mut wall_configs = Vec::new();
        for tile in &tile_specs {
            if let Some(m) = viewer.remote.tracks.track_metrics(tile.track_id) {
                let fps = effective_track_fps(&m);
                max_fps = Some(max_fps.map_or(fps, |cur| cur.max(fps)));
            }
            if let Some(tc) = viewer.remote.session.track_config(tile.track_id) {
                wall_configs.push(tc);
            }
        }
        let configs_slice = if wall_configs.is_empty() {
            &fallback_track_configs
        } else {
            &wall_configs
        };
        let qd = quality::format_track_quality_display(Some(requested_quality), configs_slice);
        let quality_short = short_quality_label(&qd.summary);
        let bandwidth_short = format_bandwidth_tag(bandwidth_profile, bw_status.wire_budget_kbps);
        let est_wire_mbps =
            estimate_wire_mbps(stats.bitrate_mbps, viewer.audio_enabled, bw_status.is_wan);
        return DisplayRealtimeTelemetry {
            screen_label: format!("屏幕墙 ({}屏)", tile_specs.len()),
            fps: max_fps.unwrap_or(stats.fps),
            rtt_ms: stats.rtt_ms,
            quality_short,
            quality_degraded: qd.degradation_note.is_some(),
            quality_summary: qd.summary,
            degradation_note: qd.degradation_note,
            bandwidth_short,
            is_wan: bw_status.is_wan,
            wire_budget_kbps: bw_status.wire_budget_kbps,
            video_bitrate_mbps: stats.bitrate_mbps,
            est_wire_mbps,
        };
    }

    // 首帧到达前：若主屏已指定投送目标，则先展示其屏号与拓扑分辨率。
    if let Some((root_did, _)) = viewer.root_projected_display {
        return build_display_telemetry_for_track(
            root_did,
            None,
            &ordered_display_ids,
            &topology_sizes,
            None,
            None,
            &fallback_track_configs,
            requested_quality,
            &stats,
            &bw_status,
            bandwidth_profile,
            viewer.audio_enabled,
            is_single_track_session,
        );
    }

    let qd =
        quality::format_track_quality_display(Some(requested_quality), &fallback_track_configs);
    let bandwidth_short = format_bandwidth_tag(bandwidth_profile, bw_status.wire_budget_kbps);
    let est_wire_mbps =
        estimate_wire_mbps(stats.bitrate_mbps, viewer.audio_enabled, bw_status.is_wan);
    DisplayRealtimeTelemetry {
        screen_label: String::new(),
        fps: stats.fps,
        rtt_ms: stats.rtt_ms,
        quality_short: short_quality_label(&qd.summary),
        quality_degraded: qd.degradation_note.is_some(),
        quality_summary: qd.summary,
        degradation_note: qd.degradation_note,
        bandwidth_short,
        is_wan: bw_status.is_wan,
        wire_budget_kbps: bw_status.wire_budget_kbps,
        video_bitrate_mbps: stats.bitrate_mbps,
        est_wire_mbps,
    }
}

/// 连接栏下展开的按需浮层类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SessionPopover {
    Sessions,
    ConnectionInfo,
    Bandwidth,
    Display,
    Actions,
}

impl DesktopApp {
    /// 绘制纯净会话视图内的顶部胶囊连接栏及当前展开的浮层，并缓存命中矩形供 `raw_input_hook` 隔离指针。
    pub(super) fn draw_unified_session_bar(&mut self, ctx: &egui::Context) {
        let Some(active_idx) =
            (self.active_session_idx < self.sessions.len()).then_some(self.active_session_idx)
        else {
            self.active_bar_rect = None;
            self.active_popover_rect = None;
            return;
        };

        let is_immersive = self.immersive_active();
        let root_proj = self.root_projection_active();
        let session_count = self.sessions.len();
        let broadcast_input = self.broadcast_input;
        let current_popover = self.session_popover;
        let pinned = if is_immersive {
            self.pin_bar.is_pinned()
        } else {
            self.windowed_pin_bar.is_pinned()
        };

        let (label, telemetry, audio_enabled, privacy_active, privacy_label, privacy_summary) = {
            let viewer = &self.sessions[active_idx];
            let telemetry = build_main_window_telemetry(viewer, &self.cfg);
            (
                viewer.label.clone(),
                telemetry,
                viewer.audio_enabled,
                viewer.privacy_mode_active,
                viewer.privacy.toolbar_label(),
                viewer.privacy.component_summary(),
            )
        };
        let short_privacy = short_privacy_label(self.sessions[active_idx].privacy.phase());
        let top_offset = pin_bar_top_offset(
            cfg!(target_os = "macos"),
            self.fullscreen
                || self.root_projection_borderless_applied
                || ctx.input(|i| i.viewport().fullscreen == Some(true)),
        );

        let mut go_center = false;
        let mut toggle_popover: Option<SessionPopover> = None;
        let mut toggle_audio = false;
        let mut toggle_privacy = false;
        let mut toggle_pin = false;
        let mut toggle_fs_or_proj = false;
        let mut disconnect_active = false;
        let mut pill_action: Option<OwnershipPillAction> = None;
        let ownership = self.input_targets.ownership();
        let (pill_label, pill_ordinal) = {
            let target_viewer = match ownership {
                ControlOwnership::RemoteActive(t) => self
                    .sessions
                    .iter()
                    .find(|v| v.session_id == t.session)
                    .map(|v| (v, t.display_id)),
                _ => self
                    .sessions
                    .get(active_idx)
                    .map(|v| (v, v.surface_id as u32)),
            };
            match target_viewer {
                Some((v, did)) => (v.label.clone(), self.screen_ordinal_for_display(v, did)),
                None => (label.clone(), 1),
            }
        };

        let bar_area = egui::Area::new(egui::Id::unique("unified_session_bar"))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_TOP, Vec2::new(0.0, top_offset))
            .movable(false)
            .interactable(true)
            .show(ctx, |ui| {
                session_bar_frame(broadcast_input).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;

                        if ui
                            .button("⌂ 连接中心")
                            .on_hover_text("返回设备连接中心（后台保持会话不断开）")
                            .clicked()
                        {
                            go_center = true;
                        }

                        let sess_text = if session_count > 1 {
                            format!("🖥 {label} ({}/{session_count}) ▾", active_idx + 1)
                        } else {
                            format!("🖥 {label} ▾")
                        };
                        if ui
                            .selectable_label(
                                current_popover == Some(SessionPopover::Sessions),
                                RichText::new(sess_text).strong(),
                            )
                            .on_hover_text("切换活动会话、连接更多设备或开关多机同步广播")
                            .clicked()
                        {
                            toggle_popover = Some(SessionPopover::Sessions);
                        }

                        if broadcast_input {
                            ui.colored_label(
                                Color32::from_rgb(255, 195, 65),
                                RichText::new("⚡ 广播中").strong().size(12.0),
                            )
                            .on_hover_text("当前键盘与剪贴板输入正在同步广播到所有已连接主机");
                        }

                        if let Some(act) =
                            draw_control_ownership_pill(ui, ownership, &pill_label, pill_ordinal)
                        {
                            pill_action = Some(act);
                        }

                        ui.separator();

                        if !telemetry.screen_label.is_empty() {
                            ui.label(
                                RichText::new(&telemetry.screen_label)
                                    .color(theme::TEXT_SECONDARY)
                                    .size(12.0),
                            );
                        }

                        if ui
                            .selectable_label(
                                current_popover == Some(SessionPopover::ConnectionInfo),
                                RichText::new(telemetry.metrics_text())
                                    .color(telemetry.signal_color())
                                    .size(12.0),
                            )
                            .on_hover_text(telemetry.hover_tooltip(true))
                            .clicked()
                        {
                            toggle_popover = Some(SessionPopover::ConnectionInfo);
                        }

                        ui.separator();

                        if ui
                            .selectable_label(
                                current_popover == Some(SessionPopover::Bandwidth),
                                format!("📶 {} ▾", telemetry.bandwidth_short),
                            )
                            .on_hover_text(telemetry.bandwidth_tooltip(true))
                            .clicked()
                        {
                            toggle_popover = Some(SessionPopover::Bandwidth);
                        }

                        if ui
                            .selectable_label(
                                current_popover == Some(SessionPopover::Display),
                                "显示 ▾",
                            )
                            .on_hover_text("切换屏幕墙/单屏、缩放比例、多屏纯净投送与分辨率匹配")
                            .clicked()
                        {
                            toggle_popover = Some(SessionPopover::Display);
                        }

                        let audio_icon = if audio_enabled { "🔊" } else { "🔇" };
                        if ui
                            .selectable_label(audio_enabled, audio_icon)
                            .on_hover_text("切换远端音频静音（Ctrl+Alt+Shift+M）")
                            .clicked()
                        {
                            toggle_audio = true;
                        }

                        if ui
                            .selectable_label(privacy_active, short_privacy)
                            .on_hover_text(format!(
                                "{privacy_label}：{privacy_summary}（Ctrl+Alt+Shift+P）"
                            ))
                            .clicked()
                        {
                            toggle_privacy = true;
                        }

                        if ui
                            .selectable_label(
                                current_popover == Some(SessionPopover::Actions),
                                "操作 ▾",
                            )
                            .on_hover_text("系统组合键、剪贴板安全策略与键鼠释放")
                            .clicked()
                        {
                            toggle_popover = Some(SessionPopover::Actions);
                        }

                        ui.separator();

                        let pin_text = if pinned { "📌" } else { "📍" };
                        if ui
                            .selectable_label(pinned, pin_text)
                            .on_hover_text(if pinned {
                                "已固定连接栏；点击取消固定并自动隐藏（移至顶部中央唤出）"
                            } else {
                                "固定连接栏，使其始终保持显示"
                            })
                            .clicked()
                        {
                            toggle_pin = true;
                        }

                        let fs_text = if root_proj {
                            "🗗 退出投送"
                        } else if self.fullscreen {
                            "🗗 退出全屏"
                        } else {
                            "⛶ 全屏"
                        };
                        if ui
                            .button(fs_text)
                            .on_hover_text("快捷键 Ctrl+Alt+Shift+F（裸 F11 继续发往远端）")
                            .clicked()
                        {
                            toggle_fs_or_proj = true;
                        }

                        if ui
                            .button(RichText::new("✕").color(theme::STATUS_ERR))
                            .on_hover_text("断开当前会话")
                            .clicked()
                        {
                            disconnect_active = true;
                        }
                    });
                });
            });

        let bar_rect = bar_area.response.rect;
        self.active_bar_rect = Some(bar_rect);

        // 先应用控制权胶囊和连接栏按钮切换。
        match pill_action {
            Some(OwnershipPillAction::Engage) => {
                if let Some(target) = self.current_main_ready_target(None) {
                    self.engage_window_capture(target);
                } else {
                    self.notify("当前画面尚未就绪，请等待首帧出现后再接管", true);
                }
            }
            Some(OwnershipPillAction::Release) => {
                self.explicit_release_capture();
            }
            None => {}
        }
        if let Some(pop) = toggle_popover {
            let next = if self.session_popover == Some(pop) {
                None
            } else {
                Some(pop)
            };
            self.open_or_switch_session_popover(next, WindowInstance::Main);
        }
        if toggle_pin {
            if is_immersive {
                self.pin_bar.toggle_pin(Instant::now());
            } else {
                self.windowed_pin_bar.toggle_pin(Instant::now());
            }
        }
        if toggle_audio {
            self.toggle_active_audio_mute();
        }
        if toggle_privacy {
            self.toggle_active_privacy_mode();
        }
        if go_center {
            self.session_popover = None;
            self.exit_active_projection(None);
            self.set_fullscreen(false);
            self.release_captured_modifiers();
            self.page = Page::Devices;
            return;
        }
        if toggle_fs_or_proj {
            self.session_popover = None;
            if root_proj {
                self.exit_active_projection(Some(active_idx));
            } else {
                self.toggle_fullscreen();
            }
            return;
        }
        if disconnect_active {
            self.session_popover = None;
            self.disconnect_session(active_idx);
            return;
        }

        // 若当前有展开浮层，锚定在连接栏正下方渲染并缓存其矩形。
        if let Some(popover) = self.session_popover {
            self.draw_session_popover(ctx, popover, bar_rect.bottom() + 6.0);
        } else {
            self.active_popover_rect = None;
        }
    }

    fn draw_session_popover(&mut self, ctx: &egui::Context, popover: SessionPopover, top_y: f32) {
        let mut switch_to_tab = None;
        let mut close_tab = None;
        let mut open_devices = false;
        let mut close_all = false;
        let mut toggle_broadcast = false;
        let mut uncapture_active = false;
        let mut request_match_res = false;
        let mut edit_projection = false;
        let mut toggle_satellites = false;
        let mut pending_projection_mode: Option<ProjectionDisplayMode> = None;
        let mut request_push_clip = false;
        let mut request_pull_clip: Option<SessionId> = None;
        let mut fire_chord: Option<SystemChord> = None;
        let mut fire_power: Option<HostPowerCommand> = None;
        let mut close_popover = false;
        let mut bandwidth_changed = false;
        let mut updated_device_keymap: Option<(String, KeyboardMappingMode)> = None;
        let mut confirm_enable_auto_sync = false;
        let mut cancel_auto_sync_confirm = false;
        let mut disable_auto_sync = false;
        let mut request_auto_sync_toggle_on = false;

        let connected_ids: Vec<SessionId> = self.sessions.iter().map(|v| v.session_id).collect();
        let cmd_target = self
            .input_targets
            .menu_command_target(self.broadcast_input, &connected_ids);
        let cmd_primary_idx = cmd_target
            .primary_session
            .and_then(|sid| self.sessions.iter().position(|v| v.session_id == sid));
        let push_clip_enabled = cmd_target.target_sessions.iter().any(|sid| {
            self.sessions
                .iter()
                .find(|v| v.session_id == *sid)
                .is_some_and(|v| v.clipboard_policy != ClipboardPolicy::Disabled)
        });
        let operator_only = !self.cfg.is_hosting_enabled();
        let active_idx = self.active_session_idx;
        let broadcast_now = self.broadcast_input;
        let current_proj_mode = self.cfg.projection_display_mode;
        let requested_quality = self.cfg.quality_mode();
        let all_at_once = self.cfg.multi_screen_all_at_once;
        let global_keymap_mode = self.cfg.keyboard_mapping_mode;
        let auto_sync_enabled = self.cfg.mac_auto_clipboard_sync;
        let auto_sync_prompted = self.cfg.mac_auto_clipboard_prompted;
        let pending_auto_sync_confirm = self.pending_mac_auto_sync_confirm;
        let device_keymap_override_snapshot = self.cfg.device_keyboard_mappings.clone();

        let area = egui::Area::new(egui::Id::unique("unified_session_popover"))
            .order(egui::Order::Foreground)
            .anchor(Align2::CENTER_TOP, Vec2::new(0.0, top_y))
            .movable(false)
            .interactable(true)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(theme::BG_ELEVATED)
                    .stroke(Stroke::new(1.0, theme::BORDER_HOVER))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::same(14))
                    .show(ui, |ui| match popover {
                        SessionPopover::Sessions => {
                            ui.set_width(340.0);
                            ui.label(RichText::new("活动会话与广播控制").size(14.5).strong());
                            ui.separator();
                            for (idx, sess) in self.sessions.iter().enumerate() {
                                let selected = idx == active_idx;
                                let tracks_n = sess.remote.tracks.track_ids().len().max(1);
                                ui.horizontal(|ui| {
                                    let title = format!(
                                        "{} {}（{tracks_n} 屏）",
                                        if selected { "●" } else { "○" },
                                        sess.label
                                    );
                                    if ui
                                        .selectable_label(selected, title)
                                        .clicked()
                                        && !selected
                                    {
                                        switch_to_tab = Some(idx);
                                        close_popover = true;
                                    }
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .small_button("✕")
                                                .on_hover_text("断开此主机")
                                                .clicked()
                                            {
                                                close_tab = Some(idx);
                                            }
                                        },
                                    );
                                });
                            }
                            ui.separator();
                            if ui
                                .selectable_label(
                                    broadcast_now,
                                    RichText::new(if broadcast_now {
                                        "⚡ 多机同步输入广播：已开启"
                                    } else {
                                        "⚡ 开启多机同步输入广播"
                                    })
                                    .color(if broadcast_now {
                                        theme::STATUS_WARN
                                    } else {
                                        theme::TEXT_PRIMARY
                                    }),
                                )
                                .on_hover_text("快捷键 Ctrl+Alt+Shift+B：开启后键盘输入、快捷键、中文输入与剪贴板将同步发送给全部已连接主机")
                                .clicked()
                            {
                                toggle_broadcast = true;
                            }
                            ui.separator();
                            ui.horizontal(|ui| {
                                if ui.button("+ 连接更多设备").clicked() {
                                    open_devices = true;
                                    close_popover = true;
                                }
                                if self.sessions.len() > 1
                                    && ui
                                        .button(
                                            RichText::new("全部断开").color(theme::STATUS_ERR),
                                        )
                                        .clicked()
                                {
                                    close_all = true;
                                    close_popover = true;
                                }
                            });
                        }
                        SessionPopover::ConnectionInfo => {
                            ui.set_width(460.0);
                            ui.label(RichText::new("连接详情与信号质量").size(14.5).strong());
                            ui.separator();
                            if let Some(viewer) = self.sessions.get(active_idx) {
                                let stats = viewer.remote.session.stats();
                                let tier_badge = format_route_tier_badge(stats.active_tier);
                                let snapshots = viewer.remote.tracks.track_snapshots();
                                let track_configs: Vec<_> = viewer
                                    .remote
                                    .session
                                    .active_track_ids()
                                    .into_iter()
                                    .filter_map(|track_id| viewer.remote.session.track_config(track_id))
                                    .collect();
                                let qd = quality::format_track_quality_display(
                                    Some(requested_quality),
                                    &track_configs,
                                );
                                let first_dec = snapshots
                                    .first()
                                    .map(|(_, _, slot)| slot.decoder_info())
                                    .unwrap_or_default();
                                let aud_telem = viewer.audio_player.telemetry();
                                let audio_pkts = viewer
                                    .remote
                                    .audio_packets_received
                                    .load(Ordering::Relaxed);
                                let audio_dropped = viewer
                                    .remote
                                    .audio_packets_dropped
                                    .load(Ordering::Relaxed);
                                let per_track_metrics: Vec<_> = snapshots
                                    .iter()
                                    .filter_map(|(track_id, _, _)| {
                                        viewer
                                            .remote
                                            .tracks
                                            .track_metrics(*track_id)
                                            .map(|m| (*track_id, m))
                                    })
                                    .collect();

                                egui::Grid::new("conn-info-grid")
                                    .num_columns(2)
                                    .spacing([14.0, 6.0])
                                    .show(ui, |ui| {
                                        ui.label("安全边界");
                                        ui.colored_label(
                                            if operator_only {
                                                theme::STATUS_ONLINE
                                            } else {
                                                theme::STATUS_WARN
                                            },
                                            if operator_only {
                                                "🛡 严格单向主控（零入站）"
                                            } else {
                                                "⇄ 本机同时允许被控"
                                            },
                                        );
                                        ui.end_row();
                                        ui.label("加密链路");
                                        ui.colored_label(
                                            theme::ACCENT_LIGHT,
                                            format!("🔒 {tier_badge}"),
                                        );
                                        ui.end_row();
                                        ui.label("连接路由");
                                        ui.label(&viewer.route);
                                        ui.end_row();
                                        let bw_snap = viewer
                                            .remote
                                            .bandwidth_status(&self.cfg, viewer.audio_enabled);
                                        let est_wire = estimate_wire_mbps(
                                            stats.bitrate_mbps,
                                            viewer.audio_enabled,
                                            bw_snap.is_wan,
                                        );
                                        ui.label("实时吞吐");
                                        ui.label(format!(
                                            "{} 轨 · {:.0} fps · 视频 {:.1} Mbps ({:.2} MB/s) · 总上行≈{:.1} Mbps ({:.2} MB/s) · RTT {:.0} ms",
                                            snapshots.len().max(1),
                                            stats.fps,
                                            stats.bitrate_mbps,
                                            mbps_to_mbytes_per_sec(stats.bitrate_mbps),
                                            est_wire,
                                            mbps_to_mbytes_per_sec(est_wire),
                                            stats.rtt_ms,
                                        ));
                                        ui.end_row();
                                        ui.label("实际编码");
                                        ui.label(&qd.summary);
                                        ui.end_row();
                                        if !first_dec.backend.is_empty() {
                                            ui.label("解码后端");
                                            ui.label(format!(
                                                "{}（{:.1} ms）",
                                                first_dec.backend,
                                                first_dec.last_decode_us as f64 / 1000.0
                                            ));
                                            ui.end_row();
                                        }
                                        ui.label("音频同步");
                                        ui.label(format!(
                                            "{} · 偏差 {:+.1} ms · 已收 {audio_pkts} 包（丢弃 {audio_dropped}）",
                                            aud_telem.backend, aud_telem.av_skew_ms
                                        ));
                                        ui.end_row();
                                    });

                                if let Some(note) = &qd.degradation_note {
                                    ui.add_space(4.0);
                                    ui.colored_label(theme::STATUS_WARN, format!("⚠ {note}"));
                                }
                                ui.separator();
                                ui.checkbox(
                                    &mut self.show_canvas_osd,
                                    "在画面左上角叠印实时逐轨指标 (OSD)",
                                );
                                ui.collapsing("逐轨收 / 解 / 传 / 呈现明细", |ui| {
                                    for (index, (_, metrics)) in
                                        per_track_metrics.iter().enumerate()
                                    {
                                        ui.label(
                                            RichText::new(format_track_metrics_line(
                                                index, metrics,
                                            ))
                                            .size(11.5)
                                            .monospace(),
                                        );
                                    }
                                    ui.small("卫星窗口 Present 计数仅在收到成功回执后展示。");
                                });
                                if ui.button("📋 复制脱敏诊断报告").clicked() {
                                    ui.ctx().copy_text(redacted_report(&per_track_metrics));
                                    self.notify("已复制脱敏诊断报告到剪贴板", false);
                                }
                            }
                        }
                        SessionPopover::Bandwidth => {
                            ui.set_width(410.0);
                            ui.label(RichText::new("带宽与性能档位实时调控").size(14.5).strong());
                            ui.separator();
                            if let Some(viewer) = self.sessions.get(active_idx) {
                                let stats = viewer.remote.session.stats();
                                let bw = viewer.remote.bandwidth_status(&self.cfg, viewer.audio_enabled);
                                let link_label = if bw.is_wan {
                                    "广域网 / Tailscale 隧道"
                                } else {
                                    "物理局域网直连"
                                };
                                let est_wire_mbps = estimate_wire_mbps(
                                    stats.bitrate_mbps,
                                    viewer.audio_enabled,
                                    bw.is_wan,
                                );
                                let cap_label = match (bw.wire_budget_kbps, bw.wire_min_mbps, bw.wire_max_mbps) {
                                    (Some(kbps), Some(lo), Some(hi)) => format!(
                                        "{:.0} Mbps ±50%（{lo:.0}–{hi:.0} Mbps / {:.2}–{:.2} MB/s）",
                                        kbps as f64 / 1000.0,
                                        mbps_to_mbytes_per_sec(lo),
                                        mbps_to_mbytes_per_sec(hi),
                                    ),
                                    _ => "不限流原画".to_string(),
                                };
                                ui.label(
                                    RichText::new(format!("链路：{link_label} · 目标：{cap_label}"))
                                        .size(12.0)
                                        .color(theme::TEXT_SECONDARY),
                                );
                                ui.label(
                                    RichText::new(format!(
                                        "净视频实收：{:.1} Mbps ({:.2} MB/s) · 估算总上行：{:.1} Mbps ({:.2} MB/s)",
                                        stats.bitrate_mbps,
                                        mbps_to_mbytes_per_sec(stats.bitrate_mbps),
                                        est_wire_mbps,
                                        mbps_to_mbytes_per_sec(est_wire_mbps),
                                    ))
                                    .size(12.0)
                                    .color(theme::TEXT_PRIMARY),
                                );
                                if bw.wire_budget_kbps.is_some() {
                                    ui.label(
                                        RichText::new(format!(
                                            "编码均值 {:.1} Mbps / VBR 峰值 {:.1} Mbps（ABR {:.0}%）· 帧率上限 {} fps · 焦点屏优先",
                                            bw.effective_video_kbps as f64 / 1000.0,
                                            bw.peak_video_kbps as f64 / 1000.0,
                                            bw.abr_scale * 100.0,
                                            bw.target_fps
                                        ))
                                        .size(11.5)
                                        .color(theme::ACCENT_LIGHT),
                                    );
                                }
                                if !viewer.remote.session.supports_stream_control() {
                                    ui.colored_label(
                                        theme::STATUS_WARN,
                                        "被控端为旧版本：已自动通过 4:2:0 与帧率重协商降流；升级被控端后可解锁精准 20M±50% 热调码率与焦点屏优先分配。",
                                    );
                                }
                            }
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new("总物理带宽目标（含音频与 FEC，允许 ±50% 弹性波动）")
                                    .size(12.0)
                                    .color(theme::TEXT_SECONDARY),
                            );
                            ui.horizontal_wrapped(|ui| {
                                for (profile, text) in [
                                    (BandwidthProfile::Auto, "智能自动(20M±50%)"),
                                    (BandwidthProfile::Saver10M, "10M 弱网"),
                                    (BandwidthProfile::Wan20M, "20M 均衡"),
                                    (BandwidthProfile::Hd35M, "35M 高清"),
                                    (BandwidthProfile::LanUnlimited, "局域网原画"),
                                    (BandwidthProfile::Custom, "自定义"),
                                ] {
                                    if ui
                                        .selectable_label(
                                            self.cfg.bandwidth_profile == profile,
                                            text,
                                        )
                                        .clicked()
                                        && self.cfg.bandwidth_profile != profile
                                    {
                                        self.cfg.bandwidth_profile = profile;
                                        bandwidth_changed = true;
                                    }
                                }
                            });
                            if self.cfg.bandwidth_profile == BandwidthProfile::Custom {
                                let resp = ui.add(
                                    egui::Slider::new(
                                        &mut self.cfg.remote_bandwidth_cap_mbps,
                                        MIN_REMOTE_BANDWIDTH_CAP_MBPS
                                            ..=MAX_REMOTE_BANDWIDTH_CAP_MBPS,
                                    )
                                    .suffix(" Mbps"),
                                );
                                if resp.changed() {
                                    bandwidth_changed = true;
                                }
                            }
                            ui.separator();
                            ui.horizontal(|ui| {
                                ui.label("色彩采样");
                                if ui
                                    .selectable_label(
                                        self.cfg.wan_prefer_yuv420,
                                        "流畅优先 (4:2:0)",
                                    )
                                    .clicked()
                                    && !self.cfg.wan_prefer_yuv420
                                {
                                    self.cfg.wan_prefer_yuv420 = true;
                                    bandwidth_changed = true;
                                }
                                if ui
                                    .selectable_label(
                                        !self.cfg.wan_prefer_yuv420,
                                        "性能真彩 (4:4:4)",
                                    )
                                    .clicked()
                                    && self.cfg.wan_prefer_yuv420
                                {
                                    self.cfg.wan_prefer_yuv420 = false;
                                    bandwidth_changed = true;
                                }
                            });
                            ui.horizontal_wrapped(|ui| {
                                ui.label("最高帧率");
                                for fps in [60_u16, 120, 144, 160, 240, 360] {
                                    if ui
                                        .selectable_label(
                                            self.cfg.max_fps == fps,
                                            format!("{fps} fps"),
                                        )
                                        .clicked()
                                        && self.cfg.max_fps != fps
                                    {
                                        self.cfg.max_fps = fps;
                                        bandwidth_changed = true;
                                    }
                                }
                            });
                        }
                        SessionPopover::Display => {
                            ui.set_width(360.0);
                            ui.label(RichText::new("显示布局与多屏投送").size(14.5).strong());
                            ui.separator();
                            if let Some(viewer) = self.sessions.get_mut(active_idx) {
                                let topology = viewer.remote.session.topology();
                                let non_sandbox_displays: Vec<_> = topology
                                    .as_ref()
                                    .map(|t| {
                                        let preferred_ids = viewer.remote.preferred_display_ids(t);
                                        display_switch::ordered_preferred_displays(
                                            t,
                                            &preferred_ids,
                                        )
                                    })
                                    .unwrap_or_default();
                                if non_sandbox_displays.len() > 1 {
                                    ui.label(
                                        RichText::new("选择远端显示画面")
                                            .size(12.0)
                                            .color(theme::TEXT_SECONDARY),
                                    );
                                    if ui
                                        .selectable_label(
                                            viewer.layout_mode == MonitorLayoutMode::AllScreensWall,
                                            format!(
                                                "屏幕墙（同屏平铺 {} 屏）",
                                                non_sandbox_displays.len()
                                            ),
                                        )
                                        .clicked()
                                    {
                                        let _ = apply_display_selection(
                                            viewer,
                                            DisplaySelection::Wall,
                                            all_at_once,
                                            false,
                                            Instant::now(),
                                        );
                                    }
                                    for (idx, d) in non_sandbox_displays.iter().enumerate() {
                                        let item_label = format!(
                                            "屏幕 #{}{}: {}（{}）",
                                            idx + 1,
                                            if d.is_primary { " · 主屏" } else { "" },
                                            d.name,
                                            display_mode_label(d.width, d.height, d.refresh_hz)
                                        );
                                        if ui
                                            .selectable_label(
                                                viewer.layout_mode
                                                    == MonitorLayoutMode::SingleDisplay(
                                                        d.display_id,
                                                    ),
                                                item_label,
                                            )
                                            .clicked()
                                        {
                                            let _ = apply_display_selection(
                                                viewer,
                                                DisplaySelection::Single(d.display_id),
                                                all_at_once,
                                                false,
                                                Instant::now(),
                                            );
                                        }
                                    }
                                    ui.separator();
                                }

                                ui.horizontal(|ui| {
                                    ui.label("画面缩放");
                                    ui.selectable_value(
                                        &mut viewer.scale_mode,
                                        ScaleMode::FitWindow,
                                        "适应窗口",
                                    );
                                    ui.selectable_value(
                                        &mut viewer.scale_mode,
                                        ScaleMode::PixelExact1To1,
                                        "1:1 原始像素",
                                    );
                                });

                                ui.separator();
                                let sat_btn = if viewer.satellites_open {
                                    "🗗 退出多屏投送 (Ctrl+Alt+Shift+W)"
                                } else {
                                    "🖥 开启多屏纯净投送 (Ctrl+Alt+Shift+W)"
                                };
                                if theme::primary_button(ui, sat_btn, true).clicked() {
                                    toggle_satellites = true;
                                    close_popover = true;
                                }
                            }
                            ui.horizontal(|ui| {
                                ui.label("投送方式");
                                let mut selected_mode = current_proj_mode;
                                egui::ComboBox::from_id_salt("popover-projection-mode")
                                    .width(220.0)
                                    .selected_text(current_proj_mode.label())
                                    .show_ui(ui, |ui| {
                                        for mode in ProjectionDisplayMode::ALL {
                                            ui.selectable_value(
                                                &mut selected_mode,
                                                mode,
                                                mode.label(),
                                            )
                                            .on_hover_text(mode.description());
                                        }
                                    });
                                if selected_mode != current_proj_mode {
                                    pending_projection_mode = Some(selected_mode);
                                }
                            });
                            ui.separator();
                            ui.horizontal(|ui| {
                                if ui
                                    .button("立即匹配本机屏幕")
                                    .on_hover_text("按已保存的投射设置立即请求调整被控端分辨率、刷新率与缩放")
                                    .clicked()
                                {
                                    request_match_res = true;
                                    close_popover = true;
                                }
                                if ui.button("投射设置…").clicked() {
                                    edit_projection = true;
                                    close_popover = true;
                                }
                            });
                        }
                        SessionPopover::Actions => {
                            ui.set_width(370.0);
                            ui.label(RichText::new("系统键、剪贴板与输入控制").size(14.5).strong());
                            ui.separator();
                            ui.label(
                                RichText::new("向远端发送系统组合键")
                                    .size(12.0)
                                    .color(theme::TEXT_SECONDARY),
                            );
                            ui.horizontal_wrapped(|ui| {
                                if ui.button("Ctrl+Alt+Del").clicked() {
                                    fire_power = Some(HostPowerCommand::SendCtrlAltDel);
                                    close_popover = true;
                                }
                                if ui.button("Alt+Tab").clicked() {
                                    fire_chord = Some(SystemChord::AltTab);
                                    close_popover = true;
                                }
                                if ui.button("Win").clicked() {
                                    fire_chord = Some(SystemChord::WindowsKey);
                                    close_popover = true;
                                }
                                if ui.button("Ctrl+Shift+Esc").clicked() {
                                    fire_chord = Some(SystemChord::CtrlShiftEsc);
                                    close_popover = true;
                                }
                                if ui.button("Win+D").clicked() {
                                    fire_chord = Some(SystemChord::WinShowDesktop);
                                    close_popover = true;
                                }
                                if ui.button("🔒 锁定受控机").clicked() {
                                    fire_power = Some(HostPowerCommand::LockWorkstation);
                                    close_popover = true;
                                }
                            });

                            ui.separator();
                            let target_idx = cmd_primary_idx.unwrap_or(active_idx);
                            if let Some(viewer) = self.sessions.get_mut(target_idx) {
                                let target_sid = viewer.session_id;
                                let profile_key = viewer.remote.display_profile_key();
                                let mut selected_keymap = device_keymap_override_snapshot
                                    .get(&profile_key)
                                    .copied()
                                    .unwrap_or(global_keymap_mode);
                                ui.horizontal(|ui| {
                                    ui.label("剪贴板策略");
                                    let prev_policy = viewer.clipboard_policy;
                                    clipboard_policy_combo(
                                        ui,
                                        "live-clip-policy",
                                        &mut viewer.clipboard_policy,
                                    );
                                    if viewer.clipboard_policy != prev_policy {
                                        viewer
                                            .clipboard_tracker
                                            .on_policy_changed(viewer.clipboard_policy);
                                        viewer.allow_next_clipboard_pull = false;
                                        viewer.remote.session.revoke_pending_clipboard_pull();
                                    }
                                });
                                let pull_allowed = matches!(
                                    viewer.clipboard_policy,
                                    ClipboardPolicy::Bidirectional
                                        | ClipboardPolicy::ExplicitPullFromHost
                                );
                                let pull_tip = match viewer.clipboard_policy {
                                    ClipboardPolicy::Disabled => {
                                        "当前剪贴板策略已禁用跨端收发".to_owned()
                                    }
                                    ClipboardPolicy::ClientToHostOnly => {
                                        "当前策略仅允许发送到远端，不允许从远端拉取".to_owned()
                                    }
                                    _ => match viewer.clipboard_tracker.last_chars.or(viewer.last_clipboard_chars) {
                                        Some(n) => format!("拉取远端纯文本剪贴板（最近 {n} 字符）"),
                                        None => "主动向受控主机拉取当前纯文本剪贴板".to_owned(),
                                    },
                                };
                                ui.horizontal(|ui| {
                                    if ui
                                        .add_enabled(
                                            pull_allowed,
                                            egui::Button::new("📥 拉取远端剪贴板"),
                                        )
                                        .on_hover_text(pull_tip)
                                        .clicked()
                                    {
                                        request_pull_clip = Some(target_sid);
                                        close_popover = true;
                                    }
                                    if ui
                                        .add_enabled(
                                            push_clip_enabled,
                                            egui::Button::new("📤 推送本机剪贴板"),
                                        )
                                        .clicked()
                                    {
                                        request_push_clip = true;
                                        close_popover = true;
                                    }
                                });
                                if viewer.clipboard_tracker.pending_unapplied_remote_text
                                    && pull_allowed
                                {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new("远端有未覆盖到 Mac 的文本")
                                                .size(11.5)
                                                .color(theme::STATUS_WARN),
                                        );
                                        if ui.small_button("取回最新远端文本").clicked() {
                                            request_pull_clip = Some(target_sid);
                                            close_popover = true;
                                        }
                                    });
                                }
                                ui.horizontal(|ui| {
                                    ui.label("本设备键盘映射");
                                    egui::ComboBox::from_id_salt("live-device-keymap")
                                        .width(210.0)
                                        .selected_text(selected_keymap.label())
                                        .show_ui(ui, |ui| {
                                            for mode in KeyboardMappingMode::ALL {
                                                ui.selectable_value(
                                                    &mut selected_keymap,
                                                    mode,
                                                    mode.label(),
                                                );
                                            }
                                        });
                                    if selected_keymap != device_keymap_override_snapshot
                                        .get(&profile_key)
                                        .copied()
                                        .unwrap_or(global_keymap_mode)
                                    {
                                        updated_device_keymap =
                                            Some((profile_key, selected_keymap));
                                    }
                                });
                                let mut want_auto_sync = auto_sync_enabled;
                                if ui
                                    .checkbox(&mut want_auto_sync, "Mac 自动同步本机纯文本剪贴板")
                                    .clicked()
                                {
                                    if want_auto_sync && !auto_sync_prompted {
                                        request_auto_sync_toggle_on = true;
                                    } else if want_auto_sync {
                                        confirm_enable_auto_sync = true;
                                    } else {
                                        disable_auto_sync = true;
                                    }
                                }
                                if pending_auto_sync_confirm {
                                    ui.group(|ui| {
                                        ui.label(
                                            RichText::new(
                                                "确认后，仅在已接管远端且未暂停时自动将新复制的纯文本同步给当前控制目标（不含图片、富文本与文件）。",
                                            )
                                            .size(11.5)
                                            .color(theme::STATUS_WARN),
                                        );
                                        ui.horizontal(|ui| {
                                            if ui.small_button("确认开启").clicked() {
                                                confirm_enable_auto_sync = true;
                                            }
                                            if ui.small_button("取消").clicked() {
                                                cancel_auto_sync_confirm = true;
                                            }
                                        });
                                    });
                                }
                                ui.separator();
                                ui.horizontal(|ui| {
                                    let cap_text = if self.input_targets.is_menu_paused() {
                                        "键鼠状态：菜单打开 · 已暂停（关闭菜单自动恢复）"
                                    } else if self.input_targets.is_captured() {
                                        "键鼠状态：正在控制远端"
                                    } else {
                                        "键鼠状态：键鼠在 Mac（点击画面即可接管）"
                                    };
                                    ui.label(RichText::new(cap_text).color(theme::TEXT_SECONDARY));
                                    if (self.input_targets.is_captured()
                                        || self.input_targets.is_menu_paused())
                                        && ui.button("交还 Mac (Ctrl+Alt+Shift+Esc)").clicked()
                                    {
                                        uncapture_active = true;
                                        close_popover = true;
                                    }
                                });
                            }
                        }
                    });
            });

        self.active_popover_rect = Some(area.response.rect);

        if let Some((profile_key, mode)) = updated_device_keymap {
            self.cfg.device_keyboard_mappings.insert(profile_key, mode);
            self.save_config();
        }
        if request_auto_sync_toggle_on {
            self.pending_mac_auto_sync_confirm = true;
        }
        if cancel_auto_sync_confirm {
            self.pending_mac_auto_sync_confirm = false;
        }
        if confirm_enable_auto_sync {
            self.pending_mac_auto_sync_confirm = false;
            self.cfg.mac_auto_clipboard_sync = true;
            self.cfg.mac_auto_clipboard_prompted = true;
            self.clipboard_sync
                .rebase_baseline(self.local_clipboard.change_count());
            self.save_config();
            self.notify("已开启 Mac 自动同步纯文本剪贴板", false);
        }
        if disable_auto_sync {
            self.pending_mac_auto_sync_confirm = false;
            self.cfg.mac_auto_clipboard_sync = false;
            self.clipboard_sync
                .rebase_baseline(self.local_clipboard.change_count());
            self.save_config();
        }
        if let Some(sid) = request_pull_clip {
            self.trigger_manual_pull_clipboard(WindowInstance::Main, Some(sid));
        }
        if close_popover {
            if uncapture_active {
                self.explicit_release_capture();
            } else {
                self.open_or_switch_session_popover(None, WindowInstance::Main);
            }
        }
        if let Some(next_idx) = switch_to_tab {
            self.switch_active_session_tab(next_idx);
        }
        if toggle_broadcast {
            self.toggle_broadcast_input();
        }
        if open_devices {
            self.exit_active_projection(None);
            self.set_fullscreen(false);
            self.explicit_release_capture();
            self.page = Page::Devices;
            return;
        }
        if close_all {
            self.disconnect_all();
            return;
        }
        if let Some(idx) = close_tab {
            self.disconnect_session(idx);
            if self.sessions.is_empty() {
                return;
            }
        }
        if uncapture_active && !close_popover {
            self.explicit_release_capture();
        }
        if request_match_res {
            self.match_client_native_resolution();
        }
        if edit_projection {
            self.edit_active_projection();
        }
        if request_push_clip {
            self.push_local_clipboard_to_targets();
        }
        if toggle_satellites {
            self.toggle_active_satellite_windows();
        }
        if let Some(new_mode) = pending_projection_mode {
            self.apply_projection_mode_change(new_mode);
        }
        if let Some(chord) = fire_chord {
            self.trigger_system_chord(chord);
        }
        if let Some(power_cmd) = fire_power {
            self.send_target_control(ControlMessage::Power(power_cmd));
        }
        if bandwidth_changed {
            self.save_config();
            for viewer in &self.sessions {
                viewer
                    .remote
                    .refresh_bandwidth_control(&self.cfg, viewer.audio_enabled, true);
            }
        }
    }

    /// 渲染会话页内的居中「连接已断开」卡片（替代旧版顶部裸文本）。
    pub(super) fn draw_disconnected_session_card(&mut self, ui: &mut egui::Ui) {
        let mut action: Option<RecoveryPanelAction> = None;
        let mut switch_other = None;
        let mut back_center = false;
        let connecting_busy = self.connecting.is_some();

        ui.centered_and_justified(|ui| {
            theme::card_frame().show(ui, |ui| {
                ui.set_max_width(480.0);
                ui.spacing_mut().item_spacing.y = 8.0;
                ui.label(RichText::new("连接已断开").size(20.0).strong());
                if let Some(viewer) = self.sessions.get(self.active_session_idx) {
                    let recovery = &viewer.remote.recovery;
                    ui.label(
                        RichText::new(format!("{} · {}", viewer.label, viewer.route))
                            .color(theme::TEXT_SECONDARY),
                    );
                    if let Some(reason) = recovery.reason() {
                        ui.colored_label(theme::STATUS_ERR, humanize_disconnect_reason(reason));
                    }
                    ui.label(
                        RichText::new(failure_advice(recovery.failure()))
                            .size(12.5)
                            .color(theme::TEXT_SECONDARY),
                    );
                    if let Some(deadline) = recovery.retry_at() {
                        ui.colored_label(
                            theme::STATUS_WARN,
                            format!(
                                "第 {} 次自动重连将在约 {} 秒后开始",
                                recovery.retries(),
                                deadline.saturating_duration_since(Instant::now()).as_secs()
                            ),
                        );
                    }
                    ui.separator();
                    ui.horizontal_wrapped(|ui| {
                        if theme::primary_button(ui, "立即重连", !connecting_busy).clicked() {
                            action =
                                Some(RecoveryPanelAction::RetrySession(self.active_session_idx));
                        }
                        if can_cancel_auto_retry(recovery.retry_at())
                            && ui.button("取消自动重试").clicked()
                        {
                            action =
                                Some(RecoveryPanelAction::CancelSession(self.active_session_idx));
                        }
                        if ui.button("断开并关闭").clicked() {
                            action =
                                Some(RecoveryPanelAction::CloseSession(self.active_session_idx));
                        }
                        if let Some((other_idx, _)) =
                            self.sessions.iter().enumerate().find(|(i, v)| {
                                *i != self.active_session_idx
                                    && v.remote.recovery.phase() != ConnectionPhase::Disconnected
                            })
                            && ui.button("切换到其他会话").clicked()
                        {
                            switch_other = Some(other_idx);
                        }
                        if ui.button("返回连接中心").clicked() {
                            back_center = true;
                        }
                    });
                } else {
                    if let Some(act) = self.recovery_panel(ui) {
                        action = Some(act);
                    }
                    if ui.button("返回连接中心").clicked() {
                        back_center = true;
                    }
                }
            });
        });

        if let Some(idx) = switch_other {
            self.switch_active_session_tab(idx);
        } else if back_center {
            self.page = Page::Devices;
        } else if let Some(act) = action {
            self.apply_recovery_action(act);
        }
    }
}

/// 当连接栏自动收起时，在顶部中央绘制一条极细微光提示条，引导用户悬停唤出。
/// 略离屏幕顶边（`top + 6.0`），避免引导鼠标直接撞顶触发 macOS 系统菜单栏。
pub(super) fn draw_top_hot_zone_hint(
    ctx: &egui::Context,
    screen: egui::Rect,
    id_salt: impl Hash + std::fmt::Debug,
) {
    let hint_rect = egui::Rect::from_center_size(
        egui::Pos2::new(screen.center().x, screen.top() + 6.0),
        Vec2::new((screen.width() * 0.20).clamp(120.0, 240.0), 3.5),
    );
    ctx.layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::unique(("pin-bar-hint-strip", id_salt)),
    ))
    .rect_filled(
        hint_rect,
        CornerRadius::same(2),
        Color32::from_rgba_unmultiplied(150, 200, 255, 110),
    );
}

fn short_quality_label(summary: &str) -> &'static str {
    if summary.contains("编码无损 QP 0") {
        "真无损"
    } else if summary.contains("Dual-NV12") {
        "4:4:4 双轨"
    } else if summary.contains("4:4:4") {
        "4:4:4"
    } else if summary.contains("4:2:0") {
        "4:2:0"
    } else {
        "协商中"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::viewer::track_metrics::StageSnapshot;
    use prismadesk_proto::{ChromaFormat, ColorBitDepth, VideoCodec};

    fn sample_stats(fps: f32, rtt_ms: f64, bitrate_mbps: f32) -> SessionStats {
        SessionStats {
            fps,
            rtt_ms,
            bitrate_mbps,
            ..SessionStats::default()
        }
    }

    fn sample_bw(is_wan: bool, wire_budget_kbps: Option<u32>) -> BandwidthStatusSnapshot {
        BandwidthStatusSnapshot {
            is_wan,
            wire_budget_kbps,
            wire_min_mbps: None,
            wire_max_mbps: None,
            abr_scale: 1.0,
            effective_video_kbps: 20_000,
            peak_video_kbps: 30_000,
            target_fps: 60,
            prefer_yuv420: false,
        }
    }

    fn sample_track_config(
        track_id: u16,
        chroma: ChromaFormat,
        quality_mode: EncodeQualityMode,
    ) -> VideoTrackConfig {
        VideoTrackConfig {
            track_id,
            target_id: u64::from(track_id),
            codec: VideoCodec::Hevc,
            chroma,
            bit_depth: ColorBitDepth::Bit8Sdr,
            quality_mode,
            width: 3840,
            height: 2160,
            target_fps: 120,
            max_bitrate_kbps: 40_000,
            intra_refresh: true,
        }
    }

    fn sample_metrics(
        received_fps: f32,
        submitted_total: u64,
        submitted_fps: f32,
        has_present_receipt: bool,
        presented_fps: f32,
    ) -> TrackMetricsSnapshot {
        TrackMetricsSnapshot {
            received: StageSnapshot {
                fps: received_fps,
                total: received_fps as u64,
                age_ms: Some(4),
            },
            submitted: StageSnapshot {
                fps: submitted_fps,
                total: submitted_total,
                age_ms: (submitted_total > 0).then_some(4),
            },
            presented: StageSnapshot {
                fps: presented_fps,
                total: if has_present_receipt { 10 } else { 0 },
                age_ms: has_present_receipt.then_some(4),
            },
            has_present_receipt,
            ..TrackMetricsSnapshot::default()
        }
    }

    #[test]
    fn unified_realtime_telemetry_matches_between_main_and_satellite_and_includes_fps() {
        let ordered = vec![0u32, 111, 112];
        let sizes = BTreeMap::from([(0, (3840, 2160)), (111, (2560, 1440)), (112, (1920, 1080))]);
        let cfg = sample_track_config(
            1,
            ChromaFormat::Yuv444Native,
            EncodeQualityMode::HardwareLossless,
        );
        let fallback = vec![cfg.clone()];
        let stats = sample_stats(180.0, 12.0, 18.4);
        let bw = sample_bw(true, Some(20_000));
        let metrics = sample_metrics(60.0, 120, 59.8, false, 0.0);

        let main = build_display_telemetry_for_track(
            0,
            Some((3840, 2160)),
            &ordered,
            &sizes,
            Some(&metrics),
            Some(cfg.clone()),
            &fallback,
            EncodeQualityMode::HardwareLossless,
            &stats,
            &bw,
            BandwidthProfile::Auto,
            true,
            false,
        );
        let sat = build_display_telemetry_for_track(
            0,
            Some((3840, 2160)),
            &ordered,
            &sizes,
            Some(&metrics),
            Some(cfg),
            &fallback,
            EncodeQualityMode::HardwareLossless,
            &stats,
            &bw,
            BandwidthProfile::Auto,
            true,
            false,
        );

        assert_eq!(main, sat);
        assert_eq!(main.screen_label, "屏 #1 (3840×2160)");
        assert_eq!(main.metrics_text(), "● 60 fps · 12ms · 真无损");
        assert!(main.metrics_text().contains("fps"));
        assert_eq!(main.bandwidth_short, "自动20M");
        assert_eq!(main.signal_color(), theme::STATUS_ONLINE);
    }

    #[test]
    fn effective_track_fps_keeps_per_display_rates_isolated() {
        let track_a = sample_metrics(120.0, 240, 120.0, false, 0.0);
        let track_b = sample_metrics(0.0, 0, 0.0, false, 0.0);
        let presented_only = sample_metrics(90.0, 0, 0.0, true, 60.0);
        let received_only = sample_metrics(48.0, 0, 0.0, false, 0.0);

        assert_eq!(effective_track_fps(&track_a), 120.0);
        assert_eq!(effective_track_fps(&track_b), 0.0);
        assert_eq!(effective_track_fps(&presented_only), 60.0);
        assert_eq!(effective_track_fps(&received_only), 48.0);

        let ordered = vec![10u32, 20];
        let sizes = BTreeMap::from([(10, (1920, 1080)), (20, (1920, 1080))]);
        let stats = sample_stats(120.0, 10.0, 12.0);
        let bw = sample_bw(false, None);
        let tel_b = build_display_telemetry_for_track(
            20,
            Some((1920, 1080)),
            &ordered,
            &sizes,
            Some(&track_b),
            None,
            &[],
            EncodeQualityMode::VisualLossless444,
            &stats,
            &bw,
            BandwidthProfile::LanUnlimited,
            false,
            false,
        );
        assert_eq!(tel_b.fps, 0.0);
        assert_eq!(tel_b.metrics_text(), "● 0 fps · 10ms · 协商中");
        assert_eq!(tel_b.bandwidth_short, "原画");
    }

    #[test]
    fn display_screen_label_maps_topology_ordinal_and_resolution_fallbacks() {
        let ordered = vec![0u32, 111, 112];
        let sizes = BTreeMap::from([(0, (3840, 2160)), (111, (2560, 1440))]);
        let stats = sample_stats(60.0, 15.0, 10.0);
        let bw = sample_bw(false, None);

        let first = build_display_telemetry_for_track(
            0,
            Some((1, 1)),
            &ordered,
            &sizes,
            None,
            None,
            &[],
            EncodeQualityMode::AdaptiveWan,
            &stats,
            &bw,
            BandwidthProfile::LanUnlimited,
            true,
            false,
        );
        let second = build_display_telemetry_for_track(
            111,
            Some((2560, 1440)),
            &ordered,
            &sizes,
            None,
            None,
            &[],
            EncodeQualityMode::AdaptiveWan,
            &stats,
            &bw,
            BandwidthProfile::LanUnlimited,
            true,
            false,
        );
        let third = build_display_telemetry_for_track(
            112,
            Some((1, 1)),
            &ordered,
            &sizes,
            None,
            None,
            &[],
            EncodeQualityMode::AdaptiveWan,
            &stats,
            &bw,
            BandwidthProfile::LanUnlimited,
            true,
            false,
        );

        assert_eq!(first.screen_label, "屏 #1 (3840×2160)");
        assert_eq!(second.screen_label, "屏 #2 (2560×1440)");
        assert_eq!(third.screen_label, "屏 #3");
        assert_eq!(format_display_screen_label(None, 99, None), "屏 #99");
    }

    #[test]
    fn signal_color_and_degradation_and_privacy_labels_stay_consistent() {
        let ordered = vec![1u32];
        let sizes = BTreeMap::from([(1, (1920, 1080))]);
        let bw = sample_bw(true, Some(35_000));
        let degraded_cfg =
            sample_track_config(1, ChromaFormat::Yuv420, EncodeQualityMode::AdaptiveWan);

        let green = build_display_telemetry_for_track(
            1,
            Some((1920, 1080)),
            &ordered,
            &sizes,
            None,
            Some(degraded_cfg.clone()),
            &[],
            EncodeQualityMode::HardwareLossless,
            &sample_stats(60.0, 24.9, 8.0),
            &bw,
            BandwidthProfile::Hd35M,
            true,
            true,
        );
        let yellow = build_display_telemetry_for_track(
            1,
            Some((1920, 1080)),
            &ordered,
            &sizes,
            None,
            Some(degraded_cfg.clone()),
            &[],
            EncodeQualityMode::HardwareLossless,
            &sample_stats(60.0, 25.0, 8.0),
            &bw,
            BandwidthProfile::Hd35M,
            true,
            true,
        );
        let red = build_display_telemetry_for_track(
            1,
            Some((1920, 1080)),
            &ordered,
            &sizes,
            None,
            Some(degraded_cfg),
            &[],
            EncodeQualityMode::HardwareLossless,
            &sample_stats(60.0, 75.0, 8.0),
            &bw,
            BandwidthProfile::Hd35M,
            true,
            true,
        );

        assert_eq!(green.signal_color(), theme::STATUS_ONLINE);
        assert_eq!(yellow.signal_color(), theme::STATUS_WARN);
        assert_eq!(red.signal_color(), theme::STATUS_ERR);
        assert!(green.quality_degraded);
        assert_eq!(green.metrics_text(), "● 60 fps · 25ms · 4:2:0 ⚠");
        assert_eq!(green.bandwidth_short, "35M");

        assert_eq!(short_privacy_label(PrivacyModePhase::Off), "🕶");
        assert_eq!(short_privacy_label(PrivacyModePhase::Pending), "🕶 待确认");
        assert_eq!(short_privacy_label(PrivacyModePhase::Partial), "🕶 部分");
        assert_eq!(short_privacy_label(PrivacyModePhase::Active), "🕶 已遮罩");
        assert_eq!(short_privacy_label(PrivacyModePhase::Failed), "🕶 失败");
        assert_eq!(
            short_privacy_label(PrivacyModePhase::Unconfirmed),
            "🕶 未确认"
        );
    }
}
