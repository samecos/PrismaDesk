//! Integration tests for the wake-buddy smart-plug webhook delegation path.
//!
//! These tests drive a real `WakeBuddy` against an in-process `MockServer` signaling endpoint
//! and a local loopback mock HTTP server, so no `serverd` instance or external network is
//! required. They cover `BuddyExecuteWebhook` execution for HomeAssistant and MQTT HTTP bridge
//! providers, the `WakeProgressReport` stage/detail shape, and `Failed` reports when the endpoint
//! answers HTTP 500 or refuses the connection.

use std::net::SocketAddr;
use std::time::Duration;

use prismadesk_net::{read_signaling_frame, write_signaling_frame};
use prismadesk_proto::{DeviceRole, SignalingMessage, WakeStage, WebhookProvider};
use prismadesk_wake_buddy::{BuddyConfig, BuddyWebhookCommand, WakeBuddy, execute_webhook_command};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};

/// Per-operation timeout for mock signaling frame reads so a missing reply fails the test promptly
/// instead of hanging the suite.
const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Mock `prismadesk-serverd` signaling endpoint for a single buddy connection.
///
/// Accepts one TCP connection, asserts the buddy's `Register`, answers with `RegisterAck`, pushes
/// the supplied `BuddyExecuteWebhook`, then forwards every frame the buddy sends into a channel.
struct MockServer {
    addr: SocketAddr,
    frames: mpsc::Receiver<SignalingMessage>,
    handle: tokio::task::JoinHandle<()>,
}

impl MockServer {
    /// Binds an ephemeral loopback listener, spawns the mock server task, and pushes
    /// `buddy_execute` immediately after `RegisterAck`.
    ///
    /// # Panics
    ///
    /// Panics if the listener cannot bind or its address cannot be read.
    async fn start(buddy_execute: SignalingMessage) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock server");
        let addr = listener.local_addr().expect("mock addr");
        let (tx, frames) = mpsc::channel::<SignalingMessage>(32);

