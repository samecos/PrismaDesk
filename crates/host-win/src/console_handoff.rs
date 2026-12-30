//! On-demand, zero-daemon Windows console handoff helper (`PrismaDeskConsoleHandoff`).
//!
//! When a user launches PrismaDesk inside a Windows Remote Desktop (RDP) session and enables
//! incoming hosting, the network plane (signaling registration, LAN discovery beacon, and UDP
//! direct/hole-punch listeners) runs directly inside the normal user process with zero background
//! polling and zero interference with normal RDP usage, reconnects, or lock-screen privacy.
//!
//! Physical GPU DXGI Desktop Duplication cannot run against the Microsoft Remote Display indirect
//! adapter (`rdpidd`), and standard or elevated `Administrator` processes on Windows 10/11 cannot
//! execute passwordless `tscon.exe <sid> /dest:console` (`Access is denied`, Win32 error 5) — only
//! `NT AUTHORITY\SYSTEM` holds the kernel session-rerouting privilege without requiring the user's
//! plaintext Windows password.
//!
//! Instead of running an always-on Session-0 daemon that constantly polls WTS sessions or locks the
//! main application binary, this module registers a `SERVICE_DEMAND_START` (manual, never
//! auto-started, `0` background processes when idle) one-shot SCM service backed by an isolated,
//! ACL-locked binary copy under `%ProgramData%\PrismaDesk\handoff\prismadesk-console-handoff.exe`:
//! - Its service DACL grants `Interactive Users` (`IU`) `SERVICE_QUERY_CONFIG |
//!   SERVICE_QUERY_STATUS | SERVICE_START` (`(A;;CCLCRP;;;IU)`), allowing an unprivileged logged-in
//!   host process to trigger it on demand **only after** an inbound PrismaDesk peer passes
//!   `Authenticate` password and rate-limit verification.
//! - When triggered, the one-shot `ServiceMain` runs in Session 0 as `LocalSystem`, verifies that
//!   no *other* local user is currently logged into the physical console, runs
//!   `%SystemRoot%\System32\tscon.exe <target_sid> /dest:console` to disconnect RDP and reattach
//!   the active user desktop directly onto the physical GPU console, immediately reports
//!   `SERVICE_STOPPED`, and exits within ~200 ms.

use std::time::Duration;

/// SCM service name of the on-demand one-shot console handoff helper.
pub const HANDOFF_SERVICE_NAME: &str = "PrismaDeskConsoleHandoff";

/// SDDL ACE granting Interactive Users (`IU`) read/query status and on-demand start rights on the
/// one-shot handoff service, without granting configuration-change (`DC`) or write-DAC (`WD`)
/// permissions.
pub const INTERACTIVE_START_SERVICE_ACE: &str = "(A;;CCLCRP;;;IU)";

/// Fallback complete service DACL SDDL used only if querying the OS default DACL fails.
pub const FALLBACK_SERVICE_DACL_SDDL: &str = "D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)(A;;CCLCSWRPLOCRRC;;;IU)(A;;CCLCSWLOCRRC;;;SU)";

/// Directory DACL locking `%ProgramData%\PrismaDesk\handoff` strictly to `LocalSystem` and
/// `Builtin Administrators` (`PROTECTED_DACL`, inheritance disabled) so unprivileged users can
/// never replace or tamper with the helper executable.
pub const HANDOFF_DIR_DACL_SDDL: &str = "D:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

/// WTS session connect state: active interactive session (`WTSActive`).
pub const WTS_STATE_ACTIVE: i32 = 0;
/// WTS session connect state: disconnected interactive session (`WTSDisconnected`).
pub const WTS_STATE_DISCONNECTED: i32 = 4;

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
///
/// If `base_dacl_sddl` does not begin with `"D:"`, returns [`FALLBACK_SERVICE_DACL_SDDL`]. If an
/// `"S:"` SACL section is present, inserts the ACE at the end of the `"D:"` section before `"S:"`.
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
///
/// Session `0` (services) and `0xFFFF_FFFF` (`INVALID_SESSION_ID`) are rejected.
pub fn parse_requested_session_arg(arg: &str) -> Option<u32> {
    let trimmed = arg.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let sid = trimmed.parse::<u32>().ok()?;
    (sid != 0 && sid != u32::MAX).then_some(sid)
}

