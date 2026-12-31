//! Zero-copy macOS Metal GPU color-space converter for decoded VideoToolbox `CVImageBuffer`s.
//!
//! Wraps IOSurface-backed `CVImageBuffer` planes directly into `MTLTexture`s via
//! `CVMetalTextureCache` (including Apple Silicon lossless-compressed hardware decode surfaces
//! such as `'&8v0'`, `'&8v4'`, `'&8f0'`, `'&8f4'`, `'&xv0'`, `'&xv4'`, as well as standard
//! `'420v'`, `'420f'`, `'444v'`, `'444f'`, `'x420'`, `'xf20'`, `'x444'`, `'xf44'`), converts to
//! tightly packed `RGBA8` in a single Metal compute pass, and reads back from a reusable
//! `StorageModeShared` buffer.
//!
//! The entry point is [`MetalConverter`]: [`MetalConverter::new`] creates the default Metal
//! device, command queue, `CVMetalTextureCache`, and the pipelines compiled from the embedded
//! MSL source, and each `convert_*` method dispatches one kernel per frame (except single-plane
//! buffers, which fall back to a CPU copy if Metal texture binding fails). A conversion commits a
//! command buffer and waits for GPU completion (`waitUntilCompleted`) before copying pixels out
//! of the shared output buffer, so the returned data is always synchronized with the CPU. Created
//! `CVMetalTexture` wrappers are released when the conversion finishes, and the texture cache is
//! flushed afterwards so CoreVideo can recycle the source IOSurface.
//!
//! Plane count selects the kernel: zero planes use single-plane `bgra_to_rgba`, two planes use a
//! bi-planar kernel, and three planes use a tri-planar kernel. 4:4:4 planes are read 1:1, while
//! 4:2:0/4:2:2 chroma is sampled with normalized bilinear filtering. Matrix and range are taken
//! from the `CVImageBuffer` YCbCr matrix attachment and the FourCC full-range marker, falling
//! back to [`ColorHint`].

#![allow(non_upper_case_globals)]

use std::ffi::c_void;
use std::mem;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU64, Ordering};

use objc2::msg_send;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::{CFBoolean, CFDictionary, CFEqual, CFRetained, CFType};
use objc2_core_video::{
    CVImageBuffer, CVMetalTexture, CVMetalTextureCache, CVMetalTextureGetTexture, CVPixelBuffer,
    CVPixelBufferCreate, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow,
    CVPixelBufferGetHeight, CVPixelBufferGetHeightOfPlane, CVPixelBufferGetPixelFormatType,
    CVPixelBufferGetPlaneCount, CVPixelBufferGetWidth, CVPixelBufferGetWidthOfPlane,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVImageBufferYCbCrMatrixKey, kCVImageBufferYCbCrMatrix_ITU_R_601_4,
    kCVImageBufferYCbCrMatrix_ITU_R_709_2, kCVImageBufferYCbCrMatrix_ITU_R_2020,
    kCVPixelBufferIOSurfaceOpenGLTextureCompatibilityKey, kCVPixelBufferIOSurfacePropertiesKey,
    kCVPixelBufferMetalCompatibilityKey, kCVPixelBufferOpenGLCompatibilityKey,
    kCVPixelFormatType_32BGRA, kCVPixelFormatType_32RGBA, kCVPixelFormatType_Lossless_32BGRA,
    kCVPixelFormatType_Lossy_32BGRA, kCVReturnSuccess,
};
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBuffer, MTLCommandBuffer, MTLCommandBufferStatus, MTLCommandEncoder, MTLCommandQueue,
    MTLComputeCommandEncoder, MTLComputePipelineState, MTLCreateSystemDefaultDevice, MTLDevice,
    MTLLibrary, MTLPixelFormat, MTLResourceOptions, MTLSize, MTLStorageMode, MTLTexture,
    MTLTextureDescriptor, MTLTextureUsage,
};

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    #[link_name = "CVPixelBufferGetIOSurface"]
    fn cv_pixel_buffer_get_iosurface_raw(pixel_buffer: *const c_void) -> *mut c_void;
}

#[link(name = "IOSurface", kind = "framework")]
unsafe extern "C" {
    fn IOSurfaceGetID(buffer: *mut c_void) -> u32;
}

use crate::pixel::{ColorMatrix, ColorRange};

/// Fallback colour metadata supplied by the caller when the `CVImageBuffer` carries no explicit
/// YCbCr matrix attachment or full-range FourCC marker.
///
/// [`Default`] selects BT.709 limited range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorHint {
    /// Fallback colour matrix used when the image carries no recognized
    /// `kCVImageBufferYCbCrMatrixKey` attachment.
    pub matrix: ColorMatrix,
    /// Fallback range used when the FourCC carries no `'f'` full-range marker.
    pub range: ColorRange,
}

impl Default for ColorHint {
    fn default() -> Self {
        Self {
            matrix: ColorMatrix::Bt709,
            range: ColorRange::Limited,
        }
    }
}

/// Shader `color_mode` value for BT.709 full range.
const COLOR_MODE_BT709_FULL: u32 = 0;
/// Shader `color_mode` value for BT.709 limited range.
const COLOR_MODE_BT709_LIMITED: u32 = 1;
/// Shader `color_mode` value for BT.601 full range.
const COLOR_MODE_BT601_FULL: u32 = 2;
/// Shader `color_mode` value for BT.601 limited range.
const COLOR_MODE_BT601_LIMITED: u32 = 3;
/// Shader `color_mode` value for BT.2020 full range.
const COLOR_MODE_BT2020_FULL: u32 = 4;
/// Shader `color_mode` value for BT.2020 limited range.
const COLOR_MODE_BT2020_LIMITED: u32 = 5;

/// `#[repr(C)]` uniform block shared with the shader's `ConvertUniforms` struct.
#[repr(C)]
#[derive(Clone, Copy)]
struct ConvertUniforms {
    /// Output width in pixels.
    out_width: u32,
    /// Output height in pixels.
    out_height: u32,
    /// Luma plane width, used to derive normalized chroma sample coordinates.
    luma_width: u32,
    /// Luma plane height, used to derive normalized chroma sample coordinates.
    luma_height: u32,
    /// Encoded matrix/range selector (`COLOR_MODE_*`).
    color_mode: u32,
    /// `0` for 8-bit UNORM planes, `1` for 10-bit MSB-aligned samples in 16-bit UNORM planes.
    is_10bit: u32,
    /// Padding word mirroring `_pad0` in the shader.
    _pad0: u32,
    /// Padding word mirroring `_pad1` in the shader.
    _pad1: u32,
}

/// Embedded Metal Shading Language source compiled when [`MetalConverter::new`] runs.
///
/// Defines six compute kernels: `biplanar_420_to_rgba`, `biplanar_444_to_rgba`,
/// `triplanar_444_to_rgba`, `triplanar_420_to_rgba`, `dual_nv12_to_rgba` (exact 2x2 parity
/// reconstruction of 4:4:4 chroma from the Dual-NV12 substream pair), and `bgra_to_rgba`.
/// Textures bind to `texture(0..n)`, the output pixel buffer binds to `buffer(0)`, and
/// `ConvertUniforms` is passed inline through `setBytes` at `buffer(1)`.
const MSL_SOURCE: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct ConvertUniforms {
    uint out_width;
    uint out_height;
    uint luma_width;
    uint luma_height;
    // 0 = BT.709 Full, 1 = BT.709 Limited,
    // 2 = BT.601 Full, 3 = BT.601 Limited,
    // 4 = BT.2020 Full, 5 = BT.2020 Limited
    uint color_mode;
    // 0 = 8-bit UNORM, 1 = 10-bit MSB-aligned in 16-bit UNORM ('x420', '&xv0', etc.)
    uint is_10bit;
    uint _pad0;
    uint _pad1;
};

static inline float3 yuv_to_rgb(float y, float u, float v, uint color_mode, uint is_10bit) {
    bool limited = (color_mode & 1u) != 0u;
    float yn;
    float cb;
    float cr;

    if (is_10bit != 0u) {
        if (limited) {
            // 10-bit MSB-aligned in uint16 (val << 6):
            // Y: 64..940 -> 4096..60160 (span 56064)
            // C: 64..960, center 512 -> 4096..61440 (center 32768, span 57344)
            yn = (y - (4096.0f / 65535.0f)) * (65535.0f / 56064.0f);
            cb = (u - (32768.0f / 65535.0f)) * (65535.0f / 57344.0f);
            cr = (v - (32768.0f / 65535.0f)) * (65535.0f / 57344.0f);
        } else {
            // 10-bit full range MSB-aligned in uint16: 0..1023 -> 0..65472, center 32768
            yn = y * (65535.0f / 65472.0f);
            cb = (u - (32768.0f / 65535.0f)) * (65535.0f / 65472.0f);
            cr = (v - (32768.0f / 65535.0f)) * (65535.0f / 65472.0f);
        }
    } else {
        if (limited) {
            // 8-bit video range: Y 16..235 (span 219), C 16..240 (center 128, span 224)
            yn = (y - (16.0f / 255.0f)) * (255.0f / 219.0f);
            cb = (u - (128.0f / 255.0f)) * (255.0f / 224.0f);
            cr = (v - (128.0f / 255.0f)) * (255.0f / 224.0f);
        } else {
            // 8-bit full range: Y 0..255, C 0..255 (neutral 128)
            yn = y;
            cb = u - (128.0f / 255.0f);
            cr = v - (128.0f / 255.0f);
        }
    }

    uint matrix = color_mode >> 1u;
    float r;
    float g;
    float b;
    if (matrix == 1u) {
        // ITU-R BT.601
        r = yn + 1.40200f * cr;
        g = yn - 0.344136f * cb - 0.714136f * cr;
        b = yn + 1.77200f * cb;
    } else if (matrix == 2u) {
        // ITU-R BT.2020
        r = yn + 1.47460f * cr;
        g = yn - 0.164553f * cb - 0.571353f * cr;
        b = yn + 1.88140f * cb;
    } else {
        // ITU-R BT.709
        r = yn + 1.57480f * cr;
        g = yn - 0.187324f * cb - 0.468124f * cr;
        b = yn + 1.85560f * cb;
    }
    return clamp(float3(r, g, b), 0.0f, 1.0f);
}

static inline uchar4 rgb_to_rgba8(float3 rgb) {
    float3 scaled = clamp(rgb, 0.0f, 1.0f) * 255.0f + 0.5f;
    return uchar4(uchar(scaled.r), uchar(scaled.g), uchar(scaled.b), uchar(255u));
}

// 1. Bi-planar 4:2:0 / 4:2:2 -> RGBA8 with normalized bilinear chroma interpolation.
kernel void biplanar_420_to_rgba(
    texture2d<float, access::read> tex_y [[texture(0)]],
    texture2d<float, access::sample> tex_uv [[texture(1)]],
    device uchar4* out_rgba [[buffer(0)]],
    constant ConvertUniforms& u [[buffer(1)]],
    uint2 gid [[thread_position_in_grid]]
) {
    if (gid.x >= u.out_width || gid.y >= u.out_height) {
        return;
    }
    constexpr sampler uv_sampler(coord::normalized, filter::linear, address::clamp_to_edge);
    float2 uv_coord = (float2(gid) + 0.5f) / float2(float(u.luma_width), float(u.luma_height));
    float y = tex_y.read(gid).r;
    float2 uv = tex_uv.sample(uv_sampler, uv_coord, level(0.0f)).rg;
    float3 rgb = yuv_to_rgb(y, uv.x, uv.y, u.color_mode, u.is_10bit);
    out_rgba[gid.y * u.out_width + gid.x] = rgb_to_rgba8(rgb);
}

// 2. Bi-planar 4:4:4 -> RGBA8 with exact 1:1 subpixel chroma reads.
kernel void biplanar_444_to_rgba(
    texture2d<float, access::read> tex_y [[texture(0)]],
    texture2d<float, access::read> tex_uv [[texture(1)]],
    device uchar4* out_rgba [[buffer(0)]],
    constant ConvertUniforms& u [[buffer(1)]],
    uint2 gid [[thread_position_in_grid]]
) {
    if (gid.x >= u.out_width || gid.y >= u.out_height) {
        return;
    }
    float y = tex_y.read(gid).r;
    float2 uv = tex_uv.read(gid).rg;
    float3 rgb = yuv_to_rgb(y, uv.x, uv.y, u.color_mode, u.is_10bit);
    out_rgba[gid.y * u.out_width + gid.x] = rgb_to_rgba8(rgb);
}

// 3. Tri-planar 4:4:4 -> RGBA8 with exact 1:1 reads across Y, U, V planes.
kernel void triplanar_444_to_rgba(
    texture2d<float, access::read> tex_y [[texture(0)]],
    texture2d<float, access::read> tex_u [[texture(1)]],
    texture2d<float, access::read> tex_v [[texture(2)]],
    device uchar4* out_rgba [[buffer(0)]],
    constant ConvertUniforms& u [[buffer(1)]],
    uint2 gid [[thread_position_in_grid]]
) {
    if (gid.x >= u.out_width || gid.y >= u.out_height) {
        return;
    }
    float y = tex_y.read(gid).r;
    float cb = tex_u.read(gid).r;
    float cr = tex_v.read(gid).r;
    float3 rgb = yuv_to_rgb(y, cb, cr, u.color_mode, u.is_10bit);
    out_rgba[gid.y * u.out_width + gid.x] = rgb_to_rgba8(rgb);
}

// 3b. Tri-planar 4:2:0 / 4:2:2 -> RGBA8 with bilinear chroma sampling.
kernel void triplanar_420_to_rgba(
    texture2d<float, access::read> tex_y [[texture(0)]],
    texture2d<float, access::sample> tex_u [[texture(1)]],
    texture2d<float, access::sample> tex_v [[texture(2)]],
    device uchar4* out_rgba [[buffer(0)]],
    constant ConvertUniforms& u [[buffer(1)]],
    uint2 gid [[thread_position_in_grid]]
) {
    if (gid.x >= u.out_width || gid.y >= u.out_height) {
        return;
    }
    constexpr sampler uv_sampler(coord::normalized, filter::linear, address::clamp_to_edge);
    float2 uv_coord = (float2(gid) + 0.5f) / float2(float(u.luma_width), float(u.luma_height));
    float y = tex_y.read(gid).r;
    float cb = tex_u.sample(uv_sampler, uv_coord, level(0.0f)).r;
    float cr = tex_v.sample(uv_sampler, uv_coord, level(0.0f)).r;
    float3 rgb = yuv_to_rgb(y, cb, cr, u.color_mode, u.is_10bit);
    out_rgba[gid.y * u.out_width + gid.x] = rgb_to_rgba8(rgb);
}

