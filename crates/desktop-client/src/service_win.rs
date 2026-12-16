//! Windows Session-0 `LocalSystem` service (`PrismaDeskService`) and active-console host
//! supervisor.
//!
//! The module is compiled on Windows only (`mod service_win` is gated by `#[cfg(windows)]`
//! in `main.rs`) and backs the `--install-service`, `--uninstall-service`, `--service` and
//! `--console-host` desktop-client flows. The service is registered under `SERVICE_NAME`
//! (`PrismaDeskService`) and is separate from the `PrismaDeskHost` service that
//! `scripts/install-windows-host.ps1 -RegisterService` creates.
//!
//! Public entry points:
//! - `query_status` reports `ServiceState` for the desktop UI.
//! - `install_and_start` and `uninstall` create/update/start or stop/delete the service,
//!   elevating through `ShellExecuteW("runas", ...)` when the caller is not elevated.
//! - `run_service_dispatcher` is the `--service` entry point that hands control to the
//!   Service Control Manager (SCM) through `StartServiceCtrlDispatcherW`.
//!
//! The service runs in Session 0 as `NT AUTHORITY\SYSTEM` and its supervisor loop automatically:
//! 1. Reattaches a `WTSDisconnected` user session to the physical GPU console via
//!    `tscon.exe <sid> /dest:console` when the physical console has no user attached.
//! 2. Spawns and supervises `<exe> --console-host --config "<cfg>"` inside the active
//!    physical console session (`WTSGetActiveConsoleSessionId()`) using `winlogon.exe`'s
//!    duplicated `SYSTEM` primary token so DXGI Desktop Duplication and input injection
//!    work across normal desktops, Lock/Login Screen (`WinSta0\Winlogon`), and UAC prompts.
//!
//! All Win32 APIs are declared in the `unsafe extern "system"` blocks below. Handles and
//! WTS/environment allocations are wrapped in RAII guards so early error returns release them.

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

/// SCM name of the desktop client's unattended service, used to install, query and delete it.
///
/// Distinct from the `PrismaDeskHost` service that `scripts/install-windows-host.ps1
/// -RegisterService` creates.
pub const SERVICE_NAME: &str = "PrismaDeskService";
/// Display name written to the SCM when the service is created or updated.
const SERVICE_DISPLAY_NAME: &str = "PrismaDesk Remote Desktop Service";
/// Service description written through `ChangeServiceConfig2W(SERVICE_CONFIG_DESCRIPTION)`.
const SERVICE_DESCRIPTION: &str =
    "PrismaDesk unattended remote desktop host service (Session 0 console supervisor)";

/// Installation and run state of [`SERVICE_NAME`] as observed through the SCM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceState {
    /// The service is not registered, or the SCM or service handle could not be opened.
    NotInstalled,
    /// The service exists but is not in the `SERVICE_RUNNING` state (or status could not be
    /// queried).
    Stopped,
    /// The service exists and reports `SERVICE_RUNNING`.
    Running,
}

// ---------------------------------------------------------------------------
// Exact Win32 FFI types, constants, structs & bindings (x86_64-pc-windows-msvc)
// ---------------------------------------------------------------------------

/// Win32 `BOOL` (`i32`); zero means failure.
#[allow(non_camel_case_types)]
type BOOL = i32;
/// Win32 `DWORD` (`u32`).
#[allow(non_camel_case_types)]
type DWORD = u32;
/// Win32 `WORD` (`u16`).
#[allow(non_camel_case_types)]
type WORD = u16;
/// Win32 `LONG` (`i32`).
#[allow(non_camel_case_types)]
type LONG = i32;
/// Win32 `LPVOID` (`*mut c_void`).
#[allow(non_camel_case_types)]
type LPVOID = *mut c_void;
/// Win32 `LPCVOID` (`*const c_void`).
#[allow(non_camel_case_types)]
type LPCVOID = *const c_void;
/// Win32 `HANDLE` (`*mut c_void`).
#[allow(non_camel_case_types)]
type HANDLE = *mut c_void;
/// Win32 SCM/service `SC_HANDLE` (`*mut c_void`).
#[allow(non_camel_case_types)]
type SC_HANDLE = *mut c_void;
/// Win32 `SERVICE_STATUS_HANDLE` (`*mut c_void`); stored as `usize` in `STATUS_HANDLE`.
#[allow(non_camel_case_types)]
type SERVICE_STATUS_HANDLE = *mut c_void;
/// Win32 `HWND` (`*mut c_void`).
#[allow(non_camel_case_types)]
type HWND = *mut c_void;
/// Win32 `HINSTANCE` (`*mut c_void`).
#[allow(non_camel_case_types)]
type HINSTANCE = *mut c_void;
/// Win32 `LPWSTR` (`*mut u16`), a NUL-terminated UTF-16 string pointer.
#[allow(non_camel_case_types)]
type LPWSTR = *mut u16;
/// Win32 `LPCWSTR` (`*const u16`), a NUL-terminated UTF-16 string pointer.
#[allow(non_camel_case_types)]
type LPCWSTR = *const u16;
/// Win32 `ULONG_PTR` (`usize`).
#[allow(non_camel_case_types)]
type ULONG_PTR = usize;

/// Signature of a `ServiceMain` callback in a `SERVICE_TABLE_ENTRYW`; `service_main` matches it.
type ServiceMainFn = Option<unsafe extern "system" fn(DWORD, *mut LPWSTR)>;
/// Signature of a control handler registered through `RegisterServiceCtrlHandlerExW`;
/// `service_ctrl_handler` matches it.
type HandlerExFn = Option<unsafe extern "system" fn(DWORD, DWORD, LPVOID, LPVOID) -> DWORD>;

/// Win32 `MAX_PATH` (260 UTF-16 code units), the capacity of `PROCESSENTRY32W::sz_exe_file`.
const MAX_PATH: usize = 260;

