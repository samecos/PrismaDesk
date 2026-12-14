//! Windows Session-0 `LocalSystem` Service & Active-Console Host Supervisor.
//!
//! Runs `PrismaDeskService` in Session 0 as `NT AUTHORITY\SYSTEM`, automatically:
//! 1. Reattaching any `WTSDisconnected` user session back to the physical GPU console
//!    via `tscon.exe <sid> /dest:console` when the physical console has no user attached.
//! 2. Spawning and supervising `<exe> --console-host --config "<cfg>"` inside the active
//!    physical console session (`WTSGetActiveConsoleSessionId()`) using `winlogon.exe`'s
//!    duplicated `SYSTEM` primary token so DXGI Desktop Duplication and input injection
//!    work across normal desktops, Lock/Login Screen (`WinSta0\Winlogon`), and UAC prompts.

use std::ffi::{OsStr, OsString, c_void};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub const SERVICE_NAME: &str = "PrismaDeskService";
const SERVICE_DISPLAY_NAME: &str = "PrismaDesk Remote Desktop Service";
const SERVICE_DESCRIPTION: &str =
    "PrismaDesk unattended remote desktop host service (Session 0 console supervisor)";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceState {
    NotInstalled,
    Stopped,
    Running,
}

// ---------------------------------------------------------------------------
// Exact Win32 FFI types, constants, structs & bindings (x86_64-pc-windows-msvc)
// ---------------------------------------------------------------------------

#[allow(non_camel_case_types)]
type BOOL = i32;
#[allow(non_camel_case_types)]
type DWORD = u32;
#[allow(non_camel_case_types)]
type WORD = u16;
#[allow(non_camel_case_types)]
type LONG = i32;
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
type HWND = *mut c_void;
#[allow(non_camel_case_types)]
type HINSTANCE = *mut c_void;
#[allow(non_camel_case_types)]
type LPWSTR = *mut u16;
#[allow(non_camel_case_types)]
type LPCWSTR = *const u16;
#[allow(non_camel_case_types)]
type ULONG_PTR = usize;

type ServiceMainFn = Option<unsafe extern "system" fn(DWORD, *mut LPWSTR)>;
type HandlerExFn = Option<unsafe extern "system" fn(DWORD, DWORD, LPVOID, LPVOID) -> DWORD>;

const MAX_PATH: usize = 260;

// Service Control Manager access rights & flags
const SC_MANAGER_CONNECT: DWORD = 0x0001;
const SC_MANAGER_ALL_ACCESS: DWORD = 0x000F_003F;

const SERVICE_QUERY_STATUS: DWORD = 0x0004;
const SERVICE_STOP: DWORD = 0x0020;
const DELETE: DWORD = 0x0001_0000;
const SERVICE_ALL_ACCESS: DWORD = 0x000F_01FF;

const SERVICE_WIN32_OWN_PROCESS: DWORD = 0x0000_0010;
const SERVICE_AUTO_START: DWORD = 0x0000_0002;
const SERVICE_ERROR_NORMAL: DWORD = 0x0000_0001;

const SERVICE_CONFIG_DESCRIPTION: DWORD = 1;
const SERVICE_CONFIG_FAILURE_ACTIONS: DWORD = 2;
const SC_ACTION_RESTART: DWORD = 1;

// Service states
const SERVICE_STOPPED: DWORD = 0x0000_0001;
const SERVICE_START_PENDING: DWORD = 0x0000_0002;
const SERVICE_STOP_PENDING: DWORD = 0x0000_0003;
const SERVICE_RUNNING: DWORD = 0x0000_0004;

// Service controls & accepted masks
const SERVICE_CONTROL_STOP: DWORD = 0x0000_0001;
const SERVICE_CONTROL_INTERROGATE: DWORD = 0x0000_0004;
const SERVICE_CONTROL_SHUTDOWN: DWORD = 0x0000_0005;
const SERVICE_CONTROL_SESSIONCHANGE: DWORD = 0x0000_000E;

const SERVICE_ACCEPT_STOP: DWORD = 0x0000_0001;
const SERVICE_ACCEPT_SHUTDOWN: DWORD = 0x0000_0004;
const SERVICE_ACCEPT_SESSIONCHANGE: DWORD = 0x0000_0080;

