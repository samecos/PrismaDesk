//! D3D11 HLSL Compute Shader compiler/dispatcher and cross-platform BT.709 4:4:4 & Dual-NV12
//! mathematical reference implementation.

use thiserror::Error;

/// Embedded production HLSL Compute Shader converting BGRA8 -> Planar YUV 4:4:4 (BT.709 Full Range).
pub const BGRA_TO_YUV444_HLSL: &str = include_str!("../shaders/bgra_to_yuv444.hlsl");

/// Embedded production HLSL Compute Shader converting BGRA8 -> Dual-NV12 chroma-split 4:4:4.
pub const BGRA_TO_DUAL_NV12_HLSL: &str = include_str!("../shaders/bgra_to_dual_nv12.hlsl");

// Exact ITU-R BT.709 full-range coefficients matching the HLSL compute shaders.
pub const BT709_KR: f64 = 0.2126;
pub const BT709_KG: f64 = 0.7152;
pub const BT709_KB: f64 = 0.0722;

#[derive(Debug, Error)]
pub enum ShaderError {
    #[error("invalid frame dimensions: {width}x{height} ({reason})")]
    InvalidDimensions {
        width: usize,
        height: usize,
        reason: String,
    },
    #[error("input buffer length mismatch: expected {expected}, got {actual}")]
    BufferLengthMismatch { expected: usize, actual: usize },
    #[error("HLSL compilation failed: {0}")]
    HlslCompile(String),
    #[error("D3D11 GPU error: {0}")]
    D3d11(String),
}

/// Planar full-resolution YUV 4:4:4 frame (BT.709 full range `[0, 255]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Yuv444Planes {
    pub width: usize,
    pub height: usize,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

/// Standard NV12 surface (`Y` full-resolution + interleaved `UV` half-width x half-height).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nv12Surface {
    pub width: usize,
    pub height: usize,
    pub y: Vec<u8>,
    /// Interleaved `(U, V)` pairs, length `2 * (width/2) * (height/2)`.
    pub uv: Vec<u8>,
}

/// Dual-NV12 chroma-split frame carrying exact 4:4:4 information across two 4:2:0 NV12 streams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DualNv12Frames {
    pub width: usize,
    pub height: usize,
    /// Primary NV12 stream (`Y` full res + top-left even `U00, V00`).
    pub stream0: Nv12Surface,
    /// Auxiliary NV12 stream (`Y` packs `U10, V10, U01, V01`; `UV` packs `U11, V11`).
    pub stream1: Nv12Surface,
}

#[inline]
fn clamp_u8(val: f64) -> u8 {
    val.clamp(0.0, 255.0).round() as u8
}

/// Exact BT.709 full-range RGB8 -> YUV8 conversion matching `bgra_to_yuv444.hlsl`.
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

/// Exact BT.709 full-range YUV8 -> RGB8 inverse conversion.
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

/// CPU reference implementation of `shaders/bgra_to_yuv444.hlsl` for cross-platform accuracy tests.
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

/// Inverse CPU reference converting planar YUV 4:4:4 (BT.709 full range) back to BGRA8.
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
/// Requires even width and height (matching NV12 2x2 block layout).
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

/// Client-side Dual-NV12 reconstruction reference (unpacks Stream 0 + Stream 1 back to full 4:4:4 BGRA8).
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

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct ConvertParamsCb {
        src_width: u32,
        src_height: u32,
        flags: u32,
        reserved: u32,
    }

    /// Persistent VRAM output surfaces for planar YUV 4:4:4 NVENC input.
    pub struct Yuv444GpuTargets {
        pub width: u32,
        pub height: u32,
        pub tex_y: ID3D11Texture2D,
        pub tex_u: ID3D11Texture2D,
        pub tex_v: ID3D11Texture2D,
        uav_y: ID3D11UnorderedAccessView,
        uav_u: ID3D11UnorderedAccessView,
        uav_v: ID3D11UnorderedAccessView,
    }

    /// Persistent VRAM output surfaces for Dual-NV12 chroma-split encoding.
    pub struct DualNv12GpuTargets {
        pub width: u32,
        pub height: u32,
        pub stream0_nv12: ID3D11Texture2D,
        pub stream1_nv12: ID3D11Texture2D,
        s0_uav_y: ID3D11UnorderedAccessView,
        s0_uav_uv: ID3D11UnorderedAccessView,
        s1_uav_y: ID3D11UnorderedAccessView,
        s1_uav_uv: ID3D11UnorderedAccessView,
    }

    /// Zero-copy D3D11 Compute Shader pipeline running directly in GPU VRAM.
    pub struct D3D11ColorSpaceConverter {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        cs_yuv444: ID3D11ComputeShader,
        cs_dual_nv12: ID3D11ComputeShader,
        params_cb: ID3D11Buffer,
        yuv444_targets: Option<Yuv444GpuTargets>,
        dual_nv12_targets: Option<DualNv12GpuTargets>,
    }

    impl D3D11ColorSpaceConverter {
        pub fn new(device: ID3D11Device, context: ID3D11DeviceContext) -> Result<Self, ShaderError> {
            let yuv444_blob = compile_hlsl_cs(BGRA_TO_YUV444_HLSL, "bgra_to_yuv444.hlsl")?;
            let dual_blob = compile_hlsl_cs(BGRA_TO_DUAL_NV12_HLSL, "bgra_to_dual_nv12.hlsl")?;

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

        fn update_params(&self, width: u32, height: u32, flags: u32) -> Result<(), ShaderError> {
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

            unsafe {
                let mut srv = None;
                self.device
                    .CreateShaderResourceView(src_tex, Some(&srv_desc), Some(&mut srv))
                    .map_err(|e| ShaderError::D3d11(format!("CreateShaderResourceView: {e}")))?;
                srv.ok_or_else(|| ShaderError::D3d11("null SRV".into()))
            }
        }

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

        fn ensure_dual_nv12_targets(&mut self, width: u32, height: u32) -> Result<(), ShaderError> {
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

    fn compile_hlsl_cs(source: &str, name: &str) -> Result<ID3DBlob, ShaderError> {
        let mut code_blob: Option<ID3DBlob> = None;
        let mut err_blob: Option<ID3DBlob> = None;
        let name_c = std::ffi::CString::new(name)
            .map_err(|_| ShaderError::HlslCompile("invalid shader name".into()))?;
        let entry_c = std::ffi::CString::new("main").expect("valid cstr");
        let target_c = std::ffi::CString::new("cs_5_0").expect("valid cstr");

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
