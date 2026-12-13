//! `prismadesk-serverd` — self-hosted, single-binary rendezvous infrastructure that replaces
//! Tailscale/DERP entirely for PrismaDesk:
//!
//! * [`stun`] — Dual-port UDP STUN responder (`:21117` / `:21118`) for NAT type & symmetric
//!   port-stride analysis.
//! * [`signaling`] — TCP rendezvous coordinator (`:21116`) that synchronizes simultaneous UDP
//!   hole punching between a Controller Client and a Windows Host, dispatches cold-boot wake
//!   strategies, and tracks online `LanWakeBuddy` helpers.
//! * [`relay`] — High-throughput zero-decryption UDP relay (`:21119`) plus a TCP/443 disguised
//!   fallback relay for strict UDP-blocked networks.
//!
//! The daemon is fully in-process: [`ServerDaemon::start`] binds every listener (ephemeral ports
//! are supported via `127.0.0.1:0`) and spawns the background tasks, which makes integration
//! testing possible without any external process orchestration.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use parking_lot::Mutex;
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use prismadesk_proto::{
    DEFAULT_RELAY_UDP_PORT, DEFAULT_SIGNALING_PORT, DEFAULT_STUN_PRIMARY_PORT,
    DEFAULT_STUN_SECONDARY_PORT,
};

pub mod relay;
pub mod signaling;
pub mod stun;

pub use relay::{
    BindOutcome, RelayError, RelayManager, RelayOutbound, RelayPeer, RelaySession, RelaySource,
};
pub use signaling::{
    OfflineRecord, PeerRegistry, PeerSnapshot, PendingWake, RegisteredPeer, SignalingError,
    requires_relay_standby,
};

/// Runtime configuration for a [`ServerDaemon`].
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// TCP rendezvous / signaling bind address (default `0.0.0.0:21116`).
    pub signaling_bind: SocketAddr,
    /// Primary STUN UDP bind address (default `0.0.0.0:21117`).
    pub stun_primary_bind: SocketAddr,
    /// Secondary STUN UDP bind address (default `0.0.0.0:21118`).
    pub stun_secondary_bind: SocketAddr,
    /// UDP relay bind address (default `0.0.0.0:21119`).
    pub relay_udp_bind: SocketAddr,
    /// Optional TCP disguised fallback relay bind address (e.g. `0.0.0.0:443` or `0.0.0.0:8443`).
    pub relay_tcp_bind: Option<SocketAddr>,
    /// Public IP advertised inside [`prismadesk_proto::RelayAllocation`] tickets. When `None`,
    /// the locally bound address is advertised (correct for LAN / integration tests).
    pub public_relay_ip: Option<IpAddr>,
    /// Optional deployment access key required on `SignalingMessage::Register`.
    pub cluster_key: Option<String>,
    /// Lifetime of a relay allocation before the reaper frees it.
    pub relay_session_ttl: Duration,
    /// Interval of the relay allocation reaper.
    pub relay_reap_interval: Duration,
    /// Peers that stop sending `Heartbeat` for this long are demoted to the offline table.
    pub heartbeat_timeout: Duration,
    /// Interval of the heartbeat staleness reaper.
    pub heartbeat_reap_interval: Duration,
}

impl Default for ServerConfig {
    fn default() -> Self {
        let any = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        Self {
            signaling_bind: SocketAddr::new(any, DEFAULT_SIGNALING_PORT),
            stun_primary_bind: SocketAddr::new(any, DEFAULT_STUN_PRIMARY_PORT),
            stun_secondary_bind: SocketAddr::new(any, DEFAULT_STUN_SECONDARY_PORT),
            relay_udp_bind: SocketAddr::new(any, DEFAULT_RELAY_UDP_PORT),
            relay_tcp_bind: None,
            public_relay_ip: None,
            cluster_key: None,
            relay_session_ttl: Duration::from_secs(120),
            relay_reap_interval: Duration::from_secs(5),
            heartbeat_timeout: Duration::from_secs(90),
            heartbeat_reap_interval: Duration::from_secs(15),
        }
    }
}

