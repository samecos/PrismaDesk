//! 连接中心与会话内模态对话框集合。
//!
//! - `PeerEditorDialog`：添加或编辑远端设备（跨网信令设备号 / 固定 IP 直连、备注名、收藏、预存密码）。
//! - `PasswordPromptDialog`：按需输入访问密码，支持显隐切换、记住密码、免密尝试与认证失败提示。
//! - `QuickConnectDialog`：临时输入设备号或 `IP:端口` 发起快速连接，无需先保存到列表。
//! - `draw_connecting_modal`：在连接中心发起连接时展示轻量握手进度浮层。

use egui::{Align2, Color32, CornerRadius, Margin, RichText, Stroke, Vec2};

use super::devices_model::{manual_peer_storage_key, parse_direct_socket_addr, peer_storage_key};
use super::{DesktopApp, ManualPinTarget, config, theme};
use crate::config::ManualPeer;
use crate::viewer::{ConnectRequest, Route};

/// 新建或编辑设备弹窗的表单模式。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PeerEditorMode {
    /// 添加新设备到 `cfg.manual_peers`。
    Add,
    /// 编辑已保存在 `cfg.manual_peers[index]` 的设备。
    EditManual(usize),
    /// 为纯局域网发现的设备编辑备注名、密码或另存到「已保存设备」。
    EditLan {
        storage_key: String,
        device_id: String,
        default_name: String,
        signaling_hint: String,
    },
}

/// 添加/编辑设备模态弹窗状态。
pub(super) struct PeerEditorDialog {
    pub mode: PeerEditorMode,
    pub device_id: String,
    pub direct_addr: String,
    pub name: String,
    pub signaling: String,
    pub favorite: bool,
    pub password_input: String,
    pub passwordless: bool,
    pub show_password: bool,
    pub clear_existing_password: bool,
    pub had_saved_password: bool,
    pub save_to_manual_list: bool,
    pub error: Option<String>,
}

enum PeerEditorAction {
    None,
    Cancel,
    Save,
}

impl PeerEditorDialog {
    pub(super) fn new_add() -> Self {
        Self {
            mode: PeerEditorMode::Add,
            device_id: String::new(),
            direct_addr: String::new(),
            name: String::new(),
            signaling: String::new(),
            favorite: false,
            password_input: String::new(),
            passwordless: false,
            show_password: false,
            clear_existing_password: false,
            had_saved_password: false,
            save_to_manual_list: true,
            error: None,
        }
    }