// 4. Dual-NV12 -> RGBA8 exact 2x2 parity 4:4:4 chroma reconstruction.
// Matches `crates/host-win/shaders/bgra_to_dual_nv12.hlsl` and
// `native-render/apple-metal/PrismaChroma444.metal`:
//   parity 0 (even_x, even_y): tex0_uv[block].rg
//   parity 1 (odd_x,  even_y): (tex1_y[base.x, base.y],       tex1_y[base.x + 1, base.y])
//   parity 2 (even_x, odd_y):  (tex1_y[base.x, base.y + 1],   tex1_y[base.x + 1, base.y + 1])
//   parity 3 (odd_x,  odd_y):  tex1_uv[block].rg
kernel void dual_nv12_to_rgba(
    texture2d<float, access::read> tex0_y [[texture(0)]],
    texture2d<float, access::read> tex0_uv [[texture(1)]],
    texture2d<float, access::read> tex1_y [[texture(2)]],
    texture2d<float, access::read> tex1_uv [[texture(3)]],
    device uchar4* out_rgba [[buffer(0)]],
    constant ConvertUniforms& u [[buffer(1)]],
    uint2 gid [[thread_position_in_grid]]
) {
    if (gid.x >= u.out_width || gid.y >= u.out_height) {
        return;
    }
    uint2 block = gid >> 1u;
    uint2 base = block << 1u;
    uint parity = ((gid.y & 1u) << 1u) | (gid.x & 1u);
    uint max_x = max(u.luma_width, 1u) - 1u;
    uint max_y = max(u.luma_height, 1u) - 1u;

    float2 uv;
    if (parity == 0u) {
        uv = tex0_uv.read(block).rg;
    } else if (parity == 1u) {
        float cb = tex1_y.read(uint2(base.x, base.y)).r;
        float cr = tex1_y.read(uint2(min(base.x + 1u, max_x), base.y)).r;
        uv = float2(cb, cr);
    } else if (parity == 2u) {
        uint row_y = min(base.y + 1u, max_y);
        float cb = tex1_y.read(uint2(base.x, row_y)).r;
        float cr = tex1_y.read(uint2(min(base.x + 1u, max_x), row_y)).r;
        uv = float2(cb, cr);
    } else {
        uv = tex1_uv.read(block).rg;
    }

    float y = tex0_y.read(gid).r;
    float3 rgb = yuv_to_rgb(y, uv.x, uv.y, u.color_mode, u.is_10bit);
    out_rgba[gid.y * u.out_width + gid.x] = rgb_to_rgba8(rgb);
}

// 5. Single-plane BGRA8 / RGBA8 IOSurface -> tightly packed RGBA8 buffer.
kernel void bgra_to_rgba(
    texture2d<float, access::read> tex_bgra [[texture(0)]],
    device uchar4* out_rgba [[buffer(0)]],
    constant ConvertUniforms& u [[buffer(1)]],
    uint2 gid [[thread_position_in_grid]]
) {
    if (gid.x >= u.out_width || gid.y >= u.out_height) {
        return;
    }
    float4 c = tex_bgra.read(gid);
    out_rgba[gid.y * u.out_width + gid.x] = rgb_to_rgba8(c.rgb);
}

// 6. Zero-copy IOSurface-backed BGRA8Unorm texture outputs (texture(4), uniforms at buffer(1)).
kernel void biplanar_420_to_tex(
    texture2d<float, access::read> tex_y [[texture(0)]],
    texture2d<float, access::sample> tex_uv [[texture(1)]],
    texture2d<float, access::write> out_tex [[texture(4)]],
    constant ConvertUniforms& u [[buffer(1)]],
    uint2 gid [[thread_position_in_grid]]
) {
    if (gid.x >= u.out_width || gid.y >= u.out_height) {
        return;
    }
    constexpr sampler uv_sampler(coord::normalized, filter::linear, address::clamp_to_edge);
    float2 uv_coord = (float2(gid) + 0.5f) / float2(float(u.luma_width), float(u.luma_height));
    float y = tex_y.read(gid).r;
    float2 uv = tex_uv.sample(uv_sampler, uv_coord, level(0.0f)).rg;
    float3 rgb = yuv_to_rgb(y, uv.x, uv.y, u.color_mode, u.is_10bit);
    out_tex.write(float4(rgb, 1.0f), gid);
}

kernel void biplanar_444_to_tex(
    texture2d<float, access::read> tex_y [[texture(0)]],
    texture2d<float, access::read> tex_uv [[texture(1)]],
    texture2d<float, access::write> out_tex [[texture(4)]],
    constant ConvertUniforms& u [[buffer(1)]],
    uint2 gid [[thread_position_in_grid]]
) {
    if (gid.x >= u.out_width || gid.y >= u.out_height) {
        return;
    }
    float y = tex_y.read(gid).r;
    float2 uv = tex_uv.read(gid).rg;
    float3 rgb = yuv_to_rgb(y, uv.x, uv.y, u.color_mode, u.is_10bit);
    out_tex.write(float4(rgb, 1.0f), gid);
}

kernel void triplanar_444_to_tex(
    texture2d<float, access::read> tex_y [[texture(0)]],
    texture2d<float, access::read> tex_u [[texture(1)]],
    texture2d<float, access::read> tex_v [[texture(2)]],
    texture2d<float, access::write> out_tex [[texture(4)]],
    constant ConvertUniforms& u [[buffer(1)]],
    uint2 gid [[thread_position_in_grid]]
) {
    if (gid.x >= u.out_width || gid.y >= u.out_height) {
        return;
    }
    float y = tex_y.read(gid).r;
    float cb = tex_u.read(gid).r;
    float cr = tex_v.read(gid).r;
    float3 rgb = yuv_to_rgb(y, cb, cr, u.color_mode, u.is_10bit);
    out_tex.write(float4(rgb, 1.0f), gid);
}

kernel void triplanar_420_to_tex(
    texture2d<float, access::read> tex_y [[texture(0)]],
    texture2d<float, access::sample> tex_u [[texture(1)]],
    texture2d<float, access::sample> tex_v [[texture(2)]],
    texture2d<float, access::write> out_tex [[texture(4)]],
    constant ConvertUniforms& u [[buffer(1)]],
    uint2 gid [[thread_position_in_grid]]
) {
    if (gid.x >= u.out_width || gid.y >= u.out_height) {
        return;
    }
    constexpr sampler uv_sampler(coord::normalized, filter::linear, address::clamp_to_edge);
    float2 uv_coord = (float2(gid) + 0.5f) / float2(float(u.luma_width), float(u.luma_height));
    float y = tex_y.read(gid).r;
    float cb = tex_u.sample(uv_sampler, uv_coord, level(0.0f)).r;
    float cr = tex_v.sample(uv_sampler, uv_coord, level(0.0f)).r;
    float3 rgb = yuv_to_rgb(y, cb, cr, u.color_mode, u.is_10bit);
    out_tex.write(float4(rgb, 1.0f), gid);
}

kernel void dual_nv12_to_tex(
    texture2d<float, access::read> tex0_y [[texture(0)]],
    texture2d<float, access::read> tex0_uv [[texture(1)]],
    texture2d<float, access::read> tex1_y [[texture(2)]],
    texture2d<float, access::read> tex1_uv [[texture(3)]],
    texture2d<float, access::write> out_tex [[texture(4)]],
    constant ConvertUniforms& u [[buffer(1)]],
    uint2 gid [[thread_position_in_grid]]
) {
    if (gid.x >= u.out_width || gid.y >= u.out_height) {
        return;
    }
    uint2 block = gid >> 1u;
    uint2 base = block << 1u;
    uint parity = ((gid.y & 1u) << 1u) | (gid.x & 1u);
    uint max_x = max(u.luma_width, 1u) - 1u;
    uint max_y = max(u.luma_height, 1u) - 1u;

    float2 uv;
    if (parity == 0u) {
        uv = tex0_uv.read(block).rg;
    } else if (parity == 1u) {
        float cb = tex1_y.read(uint2(base.x, base.y)).r;
        float cr = tex1_y.read(uint2(min(base.x + 1u, max_x), base.y)).r;
        uv = float2(cb, cr);
    } else if (parity == 2u) {
        uint row_y = min(base.y + 1u, max_y);
        float cb = tex1_y.read(uint2(base.x, row_y)).r;
        float cr = tex1_y.read(uint2(min(base.x + 1u, max_x), row_y)).r;
        uv = float2(cb, cr);
    } else {
        uv = tex1_uv.read(block).rg;
    }

    float y = tex0_y.read(gid).r;
    float3 rgb = yuv_to_rgb(y, uv.x, uv.y, u.color_mode, u.is_10bit);
    out_tex.write(float4(rgb, 1.0f), gid);
}

kernel void bgra_to_tex(
    texture2d<float, access::read> tex_bgra [[texture(0)]],
    texture2d<float, access::write> out_tex [[texture(4)]],
    constant ConvertUniforms& u [[buffer(1)]],
    uint2 gid [[thread_position_in_grid]]
) {
    if (gid.x >= u.out_width || gid.y >= u.out_height) {
        return;
    }
    float4 c = tex_bgra.read(gid);
    out_tex.write(float4(c.rgb, 1.0f), gid);
}
"#;

/// Zero-copy IOSurface-backed `BGRA8Unorm` frame written directly by Metal compute and sampled
/// directly by OpenGL (`CGLTexImageIOSurface2D` with `GL_TEXTURE_RECTANGLE`).
pub struct MacIoSurfaceFrame {
    pixel_buffer: CFRetained<CVImageBuffer>,
    mtl_texture: Retained<ProtocolObject<dyn MTLTexture>>,
    iosurface_ptr: *mut c_void,
    surface_id: u32,
    width: u32,
    height: u32,
    write_seq: AtomicU64,
}

// SAFETY: `pixel_buffer` retains the underlying `IOSurfaceRef` for the entire lifetime of this
// struct; GPU writes happen only while the decoder thread holds unique ownership (`strong_count
// == 1`) and completes `waitUntilCompleted` before publishing to the UI thread for read-only GL
// sampling.
unsafe impl Send for MacIoSurfaceFrame {}
unsafe impl Sync for MacIoSurfaceFrame {}

impl MacIoSurfaceFrame {
    /// Width of the backing IOSurface texture in pixels.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Height of the backing IOSurface texture in pixels.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Kernel-assigned IOSurface identifier for GL binding cache invalidation.
    pub fn surface_id(&self) -> u32 {
        self.surface_id
    }

    /// Raw `IOSurfaceRef` retained by `pixel_buffer`, valid while `self` is alive.
    pub fn iosurface_ptr(&self) -> *mut c_void {
        self.iosurface_ptr
    }

    /// Monotonic write sequence incremented after each completed Metal compute pass.
    pub fn write_seq(&self) -> u64 {
        self.write_seq.load(Ordering::Acquire)
    }

    fn bump_write_seq(&self) {
        self.write_seq.fetch_add(1, Ordering::Release);
    }

    /// Materializes an `egui::ColorImage` by reading the `32BGRA` IOSurface on the CPU.
    ///
    /// Used only on demand (for example `--smoke-connect` PPM export, takeover replay, or tests),
    /// never on the normal macOS zero-copy display path.
    pub fn to_color_image(&self) -> Option<egui::ColorImage> {
        let w = self.width as usize;
        let h = self.height as usize;
        if w == 0 || h == 0 {
            return None;
        }
        // SAFETY: `self.pixel_buffer` is a live `32BGRA` pixel buffer; locked read-only and
        // unlocked unconditionally before returning.
        let lock_status =
            unsafe { CVPixelBufferLockBaseAddress(&self.pixel_buffer, CVPixelBufferLockFlags::ReadOnly) };
        if lock_status != kCVReturnSuccess {
            return None;
        }
        let result = (|| {
            let base = CVPixelBufferGetBaseAddress(&self.pixel_buffer).cast::<u8>();
            if base.is_null() {
                return None;
            }
            let stride = CVPixelBufferGetBytesPerRow(&self.pixel_buffer);
            let row_bytes = w.checked_mul(4)?;
            if stride < row_bytes {
                return None;
            }
            let mut pixels = Vec::with_capacity(w.checked_mul(h)?);
            for y in 0..h {
                // SAFETY: base is locked read-only and `stride >= row_bytes`.
                let row = unsafe { std::slice::from_raw_parts(base.add(y * stride), row_bytes) };
                for px in row.chunks_exact(4) {
                    pixels.push(egui::Color32::from_rgba_premultiplied(
                        px[2], px[1], px[0], 255,
                    ));
                }
            }
            Some(egui::ColorImage::new([w, h], pixels))
        })();
        // SAFETY: matches the successful read-only lock above.
        unsafe {
            CVPixelBufferUnlockBaseAddress(&self.pixel_buffer, CVPixelBufferLockFlags::ReadOnly);
        }
        result
    }
}

/// Retained `CVMetalTexture` paired with its underlying `MTLTexture`.
/// Holding `_cv_tex` prevents CoreVideo from recycling the IOSurface plane before GPU completion.
struct BoundPlane {
    /// CoreVideo texture wrapper from which `mtl_tex` was obtained.
    _cv_tex: CFRetained<CVMetalTexture>,
    /// Metal texture view into the IOSurface plane bound to the compute encoder.
    mtl_tex: Retained<ProtocolObject<dyn MTLTexture>>,
}

/// Reusable Metal compute converter that turns `CVImageBuffer` frames into tightly packed `RGBA8`.
///
/// Holds the system default Metal device, a single command queue, the `CVMetalTextureCache` used
/// to wrap IOSurface planes, the prebuilt compute pipelines, and a lazily grown shared output
/// buffer that is reused across frames.
pub struct MetalConverter {
    /// System default Metal device that owns the pipelines and buffers.
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    /// Command queue that creates and submits one command buffer per conversion.
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    /// CoreVideo cache wrapping `CVImageBuffer` planes as Metal textures.
    texture_cache: CFRetained<CVMetalTextureCache>,
    /// Pipeline running `biplanar_420_to_rgba` for 2-plane 4:2:0 / 4:2:2 sources.
    pipe_biplanar_420: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
    /// Pipeline running `biplanar_444_to_rgba` for 2-plane 1:1 chroma sources.
    pipe_biplanar_444: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
    /// Pipeline running `triplanar_444_to_rgba` for 3-plane 1:1 chroma sources.
    pipe_triplanar_444: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
    /// Pipeline running `triplanar_420_to_rgba` for 3-plane 4:2:0 / 4:2:2 sources.
    pipe_triplanar_420: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
    /// Pipeline running `dual_nv12_to_rgba` for Dual-NV12 4:4:4 reconstruction.
    pipe_dual_nv12: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
    /// Pipeline running `bgra_to_rgba` for single-plane 32BGRA/32RGBA sources.
    pipe_bgra: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
    /// Zero-copy IOSurface-texture pipelines matching the 6 kernels above.
    pipe_biplanar_420_tex: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
    pipe_biplanar_444_tex: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
    pipe_triplanar_444_tex: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
    pipe_triplanar_420_tex: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
    pipe_dual_nv12_tex: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
    pipe_bgra_tex: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
    /// Reusable `StorageModeShared` RGBA8 output buffer, grown on demand.
    output_buf: Option<Retained<ProtocolObject<dyn MTLBuffer>>>,
}

// SAFETY: `MetalConverter` is exclusively owned and accessed through `&mut self` (typically on
// the dedicated `"prisma-decoder"` thread). Metal devices, queues, pipelines, buffers, and
// CoreVideo texture caches may be moved across threads as long as they are not used concurrently.
unsafe impl Send for MetalConverter {}

