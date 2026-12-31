//! Dependency-free async HTTP/1.1 client for smart-plug / BMC / HomeAssistant power control.
//!
//! The wake-buddy deliberately ships **no** HTTP/TLS crate: it must stay under ~5 MB RSS on an
//! OpenWrt router or a Raspberry Pi. Only plain `http://` endpoints are supported (TLS would
//! require a crypto stack); put a local reverse proxy in front of a TLS-only endpoint, or use the
//! HomeAssistant / MQTT HTTP bridges that are reachable over plain HTTP on the LAN.
//!
//! Requests are HTTP/1.1 with `Connection: close` and a JSON body. The timeout applies to the
//! connect, write and each response read separately. Non-2xx statuses are not errors at this
//! layer; [`execute_smart_plug_webhook_with_timeout`] checks them and returns
//! [`WebhookError::Status`].

use std::time::Duration;

use bytes::{BufMut, BytesMut};
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tracing::{debug, warn};

use prismadesk_proto::WebhookProvider;

/// Default per-request timeout used by [`execute_smart_plug_webhook`].
pub const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(8);

/// Maximum accepted HTTP response size (headers + body) in bytes.
pub const MAX_HTTP_RESPONSE_BYTES: usize = 64 * 1024;

/// Errors returned while parsing URLs, sending webhook requests or checking responses.
#[derive(Debug, thiserror::Error)]
pub enum WebhookError {
    /// The URL scheme is not `http`.
    #[error(
        "unsupported URL scheme `{0}` (only plain http:// is supported by the dependency-free client)"
    )]
    UnsupportedScheme(String),
    /// The URL is missing a scheme, authority or valid port.
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    /// Socket creation, connection, write or read failed.
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    /// One connect, write or read step exceeded the configured timeout.
    #[error("request timed out after {0:?}")]
    Timeout(Duration),
    /// The response lacked a header terminator or a parseable status line.
    #[error("malformed HTTP response: {0}")]
    MalformedResponse(String),
    /// The server answered with a non-2xx status.
    ///
    /// `body` is retained for local inspection only and deliberately omitted from `Display`:
    /// `execute_webhook_command` formats this error into `WakeProgressReport.detail`, which
    /// serverd forwards to remote requesters. Omitting the body prevents that path from acting
    /// as an SSRF response-body read oracle.
    #[error("remote returned HTTP {status} (body omitted)")]
    Status {
        status: u16,
        /// Remote response body, kept for local inspection and never echoed in `Display`.
        body: String,
    },
    /// JSON serialization or deserialization failed.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    /// A header value or URL contains ASCII control characters (CR/LF injection guard).
    #[error("invalid request metadata: ASCII control characters are not allowed")]
    InvalidControlCharacters,
    /// The HTTP response exceeded the maximum allowed header+body size.
    #[error("HTTP response exceeded maximum size limit of {0} bytes")]
    ResponseTooLarge(usize),
}

/// A parsed `http://host[:port]/path` URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedUrl {
    /// Lower-cased scheme; always `http` for a parsed URL.
    pub scheme: String,
    /// Host name or IPv4 address, or the bare address of an IPv6 literal without brackets.
    pub host: String,
    /// TCP port; defaults to 80 when the URL omits it.
    pub port: u16,
    /// Request path starting with `/`; defaults to `/`.
    pub path: String,
}