    pub(super) fn edit_manual(cfg: &config::AppConfig, index: usize) -> Option<Self> {
        let peer = cfg.manual_peers.get(index)?;
        let key = manual_peer_storage_key(peer);
        let had_saved_password = cfg.saved_password_for(&key).is_some();
        let display_alias = cfg
            .device_aliases
            .get(&key)
            .cloned()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| peer.name.clone());
        Some(Self {
            mode: PeerEditorMode::EditManual(index),
            device_id: peer.device_id.clone(),
            direct_addr: peer.direct_addr.clone(),
            name: display_alias,
            signaling: peer.signaling.clone(),
            favorite: cfg.favorite_devices.contains(&key),
            password_input: String::new(),
            passwordless: cfg.passwordless_devices.contains(&key),
            show_password: false,
            clear_existing_password: false,
            had_saved_password,
            save_to_manual_list: true,
            error: None,
        })
    }

    pub(super) fn edit_lan(
        cfg: &config::AppConfig,
        storage_key: String,
        device_id: String,
        default_name: String,
        signaling_hint: String,
    ) -> Self {
        let display_name = cfg
            .device_aliases
            .get(&storage_key)
            .cloned()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| default_name.clone());
        Self {
            had_saved_password: cfg.saved_password_for(&storage_key).is_some(),
            favorite: cfg.favorite_devices.contains(&storage_key),
            passwordless: cfg.passwordless_devices.contains(&storage_key),
            mode: PeerEditorMode::EditLan {
                storage_key,
                device_id: device_id.clone(),
                default_name,
                signaling_hint: signaling_hint.clone(),
            },
            device_id,
            direct_addr: String::new(),
            name: display_name,
            signaling: signaling_hint,
            password_input: String::new(),
            show_password: false,
            clear_existing_password: false,
            save_to_manual_list: false,
            error: None,
        }
    }

    fn show(&mut self, ctx: &egui::Context) -> PeerEditorAction {
        let title = match &self.mode {
            PeerEditorMode::Add => "添加设备",
            PeerEditorMode::EditManual(_) => "编辑设备与凭据",
            PeerEditorMode::EditLan { .. } => "编辑设备备注与凭据",
        };
        let is_lan_only = matches!(self.mode, PeerEditorMode::EditLan { .. });
        let mut action = PeerEditorAction::None;

        let modal = egui::Modal::new(egui::Id::unique("peer-editor-dialog")).show(ctx, |ui| {
            ui.set_width(440.0);
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 9.0);
            ui.heading(RichText::new(title).size(19.0).strong());
            ui.label(
                RichText::new(
                    "保存跨网信令设备号或固定局域网 IP，所有密码均通过系统安全加密存储。",
                )
                .color(theme::TEXT_SECONDARY)
                .size(12.5),
            );
            ui.separator();

            egui::Grid::new("peer-editor-grid")
                .num_columns(2)
                .spacing([12.0, 10.0])
                .min_col_width(82.0)
                .show(ui, |ui| {
                    ui.label("显示名称");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.name)
                            .desired_width(310.0)
                            .hint_text("例如：办公室主力机、剪辑工作站"),
                    );
                    ui.end_row();

                    if !is_lan_only {
                        ui.label("设备号");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.device_id)
                                .desired_width(310.0)
                                .hint_text("跨网信令设备号（纯 IP 直连可留空）"),
                        );
                        ui.end_row();

                        ui.label("直连地址");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.direct_addr)
                                .desired_width(310.0)
                                .hint_text("可选：IP:端口 或 裸 IP（默认端口 21121）"),
                        );
                        ui.end_row();

                        ui.label("信令服务器");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.signaling)
                                .desired_width(310.0)
                                .hint_text("留空则使用全局默认信令服务器"),
                        );
                        ui.end_row();
                    }

                    ui.label("访问密码");
                    ui.horizontal(|ui| {
                        let hint = if self.had_saved_password && !self.clear_existing_password {
                            "已保存（留空保留原密码，输入则覆盖）"
                        } else {
                            "留空则连接时按需询问"
                        };
                        ui.add_enabled(
                            !self.passwordless,
                            egui::TextEdit::singleline(&mut self.password_input)
                                .password(!self.show_password)
                                .desired_width(250.0)
                                .hint_text(hint),
                        );
                        let eye = if self.show_password {
                            "隐藏"
                        } else {
                            "显示"
                        };
                        if ui.button(eye).clicked() {
                            self.show_password = !self.show_password;
                        }
                    });
                    ui.end_row();
                });

            ui.horizontal(|ui| {
                ui.checkbox(&mut self.favorite, "加入收藏");
                if ui
                    .checkbox(&mut self.passwordless, "此设备免密直连")
                    .changed()
                    && self.passwordless
                {
                    self.password_input.clear();
                    self.clear_existing_password = true;
                }
                if self.had_saved_password && !self.passwordless {
                    ui.checkbox(&mut self.clear_existing_password, "清除已存密码");
                }
            });

            if is_lan_only {
                ui.checkbox(
                    &mut self.save_to_manual_list,
                    "同时固定保存到「已保存设备」（离线时也保留卡片）",
                );
            }

            if let Some(err) = &self.error {
                ui.colored_label(theme::STATUS_ERR, err);
            }

            ui.separator();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let save_label = match self.mode {
                    PeerEditorMode::Add => "添加设备",
                    _ => "保存修改",
                };
                if theme::primary_button(ui, save_label, true).clicked() {
                    action = PeerEditorAction::Save;
                }
                if ui.button("取消").clicked() {
                    action = PeerEditorAction::Cancel;
                }
            });
        });

        if modal.should_close() {
            PeerEditorAction::Cancel
        } else {
            action
        }
    }
}

