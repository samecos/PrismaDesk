//! Microsoft Windows App 风格连接中心、左侧导航栏、「本机访问」与「设置」专页。

use egui::{
    Align, Color32, CornerRadius, Layout, Margin, RichText, Sense, Stroke, StrokeKind, Vec2,
};

use super::devices_model::{
    ActiveSessionSummary, DeviceCardItem, DeviceFilterTab, DeviceViewMode, PinBadgeState,
    build_device_cards,
};
use super::dialogs::{PeerEditorDialog, QuickConnectDialog};
use super::{
    DesktopApp, Page, RdpBlockDialogKind, clipboard_policy_combo, config,
    has_rdp_auto_handoff_capability, is_local_rdp_session_without_software_override,
    is_rdp_session_error, projection, should_prompt_rdp_handoff_auth, theme,
};
use crate::config::{
    KeyboardMappingMode, MAX_SUPPORTED_BITRATE_KBPS, MAX_SUPPORTED_FPS, MIN_SUPPORTED_BITRATE_KBPS,
    MIN_SUPPORTED_FPS, ProjectionDisplayMode, RoleMode, SessionLaunchMode,
    generate_random_password,
};

const NAV_RAIL_WIDTH: f32 = 212.0;

impl DesktopApp {
    /// 绘制非会话模式下的完整 Windows App 壳层：左侧垂直导航栏 + 右侧内容区。
    pub(super) fn draw_connection_center_shell(&mut self, ui: &mut egui::Ui) {
        let active_sessions: Vec<ActiveSessionSummary> = self
            .sessions
            .iter()
            .enumerate()
            .map(|(idx, v)| ActiveSessionSummary {
                session_index: idx,
                profile_key: v.remote.display_profile_key(),
                label: v.label.clone(),
                route: v.route.clone(),
            })
            .collect();
        let all_cards = build_device_cards(
            &self.cfg,
            &self.peers,
            &active_sessions,
            DeviceFilterTab::All,
            "",
        );
        let favorite_count = all_cards.iter().filter(|c| c.is_favorite).count();
        let total_devices_count = all_cards.len();
        let host_status = self.host_status.lock().clone();
        let hosting_enabled = self.cfg.is_hosting_enabled();
        let incoming_count = host_status.sessions.len();

        // 左侧垂直导航栏。
        egui::Panel::left("windows-app-nav-rail")
            .exact_size(NAV_RAIL_WIDTH)
            .resizable(false)
            .show_separator_line(true)
            .frame(
                egui::Frame::new()
                    .fill(theme::BG_NAV)
                    .stroke(Stroke::NONE)
                    .inner_margin(Margin::symmetric(10, 14)),
            )
            .show(ui, |ui| {
                // 顶部品牌区与本机安全边界胶囊。
                ui.horizontal(|ui| {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("PrismaDesk")
                            .size(18.0)
                            .strong()
                            .color(theme::TEXT_PRIMARY),
                    );
                });
                ui.add_space(6.0);
                let (dot, pill_text, pill_fg) = if !hosting_enabled {
                    (
                        theme::STATUS_ONLINE,
                        "仅主控 · 零入站",
                        theme::STATUS_ONLINE,
                    )
                } else if self.windows_service_running {
                    (theme::STATUS_ONLINE, "后台服务运行中", theme::STATUS_ONLINE)
                } else {
                    (theme::STATUS_WARN, "允许被控已开启", theme::STATUS_WARN)
                };
                ui.horizontal(|ui| {
                    ui.add_space(2.0);
                    if theme::draw_status_pill(ui, dot, pill_text, pill_fg, true)
                        .on_hover_text("点击查看或切换本机受控权限与访问密码")
                        .clicked()
                    {
                        self.page = Page::HostAccess;
                    }
                });

                ui.add_space(16.0);
                if theme::draw_nav_item(
                    ui,
                    self.page == Page::Favorites,
                    "★",
                    "收藏",
                    (favorite_count > 0).then_some((favorite_count, theme::BG_CONTROL_HOVER)),
                )
                .clicked()
                {
                    self.page = Page::Favorites;
                }
                if theme::draw_nav_item(
                    ui,
                    self.page == Page::Devices,
                    "🖥",
                    "所有设备",
                    (total_devices_count > 0)
                        .then_some((total_devices_count, theme::BG_CONTROL_HOVER)),
                )
                .clicked()
                {
                    self.page = Page::Devices;
                }

                if !self.sessions.is_empty() {
                    ui.add_space(14.0);
                    ui.horizontal(|ui| {
                        ui.add_space(10.0);
                        ui.label(
                            RichText::new("活动会话")
                                .size(11.5)
                                .color(theme::TEXT_MUTED),
                        );
                    });
                    if theme::draw_nav_item(
                        ui,
                        false,
                        "⚡",
                        "回到远程桌面",
                        Some((self.sessions.len(), theme::ACCENT_LIGHT)),
                    )
                    .clicked()
                    {
                        self.page = Page::Remote;
                    }
                    let mut switch_to = None;
                    for (idx, sess) in self.sessions.iter().enumerate() {
                        let resp = ui.add(
                            egui::Button::new(
                                RichText::new(format!("  ● {}", sess.label))
                                    .size(12.5)
                                    .color(if idx == self.active_session_idx {
                                        theme::ACCENT_LIGHT
                                    } else {
                                        theme::TEXT_SECONDARY
                                    }),
                            )
                            .fill(Color32::TRANSPARENT)
                            .stroke(Stroke::NONE)
                            .min_size(Vec2::new(ui.available_width(), 28.0)),
                        );
                        if resp.clicked() {
                            switch_to = Some(idx);
                        }
                    }
                    if let Some(idx) = switch_to {
                        self.switch_active_session_tab(idx);
                        self.page = Page::Remote;
                    }
                }

                // 底部沉底导航项。
                ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                    if theme::draw_nav_item(ui, self.page == Page::Settings, "⚙", "设置", None)
                        .clicked()
                    {
                        self.page = Page::Settings;
                    }
                    if theme::draw_nav_item(
                        ui,
                        self.page == Page::HostAccess,
                        "🛡",
                        "本机访问",
                        (incoming_count > 0).then_some((incoming_count, theme::STATUS_WARN)),
                    )
                    .clicked()
                    {
                        self.page = Page::HostAccess;
                    }
                    ui.add_space(4.0);
                    ui.separator();
                });
            });

        // 右侧主内容区（左侧 1px 分隔线）。
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::BG_APP)
                    .inner_margin(Margin::symmetric(24, 18)),
            )
            .show(ui, |ui| {
                // 全局顶部通知横幅。
                if let Some(notice) = &self.notice {
                    let (bg, fg) = if notice.is_error {
                        (
                            Color32::from_rgba_unmultiplied(248, 114, 114, 24),
                            theme::STATUS_ERR,
                        )
                    } else {
                        (
                            Color32::from_rgba_unmultiplied(92, 214, 141, 22),
                            theme::STATUS_ONLINE,
                        )
                    };
                    egui::Frame::new()
                        .fill(bg)
                        .stroke(Stroke::new(
                            1.0,
                            Color32::from_rgba_unmultiplied(fg.r(), fg.g(), fg.b(), 85),
                        ))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.colored_label(fg, &notice.text);
                        });
                    ui.add_space(10.0);
                }

                match self.page {
                    Page::Favorites => self.draw_devices_center(ui, &active_sessions, true),
                    Page::Devices => self.draw_devices_center(ui, &active_sessions, false),
                    Page::HostAccess => {
                        egui::ScrollArea::vertical()
                            .id_salt("host-access-scroll")
                            .show(ui, |ui| self.draw_host_access_page(ui, &host_status));
                    }
                    Page::Settings => {
                        egui::ScrollArea::vertical()
                            .id_salt("settings-scroll")
                            .show(ui, |ui| self.draw_fluent_settings_page(ui));
                    }
                    Page::Remote => {}
                }
            });
    }

    /// 渲染「收藏」或「所有设备」连接中心（命令栏、筛选条、失败恢复横幅、卡片网格/列表）。
    fn draw_devices_center(
        &mut self,
        ui: &mut egui::Ui,
        active_sessions: &[ActiveSessionSummary],
        favorites_only: bool,
    ) {
        let filter_tab = if favorites_only {
            DeviceFilterTab::All
        } else {
            self.device_filter_tab
        };
        let mut cards = build_device_cards(
            &self.cfg,
            &self.peers,
            active_sessions,
            filter_tab,
            &self.device_search_query,
        );
        if favorites_only {
            cards.retain(|c| c.is_favorite);
        }

        // 顶部命令栏。
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                let heading = if favorites_only {
                    "收藏"
                } else {
                    "所有设备"
                };
                ui.label(RichText::new(heading).size(24.0).strong());
                let subtitle = if favorites_only {
                    format!("共 {} 台常用设备，双击卡片即可连接", cards.len())
                } else {
                    format!(
                        "共 {} 台设备 · 双击卡片连接 · 本机仅被动监听附近主机",
                        cards.len()
                    )
                };
                ui.label(
                    RichText::new(subtitle)
                        .size(12.5)
                        .color(theme::TEXT_SECONDARY),
                );
            });

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if theme::primary_button(ui, "+ 添加设备", true).clicked() {
                    self.release_captured_modifiers();
                    self.peer_editor_dialog = Some(PeerEditorDialog::new_add());
                }
                if ui
                    .button("⚡ 快速连接")
                    .on_hover_text("输入跨网设备号或 IP:端口 临时连接")
                    .clicked()
                {
                    self.release_captured_modifiers();
                    self.quick_connect_dialog = Some(QuickConnectDialog::new());
                }
                let list_selected = self.device_view_mode == DeviceViewMode::List;
                if ui
                    .selectable_label(list_selected, "☰")
                    .on_hover_text("列表视图")
                    .clicked()
                {
                    self.device_view_mode = DeviceViewMode::List;
                }
                let grid_selected = self.device_view_mode == DeviceViewMode::Grid;
                if ui
                    .selectable_label(grid_selected, "⊞")
                    .on_hover_text("卡片网格视图")
                    .clicked()
                {
                    self.device_view_mode = DeviceViewMode::Grid;
                }

                // 搜索框与一键清空。
                if !self.device_search_query.is_empty() && ui.small_button("✕").clicked() {
                    self.device_search_query.clear();
                }
                ui.add(
                    egui::TextEdit::singleline(&mut self.device_search_query)
                        .desired_width(210.0)
                        .hint_text("搜索名称、备注、设备号或 IP…"),
                );
            });
        });

        ui.add_space(10.0);

        // 「所有设备」页分类筛选胶囊。
        if !favorites_only {
            ui.horizontal(|ui| {
                for (tab, label) in [
                    (DeviceFilterTab::All, "全部"),
                    (DeviceFilterTab::NearbyOnline, "附近在线"),
                    (DeviceFilterTab::Saved, "已保存设备"),
                ] {
                    if ui
                        .selectable_label(self.device_filter_tab == tab, label)
                        .clicked()
                    {
                        self.device_filter_tab = tab;
                    }
                }
            });
            ui.add_space(8.0);
        }

        // 未成功的后台连接恢复横幅（不将用户强行踢入空白远程页）。
        if let Some(action) = self.recovery_panel(ui) {
            self.apply_recovery_action(action);
            ui.add_space(8.0);
        }

        // 收集卡片动作后统一应用，避免借用冲突。
        let mut pending_action: Option<DeviceCardAction> = None;
        let has_default_server = !self.cfg.server.signaling.trim().is_empty();
        let busy = self.connecting.is_some();

        egui::ScrollArea::vertical()
            .id_salt("devices-center-scroll")
            .show(ui, |ui| {
                if cards.is_empty() {
                    draw_empty_devices_state(
                        ui,
                        favorites_only,
                        !self.device_search_query.trim().is_empty(),
                        &mut pending_action,
                    );
                    return;
                }

                match self.device_view_mode {
                    DeviceViewMode::Grid => {
                        let avail_w = ui.available_width().max(260.0);
                        let spacing = 14.0;
                        let cols =
                            ((avail_w + spacing) / (268.0 + spacing)).floor().max(1.0) as usize;
                        let card_w = ((avail_w - spacing * (cols.saturating_sub(1) as f32))
                            / (cols as f32))
                            .max(220.0);

                        for chunk in cards.chunks(cols) {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = spacing;
                                for card in chunk {
                                    draw_pc_card(
                                        ui,
                                        card,
                                        card_w,
                                        has_default_server,
                                        busy,
                                        &mut pending_action,
                                    );
                                }
                            });
                            ui.add_space(spacing);
                        }
                    }
                    DeviceViewMode::List => {
                        for card in &cards {
                            draw_pc_list_row(
                                ui,
                                card,
                                has_default_server,
                                busy,
                                &mut pending_action,
                            );
                            ui.add_space(6.0);
                        }
                    }
                }
            });

        if let Some(action) = pending_action {
            self.apply_device_card_action(action);
        }
    }

    fn apply_device_card_action(&mut self, action: DeviceCardAction) {
        match action {
            DeviceCardAction::OpenAddDialog => {
                self.release_captured_modifiers();
                self.peer_editor_dialog = Some(PeerEditorDialog::new_add());
            }
            DeviceCardAction::ClearSearch => {
                self.device_search_query.clear();
            }
            DeviceCardAction::ConnectDefault(card) => {
                if let Some(idx) = card.connected_session_idx {
                    self.switch_active_session_tab(idx);
                    self.page = Page::Remote;
                } else {
                    self.initiate_card_connect(&card, None);
                }
            }
            DeviceCardAction::ConnectParallel(card) => {
                self.initiate_card_connect(&card, None);
            }
            DeviceCardAction::ConnectLan(card) => {
                self.initiate_card_connect(&card, Some(CardRoutePreference::LanOnly));
            }
            DeviceCardAction::ConnectCluster(card) => {
                self.initiate_card_connect(&card, Some(CardRoutePreference::ClusterOnly));
            }
            DeviceCardAction::SwitchToSession(idx) => {
                self.switch_active_session_tab(idx);
                self.page = Page::Remote;
            }
            DeviceCardAction::ToggleFavorite(key) => {
                let fav = self.cfg.toggle_favorite(&key);
                self.save_config();
                self.notify(
                    if fav {
                        "已加入收藏"
                    } else {
                        "已从收藏移除"
                    },
                    false,
                );
            }
            DeviceCardAction::Edit(card) => {
                self.release_captured_modifiers();
                let dialog = if let Some(idx) = card.manual_index {
                    PeerEditorDialog::edit_manual(&self.cfg, idx)
                } else if let Some(peer) = &card.lan_peer {
                    Some(PeerEditorDialog::edit_lan(
                        &self.cfg,
                        card.storage_key.clone(),
                        peer.beacon.device_id.clone(),
                        peer.beacon.device_name.clone(),
                        peer.beacon.signaling.clone().unwrap_or_default(),
                    ))
                } else {
                    None
                };
                self.peer_editor_dialog = dialog;
            }
            DeviceCardAction::EditProjection(card) => {
                self.release_captured_modifiers();
                self.open_device_projection_editor(&card.storage_key, &card.display_name);
            }
            DeviceCardAction::CopyIdentifier(value) => {
                self.copy_to_clipboard(&value);
                self.notify("已复制设备标识到剪贴板", false);
            }
            DeviceCardAction::ClearCredential(key) => {
                self.cfg.saved_device_passwords.remove(&key);
                self.cfg.passwordless_devices.remove(&key);
                self.save_config();
                self.notify("已清除此设备保存的凭据记录", false);
            }
            DeviceCardAction::ResetPin(index) => {
                if let Some(peer) = self.cfg.manual_peers.get_mut(index) {
                    peer.pinned_host_pubkey.clear();
                    self.save_config();
                    self.notify("已重置钉扎：下次连接将重新信任首次协商的主机公钥", false);
                }
            }
            DeviceCardAction::RemoveManual { index, storage_key } => {
                if index < self.cfg.manual_peers.len() {
                    self.cfg.manual_peers.remove(index);
                    self.cfg.favorite_devices.remove(&storage_key);
                    self.cfg.saved_device_passwords.remove(&storage_key);
                    self.cfg.passwordless_devices.remove(&storage_key);
                    self.cfg.device_aliases.remove(&storage_key);
                    self.save_config();
                    self.notify("已从设备列表移除", false);
                }
            }
        }
    }

    /// 渲染独立的「本机访问（受控权限）」专页。
    fn draw_host_access_page(&mut self, ui: &mut egui::Ui, status: &crate::host::HostStatus) {
        ui.set_max_width(820.0);
        ui.label(RichText::new("本机访问").size(24.0).strong());
        ui.label(
            RichText::new(
                "控制其他电脑是否可以发现或连入本机。默认严格仅主控，远端绝无可能反向控制本机。",
            )
            .size(12.5)
            .color(theme::TEXT_SECONDARY),
        );
        ui.add_space(12.0);

        // 卡片 1：安全角色切换（即时保存并生效）。
        let hosting_now = self.cfg.is_hosting_enabled();
        theme::card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("工作角色与安全边界").size(15.0).strong());
            ui.add_space(6.0);
            ui.columns(2, |cols| {
                let ctl_selected = !hosting_now;
                let ctl_resp = draw_role_choice_card(
                    &mut cols[0],
                    ctl_selected,
                    theme::STATUS_ONLINE,
                    "🛡 严格仅主控端（推荐）",
                    "零入站 UDP 监听、零被控信令注册、零局域网信标广播；只控制他人，不被发现或反控。",
                );
                if ctl_resp.clicked() && hosting_now {
                    self.cfg.enforce_controller_only();
                    self.save_config();
                    self.start_services();
                    self.notify("已切换为严格仅主控模式", false);
                }

                let host_resp = draw_role_choice_card(
                    &mut cols[1],
                    hosting_now,
                    theme::STATUS_WARN,
                    "⇄ 允许其他设备控制本机",
                    "开放局域网直连或信令注册，凭本机访问密码（或显式免密）接收远程桌面连接。",
                );
                if host_resp.clicked() && !hosting_now {
                    self.cfg.enable_hosting();
                    self.save_config();
                    // Suppress the passive guard modal inside `start_services` when we are about
                    // to trigger the one-time UAC helper install directly on this click.
                    let need_one_time_auth = should_prompt_rdp_handoff_auth(
                        true,
                        self.rdp_handoff_ready,
                        self.rdp_handoff_legacy,
                        self.windows_service_running,
                        is_local_rdp_session_without_software_override(),
                    );
                    if need_one_time_auth {
                        self.local_rdp_session_warned = true;
                    }
                    self.start_services();
                    #[cfg(windows)]
                    if need_one_time_auth {
                        match self.authorize_rdp_handoff_helper() {
                            Ok(()) => {
                                self.notify(
                                    "已开启允许被控待连接并完成自动断 RDP 授权（零后台常驻）",
                                    false,
                                );
                            }
                            Err(err) => {
                                self.open_rdp_block_dialog(
                                    RdpBlockDialogKind::LocalHostNeedsHandoffAuth,
                                );
                                self.notify(
                                    format!("待连接已开启，但自动断 RDP 切换尚未完成授权：{err}"),
                                    true,
                                );
                            }
                        }
                    } else if is_local_rdp_session_without_software_override() {
                        self.notify(
                            "已开启允许被控待连接（当前处于 RDP，远端连入验密通过后将自动断开 RDP 切回物理显卡）",
                            false,
                        );
                    } else {
                        self.notify("已开启允许被控模式", false);
                    }
                    #[cfg(not(windows))]
                    self.notify("已开启允许被控模式", false);
                }
            });
        });

        ui.add_space(12.0);

        // 卡片 2：本机连接凭据（设备号、访问密码、免密开关）。
        theme::card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("本机连接凭据").size(15.0).strong());
            if !hosting_now {
                ui.label(
                    RichText::new("当前处于「仅主控」模式，本机未开放任何入站访问。")
                        .color(theme::TEXT_SECONDARY)
                        .size(12.5),
                );
            }
            ui.add_space(6.0);
            egui::Grid::new("host-credentials-grid")
                .num_columns(2)
                .spacing([16.0, 10.0])
                .min_col_width(90.0)
                .show(ui, |ui| {
                    ui.label("本机名称");
                    ui.horizontal(|ui| {
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut self.draft.device_name)
                                .desired_width(220.0),
                        );
                        if ui
                            .add_enabled(
                                self.draft.device_name != self.cfg.device_name,
                                egui::Button::new("应用名称"),
                            )
                            .clicked()
                            || (resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                        {
                            self.cfg.device_name = self.draft.device_name.clone();
                            self.save_config();
                            self.start_services();
                            self.notify("已更新本机名称", false);
                        }
                    });
                    ui.end_row();

                    ui.label("本机设备号");
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(&self.cfg.device_id)
                                .monospace()
                                .size(14.5)
                                .strong(),
                        );
                        if ui.button("📋 复制").clicked() {
                            let id = self.cfg.device_id.clone();
                            self.copy_to_clipboard(&id);
                            self.notify("已复制本机设备号", false);
                        }
                    });
                    ui.end_row();

                    ui.label("访问密码");
                    if self.cfg.is_passwordless() {
                        ui.colored_label(
                            theme::STATUS_WARN,
                            "当前为无密码访问（任何能连到本机端口的人都可直接连接）",
                        );
                    } else {
                        ui.horizontal(|ui| {
                            let displayed = if self.show_host_password {
                                self.cfg.password.clone()
                            } else {
                                "••••••••".to_owned()
                            };
                            ui.label(RichText::new(displayed).monospace().size(14.5).strong());
                            let eye = if self.show_host_password {
                                "隐藏"
                            } else {
                                "显示"
                            };
                            if ui.button(eye).clicked() {
                                self.show_host_password = !self.show_host_password;
                            }
                            if ui.button("📋 复制").clicked() {
                                let pw = self.cfg.password.clone();
                                self.copy_to_clipboard(&pw);
                                self.notify("已复制访问密码到剪贴板", false);
                            }
                            if ui.button("🔄 重新生成").clicked() {
                                self.cfg.password = generate_random_password();
                                self.save_config();
                                self.start_services();
                                self.notify("已生成并启用新的 8 位访问密码", false);
                            }
                        });
                    }
                    ui.end_row();
                });

            ui.add_space(4.0);
            let mut passwordless = self.cfg.is_passwordless();
            if ui
                .checkbox(&mut passwordless, "允许无密码直接访问本机")
                .changed()
            {
                self.cfg.set_passwordless(passwordless);
                self.save_config();
                self.start_services();
                self.notify(
                    if passwordless {
                        "已开启无密码访问"
                    } else {
                        "已恢复访问密码保护"
                    },
                    false,
                );
            }
        });

        #[cfg(windows)]
        {
            ui.add_space(12.0);
            theme::card_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new("高权限窗口控制（任务管理器）与独占踢断 RDP 助手")
                        .size(15.0)
                        .strong(),
                );
                ui.add_space(4.0);
                if self.rdp_handoff_ready {
                    ui.colored_label(
                        theme::STATUS_ONLINE,
                        "● 高权限输入与独占切换助手已就绪（零后台常驻 · 支持控制任务管理器/管理员窗口，远端登录自动踢掉所有 RDP 及旧远控连接）",
                    );
                    if !prismadesk_host::is_idd_reset_handoff_ready() {
                        ui.add_space(4.0);
                        ui.colored_label(
                            theme::STATUS_WARN,
                            "⚠ 检测到 v2 助手尚未包含虚拟屏自动重置能力",
                        );
                        if theme::primary_button(
                            ui,
                            "一键升级助手至 v3（解锁残留虚拟屏自动清理）",
                            true,
                        )
                        .clicked()
                        {
                            match self.authorize_rdp_handoff_helper() {
                                Ok(()) => self.notify(
                                    "已升级按需助手至 v3，下次启动或点击清理按钮即可自动重置残留虚拟显示器",
                                    false,
                                ),
                                Err(err) => self.notify(err, true),
                            }
                        }
                    }
                    ui.add_space(4.0);
                    if ui.small_button("撤销助手授权").clicked() {
                        match prismadesk_host::uninstall_handoff_helper("--uninstall-rdp-handoff") {
                            Ok(()) => {
                                self.rdp_handoff_ready = prismadesk_host::is_handoff_ready();
                                self.rdp_handoff_legacy = prismadesk_host::is_legacy_handoff_installed();
                                self.rdp_handoff_ready_atomic
                                    .store(self.rdp_handoff_ready, std::sync::atomic::Ordering::Release);
                                self.rdp_handoff_legacy_atomic
                                    .store(self.rdp_handoff_legacy, std::sync::atomic::Ordering::Release);
                                self.notify("已移除按需控制台与高权限输入助手", false);
                            }
                            Err(err) => self.notify(err, true),
                        }
                    }
                } else {
                    if self.rdp_handoff_legacy {
                        ui.colored_label(
                            theme::STATUS_WARN,
                            "⚠ 检测到旧版切换助手：请点击下方按钮升级一次，即可解锁「任务管理器 / 管理员窗口」键鼠控制与全远程会话踢除。",
                        );
                    } else {
                        ui.label(
                            RichText::new(
                                "推荐：仅需一次授权（平时 0 后台进程、不锁程序文件、不影响正常 RDP），即可在远控时操控任务管理器与管理员窗口，并在登录时自动踢掉 RDP 及其它所有远程连接。",
                            )
                            .color(theme::TEXT_SECONDARY)
                            .size(12.5),
                        );
                    }
                    ui.add_space(6.0);
                    let action_text = if self.rdp_handoff_legacy {
                        "一键升级高权限控制与自动断 RDP 助手（零后台常驻）"
                    } else {
                        "一键授权高权限控制与自动断 RDP 切换（零后台常驻）"
                    };
                    if theme::primary_button(ui, action_text, true).clicked() {
                        match self.authorize_rdp_handoff_helper() {
                            Ok(()) => self.notify(
                                "已完成高权限输入与自动断 RDP 助手授权！现在可流畅控制任务管理器并独占接管桌面",
                                false,
                            ),
                            Err(err) => self.notify(err, true),
                        }
                    }
                }

                ui.add_space(10.0);
                ui.separator();
                ui.add_space(6.0);
                ui.label(
                    RichText::new("可选：开机锁屏 / UAC 安全桌面常驻系统服务")
                        .size(13.5)
                        .strong(),
                );
                ui.add_space(2.0);
                if self.windows_service_running {
                    ui.colored_label(
                        theme::STATUS_ONLINE,
                        "● 系统服务正在运行（支持冷启动未登录锁屏界面与全屏 UAC 直连）",
                    );
                    ui.add_space(6.0);
                    if ui.button("停用并卸载后台系统服务").clicked() {
                        match crate::service_win::uninstall() {
                            Ok(()) => {
                                self.start_services();
                                self.notify("已停用后台系统服务", false);
                            }
                            Err(err) => self.notify(err, true),
                        }
                    }
                } else {
                    ui.label(
                        RichText::new("仅在需要冷启动无人登录开机锁屏直连或操作全屏 UAC 安全桌面时启用；日常桌面与 RDP 待连接无需开启此常驻服务。")
                            .color(theme::TEXT_SECONDARY)
                            .size(12.0),
                    );
                    ui.add_space(6.0);
                    if ui.button("启用开机锁屏无人值守系统服务").clicked() {
                        self.cfg.enable_hosting();
                        self.save_config();
                        match crate::service_win::install_and_start(&self.cfg_path) {
                            Ok(()) => {
                                self.start_services();
                                self.notify(
                                    "后台系统服务已启用！开机锁屏与 UAC 界面均可直接连接",
                                    false,
                                );
                            }
                            Err(err) => self.notify(err, true),
                        }
                    }
                }

                ui.add_space(10.0);
                ui.separator();
                ui.add_space(6.0);
                ui.label(
                    RichText::new("虚拟显示器维护")
                        .size(13.5)
                        .strong(),
                );
                ui.add_space(2.0);
                ui.label(
                    RichText::new(
                        "若曾因异常退出导致系统显示设置中残留多余虚拟屏幕，可在此安全重启 PrismaDesk IDD 虚拟显示器驱动（不影响物理显卡与 RDP）。",
                    )
                    .color(theme::TEXT_SECONDARY)
                    .size(12.0),
                );
                ui.add_space(6.0);
                if ui.button("🧹 清理残留虚拟显示器").clicked() {
                    let pipe = prismadesk_host::virtual_display::DEFAULT_IDD_PIPE_PATH;
                    let swept = prismadesk_host::virtual_display::sweep_persisted_idd_leases(
                        pipe, true,
                    );
                    let reclaimed =
                        prismadesk_host::virtual_display::reclaim_orphans_via_idd_pipe(pipe);
                    let reset_res = prismadesk_host::reset_idd_driver_or_upgrade_helper(
                        "--install-rdp-handoff",
                    );
                    self.rdp_handoff_ready = prismadesk_host::is_handoff_ready();
                    self.rdp_handoff_legacy = prismadesk_host::is_legacy_handoff_installed();
                    self.rdp_handoff_ready_atomic
                        .store(self.rdp_handoff_ready, std::sync::atomic::Ordering::Release);
                    self.rdp_handoff_legacy_atomic
                        .store(self.rdp_handoff_legacy, std::sync::atomic::Ordering::Release);
                    match reset_res {
                        Ok(true) => {
                            let active = prismadesk_host::virtual_display::wait_for_idd_pipe_ready(
                                pipe,
                                std::time::Duration::from_secs(5),
                            );
                            let active_text = active
                                .map(|n| format!("当前活动虚拟屏：{n}"))
                                .unwrap_or_else(|| "正在等待 IDD 管道重新就绪".to_owned());
                            let extra = if swept > 0 || reclaimed {
                                format!("（已回收租约 {swept} 块）")
                            } else {
                                String::new()
                            };
                            self.notify(
                                format!(
                                    "已重启 PrismaDesk IDD 虚拟显示器驱动{extra}，{active_text}"
                                ),
                                false,
                            );
                        }
                        Ok(false) => self.notify(
                            "未检测到已安装的 PrismaDesk IDD 虚拟显示器驱动".to_owned(),
                            true,
                        ),
                        Err(err) => self.notify(err, true),
                    }
                }
            });
        }

        ui.add_space(12.0);

        // 卡片 3：网络监听状态与正在控制本机的会话。
        theme::card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("监听状态与当前连入会话").size(15.0).strong());
            ui.add_space(4.0);
            let incoming_line = if !hosting_now {
                "入站监听：严格关闭（仅主控）".to_owned()
            } else if self.windows_service_running {
                format!("入站监听：系统服务托管（直连端口 :{}）", self.cfg.direct_port)
            } else if status.direct_listening {
                format!("入站监听：局域网直连 :{}", status.direct_port)
            } else {
                "入站监听：端口不可用".to_owned()
            };
            let server_line = if self.cfg.server.signaling.trim().is_empty() {
                "信令服务器：未配置（仅局域网直连）".to_owned()
            } else if !hosting_now {
                "信令服务器：仅出站主控".to_owned()
            } else if status.registered {
                format!("信令服务器：已注册（{}）", self.cfg.server.signaling)
            } else {
                format!("信令服务器：未连接（{}）", self.cfg.server.signaling)
            };
            ui.label(RichText::new(incoming_line).color(theme::TEXT_SECONDARY));
            ui.label(RichText::new(server_line).color(theme::TEXT_SECONDARY));
            if let Some(disc) = &self.discovery {
                ui.label(
                    RichText::new(format!(
                        "局域网发现：端口 :{} · 广播信标：{}（已发包：{}）",
                        disc.local_port(),
                        if disc.is_announce_enabled() {
                            "开启"
                        } else {
                            "严格静默（仅被动监听）"
                        },
                        disc.announced_packets()
                    ))
                    .color(theme::TEXT_SECONDARY),
                );
            }
            if let Some(error) = &status.last_error {
                ui.colored_label(theme::STATUS_ERR, error);
            }
            if hosting_now && is_local_rdp_session_without_software_override() {
                if has_rdp_auto_handoff_capability(
                    self.rdp_handoff_ready,
                    self.windows_service_running,
                ) {
                    ui.colored_label(
                        theme::STATUS_ONLINE,
                        "● 当前处于 RDP 会话 · 待连接已就绪（远端连入并通过密码验证后将自动断开 RDP 切换至物理显卡）",
                    );
                } else if !status
                    .last_error
                    .as_deref()
                    .is_some_and(is_rdp_session_error)
                {
                    ui.colored_label(
                        theme::STATUS_WARN,
                        "⚠ 当前处于 RDP 会话：待连接监听已启动，但尚未授权自动断 RDP 切换助手，请点击上方按钮完成一次性授权",
                    );
                }
            }
            if !status.sessions.is_empty() {
                ui.add_space(6.0);
                ui.separator();
                ui.label(RichText::new("正在控制本机的会话").strong());
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                for session in &status.sessions {
                    let via = if session.via == "lan" {
                        "局域网直连"
                    } else {
                        "信令中继/打洞"
                    };
                    ui.label(format!(
                        "● {} · {via} · 已连接 {} 秒",
                        session.peer,
                        now.saturating_sub(session.since_unix)
                    ));
                }
            }
        });
    }

    /// 渲染 Fluent 分组卡片式全局「设置」页（原角色与密码管理已迁至「本机访问」）。
    fn draw_fluent_settings_page(&mut self, ui: &mut egui::Ui) {
        ui.set_max_width(820.0);
        ui.label(RichText::new("设置").size(24.0).strong());
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("配置全局会话启动方式、多屏投送、音视频与信令服务器。")
                    .size(12.5)
                    .color(theme::TEXT_SECONDARY),
            );
            if ui.link("管理本机被控权限与访问密码 →").clicked() {
                self.page = Page::HostAccess;
            }
        });
        ui.add_space(12.0);

        // 卡片 1：会话启动与多屏投射。
        theme::card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("会话启动与多屏投射").size(15.0).strong());
            ui.add_space(6.0);
            egui::Grid::new("settings-launch-grid")
                .num_columns(2)
                .spacing([16.0, 10.0])
                .min_col_width(140.0)
                .show(ui, |ui| {
                    ui.label("连接后默认视图");
                    egui::ComboBox::from_id_salt("settings-launch-mode")
                        .width(260.0)
                        .selected_text(self.draft.session_launch_mode.label())
                        .show_ui(ui, |ui| {
                            for mode in SessionLaunchMode::ALL {
                                ui.selectable_value(
                                    &mut self.draft.session_launch_mode,
                                    mode,
                                    mode.label(),
                                )
                                .on_hover_text(mode.description());
                            }
                        });
                    ui.end_row();

                    ui.label("多屏投送方式");
                    egui::ComboBox::from_id_salt("settings-projection-mode")
                        .width(260.0)
                        .selected_text(self.draft.projection_display_mode.label())
                        .show_ui(ui, |ui| {
                            for mode in ProjectionDisplayMode::ALL {
                                ui.selectable_value(
                                    &mut self.draft.projection_display_mode,
                                    mode,
                                    mode.label(),
                                )
                                .on_hover_text(mode.description());
                            }
                        });
                    ui.end_row();
                });

            ui.add_space(4.0);
            ui.checkbox(
                &mut self.draft.multi_screen_all_at_once,
                "窗口内默认以屏幕墙平铺远端全部显示器",
            );
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(
                    &mut self.draft.match_client_resolution,
                    "连接时自动匹配本机屏幕参数",
                );
                if ui.button("逐屏配置分辨率、刷新率与缩放…").clicked() {
                    self.projection_editor = Some(projection::Editor::defaults(&self.draft));
                }
            });
            ui.label(
                RichText::new("单台设备可在卡片菜单「投射与显示设置…」中单独覆盖以上参数。")
                    .size(12.0)
                    .color(theme::TEXT_MUTED),
            );
        });

        ui.add_space(12.0);

        // 卡片 2：音频与剪贴板安全。
        theme::card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("音频与剪贴板安全").size(15.0).strong());
            ui.add_space(6.0);
            ui.checkbox(
                &mut self.draft.audio_enabled,
                "连接时默认开启远端低延迟音频同步",
            );
            ui.horizontal(|ui| {
                ui.label("默认剪贴板安全策略");
                clipboard_policy_combo(
                    ui,
                    "settings-clip-policy",
                    &mut self.draft.clipboard_policy,
                );
            });
            ui.horizontal(|ui| {
                ui.label("全局默认键盘映射");
                egui::ComboBox::from_id_salt("settings-keyboard-mapping")
                    .width(240.0)
                    .selected_text(self.draft.keyboard_mapping_mode.label())
                    .show_ui(ui, |ui| {
                        for mode in KeyboardMappingMode::ALL {
                            ui.selectable_value(
                                &mut self.draft.keyboard_mapping_mode,
                                mode,
                                mode.label(),
                            );
                        }
                    });
            });
            ui.checkbox(
                &mut self.draft.mac_auto_clipboard_sync,
                "Mac 自动同步本机纯文本剪贴板（默认关闭；仅在已接管且未暂停时同步新变化）",
            );
            ui.label(
                RichText::new(
                    "本期仅自动同步纯文本（中文、英文、表情、换行与制表符），不含图片、富文本与文件。",
                )
                .size(11.5)
                .color(theme::TEXT_MUTED),
            );
        });

        ui.add_space(12.0);

        // 卡片 3：自建信令与中继服务器。
        theme::card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("自建信令与中继服务器").size(15.0).strong());
            ui.label(
                RichText::new("跨网连接必需；留空则仅支持局域网与固定 IP 直连。")
                    .size(12.0)
                    .color(theme::TEXT_MUTED),
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label("信令地址");
                ui.add(
                    egui::TextEdit::singleline(&mut self.draft.server.signaling)
                        .desired_width(260.0)
                        .hint_text("host:21116"),
                );
            });
            ui.collapsing("高级：STUN / UDP 中继 / 集群密钥", |ui| {
                egui::Grid::new("settings-cluster-adv")
                    .num_columns(2)
                    .spacing([14.0, 8.0])
                    .show(ui, |ui| {
                        ui.label("STUN 主端口");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.draft.server.stun_primary)
                                .desired_width(240.0)
                                .hint_text("留空 = 信令主机:21117"),
                        );
                        ui.end_row();
                        ui.label("STUN 副端口");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.draft.server.stun_secondary)
                                .desired_width(240.0)
                                .hint_text("留空 = 信令主机:21118"),
                        );
                        ui.end_row();
                        ui.label("UDP 中继");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.draft.server.relay_udp)
                                .desired_width(240.0)
                                .hint_text("留空 = 信令主机:21119"),
                        );
                        ui.end_row();
                        ui.label("集群密钥");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.draft.server.cluster_key)
                                .password(true)
                                .desired_width(240.0),
                        );
                        ui.end_row();
                    });
            });
        });

        ui.add_space(12.0);

        // 卡片 4：视频编码与传输。
        theme::card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("视频编码与网络端口").size(15.0).strong());
            ui.add_space(6.0);
            egui::Grid::new("settings-video-grid")
                .num_columns(2)
                .spacing([16.0, 10.0])
                .min_col_width(120.0)
                .show(ui, |ui| {
                    ui.label("画质偏好档位");
                    egui::ComboBox::from_id_salt("quality")
                        .width(220.0)
                        .selected_text(match self.draft.quality.as_str() {
                            "lossless" => "真无损（局域网推荐）",
                            "adaptive" => "广域网自适应",
                            _ => "4:4:4 视觉无损",
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.draft.quality,
                                "444".into(),
                                "4:4:4 视觉无损",
                            );
                            ui.selectable_value(
                                &mut self.draft.quality,
                                "lossless".into(),
                                "真无损（局域网推荐）",
                            );
                            ui.selectable_value(
                                &mut self.draft.quality,
                                "adaptive".into(),
                                "广域网自适应",
                            );
                        });
                    ui.end_row();

                    ui.label("视频帧率上限");
                    ui.add(
                        egui::Slider::new(
                            &mut self.draft.max_fps,
                            MIN_SUPPORTED_FPS..=MAX_SUPPORTED_FPS,
                        )
                        .suffix(" fps"),
                    );
                    ui.end_row();

                    ui.label("最高码率（本机被控每轨）");
                    ui.add(
                        egui::Slider::new(
                            &mut self.draft.max_bitrate_kbps,
                            MIN_SUPPORTED_BITRATE_KBPS..=MAX_SUPPORTED_BITRATE_KBPS,
                        )
                        .suffix(" kbps"),
                    );
                    ui.end_row();

                    ui.label("远控总带宽上限（主控端）");
                    egui::ComboBox::from_id_salt("bandwidth-profile")
                        .width(220.0)
                        .selected_text(self.draft.bandwidth_profile.label())
                        .show_ui(ui, |ui| {
                            for profile in config::BandwidthProfile::ALL {
                                ui.selectable_value(
                                    &mut self.draft.bandwidth_profile,
                                    profile,
                                    profile.label(),
                                );
                            }
                        });
                    ui.end_row();

                    if self.draft.bandwidth_profile == config::BandwidthProfile::Custom {
                        ui.label("自定义总上限");
                        ui.add(
                            egui::Slider::new(
                                &mut self.draft.remote_bandwidth_cap_mbps,
                                config::MIN_REMOTE_BANDWIDTH_CAP_MBPS
                                    ..=config::MAX_REMOTE_BANDWIDTH_CAP_MBPS,
                            )
                            .suffix(" Mbps"),
                        );
                        ui.end_row();
                    }

                    ui.label("广域网色彩策略");
                    ui.checkbox(
                        &mut self.draft.wan_prefer_yuv420,
                        "广域网/Tailscale 优先使用 4:2:0 流畅色度（推荐）",
                    );
                    ui.end_row();

                    ui.label("局域网直连端口");
                    ui.add(egui::DragValue::new(&mut self.draft.direct_port).range(1024..=65535));
                    ui.end_row();

                    ui.label("ffmpeg 路径");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.draft.ffmpeg)
                            .desired_width(260.0)
                            .hint_text("留空自动查找"),
                    );
                    ui.end_row();
                });
        });

        ui.add_space(14.0);

        // 底部保存操作栏（仅保留非秘密偏好差异比较，角色/密码已在「本机访问」即时生效）。
        let dirty = self.draft != self.cfg;
        theme::card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                if dirty {
                    ui.colored_label(theme::STATUS_WARN, "● 有未保存的更改");
                } else {
                    ui.label(RichText::new("设置已同步").color(theme::TEXT_MUTED));
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if theme::primary_button(ui, "保存并应用", dirty).clicked() {
                        // 保持与「本机访问」页即时保存的角色/密码/收藏/备注/凭据一致，仅应用设置页负责的偏好。
                        let mut next = self.cfg.clone();
                        next.session_launch_mode = self.draft.session_launch_mode;
                        next.projection_display_mode = self.draft.projection_display_mode;
                        next.multi_screen_all_at_once = self.draft.multi_screen_all_at_once;
                        next.match_client_resolution = self.draft.match_client_resolution;
                        next.display_modes = self.draft.display_modes.clone();
                        next.audio_enabled = self.draft.audio_enabled;
                        next.clipboard_policy = self.draft.clipboard_policy;
                        next.keyboard_mapping_mode = self.draft.keyboard_mapping_mode;
                        next.mac_auto_clipboard_sync = self.draft.mac_auto_clipboard_sync;
                        next.mac_auto_clipboard_prompted = self.draft.mac_auto_clipboard_prompted
                            || self.draft.mac_auto_clipboard_sync;
                        next.server = self.draft.server.clone();
                        next.quality = self.draft.quality.clone();
                        next.max_fps = self.draft.max_fps;
                        next.max_bitrate_kbps = self.draft.max_bitrate_kbps;
                        next.bandwidth_profile = self.draft.bandwidth_profile;
                        next.remote_bandwidth_cap_mbps = self.draft.remote_bandwidth_cap_mbps;
                        next.wan_prefer_yuv420 = self.draft.wan_prefer_yuv420;
                        next.direct_port = self.draft.direct_port;
                        next.ffmpeg = self.draft.ffmpeg.clone();
                        if let Err(err) = config::save(&next, &self.cfg_path) {
                            self.notify(format!("保存配置失败：{err}"), true);
                        } else {
                            let need_handoff_prompt = next.role_mode == RoleMode::HostOrPeer
                                && should_prompt_rdp_handoff_auth(
                                    next.is_hosting_enabled(),
                                    self.rdp_handoff_ready,
                                    self.rdp_handoff_legacy,
                                    self.windows_service_running,
                                    is_local_rdp_session_without_software_override(),
                                );
                            self.cfg = next.clone();
                            self.draft = next;
                            for viewer in &self.sessions {
                                viewer.remote.refresh_bandwidth_control(
                                    &self.cfg,
                                    viewer.audio_enabled,
                                    true,
                                );
                            }
                            if need_handoff_prompt {
                                self.local_rdp_session_warned = true;
                            }
                            self.start_services();
                            if need_handoff_prompt {
                                self.open_rdp_block_dialog(
                                    RdpBlockDialogKind::LocalHostNeedsHandoffAuth,
                                );
                            }
                            self.notify("设置已保存并生效", false);
                        }
                    }
                    if ui
                        .add_enabled(dirty, egui::Button::new("放弃修改"))
                        .clicked()
                    {
                        self.draft = self.cfg.clone();
                    }
                });
            });
            ui.label(
                RichText::new(format!("配置文件：{}", self.cfg_path.display()))
                    .size(11.5)
                    .color(theme::TEXT_MUTED),
            );
        });
    }
}

