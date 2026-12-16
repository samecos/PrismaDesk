//! D3D11 compute-shader colour conversion and CPU reference math for BT.709 YUV 4:4:4.
//!
//! The module embeds two HLSL compute shaders from `crates/host-win/shaders/` at compile time
//! ([`BGRA_TO_YUV444_HLSL`], [`BGRA_TO_DUAL_NV12_HLSL`]) and provides:
//!
//! - Cross-platform CPU reference implementations of the same BT.709 full-range `[0, 255]`
//!   conversion ([`convert_bgra_to_yuv444_cpu`], [`convert_bgra_to_dual_nv12_cpu`]) and their
//!   inverse reconstructions, used by the accuracy tests in `lib.rs`.
//! - On Windows, the public `d3d11` module (behind `#[cfg(windows)]`):
//!   `d3d11::D3D11ColorSpaceConverter`, which compiles both shaders with `D3DCompile` (`cs_5_0`)
//!   and dispatches them on the capture device's immediate context so frames never leave VRAM.
//!
//! Dual-NV12 layout: each 2x2 pixel block is converted to four full-resolution YUV triples.
//! Stream 0 is a standard NV12 surface whose luma plane holds all four Y samples and whose chroma
//! sample is the top-left pixel's `(U, V)`. Stream 1 stores the remaining three chroma pairs: its
//! luma plane carries `U(1,0)`, `V(1,0)`, `U(0,1)`, `V(0,1)` in a 2x2 pattern and its chroma
//! sample carries `(U(1,1), V(1,1))`. Two 4:2:0 streams therefore reconstruct exact 4:4:4 chroma.
//!
//! Only the CPU helpers are available on non-Windows targets; the D3D11 dispatcher is
//! Windows-only.

use thiserror::Error;

/// HLSL compute shader source (`shaders/bgra_to_yuv444.hlsl`) converting BGRA8 to planar
/// BT.709 full-range YUV 4:4:4.
pub const BGRA_TO_YUV444_HLSL: &str = include_str!("../shaders/bgra_to_yuv444.hlsl");

/// HLSL compute shader source (`shaders/bgra_to_dual_nv12.hlsl`) converting BGRA8 to two NV12
/// surfaces that together carry BT.709 full-range 4:4:4.
pub const BGRA_TO_DUAL_NV12_HLSL: &str = include_str!("../shaders/bgra_to_dual_nv12.hlsl");

// ITU-R BT.709 luma coefficients (Kr, Kg, Kb); the same values are baked into both HLSL shaders.
/// ITU-R BT.709 red luma coefficient (`Kr = 0.2126`).
pub const BT709_KR: f64 = 0.2126;
/// ITU-R BT.709 green luma coefficient (`Kg = 0.7152`).
pub const BT709_KG: f64 = 0.7152;
/// ITU-R BT.709 blue luma coefficient (`Kb = 0.0722`); `Kr + Kg + Kb == 1.0`.
pub const BT709_KB: f64 = 0.0722;

/// Errors returned by the CPU reference conversions and the D3D11 compute-shader dispatcher.
#[derive(Debug, Error)]
pub enum ShaderError {
    /// Frame width or height is zero (or odd for Dual-NV12); `reason` explains the rule.
    #[error("invalid frame dimensions: {width}x{height} ({reason})")]
    InvalidDimensions {
        width: usize,
        height: usize,
        reason: String,
    },
    /// The BGRA input length is not `width * height * 4`.
    #[error("input buffer length mismatch: expected {expected}, got {actual}")]
    BufferLengthMismatch { expected: usize, actual: usize },
    /// HLSL compilation failed; contains the compiler diagnostic or a missing-blob message.
    #[error("HLSL compilation failed: {0}")]
    HlslCompile(String),
    /// A D3D11 call failed; contains the call name and error.
    #[error("D3D11 GPU error: {0}")]
    D3d11(String),
}

/// Planar full-resolution YUV 4:4:4 frame (BT.709 full range `[0, 255]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Yuv444Planes {
    /// Frame width in pixels.
    pub width: usize,
    /// Frame height in pixels.
    pub height: usize,
    /// Full-resolution luma plane, `width * height` bytes.
    pub y: Vec<u8>,
    /// Full-resolution Cb plane (centered at 128), `width * height` bytes.
    pub u: Vec<u8>,
    /// Full-resolution Cr plane (centered at 128), `width * height` bytes.
    pub v: Vec<u8>,
}

/// Standard NV12 surface (`Y` full-resolution + interleaved `UV` half-width x half-height).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nv12Surface {
    /// Frame width in pixels (even for Dual-NV12 streams).
    pub width: usize,
    /// Frame height in pixels (even for Dual-NV12 streams).
    pub height: usize,
    /// Full-resolution luma plane, `width * height` bytes.
    pub y: Vec<u8>,
    /// Interleaved `(U, V)` pairs, length `2 * (width/2) * (height/2)`.
    pub uv: Vec<u8>,
}

