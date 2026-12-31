//! PrismaDesk desktop client: asymmetric operator cockpit (`ControllerOnly` by default)
//! with optional opt-in host mode (`--enable-host` / `--smoke-host` / Windows service).
//!
//! This is the binary entry point. `main` parses the command-line arguments, loads (or creates)
//! the per-user `client.json` configuration, applies the CLI overrides for this run, and then
//! dispatches either a window-less smoke mode or the egui UI. Command-line flags override the
//! configuration file only for the current run; the loaded file is not rewritten by the
//! window-less modes, except `--install-service`, which saves the effective configuration before
//! registering the service.
//!
//! Hosting is opt-in: `--enable-host`, `--smoke-host`, `--console-host` and `--install-service`
//! enable it (`RoleMode::HostOrPeer` with `allow_incoming = true`), while `--controller-only`
//! forces `RoleMode::ControllerOnly`. If both kinds of flag are passed, `--controller-only` is
//! applied last and wins.
//!
//! Platform support: the UI, configuration and viewer are cross-platform. The Windows service
//! flags and their handlers, the Media Foundation module (`mf`) and the service supervisor are
//! compiled only on Windows.

// The macOS backend is one FFI layer whose unsafe functions call other unsafe functions
// throughout; each of them documents its own preconditions.
#![allow(unsafe_op_in_unsafe_fn)]
// Release builds are GUI executables: hide the console window on Explorer launches.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

/// Annex-B / AVCC NAL unit conversions shared by the decoders and the macOS encoder.
mod annexb;
/// Windows WASAPI audio renderer, headless fallback and A/V sync clock.
mod audio_out;
/// Pure-Rust AV1 OBU parsing and bitstream sanitizers.
mod av1;
/// Per-target local clipboard dispatch with policy, size and queue result accounting.
mod clipboard_dispatch;
/// Mac clipboard synchronization, echo suppression, copy/pull tracking and reliable paste coordinator.
mod clipboard_sync;
/// Persistent client settings: identity, role mode, password, server and peers.
mod config;
/// Multi-track video decoding for the connecting side.
mod decode;
/// Passive/active UDP broadcast LAN discovery on port 21120.
mod discovery;
/// Per-monitor modes requested by the controller during display matching.
mod display_profile;
/// Embedded host agent used when the desktop client is opted into hosting.
mod host;
/// Low-level keyboard hook and operator chord handling.
mod hotkey_grab;
/// Local mouse and keyboard event capture for remote input.
mod input;
/// Stable session identifiers and focus-aware input targeting across cockpit and satellite windows.
mod input_target;
/// Replaceable local plain-text clipboard interface (`NSPasteboard` on macOS, Win32 on Windows).
mod local_clipboard;
/// Native local-display enumeration used when reconciling the host topology.
mod local_displays;
/// Shared macOS keyboard shortcut, operator-chord, gesture-dedup, and IME pipeline.
mod mac_keymap;
/// macOS zero-copy IOSurface-backed `GL_TEXTURE_RECTANGLE` presenter for `egui_glow`.
#[cfg(target_os = "macos")]
mod macos_gl_surface;
/// Shared Media Foundation start-up, device manager and hardware transform lookup.
#[cfg(windows)]
mod mf;
/// CPU pixel-format conversion helpers (BGRA/RGBA to NV12/Dual-NV12).
mod pixel;
/// Native D3D11 Flip-Model satellite windows for multi-screen viewing.
mod satellite_win;
/// Windows Session-0 service installation, SCM dispatcher and console-host supervisor.
#[cfg(windows)]
mod service_win;
/// Window-less smoke-test modes for builds validated without a desktop session.
mod smoke;
/// egui/eframe operator cockpit.
mod ui;
/// Connecting-side session setup, decoder demultiplexing and input forwarding.
mod viewer;

use std::path::PathBuf;

use clap::Parser;
use tracing_subscriber::EnvFilter;

