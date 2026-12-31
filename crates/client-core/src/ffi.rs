//! C ABI exported to the Flutter client and native render bridges.
//!
//! Exported functions follow the declarations in `include/prismadesk_client.h`, except for the
//! clipboard helpers `prismadesk_client_set_clipboard_policy` and
//! `prismadesk_client_send_clipboard_text`, which are exported here but not yet declared in that
//! header. This file, that header, `client-flutter/lib/ffi/prismadesk_ffi.dart` and
//! `client-flutter/lib/models/prisma_models.dart` form the four synchronization points of the
//! ABI and must stay consistent with each other.
//!
//! [`PrismaClientHandle`] owns a 2-worker Tokio runtime, the client device identity and
//! configuration, the active `ClientSession`, the Seamless window store, the UI event queue
//! and the registered media callbacks. All mutating access goes through `parking_lot` locks or
//! atomics, so separate functions may be called from different threads; the handle pointer must
//! stay alive for the whole call and must not be destroyed concurrently with another call.
//!
//! String conventions: string parameters are NUL-terminated UTF-8, where null or invalid UTF-8
//! yields `PRISMA_ERR_INVALID_UTF8` and malformed JSON yields `PRISMA_ERR_JSON_PARSE`. Functions
//! returning `*mut c_char` transfer ownership to the caller, who must release the pointer with
//! [`prismadesk_client_free_string`]; strings containing an interior NUL become `NULL`.
//! Blocking calls (`prismadesk_client_connect_json`, `prismadesk_client_probe_nat_json`) block the
//! calling thread on the handle runtime and must not be invoked from a callback running on that
//! runtime. Media callbacks run on runtime threads and their data pointers are valid only for
//! the duration of the callback.

use std::collections::VecDeque;
use std::ffi::{CStr, CString, c_char, c_void};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::{Mutex, RwLock};
use prismadesk_net::DeviceIdentity;
use prismadesk_proto::{
    AudioCodec, ChromaFormat, ClipboardPayload, ClipboardPolicy, CursorPixelFormat,
    HostPowerCommand, InputEvent, MouseButton, SeamlessClientCommand, ServerClusterConfig,
    TouchPhase, VideoCodec, VirtualDisplayCommand,
};
use serde::{Deserialize, Serialize};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;

use crate::seamless_state::SeamlessStateStore;
use crate::session::{
    ClientSession, ConnectOptions, DirectLanConnectOptions, MAX_CLIPBOARD_PAYLOAD_BYTES,
    SessionCallbacks, SessionConnectionState, SessionStats, UiEvent,
};
use crate::wake_client::{WakeClient, WakeHostPlan, WakeProgressEvent, identity_store};

/// C-ABI success return code (`0`).
pub const PRISMA_OK: i32 = 0;
/// A required handle pointer was null.
pub const PRISMA_ERR_NULL_HANDLE: i32 = -1;
/// A string argument was null or not valid UTF-8.
pub const PRISMA_ERR_INVALID_UTF8: i32 = -2;
/// A JSON argument failed to parse, or a numeric selector was out of range.
pub const PRISMA_ERR_JSON_PARSE: i32 = -3;
/// No session is connected, or the session send path reported it disconnected.
pub const PRISMA_ERR_NOT_CONNECTED: i32 = -4;
/// Internal or serialization failure, or a clipboard payload rejected by local checks.
pub const PRISMA_ERR_INTERNAL: i32 = -5;

/// Zero-copy native GPU video frame callback (VideoToolbox / D3D11VA / MediaCodec).
///
/// Invoked on a session runtime thread while the frame payloads are alive; `frame_ptr` and
/// `aux_chroma_ptr` are valid only during the call. `user_data` is the pointer passed to
/// `prismadesk_client_register_video_callback`. `codec` is `0 = HEVC`, `1 = AV1`, `2 = H264`;
/// `chroma` is `0 = Yuv444Native`, `1 = Yuv444DualNv12`, `2 = Yuv420`,
/// `3 = LosslessDirtyTile`; `is_keyframe` is `0` or `1`. `aux_chroma_ptr` is null with
/// `aux_chroma_len == 0` unless a non-empty auxiliary bitstream is present. `width` and `height`
/// are pixels; `host_encode_us` and `network_transit_us` are microsecond latency estimates.
pub type PrismaVideoFrameCallback = extern "C" fn(
    user_data: *mut c_void,
    track_id: u16,
    codec: u8,
    chroma: u8,
    frame_ptr: *const u8,
    frame_len: usize,
    aux_chroma_ptr: *const u8,
    aux_chroma_len: usize,
    width: u32,
    height: u32,
    is_keyframe: u8,
    frame_id: u32,
    host_encode_us: u32,
    network_transit_us: u32,
);

/// Decoupled hardware cursor callback (`NSCursor` / Win32 `SetCursor` / Flutter overlay).
///
/// Invoked on a session runtime thread. `user_data` is passed back from registration; `x` and
/// `y` are cursor coordinates; `visible` is `0` or `1`; `shape_hash` identifies the cursor
/// shape. When `has_shape` is `1`, `pixel_format` is `0 = Rgba8`, `1 = MonochromeAndXor` or
/// `2 = MaskedColor`, `width`/`height` are shape dimensions, `hotspot_x`/`hotspot_y` the hotspot
/// offsets, and `pixels_ptr`/`pixels_len` point to pixel bytes valid only during the call. When
/// `has_shape` is `0`, the shape fields are zero and `pixels_ptr` is null.
pub type PrismaCursorCallback = extern "C" fn(
    user_data: *mut c_void,
    surface_id: u64,
    x: i32,
    y: i32,
    visible: u8,
    shape_hash: u64,
    has_shape: u8,
    pixel_format: u8,
    width: u16,
    height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
    pixels_ptr: *const u8,
    pixels_len: usize,
);

/// Low-latency Opus / Lossless PCM audio callback.
///
/// Invoked on a session runtime thread; `data_ptr` is valid only during the call. `user_data`
/// is passed back from registration; `codec` is `0 = Opus` or `1 = PcmI16Lossless`; `sequence` is
/// the frame sequence number, `sample_rate_hz` the sample rate, `channels` the channel count,
/// and `frame_duration_us` the frame duration in microseconds. `generation` is zero for a
/// legacy sender and otherwise identifies the capture stream after client-core filtering.
pub type PrismaAudioCallback = extern "C" fn(
    user_data: *mut c_void,
    sequence: u32,
    codec: u8,
    sample_rate_hz: u32,
    channels: u8,
    frame_duration_us: u32,
    data_ptr: *const u8,
    data_len: usize,
    generation: u32,
);

/// Stored video callback and its opaque user data; absence of a registration is `None` in the
/// handle, so `func` is always non-null here.
#[derive(Clone, Copy)]
struct RegisteredVideoCb {
    /// Callback function pointer.
    func: PrismaVideoFrameCallback,
    /// Opaque embedder pointer stored as `usize` to keep the record `Send + Sync`.
    user_data: usize,
}

/// Stored cursor callback and its opaque user data; absence of a registration is `None` in the
/// handle, so `func` is always non-null here.
#[derive(Clone, Copy)]
struct RegisteredCursorCb {
    /// Callback function pointer.
    func: PrismaCursorCallback,
    /// Opaque embedder pointer stored as `usize` to keep the record `Send + Sync`.
    user_data: usize,
}

/// Stored audio callback and its opaque user data; absence of a registration is `None` in the
/// handle, so `func` is always non-null here.
#[derive(Clone, Copy)]
struct RegisteredAudioCb {
    /// Callback function pointer.
    func: PrismaAudioCallback,
    /// Opaque embedder pointer stored as `usize` to keep the record `Send + Sync`.
    user_data: usize,
}

/// Connection request JSON accepted by `prismadesk_client_connect_json`.
///
/// Serialized as an internally tagged object: `{"mode":"cluster", ...}` flattens
/// `ConnectOptions` alongside the tag and `{"mode":"direct_lan", ...}` does the same for
/// `DirectLanConnectOptions`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
enum FfiConnectRequest {
    /// Connect through the configured signaling/relay/STUN cluster.
    Cluster(ConnectOptions),
    /// Connect directly on the local network without a signaling server.
    DirectLan(DirectLanConnectOptions),
}

