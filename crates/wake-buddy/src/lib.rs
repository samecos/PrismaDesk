//! `prismadesk-wake-buddy` — ultra-lightweight (<5 MB RSS) cold-boot wake orchestrator.
//!
//! Runs on an always-on LAN device (OpenWrt router, NAS, Raspberry Pi, home-server) and:
//!
//! 1. keeps a persistent signaling connection to `prismadesk-serverd` as
//!    [`DeviceRole::LanWakeBuddy`] (auto-reconnect + periodic heartbeat);
//! 2. executes [`SignalingMessage::BuddyExecuteWol`] by broadcasting a 102-byte IEEE 802.3 Magic
//!    Packet and [`SignalingMessage::BuddyExecuteWebhook`] by calling a smart-plug /
//!    HomeAssistant / MQTT-bridge / generic JSON webhook on the host's LAN, reporting
//!    [`WakeStage`] progress back to the requesting client;
//! 3. optionally probes the target host's TCP port to confirm it actually booted;
//! 4. exposes a dependency-free async HTTP/1.1 client ([`webhook`]) for smart-plug / HomeAssistant
//!    / MQTT-bridge power control, including `power_cycle_if_needed` for frozen hosts whose BIOS
//!    has "Restore on AC Power Loss" enabled.
//!
//! Webhook credentials (`bearer_token`) arrive only in the server-pushed `BuddyExecuteWebhook`
//! frame over the signaling connection and are redacted from debug output; they are never
//! persisted. After a successful webhook trigger the buddy reports [`WakeStage::WebhookTriggered`]
//! and leaves the terminal [`WakeStage::HostServiceOnline`] report to serverd, which emits it when
//! the woken host registers.
//!
//! The binary in `main.rs` wraps this library as the `daemon`, `wol`, `webhook` and `selftest`
//! subcommands. Only tokio TCP/UDP and `socket2` are used for networking, so the crate stays
//! small enough for router and NAS deployments.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, mpsc, watch};
use tracing::{debug, info, warn};

use prismadesk_net::{
    DeviceIdentity, NetError, build_wol_magic_packet, discover_local_interface_candidates,
    format_mac_address, read_maybe_encrypted_signaling_frame, send_wol_magic_packet,
    write_signaling_frame_auto,
};
use prismadesk_proto::{
    DeviceRole, NatType, SignalingMessage, StunProbeMessage, WakeStage, WebhookProvider,
    decode_bincode, encode_bincode,
};

/// Protected on-disk identity storage for the wake-buddy daemon.
pub mod identity_store;

/// Dependency-free async HTTP/1.1 client for smart-plug, HomeAssistant and MQTT-bridge
/// webhooks.
pub mod webhook;

/// Re-exports the smart-plug webhook types, URL parser and executor helpers.
pub use webhook::{
    WebhookCall, WebhookError, execute_smart_plug_webhook, execute_smart_plug_webhook_with_timeout,
    http_post_json, parse_http_url,
};

/// Capacity of the outbound signalling queue between session logic and the socket writer.
const PUSH_QUEUE_DEPTH: usize = 128;

/// Default heartbeat cadence (well below the server's 90 s staleness timeout).
pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);

/// Maximum number of concurrently executing `BuddyExecuteWol` / `BuddyExecuteWebhook` commands.
///
/// Commands arriving while this many tasks are already running are dropped with a warning
/// instead of spawning unbounded tasks.
pub const MAX_CONCURRENT_COMMANDS: usize = 16;

/// Runtime configuration for a [`WakeBuddy`].
///
/// Defaults target a local serverd on `127.0.0.1:21116` with a 20 s heartbeat, a 2 s to 30 s
/// reconnect backoff, a 45 s boot-probe timeout and a 5 s smart-plug power-cycle delay.
#[derive(Debug, Clone)]
pub struct BuddyConfig {
    /// `host:port` of the `prismadesk-serverd` signaling endpoint.
    pub server_endpoint: String,
    /// Device ID registered on `serverd`; referenced by `WakeMethod::LanWakeBuddy`'s `buddy_device_id` in a controller's `WakeHostPlan`.
    pub device_id: String,
    /// Human-readable name shown in the client UI.
    pub device_name: String,
    /// Optional cluster access key enforced by the server.
    pub cluster_key: Option<String>,
    /// Heartbeat cadence.
    pub heartbeat_interval: Duration,
    /// Initial reconnect backoff.
    pub reconnect_delay: Duration,
    /// Upper bound for the exponential reconnect backoff.
    pub max_reconnect_delay: Duration,
    /// Optional `ip:port` of the Windows Host to TCP-probe after the Magic Packet is sent.
    pub probe_target: Option<SocketAddr>,
    /// How long to keep probing before reporting `WakeStage::Failed`.
    pub probe_timeout: Duration,
    /// Optional fixed UDP source port for the Magic Packet (some routers only forward WoL
    /// originating from a privileged port such as 9).
    pub wol_source_port: Option<u16>,
    /// Delay between `turn_off` and `turn_on` during a smart-plug power cycle.
    pub power_cycle_delay: Duration,
}

impl Default for BuddyConfig {
    fn default() -> Self {
        Self {
            server_endpoint: "127.0.0.1:21116".to_string(),
            device_id: "wake-buddy".to_string(),
            device_name: "PrismaDesk Wake-Buddy".to_string(),
            cluster_key: None,
            heartbeat_interval: DEFAULT_HEARTBEAT_INTERVAL,
            reconnect_delay: Duration::from_secs(2),
            max_reconnect_delay: Duration::from_secs(30),
            probe_target: None,
            probe_timeout: Duration::from_secs(45),
            wol_source_port: None,
            power_cycle_delay: Duration::from_secs(5),
        }
    }
}

