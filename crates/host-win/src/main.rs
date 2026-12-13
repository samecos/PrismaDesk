//! PrismaDesk Windows Host CLI & Session 0 Service entry point.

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

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliQuality {
    /// True bit-exact NVENC Hardware Lossless (constQP=0, YUV 4:4:4) for LAN
    Lossless,
    /// Ultra-low-latency YUV 4:4:4 (Blackwell RTX 5070 Ti AV1 4:4:4 / HEVC 4:4:4 / Dual-NV12)
    #[value(name = "444")]
    Visual444,
    /// Bandwidth-adaptive WAN mode
    Adaptive,
}

impl From<CliQuality> for EncodeQualityMode {
    fn from(q: CliQuality) -> Self {
        match q {
            CliQuality::Lossless => EncodeQualityMode::HardwareLossless,
            CliQuality::Visual444 => EncodeQualityMode::VisualLossless444,
            CliQuality::Adaptive => EncodeQualityMode::AdaptiveWan,
        }
    }
}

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

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args = CliArgs::parse();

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

    info!(
        device_id = %config.device_id,
        server = %config.server_addr,
        quality = ?config.default_quality,
        fps = config.target_fps,
        service_mode = config.service_mode,
        "starting prismadesk-host"
    );

    let runtime = HostRuntime::new(config);
    runtime.run().await.context("prismadesk-host runtime exited")?;
    Ok(())
}