/// Thread-safe opaque client engine handle exposed over C ABI to Flutter `dart:ffi` and native
/// render bridges.
///
/// Created by [`prismadesk_client_create`] and released by [`prismadesk_client_destroy`]. The
/// handle owns its Tokio runtime, so the embedder does not need to provide one. Interior state is
/// protected by `parking_lot` locks and atomics, allowing UI, runtime and callback threads to
/// share it as long as the handle itself outlives every call.
pub struct PrismaClientHandle {
    /// Tokio runtime driving connect/probe/wake operations and session tasks (2 worker threads).
    runtime: Runtime,
    /// Client device id reported during signaling registration.
    device_id: String,
    /// Client device name reported during signaling registration; mirrors `device_id`.
    device_name: String,
    /// X25519 device identity generated when the handle is created.
    identity: DeviceIdentity,
    /// Configured signaling/STUN/relay cluster; required for cluster-mode connects.
    cluster: RwLock<Option<ServerClusterConfig>>,
    /// Clipboard policy applied to new sessions and kept in sync with the active session.
    clipboard_policy: RwLock<ClipboardPolicy>,
    /// Active session, if any; replaced on successful connect and cleared by disconnect.
    session: RwLock<Option<Arc<ClientSession>>>,
    /// Seamless RemoteApp window store shared with session callbacks.
    seamless: Arc<SeamlessStateStore>,
    /// FIFO queue of JSON-encoded UI events, capped at 1024 entries (oldest dropped first).
    ui_events: Arc<Mutex<VecDeque<String>>>,
    /// Registered video frame callback, if any.
    video_cb: Arc<RwLock<Option<RegisteredVideoCb>>>,
    /// Registered cursor callback, if any.
    cursor_cb: Arc<RwLock<Option<RegisteredCursorCb>>>,
    /// Registered audio callback, if any.
    audio_cb: Arc<RwLock<Option<RegisteredAudioCb>>>,
    /// Relaxed count of input events dispatched (single events and batch elements).
    input_events_dispatched: AtomicU64,
}

impl PrismaClientHandle {
    /// Serializes `ev` and appends it to the UI event queue, dropping the oldest entry when the
    /// queue is at its 1024-entry cap.
    fn push_ui_event(&self, ev: UiEvent) {
        if let Ok(json) = serde_json::to_string(&ev) {
            let mut q = self.ui_events.lock();
            if q.len() >= 1024 {
                q.pop_front();
            }
            q.push_back(json);
        }
    }

    /// Builds the session callback bundle bridging pipeline events to the registered C callbacks
    /// and pushing JSON UI events into the shared queue.
    ///
    /// The closures share the handle callback locks and event queue, so callbacks can be
    /// registered or replaced while a session is running. Codec, chroma, cursor pixel format and
    /// audio codec are mapped to the numeric IDs exposed by the C ABI.
    fn build_callbacks(&self) -> SessionCallbacks {
        let video_cb_ref = Arc::clone(&self.video_cb);
        let cursor_cb_ref = Arc::clone(&self.cursor_cb);
        let audio_cb_ref = Arc::clone(&self.audio_cb);
        let ui_events_ref = Arc::clone(&self.ui_events);

        SessionCallbacks {
            on_video_frame: Some(Arc::new(move |frame| {
                if let Some(reg) = *video_cb_ref.read() {
                    let codec_u8 = match frame.codec {
                        VideoCodec::Hevc => 0,
                        VideoCodec::Av1 => 1,
                        VideoCodec::H264 => 2,
                    };
                    let chroma_u8 = match frame.chroma {
                        ChromaFormat::Yuv444Native => 0,
                        ChromaFormat::Yuv444DualNv12 => 1,
                        ChromaFormat::Yuv420 => 2,
                        ChromaFormat::LosslessDirtyTile => 3,
                    };
                    let (aux_ptr, aux_len) = match &frame.aux_chroma_bitstream {
                        Some(b) if !b.is_empty() => (b.as_ptr(), b.len()),
                        _ => (ptr::null(), 0),
                    };
                    (reg.func)(
                        reg.user_data as *mut c_void,
                        frame.track_id,
                        codec_u8,
                        chroma_u8,
                        frame.primary_bitstream.as_ptr(),
                        frame.primary_bitstream.len(),
                        aux_ptr,
                        aux_len,
                        frame.width,
                        frame.height,
                        u8::from(frame.is_keyframe),
                        frame.frame_id,
                        frame.host_encode_us,
                        frame.network_transit_us,
                    );
                }
            })),
            on_cursor: Some(Arc::new(move |cursor| {
                if let Some(reg) = *cursor_cb_ref.read() {
                    let (has_shape, fmt, w, h, hx, hy, ptr_px, len_px) = match &cursor.shape {
                        Some(shape) => {
                            let fmt_u8 = match shape.format {
                                CursorPixelFormat::Rgba8 => 0,
                                CursorPixelFormat::MonochromeAndXor => 1,
                                CursorPixelFormat::MaskedColor => 2,
                            };
                            (
                                1u8,
                                fmt_u8,
                                shape.width,
                                shape.height,
                                shape.hotspot_x,
                                shape.hotspot_y,
                                shape.pixels.as_ptr(),
                                shape.pixels.len(),
                            )
                        }
                        None => (0u8, 0u8, 0u16, 0u16, 0u16, 0u16, ptr::null(), 0usize),
                    };
                    (reg.func)(
                        reg.user_data as *mut c_void,
                        cursor.surface_id,
                        cursor.x,
                        cursor.y,
                        u8::from(cursor.visible),
                        cursor.shape_hash,
                        has_shape,
                        fmt,
                        w,
                        h,
                        hx,
                        hy,
                        ptr_px,
                        len_px,
                    );
                }
            })),
            on_audio: Some(Arc::new(move |audio| {
                if let Some(reg) = *audio_cb_ref.read() {
                    let codec_u8 = match audio.codec {
                        AudioCodec::Opus => 0,
                        AudioCodec::PcmI16Lossless => 1,
                    };
                    (reg.func)(
                        reg.user_data as *mut c_void,
                        audio.sequence,
                        codec_u8,
                        audio.sample_rate_hz,
                        audio.channels,
                        audio.frame_duration_us,
                        audio.payload.as_ptr(),
                        audio.payload.len(),
                        audio.generation,
                    );
                }
            })),
            on_ui_event: Some(Arc::new(move |ev| {
                if let Ok(json) = serde_json::to_string(&ev) {
                    let mut q = ui_events_ref.lock();
                    if q.len() >= 1024 {
                        q.pop_front();
                    }
                    q.push_back(json);
                }
            })),
        }
    }

    /// Increments the dispatched-event counter and sends one input event to the active session.
    ///
    /// The counter is incremented even when no session is connected. Returns `PRISMA_OK` on
    /// success and `PRISMA_ERR_NOT_CONNECTED` when there is no session or the send fails.
    fn dispatch_input_event(&self, ev: InputEvent) -> i32 {
        self.input_events_dispatched.fetch_add(1, Ordering::Relaxed);
        let guard = self.session.read();
        if let Some(sess) = guard.as_ref() {
            match sess.send_input_event(ev) {
                Ok(()) => PRISMA_OK,
                Err(_) => PRISMA_ERR_NOT_CONNECTED,
            }
        } else {
            PRISMA_ERR_NOT_CONNECTED
        }
    }

    /// Returns the total number of input events dispatched through this handle.
    ///
    /// The count is relaxed, counts each element of a JSON batch individually, and includes
    /// attempts dropped because no session was connected.
    pub fn input_events_dispatched(&self) -> u64 {
        self.input_events_dispatched.load(Ordering::Relaxed)
    }
}

/// Borrows a NUL-terminated C string as UTF-8.
///
/// Returns `PRISMA_ERR_INVALID_UTF8` when `ptr` is null or not valid UTF-8. The returned slice
/// borrows from `ptr` and is valid only while the C string stays alive.
///
/// # Safety
///
/// `ptr` must be null or point to a valid NUL-terminated byte sequence that outlives `'a`.
unsafe fn read_c_str<'a>(ptr: *const c_char) -> Result<&'a str, i32> {
    if ptr.is_null() {
        return Err(PRISMA_ERR_INVALID_UTF8);
    }
    // SAFETY: null was checked above and the caller guarantees `ptr` is a valid NUL-terminated
    // string that outlives the returned `'a` borrow.
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .map_err(|_| PRISMA_ERR_INVALID_UTF8)
}

/// Converts an owned string into a heap C string, or null when the string contains an interior
/// NUL byte (`CString::new` fails). Ownership passes to the caller, who must release it with
/// `prismadesk_client_free_string`.
fn into_c_string_ptr(s: String) -> *mut c_char {
    match CString::new(s) {
        Ok(c) => c.into_raw(),
        Err(_) => ptr::null_mut(),
    }
}

