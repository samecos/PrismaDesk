//! Frame capture backends for the Windows host: zero-copy DXGI Desktop Duplication, WGC
//! seamless-window target configuration, multi-monitor enumeration, decoupled hardware-cursor
//! extraction with `crc32fast` shape caching, and a synthetic subpixel test-pattern backend.
//!
//! The capture thread owns a [`FrameCaptureBackend`] and polls it per track; frames expose either
//! a borrowed GPU texture pointer (`CapturedPixelSource::GpuD3d11Texture`) or a CPU BGRA buffer.
//! On Windows each real or IDD virtual display is identified by its monitor ContainerId and
//! adapter LUID rather than by DXGI output ordinal. Physical outputs must also resolve a unique
//! active QDC path and monitor ContainerId before the DXGI ordinal may serve as their logical
//! compatibility id; any output whose identity cannot be positively established is refused
//! instead of being exposed under an ordinal id.
//!
//! [`capture_next_frame`]: FrameCaptureBackend::capture_next_frame

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crc32fast::Hasher as Crc32Hasher;
use prismadesk_proto::{
    CursorFastUpdate, CursorPixelFormat, CursorShapePayload, DirtyRect, DisplayDescriptor,
    DisplayTopology,
};
use thiserror::Error;

/// User-facing guidance returned when physical DXGI capture is blocked by an active RDP session
/// because the on-demand console handoff helper has not been authorized yet.
pub const RDP_SESSION_GUIDANCE: &str = "当前处于 Windows 远程桌面 (RDP) 会话，尚未授权按需控制台切换助手，无法自动断开 RDP 切换至物理显卡 DXGI 桌面复制。请在受控端 PrismaDesk 点击「一键授权自动断 RDP 切换」（零后台常驻），或先手动断开 RDP 连接";

/// Returns whether the current process runs inside a Windows Remote Desktop Services (RDP) session.
pub fn is_remote_desktop_session() -> bool {
    #[cfg(windows)]
    {
        windows_dxgi::is_remote_desktop_session()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Errors returned by a capture backend or by display identity parsing.
#[derive(Debug, Error)]
pub enum CaptureError {
    /// Adapter/device creation or backend initialization failed; carries the underlying message.
    #[error("DXGI / WGC initialization failed: {0}")]
    InitFailed(String),
    /// The requested target has no matching DXGI output or window; carries the requested target.
    #[error("capture target not found: {0:?}")]
    TargetNotFound(CaptureTarget),
    /// The output duplication was invalidated by a mode change or desktop switch and must be
    /// re-acquired. The Windows backend normally re-binds internally instead of returning this.
    #[error(
        "DXGI output duplication lost (mode change or UAC desktop switch); re-acquire required"
    )]
    AccessLost,
    /// A previous bind failure is still in its retry backoff; no new bind attempt was made.
    #[error("capture retry deferred: {reason}")]
    RetryDeferred {
        /// Concrete bind failure that started the active backoff window.
        reason: String,
    },
    /// Win32 or COM call failure or an unresolved display identity; carries the formatted message.
    #[error("Win32 / COM error: {0}")]
    Platform(String),
}

/// Logical capture source: either a full monitor (physical or IDD virtual) or a single Seamless App HWND.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CaptureTarget {
    /// Captures a whole monitor. `display_id` is the stable logical id derived from the monitor
    /// ContainerId, or the DXGI ordinal used as a physical compatibility id only after a unique
    /// QDC path and monitor ContainerId positively verified that physical output.
    DesktopDisplay { display_id: u32 },
    /// Captures one Seamless App window. `hwnd` is the raw window handle value and
    /// `borderless_win11` requests suppressing the Windows 11 capture border.
    SeamlessWindow { hwnd: u64, borderless_win11: bool },
}

/// Decodes a logical display id from the canonical `GUID::to_u128()` value produced by the IDD
/// driver's `GenerateContainerId`.
///
/// The upper bytes must spell the ASCII prefix `PRISMADESK` and the lowest 16 reserved bits must
/// be zero, so an unrelated GUID with a similar prefix cannot be mistaken for a PrismaDesk
/// display. Returns `None` for any other value; otherwise returns the 32-bit display id stored
/// in bits 16..48.
pub const fn prismadesk_display_id_from_container_id(container_id: u128) -> Option<u32> {
    if (container_id >> 96) as u32 != 0x5052_4953
        || ((container_id >> 80) as u16) != 0x4D41
        || ((container_id >> 64) as u16) != 0x4445
        || ((container_id >> 56) as u8) != 0x53
        || ((container_id >> 48) as u8) != 0x4B
        || (container_id as u16) != 0
    {
        return None;
    }
    Some(((container_id >> 16) & 0xffff_ffff) as u32)
}

/// Parses the canonical 8-4-4-4-12 GUID text returned in `ControlResponse.container_id`.
///
/// Accepts upper- or lower-case hex and returns both the canonical numeric GUID and the logical
/// driver display id decoded by [`prismadesk_display_id_from_container_id`]. Returns `None` if
/// the text is not exactly 36 characters with hyphens at positions 8, 13, 18 and 23, contains a
/// non-hex character, or does not carry the PrismaDesk prefix and reserved zero bits.
pub fn parse_prismadesk_container_id(text: &str) -> Option<(u128, u32)> {
    let bytes = text.as_bytes();
    if bytes.len() != 36
        || [8, 13, 18, 23]
            .into_iter()
            .any(|index| bytes[index] != b'-')
    {
        return None;
    }
    let mut container_id = 0_u128;
    for (index, byte) in bytes.iter().copied().enumerate() {
        if [8, 13, 18, 23].contains(&index) {
            continue;
        }
        let nibble = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            b'A'..=b'F' => byte - b'A' + 10,
            _ => return None,
        };
        container_id = (container_id << 4) | u128::from(nibble);
    }
    let display_id = prismadesk_display_id_from_container_id(container_id)?;
    Some((container_id, display_id))
}

/// Current OS target identity from one successful IDD `ControlResponse`.
///
/// Include an entry only when `has_os_identity` is true. `os_target_id` is a
/// `DISPLAYCONFIG_PATH_TARGET_INFO.id`, never a DXGI output ordinal. The container ID is checked
/// against `display_id` before the identity can influence topology or capture binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IddOsIdentity {
    /// Logical PrismaDesk display id reported by the driver.
    pub display_id: u32,
    /// High 32 bits of the OS adapter LUID (`LUID::HighPart`, signed).
    pub os_adapter_luid_high: i32,
    /// Low 32 bits of the OS adapter LUID (`LUID::LowPart`).
    pub os_adapter_luid_low: u32,
    /// OS display target id (`DISPLAYCONFIG_PATH_TARGET_INFO.id`), not a DXGI output ordinal.
    pub os_target_id: u32,
    /// Monitor ContainerId GUID text as returned by the driver's `ControlResponse`.
    pub container_id: String,
}

impl IddOsIdentity {
    /// Returns the parsed ContainerId GUID only when its embedded logical display id matches
    /// [`Self::display_id`], or `None` if the text is malformed or mismatched.
    pub fn validated_container_id(&self) -> Option<u128> {
        let (container_id, display_id) = parse_prismadesk_container_id(&self.container_id)?;
        (display_id == self.display_id).then_some(container_id)
    }
}

#[cfg(test)]
mod display_identity_tests {
    use super::{
        IddOsIdentity, parse_prismadesk_container_id, prismadesk_display_id_from_container_id,
    };

    /// Builds the driver-format ContainerId GUID for a logical display id in a test.
    const fn container_id(display_id: u32) -> u128 {
        (0x5052_4953_u128 << 96)
            | (0x4D41_u128 << 80)
            | (0x4445_u128 << 64)
            | (0x53_u128 << 56)
            | (0x4B_u128 << 48)
            | ((display_id as u128) << 16)
    }

    #[test]
    fn parses_driver_display_id_as_big_endian_data4_bytes() {
        assert_eq!(
            prismadesk_display_id_from_container_id(container_id(100)),
            Some(100)
        );
        assert_eq!(
            prismadesk_display_id_from_container_id(container_id(0x0102_0304)),
            Some(0x0102_0304)
        );
        assert_eq!(
            prismadesk_display_id_from_container_id(container_id(u32::MAX)),
            Some(u32::MAX)
        );
    }

    #[test]
    fn rejects_other_guids_and_nonzero_reserved_bytes() {
        assert_eq!(prismadesk_display_id_from_container_id(0), None);
        assert_eq!(
            prismadesk_display_id_from_container_id(container_id(100) ^ (1_u128 << 96)),
            None
        );
        assert_eq!(
            prismadesk_display_id_from_container_id(container_id(100) | 1),
            None
        );
    }

    #[test]
    fn parses_control_response_guid_and_validates_its_logical_id() {
        let text = "50524953-4D41-4445-534B-000000640000";
        let (guid, display_id) = parse_prismadesk_container_id(text).expect("driver GUID");
        assert_eq!(display_id, 100);
        assert_eq!(guid, container_id(100));
        assert_eq!(
            parse_prismadesk_container_id("50524953-4d41-4445-534b-000000640000"),
            Some((guid, 100))
        );
        assert_eq!(parse_prismadesk_container_id("not-a-guid"), None);

        let identity = IddOsIdentity {
            display_id: 100,
            os_adapter_luid_high: -7,
            os_adapter_luid_low: 42,
            os_target_id: 9,
            container_id: text.to_string(),
        };
        assert_eq!(identity.validated_container_id(), Some(guid));
        assert_eq!(identity.os_target_id, 9);
        assert_eq!(
            IddOsIdentity {
                display_id: 101,
                ..identity
            }
            .validated_container_id(),
            None
        );
    }
}

/// Zero-copy GPU VRAM texture pointer (on Windows DXGI/WGC) or CPU BGRA buffer (for synthetic tests).
#[derive(Debug, Clone)]
pub enum CapturedPixelSource {
    /// Borrowed GPU texture pointer residing in GPU VRAM (zero CPU readback).
    ///
    /// The pointer is only valid for the current capture tick; the texture is owned by the
    /// capture backend's persistent texture and is overwritten by the next frame for that output.
    GpuD3d11Texture {
        /// Raw `ID3D11Texture2D*` pointer to the persistent BGRA8 VRAM texture.
        raw_texture_ptr: usize,
        /// Raw `ID3D11Device*` pointer that owns `raw_texture_ptr`.
        raw_device_ptr: usize,
    },
    /// Tightly packed BGRA8888 buffer (`width * height * 4` bytes) for synthetic tests & non-Windows simulation.
    CpuBgra(Vec<u8>),
}

/// Output of one zero-copy capture cycle.
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    /// Target surface id: the display id for a monitor target, or the HWND for a window target.
    pub surface_id: u64,
    /// Frame width in pixels, taken from the acquired texture descriptor.
    pub width: u32,
    /// Frame height in pixels, taken from the acquired texture descriptor.
    pub height: u32,
    /// Per-output frame counter, incremented on each successfully copied image.
    pub frame_seq: u64,
    /// Capture time in microseconds since the Unix epoch, sampled after the copy is recorded.
    pub capture_timestamp_us: u64,
    /// Regions changed since the previous frame in target pixel coordinates, used for encoder
    /// dirty-region hints; empty when the backend cannot report them.
    pub dirty_rects: Vec<DirtyRect>,
    /// Decoupled hardware cursor update extracted directly from DXGI metadata, or `None` when the
    /// cursor did not change with this frame.
    pub cursor_update: Option<CursorFastUpdate>,
    /// Zero-copy GPU texture or CPU BGRA pixels for this frame.
    pub pixels: CapturedPixelSource,
}

/// Remembers sent cursor shape hashes so cursor bitmaps are transmitted only when the OS cursor
/// icon actually changes, while re-sending the current bitmap at a low rate so a client that
/// missed the fast-path shape packet recovers without waiting for an icon change.
#[derive(Debug, Clone)]
pub struct CursorShapeCache {
    /// Hash of the most recently sent shape, echoed when an update carries no shape data.
    last_sent_hash: Option<u64>,
    /// Recent shape hashes already transmitted; capped at 64 entries with FIFO eviction.
    cached_shape_hashes: Vec<u64>,
    /// Payload of the most recent shape so a due refresh can re-send it.
    last_shape_payload: Option<CursorShapePayload>,
    /// When the last full shape payload was transmitted (initial, changed or refresh).
    last_full_send_at: Option<Instant>,
    /// Minimum interval between full-shape refreshes.
    shape_refresh_interval: Duration,
}

impl Default for CursorShapeCache {
    fn default() -> Self {
        Self {
            last_sent_hash: None,
            cached_shape_hashes: Vec::new(),
            last_shape_payload: None,
            last_full_send_at: None,
            shape_refresh_interval: Self::DEFAULT_SHAPE_REFRESH_INTERVAL,
        }
    }
}

impl CursorShapeCache {
    /// Default low-rate full shape refresh interval (2 s) for lossy fast-path recovery.
    pub const DEFAULT_SHAPE_REFRESH_INTERVAL: Duration = Duration::from_secs(2);

    /// Creates an empty cache with no recorded shapes.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an empty cache with a custom full-shape refresh interval.
    pub fn with_shape_refresh_interval(interval: Duration) -> Self {
        Self {
            shape_refresh_interval: interval,
            ..Self::default()
        }
    }

    /// Computes a deterministic 64-bit hash of a cursor shape from its format, dimensions,
    /// hotspot and pixel bitmap.
    ///
    /// Two CRC32 passes are combined: the low word covers metadata plus pixels in little-endian
    /// order, the high word covers pixels plus dimensions in big-endian order with a nonzero
    /// initial value. A collision only suppresses a bitmap retransmission, never alters pixels.
    pub fn hash_shape(shape: &CursorShapePayload) -> u64 {
        let mut h_lo = Crc32Hasher::new();
        h_lo.update(&[shape.format as u8]);
        h_lo.update(&shape.width.to_le_bytes());
        h_lo.update(&shape.height.to_le_bytes());
        h_lo.update(&shape.hotspot_x.to_le_bytes());
        h_lo.update(&shape.hotspot_y.to_le_bytes());
        h_lo.update(&shape.pixels);
        let lo = h_lo.finalize() as u64;

        let mut h_hi = Crc32Hasher::new_with_initial(0x9E37_79B9);
        h_hi.update(&shape.pixels);
        h_hi.update(&shape.width.to_be_bytes());
        h_hi.update(&shape.height.to_be_bytes());
        let hi = h_hi.finalize() as u64;

        (hi << 32) | lo
    }

    /// Builds a `CursorFastUpdate`.
    ///
    /// If `new_shape` is `Some` and its hash is already in the cache, `CursorFastUpdate.shape` is
    /// omitted (`None`) to keep updates ~32 bytes unless the low-rate refresh interval has
    /// elapsed; unseen hashes are cached with FIFO eviction beyond 64 entries and sent in full.
    /// If `new_shape` is `None`, the update reuses the last sent hash (or `0` before any shape
    /// was sent), and re-sends the cached bitmap when the refresh interval has elapsed so a client
    /// that lost the initial fast-path shape packet can recover.
    pub fn build_update(
        &mut self,
        surface_id: u64,
        x: i32,
        y: i32,
        visible: bool,
        new_shape: Option<CursorShapePayload>,
    ) -> CursorFastUpdate {
        match new_shape {
            Some(payload) => {
                let hash = Self::hash_shape(&payload);
                let already_known = self.cached_shape_hashes.contains(&hash);
                self.last_sent_hash = Some(hash);
                self.last_shape_payload = Some(payload.clone());
                if !already_known {
                    if self.cached_shape_hashes.len() >= 64 {
                        self.cached_shape_hashes.remove(0);
                    }
                    self.cached_shape_hashes.push(hash);
                    self.last_full_send_at = Some(Instant::now());
                    CursorFastUpdate {
                        surface_id,
                        x,
                        y,
                        visible,
                        shape_hash: hash,
                        shape: Some(payload),
                    }
                } else if self.shape_refresh_due() {
                    self.last_full_send_at = Some(Instant::now());
                    CursorFastUpdate {
                        surface_id,
                        x,
                        y,
                        visible,
                        shape_hash: hash,
                        shape: Some(payload),
                    }
                } else {
                    CursorFastUpdate {
                        surface_id,
                        x,
                        y,
                        visible,
                        shape_hash: hash,
                        shape: None,
                    }
                }
            }
            None => {
                let hash = self.last_sent_hash.unwrap_or(0);
                let refresh_due = hash != 0 && self.shape_refresh_due();
                let shape = if refresh_due {
                    self.last_full_send_at = Some(Instant::now());
                    self.last_shape_payload.clone()
                } else {
                    None
                };
                CursorFastUpdate {
                    surface_id,
                    x,
                    y,
                    visible,
                    shape_hash: hash,
                    shape,
                }
            }
        }
    }

    /// Returns `true` when a cached shape exists and its refresh interval has elapsed.
    fn shape_refresh_due(&self) -> bool {
        self.last_shape_payload.is_some()
            && self
                .last_full_send_at
                .is_none_or(|at| at.elapsed() >= self.shape_refresh_interval)
    }

    /// Forgets all cached shapes so the next non-omitted update resends the bitmap.
    pub fn clear(&mut self) {
        self.last_sent_hash = None;
        self.cached_shape_hashes.clear();
        self.last_shape_payload = None;
        self.last_full_send_at = None;
    }
}

/// Filters multi-monitor cursor updates down to the single authoritative desktop cursor owner.
///
/// When multiple DXGI outputs report cursor metadata in the same tick, inactive outputs commonly
/// emit `visible: false`. Forwarding those alongside (or after) the active display's visible cursor
/// would overwrite the controller's single cursor slot and make the remote pointer vanish or
/// flicker. Rules:
/// - If any update in `updates` is visible, emit only the latest visible update (preserving an
///   earlier bitmap of the same `surface_id` and `shape_hash` if the later update omitted it) and
///   record its `surface_id` as `last_visible_surface`.
/// - If all updates are hidden, emit at most one hidden update only when it originates from the
///   tracked `last_visible_surface` (or when no visible owner is known yet), clearing the owner.
pub fn select_authoritative_cursor_updates(
    updates: Vec<CursorFastUpdate>,
    last_visible_surface: &mut Option<u64>,
) -> Vec<CursorFastUpdate> {
    if updates.is_empty() {
        return Vec::new();
    }
    let mut chosen_visible: Option<CursorFastUpdate> = None;
    let mut chosen_hidden: Option<CursorFastUpdate> = None;
    for update in updates {
        if update.visible {
            if let Some(prev) = chosen_visible.take() {
                let mut next = update;
                if next.shape.is_none()
                    && prev.surface_id == next.surface_id
                    && prev.shape_hash == next.shape_hash
                {
                    next.shape = prev.shape;
                }
                chosen_visible = Some(next);
            } else {
                chosen_visible = Some(update);
            }
        } else if last_visible_surface.is_none() || *last_visible_surface == Some(update.surface_id)
        {
            chosen_hidden = Some(update);
        }
    }
    if let Some(visible) = chosen_visible {
        *last_visible_surface = Some(visible.surface_id);
        vec![visible]
    } else if let Some(hidden) = chosen_hidden {
        *last_visible_surface = None;
        vec![hidden]
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod authoritative_cursor_tests {
    use super::*;
    use prismadesk_proto::CursorPixelFormat;

    fn cur(
        surface_id: u64,
        x: i32,
        visible: bool,
        hash: u64,
        with_shape: bool,
    ) -> CursorFastUpdate {
        CursorFastUpdate {
            surface_id,
            x,
            y: 0,
            visible,
            shape_hash: hash,
            shape: with_shape.then(|| CursorShapePayload {
                format: CursorPixelFormat::Rgba8,
                width: 1,
                height: 1,
                hotspot_x: 0,
                hotspot_y: 0,
                pixels: vec![255, 255, 255, 255],
            }),
        }
    }

    #[test]
    fn select_authoritative_cursor_ignores_inactive_monitor_hide() {
        let mut owner = None;
        let out = select_authoritative_cursor_updates(
            vec![cur(0, 120, true, 7, true), cur(1, 0, false, 7, false)],
            &mut owner,
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].surface_id, 0);
        assert!(out[0].visible);
        assert!(out[0].shape.is_some());
        assert_eq!(owner, Some(0));

        // Inactive monitor sending hidden alone must not clear active monitor 0's cursor.
        let out = select_authoritative_cursor_updates(vec![cur(1, 0, false, 7, false)], &mut owner);
        assert!(out.is_empty());
        assert_eq!(owner, Some(0));

        // Active monitor 0 hiding its cursor clears ownership and emits the hide.
        let out =
            select_authoritative_cursor_updates(vec![cur(0, 120, false, 7, false)], &mut owner);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].surface_id, 0);
        assert!(!out[0].visible);
        assert_eq!(owner, None);
    }
}

/// Result of one physical display-topology refresh performed during an active session.
///
/// `complete` is false when at least one enumerated output could not be resolved to a stable
/// identity. Callers must ignore an incomplete snapshot for hotplug removal decisions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalTopologyRefresh {
    /// OS-enumerated topology at the time of this refresh.
    pub topology: DisplayTopology,
    /// True only when every enumerated output resolved cleanly.
    pub complete: bool,
}

/// Stable hardware identity observed for one logical display ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalOutputIdentity {
    /// High signed part of the adapter LUID.
    pub adapter_luid_high: i32,
    /// Low unsigned part of the adapter LUID.
    pub adapter_luid_low: u32,
    /// Win32 device name, which remains stable when DXGI ordinals are renumbered.
    pub device_name: String,
    /// QDC monitor interface path when available.
    pub monitor_device_path: Option<String>,
    /// Monitor ContainerId when available.
    pub container_id: Option<u128>,
}

/// One read-only physical observation awaiting an explicit, version-checked binding commit.
#[derive(Debug, Clone)]
pub struct PhysicalTopologyObservation {
    /// OS-enumerated topology at the time of this observation.
    pub topology: DisplayTopology,
    /// True only when every enumerated output resolved cleanly.
    pub complete: bool,
    /// Backend-unique token identifying the exact candidate snapshot to commit.
    pub observation_id: u64,
    /// Stable hardware identities keyed by logical display ID.
    pub identities: BTreeMap<u32, PhysicalOutputIdentity>,
    /// Old bindings whose identity changed or disappeared since the last commit.
    pub changed_display_ids: BTreeSet<u32>,
}

impl From<PhysicalTopologyRefresh> for PhysicalTopologyObservation {
    fn from(refresh: PhysicalTopologyRefresh) -> Self {
        Self {
            topology: refresh.topology,
            complete: refresh.complete,
            observation_id: 0,
            identities: BTreeMap::new(),
            changed_display_ids: BTreeSet::new(),
        }
    }
}

/// Immutable capture binding identity recorded for one display during a batch bind.
///
/// These are the full private OS identity fields available at bind time. Callers only pass the
/// keys returned as successfully bound to final verification; comparison is exact so any
/// adapter LUID, device name, monitor path, ContainerId, target id or IDD marker change fails.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BoundDisplayIdentity {
    /// Logical display id used for capture targets.
    pub display_id: u32,
    /// High signed part of the adapter LUID.
    pub adapter_luid_high: i32,
    /// Low unsigned part of the adapter LUID.
    pub adapter_luid_low: u32,
    /// Win32 device name such as `\\.\DISPLAY1`.
    pub device_name: String,
    /// QDC monitor device interface path when available.
    pub monitor_device_path: Option<String>,
    /// Monitor device ContainerId when available.
    pub container_id: Option<u128>,
    /// OS target id from the active QDC path when available.
    pub os_target_id: Option<u32>,
    /// True when the bound output is known to be a PrismaDesk IDD output.
    pub is_prismadesk_idd: bool,
}

/// Result of binding a set of display targets from one immutable identity snapshot.
///
/// `bound` records the exact identity each successful target was bound against and `failed`
/// records the concrete per-target failure reason. Revalidation reads results through
/// [`Self::result_for`] and final verification receives only the confirmed subset.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BatchDisplayBinding {
    /// Targets that were successfully bound, keyed by logical display id.
    pub bound: BTreeMap<u32, BoundDisplayIdentity>,
    /// Targets whose bind failed, keyed by logical display id.
    pub failed: BTreeMap<u32, String>,
}

impl BatchDisplayBinding {
    /// Returns `Ok(())` only when `display_id` was successfully bound in this batch.
    pub fn result_for(&self, display_id: u32) -> Result<(), String> {
        if let Some(detail) = self.failed.get(&display_id) {
            return Err(detail.clone());
        }
        if self.bound.contains_key(&display_id) {
            return Ok(());
        }
        Err(format!(
            "display {display_id} was not included in the batch capture binding"
        ))
    }

    /// Returns a binding containing only targets present in `confirmed_ids`.
    pub fn confirmed_subset(&self, confirmed_ids: &BTreeSet<u32>) -> Self {
        let mut subset = Self::default();
        for display_id in confirmed_ids {
            if let Some(identity) = self.bound.get(display_id) {
                subset.bound.insert(*display_id, identity.clone());
            } else if let Some(detail) = self.failed.get(display_id) {
                subset.failed.insert(*display_id, detail.clone());
            }
        }
        subset
    }
}

/// Hardware-keyed table keeping physical display IDs stable across primary swaps that reorder
/// DXGI `EnumOutputs` ordinals.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct PhysicalStableKey {
    adapter_luid_high: i32,
    adapter_luid_low: u32,
    monitor_device_path: String,
    container_id: u128,
}

#[cfg(any(windows, test))]
#[derive(Debug, Default)]
struct StablePhysicalIdTable {
    assigned: BTreeMap<PhysicalStableKey, u32>,
    used_ids: BTreeSet<u32>,
}

#[cfg(any(windows, test))]
impl StablePhysicalIdTable {
    fn resolve_id(&mut self, key: PhysicalStableKey, preferred_ordinal: u32) -> u32 {
        if let Some(&existing) = self.assigned.get(&key) {
            return existing;
        }
        const VIRTUAL_ID_BASE: u32 = 100;
        let chosen =
            if preferred_ordinal < VIRTUAL_ID_BASE && !self.used_ids.contains(&preferred_ordinal) {
                preferred_ordinal
            } else {
                (0..u32::MAX)
                    .find(|candidate| {
                        *candidate != VIRTUAL_ID_BASE
                            && (*candidate < VIRTUAL_ID_BASE || !self.used_ids.contains(candidate))
                            && !self.used_ids.contains(candidate)
                    })
                    .unwrap_or(preferred_ordinal)
            };
        self.used_ids.insert(chosen);
        self.assigned.insert(key, chosen);
        chosen
    }
}

