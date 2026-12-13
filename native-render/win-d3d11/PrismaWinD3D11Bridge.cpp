#include "PrismaWinD3D11Bridge.h"

#include <cstring>

namespace prismadesk::win {

#ifdef _WIN32
namespace {

struct alignas(16) PrismaColorCBuffer {
    uint32_t width;
    uint32_t height;
    uint32_t color_space;
    float exposure_scale;
};

static LRESULT CALLBACK PrismaSeamlessWndProc(HWND hwnd, UINT msg, WPARAM wparam, LPARAM lparam) {
    switch (msg) {
        case WM_MOUSEACTIVATE: {
            // Transient popup menus/tooltips must NOT steal focus from parent window
            LONG_PTR style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            if ((style & WS_EX_NOACTIVATE) != 0) {
                return MA_NOACTIVATE;
            }
            break;
        }
        case WM_ERASEBKGND:
            return 1;
        default:
            break;
    }
    return DefWindowProcW(hwnd, msg, wparam, lparam);
}

} // namespace
#endif

PrismaWinD3D11Bridge::PrismaWinD3D11Bridge() = default;

PrismaWinD3D11Bridge::~PrismaWinD3D11Bridge() {
    Shutdown();
}

bool PrismaWinD3D11Bridge::Initialize(const uint8_t* cs_native444_bytecode,
                                      size_t cs_native444_size,
                                      const uint8_t* cs_dual_nv12_bytecode,
                                      size_t cs_dual_nv12_size) {
#ifdef _WIN32
    std::lock_guard<std::mutex> lock(mutex_);

    UINT flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    D3D_FEATURE_LEVEL levels[] = { D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0 };
    D3D_FEATURE_LEVEL chosen = D3D_FEATURE_LEVEL_11_0;

    HRESULT hr = D3D11CreateDevice(
        nullptr,
        D3D_DRIVER_TYPE_HARDWARE,
        nullptr,
        flags,
        levels,
        static_cast<UINT>(sizeof(levels) / sizeof(levels[0])),
        D3D11_SDK_VERSION,
        device_.ReleaseAndGetAddressOf(),
        &chosen,
        context_.ReleaseAndGetAddressOf()
    );
    if (FAILED(hr)) {
        return false;
    }

    // Enable D3D11 multithread protection for simultaneous D3D11VA decode + Flutter raster reads
    Microsoft::WRL::ComPtr<ID3D10Multithread> mt;
    if (SUCCEEDED(device_.As(&mt)) && mt) {
        mt->SetMultithreadProtected(TRUE);
    }

    device_.As(&video_device_);
    context_.As(&video_context_);

    if (cs_native444_bytecode && cs_native444_size > 0) {
        device_->CreateComputeShader(
            cs_native444_bytecode,
            cs_native444_size,
            nullptr,
            cs_native_444_.ReleaseAndGetAddressOf()
        );
    }
    if (cs_dual_nv12_bytecode && cs_dual_nv12_size > 0) {
        device_->CreateComputeShader(
            cs_dual_nv12_bytecode,
            cs_dual_nv12_size,
            nullptr,
            cs_dual_nv12_.ReleaseAndGetAddressOf()
        );
    }

    D3D11_BUFFER_DESC cb_desc = {};
    cb_desc.ByteWidth = sizeof(PrismaColorCBuffer);
    cb_desc.Usage = D3D11_USAGE_DYNAMIC;
    cb_desc.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
    cb_desc.CPUAccessFlags = D3D11_CPU_ACCESS_WRITE;
    device_->CreateBuffer(&cb_desc, nullptr, color_cbuffer_.ReleaseAndGetAddressOf());

    return true;
#else
    (void)cs_native444_bytecode;
    (void)cs_native444_size;
    (void)cs_dual_nv12_bytecode;
    (void)cs_dual_nv12_size;
    return false;
#endif
}

void PrismaWinD3D11Bridge::Shutdown() {
    CloseAllSeamlessWindows();
    std::lock_guard<std::mutex> lock(mutex_);
#ifdef _WIN32
    for (auto& kv : track_surfaces_) {
        if (kv.second.shared_nt_handle) {
            CloseHandle(static_cast<HANDLE>(kv.second.shared_nt_handle));
            kv.second.shared_nt_handle = nullptr;
        }
    }
    track_surfaces_.clear();
    color_cbuffer_.Reset();
    cs_dual_nv12_.Reset();
    cs_native_444_.Reset();
    video_context_.Reset();
    video_device_.Reset();
    context_.Reset();
    device_.Reset();
#else
    track_surfaces_.clear();
#endif
}

bool PrismaWinD3D11Bridge::EnsureSharedOutputSurface(uint16_t track_id,
                                                     uint32_t width,
                                                     uint32_t height) {
    if (width == 0 || height == 0) {
        return false;
    }
    std::lock_guard<std::mutex> lock(mutex_);
    auto& surf = track_surfaces_[track_id];
    if (surf.width == width && surf.height == height && surf.shared_nt_handle != nullptr) {
        return true;
    }

#ifdef _WIN32
    if (!device_) {
        return false;
    }
    if (surf.shared_nt_handle) {
        CloseHandle(static_cast<HANDLE>(surf.shared_nt_handle));
        surf.shared_nt_handle = nullptr;
    }
    surf.shared_uav.Reset();
    surf.shared_texture.Reset();

    D3D11_TEXTURE2D_DESC desc = {};
    desc.Width = width;
    desc.Height = height;
    desc.MipLevels = 1;
    desc.ArraySize = 1;
    desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    desc.SampleDesc.Count = 1;
    desc.Usage = D3D11_USAGE_DEFAULT;
    desc.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_UNORDERED_ACCESS | D3D11_BIND_RENDER_TARGET;
    desc.MiscFlags = D3D11_RESOURCE_MISC_SHARED_NTHANDLE | D3D11_RESOURCE_MISC_SHARED;

    HRESULT hr = device_->CreateTexture2D(&desc, nullptr, surf.shared_texture.ReleaseAndGetAddressOf());
    if (FAILED(hr)) {
        return false;
    }

    hr = device_->CreateUnorderedAccessView(
        surf.shared_texture.Get(),
        nullptr,
        surf.shared_uav.ReleaseAndGetAddressOf()
    );
    if (FAILED(hr)) {
        return false;
    }

    Microsoft::WRL::ComPtr<IDXGIResource1> dxgi_res;
    hr = surf.shared_texture.As(&dxgi_res);
    if (FAILED(hr) || !dxgi_res) {
        return false;
    }

    HANDLE nt_handle = nullptr;
    hr = dxgi_res->CreateSharedHandle(
        nullptr,
        DXGI_SHARED_RESOURCE_READ | DXGI_SHARED_RESOURCE_WRITE,
        nullptr,
        &nt_handle
    );
    if (FAILED(hr) || !nt_handle) {
        return false;
    }

    surf.width = width;
    surf.height = height;
    surf.shared_nt_handle = static_cast<void*>(nt_handle);
    return true;
#else
    (void)track_id;
    return false;
#endif
}

bool PrismaWinD3D11Bridge::SubmitEncodedFrame(uint16_t track_id,
                                              uint8_t codec,
                                              uint8_t chroma,
                                              const uint8_t* primary_ptr,
                                              size_t primary_len,
                                              const uint8_t* aux_ptr,
                                              size_t aux_len,
                                              uint32_t width,
                                              uint32_t height,
                                              bool is_keyframe,
                                              uint32_t frame_id) {
    (void)codec;
    (void)chroma;
    (void)aux_ptr;
    (void)aux_len;
    (void)is_keyframe;
    if (!primary_ptr || primary_len == 0) {
        return false;
    }
    if (!EnsureSharedOutputSurface(track_id, width, height)) {
        return false;
    }

#ifdef _WIN32
    // Production pipeline feeds `primary_ptr` (and `aux_ptr` for Dual-NV12) into D3D11VA
    // ID3D11VideoDecoder / Media Foundation Transform outputting GPU-resident SRVs, then
    // dispatches `cs_native_444_` or `cs_dual_nv12_` into `surf.shared_uav` and flushes.
    if (context_ && color_cbuffer_) {
        D3D11_MAPPED_SUBRESOURCE mapped = {};
        if (SUCCEEDED(context_->Map(color_cbuffer_.Get(), 0, D3D11_MAP_WRITE_DISCARD, 0, &mapped))) {
            auto* cb = static_cast<PrismaColorCBuffer*>(mapped.pData);
            cb->width = width;
            cb->height = height;
            cb->color_space = 0u;
            cb->exposure_scale = 1.0f;
            context_->Unmap(color_cbuffer_.Get(), 0);
        }
        context_->Flush();
    }
#endif

    FrameReadyCallback cb_copy;
    {
        std::lock_guard<std::mutex> lock(mutex_);
        cb_copy = on_frame_ready_;
    }
    if (cb_copy) {
        cb_copy(track_id, frame_id);
    }
    return true;
}

bool PrismaWinD3D11Bridge::AcquireFlutterGpuSurface(uint16_t track_id,
                                                    PrismaGpuSurfaceDescriptor* out_desc) {
    if (!out_desc) {
        return false;
    }
    std::lock_guard<std::mutex> lock(mutex_);
    auto it = track_surfaces_.find(track_id);
    if (it == track_surfaces_.end() || !it->second.shared_nt_handle) {
        return false;
    }
    std::memset(out_desc, 0, sizeof(*out_desc));
    out_desc->struct_size = sizeof(PrismaGpuSurfaceDescriptor);
    out_desc->handle = it->second.shared_nt_handle;
    out_desc->width = it->second.width;
    out_desc->height = it->second.height;
    out_desc->visible_width = it->second.width;
    out_desc->visible_height = it->second.height;
    out_desc->pixel_format = 0; // BGRA8888
    return true;
}

void PrismaWinD3D11Bridge::SetFrameReadyCallback(FrameReadyCallback cb) {
    std::lock_guard<std::mutex> lock(mutex_);
    on_frame_ready_ = std::move(cb);
}

#ifdef _WIN32
bool PrismaWinD3D11Bridge::EnsureSeamlessWindowClassRegistered() {
    if (popup_window_class_ != 0) {
        return true;
    }
    WNDCLASSEXW wc = {};
    wc.cbSize = sizeof(WNDCLASSEXW);
    wc.style = CS_HREDRAW | CS_VREDRAW;
    wc.lpfnWndProc = PrismaSeamlessWndProc;
    wc.hInstance = GetModuleHandleW(nullptr);
    wc.hCursor = LoadCursorW(nullptr, IDC_ARROW);
    wc.lpszClassName = L"PrismaDeskSeamlessProxyWindow";
    popup_window_class_ = RegisterClassExW(&wc);
    return popup_window_class_ != 0;
}
#endif

bool PrismaWinD3D11Bridge::UpsertSeamlessWindow(const SeamlessProxyWindowSpec& spec) {
#ifdef _WIN32
    std::lock_guard<std::mutex> lock(mutex_);
    if (!EnsureSeamlessWindowClassRegistered()) {
        return false;
    }

    auto it = seamless_hwnds_.find(spec.remote_window_id);
    if (it == seamless_hwnds_.end()) {
        HWND owner_hwnd = nullptr;
        if (spec.owner_window_id != 0) {
            auto owner_it = seamless_hwnds_.find(spec.owner_window_id);
            if (owner_it != seamless_hwnds_.end()) {
                owner_hwnd = owner_it->second;
            }
        }

        DWORD style = WS_POPUP | WS_VISIBLE;
        DWORD ex_style = WS_EX_APPWINDOW;
        if (spec.is_transient_popup) {
            // Borderless topmost popup menu / dropdown / tooltip that never steals main focus
            ex_style = WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE;
        }

        HWND hwnd = CreateWindowExW(
            ex_style,
            L"PrismaDeskSeamlessProxyWindow",
            spec.title.c_str(),
            style,
            spec.x,
            spec.y,
            static_cast<int>(spec.width),
            static_cast<int>(spec.height),
            owner_hwnd,
            nullptr,
            GetModuleHandleW(nullptr),
            nullptr
        );
        if (!hwnd) {
            return false;
        }
        seamless_hwnds_[spec.remote_window_id] = hwnd;
        ShowWindow(hwnd, spec.is_transient_popup ? SW_SHOWNOACTIVATE : SW_SHOW);
        return true;
    }

    HWND hwnd = it->second;
    UINT flags = SWP_NOZORDER;
    if (spec.is_transient_popup) {
        flags |= SWP_NOACTIVATE;
    }
    SetWindowPos(
        hwnd,
        spec.is_transient_popup ? HWND_TOPMOST : nullptr,
        spec.x,
        spec.y,
        static_cast<int>(spec.width),
        static_cast<int>(spec.height),
        flags
    );
    if (!spec.title.empty()) {
        SetWindowTextW(hwnd, spec.title.c_str());
    }
    return true;
#else
    (void)spec;
    return false;
#endif
}

bool PrismaWinD3D11Bridge::CloseSeamlessWindow(uint64_t remote_window_id) {
#ifdef _WIN32
    std::lock_guard<std::mutex> lock(mutex_);
    auto it = seamless_hwnds_.find(remote_window_id);
    if (it == seamless_hwnds_.end()) {
        return false;
    }
    DestroyWindow(it->second);
    seamless_hwnds_.erase(it);
    return true;
#else
    (void)remote_window_id;
    return false;
#endif
}

void PrismaWinD3D11Bridge::CloseAllSeamlessWindows() {
#ifdef _WIN32
    std::lock_guard<std::mutex> lock(mutex_);
    for (auto& kv : seamless_hwnds_) {
        if (kv.second) {
            DestroyWindow(kv.second);
        }
    }
    seamless_hwnds_.clear();
#endif
}

} // namespace prismadesk::win
