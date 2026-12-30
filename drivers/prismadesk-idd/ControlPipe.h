#pragma once

// Control-pipe protocol types and named-pipe server for the PrismaDesk IDD driver.
//
// The host's VirtualDisplayController (crates/host-win/src/virtual_display.rs) writes one
// JSON object per line to the duplex pipe \\.\pipe\PrismaDeskIddControl and reads one JSON
// response line per non-empty request line. ControlPipeServer serializes commands through one
// ordered worker thread while a standby listening instance accepts the next connection. The
// parser, response builder and server hold no reference to the IddCx adapter; the installed
// Handler executes commands. ParseControlLine and BuildControlResponseJson are stateless,
// while a ControlPipeServer handler runs only on its worker thread.

#include <cstdint>
#include <functional>
#include <optional>
#include <string>
#include <utility>

#include "FramePump.h"

/// A command written by PrismaDesk's VirtualDisplayController
/// (crates/host-win/src/virtual_display.rs) to the named pipe \\.\pipe\PrismaDeskIddControl.
///
/// One JSON object per line carries the fields below; ParseControlLine fills the structure
/// from that object. Fields not parsed for the selected op keep their defaults, and a failed
/// parse may still leave partially filled fields.
struct ControlCommand
{
    /// Command verb selected by the JSON `op` field.
    enum class Kind
    {
        /// Not a recognized command; also the value left when parsing fails.
        Invalid,
        /// `create`: add a virtual monitor for a logical display id.
        Create,
        /// `resize`: replace the geometry of an existing monitor.
        Resize,
        /// `remove`: depart and release a monitor selected by display id.
        Remove,
        /// `capabilities`: report the monitor budget and active monitor count.
        Capabilities,
        /// `stats`: return a frame-counter snapshot for one display id.
        Stats,
        /// `reclaim_orphans`: depart slots whose `<hex_pid>-<hex_ts>-<hex_seq>` owner process exited.
        ReclaimOrphans,
    };

    /// Parsed command kind; remains Invalid when parsing fails.
    Kind kind = Kind::Invalid;
    /// Raw `op` string from the request, echoed in the response.
    std::string op;
    /// Client-assigned request identifier echoed in the response; 0 when absent.
    std::uint64_t request_id = 0;
    /// Logical display identifier used by create, resize, remove and stats.
    std::uint32_t display_id = 0;
    /// Requested width in pixels for create and resize.
    std::uint32_t width = 0;
    /// Requested height in pixels for create and resize.
    std::uint32_t height = 0;
    /// Requested refresh rate in hertz for create and resize.
    std::uint32_t refresh_hz = 0;
    /// DPI scale percentage for create and resize; falls back to 100 when absent or invalid.
    std::uint32_t dpi_scale_percent = 100;
    /// HDR flag for create; false when absent or not a boolean.
    bool hdr = false;
    /// Sandbox flag for create; false when absent or not a boolean.
    bool sandbox = false;
};

/// A synchronous result for one command, serialized by BuildControlResponseJson.
///
/// The OS target identity is the pair returned by IddCxMonitorArrival, never a DXGI output
/// ordinal. The handler fills most fields; the pipe layer always copies request_id and
/// display_id from the command and fills op when the handler left it empty.
struct ControlResponse
{
    /// Echo of the request's `request_id`.
    std::uint64_t request_id = 0;
    /// Echo of the request's `op` string.
    std::string op;
    /// Echo of the request's `display_id`.
    std::uint32_t display_id = 0;
    /// True when the operation was confirmed; false reports failure.
    bool ok = false;
    /// Machine-readable error code; empty on success.
    std::string error;
    /// Configured monitor budget; always serialized as max_monitors.
    std::uint32_t max_monitors = 0;
    /// Number of active monitors; always serialized as active_monitors.
    std::uint32_t active_monitors = 0;

