//! Duplex client for the PrismaDesk IDD (Indirect Display Driver) virtual-display control pipe.
//!
//! `send_command` writes one newline-terminated JSON request to the driver's control pipe and,
//! when the driver exposes the duplex pipe, blocks waiting for a newline-terminated JSON result.
//! The result must parse as `IddControlResponse`, carry `ok = true`, and match the request's
//! `request_id`, `op` and `display_id`; the wait is bounded by a 3 second deadline and a 16 KiB
//! response cap. Any failure is returned as an error string.
//!
//! New drivers acknowledge the actual IddCx result. The outcome distinguishes a command that was
//! never written (`NotSent`), a write-only legacy pipe (`AcceptedUnverified`), a duplex write
//! without a validated matching result (`WrittenUnverified`), and a matching `ok = true` result
//! (`Applied`). Only `Applied` is a driver confirmation; pipe I/O success is never treated as
//! monitor arrival or session ownership. A baseline driver's unknown-owned-verb envelope is
//! recognized as a pre-execution rejection only when the raw JSON explicitly carries
//! `display_id = 0`, `ok = false`, the matching owned `op` and `error = "invalid_command"`;
//! omitted fields keep the write unverified because default values cannot prove rejection.
//!
//! On non-Windows targets `send_command` only returns an error, because the control pipe is a
//! Windows named pipe.

use serde::Deserialize;

/// Stable rejection returned only for the baseline driver's unsupported-owned-command envelope.
pub(crate) const IDD_OWNERSHIP_PROTOCOL_UNSUPPORTED: &str = "ownership_protocol_unsupported";

/// JSON result returned by the PrismaDesk IDD control pipe for a single command.
///
/// Every field is optional in the JSON payload because the struct is `#[serde(default)]`;
/// missing fields fall back to zero or empty values.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct IddControlResponse {
    /// Request identifier echoed by the driver; `0` means the driver did not report one.
    pub request_id: u64,
    /// Operation name echoed from the request (for example `create` or `resize`).
    pub op: String,
    /// Display identifier the command applied to; checked against the request's `display_id`.
    pub display_id: u32,
    /// Whether the driver applied the command; `false` makes [`parse_control_response`] fail.
    pub ok: bool,
    /// Driver error message when `ok` is `false`; empty otherwise.
    pub error: String,
    /// Maximum number of monitors the driver reports it can create on this adapter.
    pub max_monitors: u32,
    /// Number of virtual monitors currently active in the driver.
    pub active_monitors: u32,
    /// Whether the driver resolved an OS identity (adapter LUID and target id) for the display.
    pub has_os_identity: bool,
    /// High 32 bits (signed `LONG`) of the OS adapter LUID.
    pub os_adapter_luid_high: i32,
    /// Low 32 bits of the OS adapter LUID.
    pub os_adapter_luid_low: u32,
    /// OS display target identifier paired with the adapter LUID.
    pub os_target_id: u32,
    /// Whether the driver reported a connector index.
    pub has_connector_index: bool,
    /// Driver connector index of the virtual monitor; meaningful when `has_connector_index` is
    /// `true`.
    pub connector_index: u32,
    /// ContainerId string reported by the driver for the virtual display.
    pub container_id: String,
}

/// Outcome of sending a command to the IDD control pipe.
///
/// Only [`IddCommandOutcome::Applied`] carries a driver-confirmed result. Callers must not treat
/// [`IddCommandOutcome::AcceptedUnverified`] or [`IddCommandOutcome::WrittenUnverified`] as
/// proof that the command ran, that a monitor arrived in the OS topology, or that this session
/// owns a virtual display. A matching `ok = false` response is [`IddCommandOutcome::Rejected`].
/// Rejection does not prove absence of side effects: a failed resize may already have replaced the
/// old arrival with a rollback arrival carrying a new OS identity.
#[derive(Debug, Clone)]
pub enum IddCommandOutcome {
    /// The request was never written to the pipe (invalid request or pipe open failure).
    NotSent(String),
    /// The command was written to a legacy write-only pipe that has no result channel.
    ///
    /// The OS monitor-arrival result is unverified; a write alone must not be reported as a
    /// present display or as session ownership.
    AcceptedUnverified,
    /// The pipe write was attempted but no validated matching result was obtained (write/flush
    /// failure, timeout, closed pipe, or malformed/stale/mismatched response). Driver-side effects
    /// are unknown because a partial write or a missing reply cannot prove non-delivery.
    WrittenUnverified(String),
    /// The driver rejected the matching request. The stable error code distinguishes validation
    /// before execution from failures after an earlier arrival may already have been replaced.
    Rejected(String),
    /// The driver returned a result that matched the request and reported `ok = true`.
    Applied(IddControlResponse),
}

