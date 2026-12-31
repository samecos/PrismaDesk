//! `prismadesk-serverd` — self-hosted PrismaDesk rendezvous server (no Tailscale required).
//!
//! Single binary that runs the signaling coordinator (TCP `:21116`), dual-port STUN responder
//! (UDP `:21117` / `:21118`), UDP relay (UDP `:21119`) and, when configured, the TCP fallback
//! relay (typically `:443`). The server only helps peers discover addresses and relays
//! end-to-end-encrypted datagrams; it never holds session keys or sees plaintext media.
//!
//! Every flag also accepts an environment-variable fallback (mostly `PRISMA_*`, with `--log`
//! reading `RUST_LOG`). Example deployment:
//!
//! ```text
//! prismadesk-serverd \
//!   --signaling-bind 0.0.0.0:21116 \
//!   --stun-primary-bind 0.0.0.0:21117 \
//!   --stun-secondary-bind 0.0.0.0:21118 \
//!   --relay-udp-bind 0.0.0.0:21119 \
//!   --relay-tcp-bind 0.0.0.0:8443 \
//!   --public-relay-ip 203.0.113.10 \
//!   --cluster-key <deployment-access-key>
//! ```
//!
//! When `--cluster-key` is set, clients must present it on `Register` and signaling frames are
//! carried ChaCha20-Poly1305 encrypted with a key derived from it.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tracing::info;
use tracing_subscriber::EnvFilter;

use prismadesk_serverd::signaling::request_pin_release;
use prismadesk_serverd::{ServerConfig, ServerDaemon};

#[derive(Debug, Subcommand)]
enum Command {
    /// Release a device pin on a running local server using PRISMA_CLUSTER_KEY.
    /// Verify ownership and stop old instances first; restart the intended device immediately.
    ReleasePin {
        /// Exact registered device ID (including the -wake suffix for a wake controller).
        #[arg(long)]
        device_id: String,
        /// Loopback signaling address of the running server.
        #[arg(long, default_value = "127.0.0.1:21116")]
        server: SocketAddr,
    },
}

/// Command-line arguments parsed by `clap` (with environment-variable fallbacks).
#[derive(Debug, Parser)]
#[command(
    name = "prismadesk-serverd",
    version,
    about = "Self-hosted PrismaDesk Signaling + Dual-Port STUN + UDP/TCP-443 Relay server"
)]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,

    /// TCP rendezvous / signaling bind address.
    #[arg(
        long,
        env = "PRISMA_SIGNALING_BIND",
        default_value = "0.0.0.0:21116",
        value_name = "ADDR"
    )]
    signaling_bind: SocketAddr,

    /// Primary STUN UDP bind address.
    #[arg(
        long,
        env = "PRISMA_STUN_PRIMARY_BIND",
        default_value = "0.0.0.0:21117",
        value_name = "ADDR"
    )]
    stun_primary_bind: SocketAddr,

    /// Secondary STUN UDP bind address (enables symmetric-NAT stride detection).
    #[arg(
        long,
        env = "PRISMA_STUN_SECONDARY_BIND",
        default_value = "0.0.0.0:21118",
        value_name = "ADDR"
    )]
    stun_secondary_bind: SocketAddr,

    /// High-throughput UDP relay bind address.
    #[arg(
        long,
        env = "PRISMA_RELAY_UDP_BIND",
        default_value = "0.0.0.0:21119",
        value_name = "ADDR"
    )]
    relay_udp_bind: SocketAddr,

    /// Optional TCP disguised fallback relay bind address (use `:443` or `:8443` behind a
    /// port-mapping). Omit to disable the TCP fallback.
    #[arg(long, env = "PRISMA_RELAY_TCP_BIND", value_name = "ADDR")]
    relay_tcp_bind: Option<SocketAddr>,

    /// Public IP advertised inside relay tickets (defaults to the locally bound address).
    #[arg(long, env = "PRISMA_PUBLIC_IP", value_name = "IP")]
    public_relay_ip: Option<IpAddr>,

    /// Optional deployment access key required on every `Register`.
    #[arg(
        long,
        env = "PRISMA_CLUSTER_KEY",
        value_name = "KEY",
        hide_env_values = true
    )]
    cluster_key: Option<String>,

    /// Relay allocation lifetime in seconds.
    #[arg(long, env = "PRISMA_RELAY_TTL_SECS", default_value_t = 120)]
    relay_ttl_secs: u64,

    /// Peers without a heartbeat for this many seconds are demoted to offline.
    #[arg(long, env = "PRISMA_HEARTBEAT_TIMEOUT_SECS", default_value_t = 90)]
    heartbeat_timeout_secs: u64,

    /// `tracing` filter directive (e.g. `info`, `prismadesk_serverd=debug`).
    #[arg(long, env = "RUST_LOG", default_value = "info")]
    log: String,

    /// Optional path for a periodically refreshed JSON status snapshot (Docker healthcheck /
    /// external monitoring).
    #[arg(long, env = "PRISMA_STATUS_FILE", value_name = "PATH")]
    status_file: Option<std::path::PathBuf>,

    /// Status file refresh interval in seconds.
    #[arg(long, env = "PRISMA_STATUS_INTERVAL_SECS", default_value_t = 10)]
    status_interval_secs: u64,

    /// Idle read timeout for signaling connections in seconds.
    #[arg(long, env = "PRISMA_SIGNALING_IDLE_TIMEOUT_SECS", default_value_t = 90)]
    signaling_idle_timeout_secs: u64,

    /// In-memory offline record and identity-key pin TTL in seconds (default 30 days).
    #[arg(long, env = "PRISMA_OFFLINE_TTL_SECS", default_value_t = 2_592_000)]
    offline_ttl_secs: u64,

    /// Maximum number of device identities (online + offline pinned) kept in memory (0 disables pinning).
    #[arg(long, env = "PRISMA_OFFLINE_CAPACITY", default_value_t = 4096)]
    offline_capacity: usize,
}