// Win32 error codes
const NO_ERROR: DWORD = 0;
const ERROR_CALL_NOT_IMPLEMENTED: DWORD = 120;
const ERROR_SERVICE_ALREADY_RUNNING: DWORD = 1056;
const ERROR_SERVICE_DOES_NOT_EXIST: DWORD = 1060;
const ERROR_SERVICE_NOT_ACTIVE: DWORD = 1062;
const ERROR_SERVICE_MARKED_FOR_DELETE: DWORD = 1072;

// WTS constants
const WTS_CURRENT_SERVER_HANDLE: HANDLE = ptr::null_mut();
const WTS_DISCONNECTED: i32 = 4;
const WTS_USER_NAME: DWORD = 5;
const INVALID_SESSION_ID: DWORD = 0xFFFF_FFFF;

// Process / Token / Snapshot constants
const INVALID_HANDLE_VALUE: HANDLE = (-1isize) as HANDLE;
const TH32CS_SNAPPROCESS: DWORD = 0x0000_0002;
const PROCESS_QUERY_INFORMATION: DWORD = 0x0400;
const PROCESS_QUERY_LIMITED_INFORMATION: DWORD = 0x1000;

const TOKEN_ASSIGN_PRIMARY: DWORD = 0x0001;
const TOKEN_DUPLICATE: DWORD = 0x0002;
const TOKEN_QUERY: DWORD = 0x0008;
const MAXIMUM_ALLOWED: DWORD = 0x0200_0000;

const SECURITY_IMPERSONATION: DWORD = 2;
const TOKEN_PRIMARY: DWORD = 1;
const TOKEN_SESSION_ID: DWORD = 12;
const TOKEN_ELEVATION_CLASS: DWORD = 20;

const CREATE_NO_WINDOW: DWORD = 0x0800_0000;
const CREATE_UNICODE_ENVIRONMENT: DWORD = 0x0000_0400;
const STARTF_USESHOWWINDOW: DWORD = 0x0000_0001;
const SW_HIDE: WORD = 0;
const SW_HIDE_I32: i32 = 0;
const WAIT_OBJECT_0: DWORD = 0x0000_0000;

#[repr(C)]
#[allow(non_camel_case_types)]
struct SERVICE_TABLE_ENTRYW {
    lp_service_name: LPWSTR,
    lp_service_proc: ServiceMainFn,
}

#[repr(C)]
#[allow(non_camel_case_types, dead_code)]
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
#[allow(non_camel_case_types)]
struct SERVICE_DESCRIPTIONW {
    lp_description: LPWSTR,
}

#[repr(C)]
#[allow(non_camel_case_types)]
struct SC_ACTION {
    action_type: DWORD,
    delay: DWORD,
}

#[repr(C)]
#[allow(non_camel_case_types)]
struct SERVICE_FAILURE_ACTIONSW {
    dw_reset_period: DWORD,
    lp_reboot_msg: LPWSTR,
    lp_command: LPWSTR,
    c_actions: DWORD,
    lpsa_actions: *mut SC_ACTION,
}

#[repr(C)]
#[allow(non_camel_case_types, dead_code)]
struct WTS_SESSION_INFOW {
    session_id: DWORD,
    p_win_station_name: LPWSTR,
    state: i32,
}

#[repr(C)]
#[allow(non_camel_case_types, dead_code)]
struct PROCESSENTRY32W {
    dw_size: DWORD,
    cnt_usage: DWORD,
    th32_process_id: DWORD,
    th32_default_heap_id: ULONG_PTR,
    th32_module_id: DWORD,
    cnt_threads: DWORD,
    th32_parent_process_id: DWORD,
    pc_pri_class_base: LONG,
    dw_flags: DWORD,
    sz_exe_file: [u16; MAX_PATH],
}

#[repr(C)]
#[allow(non_camel_case_types, dead_code)]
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
#[allow(non_camel_case_types, dead_code)]
struct PROCESS_INFORMATION {
    h_process: HANDLE,
    h_thread: HANDLE,
    dw_process_id: DWORD,
    dw_thread_id: DWORD,
}

