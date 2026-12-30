#pragma once

/**
 * @file Driver.h
 * @brief Declares the IDD device and monitor contexts, swap-chain processor and per-slot
 *        monitor bookkeeping for the PrismaDesk indirect display driver.
 *
 * IndirectDeviceContext owns the IddCx adapter, the connector slot table and the duplex
 * control pipe server, and serializes commands and slot state with its critical section.
 * IndirectMonitorContext lives in each IDDCX_MONITOR object context and owns the
 * SwapChainProcessor thread for the swap chain IddCx assigns to that monitor. Control pipe
 * commands run on the ControlPipeServer worker thread, while IddCx and WDF callbacks run on
 * framework threads; all entry points perform work that requires PASSIVE_LEVEL.
 */

#ifndef NOMINMAX
#define NOMINMAX
#endif

#include <windows.h>
#include <bugcodes.h>
#include <wudfwdm.h>
#include <wdf.h>
#include <iddcx.h>

#include <avrt.h>
#include <wrl.h>

#include <memory>
#include <vector>

#include "ControlPipe.h"
#include "RenderDevice.h"

namespace Microsoft
{
namespace WRL
{
namespace Wrappers
{
/// RAII wrapper for a raw thread handle returned by CreateThread.
typedef HandleT<HandleTraits::HANDLENullTraits> Thread;
}
} // namespace WRL
} // namespace Microsoft

namespace PrismaDeskIdd
{
/// Describes one virtual monitor requested over the PrismaDeskIddControl pipe.
///
/// Created by HandleCreate() (or the headless bootstrap) and shared with the monitor context
/// so the IddCx mode callbacks can report its single geometry. Published configs are replaced
/// with new shared_ptr instances rather than mutated while a monitor is active; resize and
/// repeated create copy the slot config before editing.
struct MonitorConfig
{
    /// Logical PrismaDesk display identifier from the control command, matched to one slot.
    UINT DisplayId = 0;
    /// Active and total width in pixels of the single mode reported to IddCx.
    UINT Width = 1920;
    /// Active and total height in pixels of the single mode reported to IddCx.
    UINT Height = 1080;
    /// Vertical refresh rate in Hz reported for the mode.
    UINT RefreshHz = 60;
    /// Requested DPI scale percentage, clamped to 100..400 and logged with the arrival.
    UINT DpiScalePercent = 100;
    /// HDR flag from the create command; stored with the config and not otherwise consumed.
    bool Hdr = false;
    /// Sandbox window-isolation flag from the create command; stored and logged at arrival.
    bool Sandbox = false;
    /// True when the headless bootstrap created this monitor; preserved across repeated creates.
    bool AutoCreated = false;
    /// Stable monitor container GUID derived from DisplayId; passed to IddCxMonitorCreate.
    GUID ContainerId = {};
};

/// Drives one IddCx swap chain on a dedicated processing thread.
///
/// Each assigned swap chain gets its own processor, RenderDevice reference and new-frame
/// event. The thread binds the device with IddCxSwapChainSetDevice and loops over
/// IddCxSwapChainReleaseAndAcquireBuffer / IddCxSwapChainFinishedProcessingFrame, releasing
/// every acquired surface immediately. Desktop Duplication observes the desktop composed onto
/// this output, so the driver only has to keep the swap chain flowing and never reads back
/// pixels. The processor owns and deletes the IDDCX_SWAPCHAIN object on the processing thread
/// once the loop ends; the destructor signals termination, joins that thread and releases the
/// device reference. The referenced FrameStats must outlive the processor.
class SwapChainProcessor
{
public:
    /// Creates the termination event and starts the processing thread holding device.
    ///
    /// Takes ownership of hSwapChain; newFrameEvent is IddCx's auto-reset new-surface event
    /// and is borrowed, not closed. stats is referenced and must outlive the processor.
    /// IsValid() reports whether both the event and the thread were created.
    SwapChainProcessor(IDDCX_SWAPCHAIN hSwapChain, std::shared_ptr<RenderDevice> device,
                       HANDLE newFrameEvent, FrameStats& stats);
    /// Signals the termination event, waits for the processing thread to exit and lets the
    /// WRL wrappers close the thread and event handles.
    ~SwapChainProcessor();

    /// Returns true when construction created both the event and the processing thread.
    bool IsValid() const
    {
        return m_valid;
    }

private:
    /// Static thread entry point that calls Run() on the SwapChainProcessor in Argument.
    static DWORD CALLBACK RunThread(LPVOID Argument);

    /// Thread body: registers with MMCSS, runs RunCore(), records failures, deletes the
    /// swap-chain object and releases the device reference.
    void Run();
    /// Binds m_Device to m_hSwapChain and pumps frames until stopped or failed.
    HRESULT RunCore();