/// A `BuddyExecuteWol` instruction decoded into an owned command.
///
/// Serverd forwards it from a controller that asked this buddy to wake a host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuddyWolCommand {
    /// Correlation id echoed in every [`SignalingMessage::WakeProgressReport`].
    pub request_id: u64,
    /// Signaling device id of the host being woken.
    pub target_device_id: String,
    /// Six-byte MAC address placed in the Magic Packet.
    pub target_mac: [u8; 6],
    /// Broadcast address literal the Magic Packet is sent to.
    pub broadcast_ip: String,
    /// UDP destination port of the Magic Packet (conventionally 9).
    pub wol_port: u16,
}

/// A `BuddyExecuteWebhook` instruction decoded into an owned command.
///
/// Serverd forwards it from a controller that asked this buddy to trigger a smart-plug webhook on
/// the host's LAN. The optional `bearer_token` is sensitive, so the manual [`Debug`]
/// implementation redacts it and it never appears in logs.
#[derive(Clone, PartialEq, Eq)]
pub struct BuddyWebhookCommand {
    /// Correlation id echoed in every [`SignalingMessage::WakeProgressReport`].
    pub request_id: u64,
    /// Signaling device id of the host being woken.
    pub target_device_id: String,
    /// Webhook provider flavor selecting the request URL and JSON body shape.
    pub provider: WebhookProvider,
    /// Webhook endpoint URL (plain `http://`).
    pub endpoint_url: String,
    /// Optional bearer token sent in the `Authorization: Bearer` header.
    pub bearer_token: Option<String>,
    /// Provider-specific entity or topic identifier.
    pub entity_or_topic: String,
    /// When true the executor powers the plug off, waits, then powers it back on.
    pub power_cycle_if_needed: bool,
}

impl std::fmt::Debug for BuddyWebhookCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuddyWebhookCommand")
            .field("request_id", &self.request_id)
            .field("target_device_id", &self.target_device_id)
            .field("provider", &self.provider)
            .field("endpoint_url", &self.endpoint_url)
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "<redacted>"),
            )
            .field("entity_or_topic", &self.entity_or_topic)
            .field("power_cycle_if_needed", &self.power_cycle_if_needed)
            .finish()
    }
}

/// Final result of executing a [`BuddyWolCommand`] or [`BuddyWebhookCommand`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WakeOutcome {
    /// Last stage reached, matching the final progress report.
    pub stage: WakeStage,
    /// Human-readable description of what happened, also sent in the final report.
    pub detail: String,
}

/// The wake-buddy daemon.
pub struct WakeBuddy {
    /// Runtime settings supplied by the caller.
    config: BuddyConfig,
    /// Persistent X25519 identity registered with signaling, reused across restarts.
    identity: DeviceIdentity,
    /// Bounds how many spawned wake / webhook commands may run concurrently.
    command_permits: std::sync::Arc<Semaphore>,
}

impl WakeBuddy {
    /// Resolves an optional explicit identity directory or the configured default directory.
    fn resolve_identity_dir(identity_dir: Option<&Path>) -> std::path::PathBuf {
        identity_dir
            .map(std::path::PathBuf::from)
            .unwrap_or_else(identity_store::default_identity_dir)
    }

    /// Creates a buddy with the given configuration and the persisted X25519 identity for
    /// `config.device_id`.
    ///
    /// # Panics
    ///
    /// Panics when the persisted identity cannot be loaded; use [`WakeBuddy::try_new`] or
    /// [`WakeBuddy::try_new_with_identity_dir`] to handle a corrupt store explicitly.
    pub fn new(config: BuddyConfig) -> Self {
        Self::try_new(config).expect("load persisted wake-buddy identity")
    }

    /// Creates a buddy using the default identity directory.
    ///
    /// A missing record is created on first run, a legacy plaintext record is upgraded in place,
    /// and a corrupt, mismatched or unreadable record fails closed instead of rotating the key.
    ///
    /// # Errors
    ///
    /// Returns an error when the identity record cannot be loaded or created.
    pub fn try_new(config: BuddyConfig) -> Result<Self> {
        Self::try_new_with_identity_dir(config, None)
    }

    /// Creates a buddy using an explicit identity directory.
    ///
    /// `identity_dir == None` resolves `PRISMADESK_IDENTITY_DIR` or the per-user data directory.
    /// The identity is stored under the `wake-buddy` namespace keyed by `config.device_id`.
    ///
    /// # Errors
    ///
    /// Returns an error when the identity record cannot be loaded or created.
    pub fn try_new_with_identity_dir(
        config: BuddyConfig,
        identity_dir: Option<&Path>,
    ) -> Result<Self> {
        let dir = Self::resolve_identity_dir(identity_dir);
        let identity = identity_store::load_or_create(&dir, "wake-buddy", &config.device_id)
            .map_err(|err| anyhow!(err.to_string()))?;
        Ok(Self {
            config,
            identity,
            command_permits: std::sync::Arc::new(Semaphore::new(MAX_CONCURRENT_COMMANDS)),
        })
    }

