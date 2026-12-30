//! On-demand, zero-daemon Windows console handoff & session-scoped UIPI input helper
//! (`PrismaDeskConsoleHandoff`, capability generation `v2`).
//!
//! This module solves two Windows kernel security boundaries **without** running any always-on
//! background daemon, **without** polling WTS sessions during normal RDP usage, and **without**
//! locking the user's `prismadesk-desktop.exe` binary:
//!
//! 1. **Authenticated RDP-to-Physical-Console Handoff (`tscon`)**:
//!    Physical GPU DXGI Desktop Duplication cannot capture the Microsoft Remote Display indirect
//!    adapter (`rdpidd`), and Windows 10/11 blocks passwordless `tscon.exe <sid> /dest:console`
//!    even for elevated `Administrators` (`Access is denied`, error 5) — only `NT AUTHORITY\SYSTEM`
//!    can re-route an active or disconnected RDP session back to the physical GPU console without
//!    the user's plaintext Windows password.
//!
//! 2. **Session-Scoped UIPI High-Integrity Input Bridge (`Taskmgr.exe` / Admin Windows / UAC)**:
//!    When `prismadesk-desktop.exe` is launched normally (Medium Integrity), Windows User Interface
//!    Privilege Isolation (UIPI) silently drops `SendInput` mouse and keyboard events whenever an
//!    elevated window such as Task Manager (`Taskmgr.exe`), an Administrator terminal, `regedit`,
//!    or an installer takes foreground focus, while DXGI Desktop Duplication continues refreshing
//!    the screen normally.
//!
//! Architecture:
//! - One `SERVICE_DEMAND_START` (manual, never auto-started at boot, `0` processes when idle) SCM
//!   service `PrismaDeskConsoleHandoff` points to an isolated, ACL-locked binary copy at
//!   `%ProgramData%\PrismaDesk\handoff\prismadesk-console-handoff.exe`.
//! - Its service DACL grants `Interactive Users` (`IU`) `(A;;CCLCRP;;;IU)` (`QUERY_CONFIG |
//!   QUERY_STATUS | SERVICE_START`).
//! - For RDP handoff: triggered with `[ "<session_id>" ]` **only after** an inbound peer passes
//!   `Authenticate`; runs `tscon.exe` in Session 0 and exits in ~200 ms.
//! - For UIPI input injection: when a non-elevated host session starts injecting input on the
//!   physical console, it creates an exclusive outbound named pipe
//!   `\\.\pipe\PrismaDeskInput_<pid>_<128bit_nonce>` (`FILE_FLAG_FIRST_PIPE_INSTANCE |
//!   PIPE_REJECT_REMOTE_CLIENTS`, `nMaxInstances = 1`) and triggers `PrismaDeskConsoleHandoff`
//!   with `["input", "<sid>", "<pid>", "<nonce>"]`. The one-shot service validates the caller PID,
//!   console session, and executable name, spawns `--session-input-helper-pid <pid>
//!   --session-input-helper-nonce <nonce>` in that console session using `winlogon.exe`'s `SYSTEM`
//!   token, and immediately stops the Session-0 service. The session helper verifies
//!   `GetNamedPipeServerProcessId == pid` and watches the parent `SYNCHRONIZE` handle so the
//!   moment the remote session disconnects (or the host app exits/crashes), the pipe closes and the
//!   helper process terminates within 1 ms — returning the machine to `0` background processes.

use std::time::Duration;

/// SCM service name of the on-demand one-shot console handoff & UIPI input helper.
pub const HANDOFF_SERVICE_NAME: &str = "PrismaDeskConsoleHandoff";

/// Capability marker embedded in the service description so upgraded clients detect pre-v2
/// `tscon`-only installations and prompt a one-click helper refresh.
pub const HANDOFF_CAPABILITY_MARKER: &str = "[handoff-v2:tscon+uipi-input]";

/// Capability marker embedded in the service description indicating the installed one-shot helper
/// binary supports the `["reset-idd"]` command to restart `Root\PrismaDeskIddDriver`.
pub const HANDOFF_IDD_RESET_MARKER: &str = "[handoff-v3:idd-reset]";

/// Returns `true` when a `PrismaDeskConsoleHandoff` service description advertises `reset-idd`
/// support (`v3+`). Older `v2` binaries ignore unknown args and silently fall back to `tscon`.
pub fn service_description_supports_idd_reset(desc: &str) -> bool {
    desc.contains(HANDOFF_IDD_RESET_MARKER)
}

/// SDDL ACE granting Interactive Users (`IU`) read/query config, query status, and on-demand start
/// rights on the one-shot handoff service, without granting configuration-change (`DC`) or
/// write-DAC (`WD`) permissions.
pub const INTERACTIVE_START_SERVICE_ACE: &str = "(A;;CCLCRP;;;IU)";

/// Fallback complete service DACL SDDL used only if querying the OS default DACL fails.
pub const FALLBACK_SERVICE_DACL_SDDL: &str = "D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)(A;;CCLCSWRPLOCRRC;;;IU)(A;;CCLCSWLOCRRC;;;SU)";

/// Directory DACL locking `%ProgramData%\PrismaDesk\handoff` strictly to `LocalSystem` and
/// `Builtin Administrators` (`PROTECTED_DACL`, inheritance disabled).
pub const HANDOFF_DIR_DACL_SDDL: &str = "D:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

/// WTS session connect state: active interactive session (`WTSActive`).
pub const WTS_STATE_ACTIVE: i32 = 0;
/// WTS session connect state: disconnected interactive session (`WTSDisconnected`).
pub const WTS_STATE_DISCONNECTED: i32 = 4;

/// 2-byte frame magic prefix on the local UIPI input named pipe.
pub const WIRE_INPUT_FRAME_MAGIC: [u8; 2] = *b"PI";
/// Fixed byte width of one serialized [`WireInputRecord`].
pub const WIRE_INPUT_RECORD_LEN: usize = 24;
/// Maximum number of [`WireInputRecord`] items per pipe frame (`12 KiB` payload per chunk).
pub const WIRE_INPUT_MAX_BATCH: usize = 512;

/// Platform-neutral representation of one synthesized mouse or keyboard Win32 `INPUT` item sent
/// across the local session-scoped UIPI input pipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireInputKind {
    /// Win32 `INPUT_MOUSE`.
    Mouse = 0,
    /// Win32 `INPUT_KEYBOARD`.
    Keyboard = 1,
}

/// Fixed 24-byte wire record describing one atomic `SendInput` entry without relying on C union
/// padding across compiler versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireInputRecord {
    /// Discriminant (`Mouse` or `Keyboard`).
    pub kind: WireInputKind,
    /// Virtual-key code (`KEYBDINPUT.wVk`), `0` for mouse or scancode/unicode-only key events.
    pub w_vk: u16,
    /// Hardware scancode or UTF-16 code unit (`KEYBDINPUT.wScan`), `0` for mouse events.
    pub w_scan: u16,
    /// Mouse X coordinate (`MOUSEINPUT.dx`), `0` for keyboard events.
    pub dx: i32,
    /// Mouse Y coordinate (`MOUSEINPUT.dy`), `0` for keyboard events.
    pub dy: i32,
    /// Win32 event flags (`MOUSEINPUT.dwFlags` or `KEYBDINPUT.dwFlags`).
    pub dw_flags: u32,
    /// Wheel delta or X-button selector (`MOUSEINPUT.mouseData`), `0` for keyboard events.
    pub mouse_data: u32,
}

impl WireInputRecord {
    /// Encodes this record into its canonical 24-byte little-endian layout.
    pub fn to_bytes(self) -> [u8; WIRE_INPUT_RECORD_LEN] {
        let mut buf = [0u8; WIRE_INPUT_RECORD_LEN];
        buf[0] = self.kind as u8;
        buf[2..4].copy_from_slice(&self.w_vk.to_le_bytes());
        buf[4..6].copy_from_slice(&self.w_scan.to_le_bytes());
        buf[8..12].copy_from_slice(&self.dx.to_le_bytes());
        buf[12..16].copy_from_slice(&self.dy.to_le_bytes());
        buf[16..20].copy_from_slice(&self.dw_flags.to_le_bytes());
        buf[20..24].copy_from_slice(&self.mouse_data.to_le_bytes());
        buf
    }

    /// Decodes one 24-byte record, returning `None` if `kind` is unknown.
    pub fn from_bytes(buf: &[u8; WIRE_INPUT_RECORD_LEN]) -> Option<Self> {
        let kind = match buf[0] {
            0 => WireInputKind::Mouse,
            1 => WireInputKind::Keyboard,
            _ => return None,
        };
        Some(Self {
            kind,
            w_vk: u16::from_le_bytes([buf[2], buf[3]]),
            w_scan: u16::from_le_bytes([buf[4], buf[5]]),
            dx: i32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]),
            dy: i32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]),
            dw_flags: u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]),
            mouse_data: u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]),
        })
    }
}

/// Encodes `1..=WIRE_INPUT_MAX_BATCH` records into a single framed pipe packet.
pub fn encode_wire_input_frame(records: &[WireInputRecord]) -> Option<Vec<u8>> {
    if records.is_empty() || records.len() > WIRE_INPUT_MAX_BATCH {
        return None;
    }
    let count = records.len() as u16;
    let mut out = Vec::with_capacity(4 + records.len() * WIRE_INPUT_RECORD_LEN);
    out.extend_from_slice(&WIRE_INPUT_FRAME_MAGIC);
    out.extend_from_slice(&count.to_le_bytes());
    for rec in records {
        out.extend_from_slice(&rec.to_bytes());
    }
    Some(out)
}

/// Decodes a framed pipe packet header (`[b'P', b'I', count_lo, count_hi]`), returning the record
/// count when valid (`1..=WIRE_INPUT_MAX_BATCH`).
pub fn decode_wire_input_frame_header(header: &[u8; 4]) -> Option<usize> {
    if header[0..2] != WIRE_INPUT_FRAME_MAGIC {
        return None;
    }
    let count = u16::from_le_bytes([header[2], header[3]]) as usize;
    (1..=WIRE_INPUT_MAX_BATCH).contains(&count).then_some(count)
}

/// Decodes `count` contiguous 24-byte records from `payload`.
pub fn decode_wire_input_records(payload: &[u8], count: usize) -> Option<Vec<WireInputRecord>> {
    if count == 0 || count > WIRE_INPUT_MAX_BATCH || payload.len() != count * WIRE_INPUT_RECORD_LEN
    {
        return None;
    }
    let mut out = Vec::with_capacity(count);
    for chunk in payload.chunks_exact(WIRE_INPUT_RECORD_LEN) {
        let arr: &[u8; WIRE_INPUT_RECORD_LEN] = chunk.try_into().ok()?;
        out.push(WireInputRecord::from_bytes(arr)?);
    }
    Some(out)
}

/// Snapshot of one WTS session considered for physical console reattachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCandidate {
    /// Numeric WTS session identifier.
    pub session_id: u32,
    /// WTS connection state (`WTS_STATE_ACTIVE`, `WTS_STATE_DISCONNECTED`, etc.).
    pub state: i32,
    /// Trimmed non-empty logged-in username associated with this session.
    pub username: String,
    /// Whether this session currently hosts a running PrismaDesk process.
    pub has_prismadesk_process: bool,
}

/// Policy rejection reasons when evaluating whether a session may claim the physical console.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffPolicyError {
    /// Another different interactive user is currently logged onto the physical console.
    ConsoleOccupiedByOtherUser {
        console_session_id: u32,
        console_user: String,
    },
    /// The caller requested a specific `session_id` that does not match any eligible user session.
    RequestedSessionIneligible(u32),
}

impl std::fmt::Display for HandoffPolicyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ConsoleOccupiedByOtherUser {
                console_session_id,
                console_user,
            } => write!(
                f,
                "物理控制台（会话 {console_session_id}）当前已有其他本地用户「{console_user}」登录，已拒绝抢占物理屏幕"
            ),
            Self::RequestedSessionIneligible(sid) => {
                write!(f, "请求切换的会话 ID ({sid}) 不是有效的已登录交互用户会话")
            }
        }
    }
}

/// Appends [`INTERACTIVE_START_SERVICE_ACE`] idempotently to a service DACL SDDL string.
pub fn append_interactive_start_ace_to_dacl_sddl(base_dacl_sddl: &str) -> String {
    let trimmed = base_dacl_sddl.trim();
    if trimmed.is_empty() || !trimmed[..2.min(trimmed.len())].eq_ignore_ascii_case("D:") {
        return FALLBACK_SERVICE_DACL_SDDL.to_string();
    }
    if trimmed
        .to_ascii_uppercase()
        .contains(&INTERACTIVE_START_SERVICE_ACE.to_ascii_uppercase())
    {
        return trimmed.to_string();
    }
    if let Some(sacl_idx) = trimmed.to_ascii_uppercase().find("S:") {
        let mut out = String::with_capacity(trimmed.len() + INTERACTIVE_START_SERVICE_ACE.len());
        out.push_str(&trimmed[..sacl_idx]);
        out.push_str(INTERACTIVE_START_SERVICE_ACE);
        out.push_str(&trimmed[sacl_idx..]);
        out
    } else {
        format!("{trimmed}{INTERACTIVE_START_SERVICE_ACE}")
    }
}

/// Parses the optional numeric `session_id` argument passed to `ServiceMain` via `StartServiceW`.
pub fn parse_requested_session_arg(arg: &str) -> Option<u32> {
    let trimmed = arg.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let sid = trimmed.parse::<u32>().ok()?;
    (sid != 0 && sid != u32::MAX).then_some(sid)
}

