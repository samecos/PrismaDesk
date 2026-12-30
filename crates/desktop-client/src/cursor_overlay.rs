//! Pure cursor overlay decisions shared by the main remote canvas rendering path.
//!
//! A visible remote pointer is only painted when its bitmap, matching tile and target surface are
//! all available; the local OS pointer is hidden only when that paint actually happened.

/// Returns whether the remote cursor can be painted on the matching tile this frame.
pub fn remote_cursor_should_paint(
    has_updates: bool,
    visible: bool,
    shape_available: bool,
    tile_matches: bool,
    tile_size_valid: bool,
) -> bool {
    has_updates && visible && shape_available && tile_matches && tile_size_valid
}

/// Returns whether the local OS pointer must be hidden because the remote one was painted.
pub fn hide_local_cursor(
    remote_drawn: bool,
    captured: bool,
    hovered: bool,
    pin_bar_covers_pointer: bool,
) -> bool {
    remote_drawn && captured && hovered && !pin_bar_covers_pointer
}

/// Computes the destination rectangle of a remote cursor bitmap inside `tile_image_rect`.
///
/// The hotspot is scaled by the final bitmap-to-shape ratio, so it lands on the scaled cursor
/// position even when the bitmap is clamped to its minimum logical size at the current
/// pixels-per-point.
#[allow(clippy::too_many_arguments)]
pub fn cursor_image_rect(
    tile_image_rect: egui::Rect,
    remote_width: u32,
    remote_height: u32,
    cursor_x: i32,
    cursor_y: i32,
    shape_width: u16,
    shape_height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
    ppp: f32,
) -> egui::Rect {
    let scale_x = if remote_width > 0 {
        tile_image_rect.width() / remote_width as f32
    } else {
        0.0
    };
    let scale_y = if remote_height > 0 {
        tile_image_rect.height() / remote_height as f32
    } else {
        0.0
    };
    let ppp = ppp.max(1.0);
    let cur_w = (shape_width as f32 * scale_x).max(shape_width as f32 / ppp);
    let cur_h = (shape_height as f32 * scale_y).max(shape_height as f32 / ppp);
    let bitmap_scale_x = if shape_width > 0 {
        cur_w / shape_width as f32
    } else {
        0.0
    };
    let bitmap_scale_y = if shape_height > 0 {
        cur_h / shape_height as f32
    } else {
        0.0
    };
    let pos_x =
        tile_image_rect.min.x + cursor_x as f32 * scale_x - hotspot_x as f32 * bitmap_scale_x;
    let pos_y =
        tile_image_rect.min.y + cursor_y as f32 * scale_y - hotspot_y as f32 * bitmap_scale_y;
    egui::Rect::from_min_size(egui::pos2(pos_x, pos_y), egui::vec2(cur_w, cur_h))
}

/// Computes the native OS hardware cursor size in logical points for the current tile scale.
///
/// Mirrors the sizing floor in [`cursor_image_rect`] so the OS cursor matches the remote screen
/// scale on 1x/2x Retina and downscaled 4K views, clamped to `1..=128` points per axis.
pub fn hardware_cursor_point_size(
    tile_image_rect: egui::Rect,
    remote_width: u32,
    remote_height: u32,
    shape_width: u16,
    shape_height: u16,
    ppp: f32,
) -> [u16; 2] {
    let scale_x = if remote_width > 0 {
        tile_image_rect.width() / remote_width as f32
    } else {
        1.0
    };
    let scale_y = if remote_height > 0 {
        tile_image_rect.height() / remote_height as f32
    } else {
        1.0
    };
    let ppp = ppp.max(1.0);
    let w = (f32::from(shape_width) * scale_x)
        .max(f32::from(shape_width) / ppp)
        .round()
        .clamp(1.0, 128.0) as u16;
    let h = (f32::from(shape_height) * scale_y)
        .max(f32::from(shape_height) / ppp)
        .round()
        .clamp(1.0, 128.0) as u16;
    [w, h]
}

