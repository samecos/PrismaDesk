//! CPU colour conversion between BGRA and NV12 (4:2:0), used by the native Windows encoder and
//! decoder.
//!
//! The coefficients follow the usual 8-bit fixed-point forms of BT.601 / BT.709 for limited and
//! full range, so a frame converted here matches what FFmpeg's swscale produces for the same
//! matrix and range.

// Only the Windows Media Foundation paths convert on the CPU; the unit tests below run on every
// platform.
#![cfg_attr(not(windows), allow(dead_code))]

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorMatrix {
    Bt601,
    Bt709,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorRange {
    /// 16..=235 luma, 16..=240 chroma (the default for video).
    Limited,
    /// 0..=255 everywhere.
    Full,
}

/// RGB -> Y'CbCr coefficients scaled by 256, plus the offsets added after the shift.
struct RgbToYuv {
    y: [i32; 3],
    u: [i32; 3],
    v: [i32; 3],
    y_offset: i32,
    uv_offset: i32,
}

impl RgbToYuv {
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

    #[inline]
    fn convert(&self, r: i32, g: i32, b: i32) -> (u8, u8, u8) {
        let y = ((self.y[0] * r + self.y[1] * g + self.y[2] * b + 128) >> 8) + self.y_offset;
        let u = ((self.u[0] * r + self.u[1] * g + self.u[2] * b + 128) >> 8) + self.uv_offset;
        let v = ((self.v[0] * r + self.v[1] * g + self.v[2] * b + 128) >> 8) + self.uv_offset;
        (y.clamp(0, 255) as u8, u.clamp(0, 255) as u8, v.clamp(0, 255) as u8)
    }
}

/// Y'CbCr -> RGB coefficients scaled by 256.
struct YuvToRgb {
    y_scale: i32,
    y_offset: i32,
    r_cr: i32,
    g_cb: i32,
    g_cr: i32,
    b_cb: i32,
}

impl YuvToRgb {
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

    #[inline]
    fn convert(&self, y: i32, cb: i32, cr: i32) -> (u8, u8, u8) {
        let luma = (y - self.y_offset) * self.y_scale;
        let cb = cb - 128;
        let cr = cr - 128;
        let r = (luma + self.r_cr * cr + 128) >> 8;
        let g = (luma - self.g_cb * cb - self.g_cr * cr + 128) >> 8;
        let b = (luma + self.b_cb * cb + 128) >> 8;
        (r.clamp(0, 255) as u8, g.clamp(0, 255) as u8, b.clamp(0, 255) as u8)
    }
}

/// Packs a tightly packed top-down BGRA frame into NV12: `width * height` luma bytes followed by
/// `width * height / 2` interleaved Cb/Cr bytes. `width` and `height` must be even.
pub fn bgra_to_nv12(
    bgra: &[u8],
    width: usize,
    height: usize,
    matrix: ColorMatrix,
    range: ColorRange,
    out: &mut Vec<u8>,
) {
    assert!(width % 2 == 0 && height % 2 == 0, "NV12 needs even dimensions");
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
            let sample = |base: usize, offset: usize| -> (i32, i32, i32, i32) {
                let p = base + offset * 4;
                (
                    i32::from(bgra[p + 2]),
                    i32::from(bgra[p + 1]),
                    i32::from(bgra[p]),
                    i32::from(bgra[p + 3]),
                )
            };
            let (r00, g00, b00, _) = sample(top, col);
            let (r01, g01, b01, _) = sample(top, col + 1);
            let (r10, g10, b10, _) = sample(bottom, col);
            let (r11, g11, b11, _) = sample(bottom, col + 1);
            let (y00, u00, v00) = coefficients.convert(r00, g00, b00);
            let (y01, u01, v01) = coefficients.convert(r01, g01, b01);
            let (y10, u10, v10) = coefficients.convert(r10, g10, b10);
            let (y11, u11, v11) = coefficients.convert(r11, g11, b11);
            luma_top[col] = y00;
            luma_top[col + 1] = y01;
            luma_bottom[col] = y10;
            luma_bottom[col + 1] = y11;
            chroma_row[col] = ((u32::from(u00) + u32::from(u01) + u32::from(u10) + u32::from(u11) + 2) / 4) as u8;
            chroma_row[col + 1] =
                ((u32::from(v00) + u32::from(v01) + u32::from(v10) + u32::from(v11) + 2) / 4) as u8;
        }
    }
}