#[repr(C)]
#[allow(non_camel_case_types)]
struct TOKEN_ELEVATION {
    token_is_elevated: DWORD,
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
        lp_info: LPCVOID,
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
    fn QueryServiceStatus(
        h_service: SC_HANDLE,
        lp_service_status: *mut SERVICE_STATUS,
    ) -> BOOL;
    fn DeleteService(h_service: SC_HANDLE) -> BOOL;
    fn CloseServiceHandle(h_sc_object: SC_HANDLE) -> BOOL;

    fn StartServiceCtrlDispatcherW(lp_service_start_table: *const SERVICE_TABLE_ENTRYW) -> BOOL;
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
        pp_buffer: *mut LPWSTR,
        p_bytes_returned: *mut DWORD,
    ) -> BOOL;
    fn WTSFreeMemory(p_memory: LPVOID);
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetLastError() -> DWORD;
    fn GetCurrentProcess() -> HANDLE;
    fn OpenProcess(
        dw_desired_access: DWORD,
        b_inherit_handle: BOOL,
        dw_process_id: DWORD,
    ) -> HANDLE;
    fn CloseHandle(h_object: HANDLE) -> BOOL;
    fn TerminateProcess(h_process: HANDLE, u_exit_code: u32) -> BOOL;
    fn WaitForSingleObject(h_handle: HANDLE, dw_milliseconds: DWORD) -> DWORD;
    fn WTSGetActiveConsoleSessionId() -> DWORD;
    fn ProcessIdToSessionId(dw_process_id: DWORD, p_session_id: *mut DWORD) -> BOOL;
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

#[link(name = "userenv")]
unsafe extern "system" {
    fn CreateEnvironmentBlock(
        lp_environment: *mut LPVOID,
        h_token: HANDLE,
        b_inherit: BOOL,
    ) -> BOOL;
    fn DestroyEnvironmentBlock(lp_environment: LPVOID) -> BOOL;
}

// ---------------------------------------------------------------------------
// RAII handle & memory guards
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// Wide-string & path helpers
// ---------------------------------------------------------------------------

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn os_to_wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}

fn resolve_abs_path(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(p)
    } else {
        p.to_path_buf()
    }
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

fn format_win32_err(action: &str, code: DWORD) -> String {
    format!("{action} failed (Win32 error {code})")
}

// ---------------------------------------------------------------------------
// Privilege / UAC helpers
// ---------------------------------------------------------------------------

fn is_elevated() -> bool {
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
            "UAC elevation failed or was cancelled (ShellExecuteW code {code})"
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Public API: query_status, install_and_start, uninstall
// ---------------------------------------------------------------------------

/// Queries SCM (`OpenSCManagerW(_, _, SC_MANAGER_CONNECT)` + `OpenServiceW(_, _, SERVICE_QUERY_STATUS)`)
/// without requiring admin privileges.
pub fn query_status() -> ServiceState {
    unsafe {
        let scm = OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return ServiceState::NotInstalled;
        }
        let _scm_guard = ScHandleGuard(scm);

        let name_w = to_wide(SERVICE_NAME);
        let svc = OpenServiceW(scm, name_w.as_ptr(), SERVICE_QUERY_STATUS);
        if svc.is_null() {
            return ServiceState::NotInstalled;
        }
        let _svc_guard = ScHandleGuard(svc);

        let mut status: SERVICE_STATUS = zeroed();
        if QueryServiceStatus(svc, &mut status) == 0 {
            return ServiceState::Stopped;
        }
        if status.dw_current_state == SERVICE_RUNNING {
            ServiceState::Running
        } else {
            ServiceState::Stopped
        }
    }
}

fn stop_service_handle(svc: SC_HANDLE, timeout: Duration) {
    unsafe {
        let mut status: SERVICE_STATUS = zeroed();
        if QueryServiceStatus(svc, &mut status) != 0 && status.dw_current_state == SERVICE_STOPPED {
            return;
        }
        let ok = ControlService(svc, SERVICE_CONTROL_STOP, &mut status);
        if ok == 0 {
            let err = GetLastError();
            if err == ERROR_SERVICE_NOT_ACTIVE {
                return;
            }
            tracing::warn!("ControlService(STOP) returned error {err}");
        }
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if QueryServiceStatus(svc, &mut status) != 0
                && status.dw_current_state == SERVICE_STOPPED
            {
                return;
            }
            thread::sleep(Duration::from_millis(200));
        }
    }
}

