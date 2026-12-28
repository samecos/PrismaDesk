//! Bounded FIFO cache policy for remote cursor shapes and synthetic end-to-end tests for the
//! cursor fast-path sender/receiver pair.
//!
//! The host shape cache evicts the oldest shape hash once 64 distinct shapes have been sent; the
//! receiver uses [`CursorShapeFifo`] with the same capacity and FIFO order so a shape that is
//! still cached on the sender is also still cached on the receiver.

use std::collections::{HashMap, VecDeque};

/// Maximum number of distinct cursor shape hashes retained by sender and receiver caches.
pub const CURSOR_SHAPE_CACHE_CAPACITY: usize = 64;

/// FIFO cache keyed by cursor shape hash.
///
/// Inserting a new key at capacity evicts exactly one oldest key; replacing an existing key
/// keeps its original insertion position so the eviction order matches the sender's hash list.
#[derive(Debug, Clone)]
pub struct CursorShapeFifo<T> {
    capacity: usize,
    order: VecDeque<u64>,
    entries: HashMap<u64, T>,
}

impl<T> Default for CursorShapeFifo<T> {
    fn default() -> Self {
        Self::new(CURSOR_SHAPE_CACHE_CAPACITY)
    }
}

impl<T> CursorShapeFifo<T> {
    /// Creates an empty FIFO cache holding at most `capacity` entries.
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            order: VecDeque::with_capacity(capacity.min(64)),
            entries: HashMap::with_capacity(capacity.min(64)),
        }
    }

    /// Returns the number of cached entries.
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no shape is cached.
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns the cached value for `hash`, if present.
    pub fn get(&self, hash: u64) -> Option<&T> {
        self.entries.get(&hash)
    }

    /// Inserts or replaces `hash`, returning the single evicted oldest entry when full.
    ///
    /// Replacing an existing key does not change eviction order. A zero-capacity cache stores
    /// nothing and returns the inserted value as immediately evicted.
    pub fn insert(&mut self, hash: u64, value: T) -> Option<(u64, T)> {
        if self.capacity == 0 {
            return Some((hash, value));
        }
        if self.entries.contains_key(&hash) {
            self.entries.insert(hash, value);
            return None;
        }
        let mut evicted = None;
        if self.entries.len() >= self.capacity
            && let Some(oldest) = self.order.pop_front()
            && let Some(old) = self.entries.remove(&oldest)
        {
            evicted = Some((oldest, old));
        }
        self.order.push_back(hash);
        self.entries.insert(hash, value);
        evicted
    }

    /// Drops every cached entry.
    #[allow(dead_code)]
    pub fn clear(&mut self) {
        self.order.clear();
        self.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::cursor_overlay;
    use crate::viewer::RemoteCursorSlot;
    use prismadesk_proto::{CursorFastUpdate, CursorPixelFormat, CursorShapePayload};

    fn sample_shape(seed: u8, hotspot_x: u16, hotspot_y: u16) -> CursorShapePayload {
        let mut pixels = vec![0u8; 4 * 4 * 4];
        for (idx, px) in pixels.chunks_exact_mut(4).enumerate() {
            px[0] = seed;
            px[1] = seed.wrapping_add(idx as u8);
            px[2] = seed.wrapping_mul(3);
            px[3] = 255;
        }
        CursorShapePayload {
            format: CursorPixelFormat::Rgba8,
            width: 4,
            height: 4,
            hotspot_x,
            hotspot_y,
            pixels,
        }
    }

    #[test]
    fn fifo_cache_evicts_one_oldest_entry_and_preserves_order_when_replaced() {
        let mut cache = CursorShapeFifo::new(3);
        assert!(cache.insert(1, "a").is_none());
        assert!(cache.insert(2, "b").is_none());
        assert!(cache.insert(3, "c").is_none());
        assert_eq!(cache.len(), 3);

        // Replacing an existing key keeps its original FIFO position.
        assert!(cache.insert(1, "a2").is_none());
        assert_eq!(cache.get(1), Some(&"a2"));

        // Replacing key 1 kept its original FIFO position, so adding key 4 evicts only key 1
        // instead of clearing the whole table.
        assert_eq!(cache.insert(4, "d"), Some((1, "a2")));
        assert_eq!(cache.get(1), None);
        assert_eq!(cache.get(2), Some(&"b"));
        assert_eq!(cache.get(3), Some(&"c"));
        assert_eq!(cache.get(4), Some(&"d"));
        assert_eq!(cache.len(), 3);

        cache.clear();
        assert!(cache.is_empty());
    }

    #[test]
    fn receiver_keeps_second_shape_after_65_distinct_shapes() {
        let slot = RemoteCursorSlot::new(None);
        let shapes: Vec<_> = (0..65)
            .map(|index| sample_shape(index as u8, (index % 5) as u16, (index % 7) as u16))
            .collect();
        let hashes: Vec<u64> = (0..65).map(|index| 0x1000 + index as u64).collect();
        for (index, shape) in shapes.iter().enumerate() {
            slot.update(&CursorFastUpdate {
                surface_id: 3,
                x: index as i32,
                y: index as i32,
                visible: true,
                shape_hash: hashes[index],
                shape: Some(shape.clone()),
            });
        }

        // The sender FIFO now holds shapes #2..#65 (only #1 was evicted), so reusing shape #2
        // arrives without a bitmap payload. The receiver must still resolve it from its cache.
        let second_hash = hashes[1];
        slot.update(&CursorFastUpdate {
            surface_id: 3,
            x: 40,
            y: 50,
            visible: true,
            shape_hash: second_hash,
            shape: None,
        });
        let snap = slot.snapshot();
        assert_eq!(snap.shape_hash, second_hash);
        assert_eq!((snap.x, snap.y), (40, 50));
        let decoded = snap
            .shape
            .expect("receiver must retain shape #2 after 65 distinct shapes");
        assert_eq!((decoded.width, decoded.height), (4, 4));
        assert_eq!((decoded.hotspot_x, decoded.hotspot_y), (1, 1));
        assert_eq!(decoded.rgba[0], 1);
    }

    #[test]
    fn receiver_lost_first_shape_stays_missing_until_a_refresh_packet_arrives() {
        let slot = RemoteCursorSlot::new(None);
        let shape = sample_shape(9, 3, 4);
        let hash = 0xABCD;

        // The first shape packet is lost; only a shapeless keepalive reaches the slot.
        slot.update(&CursorFastUpdate {
            surface_id: 2,
            x: 10,
            y: 20,
            visible: true,
            shape_hash: hash,
            shape: None,
        });
        let snap = slot.snapshot();
        assert!(snap.has_updates && snap.visible);
        assert!(snap.shape.is_none());
        assert!(
            !cursor_overlay::remote_cursor_should_paint(
                snap.has_updates,
                snap.visible,
                snap.shape.is_some(),
                true,
                true
            ),
            "a visible remote cursor without a bitmap must not claim to be drawn"
        );

        // A later full-shape refresh with the same hash restores the bitmap and hotspot.
        slot.update(&CursorFastUpdate {
            surface_id: 2,
            x: 12,
            y: 22,
            visible: true,
            shape_hash: hash,
            shape: Some(shape),
        });
        let snap = slot.snapshot();
        let decoded = snap
            .shape
            .as_ref()
            .expect("shape refresh packet restores bitmap");
        assert_eq!((decoded.hotspot_x, decoded.hotspot_y), (3, 4));
        assert_eq!((snap.x, snap.y), (12, 22));
        assert!(cursor_overlay::remote_cursor_should_paint(
            snap.has_updates,
            snap.visible,
            snap.shape.is_some(),
            true,
            true
        ));
    }

    #[test]
    fn e05_remote_explicit_hide_stops_painting_and_keeps_local_pointer() {
        let slot = RemoteCursorSlot::new(None);
        let shape = sample_shape(11, 2, 5);
        let hash = 0x55AA;

        // Remote cursor starts visible with a bitmap: painted, local OS pointer hidden.
        slot.update(&CursorFastUpdate {
            surface_id: 1,
            x: 120,
            y: 240,
            visible: true,
            shape_hash: hash,
            shape: Some(shape),
        });
        let visible_snap = slot.snapshot();
        let drawn_visible = cursor_overlay::remote_cursor_should_paint(
            visible_snap.has_updates,
            visible_snap.visible,
            visible_snap.shape.is_some(),
            true,
            true,
        );
        assert!(drawn_visible);
        assert!(cursor_overlay::hide_local_cursor(
            drawn_visible,
            true,
            true,
            false
        ));

        // Remote host explicitly hides the cursor (e.g. typing or full-screen video): stop painting
        // the remote cursor bitmap and keep the local pointer visible per cursor_overlay contract.
        slot.update(&CursorFastUpdate {
            surface_id: 1,
            x: 125,
            y: 245,
            visible: false,
            shape_hash: hash,
            shape: None,
        });
        let hidden_snap = slot.snapshot();
        assert!(hidden_snap.has_updates);
        assert!(!hidden_snap.visible);
        let drawn_hidden = cursor_overlay::remote_cursor_should_paint(
            hidden_snap.has_updates,
            hidden_snap.visible,
            hidden_snap.shape.is_some(),
            true,
            true,
        );
        assert!(
            !drawn_hidden,
            "explicitly hidden remote cursor must not be painted"
        );
        assert!(
            !cursor_overlay::hide_local_cursor(drawn_hidden, true, true, false),
            "local OS pointer remains visible while remote cursor is not drawn"
        );

        // When remote makes the cursor visible again without resending the bitmap, the cached
        // shape and hotspot immediately resume painting cleanly.
        slot.update(&CursorFastUpdate {
            surface_id: 1,
            x: 140,
            y: 260,
            visible: true,
            shape_hash: hash,
            shape: None,
        });
        let resumed_snap = slot.snapshot();
        assert!(resumed_snap.visible);
        let resumed_shape = resumed_snap
            .shape
            .as_ref()
            .expect("hiding must preserve the cached shape for resume");
        assert_eq!((resumed_shape.hotspot_x, resumed_shape.hotspot_y), (2, 5));
        let drawn_resumed = cursor_overlay::remote_cursor_should_paint(
            resumed_snap.has_updates,
            resumed_snap.visible,
            resumed_snap.shape.is_some(),
            true,
            true,
        );
        assert!(drawn_resumed);
        assert!(cursor_overlay::hide_local_cursor(
            drawn_resumed,
            true,
            true,
            false
        ));
    }

    #[cfg(windows)]
    #[test]
    fn host_cache_rate_limited_refresh_recovers_lost_first_shape_and_matches_receiver_fifo() {
        use prismadesk_host::CursorShapeCache;
        use std::time::Duration;

        // Zero interval forces a due refresh on the next shapeless update.
        let mut cache = CursorShapeCache::with_shape_refresh_interval(Duration::ZERO);
        let shape = sample_shape(5, 2, 3);
        let slot = RemoteCursorSlot::new(None);

        let first = cache.build_update(7, 10, 20, true, Some(shape.clone()));
        assert!(first.shape.is_some());
        // Initial packet dropped on the fast path; a keepalive/pointer update refreshes it.
        let refresh = cache.build_update(7, 11, 21, true, None);
        assert_eq!(refresh.shape_hash, first.shape_hash);
        assert!(
            refresh.shape.is_some(),
            "due periodic refresh must carry the full bitmap"
        );
        slot.update(&refresh);
        let snap = slot.snapshot();
        let decoded = snap.shape.expect("rate-limited refresh restores bitmap");
        assert_eq!((decoded.width, decoded.height), (4, 4));
        assert_eq!((decoded.hotspot_x, decoded.hotspot_y), (2, 3));
        assert_eq!(decoded.rgba[0], 5);

        // With the default refresh interval an unchanged shape is still omitted.
        let mut cache = CursorShapeCache::new();
        let a = cache.build_update(0, 1, 1, true, Some(sample_shape(1, 1, 1)));
        let b = cache.build_update(0, 2, 2, true, Some(sample_shape(1, 1, 1)));
        assert!(a.shape.is_some());
        assert!(b.shape.is_none());

        // Sender and receiver FIFO eviction stay in lockstep across 65 shapes.
        let mut cache = CursorShapeCache::new();
        let slot = RemoteCursorSlot::new(None);
        let mut shapes = Vec::new();
        for index in 0..65u8 {
            let shape = sample_shape(index, u16::from(index % 5), u16::from(index % 7));
            let update = cache.build_update(1, i32::from(index), 0, true, Some(shape.clone()));
            assert!(update.shape.is_some());
            slot.update(&update);
            shapes.push(shape);
        }
        let reuse = cache.build_update(1, 99, 99, true, Some(shapes[1].clone()));
        assert!(
            reuse.shape.is_none(),
            "sender still caches shape #2 after evicting only shape #1"
        );
        slot.update(&reuse);
        let decoded = slot
            .snapshot()
            .shape
            .expect("receiver cache still holds shape #2");
        assert_eq!(decoded.rgba[0], 1);
    }
}