impl ParsedUrl {
    /// `Host` header value (`host`, `host:port`, or `[ipv6]` / `[ipv6]:port`).
    pub fn host_header(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == 80 {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }

    /// Returns the bracketed `host:port` string passed to `TcpStream::connect`.
    ///
    /// DNS resolution happens inside `TcpStream::connect`. IPv6 literals are wrapped in brackets
    /// (`[::1]:8080`) so the port separator is unambiguous.
    pub fn connect_target(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

/// Parses an absolute `http://` URL.
///
/// Leading and trailing whitespace is trimmed, the scheme is matched case-insensitively and
/// must be `http`. The port defaults to 80, the path to `/`, and bracketed IPv6 literals are
/// accepted. Query strings and fragments are kept as part of the path.
///
/// # Errors
///
/// Returns [`WebhookError::UnsupportedScheme`] for any other scheme,
/// [`WebhookError::InvalidControlCharacters`] if any ASCII control character is present,
/// and [`WebhookError::InvalidUrl`] when embedded whitespace exists or the authority, port
/// or brackets are malformed.
pub fn parse_http_url(url: &str) -> Result<ParsedUrl, WebhookError> {
    if url.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(WebhookError::InvalidControlCharacters);
    }
    let trimmed = url.trim();
    if trimmed.chars().any(char::is_whitespace) {
        return Err(WebhookError::InvalidUrl(
            "URL must not contain embedded whitespace".to_string(),
        ));
    }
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

    // IPv6 literal: [::1]:8080. After the closing bracket only the end of the authority or
    // a `:port` suffix is valid, so `[::1]evil/x` cannot be smuggled through as a host.
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let end = stripped
            .find(']')
            .ok_or_else(|| WebhookError::InvalidUrl(url.to_string()))?;
        let host = &stripped[..end];
        if host.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(WebhookError::InvalidUrl(url.to_string()));
        }
        let remainder = &stripped[end + 1..];
        let port = if remainder.is_empty() {
            80
        } else if let Some(p) = remainder.strip_prefix(':') {
            p.parse::<u16>()
                .map_err(|_| WebhookError::InvalidUrl(url.to_string()))?
        } else {
            return Err(WebhookError::InvalidUrl(url.to_string()));
        };
        (host.to_string(), port)
    } else {
        if authority.contains('[') || authority.contains(']') {
            return Err(WebhookError::InvalidUrl(url.to_string()));
        }
        // An unbracketed authority with more than one colon is an unparenthesized IPv6 literal
        // (for example `http://::1`); reject it instead of mis-parsing a host/port split.
        if authority.matches(':').count() > 1 {
            return Err(WebhookError::InvalidUrl(url.to_string()));
        }
        match authority.split_once(':') {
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
    /// Three-digit HTTP status code.
    pub status: u16,
    /// Reason phrase from the status line; empty when the server omits it.
    pub reason: String,
    /// Response body decoded as lossy UTF-8.
    pub body: String,
}

/// One webhook invocation (kept for progress reporting / tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookCall {
    /// HTTP method; always `POST`.
    pub method: &'static str,
    /// Request URL that was called.
    pub url: String,
    /// JSON request body that was sent.
    pub body: String,
    /// HTTP status returned by the endpoint.
    pub status: u16,
}

/// Performs a `POST` with a JSON body and returns the parsed response.
///
/// Sends an HTTP/1.1 request with `Host`, `User-Agent`, `Content-Type: application/json`,
/// `Content-Length`, an optional `Authorization: Bearer` header and `Connection: close`,
/// then reads the response until EOF or the advertised `Content-Length` is satisfied. A
/// non-2xx response is returned as a normal [`HttpResponse`], not as an error.
///
/// # Errors
///
/// Returns [`WebhookError::InvalidControlCharacters`] when `url` or `bearer_token` contains
/// ASCII control characters (checked before any connection is opened), a URL error, an I/O
/// error from the socket, [`WebhookError::Timeout`] when any individual connect/write/read
/// step exceeds `timeout`, [`WebhookError::ResponseTooLarge`] when the response exceeds
/// [`MAX_HTTP_RESPONSE_BYTES`], or [`WebhookError::MalformedResponse`] when the response
/// cannot be parsed.
pub async fn http_post_json(
    url: &str,
    bearer_token: Option<&str>,
    json_body: &str,
    timeout: Duration,
) -> Result<HttpResponse, WebhookError> {
    if let Some(token) = bearer_token {
        if token.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(WebhookError::InvalidControlCharacters);
        }
    }
    let parsed = parse_http_url(url)?;

    // Assemble the whole request in memory; `Content-Length` counts the UTF-8 body bytes.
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

    // Each phase gets its own timeout budget rather than one shared deadline.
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
        if raw.len() + read > MAX_HTTP_RESPONSE_BYTES {
            return Err(WebhookError::ResponseTooLarge(MAX_HTTP_RESPONSE_BYTES));
        }
        raw.extend_from_slice(&chunk[..read]);

        // Once the headers are complete, stop as soon as `Content-Length` bytes of body have
        // arrived; otherwise keep reading until the server closes the connection.
        if let Some(header_end) = find_header_end(&raw) {
            let head = String::from_utf8_lossy(&raw[..header_end]).to_ascii_lowercase();
            if let Some(len) = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
            {
                if len > MAX_HTTP_RESPONSE_BYTES {
                    return Err(WebhookError::ResponseTooLarge(MAX_HTTP_RESPONSE_BYTES));
                }
                if raw.len() >= header_end + 4 + len {
                    break;
                }
            }
        }
    }
    Ok(raw)
}

