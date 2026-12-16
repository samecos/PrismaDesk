#pragma once

/**
 * @file PrismaWinD3D11Bridge.h
 * @brief Windows client video bridge: D3D11 device and shared output texture state, DXGI
 *        shared-handle handoff to Flutter, and the Win32 borderless Seamless RemoteApp proxy
 *        windows.
 *
 * Targets Windows (`_WIN32`); on other platforms the D3D-dependent members are compiled out
 * and the methods that need them return `false`. Most public methods take `mutex_` internally,
 * so they may be called from the C-FFI callback thread and Flutter's raster thread.
 */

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

/**
 * Mirrors Flutter Desktop's `FlutterDesktopGpuSurfaceDescriptor` field layout for zero-copy
 * DXGI shared-texture handoff.
 *
 * `AcquireFlutterGpuSurface()` returns the bridge-owned NT shared handle in `handle` and
 * leaves `release_callback`/`release_context` null; the handle stays valid until that
 * track's surface is resized or the bridge is shut down.
 */
struct PrismaGpuSurfaceDescriptor {
    /// Size of this structure in bytes (`sizeof(PrismaGpuSurfaceDescriptor)`).
    size_t struct_size;
    /// NT shared handle of the shared output texture; owned by the bridge.
    void* handle;           // DXGI NT Shared Handle from IDXGIResource1::CreateSharedHandle
    /// Backing texture width in pixels.
    size_t width;
    /// Backing texture height in pixels.
    size_t height;
    /// Visible width in pixels; equal to `width` in descriptors produced by the bridge.
    size_t visible_width;
    /// Visible height in pixels; equal to `height` in descriptors produced by the bridge.
    size_t visible_height;
    /// Pixel format reported in the descriptor; the bridge always uses 0 (BGRA8888).
    uint32_t pixel_format;  // 0 = BGRA8888, 1 = RGBA8888
    /// Optional release callback for the surface; not populated by this bridge.
    void (*release_callback)(void* release_context);
    /// Opaque context passed to `release_callback`; not populated by this bridge.
    void* release_context;
};

/**
 * Metadata for a Win32 borderless `WS_POPUP` native Seamless RemoteApp proxy window.
 */
struct SeamlessProxyWindowSpec {
    /// Remote (host) window identifier; also the lookup key for the local proxy window.
    uint64_t remote_window_id;
    /// Remote identifier of the owning window, or 0 when the window has no local owner.
    uint64_t owner_window_id;
    /// Video track that carries this window's pixels.
    uint16_t video_track_id;
    /// Selects the topmost, non-activating tool-window style for transient popups.
    bool is_transient_popup; // true for #32768 context menus, dropdowns, tooltips
    /// Left edge of the proxy window in screen coordinates.
    int32_t x;
    /// Top edge of the proxy window in screen coordinates.
    int32_t y;
    /// Window width in pixels.
    uint32_t width;
    /// Window height in pixels.
    uint32_t height;
    /// Window title; an empty title leaves an existing window's title unchanged.
    std::wstring title;
};

/**
 * Zero-copy Windows Flutter texture bridge built on D3D11, plus the Win32 borderless
 * `WS_POPUP` Seamless RemoteApp proxy window manager.
 *
 * Owns the D3D11 device, its video device/context, optional 4:4:4 conversion compute shaders
 * and a dynamic constant buffer. Shared state is guarded by `mutex_`; the frame-ready callback
 * is copied under the lock and invoked after the lock is released.
 */
class PrismaWinD3D11Bridge {
public:
    /// Called with the track id and frame id after `SubmitEncodedFrame()` processed a frame;
    /// runs without `mutex_` held.
    using FrameReadyCallback = std::function<void(uint16_t track_id, uint32_t frame_id)>;

    /// Creates an uninitialised bridge; call `Initialize()` before using any other method.
    PrismaWinD3D11Bridge();
    /// Releases all GPU resources and proxy windows by calling `Shutdown()`.
    ~PrismaWinD3D11Bridge();