/// Resolves the default identity directory for FFI handles.
///
/// Unit-test builds use a per-process temporary directory so tests never touch the user's real
/// identity store implicitly; production builds use [`identity_store::default_identity_dir`].
fn default_client_identity_dir() -> PathBuf {
    if cfg!(test) {
        return std::env::temp_dir().join(format!(
            "prismadesk-client-identity-unit-{}",
            std::process::id()
        ));
    }
    identity_store::default_identity_dir()
}

/// Builds a client engine handle for `dev_id`.
///
/// When `persisted` is true the protected identity for `dev_id` is loaded from `identity_dir`
/// (or the default directory) and created on first use; otherwise a fresh ephemeral identity is
/// generated. A corrupt or unreadable persisted identity returns an error without overwriting
/// the record.
fn build_client_handle(
    dev_id: String,
    persisted: bool,
    identity_dir: Option<&Path>,
) -> Result<*mut PrismaClientHandle, String> {
    let identity = if persisted {
        let dir = identity_dir
            .map(PathBuf::from)
            .unwrap_or_else(default_client_identity_dir);
        identity_store::load_or_create(&dir, "client", &dev_id).map_err(|err| err.to_string())?
    } else {
        DeviceIdentity::generate()
    };

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|err| format!("create tokio runtime: {err}"))?;

    let handle = PrismaClientHandle {
        runtime,
        device_name: dev_id.clone(),
        device_id: dev_id,
        identity,
        cluster: RwLock::new(None),
        clipboard_policy: RwLock::new(ClipboardPolicy::Bidirectional),
        session: RwLock::new(None),
        seamless: Arc::new(SeamlessStateStore::new()),
        ui_events: Arc::new(Mutex::new(VecDeque::with_capacity(128))),
        video_cb: Arc::new(RwLock::new(None)),
        cursor_cb: Arc::new(RwLock::new(None)),
        audio_cb: Arc::new(RwLock::new(None)),
        input_events_dispatched: AtomicU64::new(0),
    };

    Ok(Box::into_raw(Box::new(handle)))
}

/// Creates a new PrismaDesk client engine handle.
///
/// When `device_id` is null, blank, or not valid UTF-8, a random id of the form
/// `prisma-client-{8 hex digits}` is generated and the handle uses a fresh ephemeral X25519
/// identity; otherwise the trimmed value is used and copied to the device name as well, and the
/// handle loads (or creates on first use) the protected persistent identity for that device id.
/// The clipboard policy starts as `ClipboardPolicy::Bidirectional`, and a 2-worker Tokio runtime
/// is built.
///
/// Returns a heap-allocated handle owned by the caller that must be released with
/// [`prismadesk_client_destroy`], or `NULL` if the protected identity cannot be loaded or
/// created, or the Tokio runtime could not be created. Invalid records are not overwritten.
///
/// # Safety
///
/// `device_id` must be null or point to a valid NUL-terminated byte string for the duration of
/// the call.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_create(device_id: *const c_char) -> *mut PrismaClientHandle {
    let (dev_id, persisted) = if device_id.is_null() {
        (
            format!("prisma-client-{:08x}", rand::random::<u32>()),
            false,
        )
    } else {
        // SAFETY: `read_c_str` rejects null; a non-null pointer must be a valid NUL-terminated C
        // string for the duration of the call.
        match unsafe { read_c_str(device_id) } {
            Ok(s) if !s.trim().is_empty() => (s.trim().to_string(), true),
            _ => (
                format!("prisma-client-{:08x}", rand::random::<u32>()),
                false,
            ),
        }
    };

    match build_client_handle(dev_id, persisted, None) {
        Ok(handle) => handle,
        Err(err) => {
            // Store errors only name a category and path, never secret material.
            tracing::warn!(error = %err, "failed to create PrismaDesk client handle");
            ptr::null_mut()
        }
    }
}

/// Disconnects the active session and frees the client engine handle.
///
/// A null handle is a no-op. Otherwise the session is disconnected and the handle, including its
/// Tokio runtime, is dropped. When called from inside a Tokio runtime context, the drop is moved
/// to a freshly spawned thread and joined so that dropping a runtime does not panic across the
/// `extern "C"` boundary.
///
/// # Safety
///
/// `handle` must be null or a pointer returned by [`prismadesk_client_create`] that has not been
/// destroyed and is not in use by another thread. The pointer must not be used after this call.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_destroy(handle: *mut PrismaClientHandle) {
    if handle.is_null() {
        return;
    }
    // SAFETY: null was checked above; `handle` must be the pointer returned by `Box::into_raw` in
    // `prismadesk_client_create` and not yet destroyed.
    let mut boxed = unsafe { Box::from_raw(handle) };
    if let Some(sess) = boxed.session.get_mut().take() {
        sess.disconnect();
    }
    if tokio::runtime::Handle::try_current().is_ok() {
        // Avoid panicking across extern "C" if an embedder or async test calls destroy inside Tokio.
        let _ = std::thread::spawn(move || drop(boxed)).join();
    } else {
        drop(boxed);
    }
}

/// Frees a heap-allocated UTF-8 string returned by a string-returning `prismadesk_client_*` API.
///
/// Null is a no-op. Each returned string must be freed exactly once.
///
/// # Safety
///
/// `ptr` must be null or a pointer returned by this library (`into_c_string_ptr`) that has not
/// already been freed.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_free_string(ptr: *mut c_char) {
    if ptr.is_null() {
        return;
    }
    // SAFETY: null was checked above; `ptr` must come from `into_c_string_ptr` and not have been
    // freed yet.
    unsafe {
        let _ = CString::from_raw(ptr);
    }
}

/// Stores a parsed `ServerClusterConfig` (signaling endpoint, STUN/relay nodes, optional cluster
/// access key) for later cluster connects and NAT probes.
///
/// Replaces any previously stored configuration. Cluster-mode connects require a configuration
/// to have been stored first.
///
/// Returns `PRISMA_OK`, `PRISMA_ERR_NULL_HANDLE`, `PRISMA_ERR_INVALID_UTF8`, or
/// `PRISMA_ERR_JSON_PARSE` when the JSON is not a valid `ServerClusterConfig`.
///
/// # Safety
///
/// `handle` must be null or a valid live handle; `cluster_json` must be null or a valid
/// NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_configure_cluster(
    handle: *mut PrismaClientHandle,
    cluster_json: *const c_char,
) -> i32 {
    // SAFETY: `as_ref` returns `None` for null; a non-null `handle` must come from
    // `prismadesk_client_create` and stay valid until `prismadesk_client_destroy`.
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
    // SAFETY: `read_c_str` rejects null; a non-null pointer must be a valid NUL-terminated C string
    // for the duration of the call.
    let Ok(raw) = (unsafe { read_c_str(cluster_json) }) else {
        return PRISMA_ERR_INVALID_UTF8;
    };
    let Ok(cfg) = serde_json::from_str::<ServerClusterConfig>(raw) else {
        return PRISMA_ERR_JSON_PARSE;
    };
    *engine.cluster.write() = Some(cfg);
    PRISMA_OK
}

/// Probes the local NAT type, IPv6 status and reflexive candidates and returns the report as JSON.
///
/// Blocks the calling thread while `ClientSession::probe_cluster_nat` runs on the handle runtime
/// with the configured cluster (if any) and the handle device id. Must not be called from a
/// callback running on that runtime.
///
/// Returns a heap-allocated JSON string that the caller must free with
/// [`prismadesk_client_free_string`], or `NULL` for a null handle, probe failure, or JSON
/// serialization failure.
///
/// # Safety
///
/// `handle` must be null or a valid live handle.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_probe_nat_json(handle: *mut PrismaClientHandle) -> *mut c_char {
    // SAFETY: `as_ref` returns `None` for null; a non-null `handle` must come from
    // `prismadesk_client_create` and stay valid until `prismadesk_client_destroy`.
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return ptr::null_mut();
    };
    let cluster = engine.cluster.read().clone();
    let dev_id = engine.device_id.clone();
    let res = engine
        .runtime
        .block_on(async move { ClientSession::probe_cluster_nat(cluster.as_ref(), &dev_id).await });
    match res {
        Ok(report) => serde_json::to_string(&report)
            .map(into_c_string_ptr)
            .unwrap_or(ptr::null_mut()),
        Err(_) => ptr::null_mut(),
    }
}

