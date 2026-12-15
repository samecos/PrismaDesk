#include "Driver.h"
#include "Log.h"

#include <cstring>
#include <memory>

using namespace PrismaDeskIdd;
using namespace Microsoft::WRL;

EVT_WDF_OBJECT_CONTEXT_CLEANUP IddMonitorCleanup;

namespace
{
constexpr UINT kDefaultHeadlessWidth = 1920;
constexpr UINT kDefaultHeadlessHeight = 1080;
constexpr UINT kDefaultHeadlessRefreshHz = 60;

struct IndirectDeviceContextWrapper
{
    IndirectDeviceContext* pContext = nullptr;
};

struct IndirectMonitorContextWrapper
{
    IndirectMonitorContext* pContext = nullptr;
};

WDF_DECLARE_CONTEXT_TYPE(IndirectDeviceContextWrapper);
WDF_DECLARE_CONTEXT_TYPE(IndirectMonitorContextWrapper);

SRWLOCK g_pendingConfigLock = SRWLOCK_INIT;
std::shared_ptr<MonitorConfig> g_pendingMonitorConfig;
// Serializes the complete pending-config -> IddCxMonitorCreate -> callback sequence across all
// device instances so one create cannot overwrite or clear another's mode configuration.
SRWLOCK g_monitorCreateLock = SRWLOCK_INIT;
volatile LONG g_pipeOwnerAssigned = 0;

void SetPendingMonitorConfig(std::shared_ptr<MonitorConfig> config)
{
    AcquireSRWLockExclusive(&g_pendingConfigLock);
    g_pendingMonitorConfig = std::move(config);
    ReleaseSRWLockExclusive(&g_pendingConfigLock);
}

std::shared_ptr<MonitorConfig> GetPendingMonitorConfig()
{
    AcquireSRWLockShared(&g_pendingConfigLock);
    std::shared_ptr<MonitorConfig> config = g_pendingMonitorConfig;
    ReleaseSRWLockShared(&g_pendingConfigLock);
    return config;
}

class ScopedPendingConfig
{
public:
    explicit ScopedPendingConfig(const std::shared_ptr<MonitorConfig>& config)
    {
        AcquireSRWLockExclusive(&g_monitorCreateLock);
        SetPendingMonitorConfig(config);
    }

    ~ScopedPendingConfig()
    {
        SetPendingMonitorConfig(nullptr);
        ReleaseSRWLockExclusive(&g_monitorCreateLock);
    }

    ScopedPendingConfig(const ScopedPendingConfig&) = delete;
    ScopedPendingConfig& operator=(const ScopedPendingConfig&) = delete;
};

class CriticalSectionGuard
{
public:
    explicit CriticalSectionGuard(CRITICAL_SECTION& lock) : m_lock(lock)
    {
        EnterCriticalSection(&m_lock);
    }

    ~CriticalSectionGuard()
    {
        LeaveCriticalSection(&m_lock);
    }

    CriticalSectionGuard(const CriticalSectionGuard&) = delete;
    CriticalSectionGuard& operator=(const CriticalSectionGuard&) = delete;

private:
    CRITICAL_SECTION& m_lock;
};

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
    for (size_t i = 0; i < 8; ++i)
    {
        writeHex((i < 2 ? 19 : 20) + i * 2, guid.Data4[i], 2);
    }
    return text;
}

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

IDDCX_MONITOR_MODE CreateIddCxMonitorMode(DWORD Width, DWORD Height, DWORD VSync, IDDCX_MONITOR_MODE_ORIGIN Origin = IDDCX_MONITOR_MODE_ORIGIN_DRIVER)
{
    IDDCX_MONITOR_MODE Mode = {};
    Mode.Size = sizeof(Mode);
    Mode.Origin = Origin;
    FillSignalInfo(Mode.MonitorVideoSignalInfo, Width, Height, VSync, true);
    return Mode;
}

IDDCX_TARGET_MODE CreateIddCxTargetMode(DWORD Width, DWORD Height, DWORD VSync)
{
    IDDCX_TARGET_MODE Mode = {};
    Mode.Size = sizeof(Mode);
    FillSignalInfo(Mode.TargetVideoSignalInfo.targetVideoSignalInfo, Width, Height, VSync, false);
    return Mode;
}

