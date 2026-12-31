//! PrismaDesk Windows host CLI and Session 0 service entry point.
//!
//! This binary is the standalone `prismadesk-host` process. It parses command-line arguments with
//! `clap`, optionally loads a JSON [`HostConfig`] from `--config-json`, applies the CLI values on
//! top, and runs [`HostRuntime::run`] until the host exits.
//!
//! CLI precedence: only flags actually passed on the command line overwrite the value from the
//! JSON file; unset flags leave the file value (or `HostConfig::default()`) untouched.
//! Logging uses `tracing` with the `RUST_LOG` filter when set and falls back to `info`.
//!
//! Passing `--service-mode` is intended for a Windows Session 0 service wrapper, which lets the
//! host keep streaming and accept SAS input before any interactive user logs on.

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use prismadesk_host::{HostConfig, HostRuntime};
use prismadesk_proto::EncodeQualityMode;
use tracing::info;
use tracing_subscriber::EnvFilter;

/// Encode quality profile selectable on the command line with `--quality`.
#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliQuality {
    /// NVENC hardware lossless (lossless tuning, `constQP=0`, YUV 4:4:4) for LAN links.
    Lossless,
    /// Ultra-low-latency YUV 4:4:4 (AV1 4:4:4, HEVC 4:4:4 or Dual-NV12 depending on GPU and
    /// client capabilities).
    #[value(name = "444")]
    Visual444,
    /// Bandwidth-adaptive WAN mode, which may use 4:2:0 chroma (for example AV1 4:2:0).
    Adaptive,
}

/// Maps the CLI `--quality` value to the wire-protocol encode quality mode.
impl From<CliQuality> for EncodeQualityMode {
    /// Converts `q` into its corresponding [`EncodeQualityMode`].
    fn from(q: CliQuality) -> Self {
        match q {
            CliQuality::Lossless => EncodeQualityMode::HardwareLossless,
            CliQuality::Visual444 => EncodeQualityMode::VisualLossless444,
            CliQuality::Adaptive => EncodeQualityMode::AdaptiveWan,
        }
    }
}

/// Command-line arguments for the standalone `prismadesk-host` process.
///
/// Each field is also clap help text; the defaults mirror `prismadesk-serverd`'s well-known
/// port layout so a local server on loopback works without extra flags.
#[derive(Debug, Parser)]
#[command(
    name = "prismadesk-host",
    version,
    about = "PrismaDesk Windows Host NVENC desktop streaming & IDD Virtual Display daemon"
)]
struct CliArgs {
    /// Optional JSON configuration file path (CLI flags override file defaults).
    #[arg(long)]
    config_json: Option<PathBuf>,

    /// Signaling server address (`host:port`); overrides the config file only when passed.
    #[arg(long)]
    server: Option<String>,

    /// Primary STUN probe server (`host:port`); overrides the config file only when passed.
    #[arg(long)]
    stun_primary: Option<String>,

    /// Secondary STUN probe server (`host:port`) for symmetric NAT stride analysis.
    #[arg(long)]
    stun_secondary: Option<String>,

    /// Unique device ID registered with `prismadesk-serverd`.
    #[arg(long)]
    device_id: Option<String>,

    /// Human-readable host name shown on Mac/iPad/mobile clients.
    #[arg(long)]
    device_name: Option<String>,

    /// Directory holding the protected persistent host identity file (defaults to
    /// PRISMADESK_IDENTITY_DIR or the per-user PrismaDesk identity directory).
    #[arg(long)]
    identity_dir: Option<PathBuf>,

    /// Confirm host identity rotation and exit without registering. For a first upgrade,
    /// release the old pin on serverd instead of rotating an already-created identity.
    #[arg(long, default_value_t = false)]
    rotate_identity: bool,

    /// Optional private cluster access key.
    #[arg(long)]
    cluster_key: Option<String>,

    /// Host access password (verified via SHA-256 proof). A non-empty access password is required
    /// (via `--password` or `access_password` in `--config-json`) unless there is no password and
    /// `--no-password` is passed.
    #[arg(long)]
    password: Option<String>,

    /// Explicitly allow passwordless remote access (required when no access password is configured;
    /// does not clear an already configured password).
    #[arg(long, default_value_t = false)]
    no_password: bool,

