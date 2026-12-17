//! Wake-on-LAN and smart-plug orchestration for cold-boot remote power-on.
//!
//! [`WakeClient::execute_wake_plan`] runs the client half of the 3-in-1 Remote Power-On flow:
//! direct WAN WoL packets, opportunistic LAN WoL broadcasts, local HTTP smart-plug webhooks, and
//! a signaling-server dispatch that asks `prismadesk-serverd` to trigger remote `LanWakeBuddy`
//! nodes and server-side WAN WoL. Progress is reported as [`WakeProgressEvent`] values both
//! through an optional unbounded channel and as the returned vector.
//!
//! Smart-plug webhooks are always attempted locally first, so a same-LAN controller never sends
//! the bearer token anywhere. Only when the local attempt fails and `cluster` has both a
//! non-empty `signaling_endpoint` and a non-empty `cluster_access_key` (after trimming;
//! whitespace-only counts as absent) is that `WakeMethod::SmartPlugWebhook` (including any
//! bearer token) appended to the `WakeHostRequest`. The credentials then travel only over the
//! cluster-key-encrypted signaling connection for `prismadesk-serverd` to forward to an online
//! LAN wake-buddy, and are never written to disk or persisted by serverd. Without a cluster key
//! the webhook is never delegated: its local failure is reported as `WakeStage::Failed` and the
//! credential stays on the client. Webhooks that succeed locally are stripped so the same plug
//! is never toggled twice. `GenericJsonPost` uses `{"target":...,"power":"on"|"off"}`
//! both locally and after delegation. Webhook requests use plain HTTP/1.1 and reject `https://`
//! URLs. The module keeps no global state and all public entry points are async and require a
//! Tokio runtime.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use anyhow::{Result as AnyhowResult, anyhow, bail};
use prismadesk_net::{
    DeviceIdentity, format_mac_address, read_maybe_encrypted_signaling_frame,
    send_wol_magic_packet, write_signaling_frame_auto,
};
use prismadesk_proto::{
    DeviceRole, NatType, ServerClusterConfig, SignalingMessage, WakeMethod, WakeStage,
    WebhookProvider,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, lookup_host};
use tokio::sync::mpsc;
use tokio::time::timeout;

/// Client-facing wake progress update streamed to Flutter's 1-Click Remote Power-On stepper.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeProgressEvent {
    /// Random identifier shared by all events emitted from one wake-plan execution.
    pub request_id: u64,
    /// Device id of the host being woken.
    pub target_device_id: String,
    /// Wake stage reported by the client or the signaling server.
    pub stage: WakeStage,
    /// Human-readable status or failure detail.
    pub detail: String,
    /// Origin of the event: `client_wan_wol`, `client_lan_wol`, `client_webhook`,
    /// `signaling_wake_buddy` or `signaling_server`.
    pub source: String,
}

/// Request payload used by both Rust callers and the C-FFI JSON API to trigger 3-in-1 Remote
/// Power-On.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeHostPlan {
    /// Device id of the host to wake.
    pub target_device_id: String,
    /// Wake methods to execute; local methods run first in order, and server-capable methods
    /// (plus any `SmartPlugWebhook` whose local attempt failed) are forwarded to the signaling
    /// server in the same order.
    pub methods: Vec<WakeMethod>,
    /// Maximum seconds to wait for `WakeProgressReport` updates from `prismadesk-serverd` /
    /// `LanWakeBuddy`. Defaults to 6 when omitted from JSON and is clamped to `1..=30` when
    /// listening through the signaling server.
    #[serde(default = "default_server_listen_secs")]
    pub server_listen_secs: u64,
}

/// `serde` default for `WakeHostPlan::server_listen_secs`: 6 seconds.
fn default_server_listen_secs() -> u64 {
    6
}

/// 3-in-1 Remote Power-On client orchestrator.
///
/// 1. Dispatches `SignalingMessage::WakeHostRequest` to `prismadesk-serverd` (triggering remote
///    `LanWakeBuddy` nodes and server WAN WoL).
/// 2. Fires direct client-side `send_wol_magic_packet` for `WanDirectWol` and an opportunistic
///    LAN broadcast for `LanWakeBuddy`.
/// 3. Executes local `SmartPlugWebhook` requests (HomeAssistant / MQTT HTTP bridge / Generic
///    JSON POST) when configured on the client LAN, delegating only locally-failed webhooks to
///    an online LAN wake-buddy through the signaling server.
pub struct WakeClient;

