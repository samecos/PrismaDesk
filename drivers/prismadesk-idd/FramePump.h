#pragma once

/**
 * @file FramePump.h
 * @brief Defines per-arrival swap-chain frame counters and the shared frame pump loop.
 *
 * FrameStats is allocated once per monitor arrival and shared with every swap chain assigned
 * to that monitor. The processing thread updates counters with relaxed atomic operations and
 * the control pipe reads a best-effort snapshot without taking any lock; no code here logs,
 * allocates or acquires driver locks per frame. PumpFrames runs on the swap-chain processing
 * thread and waits on kernel events, so it requires PASSIVE_LEVEL.
 */

#include <windows.h>

#include <atomic>
#include <cstdint>

namespace PrismaDeskIdd
{
/// Lock-free snapshot of one monitor's frame statistics.
///
/// One set of counters exists per arrival, shared by subsequent swap chains on that monitor.
/// The control pipe reads a best-effort snapshot whose fields are not taken at one instant.
struct FrameSnapshot
{
    /// QPC timestamp captured when the owning FrameStats was constructed.
    std::uint64_t arrivalQpc;

    /// Number of swap-chain assignments recorded for the monitor.
    std::uint64_t assignments;

    /// Subset of assignments that reused an existing pooled RenderDevice.
    std::uint64_t deviceReuses;

    /// Number of frames acquired, finished and recorded successfully.
    std::uint64_t frames;

    /// Number of acquisitions that returned E_PENDING and waited on an event.
    std::uint64_t waits;

    /// Total time in microseconds spent processing successful frames.
    std::uint64_t processingUs;

    /// Number of frames whose processing time exceeded 250 microseconds.
    std::uint64_t over250Us;

    /// Number of failures recorded through FrameStats::Failed().
    std::uint64_t failures;

    /// Most recently recorded failing HRESULT, or S_OK when none was recorded.
    HRESULT lastFailure;

    /// True while the frame pump is actively processing.
    bool running;
};

/// Returns the current QueryPerformanceCounter value in ticks.
///
/// The failure return of QueryPerformanceCounter is not checked; the value is only used for
/// elapsed-time deltas on the same machine.
inline std::uint64_t FrameClock()
{
    LARGE_INTEGER now;
    QueryPerformanceCounter(&now);
    return now.QuadPart;
}

/// Lock-free counters for one monitor's swap-chain processing.
///
/// All mutators use relaxed atomic operations, so Snapshot() is a best-effort view whose
/// fields may come from slightly different moments; it is intended for periodic stats
/// commands, not synchronization. The control pipe may call Snapshot() concurrently with the
/// swap-chain processing thread.
class FrameStats
{
public:
    /// Queries the QPC frequency and captures the arrival timestamp.
    ///
    /// The arrival timestamp is taken by the in-class initializer of m_arrivalQpc before the
    /// constructor body runs.
    FrameStats()
    {
        LARGE_INTEGER frequency;
        QueryPerformanceFrequency(&frequency);
        m_frequency = frequency.QuadPart;
    }

    /// Records one swap-chain assignment and whether it reused a pooled device.
    void Assigned(bool reused)
    {
        m_assignments.fetch_add(1, std::memory_order_relaxed);
        if (reused)
        {
            m_deviceReuses.fetch_add(1, std::memory_order_relaxed);
        }
    }

    /// Records a failure HRESULT and increments the failure count.
    ///
    /// Called during swap-chain assignment and from the processing thread when RunCore fails;
    /// lastFailure is stored before the count is incremented, both with relaxed ordering.
    void Failed(HRESULT hr)
    {
        m_lastFailure.store(hr, std::memory_order_relaxed);
        m_failures.fetch_add(1, std::memory_order_relaxed);
    }

    /// Records one successful frame and its elapsed QPC ticks.
    ///
    /// Adds ticks to the running total, increments the slow-frame count when the frame took
    /// more than 250 microseconds, and increments the frame count.
    void Completed(std::uint64_t ticks)
    {
        m_ticks.fetch_add(ticks, std::memory_order_relaxed);
        // m_frequency ticks equal one second, so m_frequency / 4000 equals 250 microseconds.
        if (ticks > m_frequency / 4000)
        {
            m_over250Us.fetch_add(1, std::memory_order_relaxed);
        }
        m_frames.fetch_add(1, std::memory_order_relaxed);
    }