/// Returns the byte offset of the first `\r\n\r\n` header terminator in `raw`.
fn find_header_end(raw: &[u8]) -> Option<usize> {
    raw.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Parses the status line and splits the header block from the body of a raw response.
///
/// The HTTP version token is ignored and the reason phrase is optional; the body is
/// everything after the header terminator, decoded as lossy UTF-8.
///
/// # Errors
///
/// Returns [`WebhookError::MalformedResponse`] when the header terminator or status line is
/// missing or the status code is not a number.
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
        .ok_or_else(|| WebhookError::MalformedResponse("invalid HTTP status code".into()))?;
    let reason = parts.next().unwrap_or("").to_string();

    Ok(HttpResponse {
        status,
        reason,
        body,
    })
}

/// JSON body for the HomeAssistant `switch.turn_on` / `switch.turn_off` services.
#[derive(Serialize)]
struct HomeAssistantBody<'a> {
    /// Entity id of the switch to control.
    entity_id: &'a str,
}

/// JSON body for an MQTT broker HTTP bridge.
#[derive(Serialize)]
struct MqttBridgeBody<'a> {
    /// MQTT topic that carries the power state.
    topic: &'a str,
    /// Payload string, `ON` or `OFF`.
    payload: &'a str,
}

/// JSON body for a generic JSON POST webhook.
///
/// Matches the client-side `client-core` local webhook payload (`{"target":...,"power":"on"|"off"}`)
/// so delegating a locally-failed webhook to serverd/wake-buddy keeps the same request semantics.
#[derive(Serialize)]
struct GenericBody<'a> {
    /// Identifier of the device, entity or topic to control.
    target: &'a str,
    /// Power state string, `on` or `off`.
    power: &'a str,
}

/// Executes a smart-plug webhook for a [`WebhookProvider`], optionally power-cycling first.
///
/// Uses [`DEFAULT_HTTP_TIMEOUT`] per HTTP request. Returns every HTTP call performed (in
/// order) so callers can build a progress detail string.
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
///
/// When `power_cycle_if_needed` is true this first posts a turn-off request, sleeps for
/// `power_cycle_delay`, then always posts the turn-on request. Every request must return a
/// 2xx status or the sequence stops with [`WebhookError::Status`].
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

/// Returns `Ok(())` for a 2xx status and [`WebhookError::Status`] otherwise.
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
///
/// `WebhookProvider::HomeAssistantRest` strips trailing slashes from the base URL and targets
/// `/api/services/switch/turn_on` or `turn_off`; `MqttBrokerHttpBridge` posts
/// `{"topic":...,"payload":"ON"|"OFF"}` to the endpoint unchanged; and
/// `GenericJsonPost` posts `{"target":...,"power":"on"|"off"}` to the endpoint unchanged
/// (identical to the local client-core webhook payload so delegated requests keep their meaning).
pub fn build_request(
    provider: WebhookProvider,
    endpoint_url: &str,
    entity_or_topic: &str,
    turn_on: bool,
) -> (String, String) {
    // Serializing these string-only structs cannot fail; the `{}` fallback is defensive.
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
                target: entity_or_topic,
                power: if turn_on { "on" } else { "off" },
            })
            .unwrap_or_else(|_| "{}".to_string());
            (endpoint_url.to_string(), body)
        }
    }
}

