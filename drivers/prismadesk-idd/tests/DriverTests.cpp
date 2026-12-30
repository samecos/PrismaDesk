// Offline tests for the user-mode parts of the PrismaDesk IDD driver.
//
// With no arguments main runs the frame pump tests (FramePump.h) and the control pipe protocol
// and server tests (ControlPipe.cpp). A mode argument runs RenderDevice tests instead:
// "--gpu" checks device sharing and retirement, while "--independent" and "--pooled" measure
// process and GPU memory for four outputs in a fresh process. The suite compiles
// ControlPipe.cpp directly and replaces PrismaIddLog with a test logger, so nothing requires
// an installed driver, WDF, display topology changes or desktop capture.

#include "ControlPipe.h"
#include "Log.h"
#include "RenderDevice.h"
#include <psapi.h>

#include <algorithm>
#include <array>
#include <cstdio>
#include <cstdlib>
#include <new>
#include <thread>

using namespace PrismaDeskIdd;
using Microsoft::WRL::ComPtr;

/// Parser-side ownership helpers shared with Driver.cpp without changing the frozen public headers.
std::string GetIddOwnerToken(const ControlCommand& command);
bool ParseOwnerTokenPid(const std::string& token, std::uint32_t& pidOut);
const char* ValidateIddCreateCommand(const ControlCommand& command, bool displayExists, bool autoCreated);
const char* ValidateIddRemoveCommand(const ControlCommand& command, const std::string& currentOwner);
const char* ValidateIddResizeCommand(const ControlCommand& command, const std::string& currentOwner);
void ResolveIddOwnerAfterCreateFailure(
    bool owned,
    bool matchingActiveSlot,
    void* context,
    std::uint32_t displayId,
    void (*eraseOwner)(void*, std::uint32_t));

/// Test replacement for PrismaIddLog that keeps test output out of the installed driver's log.
///
/// Prints one line to stderr for each call so logging from the code under test is visible;
/// the tests report their own failures with Check.
void PrismaIddLog(const char* format, ...) { std::fprintf(stderr, "unexpected log: %s\n", format); }

/// Fails the test process when ok is false.
///
/// Reports the caller's description and the current thread's last Win32 error to stderr,
/// then exits with status 1.
static void Check(bool ok, const char* what)
{
    if (!ok)
    {
        std::fprintf(stderr, "FAIL: %s (last error %lu)\n", what, GetLastError());
        std::exit(1);
    }
}