impl WakeClient {
    /// Executes a wake plan and returns every progress event it emitted.
    ///
    /// Local methods (`WanDirectWol`, `LanWakeBuddy`, `SmartPlugWebhook`) run first, one by one,
    /// with each WoL failure reported as a `WakeStage::Failed` event without stopping later
    /// methods. A locally successful `SmartPlugWebhook` emits `WakeStage::WebhookTriggered` and is
    /// never forwarded. A locally failed `SmartPlugWebhook` is queued for delegation only when
    /// `cluster` is `Some` with a non-empty `signaling_endpoint` AND a non-empty
    /// `cluster_access_key` (whitespace-only counts as absent); in that case it emits no local
    /// `Failed` event (the signaling server's report is authoritative: `WebhookTriggered` once an
    /// online wake-buddy accepts it, otherwise `Failed`). Without a signaling endpoint or without
    /// a cluster access key the local failure is reported as `WakeStage::Failed` and the webhook
    /// (including its bearer token) is never sent to the signaling server. The non-local methods
    /// plus only the locally-failed
    /// webhooks are then registered and dispatched through the signaling server, and server
    /// progress is appended until the host service comes online, a failure is reported, or the
    /// listen deadline expires. `requester_id` is used to build the signaling device id
    /// (`{requester_id}-wake`).
    ///
    /// Every event is also sent to `progress_tx` when provided (best-effort on an unbounded
    /// channel) and collected in the returned vector. This function always returns normally.
    pub async fn execute_wake_plan(
        cluster: Option<&ServerClusterConfig>,
        requester_id: &str,
        plan: &WakeHostPlan,
        progress_tx: Option<mpsc::UnboundedSender<WakeProgressEvent>>,
    ) -> Vec<WakeProgressEvent> {
        let request_id: u64 = rand::random();
        let mut events = Vec::new();

        let emit = |events: &mut Vec<WakeProgressEvent>, ev: WakeProgressEvent| {
            if let Some(tx) = &progress_tx {
                let _ = tx.send(ev.clone());
            }
            events.push(ev);
        };

        // A smart-plug webhook is attempted locally first; only failures may be delegated to an
        // online LAN wake-buddy through the signaling server, and only when signaling is
        // configured with both an endpoint and a non-empty cluster access key so the frame
        // carrying the bearer token is actually encrypted. Without a key the local failure stays
        // local and is reported as `WakeStage::Failed`.
        let can_delegate = cluster.is_some_and(|cfg| {
            !cfg.signaling_endpoint.trim().is_empty() && has_cluster_access_key(cfg)
        });
        let mut delegated_webhooks: Vec<WakeMethod> = Vec::new();

        // 1. Local / Direct client-side WoL and SmartPlug Webhook execution
        for method in &plan.methods {
            match method {
                WakeMethod::WanDirectWol {
                    ddns_host,
                    port,
                    target_mac,
                } => {
                    let target_spec = format!("{ddns_host}:{port}");
                    match lookup_host(&target_spec).await {
                        Ok(mut addrs) => {
                            if let Some(addr) = addrs.next() {
                                match send_wol_magic_packet(target_mac, addr).await {
                                    Ok(()) => emit(
                                        &mut events,
                                        WakeProgressEvent {
                                            request_id,
                                            target_device_id: plan.target_device_id.clone(),
                                            stage: WakeStage::MagicPacketSent,
                                            detail: format!(
                                                "Direct WAN WoL Magic Packet sent to {} ({}) for MAC {}",
                                                target_spec,
                                                addr,
                                                format_mac_address(target_mac)
                                            ),
                                            source: "client_wan_wol".to_string(),
                                        },
                                    ),
                                    Err(err) => emit(
                                        &mut events,
                                        WakeProgressEvent {
                                            request_id,
                                            target_device_id: plan.target_device_id.clone(),
                                            stage: WakeStage::Failed,
                                            detail: format!(
                                                "Direct WAN WoL send failed for {}: {}",
                                                target_spec, err
                                            ),
                                            source: "client_wan_wol".to_string(),
                                        },
                                    ),
                                }
                            } else {
                                emit(
                                    &mut events,
                                    WakeProgressEvent {
                                        request_id,
                                        target_device_id: plan.target_device_id.clone(),
                                        stage: WakeStage::Failed,
                                        detail: format!("DNS returned no addresses for {target_spec}"),
                                        source: "client_wan_wol".to_string(),
                                    },
                                );
                            }
                        }
                        Err(err) => emit(
                            &mut events,
                            WakeProgressEvent {
                                request_id,
                                target_device_id: plan.target_device_id.clone(),
                                stage: WakeStage::Failed,
                                detail: format!("DNS lookup failed for {}: {}", target_spec, err),
                                source: "client_wan_wol".to_string(),
                            },
                        ),
                    }
                }
                WakeMethod::LanWakeBuddy {
                    target_mac,
                    broadcast_ip,
                    wol_port,
                    ..
                } => {
                    // Opportunistically send LAN WoL directly from the client too (works immediately if client is on same LAN)
                    // Fall back to the limited broadcast address when `broadcast_ip` is not an IP
                    // literal.
                    let ip: IpAddr = broadcast_ip
                        .parse()
                        .unwrap_or(IpAddr::V4(Ipv4Addr::BROADCAST));
                    let target = SocketAddr::new(ip, *wol_port);
                    if send_wol_magic_packet(target_mac, target).await.is_ok() {
                        emit(
                            &mut events,
                            WakeProgressEvent {
                                request_id,
                                target_device_id: plan.target_device_id.clone(),
                                stage: WakeStage::MagicPacketSent,
                                detail: format!(
                                    "Client LAN broadcast Magic Packet sent to {} for MAC {}",
                                    target,
                                    format_mac_address(target_mac)
                                ),
                                source: "client_lan_wol".to_string(),
                            },
                        );
                    }
                }
                WakeMethod::SmartPlugWebhook {
                    provider,
                    endpoint_url,
                    bearer_token,
                    entity_or_topic,
                    power_cycle_if_needed,
                } => {
                    match execute_smart_plug_webhook(
                        *provider,
                        endpoint_url,
                        bearer_token.as_deref(),
                        entity_or_topic,
                        *power_cycle_if_needed,
                    )
                    .await
                    {
                        Ok(status_line) => emit(
                            &mut events,
                            WakeProgressEvent {
                                request_id,
                                target_device_id: plan.target_device_id.clone(),
                                stage: WakeStage::WebhookTriggered,
                                detail: format!(
                                    "SmartPlug webhook ({provider:?}) succeeded for {entity_or_topic}: {status_line}"
                                ),
                                source: "client_webhook".to_string(),
                            },
                        ),
                        Err(err) => {
                            if can_delegate {
                                // Defer to serverd -> LAN wake-buddy; no local Failed event is
                                // emitted because the signaling report is authoritative.
                                delegated_webhooks.push(method.clone());
                            } else {
                                emit(
                                    &mut events,
                                    WakeProgressEvent {
                                        request_id,
                                        target_device_id: plan.target_device_id.clone(),
                                        stage: WakeStage::Failed,
                                        detail: format!("SmartPlug webhook failed: {err}"),
                                        source: "client_webhook".to_string(),
                                    },
                                );
                            }
                        }
                    }
                }
            }
        }

        // 2. Dispatch WakeHostRequest to self-hosted `prismadesk-serverd` so remote `LanWakeBuddy` & server WAN WoL execute
        if let Some(cfg) = cluster {
            if !cfg.signaling_endpoint.trim().is_empty() {
                match Self::dispatch_via_signaling(
                    cfg,
                    requester_id,
                    plan,
                    &delegated_webhooks,
                    &mut events,
                    progress_tx.as_ref(),
                )
                .await
                {
                    Ok(()) => {}
                    Err(err) => emit(
                        &mut events,
                        WakeProgressEvent {
                            request_id,
                            target_device_id: plan.target_device_id.clone(),
                            stage: WakeStage::Failed,
                            detail: format!(
                                "Signaling server wake dispatch failed ({}): {}",
                                cfg.signaling_endpoint, err
                            ),
                            source: "signaling_server".to_string(),
                        },
                    ),
                }
            }
        }

        events
    }