impl MetalConverter {
    /// Initializes Metal device, command queue, compiled compute pipelines, and `CVMetalTextureCache`.
    ///
    /// Compiles the embedded MSL source once and builds a compute pipeline for each of the six
    /// kernel entry points inside an autorelease pool.
    ///
    /// # Errors
    ///
    /// Returns an error when no system default Metal device is available, the queue or shader
    /// library cannot be created, any kernel pipeline fails to build, or texture cache creation
    /// fails.
    pub fn new() -> Result<Self, String> {
        autoreleasepool(|_| {
            let device = MTLCreateSystemDefaultDevice()
                .ok_or_else(|| "no system default Metal device available".to_string())?;
            let queue = device
                .newCommandQueue()
                .ok_or_else(|| "MTLDevice::newCommandQueue returned nil".to_string())?;

            let source = NSString::from_str(MSL_SOURCE);
            let library = device
                .newLibraryWithSource_options_error(&source, None)
                .map_err(|err| format!("failed to compile Metal CSC shader library: {err}"))?;

            let pipe_biplanar_420 = build_pipeline(&device, &library, "biplanar_420_to_rgba")?;
            let pipe_biplanar_444 = build_pipeline(&device, &library, "biplanar_444_to_rgba")?;
            let pipe_triplanar_444 = build_pipeline(&device, &library, "triplanar_444_to_rgba")?;
            let pipe_triplanar_420 = build_pipeline(&device, &library, "triplanar_420_to_rgba")?;
            let pipe_dual_nv12 = build_pipeline(&device, &library, "dual_nv12_to_rgba")?;
            let pipe_bgra = build_pipeline(&device, &library, "bgra_to_rgba")?;
            let pipe_biplanar_420_tex = build_pipeline(&device, &library, "biplanar_420_to_tex")?;
            let pipe_biplanar_444_tex = build_pipeline(&device, &library, "biplanar_444_to_tex")?;
            let pipe_triplanar_444_tex = build_pipeline(&device, &library, "triplanar_444_to_tex")?;
            let pipe_triplanar_420_tex = build_pipeline(&device, &library, "triplanar_420_to_tex")?;
            let pipe_dual_nv12_tex = build_pipeline(&device, &library, "dual_nv12_to_tex")?;
            let pipe_bgra_tex = build_pipeline(&device, &library, "bgra_to_tex")?;

            let mut cache_ptr: *mut CVMetalTextureCache = ptr::null_mut();
            // SAFETY: `device` is a live Metal device and `cache_ptr` is a valid out pointer that
            // is checked for null before being adopted below.
            let status = unsafe {
                CVMetalTextureCache::create(
                    None,
                    None,
                    &*device,
                    None,
                    NonNull::from(&mut cache_ptr),
                )
            };
            if status != kCVReturnSuccess || cache_ptr.is_null() {
                return Err(format!(
                    "CVMetalTextureCacheCreate failed (CVReturn {status})"
                ));
            }
            // SAFETY: the cache was created successfully and `cache_ptr` was checked non-null, so
            // it is an owned CoreVideo reference that `CFRetained` can take over.
            let texture_cache = unsafe { CFRetained::from_raw(NonNull::new_unchecked(cache_ptr)) };

            Ok(Self {
                device,
                queue,
                texture_cache,
                pipe_biplanar_420,
                pipe_biplanar_444,
                pipe_triplanar_444,
                pipe_triplanar_420,
                pipe_dual_nv12,
                pipe_bgra,
                pipe_biplanar_420_tex,
                pipe_biplanar_444_tex,
                pipe_triplanar_444_tex,
                pipe_triplanar_420_tex,
                pipe_dual_nv12_tex,
                pipe_bgra_tex,
                output_buf: None,
            })
        })
    }

