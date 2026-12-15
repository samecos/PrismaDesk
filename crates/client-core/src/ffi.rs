use std::collections::VecDeque;
use std::ffi::{CStr, CString, c_char, c_void};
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
use crate::wake_client::{WakeClient, WakeHostPlan, WakeProgressEvent};

/// C-ABI return codes.
pub const PRISMA_OK: i32 = 0;
pub const PRISMA_ERR_NULL_HANDLE: i32 = -1;
pub const PRISMA_ERR_INVALID_UTF8: i32 = -2;
pub const PRISMA_ERR_JSON_PARSE: i32 = -3;
pub const PRISMA_ERR_NOT_CONNECTED: i32 = -4;
pub const PRISMA_ERR_INTERNAL: i32 = -5;

/// Zero-copy native GPU video frame callback (VideoToolbox / D3D11VA / MediaCodec).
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

/// 0ms decoupled hardware cursor callback (`NSCursor` / Win32 `SetCursor` / Flutter overlay).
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
pub type PrismaAudioCallback = extern "C" fn(
    user_data: *mut c_void,
    sequence: u32,
    codec: u8,
    sample_rate_hz: u32,
    channels: u8,
    frame_duration_us: u32,
    data_ptr: *const u8,
    data_len: usize,
);

#[derive(Clone, Copy)]
struct RegisteredVideoCb {
    func: PrismaVideoFrameCallback,
    user_data: usize,
}

#[derive(Clone, Copy)]
struct RegisteredCursorCb {
    func: PrismaCursorCallback,
    user_data: usize,
}

#[derive(Clone, Copy)]
struct RegisteredAudioCb {
    func: PrismaAudioCallback,
    user_data: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
enum FfiConnectRequest {
    Cluster(ConnectOptions),
    DirectLan(DirectLanConnectOptions),
}

/// Thread-safe opaque client engine handle exposed over C-ABI to Flutter `dart:ffi` and native render bridges.
pub struct PrismaClientHandle {
    runtime: Runtime,
    device_id: String,
    device_name: String,
    identity: DeviceIdentity,
    cluster: RwLock<Option<ServerClusterConfig>>,
    clipboard_policy: RwLock<ClipboardPolicy>,
    session: RwLock<Option<Arc<ClientSession>>>,
    seamless: Arc<SeamlessStateStore>,
    ui_events: Arc<Mutex<VecDeque<String>>>,
    video_cb: Arc<RwLock<Option<RegisteredVideoCb>>>,
    cursor_cb: Arc<RwLock<Option<RegisteredCursorCb>>>,
    audio_cb: Arc<RwLock<Option<RegisteredAudioCb>>>,
    input_events_dispatched: AtomicU64,
}

impl PrismaClientHandle {
    fn push_ui_event(&self, ev: UiEvent) {
        if let Ok(json) = serde_json::to_string(&ev) {
            let mut q = self.ui_events.lock();
            if q.len() >= 1024 {
                q.pop_front();
            }
            q.push_back(json);
        }
    }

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