/// Command-line arguments accepted by the desktop client.
///
/// Every override is collected into an `Args` value and applied to the loaded configuration by
/// `Args::apply`; the clap field docs also serve as the `--help` text. `--smoke-connect`
/// takes precedence over launching the UI, and `--smoke-host` takes precedence over
/// `--smoke-connect`.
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

    /// (Windows) Install the zero-daemon on-demand RDP-to-physical-console handoff helper.
    #[cfg(windows)]
    #[arg(long, hide = true)]
    install_rdp_handoff: bool,

    /// (Windows) Remove the on-demand RDP-to-physical-console handoff helper.
    #[cfg(windows)]
    #[arg(long, hide = true)]
    uninstall_rdp_handoff: bool,

    /// (Windows) Purge orphan PrismaDesk IDD virtual displays (upgrading the helper to v3 if needed).
    #[cfg(windows)]
    #[arg(long)]
    reset_idd_driver: bool,

    /// (Windows internal) One-shot SCM entry point for `PrismaDeskConsoleHandoff`.
    #[cfg(windows)]
    #[arg(long, hide = true)]
    rdp_handoff_service: bool,

    /// (Windows internal) Parent PID watched by the session-scoped UIPI elevated input helper.
    #[cfg(windows)]
    #[arg(long, hide = true)]
    session_input_helper_pid: Option<u32>,

    /// (Windows internal) Pipe nonce connected by the session-scoped UIPI elevated input helper.
    #[cfg(windows)]
    #[arg(long, hide = true)]
    session_input_helper_nonce: Option<String>,
}

impl Args {
    /// Applies the command-line overrides in place on `cfg`.
    ///
    /// Each `Some` override replaces the corresponding configuration field. `--no-password`
    /// clears the access password (passwordless access). `--controller-only` is applied after
    /// the host-enabling flags, so it wins when both are present. The `console_host` and
    /// `install_service` flags also enable hosting on Windows, where the service must run with
    /// inbound hosting available.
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
            host_requested = host_requested || self.install_service;
        }
        if host_requested {
            cfg.enable_hosting();
        }
        if self.controller_only {
            // Applied last so an explicit strict-operator flag overrides any host-enabling flag.
            cfg.enforce_controller_only();
        }
    }
}

/// Attaches to the launching terminal's console in release (`windows` subsystem) builds.
///
/// Launching from Explorer has no parent console, so failure is expected and ignored; running
/// `--smoke-*`, `--service` or `--help` from a terminal keeps stdout/stderr visible.
#[cfg(windows)]
fn attach_parent_console() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(process_id: u32) -> i32;
    }
    // SAFETY: best-effort Win32 call with no pointers; `ATTACH_PARENT_PROCESS` is 0xFFFFFFFF.
    unsafe {
        let _ = AttachConsole(0xFFFF_FFFF);
    }
}

/// No-op on non-Windows targets (subsystem attribute only affects Windows GUI builds).
#[cfg(not(windows))]
fn attach_parent_console() {}

#[cfg(windows)]
fn enable_per_monitor_v2_dpi() {
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    // SAFETY: Standard process-wide DPI awareness API with no pointers. Failure (such as
    // `ERROR_ACCESS_DENIED` when already configured by the OS loader) is logged and ignored.
    if let Err(err) =
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }
    {
        tracing::debug!("SetProcessDpiAwarenessContext(PMV2) skipped: {err}");
    }
}

#[cfg(windows)]
struct HighResTimerGuard(bool);

#[cfg(windows)]
impl HighResTimerGuard {
    fn new() -> Self {
        #[link(name = "winmm")]
        unsafe extern "system" {
            fn timeBeginPeriod(u_period: u32) -> u32;
        }
        // SAFETY: Requests 1 ms timer resolution for the lifetime of this process; paired with
        // `timeEndPeriod(1)` in `Drop` when `TIMERR_NOERROR` (0) is returned.
        let active = unsafe { timeBeginPeriod(1) } == 0;
        Self(active)
    }
}