    /// Registers an ephemeral wake controller with the signaling server, sends a wake request for
    /// the server-executable methods, and relays progress reports until the listen deadline.
    ///
    /// Connects to `cluster.signaling_endpoint` over TCP (3 s connect timeout), generates an
    /// ephemeral X25519 identity, and registers with role `ControllerClient` and device id
    /// `{requester_id}-wake`. Signaling frames are encrypted when `cluster_access_key` is set
    /// (an empty key is treated as absent). The server must answer with
    /// `RegisterAck { ok: true }` within 3 s. Smart-plug webhooks are excluded from
    /// `plan.methods` unless listed in `delegated_webhooks` (their local attempt failed), so
    /// locally-succeeded webhooks never travel to the server. Delegated entries are accepted only
    /// when a non-empty cluster access key is configured; without one this function refuses to
    /// proceed before any frame is written, so bearer tokens are never sent in cleartext. When
    /// allowed, delegated entries carry their bearer token only over the cluster-key-encrypted
    /// signaling connection for serverd to forward to an online LAN wake-buddy (never persisted).
    /// If nothing remains, the connection
    /// is dropped and `Ok(())` is returned after registration. Otherwise a
    /// `WakeHostRequest` is sent and `WakeProgressReport` messages are appended to `events` (and
    /// forwarded to `progress_tx`) with source `signaling_wake_buddy` until
    /// `WakeStage::HostServiceOnline`, `WakeStage::Failed`, a read error, or the deadline
    /// (`server_listen_secs` clamped to `1..=30`) is reached. Other message kinds are ignored.
    ///
    /// # Errors
    ///
    /// Returns an error when connecting or registering times out or fails, the server rejects or
    /// does not acknowledge registration, or writing the wake request fails.
    async fn dispatch_via_signaling(
        cluster: &ServerClusterConfig,
        requester_id: &str,
        plan: &WakeHostPlan,
        delegated_webhooks: &[WakeMethod],
        events: &mut Vec<WakeProgressEvent>,
        progress_tx: Option<&mpsc::UnboundedSender<WakeProgressEvent>>,
    ) -> AnyhowResult<()> {
        // Defense in depth: never let sensitive smart-plug credentials leave the client unless
        // signaling is protected by a real (non-empty after trimming) cluster access key.
        if !delegated_webhooks.is_empty() && !has_cluster_access_key(cluster) {
            bail!("refusing to delegate a smart-plug webhook without a cluster access key");
        }

        let mut stream = timeout(
            Duration::from_secs(3),
            TcpStream::connect(&cluster.signaling_endpoint),
        )
        .await
        .map_err(|_| anyhow!("connect timeout"))??;

        let ephemeral_id = DeviceIdentity::generate();
        let reg = SignalingMessage::Register {
            device_id: format!("{requester_id}-wake"),
            device_name: format!("{requester_id} (Wake Controller)"),
            role: DeviceRole::ControllerClient,
            cluster_key: cluster.cluster_access_key.clone(),
            public_key_x25519: ephemeral_id.public_bytes(),
            nat_type: NatType::PortRestrictedCone,
            candidates: Vec::new(),
            host_mac_addrs: Vec::new(),
        };
        let sig_key = cluster.cluster_access_key.as_deref();
        write_signaling_frame_auto(&mut stream, &reg, sig_key).await?;
        match timeout(
            Duration::from_secs(3),
            read_maybe_encrypted_signaling_frame(&mut stream, sig_key),
        )
        .await
        .map_err(|_| anyhow!("register ack timeout"))??
        {
            SignalingMessage::RegisterAck { ok: true, .. } => {}
            SignalingMessage::RegisterAck {
                ok: false, message, ..
            } => bail!("signaling rejected wake registration: {message}"),
            other => bail!("unexpected register response: {other:?}"),
        }

        // Strip every SmartPlugWebhook unless its local attempt failed and it was queued for
        // delegation. Locally-succeeded webhooks never leave the client, and each delegated
        // webhook is sent once so a smart plug is never toggled twice.
        let server_methods: Vec<WakeMethod> =
            server_dispatch_methods(&plan.methods, delegated_webhooks);
        if server_methods.is_empty() {
            return Ok(());
        }

        let req = SignalingMessage::WakeHostRequest {
            requester_id: format!("{requester_id}-wake"),
            target_device_id: plan.target_device_id.clone(),
            methods: server_methods,
        };
        write_signaling_frame_auto(&mut stream, &req, sig_key).await?;

        let listen_deadline = tokio::time::Instant::now()
            + Duration::from_secs(plan.server_listen_secs.clamp(1, 30));

        while tokio::time::Instant::now() < listen_deadline {
            let remaining = listen_deadline.saturating_duration_since(tokio::time::Instant::now());
            match timeout(
                remaining,
                read_maybe_encrypted_signaling_frame(&mut stream, sig_key),
            )
            .await
            {
                Ok(Ok(SignalingMessage::WakeProgressReport {
                    request_id,
                    target_device_id,
                    stage,
                    detail,
                })) => {
                    let ev = WakeProgressEvent {
                        request_id,
                        target_device_id,
                        stage,
                        detail,
                        source: "signaling_wake_buddy".to_string(),
                    };
                    if let Some(tx) = progress_tx {
                        let _ = tx.send(ev.clone());
                    }
                    events.push(ev);
                    if matches!(stage, WakeStage::HostServiceOnline | WakeStage::Failed) {
                        break;
                    }
                }
                Ok(Ok(_)) => continue,
                Ok(Err(_)) | Err(_) => break,
            }
        }

        Ok(())
    }
}

