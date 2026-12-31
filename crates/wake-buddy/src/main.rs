//! `prismadesk-wake-buddy` CLI.
//!
//! ```text
//! # Persistent LAN daemon (OpenWrt / NAS / Raspberry Pi)
//! prismadesk-wake-buddy daemon --server vps.example.com:21116 --device-id openwrt-buddy
//!
//! # One-shot Wake-on-LAN
//! prismadesk-wake-buddy wol --mac AA:BB:CC:DD:EE:FF --target 255.255.255.255:9
//!
//! # One-shot smart-plug power on (optionally power-cycling a frozen host)
//! prismadesk-wake-buddy webhook --provider home-assistant \
//!     --url http://homeassistant.local:8123 --entity switch.pc --bearer TOKEN --power-cycle
//! ```
//!
//! The daemon runs on a single-threaded tokio runtime and stops on Ctrl+C. The heartbeat,
//! boot-probe timeout and webhook timeout are clamped to at least one second; the
//! power-cycle delay is used as given. An error from any subcommand makes the process exit
//! with a non-zero status.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use tracing::info;
use tracing_subscriber::EnvFilter;

use prismadesk_net::{format_mac_address, parse_mac_address, send_wol_magic_packet};
use prismadesk_proto::WebhookProvider;
use prismadesk_wake_buddy::{
    BuddyConfig, WakeBuddy, execute_smart_plug_webhook_with_timeout, protocol_selftest,
    send_wol_magic_packet_from,
};

/// Command-line options for `prismadesk-wake-buddy`.
#[derive(Debug, Parser)]
#[command(
    name = "prismadesk-wake-buddy",
    version,
    about = "Ultra-lightweight LAN Wake-on-LAN + Smart-Plug webhook daemon for PrismaDesk"
)]
struct Cli {
    /// `tracing` filter directive.
    #[arg(long, global = true, env = "RUST_LOG", default_value = "info")]
    log: String,

    /// Subcommand to run.
    #[command(subcommand)]
    command: Command,
}

/// Subcommands exposed by the CLI.
#[derive(Debug, Subcommand)]
enum Command {
    /// Persistent daemon connected to `prismadesk-serverd`.
    ///
    /// Connects to `--server` and registers under `--device-id` (referenced as
    /// `buddy_device_id` in a controller's `LanWakeBuddy` wake plan). Pass the cluster key
    /// with `--cluster-key` or `PRISMA_CLUSTER_KEY`; rotate an existing identity with
    /// `--rotate-identity` and `prismadesk-serverd release-pin --device-id <id>`.
    Daemon {
        /// `host:port` of the serverd signaling endpoint (`PRISMA_SERVER`).
        #[arg(long, env = "PRISMA_SERVER", default_value = "127.0.0.1:21116")]
        server: String,

        /// Stable device id (`PRISMA_BUDDY_ID`) registered on serverd; target of `buddy_device_id`.
        #[arg(long, env = "PRISMA_BUDDY_ID", default_value = "wake-buddy")]
        device_id: String,

        /// Human-readable name shown in the client UI.
        #[arg(
            long,
            env = "PRISMA_BUDDY_NAME",
            default_value = "PrismaDesk Wake-Buddy"
        )]
        device_name: String,

        /// Directory holding the protected persistent wake-buddy identity file (defaults to
        /// PRISMADESK_IDENTITY_DIR or the per-user PrismaDesk identity directory).
        #[arg(long, env = "PRISMADESK_IDENTITY_DIR")]
        identity_dir: Option<PathBuf>,

        /// Confirm wake-buddy identity rotation and exit without registering. For a first upgrade,
        /// release the old pin on serverd instead of rotating an already-created identity.
        #[arg(long, default_value_t = false)]
        rotate_identity: bool,

        /// Cluster access key enforced by serverd.
        #[arg(long, env = "PRISMA_CLUSTER_KEY", hide_env_values = true)]
        cluster_key: Option<String>,

        /// Heartbeat interval in seconds.
        #[arg(long, env = "PRISMA_HEARTBEAT_SECS", default_value_t = 20)]
        heartbeat_secs: u64,

        /// Optional `ip:port` of the Windows Host to TCP-probe after sending the Magic Packet.
        #[arg(long, env = "PRISMA_PROBE_TARGET", value_name = "ADDR")]
        probe_target: Option<SocketAddr>,

        /// Boot-probe timeout in seconds.
        #[arg(long, env = "PRISMA_PROBE_TIMEOUT_SECS", default_value_t = 45)]
        probe_timeout_secs: u64,

        /// Fixed UDP source port for the Magic Packet (e.g. 9 for strict routers).
        #[arg(long, env = "PRISMA_WOL_SOURCE_PORT")]
        wol_source_port: Option<u16>,

        /// Smart-plug power-cycle delay in seconds.
        #[arg(long, env = "PRISMA_POWER_CYCLE_DELAY_SECS", default_value_t = 5)]
        power_cycle_delay_secs: u64,
    },

    /// One-shot Wake-on-LAN Magic Packet.
    Wol {
        /// Target MAC address (`AA:BB:CC:DD:EE:FF` or `AA-BB-CC-DD-EE-FF`).
        #[arg(long)]
        mac: String,

        /// Target `ip:port` (use `255.255.255.255:9` for a LAN broadcast).
        #[arg(long, default_value = "255.255.255.255:9")]
        target: SocketAddr,

        /// Optional fixed UDP source port.
        #[arg(long)]
        source_port: Option<u16>,
    },

    /// One-shot smart-plug / HomeAssistant / MQTT-bridge power-on.
    Webhook {
        /// Webhook provider.
        #[arg(long, value_enum)]
        provider: ProviderArg,

        /// Base endpoint URL (plain `http://` only).
        #[arg(long)]
        url: String,

        /// Entity id (HomeAssistant), topic (MQTT bridge) or generic entity id.
        #[arg(long)]
        entity: String,

        /// Optional bearer token.
        #[arg(long)]
        bearer: Option<String>,

        /// Power-cycle (off -> delay -> on) to recover a frozen host.
        #[arg(long)]
        power_cycle: bool,

        /// Delay between off and on during a power cycle.
        #[arg(long, default_value_t = 5)]
        cycle_delay_secs: u64,

        /// Per-request HTTP timeout in seconds.
        #[arg(long, default_value_t = 8)]
        timeout_secs: u64,
    },

    /// Verifies the linked protocol version round-trips correctly.
    Selftest,
}

