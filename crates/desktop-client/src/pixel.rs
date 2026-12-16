//! CPU colour conversion between BGRA/RGBA and NV12 (4:2:0) / Dual-NV12 (4:4:4), used by the
//! native Windows encoder, software MFT fallback paths, and GPU parity verification tests.
//!
//! The coefficients follow the standard 8-bit fixed-point forms of BT.601 / BT.709 for limited and
//! full range, matching FFmpeg's `swscale` and the D3D11/Metal compute shaders within rounding.
//!
//! Packed frames are top-down with 4 bytes per pixel (`B,G,R,A` for BGRA, `R,G,B,A` for RGBA);
//! NV12 and Dual-NV12 planes are 8-bit with an explicit byte row stride in the unpacking helpers.
//! `bgra_to_nv12` and `rgba_to_dual_nv12_bt709_full` require even dimensions, while the
//! unpacking helpers accept an odd width by reusing the chroma pair of the final even column. The
//! module compiles on all platforms but only the tests exercise it outside Windows, hence the
//! `dead_code` allowances below.

#![cfg_attr(not(windows), allow(dead_code))]
#![allow(dead_code)]

/// Y'CbCr luma/chroma coefficient set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorMatrix {
    /// ITU-R BT.601 coefficients, used by standard-definition video.
    Bt601,
    /// ITU-R BT.709 coefficients, used by high-definition video.
    Bt709,
}

/// Value range of 8-bit Y'CbCr samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorRange {
    /// 16..=235 luma, 16..=240 chroma (the default for video).
    Limited,
    /// 0..=255 everywhere.
    Full,
}

/// RGB -> Y'CbCr coefficients scaled by 256, plus the offsets added after the shift.
struct RgbToYuv {
    /// Luma coefficients for R, G and B, scaled by 256.
    y: [i32; 3],
    /// Cb (U) coefficients for R, G and B, scaled by 256.
    u: [i32; 3],
    /// Cr (V) coefficients for R, G and B, scaled by 256.
    v: [i32; 3],
    /// Offset added to luma after shifting (16 for limited range, 0 for full range).
    y_offset: i32,
    /// Offset added to both chroma channels after shifting (always 128).
    uv_offset: i32,
}

impl RgbToYuv {
    /// Selects the fixed-point coefficient table for `matrix` and `range`.
    const fn new(matrix: ColorMatrix, range: ColorRange) -> Self {
        match (matrix, range) {
            (ColorMatrix::Bt709, ColorRange::Limited) => Self {
                y: [47, 157, 16],
                // The chroma rows sum to zero so neutral colours stay exactly neutral.
                u: [-26, -86, 112],
                v: [112, -102, -10],
                y_offset: 16,
                uv_offset: 128,
            },
            (ColorMatrix::Bt601, ColorRange::Limited) => Self {
                y: [66, 129, 25],
                u: [-38, -74, 112],
                v: [112, -94, -18],
                y_offset: 16,
                uv_offset: 128,
            },
            (ColorMatrix::Bt709, ColorRange::Full) => Self {
                y: [54, 183, 19],
                u: [-29, -99, 128],
                v: [128, -116, -12],
                y_offset: 0,
                uv_offset: 128,
            },
            (ColorMatrix::Bt601, ColorRange::Full) => Self {
                y: [77, 150, 29],
                u: [-43, -85, 128],
                v: [128, -107, -21],
                y_offset: 0,
                uv_offset: 128,
            },
        }
    }

    /// Converts one RGB triplet to `(Y, Cb, Cr)` bytes.
    ///
    /// Each channel is multiplied by its scaled coefficient, rounded with a `+128` bias, shifted
    /// right by 8, offset into the target range and clamped to `0..=255`.
    #[inline(always)]
    fn convert(&self, r: i32, g: i32, b: i32) -> (u8, u8, u8) {
        let y = ((self.y[0] * r + self.y[1] * g + self.y[2] * b + 128) >> 8) + self.y_offset;
        let u = ((self.u[0] * r + self.u[1] * g + self.u[2] * b + 128) >> 8) + self.uv_offset;
        let v = ((self.v[0] * r + self.v[1] * g + self.v[2] * b + 128) >> 8) + self.uv_offset;
        (
            y.clamp(0, 255) as u8,
            u.clamp(0, 255) as u8,
            v.clamp(0, 255) as u8,
        )
    }
}