// Service Control Manager access rights & flags
/// SCM access right required to connect to the SCM with `OpenSCManagerW`.
const SC_MANAGER_CONNECT: DWORD = 0x0001;
/// Full SCM access mask used when installing or updating the service.
const SC_MANAGER_ALL_ACCESS: DWORD = 0x000F_003F;

/// Service access right required to read the service status with `QueryServiceStatus`.
const SERVICE_QUERY_STATUS: DWORD = 0x0004;
/// Service access right required to send `SERVICE_CONTROL_STOP` with `ControlService`.
const SERVICE_STOP: DWORD = 0x0020;
/// Service access right required to delete the service with `DeleteService`.
const DELETE: DWORD = 0x0001_0000;
/// Full service access mask requested when opening or creating the service during install.
const SERVICE_ALL_ACCESS: DWORD = 0x000F_01FF;

/// Service type: runs in its own process rather than sharing a service host.
const SERVICE_WIN32_OWN_PROCESS: DWORD = 0x0000_0010;
/// Start type: started automatically by the SCM at boot.
const SERVICE_AUTO_START: DWORD = 0x0000_0002;
/// Error control: log the error and continue system startup if the service fails to start.
const SERVICE_ERROR_NORMAL: DWORD = 0x0000_0001;

/// `ChangeServiceConfig2W` info level selecting a `SERVICE_DESCRIPTIONW`.
const SERVICE_CONFIG_DESCRIPTION: DWORD = 1;
/// `ChangeServiceConfig2W` info level selecting `SERVICE_FAILURE_ACTIONSW`.
const SERVICE_CONFIG_FAILURE_ACTIONS: DWORD = 2;
/// Failure action type: restart the service after the configured delay.
const SC_ACTION_RESTART: DWORD = 1;

// Service states
/// Service state reported by the SCM: stopped.
const SERVICE_STOPPED: DWORD = 0x0000_0001;
/// Service state reported by the SCM: start pending.
const SERVICE_START_PENDING: DWORD = 0x0000_0002;
/// Service state reported by the SCM: stop pending.
const SERVICE_STOP_PENDING: DWORD = 0x0000_0003;
/// Service state reported by the SCM: running.
const SERVICE_RUNNING: DWORD = 0x0000_0004;

// Service controls & accepted masks
/// Control code delivered when the SCM or a user requests a service stop.
const SERVICE_CONTROL_STOP: DWORD = 0x0000_0001;
/// Control code asking the service to report its current status.
const SERVICE_CONTROL_INTERROGATE: DWORD = 0x0000_0004;
/// Control code delivered when the system is shutting down.
const SERVICE_CONTROL_SHUTDOWN: DWORD = 0x0000_0005;
/// Control code delivered for WTS session-change notifications; `event_type` carries the WTS event.
const SERVICE_CONTROL_SESSIONCHANGE: DWORD = 0x0000_000E;

/// Accepted-controls bit advertising support for `SERVICE_CONTROL_STOP`.
const SERVICE_ACCEPT_STOP: DWORD = 0x0000_0001;
/// Accepted-controls bit advertising support for `SERVICE_CONTROL_SHUTDOWN`.
const SERVICE_ACCEPT_SHUTDOWN: DWORD = 0x0000_0004;
/// Accepted-controls bit advertising support for `SERVICE_CONTROL_SESSIONCHANGE`.
const SERVICE_ACCEPT_SESSIONCHANGE: DWORD = 0x0000_0080;

// Win32 error codes
/// Win32 success code (0).
const NO_ERROR: DWORD = 0;
/// Win32 error returned when the requested control code is not handled.
const ERROR_CALL_NOT_IMPLEMENTED: DWORD = 120;
/// `StartServiceW` error treated as success because the service is already running.
const ERROR_SERVICE_ALREADY_RUNNING: DWORD = 1056;
/// `OpenServiceW` error treated as success by `uninstall` (service not installed).
const ERROR_SERVICE_DOES_NOT_EXIST: DWORD = 1060;
/// `ControlService(STOP)` error treated as success because the service is already stopped.
const ERROR_SERVICE_NOT_ACTIVE: DWORD = 1062;
/// Service deletion is still pending; `CreateServiceW` retries while this error is returned and
/// `DeleteService` treats it as success.
const ERROR_SERVICE_MARKED_FOR_DELETE: DWORD = 1072;

// WTS constants
/// WTS API handle value selecting the local server (`null_mut`).
const WTS_CURRENT_SERVER_HANDLE: HANDLE = ptr::null_mut();
/// WTS connect state value for a disconnected session.
const WTS_DISCONNECTED: i32 = 4;
/// `WTS_INFO_CLASS` value selecting the user name in `WTSQuerySessionInformationW`.
const WTS_USER_NAME: DWORD = 5;
/// Sentinel returned by `WTSGetActiveConsoleSessionId` when no session is attached to the console.
const INVALID_SESSION_ID: DWORD = 0xFFFF_FFFF;

// Process / Token / Snapshot constants
/// Win32 `INVALID_HANDLE_VALUE` (`-1`), returned by failed snapshot APIs.
const INVALID_HANDLE_VALUE: HANDLE = (-1isize) as HANDLE;
/// `CreateToolhelp32Snapshot` flag selecting all processes.
const TH32CS_SNAPPROCESS: DWORD = 0x0000_0002;
/// Process access right; tried first (together with the limited right) when opening `winlogon.exe`.
const PROCESS_QUERY_INFORMATION: DWORD = 0x0400;
/// Process access right; fallback (and part of the first attempt) when opening `winlogon.exe`.
const PROCESS_QUERY_LIMITED_INFORMATION: DWORD = 0x1000;

/// Token access right requested when opening the `winlogon.exe` token for primary-token
/// duplication.
const TOKEN_ASSIGN_PRIMARY: DWORD = 0x0001;
/// Token access right required by `DuplicateTokenEx`.
const TOKEN_DUPLICATE: DWORD = 0x0002;
/// Token access right required to query token information.
const TOKEN_QUERY: DWORD = 0x0008;
/// Access mask requesting all access the caller is allowed when duplicating the token.
const MAXIMUM_ALLOWED: DWORD = 0x0200_0000;