fn configure_service_metadata(svc: SC_HANDLE) {
    unsafe {
        let mut desc_w = to_wide(SERVICE_DESCRIPTION);
        let desc = SERVICE_DESCRIPTIONW {
            lp_description: desc_w.as_mut_ptr(),
        };
        if ChangeServiceConfig2W(
            svc,
            SERVICE_CONFIG_DESCRIPTION,
            (&desc as *const SERVICE_DESCRIPTIONW).cast(),
        ) == 0
        {
            tracing::warn!(
                "ChangeServiceConfig2W(DESCRIPTION) failed: {}",
                GetLastError()
            );
        }

        let mut actions = [
            SC_ACTION {
                action_type: SC_ACTION_RESTART,
                delay: 3_000,
            },
            SC_ACTION {
                action_type: SC_ACTION_RESTART,
                delay: 5_000,
            },
            SC_ACTION {
                action_type: SC_ACTION_RESTART,
                delay: 10_000,
            },
        ];
        let failure_actions = SERVICE_FAILURE_ACTIONSW {
            dw_reset_period: 86_400,
            lp_reboot_msg: ptr::null_mut(),
            lp_command: ptr::null_mut(),
            c_actions: actions.len() as DWORD,
            lpsa_actions: actions.as_mut_ptr(),
        };
        if ChangeServiceConfig2W(
            svc,
            SERVICE_CONFIG_FAILURE_ACTIONS,
            (&failure_actions as *const SERVICE_FAILURE_ACTIONSW).cast(),
        ) == 0
        {
            tracing::warn!(
                "ChangeServiceConfig2W(FAILURE_ACTIONS) failed: {}",
                GetLastError()
            );
        }
    }
}

/// Installs (or updates binary path of) `PrismaDeskService` as `SERVICE_AUTO_START` (`LocalSystem`)
/// pointing to `"<current_exe>" --service --config "<cfg_path>"`, configures failure auto-restart,
/// and starts the service. If the current process is not elevated (`!is_elevated()`), launches
/// `"<current_exe>" --install-service --config "<cfg_path>"` via `ShellExecuteW("runas", ...)`
/// and waits up to 15s for `query_status() == ServiceState::Running`.
pub fn install_and_start(cfg_path: &Path) -> Result<(), String> {
    let cfg_abs = resolve_abs_path(cfg_path);
    let cfg_str = cfg_abs.to_string_lossy();

    if !is_elevated() {
        let params = format!("--install-service --config {}", quote_win_arg(&cfg_str));
        elevate_self(&params)?;

        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if query_status() == ServiceState::Running {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(250));
        }
        return Err(format!(
            "Timed out waiting for {SERVICE_NAME} to start after UAC elevation (state: {:?})",
            query_status()
        ));
    }

    let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
    let exe_str = exe.to_string_lossy();
    let bin_cmd = format!(
        "{} --service --config {}",
        quote_win_arg(&exe_str),
        quote_win_arg(&cfg_str)
    );

    let name_w = to_wide(SERVICE_NAME);
    let display_w = to_wide(SERVICE_DISPLAY_NAME);
    let bin_cmd_w = to_wide(&bin_cmd);
    let local_system_w = to_wide("LocalSystem");

    unsafe {
        let scm = OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_ALL_ACCESS);
        if scm.is_null() {
            return Err(format_win32_err("OpenSCManagerW", GetLastError()));
        }
        let _scm_guard = ScHandleGuard(scm);

        let existing = OpenServiceW(scm, name_w.as_ptr(), SERVICE_ALL_ACCESS);
        let svc = if !existing.is_null() {
            let svc_guard = ScHandleGuard(existing);
            // Stop existing instance so any updated binary/config path takes effect immediately.
            stop_service_handle(svc_guard.0, Duration::from_secs(8));

            let changed = ChangeServiceConfigW(
                svc_guard.0,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                bin_cmd_w.as_ptr(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null(),
                local_system_w.as_ptr(),
                ptr::null(),
                display_w.as_ptr(),
            );
            if changed == 0 {
                return Err(format_win32_err("ChangeServiceConfigW", GetLastError()));
            }
            svc_guard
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
                    SERVICE_AUTO_START,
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
                    thread::sleep(Duration::from_millis(300));
                    continue;
                }
                break;
            }
            if created.is_null() {
                return Err(format_win32_err("CreateServiceW", last_err));
            }
            ScHandleGuard(created)
        };

        configure_service_metadata(svc.0);

        if StartServiceW(svc.0, 0, ptr::null()) == 0 {
            let err = GetLastError();
            if err != ERROR_SERVICE_ALREADY_RUNNING {
                return Err(format_win32_err("StartServiceW", err));
            }
        }

        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            let mut status: SERVICE_STATUS = zeroed();
            if QueryServiceStatus(svc.0, &mut status) != 0
                && status.dw_current_state == SERVICE_RUNNING
            {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(200));
        }

        Err(format!(
            "Timed out waiting for {SERVICE_NAME} to enter SERVICE_RUNNING"
        ))
    }
}