/// Y'CbCr -> RGB coefficients scaled by 256.
struct YuvToRgb {
    /// Luma multiplier (scaled by 256): 298 for limited range, 256 for full range.
    y_scale: i32,
    /// Luma offset subtracted before scaling (16 for limited range, 0 for full range).
    y_offset: i32,
    /// Cr coefficient added to red, scaled by 256.
    r_cr: i32,
    /// Cb coefficient subtracted from green, scaled by 256.
    g_cb: i32,
    /// Cr coefficient subtracted from green, scaled by 256.
    g_cr: i32,
    /// Cb coefficient added to blue, scaled by 256.
    b_cb: i32,
}

impl YuvToRgb {
    /// Builds the inverse coefficient set for `matrix` and `range`.
    const fn new(matrix: ColorMatrix, range: ColorRange) -> Self {
        // Limited range stores chroma scaled by 224/255, so its coefficients are larger.
        let (y_scale, y_offset, r_cr, g_cb, g_cr, b_cb) = match (matrix, range) {
            (ColorMatrix::Bt709, ColorRange::Limited) => (298, 16, 459, 55, 136, 541),
            (ColorMatrix::Bt601, ColorRange::Limited) => (298, 16, 409, 100, 208, 516),
            (ColorMatrix::Bt709, ColorRange::Full) => (256, 0, 403, 48, 120, 475),
            (ColorMatrix::Bt601, ColorRange::Full) => (256, 0, 359, 88, 183, 454),
        };
        Self {
            y_scale,
            y_offset,
            r_cr,
            g_cb,
            g_cr,
            b_cb,
        }
    }

    /// Computes the pre-shifted R, G and B chroma contributions from raw Cb/Cr bytes.
    ///
    /// Chroma is centred on 128 and each term already includes the `+128` rounding bias used
    /// before the final `>> 8`.
    #[inline(always)]
    fn chroma_biases(&self, cb_raw: u8, cr_raw: u8) -> (i32, i32, i32) {
        let cb = i32::from(cb_raw) - 128;
        let cr = i32::from(cr_raw) - 128;
        (
            self.r_cr * cr + 128,
            -self.g_cb * cb - self.g_cr * cr + 128,
            self.b_cb * cb + 128,
        )
    }

    /// Combines one raw luma byte with the chroma biases into clamped `(R, G, B)` bytes.
    #[inline(always)]
    fn luma_with_biases(&self, y_raw: u8, r_bias: i32, g_bias: i32, b_bias: i32) -> (u8, u8, u8) {
        let luma = (i32::from(y_raw) - self.y_offset) * self.y_scale;
        let r = (luma + r_bias) >> 8;
        let g = (luma + g_bias) >> 8;
        let b = (luma + b_bias) >> 8;
        (
            r.clamp(0, 255) as u8,
            g.clamp(0, 255) as u8,
            b.clamp(0, 255) as u8,
        )
    }
}