impl IddCommandOutcome {
    /// Returns whether a stable rejection code proves the driver rejected the command before any
    /// monitor-side effect. Unknown or IddCx execution errors deliberately return false.
    pub(crate) fn is_pre_execution_rejection(&self) -> bool {
        match self {
            Self::Rejected(reason) => matches!(
                reason.as_str(),
                "invalid_command"
                    | "request_id_required"
                    | "adapter_not_ready"
                    | "invalid_geometry"
                    | "monitor_limit"
                    | "display_already_exists"
                    | "ownership_required"
                    | "ownership_mismatch"
                    | IDD_OWNERSHIP_PROTOCOL_UNSUPPORTED
            ),
            _ => false,
        }
    }

    /// Returns true only for a matching driver acknowledgement with `ok = true`.
    pub fn is_confirmed(&self) -> bool {
        matches!(self, Self::Applied(_))
    }

    /// Returns a diagnostic reason when the command was not confirmed by the driver.
    pub fn unconfirmed_reason(&self) -> Option<&str> {
        match self {
            Self::Applied(_) => None,
            Self::NotSent(reason) | Self::WrittenUnverified(reason) | Self::Rejected(reason) => {
                Some(reason.as_str())
            }
            Self::AcceptedUnverified => {
                Some("legacy write-only IDD pipe has no acknowledgement channel")
            }
        }
    }
}

/// Verifies that `response` belongs to the request identified by `expected_op` and
/// `expected_display_id`.
///
/// An empty `expected_op` skips the operation-name check. Returns an error string describing the
/// first mismatch.
#[cfg(any(windows, test))]
fn validate_response_identity(
    response: &IddControlResponse,
    expected_op: &str,
    expected_display_id: u32,
) -> Result<(), String> {
    if !expected_op.is_empty() && response.op != expected_op {
        return Err(format!(
            "mismatched IDD response op: expected {expected_op}, got {}",
            response.op
        ));
    }
    if response.display_id != expected_display_id {
        return Err(format!(
            "mismatched IDD display: expected {expected_display_id}, got {}",
            response.display_id
        ));
    }
    Ok(())
}

/// Parses one JSON response line from the IDD control pipe and validates it against
/// `expected_request_id`.
///
/// Surrounding whitespace is trimmed before parsing. Both the expected and returned request IDs
/// must be non-zero and equal; a missing ID deserializes as zero and is rejected. A response with
/// `ok = false` becomes an error that uses the driver's `error` text when non-empty and a generic
/// message otherwise.
///
/// # Errors
///
/// Returns an error string when the line is not valid JSON for [`IddControlResponse`], when either
/// request ID is zero or they differ, or when `ok` is `false`.
pub fn parse_control_response(
    line: &str,
    expected_request_id: u64,
) -> Result<IddControlResponse, String> {
    let response: IddControlResponse =
        serde_json::from_str(line.trim()).map_err(|err| format!("invalid IDD response: {err}"))?;
    if expected_request_id == 0 {
        return Err("IDD expected request_id must be non-zero".into());
    }
    if response.request_id == 0 {
        return Err("IDD response is missing a non-zero request_id".into());
    }
    if response.request_id != expected_request_id {
        return Err(format!(
            "stale IDD response: expected request {expected_request_id}, got {}",
            response.request_id
        ));
    }
    if !response.ok {
        return Err(if response.error.is_empty() {
            format!("IDD {} command failed", response.op)
        } else {
            response.error.clone()
        });
    }
    Ok(response)
}