    pub fn input_events_dispatched(&self) -> u64 {
        self.input_events_dispatched.load(Ordering::Relaxed)
    }
}

unsafe fn read_c_str<'a>(ptr: *const c_char) -> Result<&'a str, i32> {
    if ptr.is_null() {
        return Err(PRISMA_ERR_INVALID_UTF8);
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .map_err(|_| PRISMA_ERR_INVALID_UTF8)
}

fn into_c_string_ptr(s: String) -> *mut c_char {
    match CString::new(s) {
        Ok(c) => c.into_raw(),
        Err(_) => ptr::null_mut(),
    }
}

/// Initializes a new PrismaDesk Client Engine handle.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_create(device_id: *const c_char) -> *mut PrismaClientHandle {
    let dev_id = if device_id.is_null() {
        format!("prisma-client-{:08x}", rand::random::<u32>())
    } else {
        match unsafe { read_c_str(device_id) } {
            Ok(s) if !s.trim().is_empty() => s.trim().to_string(),
            _ => format!("prisma-client-{:08x}", rand::random::<u32>()),
        }
    };

    let Ok(runtime) = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    else {
        return ptr::null_mut();
    };

    let handle = PrismaClientHandle {
        runtime,
        device_name: dev_id.clone(),
        device_id: dev_id,
        identity: DeviceIdentity::generate(),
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

    Box::into_raw(Box::new(handle))
}

/// Gracefully shuts down active sessions and frees the PrismaDesk Client Engine handle.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_destroy(handle: *mut PrismaClientHandle) {
    if handle.is_null() {
        return;
    }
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

/// Frees a heap-allocated UTF-8 JSON string returned by any `prismadesk_client_*_json` API.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_free_string(ptr: *mut c_char) {
    if ptr.is_null() {
        return;
    }
    unsafe {
        let _ = CString::from_raw(ptr);
    }
}

/// Configures self-hosted `ServerClusterConfig` JSON (Signaling, Dual-Port STUN, Relay nodes, Cluster Key).
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_configure_cluster(
    handle: *mut PrismaClientHandle,
    cluster_json: *const c_char,
) -> i32 {
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
    let Ok(raw) = (unsafe { read_c_str(cluster_json) }) else {
        return PRISMA_ERR_INVALID_UTF8;
    };
    let Ok(cfg) = serde_json::from_str::<ServerClusterConfig>(raw) else {
        return PRISMA_ERR_JSON_PARSE;
    };
    *engine.cluster.write() = Some(cfg);
    PRISMA_OK
}

/// Probes local NAT type, IPv6 status, and reflexive candidates, returning JSON string (free with `prismadesk_client_free_string`).
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_probe_nat_json(handle: *mut PrismaClientHandle) -> *mut c_char {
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

/// Connects to a remote Windows Host asynchronously (supports `"mode": "cluster"` and `"mode": "direct_lan"`).
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_connect_json(
    handle: *mut PrismaClientHandle,
    connect_json: *const c_char,
) -> i32 {
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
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

/// Disconnects any active remote session.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_disconnect(handle: *mut PrismaClientHandle) -> i32 {
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
    if let Some(sess) = engine.session.write().take() {
        sess.disconnect();
    }
    PRISMA_OK
}

/// Registers the zero-copy native GPU video frame callback.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_register_video_callback(
    handle: *mut PrismaClientHandle,
    cb: Option<PrismaVideoFrameCallback>,
    user_data: *mut c_void,
) -> i32 {
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
    *engine.video_cb.write() = cb.map(|func| RegisteredVideoCb {
        func,
        user_data: user_data as usize,
    });
    PRISMA_OK
}

/// Registers the 0ms hardware cursor update callback.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_register_cursor_callback(
    handle: *mut PrismaClientHandle,
    cb: Option<PrismaCursorCallback>,
    user_data: *mut c_void,
) -> i32 {
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
    *engine.cursor_cb.write() = cb.map(|func| RegisteredCursorCb {
        func,
        user_data: user_data as usize,
    });
    PRISMA_OK
}

/// Registers the low-latency Opus / Lossless PCM audio callback.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_register_audio_callback(
    handle: *mut PrismaClientHandle,
    cb: Option<PrismaAudioCallback>,
    user_data: *mut c_void,
) -> i32 {
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
    *engine.audio_cb.write() = cb.map(|func| RegisteredAudioCb {
        func,
        user_data: user_data as usize,
    });
    PRISMA_OK
}

/// Triggers the 3-in-1 Cold-Boot Remote Power-On plan asynchronously and streams `WakeProgress` events to UI queue.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_trigger_wake_json(
    handle: *mut PrismaClientHandle,
    wake_plan_json: *const c_char,
) -> i32 {
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
    let Ok(raw) = (unsafe { read_c_str(wake_plan_json) }) else {
        return PRISMA_ERR_INVALID_UTF8;
    };
    let Ok(plan) = serde_json::from_str::<WakeHostPlan>(raw) else {
        return PRISMA_ERR_JSON_PARSE;
    };

    let cluster = engine.cluster.read().clone();
    let requester_id = engine.device_id.clone();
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

        let _ = WakeClient::execute_wake_plan(cluster.as_ref(), &requester_id, &plan, Some(tx))
            .await;
        let _ = fwd.await;
    });

    PRISMA_OK
}