/// Packs a tightly packed top-down BGRA frame into NV12: `width * height` luma bytes followed by
/// `width * height / 2` interleaved Cb/Cr bytes. `width` and `height` must be even.
///
/// Input pixels are 4 bytes each in `B, G, R, A` order; alpha is ignored. Each luma sample is
/// converted per pixel, and each chroma pair is the rounded average of the Cb/Cr values of the
/// 2x2 luma block (the UV plane stores Cb then Cr at even/odd column offsets of each row, so a
/// chroma row is `width` bytes long). The output buffer is cleared and resized to
/// `width * height * 3 / 2` bytes.
///
/// # Panics
///
/// Panics when `width` or `height` is odd, or when `bgra` holds fewer than
/// `width * height * 4` bytes.
pub fn bgra_to_nv12(
    bgra: &[u8],
    width: usize,
    height: usize,
    matrix: ColorMatrix,
    range: ColorRange,
    out: &mut Vec<u8>,
) {
    assert!(
        width % 2 == 0 && height % 2 == 0,
        "NV12 needs even dimensions"
    );
    assert!(bgra.len() >= width * height * 4, "BGRA buffer too small");
    let luma_size = width * height;
    out.clear();
    out.resize(luma_size + luma_size / 2, 0);
    let (luma, chroma) = out.split_at_mut(luma_size);
    let coefficients = RgbToYuv::new(matrix, range);

    for row in (0..height).step_by(2) {
        let top = row * width * 4;
        let bottom = top + width * 4;
        let (luma_top, luma_bottom) = luma[row * width..(row + 2) * width].split_at_mut(width);
        let chroma_row = &mut chroma[(row / 2) * width..(row / 2 + 1) * width];
        for col in (0..width).step_by(2) {
            let sample = |base: usize, offset: usize| -> (i32, i32, i32) {
                let p = base + offset * 4;
                (
                    i32::from(bgra[p + 2]),
                    i32::from(bgra[p + 1]),
                    i32::from(bgra[p]),
                )
            };
            let (r00, g00, b00) = sample(top, col);
            let (r01, g01, b01) = sample(top, col + 1);
            let (r10, g10, b10) = sample(bottom, col);
            let (r11, g11, b11) = sample(bottom, col + 1);
            let (y00, u00, v00) = coefficients.convert(r00, g00, b00);
            let (y01, u01, v01) = coefficients.convert(r01, g01, b01);
            let (y10, u10, v10) = coefficients.convert(r10, g10, b10);
            let (y11, u11, v11) = coefficients.convert(r11, g11, b11);
            luma_top[col] = y00;
            luma_top[col + 1] = y01;
            luma_bottom[col] = y10;
            luma_bottom[col + 1] = y11;
            chroma_row[col] =
                ((u32::from(u00) + u32::from(u01) + u32::from(u10) + u32::from(u11) + 2) / 4)
                    as u8;
            chroma_row[col + 1] =
                ((u32::from(v00) + u32::from(v01) + u32::from(v10) + u32::from(v11) + 2) / 4)
                    as u8;
        }
    }
}

/// Fast 2-pixel-pair fixed-point expansion of an NV12 picture into tightly packed top-down BGRA.
///
/// `luma_stride` and `chroma_stride` are the byte row pitches of the planes and may exceed
/// `width` (padding bytes are skipped). The chroma plane is interleaved Cb/Cr, one pair per 2x2
/// luma block; with an odd `width` the final pixel reuses the chroma pair of the preceding even
/// column. Pixels are written in `B, G, R, A` order with alpha fixed to 255. The output buffer is
/// cleared and resized to `width * height * 4` bytes; a zero width or height clears it and
/// returns.
///
/// # Panics
///
/// Panics when the planes are too small for the given strides and dimensions. Heights are
/// expected to be even.
pub fn nv12_to_bgra(
    luma: &[u8],
    luma_stride: usize,
    chroma: &[u8],
    chroma_stride: usize,
    width: usize,
    height: usize,
    matrix: ColorMatrix,
    range: ColorRange,
    out: &mut Vec<u8>,
) {
    if width == 0 || height == 0 {
        out.clear();
        return;
    }
    assert!(
        luma.len() >= (height - 1) * luma_stride + width,
        "luma plane too small"
    );
    assert!(
        chroma.len() >= (height / 2 - 1) * chroma_stride + (width & !1),
        "chroma plane too small"
    );
    out.clear();
    out.resize(width * height * 4, 255);
    let coeff = YuvToRgb::new(matrix, range);
    let even_w = width & !1;

    for row in 0..height {
        let luma_row = &luma[row * luma_stride..row * luma_stride + width];
        let chroma_row = &chroma[(row / 2) * chroma_stride..(row / 2) * chroma_stride + even_w.max(2).min(chroma_stride)];
        let dst = &mut out[row * width * 4..(row + 1) * width * 4];

        let mut col = 0;
        while col < even_w {
            let (r_bias, g_bias, b_bias) =
                coeff.chroma_biases(chroma_row[col], chroma_row[col + 1]);
            let (r0, g0, b0) = coeff.luma_with_biases(luma_row[col], r_bias, g_bias, b_bias);
            let (r1, g1, b1) = coeff.luma_with_biases(luma_row[col + 1], r_bias, g_bias, b_bias);
            let p = &mut dst[col * 4..col * 4 + 8];
            p[0] = b0;
            p[1] = g0;
            p[2] = r0;
            p[3] = 255;
            p[4] = b1;
            p[5] = g1;
            p[6] = r1;
            p[7] = 255;
            col += 2;
        }
        if even_w < width {
            let c_idx = even_w.min(chroma_row.len().saturating_sub(2));
            let (r_bias, g_bias, b_bias) =
                coeff.chroma_biases(chroma_row[c_idx], chroma_row[c_idx + 1]);
            let (r0, g0, b0) = coeff.luma_with_biases(luma_row[even_w], r_bias, g_bias, b_bias);
            let p = &mut dst[even_w * 4..even_w * 4 + 4];
            p[0] = b0;
            p[1] = g0;
            p[2] = r0;
            p[3] = 255;
        }
    }
}

