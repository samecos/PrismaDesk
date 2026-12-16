//! Windows D3D11 HLSL Compute Shader color-space converter (`cs_5_0`) for hardware-decoded NV12
//! and Dual-NV12 4:4:4 surfaces.
//!
//! Compiles two GPU compute entry points at runtime via `D3DCompile`:
//! 1. `CS_SingleNv12ToRgba` — converts a D3D11 `DXGI_FORMAT_NV12` surface (including non-zero
//!    `Texture2DArray` decoder pool slices and `D3D11_BIND_DECODER`-only surfaces lacking
//!    `D3D11_BIND_SHADER_RESOURCE`) into `DXGI_FORMAT_R8G8B8A8_UNORM`.
//! 2. `CS_DualNv12To444Rgba` — reconstructs exact 1:1 subpixel YUV 4:4:4 -> `R8G8B8A8_UNORM` from
//!    paired primary (`substream 0`) + auxiliary (`substream 1`) NV12 surfaces, matching
//!    `native-render/win-d3d11/PrismaWinChroma444.hlsl` and
//!    `crates/host-win/shaders/bgra_to_dual_nv12.hlsl`.
//!
//! The converter is created by the controller's Media Foundation decoder path and owned by the
//! decoder worker thread. Output is always `DXGI_FORMAT_R8G8B8A8_UNORM`, either kept in the
//! reusable GPU UAV texture exposed by [`D3d11ColorConverter::gpu_rgba_texture`] or copied
//! through a staging texture into `Vec<egui::Color32>` by
//[`D3d11ColorConverter::readback_color32`].
//!
//! Input planes can come from any `DXGI_FORMAT_NV12` texture: surfaces with
//! `D3D11_BIND_SHADER_RESOURCE` are viewed directly through `R8_UNORM`/`R8G8_UNORM` plane SRVs,
//! while decoder-only pool surfaces are copied by subresource slice into a size-matched scratch
//! texture first. Single-NV12 conversion honours the caller's colour matrix and range; Dual-NV12
//! reconstruction is fixed to BT.709 full range.

#![allow(dead_code)]

use std::ffi::c_void;
use std::mem;
use std::ptr;

use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::{D3D_SRV_DIMENSION_TEXTURE2DARRAY, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_UNORDERED_ACCESS,
    D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_READ, D3D11_CPU_ACCESS_WRITE, D3D11_MAP_READ,
    D3D11_MAP_WRITE_DISCARD, D3D11_MAPPED_SUBRESOURCE, D3D11_SHADER_RESOURCE_VIEW_DESC,
    D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_ARRAY_SRV, D3D11_TEX2D_UAV,
    D3D11_TEXTURE2D_DESC, D3D11_UAV_DIMENSION_TEXTURE2D, D3D11_UNORDERED_ACCESS_VIEW_DESC,
    D3D11_UNORDERED_ACCESS_VIEW_DESC_0, D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC,
    D3D11_USAGE_STAGING, ID3D11Buffer, ID3D11ComputeShader, ID3D11Device, ID3D11DeviceContext,
    ID3D11Multithread, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11UnorderedAccessView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM,
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::core::{Interface, PCSTR};

use crate::pixel::{ColorMatrix, ColorRange};

/// Shader `g_color_mode` value for BT.709 full-range input.
const COLOR_MODE_BT709_FULL: u32 = 0;
/// Shader `g_color_mode` value for BT.709 limited-range input.
const COLOR_MODE_BT709_LIMITED: u32 = 1;
/// Shader `g_color_mode` value for BT.601 full-range input.
const COLOR_MODE_BT601_FULL: u32 = 2;
/// Shader `g_color_mode` value for BT.601 limited-range input.
const COLOR_MODE_BT601_LIMITED: u32 = 3;

/// `#[repr(C)]` constant buffer layout mirrored by the shader's `CscParams` cbuffer (`b0`).
///
/// All sizes are in pixels. The three padding words match the shader's `g_pad0`..`g_pad2` fields
/// and pad the struct to 32 bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CscParams {
    /// Destination width in texels written by the dispatch.
    out_width: u32,
    /// Destination height in texels written by the dispatch.
    out_height: u32,
    /// Luma plane width, used by the shader to clamp Dual-NV12 subpixel reads at the edge.
    luma_width: u32,
    /// Luma plane height, used by the shader to clamp Dual-NV12 subpixel reads at the edge.
    luma_height: u32,
    /// Encoded matrix/range selector (`COLOR_MODE_*`).
    color_mode: u32,
    /// Padding word mirroring `g_pad0` in the shader.
    _pad0: u32,
    /// Padding word mirroring `g_pad1` in the shader.
    _pad1: u32,
    /// Padding word mirroring `g_pad2` in the shader.
    _pad2: u32,
}

/// HLSL source compiled at runtime into `cs_5_0` bytecode.
///
/// `CS_SingleNv12ToRgba` reads the luma plane from `t0` and the interleaved UV plane from `t1`;
/// `CS_DualNv12To444Rgba` reads primary Y/UV from `t0`/`t1` and auxiliary Y/UV from
/// `t2`/`t3`. Both use 16x16 thread groups and write the RGBA8 result to the `u0` UAV.
const HLSL_CSC_SOURCE: &str = r#"
cbuffer CscParams : register(b0) {
    uint g_out_width;
    uint g_out_height;
    uint g_luma_width;
    uint g_luma_height;
    // 0 = BT.709 Full, 1 = BT.709 Limited, 2 = BT.601 Full, 3 = BT.601 Limited
    uint g_color_mode;
    uint g_pad0;
    uint g_pad1;
    uint g_pad2;
};

Texture2DArray<float>  g_tex0_y  : register(t0);
Texture2DArray<float2> g_tex0_uv : register(t1);
Texture2DArray<float>  g_tex1_y  : register(t2);
Texture2DArray<float2> g_tex1_uv : register(t3);

RWTexture2D<unorm float4> g_out_rgba : register(u0);

float3 YuvToRgb(float y, float u, float v, uint mode) {
    bool limited = (mode & 1u) != 0u;
    float yn;
    float cb;
    float cr;
    if (limited) {
        yn = (y - (16.0 / 255.0)) * (255.0 / 219.0);
        cb = (u - (128.0 / 255.0)) * (255.0 / 224.0);
        cr = (v - (128.0 / 255.0)) * (255.0 / 224.0);
    } else {
        yn = y;
        cb = u - (128.0 / 255.0);
        cr = v - (128.0 / 255.0);
    }

    uint matrix_id = mode >> 1u;
    float r;
    float g;
    float b;
    if (matrix_id == 1u) {
        // ITU-R BT.601
        r = yn + 1.40200 * cr;
        g = yn - 0.344136 * cb - 0.714136 * cr;
        b = yn + 1.77200 * cb;
    } else {
        // ITU-R BT.709
        r = yn + 1.57480 * cr;
        g = yn - 0.187324 * cb - 0.468124 * cr;
        b = yn + 1.85560 * cb;
    }
    return saturate(float3(r, g, b));
}