    /// IddCx swap-chain handle owned by this processor; deleted in Run() with WdfObjectDelete.
    IDDCX_SWAPCHAIN m_hSwapChain;
    /// Pooled device bound to the swap chain; kept alive until Run() finishes.
    std::shared_ptr<RenderDevice> m_Device;
    /// Counters owned by the monitor slot; referenced, never copied.
    FrameStats& m_Stats;
    /// Auto-reset new-surface event supplied by IddCx; borrowed for the thread's lifetime.
    HANDLE m_hAvailableBufferEvent;
    /// Processing thread handle; joined by ~SwapChainProcessor.
    Microsoft::WRL::Wrappers::Thread m_hThread;
    /// Manual-reset event that asks the processing thread to stop.
    Microsoft::WRL::Wrappers::Event m_hTerminateEvent;
    /// Set by the destructor before signaling m_hTerminateEvent so intentional stops are not
    /// recorded as failures.
    std::atomic<bool> m_Stopping{false};
    /// True when construction created the event and started the processing thread.
    bool m_valid = false;
};

/// Per-monitor context stored in the WDF object context of an IDDCX_MONITOR.
///
/// Holds the shared MonitorConfig read by the mode callbacks, a reference to the adapter's
/// RenderDevicePool and the per-arrival FrameStats. IddMonitorCleanup deletes the context when
/// the IddCx monitor object is destroyed, which joins and destroys any active
/// SwapChainProcessor before the shared stats are released.
class IndirectMonitorContext
{
public:
    /// Stores config, the adapter-wide device pool and the stats shared with swap chains.
    IndirectMonitorContext(std::shared_ptr<MonitorConfig> config, RenderDevicePool& devices,
                           std::shared_ptr<FrameStats> stats);

    /// Returns the shared configuration that describes the monitor's single mode.
    const std::shared_ptr<MonitorConfig>& Config() const
    {
        return m_Config;
    }

    /// Starts processing the swap chain IddCx assigned to this monitor.
    ///
    /// Destroys any previous processor first, acquires a RenderDevice for RenderAdapter from
    /// the adapter pool (reusing one when possible), and starts a SwapChainProcessor that
    /// takes ownership of SwapChain. Returns false when device creation or thread creation
    /// fails or an exception is thrown, recording the failure in the shared FrameStats. On
    /// false the caller deletes the swap-chain object.
    bool AssignSwapChain(IDDCX_SWAPCHAIN SwapChain, LUID RenderAdapter, HANDLE NewFrameEvent);
    /// Destroys the current processor, signaling its thread to stop, joining it and releasing
    /// the device reference. If a processor was active, its Run() has deleted the swap-chain
    /// object by the time this returns.
    void UnassignSwapChain();

private:
    /// Configuration reported by the mode callbacks; shared with the device slot.
    std::shared_ptr<MonitorConfig> m_Config;
    /// Device pool owned by IndirectDeviceContext; outlives all monitor contexts.
    RenderDevicePool& m_Devices;
    /// Frame counters shared with the slot and the active swap-chain thread.
    std::shared_ptr<FrameStats> m_Stats;
    /// Current swap-chain processor; destroyed and joined before m_Stats is released.
    std::unique_ptr<SwapChainProcessor> m_ProcessingThread;
};

/// One reusable connector slot in IndirectDeviceContext's monitor table.
///
/// A slot's index in the vector is passed to IddCxMonitorCreate as ConnectorIndex and stays
/// valid for the adapter's lifetime because slots are cleared in place and never erased.
struct MonitorSlot
{
    /// True while the slot is allocated to a monitor (including during replacement).
    bool InUse = false;
    /// True while an IDDCX_MONITOR created for this slot has not departed.
    bool HasMonitor = false;
    /// Configuration of the monitor currently associated with the slot.
    std::shared_ptr<MonitorConfig> Config;
    /// Stats shared with the monitor context and any active swap-chain processor.
    std::shared_ptr<FrameStats> Stats;
    /// IddCx monitor object handle while HasMonitor is true; cleared when it departs.
    IDDCX_MONITOR Monitor = nullptr;
    /// True once IddCxMonitorArrival returned the OS identity below.
    bool HasOsIdentity = false;
    /// OS adapter LUID from IDARG_OUT_MONITORARRIVAL::OsAdapterLuid.
    LUID OsAdapterLuid = {};
    /// OS target id from IDARG_OUT_MONITORARRIVAL::OsTargetId.
    UINT OsTargetId = 0;
};

/// Owns the IddCx adapter, the dynamic connector slot table and the control pipe server.
///
/// One instance is created per WDF device in IddDeviceAdd and stored in the device's WDF
/// context. m_Lock serializes slot-table mutations and control commands; ApplyCommand runs on
/// the ControlPipeServer worker thread and holds m_Lock while calling IddCx to create, arrive,
/// depart or replace monitors. WDF and IddCx callbacks synchronize with commands through the
/// same lock and the m_ShuttingDown flag.
class IndirectDeviceContext
{
public:
    /// Maximum number of virtual monitor connectors this adapter exposes.
    ///
    /// IddCx requires a finite connector namespace, and the slot index is passed as the
    /// monitor's ConnectorIndex. IddCxAdapterInitAsync fails with STATUS_INVALID_PARAMETER
    /// when MaxMonitorsSupported exceeds 16 (observed on IddCx.dll 10.0.26100.9818).
    /// This is a deliberate driver resource budget, not a claim
    /// that Windows or every render GPU can sustain 16 arbitrary modes: each active monitor
    /// has its own swap chain and processing thread, and creation can fail earlier.
    static constexpr UINT kMaxMonitors = 16;

