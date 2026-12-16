#pragma once

/**
 * @file RenderDevice.h
 * @brief Defines the D3D11 render-device wrapper and per-adapter weak device pool used by
 *        IddCx swap chains.
 *
 * Each monitor swap chain must be bound to a DXGI device on the render adapter that IddCx
 * assigns to it. RenderDevicePool shares one device per adapter LUID between concurrently
 * active chains. The D3D11 device is free-threaded (D3D11_CREATE_DEVICE_SINGLETHREADED is not
 * requested), and this driver never creates an immediate context, submits rendering work or
 * reads back pixels. Pool state is serialized by a mutex; callers must be at PASSIVE_LEVEL
 * because device creation enumerates DXGI adapters and calls D3D11CreateDevice.
 */

#include <d3d11.h>
#include <dxgi1_5.h>
#include <wrl/client.h>

#include <atomic>
#include <memory>
#include <mutex>
#include <vector>

namespace PrismaDeskIdd
{
/// Owns one D3D11 device bound to a specific render adapter LUID.
///
/// The D3D11 device is free-threaded. Do not share an immediate context between swap chains;
/// this driver never creates one, submits rendering work, or reads back pixels.
struct RenderDevice
{
    /// Creates an uninitialized wrapper; Init() must succeed before the device is used.
    explicit RenderDevice(LUID luid) : adapterLuid(luid) {}

    /// Creates the DXGI factory and D3D11 device for adapterLuid and queries its IDXGIDevice.
    ///
    /// Returns the first failing HRESULT or S_OK. On failure device may be null or only
    /// partially initialized, and the caller discards the wrapper.
    HRESULT Init();

    /// LUID of the render adapter this device was created on; used to match pool entries.
    LUID adapterLuid;

    /// Free-threaded D3D11 device created on adapterLuid.
    Microsoft::WRL::ComPtr<ID3D11Device> device;

    /// DXGI interface of device, passed to IddCxSwapChainSetDevice.
    Microsoft::WRL::ComPtr<IDXGIDevice> dxgiDevice;

    /// Set when a swap chain rejects this device; Acquire() discards retired entries and
    /// creates a fresh device for the next assignment.
    std::atomic<bool> retired{false};
};

/// Shares RenderDevice instances between active swap chains of one IDD adapter.
///
/// Entries are weak references, so the pool itself keeps no GPU object alive; a device is
/// destroyed when the last SwapChainProcessor referencing it exits. Acquire() is serialized
/// by m_lock; the frame pump, cleanup and control pipe workers never take this lock.
class RenderDevicePool
{
public:
    /// Returns a healthy device for luid, reusing an existing pool entry when possible.
    ///
    /// Sets reused to true when a pooled device is returned and to false when a new device was
    /// created or on failure. Expired weak entries, devices marked retired and devices whose
    /// GetDeviceRemovedReason() reports a failure are erased as they are visited. On failure
    /// device is left untouched and the failed Init() HRESULT is returned.
    HRESULT Acquire(LUID luid, std::shared_ptr<RenderDevice>& device, bool& reused);

private:
    /// Serializes Acquire() across all chains of this adapter.
    std::mutex m_lock;

    /// Weak references to live devices; at most one live entry per adapter LUID in the
    /// common case. Expired, retired and device-removed entries are pruned during Acquire().
    std::vector<std::weak_ptr<RenderDevice>> m_devices;
};
} // namespace PrismaDeskIdd