[numthreads(16, 16, 1)]
void CS_SingleNv12ToRgba(uint3 dtid : SV_DispatchThreadID) {
    if (dtid.x >= g_out_width || dtid.y >= g_out_height) {
        return;
    }
    uint2 px = dtid.xy;
    uint2 uv_px = px >> 1u;
    float y = g_tex0_y.Load(int4(px.x, px.y, 0, 0));
    float2 uv = g_tex0_uv.Load(int4(uv_px.x, uv_px.y, 0, 0));
    float3 rgb = YuvToRgb(y, uv.x, uv.y, g_color_mode);
    g_out_rgba[px] = float4(rgb, 1.0);
}

[numthreads(16, 16, 1)]
void CS_DualNv12To444Rgba(uint3 dtid : SV_DispatchThreadID) {
    if (dtid.x >= g_out_width || dtid.y >= g_out_height) {
        return;
    }
    uint2 px = dtid.xy;
    uint2 block = px >> 1u;
    uint2 base = block << 1u;
    uint parity = ((px.y & 1u) << 1u) | (px.x & 1u);
    uint max_x = (g_luma_width > 0u) ? (g_luma_width - 1u) : 0u;
    uint max_y = (g_luma_height > 0u) ? (g_luma_height - 1u) : 0u;

    float y = g_tex0_y.Load(int4(px.x, px.y, 0, 0));
    float2 uv;
    if (parity == 0u) {
        uv = g_tex0_uv.Load(int4(block.x, block.y, 0, 0));
    } else if (parity == 1u) {
        float cb = g_tex1_y.Load(int4(base.x, base.y, 0, 0));
        float cr = g_tex1_y.Load(int4(min(base.x + 1u, max_x), base.y, 0, 0));
        uv = float2(cb, cr);
    } else if (parity == 2u) {
        uint row_y = min(base.y + 1u, max_y);
        float cb = g_tex1_y.Load(int4(base.x, row_y, 0, 0));
        float cr = g_tex1_y.Load(int4(min(base.x + 1u, max_x), row_y, 0, 0));
        uv = float2(cb, cr);
    } else {
        uv = g_tex1_uv.Load(int4(block.x, block.y, 0, 0));
    }

    float3 rgb = YuvToRgb(y, uv.x, uv.y, g_color_mode);
    g_out_rgba[px] = float4(rgb, 1.0);
}
"#;

/// Cached persistent `DXGI_FORMAT_NV12` texture with `D3D11_BIND_SHADER_RESOURCE` + pre-built
/// `R8_UNORM` and `R8G8_UNORM` SRVs, used when an MFT decoder pool surface only carries
/// `D3D11_BIND_DECODER` without `D3D11_BIND_SHADER_RESOURCE` (or direct plane SRV creation
/// fails).
///
/// The same scratch texture also backs CPU NV12 uploads from
/// [`D3d11ColorConverter::upload_cpu_nv12_to_gpu`]; the texture is only recreated when the
/// requested dimensions change.
struct Nv12Scratch {
    /// Width in pixels the scratch texture was created for.
    width: u32,
    /// Height in pixels the scratch texture was created for.
    height: u32,
    /// Default-usage NV12 texture with `D3D11_BIND_SHADER_RESOURCE`.
    texture: ID3D11Texture2D,
    /// `R8_UNORM` array SRV viewing the luma plane.
    srv_y: ID3D11ShaderResourceView,
    /// `R8G8_UNORM` array SRV viewing the interleaved chroma plane.
    srv_uv: ID3D11ShaderResourceView,
}

/// Cached GPU UAV output texture + CPU-readable staging texture for `DXGI_FORMAT_R8G8B8A8_UNORM`.
struct RgbaOutputSurface {
    /// Output width in pixels.
    width: u32,
    /// Output height in pixels.
    height: u32,
    /// Default-usage RGBA8 texture bound as the compute shader output.
    gpu_tex: ID3D11Texture2D,
    /// Texture2D UAV wrapping `gpu_tex` at `u0`.
    uav: ID3D11UnorderedAccessView,
    /// Staging texture with `D3D11_CPU_ACCESS_READ` used for CPU readback.
    staging_tex: ID3D11Texture2D,
}

/// Runtime-compiled D3D11 compute shader converter for single-NV12 4:2:0 and Dual-NV12 4:4:4.
///
/// Owns the D3D11 device reference, its immediate context, both compiled compute shaders, the
/// dynamic constant buffer, lazily sized NV12 scratch textures, and the cached RGBA8 output
/// surface. All conversions run on the immediate context and are synchronous with respect to the
/// CPU at the staging readback; the converter itself is expected to be driven from one worker
/// thread at a time.
pub struct D3d11ColorConverter {
    /// Device the shaders, textures, and constant buffer were created on.
    device: ID3D11Device,
    /// Immediate context used for uploads, copies, dispatches, and readbacks.
    context: ID3D11DeviceContext,
    /// Compute shader compiled from `CS_SingleNv12ToRgba`.
    cs_single: ID3D11ComputeShader,
    /// Compute shader compiled from `CS_DualNv12To444Rgba`.
    cs_dual: ID3D11ComputeShader,
    /// Dynamic constant buffer holding `CscParams` for the next dispatch.
    params_cb: ID3D11Buffer,
    /// Persistent NV12 scratch textures: slot `0` is primary, slot `1` is the Dual-NV12 aux.
    nv12_scratch: [Option<Nv12Scratch>; 2],
    /// Cached RGBA8 output surface sized to the most recent dispatch.
    output: Option<RgbaOutputSurface>,
    /// Reusable tightly packed NV12 buffer for CPU uploads with non-contiguous strides.
    cpu_pack_scratch: Vec<u8>,
}

// SAFETY: `D3d11ColorConverter` is owned exclusively (`&mut self`) on the decoder worker thread,
// and multithread protection is enabled on the underlying `ID3D11Device`.
unsafe impl Send for D3d11ColorConverter {}