/// 按需连接凭据上下文（等待用户输入访问密码后发起连接）。
pub(super) struct PendingCredentialConnect {
    pub storage_key: String,
    pub device_label: String,
    pub route_summary: String,
    pub base_request: ConnectRequest,
    pub pin_target: Option<ManualPinTarget>,
    pub allow_passwordless_try: bool,
}

/// 按需密码输入模态弹窗状态。
pub(super) struct PasswordPromptDialog {
    pub pending: PendingCredentialConnect,
    pub password: String,
    pub remember: bool,
    pub show_password: bool,
    pub error_banner: Option<String>,
    pub requested_focus: bool,
}

impl PasswordPromptDialog {
    pub(super) fn new(pending: PendingCredentialConnect, error_banner: Option<String>) -> Self {
        Self {
            pending,
            password: String::new(),
            remember: true,
            show_password: false,
            error_banner,
            requested_focus: false,
        }
    }

    fn show(&mut self, ctx: &egui::Context) -> PasswordPromptAction {
        let mut action = PasswordPromptAction::None;
        let modal = egui::Modal::new(egui::Id::unique("password-prompt-dialog")).show(ctx, |ui| {
            ui.set_width(400.0);
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 10.0);
            ui.heading(RichText::new("输入访问密码").size(19.0).strong());
            ui.label(
                RichText::new(format!(
                    "正在连接「{}」· {}",
                    self.pending.device_label, self.pending.route_summary
                ))
                .color(theme::TEXT_SECONDARY)
                .size(12.5),
            );

            if let Some(err) = &self.error_banner {
                egui::Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(248, 114, 114, 28))
                    .stroke(Stroke::new(
                        1.0,
                        Color32::from_rgba_unmultiplied(248, 114, 114, 120),
                    ))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.colored_label(theme::STATUS_ERR, err);
                    });
            }

            ui.horizontal(|ui| {
                let edit = egui::TextEdit::singleline(&mut self.password)
                    .password(!self.show_password)
                    .desired_width(300.0)
                    .hint_text("请输入受控机显示的访问密码");
                let resp = ui.add(edit);
                if !self.requested_focus {
                    resp.request_focus();
                    self.requested_focus = true;
                }
                if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    action = PasswordPromptAction::Submit;
                }
                let eye = if self.show_password {
                    "隐藏"
                } else {
                    "显示"
                };
                if ui.button(eye).clicked() {
                    self.show_password = !self.show_password;
                }
            });

            ui.checkbox(
                &mut self.remember,
                "记住此设备的访问密码（认证成功后加密保存）",
            );

            ui.separator();
            ui.horizontal(|ui| {
                if self.pending.allow_passwordless_try
                    && ui
                        .button("免密直接连接")
                        .on_hover_text("以空密码尝试连接；若对方未开启免密访问将再次提示")
                        .clicked()
                {
                    action = PasswordPromptAction::ConnectPasswordless;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::primary_button(ui, "连接", true).clicked() {
                        action = PasswordPromptAction::Submit;
                    }
                    if ui.button("取消").clicked() {
                        action = PasswordPromptAction::Cancel;
                    }
                });
            });
        });

        if modal.should_close() {
            PasswordPromptAction::Cancel
        } else {
            action
        }
    }
}

enum PasswordPromptAction {
    None,
    Cancel,
    Submit,
    ConnectPasswordless,
}

/// 临时快速连接弹窗状态（输入设备号或 `IP:端口` 直接发起连接）。
pub(super) struct QuickConnectDialog {
    pub target: String,
    pub error: Option<String>,
    pub requested_focus: bool,
}

impl QuickConnectDialog {
    pub(super) fn new() -> Self {
        Self {
            target: String::new(),
            error: None,
            requested_focus: false,
        }
    }