/// Verifies owned create/remove parsing and the exact authorization helpers used by Driver.cpp.
static void TestOwnershipCommands()
{
    ControlCommand cmd;
    Check(ParseControlLine(
              R"({"op":"create_owned","request_id":50,"display_id":100,"width":1920,"height":1080,"refresh_hz":60,"owner_token":"session-a"})",
              cmd) &&
          cmd.kind == ControlCommand::Kind::Create && GetIddOwnerToken(cmd) == "session-a",
          "parse owned create lease");
    Check(ValidateIddCreateCommand(cmd, false, false) == nullptr, "new owned id can create");
    const char* duplicate = ValidateIddCreateCommand(cmd, true, false);
    Check(duplicate != nullptr && std::string(duplicate) == "display_already_exists",
          "same-id owned create cannot replace an existing display");

    Check(ParseControlLine(
              R"({"op":"create","request_id":51,"display_id":100,"width":1920,"height":1080,"refresh_hz":60})",
              cmd) &&
          GetIddOwnerToken(cmd).empty(),
          "legacy create clears any previous lease");
    const char* legacyCreate = ValidateIddCreateCommand(cmd, false, false);
    Check(legacyCreate != nullptr && std::string(legacyCreate) == "ownership_required",
          "legacy create cannot produce an unowned external display");
    duplicate = ValidateIddCreateCommand(cmd, true, false);
    Check(duplicate != nullptr && std::string(duplicate) == "display_already_exists",
          "same-id legacy create cannot replace an owned display");

    for (const auto line : {
             R"({"op":"create_owned","request_id":52,"display_id":100,"width":1920,"height":1080,"refresh_hz":60})",
             R"({"op":"create_owned","request_id":52,"display_id":100,"width":1920,"height":1080,"refresh_hz":60,"owner_token":""})",
             R"({"op":"create_owned","request_id":52,"display_id":100,"width":1920,"height":1080,"refresh_hz":60,"owner_token":"bad token"})",
             R"({"op":"remove_owned","request_id":53,"display_id":100})",
         })
    {
        Check(!ParseControlLine(line, cmd), "owned operations require a valid token");
    }

    Check(ParseControlLine(R"({"op":"remove","request_id":54,"display_id":100})", cmd),
          "parse legacy remove");
    const char* error = ValidateIddRemoveCommand(cmd, "session-a");
    Check(error != nullptr && std::string(error) == "ownership_required",
          "tokenless remove cannot delete another session's output");
    error = ValidateIddRemoveCommand(cmd, "");
    Check(error != nullptr && std::string(error) == "ownership_required",
          "legacy remove is denied even when the slot has no recorded lease");

    Check(ParseControlLine(
              R"({"op":"remove_owned","request_id":55,"display_id":100,"owner_token":"session-b"})",
              cmd),
          "parse wrong-session remove");
    error = ValidateIddRemoveCommand(cmd, "session-a");
    Check(error != nullptr && std::string(error) == "ownership_mismatch",
          "wrong lease cannot delete another session's output");
    error = ValidateIddRemoveCommand(cmd, "");
    Check(error != nullptr && std::string(error) == "ownership_mismatch",
          "owned remove cannot claim a legacy output");

    Check(ParseControlLine(
              R"({"op":"remove_owned","request_id":56,"display_id":100,"owner_token":"session-a"})",
              cmd),
          "parse owning-session remove");
    Check(ValidateIddRemoveCommand(cmd, "session-a") == nullptr,
          "matching lease authorizes removal");
    Check(ParseControlLine(
              R"({"op":"create","request_id":56,"display_id":0,"width":1920,"height":1080,"refresh_hz":60})",
              cmd) &&
          ValidateIddCreateCommand(cmd, false, true) == nullptr,
          "only the internal headless bootstrap may create without a lease");

    // Serialize a lost-remove-reply handoff: B may create only after A departed, and a delayed
    // duplicate remove from A must not delete B's replacement with the same numeric ID.
    Check(ParseControlLine(
              R"({"op":"create_owned","request_id":57,"display_id":100,"width":1920,"height":1080,"refresh_hz":60,"owner_token":"session-b"})",
              cmd),
          "parse second-session create");
    duplicate = ValidateIddCreateCommand(cmd, true, false);
    Check(duplicate != nullptr && std::string(duplicate) == "display_already_exists",
          "second session cannot seize the live numeric id");
    Check(ParseControlLine(
              R"({"op":"remove_owned","request_id":58,"display_id":100,"owner_token":"session-a"})",
              cmd) &&
          ValidateIddRemoveCommand(cmd, "session-a") == nullptr,
          "first-session cleanup releases its own output");
    Check(ParseControlLine(
              R"({"op":"create_owned","request_id":59,"display_id":100,"width":1920,"height":1080,"refresh_hz":60,"owner_token":"session-b"})",
              cmd) &&
          ValidateIddCreateCommand(cmd, false, false) == nullptr,
          "second session creates after the old slot is gone");
    Check(ParseControlLine(
              R"({"op":"resize_owned","request_id":59,"display_id":100,"width":2560,"height":1440,"refresh_hz":120,"owner_token":"session-b"})",
              cmd) &&
          ValidateIddResizeCommand(cmd, "session-b") == nullptr,
          "new session resize preserves the new generation lease");
    Check(ParseControlLine(
              R"({"op":"remove_owned","request_id":60,"display_id":100,"owner_token":"session-a"})",
              cmd),
          "parse delayed duplicate cleanup");
    error = ValidateIddRemoveCommand(cmd, "session-b");
    Check(error != nullptr && std::string(error) == "ownership_mismatch",
          "delayed old-session cleanup cannot delete the new generation");
}

