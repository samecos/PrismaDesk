/**
 * @file Driver.cpp
 * @brief Implements the PrismaDesk IddCx driver: swap-chain processing, monitor contexts,
 *        control command handlers and the WDF/IddCx callbacks and entry points.
 *
 * The control pipe worker thread enters IndirectDeviceContext::ApplyCommand, which holds the
 * device critical section while it mutates the slot table and calls IddCx monitor create,
 * arrival and departure. WDF and IddCx lifecycle callbacks run at PASSIVE_LEVEL and
 * synchronize through the same lock and shutdown flag. Each assigned swap chain runs its own
 * processing thread that pumps frames without taking the device lock. Global SRWLOCKs
 * serialize monitor creation across device instances and protect the pending monitor config
 * read by callbacks raised during IddCxMonitorCreate. Logging and all IddCx calls require
 * PASSIVE_LEVEL.
 */

#include "Driver.h"
#include "Log.h"

#include <cstring>
#include <map>
#include <memory>
#include <mutex>
#include <utility>

using namespace PrismaDeskIdd;
using namespace Microsoft::WRL;

/// Implemented beside the parser so offline protocol tests exercise the same authorization rules.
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

/// WDF cleanup callback that deletes the IndirectMonitorContext of a monitor object.
EVT_WDF_OBJECT_CONTEXT_CLEANUP IddMonitorCleanup;

namespace
{
/// Runs a cleanup callback on scope exit, including stack unwinding, and never throws.
///
/// The callback is stored by value in the guard so constructing it cannot allocate; the only
/// cleanup work must therefore be exception-safe itself.
template <typename Fn>
class ScopeExit
{
public:
    explicit ScopeExit(Fn fn) : m_Fn(std::move(fn)) {}
    ScopeExit(const ScopeExit&) = delete;
    ScopeExit& operator=(const ScopeExit&) = delete;
    ~ScopeExit()
    {
        try
        {
            m_Fn();
        }
        catch (...)
        {
        }
    }

private:
    Fn m_Fn;
};

/// Creates a scope-exit guard from a lambda without relying on class template argument deduction.
template <typename Fn>
ScopeExit<Fn> OnScopeExit(Fn fn)
{
    return ScopeExit<Fn>(std::move(fn));
}

/// Width in pixels of the monitor created automatically on a headless adapter.
constexpr UINT kDefaultHeadlessWidth = 1920;
/// Height in pixels of the monitor created automatically on a headless adapter.
constexpr UINT kDefaultHeadlessHeight = 1080;
/// Refresh rate in Hz of the monitor created automatically on a headless adapter.
constexpr UINT kDefaultHeadlessRefreshHz = 60;

/// WDF context stored on the IddCx adapter and device objects, pointing back to the device
/// context that owns them.
struct IndirectDeviceContextWrapper
{
    /// Device context pointer; null until IddDeviceAdd or InitAdapter publishes the context.
    IndirectDeviceContext* pContext = nullptr;
};

/// WDF context stored on each IDDCX_MONITOR object, pointing to its monitor context.
struct IndirectMonitorContextWrapper
{
    /// Monitor context pointer deleted by IddMonitorCleanup; null before publication.
    IndirectMonitorContext* pContext = nullptr;
};

WDF_DECLARE_CONTEXT_TYPE(IndirectDeviceContextWrapper);
WDF_DECLARE_CONTEXT_TYPE(IndirectMonitorContextWrapper);

/// Protects g_pendingMonitorConfig between create scopes and fallback reads.
SRWLOCK g_pendingConfigLock = SRWLOCK_INIT;
/// Config temporarily published while IddCxMonitorCreate runs callbacks that have no context.
std::shared_ptr<MonitorConfig> g_pendingMonitorConfig;
/// Serializes the complete pending-config -> IddCxMonitorCreate -> callback sequence across all
/// device instances so one create cannot overwrite or clear another's mode configuration.
SRWLOCK g_monitorCreateLock = SRWLOCK_INIT;
/// Process-wide claim flag for the single control pipe listener, updated with interlocked ops.
volatile LONG g_pipeOwnerAssigned = 0;

/// Session leases are sidecar data so MonitorSlot and the WDF-facing header remain unchanged.
/// The process-wide mutex also serializes different device contexts during shutdown and commands.
using MonitorOwnerKey = std::pair<const IndirectDeviceContext*, UINT>;
std::mutex g_monitorOwnersMutex;
std::map<MonitorOwnerKey, std::string> g_monitorOwners;

/// Publishes one lease before IddCx side effects begin.
void SetMonitorOwner(const IndirectDeviceContext* context, UINT displayId, const std::string& owner)
{
    // Copy before inserting so an allocation failure cannot leave an empty side-table entry.
    std::string owned(owner);
    const std::lock_guard<std::mutex> lock(g_monitorOwnersMutex);
    g_monitorOwners.insert_or_assign({context, displayId}, std::move(owned));
}

/// Returns a copy because removal may clear the slot and erase the map entry.
std::string GetMonitorOwner(const IndirectDeviceContext* context, UINT displayId)
{
    const std::lock_guard<std::mutex> lock(g_monitorOwnersMutex);
    const auto found = g_monitorOwners.find({context, displayId});
    return found == g_monitorOwners.end() ? std::string{} : found->second;
}

/// Forgets one lease after its slot has finally departed without a rollback.
void EraseMonitorOwner(const IndirectDeviceContext* context, UINT displayId)
{
    const std::lock_guard<std::mutex> lock(g_monitorOwnersMutex);
    g_monitorOwners.erase({context, displayId});
}

/// Adapts the control-path failure resolver to this device context's lease side table.
void EraseMonitorOwnerForControl(void* context, std::uint32_t displayId)
{
    EraseMonitorOwner(static_cast<IndirectDeviceContext*>(context), displayId);
}

/// Forgets all leases owned by a device context during shutdown.
void EraseMonitorOwners(const IndirectDeviceContext* context)
{
    const std::lock_guard<std::mutex> lock(g_monitorOwnersMutex);
    for (auto it = g_monitorOwners.begin(); it != g_monitorOwners.end();)
    {
        if (it->first.first == context)
        {
            it = g_monitorOwners.erase(it);
        }
        else
        {
            ++it;
        }
    }
}

/// Replaces the pending monitor config under g_pendingConfigLock exclusively.
void SetPendingMonitorConfig(std::shared_ptr<MonitorConfig> config)
{
    AcquireSRWLockExclusive(&g_pendingConfigLock);
    g_pendingMonitorConfig = std::move(config);
    ReleaseSRWLockExclusive(&g_pendingConfigLock);
}

/// Returns a copy of the pending monitor config under a shared lock, or null if none is set.
std::shared_ptr<MonitorConfig> GetPendingMonitorConfig()
{
    AcquireSRWLockShared(&g_pendingConfigLock);
    std::shared_ptr<MonitorConfig> config = g_pendingMonitorConfig;
    ReleaseSRWLockShared(&g_pendingConfigLock);
    return config;
}

/// RAII scope that serializes monitor creation and publishes its config for callbacks.
///
/// Holds g_monitorCreateLock exclusively until the enclosing CreateMonitorInSlot returns,
/// covering pending-config publication, IddCxMonitorCreate, arrival and slot publication. Any
/// callback raised while the monitor context does not exist yet resolves this config, and
/// concurrent creates from other device instances cannot overwrite or clear it.
class ScopedPendingConfig
{
public:
    /// Acquires g_monitorCreateLock and installs config as the pending monitor config.
    explicit ScopedPendingConfig(const std::shared_ptr<MonitorConfig>& config)
    {
        AcquireSRWLockExclusive(&g_monitorCreateLock);
        SetPendingMonitorConfig(config);
    }

    /// Clears the pending config and releases g_monitorCreateLock.
    ~ScopedPendingConfig()
    {
        SetPendingMonitorConfig(nullptr);
        ReleaseSRWLockExclusive(&g_monitorCreateLock);
    }

    /// Non-copyable: copying would release the global lock twice.
    ScopedPendingConfig(const ScopedPendingConfig&) = delete;
    /// Non-assignable for the same reason as the copy constructor.
    ScopedPendingConfig& operator=(const ScopedPendingConfig&) = delete;
};

/// RAII scope guard that enters a CRITICAL_SECTION on construction and leaves it on exit.
class CriticalSectionGuard
{
public:
    /// Enters lock and holds it until this guard is destroyed.
    explicit CriticalSectionGuard(CRITICAL_SECTION& lock) : m_lock(lock)
    {
        EnterCriticalSection(&m_lock);
    }

    /// Leaves the held critical section.
    ~CriticalSectionGuard()
    {
        LeaveCriticalSection(&m_lock);
    }