    /// Whether the os_* identity fields are emitted in the JSON response.
    bool has_os_identity = false;
    /// High part of the adapter LUID reported by IddCxMonitorArrival.
    std::int32_t os_adapter_luid_high = 0;
    /// Low part of the adapter LUID reported by IddCxMonitorArrival.
    std::uint32_t os_adapter_luid_low = 0;
    /// Target identifier reported by IddCxMonitorArrival.
    std::uint32_t os_target_id = 0;

    /// Whether connector_index is emitted in the JSON response.
    bool has_connector_index = false;
    /// Connector index passed to IddCxMonitorCreate.
    std::uint32_t connector_index = 0;
    /// Container GUID string for the display; omitted from JSON when empty.
    std::string container_id;
    /// Optional frame statistics for the display; emitted under `stats` when set.
    std::optional<PrismaDeskIdd::FrameSnapshot> stats;
};

/// Parses one JSON request line into a command.
///
/// The `op` field is required and selects the command kind; `request_id` is optional and
/// defaults to 0. Invalid JSON, unknown verbs and missing or ill-typed required fields cause
/// the function to return false, and `out` may retain fields decoded before the failure.
bool ParseControlLine(const std::string& line, ControlCommand& out);
/// Serializes a response as a single-line JSON object without a trailing newline.
///
/// Optional blocks are written only when their flag is set or their value is non-empty, so
/// callers and clients must key off has_os_identity, has_connector_index, container_id and
/// the presence of `stats`.
std::string BuildControlResponseJson(const ControlResponse& response);

/// Hosts the duplex named pipe \\.\pipe\PrismaDeskIddControl using one ordered worker
/// thread and a standby listening instance.
///
/// Each non-empty input line receives one JSON response line. Serializing commands and
/// responses preserves PrismaDesk's ordering while the standby instance removes the reconnect
/// race between consecutive one-command pipe opens. The pipe DACL grants full access to
/// System and built-in Administrators and generic read/write to Interactive users, and
/// remote clients are rejected.
class ControlPipeServer
{
public:
    /// Callback invoked on the worker thread for one parsed command; returns the reply to send.
    using Handler = std::function<ControlResponse(const ControlCommand&)>;

    /// Creates a server bound to pipeName; no pipe or thread exists until Start.
    explicit ControlPipeServer(std::wstring pipeName = LR"(\\.\pipe\PrismaDeskIddControl)")
        : m_pipeName(std::move(pipeName)) {}
    /// Stops the worker thread and releases the server's resources; calls Stop.
    ~ControlPipeServer();

    /// Copying is disabled because the server owns a worker thread and pipe handles.
    ControlPipeServer(const ControlPipeServer&) = delete;
    /// Copy assignment is disabled for the same reason.
    ControlPipeServer& operator=(const ControlPipeServer&) = delete;

    /// Starts the worker thread that creates and serves the pipe.
    ///
    /// Returns true immediately when already running. On failure the stop event, handler and
    /// running flag are rolled back and false is returned. Pipe creation happens on the worker
    /// thread; if it fails there, the worker retries every 100 ms until Stop.
    bool Start(Handler handler);
    /// Signals the worker thread to finish, joins it, and closes all pipe instances.
    ///
    /// Safe to call when the server was never started; called from the destructor.
    void Stop();

private:
    /// Thread start routine that runs WorkerLoop and logs any escaping exception.
    static unsigned long __stdcall WorkerThread(void* context);
    /// Owns the listening, accept and read loop for the pipe until the stop event is set.
    void WorkerLoop();

    /// Command callback installed by Start; invoked only from the worker thread.
    Handler m_handler;
    /// Win32 pipe name passed to CreateNamedPipeW, including the \\.\pipe\ prefix.
    const std::wstring m_pipeName;
    /// Manual-reset stop event created by Start and stored as an opaque handle.
    void* m_stop_event = nullptr;
    /// Worker thread handle created by Start.
    void* m_thread = nullptr;
    /// True while the server is started; prevents a second Start from creating another thread.
    bool m_running = false;
    /// True after the first pipe instance was created in this run, so only one attempt uses
    /// FILE_FLAG_FIRST_PIPE_INSTANCE.
    bool m_firstInstanceCreated = false;
};