/// 卡片路由偏好（融合卡片的右键菜单可显式指定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CardRoutePreference {
    LanOnly,
    ClusterOnly,
}

enum DeviceCardAction {
    OpenAddDialog,
    ClearSearch,
    ConnectDefault(DeviceCardItem),
    ConnectParallel(DeviceCardItem),
    ConnectLan(DeviceCardItem),
    ConnectCluster(DeviceCardItem),
    SwitchToSession(usize),
    ToggleFavorite(String),
    Edit(DeviceCardItem),
    EditProjection(DeviceCardItem),
    CopyIdentifier(String),
    ClearCredential(String),
    ResetPin(usize),
    RemoveManual { index: usize, storage_key: String },
}

fn draw_role_choice_card(
    ui: &mut egui::Ui,
    selected: bool,
    accent: Color32,
    title: &str,
    desc: &str,
) -> egui::Response {
    let desired = Vec2::new(ui.available_width(), 92.0);
    let (rect, response) = ui.allocate_exact_size(desired, Sense::click());
    let bg = if selected {
        Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 26)
    } else if response.hovered() {
        theme::BG_CARD_HOVER
    } else {
        theme::BG_CONTROL
    };
    let stroke_color = if selected {
        accent
    } else {
        theme::BORDER_SUBTLE
    };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(8), bg);
    painter.rect_stroke(
        rect,
        CornerRadius::same(8),
        Stroke::new(if selected { 1.6 } else { 1.0 }, stroke_color),
        StrokeKind::Inside,
    );
    let inner = rect.shrink2(Vec2::new(14.0, 12.0));
    ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
        ui.label(RichText::new(title).strong().color(if selected {
            accent
        } else {
            theme::TEXT_PRIMARY
        }));
        ui.add_space(4.0);
        ui.label(RichText::new(desc).size(12.0).color(theme::TEXT_SECONDARY));
    });
    response
}