/// Fast 2-pixel-pair fixed-point expansion of an NV12 picture into tightly packed top-down RGBA8.
///
/// Accepts the same plane layout and strides as [`nv12_to_bgra`] and handles odd widths the same
/// way, but writes pixels in `R, G, B, A` order with alpha fixed to 255. The output buffer is
/// cleared and resized to `width * height * 4` bytes; a zero width or height clears it and
/// returns.
///
/// # Panics
///
/// Panics when the planes are too small for the given strides and dimensions. Heights are
/// expected to be even.
pub fn nv12_to_rgba(
    luma: &[u8],
    luma_stride: usize,
    chroma: &[u8],
    chroma_stride: usize,
    width: usize,
    height: usize,
    matrix: ColorMatrix,
    range: ColorRange,
    out: &mut Vec<u8>,
) {
    if width == 0 || height == 0 {
        out.clear();
        return;
    }
    assert!(
        luma.len() >= (height - 1) * luma_stride + width,
        "luma plane too small"
    );
    assert!(
        chroma.len() >= (height / 2 - 1) * chroma_stride + (width & !1),
        "chroma plane too small"
    );
    out.clear();
    out.resize(width * height * 4, 255);
    let coeff = YuvToRgb::new(matrix, range);
    let even_w = width & !1;

    for row in 0..height {
        let luma_row = &luma[row * luma_stride..row * luma_stride + width];
        let chroma_row = &chroma[(row / 2) * chroma_stride..(row / 2) * chroma_stride + even_w.max(2).min(chroma_stride)];
        let dst = &mut out[row * width * 4..(row + 1) * width * 4];

        let mut col = 0;
        while col < even_w {
            let (r_bias, g_bias, b_bias) =
                coeff.chroma_biases(chroma_row[col], chroma_row[col + 1]);
            let (r0, g0, b0) = coeff.luma_with_biases(luma_row[col], r_bias, g_bias, b_bias);
            let (r1, g1, b1) = coeff.luma_with_biases(luma_row[col + 1], r_bias, g_bias, b_bias);
            let p = &mut dst[col * 4..col * 4 + 8];
            p[0] = r0;
            p[1] = g0;
            p[2] = b0;
            p[3] = 255;
            p[4] = r1;
            p[5] = g1;
            p[6] = b1;
            p[7] = 255;
            col += 2;
        }
        if even_w < width {
            let c_idx = even_w.min(chroma_row.len().saturating_sub(2));
            let (r_bias, g_bias, b_bias) =
                coeff.chroma_biases(chroma_row[c_idx], chroma_row[c_idx + 1]);
            let (r0, g0, b0) = coeff.luma_with_biases(luma_row[even_w], r_bias, g_bias, b_bias);
            let p = &mut dst[even_w * 4..even_w * 4 + 4];
            p[0] = r0;
            p[1] = g0;
            p[2] = b0;
            p[3] = 255;
        }
    }
}

