//! Desktop window: device list, settings and the remote-desktop view.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use prismadesk_client_core::{ClientSession, SessionConnectionState, UiEvent};
use prismadesk_net::DeviceIdentity;
use prismadesk_proto::{DEFAULT_LAN_DISCOVERY_PORT, ServerClusterConfig};
use tokio::sync::mpsc;
use tracing::warn;

use crate::config::{self, AppConfig, ManualPeer, ServerSettings};
use crate::decode::{DecodedFrame, Decoder, find_ffmpeg};
use crate::discovery::{Beacon, DiscoveredPeer, Discovery};
use crate::host::{HostAgent, HostStatus, backend_factory, settings_from_config};
use crate::input::{self, PointerTracker};
use crate::viewer::{self, ConnectRequest, Route, ViewerSinks};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Devices,
    Settings,
    Remote,
}

struct Notice {
    text: String,
    is_error: bool,
    at: Instant,
}

/// An active remote-control session as the UI sees it.
struct Viewer {
    session: Arc<ClientSession>,
    decoder: Decoder,
    events: Arc<Mutex<Vec<UiEvent>>>,
    label: String,
    route: String,
    texture: Option<egui::TextureHandle>,
    frame_size: (u32, u32),
    /// Where the remote picture was drawn last frame; input is mapped against it.
    image_rect: Option<egui::Rect>,
    /// Keyboard and pointer are forwarded to the remote machine.
    captured: bool,
    pointer: PointerTracker,
    /// Display id of the remote picture; pointer coordinates are normalized to it.
    surface_id: u64,
    last_frame_at: Option<Instant>,
}

enum WorkerEvent {
    Connected {
        session: Arc<ClientSession>,
        decoder: Decoder,
        events: Arc<Mutex<Vec<UiEvent>>>,
        label: String,
        route: String,
    },
    Failed(String),
}

pub struct DesktopApp {
    cfg: AppConfig,
    cfg_path: PathBuf,
    /// Editable copy shown on the settings page.
    draft: AppConfig,
    identity: DeviceIdentity,
    runtime: tokio::runtime::Runtime,
    ctx: egui::Context,
    host_status: Arc<Mutex<HostStatus>>,
    agent: Option<HostAgent>,
    discovery: Option<Discovery>,
    peers: Vec<DiscoveredPeer>,
    last_refresh: Option<Instant>,
    viewer: Option<Viewer>,
    connecting: Option<String>,
    notice: Option<Notice>,
    page: Page,
    cmd_tx: mpsc::UnboundedSender<ConnectRequest>,
    evt_rx: std_mpsc::Receiver<WorkerEvent>,
    new_peer: ManualPeer,
    /// Password used for outgoing connections; empty = this machine's own password.
    connect_password: String,
}