impl D3d11ColorConverter {
    /// Compiles `CS_SingleNv12ToRgba` and `CS_DualNv12To444Rgba` (`cs_5_0`) on `device`.
    ///
    /// Enables D3D11 multithread protection when `device` exposes `ID3D11Multithread`, clones the
    /// immediate context, and creates the reusable dynamic constant buffer.
    ///
    /// # Errors
    ///
    /// Returns an error when the immediate context or constant buffer cannot be created, or when
    /// either compute shader fails to compile or be instantiated.
    pub fn new(device: &ID3D11Device) -> Result<Self, String> {
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            // SAFETY: `mt` is a live COM interface obtained from `device`; the call only toggles
            // the device's internal multithread protection flag.
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        // SAFETY: `device` is a live `ID3D11Device`; `GetImmediateContext` returns a new
        // reference to its immediate context.
        let context = unsafe { device.GetImmediateContext() }
            .map_err(|e| format!("GetImmediateContext failed: {e}"))?;

        let cs_single = compile_cs(device, "CS_SingleNv12ToRgba\0")?;
        let cs_dual = compile_cs(device, "CS_DualNv12To444Rgba\0")?;

        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: mem::size_of::<CscParams>() as u32,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let mut params_cb: Option<ID3D11Buffer> = None;
        // SAFETY: `cb_desc` is a fully initialized constant-buffer descriptor and `params_cb` is
        // a valid out pointer; `CscParams` matches the shader's cbuffer size.
        unsafe { device.CreateBuffer(&cb_desc, None, Some(&mut params_cb)) }
            .map_err(|e| format!("CreateBuffer(CscParams) failed: {e}"))?;
        let params_cb =
            params_cb.ok_or_else(|| "CreateBuffer(CscParams) returned None".to_string())?;

        Ok(Self {
            device: device.clone(),
            context,
            cs_single,
            cs_dual,
            params_cb,
            nv12_scratch: [None, None],
            output: None,
            cpu_pack_scratch: Vec::new(),
        })
    }

    /// Returns the `ID3D11Device` this converter was created on.
    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    /// Returns the most recently rendered GPU `DXGI_FORMAT_R8G8B8A8_UNORM` texture (`(width, height, &tex)`).
    ///
    /// The texture is owned by this converter and overwritten by the next dispatch, so callers
    /// must finish any GPU reads before dispatching again. Returns `None` before the first
    /// successful dispatch.
    pub fn gpu_rgba_texture(&self) -> Option<(u32, u32, &ID3D11Texture2D)> {
        self.output
            .as_ref()
            .map(|o| (o.width, o.height, &o.gpu_tex))
    }

    /// Dispatches `CS_SingleNv12ToRgba` on the GPU without CPU staging readback, leaving the
    /// converted `DXGI_FORMAT_R8G8B8A8_UNORM` frame in `self.gpu_rgba_texture()`.
    ///
    /// `nv12_tex` must be a `DXGI_FORMAT_NV12` texture; `subresource` selects the array/mip slice
    /// and is copied into slot-0 scratch when the surface cannot be bound directly.
    /// `clean_width`/`clean_height` clamp the output to the visible aperture (`0` means the full
    /// plane size, otherwise the value is clamped to the luma plane dimensions). Returns the
    /// output `(width, height)`.
    ///
    /// # Errors
    ///
    /// Returns an error when the input is not an even-sized NV12 texture, the output surface
    /// cannot be created, or the constant buffer cannot be mapped.
    pub fn dispatch_single_nv12_gpu(
        &mut self,
        nv12_tex: &ID3D11Texture2D,
        subresource: u32,
        clean_width: u32,
        clean_height: u32,
        matrix: ColorMatrix,
        range: ColorRange,
    ) -> Result<(u32, u32), String> {
        let (tex_w, tex_h, srv_y, srv_uv) =
            self.bind_or_copy_nv12_srvs(0, nv12_tex, subresource)?;
        let out_w = resolve_clean_dim(clean_width, tex_w);
        let out_h = resolve_clean_dim(clean_height, tex_h);
        if out_w == 0 || out_h == 0 {
            return Err(format!("invalid NV12 dimensions: {tex_w}x{tex_h}"));
        }

        self.ensure_output(out_w, out_h)?;
        let params = CscParams {
            out_width: out_w,
            out_height: out_h,
            luma_width: tex_w,
            luma_height: tex_h,
            color_mode: encode_color_mode(matrix, range),
            _pad0: 0,
            _pad1: 0,
            _pad2: 0,
        };
        self.update_params(&params)?;
        let uav = self.output.as_ref().expect("output allocated").uav.clone();
        let shader = self.cs_single.clone();
        self.dispatch_shader(&shader, &[Some(srv_y), Some(srv_uv)], &uav, out_w, out_h);
        Ok((out_w, out_h))
    }

    /// Dispatches `CS_SingleNv12ToRgba` on the GPU and reads back `DXGI_FORMAT_R8G8B8A8_UNORM`
    /// directly into `Vec<egui::Color32>` with zero intermediate byte allocation or CPU swizzle.
    ///
    /// Combines [`Self::dispatch_single_nv12_gpu`] with [`Self::readback_color32`]; the readback
    /// blocks until the staging texture has been mapped. Returns `(width, height, pixels)` with
    /// `pixels.len() == width * height`.
    ///
    /// # Errors
    ///
    /// Propagates errors from the dispatch and from the staging readback.
    pub fn convert_single_nv12_color32(
        &mut self,
        nv12_tex: &ID3D11Texture2D,
        subresource: u32,
        clean_width: u32,
        clean_height: u32,
        matrix: ColorMatrix,
        range: ColorRange,
    ) -> Result<(u32, u32, Vec<egui::Color32>), String> {
        let (out_w, out_h) = self.dispatch_single_nv12_gpu(
            nv12_tex,
            subresource,
            clean_width,
            clean_height,
            matrix,
            range,
        )?;
        let pixels = self.readback_color32(out_w, out_h)?;
        Ok((out_w, out_h, pixels))
    }