    /// Initializes m_Lock, stores the WDF device handle and leaves the adapter uninitialized.
    explicit IndirectDeviceContext(WDFDEVICE WdfDevice);
    /// Calls Shutdown() and deletes m_Lock when it was initialized.
    ~IndirectDeviceContext();
    /// Starts asynchronous IddCx adapter creation with this driver's endpoint capabilities.
    ///
    /// Stores the adapter object and a back-pointer to this context on success. Returns
    /// STATUS_SUCCESS when an adapter already exists, STATUS_DEVICE_NOT_READY when shutdown
    /// has begun, or the IddCxAdapterInitAsync status. Completion arrives later through
    /// EvtIddCxAdapterInitFinished -> FinishInit().
    NTSTATUS InitAdapter();
    /// Marks the adapter ready, creates the headless bootstrap monitor if needed, and starts
    /// the control pipe.
    ///
    /// Called from IddAdapterInitFinished after a successful adapter initialization. The
    /// bootstrap monitor is created before the pipe opens so an early host command cannot
    /// race the one-time headless default; exceptions are caught and logged.
    void FinishInit();
    /// Handles entry to D0: creates the adapter on first entry, or restarts the control pipe
    /// when the adapter already exists and is ready.
    ///
    /// Returns STATUS_DEVICE_NOT_READY while shutting down, otherwise STATUS_SUCCESS or the
    /// InitAdapter() status.
    NTSTATUS OnD0Entry();
    /// Handles exit from D0 by stopping the control pipe server; the adapter and slot table
    /// remain intact for a later D0 entry.
    void OnD0Exit();
    /// Stops the control pipe and releases all slot and adapter bookkeeping.
    ///
    /// Idempotent and callable from both IddDeviceCleanup and the destructor. WDF has already
    /// run child adapter/monitor cleanup callbacks by the time this runs, so only bookkeeping
    /// is cleared and IDDCX monitor handles are not touched.
    void Shutdown();

private:
    /// Starts the control pipe server if this instance is the process-wide pipe owner.
    ///
    /// Requires m_Lock to be held. Returns without starting unless the adapter is ready, the
    /// pipe is not running and shutdown has not begun. Claims g_pipeOwnerAssigned with an
    /// interlocked exchange before Start() and releases it again if Start() fails or throws.
    void StartControlChannelLocked();
    /// Stops a running control pipe server and releases the global pipe ownership claim.
    ///
    /// Stops the server outside m_Lock so joining the pipe worker cannot deadlock with a
    /// command waiting on m_Lock.
    void StopControlChannel();
    /// Handles one control command under m_Lock and builds the response envelope.
    ///
    /// Dispatches create, resize, remove, capabilities and stats; unknown kinds return
    /// unsupported_operation and exceptions return internal_error. Every response echoes
    /// request_id, op, display_id, max_monitors and active_monitors even on failure.
    /// autoCreated is true for the headless bootstrap create.
    ControlResponse ApplyCommand(const ControlCommand& command, bool autoCreated = false);
    /// Validates geometry and creates or updates the monitor slot for command.display_id.
    ///
    /// A repeated create with unchanged geometry refreshes flags and DPI and returns the
    /// existing identity; a geometry change or missing monitor goes through
    /// ReplaceMonitorInSlot(), and a new display_id allocates a free connector slot or fails
    /// with monitor_limit.
    ControlResponse HandleCreate(const ControlCommand& command, bool autoCreated);
    /// Resizes the existing monitor with command.display_id, returning display_not_found for
    /// unknown ids.
    ///
    /// Unchanged geometry only updates DpiScalePercent and reports monitor_not_arrived when
    /// no monitor is present; otherwise the new configuration is applied through
    /// ReplaceMonitorInSlot().
    ControlResponse HandleResize(const ControlCommand& command);
    /// Departs and clears the slot for command.display_id.
    ///
    /// The slot is cleared even when IddCxMonitorDeparture reports failure because the call
    /// consumes the monitor object; ok is true only when departure succeeded.
    ControlResponse HandleRemove(const ControlCommand& command);
    /// Departs and clears non-auto-created slots whose host lease PID has already exited.
    ControlResponse HandleReclaimOrphans();
    /// Creates, arrives and publishes a monitor in the given slot index.
    ///
    /// Installs config as the pending config for callbacks raised during IddCxMonitorCreate,
    /// allocates the monitor context with its FrameStats, and records the OS identity returned
    /// by IddCxMonitorArrival. On failure clears the slot (deleting any partially created
    /// monitor object) and returns a stable error code.
    ControlResponse CreateMonitorInSlot(UINT slotIndex, const std::shared_ptr<MonitorConfig>& config);
    /// Replaces the monitor in a slot by departing the old one and creating a new one.
    ///
    /// If the replacement fails and a monitor previously existed, attempts to restore
    /// previousConfig in the same slot; the response still reports the original failure with
    /// ok=false and stripped identity fields because the requested mode was not applied.
    ControlResponse ReplaceMonitorInSlot(UINT slotIndex, const std::shared_ptr<MonitorConfig>& config);
    /// Departs the slot's monitor, if any, and clears the handle flags.
    ///
    /// Leaves InUse, Config and Stats untouched for the caller. IddCxMonitorDeparture
    /// consumes the IDDCX_MONITOR object even on error, so the handle is never deleted or
    /// reused afterwards. Returns false only when departure returned a failure.
    bool RemoveMonitorFromSlot(UINT slotIndex);
    /// Resets every field of a slot except its position in m_Slots, preserving the
    /// ConnectorIndex binding for reuse. Out-of-range indices are ignored.
    void ClearSlot(UINT slotIndex);
    /// Returns the index of the in-use slot whose config has the given display_id, or -1.
    int FindSlotByDisplayId(UINT displayId) const;
    /// Returns an unused slot index, appending a new slot up to kMaxMonitors, or -1 when the
    /// budget is exhausted. Slots are never erased so indices stay stable ConnectorIndexes.
    int AllocateSlot();
    /// Returns the number of slots currently marked InUse.
    UINT ActiveMonitorCount() const;
    /// Adds connector_index, container_id and, when the monitor has arrived, the OS identity
    /// to response.
    ///
    /// Out-of-range indices leave response unchanged; OS identity fields are omitted until
    /// IddCxMonitorArrival has succeeded.
    void FillMonitorIdentity(ControlResponse& response, UINT slotIndex) const;
    /// Enumerates DXGI adapters and outputs to count existing display outputs and choose a
    /// render-adapter hint.
    ///
    /// outputCount receives the number of outputs enumerated across adapters. Returns false
    /// when DXGI enumeration itself fails, including EnumOutputs failures where the count is
    /// unknown, so callers never treat an unknown count as headless. When more than one
    /// hardware adapter exists and exactly one is NVIDIA, sets the render adapter hint before
    /// the first arrival if the IddCx function is available.
    bool ProbeAdapters(UINT& outputCount);
    /// Creates a 1920x1080@60 auto-created monitor with display_id 0 when no display outputs
    /// exist.
    ///
    /// Does nothing when output enumeration fails or any output exists; runs before the
    /// control pipe starts.
    void EnsureDefaultMonitorIfHeadless();