    /// Default encode quality profile (`lossless`, `444`, or `adaptive`); overrides the config
    /// file only when passed.
    #[arg(long, value_enum)]
    quality: Option<CliQuality>,

    /// Target frame rate (Hz); overrides the config file only when passed.
    #[arg(long)]
    fps: Option<u16>,

    /// Maximum bitrate budget in kbps; overrides the config file only when passed.
    #[arg(long)]
    max_bitrate_kbps: Option<u32>,

    /// Run in Windows Session 0 service mode (enables SAS Ctrl+Alt+Del & headless pre-logon streaming).
    /// Pass `--service-mode=false` to override a true file value.
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true")]
    service_mode: Option<bool>,

    /// Require the hardware NVENC encoder (the default production behavior); pass
    /// `--require-hardware-encoder=false` to override a true file value. The synthetic test encoder
    /// is never used by production sessions.
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true")]
    require_hardware_encoder: Option<bool>,

    /// (Windows) Install the zero-daemon on-demand RDP-to-physical-console handoff helper.
    #[cfg(windows)]
    #[arg(long, hide = true)]
    install_rdp_handoff: bool,

    /// (Windows) Remove the on-demand RDP-to-physical-console handoff helper.
    #[cfg(windows)]
    #[arg(long, hide = true)]
    uninstall_rdp_handoff: bool,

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

/// Initializes logging, merges CLI arguments into the host configuration, and runs the host until
/// exit.
///
/// # Errors
///
/// Returns an error when `--config-json` cannot be read or parsed as [`HostConfig`], when no access
/// password is configured without `--no-password`, or when [`HostRuntime::run`] exits with an error.
#[tokio::main]
async fn main() -> Result<()> {
    #[cfg(windows)]
    enable_per_monitor_v2_dpi();
    #[cfg(windows)]
    let _timer_guard = HighResTimerGuard::new();

    // Honour RUST_LOG when set; otherwise default to the info level.
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args = CliArgs::parse();

    #[cfg(windows)]
    {
        if args.install_rdp_handoff {
            prismadesk_host::install_handoff_helper("--install-rdp-handoff")
                .map_err(anyhow::Error::msg)?;
            println!("PrismaDeskConsoleHandoff installed (on-demand, zero background daemon).");
            return Ok(());
        }
        if args.uninstall_rdp_handoff {
            prismadesk_host::uninstall_handoff_helper("--uninstall-rdp-handoff")
                .map_err(anyhow::Error::msg)?;
            println!("PrismaDeskConsoleHandoff uninstalled.");
            return Ok(());
        }
        if args.rdp_handoff_service {
            prismadesk_host::run_oneshot_handoff_service_dispatcher()
                .map_err(anyhow::Error::msg)?;
            return Ok(());
        }
        if let (Some(caller_pid), Some(nonce)) = (
            args.session_input_helper_pid,
            args.session_input_helper_nonce.as_deref(),
        ) {
            prismadesk_host::run_session_input_helper(caller_pid, nonce)
                .map_err(anyhow::Error::msg)?;
            return Ok(());
        }
    }

    // Load the JSON config first when requested; only flags explicitly passed on the command line
    // override the file values below, while unset flags keep the file (or default) configuration.
    let mut config = if let Some(path) = &args.config_json {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read host config file {}", path.display()))?;
        parse_host_config_json(&raw)
            .with_context(|| format!("invalid JSON in {}", path.display()))?
    } else {
        HostConfig::default()
    };

    apply_cli_overrides(&mut config, &args);

    if args.rotate_identity {
        HostRuntime::rotate_persisted_identity(&config, args.identity_dir.as_deref())
            .context("rotate persisted host identity")?;
        println!(
            "Rotated the host identity; no registration attempted.\n\
             1. Verify device ownership and stop any old instances.\n\
             2. On the server host with PRISMA_CLUSTER_KEY set, run:\n\
                prismadesk-serverd release-pin --device-id {:?}\n\
                For a custom signaling port add --server 127.0.0.1:PORT.\n\
             3. After confirmation, restart this host with the same device ID and identity directory, without --rotate-identity.",
            config.device_id
        );
        return Ok(());
    }

    enforce_password_policy(&config, args.no_password)?;

    info!(
        device_id = %config.device_id,
        server = %config.server_addr,
        quality = ?config.default_quality,
        fps = config.target_fps,
        service_mode = config.service_mode,
        "starting prismadesk-host"
    );

    let runtime = HostRuntime::try_new_with_identity_dir(config, args.identity_dir.as_deref())
        .context("load persisted host identity")?;
    runtime
        .run()
        .await
        .context("prismadesk-host runtime exited")?;
    Ok(())
}

/// Parses a [`HostConfig`] from JSON after stripping an optional leading UTF-8 BOM.
fn parse_host_config_json(raw: &str) -> serde_json::Result<HostConfig> {
    let stripped = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    serde_json::from_str(stripped)
}

/// Refuses to start the host without an access password unless `no_password` is explicitly true.
///
/// `--no-password` only relaxes this startup check; it never clears `config.access_password`.
fn enforce_password_policy(config: &HostConfig, no_password: bool) -> Result<()> {
    if !no_password && config.effective_access_password().is_none() {
        anyhow::bail!(
            "refusing to start host without an access password: pass --password <password> \
             (or set access_password in --config-json), or pass --no-password explicitly to \
             allow passwordless access"
        );
    }
    Ok(())
}

/// Applies only the CLI arguments that were explicitly passed on top of the file/default host
/// configuration, so clap defaults never overwrite values from `--config-json`.
fn apply_cli_overrides(config: &mut HostConfig, args: &CliArgs) {
    if let Some(server) = &args.server {
        config.server_addr = server.clone();
    }
    if let Some(stun_primary) = &args.stun_primary {
        config.stun_primary = stun_primary.clone();
    }
    if let Some(stun_secondary) = &args.stun_secondary {
        config.stun_secondary = stun_secondary.clone();
    }
    if let Some(device_id) = &args.device_id {
        config.device_id = device_id.clone();
    }
    if let Some(device_name) = &args.device_name {
        config.device_name = device_name.clone();
    }
    if let Some(cluster_key) = &args.cluster_key {
        config.cluster_key = Some(cluster_key.clone());
    }
    if let Some(password) = &args.password {
        config.access_password = Some(password.clone());
    }
    if let Some(quality) = args.quality {
        config.default_quality = quality.into();
    }
    if let Some(fps) = args.fps {
        config.target_fps = fps;
    }
    if let Some(max_bitrate_kbps) = args.max_bitrate_kbps {
        config.max_bitrate_kbps = max_bitrate_kbps;
    }
    if let Some(service_mode) = args.service_mode {
        config.service_mode = service_mode;
    }
    if let Some(require_hardware_encoder) = args.require_hardware_encoder {
        config.require_hardware_encoder = require_hardware_encoder;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_file_fps_and_hardware_requirement_survive_absent_cli_defaults() {
        let mut config: HostConfig = serde_json::from_str(
            r#"{
                "server_addr": "10.0.0.5:21116",
                "stun_primary": "10.0.0.5:21117",
                "stun_secondary": "10.0.0.5:21118",
                "device_id": "file-host",
                "device_name": "File Host",
                "cluster_key": null,
                "access_password": null,
                "default_quality": "AdaptiveWan",
                "target_fps": 45,
                "max_bitrate_kbps": 42000,
                "fec_overhead_percent": 20,
                "retransmit_cache_size": 2048,
                "service_mode": true,
                "dry_run_power": true,
                "require_hardware_encoder": true
            }"#,
        )
        .expect("config json");
        let args = CliArgs::try_parse_from(["prismadesk-host"]).expect("parse cli");
        apply_cli_overrides(&mut config, &args);
        assert_eq!(config.target_fps, 45);
        assert!(config.require_hardware_encoder);
        assert_eq!(config.default_quality, EncodeQualityMode::AdaptiveWan);
        assert_eq!(config.max_bitrate_kbps, 42000);
        assert!(config.service_mode);
        assert_eq!(config.server_addr, "10.0.0.5:21116");
        assert_eq!(config.device_id, "file-host");
    }

    #[test]
    fn explicit_cli_flags_override_file_values() {
        let mut config = HostConfig {
            target_fps: 45,
            require_hardware_encoder: true,
            ..HostConfig::default()
        };
        let args = CliArgs::try_parse_from([
            "prismadesk-host",
            "--fps",
            "60",
            "--require-hardware-encoder=false",
            "--quality",
            "lossless",
            "--max-bitrate-kbps",
            "50000",
            "--service-mode",
            "--server",
            "192.0.2.1:21116",
            "--stun-primary",
            "192.0.2.1:21117",
            "--stun-secondary",
            "192.0.2.1:21118",
            "--device-id",
            "cli-host",
            "--device-name",
            "CLI Host",
        ])
        .expect("parse cli");
        apply_cli_overrides(&mut config, &args);
        assert_eq!(config.target_fps, 60);
        assert!(!config.require_hardware_encoder);
        assert_eq!(config.default_quality, EncodeQualityMode::HardwareLossless);
        assert_eq!(config.max_bitrate_kbps, 50000);
        assert!(config.service_mode);
        assert_eq!(config.server_addr, "192.0.2.1:21116");
        assert_eq!(config.device_id, "cli-host");
        assert_eq!(config.device_name, "CLI Host");
    }

    #[test]
    fn explicit_require_hardware_encoder_flag_sets_true() {
        let mut config = HostConfig {
            require_hardware_encoder: false,
            ..HostConfig::default()
        };
        let args = CliArgs::try_parse_from(["prismadesk-host", "--require-hardware-encoder"])
            .expect("parse cli");
        apply_cli_overrides(&mut config, &args);
        assert!(config.require_hardware_encoder);
    }

    #[test]
    fn parse_host_config_json_accepts_bom_and_plain_json() {
        let expected = HostConfig {
            access_password: Some("s3cret".to_owned()),
            ..HostConfig::default()
        };
        let plain = serde_json::to_string(&expected).expect("serialize config");
        let with_bom = format!("\u{FEFF}{plain}");

        let plain_parsed = parse_host_config_json(&plain).expect("plain JSON parses");
        assert_eq!(plain_parsed.effective_access_password(), Some("s3cret"));
        assert_eq!(plain_parsed.device_id, expected.device_id);

        let bom_parsed = parse_host_config_json(&with_bom).expect("BOM JSON parses");
        assert_eq!(bom_parsed.access_password, expected.access_password);
        assert_eq!(bom_parsed.device_id, expected.device_id);
        assert!(serde_json::from_str::<HostConfig>(&with_bom).is_err());
    }

    #[test]
    fn password_policy_requires_password_unless_no_password_is_set() {
        let mut config = HostConfig {
            access_password: None,
            ..HostConfig::default()
        };
        assert!(enforce_password_policy(&config, false).is_err());
        assert!(enforce_password_policy(&config, true).is_ok());

        config.access_password = Some(String::new());
        assert!(enforce_password_policy(&config, false).is_err());
        assert!(enforce_password_policy(&config, true).is_ok());

        config.access_password = Some("correct horse".to_owned());
        assert!(enforce_password_policy(&config, false).is_ok());
    }

    #[test]
    fn no_password_flag_parses_and_defaults_to_false() {
        let default_args = CliArgs::try_parse_from(["prismadesk-host"]).expect("parse default cli");
        assert!(!default_args.no_password);

        let args = CliArgs::try_parse_from(["prismadesk-host", "--no-password"])
            .expect("parse --no-password");
        assert!(args.no_password);
    }

    #[test]
    fn password_cli_overrides_are_checked_by_password_policy() {
        let mut config = HostConfig::default();
        let password_args = CliArgs::try_parse_from(["prismadesk-host", "--password", "foo"])
            .expect("parse --password foo");
        apply_cli_overrides(&mut config, &password_args);
        assert!(enforce_password_policy(&config, password_args.no_password).is_ok());

        let mut empty_config = HostConfig::default();
        let empty_args = CliArgs::try_parse_from(["prismadesk-host", "--password", ""])
            .expect("parse empty --password");
        apply_cli_overrides(&mut empty_config, &empty_args);
        assert!(enforce_password_policy(&empty_config, empty_args.no_password).is_err());
        assert!(enforce_password_policy(&empty_config, true).is_ok());

        let mut both_config = HostConfig::default();
        let both_args =
            CliArgs::try_parse_from(["prismadesk-host", "--password", "foo", "--no-password"])
                .expect("parse --password and --no-password");
        apply_cli_overrides(&mut both_config, &both_args);
        assert!(enforce_password_policy(&both_config, both_args.no_password).is_ok());
        assert_eq!(both_config.access_password.as_deref(), Some("foo"));
    }
}