    /// Explicitly rotates the persisted wake-buddy identity after user confirmation.
    ///
    /// The CLI exposes this as `--rotate-identity`; calling this API is the user confirmation.
    /// It overwrites any existing or corrupted record with a fresh key. Server-side pin
    /// validation is unchanged, so an operator may need to release the old server pin before
    /// the new key can register under the same device id.
    ///
    /// # Errors
    ///
    /// Returns an error when the rotated record cannot be protected or written.
    pub fn rotate_persisted_identity(
        config: &BuddyConfig,
        identity_dir: Option<&Path>,
    ) -> Result<()> {
        let dir = Self::resolve_identity_dir(identity_dir);
        identity_store::rotate(&dir, "wake-buddy", &config.device_id, true)
            .map(|_| ())
            .map_err(|err| anyhow!(err.to_string()))
    }

    /// Returns the configuration this buddy was created with.
    pub fn config(&self) -> &BuddyConfig {
        &self.config
    }

    /// Returns the configured device id advertised during registration.
    pub fn device_id(&self) -> &str {
        &self.config.device_id
    }

    /// X25519 public key advertised during `Register`.
    pub fn public_key(&self) -> [u8; 32] {
        self.identity.public_bytes()
    }

    /// Runs the persistent daemon loop: connect, serve, and reconnect with exponential
    /// backoff.
    ///
    /// A clean disconnect resets the backoff to `reconnect_delay`; a failed connection keeps
    /// the current delay. After each attempt the loop sleeps for the delay (interruptible by
    /// `shutdown`) and then doubles it, clamped to at least 200 ms and at most
    /// `max_reconnect_delay` (also floored at 200 ms). Returns `Ok(())` once `shutdown` is
    /// `true` or its sender is dropped.
    pub async fn run(&self, mut shutdown: watch::Receiver<bool>) -> Result<()> {
        let mut backoff = self.config.reconnect_delay;
        loop {
            if *shutdown.borrow() {
                return Ok(());
            }

            match self.serve_once(shutdown.clone()).await {
                Ok(()) => {
                    info!("wake-buddy disconnected from serverd");
                    backoff = self.config.reconnect_delay;
                }
                Err(err) => {
                    warn!(error = %err, "wake-buddy connection failed");
                }
            }

            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        return Ok(());
                    }
                }
                _ = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff * 2).max(Duration::from_millis(200)).min(
                self.config
                    .max_reconnect_delay
                    .max(Duration::from_millis(200)),
            );
        }
    }

    /// Connects once, registers and serves until the connection drops or `shutdown` fires.
    ///
    /// The stream is split into a read half driven by the session loop and a write half owned
    /// by a spawned writer task that serializes outbound signalling frames from a bounded
    /// channel (`PUSH_QUEUE_DEPTH` slots). The writer task exits on the first write error or
    /// when every sender is dropped, and is awaited before this function returns.
    pub async fn serve_once(&self, mut shutdown: watch::Receiver<bool>) -> Result<()> {
        let stream = TcpStream::connect(&self.config.server_endpoint)
            .await
            .with_context(|| format!("connect to serverd {}", self.config.server_endpoint))?;
        // Signalling frames are small and latency-sensitive, so disable Nagle.
        let _ = stream.set_nodelay(true);
        let (mut reader, mut writer) = stream.into_split();

        let (tx, mut rx) = mpsc::channel::<SignalingMessage>(PUSH_QUEUE_DEPTH);
        // One writer task owns the write half so frames from concurrent handlers never
        // interleave; it stops on the first write error or when all senders are dropped.
        let writer_key = self.config.cluster_key.clone();
        let writer_task = tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if let Err(err) =
                    write_signaling_frame_auto(&mut writer, &msg, writer_key.as_deref()).await
                {
                    debug!(error = %err, "wake-buddy signaling write failed");
                    break;
                }
            }
        });

        let result = self.serve_session(&mut reader, &tx, &mut shutdown).await;

        drop(tx);
        let _ = writer_task.await;
        result
    }

    /// Registers this device with serverd, then drives heartbeats and inbound messages.
    ///
    /// Sends [`SignalingMessage::Register`] with the buddy role and X25519 key, requires an
    /// accepting [`SignalingMessage::RegisterAck`], and then loops over shutdown requests,
    /// periodic [`SignalingMessage::Heartbeat`] frames (the first fires one interval after
    /// registration) and inbound frames read from `reader`. Generic over `R` so callers and
    /// tests can supply any async reader.
    async fn serve_session<R>(
        &self,
        reader: &mut R,
        tx: &mpsc::Sender<SignalingMessage>,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<()>
    where
        R: tokio::io::AsyncRead + Unpin,
    {
        // The buddy never hosts sessions, so it advertises no host MAC addresses and reports
        // `OpenInternet`.
        tx.send(SignalingMessage::Register {
            device_id: self.config.device_id.clone(),
            device_name: self.config.device_name.clone(),
            role: DeviceRole::LanWakeBuddy,
            cluster_key: self.config.cluster_key.clone(),
            public_key_x25519: self.identity.public_bytes(),
            nat_type: NatType::OpenInternet,
            candidates: discover_local_interface_candidates(0),
            host_mac_addrs: Vec::new(),
        })
        .await
        .map_err(|_| anyhow!("signaling push channel closed"))?;

        match read_maybe_encrypted_signaling_frame(reader, self.config.cluster_key.as_deref())
            .await?
        {
            SignalingMessage::RegisterAck { ok, message, .. } if ok => {
                info!(
                    device_id = %self.config.device_id,
                    server = %self.config.server_endpoint,
                    %message,
                    "wake-buddy registered"
                );
            }
            SignalingMessage::RegisterAck { message, .. } => {
                bail!("serverd rejected registration: {message}");
            }
            other => bail!("unexpected reply to Register: {other:?}"),
        }

        // First tick fires one interval after registration; `Delay` avoids a burst of
        // catch-up heartbeats after a stall on the read loop.
        let mut heartbeat = tokio::time::interval_at(
            tokio::time::Instant::now() + self.config.heartbeat_interval,
            self.config.heartbeat_interval,
        );
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        return Ok(());
                    }
                }
                _ = heartbeat.tick() => {
                    tx.send(SignalingMessage::Heartbeat {
                        device_id: self.config.device_id.clone(),
                        candidates: discover_local_interface_candidates(0),
                        nat_type: NatType::OpenInternet,
                    })
                    .await
                    .map_err(|_| anyhow!("signaling push channel closed"))?;
                }
                frame = read_maybe_encrypted_signaling_frame(reader, self.config.cluster_key.as_deref()) => {
                    let msg = frame?;
                    self.handle_message(msg, tx).await?;
                }
            }
        }
    }

    /// Handles one signalling frame from serverd.
    ///
    /// `BuddyExecuteWol` and `BuddyExecuteWebhook` are handed to spawned tasks so the read loop
    /// keeps sending heartbeats while the Magic Packet, optional boot probe or webhook HTTP
    /// request runs; at most [`MAX_CONCURRENT_COMMANDS`] such tasks run at once, and excess
    /// commands are dropped with a warning. Other messages are logged and ignored.
    async fn handle_message(
        &self,
        msg: SignalingMessage,
        tx: &mpsc::Sender<SignalingMessage>,
    ) -> Result<()> {
        match msg {
            SignalingMessage::BuddyExecuteWol {
                request_id,
                target_device_id,
                target_mac,
                broadcast_ip,
                wol_port,
            } => {
                let Ok(permit) = self.command_permits.clone().try_acquire_owned() else {
                    warn!(
                        request_id,
                        "wake-buddy command concurrency limit reached; dropping command",
                    );
                    return Ok(());
                };
                let command = BuddyWolCommand {
                    request_id,
                    target_device_id,
                    target_mac,
                    broadcast_ip,
                    wol_port,
                };
                info!(?command, "received BuddyExecuteWol");
                // Execute off the read loop so heartbeats keep flowing while we probe.
                let config = self.config.clone();
                let tx = tx.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    execute_wol_command(&config, command, tx).await;
                });
                Ok(())
            }
            SignalingMessage::BuddyExecuteWebhook {
                request_id,
                target_device_id,
                provider,
                endpoint_url,
                bearer_token,
                entity_or_topic,
                power_cycle_if_needed,
            } => {
                let Ok(permit) = self.command_permits.clone().try_acquire_owned() else {
                    warn!(
                        request_id,
                        "wake-buddy command concurrency limit reached; dropping command",
                    );
                    return Ok(());
                };
                let command = BuddyWebhookCommand {
                    request_id,
                    target_device_id,
                    provider,
                    endpoint_url,
                    bearer_token,
                    entity_or_topic,
                    power_cycle_if_needed,
                };
                info!(?command, "received BuddyExecuteWebhook");
                // Execute off the read loop so heartbeats keep flowing while HTTP runs.
                let config = self.config.clone();
                let tx = tx.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    execute_webhook_command(&config, command, tx).await;
                });
                Ok(())
            }
            SignalingMessage::HeartbeatAck { server_time_ms } => {
                debug!(server_time_ms, "heartbeat acknowledged");
                Ok(())
            }
            other => {
                debug!(?other, "ignoring unhandled signaling message");
                Ok(())
            }
        }
    }

    /// Executes one WoL command (exposed for tests and one-shot CLI use).
    ///
    /// Delegates to [`execute_wol_command`] with this buddy's configuration; every stage is
    /// also sent through `tx` as a [`SignalingMessage::WakeProgressReport`].
    pub async fn execute_wol(
        &self,
        command: BuddyWolCommand,
        tx: mpsc::Sender<SignalingMessage>,
    ) -> WakeOutcome {
        execute_wol_command(&self.config, command, tx).await
    }

    /// Executes one smart-plug webhook command (exposed for tests and one-shot CLI use).
    ///
    /// Delegates to [`execute_webhook_command`] with this buddy's configuration; the terminal
    /// stage is also sent through `tx` as a [`SignalingMessage::WakeProgressReport`].
    pub async fn execute_webhook(
        &self,
        command: BuddyWebhookCommand,
        tx: mpsc::Sender<SignalingMessage>,
    ) -> WakeOutcome {
        execute_webhook_command(&self.config, command, tx).await
    }
}

