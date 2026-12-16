//! Tests for partial-region selection and cross-adapter copying in `idd_copy`.
//!
//! The unit tests are pure host-side logic. The ignored test requires a real D3D11 device but
//! only uses synthetic offscreen textures.

use super::*;
use std::time::Instant;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
    D3D11_USAGE_DEFAULT, D3D11CreateDevice,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::core::Interface;

/// Builds a `DirtyRect` literal for test inputs.
fn rect(x: i32, y: i32, width: u32, height: u32) -> DirtyRect {
    DirtyRect {
        x,
        y,
        width,
        height,
    }
}

/// Checks that the bounding box unions dirty rectangles with move destinations only.
#[test]
fn region_includes_move_destinations_and_dirty_pixels() {
    let movement = DXGI_OUTDUPL_MOVE_RECT {
        DestinationRect: RECT {
            left: 26,
            top: 16,
            right: 61,
            bottom: 22,
        },
        ..Default::default()
    };
    let b = bounding_box(
        (200, 100),
        &[rect(15, 18, 12, 10), rect(70, 12, 1, 1)],
        &[movement],
    )
    .unwrap();
    assert_eq!((b.left, b.top, b.right, b.bottom), (15, 12, 71, 28));
    assert_eq!((b.front, b.back), (0, 1));
    let b = bounding_box((200, 100), &[], &[movement]).unwrap();
    assert_eq!((b.left, b.top, b.right, b.bottom), (26, 16, 61, 22));
}

/// Checks baseline, protected-content and metadata-accounting guards of `update_region`.
#[test]
fn only_trust_a_matching_unmasked_baseline_and_complete_metadata() {
    let size = (3840, 2160);
    let dirty = [rect(40, 80, 9, 6)];
    let mut info = DXGI_OUTDUPL_FRAME_INFO {
        TotalMetadataBufferSize: size_of::<RECT>() as u32,
        ..Default::default()
    };
    let no_moves = |_: &mut [DXGI_OUTDUPL_MOVE_RECT]| panic!("unexpected move query");
    // First frame, a lost/failed previous image, a rotated output and a physical
    // output all arrive with no baseline. A resize mismatches the previous size.
    for baseline in [None, Some((1920, 1080))] {
        assert!(update_region(baseline, size, &info, Some(&dirty), no_moves).is_none());
    }
    assert!(update_region(Some(size), size, &info, None, no_moves).is_none());
    assert!(update_region(Some(size), size, &info, Some(&dirty), no_moves).is_some());
    info.ProtectedContentMaskedOut = true.into();
    assert!(update_region(Some(size), size, &info, Some(&dirty), no_moves).is_none());
    info.ProtectedContentMaskedOut = false.into();
    for bad in [0, 3, 17, 4096] {
        info.TotalMetadataBufferSize = bad;
        assert!(update_region(Some(size), size, &info, Some(&dirty), no_moves).is_none());
    }
    let move_bytes = size_of::<DXGI_OUTDUPL_MOVE_RECT>();
    info.TotalMetadataBufferSize = (size_of::<RECT>() + move_bytes) as u32;
    for short in [None, Some(0), Some(move_bytes - 1)] {
        assert!(update_region(Some(size), size, &info, Some(&dirty), |_| short).is_none());
    }
    let region = update_region(Some(size), size, &info, Some(&dirty), |moves| {
        assert_eq!(moves.len(), 1);
        moves[0].DestinationRect = RECT {
            left: 30,
            top: 83,
            right: 55,
            bottom: 101,
        };
        Some(move_bytes)
    })
    .unwrap();
    assert_eq!(
        (region.left, region.top, region.right, region.bottom),
        (30, 80, 55, 101)
    );
}

/// Checks that empty, out-of-bounds, overflowing and half-frame-or-larger regions fall back to
/// a full copy.
#[test]
fn large_invalid_and_missing_regions_use_full_copy() {
    let size = (7680, 4320);
    assert!(bounding_box(size, &[], &[]).is_none());
    let last_pixel = rect(7679, 4319, 1, 1);
    assert!(bounding_box(size, &[last_pixel], &[]).is_some());
    for r in [
        rect(0, 0, 7680, 2160),
        rect(0, 0, 7680, 4320),
        rect(-1, 12, 3, 1),
        rect(1, 1, 0, 1),
        rect(1, 2, u32::MAX, 1),
        rect(1, 4319, 1, 2),
        rect(7680, 1, 1, 1),
    ] {
        assert!(bounding_box(size, &[r], &[]).is_none());
    }
    assert!(bounding_box(size, &[last_pixel, rect(0, 0, 1, 1)], &[]).is_none());
}

/// Creates a hardware D3D11 device and immediate context for the ignored hardware test.
fn device() -> (ID3D11Device, ID3D11DeviceContext) {
    let (mut device, mut context) = (None, None);
    // SAFETY: creates a default hardware device with no adapter or software module; owned
    // interfaces are returned through the out-parameters and unwrapped after success.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .unwrap();
    }
    (device.unwrap(), context.unwrap())
}

/// Creates a texture from `desc` on `device`, panicking on failure.
fn texture(device: &ID3D11Device, desc: D3D11_TEXTURE2D_DESC) -> ID3D11Texture2D {
    let mut tex = None;
    // SAFETY: `desc` is a complete descriptor and the output pointer is a live local.
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) }.unwrap();
    tex.unwrap()
}

