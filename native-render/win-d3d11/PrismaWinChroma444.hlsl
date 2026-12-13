// ============================================================================
// PrismaDesk Windows Client D3D11 Compute Shaders:
//   1. Native YUV 4:4:4 (AYUV / Y410 / Planar 4:4:4) -> RGBA/BGRA Shared Surface
//   2. Dual-NV12 Chroma-Reconstructed 4:4:4 -> BGRA Shared Surface
// ============================================================================

cbuffer PrismaColorParams : register(b0) {
    uint g_width;
    uint g_height;
    // 0 = BT.709 Full-Range, 1 = BT.709 Limited, 2 = BT.2020 10-bit HDR
    uint g_color_space;
    float g_exposure_scale;
};

// Native 4:4:4 tri-planar inputs
Texture2D<float>  g_native_y  : register(t0);
Texture2D<float>  g_native_u  : register(t1);
Texture2D<float>  g_native_v  : register(t2);

// Dual-NV12 inputs (paired primary NV12 + auxiliary chroma NV12)
Texture2D<float>  g_tex0_y    : register(t0);
Texture2D<float2> g_tex0_uv   : register(t1);
Texture2D<float>  g_tex1_y    : register(t2);
Texture2D<float2> g_tex1_uv   : register(t3);

// DXGI Shared Render Target / UAV Texture exposed zero-copy to Flutter Desktop
RWTexture2D<unorm float4> g_out_rgba : register(u0);

float3 YuvToRgb(float y, float u, float v, uint colorSpace) {
    if (colorSpace == 2u) {
        float cb = u - 0.5;
        float cr = v - 0.5;
        float r = y + 1.47460 * cr;
        float g = y - 0.16455 * cb - 0.57135 * cr;
        float b = y + 1.88140 * cb;
        return saturate(float3(r, g, b));
    } else if (colorSpace == 1u) {
        float yn = (y - 16.0 / 255.0) * (255.0 / 219.0);
        float cb = (u - 128.0 / 255.0) * (255.0 / 224.0);
        float cr = (v - 128.0 / 255.0) * (255.0 / 224.0);
        float r = yn + 1.57480 * cr;
        float g = yn - 0.18733 * cb - 0.46812 * cr;
        float b = yn + 1.85560 * cb;
        return saturate(float3(r, g, b));
    } else {
        float cb = u - 0.5;
        float cr = v - 0.5;
        float r = y + 1.57480 * cr;
        float g = y - 0.18733 * cb - 0.46812 * cr;
        float b = y + 1.85560 * cb;
        return saturate(float3(r, g, b));
    }
}

[numthreads(16, 16, 1)]
void CS_NativeYuv444ToRgba(uint3 dtid : SV_DispatchThreadID) {
    if (dtid.x >= g_width || dtid.y >= g_height) {
        return;
    }
    int3 coord = int3(dtid.xy, 0);
    float y = g_native_y.Load(coord);
    float u = g_native_u.Load(coord);
    float v = g_native_v.Load(coord);
    float3 rgb = YuvToRgb(y, u, v, g_color_space) * g_exposure_scale;
    g_out_rgba[dtid.xy] = float4(rgb, 1.0);
}

[numthreads(16, 16, 1)]
void CS_DualNv12To444Rgba(uint3 dtid : SV_DispatchThreadID) {
    if (dtid.x >= g_width || dtid.y >= g_height) {
        return;
    }
    uint2 px = dtid.xy;
    uint2 block = px >> 1u;
    uint2 base = block << 1u;
    uint parity = ((px.y & 1u) << 1u) | (px.x & 1u);

    float y = g_tex0_y.Load(int3(px, 0));
    float2 uv;

    if (parity == 0u) {
        uv = g_tex0_uv.Load(int3(block, 0));
    } else if (parity == 1u) {
        float cb = g_tex1_y.Load(int3(base.x, base.y, 0));
        float cr = g_tex1_y.Load(int3(base.x + 1u, base.y, 0));
        uv = float2(cb, cr);
    } else if (parity == 2u) {
        float cb = g_tex1_y.Load(int3(base.x, base.y + 1u, 0));
        float cr = g_tex1_y.Load(int3(base.x + 1u, base.y + 1u, 0));
        uv = float2(cb, cr);
    } else {
        uv = g_tex1_uv.Load(int3(block, 0));
    }

    float3 rgb = YuvToRgb(y, uv.x, uv.y, g_color_space) * g_exposure_scale;
    g_out_rgba[px] = float4(rgb, 1.0);
}
