//! Dependency-free async HTTP/1.1 client for smart-plug / BMC / HomeAssistant power control.
//!
//! The wake-buddy deliberately ships **no** HTTP/TLS crate: it must stay under ~5 MB RSS on an
//! OpenWrt router or a Raspberry Pi. Only plain `http://` endpoints are supported (TLS would
//! require a crypto stack); put a local reverse proxy in front of a TLS-only endpoint, or use the
//! HomeAssistant / MQTT HTTP bridges that are reachable over plain HTTP on the LAN.

use std::time::Duration;

use bytes::{BufMut, BytesMut};
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tracing::{debug, warn};

use prismadesk_proto::WebhookProvider;

/// Default per-request timeout.
pub const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, thiserror::Error)]
pub enum WebhookError {
    #[error("unsupported URL scheme `{0}` (only plain http:// is supported by the dependency-free client)")]
    UnsupportedScheme(String),
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("request timed out after {0:?}")]
    Timeout(Duration),
    #[error("malformed HTTP response: {0}")]
    MalformedResponse(String),
    #[error("remote returned HTTP {status}: {body}")]
    Status { status: u16, body: String },
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

/// A parsed `http://host[:port]/path` URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedUrl {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl ParsedUrl {
    /// `Host` header value (`host` or `host:port` when non-default).
    pub fn host_header(&self) -> String {
        if self.port == 80 {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// `SocketAddr` candidate (DNS resolution is performed lazily by `TcpStream::connect`).
    pub fn connect_target(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

/// Parses an absolute `http://` URL.
pub fn parse_http_url(url: &str) -> Result<ParsedUrl, WebhookError> {
    let trimmed = url.trim();
    let (scheme, rest) = match trimmed.split_once("://") {
        Some((scheme, rest)) => (scheme.to_ascii_lowercase(), rest),
        None => return Err(WebhookError::InvalidUrl(url.to_string())),
    };
    if scheme != "http" {
        return Err(WebhookError::UnsupportedScheme(scheme));
    }
    if rest.is_empty() {
        return Err(WebhookError::InvalidUrl(url.to_string()));
    }

    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return Err(WebhookError::InvalidUrl(url.to_string()));
    }

    // IPv6 literal: [::1]:8080
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let end = stripped
            .find(']')
            .ok_or_else(|| WebhookError::InvalidUrl(url.to_string()))?;
        let host = &stripped[..end];
        let remainder = &stripped[end + 1..];
        let port = match remainder.strip_prefix(':') {
            Some(p) => p
                .parse::<u16>()
                .map_err(|_| WebhookError::InvalidUrl(url.to_string()))?,
            None => 80,
        };
        (host.to_string(), port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (
                host.to_string(),
                port.parse::<u16>()
                    .map_err(|_| WebhookError::InvalidUrl(url.to_string()))?,
            ),
            None => (authority.to_string(), 80),
        }
    };

    if host.is_empty() {
        return Err(WebhookError::InvalidUrl(url.to_string()));
    }

    Ok(ParsedUrl {
        scheme,
        host,
        port,
        path: path.to_string(),
    })
}

/// Minimal HTTP response.
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub reason: String,
    pub body: String,
}

/// One webhook invocation (kept for progress reporting / tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookCall {
    pub method: &'static str,
    pub url: String,
    pub body: String,
    pub status: u16,
}

/// Performs a `POST` with a JSON body and returns the parsed response.
pub async fn http_post_json(
    url: &str,
    bearer_token: Option<&str>,
    json_body: &str,
    timeout: Duration,
) -> Result<HttpResponse, WebhookError> {
    let parsed = parse_http_url(url)?;

    let mut request = BytesMut::with_capacity(256 + json_body.len());
    request.put_slice(b"POST ");
    request.put_slice(parsed.path.as_bytes());
    request.put_slice(b" HTTP/1.1\r\nHost: ");
    request.put_slice(parsed.host_header().as_bytes());
    request.put_slice(b"\r\nUser-Agent: prismadesk-wake-buddy/0.1\r\n");
    request.put_slice(b"Content-Type: application/json\r\n");
    request.put_slice(format!("Content-Length: {}\r\n", json_body.len()).as_bytes());
    if let Some(token) = bearer_token {
        request.put_slice(b"Authorization: Bearer ");
        request.put_slice(token.as_bytes());
        request.put_slice(b"\r\n");
    }
    request.put_slice(b"Connection: close\r\n\r\n");
    request.put_slice(json_body.as_bytes());

    debug!(url, body = json_body, "smart-plug webhook POST");

    let mut stream = tokio::time::timeout(timeout, TcpStream::connect(parsed.connect_target()))
        .await
        .map_err(|_| WebhookError::Timeout(timeout))??;
    let _ = stream.set_nodelay(true);

    tokio::time::timeout(timeout, stream.write_all(&request))
        .await
        .map_err(|_| WebhookError::Timeout(timeout))??;
    tokio::time::timeout(timeout, stream.flush())
        .await
        .map_err(|_| WebhookError::Timeout(timeout))??;

    let raw = read_http_response(&mut stream, timeout).await?;
    parse_http_response(&raw)
}