/// Broadcasts the Magic Packet and reports progress back through `report`.
///
/// Sends a 102-byte Magic Packet three times to `broadcast_ip:wol_port` (from
/// `wol_source_port` when configured), reports [`WakeStage::MagicPacketSent`], and then
/// probes `probe_target` when one is configured. Failures are reported as
/// [`WakeStage::Failed`] and returned in the outcome rather than as an error.
pub async fn execute_wol_command(
    config: &BuddyConfig,
    command: BuddyWolCommand,
    report: mpsc::Sender<SignalingMessage>,
) -> WakeOutcome {
    let mac = format_mac_address(&command.target_mac);
    let target_ip: IpAddr = match command.broadcast_ip.parse() {
        Ok(ip) => ip,
        Err(err) => {
            let detail = format!("invalid broadcast address {}: {err}", command.broadcast_ip);
            send_report(
                &report,
                command.request_id,
                &command.target_device_id,
                WakeStage::Failed,
                detail.clone(),
            )
            .await;
            return WakeOutcome {
                stage: WakeStage::Failed,
                detail,
            };
        }
    };
    let target = SocketAddr::new(target_ip, command.wol_port);

    // A fixed source port is only needed when a router filter drops WoL sent from ephemeral
    // ports.
    let send_result = match config.wol_source_port {
        Some(source_port) => {
            send_wol_magic_packet_from(&command.target_mac, target, source_port).await
        }
        None => send_wol_magic_packet(&command.target_mac, target).await,
    };

    match send_result {
        Ok(()) => {
            let detail = format!(
                "102-byte Magic Packet x3 for {mac} -> {target} ({} source port)",
                config
                    .wol_source_port
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "ephemeral".to_string())
            );
            send_report(
                &report,
                command.request_id,
                &command.target_device_id,
                WakeStage::MagicPacketSent,
                detail.clone(),
            )
            .await;

            match config.probe_target {
                Some(probe) => probe_host_boot(config, &command, probe, &report, detail).await,
                None => WakeOutcome {
                    stage: WakeStage::MagicPacketSent,
                    detail,
                },
            }
        }
        Err(err) => {
            let detail = format!("WoL send to {target} for {mac} failed: {err}");
            send_report(
                &report,
                command.request_id,
                &command.target_device_id,
                WakeStage::Failed,
                detail.clone(),
            )
            .await;
            WakeOutcome {
                stage: WakeStage::Failed,
                detail,
            }
        }
    }
}