    /// Non-copyable: copying would leave the critical section more than once.
    CriticalSectionGuard(const CriticalSectionGuard&) = delete;
    /// Non-assignable for the same reason as the copy constructor.
    CriticalSectionGuard& operator=(const CriticalSectionGuard&) = delete;

private:
    /// Critical section entered by this guard; must outlive the guard.
    CRITICAL_SECTION& m_lock;
};

/// Resolves the MonitorConfig that describes a monitor object's mode.
///
/// Reads the IndirectMonitorContext stored in the IddCx monitor object's WDF context. If the
/// object, wrapper or context is unavailable (for example during IddCxMonitorCreate before the
/// context is published), falls back to the pending config installed by ScopedPendingConfig;
/// the result may be null when neither exists.
std::shared_ptr<MonitorConfig> MonitorConfigFor(IDDCX_MONITOR MonitorObject)
{
    if (MonitorObject != nullptr)
    {
        auto* wrapper = WdfObjectGet_IndirectMonitorContextWrapper(MonitorObject);
        if (wrapper != nullptr && wrapper->pContext != nullptr)
        {
            return wrapper->pContext->Config();
        }
    }
    return GetPendingMonitorConfig();
}

/// Builds the stable monitor container GUID for a logical display_id.
///
/// The fixed prefix bytes spell "PRISMADESK" across Data1, Data2, Data3, Data4[0] and
/// Data4[1]; Data4[2..5] hold displayId most-significant byte first and Data4[6..7] stay 0.
void GenerateContainerId(UINT displayId, GUID& guid)
{
    // Stable per logical display_id so Windows keeps per-monitor associations across recreate.
    guid = {};
    guid.Data1 = 0x50524953; // "PRIS"
    guid.Data2 = 0x4D41;     // "MA"
    guid.Data3 = 0x4445;     // "DE"
    guid.Data4[0] = 0x53;    // "S"
    guid.Data4[1] = 0x4B;    // "K"
    guid.Data4[2] = static_cast<BYTE>((displayId >> 24) & 0xFF);
    guid.Data4[3] = static_cast<BYTE>((displayId >> 16) & 0xFF);
    guid.Data4[4] = static_cast<BYTE>((displayId >> 8) & 0xFF);
    guid.Data4[5] = static_cast<BYTE>(displayId & 0xFF);
}

/// Formats a GUID as 36 uppercase hex characters with hyphens in the standard text layout.
///
/// Hyphens occupy offsets 8, 13, 18 and 23; each byte of Data4 is written as two hex digits.
/// Used for the container_id string returned in control responses.
std::string FormatContainerId(const GUID& guid)
{
    std::string text = "00000000-0000-0000-0000-000000000000";
    auto writeHex = [&text](size_t offset, std::uint64_t value, size_t digits)
    {
        static constexpr char kHex[] = "0123456789ABCDEF";
        for (size_t i = 0; i < digits; ++i)
        {
            text[offset + digits - i - 1] = kHex[value & 0x0F];
            value >>= 4;
        }
    };
    writeHex(0, guid.Data1, 8);
    writeHex(9, guid.Data2, 4);
    writeHex(14, guid.Data3, 4);
    // Data4[0..1] fill the group after the third hyphen; Data4[2..7] fill the final 12 digits.
    for (size_t i = 0; i < 8; ++i)
    {
        writeHex((i < 2 ? 19 : 20) + i * 2, guid.Data4[i], 2);
    }
    return text;
}

/// Fills a DISPLAYCONFIG_VIDEO_SIGNAL_INFO describing a simple progressive mode.
///
/// Sets total and active size to Width x Height, vertical rate to VSync/1 and horizontal rate
/// to VSync * Height/1, with a pixel rate of VSync * Width * Height. bMonitorMode selects
/// vSyncFreqDivider 0 for monitor modes and 1 for target modes; videoStandard is set to 255.
inline void FillSignalInfo(DISPLAYCONFIG_VIDEO_SIGNAL_INFO& Mode, DWORD Width, DWORD Height, DWORD VSync, bool bMonitorMode)
{
    Mode.totalSize.cx = Width;
    Mode.totalSize.cy = Height;
    Mode.activeSize.cx = Width;
    Mode.activeSize.cy = Height;

    Mode.AdditionalSignalInfo.vSyncFreqDivider = bMonitorMode ? 0 : 1;
    Mode.AdditionalSignalInfo.videoStandard = 255;

    Mode.vSyncFreq.Numerator = VSync;
    Mode.vSyncFreq.Denominator = 1;
    Mode.hSyncFreq.Numerator = VSync * Height;
    Mode.hSyncFreq.Denominator = 1;

    Mode.scanLineOrdering = DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE;
    Mode.pixelRate = static_cast<UINT64>(VSync) * static_cast<UINT64>(Width) * static_cast<UINT64>(Height);
}

/// Builds an IDDCX_MONITOR_MODE with Size set for a Width x Height @ VSync mode.
///
/// Origin defaults to IDDCX_MONITOR_MODE_ORIGIN_DRIVER and the signal info is filled in
/// monitor mode form.
IDDCX_MONITOR_MODE CreateIddCxMonitorMode(DWORD Width, DWORD Height, DWORD VSync, IDDCX_MONITOR_MODE_ORIGIN Origin = IDDCX_MONITOR_MODE_ORIGIN_DRIVER)
{
    IDDCX_MONITOR_MODE Mode = {};
    Mode.Size = sizeof(Mode);
    Mode.Origin = Origin;
    FillSignalInfo(Mode.MonitorVideoSignalInfo, Width, Height, VSync, true);
    return Mode;
}

/// Builds an IDDCX_TARGET_MODE with Size set for a Width x Height @ VSync mode.
///
/// The signal info is filled in target mode form.
IDDCX_TARGET_MODE CreateIddCxTargetMode(DWORD Width, DWORD Height, DWORD VSync)
{
    IDDCX_TARGET_MODE Mode = {};
    Mode.Size = sizeof(Mode);
    FillSignalInfo(Mode.TargetVideoSignalInfo.targetVideoSignalInfo, Width, Height, VSync, false);
    return Mode;
}

/// Returns true when the requested geometry is inside the accepted ranges.
///
/// Accepted ranges are 640..7680 pixels wide, 480..4320 pixels high and 24..360 Hz inclusive.
bool IsValidGeometry(UINT width, UINT height, UINT refreshHz)
{
    return width >= 640 && width <= 7680 &&
           height >= 480 && height <= 4320 &&
           refreshHz >= 24 && refreshHz <= 360;
}

/// Clamps a requested DPI scale percentage to the supported 100..400 range.
UINT ClampDpi(UINT dpiScalePercent)
{
    if (dpiScalePercent < 100)
    {
        return 100;
    }
    if (dpiScalePercent > 400)
    {
        return 400;
    }
    return dpiScalePercent;
}
} // namespace

