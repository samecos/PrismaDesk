//! Smart-plug / HomeAssistant / MQTT-bridge webhook executor against a mock local HTTP server.

use std::time::Duration;

use prismadesk_proto::WebhookProvider;
use prismadesk_wake_buddy::{
    WebhookError, execute_smart_plug_webhook, execute_smart_plug_webhook_with_timeout,
    http_post_json,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

/// One captured HTTP request (`method path` + headers + body).
type CapturedRequest = String;

struct MockHttpServer {
    addr: std::net::SocketAddr,
    requests: mpsc::Receiver<CapturedRequest>,
    handle: tokio::task::JoinHandle<()>,
}

impl MockHttpServer {
    async fn start(status_line: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock http");
        let addr = listener.local_addr().expect("addr");
        let (tx, requests) = mpsc::channel::<CapturedRequest>(16);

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

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    async fn next_request(&mut self) -> CapturedRequest {
        tokio::time::timeout(Duration::from_secs(5), self.requests.recv())
            .await
            .expect("HTTP request within timeout")
            .expect("request")
    }
}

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

#[tokio::test]
async fn home_assistant_turn_on_uses_bearer_and_entity_body() {
    let mut server = MockHttpServer::start("HTTP/1.1 200 OK").await;

    let calls = execute_smart_plug_webhook(
        WebhookProvider::HomeAssistantRest,
        &format!("{}/", server.base_url()),
        Some("LONG_LIVED_TOKEN"),
        "switch.prismadesk_pc",
        false,
        Duration::from_millis(10),
    )
    .await
    .expect("webhook");

    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].status, 200);
    assert!(calls[0].url.ends_with("/api/services/switch/turn_on"));

    let request = server.next_request().await;
    assert!(request.starts_with("POST /api/services/switch/turn_on HTTP/1.1"));
    assert!(request.contains("Authorization: Bearer LONG_LIVED_TOKEN"));
    let expected_body = r#"{"entity_id":"switch.prismadesk_pc"}"#;
    assert!(request.contains(expected_body));
    assert!(
        request
            .to_ascii_lowercase()
            .contains(&format!("content-length: {}", expected_body.len())),
        "request must declare the exact body length: {request}"
    );

    server.handle.abort();
}

#[tokio::test]
async fn power_cycle_turns_off_then_on() {
    let mut server = MockHttpServer::start("HTTP/1.1 200 OK").await;

    let calls = execute_smart_plug_webhook_with_timeout(
        WebhookProvider::HomeAssistantRest,
        &server.base_url(),
        Some("TOKEN"),
        "switch.pc",
        true,
        Duration::from_millis(20),
        Duration::from_secs(5),
    )
    .await
    .expect("webhook");

    assert_eq!(calls.len(), 2, "power cycle = off then on");
    assert!(calls[0].url.ends_with("/api/services/switch/turn_off"));
    assert!(calls[1].url.ends_with("/api/services/switch/turn_on"));

    let first = server.next_request().await;
    let second = server.next_request().await;
    assert!(first.starts_with("POST /api/services/switch/turn_off"));
    assert!(second.starts_with("POST /api/services/switch/turn_on"));

    server.handle.abort();
}

#[tokio::test]
async fn mqtt_bridge_and_generic_providers_post_expected_json() {
    let mut server = MockHttpServer::start("HTTP/1.1 202 Accepted").await;

    let calls = execute_smart_plug_webhook(
        WebhookProvider::MqttBrokerHttpBridge,
        &format!("{}/publish", server.base_url()),
        None,
        "home/office/pc/power",
        false,
        Duration::from_millis(10),
    )
    .await
    .expect("mqtt bridge webhook");
    assert_eq!(calls[0].status, 202);
    let request = server.next_request().await;
    assert!(request.starts_with("POST /publish HTTP/1.1"));
    assert!(request.contains(r#"{"topic":"home/office/pc/power","payload":"ON"}"#));

    let calls = execute_smart_plug_webhook(
        WebhookProvider::GenericJsonPost,
        &format!("{}/plug", server.base_url()),
        Some("TOKEN"),
        "plug-1",
        false,
        Duration::from_millis(10),
    )
    .await
    .expect("generic webhook");
    assert_eq!(calls[0].status, 202);
    let request = server.next_request().await;
    assert!(request.starts_with("POST /plug HTTP/1.1"));
    assert!(request.contains(r#"{"entity_id":"plug-1","action":"turn_on"}"#));

    server.handle.abort();
}

#[tokio::test]
async fn non_2xx_status_is_surfaced_as_error() {
    let server = MockHttpServer::start("HTTP/1.1 401 Unauthorized").await;

    let err = execute_smart_plug_webhook(
        WebhookProvider::HomeAssistantRest,
        &server.base_url(),
        Some("BAD_TOKEN"),
        "switch.pc",
        false,
        Duration::from_millis(10),
    )
    .await
    .expect_err("401 must fail");
    match err {
        WebhookError::Status { status, .. } => assert_eq!(status, 401),
        other => panic!("unexpected error: {other:?}"),
    }

    server.handle.abort();
}

#[tokio::test]
async fn https_endpoints_are_rejected_with_a_clear_error() {
    let err = http_post_json(
        "https://homeassistant.example.com/api",
        None,
        "{}",
        Duration::from_secs(1),
    )
    .await
    .expect_err("https must be rejected");
    assert!(
        matches!(err, WebhookError::UnsupportedScheme(ref s) if s == "https"),
        "unexpected error: {err:?}"
    );
}