    fn show(&mut self, ctx: &egui::Context) -> QuickConnectAction {
        let mut action = QuickConnectAction::None;
        let modal = egui::Modal::new(egui::Id::unique("quick-connect-dialog")).show(ctx, |ui| {
            ui.set_width(400.0);
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 10.0);
            ui.heading(RichText::new("快速连接").size(19.0).strong());
            ui.label(
                RichText::new("输入跨网设备号，或直接输入局域网地址（例如 192.168.1.20:21121）。")
                    .color(theme::TEXT_SECONDARY)
                    .size(12.5),
            );
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.target)
                    .desired_width(370.0)
                    .hint_text("设备号 或 IP:端口"),
            );
            if !self.requested_focus {
                resp.request_focus();
                self.requested_focus = true;
            }
            if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                action = QuickConnectAction::Connect;
            }
            if let Some(err) = &self.error {
                ui.colored_label(theme::STATUS_ERR, err);
            }
            ui.separator();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let valid = !self.target.trim().is_empty();
                if theme::primary_button(ui, "连接", valid).clicked() {
                    action = QuickConnectAction::Connect;
                }
                if ui.button("取消").clicked() {
                    action = QuickConnectAction::Cancel;
                }
            });
        });
        if modal.should_close() {
            QuickConnectAction::Cancel
        } else {
            action
        }
    }
}

enum QuickConnectAction {
    None,
    Cancel,
    Connect,
}

/// 认证成功后待提交到本地 DPAPI 存储的设备凭据。
pub(super) enum CredentialCommitOnSuccess {
    SavePassword {
        storage_key: String,
        password: String,
    },
    MarkPasswordless {
        storage_key: String,
    },
}

/// 在连接中心发起连接时展示的轻量居中连接进度浮层。
pub(super) fn draw_connecting_modal(ctx: &egui::Context, target_label: &str) {
    let screen = ctx.content_rect();
    egui::Area::new(egui::Id::unique("connecting_backdrop"))
        .order(egui::Order::Middle)
        .fixed_pos(screen.min)
        .movable(false)
        .interactable(true)
        .show(ctx, |ui| {
            let (_id, rect) = ui.allocate_space(screen.size());
            ui.painter()
                .rect_filled(rect, 0.0, Color32::from_rgba_unmultiplied(0, 0, 0, 120));
        });
    egui::Area::new(egui::Id::unique("connecting_card"))
        .order(egui::Order::Foreground)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .movable(false)
        .interactable(true)
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(theme::BG_ELEVATED)
                .stroke(Stroke::new(1.0, theme::BORDER_HOVER))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(Margin::symmetric(28, 22))
                .show(ui, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.add(egui::Spinner::new().size(28.0).color(theme::ACCENT_LIGHT));
                        ui.add_space(10.0);
                        ui.label(
                            RichText::new(format!("正在连接「{target_label}」…"))
                                .size(16.0)
                                .strong(),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("正在完成端到端加密握手与身份验证，请稍候")
                                .color(theme::TEXT_SECONDARY)
                                .size(12.5),
                        );
                    });
                });
        });
}

impl DesktopApp {
    /// 绘制当前激活的添加/编辑设备模态弹窗并处理保存逻辑。
    pub(super) fn draw_peer_editor_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.peer_editor_dialog.take() else {
            return;
        };
        match dialog.show(ctx) {
            PeerEditorAction::Cancel => return,
            PeerEditorAction::None => {
                self.peer_editor_dialog = Some(dialog);
                return;
            }
            PeerEditorAction::Save => {}
        }

        let trimmed_name = dialog.name.trim().to_owned();
        let trimmed_id = dialog.device_id.trim().to_owned();
        let trimmed_direct = dialog.direct_addr.trim().to_owned();
        let trimmed_sig = dialog.signaling.trim().to_owned();