    /**
     * Initialises the D3D11 device, video device/context, compute shaders and constant buffer.
     *
     * Creates a hardware D3D11 device with BGRA and video support, requesting feature level
     * 11.1 and falling back to 11.0, and enables multithread protection when the device
     * supports it. Each compute shader is created from caller-owned bytecode when both pointer
     * and size are non-zero; failures to create a shader or the constant buffer are not
     * reported. Takes `mutex_` for the duration of the call.
     *
     * @param cs_native444_bytecode Compiled bytecode of `CS_NativeYuv444ToRgba`, or `nullptr`.
     * @param cs_native444_size Size of `cs_native444_bytecode` in bytes.
     * @param cs_dual_nv12_bytecode Compiled bytecode of `CS_DualNv12To444Rgba`, or `nullptr`.
     * @param cs_dual_nv12_size Size of `cs_dual_nv12_bytecode` in bytes.
     * @return `true` when the D3D11 device was created; `false` on failure or non-Windows
     *         builds.
     */
    bool Initialize(const uint8_t* cs_native444_bytecode = nullptr,
                    size_t cs_native444_size = 0,
                    const uint8_t* cs_dual_nv12_bytecode = nullptr,
                    size_t cs_dual_nv12_size = 0);

    /// Closes all proxy windows and releases every shared NT handle, output surface, the
    /// constant buffer, the compute shaders and the D3D11 interfaces; safe to call repeatedly.
    void Shutdown();

    /**
     * Allocates or resizes the shared output surface for `track_id` and exports an NT DXGI
     * shared handle.
     *
     * The texture is `DXGI_FORMAT_B8G8R8A8_UNORM` with default usage, shader-resource,
     * unordered-access and render-target bind flags and the `SHARED_NTHANDLE | SHARED` misc
     * flags. A surface of the same size is reused; a resize closes the old NT handle and
     * recreates the texture, UAV and handle. The bridge owns the handle and keeps it alive
     * until the next resize or `Shutdown()`. Takes `mutex_`.
     *
     * @return `false` for zero dimensions, when no D3D11 device exists, on non-Windows builds,
     *         or when texture, UAV or handle creation fails.
     */
    bool EnsureSharedOutputSurface(uint16_t track_id, uint32_t width, uint32_t height);

    /**
     * Accepts one encoded frame delivered by the `prismadesk-client-core` video callback,
     * ensures its output surface exists, updates the conversion constant buffer and signals
     * frame readiness.
     *
     * The encoded bitstream is not decoded here and neither compute shader is dispatched:
     * `codec`, `chroma`, `aux_ptr`, `aux_len` and `is_keyframe` are currently unused. On
     * Windows, when the immediate context and constant buffer exist, it maps the dynamic
     * constant buffer with `D3D11_MAP_WRITE_DISCARD` to write
     * `{width, height, color_space = 0 (BT.709 full-range), exposure_scale = 1.0}` and then
     * flushes the context. The frame-ready callback is copied under `mutex_` and invoked
     * after the lock is released.
     *
     * @param track_id Logical video track identifier.
     * @param width Frame width in pixels.
     * @param height Frame height in pixels.
     * @param frame_id Frame counter passed through to the frame-ready callback.
     * @return `false` when `primary_ptr` is null or `primary_len` is zero, or when the output
     *         surface could not be ensured; otherwise `true`.
     */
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

    /**
     * Fills a Flutter GPU surface descriptor for `track_id` (called on Flutter's raster
     * thread).
     *
     * The descriptor is zeroed first, then receives the shared NT handle, the surface size as
     * both geometry and visible geometry, and pixel format 0 (BGRA8888). The handle is
     * borrowed and stays valid until the surface is resized or `Shutdown()` runs. Takes
     * `mutex_`.
     *
     * @return `false` when `out_desc` is null or no shared surface exists for `track_id`.
     */
    bool AcquireFlutterGpuSurface(uint16_t track_id, PrismaGpuSurfaceDescriptor* out_desc);

    /// Replaces the frame-ready callback under `mutex_`; an empty callback clears it.
    void SetFrameReadyCallback(FrameReadyCallback cb);