/// Connects to a remote Host, replacing any previous session.
///
/// `connect_json` is a JSON object discriminated by `"mode"`: `"cluster"` carries
/// `ConnectOptions` and requires a configured cluster, `"direct_lan"` carries
/// `DirectLanConnectOptions`. Any existing session is disconnected and the Seamless window store
/// is cleared before connecting. The call blocks on the handle runtime until the connection is
/// established or fails; media and UI events arrive through registered callbacks and the UI
/// event queue. On success the stored clipboard policy is applied to the new session.
///
/// Returns `PRISMA_OK`, `PRISMA_ERR_NULL_HANDLE`, `PRISMA_ERR_INVALID_UTF8`,
/// `PRISMA_ERR_JSON_PARSE`, or `PRISMA_ERR_INTERNAL` when connecting fails (including cluster
/// mode with no configured cluster). A failed connect also enqueues a `UiEvent::Error` with
/// code `connect_failed`.
///
/// # Safety
///
/// `handle` must be null or a valid live handle; `connect_json` must be null or a valid
/// NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_connect_json(
    handle: *mut PrismaClientHandle,
    connect_json: *const c_char,
) -> i32 {
    // SAFETY: `as_ref` returns `None` for null; a non-null `handle` must come from
    // `prismadesk_client_create` and stay valid until `prismadesk_client_destroy`.
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
    // SAFETY: `read_c_str` rejects null; a non-null pointer must be a valid NUL-terminated C string
    // for the duration of the call.
    let Ok(raw) = (unsafe { read_c_str(connect_json) }) else {
        return PRISMA_ERR_INVALID_UTF8;
    };
    let Ok(req) = serde_json::from_str::<FfiConnectRequest>(raw) else {
        return PRISMA_ERR_JSON_PARSE;
    };

    if let Some(prev) = engine.session.write().take() {
        prev.disconnect();
    }
    engine.seamless.clear();

    let callbacks = engine.build_callbacks();
    let identity = engine.identity.clone();
    let device_id = engine.device_id.clone();
    let device_name = engine.device_name.clone();
    let seamless = Arc::clone(&engine.seamless);
    let cluster_opt = engine.cluster.read().clone();

    let result = engine.runtime.block_on(async move {
        match req {
            FfiConnectRequest::Cluster(opts) => {
                let cluster = cluster_opt.ok_or_else(|| {
                    crate::session::ClientError::Config(
                        "server cluster not configured before cluster connect".into(),
                    )
                })?;
                ClientSession::connect_via_cluster(
                    &cluster,
                    &identity,
                    &device_id,
                    &device_name,
                    opts,
                    seamless,
                    callbacks,
                )
                .await
            }
            FfiConnectRequest::DirectLan(opts) => {
                ClientSession::connect_direct_lan(&identity, &device_id, opts, seamless, callbacks)
                    .await
            }
        }
    });

    match result {
        Ok(sess) => {
            sess.set_clipboard_policy(*engine.clipboard_policy.read());
            *engine.session.write() = Some(sess);
            PRISMA_OK
        }
        Err(err) => {
            engine.push_ui_event(UiEvent::Error {
                code: "connect_failed".to_string(),
                message: err.to_string(),
            });
            PRISMA_ERR_INTERNAL
        }
    }
}

/// Disconnects the active remote session, if any, and clears the stored session handle.
///
/// Returns `PRISMA_OK` even when no session is connected, or `PRISMA_ERR_NULL_HANDLE` for a null
/// handle. The Seamless window store is left untouched until the next connect clears it.
///
/// # Safety
///
/// `handle` must be null or a valid live handle.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_disconnect(handle: *mut PrismaClientHandle) -> i32 {
    // SAFETY: `as_ref` returns `None` for null; a non-null `handle` must come from
    // `prismadesk_client_create` and stay valid until `prismadesk_client_destroy`.
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
    if let Some(sess) = engine.session.write().take() {
        sess.disconnect();
    }
    PRISMA_OK
}

/// Registers or clears the zero-copy video frame callback.
///
/// `cb` replaces any previous registration; `None` (C `NULL`) clears it while leaving the
/// session running. `user_data` is passed back verbatim to every invocation. The callback runs
/// on a session runtime thread and must not block for long; frame pointers are valid only during
/// the call.
///
/// Returns `PRISMA_OK`, or `PRISMA_ERR_NULL_HANDLE` for a null handle.
///
/// # Safety
///
/// `handle` must be null or a valid live handle; a non-null `cb` must be a valid function
/// pointer with C calling convention, and `user_data` must remain valid while registered.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_register_video_callback(
    handle: *mut PrismaClientHandle,
    cb: Option<PrismaVideoFrameCallback>,
    user_data: *mut c_void,
) -> i32 {
    // SAFETY: `as_ref` returns `None` for null; a non-null `handle` must come from
    // `prismadesk_client_create` and stay valid until `prismadesk_client_destroy`.
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
    *engine.video_cb.write() = cb.map(|func| RegisteredVideoCb {
        func,
        user_data: user_data as usize,
    });
    PRISMA_OK
}

/// Registers or clears the hardware cursor update callback.
///
/// `cb` replaces any previous registration; `None` (C `NULL`) clears it. `user_data` is passed
/// back verbatim to every invocation. The callback runs on a session runtime thread and must not
/// block for long; pixel pointers are valid only during the call.
///
/// Returns `PRISMA_OK`, or `PRISMA_ERR_NULL_HANDLE` for a null handle.
///
/// # Safety
///
/// `handle` must be null or a valid live handle; a non-null `cb` must be a valid function
/// pointer with C calling convention, and `user_data` must remain valid while registered.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_register_cursor_callback(
    handle: *mut PrismaClientHandle,
    cb: Option<PrismaCursorCallback>,
    user_data: *mut c_void,
) -> i32 {
    // SAFETY: `as_ref` returns `None` for null; a non-null `handle` must come from
    // `prismadesk_client_create` and stay valid until `prismadesk_client_destroy`.
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
    *engine.cursor_cb.write() = cb.map(|func| RegisteredCursorCb {
        func,
        user_data: user_data as usize,
    });
    PRISMA_OK
}

/// Registers or clears the low-latency audio callback.
///
/// `cb` replaces any previous registration; `None` (C `NULL`) clears it. `user_data` is passed
/// back verbatim to every invocation. The callback runs on a session runtime thread and must not
/// block for long; audio pointers are valid only during the call.
///
/// Returns `PRISMA_OK`, or `PRISMA_ERR_NULL_HANDLE` for a null handle.
///
/// # Safety
///
/// `handle` must be null or a valid live handle; a non-null `cb` must be a valid function
/// pointer with C calling convention, and `user_data` must remain valid while registered.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_register_audio_callback(
    handle: *mut PrismaClientHandle,
    cb: Option<PrismaAudioCallback>,
    user_data: *mut c_void,
) -> i32 {
    // SAFETY: `as_ref` returns `None` for null; a non-null `handle` must come from
    // `prismadesk_client_create` and stay valid until `prismadesk_client_destroy`.
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
    *engine.audio_cb.write() = cb.map(|func| RegisteredAudioCb {
        func,
        user_data: user_data as usize,
    });
    PRISMA_OK
}