bool IsValidGeometry(UINT width, UINT height, UINT refreshHz)
{
    return width >= 640 && width <= 7680 &&
           height >= 480 && height <= 4320 &&
           refreshHz >= 24 && refreshHz <= 360;
}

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
// Direct3DDevice / SwapChainProcessor
// ---------------------------------------------------------------------------------------------

Direct3DDevice::Direct3DDevice(LUID AdapterLuid) : AdapterLuid(AdapterLuid)
{
}

Direct3DDevice::Direct3DDevice()
{
    AdapterLuid = LUID{};
}

HRESULT Direct3DDevice::Init()
{
    HRESULT hr = CreateDXGIFactory2(0, IID_PPV_ARGS(&DxgiFactory));
    if (FAILED(hr))
    {
        return hr;
    }

    hr = DxgiFactory->EnumAdapterByLuid(AdapterLuid, IID_PPV_ARGS(&Adapter));
    if (FAILED(hr))
    {
        return hr;
    }

    hr = D3D11CreateDevice(
        Adapter.Get(),
        D3D_DRIVER_TYPE_UNKNOWN,
        nullptr,
        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        nullptr,
        0,
        D3D11_SDK_VERSION,
        &Device,
        nullptr,
        &DeviceContext);
    return hr;
}

SwapChainProcessor::SwapChainProcessor(IDDCX_SWAPCHAIN hSwapChain, std::shared_ptr<Direct3DDevice> Device, HANDLE NewFrameEvent)
    : m_hSwapChain(hSwapChain), m_Device(Device), m_hAvailableBufferEvent(NewFrameEvent)
{
    HANDLE terminateEvent = CreateEvent(nullptr, FALSE, FALSE, nullptr);
    if (terminateEvent != nullptr)
    {
        m_hTerminateEvent.Attach(terminateEvent);
        HANDLE thread = CreateThread(nullptr, 0, RunThread, this, 0, nullptr);
        if (thread != nullptr)
        {
            m_hThread.Attach(thread);
            m_valid = true;
        }
    }
}

SwapChainProcessor::~SwapChainProcessor()
{
    if (m_hTerminateEvent.Get() != nullptr)
    {
        SetEvent(m_hTerminateEvent.Get());
    }
    if (m_hThread.Get() != nullptr)
    {
        WaitForSingleObject(m_hThread.Get(), INFINITE);
    }
}

DWORD CALLBACK SwapChainProcessor::RunThread(LPVOID Argument)
{
    reinterpret_cast<SwapChainProcessor*>(Argument)->Run();
    return 0;
}

void SwapChainProcessor::Run()
{
    DWORD AvTask = 0;
    HANDLE AvTaskHandle = AvSetMmThreadCharacteristicsW(L"Distribution", &AvTask);

    RunCore();

    // Delete the swap-chain object when processing stops so the system can hand out a new one.
    WdfObjectDelete(reinterpret_cast<WDFOBJECT>(m_hSwapChain));
    m_hSwapChain = nullptr;

    if (AvTaskHandle != nullptr)
    {
        AvRevertMmThreadCharacteristics(AvTaskHandle);
    }
}

