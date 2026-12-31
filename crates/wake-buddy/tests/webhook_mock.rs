//! Integration tests for the wake-buddy smart-plug webhook executor against a local mock HTTP
//! server.
//!
//! `MockHttpServer` binds an ephemeral loopback port, captures each raw HTTP request, and answers
//! with a fixed status line and `{}` JSON body. The suite covers the HomeAssistant REST turn-on
//! request shape (bearer token, path, body, exact `Content-Length`), power-cycle ordering
//! (`turn_off` then `turn_on` after the delay), MQTT-bridge and generic JSON payloads, surfacing
//! non-2xx statuses as `WebhookError::Status`, and rejecting `https` URLs. No external network
//! access is required.

use std::time::Duration;

use prismadesk_proto::WebhookProvider;
use prismadesk_wake_buddy::{
    WebhookError, execute_smart_plug_webhook, execute_smart_plug_webhook_with_timeout,
    http_post_json,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

/// One captured HTTP request (`method path` + headers + body), decoded lossily as UTF-8 with the
/// original header casing preserved.
type CapturedRequest = String;

/// Local HTTP/1.1 mock server that captures one raw request per accepted connection.
///
/// The accept loop handles each connection on its own task, reads until the full request body
/// arrives, sends the fixed status line with a `{}` JSON body, and closes the socket.
struct MockHttpServer {
    addr: std::net::SocketAddr,
    requests: mpsc::Receiver<CapturedRequest>,
    handle: tokio::task::JoinHandle<()>,
}

impl MockHttpServer {
    /// Binds an ephemeral loopback listener that answers every request with `status_line` and a
    /// `{}` JSON body.
    ///
    /// # Panics
    ///
    /// Panics if the listener cannot bind or its address cannot be read.
    async fn start(status_line: &'static str) -> Self {
        Self::start_with_body(status_line, b"{}").await
    }

    /// Binds an ephemeral loopback listener that answers every request with `status_line` and an
    /// arbitrary fixed `body`.
    ///
    /// # Panics
    ///
    /// Panics if the listener cannot bind or its address cannot be read.
    async fn start_with_body(status_line: &'static str, body: &'static [u8]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock http");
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

    /// Waits up to five seconds for the next captured raw HTTP request.
    ///
    /// # Panics
    ///
    /// Panics if no request arrives in time or the capture channel is closed.
    async fn next_request(&mut self) -> CapturedRequest {
        tokio::time::timeout(Duration::from_secs(5), self.requests.recv())
            .await
            .expect("HTTP request within timeout")
            .expect("request")
    }
}

/// Reads one HTTP/1.1 request from `stream` until the header block and the declared
/// `Content-Length` body have arrived (or the peer closes), returning the raw request decoded
/// lossily as UTF-8.
///
/// # Panics
///
/// Panics if reading from the socket fails.
async fn read_request(stream: &mut TcpStream) -> String {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let n = stream.read(&mut chunk).await.expect("read request");
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..n]);

        // Stop once the header block and the declared body length have both arrived, so the
        // captured request includes the JSON body.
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

/// Verifies that a HomeAssistant REST turn-on posts to `/api/services/switch/turn_on` with the
/// bearer token and `{"entity_id":...}` body, declares the exact body length, and reports status
/// 200.
///
/// The base URL includes a trailing slash to pin slash trimming. A failure means the HomeAssistant
/// URL, authorization header, body or `Content-Length` changed.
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

/// Verifies that `power_cycle_if_needed` first turns the plug off and then back on, returning both
/// calls in order and issuing matching HTTP requests.
///
/// The test passes a 20 ms delay between legs so the sequence finishes quickly. A failure means
/// power-cycle recovery skips a leg, reorders them, or reports a different call list than it sent.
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

/// Verifies that the MQTT HTTP bridge posts `{"topic":...,"payload":"ON"}` to its endpoint
/// unchanged and that the generic provider posts `{"target":...,"power":"on"}`.
///
/// Both requests target a mock replying `202 Accepted`, so any 2xx status is accepted and surfaced
/// in the call list. A failure means one provider's URL or JSON schema regressed.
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
    assert!(request.contains(r#"{"target":"plug-1","power":"on"}"#));

    server.handle.abort();
}

/// Verifies that a non-2xx plug response is returned as `WebhookError::Status` carrying the HTTP
/// status code instead of being treated as success.
///
/// The mock answers `401 Unauthorized`; a failure means callers could not distinguish rejected
/// credentials or failed plug commands from success.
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

/// Verifies that `http_post_json` rejects an `https://` URL up front with
/// `WebhookError::UnsupportedScheme("https")` without attempting a connection.
///
/// A failure means the dependency-free HTTP client either tries unsupported TLS or reports a
/// misleading I/O error for secure endpoints.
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

/// Verifies that a non-2xx plug response with a sensitive body still surfaces as
/// `WebhookError::Status { status: 503, .. }`, but its `Display` never includes the response body.
///
/// `execute_webhook_command` formats this error into `WakeProgressReport.detail`, which serverd
/// forwards back to the remote requester; echoing the body would create an SSRF read oracle.
#[tokio::test]
async fn non_2xx_error_display_omits_response_body() {
    const SECRET_BODY: &str = "PLUG_INTERNAL_SECRET_DIAGNOSTICS_7d91c4";
    let server =
        MockHttpServer::start_with_body("HTTP/1.1 503 Service Unavailable", SECRET_BODY.as_bytes())
            .await;

    let err = execute_smart_plug_webhook(
        WebhookProvider::GenericJsonPost,
        &server.base_url(),
        Some("TOKEN"),
        "plug-1",
        false,
        Duration::from_millis(10),
    )
    .await
    .expect_err("503 must fail");
    let rendered = err.to_string();
    match err {
        WebhookError::Status { status, body } => {
            assert_eq!(status, 503);
            assert_eq!(
                body, SECRET_BODY,
                "body is still available for local inspection"
            );
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(rendered, "remote returned HTTP 503 (body omitted)");
    assert!(
        !rendered.contains(SECRET_BODY),
        "Display must omit remote response body: {rendered}"
    );

    server.handle.abort();
}