/// Starts a 3-in-1 remote power-on plan asynchronously and streams progress into the UI event
/// queue.
///
/// `wake_plan_json` is parsed as a `WakeHostPlan`. A task is spawned on the handle runtime that
/// runs `WakeClient::execute_wake_plan_with_identity` with the configured cluster (if any), the
/// handle device id as requester and the handle's persisted X25519 identity, forwarding each
/// `WakeProgressEvent` as a JSON `UiEvent::WakeProgress` into the UI queue (1024-entry cap,
/// oldest dropped). Read events with [`prismadesk_client_poll_ui_event_json`]. Returns
/// immediately after spawning; plan failures are reported as queued progress events.
///
/// Returns `PRISMA_OK` once the task is spawned, `PRISMA_ERR_NULL_HANDLE`,
/// `PRISMA_ERR_INVALID_UTF8`, or `PRISMA_ERR_JSON_PARSE`.
///
/// # Safety
///
/// `handle` must be null or a valid live handle; `wake_plan_json` must be null or a valid
/// NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_trigger_wake_json(
    handle: *mut PrismaClientHandle,
    wake_plan_json: *const c_char,
) -> i32 {
    // SAFETY: `as_ref` returns `None` for null; a non-null `handle` must come from
    // `prismadesk_client_create` and stay valid until `prismadesk_client_destroy`.
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
    // SAFETY: `read_c_str` rejects null; a non-null pointer must be a valid NUL-terminated C string
    // for the duration of the call.
    let Ok(raw) = (unsafe { read_c_str(wake_plan_json) }) else {
        return PRISMA_ERR_INVALID_UTF8;
    };
    let Ok(plan) = serde_json::from_str::<WakeHostPlan>(raw) else {
        return PRISMA_ERR_JSON_PARSE;
    };

    let cluster = engine.cluster.read().clone();
    let requester_id = engine.device_id.clone();
    let identity = engine.identity.clone();
    let ui_events = Arc::clone(&engine.ui_events);

    engine.runtime.spawn(async move {
        let (tx, mut rx) = mpsc::unbounded_channel::<WakeProgressEvent>();
        let ui_events_fwd = Arc::clone(&ui_events);
        let fwd = tokio::spawn(async move {
            while let Some(progress) = rx.recv().await {
                if let Ok(json) = serde_json::to_string(&UiEvent::WakeProgress { progress }) {
                    let mut q = ui_events_fwd.lock();
                    if q.len() >= 1024 {
                        q.pop_front();
                    }
                    q.push_back(json);
                }
            }
        });

        let _ = WakeClient::execute_wake_plan_with_identity(
            cluster.as_ref(),
            &requester_id,
            &identity,
            &plan,
            Some(tx),
        )
        .await;
        let _ = fwd.await;
    });

    PRISMA_OK
}

/// Sends a 1-click OS power or session command to the connected Host.
///
/// `action_kind` selects the command: `0 = Shutdown`, `1 = Reboot`, `2 = Sleep`,
/// `3 = Hibernate`, `4 = LockWorkstation`, `5 = SendCtrlAltDel`. `force` is used as
/// `force != 0` by Shutdown and Reboot; `delay_secs` is used only by Shutdown and ignored by the
/// other actions.
///
/// Returns `PRISMA_OK`, `PRISMA_ERR_NULL_HANDLE`, `PRISMA_ERR_JSON_PARSE` for an unknown
/// `action_kind`, or `PRISMA_ERR_NOT_CONNECTED` when no session is connected or sending fails.
///
/// # Safety
///
/// `handle` must be null or a valid live handle.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_send_power_action(
    handle: *mut PrismaClientHandle,
    action_kind: u8,
    force: u8,
    delay_secs: u16,
) -> i32 {
    // SAFETY: `as_ref` returns `None` for null; a non-null `handle` must come from
    // `prismadesk_client_create` and stay valid until `prismadesk_client_destroy`.
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
    let cmd = match action_kind {
        0 => HostPowerCommand::Shutdown {
            force: force != 0,
            delay_secs,
        },
        1 => HostPowerCommand::Reboot { force: force != 0 },
        2 => HostPowerCommand::Sleep,
        3 => HostPowerCommand::Hibernate,
        4 => HostPowerCommand::LockWorkstation,
        5 => HostPowerCommand::SendCtrlAltDel,
        _ => return PRISMA_ERR_JSON_PARSE,
    };
    let guard = engine.session.read();
    match guard.as_ref() {
        Some(sess) => match sess.send_power_command(cmd) {
            Ok(()) => PRISMA_OK,
            Err(_) => PRISMA_ERR_NOT_CONNECTED,
        },
        None => PRISMA_ERR_NOT_CONNECTED,
    }
}

/// Dispatches a binary pointer input event without JSON encoding.
///
/// `kind` is `0 = MouseMoveAbsolute`, `1 = MouseMoveRelative`, `2 = MouseButton` or
/// `3 = MouseWheel`. Absolute moves use `surface_id`, `norm_x` and `norm_y` (normalized surface
/// coordinates); relative moves use `dx` and `dy`; button events use `surface_id`, `button`
/// (`0 = Left`, `1 = Right`, `2 = Middle`, `3 = Back`, any other value = `Forward`) and `pressed`
/// (`0`/non-zero); wheel events use `surface_id`, `wheel_dx`, `wheel_dy` and `pixel_precise`
/// (non-zero selects pixel-precise scrolling). A call that passes handle and argument validation
/// increments the dispatched input counter once, even when no session is connected.
///
/// Returns `PRISMA_OK`, `PRISMA_ERR_NULL_HANDLE`, `PRISMA_ERR_JSON_PARSE` for an invalid `kind`,
/// or `PRISMA_ERR_NOT_CONNECTED` when no session is connected or sending fails.
///
/// # Safety
///
/// `handle` must be null or a valid live handle.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_send_pointer(
    handle: *mut PrismaClientHandle,
    surface_id: u64,
    kind: u8,
    norm_x: f32,
    norm_y: f32,
    dx: i32,
    dy: i32,
    button: u8,
    pressed: u8,
    wheel_dx: f32,
    wheel_dy: f32,
    pixel_precise: u8,
) -> i32 {
    // SAFETY: `as_ref` returns `None` for null; a non-null `handle` must come from
    // `prismadesk_client_create` and stay valid until `prismadesk_client_destroy`.
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
    let ev = match kind {
        0 => InputEvent::MouseMoveAbsolute {
            surface_id,
            norm_x,
            norm_y,
        },
        1 => InputEvent::MouseMoveRelative { dx, dy },
        2 => {
            let btn = match button {
                0 => MouseButton::Left,
                1 => MouseButton::Right,
                2 => MouseButton::Middle,
                3 => MouseButton::Back,
                _ => MouseButton::Forward,
            };
            InputEvent::MouseButton {
                surface_id,
                button: btn,
                pressed: pressed != 0,
            }
        }
        3 => InputEvent::MouseWheel {
            surface_id,
            delta_x: wheel_dx,
            delta_y: wheel_dy,
            is_pixel_precise: pixel_precise != 0,
        },
        _ => return PRISMA_ERR_JSON_PARSE,
    };
    engine.dispatch_input_event(ev)
}

/// Dispatches a binary hardware keyboard event without JSON encoding.
///
/// `scancode` and `vk_code` are the hardware scan code and virtual-key code; `pressed` non-zero
/// means key-down and `is_extended` non-zero marks an extended key. A call with a valid handle
/// increments the dispatched input counter once, even when no session is connected.
///
/// Returns `PRISMA_OK`, `PRISMA_ERR_NULL_HANDLE`, or `PRISMA_ERR_NOT_CONNECTED` when no session
/// is connected or sending fails.
///
/// # Safety
///
/// `handle` must be null or a valid live handle.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_send_key(
    handle: *mut PrismaClientHandle,
    scancode: u16,
    vk_code: u16,
    pressed: u8,
    is_extended: u8,
) -> i32 {
    // SAFETY: `as_ref` returns `None` for null; a non-null `handle` must come from
    // `prismadesk_client_create` and stay valid until `prismadesk_client_destroy`.
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
    engine.dispatch_input_event(InputEvent::KeyboardKey {
        scancode,
        vk_code,
        pressed: pressed != 0,
        is_extended: is_extended != 0,
    })
}

/// Dispatches a binary multi-touch or stylus/pen event without JSON encoding.
///
/// `phase` is `0 = Down`, `1 = Move`, `2 = Up`, any other value = `Cancel`. When `is_stylus` is
/// non-zero a stylus event is sent using `surface_id`, `phase`, `norm_x`, `norm_y`, `pressure`,
/// `tilt_x`, `tilt_y`, `barrel_button` and `eraser` (non-zero means true) and `pointer_id` is
/// ignored; otherwise a touch-point event is sent using `surface_id`, `pointer_id`, `phase`,
/// `norm_x` and `norm_y` and the pen fields are ignored. A call with a valid handle increments
/// the dispatched input counter once, even when no session is connected.
///
/// Returns `PRISMA_OK`, `PRISMA_ERR_NULL_HANDLE`, or `PRISMA_ERR_NOT_CONNECTED` when no session
/// is connected or sending fails.
///
/// # Safety
///
/// `handle` must be null or a valid live handle.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_send_touch_pen(
    handle: *mut PrismaClientHandle,
    surface_id: u64,
    is_stylus: u8,
    pointer_id: u32,
    phase: u8,
    norm_x: f32,
    norm_y: f32,
    pressure: f32,
    tilt_x: f32,
    tilt_y: f32,
    barrel_button: u8,
    eraser: u8,
) -> i32 {
    // SAFETY: `as_ref` returns `None` for null; a non-null `handle` must come from
    // `prismadesk_client_create` and stay valid until `prismadesk_client_destroy`.
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
    let touch_phase = match phase {
        0 => TouchPhase::Down,
        1 => TouchPhase::Move,
        2 => TouchPhase::Up,
        _ => TouchPhase::Cancel,
    };
    let ev = if is_stylus != 0 {
        InputEvent::StylusPen {
            surface_id,
            phase: touch_phase,
            norm_x,
            norm_y,
            pressure,
            tilt_x,
            tilt_y,
            barrel_button: barrel_button != 0,
            eraser: eraser != 0,
        }
    } else {
        InputEvent::TouchPoint {
            surface_id,
            pointer_id,
            phase: touch_phase,
            norm_x,
            norm_y,
        }
    };
    engine.dispatch_input_event(ev)
}