fn draw_empty_devices_state(
    ui: &mut egui::Ui,
    favorites_only: bool,
    has_search: bool,
    out: &mut Option<DeviceCardAction>,
) {
    ui.add_space(48.0);
    ui.vertical_centered(|ui| {
        theme::card_frame().show(ui, |ui| {
            ui.set_max_width(420.0);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("🖥").size(36.0).color(theme::TEXT_MUTED));
                ui.add_space(8.0);
                let title = if has_search {
                    "没有找到匹配的设备"
                } else if favorites_only {
                    "还没有收藏常用设备"
                } else {
                    "暂未发现或添加任何设备"
                };
                ui.label(RichText::new(title).size(17.0).strong());
                ui.add_space(6.0);
                let tip = if has_search {
                    "试试更换关键词，或清空搜索条件查看全部设备。"
                } else if favorites_only {
                    "在「所有设备」页点击设备卡片右上角的星标 ☆，即可将常用主机固定到这里。"
                } else {
                    "在受控电脑的「本机访问」页开启允许被控后会自动出现在这里；也可直接手动添加跨网设备号或局域网 IP。"
                };
                ui.label(
                    RichText::new(tip)
                        .size(12.5)
                        .color(theme::TEXT_SECONDARY),
                );
                ui.add_space(12.0);
                if has_search {
                    if ui.button("清空搜索").clicked() {
                        *out = Some(DeviceCardAction::ClearSearch);
                    }
                } else if !favorites_only {
                    if theme::primary_button(ui, "+ 添加设备", true).clicked() {
                        *out = Some(DeviceCardAction::OpenAddDialog);
                    }
                }
            });
        });
    });
}