    /// Converts a single `CVImageBuffer` (bi-planar 4:2:0 / 4:2:2 / 4:4:4, 8-bit or 10/16-bit,
    /// compressed or uncompressed, tri-planar, or 32BGRA/32RGBA) into tightly packed `RGBA8`.
    ///
    /// Returns a newly allocated buffer of `out_width * out_height * 4` bytes with opaque alpha.
    /// `clean_width`/`clean_height` clamp the output aperture, with `0` selecting the full
    /// buffer dimension.
    ///
    /// # Errors
    ///
    /// Returns an error for empty output dimensions, unsupported pixel formats or plane counts,
    /// invalid plane sizes, output-size overflow, or Metal binding and dispatch failures.
    #[allow(dead_code)]
    pub fn convert_single(
        &mut self,
        image: &CVImageBuffer,
        clean_width: u32,
        clean_height: u32,
        hint: ColorHint,
    ) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        self.convert_single_into(image, clean_width, clean_height, hint, &mut out)?;
        Ok(out)
    }

    /// Like [`Self::convert_single`], writing the tightly packed `RGBA8` pixels into `out`.
    ///
    /// `out` is cleared and resized to `out_width * out_height * 4` bytes. The plane count selects
    /// the path: `0` uses single-plane handling, `2` bi-planar kernels, `3` tri-planar kernels,
    /// and any other count is rejected.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::convert_single`], plus CPU copy errors from the
    /// single-plane fallback.
    #[allow(dead_code)]
    pub fn convert_single_into(
        &mut self,
        image: &CVImageBuffer,
        clean_width: u32,
        clean_height: u32,
        hint: ColorHint,
        out: &mut Vec<u8>,
    ) -> Result<(), String> {
        autoreleasepool(|_| {
            let pf = CVPixelBufferGetPixelFormatType(image);
            let plane_count = CVPixelBufferGetPlaneCount(image);
            let buf_w = CVPixelBufferGetWidth(image);
            let buf_h = CVPixelBufferGetHeight(image);

            let out_w = if clean_width > 0 {
                (clean_width as usize).min(buf_w)
            } else {
                buf_w
            };
            let out_h = if clean_height > 0 {
                (clean_height as usize).min(buf_h)
            } else {
                buf_h
            };
            if out_w == 0 || out_h == 0 {
                return Err(format!(
                    "empty frame dimensions: clean={clean_width}x{clean_height}, buffer={buf_w}x{buf_h}"
                ));
            }

            let byte_len = checked_rgba_bytes(out_w, out_h)?;

            match plane_count {
                0 => self.convert_single_plane(image, pf, buf_w, buf_h, out_w, out_h, byte_len, out),
                2 => {
                    let w0 = CVPixelBufferGetWidthOfPlane(image, 0);
                    let h0 = CVPixelBufferGetHeightOfPlane(image, 0);
                    let w1 = CVPixelBufferGetWidthOfPlane(image, 1);
                    let h1 = CVPixelBufferGetHeightOfPlane(image, 1);
                    if w0 == 0 || h0 == 0 || w1 == 0 || h1 == 0 {
                        return Err(format!(
                            "invalid bi-planar dimensions: plane0={w0}x{h0}, plane1={w1}x{h1}"
                        ));
                    }

                    let (fmt_y, fmt_uv) = biplanar_metal_formats(pf);
                    let is_444 = w1 >= w0 && h1 >= h0;
                    let color_mode = detect_color_mode(image, pf, hint);
                    let uniforms = ConvertUniforms {
                        out_width: out_w as u32,
                        out_height: out_h as u32,
                        luma_width: w0 as u32,
                        luma_height: h0 as u32,
                        color_mode,
                        is_10bit: u32::from(is_10bit_fourcc(pf)),
                        _pad0: 0,
                        _pad1: 0,
                    };

                    self.ensure_output_buffer(byte_len)?;
                    let res = {
                        let p0 = self.bind_plane(image, fmt_y, w0, h0, 0)?;
                        let p1 = self.bind_plane(image, fmt_uv, w1, h1, 1)?;
                        let pipeline = if is_444 {
                            &*self.pipe_biplanar_444
                        } else {
                            &*self.pipe_biplanar_420
                        };
                        self.run_compute(
                            pipeline,
                            &[&*p0.mtl_tex, &*p1.mtl_tex],
                            &uniforms,
                            out_w,
                            out_h,
                            byte_len,
                            out,
                        )
                    };
                    self.texture_cache.flush(0);
                    res
                }
                3 => {
                    let w0 = CVPixelBufferGetWidthOfPlane(image, 0);
                    let h0 = CVPixelBufferGetHeightOfPlane(image, 0);
                    let w1 = CVPixelBufferGetWidthOfPlane(image, 1);
                    let h1 = CVPixelBufferGetHeightOfPlane(image, 1);
                    let w2 = CVPixelBufferGetWidthOfPlane(image, 2);
                    let h2 = CVPixelBufferGetHeightOfPlane(image, 2);
                    if w0 == 0 || h0 == 0 || w1 == 0 || h1 == 0 || w2 == 0 || h2 == 0 {
                        return Err(format!(
                            "invalid tri-planar dimensions: p0={w0}x{h0}, p1={w1}x{h1}, p2={w2}x{h2}"
                        ));
                    }

                    let fmt = if is_16bit_fourcc(pf) {
                        MTLPixelFormat::R16Unorm
                    } else {
                        MTLPixelFormat::R8Unorm
                    };
                    let is_444 = w1 >= w0 && h1 >= h0 && w2 >= w0 && h2 >= h0;
                    let color_mode = detect_color_mode(image, pf, hint);
                    let uniforms = ConvertUniforms {
                        out_width: out_w as u32,
                        out_height: out_h as u32,
                        luma_width: w0 as u32,
                        luma_height: h0 as u32,
                        color_mode,
                        is_10bit: u32::from(is_10bit_fourcc(pf)),
                        _pad0: 0,
                        _pad1: 0,
                    };

                    self.ensure_output_buffer(byte_len)?;
                    let res = {
                        let p0 = self.bind_plane(image, fmt, w0, h0, 0)?;
                        let p1 = self.bind_plane(image, fmt, w1, h1, 1)?;
                        let p2 = self.bind_plane(image, fmt, w2, h2, 2)?;
                        let pipeline = if is_444 {
                            &*self.pipe_triplanar_444
                        } else {
                            &*self.pipe_triplanar_420
                        };
                        self.run_compute(
                            pipeline,
                            &[&*p0.mtl_tex, &*p1.mtl_tex, &*p2.mtl_tex],
                            &uniforms,
                            out_w,
                            out_h,
                            byte_len,
                            out,
                        )
                    };
                    self.texture_cache.flush(0);
                    res
                }
                _ => Err(format!(
                    "unsupported CVImageBuffer format '{}' (0x{pf:08x}) with {plane_count} planes",
                    fourcc_string(pf)
                )),
            }
        })
    }

    /// Reconstructs exact full-resolution 4:4:4 `RGBA8` from a Dual-NV12 `(primary, aux)`
    /// `CVImageBuffer` pair encoded in BT.709 Full-Range.
    ///
    /// Both buffers must be bi-planar. Output dimensions are the component-wise minimum of the two
    /// luma planes, clamped by `clean_width`/`clean_height` (`0` = no crop).
    ///
    /// # Errors
    ///
    /// Returns an error when either buffer has fewer than two planes, any plane has zero size,
    /// the output dimensions are empty, or Metal binding and dispatch fail.
    #[allow(dead_code)]
    pub fn convert_dual_nv12(
        &mut self,
        primary: &CVImageBuffer,
        aux: &CVImageBuffer,
        clean_width: u32,
        clean_height: u32,
    ) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        self.convert_dual_nv12_into(primary, aux, clean_width, clean_height, &mut out)?;
        Ok(out)
    }

    /// Like [`Self::convert_dual_nv12`], writing tightly packed `RGBA8` pixels into `out`.
    ///
    /// `out` is cleared and replaced with `out_width * out_height * 4` bytes copied from the
    /// shared Metal output buffer after the compute command buffer completes.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::convert_dual_nv12`].
    #[allow(dead_code)]
    pub fn convert_dual_nv12_into(
        &mut self,
        primary: &CVImageBuffer,
        aux: &CVImageBuffer,
        clean_width: u32,
        clean_height: u32,
        out: &mut Vec<u8>,
    ) -> Result<(), String> {
        autoreleasepool(|_| {
            let planes0 = CVPixelBufferGetPlaneCount(primary);
            let planes1 = CVPixelBufferGetPlaneCount(aux);
            if planes0 < 2 || planes1 < 2 {
                return Err(format!(
                    "Dual-NV12 requires two bi-planar CVImageBuffers (got {planes0} and {planes1} planes)"
                ));
            }

            let pf0 = CVPixelBufferGetPixelFormatType(primary);
            let pf1 = CVPixelBufferGetPixelFormatType(aux);
            let p0_w0 = CVPixelBufferGetWidthOfPlane(primary, 0);
            let p0_h0 = CVPixelBufferGetHeightOfPlane(primary, 0);
            let p0_w1 = CVPixelBufferGetWidthOfPlane(primary, 1);
            let p0_h1 = CVPixelBufferGetHeightOfPlane(primary, 1);
            let p1_w0 = CVPixelBufferGetWidthOfPlane(aux, 0);
            let p1_h0 = CVPixelBufferGetHeightOfPlane(aux, 0);
            let p1_w1 = CVPixelBufferGetWidthOfPlane(aux, 1);
            let p1_h1 = CVPixelBufferGetHeightOfPlane(aux, 1);

            let max_w = p0_w0.min(p1_w0);
            let max_h = p0_h0.min(p1_h0);
            let out_w = if clean_width > 0 {
                (clean_width as usize).min(max_w)
            } else {
                max_w
            };
            let out_h = if clean_height > 0 {
                (clean_height as usize).min(max_h)
            } else {
                max_h
            };
            if out_w == 0 || out_h == 0 || p0_w1 == 0 || p0_h1 == 0 || p1_w1 == 0 || p1_h1 == 0 {
                return Err(format!(
                    "invalid Dual-NV12 dimensions: clean={clean_width}x{clean_height}, \
                     primary={p0_w0}x{p0_h0}/{p0_w1}x{p0_h1}, aux={p1_w0}x{p1_h0}/{p1_w1}x{p1_h1}"
                ));
            }

            let byte_len = checked_rgba_bytes(out_w, out_h)?;
            let (fmt0_y, fmt0_uv) = biplanar_metal_formats(pf0);
            let (fmt1_y, fmt1_uv) = biplanar_metal_formats(pf1);

            let uniforms = ConvertUniforms {
                out_width: out_w as u32,
                out_height: out_h as u32,
                luma_width: max_w as u32,
                luma_height: max_h as u32,
                color_mode: COLOR_MODE_BT709_FULL,
                is_10bit: u32::from(is_10bit_fourcc(pf0)),
                _pad0: 0,
                _pad1: 0,
            };

            self.ensure_output_buffer(byte_len)?;
            let res = {
                let tex0_y = self.bind_plane(primary, fmt0_y, p0_w0, p0_h0, 0)?;
                let tex0_uv = self.bind_plane(primary, fmt0_uv, p0_w1, p0_h1, 1)?;
                let tex1_y = self.bind_plane(aux, fmt1_y, p1_w0, p1_h0, 0)?;
                let tex1_uv = self.bind_plane(aux, fmt1_uv, p1_w1, p1_h1, 1)?;
                self.run_compute(
                    &*self.pipe_dual_nv12,
                    &[
                        &*tex0_y.mtl_tex,
                        &*tex0_uv.mtl_tex,
                        &*tex1_y.mtl_tex,
                        &*tex1_uv.mtl_tex,
                    ],
                    &uniforms,
                    out_w,
                    out_h,
                    byte_len,
                    out,
                )
            };
            self.texture_cache.flush(0);
            res
        })
    }

    /// Handles zero-plane `CVImageBuffer`s: maps `32BGRA`/`32RGBA` (including lossless and
    /// lossy compressed BGRA variants) through the `bgra_to_rgba` kernel.
    ///
    /// If binding the Metal texture fails for an uncompressed `32BGRA`/`32RGBA` buffer, falls
    /// back to [`copy_cpu_rgba_or_bgra`]; compressed variants return the Metal error instead
    /// because their pixels are not CPU-readable.
    ///
    /// # Errors
    ///
    /// Returns an error for unsupported single-plane pixel formats or when both the Metal and CPU
    /// paths fail.
    #[allow(clippy::too_many_arguments)]
    fn convert_single_plane(
        &mut self,
        image: &CVImageBuffer,
        pf: u32,
        buf_w: usize,
        buf_h: usize,
        out_w: usize,
        out_h: usize,
        byte_len: usize,
        out: &mut Vec<u8>,
    ) -> Result<(), String> {
        let (mtl_fmt, cpu_fallback_swap) = match pf {
            kCVPixelFormatType_32BGRA => (MTLPixelFormat::BGRA8Unorm, Some(true)),
            kCVPixelFormatType_Lossless_32BGRA | kCVPixelFormatType_Lossy_32BGRA => {
                (MTLPixelFormat::BGRA8Unorm, None)
            }
            kCVPixelFormatType_32RGBA => (MTLPixelFormat::RGBA8Unorm, Some(false)),
            _ => {
                return Err(format!(
                    "unsupported single-plane CVImageBuffer format '{}' (0x{pf:08x})",
                    fourcc_string(pf)
                ));
            }
        };

        self.ensure_output_buffer(byte_len)?;
        match self.bind_plane(image, mtl_fmt, buf_w, buf_h, 0) {
            Ok(plane) => {
                let uniforms = ConvertUniforms {
                    out_width: out_w as u32,
                    out_height: out_h as u32,
                    luma_width: buf_w as u32,
                    luma_height: buf_h as u32,
                    color_mode: COLOR_MODE_BT709_FULL,
                    is_10bit: 0,
                    _pad0: 0,
                    _pad1: 0,
                };
                let res = self.run_compute(
                    &*self.pipe_bgra,
                    &[&*plane.mtl_tex],
                    &uniforms,
                    out_w,
                    out_h,
                    byte_len,
                    out,
                );
                drop(plane);
                self.texture_cache.flush(0);
                res
            }
            Err(metal_err) => {
                if let Some(swap_rb) = cpu_fallback_swap {
                    copy_cpu_rgba_or_bgra(image, out_w, out_h, swap_rb, out)
                } else {
                    Err(metal_err)
                }
            }
        }
    }

    /// Grows the reusable shared output buffer so it can hold at least `byte_len` bytes.
    ///
    /// The buffer is reallocated only when it is missing or smaller than requested. Because it is
    /// `StorageModeShared`, the compute paths copy results directly from its contents after the
    /// command buffer completes.
    ///
    /// # Errors
    ///
    /// Returns an error when `MTLDevice::newBufferWithLength_options` returns nil.
    fn ensure_output_buffer(&mut self, byte_len: usize) -> Result<(), String> {
        let needs_alloc = match &self.output_buf {
            Some(buf) => buf.length() < byte_len,
            None => true,
        };
        if needs_alloc {
            let alloc_len = byte_len.max(4);
            let buf = self
                .device
                .newBufferWithLength_options(alloc_len, MTLResourceOptions::StorageModeShared)
                .ok_or_else(|| format!("MTLDevice::newBufferWithLength({alloc_len}) failed"))?;
            self.output_buf = Some(buf);
        }
        Ok(())
    }

    /// Wraps `plane_index` of `image` as a Metal texture with `pixel_format` and dimensions
    /// `width x height` through this converter's `CVMetalTextureCache`.
    ///
    /// The returned [`BoundPlane`] keeps the `CVMetalTexture` alive so the underlying IOSurface
    /// plane remains valid while the compute encoder reads it.
    ///
    /// # Errors
    ///
    /// Returns an error when texture cache creation fails or the resulting `CVMetalTexture` does
    /// not expose an `MTLTexture`.
    fn bind_plane(
        &self,
        image: &CVImageBuffer,
        pixel_format: MTLPixelFormat,
        width: usize,
        height: usize,
        plane_index: usize,
    ) -> Result<BoundPlane, String> {
        let mut cv_tex_ptr: *mut CVMetalTexture = ptr::null_mut();
        // SAFETY: `image` and `self.texture_cache` are live CoreVideo objects and `cv_tex_ptr` is
        // a valid out pointer that is checked for null before adoption below.
        let status = unsafe {
            CVMetalTextureCache::create_texture_from_image(
                None,
                &self.texture_cache,
                image,
                None,
                pixel_format,
                width,
                height,
                plane_index,
                NonNull::from(&mut cv_tex_ptr),
            )
        };
        if status != kCVReturnSuccess || cv_tex_ptr.is_null() {
            return Err(format!(
                "CVMetalTextureCacheCreateTextureFromImage failed for plane {plane_index} \
                 ({width}x{height}, fmt={pixel_format:?}): CVReturn {status}"
            ));
        }
        // SAFETY: the texture was created successfully and `cv_tex_ptr` was checked non-null, so
        // it is an owned CoreVideo reference that `CFRetained` can take over.
        let cv_tex = unsafe { CFRetained::from_raw(NonNull::new_unchecked(cv_tex_ptr)) };
        let mtl_tex = CVMetalTextureGetTexture(&cv_tex).ok_or_else(|| {
            format!("CVMetalTextureGetTexture returned nil for plane {plane_index}")
        })?;
        Ok(BoundPlane {
            _cv_tex: cv_tex,
            mtl_tex,
        })
    }

    /// Encodes `pipeline` over `textures` with `uniforms`, waits for GPU completion, and copies
    /// `byte_len` output bytes from the shared buffer into `out`.
    ///
    /// Dispatches 16x16 thread groups covering `out_w x out_h` and leaves `out` untouched if the
    /// command buffer reports `MTLCommandBufferStatus::Error`.
    ///
    /// # Errors
    ///
    /// Returns an error when the output buffer is missing, the command buffer or compute encoder
    /// cannot be created, or the GPU command buffer fails.
    #[allow(clippy::too_many_arguments)]
    fn run_compute(
        &self,
        pipeline: &ProtocolObject<dyn MTLComputePipelineState>,
        textures: &[&ProtocolObject<dyn MTLTexture>],
        uniforms: &ConvertUniforms,
        out_w: usize,
        out_h: usize,
        byte_len: usize,
        out: &mut Vec<u8>,
    ) -> Result<(), String> {
        let out_buf = self
            .output_buf
            .as_ref()
            .ok_or_else(|| "Metal output buffer not allocated".to_string())?;
        let cmd_buf = self
            .queue
            .commandBuffer()
            .ok_or_else(|| "MTLCommandQueue::commandBuffer returned nil".to_string())?;
        let encoder = cmd_buf
            .computeCommandEncoder()
            .ok_or_else(|| "MTLCommandBuffer::computeCommandEncoder returned nil".to_string())?;

        encoder.setComputePipelineState(pipeline);
        for (idx, tex) in textures.iter().enumerate() {
            // SAFETY: `tex` is a live Metal texture and `idx` is the shader's texture binding index
            // for this slot.
            unsafe {
                encoder.setTexture_atIndex(Some(*tex), idx);
            }
        }
        // SAFETY: `out_buf` is a live Metal buffer, and `setBytes` copies `ConvertUniforms`
        // inline into the command buffer so the stack value need not outlive encoding.
        unsafe {
            encoder.setBuffer_offset_atIndex(Some(&**out_buf), 0, 0);
            encoder.setBytes_length_atIndex(
                NonNull::from(uniforms).cast::<c_void>(),
                mem::size_of::<ConvertUniforms>(),
                1,
            );
        }

        const TG_W: usize = 16;
        const TG_H: usize = 16;
        let threadgroups = MTLSize {
            width: out_w.div_ceil(TG_W),
            height: out_h.div_ceil(TG_H),
            depth: 1,
        };
        let threads_per_group = MTLSize {
            width: TG_W,
            height: TG_H,
            depth: 1,
        };
        encoder.dispatchThreadgroups_threadsPerThreadgroup(threadgroups, threads_per_group);
        encoder.endEncoding();

        cmd_buf.commit();
        cmd_buf.waitUntilCompleted();

        if cmd_buf.status() == MTLCommandBufferStatus::Error {
            let msg = cmd_buf
                .error()
                .map(|e| e.to_string())
                .unwrap_or_else(|| "unknown Metal command buffer error".to_string());
            return Err(format!("Metal compute dispatch failed: {msg}"));
        }

        out.clear();
        out.reserve(byte_len);
        // SAFETY: the command buffer completed successfully and `out_buf` is at least `byte_len`
        // bytes long (guaranteed by `ensure_output_buffer`); `out` has capacity for `byte_len`
        // bytes and the source region is fully initialized by the compute shader.
        unsafe {
            ptr::copy_nonoverlapping(
                out_buf.contents().as_ptr().cast::<u8>().cast_const(),
                out.as_mut_ptr(),
                byte_len,
            );
            out.set_len(byte_len);
        }
        Ok(())
    }

    /// Zero-intermediate-copy Metal CSC directly into a 4-byte-aligned `Vec<egui::Color32>`.
    ///
    /// Delegates to [`Self::convert_single_into_color32`], handling 0-plane, 2-plane and 3-plane
    /// buffers in a single GPU-to-CPU copy.
    ///
    /// # Errors
    ///
    /// Returns an error when conversion fails.
    #[allow(dead_code)]
    pub fn convert_single_color32(
        &mut self,
        image: &CVImageBuffer,
        clean_width: u32,
        clean_height: u32,
        hint: ColorHint,
    ) -> Result<Vec<egui::Color32>, String> {
        let mut out = Vec::new();
        self.convert_single_into_color32(image, clean_width, clean_height, hint, &mut out)?;
        Ok(out)
    }

    /// Zero-intermediate-copy Metal CSC writing directly into a caller-owned `Vec<egui::Color32>`.
    ///
    /// Supports single-plane (0 planes), bi-planar (2 planes) and tri-planar (3 planes, e.g.
    /// HEVC 4:4:4 RExt) buffers directly via a single copy from the shared Metal output buffer,
    /// eliminating intermediate `Vec<u8>` allocations and second copies.
    ///
    /// # Errors
    ///
    /// Returns an error for empty dimensions, unsupported formats/plane counts, overflow, or
    /// Metal dispatch failures.
    pub fn convert_single_into_color32(
        &mut self,
        image: &CVImageBuffer,
        clean_width: u32,
        clean_height: u32,
        hint: ColorHint,
        out: &mut Vec<egui::Color32>,
    ) -> Result<(), String> {
        self.convert_single_inner(image, clean_width, clean_height, hint, Color32Out::Vec(out))
    }

    /// Zero-intermediate-copy Metal CSC writing directly into an existing `ColorImage` slice
    /// (`image.pixels_mut()`), keeping resident 4K pages hot with zero allocations.
    pub fn convert_single_into_color32_slice(
        &mut self,
        image: &CVImageBuffer,
        clean_width: u32,
        clean_height: u32,
        hint: ColorHint,
        out: &mut [egui::Color32],
    ) -> Result<(), String> {
        self.convert_single_inner(image, clean_width, clean_height, hint, Color32Out::Slice(out))
    }

    fn convert_single_inner(
        &mut self,
        image: &CVImageBuffer,
        clean_width: u32,
        clean_height: u32,
        hint: ColorHint,
        mut out: Color32Out<'_>,
    ) -> Result<(), String> {
        autoreleasepool(|_| {
            let pf = CVPixelBufferGetPixelFormatType(image);
            let plane_count = CVPixelBufferGetPlaneCount(image);
            let buf_w = CVPixelBufferGetWidth(image);
            let buf_h = CVPixelBufferGetHeight(image);
            let out_w = if clean_width > 0 {
                (clean_width as usize).min(buf_w)
            } else {
                buf_w
            };
            let out_h = if clean_height > 0 {
                (clean_height as usize).min(buf_h)
            } else {
                buf_h
            };
            if out_w == 0 || out_h == 0 {
                return Err(format!(
                    "empty frame dimensions: clean={clean_width}x{clean_height}, buffer={buf_w}x{buf_h}"
                ));
            }
            let pixel_count = out_w.checked_mul(out_h).ok_or("pixel count overflow")?;
            let byte_len = checked_rgba_bytes(out_w, out_h)?;

            match plane_count {
                0 => {
                    let (mtl_fmt, cpu_fallback_swap) = match pf {
                        kCVPixelFormatType_32BGRA => (MTLPixelFormat::BGRA8Unorm, Some(true)),
                        kCVPixelFormatType_Lossless_32BGRA | kCVPixelFormatType_Lossy_32BGRA => {
                            (MTLPixelFormat::BGRA8Unorm, None)
                        }
                        kCVPixelFormatType_32RGBA => (MTLPixelFormat::RGBA8Unorm, Some(false)),
                        _ => {
                            return Err(format!(
                                "unsupported single-plane CVImageBuffer format '{}' (0x{pf:08x})",
                                fourcc_string(pf)
                            ));
                        }
                    };
                    self.ensure_output_buffer(byte_len)?;
                    match self.bind_plane(image, mtl_fmt, buf_w, buf_h, 0) {
                        Ok(plane) => {
                            let uniforms = ConvertUniforms {
                                out_width: out_w as u32,
                                out_height: out_h as u32,
                                luma_width: buf_w as u32,
                                luma_height: buf_h as u32,
                                color_mode: COLOR_MODE_BT709_FULL,
                                is_10bit: 0,
                                _pad0: 0,
                                _pad1: 0,
                            };
                            let res = self.run_compute_into_color32(
                                &*self.pipe_bgra,
                                &[&*plane.mtl_tex],
                                &uniforms,
                                out_w,
                                out_h,
                                pixel_count,
                                &mut out,
                            );
                            drop(plane);
                            self.texture_cache.flush(0);
                            res
                        }
                        Err(metal_err) => {
                            if let Some(swap_rb) = cpu_fallback_swap {
                                let mut fallback = Vec::new();
                                copy_cpu_rgba_or_bgra(image, out_w, out_h, swap_rb, &mut fallback)?;
                                out.copy_from_bytes(&fallback)
                            } else {
                                Err(metal_err)
                            }
                        }
                    }
                }
                2 => {
                    let w0 = CVPixelBufferGetWidthOfPlane(image, 0);
                    let h0 = CVPixelBufferGetHeightOfPlane(image, 0);
                    let w1 = CVPixelBufferGetWidthOfPlane(image, 1);
                    let h1 = CVPixelBufferGetHeightOfPlane(image, 1);
                    if w0 == 0 || h0 == 0 || w1 == 0 || h1 == 0 {
                        return Err(format!(
                            "invalid bi-planar dimensions: plane0={w0}x{h0}, plane1={w1}x{h1}"
                        ));
                    }
                    let (fmt_y, fmt_uv) = biplanar_metal_formats(pf);
                    let is_444 = w1 >= w0 && h1 >= h0;
                    let color_mode = detect_color_mode(image, pf, hint);
                    let uniforms = ConvertUniforms {
                        out_width: out_w as u32,
                        out_height: out_h as u32,
                        luma_width: w0 as u32,
                        luma_height: h0 as u32,
                        color_mode,
                        is_10bit: u32::from(is_10bit_fourcc(pf)),
                        _pad0: 0,
                        _pad1: 0,
                    };
                    self.ensure_output_buffer(byte_len)?;
                    let res = {
                        let p0 = self.bind_plane(image, fmt_y, w0, h0, 0)?;
                        let p1 = self.bind_plane(image, fmt_uv, w1, h1, 1)?;
                        let pipeline = if is_444 {
                            &*self.pipe_biplanar_444
                        } else {
                            &*self.pipe_biplanar_420
                        };
                        self.run_compute_into_color32(
                            pipeline,
                            &[&*p0.mtl_tex, &*p1.mtl_tex],
                            &uniforms,
                            out_w,
                            out_h,
                            pixel_count,
                            &mut out,
                        )
                    };
                    self.texture_cache.flush(0);
                    res
                }
                3 => {
                    let w0 = CVPixelBufferGetWidthOfPlane(image, 0);
                    let h0 = CVPixelBufferGetHeightOfPlane(image, 0);
                    let w1 = CVPixelBufferGetWidthOfPlane(image, 1);
                    let h1 = CVPixelBufferGetHeightOfPlane(image, 1);
                    let w2 = CVPixelBufferGetWidthOfPlane(image, 2);
                    let h2 = CVPixelBufferGetHeightOfPlane(image, 2);
                    if w0 == 0 || h0 == 0 || w1 == 0 || h1 == 0 || w2 == 0 || h2 == 0 {
                        return Err(format!(
                            "invalid tri-planar dimensions: p0={w0}x{h0}, p1={w1}x{h1}, p2={w2}x{h2}"
                        ));
                    }
                    let fmt = if is_16bit_fourcc(pf) {
                        MTLPixelFormat::R16Unorm
                    } else {
                        MTLPixelFormat::R8Unorm
                    };
                    let is_444 = w1 >= w0 && h1 >= h0 && w2 >= w0 && h2 >= h0;
                    let color_mode = detect_color_mode(image, pf, hint);
                    let uniforms = ConvertUniforms {
                        out_width: out_w as u32,
                        out_height: out_h as u32,
                        luma_width: w0 as u32,
                        luma_height: h0 as u32,
                        color_mode,
                        is_10bit: u32::from(is_10bit_fourcc(pf)),
                        _pad0: 0,
                        _pad1: 0,
                    };
                    self.ensure_output_buffer(byte_len)?;
                    let res = {
                        let p0 = self.bind_plane(image, fmt, w0, h0, 0)?;
                        let p1 = self.bind_plane(image, fmt, w1, h1, 1)?;
                        let p2 = self.bind_plane(image, fmt, w2, h2, 2)?;
                        let pipeline = if is_444 {
                            &*self.pipe_triplanar_444
                        } else {
                            &*self.pipe_triplanar_420
                        };
                        self.run_compute_into_color32(
                            pipeline,
                            &[&*p0.mtl_tex, &*p1.mtl_tex, &*p2.mtl_tex],
                            &uniforms,
                            out_w,
                            out_h,
                            pixel_count,
                            &mut out,
                        )
                    };
                    self.texture_cache.flush(0);
                    res
                }
                _ => Err(format!(
                    "unsupported CVImageBuffer format '{}' (0x{pf:08x}) with {plane_count} planes",
                    fourcc_string(pf)
                )),
            }
        })
    }

    /// Zero-intermediate-copy Metal Dual-NV12 4:4:4 reconstruction directly into `Vec<egui::Color32>`.
    ///
    /// Delegates to [`Self::convert_dual_nv12_into_color32`].
    ///
    /// # Errors
    ///
    /// Returns an error when either buffer has fewer than two planes, plane dimensions are
    /// invalid, the pixel count overflows, or Metal binding and dispatch fail.
    #[allow(dead_code)]
    pub fn convert_dual_nv12_color32(
        &mut self,
        primary: &CVImageBuffer,
        aux: &CVImageBuffer,
        clean_width: u32,
        clean_height: u32,
    ) -> Result<Vec<egui::Color32>, String> {
        let mut out = Vec::new();
        self.convert_dual_nv12_into_color32(primary, aux, clean_width, clean_height, &mut out)?;
        Ok(out)
    }

    /// Zero-intermediate-copy Metal Dual-NV12 4:4:4 reconstruction writing directly into a
    /// caller-owned `Vec<egui::Color32>`.
    pub fn convert_dual_nv12_into_color32(
        &mut self,
        primary: &CVImageBuffer,
        aux: &CVImageBuffer,
        clean_width: u32,
        clean_height: u32,
        out: &mut Vec<egui::Color32>,
    ) -> Result<(), String> {
        self.convert_dual_nv12_inner(primary, aux, clean_width, clean_height, Color32Out::Vec(out))
    }

    /// Zero-intermediate-copy Metal Dual-NV12 4:4:4 reconstruction writing directly into an
    /// existing `ColorImage` slice (`image.pixels_mut()`), keeping resident 4K pages hot.
    pub fn convert_dual_nv12_into_color32_slice(
        &mut self,
        primary: &CVImageBuffer,
        aux: &CVImageBuffer,
        clean_width: u32,
        clean_height: u32,
        out: &mut [egui::Color32],
    ) -> Result<(), String> {
        self.convert_dual_nv12_inner(
            primary,
            aux,
            clean_width,
            clean_height,
            Color32Out::Slice(out),
        )
    }

    fn convert_dual_nv12_inner(
        &mut self,
        primary: &CVImageBuffer,
        aux: &CVImageBuffer,
        clean_width: u32,
        clean_height: u32,
        mut out: Color32Out<'_>,
    ) -> Result<(), String> {
        autoreleasepool(|_| {
            let planes0 = CVPixelBufferGetPlaneCount(primary);
            let planes1 = CVPixelBufferGetPlaneCount(aux);
            if planes0 < 2 || planes1 < 2 {
                return Err(format!(
                    "Dual-NV12 requires two bi-planar CVImageBuffers (got {planes0} and {planes1} planes)"
                ));
            }
            let pf0 = CVPixelBufferGetPixelFormatType(primary);
            let pf1 = CVPixelBufferGetPixelFormatType(aux);
            let p0_w0 = CVPixelBufferGetWidthOfPlane(primary, 0);
            let p0_h0 = CVPixelBufferGetHeightOfPlane(primary, 0);
            let p0_w1 = CVPixelBufferGetWidthOfPlane(primary, 1);
            let p0_h1 = CVPixelBufferGetHeightOfPlane(primary, 1);
            let p1_w0 = CVPixelBufferGetWidthOfPlane(aux, 0);
            let p1_h0 = CVPixelBufferGetHeightOfPlane(aux, 0);
            let p1_w1 = CVPixelBufferGetWidthOfPlane(aux, 1);
            let p1_h1 = CVPixelBufferGetHeightOfPlane(aux, 1);

            let max_w = p0_w0.min(p1_w0);
            let max_h = p0_h0.min(p1_h0);
            let out_w = if clean_width > 0 {
                (clean_width as usize).min(max_w)
            } else {
                max_w
            };
            let out_h = if clean_height > 0 {
                (clean_height as usize).min(max_h)
            } else {
                max_h
            };
            if out_w == 0 || out_h == 0 || p0_w1 == 0 || p0_h1 == 0 || p1_w1 == 0 || p1_h1 == 0 {
                return Err("invalid Dual-NV12 dimensions".into());
            }
            let pixel_count = out_w.checked_mul(out_h).ok_or("pixel count overflow")?;
            let byte_len = checked_rgba_bytes(out_w, out_h)?;
            let (fmt0_y, fmt0_uv) = biplanar_metal_formats(pf0);
            let (fmt1_y, fmt1_uv) = biplanar_metal_formats(pf1);
            let uniforms = ConvertUniforms {
                out_width: out_w as u32,
                out_height: out_h as u32,
                luma_width: max_w as u32,
                luma_height: max_h as u32,
                color_mode: COLOR_MODE_BT709_FULL,
                is_10bit: u32::from(is_10bit_fourcc(pf0)),
                _pad0: 0,
                _pad1: 0,
            };
            self.ensure_output_buffer(byte_len)?;
            let res = {
                let tex0_y = self.bind_plane(primary, fmt0_y, p0_w0, p0_h0, 0)?;
                let tex0_uv = self.bind_plane(primary, fmt0_uv, p0_w1, p0_h1, 1)?;
                let tex1_y = self.bind_plane(aux, fmt1_y, p1_w0, p1_h0, 0)?;
                let tex1_uv = self.bind_plane(aux, fmt1_uv, p1_w1, p1_h1, 1)?;
                self.run_compute_into_color32(
                    &*self.pipe_dual_nv12,
                    &[
                        &*tex0_y.mtl_tex,
                        &*tex0_uv.mtl_tex,
                        &*tex1_y.mtl_tex,
                        &*tex1_uv.mtl_tex,
                    ],
                    &uniforms,
                    out_w,
                    out_h,
                    pixel_count,
                    &mut out,
                )
            };
            self.texture_cache.flush(0);
            res
        })
    }

    /// Encodes `pipeline` over `textures` with `uniforms`, waits for GPU completion, and copies
    /// `pixel_count` pixels from the shared output buffer straight into `out`.
    ///
    /// Uses 16x16 thread groups; `pixel_count * 4` bytes must fit in the output buffer allocated
    /// by `ensure_output_buffer`.
    ///
    /// # Errors
    ///
    /// Returns an error when the output buffer is missing, the command buffer or compute encoder
    /// cannot be created, or the GPU command buffer fails.
    #[allow(clippy::too_many_arguments)]
    fn run_compute_into_color32(
        &self,
        pipeline: &ProtocolObject<dyn MTLComputePipelineState>,
        textures: &[&ProtocolObject<dyn MTLTexture>],
        uniforms: &ConvertUniforms,
        out_w: usize,
        out_h: usize,
        pixel_count: usize,
        out: &mut Color32Out<'_>,
    ) -> Result<(), String> {
        let out_buf = self
            .output_buf
            .as_ref()
            .ok_or_else(|| "Metal output buffer not allocated".to_string())?;
        let cmd_buf = self
            .queue
            .commandBuffer()
            .ok_or_else(|| "MTLCommandQueue::commandBuffer returned nil".to_string())?;
        let encoder = cmd_buf
            .computeCommandEncoder()
            .ok_or_else(|| "MTLCommandBuffer::computeCommandEncoder returned nil".to_string())?;

        encoder.setComputePipelineState(pipeline);
        for (idx, tex) in textures.iter().enumerate() {
            // SAFETY: `tex` is a live Metal texture and `idx` is the shader's texture binding index
            // for this slot.
            unsafe {
                encoder.setTexture_atIndex(Some(*tex), idx);
            }
        }
        // SAFETY: `out_buf` is a live Metal buffer, and `setBytes` copies `ConvertUniforms`
        // inline into the command buffer so the stack value need not outlive encoding.
        unsafe {
            encoder.setBuffer_offset_atIndex(Some(&**out_buf), 0, 0);
            encoder.setBytes_length_atIndex(
                NonNull::from(uniforms).cast::<c_void>(),
                mem::size_of::<ConvertUniforms>(),
                1,
            );
        }

        const TG_W: usize = 16;
        const TG_H: usize = 16;
        let threadgroups = MTLSize {
            width: out_w.div_ceil(TG_W),
            height: out_h.div_ceil(TG_H),
            depth: 1,
        };
        let threads_per_group = MTLSize {
            width: TG_W,
            height: TG_H,
            depth: 1,
        };
        encoder.dispatchThreadgroups_threadsPerThreadgroup(threadgroups, threads_per_group);
        encoder.endEncoding();

        cmd_buf.commit();
        cmd_buf.waitUntilCompleted();

        if cmd_buf.status() == MTLCommandBufferStatus::Error {
            let msg = cmd_buf
                .error()
                .map(|e| e.to_string())
                .unwrap_or_else(|| "unknown Metal command buffer error".to_string());
            return Err(format!("Metal compute dispatch failed: {msg}"));
        }

        // SAFETY: the command buffer completed successfully and the output buffer holds at least
        // `pixel_count * 4` initialized bytes.
        let src_ptr = out_buf.contents().as_ptr().cast::<u8>().cast_const();
        out.copy_from_raw(src_ptr, pixel_count)
    }

    /// Allocates an IOSurface-backed `32BGRA` `CVImageBuffer` paired with a `BGRA8Unorm`
    /// `MTLTexture` suitable for direct Metal compute writes and OpenGL rectangle-texture sampling.
    pub fn allocate_iosurface_frame(
        &self,
        width: u32,
        height: u32,
    ) -> Result<MacIoSurfaceFrame, String> {
        if width == 0 || height == 0 {
            return Err(format!("invalid IOSurface frame size {width}x{height}"));
        }
        autoreleasepool(|_| {
            let empty_iosurface: CFRetained<CFDictionary<CFType, CFType>> = CFDictionary::empty();
            // SAFETY: CoreVideo dictionary keys are static `CFString` constants valid forever.
            let (k_iosurface, k_metal, k_gl, k_gl_tex): (&CFType, &CFType, &CFType, &CFType) =
                unsafe {
                    (
                        kCVPixelBufferIOSurfacePropertiesKey,
                        kCVPixelBufferMetalCompatibilityKey,
                        kCVPixelBufferOpenGLCompatibilityKey,
                        kCVPixelBufferIOSurfaceOpenGLTextureCompatibilityKey,
                    )
                };
            let v_iosurface: &CFType = &*empty_iosurface;
            let v_true: &CFType = CFBoolean::new(true);
            let attrs: CFRetained<CFDictionary<CFType, CFType>> = CFDictionary::from_slices(
                &[k_iosurface, k_metal, k_gl, k_gl_tex],
                &[v_iosurface, v_true, v_true, v_true],
            );

            let mut pb_ptr: *mut CVPixelBuffer = ptr::null_mut();
            // SAFETY: `attrs` is live and `pb_ptr` is a valid out pointer checked below.
            let status = unsafe {
                CVPixelBufferCreate(
                    None,
                    width as usize,
                    height as usize,
                    kCVPixelFormatType_32BGRA,
                    Some(attrs.as_ref()),
                    NonNull::from(&mut pb_ptr),
                )
            };
            if status != kCVReturnSuccess || pb_ptr.is_null() {
                return Err(format!(
                    "CVPixelBufferCreate({width}x{height}, 32BGRA) failed (CVReturn {status})"
                ));
            }
            // SAFETY: `CVPixelBufferCreate` returned an owned non-null `CVPixelBuffer`.
            let pixel_buffer: CFRetained<CVImageBuffer> =
                unsafe { CFRetained::from_raw(NonNull::new_unchecked(pb_ptr)) };
            let iosurface_ptr = unsafe {
                cv_pixel_buffer_get_iosurface_raw(CFRetained::as_ptr(&pixel_buffer).as_ptr().cast())
            };
            if iosurface_ptr.is_null() {
                return Err("CVPixelBufferGetIOSurface returned null".into());
            }
            let surface_id = unsafe { IOSurfaceGetID(iosurface_ptr) };

            // SAFETY: valid Metal pixel format and non-zero dimensions.
            let desc = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    MTLPixelFormat::BGRA8Unorm,
                    width as usize,
                    height as usize,
                    false,
                )
            };
            desc.setUsage(MTLTextureUsage::ShaderWrite | MTLTextureUsage::ShaderRead);
            desc.setStorageMode(MTLStorageMode::Shared);

            // SAFETY: `self.device` is live, `desc` matches the `32BGRA` IOSurface dimensions and
            // format, `iosurface_ptr` is retained by `pixel_buffer`, and `newTextureWithDescriptor`
            // returns a +1 retained `MTLTexture`. `OpaqueIoSurface` carries the exact Objective-C
            // type encoding `^{__IOSurface=}` checked by `objc2` debug assertions.
            #[repr(C)]
            struct OpaqueIoSurface {
                _priv: [u8; 0],
            }
            unsafe impl objc2::encode::RefEncode for OpaqueIoSurface {
                const ENCODING_REF: objc2::encode::Encoding =
                    objc2::encode::Encoding::Pointer(&objc2::encode::Encoding::Struct(
                        "__IOSurface",
                        &[],
                    ));
            }
            let io_surface_typed = iosurface_ptr.cast::<OpaqueIoSurface>();
            let mtl_texture: Option<Retained<ProtocolObject<dyn MTLTexture>>> = unsafe {
                msg_send![
                    &*self.device,
                    newTextureWithDescriptor: &*desc,
                    iosurface: io_surface_typed,
                    plane: 0usize
                ]
            };
            let mtl_texture = mtl_texture
                .ok_or_else(|| "MTLDevice::newTextureWithDescriptor:iosurface: returned nil")?;

            Ok(MacIoSurfaceFrame {
                pixel_buffer,
                mtl_texture,
                iosurface_ptr,
                surface_id,
                width,
                height,
                write_seq: AtomicU64::new(0),
            })
        })
    }

    /// Converts a single `CVImageBuffer` straight into an IOSurface-backed `BGRA8Unorm` texture
    /// with zero CPU pixel copy.
    pub fn convert_single_to_iosurface(
        &mut self,
        image: &CVImageBuffer,
        clean_width: u32,
        clean_height: u32,
        hint: ColorHint,
        target: &MacIoSurfaceFrame,
    ) -> Result<(), String> {
        autoreleasepool(|_| {
            let pf = CVPixelBufferGetPixelFormatType(image);
            let plane_count = CVPixelBufferGetPlaneCount(image);
            let buf_w = CVPixelBufferGetWidth(image);
            let buf_h = CVPixelBufferGetHeight(image);
            let out_w = if clean_width > 0 {
                (clean_width as usize).min(buf_w)
            } else {
                buf_w
            };
            let out_h = if clean_height > 0 {
                (clean_height as usize).min(buf_h)
            } else {
                buf_h
            };
            if out_w == 0 || out_h == 0 {
                return Err(format!(
                    "empty frame dimensions: clean={clean_width}x{clean_height}, buffer={buf_w}x{buf_h}"
                ));
            }
            if out_w != target.width as usize || out_h != target.height as usize {
                return Err(format!(
                    "IOSurface target size mismatch: frame={out_w}x{out_h}, target={}x{}",
                    target.width, target.height
                ));
            }

            let res = match plane_count {
                0 => {
                    let mtl_fmt = match pf {
                        kCVPixelFormatType_32BGRA
                        | kCVPixelFormatType_Lossless_32BGRA
                        | kCVPixelFormatType_Lossy_32BGRA => MTLPixelFormat::BGRA8Unorm,
                        kCVPixelFormatType_32RGBA => MTLPixelFormat::RGBA8Unorm,
                        _ => {
                            return Err(format!(
                                "unsupported single-plane CVImageBuffer format '{}' (0x{pf:08x})",
                                fourcc_string(pf)
                            ));
                        }
                    };
                    let plane = self.bind_plane(image, mtl_fmt, buf_w, buf_h, 0)?;
                    let uniforms = ConvertUniforms {
                        out_width: out_w as u32,
                        out_height: out_h as u32,
                        luma_width: buf_w as u32,
                        luma_height: buf_h as u32,
                        color_mode: COLOR_MODE_BT709_FULL,
                        is_10bit: 0,
                        _pad0: 0,
                        _pad1: 0,
                    };
                    let r = self.run_compute_to_texture(
                        &*self.pipe_bgra_tex,
                        &[&*plane.mtl_tex],
                        &*target.mtl_texture,
                        &uniforms,
                        out_w,
                        out_h,
                    );
                    drop(plane);
                    r
                }
                2 => {
                    let w0 = CVPixelBufferGetWidthOfPlane(image, 0);
                    let h0 = CVPixelBufferGetHeightOfPlane(image, 0);
                    let w1 = CVPixelBufferGetWidthOfPlane(image, 1);
                    let h1 = CVPixelBufferGetHeightOfPlane(image, 1);
                    if w0 == 0 || h0 == 0 || w1 == 0 || h1 == 0 {
                        return Err(format!(
                            "invalid bi-planar dimensions: plane0={w0}x{h0}, plane1={w1}x{h1}"
                        ));
                    }
                    let (fmt_y, fmt_uv) = biplanar_metal_formats(pf);
                    let is_444 = w1 >= w0 && h1 >= h0;
                    let color_mode = detect_color_mode(image, pf, hint);
                    let uniforms = ConvertUniforms {
                        out_width: out_w as u32,
                        out_height: out_h as u32,
                        luma_width: w0 as u32,
                        luma_height: h0 as u32,
                        color_mode,
                        is_10bit: u32::from(is_10bit_fourcc(pf)),
                        _pad0: 0,
                        _pad1: 0,
                    };
                    let p0 = self.bind_plane(image, fmt_y, w0, h0, 0)?;
                    let p1 = self.bind_plane(image, fmt_uv, w1, h1, 1)?;
                    let pipeline = if is_444 {
                        &*self.pipe_biplanar_444_tex
                    } else {
                        &*self.pipe_biplanar_420_tex
                    };
                    self.run_compute_to_texture(
                        pipeline,
                        &[&*p0.mtl_tex, &*p1.mtl_tex],
                        &*target.mtl_texture,
                        &uniforms,
                        out_w,
                        out_h,
                    )
                }
                3 => {
                    let w0 = CVPixelBufferGetWidthOfPlane(image, 0);
                    let h0 = CVPixelBufferGetHeightOfPlane(image, 0);
                    let w1 = CVPixelBufferGetWidthOfPlane(image, 1);
                    let h1 = CVPixelBufferGetHeightOfPlane(image, 1);
                    let w2 = CVPixelBufferGetWidthOfPlane(image, 2);
                    let h2 = CVPixelBufferGetHeightOfPlane(image, 2);
                    if w0 == 0 || h0 == 0 || w1 == 0 || h1 == 0 || w2 == 0 || h2 == 0 {
                        return Err(format!(
                            "invalid tri-planar dimensions: p0={w0}x{h0}, p1={w1}x{h1}, p2={w2}x{h2}"
                        ));
                    }
                    let fmt = if is_16bit_fourcc(pf) {
                        MTLPixelFormat::R16Unorm
                    } else {
                        MTLPixelFormat::R8Unorm
                    };
                    let is_444 = w1 >= w0 && h1 >= h0 && w2 >= w0 && h2 >= h0;
                    let color_mode = detect_color_mode(image, pf, hint);
                    let uniforms = ConvertUniforms {
                        out_width: out_w as u32,
                        out_height: out_h as u32,
                        luma_width: w0 as u32,
                        luma_height: h0 as u32,
                        color_mode,
                        is_10bit: u32::from(is_10bit_fourcc(pf)),
                        _pad0: 0,
                        _pad1: 0,
                    };
                    let p0 = self.bind_plane(image, fmt, w0, h0, 0)?;
                    let p1 = self.bind_plane(image, fmt, w1, h1, 1)?;
                    let p2 = self.bind_plane(image, fmt, w2, h2, 2)?;
                    let pipeline = if is_444 {
                        &*self.pipe_triplanar_444_tex
                    } else {
                        &*self.pipe_triplanar_420_tex
                    };
                    self.run_compute_to_texture(
                        pipeline,
                        &[&*p0.mtl_tex, &*p1.mtl_tex, &*p2.mtl_tex],
                        &*target.mtl_texture,
                        &uniforms,
                        out_w,
                        out_h,
                    )
                }
                _ => Err(format!(
                    "unsupported CVImageBuffer format '{}' (0x{pf:08x}) with {plane_count} planes",
                    fourcc_string(pf)
                )),
            };
            self.texture_cache.flush(0);
            if res.is_ok() {
                target.bump_write_seq();
            }
            res
        })
    }

    /// Reconstructs Dual-NV12 4:4:4 straight into an IOSurface-backed `BGRA8Unorm` texture with
    /// zero CPU pixel copy.
    pub fn convert_dual_nv12_to_iosurface(
        &mut self,
        primary: &CVImageBuffer,
        aux: &CVImageBuffer,
        clean_width: u32,
        clean_height: u32,
        target: &MacIoSurfaceFrame,
    ) -> Result<(), String> {
        autoreleasepool(|_| {
            let planes0 = CVPixelBufferGetPlaneCount(primary);
            let planes1 = CVPixelBufferGetPlaneCount(aux);
            if planes0 < 2 || planes1 < 2 {
                return Err(format!(
                    "Dual-NV12 requires two bi-planar CVImageBuffers (got {planes0} and {planes1} planes)"
                ));
            }
            let pf0 = CVPixelBufferGetPixelFormatType(primary);
            let pf1 = CVPixelBufferGetPixelFormatType(aux);
            let p0_w0 = CVPixelBufferGetWidthOfPlane(primary, 0);
            let p0_h0 = CVPixelBufferGetHeightOfPlane(primary, 0);
            let p0_w1 = CVPixelBufferGetWidthOfPlane(primary, 1);
            let p0_h1 = CVPixelBufferGetHeightOfPlane(primary, 1);
            let p1_w0 = CVPixelBufferGetWidthOfPlane(aux, 0);
            let p1_h0 = CVPixelBufferGetHeightOfPlane(aux, 0);
            let p1_w1 = CVPixelBufferGetWidthOfPlane(aux, 1);
            let p1_h1 = CVPixelBufferGetHeightOfPlane(aux, 1);

            let max_w = p0_w0.min(p1_w0);
            let max_h = p0_h0.min(p1_h0);
            let out_w = if clean_width > 0 {
                (clean_width as usize).min(max_w)
            } else {
                max_w
            };
            let out_h = if clean_height > 0 {
                (clean_height as usize).min(max_h)
            } else {
                max_h
            };
            if out_w == 0 || out_h == 0 || p0_w1 == 0 || p0_h1 == 0 || p1_w1 == 0 || p1_h1 == 0 {
                return Err("invalid Dual-NV12 dimensions".into());
            }
            if out_w != target.width as usize || out_h != target.height as usize {
                return Err(format!(
                    "IOSurface target size mismatch: frame={out_w}x{out_h}, target={}x{}",
                    target.width, target.height
                ));
            }
            let (fmt0_y, fmt0_uv) = biplanar_metal_formats(pf0);
            let (fmt1_y, fmt1_uv) = biplanar_metal_formats(pf1);
            let uniforms = ConvertUniforms {
                out_width: out_w as u32,
                out_height: out_h as u32,
                luma_width: max_w as u32,
                luma_height: max_h as u32,
                color_mode: COLOR_MODE_BT709_FULL,
                is_10bit: u32::from(is_10bit_fourcc(pf0)),
                _pad0: 0,
                _pad1: 0,
            };
            let res = {
                let tex0_y = self.bind_plane(primary, fmt0_y, p0_w0, p0_h0, 0)?;
                let tex0_uv = self.bind_plane(primary, fmt0_uv, p0_w1, p0_h1, 1)?;
                let tex1_y = self.bind_plane(aux, fmt1_y, p1_w0, p1_h0, 0)?;
                let tex1_uv = self.bind_plane(aux, fmt1_uv, p1_w1, p1_h1, 1)?;
                self.run_compute_to_texture(
                    &*self.pipe_dual_nv12_tex,
                    &[
                        &*tex0_y.mtl_tex,
                        &*tex0_uv.mtl_tex,
                        &*tex1_y.mtl_tex,
                        &*tex1_uv.mtl_tex,
                    ],
                    &*target.mtl_texture,
                    &uniforms,
                    out_w,
                    out_h,
                )
            };
            self.texture_cache.flush(0);
            if res.is_ok() {
                target.bump_write_seq();
            }
            res
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn run_compute_to_texture(
        &self,
        pipeline: &ProtocolObject<dyn MTLComputePipelineState>,
        in_textures: &[&ProtocolObject<dyn MTLTexture>],
        out_tex: &ProtocolObject<dyn MTLTexture>,
        uniforms: &ConvertUniforms,
        out_w: usize,
        out_h: usize,
    ) -> Result<(), String> {
        let cmd_buf = self
            .queue
            .commandBuffer()
            .ok_or_else(|| "MTLCommandQueue::commandBuffer returned nil".to_string())?;
        let encoder = cmd_buf
            .computeCommandEncoder()
            .ok_or_else(|| "MTLCommandBuffer::computeCommandEncoder returned nil".to_string())?;

        encoder.setComputePipelineState(pipeline);
        for (idx, tex) in in_textures.iter().enumerate() {
            // SAFETY: `tex` is a live Metal texture bound at shader slot `idx`.
            unsafe {
                encoder.setTexture_atIndex(Some(*tex), idx);
            }
        }
        // SAFETY: `out_tex` is bound at shader slot 4 (`texture(4)`), and `setBytes` copies
        // `ConvertUniforms` inline into the command buffer at `buffer(1)`.
        unsafe {
            encoder.setTexture_atIndex(Some(out_tex), 4);
            encoder.setBytes_length_atIndex(
                NonNull::from(uniforms).cast::<c_void>(),
                mem::size_of::<ConvertUniforms>(),
                1,
            );
        }

        const TG_W: usize = 16;
        const TG_H: usize = 16;
        let threadgroups = MTLSize {
            width: out_w.div_ceil(TG_W),
            height: out_h.div_ceil(TG_H),
            depth: 1,
        };
        let threads_per_group = MTLSize {
            width: TG_W,
            height: TG_H,
            depth: 1,
        };
        encoder.dispatchThreadgroups_threadsPerThreadgroup(threadgroups, threads_per_group);
        encoder.endEncoding();

        cmd_buf.commit();
        cmd_buf.waitUntilCompleted();

        if cmd_buf.status() == MTLCommandBufferStatus::Error {
            let msg = cmd_buf
                .error()
                .map(|e| e.to_string())
                .unwrap_or_else(|| "unknown Metal command buffer error".to_string());
            return Err(format!("Metal texture compute dispatch failed: {msg}"));
        }
        Ok(())
    }
}

/// Destination buffer abstraction supporting both newly sized `Vec` and hot recycled slices.
enum Color32Out<'a> {
    Vec(&'a mut Vec<egui::Color32>),
    Slice(&'a mut [egui::Color32]),
}

impl Color32Out<'_> {
    fn copy_from_raw(&mut self, src_ptr: *const u8, pixel_count: usize) -> Result<(), String> {
        match self {
            Self::Vec(out) => {
                out.clear();
                out.reserve(pixel_count);
                // SAFETY: `out` has capacity for `pixel_count` 4-byte `Color32` elements and
                // `src_ptr` points to `pixel_count * 4` initialized bytes.
                unsafe {
                    ptr::copy_nonoverlapping(
                        src_ptr,
                        out.as_mut_ptr().cast::<u8>(),
                        pixel_count * 4,
                    );
                    out.set_len(pixel_count);
                }
                Ok(())
            }
            Self::Slice(out) => {
                if out.len() < pixel_count {
                    return Err(format!(
                        "Color32 destination slice too small: {} < {pixel_count}",
                        out.len()
                    ));
                }
                // SAFETY: `out` holds at least `pixel_count` initialized 4-byte `Color32` elements
                // and `src_ptr` points to `pixel_count * 4` initialized bytes.
                unsafe {
                    ptr::copy_nonoverlapping(
                        src_ptr,
                        out.as_mut_ptr().cast::<u8>(),
                        pixel_count * 4,
                    );
                }
                Ok(())
            }
        }
    }

    fn copy_from_bytes(&mut self, bytes: &[u8]) -> Result<(), String> {
        let count = bytes.len() / 4;
        if count == 0 {
            if let Self::Vec(out) = self {
                out.clear();
            }
            return Ok(());
        }
        self.copy_from_raw(bytes.as_ptr(), count)
    }
}

/// Looks up `fn_name` in `library` and builds a Metal compute pipeline state.
///
/// # Errors
///
/// Returns an error when the function is not present in the library or pipeline creation fails.
fn build_pipeline(
    device: &ProtocolObject<dyn MTLDevice>,
    library: &ProtocolObject<dyn MTLLibrary>,
    fn_name: &str,
) -> Result<Retained<ProtocolObject<dyn MTLComputePipelineState>>, String> {
    let name = NSString::from_str(fn_name);
    let func = library
        .newFunctionWithName(&name)
        .ok_or_else(|| format!("Metal kernel '{fn_name}' not found in compiled library"))?;
    device
        .newComputePipelineStateWithFunction_error(&func)
        .map_err(|err| format!("failed to build Metal compute pipeline '{fn_name}': {err}"))
}

/// Computes the byte length of an RGBA8 frame (`width * height * 4`), rejecting overflow.
///
/// # Errors
///
/// Returns an error when the byte length does not fit in `usize`.
#[inline]
fn checked_rgba_bytes(width: usize, height: usize) -> Result<usize, String> {
    width
        .checked_mul(height)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| format!("RGBA8 output buffer size overflow for {width}x{height}"))
}

/// Returns `true` for 10-bit MSB-aligned CoreVideo formats (`'x420'`, `'xf20'`, `'x444'`,
/// `'xf44'`, `'&xv0'`, `'&xf0'`, `'&xv4'`, `'&xf4'`, etc.).
#[inline]
fn is_10bit_fourcc(pf: u32) -> bool {
    let b0 = (pf >> 24) & 0xFF;
    let b1 = (pf >> 16) & 0xFF;
    b0 == u32::from(b'x') || b1 == u32::from(b'x')
}

/// Returns `true` for 10-bit or 16-bit per-component YUV formats that bind as `R16Unorm`/`RG16Unorm`.
#[inline]
fn is_16bit_fourcc(pf: u32) -> bool {
    let bytes = pf.to_be_bytes();
    is_10bit_fourcc(pf) || (bytes[0] == b's' && (bytes[1] == b'v' || bytes[1] == b'4'))
}

/// Returns the luma and chroma `MTLPixelFormat`s for a bi-planar FourCC.
///
/// 10-bit MSB-aligned and 16-bit formats map to `R16Unorm`/`RG16Unorm`; 8-bit formats map to
/// `R8Unorm`/`RG8Unorm`.
#[inline]
fn biplanar_metal_formats(pf: u32) -> (MTLPixelFormat, MTLPixelFormat) {
    if is_16bit_fourcc(pf) {
        (MTLPixelFormat::R16Unorm, MTLPixelFormat::RG16Unorm)
    } else {
        (MTLPixelFormat::R8Unorm, MTLPixelFormat::RG8Unorm)
    }
}

/// Returns `true` when any byte of the big-endian FourCC is `'f'`, CoreVideo's full-range marker
/// (for example `'420f'`, `'444f'`, or `'xf20'`).
#[inline]
fn fourcc_is_full_range(pf: u32) -> bool {
    pf.to_be_bytes().contains(&b'f')
}

/// Formats a FourCC as its ASCII glyphs when all bytes are printable ASCII, otherwise as hex.
fn fourcc_string(pf: u32) -> String {
    let bytes = pf.to_be_bytes();
    if bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        format!("0x{pf:08x}")
    }
}