/// Strictly validates the 32-character lowercase hex nonce used to name a single-use UIPI input
/// named pipe (`128` bits of entropy; zero special characters, spaces or path separators).
pub fn is_valid_pipe_nonce(nonce: &str) -> bool {
    nonce.len() == 32
        && nonce
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Exact PnP HardwareId registered by `drivers/prismadesk-idd/PrismaDeskIddDriver.inf`.
pub const PRISMADESK_IDD_HARDWARE_ID: &str = r"Root\PrismaDeskIddDriver";

/// Returns `true` when a `REG_MULTI_SZ` UTF-16 buffer contains an exact case-insensitive match
/// for [`PRISMADESK_IDD_HARDWARE_ID`].
pub fn multi_sz_contains_prismadesk_idd_hwid(multi_sz: &[u16]) -> bool {
    let mut start = 0usize;
    for (idx, &unit) in multi_sz.iter().enumerate() {
        if unit == 0 {
            if idx == start {
                break;
            }
            let item = String::from_utf16_lossy(&multi_sz[start..idx]);
            if item.eq_ignore_ascii_case(PRISMADESK_IDD_HARDWARE_ID) {
                return true;
            }
            start = idx + 1;
        }
    }
    if start < multi_sz.len() {
        let item = String::from_utf16_lossy(&multi_sz[start..]);
        if item.eq_ignore_ascii_case(PRISMADESK_IDD_HARDWARE_ID) {
            return true;
        }
    }
    false
}

/// Parses and validates `["input", session_id, caller_pid, pipe_nonce]` arguments passed to
/// `PrismaDeskConsoleHandoff`.
pub fn parse_input_helper_service_args(
    sid_arg: &str,
    pid_arg: &str,
    nonce_arg: &str,
) -> Option<(u32, u32, String)> {
    let sid = parse_requested_session_arg(sid_arg)?;
    let pid_trimmed = pid_arg.trim();
    if pid_trimmed.is_empty() || !pid_trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let pid = pid_trimmed.parse::<u32>().ok()?;
    if pid == 0 {
        return None;
    }
    let nonce = nonce_arg.trim();
    if !is_valid_pipe_nonce(nonce) {
        return None;
    }
    Some((sid, pid, nonce.to_string()))
}

/// Pure policy selector deciding which user session (if any) should be reattached to `/dest:console`.
///
/// Exclusive takeover policy: once an operator authenticates via PrismaDesk, their target host
/// session claims the physical GPU console (kicking off RDP and displacing any other session from
/// the console), while all other active remote sessions on the machine are disconnected.
pub fn select_handoff_target_session(
    requested_sid: Option<u32>,
    console_sid: Option<u32>,
    _console_user: Option<&str>,
    candidates: &[SessionCandidate],
) -> Result<Option<u32>, HandoffPolicyError> {
    if let Some(req) = requested_sid {
        if req == 0 || req == u32::MAX {
            return Err(HandoffPolicyError::RequestedSessionIneligible(req));
        }
        if console_sid == Some(req) {
            return Ok(None);
        }
        let Some(matched) = candidates.iter().find(|c| {
            c.session_id == req
                && c.session_id != 0
                && Some(c.session_id) != console_sid
                && !c.username.trim().is_empty()
                && (c.state == WTS_STATE_ACTIVE || c.state == WTS_STATE_DISCONNECTED)
        }) else {
            return Err(HandoffPolicyError::RequestedSessionIneligible(req));
        };
        return Ok(Some(matched.session_id));
    }

    let mut eligible: Vec<&SessionCandidate> = candidates
        .iter()
        .filter(|c| {
            c.session_id != 0
                && Some(c.session_id) != console_sid
                && !c.username.trim().is_empty()
                && (c.state == WTS_STATE_ACTIVE || c.state == WTS_STATE_DISCONNECTED)
        })
        .collect();

    eligible.sort_by_key(|c| {
        (
            !c.has_prismadesk_process,
            if c.state == WTS_STATE_ACTIVE { 0 } else { 1 },
            c.session_id,
        )
    });

    Ok(eligible.first().map(|c| c.session_id))
}

/// Pure selector returning every *other* connected/active WTS session ID that must be disconnected
/// (`WTSDisconnectSession`) once `keep_session_id` takes exclusive control.
///
/// Session `0` (Windows services) and `keep_session_id` itself are never disconnected; every other
/// session in `WTS_STATE_ACTIVE` (`0`) or `WTSConnected` (`1`) is evicted.
pub fn select_other_active_sessions_to_evict(
    keep_session_id: u32,
    all_sessions: &[(u32, i32)],
) -> Vec<u32> {
    const WTS_STATE_CONNECTED: i32 = 1;
    all_sessions
        .iter()
        .filter_map(|&(sid, state)| {
            (sid != 0
                && sid != u32::MAX
                && sid != keep_session_id
                && (state == WTS_STATE_ACTIVE || state == WTS_STATE_CONNECTED))
                .then_some(sid)
        })
        .collect()
}

#[cfg(windows)]
mod win_impl {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::ffi::{OsStr, OsString, c_void};
    use std::mem::{size_of, zeroed};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::ptr;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::thread;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};
    use tracing::{debug, info, warn};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_MOUSE, KEYBD_EVENT_FLAGS, MOUSE_EVENT_FLAGS,
    };

    #[allow(non_camel_case_types)]
    type BOOL = i32;
    #[allow(non_camel_case_types)]
    type DWORD = u32;
    #[allow(non_camel_case_types)]
    type WORD = u16;
    #[allow(non_camel_case_types)]
    type LPVOID = *mut c_void;
    #[allow(non_camel_case_types)]
    type LPCVOID = *const c_void;
    #[allow(non_camel_case_types)]
    type HANDLE = *mut c_void;
    #[allow(non_camel_case_types)]
    type SC_HANDLE = *mut c_void;
    #[allow(non_camel_case_types)]
    type SERVICE_STATUS_HANDLE = *mut c_void;
    #[allow(non_camel_case_types)]
    type LPWSTR = *mut u16;
    #[allow(non_camel_case_types)]
    type LPCWSTR = *const u16;
    #[allow(non_camel_case_types)]
    type HWND = *mut c_void;
    #[allow(non_camel_case_types)]
    type HINSTANCE = *mut c_void;

    type ServiceMainFn = Option<unsafe extern "system" fn(DWORD, *mut LPWSTR)>;
    type HandlerExFn = Option<unsafe extern "system" fn(DWORD, DWORD, LPVOID, LPVOID) -> DWORD>;

    const HANDOFF_SERVICE_DISPLAY_NAME: &str = "PrismaDesk Console & UIPI Input Helper";
    const HANDOFF_SERVICE_DESCRIPTION: &str = "PrismaDesk on-demand one-shot RDP console handoff and session-scoped UIPI input helper (zero background process when idle) [handoff-v2:tscon+uipi-input] [handoff-v3:idd-reset]";

    const SC_MANAGER_CONNECT: DWORD = 0x0001;
    const SC_MANAGER_ALL_ACCESS: DWORD = 0x000F_003F;
    const SERVICE_QUERY_CONFIG: DWORD = 0x0001;
    const SERVICE_QUERY_STATUS: DWORD = 0x0004;
    const SERVICE_START: DWORD = 0x0010;
    const SERVICE_STOP: DWORD = 0x0020;
    const DELETE: DWORD = 0x0001_0000;
    const SERVICE_ALL_ACCESS: DWORD = 0x000F_01FF;

    const SERVICE_WIN32_OWN_PROCESS: DWORD = 0x0000_0010;
    const SERVICE_DEMAND_START: DWORD = 0x0000_0003;
    const SERVICE_ERROR_NORMAL: DWORD = 0x0000_0001;
    const SERVICE_CONFIG_DESCRIPTION: DWORD = 1;

    const SERVICE_STOPPED: DWORD = 0x0000_0001;
    const SERVICE_START_PENDING: DWORD = 0x0000_0002;
    const SERVICE_RUNNING: DWORD = 0x0000_0004;
    const SERVICE_CONTROL_INTERROGATE: DWORD = 0x0000_0004;

    const NO_ERROR: DWORD = 0;
    const ERROR_BROKEN_PIPE: DWORD = 109;
    const ERROR_CALL_NOT_IMPLEMENTED: DWORD = 120;
    const ERROR_INSUFFICIENT_BUFFER: DWORD = 122;
    const ERROR_PIPE_NOT_CONNECTED: DWORD = 233;
    const ERROR_PIPE_CONNECTED: DWORD = 535;
    const ERROR_IO_PENDING: DWORD = 997;
    const ERROR_SERVICE_ALREADY_RUNNING: DWORD = 1056;
    const ERROR_SERVICE_DOES_NOT_EXIST: DWORD = 1060;
    const ERROR_SERVICE_NOT_ACTIVE: DWORD = 1062;
    const ERROR_SERVICE_MARKED_FOR_DELETE: DWORD = 1072;

    const DACL_SECURITY_INFORMATION: DWORD = 0x0000_0004;
    const PROTECTED_DACL_SECURITY_INFORMATION: DWORD = 0x8000_0000;
    const SDDL_REVISION_1: DWORD = 1;
    const SE_FILE_OBJECT: u32 = 1;

    const PROCESS_QUERY_INFORMATION: DWORD = 0x0400;
    const PROCESS_QUERY_LIMITED_INFORMATION: DWORD = 0x1000;
    const SYNCHRONIZE_RIGHT: DWORD = 0x0010_0000;

    const TOKEN_ASSIGN_PRIMARY: DWORD = 0x0001;
    const TOKEN_DUPLICATE: DWORD = 0x0002;
    const TOKEN_QUERY: DWORD = 0x0008;
    const MAXIMUM_ALLOWED: DWORD = 0x0200_0000;
    const SECURITY_IMPERSONATION: DWORD = 2;
    const TOKEN_PRIMARY: DWORD = 1;
    const TOKEN_USER_CLASS: DWORD = 1;
    const TOKEN_SESSION_ID: DWORD = 12;
    const TOKEN_ELEVATION_CLASS: DWORD = 20;
    const WIN_LOCAL_SYSTEM_SID: u32 = 22;

    const WTS_CURRENT_SERVER_HANDLE: HANDLE = ptr::null_mut();
    const WTS_USER_NAME: DWORD = 5;
    const WTS_CLIENT_PROTOCOL_TYPE: DWORD = 16;
    const WTS_PROTOCOL_CONSOLE: u16 = 0;
    const WTS_PROTOCOL_RDP: u16 = 2;
    const INVALID_SESSION_ID: DWORD = 0xFFFF_FFFF;

    const INVALID_HANDLE_VALUE: HANDLE = (-1isize) as HANDLE;
    const TH32CS_SNAPPROCESS: DWORD = 0x0000_0002;
    const MAX_PATH: usize = 260;
    const CREATE_NO_WINDOW: DWORD = 0x0800_0000;
    const CREATE_UNICODE_ENVIRONMENT: DWORD = 0x0000_0400;
    const STARTF_USESHOWWINDOW: DWORD = 0x0000_0001;
    const SW_HIDE: WORD = 0;
    const SW_HIDE_I32: i32 = 0;

    // Named pipe & I/O constants
    const PIPE_ACCESS_OUTBOUND: DWORD = 0x0000_0002;
    const FILE_FLAG_FIRST_PIPE_INSTANCE: DWORD = 0x0008_0000;
    const FILE_FLAG_OVERLAPPED: DWORD = 0x4000_0000;
    const PIPE_TYPE_BYTE: DWORD = 0x0000_0000;
    const PIPE_READMODE_BYTE: DWORD = 0x0000_0000;
    const PIPE_WAIT: DWORD = 0x0000_0000;
    const PIPE_REJECT_REMOTE_CLIENTS: DWORD = 0x0000_0008;
    const GENERIC_READ_RIGHT: DWORD = 0x8000_0000;
    const OPEN_EXISTING: DWORD = 3;
    const WAIT_OBJECT_0: DWORD = 0x0000_0000;
    const INFINITE: DWORD = 0xFFFF_FFFF;

    #[repr(C)]
    struct SERVICE_TABLE_ENTRYW {
        lp_service_name: LPWSTR,
        lp_service_proc: ServiceMainFn,
    }

    #[repr(C)]
    struct SERVICE_STATUS {
        dw_service_type: DWORD,
        dw_current_state: DWORD,
        dw_controls_accepted: DWORD,
        dw_win32_exit_code: DWORD,
        dw_service_specific_exit_code: DWORD,
        dw_check_point: DWORD,
        dw_wait_hint: DWORD,
    }

    #[repr(C)]
    struct SERVICE_DESCRIPTIONW {
        lp_description: LPWSTR,
    }

    #[repr(C)]
    struct WTS_SESSION_INFOW {
        session_id: DWORD,
        p_win_station_name: LPWSTR,
        state: i32,
    }

    #[repr(C)]
    struct TOKEN_ELEVATION {
        token_is_elevated: DWORD,
    }

    #[repr(C)]
    struct SID_AND_ATTRIBUTES {
        sid: LPVOID,
        attributes: DWORD,
    }

    #[repr(C)]
    struct TOKEN_USER {
        user: SID_AND_ATTRIBUTES,
    }

    #[repr(C)]
    struct PROCESSENTRY32W {
        dw_size: DWORD,
        cnt_usage: DWORD,
        th32_process_id: DWORD,
        th32_default_heap_id: usize,
        th32_module_id: DWORD,
        cnt_threads: DWORD,
        th32_parent_process_id: DWORD,
        pc_pri_class_base: i32,
        dw_flags: DWORD,
        sz_exe_file: [u16; MAX_PATH],
    }

    #[repr(C)]
    struct STARTUPINFOW {
        cb: DWORD,
        lp_reserved: LPWSTR,
        lp_desktop: LPWSTR,
        lp_title: LPWSTR,
        dw_x: DWORD,
        dw_y: DWORD,
        dw_x_size: DWORD,
        dw_y_size: DWORD,
        dw_x_count_chars: DWORD,
        dw_y_count_chars: DWORD,
        dw_fill_attribute: DWORD,
        dw_flags: DWORD,
        w_show_window: WORD,
        cb_reserved2: WORD,
        lp_reserved2: *mut u8,
        h_std_input: HANDLE,
        h_std_output: HANDLE,
        h_std_error: HANDLE,
    }

    #[repr(C)]
    struct PROCESS_INFORMATION {
        h_process: HANDLE,
        h_thread: HANDLE,
        dw_process_id: DWORD,
        dw_thread_id: DWORD,
    }

    #[repr(C)]
    struct OVERLAPPED {
        internal: usize,
        internal_high: usize,
        offset: DWORD,
        offset_high: DWORD,
        h_event: HANDLE,
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenSCManagerW(
            lp_machine_name: LPCWSTR,
            lp_database_name: LPCWSTR,
            dw_desired_access: DWORD,
        ) -> SC_HANDLE;
        fn OpenServiceW(
            h_sc_manager: SC_HANDLE,
            lp_service_name: LPCWSTR,
            dw_desired_access: DWORD,
        ) -> SC_HANDLE;
        fn CreateServiceW(
            h_sc_manager: SC_HANDLE,
            lp_service_name: LPCWSTR,
            lp_display_name: LPCWSTR,
            dw_desired_access: DWORD,
            dw_service_type: DWORD,
            dw_start_type: DWORD,
            dw_error_control: DWORD,
            lp_binary_path_name: LPCWSTR,
            lp_load_order_group: LPCWSTR,
            lpdw_tag_id: *mut DWORD,
            lp_dependencies: LPCWSTR,
            lp_service_start_name: LPCWSTR,
            lp_password: LPCWSTR,
        ) -> SC_HANDLE;
        fn ChangeServiceConfigW(
            h_service: SC_HANDLE,
            dw_service_type: DWORD,
            dw_start_type: DWORD,
            dw_error_control: DWORD,
            lp_binary_path_name: LPCWSTR,
            lp_load_order_group: LPCWSTR,
            lpdw_tag_id: *mut DWORD,
            lp_dependencies: LPCWSTR,
            lp_service_start_name: LPCWSTR,
            lp_password: LPCWSTR,
            lp_display_name: LPCWSTR,
        ) -> BOOL;
        fn ChangeServiceConfig2W(
            h_service: SC_HANDLE,
            dw_info_level: DWORD,
            lp_info: *const c_void,
        ) -> BOOL;
        fn QueryServiceConfig2W(
            h_service: SC_HANDLE,
            dw_info_level: DWORD,
            lp_buffer: *mut u8,
            cb_buf_size: DWORD,
            pcb_bytes_needed: *mut DWORD,
        ) -> BOOL;
        fn StartServiceW(
            h_service: SC_HANDLE,
            dw_num_service_args: DWORD,
            lp_service_arg_vectors: *const LPCWSTR,
        ) -> BOOL;
        fn ControlService(
            h_service: SC_HANDLE,
            dw_control: DWORD,
            lp_service_status: *mut SERVICE_STATUS,
        ) -> BOOL;
        fn QueryServiceStatus(h_service: SC_HANDLE, lp_service_status: *mut SERVICE_STATUS)
        -> BOOL;
        fn DeleteService(h_service: SC_HANDLE) -> BOOL;
        fn CloseServiceHandle(h_sc_object: SC_HANDLE) -> BOOL;
        fn QueryServiceObjectSecurity(
            h_service: SC_HANDLE,
            dw_security_information: DWORD,
            lp_security_descriptor: LPVOID,
            cb_buf_size: DWORD,
            pcb_bytes_needed: *mut DWORD,
        ) -> BOOL;
        fn SetServiceObjectSecurity(
            h_service: SC_HANDLE,
            dw_security_information: DWORD,
            lp_security_descriptor: LPVOID,
        ) -> BOOL;
        fn ConvertSecurityDescriptorToStringSecurityDescriptorW(
            security_descriptor: LPVOID,
            requested_string_sd_revision: DWORD,
            security_information: DWORD,
            string_security_descriptor: *mut LPWSTR,
            string_security_descriptor_len: *mut DWORD,
        ) -> BOOL;
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            string_security_descriptor: LPCWSTR,
            string_sd_revision: DWORD,
            security_descriptor: *mut LPVOID,
            security_descriptor_size: *mut DWORD,
        ) -> BOOL;
        fn GetSecurityDescriptorDacl(
            p_security_descriptor: LPVOID,
            lpb_dacl_present: *mut BOOL,
            p_dacl: *mut LPVOID,
            lpb_dacl_defaulted: *mut BOOL,
        ) -> BOOL;
        fn SetNamedSecurityInfoW(
            p_object_name: LPWSTR,
            object_type: u32,
            security_info: DWORD,
            psid_owner: LPVOID,
            psid_group: LPVOID,
            p_dacl: LPVOID,
            p_sacl: LPVOID,
        ) -> DWORD;

        fn StartServiceCtrlDispatcherW(lp_service_start_table: *const SERVICE_TABLE_ENTRYW)
        -> BOOL;
        fn RegisterServiceCtrlHandlerExW(
            lp_service_name: LPCWSTR,
            lp_handler_proc: HandlerExFn,
            lp_context: LPVOID,
        ) -> SERVICE_STATUS_HANDLE;
        fn SetServiceStatus(
            h_service_status: SERVICE_STATUS_HANDLE,
            lp_service_status: *const SERVICE_STATUS,
        ) -> BOOL;

        fn OpenProcessToken(
            process_handle: HANDLE,
            desired_access: DWORD,
            token_handle: *mut HANDLE,
        ) -> BOOL;
        fn DuplicateTokenEx(
            h_existing_token: HANDLE,
            dw_desired_access: DWORD,
            lp_token_attributes: LPCVOID,
            impersonation_level: DWORD,
            token_type: DWORD,
            ph_new_token: *mut HANDLE,
        ) -> BOOL;
        fn GetTokenInformation(
            token_handle: HANDLE,
            token_information_class: DWORD,
            token_information: LPVOID,
            token_information_length: DWORD,
            return_length: *mut DWORD,
        ) -> BOOL;
        fn SetTokenInformation(
            token_handle: HANDLE,
            token_information_class: DWORD,
            token_information: LPCVOID,
            token_information_length: DWORD,
        ) -> BOOL;
        fn IsWellKnownSid(p_sid: LPVOID, well_known_sid_type: u32) -> BOOL;
        fn CreateProcessAsUserW(
            h_token: HANDLE,
            lp_application_name: LPCWSTR,
            lp_command_line: LPWSTR,
            lp_process_attributes: LPCVOID,
            lp_thread_attributes: LPCVOID,
            b_inherit_handles: BOOL,
            dw_creation_flags: DWORD,
            lp_environment: LPVOID,
            lp_current_directory: LPCWSTR,
            lp_startup_info: *const STARTUPINFOW,
            lp_process_information: *mut PROCESS_INFORMATION,
        ) -> BOOL;
        /// `RtlGenRandom` (`SystemFunction036`): OS CSPRNG available on every Windows release.
        fn SystemFunction036(random_buffer: *mut u8, random_buffer_length: u32) -> u8;
    }

    #[link(name = "userenv")]
    unsafe extern "system" {
        fn CreateEnvironmentBlock(
            lp_environment: *mut LPVOID,
            h_token: HANDLE,
            b_inherit: BOOL,
        ) -> BOOL;
        fn DestroyEnvironmentBlock(lp_environment: LPVOID) -> BOOL;
    }

    #[link(name = "wtsapi32")]
    unsafe extern "system" {
        fn WTSEnumerateSessionsW(
            h_server: HANDLE,
            reserved: DWORD,
            version: DWORD,
            pp_session_info: *mut *mut WTS_SESSION_INFOW,
            p_count: *mut DWORD,
        ) -> BOOL;
        fn WTSQuerySessionInformationW(
            h_server: HANDLE,
            session_id: DWORD,
            wts_info_class: DWORD,
            pp_buffer: *mut LPVOID,
            p_bytes_returned: *mut DWORD,
        ) -> BOOL;
        fn WTSDisconnectSession(h_server: HANDLE, session_id: DWORD, b_wait: BOOL) -> BOOL;
        fn WTSFreeMemory(p_memory: LPVOID);
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLastError() -> DWORD;
        fn GetCurrentProcess() -> HANDLE;
        fn GetCurrentProcessId() -> DWORD;
        fn GetCurrentThreadId() -> DWORD;
        fn OpenProcess(
            dw_desired_access: DWORD,
            b_inherit_handle: BOOL,
            dw_process_id: DWORD,
        ) -> HANDLE;
        fn QueryFullProcessImageNameW(
            h_process: HANDLE,
            dw_flags: DWORD,
            lp_exe_name: LPWSTR,
            lpdw_size: *mut DWORD,
        ) -> BOOL;
        fn ProcessIdToSessionId(dw_process_id: DWORD, p_session_id: *mut DWORD) -> BOOL;
        fn WTSGetActiveConsoleSessionId() -> DWORD;
        fn CloseHandle(h_object: HANDLE) -> BOOL;
        fn LocalFree(h_mem: LPVOID) -> LPVOID;
        fn GetSystemDirectoryW(lp_buffer: LPWSTR, u_size: DWORD) -> DWORD;
        fn CreateToolhelp32Snapshot(dw_flags: DWORD, th32_process_id: DWORD) -> HANDLE;
        fn Process32FirstW(h_snapshot: HANDLE, lppe: *mut PROCESSENTRY32W) -> BOOL;
        fn Process32NextW(h_snapshot: HANDLE, lppe: *mut PROCESSENTRY32W) -> BOOL;

        fn CreateNamedPipeW(
            lp_name: LPCWSTR,
            dw_open_mode: DWORD,
            dw_pipe_mode: DWORD,
            n_max_instances: DWORD,
            n_out_buffer_size: DWORD,
            n_in_buffer_size: DWORD,
            n_default_time_out: DWORD,
            lp_security_attributes: LPCVOID,
        ) -> HANDLE;
        fn ConnectNamedPipe(h_named_pipe: HANDLE, lp_overlapped: *mut OVERLAPPED) -> BOOL;
        fn DisconnectNamedPipe(h_named_pipe: HANDLE) -> BOOL;
        fn GetNamedPipeServerProcessId(pipe: HANDLE, server_process_id: *mut DWORD) -> BOOL;
        fn GetNamedPipeClientProcessId(pipe: HANDLE, client_process_id: *mut DWORD) -> BOOL;
        fn CreateFileW(
            lp_file_name: LPCWSTR,
            dw_desired_access: DWORD,
            dw_share_mode: DWORD,
            lp_security_attributes: LPCVOID,
            dw_creation_disposition: DWORD,
            dw_flags_and_attributes: DWORD,
            h_template_file: HANDLE,
        ) -> HANDLE;
        fn ReadFile(
            h_file: HANDLE,
            lp_buffer: *mut u8,
            n_number_of_bytes_to_read: DWORD,
            lp_number_of_bytes_read: *mut DWORD,
            lp_overlapped: *mut OVERLAPPED,
        ) -> BOOL;
        fn WriteFile(
            h_file: HANDLE,
            lp_buffer: *const u8,
            n_number_of_bytes_to_write: DWORD,
            lp_number_of_bytes_written: *mut DWORD,
            lp_overlapped: *mut OVERLAPPED,
        ) -> BOOL;
        fn CreateEventW(
            lp_event_attributes: LPCVOID,
            b_manual_reset: BOOL,
            b_initial_state: BOOL,
            lp_name: LPCWSTR,
        ) -> HANDLE;
        fn ResetEvent(h_event: HANDLE) -> BOOL;
        fn WaitForSingleObject(h_handle: HANDLE, dw_milliseconds: DWORD) -> DWORD;
        fn GetOverlappedResult(
            h_file: HANDLE,
            lp_overlapped: *const OVERLAPPED,
            lp_number_of_bytes_transferred: *mut DWORD,
            b_wait: BOOL,
        ) -> BOOL;
        fn CancelIo(h_file: HANDLE) -> BOOL;
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteW(
            hwnd: HWND,
            lp_operation: LPCWSTR,
            lp_file: LPCWSTR,
            lp_parameters: LPCWSTR,
            lp_directory: LPCWSTR,
            n_show_cmd: i32,
        ) -> HINSTANCE;
    }

    const DIGCF_PRESENT: DWORD = 0x0000_0002;
    const SPDRP_HARDWAREID: DWORD = 0x0000_0001;
    const DIF_PROPERTYCHANGE: DWORD = 0x0000_0012;
    const DICS_PROPCHANGE: DWORD = 0x0000_0003;
    const DICS_FLAG_GLOBAL: DWORD = 0x0000_0001;
    const ERROR_NO_MORE_ITEMS: DWORD = 259;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct GUID {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    /// Standard Windows Display adapter class GUID (`{4D36E968-E325-11CE-BFC1-08002BE10318}`).
    const GUID_DEVCLASS_DISPLAY: GUID = GUID {
        data1: 0x4D36_E968,
        data2: 0xE325,
        data3: 0x11CE,
        data4: [0xBF, 0xC1, 0x08, 0x00, 0x2B, 0xE1, 0x03, 0x18],
    };

    #[repr(C)]
    struct SP_DEVINFO_DATA {
        cb_size: DWORD,
        class_guid: GUID,
        dev_inst: DWORD,
        reserved: usize,
    }

    #[repr(C)]
    struct SP_CLASSINSTALL_HEADER {
        cb_size: DWORD,
        install_function: DWORD,
    }

    #[repr(C)]
    struct SP_PROPCHANGE_PARAMS {
        class_install_header: SP_CLASSINSTALL_HEADER,
        state_change: DWORD,
        scope: DWORD,
        hw_profile: DWORD,
    }

    #[link(name = "setupapi")]
    unsafe extern "system" {
        fn SetupDiGetClassDevsW(
            class_guid: *const GUID,
            enumerator: LPCWSTR,
            hwnd_parent: HWND,
            flags: DWORD,
        ) -> HANDLE;
        fn SetupDiEnumDeviceInfo(
            device_info_set: HANDLE,
            member_index: DWORD,
            device_info_data: *mut SP_DEVINFO_DATA,
        ) -> BOOL;
        fn SetupDiGetDeviceRegistryPropertyW(
            device_info_set: HANDLE,
            device_info_data: *const SP_DEVINFO_DATA,
            property: DWORD,
            property_reg_data_type: *mut DWORD,
            property_buffer: *mut u8,
            property_buffer_size: DWORD,
            required_size: *mut DWORD,
        ) -> BOOL;
        fn SetupDiGetDeviceInstanceIdW(
            device_info_set: HANDLE,
            device_info_data: *const SP_DEVINFO_DATA,
            device_instance_id: LPWSTR,
            device_instance_id_size: DWORD,
            required_size: *mut DWORD,
        ) -> BOOL;
        fn SetupDiSetClassInstallParamsW(
            device_info_set: HANDLE,
            device_info_data: *const SP_DEVINFO_DATA,
            class_install_params: *const SP_CLASSINSTALL_HEADER,
            class_install_params_size: DWORD,
        ) -> BOOL;
        fn SetupDiCallClassInstaller(
            install_function: DWORD,
            device_info_set: HANDLE,
            device_info_data: *const SP_DEVINFO_DATA,
        ) -> BOOL;
        fn SetupDiDestroyDeviceInfoList(device_info_set: HANDLE) -> BOOL;
    }

    struct DevInfoSetGuard(HANDLE);
    impl Drop for DevInfoSetGuard {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    SetupDiDestroyDeviceInfoList(self.0);
                }
            }
        }
    }

    /// Restarts only the `Root\PrismaDeskIddDriver` display device via SetupAPI
    /// (`DIF_PROPERTYCHANGE` / `DICS_PROPCHANGE`) so orphaned virtual monitors inside `WUDFHost`
    /// are purged without touching physical GPUs or Microsoft Remote Display Adapter.
    ///
    /// Returns `Ok(true)` when the device was found and restarted, `Ok(false)` when not present,
    /// and `Err(...)` when SetupAPI rejected the operation (typically missing admin rights).
    pub fn restart_prismadesk_idd_device() -> Result<bool, String> {
        unsafe {
            let dev_info = SetupDiGetClassDevsW(
                &GUID_DEVCLASS_DISPLAY,
                ptr::null(),
                ptr::null_mut(),
                DIGCF_PRESENT,
            );
            if dev_info.is_null() || dev_info == INVALID_HANDLE_VALUE {
                return Err(format!(
                    "SetupDiGetClassDevsW failed (Win32 error {})",
                    GetLastError()
                ));
            }
            let _guard = DevInfoSetGuard(dev_info);

            let mut index: DWORD = 0;
            let mut matched = false;
            loop {
                let mut dev_data: SP_DEVINFO_DATA = zeroed();
                dev_data.cb_size = size_of::<SP_DEVINFO_DATA>() as DWORD;
                if SetupDiEnumDeviceInfo(dev_info, index, &mut dev_data) == 0 {
                    let err = GetLastError();
                    if err == ERROR_NO_MORE_ITEMS {
                        break;
                    }
                    return Err(format!("SetupDiEnumDeviceInfo failed (Win32 error {err})"));
                }
                index += 1;

                let mut needed: DWORD = 0;
                let mut reg_type: DWORD = 0;
                let _ = SetupDiGetDeviceRegistryPropertyW(
                    dev_info,
                    &dev_data,
                    SPDRP_HARDWAREID,
                    &mut reg_type,
                    ptr::null_mut(),
                    0,
                    &mut needed,
                );
                if needed < 2 {
                    continue;
                }
                let mut buf = vec![0u8; needed as usize];
                if SetupDiGetDeviceRegistryPropertyW(
                    dev_info,
                    &dev_data,
                    SPDRP_HARDWAREID,
                    &mut reg_type,
                    buf.as_mut_ptr(),
                    needed,
                    &mut needed,
                ) == 0
                {
                    continue;
                }
                let units: Vec<u16> = buf[..(needed as usize)]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                if !multi_sz_contains_prismadesk_idd_hwid(&units) {
                    continue;
                }

                let mut instance_id = String::new();
                let mut id_buf = vec![0u16; 512];
                let mut id_req: DWORD = 0;
                if SetupDiGetDeviceInstanceIdW(
                    dev_info,
                    &dev_data,
                    id_buf.as_mut_ptr(),
                    id_buf.len() as DWORD,
                    &mut id_req,
                ) != 0
                    && id_req > 0
                {
                    let len = id_buf
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or((id_req as usize).min(id_buf.len()));
                    instance_id = OsString::from_wide(&id_buf[..len])
                        .to_string_lossy()
                        .into_owned();
                }

                let params = SP_PROPCHANGE_PARAMS {
                    class_install_header: SP_CLASSINSTALL_HEADER {
                        cb_size: size_of::<SP_CLASSINSTALL_HEADER>() as DWORD,
                        install_function: DIF_PROPERTYCHANGE,
                    },
                    state_change: DICS_PROPCHANGE,
                    scope: DICS_FLAG_GLOBAL,
                    hw_profile: 0,
                };
                let mut setup_err: Option<String> = None;
                if SetupDiSetClassInstallParamsW(
                    dev_info,
                    &dev_data,
                    &params.class_install_header,
                    size_of::<SP_PROPCHANGE_PARAMS>() as DWORD,
                ) == 0
                {
                    setup_err = Some(format!(
                        "SetupDiSetClassInstallParamsW failed (Win32 error {})",
                        GetLastError()
                    ));
                } else if SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, dev_info, &dev_data) == 0 {
                    setup_err = Some(format!(
                        "SetupDiCallClassInstaller(DIF_PROPERTYCHANGE) failed (Win32 error {})",
                        GetLastError()
                    ));
                }

                let mut need_pnputil = setup_err.is_some();
                if !need_pnputil {
                    info!(
                        instance_id = %instance_id,
                        "restarted Root\\PrismaDeskIddDriver via SetupAPI DICS_PROPCHANGE"
                    );
                    thread::sleep(Duration::from_millis(250));
                    if matches!(
                        crate::virtual_display::query_idd_active_monitors(
                            crate::virtual_display::DEFAULT_IDD_PIPE_PATH
                        ),
                        Some(n) if n > 0
                    ) {
                        need_pnputil = true;
                        warn!(
                            instance_id = %instance_id,
                            "SetupAPI restart left active IDD monitors; trying pnputil /restart-device fallback"
                        );
                    }
                }

                if need_pnputil {
                    if !instance_id.is_empty() {
                        let pnputil = system32_pnputil_path();
                        match Command::new(&pnputil)
                            .args(["/restart-device", &instance_id])
                            .creation_flags(CREATE_NO_WINDOW)
                            .output()
                        {
                            Ok(output) if output.status.success() => {
                                info!(
                                    instance_id = %instance_id,
                                    "restarted Root\\PrismaDeskIddDriver via pnputil /restart-device"
                                );
                            }
                            Ok(output) => {
                                let stdout = String::from_utf8_lossy(&output.stdout);
                                let stderr = String::from_utf8_lossy(&output.stderr);
                                let pnp_err = format!(
                                    "pnputil /restart-device {instance_id} failed (status={}, stdout='{}', stderr='{}')",
                                    output.status,
                                    stdout.trim(),
                                    stderr.trim()
                                );
                                if let Some(prev) = setup_err {
                                    return Err(format!("{prev}; {pnp_err}"));
                                }
                                return Err(pnp_err);
                            }
                            Err(err) => {
                                let pnp_err =
                                    format!("failed to invoke {}: {err}", pnputil.display());
                                if let Some(prev) = setup_err {
                                    return Err(format!("{prev}; {pnp_err}"));
                                }
                                return Err(pnp_err);
                            }
                        }
                    } else if let Some(prev) = setup_err {
                        return Err(prev);
                    }
                }
                matched = true;
            }
            Ok(matched)
        }
    }

    /// Requests a clean restart of the PrismaDesk IDD driver to purge stale orphaned virtual
    /// monitors: calls SetupAPI directly when already elevated/`LocalSystem`, otherwise triggers
    /// the one-shot `v3` `PrismaDeskConsoleHandoff` helper with `["reset-idd"]`. Never calls `tscon`.
    pub fn request_idd_driver_reset() -> Result<bool, String> {
        if is_elevated() || is_current_process_system() {
            return restart_prismadesk_idd_device();
        }
        if is_idd_reset_handoff_ready() {
            let exit_code =
                invoke_oneshot_service_with_args_checked(&["reset-idd"], Duration::from_secs(8))?;
            if exit_code == NO_ERROR {
                return Ok(true);
            }
            return Err(format!(
                "按需助手执行 IDD 虚拟显示器重置返回错误码 {exit_code}（请确认已升级至 v3 助手或以管理员身份运行本程序）"
            ));
        }
        Err(
            "当前按需助手尚未升级至支持 IDD 重置的 v3 版本，请在「本机访问」页点击升级助手或清理残留虚拟显示器按钮，或以管理员身份运行本程序"
                .to_string(),
        )
    }

    /// Ensures a `v3`-capable helper is installed (unless already elevated/`LocalSystem`) and
    /// then restarts `Root\PrismaDeskIddDriver` to clear orphaned virtual monitors.
    pub fn reset_idd_driver_or_upgrade_helper(install_flag: &str) -> Result<bool, String> {
        if !can_request_idd_driver_reset_without_elevation() {
            install_handoff_helper(install_flag)?;
        }
        request_idd_driver_reset()
    }

    struct ScHandleGuard(SC_HANDLE);
    impl Drop for ScHandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    CloseServiceHandle(self.0);
                }
            }
        }
    }

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    struct WtsMemGuard(LPVOID);
    impl Drop for WtsMemGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    WTSFreeMemory(self.0);
                }
            }
        }
    }

    struct LocalMemGuard(LPVOID);
    impl Drop for LocalMemGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    LocalFree(self.0);
                }
            }
        }
    }

    struct EnvBlockGuard(LPVOID);
    impl Drop for EnvBlockGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    DestroyEnvironmentBlock(self.0);
                }
            }
        }
    }

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
    }

    fn os_to_wide(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(Some(0)).collect()
    }

    unsafe fn wide_ptr_to_string(ptr: *const u16) -> String {
        if ptr.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        while unsafe { *ptr.add(len) } != 0 {
            len += 1;
        }
        let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
        OsString::from_wide(slice).to_string_lossy().into_owned()
    }

    fn quote_win_arg(s: &str) -> String {
        let mut out = String::with_capacity(s.len() + 2);
        out.push('"');
        let mut backslashes = 0usize;
        for ch in s.chars() {
            match ch {
                '\\' => backslashes += 1,
                '"' => {
                    for _ in 0..(backslashes * 2 + 1) {
                        out.push('\\');
                    }
                    out.push('"');
                    backslashes = 0;
                }
                _ => {
                    for _ in 0..backslashes {
                        out.push('\\');
                    }
                    backslashes = 0;
                    out.push(ch);
                }
            }
        }
        for _ in 0..(backslashes * 2) {
            out.push('\\');
        }
        out.push('"');
        out
    }

    pub fn is_elevated() -> bool {
        unsafe {
            let mut token: HANDLE = ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return false;
            }
            let _guard = HandleGuard(token);
            let mut elevation = TOKEN_ELEVATION {
                token_is_elevated: 0,
            };
            let mut ret_len: DWORD = 0;
            let ok = GetTokenInformation(
                token,
                TOKEN_ELEVATION_CLASS,
                (&mut elevation as *mut TOKEN_ELEVATION).cast(),
                size_of::<TOKEN_ELEVATION>() as DWORD,
                &mut ret_len,
            );
            ok != 0 && elevation.token_is_elevated != 0
        }
    }

    pub fn is_current_process_system() -> bool {
        unsafe {
            let mut token: HANDLE = ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return false;
            }
            let _guard = HandleGuard(token);
            let mut needed: DWORD = 0;
            let _ = GetTokenInformation(token, TOKEN_USER_CLASS, ptr::null_mut(), 0, &mut needed);
            if needed == 0 {
                return false;
            }
            let mut buf = vec![0u8; needed as usize];
            if GetTokenInformation(
                token,
                TOKEN_USER_CLASS,
                buf.as_mut_ptr().cast(),
                needed,
                &mut needed,
            ) == 0
            {
                return false;
            }
            let token_user = &*(buf.as_ptr() as *const TOKEN_USER);
            !token_user.user.sid.is_null()
                && IsWellKnownSid(token_user.user.sid, WIN_LOCAL_SYSTEM_SID) != 0
        }
    }

    pub fn current_process_session_id() -> Option<u32> {
        unsafe {
            let mut sid: DWORD = INVALID_SESSION_ID;
            if ProcessIdToSessionId(GetCurrentProcessId(), &mut sid) != 0
                && sid != INVALID_SESSION_ID
            {
                Some(sid)
            } else {
                None
            }
        }
    }

    pub fn active_console_session_id() -> Option<u32> {
        let sid = unsafe { WTSGetActiveConsoleSessionId() };
        (sid != INVALID_SESSION_ID).then_some(sid)
    }

    pub fn wts_session_username(session_id: u32) -> Option<String> {
        unsafe {
            let mut buf: LPVOID = ptr::null_mut();
            let mut bytes: DWORD = 0;
            let ok = WTSQuerySessionInformationW(
                WTS_CURRENT_SERVER_HANDLE,
                session_id,
                WTS_USER_NAME,
                &mut buf,
                &mut bytes,
            );
            if ok == 0 || buf.is_null() {
                return None;
            }
            let _guard = WtsMemGuard(buf);
            let max_u16 = (bytes as usize) / 2;
            if max_u16 == 0 {
                return None;
            }
            let slice = std::slice::from_raw_parts(buf as *const u16, max_u16);
            let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            if len == 0 {
                return None;
            }
            let name = OsString::from_wide(&slice[..len])
                .to_string_lossy()
                .trim()
                .to_string();
            (!name.is_empty()).then_some(name)
        }
    }

    pub fn wts_client_protocol_type(session_id: u32) -> Option<u16> {
        unsafe {
            let mut buf: LPVOID = ptr::null_mut();
            let mut bytes: DWORD = 0;
            let ok = WTSQuerySessionInformationW(
                WTS_CURRENT_SERVER_HANDLE,
                session_id,
                WTS_CLIENT_PROTOCOL_TYPE,
                &mut buf,
                &mut bytes,
            );
            if ok == 0 || buf.is_null() || (bytes as usize) < size_of::<u16>() {
                return None;
            }
            let _guard = WtsMemGuard(buf);
            Some(*(buf as *const u16))
        }
    }

    /// Returns whether the calling interactive host process needs to hand its session back to the
    /// physical GPU console before DXGI Desktop Duplication can initialize.
    pub fn needs_console_handoff() -> bool {
        let Some(my_sid) = current_process_session_id() else {
            return false;
        };
        if my_sid == 0 {
            return false;
        }
        let protocol = wts_client_protocol_type(my_sid);
        if protocol == Some(WTS_PROTOCOL_RDP)
            || crate::capture_dxgi_wgc::is_remote_desktop_session()
        {
            return true;
        }
        match active_console_session_id() {
            Some(console_sid) => console_sid != my_sid,
            None => true,
        }
    }

    /// Returns whether any *other* active/connected WTS session (for example another concurrent
    /// RDP connection) exists on this machine besides Session 0 and the calling process's session.
    pub fn has_other_active_sessions() -> bool {
        let Some(my_sid) = current_process_session_id() else {
            return false;
        };
        if my_sid == 0 {
            return false;
        }
        unsafe {
            let mut info_ptr: *mut WTS_SESSION_INFOW = ptr::null_mut();
            let mut count: DWORD = 0;
            if WTSEnumerateSessionsW(WTS_CURRENT_SERVER_HANDLE, 0, 1, &mut info_ptr, &mut count)
                == 0
                || info_ptr.is_null()
            {
                return false;
            }
            let _guard = WtsMemGuard(info_ptr.cast());
            let raw: Vec<(u32, i32)> = std::slice::from_raw_parts(info_ptr, count as usize)
                .iter()
                .map(|s| (s.session_id, s.state))
                .collect();
            !select_other_active_sessions_to_evict(my_sid, &raw).is_empty()
        }
    }

    fn disconnect_other_active_sessions(keep_sid: u32) {
        unsafe {
            let mut info_ptr: *mut WTS_SESSION_INFOW = ptr::null_mut();
            let mut count: DWORD = 0;
            if WTSEnumerateSessionsW(WTS_CURRENT_SERVER_HANDLE, 0, 1, &mut info_ptr, &mut count)
                == 0
                || info_ptr.is_null()
            {
                return;
            }
            let _guard = WtsMemGuard(info_ptr.cast());
            let raw: Vec<(u32, i32)> = std::slice::from_raw_parts(info_ptr, count as usize)
                .iter()
                .map(|s| (s.session_id, s.state))
                .collect();
            for evict_sid in select_other_active_sessions_to_evict(keep_sid, &raw) {
                if WTSDisconnectSession(WTS_CURRENT_SERVER_HANDLE, evict_sid, 0) != 0 {
                    info!(
                        keep_sid,
                        evicted_sid = evict_sid,
                        "evicted other active remote/WTS session for exclusive PrismaDesk takeover"
                    );
                } else {
                    debug!(
                        keep_sid,
                        evicted_sid = evict_sid,
                        err = GetLastError(),
                        "WTSDisconnectSession skipped or failed for other session"
                    );
                }
            }
        }
    }

    /// Returns whether `session_id` is currently attached directly to the physical GPU console.
    pub fn is_session_on_physical_console(session_id: u32) -> bool {
        session_id != 0
            && active_console_session_id() == Some(session_id)
            && wts_client_protocol_type(session_id) == Some(WTS_PROTOCOL_CONSOLE)
    }

    unsafe fn query_service_description(svc: SC_HANDLE) -> Option<String> {
        let mut needed: DWORD = 0;
        let _ = unsafe {
            QueryServiceConfig2W(
                svc,
                SERVICE_CONFIG_DESCRIPTION,
                ptr::null_mut(),
                0,
                &mut needed,
            )
        };
        if needed == 0 {
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        if unsafe {
            QueryServiceConfig2W(
                svc,
                SERVICE_CONFIG_DESCRIPTION,
                buf.as_mut_ptr(),
                needed,
                &mut needed,
            )
        } == 0
        {
            return None;
        }
        let desc = unsafe { &*(buf.as_ptr() as *const SERVICE_DESCRIPTIONW) };
        if desc.lp_description.is_null() {
            return None;
        }
        Some(unsafe { wide_ptr_to_string(desc.lp_description) })
    }

    /// Fast, non-elevated check (`< 0.2 ms`, zero subprocesses) verifying that either this process
    /// already runs as `LocalSystem` or the `v2` on-demand `PrismaDeskConsoleHandoff` helper (with
    /// both `tscon` handoff and UIPI elevated input support) is installed and startable.
    pub fn is_handoff_ready() -> bool {
        if is_current_process_system() {
            return true;
        }
        unsafe {
            let scm = OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT);
            if scm.is_null() {
                return false;
            }
            let _scm_guard = ScHandleGuard(scm);
            let name_w = to_wide(HANDOFF_SERVICE_NAME);
            let svc = OpenServiceW(
                scm,
                name_w.as_ptr(),
                SERVICE_START | SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG,
            );
            if svc.is_null() {
                return false;
            }
            let _svc_guard = ScHandleGuard(svc);
            query_service_description(svc)
                .is_some_and(|desc| desc.contains(HANDOFF_CAPABILITY_MARKER))
        }
    }

    /// Returns `true` when an older `v1` (`tscon`-only) `PrismaDeskConsoleHandoff` helper is
    /// installed and needs a one-click refresh to unlock Task Manager / UIPI input control.
    pub fn is_legacy_handoff_installed() -> bool {
        if is_current_process_system() {
            return false;
        }
        unsafe {
            let scm = OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT);
            if scm.is_null() {
                return false;
            }
            let _scm_guard = ScHandleGuard(scm);
            let name_w = to_wide(HANDOFF_SERVICE_NAME);
            let svc = OpenServiceW(
                scm,
                name_w.as_ptr(),
                SERVICE_START | SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG,
            );
            if svc.is_null() {
                return false;
            }
            let _svc_guard = ScHandleGuard(svc);
            !query_service_description(svc)
                .is_some_and(|desc| desc.contains(HANDOFF_CAPABILITY_MARKER))
        }
    }

    /// Fast, non-elevated check verifying that either this process runs as `LocalSystem` or the
    /// installed `PrismaDeskConsoleHandoff` service advertises `[handoff-v3:idd-reset]`.
    pub fn is_idd_reset_handoff_ready() -> bool {
        if is_current_process_system() {
            return true;
        }
        unsafe {
            let scm = OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT);
            if scm.is_null() {
                return false;
            }
            let _scm_guard = ScHandleGuard(scm);
            let name_w = to_wide(HANDOFF_SERVICE_NAME);
            let svc = OpenServiceW(
                scm,
                name_w.as_ptr(),
                SERVICE_START | SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG,
            );
            if svc.is_null() {
                return false;
            }
            let _svc_guard = ScHandleGuard(svc);
            query_service_description(svc)
                .is_some_and(|desc| service_description_supports_idd_reset(&desc))
        }
    }

    /// Returns `true` when this process can restart `Root\PrismaDeskIddDriver` immediately
    /// without prompting UAC (elevated, `LocalSystem`, or `v3` helper installed).
    pub fn can_request_idd_driver_reset_without_elevation() -> bool {
        is_elevated() || is_current_process_system() || is_idd_reset_handoff_ready()
    }

    /// Returns `true` if another `prismadesk-desktop.exe` or `prismadesk-host.exe` process
    /// (excluding the current PID) is currently running on this machine.
    pub fn other_prismadesk_host_process_running() -> bool {
        unsafe {
            let self_pid = GetCurrentProcessId();
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap.is_null() || snap == INVALID_HANDLE_VALUE {
                return false;
            }
            let _guard = HandleGuard(snap);
            let mut pe: PROCESSENTRY32W = zeroed();
            pe.dw_size = size_of::<PROCESSENTRY32W>() as DWORD;
            if Process32FirstW(snap, &mut pe) == 0 {
                return false;
            }
            loop {
                if pe.th32_process_id != self_pid {
                    let len = pe
                        .sz_exe_file
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(pe.sz_exe_file.len());
                    let exe = OsString::from_wide(&pe.sz_exe_file[..len])
                        .to_string_lossy()
                        .to_ascii_lowercase();
                    if exe == "prismadesk-desktop.exe" || exe == "prismadesk-host.exe" {
                        return true;
                    }
                }
                if Process32NextW(snap, &mut pe) == 0 {
                    break;
                }
            }
            false
        }
    }

    fn system32_tool_path(exe_name: &str) -> PathBuf {
        unsafe {
            let mut buf = vec![0u16; MAX_PATH + 32];
            let len = GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as DWORD) as usize;
            if len > 0 && len < buf.len() {
                let dir = OsString::from_wide(&buf[..len]);
                return PathBuf::from(dir).join(exe_name);
            }
        }
        PathBuf::from(r"C:\Windows\System32").join(exe_name)
    }

    fn system32_tscon_path() -> PathBuf {
        system32_tool_path("tscon.exe")
    }

    fn system32_pnputil_path() -> PathBuf {
        system32_tool_path("pnputil.exe")
    }

    fn handoff_install_dir() -> PathBuf {
        let base = std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
        base.join("PrismaDesk").join("handoff")
    }

    fn handoff_binary_path() -> PathBuf {
        handoff_install_dir().join("prismadesk-console-handoff.exe")
    }

    fn lock_path_dacl_to_system_and_admins(path: &Path) -> Result<(), String> {
        unsafe {
            let sddl_w = to_wide(HANDOFF_DIR_DACL_SDDL);
            let mut sd: LPVOID = ptr::null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl_w.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                ptr::null_mut(),
            ) == 0
            {
                return Err(format!(
                    "ConvertStringSecurityDescriptorToSecurityDescriptorW failed (Win32 error {})",
                    GetLastError()
                ));
            }
            let _sd_guard = LocalMemGuard(sd);

            let mut dacl_present: BOOL = 0;
            let mut dacl: LPVOID = ptr::null_mut();
            let mut dacl_defaulted: BOOL = 0;
            if GetSecurityDescriptorDacl(sd, &mut dacl_present, &mut dacl, &mut dacl_defaulted) == 0
                || dacl_present == 0
            {
                return Err(format!(
                    "GetSecurityDescriptorDacl failed (Win32 error {})",
                    GetLastError()
                ));
            }

            let mut path_w = os_to_wide(path.as_os_str());
            let rc = SetNamedSecurityInfoW(
                path_w.as_mut_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                dacl,
                ptr::null_mut(),
            );
            if rc != NO_ERROR {
                return Err(format!("SetNamedSecurityInfoW failed (Win32 error {rc})"));
            }
            Ok(())
        }
    }

    unsafe fn grant_interactive_users_start_on_service(svc: SC_HANDLE) -> Result<(), String> {
        let mut needed: DWORD = 0;
        let _ = unsafe {
            QueryServiceObjectSecurity(
                svc,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                0,
                &mut needed,
            )
        };
        let mut base_sddl = String::new();
        if unsafe { GetLastError() } == ERROR_INSUFFICIENT_BUFFER && needed > 0 {
            let mut sd_buf = vec![0u8; needed as usize];
            if unsafe {
                QueryServiceObjectSecurity(
                    svc,
                    DACL_SECURITY_INFORMATION,
                    sd_buf.as_mut_ptr().cast(),
                    needed,
                    &mut needed,
                )
            } != 0
            {
                let mut str_ptr: LPWSTR = ptr::null_mut();
                if unsafe {
                    ConvertSecurityDescriptorToStringSecurityDescriptorW(
                        sd_buf.as_mut_ptr().cast(),
                        SDDL_REVISION_1,
                        DACL_SECURITY_INFORMATION,
                        &mut str_ptr,
                        ptr::null_mut(),
                    )
                } != 0
                {
                    let _str_guard = LocalMemGuard(str_ptr.cast());
                    base_sddl = unsafe { wide_ptr_to_string(str_ptr) };
                }
            }
        }

        let target_sddl = append_interactive_start_ace_to_dacl_sddl(&base_sddl);
        let target_sddl_w = to_wide(&target_sddl);
        let mut new_sd: LPVOID = ptr::null_mut();
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                target_sddl_w.as_ptr(),
                SDDL_REVISION_1,
                &mut new_sd,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(format!(
                "ConvertStringSecurityDescriptorToSecurityDescriptorW(service) failed (Win32 error {})",
                unsafe { GetLastError() }
            ));
        }
        let _new_sd_guard = LocalMemGuard(new_sd);

        if unsafe { SetServiceObjectSecurity(svc, DACL_SECURITY_INFORMATION, new_sd) } == 0 {
            return Err(format!(
                "SetServiceObjectSecurity failed (Win32 error {})",
                unsafe { GetLastError() }
            ));
        }
        Ok(())
    }

    fn stop_service_if_running(svc: SC_HANDLE, timeout: Duration) {
        unsafe {
            let mut status: SERVICE_STATUS = zeroed();
            if QueryServiceStatus(svc, &mut status) != 0
                && status.dw_current_state == SERVICE_STOPPED
            {
                return;
            }
            let _ = ControlService(svc, SERVICE_CONTROL_INTERROGATE, &mut status);
            let ok = ControlService(
                svc,
                0x0000_0001, /* SERVICE_CONTROL_STOP */
                &mut status,
            );
            if ok == 0 && GetLastError() == ERROR_SERVICE_NOT_ACTIVE {
                return;
            }
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if QueryServiceStatus(svc, &mut status) != 0
                    && status.dw_current_state == SERVICE_STOPPED
                {
                    return;
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
    }

    /// Terminates any active `--session-input-helper-pid` child processes before updating or
    /// uninstalling `prismadesk-console-handoff.exe` so the file copy never hits a sharing lock.
    fn terminate_existing_handoff_helpers() {
        unsafe {
            let self_pid = GetCurrentProcessId();
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap.is_null() || snap == INVALID_HANDLE_VALUE {
                return;
            }
            let _guard = HandleGuard(snap);
            let mut pe: PROCESSENTRY32W = zeroed();
            pe.dw_size = size_of::<PROCESSENTRY32W>() as DWORD;
            if Process32FirstW(snap, &mut pe) == 0 {
                return;
            }
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn TerminateProcess(h_process: HANDLE, u_exit_code: u32) -> BOOL;
            }
            loop {
                let len = pe
                    .sz_exe_file
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(pe.sz_exe_file.len());
                let exe = OsString::from_wide(&pe.sz_exe_file[..len])
                    .to_string_lossy()
                    .to_ascii_lowercase();
                if exe == "prismadesk-console-handoff.exe" && pe.th32_process_id != self_pid {
                    let proc = OpenProcess(0x0001 | SYNCHRONIZE_RIGHT, 0, pe.th32_process_id);
                    if !proc.is_null() {
                        let _p_guard = HandleGuard(proc);
                        let _ = TerminateProcess(proc, 0);
                        let _ = WaitForSingleObject(proc, 1_500);
                    }
                }
                if Process32NextW(snap, &mut pe) == 0 {
                    break;
                }
            }
        }
    }

    fn elevate_self(params: &str) -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
        let verb_w = to_wide("runas");
        let exe_w = os_to_wide(exe.as_os_str());
        let params_w = to_wide(params);
        let res = unsafe {
            ShellExecuteW(
                ptr::null_mut(),
                verb_w.as_ptr(),
                exe_w.as_ptr(),
                params_w.as_ptr(),
                ptr::null(),
                SW_HIDE_I32,
            )
        };
        let code = res as isize;
        if code <= 32 {
            return Err(format!(
                "UAC 授权已取消或提权失败 (ShellExecuteW code {code})"
            ));
        }
        Ok(())
    }

    /// Installs or upgrades the zero-daemon on-demand `PrismaDeskConsoleHandoff` (`v3`) helper.
    pub fn install_handoff_helper(elevate_flag: &str) -> Result<(), String> {
        if !is_elevated() {
            elevate_self(elevate_flag)?;
            let deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < deadline {
                if is_handoff_ready() && is_idd_reset_handoff_ready() {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(200));
            }
            return Err(format!(
                "等待按需控制台与高权限输入助手 ({HANDOFF_SERVICE_NAME} v3) 授权生效超时"
            ));
        }

        let current_exe =
            std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
        let install_dir = handoff_install_dir();
        std::fs::create_dir_all(&install_dir)
            .map_err(|e| format!("创建目录 {} 失败: {e}", install_dir.display()))?;
        lock_path_dacl_to_system_and_admins(&install_dir)?;

        let target_exe = handoff_binary_path();
        let name_w = to_wide(HANDOFF_SERVICE_NAME);

        unsafe {
            let scm = OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_ALL_ACCESS);
            if scm.is_null() {
                return Err(format!(
                    "OpenSCManagerW failed (Win32 error {})",
                    GetLastError()
                ));
            }
            let _scm_guard = ScHandleGuard(scm);

            let existing = OpenServiceW(scm, name_w.as_ptr(), SERVICE_ALL_ACCESS);
            if !existing.is_null() {
                stop_service_if_running(existing, Duration::from_secs(3));
                CloseServiceHandle(existing);
            }
            terminate_existing_handoff_helpers();

            if current_exe != target_exe {
                std::fs::copy(&current_exe, &target_exe).map_err(|e| {
                    format!("复制按需切换助手至 {} 失败: {e}", target_exe.display())
                })?;
            }
            lock_path_dacl_to_system_and_admins(&target_exe)?;

            let target_exe_str = target_exe.to_string_lossy();
            let bin_cmd = format!("{} --rdp-handoff-service", quote_win_arg(&target_exe_str));
            let bin_cmd_w = to_wide(&bin_cmd);
            let display_w = to_wide(HANDOFF_SERVICE_DISPLAY_NAME);
            let local_system_w = to_wide("LocalSystem");

            let existing = OpenServiceW(scm, name_w.as_ptr(), SERVICE_ALL_ACCESS);
            let svc = if !existing.is_null() {
                let guard = ScHandleGuard(existing);
                if ChangeServiceConfigW(
                    guard.0,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_DEMAND_START,
                    SERVICE_ERROR_NORMAL,
                    bin_cmd_w.as_ptr(),
                    ptr::null(),
                    ptr::null_mut(),
                    ptr::null(),
                    local_system_w.as_ptr(),
                    ptr::null(),
                    display_w.as_ptr(),
                ) == 0
                {
                    return Err(format!(
                        "ChangeServiceConfigW failed (Win32 error {})",
                        GetLastError()
                    ));
                }
                guard
            } else {
                let mut created = ptr::null_mut();
                let mut last_err = 0;
                for _ in 0..10 {
                    created = CreateServiceW(
                        scm,
                        name_w.as_ptr(),
                        display_w.as_ptr(),
                        SERVICE_ALL_ACCESS,
                        SERVICE_WIN32_OWN_PROCESS,
                        SERVICE_DEMAND_START,
                        SERVICE_ERROR_NORMAL,
                        bin_cmd_w.as_ptr(),
                        ptr::null(),
                        ptr::null_mut(),
                        ptr::null(),
                        ptr::null(), // LocalSystem
                        ptr::null(),
                    );
                    if !created.is_null() {
                        break;
                    }
                    last_err = GetLastError();
                    if last_err == ERROR_SERVICE_MARKED_FOR_DELETE {
                        thread::sleep(Duration::from_millis(250));
                        continue;
                    }
                    break;
                }
                if created.is_null() {
                    return Err(format!("CreateServiceW failed (Win32 error {last_err})"));
                }
                ScHandleGuard(created)
            };

            let mut desc_w = to_wide(HANDOFF_SERVICE_DESCRIPTION);
            let desc = SERVICE_DESCRIPTIONW {
                lp_description: desc_w.as_mut_ptr(),
            };
            let _ = ChangeServiceConfig2W(
                svc.0,
                SERVICE_CONFIG_DESCRIPTION,
                (&desc as *const SERVICE_DESCRIPTIONW).cast(),
            );

            grant_interactive_users_start_on_service(svc.0)?;
        }

        // Never reset the IDD driver unconditionally during helper install/upgrade, because the
        // operator may be actively viewing a remote display hosted by this driver.
        Ok(())
    }

    /// Removes the on-demand `PrismaDeskConsoleHandoff` service and its isolated binary copy.
    pub fn uninstall_handoff_helper(elevate_flag: &str) -> Result<(), String> {
        if !is_elevated() {
            elevate_self(elevate_flag)?;
            let deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < deadline {
                if !is_handoff_ready() && !is_legacy_handoff_installed() {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(200));
            }
            return Err(format!("等待移除 {HANDOFF_SERVICE_NAME} 超时"));
        }

        terminate_existing_handoff_helpers();
        unsafe {
            let scm = OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT);
            if scm.is_null() {
                return Err(format!(
                    "OpenSCManagerW failed (Win32 error {})",
                    GetLastError()
                ));
            }
            let _scm_guard = ScHandleGuard(scm);
            let name_w = to_wide(HANDOFF_SERVICE_NAME);
            let svc = OpenServiceW(
                scm,
                name_w.as_ptr(),
                SERVICE_STOP | SERVICE_QUERY_STATUS | DELETE,
            );
            if !svc.is_null() {
                let guard = ScHandleGuard(svc);
                stop_service_if_running(guard.0, Duration::from_secs(3));
                if DeleteService(guard.0) == 0 {
                    let err = GetLastError();
                    if err != ERROR_SERVICE_MARKED_FOR_DELETE {
                        return Err(format!("DeleteService failed (Win32 error {err})"));
                    }
                }
            } else {
                let err = GetLastError();
                if err != ERROR_SERVICE_DOES_NOT_EXIST {
                    return Err(format!("OpenServiceW failed (Win32 error {err})"));
                }
            }
        }

        let _ = std::fs::remove_file(handoff_binary_path());
        Ok(())
    }

    fn sessions_running_prismadesk() -> std::collections::BTreeSet<u32> {
        let mut set = std::collections::BTreeSet::new();
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap.is_null() || snap == INVALID_HANDLE_VALUE {
                return set;
            }
            let _guard = HandleGuard(snap);
            let mut pe: PROCESSENTRY32W = zeroed();
            pe.dw_size = size_of::<PROCESSENTRY32W>() as DWORD;
            if Process32FirstW(snap, &mut pe) == 0 {
                return set;
            }
            loop {
                let len = pe
                    .sz_exe_file
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(pe.sz_exe_file.len());
                let exe = OsString::from_wide(&pe.sz_exe_file[..len])
                    .to_string_lossy()
                    .to_ascii_lowercase();
                if exe == "prismadesk-desktop.exe" || exe == "prismadesk-host.exe" {
                    let mut sid: DWORD = INVALID_SESSION_ID;
                    if ProcessIdToSessionId(pe.th32_process_id, &mut sid) != 0
                        && sid != 0
                        && sid != INVALID_SESSION_ID
                    {
                        set.insert(sid);
                    }
                }
                if Process32NextW(snap, &mut pe) == 0 {
                    break;
                }
            }
        }
        set
    }

    fn enumerate_session_candidates() -> Vec<SessionCandidate> {
        let prisma_sids = sessions_running_prismadesk();
        let mut out = Vec::new();
        unsafe {
            let mut info_ptr: *mut WTS_SESSION_INFOW = ptr::null_mut();
            let mut count: DWORD = 0;
            if WTSEnumerateSessionsW(WTS_CURRENT_SERVER_HANDLE, 0, 1, &mut info_ptr, &mut count)
                == 0
                || info_ptr.is_null()
            {
                return out;
            }
            let _guard = WtsMemGuard(info_ptr.cast());
            let sessions = std::slice::from_raw_parts(info_ptr, count as usize);
            for s in sessions {
                if s.session_id == 0 {
                    continue;
                }
                if let Some(username) = wts_session_username(s.session_id) {
                    out.push(SessionCandidate {
                        session_id: s.session_id,
                        state: s.state,
                        username,
                        has_prismadesk_process: prisma_sids.contains(&s.session_id),
                    });
                }
            }
        }
        out
    }

    fn execute_tscon_to_console(target_sid: u32) -> Result<(), String> {
        let tscon = system32_tscon_path();
        let output = Command::new(&tscon)
            .arg(target_sid.to_string())
            .arg("/dest:console")
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("无法执行 {}: {e}", tscon.display()))?;
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if !output.status.success() {
            return Err(format!(
                "tscon.exe {target_sid} /dest:console 退出失败 (status={}, stdout='{}', stderr='{}')",
                output.status, stdout, stderr
            ));
        }
        info!(
            target_sid,
            status = %output.status,
            "reattached RDP/disconnected user session to physical console via tscon.exe"
        );
        Ok(())
    }

    fn perform_system_console_handoff(requested_sid: Option<u32>) -> Result<(), String> {
        let console_sid = active_console_session_id();
        if let Some(req) = requested_sid
            && is_session_on_physical_console(req)
        {
            disconnect_other_active_sessions(req);
            return Ok(());
        }
        let console_user = console_sid.and_then(wts_session_username);
        let candidates = enumerate_session_candidates();
        match select_handoff_target_session(
            requested_sid,
            console_sid,
            console_user.as_deref(),
            &candidates,
        ) {
            Ok(Some(target_sid)) => {
                execute_tscon_to_console(target_sid)?;
                disconnect_other_active_sessions(target_sid);
                Ok(())
            }
            Ok(None) => {
                if let Some(keep) = requested_sid.or(console_sid) {
                    disconnect_other_active_sessions(keep);
                }
                Ok(())
            }
            Err(policy_err) => Err(policy_err.to_string()),
        }
    }

    /// Starts the one-shot `PrismaDeskConsoleHandoff` service with `args`, waiting first if a
    /// previous ~200 ms invocation is still transitioning back to `SERVICE_STOPPED`.
    fn invoke_oneshot_service_with_args(args: &[&str], timeout: Duration) -> Result<(), String> {
        let _ = invoke_oneshot_service_with_args_checked(args, timeout)?;
        Ok(())
    }

    /// Starts the one-shot helper service and returns its Win32 exit code once stopped.
    fn invoke_oneshot_service_with_args_checked(
        args: &[&str],
        timeout: Duration,
    ) -> Result<DWORD, String> {
        unsafe {
            let scm = OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT);
            if scm.is_null() {
                return Err(format!(
                    "{} (OpenSCManagerW error {})",
                    crate::capture_dxgi_wgc::RDP_SESSION_GUIDANCE,
                    GetLastError()
                ));
            }
            let _scm_guard = ScHandleGuard(scm);

            let name_w = to_wide(HANDOFF_SERVICE_NAME);
            let svc = OpenServiceW(scm, name_w.as_ptr(), SERVICE_START | SERVICE_QUERY_STATUS);
            if svc.is_null() {
                return Err(crate::capture_dxgi_wgc::RDP_SESSION_GUIDANCE.to_string());
            }
            let _svc_guard = ScHandleGuard(svc);

            let deadline = Instant::now() + timeout;
            // Ensure any just-completed one-shot run has settled into `SERVICE_STOPPED` so the
            // new argument vector is guaranteed to be delivered to a fresh `ServiceMain`.
            while Instant::now() < deadline {
                let mut st: SERVICE_STATUS = zeroed();
                if QueryServiceStatus(svc, &mut st) == 0 || st.dw_current_state == SERVICE_STOPPED {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }

            let wide_args: Vec<Vec<u16>> = args.iter().map(|s| to_wide(s)).collect();
            let arg_ptrs: Vec<LPCWSTR> = wide_args.iter().map(|w| w.as_ptr()).collect();

            if StartServiceW(svc, arg_ptrs.len() as DWORD, arg_ptrs.as_ptr()) == 0 {
                let err = GetLastError();
                if err == ERROR_SERVICE_ALREADY_RUNNING {
                    while Instant::now() < deadline {
                        let mut st: SERVICE_STATUS = zeroed();
                        if QueryServiceStatus(svc, &mut st) == 0
                            || st.dw_current_state == SERVICE_STOPPED
                        {
                            break;
                        }
                        thread::sleep(Duration::from_millis(25));
                    }
                    if StartServiceW(svc, arg_ptrs.len() as DWORD, arg_ptrs.as_ptr()) == 0 {
                        let retry_err = GetLastError();
                        if retry_err != ERROR_SERVICE_ALREADY_RUNNING {
                            return Err(format!(
                                "{} (StartServiceW retry error {retry_err})",
                                crate::capture_dxgi_wgc::RDP_SESSION_GUIDANCE
                            ));
                        }
                    }
                } else {
                    return Err(format!(
                        "{} (StartServiceW error {err})",
                        crate::capture_dxgi_wgc::RDP_SESSION_GUIDANCE
                    ));
                }
            }

            let mut exit_code = NO_ERROR;
            while Instant::now() < deadline {
                let mut status: SERVICE_STATUS = zeroed();
                if QueryServiceStatus(svc, &mut status) == 0 {
                    break;
                }
                if status.dw_current_state == SERVICE_STOPPED {
                    exit_code = status.dw_win32_exit_code;
                    if exit_code != NO_ERROR {
                        warn!(
                            exit_code,
                            "PrismaDeskConsoleHandoff one-shot service reported non-zero exit code"
                        );
                    }
                    break;
                }
                thread::sleep(Duration::from_millis(30));
            }
            Ok(exit_code)
        }
    }

    /// Ensures exclusive physical-console ownership for the calling host session upon PrismaDesk
    /// authentication:
    /// 1. If this session is in RDP (or `WTSDisconnected`), hands it back to the physical GPU
    ///    console via `tscon.exe <my_sid> /dest:console` (kicking off the RDP viewer) and waits
    ///    up to 3.5 seconds for `WTS_PROTOCOL_CONSOLE` (`0`).
    /// 2. Disconnects every *other* active remote/WTS session on the machine (`WTSDisconnectSession`)
    ///    so no secondary RDP viewer remains connected.
    pub fn handoff_current_session_to_console() -> Result<bool, String> {
        let need_handoff = needs_console_handoff();
        let other_active = has_other_active_sessions();
        if !need_handoff && !other_active {
            return Ok(false);
        }
        let my_sid = current_process_session_id()
            .ok_or_else(|| "无法查询当前进程的 Windows 会话 ID".to_string())?;
        if my_sid == 0 {
            return Ok(false);
        }

        if is_current_process_system() {
            if need_handoff {
                execute_tscon_to_console(my_sid)?;
            }
            disconnect_other_active_sessions(my_sid);
        } else if need_handoff {
            let sid_str = my_sid.to_string();
            invoke_oneshot_service_with_args(&[&sid_str], Duration::from_secs(3))?;
        } else if other_active && is_handoff_ready() {
            // Best-effort eviction of secondary remote sessions when we are already on console.
            let sid_str = my_sid.to_string();
            let _ = invoke_oneshot_service_with_args(&[&sid_str], Duration::from_secs(2));
        } else {
            return Ok(false);
        }

        if !need_handoff {
            return Ok(false);
        }

        let settle_deadline = Instant::now() + Duration::from_millis(3_500);
        while Instant::now() < settle_deadline {
            if is_session_on_physical_console(my_sid) {
                thread::sleep(Duration::from_millis(150));
                return Ok(true);
            }
            thread::sleep(Duration::from_millis(50));
        }

        if active_console_session_id() == Some(my_sid)
            && !crate::capture_dxgi_wgc::is_remote_desktop_session()
        {
            return Ok(true);
        }

        Err(
            "当前处于 Windows 远程桌面 (RDP) 会话，控制台切换命令已触发但物理显卡控制台未在超时内完成接管"
                .to_string(),
        )
    }

    // -----------------------------------------------------------------------
    // Session-Scoped UIPI Input Bridge (`ElevatedInputBridge` & helper worker)
    // -----------------------------------------------------------------------

    static PIPE_NONCE_SEQ: AtomicU64 = AtomicU64::new(1);

    fn generate_pipe_nonce_hex() -> String {
        let mut raw = [0u8; 16];
        let csprng_ok = unsafe { SystemFunction036(raw.as_mut_ptr(), raw.len() as u32) != 0 };
        let mut hasher = Sha256::new();
        hasher.update(raw);
        hasher.update(unsafe { GetCurrentProcessId() }.to_le_bytes());
        hasher.update(unsafe { GetCurrentThreadId() }.to_le_bytes());
        hasher.update(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
                .to_le_bytes(),
        );
        hasher.update(PIPE_NONCE_SEQ.fetch_add(1, Ordering::Relaxed).to_le_bytes());
        let digest = hasher.finalize();
        let bytes = if csprng_ok {
            let mut mixed = [0u8; 16];
            for i in 0..16 {
                mixed[i] = raw[i] ^ digest[i];
            }
            mixed
        } else {
            let mut fallback = [0u8; 16];
            fallback.copy_from_slice(&digest[..16]);
            fallback
        };
        let mut out = String::with_capacity(32);
        for b in bytes {
            use std::fmt::Write;
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }

    fn build_input_pipe_name(caller_pid: u32, nonce: &str) -> String {
        format!(r"\\.\pipe\PrismaDeskInput_{caller_pid}_{nonce}")
    }

    fn win32_input_to_wire(inp: &INPUT) -> WireInputRecord {
        unsafe {
            if inp.r#type == INPUT_MOUSE {
                WireInputRecord {
                    kind: WireInputKind::Mouse,
                    w_vk: 0,
                    w_scan: 0,
                    dx: inp.Anonymous.mi.dx,
                    dy: inp.Anonymous.mi.dy,
                    dw_flags: inp.Anonymous.mi.dwFlags.0,
                    mouse_data: inp.Anonymous.mi.mouseData,
                }
            } else {
                WireInputRecord {
                    kind: WireInputKind::Keyboard,
                    w_vk: inp.Anonymous.ki.wVk.0,
                    w_scan: inp.Anonymous.ki.wScan,
                    dx: 0,
                    dy: 0,
                    dw_flags: inp.Anonymous.ki.dwFlags.0,
                    mouse_data: 0,
                }
            }
        }
    }

    fn wire_to_win32_input(rec: WireInputRecord) -> INPUT {
        match rec.kind {
            WireInputKind::Mouse => crate::input_power::windows_input::make_mouse_input(
                rec.dx,
                rec.dy,
                rec.mouse_data,
                MOUSE_EVENT_FLAGS(rec.dw_flags),
            ),
            WireInputKind::Keyboard => crate::input_power::windows_input::make_keybd_input(
                rec.w_vk,
                rec.w_scan,
                KEYBD_EVENT_FLAGS(rec.dw_flags),
            ),
        }
    }

    /// Outbound named-pipe bridge owned by a single remote-control session's `Win32InputInjector`.
    ///
    /// Dropping this struct disconnects and closes the pipe handle, which immediately terminates
    /// the companion `--session-input-helper` child process (`0` lingering background processes).
    pub struct ElevatedInputBridge {
        pipe: HandleGuard,
        event: HandleGuard,
    }

    // SAFETY: `ElevatedInputBridge` owns exclusive Win32 kernel handles (`pipe` and `event`) and
    // is only accessed under the mutex serializing `Win32InputInjector`.
    unsafe impl Send for ElevatedInputBridge {}

    impl Drop for ElevatedInputBridge {
        fn drop(&mut self) {
            if !self.pipe.0.is_null() && self.pipe.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    let _ = DisconnectNamedPipe(self.pipe.0);
                }
            }
        }
    }

    impl ElevatedInputBridge {
        /// Establishes a session-scoped `SYSTEM` input helper connected to a fresh single-instance
        /// local named pipe.
        pub fn connect() -> Result<Self, String> {
            let my_sid = current_process_session_id()
                .ok_or_else(|| "cannot resolve current session ID".to_string())?;
            if my_sid == 0 {
                return Err("session 0 does not use interactive input bridge".into());
            }
            let my_pid = unsafe { GetCurrentProcessId() };
            let nonce = generate_pipe_nonce_hex();
            let pipe_name = build_input_pipe_name(my_pid, &nonce);
            let pipe_name_w = to_wide(&pipe_name);

            unsafe {
                let raw_pipe = CreateNamedPipeW(
                    pipe_name_w.as_ptr(),
                    PIPE_ACCESS_OUTBOUND | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    1,
                    65_536,
                    0,
                    250,
                    ptr::null(),
                );
                if raw_pipe.is_null() || raw_pipe == INVALID_HANDLE_VALUE {
                    return Err(format!(
                        "CreateNamedPipeW failed (Win32 error {})",
                        GetLastError()
                    ));
                }
                let pipe = HandleGuard(raw_pipe);

                let raw_event = CreateEventW(ptr::null(), 1, 0, ptr::null());
                if raw_event.is_null() {
                    return Err(format!(
                        "CreateEventW failed (Win32 error {})",
                        GetLastError()
                    ));
                }
                let event = HandleGuard(raw_event);

                let mut ov: OVERLAPPED = zeroed();
                ov.h_event = event.0;
                let connected_immediately = if ConnectNamedPipe(pipe.0, &mut ov) != 0 {
                    true
                } else {
                    match GetLastError() {
                        ERROR_PIPE_CONNECTED => true,
                        ERROR_IO_PENDING => false,
                        err => {
                            return Err(format!("ConnectNamedPipe failed (Win32 error {err})"));
                        }
                    }
                };

                let sid_str = my_sid.to_string();
                let pid_str = my_pid.to_string();
                if let Err(err) = invoke_oneshot_service_with_args(
                    &["input", &sid_str, &pid_str, &nonce],
                    Duration::from_millis(2_500),
                ) {
                    let _ = CancelIo(pipe.0);
                    return Err(err);
                }

                if !connected_immediately {
                    let wait_rc = WaitForSingleObject(event.0, 2_000);
                    if wait_rc != WAIT_OBJECT_0 {
                        let _ = CancelIo(pipe.0);
                        return Err(
                            "timed out waiting for session UIPI input helper to connect".into()
                        );
                    }
                    let mut transferred: DWORD = 0;
                    if GetOverlappedResult(pipe.0, &ov, &mut transferred, 0) == 0 {
                        let err = GetLastError();
                        let _ = CancelIo(pipe.0);
                        return Err(format!(
                            "ConnectNamedPipe overlapped failed (Win32 error {err})"
                        ));
                    }
                }

                let mut helper_pid: DWORD = 0;
                let _ = GetNamedPipeClientProcessId(pipe.0, &mut helper_pid);
                info!(
                    session_id = my_sid,
                    helper_pid,
                    "connected session-scoped UIPI elevated input bridge (Task Manager & admin windows unlocked)"
                );

                Ok(Self { pipe, event })
            }
        }

        /// Sends a slice of Win32 `INPUT` structs across the pipe in bounded atomic chunks.
        pub fn send_inputs(&mut self, inputs: &[INPUT]) -> Result<(), String> {
            if inputs.is_empty() {
                return Ok(());
            }
            for chunk in inputs.chunks(WIRE_INPUT_MAX_BATCH) {
                let records: Vec<WireInputRecord> = chunk.iter().map(win32_input_to_wire).collect();
                let frame = encode_wire_input_frame(&records)
                    .ok_or_else(|| "failed to encode wire input frame".to_string())?;
                self.write_all_bounded(&frame)?;
            }
            Ok(())
        }

        fn write_all_bounded(&mut self, mut data: &[u8]) -> Result<(), String> {
            unsafe {
                while !data.is_empty() {
                    let _ = ResetEvent(self.event.0);
                    let mut ov: OVERLAPPED = zeroed();
                    ov.h_event = self.event.0;
                    let mut written: DWORD = 0;
                    let ok = WriteFile(
                        self.pipe.0,
                        data.as_ptr(),
                        data.len() as DWORD,
                        &mut written,
                        &mut ov,
                    );
                    if ok == 0 {
                        let err = GetLastError();
                        if err != ERROR_IO_PENDING {
                            return Err(format!("UIPI input pipe WriteFile error {err}"));
                        }
                        if WaitForSingleObject(self.event.0, 250) != WAIT_OBJECT_0 {
                            let _ = CancelIo(self.pipe.0);
                            return Err("UIPI input pipe write timed out".into());
                        }
                        if GetOverlappedResult(self.pipe.0, &ov, &mut written, 0) == 0 {
                            return Err(format!(
                                "UIPI input pipe GetOverlappedResult error {}",
                                GetLastError()
                            ));
                        }
                    }
                    if written == 0 {
                        return Err("UIPI input pipe wrote 0 bytes".into());
                    }
                    data = &data[(written as usize)..];
                }
                Ok(())
            }
        }
    }

    fn verify_caller_is_prismadesk_binary(caller_pid: u32) -> bool {
        unsafe {
            let proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, caller_pid);
            if proc.is_null() {
                return false;
            }
            let _guard = HandleGuard(proc);
            let mut buf = vec![0u16; 1024];
            let mut len = buf.len() as DWORD;
            if QueryFullProcessImageNameW(proc, 0, buf.as_mut_ptr(), &mut len) == 0 || len == 0 {
                return false;
            }
            let full_path = PathBuf::from(OsString::from_wide(&buf[..(len as usize)]));
            let Some(file_name) = full_path.file_name().and_then(|n| n.to_str()) else {
                return false;
            };
            file_name.eq_ignore_ascii_case("prismadesk-desktop.exe")
                || file_name.eq_ignore_ascii_case("prismadesk-host.exe")
                || file_name.eq_ignore_ascii_case("prismadesk-console-handoff.exe")
        }
    }

    fn find_winlogon_pid(target_session_id: u32) -> Option<u32> {
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap.is_null() || snap == INVALID_HANDLE_VALUE {
                return None;
            }
            let _snap_guard = HandleGuard(snap);
            let mut pe: PROCESSENTRY32W = zeroed();
            pe.dw_size = size_of::<PROCESSENTRY32W>() as DWORD;
            if Process32FirstW(snap, &mut pe) == 0 {
                return None;
            }
            loop {
                let len = pe
                    .sz_exe_file
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(pe.sz_exe_file.len());
                let exe_name = OsString::from_wide(&pe.sz_exe_file[..len]);
                if exe_name
                    .to_string_lossy()
                    .eq_ignore_ascii_case("winlogon.exe")
                {
                    let mut sid: DWORD = INVALID_SESSION_ID;
                    if ProcessIdToSessionId(pe.th32_process_id, &mut sid) != 0
                        && sid == target_session_id
                    {
                        return Some(pe.th32_process_id);
                    }
                }
                if Process32NextW(snap, &mut pe) == 0 {
                    break;
                }
            }
            None
        }
    }

    fn spawn_session_input_helper_in_console(
        target_sid: u32,
        caller_pid: u32,
        nonce: &str,
    ) -> Result<(), String> {
        if active_console_session_id() != Some(target_sid) {
            return Err(format!(
                "refusing UIPI input helper for non-console session {target_sid}"
            ));
        }
        let mut actual_caller_sid: DWORD = INVALID_SESSION_ID;
        let pid_sid_ok = unsafe { ProcessIdToSessionId(caller_pid, &mut actual_caller_sid) != 0 };
        if !pid_sid_ok || actual_caller_sid != target_sid {
            return Err(format!(
                "caller pid {caller_pid} does not belong to session {target_sid}"
            ));
        }
        if !verify_caller_is_prismadesk_binary(caller_pid) {
            return Err(format!(
                "caller pid {caller_pid} is not a recognized PrismaDesk executable"
            ));
        }

        let winlogon_pid = find_winlogon_pid(target_sid)
            .ok_or_else(|| format!("winlogon.exe not found in session {target_sid}"))?;

        let helper_exe = std::env::current_exe().unwrap_or_else(|_| handoff_binary_path());
        let helper_exe_str = helper_exe.to_string_lossy();
        let cmd_line = format!(
            "{} --session-input-helper-pid {} --session-input-helper-nonce {}",
            quote_win_arg(&helper_exe_str),
            caller_pid,
            nonce
        );
        let mut cmd_line_w = to_wide(&cmd_line);
        let mut desktop_w = to_wide(r"winsta0\default");
        let work_dir_w = helper_exe.parent().map(|p| os_to_wide(p.as_os_str()));

        unsafe {
            let mut winlogon_proc = OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_QUERY_INFORMATION,
                0,
                winlogon_pid,
            );
            if winlogon_proc.is_null() {
                winlogon_proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, winlogon_pid);
            }
            if winlogon_proc.is_null() {
                return Err(format!(
                    "OpenProcess(winlogon) failed (Win32 error {})",
                    GetLastError()
                ));
            }
            let _proc_guard = HandleGuard(winlogon_proc);

            let mut raw_token: HANDLE = ptr::null_mut();
            if OpenProcessToken(
                winlogon_proc,
                TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY,
                &mut raw_token,
            ) == 0
                && OpenProcessToken(winlogon_proc, TOKEN_DUPLICATE | TOKEN_QUERY, &mut raw_token)
                    == 0
            {
                return Err(format!(
                    "OpenProcessToken(winlogon) failed (Win32 error {})",
                    GetLastError()
                ));
            }
            let _tok_guard = HandleGuard(raw_token);

            let mut dup_token: HANDLE = ptr::null_mut();
            if DuplicateTokenEx(
                raw_token,
                MAXIMUM_ALLOWED,
                ptr::null(),
                SECURITY_IMPERSONATION,
                TOKEN_PRIMARY,
                &mut dup_token,
            ) == 0
            {
                return Err(format!(
                    "DuplicateTokenEx failed (Win32 error {})",
                    GetLastError()
                ));
            }
            let _dup_guard = HandleGuard(dup_token);

            if SetTokenInformation(
                dup_token,
                TOKEN_SESSION_ID,
                (&target_sid as *const DWORD).cast(),
                size_of::<DWORD>() as DWORD,
            ) == 0
            {
                return Err(format!(
                    "SetTokenInformation(TokenSessionId) failed (Win32 error {})",
                    GetLastError()
                ));
            }

            let mut env_block: LPVOID = ptr::null_mut();
            if CreateEnvironmentBlock(&mut env_block, dup_token, 0) == 0 {
                env_block = ptr::null_mut();
            }
            let _env_guard = EnvBlockGuard(env_block);

            let mut si: STARTUPINFOW = zeroed();
            si.cb = size_of::<STARTUPINFOW>() as DWORD;
            si.lp_desktop = desktop_w.as_mut_ptr();
            si.dw_flags = STARTF_USESHOWWINDOW;
            si.w_show_window = SW_HIDE;

            let mut pi: PROCESS_INFORMATION = zeroed();
            let creation_flags = CREATE_NO_WINDOW
                | if env_block.is_null() {
                    0
                } else {
                    CREATE_UNICODE_ENVIRONMENT
                };
            let work_dir_ptr = work_dir_w.as_ref().map_or(ptr::null(), |v| v.as_ptr());

            if CreateProcessAsUserW(
                dup_token,
                ptr::null(),
                cmd_line_w.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                creation_flags,
                env_block,
                work_dir_ptr,
                &si,
                &mut pi,
            ) == 0
            {
                return Err(format!(
                    "CreateProcessAsUserW(input-helper) failed (Win32 error {})",
                    GetLastError()
                ));
            }
            let _child_proc = HandleGuard(pi.h_process);
            let _child_thread = HandleGuard(pi.h_thread);
            info!(
                target_sid,
                caller_pid,
                helper_pid = pi.dw_process_id,
                "spawned session-scoped UIPI input helper"
            );
            Ok(())
        }
    }

    fn read_pipe_exact(pipe: HANDLE, mut buf: &mut [u8]) -> Result<bool, String> {
        let mut first_read = true;
        unsafe {
            while !buf.is_empty() {
                let mut got: DWORD = 0;
                let ok = ReadFile(
                    pipe,
                    buf.as_mut_ptr(),
                    buf.len() as DWORD,
                    &mut got,
                    ptr::null_mut(),
                );
                if ok == 0 {
                    let err = GetLastError();
                    if err == ERROR_BROKEN_PIPE || err == ERROR_PIPE_NOT_CONNECTED {
                        return if first_read {
                            Ok(false)
                        } else {
                            Err("truncated frame before pipe EOF".into())
                        };
                    }
                    return Err(format!("ReadFile failed (Win32 error {err})"));
                }
                if got == 0 {
                    return if first_read {
                        Ok(false)
                    } else {
                        Err("unexpected 0-byte read mid-frame".into())
                    };
                }
                first_read = false;
                buf = &mut buf[(got as usize)..];
            }
            Ok(true)
        }
    }

    /// Runs the session-scoped `SYSTEM` input helper process (`--session-input-helper-pid <pid>
    /// --session-input-helper-nonce <nonce>`).
    ///
    /// Connects to the caller's outbound named pipe, verifies `GetNamedPipeServerProcessId ==
    /// caller_pid`, spawns a parent-exit watchdog on `SYNCHRONIZE`, and dispatches atomic
    /// `SendInput` batches on the active input desktop (`WinSta0\Default` or `WinSta0\Winlogon`)
    /// until the pipe closes or the parent process exits.
    pub fn run_session_input_helper(caller_pid: u32, nonce: &str) -> Result<(), String> {
        if caller_pid == 0 || !is_valid_pipe_nonce(nonce) {
            return Err("invalid session input helper arguments".into());
        }

        unsafe {
            let parent_watch = OpenProcess(SYNCHRONIZE_RIGHT, 0, caller_pid);
            if parent_watch.is_null() {
                return Ok(());
            }
            let parent_addr = parent_watch as usize;
            let _ = thread::Builder::new()
                .name("prisma-input-parent-watch".into())
                .spawn(move || {
                    let handle = parent_addr as HANDLE;
                    let _ = WaitForSingleObject(handle, INFINITE);
                    let _ = CloseHandle(handle);
                    std::process::exit(0);
                });

            let pipe_name = build_input_pipe_name(caller_pid, nonce);
            let pipe_name_w = to_wide(&pipe_name);
            let raw_pipe = CreateFileW(
                pipe_name_w.as_ptr(),
                GENERIC_READ_RIGHT,
                0,
                ptr::null(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            );
            if raw_pipe.is_null() || raw_pipe == INVALID_HANDLE_VALUE {
                return Err(format!(
                    "CreateFileW(input pipe) failed (Win32 error {})",
                    GetLastError()
                ));
            }
            let pipe = HandleGuard(raw_pipe);

            let mut server_pid: DWORD = 0;
            if GetNamedPipeServerProcessId(pipe.0, &mut server_pid) == 0 || server_pid != caller_pid
            {
                return Err(format!(
                    "pipe server PID mismatch (expected {caller_pid}, got {server_pid})"
                ));
            }

            let mut header = [0u8; 4];
            let mut payload = vec![0u8; WIRE_INPUT_MAX_BATCH * WIRE_INPUT_RECORD_LEN];
            let mut win_inputs = Vec::<INPUT>::with_capacity(64);

            loop {
                match read_pipe_exact(pipe.0, &mut header) {
                    Ok(false) => break,
                    Ok(true) => {}
                    Err(err) => {
                        debug!("UIPI input helper exiting on header read: {err}");
                        break;
                    }
                }
                let Some(count) = decode_wire_input_frame_header(&header) else {
                    warn!("UIPI input helper received malformed frame header; exiting");
                    break;
                };
                let byte_len = count * WIRE_INPUT_RECORD_LEN;
                match read_pipe_exact(pipe.0, &mut payload[..byte_len]) {
                    Ok(true) => {}
                    _ => break,
                }
                let Some(records) = decode_wire_input_records(&payload[..byte_len], count) else {
                    warn!("UIPI input helper received invalid record payload; exiting");
                    break;
                };

                win_inputs.clear();
                win_inputs.extend(records.into_iter().map(wire_to_win32_input));
                crate::input_power::windows_input::sync_thread_to_input_desktop();
                if let Err(err) =
                    crate::input_power::windows_input::dispatch_atomic_inputs(&win_inputs)
                {
                    debug!("UIPI input helper SendInput warning: {err}");
                }
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // One-shot Session-0 `ServiceMain` (`--rdp-handoff-service`)
    // -----------------------------------------------------------------------

    static ONESHOT_STATUS_HANDLE: AtomicUsize = AtomicUsize::new(0);

    fn report_oneshot_status(state: DWORD, win32_exit_code: DWORD, check_point: DWORD) {
        let raw = ONESHOT_STATUS_HANDLE.load(Ordering::SeqCst);
        if raw == 0 {
            return;
        }
        let status = SERVICE_STATUS {
            dw_service_type: SERVICE_WIN32_OWN_PROCESS,
            dw_current_state: state,
            dw_controls_accepted: 0,
            dw_win32_exit_code: win32_exit_code,
            dw_service_specific_exit_code: 0,
            dw_check_point: check_point,
            dw_wait_hint: if state == SERVICE_START_PENDING {
                3_000
            } else {
                0
            },
        };
        unsafe {
            SetServiceStatus(raw as SERVICE_STATUS_HANDLE, &status);
        }
    }

    unsafe extern "system" fn oneshot_ctrl_handler(
        control: DWORD,
        _event_type: DWORD,
        _event_data: LPVOID,
        _context: LPVOID,
    ) -> DWORD {
        match control {
            SERVICE_CONTROL_INTERROGATE => NO_ERROR,
            _ => ERROR_CALL_NOT_IMPLEMENTED,
        }
    }

    unsafe extern "system" fn oneshot_service_main(argc: DWORD, argv: *mut LPWSTR) {
        let name_w = to_wide(HANDOFF_SERVICE_NAME);
        let handle = unsafe {
            RegisterServiceCtrlHandlerExW(
                name_w.as_ptr(),
                Some(oneshot_ctrl_handler),
                ptr::null_mut(),
            )
        };
        if handle.is_null() {
            return;
        }
        ONESHOT_STATUS_HANDLE.store(handle as usize, Ordering::SeqCst);
        report_oneshot_status(SERVICE_START_PENDING, NO_ERROR, 1);
        report_oneshot_status(SERVICE_RUNNING, NO_ERROR, 0);

        let mut args = Vec::<String>::new();
        if !argv.is_null() {
            for idx in 1..(argc as usize) {
                let ptr = unsafe { *argv.add(idx) };
                args.push(unsafe { wide_ptr_to_string(ptr) });
            }
        }

        let action_res = std::panic::catch_unwind(|| {
            if args
                .first()
                .is_some_and(|a| a.eq_ignore_ascii_case("input"))
            {
                if args.len() < 4 {
                    return Err("missing arguments for input helper launch".to_string());
                }
                let Some((sid, pid, nonce)) =
                    parse_input_helper_service_args(&args[1], &args[2], &args[3])
                else {
                    return Err("rejected malformed input helper arguments".to_string());
                };
                spawn_session_input_helper_in_console(sid, pid, &nonce)
            } else if args
                .first()
                .is_some_and(|a| a.eq_ignore_ascii_case("reset-idd"))
            {
                restart_prismadesk_idd_device().map(|_| ())
            } else {
                let requested_sid = args.first().and_then(|s| parse_requested_session_arg(s));
                perform_system_console_handoff(requested_sid)
            }
        });

        let exit_code = match action_res {
            Ok(Ok(())) => NO_ERROR,
            Ok(Err(err)) => {
                warn!("PrismaDeskConsoleHandoff failed: {err}");
                1
            }
            Err(_) => {
                warn!("PrismaDeskConsoleHandoff panicked");
                2
            }
        };

        report_oneshot_status(SERVICE_STOPPED, exit_code, 0);
    }

    /// Entry point for `--rdp-handoff-service`: runs one `tscon` handoff or spawns one session
    /// UIPI input helper in Session 0 and exits immediately.
    pub fn run_oneshot_handoff_service_dispatcher() -> Result<(), String> {
        ONESHOT_STATUS_HANDLE.store(0, Ordering::SeqCst);
        let mut name_w = to_wide(HANDOFF_SERVICE_NAME);
        let table = [
            SERVICE_TABLE_ENTRYW {
                lp_service_name: name_w.as_mut_ptr(),
                lp_service_proc: Some(oneshot_service_main),
            },
            SERVICE_TABLE_ENTRYW {
                lp_service_name: ptr::null_mut(),
                lp_service_proc: None,
            },
        ];
        let ok = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
        if ok == 0 {
            return Err(format!(
                "StartServiceCtrlDispatcherW({HANDOFF_SERVICE_NAME}) failed (Win32 error {})",
                unsafe { GetLastError() }
            ));
        }
        Ok(())
    }
}

#[cfg(windows)]
pub use win_impl::{
    ElevatedInputBridge, active_console_session_id,
    can_request_idd_driver_reset_without_elevation, current_process_session_id,
    handoff_current_session_to_console, has_other_active_sessions, install_handoff_helper,
    is_current_process_system, is_elevated, is_handoff_ready, is_idd_reset_handoff_ready,
    is_legacy_handoff_installed, is_session_on_physical_console, needs_console_handoff,
    other_prismadesk_host_process_running, request_idd_driver_reset,
    reset_idd_driver_or_upgrade_helper, restart_prismadesk_idd_device,
    run_oneshot_handoff_service_dispatcher, run_session_input_helper, uninstall_handoff_helper,
    wts_client_protocol_type, wts_session_username,
};

#[cfg(not(windows))]
pub fn has_other_active_sessions() -> bool {
    false
}

#[cfg(not(windows))]
pub fn needs_console_handoff() -> bool {
    false
}

#[cfg(not(windows))]
pub fn is_handoff_ready() -> bool {
    true
}

#[cfg(not(windows))]
pub fn is_legacy_handoff_installed() -> bool {
    false
}

#[cfg(not(windows))]
pub fn handoff_current_session_to_console() -> Result<bool, String> {
    Ok(false)
}

#[cfg(not(windows))]
pub fn request_idd_driver_reset() -> Result<bool, String> {
    Ok(false)
}

#[cfg(not(windows))]
pub fn is_idd_reset_handoff_ready() -> bool {
    false
}

#[cfg(not(windows))]
pub fn can_request_idd_driver_reset_without_elevation() -> bool {
    false
}

#[cfg(not(windows))]
pub fn other_prismadesk_host_process_running() -> bool {
    false
}

#[cfg(not(windows))]
pub fn reset_idd_driver_or_upgrade_helper(install_flag: &str) -> Result<bool, String> {
    let _ = install_flag;
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_interactive_start_ace_is_idempotent_and_preserves_sacl_ordering() {
        let base = "D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)";
        let first = append_interactive_start_ace_to_dacl_sddl(base);
        assert_eq!(
            first,
            "D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)(A;;CCLCRP;;;IU)"
        );
        let second = append_interactive_start_ace_to_dacl_sddl(&first);
        assert_eq!(
            first, second,
            "appending the IU start ACE must be idempotent"
        );

        let with_sacl = "D:(A;;FA;;;SY)S:(AU;FA;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;WD)";
        let inserted = append_interactive_start_ace_to_dacl_sddl(with_sacl);
        assert_eq!(
            inserted,
            "D:(A;;FA;;;SY)(A;;CCLCRP;;;IU)S:(AU;FA;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;WD)"
        );

        assert_eq!(
            append_interactive_start_ace_to_dacl_sddl(""),
            FALLBACK_SERVICE_DACL_SDDL
        );
    }

    #[test]
    fn requested_session_arg_accepts_only_valid_nonzero_u32_digits() {
        assert_eq!(parse_requested_session_arg("2"), Some(2));
        assert_eq!(parse_requested_session_arg(" 14 "), Some(14));
        assert_eq!(parse_requested_session_arg("0"), None);
        assert_eq!(parse_requested_session_arg("4294967295"), None);
        assert_eq!(parse_requested_session_arg(""), None);
        assert_eq!(parse_requested_session_arg("2 && calc"), None);
        assert_eq!(parse_requested_session_arg("-1"), None);
    }

    #[test]
    fn input_helper_service_args_enforce_strict_hex_nonce_and_nonzero_ids() {
        let valid_nonce = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            parse_input_helper_service_args("2", "14520", valid_nonce),
            Some((2, 14520, valid_nonce.to_string()))
        );
        // Uppercase, wrong length, injection characters, or zero session/pid must all fail.
        assert_eq!(
            parse_input_helper_service_args("0", "14520", valid_nonce),
            None
        );
        assert_eq!(parse_input_helper_service_args("2", "0", valid_nonce), None);
        assert_eq!(
            parse_input_helper_service_args("2", "14520", "0123456789ABCDEF0123456789abcdef"),
            None
        );
        assert_eq!(
            parse_input_helper_service_args("2", "14520", "0123456789abcdef"),
            None
        );
        assert_eq!(
            parse_input_helper_service_args("2", "14520", "0123456789abcdef0123456789abcde!"),
            None
        );
    }

    #[test]
    fn wire_input_frame_roundtrips_mouse_and_keyboard_batches_accurately() {
        let records = vec![
            WireInputRecord {
                kind: WireInputKind::Mouse,
                w_vk: 0,
                w_scan: 0,
                dx: 32_768,
                dy: -1024,
                dw_flags: 0x8001,
                mouse_data: 120,
            },
            WireInputRecord {
                kind: WireInputKind::Keyboard,
                w_vk: 0x1B,
                w_scan: 0x01,
                dx: 0,
                dy: 0,
                dw_flags: 0x0008,
                mouse_data: 0,
            },
        ];
        let encoded = encode_wire_input_frame(&records).expect("encode batch");
        assert_eq!(encoded.len(), 4 + 2 * WIRE_INPUT_RECORD_LEN);
        let header: [u8; 4] = encoded[..4].try_into().unwrap();
        let count = decode_wire_input_frame_header(&header).expect("valid header");
        assert_eq!(count, 2);
        let decoded = decode_wire_input_records(&encoded[4..], count).expect("valid records");
        assert_eq!(decoded, records);

        assert!(encode_wire_input_frame(&[]).is_none());
        assert!(decode_wire_input_frame_header(&[b'X', b'X', 1, 0]).is_none());
        assert!(decode_wire_input_frame_header(&[b'P', b'I', 0, 0]).is_none());
    }

    #[test]
    fn policy_selector_enforces_exclusive_takeover_and_evicts_all_other_active_sessions() {
        let candidates = vec![
            SessionCandidate {
                session_id: 2,
                state: WTS_STATE_DISCONNECTED,
                username: "Alice".into(),
                has_prismadesk_process: false,
            },
            SessionCandidate {
                session_id: 4,
                state: WTS_STATE_ACTIVE,
                username: "Alice".into(),
                has_prismadesk_process: true,
            },
        ];

        assert_eq!(
            select_handoff_target_session(Some(4), Some(3), None, &candidates),
            Ok(Some(4))
        );
        assert_eq!(
            select_handoff_target_session(None, Some(3), None, &candidates),
            Ok(Some(4))
        );
        assert_eq!(
            select_handoff_target_session(Some(3), Some(3), Some("Alice"), &candidates),
            Ok(None)
        );
        // Exclusive takeover: an authenticated PrismaDesk login claims the console even if another
        // session previously occupied it, and disconnects every other active remote session.
        assert_eq!(
            select_handoff_target_session(Some(4), Some(3), Some("Bob"), &candidates),
            Ok(Some(4))
        );

        let all_wts = vec![
            (0, WTS_STATE_ACTIVE),       // Session 0 services -> never evict
            (4, WTS_STATE_ACTIVE),       // Current PrismaDesk host session -> keep
            (5, WTS_STATE_ACTIVE),       // Other active RDP session -> evict!
            (6, 1 /* WTSConnected */),   // Connected listener/remote session -> evict!
            (7, WTS_STATE_DISCONNECTED), // Already disconnected -> skip
        ];
        assert_eq!(
            select_other_active_sessions_to_evict(4, &all_wts),
            vec![5, 6]
        );
    }

    #[test]
    fn multi_sz_hwid_match_only_accepts_exact_prismadesk_idd_driver() {
        let to_multi = |items: &[&str]| -> Vec<u16> {
            let mut out = Vec::new();
            for item in items {
                out.extend(item.encode_utf16());
                out.push(0);
            }
            out.push(0);
            out
        };
        assert!(multi_sz_contains_prismadesk_idd_hwid(&to_multi(&[
            "Root\\PrismaDeskIddDriver"
        ])));
        assert!(multi_sz_contains_prismadesk_idd_hwid(&to_multi(&[
            "PCI\\VEN_10DE",
            "root\\prismadeskidddriver"
        ])));
        assert!(!multi_sz_contains_prismadesk_idd_hwid(&to_multi(&[
            "Root\\GameViewerIddDriver",
            "Microsoft\\RemoteDisplayAdapter",
            "Root\\PrismaDeskIddDriver2"
        ])));
        assert!(!multi_sz_contains_prismadesk_idd_hwid(&[0, 0]));
    }

    #[test]
    fn service_description_idd_reset_marker_rejects_v2_and_accepts_v3() {
        let v2 = "PrismaDesk helper [handoff-v2:tscon+uipi-input]";
        let v3 = "PrismaDesk helper [handoff-v2:tscon+uipi-input] [handoff-v3:idd-reset]";
        assert!(!service_description_supports_idd_reset(v2));
        assert!(!service_description_supports_idd_reset(""));
        assert!(service_description_supports_idd_reset(v3));
    }
}