#[cfg(test)]
mod stable_physical_id_tests {
    use super::*;

    fn key(path: &str, container: u128) -> PhysicalStableKey {
        PhysicalStableKey {
            adapter_luid_high: 0,
            adapter_luid_low: 42,
            monitor_device_path: path.to_string(),
            container_id: container,
        }
    }

    #[test]
    fn physical_ids_stay_stable_when_dxgi_ordinals_swap_and_avoid_collisions() {
        let mut table = StablePhysicalIdTable::default();
        let mon_a = key(r"\\?\DISPLAY#MON_A", 0x1111);
        let mon_b = key(r"\\?\DISPLAY#MON_B", 0x2222);
        let mon_c = key(r"\\?\DISPLAY#MON_C", 0x3333);

        assert_eq!(table.resolve_id(mon_a.clone(), 0), 0);
        assert_eq!(table.resolve_id(mon_b.clone(), 1), 1);

        // Primary swap reverses DXGI enumeration order: mon_b is now ordinal 0, mon_a is ordinal 1.
        assert_eq!(table.resolve_id(mon_b.clone(), 0), 1);
        assert_eq!(table.resolve_id(mon_a.clone(), 1), 0);

        // Hotplugged monitor claiming an occupied ordinal receives the next free non-virtual ID.
        assert_eq!(table.resolve_id(mon_c, 0), 2);
    }
}

/// Abstract frame capture backend implemented by DXGI/WGC on Windows and synthetic 4K pattern generator for tests.
pub trait FrameCaptureBackend: Send {
    /// Enumerates the current displays and returns the OS topology snapshot.
    fn enumerate_displays(&self) -> Result<DisplayTopology, CaptureError>;

    /// Refreshes the OS topology for physical hotplug polling without changing IDD hints.
    ///
    /// Backends that own output bindings must prune bindings and pending cursors whose stable
    /// identity disappeared. Backends without private binding state default to a complete
    /// snapshot from `enumerate_displays`.
    fn refresh_physical_display_topology(
        &mut self,
    ) -> Result<PhysicalTopologyRefresh, CaptureError> {
        Ok(PhysicalTopologyRefresh {
            topology: self.enumerate_displays()?,
            complete: true,
        })
    }

    /// Observes physical topology without changing capture bindings or advertised session state.
    fn observe_physical_display_topology(
        &mut self,
    ) -> Result<PhysicalTopologyObservation, CaptureError> {
        Ok(self.refresh_physical_display_topology()?.into())
    }

    /// Commits the exact candidate identified by an observation token after session confirmation.
    fn commit_physical_display_observation(
        &mut self,
        observation_id: u64,
    ) -> Result<(), CaptureError> {
        let _ = observation_id;
        Ok(())
    }

    /// Refreshes the real OS topology after IDD arrival/removal. Synthetic backends may ignore the
    /// hints; real backends must resolve them without treating target IDs as DXGI ordinals.
    fn refresh_display_topology_with_idd_identities(
        &mut self,
        identities: &[IddOsIdentity],
    ) -> Result<DisplayTopology, CaptureError> {
        let _ = identities;
        self.enumerate_displays()
    }

    /// Refreshes the real OS topology after IDD arrival/removal and reports whether the
    /// snapshot is complete.
    ///
    /// `complete == false` means at least one enumerated output could not be resolved to a
    /// stable identity; callers must not use such a snapshot as OS disappearance evidence.
    /// Backends without private identity state default to a complete snapshot.
    fn refresh_display_topology_with_idd_identities_complete(
        &mut self,
        identities: &[IddOsIdentity],
    ) -> Result<PhysicalTopologyRefresh, CaptureError> {
        Ok(PhysicalTopologyRefresh {
            topology: self.refresh_display_topology_with_idd_identities(identities)?,
            complete: true,
        })
    }

    /// Waits up to `timeout_ms` milliseconds for the next frame of `target`.
    ///
    /// Returns `Ok(None)` when no new desktop image arrived within the timeout or when a
    /// pointer-only update was absorbed into the cursor fast path. Output bind failures and
    /// frame-copy failures return `Err` (with the underlying reason) so the caller's per-track
    /// failure budget counts persistent capture failures. On Windows this call blocks the calling
    /// thread in `AcquireNextFrame`.
    fn capture_next_frame(
        &mut self,
        target: CaptureTarget,
        timeout_ms: u32,
    ) -> Result<Option<CapturedFrame>, CaptureError>;

    /// Returns the most recently copied image for `target` without waiting for a new desktop frame.
    ///
    /// GPU implementations return the same persistent texture that the next copy will overwrite.
    /// The caller must keep the capture guard, encode on that same thread and finish within this
    /// call; the returned frame must never be retained across capture calls. A missing binding or
    /// an output that has never produced an image returns `None`.
    fn last_captured_frame(&self, target: CaptureTarget) -> Option<CapturedFrame> {
        let _ = target;
        None
    }

    /// Switches the backend to `target` and prepares its capture resources.
    fn reconfigure_target(&mut self, target: CaptureTarget) -> Result<(), CaptureError>;

    /// Binds every target in `display_ids` from one immutable identity snapshot.
    ///
    /// Real backends must override this to bind from a frozen snapshot without re-enumerating or
    /// pruning other already-bound targets. This default implementation exists only for synthetic
    /// and scripted backends without private binding state; it forwards each unique target to
    /// [`Self::reconfigure_target`] once.
    fn bind_desktop_displays_batch(&mut self, display_ids: &[u32]) -> BatchDisplayBinding {
        let mut binding = BatchDisplayBinding::default();
        let mut seen = BTreeSet::new();
        for display_id in display_ids.iter().copied() {
            if !seen.insert(display_id) {
                continue;
            }
            match self.reconfigure_target(CaptureTarget::DesktopDisplay { display_id }) {
                Ok(()) => {
                    binding.bound.insert(
                        display_id,
                        BoundDisplayIdentity {
                            display_id,
                            ..Default::default()
                        },
                    );
                }
                Err(err) => {
                    binding.failed.insert(display_id, err.to_string());
                }
            }
        }
        binding
    }

    /// Performs one final verification that every target in `binding` is still bound to the
    /// same immutable identity when the caller is about to commit.
    ///
    /// Real backends must override this to compare each bound output against the batch identity
    /// and the current OS identity snapshot after the final read-back. The default implementation
    /// keeps scripted backends working by re-issuing one `reconfigure_target` per bound target.
    fn verify_desktop_display_bindings(
        &mut self,
        binding: &BatchDisplayBinding,
    ) -> Result<(), CaptureError> {
        for display_id in binding.bound.keys().copied() {
            self.reconfigure_target(CaptureTarget::DesktopDisplay { display_id })
                .map_err(|err| {
                    CaptureError::Platform(format!(
                        "capture binding for display {display_id} disappeared after IDD rebinding: {err}"
                    ))
                })?;
        }
        Ok(())
    }

    /// Returns a decoupled hardware-cursor update that exists without a new desktop image:
    /// the initial cursor state on a static screen, a pointer-only DXGI frame, or a low-rate
    /// keepalive so a client that missed a UDP cursor packet recovers without mouse movement.
    /// Backends without an independent cursor source return `None`.
    fn take_cursor_update(&mut self, _surface_id: u64) -> Option<CursorFastUpdate> {
        None
    }
}

/// Returns the current wall-clock time in microseconds since the Unix epoch, or `0` if the clock
/// is before the epoch.
fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

/// Cross-platform synthetic 4K/custom-resolution subpixel ClearType test-pattern generator.
///
/// Emits alternating 1px high-chroma RGB subpixel stripes, dirty rect metadata, and cached
/// cursor updates so the full streaming, shader, and encoder pipeline can be tested
/// deterministically on macOS & CI without touching real displays.
pub struct SyntheticTestCaptureBackend {
    /// Synthetic display descriptors returned by `enumerate_displays`.
    displays: Vec<DisplayDescriptor>,
    /// Incremented on every captured frame and used to animate the pattern.
    frame_seq: u64,
    /// Cursor shape cache shared by all synthetic frames.
    cursor_cache: CursorShapeCache,
    /// Target most recently selected by `capture_next_frame` or `reconfigure_target`.
    active_target: CaptureTarget,
    /// Maximum pattern width in pixels, clamped to the target display width.
    pattern_width: u32,
    /// Maximum pattern height in pixels, clamped to the target display height.
    pattern_height: u32,
    /// Last generated image, returned for forced recovery while the pattern is treated as static.
    last_frame: Option<CapturedFrame>,
}

impl SyntheticTestCaptureBackend {
    /// Creates a backend with one primary display of `width` × `height`, reported as 120 Hz,
    /// 150% DPI scaling, SDR and non-virtual.
    pub fn new(width: u32, height: u32, gpu_adapter_name: impl Into<String>) -> Self {
        let gpu = gpu_adapter_name.into();
        let primary = DisplayDescriptor {
            display_id: 0,
            name: r"\\.\DISPLAY1".into(),
            gpu_adapter_name: gpu,
            is_primary: true,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x: 0,
            desktop_y: 0,
            width,
            height,
            refresh_hz: 120,
            dpi_scale_percent: 150,
            hdr_enabled: false,
        };
        Self {
            displays: vec![primary],
            frame_seq: 0,
            cursor_cache: CursorShapeCache::new(),
            active_target: CaptureTarget::DesktopDisplay { display_id: 0 },
            pattern_width: width,
            pattern_height: height,
            last_frame: None,
        }
    }

    /// Multi-display variant: one `DisplayDescriptor` per `(width, height)` entry (ids `0..n`),
    /// arranged left to right in the virtual desktop.
    pub fn new_multi(sizes: &[(u32, u32)], gpu_adapter_name: impl Into<String>) -> Self {
        let gpu = gpu_adapter_name.into();
        let mut desktop_x = 0i32;
        let displays = sizes
            .iter()
            .enumerate()
            .map(|(index, &(width, height))| {
                let descriptor = DisplayDescriptor {
                    display_id: index as u32,
                    name: format!(r"\\.\DISPLAY{}", index + 1),
                    gpu_adapter_name: gpu.clone(),
                    is_primary: index == 0,
                    is_virtual_idd: false,
                    is_seamless_sandbox: false,
                    desktop_x,
                    desktop_y: 0,
                    width,
                    height,
                    refresh_hz: 120,
                    dpi_scale_percent: 150,
                    hdr_enabled: false,
                };
                desktop_x += width as i32;
                descriptor
            })
            .collect();
        let (pattern_width, pattern_height) = sizes.first().copied().unwrap_or((1920, 1080));
        Self {
            displays,
            frame_seq: 0,
            cursor_cache: CursorShapeCache::new(),
            active_target: CaptureTarget::DesktopDisplay { display_id: 0 },
            pattern_width,
            pattern_height,
            last_frame: None,
        }
    }

    /// Creates a single 3840 × 2160 display reporting an "NVIDIA GeForce RTX 5070 Ti" adapter,
    /// used as a deterministic 4K reference fixture.
    pub fn new_4k_rtx5070ti() -> Self {
        Self::new(3840, 2160, "NVIDIA GeForce RTX 5070 Ti")
    }

    /// Generates a compact high-contrast subpixel test pattern in tightly packed BGRA8 format
    /// (`width * height * 4` bytes, alpha 255).
    ///
    /// Each row cycles through 1px red, green, blue, white, dark and yellow bars whose phase
    /// shifts by `frame_seq % 16` pixels, so consecutive frames differ everywhere.
    pub fn generate_subpixel_bgra(width: u32, height: u32, frame_seq: u64) -> Vec<u8> {
        let w = width as usize;
        let h = height as usize;
        let mut buf = vec![0u8; w * h * 4];
        let shift = (frame_seq % 16) as usize;
        for y in 0..h {
            for x in 0..w {
                let idx = (y * w + x) * 4;
                // 1px alternating R/G/B subpixel bars on dark editor background (worst-case for 4:2:0!)
                let (r, g, b) = match (x + shift) % 6 {
                    0 => (240u8, 32u8, 32u8),
                    1 => (32u8, 240u8, 32u8),
                    2 => (32u8, 128u8, 250u8),
                    3 => (245u8, 245u8, 245u8),
                    4 => (24u8, 24u8, 28u8),
                    _ => (250u8, 200u8, 40u8),
                };
                buf[idx] = b;
                buf[idx + 1] = g;
                buf[idx + 2] = r;
                buf[idx + 3] = 255;
            }
        }
        buf
    }

    /// Builds a fixed 4 × 4 synthetic RGBA8 pointer shape with a triangular lower-left mask.
    fn default_arrow_cursor() -> CursorShapePayload {
        // 4x4 synthetic RGBA8 pointer shape
        let mut pixels = vec![0u8; 4 * 4 * 4];
        for i in 0..16 {
            pixels[i * 4] = 255;
            pixels[i * 4 + 1] = 255;
            pixels[i * 4 + 2] = 255;
            pixels[i * 4 + 3] = if i % 4 <= i / 4 { 255 } else { 0 };
        }
        CursorShapePayload {
            format: CursorPixelFormat::Rgba8,
            width: 4,
            height: 4,
            hotspot_x: 0,
            hotspot_y: 0,
            pixels,
        }
    }
}

impl FrameCaptureBackend for SyntheticTestCaptureBackend {
    /// Returns the synthetic display list with `privacy_blank_screen` always false.
    fn enumerate_displays(&self) -> Result<DisplayTopology, CaptureError> {
        Ok(DisplayTopology {
            displays: self.displays.clone(),
            privacy_blank_screen: false,
        })
    }

    /// Generates a new pattern frame immediately; `timeout_ms` is ignored.
    ///
    /// Display targets clamp the pattern to the selected display's size and fall back to the
    /// first display when `display_id` is unknown. Window targets cap the frame at 1280 × 720
    /// and use the HWND as `surface_id`. Each frame reports the full area as one dirty rect and
    /// advances a cursor that repeats the same cached shape.
    fn capture_next_frame(
        &mut self,
        target: CaptureTarget,
        _timeout_ms: u32,
    ) -> Result<Option<CapturedFrame>, CaptureError> {
        self.active_target = target;
        self.frame_seq += 1;

        let (surface_id, width, height) = match target {
            CaptureTarget::DesktopDisplay { display_id } => {
                let d = self
                    .displays
                    .iter()
                    .find(|d| d.display_id == display_id)
                    .unwrap_or(&self.displays[0]);
                (
                    display_id as u64,
                    self.pattern_width.min(d.width),
                    self.pattern_height.min(d.height),
                )
            }
            CaptureTarget::SeamlessWindow { hwnd, .. } => (
                hwnd,
                self.pattern_width.min(1280),
                self.pattern_height.min(720),
            ),
        };

        let bgra = Self::generate_subpixel_bgra(width, height, self.frame_seq);
        let cursor_x = ((self.frame_seq * 17) % width.max(1) as u64) as i32;
        let cursor_y = ((self.frame_seq * 11) % height.max(1) as u64) as i32;

        // First frame supplies cursor bitmap; subsequent frames pass same shape so cache omits bitmap!
        let cursor_update = Some(self.cursor_cache.build_update(
            surface_id,
            cursor_x,
            cursor_y,
            true,
            Some(Self::default_arrow_cursor()),
        ));

        let frame = CapturedFrame {
            surface_id,
            width,
            height,
            frame_seq: self.frame_seq,
            capture_timestamp_us: now_us(),
            dirty_rects: vec![DirtyRect {
                x: 0,
                y: 0,
                width,
                height,
            }],
            cursor_update,
            pixels: CapturedPixelSource::CpuBgra(bgra),
        };
        self.last_frame = Some(frame.clone());
        Ok(Some(frame))
    }

    fn last_captured_frame(&self, target: CaptureTarget) -> Option<CapturedFrame> {
        let surface_id = match target {
            CaptureTarget::DesktopDisplay { display_id } => display_id as u64,
            CaptureTarget::SeamlessWindow { hwnd, .. } => hwnd,
        };
        let mut frame = self
            .last_frame
            .as_ref()
            .filter(|frame| frame.surface_id == surface_id)
            .cloned()?;
        // Replay keeps the original frame sequence but never advertises stale cursor or dirty
        // metadata; callers use it only as the current image for a forced keyframe.
        frame.capture_timestamp_us = now_us();
        frame.dirty_rects.clear();
        frame.cursor_update = None;
        Some(frame)
    }

    /// Records `target` as the active target; synthetic capture has no other state to rebuild.
    fn reconfigure_target(&mut self, target: CaptureTarget) -> Result<(), CaptureError> {
        self.active_target = target;
        self.last_frame = None;
        Ok(())
    }
}

/// Configuration for Windows Graphics Capture (WGC) Seamless RemoteApp single-window capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WgcWindowCaptureConfig {
    /// Raw HWND value of the window to capture.
    pub hwnd: u64,
    /// On Windows 11 21H2+, disables the yellow capture border via `GraphicsCaptureSession::SetIsBorderRequired(false)`.
    pub disable_win11_yellow_border: bool,
    /// Hide cursor in video stream because PrismaDesk delivers hardware cursor over 0ms `CursorFastPath`.
    pub capture_cursor_in_video: bool,
}

#[cfg(windows)]
/// Partial-copy and cross-adapter helpers for the DXGI capture path; see the module docs.
mod idd_copy;

#[cfg(windows)]
/// Windows DXGI Desktop Duplication capture engine and display topology enumeration.
///
/// The backend picks one primary D3D11 device (preferring an NVIDIA adapter) and creates an
/// `IDXGIOutputDuplication` plus a persistent BGRA8 VRAM texture per bound display. Display
/// identities come from QueryDisplayConfig paths, monitor ContainerIds and IDD arrival hints keyed
/// by adapter LUID + target id, never from DXGI output ordinals once a snapshot exists.
///
/// Threading: the backend is `Send` but not `Sync`; all device, context and duplication access is
/// serialized through `&mut self` on the single capture thread. COM objects are released when the
/// enclosing structs are dropped.
pub mod windows_dxgi {
    use super::idd_copy::{ForeignAdapter, copy_texture, update_region};
    use std::cell::RefCell;
    use std::collections::{BTreeMap, BTreeSet};
    use std::ffi::c_void;
    use std::sync::{Mutex, OnceLock};