/// Determines the shader `color_mode` from `CVImageBuffer` attachments, pixel-format FourCC,
/// and the caller's [`ColorHint`].
///
/// Range is forced to full when the FourCC contains `'f'`, otherwise `hint.range` is used. The
/// matrix comes from the `kCVImageBufferYCbCrMatrixKey` attachment when it equals BT.601, BT.709,
/// or BT.2020; any other attachment falls through to `hint.matrix`. BT.2020 can only be selected
/// through the attachment because [`ColorMatrix`] has no BT.2020 variant.
fn detect_color_mode(image: &CVImageBuffer, pf: u32, hint: ColorHint) -> u32 {
    let range = if fourcc_is_full_range(pf) {
        ColorRange::Full
    } else {
        hint.range
    };

    // SAFETY: `image` is a live `CVImageBuffer`; the key is a static CoreVideo attachment key and
    // the final argument is documented as unused (null).
    let matrix_val = unsafe { image.attachment(kCVImageBufferYCbCrMatrixKey, ptr::null_mut()) };
    if let Some(val) = matrix_val {
        // SAFETY: these CoreVideo matrix constants are immutable `CFString` references valid for
        // the lifetime of the process.
        let m601: &CFType = unsafe { kCVImageBufferYCbCrMatrix_ITU_R_601_4 };
        let m709: &CFType = unsafe { kCVImageBufferYCbCrMatrix_ITU_R_709_2 };
        let m2020: &CFType = unsafe { kCVImageBufferYCbCrMatrix_ITU_R_2020 };
        if CFEqual(Some(&*val), Some(m601)) {
            return match range {
                ColorRange::Full => COLOR_MODE_BT601_FULL,
                ColorRange::Limited => COLOR_MODE_BT601_LIMITED,
            };
        }
        if CFEqual(Some(&*val), Some(m2020)) {
            return match range {
                ColorRange::Full => COLOR_MODE_BT2020_FULL,
                ColorRange::Limited => COLOR_MODE_BT2020_LIMITED,
            };
        }
        if CFEqual(Some(&*val), Some(m709)) {
            return match range {
                ColorRange::Full => COLOR_MODE_BT709_FULL,
                ColorRange::Limited => COLOR_MODE_BT709_LIMITED,
            };
        }
    }

    match (hint.matrix, range) {
        (ColorMatrix::Bt709, ColorRange::Full) => COLOR_MODE_BT709_FULL,
        (ColorMatrix::Bt709, ColorRange::Limited) => COLOR_MODE_BT709_LIMITED,
        (ColorMatrix::Bt601, ColorRange::Full) => COLOR_MODE_BT601_FULL,
        (ColorMatrix::Bt601, ColorRange::Limited) => COLOR_MODE_BT601_LIMITED,
    }
}