/// `SECURITY_IMPERSONATION_LEVEL` value passed to `DuplicateTokenEx`.
const SECURITY_IMPERSONATION: DWORD = 2;
/// `TOKEN_TYPE` value selecting a primary token in `DuplicateTokenEx`.
const TOKEN_PRIMARY: DWORD = 1;
/// `TOKEN_INFORMATION_CLASS` value used with `SetTokenInformation` to move the token into the
/// console session.
const TOKEN_SESSION_ID: DWORD = 12;
/// `TOKEN_INFORMATION_CLASS` value (`TokenElevation`) used by `is_elevated`.
const TOKEN_ELEVATION_CLASS: DWORD = 20;

/// Process creation flag: do not create a console window.
const CREATE_NO_WINDOW: DWORD = 0x0800_0000;
/// Process creation flag: the environment block is UTF-16
/// (only set when `CreateEnvironmentBlock` succeeded).
const CREATE_UNICODE_ENVIRONMENT: DWORD = 0x0000_0400;
/// `STARTUPINFOW::dw_flags` bit enabling `w_show_window`.
const STARTF_USESHOWWINDOW: DWORD = 0x0000_0001;
/// Show-window value hiding the window (`WORD` form for `STARTUPINFOW`).
const SW_HIDE: WORD = 0;
/// Show-window value hiding the window (`i32` form for `ShellExecuteW`).
const SW_HIDE_I32: i32 = 0;
/// `WaitForSingleObject` return value when the object is signaled.
const WAIT_OBJECT_0: DWORD = 0x0000_0000;

/// Win32 `SERVICE_TABLE_ENTRYW` entry linking a service name to its `ServiceMain` callback;
/// the dispatch table is terminated by an entry with a null name and null callback.
#[repr(C)]
#[allow(non_camel_case_types)]
struct SERVICE_TABLE_ENTRYW {
    /// NUL-terminated UTF-16 service name; must stay alive for the dispatcher call.
    lp_service_name: LPWSTR,
    /// Service entry point invoked by the SCM.
    lp_service_proc: ServiceMainFn,
}

/// Win32 `SERVICE_STATUS` reported to the SCM through `SetServiceStatus`.
#[repr(C)]
#[allow(non_camel_case_types, dead_code)]
struct SERVICE_STATUS {
    /// Service type; always `SERVICE_WIN32_OWN_PROCESS`.
    dw_service_type: DWORD,
    /// Current state constant (`SERVICE_START_PENDING`, `SERVICE_RUNNING`, ...).
    dw_current_state: DWORD,
    /// Mask of controls accepted while in this state; non-zero only for `SERVICE_RUNNING`.
    dw_controls_accepted: DWORD,
    /// Win32 exit code reported with the status (`NO_ERROR` in all calls here).
    dw_win32_exit_code: DWORD,
    /// Service-defined exit code; always 0 here.
    dw_service_specific_exit_code: DWORD,
    /// Checkpoint incremented for pending states and reset to 0 in stable states.
    dw_check_point: DWORD,
    /// Estimated milliseconds until the next status report (wait hint).
    dw_wait_hint: DWORD,
}

/// Win32 `SERVICE_DESCRIPTIONW` passed to `ChangeServiceConfig2W(SERVICE_CONFIG_DESCRIPTION)`.
#[repr(C)]
#[allow(non_camel_case_types)]
struct SERVICE_DESCRIPTIONW {
    /// Pointer to the NUL-terminated UTF-16 description; must remain valid for the call.
    lp_description: LPWSTR,
}

/// Win32 `SC_ACTION` failure-recovery entry: an action type and its delay.
#[repr(C)]
#[allow(non_camel_case_types)]
struct SC_ACTION {
    /// Action performed on failure (`SC_ACTION_RESTART`).
    action_type: DWORD,
    /// Delay before performing the action, in milliseconds.
    delay: DWORD,
}

/// Win32 `SERVICE_FAILURE_ACTIONSW` describing automatic service recovery.
#[repr(C)]
#[allow(non_camel_case_types)]
struct SERVICE_FAILURE_ACTIONSW {
    /// Seconds after which the SCM resets the failure count (86 400 = 24 hours).
    dw_reset_period: DWORD,
    /// Optional reboot message; null here.
    lp_reboot_msg: LPWSTR,
    /// Optional failure command; null here.
    lp_command: LPWSTR,
    /// Number of entries in `lpsa_actions`.
    c_actions: DWORD,
    /// Pointer to the `SC_ACTION` array; must stay alive for the caller's call.
    lpsa_actions: *mut SC_ACTION,
}

/// Win32 `WTS_SESSION_INFOW` entry returned by `WTSEnumerateSessionsW`.
#[repr(C)]
#[allow(non_camel_case_types, dead_code)]
struct WTS_SESSION_INFOW {
    /// WTS session identifier.
    session_id: DWORD,
    /// Window station name; not read here and owned by the WTS allocation.
    p_win_station_name: LPWSTR,
    /// Session state (`WTS_DISCONNECTED` etc.).
    state: i32,
}

/// Win32 `PROCESSENTRY32W` entry filled by `Process32FirstW`/`Process32NextW`.
#[repr(C)]
#[allow(non_camel_case_types, dead_code)]
struct PROCESSENTRY32W {
    /// Structure size in bytes; must be set before `Process32FirstW`.
    dw_size: DWORD,
    /// Usage count; unused here.
    cnt_usage: DWORD,
    /// Process identifier.
    th32_process_id: DWORD,
    /// Default heap identifier; unused here.
    th32_default_heap_id: ULONG_PTR,
    /// Module identifier; unused here.
    th32_module_id: DWORD,
    /// Number of threads; unused here.
    cnt_threads: DWORD,
    /// Parent process identifier; unused here.
    th32_parent_process_id: DWORD,
    /// Priority class base; unused here.
    pc_pri_class_base: LONG,
    /// Flags; unused here.
    dw_flags: DWORD,
    /// NUL-terminated executable file name (capacity `MAX_PATH`).
    sz_exe_file: [u16; MAX_PATH],
}