/// Verifies that both geometry replacement and DPI-only updates require the current session lease.
static void TestResizeOwnershipCommands()
{
    ControlCommand cmd;
    unsigned departures = 0;
    unsigned modeWrites = 0;
    unsigned dpiWrites = 0;
    auto replaceGeometry = [&](const char* owner) {
        if (ValidateIddResizeCommand(cmd, owner) != nullptr)
        {
            return false;
        }
        ++departures;
        ++modeWrites;
        return true;
    };
    auto updateDpiOnly = [&](const char* owner) {
        if (ValidateIddResizeCommand(cmd, owner) != nullptr)
        {
            return false;
        }
        ++dpiWrites;
        return true;
    };

    Check(ParseControlLine(
              R"({"op":"resize","request_id":70,"display_id":100,"width":2560,"height":1440,"refresh_hz":120,"dpi_scale_percent":150})",
              cmd),
          "parse legacy resize");
    Check(!replaceGeometry("session-a") && !updateDpiOnly("session-a"),
          "legacy resize is rejected for both branches");
    Check(departures == 0 && modeWrites == 0 && dpiWrites == 0,
          "legacy resize cannot departure or rewrite another session's slot");

    Check(ParseControlLine(
              R"({"op":"resize_owned","request_id":71,"display_id":100,"width":2560,"height":1440,"refresh_hz":120,"dpi_scale_percent":150,"owner_token":"session-b"})",
              cmd),
          "parse wrong-session resize");
    Check(!replaceGeometry("session-a") && !updateDpiOnly("session-a"),
          "wrong lease is rejected for both resize branches");
    Check(departures == 0 && modeWrites == 0 && dpiWrites == 0,
          "wrong-session resize cannot departure or rewrite mode and DPI");

    Check(ParseControlLine(
              R"({"op":"resize_owned","request_id":72,"display_id":100,"width":2560,"height":1440,"refresh_hz":120,"dpi_scale_percent":150,"owner_token":"session-a"})",
              cmd),
          "parse owning-session resize");
    Check(replaceGeometry("session-a") && departures == 1 && modeWrites == 1,
          "matching lease authorizes geometry replacement");
    Check(updateDpiOnly("session-a") && dpiWrites == 1,
          "matching lease authorizes DPI-only updates");
    Check(!ParseControlLine(
              R"({"op":"resize_owned","request_id":73,"display_id":100,"width":2560,"height":1440,"refresh_hz":120})",
              cmd),
          "resize_owned requires a token");
}

/// Minimal side table used to observe the production exception-cleanup callback.
struct TestLeaseState
{
    bool present = true;
    std::uint32_t erasedDisplayId = 0;
};

/// Test eraser with the same signature as Driver.cpp's side-table adapter.
static void EraseTestLease(void* context, std::uint32_t displayId)
{
    auto* lease = static_cast<TestLeaseState*>(context);
    lease->present = false;
    lease->erasedDisplayId = displayId;
}

/// Injects a post-arrival response-construction failure through the production cleanup helper.
static void TestPostArrivalResponseException()
{
    bool slotActive = false;
    TestLeaseState lease;
    try
    {
        // Arrival has published the slot before container-id/string response construction.
        slotActive = true;
        throw std::bad_alloc();
    }
    catch (const std::bad_alloc&)
    {
        ResolveIddOwnerAfterCreateFailure(
            true, slotActive, &lease, 100, &EraseTestLease);
    }
    Check(slotActive && lease.present && lease.erasedDisplayId == 0,
          "post-arrival response failure preserves compensation ownership");

    slotActive = false;
    lease = TestLeaseState{};
    try
    {
        throw std::bad_alloc();
    }
    catch (const std::bad_alloc&)
    {
        ResolveIddOwnerAfterCreateFailure(
            true, slotActive, &lease, 100, &EraseTestLease);
    }
    Check(!lease.present && lease.erasedDisplayId == 100,
          "a create failure without an active slot rolls back its lease");
}