void SwapChainProcessor::RunCore()
{
    ComPtr<IDXGIDevice> DxgiDevice;
    HRESULT hr = m_Device->Device.As(&DxgiDevice);
    if (FAILED(hr))
    {
        return;
    }

    IDARG_IN_SWAPCHAINSETDEVICE SetDevice = {};
    SetDevice.pDevice = DxgiDevice.Get();
    hr = IddCxSwapChainSetDevice(m_hSwapChain, &SetDevice);
    if (FAILED(hr))
    {
        return;
    }

    for (;;)
    {
        ComPtr<IDXGIResource> AcquiredBuffer;
        IDARG_OUT_RELEASEANDACQUIREBUFFER Buffer = {};
        hr = IddCxSwapChainReleaseAndAcquireBuffer(m_hSwapChain, &Buffer);

        if (hr == E_PENDING)
        {
            HANDLE WaitHandles[] = {m_hAvailableBufferEvent, m_hTerminateEvent.Get()};
            DWORD WaitResult = WaitForMultipleObjects(ARRAYSIZE(WaitHandles), WaitHandles, FALSE, 16);
            if (WaitResult == WAIT_OBJECT_0 || WaitResult == WAIT_TIMEOUT)
            {
                continue;
            }
            if (WaitResult == WAIT_OBJECT_0 + 1)
            {
                break;
            }
            break;
        }
        else if (SUCCEEDED(hr))
        {
            AcquiredBuffer.Attach(Buffer.MetaData.pSurface);
            AcquiredBuffer.Reset();

            hr = IddCxSwapChainFinishedProcessingFrame(m_hSwapChain);
            if (FAILED(hr))
            {
                break;
            }
        }
        else
        {
            break;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// IndirectMonitorContext
// ---------------------------------------------------------------------------------------------

IndirectMonitorContext::IndirectMonitorContext(IDDCX_MONITOR Monitor, std::shared_ptr<MonitorConfig> Config)
    : m_Monitor(Monitor), m_Config(std::move(Config))
{
}

IndirectMonitorContext::~IndirectMonitorContext()
{
    m_ProcessingThread.reset();
}

bool IndirectMonitorContext::AssignSwapChain(IDDCX_SWAPCHAIN SwapChain, LUID RenderAdapter, HANDLE NewFrameEvent)
{
    try
    {
        m_ProcessingThread.reset();

        auto Device = std::make_shared<Direct3DDevice>(RenderAdapter);
        if (FAILED(Device->Init()))
        {
            return false;
        }

        auto processor = std::make_unique<SwapChainProcessor>(SwapChain, Device, NewFrameEvent);
        if (!processor->IsValid())
        {
            PrismaIddLog("failed to create swap-chain processing thread");
            return false;
        }
        m_ProcessingThread = std::move(processor);
        return true;
    }
    catch (...)
    {
        PrismaIddLog("exception while assigning swap chain");
        return false;
    }
}

void IndirectMonitorContext::UnassignSwapChain()
{
    m_ProcessingThread.reset();
}

// ---------------------------------------------------------------------------------------------
// IndirectDeviceContext
// ---------------------------------------------------------------------------------------------

IndirectDeviceContext::IndirectDeviceContext(WDFDEVICE WdfDevice)
    : m_WdfDevice(WdfDevice), m_Adapter(nullptr)
{
    InitializeCriticalSection(&m_Lock);
    m_LockInitialized = true;
}

IndirectDeviceContext::~IndirectDeviceContext()
{
    Shutdown();
    if (m_LockInitialized)
    {
        DeleteCriticalSection(&m_Lock);
        m_LockInitialized = false;
    }
}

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
            return STATUS_DEVICE_NOT_READY;
        }
        m_Adapter = AdapterInitOut.AdapterObject;
        auto* pContext = WdfObjectGet_IndirectDeviceContextWrapper(AdapterInitOut.AdapterObject);
        pContext->pContext = this;
        PrismaIddLog("adapter init started");
    }
    else
    {
        PrismaIddLog("IddCxAdapterInitAsync failed: 0x%08X", static_cast<unsigned>(Status));
    }
    return Status;
}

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

void IndirectDeviceContext::StartControlChannelLocked()
{
    if (m_PipeStarted || m_ShuttingDown || !m_AdapterReady)
    {
        return;
    }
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
        m_PipeServer.Stop();
    }
    {
        CriticalSectionGuard guard(m_Lock);
        if (m_OwnsPipe)
        {
            m_OwnsPipe = false;
            InterlockedExchange(&g_pipeOwnerAssigned, 0);
        }
    }
}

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

void IndirectDeviceContext::OnD0Exit()
{
    StopControlChannel();
}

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

    m_PipeServer.Stop();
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
        m_Adapter = nullptr;
        m_AdapterReady = false;
        m_PipeStarted = false;
    }
    PrismaIddLog("device context shut down");
}

bool IndirectDeviceContext::TryCountDisplayOutputs(UINT& outputCount)
{
    outputCount = 0;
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
        for (UINT outputIndex = 0;; ++outputIndex)
        {
            ComPtr<IDXGIOutput> output;
            hr = adapter->EnumOutputs(outputIndex, &output);
            if (hr == DXGI_ERROR_NOT_FOUND)
            {
                break;
            }
            if (FAILED(hr))
            {
                PrismaIddLog("EnumOutputs(%u, %u) failed: 0x%08X", adapterIndex, outputIndex, static_cast<unsigned>(hr));
                return false;
            }
            ++outputCount;
        }
    }
    return true;
}

