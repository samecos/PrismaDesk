#include <metal_stdlib>
using namespace metal;

// ============================================================================
// PrismaDesk Apple Metal Zero-Copy YUV 4:4:4 & Dual-NV12 Reconstruction Shaders
// Targets: macOS (Apple Silicon / Intel), iOS, iPadOS (120Hz ProMotion)
// ============================================================================
//
// All shaders convert normalized [0, 1] YUV samples to RGB in [0, 1] with alpha 1.0 using
// PrismaColorUniforms::color_space to pick the matrix/range and multiply by exposure_scale.
// Compute kernels write one output texel per grid thread and bounds-check against u.width and
// u.height.

// Uniform block shared by every shader, bound at buffer(0); the layout matches
// PrismaMetalColorUniforms in PrismaAppleVideoBridge.m.
struct PrismaColorUniforms {
    // Frame size in pixels: kernel bounds checks and uv -> texel conversion.
    uint width;
    uint height;
    // Colour space: 0 = BT.709 full-range SDR, 1 = BT.709 video-range SDR,
    // 2 = BT.2020 10-bit PQ HDR.
    uint color_space;
    // Linear RGB gain applied after YUV-to-RGB conversion; the bridge passes 1.0.
    float exposure_scale;
};

// Interpolants produced by `prisma_fullscreen_vs` and consumed by the fragment shaders.
struct QuadVertexOut {
    // Clip-space vertex position.
    float4 position [[position]];
    // Normalized texture coordinate; v = 0 at the top edge.
    float2 uv;
};

// Fullscreen triangle vertex shader (zero vertex buffer allocation): three oversized vertices
// cover the viewport, and the interpolated `uv` spans [0, 1] over the visible area with v
// increasing downwards so the fragment shaders can address the frame directly from `in.uv`.
vertex QuadVertexOut prisma_fullscreen_vs(uint vid [[vertex_id]]) {
    float2 positions[3] = {
        float2(-1.0, -1.0),
        float2( 3.0, -1.0),
        float2(-1.0,  3.0)
    };
    float2 uvs[3] = {
        float2(0.0, 1.0),
        float2(2.0, 1.0),
        float2(0.0, -1.0)
    };
    QuadVertexOut out;
    out.position = float4(positions[vid], 0.0, 1.0);
    out.uv = uvs[vid];
    return out;
}

// Converts normalized [0, 1] Y, U (Cb) and V (Cr) samples to RGB clamped to [0, 1].
//   color_space 0: BT.709 full-range  (Cb/Cr centred on 0.5, BT.709 matrix)
//   color_space 1: BT.709 video-range (luma 16..235 and chroma 16..240 rescaled, BT.709 matrix)
//   color_space 2: BT.2020 full-range (Cb/Cr centred on 0.5, BT.2020 matrix)
static inline float3 yuv_to_rgb(float y, float u, float v, uint color_space) {
    if (color_space == 2u) {
        // BT.2020 full-range matrix.
        float cb = u - 0.5;
        float cr = v - 0.5;
        float r = y + 1.47460 * cr;
        float g = y - 0.16455 * cb - 0.57135 * cr;
        float b = y + 1.88140 * cb;
        return clamp(float3(r, g, b), 0.0, 1.0);
    } else if (color_space == 1u) {
        // BT.709 limited/video range (16..235 / 16..240)
        float yn = (y - 16.0 / 255.0) * (255.0 / 219.0);
        float cb = (u - 128.0 / 255.0) * (255.0 / 224.0);
        float cr = (v - 128.0 / 255.0) * (255.0 / 224.0);
        float r = yn + 1.57480 * cr;
        float g = yn - 0.18733 * cb - 0.46812 * cr;
        float b = yn + 1.85560 * cb;
        return clamp(float3(r, g, b), 0.0, 1.0);
    } else {
        // BT.709 full-range (0..255) — default for crisp 1:1 subpixel desktop text
        float cb = u - 0.5;
        float cr = v - 0.5;
        float r = y + 1.57480 * cr;
        float g = y - 0.18733 * cb - 0.46812 * cr;
        float b = y + 1.85560 * cb;
        return clamp(float3(r, g, b), 0.0, 1.0);
    }
}

