// ============================================================================
// PrismaDesk Windows Client D3D11 Compute Shaders:
//   1. Native YUV 4:4:4 tri-planar (Y, U, V) -> RGBA/BGRA Shared Surface
//   2. Dual-NV12 Chroma-Reconstructed 4:4:4 -> BGRA Shared Surface
// ============================================================================
//
// Both kernels run 16x16 thread groups over the frame and write one RGBA texel per thread
// through the UAV `g_out_rgba`. YUV inputs are normalized [0, 1]; RGB is written in [0, 1]
// with alpha 1.0. `g_color_space` selects the colour matrix/range and `g_exposure_scale` a
// linear gain applied to RGB after conversion.

// Per-frame parameters bound at b0; the layout matches PrismaColorCBuffer in
// PrismaWinD3D11Bridge.cpp, which is the constant buffer the bridge uploads.
cbuffer PrismaColorParams : register(b0) {
    // Frame size in pixels; threads outside [0, g_width) x [0, g_height) return early.
    uint g_width;
    uint g_height;
    // Colour space: 0 = BT.709 full-range, 1 = BT.709 limited-range, 2 = BT.2020 10-bit HDR.
    uint g_color_space;
    // Linear gain applied to RGB after YUV-to-RGB conversion.
    float g_exposure_scale;
};

// Native 4:4:4 tri-planar inputs (t0..t2): full-resolution single-channel Y, U and V
// planes, each read at the same pixel coordinate as the output. Used only by
// CS_NativeYuv444ToRgba.
Texture2D<float>  g_native_y  : register(t0);
Texture2D<float>  g_native_u  : register(t1);
Texture2D<float>  g_native_v  : register(t2);

// Dual-NV12 inputs (t0..t3), used only by CS_DualNv12To444Rgba. Substream 0 (primary)
// supplies the full-resolution luma plane g_tex0_y and the half-resolution chroma plane
// g_tex0_uv, which holds (U, V) for the even-even pixel of each 2x2 block. Substream 1
// (auxiliary chroma) supplies g_tex1_y (full-resolution single-channel) holding chroma for
// the two off-diagonal pixels of each block, and g_tex1_uv (half-resolution float2) holding
// (U, V) for the odd-odd pixel.
Texture2D<float>  g_tex0_y    : register(t0);
Texture2D<float2> g_tex0_uv   : register(t1);
Texture2D<float>  g_tex1_y    : register(t2);
Texture2D<float2> g_tex1_uv   : register(t3);

// Shared output texture bound as a UAV (u0); one RGBA texel is written per output pixel.
RWTexture2D<unorm float4> g_out_rgba : register(u0);

// Converts normalized Y, U (Cb) and V (Cr) samples in [0, 1] to RGB in [0, 1].
//   colorSpace 0: BT.709 full-range  (Cb/Cr centred on 0.5, BT.709 matrix)
//   colorSpace 1: BT.709 limited     (luma 16..235, chroma 16..240 rescaled, BT.709 matrix)
//   colorSpace 2: BT.2020 full-range (Cb/Cr centred on 0.5, BT.2020 matrix)
// The result is saturated to [0, 1].
float3 YuvToRgb(float y, float u, float v, uint colorSpace) {
    if (colorSpace == 2u) {
        // BT.2020 full-range: 1.47460 / 0.16455 / 0.57135 / 1.88140 are the BT.2020 luma
        // coefficients expressed for the R, G and B rows.
        float cb = u - 0.5;
        float cr = v - 0.5;
        float r = y + 1.47460 * cr;
        float g = y - 0.16455 * cb - 0.57135 * cr;
        float b = y + 1.88140 * cb;
        return saturate(float3(r, g, b));
    } else if (colorSpace == 1u) {
        // BT.709 limited range: expand luma 16..235 and chroma 16..240 to 0..1.
        float yn = (y - 16.0 / 255.0) * (255.0 / 219.0);
        float cb = (u - 128.0 / 255.0) * (255.0 / 224.0);
        float cr = (v - 128.0 / 255.0) * (255.0 / 224.0);
        float r = yn + 1.57480 * cr;
        float g = yn - 0.18733 * cb - 0.46812 * cr;
        float b = yn + 1.85560 * cb;
        return saturate(float3(r, g, b));
    } else {
        // BT.709 full-range (default).
        float cb = u - 0.5;
        float cr = v - 0.5;
        float r = y + 1.57480 * cr;
        float g = y - 0.18733 * cb - 0.46812 * cr;
        float b = y + 1.85560 * cb;
        return saturate(float3(r, g, b));
    }
}

// Kernel CS_NativeYuv444ToRgba: converts one full-resolution 4:4:4 pixel per thread from the
// tri-planar Y/U/V textures and writes opaque RGB to `g_out_rgba`.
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

// Kernel CS_DualNv12To444Rgba: reconstructs the full-resolution chroma sample for one pixel
// from the two Dual-NV12 substreams and writes opaque RGB to `g_out_rgba`.
[numthreads(16, 16, 1)]
void CS_DualNv12To444Rgba(uint3 dtid : SV_DispatchThreadID) {
    if (dtid.x >= g_width || dtid.y >= g_height) {
        return;
    }
    uint2 px = dtid.xy;
    uint2 block = px >> 1u;
    uint2 base = block << 1u;
    // 2x2 block parity: 0 = even_x/even_y, 1 = odd_x/even_y, 2 = even_x/odd_y, 3 = odd/odd.
    uint parity = ((px.y & 1u) << 1u) | (px.x & 1u);

    float y = g_tex0_y.Load(int3(px, 0));
    float2 uv;

    if (parity == 0u) {
        // even_x, even_y: primary chroma plane at the shared block coordinate.
        uv = g_tex0_uv.Load(int3(block, 0));
    } else if (parity == 1u) {
        // odd_x, even_y: U and V are the left and right texels of the block's top row in
        // the auxiliary plane.
        float cb = g_tex1_y.Load(int3(base.x, base.y, 0));
        float cr = g_tex1_y.Load(int3(base.x + 1u, base.y, 0));
        uv = float2(cb, cr);
    } else if (parity == 2u) {
        // even_x, odd_y: U and V are the left and right texels of the block's bottom row in
        // the auxiliary plane.
        float cb = g_tex1_y.Load(int3(base.x, base.y + 1u, 0));
        float cr = g_tex1_y.Load(int3(base.x + 1u, base.y + 1u, 0));
        uv = float2(cb, cr);
    } else {
        // odd_x, odd_y: auxiliary chroma plane at the shared block coordinate.
        uv = g_tex1_uv.Load(int3(block, 0));
    }

    float3 rgb = YuvToRgb(y, uv.x, uv.y, g_color_space) * g_exposure_scale;
    g_out_rgba[px] = float4(rgb, 1.0);
}