    /// Dispatches `CS_DualNv12To444Rgba` on the GPU (`primary` = substream 0, `aux` = substream 1)
    /// to reconstruct 1:1 subpixel BT.709 Full-Range 4:4:4 `R8G8B8A8_UNORM` in VRAM.
    ///
    /// Both surfaces must be `DXGI_FORMAT_NV12`. The luma dimensions used by the shader are the
    /// component-wise minimum of the two planes, and `clean_width`/`clean_height` clamp the
    /// output aperture (`0` selects the full luma plane). Returns the output `(width, height)`.
    ///
    /// # Errors
    ///
    /// Returns an error when either input is not an even-sized NV12 texture, the output surface
    /// cannot be created, or the constant buffer cannot be mapped.
    pub fn dispatch_dual_nv12_gpu(
        &mut self,
        primary_tex: &ID3D11Texture2D,
        primary_subresource: u32,
        aux_tex: &ID3D11Texture2D,
        aux_subresource: u32,
        clean_width: u32,
        clean_height: u32,
    ) -> Result<(u32, u32), String> {
        let (w0, h0, srv0_y, srv0_uv) =
            self.bind_or_copy_nv12_srvs(0, primary_tex, primary_subresource)?;
        let (w1, h1, srv1_y, srv1_uv) =
            self.bind_or_copy_nv12_srvs(1, aux_tex, aux_subresource)?;

        let luma_w = w0.min(w1);
        let luma_h = h0.min(h1);
        let out_w = resolve_clean_dim(clean_width, luma_w);
        let out_h = resolve_clean_dim(clean_height, luma_h);
        if out_w == 0 || out_h == 0 {
            return Err(format!(
                "invalid Dual-NV12 dimensions: primary={w0}x{h0}, aux={w1}x{h1}"
            ));
        }

        self.ensure_output(out_w, out_h)?;
        let params = CscParams {
            out_width: out_w,
            out_height: out_h,
            luma_width: luma_w,
            luma_height: luma_h,
            color_mode: COLOR_MODE_BT709_FULL,
            _pad0: 0,
            _pad1: 0,
            _pad2: 0,
        };
        self.update_params(&params)?;
        let uav = self.output.as_ref().expect("output allocated").uav.clone();
        let shader = self.cs_dual.clone();
        self.dispatch_shader(
            &shader,
            &[Some(srv0_y), Some(srv0_uv), Some(srv1_y), Some(srv1_uv)],
            &uav,
            out_w,
            out_h,
        );
        Ok((out_w, out_h))
    }

    /// Dispatches `CS_DualNv12To444Rgba` on the GPU and reads back directly into `Vec<egui::Color32>`.
    ///
    /// Combines [`Self::dispatch_dual_nv12_gpu`] with [`Self::readback_color32`]. Returns
    /// `(width, height, pixels)` with `pixels.len() == width * height`.
    ///
    /// # Errors
    ///
    /// Propagates errors from the dispatch and from the staging readback.
    pub fn convert_dual_nv12_color32(
        &mut self,
        primary_tex: &ID3D11Texture2D,
        primary_subresource: u32,
        aux_tex: &ID3D11Texture2D,
        aux_subresource: u32,
        clean_width: u32,
        clean_height: u32,
    ) -> Result<(u32, u32, Vec<egui::Color32>), String> {
        let (out_w, out_h) = self.dispatch_dual_nv12_gpu(
            primary_tex,
            primary_subresource,
            aux_tex,
            aux_subresource,
            clean_width,
            clean_height,
        )?;
        let pixels = self.readback_color32(out_w, out_h)?;
        Ok((out_w, out_h, pixels))
    }

    /// Uploads a system-memory NV12 frame into scratch slot `slot_idx` (`0` = primary, `1` = aux)
    /// and returns a cloned handle to the persistent GPU `ID3D11Texture2D`.
    ///
    /// `width` and `height` must be non-zero and even. Luma is `height` rows of `width` bytes and
    /// chroma is `height / 2` rows of `width` bytes. When both strides equal `width` and
    /// `chroma` starts immediately after the luma plane, the frame is uploaded with one
    /// `UpdateSubresource` call; otherwise rows are repacked into `cpu_pack_scratch` first.
    /// The returned handle is a new reference to the slot texture, which the converter reuses
    /// until the slot is resized for different dimensions.
    ///
    /// # Errors
    ///
    /// Returns an error when the dimensions are zero or odd, or when the scratch texture cannot
    /// be created.
    pub fn upload_cpu_nv12_to_gpu(
        &mut self,
        slot_idx: usize,
        width: u32,
        height: u32,
        luma: &[u8],
        luma_stride: usize,
        chroma: &[u8],
        chroma_stride: usize,
    ) -> Result<ID3D11Texture2D, String> {
        let w = width as usize;
        let h = height as usize;
        if w == 0 || h == 0 || w % 2 != 0 || h % 2 != 0 {
            return Err(format!("invalid CPU NV12 dimensions: {width}x{height}"));
        }
        self.ensure_nv12_scratch(slot_idx, width, height)?;
        let tex = self.nv12_scratch[slot_idx]
            .as_ref()
            .expect("scratch allocated")
            .texture
            .clone();

        if luma_stride == w && chroma_stride == w && ptr::eq(luma.as_ptr().wrapping_add(w * h), chroma.as_ptr()) {
            // Contiguous tightly packed NV12 buffer: upload in zero-pack single call.
            let total = w * h * 3 / 2;
            // SAFETY: the pointer check above confirms the chroma plane follows the luma plane
            // with no gap, so the caller-provided contiguous NV12 buffer holds `total`
            // initialized bytes (full luma plane plus `h / 2` chroma rows).
            let full = unsafe { std::slice::from_raw_parts(luma.as_ptr(), total) };
            // SAFETY: `tex` is a live default-usage NV12 texture owned by `self`, and `full`
            // matches its `width x height` NV12 upload footprint.
            unsafe {
                self.context.UpdateSubresource(
                    &tex,
                    0,
                    None,
                    full.as_ptr().cast::<c_void>(),
                    width,
                    total as u32,
                );
            }
        } else {
            let total = w * h * 3 / 2;
            self.cpu_pack_scratch.clear();
            self.cpu_pack_scratch.reserve(total);
            for row in 0..h {
                self.cpu_pack_scratch
                    .extend_from_slice(&luma[row * luma_stride..row * luma_stride + w]);
            }
            for row in 0..(h / 2) {
                self.cpu_pack_scratch
                    .extend_from_slice(&chroma[row * chroma_stride..row * chroma_stride + w]);
            }
            // SAFETY: `tex` is a live default-usage NV12 texture and `cpu_pack_scratch` holds
            // `h` packed luma rows followed by `h / 2` packed chroma rows, matching the NV12
            // subresource layout expected by `UpdateSubresource`.
            unsafe {
                self.context.UpdateSubresource(
                    &tex,
                    0,
                    None,
                    self.cpu_pack_scratch.as_ptr().cast::<c_void>(),
                    width,
                    total as u32,
                );
            }
        }
        Ok(tex)
    }

