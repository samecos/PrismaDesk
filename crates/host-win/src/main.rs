//! PrismaDesk Windows host CLI and Session 0 service entry point.
//!
//! This binary is the standalone `prismadesk-host` process. It parses command-line arguments with
//! `clap`, optionally loads a JSON [`HostConfig`] from `--config-json`, applies the CLI values on
//! top, and runs [`HostRuntime::run`] until the host exits.
//!
//! CLI precedence: non-optional flags (including those with clap defaults) always overwrite the
//! value from the JSON file; `--cluster-key` and `--password` only overwrite when they are passed.
//! Logging uses `tracing` with the `RUST_LOG` filter when set and falls back to `info`.
//!
//! Passing `--service-mode` is intended for a Windows Session 0 service wrapper, which lets the
//! host keep streaming and accept SAS input before any interactive user logs on.

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use prismadesk_host::{HostConfig, HostRuntime};
use prismadesk_proto::{
    DEFAULT_SIGNALING_PORT, DEFAULT_STUN_PRIMARY_PORT, DEFAULT_STUN_SECONDARY_PORT,
    EncodeQualityMode,
};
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
    about = "PrismaDesk Windows Host zero-copy GPU streaming, Seamless RemoteApp & IDD Virtual Display daemon"
)]
struct CliArgs {
    /// Optional JSON configuration file path (CLI flags override file defaults).
    #[arg(long)]
    config_json: Option<PathBuf>,

    /// Signaling server address (`host:port`).
    #[arg(long, default_value_t = format!("127.0.0.1:{DEFAULT_SIGNALING_PORT}"))]
    server: String,

    /// Primary STUN probe server (`host:port`).
    #[arg(long, default_value_t = format!("127.0.0.1:{DEFAULT_STUN_PRIMARY_PORT}"))]
    stun_primary: String,

    /// Secondary STUN probe server (`host:port`) for symmetric NAT stride analysis.
    #[arg(long, default_value_t = format!("127.0.0.1:{DEFAULT_STUN_SECONDARY_PORT}"))]
    stun_secondary: String,

    /// Unique device ID registered with `prismadesk-serverd`.
    #[arg(long, default_value = "win-host-rtx5070ti")]
    device_id: String,

    /// Human-readable host name shown on Mac/iPad/mobile clients.
    #[arg(long, default_value = "Windows RTX 5070 Ti Workstation")]
    device_name: String,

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

    /// Optional host access password (verified via SHA-256 proof).
    #[arg(long)]
    password: Option<String>,

    /// Default encode quality profile (`lossless`, `444`, or `adaptive`).
    #[arg(long, value_enum, default_value_t = CliQuality::Visual444)]
    quality: CliQuality,

    /// Target frame rate (Hz).
    #[arg(long, default_value_t = 120)]
    fps: u16,

    /// Maximum bitrate budget in kbps.
    #[arg(long, default_value_t = 150_000)]
    max_bitrate_kbps: u32,

    /// Run in Windows Session 0 service mode (enables SAS Ctrl+Alt+Del & headless pre-logon streaming).
    #[arg(long, default_value_t = false)]
    service_mode: bool,

    /// Fail instead of falling back to the synthetic test encoder when NVENC is unavailable.
    #[arg(long, default_value_t = false)]
    require_hardware_encoder: bool,
}

/// Initializes logging, merges CLI arguments into the host configuration, and runs the host until
/// exit.
///
/// # Errors
///
/// Returns an error when `--config-json` cannot be read or parsed as [`HostConfig`], or when
/// [`HostRuntime::run`] exits with an error.
#[tokio::main]
async fn main() -> Result<()> {
    // Honour RUST_LOG when set; otherwise default to the info level.
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args = CliArgs::parse();

    // Load the JSON config first when requested; the CLI values below are applied afterwards, so
    // non-optional flags (including those with clap defaults) override the file.
    let mut config = if let Some(path) = &args.config_json {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read host config file {}", path.display()))?;
        serde_json::from_str::<HostConfig>(&raw)
            .with_context(|| format!("invalid JSON in {}", path.display()))?
    } else {
        HostConfig::default()
    };

    config.server_addr = args.server;
    config.stun_primary = args.stun_primary;
    config.stun_secondary = args.stun_secondary;
    config.device_id = args.device_id;
    config.device_name = args.device_name;
    // Optional flags only override the file when the user actually passed them.
    if args.cluster_key.is_some() {
        config.cluster_key = args.cluster_key;
    }
    if args.password.is_some() {
        config.access_password = args.password;
    }
    config.default_quality = args.quality.into();
    config.target_fps = args.fps;
    config.max_bitrate_kbps = args.max_bitrate_kbps;
    config.service_mode = args.service_mode;
    config.require_hardware_encoder = args.require_hardware_encoder;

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
    runtime.run().await.context("prismadesk-host runtime exited")?;
    Ok(())
}