impl ServerConfig {
    /// Configuration that binds every listener to `127.0.0.1:0` (OS-assigned ephemeral ports).
    /// Ideal for integration tests and for `prismadesk-serverd --selftest` smoke runs.
    pub fn loopback_ephemeral() -> Self {
        let lo = IpAddr::V4(Ipv4Addr::LOCALHOST);
        Self {
            signaling_bind: SocketAddr::new(lo, 0),
            stun_primary_bind: SocketAddr::new(lo, 0),
            stun_secondary_bind: SocketAddr::new(lo, 0),
            relay_udp_bind: SocketAddr::new(lo, 0),
            relay_tcp_bind: Some(SocketAddr::new(lo, 0)),
            public_relay_ip: None,
            cluster_key: None,
            relay_session_ttl: Duration::from_secs(60),
            relay_reap_interval: Duration::from_millis(200),
            heartbeat_timeout: Duration::from_secs(30),
            heartbeat_reap_interval: Duration::from_millis(500),
        }
    }
}

/// Handle to a fully running in-process signaling / STUN / relay server.
pub struct ServerDaemon {
    config: ServerConfig,
    signaling_addr: SocketAddr,
    stun_primary_addr: SocketAddr,
    stun_secondary_addr: SocketAddr,
    relay_udp_addr: SocketAddr,
    relay_tcp_addr: Option<SocketAddr>,
    registry: Arc<PeerRegistry>,
    relay: Arc<RelayManager>,
    started_at: std::time::Instant,
    shutdown_tx: watch::Sender<bool>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

/// Machine-readable snapshot of a running daemon (written to `--status-file` for Docker
/// healthchecks / external monitoring).
#[derive(Debug, Clone, serde::Serialize)]
pub struct ServerStatus {
    pub signaling_addr: String,
    pub stun_primary_addr: String,
    pub stun_secondary_addr: String,
    pub relay_udp_addr: String,
    pub relay_tcp_addr: Option<String>,
    pub advertised_relay_udp_addr: String,
    pub online_devices: usize,
    pub online_wake_buddies: Vec<String>,
    pub relay_sessions: usize,
    pub relay_packets_forwarded: u64,
    pub relay_bytes_forwarded: u64,
    pub pending_wakes: usize,
    pub uptime_secs: u64,
}

impl ServerDaemon {
    /// Binds all listeners and spawns every background task. Returns once every socket is live.
    pub async fn start(config: ServerConfig) -> Result<Arc<Self>> {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let stun_primary = UdpSocket::bind(config.stun_primary_bind)
            .await
            .with_context(|| format!("bind STUN primary {}", config.stun_primary_bind))?;
        let stun_secondary = UdpSocket::bind(config.stun_secondary_bind)
            .await
            .with_context(|| format!("bind STUN secondary {}", config.stun_secondary_bind))?;
        let stun_primary_addr = stun_primary.local_addr()?;
        let stun_secondary_addr = stun_secondary.local_addr()?;

        let relay_udp = relay::bind_high_throughput_udp(config.relay_udp_bind)
            .with_context(|| format!("bind UDP relay {}", config.relay_udp_bind))?;
        let relay_udp_addr = relay_udp.local_addr()?;

        let relay_tcp_listener = match config.relay_tcp_bind {
            Some(addr) => Some(
                relay::bind_reuse_tcp_listener(addr)
                    .with_context(|| format!("bind TCP relay {}", addr))?,
            ),
            None => None,
        };
        let relay_tcp_addr = match &relay_tcp_listener {
            Some(l) => Some(l.local_addr()?),
            None => None,
        };

        let signaling_listener = bind_reuse_tcp_listener(config.signaling_bind)
            .with_context(|| format!("bind signaling {}", config.signaling_bind))?;
        let signaling_addr = signaling_listener.local_addr()?;

        let public_ip = config.public_relay_ip;
        let relay_public_udp = match public_ip {
            Some(ip) => SocketAddr::new(ip, relay_udp_addr.port()),
            None => relay_udp_addr,
        };
        let relay_public_tcp = match (public_ip, relay_tcp_addr) {
            (Some(ip), Some(local)) => Some(SocketAddr::new(ip, local.port())),
            (None, Some(local)) => Some(local),
            _ => None,
        };

        let relay_manager = Arc::new(RelayManager::new(
            relay_udp,
            relay_public_udp,
            relay_public_tcp,
            config.relay_session_ttl,
        ));
        let registry = Arc::new(PeerRegistry::new(config.cluster_key.clone()));

        let mut tasks: Vec<JoinHandle<()>> = Vec::new();

        tasks.push(tokio::spawn(stun::run_stun_responder(
            stun_primary,
            stun_primary_addr.port(),
            shutdown_rx.clone(),
        )));
        tasks.push(tokio::spawn(stun::run_stun_responder(
            stun_secondary,
            stun_secondary_addr.port(),
            shutdown_rx.clone(),
        )));
        tasks.push(tokio::spawn(relay::run_udp_relay(
            Arc::clone(&relay_manager),
            shutdown_rx.clone(),
        )));
        if let Some(listener) = relay_tcp_listener {
            tasks.push(tokio::spawn(relay::run_tcp_relay(
                listener,
                Arc::clone(&relay_manager),
                shutdown_rx.clone(),
            )));
        }
        tasks.push(tokio::spawn(relay::run_reaper(
            Arc::clone(&relay_manager),
            config.relay_reap_interval,
            shutdown_rx.clone(),
        )));
        tasks.push(tokio::spawn(signaling::run_signaling_server(
            signaling_listener,
            Arc::clone(&registry),
            Arc::clone(&relay_manager),
            shutdown_rx.clone(),
        )));
        tasks.push(tokio::spawn(signaling::run_heartbeat_reaper(
            Arc::clone(&registry),
            config.heartbeat_timeout,
            config.heartbeat_reap_interval,
            shutdown_rx,
        )));

        info!(
            signaling = %signaling_addr,
            stun_primary = %stun_primary_addr,
            stun_secondary = %stun_secondary_addr,
            relay_udp = %relay_udp_addr,
            relay_tcp = ?relay_tcp_addr,
            public_relay_ip = ?public_ip,
            cluster_key_enforced = config.cluster_key.is_some(),
            "prismadesk-serverd listening"
        );

        Ok(Arc::new(Self {
            config,
            signaling_addr,
            stun_primary_addr,
            stun_secondary_addr,
            relay_udp_addr,
            relay_tcp_addr,
            registry,
            relay: relay_manager,
            started_at: std::time::Instant::now(),
            shutdown_tx,
            tasks: Mutex::new(tasks),
        }))
    }