/// Stops and deletes `PrismaDeskService` (elevating via `ShellExecuteW("runas", ...)` with
/// `--uninstall-service` if `!is_elevated()`).
pub fn uninstall() -> Result<(), String> {
    if !is_elevated() {
        elevate_self("--uninstall-service")?;

        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if query_status() == ServiceState::NotInstalled {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(250));
        }
        return Err(format!(
            "Timed out waiting for {SERVICE_NAME} to be removed after UAC elevation (state: {:?})",
            query_status()
        ));
    }

    unsafe {
        let scm = OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return Err(format_win32_err("OpenSCManagerW", GetLastError()));
        }
        let _scm_guard = ScHandleGuard(scm);

        let name_w = to_wide(SERVICE_NAME);
        let svc = OpenServiceW(
            scm,
            name_w.as_ptr(),
            SERVICE_STOP | SERVICE_QUERY_STATUS | DELETE,
        );
        if svc.is_null() {
            let err = GetLastError();
            if err == ERROR_SERVICE_DOES_NOT_EXIST {
                return Ok(());
            }
            return Err(format_win32_err("OpenServiceW", err));
        }
        let svc_guard = ScHandleGuard(svc);

        stop_service_handle(svc_guard.0, Duration::from_secs(10));

        if DeleteService(svc_guard.0) == 0 {
            let err = GetLastError();
            if err != ERROR_SERVICE_MARKED_FOR_DELETE {
                return Err(format_win32_err("DeleteService", err));
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Session-0 SCM Dispatcher & Active-Console Host Supervisor
// ---------------------------------------------------------------------------

static SERVICE_CFG_PATH: OnceLock<PathBuf> = OnceLock::new();
static STATUS_HANDLE: AtomicUsize = AtomicUsize::new(0);
static CURRENT_STATE: AtomicU32 = AtomicU32::new(SERVICE_STOPPED);
static CHECKPOINT: AtomicU32 = AtomicU32::new(0);
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
static SESSION_WAKE: AtomicBool = AtomicBool::new(false);

fn report_service_status(state: DWORD, win32_exit_code: DWORD, wait_hint: DWORD) {
    let raw = STATUS_HANDLE.load(Ordering::SeqCst);
    if raw == 0 {
        return;
    }
    CURRENT_STATE.store(state, Ordering::SeqCst);

    let controls_accepted = if state == SERVICE_RUNNING {
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
    } else {
        0
    };
    let check_point = if state == SERVICE_RUNNING || state == SERVICE_STOPPED {
        0
    } else {
        CHECKPOINT.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
    };

    let status = SERVICE_STATUS {
        dw_service_type: SERVICE_WIN32_OWN_PROCESS,
        dw_current_state: state,
        dw_controls_accepted: controls_accepted,
        dw_win32_exit_code: win32_exit_code,
        dw_service_specific_exit_code: 0,
        dw_check_point: check_point,
        dw_wait_hint: wait_hint,
    };

    unsafe {
        SetServiceStatus(raw as SERVICE_STATUS_HANDLE, &status);
    }
}

/// Entry point for `--service` (called by SCM in Session 0 as `NT AUTHORITY\SYSTEM`).
pub fn run_service_dispatcher(cfg_path: &Path) -> Result<(), String> {
    let _ = SERVICE_CFG_PATH.set(resolve_abs_path(cfg_path));
    STOP_REQUESTED.store(false, Ordering::SeqCst);
    SESSION_WAKE.store(false, Ordering::SeqCst);
    CHECKPOINT.store(0, Ordering::SeqCst);

    let mut name_w = to_wide(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lp_service_name: name_w.as_mut_ptr(),
            lp_service_proc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lp_service_name: ptr::null_mut(),
            lp_service_proc: None,
        },
    ];

    let ok = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
    if ok == 0 {
        return Err(format_win32_err(
            "StartServiceCtrlDispatcherW",
            unsafe { GetLastError() },
        ));
    }
    Ok(())
}

unsafe extern "system" fn service_ctrl_handler(
    control: DWORD,
    event_type: DWORD,
    _event_data: LPVOID,
    _context: LPVOID,
) -> DWORD {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            tracing::info!("Service received stop/shutdown control ({control})");
            STOP_REQUESTED.store(true, Ordering::SeqCst);
            report_service_status(SERVICE_STOP_PENDING, NO_ERROR, 5_000);
            NO_ERROR
        }
        SERVICE_CONTROL_INTERROGATE => {
            let state = CURRENT_STATE.load(Ordering::SeqCst);
            report_service_status(state, NO_ERROR, 0);
            NO_ERROR
        }
        SERVICE_CONTROL_SESSIONCHANGE => {
            tracing::debug!("Service received WTS session change event ({event_type})");
            SESSION_WAKE.store(true, Ordering::Release);
            NO_ERROR
        }
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}