/// Injects Unicode text through the input path (Windows Host uses Unicode key injection).
///
/// The UTF-8 string is copied and dispatched as a `UnicodeText` input event. A call with a valid
/// handle and valid UTF-8 increments the dispatched input counter once, even when no session is
/// connected.
///
/// Returns `PRISMA_OK`, `PRISMA_ERR_NULL_HANDLE`, `PRISMA_ERR_INVALID_UTF8`, or
/// `PRISMA_ERR_NOT_CONNECTED` when no session is connected or sending fails.
///
/// # Safety
///
/// `handle` must be null or a valid live handle; `utf8_text` must be null or a valid
/// NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_send_unicode(
    handle: *mut PrismaClientHandle,
    utf8_text: *const c_char,
) -> i32 {
    // SAFETY: `as_ref` returns `None` for null; a non-null `handle` must come from
    // `prismadesk_client_create` and stay valid until `prismadesk_client_destroy`.
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
    // SAFETY: `read_c_str` rejects null; a non-null pointer must be a valid NUL-terminated C string
    // for the duration of the call.
    let Ok(text) = (unsafe { read_c_str(utf8_text) }) else {
        return PRISMA_ERR_INVALID_UTF8;
    };
    engine.dispatch_input_event(InputEvent::UnicodeText {
        text: text.to_string(),
    })
}

/// Sends a batch of input events encoded as a JSON array of `InputEvent`.
///
/// The whole array is parsed before sending; `events.len()` is added to the dispatched input
/// counter even when no session is connected. The batch is forwarded to the active session as a
/// single batch.
///
/// Returns `PRISMA_OK`, `PRISMA_ERR_NULL_HANDLE`, `PRISMA_ERR_INVALID_UTF8`,
/// `PRISMA_ERR_JSON_PARSE`, or `PRISMA_ERR_NOT_CONNECTED` when no session is connected or sending
/// fails.
///
/// # Safety
///
/// `handle` must be null or a valid live handle; `batch_json` must be null or a valid
/// NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_send_input_batch_json(
    handle: *mut PrismaClientHandle,
    batch_json: *const c_char,
) -> i32 {
    // SAFETY: `as_ref` returns `None` for null; a non-null `handle` must come from
    // `prismadesk_client_create` and stay valid until `prismadesk_client_destroy`.
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
    // SAFETY: `read_c_str` rejects null; a non-null pointer must be a valid NUL-terminated C string
    // for the duration of the call.
    let Ok(raw) = (unsafe { read_c_str(batch_json) }) else {
        return PRISMA_ERR_INVALID_UTF8;
    };
    let Ok(events) = serde_json::from_str::<Vec<InputEvent>>(raw) else {
        return PRISMA_ERR_JSON_PARSE;
    };
    engine
        .input_events_dispatched
        .fetch_add(events.len() as u64, Ordering::Relaxed);
    let guard = engine.session.read();
    match guard.as_ref() {
        Some(sess) => match sess.send_input_batch(events) {
            Ok(()) => PRISMA_OK,
            Err(_) => PRISMA_ERR_NOT_CONNECTED,
        },
        None => PRISMA_ERR_NOT_CONNECTED,
    }
}

/// Sends a `VirtualDisplayCommand` JSON (create/resize/remove an IDD virtual display or toggle
/// the Host privacy black screen) to the connected Host.
///
/// The JSON is parsed as `VirtualDisplayCommand` before sending.
///
/// Returns `PRISMA_OK`, `PRISMA_ERR_NULL_HANDLE`, `PRISMA_ERR_INVALID_UTF8`,
/// `PRISMA_ERR_JSON_PARSE`, or `PRISMA_ERR_NOT_CONNECTED` when no session is connected or sending
/// fails.
///
/// # Safety
///
/// `handle` must be null or a valid live handle; `cmd_json` must be null or a valid
/// NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_virtual_display_json(
    handle: *mut PrismaClientHandle,
    cmd_json: *const c_char,
) -> i32 {
    // SAFETY: `as_ref` returns `None` for null; a non-null `handle` must come from
    // `prismadesk_client_create` and stay valid until `prismadesk_client_destroy`.
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
    // SAFETY: `read_c_str` rejects null; a non-null pointer must be a valid NUL-terminated C string
    // for the duration of the call.
    let Ok(raw) = (unsafe { read_c_str(cmd_json) }) else {
        return PRISMA_ERR_INVALID_UTF8;
    };
    let Ok(cmd) = serde_json::from_str::<VirtualDisplayCommand>(raw) else {
        return PRISMA_ERR_JSON_PARSE;
    };
    let guard = engine.session.read();
    match guard.as_ref() {
        Some(sess) => match sess.send_virtual_display(cmd) {
            Ok(()) => PRISMA_OK,
            Err(_) => PRISMA_ERR_NOT_CONNECTED,
        },
        None => PRISMA_ERR_NOT_CONNECTED,
    }
}

/// Sends a `SeamlessClientCommand` JSON (app catalog, launch, move/resize, focus or close) to
/// the connected Host.
///
/// The JSON is parsed as `SeamlessClientCommand` before sending.
///
/// Returns `PRISMA_OK`, `PRISMA_ERR_NULL_HANDLE`, `PRISMA_ERR_INVALID_UTF8`,
/// `PRISMA_ERR_JSON_PARSE`, or `PRISMA_ERR_NOT_CONNECTED` when no session is connected or sending
/// fails.
///
/// # Safety
///
/// `handle` must be null or a valid live handle; `cmd_json` must be null or a valid
/// NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_seamless_command_json(
    handle: *mut PrismaClientHandle,
    cmd_json: *const c_char,
) -> i32 {
    // SAFETY: `as_ref` returns `None` for null; a non-null `handle` must come from
    // `prismadesk_client_create` and stay valid until `prismadesk_client_destroy`.
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
    // SAFETY: `read_c_str` rejects null; a non-null pointer must be a valid NUL-terminated C string
    // for the duration of the call.
    let Ok(raw) = (unsafe { read_c_str(cmd_json) }) else {
        return PRISMA_ERR_INVALID_UTF8;
    };
    let Ok(cmd) = serde_json::from_str::<SeamlessClientCommand>(raw) else {
        return PRISMA_ERR_JSON_PARSE;
    };
    let guard = engine.session.read();
    match guard.as_ref() {
        Some(sess) => match sess.send_seamless_command(cmd) {
            Ok(()) => PRISMA_OK,
            Err(_) => PRISMA_ERR_NOT_CONNECTED,
        },
        None => PRISMA_ERR_NOT_CONNECTED,
    }
}

/// Returns the current Seamless RemoteApp window tree snapshot as JSON.
///
/// The caller owns the returned string and must free it with [`prismadesk_client_free_string`].
/// Returns `NULL` for a null handle or if JSON serialization fails.
///
/// # Safety
///
/// `handle` must be null or a valid live handle.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_get_seamless_windows_json(
    handle: *mut PrismaClientHandle,
) -> *mut c_char {
    // SAFETY: `as_ref` returns `None` for null; a non-null `handle` must come from
    // `prismadesk_client_create` and stay valid until `prismadesk_client_destroy`.
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return ptr::null_mut();
    };
    let windows = engine.seamless.snapshot_windows();
    serde_json::to_string(&windows)
        .map(into_c_string_ptr)
        .unwrap_or(ptr::null_mut())
}

/// Returns a live `SessionStats` snapshot as JSON.
///
/// With no connected session, returns a default `SessionStats` whose state is `Disconnected`.
/// The caller owns the returned string and must free it with [`prismadesk_client_free_string`];
/// returns `NULL` for a null handle or if JSON serialization fails.
///
/// # Safety
///
/// `handle` must be null or a valid live handle.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_get_stats_json(
    handle: *mut PrismaClientHandle,
) -> *mut c_char {
    // SAFETY: `as_ref` returns `None` for null; a non-null `handle` must come from
    // `prismadesk_client_create` and stay valid until `prismadesk_client_destroy`.
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return ptr::null_mut();
    };
    let stats = match engine.session.read().as_ref() {
        Some(sess) => sess.stats(),
        None => SessionStats {
            state: SessionConnectionState::Disconnected,
            ..SessionStats::default()
        },
    };
    serde_json::to_string(&stats)
        .map(into_c_string_ptr)
        .unwrap_or(ptr::null_mut())
}