    /// Configuration this daemon was started with.
    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    /// Local TCP signaling address.
    pub fn signaling_addr(&self) -> SocketAddr {
        self.signaling_addr
    }

    /// Local primary STUN UDP address.
    pub fn stun_primary_addr(&self) -> SocketAddr {
        self.stun_primary_addr
    }

    /// Local secondary STUN UDP address.
    pub fn stun_secondary_addr(&self) -> SocketAddr {
        self.stun_secondary_addr
    }

    /// Local UDP relay address.
    pub fn relay_udp_addr(&self) -> SocketAddr {
        self.relay_udp_addr
    }

    /// Local TCP disguised fallback relay address (`None` when disabled).
    pub fn relay_tcp_addr(&self) -> Option<SocketAddr> {
        self.relay_tcp_addr
    }

    /// Address advertised to clients inside relay tickets.
    pub fn relay_public_udp_addr(&self) -> SocketAddr {
        self.relay.public_udp_addr()
    }

    /// TLS/TCP fallback address advertised to clients inside relay tickets.
    pub fn relay_public_tcp_addr(&self) -> Option<SocketAddr> {
        self.relay.public_tcp_addr()
    }

    /// Live device registry (online peers, offline metadata, pending wake requests).
    pub fn registry(&self) -> &Arc<PeerRegistry> {
        &self.registry
    }