/// Returns whether `raw` explicitly carries the exact baseline-driver rejection envelope for
/// an unknown owned verb: raw JSON fields `display_id = 0`, `ok = false`, matching owned `op`
/// and `error = "invalid_command"`, with the already-validated non-zero matching `request_id`.
///
/// The parsed response struct applies `#[serde(default)]`; checking the raw object is required
/// so an omitted `display_id` or `ok` field cannot masquerade as an explicit rejection.
#[cfg(any(windows, test))]
fn is_explicit_legacy_owned_rejection(
    raw: &serde_json::Value,
    response: &IddControlResponse,
    expected_op: &str,
) -> bool {
    let Some(object) = raw.as_object() else {
        return false;
    };
    matches!(
        expected_op,
        "create_owned" | "resize_owned" | "remove_owned"
    ) && object.get("display_id").and_then(serde_json::Value::as_u64) == Some(0)
        && object.get("ok").and_then(serde_json::Value::as_bool) == Some(false)
        && object.get("op").and_then(serde_json::Value::as_str) == Some(expected_op)
        && object.get("error").and_then(serde_json::Value::as_str) == Some("invalid_command")
        && response.request_id != 0
        && !response.ok
        && response.display_id == 0
        && response.op == expected_op
        && response.error == "invalid_command"
}

/// Classifies one newline-terminated duplex response line against the request identity.
///
/// A response with a matching non-zero `request_id`, matching `op` and `display_id`, and
/// `ok = true` becomes [`IddCommandOutcome::Applied`]. A fully matching `ok = false` response is
/// [`IddCommandOutcome::Rejected`] only when the raw JSON explicitly carries a boolean `ok`
/// field; omitted or non-boolean `ok` values keep the outcome unverified. The baseline driver's
/// unknown-owned-verb envelope maps to the stable [`IDD_OWNERSHIP_PROTOCOL_UNSUPPORTED`]
/// pre-execution rejection only when every field of that envelope is explicitly present in the
/// raw JSON. Any other response after the write was attempted is
/// [`IddCommandOutcome::WrittenUnverified`] because the driver may already have acted.
#[cfg(any(windows, test))]
pub(crate) fn classify_control_response_line(
    line: &str,
    expected_request_id: u64,
    expected_op: &str,
    expected_display_id: u32,
) -> IddCommandOutcome {
    let raw: serde_json::Value = match serde_json::from_str(line.trim()) {
        Ok(raw) => raw,
        Err(err) => {
            return IddCommandOutcome::WrittenUnverified(format!("invalid IDD response: {err}"));
        }
    };
    let response: IddControlResponse = match serde_json::from_value(raw.clone()) {
        Ok(response) => response,
        Err(err) => {
            return IddCommandOutcome::WrittenUnverified(format!("invalid IDD response: {err}"));
        }
    };
    if response.request_id == 0 {
        return IddCommandOutcome::WrittenUnverified(
            "IDD response is missing a non-zero request_id".into(),
        );
    }
    if response.request_id != expected_request_id {
        return IddCommandOutcome::WrittenUnverified(format!(
            "stale IDD response: expected request {expected_request_id}, got {}",
            response.request_id
        ));
    }
    // Baseline parsers reject an unknown owned op before decoding display_id. Only the exact
    // envelope with explicitly present fields proves pre-execution rejection; omitted fields
    // and all other identity mismatches remain unverified.
    if is_explicit_legacy_owned_rejection(&raw, &response, expected_op) {
        return IddCommandOutcome::Rejected(IDD_OWNERSHIP_PROTOCOL_UNSUPPORTED.into());
    }
    if let Err(err) = validate_response_identity(&response, expected_op, expected_display_id) {
        return IddCommandOutcome::WrittenUnverified(err);
    }
    // The parsed struct defaults `ok` to false; only an explicit JSON boolean proves the
    // matching request was rejected instead of having its acknowledgement field omitted.
    let explicit_ok = raw
        .as_object()
        .and_then(|object| object.get("ok"))
        .is_some_and(serde_json::Value::is_boolean);
    if !explicit_ok {
        return IddCommandOutcome::WrittenUnverified(
            "IDD response is missing an explicit boolean ok field".into(),
        );
    }
    if !response.ok {
        let reason = if response.error.is_empty() {
            format!("IDD {} command failed", response.op)
        } else {
            response.error.clone()
        };
        return IddCommandOutcome::Rejected(reason);
    }
    IddCommandOutcome::Applied(response)
}