namespace PrismaDeskIdd
{
// ---------------------------------------------------------------------------------------------
// SwapChainProcessor
// ---------------------------------------------------------------------------------------------

/// Creates the processor for hSwapChain and starts its processing thread.
///
/// Takes ownership of hSwapChain and moves device into the processor so the thread keeps the
/// D3D11 device alive. newFrameEvent is IddCx's auto-reset new-surface event and is not owned;
/// stats is referenced and must outlive the processor. If the event or thread cannot be
/// created, m_valid stays false and the swap-chain object is left for the caller to delete.
SwapChainProcessor::SwapChainProcessor(IDDCX_SWAPCHAIN hSwapChain, std::shared_ptr<RenderDevice> device,
                                       HANDLE newFrameEvent, FrameStats& stats)
    : m_hSwapChain(hSwapChain), m_Device(std::move(device)), m_Stats(stats), m_hAvailableBufferEvent(newFrameEvent)
{
    m_hTerminateEvent.Attach(CreateEvent(nullptr, TRUE, FALSE, nullptr));
    if (m_hTerminateEvent.Get() != nullptr)
    {
        m_hThread.Attach(CreateThread(nullptr, 0, RunThread, this, 0, nullptr));
        m_valid = m_hThread.Get() != nullptr;
    }
}

/// Signals the terminate event and joins the processing thread if it was started.
///
/// Run() deletes the swap-chain object on the processing thread before exiting, so after the
/// wait completes this object no longer references IddCx swap-chain resources.
SwapChainProcessor::~SwapChainProcessor()
{
    if (m_hThread.Get() != nullptr)
    {
        m_Stopping.store(true, std::memory_order_relaxed);
        SetEvent(m_hTerminateEvent.Get());
        WaitForSingleObject(m_hThread.Get(), INFINITE);
    }
}

/// Thread trampoline that calls Run() on the SwapChainProcessor passed as Argument.
DWORD CALLBACK SwapChainProcessor::RunThread(LPVOID Argument)
{
    reinterpret_cast<SwapChainProcessor*>(Argument)->Run();
    return 0;
}

/// Registers the thread with MMCSS, runs the frame pump, then releases the swap chain.
///
/// AvSetMmThreadCharacteristicsW("Distribution") is best effort; a null task handle is simply
/// skipped on revert. After RunCore() returns, running is cleared and failures are recorded
/// only when m_Stopping is false, so an intentional unassignment is not counted as an error.
/// The swap-chain object is deleted here on the processing thread so the system can hand out a
/// new one, and the device reference is released before the thread exits.
void SwapChainProcessor::Run()
{
    DWORD AvTask = 0;
    // Best effort; failure to join the MMCSS task is tolerated (null handle skipped below).
    HANDLE AvTaskHandle = AvSetMmThreadCharacteristicsW(L"Distribution", &AvTask);

    const HRESULT hr = RunCore();
    m_Stats.running.store(false);
    // Intentional unassignment stops the pump cleanly; record only genuine failures.
    if (FAILED(hr) && !m_Stopping.load())
    {
        m_Stats.Failed(hr);
    }

    // Delete the swap-chain object when processing stops so the system can hand out a new one.
    WdfObjectDelete(reinterpret_cast<WDFOBJECT>(m_hSwapChain));
    m_hSwapChain = nullptr;
    m_Device.reset();

    if (AvTaskHandle != nullptr)
    {
        AvRevertMmThreadCharacteristics(AvTaskHandle);
    }
}

/// Binds m_Device to the swap chain and pumps frames until stopped or failed.
///
/// Returns the HRESULT from IddCxSwapChainSetDevice or the frame pump, or S_OK on an orderly
/// stop. If binding fails the pooled device is marked retired so the next assignment creates a
/// fresh device for this chain without disturbing other active chains.
HRESULT SwapChainProcessor::RunCore()
{
    IDARG_IN_SWAPCHAINSETDEVICE setDevice = {};
    setDevice.pDevice = m_Device->dxgiDevice.Get();
    HRESULT hr = IddCxSwapChainSetDevice(m_hSwapChain, &setDevice);
    if (FAILED(hr))
    {
        // Force a fresh device on reassignment, without disturbing other active chains.
        m_Device->retired.store(true);
        return hr;
    }

    m_Stats.running.store(true);
    return PumpFrames(m_hTerminateEvent.Get(), m_hAvailableBufferEvent, m_Stopping, m_Stats,
        [this]()
        {
            IDARG_OUT_RELEASEANDACQUIREBUFFER buffer = {};
            const HRESULT result = IddCxSwapChainReleaseAndAcquireBuffer(m_hSwapChain, &buffer);
            if (SUCCEEDED(result) && buffer.MetaData.pSurface)
            {
                // The host captures the composed desktop via DXGI. No readback or conversion here.
                buffer.MetaData.pSurface->Release();
            }
            return result;
        },
        [this]() { return IddCxSwapChainFinishedProcessingFrame(m_hSwapChain); });
}

// ---------------------------------------------------------------------------------------------
// IndirectMonitorContext
// ---------------------------------------------------------------------------------------------

/// Stores config, the device pool reference and the shared stats; performs no IddCx calls.
///
/// The caller stores the allocated context in the monitor object's WDF context immediately
/// after construction so IddMonitorCleanup can delete it.
IndirectMonitorContext::IndirectMonitorContext(std::shared_ptr<MonitorConfig> config, RenderDevicePool& devices,
                                               std::shared_ptr<FrameStats> stats)
    : m_Config(std::move(config)), m_Devices(devices), m_Stats(std::move(stats))
{
}

/// Replaces any active processor with one driving the newly assigned swap chain.
///
/// Destroys the previous processor first (joining its thread), then acquires a RenderDevice
/// for RenderAdapter from the adapter pool. On device creation or thread creation failure, or
/// any exception, records the failure in m_Stats and returns false without taking ownership of
/// SwapChain; the caller deletes the swap-chain object. On success records the assignment in
/// m_Stats and returns true.
bool IndirectMonitorContext::AssignSwapChain(IDDCX_SWAPCHAIN SwapChain, LUID RenderAdapter, HANDLE NewFrameEvent)
{
    try
    {
        // IddCx can reassign a swap chain; stop and join any previous processing thread first.
        m_ProcessingThread.reset();
        std::shared_ptr<RenderDevice> device;
        bool reused = false;
        const HRESULT hr = m_Devices.Acquire(RenderAdapter, device, reused);
        if (FAILED(hr))
        {
            m_Stats->Failed(hr);
            PrismaIddLog("D3D11 device creation failed for display %u: 0x%08X", m_Config->DisplayId, static_cast<unsigned>(hr));
            return false;
        }

        auto processor = std::make_unique<SwapChainProcessor>(SwapChain, std::move(device), NewFrameEvent, *m_Stats);
        // On failure the processor is destroyed on return, releasing its device reference;
        // the caller still owns SwapChain and deletes it.
        if (!processor->IsValid())
        {
            m_Stats->Failed(HRESULT_FROM_WIN32(GetLastError()));
            PrismaIddLog("failed to create swap-chain processing thread");
            return false;
        }
        m_Stats->Assigned(reused);
        m_ProcessingThread = std::move(processor);
        return true;
    }
    catch (...)
    {
        m_Stats->Failed(E_FAIL);
        PrismaIddLog("exception while assigning swap chain");
        return false;
    }
}

/// Destroys the current processor, which signals and joins its thread and releases the device.
///
/// After this returns the processor's Run() has deleted the IddCx swap-chain object and the
/// context no longer holds a swap-chain reference.
void IndirectMonitorContext::UnassignSwapChain()
{
    m_ProcessingThread.reset();
}

// ---------------------------------------------------------------------------------------------
// IndirectDeviceContext
// ---------------------------------------------------------------------------------------------

/// Creates the context for WdfDevice and initializes the lock used for all state changes.
IndirectDeviceContext::IndirectDeviceContext(WDFDEVICE WdfDevice)
    : m_WdfDevice(WdfDevice), m_Adapter(nullptr)
{
    InitializeCriticalSection(&m_Lock);
    m_LockInitialized = true;
}

/// Calls Shutdown() for safety and deletes the critical section when initialized.
IndirectDeviceContext::~IndirectDeviceContext()
{
    Shutdown();
    if (m_LockInitialized)
    {
        DeleteCriticalSection(&m_Lock);
        m_LockInitialized = false;
    }
}

/// Starts asynchronous adapter creation and publishes the adapter object on success.
///
/// Returns early with STATUS_SUCCESS when an adapter is already set, or STATUS_DEVICE_NOT_READY
/// while shutting down. Fills IDDCX_ADAPTER_CAPS with the fixed kMaxMonitors budget and static
/// endpoint strings, then calls IddCxAdapterInitAsync. On success stores the returned adapter
/// object and points its IndirectDeviceContextWrapper back at this context; if shutdown began
/// while the call ran, returns STATUS_DEVICE_NOT_READY without publishing it. The returned
/// status is the IddCxAdapterInitAsync status, logged on failure.
NTSTATUS IndirectDeviceContext::InitAdapter()
{
    {
        CriticalSectionGuard guard(m_Lock);
        if (m_ShuttingDown)
        {
            return STATUS_DEVICE_NOT_READY;
        }
        if (m_Adapter != nullptr)
        {
            return STATUS_SUCCESS;
        }
    }

    // IddCx copies these caps during the async init; they describe a single endpoint with a
    // fixed connector budget and no gamma support.
    IDDCX_ADAPTER_CAPS AdapterCaps = {};
    AdapterCaps.Size = sizeof(AdapterCaps);
    AdapterCaps.MaxMonitorsSupported = kMaxMonitors;
    AdapterCaps.EndPointDiagnostics.Size = sizeof(AdapterCaps.EndPointDiagnostics);
    AdapterCaps.EndPointDiagnostics.GammaSupport = IDDCX_FEATURE_IMPLEMENTATION_NONE;
    AdapterCaps.EndPointDiagnostics.TransmissionType = IDDCX_TRANSMISSION_TYPE_WIRED_OTHER;
    AdapterCaps.EndPointDiagnostics.pEndPointFriendlyName = L"PrismaDesk IDD Device";
    AdapterCaps.EndPointDiagnostics.pEndPointManufacturerName = L"PrismaDesk";
    AdapterCaps.EndPointDiagnostics.pEndPointModelName = L"PrismaDesk Virtual Display";

    IDDCX_ENDPOINT_VERSION Version = {};
    Version.Size = sizeof(Version);
    Version.MajorVer = 1;
    AdapterCaps.EndPointDiagnostics.pFirmwareVersion = &Version;
    AdapterCaps.EndPointDiagnostics.pHardwareVersion = &Version;

    WDF_OBJECT_ATTRIBUTES Attr;
    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&Attr, IndirectDeviceContextWrapper);

    IDARG_IN_ADAPTER_INIT AdapterInit = {};
    AdapterInit.WdfDevice = m_WdfDevice;
    AdapterInit.pCaps = &AdapterCaps;
    AdapterInit.ObjectAttributes = &Attr;

    IDARG_OUT_ADAPTER_INIT AdapterInitOut = {};
    NTSTATUS Status = IddCxAdapterInitAsync(&AdapterInit, &AdapterInitOut);
    if (NT_SUCCESS(Status))
    {
        CriticalSectionGuard guard(m_Lock);
        if (m_ShuttingDown)
        {
            // Shutdown raced with the async call; do not publish the adapter object.
            return STATUS_DEVICE_NOT_READY;
        }
        m_Adapter = AdapterInitOut.AdapterObject;
        auto* pContext = WdfObjectGet_IndirectDeviceContextWrapper(AdapterInitOut.AdapterObject);
        // Adapter init finished and device cleanup callbacks retrieve this context via the wrapper.
        pContext->pContext = this;
        PrismaIddLog("adapter init started");
    }
    else
    {
        PrismaIddLog("IddCxAdapterInitAsync failed: 0x%08X", static_cast<unsigned>(Status));
    }
    return Status;
}

/// Completes adapter initialization once IddCx reports the adapter is ready.
///
/// Sets m_AdapterReady, creates the headless bootstrap monitor before the control pipe opens
/// (so an early host command cannot race the one-time default creation), then starts the
/// control channel. Exceptions during startup are caught and logged; returns early when
/// shutting down or when no adapter exists.
void IndirectDeviceContext::FinishInit()
{
    {
        CriticalSectionGuard guard(m_Lock);
        if (m_ShuttingDown || m_Adapter == nullptr)
        {
            return;
        }
        m_AdapterReady = true;
    }

    try
    {
        // Create the bootstrap monitor before the pipe opens so an early host command cannot race
        // the one-time headless default creation.
        EnsureDefaultMonitorIfHeadless();

        CriticalSectionGuard guard(m_Lock);
        // Start under the lock so a concurrent D0 exit or shutdown cannot interleave.
        if (!m_ShuttingDown && m_AdapterReady && !m_PipeStarted)
        {
            StartControlChannelLocked();
        }
    }
    catch (...)
    {
        PrismaIddLog("exception while starting control channel");
    }
    PrismaIddLog("adapter ready (max monitors=%u)", kMaxMonitors);
}

/// Starts the control pipe server when this adapter is ready and owns the global pipe slot.
///
/// Requires m_Lock to be held. Claims g_pipeOwnerAssigned with InterlockedCompareExchange so
/// only one device instance listens on the named pipe; if Start() fails or throws, the claim
/// is released and m_PipeStarted stays false. On success stores the handler that forwards
/// commands to ApplyCommand() and marks m_PipeStarted and m_OwnsPipe.
void IndirectDeviceContext::StartControlChannelLocked()
{
    if (m_PipeStarted || m_ShuttingDown || !m_AdapterReady)
    {
        return;
    }
    // Only the first device instance to claim the process-wide flag runs the pipe server.
    if (InterlockedCompareExchange(&g_pipeOwnerAssigned, 1, 0) != 0)
    {
        PrismaIddLog("another device instance already owns the control pipe");
        return;
    }

    bool started = false;
    try
    {
        started = m_PipeServer.Start([this](const ControlCommand& command)
        {
            return ApplyCommand(command);
        });
    }
    catch (...)
    {
        started = false;
    }

    if (started)
    {
        m_PipeStarted = true;
        m_OwnsPipe = true;
        PrismaIddLog("control pipe started");
    }
    else
    {
        InterlockedExchange(&g_pipeOwnerAssigned, 0);
        PrismaIddLog("control pipe failed to start");
    }
}

/// Stops the control pipe server if started and releases the global pipe ownership claim.
///
/// The server is stopped after clearing m_PipeStarted under m_Lock, but outside the lock,
/// because Stop() joins the pipe worker and a worker executing ApplyCommand may be waiting for
/// m_Lock. Safe to call when the pipe was never started.
void IndirectDeviceContext::StopControlChannel()
{
    bool wasStarted = false;
    {
        CriticalSectionGuard guard(m_Lock);
        if (m_PipeStarted)
        {
            m_PipeStarted = false;
            wasStarted = true;
        }
    }
    if (wasStarted)
    {
        // Join the pipe worker without holding m_Lock; ApplyCommand can be waiting on it.
        m_PipeServer.Stop();
    }
    {
        CriticalSectionGuard guard(m_Lock);
        // Release global ownership only after the worker has exited.
        if (m_OwnsPipe)
        {
            m_OwnsPipe = false;
            InterlockedExchange(&g_pipeOwnerAssigned, 0);
        }
    }
}