    /// Live relay session manager.
    pub fn relay(&self) -> &Arc<RelayManager> {
        &self.relay
    }

    /// Signals every background task to stop and awaits their completion.
    pub async fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        let handles: Vec<JoinHandle<()>> = std::mem::take(&mut *self.tasks.lock());
        for handle in handles {
            if let Err(err) = handle.await {
                debug!(error = %err, "serverd background task terminated abnormally");
            }
        }
    }

    /// Current runtime statistics.
    pub fn status(&self) -> ServerStatus {
        let (packets, bytes) = self.relay.total_forwarded();
        ServerStatus {
            signaling_addr: self.signaling_addr.to_string(),
            stun_primary_addr: self.stun_primary_addr.to_string(),
            stun_secondary_addr: self.stun_secondary_addr.to_string(),
            relay_udp_addr: self.relay_udp_addr.to_string(),
            relay_tcp_addr: self.relay_tcp_addr.map(|a| a.to_string()),
            advertised_relay_udp_addr: self.relay.public_udp_addr().to_string(),
            online_devices: self.registry.online_count(),
            online_wake_buddies: self.registry.online_wake_buddies(),
            relay_sessions: self.relay.session_count(),
            relay_packets_forwarded: packets,
            relay_bytes_forwarded: bytes,
            pending_wakes: self.registry.pending_wake_count(),
            uptime_secs: self.started_at.elapsed().as_secs(),
        }
    }

    /// Current runtime statistics serialized as pretty JSON.
    pub fn status_json(&self) -> String {
        serde_json::to_string_pretty(&self.status()).expect("ServerStatus is always serializable")
    }

    /// Periodically writes [`ServerDaemon::status_json`] to `path` (atomic replace).
    pub fn spawn_status_file_writer(
        self: &Arc<Self>,
        path: std::path::PathBuf,
        interval: Duration,
    ) -> JoinHandle<()> {
        let daemon = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval.max(Duration::from_secs(1)));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                let tmp = path.with_extension("json.tmp");
                let json = daemon.status_json();
                if tokio::fs::write(&tmp, json.as_bytes()).await.is_err() {
                    warn!(path = %tmp.display(), "failed to write status file");
                    continue;
                }
                if tokio::fs::rename(&tmp, &path).await.is_err() {
                    warn!(path = %path.display(), "failed to publish status file");
                }
            }
        })
    }

    /// Convenience helper used by `main.rs`: runs until `Ctrl+C` (SIGINT) is received.
    pub async fn run_until_ctrl_c(self: &Arc<Self>) -> Result<()> {
        tokio::signal::ctrl_c()
            .await
            .context("install Ctrl+C handler")?;
        warn!("shutdown signal received; stopping prismadesk-serverd");
        self.shutdown().await;
        Ok(())
    }
}

/// Binds a TCP listener with `SO_REUSEADDR` so restarts never hit `EADDRINUSE` from lingering
/// `TIME_WAIT` sockets (important for unattended VPS deployments).
pub fn bind_reuse_tcp_listener(addr: SocketAddr) -> std::io::Result<TcpListener> {
    relay::bind_reuse_tcp_listener(addr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn daemon_binds_ephemeral_ports_and_shuts_down() {
        let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
            .await
            .expect("start daemon");
        assert_ne!(daemon.signaling_addr().port(), 0);
        assert_ne!(daemon.stun_primary_addr().port(), 0);
        assert_ne!(daemon.stun_secondary_addr().port(), 0);
        assert_ne!(daemon.stun_primary_addr().port(), daemon.stun_secondary_addr().port());
        assert_ne!(daemon.relay_udp_addr().port(), 0);
        assert!(daemon.relay_tcp_addr().is_some());
        assert_eq!(daemon.relay_public_udp_addr(), daemon.relay_udp_addr());
        daemon.shutdown().await;
    }
}
