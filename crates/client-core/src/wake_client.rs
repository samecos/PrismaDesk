//! Wake-on-LAN and smart-plug orchestration for cold-boot remote power-on.
//!
//! [`WakeClient::execute_wake_plan`] runs the client half of the 3-in-1 Remote Power-On flow:
//! direct WAN WoL packets, opportunistic LAN WoL broadcasts, local HTTP smart-plug webhooks, and
//! a signaling-server dispatch that asks `prismadesk-serverd` to trigger remote `LanWakeBuddy`
//! nodes and server-side WAN WoL. Progress is reported as [`WakeProgressEvent`] values both
//! through an optional unbounded channel and as the returned vector.
//!
//! Smart-plug bearer tokens stay on the client: `WakeMethod::SmartPlugWebhook` entries are
//! executed locally and stripped before any `WakeHostRequest` is sent to the signaling server.
//! Webhook requests use plain HTTP/1.1 and reject `https://` URLs. The module keeps no global
//! state and all public entry points are async and require a Tokio runtime.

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
    /// Wake methods to execute; local methods run in order and server-capable methods are
    /// forwarded to the signaling server in the same order.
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
///    JSON POST) when configured on the client LAN.
pub struct WakeClient;

impl WakeClient {
    /// Executes a wake plan and returns every progress event it emitted.
    ///
    /// Local methods (`WanDirectWol`, `LanWakeBuddy`, `SmartPlugWebhook`) run first, one by one,
    /// with each failure reported as a `WakeStage::Failed` event without stopping later methods.
    /// When `cluster` is `Some` with a non-empty `signaling_endpoint`, the non-local methods are
    /// then registered and dispatched through the signaling server, and server progress is
    /// appended until the host service comes online, a failure is reported, or the listen
    /// deadline expires. `requester_id` is used to build the signaling device id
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
                        Err(err) => emit(
                            &mut events,
                            WakeProgressEvent {
                                request_id,
                                target_device_id: plan.target_device_id.clone(),
                                stage: WakeStage::Failed,
                                detail: format!("SmartPlug webhook failed: {err}"),
                                source: "client_webhook".to_string(),
                            },
                        ),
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
    /// `{requester_id}-wake`. Signaling frames are encrypted when `cluster_access_key` is set.
    /// The server must answer with `RegisterAck { ok: true }` within 3 s. `SmartPlugWebhook`
    /// entries are filtered out so bearer tokens never leave the client; if nothing remains, the
    /// connection is dropped and `Ok(())` is returned after registration. Otherwise a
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
        events: &mut Vec<WakeProgressEvent>,
        progress_tx: Option<&mpsc::UnboundedSender<WakeProgressEvent>>,
    ) -> AnyhowResult<()> {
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

        // Filter out local-only SmartPlugWebhook so bearer tokens never leave the client device
        // and serverd only orchestrates LanWakeBuddy + WanDirectWol.
        let server_methods: Vec<WakeMethod> = plan
            .methods
            .iter()
            .filter(|m| !matches!(m, WakeMethod::SmartPlugWebhook { .. }))
            .cloned()
            .collect();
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
/// `/`). Only plain `http://` is accepted; a missing port is filled with `80`.
///
/// # Errors
///
/// Returns an error for `https://` URLs, any other scheme, or an empty authority.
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

    let connect_target = if authority.contains(':') {
        authority.to_string()
    } else {
        format!("{authority}:80")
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
/// `HomeAssistantRest` sends `{"entity_id": ..., "state": state}`; `MqttBrokerHttpBridge` sends
/// `{"topic": ..., "payload": state.to_uppercase()}`; `GenericJsonPost` sends
/// `{"target": ..., "power": state}`.
fn build_webhook_payload(provider: WebhookProvider, entity_or_topic: &str, state: &str) -> String {
    match provider {
        WebhookProvider::HomeAssistantRest => {
            serde_json::json!({
                "entity_id": entity_or_topic,
                "state": state
            })
            .to_string()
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