/// Starts or restarts the adapter on entry to D0.
///
/// Returns STATUS_DEVICE_NOT_READY while shutting down. If an adapter already exists, restarts
/// the control channel when the adapter is ready and the pipe is not running, then returns
/// STATUS_SUCCESS; otherwise starts InitAdapter().
NTSTATUS IndirectDeviceContext::OnD0Entry()
{
    bool alreadyHasAdapter = false;
    {
        CriticalSectionGuard guard(m_Lock);
        if (m_ShuttingDown)
        {
            return STATUS_DEVICE_NOT_READY;
        }
        alreadyHasAdapter = m_Adapter != nullptr;
        // A previous D0 exit stopped only the pipe; restart it for the existing adapter.
        if (alreadyHasAdapter && m_AdapterReady && !m_PipeStarted)
        {
            StartControlChannelLocked();
        }
    }
    if (alreadyHasAdapter)
    {
        return STATUS_SUCCESS;
    }
    return InitAdapter();
}

/// Stops the control pipe on exit from D0 while keeping the adapter and monitors for re-entry.
void IndirectDeviceContext::OnD0Exit()
{
    StopControlChannel();
}

/// Stops the control pipe and clears the slot table and adapter bookkeeping once.
///
/// Sets m_ShuttingDown under m_Lock so new commands, adapter init and pipe starts fail, then
/// stops the pipe server without holding m_Lock. Releases the global pipe ownership claim if
/// held, then clears m_Slots and resets adapter state under m_Lock. WDF has already run child
/// adapter/monitor cleanup callbacks before this device cleanup, so only bookkeeping is
/// cleared and IDDCX monitor handles are never touched; subsequent calls return immediately.
void IndirectDeviceContext::Shutdown()
{
    if (m_LockInitialized)
    {
        CriticalSectionGuard guard(m_Lock);
        if (m_ShuttingDown)
        {
            return;
        }
        m_ShuttingDown = true;
    }

    // Stop outside m_Lock: Stop() joins the pipe worker, which may be waiting on m_Lock.
    m_PipeServer.Stop();
    // Release the process-wide pipe claim only after the worker has stopped.
    if (m_OwnsPipe)
    {
        m_OwnsPipe = false;
        InterlockedExchange(&g_pipeOwnerAssigned, 0);
    }

    if (m_LockInitialized)
    {
        CriticalSectionGuard guard(m_Lock);
        // WDF already ran child adapter/monitor cleanup callbacks before this device cleanup
        // callback, so only release bookkeeping here and never touch IDDCX monitor handles.
        m_Slots.clear();
        EraseMonitorOwners(this);
        m_Adapter = nullptr;
        m_AdapterReady = false;
        m_PipeStarted = false;
    }
    PrismaIddLog("device context shut down");
}

/// Enumerates DXGI adapters and outputs to count display outputs and choose a render hint.
///
/// outputCount is reset to 0 and receives the number of outputs enumerated across all adapters.
/// Returns false when the DXGI factory, adapter enumeration or any output enumeration fails; on
/// an EnumOutputs failure the count is treated as unknown rather than zero so the caller does
/// not treat the machine as headless. Hardware adapters exclude DXGI_ADAPTER_FLAG_SOFTWARE and
/// DXGI_ADAPTER_FLAG_REMOTE; when more than one hardware adapter exists and exactly one is
/// NVIDIA (VendorId 0x10DE), its LUID is offered as the preferred render adapter before the
/// first arrival if IddCxAdapterSetRenderAdapter is available.
bool IndirectDeviceContext::ProbeAdapters(UINT& outputCount)
{
    outputCount = 0;
    bool outputsKnown = true;
    UINT hardwareAdapters = 0;
    UINT nvidiaAdapters = 0;
    LUID preferred = {};
    ComPtr<IDXGIFactory1> factory;
    HRESULT hr = CreateDXGIFactory1(IID_PPV_ARGS(&factory));
    if (FAILED(hr))
    {
        PrismaIddLog("CreateDXGIFactory1 failed: 0x%08X", static_cast<unsigned>(hr));
        return false;
    }

    for (UINT adapterIndex = 0;; ++adapterIndex)
    {
        ComPtr<IDXGIAdapter1> adapter;
        hr = factory->EnumAdapters1(adapterIndex, &adapter);
        if (hr == DXGI_ERROR_NOT_FOUND)
        {
            break;
        }
        if (FAILED(hr))
        {
            PrismaIddLog("EnumAdapters1(%u) failed: 0x%08X", adapterIndex, static_cast<unsigned>(hr));
            return false;
        }
        DXGI_ADAPTER_DESC1 desc = {};
        // Only hardware adapters count toward the render-adapter hint and NVIDIA detection.
        if (SUCCEEDED(adapter->GetDesc1(&desc)) && !(desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE | DXGI_ADAPTER_FLAG_REMOTE)))
        {
            ++hardwareAdapters;
            if (desc.VendorId == 0x10DE)
            {
                // 0x10DE is NVIDIA; remember its LUID, used only when it is the single
                // NVIDIA adapter.
                ++nvidiaAdapters;
                preferred = desc.AdapterLuid;
            }
        }
        // Outputs are counted across every adapter; once EnumOutputs fails, the count is unknown.
        for (UINT outputIndex = 0; outputsKnown; ++outputIndex)
        {
            ComPtr<IDXGIOutput> output;
            hr = adapter->EnumOutputs(outputIndex, &output);
            if (hr == DXGI_ERROR_NOT_FOUND)
            {
                break;
            }
            if (FAILED(hr))
            {
                // EnumOutputs may be unavailable in the UMDF Session 0 host. Never
                // interpret an unknown count as headless. Adapter enumeration still works.
                outputsKnown = false;
                PrismaIddLog("EnumOutputs(%u, %u) failed: 0x%08X", adapterIndex, outputIndex, static_cast<unsigned>(hr));
                break;
            }
            ++outputCount;
        }
    }

    // Match the host's NVENC preference only if the choice is unambiguous.
    // Set the hint before the first arrival: changing it later rebuilds live chains.
    if (hardwareAdapters > 1 && nvidiaAdapters == 1 && IDD_IS_FUNCTION_AVAILABLE(IddCxAdapterSetRenderAdapter))
    {
        IDARG_IN_ADAPTERSETRENDERADAPTER preference = {};
        preference.PreferredRenderAdapter = preferred;
        IddCxAdapterSetRenderAdapter(m_Adapter, &preference);
    }
    return outputsKnown;
}

/// Creates a default virtual monitor when no display output is present.
///
/// Skips creation when ProbeAdapters() cannot determine the output count or reports at least
/// one existing output. Otherwise builds a Create command for display_id 0 with 1920x1080@60,
/// 100% DPI and HDR/sandbox disabled, and applies it through ApplyCommand() with
/// autoCreated=true.
void IndirectDeviceContext::EnsureDefaultMonitorIfHeadless()
{
    UINT outputCount = 0;
    if (!ProbeAdapters(outputCount))
    {
        PrismaIddLog("display output enumeration failed; skipping automatic default virtual monitor");
        return;
    }
    if (outputCount > 0)
    {
        PrismaIddLog("found %u existing display output(s); not creating a default virtual monitor", outputCount);
        return;
    }

    ControlCommand command;
    command.kind = ControlCommand::Kind::Create;
    command.display_id = 0;
    command.width = kDefaultHeadlessWidth;
    command.height = kDefaultHeadlessHeight;
    command.refresh_hz = kDefaultHeadlessRefreshHz;
    command.dpi_scale_percent = 100;
    command.hdr = false;
    command.sandbox = false;
    // Uses the same command path as a pipe create, flagged as auto-created.
    ApplyCommand(command, true);
}

/// Returns true when a command carries a valid execution identity.
///
/// Pipe commands must have a non-zero request_id for response correlation; display-addressing
/// commands (create, resize, remove, stats) also require a non-zero display_id, while
/// capabilities must not target a display. Commands flagged autoCreated (the internal headless
/// bootstrap) are the only exception and bypass this check in ApplyCommand().
bool IsExecutableControlCommand(const ControlCommand& command)
{
    switch (command.kind)
    {
    case ControlCommand::Kind::Create:
    case ControlCommand::Kind::Resize:
    case ControlCommand::Kind::Remove:
    case ControlCommand::Kind::Stats:
        return command.request_id != 0 && command.display_id != 0;
    case ControlCommand::Kind::Capabilities:
        return command.request_id != 0 && command.display_id == 0;
    case ControlCommand::Kind::Invalid:
    default:
        return false;
    }
}

/// Handles one control command under m_Lock and returns the completed response envelope.
///
/// Rejects commands with adapter_not_ready while shutting down or before adapter readiness.
/// Non-autoCreated commands are validated before dispatch: a zero request_id answers
/// request_id_required and an unrecognized kind or invalid/zero display identity answers
/// invalid_command without touching any slot or IddCx object. Dispatches Create, Resize, Remove,
/// Capabilities and Stats; display_id lookup for Stats uses FindSlotByDisplayId() and returns
/// display_not_found when absent. Unknown kinds return unsupported_operation and any thrown
/// exception returns internal_error. The envelope fields request_id, op, display_id,
/// max_monitors and active_monitors are filled for every response, success or failure.
/// autoCreated is true for the headless bootstrap create.
ControlResponse IndirectDeviceContext::ApplyCommand(const ControlCommand& command, bool autoCreated)
{
    // Serializes commands from the pipe worker with WDF/IddCx lifecycle callbacks.
    CriticalSectionGuard guard(m_Lock);
    ControlResponse response;
    if (m_ShuttingDown || !m_AdapterReady || m_Adapter == nullptr)
    {
        response.error = "adapter_not_ready";
    }
    else if (!autoCreated && !IsExecutableControlCommand(command))
    {
        // Defense in depth for non-pipe callers and malformed commands: reject before touching
        // any monitor slot or IddCx object. The internal headless bootstrap create is exempt.
        response.error = command.request_id == 0 ? "request_id_required" : "invalid_command";
        PrismaIddLog(
            "command rejected before execution: invalid command identity (kind=%d display_id=%u)",
            static_cast<int>(command.kind),
            command.display_id);
    }
    else
    {
        try
        {
            switch (command.kind)
            {
            case ControlCommand::Kind::Create:
                response = HandleCreate(command, autoCreated);
                break;
            case ControlCommand::Kind::Resize:
                response = HandleResize(command);
                break;
            case ControlCommand::Kind::Remove:
                response = HandleRemove(command);
                break;
            case ControlCommand::Kind::Capabilities:
                // Capacity is reported through the envelope fields filled below.
                response.ok = true;
                break;
            case ControlCommand::Kind::ReclaimOrphans:
                response = HandleReclaimOrphans();
                break;
            case ControlCommand::Kind::Stats:
            {
                const int index = FindSlotByDisplayId(command.display_id);
                if (index < 0 || !m_Slots[index].Stats)
                {
                    response.error = "display_not_found";
                    break;
                }
                // Snapshot is lock-free and best effort; identity is included when the slot
                // has arrived.
                response.stats = m_Slots[index].Stats->Snapshot();
                FillMonitorIdentity(response, static_cast<UINT>(index));
                response.ok = true;
                break;
            }
            default:
                response.error = "unsupported_operation";
                break;
            }
        }
        catch (...)
        {
            PrismaIddLog("exception while handling control command");
            response = ControlResponse{};
            response.error = "internal_error";
        }
    }

    // Echo request correlation and capacity fields on every response, including errors.
    response.request_id = command.request_id;
    response.op = command.op;
    response.display_id = command.display_id;
    response.max_monitors = kMaxMonitors;
    response.active_monitors = ActiveMonitorCount();
    return response;
}