/// Dual-NV12 chroma-split frame carrying exact 4:4:4 information across two 4:2:0 NV12 streams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DualNv12Frames {
    /// Frame width in pixels; must be even.
    pub width: usize,
    /// Frame height in pixels; must be even.
    pub height: usize,
    /// Primary NV12 stream: luma holds all four Y samples of each 2x2 block, chroma holds
    /// `(U00, V00)`.
    pub stream0: Nv12Surface,
    /// Auxiliary NV12 stream: luma holds `U10, V10, U01, V01` and chroma holds `(U11, V11)`.
    pub stream1: Nv12Surface,
}

/// Rounds and clamps a floating-point channel value to the 8-bit range `[0, 255]`.
#[inline]
fn clamp_u8(val: f64) -> u8 {
    val.clamp(0.0, 255.0).round() as u8
}

/// Converts one 8-bit RGB triplet to BT.709 full-range YUV using the shader's matrix.
///
/// `Y` is in `[0, 1]`; `U` and `V` are centered at `0.5`. Each result channel is clamped to
/// `[0, 255]` and rounded to nearest.
#[inline]
pub fn rgb_to_yuv709_full(r: u8, g: u8, b: u8) -> (u8, u8, u8) {
    let rf = r as f64 / 255.0;
    let gf = g as f64 / 255.0;
    let bf = b as f64 / 255.0;

    let y = BT709_KR * rf + BT709_KG * gf + BT709_KB * bf;
    let u = 0.5 + (bf - y) / (2.0 * (1.0 - BT709_KB));
    let v = 0.5 + (rf - y) / (2.0 * (1.0 - BT709_KR));

    (clamp_u8(y * 255.0), clamp_u8(u * 255.0), clamp_u8(v * 255.0))
}

/// Inverse of [`rgb_to_yuv709_full`], converting BT.709 full-range YUV bytes back to RGB8.
#[inline]
pub fn yuv709_full_to_rgb(y: u8, u: u8, v: u8) -> (u8, u8, u8) {
    let yf = y as f64 / 255.0;
    let cb = (u as f64 / 255.0) - 0.5;
    let cr = (v as f64 / 255.0) - 0.5;

    let r = yf + 2.0 * (1.0 - BT709_KR) * cr;
    let b = yf + 2.0 * (1.0 - BT709_KB) * cb;
    let g = (yf - BT709_KR * r - BT709_KB * b) / BT709_KG;

    (clamp_u8(r * 255.0), clamp_u8(g * 255.0), clamp_u8(b * 255.0))
}

/// CPU reference implementation of `shaders/bgra_to_yuv444.hlsl`.
///
/// Input is `width * height * 4` bytes in BGRA order (matching
/// `DXGI_FORMAT_B8G8R8A8_UNORM`). Output planes are full resolution and BT.709 full range.
///
/// # Errors
///
/// Returns [`ShaderError::InvalidDimensions`] for a zero dimension and
/// [`ShaderError::BufferLengthMismatch`] when `bgra.len()` is not `width * height * 4`.
pub fn convert_bgra_to_yuv444_cpu(
    bgra: &[u8],
    width: usize,
    height: usize,
) -> Result<Yuv444Planes, ShaderError> {
    if width == 0 || height == 0 {
        return Err(ShaderError::InvalidDimensions {
            width,
            height,
            reason: "width and height must be non-zero".into(),
        });
    }
    let expected = width * height * 4;
    if bgra.len() != expected {
        return Err(ShaderError::BufferLengthMismatch {
            expected,
            actual: bgra.len(),
        });
    }

    let pixel_count = width * height;
    let mut y_plane = vec![0u8; pixel_count];
    let mut u_plane = vec![0u8; pixel_count];
    let mut v_plane = vec![0u8; pixel_count];

    for i in 0..pixel_count {
        let base = i * 4;
        let b = bgra[base];
        let g = bgra[base + 1];
        let r = bgra[base + 2];
        let (y, u, v) = rgb_to_yuv709_full(r, g, b);
        y_plane[i] = y;
        u_plane[i] = u;
        v_plane[i] = v;
    }

    Ok(Yuv444Planes {
        width,
        height,
        y: y_plane,
        u: u_plane,
        v: v_plane,
    })
}

/// Reconstructs BGRA8 pixels from planar BT.709 full-range YUV 4:4:4 planes.
///
/// The returned buffer has `width * height * 4` bytes in B, G, R, A order with alpha set to
/// 255.
///
/// # Panics
///
/// Panics if any plane is shorter than `width * height`.
pub fn reconstruct_yuv444_to_bgra_cpu(planes: &Yuv444Planes) -> Vec<u8> {
    let pixel_count = planes.width * planes.height;
    let mut bgra = vec![0u8; pixel_count * 4];
    for i in 0..pixel_count {
        let (r, g, b) = yuv709_full_to_rgb(planes.y[i], planes.u[i], planes.v[i]);
        let base = i * 4;
        bgra[base] = b;
        bgra[base + 1] = g;
        bgra[base + 2] = r;
        bgra[base + 3] = 255;
    }
    bgra
}