/// Win32 `STARTUPINFOW` passed to `CreateProcessAsUserW`.
#[repr(C)]
#[allow(non_camel_case_types, dead_code)]
struct STARTUPINFOW {
    /// Structure size in bytes; must be set before the call.
    cb: DWORD,
    /// Reserved; must be null.
    lp_reserved: LPWSTR,
    /// Name of the desktop the process runs on (`winsta0\default` here).
    lp_desktop: LPWSTR,
    /// Title for console processes; unused here.
    lp_title: LPWSTR,
    /// Window x position; unused here.
    dw_x: DWORD,
    /// Window y position; unused here.
    dw_y: DWORD,
    /// Window width; unused here.
    dw_x_size: DWORD,
    /// Window height; unused here.
    dw_y_size: DWORD,
    /// Console screen buffer width in characters; unused here.
    dw_x_count_chars: DWORD,
    /// Console screen buffer height in characters; unused here.
    dw_y_count_chars: DWORD,
    /// Console fill attribute; unused here.
    dw_fill_attribute: DWORD,
    /// Flags controlling which `STARTUPINFOW` fields are used (`STARTF_USESHOWWINDOW`).
    dw_flags: DWORD,
    /// Show-window value used with `STARTF_USESHOWWINDOW` (`SW_HIDE`).
    w_show_window: WORD,
    /// Reserved (must be zero).
    cb_reserved2: WORD,
    /// Reserved (must be null).
    lp_reserved2: *mut u8,
    /// Standard input handle; zeroed and not inherited.
    h_std_input: HANDLE,
    /// Standard output handle; zeroed and not inherited.
    h_std_output: HANDLE,
    /// Standard error handle; zeroed and not inherited.
    h_std_error: HANDLE,
}

/// Win32 `PROCESS_INFORMATION` filled by `CreateProcessAsUserW`.
#[repr(C)]
#[allow(non_camel_case_types, dead_code)]
struct PROCESS_INFORMATION {
    /// Handle to the new process; owned by `ActiveChild` after creation.
    h_process: HANDLE,
    /// Handle to the primary thread; closed immediately after creation.
    h_thread: HANDLE,
    /// Process id of the new process.
    dw_process_id: DWORD,
    /// Thread id of the new process's primary thread.
    dw_thread_id: DWORD,
}

/// Win32 `TOKEN_ELEVATION` returned by `GetTokenInformation(TokenElevation)`.
#[repr(C)]
#[allow(non_camel_case_types)]
struct TOKEN_ELEVATION {
    /// Non-zero when the token is elevated (UAC).
    token_is_elevated: DWORD,
}