        let handle = tokio::spawn(async move {
            let (stream, peer_addr) = listener.accept().await.expect("accept buddy");
            let (mut reader, mut writer): (OwnedReadHalf, OwnedWriteHalf) = stream.into_split();

            let register = read_signaling_frame(&mut reader)
                .await
                .expect("read Register");
            match &register {
                SignalingMessage::Register {
                    device_id, role, ..
                } => {
                    assert_eq!(*role, DeviceRole::LanWakeBuddy);
                    assert_eq!(device_id, "openwrt-buddy");
                }
                other => panic!("expected Register, got {other:?}"),
            }
            write_signaling_frame(
                &mut writer,
                &SignalingMessage::RegisterAck {
                    ok: true,
                    observed_ip: peer_addr,
                    message: "registered".to_string(),
                },
            )
            .await
            .expect("write RegisterAck");

            write_signaling_frame(&mut writer, &buddy_execute)
                .await
                .expect("write BuddyExecuteWebhook");

            loop {
                match read_signaling_frame(&mut reader).await {
                    Ok(msg) => {
                        if tx.send(msg).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            frames,
            handle,
        }
    }

    /// Waits up to [`IO_TIMEOUT`] for the next frame sent by the buddy.
    ///
    /// # Panics
    ///
    /// Panics if no frame arrives in time or the server task has closed the channel.
    async fn next_frame(&mut self) -> SignalingMessage {
        tokio::time::timeout(IO_TIMEOUT, self.frames.recv())
            .await
            .expect("buddy frame within timeout")
            .expect("buddy frame")
    }

    /// Returns the next frame that is not a periodic `Heartbeat`.
    async fn next_report(&mut self) -> SignalingMessage {
        loop {
            match self.next_frame().await {
                SignalingMessage::Heartbeat { .. } => continue,
                other => return other,
            }
        }
    }
}

/// Local HTTP/1.1 mock server that captures one raw request per accepted connection.
struct MockHttpServer {
    addr: SocketAddr,
    requests: mpsc::Receiver<String>,
    handle: tokio::task::JoinHandle<()>,
}

impl MockHttpServer {
    /// Binds an ephemeral loopback listener that answers every request with `status_line` and a
    /// `{}` JSON body.
    async fn start(status_line: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock http");
        let addr = listener.local_addr().expect("addr");
        let (tx, requests) = mpsc::channel::<String>(16);

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _peer)) = listener.accept().await else {
                    break;
                };
                let tx = tx.clone();
                tokio::spawn(async move {
                    let raw = read_request(&mut stream).await;
                    let _ = tx.send(raw).await;
                    let body = b"{}";
                    let response = format!(
                        "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.write_all(body).await;
                    let _ = stream.flush().await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        Self {
            addr,
            requests,
            handle,
        }
    }

    /// Returns the mock server's base URL (`http://<addr>`) without a trailing slash.
    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Waits up to [`IO_TIMEOUT`] for the next captured raw HTTP request.
    async fn next_request(&mut self) -> String {
        tokio::time::timeout(IO_TIMEOUT, self.requests.recv())
            .await
            .expect("HTTP request within timeout")
            .expect("request")
    }
}

/// Reads one HTTP/1.1 request until the header block and declared `Content-Length` body arrive
/// (or the peer closes), returning the raw request decoded lossily as UTF-8.
async fn read_request(stream: &mut TcpStream) -> String {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let n = stream.read(&mut chunk).await.expect("read request");
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&raw[..pos]).to_ascii_lowercase();
            let content_length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if raw.len() >= pos + 4 + content_length {
                break;
            }
        }
    }
    String::from_utf8_lossy(&raw).to_string()
}

/// Verifies that `BuddyExecuteWebhook` for HomeAssistant posts to
/// `/api/services/switch/turn_on` with the bearer token and `{"entity_id":...}` body, and that
/// the buddy reports `WakeStage::WebhookTriggered` with provider/entity/status detail.
///
/// A failure means the buddy cannot execute delegated HomeAssistant webhooks or misreports them.
#[tokio::test]
async fn buddy_executes_home_assistant_webhook_and_reports_triggered() {
    let mut http = MockHttpServer::start("HTTP/1.1 200 OK").await;
    let base_url = http.base_url();

    let mut server = MockServer::start(SignalingMessage::BuddyExecuteWebhook {
        request_id: 0x5151,
        target_device_id: "host-rtx5070ti".to_string(),
        provider: WebhookProvider::HomeAssistantRest,
        endpoint_url: base_url,
        bearer_token: Some("ha-secret-token".to_string()),
        entity_or_topic: "switch.pc".to_string(),
        power_cycle_if_needed: false,
    })
    .await;

    let buddy = WakeBuddy::new(BuddyConfig {
        server_endpoint: server.addr.to_string(),
        device_id: "openwrt-buddy".to_string(),
        device_name: "OpenWrt Router".to_string(),
        heartbeat_interval: Duration::from_secs(30),
        ..BuddyConfig::default()
    });

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let buddy_task = tokio::spawn(async move { buddy.serve_once(shutdown_rx).await });

    let request = http.next_request().await;
    assert!(
        request.starts_with("POST /api/services/switch/turn_on HTTP/1.1"),
        "{request}"
    );
    assert!(
        request.contains("Authorization: Bearer ha-secret-token"),
        "{request}"
    );
    assert!(
        request.contains(r#"{"entity_id":"switch.pc"}"#),
        "{request}"
    );

    match server.next_report().await {
        SignalingMessage::WakeProgressReport {
            request_id,
            target_device_id,
            stage,
            detail,
        } => {
            assert_eq!(request_id, 0x5151);
            assert_eq!(target_device_id, "host-rtx5070ti");
            assert_eq!(stage, WakeStage::WebhookTriggered);
            assert!(detail.contains("HomeAssistantRest"), "detail: {detail}");
            assert!(detail.contains("switch.pc"), "detail: {detail}");
            assert!(detail.contains("HTTP 200"), "detail: {detail}");
        }
        other => panic!("expected WebhookTriggered report, got {other:?}"),
    }

    let _ = shutdown_tx.send(true);
    buddy_task
        .await
        .expect("buddy task")
        .expect("buddy serve_once");
    server.handle.abort();
    http.handle.abort();
}

/// Verifies that `BuddyExecuteWebhook` for an MQTT HTTP bridge posts
/// `{"topic":...,"payload":"ON"}` to the endpoint unchanged and reports `WebhookTriggered` with
/// the returned HTTP 202 status.
///
/// A failure means the buddy gateway-provider payload or report detail regressed.
#[tokio::test]
async fn buddy_executes_mqtt_bridge_webhook_and_reports_triggered() {
    let mut http = MockHttpServer::start("HTTP/1.1 202 Accepted").await;
    let endpoint_url = format!("{}/publish", http.base_url());

    let mut server = MockServer::start(SignalingMessage::BuddyExecuteWebhook {
        request_id: 0x6262,
        target_device_id: "host-rtx5070ti".to_string(),
        provider: WebhookProvider::MqttBrokerHttpBridge,
        endpoint_url,
        bearer_token: None,
        entity_or_topic: "home/office/pc/power".to_string(),
        power_cycle_if_needed: false,
    })
    .await;

    let buddy = WakeBuddy::new(BuddyConfig {
        server_endpoint: server.addr.to_string(),
        device_id: "openwrt-buddy".to_string(),
        device_name: "OpenWrt Router".to_string(),
        heartbeat_interval: Duration::from_secs(30),
        ..BuddyConfig::default()
    });

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let buddy_task = tokio::spawn(async move { buddy.serve_once(shutdown_rx).await });

    let request = http.next_request().await;
    assert!(request.starts_with("POST /publish HTTP/1.1"), "{request}");
    assert!(
        request.contains(r#"{"topic":"home/office/pc/power","payload":"ON"}"#),
        "{request}"
    );

    match server.next_report().await {
        SignalingMessage::WakeProgressReport {
            request_id,
            stage,
            detail,
            ..
        } => {
            assert_eq!(request_id, 0x6262);
            assert_eq!(stage, WakeStage::WebhookTriggered);
            assert!(detail.contains("MqttBrokerHttpBridge"), "detail: {detail}");
            assert!(detail.contains("home/office/pc/power"), "detail: {detail}");
            assert!(detail.contains("HTTP 202"), "detail: {detail}");
        }
        other => panic!("expected WebhookTriggered report, got {other:?}"),
    }

    let _ = shutdown_tx.send(true);
    buddy_task
        .await
        .expect("buddy task")
        .expect("buddy serve_once");
    server.handle.abort();
    http.handle.abort();
}

/// Verifies that a delegated `GenericJsonPost` command posts `{"target":...,"power":"on"}`,
/// matching the local client-core webhook payload so delegation preserves request semantics.
#[tokio::test]
async fn buddy_executes_generic_json_webhook_with_target_power_payload() {
    let mut http = MockHttpServer::start("HTTP/1.1 200 OK").await;
    let endpoint_url = format!("{}/plug", http.base_url());

    let mut server = MockServer::start(SignalingMessage::BuddyExecuteWebhook {
        request_id: 0x7171,
        target_device_id: "host-rtx5070ti".to_string(),
        provider: WebhookProvider::GenericJsonPost,
        endpoint_url,
        bearer_token: Some("generic-token".to_string()),
        entity_or_topic: "plug-1".to_string(),
        power_cycle_if_needed: false,
    })
    .await;

    let buddy = WakeBuddy::new(BuddyConfig {
        server_endpoint: server.addr.to_string(),
        device_id: "openwrt-buddy".to_string(),
        device_name: "OpenWrt Router".to_string(),
        heartbeat_interval: Duration::from_secs(30),
        ..BuddyConfig::default()
    });

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let buddy_task = tokio::spawn(async move { buddy.serve_once(shutdown_rx).await });

    let request = http.next_request().await;
    assert!(request.starts_with("POST /plug HTTP/1.1"), "{request}");
    assert!(
        request.contains("Authorization: Bearer generic-token"),
        "{request}"
    );
    assert!(
        request.contains(r#"{"target":"plug-1","power":"on"}"#),
        "{request}"
    );

    match server.next_report().await {
        SignalingMessage::WakeProgressReport {
            request_id,
            stage,
            detail,
            ..
        } => {
            assert_eq!(request_id, 0x7171);
            assert_eq!(stage, WakeStage::WebhookTriggered);
            assert!(detail.contains("GenericJsonPost"), "detail: {detail}");
            assert!(detail.contains("plug-1"), "detail: {detail}");
            assert!(detail.contains("HTTP 200"), "detail: {detail}");
        }
        other => panic!("expected WebhookTriggered report, got {other:?}"),
    }

    let _ = shutdown_tx.send(true);
    buddy_task
        .await
        .expect("buddy task")
        .expect("buddy serve_once");
    server.handle.abort();
    http.handle.abort();
}

/// Verifies that a webhook endpoint answering HTTP 500 makes `execute_webhook_command` report and
/// return `WakeStage::Failed` with the downstream status in the detail.
///
/// A failure means non-2xx plug responses are silently treated as success or crash the command.
#[tokio::test]
async fn webhook_command_reports_failed_for_http_500() {
    let http = MockHttpServer::start("HTTP/1.1 500 Internal Server Error").await;
    let (tx, mut rx) = mpsc::channel(8);
    let outcome = execute_webhook_command(
        &BuddyConfig::default(),
        BuddyWebhookCommand {
            request_id: 9,
            target_device_id: "host".to_string(),
            provider: WebhookProvider::HomeAssistantRest,
            endpoint_url: http.base_url(),
            bearer_token: Some("TOKEN".to_string()),
            entity_or_topic: "switch.pc".to_string(),
            power_cycle_if_needed: false,
        },
        tx,
    )
    .await;

    assert_eq!(outcome.stage, WakeStage::Failed);
    assert!(
        outcome.detail.starts_with("smart-plug webhook failed:"),
        "detail: {}",
        outcome.detail
    );
    assert!(outcome.detail.contains("500"), "detail: {}", outcome.detail);

    match rx.recv().await.expect("report") {
        SignalingMessage::WakeProgressReport {
            request_id,
            target_device_id,
            stage,
            detail,
        } => {
            assert_eq!(request_id, 9);
            assert_eq!(target_device_id, "host");
            assert_eq!(stage, WakeStage::Failed);
            assert_eq!(detail, outcome.detail);
        }
        other => panic!("expected Failed report, got {other:?}"),
    }
    http.handle.abort();
}

/// Verifies that a refused connection (closed loopback port) makes `execute_webhook_command`
/// report `WakeStage::Failed` with an error detail instead of hanging or panicking.
#[tokio::test]
async fn webhook_command_reports_failed_on_connection_refused() {
    let closed_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let closed_addr = closed_listener.local_addr().expect("addr");
    drop(closed_listener);

    let (tx, mut rx) = mpsc::channel(8);
    let outcome = execute_webhook_command(
        &BuddyConfig {
            power_cycle_delay: Duration::from_millis(10),
            ..BuddyConfig::default()
        },
        BuddyWebhookCommand {
            request_id: 10,
            target_device_id: "host".to_string(),
            provider: WebhookProvider::GenericJsonPost,
            endpoint_url: format!("http://{closed_addr}/plug"),
            bearer_token: None,
            entity_or_topic: "plug-1".to_string(),
            power_cycle_if_needed: false,
        },
        tx,
    )
    .await;

    assert_eq!(outcome.stage, WakeStage::Failed);
    assert!(
        outcome.detail.starts_with("smart-plug webhook failed:"),
        "detail: {}",
        outcome.detail
    );
    match rx.recv().await.expect("report") {
        SignalingMessage::WakeProgressReport { stage, .. } => {
            assert_eq!(stage, WakeStage::Failed);
        }
        other => panic!("expected Failed report, got {other:?}"),
    }
}