    /// WDF device handle passed to IddCxAdapterInitAsync; owned by the framework.
    WDFDEVICE m_WdfDevice;
    /// IddCx adapter object created by IddCxAdapterInitAsync; cleared during Shutdown().
    IDDCX_ADAPTER m_Adapter;
    /// Pool of D3D11 devices shared by this adapter's monitor swap chains.
    RenderDevicePool m_Devices;
    /// Duplex control pipe server; started when the adapter is ready and stopped on D0 exit
    /// or shutdown.
    ControlPipeServer m_PipeServer;
    /// Serializes the slot table, adapter readiness, pipe flags and shutdown state.
    CRITICAL_SECTION m_Lock;
    /// True while m_Lock has been initialized and may be entered or deleted.
    bool m_LockInitialized = false;
    /// True after IddCxAdapterInitFinished reports success; required before commands run.
    bool m_AdapterReady = false;
    /// True while m_PipeServer has been started by StartControlChannelLocked().
    bool m_PipeStarted = false;
    /// True while this context holds the process-wide g_pipeOwnerAssigned claim.
    bool m_OwnsPipe = false;
    /// Set once by Shutdown(); rejects new commands, adapter init and pipe starts.
    bool m_ShuttingDown = false;
    /// Connector slot table indexed by ConnectorIndex; grows to kMaxMonitors at most and
    /// entries are cleared in place.
    std::vector<MonitorSlot> m_Slots;
};
} // namespace PrismaDeskIdd