/// Copies a single-plane 32BGRA/32RGBA pixel buffer on the CPU into `out` as tightly packed
/// opaque RGBA8, swapping red and blue when `swap_rb` is true.
///
/// The pixel buffer is locked read-only for the copy and always unlocked before returning. The
/// caller has already clamped `out_w`/`out_h` to the buffer dimensions.
///
/// # Errors
///
/// Returns an error when locking the base address fails, the base address is null, or the
/// bytes-per-row is smaller than `out_w * 4`.
fn copy_cpu_rgba_or_bgra(
    image: &CVImageBuffer,
    out_w: usize,
    out_h: usize,
    swap_rb: bool,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    // SAFETY: `image` is a live pixel buffer; read-only locking of its base address is valid and
    // the returned status is checked before any pixel access.
    let lock_status = unsafe { CVPixelBufferLockBaseAddress(image, CVPixelBufferLockFlags::ReadOnly) };
    if lock_status != kCVReturnSuccess {
        return Err(format!(
            "CVPixelBufferLockBaseAddress failed (CVReturn {lock_status})"
        ));
    }

    let result = (|| {
        let base = CVPixelBufferGetBaseAddress(image).cast::<u8>();
        if base.is_null() {
            return Err("CVPixelBufferGetBaseAddress returned null".to_string());
        }
        let stride = CVPixelBufferGetBytesPerRow(image);
        let row_bytes = out_w * 4;
        if stride < row_bytes {
            return Err(format!(
                "CVPixelBuffer bytes-per-row {stride} smaller than row width {row_bytes}"
            ));
        }
        let byte_len = checked_rgba_bytes(out_w, out_h)?;
        out.clear();
        out.resize(byte_len, 0);

        for y in 0..out_h {
            // SAFETY: the base address was locked, `stride >= row_bytes` was checked above, and
            // the caller clamped `out_h` to the buffer height so each row lies inside the locked
            // image plane.
            let src_row = unsafe { std::slice::from_raw_parts(base.add(y * stride), row_bytes) };
            let dst_row = &mut out[y * row_bytes..(y + 1) * row_bytes];
            if swap_rb {
                for (src_px, dst_px) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                    dst_px[0] = src_px[2];
                    dst_px[1] = src_px[1];
                    dst_px[2] = src_px[0];
                    dst_px[3] = 255;
                }
            } else {
                dst_row.copy_from_slice(src_row);
                for dst_px in dst_row.chunks_exact_mut(4) {
                    dst_px[3] = 255;
                }
            }
        }
        Ok(())
    })();

    // SAFETY: the buffer was locked read-only above; unlocking the same live pixel buffer with
    // the matching flag is valid exactly once per lock.
    unsafe {
        CVPixelBufferUnlockBaseAddress(image, CVPixelBufferLockFlags::ReadOnly);
    }
    result
}

