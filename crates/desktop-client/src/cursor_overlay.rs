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
}