/// Verifies PumpFrames around the new-frame event and the frame counters.
///
/// Covers the initial idle wait with no timer-driven retries, 1000 synthetic handoffs that
/// complete one frame each (printing latency percentiles), stop winning when signalled
/// together with a frame event, a busy chain draining its in-flight frame before stopping,
/// and acquire versus finish failures in the FrameStats snapshot.
static void TestPump()
{
    HANDLE stop = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    HANDLE ready = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    HANDLE done = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    Check(stop && ready && done, "create events");
    FrameStats stats;
    std::atomic<bool> stopping{false};
    std::atomic<unsigned> calls{0};
    std::atomic<bool> queued{false};
    std::atomic<std::uint64_t> completedAt{0};
    std::thread worker([&] {
        HRESULT hr = PumpFrames(stop, ready, stopping, stats,
            [&] { ++calls; return queued.exchange(false) ? S_OK : E_PENDING; },
            [&] { completedAt.store(FrameClock()); SetEvent(done); return S_OK; });
        Check(hr == S_OK, "idle stop");
    });
    // Wait for the worker thread to enter its first wait.
    for (int i = 0; i < 2000 && !stats.waits.load(); ++i)
    {
        Sleep(1);
    }
    Check(stats.waits.load() == 1, "initial acquisition");
    // Run the former idle timeout alongside the production loop on the same clock.
    HANDLE events[] = {ready, stop};
    unsigned retries = 0;
    const auto start = GetTickCount64();
    while (GetTickCount64() - start < 1000)
    {
        Check(WaitForMultipleObjects(2, events, FALSE, 16) == WAIT_TIMEOUT, "old wait timeout");
        ++retries;
    }
    Check(calls.load() == 1, "no timer retries while idle");
    std::printf("Idle retries in %llu ms: 16ms timer=%u, event loop=%u\n",
                GetTickCount64() - start, retries, calls.load() - 1);

    std::vector<std::uint64_t> latency;
    for (unsigned i = 0; i < 1000; ++i)
    {
        const auto signal = FrameClock();
        queued.store(true);
        SetEvent(ready);
        Check(WaitForSingleObject(done, 2000) == WAIT_OBJECT_0, "frame completed after signal");
        latency.push_back(completedAt.load() - signal);
    }
    stopping.store(true);
    SetEvent(stop);
    worker.join();
    Check(stats.Snapshot().frames == latency.size(), "one finish per success");
    std::sort(latency.begin(), latency.end());
    LARGE_INTEGER frequency;
    QueryPerformanceFrequency(&frequency);
    std::printf("Synthetic handoff, 1000 samples (us): p50=%.2f p95=%.2f p99=%.2f\n",
                latency[499] * 1e6 / frequency.QuadPart, latency[949] * 1e6 / frequency.QuadPart,
                latency[989] * 1e6 / frequency.QuadPart);

    stopping.store(false);
    SetEvent(ready);
    FrameStats race;
    Check(PumpFrames(stop, ready, stopping, race, [] { return E_PENDING; }, [] { return E_FAIL; }) == S_OK &&
          race.Snapshot().waits == 1, "simultaneously signaled stop wins");
    // Clear both events so the next case stops only through the stopping flag.
    ResetEvent(stop);
    ResetEvent(ready);
    unsigned count = 0;
    Check(PumpFrames(stop, ready, stopping, race,
        [&] { if (++count == 10000) stopping.store(true); return S_OK; },
        [] { return S_OK; }) == S_OK && race.Snapshot().frames == 10000, "busy stop finishes in-flight frame");
    stopping.store(false);
    Check(PumpFrames(stop, ready, stopping, race, [] { return E_FAIL; }, [] { return E_ABORT; }) == E_FAIL,
          "acquire failure");
    Check(PumpFrames(stop, ready, stopping, race, [] { return S_OK; }, [] { return E_ABORT; }) == E_ABORT &&
          race.Snapshot().frames == 10000, "finish failure not counted");
    CloseHandle(stop);
    CloseHandle(ready);
    CloseHandle(done);
}