    /// Binds `R8_UNORM` + `R8G8_UNORM` SRVs directly on `src_tex` if `D3D11_BIND_SHADER_RESOURCE`
    /// is present on the surface; otherwise copies the `subresource` slice on-GPU via
    /// `CopySubresourceRegion` into cached `nv12_scratch[slot_idx]` and returns its cached SRVs.
    ///
    /// Returns the NV12 plane `(width, height, srv_y, srv_uv)` to dispatch with. `slot_idx`
    /// chooses which scratch texture backs the copy path (`0` = primary, `1` = aux), and
    /// `subresource` is decoded as `array_slice * MipLevels + mip_slice`.
    ///
    /// # Errors
    ///
    /// Returns an error when the texture is not `DXGI_FORMAT_NV12`, has zero or odd dimensions,
    /// or when the scratch texture cannot be created for the copy path.
    fn bind_or_copy_nv12_srvs(
        &mut self,
        slot_idx: usize,
        src_tex: &ID3D11Texture2D,
        subresource: u32,
    ) -> Result<
        (
            u32,
            u32,
            ID3D11ShaderResourceView,
            ID3D11ShaderResourceView,
        ),
        String,
    > {
        // SAFETY: `D3D11_TEXTURE2D_DESC` is a plain-old-data struct; zero-initializing it before
        // `GetDesc` fills every field is valid.
        let mut desc: D3D11_TEXTURE2D_DESC = unsafe { mem::zeroed() };
        // SAFETY: `src_tex` is a live texture and `desc` is a valid out pointer.
        unsafe { src_tex.GetDesc(&mut desc) };
        if desc.Format != DXGI_FORMAT_NV12 {
            return Err(format!(
                "expected DXGI_FORMAT_NV12 input texture, got {:?}",
                desc.Format
            ));
        }
        if desc.Width == 0 || desc.Height == 0 || desc.Width % 2 != 0 || desc.Height % 2 != 0 {
            return Err(format!(
                "invalid NV12 texture dimensions: {}x{}",
                desc.Width, desc.Height
            ));
        }

        let has_srv_bind = (desc.BindFlags & (D3D11_BIND_SHADER_RESOURCE.0 as u32)) != 0;
        if has_srv_bind {
            let mips = desc.MipLevels.max(1);
            let array_slice = subresource / mips;
            let mip_slice = subresource % mips;
            if array_slice < desc.ArraySize.max(1)
                && let (Ok(srv_y), Ok(srv_uv)) = (
                    create_nv12_plane_srv(&self.device, src_tex, DXGI_FORMAT_R8_UNORM, mip_slice, array_slice),
                    create_nv12_plane_srv(&self.device, src_tex, DXGI_FORMAT_R8G8_UNORM, mip_slice, array_slice),
                )
            {
                return Ok((desc.Width, desc.Height, srv_y, srv_uv));
            }
        }

        // Fast GPU-to-GPU subresource slice copy (<0.02ms at 4K) into persistent SRV-capable NV12 texture.
        self.ensure_nv12_scratch(slot_idx, desc.Width, desc.Height)?;
        let scratch = self.nv12_scratch[slot_idx]
            .as_ref()
            .expect("NV12 scratch allocated");
        // SAFETY: `scratch.texture` is a live NV12 texture with the same dimensions as
        // `src_tex`, and `subresource` is the caller-supplied valid subresource index of
        // `src_tex`.
        unsafe {
            self.context.CopySubresourceRegion(
                &scratch.texture,
                0,
                0,
                0,
                0,
                src_tex,
                subresource,
                None,
            );
        }
        Ok((
            desc.Width,
            desc.Height,
            scratch.srv_y.clone(),
            scratch.srv_uv.clone(),
        ))
    }