/// CPU reference implementation of `shaders/bgra_to_dual_nv12.hlsl`.
///
/// Splits every 2x2 pixel block of a BGRA8 frame into two [`Nv12Surface`]s carrying exact 4:4:4
/// chroma (see the module documentation for the layout). Width and height must be non-zero and
/// even.
///
/// # Errors
///
/// Returns [`ShaderError::InvalidDimensions`] when a dimension is zero or odd, and
/// [`ShaderError::BufferLengthMismatch`] when `bgra.len()` is not `width * height * 4`.
pub fn convert_bgra_to_dual_nv12_cpu(
    bgra: &[u8],
    width: usize,
    height: usize,
) -> Result<DualNv12Frames, ShaderError> {
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(ShaderError::InvalidDimensions {
            width,
            height,
            reason: "Dual-NV12 requires non-zero even width and height".into(),
        });
    }
    let expected = width * height * 4;
    if bgra.len() != expected {
        return Err(ShaderError::BufferLengthMismatch {
            expected,
            actual: bgra.len(),
        });
    }

    let luma_len = width * height;
    let half_w = width / 2;
    let half_h = height / 2;
    let uv_len = half_w * half_h * 2;

    let mut s0_y = vec![0u8; luma_len];
    let mut s0_uv = vec![0u8; uv_len];
    let mut s1_y = vec![0u8; luma_len];
    let mut s1_uv = vec![0u8; uv_len];

    let sample_yuv = |x: usize, y: usize| -> (u8, u8, u8) {
        let idx = (y * width + x) * 4;
        rgb_to_yuv709_full(bgra[idx + 2], bgra[idx + 1], bgra[idx])
    };

    for by in 0..half_h {
        for bx in 0..half_w {
            let x0 = bx * 2;
            let y0 = by * 2;
            let yuv00 = sample_yuv(x0, y0);
            let yuv10 = sample_yuv(x0 + 1, y0);
            let yuv01 = sample_yuv(x0, y0 + 1);
            let yuv11 = sample_yuv(x0 + 1, y0 + 1);

            let i00 = y0 * width + x0;
            let i10 = y0 * width + (x0 + 1);
            let i01 = (y0 + 1) * width + x0;
            let i11 = (y0 + 1) * width + (x0 + 1);
            let uv_idx = (by * half_w + bx) * 2;

            // Stream 0: Full-resolution luma + top-left even chroma
            s0_y[i00] = yuv00.0;
            s0_y[i10] = yuv10.0;
            s0_y[i01] = yuv01.0;
            s0_y[i11] = yuv11.0;
            s0_uv[uv_idx] = yuv00.1;
            s0_uv[uv_idx + 1] = yuv00.2;

            // Stream 1: Remaining 3 chroma pairs packed into 2x2 luma + 1x1 UV
            s1_y[i00] = yuv10.1;
            s1_y[i10] = yuv10.2;
            s1_y[i01] = yuv01.1;
            s1_y[i11] = yuv01.2;
            s1_uv[uv_idx] = yuv11.1;
            s1_uv[uv_idx + 1] = yuv11.2;
        }
    }

    Ok(DualNv12Frames {
        width,
        height,
        stream0: Nv12Surface {
            width,
            height,
            y: s0_y,
            uv: s0_uv,
        },
        stream1: Nv12Surface {
            width,
            height,
            y: s1_y,
            uv: s1_uv,
        },
    })
}

/// Client-side reference that merges the two NV12 streams back into 4:4:4 BGRA8 pixels.
///
/// Inverse of [`convert_bgra_to_dual_nv12_cpu`]; used by tests to prove Dual-NV12 reconstructs
/// bit-identical pixels to planar YUV 4:4:4. Alpha is set to 255.
///
/// # Panics
///
/// Panics if either stream's planes are shorter than the frame geometry requires.
pub fn reconstruct_dual_nv12_to_bgra_cpu(dual: &DualNv12Frames) -> Vec<u8> {
    let width = dual.width;
    let height = dual.height;
    let half_w = width / 2;
    let half_h = height / 2;
    let mut bgra = vec![0u8; width * height * 4];

    let mut write_px = |x: usize, y: usize, y_val: u8, u_val: u8, v_val: u8| {
        let (r, g, b) = yuv709_full_to_rgb(y_val, u_val, v_val);
        let base = (y * width + x) * 4;
        bgra[base] = b;
        bgra[base + 1] = g;
        bgra[base + 2] = r;
        bgra[base + 3] = 255;
    };

    for by in 0..half_h {
        for bx in 0..half_w {
            let x0 = bx * 2;
            let y0 = by * 2;

            let i00 = y0 * width + x0;
            let i10 = y0 * width + (x0 + 1);
            let i01 = (y0 + 1) * width + x0;
            let i11 = (y0 + 1) * width + (x0 + 1);
            let uv_idx = (by * half_w + bx) * 2;

            let y00 = dual.stream0.y[i00];
            let y10 = dual.stream0.y[i10];
            let y01 = dual.stream0.y[i01];
            let y11 = dual.stream0.y[i11];

            let u00 = dual.stream0.uv[uv_idx];
            let v00 = dual.stream0.uv[uv_idx + 1];

            let u10 = dual.stream1.y[i00];
            let v10 = dual.stream1.y[i10];
            let u01 = dual.stream1.y[i01];
            let v01 = dual.stream1.y[i11];

            let u11 = dual.stream1.uv[uv_idx];
            let v11 = dual.stream1.uv[uv_idx + 1];

            write_px(x0, y0, y00, u00, v00);
            write_px(x0 + 1, y0, y10, u10, v10);
            write_px(x0, y0 + 1, y01, u01, v01);
            write_px(x0 + 1, y0 + 1, y11, u11, v11);
        }
    }

    bgra
}