/// Writes and flushes one command line, preserving uncertainty after any write attempt.
///
/// Returns `None` only after a successful duplex write/flush so the caller can wait for a result.
#[cfg(any(windows, test))]
fn write_command_line<W>(writer: &mut W, line: &[u8], legacy: bool) -> Option<IddCommandOutcome>
where
    W: std::io::Write,
{
    if let Err(err) = writer.write_all(line).and_then(|_| writer.flush()) {
        return Some(IddCommandOutcome::WrittenUnverified(format!(
            "write IDD command (legacy={legacy}): {err}"
        )));
    }
    legacy.then_some(IddCommandOutcome::AcceptedUnverified)
}

/// Sends one JSON command object over the IDD control pipe and waits for the driver's result.
///
/// `payload` must be a JSON object; the function clones it, inserts `request_id`, and writes the
/// object followed by a newline. It extracts `op` and `display_id` from the request so the result
/// can be checked against them (operation name and display id).
///
/// The returned [`IddCommandOutcome`] distinguishes the phases of confirmation:
/// - [`IddCommandOutcome::NotSent`] only when request validation or opening the pipe fails;
/// - [`IddCommandOutcome::AcceptedUnverified`] when a legacy write-only pipe accepts the complete
///   write and flush without any result channel;
/// - [`IddCommandOutcome::WrittenUnverified`] once a pipe write was attempted but delivery or the
///   result remains unknown, including partial-write and flush failures;
/// - [`IddCommandOutcome::Rejected`] for a matching driver `ok = false` response;
/// - [`IddCommandOutcome::Applied`] only for a validated matching `ok = true` result.
///
/// For the duplex path the function blocks, polling with `PeekNamedPipe` every 10 ms, until a
/// newline-terminated result arrives, the driver closes the pipe, the 16 KiB buffer limit is
/// exceeded, or the 3 second deadline expires.
#[cfg(windows)]
pub fn send_command(
    pipe_path: &str,
    request_id: u64,
    payload: &serde_json::Value,
) -> IddCommandOutcome {
    if request_id == 0 {
        return IddCommandOutcome::NotSent("IDD command request_id must be non-zero".into());
    }

    use std::io::Read;
    use std::os::windows::io::AsRawHandle;
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Pipes::PeekNamedPipe;

    // The driver expects a request object; clone it so the caller's payload is not mutated.
    let mut object = match payload.as_object().cloned() {
        Some(object) => object,
        None => {
            return IddCommandOutcome::NotSent("IDD command must be a JSON object".into());
        }
    };
    object.insert("request_id".into(), serde_json::json!(request_id));
    let expected_op = object
        .get("op")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    let expected_display_id = object
        .get("display_id")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or_default() as u32;
    let line = format!("{}\n", serde_json::Value::Object(object));

    let duplex = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(pipe_path);
    let mut pipe = match duplex {
        Ok(pipe) => pipe,
        Err(_) => {
            // Compatibility with the original PIPE_ACCESS_INBOUND driver. There is no result
            // channel, so the caller must mark the OS result as unverified.
            let mut legacy = match std::fs::OpenOptions::new().write(true).open(pipe_path) {
                Ok(legacy) => legacy,
                Err(err) => {
                    return IddCommandOutcome::NotSent(format!("open IDD pipe {pipe_path}: {err}"));
                }
            };
            if let Some(outcome) = write_command_line(&mut legacy, line.as_bytes(), true) {
                return outcome;
            }
            unreachable!("legacy writes always produce a terminal outcome");
        }
    };
    if let Some(outcome) = write_command_line(&mut pipe, line.as_bytes(), false) {
        return outcome;
    }

    // Poll instead of blocking on read so the wait can honour the 3 second deadline even if the
    // driver never replies. Responses are one newline-terminated JSON object per request.
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut response = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(newline) = response.iter().position(|byte| *byte == b'\n') {
            let line = match String::from_utf8(response[..newline].to_vec()) {
                Ok(line) => line,
                Err(err) => {
                    return IddCommandOutcome::WrittenUnverified(format!(
                        "IDD response is not UTF-8: {err}"
                    ));
                }
            };
            return classify_control_response_line(
                &line,
                request_id,
                &expected_op,
                expected_display_id,
            );
        }
        if response.len() > 16 * 1024 {
            return IddCommandOutcome::WrittenUnverified("IDD response exceeds 16 KiB".into());
        }
        if Instant::now() >= deadline {
            return IddCommandOutcome::WrittenUnverified(
                "timed out waiting for IDD monitor arrival result".into(),
            );
        }

        let mut available = 0u32;
        // SAFETY: `pipe` owns a live pipe handle for the whole loop, the peek buffer arguments are
        // optional (`None` with length 0), and `available` is a valid out-parameter for the call.
        if let Err(err) = unsafe {
            PeekNamedPipe(
                HANDLE(pipe.as_raw_handle()),
                None,
                0,
                None,
                Some(&mut available),
                None,
            )
        } {
            return IddCommandOutcome::WrittenUnverified(format!("PeekNamedPipe(IDD): {err}"));
        }
        if available == 0 {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        let read = match pipe.read(&mut chunk) {
            Ok(read) => read,
            Err(err) => {
                return IddCommandOutcome::WrittenUnverified(format!("read IDD response: {err}"));
            }
        };
        if read == 0 {
            return IddCommandOutcome::WrittenUnverified(
                "IDD driver closed the pipe without a result".into(),
            );
        }
        response.extend_from_slice(&chunk[..read]);
    }
}