/// CLI spelling of the smart-plug providers understood by [`WebhookProvider`].
#[derive(Debug, Clone, Copy, ValueEnum)]
enum ProviderArg {
    /// HomeAssistant REST API (`/api/services/switch/...`).
    HomeAssistant,
    /// MQTT broker HTTP bridge.
    MqttBridge,
    /// Generic JSON POST endpoint.
    Generic,
}

impl From<ProviderArg> for WebhookProvider {
    fn from(value: ProviderArg) -> Self {
        // Map each CLI variant onto its `prismadesk-proto` counterpart.
        match value {
            ProviderArg::HomeAssistant => WebhookProvider::HomeAssistantRest,
            ProviderArg::MqttBridge => WebhookProvider::MqttBrokerHttpBridge,
            ProviderArg::Generic => WebhookProvider::GenericJsonPost,
        }
    }
}

/// Parses the CLI, initializes tracing and runs the selected subcommand.
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    tracing_subscriber::fmt()
        .with_env_filter(
            // `RUST_LOG` takes precedence; otherwise use `--log` (default `info`).
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(cli.log.clone())),
        )
        .with_target(false)
        .init();

    match cli.command {
        Command::Daemon {
            server,
            device_id,
            device_name,
            identity_dir,
            rotate_identity,
            cluster_key,
            heartbeat_secs,
            probe_target,
            probe_timeout_secs,
            wol_source_port,
            power_cycle_delay_secs,
        } => {
            // Heartbeat and timeouts must be at least one second; the power-cycle delay is
            // left as given because zero is valid.
            let config = BuddyConfig {
                server_endpoint: server,
                device_id,
                device_name,
                cluster_key,
                heartbeat_interval: Duration::from_secs(heartbeat_secs.max(1)),
                probe_target,
                probe_timeout: Duration::from_secs(probe_timeout_secs.max(1)),
                wol_source_port,
                power_cycle_delay: Duration::from_secs(power_cycle_delay_secs),
                ..BuddyConfig::default()
            };

            if rotate_identity {
                WakeBuddy::rotate_persisted_identity(&config, identity_dir.as_deref())?;
                println!(
                    "Rotated the wake-buddy identity; no registration attempted.\n\
                     1. Verify device ownership and stop any old instances.\n\
                     2. On the server host with PRISMA_CLUSTER_KEY set, run:\n\
                        prismadesk-serverd release-pin --device-id {:?}\n\
                        For a custom signaling port add --server 127.0.0.1:PORT.\n\
                     3. After confirmation, restart this wake-buddy with the same device ID and identity directory, without --rotate-identity.",
                    config.device_id
                );
                return Ok(());
            }
            let buddy = WakeBuddy::try_new_with_identity_dir(config, identity_dir.as_deref())?;
            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
            // Forward Ctrl+C to the daemon loop through the watch channel.
            tokio::spawn(async move {
                if tokio::signal::ctrl_c().await.is_ok() {
                    let _ = shutdown_tx.send(true);
                }
            });

            info!(device_id = buddy.device_id(), "starting wake-buddy daemon");
            buddy.run(shutdown_rx).await
        }

        Command::Wol {
            mac,
            target,
            source_port,
        } => {
            let mac_bytes = parse_mac_address(&mac).context("parse --mac")?;
            let result = match source_port {
                Some(port) => send_wol_magic_packet_from(&mac_bytes, target, port).await,
                None => send_wol_magic_packet(&mac_bytes, target).await,
            };
            result.context("send Wake-on-LAN Magic Packet")?;
            info!(
                mac = %format_mac_address(&mac_bytes),
                %target,
                source_port = ?source_port,
                "102-byte Magic Packet sent (x3)"
            );
            Ok(())
        }

        Command::Webhook {
            provider,
            url,
            entity,
            bearer,
            power_cycle,
            cycle_delay_secs,
            timeout_secs,
        } => {
            let calls = execute_smart_plug_webhook_with_timeout(
                provider.into(),
                &url,
                bearer.as_deref(),
                &entity,
                power_cycle,
                Duration::from_secs(cycle_delay_secs),
                Duration::from_secs(timeout_secs.max(1)),
            )
            .await
            .context("execute smart-plug webhook")?;

            for call in &calls {
                info!(
                    method = call.method,
                    url = %call.url,
                    status = call.status,
                    body = %call.body,
                    "smart-plug webhook call"
                );
            }
            info!(
                calls = calls.len(),
                power_cycle, "smart-plug power-on sequence completed"
            );
            Ok(())
        }

        Command::Selftest => {
            protocol_selftest()?;
            info!("protocol self-test OK");
            Ok(())
        }
    }
}