/// Reads until EOF (we always send `Connection: close`) or until `Content-Length` is satisfied.
async fn read_http_response(
    stream: &mut TcpStream,
    timeout: Duration,
) -> Result<Vec<u8>, WebhookError> {
    let mut raw = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let read = tokio::time::timeout(timeout, stream.read(&mut chunk))
            .await
            .map_err(|_| WebhookError::Timeout(timeout))??;
        if read == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..read]);

        if let Some(header_end) = find_header_end(&raw) {
            let head = String::from_utf8_lossy(&raw[..header_end]).to_ascii_lowercase();
            if let Some(len) = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
            {
                if raw.len() >= header_end + 4 + len {
                    break;
                }
            }
        }
    }
    Ok(raw)
}

fn find_header_end(raw: &[u8]) -> Option<usize> {
    raw.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_http_response(raw: &[u8]) -> Result<HttpResponse, WebhookError> {
    let header_end = find_header_end(raw)
        .ok_or_else(|| WebhookError::MalformedResponse("missing header terminator".into()))?;
    let head = String::from_utf8_lossy(&raw[..header_end]).to_string();
    let body = String::from_utf8_lossy(&raw[header_end + 4..]).to_string();

    let status_line = head
        .lines()
        .next()
        .ok_or_else(|| WebhookError::MalformedResponse("empty response".into()))?;
    let mut parts = status_line.splitn(3, ' ');
    let _version = parts
        .next()
        .ok_or_else(|| WebhookError::MalformedResponse("missing HTTP version".into()))?;
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| WebhookError::MalformedResponse(status_line.to_string()))?;
    let reason = parts.next().unwrap_or("").to_string();

    Ok(HttpResponse {
        status,
        reason,
        body,
    })
}

#[derive(Serialize)]
struct HomeAssistantBody<'a> {
    entity_id: &'a str,
}

#[derive(Serialize)]
struct MqttBridgeBody<'a> {
    topic: &'a str,
    payload: &'a str,
}

#[derive(Serialize)]
struct GenericBody<'a> {
    entity_id: &'a str,
    action: &'a str,
}

/// Executes a smart-plug webhook for a [`WebhookProvider`], optionally power-cycling first.
///
/// Returns every HTTP call performed (in order) so callers can build a progress detail string.
pub async fn execute_smart_plug_webhook(
    provider: WebhookProvider,
    endpoint_url: &str,
    bearer_token: Option<&str>,
    entity_or_topic: &str,
    power_cycle_if_needed: bool,
    power_cycle_delay: Duration,
) -> Result<Vec<WebhookCall>, WebhookError> {
    execute_smart_plug_webhook_with_timeout(
        provider,
        endpoint_url,
        bearer_token,
        entity_or_topic,
        power_cycle_if_needed,
        power_cycle_delay,
        DEFAULT_HTTP_TIMEOUT,
    )
    .await
}

/// Same as [`execute_smart_plug_webhook`] with an explicit per-request timeout.
pub async fn execute_smart_plug_webhook_with_timeout(
    provider: WebhookProvider,
    endpoint_url: &str,
    bearer_token: Option<&str>,
    entity_or_topic: &str,
    power_cycle_if_needed: bool,
    power_cycle_delay: Duration,
    timeout: Duration,
) -> Result<Vec<WebhookCall>, WebhookError> {
    let mut calls = Vec::new();

    if power_cycle_if_needed {
        let (url, body) = build_request(provider, endpoint_url, entity_or_topic, false);
        let response = http_post_json(&url, bearer_token, &body, timeout).await?;
        ensure_success(&response)?;
        calls.push(WebhookCall {
            method: "POST",
            url,
            body,
            status: response.status,
        });
        warn!(
            entity = entity_or_topic,
            delay_secs = power_cycle_delay.as_secs_f32(),
            "smart plug powered OFF for power-cycle recovery"
        );
        tokio::time::sleep(power_cycle_delay).await;
    }

    let (url, body) = build_request(provider, endpoint_url, entity_or_topic, true);
    let response = http_post_json(&url, bearer_token, &body, timeout).await?;
    ensure_success(&response)?;
    calls.push(WebhookCall {
        method: "POST",
        url,
        body,
        status: response.status,
    });

    Ok(calls)
}