/// Metal shader reconstruction, crop, and colour-matrix tests on IOSurface-backed pixel buffers.
///
/// These tests require a Metal device and only compile on macOS.
#[cfg(test)]
mod tests {
    use super::*;

    use objc2_core_foundation::{CFBoolean, CFDictionary};
    use objc2_core_video::{
        CVAttachmentMode, CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddressOfPlane,
        CVPixelBufferGetBytesPerRowOfPlane, kCVPixelBufferIOSurfacePropertiesKey,
        kCVPixelBufferMetalCompatibilityKey, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
        kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
        kCVPixelFormatType_444YpCbCr8BiPlanarFullRange,
    };

    fn alloc_iosurface_pixel_buffer(
        width: usize,
        height: usize,
        pixel_format: u32,
    ) -> CFRetained<CVPixelBuffer> {
        let empty_iosurface: CFRetained<CFDictionary<CFType, CFType>> = CFDictionary::empty();
        let k_iosurface: &CFType = unsafe { kCVPixelBufferIOSurfacePropertiesKey };
        let v_iosurface: &CFType = &*empty_iosurface;
        let k_metal: &CFType = unsafe { kCVPixelBufferMetalCompatibilityKey };
        let v_metal: &CFType = CFBoolean::new(true);
        let attrs: CFRetained<CFDictionary<CFType, CFType>> =
            CFDictionary::from_slices(&[k_iosurface, k_metal], &[v_iosurface, v_metal]);

        let mut pb_ptr: *mut CVPixelBuffer = ptr::null_mut();
        let status = unsafe {
            CVPixelBufferCreate(
                None,
                width,
                height,
                pixel_format,
                Some(attrs.as_ref()),
                NonNull::from(&mut pb_ptr),
            )
        };
        assert_eq!(
            status, kCVReturnSuccess,
            "CVPixelBufferCreate({width}x{height}, fmt=0x{pixel_format:08x}) failed: {status}"
        );
        assert!(!pb_ptr.is_null());
        unsafe { CFRetained::from_raw(NonNull::new_unchecked(pb_ptr)) }
    }

    /// BT.709 full-range RGB -> YUV matching `bgra_to_dual_nv12.hlsl` and `pixel.rs`.
    fn rgb_to_yuv709_full(r: u8, g: u8, b: u8) -> (u8, u8, u8) {
        let rf = f32::from(r) / 255.0;
        let gf = f32::from(g) / 255.0;
        let bf = f32::from(b) / 255.0;
        let y = (0.2126 * rf + 0.7152 * gf + 0.0722 * bf).clamp(0.0, 1.0);
        let u = (-0.11457211 * rf - 0.38542789 * gf + 0.5 * bf + 128.0 / 255.0).clamp(0.0, 1.0);
        let v = (0.5 * rf - 0.45415291 * gf - 0.04584709 * bf + 128.0 / 255.0).clamp(0.0, 1.0);
        (
            (y * 255.0 + 0.5) as u8,
            (u * 255.0 + 0.5) as u8,
            (v * 255.0 + 0.5) as u8,
        )
    }

    fn assert_rgba_near(actual: &[u8], expected: [u8; 4], tol: i32, ctx: &str) {
        for ch in 0..3 {
            let diff = (i32::from(actual[ch]) - i32::from(expected[ch])).abs();
            assert!(
                diff <= tol,
                "{ctx}: channel {ch} got {:?}, expected {:?} (tol={tol})",
                actual,
                expected
            );
        }
        assert_eq!(actual[3], expected[3], "{ctx}: alpha mismatch");
    }