// SAFETY: these signatures mirror the Win32 advapi32 exports; callers pass live handles,
// pointers to stack out-parameters and NUL-terminated UTF-16 strings for the duration of a call.
#[link(name = "advapi32")]
unsafe extern "system" {
    /// Opens a connection to the local SCM
    /// (`lp_machine_name` and `lp_database_name` are passed null); returns null on failure.
    fn OpenSCManagerW(
        lp_machine_name: LPCWSTR,
        lp_database_name: LPCWSTR,
        dw_desired_access: DWORD,
    ) -> SC_HANDLE;
    /// Opens an existing service by name with the requested access rights; returns null on failure.
    fn OpenServiceW(
        h_sc_manager: SC_HANDLE,
        lp_service_name: LPCWSTR,
        dw_desired_access: DWORD,
    ) -> SC_HANDLE;
    /// Creates a service with the given binary path and configuration; returns null on failure.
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
    /// Updates an existing service's configuration, including binary path, start type, account and
    /// display name.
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
    /// Writes extended service configuration selected by `dw_info_level` from the structure pointed
    /// to by `lp_info`.
    fn ChangeServiceConfig2W(
        h_service: SC_HANDLE,
        dw_info_level: DWORD,
        lp_info: LPCVOID,
    ) -> BOOL;
    /// Asks the SCM to start the service; `lp_service_arg_vectors` is passed null
    /// (no service arguments).
    fn StartServiceW(
        h_service: SC_HANDLE,
        dw_num_service_args: DWORD,
        lp_service_arg_vectors: *const LPCWSTR,
    ) -> BOOL;
    /// Sends a control code to the service and writes its status into `lp_service_status`.
    fn ControlService(
        h_service: SC_HANDLE,
        dw_control: DWORD,
        lp_service_status: *mut SERVICE_STATUS,
    ) -> BOOL;
    /// Reads the current status of the service into `lp_service_status`.
    fn QueryServiceStatus(
        h_service: SC_HANDLE,
        lp_service_status: *mut SERVICE_STATUS,
    ) -> BOOL;
    /// Marks the service for deletion; it is removed once its last handle is closed.
    fn DeleteService(h_service: SC_HANDLE) -> BOOL;
    /// Closes an SCM or service handle.
    fn CloseServiceHandle(h_sc_object: SC_HANDLE) -> BOOL;

    /// Connects the calling thread of a service process to the SCM and invokes the dispatch table's
    /// `ServiceMain`; blocks until the service stops.
    fn StartServiceCtrlDispatcherW(lp_service_start_table: *const SERVICE_TABLE_ENTRYW) -> BOOL;
    /// Registers the extended control handler for the service and returns its status handle, or
    /// null on failure.
    fn RegisterServiceCtrlHandlerExW(
        lp_service_name: LPCWSTR,
        lp_handler_proc: HandlerExFn,
        lp_context: LPVOID,
    ) -> SERVICE_STATUS_HANDLE;
    /// Reports the service status to the SCM using the handle returned by
    /// `RegisterServiceCtrlHandlerExW`.
    fn SetServiceStatus(
        h_service_status: SERVICE_STATUS_HANDLE,
        lp_service_status: *const SERVICE_STATUS,
    ) -> BOOL;

    /// Opens the access token of `process_handle` with the requested access and writes the token
    /// handle.
    fn OpenProcessToken(
        process_handle: HANDLE,
        desired_access: DWORD,
        token_handle: *mut HANDLE,
    ) -> BOOL;
    /// Creates a new access token duplicating an existing token with the requested impersonation
    /// level and token type.
    fn DuplicateTokenEx(
        h_existing_token: HANDLE,
        dw_desired_access: DWORD,
        lp_token_attributes: LPCVOID,
        impersonation_level: DWORD,
        token_type: DWORD,
        ph_new_token: *mut HANDLE,
    ) -> BOOL;
    /// Reads token information of the requested class into `token_information`.
    fn GetTokenInformation(
        token_handle: HANDLE,
        token_information_class: DWORD,
        token_information: LPVOID,
        token_information_length: DWORD,
        return_length: *mut DWORD,
    ) -> BOOL;
    /// Sets token information of the requested class from `token_information`.
    fn SetTokenInformation(
        token_handle: HANDLE,
        token_information_class: DWORD,
        token_information: LPCVOID,
        token_information_length: DWORD,
    ) -> BOOL;
    /// Creates a process in the session of `h_token` using the duplicated primary token and returns
    /// process/thread handles and ids.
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

// SAFETY: these signatures mirror the Win32 wtsapi32 exports; buffers returned by the WTS API
// stay valid until freed with `WTSFreeMemory`.
#[link(name = "wtsapi32")]
unsafe extern "system" {
    /// Enumerates WTS sessions on `h_server`; the returned `WTS_SESSION_INFOW` array is freed with
    /// `WTSFreeMemory`.
    fn WTSEnumerateSessionsW(
        h_server: HANDLE,
        reserved: DWORD,
        version: DWORD,
        pp_session_info: *mut *mut WTS_SESSION_INFOW,
        p_count: *mut DWORD,
    ) -> BOOL;
    /// Queries session information of the requested class; the returned buffer is freed with
    /// `WTSFreeMemory`.
    fn WTSQuerySessionInformationW(
        h_server: HANDLE,
        session_id: DWORD,
        wts_info_class: DWORD,
        pp_buffer: *mut LPWSTR,
        p_bytes_returned: *mut DWORD,
    ) -> BOOL;
    /// Frees memory allocated by the WTS API.
    fn WTSFreeMemory(p_memory: LPVOID);
}

// SAFETY: these signatures mirror the Win32 kernel32 exports; callers pass handles they own and
// pointers to initialized out-parameters.
#[link(name = "kernel32")]
unsafe extern "system" {
    /// Returns the calling thread's last Win32 error code.
    fn GetLastError() -> DWORD;
    /// Returns a pseudo-handle for the current process.
    fn GetCurrentProcess() -> HANDLE;
    /// Opens an existing process by id with the requested access; returns null on failure.
    fn OpenProcess(
        dw_desired_access: DWORD,
        b_inherit_handle: BOOL,
        dw_process_id: DWORD,
    ) -> HANDLE;
    /// Closes an open kernel handle.
    fn CloseHandle(h_object: HANDLE) -> BOOL;
    /// Terminates the specified process with the given exit code.
    fn TerminateProcess(h_process: HANDLE, u_exit_code: u32) -> BOOL;
    /// Waits for `h_handle` to become signaled for up to `dw_milliseconds` and returns the wait
    /// result.
    fn WaitForSingleObject(h_handle: HANDLE, dw_milliseconds: DWORD) -> DWORD;
    /// Returns the session id attached to the physical console, or `INVALID_SESSION_ID` when there
    /// is none.
    fn WTSGetActiveConsoleSessionId() -> DWORD;
    /// Writes the session id of `dw_process_id` into `p_session_id`.
    fn ProcessIdToSessionId(dw_process_id: DWORD, p_session_id: *mut DWORD) -> BOOL;
    /// Creates a snapshot of the process list for `Process32FirstW`/`Process32NextW`.
    fn CreateToolhelp32Snapshot(dw_flags: DWORD, th32_process_id: DWORD) -> HANDLE;
    /// Retrieves the first process entry from a snapshot; `dw_size` must be initialized by the
    /// caller.
    fn Process32FirstW(h_snapshot: HANDLE, lppe: *mut PROCESSENTRY32W) -> BOOL;
    /// Retrieves the next process entry from a snapshot.
    fn Process32NextW(h_snapshot: HANDLE, lppe: *mut PROCESSENTRY32W) -> BOOL;
}

// SAFETY: this signature mirrors the Win32 shell32 export; `ShellExecuteW` receives
// NUL-terminated UTF-16 strings that stay alive for the duration of the call.
#[link(name = "shell32")]
unsafe extern "system" {
    /// Executes `lp_file` with the given verb and parameters; a return value above 32 indicates
    /// success.
    fn ShellExecuteW(
        hwnd: HWND,
        lp_operation: LPCWSTR,
        lp_file: LPCWSTR,
        lp_parameters: LPCWSTR,
        lp_directory: LPCWSTR,
        n_show_cmd: i32,
    ) -> HINSTANCE;
}

// SAFETY: these signatures mirror the Win32 userenv exports; an environment block is freed
// only through `DestroyEnvironmentBlock`.
#[link(name = "userenv")]
unsafe extern "system" {
    /// Creates an environment block for the user represented by `h_token`.
    fn CreateEnvironmentBlock(
        lp_environment: *mut LPVOID,
        h_token: HANDLE,
        b_inherit: BOOL,
    ) -> BOOL;
    /// Frees an environment block created by `CreateEnvironmentBlock`.
    fn DestroyEnvironmentBlock(lp_environment: LPVOID) -> BOOL;
}

// ---------------------------------------------------------------------------
// RAII handle & memory guards
// ---------------------------------------------------------------------------

/// RAII guard closing a non-null SCM or service handle with `CloseServiceHandle` on drop.
struct ScHandleGuard(SC_HANDLE);
impl Drop for ScHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is a non-null handle returned by `OpenSCManagerW`,
            // `OpenServiceW` or `CreateServiceW` and is closed exactly once here.
            unsafe {
                CloseServiceHandle(self.0);
            }
        }
    }
}