/// Pops the oldest queued UI event JSON from the handle FIFO queue.
///
/// Events include connection errors and asynchronous wake progress. The queue holds at most 1024
/// events and drops the oldest when full. Returns `NULL` when the handle is null or the queue is
/// empty. A returned string must be freed with [`prismadesk_client_free_string`].
///
/// # Safety
///
/// `handle` must be null or a valid live handle.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_poll_ui_event_json(
    handle: *mut PrismaClientHandle,
) -> *mut c_char {
    // SAFETY: `as_ref` returns `None` for null; a non-null `handle` must come from
    // `prismadesk_client_create` and stay valid until `prismadesk_client_destroy`.
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return ptr::null_mut();
    };
    let next = engine.ui_events.lock().pop_front();
    match next {
        Some(json) => into_c_string_ptr(json),
        None => ptr::null_mut(),
    }
}

/// Sets the client's asymmetric clipboard security policy.
///
/// `policy` maps as `0 = Disabled`, `1 = ClientToHostOnly`, `2 = ExplicitPullFromHost`,
/// `3 = Bidirectional`. The value is stored on the handle for future connections and applied
/// immediately to the active session, if any.
///
/// Returns `PRISMA_OK`, `PRISMA_ERR_NULL_HANDLE`, or `PRISMA_ERR_JSON_PARSE` for a policy value
/// above 3.
///
/// # Safety
///
/// `handle` must be null or a valid live handle.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_set_clipboard_policy(
    handle: *mut PrismaClientHandle,
    policy: u8,
) -> i32 {
    // SAFETY: `as_ref` returns `None` for null; a non-null `handle` must come from
    // `prismadesk_client_create` and stay valid until `prismadesk_client_destroy`.
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
    let mapped = match policy {
        0 => ClipboardPolicy::Disabled,
        1 => ClipboardPolicy::ClientToHostOnly,
        2 => ClipboardPolicy::ExplicitPullFromHost,
        3 => ClipboardPolicy::Bidirectional,
        _ => return PRISMA_ERR_JSON_PARSE,
    };
    *engine.clipboard_policy.write() = mapped;
    if let Some(sess) = engine.session.read().as_ref() {
        sess.set_clipboard_policy(mapped);
    }
    PRISMA_OK
}