/// Converts NV12 directly into a single `Vec<egui::Color32>` with zero intermediate byte buffer
/// allocation or BGRA->RGBA swizzle pass (used as the fast software-MFT fallback).
///
/// The same plane and stride conventions as [`nv12_to_bgra`] apply. The result is row-major with
/// `width * height` entries and every pixel opaque (alpha 255); if `width * height` is zero
/// (using saturating multiplication) the returned vector is empty.
///
/// # Panics
///
/// Panics when either plane is too small for the given strides and dimensions.
pub fn nv12_to_color32(
    luma: &[u8],
    luma_stride: usize,
    chroma: &[u8],
    chroma_stride: usize,
    width: usize,
    height: usize,
    matrix: ColorMatrix,
    range: ColorRange,
) -> Vec<egui::Color32> {
    let count = width.saturating_mul(height);
    if count == 0 {
        return Vec::new();
    }
    assert!(
        luma.len() >= (height - 1) * luma_stride + width,
        "luma plane too small"
    );
    assert!(
        chroma.len() >= (height / 2 - 1) * chroma_stride + (width & !1),
        "chroma plane too small"
    );

    let mut out = Vec::<egui::Color32>::with_capacity(count);
    let coeff = YuvToRgb::new(matrix, range);
    let even_w = width & !1;

    // SAFETY: We write every element `[0..count)` before `set_len(count)`.
    unsafe {
        let dst_base = out.as_mut_ptr();
        for row in 0..height {
            let luma_row = &luma[row * luma_stride..row * luma_stride + width];
            let chroma_row = &chroma[(row / 2) * chroma_stride
                ..(row / 2) * chroma_stride + even_w.max(2).min(chroma_stride)];
            let row_ptr = dst_base.add(row * width);

            let mut col = 0;
            while col < even_w {
                let (r_bias, g_bias, b_bias) =
                    coeff.chroma_biases(chroma_row[col], chroma_row[col + 1]);
                let (r0, g0, b0) = coeff.luma_with_biases(luma_row[col], r_bias, g_bias, b_bias);
                let (r1, g1, b1) =
                    coeff.luma_with_biases(luma_row[col + 1], r_bias, g_bias, b_bias);
                *row_ptr.add(col) = egui::Color32::from_rgba_premultiplied(r0, g0, b0, 255);
                *row_ptr.add(col + 1) = egui::Color32::from_rgba_premultiplied(r1, g1, b1, 255);
                col += 2;
            }
            if even_w < width {
                let c_idx = even_w.min(chroma_row.len().saturating_sub(2));
                let (r_bias, g_bias, b_bias) =
                    coeff.chroma_biases(chroma_row[c_idx], chroma_row[c_idx + 1]);
                let (r0, g0, b0) = coeff.luma_with_biases(luma_row[even_w], r_bias, g_bias, b_bias);
                *row_ptr.add(even_w) = egui::Color32::from_rgba_premultiplied(r0, g0, b0, 255);
            }
        }
        out.set_len(count);
    }
    out
}