#[cfg(windows)]
impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        if self.0 {
            #[link(name = "winmm")]
            unsafe extern "system" {
                fn timeEndPeriod(u_period: u32) -> u32;
            }
            // SAFETY: Paired strictly with a successful `timeBeginPeriod(1)` call above.
            unsafe {
                let _ = timeEndPeriod(1);
            }
        }
    }
}

/// Runs the desktop client.
///
/// Initializes logging (`RUST_LOG`, defaulting to `info`), parses the CLI, loads and updates
/// the configuration, and dispatches to the Windows service handlers, the smoke modes, or the
/// egui event loop. The native window is fixed to an initial 1280x800 size with an 860x560
/// minimum.
///
/// # Errors
///
/// Returns an error when a Windows service operation fails, a smoke mode fails, or
/// `eframe::run_native` fails. Missing or unreadable configuration is handled by falling back to
/// defaults rather than failing.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(windows)]
    enable_per_monitor_v2_dpi();
    #[cfg(windows)]
    let _timer_guard = HighResTimerGuard::new();

    attach_parent_console();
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
        if args.install_rdp_handoff {
            prismadesk_host::install_handoff_helper("--install-rdp-handoff")?;
            println!("PrismaDeskConsoleHandoff installed (on-demand, zero background daemon).");
            return Ok(());
        }
        if args.uninstall_rdp_handoff {
            prismadesk_host::uninstall_handoff_helper("--uninstall-rdp-handoff")?;
            println!("PrismaDeskConsoleHandoff uninstalled.");
            return Ok(());
        }
        if args.reset_idd_driver {
            let pipe = prismadesk_host::virtual_display::DEFAULT_IDD_PIPE_PATH;
            let swept = prismadesk_host::virtual_display::sweep_persisted_idd_leases(pipe, true);
            let reclaimed = prismadesk_host::virtual_display::reclaim_orphans_via_idd_pipe(pipe);
            let restarted =
                prismadesk_host::reset_idd_driver_or_upgrade_helper("--install-rdp-handoff")?;
            let active = prismadesk_host::virtual_display::wait_for_idd_pipe_ready(
                pipe,
                std::time::Duration::from_secs(5),
            );
            println!(
                "IDD cleanup complete: swept={swept}, reclaimed={reclaimed}, restarted={restarted}, active_monitors={active:?}"
            );
            return Ok(());
        }
        if args.rdp_handoff_service {
            prismadesk_host::run_oneshot_handoff_service_dispatcher()?;
            return Ok(());
        }
        if let (Some(caller_pid), Some(nonce)) = (
            args.session_input_helper_pid,
            args.session_input_helper_nonce.as_deref(),
        ) {
            prismadesk_host::run_session_input_helper(caller_pid, nonce)?;
            return Ok(());
        }
        if args.install_service {
            // Persist the effective configuration (including the CLI overrides) so the service
            // and the active-console host worker read the same settings.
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

    // Smoke modes are mutually exclusive and checked before starting the UI.
    if let Some(secs) = args.smoke_host {
        return smoke::host(cfg, secs);
    }
    if let Some(target) = &args.smoke_connect {
        return smoke::connect(cfg, target, args.smoke_secs, args.smoke_input);
    }

    let mut options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([860.0, 560.0]),
        ..Default::default()
    };
    // macOS WindowServer already composites every window tear-free; disabling blocking
    // NSOpenGLCPSwapInterval prevents `swap_buffers` from stalling the main input/UI thread
    // for up to 8.3-16.6 ms per viewport while `eframe` stays event-driven (`ControlFlow::Wait`).
    options.glow_options.vsync = !cfg!(target_os = "macos");
    eframe::run_native(
        "PrismaDesk",
        options,
        Box::new(move |cc| {
            // `--connect` is handed to the UI so it can open the session once the app exists.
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