    /// Returns a best-effort snapshot of all counters with ticks converted to microseconds.
    ///
    /// Tick conversion splits whole seconds from the remainder before multiplying so large
    /// totals do not overflow 64-bit integers. Counters are loaded one at a time with default
    /// atomic ordering, so the fields are not taken at a single instant.
    FrameSnapshot Snapshot() const
    {
        const auto ticks = m_ticks.load(std::memory_order_relaxed);
        const auto us = ticks / m_frequency * 1000000 + (ticks % m_frequency) * 1000000 / m_frequency;
        return {m_arrivalQpc, m_assignments.load(), m_deviceReuses.load(), m_frames.load(),
                waits.load(), us, m_over250Us.load(), m_failures.load(), m_lastFailure.load(), running.load()};
    }

    /// True while the pump is active: set before PumpFrames starts and cleared after RunCore
    /// returns.
    std::atomic<bool> running{false};

    /// Count of E_PENDING waits performed by PumpFrames.
    std::atomic<std::uint64_t> waits{0};

private:
    /// QPC timestamp of construction; immutable after initialization.
    const std::uint64_t m_arrivalQpc = FrameClock();

    /// QPC ticks per second used to convert elapsed ticks to microseconds.
    std::uint64_t m_frequency;

    /// Total swap-chain assignments recorded by Assigned().
    std::atomic<std::uint64_t> m_assignments{0};

    /// Assignments that reused a pooled D3D11 device.
    std::atomic<std::uint64_t> m_deviceReuses{0};

    /// Total successfully processed frames.
    std::atomic<std::uint64_t> m_frames{0};

    /// Accumulated QPC ticks spent in successful acquire/finish pairs.
    std::atomic<std::uint64_t> m_ticks{0};

    /// Frames whose processing time exceeded 250 microseconds.
    std::atomic<std::uint64_t> m_over250Us{0};

    /// Total failures recorded through Failed().
    std::atomic<std::uint64_t> m_failures{0};

    /// Most recent failing HRESULT recorded through Failed(), or S_OK.
    std::atomic<HRESULT> m_lastFailure{S_OK};
};

/// Runs the IddCx swap-chain acquire/finish loop until stopped or failed.
///
/// acquire is called first and returns the result of acquiring a buffer; finish is called only
/// after a successful acquire and returns the result of completing that frame. The loop drains
/// immediately: a successful frame records its elapsed time and acquires again. Only E_PENDING
/// waits on [stop, available] in that order: WAIT_OBJECT_0 (stop) returns S_OK,
/// WAIT_OBJECT_0 + 1 (the auto-reset new-surface event) loops back to acquire, and any other
/// wait result is returned as HRESULT_FROM_WIN32 or E_UNEXPECTED. Errors from acquire or
/// finish are returned as-is. The stopping flag is checked between frames so a continuously
/// busy chain observes shutdown without a kernel wait, and a successful acquire is always
/// finished even if unassignment raced with it.
template<class Acquire, class Finish>
HRESULT PumpFrames(HANDLE stop, HANDLE available, const std::atomic<bool>& stopping,
                   FrameStats& stats, Acquire acquire, Finish finish)
{
    HANDLE events[] = {stop, available};
    // A continuously busy chain may never reach E_PENDING. Check the stop flag
    // between frames as well, without a kernel transition on every acquisition.
    while (!stopping.load(std::memory_order_relaxed))
    {
        const auto start = FrameClock();
        HRESULT hr = acquire();
        if (hr == E_PENDING)
        {
            stats.waits.fetch_add(1, std::memory_order_relaxed);
            const DWORD result = WaitForMultipleObjects(ARRAYSIZE(events), events, FALSE, INFINITE);
            if (result == WAIT_OBJECT_0)
            {
                return S_OK;
            }
            if (result != WAIT_OBJECT_0 + 1)
            {
                return result == WAIT_FAILED ? HRESULT_FROM_WIN32(GetLastError()) : E_UNEXPECTED;
            }
            continue;
        }
        if (FAILED(hr))
        {
            return hr;
        }
        // Always finish a successful acquire, even if unassignment raced with it.
        hr = finish();
        if (FAILED(hr))
        {
            return hr;
        }
        stats.Completed(FrameClock() - start);
    }
    return S_OK;
}
} // namespace PrismaDeskIdd