/// Counts slots marked InUse; called under m_Lock to fill the response envelope.
UINT IndirectDeviceContext::ActiveMonitorCount() const
{
    UINT count = 0;
    for (const auto& slot : m_Slots)
    {
        if (slot.InUse)
        {
            ++count;
        }
    }
    return count;
}

/// Searches in-use slots for one whose config matches displayId.
///
/// Returns the slot index, or -1 when no slot matches; callers hold m_Lock.
int IndirectDeviceContext::FindSlotByDisplayId(UINT displayId) const
{
    for (UINT i = 0; i < m_Slots.size(); ++i)
    {
        if (m_Slots[i].InUse && m_Slots[i].Config && m_Slots[i].Config->DisplayId == displayId)
        {
            return static_cast<int>(i);
        }
    }
    return -1;
}

/// Returns the first free slot index, appending a slot when below the connector budget.
///
/// A vector index is the monitor's persistent IddCx ConnectorIndex, so slots are never erased.
/// Returns -1 when all kMaxMonitors slots are in use.
int IndirectDeviceContext::AllocateSlot()
{
    for (UINT i = 0; i < m_Slots.size(); ++i)
    {
        if (!m_Slots[i].InUse)
        {
            return static_cast<int>(i);
        }
    }
    if (m_Slots.size() >= kMaxMonitors)
    {
        return -1;
    }

    // Never erase a middle slot: its vector index is also its persistent IddCx ConnectorIndex.
    m_Slots.emplace_back();
    return static_cast<int>(m_Slots.size() - 1);
}

/// Clears a slot in place and releases its config and stats references.
///
/// Does not move or erase the slot, preserving its ConnectorIndex for reuse; out-of-range
/// indices are ignored.
void IndirectDeviceContext::ClearSlot(UINT slotIndex)
{
    if (slotIndex >= m_Slots.size())
    {
        return;
    }
    // Reset in place rather than erasing so the slot keeps its ConnectorIndex.
    MonitorSlot& slot = m_Slots[slotIndex];
    slot.Monitor = nullptr;
    slot.HasMonitor = false;
    slot.InUse = false;
    slot.Config.reset();
    slot.Stats.reset();
    slot.HasOsIdentity = false;
    slot.OsAdapterLuid = LUID{};
    slot.OsTargetId = 0;
}

/// Copies the slot's connector index, container id and OS target identity into response.
///
/// connector_index is always set for a valid slot and container_id is set when a config
/// exists. OS identity fields are reported only when the slot has an arrived monitor, so
/// failed or pre-arrival responses never fabricate target ids.
void IndirectDeviceContext::FillMonitorIdentity(ControlResponse& response, UINT slotIndex) const
{
    if (slotIndex >= m_Slots.size())
    {
        return;
    }
    const MonitorSlot& slot = m_Slots[slotIndex];
    response.has_connector_index = true;
    response.connector_index = slotIndex;
    if (slot.Config)
    {
        response.container_id = FormatContainerId(slot.Config->ContainerId);
    }
    if (!slot.HasMonitor || !slot.HasOsIdentity)
    {
        return;
    }
    response.has_os_identity = true;
    response.os_adapter_luid_high = slot.OsAdapterLuid.HighPart;
    response.os_adapter_luid_low = slot.OsAdapterLuid.LowPart;
    response.os_target_id = slot.OsTargetId;
}

/// Creates and arrives one IddCx monitor in slotIndex and publishes it in the slot table.
///
/// Uses slotIndex as the ConnectorIndex, an HDMI connector type and an empty EDID; the single
/// mode comes from MonitorConfig through the mode callbacks. ScopedPendingConfig publishes
/// config for callbacks that run during IddCxMonitorCreate before the monitor context exists.
/// On success stores the monitor handle, config, stats and the OS identity returned by
/// IddCxMonitorArrival, then fills the response identity. On failure clears the slot, deletes
/// any partially created monitor object where required and returns invalid_connector,
/// iddcx_monitor_create_failed, monitor_context_allocation_failed or
/// iddcx_monitor_arrival_failed.
ControlResponse IndirectDeviceContext::CreateMonitorInSlot(
    UINT slotIndex,
    const std::shared_ptr<MonitorConfig>& config)
{
    ControlResponse response;
    if (slotIndex >= m_Slots.size() || !config)
    {
        response.error = "invalid_connector";
        return response;
    }

    // The monitor object's cleanup callback owns deleting the IndirectMonitorContext.
    WDF_OBJECT_ATTRIBUTES Attr;
    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&Attr, IndirectMonitorContextWrapper);
    Attr.EvtCleanupCallback = IddMonitorCleanup;

    // The slot index is the persistent connector index; no EDID is supplied because the driver
    // owns the mode list through the mode callbacks.
    IDDCX_MONITOR_INFO MonitorInfo = {};
    MonitorInfo.Size = sizeof(MonitorInfo);
    MonitorInfo.MonitorType = DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI;
    MonitorInfo.ConnectorIndex = slotIndex;
    MonitorInfo.MonitorDescription.Size = sizeof(MonitorInfo.MonitorDescription);
    MonitorInfo.MonitorDescription.Type = IDDCX_MONITOR_DESCRIPTION_TYPE_EDID;
    MonitorInfo.MonitorDescription.DataSize = 0;
    MonitorInfo.MonitorDescription.pData = nullptr;
    MonitorInfo.MonitorContainerId = config->ContainerId;

    IDARG_IN_MONITORCREATE MonitorCreate = {};
    MonitorCreate.ObjectAttributes = &Attr;
    MonitorCreate.pMonitorInfo = &MonitorInfo;

    IDARG_OUT_MONITORCREATE MonitorCreateOut = {};
    // Any mode callback raised during Create before the context is published resolves this
    // pending config; the scope also serializes monitor creation across device instances.
    ScopedPendingConfig pending(config);
    NTSTATUS Status = IddCxMonitorCreate(m_Adapter, &MonitorCreate, &MonitorCreateOut);
    if (!NT_SUCCESS(Status))
    {
        PrismaIddLog(
            "IddCxMonitorCreate failed for display %u (%ux%u@%u): 0x%08X",
            config->DisplayId,
            config->Width,
            config->Height,
            config->RefreshHz,
            static_cast<unsigned>(Status));
        ClearSlot(slotIndex);
        response.error = "iddcx_monitor_create_failed";
        return response;
    }

    auto* wrapper = WdfObjectGet_IndirectMonitorContextWrapper(MonitorCreateOut.MonitorObject);
    IndirectMonitorContext* monitorContext = nullptr;
    std::shared_ptr<FrameStats> stats;
    try
    {
        stats = std::make_shared<FrameStats>();
        monitorContext = new IndirectMonitorContext(config, m_Devices, stats);
    }
    catch (...)
    {
        PrismaIddLog("failed to allocate monitor context for display %u", config->DisplayId);
        WdfObjectDelete(reinterpret_cast<WDFOBJECT>(MonitorCreateOut.MonitorObject));
        ClearSlot(slotIndex);
        response.error = "monitor_context_allocation_failed";
        return response;
    }
    // Publish the context before arrival so arrival and later mode callbacks resolve the config.
    wrapper->pContext = monitorContext;

    IDARG_OUT_MONITORARRIVAL ArrivalOut = {};
    Status = IddCxMonitorArrival(MonitorCreateOut.MonitorObject, &ArrivalOut);
    if (!NT_SUCCESS(Status))
    {
        PrismaIddLog(
            "IddCxMonitorArrival failed for display %u: 0x%08X",
            config->DisplayId,
            static_cast<unsigned>(Status));
        WdfObjectDelete(reinterpret_cast<WDFOBJECT>(MonitorCreateOut.MonitorObject));
        ClearSlot(slotIndex);
        response.error = "iddcx_monitor_arrival_failed";
        return response;
    }

    // Record the slot only after arrival succeeds so the failure paths above leave it clear.
    MonitorSlot& slot = m_Slots[slotIndex];
    slot.InUse = true;
    slot.HasMonitor = true;
    slot.Monitor = MonitorCreateOut.MonitorObject;
    slot.Config = config;
    slot.Stats = std::move(stats);
    slot.HasOsIdentity = true;
    slot.OsAdapterLuid = ArrivalOut.OsAdapterLuid;
    slot.OsTargetId = ArrivalOut.OsTargetId;

    response.ok = true;
    response.error.clear();
    FillMonitorIdentity(response, slotIndex);
    PrismaIddLog(
        "monitor arrived display_id=%u connector=%u mode=%ux%u@%u dpi=%u%% sandbox=%d luid=%08X:%08X target=%u",
        config->DisplayId,
        slotIndex,
        config->Width,
        config->Height,
        config->RefreshHz,
        config->DpiScalePercent,
        config->Sandbox ? 1 : 0,
        static_cast<unsigned>(ArrivalOut.OsAdapterLuid.HighPart),
        static_cast<unsigned>(ArrivalOut.OsAdapterLuid.LowPart),
        ArrivalOut.OsTargetId);
    return response;
}