/// Verifies JSON command parsing and ControlPipeServer connection handling.
///
/// Checks that `stats` rejects a missing or negative display_id, then starts a server on a
/// process-unique pipe and performs 25 sequential one-request connections, each confirming
/// that the response echoes request_id, op and the frame counters. The last iteration stops
/// the server with the client connection still open; the test then restarts it and stops it
/// while a connect is pending.
static void TestControlPipe()
{
    ControlCommand cmd;
    Check(!ParseControlLine(R"({"op":"stats"})", cmd), "stats needs an id");
    Check(!ParseControlLine(R"({"op":"stats","display_id":-1})", cmd), "reject negative id");
    Check(ParseControlLine(R"({"op":"capabilities","request_id":1})", cmd) &&
          cmd.kind == ControlCommand::Kind::Capabilities && cmd.display_id == 0,
          "capabilities defaults to display id zero");
    Check(ParseControlLine(R"({"op":"capabilities","request_id":1,"display_id":0})", cmd),
          "capabilities accepts explicit zero");
    for (const auto line : {
             R"({"op":"capabilities","request_id":1,"display_id":-1})",
             R"({"op":"capabilities","request_id":1,"display_id":1})",
             R"({"op":"capabilities","request_id":1,"display_id":"0"})",
             R"({"op":"capabilities","request_id":1,"display_id":true})",
             R"({"op":"capabilities","request_id":1,"display_id":4294967296})",
         })
    {
        Check(!ParseControlLine(line, cmd), "reject invalid capabilities display id");
    }
    const auto name = LR"(\\.\pipe\PrismaDeskIddTests-)" + std::to_wstring(GetCurrentProcessId());
    ControlPipeServer server(name);
    FrameStats stats;
    // Record one reused assignment, one completed frame and one failure to observe in stats.
    stats.Assigned(true);
    stats.Completed(0);
    stats.Failed(E_FAIL);
    // Handler checks the parsed command fields and returns the snapshot prepared above.
    auto handler = [&](const ControlCommand& command)
    {
        Check(command.kind == ControlCommand::Kind::Stats && command.display_id == 51, "parse stats");
        ControlResponse reply;
        reply.ok = true;
        reply.stats = stats.Snapshot();
        return reply;
    };
    Check(server.Start(handler), "pipe start");
    Sleep(350); // idle longer than three former connect timeouts
    // Reconnect for every request, as one-command clients do, while the server stays up.
    for (int i = 0; i < 25; ++i)
    {
        HANDLE client = INVALID_HANDLE_VALUE;
        for (int n = 0; n < 200 && client == INVALID_HANDLE_VALUE; ++n)
        {
            client = CreateFileW(name.c_str(), GENERIC_READ | GENERIC_WRITE, 0, nullptr, OPEN_EXISTING, 0, nullptr);
            if (client == INVALID_HANDLE_VALUE) Sleep(5);
        }
        Check(client != INVALID_HANDLE_VALUE, "test pipe open");
        const std::string request = "{\"op\":\"stats\",\"display_id\":51,\"request_id\":987}\n";
        DWORD bytes = 0;
        Check(WriteFile(client, request.data(), static_cast<DWORD>(request.size()), &bytes, nullptr) &&
              bytes == request.size(), "stats request");
        char buf[2048];
        Check(ReadFile(client, buf, sizeof(buf), &bytes, nullptr) && bytes > 0, "stats response");
        const std::string response(buf, bytes);
        for (auto field : {"\"request_id\":987", "\"op\":\"stats\"", "\"frames\":1", "\"failures\":1",
                           "\"device_reuses\":1", "\"ok\":true", "}}\n"})
        {
            Check(response.find(field) != std::string::npos, field);
        }
        if (i == 24) server.Stop(); // pending read
        CloseHandle(client);
    }
    // Restart and stop with no client connected so shutdown covers a pending connect.
    Check(server.Start(handler), "pipe restart");
    Sleep(50);
    server.Stop(); // pending connect
    std::puts("Pipe: 25 reconnects, stats, stop and restart passed");
}