/// Returns `true` when `cluster` carries a non-empty cluster access key (after trimming).
///
/// A `None` or whitespace-only key cannot protect signaling frames, so sensitive
/// `SmartPlugWebhook` credentials must never be delegated in that case.
fn has_cluster_access_key(cluster: &ServerClusterConfig) -> bool {
    cluster
        .cluster_access_key
        .as_deref()
        .is_some_and(|key| !key.trim().is_empty())
}

/// Builds the method list carried by a `WakeHostRequest`.
///
/// All non-webhook methods from `plan_methods` are forwarded in order, followed by the
/// `SmartPlugWebhook` entries whose local execution failed (`delegated_webhooks`). Webhooks that
/// succeeded locally are never included, so a smart plug is neither double-toggled nor are
/// credentials sent to the signaling server for a webhook already handled on the LAN.
fn server_dispatch_methods(
    plan_methods: &[WakeMethod],
    delegated_webhooks: &[WakeMethod],
) -> Vec<WakeMethod> {
    let mut methods: Vec<WakeMethod> = plan_methods
        .iter()
        .filter(|m| !matches!(m, WakeMethod::SmartPlugWebhook { .. }))
        .cloned()
        .collect();
    methods.extend(
        delegated_webhooks
            .iter()
            .filter(|m| matches!(m, WakeMethod::SmartPlugWebhook { .. }))
            .cloned(),
    );
    methods
}

/// Minimal parsed HTTP URL for LAN SmartPlug / HomeAssistant / MQTT bridge webhooks.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedHttpUrl {
    /// Authority as written in the URL, sent verbatim as the HTTP `Host` header.
    host_header: String,
    /// `host:port` TCP target; port defaults to `80` when the authority has no colon.
    connect_target: String,
    /// Request path (including any query), defaulting to `/`.
    path: String,
}

/// Parses an `http://` webhook URL into a `ParsedHttpUrl`.
///
/// The URL is trimmed and split at the first `/` into authority and path (a missing path becomes
/// `/`). Only plain `http://` is accepted; a missing port is filled with `80`. Bracketed IPv6
/// literals must parse as IPv6 and may only be followed by the end of the authority or `:port`;
/// unbracketed authorities containing more than one colon are rejected.
///
/// # Errors
///
/// Returns an error for `https://` URLs, any other scheme, an empty authority, malformed or
/// unbracketed IPv6 hosts (for example `http://[::1]evil/x` or `http://::1`), or an invalid port.
fn parse_http_url(url: &str) -> AnyhowResult<ParsedHttpUrl> {
    let trimmed = url.trim();
    let rest = if let Some(s) = trimmed.strip_prefix("http://") {
        s
    } else if trimmed.starts_with("https://") {
        bail!(
            "HTTPS smart-plug webhooks should be routed through prismadesk-serverd or local HTTP HomeAssistant LAN endpoint"
        );
    } else {
        bail!("unsupported webhook URL scheme: {trimmed}");
    };

    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        bail!("empty host in webhook URL");
    }

    // Validate the authority strictly. Bracketed IPv6 literals must parse as IPv6 and may only
    // be followed by the end of the authority or `:port`; unbracketed authorities with more than
    // one colon (for example `http://::1`) are rejected instead of mis-parsed as host:port.
    let connect_target = if let Some(stripped) = authority.strip_prefix('[') {
        let end = stripped
            .find(']')
            .ok_or_else(|| anyhow!("unterminated IPv6 literal in webhook URL"))?;
        let host = &stripped[..end];
        if host.parse::<std::net::Ipv6Addr>().is_err() {
            bail!("invalid IPv6 host in webhook URL: {authority}");
        }
        let remainder = &stripped[end + 1..];
        let port = if remainder.is_empty() {
            80
        } else if let Some(port) = remainder.strip_prefix(':') {
            port.parse::<u16>()
                .map_err(|_| anyhow!("invalid port in webhook URL: {authority}"))?
        } else {
            bail!("invalid authority after IPv6 literal in webhook URL: {authority}");
        };
        format!("[{host}]:{port}")
    } else {
        if authority.contains('[') || authority.contains(']') {
            bail!("invalid host brackets in webhook URL: {authority}");
        }
        let colon_count = authority.matches(':').count();
        if colon_count > 1 {
            bail!("IPv6 webhook host must be wrapped in brackets: {authority}");
        }
        if let Some((host, port)) = authority.split_once(':') {
            if host.is_empty() {
                bail!("empty host in webhook URL");
            }
            port.parse::<u16>()
                .map_err(|_| anyhow!("invalid port in webhook URL: {authority}"))?;
            authority.to_string()
        } else {
            format!("{authority}:80")
        }
    };

    Ok(ParsedHttpUrl {
        host_header: authority.to_string(),
        connect_target,
        path: path.to_string(),
    })
}