/// Packs an RGBA8 frame into Dual-NV12 (`primary_nv12` + `aux_nv12`) in BT.709 Full-Range using
/// the exact 2x2 parity layout of `crates/host-win/shaders/bgra_to_dual_nv12.hlsl`.
///
/// `rgba` is tightly packed top-down RGBA8 (`R, G, B, A`, alpha ignored) and both dimensions
/// must be even. Conversion uses floating-point BT.709 full-range coefficients and rounds to
/// nearest. Both outputs are cleared and resized to `width * height * 3 / 2` bytes; luma planes
/// have a row pitch of `width` bytes and chroma rows interleave Cb/Cr every two columns.
///
/// Each 2x2 pixel block is split by parity:
/// - `substream_id` 0 (`primary_nv12`): full-resolution luma of all four pixels, plus the
///   Cb/Cr pair of the top-left pixel `(even_x, even_y)` in the UV plane.
/// - `substream_id` 1 (`aux_nv12`): Cb/Cr pairs of the other three pixels packed into the luma
///   plane — top-right `(odd_x, even_y)` in the first luma row, bottom-left `(even_x, odd_y)`
///   in the second — and the bottom-right `(odd_x, odd_y)` pair in the UV plane.
///
/// # Panics
///
/// Panics when `width` or `height` is odd, or when `rgba` holds fewer than
/// `width * height * 4` bytes.
pub fn rgba_to_dual_nv12_bt709_full(
    rgba: &[u8],
    width: usize,
    height: usize,
    primary_nv12: &mut Vec<u8>,
    aux_nv12: &mut Vec<u8>,
) {
    assert!(
        width % 2 == 0 && height % 2 == 0,
        "Dual-NV12 requires even dimensions"
    );
    assert!(rgba.len() >= width * height * 4, "RGBA buffer too small");
    let luma_size = width * height;
    let total_nv12 = luma_size + luma_size / 2;
    primary_nv12.clear();
    primary_nv12.resize(total_nv12, 0);
    aux_nv12.clear();
    aux_nv12.resize(total_nv12, 0);

    let (p_y, p_uv) = primary_nv12.split_at_mut(luma_size);
    let (a_y, a_uv) = aux_nv12.split_at_mut(luma_size);

    let to_yuv = |r: u8, g: u8, b: u8| -> (u8, u8, u8) {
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
    };

    for by in 0..(height / 2) {
        let y0 = by * 2;
        let y1 = y0 + 1;
        for bx in 0..(width / 2) {
            let x0 = bx * 2;
            let x1 = x0 + 1;

            let px00 = &rgba[(y0 * width + x0) * 4..][..4];
            let px10 = &rgba[(y0 * width + x1) * 4..][..4];
            let px01 = &rgba[(y1 * width + x0) * 4..][..4];
            let px11 = &rgba[(y1 * width + x1) * 4..][..4];

            let (ly00, u00, v00) = to_yuv(px00[0], px00[1], px00[2]);
            let (ly10, u10, v10) = to_yuv(px10[0], px10[1], px10[2]);
            let (ly01, u01, v01) = to_yuv(px01[0], px01[1], px01[2]);
            let (ly11, u11, v11) = to_yuv(px11[0], px11[1], px11[2]);

            // Substream 0: full luma + parity 0 (even_x, even_y) UV
            p_y[y0 * width + x0] = ly00;
            p_y[y0 * width + x1] = ly10;
            p_y[y1 * width + x0] = ly01;
            p_y[y1 * width + x1] = ly11;
            p_uv[by * width + x0] = u00;
            p_uv[by * width + x1] = v00;

            // Substream 1: parity 1 & 2 UV packed into 2x2 Y plane, parity 3 UV in UV plane
            a_y[y0 * width + x0] = u10;
            a_y[y0 * width + x1] = v10;
            a_y[y1 * width + x0] = u01;
            a_y[y1 * width + x1] = v01;
            a_uv[by * width + x0] = u11;
            a_uv[by * width + x1] = v11;
        }
    }
}

