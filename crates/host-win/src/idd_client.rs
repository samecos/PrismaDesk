//! Duplex client for the PrismaDesk IDD control pipe.
//!
//! New drivers acknowledge the actual IddCx result. A legacy write-only driver can only be
//! reported as `AcceptedUnverified`; pipe I/O success is never treated as monitor arrival.

use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct IddControlResponse {
    pub request_id: u64,
    pub op: String,
    pub display_id: u32,
    pub ok: bool,
    pub error: String,
    pub max_monitors: u32,
    pub active_monitors: u32,
    pub has_os_identity: bool,
    pub os_adapter_luid_high: i32,
    pub os_adapter_luid_low: u32,
    pub os_target_id: u32,
    pub has_connector_index: bool,
    pub connector_index: u32,
    pub container_id: String,
}

#[derive(Debug, Clone)]
pub enum IddCommandOutcome {
    Applied(IddControlResponse),
    AcceptedUnverified,
}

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

pub fn parse_control_response(
    line: &str,
    expected_request_id: u64,
) -> Result<IddControlResponse, String> {
    let response: IddControlResponse =
        serde_json::from_str(line.trim()).map_err(|err| format!("invalid IDD response: {err}"))?;
    if expected_request_id != 0
        && response.request_id != 0
        && response.request_id != expected_request_id
    {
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

#[cfg(windows)]
pub fn send_command(
    pipe_path: &str,
    request_id: u64,
    payload: &serde_json::Value,
) -> Result<IddCommandOutcome, String> {
    use std::io::{Read, Write};
    use std::os::windows::io::AsRawHandle;
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Pipes::PeekNamedPipe;

    let mut object = payload
        .as_object()
        .cloned()
        .ok_or_else(|| "IDD command must be a JSON object".to_string())?;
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
            let mut legacy = std::fs::OpenOptions::new()
                .write(true)
                .open(pipe_path)
                .map_err(|err| format!("open IDD pipe {pipe_path}: {err}"))?;
            legacy
                .write_all(line.as_bytes())
                .and_then(|_| legacy.flush())
                .map_err(|err| format!("write legacy IDD command: {err}"))?;
            return Ok(IddCommandOutcome::AcceptedUnverified);
        }
    };
    pipe.write_all(line.as_bytes())
        .and_then(|_| pipe.flush())
        .map_err(|err| format!("write IDD command: {err}"))?;

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut response = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(newline) = response.iter().position(|byte| *byte == b'\n') {
            let line = String::from_utf8(response[..newline].to_vec())
                .map_err(|err| format!("IDD response is not UTF-8: {err}"))?;
            let parsed = parse_control_response(&line, request_id)?;
            validate_response_identity(&parsed, &expected_op, expected_display_id)?;
            return Ok(IddCommandOutcome::Applied(parsed));
        }
        if response.len() > 16 * 1024 {
            return Err("IDD response exceeds 16 KiB".into());
        }
        if Instant::now() >= deadline {
            return Err("timed out waiting for IDD monitor arrival result".into());
        }

        let mut available = 0u32;
        unsafe {
            PeekNamedPipe(
                HANDLE(pipe.as_raw_handle()),
                None,
                0,
                None,
                Some(&mut available),
                None,
            )
        }
        .map_err(|err| format!("PeekNamedPipe(IDD): {err}"))?;
        if available == 0 {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        let read = pipe
            .read(&mut chunk)
            .map_err(|err| format!("read IDD response: {err}"))?;
        if read == 0 {
            return Err("IDD driver closed the pipe without a result".into());
        }
        response.extend_from_slice(&chunk[..read]);
    }
}

#[cfg(not(windows))]
pub fn send_command(
    _pipe_path: &str,
    _request_id: u64,
    _payload: &serde_json::Value,
) -> Result<IddCommandOutcome, String> {
    Err("PrismaDesk IDD is only available on Windows".into())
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
}