/// Executes a smart-plug webhook command through the dependency-free HTTP client and reports the
/// outcome through `report`.
///
/// Reuses [`execute_smart_plug_webhook_with_timeout`] with `config.power_cycle_delay` between the
/// off/on legs and [`webhook::DEFAULT_HTTP_TIMEOUT`] per HTTP request. On success reports
/// [`WakeStage::WebhookTriggered`] with a detail naming provider, entity or topic, call count and
/// HTTP statuses. On failure the error detail is reported and returned as [`WakeStage::Failed`]
/// rather than as a Rust error. After a successful trigger this function does not probe
/// `probe_target`: serverd emits the terminal `HostServiceOnline` report automatically when the
/// woken host registers.
pub async fn execute_webhook_command(
    config: &BuddyConfig,
    command: BuddyWebhookCommand,
    report: mpsc::Sender<SignalingMessage>,
) -> WakeOutcome {
    let result = execute_smart_plug_webhook_with_timeout(
        command.provider,
        &command.endpoint_url,
        command.bearer_token.as_deref(),
        &command.entity_or_topic,
        command.power_cycle_if_needed,
        config.power_cycle_delay,
        webhook::DEFAULT_HTTP_TIMEOUT,
    )
    .await;

    match result {
        Ok(calls) => {
            let statuses = calls
                .iter()
                .map(|call| format!("HTTP {}", call.status))
                .collect::<Vec<_>>()
                .join(", ");
            let detail = format!(
                "smart-plug webhook ({:?}) for {} triggered ({} call(s): {}); HostServiceOnline \
                 will be reported when the host registers",
                command.provider,
                command.entity_or_topic,
                calls.len(),
                statuses
            );
            send_report(
                &report,
                command.request_id,
                &command.target_device_id,
                WakeStage::WebhookTriggered,
                detail.clone(),
            )
            .await;
            WakeOutcome {
                stage: WakeStage::WebhookTriggered,
                detail,
            }
        }
        Err(err) => {
            let detail = format!("smart-plug webhook failed: {err}");
            send_report(
                &report,
                command.request_id,
                &command.target_device_id,
                WakeStage::Failed,
                detail.clone(),
            )
            .await;
            WakeOutcome {
                stage: WakeStage::Failed,
                detail,
            }
        }
    }
}

/// Tests whether the host accepts TCP connections until the configured probe timeout.
///
/// Each attempt has a 2 s connect timeout and attempts are spaced 750 ms apart. A
/// successful connect reports [`WakeStage::LanPingResponding`]; reaching the deadline
/// reports [`WakeStage::Failed`].
async fn probe_host_boot(
    config: &BuddyConfig,
    command: &BuddyWolCommand,
    probe: SocketAddr,
    report: &mpsc::Sender<SignalingMessage>,
    sent_detail: String,
) -> WakeOutcome {
    let deadline = tokio::time::Instant::now() + config.probe_timeout;
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        // Short connect timeout per attempt so a refused or unreachable probe retries
        // quickly until the overall deadline.
        match tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(probe)).await {
            Ok(Ok(_stream)) => {
                let detail =
                    format!("host answered TCP probe on {probe} after {attempt} attempt(s)");
                send_report(
                    report,
                    command.request_id,
                    &command.target_device_id,
                    WakeStage::LanPingResponding,
                    detail.clone(),
                )
                .await;
                return WakeOutcome {
                    stage: WakeStage::LanPingResponding,
                    detail,
                };
            }
            _ => {
                debug!(%probe, attempt, "host boot probe failed");
            }
        }

        if tokio::time::Instant::now() >= deadline {
            let detail = format!(
                "Magic Packet sent ({sent_detail}) but {probe} never accepted a TCP connection \
                 within {:?}",
                config.probe_timeout
            );
            send_report(
                report,
                command.request_id,
                &command.target_device_id,
                WakeStage::Failed,
                detail.clone(),
            )
            .await;
            return WakeOutcome {
                stage: WakeStage::Failed,
                detail,
            };
        }
        tokio::time::sleep(Duration::from_millis(750)).await;
    }
}

