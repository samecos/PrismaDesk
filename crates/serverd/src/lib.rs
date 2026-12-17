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
//! testing possible without any external process orchestration. [`ServerDaemon::shutdown`] flips
//! a shared watch channel and awaits every task.
//!
//! # Trust model and invariants
//!
//! * The server never holds media session keys: payloads carried by the relay are end-to-end
//!   encrypted with the `WireHeader` as AEAD associated data, and the relay forwards them
//!   byte-for-byte without decryption.
//! * Registration is gated by the optional cluster key (`ServerConfig::cluster_key`): when set,
//!   `Register` must present it and cleartext signaling frames are rejected.
//! * A device identity key (`public_key_x25519`) may not be replaced by a different key while the
//!   device is still online, nor while an unexpired in-memory offline record pins the device ID
//!   to its last registered key (default 30 days, bounded to 4096 records; there is no on-disk
//!   device database, so restarting the daemon clears pins).
//! * Signaling connections have OS TCP keepalive plus a per-frame idle read timeout; peers
//!   demoted by heartbeat pruning or replaced by a re-registration are signalled to close so
//!   half-open sockets do not leak tasks and file descriptors.
//! * Each relay allocation admits at most two logical devices, keyed by `device_id`, and is
//!   freed by the TTL reaper or lazily on access after expiry. Rebinding the same `device_id`
//!   updates its slot in place. Relay forwarded totals are cumulative for the daemon lifetime.
//! * Platform support: pure Tokio/networking code; no platform-specific branches. Default ports
//!   come from `prismadesk_proto` (signaling TCP `21116`, STUN UDP `21117`/`21118`, relay UDP
//!   `21119`; the optional TCP fallback defaults to disabled and is typically deployed on `:443`).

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

/// UDP/TCP zero-decryption relay, relay session allocation and ticket bindings.
pub mod relay;
/// TCP signaling coordinator: device registry, hole-punch coordination and wake orchestration.
pub mod signaling;
/// Dual-port UDP STUN responder for reflexive address and NAT type discovery.
pub mod stun;

pub use relay::{
    BindOutcome, RelayError, RelayManager, RelayOutbound, RelayPeer, RelaySession, RelaySource,
};
pub use signaling::{
    DEFAULT_SIGNALING_IDLE_TIMEOUT, OFFLINE_RECORD_TTL, OFFLINE_TABLE_CAPACITY, OfflineRecord,
    PeerRegistry, PeerSnapshot, PendingWake, RegisteredPeer, SignalingError, is_public_unicast_ip,
    requires_relay_standby,
};

/// Runtime configuration for a [`ServerDaemon`].
///
/// All bind addresses accept port `0` to request an OS-assigned ephemeral port; the resolved
/// addresses are exposed through the accessors on [`ServerDaemon`].
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// TCP rendezvous / signaling bind address (default `0.0.0.0:21116`).
    pub signaling_bind: SocketAddr,
    /// Primary STUN UDP bind address (default `0.0.0.0:21117`).
    pub stun_primary_bind: SocketAddr,
    /// Secondary STUN UDP bind address (default `0.0.0.0:21118`).
    ///
    /// Probing both STUN ports lets clients measure the symmetric-NAT port stride.
    pub stun_secondary_bind: SocketAddr,
    /// UDP relay bind address (default `0.0.0.0:21119`).
    pub relay_udp_bind: SocketAddr,
    /// Optional TCP disguised fallback relay bind address (e.g. `0.0.0.0:443` or `0.0.0.0:8443`).
    ///
    /// `None` (the default) disables the TCP fallback listener; the framing is plain length
    /// prefixed TCP and relies on the end-to-end media encryption for confidentiality.
    pub relay_tcp_bind: Option<SocketAddr>,
    /// Public IP advertised inside [`prismadesk_proto::RelayAllocation`] tickets. When `None`,
    /// the locally bound address is advertised (correct for LAN / integration tests).
    ///
    /// Only the IP is replaced; the port always matches the bound listener port. This matters
    /// when the server is behind NAT or Docker port publishing.
    pub public_relay_ip: Option<IpAddr>,
    /// Optional deployment access key required on `SignalingMessage::Register`.
    ///
    /// When set, signaling frames are also encrypted with a key derived from this key and
    /// cleartext frames are rejected. When `None`, registration is open and signaling is
    /// cleartext.
    pub cluster_key: Option<String>,
    /// Lifetime of a relay allocation before the reaper frees it.
    ///
    /// The expiry is refreshed on every successful bind and forwarded datagram, so an active
    /// session stays alive past its initial TTL.
    pub relay_session_ttl: Duration,
    /// Interval of the relay allocation reaper.
    pub relay_reap_interval: Duration,
    /// Peers that stop sending `Heartbeat` for this long are demoted to the offline table.
    pub heartbeat_timeout: Duration,
    /// Interval of the heartbeat staleness reaper.
    pub heartbeat_reap_interval: Duration,
    /// Per-frame read idle timeout for signaling connections (default 90 s).
    ///
    /// Clients heartbeat every 15–20 s; a silent connection is closed after this long so a
    /// powered-off or network-dropped peer cannot leak a task and socket FD forever.
    pub signaling_idle_timeout: Duration,
    /// In-memory retention for offline device metadata and pinned identity keys (default 30 days).
    ///
    /// `serverd` has no persistent device database: each offline record, including the pinned
    /// X25519 public key used to reject device-ID takeover, lives only in memory for this TTL.
    pub offline_record_ttl: Duration,
    /// Maximum number of device identities (online registrations plus offline pinned records)
    /// kept in memory (default 4096; 0 disables offline retention and identity-key pinning).
    ///
    /// Expired offline records are pruned first; when still full, registration of a new unknown
    /// device ID is rejected fail-closed instead of evicting unexpired identity pins.
    pub offline_table_capacity: usize,
}