impl DesktopApp {
    /// `startup_target` opens a remote-desktop session right after launch (the `--connect` flag).
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        cfg: AppConfig,
        cfg_path: PathBuf,
        startup_target: Option<String>,
    ) -> Self {
        let ctx = cc.egui_ctx.clone();
        ctx.set_theme(egui::Theme::Dark);
        install_cjk_font(&ctx);

        let identity = cfg.identity();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("tokio runtime");

        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<ConnectRequest>();
        let (evt_tx, evt_rx) = std_mpsc::channel::<WorkerEvent>();
        {
            let cfg = cfg.clone();
            let identity = identity.clone();
            let ctx = ctx.clone();
            runtime.spawn(async move {
                let ffmpeg = find_ffmpeg(&cfg.ffmpeg);
                while let Some(request) = cmd_rx.recv().await {
                    let (frames_tx, frames_rx) = std_mpsc::channel();
                    let events = Arc::new(Mutex::new(Vec::new()));
                    let label = request.label.clone();
                    let route = request.route.describe();
                    let result = viewer::connect(
                        &cfg,
                        &identity,
                        request,
                        ViewerSinks {
                            frames: frames_tx,
                            events: Arc::clone(&events),
                        },
                    )
                    .await;
                    let event = match result {
                        Ok(session) => {
                            let repaint_ctx = ctx.clone();
                            let decoder = Decoder::spawn(
                                frames_rx,
                                ffmpeg.clone(),
                                Some(Box::new(move || repaint_ctx.request_repaint())),
                            );
                            WorkerEvent::Connected {
                                session,
                                decoder,
                                events,
                                label,
                                route,
                            }
                        }
                        Err(err) => WorkerEvent::Failed(err),
                    };
                    let _ = evt_tx.send(event);
                    ctx.request_repaint();
                }
            });
        }

        let mut app = Self {
            draft: cfg.clone(),
            cfg,
            cfg_path,
            identity,
            runtime,
            ctx,
            host_status: Arc::new(Mutex::new(HostStatus::default())),
            agent: None,
            discovery: None,
            peers: Vec::new(),
            last_refresh: None,
            viewer: None,
            connecting: None,
            notice: None,
            page: Page::Devices,
            cmd_tx,
            evt_rx,
            new_peer: ManualPeer {
                device_id: String::new(),
                name: String::new(),
                signaling: String::new(),
            },
            connect_password: String::new(),
        };
        app.start_services();
        if let Some(target) = startup_target {
            app.connect_target(&target);
        }
        app
    }

    /// Connects to a command-line target: "lan:IP:PORT" or a device id through the server.
    fn connect_target(&mut self, target: &str) {
        match viewer::route_for(&self.cfg, target) {
            Ok(route) => {
                let password = self.cfg.password.clone();
                self.start_connect(ConnectRequest {
                    route,
                    password,
                    label: target.to_string(),
                });
            }
            Err(err) => self.notify(err, true),
        }
    }

    /// (Re)starts the host side and LAN discovery from the current configuration.
    fn start_services(&mut self) {
        if let Some(agent) = self.agent.take() {
            agent.stop();
        }
        if let Some(mut discovery) = self.discovery.take() {
            discovery.stop();
        }
        *self.host_status.lock() = HostStatus::default();

        let cluster = self.cfg.server.to_cluster();
        self.agent = Some(HostAgent::start(
            self.runtime.handle(),
            Arc::new(settings_from_config(&self.cfg)),
            cluster.clone(),
            self.identity.clone(),
            self.cfg.allow_incoming,
            self.cfg.direct_port,
            Arc::clone(&self.host_status),
            backend_factory(self.cfg.ffmpeg.clone()),
        ));

        let mut beacon = Beacon::new(self.cfg.device_id.clone(), self.cfg.device_name.clone());
        beacon.has_password = !self.cfg.password.is_empty();
        beacon.signaling = cluster.map(|c| c.signaling_endpoint);
        beacon.direct_port = if self.cfg.allow_incoming {
            self.cfg.direct_port
        } else {
            0
        };
        match Discovery::start(beacon, DEFAULT_LAN_DISCOVERY_PORT) {
            Ok(discovery) => self.discovery = Some(discovery),
            Err(err) => self.notify(format!("局域网发现不可用（端口 {DEFAULT_LAN_DISCOVERY_PORT}）：{err}"), true),
        }
    }

    fn notify(&mut self, text: impl Into<String>, is_error: bool) {
        self.notice = Some(Notice {
            text: text.into(),
            is_error,
            at: Instant::now(),
        });
    }

    fn cluster_for(&self, signaling: Option<&str>) -> Option<ServerClusterConfig> {
        match signaling.map(str::trim).filter(|s| !s.is_empty()) {
            Some(endpoint) => ServerSettings {
                signaling: endpoint.to_string(),
                cluster_key: self.cfg.server.cluster_key.clone(),
                ..ServerSettings::default()
            }
            .to_cluster(),
            None => self.cfg.server.to_cluster(),
        }
    }

    fn connect_to_lan_peer(&mut self, peer: &DiscoveredPeer) {
        let route = if let Some(addr) = peer.direct_addr() {
            Route::Lan {
                addr,
                host_device_id: peer.beacon.device_id.clone(),
            }
        } else if let Some(cluster) = self.cluster_for(peer.beacon.signaling.as_deref()) {
            Route::Cluster {
                cluster,
                device_id: peer.beacon.device_id.clone(),
            }
        } else {
            self.notify("无法连接：该设备未开放局域网直连，也没有配置信令服务器", true);
            return;
        };
        let password = if peer.beacon.has_password {
            self.outgoing_password()
        } else {
            String::new()
        };
        self.start_connect(ConnectRequest {
            route,
            password,
            label: peer.beacon.device_name.clone(),
        });
    }

    fn connect_to_manual_peer(&mut self, index: usize) {
        let Some(peer) = self.cfg.manual_peers.get(index).cloned() else {
            return;
        };
        let signaling = (!peer.signaling.trim().is_empty()).then(|| peer.signaling.as_str());
        let Some(cluster) = self.cluster_for(signaling) else {
            self.notify("无法连接：请先在设置里配置信令服务器，或填写对方所在的服务器", true);
            return;
        };
        self.start_connect(ConnectRequest {
            route: Route::Cluster {
                cluster,
                device_id: peer.device_id.clone(),
            },
            password: self.outgoing_password(),
            label: if peer.name.trim().is_empty() {
                peer.device_id.clone()
            } else {
                peer.name.clone()
            },
        });
    }

    fn outgoing_password(&self) -> String {
        if self.connect_password.is_empty() {
            self.cfg.password.clone()
        } else {
            self.connect_password.clone()
        }
    }

    fn start_connect(&mut self, request: ConnectRequest) {
        if self.viewer.is_some() || self.connecting.is_some() {
            return;
        }
        self.connecting = Some(request.label.clone());
        if self.cmd_tx.send(request).is_err() {
            self.connecting = None;
            self.notify("连接线程不可用", true);
        }
    }

    fn disconnect(&mut self) {
        if let Some(viewer) = self.viewer.take() {
            viewer.session.disconnect();
            drop(viewer);
        }
        if self.page == Page::Remote {
            self.page = Page::Devices;
        }
    }

    /// Drains worker results, refreshes peers and keeps the remote picture current.
    fn poll(&mut self) {
        while let Ok(event) = self.evt_rx.try_recv() {
            self.connecting = None;
            match event {
                WorkerEvent::Connected {
                    session,
                    decoder,
                    events,
                    label,
                    route,
                } => {
                    self.viewer = Some(Viewer {
                        session,
                        decoder,
                        events,
                        label,
                        route,
                        texture: None,
                        frame_size: (0, 0),
                        image_rect: None,
                        captured: false,
                        pointer: PointerTracker::default(),
                        surface_id: 0,
                        last_frame_at: None,
                    });
                    self.page = Page::Remote;
                }
                WorkerEvent::Failed(err) => self.notify(err, true),
            }
        }

        let refresh_due = self.last_refresh.is_none_or(|at| at.elapsed() >= Duration::from_millis(500));
        if refresh_due {
            self.last_refresh = Some(Instant::now());
            self.peers = self.discovery.as_ref().map(Discovery::peers).unwrap_or_default();
            let status = self.host_status.lock().clone();
            if let Some(discovery) = &self.discovery {
                discovery.update_beacon(|beacon| {
                    beacon.direct_port = if status.direct_listening {
                        status.direct_port
                    } else {
                        0
                    };
                    beacon.busy = !status.sessions.is_empty();
                });
            }
        }

        let mut dropped = None;
        if let Some(viewer) = self.viewer.as_mut() {
            if refresh_due
                && let Some(topology) = viewer.session.topology()
            {
                viewer.surface_id = topology
                    .displays
                    .iter()
                    .find(|d| d.is_primary)
                    .or_else(|| topology.displays.first())
                    .map_or(0, |d| d.display_id as u64);
            }
            while let Some(frame) = viewer.decoder.slot().take() {
                let image = bgra_to_image(frame);
                match &mut viewer.texture {
                    Some(texture) => texture.set(image, egui::TextureOptions::LINEAR),
                    None => {
                        viewer.texture =
                            Some(self.ctx.load_texture("remote-desktop", image, egui::TextureOptions::LINEAR));
                    }
                }
                viewer.last_frame_at = Some(Instant::now());
            }
            if let Some(error) = viewer.decoder.slot().error() {
                dropped = Some(format!("解码失败：{error}"));
            } else {
                match viewer.session.stats().state {
                    SessionConnectionState::Disconnected | SessionConnectionState::Failed => {
                        let detail = viewer
                            .events
                            .lock()
                            .iter()
                            .rev()
                            .find_map(|event| match event {
                                UiEvent::ConnectionStateChanged { detail, .. } => Some(detail.clone()),
                                _ => None,
                            })
                            .unwrap_or_else(|| "连接已断开".into());
                        dropped = Some(detail);
                    }
                    _ => {}
                }
            }
        }
        if let Some(reason) = dropped {
            self.disconnect();
            self.notify(reason, true);
        }

        if self.notice.as_ref().is_some_and(|n| n.at.elapsed() > Duration::from_secs(8)) {
            self.notice = None;
        }
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        let status = self.host_status.lock().clone();
        ui.horizontal(|ui| {
            ui.heading("PrismaDesk");
            ui.add_space(12.0);
            ui.selectable_value(&mut self.page, Page::Devices, "设备");
            ui.selectable_value(&mut self.page, Page::Settings, "设置");
            if self.viewer.is_some() {
                ui.selectable_value(&mut self.page, Page::Remote, "远程桌面");
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let incoming = if self.cfg.allow_incoming {
                    if status.direct_listening {
                        format!("被连：局域网直连 :{}", status.direct_port)
                    } else {
                        "被连：端口不可用".into()
                    }
                } else {
                    "被连：已关闭".into()
                };
                let server = if self.cfg.server.signaling.trim().is_empty() {
                    "服务器：未配置".to_string()
                } else if status.registered {
                    "服务器：已注册".to_string()
                } else {
                    "服务器：未连接".to_string()
                };
                ui.label(format!("{incoming}　|　{server}　|　正在被控制：{}", status.sessions.len()));
            });
        });
        if let Some(notice) = &self.notice {
            let color = if notice.is_error {
                egui::Color32::from_rgb(255, 140, 140)
            } else {
                egui::Color32::from_rgb(140, 220, 160)
            };
            ui.colored_label(color, &notice.text);
        }
        if let Some(label) = &self.connecting {
            ui.colored_label(egui::Color32::from_rgb(240, 200, 120), format!("正在连接 {label} …"));
        }
        if self.viewer.is_some() && self.page != Page::Remote {
            ui.horizontal(|ui| {
                ui.label("正在控制远程桌面");
                if ui.button("返回远程桌面").clicked() {
                    self.page = Page::Remote;
                }
            });
        }
        ui.separator();
    }

    fn devices_page(&mut self, ui: &mut egui::Ui) {
        let busy = self.viewer.is_some() || self.connecting.is_some();
        let status = self.host_status.lock().clone();
        // A peer is reachable directly, through the server it advertises, or through my own server.
        let has_server = self.cfg.server.to_cluster().is_some();
        ui.columns(2, |cols| {
            cols[0].heading("附近的设备");
            cols[0].label("同一局域网内打开了 PrismaDesk 的机器会自动出现在这里。");
            cols[0].add_space(6.0);
            if self.peers.is_empty() {
                cols[0].colored_label(egui::Color32::GRAY, "还没有发现其它设备…");
            }
            let peers = self.peers.clone();
            for peer in &peers {
                cols[0].group(|ui| {
                    ui.horizontal(|ui| {
                        ui.strong(&peer.beacon.device_name);
                        ui.colored_label(egui::Color32::from_rgb(120, 220, 150), "● 在线");
                        if peer.beacon.busy {
                            ui.colored_label(egui::Color32::from_rgb(240, 200, 120), "正在被控制");
                        }
                    });
                    ui.label(format!(
                        "{} · {} · v{}",
                        peer.beacon.device_id, peer.beacon.platform, peer.beacon.version
                    ));
                    let route = if peer.direct_addr().is_some() {
                        "局域网直连".to_string()
                    } else if let Some(server) = &peer.beacon.signaling {
                        format!("经信令服务器 {server}")
                    } else {
                        "无法连接（未开放直连、未配置服务器）".to_string()
                    };
                    ui.label(format!("{} · {}", peer.addr.ip(), route));
                    ui.horizontal(|ui| {
                        let enabled = !busy
                            && (peer.direct_addr().is_some() || peer.beacon.signaling.is_some() || has_server);
                        if ui.add_enabled(enabled, egui::Button::new("连接")).clicked() {
                            self.connect_to_lan_peer(peer);
                        }
                        if peer.beacon.has_password {
                            ui.colored_label(egui::Color32::GRAY, "需要密码");
                        }
                    });
                });
            }

            cols[0].add_space(10.0);
            cols[0].heading("手动添加");
            cols[0].label("不在同一局域网的设备：通过信令服务器按设备号连接。");
            cols[0].horizontal(|ui| {
                ui.label("设备号");
                ui.text_edit_singleline(&mut self.new_peer.device_id);
            });
            cols[0].horizontal(|ui| {
                ui.label("名称　");
                ui.text_edit_singleline(&mut self.new_peer.name);
            });
            cols[0].horizontal(|ui| {
                ui.label("服务器");
                ui.text_edit_singleline(&mut self.new_peer.signaling);
                ui.label("（留空 = 我自己的服务器）");
            });
            cols[0].horizontal(|ui| {
                let valid = !self.new_peer.device_id.trim().is_empty();
                if ui.add_enabled(valid, egui::Button::new("添加")).clicked() {
                    self.cfg.manual_peers.push(self.new_peer.clone());
                    self.new_peer = ManualPeer {
                        device_id: String::new(),
                        name: String::new(),
                        signaling: String::new(),
                    };
                    self.save_config();
                }
                ui.label("连接密码");
                ui.add(egui::TextEdit::singleline(&mut self.connect_password).password(true));
                ui.label("（留空 = 本机密码）");
            });
            let manual: Vec<(usize, ManualPeer)> = self.cfg.manual_peers.iter().cloned().enumerate().collect();
            for (index, peer) in manual {
                cols[0].group(|ui| {
                    ui.horizontal(|ui| {
                        ui.strong(if peer.name.trim().is_empty() { &peer.device_id } else { &peer.name });
                        ui.label(format!(
                            "{} · {}",
                            peer.device_id,
                            if peer.signaling.trim().is_empty() {
                                "我自己的服务器"
                            } else {
                                &peer.signaling
                            }
                        ));
                        if ui.add_enabled(!busy, egui::Button::new("连接")).clicked() {
                            self.connect_to_manual_peer(index);
                        }
                        if ui.button("移除").clicked() {
                            self.cfg.manual_peers.remove(index);
                            self.save_config();
                        }
                    });
                });
            }

            cols[1].heading("本机");
            cols[1].group(|ui| {
                ui.strong(&self.cfg.device_name);
                ui.label(format!("设备号：{}", self.cfg.device_id));
                ui.label(format!(
                    "访问密码：{}",
                    if self.cfg.password.is_empty() { "无（任何人可连接）" } else { "已设置" }
                ));
                ui.label(format!(
                    "信令服务器：{}",
                    if self.cfg.server.signaling.trim().is_empty() {
                        "未配置（仅局域网直连）"
                    } else {
                        &self.cfg.server.signaling
                    }
                ));
                if let Some(error) = &status.last_error {
                    ui.colored_label(egui::Color32::from_rgb(255, 140, 140), error);
                }
            });
            if !status.sessions.is_empty() {
                cols[1].heading("正在控制本机的会话");
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                for session in &status.sessions {
                    let via = if session.via == "lan" { "局域网直连" } else { "信令服务器" };
                    cols[1].label(format!(
                        "{} · {via} · 已连接 {} 秒",
                        session.peer,
                        now.saturating_sub(session.since_unix)
                    ));
                }
            }
            cols[1].add_space(10.0);
            cols[1].heading("怎么用");
            cols[1].label("1. 两台机器都打开 PrismaDesk。");
            cols[1].label("2. 在“设备”里点另一台机器的“连接”。");
            cols[1].label("3. 点击画面后，键鼠会送到对方；点“释放键鼠”或按 Ctrl+Alt+Shift+Esc 收回。");
            cols[1].label("4. 跨网络使用时，在“设置”里填写自建信令服务器地址。");
        });
    }

    fn settings_page(&mut self, ui: &mut egui::Ui) {
        ui.heading("设置");
        ui.group(|ui| {
            ui.horizontal(|ui| {
                ui.label("本机名称");
                ui.text_edit_singleline(&mut self.draft.device_name);
            });
            ui.horizontal(|ui| {
                ui.label("设备号　");
                ui.add_enabled(false, egui::TextEdit::singleline(&mut self.draft.device_id));
            });
            ui.horizontal(|ui| {
                ui.label("访问密码");
                ui.add(egui::TextEdit::singleline(&mut self.draft.password).password(true));
                ui.label("别人连接本机时需要；留空 = 不需要密码");
            });
            ui.checkbox(&mut self.draft.allow_incoming, "允许其它机器连接本机");
        });
        ui.add_space(6.0);
        ui.group(|ui| {
            ui.strong("自建信令服务器（跨网络连接用；留空则只支持局域网直连）");
            ui.horizontal(|ui| {
                ui.label("信令地址");
                ui.text_edit_singleline(&mut self.draft.server.signaling);
                ui.label("host:21116");
            });
            ui.collapsing("高级：STUN / 中继 / 集群密钥", |ui| {
                ui.horizontal(|ui| {
                    ui.label("STUN 主端口");
                    ui.text_edit_singleline(&mut self.draft.server.stun_primary);
                    ui.label("留空 = 信令主机:21117");
                });
                ui.horizontal(|ui| {
                    ui.label("STUN 副端口");
                    ui.text_edit_singleline(&mut self.draft.server.stun_secondary);
                    ui.label("留空 = 信令主机:21118");
                });
                ui.horizontal(|ui| {
                    ui.label("UDP 中继　　");
                    ui.text_edit_singleline(&mut self.draft.server.relay_udp);
                    ui.label("留空 = 信令主机:21119");
                });
                ui.horizontal(|ui| {
                    ui.label("集群密钥　　");
                    ui.add(egui::TextEdit::singleline(&mut self.draft.server.cluster_key).password(true));
                });
            });
        });
        ui.add_space(6.0);
        ui.group(|ui| {
            ui.strong("画面");
            ui.horizontal(|ui| {
                ui.label("画质档位");
                egui::ComboBox::from_id_salt("quality")
                    .selected_text(match self.draft.quality.as_str() {
                        "lossless" => "真无损（局域网）",
                        "adaptive" => "广域网自适应",
                        _ => "4:4:4 视觉无损",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.draft.quality, "444".into(), "4:4:4 视觉无损");
                        ui.selectable_value(&mut self.draft.quality, "lossless".into(), "真无损（局域网）");
                        ui.selectable_value(&mut self.draft.quality, "adaptive".into(), "广域网自适应");
                    });
            });
            ui.horizontal(|ui| {
                ui.label("最高帧率");
                ui.add(egui::Slider::new(&mut self.draft.max_fps, 15..=120).suffix(" fps"));
            });
            ui.horizontal(|ui| {
                ui.label("最高码率");
                ui.add(egui::Slider::new(&mut self.draft.max_bitrate_kbps, 2_000..=150_000).suffix(" kbps"));
            });
            ui.horizontal(|ui| {
                ui.label("局域网直连端口");
                ui.add(egui::DragValue::new(&mut self.draft.direct_port).range(1024..=65535));
            });
            ui.horizontal(|ui| {
                ui.label("ffmpeg 路径");
                ui.text_edit_singleline(&mut self.draft.ffmpeg);
                ui.label("留空 = 自动查找");
            });
        });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.button("保存并应用").clicked() {
                self.cfg = self.draft.clone();
                self.save_config();
                self.start_services();
                self.notify("设置已保存并生效", false);
            }
            if ui.button("放弃修改").clicked() {
                self.draft = self.cfg.clone();
            }
            ui.label(format!("配置文件：{}", self.cfg_path.display()));
        });
    }

    fn save_config(&mut self) {
        if let Err(err) = config::save(&self.cfg, &self.cfg_path) {
            self.notify(format!("保存配置失败：{err}"), true);
        }
        self.draft = self.cfg.clone();
    }

    fn remote_page(&mut self, ui: &mut egui::Ui) {
        let Some(viewer) = self.viewer.as_mut() else {
            ui.label("当前没有连接");
            return;
        };
        let stats = viewer.session.stats();
        let mut disconnect = false;
        ui.horizontal(|ui| {
            ui.strong(&viewer.label);
            ui.label(&viewer.route);
            ui.label(format!(
                "{:?} · {:.0} fps · {:.1} Mbps · {:.0} ms · {:?}/{:?}{}",
                stats.state,
                stats.fps,
                stats.bitrate_mbps,
                stats.rtt_ms,
                stats.active_codec,
                stats.active_chroma,
                if stats.is_relayed { " · 中继" } else { "" }
            ));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("断开连接").clicked() {
                    disconnect = true;
                }
                if viewer.captured {
                    if ui.button("释放键鼠").clicked() {
                        viewer.captured = false;
                    }
                } else {
                    ui.label("点击画面以捕获键鼠");
                }
            });
        });
        ui.separator();

        let avail = ui.available_size();
        let (response, painter) = ui.allocate_painter(avail, egui::Sense::click());
        let (width, height) = viewer.frame_size;
        let rect = if width > 0 && height > 0 {
            fit_aspect(response.rect, width as f32 / height as f32)
        } else {
            response.rect
        };
        if let Some(texture) = &viewer.texture {
            painter.image(
                texture.id(),
                rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
        } else {
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "等待第一帧画面…",
                egui::FontId::proportional(18.0),
                egui::Color32::GRAY,
            );
        }
        viewer.image_rect = Some(rect);
        if disconnect {
            self.disconnect();
        }
    }
}