unsafe extern "system" fn service_main(_argc: DWORD, _argv: *mut LPWSTR) {
    let name_w = to_wide(SERVICE_NAME);
    let status_handle = RegisterServiceCtrlHandlerExW(
        name_w.as_ptr(),
        Some(service_ctrl_handler),
        ptr::null_mut(),
    );
    if status_handle.is_null() {
        tracing::error!(
            "RegisterServiceCtrlHandlerExW failed: {}",
            GetLastError()
        );
        return;
    }
    STATUS_HANDLE.store(status_handle as usize, Ordering::SeqCst);
    report_service_status(SERVICE_START_PENDING, NO_ERROR, 5_000);

    let cfg_path = SERVICE_CFG_PATH
        .get()
        .cloned()
        .unwrap_or_else(|| PathBuf::from("prismadesk.json"));

    report_service_status(SERVICE_RUNNING, NO_ERROR, 0);
    tracing::info!(
        "PrismaDeskService running in Session 0 (config: {})",
        cfg_path.display()
    );

    let res = std::panic::catch_unwind(|| {
        supervisor_loop(&cfg_path);
    });
    if res.is_err() {
        tracing::error!("PrismaDeskService supervisor loop panicked");
    }

    report_service_status(SERVICE_STOP_PENDING, NO_ERROR, 3_000);
    report_service_status(SERVICE_STOPPED, NO_ERROR, 0);
}

// ---------------------------------------------------------------------------
// Supervisor loop: disconnected session healing & active console child host
// ---------------------------------------------------------------------------

struct ActiveChild {
    process: HandleGuard,
    pid: u32,
    session_id: u32,
}

impl ActiveChild {
    fn has_exited(&self) -> bool {
        unsafe { WaitForSingleObject(self.process.0, 0) == WAIT_OBJECT_0 }
    }

    fn terminate(self) {
        tracing::info!(
            "Terminating --console-host child pid={} (session {})",
            self.pid,
            self.session_id
        );
        unsafe {
            TerminateProcess(self.process.0, 0);
            WaitForSingleObject(self.process.0, 3_000);
        }
        // `self.process` closes via `HandleGuard::drop`.
    }
}