        if !trimmed_direct.is_empty() && parse_direct_socket_addr(&trimmed_direct).is_none() {
            dialog.error =
                Some("直连地址格式无效，请输入 IP:端口 或 裸 IP（如 192.168.1.20:21121）".into());
            self.peer_editor_dialog = Some(dialog);
            return;
        }

        let storage_key = match &dialog.mode {
            PeerEditorMode::Add => {
                if trimmed_id.is_empty() && trimmed_direct.is_empty() {
                    dialog.error = Some("请至少填写「设备号」或「直连地址」".into());
                    self.peer_editor_dialog = Some(dialog);
                    return;
                }
                let key = peer_storage_key(&trimmed_id, &trimmed_direct);
                self.cfg.manual_peers.push(ManualPeer {
                    device_id: trimmed_id,
                    name: trimmed_name.clone(),
                    signaling: trimmed_sig,
                    direct_addr: trimmed_direct,
                    pinned_host_pubkey: String::new(),
                });
                key
            }
            PeerEditorMode::EditManual(index) => {
                if trimmed_id.is_empty() && trimmed_direct.is_empty() {
                    dialog.error = Some("请至少填写「设备号」或「直连地址」".into());
                    self.peer_editor_dialog = Some(dialog);
                    return;
                }
                let old_key = self
                    .cfg
                    .manual_peers
                    .get(*index)
                    .map(manual_peer_storage_key)
                    .unwrap_or_default();
                let new_key = peer_storage_key(&trimmed_id, &trimmed_direct);
                if let Some(peer) = self.cfg.manual_peers.get_mut(*index) {
                    peer.device_id = trimmed_id;
                    peer.name = trimmed_name.clone();
                    peer.signaling = trimmed_sig;
                    peer.direct_addr = trimmed_direct;
                }
                if !old_key.is_empty() && old_key != new_key {
                    self.migrate_device_metadata(&old_key, &new_key);
                }
                new_key
            }
            PeerEditorMode::EditLan {
                storage_key,
                device_id,
                default_name,
                signaling_hint,
            } => {
                let key = storage_key.clone();
                if dialog.save_to_manual_list
                    && !self
                        .cfg
                        .manual_peers
                        .iter()
                        .any(|p| p.device_id.trim() == device_id.trim())
                {
                    self.cfg.manual_peers.push(ManualPeer {
                        device_id: device_id.clone(),
                        name: if trimmed_name.is_empty() {
                            default_name.clone()
                        } else {
                            trimmed_name.clone()
                        },
                        signaling: signaling_hint.clone(),
                        direct_addr: String::new(),
                        pinned_host_pubkey: String::new(),
                    });
                }
                key
            }
        };

        if !trimmed_name.is_empty() {
            self.cfg
                .device_aliases
                .insert(storage_key.clone(), trimmed_name);
        } else {
            self.cfg.device_aliases.remove(&storage_key);
        }

        if dialog.favorite {
            self.cfg.favorite_devices.insert(storage_key.clone());
        } else {
            self.cfg.favorite_devices.remove(&storage_key);
        }

        if dialog.passwordless {
            self.cfg.mark_device_passwordless(&storage_key, true);
        } else {
            self.cfg.passwordless_devices.remove(&storage_key);
            if !dialog.password_input.is_empty() {
                self.cfg
                    .set_saved_password(&storage_key, dialog.password_input);
            } else if dialog.clear_existing_password {
                self.cfg.saved_device_passwords.remove(&storage_key);
            }
        }

