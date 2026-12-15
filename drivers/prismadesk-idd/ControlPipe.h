#pragma once

#include <cstdint>
#include <functional>
#include <string>

// A command written by PrismaDesk's VirtualDisplayController (crates/host-win/src/virtual_display.rs)
// to the named pipe `\\.\pipe\PrismaDeskIddControl`. One JSON object per line.
struct ControlCommand
{
    enum class Kind
    {
        Invalid,
        Create,
        Resize,
        Remove,
    };

    Kind kind = Kind::Invalid;
    std::uint32_t display_id = 0;
    std::uint32_t width = 0;
    std::uint32_t height = 0;
    std::uint32_t refresh_hz = 0;
    std::uint32_t dpi_scale_percent = 100;
    bool hdr = false;
    bool sandbox = false;
};

bool ParseControlLine(const std::string& line, ControlCommand& out);

// Hosts the inbound-only named pipe `\\.\pipe\PrismaDeskIddControl` using one ordered worker
// thread and a standby listening instance. Serializing connections preserves PrismaDesk's command
// order (e.g. resize followed by remove) while the standby instance removes the reconnect race
// between consecutive one-command pipe opens.
class ControlPipeServer
{
public:
    using Handler = std::function<void(const ControlCommand&)>;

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
