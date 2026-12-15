//! PrismaDesk desktop client: asymmetric operator cockpit (`ControllerOnly` by default)
//! with optional opt-in host mode (`--enable-host` / `--smoke-host` / Windows service).

// The macOS backend is one FFI layer whose unsafe functions call other unsafe functions
// throughout; each of them documents its own preconditions.
#![allow(unsafe_op_in_unsafe_fn)]

mod annexb;
mod audio_out;
mod av1;
mod config;
mod decode;
mod discovery;
mod host;
mod hotkey_grab;
mod input;
mod local_displays;
#[cfg(windows)]
mod mf;
mod pixel;
mod satellite_win;
#[cfg(windows)]
mod service_win;
mod smoke;
mod ui;
mod viewer;

use std::path::PathBuf;

use clap::Parser;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "prismadesk-desktop",
    about = "PrismaDesk asymmetric operator cockpit & remote desktop client"
)]
struct Args {
    /// Configuration file to use instead of the per-user default (lets two instances run on one machine).
    #[arg(long)]
    config: Option<PathBuf>,

    /// Override the signaling server (host:port) for this run.
    #[arg(long)]
    server: Option<String>,

    /// Override the access password for this run.
    #[arg(long)]
    password: Option<String>,

    /// Allow passwordless access (empty access password) for this run.
    #[arg(long)]
    no_password: bool,

    /// Override the device id for this run.
    #[arg(long)]
    device_id: Option<String>,

    /// Override the device name for this run.
    #[arg(long)]
    name: Option<String>,

    /// Override the ffmpeg executable path for this run.
    #[arg(long)]
    ffmpeg: Option<String>,

    /// Force strict asymmetric operator mode ("Matrix" model: zero inbound UDP listener, zero cluster host registration, zero discovery broadcast).
    #[arg(long)]
    controller_only: bool,

    /// Explicitly opt into inbound hosting (`RoleMode::HostOrPeer` + `allow_incoming = true`) for this run.
    #[arg(long)]
    enable_host: bool,

    /// Run the host side and LAN discovery for this many seconds without a window, print status and exit.
    #[arg(long)]
    smoke_host: Option<u64>,

    /// Connect without a window to "lan:IP:PORT" or to a device id through the server, print stats and exit.
    #[arg(long)]
    smoke_connect: Option<String>,

    /// How long --smoke-connect stays connected.
    #[arg(long, default_value_t = 10)]
    smoke_secs: u64,

    /// With --smoke-connect: also send mouse and keyboard events to the host.
    #[arg(long)]
    smoke_input: bool,

    /// Override the direct-LAN host port for this run.
    #[arg(long)]
    direct_port: Option<u16>,

    /// Open a remote-desktop session right after launch: "lan:IP:PORT" or a device id through the server.
    #[arg(long)]
    connect: Option<String>,

    /// (Windows) Install and start PrismaDeskService (Session 0 LocalSystem unattended daemon: no RDP needed, supports lock/login screen & UAC).
    #[cfg(windows)]
    #[arg(long)]
    install_service: bool,

    /// (Windows) Stop and remove PrismaDeskService.
    #[cfg(windows)]
    #[arg(long)]
    uninstall_service: bool,

    /// (Windows internal) Run as the Session 0 Windows Service dispatcher.
    #[cfg(windows)]
    #[arg(long, hide = true)]
    service: bool,

    /// (Windows internal) Run the headless active-console host worker spawned by PrismaDeskService.
    #[cfg(windows)]
    #[arg(long, hide = true)]
    console_host: bool,
}

impl Args {
    fn apply(&self, cfg: &mut config::AppConfig) {
        if let Some(server) = &self.server {
            cfg.server.signaling = server.clone();
        }
        if let Some(password) = &self.password {
            cfg.password = password.clone();
        }
        if self.no_password {
            cfg.password.clear();
        }
        if let Some(device_id) = &self.device_id {
            cfg.device_id = device_id.clone();
        }
        if let Some(name) = &self.name {
            cfg.device_name = name.clone();
        }
        if let Some(ffmpeg) = &self.ffmpeg {
            cfg.ffmpeg = ffmpeg.clone();
        }
        if let Some(port) = self.direct_port {
            cfg.direct_port = port;
        }

        let mut host_requested = self.enable_host || self.smoke_host.is_some();
        #[cfg(windows)]
        {
            host_requested = host_requested || self.console_host || self.install_service;
        }
        if host_requested {
            cfg.enable_hosting();
        }
        if self.controller_only {
            cfg.enforce_controller_only();
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    let (mut cfg, cfg_path) = config::load_or_create_at(args.config.as_deref());
    args.apply(&mut cfg);

    #[cfg(windows)]
    {
        if args.install_service {
            let _ = config::save(&cfg, &cfg_path);
            service_win::install_and_start(&cfg_path)?;
            println!("PrismaDeskService installed and running.");
            return Ok(());
        }
        if args.uninstall_service {
            service_win::uninstall()?;
            println!("PrismaDeskService uninstalled.");
            return Ok(());
        }
        if args.service {
            service_win::run_service_dispatcher(&cfg_path)?;
            return Ok(());
        }
        if args.console_host {
            return smoke::console_host(cfg, cfg_path);
        }
    }

    if let Some(secs) = args.smoke_host {
        return smoke::host(cfg, secs);
    }
    if let Some(target) = &args.smoke_connect {
        return smoke::connect(cfg, target, args.smoke_secs, args.smoke_input);
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([860.0, 560.0]),
        ..Default::default()
    };
    eframe::run_native(
        "PrismaDesk",
        options,
        Box::new(move |cc| {
            Ok(Box::new(ui::DesktopApp::new(
                cc,
                cfg,
                cfg_path,
                args.connect,
            )))
        }),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RoleMode;

    #[test]
    fn cli_flags_enforce_controller_only_and_enable_host_cleanly() {
        let mut cfg = config::AppConfig::default();
        assert_eq!(cfg.role_mode, RoleMode::ControllerOnly);
        assert!(!cfg.is_hosting_enabled());

        let enable = Args::parse_from(["prismadesk-desktop", "--enable-host"]);
        enable.apply(&mut cfg);
        assert_eq!(cfg.role_mode, RoleMode::HostOrPeer);
        assert!(cfg.allow_incoming);
        assert!(cfg.is_hosting_enabled());

        let force_ctl = Args::parse_from(["prismadesk-desktop", "--controller-only"]);
        force_ctl.apply(&mut cfg);
        assert_eq!(cfg.role_mode, RoleMode::ControllerOnly);
        assert!(!cfg.allow_incoming);
        assert!(!cfg.is_hosting_enabled());

        let mut smoke_cfg = config::AppConfig::default();
        let smoke = Args::parse_from(["prismadesk-desktop", "--smoke-host", "2"]);
        smoke.apply(&mut smoke_cfg);
        assert_eq!(smoke_cfg.role_mode, RoleMode::HostOrPeer);
        assert!(smoke_cfg.is_hosting_enabled());

        let mut open_cfg = config::AppConfig::default();
        let open = Args::parse_from(["prismadesk-desktop", "--enable-host", "--no-password"]);
        open.apply(&mut open_cfg);
        assert!(open_cfg.is_hosting_enabled());
        assert!(open_cfg.is_passwordless());
        assert!(open_cfg.host_password().is_none());
    }
}