void IndirectDeviceContext::EnsureDefaultMonitorIfHeadless()
{
    UINT outputCount = 0;
    if (!TryCountDisplayOutputs(outputCount))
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
    ApplyCommand(command, true);
}

ControlResponse IndirectDeviceContext::ApplyCommand(const ControlCommand& command, bool autoCreated)
{
    CriticalSectionGuard guard(m_Lock);
    ControlResponse response;
    if (m_ShuttingDown || !m_AdapterReady || m_Adapter == nullptr)
    {
        response.error = "adapter_not_ready";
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
                response.ok = true;
                break;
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

    response.request_id = command.request_id;
    response.op = command.op;
    response.display_id = command.display_id;
    response.max_monitors = kMaxMonitors;
    response.active_monitors = ActiveMonitorCount();
    return response;
}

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

void IndirectDeviceContext::ClearSlot(UINT slotIndex)
{
    if (slotIndex >= m_Slots.size())
    {
        return;
    }
    MonitorSlot& slot = m_Slots[slotIndex];
    slot.Monitor = nullptr;
    slot.HasMonitor = false;
    slot.InUse = false;
    slot.Config.reset();
    slot.HasOsIdentity = false;
    slot.OsAdapterLuid = LUID{};
    slot.OsTargetId = 0;
}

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

    WDF_OBJECT_ATTRIBUTES Attr;
    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&Attr, IndirectMonitorContextWrapper);
    Attr.EvtCleanupCallback = IddMonitorCleanup;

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
    try
    {
        monitorContext = new IndirectMonitorContext(MonitorCreateOut.MonitorObject, config);
    }
    catch (...)
    {
        PrismaIddLog("failed to allocate monitor context for display %u", config->DisplayId);
        WdfObjectDelete(reinterpret_cast<WDFOBJECT>(MonitorCreateOut.MonitorObject));
        ClearSlot(slotIndex);
        response.error = "monitor_context_allocation_failed";
        return response;
    }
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

    MonitorSlot& slot = m_Slots[slotIndex];
    slot.InUse = true;
    slot.HasMonitor = true;
    slot.Monitor = MonitorCreateOut.MonitorObject;
    slot.Config = config;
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
    if (FindSlotByDisplayId(previousConfig ? previousConfig->DisplayId : config->DisplayId) < 0)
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

ControlResponse IndirectDeviceContext::HandleCreate(const ControlCommand& command, bool autoCreated)
{
    ControlResponse response;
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

    int existingSlot = FindSlotByDisplayId(command.display_id);
    if (existingSlot >= 0)
    {
        auto config = std::make_shared<MonitorConfig>(*m_Slots[existingSlot].Config);
        const bool geometryChanged = config->Width != command.width ||
                                     config->Height != command.height ||
                                     config->RefreshHz != command.refresh_hz;
        config->Width = command.width;
        config->Height = command.height;
        config->RefreshHz = command.refresh_hz;
        config->DpiScalePercent = ClampDpi(command.dpi_scale_percent);
        config->Hdr = command.hdr;
        config->Sandbox = command.sandbox;
        config->AutoCreated = config->AutoCreated || autoCreated;
        if (!geometryChanged && m_Slots[existingSlot].HasMonitor)
        {
            m_Slots[existingSlot].Config = config;
            response.ok = true;
            FillMonitorIdentity(response, static_cast<UINT>(existingSlot));
            PrismaIddLog("create for existing display %u kept current geometry", command.display_id);
            return response;
        }
        return ReplaceMonitorInSlot(static_cast<UINT>(existingSlot), config);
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
    return CreateMonitorInSlot(static_cast<UINT>(freeSlot), config);
}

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

    PrismaIddLog("remove request display_id=%u slot=%d", command.display_id, slotIndex);
    const bool departed = RemoveMonitorFromSlot(static_cast<UINT>(slotIndex));
    ClearSlot(static_cast<UINT>(slotIndex));
    if (!departed)
    {
        response.error = "iddcx_monitor_departure_failed";
        return response;
    }
    response.ok = true;
    return response;
}
} // namespace PrismaDeskIdd