// ----------------------------------------------------------------------------
// 1A. Native VideoToolbox HEVC RExt 4:4:4 Tri-Planar (Y, U, V) -> RGB [0, 1]
// Supports MTLPixelFormatR8Unorm (8-bit) and MTLPixelFormatR16Unorm (10-bit HDR)
// Fragment bindings: texture(0) Y, texture(1) U, texture(2) V (full-resolution single-channel
// planes) and buffer(0) PrismaColorUniforms; a nearest-neighbour, clamp-to-edge sampler is
// used so texel lookups are unfiltered and clamped at the edges. Returns RGB with alpha 1.0.
// ----------------------------------------------------------------------------
fragment float4 prisma_yuv444_triplanar_fs(
    QuadVertexOut in [[stage_in]],
    texture2d<float, access::sample> tex_y [[texture(0)]],
    texture2d<float, access::sample> tex_u [[texture(1)]],
    texture2d<float, access::sample> tex_v [[texture(2)]],
    constant PrismaColorUniforms& u [[buffer(0)]]
) {
    constexpr sampler nearest_s(coord::normalized, filter::nearest, address::clamp_to_edge);
    float y = tex_y.sample(nearest_s, in.uv).r;
    float cb = tex_u.sample(nearest_s, in.uv).r;
    float cr = tex_v.sample(nearest_s, in.uv).r;
    float3 rgb = yuv_to_rgb(y, cb, cr, u.color_space) * u.exposure_scale;
    return float4(rgb, 1.0);
}

// Compute variant of the tri-planar conversion: texture(0..2) Y/U/V (read access), texture(3)
// output RGBA/BGRA, buffer(0) PrismaColorUniforms. Bounds checked against u.width/u.height.
kernel void prisma_yuv444_triplanar_cs(
    texture2d<float, access::read> tex_y [[texture(0)]],
    texture2d<float, access::read> tex_u [[texture(1)]],
    texture2d<float, access::read> tex_v [[texture(2)]],
    texture2d<float, access::write> out_rgba [[texture(3)]],
    constant PrismaColorUniforms& u [[buffer(0)]],
    uint2 gid [[thread_position_in_grid]]
) {
    if (gid.x >= u.width || gid.y >= u.height) {
        return;
    }
    float y = tex_y.read(gid).r;
    float cb = tex_u.read(gid).r;
    float cr = tex_v.read(gid).r;
    float3 rgb = yuv_to_rgb(y, cb, cr, u.color_space) * u.exposure_scale;
    out_rgba.write(float4(rgb, 1.0), gid);
}

// ----------------------------------------------------------------------------
// 1B. Native Bi-Planar 4:4:4 (Y plane R8/R16 + interleaved full-res UV plane RG8/RG16)
// Bindings: texture(0) Y, texture(1) interleaved full-resolution UV (RG8Unorm/RG16Unorm),
// texture(2) output, buffer(0) PrismaColorUniforms. Bounds checked against u.width/u.height.
// ----------------------------------------------------------------------------
kernel void prisma_yuv444_biplanar_cs(
    texture2d<float, access::read> tex_y [[texture(0)]],
    texture2d<float, access::read> tex_uv [[texture(1)]],
    texture2d<float, access::write> out_rgba [[texture(2)]],
    constant PrismaColorUniforms& u [[buffer(0)]],
    uint2 gid [[thread_position_in_grid]]
) {
    if (gid.x >= u.width || gid.y >= u.height) {
        return;
    }
    float y = tex_y.read(gid).r;
    float2 uv = tex_uv.read(gid).rg;
    float3 rgb = yuv_to_rgb(y, uv.x, uv.y, u.color_space) * u.exposure_scale;
    out_rgba.write(float4(rgb, 1.0), gid);
}