#[cfg(windows)]
pub mod d3d11 {

    //! Windows-only D3D11 compute-shader dispatcher for BGRA to YUV conversion.
    //!
    //! [`D3D11ColorSpaceConverter`] compiles the embedded HLSL at construction time and owns a
    //! single dynamic constant buffer plus lazily allocated VRAM targets. Each `dispatch_*`
    //! method binds one SRV (the source `DXGI_FORMAT_B8G8R8A8_UNORM` texture), the constant
    //! buffer and two or four UAVs on the immediate context, dispatches the shader, then unbinds
    //! all views so the encoder can subsequently read the output textures without D3D11 hazards.
    //!
    //! The converter is not internally synchronized: callers must serialize access (it is driven
    //! through `&mut self` from the encoder's media thread).
    use std::ffi::c_void;

    use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
    use windows::Win32::Graphics::Direct3D::{D3D_SRV_DIMENSION_TEXTURE2D, ID3DBlob};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_UNORDERED_ACCESS,
        D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_WRITE, D3D11_MAP_WRITE_DISCARD,
        D3D11_MAPPED_SUBRESOURCE, D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_TEXTURE2D_DESC,
        D3D11_UAV_DIMENSION_TEXTURE2D, D3D11_UNORDERED_ACCESS_VIEW_DESC, D3D11_USAGE_DEFAULT,
        D3D11_USAGE_DYNAMIC, ID3D11Buffer, ID3D11ComputeShader, ID3D11Device,
        ID3D11DeviceContext, ID3D11ShaderResourceView, ID3D11Texture2D,
        ID3D11UnorderedAccessView,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_R8_UNORM,
        DXGI_FORMAT_R8G8_UNORM, DXGI_SAMPLE_DESC,
    };
    use windows::core::PCSTR;

    use super::{BGRA_TO_DUAL_NV12_HLSL, BGRA_TO_YUV444_HLSL, ShaderError};

    /// `cbuffer ConvertParams` (register `b0`); matches the HLSL constant-buffer layout.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct ConvertParamsCb {
        /// Source texture width in pixels (`SrcSize.x`).
        src_width: u32,
        /// Source texture height in pixels (`SrcSize.y`).
        src_height: u32,
        /// Reserved for shader flags; currently always `0`.
        flags: u32,
        /// Padding that rounds the buffer up to 16 bytes.
        reserved: u32,
    }

    /// Persistent VRAM output surfaces for planar YUV 4:4:4 conversion.
    ///
    /// Each plane is `DXGI_FORMAT_R8_UNORM` and bound both as UAV (for the compute shader) and
    /// SRV (for NVENC input); textures and views are recreated when the frame size changes.
    pub struct Yuv444GpuTargets {
        /// Allocated texture width in pixels.
        pub width: u32,
        /// Allocated texture height in pixels.
        pub height: u32,
        /// Luma plane texture (`R8_UNORM`).
        pub tex_y: ID3D11Texture2D,
        /// Cb plane texture (`R8_UNORM`).
        pub tex_u: ID3D11Texture2D,
        /// Cr plane texture (`R8_UNORM`).
        pub tex_v: ID3D11Texture2D,
        /// UAV over `tex_y`.
        uav_y: ID3D11UnorderedAccessView,
        /// UAV over `tex_u`.
        uav_u: ID3D11UnorderedAccessView,
        /// UAV over `tex_v`.
        uav_v: ID3D11UnorderedAccessView,
    }

    /// Persistent VRAM output surfaces for Dual-NV12 conversion.
    ///
    /// Both streams are `DXGI_FORMAT_NV12` textures sized to even-aligned frame dimensions, each
    /// exposed through an `R8_UNORM` UAV over the luma plane and an `R8G8_UNORM` UAV over the
    /// chroma plane.
    pub struct DualNv12GpuTargets {
        /// Allocated width in pixels (frame width rounded up to even).
        pub width: u32,
        /// Allocated height in pixels (frame height rounded up to even).
        pub height: u32,
        /// NV12 texture receiving Stream 0 (full luma plus `(U00, V00)`).
        pub stream0_nv12: ID3D11Texture2D,
        /// NV12 texture receiving Stream 1 (packed chroma of the other three pixels).
        pub stream1_nv12: ID3D11Texture2D,
        /// Luma UAV over `stream0_nv12` (`R8_UNORM`).
        s0_uav_y: ID3D11UnorderedAccessView,
        /// Chroma UAV over `stream0_nv12` (`R8G8_UNORM`).
        s0_uav_uv: ID3D11UnorderedAccessView,
        /// Luma UAV over `stream1_nv12` (`R8_UNORM`).
        s1_uav_y: ID3D11UnorderedAccessView,
        /// Chroma UAV over `stream1_nv12` (`R8G8_UNORM`).
        s1_uav_uv: ID3D11UnorderedAccessView,
    }

    /// Zero-copy D3D11 compute-shader pipeline running directly in GPU VRAM.
    ///
    /// Holds the compiled compute shaders, the mapped-on-demand constant buffer and lazily
    /// allocated output targets for the last used frame size. All members are COM interfaces
    /// bound to the device and context passed to [`Self::new`].
    pub struct D3D11ColorSpaceConverter {
        /// Device that created every resource owned by this converter.
        device: ID3D11Device,
        /// Immediate context used for mapping, dispatch and unbinding.
        context: ID3D11DeviceContext,
        /// Compiled `cs_5_0` shader from [`BGRA_TO_YUV444_HLSL`].
        cs_yuv444: ID3D11ComputeShader,
        /// Compiled `cs_5_0` shader from [`BGRA_TO_DUAL_NV12_HLSL`].
        cs_dual_nv12: ID3D11ComputeShader,
        /// Dynamic constant buffer holding [`ConvertParamsCb`].
        params_cb: ID3D11Buffer,
        /// Cached YUV 4:4:4 targets for the last converted size, if any.
        yuv444_targets: Option<Yuv444GpuTargets>,
        /// Cached Dual-NV12 targets for the last converted size, if any.
        dual_nv12_targets: Option<DualNv12GpuTargets>,
    }

    impl D3D11ColorSpaceConverter {
        /// Compiles both embedded HLSL shaders and creates the constant buffer.
        ///
        /// Output targets are allocated lazily by the first `dispatch_*` call for a frame size.
        ///
        /// # Errors
        ///
        /// Returns [`ShaderError::HlslCompile`] if `D3DCompile` fails and
        /// [`ShaderError::D3d11`] if shader or constant-buffer creation fails.
        pub fn new(device: ID3D11Device, context: ID3D11DeviceContext) -> Result<Self, ShaderError> {
            let yuv444_blob = compile_hlsl_cs(BGRA_TO_YUV444_HLSL, "bgra_to_yuv444.hlsl")?;
            let dual_blob = compile_hlsl_cs(BGRA_TO_DUAL_NV12_HLSL, "bgra_to_dual_nv12.hlsl")?;

            // SAFETY: The blob was compiled in this function and `GetBufferPointer`/`GetBufferSize`
            // describe its valid byte range for the duration of `CreateComputeShader`.
            let cs_yuv444 = unsafe {
                let mut shader = None;
                let bytecode = std::slice::from_raw_parts(
                    yuv444_blob.GetBufferPointer() as *const u8,
                    yuv444_blob.GetBufferSize(),
                );
                device
                    .CreateComputeShader(bytecode, None, Some(&mut shader))
                    .map_err(|e| ShaderError::D3d11(format!("CreateComputeShader yuv444: {e}")))?;
                shader.ok_or_else(|| ShaderError::D3d11("null yuv444 compute shader".into()))?
            };

            // SAFETY: Same as above for the Dual-NV12 bytecode blob.
            let cs_dual_nv12 = unsafe {
                let mut shader = None;
                let bytecode = std::slice::from_raw_parts(
                    dual_blob.GetBufferPointer() as *const u8,
                    dual_blob.GetBufferSize(),
                );
                device
                    .CreateComputeShader(bytecode, None, Some(&mut shader))
                    .map_err(|e| {
                        ShaderError::D3d11(format!("CreateComputeShader dual_nv12: {e}"))
                    })?;
                shader.ok_or_else(|| ShaderError::D3d11("null dual_nv12 compute shader".into()))?
            };

            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<ConvertParamsCb>() as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: 0,
                StructureByteStride: 0,
            };
            // SAFETY: `cb_desc` is fully initialized and the device outlives the buffer.
            let params_cb = unsafe {
                let mut buf = None;
                device
                    .CreateBuffer(&cb_desc, None, Some(&mut buf))
                    .map_err(|e| ShaderError::D3d11(format!("CreateBuffer params_cb: {e}")))?;
                buf.ok_or_else(|| ShaderError::D3d11("null params constant buffer".into()))?
            };

            Ok(Self {
                device,
                context,
                cs_yuv444,
                cs_dual_nv12,
                params_cb,
                yuv444_targets: None,
                dual_nv12_targets: None,
            })
        }

        /// Uploads width, height and flags into the constant buffer with write-discard mapping.
        ///
        /// # Errors
        ///
        /// Returns [`ShaderError::D3d11`] if `Map` fails.
        fn update_params(&self, width: u32, height: u32, flags: u32) -> Result<(), ShaderError> {
            // SAFETY: `params_cb` is a dynamic, CPU-writable constant buffer sized for
            // `ConvertParamsCb`; `pData` is writable until `Unmap`.
            unsafe {
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(&self.params_cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                    .map_err(|e| ShaderError::D3d11(format!("Map params_cb: {e}")))?;
                let dst = mapped.pData as *mut ConvertParamsCb;
                *dst = ConvertParamsCb {
                    src_width: width,
                    src_height: height,
                    flags,
                    reserved: 0,
                };
                self.context.Unmap(&self.params_cb, 0);
            }
            Ok(())
        }

        /// Creates a single-mip 2D SRV over `src_tex` described as `B8G8R8A8_UNORM`.
        ///
        /// # Errors
        ///
        /// Returns [`ShaderError::D3d11`] if the view cannot be created.
        fn create_bgra_srv(
            &self,
            src_tex: &ID3D11Texture2D,
        ) -> Result<ID3D11ShaderResourceView, ShaderError> {
            let mut srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            srv_desc.Anonymous.Texture2D.MipLevels = 1;
            srv_desc.Anonymous.Texture2D.MostDetailedMip = 0;

            // SAFETY: `srv_desc` is initialized for a 2D texture view and `src_tex` stays alive
            // for the call.
            unsafe {
                let mut srv = None;
                self.device
                    .CreateShaderResourceView(src_tex, Some(&srv_desc), Some(&mut srv))
                    .map_err(|e| ShaderError::D3d11(format!("CreateShaderResourceView: {e}")))?;
                srv.ok_or_else(|| ShaderError::D3d11("null SRV".into()))
            }
        }

        /// Allocates the three `R8_UNORM` plane textures and UAVs unless already cached at
        /// `width` x `height`; recreates them when the size changed.
        ///
        /// # Errors
        ///
        /// Returns [`ShaderError::D3d11`] if texture or UAV creation fails.
        fn ensure_yuv444_targets(&mut self, width: u32, height: u32) -> Result<(), ShaderError> {
            let needs_alloc = match &self.yuv444_targets {
                Some(t) => t.width != width || t.height != height,
                None => true,
            };
            if !needs_alloc {
                return Ok(());
            }

            let make_plane = || -> Result<(ID3D11Texture2D, ID3D11UnorderedAccessView), ShaderError> {
                let tex_desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_R8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_UNORDERED_ACCESS.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut uav_desc = D3D11_UNORDERED_ACCESS_VIEW_DESC {
                    Format: DXGI_FORMAT_R8_UNORM,
                    ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                };
                uav_desc.Anonymous.Texture2D.MipSlice = 0;

                // SAFETY: Descriptors are fully initialized; the created texture is kept alongside
                // its UAV in the returned tuple so the view never outlives the resource.
                unsafe {
                    let mut tex = None;
                    self.device
                        .CreateTexture2D(&tex_desc, None, Some(&mut tex))
                        .map_err(|e| ShaderError::D3d11(format!("CreateTexture2D R8: {e}")))?;
                    let tex = tex.ok_or_else(|| ShaderError::D3d11("null R8 texture".into()))?;
                    let mut uav = None;
                    self.device
                        .CreateUnorderedAccessView(&tex, Some(&uav_desc), Some(&mut uav))
                        .map_err(|e| ShaderError::D3d11(format!("CreateUAV R8: {e}")))?;
                    let uav = uav.ok_or_else(|| ShaderError::D3d11("null R8 UAV".into()))?;
                    Ok((tex, uav))
                }
            };

            let (tex_y, uav_y) = make_plane()?;
            let (tex_u, uav_u) = make_plane()?;
            let (tex_v, uav_v) = make_plane()?;

            self.yuv444_targets = Some(Yuv444GpuTargets {
                width,
                height,
                tex_y,
                tex_u,
                tex_v,
                uav_y,
                uav_u,
                uav_v,
            });
            Ok(())
        }

        /// Allocates the two NV12 stream textures and their luma/chroma UAVs unless already cached
        /// at the even-aligned `width` x `height`; recreates them when the aligned size changed.
        ///
        /// # Errors
        ///
        /// Returns [`ShaderError::D3d11`] if texture or UAV creation fails.
        fn ensure_dual_nv12_targets(&mut self, width: u32, height: u32) -> Result<(), ShaderError> {
            // NV12 requires even dimensions; round up so odd capture sizes still fit the view.
            let aligned_w = (width + 1) & !1;
            let aligned_h = (height + 1) & !1;
            let needs_alloc = match &self.dual_nv12_targets {
                Some(t) => t.width != aligned_w || t.height != aligned_h,
                None => true,
            };
            if !needs_alloc {
                return Ok(());
            }

            let make_nv12 = || -> Result<
                (
                    ID3D11Texture2D,
                    ID3D11UnorderedAccessView,
                    ID3D11UnorderedAccessView,
                ),
                ShaderError,
            > {
                let tex_desc = D3D11_TEXTURE2D_DESC {
                    Width: aligned_w,
                    Height: aligned_h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_UNORDERED_ACCESS.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };

                let mut uav_y_desc = D3D11_UNORDERED_ACCESS_VIEW_DESC {
                    Format: DXGI_FORMAT_R8_UNORM,
                    ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                };
                uav_y_desc.Anonymous.Texture2D.MipSlice = 0;

                let mut uav_uv_desc = D3D11_UNORDERED_ACCESS_VIEW_DESC {
                    Format: DXGI_FORMAT_R8G8_UNORM,
                    ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                };
                uav_uv_desc.Anonymous.Texture2D.MipSlice = 0;

                // SAFETY: Descriptors are fully initialized; both UAVs keep the created texture
                // alive through the returned tuple.
                unsafe {
                    let mut tex = None;
                    self.device
                        .CreateTexture2D(&tex_desc, None, Some(&mut tex))
                        .map_err(|e| ShaderError::D3d11(format!("CreateTexture2D NV12: {e}")))?;
                    let tex = tex.ok_or_else(|| ShaderError::D3d11("null NV12 texture".into()))?;

                    let mut uav_y = None;
                    self.device
                        .CreateUnorderedAccessView(&tex, Some(&uav_y_desc), Some(&mut uav_y))
                        .map_err(|e| ShaderError::D3d11(format!("CreateUAV NV12 Y: {e}")))?;
                    let uav_y = uav_y.ok_or_else(|| ShaderError::D3d11("null NV12 Y UAV".into()))?;

                    let mut uav_uv = None;
                    self.device
                        .CreateUnorderedAccessView(&tex, Some(&uav_uv_desc), Some(&mut uav_uv))
                        .map_err(|e| ShaderError::D3d11(format!("CreateUAV NV12 UV: {e}")))?;
                    let uav_uv =
                        uav_uv.ok_or_else(|| ShaderError::D3d11("null NV12 UV UAV".into()))?;

                    Ok((tex, uav_y, uav_uv))
                }
            };

            let (stream0_nv12, s0_uav_y, s0_uav_uv) = make_nv12()?;
            let (stream1_nv12, s1_uav_y, s1_uav_uv) = make_nv12()?;

            self.dual_nv12_targets = Some(DualNv12GpuTargets {
                width: aligned_w,
                height: aligned_h,
                stream0_nv12,
                stream1_nv12,
                s0_uav_y,
                s0_uav_uv,
                s1_uav_y,
                s1_uav_uv,
            });
            Ok(())
        }

        /// Executes zero-copy VRAM conversion `BGRA8 -> Planar YUV 4:4:4`.
        ///
        /// Ensures targets for `width` x `height`, uploads both dimensions to the constant buffer,
        /// binds the source SRV to `t0` and the three plane UAVs to `u0..u2`, then dispatches
        /// `ceil(width / 16)` x `ceil(height / 16)` groups of the shader's 16x16 threads. Views
        /// are unbound before returning so the encoder can use the textures without hazards.
        ///
        /// # Errors
        ///
        /// Returns [`ShaderError::D3d11`] if target allocation, the constant-buffer upload or SRV
        /// creation fails.
        pub fn dispatch_bgra_to_yuv444(
            &mut self,
            src_tex: &ID3D11Texture2D,
            width: u32,
            height: u32,
        ) -> Result<&Yuv444GpuTargets, ShaderError> {
            self.ensure_yuv444_targets(width, height)?;
            self.update_params(width, height, 0)?;
            let srv = self.create_bgra_srv(src_tex)?;
            let targets = self.yuv444_targets.as_ref().expect("allocated above");

            // SAFETY: Every bound resource is owned by `self` and stays alive until the matching
            // unbind calls below; the dispatch reads only within the texture bounds.
            unsafe {
                self.context.CSSetShader(&self.cs_yuv444, None);
                self.context
                    .CSSetConstantBuffers(0, Some(&[Some(self.params_cb.clone())]));
                self.context.CSSetShaderResources(0, Some(&[Some(srv)]));
                self.context.CSSetUnorderedAccessViews(
                    0,
                    3,
                    Some(
                        [
                            Some(targets.uav_y.clone()),
                            Some(targets.uav_u.clone()),
                            Some(targets.uav_v.clone()),
                        ]
                        .as_ptr(),
                    ),
                    None,
                );
                self.context
                    .Dispatch(width.div_ceil(16), height.div_ceil(16), 1);

                // Unbind SRV/UAVs so subsequent NVENC map calls never encounter D3D11 resource hazards.
                let null_srvs: [Option<ID3D11ShaderResourceView>; 1] = [None];
                let null_uavs: [Option<ID3D11UnorderedAccessView>; 3] = [None, None, None];
                self.context.CSSetShaderResources(0, Some(&null_srvs));
                self.context
                    .CSSetUnorderedAccessViews(0, 3, Some(null_uavs.as_ptr()), None);
            }

            Ok(targets)
        }

        /// Executes zero-copy VRAM conversion `BGRA8 -> Dual-NV12` for universal 4:4:4 streaming.
        ///
        /// One thread handles one 2x2 pixel block, so the dispatch covers
        /// `ceil(ceil(width / 2) / 16)` x `ceil(ceil(height / 2) / 16)` thread groups; the shader
        /// clamps edge pixels to the last valid column and row. Stream 0 and Stream 1 luma/chroma
        /// UAVs are bound to `u0..u3` and unbound again before returning.
        ///
        /// # Errors
        ///
        /// Returns [`ShaderError::D3d11`] if target allocation, the constant-buffer upload or SRV
        /// creation fails.
        pub fn dispatch_bgra_to_dual_nv12(
            &mut self,
            src_tex: &ID3D11Texture2D,
            width: u32,
            height: u32,
        ) -> Result<&DualNv12GpuTargets, ShaderError> {
            self.ensure_dual_nv12_targets(width, height)?;
            self.update_params(width, height, 0)?;
            let srv = self.create_bgra_srv(src_tex)?;
            let targets = self.dual_nv12_targets.as_ref().expect("allocated above");

            // SAFETY: Every bound resource is owned by `self` and stays alive until the matching
            // unbind calls below; the dispatch reads and writes only within the aligned textures.
            unsafe {
                self.context.CSSetShader(&self.cs_dual_nv12, None);
                self.context
                    .CSSetConstantBuffers(0, Some(&[Some(self.params_cb.clone())]));
                self.context.CSSetShaderResources(0, Some(&[Some(srv)]));
                self.context.CSSetUnorderedAccessViews(
                    0,
                    4,
                    Some(
                        [
                            Some(targets.s0_uav_y.clone()),
                            Some(targets.s0_uav_uv.clone()),
                            Some(targets.s1_uav_y.clone()),
                            Some(targets.s1_uav_uv.clone()),
                        ]
                        .as_ptr(),
                    ),
                    None,
                );
                let blocks_x = width.div_ceil(2);
                let blocks_y = height.div_ceil(2);
                self.context
                    .Dispatch(blocks_x.div_ceil(16), blocks_y.div_ceil(16), 1);

                let null_srvs: [Option<ID3D11ShaderResourceView>; 1] = [None];
                let null_uavs: [Option<ID3D11UnorderedAccessView>; 4] = [None, None, None, None];
                self.context.CSSetShaderResources(0, Some(&null_srvs));
                self.context
                    .CSSetUnorderedAccessViews(0, 4, Some(null_uavs.as_ptr()), None);
            }

            Ok(targets)
        }
    }

    /// Compiles HLSL source as entry point `main` for profile `cs_5_0` with full optimization.
    ///
    /// The returned blob owns the bytecode later passed to `CreateComputeShader`. On failure,
    /// the compiler's error blob text (when present) becomes the
    /// [`ShaderError::HlslCompile`] message.
    fn compile_hlsl_cs(source: &str, name: &str) -> Result<ID3DBlob, ShaderError> {
        let mut code_blob: Option<ID3DBlob> = None;
        let mut err_blob: Option<ID3DBlob> = None;
        let name_c = std::ffi::CString::new(name)
            .map_err(|_| ShaderError::HlslCompile("invalid shader name".into()))?;
        let entry_c = std::ffi::CString::new("main").expect("valid cstr");
        let target_c = std::ffi::CString::new("cs_5_0").expect("valid cstr");

        // SAFETY: `source` is valid for `source.len()` bytes; the name, entry-point and target
        // strings are NUL-terminated and outlive the call; output blobs are COM-owned.
        let hr = unsafe {
            D3DCompile(
                source.as_ptr() as *const c_void,
                source.len(),
                PCSTR(name_c.as_ptr() as *const u8),
                None,
                None,
                PCSTR(entry_c.as_ptr() as *const u8),
                PCSTR(target_c.as_ptr() as *const u8),
                D3DCOMPILE_OPTIMIZATION_LEVEL3,
                0,
                &mut code_blob,
                Some(&mut err_blob),
            )
        };

        if let Err(err) = hr {
            // SAFETY: `err_blob` owns its buffer until dropped; the slice is only read while
            // building the `String` inside the closure.
            let detail = err_blob
                .map(|blob| unsafe {
                    let bytes = std::slice::from_raw_parts(
                        blob.GetBufferPointer() as *const u8,
                        blob.GetBufferSize(),
                    );
                    String::from_utf8_lossy(bytes).trim().to_string()
                })
                .unwrap_or_else(|| err.to_string());
            return Err(ShaderError::HlslCompile(detail));
        }

        code_blob.ok_or_else(|| ShaderError::HlslCompile("D3DCompile returned null blob".into()))
    }
}