/// Sends a UTF-8 plain-text clipboard payload to the connected Host.
///
/// The text is copied into `ClipboardPayload::PlainText`. Rejects the call with
/// `PRISMA_ERR_INTERNAL` when the stored clipboard policy is `Disabled` or when the UTF-8 byte
/// length exceeds the 8 MiB client cap (`MAX_CLIPBOARD_PAYLOAD_BYTES`).
///
/// Returns `PRISMA_OK`, `PRISMA_ERR_NULL_HANDLE`, `PRISMA_ERR_INVALID_UTF8`,
/// `PRISMA_ERR_NOT_CONNECTED` when no session is connected or the session reports
/// `ClientError::Disconnected`, or `PRISMA_ERR_INTERNAL` for the policy/size rejection and any
/// other session error.
///
/// # Safety
///
/// `handle` must be null or a valid live handle; `utf8_text` must be null or a valid
/// NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_send_clipboard_text(
    handle: *mut PrismaClientHandle,
    utf8_text: *const c_char,
) -> i32 {
    // SAFETY: `as_ref` returns `None` for null; a non-null `handle` must come from
    // `prismadesk_client_create` and stay valid until `prismadesk_client_destroy`.
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
    // SAFETY: `read_c_str` rejects null; a non-null pointer must be a valid NUL-terminated C string
    // for the duration of the call.
    let Ok(text) = (unsafe { read_c_str(utf8_text) }) else {
        return PRISMA_ERR_INVALID_UTF8;
    };
    if *engine.clipboard_policy.read() == ClipboardPolicy::Disabled
        || text.len() > MAX_CLIPBOARD_PAYLOAD_BYTES
    {
        return PRISMA_ERR_INTERNAL;
    }
    let guard = engine.session.read();
    match guard.as_ref() {
        Some(sess) => match sess.send_clipboard(ClipboardPayload::PlainText(text.to_string())) {
            Ok(()) => PRISMA_OK,
            Err(crate::session::ClientError::Disconnected) => PRISMA_ERR_NOT_CONNECTED,
            Err(_) => PRISMA_ERR_INTERNAL,
        },
        None => PRISMA_ERR_NOT_CONNECTED,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prismadesk_proto::{WakeMethod, WakeStage};

    fn temp_identity_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "prismadesk-ffi-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp identity dir");
        dir
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[cfg(windows)]
    const PROTECTED_PREFIX: &str = "dpapi:v1:";
    #[cfg(not(windows))]
    const PROTECTED_PREFIX: &str = "file:v1:";

    #[test]
    fn f02_ffi_handle_rebuild_reuses_persisted_identity() {
        let dir = temp_identity_dir("rebuild");
        let first = build_client_handle("f02-ffi-unit".to_string(), true, Some(&dir))
            .expect("first handle");
        assert!(!first.is_null());
        let pk1 = unsafe { (*first).identity.public_bytes() };
        let secret1 = unsafe { (*first).identity.secret_bytes() };
        let path = identity_store::identity_path(&dir, "client", "f02-ffi-unit");
        let raw = std::fs::read_to_string(&path).expect("identity record");
        #[cfg(windows)]
        assert!(!raw.contains(&hex(&secret1)));
        #[cfg(not(windows))]
        assert!(raw.contains(&format!("{PROTECTED_PREFIX}{}", hex(&secret1))));
        assert!(raw.contains(PROTECTED_PREFIX));
        prismadesk_client_destroy(first);

        let second = build_client_handle("f02-ffi-unit".to_string(), true, Some(&dir))
            .expect("rebuilt handle");
        let pk2 = unsafe { (*second).identity.public_bytes() };
        prismadesk_client_destroy(second);
        assert_eq!(
            pk1, pk2,
            "rebuilt FFI handle must reuse the persisted client identity"
        );

        // Corrupt store: handle creation fails closed, without replacing or overwriting the file.
        std::fs::write(&path, "garbage").expect("corrupt record");
        let err = build_client_handle("f02-ffi-unit".to_string(), true, Some(&dir))
            .expect_err("corrupt identity must fail");
        assert!(!err.contains(&hex(&secret1)));
        assert_eq!(
            std::fs::read_to_string(&path).expect("retained corrupt record"),
            "garbage"
        );

        // Replacing the identity requires explicit confirmation.
        let err = match identity_store::rotate(&dir, "client", "f02-ffi-unit", false) {
            Ok(_) => panic!("unconfirmed rotation must be rejected"),
            Err(err) => err,
        };
        assert_eq!(
            err,
            identity_store::IdentityStoreError::ConfirmationRequired
        );
        identity_store::rotate(&dir, "client", "f02-ffi-unit", true).expect("confirmed rotation");
        let rotated = build_client_handle("f02-ffi-unit".to_string(), true, Some(&dir))
            .expect("rotated handle");
        let pk3 = unsafe { (*rotated).identity.public_bytes() };
        prismadesk_client_destroy(rotated);
        assert_ne!(pk3, pk1, "confirmed rotation must produce a fresh identity");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Spawns a mock signaling server that registers into one in-memory `PeerRegistry` and
    /// reports each accepted `Register` frame's `(device_id, public_key_x25519)`.
    fn start_mock_registry_server(
        stages: &'static [WakeStage],
    ) -> (
        std::net::SocketAddr,
        std::sync::mpsc::Receiver<(String, [u8; 32])>,
        std::thread::JoinHandle<()>,
    ) {
        use prismadesk_net::{read_maybe_encrypted_signaling_frame, write_signaling_frame_auto};
        use prismadesk_proto::SignalingMessage;
        use prismadesk_serverd::signaling::{PeerRegistry, RegisteredPeer};

        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = std_listener.local_addr().expect("addr");
        std_listener.set_nonblocking(true).expect("nonblocking");
        let (pubkey_tx, pubkey_rx) = std::sync::mpsc::channel();
        let join = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("mock runtime");
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(std_listener).expect("listener");
                let registry = PeerRegistry::new(None);
                for (index, &stage) in stages.iter().enumerate() {
                    let index = index as u64;
                    let Ok(Ok((mut stream, peer_addr))) =
                        tokio::time::timeout(std::time::Duration::from_secs(10), listener.accept())
                            .await
                    else {
                        return;
                    };
                    let Ok(SignalingMessage::Register {
                        device_id,
                        device_name,
                        role,
                        public_key_x25519,
                        nat_type,
                        candidates,
                        host_mac_addrs,
                        ..
                    }) = read_maybe_encrypted_signaling_frame(&mut stream, None).await
                    else {
                        return;
                    };
                    let (tx, _rx) = mpsc::channel::<SignalingMessage>(4);
                    let peer = RegisteredPeer {
                        conn_id: index + 1,
                        device_id: device_id.clone(),
                        device_name,
                        role,
                        public_key_x25519,
                        observed_addr: peer_addr,
                        nat_type,
                        candidates,
                        host_mac_addrs,
                        last_heartbeat: std::time::Instant::now(),
                        last_heartbeat_unix_ms: 1,
                        tx,
                    };
                    let registered = registry.try_register(peer).is_ok();
                    let ack = SignalingMessage::RegisterAck {
                        ok: registered,
                        observed_ip: peer_addr,
                        message: if registered {
                            "registered".to_string()
                        } else {
                            "device_id already registered by another identity key".to_string()
                        },
                    };
                    if write_signaling_frame_auto(&mut stream, &ack, None)
                        .await
                        .is_err()
                    {
                        return;
                    }
                    let _ = pubkey_tx.send((device_id.clone(), public_key_x25519));
                    if registered {
                        if let Ok(Ok(SignalingMessage::WakeHostRequest { .. })) =
                            tokio::time::timeout(
                                std::time::Duration::from_secs(5),
                                read_maybe_encrypted_signaling_frame(&mut stream, None),
                            )
                            .await
                        {
                            if index == 0 {
                                // Keep the first connection open. A second TCP connection
                                // here would evict it on a real signaling server.
                                assert!(
                                    tokio::time::timeout(
                                        std::time::Duration::from_millis(150),
                                        listener.accept()
                                    )
                                    .await
                                    .is_err(),
                                    "overlapping wake registrations"
                                );
                            }
                            let _ = write_signaling_frame_auto(
                                &mut stream,
                                &SignalingMessage::WakeProgressReport {
                                    request_id: 9 + index,
                                    target_device_id: "host-rtx5070ti".to_string(),
                                    stage,
                                    detail: "mock wake progress".to_string(),
                                },
                                None,
                            )
                            .await;
                        }
                    }
                    registry.unregister(&device_id, index + 1);
                }
            });
        });
        (addr, pubkey_rx, join)
    }

    fn trigger_wake_and_wait(handle: *mut PrismaClientHandle, plan_json: &CString) -> Vec<String> {
        assert_eq!(
            prismadesk_client_trigger_wake_json(handle, plan_json.as_ptr()),
            PRISMA_OK
        );
        wait_for_wake(handle)
    }

    fn wait_for_wake(handle: *mut PrismaClientHandle) -> Vec<String> {
        let mut events = Vec::new();
        for _ in 0..300 {
            let ev_ptr = prismadesk_client_poll_ui_event_json(handle);
            if !ev_ptr.is_null() {
                let text = unsafe { CStr::from_ptr(ev_ptr) }
                    .to_str()
                    .unwrap_or_default()
                    .to_string();
                prismadesk_client_free_string(ev_ptr);
                let done = text.contains("HostServiceOnline") || text.contains("Failed");
                events.push(text);
                if done {
                    return events;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        events
    }

    fn wake_fixture(
        addr: std::net::SocketAddr,
    ) -> (
        std::net::UdpSocket,
        CString,
        impl Fn(*mut PrismaClientHandle),
    ) {
        let wol_listener = std::net::UdpSocket::bind("127.0.0.1:0").expect("wol socket");
        let wol_port = wol_listener.local_addr().expect("wol addr").port();
        let plan_json = CString::new(
            serde_json::to_string(&WakeHostPlan {
                target_device_id: "host-rtx5070ti".to_string(),
                methods: vec![WakeMethod::LanWakeBuddy {
                    buddy_device_id: "openwrt-buddy".to_string(),
                    target_mac: [0xAA, 0xBB, 0xCC, 0x11, 0x22, 0x33],
                    broadcast_ip: "127.0.0.1".to_string(),
                    wol_port,
                }],
                server_listen_secs: 1,
            })
            .expect("plan json"),
        )
        .expect("cstring");

        let configure = move |handle: *mut PrismaClientHandle| {
            let cluster = ServerClusterConfig {
                signaling_endpoint: addr.to_string(),
                stun_primary: "127.0.0.1:21117".to_string(),
                stun_secondary: "127.0.0.1:21118".to_string(),
                relay_nodes: vec![],
                cluster_access_key: None,
            };
            let cluster_json = CString::new(serde_json::to_string(&cluster).expect("cluster json"))
                .expect("cstring");
            assert_eq!(
                prismadesk_client_configure_cluster(handle, cluster_json.as_ptr()),
                PRISMA_OK
            );
        };

        (wol_listener, plan_json, configure)
    }

    #[test]
    fn f02_ffi_concurrent_wakes_finish_and_interrupted_progress_fails() {
        let dir = temp_identity_dir("concurrent-wake");
        let (addr, _pubkeys, join) = start_mock_registry_server(&[
            WakeStage::HostServiceOnline,
            WakeStage::HostServiceOnline,
            // The last stream ends after a nonterminal report.
            WakeStage::MagicPacketSent,
        ]);
        let (_wol_listener, plan, configure) = wake_fixture(addr);
        let handles = [(); 2].map(|()| {
            let handle =
                build_client_handle("ffi-parallel".to_string(), true, Some(&dir)).expect("handle");
            configure(handle);
            handle
        });
        // Both calls return immediately on separate FFI runtimes, before either result.
        for handle in handles {
            assert_eq!(
                prismadesk_client_trigger_wake_json(handle, plan.as_ptr()),
                PRISMA_OK
            );
        }
        for handle in handles {
            let events = wait_for_wake(handle);
            assert!(
                events
                    .last()
                    .is_some_and(|event| event.contains("HostServiceOnline"))
            );
        }
        let interrupted = trigger_wake_and_wait(handles[0], &plan);
        assert!(interrupted.last().is_some_and(|event| {
            event.contains("Failed")
                && event.contains("wake progress stream failed")
                && event.contains("\"request_id\":11")
        }));
        for handle in handles {
            prismadesk_client_destroy(handle);
        }
        join.join().expect("mock server thread");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn f02_ffi_rebuilt_handle_wakes_twice_with_same_identity() {
        let dir = temp_identity_dir("wake");
        let (addr, pubkeys, join) = start_mock_registry_server(&[WakeStage::HostServiceOnline; 2]);
        let (wol_listener, plan_json, configure) = wake_fixture(addr);
        let first = build_client_handle("ffi-wake-device".to_string(), true, Some(&dir))
            .expect("first handle");
        let first_public = unsafe { (*first).identity.public_bytes() };
        configure(first);
        let events1 = trigger_wake_and_wait(first, &plan_json);
        assert!(
            events1
                .iter()
                .any(|event| event.contains("HostServiceOnline")),
            "first FFI wake must complete: {events1:?}"
        );
        prismadesk_client_destroy(first);

        let second = build_client_handle("ffi-wake-device".to_string(), true, Some(&dir))
            .expect("rebuilt handle");
        assert_eq!(unsafe { (*second).identity.public_bytes() }, first_public);
        configure(second);
        let events2 = trigger_wake_and_wait(second, &plan_json);
        assert!(
            events2
                .iter()
                .any(|event| event.contains("HostServiceOnline")),
            "second FFI wake after handle rebuild must complete: {events2:?}"
        );
        prismadesk_client_destroy(second);

        let captured_first = pubkeys
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("first registration");
        let captured_second = pubkeys
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("second registration");
        assert_eq!(captured_first.0, "ffi-wake-device-wake");
        assert_eq!(captured_second.0, "ffi-wake-device-wake");
        assert_eq!(captured_first.1, first_public);
        assert_eq!(
            captured_second.1, first_public,
            "rebuilt FFI handle must wake with the same identity key"
        );
        join.join().expect("mock server thread");
        drop(wol_listener);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