fn ensure_success(response: &HttpResponse) -> Result<(), WebhookError> {
    if (200..300).contains(&response.status) {
        Ok(())
    } else {
        Err(WebhookError::Status {
            status: response.status,
            body: response.body.clone(),
        })
    }
}

/// Builds the provider-specific `(url, json_body)` pair for a power on/off action.
pub fn build_request(
    provider: WebhookProvider,
    endpoint_url: &str,
    entity_or_topic: &str,
    turn_on: bool,
) -> (String, String) {
    match provider {
        WebhookProvider::HomeAssistantRest => {
            let base = endpoint_url.trim_end_matches('/');
            let service = if turn_on { "turn_on" } else { "turn_off" };
            let url = format!("{base}/api/services/switch/{service}");
            let body = serde_json::to_string(&HomeAssistantBody {
                entity_id: entity_or_topic,
            })
            .unwrap_or_else(|_| "{}".to_string());
            (url, body)
        }
        WebhookProvider::MqttBrokerHttpBridge => {
            let body = serde_json::to_string(&MqttBridgeBody {
                topic: entity_or_topic,
                payload: if turn_on { "ON" } else { "OFF" },
            })
            .unwrap_or_else(|_| "{}".to_string());
            (endpoint_url.to_string(), body)
        }
        WebhookProvider::GenericJsonPost => {
            let body = serde_json::to_string(&GenericBody {
                entity_id: entity_or_topic,
                action: if turn_on { "turn_on" } else { "turn_off" },
            })
            .unwrap_or_else(|_| "{}".to_string());
            (endpoint_url.to_string(), body)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_http_urls() {
        let u = parse_http_url("http://192.168.1.10:8123/api").expect("parse");
        assert_eq!(u.scheme, "http");
        assert_eq!(u.host, "192.168.1.10");
        assert_eq!(u.port, 8123);
        assert_eq!(u.path, "/api");
        assert_eq!(u.host_header(), "192.168.1.10:8123");

        let u = parse_http_url("http://homeassistant.local").expect("parse");
        assert_eq!(u.port, 80);
        assert_eq!(u.path, "/");
        assert_eq!(u.host_header(), "homeassistant.local");

        let u = parse_http_url("http://[::1]:8080/x").expect("parse");
        assert_eq!(u.host, "::1");
        assert_eq!(u.port, 8080);
        assert_eq!(u.connect_target(), "::1:8080");
    }

    #[test]
    fn rejects_https_and_garbage() {
        assert!(matches!(
            parse_http_url("https://example.com"),
            Err(WebhookError::UnsupportedScheme(_))
        ));
        assert!(parse_http_url("example.com").is_err());
        assert!(parse_http_url("http://").is_err());
    }

    #[test]
    fn builds_provider_specific_requests() {
        let (url, body) = build_request(
            WebhookProvider::HomeAssistantRest,
            "http://ha.local:8123/",
            "switch.pc",
            true,
        );
        assert_eq!(url, "http://ha.local:8123/api/services/switch/turn_on");
        assert_eq!(body, r#"{"entity_id":"switch.pc"}"#);

        let (url, body) = build_request(
            WebhookProvider::MqttBrokerHttpBridge,
            "http://mqtt.local/publish",
            "home/pc/power",
            false,
        );
        assert_eq!(url, "http://mqtt.local/publish");
        assert_eq!(body, r#"{"topic":"home/pc/power","payload":"OFF"}"#);

        let (_url, body) = build_request(
            WebhookProvider::GenericJsonPost,
            "http://plug.local/on",
            "plug1",
            true,
        );
        assert_eq!(body, r#"{"entity_id":"plug1","action":"turn_on"}"#);
    }

    #[test]
    fn parses_responses() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}";
        let resp = parse_http_response(raw).expect("parse");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.reason, "OK");
        assert_eq!(resp.body, "{}");
    }
}