    #[test]
    fn metal_converter_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<MetalConverter>();
    }

    #[test]
    fn convert_420_biplanar_video_range_bt709_and_clean_crop() {
        let mut conv = MetalConverter::new().expect("MetalConverter::new");
        let (w, h) = (16usize, 16usize);
        let pb = alloc_iosurface_pixel_buffer(w, h, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);

        unsafe {
            let m709: &CFType = kCVImageBufferYCbCrMatrix_ITU_R_709_2;
            pb.set_attachment(
                kCVImageBufferYCbCrMatrixKey,
                m709,
                CVAttachmentMode::ShouldPropagate,
            );
            assert_eq!(
                CVPixelBufferLockBaseAddress(&pb, CVPixelBufferLockFlags(0)),
                kCVReturnSuccess
            );
        }

        let y_base = CVPixelBufferGetBaseAddressOfPlane(&pb, 0).cast::<u8>();
        let y_stride = CVPixelBufferGetBytesPerRowOfPlane(&pb, 0);
        let uv_base = CVPixelBufferGetBaseAddressOfPlane(&pb, 1).cast::<u8>();
        let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(&pb, 1);

        // 4 quadrants:
        //   TL: white (Y=235, U=128, V=128)
        //   TR: black (Y=16,  U=128, V=128)
        //   BL: red   BT.709 limited (Y=63, U=102, V=240)
        //   BR: blue  BT.709 limited (Y=32, U=240, V=118)
        for row in 0..h {
            for col in 0..w {
                let y_val = match (row < h / 2, col < w / 2) {
                    (true, true) => 235u8,
                    (true, false) => 16u8,
                    (false, true) => 63u8,
                    (false, false) => 32u8,
                };
                unsafe {
                    *y_base.add(row * y_stride + col) = y_val;
                }
            }
        }
        for cy in 0..(h / 2) {
            for cx in 0..(w / 2) {
                let (u_val, v_val) = match (cy < h / 4, cx < w / 4) {
                    (true, true) => (128u8, 128u8),
                    (true, false) => (128u8, 128u8),
                    (false, true) => (102u8, 240u8),
                    (false, false) => (240u8, 118u8),
                };
                unsafe {
                    *uv_base.add(cy * uv_stride + cx * 2) = u_val;
                    *uv_base.add(cy * uv_stride + cx * 2 + 1) = v_val;
                }
            }
        }
        unsafe {
            CVPixelBufferUnlockBaseAddress(&pb, CVPixelBufferLockFlags(0));
        }

        let rgba = conv
            .convert_single(&pb, w as u32, h as u32, ColorHint::default())
            .expect("convert_single 420v");
        assert_eq!(rgba.len(), w * h * 4);

        let px = |x: usize, y: usize| &rgba[(y * w + x) * 4..(y * w + x + 1) * 4];
        assert_rgba_near(px(2, 2), [255, 255, 255, 255], 0, "420v white");
        assert_rgba_near(px(13, 2), [0, 0, 0, 255], 0, "420v black");
        assert_rgba_near(px(2, 13), [255, 0, 0, 255], 3, "420v red");
        assert_rgba_near(px(13, 13), [0, 0, 255, 255], 3, "420v blue");

        // Verify clean-aperture cropping uses buffer luma dimensions for UV coords.
        let cropped = conv
            .convert_single(&pb, 12, 12, ColorHint::default())
            .expect("convert_single 420v cropped");
        assert_eq!(cropped.len(), 12 * 12 * 4);
        let cpx = |x: usize, y: usize| &cropped[(y * 12 + x) * 4..(y * 12 + x + 1) * 4];
        assert_rgba_near(cpx(2, 2), [255, 255, 255, 255], 0, "420v crop white");
        assert_rgba_near(cpx(10, 2), [0, 0, 0, 255], 0, "420v crop black");
        assert_rgba_near(cpx(2, 10), [255, 0, 0, 255], 3, "420v crop red");
    }

    #[test]
    fn convert_444_biplanar_full_range_preserves_1px_red_blue_subpixels() {
        let mut conv = MetalConverter::new().expect("MetalConverter::new");
        let (w, h) = (16usize, 16usize);
        let pb = alloc_iosurface_pixel_buffer(w, h, kCVPixelFormatType_444YpCbCr8BiPlanarFullRange);

        unsafe {
            assert_eq!(
                CVPixelBufferLockBaseAddress(&pb, CVPixelBufferLockFlags(0)),
                kCVReturnSuccess
            );
        }

        let y_base = CVPixelBufferGetBaseAddressOfPlane(&pb, 0).cast::<u8>();
        let y_stride = CVPixelBufferGetBytesPerRowOfPlane(&pb, 0);
        let uv_base = CVPixelBufferGetBaseAddressOfPlane(&pb, 1).cast::<u8>();
        let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(&pb, 1);

        let red = rgb_to_yuv709_full(255, 0, 0);
        let blue = rgb_to_yuv709_full(0, 0, 255);

        // Alternating 1px red / blue vertical columns: 4:2:0 would smear this to magenta,
        // whereas 4:4:4 must preserve every pixel sharply.
        for row in 0..h {
            for col in 0..w {
                let (yv, uv, vv) = if col % 2 == 0 { red } else { blue };
                unsafe {
                    *y_base.add(row * y_stride + col) = yv;
                    *uv_base.add(row * uv_stride + col * 2) = uv;
                    *uv_base.add(row * uv_stride + col * 2 + 1) = vv;
                }
            }
        }
        unsafe {
            CVPixelBufferUnlockBaseAddress(&pb, CVPixelBufferLockFlags(0));
        }

        // Pass Limited hint to verify `'444f'` FourCC forces Full range automatically.
        let rgba = conv
            .convert_single(
                &pb,
                w as u32,
                h as u32,
                ColorHint {
                    matrix: ColorMatrix::Bt709,
                    range: ColorRange::Limited,
                },
            )
            .expect("convert_single 444f");
        assert_eq!(rgba.len(), w * h * 4);

        for row in 0..h {
            for col in 0..w {
                let p = &rgba[(row * w + col) * 4..(row * w + col + 1) * 4];
                let expected = if col % 2 == 0 {
                    [255, 0, 0, 255]
                } else {
                    [0, 0, 255, 255]
                };
                assert_rgba_near(p, expected, 2, &format!("444f pixel ({col},{row})"));
            }
        }
    }

    #[test]
    fn convert_dual_nv12_reconstructs_exact_444_subpixels() {
        let mut conv = MetalConverter::new().expect("MetalConverter::new");
        let (w, h) = (16usize, 16usize);
        let primary =
            alloc_iosurface_pixel_buffer(w, h, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange);
        let aux =
            alloc_iosurface_pixel_buffer(w, h, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange);

        // Build test image:
        // - Top-left 2x2 block has 4 distinct primaries to test every parity independently:
        //     (0,0)=Red, (1,0)=Green, (0,1)=Blue, (1,1)=White
        // - Everywhere else: 1px red/blue checkerboard `(x + y) % 2`.
        let mut expected_rgb = vec![[0u8; 3]; w * h];
        for y in 0..h {
            for x in 0..w {
                expected_rgb[y * w + x] = if x < 2 && y < 2 {
                    match (x, y) {
                        (0, 0) => [255, 0, 0],
                        (1, 0) => [0, 255, 0],
                        (0, 1) => [0, 0, 255],
                        _ => [255, 255, 255],
                    }
                } else if (x + y) % 2 == 0 {
                    [255, 0, 0]
                } else {
                    [0, 0, 255]
                };
            }
        }

        unsafe {
            assert_eq!(
                CVPixelBufferLockBaseAddress(&primary, CVPixelBufferLockFlags(0)),
                kCVReturnSuccess
            );
            assert_eq!(
                CVPixelBufferLockBaseAddress(&aux, CVPixelBufferLockFlags(0)),
                kCVReturnSuccess
            );
        }

        let p0_y = CVPixelBufferGetBaseAddressOfPlane(&primary, 0).cast::<u8>();
        let p0_y_stride = CVPixelBufferGetBytesPerRowOfPlane(&primary, 0);
        let p0_uv = CVPixelBufferGetBaseAddressOfPlane(&primary, 1).cast::<u8>();
        let p0_uv_stride = CVPixelBufferGetBytesPerRowOfPlane(&primary, 1);

        let p1_y = CVPixelBufferGetBaseAddressOfPlane(&aux, 0).cast::<u8>();
        let p1_y_stride = CVPixelBufferGetBytesPerRowOfPlane(&aux, 0);
        let p1_uv = CVPixelBufferGetBaseAddressOfPlane(&aux, 1).cast::<u8>();
        let p1_uv_stride = CVPixelBufferGetBytesPerRowOfPlane(&aux, 1);

        // Pack into Dual-NV12 using the exact layout of `bgra_to_dual_nv12.hlsl`.
        for by in 0..(h / 2) {
            for bx in 0..(w / 2) {
                let x = bx * 2;
                let y = by * 2;
                let [r00, g00, b00] = expected_rgb[y * w + x];
                let [r10, g10, b10] = expected_rgb[y * w + (x + 1)];
                let [r01, g01, b01] = expected_rgb[(y + 1) * w + x];
                let [r11, g11, b11] = expected_rgb[(y + 1) * w + (x + 1)];

                let (y00, u00, v00) = rgb_to_yuv709_full(r00, g00, b00);
                let (y10, u10, v10) = rgb_to_yuv709_full(r10, g10, b10);
                let (y01, u01, v01) = rgb_to_yuv709_full(r01, g01, b01);
                let (y11, u11, v11) = rgb_to_yuv709_full(r11, g11, b11);

                unsafe {
                    *p0_y.add(y * p0_y_stride + x) = y00;
                    *p0_y.add(y * p0_y_stride + x + 1) = y10;
                    *p0_y.add((y + 1) * p0_y_stride + x) = y01;
                    *p0_y.add((y + 1) * p0_y_stride + x + 1) = y11;
                    *p0_uv.add(by * p0_uv_stride + bx * 2) = u00;
                    *p0_uv.add(by * p0_uv_stride + bx * 2 + 1) = v00;

                    *p1_y.add(y * p1_y_stride + x) = u10;
                    *p1_y.add(y * p1_y_stride + x + 1) = v10;
                    *p1_y.add((y + 1) * p1_y_stride + x) = u01;
                    *p1_y.add((y + 1) * p1_y_stride + x + 1) = v01;
                    *p1_uv.add(by * p1_uv_stride + bx * 2) = u11;
                    *p1_uv.add(by * p1_uv_stride + bx * 2 + 1) = v11;
                }
            }
        }

        unsafe {
            CVPixelBufferUnlockBaseAddress(&primary, CVPixelBufferLockFlags(0));
            CVPixelBufferUnlockBaseAddress(&aux, CVPixelBufferLockFlags(0));
        }

        let rgba = conv
            .convert_dual_nv12(&primary, &aux, w as u32, h as u32)
            .expect("convert_dual_nv12");
        assert_eq!(rgba.len(), w * h * 4);

        for y in 0..h {
            for x in 0..w {
                let p = &rgba[(y * w + x) * 4..(y * w + x + 1) * 4];
                let [er, eg, eb] = expected_rgb[y * w + x];
                assert_rgba_near(p, [er, eg, eb, 255], 2, &format!("dual_nv12 ({x},{y})"));
            }
        }
    }

    #[test]
    fn convert_single_bgra_iosurface_to_rgba() {
        let mut conv = MetalConverter::new().expect("MetalConverter::new");
        let (w, h) = (8usize, 8usize);
        let pb = alloc_iosurface_pixel_buffer(w, h, kCVPixelFormatType_32BGRA);

        unsafe {
            assert_eq!(
                CVPixelBufferLockBaseAddress(&pb, CVPixelBufferLockFlags(0)),
                kCVReturnSuccess
            );
        }
        let base = CVPixelBufferGetBaseAddress(&pb).cast::<u8>();
        let stride = CVPixelBufferGetBytesPerRow(&pb);
        for row in 0..h {
            for col in 0..w {
                unsafe {
                    let dst = base.add(row * stride + col * 4);
                    *dst.add(0) = 10;  // B
                    *dst.add(1) = 120; // G
                    *dst.add(2) = 240; // R
                    *dst.add(3) = 255; // A
                }
            }
        }
        unsafe {
            CVPixelBufferUnlockBaseAddress(&pb, CVPixelBufferLockFlags(0));
        }

        let rgba = conv
            .convert_single(&pb, w as u32, h as u32, ColorHint::default())
            .expect("convert_single 32BGRA");
        assert_eq!(rgba.len(), w * h * 4);
        for px in rgba.chunks_exact(4) {
            assert_eq!(px, &[240, 120, 10, 255]);
        }
    }

    #[test]
    fn macos_zerocopy_single_and_bgra_write_iosurface_and_read_back() {
        let mut conv = MetalConverter::new().expect("MetalConverter::new");
        let (w, h) = (16usize, 16usize);
        let src = alloc_iosurface_pixel_buffer(w, h, kCVPixelFormatType_444YpCbCr8BiPlanarFullRange);

        unsafe {
            assert_eq!(
                CVPixelBufferLockBaseAddress(&src, CVPixelBufferLockFlags(0)),
                kCVReturnSuccess
            );
        }
        let y_base = CVPixelBufferGetBaseAddressOfPlane(&src, 0).cast::<u8>();
        let y_stride = CVPixelBufferGetBytesPerRowOfPlane(&src, 0);
        let uv_base = CVPixelBufferGetBaseAddressOfPlane(&src, 1).cast::<u8>();
        let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(&src, 1);

        let red = rgb_to_yuv709_full(255, 0, 0);
        let green = rgb_to_yuv709_full(0, 255, 0);
        let blue = rgb_to_yuv709_full(0, 0, 255);
        for row in 0..h {
            for col in 0..w {
                let (yv, uv, vv) = match col % 3 {
                    0 => red,
                    1 => green,
                    _ => blue,
                };
                unsafe {
                    *y_base.add(row * y_stride + col) = yv;
                    *uv_base.add(row * uv_stride + col * 2) = uv;
                    *uv_base.add(row * uv_stride + col * 2 + 1) = vv;
                }
            }
        }
        unsafe {
            CVPixelBufferUnlockBaseAddress(&src, CVPixelBufferLockFlags(0));
        }

        let target = conv
            .allocate_iosurface_frame(w as u32, h as u32)
            .expect("allocate_iosurface_frame");
        assert_eq!(target.write_seq(), 0);
        assert!(!target.iosurface_ptr().is_null());

        conv.convert_single_to_iosurface(&src, w as u32, h as u32, ColorHint::default(), &target)
            .expect("convert_single_to_iosurface");
        assert_eq!(target.write_seq(), 1);

        // Verify raw IOSurface memory layout is BGRA8.
        unsafe {
            assert_eq!(
                CVPixelBufferLockBaseAddress(&target.pixel_buffer, CVPixelBufferLockFlags::ReadOnly),
                kCVReturnSuccess
            );
        }
        let base = CVPixelBufferGetBaseAddress(&target.pixel_buffer).cast::<u8>();
        let stride = CVPixelBufferGetBytesPerRow(&target.pixel_buffer);
        let px0 = unsafe { std::slice::from_raw_parts(base, 4) };
        let px1 = unsafe { std::slice::from_raw_parts(base.add(4), 4) };
        let px2 = unsafe { std::slice::from_raw_parts(base.add(8), 4) };
        assert_rgba_near(&[px0[2], px0[1], px0[0], px0[3]], [255, 0, 0, 255], 2, "raw BGRA red");
        assert_rgba_near(&[px1[2], px1[1], px1[0], px1[3]], [0, 255, 0, 255], 2, "raw BGRA green");
        assert_rgba_near(&[px2[2], px2[1], px2[0], px2[3]], [0, 0, 255, 255], 2, "raw BGRA blue");
        assert!(stride >= w * 4);
        unsafe {
            CVPixelBufferUnlockBaseAddress(&target.pixel_buffer, CVPixelBufferLockFlags::ReadOnly);
        }

        let img = target.to_color_image().expect("to_color_image");
        for row in 0..h {
            for col in 0..w {
                let c = img.pixels()[row * w + col];
                let expected = match col % 3 {
                    0 => [255, 0, 0, 255],
                    1 => [0, 255, 0, 255],
                    _ => [0, 0, 255, 255],
                };
                assert_rgba_near(
                    &[c.r(), c.g(), c.b(), c.a()],
                    expected,
                    2,
                    &format!("iosurface 444 ({col},{row})"),
                );
            }
        }
    }

    #[test]
    fn macos_zerocopy_dual_nv12_matches_cpu_reconstruction() {
        let mut conv = MetalConverter::new().expect("MetalConverter::new");
        let (w, h) = (16usize, 16usize);
        let primary =
            alloc_iosurface_pixel_buffer(w, h, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange);
        let aux =
            alloc_iosurface_pixel_buffer(w, h, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange);

        let mut expected_rgb = vec![[0u8; 3]; w * h];
        for y in 0..h {
            for x in 0..w {
                expected_rgb[y * w + x] = match ((x & 1), (y & 1)) {
                    (0, 0) => [255, 0, 0],
                    (1, 0) => [0, 255, 0],
                    (0, 1) => [0, 0, 255],
                    _ => [255, 255, 255],
                };
            }
        }
        unsafe {
            assert_eq!(
                CVPixelBufferLockBaseAddress(&primary, CVPixelBufferLockFlags(0)),
                kCVReturnSuccess
            );
            assert_eq!(
                CVPixelBufferLockBaseAddress(&aux, CVPixelBufferLockFlags(0)),
                kCVReturnSuccess
            );
        }
        let p0_y = CVPixelBufferGetBaseAddressOfPlane(&primary, 0).cast::<u8>();
        let p0_y_stride = CVPixelBufferGetBytesPerRowOfPlane(&primary, 0);
        let p0_uv = CVPixelBufferGetBaseAddressOfPlane(&primary, 1).cast::<u8>();
        let p0_uv_stride = CVPixelBufferGetBytesPerRowOfPlane(&primary, 1);
        let p1_y = CVPixelBufferGetBaseAddressOfPlane(&aux, 0).cast::<u8>();
        let p1_y_stride = CVPixelBufferGetBytesPerRowOfPlane(&aux, 0);
        let p1_uv = CVPixelBufferGetBaseAddressOfPlane(&aux, 1).cast::<u8>();
        let p1_uv_stride = CVPixelBufferGetBytesPerRowOfPlane(&aux, 1);

        for by in 0..(h / 2) {
            for bx in 0..(w / 2) {
                let x = bx * 2;
                let y = by * 2;
                let (y00, u00, v00) = rgb_to_yuv709_full(255, 0, 0);
                let (y10, u10, v10) = rgb_to_yuv709_full(0, 255, 0);
                let (y01, u01, v01) = rgb_to_yuv709_full(0, 0, 255);
                let (y11, u11, v11) = rgb_to_yuv709_full(255, 255, 255);
                unsafe {
                    *p0_y.add(y * p0_y_stride + x) = y00;
                    *p0_y.add(y * p0_y_stride + x + 1) = y10;
                    *p0_y.add((y + 1) * p0_y_stride + x) = y01;
                    *p0_y.add((y + 1) * p0_y_stride + x + 1) = y11;
                    *p0_uv.add(by * p0_uv_stride + bx * 2) = u00;
                    *p0_uv.add(by * p0_uv_stride + bx * 2 + 1) = v00;
                    *p1_y.add(y * p1_y_stride + x) = u10;
                    *p1_y.add(y * p1_y_stride + x + 1) = v10;
                    *p1_y.add((y + 1) * p1_y_stride + x) = u01;
                    *p1_y.add((y + 1) * p1_y_stride + x + 1) = v01;
                    *p1_uv.add(by * p1_uv_stride + bx * 2) = u11;
                    *p1_uv.add(by * p1_uv_stride + bx * 2 + 1) = v11;
                }
            }
        }
        unsafe {
            CVPixelBufferUnlockBaseAddress(&primary, CVPixelBufferLockFlags(0));
            CVPixelBufferUnlockBaseAddress(&aux, CVPixelBufferLockFlags(0));
        }

        let target = conv
            .allocate_iosurface_frame(w as u32, h as u32)
            .expect("allocate_iosurface_frame");
        conv.convert_dual_nv12_to_iosurface(&primary, &aux, w as u32, h as u32, &target)
            .expect("convert_dual_nv12_to_iosurface");
        assert_eq!(target.write_seq(), 1);
        let img = target.to_color_image().expect("to_color_image");
        for y in 0..h {
            for x in 0..w {
                let c = img.pixels()[y * w + x];
                let [er, eg, eb] = expected_rgb[y * w + x];
                assert_rgba_near(
                    &[c.r(), c.g(), c.b(), c.a()],
                    [er, eg, eb, 255],
                    2,
                    &format!("iosurface dual_nv12 ({x},{y})"),
                );
            }
        }
    }
}