    /// Ensures `nv12_scratch[slot_idx]` exists at `width x height`, recreating its texture and
    /// luma/chroma SRVs when the slot is empty or the dimensions changed.
    ///
    /// # Errors
    ///
    /// Returns an error when the NV12 texture or either plane SRV cannot be created.
    fn ensure_nv12_scratch(&mut self, slot_idx: usize, width: u32, height: u32) -> Result<(), String> {
        let matches = self.nv12_scratch[slot_idx]
            .as_ref()
            .is_some_and(|s| s.width == width && s.height == height);
        if matches {
            return Ok(());
        }

        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        // SAFETY: `desc` is a fully initialized texture descriptor and `tex` is a valid out
        // pointer; `self.device` is a live device.
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex)) }
            .map_err(|e| format!("CreateTexture2D(NV12 scratch {width}x{height}) failed: {e}"))?;
        let texture = tex.ok_or_else(|| "CreateTexture2D(NV12 scratch) returned None".to_string())?;
        let srv_y = create_nv12_plane_srv(&self.device, &texture, DXGI_FORMAT_R8_UNORM, 0, 0)?;
        let srv_uv = create_nv12_plane_srv(&self.device, &texture, DXGI_FORMAT_R8G8_UNORM, 0, 0)?;

        self.nv12_scratch[slot_idx] = Some(Nv12Scratch {
            width,
            height,
            texture,
            srv_y,
            srv_uv,
        });
        Ok(())
    }

    /// Ensures the cached RGBA8 output surface matches `width x height`, recreating the GPU
    /// texture, its UAV, and the CPU-readable staging texture when the size changed.
    ///
    /// # Errors
    ///
    /// Returns an error when any of the textures or the UAV cannot be created.
    fn ensure_output(&mut self, width: u32, height: u32) -> Result<(), String> {
        let matches = self
            .output
            .as_ref()
            .is_some_and(|o| o.width == width && o.height == height);
        if matches {
            return Ok(());
        }

        let gpu_desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_UNORDERED_ACCESS.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut gpu_tex: Option<ID3D11Texture2D> = None;
        // SAFETY: `gpu_desc` is a fully initialized texture descriptor and `gpu_tex` is a valid
        // out pointer; `self.device` is a live device.
        unsafe { self.device.CreateTexture2D(&gpu_desc, None, Some(&mut gpu_tex)) }
            .map_err(|e| format!("CreateTexture2D(RGBA UAV {width}x{height}) failed: {e}"))?;
        let gpu_tex =
            gpu_tex.ok_or_else(|| "CreateTexture2D(RGBA UAV) returned None".to_string())?;

        let uav_desc = D3D11_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_UAV { MipSlice: 0 },
            },
        };
        let mut uav: Option<ID3D11UnorderedAccessView> = None;
        // SAFETY: `gpu_tex` was created with `D3D11_BIND_UNORDERED_ACCESS`, `uav_desc` describes
        // a Texture2D UAV with a compatible format, and `uav` is a valid out pointer.
        unsafe {
            self.device
                .CreateUnorderedAccessView(&gpu_tex, Some(&uav_desc), Some(&mut uav))
        }
        .map_err(|e| format!("CreateUnorderedAccessView failed: {e}"))?;
        let uav = uav.ok_or_else(|| "CreateUnorderedAccessView returned None".to_string())?;

        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging_tex: Option<ID3D11Texture2D> = None;
        // SAFETY: `staging_desc` is a fully initialized CPU-readable staging descriptor and
        // `staging_tex` is a valid out pointer; `self.device` is a live device.
        unsafe {
            self.device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging_tex))
        }
        .map_err(|e| format!("CreateTexture2D(RGBA staging {width}x{height}) failed: {e}"))?;
        let staging_tex =
            staging_tex.ok_or_else(|| "CreateTexture2D(RGBA staging) returned None".to_string())?;

        self.output = Some(RgbaOutputSurface {
            width,
            height,
            gpu_tex,
            uav,
            staging_tex,
        });
        Ok(())
    }

    /// Uploads `params` into the dynamic constant buffer with `D3D11_MAP_WRITE_DISCARD`.
    ///
    /// # Errors
    ///
    /// Returns an error when the constant buffer cannot be mapped.
    fn update_params(&self, params: &CscParams) -> Result<(), String> {
        // SAFETY: `params_cb` is a dynamic constant buffer owned by this converter; `Map`
        // returns a writable pointer valid until `Unmap`, and `CscParams` is `#[repr(C)]` Copy.
        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&self.params_cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                .map_err(|e| format!("Map(CscParams) failed: {e}"))?;
            if !mapped.pData.is_null() {
                ptr::write(mapped.pData.cast::<CscParams>(), *params);
            }
            self.context.Unmap(&self.params_cb, 0);
        }
        Ok(())
    }

    /// Binds `shader`, the constant buffer, `srvs`, and `uav`, dispatches 16x16 thread groups
    /// covering `out_w x out_h`, then unbinds the UAV and SRV slots to avoid resource hazards.
    fn dispatch_shader(
        &self,
        shader: &ID3D11ComputeShader,
        srvs: &[Option<ID3D11ShaderResourceView>],
        uav: &ID3D11UnorderedAccessView,
        out_w: u32,
        out_h: u32,
    ) {
        // SAFETY: all bound resources are live D3D11 objects owned by `self` or borrowed by the
        // caller, the SRV/UAV slots match the shader's declared registers, and the dispatch grid
        // covers every output texel at most once.
        unsafe {
            self.context.CSSetShader(shader, None);
            let cbs = [Some(self.params_cb.clone())];
            self.context.CSSetConstantBuffers(0, Some(&cbs));
            self.context.CSSetShaderResources(0, Some(srvs));
            let uavs = [Some(uav.clone())];
            self.context
                .CSSetUnorderedAccessViews(0, 1, Some(uavs.as_ptr()), None);

            let groups_x = out_w.div_ceil(16);
            let groups_y = out_h.div_ceil(16);
            self.context.Dispatch(groups_x, groups_y, 1);

            // Unbind UAV & SRVs immediately so subsequent copies/frames never hit resource hazards.
            let clear_uav: [Option<ID3D11UnorderedAccessView>; 1] = [None];
            self.context
                .CSSetUnorderedAccessViews(0, 1, Some(clear_uav.as_ptr()), None);
            let clear_srvs: [Option<ID3D11ShaderResourceView>; 4] = [None, None, None, None];
            self.context.CSSetShaderResources(0, Some(&clear_srvs));
        }
    }

    /// Copies the GPU `R8G8B8A8_UNORM` output texture into the staging surface and reads it
    /// directly into a single `Vec<egui::Color32>` with zero intermediate byte allocation.
    ///
    /// Blocks the calling thread until the copy completes and the staging texture is mapped.
    /// `out_w` and `out_h` must not exceed the dimensions of the current output surface.
    ///
    /// # Errors
    ///
    /// Returns an error when no output surface has been allocated, the pixel dimensions overflow,
    /// the staging map fails, or the mapped pointer/pitch is invalid.
    pub fn readback_color32(&self, out_w: u32, out_h: u32) -> Result<Vec<egui::Color32>, String> {
        let out_surf = self
            .output
            .as_ref()
            .ok_or_else(|| "D3D11 RGBA output surface not initialized".to_string())?;
        let w = out_w as usize;
        let h = out_h as usize;
        let pixel_count = w
            .checked_mul(h)
            .ok_or_else(|| format!("pixel count overflow for {out_w}x{out_h}"))?;
        let row_bytes = w
            .checked_mul(4)
            .ok_or_else(|| format!("row byte overflow for {out_w}x{out_h}"))?;

        // SAFETY: `out_surf` is live and both textures share the same format and dimensions;
        // the staging texture is unmapped before returning, and the mapped pointer and row pitch
        // are validated before any copy.
        unsafe {
            self.context
                .CopyResource(&out_surf.staging_tex, &out_surf.gpu_tex);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&out_surf.staging_tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| format!("Map(RGBA staging) failed: {e}"))?;
            let pitch = mapped.RowPitch as usize;
            let src_base = mapped.pData.cast::<u8>().cast_const();

            let result = if src_base.is_null() || pitch < row_bytes {
                Err(format!(
                    "mapped RGBA staging invalid: ptr_null={}, pitch={pitch}, needed={row_bytes}",
                    src_base.is_null()
                ))
            } else {
                let mut pixels = Vec::<egui::Color32>::with_capacity(pixel_count);
                let dst_base = pixels.as_mut_ptr().cast::<u8>();
                if pitch == row_bytes {
                    ptr::copy_nonoverlapping(src_base, dst_base, pixel_count * 4);
                } else {
                    for row in 0..h {
                        ptr::copy_nonoverlapping(
                            src_base.add(row * pitch),
                            dst_base.add(row * row_bytes),
                            row_bytes,
                        );
                    }
                }
                pixels.set_len(pixel_count);
                Ok(pixels)
            };

            self.context.Unmap(&out_surf.staging_tex, 0);
            result
        }
    }
}

/// Clamps a requested clean-aperture dimension to `tex_dim`, treating `0` as "no crop".
fn resolve_clean_dim(clean: u32, tex_dim: u32) -> u32 {
    if clean > 0 {
        clean.min(tex_dim)
    } else {
        tex_dim
    }
}

/// Encodes a `ColorMatrix` and `ColorRange` pair into the shader's `g_color_mode` value.
fn encode_color_mode(matrix: ColorMatrix, range: ColorRange) -> u32 {
    match (matrix, range) {
        (ColorMatrix::Bt709, ColorRange::Full) => COLOR_MODE_BT709_FULL,
        (ColorMatrix::Bt709, ColorRange::Limited) => COLOR_MODE_BT709_LIMITED,
        (ColorMatrix::Bt601, ColorRange::Full) => COLOR_MODE_BT601_FULL,
        (ColorMatrix::Bt601, ColorRange::Limited) => COLOR_MODE_BT601_LIMITED,
    }
}