/// Creates four RenderDevice handles either independently or through RenderDevicePool.
///
/// When share is true every Acquire must reuse the same pooled device; otherwise each entry
/// is a distinct initialized D3D11 device. Fails the test on any creation error or when the
/// expected sharing state is not observed.
static auto CreateFour(LUID luid, bool share)
{
    std::array<std::shared_ptr<RenderDevice>, 4> live;
    RenderDevicePool pool;
    for (auto& monitor : live)
    {
        if (share)
        {
            bool reused;
            Check(SUCCEEDED(pool.Acquire(luid, monitor, reused)), "pooled device");
        }
        else
        {
            monitor = std::make_shared<RenderDevice>(luid);
            Check(SUCCEEDED(monitor->Init()), "independent device");
        }
    }
    Check((live.front() == live.back()) == share, "expected device count");
    return live;
}

/// Returns the process's private memory usage in MiB from GetProcessMemoryInfo.
///
/// Fails the test when the query fails.
static double PrivateMiB()
{
    PROCESS_MEMORY_COUNTERS_EX memory{};
    Check(GetProcessMemoryInfo(GetCurrentProcess(), reinterpret_cast<PROCESS_MEMORY_COUNTERS*>(&memory),
                               sizeof(memory)) != FALSE, "process memory");
    return memory.PrivateUsage / 1048576.0;
}

/// Exercises RenderDevicePool sharing and measures device memory or creation time.
///
/// Uses the first adapter returned by IDXGIFactory1::EnumAdapters1. In "--independent" or
/// "--pooled" mode it creates four devices of that kind, measures the process private-memory
/// and DXGI local-memory deltas after a short sleep, prints them and returns. In any other
/// mode (for example "--gpu") it verifies that eight concurrent Acquire calls on one LUID
/// reuse a single device, that another LUID gets another device, that a retired device is
/// replaced, and that the pool retains no strong reference, then prints median init times
/// for four outputs, shared versus independent.
static void TestDevices(const std::string& mode)
{
    ComPtr<IDXGIFactory1> factory;
    Check(SUCCEEDED(CreateDXGIFactory1(IID_PPV_ARGS(&factory))), "DXGI factory");
    ComPtr<IDXGIAdapter1> adapter;
    DXGI_ADAPTER_DESC1 desc{};
    Check(SUCCEEDED(factory->EnumAdapters1(0, &adapter)) && SUCCEEDED(adapter->GetDesc1(&desc)), "DXGI adapter");
    if (mode == "--independent" || mode == "--pooled")
    {
        // Run each case in a fresh process. Measure device overhead only, without
        // desktop images, IddCx swap chains or encoder buffers.
        ComPtr<IDXGIAdapter3> ext;
        Check(SUCCEEDED(adapter.As(&ext)), "DXGI 1.4 adapter");
        auto localMiB = [&] {
            DXGI_QUERY_VIDEO_MEMORY_INFO info{};
            Check(SUCCEEDED(ext->QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &info)), "local GPU memory");
            return info.CurrentUsage / 1048576.0;
        };
        const double localBefore = localMiB();
        const double privateBefore = PrivateMiB();
        auto live = CreateFour(desc.AdapterLuid, mode == "--pooled");
        Sleep(70);
        std::printf("%s %zu outputs: private=%.3f MiB, GPU local=%.3f MiB\n",
                    mode.c_str(), live.size(), PrivateMiB() - privateBefore, localMiB() - localBefore);
        return;
    }
    RenderDevicePool pool;
    std::shared_ptr<RenderDevice> base;
    bool reused;
    Check(SUCCEEDED(pool.Acquire(desc.AdapterLuid, base, reused)) && !reused, "device create");
    // Concurrent users on the same adapter LUID must all receive the same pooled device.
    std::vector<std::thread> workers;
    for (int i = 0; i < 8; ++i)
    {
        workers.emplace_back([&] {
            bool hit;
            std::shared_ptr<RenderDevice> next;
            Check(SUCCEEDED(pool.Acquire(desc.AdapterLuid, next, hit)) && hit && next == base, "same GPU reuse");
        });
    }
    for (auto& worker : workers) worker.join();
    // A different adapter LUID must never reuse the existing device.
    LUID other = desc.AdapterLuid;
    other.HighPart ^= 1;
    std::shared_ptr<RenderDevice> next;
    pool.Acquire(other, next, reused);
    Check(!reused && next != base, "different LUID");
    // Marking the shared device retired forces the next Acquire to build a replacement.
    base->retired.store(true);
    Check(SUCCEEDED(pool.Acquire(desc.AdapterLuid, next, reused)) && !reused && next != base, "replace retired device");
    std::weak_ptr<RenderDevice> weak = next;
    next.reset();
    Check(weak.expired(), "no idle device held");
    std::printf("D3D11 vendor=0x%04x: 8 concurrent users reused one device, retirement passed\n", desc.VendorId);

    // Alternate creation order on a warmed-up GPU. Keep all four references alive
    // through the measurement, just like four simultaneous monitor assignments.
    base.reset();
    LARGE_INTEGER frequency;
    QueryPerformanceFrequency(&frequency);
    std::array<std::uint64_t, 7> independent{}, pooled{};
    for (size_t i = 0; i < pooled.size(); ++i)
    {
        for (bool share : {i % 2 == 0, i % 2 != 0})
        {
            const auto start = FrameClock();
            const auto live = CreateFour(desc.AdapterLuid, share);
            (share ? pooled : independent)[i] = FrameClock() - start;
        }
    }
    std::sort(independent.begin(), independent.end());
    std::sort(pooled.begin(), pooled.end());
    std::printf("D3D11 init for 4 outputs, median of 7 (ms): independent=%.2f, pooled=%.2f\n",
                independent[3] * 1000.0 / frequency.QuadPart, pooled[3] * 1000.0 / frequency.QuadPart);
}