fn sleep_interruptible(total: Duration) {
    let deadline = Instant::now() + total;
    while Instant::now() < deadline {
        if STOP_REQUESTED.load(Ordering::SeqCst) || SESSION_WAKE.swap(false, Ordering::AcqRel) {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        thread::sleep(remaining.min(Duration::from_millis(100)));
    }
}

fn supervisor_loop(cfg_path: &Path) {
    let mut active_child: Option<ActiveChild> = None;
    let mut last_tscon_attempt: Option<Instant> = None;
    let mut last_spawn_attempt: Option<Instant> = None;

    while !STOP_REQUESTED.load(Ordering::SeqCst) {
        // 1. Heal any WTSDisconnected user session back to the physical GPU console.
        heal_disconnected_session_to_console(&mut last_tscon_attempt);

        if STOP_REQUESTED.load(Ordering::SeqCst) {
            break;
        }

        // 2. Supervise `--console-host` inside the active physical console session.
        let console_sid = unsafe { WTSGetActiveConsoleSessionId() };

        if let Some(child) = active_child.as_ref() {
            if child.has_exited() {
                tracing::warn!(
                    "--console-host child pid={} (session {}) exited; will respawn",
                    child.pid,
                    child.session_id
                );
                active_child = None;
            } else if child.session_id != console_sid {
                tracing::info!(
                    "Active console session changed {} -> {}; restarting --console-host",
                    child.session_id,
                    console_sid
                );
                if let Some(old) = active_child.take() {
                    old.terminate();
                }
                // Clear spawn throttle so session switch is immediate.
                last_spawn_attempt = None;
            }
        }

        if active_child.is_none() && console_sid != INVALID_SESSION_ID {
            let ready = last_spawn_attempt
                .map_or(true, |t| t.elapsed() >= Duration::from_millis(1_500));
            if ready {
                last_spawn_attempt = Some(Instant::now());
                match spawn_console_host_in_session(console_sid, cfg_path) {
                    Ok(child) => {
                        tracing::info!(
                            "Spawned --console-host pid={} in console session {}",
                            child.pid,
                            child.session_id
                        );
                        active_child = Some(child);
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Failed to spawn --console-host in session {console_sid}: {e}"
                        );
                    }
                }
            }
        }

        sleep_interruptible(Duration::from_secs(1));
    }

    if let Some(child) = active_child.take() {
        child.terminate();
    }
}

fn session_username(session_id: u32) -> Option<String> {
    unsafe {
        let mut buf: LPWSTR = ptr::null_mut();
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
        let _guard = WtsMemGuard(buf.cast());

        let max_u16 = (bytes as usize) / 2;
        if max_u16 == 0 {
            return None;
        }
        let slice = std::slice::from_raw_parts(buf, max_u16);
        let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        if len == 0 {
            return None;
        }
        let name = OsString::from_wide(&slice[..len])
            .to_string_lossy()
            .trim()
            .to_string();
        if name.is_empty() { None } else { Some(name) }
    }
}

