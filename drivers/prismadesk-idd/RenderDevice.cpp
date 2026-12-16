/**
 * @file RenderDevice.cpp
 * @brief Implements RenderDevice::Init and RenderDevicePool::Acquire.
 *
 * All functions run at PASSIVE_LEVEL. Acquire() serializes pool access with m_lock;
 * RenderDevice::Init() is not internally synchronized and is only called by Acquire() while
 * that mutex is held.
 */

#include "RenderDevice.h"

using Microsoft::WRL::ComPtr;

namespace PrismaDeskIdd
{
/// Resolves adapterLuid to its DXGI adapter and creates a BGRA-capable D3D11 device on it.
///
/// Uses D3D_DRIVER_TYPE_UNKNOWN because the adapter is specified explicitly, then queries
/// IDXGIDevice for IddCxSwapChainSetDevice. On success both device and dxgiDevice are set; on
/// failure the first failing HRESULT is returned and the wrapper must be discarded.
HRESULT RenderDevice::Init()
{
    ComPtr<IDXGIFactory4> factory;
    HRESULT hr = CreateDXGIFactory2(0, IID_PPV_ARGS(&factory));
    if (FAILED(hr))
    {
        return hr;
    }

    ComPtr<IDXGIAdapter1> adapter;
    // adapterLuid comes from IddCx's RenderAdapterLuid, so resolve that exact adapter instead
    // of guessing from enumeration order.
    hr = factory->EnumAdapterByLuid(adapterLuid, IID_PPV_ARGS(&adapter));
    if (FAILED(hr))
    {
        return hr;
    }

    hr = D3D11CreateDevice(adapter.Get(), D3D_DRIVER_TYPE_UNKNOWN, nullptr,
                           D3D11_CREATE_DEVICE_BGRA_SUPPORT, nullptr, 0, D3D11_SDK_VERSION,
                           &device, nullptr, nullptr);
    // The immediate context and feature level are not needed; QI for the DXGI interface that
    // IddCx consumes and propagate any failure from either step.
    return FAILED(hr) ? hr : device.As(&dxgiDevice);
}

/// Locks the pool, reuses a healthy device for luid, or creates and registers a fresh one.
///
/// Prunes entries as it walks the list: expired weak references, retired devices and devices
/// whose GetDeviceRemovedReason() reports a failure are erased so a fresh device is created.
/// reused is set to false before any lookup and stays false on failure.
HRESULT RenderDevicePool::Acquire(LUID luid, std::shared_ptr<RenderDevice>& device, bool& reused)
{
    // Serialize only assignments within this IDD adapter. The frame loop, cleanup
    // and control pipe never need the pool lock. Weak entries retain no GPU objects.
    std::lock_guard<std::mutex> guard(m_lock);
    reused = false;
    for (auto it = m_devices.begin(); it != m_devices.end();)
    {
        auto live = it->lock();
        if (!live || live->retired.load())
        {
            it = m_devices.erase(it);
            continue;
        }
        if (live->adapterLuid.LowPart == luid.LowPart && live->adapterLuid.HighPart == luid.HighPart)
        {
            if (FAILED(live->device->GetDeviceRemovedReason()))
            {
                // The device object still exists but the GPU removed it; do not hand it to a
                // new swap chain.
                it = m_devices.erase(it);
                continue;
            }
            device = std::move(live);
            reused = true;
            return S_OK;
        }
        ++it;
    }

    auto fresh = std::make_shared<RenderDevice>(luid);
    HRESULT hr = fresh->Init();
    if (SUCCEEDED(hr))
    {
        // Publish the weak entry only after Init succeeds so failed devices are not retained.
        m_devices.emplace_back(fresh);
        device = std::move(fresh);
    }
    return hr;
}
} // namespace PrismaDeskIdd