        self.save_config();
        self.notify("已保存设备信息与凭据设置", false);
    }

    fn migrate_device_metadata(&mut self, old_key: &str, new_key: &str) {
        if self.cfg.favorite_devices.remove(old_key) {
            self.cfg.favorite_devices.insert(new_key.to_owned());
        }
        if let Some(alias) = self.cfg.device_aliases.remove(old_key) {
            self.cfg.device_aliases.insert(new_key.to_owned(), alias);
        }
        if let Some(pw) = self.cfg.saved_device_passwords.remove(old_key) {
            self.cfg
                .saved_device_passwords
                .insert(new_key.to_owned(), pw);
        }
        if self.cfg.passwordless_devices.remove(old_key) {
            self.cfg.passwordless_devices.insert(new_key.to_owned());
        }
        if let Some(profile) = self.cfg.device_display_profiles.remove(old_key) {
            self.cfg
                .device_display_profiles
                .insert(new_key.to_owned(), profile);
        }
    }

    /// 绘制按需访问密码输入框，并仅在认证真正成功后提交记住密码。
    pub(super) fn draw_password_prompt_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.password_prompt_dialog.take() else {
            return;
        };
        let action = dialog.show(ctx);
        match action {
            PasswordPromptAction::Cancel => return,
            PasswordPromptAction::None => {
                self.password_prompt_dialog = Some(dialog);
            }
            PasswordPromptAction::Submit => {
                let mut req = dialog.pending.base_request.clone();
                let entered = dialog.password.trim().to_owned();
                req.password = entered.clone();
                let commit = dialog.remember.then(|| {
                    if entered.is_empty() {
                        CredentialCommitOnSuccess::MarkPasswordless {
                            storage_key: dialog.pending.storage_key.clone(),
                        }
                    } else {
                        CredentialCommitOnSuccess::SavePassword {
                            storage_key: dialog.pending.storage_key.clone(),
                            password: entered,
                        }
                    }
                });
                let key = dialog.pending.storage_key.clone();
                if !self.start_connect_with_credential(
                    req,
                    dialog.pending.pin_target.clone(),
                    key,
                    commit,
                ) {
                    dialog.error_banner = Some("当前已有连接正在建立中，请稍候重试".into());
                    self.password_prompt_dialog = Some(dialog);
                }
            }
            PasswordPromptAction::ConnectPasswordless => {
                let mut req = dialog.pending.base_request.clone();
                req.password.clear();
                let commit = dialog
                    .remember
                    .then(|| CredentialCommitOnSuccess::MarkPasswordless {
                        storage_key: dialog.pending.storage_key.clone(),
                    });
                let key = dialog.pending.storage_key.clone();
                if !self.start_connect_with_credential(
                    req,
                    dialog.pending.pin_target.clone(),
                    key,
                    commit,
                ) {
                    dialog.error_banner = Some("当前已有连接正在建立中，请稍候重试".into());
                    self.password_prompt_dialog = Some(dialog);
                }
            }
        }
    }

    /// 绘制临时快速连接弹窗。
    pub(super) fn draw_quick_connect_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.quick_connect_dialog.take() else {
            return;
        };
        match dialog.show(ctx) {
            QuickConnectAction::Cancel => return,
            QuickConnectAction::None => {
                self.quick_connect_dialog = Some(dialog);
                return;
            }
            QuickConnectAction::Connect => {}
        }

        let raw = dialog.target.trim().to_owned();
        if raw.is_empty() {
            dialog.error = Some("请输入设备号或 IP:端口".into());
            self.quick_connect_dialog = Some(dialog);
            return;
        }
        let normalized_target = if raw.starts_with("lan:") {
            raw.clone()
        } else if let Some(addr) = parse_direct_socket_addr(&raw) {
            format!("lan:{addr}")
        } else {
            raw.clone()
        };
        match super::viewer::route_for(&self.cfg, &normalized_target) {
            Ok(route) => {
                let storage_key = match &route {
                    Route::Lan { addr, .. } => format!("lan:{addr}"),
                    Route::Cluster { device_id, .. } => device_id.clone(),
                };
                let label = raw;
                let summary = route.describe();
                let base_req = ConnectRequest {
                    route,
                    password: String::new(),
                    label: label.clone(),
                    pinned_host_pubkey: None,
                    known_lan_platform: None,
                };
                self.initiate_credentialed_connect(
                    storage_key,
                    label,
                    summary,
                    base_req,
                    None,
                    true,
                    false,
                );
            }
            Err(err) => {
                dialog.error = Some(err);
                self.quick_connect_dialog = Some(dialog);
            }
        }
    }
}
