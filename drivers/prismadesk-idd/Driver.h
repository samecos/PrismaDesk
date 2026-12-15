#pragma once

#ifndef NOMINMAX
#define NOMINMAX
#endif

#include <windows.h>
#include <bugcodes.h>
#include <wudfwdm.h>
#include <wdf.h>
#include <iddcx.h>

#include <dxgi1_5.h>
#include <d3d11_2.h>
#include <avrt.h>
#include <wrl.h>

#include <memory>
#include <vector>

#include "ControlPipe.h"

namespace Microsoft
{
namespace WRL
{
namespace Wrappers
{
typedef HandleT<HandleTraits::HANDLENullTraits> Thread;
}
} // namespace WRL
} // namespace Microsoft

namespace PrismaDeskIdd
{
/// Desired virtual monitor geometry requested over the PrismaDeskIddControl pipe.
struct MonitorConfig
{
    UINT DisplayId = 0;
    UINT Width = 1920;
    UINT Height = 1080;
    UINT RefreshHz = 60;
    UINT DpiScalePercent = 100;
    bool Hdr = false;
    bool Sandbox = false;
    bool AutoCreated = false;
    GUID ContainerId = {};
};

/// Lifetime of a Direct3D device used to consume swap-chain buffers for the IDD adapter.
struct Direct3DDevice
{
    Direct3DDevice(LUID AdapterLuid);
    Direct3DDevice();
    HRESULT Init();

    LUID AdapterLuid;
    Microsoft::WRL::ComPtr<IDXGIFactory5> DxgiFactory;
    Microsoft::WRL::ComPtr<IDXGIAdapter1> Adapter;
    Microsoft::WRL::ComPtr<ID3D11Device> Device;
    Microsoft::WRL::ComPtr<ID3D11DeviceContext> DeviceContext;
};

/// Consumes and releases buffers from one indirect-display swap-chain. Desktop Duplication
/// observes the desktop composed onto this output; the driver only has to keep the swap-chain
/// flowing, so frames are acquired and immediately released.
class SwapChainProcessor
{
public:
    SwapChainProcessor(IDDCX_SWAPCHAIN hSwapChain, std::shared_ptr<Direct3DDevice> Device, HANDLE NewFrameEvent);
    ~SwapChainProcessor();

    bool IsValid() const
    {
        return m_valid;
    }

private:
    static DWORD CALLBACK RunThread(LPVOID Argument);

    void Run();
    void RunCore();

    IDDCX_SWAPCHAIN m_hSwapChain;
    std::shared_ptr<Direct3DDevice> m_Device;
    HANDLE m_hAvailableBufferEvent;
    Microsoft::WRL::Wrappers::Thread m_hThread;
    Microsoft::WRL::Wrappers::Event m_hTerminateEvent;
    bool m_valid = false;
};

class IndirectMonitorContext
{
public:
    IndirectMonitorContext(IDDCX_MONITOR Monitor, std::shared_ptr<MonitorConfig> Config);
    virtual ~IndirectMonitorContext();

    const std::shared_ptr<MonitorConfig>& Config() const
    {
        return m_Config;
    }

    bool AssignSwapChain(IDDCX_SWAPCHAIN SwapChain, LUID RenderAdapter, HANDLE NewFrameEvent);
    void UnassignSwapChain();

private:
    IDDCX_MONITOR m_Monitor;
    std::shared_ptr<MonitorConfig> m_Config;
    std::unique_ptr<SwapChainProcessor> m_ProcessingThread;
};

struct MonitorSlot
{
    bool InUse = false;
    bool HasMonitor = false;
    std::shared_ptr<MonitorConfig> Config;
    IDDCX_MONITOR Monitor = nullptr;
    bool HasOsIdentity = false;
    LUID OsAdapterLuid = {};
    UINT OsTargetId = 0;
};

/// Owns the IddCx adapter, the dynamic monitor table, and the control pipe listener.
class IndirectDeviceContext
{
public:
    // IddCx requires a finite connector namespace. This is a deliberate driver resource budget,
    // not a claim that Windows or every render GPU can sustain 64 arbitrary modes. Each active
    // monitor can own a D3D11 device and a swap-chain processing thread; creation can fail earlier.
    static constexpr UINT kMaxMonitors = 64;

    explicit IndirectDeviceContext(WDFDEVICE WdfDevice);
    ~IndirectDeviceContext();
    NTSTATUS InitAdapter();
    void FinishInit();
    NTSTATUS OnD0Entry();
    void OnD0Exit();
    void Shutdown();

    const std::shared_ptr<MonitorConfig>& CurrentMonitorConfig(IDDCX_MONITOR MonitorObject);

private:
    void StartControlChannelLocked();
    void StopControlChannel();
    ControlResponse ApplyCommand(const ControlCommand& command, bool autoCreated = false);
    ControlResponse HandleCreate(const ControlCommand& command, bool autoCreated);
    ControlResponse HandleResize(const ControlCommand& command);
    ControlResponse HandleRemove(const ControlCommand& command);
    ControlResponse CreateMonitorInSlot(UINT slotIndex, const std::shared_ptr<MonitorConfig>& config);
    ControlResponse ReplaceMonitorInSlot(UINT slotIndex, const std::shared_ptr<MonitorConfig>& config);
    bool RemoveMonitorFromSlot(UINT slotIndex);
    void ClearSlot(UINT slotIndex);
    int FindSlotByDisplayId(UINT displayId) const;
    int AllocateSlot();
    UINT ActiveMonitorCount() const;
    void FillMonitorIdentity(ControlResponse& response, UINT slotIndex) const;
    bool TryCountDisplayOutputs(UINT& outputCount);
    void EnsureDefaultMonitorIfHeadless();

    WDFDEVICE m_WdfDevice;
    IDDCX_ADAPTER m_Adapter;
    ControlPipeServer m_PipeServer;
    CRITICAL_SECTION m_Lock;
    bool m_LockInitialized = false;
    bool m_AdapterReady = false;
    bool m_PipeStarted = false;
    bool m_OwnsPipe = false;
    bool m_ShuttingDown = false;
    std::vector<MonitorSlot> m_Slots;
};
} // namespace PrismaDeskIdd