// ---------------------------------------------------------------------------------------------
// DDI callbacks and WDF entry points
// ---------------------------------------------------------------------------------------------

extern "C" DRIVER_INITIALIZE DriverEntry;

EVT_WDF_DRIVER_DEVICE_ADD IddDeviceAdd;
EVT_WDF_DEVICE_D0_ENTRY IddDeviceD0Entry;
EVT_WDF_DEVICE_D0_EXIT IddDeviceD0Exit;
EVT_WDF_OBJECT_CONTEXT_CLEANUP IddDeviceCleanup;

EVT_IDD_CX_ADAPTER_INIT_FINISHED IddAdapterInitFinished;
EVT_IDD_CX_ADAPTER_COMMIT_MODES IddAdapterCommitModes;
EVT_IDD_CX_PARSE_MONITOR_DESCRIPTION IddParseMonitorDescription;
EVT_IDD_CX_MONITOR_GET_DEFAULT_DESCRIPTION_MODES IddMonitorGetDefaultModes;
EVT_IDD_CX_MONITOR_QUERY_TARGET_MODES IddMonitorQueryModes;
EVT_IDD_CX_MONITOR_ASSIGN_SWAPCHAIN IddMonitorAssignSwapChain;
EVT_IDD_CX_MONITOR_UNASSIGN_SWAPCHAIN IddMonitorUnassignSwapChain;

extern "C" BOOL WINAPI DllMain(_In_ HINSTANCE hInstance, _In_ UINT dwReason, _In_opt_ LPVOID lpReserved)
{
    UNREFERENCED_PARAMETER(hInstance);
    UNREFERENCED_PARAMETER(lpReserved);
    UNREFERENCED_PARAMETER(dwReason);
    return TRUE;
}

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
        pContext->pContext = nullptr;
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    return STATUS_SUCCESS;
}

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

_Use_decl_annotations_
NTSTATUS IddAdapterInitFinished(IDDCX_ADAPTER AdapterObject, const IDARG_IN_ADAPTER_INIT_FINISHED* pInArgs)
{
    auto* pWrapper = WdfObjectGet_IndirectDeviceContextWrapper(AdapterObject);
    if (pWrapper != nullptr && pWrapper->pContext != nullptr)
    {
        if (NT_SUCCESS(pInArgs->AdapterInitStatus))
        {
            pWrapper->pContext->FinishInit();
        }
        else
        {
            PrismaIddLog("adapter initialization finished with failure: 0x%08X", static_cast<unsigned>(pInArgs->AdapterInitStatus));
        }
    }
    return STATUS_SUCCESS;
}

_Use_decl_annotations_
NTSTATUS IddAdapterCommitModes(IDDCX_ADAPTER AdapterObject, const IDARG_IN_COMMITMODES* pInArgs)
{
    UNREFERENCED_PARAMETER(AdapterObject);
    UNREFERENCED_PARAMETER(pInArgs);
    return STATUS_SUCCESS;
}

_Use_decl_annotations_
NTSTATUS IddParseMonitorDescription(const IDARG_IN_PARSEMONITORDESCRIPTION* pInArgs, IDARG_OUT_PARSEMONITORDESCRIPTION* pOutArgs)
{
    UNREFERENCED_PARAMETER(pInArgs);
    pOutArgs->MonitorModeBufferOutputCount = 0;
    pOutArgs->PreferredMonitorModeIdx = NO_PREFERRED_MODE;
    return STATUS_SUCCESS;
}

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

    pOutArgs->TargetModeBufferOutputCount = 1;
    if (pInArgs->TargetModeBufferInputCount >= 1)
    {
        pInArgs->pTargetModes[0] = CreateIddCxTargetMode(activeConfig->Width, activeConfig->Height, activeConfig->RefreshHz);
    }
    return STATUS_SUCCESS;
}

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
            WdfObjectDelete(reinterpret_cast<WDFOBJECT>(pInArgs->hSwapChain));
        }
        return STATUS_SUCCESS;
    }
    PrismaIddLog("AssignSwapChain called without monitor context");
    WdfObjectDelete(reinterpret_cast<WDFOBJECT>(pInArgs->hSwapChain));
    return STATUS_SUCCESS;
}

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