/// Verifies reclaim_orphans parsing and strict host lease PID decoding.
static void TestReclaimOrphansParsing()
{
    ControlCommand cmd;
    Check(ParseControlLine(R"({"op":"reclaim_orphans","request_id":90})", cmd) &&
              cmd.kind == ControlCommand::Kind::ReclaimOrphans && cmd.display_id == 0,
          "parse reclaim_orphans without display_id");
    Check(ParseControlLine(R"({"op":"reclaim_orphans","request_id":91,"display_id":0})", cmd) &&
              cmd.kind == ControlCommand::Kind::ReclaimOrphans,
          "parse reclaim_orphans with zero display_id");
    Check(!ParseControlLine(R"({"op":"reclaim_orphans","request_id":92,"display_id":100})", cmd),
          "reclaim_orphans rejects non-zero display_id");

    std::uint32_t pid = 0;
    Check(ParseOwnerTokenPid("1a2b-18a123456-1", pid) && pid == 0x1a2b,
          "valid host lease token parses owner PID");
    Check(!ParseOwnerTokenPid("session-a", pid), "test lease token ignored");
    Check(!ParseOwnerTokenPid("0-18a123456-1", pid), "zero PID rejected");
    Check(!ParseOwnerTokenPid("12-34-zz", pid), "non-hex segment rejected");
    Check(!ParseOwnerTokenPid("12-34", pid), "two-segment token rejected");
    Check(!ParseOwnerTokenPid("12-34-56-78", pid), "four-segment token rejected");
}

/// Runs the default pump and control pipe tests, or one RenderDevice test mode.
///
/// With no arguments it runs TestPump then TestControlPipe. Otherwise argv[1] is passed to
/// TestDevices ("--gpu", "--independent" or "--pooled").
int main(int argc, char** argv)
{
    if (argc == 1)
    {
        TestPump();
        TestOwnershipCommands();
        TestResizeOwnershipCommands();
        TestReclaimOrphansParsing();
        TestPostArrivalResponseException();
        TestControlPipe();
    }
    else
    {
        TestDevices(argv[1]);
    }
}