/// Maps a CPU-readable texture and asserts every row matches `expected` in BGRA order.
///
/// `expected` is a flat `row_width`-pixel-per-row buffer; rows are read with `RowPitch`
/// because the staging texture may pad them.
fn read_and_check(
    ctx: &ID3D11DeviceContext,
    tex: &ID3D11Texture2D,
    row_width: usize,
    expected: &[u32],
) {
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: `tex` is a staging texture on `ctx`; the mapping is unmapped before returning.
    unsafe {
        ctx.Map(tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .unwrap();
        for (y, row) in expected.chunks_exact(row_width).enumerate() {
            let ptr = mapped
                .pData
                .byte_add(y * mapped.RowPitch as usize)
                .cast::<u32>();
            // SAFETY: the mapped staging image has one row per `expected` row and at least
            // `row_width` pixels per row; the slice ends within the mapping.
            let actual = std::slice::from_raw_parts(ptr, row_width);
            assert!(actual == row, "BGRA mismatch on row {y}");
        }
        ctx.Unmap(tex, 0);
    }
}

/// Verifies partial copies match a full copy across odd and 4K/8K sizes, and prints median and
/// p95 full vs 192×64 transfer times on 4K for direct and foreign-adapter paths.
#[test]
#[ignore = "requires D3D11 hardware, uses only synthetic offscreen textures"]
fn offscreen_idd_pixels_and_transfer_time() {
    let (device_a, ctx_a) = device();
    let (device_b, ctx_b) = device();
    let dxgi: IDXGIDevice = device_a.cast().unwrap();
    let adapter = unsafe { dxgi.GetAdapter().unwrap().GetDesc().unwrap() };
    let name = String::from_utf16_lossy(&adapter.Description);
    println!("D3D11: {}", name.trim_end_matches('\0'));
    let mut foreign = ForeignAdapter::new(device_a.clone(), ctx_a.clone());
    for (width, height) in [(1919, 1079), (3840, 2160), (7680, 4320)] {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let read_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..desc
        };
        let src = texture(&device_a, desc);
        let mut pixels: Vec<u32> = (0..width * height)
            .map(|i| i.wrapping_mul(0x91e1_0da5))
            .collect();
        let patch = bounding_box((width, height), &[rect(451, 277, 192, 64)], &[]).unwrap();
        for (path, dev, ctx) in [
            ("direct", &device_a, &ctx_a),
            ("staging", &device_b, &ctx_b),
        ] {
            let dst = texture(dev, desc);
            let check = texture(dev, read_desc);
            let mut transfer = |region: Option<&D3D11_BOX>| {
                if path == "direct" {
                    copy_texture(ctx, &src, &dst, region);
                } else {
                    foreign.copy_to(ctx, &src, desc, &dst, region).unwrap();
                }
            };
            for region in [None, Some(&patch)] {
                if let Some(b) = region {
                    for y in b.top..b.bottom {
                        for x in b.left..b.right {
                            pixels[(y * width + x) as usize] ^=
                                if x % 2 == 0 { 0xff0000 } else { 0xff };
                        }
                    }
                }
                // SAFETY: `pixels` holds `width * height` u32 pixels matching `src`'s size and
                // `width * 4` row pitch; `check` and `dst` share size and format.
                unsafe {
                    ctx_a.UpdateSubresource(&src, 0, None, pixels.as_ptr().cast(), width * 4, 0);
                    transfer(region);
                    ctx.CopyResource(&check, &dst);
                }
                read_and_check(ctx, &check, width as usize, &pixels);
            }
            println!("{width}x{height} {path}: full and partial BGRA match");
            if width != 3840 {
                continue;
            }

            // Interleave both paths. Include a synchronous 1-pixel readback in each
            // sample to measure completion, not just asynchronous command submission.
            let fence = texture(
                dev,
                D3D11_TEXTURE2D_DESC {
                    Width: 1,
                    Height: 1,
                    ..read_desc
                },
            );
            let point = D3D11_BOX {
                left: patch.left,
                top: patch.top,
                right: patch.left + 1,
                bottom: patch.top + 1,
                front: 0,
                back: 1,
            };
            let pixel = pixels[(patch.top * width + patch.left) as usize];
            let mut samples = [Vec::new(), Vec::new()];
            for i in 0..110 {
                for index in [i % 2, 1 - i % 2] {
                    let start = Instant::now();
                    transfer([None, Some(&patch)][index]);
                    // SAFETY: `dst` and the 1×1 staging `fence` are live on `ctx`, and `point`
                    // addresses one in-bounds pixel of `dst`.
                    unsafe {
                        ctx.CopySubresourceRegion(&fence, 0, 0, 0, 0, &dst, 0, Some(&point));
                    }
                    read_and_check(ctx, &fence, 1, &[pixel]);
                    if i >= 10 {
                        samples[index].push(start.elapsed().as_nanos());
                    }
                }
            }
            for (label, mut times) in ["full", "192x64"].into_iter().zip(samples) {
                times.sort_unstable();
                println!(
                    "4K {path} {label} n=100 p50={:.1}us p95={:.1}us",
                    times[49] as f64 / 1000.,
                    times[94] as f64 / 1000.
                );
            }
        }
    }
}
