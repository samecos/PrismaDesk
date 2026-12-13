#pragma once

#ifdef _WIN32
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <d3d11_1.h>
#include <dxgi1_2.h>
#include <wrl/client.h>
#endif

#include <cstddef>
#include <cstdint>
#include <functional>
#include <mutex>
#include <string>
#include <unordered_map>

namespace prismadesk::win {

/// Compatible with Flutter Desktop's `FlutterDesktopGpuSurfaceDescriptor` layout for zero-copy DXGI handoff.
struct PrismaGpuSurfaceDescriptor {
    size_t struct_size;
    void* handle;           // DXGI NT Shared Handle from IDXGIResource1::CreateSharedHandle
    size_t width;
    size_t height;
    size_t visible_width;
    size_t visible_height;
    uint32_t pixel_format;  // 0 = BGRA8888, 1 = RGBA8888
    void (*release_callback)(void* release_context);
    void* release_context;
};

/// Metadata for a Win32 borderless `WS_POPUP` native Seamless RemoteApp proxy window.
struct SeamlessProxyWindowSpec {
    uint64_t remote_window_id;
    uint64_t owner_window_id;
    uint16_t video_track_id;
    bool is_transient_popup; // true for #32768 context menus, dropdowns, tooltips
    int32_t x;
    int32_t y;
    uint32_t width;
    uint32_t height;
    std::wstring title;
};

/// Zero-copy Windows Client D3D11VA hardware decoder + DXGI Shared Handle Flutter texture bridge
/// + Native borderless Win32 `WS_POPUP` Seamless RemoteApp window manager.
class PrismaWinD3D11Bridge {
public:
    using FrameReadyCallback = std::function<void(uint16_t track_id, uint32_t frame_id)>;

    PrismaWinD3D11Bridge();
    ~PrismaWinD3D11Bridge();

    /// Creates D3D11.1 device with Video Support (`D3D11_CREATE_DEVICE_VIDEO_SUPPORT`) and compiles/loads
    /// `PrismaWinChroma444.hlsl` compute pipelines.
    bool Initialize(const uint8_t* cs_native444_bytecode = nullptr,
                    size_t cs_native444_size = 0,
                    const uint8_t* cs_dual_nv12_bytecode = nullptr,
                    size_t cs_dual_nv12_size = 0);

    void Shutdown();

    /// Allocates or resizes the shared BGRA/RGBA GPU surface for a logical `track_id`,
    /// returning an NT DXGI shared handle via `IDXGIResource1::CreateSharedHandle`.
    bool EnsureSharedOutputSurface(uint16_t track_id, uint32_t width, uint32_t height);

    /// Submits an encoded frame from `prismadesk-client-core` C-FFI callback for D3D11VA hardware decode
    /// and executes either `CS_NativeYuv444ToRgba` or `CS_DualNv12To444Rgba` into the shared DXGI texture.
    bool SubmitEncodedFrame(uint16_t track_id,
                            uint8_t codec,
                            uint8_t chroma,
                            const uint8_t* primary_ptr,
                            size_t primary_len,
                            const uint8_t* aux_ptr,
                            size_t aux_len,
                            uint32_t width,
                            uint32_t height,
                            bool is_keyframe,
                            uint32_t frame_id);

    /// Zero-copy Flutter Desktop GPU surface getter (called on Flutter's raster thread).
    bool AcquireFlutterGpuSurface(uint16_t track_id, PrismaGpuSurfaceDescriptor* out_desc);

    void SetFrameReadyCallback(FrameReadyCallback cb);

    // ------------------------------------------------------------------------
    // Win32 Native Borderless `WS_POPUP` Seamless RemoteApp Window Manager
    // ------------------------------------------------------------------------
    bool UpsertSeamlessWindow(const SeamlessProxyWindowSpec& spec);
    bool CloseSeamlessWindow(uint64_t remote_window_id);
    void CloseAllSeamlessWindows();

private:
    struct TrackSurface {
        uint32_t width = 0;
        uint32_t height = 0;
        void* shared_nt_handle = nullptr;
#ifdef _WIN32
        Microsoft::WRL::ComPtr<ID3D11Texture2D> shared_texture;
        Microsoft::WRL::ComPtr<ID3D11UnorderedAccessView> shared_uav;
#endif
    };

    std::mutex mutex_;
    FrameReadyCallback on_frame_ready_;
    std::unordered_map<uint16_t, TrackSurface> track_surfaces_;

#ifdef _WIN32
    Microsoft::WRL::ComPtr<ID3D11Device> device_;
    Microsoft::WRL::ComPtr<ID3D11DeviceContext> context_;
    Microsoft::WRL::ComPtr<ID3D11VideoDevice> video_device_;
    Microsoft::WRL::ComPtr<ID3D11VideoContext> video_context_;
    Microsoft::WRL::ComPtr<ID3D11ComputeShader> cs_native_444_;
    Microsoft::WRL::ComPtr<ID3D11ComputeShader> cs_dual_nv12_;
    Microsoft::WRL::ComPtr<ID3D11Buffer> color_cbuffer_;
    std::unordered_map<uint64_t, HWND> seamless_hwnds_;
    ATOM popup_window_class_ = 0;

    bool EnsureSeamlessWindowClassRegistered();
#endif
};

} // namespace prismadesk::win