/// RAII guard closing a non-null, valid kernel handle with `CloseHandle` on drop.
struct HandleGuard(HANDLE);
impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: `self.0` is a live handle owned by this guard and is closed once.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

/// RAII guard freeing a non-null buffer allocated by the WTS API with `WTSFreeMemory` on drop.
struct WtsMemGuard(LPVOID);
impl Drop for WtsMemGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was returned by `WTSEnumerateSessionsW` or
            // `WTSQuerySessionInformationW` and has not been freed yet.
            unsafe {
                WTSFreeMemory(self.0);
            }
        }
    }
}

/// RAII guard destroying a non-null `CreateEnvironmentBlock` allocation on drop.
struct EnvBlockGuard(LPVOID);
impl Drop for EnvBlockGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was produced by `CreateEnvironmentBlock` and is destroyed once.
            unsafe {
                DestroyEnvironmentBlock(self.0);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Wide-string & path helpers
// ---------------------------------------------------------------------------

/// Encodes a string as a NUL-terminated UTF-16 buffer for Win32 `LPCWSTR` arguments.
fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

/// Encodes an `OsStr` as a NUL-terminated UTF-16 buffer without lossy conversion.
fn os_to_wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}

/// Resolves `p` to an absolute path by joining it onto the current directory when relative.
///
/// Falls back to returning `p` unchanged when the current directory cannot be read and does
/// not canonicalize or normalize components.
fn resolve_abs_path(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(p)
    } else {
        p.to_path_buf()
    }
}

/// Quotes one argument for a Windows command line using MSVC `CommandLineToArgvW` rules.
///
/// The result is wrapped in double quotes; backslashes preceding a quote (or the closing
/// quote) are doubled and the quote itself is emitted as `\"` so the spawned process parses
/// `s` as a single argument.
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

/// Formats `action` together with a Win32 error code as `"{action} failed (Win32 error {code})"`.
fn format_win32_err(action: &str, code: DWORD) -> String {
    format!("{action} failed (Win32 error {code})")
}

// ---------------------------------------------------------------------------
// Privilege / UAC helpers
// ---------------------------------------------------------------------------