/// If the active physical console has no logged-in user attached (e.g., an empty pre-login
/// session left behind after RDP disconnect) and another non-zero WTS session with an active
/// user is in `WTSDisconnected` state, reattach that user's session to the physical console
/// via `tscon.exe <sid> /dest:console`.
fn heal_disconnected_session_to_console(last_attempt: &mut Option<Instant>) {
    if last_attempt.map_or(false, |t| t.elapsed() < Duration::from_secs(10)) {
        return;
    }

    let console_sid = unsafe { WTSGetActiveConsoleSessionId() };
    if console_sid == INVALID_SESSION_ID {
        return;
    }
    if session_username(console_sid).is_some() {
        return;
    }

    let target: Option<(u32, String)> = unsafe {
        let mut info_ptr: *mut WTS_SESSION_INFOW = ptr::null_mut();
        let mut count: DWORD = 0;
        let ok = WTSEnumerateSessionsW(
            WTS_CURRENT_SERVER_HANDLE,
            0,
            1,
            &mut info_ptr,
            &mut count,
        );
        if ok == 0 || info_ptr.is_null() {
            return;
        }
        let _guard = WtsMemGuard(info_ptr.cast());

        let sessions = std::slice::from_raw_parts(info_ptr, count as usize);
        let mut found = None;
        for s in sessions {
            if s.session_id == 0 || s.session_id == console_sid {
                continue;
            }
            if s.state == WTS_DISCONNECTED {
                if let Some(user) = session_username(s.session_id) {
                    found = Some((s.session_id, user));
                    break;
                }
            }
        }
        found
    };

    let Some((target_sid, username)) = target else {
        return;
    };

    *last_attempt = Some(Instant::now());
    tracing::info!(
        "Physical console session {console_sid} has no user; reattaching disconnected session \
         {target_sid} (user '{username}') to console via tscon.exe"
    );

    let tscon_path = r"C:\Windows\System32\tscon.exe";
    match Command::new(tscon_path)
        .arg(target_sid.to_string())
        .arg("/dest:console")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            tracing::info!(
                "tscon.exe {target_sid} /dest:console exited with status={} stdout='{}' stderr='{}'",
                output.status,
                stdout,
                stderr
            );
        }
        Err(e) => {
            tracing::warn!("Failed to execute {tscon_path}: {e}");
        }
    }

    // Give Windows a brief moment to complete the console handoff so
    // WTSGetActiveConsoleSessionId() reflects `target_sid`.
    let wait_deadline = Instant::now() + Duration::from_millis(800);
    while Instant::now() < wait_deadline && !STOP_REQUESTED.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(100));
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
            if exe_name.to_string_lossy().eq_ignore_ascii_case("winlogon.exe") {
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

fn spawn_console_host_in_session(
    console_sid: u32,
    cfg_path: &Path,
) -> Result<ActiveChild, String> {
    let winlogon_pid = find_winlogon_pid(console_sid)
        .ok_or_else(|| format!("winlogon.exe not found in session {console_sid}"))?;

    let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
    let exe_str = exe.to_string_lossy();
    let cfg_str = cfg_path.to_string_lossy();
    let cmd_line = format!(
        "{} --console-host --config {}",
        quote_win_arg(&exe_str),
        quote_win_arg(&cfg_str)
    );
    let mut cmd_line_w = to_wide(&cmd_line);
    let mut desktop_w = to_wide(r"winsta0\default");
    let work_dir_w = exe.parent().map(|p| os_to_wide(p.as_os_str()));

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
            return Err(format_win32_err(
                &format!("OpenProcess(winlogon pid={winlogon_pid})"),
                GetLastError(),
            ));
        }
        let _proc_guard = HandleGuard(winlogon_proc);

        let mut raw_token: HANDLE = ptr::null_mut();
        if OpenProcessToken(
            winlogon_proc,
            TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY,
            &mut raw_token,
        ) == 0
            && OpenProcessToken(winlogon_proc, TOKEN_DUPLICATE | TOKEN_QUERY, &mut raw_token) == 0
        {
            return Err(format_win32_err(
                "OpenProcessToken(winlogon)",
                GetLastError(),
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
            return Err(format_win32_err("DuplicateTokenEx", GetLastError()));
        }
        let _dup_guard = HandleGuard(dup_token);

        if SetTokenInformation(
            dup_token,
            TOKEN_SESSION_ID,
            (&console_sid as *const DWORD).cast(),
            size_of::<DWORD>() as DWORD,
        ) == 0
        {
            return Err(format_win32_err(
                "SetTokenInformation(TokenSessionId)",
                GetLastError(),
            ));
        }

        let mut env_block: LPVOID = ptr::null_mut();
        if CreateEnvironmentBlock(&mut env_block, dup_token, 0) == 0 {
            tracing::warn!(
                "CreateEnvironmentBlock failed ({}); falling back to default environment",
                GetLastError()
            );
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
        let work_dir_ptr = work_dir_w
            .as_ref()
            .map_or(ptr::null(), |v| v.as_ptr());

        let ok = CreateProcessAsUserW(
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
        );
        if ok == 0 {
            return Err(format_win32_err("CreateProcessAsUserW", GetLastError()));
        }

        // Thread handle is not needed once process is created.
        let _thread_guard = HandleGuard(pi.h_thread);

        Ok(ActiveChild {
            process: HandleGuard(pi.h_process),
            pid: pi.dw_process_id,
            session_id: console_sid,
        })
    }
}