fn draw_pc_card(
    ui: &mut egui::Ui,
    card: &DeviceCardItem,
    card_w: f32,
    has_default_server: bool,
    busy: bool,
    out: &mut Option<DeviceCardAction>,
) {
    let thumb_h = (card_w * 0.44).clamp(96.0, 126.0);
    let body_h = 98.0;
    let total_h = thumb_h + body_h;
    let (rect, response) = ui.allocate_exact_size(Vec2::new(card_w, total_h), Sense::click());
    let hovered = response.hovered();
    let is_connected = card.connected_session_idx.is_some();

    let bg = if hovered {
        theme::BG_CARD_HOVER
    } else {
        theme::BG_CARD
    };
    let border = if is_connected {
        theme::ACCENT_LIGHT
    } else if hovered {
        theme::BORDER_HOVER
    } else {
        theme::BORDER_SUBTLE
    };
    let thumb_rect = egui::Rect::from_min_size(rect.min, Vec2::new(card_w, thumb_h));
    let thumb_state = if is_connected {
        theme::ThumbnailState::Connected
    } else if card.is_online_lan {
        theme::ThumbnailState::OnlineLan
    } else {
        theme::ThumbnailState::SavedOffline
    };
    {
        let painter = ui.painter();
        painter.rect_filled(rect, CornerRadius::same(10), bg);
        theme::draw_pc_thumbnail(painter, thumb_rect, thumb_state, &card.platform_hint);
    }

    // 顶部左上角在线状态胶囊。
    let badge_rect = egui::Rect::from_min_size(
        rect.min + Vec2::new(10.0, 10.0),
        Vec2::new(card_w - 86.0, 22.0),
    );
    ui.scope_builder(egui::UiBuilder::new().max_rect(badge_rect), |ui| {
        if is_connected {
            theme::draw_status_pill(
                ui,
                theme::ACCENT_LIGHT,
                "会话中",
                theme::ACCENT_LIGHT,
                false,
            );
        } else if card.is_online_lan {
            if card.is_busy {
                theme::draw_status_pill(
                    ui,
                    theme::STATUS_WARN,
                    "正被控制",
                    theme::STATUS_WARN,
                    false,
                );
            } else {
                theme::draw_status_pill(
                    ui,
                    theme::STATUS_ONLINE,
                    "在线",
                    theme::STATUS_ONLINE,
                    false,
                );
            }
        } else {
            theme::draw_status_pill(
                ui,
                theme::TEXT_MUTED,
                "已保存",
                theme::TEXT_SECONDARY,
                false,
            );
        }
    });

    // 顶部右上角收藏星标与更多菜单按钮。
    let actions_rect = egui::Rect::from_min_max(
        egui::Pos2::new(rect.right() - 68.0, rect.top() + 8.0),
        egui::Pos2::new(rect.right() - 8.0, rect.top() + 34.0),
    );
    ui.scope_builder(egui::UiBuilder::new().max_rect(actions_rect), |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            let star_text = if card.is_favorite { "★" } else { "☆" };
            let star_color = if card.is_favorite {
                theme::STATUS_WARN
            } else {
                theme::TEXT_SECONDARY
            };
            if ui
                .add(
                    egui::Button::new(RichText::new(star_text).color(star_color).size(14.0))
                        .fill(Color32::from_rgba_unmultiplied(12, 16, 24, 150))
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(5))
                        .min_size(Vec2::new(26.0, 24.0)),
                )
                .on_hover_text(if card.is_favorite {
                    "取消收藏"
                } else {
                    "加入收藏"
                })
                .clicked()
            {
                *out = Some(DeviceCardAction::ToggleFavorite(card.storage_key.clone()));
            }
            ui.menu_button(
                RichText::new("⋯").size(15.0).color(theme::TEXT_PRIMARY),
                |ui| {
                    render_card_context_menu(ui, card, has_default_server, busy, out);
                },
            );
        });
    });

    // 卡片下半部分信息与连接按钮。
    let body_rect = egui::Rect::from_min_max(
        egui::Pos2::new(rect.left() + 12.0, thumb_rect.bottom() + 9.0),
        egui::Pos2::new(rect.right() - 12.0, rect.bottom() - 10.0),
    );
    ui.scope_builder(egui::UiBuilder::new().max_rect(body_rect), |ui| {
        ui.spacing_mut().item_spacing.y = 3.0;
        ui.add(egui::Label::new(RichText::new(&card.display_name).size(14.5).strong()).truncate());
        ui.add(
            egui::Label::new(
                RichText::new(&card.subtitle)
                    .size(11.5)
                    .color(theme::TEXT_SECONDARY),
            )
            .truncate(),
        );
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            ui.horizontal(|ui| {
                // 底部左侧安全/路由徽标。
                let mut meta_parts = vec![card.route_badge.clone()];
                if card.has_saved_password {
                    meta_parts.push("已存密码".into());
                } else if card.is_marked_passwordless {
                    meta_parts.push("免密".into());
                }
                if card.pin_state == PinBadgeState::Invalid {
                    meta_parts.push("⚠ 指纹异常".into());
                }
                ui.add(
                    egui::Label::new(RichText::new(meta_parts.join(" · ")).size(11.0).color(
                        if card.pin_state == PinBadgeState::Invalid {
                            theme::STATUS_WARN
                        } else {
                            theme::TEXT_MUTED
                        },
                    ))
                    .truncate(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let can_go = is_connected || (!busy && card.can_connect(has_default_server));
                    let label = if is_connected { "进入" } else { "连接" };
                    if theme::primary_button(ui, label, can_go).clicked() {
                        *out = Some(DeviceCardAction::ConnectDefault(card.clone()));
                    }
                });
            });
        });
    });

    // 最后绘制卡片外框，确保覆盖缩略图边缘圆角。
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(10),
        Stroke::new(if is_connected { 1.5 } else { 1.0 }, border),
        StrokeKind::Inside,
    );

    if response.double_clicked()
        && (is_connected || (!busy && card.can_connect(has_default_server)))
    {
        *out = Some(DeviceCardAction::ConnectDefault(card.clone()));
    }
    response.context_menu(|ui| {
        render_card_context_menu(ui, card, has_default_server, busy, out);
    });
}