/// Unit tests for URL parsing, provider request bodies and response handling.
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
        assert_eq!(u.host_header(), "[::1]:8080");
        assert_eq!(u.connect_target(), "[::1]:8080");

        let u = parse_http_url("http://[2001:db8::1]/hook").expect("parse");
        assert_eq!(u.port, 80);
        assert_eq!(u.host_header(), "[2001:db8::1]");
        assert_eq!(u.connect_target(), "[2001:db8::1]:80");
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
    fn rejects_malformed_ipv6_and_unbracketed_multi_colon_authorities() {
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
        ] {
            assert!(
                parse_http_url(bad).is_err(),
                "{bad} must be rejected as malformed"
            );
        }

        // Normal bracketed IPv6 literals still parse with the right default/explicit port.
        let u = parse_http_url("http://[::1]:8080/x").expect("parse [::1]:8080");
        assert_eq!(u.host, "::1");
        assert_eq!(u.port, 8080);
        assert_eq!(u.host_header(), "[::1]:8080");
        assert_eq!(u.connect_target(), "[::1]:8080");

        let u = parse_http_url("http://[2001:db8::1]").expect("parse [2001:db8::1]");
        assert_eq!(u.host, "2001:db8::1");
        assert_eq!(u.port, 80);
        assert_eq!(u.host_header(), "[2001:db8::1]");
        assert_eq!(u.connect_target(), "[2001:db8::1]:80");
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
        assert_eq!(body, r#"{"target":"plug1","power":"on"}"#);

        let (_url, body) = build_request(
            WebhookProvider::GenericJsonPost,
            "http://plug.local/off",
            "plug1",
            false,
        );
        assert_eq!(body, r#"{"target":"plug1","power":"off"}"#);
    }

    #[test]
    fn parses_responses() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}";
        let resp = parse_http_response(raw).expect("parse");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.reason, "OK");
        assert_eq!(resp.body, "{}");
    }

    #[test]
    fn url_parser_rejects_control_characters_and_embedded_whitespace() {
        assert!(matches!(
            parse_http_url("http://127.0.0.1:8080/a\r\nX-Injected: 1"),
            Err(WebhookError::InvalidControlCharacters)
        ));
        assert!(matches!(
            parse_http_url("http://evil\r\nhost/"),
            Err(WebhookError::InvalidControlCharacters)
        ));
        assert!(matches!(
            parse_http_url("http://127.0.0.1:8080/\x7fpath"),
            Err(WebhookError::InvalidControlCharacters)
        ));
        assert!(matches!(
            parse_http_url("http://evil host/"),
            Err(WebhookError::InvalidUrl(_))
        ));
        assert!(matches!(
            parse_http_url("http://127.0.0.1:8080/a b"),
            Err(WebhookError::InvalidUrl(_))
        ));
        // Leading/trailing ordinary spaces are still trimmed as before.
        let u = parse_http_url("  http://192.168.1.10:8080/api  ").expect("outer spaces trimmed");
        assert_eq!(u.path, "/api");
    }

    #[tokio::test]
    async fn bearer_token_rejects_control_characters_before_connecting() {
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            http_post_json(
                "http://127.0.0.1:1/",
                Some("token\r\nX-Evil: 1"),
                "{}",
                Duration::from_millis(50),
            ),
        )
        .await
        .expect("token validation must return without network I/O");
        assert!(
            matches!(result, Err(WebhookError::InvalidControlCharacters)),
            "unexpected result: {result:?}"
        );
    }

    #[test]
    fn malformed_status_code_error_does_not_echo_untrusted_line() {
        let err = parse_http_response(b"HTTP/1.1 SECRET_STATUS\r\n\r\n")
            .expect_err("non-numeric status must be rejected");
        assert!(matches!(err, WebhookError::MalformedResponse(_)));
        let rendered = err.to_string();
        assert!(
            !rendered.contains("SECRET_STATUS"),
            "leaked status line: {rendered}"
        );
    }

    #[test]
    fn status_error_display_omits_response_body() {
        let rendered = WebhookError::Status {
            status: 401,
            body: "CONFIDENTIAL_INTERNAL_BODY".to_string(),
        }
        .to_string();
        assert_eq!(rendered, "remote returned HTTP 401 (body omitted)");
        assert!(!rendered.contains("CONFIDENTIAL_INTERNAL_BODY"));
    }

    #[tokio::test]
    async fn http_response_body_stream_cannot_exceed_size_cap() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut req_buf = [0u8; 2048];
            let _ = stream.read(&mut req_buf).await;
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
                .await
                .expect("write headers");
            let block = vec![b'x'; 8192];
            for _ in 0..12 {
                if stream.write_all(&block).await.is_err() {
                    break;
                }
            }
            let _ = stream.flush().await;
            // Keep the socket open so the client must abort on the byte cap, not EOF.
            tokio::time::sleep(Duration::from_millis(500)).await;
        });

        let result = tokio::time::timeout(
            Duration::from_secs(3),
            http_post_json(
                &format!("http://{addr}/overflow"),
                None,
                "{}",
                Duration::from_secs(2),
            ),
        )
        .await
        .expect("oversized stream must fail before the outer deadline");
        assert!(
            matches!(result, Err(WebhookError::ResponseTooLarge(n)) if n == MAX_HTTP_RESPONSE_BYTES),
            "unexpected result: {result:?}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn http_response_content_length_over_cap_is_rejected_immediately() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut req_buf = [0u8; 2048];
            let _ = stream.read(&mut req_buf).await;
            let advertised = MAX_HTTP_RESPONSE_BYTES + 1;
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {advertised}\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .expect("write headers");
            let _ = stream.flush().await;
            // Never send the advertised body and never close within the test window.
            tokio::time::sleep(Duration::from_millis(800)).await;
        });

        let result = tokio::time::timeout(
            Duration::from_secs(3),
            http_post_json(
                &format!("http://{addr}/too-long"),
                None,
                "{}",
                Duration::from_secs(5),
            ),
        )
        .await
        .expect("Content-Length over cap must be rejected before per-read timeout");
        assert!(
            matches!(result, Err(WebhookError::ResponseTooLarge(n)) if n == MAX_HTTP_RESPONSE_BYTES),
            "unexpected result: {result:?}"
        );
        server.abort();
    }
}