/// Sends one [`SignalingMessage::WakeProgressReport`] back to serverd and logs the stage.
///
/// A closed send channel is logged as a warning and otherwise ignored.
async fn send_report(
    report: &mpsc::Sender<SignalingMessage>,
    request_id: u64,
    target_device_id: &str,
    stage: WakeStage,
    detail: String,
) {
    info!(
        request_id,
        target = target_device_id,
        ?stage,
        %detail,
        "wake progress"
    );
    if report
        .send(SignalingMessage::WakeProgressReport {
            request_id,
            target_device_id: target_device_id.to_string(),
            stage,
            detail,
        })
        .await
        .is_err()
    {
        warn!("dropping wake progress report: signaling channel closed");
    }
}

/// Sends a Magic Packet from a **fixed UDP source port** (some routers only forward WoL that
/// originates from a privileged port such as 9).
///
/// The packet is sent three times with a 15 ms gap between the first two sends.
///
/// # Errors
///
/// Returns a [`NetError`] if the UDP socket cannot be created, configured, bound or used
/// to send.
pub async fn send_wol_magic_packet_from(
    mac: &[u8; 6],
    target: SocketAddr,
    source_port: u16,
) -> Result<(), NetError> {
    use socket2::{Domain, Protocol, Socket, Type};

    let domain = if target.is_ipv6() {
        Domain::IPV6
    } else {
        Domain::IPV4
    };
    let socket = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    // Tokio requires a non-blocking socket; broadcast and address reuse allow sending to
    // the LAN broadcast address and rebinding the fixed source port.
    socket.set_broadcast(true)?;
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    let bind_addr = if target.is_ipv6() {
        SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), source_port)
    } else {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), source_port)
    };
    socket.bind(&bind_addr.into())?;

    let udp = tokio::net::UdpSocket::from_std(socket.into())?;
    let packet = build_wol_magic_packet(mac);
    // UDP Magic Packets are unacknowledged, so send three copies with a small gap.
    for i in 0..3 {
        udp.send_to(&packet, target).await?;
        if i < 2 {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }
    Ok(())
}

/// Encodes a [`SignalingMessage`] with the same standard bincode configuration used on the
/// wire.
///
/// The result has no length prefix. Exposed for diagnostics and integration tests that need
/// to inspect or construct captured frames.
pub fn encode_signaling_payload(msg: &SignalingMessage) -> Result<Vec<u8>, NetError> {
    Ok(
        bincode::serde::encode_to_vec(msg, bincode::config::standard())
            .map_err(|err| NetError::Protocol(err.to_string()))?,
    )
}

/// Decodes a [`SignalingMessage`] from a raw bincode payload (no length prefix).
///
/// Trailing bytes after the decoded message are ignored.
pub fn decode_signaling_payload(raw: &[u8]) -> Result<SignalingMessage, NetError> {
    let (msg, _consumed) = bincode::serde::decode_from_slice(raw, bincode::config::standard())
        .map_err(|err| NetError::Protocol(err.to_string()))?;
    Ok(msg)
}

/// Round-trips a [`StunProbeMessage`] through the shared protocol helpers.
///
/// Used by the `selftest` subcommand to assert that the linked protocol encoding matches
/// the server.
///
/// # Errors
///
/// Returns an error if encoding, decoding or the round-trip comparison fails.
pub fn protocol_selftest() -> Result<()> {
    let probe = StunProbeMessage::BindingRequest {
        transaction_id: 1,
        device_id: "wake-buddy-selftest".to_string(),
    };
    let encoded = encode_bincode(&probe)?;
    let decoded: StunProbeMessage = decode_bincode(&encoded)?;
    if decoded != probe {
        bail!("protocol self-test failed: bincode round-trip mismatch");
    }
    Ok(())
}