    use prismadesk_proto::{
        CursorFastUpdate, CursorPixelFormat, CursorShapePayload, DirtyRect, DisplayDescriptor,
        DisplayTopology,
    };
    use tracing::{debug, info, warn};
    use windows::Graphics::Capture::GraphicsCaptureSession;
    use windows::Win32::Devices::DeviceAndDriverInstallation::{
        DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, HDEVINFO, SP_DEVICE_INTERFACE_DATA,
        SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA, SetupDiDestroyDeviceInfoList,
        SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
        SetupDiGetDevicePropertyW,
    };
    use windows::Win32::Devices::Display::{
        DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
        DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_COMPONENT_VIDEO,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_COMPOSITE_VIDEO, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_D_JPN,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EXTERNAL,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_USB_TUNNEL,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DVI, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HD15,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_MIRACAST,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_SDI, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_SVIDEO,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EXTERNAL,
        DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
        DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo, GUID_DEVINTERFACE_MONITOR,
        GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
    };
    use windows::Win32::Devices::Properties::{DEVPKEY_Device_ContainerId, DEVPROP_TYPE_GUID};
    use windows::Win32::Foundation::{
        ERROR_INSUFFICIENT_BUFFER, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, GetLastError, HMODULE, LUID,
        POINT, RECT,
    };
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device,
        ID3D11DeviceContext, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_MORE_DATA, DXGI_ERROR_WAIT_TIMEOUT,
        DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
        DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
        DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1,
        IDXGIOutputDuplication, IDXGIResource,
    };
    use windows::Win32::Graphics::Gdi::{
        BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DEVMODEW, DIB_RGB_COLORS,
        DeleteDC, DeleteObject, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS,
        EnumDisplayMonitors, EnumDisplaySettingsExW, GetDIBits, GetMonitorInfoW, GetObjectW, HDC,
        HGDIOBJ, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW, MonitorFromRect,
    };
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
        SetProcessDpiAwarenessContext,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CURSOR_SHOWING, CURSORINFO, CURSORINFO_FLAGS, GetCursorInfo, GetCursorPos, GetIconInfo,
        GetSystemMetrics, HCURSOR, HICON, ICONINFO, SM_REMOTESESSION,
    };
    use windows::core::{GUID, Interface, PCWSTR};

    use super::{
        BatchDisplayBinding, BoundDisplayIdentity, CaptureError, CaptureTarget, CapturedFrame,
        CapturedPixelSource, CursorShapeCache, FrameCaptureBackend, IddOsIdentity,
        PhysicalOutputIdentity, PhysicalTopologyObservation, PhysicalTopologyRefresh,
        WgcWindowCaptureConfig, now_us, prismadesk_display_id_from_container_id,
    };

    #[link(name = "user32")]
    unsafe extern "system" {
        /// Opens a handle to the desktop currently receiving input, or null on failure.
        fn OpenInputDesktop(flags: u32, inherit: i32, desired_access: u32) -> *mut c_void;
        /// Assigns the given desktop to the calling thread; returns nonzero on success.
        fn SetThreadDesktop(desktop: *mut c_void) -> i32;
        /// Closes a desktop handle opened by `OpenInputDesktop`.
        fn CloseDesktop(desktop: *mut c_void) -> i32;
    }

    /// Re-binds the calling thread onto the active input desktop (`WinSta0\Default` or
    /// `WinSta0\Winlogon`) so DXGI `DuplicateOutput` seamlessly follows Lock Screen, Login, and
    /// UAC transitions without disconnecting.
    ///
    /// Failures are ignored: if the desktop cannot be switched, duplication setup fails later with
    /// its own error. A thread that already owns windows cannot switch desktops, so this is only
    /// meaningful on the capture thread before it creates any window.
    fn sync_thread_to_input_desktop() {
        // Win32 access rights: `GENERIC_ALL` and `DESKTOP_SWITCHDESKTOP` (0x0100).
        const GENERIC_ALL: u32 = 0x1000_0000;
        const DESKTOP_SWITCHDESKTOP: u32 = 0x0100;
        // SAFETY: all arguments are plain integers/option flags; a returned descriptor is closed
        // in the same scope and errors are ignored.
        unsafe {
            let desk = OpenInputDesktop(0, 0, GENERIC_ALL | DESKTOP_SWITCHDESKTOP);
            if !desk.is_null() {
                let _ = SetThreadDesktop(desk);
                let _ = CloseDesktop(desk);
            }
        }
    }

    /// Extracts an `HCURSOR` icon into the wire cursor format via `GetIconInfo` + `GetDIBits`.
    /// Color cursors become RGBA8 (icon alpha, AND mask applied); classic monochrome cursors are
    /// passed through as raw AND/XOR mask rows.
    fn read_cursor_icon_shape(cursor: HCURSOR) -> Option<CursorShapePayload> {
        // SAFETY: `cursor` comes from `GetCursorInfo` in the same thread; GDI handles returned by
        // `GetIconInfo` are deleted before returning and all DIB buffers are sized from `bm`.
        unsafe {
            let mut icon = ICONINFO::default();
            if GetIconInfo(HICON(cursor.0), &mut icon).is_err() {
                return None;
            }
            let has_color = !icon.hbmColor.is_invalid();
            let source = if has_color {
                icon.hbmColor
            } else {
                icon.hbmMask
            };
            // SAFETY: `BITMAP` is plain old data and `size_of::<BITMAP>()` matches the buffer.
            let mut bm = BITMAP::default();
            let got = GetObjectW(
                HGDIOBJ(source.0),
                std::mem::size_of::<BITMAP>() as i32,
                Some(&mut bm as *mut BITMAP as *mut c_void),
            ) != 0;

            let mut result = None;
            if got && bm.bmWidth > 0 && bm.bmHeight > 0 {
                let width = bm.bmWidth as u32;
                let rows = bm.bmHeight as u32;
                // A null HDC means "compatible with the current screen".
                let hdc = CreateCompatibleDC(None);
                if !hdc.is_invalid() {
                    let mut bmi = BITMAPINFO::default();
                    bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
                    bmi.bmiHeader.biWidth = width as i32;
                    bmi.bmiHeader.biHeight = -(rows as i32); // top-down rows
                    bmi.bmiHeader.biPlanes = 1;
                    bmi.bmiHeader.biBitCount = 32;
                    bmi.bmiHeader.biCompression = 0; // BI_RGB

                    let mut color = vec![0u8; (width * rows * 4) as usize];
                    // SAFETY: buffer length equals `width * rows * 4` bytes for a top-down 32bpp
                    // DIB, and `bmi` describes exactly that geometry.
                    let color_lines = if has_color {
                        GetDIBits(
                            hdc,
                            icon.hbmColor,
                            0,
                            rows,
                            Some(color.as_mut_ptr() as *mut c_void),
                            &mut bmi,
                            DIB_RGB_COLORS,
                        )
                    } else {
                        0
                    };

                    bmi.bmiHeader.biBitCount = 1;
                    let mask_stride = width.div_ceil(32) * 4;
                    let mut mask = vec![0u8; (mask_stride * rows) as usize];
                    // SAFETY: the monochrome DIB needs `mask_stride * rows` bytes, matching the
                    // buffer, and rows are 4-byte aligned per mask row as GDI requires.
                    let mask_lines = GetDIBits(
                        hdc,
                        icon.hbmMask,
                        0,
                        rows,
                        Some(mask.as_mut_ptr() as *mut c_void),
                        &mut bmi,
                        DIB_RGB_COLORS,
                    );

                    if has_color && color_lines > 0 && mask_lines > 0 {
                        let mut rgba = Vec::with_capacity((width * rows * 4) as usize);
                        for y in 0..rows {
                            for x in 0..width {
                                let i = ((y * width + x) * 4) as usize;
                                let mask_bit =
                                    (mask[(y * mask_stride + x / 8) as usize] >> (7 - (x % 8))) & 1;
                                let alpha = color[i + 3];
                                // AND = 1 means "keep the screen" (transparent); alpha = 0 with
                                // AND = 0 is the legacy XOR/invert pixel, rendered as opaque black.
                                if alpha == 0 && mask_bit == 0 {
                                    rgba.extend_from_slice(&[0, 0, 0, 255]);
                                } else {
                                    rgba.extend_from_slice(&[
                                        color[i + 2],
                                        color[i + 1],
                                        color[i],
                                        alpha,
                                    ]);
                                }
                            }
                        }
                        result = Some(CursorShapePayload {
                            format: CursorPixelFormat::Rgba8,
                            width: width.min(u16::MAX as u32) as u16,
                            height: rows.min(u16::MAX as u32) as u16,
                            hotspot_x: icon.xHotspot.min(u16::MAX as u32) as u16,
                            hotspot_y: icon.yHotspot.min(u16::MAX as u32) as u16,
                            pixels: rgba,
                        });
                    } else if !has_color && mask_lines > 0 {
                        // Monochrome cursor: hbmMask stacks the AND rows above the XOR rows.
                        result = Some(CursorShapePayload {
                            format: CursorPixelFormat::MonochromeAndXor,
                            width: width.min(u16::MAX as u32) as u16,
                            height: (rows / 2).min(u16::MAX as u32) as u16,
                            hotspot_x: icon.xHotspot.min(u16::MAX as u32) as u16,
                            hotspot_y: icon.yHotspot.min(u16::MAX as u32) as u16,
                            pixels: mask,
                        });
                    }
                    let _ = DeleteDC(hdc);
                }
            }

            // GetIconInfo hands ownership of both bitmaps to the caller.
            let _ = DeleteObject(HGDIOBJ(icon.hbmMask.0));
            let _ = DeleteObject(HGDIOBJ(icon.hbmColor.0));
            result
        }
    }

    /// Stable identity of one DXGI output, used to detect mode/topology changes and stale bindings.
    #[derive(Clone, PartialEq, Eq)]
    struct DxgiOutputIdentity {
        /// Logical display id (IDD ContainerId id or physical fallback ordinal).
        display_id: u32,
        /// Adapter LUID that owns the output.
        adapter_luid: LUID,
        /// Win32 device name such as `\\.\DISPLAY1`.
        device_name: String,
        /// QDC monitor device interface path when it could be resolved.
        monitor_device_path: Option<String>,
        /// Monitor device ContainerId when available.
        container_id: Option<u128>,
        /// OS target id from the IDD arrival hints, when bound through them.
        os_target_id: Option<u32>,
        /// True when the identity is known to belong to a PrismaDesk IDD output.
        is_prismadesk_idd: bool,
    }

    /// One active display path resolved from QueryDisplayConfig.
    #[derive(Clone)]
    struct QdcMonitorPath {
        /// Adapter LUID of the path's source (the DXGI output's adapter).
        source_adapter_luid: LUID,
        /// GDI device name of the source, e.g. `\\.\DISPLAY1`.
        source_device_name: String,
        /// Adapter LUID of the path's target (often the IDD's indirect adapter).
        target_adapter_luid: LUID,
        /// OS target id (`DISPLAYCONFIG_PATH_TARGET_INFO.id`) of the path.
        target_id: u32,
        /// QDC output technology (`DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY.0`).
        output_technology: i32,
        /// Monitor device interface path reported for the target.
        monitor_device_path: String,
    }

    /// Resolved QDC path for an IDD display matched from its arrival identity hint.
    #[derive(Clone)]
    struct DirectIddPath {
        /// Logical display id claimed by the hint.
        display_id: u32,
        /// ContainerId parsed and validated from the hint.
        container_id: u128,
        /// OS display target id asserted by the hint.
        os_target_id: u32,
        /// Monitor device interface path taken from the matched QDC path.
        monitor_device_path: String,
    }

    /// Result of validating IDD arrival hints against the active QDC paths.
    ///
    /// A per-hint identity error is recorded against that logical display and skipped; it never
    /// removes healthy outputs from the enumeration. The only batch-level error is a global QDC
    /// failure while IDD hints still need to be resolved.
    struct DirectIddPathResolution {
        /// Validated target bindings keyed by the DXGI output that owns them.
        paths: BTreeMap<DxgiOutputKey, DirectIddPath>,
        /// Logical IDD display ids whose hint was invalid, stale or conflicting.
        rejected_displays: BTreeMap<u32, String>,
    }

    impl DirectIddPathResolution {
        /// Creates an empty resolution.
        fn new() -> Self {
            Self {
                paths: BTreeMap::new(),
                rejected_displays: BTreeMap::new(),
            }
        }

        /// Records why one logical IDD display's hint cannot be trusted and degrades only it.
        fn reject_display(&mut self, display_id: u32, reason: String) {
            warn!(display_id, "ignoring IDD arrival identity: {reason}");
            self.rejected_displays.entry(display_id).or_insert(reason);
        }
    }

    /// Map key for a DXGI output: adapter LUID parts plus lower-cased GDI device name.
    type DxgiOutputKey = (i32, u32, String);

    /// Result of one topology enumeration: public descriptors plus private lookup tables that
    /// later binds use instead of DXGI ordinals.
    struct DisplayTopologySnapshot {
        /// Public topology returned to the host.
        topology: DisplayTopology,
        /// Stable identity per logical display id.
        identities: BTreeMap<u32, DxgiOutputIdentity>,
        /// Desktop rectangle per logical display id, used for cursor-to-display lookup.
        rects: Vec<(u32, RECT)>,
        /// True when every enumerated output resolved to a reliable identity.
        complete: bool,
    }

    /// Accumulates per-output DXGI enumeration results into a snapshot.
    ///
    /// An output whose identity cannot be resolved, or whose display id conflicts with an earlier
    /// output, is recorded as an error and skipped so every healthy output still reaches the
    /// snapshot. Finishing fails the whole enumeration only when DXGI enumerated outputs but none
    /// of them yielded a reliable identity.
    struct DisplayTopologySnapshotBuilder {
        /// Public descriptors for outputs whose identities resolved uniquely.
        displays: Vec<DisplayDescriptor>,
        /// Stable identity per logical display id.
        identities: BTreeMap<u32, DxgiOutputIdentity>,
        /// Desktop rectangle per logical display id.
        rects: Vec<(u32, RECT)>,
        /// Errors recorded for skipped outputs, used to fail an all-unresolved enumeration.
        errors: Vec<String>,
    }

    impl DisplayTopologySnapshotBuilder {
        /// Creates an empty builder.
        fn new() -> Self {
            Self {
                displays: Vec::new(),
                identities: BTreeMap::new(),
                rects: Vec::new(),
                errors: Vec::new(),
            }
        }

        /// Records one output whose identity could not be resolved and skips only that output.
        fn record_failure(&mut self, output: &str, error: String) {
            warn!(
                output,
                "skipping DXGI output with unresolved identity: {error}"
            );
            self.errors.push(format!("{output}: {error}"));
        }

        /// Records one resolved output, skipping it when its display id is already claimed.
        fn record_resolved(
            &mut self,
            identity: DxgiOutputIdentity,
            descriptor: DisplayDescriptor,
            rect: RECT,
        ) {
            let display_id = identity.display_id;
            if let Some(previous) = self.identities.get(&display_id) {
                let message = format!(
                    "display id {display_id} is claimed by both {} and {}; refusing ambiguous capture routing",
                    previous.device_name, descriptor.name
                );
                warn!(output = %descriptor.name, "{message}");
                self.errors.push(message);
                return;
            }
            self.identities.insert(display_id, identity);
            self.displays.push(descriptor);
            self.rects.push((display_id, rect));
        }

        /// Returns the healthy snapshot, or fails when no output identity could be resolved.
        fn finish(self) -> Result<DisplayTopologySnapshot, CaptureError> {
            if self.displays.is_empty() && !self.errors.is_empty() {
                return Err(CaptureError::Platform(format!(
                    "no DXGI output identity could be resolved: {}",
                    self.errors.join("; ")
                )));
            }
            let complete = self.errors.is_empty();
            Ok(DisplayTopologySnapshot {
                topology: DisplayTopology {
                    displays: self.displays,
                    privacy_blank_screen: false,
                },
                identities: self.identities,
                rects: self.rects,
                complete,
            })
        }
    }

    /// Converts a NUL-terminated UTF-16 Win32 buffer into a `String`, ignoring any tail after the
    /// first NUL.
    fn wide_z(value: &[u16]) -> String {
        let end = value.iter().position(|&c| c == 0).unwrap_or(value.len());
        String::from_utf16_lossy(&value[..end])
    }

    /// Compares two Win32 LUIDs by value (they do not implement `PartialEq`).
    fn same_luid(left: &LUID, right: &LUID) -> bool {
        left.HighPart == right.HighPart && left.LowPart == right.LowPart
    }

    /// Builds a case-insensitive lookup key for an output on `adapter_luid` named `device_name`.
    fn output_key(adapter_luid: &LUID, device_name: &str) -> DxgiOutputKey {
        (
            adapter_luid.HighPart,
            adapter_luid.LowPart,
            device_name.to_ascii_lowercase(),
        )
    }

    /// Returns `true` when the adapter description looks like a PrismaDesk IDD adapter.
    fn is_prismadesk_adapter(gpu_name: &str) -> bool {
        gpu_name.to_ascii_lowercase().contains("prismadesk")
    }

    /// Returns `true` when an adapter description identifies an indirect/virtual display adapter.
    ///
    /// This is a positively conservative denylist used both for DXGI virtual-flag classification
    /// and for refusing GDI physical mode changes on adapters that are not proven physical.
    fn is_indirect_adapter_description(description: &str) -> bool {
        let lower = description.to_ascii_lowercase();
        ["prismadesk", "indirect", "iddsample", "virtual display"]
            .iter()
            .any(|marker| lower.contains(marker))
    }

    /// Snapshots one DXGI output identity into its cross-platform batch-binding record.
    fn bound_identity_from_dxgi(identity: &DxgiOutputIdentity) -> BoundDisplayIdentity {
        BoundDisplayIdentity {
            display_id: identity.display_id,
            adapter_luid_high: identity.adapter_luid.HighPart,
            adapter_luid_low: identity.adapter_luid.LowPart,
            device_name: identity.device_name.clone(),
            monitor_device_path: identity.monitor_device_path.clone(),
            container_id: identity.container_id,
            os_target_id: identity.os_target_id,
            is_prismadesk_idd: identity.is_prismadesk_idd,
        }
    }

    /// Reads all active display paths from QueryDisplayConfig, resolving source and target names.
    ///
    /// Retries up to four times when the buffer size becomes stale because displays changed
    /// between the size query and the data query. Returns an error string if the API fails for
    /// another reason, times out, or a name query fails.
    fn query_display_config_paths() -> Result<Vec<QdcMonitorPath>, String> {
        let mut path_count = 0_u32;
        let mut mode_count = 0_u32;
        // SAFETY: both out-pointers are valid stack `u32` locals for the duration of the call.
        let size_code = unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
        };
        if size_code != ERROR_SUCCESS {
            return Err(format!(
                "GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS) failed: {size_code:?}"
            ));
        }

        let paths = 'query: {
            // Display changes between the size query and QueryDisplayConfig are expected during
            // IDD arrival/departure. Retry with the counts returned by Windows, never with ordinals.
            for _ in 0..4 {
                let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
                let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
                let mut returned_path_count = path_count;
                let mut returned_mode_count = mode_count;
                // SAFETY: the path and mode buffers are sized from the latest returned counts;
                // the counts are updated by the API and the buffers are truncated afterwards.
                let code = unsafe {
                    QueryDisplayConfig(
                        QDC_ONLY_ACTIVE_PATHS,
                        &mut returned_path_count,
                        paths.as_mut_ptr(),
                        &mut returned_mode_count,
                        modes.as_mut_ptr(),
                        None,
                    )
                };
                if code == ERROR_SUCCESS {
                    paths.truncate(returned_path_count as usize);
                    break 'query paths;
                }
                if code != ERROR_INSUFFICIENT_BUFFER {
                    return Err(format!(
                        "QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS) failed: {code:?}"
                    ));
                }
                path_count = returned_path_count.max(path_count.saturating_add(1));
                mode_count = returned_mode_count.max(mode_count.saturating_add(1));
            }
            return Err(
                "QueryDisplayConfig did not stabilize after four display-change retries".into(),
            );
        };

        let mut result = Vec::with_capacity(paths.len());
        for path in paths {
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                ..Default::default()
            };
            // SAFETY: the header is initialized with the documented type and structure size and
            // the buffer is a valid `DISPLAYCONFIG_SOURCE_DEVICE_NAME`.
            let source_code = unsafe { DisplayConfigGetDeviceInfo(&mut source.header) };
            if source_code != ERROR_SUCCESS.0 as i32 {
                return Err(format!(
                    "DisplayConfigGetDeviceInfo(GET_SOURCE_NAME, source id {}) failed: {source_code}",
                    path.sourceInfo.id
                ));
            }

            let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                    size: std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                },
                ..Default::default()
            };
            // SAFETY: same contract as the source-name query above, with the target structure.
            let target_code = unsafe { DisplayConfigGetDeviceInfo(&mut target.header) };
            if target_code != ERROR_SUCCESS.0 as i32 {
                return Err(format!(
                    "DisplayConfigGetDeviceInfo(GET_TARGET_NAME, target id {}) failed: {target_code}",
                    path.targetInfo.id
                ));
            }
            result.push(QdcMonitorPath {
                source_adapter_luid: path.sourceInfo.adapterId,
                source_device_name: wide_z(&source.viewGdiDeviceName),
                target_adapter_luid: path.targetInfo.adapterId,
                target_id: path.targetInfo.id,
                output_technology: path.targetInfo.outputTechnology.0,
                monitor_device_path: wide_z(&target.monitorDevicePath),
            });
        }
        Ok(result)
    }

    /// Matches each IDD arrival hint to exactly one active QDC path by target adapter LUID and
    /// target id, keyed by the path's DXGI source output.
    ///
    /// Every hint must carry a ContainerId whose embedded display id matches its display_id.
    /// Invalid containers, duplicate display ids, zero or multiple path matches, and hints that
    /// claim an already-bound output are recorded against that display and skipped, because a
    /// wrong binding would capture another monitor while a stale hint must not hide healthy
    /// outputs. Only a global QDC failure while hints need resolution fails the whole batch.
    fn build_direct_idd_paths(
        qdc_paths: &Result<Vec<QdcMonitorPath>, String>,
        hints: &[IddOsIdentity],
    ) -> Result<DirectIddPathResolution, String> {
        let mut resolution = DirectIddPathResolution::new();
        if hints.is_empty() {
            return Ok(resolution);
        }
        let paths = qdc_paths
            .as_ref()
            .map_err(|err| format!("cannot resolve IDD OS target identities: {err}"))?;
        let mut validated_hints = BTreeMap::new();
        for hint in hints {
            let Some(container_id) = hint.validated_container_id() else {
                resolution.reject_display(
                    hint.display_id,
                    format!(
                        "IDD display {} has an invalid or mismatched container_id {:?}",
                        hint.display_id, hint.container_id
                    ),
                );
                continue;
            };
            let target_luid = LUID {
                HighPart: hint.os_adapter_luid_high,
                LowPart: hint.os_adapter_luid_low,
            };
            let identity = (
                hint.os_adapter_luid_high,
                hint.os_adapter_luid_low,
                hint.os_target_id,
                container_id,
            );
            if validated_hints.contains_key(&hint.display_id) {
                resolution.reject_display(
                    hint.display_id,
                    format!(
                        "duplicate IDD OS identity for logical display {}",
                        hint.display_id
                    ),
                );
                continue;
            }
            validated_hints.insert(hint.display_id, identity);

            let mut matches = BTreeMap::new();
            for path in paths.iter().filter(|path| {
                same_luid(&path.target_adapter_luid, &target_luid)
                    && path.target_id == hint.os_target_id
            }) {
                matches.insert(
                    output_key(&path.source_adapter_luid, &path.source_device_name),
                    path,
                );
            }
            if matches.len() != 1 {
                resolution.reject_display(
                    hint.display_id,
                    format!(
                        "IDD display {} target LUID {:08x}:{:08x}, id {} matched {} active QDC sources; expected exactly one",
                        hint.display_id,
                        hint.os_adapter_luid_high,
                        hint.os_adapter_luid_low,
                        hint.os_target_id,
                        matches.len()
                    ),
                );
                continue;
            }
            let (key, path) = matches.into_iter().next().expect("one checked match");
            if let Some(existing) = resolution.paths.get(&key) {
                resolution.reject_display(
                    hint.display_id,
                    format!(
                        "multiple logical IDD displays claim target LUID {:08x}:{:08x}, id {} (already claimed by display {})",
                        hint.os_adapter_luid_high,
                        hint.os_adapter_luid_low,
                        hint.os_target_id,
                        existing.display_id
                    ),
                );
                continue;
            }
            resolution.paths.insert(
                key,
                DirectIddPath {
                    display_id: hint.display_id,
                    container_id,
                    os_target_id: hint.os_target_id,
                    monitor_device_path: path.monitor_device_path.clone(),
                },
            );
        }
        Ok(resolution)
    }

    /// Finds the unique QDC path whose source is the given DXGI adapter LUID and GDI name.
    ///
    /// The adapter LUID and the GDI name normally both have to match. Some machines report a
    /// different adapter LUID for the same output through DXGI than through QueryDisplayConfig
    /// (one GPU enumerated under several LUIDs, for example), so when no active path carries the
    /// DXGI adapter LUID the unique path with the same GDI source name is used instead. GDI source
    /// names are unique among the active paths of a session, and the caller still proves the
    /// monitor identity from the returned path's monitor device path and ContainerId, so zero
    /// matches and duplicate/ambiguous matches keep failing closed.
    fn find_monitor_path_for_dxgi_output(
        paths: &[QdcMonitorPath],
        adapter_luid: &LUID,
        device_name: &str,
    ) -> Result<QdcMonitorPath, String> {
        let on_adapter: Vec<&QdcMonitorPath> = paths
            .iter()
            .filter(|path| {
                same_luid(&path.source_adapter_luid, adapter_luid)
                    && path.source_device_name.eq_ignore_ascii_case(device_name)
            })
            .collect();
        match on_adapter.as_slice() {
            [path] => return Ok((*path).clone()),
            [] => {}
            _ => {
                return Err(format!(
                    "DXGI output {device_name} has {} ambiguous QDC monitor paths",
                    on_adapter.len()
                ));
            }
        }
        let by_name: Vec<&QdcMonitorPath> = paths
            .iter()
            .filter(|path| path.source_device_name.eq_ignore_ascii_case(device_name))
            .collect();
        match by_name.as_slice() {
            [path] => {
                report_adapter_luid_mismatch(device_name, adapter_luid, &path.source_adapter_luid);
                Ok((*path).clone())
            }
            [] => Err(format!(
                "DXGI output {device_name} has no active QDC monitor path"
            )),
            _ => Err(format!(
                "DXGI output {device_name} has {} ambiguous QDC monitor paths on other adapter LUIDs",
                by_name.len()
            )),
        }
    }

    /// Adapter-LUID mismatches already reported at `warn` level. A machine that always needs the
    /// name fallback would otherwise log every output again on each topology refresh.
    static REPORTED_LUID_MISMATCHES: OnceLock<Mutex<BTreeSet<(i32, u32, i32, u32, String)>>> =
        OnceLock::new();

    /// Reports one output's adapter-LUID mismatch at `warn` level the first time it is seen and at
    /// `debug` level afterwards.
    fn report_adapter_luid_mismatch(device_name: &str, dxgi_luid: &LUID, qdc_luid: &LUID) {
        let key = (
            dxgi_luid.HighPart,
            dxgi_luid.LowPart,
            qdc_luid.HighPart,
            qdc_luid.LowPart,
            device_name.to_string(),
        );
        let first = REPORTED_LUID_MISMATCHES
            .get_or_init(|| Mutex::new(BTreeSet::new()))
            .lock()
            .map(|mut reported| reported.insert(key))
            .unwrap_or(true);
        if first {
            warn!(
                output = %device_name,
                dxgi_adapter_luid = ?dxgi_luid,
                qdc_source_adapter_luid = ?qdc_luid,
                "DXGI and QueryDisplayConfig disagree on this output's adapter LUID; using the unique active path with the same GDI source name"
            );
        } else {
            debug!(
                output = %device_name,
                "reusing the unique active QDC path with the same GDI source name"
            );
        }
    }

    /// Returns whether the current process runs inside a Remote Desktop Services session.
    pub(super) fn is_remote_desktop_session() -> bool {
        // SAFETY: `GetSystemMetrics` takes a plain index and returns 0 when unsupported.
        unsafe { GetSystemMetrics(SM_REMOTESESSION) != 0 }
    }

    /// Formats a `DuplicateOutput` failure, adding actionable guidance for RDP sessions.
    ///
    /// An active RDP session renders through the Microsoft Remote Display indirect display
    /// driver (`DISPLAY321+`), which rejects DXGI Desktop Duplication with `E_INVALIDARG`
    /// (`0x80070057`). Without this hint the raw COM error sends users chasing display drivers.
    fn duplicate_output_error(
        display_label: &str,
        error: &windows::core::Error,
        remote_session: bool,
    ) -> CaptureError {
        if remote_session {
            CaptureError::Platform(format!(
                "DuplicateOutput({display_label}): {error}；当前处于 Windows 远程桌面 (RDP) 会话，RDP 间接显示驱动不支持 DXGI 桌面复制抓屏。请断开 Mac/其他电脑上的 Windows 远程桌面连接，在 Windows 物理控制台会话（直接连接显示器的桌面）中运行受控端"
            ))
        } else {
            CaptureError::Platform(format!("DuplicateOutput({display_label}): {error}"))
        }
    }

    /// RAII wrapper that destroys a SetupAPI device information set on drop.
    struct DeviceInfoSet(HDEVINFO);

    impl Drop for DeviceInfoSet {
        fn drop(&mut self) {
            // SAFETY: `self.0` is the handle returned by `SetupDiGetClassDevsW` and is destroyed
            // exactly once here.
            let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
        }
    }

    /// Queries the `DEVPKEY_Device_ContainerId` GUID of the monitor interface with the given path.
    ///
    /// Returns `Ok(None)` when no present monitor interface matches the path and an error when
    /// SetupAPI fails or the property has an unexpected type.
    fn query_monitor_container_id(monitor_device_path: &str) -> Result<Option<u128>, String> {
        // SAFETY: returns an owned HDEVINFO (or error) that is immediately wrapped in RAII.
        let set = unsafe {
            SetupDiGetClassDevsW(
                Some(&GUID_DEVINTERFACE_MONITOR),
                PCWSTR::null(),
                None,
                DIGCF_DEVICEINTERFACE | DIGCF_PRESENT,
            )
        }
        .map(DeviceInfoSet)
        .map_err(|err| format!("SetupDiGetClassDevsW(GUID_DEVINTERFACE_MONITOR): {err}"))?;

        for member_index in 0_u32.. {
            let mut interface_data = SP_DEVICE_INTERFACE_DATA {
                cbSize: std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..Default::default()
            };
            // SAFETY: `set` outlives the loop and `interface_data` has its `cbSize` initialized.
            let enumerated = unsafe {
                SetupDiEnumDeviceInterfaces(
                    set.0,
                    None,
                    &GUID_DEVINTERFACE_MONITOR,
                    member_index,
                    &mut interface_data,
                )
            };
            if let Err(err) = enumerated {
                // SAFETY: `GetLastError` takes no arguments and only reads thread-local state.
                let last_error = unsafe { GetLastError() };
                if last_error == ERROR_NO_MORE_ITEMS {
                    break;
                }
                return Err(format!(
                    "SetupDiEnumDeviceInterfaces({member_index}) failed: {last_error:?}: {err}"
                ));
            }

            let mut required_bytes = 0_u32;
            // SAFETY: passing a null detail buffer asks only for the required byte count.
            let size_query = unsafe {
                SetupDiGetDeviceInterfaceDetailW(
                    set.0,
                    &interface_data,
                    None,
                    0,
                    Some(&mut required_bytes),
                    None,
                )
            };
            if let Err(err) = size_query {
                // SAFETY: `GetLastError` takes no arguments and only reads thread-local state.
                let last_error = unsafe { GetLastError() };
                if last_error != ERROR_INSUFFICIENT_BUFFER {
                    return Err(format!(
                        "SetupDiGetDeviceInterfaceDetailW(size) failed: {last_error:?}: {err}"
                    ));
                }
            }
            let header_bytes = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
            if (required_bytes as usize) < header_bytes {
                return Err(
                    "SetupDiGetDeviceInterfaceDetailW returned an invalid buffer size".into(),
                );
            }

            // Vec<u64> gives the detail header suitable alignment on every supported architecture.
            let mut storage = vec![0_u64; (required_bytes as usize).div_ceil(8)];
            let detail = storage
                .as_mut_ptr()
                .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
            // SAFETY: `storage` holds at least `header_bytes` (checked above) and is aligned for
            // the detail header; only `cbSize` is written here.
            unsafe { (*detail).cbSize = header_bytes as u32 };
            let mut devinfo = SP_DEVINFO_DATA {
                cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
                ..Default::default()
            };
            // SAFETY: `detail` points into `storage` of `required_bytes` bytes and `devinfo` has
            // its `cbSize` set; the API writes the path NUL-terminated within the buffer.
            unsafe {
                SetupDiGetDeviceInterfaceDetailW(
                    set.0,
                    &interface_data,
                    Some(detail),
                    required_bytes,
                    None,
                    Some(&mut devinfo),
                )
            }
            .map_err(|err| format!("SetupDiGetDeviceInterfaceDetailW(data): {err}"))?;

            let path_offset = std::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath);
            let path_units = (required_bytes as usize - path_offset) / 2;
            // SAFETY: `detail` was filled by the API; `path_units` bounds the UTF-16 slice to
            // the remaining bytes of the validated `required_bytes` buffer.
            let device_path = unsafe {
                let pointer = std::ptr::addr_of!((*detail).DevicePath).cast::<u16>();
                wide_z(std::slice::from_raw_parts(pointer, path_units))
            };
            if !device_path.eq_ignore_ascii_case(monitor_device_path) {
                continue;
            }

            let mut container_id = GUID::zeroed();
            let mut property_type = DEVPROP_TYPE_GUID;
            // SAFETY: `container_id` is a live stack `GUID` and the slice spans exactly its bytes.
            let property_bytes = unsafe {
                std::slice::from_raw_parts_mut(
                    std::ptr::addr_of_mut!(container_id).cast::<u8>(),
                    std::mem::size_of::<GUID>(),
                )
            };
            // SAFETY: `devinfo` belongs to `set`, `property_bytes` is a valid `GUID`-sized
            // output buffer, and the property type is verified immediately afterwards.
            unsafe {
                SetupDiGetDevicePropertyW(
                    set.0,
                    &devinfo,
                    &DEVPKEY_Device_ContainerId,
                    &mut property_type,
                    Some(property_bytes),
                    None,
                    0,
                )
            }
            .map_err(|err| {
                format!("SetupDiGetDevicePropertyW(DEVPKEY_Device_ContainerId): {err}")
            })?;
            if property_type != DEVPROP_TYPE_GUID {
                return Err(format!(
                    "DEVPKEY_Device_ContainerId has unexpected type {:?}",
                    property_type
                ));
            }
            return Ok(Some(container_id.to_u128()));
        }
        Ok(None)
    }

    /// Returns `true` for the stable Win32 monitor device-name form `\\.\DISPLAYn`.
    fn is_stable_gdi_device_name(device_name: &str) -> bool {
        let bytes = device_name.as_bytes();
        bytes.len() > 4 && bytes.starts_with(b"\\\\.\\")
    }

    /// Returns `true` only for QDC output technologies that represent a physical connector.
    fn is_physical_output_technology(technology: i32) -> bool {
        [
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HD15.0,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_SVIDEO.0,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_COMPOSITE_VIDEO.0,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_COMPONENT_VIDEO.0,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DVI.0,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI.0,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS.0,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_D_JPN.0,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_SDI.0,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EXTERNAL.0,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED.0,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EXTERNAL.0,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED.0,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_USB_TUNNEL.0,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL.0,
        ]
        .contains(&technology)
    }

    /// Positive identity verdict for one GDI monitor device name.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum GdiDisplayIdentity {
        /// A unique active QDC path, known physical output technology, non-indirect adapters and
        /// a non-PrismaDesk monitor ContainerId positively identify a physical output.
        Physical,
        /// The output is known to be indirect/virtual and must never be resized through GDI.
        Indirect(String),
        /// The identity could not be positively established; callers must fail closed.
        Unresolved(String),
    }

    impl GdiDisplayIdentity {
        /// Returns `true` only when physical output identity was positively established.
        pub fn is_physical(&self) -> bool {
            matches!(self, Self::Physical)
        }

        /// Returns `true` when the output is known to be indirect/virtual.
        pub fn is_indirect(&self) -> bool {
            matches!(self, Self::Indirect(_))
        }

        /// Returns a human-readable detail for logs and refusal diagnostics.
        pub fn detail(&self) -> &str {
            match self {
                Self::Physical => "verified physical display identity",
                Self::Indirect(detail) | Self::Unresolved(detail) => detail,
            }
        }
    }

    /// Positive physical-display identity proof captured when a GDI output is classified.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct GdiPhysicalDisplayProof {
        /// Monitor device interface path reported by the QDC target for the output.
        pub monitor_device_path: String,
        /// Monitor device ContainerId parsed from SetupAPI, verified not to belong to PrismaDesk.
        pub container_id: u128,
    }

    /// Correlates one GDI device name against QDC paths, DXGI adapters and SetupAPI ContainerId.
    ///
    /// This is the host's positive physical-identity check for mode changes performed through
    /// `ChangeDisplaySettingsExW`, which bypasses the IDD driver's lease authorization. It is a
    /// host-side identity classification gate, not a claim that the driver lease authorization
    /// itself is weaker: IDD outputs remain protected by the driver lease on their own path and
    /// are refused here because no driver lease has been verified by this path.
    #[cfg(test)]
    fn correlate_gdi_display_identity(
        device_name: &str,
        qdc_paths: &Result<Vec<QdcMonitorPath>, String>,
        adapters: &Result<BTreeMap<(i32, u32), String>, String>,
        container_lookup: &mut dyn FnMut(&str) -> Result<Option<u128>, String>,
    ) -> GdiDisplayIdentity {
        correlate_gdi_display_identity_with_proof(
            device_name,
            qdc_paths,
            adapters,
            container_lookup,
        )
        .0
    }

    /// Correlates one GDI device name and also returns the monitor device path and ContainerId
    /// proof when the verdict is [`GdiDisplayIdentity::Physical`].
    fn correlate_gdi_display_identity_with_proof(
        device_name: &str,
        qdc_paths: &Result<Vec<QdcMonitorPath>, String>,
        adapters: &Result<BTreeMap<(i32, u32), String>, String>,
        container_lookup: &mut dyn FnMut(&str) -> Result<Option<u128>, String>,
    ) -> (GdiDisplayIdentity, Option<GdiPhysicalDisplayProof>) {
        if !is_stable_gdi_device_name(device_name) {
            return (
                GdiDisplayIdentity::Unresolved(format!(
                    "device name {device_name:?} is not a stable Win32 monitor name"
                )),
                None,
            );
        }
        let paths = match qdc_paths {
            Ok(paths) => paths,
            Err(err) => {
                return (
                    GdiDisplayIdentity::Unresolved(format!(
                        "QueryDisplayConfig failed for {device_name}: {err}"
                    )),
                    None,
                );
            }
        };
        let mut matches = paths
            .iter()
            .filter(|path| path.source_device_name.eq_ignore_ascii_case(device_name));
        let Some(path) = matches.next() else {
            return (
                GdiDisplayIdentity::Unresolved(format!("no active QDC path maps to {device_name}")),
                None,
            );
        };
        if matches.next().is_some() {
            return (
                GdiDisplayIdentity::Unresolved(format!(
                    "multiple active QDC paths map to {device_name}"
                )),
                None,
            );
        }
        let technology = path.output_technology;
        if technology == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL.0
            || technology == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED.0
        {
            return (
                GdiDisplayIdentity::Indirect(format!(
                    "QDC output technology {technology} for {device_name} is an indirect display path"
                )),
                None,
            );
        }
        if technology == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_MIRACAST.0 {
            return (
                GdiDisplayIdentity::Indirect(format!(
                    "QDC output technology {technology} for {device_name} is a Miracast path"
                )),
                None,
            );
        }
        if !is_physical_output_technology(technology) {
            return (
                GdiDisplayIdentity::Unresolved(format!(
                    "QDC output technology {technology} for {device_name} is not a positively known physical output technology"
                )),
                None,
            );
        }
        let adapter_map = match adapters {
            Ok(adapters) => adapters,
            Err(err) => {
                return (
                    GdiDisplayIdentity::Unresolved(format!(
                        "DXGI adapter enumeration failed for {device_name}: {err}"
                    )),
                    None,
                );
            }
        };
        let source_key = (
            path.source_adapter_luid.HighPart,
            path.source_adapter_luid.LowPart,
        );
        let target_key = (
            path.target_adapter_luid.HighPart,
            path.target_adapter_luid.LowPart,
        );
        for (label, key) in [("source", source_key), ("target", target_key)] {
            let Some(description) = adapter_map.get(&key) else {
                return (
                    GdiDisplayIdentity::Unresolved(format!(
                        "{label} adapter LUID {:08x}:{:08x} for {device_name} is missing from DXGI adapters",
                        key.0, key.1
                    )),
                    None,
                );
            };
            if is_indirect_adapter_description(description) {
                return (
                    GdiDisplayIdentity::Indirect(format!(
                        "{label} adapter for {device_name} is indirect: {description}"
                    )),
                    None,
                );
            }
        }
        if path.monitor_device_path.trim().is_empty() {
            return (
                GdiDisplayIdentity::Unresolved(format!(
                    "QDC path for {device_name} has no monitor device interface path"
                )),
                None,
            );
        }
        let container_id = match container_lookup(&path.monitor_device_path) {
            Ok(Some(container_id)) => container_id,
            Ok(None) => {
                return (
                    GdiDisplayIdentity::Unresolved(format!(
                        "monitor interface {:?} for {device_name} has no present ContainerId",
                        path.monitor_device_path
                    )),
                    None,
                );
            }
            Err(err) => {
                return (
                    GdiDisplayIdentity::Unresolved(format!(
                        "monitor ContainerId query failed for {device_name}: {err}"
                    )),
                    None,
                );
            }
        };
        if let Some(display_id) = prismadesk_display_id_from_container_id(container_id) {
            return (
                GdiDisplayIdentity::Indirect(format!(
                    "monitor ContainerId for {device_name} belongs to PrismaDesk virtual display {display_id}"
                )),
                None,
            );
        }
        (
            GdiDisplayIdentity::Physical,
            Some(GdiPhysicalDisplayProof {
                monitor_device_path: path.monitor_device_path.clone(),
                container_id,
            }),
        )
    }

    /// Reads adapter LUID-to-description pairs from all DXGI adapters.
    fn collect_dxgi_adapter_descriptions() -> Result<BTreeMap<(i32, u32), String>, String> {
        // SAFETY: returns an owned COM factory on success; no pointers are passed in.
        let factory: IDXGIFactory1 =
            unsafe { CreateDXGIFactory1() }.map_err(|err| format!("CreateDXGIFactory1: {err}"))?;
        let mut adapters = BTreeMap::new();
        let mut adapter_idx = 0_u32;
        // SAFETY: enumeration stops at the adapter count; returned interfaces are owned.
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(adapter_idx) } {
            // SAFETY: GetDesc1 fills an owned descriptor value.
            let desc = unsafe { adapter.GetDesc1() }
                .map_err(|err| format!("GetDesc1(adapter {adapter_idx}): {err}"))?;
            adapters.insert(
                (desc.AdapterLuid.HighPart, desc.AdapterLuid.LowPart),
                wide_z(&desc.Description),
            );
            adapter_idx += 1;
        }
        Ok(adapters)
    }

    /// One read-only QDC, DXGI-adapter and SetupAPI snapshot used to classify GDI outputs.
    struct GdiIdentitySnapshot {
        qdc_paths: Result<Vec<QdcMonitorPath>, String>,
        adapters: Result<BTreeMap<(i32, u32), String>, String>,
    }

    impl GdiIdentitySnapshot {
        fn collect() -> Self {
            Self {
                qdc_paths: query_display_config_paths(),
                adapters: collect_dxgi_adapter_descriptions(),
            }
        }

        fn classify(&self, device_name: &str) -> GdiDisplayIdentity {
            self.classify_with_proof(device_name).0
        }

        fn classify_with_proof(
            &self,
            device_name: &str,
        ) -> (GdiDisplayIdentity, Option<GdiPhysicalDisplayProof>) {
            correlate_gdi_display_identity_with_proof(
                device_name,
                &self.qdc_paths,
                &self.adapters,
                &mut |path| query_monitor_container_id(path),
            )
        }
    }

    /// Positively classifies one GDI device name against fresh OS identity sources.
    ///
    /// Callers must only perform a physical mode change when the result
    /// [`GdiDisplayIdentity::is_physical`]. Any other result means the host could not positively
    /// prove the output is physical and must fail closed.
    pub fn classify_gdi_display_device(device_name: &str) -> GdiDisplayIdentity {
        classify_gdi_display_device_with_proof(device_name).0
    }

    /// Positively classifies one GDI device name and returns the monitor device path and
    /// ContainerId proof when the verdict is [`GdiDisplayIdentity::Physical`].
    ///
    /// Unstable device names fail closed without querying QDC or DXGI adapters because they can
    /// never be positively matched to a physical output.
    pub fn classify_gdi_display_device_with_proof(
        device_name: &str,
    ) -> (GdiDisplayIdentity, Option<GdiPhysicalDisplayProof>) {
        if !is_stable_gdi_device_name(device_name) {
            return (
                GdiDisplayIdentity::Unresolved(format!(
                    "device name {device_name:?} is not a stable Win32 monitor name"
                )),
                None,
            );
        }
        GdiIdentitySnapshot::collect().classify_with_proof(device_name)
    }

    /// Classifies a batch of GDI device names using one shared QDC/DXGI adapter snapshot.
    pub fn classify_gdi_display_devices(device_names: &[String]) -> Vec<GdiDisplayIdentity> {
        let snapshot = GdiIdentitySnapshot::collect();
        device_names
            .iter()
            .map(|device_name| snapshot.classify(device_name))
            .collect()
    }

    /// Resolves the stable identity of a DXGI output.
    ///
    /// An output claimed by an IDD arrival hint is verified against the monitor's current
    /// ContainerId. A stale or unverifiable hint is recorded against its logical display and the
    /// output falls back to its own QDC/ContainerId lookup so an unrelated output is not dropped
    /// with it.
    ///
    /// Every output, including physical outputs, must resolve exactly one active QDC path and a
    /// present monitor ContainerId. Only after those private identity fields are positively
    /// established may the DXGI ordinal serve as the logical compatibility id for a physical
    /// output; outputs on a PrismaDesk adapter must additionally yield a valid IDD ContainerId.
    ///
    /// Returns the resolved identity or an error string describing why this output is skipped.
    fn resolve_output_identity(
        dxgi_ordinal: u32,
        adapter_luid: LUID,
        device_name: &str,
        gpu_name: &str,
        qdc_paths: &Result<Vec<QdcMonitorPath>, String>,
        direct_paths: &mut DirectIddPathResolution,
    ) -> Result<DxgiOutputIdentity, String> {
        resolve_output_identity_with_lookup(
            dxgi_ordinal,
            adapter_luid,
            device_name,
            gpu_name,
            qdc_paths,
            direct_paths,
            &mut |path| query_monitor_container_id(path),
        )
    }

    /// Pure lookup-injected form of [`resolve_output_identity`] used by unit tests.
    fn resolve_output_identity_with_lookup(
        dxgi_ordinal: u32,
        adapter_luid: LUID,
        device_name: &str,
        gpu_name: &str,
        qdc_paths: &Result<Vec<QdcMonitorPath>, String>,
        direct_paths: &mut DirectIddPathResolution,
        container_lookup: &mut dyn FnMut(&str) -> Result<Option<u128>, String>,
    ) -> Result<DxgiOutputIdentity, String> {
        let key = output_key(&adapter_luid, device_name);
        let direct_match = direct_paths.paths.get(&key).cloned().or_else(|| {
            let mut by_name = direct_paths
                .paths
                .iter()
                .filter(|((_, _, name), _)| name.eq_ignore_ascii_case(device_name))
                .map(|(_, path)| path);
            let first = by_name.next()?;
            by_name.next().is_none().then(|| first.clone())
        });
        if let Some(direct) = direct_match {
            match container_lookup(&direct.monitor_device_path) {
                Ok(Some(actual_container)) if actual_container == direct.container_id => {
                    return Ok(DxgiOutputIdentity {
                        display_id: direct.display_id,
                        adapter_luid,
                        device_name: device_name.to_string(),
                        monitor_device_path: Some(direct.monitor_device_path.clone()),
                        container_id: Some(actual_container),
                        os_target_id: Some(direct.os_target_id),
                        is_prismadesk_idd: true,
                    });
                }
                Ok(Some(actual_container)) => {
                    direct_paths.reject_display(
                        direct.display_id,
                        format!(
                            "IDD display {} target id {} now has container {:032x}, expected {:032x}; refusing stale target binding",
                            direct.display_id, direct.os_target_id, actual_container, direct.container_id
                        ),
                    );
                }
                Ok(None) => {
                    direct_paths.reject_display(
                        direct.display_id,
                        format!(
                            "IDD display {} monitor interface {:?} was not found",
                            direct.display_id, direct.monitor_device_path
                        ),
                    );
                }
                Err(err) => {
                    direct_paths.reject_display(
                        direct.display_id,
                        format!(
                            "IDD display {} monitor interface {:?} ContainerId query failed: {err}",
                            direct.display_id, direct.monitor_device_path
                        ),
                    );
                }
            }
        }

        let prismadesk_adapter = is_prismadesk_adapter(gpu_name);
        let paths = qdc_paths
            .as_ref()
            .map_err(|err| format!("QDC display paths unavailable for {device_name}: {err}"))?;
        let path = find_monitor_path_for_dxgi_output(paths, &adapter_luid, device_name)?;
        let container_id = container_lookup(&path.monitor_device_path)
            .map_err(|err| {
                format!(
                    "monitor ContainerId query failed for {device_name} ({}): {err}",
                    path.monitor_device_path
                )
            })?
            .ok_or_else(|| {
                format!(
                    "monitor ContainerId unavailable for {device_name} ({}); refusing ordinal-only identity",
                    path.monitor_device_path
                )
            })?;
        let driver_display_id = prismadesk_display_id_from_container_id(container_id);
        if let Some(display_id) = driver_display_id
            && let Some(reason) = direct_paths.rejected_displays.get(&display_id)
        {
            return Err(format!(
                "IDD display {display_id} has a stale or conflicting arrival identity: {reason}"
            ));
        }
        if prismadesk_adapter && driver_display_id.is_none() {
            return Err(format!(
                "PrismaDesk adapter output {device_name} did not yield a valid IDD ContainerId; refusing to expose DXGI ordinal {dxgi_ordinal} as its display id"
            ));
        }
        // The DXGI ordinal is only a physical compatibility id after the unique QDC path and
        // present monitor ContainerId above have positively proven this output's identity.
        Ok(DxgiOutputIdentity {
            display_id: driver_display_id.unwrap_or(dxgi_ordinal),
            adapter_luid,
            device_name: device_name.to_string(),
            monitor_device_path: Some(path.monitor_device_path),
            container_id: Some(container_id),
            os_target_id: Some(path.target_id),
            is_prismadesk_idd: driver_display_id.is_some(),
        })
    }

    /// Per-session cursor fast-path state (one mouse cursor spans the whole desktop).
    struct CursorState {
        /// Shape hash cache shared with `CursorShapeCache::build_update`.
        cache: CursorShapeCache,
        /// True once any cursor update has been sent in this session.
        ever_sent: bool,
        /// True once a cursor bitmap has been sent, so later updates may omit the shape.
        shape_ever_sent: bool,
        /// Timestamp of the last emitted update in Unix-epoch microseconds.
        last_sent_us: u64,
    }

    impl CursorState {
        /// Creates cursor state with no prior updates sent.
        fn new() -> Self {
            Self {
                cache: CursorShapeCache::new(),
                ever_sent: false,
                shape_ever_sent: false,
                last_sent_us: 0,
            }
        }
    }

    /// Independent capture state of one display.
    struct OutputCapture {
        /// The output's DXGI duplication, acquired when the output was bound.
        duplication: IDXGIOutputDuplication,
        /// Stable identity captured at bind time; a mismatch later marks the output stale.
        identity: DxgiOutputIdentity,
        /// Populated only when this output lives on a different DXGI adapter than `self.device`
        /// (e.g. an indirect virtual display adapter paired with an NVIDIA discrete encoder GPU).
        foreign_adapter: Option<ForeignAdapter>,
        /// True when partial region copies are safe for this output: it is an IDD monitor with
        /// unrotated `DXGI_MODE_ROTATION_IDENTITY` output, so DXGI deltas match desktop pixels.
        allow_region_copy: bool,
        /// Size of the last successfully copied image to delta against, or `None` when the next
        /// image must be copied in full (first frame, rotation, masked protected content, error).
        idd_baseline: Option<(u32, u32)>,
        /// Persistent BGRA8 VRAM texture that receives each captured frame and is exposed to the
        /// encoder through `CapturedPixelSource::GpuD3d11Texture`.
        persistent_tex: Option<ID3D11Texture2D>,
        /// Dimensions of `persistent_tex`, recreated when the source size changes.
        persistent_size: (u32, u32),
        /// Frame counter for this output; starts at 0 and is incremented per copied image.
        frame_seq: u64,
        /// Reusable scratch buffer for `GetFramePointerShape` output.
        pointer_shape_buf: Vec<u8>,
        /// Reusable scratch buffer for `GetFrameDirtyRects` output.
        dirty_rect_buf: Vec<RECT>,
    }

    impl OutputCapture {
        /// Reads the acquired frame's dirty rectangles into wire `DirtyRect` values.
        ///
        /// `bytes` is `DXGI_OUTDUPL_FRAME_INFO::TotalMetadataBufferSize` and bounds the buffer
        /// passed to DXGI. Returns `None` when `bytes` is zero, the query fails, or the returned
        /// byte count is inconsistent, or when any rectangle has negative extent.
        fn dirty_rects(&mut self, bytes: u32) -> Option<Vec<DirtyRect>> {
            if bytes == 0 {
                return None;
            }
            let capacity = (bytes as usize).div_ceil(size_of::<RECT>());
            self.dirty_rect_buf.resize(capacity, RECT::default());
            let mut written = 0;
            // SAFETY: the buffer has capacity for `bytes` rounded up to whole `RECT`s and DXGI
            // writes at most `bytes` bytes, reported back in `written`.
            unsafe {
                self.duplication.GetFrameDirtyRects(
                    bytes,
                    self.dirty_rect_buf.as_mut_ptr(),
                    &mut written,
                )
            }
            .ok()?;
            if written > bytes || !(written as usize).is_multiple_of(size_of::<RECT>()) {
                return None;
            }
            self.dirty_rect_buf[..written as usize / size_of::<RECT>()]
                .iter()
                .map(|r| {
                    Some(DirtyRect {
                        x: r.left,
                        y: r.top,
                        width: r.right.checked_sub(r.left)?.try_into().ok()?,
                        height: r.bottom.checked_sub(r.top)?.try_into().ok()?,
                    })
                })
                .collect()
        }

        /// Copies the acquired desktop image into the persistent texture, fully or partially.
        ///
        /// A skipped or failed image clears `idd_baseline` so the next attempted copy is full.
        /// On success the collected dirty rects are attached to the returned frame, the frame
        /// counter increments, and `idd_baseline` is updated only when partial copies are enabled
        /// and protected content is not masked. Runs while the frame is still acquired (before
        /// `ReleaseFrame`).
        fn copy_image(
            &mut self,
            device: &ID3D11Device,
            context: &ID3D11DeviceContext,
            resource: Option<IDXGIResource>,
            info: &DXGI_OUTDUPL_FRAME_INFO,
            surface_id: u64,
        ) -> Result<Option<CapturedFrame>, CaptureError> {
            // A skipped or failed image breaks the delta chain. Only a completed copy
            // may become the next baseline, including after a resolution change.
            let baseline = self.idd_baseline.take();
            let Some(src) = resource.and_then(|r| r.cast::<ID3D11Texture2D>().ok()) else {
                return Ok(None);
            };
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: `src` is a valid acquired desktop texture and `desc` is a live local.
            unsafe { src.GetDesc(&mut desc) };
            let size = (desc.Width, desc.Height);
            let dirty = self.dirty_rects(info.TotalMetadataBufferSize);
            let region = update_region(baseline, size, info, dirty.as_deref(), |moves| {
                let mut bytes = 0;
                // SAFETY: `moves` is a live slice sized by `update_region`, and `bytes` receives
                // the bytes written; a short or failed read is reported back to `update_region`.
                unsafe {
                    self.duplication.GetFrameMoveRects(
                        size_of_val(moves) as u32,
                        moves.as_mut_ptr(),
                        &mut bytes,
                    )
                }
                .ok()?;
                Some(bytes as usize)
            });

            self.ensure_texture(device, desc.Width, desc.Height)?;
            let dst = self.persistent_tex.as_ref().expect("texture initialized");
            if let Some(foreign) = self.foreign_adapter.as_mut() {
                foreign.copy_to(context, &src, desc, dst, region.as_ref())?;
            } else {
                copy_texture(context, &src, dst, region.as_ref());
            }
            if self.allow_region_copy && !info.ProtectedContentMaskedOut.as_bool() {
                self.idd_baseline = Some(size);
            }
            self.frame_seq += 1;
            Ok(Some(CapturedFrame {
                surface_id,
                width: desc.Width,
                height: desc.Height,
                frame_seq: self.frame_seq,
                capture_timestamp_us: now_us(),
                dirty_rects: dirty.unwrap_or_default(),
                cursor_update: None,
                pixels: CapturedPixelSource::GpuD3d11Texture {
                    raw_texture_ptr: dst.as_raw() as usize,
                    raw_device_ptr: device.as_raw() as usize,
                },
            }))
        }

        /// Ensures `persistent_tex` exists with the given size, recreating it otherwise.
        ///
        /// The texture is a single-mip, single-sample `B8G8R8A8_UNORM` default-usage resource
        /// with shader-resource binding and no CPU access, matching what the encoder expects.
        /// Returns an error if D3D11 cannot allocate the texture.
        fn ensure_texture(
            &mut self,
            device: &ID3D11Device,
            width: u32,
            height: u32,
        ) -> Result<(), CaptureError> {
            if self.persistent_tex.is_some() && self.persistent_size == (width, height) {
                return Ok(());
            }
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
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            // SAFETY: `desc` is a fully initialized texture descriptor and `t` receives the
            // created COM texture, which is stored in `self.persistent_tex`.
            let tex = unsafe {
                let mut t = None;
                device
                    .CreateTexture2D(&desc, None, Some(&mut t))
                    .map_err(|e| {
                        CaptureError::Platform(format!("CreateTexture2D VRAM copy: {e}"))
                    })?;
                t.ok_or_else(|| CaptureError::Platform("null persistent VRAM texture".into()))?
            };
            self.persistent_tex = Some(tex);
            self.persistent_size = (width, height);
            // A recreated texture holds no copied image until the next successful copy, so the
            // last-frame replay must report absence rather than this uninitialized resource.
            self.frame_seq = 0;
            Ok(())
        }
    }

    /// Backoff state for an output whose duplication could not be (re)bound.
    struct OutputFailure {
        /// Earliest instant at which the next bind attempt may run (100 ms backoff).
        retry_at: std::time::Instant,
        /// Instant of the last warning log, used to throttle logging to once per five seconds.
        last_warning: std::time::Instant,
        /// Most recent bind error text, preserved while the retry backoff is active.
        last_error: String,
    }

    impl OutputFailure {
        /// Builds the concrete error returned on every tick while this bind backoff is active.
        fn retry_error(&self, display_id: u32) -> CaptureError {
            CaptureError::RetryDeferred {
                reason: format!(
                    "DXGI output bind for display {display_id} is backing off after: {}",
                    self.last_error
                ),
            }
        }
    }

    /// Drops cached output bindings and pending cursors that no longer match `identities`.
    ///
    /// Bindings are matched by stable identity, so a renumbered or recreated output releases its
    /// old duplication even when the logical display id is still present. Pending cursors only
    /// depend on the display id still existing.
    fn retain_current_display_bindings<B, C>(
        outputs: &mut BTreeMap<u32, B>,
        binding_identity: impl for<'a> Fn(&'a B) -> &'a DxgiOutputIdentity,
        pending_cursors: &mut BTreeMap<u32, C>,
        identities: &BTreeMap<u32, DxgiOutputIdentity>,
    ) {
        outputs.retain(|display_id, output| {
            identities.get(display_id) == Some(binding_identity(output))
        });
        pending_cursors.retain(|display_id, _| identities.contains_key(display_id));
    }

    /// Enables `ID3D10Multithread::SetMultithreadProtected(TRUE)` on `device` through the stable
    /// `IUnknown::QueryInterface` vtable slot so multiple NVENC sessions sharing one `ID3D11Device`
    /// can encode concurrently across threads without extra `windows` crate features.
    fn enable_d3d11_multithread_protection(device: &ID3D11Device) -> bool {
        use windows::core::BOOL;

        // IID_ID3D10Multithread = {9B7E4E00-342C-4106-A19F-4F2704F689F0}
        // (ID3D11Multithread shares the exact same IID and vtable layout.)
        const IID_ID3D10_MULTITHREAD: GUID =
            GUID::from_u128(0x9b7e_4e00_342c_4106_a19f_4f2704f689f0);

        #[repr(C)]
        struct IUnknownRawVtbl {
            query_interface:
                unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
            _add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
            _release: unsafe extern "system" fn(*mut c_void) -> u32,
        }
        #[repr(C)]
        struct Id3d10MultithreadVtbl {
            _query_interface:
                unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
            _add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
            release: unsafe extern "system" fn(*mut c_void) -> u32,
            _enter: unsafe extern "system" fn(*mut c_void),
            _leave: unsafe extern "system" fn(*mut c_void),
            set_multithread_protected: unsafe extern "system" fn(*mut c_void, BOOL) -> BOOL,
            _get_multithread_protected: unsafe extern "system" fn(*mut c_void) -> BOOL,
        }
        #[repr(C)]
        struct ComRaw {
            vtbl: *const IUnknownRawVtbl,
        }
        #[repr(C)]
        struct MtComRaw {
            vtbl: *const Id3d10MultithreadVtbl,
        }

        let dev_ptr = device.as_raw();
        if dev_ptr.is_null() {
            return false;
        }
        let mut mt_ptr: *mut c_void = std::ptr::null_mut();
        // SAFETY: `dev_ptr` is a live COM `ID3D11Device` whose first vtable entry is always
        // `IUnknown::QueryInterface`.
        let hr = unsafe {
            let obj = &*(dev_ptr as *const ComRaw);
            ((*obj.vtbl).query_interface)(dev_ptr, &IID_ID3D10_MULTITHREAD, &mut mt_ptr)
        };
        if hr < 0 || mt_ptr.is_null() {
            return false;
        }
        // SAFETY: `QueryInterface` succeeded with `IID_ID3D10_MULTITHREAD` and returned an owned
        // interface matching `Id3d10MultithreadVtbl`. Enable protection and release our handle.
        unsafe {
            let mt = &*(mt_ptr as *const MtComRaw);
            let _prev = ((*mt.vtbl).set_multithread_protected)(mt_ptr, BOOL::from(true));
            let _refs = ((*mt.vtbl).release)(mt_ptr);
        }
        true
    }

    /// Real Windows DXGI Output Duplication capture engine: one independent
    /// duplication and persistent VRAM texture per display, so every output can be its own track.
    pub struct DxgiWgcCaptureBackend {
        /// Primary D3D11 device on the encoder adapter (`primary_luid`), used for same-adapter
        /// duplications and the persistent frame textures.
        device: ID3D11Device,
        /// Immediate context paired with `device`, used for copies into persistent textures.
        context: ID3D11DeviceContext,
        /// Adapter LUID of `device`; outputs on other adapters use a `ForeignAdapter`.
        primary_luid: LUID,
        /// Bound capture state per logical display id. Duplications are created lazily by
        /// `capture_next_frame` through `bind_dxgi_output`.
        outputs: BTreeMap<u32, OutputCapture>,
        /// Desktop rectangle per display id (from the last enumeration), for cursor surface lookup.
        display_rects: RefCell<Vec<(u32, RECT)>>,
        /// Stable output identities from the last topology enumeration. DXGI ordinals are never
        /// used to locate an output after this snapshot has been built.
        display_identities: RefCell<BTreeMap<u32, DxgiOutputIdentity>>,
        /// Session-lifetime stable ID mapping for physical monitors across ordinal reorders.
        physical_display_ids: RefCell<super::StablePhysicalIdTable>,
        /// Full set of successful IDD arrival identities supplied by the host controller.
        idd_os_identities: Vec<IddOsIdentity>,
        /// A missing monitor must not re-enumerate every adapter at the stream FPS.
        bind_failures: BTreeMap<u32, OutputFailure>,
        /// Most recent WGC seamless-window target, cleared when a desktop target is configured.
        /// Window capture itself is only logged/configured here, not yet implemented.
        wgc_config: Option<WgcWindowCaptureConfig>,
        /// Cursor fast-path state shared across all displays (one cursor per desktop).
        cursor: CursorState,
        /// Cursor updates from pointer-only frames, keyed by display id.
        pending_cursors: BTreeMap<u32, CursorFastUpdate>,
        /// Next token for a read-only physical observation.
        next_physical_observation_id: u64,
        /// Exact candidate snapshot awaiting confirmation by the session control loop.
        pending_physical_observation: Option<(u64, DisplayTopologySnapshot)>,
        /// Last visible partial-snapshot warning, rate limited to one per five seconds.
        last_physical_degradation_warning: Option<std::time::Instant>,
        /// Cached lightweight monitor signature and timestamp so steady-state 500 ms polls avoid
        /// invoking `CreateDXGIFactory1` / `QueryDisplayConfig` / `SetupDiGetClassDevsW`.
        last_lightweight_sig: Option<(u64, std::time::Instant)>,
        /// Last complete topology snapshot matching `last_lightweight_sig`.
        last_observed_snapshot: Option<(DisplayTopology, BTreeMap<u32, PhysicalOutputIdentity>)>,
    }

    // SAFETY: D3D11 device & immediate context access is serialized via `&mut self` on the capture thread.
    unsafe impl Send for DxgiWgcCaptureBackend {}

    impl DxgiWgcCaptureBackend {
        /// Creates the capture backend and attempts to bind `initial_display_id`.
        ///
        /// Sets per-monitor-v2 DPI awareness for the process, attaches the calling thread to the
        /// active input desktop, selects the primary adapter (NVIDIA vendor `0x10DE` preferred,
        /// then outputs present, then largest dedicated VRAM) and creates a D3D11 device with
        /// feature level 11.1 or 11.0. A failed initial bind is logged and deferred to the first
        /// `capture_next_frame` call, so construction still succeeds.
        ///
        /// Must be called on the thread that will own all later capture calls.
        pub fn new(initial_display_id: u32) -> Result<Self, CaptureError> {
            // SAFETY: `SetProcessDpiAwarenessContext` takes a constant pseudo-handle and only
            // changes process-wide DPI awareness; failure (already set) is ignored.
            let _ = unsafe {
                SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
            };
            sync_thread_to_input_desktop();

            // SAFETY: returns an owned COM factory on success; no pointers are passed in.
            let factory: IDXGIFactory1 = unsafe {
                CreateDXGIFactory1()
                    .map_err(|e| CaptureError::InitFailed(format!("CreateDXGIFactory1: {e}")))?
            };

            // Pick the NVIDIA hardware encoder GPU (`0x10DE`) first (preferring one with outputs),
            // otherwise the adapter with outputs and largest VRAM, falling back to adapter 0.
            let mut best_adapter: Option<(IDXGIAdapter1, LUID, u32)> = None;
            let mut idx = 0u32;
            // SAFETY: `EnumAdapters1` returns `Err` past the last adapter; each returned adapter
            // is an owned COM interface kept only in `best_adapter` while scoring.
            while let Ok(candidate) = unsafe { factory.EnumAdapters1(idx) } {
                // SAFETY: `GetDesc1` fills an owned `DXGI_ADAPTER_DESC1` value.
                if let Ok(desc) = unsafe { candidate.GetDesc1() } {
                    // SAFETY: probing output 0 only tests availability; the output is released
                    // immediately on drop.
                    let has_outputs = unsafe { candidate.EnumOutputs(0) }.is_ok();
                    let is_nvidia = desc.VendorId == 0x10DE;
                    let vram_mb = (desc.DedicatedVideoMemory / (1024 * 1024)).min(0xFFFF) as u32;
                    // Higher bits dominate: NVIDIA vendor, then outputs present, then VRAM MiB.
                    let score =
                        (u32::from(is_nvidia) << 24) | (u32::from(has_outputs) << 20) | vram_mb;
                    if best_adapter.as_ref().is_none_or(|(_, _, s)| score > *s) {
                        best_adapter = Some((candidate, desc.AdapterLuid, score));
                    }
                }
                idx += 1;
            }

            let (adapter, primary_luid) = match best_adapter {
                Some((a, luid, _)) => (a, luid),
                None => {
                    // SAFETY: no adapter produced a description; retry adapter 0 and surface the
                    // error if even that fails (no usable graphics adapter).
                    let a = unsafe {
                        factory.EnumAdapters1(0).map_err(|e| {
                            CaptureError::InitFailed(format!("EnumAdapters1(0): {e}"))
                        })?
                    };
                    // SAFETY: `GetDesc1` fills an owned descriptor; a failure falls back to a
                    // zeroed LUID which simply makes no output match the primary adapter.
                    let luid = unsafe { a.GetDesc1() }
                        .map(|d| d.AdapterLuid)
                        .unwrap_or_default();
                    (a, luid)
                }
            };

            let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            // SAFETY: creates a device on the selected adapter with BGRA support; the out
            // options receive owned interfaces checked for null immediately below.
            unsafe {
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .map_err(|e| CaptureError::InitFailed(format!("D3D11CreateDevice: {e}")))?;
            }

            let device =
                device.ok_or_else(|| CaptureError::InitFailed("null ID3D11Device".into()))?;
            let context = context
                .ok_or_else(|| CaptureError::InitFailed("null ID3D11DeviceContext".into()))?;
            let mt_protected = enable_d3d11_multithread_protection(&device);
            debug!(
                multithread_protected = mt_protected,
                "configured D3D11 multithread protection for concurrent NVENC sessions"
            );

            let mut backend = Self {
                device,
                context,
                primary_luid,
                outputs: BTreeMap::new(),
                display_rects: RefCell::new(Vec::new()),
                display_identities: RefCell::new(BTreeMap::new()),
                physical_display_ids: RefCell::new(super::StablePhysicalIdTable::default()),
                idd_os_identities: Vec::new(),
                bind_failures: BTreeMap::new(),
                wgc_config: None,
                cursor: CursorState::new(),
                pending_cursors: BTreeMap::new(),
                next_physical_observation_id: 0,
                pending_physical_observation: None,
                last_physical_degradation_warning: None,
                last_lightweight_sig: None,
                last_observed_snapshot: None,
            };

            if let Err(err) = backend.bind_dxgi_output(initial_display_id) {
                warn!("initial DXGI output bind deferred: {err}");
            }
            Ok(backend)
        }

        /// Returns the primary D3D11 device used for capture and VRAM frame textures.
        pub fn d3d11_device(&self) -> &ID3D11Device {
            &self.device
        }

        /// Returns the immediate context paired with [`Self::d3d11_device`].
        pub fn d3d11_context(&self) -> &ID3D11DeviceContext {
            &self.context
        }

        /// Copies a GPU VRAM `CapturedFrame` texture into a CPU BGRA8 buffer (`width * height * 4`)
        /// via a temporary D3D11 staging texture (used by automated Win32 Privacy Curtain verification).
        /// Copies a GPU VRAM `CapturedFrame` texture into a CPU BGRA8 buffer (`width * height * 4`
        /// bytes) via a temporary D3D11 staging texture (used by automated Win32 Privacy Curtain
        /// verification).
        ///
        /// CPU frames are cloned directly. The returned buffer strips the staging row pitch so
        /// rows are tightly packed. Blocks on the immediate context `Map` until the copy completes.
        pub fn readback_captured_frame_bgra(
            &self,
            frame: &CapturedFrame,
        ) -> Result<Vec<u8>, CaptureError> {
            match &frame.pixels {
                CapturedPixelSource::CpuBgra(buf) => Ok(buf.clone()),
                CapturedPixelSource::GpuD3d11Texture {
                    raw_texture_ptr, ..
                } => {
                    if *raw_texture_ptr == 0 {
                        return Err(CaptureError::Platform("null GPU texture pointer".into()));
                    }
                    // SAFETY: `raw_texture_ptr` is an `ID3D11Texture2D*` borrowed from the frame's
                    // persistent texture. `from_raw` adopts the reference without AddRef; cloning
                    // it
                    // AddRefs, and forgetting the borrowed copy drops only the wrapper, leaving the
                    // frame's ownership untouched.
                    let src_tex = unsafe {
                        let borrowed = ID3D11Texture2D::from_raw(*raw_texture_ptr as *mut c_void);
                        let owned = borrowed.clone();
                        std::mem::forget(borrowed);
                        owned
                    };
                    let sdesc = D3D11_TEXTURE2D_DESC {
                        Width: frame.width,
                        Height: frame.height,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_STAGING,
                        BindFlags: 0,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        MiscFlags: 0,
                    };
                    let mut staging = None;
                    // SAFETY: `sdesc` describes a valid staging texture and `staging` receives the
                    // owned COM texture.
                    unsafe {
                        self.device
                            .CreateTexture2D(&sdesc, None, Some(&mut staging))
                    }
                    .map_err(|e| CaptureError::Platform(format!("CreateTexture2D staging: {e}")))?;
                    let staging = staging.ok_or_else(|| {
                        CaptureError::Platform("null readback staging texture".into())
                    })?;
                    // SAFETY: both textures are live on the same device and have equal size/format.
                    unsafe {
                        self.context.CopyResource(&staging, &src_tex);
                    }
                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    // SAFETY: the staging texture is CPU-readable and unmapped; `Map` blocks until
                    // the GPU copy completes.
                    unsafe {
                        self.context
                            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    }
                    .map_err(|e| CaptureError::Platform(format!("Map staging: {e}")))?;

                    let row_bytes = (frame.width as usize) * 4;
                    let pitch = mapped.RowPitch as usize;
                    let base = mapped.pData as *const u8;
                    let mut bgra = Vec::with_capacity(row_bytes * (frame.height as usize));
                    for y in 0..(frame.height as usize) {
                        // SAFETY: `base` points to a `height * pitch` byte mapped staging image
                        // with `RowPitch >= width * 4`, so each row slice stays inside the mapping.
                        let row =
                            unsafe { std::slice::from_raw_parts(base.add(y * pitch), row_bytes) };
                        bgra.extend_from_slice(row);
                    }
                    // SAFETY: matches the successful `Map` above on the same staging texture.
                    unsafe {
                        self.context.Unmap(&staging, 0);
                    }
                    Ok(bgra)
                }
            }
        }
    }

    /// Queries real physical pixel resolution, refresh rate (`Hz`) and effective per-monitor DPI
    /// scale (`100`–`500`%) for a Win32 display device (e.g. `\\.\DISPLAY1`).
    ///
    /// Uses `EnumDisplaySettingsExW` current settings, falling back to `fallback_rect` when that
    /// fails (and returning `None` if both are unavailable). Refresh rate defaults to 60 Hz when
    /// the device reports a non-positive value and is capped at 1000 Hz. DPI comes from
    /// `GetDpiForMonitor` on `monitor_hint` or the monitor nearest `fallback_rect`, rounded to the
    /// nearest percent and clamped to 100–500; it is 100 when the query fails.
    pub fn query_win32_display_mode_and_dpi(
        device_name: &str,
        fallback_rect: Option<RECT>,
        monitor_hint: Option<HMONITOR>,
    ) -> Option<(u32, u32, u16, u16)> {
        let wide_name: Vec<u16> = device_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: `wide_name` is NUL-terminated for the call and `dm` has `dmSize` initialized.
        let ok = unsafe {
            EnumDisplaySettingsExW(
                PCWSTR(wide_name.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut dm,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
            .as_bool()
        };
        if !ok && fallback_rect.is_none() {
            return None;
        }

        let (pos_x, pos_y) = if ok {
            // SAFETY: the `DEVMODEW` union member was populated by the successful settings query
            // and `dmPosition` is the active arm for display settings.
            unsafe {
                let p = dm.Anonymous1.Anonymous2.dmPosition;
                (p.x, p.y)
            }
        } else if let Some(r) = fallback_rect {
            (r.left, r.top)
        } else {
            (0, 0)
        };

        let width = if ok && dm.dmPelsWidth > 0 {
            dm.dmPelsWidth
        } else {
            let r = fallback_rect?;
            (r.right - r.left).max(1) as u32
        };

        let height = if ok && dm.dmPelsHeight > 0 {
            dm.dmPelsHeight
        } else {
            let r = fallback_rect?;
            (r.bottom - r.top).max(1) as u32
        };

        let refresh_hz = if ok && dm.dmDisplayFrequency > 1 {
            dm.dmDisplayFrequency.min(1000) as u16
        } else {
            60
        };

        let probe_rect = fallback_rect.unwrap_or(RECT {
            left: pos_x,
            top: pos_y,
            right: pos_x + width as i32,
            bottom: pos_y + height as i32,
        });
        let hmon = match monitor_hint {
            Some(m) if !m.is_invalid() => m,
            // SAFETY: `probe_rect` is a live local `RECT`; the call returns a monitor handle.
            _ => unsafe { MonitorFromRect(&probe_rect, MONITOR_DEFAULTTONEAREST) },
        };

        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        // SAFETY: `hmon` was validated non-null above and both DPI out-pointers are stack locals.
        let dpi_scale_percent = if !hmon.is_invalid()
            && unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.is_ok()
            && dpi_x > 0
        {
            // Effective DPI is pixels per inch with 96 = 100%; +48 rounds to nearest percent.
            ((dpi_x * 100 + 48) / 96).clamp(100, 500) as u16
        } else {
            100
        };

        Some((width, height, refresh_hz, dpi_scale_percent))
    }

    impl CursorState {
        /// Low-rate cursor keepalive (4 Hz) so a client that joined late or lost a UDP cursor
        /// packet re-synchronizes position and shape without waiting for the mouse to move.
        const KEEPALIVE_INTERVAL_US: u64 = 250_000;

        /// Returns `true` when at least [`Self::KEEPALIVE_INTERVAL_US`] has elapsed since the
        /// last emitted cursor update.
        fn keepalive_due(&self) -> bool {
            now_us().saturating_sub(self.last_sent_us) >= Self::KEEPALIVE_INTERVAL_US
        }

        /// Records that an update is being emitted and builds it through the shape cache.
        ///
        /// `x` and `y` are relative to the top-left corner of `surface_id`.
        /// Marks `ever_sent`, and `shape_ever_sent` when `shape` is `Some`, then refreshes
        /// `last_sent_us` so the keepalive timer restarts. A `Some` shape that was already sent
        /// is omitted from the returned update by the cache.
        fn finish(
            &mut self,
            surface_id: u64,
            x: i32,
            y: i32,
            visible: bool,
            shape: Option<CursorShapePayload>,
        ) -> CursorFastUpdate {
            if shape.is_some() {
                self.shape_ever_sent = true;
            }
            self.ever_sent = true;
            self.last_sent_us = now_us();
            self.cache.build_update(surface_id, x, y, visible, shape)
        }

        /// Converts an absolute Win32 cursor position (from `GetCursorPos`) to coordinates
        /// relative to the real display under the pointer and builds the fast-path update.
        fn finish_win32_cursor(
            &mut self,
            display_rects: &[(u32, RECT)],
            fallback_surface: u64,
            abs_x: i32,
            abs_y: i32,
            visible: bool,
            shape: Option<CursorShapePayload>,
        ) -> Option<CursorFastUpdate> {
            let (surface, x, y) =
                win32_cursor_on_display(display_rects, fallback_surface, abs_x, abs_y)?;
            Some(self.finish(surface, x, y, visible, shape))
        }

        /// Reads the current pointer shape from an acquired DXGI frame. Must run between
        /// `AcquireNextFrame` and `ReleaseFrame`; `hint_size` is `PointerShapeBufferSize`.
        fn read_dxgi_pointer_shape(
            dupl: &IDXGIOutputDuplication,
            hint_size: u32,
            buf: &mut Vec<u8>,
        ) -> Option<CursorShapePayload> {
            // The first shape read of a session has no DXGI size hint, so start with a
            // 256x256x4 buffer and grow once if DXGI reports DXGI_ERROR_MORE_DATA.
            let mut capacity = (hint_size as usize).max(256 * 256 * 4);
            for _ in 0..2 {
                buf.resize(capacity, 0);
                let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
                let mut required = 0u32;
                // SAFETY: `buf` is resized to `capacity` bytes and `shape_info`/`required` are
                // live locals; at most one retry occurs after growing the buffer.
                let res = unsafe {
                    dupl.GetFramePointerShape(
                        buf.len() as u32,
                        buf.as_mut_ptr() as *mut c_void,
                        &mut required,
                        &mut shape_info,
                    )
                };
                match res {
                    Ok(()) => {
                        let format = match shape_info.Type {
                            t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 => {
                                CursorPixelFormat::MonochromeAndXor
                            }
                            t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 => {
                                CursorPixelFormat::MaskedColor
                            }
                            t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32 => {
                                CursorPixelFormat::Rgba8
                            }
                            _ => CursorPixelFormat::Rgba8,
                        };
                        let width = shape_info.Width as u16;
                        let height = shape_info.Height as u16;
                        // DXGI 1bpp pointers store AND and XOR rows stacked, so height covers
                        // both halves and each row is padded to 32-bit words; color pointers are
                        // width * height 32bpp pixels.
                        let expected = match format {
                            CursorPixelFormat::MonochromeAndXor => {
                                ((width as usize + 31) / 32) * 4 * (height as usize) * 2
                            }
                            _ => (width as usize) * (height as usize) * 4,
                        };
                        let len = if required > 0 {
                            required as usize
                        } else {
                            expected
                        }
                        .min(buf.len());
                        let raw = &buf[..len];
                        let pixels = match format {
                            // DXGI delivers 32bpp pointers as BGRA; the wire format is RGBA8.
                            CursorPixelFormat::Rgba8 | CursorPixelFormat::MaskedColor => {
                                let mut rgba = raw.to_vec();
                                for px in rgba.chunks_exact_mut(4) {
                                    px.swap(0, 2);
                                }
                                rgba
                            }
                            CursorPixelFormat::MonochromeAndXor => raw.to_vec(),
                        };
                        return Some(CursorShapePayload {
                            format,
                            width,
                            height,
                            hotspot_x: shape_info.HotSpot.x.max(0) as u16,
                            hotspot_y: shape_info.HotSpot.y.max(0) as u16,
                            pixels,
                        });
                    }
                    Err(err) if err.code() == DXGI_ERROR_MORE_DATA => {
                        // DXGI reported the required size in `required`; grow at least 2x and
                        // retry once.
                        capacity = (required as usize).max(capacity * 2);
                    }
                    Err(err) => {
                        debug!("GetFramePointerShape failed: {err}");
                        return None;
                    }
                }
            }
            None
        }

        /// Reads the live cursor from Win32 for the cases where DXGI has no acquired frame to read
        /// metadata from (static desktop at session start, or a keepalive tick).
        fn read_win32_cursor(
            with_shape: bool,
        ) -> Option<(i32, i32, bool, Option<CursorShapePayload>)> {
            let mut pos = POINT::default();
            // SAFETY: `pos` is a live local receiving the screen-space cursor position.
            if unsafe { GetCursorPos(&mut pos) }.is_err() {
                return None;
            }
            let mut info = CURSORINFO {
                cbSize: std::mem::size_of::<CURSORINFO>() as u32,
                flags: CURSORINFO_FLAGS(0),
                hCursor: HCURSOR(std::ptr::null_mut()),
                ptScreenPos: POINT::default(),
            };
            // SAFETY: `info.cbSize` is set as the API requires; `CURSOR_SHOWING` is bit 0 of flags.
            let visible = unsafe { GetCursorInfo(&mut info) }.is_ok()
                && (info.flags.0 & CURSOR_SHOWING.0) != 0;
            let shape = if with_shape && !info.hCursor.is_invalid() {
                read_cursor_icon_shape(info.hCursor)
            } else {
                None
            };
            Some((pos.x, pos.y, visible, shape))
        }

        /// Builds the cursor fast-path update for one acquired DXGI frame.
        ///
        /// Prefers DXGI frame metadata when `LastMouseUpdateTime` is nonzero, falling back to a
        /// Win32 cursor read only for the first shape of the session. On desktop targets it also
        /// emits an initial or 4 Hz keepalive update from Win32 when the frame metadata reports no
        /// mouse update. Returns `None` when nothing needs to be sent.
        fn extract(
            &mut self,
            dupl: &IDXGIOutputDuplication,
            frame_info: &DXGI_OUTDUPL_FRAME_INFO,
            surface_id: u64,
            is_desktop: bool,
            buf: &mut Vec<u8>,
            display_rects: &[(u32, RECT)],
        ) -> Option<CursorFastUpdate> {
            if frame_info.LastMouseUpdateTime != 0 {
                let want_shape = frame_info.PointerShapeBufferSize > 0 || !self.shape_ever_sent;
                let mut shape = if want_shape {
                    Self::read_dxgi_pointer_shape(dupl, frame_info.PointerShapeBufferSize, buf)
                } else {
                    None
                };
                if shape.is_none() && !self.shape_ever_sent {
                    shape = Self::read_win32_cursor(true).and_then(|snap| snap.3);
                }
                // DXGI pointer positions are already relative to this output's top-left corner.
                return Some(self.finish(
                    surface_id,
                    frame_info.PointerPosition.Position.x,
                    frame_info.PointerPosition.Position.y,
                    frame_info.PointerPosition.Visible.as_bool(),
                    shape,
                ));
            }

            if is_desktop && (!self.ever_sent || self.keepalive_due()) {
                let (abs_x, abs_y, visible, shape) =
                    Self::read_win32_cursor(!self.shape_ever_sent)?;
                // GetCursorPos returns virtual-desktop coordinates; translate them to the real
                // display under the pointer so the wire update is surface-relative.
                return self.finish_win32_cursor(
                    display_rects,
                    surface_id,
                    abs_x,
                    abs_y,
                    visible,
                    shape,
                );
            }
            None
        }
    }

    impl DxgiWgcCaptureBackend {
        /// Configures Win11 borderless WGC capture parameters for a single Seamless RemoteApp window.
        ///
        /// Only records `cfg` and logs whether `GraphicsCaptureSession` is supported; no capture
        /// session is created yet, and the call always returns `Ok(())`.
        pub fn configure_wgc_window(
            &mut self,
            cfg: WgcWindowCaptureConfig,
        ) -> Result<(), CaptureError> {
            let wgc_supported = GraphicsCaptureSession::IsSupported().unwrap_or(false);
            info!(
                hwnd = cfg.hwnd,
                borderless = cfg.disable_win11_yellow_border,
                wgc_supported,
                "configured WGC seamless window capture target"
            );
            self.wgc_config = Some(cfg);
            Ok(())
        }

        /// Enumerates adapters, outputs and identities into a snapshot without mutating `self`.
        ///
        /// Factory creation and a global QDC failure while IDD hints need resolving fail the
        /// whole enumeration. Every per-output identity error, including duplicate logical
        /// display ids, is recorded against that output and skipped so the remaining healthy
        /// outputs still return a real snapshot; if DXGI enumerated outputs but none yielded a
        /// reliable identity, the enumeration fails instead of returning an empty topology.
        /// Displays get is_virtual_idd when the identity is an IDD or the adapter description
        /// identifies an indirect/virtual adapter. Every output, including physical outputs, must
        /// resolve a unique active QDC path and present monitor ContainerId; missing QDC or
        /// ContainerId data skips that output (never falls back to an ordinal identity).
        fn collect_display_topology_snapshot(
            &self,
        ) -> Result<DisplayTopologySnapshot, CaptureError> {
            // SAFETY: returns an owned COM factory on success; no pointers are passed in.
            let factory: IDXGIFactory1 = unsafe {
                CreateDXGIFactory1()
                    .map_err(|e| CaptureError::Platform(format!("CreateDXGIFactory1: {e}")))?
            };
            // Every output must pass QDC and ContainerId identity proof in
            // resolve_output_identity; an unresolved physical output is skipped, never bound by
            // ordinal alone.
            let qdc_paths = query_display_config_paths();
            let mut direct_paths = build_direct_idd_paths(&qdc_paths, &self.idd_os_identities)
                .map_err(CaptureError::Platform)?;

            let mut builder = DisplayTopologySnapshotBuilder::new();
            let mut dxgi_ordinal = 0_u32;
            let mut adapter_idx = 0_u32;
            // SAFETY: stops cleanly with Err after the last adapter; returned adapters are
            // owned COM references dropped at the end of each iteration.
            while let Ok(adapter) = unsafe { factory.EnumAdapters1(adapter_idx) } {
                // SAFETY: GetDesc1 fills an owned descriptor value.
                let adapter_desc = unsafe { adapter.GetDesc1() }.ok();
                let adapter_luid = adapter_desc
                    .as_ref()
                    .map(|desc| desc.AdapterLuid)
                    .unwrap_or_default();
                let gpu_name = adapter_desc
                    .as_ref()
                    .map(|desc| wide_z(&desc.Description))
                    .unwrap_or_else(|| "Unknown GPU".into());

                let mut output_idx = 0_u32;
                // SAFETY: stops with Err at the adapter's output count; each output is owned.
                while let Ok(output) = unsafe { adapter.EnumOutputs(output_idx) } {
                    let ordinal = dxgi_ordinal;
                    dxgi_ordinal += 1;
                    output_idx += 1;
                    // SAFETY: GetDesc fills an owned DXGI_OUTPUT_DESC value.
                    let desc = match unsafe { output.GetDesc() } {
                        Ok(desc) => desc,
                        Err(err) => {
                            builder.record_failure(
                                &format!("adapter {adapter_idx} output {output_idx}"),
                                format!("IDXGIOutput::GetDesc failed: {err}"),
                            );
                            continue;
                        }
                    };
                    let device_name = wide_z(&desc.DeviceName);
                    let mut identity = match resolve_output_identity(
                        ordinal,
                        adapter_luid,
                        &device_name,
                        &gpu_name,
                        &qdc_paths,
                        &mut direct_paths,
                    ) {
                        Ok(identity) => identity,
                        Err(err) => {
                            builder.record_failure(&device_name, err);
                            continue;
                        }
                    };
                    if !identity.is_prismadesk_idd
                        && let (Some(monitor_device_path), Some(container_id)) =
                            (identity.monitor_device_path.as_ref(), identity.container_id)
                    {
                        identity.display_id = self.physical_display_ids.borrow_mut().resolve_id(
                            super::PhysicalStableKey {
                                adapter_luid_high: adapter_luid.HighPart,
                                adapter_luid_low: adapter_luid.LowPart,
                                monitor_device_path: monitor_device_path.clone(),
                                container_id,
                            },
                            ordinal,
                        );
                    }
                    let display_id = identity.display_id;
                    let rect = desc.DesktopCoordinates;
                    let fallback_w = (rect.right - rect.left).max(1) as u32;
                    let fallback_h = (rect.bottom - rect.top).max(1) as u32;
                    let (width, height, refresh_hz, dpi_scale_percent) =
                        query_win32_display_mode_and_dpi(
                            &device_name,
                            Some(rect),
                            Some(desc.Monitor),
                        )
                        .unwrap_or((fallback_w, fallback_h, 60, 100));
                    let is_virtual_idd =
                        identity.is_prismadesk_idd || is_indirect_adapter_description(&gpu_name);
                    builder.record_resolved(
                        identity,
                        DisplayDescriptor {
                            display_id,
                            name: device_name,
                            gpu_adapter_name: gpu_name.clone(),
                            is_primary: rect.left == 0 && rect.top == 0,
                            is_virtual_idd,
                            is_seamless_sandbox: false,
                            desktop_x: rect.left,
                            desktop_y: rect.top,
                            width,
                            height,
                            refresh_hz,
                            dpi_scale_percent,
                            hdr_enabled: false,
                        },
                        rect,
                    );
                }
                adapter_idx += 1;
            }
            builder.finish()
        }

        /// Stores the snapshot's identity and rectangle tables and returns its public topology.
        fn install_display_topology_snapshot(
            &self,
            snapshot: DisplayTopologySnapshot,
        ) -> DisplayTopology {
            *self.display_rects.borrow_mut() = snapshot.rects;
            *self.display_identities.borrow_mut() = snapshot.identities;
            snapshot.topology
        }

        /// Computes a fast FNV-1a signature over active monitors via `EnumDisplayMonitors`,
        /// `GetMonitorInfoW`, and `EnumDisplaySettingsExW` without touching DXGI/QDC/SetupAPI.
        fn query_lightweight_monitor_signature() -> Option<u64> {
            use windows::Win32::Foundation::{LPARAM, RECT};
            use windows::core::BOOL;

            struct HashState {
                hash: u64,
                count: usize,
            }
            impl HashState {
                fn mix(&mut self, bytes: &[u8]) {
                    for &b in bytes {
                        self.hash ^= u64::from(b);
                        self.hash = self.hash.wrapping_mul(0x0000_0100_0000_01b3);
                    }
                }
            }
            unsafe extern "system" fn proc_mon(
                hmon: HMONITOR,
                _hdc: HDC,
                _rect: *mut RECT,
                lparam: LPARAM,
            ) -> BOOL {
                // SAFETY: `lparam` points to the stack-local `HashState` alive during enumeration.
                let state = unsafe { &mut *(lparam.0 as *mut HashState) };
                let mut info = MONITORINFOEXW {
                    monitorInfo: MONITORINFO {
                        cbSize: std::mem::size_of::<MONITORINFOEXW>() as u32,
                        ..Default::default()
                    },
                    szDevice: [0u16; 32],
                };
                // SAFETY: `info.monitorInfo.cbSize` is initialized to the full struct size.
                if !unsafe { GetMonitorInfoW(hmon, &mut info.monitorInfo) }.as_bool() {
                    return BOOL::from(true);
                }
                state.count += 1;
                let dev_len = info
                    .szDevice
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(info.szDevice.len());
                for &u in &info.szDevice[..dev_len] {
                    state.mix(&u.to_le_bytes());
                }
                let r = info.monitorInfo.rcMonitor;
                state.mix(&r.left.to_le_bytes());
                state.mix(&r.top.to_le_bytes());
                state.mix(&r.right.to_le_bytes());
                state.mix(&r.bottom.to_le_bytes());
                state.mix(&info.monitorInfo.dwFlags.to_le_bytes());
                let mut dm = DEVMODEW {
                    dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                    ..Default::default()
                };
                // SAFETY: `info.szDevice` is NUL-terminated and `dm.dmSize` is initialized.
                if unsafe {
                    EnumDisplaySettingsExW(
                        PCWSTR(info.szDevice.as_ptr()),
                        ENUM_CURRENT_SETTINGS,
                        &mut dm,
                        ENUM_DISPLAY_SETTINGS_FLAGS(0),
                    )
                }
                .as_bool()
                {
                    state.mix(&dm.dmPelsWidth.to_le_bytes());
                    state.mix(&dm.dmPelsHeight.to_le_bytes());
                    state.mix(&dm.dmDisplayFrequency.to_le_bytes());
                    // SAFETY: union field `dmDisplayOrientation` is plain POD data.
                    let orient = unsafe { dm.Anonymous1.Anonymous2.dmDisplayOrientation.0 };
                    state.mix(&orient.to_le_bytes());
                }
                BOOL::from(true)
            }

            let mut state = HashState {
                hash: 0xcbf2_9ce4_8422_2325,
                count: 0,
            };
            // SAFETY: Synchronous callback over stack-local `state`.
            let ok = unsafe {
                EnumDisplayMonitors(
                    None,
                    None,
                    Some(proc_mon),
                    LPARAM(&mut state as *mut HashState as isize),
                )
            }
            .as_bool();
            if ok && state.count > 0 {
                state.mix(&(state.count as u64).to_le_bytes());
                Some(state.hash)
            } else {
                None
            }
        }

        /// Emits a visible but rate-limited diagnostic for repeated incomplete observations.
        fn note_partial_physical_observation(&mut self) {
            let now = std::time::Instant::now();
            if self.last_physical_degradation_warning.is_none_or(|last| {
                now.saturating_duration_since(last) >= std::time::Duration::from_secs(5)
            }) {
                self.last_physical_degradation_warning = Some(now);
                warn!(
                    "physical DXGI topology remains incomplete; keeping committed capture bindings"
                );
            } else {
                debug!("physical DXGI topology observation is still incomplete");
            }
        }

        /// Collects one physical observation without pruning or rebinding any live output.
        pub fn observe_physical_display_topology(
            &mut self,
        ) -> Result<PhysicalTopologyObservation, CaptureError> {
            const FULL_REFRESH_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(10);
            if let (Some((cached_sig, cached_at)), Some((cached_topo, cached_ids))) = (
                self.last_lightweight_sig,
                self.last_observed_snapshot.as_ref(),
            ) && self.pending_physical_observation.is_some()
                && cached_at.elapsed() < FULL_REFRESH_MAX_AGE
                && Self::query_lightweight_monitor_signature() == Some(cached_sig)
            {
                self.next_physical_observation_id =
                    self.next_physical_observation_id.wrapping_add(1);
                if let Some((candidate, _)) = self.pending_physical_observation.as_mut() {
                    *candidate = self.next_physical_observation_id;
                }
                return Ok(PhysicalTopologyObservation {
                    topology: cached_topo.clone(),
                    complete: true,
                    observation_id: self.next_physical_observation_id,
                    identities: cached_ids.clone(),
                    changed_display_ids: BTreeSet::new(),
                });
            }

            let sig_before = Self::query_lightweight_monitor_signature();
            let snapshot = self.collect_display_topology_snapshot()?;
            self.next_physical_observation_id = self.next_physical_observation_id.wrapping_add(1);
            let observation_id = self.next_physical_observation_id;
            let identities: BTreeMap<u32, PhysicalOutputIdentity> = snapshot
                .identities
                .iter()
                .map(|(display_id, identity)| {
                    (
                        *display_id,
                        PhysicalOutputIdentity {
                            adapter_luid_high: identity.adapter_luid.HighPart,
                            adapter_luid_low: identity.adapter_luid.LowPart,
                            device_name: identity.device_name.clone(),
                            monitor_device_path: identity.monitor_device_path.clone(),
                            container_id: identity.container_id,
                        },
                    )
                })
                .collect();
            let committed = self.display_identities.borrow();
            let changed_display_ids: BTreeSet<u32> = committed
                .iter()
                .filter(|(display_id, old)| snapshot.identities.get(*display_id) != Some(*old))
                .map(|(display_id, _)| *display_id)
                .collect();
            drop(committed);
            let complete = snapshot.complete;
            let topology = snapshot.topology.clone();
            if complete {
                if let Some(sig) = sig_before
                    && changed_display_ids.is_empty()
                {
                    self.last_lightweight_sig = Some((sig, std::time::Instant::now()));
                    self.last_observed_snapshot = Some((topology.clone(), identities.clone()));
                } else {
                    self.last_lightweight_sig = None;
                    self.last_observed_snapshot = None;
                }
                self.pending_physical_observation = Some((observation_id, snapshot));
            } else {
                self.last_lightweight_sig = None;
                self.last_observed_snapshot = None;
                self.pending_physical_observation = None;
                self.note_partial_physical_observation();
            }
            Ok(PhysicalTopologyObservation {
                topology,
                complete,
                observation_id,
                identities,
                changed_display_ids,
            })
        }

        /// Atomically installs the exact confirmed observation and releases only stale bindings.
        pub fn commit_physical_display_observation(
            &mut self,
            observation_id: u64,
        ) -> Result<(), CaptureError> {
            if self
                .pending_physical_observation
                .as_ref()
                .map(|(candidate, _)| *candidate)
                != Some(observation_id)
            {
                return Err(CaptureError::Platform(format!(
                    "physical observation {observation_id} is no longer current"
                )));
            }
            let (_, snapshot) = self
                .pending_physical_observation
                .take()
                .expect("candidate presence checked above");
            retain_current_display_bindings(
                &mut self.outputs,
                |output| &output.identity,
                &mut self.pending_cursors,
                &snapshot.identities,
            );
            self.install_display_topology_snapshot(snapshot);
            Ok(())
        }

        /// Re-enumerates QDC, monitor ContainerIds and DXGI outputs, dropping duplications whose
        /// stable identity disappeared or changed. Call this after every IDD hotplug/resize.
        pub fn refresh_display_topology(&mut self) -> Result<DisplayTopology, CaptureError> {
            Ok(self.refresh_display_topology_complete()?.topology)
        }

        /// Same refresh as [`Self::refresh_display_topology`] while preserving whether every
        /// enumerated output resolved to a stable identity. An incomplete snapshot can still be
        /// returned for capture fallback, but callers must not treat it as OS removal evidence.
        fn refresh_display_topology_complete(
            &mut self,
        ) -> Result<PhysicalTopologyRefresh, CaptureError> {
            let snapshot = self.collect_display_topology_snapshot()?;
            let complete = snapshot.complete;
            retain_current_display_bindings(
                &mut self.outputs,
                |output| &output.identity,
                &mut self.pending_cursors,
                &snapshot.identities,
            );
            self.last_lightweight_sig = None;
            self.last_observed_snapshot = None;
            let topology = self.install_display_topology_snapshot(snapshot);
            Ok(PhysicalTopologyRefresh { topology, complete })
        }

        /// Refreshes physical hotplug topology without touching IDD hints or bind backoff state.
        ///
        /// An incomplete snapshot is returned without pruning bindings or installing its lookup
        /// tables, so one unresolved output cannot make a live display look removed. A complete
        /// snapshot releases output duplications and pending cursors whose stable identity
        /// disappeared or changed, then installs the new snapshot.
        pub fn refresh_physical_display_topology(
            &mut self,
        ) -> Result<PhysicalTopologyRefresh, CaptureError> {
            let snapshot = self.collect_display_topology_snapshot()?;
            if !snapshot.complete {
                self.pending_physical_observation = None;
                self.note_partial_physical_observation();
                return Ok(PhysicalTopologyRefresh {
                    topology: snapshot.topology,
                    complete: false,
                });
            }
            retain_current_display_bindings(
                &mut self.outputs,
                |output| &output.identity,
                &mut self.pending_cursors,
                &snapshot.identities,
            );
            self.last_lightweight_sig = None;
            self.last_observed_snapshot = None;
            let topology = self.install_display_topology_snapshot(snapshot);
            Ok(PhysicalTopologyRefresh {
                topology,
                complete: true,
            })
        }

        /// Replaces the full set of current IDD arrival identities, then refreshes the topology.
        /// Omit removed monitors. Entries are matched by target LUID+target id in current QDC data
        /// and verified by ContainerId; target ids are never treated as DXGI ordinals.
        pub fn refresh_display_topology_with_idd_identities(
            &mut self,
            identities: &[IddOsIdentity],
        ) -> Result<DisplayTopology, CaptureError> {
            Ok(self
                .refresh_display_topology_with_idd_identities_complete(identities)?
                .topology)
        }

        /// Same IDD-hinted refresh as [`Self::refresh_display_topology_with_idd_identities`]
        /// while preserving whether every enumerated output resolved to a stable identity.
        pub fn refresh_display_topology_with_idd_identities_complete(
            &mut self,
            identities: &[IddOsIdentity],
        ) -> Result<PhysicalTopologyRefresh, CaptureError> {
            self.idd_os_identities = identities.to_vec();
            self.bind_failures.clear();
            self.last_lightweight_sig = None;
            self.last_observed_snapshot = None;
            self.refresh_display_topology_complete()
        }

        /// Creates an `IDXGIOutputDuplication` for `display_id` and stores it in `outputs`.
        ///
        /// Re-enumerates the topology first so a stale identity is never bound, then finds the
        /// DXGI output matching the stored adapter LUID and device name. Outputs on other adapters
        /// than `primary_luid` get their own D3D11 device/context wrapped in a `ForeignAdapter`
        /// because DXGI requires the duplication device to belong to the output's adapter.
        /// Returns an error if the identity is missing or disappears during enumeration.
        fn bind_dxgi_output(&mut self, display_id: u32) -> Result<(), CaptureError> {
            // Always re-resolve before a bind. In particular, display 100 is an IDD logical id,
            // not the 100th DXGI output, and a previous target id may have departed.
            self.refresh_display_topology()?;
            let identity = self
                .display_identities
                .borrow()
                .get(&display_id)
                .cloned()
                .ok_or(CaptureError::TargetNotFound(
                    CaptureTarget::DesktopDisplay { display_id },
                ))?;
            self.bind_dxgi_output_with_identity(display_id, identity)
        }

        /// Binds one DXGI output against an already-resolved immutable identity.
        ///
        /// This never re-enumerates and never prunes other bound targets. An output already bound
        /// to the same identity is reused; an output bound to a different identity is replaced
        /// individually. Batch binding calls this for each target against one frozen snapshot so
        /// confirming a later target can never remove an earlier target's binding.
        fn bind_dxgi_output_with_identity(
            &mut self,
            display_id: u32,
            identity: DxgiOutputIdentity,
        ) -> Result<(), CaptureError> {
            if let Some(existing) = self.outputs.get(&display_id) {
                if existing.identity == identity {
                    return Ok(());
                }
                self.outputs.remove(&display_id);
                self.pending_cursors.remove(&display_id);
            }
            sync_thread_to_input_desktop();
            // SAFETY: returns an owned COM factory on success; no pointers are passed in.
            let factory: IDXGIFactory1 = unsafe {
                CreateDXGIFactory1()
                    .map_err(|e| CaptureError::Platform(format!("CreateDXGIFactory1: {e}")))?
            };

            let mut adapter_idx = 0_u32;
            // SAFETY: enumeration stops at the adapter count; returned interfaces are owned.
            while let Ok(adapter) = unsafe { factory.EnumAdapters1(adapter_idx) } {
                // SAFETY: `GetDesc1` fills an owned descriptor value.
                let adapter_luid = unsafe { adapter.GetDesc1() }
                    .map(|desc| desc.AdapterLuid)
                    .unwrap_or_default();
                let same_adapter = same_luid(&adapter_luid, &self.primary_luid);
                let mut output_idx = 0_u32;
                // SAFETY: enumeration stops at the adapter's output count; outputs are owned.
                while let Ok(output) = unsafe { adapter.EnumOutputs(output_idx) } {
                    output_idx += 1;
                    // SAFETY: `GetDesc` fills an owned `DXGI_OUTPUT_DESC` value.
                    let Ok(desc) = (unsafe { output.GetDesc() }) else {
                        continue;
                    };
                    let current_name = wide_z(&desc.DeviceName);
                    if !same_luid(&adapter_luid, &identity.adapter_luid)
                        || !current_name.eq_ignore_ascii_case(&identity.device_name)
                    {
                        continue;
                    }

                    let output1: IDXGIOutput1 = output
                        .cast()
                        .map_err(|e| CaptureError::Platform(format!("cast IDXGIOutput1: {e}")))?;
                    let (dupl, foreign_adapter) = if same_adapter {
                        // SAFETY: `self.device` is a live D3D11 device on this output's adapter.
                        let duplication = unsafe { output1.DuplicateOutput(&self.device) }
                            .map_err(|e| {
                                duplicate_output_error(
                                    &format!("display {display_id}, {}", identity.device_name),
                                    &e,
                                    is_remote_desktop_session(),
                                )
                            })?;
                        (duplication, None)
                    } else {
                        let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
                        let mut foreign_device: Option<ID3D11Device> = None;
                        let mut foreign_context: Option<ID3D11DeviceContext> = None;
                        // SAFETY: creates a device on the foreign output's adapter; out
                        // interfaces are owned and checked for null below.
                        unsafe {
                            D3D11CreateDevice(
                                &adapter,
                                D3D_DRIVER_TYPE_UNKNOWN,
                                HMODULE::default(),
                                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                                Some(&feature_levels),
                                D3D11_SDK_VERSION,
                                Some(&mut foreign_device),
                                None,
                                Some(&mut foreign_context),
                            )
                            .map_err(|e| {
                                CaptureError::Platform(format!(
                                    "D3D11CreateDevice(foreign display {display_id}): {e}"
                                ))
                            })?;
                        }
                        let foreign_device = foreign_device.ok_or_else(|| {
                            CaptureError::Platform("null foreign ID3D11Device".into())
                        })?;
                        let foreign_context = foreign_context.ok_or_else(|| {
                            CaptureError::Platform("null foreign ID3D11DeviceContext".into())
                        })?;
                        // SAFETY: `foreign_device` was created on the output's adapter, as
                        // `DuplicateOutput` requires.
                        let duplication = unsafe { output1.DuplicateOutput(&foreign_device) }
                            .map_err(|e| {
                                duplicate_output_error(
                                    &format!("foreign display {display_id}"),
                                    &e,
                                    is_remote_desktop_session(),
                                )
                            })?;
                        (
                            duplication,
                            Some(ForeignAdapter::new(foreign_device, foreign_context)),
                        )
                    };
                    debug!(
                        display_id,
                        device = %identity.device_name,
                        os_target_id = ?identity.os_target_id,
                        same_adapter,
                        "bound IDXGIOutputDuplication by stable display identity"
                    );
                    // SAFETY: `dupl` is a live duplication; `GetDesc` returns an owned descriptor.
                    let allow_region_copy = identity.is_prismadesk_idd
                        && unsafe { dupl.GetDesc() }.Rotation == DXGI_MODE_ROTATION_IDENTITY;
                    self.outputs.insert(
                        display_id,
                        OutputCapture {
                            duplication: dupl,
                            identity: identity.clone(),
                            foreign_adapter,
                            allow_region_copy,
                            idd_baseline: None,
                            persistent_tex: None,
                            persistent_size: (0, 0),
                            frame_seq: 0,
                            pointer_shape_buf: Vec::new(),
                            dirty_rect_buf: Vec::new(),
                        },
                    );
                    return Ok(());
                }
                adapter_idx += 1;
            }

            Err(CaptureError::Platform(format!(
                "display {display_id} identity {} on LUID {:08x}:{:08x} disappeared during DXGI re-enumeration",
                identity.device_name, identity.adapter_luid.HighPart, identity.adapter_luid.LowPart
            )))
        }

        /// Binds every requested display against one frozen identity snapshot.
        ///
        /// The snapshot is cloned once before any target is bound. Binding a target reuses or
        /// replaces only that target's own output entry, so a later target cannot prune an earlier
        /// target's binding. Targets absent from the snapshot are recorded as failures.
        pub fn bind_desktop_displays_batch(&mut self, display_ids: &[u32]) -> BatchDisplayBinding {
            let snapshot = self.display_identities.borrow().clone();
            let mut binding = BatchDisplayBinding::default();
            let mut seen = BTreeSet::new();
            for display_id in display_ids.iter().copied() {
                if !seen.insert(display_id) {
                    continue;
                }
                let Some(identity) = snapshot.get(&display_id).cloned() else {
                    binding.failed.insert(
                        display_id,
                        format!(
                            "display {display_id} has no validated OS identity in the current DXGI snapshot"
                        ),
                    );
                    continue;
                };
                match self.bind_dxgi_output_with_identity(display_id, identity.clone()) {
                    Ok(()) => {
                        binding
                            .bound
                            .insert(display_id, bound_identity_from_dxgi(&identity));
                    }
                    Err(err) => {
                        binding.failed.insert(display_id, err.to_string());
                    }
                }
            }
            binding
        }

        /// Verifies every target in `binding` is still bound to the same immutable identity.
        ///
        /// Call this once after the final OS read-back. `refresh_physical_display_topology` and
        /// the IDD refresh entries prune stale bindings and install the final identity snapshot;
        /// comparing both the bound output's stored identity and the current snapshot identity
        /// against the batch record makes this check authoritative for "every successful target
        /// remains simultaneously bound at commit". A public descriptor comparison cannot prove
        /// that because adapters, monitor paths, ContainerIds and target ids are private fields.
        pub fn verify_desktop_display_bindings(
            &mut self,
            binding: &BatchDisplayBinding,
        ) -> Result<(), CaptureError> {
            let current_identities = self.display_identities.borrow();
            for (display_id, expected) in &binding.bound {
                let Some(output) = self.outputs.get(display_id) else {
                    return Err(CaptureError::Platform(format!(
                        "capture binding for display {display_id} disappeared after IDD rebinding: DXGI output is no longer bound"
                    )));
                };
                let bound_identity = bound_identity_from_dxgi(&output.identity);
                if &bound_identity != expected {
                    return Err(CaptureError::Platform(format!(
                        "capture binding for display {display_id} disappeared after IDD rebinding: bound output identity changed from {expected:?} to {bound_identity:?}"
                    )));
                }
                let Some(current_identity) = current_identities.get(display_id) else {
                    return Err(CaptureError::Platform(format!(
                        "capture binding for display {display_id} disappeared after IDD rebinding: current OS identity is absent"
                    )));
                };
                let current_identity = bound_identity_from_dxgi(current_identity);
                if &current_identity != expected {
                    return Err(CaptureError::Platform(format!(
                        "capture binding for display {display_id} disappeared after IDD rebinding: current OS identity changed from {expected:?} to {current_identity:?}"
                    )));
                }
            }
            Ok(())
        }

        /// Records a failed bind for `display_id`, delaying the next retry by 100 ms.
        ///
        /// Logs a warning at most once per five seconds per display, independently of the retry
        /// backoff, so a missing monitor neither re-enumerates every tick nor floods the log.
        fn note_bind_failure(&mut self, display_id: u32, err: &CaptureError) {
            let now = std::time::Instant::now();
            let retry_at = now + std::time::Duration::from_millis(100);
            let detail = err.to_string();
            if let Some(failure) = self.bind_failures.get_mut(&display_id) {
                failure.retry_at = retry_at;
                failure.last_error = detail.clone();
                if now.duration_since(failure.last_warning).as_secs() < 5 {
                    return;
                }
            }
            warn!(display_id, "DXGI output unavailable: {err}");
            self.bind_failures.insert(
                display_id,
                OutputFailure {
                    retry_at,
                    last_warning: now,
                    last_error: detail,
                },
            );
        }
    }

    /// Maps an absolute virtual-desktop cursor position to `(surface_id, x, y)` relative to the
    /// top-left corner of the display that actually contains the pointer.
    ///
    /// Falls back to `fallback_surface` and its rectangle when the point lies outside every known
    /// display rectangle, and returns `None` when that fallback rectangle is unavailable.
    fn win32_cursor_on_display(
        rects: &[(u32, RECT)],
        fallback_surface: u64,
        abs_x: i32,
        abs_y: i32,
    ) -> Option<(u64, i32, i32)> {
        let hit = rects.iter().find(|(_, r)| {
            abs_x >= r.left && abs_x < r.right && abs_y >= r.top && abs_y < r.bottom
        });
        let (surface, origin_x, origin_y) = match hit {
            Some((id, r)) => (*id as u64, r.left, r.top),
            None => {
                let fallback_id = u32::try_from(fallback_surface).ok()?;
                let (id, r) = rects.iter().find(|(id, _)| *id == fallback_id)?;
                (*id as u64, r.left, r.top)
            }
        };
        Some((
            surface,
            abs_x.saturating_sub(origin_x),
            abs_y.saturating_sub(origin_y),
        ))
    }

    /// Maps a capture target to `(display_id, surface_id, is_desktop)` for DXGI Desktop
    /// Duplication.
    ///
    /// Seamless window targets are refused until WGC window capture is implemented; falling back
    /// to display `0` would stream the whole desktop under an application track.
    fn resolve_capture_target(target: CaptureTarget) -> Result<(u32, u64, bool), CaptureError> {
        match target {
            CaptureTarget::DesktopDisplay { display_id } => {
                Ok((display_id, display_id as u64, true))
            }
            CaptureTarget::SeamlessWindow { .. } => Err(CaptureError::Platform(
                "WGC seamless window capture is not implemented".to_string(),
            )),
        }
    }

    #[cfg(test)]
    mod f05_window_target_tests {
        use super::resolve_capture_target;
        use crate::capture_dxgi_wgc::{CaptureError, CaptureTarget};

        #[test]
        fn desktop_target_resolves_to_its_own_display() {
            assert!(matches!(
                resolve_capture_target(CaptureTarget::DesktopDisplay { display_id: 7 }),
                Ok((7, 7, true))
            ));
        }

        #[test]
        fn seamless_window_target_is_refused_instead_of_falling_back_to_display_zero() {
            let err = resolve_capture_target(CaptureTarget::SeamlessWindow {
                hwnd: 0x1234,
                borderless_win11: true,
            })
            .expect_err("window capture must fail until WGC is implemented");
            assert!(
                matches!(err, CaptureError::Platform(ref msg) if msg.contains("not implemented")),
                "unexpected error: {err}"
            );
        }
    }

    #[cfg(test)]
    mod identity_degradation_tests {
        use std::collections::{BTreeMap, BTreeSet};

        use super::{
            BatchDisplayBinding, BoundDisplayIdentity, CursorState, DirectIddPath,
            DirectIddPathResolution, DisplayTopologySnapshotBuilder, DxgiOutputIdentity,
            GdiDisplayIdentity, GdiPhysicalDisplayProof, OutputFailure, QdcMonitorPath,
            build_direct_idd_paths, correlate_gdi_display_identity,
            correlate_gdi_display_identity_with_proof, find_monitor_path_for_dxgi_output,
            output_key, resolve_output_identity_with_lookup, retain_current_display_bindings,
            win32_cursor_on_display,
        };
        use crate::capture_dxgi_wgc::{CaptureError, IddOsIdentity};
        use crate::virtual_display::VirtualDisplayController;
        use prismadesk_proto::{
            ClientMonitorSpec, DisplayDescriptor, DisplayMappingStatus, DisplayTopology,
            VirtualDisplayCommand,
        };
        use windows::Win32::Devices::Display::{
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_MIRACAST, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_OTHER,
        };
        use windows::Win32::Foundation::{LUID, RECT};

        fn luid(high: i32, low: u32) -> LUID {
            LUID {
                HighPart: high,
                LowPart: low,
            }
        }

        fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
            RECT {
                left,
                top,
                right,
                bottom,
            }
        }

        fn descriptor(display_id: u32, name: &str, is_virtual_idd: bool) -> DisplayDescriptor {
            DisplayDescriptor {
                display_id,
                name: name.to_string(),
                gpu_adapter_name: if is_virtual_idd {
                    "PrismaDesk Indirect Display Driver (IDD)".into()
                } else {
                    "Test GPU".into()
                },
                is_primary: display_id == 0,
                is_virtual_idd,
                is_seamless_sandbox: false,
                desktop_x: if display_id == 0 { 0 } else { 1920 },
                desktop_y: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                hdr_enabled: false,
            }
        }

        fn identity(
            display_id: u32,
            device_name: &str,
            is_prismadesk_idd: bool,
        ) -> DxgiOutputIdentity {
            DxgiOutputIdentity {
                display_id,
                adapter_luid: luid(0, 0),
                device_name: device_name.to_string(),
                monitor_device_path: None,
                container_id: None,
                os_target_id: None,
                is_prismadesk_idd,
            }
        }

        fn idd_hint(
            display_id: u32,
            os_target_id: u32,
            container_hex_display_id: &str,
        ) -> IddOsIdentity {
            IddOsIdentity {
                display_id,
                os_adapter_luid_high: 1,
                os_adapter_luid_low: 2,
                os_target_id,
                container_id: format!(
                    "50524953-4D41-4445-534B-000000{container_hex_display_id}0000"
                ),
            }
        }

        #[test]
        fn unresolved_output_identity_is_skipped_without_dropping_healthy_output() {
            let mut builder = DisplayTopologySnapshotBuilder::new();
            builder.record_resolved(
                identity(0, r"\\.\DISPLAY1", false),
                descriptor(0, r"\\.\DISPLAY1", false),
                rect(0, 0, 1920, 1080),
            );
            builder.record_failure(
                r"\\.\PRISMA_EXTERNAL_100",
                "IDD display 100 target id 7 now has container 0000, expected 1111; refusing stale target binding".into(),
            );
            let snapshot = builder
                .finish()
                .expect("healthy output must keep the snapshot valid");
            assert_eq!(snapshot.topology.displays.len(), 1);
            assert_eq!(snapshot.topology.displays[0].display_id, 0);
            assert_eq!(snapshot.identities.len(), 1);
            assert!(snapshot.identities.contains_key(&0));
            assert!(!snapshot.identities.contains_key(&100));
            assert_eq!(snapshot.rects.len(), 1);
            assert_eq!(snapshot.rects[0].0, 0);
            assert!(
                !snapshot.complete,
                "an unresolved output must mark the snapshot partial"
            );
        }

        #[test]
        fn all_unresolved_outputs_fail_the_whole_snapshot() {
            let mut builder = DisplayTopologySnapshotBuilder::new();
            builder.record_failure(r"\\.\DISPLAY1", "stale target id 9".into());
            let err = builder
                .finish()
                .err()
                .expect("no reliable output identity must fail the batch");
            assert!(
                matches!(
                    err,
                    CaptureError::Platform(ref message)
                        if message.contains("no DXGI output identity could be resolved")
                            && message.contains("stale target id 9")
                ),
                "unexpected error: {err}"
            );
            let empty = DisplayTopologySnapshotBuilder::new()
                .finish()
                .expect("zero enumerated outputs is a reliable empty snapshot");
            assert!(empty.topology.displays.is_empty());
            assert!(
                empty.complete,
                "zero enumerated outputs is a complete snapshot"
            );
        }

        #[test]
        fn conflicting_display_id_skips_only_the_conflicting_output() {
            let mut builder = DisplayTopologySnapshotBuilder::new();
            builder.record_resolved(
                identity(100, r"\\.\DISPLAY1", true),
                descriptor(100, r"\\.\DISPLAY1", true),
                rect(0, 0, 1920, 1080),
            );
            builder.record_resolved(
                identity(100, r"\\.\DISPLAY2", true),
                descriptor(100, r"\\.\DISPLAY2", true),
                rect(1920, 0, 3840, 1080),
            );
            assert_eq!(builder.errors.len(), 1);
            assert!(builder.errors[0].contains("claimed by both"));
            let snapshot = builder.finish().expect("first output stays healthy");
            assert_eq!(snapshot.topology.displays.len(), 1);
            assert_eq!(snapshot.topology.displays[0].name, r"\\.\DISPLAY1");
            assert!(
                !snapshot.complete,
                "a conflicting output must mark the snapshot partial"
            );
            assert_eq!(
                snapshot
                    .identities
                    .get(&100)
                    .map(|id| id.device_name.as_str()),
                Some(r"\\.\DISPLAY1")
            );
        }

        #[test]
        fn physical_refresh_pruning_releases_disappeared_and_changed_bindings() {
            struct FakeBinding {
                identity: DxgiOutputIdentity,
            }

            let mut outputs = BTreeMap::from([
                (
                    0,
                    FakeBinding {
                        identity: identity(0, r"\\.\DISPLAY1", false),
                    },
                ),
                (
                    1,
                    FakeBinding {
                        identity: identity(1, r"\\.\DISPLAY2", false),
                    },
                ),
                (
                    3,
                    FakeBinding {
                        identity: identity(3, r"\\.\DISPLAY4", false),
                    },
                ),
            ]);
            let mut pending_cursors = BTreeMap::from([(0, ()), (1, ()), (3, ())]);
            let identities = BTreeMap::from([
                (0, identity(0, r"\\.\DISPLAY1", false)),
                (3, identity(3, r"\\.\DISPLAY9", false)),
            ]);

            retain_current_display_bindings(
                &mut outputs,
                |binding| &binding.identity,
                &mut pending_cursors,
                &identities,
            );

            assert!(
                outputs.contains_key(&0),
                "unchanged output binding must stay cached"
            );
            assert!(
                !outputs.contains_key(&1),
                "disappeared output binding must be released"
            );
            assert!(
                !outputs.contains_key(&3),
                "changed output identity must release its binding"
            );
            assert!(pending_cursors.contains_key(&0));
            assert!(!pending_cursors.contains_key(&1));
            assert!(pending_cursors.contains_key(&3));
        }

        #[test]
        fn stale_and_conflicting_idd_hints_only_reject_their_own_display() {
            let source_luid = luid(3, 4);
            let paths = vec![QdcMonitorPath {
                source_adapter_luid: luid(3, 4),
                source_device_name: r"\\.\DISPLAY9".into(),
                target_adapter_luid: luid(1, 2),
                target_id: 7,
                output_technology: DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI.0,
                monitor_device_path: "monitor-100".into(),
            }];
            let healthy = idd_hint(100, 7, "64");
            let stale = idd_hint(101, 99, "65");
            let conflicting = idd_hint(102, 7, "66");
            let resolution = build_direct_idd_paths(&Ok(paths), &[healthy, stale, conflicting])
                .expect("global QDC is available");
            assert_eq!(resolution.paths.len(), 1);
            let binding = resolution
                .paths
                .get(&output_key(&source_luid, r"\\.\DISPLAY9"))
                .expect("healthy hint keeps its direct binding");
            assert_eq!(binding.display_id, 100);
            assert!(resolution.rejected_displays.contains_key(&101));
            assert!(resolution.rejected_displays.contains_key(&102));
            assert!(!resolution.rejected_displays.contains_key(&100));
        }

        fn qdc_path(
            source_device_name: &str,
            output_technology: i32,
            monitor_device_path: &str,
        ) -> QdcMonitorPath {
            QdcMonitorPath {
                source_adapter_luid: luid(1, 2),
                source_device_name: source_device_name.into(),
                target_adapter_luid: luid(3, 4),
                target_id: 7,
                output_technology,
                monitor_device_path: monitor_device_path.into(),
            }
        }

        fn physical_adapter_map() -> BTreeMap<(i32, u32), String> {
            BTreeMap::from([
                ((1, 2), "NVIDIA GeForce RTX".to_string()),
                ((3, 4), "Intel Graphics".to_string()),
            ])
        }

        const fn prisma_container_id(display_id: u32) -> u128 {
            (0x5052_4953_u128 << 96)
                | (0x4D41_u128 << 80)
                | (0x4445_u128 << 64)
                | (0x53_u128 << 56)
                | (0x4B_u128 << 48)
                | ((display_id as u128) << 16)
        }

        const PHYSICAL_CONTAINER_ID: u128 = 0x0102_0304_0506_0708_090A_0B0C_0D0E_0F10;

        #[test]
        fn dxgi_output_uses_unique_qdc_path_by_name_when_adapter_luid_differs() {
            let device = r"\\.\DISPLAY289";
            let mut path = qdc_path(
                device,
                DISPLAYCONFIG_OUTPUT_TECHNOLOGY_OTHER.0,
                "monitor-289",
            );
            path.source_adapter_luid = luid(0, 0xd15c64e9);
            let paths = vec![path];

            let resolved = find_monitor_path_for_dxgi_output(&paths, &luid(0, 0x00017109), device)
                .expect("the unique active path with the same GDI source name resolves");
            assert_eq!(resolved.monitor_device_path, "monitor-289");

            let err =
                find_monitor_path_for_dxgi_output(&paths, &luid(0, 0x00017109), r"\\.\DISPLAY290")
                    .err()
                    .expect("a different GDI source name stays unresolved");
            assert!(err.contains("no active QDC monitor path"), "{err}");
        }

        #[test]
        fn dxgi_output_prefers_its_own_adapter_luid_and_refuses_ambiguous_names() {
            let device = r"\\.\DISPLAY9";
            let own = qdc_path(
                device,
                DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI.0,
                "monitor-own",
            );
            let mut other = qdc_path(
                device,
                DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI.0,
                "monitor-other",
            );
            other.source_adapter_luid = luid(9, 9);

            let resolved = find_monitor_path_for_dxgi_output(
                &[other.clone(), own.clone()],
                &luid(1, 2),
                device,
            )
            .expect("the path on the DXGI adapter LUID wins");
            assert_eq!(resolved.monitor_device_path, "monitor-own");

            let err = find_monitor_path_for_dxgi_output(&[other, own], &luid(7, 7), device)
                .err()
                .expect("two paths with the same name on other adapter LUIDs stay unresolved");
            assert!(
                err.contains("ambiguous QDC monitor paths on other adapter LUIDs"),
                "{err}"
            );
        }

        #[test]
        fn adapter_luid_mismatch_still_requires_the_monitor_container_id() {
            let device = r"\\.\DISPLAY289";
            let mut path = qdc_path(
                device,
                DISPLAYCONFIG_OUTPUT_TECHNOLOGY_OTHER.0,
                "monitor-289",
            );
            path.source_adapter_luid = luid(0, 0xd15c64e9);
            let qdc = Ok(vec![path]);

            let mut direct = DirectIddPathResolution::new();
            let mut lookup = |_path: &str| Ok(None);
            let err = resolve_output_identity_with_lookup(
                5,
                luid(0, 0x00017109),
                device,
                "NVIDIA GeForce RTX",
                &qdc,
                &mut direct,
                &mut lookup,
            )
            .err()
            .expect("a missing ContainerId must still refuse the output");
            assert!(err.contains("ContainerId unavailable"), "{err}");
        }

        #[test]
        fn gdi_display_identity_correlation_requires_positive_physical_proof() {
            let device = r"\\.\DISPLAY1";
            let physical_path = Ok(vec![qdc_path(
                device,
                DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI.0,
                "monitor-1",
            )]);
            let adapters = Ok(physical_adapter_map());
            let mut physical_lookup = |_path: &str| Ok(Some(PHYSICAL_CONTAINER_ID));
            assert_eq!(
                correlate_gdi_display_identity(
                    device,
                    &physical_path,
                    &adapters,
                    &mut physical_lookup
                ),
                GdiDisplayIdentity::Physical
            );

            for technology in [
                DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL.0,
                DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED.0,
                DISPLAYCONFIG_OUTPUT_TECHNOLOGY_MIRACAST.0,
            ] {
                let paths = Ok(vec![qdc_path(device, technology, "monitor-1")]);
                let mut lookup = |_path: &str| Ok(Some(PHYSICAL_CONTAINER_ID));
                let identity =
                    correlate_gdi_display_identity(device, &paths, &adapters, &mut lookup);
                assert!(
                    identity.is_indirect(),
                    "technology {technology}: {identity:?}"
                );
            }

            let mut indirect_adapters = physical_adapter_map();
            indirect_adapters.insert((1, 2), "PrismaDesk Indirect Display Driver (IDD)".into());
            let mut lookup = |_path: &str| Ok(Some(PHYSICAL_CONTAINER_ID));
            let identity = correlate_gdi_display_identity(
                device,
                &physical_path,
                &Ok(indirect_adapters),
                &mut lookup,
            );
            assert!(identity.is_indirect(), "{identity:?}");

            let mut prisma_lookup = |_path: &str| Ok(Some(prisma_container_id(100)));
            let identity = correlate_gdi_display_identity(
                device,
                &physical_path,
                &adapters,
                &mut prisma_lookup,
            );
            assert!(identity.is_indirect(), "{identity:?}");

            let mut lookup = |_path: &str| Ok(Some(PHYSICAL_CONTAINER_ID));
            assert!(matches!(
                correlate_gdi_display_identity(
                    device,
                    &Err("qdc down".into()),
                    &adapters,
                    &mut lookup
                ),
                GdiDisplayIdentity::Unresolved(_)
            ));
            let unmatched = Ok(vec![qdc_path(
                r"\\.\DISPLAY2",
                DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI.0,
                "monitor-1",
            )]);
            let mut lookup = |_path: &str| Ok(Some(PHYSICAL_CONTAINER_ID));
            assert!(matches!(
                correlate_gdi_display_identity(device, &unmatched, &adapters, &mut lookup),
                GdiDisplayIdentity::Unresolved(_)
            ));
            let duplicated = Ok(vec![
                qdc_path(device, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI.0, "monitor-1"),
                qdc_path(device, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI.0, "monitor-2"),
            ]);
            let mut lookup = |_path: &str| Ok(Some(PHYSICAL_CONTAINER_ID));
            assert!(matches!(
                correlate_gdi_display_identity(device, &duplicated, &adapters, &mut lookup),
                GdiDisplayIdentity::Unresolved(_)
            ));
            let unknown_technology = Ok(vec![qdc_path(
                device,
                DISPLAYCONFIG_OUTPUT_TECHNOLOGY_OTHER.0,
                "monitor-1",
            )]);
            let mut lookup = |_path: &str| Ok(Some(PHYSICAL_CONTAINER_ID));
            assert!(matches!(
                correlate_gdi_display_identity(device, &unknown_technology, &adapters, &mut lookup),
                GdiDisplayIdentity::Unresolved(_)
            ));
            let mut missing_adapter = physical_adapter_map();
            missing_adapter.remove(&(3, 4));
            let mut lookup = |_path: &str| Ok(Some(PHYSICAL_CONTAINER_ID));
            assert!(matches!(
                correlate_gdi_display_identity(
                    device,
                    &physical_path,
                    &Ok(missing_adapter),
                    &mut lookup
                ),
                GdiDisplayIdentity::Unresolved(_)
            ));
            let empty_monitor_path = Ok(vec![qdc_path(
                device,
                DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI.0,
                "   ",
            )]);
            let mut lookup = |_path: &str| Ok(Some(PHYSICAL_CONTAINER_ID));
            assert!(matches!(
                correlate_gdi_display_identity(device, &empty_monitor_path, &adapters, &mut lookup),
                GdiDisplayIdentity::Unresolved(_)
            ));
            let mut missing_container = |_path: &str| Ok(None);
            assert!(matches!(
                correlate_gdi_display_identity(
                    device,
                    &physical_path,
                    &adapters,
                    &mut missing_container
                ),
                GdiDisplayIdentity::Unresolved(_)
            ));
            let mut failed_container = |_path: &str| Err("setupapi failed".to_string());
            assert!(matches!(
                correlate_gdi_display_identity(
                    device,
                    &physical_path,
                    &adapters,
                    &mut failed_container
                ),
                GdiDisplayIdentity::Unresolved(_)
            ));
            let mut lookup = |_path: &str| Ok(Some(PHYSICAL_CONTAINER_ID));
            assert!(matches!(
                correlate_gdi_display_identity("DISPLAY1", &physical_path, &adapters, &mut lookup),
                GdiDisplayIdentity::Unresolved(_)
            ));
        }

        #[test]
        fn gdi_display_identity_proof_captures_monitor_path_and_container_id() {
            let device = r"\\.\DISPLAY1";
            let paths = Ok(vec![qdc_path(
                device,
                DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI.0,
                "monitor-1",
            )]);
            let adapters = Ok(physical_adapter_map());
            let mut lookup = |_path: &str| Ok(Some(PHYSICAL_CONTAINER_ID));
            let (identity, proof) =
                correlate_gdi_display_identity_with_proof(device, &paths, &adapters, &mut lookup);
            assert_eq!(identity, GdiDisplayIdentity::Physical);
            assert_eq!(
                proof,
                Some(GdiPhysicalDisplayProof {
                    monitor_device_path: "monitor-1".into(),
                    container_id: PHYSICAL_CONTAINER_ID,
                })
            );

            let mut indirect_lookup = |_path: &str| Ok(Some(prisma_container_id(100)));
            let (identity, proof) = correlate_gdi_display_identity_with_proof(
                device,
                &paths,
                &adapters,
                &mut indirect_lookup,
            );
            assert!(identity.is_indirect());
            assert!(
                proof.is_none(),
                "indirect outputs never produce physical proof"
            );

            let mut missing = |_path: &str| Ok(None);
            let (identity, proof) =
                correlate_gdi_display_identity_with_proof(device, &paths, &adapters, &mut missing);
            assert!(matches!(identity, GdiDisplayIdentity::Unresolved(_)));
            assert!(
                proof.is_none(),
                "unresolved outputs never produce physical proof"
            );
        }

        #[test]
        fn resolve_output_identity_requires_qdc_and_container_id_and_keeps_private_identity() {
            let device = r"\\.\DISPLAY9";
            let source_luid = luid(1, 2);
            let qdc = Ok(vec![qdc_path(
                device,
                DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI.0,
                "monitor-1",
            )]);

            let mut direct = DirectIddPathResolution::new();
            let mut lookup = |_path: &str| Ok(Some(PHYSICAL_CONTAINER_ID));
            let resolved = resolve_output_identity_with_lookup(
                5,
                source_luid,
                device,
                "NVIDIA GeForce RTX",
                &qdc,
                &mut direct,
                &mut lookup,
            )
            .expect("positively identified physical output keeps its DXGI compatibility id");
            assert_eq!(resolved.display_id, 5);
            assert_eq!(resolved.adapter_luid, source_luid);
            assert_eq!(resolved.monitor_device_path.as_deref(), Some("monitor-1"));
            assert_eq!(resolved.container_id, Some(PHYSICAL_CONTAINER_ID));
            assert_eq!(resolved.os_target_id, Some(7));
            assert!(!resolved.is_prismadesk_idd);

            let mut direct = DirectIddPathResolution::new();
            let mut lookup = |_path: &str| Ok(Some(PHYSICAL_CONTAINER_ID));
            let err = resolve_output_identity_with_lookup(
                5,
                source_luid,
                device,
                "NVIDIA GeForce RTX",
                &Err("QueryDisplayConfig failed".into()),
                &mut direct,
                &mut lookup,
            )
            .err()
            .expect("QDC failure must refuse an ordinal identity");
            assert!(err.contains("QDC display paths unavailable"), "{err}");

            let mut direct = DirectIddPathResolution::new();
            let empty = Ok(Vec::new());
            let mut lookup = |_path: &str| Ok(Some(PHYSICAL_CONTAINER_ID));
            let err = resolve_output_identity_with_lookup(
                5,
                source_luid,
                device,
                "NVIDIA GeForce RTX",
                &empty,
                &mut direct,
                &mut lookup,
            )
            .err()
            .expect("missing QDC path must refuse an ordinal identity");
            assert!(err.contains("no active QDC monitor path"), "{err}");

            let mut direct = DirectIddPathResolution::new();
            let mut lookup = |_path: &str| Ok(None);
            let err = resolve_output_identity_with_lookup(
                5,
                source_luid,
                device,
                "NVIDIA GeForce RTX",
                &qdc,
                &mut direct,
                &mut lookup,
            )
            .err()
            .expect("missing ContainerId must refuse an ordinal identity");
            assert!(err.contains("ContainerId unavailable"), "{err}");

            let mut direct = DirectIddPathResolution::new();
            let mut lookup = |_path: &str| Err("setupapi failed".to_string());
            let err = resolve_output_identity_with_lookup(
                5,
                source_luid,
                device,
                "NVIDIA GeForce RTX",
                &qdc,
                &mut direct,
                &mut lookup,
            )
            .err()
            .expect("ContainerId query failure must refuse an ordinal identity");
            assert!(err.contains("ContainerId query failed"), "{err}");

            let mut direct = DirectIddPathResolution::new();
            let mut lookup = |_path: &str| Ok(Some(prisma_container_id(100)));
            let resolved = resolve_output_identity_with_lookup(
                9,
                source_luid,
                device,
                "PrismaDesk Indirect Display Driver (IDD)",
                &qdc,
                &mut direct,
                &mut lookup,
            )
            .expect("validated IDD container yields the logical display id");
            assert_eq!(resolved.display_id, 100);
            assert!(resolved.is_prismadesk_idd);
            assert_eq!(resolved.container_id, Some(prisma_container_id(100)));
            assert_eq!(resolved.os_target_id, Some(7));

            let mut direct = DirectIddPathResolution::new();
            let mut lookup = |_path: &str| Ok(Some(PHYSICAL_CONTAINER_ID));
            let err = resolve_output_identity_with_lookup(
                9,
                source_luid,
                device,
                "PrismaDesk Indirect Display Driver (IDD)",
                &qdc,
                &mut direct,
                &mut lookup,
            )
            .err()
            .expect("PrismaDesk adapter without a valid IDD container must fail");
            assert!(
                err.contains("did not yield a valid IDD ContainerId"),
                "{err}"
            );
        }

        #[test]
        fn resolve_output_identity_matches_unique_direct_idd_path_across_adapter_luids() {
            let dxgi_luid = LUID {
                HighPart: 0,
                LowPart: 0x15A6B,
            };
            let qdc_luid = LUID {
                HighPart: 0,
                LowPart: 0x26AD4,
            };
            let other_luid = LUID {
                HighPart: 0,
                LowPart: 0x261AE,
            };
            let device = r"\\.\DISPLAY15";
            let monitor_path = "monitor-idd-100";
            let mut direct = DirectIddPathResolution::new();
            direct.paths.insert(
                output_key(&qdc_luid, device),
                DirectIddPath {
                    display_id: 100,
                    container_id: prisma_container_id(100),
                    os_target_id: 256,
                    monitor_device_path: monitor_path.into(),
                },
            );
            let qdc = Ok(vec![QdcMonitorPath {
                source_adapter_luid: qdc_luid,
                source_device_name: device.into(),
                target_adapter_luid: qdc_luid,
                target_id: 256,
                output_technology: 0,
                monitor_device_path: monitor_path.into(),
            }]);
            let mut lookup = |_path: &str| Ok(Some(prisma_container_id(100)));
            let resolved = resolve_output_identity_with_lookup(
                1,
                dxgi_luid,
                device,
                "NVIDIA GeForce RTX 5070 Ti",
                &qdc,
                &mut direct,
                &mut lookup,
            )
            .expect("unique GDI name matches direct IDD path across adapter LUIDs");
            assert_eq!(resolved.display_id, 100);
            assert!(resolved.is_prismadesk_idd);
            assert_eq!(resolved.os_target_id, Some(256));

            // Adding a second entry with the same GDI name on another LUID makes the fallback
            // ambiguous; it must not select an arbitrary direct IDD path.
            direct.paths.insert(
                output_key(&other_luid, device),
                DirectIddPath {
                    display_id: 101,
                    container_id: prisma_container_id(101),
                    os_target_id: 257,
                    monitor_device_path: "monitor-idd-101".into(),
                },
            );
            let mut lookup_ambiguous = |_path: &str| Ok(Some(PHYSICAL_CONTAINER_ID));
            let resolved_ambiguous = resolve_output_identity_with_lookup(
                1,
                dxgi_luid,
                device,
                "NVIDIA GeForce RTX 5070 Ti",
                &qdc,
                &mut direct,
                &mut lookup_ambiguous,
            )
            .expect("ambiguous cross-LUID direct entries fall through to QDC lookup");
            assert_eq!(resolved_ambiguous.display_id, 1);
            assert!(!resolved_ambiguous.is_prismadesk_idd);
        }

        #[test]
        fn batch_binding_subset_and_result_lookup_are_exact() {
            let identity = BoundDisplayIdentity {
                display_id: 0,
                adapter_luid_high: 1,
                adapter_luid_low: 2,
                device_name: r"\\.\DISPLAY1".into(),
                monitor_device_path: Some("monitor-1".into()),
                container_id: Some(PHYSICAL_CONTAINER_ID),
                os_target_id: Some(7),
                is_prismadesk_idd: false,
            };
            let mut binding = BatchDisplayBinding::default();
            binding.bound.insert(0, identity.clone());
            binding.failed.insert(1, "bind failed".into());
            assert_eq!(binding.result_for(0), Ok(()));
            assert_eq!(binding.result_for(1), Err("bind failed".into()));
            assert!(
                binding
                    .result_for(2)
                    .expect_err("missing target")
                    .contains("not included")
            );
            let subset = binding.confirmed_subset(&BTreeSet::from([0, 1, 2]));
            assert_eq!(subset.bound.len(), 1);
            assert_eq!(subset.bound.get(&0), Some(&identity));
            assert_eq!(subset.failed.len(), 1);
            assert!(subset.failed.contains_key(&1));
            assert!(!subset.bound.contains_key(&1));
        }

        #[test]
        fn global_qdc_failure_with_idd_hints_still_fails_the_batch() {
            let err = build_direct_idd_paths(
                &Err("QueryDisplayConfig failed".into()),
                &[idd_hint(100, 7, "64")],
            )
            .err()
            .expect("global QDC failure must fail IDD resolution");
            assert!(err.contains("cannot resolve IDD OS target identities"));
            assert!(err.contains("QueryDisplayConfig failed"));

            let empty = build_direct_idd_paths(&Err("unavailable".into()), &[])
                .expect("no IDD hints need QDC identity");
            assert!(empty.paths.is_empty());
        }

        #[test]
        fn partial_identity_snapshot_passes_healthy_entry_and_fails_unresolved_output() {
            let initial = DisplayTopology {
                displays: vec![
                    descriptor(0, r"\\.\DISPLAY1", false),
                    descriptor(100, r"\\.\PRISMA_EXTERNAL_100", true),
                ],
                privacy_blank_screen: false,
            };
            let mut controller = VirtualDisplayController::new(initial).with_dry_run(true);
            let requested = vec![
                ClientMonitorSpec {
                    display_index: 0,
                    desktop_x: 0,
                    desktop_y: 0,
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                    dpi_scale_percent: 100,
                    is_primary: true,
                },
                ClientMonitorSpec {
                    display_index: 1,
                    desktop_x: 1920,
                    desktop_y: 0,
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                    dpi_scale_percent: 100,
                    is_primary: false,
                },
            ];
            controller
                .apply_command(VirtualDisplayCommand::ReconcileClientDisplays {
                    request_id: 81,
                    displays: requested,
                    restore_on_disconnect: true,
                })
                .expect("dry-run reconciliation");

            // Simulate enumeration where the IDD output identity fails and is skipped, while the
            // physical output still resolves into the snapshot.
            let healthy = controller
                .topology()
                .displays
                .iter()
                .find(|display| display.display_id == 0)
                .cloned()
                .expect("physical display 0");
            let mut builder = DisplayTopologySnapshotBuilder::new();
            builder.record_resolved(
                identity(0, r"\\.\DISPLAY1", false),
                healthy,
                rect(0, 0, 1920, 1080),
            );
            builder.record_failure(
                r"\\.\PRISMA_EXTERNAL_100",
                "IDD display 100 target id 7 now has container 0000, expected 1111; refusing stale target binding".into(),
            );
            let snapshot = builder.finish().expect("healthy output keeps snapshot");
            assert!(
                !snapshot.complete,
                "an unresolved IDD output must mark the snapshot partial"
            );
            let actual = snapshot.topology;

            let mut checked = Vec::new();
            controller.revalidate_pending_display_mapping_with_capture(&actual, |display_id| {
                checked.push(display_id);
                if display_id == 0 {
                    Ok(())
                } else {
                    Err("unexpected bind for unresolved output".into())
                }
            });
            let report = controller
                .take_display_mapping_report()
                .expect("mapping report");
            assert_eq!(checked, vec![0]);
            assert_eq!(report.entries[0].status, DisplayMappingStatus::Exact);
            assert_eq!(
                report.entries[0].applied.as_ref().map(|d| d.display_id),
                Some(0)
            );
            assert_eq!(report.entries[1].status, DisplayMappingStatus::Failed);
            assert!(report.entries[1].applied.is_none());
            assert!(
                report.entries[1]
                    .detail
                    .contains("absent after OS topology re-enumeration")
            );
        }

        #[test]
        fn negative_origin_display_cursor_coordinates_are_surface_relative() {
            let rects = vec![
                (0_u32, rect(0, 0, 1920, 1080)),
                (7_u32, rect(-1920, 0, 0, 1080)),
            ];
            assert_eq!(
                win32_cursor_on_display(&rects, 0, -1800, 300),
                Some((7, 120, 300))
            );
            assert_eq!(
                win32_cursor_on_display(&rects, 0, 250, 400),
                Some((0, 250, 400))
            );

            let mut cursor = CursorState::new();
            let update = cursor
                .finish_win32_cursor(&rects, 0, -1920, 0, true, None)
                .expect("cursor update on negative-origin display");
            assert_eq!(update.surface_id, 7);
            assert_eq!((update.x, update.y), (0, 0));
            let update = cursor
                .finish_win32_cursor(&rects, 0, -1640, 540, true, None)
                .expect("cursor update on negative-origin display");
            assert_eq!(update.surface_id, 7);
            assert_eq!((update.x, update.y), (280, 540));
        }

        #[test]
        fn bind_failure_backoff_error_preserves_the_concrete_bind_reason() {
            let now = std::time::Instant::now();
            let failure = OutputFailure {
                retry_at: now + std::time::Duration::from_millis(100),
                last_warning: now,
                last_error:
                    "DuplicateOutput(display 0, \\.\\DISPLAY1): DXGI_ERROR_NOT_CURRENTLY_AVAILABLE"
                        .into(),
            };
            let error = failure.retry_error(0);
            assert!(
                matches!(&error, CaptureError::RetryDeferred { .. }),
                "backoff ticks must be distinguishable from real bind failures"
            );
            let message = error.to_string();
            assert!(message.contains("DuplicateOutput(display 0"), "{message}");
            assert!(
                message.contains("DXGI_ERROR_NOT_CURRENTLY_AVAILABLE"),
                "{message}"
            );
        }

        #[test]
        fn duplicate_output_error_guides_rdp_sessions_to_the_physical_console() {
            let com_error =
                windows::core::Error::from_hresult(windows::core::HRESULT(0x8007_0057u32 as i32));
            let remote =
                super::duplicate_output_error("display 0, \\\\.\\DISPLAY321", &com_error, true);
            let remote_message = remote.to_string();
            assert!(
                remote_message.contains("远程桌面 (RDP)"),
                "{remote_message}"
            );
            assert!(remote_message.contains("物理控制台"), "{remote_message}");
            assert!(remote_message.contains("0x80070057"), "{remote_message}");

            let local =
                super::duplicate_output_error("display 0, \\\\.\\DISPLAY1", &com_error, false);
            let local_message = local.to_string();
            assert!(
                local_message.starts_with(
                    "Win32 / COM error: DuplicateOutput(display 0, \\\\.\\DISPLAY1): "
                ),
                "{local_message}"
            );
            assert!(local_message.contains("(0x80070057)"), "{local_message}");
            assert!(!local_message.contains("RDP"), "{local_message}");
        }
    }

    impl FrameCaptureBackend for DxgiWgcCaptureBackend {
        /// Enumerates displays and installs the resulting lookup tables; bound outputs whose
        /// identity changed are not pruned here (only `refresh_display_topology` does that).
        fn enumerate_displays(&self) -> Result<DisplayTopology, CaptureError> {
            let snapshot = self.collect_display_topology_snapshot()?;
            Ok(self.install_display_topology_snapshot(snapshot))
        }

        /// Collects a candidate without changing live bindings; the standalone host commits it
        /// only after its second consistent observation.
        fn observe_physical_display_topology(
            &mut self,
        ) -> Result<PhysicalTopologyObservation, CaptureError> {
            DxgiWgcCaptureBackend::observe_physical_display_topology(self)
        }

        fn commit_physical_display_observation(
            &mut self,
            observation_id: u64,
        ) -> Result<(), CaptureError> {
            DxgiWgcCaptureBackend::commit_physical_display_observation(self, observation_id)
        }

        /// Forwards to the inherent refresh entry so desktop physical hotplug polling prunes stale
        /// bindings while leaving IDD hints and bind backoff state untouched.
        fn refresh_physical_display_topology(
            &mut self,
        ) -> Result<PhysicalTopologyRefresh, CaptureError> {
            DxgiWgcCaptureBackend::refresh_physical_display_topology(self)
        }

        /// Forwards to the inherent method so the IDD hints and topology are refreshed together.
        fn refresh_display_topology_with_idd_identities(
            &mut self,
            identities: &[IddOsIdentity],
        ) -> Result<DisplayTopology, CaptureError> {
            DxgiWgcCaptureBackend::refresh_display_topology_with_idd_identities(self, identities)
        }

        /// Forwards the completeness-preserving IDD refresh used for tombstone evidence.
        fn refresh_display_topology_with_idd_identities_complete(
            &mut self,
            identities: &[IddOsIdentity],
        ) -> Result<PhysicalTopologyRefresh, CaptureError> {
            DxgiWgcCaptureBackend::refresh_display_topology_with_idd_identities_complete(
                self, identities,
            )
        }

        fn last_captured_frame(&self, target: CaptureTarget) -> Option<CapturedFrame> {
            let CaptureTarget::DesktopDisplay { display_id } = target else {
                return None;
            };
            let output = self.outputs.get(&display_id)?;
            let texture = output.persistent_tex.as_ref()?;
            if output.frame_seq == 0 || output.persistent_size == (0, 0) {
                return None;
            }
            let (width, height) = output.persistent_size;
            Some(CapturedFrame {
                surface_id: display_id as u64,
                width,
                height,
                // Replays neither advance capture nor synthesize dirty metadata.
                frame_seq: output.frame_seq,
                capture_timestamp_us: now_us(),
                dirty_rects: Vec::new(),
                cursor_update: None,
                pixels: CapturedPixelSource::GpuD3d11Texture {
                    raw_texture_ptr: texture.as_raw() as usize,
                    raw_device_ptr: self.device.as_raw() as usize,
                },
            })
        }

        /// Acquires and copies the next frame for `target`, re-binding outputs lazily.
        ///
        /// Prunes a bound output whose identity no longer matches the latest topology, honors the
        /// 100 ms bind backoff, and treats `DXGI_ERROR_WAIT_TIMEOUT` as a static desktop (cursor
        /// keepalive only) and `DXGI_ERROR_ACCESS_LOST` as a dropped duplication to re-bind on the
        /// next call. A pointer-only image is skipped while keeping the paired `ReleaseFrame`.
        /// Window targets are refused until WGC window capture is implemented.
        fn capture_next_frame(
            &mut self,
            target: CaptureTarget,
            timeout_ms: u32,
        ) -> Result<Option<CapturedFrame>, CaptureError> {
            // WGC window capture is not implemented: refuse window targets instead of falling
            // back to display 0, which would stream the whole desktop under an application track.
            let (display_id, surface_id, is_desktop) = resolve_capture_target(target)?;

            let output_is_stale = self.outputs.get(&display_id).is_some_and(|output| {
                self.display_identities.borrow().get(&display_id) != Some(&output.identity)
            });
            if output_is_stale {
                self.outputs.remove(&display_id);
                self.pending_cursors.remove(&display_id);
            }
            if !self.outputs.contains_key(&display_id) {
                if let Some(failure) = self.bind_failures.get(&display_id) {
                    if std::time::Instant::now() < failure.retry_at {
                        return Err(failure.retry_error(display_id));
                    }
                }
                if let Err(err) = self.bind_dxgi_output(display_id) {
                    self.note_bind_failure(display_id, &err);
                    return Err(err);
                }
            }

            let Self {
                outputs,
                device,
                context,
                cursor,
                pending_cursors,
                bind_failures,
                display_rects,
                ..
            } = self;
            let Some(out) = outputs.get_mut(&display_id) else {
                return Err(CaptureError::Platform(format!(
                    "DXGI output {display_id} is not bound after duplication setup"
                )));
            };

            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut desktop_res: Option<IDXGIResource> = None;

            // SAFETY: `out.duplication` is a live duplication and the frame-info/resource
            // out-parameters are live locals; a successful acquisition is always released below.
            let acquire_res = unsafe {
                out.duplication
                    .AcquireNextFrame(timeout_ms, &mut frame_info, &mut desktop_res)
            };
            if let Err(err) = acquire_res {
                if err.code() == DXGI_ERROR_WAIT_TIMEOUT {
                    // The desktop is static: no new frame, but the 0ms hardware-cursor fast path
                    // must still emit its 4 Hz keepalive so a remote client never loses the cursor.
                    let idle_info = DXGI_OUTDUPL_FRAME_INFO::default();
                    let cursor_update = {
                        let rects = display_rects.borrow();
                        cursor.extract(
                            &out.duplication,
                            &idle_info,
                            surface_id,
                            is_desktop,
                            &mut out.pointer_shape_buf,
                            &rects,
                        )
                    };
                    if let Some(cursor_update) = cursor_update {
                        pending_cursors.insert(display_id, cursor_update);
                    }
                    return Ok(None);
                }
                if err.code() == DXGI_ERROR_ACCESS_LOST {
                    // Mode change / UAC desktop switch: drop this duplication; the next tick re-binds.
                    outputs.remove(&display_id);
                    pending_cursors.remove(&display_id);
                    debug!(display_id, "DXGI output duplication lost; will re-bind");
                    return Ok(None);
                }
                out.idd_baseline = None;
                return Err(CaptureError::Platform(format!(
                    "AcquireNextFrame(display {display_id}): {err}"
                )));
            }

            let cursor_update = {
                let rects = display_rects.borrow();
                cursor.extract(
                    &out.duplication,
                    &frame_info,
                    surface_id,
                    is_desktop,
                    &mut out.pointer_shape_buf,
                    &rects,
                )
            };

            // A pointer-only acquisition carries no new desktop image. Keep the cached
            // pixels and always pair a successful AcquireNextFrame with ReleaseFrame,
            // including when allocating or mapping a texture failed.
            let copied = if frame_info.LastPresentTime == 0 {
                Ok(None)
            } else {
                out.copy_image(device, context, desktop_res, &frame_info, surface_id)
            };
            // SAFETY: every successful `AcquireNextFrame` must be released exactly once, even
            // when copying failed; `out` is still in `outputs` here.
            if let Err(err) = unsafe { out.duplication.ReleaseFrame() } {
                // A failed release leaves the duplication unusable; drop it, count the failure
                // budget with the concrete reason, and re-bind on a later tick.
                outputs.remove(&display_id);
                pending_cursors.remove(&display_id);
                debug!(display_id, "DXGI release failed, will re-bind: {err}");
                return Err(CaptureError::Platform(format!(
                    "ReleaseFrame(display {display_id}): {err}"
                )));
            }
            let mut frame = match copied {
                Err(err) if out.identity.is_prismadesk_idd || out.foreign_adapter.is_some() => {
                    // A failed staging allocation/map invalidates just this output. Drop it so
                    // the next tick re-binds and requires a full initial image before using
                    // deltas again, and return the concrete error to the track failure budget.
                    outputs.remove(&display_id);
                    pending_cursors.remove(&display_id);
                    self.note_bind_failure(display_id, &err);
                    return Err(err);
                }
                other => other?,
            };
            if let Some(image) = frame.as_mut() {
                bind_failures.remove(&display_id);
                image.cursor_update = cursor_update;
            } else if let Some(cursor) = cursor_update {
                pending_cursors.insert(display_id, cursor);
            }
            Ok(frame)
        }

        /// Clears any WGC window config for desktop targets and binds the requested output; for
        /// window targets it records the WGC config without binding a DXGI output.
        fn reconfigure_target(&mut self, target: CaptureTarget) -> Result<(), CaptureError> {
            match target {
                CaptureTarget::DesktopDisplay { display_id } => {
                    self.wgc_config = None;
                    self.bind_dxgi_output(display_id)
                }
                CaptureTarget::SeamlessWindow {
                    hwnd,
                    borderless_win11,
                } => self.configure_wgc_window(WgcWindowCaptureConfig {
                    hwnd,
                    disable_win11_yellow_border: borderless_win11,
                    capture_cursor_in_video: false,
                }),
            }
        }

        /// Forwards batch binding to the immutable-snapshot implementation.
        fn bind_desktop_displays_batch(&mut self, display_ids: &[u32]) -> BatchDisplayBinding {
            DxgiWgcCaptureBackend::bind_desktop_displays_batch(self, display_ids)
        }

        /// Forwards final binding verification to the real DXGI binding check.
        fn verify_desktop_display_bindings(
            &mut self,
            binding: &BatchDisplayBinding,
        ) -> Result<(), CaptureError> {
            DxgiWgcCaptureBackend::verify_desktop_display_bindings(self, binding)
        }

        /// Returns a pending cursor update queued by a pointer-only frame, otherwise emits an
        /// initial or 4 Hz Win32-sampled keepalive for the display under the pointer with
        /// coordinates relative to that display (falling back to `surface_id` when the point lies
        /// outside known display rectangles).
        fn take_cursor_update(&mut self, surface_id: u64) -> Option<CursorFastUpdate> {
            let display_id = surface_id as u32;
            if let Some(pending) = self.pending_cursors.remove(&display_id) {
                return Some(pending);
            }
            if self.cursor.ever_sent && !self.cursor.keepalive_due() {
                return None;
            }
            let (abs_x, abs_y, visible, shape) =
                CursorState::read_win32_cursor(!self.cursor.shape_ever_sent)?;
            // One cursor spans the desktop: map the absolute Win32 position onto the display
            // that actually contains it, with coordinates relative to that display's origin.
            let rects = self.display_rects.borrow().clone();
            self.cursor
                .finish_win32_cursor(&rects, surface_id, abs_x, abs_y, visible, shape)
        }
    }
}