impl Default for ServerConfig {
    /// Production defaults: all listeners on `0.0.0.0` at their well-known ports, TCP fallback
    /// disabled, relay public address defaulting to the bound address, registration open, 120 s
    /// relay TTL with a 5 s reaper, a 90 s heartbeat timeout with a 15 s reaper, a 90 s
    /// signaling idle read timeout, and 30-day offline retention capped at 4096 records.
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
            signaling_idle_timeout: signaling::DEFAULT_SIGNALING_IDLE_TIMEOUT,
            offline_record_ttl: signaling::OFFLINE_RECORD_TTL,
            offline_table_capacity: signaling::OFFLINE_TABLE_CAPACITY,
        }
    }
}

impl ServerConfig {
    /// Configuration that binds every listener to `127.0.0.1:0` (OS-assigned ephemeral ports).
    ///
    /// Also enables the TCP fallback listener on loopback and uses shorter timers (60 s relay
    /// TTL, 200 ms relay reaper, 30 s heartbeat timeout, 500 ms heartbeat reaper) so integration
    /// tests run quickly without affecting external interfaces. Signaling idle timeout and
    /// offline retention/capacity keep their production defaults unless a test overrides them.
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
            signaling_idle_timeout: signaling::DEFAULT_SIGNALING_IDLE_TIMEOUT,
            offline_record_ttl: signaling::OFFLINE_RECORD_TTL,
            offline_table_capacity: signaling::OFFLINE_TABLE_CAPACITY,
        }
    }
}

/// Handle to a fully running in-process signaling / STUN / relay server.
///
/// The handle owns the shared [`PeerRegistry`] and [`RelayManager`] plus the handles of every
/// background task, so dropping it without calling [`ServerDaemon::shutdown`] leaves the tasks
/// running until the Tokio runtime is shut down.
pub struct ServerDaemon {
    config: ServerConfig,
    // Resolved local addresses, after binding any port-0 requests.
    signaling_addr: SocketAddr,
    stun_primary_addr: SocketAddr,
    stun_secondary_addr: SocketAddr,
    relay_udp_addr: SocketAddr,
    relay_tcp_addr: Option<SocketAddr>,
    registry: Arc<PeerRegistry>,
    relay: Arc<RelayManager>,
    started_at: std::time::Instant,
    // Flip to `true` to ask every background task to exit.
    shutdown_tx: watch::Sender<bool>,
    // Taken once by `shutdown`; guarded by a `parking_lot` mutex so the async method never holds
    // a guard across an await point.
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

/// Machine-readable snapshot of a running daemon (written to `--status-file` for Docker
/// healthchecks / external monitoring).
///
/// Non-secret runtime statistics only; no key material, cluster keys or peer addresses of
/// individual devices are included.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ServerStatus {
    /// Local TCP signaling address in `ip:port` form.
    pub signaling_addr: String,
    /// Local primary STUN UDP address in `ip:port` form.
    pub stun_primary_addr: String,
    /// Local secondary STUN UDP address in `ip:port` form.
    pub stun_secondary_addr: String,
    /// Local UDP relay address in `ip:port` form.
    pub relay_udp_addr: String,
    /// Local TCP fallback relay address, or `None` when the fallback is disabled.
    pub relay_tcp_addr: Option<String>,
    /// UDP relay address advertised inside tickets (differs from `relay_udp_addr` when a public
    /// IP is configured).
    pub advertised_relay_udp_addr: String,
    /// Number of currently online registered devices.
    pub online_devices: usize,
    /// Device IDs of online `LanWakeBuddy` helpers, sorted lexicographically.
    pub online_wake_buddies: Vec<String>,
    /// Number of live relay allocations.
    pub relay_sessions: usize,
    /// Cumulative datagrams forwarded across all relay allocations since daemon start.
    ///
    /// Totals live on the relay manager and only increase; reaping an expired allocation does
    /// not decrease them.
    pub relay_packets_forwarded: u64,
    /// Cumulative bytes forwarded across all relay allocations since daemon start.
    ///
    /// Like `relay_packets_forwarded`, this never decreases when allocations expire.
    pub relay_bytes_forwarded: u64,
    /// Number of cold-boot wake requests still awaiting completion.
    pub pending_wakes: usize,
    /// Whole seconds elapsed since the daemon finished starting.
    pub uptime_secs: u64,
}