/// Reports that the PrismaDesk IDD control pipe is unavailable on this platform.
///
/// The request is classified as [`IddCommandOutcome::NotSent`] on non-Windows targets.
#[cfg(not(windows))]
pub fn send_command(
    _pipe_path: &str,
    _request_id: u64,
    _payload: &serde_json::Value,
) -> IddCommandOutcome {
    if _request_id == 0 {
        return IddCommandOutcome::NotSent("IDD command request_id must be non-zero".into());
    }
    IddCommandOutcome::NotSent("PrismaDesk IDD is only available on Windows".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_requires_success_and_matching_request_id() {
        let ok = parse_control_response(
            r#"{"request_id":42,"op":"create","display_id":100,"ok":true,"has_os_identity":true,"os_target_id":7}"#,
            42,
        )
        .expect("valid response");
        assert!(ok.has_os_identity);
        assert_eq!(ok.os_target_id, 7);
        assert!(validate_response_identity(&ok, "create", 100).is_ok());
        assert!(validate_response_identity(&ok, "resize", 100).is_err());
        assert!(validate_response_identity(&ok, "create", 101).is_err());

        let stale = parse_control_response(r#"{"request_id":41,"ok":true}"#, 42);
        assert!(stale.is_err());
        let failed = parse_control_response(
            r#"{"request_id":42,"ok":false,"error":"IddCxMonitorArrival failed"}"#,
            42,
        );
        assert!(failed.is_err_and(|err| err.contains("Arrival")));
    }

    #[test]
    fn response_rejects_zero_or_missing_request_ids() {
        let line = r#"{"request_id":42,"op":"create","display_id":100,"ok":true}"#;
        assert!(parse_control_response(line, 0).is_err());
        assert!(parse_control_response(line.replace("42", "0").as_str(), 42).is_err());
        assert!(
            parse_control_response(r#"{"op":"create","display_id":100,"ok":true}"#, 42,).is_err()
        );
    }

    #[test]
    fn duplex_outcome_requires_matching_nonzero_request_op_display_and_ok() {
        let applied = classify_control_response_line(
            r#"{"request_id":42,"op":"create","display_id":100,"ok":true,"has_os_identity":true}"#,
            42,
            "create",
            100,
        );
        assert!(
            matches!(&applied, IddCommandOutcome::Applied(response) if response.display_id == 100 && response.has_os_identity)
        );
        assert!(applied.is_confirmed());
        assert!(applied.unconfirmed_reason().is_none());

        let rejected = [
            (
                r#"{"request_id":0,"op":"create","display_id":100,"ok":true}"#,
                "zero request_id",
            ),
            (
                r#"{"op":"create","display_id":100,"ok":true}"#,
                "missing request_id",
            ),
            (
                r#"{"request_id":41,"op":"create","display_id":100,"ok":true}"#,
                "stale request_id",
            ),
            (
                r#"{"request_id":42,"op":"resize","display_id":100,"ok":true}"#,
                "mismatched op",
            ),
            (
                r#"{"request_id":42,"op":"create","display_id":101,"ok":true}"#,
                "mismatched display_id",
            ),
            ("not json", "malformed response"),
        ];
        for (line, label) in rejected {
            let outcome = classify_control_response_line(line, 42, "create", 100);
            assert!(
                matches!(&outcome, IddCommandOutcome::WrittenUnverified(_)),
                "{label} must be written-but-unverified"
            );
            assert!(!outcome.is_confirmed(), "{label} must not be confirmed");
            assert!(
                outcome.unconfirmed_reason().is_some(),
                "{label} needs a reason"
            );
        }

        let rejected = classify_control_response_line(
            r#"{"request_id":42,"op":"create","display_id":100,"ok":false,"error":"monitor_limit"}"#,
            42,
            "create",
            100,
        );
        assert!(
            matches!(&rejected, IddCommandOutcome::Rejected(reason) if reason == "monitor_limit")
        );
        assert!(!rejected.is_confirmed());

        // A failure reply for another operation is not proof that this create was rejected.
        let mismatched_rejection = classify_control_response_line(
            r#"{"request_id":42,"op":"resize","display_id":100,"ok":false,"error":"failed"}"#,
            42,
            "create",
            100,
        );
        assert!(matches!(
            mismatched_rejection,
            IddCommandOutcome::WrittenUnverified(_)
        ));

        // The legacy write-only outcome never reports as confirmed either.
        let legacy = IddCommandOutcome::AcceptedUnverified;
        assert!(!legacy.is_confirmed());
        assert!(legacy.unconfirmed_reason().is_some());
        let not_sent = IddCommandOutcome::NotSent("pipe missing".into());
        assert!(!not_sent.is_confirmed());
        assert_eq!(not_sent.unconfirmed_reason(), Some("pipe missing"));
    }

    #[test]
    fn baseline_driver_invalid_owned_command_is_pre_execution_rejection() {
        for op in ["create_owned", "resize_owned", "remove_owned"] {
            // Baseline 10f8e7f rejects the unknown op before parsing display_id.
            let line = format!(
                r#"{{"request_id":42,"op":"{op}","display_id":0,"ok":false,"error":"invalid_command"}}"#
            );
            let outcome = classify_control_response_line(&line, 42, op, 100);
            assert!(
                matches!(&outcome, IddCommandOutcome::Rejected(reason) if reason == IDD_OWNERSHIP_PROTOCOL_UNSUPPORTED),
                "{op} must use the narrow unsupported-protocol classification"
            );
            assert!(outcome.is_pre_execution_rejection());
            assert_eq!(
                outcome.unconfirmed_reason(),
                Some(IDD_OWNERSHIP_PROTOCOL_UNSUPPORTED)
            );
        }
    }

    #[test]
    fn unsupported_protocol_compat_rejects_other_ids_errors_and_legacy_ops() {
        let cases = [
            (
                r#"{"request_id":42,"op":"create_owned","display_id":101,"ok":false,"error":"invalid_command"}"#,
                "create_owned",
            ),
            (
                r#"{"request_id":42,"op":"create_owned","display_id":0,"ok":false,"error":"monitor_limit"}"#,
                "create_owned",
            ),
            (
                r#"{"request_id":42,"op":"create","display_id":0,"ok":false,"error":"invalid_command"}"#,
                "create",
            ),
            (
                r#"{"request_id":42,"op":"create_owned","display_id":0,"ok":true,"error":"invalid_command"}"#,
                "create_owned",
            ),
        ];
        for (line, op) in cases {
            let outcome = classify_control_response_line(line, 42, op, 100);
            assert!(
                matches!(outcome, IddCommandOutcome::WrittenUnverified(_)),
                "only the exact baseline failure envelope is compatible: {line}"
            );
        }
    }

    #[test]
    fn legacy_owned_envelope_requires_explicit_display_id_and_ok_fields() {
        // Every owned verb must keep the full explicit baseline envelope classified as a
        // pre-execution rejection, while any omitted field falls back to WrittenUnverified
        // instead of relying on serde defaults for `display_id` and `ok`.
        let envelopes = [
            (
                "create_owned",
                r#"{"request_id":42,"op":"create_owned","display_id":0,"ok":false,"error":"invalid_command"}"#,
            ),
            (
                "resize_owned",
                r#"{"request_id":42,"op":"resize_owned","display_id":0,"ok":false,"error":"invalid_command"}"#,
            ),
            (
                "remove_owned",
                r#"{"request_id":42,"op":"remove_owned","display_id":0,"ok":false,"error":"invalid_command"}"#,
            ),
        ];
        for (op, full) in envelopes {
            let full_outcome = classify_control_response_line(full, 42, op, 100);
            assert!(
                matches!(&full_outcome, IddCommandOutcome::Rejected(reason) if reason == IDD_OWNERSHIP_PROTOCOL_UNSUPPORTED),
                "{op} full explicit envelope must stay the narrow pre-execution rejection"
            );

            let missing_single = [
                (
                    "display_id",
                    r#"{"request_id":42,"op":"OP","ok":false,"error":"invalid_command"}"#,
                ),
                (
                    "ok",
                    r#"{"request_id":42,"op":"OP","display_id":0,"error":"invalid_command"}"#,
                ),
                (
                    "op",
                    r#"{"request_id":42,"display_id":0,"ok":false,"error":"invalid_command"}"#,
                ),
                (
                    "error",
                    r#"{"request_id":42,"op":"OP","display_id":0,"ok":false}"#,
                ),
                (
                    "request_id",
                    r#"{"op":"OP","display_id":0,"ok":false,"error":"invalid_command"}"#,
                ),
            ];
            for (field, template) in missing_single {
                let line = template.replace("OP", op);
                let outcome = classify_control_response_line(&line, 42, op, 100);
                assert!(
                    matches!(&outcome, IddCommandOutcome::WrittenUnverified(_)),
                    "{op} missing {field} must remain WrittenUnverified: {line}"
                );
                assert!(!outcome.is_confirmed(), "{op} missing {field} must not confirm");
                assert!(
                    !outcome.is_pre_execution_rejection(),
                    "{op} missing {field} must not claim a pre-execution rejection"
                );
            }

            let missing_double = [
                (
                    "display_id+ok",
                    r#"{"request_id":42,"op":"OP","error":"invalid_command"}"#,
                ),
                (
                    "display_id+error",
                    r#"{"request_id":42,"op":"OP","ok":false}"#,
                ),
                (
                    "ok+error",
                    r#"{"request_id":42,"op":"OP","display_id":0}"#,
                ),
            ];
            for (fields, template) in missing_double {
                let line = template.replace("OP", op);
                let outcome = classify_control_response_line(&line, 42, op, 100);
                assert!(
                    matches!(&outcome, IddCommandOutcome::WrittenUnverified(_)),
                    "{op} missing {fields} must remain WrittenUnverified: {line}"
                );
                assert!(!outcome.is_pre_execution_rejection());
            }

            // Wrong JSON types must not satisfy the explicit-field requirements either.
            for (label, line) in [
                (
                    "string display_id",
                    format!(
                        r#"{{"request_id":42,"op":"{op}","display_id":"0","ok":false,"error":"invalid_command"}}"#
                    ),
                ),
                (
                    "numeric ok",
                    format!(
                        r#"{{"request_id":42,"op":"{op}","display_id":0,"ok":0,"error":"invalid_command"}}"#
                    ),
                ),
                (
                    "null ok",
                    format!(
                        r#"{{"request_id":42,"op":"{op}","display_id":0,"ok":null,"error":"invalid_command"}}"#
                    ),
                ),
            ] {
                let outcome = classify_control_response_line(&line, 42, op, 100);
                assert!(
                    matches!(&outcome, IddCommandOutcome::WrittenUnverified(_)),
                    "{op} {label} must remain WrittenUnverified: {line}"
                );
            }
        }
    }

    #[test]
    fn matching_identity_missing_explicit_ok_stays_written_unverified() {
        // Without an explicit boolean `ok` field the serde default false cannot prove a
        // rejection, even when display_id, op and request_id match the request.
        for (op, line) in [
            (
                "create_owned",
                r#"{"request_id":42,"op":"create_owned","display_id":100,"error":"invalid_command"}"#,
            ),
            (
                "resize_owned",
                r#"{"request_id":42,"op":"resize_owned","display_id":100,"error":"invalid_command"}"#,
            ),
            (
                "remove_owned",
                r#"{"request_id":42,"op":"remove_owned","display_id":100,"error":"invalid_command"}"#,
            ),
            (
                "create_owned",
                r#"{"request_id":42,"op":"create_owned","display_id":100}"#,
            ),
        ] {
            let outcome = classify_control_response_line(line, 42, op, 100);
            assert!(
                matches!(&outcome, IddCommandOutcome::WrittenUnverified(reason) if reason.contains("explicit boolean ok")),
                "{op} missing ok must stay WrittenUnverified: {outcome:?}"
            );
            assert!(!outcome.is_confirmed(), "{op} missing ok must not confirm");
            assert!(
                !outcome.is_pre_execution_rejection(),
                "{op} missing ok must not claim a pre-execution rejection"
            );
        }

        let rejected = classify_control_response_line(
            r#"{"request_id":42,"op":"create_owned","display_id":100,"ok":false,"error":"invalid_command"}"#,
            42,
            "create_owned",
            100,
        );
        assert!(
            matches!(&rejected, IddCommandOutcome::Rejected(reason) if reason == "invalid_command"),
            "explicit ok=false with matching identity must still be rejected: {rejected:?}"
        );

        let applied = classify_control_response_line(
            r#"{"request_id":42,"op":"create_owned","display_id":100,"ok":true,"error":""}"#,
            42,
            "create_owned",
            100,
        );
        assert!(applied.is_confirmed(), "explicit ok=true must stay confirmed");
    }

    struct PartialThenFailWriter {
        bytes: Vec<u8>,
    }

    impl std::io::Write for PartialThenFailWriter {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            if self.bytes.is_empty() {
                self.bytes.extend_from_slice(&buffer[..2]);
                Ok(2)
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "simulated partial write",
                ))
            }
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct FlushFailWriter;

    impl std::io::Write for FlushFailWriter {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "simulated flush failure",
            ))
        }
    }

    #[test]
    fn write_and_flush_failures_are_unverified_for_legacy_and_duplex_pipes() {
        for legacy in [false, true] {
            let mut partial = PartialThenFailWriter { bytes: Vec::new() };
            assert!(matches!(
                write_command_line(&mut partial, b"{}\n", legacy),
                Some(IddCommandOutcome::WrittenUnverified(_))
            ));
            assert_eq!(partial.bytes, b"{}");

            assert!(matches!(
                write_command_line(&mut FlushFailWriter, b"{}\n", legacy),
                Some(IddCommandOutcome::WrittenUnverified(_))
            ));
        }
        assert!(matches!(
            write_command_line(&mut Vec::new(), b"{}\n", true),
            Some(IddCommandOutcome::AcceptedUnverified)
        ));
        assert!(write_command_line(&mut Vec::new(), b"{}\n", false).is_none());
    }
}