/// Builds an OS-native [`egui::CustomCursorImage`] scaled to `(target_width_pts, target_height_pts)`.
///
/// Returns `None` for empty dimensions or truncated pixel buffers. When `premultiply_alpha` is
/// `true` (used on macOS where `NSBitmapImageRep` defaults to premultiplied RGBA), RGB channels
/// are premultiplied by alpha to avoid bright fringes on translucent cursor shadows.
#[allow(clippy::too_many_arguments)]
pub fn build_hardware_cursor_image(
    shape_width: u16,
    shape_height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
    rgba: &[u8],
    target_width_pts: u16,
    target_height_pts: u16,
    premultiply_alpha: bool,
) -> Option<egui::CustomCursorImage> {
    let src_w = usize::from(shape_width);
    let src_h = usize::from(shape_height);
    let dst_w = usize::from(target_width_pts.clamp(1, 128));
    let dst_h = usize::from(target_height_pts.clamp(1, 128));
    if src_w == 0 || src_h == 0 {
        return None;
    }
    let needed = src_w.checked_mul(src_h)?.checked_mul(4)?;
    if rgba.len() < needed {
        return None;
    }

    let mut out = vec![0u8; dst_w * dst_h * 4];
    if src_w == dst_w && src_h == dst_h {
        out.copy_from_slice(&rgba[..needed]);
    } else {
        for dy in 0..dst_h {
            let sy = ((dy as f32 + 0.5) * src_h as f32 / dst_h as f32 - 0.5)
                .clamp(0.0, src_h.saturating_sub(1) as f32);
            let y0 = sy.floor() as usize;
            let y1 = (y0 + 1).min(src_h - 1);
            let wy = sy - y0 as f32;
            for dx in 0..dst_w {
                let sx = ((dx as f32 + 0.5) * src_w as f32 / dst_w as f32 - 0.5)
                    .clamp(0.0, src_w.saturating_sub(1) as f32);
                let x0 = sx.floor() as usize;
                let x1 = (x0 + 1).min(src_w - 1);
                let wx = sx - x0 as f32;

                let p00 = &rgba[(y0 * src_w + x0) * 4..][..4];
                let p10 = &rgba[(y0 * src_w + x1) * 4..][..4];
                let p01 = &rgba[(y1 * src_w + x0) * 4..][..4];
                let p11 = &rgba[(y1 * src_w + x1) * 4..][..4];

                let w00 = (1.0 - wx) * (1.0 - wy);
                let w10 = wx * (1.0 - wy);
                let w01 = (1.0 - wx) * wy;
                let w11 = wx * wy;

                let dst = &mut out[(dy * dst_w + dx) * 4..][..4];
                for c in 0..4 {
                    let v = f32::from(p00[c]) * w00
                        + f32::from(p10[c]) * w10
                        + f32::from(p01[c]) * w01
                        + f32::from(p11[c]) * w11;
                    dst[c] = v.round().clamp(0.0, 255.0) as u8;
                }
            }
        }
    }

    if premultiply_alpha {
        for px in out.chunks_exact_mut(4) {
            let a = u16::from(px[3]);
            if a < 255 {
                px[0] = ((u16::from(px[0]) * a + 127) / 255) as u8;
                px[1] = ((u16::from(px[1]) * a + 127) / 255) as u8;
                px[2] = ((u16::from(px[2]) * a + 127) / 255) as u8;
            }
        }
    }

    let hot_x = ((f32::from(hotspot_x) * dst_w as f32 / src_w as f32).round() as i32)
        .clamp(0, dst_w.saturating_sub(1) as i32) as u16;
    let hot_y = ((f32::from(hotspot_y) * dst_h as f32 / src_h as f32).round() as i32)
        .clamp(0, dst_h.saturating_sub(1) as i32) as u16;

    Some(egui::CustomCursorImage {
        rgba: std::sync::Arc::from(out),
        size: [dst_w as u16, dst_h as u16],
        hotspot: [hot_x, hot_y],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visible_remote_cursor_hides_local_pointer_only_after_it_is_actually_drawn() {
        // Missing bitmap: neither painted nor hiding the local pointer.
        assert!(!remote_cursor_should_paint(true, true, false, true, true));
        assert!(!hide_local_cursor(false, true, true, false));

        // Remote hidden: respect the host's hidden state and keep the local pointer.
        assert!(!remote_cursor_should_paint(true, false, true, true, true));
        assert!(!hide_local_cursor(false, true, true, false));

        // Drawn on another tile: local pointer stays visible on this tile.
        assert!(!remote_cursor_should_paint(true, true, true, false, true));

        // Fully painted: exactly one pointer (remote) and local hidden while captured.
        assert!(remote_cursor_should_paint(true, true, true, true, true));
        assert!(hide_local_cursor(true, true, true, false));
        assert!(!hide_local_cursor(true, true, true, true));
        assert!(!hide_local_cursor(true, false, true, false));
        assert!(!hide_local_cursor(true, true, false, false));
    }

    #[test]
    fn cursor_rect_tracks_hotspot_across_tiles_and_scales() {
        // 1:1 tile at the origin.
        let tile_a = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1920.0, 1080.0));
        let rect_a = cursor_image_rect(tile_a, 1920, 1080, 500, 300, 32, 32, 10, 20, 1.0);
        assert!((rect_a.min.x - 490.0).abs() < 0.001);
        assert!((rect_a.min.y - 280.0).abs() < 0.001);
        assert!((rect_a.width() - 32.0).abs() < 0.001);
        assert!((rect_a.height() - 32.0).abs() < 0.001);

        // Downscaled 4K tile at a non-zero origin on another screen.
        let tile_b = egui::Rect::from_min_size(egui::pos2(1000.0, 200.0), egui::vec2(960.0, 540.0));
        let rect_b = cursor_image_rect(tile_b, 3840, 2160, 1000, 600, 32, 32, 10, 20, 1.0);
        assert!((rect_b.min.x - 1240.0).abs() < 0.001);
        assert!((rect_b.min.y - 330.0).abs() < 0.001);
        // Never smaller than the logical 32pt shape on a 1x display.
        assert!((rect_b.width() - 32.0).abs() < 0.001);
        assert!((rect_b.height() - 32.0).abs() < 0.001);

        // At 2x DPI the logical minimum halves, matching the HiDPI layout.
        let rect_b_hidpi = cursor_image_rect(tile_b, 3840, 2160, 1000, 600, 32, 32, 10, 20, 2.0);
        assert!((rect_b_hidpi.min.x - 1245.0).abs() < 0.001);
        assert!((rect_b_hidpi.min.y - 340.0).abs() < 0.001);
        assert!((rect_b_hidpi.width() - 16.0).abs() < 0.001);
        assert!((rect_b_hidpi.height() - 16.0).abs() < 0.001);

        // Hotspot crossing the left edge moves the cursor rect outside the tile so it is skipped.
        let outside = cursor_image_rect(tile_a, 1920, 1080, -40, -40, 32, 32, 0, 0, 1.0);
        assert!(!tile_a.intersects(outside));
    }

    #[test]
    fn cursor_rect_preserves_asymmetric_hotspot_when_bitmap_size_is_clamped() {
        let tile = egui::Rect::from_min_size(egui::pos2(1000.0, 200.0), egui::vec2(960.0, 540.0));
        let rect = cursor_image_rect(tile, 3840, 2160, 1000, 600, 32, 32, 24, 8, 1.0);

        // The 0.25 remote scale would produce an 8x8 bitmap, so the 32pt minimum clamps both axes.
        assert!((rect.width() - 32.0).abs() < 0.001);
        assert!((rect.height() - 32.0).abs() < 0.001);
        assert!((rect.min.x - 1226.0).abs() < 0.001);
        assert!((rect.min.y - 342.0).abs() < 0.001);

        let painted_hotspot = egui::pos2(
            rect.min.x + 24.0 * rect.width() / 32.0,
            rect.min.y + 8.0 * rect.height() / 32.0,
        );
        assert!((painted_hotspot.x - 1250.0).abs() < 0.001);
        assert!((painted_hotspot.y - 350.0).abs() < 0.001);
    }

    #[test]
    fn hardware_cursor_sizing_hotspot_scaling_and_premultiply() {
        let tile = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(960.0, 540.0));
        // 4K remote downscaled to 960x540 at 2x Retina: 32px cursor -> 16pt floor.
        assert_eq!(
            hardware_cursor_point_size(tile, 3840, 2160, 32, 32, 2.0),
            [16, 16]
        );
        // Same tile at 1x display -> 32pt floor.
        assert_eq!(
            hardware_cursor_point_size(tile, 3840, 2160, 32, 32, 1.0),
            [32, 32]
        );
        // Oversized cursor clamps to 128pt.
        assert_eq!(
            hardware_cursor_point_size(tile, 960, 540, 256, 200, 1.0),
            [128, 128]
        );

        let mut src = vec![0u8; 4 * 4 * 4];
        for px in src.chunks_exact_mut(4) {
            px.copy_from_slice(&[200, 100, 50, 128]);
        }
        let same_size = build_hardware_cursor_image(4, 4, 2, 3, &src, 4, 4, true).unwrap();
        assert_eq!(same_size.size, [4, 4]);
        assert_eq!(same_size.hotspot, [2, 3]);
        assert_eq!(&same_size.rgba[0..4], &[100, 50, 25, 128]);

        let scaled = build_hardware_cursor_image(4, 4, 2, 3, &src, 2, 2, false).unwrap();
        assert_eq!(scaled.size, [2, 2]);
        assert_eq!(scaled.hotspot, [1, 1]);
        assert_eq!(&scaled.rgba[0..4], &[200, 100, 50, 128]);

        assert!(build_hardware_cursor_image(0, 4, 0, 0, &src, 4, 4, false).is_none());
        assert!(build_hardware_cursor_image(4, 4, 0, 0, &src[..8], 4, 4, false).is_none());
    }
}