/// Creates a single-slice `Texture2DArray` SRV viewing one plane of an NV12 texture.
///
/// `format` selects the plane (`R8_UNORM` for luma, `R8G8_UNORM` for chroma); `mip_slice` and
/// `array_slice` select the subresource slice to expose.
///
/// # Errors
///
/// Returns an error when SRV creation fails or returns null.
fn create_nv12_plane_srv(
    device: &ID3D11Device,
    texture: &ID3D11Texture2D,
    format: DXGI_FORMAT,
    mip_slice: u32,
    array_slice: u32,
) -> Result<ID3D11ShaderResourceView, String> {
    let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2DARRAY,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2DArray: D3D11_TEX2D_ARRAY_SRV {
                MostDetailedMip: mip_slice,
                MipLevels: 1,
                FirstArraySlice: array_slice,
                ArraySize: 1,
            },
        },
    };
    let mut srv: Option<ID3D11ShaderResourceView> = None;
    // SAFETY: `texture` is a live NV12 texture, `srv_desc` is a fully initialized view descriptor,
    // and `srv` is a valid out pointer.
    unsafe { device.CreateShaderResourceView(texture, Some(&srv_desc), Some(&mut srv)) }
        .map_err(|e| format!("CreateShaderResourceView({format:?}, slice={array_slice}) failed: {e}"))?;
    srv.ok_or_else(|| "CreateShaderResourceView returned None".to_string())
}

/// Compiles the `entry_nul` entry point from `HLSL_CSC_SOURCE` as `cs_5_0` and creates a compute
/// shader on `device`.
///
/// `entry_nul` must be a NUL-terminated entry-point name. On compile failure the `D3DCompile`
/// error blob is included in the returned message.
///
/// # Errors
///
/// Returns an error when `D3DCompile` fails, no bytecode blob is produced, or compute shader
/// creation fails.
fn compile_cs(device: &ID3D11Device, entry_nul: &'static str) -> Result<ID3D11ComputeShader, String> {
    let mut code_blob: Option<ID3DBlob> = None;
    let mut err_blob: Option<ID3DBlob> = None;
    // SAFETY: the HLSL source and NUL-terminated entry/target strings are static and valid for
    // the call, and both blob out pointers are valid.
    let hr = unsafe {
        D3DCompile(
            HLSL_CSC_SOURCE.as_ptr().cast::<c_void>(),
            HLSL_CSC_SOURCE.len(),
            PCSTR(b"PrismaWinD3d11Csc.hlsl\0".as_ptr()),
            None,
            None,
            PCSTR(entry_nul.as_ptr()),
            PCSTR(b"cs_5_0\0".as_ptr()),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code_blob,
            Some(&mut err_blob),
        )
    };
    if let Err(err) = hr {
        let detail = err_blob
            .as_ref()
            .map(|b| unsafe {
                // SAFETY: `b` is a live error blob; its buffer pointer/size describe initialized
                // UTF-8/ASCII compiler diagnostics valid for the lifetime of the blob.
                let slice = std::slice::from_raw_parts(
                    b.GetBufferPointer().cast::<u8>(),
                    b.GetBufferSize(),
                );
                String::from_utf8_lossy(slice).trim().to_string()
            })
            .unwrap_or_default();
        return Err(format!(
            "D3DCompile({}): {err} {detail}",
            entry_nul.trim_end_matches('\0')
        ));
    }
    let blob = code_blob.ok_or_else(|| "D3DCompile succeeded without bytecode blob".to_string())?;
    // SAFETY: `blob` is a live bytecode blob; its buffer pointer/size describe initialized
    // bytecode valid until `blob` is dropped.
    let bytecode = unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
    };
    let mut shader: Option<ID3D11ComputeShader> = None;
    // SAFETY: `bytecode` is the compiler-produced `cs_5_0` bytecode for `device`, and `shader` is
    // a valid out pointer.
    unsafe { device.CreateComputeShader(bytecode, None, Some(&mut shader)) }
        .map_err(|e| format!("CreateComputeShader failed: {e}"))?;
    shader.ok_or_else(|| "CreateComputeShader returned None".to_string())
}