/// Departs the monitor in slotIndex and clears its handle and OS identity flags.
///
/// Returns true when no monitor exists or departure succeeded, false when slotIndex is out of
/// range or IddCxMonitorDeparture failed. IddCxMonitorDeparture consumes the IDDCX_MONITOR
/// object even when it reports an error, so the handle is cleared before checking the status
/// and never deleted or reused. InUse, Config and Stats are left for the caller to clear or
/// replace.
bool IndirectDeviceContext::RemoveMonitorFromSlot(UINT slotIndex)
{
    if (slotIndex >= m_Slots.size())
    {
        return false;
    }

    MonitorSlot& slot = m_Slots[slotIndex];
    if (!slot.HasMonitor || slot.Monitor == nullptr)
    {
        return true;
    }

    const UINT displayId = slot.Config ? slot.Config->DisplayId : 0;
    NTSTATUS Status = IddCxMonitorDeparture(slot.Monitor);

    // IddCx documents that this call destroys the IDDCX_MONITOR object. Never reuse or delete the
    // old handle, including on an error return; the error means OS departure is not confirmed.
    slot.Monitor = nullptr;
    slot.HasMonitor = false;
    slot.HasOsIdentity = false;
    if (!NT_SUCCESS(Status))
    {
        PrismaIddLog("IddCxMonitorDeparture(display %u) failed: 0x%08X", displayId, static_cast<unsigned>(Status));
        return false;
    }

    PrismaIddLog("monitor departed display_id=%u connector=%u", displayId, slotIndex);
    return true;
}

/// Replaces the monitor in slotIndex, restoring the previous config if creation fails.
///
/// Returns invalid_connector for a bad index or null config. Departs the old monitor first; if
/// departure fails the old object is already consumed, so the slot is cleared and
/// iddcx_monitor_departure_failed is returned without creating a duplicate on the connector.
/// On creation failure with a previously present monitor, recreates previousConfig as a
/// rollback and logs the outcome. The response always preserves the requested replacement's
/// failure (ok=false and identity fields stripped), even if the rollback succeeded and the
/// slot now holds a fresh arrival identity. An exception-safe cleanup guard inspects the final
/// live slot on every exit (including stack unwinding) and erases the owner lease only when no
/// monitor for the owner display id remains, so normal replacement and successful rollback keep
/// the legitimate lease.
ControlResponse IndirectDeviceContext::ReplaceMonitorInSlot(
    UINT slotIndex,
    const std::shared_ptr<MonitorConfig>& config)
{
    ControlResponse response;
    if (slotIndex >= m_Slots.size() || !config)
    {
        response.error = "invalid_connector";
        return response;
    }

    std::shared_ptr<MonitorConfig> previousConfig = m_Slots[slotIndex].Config;
    const bool hadMonitor = m_Slots[slotIndex].HasMonitor;
    const UINT ownerDisplayId = previousConfig ? previousConfig->DisplayId : config->DisplayId;
    [[maybe_unused]] const auto cleanupOwnerLease = OnScopeExit([this, ownerDisplayId]() {
        const int liveSlot = FindSlotByDisplayId(ownerDisplayId);
        if (liveSlot < 0 || !m_Slots[liveSlot].HasMonitor || m_Slots[liveSlot].Monitor == nullptr)
        {
            EraseMonitorOwner(this, ownerDisplayId);
        }
    });
    if (!RemoveMonitorFromSlot(slotIndex))
    {
        // The departure call consumed the old object. Do not create a possible duplicate on the
        // same connector when the OS did not confirm departure.
        ClearSlot(slotIndex);
        response.error = "iddcx_monitor_departure_failed";
        return response;
    }

    response = CreateMonitorInSlot(slotIndex, config);
    if (response.ok)
    {
        return response;
    }

    // Roll back by recreating the previous config; the restored monitor gets a new arrival
    // identity, so the failed response below must not expose any identity.
    if (hadMonitor && previousConfig)
    {
        PrismaIddLog("restoring previous mode for display %u after replacement failure", previousConfig->DisplayId);
        ControlResponse rollback = CreateMonitorInSlot(slotIndex, previousConfig);
        if (rollback.ok)
        {
            PrismaIddLog("previous mode restored for display %u; requested replacement still failed", previousConfig->DisplayId);
        }
        else
        {
            PrismaIddLog(
                "failed to restore previous mode for display %u: %s",
                previousConfig->DisplayId,
                rollback.error.c_str());
        }
    }
    // Clear the slot when neither the requested nor the previous display ended up present; the
    // cleanup guard erases the lease based on the final live-slot state on every exit path.
    if (FindSlotByDisplayId(ownerDisplayId) < 0)
    {
        ClearSlot(slotIndex);
    }

    // Preserve the original create/arrival error. ok=false always means the requested mode was not
    // applied, even if the old mode was restored and now has a new OS target identity.
    response.ok = false;
    response.has_os_identity = false;
    response.has_connector_index = false;
    response.container_id.clear();
    return response;
}

/// Creates only a previously unknown command.display_id.
///
/// Any existing ID returns display_already_exists before geometry or IddCx mutation. Every
/// external create requires create_owned and a lease; only the internal headless bootstrap is
/// exempt. The lease is registered before IddCx arrival and rolled back on every failure, so a lost
/// response can be cleaned up later with the same token, never with the numeric ID alone.
ControlResponse IndirectDeviceContext::HandleCreate(const ControlCommand& command, bool autoCreated)
{
    ControlResponse response;
    const int existingSlot = FindSlotByDisplayId(command.display_id);
    if (const char* error = ValidateIddCreateCommand(command, existingSlot >= 0, autoCreated))
    {
        PrismaIddLog(
            "create rejected before execution for display_id=%u: %s",
            command.display_id,
            error);
        response.error = error;
        return response;
    }
    if (!IsValidGeometry(command.width, command.height, command.refresh_hz))
    {
        PrismaIddLog(
            "create rejected: invalid geometry display_id=%u %ux%u@%u",
            command.display_id,
            command.width,
            command.height,
            command.refresh_hz);
        response.error = "invalid_geometry";
        return response;
    }

    int freeSlot = AllocateSlot();
    if (freeSlot < 0)
    {
        PrismaIddLog(
            "create rejected: connector budget exhausted for display_id=%u (max=%u)",
            command.display_id,
            kMaxMonitors);
        response.error = "monitor_limit";
        return response;
    }

    auto config = std::make_shared<MonitorConfig>();
    config->DisplayId = command.display_id;
    config->Width = command.width;
    config->Height = command.height;
    config->RefreshHz = command.refresh_hz;
    config->DpiScalePercent = ClampDpi(command.dpi_scale_percent);
    config->Hdr = command.hdr;
    config->Sandbox = command.sandbox;
    config->AutoCreated = autoCreated;
    GenerateContainerId(command.display_id, config->ContainerId);
    PrismaIddLog(
        "create request display_id=%u slot=%d mode=%ux%u@%u",
        command.display_id,
        freeSlot,
        command.width,
        command.height,
        command.refresh_hz);
    const std::string ownerToken = GetIddOwnerToken(command);
    const bool owned = command.op == "create_owned";
    if (owned)
    {
        // Allocate the lease before IddCx side effects so a successful arrival is always removable.
        SetMonitorOwner(this, command.display_id, ownerToken);
    }
    const auto hasActiveCreatedSlot = [&]() {
        const int slotIndex = FindSlotByDisplayId(command.display_id);
        return slotIndex >= 0 && m_Slots[slotIndex].HasMonitor &&
               m_Slots[slotIndex].Monitor != nullptr;
    };
    try
    {
        response = CreateMonitorInSlot(static_cast<UINT>(freeSlot), config);
    }
    catch (...)
    {
        // Response construction can throw after arrival published the slot. Preserve the lease
        // whenever that exact monitor survives so unconfirmed-create compensation can remove it.
        ResolveIddOwnerAfterCreateFailure(
            owned,
            hasActiveCreatedSlot(),
            this,
            command.display_id,
            &EraseMonitorOwnerForControl);
        throw;
    }
    if (!response.ok)
    {
        ResolveIddOwnerAfterCreateFailure(
            owned,
            hasActiveCreatedSlot(),
            this,
            command.display_id,
            &EraseMonitorOwnerForControl);
    }
    return response;
}

/// Resizes the existing monitor only after resize_owned proves the current session lease.
///
/// Rejects invalid geometry with invalid_geometry and unknown display_id with
/// display_not_found. Legacy resize, missing tokens and mismatches are rejected before config
/// publication or IddCx side effects. DPI-only changes require the same authorization as geometry
/// replacement. A successful or rolled-back replacement keeps the original lease.
ControlResponse IndirectDeviceContext::HandleResize(const ControlCommand& command)
{
    ControlResponse response;
    if (!IsValidGeometry(command.width, command.height, command.refresh_hz))
    {
        PrismaIddLog(
            "resize rejected: invalid geometry display_id=%u %ux%u@%u",
            command.display_id,
            command.width,
            command.height,
            command.refresh_hz);
        response.error = "invalid_geometry";
        return response;
    }

    int slotIndex = FindSlotByDisplayId(command.display_id);
    if (slotIndex < 0)
    {
        // display_id is a PrismaDesk protocol identity, not a DXGI output ordinal. Do not guess a
        // monitor from enumeration order or implicitly turn a mistargeted resize into a create.
        PrismaIddLog("resize rejected: display_id=%u not found", command.display_id);
        response.error = "display_not_found";
        return response;
    }

    const std::string currentOwner = GetMonitorOwner(this, command.display_id);
    if (const char* error = ValidateIddResizeCommand(command, currentOwner))
    {
        // Authorize before copying or publishing config, and before either DPI-only updates or
        // ReplaceMonitorInSlot() can departure the current generation.
        PrismaIddLog(
            "resize rejected before execution for display_id=%u: %s",
            command.display_id,
            error);
        response.error = error;
        return response;
    }

    auto& slot = m_Slots[slotIndex];
    auto config = std::make_shared<MonitorConfig>(*slot.Config);
    if (config->Width == command.width &&
        config->Height == command.height &&
        config->RefreshHz == command.refresh_hz)
    {
        config->DpiScalePercent = ClampDpi(command.dpi_scale_percent);
        slot.Config = config;
        response.ok = slot.HasMonitor;
        if (response.ok)
        {
            FillMonitorIdentity(response, static_cast<UINT>(slotIndex));
        }
        else
        {
            response.error = "monitor_not_arrived";
        }
        PrismaIddLog(
            "resize display_id=%u mode unchanged %ux%u@%u",
            command.display_id,
            command.width,
            command.height,
            command.refresh_hz);
        return response;
    }

    PrismaIddLog(
        "resize request display_id=%u slot=%d -> %ux%u@%u",
        command.display_id,
        slotIndex,
        command.width,
        command.height,
        command.refresh_hz);
    config->Width = command.width;
    config->Height = command.height;
    config->RefreshHz = command.refresh_hz;
    config->DpiScalePercent = ClampDpi(command.dpi_scale_percent);

    return ReplaceMonitorInSlot(static_cast<UINT>(slotIndex), config);
}