/// Sends a 1-click OS Power / Session 0 command to the connected Windows Host:
/// `action_kind`: `0=Shutdown, 1=Reboot, 2=Sleep, 3=Hibernate, 4=LockWorkstation, 5=SendCtrlAltDel`.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_send_power_action(
    handle: *mut PrismaClientHandle,
    action_kind: u8,
    force: u8,
    delay_secs: u16,
) -> i32 {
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

/// Zero-JSON ultra-low-latency binary pointer input FFI:
/// `kind`: `0=MouseMoveAbsolute`, `1=MouseMoveRelative`, `2=MouseButton`, `3=MouseWheel`.
/// `button`: `0=Left, 1=Right, 2=Middle, 3=Back, 4=Forward`.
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

/// Zero-JSON ultra-low-latency hardware scancode keyboard FFI.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_send_key(
    handle: *mut PrismaClientHandle,
    scancode: u16,
    vk_code: u16,
    pressed: u8,
    is_extended: u8,
) -> i32 {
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

/// Zero-JSON multi-touch & Apple Pencil / Stylus pressure + tilt FFI.
/// `phase`: `0=Down, 1=Move, 2=Up, 3=Cancel`.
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

/// Direct Unicode IME text injection FFI (`KEYEVENTF_UNICODE` on Windows Host).
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_send_unicode(
    handle: *mut PrismaClientHandle,
    utf8_text: *const c_char,
) -> i32 {
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
    let Ok(text) = (unsafe { read_c_str(utf8_text) }) else {
        return PRISMA_ERR_INVALID_UTF8;
    };
    engine.dispatch_input_event(InputEvent::UnicodeText {
        text: text.to_string(),
    })
}

/// Sends a batch of `InputEvent` encoded as JSON array.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_send_input_batch_json(
    handle: *mut PrismaClientHandle,
    batch_json: *const c_char,
) -> i32 {
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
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

/// Sends a `VirtualDisplayCommand` JSON (Create/Resize/Remove IDD virtual display or toggle Host privacy black screen).
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_virtual_display_json(
    handle: *mut PrismaClientHandle,
    cmd_json: *const c_char,
) -> i32 {
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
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

/// Sends a `SeamlessClientCommand` JSON (RequestAppCatalog, LaunchApp, MoveOrResizeWindow, Focus/Close).
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_seamless_command_json(
    handle: *mut PrismaClientHandle,
    cmd_json: *const c_char,
) -> i32 {
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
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

/// Returns current Seamless RemoteApp window tree snapshot as JSON (free with `prismadesk_client_free_string`).
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_get_seamless_windows_json(
    handle: *mut PrismaClientHandle,
) -> *mut c_char {
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return ptr::null_mut();
    };
    let windows = engine.seamless.snapshot_windows();
    serde_json::to_string(&windows)
        .map(into_c_string_ptr)
        .unwrap_or(ptr::null_mut())
}

/// Returns live `SessionStats` JSON snapshot (free with `prismadesk_client_free_string`).
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_get_stats_json(
    handle: *mut PrismaClientHandle,
) -> *mut c_char {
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

/// Pops the next queued UI state event JSON (or NULL if empty; free non-NULL with `prismadesk_client_free_string`).
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_poll_ui_event_json(
    handle: *mut PrismaClientHandle,
) -> *mut c_char {
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return ptr::null_mut();
    };
    let next = engine.ui_events.lock().pop_front();
    match next {
        Some(json) => into_c_string_ptr(json),
        None => ptr::null_mut(),
    }
}

/// Configures the client's asymmetric clipboard security policy:
/// `policy`: `0 = Disabled`, `1 = ClientToHostOnly`, `2 = ExplicitPullFromHost`, `3 = Bidirectional`.
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_set_clipboard_policy(
    handle: *mut PrismaClientHandle,
    policy: u8,
) -> i32 {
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

/// Sends a UTF-8 plain-text clipboard payload to the connected Host (enforcing local `ClipboardPolicy` and 8 MiB cap).
#[unsafe(no_mangle)]
pub extern "C" fn prismadesk_client_send_clipboard_text(
    handle: *mut PrismaClientHandle,
    utf8_text: *const c_char,
) -> i32 {
    let Some(engine) = (unsafe { handle.as_ref() }) else {
        return PRISMA_ERR_NULL_HANDLE;
    };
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