impl eframe::App for DesktopApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll();
        egui::CentralPanel::default().show(ui, |ui| {
            self.top_bar(ui);
            match self.page {
                Page::Devices => self.devices_page(ui),
                Page::Settings => self.settings_page(ui),
                Page::Remote => self.remote_page(ui),
            }
        });
        // Peers, status and stats change without input; keep the window ticking.
        self.ctx.request_repaint_after(Duration::from_millis(250));
    }

    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if self.page != Page::Remote {
            return;
        }
        let Some(viewer) = self.viewer.as_mut() else {
            return;
        };
        let Some(rect) = viewer.image_rect else {
            return;
        };

        if !viewer.captured {
            // A click on the picture starts capturing; the click itself still goes to egui.
            let clicked = raw_input.events.iter().any(|event| {
                matches!(event, egui::Event::PointerButton { pos, pressed: true, .. } if rect.contains(*pos))
            });
            if clicked {
                viewer.captured = true;
            }
            return;
        }

        let release = raw_input.events.iter().any(|event| {
            matches!(event, egui::Event::Key { key: egui::Key::Escape, pressed: true, modifiers, .. }
                if modifiers.ctrl && modifiers.alt && modifiers.shift)
        });
        if release {
            viewer.captured = false;
            raw_input
                .events
                .retain(|event| !matches!(event, egui::Event::Key { .. } | egui::Event::Text(_) | egui::Event::Ime(_)));
            return;
        }

        let mut pointer = std::mem::take(&mut viewer.pointer);
        let mut remote = Vec::new();
        raw_input.events.retain(|event| {
            let inside = match event {
                egui::Event::PointerMoved(pos) | egui::Event::PointerButton { pos, .. } => rect.contains(*pos),
                egui::Event::MouseWheel { .. } => pointer.last_position().is_some_and(|pos| rect.contains(pos)),
                _ => false,
            };
            let goes_remote = match event {
                // Everything typed goes to the remote machine while input is captured.
                egui::Event::Key { .. } | egui::Event::Text(_) | egui::Event::Ime(_) | egui::Event::PointerGone => true,
                egui::Event::PointerMoved(_) | egui::Event::PointerButton { .. } | egui::Event::MouseWheel { .. } => inside,
                _ => false,
            };
            if goes_remote {
                remote.push(event.clone());
            }
            !goes_remote
        });
        if !remote.is_empty() {
            let events = input::translate(&remote, rect, viewer.surface_id, &mut pointer);
            if !events.is_empty()
                && let Err(err) = viewer.session.send_input_batch(events)
            {
                warn!("input not sent: {err}");
            }
        }
        viewer.pointer = pointer;
    }
}