/// Rejects empty or whitespace-only `cluster_key` values while preserving non-blank key bytes verbatim.
///
/// An empty `PRISMA_CLUSTER_KEY=""` would otherwise enable cleartext rejection while framing treats
/// the empty PSK as unset, leaving the server in a half-keyed state that accepts no clients.
fn validate_cluster_key(key: Option<String>) -> Result<Option<String>> {
    if let Some(ref value) = key
        && value.trim().is_empty()
    {
        anyhow::bail!(
            "PRISMA_CLUSTER_KEY / --cluster-key must not be empty or whitespace-only; set a strong key (e.g. openssl rand -hex 32) or leave PRISMA_CLUSTER_KEY unset explicitly"
        );
    }
    Ok(key)
}

/// Entry point: parses arguments, initializes logging, starts the daemon and waits for Ctrl+C.
///
/// The `--status-file` writer, when requested, runs in a detached background task owned by the
/// Tokio runtime rather than by [`ServerDaemon::shutdown`], so it also stops when the process
/// exits.
///
/// # Errors
///
/// Returns an error when any listener cannot be bound or the Ctrl+C handler cannot be installed.
#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    if let Some(Command::ReleasePin { server, device_id }) = args.command {
        let key = args
            .cluster_key
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .context("release-pin requires PRISMA_CLUSTER_KEY for the running server")?;
        let released = request_pin_release(server, &device_id, key)
            .await
            .context("pin release not confirmed; check server version, cluster key and audit log before retrying")?;
        if released {
            println!("Released pin for {device_id:?}. Restart only the intended device now.");
        } else {
            println!("No binding or pin found for {device_id:?}.");
        }
        return Ok(());
    }

    // Prefer a valid `RUST_LOG` environment filter when present; otherwise fall back to the
    // already-resolved `--log` value.
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(args.log.clone())),
        )
        .with_target(false)
        .init();

    let cluster_key = validate_cluster_key(args.cluster_key)?;
    if cluster_key.is_none() {
        tracing::warn!(
            "OPEN CLUSTER WARNING: serverd is running as an OPEN cluster with no PRISMA_CLUSTER_KEY.\n\
             Anyone able to reach TCP 21116 can register devices, use signaling/relay bandwidth, and signaling frames are NOT encrypted.\n\
             Strongly recommended on any public host: set PRISMA_CLUSTER_KEY (generate one with `openssl rand -hex 32`)."
        );
    }

    // Clamp the externally supplied timers to avoid zero-second TTL/timeout values; the reap
    // intervals are fixed at 5 s (relay allocations) and 15 s (heartbeats). Offline capacity 0
    // deliberately disables offline retention / identity-key pinning.
    let config = ServerConfig {
        signaling_bind: args.signaling_bind,
        stun_primary_bind: args.stun_primary_bind,
        stun_secondary_bind: args.stun_secondary_bind,
        relay_udp_bind: args.relay_udp_bind,
        relay_tcp_bind: args.relay_tcp_bind,
        public_relay_ip: args.public_relay_ip,
        cluster_key,
        relay_session_ttl: Duration::from_secs(args.relay_ttl_secs.max(5)),
        relay_reap_interval: Duration::from_secs(5),
        heartbeat_timeout: Duration::from_secs(args.heartbeat_timeout_secs.max(5)),
        heartbeat_reap_interval: Duration::from_secs(15),
        signaling_idle_timeout: Duration::from_secs(args.signaling_idle_timeout_secs.max(5)),
        offline_record_ttl: Duration::from_secs(args.offline_ttl_secs.max(1)),
        offline_table_capacity: args.offline_capacity,
    };

    let daemon = ServerDaemon::start(config)
        .await
        .context("failed to start prismadesk-serverd")?;

    info!(
        signaling = %daemon.signaling_addr(),
        stun_primary = %daemon.stun_primary_addr(),
        stun_secondary = %daemon.stun_secondary_addr(),
        relay_udp = %daemon.relay_udp_addr(),
        relay_tcp = ?daemon.relay_tcp_addr(),
        advertised_relay = %daemon.relay_public_udp_addr(),
        "prismadesk-serverd ready (Ctrl+C to stop)"
    );

    // The status writer task is detached from the daemon handle and lives until process exit.
    if let Some(path) = args.status_file {
        let interval = Duration::from_secs(args.status_interval_secs.max(1));
        daemon.spawn_status_file_writer(path.clone(), interval);
        info!(path = %path.display(), interval_secs = interval.as_secs(), "status file writer started");
    }

    daemon.run_until_ctrl_c().await
}

#[cfg(test)]
mod tests {
    use super::validate_cluster_key;

    #[test]
    fn cluster_key_none_is_allowed() {
        assert_eq!(validate_cluster_key(None).unwrap(), None);
    }

    #[test]
    fn cluster_key_non_blank_is_preserved_byte_exact() {
        assert_eq!(
            validate_cluster_key(Some("abc123".to_string())).unwrap(),
            Some("abc123".to_string())
        );
        assert_eq!(
            validate_cluster_key(Some(" k ey ".to_string())).unwrap(),
            Some(" k ey ".to_string())
        );
    }

    #[test]
    fn cluster_key_empty_or_whitespace_only_is_rejected() {
        for key in ["", "   ", "\t\n"] {
            assert!(
                validate_cluster_key(Some(key.to_string())).is_err(),
                "blank cluster key {key:?} must be rejected"
            );
        }
    }
}