/// Sends one HTTP/1.1 `POST` with a JSON body to a parsed LAN webhook endpoint.
///
/// Connects to `connect_target` with a 3 s timeout and writes a `Connection: close` request
/// with `Content-Type: application/json`, `Content-Length`, and an `Authorization: Bearer`
/// header when `bearer_token` is `Some` and non-empty. Reads at most 512 response bytes with a
/// 3 s timeout, inspects only the first line, and treats it as success when it contains `" 2"`,
/// returning that status line. An empty read is treated as `HTTP/1.1 200 OK`.
///
/// # Errors
///
/// Returns an error on connect timeout or failure, write or read failure, response timeout, or
/// a non-2xx status line.
async fn send_http_json_post(
    parsed: &ParsedHttpUrl,
    bearer_token: Option<&str>,
    json_body: &str,
) -> AnyhowResult<String> {
    let mut stream = timeout(
        Duration::from_secs(3),
        TcpStream::connect(&parsed.connect_target),
    )
    .await
    .map_err(|_| anyhow!("timeout connecting to {}", parsed.connect_target))??;

    let mut req = format!(
        "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        parsed.path,
        parsed.host_header,
        json_body.len()
    );
    if let Some(token) = bearer_token {
        if !token.is_empty() {
            req.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
    }
    req.push_str("\r\n");
    req.push_str(json_body);

    stream.write_all(req.as_bytes()).await?;
    stream.flush().await?;

    let mut resp = vec![0u8; 512];
    let n = timeout(Duration::from_secs(3), stream.read(&mut resp))
        .await
        .map_err(|_| anyhow!("timeout reading webhook HTTP response"))??;

    let first_line = String::from_utf8_lossy(&resp[..n])
        .lines()
        .next()
        .unwrap_or("HTTP/1.1 200 OK")
        .to_string();

    if first_line.contains(" 2") {
        Ok(first_line)
    } else {
        bail!("non-2xx webhook response: {first_line}")
    }
}

/// Executes a local LAN Smart Plug / HomeAssistant / MQTT HTTP Bridge webhook.
///
/// For `HomeAssistantRest` with a root path (`/`), the request path is replaced with
/// `/api/services/switch/turn_off` or `/api/services/switch/turn_on`; other providers and
/// explicit paths use `endpoint_url` as given. When `power_cycle_if_needed` is true, an `off`
/// request is sent first (its failure is ignored), followed by a 500 ms delay, before the `on`
/// request. Returns the HTTP status line of the final `on` request.
///
/// # Errors
///
/// Returns an error when the URL cannot be parsed or the final `on` HTTP request fails.
pub async fn execute_smart_plug_webhook(
    provider: WebhookProvider,
    endpoint_url: &str,
    bearer_token: Option<&str>,
    entity_or_topic: &str,
    power_cycle_if_needed: bool,
) -> AnyhowResult<String> {
    let parsed = parse_http_url(endpoint_url)?;

    if power_cycle_if_needed {
        let mut off_parsed = parsed.clone();
        if provider == WebhookProvider::HomeAssistantRest && off_parsed.path == "/" {
            off_parsed.path = "/api/services/switch/turn_off".into();
        }
        let off_body = build_webhook_payload(provider, entity_or_topic, "off");
        // Best-effort power-off; failure is ignored so the following power-on still runs.
        let _ = send_http_json_post(&off_parsed, bearer_token, &off_body).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    let mut on_parsed = parsed;
    if provider == WebhookProvider::HomeAssistantRest && on_parsed.path == "/" {
        on_parsed.path = "/api/services/switch/turn_on".into();
    }
    let on_body = build_webhook_payload(provider, entity_or_topic, "on");
    send_http_json_post(&on_parsed, bearer_token, &on_body).await
}

/// Builds the provider-specific JSON body for a webhook request.
///
/// `HomeAssistantRest` sends `{"entity_id": ...}` (the `/api/services/switch/turn_on|turn_off`
/// endpoint rejects the extra `state` field with HTTP 400); `MqttBrokerHttpBridge` sends
/// `{"topic": ..., "payload": state.to_uppercase()}`; `GenericJsonPost` sends
/// `{"target": ..., "power": state}`.
fn build_webhook_payload(provider: WebhookProvider, entity_or_topic: &str, state: &str) -> String {
    match provider {
        WebhookProvider::HomeAssistantRest => {
            let _ = state;
            serde_json::json!({"entity_id": entity_or_topic}).to_string()
        }
        WebhookProvider::MqttBrokerHttpBridge => {
            serde_json::json!({
                "topic": entity_or_topic,
                "payload": state.to_uppercase()
            })
            .to_string()
        }
        WebhookProvider::GenericJsonPost => {
            serde_json::json!({
                "target": entity_or_topic,
                "power": state
            })
            .to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_assistant_payload_omits_invalid_state_field() {
        let body = build_webhook_payload(
            WebhookProvider::HomeAssistantRest,
            "switch.prismadesk_pc",
            "on",
        );
        assert_eq!(body, r#"{"entity_id":"switch.prismadesk_pc"}"#);
        assert!(!body.contains("\"state\""));
    }

    #[test]
    fn mqtt_bridge_and_generic_payloads_unchanged() {
        let mqtt: serde_json::Value = serde_json::from_str(&build_webhook_payload(
            WebhookProvider::MqttBrokerHttpBridge,
            "home/pc/power",
            "off",
        ))
        .expect("mqtt json");
        assert_eq!(mqtt["topic"], "home/pc/power");
        assert_eq!(mqtt["payload"], "OFF");

        let generic: serde_json::Value = serde_json::from_str(&build_webhook_payload(
            WebhookProvider::GenericJsonPost,
            "plug-1",
            "on",
        ))
        .expect("generic json");
        assert_eq!(generic["target"], "plug-1");
        assert_eq!(generic["power"], "on");
    }

    #[test]
    fn server_dispatch_methods_strips_local_success_and_keeps_delegated_webhooks() {
        let webhook = WakeMethod::SmartPlugWebhook {
            provider: WebhookProvider::HomeAssistantRest,
            endpoint_url: "http://ha.local:8123".to_string(),
            bearer_token: Some("secret-token".to_string()),
            entity_or_topic: "switch.pc".to_string(),
            power_cycle_if_needed: true,
        };
        let plan_methods = vec![
            WakeMethod::WanDirectWol {
                ddns_host: "ddns.example.com".to_string(),
                port: 9,
                target_mac: [0xAA; 6],
            },
            webhook.clone(),
        ];

        // Local success (nothing delegated): the webhook and its bearer token never leave the
        // client; only the non-webhook methods are forwarded.
        let stripped = server_dispatch_methods(&plan_methods, &[]);
        assert_eq!(stripped.len(), 1);
        assert!(matches!(stripped[0], WakeMethod::WanDirectWol { .. }));
        assert!(
            !stripped
                .iter()
                .any(|m| matches!(m, WakeMethod::SmartPlugWebhook { .. }))
        );

        // Local failure: the failed webhook is appended after the other methods unchanged.
        let forwarded = server_dispatch_methods(&plan_methods, std::slice::from_ref(&webhook));
        assert_eq!(forwarded.len(), 2);
        assert!(matches!(forwarded[0], WakeMethod::WanDirectWol { .. }));
        assert_eq!(forwarded[1], webhook);
    }

    #[tokio::test]
    async fn failed_local_webhook_is_delegated_through_signaling() {
        use tokio::net::TcpListener;

        const CLUSTER_KEY: &str = "wake-test-cluster-key";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let signaling_addr = listener.local_addr().unwrap();
        let (methods_tx, mut methods_rx) = mpsc::channel(1);

        let server = tokio::spawn(async move {
            let (mut stream, peer_addr) = listener.accept().await.unwrap();
            let key = Some(CLUSTER_KEY);
            match read_maybe_encrypted_signaling_frame(&mut stream, key)
                .await
                .unwrap()
            {
                SignalingMessage::Register { role, .. } => {
                    assert_eq!(role, DeviceRole::ControllerClient)
                }
                other => panic!("expected Register, got {other:?}"),
            }
            write_signaling_frame_auto(
                &mut stream,
                &SignalingMessage::RegisterAck {
                    ok: true,
                    observed_ip: peer_addr,
                    message: "registered".to_string(),
                },
                key,
            )
            .await
            .unwrap();
            match read_maybe_encrypted_signaling_frame(&mut stream, key)
                .await
                .unwrap()
            {
                SignalingMessage::WakeHostRequest {
                    requester_id,
                    target_device_id,
                    methods,
                } => {
                    assert_eq!(requester_id, "requester-wake");
                    assert_eq!(target_device_id, "host-rtx5070ti");
                    let _ = methods_tx.send(methods).await;
                    write_signaling_frame_auto(
                        &mut stream,
                        &SignalingMessage::WakeProgressReport {
                            request_id: 1,
                            target_device_id: "host-rtx5070ti".to_string(),
                            stage: WakeStage::HostServiceOnline,
                            detail: "host registered".to_string(),
                        },
                        key,
                    )
                    .await
                    .unwrap();
                }
                other => panic!("expected WakeHostRequest, got {other:?}"),
            }
            // Wait for the client to close the connection after HostServiceOnline.
            let _ = read_maybe_encrypted_signaling_frame(&mut stream, key).await;
        });

        // Reserve a loopback port, then drop the listener so the local webhook attempt fails
        // immediately with connection refused instead of waiting for a timeout.
        let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed_listener.local_addr().unwrap();
        drop(closed_listener);

        let cluster = ServerClusterConfig {
            signaling_endpoint: signaling_addr.to_string(),
            stun_primary: "127.0.0.1:21117".to_string(),
            stun_secondary: "127.0.0.1:21118".to_string(),
            relay_nodes: vec![],
            cluster_access_key: Some(CLUSTER_KEY.to_string()),
        };
        let plan = WakeHostPlan {
            target_device_id: "host-rtx5070ti".to_string(),
            methods: vec![WakeMethod::SmartPlugWebhook {
                provider: WebhookProvider::GenericJsonPost,
                endpoint_url: format!("http://{closed_addr}/plug"),
                bearer_token: Some("ha-secret-token".to_string()),
                entity_or_topic: "plug-1".to_string(),
                power_cycle_if_needed: false,
            }],
            server_listen_secs: 1,
        };

        let events = WakeClient::execute_wake_plan(Some(&cluster), "requester", &plan, None).await;
        let methods = tokio::time::timeout(Duration::from_secs(5), methods_rx.recv())
            .await
            .expect("WakeHostRequest within timeout")
            .expect("methods");
        assert_eq!(
            methods, plan.methods,
            "failed local webhook must be delegated unchanged"
        );
        assert!(
            !events
                .iter()
                .any(|e| e.source == "client_webhook" && e.stage == WakeStage::Failed),
            "delegated webhook must not pre-report a terminal local failure: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| e.source == "signaling_wake_buddy"
                    && e.stage == WakeStage::HostServiceOnline),
            "expected server progress event, got {events:?}"
        );
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("mock signaling server finished")
            .unwrap();
    }

    #[tokio::test]
    async fn locally_succeeded_webhook_is_not_sent_to_signaling_server() {
        use tokio::net::{TcpListener, UdpSocket};

        const CLUSTER_KEY: &str = "wake-test-cluster-key";
        // Loopback UDP listener so the opportunistic LAN WoL send succeeds without a network.
        let wol_listener = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let wol_port = wol_listener.local_addr().unwrap().port();

        // Local mock webhook endpoint that answers 200 OK.
        let webhook_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let webhook_addr = webhook_listener.local_addr().unwrap();
        let webhook_task = tokio::spawn(async move {
            let (mut sock, _) = webhook_listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await.unwrap();
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK")
                .await;
        });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let signaling_addr = listener.local_addr().unwrap();
        let (methods_tx, mut methods_rx) = mpsc::channel(1);
        let server = tokio::spawn(async move {
            let (mut stream, peer_addr) = listener.accept().await.unwrap();
            let key = Some(CLUSTER_KEY);
            let reg = read_maybe_encrypted_signaling_frame(&mut stream, key)
                .await
                .unwrap();
            assert!(matches!(reg, SignalingMessage::Register { .. }));
            write_signaling_frame_auto(
                &mut stream,
                &SignalingMessage::RegisterAck {
                    ok: true,
                    observed_ip: peer_addr,
                    message: "registered".to_string(),
                },
                key,
            )
            .await
            .unwrap();
            let methods = match read_maybe_encrypted_signaling_frame(&mut stream, key)
                .await
                .unwrap()
            {
                SignalingMessage::WakeHostRequest { methods, .. } => methods,
                other => panic!("expected WakeHostRequest, got {other:?}"),
            };
            let _ = methods_tx.send(methods).await;
            write_signaling_frame_auto(
                &mut stream,
                &SignalingMessage::WakeProgressReport {
                    request_id: 1,
                    target_device_id: "host-rtx5070ti".to_string(),
                    stage: WakeStage::HostServiceOnline,
                    detail: "host registered".to_string(),
                },
                key,
            )
            .await
            .unwrap();
            let _ = read_maybe_encrypted_signaling_frame(&mut stream, key).await;
        });

        let cluster = ServerClusterConfig {
            signaling_endpoint: signaling_addr.to_string(),
            stun_primary: "127.0.0.1:21117".to_string(),
            stun_secondary: "127.0.0.1:21118".to_string(),
            relay_nodes: vec![],
            cluster_access_key: Some(CLUSTER_KEY.to_string()),
        };
        let plan = WakeHostPlan {
            target_device_id: "host-rtx5070ti".to_string(),
            methods: vec![
                WakeMethod::LanWakeBuddy {
                    buddy_device_id: "openwrt-buddy".to_string(),
                    target_mac: [0xAA, 0xBB, 0xCC, 0x11, 0x22, 0x33],
                    broadcast_ip: "127.0.0.1".to_string(),
                    wol_port,
                },
                WakeMethod::SmartPlugWebhook {
                    provider: WebhookProvider::HomeAssistantRest,
                    endpoint_url: format!("http://{webhook_addr}"),
                    bearer_token: Some("local-only-token".to_string()),
                    entity_or_topic: "switch.pc".to_string(),
                    power_cycle_if_needed: false,
                },
            ],
            server_listen_secs: 1,
        };

        let events = WakeClient::execute_wake_plan(Some(&cluster), "requester", &plan, None).await;
        let methods = tokio::time::timeout(Duration::from_secs(5), methods_rx.recv())
            .await
            .expect("WakeHostRequest within timeout")
            .expect("methods");
        assert_eq!(
            methods.len(),
            1,
            "only the non-webhook method is forwarded: {methods:?}"
        );
        assert!(matches!(methods[0], WakeMethod::LanWakeBuddy { .. }));
        assert!(
            !methods
                .iter()
                .any(|m| matches!(m, WakeMethod::SmartPlugWebhook { .. })),
            "locally succeeded webhook must not be forwarded: {methods:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| e.source == "client_webhook" && e.stage == WakeStage::WebhookTriggered),
            "expected local WebhookTriggered event, got {events:?}"
        );

        webhook_task.await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("mock signaling server finished")
            .unwrap();
    }

    #[test]
    fn parse_http_url_rejects_malformed_ipv6_and_keeps_bracketed_literals() {
        for bad in [
            "http://[::1]evil/x",
            "http://[::1]:8080evil/x",
            "http://[::1]x",
            "http://::1",
            "http://::1/x",
            "http://2001:db8::1/x",
            "http://[::1",
            "http://[]:8080",
            "http://[not-ipv6]:80/",
            "http://[::1]:/x",
            "http://[::1]:99999/x",
            "http://:8080/x",
        ] {
            assert!(parse_http_url(bad).is_err(), "{bad} must be rejected");
        }

        let parsed = parse_http_url("http://[::1]:8080/hook?x=1").expect("parse");
        assert_eq!(parsed.host_header, "[::1]:8080");
        assert_eq!(parsed.connect_target, "[::1]:8080");
        assert_eq!(parsed.path, "/hook?x=1");

        let parsed = parse_http_url("http://[2001:db8::1]/hook").expect("parse");
        assert_eq!(parsed.host_header, "[2001:db8::1]");
        assert_eq!(parsed.connect_target, "[2001:db8::1]:80");

        let parsed = parse_http_url("http://192.168.1.10:8123/api").expect("parse");
        assert_eq!(parsed.host_header, "192.168.1.10:8123");
        assert_eq!(parsed.connect_target, "192.168.1.10:8123");

        let parsed = parse_http_url("http://ha.local/").expect("parse");
        assert_eq!(parsed.host_header, "ha.local");
        assert_eq!(parsed.connect_target, "ha.local:80");
    }

    #[test]
    fn generic_json_post_uses_target_power_payload() {
        for state in ["on", "off"] {
            let body = build_webhook_payload(WebhookProvider::GenericJsonPost, "plug-1", state);
            let value: serde_json::Value = serde_json::from_str(&body).expect("generic json");
            assert_eq!(value["target"], "plug-1");
            assert_eq!(value["power"], state);
            assert!(
                value.get("entity_id").is_none(),
                "legacy field leaked: {body}"
            );
            assert!(value.get("action").is_none(), "legacy field leaked: {body}");
        }
    }

    #[tokio::test]
    async fn failed_local_webhook_without_cluster_key_stays_local_and_is_not_sent() {
        use tokio::net::{TcpListener, UdpSocket};

        for (label, cluster_key) in [("none", None), ("blank", Some("   ".to_string()))] {
            let wol_listener = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let wol_port = wol_listener.local_addr().unwrap().port();

            // Reserve a loopback port, then drop the listener so the local webhook attempt fails
            // immediately with connection refused.
            let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let closed_addr = closed_listener.local_addr().unwrap();
            drop(closed_listener);

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let signaling_addr = listener.local_addr().unwrap();
            let (methods_tx, mut methods_rx) = mpsc::channel(1);
            let server_key = cluster_key.clone();
            let server = tokio::spawn(async move {
                let (mut stream, peer_addr) = listener.accept().await.unwrap();
                match read_maybe_encrypted_signaling_frame(&mut stream, server_key.as_deref())
                    .await
                    .unwrap()
                {
                    SignalingMessage::Register { .. } => {}
                    other => panic!("expected Register, got {other:?}"),
                }
                write_signaling_frame_auto(
                    &mut stream,
                    &SignalingMessage::RegisterAck {
                        ok: true,
                        observed_ip: peer_addr,
                        message: "registered".to_string(),
                    },
                    server_key.as_deref(),
                )
                .await
                .unwrap();
                match read_maybe_encrypted_signaling_frame(&mut stream, server_key.as_deref())
                    .await
                    .unwrap()
                {
                    SignalingMessage::WakeHostRequest { methods, .. } => {
                        let _ = methods_tx.send(methods).await;
                        write_signaling_frame_auto(
                            &mut stream,
                            &SignalingMessage::WakeProgressReport {
                                request_id: 1,
                                target_device_id: "host-rtx5070ti".to_string(),
                                stage: WakeStage::HostServiceOnline,
                                detail: "host registered".to_string(),
                            },
                            server_key.as_deref(),
                        )
                        .await
                        .unwrap();
                    }
                    other => panic!("expected WakeHostRequest, got {other:?}"),
                }
                let _ =
                    read_maybe_encrypted_signaling_frame(&mut stream, server_key.as_deref()).await;
            });

            let cluster = ServerClusterConfig {
                signaling_endpoint: signaling_addr.to_string(),
                stun_primary: "127.0.0.1:21117".to_string(),
                stun_secondary: "127.0.0.1:21118".to_string(),
                relay_nodes: vec![],
                cluster_access_key: cluster_key,
            };
            let plan = WakeHostPlan {
                target_device_id: "host-rtx5070ti".to_string(),
                methods: vec![
                    WakeMethod::LanWakeBuddy {
                        buddy_device_id: "openwrt-buddy".to_string(),
                        target_mac: [0xAA, 0xBB, 0xCC, 0x11, 0x22, 0x33],
                        broadcast_ip: "127.0.0.1".to_string(),
                        wol_port,
                    },
                    WakeMethod::SmartPlugWebhook {
                        provider: WebhookProvider::GenericJsonPost,
                        endpoint_url: format!("http://{closed_addr}/plug"),
                        bearer_token: Some("secret-must-not-leak".to_string()),
                        entity_or_topic: "plug-1".to_string(),
                        power_cycle_if_needed: false,
                    },
                ],
                server_listen_secs: 1,
            };

            let events =
                WakeClient::execute_wake_plan(Some(&cluster), "requester", &plan, None).await;
            let methods = tokio::time::timeout(Duration::from_secs(5), methods_rx.recv())
                .await
                .expect("WakeHostRequest within timeout")
                .expect("methods");
            assert_eq!(
                methods.len(),
                1,
                "[{label}] only LanWakeBuddy may be forwarded: {methods:?}"
            );
            assert!(matches!(methods[0], WakeMethod::LanWakeBuddy { .. }));
            assert!(
                !methods
                    .iter()
                    .any(|m| matches!(m, WakeMethod::SmartPlugWebhook { .. })),
                "[{label}] failed webhook without a cluster key must never be delegated: {methods:?}"
            );
            assert!(
                events
                    .iter()
                    .any(|e| e.source == "client_webhook" && e.stage == WakeStage::Failed),
                "[{label}] expected local client_webhook Failed event, got {events:?}"
            );
            assert!(
                !events.iter().any(|e| e.source == "client_webhook"
                    && e.stage == WakeStage::WebhookTriggered),
                "[{label}] webhook must not be reported triggered: {events:?}"
            );
            assert!(
                events.iter().any(|e| e.source == "signaling_wake_buddy"
                    && e.stage == WakeStage::HostServiceOnline),
                "[{label}] expected server progress event, got {events:?}"
            );
            tokio::time::timeout(Duration::from_secs(5), server)
                .await
                .expect("mock signaling server finished")
                .unwrap();
            drop(wol_listener);
        }
    }
}
