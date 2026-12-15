#pragma once

#include <cstdint>
#include <functional>
#include <string>

// A command written by PrismaDesk's VirtualDisplayController (crates/host-win/src/virtual_display.rs)
// to the named pipe \\.\pipe\PrismaDeskIddControl. One JSON object per line.
struct ControlCommand
{
    enum class Kind
    {
        Invalid,
        Create,
        Resize,
        Remove,
        Capabilities,
    };

    Kind kind = Kind::Invalid;
    std::string op;
    std::uint64_t request_id = 0;
    std::uint32_t display_id = 0;
    std::uint32_t width = 0;
    std::uint32_t height = 0;
    std::uint32_t refresh_hz = 0;
    std::uint32_t dpi_scale_percent = 100;
    bool hdr = false;
    bool sandbox = false;
};

// A synchronous result for one command. The OS target identity is the pair returned by
// IddCxMonitorArrival, never a DXGI output ordinal.
struct ControlResponse
{
    std::uint64_t request_id = 0;
    std::string op;
    std::uint32_t display_id = 0;
    bool ok = false;
    std::string error;
    std::uint32_t max_monitors = 0;
    std::uint32_t active_monitors = 0;

    bool has_os_identity = false;
    std::int32_t os_adapter_luid_high = 0;
    std::uint32_t os_adapter_luid_low = 0;
    std::uint32_t os_target_id = 0;

    bool has_connector_index = false;
    std::uint32_t connector_index = 0;
    std::string container_id;
};

bool ParseControlLine(const std::string& line, ControlCommand& out);
std::string BuildControlResponseJson(const ControlResponse& response);

// Hosts the duplex named pipe \\.\pipe\PrismaDeskIddControl using one ordered worker
// thread and a standby listening instance. Each non-empty input line receives one JSON response
// line. Serializing commands and responses preserves PrismaDesk's ordering while the standby
// instance removes the reconnect race between consecutive one-command pipe opens.
class ControlPipeServer
{
public:
    using Handler = std::function<ControlResponse(const ControlCommand&)>;

    ControlPipeServer() = default;
    ~ControlPipeServer();

    ControlPipeServer(const ControlPipeServer&) = delete;
    ControlPipeServer& operator=(const ControlPipeServer&) = delete;

    bool Start(Handler handler);
    void Stop();

private:
    static unsigned long __stdcall WorkerThread(void* context);
    void WorkerLoop();

    Handler m_handler;
    void* m_stop_event = nullptr;
    void* m_thread = nullptr;
    bool m_running = false;
    bool m_firstInstanceCreated = false;
};