    // ------------------------------------------------------------------------
    // Win32 Native Borderless `WS_POPUP` Seamless RemoteApp Window Manager
    // ------------------------------------------------------------------------
    /**
     * Creates the proxy window for `spec.remote_window_id`, or moves, resizes and retitles
     * the existing one.
     *
     * New windows use class `PrismaDeskSeamlessProxyWindow` with `WS_POPUP | WS_VISIBLE`.
     * Transient popups are created as topmost tool windows without activation
     * (`WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE`, shown with
     * `SW_SHOWNOACTIVATE`); all other windows get `WS_EX_APPWINDOW`. When `owner_window_id`
     * names a proxy window already tracked by the bridge it becomes the owner window. Updates
     * use `SetWindowPos` with `SWP_NOZORDER` (plus `SWP_NOACTIVATE` for transient popups) and
     * `SetWindowTextW` only when `spec.title` is non-empty. Takes `mutex_`.
     *
     * @return `false` on non-Windows builds, when the window class cannot be registered, or
     *         when window creation fails.
     */
    bool UpsertSeamlessWindow(const SeamlessProxyWindowSpec& spec);
    /// Destroys and forgets the proxy window for `remote_window_id`; returns `false` when it
    /// is unknown (or on non-Windows builds).
    bool CloseSeamlessWindow(uint64_t remote_window_id);
    /// Destroys every tracked proxy window and clears the tracking map; no-op on non-Windows
    /// builds.
    void CloseAllSeamlessWindows();

private:
    /// Per-track shared output surface handed to Flutter through an NT DXGI shared handle.
    struct TrackSurface {
        /// Surface width in pixels.
        uint32_t width = 0;
        /// Surface height in pixels.
        uint32_t height = 0;
        /// Owned `HANDLE` from `IDXGIResource1::CreateSharedHandle`; closed on resize/shutdown.
        void* shared_nt_handle = nullptr;
#ifdef _WIN32
        /// D3D11 texture backing the shared handle.
        Microsoft::WRL::ComPtr<ID3D11Texture2D> shared_texture;
        /// Unordered-access view used to write converted pixels into `shared_texture`.
        Microsoft::WRL::ComPtr<ID3D11UnorderedAccessView> shared_uav;
#endif
    };

    /// Guards every member below and the fields of each `TrackSurface`.
    std::mutex mutex_;
    /// Invoked after a submitted frame; copied under `mutex_` and called outside it.
    FrameReadyCallback on_frame_ready_;
    /// Logical track id -> shared output surface.
    std::unordered_map<uint16_t, TrackSurface> track_surfaces_;

#ifdef _WIN32
    /// D3D11 device created by `Initialize()`.
    Microsoft::WRL::ComPtr<ID3D11Device> device_;
    /// Immediate device context belonging to `device_`.
    Microsoft::WRL::ComPtr<ID3D11DeviceContext> context_;
    /// Video device obtained by querying `device_`; may be null.
    Microsoft::WRL::ComPtr<ID3D11VideoDevice> video_device_;
    /// Video context obtained by querying `context_`; may be null.
    Microsoft::WRL::ComPtr<ID3D11VideoContext> video_context_;
    /// Compute shader compiled from `cs_native444_bytecode`, or null.
    Microsoft::WRL::ComPtr<ID3D11ComputeShader> cs_native_444_;
    /// Compute shader compiled from `cs_dual_nv12_bytecode`, or null.
    Microsoft::WRL::ComPtr<ID3D11ComputeShader> cs_dual_nv12_;
    /// Dynamic constant buffer matching `PrismaColorCBuffer` in the .cpp file.
    Microsoft::WRL::ComPtr<ID3D11Buffer> color_cbuffer_;
    /// Remote window id -> local proxy `HWND`.
    std::unordered_map<uint64_t, HWND> seamless_hwnds_;
    /// Registered window class atom for the proxy windows; 0 until registered.
    ATOM popup_window_class_ = 0;

    /// Registers the proxy window class once; returns `true` if it is registered.
    bool EnsureSeamlessWindowClassRegistered();
#endif
};

} // namespace prismadesk::win
