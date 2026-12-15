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
    pub request_id: u64,
    pub target_device_id: String,
    pub stage: WakeStage,
    pub detail: String,
    pub source: String,
}

/// Request payload used by both Rust callers and C-FFI JSON API to trigger 3-in-1 Remote Power-On.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeHostPlan {
    pub target_device_id: String,
    pub methods: Vec<WakeMethod>,
    /// Maximum seconds to wait for `WakeProgressReport` updates from `prismadesk-serverd` / `LanWakeBuddy`.
    #[serde(default = "default_server_listen_secs")]
    pub server_listen_secs: u64,
}

fn default_server_listen_secs() -> u64 {
    6
}

/// 3-in-1 Remote Power-On client orchestrator:
/// 1. Dispatches `SignalingMessage::WakeHostRequest` to `prismadesk-serverd` (triggering `LanWakeBuddy` & server WAN WoL).
/// 2. Fires direct client-side `send_wol_magic_packet` for `WanDirectWol` and opportunistic LAN broadcast for `LanWakeBuddy`.
/// 3. Executes local `SmartPlugWebhook` (HomeAssistant / MQTT HTTP bridge / Generic JSON POST) when configured on client LAN.
pub struct WakeClient;

impl WakeClient {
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
    host_header: String,
    connect_target: String,
    path: String,
}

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