// ----------------------------------------------------------------------------
// 2. Dual-NV12 Chroma-Reconstructed 4:4:4 Shader (for iOS/iPadOS/older Macs)
//
// Exact 2x2 block packing produced by Host `bgra_to_dual_nv12.hlsl`:
//   tex0_y  (W   x H  , R8):  Full-resolution Y(x, y)
//   tex0_uv (W/2 x H/2, RG8): (U, V) for even-even pixel (2*cx,   2*cy  )
//   tex1_y  (W   x H  , R8):  Row 2*cy+0 -> [U(1,0), V(1,0)] for (2*cx+1, 2*cy  )
//                             Row 2*cy+1 -> [U(0,1), V(0,1)] for (2*cx,   2*cy+1)
//   tex1_uv (W/2 x H/2, RG8): (U, V) for odd-odd pixel   (2*cx+1, 2*cy+1)
//
// Reconstructs exact 1:1 subpixel YUV 4:4:4 without needing a HW 4:4:4 decoder.
//
// Each decoded 4:2:0 CVPixelBuffer is mapped as two textures: plane 0 (R8Unorm, W x H) and
// plane 1 (RG8Unorm, W/2 x H/2). Substream 0 (primary) provides tex0_y/tex0_uv; substream 1
// (auxiliary chroma) provides tex1_y/tex1_uv, whose luma plane carries the off-diagonal chroma
// pairs and whose UV plane carries the odd-odd pixel.
// ----------------------------------------------------------------------------
static inline float2 reconstruct_dual_nv12_chroma(
    uint2 px,
    texture2d<float, access::read> tex0_uv,
    texture2d<float, access::read> tex1_y,
    texture2d<float, access::read> tex1_uv
) {
    uint2 block = px >> 1u;
    uint2 base = block << 1u;
    // 2x2 block parity: 0 = even_x/even_y, 1 = odd_x/even_y, 2 = even_x/odd_y, 3 = odd/odd.
    uint parity = ((px.y & 1u) << 1u) | (px.x & 1u);

    // All reads are exact texel reads at the block or block-relative coordinates (no filtering).
    if (parity == 0u) {
        // (even_x, even_y): primary NV12 UV plane
        return tex0_uv.read(block).rg;
    } else if (parity == 1u) {
        // (odd_x, even_y): auxiliary NV12 Y plane top row
        float cb = tex1_y.read(uint2(base.x, base.y)).r;
        float cr = tex1_y.read(uint2(base.x + 1u, base.y)).r;
        return float2(cb, cr);
    } else if (parity == 2u) {
        // (even_x, odd_y): auxiliary NV12 Y plane bottom row
        float cb = tex1_y.read(uint2(base.x, base.y + 1u)).r;
        float cr = tex1_y.read(uint2(base.x + 1u, base.y + 1u)).r;
        return float2(cb, cr);
    } else {
        // (odd_x, odd_y): auxiliary NV12 UV plane
        return tex1_uv.read(block).rg;
    }
}

// Compute kernel for Dual-NV12 reconstruction, used by `compositeDualNv12Primary:aux:frameId:`.
// Bindings: texture(0) primary Y, texture(1) primary UV, texture(2) auxiliary Y, texture(3)
// auxiliary UV, texture(4) output RGBA/BGRA, buffer(0) PrismaColorUniforms. Bounds checked
// against u.width/u.height; launched with 16x16 thread groups.
kernel void prisma_dual_nv12_to_444_cs(
    texture2d<float, access::read> tex0_y [[texture(0)]],
    texture2d<float, access::read> tex0_uv [[texture(1)]],
    texture2d<float, access::read> tex1_y [[texture(2)]],
    texture2d<float, access::read> tex1_uv [[texture(3)]],
    texture2d<float, access::write> out_rgba [[texture(4)]],
    constant PrismaColorUniforms& u [[buffer(0)]],
    uint2 gid [[thread_position_in_grid]]
) {
    if (gid.x >= u.width || gid.y >= u.height) {
        return;
    }
    float y = tex0_y.read(gid).r;
    float2 uv = reconstruct_dual_nv12_chroma(gid, tex0_uv, tex1_y, tex1_uv);
    float3 rgb = yuv_to_rgb(y, uv.x, uv.y, u.color_space) * u.exposure_scale;
    out_rgba.write(float4(rgb, 1.0), gid);
}

// Fragment variant of Dual-NV12 reconstruction. Uses read access (no sampler): converts the
// interpolated `in.uv` to a pixel index clamped to width-1 and height-1, reconstructs chroma
// with exact texel reads, and returns RGB with alpha 1.0.
fragment float4 prisma_dual_nv12_to_444_fs(
    QuadVertexOut in [[stage_in]],
    texture2d<float, access::read> tex0_y [[texture(0)]],
    texture2d<float, access::read> tex0_uv [[texture(1)]],
    texture2d<float, access::read> tex1_y [[texture(2)]],
    texture2d<float, access::read> tex1_uv [[texture(3)]],
    constant PrismaColorUniforms& u [[buffer(0)]]
) {
    uint2 px = uint2(
        min(uint(in.uv.x * float(u.width)), u.width - 1u),
        min(uint(in.uv.y * float(u.height)), u.height - 1u)
    );
    float y = tex0_y.read(px).r;
    float2 uv = reconstruct_dual_nv12_chroma(px, tex0_uv, tex1_y, tex1_uv);
    float3 rgb = yuv_to_rgb(y, uv.x, uv.y, u.color_space) * u.exposure_scale;
    return float4(rgb, 1.0);
}