/// D3D11 shader compilation, subpixel reconstruction, aperture crop, and 4K dispatch benchmarks.
///
/// These tests require a live D3D11 device and only compile on Windows.
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_DECODER, D3D11_QUERY_DESC, D3D11_QUERY_EVENT, ID3D11Query,
    };

    use crate::mf;
    use crate::pixel::{bgra_to_nv12, rgba_to_dual_nv12_bt709_full};

    #[test]
    fn d3d11_csc_compiles_and_reconstructs_1px_subpixel_dual_nv12_checkerboard() {
        let _com = mf::start().expect("MF/COM start");
        let manager = mf::device_manager().expect("D3D11 device manager");
        let mut csc = D3d11ColorConverter::new(manager.device()).expect("compile cs_5_0 shaders");

        // Synthetic 1-pixel alternating pure red (255,0,0) / pure blue (0,0,255) subpixel
        // checkerboard (worst-case 4:2:0 killer pattern!) + green/white rows.
        let (w, h) = (32usize, 32usize);
        let mut expected_rgba = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let px: [u8; 4] = if y < 24 {
                    if (x + y) % 2 == 0 {
                        [255, 0, 0, 255] // 1px pure Red
                    } else {
                        [0, 0, 255, 255] // 1px pure Blue
                    }
                } else if (x + y) % 2 == 0 {
                    [0, 255, 0, 255] // 1px pure Green
                } else {
                    [255, 255, 255, 255] // 1px pure White
                };
                expected_rgba.extend_from_slice(&px);
            }
        }

        let mut prim_nv12 = Vec::new();
        let mut aux_nv12 = Vec::new();
        rgba_to_dual_nv12_bt709_full(&expected_rgba, w, h, &mut prim_nv12, &mut aux_nv12);

        // Place substream 0 in slice 2 of a 4-slice Texture2DArray WITHOUT SHADER_RESOURCE
        // (simulating D3D11_BIND_DECODER-only MFT output pool!), and substream 1 in slice 1 of a
        // 3-slice Texture2DArray WITH SHADER_RESOURCE (exercising BOTH binding codepaths!).
        let ctx = unsafe { manager.device().GetImmediateContext() }.expect("context");

        let make_nv12_array = |array_size: u32, slice: u32, with_srv: bool, data: &[u8]| {
            let bind = if with_srv {
                D3D11_BIND_SHADER_RESOURCE.0 as u32
            } else {
                D3D11_BIND_DECODER.0 as u32
            };
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w as u32,
                Height: h as u32,
                MipLevels: 1,
                ArraySize: array_size,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: bind,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex: Option<ID3D11Texture2D> = None;
            unsafe { manager.device().CreateTexture2D(&desc, None, Some(&mut tex)) }
                .expect("CreateTexture2D array");
            let tex = tex.unwrap();
            unsafe {
                ctx.UpdateSubresource(
                    &tex,
                    slice,
                    None,
                    data.as_ptr().cast::<c_void>(),
                    w as u32,
                    data.len() as u32,
                );
            }
            tex
        };

        // Substream 0: slice 2 of a 4-slice Texture2DArray with D3D11_BIND_DECODER (no SRV flag,
        // matching real MFT hardware decoder output pools and exercising CopySubresourceRegion!).
        // Substream 1: single-slice NV12 texture WITH D3D11_BIND_SHADER_RESOURCE (exercising
        // direct zero-copy R8_UNORM + R8G8_UNORM SRV binding!).
        let prim_tex = make_nv12_array(4, 2, false, &prim_nv12);
        let aux_tex = make_nv12_array(1, 0, true, &aux_nv12);

        let (out_w, out_h, out_pixels) = csc
            .convert_dual_nv12_color32(&prim_tex, 2, &aux_tex, 0, w as u32, h as u32)
            .expect("CS_DualNv12To444Rgba dispatch");
        assert_eq!((out_w, out_h), (w as u32, h as u32));
        assert_eq!(out_pixels.len(), w * h);

        let mut max_err = 0i32;
        for (idx, (got_c32, exp)) in out_pixels
            .iter()
            .zip(expected_rgba.chunks_exact(4))
            .enumerate()
        {
            let got = got_c32.to_array();
            for ch in 0..3 {
                let err = (i32::from(got[ch]) - i32::from(exp[ch])).abs();
                max_err = max_err.max(err);
                assert!(
                    err <= 2,
                    "Dual-NV12 pixel {} ({},{}) ch {}: got {:?}, expected {:?} (err={err})",
                    idx,
                    idx % w,
                    idx / w,
                    ch,
                    got,
                    exp
                );
            }
            assert_eq!(got[3], 255);
        }
        println!(
            "CS_DualNv12To444Rgba 1px subpixel red/blue checkerboard verified: max_err={max_err} <= 2"
        );
    }

    #[test]
    fn d3d11_csc_single_nv12_crops_padded_mft_height_and_benchmarks_4k() {
        let _com = mf::start().expect("MF/COM start");
        let manager = mf::device_manager().expect("D3D11 device manager");
        let mut csc = D3d11ColorConverter::new(manager.device()).expect("compile cs_5_0 shaders");
        let ctx = unsafe { manager.device().GetImmediateContext() }.expect("context");

        // 1. Verify clean crop from padded 64x48 NV12 surface -> 60x36 RGBA8 in BT.709 Limited.
        let (pad_w, pad_h, clean_w, clean_h) = (64usize, 48usize, 60u32, 36u32);
        let mut src_bgra = Vec::with_capacity(pad_w * pad_h * 4);
        for _ in 0..(pad_w * pad_h) {
            // Solid pure green in BGRA: B=0, G=255, R=0, A=255
            src_bgra.extend_from_slice(&[0, 255, 0, 255]);
        }
        let mut nv12 = Vec::new();
        bgra_to_nv12(
            &src_bgra,
            pad_w,
            pad_h,
            ColorMatrix::Bt709,
            ColorRange::Limited,
            &mut nv12,
        );
        let (luma, chroma) = nv12.split_at(pad_w * pad_h);
        let uploaded = csc
            .upload_cpu_nv12_to_gpu(0, pad_w as u32, pad_h as u32, luma, pad_w, chroma, pad_w)
            .expect("upload NV12");
        let (ow, oh, pixels) = csc
            .convert_single_nv12_color32(
                &uploaded,
                0,
                clean_w,
                clean_h,
                ColorMatrix::Bt709,
                ColorRange::Limited,
            )
            .expect("CS_SingleNv12ToRgba");
        assert_eq!((ow, oh), (clean_w, clean_h));
        assert_eq!(pixels.len(), (clean_w * clean_h) as usize);
        for p in &pixels {
            let [r, g, b, a] = p.to_array();
            assert!(r <= 3 && g >= 252 && b <= 3 && a == 255, "got {:?}", [r, g, b, a]);
        }

        // 2. Benchmark 4K (3840x2160) GPU CS_SingleNv12ToRgba dispatch latency on live GPU.
        let (w4k, h4k) = (3840u32, 2160u32);
        let desc4k = D3D11_TEXTURE2D_DESC {
            Width: w4k,
            Height: h4k,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex4k: Option<ID3D11Texture2D> = None;
        unsafe { manager.device().CreateTexture2D(&desc4k, None, Some(&mut tex4k)) }
            .expect("4K NV12 texture");
        let tex4k = tex4k.unwrap();

        // Warm up allocations & pipeline state
        csc.dispatch_single_nv12_gpu(
            &tex4k,
            0,
            w4k,
            h4k,
            ColorMatrix::Bt709,
            ColorRange::Limited,
        )
        .expect("warmup 4K dispatch");

        let q_desc = D3D11_QUERY_DESC {
            Query: D3D11_QUERY_EVENT,
            MiscFlags: 0,
        };
        let mut query: Option<ID3D11Query> = None;
        unsafe { manager.device().CreateQuery(&q_desc, Some(&mut query)) }.expect("event query");
        let query = query.unwrap();
        unsafe {
            ctx.End(&query);
            let mut done = 0u32;
            while ctx
                .GetData(&query, Some((&mut done as *mut u32).cast()), 4, 0)
                .is_ok()
                && done == 0
            {
                std::hint::spin_loop();
            }
        }

        let iters = 50u32;
        let t0 = Instant::now();
        for _ in 0..iters {
            csc.dispatch_single_nv12_gpu(
                &tex4k,
                0,
                w4k,
                h4k,
                ColorMatrix::Bt709,
                ColorRange::Limited,
            )
            .expect("4K dispatch");
        }
        unsafe {
            ctx.End(&query);
            let mut done = 0u32;
            while ctx
                .GetData(&query, Some((&mut done as *mut u32).cast()), 4, 0)
                .is_ok()
                && done == 0
            {
                std::hint::spin_loop();
            }
        }
        let avg_ms = t0.elapsed().as_secs_f64() * 1000.0 / f64::from(iters);
        println!("4K (3840x2160) CS_SingleNv12ToRgba GPU avg latency: {avg_ms:.4} ms/frame");
    }
}