/// CPU fallback reconstruction of Dual-NV12 (`primary` + `aux`) BT.709 Full-Range into
/// `Vec<egui::Color32>`.
///
/// Inverse of [`rgba_to_dual_nv12_bt709_full`]. Every pixel takes its luma from `prim_y`; its
/// Cb/Cr pair comes from the source selected by the 2x2 parity `((py & 1) << 1) | (px & 1)`:
/// 0 (top-left) from `prim_uv`, 1 (top-right) from the block's top row in `aux_y`, 2
/// (bottom-left) from the block's bottom row in `aux_y`, and 3 (bottom-right) from
/// `aux_uv`. Each plane has its own byte row stride. Reads from `aux_y` clamp their column to
/// `width - 1` and row to `height - 1`, so odd dimensions stay in bounds; `prim_uv` and
/// `aux_uv` are read at the block's even column and the following byte. The output is row-major
/// with `width * height` opaque `Color32` entries (alpha 255); zero width or height returns an
/// empty vector.
///
/// # Panics
///
/// Panics when any plane slice is shorter than its stride and the sampled rows require.
pub fn dual_nv12_to_color32_bt709_full(
    prim_y: &[u8],
    prim_y_stride: usize,
    prim_uv: &[u8],
    prim_uv_stride: usize,
    aux_y: &[u8],
    aux_y_stride: usize,
    aux_uv: &[u8],
    aux_uv_stride: usize,
    width: usize,
    height: usize,
) -> Vec<egui::Color32> {
    let count = width.saturating_mul(height);
    if count == 0 {
        return Vec::new();
    }
    let coeff = YuvToRgb::new(ColorMatrix::Bt709, ColorRange::Full);
    let mut out = Vec::<egui::Color32>::with_capacity(count);
    let max_x = width.saturating_sub(1);
    let max_y = height.saturating_sub(1);

    for py in 0..height {
        let by = py >> 1;
        let base_y = by << 1;
        for px in 0..width {
            let bx = px >> 1;
            let base_x = bx << 1;
            let parity = ((py & 1) << 1) | (px & 1);
            let y_val = prim_y[py * prim_y_stride + px];
            let (cb, cr) = match parity {
                0 => (
                    prim_uv[by * prim_uv_stride + base_x],
                    prim_uv[by * prim_uv_stride + base_x + 1],
                ),
                1 => (
                    aux_y[base_y * aux_y_stride + base_x],
                    aux_y[base_y * aux_y_stride + (base_x + 1).min(max_x)],
                ),
                2 => {
                    let ry = (base_y + 1).min(max_y);
                    (
                        aux_y[ry * aux_y_stride + base_x],
                        aux_y[ry * aux_y_stride + (base_x + 1).min(max_x)],
                    )
                }
                _ => (
                    aux_uv[by * aux_uv_stride + base_x],
                    aux_uv[by * aux_uv_stride + base_x + 1],
                ),
            };
            let (rb, gb, bb) = coeff.chroma_biases(cb, cr);
            let (r, g, b) = coeff.luma_with_biases(y_val, rb, gb, bb);
            out.push(egui::Color32::from_rgba_premultiplied(r, g, b, 255));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(width: usize, height: usize, b: u8, g: u8, r: u8) -> Vec<u8> {
        let mut frame = Vec::with_capacity(width * height * 4);
        for _ in 0..width * height {
            frame.extend_from_slice(&[b, g, r, 255]);
        }
        frame
    }

    #[test]
    fn limited_range_reference_values_match_the_standard() {
        let mut nv12 = Vec::new();
        bgra_to_nv12(
            &solid(2, 2, 255, 255, 255),
            2,
            2,
            ColorMatrix::Bt709,
            ColorRange::Limited,
            &mut nv12,
        );
        assert_eq!(&nv12[..4], &[235, 235, 235, 235]);
        assert_eq!(&nv12[4..], &[128, 128]);
        bgra_to_nv12(
            &solid(2, 2, 0, 0, 0),
            2,
            2,
            ColorMatrix::Bt709,
            ColorRange::Limited,
            &mut nv12,
        );
        assert_eq!(&nv12[..4], &[16, 16, 16, 16]);
        assert_eq!(&nv12[4..], &[128, 128]);

        bgra_to_nv12(
            &solid(2, 2, 0, 0, 255),
            2,
            2,
            ColorMatrix::Bt709,
            ColorRange::Limited,
            &mut nv12,
        );
        assert!((i32::from(nv12[0]) - 63).abs() <= 1, "luma {}", nv12[0]);
        assert!((i32::from(nv12[4]) - 102).abs() <= 1, "cb {}", nv12[4]);
        assert!((i32::from(nv12[5]) - 240).abs() <= 1, "cr {}", nv12[5]);

        bgra_to_nv12(
            &solid(2, 2, 255, 255, 255),
            2,
            2,
            ColorMatrix::Bt601,
            ColorRange::Full,
            &mut nv12,
        );
        assert_eq!(&nv12[..4], &[255, 255, 255, 255]);
    }

    #[test]
    fn roundtrip_keeps_colours_within_a_few_levels() {
        let (width, height) = (16, 8);
        let mut bgra = Vec::with_capacity(width * height * 4);
        for y in 0..height {
            for x in 0..width {
                bgra.extend_from_slice(&[
                    (x / 4 * 40) as u8,
                    (y / 4 * 60) as u8,
                    ((x / 4 + y / 4) * 20) as u8,
                    255,
                ]);
            }
        }
        for (matrix, range) in [
            (ColorMatrix::Bt709, ColorRange::Limited),
            (ColorMatrix::Bt601, ColorRange::Limited),
            (ColorMatrix::Bt709, ColorRange::Full),
            (ColorMatrix::Bt601, ColorRange::Full),
        ] {
            let mut nv12 = Vec::new();
            bgra_to_nv12(&bgra, width, height, matrix, range, &mut nv12);
            assert_eq!(nv12.len(), width * height * 3 / 2);
            let (luma, chroma) = nv12.split_at(width * height);
            let mut back = Vec::new();
            nv12_to_bgra(
                luma, width, chroma, width, width, height, matrix, range, &mut back,
            );
            let mut back_rgba = Vec::new();
            nv12_to_rgba(
                luma,
                width,
                chroma,
                width,
                width,
                height,
                matrix,
                range,
                &mut back_rgba,
            );
            let c32 = nv12_to_color32(luma, width, chroma, width, width, height, matrix, range);
            assert_eq!(back.len(), bgra.len());
            assert_eq!(back_rgba.len(), bgra.len());
            assert_eq!(c32.len(), width * height);
            for (i, ((a, b), rgba_px)) in back
                .chunks_exact(4)
                .zip(bgra.chunks_exact(4))
                .zip(back_rgba.chunks_exact(4))
                .enumerate()
            {
                for channel in 0..3 {
                    let diff = (i32::from(a[channel]) - i32::from(b[channel])).abs();
                    assert!(diff <= 3, "{matrix:?} {range:?}: {a:?} vs {b:?}");
                }
                assert_eq!(a[3], 255);
                assert_eq!(rgba_px, &[a[2], a[1], a[0], 255]);
                assert_eq!(c32[i].to_array(), [a[2], a[1], a[0], 255]);
            }
        }
    }

    #[test]
    fn conversion_honours_plane_strides() {
        let (width, height) = (4, 2);
        let luma_stride = 8;
        let chroma_stride = 8;
        let mut luma = vec![0u8; luma_stride * height];
        let mut chroma = vec![0u8; chroma_stride * height / 2];
        for row in 0..height {
            for col in 0..width {
                luma[row * luma_stride + col] = 235;
            }
        }
        for col in 0..width {
            chroma[col] = 128;
        }
        let mut bgra = Vec::new();
        nv12_to_bgra(
            &luma,
            luma_stride,
            &chroma,
            chroma_stride,
            width,
            height,
            ColorMatrix::Bt709,
            ColorRange::Limited,
            &mut bgra,
        );
        assert!(bgra.chunks_exact(4).all(|p| p == [255, 255, 255, 255]));
    }

    #[test]
    fn dual_nv12_cpu_subpixel_checkerboard_reconstructs_within_2_levels() {
        let (w, h) = (8usize, 8usize);
        let mut src_rgba = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                if (x + y) % 2 == 0 {
                    src_rgba.extend_from_slice(&[255, 0, 0, 255]); // 1px pure red
                } else {
                    src_rgba.extend_from_slice(&[0, 0, 255, 255]); // 1px pure blue
                }
            }
        }
        let mut prim = Vec::new();
        let mut aux = Vec::new();
        rgba_to_dual_nv12_bt709_full(&src_rgba, w, h, &mut prim, &mut aux);
        let (py, puv) = prim.split_at(w * h);
        let (ay, auv) = aux.split_at(w * h);
        let out = dual_nv12_to_color32_bt709_full(py, w, puv, w, ay, w, auv, w, w, h);
        for (px, exp) in out.iter().zip(src_rgba.chunks_exact(4)) {
            let got = px.to_array();
            for ch in 0..3 {
                assert!(
                    (i32::from(got[ch]) - i32::from(exp[ch])).abs() <= 2,
                    "got {got:?} expected {exp:?}"
                );
            }
            assert_eq!(got[3], 255);
        }
    }
}