/// Departs command.display_id only after its session lease check passes.
///
/// Legacy remove and missing or mismatched tokens are rejected before departure. Once
/// authorized, the slot and lease are cleared even if departure fails because
/// IddCxMonitorDeparture consumes the monitor object.
ControlResponse IndirectDeviceContext::HandleRemove(const ControlCommand& command)
{
    ControlResponse response;
    int slotIndex = FindSlotByDisplayId(command.display_id);
    if (slotIndex < 0)
    {
        PrismaIddLog("remove rejected: display_id=%u not found", command.display_id);
        response.error = "display_not_found";
        return response;
    }

    const std::string currentOwner = GetMonitorOwner(this, command.display_id);
    if (const char* error = ValidateIddRemoveCommand(command, currentOwner))
    {
        PrismaIddLog(
            "remove rejected before departure for display_id=%u: %s",
            command.display_id,
            error);
        response.error = error;
        return response;
    }

    PrismaIddLog("remove request display_id=%u slot=%d", command.display_id, slotIndex);
    const bool departed = RemoveMonitorFromSlot(static_cast<UINT>(slotIndex));
    // Clear regardless: a failed departure still consumed the monitor object.
    EraseMonitorOwner(this, command.display_id);
    ClearSlot(static_cast<UINT>(slotIndex));
    if (!departed)
    {
        response.error = "iddcx_monitor_departure_failed";
        return response;
    }
    response.ok = true;
    return response;
}

/// Checks whether a host process ID is still running; conservatively returns true when access
/// is denied so higher-privilege host processes are never mistaken for exited orphans.
bool IsOwnerProcessAlive(std::uint32_t pid)
{
    if (pid == 0)
    {
        return false;
    }
    HANDLE proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
    if (proc == nullptr)
    {
        return GetLastError() != ERROR_INVALID_PARAMETER;
    }
    DWORD exitCode = 0;
    const BOOL gotExit = GetExitCodeProcess(proc, &exitCode);
    CloseHandle(proc);
    return !gotExit || exitCode == STILL_ACTIVE;
}

/// Reclaims non-auto-created monitor slots whose `<hex_pid>-<hex_ts>-<hex_seq>` owner process
/// has exited. Slots with arbitrary lease formats or live/inaccessible PIDs are left untouched.
ControlResponse IndirectDeviceContext::HandleReclaimOrphans()
{
    ControlResponse response;
    UINT reclaimed = 0;
    for (UINT i = 0; i < static_cast<UINT>(m_Slots.size()); ++i)
    {
        if (!m_Slots[i].InUse || !m_Slots[i].Config || m_Slots[i].Config->AutoCreated)
        {
            continue;
        }
        const UINT displayId = m_Slots[i].Config->DisplayId;
        const std::string currentOwner = GetMonitorOwner(this, displayId);
        std::uint32_t ownerPid = 0;
        if (!ParseOwnerTokenPid(currentOwner, ownerPid))
        {
            continue;
        }
        if (IsOwnerProcessAlive(ownerPid))
        {
            continue;
        }
        PrismaIddLog(
            "reclaiming orphaned display_id=%u slot=%u from exited pid=%u",
            displayId,
            i,
            ownerPid);
        (void)RemoveMonitorFromSlot(i);
        EraseMonitorOwner(this, displayId);
        ClearSlot(i);
        ++reclaimed;
    }
    PrismaIddLog("reclaim_orphans completed: reclaimed=%u", reclaimed);
    response.ok = true;
    return response;
}
} // namespace PrismaDeskIdd

// ---------------------------------------------------------------------------------------------
// DDI callbacks and WDF entry points
// ---------------------------------------------------------------------------------------------

/// Driver entry point: initializes logging and creates the WDF driver with IddDeviceAdd.
extern "C" DRIVER_INITIALIZE DriverEntry;

/// WDF device-add callback that configures IddCx and creates the device context.
EVT_WDF_DRIVER_DEVICE_ADD IddDeviceAdd;
/// WDF D0 power-entry callback that starts adapter initialization or restarts the pipe.
EVT_WDF_DEVICE_D0_ENTRY IddDeviceD0Entry;
/// WDF D0 power-exit callback that stops the control pipe.
EVT_WDF_DEVICE_D0_EXIT IddDeviceD0Exit;
/// WDF device cleanup callback that shuts down and deletes the device context.
EVT_WDF_OBJECT_CONTEXT_CLEANUP IddDeviceCleanup;

/// IddCx callback reporting completion of IddCxAdapterInitAsync.
EVT_IDD_CX_ADAPTER_INIT_FINISHED IddAdapterInitFinished;
/// IddCx callback invoked when the OS commits display modes; this driver takes no action.
EVT_IDD_CX_ADAPTER_COMMIT_MODES IddAdapterCommitModes;
/// IddCx callback that parses a monitor description; reports zero modes because no EDID is used.
EVT_IDD_CX_PARSE_MONITOR_DESCRIPTION IddParseMonitorDescription;
/// IddCx callback that reports the single default mode from MonitorConfig.
EVT_IDD_CX_MONITOR_GET_DEFAULT_DESCRIPTION_MODES IddMonitorGetDefaultModes;
/// IddCx callback that reports the single target mode from MonitorConfig.
EVT_IDD_CX_MONITOR_QUERY_TARGET_MODES IddMonitorQueryModes;
/// IddCx callback that hands a swap chain to IndirectMonitorContext::AssignSwapChain.
EVT_IDD_CX_MONITOR_ASSIGN_SWAPCHAIN IddMonitorAssignSwapChain;
/// IddCx callback that tears down the swap-chain processor via UnassignSwapChain.
EVT_IDD_CX_MONITOR_UNASSIGN_SWAPCHAIN IddMonitorUnassignSwapChain;

/// DLL entry point required by the module loader; performs no work for any reason code.
extern "C" BOOL WINAPI DllMain(_In_ HINSTANCE hInstance, _In_ UINT dwReason, _In_opt_ LPVOID lpReserved)
{
    UNREFERENCED_PARAMETER(hInstance);
    UNREFERENCED_PARAMETER(lpReserved);
    UNREFERENCED_PARAMETER(dwReason);
    return TRUE;
}

/// Initializes logging and creates the WDF driver, registering IddDeviceAdd.
///
/// Returns the WdfDriverCreate status; failures are logged and propagated to the loader.
_Use_decl_annotations_
extern "C" NTSTATUS DriverEntry(PDRIVER_OBJECT pDriverObject, PUNICODE_STRING pRegistryPath)
{
    PrismaIddInitLogging();
    PrismaIddLog("PrismaDesk IDD driver entry");

    WDF_DRIVER_CONFIG Config;
    WDF_OBJECT_ATTRIBUTES Attributes;
    WDF_OBJECT_ATTRIBUTES_INIT(&Attributes);
    WDF_DRIVER_CONFIG_INIT(&Config, IddDeviceAdd);

    NTSTATUS Status = WdfDriverCreate(pDriverObject, pRegistryPath, &Attributes, &Config, WDF_NO_HANDLE);
    if (!NT_SUCCESS(Status))
    {
        PrismaIddLog("WdfDriverCreate failed: 0x%08X", static_cast<unsigned>(Status));
    }
    return Status;
}

/// Registers PnP power and IddCx callbacks, creates the WDF device and attaches an
/// IndirectDeviceContext.
///
/// Callback registration happens before IddCxDeviceInitialize, and the device context is
/// allocated last so IddDeviceCleanup can delete it during teardown. Returns a failing
/// NTSTATUS from IddCxDeviceInitConfig, WdfDeviceCreate or IddCxDeviceInitialize, or
/// STATUS_INSUFFICIENT_RESOURCES when the context allocation throws.
_Use_decl_annotations_
NTSTATUS IddDeviceAdd(WDFDRIVER Driver, PWDFDEVICE_INIT pDeviceInit)
{
    UNREFERENCED_PARAMETER(Driver);

    WDF_PNPPOWER_EVENT_CALLBACKS PnpPowerCallbacks;
    WDF_PNPPOWER_EVENT_CALLBACKS_INIT(&PnpPowerCallbacks);
    PnpPowerCallbacks.EvtDeviceD0Entry = IddDeviceD0Entry;
    PnpPowerCallbacks.EvtDeviceD0Exit = IddDeviceD0Exit;
    WdfDeviceInitSetPnpPowerEventCallbacks(pDeviceInit, &PnpPowerCallbacks);

    IDD_CX_CLIENT_CONFIG IddConfig;
    IDD_CX_CLIENT_CONFIG_INIT(&IddConfig);
    IddConfig.EvtIddCxAdapterInitFinished = IddAdapterInitFinished;
    IddConfig.EvtIddCxParseMonitorDescription = IddParseMonitorDescription;
    IddConfig.EvtIddCxMonitorGetDefaultDescriptionModes = IddMonitorGetDefaultModes;
    IddConfig.EvtIddCxMonitorQueryTargetModes = IddMonitorQueryModes;
    IddConfig.EvtIddCxAdapterCommitModes = IddAdapterCommitModes;
    IddConfig.EvtIddCxMonitorAssignSwapChain = IddMonitorAssignSwapChain;
    IddConfig.EvtIddCxMonitorUnassignSwapChain = IddMonitorUnassignSwapChain;

    NTSTATUS Status = IddCxDeviceInitConfig(pDeviceInit, &IddConfig);
    if (!NT_SUCCESS(Status))
    {
        PrismaIddLog("IddCxDeviceInitConfig failed: 0x%08X", static_cast<unsigned>(Status));
        return Status;
    }

    WDF_OBJECT_ATTRIBUTES Attr;
    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&Attr, IndirectDeviceContextWrapper);
    Attr.EvtCleanupCallback = IddDeviceCleanup;

    WDFDEVICE Device = nullptr;
    Status = WdfDeviceCreate(&pDeviceInit, &Attr, &Device);
    if (!NT_SUCCESS(Status))
    {
        PrismaIddLog("WdfDeviceCreate failed: 0x%08X", static_cast<unsigned>(Status));
        return Status;
    }

    Status = IddCxDeviceInitialize(Device);
    if (!NT_SUCCESS(Status))
    {
        PrismaIddLog("IddCxDeviceInitialize failed: 0x%08X", static_cast<unsigned>(Status));
        return Status;
    }

    auto* pContext = WdfObjectGet_IndirectDeviceContextWrapper(Device);
    try
    {
        pContext->pContext = new PrismaDeskIdd::IndirectDeviceContext(Device);
    }
    catch (...)
    {
        // Leave the wrapper null; IddDeviceCleanup tolerates a missing context.
        pContext->pContext = nullptr;
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    return STATUS_SUCCESS;
}