/// Returns `true` when the current process token reports `TokenElevation != 0`.
///
/// Returns `false` when the token cannot be opened or queried. Performs blocking Win32 calls
/// on the calling thread.
fn is_elevated() -> bool {
    // SAFETY: the out-parameter token is only used when `OpenProcessToken` succeeds, is wrapped
    // in `HandleGuard`, and the buffer size passed to `GetTokenInformation` matches
    // `TOKEN_ELEVATION`.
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

/// Relaunches the current executable elevated through `ShellExecuteW("runas", ...)` with
/// `params` and a hidden window.
///
/// Returns immediately after spawning the elevated copy. A `ShellExecuteW` result of 32 or
/// less (its error convention, including a cancelled UAC prompt) is returned as an error.
fn elevate_self(params: &str) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
    let verb_w = to_wide("runas");
    let exe_w = os_to_wide(exe.as_os_str());
    let params_w = to_wide(params);

    // SAFETY: all wide strings are live NUL-terminated buffers for the duration of the call.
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

/// Queries the SCM for the current state of [`SERVICE_NAME`] without requiring elevation.
///
/// Opens the SCM with `SC_MANAGER_CONNECT` and the service with `SERVICE_QUERY_STATUS`. A
/// failure to open the SCM or the service (including the service not being installed) is
/// reported as [`ServiceState::NotInstalled`]; once the service exists any state other than
/// `SERVICE_RUNNING` (including a failed status query) is reported as
/// [`ServiceState::Stopped`].
///
/// Performs blocking SCM calls; the UI polls it periodically.
pub fn query_status() -> ServiceState {
    // SAFETY: both handles are checked for null and wrapped in `ScHandleGuard`; `status` is a
    // valid stack out-parameter for `QueryServiceStatus`.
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

/// Requests `SERVICE_CONTROL_STOP` on `svc` and polls until the service reaches
/// `SERVICE_STOPPED` or `timeout` elapses.
///
/// Returns immediately if the service is already stopped. A `ControlService` failure other
/// than `ERROR_SERVICE_NOT_ACTIVE` is logged and polling continues until the service stops or
/// the timeout expires. Blocks the calling thread while polling.
fn stop_service_handle(svc: SC_HANDLE, timeout: Duration) {
    // SAFETY: `svc` is a live service handle owned by the caller and `status` is a valid stack
    // out-parameter for both `QueryServiceStatus` and `ControlService`.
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

/// Writes the service description and failure-recovery policy through
/// `ChangeServiceConfig2W`.
///
/// The policy schedules restarts after 3 s, 5 s and 10 s with a 24-hour failure-count reset
/// period. Failures are logged and otherwise ignored so installation still proceeds; all
/// buffers stay alive until both calls return.
fn configure_service_metadata(svc: SC_HANDLE) {
    // SAFETY: `svc` is a live service handle; `desc_w` and `actions` are live stack buffers
    // referenced by the two `ChangeServiceConfig2W` calls.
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

/// Installs or updates [`SERVICE_NAME`] as an auto-start `LocalSystem` service and starts it.
///
/// The service command line is `"<current_exe>" --service --config "<cfg_path>"`; a relative
/// `cfg_path` is resolved against the current directory first. The service is configured as
/// `SERVICE_WIN32_OWN_PROCESS` / `SERVICE_AUTO_START` / `SERVICE_ERROR_NORMAL`. If it already
/// exists it is stopped (up to 8 s) and updated through `ChangeServiceConfigW`; otherwise it is
/// created through `CreateServiceW`, retrying briefly while the name is marked for deletion.
/// The description and failure restart actions are then written through
/// `configure_service_metadata`, the service is started, and the call waits up to 15 seconds
/// for `SERVICE_RUNNING`.
///
/// When the current process is not elevated, relaunches
/// `"<current_exe>" --install-service --config "<cfg_path>"` through
/// `ShellExecuteW("runas", ...)` and polls [`query_status`] for up to 15 seconds until it
/// reports [`ServiceState::Running`].
///
/// # Errors
///
/// Returns an error when elevation fails or is cancelled, the executable path cannot be
/// resolved, an SCM configuration or start call fails, or the service does not reach
/// `SERVICE_RUNNING` before the timeout. Blocks the calling thread while polling.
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

    // SAFETY: all wide strings remain alive for every call below, SCM/service handles are null-
    // checked and owned by `ScHandleGuard`, and `status` is a valid stack out-parameter.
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
            // A just-deleted service can remain marked for deletion while its handles are still
            // closing; retry briefly, but stop on any other error.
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

/// Stops and deletes [`SERVICE_NAME`], waiting up to 10 seconds for the service to stop.
///
/// When the current process is not elevated, relaunches `"<current_exe>"
/// --uninstall-service` through `ShellExecuteW("runas", ...)` and polls [`query_status`] for
/// up to 15 seconds until it reports [`ServiceState::NotInstalled`].
///
/// A missing service and `ERROR_SERVICE_MARKED_FOR_DELETE` from `DeleteService` are treated as
/// success, so repeated uninstalls are idempotent.
///
/// # Errors
///
/// Returns an error when elevation fails or is cancelled, the SCM or service handle cannot be
/// opened, `DeleteService` fails with an error other than `ERROR_SERVICE_MARKED_FOR_DELETE`,
/// or the elevated uninstall does not complete within 15 seconds. Blocks while polling.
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

    // SAFETY: the SCM and service handles are null-checked and owned by `ScHandleGuard`; the
    // service name buffer stays alive for the `OpenServiceW` call.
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

/// Config path passed on the `--service` command line, stored once by
/// `run_service_dispatcher` before `StartServiceCtrlDispatcherW` and read by `service_main`.
static SERVICE_CFG_PATH: OnceLock<PathBuf> = OnceLock::new();
/// Raw `SERVICE_STATUS_HANDLE` registered by `service_main` as `usize`; 0 before registration.
static STATUS_HANDLE: AtomicUsize = AtomicUsize::new(0);
/// Last state passed to `report_service_status`; reused to answer interrogate controls.
static CURRENT_STATE: AtomicU32 = AtomicU32::new(SERVICE_STOPPED);
/// Checkpoint counter reported for pending states; reset to 0 by `run_service_dispatcher`.
static CHECKPOINT: AtomicU32 = AtomicU32::new(0);
/// Set by the control handler on stop/shutdown; checked by the supervisor loop and waits.
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
/// Set by the control handler on session-change events to wake `sleep_interruptible`; cleared
/// when consumed.
static SESSION_WAKE: AtomicBool = AtomicBool::new(false);

/// Reports `state`, `win32_exit_code` and `wait_hint` (milliseconds) to the SCM through
/// `SetServiceStatus`.
///
/// Returns without doing anything until `service_main` has stored a status handle. Stop,
/// shutdown and session-change controls are advertised only while `state == SERVICE_RUNNING`;
/// pending states receive an incrementing checkpoint, while running and stopped reset it to 0.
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

    // SAFETY: `raw` was stored from a non-null handle returned by
    // `RegisterServiceCtrlHandlerExW` and `status` is a fully initialized stack value.
    unsafe {
        SetServiceStatus(raw as SERVICE_STATUS_HANDLE, &status);
    }
}

/// Entry point for `--service`: records `cfg_path` and blocks in
/// `StartServiceCtrlDispatcherW` until the service stops.
///
/// The SCM launches the installed command line `"<exe>" --service --config "<cfg>"` in
/// Session 0 as `NT AUTHORITY\SYSTEM` and invokes `service_main` on this thread. The service
/// name and dispatch table remain alive for the blocking call. Only the first `cfg_path` is
/// stored; subsequent calls keep the earlier value.
///
/// # Errors
///
/// Returns an error containing the Win32 error code when `StartServiceCtrlDispatcherW` fails.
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

    // SAFETY: `table` is a valid null-terminated dispatch table and `name_w` stays alive for
    // the duration of the call.
    let ok = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
    if ok == 0 {
        return Err(format_win32_err(
            "StartServiceCtrlDispatcherW",
            unsafe { GetLastError() },
        ));
    }
    Ok(())
}

/// SCM control handler registered by `service_main`.
///
/// Stop and shutdown set `STOP_REQUESTED` and report `SERVICE_STOP_PENDING` with a 5-second
/// wait hint; interrogate re-reports the last known state; session-change notifications set
/// `SESSION_WAKE` so `sleep_interruptible` wakes early. Any other control returns
/// `ERROR_CALL_NOT_IMPLEMENTED`.
///
/// # Safety
///
/// Invoked by the SCM with valid arguments; `_event_data` and `_context` are unused.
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

/// Service main routine invoked by the SCM through `StartServiceCtrlDispatcherW`.
///
/// Registers `service_ctrl_handler`, reports `SERVICE_START_PENDING`, reports
/// `SERVICE_RUNNING`, and runs `supervisor_loop` under `catch_unwind`. When the loop exits
/// or panics it reports `SERVICE_STOP_PENDING` (3-second wait hint) and then
/// `SERVICE_STOPPED`. Uses `SERVICE_CFG_PATH` or the relative fallback `prismadesk.json` if
/// the dispatcher did not record one. If handler registration fails it returns without
/// reporting any status.
///
/// # Safety
///
/// Invoked by the SCM; `_argc` and `_argv` are unused.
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

/// Handle to the supervised `--console-host` child process running in the console session.
struct ActiveChild {
    /// Process handle, closed when the `ActiveChild` is dropped.
    process: HandleGuard,
    /// Process id of the child, logged on exit and termination.
    pid: u32,
    /// Console session id the child was created in; a change triggers respawn.
    session_id: u32,
}

impl ActiveChild {
    /// Polls (zero timeout) whether the child process has exited.
    fn has_exited(&self) -> bool {
        // SAFETY: `self.process.0` is the live process handle owned by this `ActiveChild`.
        unsafe { WaitForSingleObject(self.process.0, 0) == WAIT_OBJECT_0 }
    }

    /// Terminates the child process and waits up to 3 seconds for it to exit.
    ///
    /// Consumes `self`; the process handle is closed when `self.process` drops.
    fn terminate(self) {
        tracing::info!(
            "Terminating --console-host child pid={} (session {})",
            self.pid,
            self.session_id
        );
        // SAFETY: `self.process.0` is a live process handle owned by this `ActiveChild`.
        unsafe {
            TerminateProcess(self.process.0, 0);
            WaitForSingleObject(self.process.0, 3_000);
        }
        // `self.process` closes via `HandleGuard::drop`.
    }
}

/// Sleeps up to `total`, returning early when `STOP_REQUESTED` is set or a pending
/// `SESSION_WAKE` is consumed.
///
/// Sleeps in slices of at most 100 ms so flags set by the control handler are observed
/// promptly. Blocks the calling thread.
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

/// Service supervisor loop that runs on the dispatcher thread until `STOP_REQUESTED` is set.
///
/// Each iteration heals disconnected sessions, checks the current console session id, clears
/// a finished child, restarts the child when the console session changes, and spawns a new
/// `--console-host` when none is active and the console session id is valid. Spawns are
/// throttled to one attempt per 1.5 seconds and the loop sleeps one interruptible second per
/// iteration. Any active child is terminated when the loop exits.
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
        // SAFETY: `WTSGetActiveConsoleSessionId` takes no pointers and returns
        // `INVALID_SESSION_ID` when no session is attached to the console.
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

/// Returns the user name WTS reports for `session_id`.
///
/// Returns `None` when the query fails, the buffer is null or empty, or the name consists
/// only of whitespace. The WTS-allocated buffer is freed by `WtsMemGuard`.
fn session_username(session_id: u32) -> Option<String> {
    // SAFETY: `buf` is only read when the query succeeds, `bytes` bounds the UTF-16 slice and
    // the buffer is owned by `WtsMemGuard` until the function returns.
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

/// Reattaches a disconnected user session to the physical console when the console has no user.
///
/// Does nothing for 10 seconds after a previous attempt or when the active console session
/// already has a user name. Otherwise scans WTS sessions for the first non-zero, non-console
/// session in the `WTSDisconnected` state that has a user name and runs
/// `C:\Windows\System32\tscon.exe <sid> /dest:console` without a console window, logging the
/// exit status and output. Afterwards waits up to 800 ms (interruptibly on `STOP_REQUESTED`)
/// for the console handoff to settle.
fn heal_disconnected_session_to_console(last_attempt: &mut Option<Instant>) {
    if last_attempt.map_or(false, |t| t.elapsed() < Duration::from_secs(10)) {
        return;
    }

    // SAFETY: `WTSGetActiveConsoleSessionId` takes no pointers.
    let console_sid = unsafe { WTSGetActiveConsoleSessionId() };
    if console_sid == INVALID_SESSION_ID {
        return;
    }
    if session_username(console_sid).is_some() {
        return;
    }

    // SAFETY: the enumeration buffer is only read when the call succeeds, contains `count`
    // entries and is freed by `WtsMemGuard` after the slice is last used.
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

/// Finds the process id of `winlogon.exe` running in `target_session_id`.
///
/// Scans a Toolhelp process snapshot, comparing the executable name case-insensitively and
/// confirming the session id with `ProcessIdToSessionId`. Returns the first match, or `None`
/// when the snapshot cannot be taken or no matching process exists. The snapshot handle is
/// closed by `HandleGuard`.
fn find_winlogon_pid(target_session_id: u32) -> Option<u32> {
    // SAFETY: the snapshot handle is checked and guarded; `pe` is a zeroed stack structure
    // with `dw_size` initialized for `Process32FirstW`/`Process32NextW`.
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

/// Spawns `<exe> --console-host --config <cfg_path>` inside `console_sid`.
///
/// Locates `winlogon.exe` in `console_sid`, duplicates its primary token, moves the duplicate
/// into `console_sid` with `SetTokenInformation(TokenSessionId)`, and starts the current
/// executable on `winsta0\default` with the executable's directory as working directory,
/// without a console window or inherited handles. The argument is quoted with
/// `quote_win_arg`; an environment block is passed when `CreateEnvironmentBlock` succeeds and
/// otherwise creation falls back to the default environment. The returned `ActiveChild` owns
/// the process handle; the thread handle and all intermediate handles are closed before return.
///
/// # Errors
///
/// Returns an error when `winlogon.exe` is not found in `console_sid`, the executable path
/// cannot be resolved, opening the process or token fails, `DuplicateTokenEx` or
/// `SetTokenInformation` fails, or `CreateProcessAsUserW` fails.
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

    // SAFETY: all opened handles are owned by RAII guards, `cmd_line_w` and `desktop_w` stay
    // alive for the calls that read them, and `si`/`pi` are initialized stack structures.
    unsafe {
        // Prefer full query rights so `OpenProcessToken` can request all token rights, falling
        // back to the limited query right if the full request is denied.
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

        // Move the duplicated token into the console session so the child runs there.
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

        // Run on the interactive desktop of the console session, hidden, with no handlers
        // inherited.
        let mut si: STARTUPINFOW = zeroed();
        si.cb = size_of::<STARTUPINFOW>() as DWORD;
        si.lp_desktop = desktop_w.as_mut_ptr();
        si.dw_flags = STARTF_USESHOWWINDOW;
        si.w_show_window = SW_HIDE;

        let mut pi: PROCESS_INFORMATION = zeroed();
        // Only flag a UTF-16 environment when a block was actually created.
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