fn draw_pc_list_row(
    ui: &mut egui::Ui,
    card: &DeviceCardItem,
    has_default_server: bool,
    busy: bool,
    out: &mut Option<DeviceCardAction>,
) {
    let is_connected = card.connected_session_idx.is_some();
    let frame = egui::Frame::new()
        .fill(theme::BG_CARD)
        .stroke(Stroke::new(
            1.0,
            if is_connected {
                theme::ACCENT_LIGHT
            } else {
                theme::BORDER_SUBTLE
            },
        ))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(14, 10));
    let inner = frame.show(ui, |ui| {
        ui.horizontal(|ui| {
            let dot = if is_connected {
                theme::ACCENT_LIGHT
            } else if card.is_online_lan {
                theme::STATUS_ONLINE
            } else {
                theme::TEXT_MUTED
            };
            ui.colored_label(dot, "●");
            ui.label(RichText::new(&card.display_name).strong());
            ui.label(
                RichText::new(&card.subtitle)
                    .size(12.0)
                    .color(theme::TEXT_SECONDARY),
            );
            ui.label(
                RichText::new(&card.route_badge)
                    .size(11.5)
                    .color(theme::TEXT_MUTED),
            );
            if card.has_saved_password {
                ui.label(
                    RichText::new("🔑 已存密码")
                        .size(11.5)
                        .color(theme::TEXT_MUTED),
                );
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.menu_button("⋯", |ui| {
                    render_card_context_menu(ui, card, has_default_server, busy, out);
                });
                let can_go = is_connected || (!busy && card.can_connect(has_default_server));
                let btn = if is_connected { "进入" } else { "连接" };
                if theme::primary_button(ui, btn, can_go).clicked() {
                    *out = Some(DeviceCardAction::ConnectDefault(card.clone()));
                }
                let star = if card.is_favorite { "★" } else { "☆" };
                if ui.button(star).clicked() {
                    *out = Some(DeviceCardAction::ToggleFavorite(card.storage_key.clone()));
                }
            });
        });
    });
    let resp = ui.interact(
        inner.response.rect,
        ui.scope_id().with(&card.storage_key),
        Sense::click(),
    );
    if resp.double_clicked() && (is_connected || (!busy && card.can_connect(has_default_server))) {
        *out = Some(DeviceCardAction::ConnectDefault(card.clone()));
    }
    resp.context_menu(|ui| {
        render_card_context_menu(ui, card, has_default_server, busy, out);
    });
}