impl ServerDaemon {
    /// Binds all listeners and spawns every background task. Returns once every socket is live.
    ///
    /// The STUN sockets are bound asynchronously; the relay UDP socket and the TCP listeners
    /// (signaling and optional TCP fallback) are bound with `SO_REUSEADDR` and non-blocking
    /// sockets. The order is STUN primary/secondary, relay UDP, optional relay TCP, signaling.
    ///
    /// # Errors
    ///
    /// Returns an error if any socket or listener fails to bind, or if a bound socket's local
    /// address cannot be read. Partially created sockets are dropped on failure.
    pub async fn start(config: ServerConfig) -> Result<Arc<Self>> {
        // One watch channel fans shutdown out to all background tasks.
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

        // Advertised relay addresses keep the bound ports and only swap in the configured public
        // IP, so ephemeral-port tests and NAT/Docker deployments both get routable tickets.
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
        let registry = Arc::new(PeerRegistry::with_policy(
            config.cluster_key.clone(),
            config.signaling_idle_timeout,
            config.offline_record_ttl,
            config.offline_table_capacity,
        ));

        // Every task receives its own shutdown receiver; `shutdown` awaits all of them in
        // `self.tasks`.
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
    ///
    /// Bind addresses may still contain port `0` if the caller requested ephemeral ports; use
    /// the resolved address accessors for the actual ports.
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

    /// Address advertised to clients inside relay tickets for the UDP relay.
    pub fn relay_public_udp_addr(&self) -> SocketAddr {
        self.relay.public_udp_addr()
    }

    /// TLS/TCP fallback address advertised to clients inside relay tickets.
    pub fn relay_public_tcp_addr(&self) -> Option<SocketAddr> {
        self.relay.public_tcp_addr()
    }

    /// Live device registry (online peers, offline metadata with identity-key pins, pending
    /// wake requests).
    ///
    /// Shared with every signaling connection task.
    pub fn registry(&self) -> &Arc<PeerRegistry> {
        &self.registry
    }

    /// Live relay session manager.
    ///
    /// Shared with the relay loops, the signaling server (which allocates tickets) and the
    /// allocation reaper.
    pub fn relay(&self) -> &Arc<RelayManager> {
        &self.relay
    }

    /// Signals every background task to stop and awaits their completion.
    ///
    /// Takes the task handles out of `self.tasks`, so calling `shutdown` a second time is a
    /// no-op and returns immediately. Abnormal task termination (panic or cancellation) is logged
    /// at debug level and does not fail shutdown.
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
    ///
    /// Relay packet/byte totals are cumulative daemon-lifetime counters and do not decrease when
    /// allocations expire and are reaped. Counters are read with relaxed atomic ordering and
    /// represent a best-effort snapshot.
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
    ///
    /// # Panics
    ///
    /// Panics only if `ServerStatus` serialization fails, which cannot happen for its plain
    /// string/integer fields.
    pub fn status_json(&self) -> String {
        serde_json::to_string_pretty(&self.status()).expect("ServerStatus is always serializable")
    }

    /// Periodically writes [`ServerDaemon::status_json`] to `path` (atomic replace).
    ///
    /// Spawns a detached task that ticks immediately and then every `interval` (clamped to at
    /// least one second). To avoid partial reads by healthchecks, the JSON is first written to a
    /// sibling `*.json.tmp` path and then renamed over `path`. Write or rename failures are
    /// logged and retried on the next tick; there is no shutdown hook, so the task ends with the
    /// runtime.
    ///
    /// Returns the spawned task's join handle for callers that want to observe it.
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
                // `with_extension` replaces the final extension, so `status.json` becomes
                // `status.json.tmp` in the same directory (same filesystem for atomic rename).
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
    ///
    /// On signal, logs a notice, calls [`ServerDaemon::shutdown`] and returns.
    ///
    /// # Errors
    ///
    /// Returns an error if the platform Ctrl+C handler cannot be installed.
    pub async fn run_until_ctrl_c(self: &Arc<Self>) -> Result<()> {
        tokio::signal::ctrl_c()
            .await
            .context("install Ctrl+C handler")?;
        warn!("shutdown signal received; stopping prismadesk-serverd");
        self.shutdown().await;
        Ok(())
    }
}

/// Binds a TCP listener with `SO_REUSEADDR` so a restart can rebind a port still held by
/// sockets in `TIME_WAIT` (important for unattended VPS deployments).
///
/// Delegates to [`relay::bind_reuse_tcp_listener`]; the non-blocking listener uses a backlog of
/// 1024 and is ready for the Tokio runtime.
///
/// # Errors
///
/// Returns the underlying socket error if creation, option setting, bind or listen fails.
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
        assert_ne!(
            daemon.stun_primary_addr().port(),
            daemon.stun_secondary_addr().port()
        );
        assert_ne!(daemon.relay_udp_addr().port(), 0);
        assert!(daemon.relay_tcp_addr().is_some());
        assert_eq!(daemon.relay_public_udp_addr(), daemon.relay_udp_addr());
        daemon.shutdown().await;
    }
}