/// Forwards D0 entry to the device context.
///
/// Returns STATUS_DEVICE_NOT_READY when the device context is missing, otherwise the context's
/// OnD0Entry() status.
_Use_decl_annotations_
NTSTATUS IddDeviceD0Entry(WDFDEVICE Device, WDF_POWER_DEVICE_STATE PreviousState)
{
    UNREFERENCED_PARAMETER(PreviousState);
    auto* pContext = WdfObjectGet_IndirectDeviceContextWrapper(Device);
    if (pContext == nullptr || pContext->pContext == nullptr)
    {
        return STATUS_DEVICE_NOT_READY;
    }
    return pContext->pContext->OnD0Entry();
}

/// Forwards D0 exit to the device context and always returns STATUS_SUCCESS.
_Use_decl_annotations_
NTSTATUS IddDeviceD0Exit(WDFDEVICE Device, WDF_POWER_DEVICE_STATE TargetState)
{
    UNREFERENCED_PARAMETER(TargetState);
    auto* pContext = WdfObjectGet_IndirectDeviceContextWrapper(Device);
    if (pContext != nullptr && pContext->pContext != nullptr)
    {
        pContext->pContext->OnD0Exit();
    }
    return STATUS_SUCCESS;
}

/// Shuts down the device context, deletes it and clears the wrapper pointer.
_Use_decl_annotations_
VOID IddDeviceCleanup(WDFOBJECT Object)
{
    auto* pWrapper = WdfObjectGet_IndirectDeviceContextWrapper(Object);
    if (pWrapper != nullptr && pWrapper->pContext != nullptr)
    {
        pWrapper->pContext->Shutdown();
        delete pWrapper->pContext;
        pWrapper->pContext = nullptr;
    }
}

/// Deletes the IndirectMonitorContext stored in Object's WDF context, if present.
_Use_decl_annotations_
VOID IddMonitorCleanup(WDFOBJECT Object)
{
    auto* pWrapper = WdfObjectGet_IndirectMonitorContextWrapper(Object);
    if (pWrapper != nullptr && pWrapper->pContext != nullptr)
    {
        delete pWrapper->pContext;
        pWrapper->pContext = nullptr;
    }
}

/// Starts the control channel when adapter initialization succeeds, otherwise logs the failure.
///
/// AdapterInitStatus carries the result of IddCxAdapterInitAsync; only a successful status
/// calls FinishInit(). Always returns STATUS_SUCCESS.
_Use_decl_annotations_
NTSTATUS IddAdapterInitFinished(IDDCX_ADAPTER AdapterObject, const IDARG_IN_ADAPTER_INIT_FINISHED* pInArgs)
{
    auto* pWrapper = WdfObjectGet_IndirectDeviceContextWrapper(AdapterObject);
    if (pWrapper != nullptr && pWrapper->pContext != nullptr)
    {
        if (NT_SUCCESS(pInArgs->AdapterInitStatus))
        {
            // Adapter is usable; publish readiness, bootstrap a monitor if headless, then
            // open the pipe.
            pWrapper->pContext->FinishInit();
        }
        else
        {
            PrismaIddLog("adapter initialization finished with failure: 0x%08X", static_cast<unsigned>(pInArgs->AdapterInitStatus));
        }
    }
    return STATUS_SUCCESS;
}

/// Accepts committed modes without taking action and returns STATUS_SUCCESS.
_Use_decl_annotations_
NTSTATUS IddAdapterCommitModes(IDDCX_ADAPTER AdapterObject, const IDARG_IN_COMMITMODES* pInArgs)
{
    UNREFERENCED_PARAMETER(AdapterObject);
    UNREFERENCED_PARAMETER(pInArgs);
    return STATUS_SUCCESS;
}

/// Reports zero parsed modes, NO_PREFERRED_MODE and STATUS_SUCCESS for a monitor description.
///
/// No EDID is supplied, so the driver depends entirely on the default and target mode
/// callbacks to expose its single mode.
_Use_decl_annotations_
NTSTATUS IddParseMonitorDescription(const IDARG_IN_PARSEMONITORDESCRIPTION* pInArgs, IDARG_OUT_PARSEMONITORDESCRIPTION* pOutArgs)
{
    UNREFERENCED_PARAMETER(pInArgs);
    pOutArgs->MonitorModeBufferOutputCount = 0;
    pOutArgs->PreferredMonitorModeIdx = NO_PREFERRED_MODE;
    return STATUS_SUCCESS;
}

/// Reports the monitor's single driver-origin default mode and returns STATUS_SUCCESS.
///
/// Uses MonitorConfigFor() to read the monitor's config, falling back to a default
/// MonitorConfig with a log message if none is available. When the input buffer cannot hold
/// the one mode, no mode is written and the function returns STATUS_BUFFER_TOO_SMALL only if
/// a non-zero buffer count was supplied, otherwise STATUS_SUCCESS with the required count.
_Use_decl_annotations_
NTSTATUS IddMonitorGetDefaultModes(
    IDDCX_MONITOR MonitorObject,
    const IDARG_IN_GETDEFAULTDESCRIPTIONMODES* pInArgs,
    IDARG_OUT_GETDEFAULTDESCRIPTIONMODES* pOutArgs)
{
    std::shared_ptr<MonitorConfig> config = MonitorConfigFor(MonitorObject);
    MonitorConfig fallback;
    const MonitorConfig* activeConfig = config ? config.get() : &fallback;
    if (!config)
    {
        PrismaIddLog("default-modes callback had no monitor config; reporting fallback mode");
    }

    // One mode is always reported; a zero-capacity query only returns the required count.
    const UINT modeCount = 1;
    pOutArgs->DefaultMonitorModeBufferOutputCount = modeCount;
    pOutArgs->PreferredMonitorModeIdx = 0;
    if (pInArgs->DefaultMonitorModeBufferInputCount < modeCount)
    {
        return pInArgs->DefaultMonitorModeBufferInputCount > 0 ? STATUS_BUFFER_TOO_SMALL : STATUS_SUCCESS;
    }

    pInArgs->pDefaultMonitorModes[0] = CreateIddCxMonitorMode(
        activeConfig->Width,
        activeConfig->Height,
        activeConfig->RefreshHz,
        IDDCX_MONITOR_MODE_ORIGIN_DRIVER);
    return STATUS_SUCCESS;
}

/// Reports the monitor's single target mode and returns STATUS_SUCCESS.
///
/// Uses MonitorConfigFor() with the same fallback config and log message as the default modes
/// callback. The output count is always 1; the mode is written only when the input buffer
/// holds at least one entry.
_Use_decl_annotations_
NTSTATUS IddMonitorQueryModes(
    IDDCX_MONITOR MonitorObject,
    const IDARG_IN_QUERYTARGETMODES* pInArgs,
    IDARG_OUT_QUERYTARGETMODES* pOutArgs)
{
    std::shared_ptr<MonitorConfig> config = MonitorConfigFor(MonitorObject);
    MonitorConfig fallback;
    const MonitorConfig* activeConfig = config ? config.get() : &fallback;
    if (!config)
    {
        PrismaIddLog("target-modes callback had no monitor config; reporting fallback mode");
    }

    // One target mode is always reported; write it only when the caller supplied space.
    pOutArgs->TargetModeBufferOutputCount = 1;
    if (pInArgs->TargetModeBufferInputCount >= 1)
    {
        pInArgs->pTargetModes[0] = CreateIddCxTargetMode(activeConfig->Width, activeConfig->Height, activeConfig->RefreshHz);
    }
    return STATUS_SUCCESS;
}

/// Hands the assigned swap chain to the monitor context and always returns STATUS_SUCCESS.
///
/// Exceptions from AssignSwapChain() are treated as assignment failure. The driver now owns
/// the swap chain, so when assignment fails or no monitor context exists the swap-chain WDF
/// object is deleted here instead of being handed to a processor.
_Use_decl_annotations_
NTSTATUS IddMonitorAssignSwapChain(IDDCX_MONITOR MonitorObject, const IDARG_IN_SETSWAPCHAIN* pInArgs)
{
    auto* pWrapper = WdfObjectGet_IndirectMonitorContextWrapper(MonitorObject);
    if (pWrapper != nullptr && pWrapper->pContext != nullptr)
    {
        bool assigned = false;
        try
        {
            assigned = pWrapper->pContext->AssignSwapChain(
                pInArgs->hSwapChain,
                pInArgs->RenderAdapterLuid,
                pInArgs->hNextSurfaceAvailable);
        }
        catch (...)
        {
            assigned = false;
        }
        if (!assigned)
        {
            // No processor took ownership; delete the swap-chain object so IddCx can issue
            // a new one.
            WdfObjectDelete(reinterpret_cast<WDFOBJECT>(pInArgs->hSwapChain));
        }
        return STATUS_SUCCESS;
    }
    PrismaIddLog("AssignSwapChain called without monitor context");
    // No monitor context exists to consume the swap chain; release it.
    WdfObjectDelete(reinterpret_cast<WDFOBJECT>(pInArgs->hSwapChain));
    return STATUS_SUCCESS;
}

/// Tears down the monitor's swap-chain processor when the monitor context exists.
///
/// Always returns STATUS_SUCCESS.
_Use_decl_annotations_
NTSTATUS IddMonitorUnassignSwapChain(IDDCX_MONITOR MonitorObject)
{
    auto* pWrapper = WdfObjectGet_IndirectMonitorContextWrapper(MonitorObject);
    if (pWrapper != nullptr && pWrapper->pContext != nullptr)
    {
        pWrapper->pContext->UnassignSwapChain();
    }
    return STATUS_SUCCESS;
}