fn render_card_context_menu(
    ui: &mut egui::Ui,
    card: &DeviceCardItem,
    has_default_server: bool,
    busy: bool,
    out: &mut Option<DeviceCardAction>,
) {
    let can_connect = !busy && card.can_connect(has_default_server);
    if let Some(idx) = card.connected_session_idx {
        if ui.button("切换到此会话").clicked() {
            *out = Some(DeviceCardAction::SwitchToSession(idx));
            ui.close();
        }
        if ui
            .add_enabled(can_connect, egui::Button::new("新建并行连接"))
            .clicked()
        {
            *out = Some(DeviceCardAction::ConnectParallel(card.clone()));
            ui.close();
        }
    } else if ui
        .add_enabled(can_connect, egui::Button::new("连接"))
        .clicked()
    {
        *out = Some(DeviceCardAction::ConnectDefault(card.clone()));
        ui.close();
    }

    if card.can_choose_route {
        if ui
            .add_enabled(!busy, egui::Button::new("经局域网 / 固定 IP 直连"))
            .clicked()
        {
            *out = Some(DeviceCardAction::ConnectLan(card.clone()));
            ui.close();
        }
        if ui
            .add_enabled(!busy, egui::Button::new("经信令服务器连接"))
            .clicked()
        {
            *out = Some(DeviceCardAction::ConnectCluster(card.clone()));
            ui.close();
        }
    }

    ui.separator();
    let fav_text = if card.is_favorite {
        "取消收藏"
    } else {
        "加入收藏"
    };
    if ui.button(fav_text).clicked() {
        *out = Some(DeviceCardAction::ToggleFavorite(card.storage_key.clone()));
        ui.close();
    }
    if ui.button("编辑设备与密码…").clicked() {
        *out = Some(DeviceCardAction::Edit(card.clone()));
        ui.close();
    }
    let proj_label = if card.has_custom_projection {
        "投射与显示设置 · 已自定义…"
    } else {
        "投射与显示设置…"
    };
    if ui.button(proj_label).clicked() {
        *out = Some(DeviceCardAction::EditProjection(card.clone()));
        ui.close();
    }
    let copy_val = if !card.device_id.is_empty() {
        card.device_id.clone()
    } else if let Some(addr) = card.manual_direct_addr {
        addr.to_string()
    } else {
        card.storage_key.clone()
    };
    if ui.button("复制设备号 / 地址").clicked() {
        *out = Some(DeviceCardAction::CopyIdentifier(copy_val));
        ui.close();
    }

    if card.has_saved_password || card.is_marked_passwordless {
        if ui.button("清除已保存的密码").clicked() {
            *out = Some(DeviceCardAction::ClearCredential(card.storage_key.clone()));
            ui.close();
        }
    }
    if let Some(index) = card.manual_index {
        if card.pin_state != PinBadgeState::None && ui.button("重置主机公钥钉扎").clicked()
        {
            *out = Some(DeviceCardAction::ResetPin(index));
            ui.close();
        }
        ui.separator();
        if ui
            .button(RichText::new("从设备列表移除").color(theme::STATUS_ERR))
            .clicked()
        {
            *out = Some(DeviceCardAction::RemoveManual {
                index,
                storage_key: card.storage_key.clone(),
            });
            ui.close();
        }
    }
}