#[cfg(test)]
mod last_captured_frame_tests {
    use super::{
        CaptureTarget, CapturedPixelSource, FrameCaptureBackend, SyntheticTestCaptureBackend,
    };

    #[test]
    fn synthetic_last_captured_frame_replays_only_the_last_copied_image() {
        let mut backend = SyntheticTestCaptureBackend::new(64, 48, "Synthetic GPU");
        let primary = CaptureTarget::DesktopDisplay { display_id: 0 };
        let other_display = CaptureTarget::DesktopDisplay { display_id: 7 };
        let window = CaptureTarget::SeamlessWindow {
            hwnd: 0x1234,
            borderless_win11: false,
        };

        assert!(
            backend.last_captured_frame(primary).is_none(),
            "no image exists before the first successful capture"
        );

        let first = backend
            .capture_next_frame(primary, 0)
            .expect("synthetic capture succeeds")
            .expect("synthetic capture produces a frame");
        assert_eq!(first.frame_seq, 1);
        assert!(!first.dirty_rects.is_empty());
        assert!(first.cursor_update.is_some());

        let replay = backend
            .last_captured_frame(primary)
            .expect("last image is replayable");
        assert_eq!(replay.surface_id, first.surface_id);
        assert_eq!((replay.width, replay.height), (first.width, first.height));
        assert_eq!(
            replay.frame_seq, first.frame_seq,
            "replay must not advance the capture sequence"
        );
        assert!(
            replay.dirty_rects.is_empty(),
            "replay must not advertise stale dirty regions"
        );
        assert!(
            replay.cursor_update.is_none(),
            "replay must not re-emit a cursor update"
        );
        assert!(replay.capture_timestamp_us >= first.capture_timestamp_us);
        match (&replay.pixels, &first.pixels) {
            (CapturedPixelSource::CpuBgra(replayed), CapturedPixelSource::CpuBgra(original)) => {
                assert_eq!(
                    replayed, original,
                    "replay must expose the last image pixels"
                );
            }
            _ => panic!("synthetic capture must use CPU BGRA pixels"),
        }

        assert!(
            backend.last_captured_frame(other_display).is_none(),
            "a target that never captured has no last image"
        );
        assert!(backend.last_captured_frame(window).is_none());

        let second = backend
            .capture_next_frame(primary, 0)
            .expect("second synthetic capture succeeds")
            .expect("synthetic capture produces a second frame");
        assert_eq!(second.frame_seq, first.frame_seq + 1);
        let replay = backend
            .last_captured_frame(primary)
            .expect("second image is replayable");
        assert_eq!(replay.frame_seq, second.frame_seq);
        match (&replay.pixels, &second.pixels) {
            (CapturedPixelSource::CpuBgra(replayed), CapturedPixelSource::CpuBgra(original)) => {
                assert_eq!(replayed, original, "replay must follow the newest image");
            }
            _ => panic!("synthetic capture must use CPU BGRA pixels"),
        }

        backend
            .reconfigure_target(other_display)
            .expect("synthetic reconfigure succeeds");
        assert!(
            backend.last_captured_frame(primary).is_none(),
            "reconfiguring targets drops the cached replay image"
        );
    }
}