/// Unit tests for config defaults, signalling payload helpers and the protocol self-test.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signaling_payload_roundtrip() {
        let msg = SignalingMessage::HeartbeatAck {
            server_time_ms: 1_700_000_000_000,
        };
        let raw = encode_signaling_payload(&msg).expect("encode");
        let decoded = decode_signaling_payload(&raw).expect("decode");
        assert_eq!(decoded, msg);
    }

    #[test]
    fn protocol_selftest_passes() {
        protocol_selftest().expect("protocol self-test");
    }

    #[test]
    fn default_config_is_sane() {
        let cfg = BuddyConfig::default();
        assert!(cfg.heartbeat_interval < Duration::from_secs(90));
        assert!(cfg.reconnect_delay <= cfg.max_reconnect_delay);
        assert_eq!(cfg.power_cycle_delay, Duration::from_secs(5));
    }

    #[test]
    fn webhook_signaling_payload_roundtrip() {
        let msg = SignalingMessage::BuddyExecuteWebhook {
            request_id: 0x42,
            target_device_id: "host".to_string(),
            provider: WebhookProvider::MqttBrokerHttpBridge,
            endpoint_url: "http://mqtt.local/publish".to_string(),
            bearer_token: Some("secret-token".to_string()),
            entity_or_topic: "home/pc/power".to_string(),
            power_cycle_if_needed: true,
        };
        let raw = encode_signaling_payload(&msg).expect("encode");
        let decoded = decode_signaling_payload(&raw).expect("decode");
        assert_eq!(decoded, msg);
    }

    #[test]
    fn webhook_command_debug_redacts_bearer_token() {
        let command = BuddyWebhookCommand {
            request_id: 7,
            target_device_id: "host".to_string(),
            provider: WebhookProvider::HomeAssistantRest,
            endpoint_url: "http://ha.local:8123".to_string(),
            bearer_token: Some("super-secret-token".to_string()),
            entity_or_topic: "switch.pc".to_string(),
            power_cycle_if_needed: false,
        };
        let rendered = format!("{command:?}");
        assert!(!rendered.contains("super-secret-token"), "{rendered}");
        assert!(rendered.contains("<redacted>"), "{rendered}");
    }

    fn temp_identity_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "prismadesk-wake-buddy-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp identity dir");
        dir
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[cfg(windows)]
    const PROTECTED_PREFIX: &str = "dpapi:v1:";
    #[cfg(not(windows))]
    const PROTECTED_PREFIX: &str = "file:v1:";

    fn assert_protected_record(
        dir: &std::path::Path,
        device_id: &str,
        secret: &[u8; 32],
    ) -> String {
        let path = identity_store::identity_path(dir, "wake-buddy", device_id);
        let raw = std::fs::read_to_string(&path).expect("read identity record");
        #[cfg(windows)]
        assert!(
            !raw.contains(&hex(secret)),
            "DPAPI record must not contain plaintext secret hex"
        );
        #[cfg(not(windows))]
        assert!(
            raw.contains(&format!("{PROTECTED_PREFIX}{}", hex(secret))),
            "file record must wrap the secret in {PROTECTED_PREFIX}"
        );
        assert!(raw.contains(PROTECTED_PREFIX));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "identity record must be owner-only");
        }
        raw
    }

    async fn capture_register_public_key(listener: &tokio::net::TcpListener) -> [u8; 32] {
        let (mut stream, peer_addr) = listener.accept().await.expect("accept");
        let public_key = match read_maybe_encrypted_signaling_frame(&mut stream, None)
            .await
            .expect("register frame")
        {
            SignalingMessage::Register {
                role,
                public_key_x25519,
                ..
            } => {
                assert_eq!(role, DeviceRole::LanWakeBuddy);
                public_key_x25519
            }
            other => panic!("expected Register, got {other:?}"),
        };
        write_signaling_frame_auto(
            &mut stream,
            &SignalingMessage::RegisterAck {
                ok: true,
                observed_ip: peer_addr,
                message: "registered".to_string(),
            },
            None,
        )
        .await
        .expect("register ack");
        public_key
    }

    #[tokio::test]
    async fn f02_wake_buddy_register_reuses_persisted_identity_across_restart() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let dir = temp_identity_dir("register");
        let config = BuddyConfig {
            server_endpoint: addr.to_string(),
            device_id: "test-unit".to_string(),
            ..BuddyConfig::default()
        };

        let first = WakeBuddy::try_new_with_identity_dir(config.clone(), Some(&dir))
            .expect("first wake-buddy");
        let first_public = first.public_key();
        let stored = identity_store::load(&dir, "wake-buddy", "test-unit")
            .expect("load stored identity")
            .expect("record exists");
        assert_eq!(stored.public_bytes(), first_public);
        assert_protected_record(&dir, "test-unit", &stored.secret_bytes());
        let first_task = tokio::spawn(async move {
            let (_shutdown_tx, shutdown_rx) = watch::channel(false);
            let _ = first.serve_once(shutdown_rx).await;
        });
        let captured_first = capture_register_public_key(&listener).await;
        first_task.await.expect("first buddy task");
        assert_eq!(captured_first, first_public);

        // A reconstructed buddy (process restart) registers the same persisted key.
        let second = WakeBuddy::try_new_with_identity_dir(config.clone(), Some(&dir))
            .expect("restarted wake-buddy");
        assert_eq!(second.public_key(), first_public);
        let second_task = tokio::spawn(async move {
            let (_shutdown_tx, shutdown_rx) = watch::channel(false);
            let _ = second.serve_once(shutdown_rx).await;
        });
        let captured_second = capture_register_public_key(&listener).await;
        second_task.await.expect("second buddy task");
        assert_eq!(
            captured_second, first_public,
            "restarted wake-buddy must register the persisted identity key"
        );

        // Another identity using the same device id has a different key (server rejects it).
        let other_dir = temp_identity_dir("register-other");
        let other = WakeBuddy::try_new_with_identity_dir(config, Some(&other_dir))
            .expect("other wake-buddy");
        assert_ne!(other.public_key(), first_public);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&other_dir);
    }

    #[test]
    fn f02_wake_buddy_corrupt_identity_fails_closed_and_confirmed_rotation_recovers() {
        let dir = temp_identity_dir("corrupt");
        let config = BuddyConfig {
            device_id: "test-unit".to_string(),
            ..BuddyConfig::default()
        };
        let original = WakeBuddy::try_new_with_identity_dir(config.clone(), Some(&dir))
            .expect("initial identity");
        let original_public = original.public_key();
        let original_secret_hex = hex(&identity_store::load(&dir, "wake-buddy", "test-unit")
            .expect("load")
            .expect("record")
            .secret_bytes());
        drop(original);
        let path = identity_store::identity_path(&dir, "wake-buddy", "test-unit");
        std::fs::write(&path, "truncated-corrupt-record").expect("corrupt record");

        let err = WakeBuddy::try_new_with_identity_dir(config.clone(), Some(&dir))
            .err()
            .expect("corrupt record must fail");
        let rendered = format!("{err:?} {err}");
        assert!(!rendered.contains(&original_secret_hex));
        assert_eq!(
            std::fs::read_to_string(&path).expect("corrupt record retained"),
            "truncated-corrupt-record"
        );

        let err = match identity_store::rotate(&dir, "wake-buddy", "test-unit", false) {
            Ok(_) => panic!("unconfirmed rotation must be rejected"),
            Err(err) => err,
        };
        assert_eq!(
            err,
            identity_store::IdentityStoreError::ConfirmationRequired
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("record untouched"),
            "truncated-corrupt-record"
        );

        WakeBuddy::rotate_persisted_identity(&config, Some(&dir)).expect("confirmed rotation");
        let rotated = WakeBuddy::try_new_with_identity_dir(config.clone(), Some(&dir))
            .expect("rotated wake-buddy");
        assert_ne!(rotated.public_key(), original_public);
        let rotated_public = rotated.public_key();
        let rotated_secret = identity_store::load(&dir, "wake-buddy", "test-unit")
            .expect("load rotated")
            .expect("record")
            .secret_bytes();
        assert_protected_record(&dir, "test-unit", &rotated_secret);
        drop(rotated);
        let restarted = WakeBuddy::try_new_with_identity_dir(config, Some(&dir))
            .expect("restarted rotated wake-buddy");
        assert_eq!(restarted.public_key(), rotated_public);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn f02_wake_buddy_legacy_plaintext_identity_is_upgraded_and_reused() {
        let dir = temp_identity_dir("legacy");
        let config = BuddyConfig {
            device_id: "legacy-buddy".to_string(),
            ..BuddyConfig::default()
        };
        let secret = [0x33u8; 32];
        let expected_public = DeviceIdentity::from_secret_bytes(secret).public_bytes();
        let path = identity_store::identity_path(&dir, "wake-buddy", "legacy-buddy");
        let legacy_hex = hex(&secret);
        let legacy = format!(
            "{{\"version\":1,\"kind\":\"wake-buddy\",\"device_id\":\"legacy-buddy\",\"identity\":\"{legacy_hex}\"}}"
        );
        std::fs::write(&path, legacy).expect("write legacy record");

        let buddy = WakeBuddy::try_new_with_identity_dir(config.clone(), Some(&dir))
            .expect("legacy record loads");
        assert_eq!(buddy.public_key(), expected_public);
        drop(buddy);
        let upgraded = assert_protected_record(&dir, "legacy-buddy", &secret);
        #[cfg(windows)]
        assert!(!upgraded.contains(&legacy_hex));
        #[cfg(not(windows))]
        assert!(!upgraded.contains(&format!("\"{legacy_hex}\"")));
        let restarted = WakeBuddy::try_new_with_identity_dir(config, Some(&dir))
            .expect("restart upgraded wake-buddy");
        assert_eq!(restarted.public_key(), expected_public);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn f02_wake_buddy_identity_creation_is_concurrency_safe() {
        let dir = temp_identity_dir("concurrent");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let dir = dir.clone();
            let barrier = std::sync::Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                identity_store::load_or_create(&dir, "wake-buddy", "concurrent-unit")
                    .expect("concurrent load_or_create")
                    .public_bytes()
            }));
        }
        let keys: Vec<[u8; 32]> = handles
            .into_iter()
            .map(|handle| handle.join().expect("join identity thread"))
            .collect();
        assert!(keys.iter().all(|key| *key == keys[0]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn command_concurrency_limit_drops_excess_and_releases_permits() {
        let dir = temp_identity_dir("cmd-limit");
        let config = BuddyConfig {
            device_id: "cmd-limit-buddy".to_string(),
            ..BuddyConfig::default()
        };
        let buddy =
            WakeBuddy::try_new_with_identity_dir(config, Some(&dir)).expect("create wake-buddy");
        let (tx, mut rx) = mpsc::channel::<SignalingMessage>(8);

        // Exhaust all permits; commands arriving now must be dropped without spawning tasks.
        let held = buddy
            .command_permits
            .acquire_many(MAX_CONCURRENT_COMMANDS as u32)
            .await
            .expect("acquire all permits");
        assert_eq!(buddy.command_permits.available_permits(), 0);

        for id in 0..4u64 {
            buddy
                .handle_message(
                    SignalingMessage::BuddyExecuteWol {
                        request_id: 1000 + id,
                        target_device_id: "host".to_string(),
                        target_mac: [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF],
                        broadcast_ip: "127.0.0.1".to_string(),
                        wol_port: 9,
                    },
                    &tx,
                )
                .await
                .expect("handle_message");
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(
            rx.try_recv().is_err(),
            "no command may run while all permits are held"
        );
        drop(held);
        assert_eq!(
            buddy.command_permits.available_permits(),
            MAX_CONCURRENT_COMMANDS
        );

        // With permits available the command runs, reports, and releases its permit on exit.
        buddy
            .handle_message(
                SignalingMessage::BuddyExecuteWol {
                    request_id: 4242,
                    target_device_id: "host".to_string(),
                    target_mac: [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF],
                    broadcast_ip: "127.0.0.1".to_string(),
                    wol_port: 9,
                },
                &tx,
            )
            .await
            .expect("handle_message");
        match tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("command report within timeout")
        {
            Some(SignalingMessage::WakeProgressReport {
                request_id, stage, ..
            }) => {
                assert_eq!(request_id, 4242);
                assert_eq!(stage, WakeStage::MagicPacketSent);
            }
            other => panic!("expected WakeProgressReport, got {other:?}"),
        }

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while buddy.command_permits.available_permits() != MAX_CONCURRENT_COMMANDS
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            buddy.command_permits.available_permits(),
            MAX_CONCURRENT_COMMANDS,
            "permit must be released after the spawned command finishes"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