/// Expands an NV12 picture into tightly packed top-down BGRA. `luma` and `chroma` are the two
/// planes with their row strides; the chroma plane holds `width` bytes per row (interleaved Cb/Cr
/// for `width / 2` sample pairs).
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
    assert!(luma.len() >= (height - 1) * luma_stride + width, "luma plane too small");
    assert!(
        chroma.len() >= (height / 2 - 1) * chroma_stride + width,
        "chroma plane too small"
    );
    out.clear();
    out.resize(width * height * 4, 255);
    let coefficients = YuvToRgb::new(matrix, range);

    for row in 0..height {
        let luma_row = &luma[row * luma_stride..row * luma_stride + width];
        let chroma_row = &chroma[(row / 2) * chroma_stride..(row / 2) * chroma_stride + width];
        let dst = &mut out[row * width * 4..(row + 1) * width * 4];
        for col in 0..width {
            let cb = i32::from(chroma_row[col & !1]);
            let cr = i32::from(chroma_row[(col & !1) + 1]);
            let (r, g, b) = coefficients.convert(i32::from(luma_row[col]), cb, cr);
            let p = &mut dst[col * 4..col * 4 + 4];
            p[0] = b;
            p[1] = g;
            p[2] = r;
            p[3] = 255;
        }
    }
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
        // White and black in limited range: luma 235 / 16, neutral chroma 128.
        bgra_to_nv12(&solid(2, 2, 255, 255, 255), 2, 2, ColorMatrix::Bt709, ColorRange::Limited, &mut nv12);
        assert_eq!(&nv12[..4], &[235, 235, 235, 235]);
        assert_eq!(&nv12[4..], &[128, 128]);
        bgra_to_nv12(&solid(2, 2, 0, 0, 0), 2, 2, ColorMatrix::Bt709, ColorRange::Limited, &mut nv12);
        assert_eq!(&nv12[..4], &[16, 16, 16, 16]);
        assert_eq!(&nv12[4..], &[128, 128]);

        // Pure red, BT.709 limited: Y' = 63, Cb = 102, Cr = 240 (within rounding).
        bgra_to_nv12(&solid(2, 2, 0, 0, 255), 2, 2, ColorMatrix::Bt709, ColorRange::Limited, &mut nv12);
        assert!((i32::from(nv12[0]) - 63).abs() <= 1, "luma {}", nv12[0]);
        assert!((i32::from(nv12[4]) - 102).abs() <= 1, "cb {}", nv12[4]);
        assert!((i32::from(nv12[5]) - 240).abs() <= 1, "cr {}", nv12[5]);

        // Full range white is 255.
        bgra_to_nv12(&solid(2, 2, 255, 255, 255), 2, 2, ColorMatrix::Bt601, ColorRange::Full, &mut nv12);
        assert_eq!(&nv12[..4], &[255, 255, 255, 255]);
    }

    #[test]
    fn roundtrip_keeps_colours_within_a_few_levels() {
        // Blocks of 4x4 identical pixels: 4:2:0 chroma subsampling is then lossless, so the
        // result only reflects the rounding of the conversion itself.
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
            nv12_to_bgra(luma, width, chroma, width, width, height, matrix, range, &mut back);
            assert_eq!(back.len(), bgra.len());
            for (a, b) in back.chunks_exact(4).zip(bgra.chunks_exact(4)) {
                for channel in 0..3 {
                    let diff = (i32::from(a[channel]) - i32::from(b[channel])).abs();
                    assert!(diff <= 3, "{matrix:?} {range:?}: {a:?} vs {b:?}");
                }
                assert_eq!(a[3], 255);
            }
        }
    }

    #[test]
    fn conversion_honours_plane_strides() {
        // A decoder may hand out planes whose rows are padded; only the first width bytes count.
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
}