/// Pure policy selector deciding which user session (if any) should be reattached to `/dest:console`.
///
/// Rules:
/// 1. Session `0` is never eligible.
/// 2. If `requested_sid` already equals `console_sid` (and is not in an RDP protocol state), returns
///    `Ok(None)` (already on physical console; no-op).
/// 3. If the physical console already has a logged-in user whose name differs (case-insensitively)
///    from the target session's user, returns [`HandoffPolicyError::ConsoleOccupiedByOtherUser`].
/// 4. When `requested_sid` is provided, only that exact session in `candidates` (which must be
///    `WTS_STATE_ACTIVE` or `WTS_STATE_DISCONNECTED` with a non-empty username) may be selected.
/// 5. When `requested_sid` is `None`, prefers sessions running PrismaDesk and `WTS_STATE_ACTIVE`
///    over `WTS_STATE_DISCONNECTED`.
pub fn select_handoff_target_session(
    requested_sid: Option<u32>,
    console_sid: Option<u32>,
    console_user: Option<&str>,
    candidates: &[SessionCandidate],
) -> Result<Option<u32>, HandoffPolicyError> {
    let console_user_clean = console_user.map(str::trim).filter(|s| !s.is_empty());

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
        if let Some(cu) = console_user_clean
            && !cu.eq_ignore_ascii_case(matched.username.trim())
        {
            return Err(HandoffPolicyError::ConsoleOccupiedByOtherUser {
                console_session_id: console_sid.unwrap_or(0),
                console_user: cu.to_string(),
            });
        }
        return Ok(Some(matched.session_id));
    }

    if let Some(cu) = console_user_clean {
        return Err(HandoffPolicyError::ConsoleOccupiedByOtherUser {
            console_session_id: console_sid.unwrap_or(0),
            console_user: cu.to_string(),
        });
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

#[cfg(windows)]
mod win_impl {
    use super::*;
    use std::ffi::{OsStr, OsString, c_void};
    use std::mem::{size_of, zeroed};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::ptr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;
    use std::time::Instant;
    use tracing::{info, warn};

    #[allow(non_camel_case_types)]
    type BOOL = i32;
    #[allow(non_camel_case_types)]
    type DWORD = u32;
    #[allow(non_camel_case_types)]
    type LPVOID = *mut c_void;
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

    const HANDOFF_SERVICE_DISPLAY_NAME: &str = "PrismaDesk Console Handoff Helper";
    const HANDOFF_SERVICE_DESCRIPTION: &str = "PrismaDesk on-demand one-shot RDP-to-physical-console handoff helper (zero background process when idle)";

    const SC_MANAGER_CONNECT: DWORD = 0x0001;
    const SC_MANAGER_ALL_ACCESS: DWORD = 0x000F_003F;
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
    const ERROR_CALL_NOT_IMPLEMENTED: DWORD = 120;
    const ERROR_INSUFFICIENT_BUFFER: DWORD = 122;
    const ERROR_SERVICE_ALREADY_RUNNING: DWORD = 1056;
    const ERROR_SERVICE_DOES_NOT_EXIST: DWORD = 1060;
    const ERROR_SERVICE_NOT_ACTIVE: DWORD = 1062;
    const ERROR_SERVICE_MARKED_FOR_DELETE: DWORD = 1072;

    const DACL_SECURITY_INFORMATION: DWORD = 0x0000_0004;
    const PROTECTED_DACL_SECURITY_INFORMATION: DWORD = 0x8000_0000;
    const SDDL_REVISION_1: DWORD = 1;
    const SE_FILE_OBJECT: u32 = 1;

    const TOKEN_QUERY: DWORD = 0x0008;
    const TOKEN_USER_CLASS: DWORD = 1;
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
    const SW_HIDE_I32: i32 = 0;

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
        fn GetTokenInformation(
            token_handle: HANDLE,
            token_information_class: DWORD,
            token_information: LPVOID,
            token_information_length: DWORD,
            return_length: *mut DWORD,
        ) -> BOOL;
        fn IsWellKnownSid(p_sid: LPVOID, well_known_sid_type: u32) -> BOOL;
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
        fn WTSFreeMemory(p_memory: LPVOID);
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLastError() -> DWORD;
        fn GetCurrentProcess() -> HANDLE;
        fn GetCurrentProcessId() -> DWORD;
        fn ProcessIdToSessionId(dw_process_id: DWORD, p_session_id: *mut DWORD) -> BOOL;
        fn WTSGetActiveConsoleSessionId() -> DWORD;
        fn CloseHandle(h_object: HANDLE) -> BOOL;
        fn LocalFree(h_mem: LPVOID) -> LPVOID;
        fn GetSystemDirectoryW(lp_buffer: LPWSTR, u_size: DWORD) -> DWORD;
        fn CreateToolhelp32Snapshot(dw_flags: DWORD, th32_process_id: DWORD) -> HANDLE;
        fn Process32FirstW(h_snapshot: HANDLE, lppe: *mut PROCESSENTRY32W) -> BOOL;
        fn Process32NextW(h_snapshot: HANDLE, lppe: *mut PROCESSENTRY32W) -> BOOL;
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
    ///
    /// Covers both an actively connected RDP session (`WTS_PROTOCOL_RDP` / `SM_REMOTESESSION`) and
    /// a session that the user just disconnected from RDP (`my_sid != active_console_sid`).
    /// Session 0 (non-interactive services) always returns `false`.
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

    /// Returns whether `session_id` is currently attached directly to the physical GPU console.
    pub fn is_session_on_physical_console(session_id: u32) -> bool {
        session_id != 0
            && active_console_session_id() == Some(session_id)
            && wts_client_protocol_type(session_id) == Some(WTS_PROTOCOL_CONSOLE)
    }

    /// Fast, non-elevated check (`< 0.2 ms`, zero subprocesses) verifying that either this process
    /// already runs as `LocalSystem` or the on-demand `PrismaDeskConsoleHandoff` service is
    /// installed and grants `SERVICE_START` to the current user token.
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
            let svc = OpenServiceW(scm, name_w.as_ptr(), SERVICE_START | SERVICE_QUERY_STATUS);
            if svc.is_null() {
                return false;
            }
            let _svc_guard = ScHandleGuard(svc);
            true
        }
    }

    fn system32_tscon_path() -> PathBuf {
        unsafe {
            let mut buf = vec![0u16; MAX_PATH + 32];
            let len = GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as DWORD) as usize;
            if len > 0 && len < buf.len() {
                let dir = OsString::from_wide(&buf[..len]);
                return PathBuf::from(dir).join("tscon.exe");
            }
        }
        PathBuf::from(r"C:\Windows\System32\tscon.exe")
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

    /// Installs or updates the zero-daemon on-demand `PrismaDeskConsoleHandoff` helper.
    ///
    /// Copies the current executable into the ACL-locked
    /// `%ProgramData%\PrismaDesk\handoff\prismadesk-console-handoff.exe` path (so the caller's
    /// working binary is never locked), registers `PrismaDeskConsoleHandoff` as
    /// `SERVICE_DEMAND_START` (never auto-started at boot, `0` background processes when idle),
    /// and grants `Interactive Users` (`IU`) permission to trigger it on demand.
    pub fn install_handoff_helper(elevate_flag: &str) -> Result<(), String> {
        if !is_elevated() {
            elevate_self(elevate_flag)?;
            let deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < deadline {
                if is_handoff_ready() {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(200));
            }
            return Err(format!(
                "等待按需控制台切换助手 ({HANDOFF_SERVICE_NAME}) 授权生效超时"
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

        Ok(())
    }

    /// Removes the on-demand `PrismaDeskConsoleHandoff` service and its isolated binary copy.
    pub fn uninstall_handoff_helper(elevate_flag: &str) -> Result<(), String> {
        if !is_elevated() {
            elevate_self(elevate_flag)?;
            let deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < deadline {
                if !is_handoff_ready() {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(200));
            }
            return Err(format!("等待移除 {HANDOFF_SERVICE_NAME} 超时"));
        }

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
            Ok(Some(target_sid)) => execute_tscon_to_console(target_sid),
            Ok(None) => Ok(()),
            Err(policy_err) => Err(policy_err.to_string()),
        }
    }

    /// Triggers an immediate handoff of the current interactive user session from RDP (or
    /// `WTSDisconnected`) back to the physical GPU console and waits up to 3.5 seconds for the WTS
    /// protocol stack to report `WTS_PROTOCOL_CONSOLE` (`0`).
    pub fn handoff_current_session_to_console() -> Result<bool, String> {
        if !needs_console_handoff() {
            return Ok(false);
        }
        let my_sid = current_process_session_id()
            .ok_or_else(|| "无法查询当前进程的 Windows 会话 ID".to_string())?;
        if my_sid == 0 {
            return Ok(false);
        }

        // Pre-validate local console occupancy before invoking the service so multi-user conflicts
        // report a clear deterministic message immediately.
        let console_sid = active_console_session_id();
        if let Some(csid) = console_sid
            && csid != my_sid
            && let Some(console_user) = wts_session_username(csid)
        {
            let my_user = wts_session_username(my_sid).unwrap_or_default();
            if !console_user.eq_ignore_ascii_case(my_user.trim()) {
                return Err(HandoffPolicyError::ConsoleOccupiedByOtherUser {
                    console_session_id: csid,
                    console_user,
                }
                .to_string());
            }
        }

        if is_current_process_system() {
            execute_tscon_to_console(my_sid)?;
        } else {
            trigger_oneshot_handoff_service(my_sid)?;
        }

        // Wait for LSM / Win32k to finish detaching `rdpidd` and binding `my_sid` onto the
        // physical console before DXGI output enumeration runs.
        let settle_deadline = Instant::now() + Duration::from_millis(3_500);
        while Instant::now() < settle_deadline {
            if is_session_on_physical_console(my_sid) {
                // Brief extra cushion so WDDM / DWM output arrival settles cleanly.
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

    fn trigger_oneshot_handoff_service(my_sid: u32) -> Result<(), String> {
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

            let sid_arg = to_wide(&my_sid.to_string());
            let args = [sid_arg.as_ptr()];
            if StartServiceW(svc, 1, args.as_ptr()) == 0 {
                let err = GetLastError();
                if err != ERROR_SERVICE_ALREADY_RUNNING {
                    return Err(format!(
                        "{} (StartServiceW error {err})",
                        crate::capture_dxgi_wgc::RDP_SESSION_GUIDANCE
                    ));
                }
            }

            let wait_deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < wait_deadline {
                let mut status: SERVICE_STATUS = zeroed();
                if QueryServiceStatus(svc, &mut status) == 0 {
                    break;
                }
                if status.dw_current_state == SERVICE_STOPPED {
                    if status.dw_win32_exit_code != NO_ERROR {
                        warn!(
                            exit_code = status.dw_win32_exit_code,
                            "PrismaDeskConsoleHandoff one-shot service reported non-zero exit code"
                        );
                    }
                    break;
                }
                thread::sleep(Duration::from_millis(40));
            }
            Ok(())
        }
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

        let requested_sid = if argc >= 2 && !argv.is_null() {
            let arg1_ptr = unsafe { *argv.add(1) };
            let raw_arg = unsafe { wide_ptr_to_string(arg1_ptr) };
            parse_requested_session_arg(&raw_arg)
        } else {
            None
        };

        let exit_code =
            match std::panic::catch_unwind(|| perform_system_console_handoff(requested_sid)) {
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

    /// Entry point for `--rdp-handoff-service`: runs one `tscon` handoff in Session 0 and exits.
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
    active_console_session_id, current_process_session_id, handoff_current_session_to_console,
    install_handoff_helper, is_current_process_system, is_elevated, is_handoff_ready,
    is_session_on_physical_console, needs_console_handoff, run_oneshot_handoff_service_dispatcher,
    uninstall_handoff_helper, wts_client_protocol_type, wts_session_username,
};

#[cfg(not(windows))]
pub fn needs_console_handoff() -> bool {
    false
}

#[cfg(not(windows))]
pub fn is_handoff_ready() -> bool {
    true
}

#[cfg(not(windows))]
pub fn handoff_current_session_to_console() -> Result<bool, String> {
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
    fn policy_selector_protects_other_console_users_and_prioritizes_active_prismadesk_rdp() {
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

        // Standard Windows single-user RDP state: physical console sits on empty Winlogon session 3.
        assert_eq!(
            select_handoff_target_session(Some(4), Some(3), None, &candidates),
            Ok(Some(4))
        );
        assert_eq!(
            select_handoff_target_session(None, Some(3), None, &candidates),
            Ok(Some(4))
        );

        // Already on physical console -> clean no-op.
        assert_eq!(
            select_handoff_target_session(Some(3), Some(3), Some("Alice"), &candidates),
            Ok(None)
        );

        // Multi-user server where Bob is physically sitting at the console -> must never evict Bob!
        assert_eq!(
            select_handoff_target_session(Some(4), Some(3), Some("Bob"), &candidates),
            Err(HandoffPolicyError::ConsoleOccupiedByOtherUser {
                console_session_id: 3,
                console_user: "Bob".into(),
            })
        );
    }
}