/// Largest rectangle with `aspect` that fits in `outer`, centered.
fn fit_aspect(outer: egui::Rect, aspect: f32) -> egui::Rect {
    let size = outer.size();
    if size.x <= 0.0 || size.y <= 0.0 || aspect <= 0.0 {
        return outer;
    }
    let (width, height) = if size.x / size.y > aspect {
        (size.y * aspect, size.y)
    } else {
        (size.x, size.x / aspect)
    };
    egui::Rect::from_center_size(outer.center(), egui::Vec2::new(width, height))
}

/// BGRA (as decoders deliver it) -> egui image. Alpha is forced opaque: screen capture leaves
/// it undefined.
fn bgra_to_image(mut frame: DecodedFrame) -> egui::ColorImage {
    let pixels: Vec<egui::Color32> = frame
        .pixels
        .chunks_exact(4)
        .map(|px| egui::Color32::from_rgba_premultiplied(px[2], px[1], px[0], 255))
        .collect();
    frame.pixels.clear();
    egui::ColorImage::new([frame.width as usize, frame.height as usize], pixels)
}

/// egui's built-in fonts have no CJK glyphs; add the system font so Chinese labels render.
fn install_cjk_font(ctx: &egui::Context) {
    let candidates: &[&str] = if cfg!(windows) {
        &[
            r"C:\Windows\Fonts\msyh.ttc",
            r"C:\Windows\Fonts\msyh.ttf",
            r"C:\Windows\Fonts\simhei.ttf",
            r"C:\Windows\Fonts\simsun.ttc",
            r"C:\Windows\Fonts\Deng.ttf",
        ]
    } else if cfg!(target_os = "macos") {
        &[
            "/System/Library/Fonts/PingFang.ttc",
            "/System/Library/Fonts/STHeiti Medium.ttc",
            "/System/Library/Fonts/Hiragino Sans GB.ttc",
            "/Library/Fonts/Arial Unicode.ttf",
        ]
    } else {
        &[
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        ]
    };
    let Some(bytes) = candidates
        .iter()
        .find_map(|path| std::fs::read(path).ok())
    else {
        warn!("no system CJK font found; Chinese text may not render");
        return;
    };
    let mut fonts = egui::FontDefinitions::default();
    fonts
        .font_data
        .insert("system-cjk".into(), Arc::new(egui::FontData::from_owned(bytes)));
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        fonts.families.entry(family).or_default().push("system-cjk".into());
    }
    ctx.set_fonts(fonts);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picture_fits_inside_the_panel_and_keeps_aspect() {
        let outer = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(1000.0, 600.0));
        let wide = fit_aspect(outer, 16.0 / 9.0);
        assert!((wide.width() - 1000.0).abs() < 0.01);
        assert!((wide.height() - 562.5).abs() < 0.01);
        assert!(outer.contains_rect(wide));

        let tall = fit_aspect(outer, 9.0 / 16.0);
        assert!((tall.height() - 600.0).abs() < 0.01);
        assert!(outer.contains_rect(tall));
    }

    #[test]
    fn bgra_becomes_opaque_rgba() {
        let frame = DecodedFrame {
            width: 2,
            height: 1,
            pixels: vec![1, 2, 3, 0, 10, 20, 30, 255],
        };
        let image = bgra_to_image(frame);
        assert_eq!(image.resolution(), [2, 1]);
        let raw = image.as_raw();
        assert_eq!(&raw[0..4], &[3, 2, 1, 255]);
        assert_eq!(&raw[4..8], &[30, 20, 10, 255]);
    }
}
