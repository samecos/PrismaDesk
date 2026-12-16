//! Partial updates and cross-adapter transfers for the DXGI capture path.
//!
//! Small IDD updates are copied from DXGI's current image as one bounding box, which limits
//! command overhead to a single transfer even on scrolls. Moves are never replayed on the cached
//! texture: the acquired image already contains their composited result, so only destination
//! rectangles are read. Updates whose metadata is incomplete, protected, resized or larger than
//! half the frame fall back to a full texture copy (`CopyResource`).

use super::CaptureError;
use prismadesk_proto::DirtyRect;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::{DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_MOVE_RECT};

#[cfg(test)]
mod tests;

/// Chooses the region to copy for a delta update, or `None` for a full copy.
///
/// Only uses a partial update when `baseline` equals the current frame `size`, protected
/// content is not masked, every byte of `info.TotalMetadataBufferSize` is accounted for by the
/// parsed `dirty` rectangles plus `read_moves` output, and the move list fits a 32-entry stack
/// buffer. `read_moves` fills the slice with DXGI move records and returns the byte count DXGI
/// wrote, which must equal the remaining metadata bytes exactly.
///
/// The box is derived only from dirty rectangles and move destination rectangles via
/// [`bounding_box`]; move source rectangles are ignored, and malformed or overly large regions
/// yield `None`.
pub(super) fn update_region(
    baseline: Option<(u32, u32)>,
    size: (u32, u32),
    info: &DXGI_OUTDUPL_FRAME_INFO,
    dirty: Option<&[DirtyRect]>,
    read_moves: impl FnOnce(&mut [DXGI_OUTDUPL_MOVE_RECT]) -> Option<usize>,
) -> Option<D3D11_BOX> {
    if baseline != Some(size) || info.ProtectedContentMaskedOut.as_bool() {
        return None;
    }
    let dirty = dirty?;
    let total = info.TotalMetadataBufferSize as usize;
    let remaining = total.checked_sub(dirty.len() * size_of::<RECT>())?;
    if remaining == 0 {
        return bounding_box(size, dirty, &[]);
    }

    let mut moves = [DXGI_OUTDUPL_MOVE_RECT::default(); 32];
    if remaining > size_of_val(&moves)
        || !remaining.is_multiple_of(size_of::<DXGI_OUTDUPL_MOVE_RECT>())
    {
        return None;
    }
    let moves = &mut moves[..remaining / size_of::<DXGI_OUTDUPL_MOVE_RECT>()];
    if read_moves(moves)? != remaining {
        return None;
    }
    bounding_box(size, dirty, moves)
}

/// Computes the union bounding box of dirty rectangles and move destinations.
///
/// Returns `None` when any rectangle has a negative origin, zero extent, overflows `u32` or
/// exceeds `width` × `height`, or when the union is empty, the whole frame, or covers at least
/// half of its pixels (a partial copy would not be cheaper than a full one). The returned box
/// has `front = 0` and `back = 1` for a single 2D subresource slice.
fn bounding_box(
    (width, height): (u32, u32),
    dirty: &[DirtyRect],
    moves: &[DXGI_OUTDUPL_MOVE_RECT],
) -> Option<D3D11_BOX> {
    let mut bounds = D3D11_BOX {
        left: width,
        top: height,
        front: 0,
        right: 0,
        bottom: 0,
        back: 1,
    };
    let mut extend = |x: i32, y: i32, w: u32, h: u32| {
        let left = u32::try_from(x).ok()?;
        let top = u32::try_from(y).ok()?;
        let right = left.checked_add(w)?;
        let bottom = top.checked_add(h)?;
        if w == 0 || h == 0 || right > width || bottom > height {
            return None;
        }
        bounds.left = bounds.left.min(left);
        bounds.top = bounds.top.min(top);
        bounds.right = bounds.right.max(right);
        bounds.bottom = bounds.bottom.max(bottom);
        Some(())
    };
    // The acquired texture already contains the composited result of every move.
    // Read its destinations, never replay moves in-place on the cached texture.
    for movement in moves {
        let r = movement.DestinationRect;
        extend(
            r.left,
            r.top,
            r.right.checked_sub(r.left)?.try_into().ok()?,
            r.bottom.checked_sub(r.top)?.try_into().ok()?,
        )?;
    }
    for r in dirty {
        extend(r.x, r.y, r.width, r.height)?;
    }
    let pixels = u64::from(bounds.right.checked_sub(bounds.left)?)
        * u64::from(bounds.bottom.checked_sub(bounds.top)?);
    (pixels > 0 && pixels < u64::from(width) * u64::from(height) / 2).then_some(bounds)
}

/// Copies `src` into `dst` on `context`, either just `region` or the whole texture.
///
/// `None` selects `CopyResource` for first images, rotated outputs or large/uncertain updates;
/// both textures must belong to the context's device and match in size and format.
pub(super) fn copy_texture(
    context: &ID3D11DeviceContext,
    src: &ID3D11Texture2D,
    dst: &ID3D11Texture2D,
    region: Option<&D3D11_BOX>,
) {
    // SAFETY: both textures are live on `context`'s device and `region` lies inside `src`;
    // `CopySubresourceRegion` copies out of bounds safely by clamping/zeroing.
    unsafe {
        if let Some(b) = region {
            context.CopySubresourceRegion(dst, 0, b.left, b.top, 0, src, 0, Some(b));
        } else {
            context.CopyResource(dst, src);
        }
    }
}

/// D3D11 device and context for an output that lives on a different adapter than the primary
/// encoder device, plus a cached CPU-readable staging texture used to bridge the two.
pub(super) struct ForeignAdapter {
    /// Device created on the foreign output's adapter, used to create the staging texture.
    device: ID3D11Device,
    /// Immediate context of `device`, used for the foreign-side copy and map.
    context: ID3D11DeviceContext,
    /// Cached staging texture and its `(width, height)`, recreated when the source size changes.
    staging: Option<(ID3D11Texture2D, (u32, u32))>,
}

impl ForeignAdapter {
    /// Wraps a foreign device/context pair with no staging texture allocated yet.
    pub(super) fn new(device: ID3D11Device, context: ID3D11DeviceContext) -> Self {
        Self {
            device,
            context,
            staging: None,
        }
    }

    /// Copies `src` (on the foreign adapter) into `dst` (on `dst_context`'s primary device).
    ///
    /// Cross-adapter copies are not possible directly in D3D11, so the source is copied into a
    /// foreign-side staging texture, mapped for CPU read, and uploaded into `dst` with
    /// `UpdateSubresource`. When `region` is `Some`, the staging copy is packed at the origin
    /// and the same box locates the destination; row pitch is preserved across both devices so
    /// padded rows round-trip unchanged. Returns an error if the staging texture cannot be
    /// created or mapped.
    pub(super) fn copy_to(
        &mut self,
        dst_context: &ID3D11DeviceContext,
        src: &ID3D11Texture2D,
        desc: D3D11_TEXTURE2D_DESC,
        dst: &ID3D11Texture2D,
        region: Option<&D3D11_BOX>,
    ) -> Result<(), CaptureError> {
        let size = (desc.Width, desc.Height);
        // The source and destination share dimensions; recreate staging whenever they change.
        if self.staging.as_ref().is_none_or(|(_, old)| *old != size) {
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
                ..desc
            };
            let mut tex = None;
            // SAFETY: `staging_desc` derives from the live source descriptor with staging usage
            // and CPU read access; the created texture is stored in `self.staging`.
            unsafe {
                self.device
                    .CreateTexture2D(&staging_desc, None, Some(&mut tex))
            }
            .map_err(|e| CaptureError::Platform(format!("CreateTexture2D cross-adapter: {e}")))?;
            let tex = tex.ok_or_else(|| {
                CaptureError::Platform("null cross-adapter staging texture".into())
            })?;
            self.staging = Some((tex, size));
        }
        let (staging, _) = self.staging.as_ref().expect("staging texture initialized");
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: `staging` belongs to `self.device` and is created with `D3D11_USAGE_STAGING`;
        // it is unmapped before returning, and `dst` belongs to `dst_context`.
        unsafe {
            // Pack at the origin so pData always starts at the first updated pixel.
            // Preserve RowPitch across both devices, including any row padding.
            if let Some(b) = region {
                self.context
                    .CopySubresourceRegion(staging, 0, 0, 0, 0, src, 0, Some(b));
            } else {
                self.context.CopyResource(staging, src);
            }
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| CaptureError::Platform(format!("Map cross-adapter: {e}")))?;
            dst_context.UpdateSubresource(
                dst,
                0,
                region.map(std::ptr::from_ref),
                mapped.pData,
                mapped.RowPitch,
                0,
            );
            self.context.Unmap(staging, 0);
        }
        Ok(())
    }
}
