//! Connecting side: opens a remote-control session to another machine through `client-core`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use parking_lot::Mutex;
use prismadesk_client_core::{
    ClientCodecCapabilitiesSpec, ClientSession, ConnectOptions, DirectLanConnectOptions,
    SeamlessStateStore, SessionCallbacks, SessionConnectionState, UiEvent,
};
use prismadesk_net::DeviceIdentity;
use prismadesk_proto::{
    ChromaFormat, ControlMessage, CursorFastUpdate, CursorPixelFormat, CursorShapePayload,
    ServerClusterConfig, SessionViewMode, VideoCodec, VideoFeedback,
};

use crate::config::AppConfig;
use crate::decode::KeyframeCallback;

/// How long to wait for the host to answer `Authenticate` before giving up.
const AUTH_WAIT: Duration = Duration::from_secs(10);

/// One encoded frame (including optional Dual-NV12 chroma substream) delivered to the decoder.
#[derive(Debug, Clone)]
pub struct EncodedChunk {
    pub track_id: u16,
    pub frame_id: u32,
    pub bitstream: Bytes,
    pub aux_chroma_bitstream: Option<Bytes>,
    pub width: u32,
    pub height: u32,
    pub is_keyframe: bool,
    pub is_intra_refresh: bool,
    pub codec: VideoCodec,
    pub chroma: ChromaFormat,
}

/// Decoded RGBA8888 cursor bitmap cached by `shape_hash`.
#[derive(Debug, Clone)]
pub struct DecodedCursorShape {
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub rgba: Vec<u8>,
}

/// Latest fast-path remote cursor position and shape.
#[derive(Debug, Clone, Default)]
pub struct RemoteCursorSnapshot {
    pub has_updates: bool,
    pub surface_id: u64,
    pub x: i32,
    pub y: i32,
    pub visible: bool,
    pub shape_hash: u64,
    pub shape: Option<Arc<DecodedCursorShape>>,
}

/// Thread-safe cursor state updated on the 0ms `CursorFastPath` channel.
pub struct RemoteCursorSlot {
    state: Mutex<CursorInner>,
    repaint: Option<Box<dyn Fn() + Send + Sync>>,
}

#[derive(Default)]
struct CursorInner {
    snapshot: RemoteCursorSnapshot,
    cache: HashMap<u64, Arc<DecodedCursorShape>>,
}

impl RemoteCursorSlot {
    pub fn new(repaint: Option<Box<dyn Fn() + Send + Sync>>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(CursorInner::default()),
            repaint,
        })
    }

    pub fn update(&self, pkt: &CursorFastUpdate) {
        let mut inner = self.state.lock();
        if let Some(payload) = &pkt.shape
            && let Some(decoded) = decode_cursor_shape(payload)
        {
            if inner.cache.len() >= 64 {
                inner.cache.clear();
            }
            let arc = Arc::new(decoded);
            inner.cache.insert(pkt.shape_hash, Arc::clone(&arc));
            inner.snapshot.shape = Some(arc);
        } else if inner.snapshot.shape_hash != pkt.shape_hash {
            inner.snapshot.shape = inner.cache.get(&pkt.shape_hash).cloned();
        }
        inner.snapshot.has_updates = true;
        inner.snapshot.surface_id = pkt.surface_id;
        inner.snapshot.x = pkt.x;
        inner.snapshot.y = pkt.y;
        inner.snapshot.visible = pkt.visible;
        inner.snapshot.shape_hash = pkt.shape_hash;
        drop(inner);

        if let Some(repaint) = &self.repaint {
            repaint();
        }
    }

    pub fn snapshot(&self) -> RemoteCursorSnapshot {
        self.state.lock().snapshot.clone()
    }
}

/// Converts DXGI / Win32 cursor shapes (`Rgba8`, `MonochromeAndXor`, `MaskedColor`) into crisp RGBA8.
fn decode_cursor_shape(payload: &CursorShapePayload) -> Option<DecodedCursorShape> {
    let w = payload.width as usize;
    if w == 0 || payload.height == 0 {
        return None;
    }
    match payload.format {
        CursorPixelFormat::Rgba8 => {
            let h = payload.height as usize;
            let needed = w.checked_mul(h)?.checked_mul(4)?;
            if payload.pixels.len() < needed {
                return None;
            }
            Some(DecodedCursorShape {
                width: payload.width,
                height: payload.height,
                hotspot_x: payload.hotspot_x,
                hotspot_y: payload.hotspot_y,
                rgba: payload.pixels[..needed].to_vec(),
            })
        }
        CursorPixelFormat::MaskedColor => {
            let h = payload.height as usize;
            let needed = w.checked_mul(h)?.checked_mul(4)?;
            if payload.pixels.len() < needed {
                return None;
            }
            let mut rgba = payload.pixels[..needed].to_vec();
            for px in rgba.chunks_exact_mut(4) {
                if px[3] == 0 {
                    // Alpha == 0 in DXGI MaskedColor means direct opaque RGB pixel.
                    px[3] = 255;
                } else {
                    // Alpha != 0 means screen-XOR pixel: render high-contrast inverted outline/fill.
                    let lum = (u16::from(px[0]) + u16::from(px[1]) + u16::from(px[2])) / 3;
                    if lum > 127 {
                        px[0] = 255;
                        px[1] = 255;
                        px[2] = 255;
                        px[3] = 230;
                    } else {
                        px[3] = 0;
                    }
                }
            }
            Some(DecodedCursorShape {
                width: payload.width,
                height: payload.height,
                hotspot_x: payload.hotspot_x,
                hotspot_y: payload.hotspot_y,
                rgba,
            })
        }
        CursorPixelFormat::MonochromeAndXor => {
            // DXGI reports `height == 2 * real_height` (AND rows stacked above XOR rows), whereas
            // Win32 `GetIconInfo` fallback reports `height == real_height` with `2 * real_height` rows.
            let raw_h = payload.height as usize;
            let pitch = ((w + 31) / 32) * 4;
            let real_h = if payload.pixels.len() >= pitch.saturating_mul(raw_h).saturating_mul(2) {
                raw_h
            } else if raw_h >= 2 && raw_h % 2 == 0 {
                raw_h / 2
            } else {
                return None;
            };
            let plane_bytes = pitch.checked_mul(real_h)?;
            if payload.pixels.len() < plane_bytes.checked_mul(2)? {
                return None;
            }
            let (and_plane, xor_plane) = payload.pixels.split_at(plane_bytes);
            let mut rgba = vec![0u8; w * real_h * 4];
            for y in 0..real_h {
                for x in 0..w {
                    let byte_idx = y * pitch + (x / 8);
                    let bit = 7 - (x % 8);
                    let and_bit = (and_plane[byte_idx] >> bit) & 1;
                    let xor_bit = (xor_plane[byte_idx] >> bit) & 1;
                    let out = &mut rgba[(y * w + x) * 4..][..4];
                    match (and_bit, xor_bit) {
                        (0, 0) => out.copy_from_slice(&[0, 0, 0, 255]),       // opaque black
                        (0, 1) => out.copy_from_slice(&[255, 255, 255, 255]), // opaque white
                        (1, 1) => out.copy_from_slice(&[255, 255, 255, 220]), // XOR I-beam highlight
                        _ => out.copy_from_slice(&[0, 0, 0, 0]),              // transparent
                    }
                }
            }
            Some(DecodedCursorShape {
                width: payload.width,
                height: real_h as u16,
                hotspot_x: payload.hotspot_x,
                hotspot_y: payload.hotspot_y.min(real_h.saturating_sub(1) as u16),
                rgba,
            })
        }
    }
}

/// Path used to reach a peer.
#[derive(Debug, Clone)]
pub enum Route {
    /// Direct UDP to the peer's LAN listener; needs no server.
    Lan {
        addr: SocketAddr,
        host_device_id: String,
    },
    /// Through a signaling server, by device id.
    Cluster {
        cluster: ServerClusterConfig,
        device_id: String,
    },
}

/// Resolves a command-line target: "lan:IP:PORT" dials a peer's LAN listener directly,
/// anything else is a device id reached through the configured signaling server.
pub fn route_for(cfg: &AppConfig, target: &str) -> Result<Route, String> {
    if let Some(addr) = target.strip_prefix("lan:").and_then(|s| s.parse::<SocketAddr>().ok()) {
        return Ok(Route::Lan {
            addr,
            host_device_id: "lan-host".into(),
        });
    }
    let cluster = cfg
        .server
        .to_cluster()
        .ok_or_else(|| "按设备号连接需要先配置信令服务器（或用 lan:IP:端口 直连）".to_string())?;
    Ok(Route::Cluster {
        cluster,
        device_id: target.to_string(),
    })
}

impl Route {
    pub fn describe(&self) -> String {
        match self {
            Route::Lan { addr, .. } => format!("局域网直连 {addr}"),
            Route::Cluster {
                cluster,
                device_id,
            } => format!("信令服务器 {} · {device_id}", cluster.signaling_endpoint),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConnectRequest {
    pub route: Route,
    pub password: String,
    /// Name shown in the window title while connected.
    pub label: String,
}

/// Where the session's output goes.
pub struct ViewerSinks {
    /// Encoded frames for the decoder thread.
    pub frames: std_mpsc::Sender<EncodedChunk>,
    /// Connection state changes and errors for the UI.
    pub events: Arc<Mutex<Vec<UiEvent>>>,
    /// Track id currently being decoded (`u16::MAX` = lock onto first arriving track).
    pub active_track: Arc<AtomicU16>,
    /// Previous track id to ignore while switching displays (`u16::MAX` = none).
    pub ignored_track: Arc<AtomicU16>,
    /// Optional 0ms fast-path cursor sink.
    pub cursor: Option<Arc<RemoteCursorSlot>>,
}

/// Builds a decoder keyframe-recovery callback wired to `session`.
pub fn keyframe_requester(session: &Arc<ClientSession>) -> KeyframeCallback {
    let weak = Arc::downgrade(session);
    Arc::new(move |track_id, damaged_frame_id| {
        let Some(sess) = weak.upgrade() else {
            return;
        };
        let _ = sess.send_control(ControlMessage::VideoFeedback(
            VideoFeedback::InvalidateReferenceFrame {
                track_id,
                damaged_frame_id,
                last_good_frame_id: 0,
            },
        ));
        // Also nudge view mode so unmodified hosts running Periodic Intra-Refresh immediately
        // restart streaming on a clean IDR keyframe.
        let active_ids = sess
            .track_config(track_id)
            .map(|c| vec![c.target_id as u32])
            .unwrap_or_default();
        let _ = sess.switch_view_mode(SessionViewMode::FullDesktop {
            active_display_ids: active_ids,
        });
    })
}

/// Advertises the client's true hardware and shader decoding capabilities.
///
/// - On **macOS (Apple Silicon / Metal)**: probes VideoToolbox hardware HEVC 4:4:4 RExt, AV1 4:4:4,
///   and Metal GPU Dual-NV12 4:4:4 reconstruction at runtime so Windows RTX / AMD / Intel hosts
///   negotiate full 4:4:4 or Hardware Lossless instead of downgrading to H.264 4:2:0.
/// - On **Windows**: Media Foundation handles 4:2:0 natively; 4:4:4 is advertised when `ffmpeg` is
///   available.
pub fn capabilities(max_fps: u16, has_ffmpeg: bool) -> ClientCodecCapabilitiesSpec {
    #[cfg(target_os = "macos")]
    {
        let force_dual = std::env::var("PRISMADESK_FORCE_DUAL_NV12")
            .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        let hevc_444 = !force_dual
            && (crate::decode::videotoolbox::supports_hevc_444_hw() || has_ffmpeg);
        let av1_444 = !force_dual && crate::decode::videotoolbox::supports_av1_444_hw();
        let dual_nv12 = crate::decode::videotoolbox::supports_metal_dual_nv12();
        ClientCodecCapabilitiesSpec {
            supports_hevc_444_hw: hevc_444,
            supports_av1_444_hw: av1_444,
            supports_dual_nv12_shader: dual_nv12,
            supports_hdr10: false,
            max_refresh_hz: max_fps.clamp(30, 240),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let software_444 = cfg!(windows) && has_ffmpeg;
        ClientCodecCapabilitiesSpec {
            supports_hevc_444_hw: software_444,
            supports_av1_444_hw: software_444,
            supports_dual_nv12_shader: false,
            supports_hdr10: false,
            max_refresh_hz: max_fps.clamp(30, 240),
        }
    }
}

/// Opens a session and waits until the host has accepted the authentication.
pub async fn connect(
    cfg: &AppConfig,
    identity: &DeviceIdentity,
    request: ConnectRequest,
    sinks: ViewerSinks,
) -> Result<Arc<ClientSession>, String> {
    let capabilities = capabilities(
        cfg.max_fps,
        crate::decode::find_ffmpeg(&cfg.ffmpeg).is_some(),
    );
    let view_mode = SessionViewMode::FullDesktop {
        active_display_ids: Vec::new(),
    };
    let seamless = Arc::new(SeamlessStateStore::new());
    let callbacks = build_callbacks(sinks);

    let session = match request.route {
        Route::Lan {
            addr,
            host_device_id,
        } => {
            ClientSession::connect_direct_lan(
                identity,
                &cfg.viewer_device_id(),
                DirectLanConnectOptions {
                    host_addr: addr,
                    host_device_id,
                    host_pubkey_x25519: None,
                    session_id: rand::random::<u64>() | 1,
                    password: request.password,
                    view_mode,
                    capabilities,
                },
                seamless,
                callbacks,
            )
            .await
        }
        Route::Cluster { cluster, device_id } => {
            ClientSession::connect_via_cluster(
                &cluster,
                identity,
                &cfg.viewer_device_id(),
                &cfg.device_name,
                ConnectOptions {
                    target_device_id: device_id,
                    password: request.password,
                    view_mode,
                    capabilities,
                    prefer_relay_standby: true,
                },
                seamless,
                callbacks,
            )
            .await
        }
    }
    .map_err(|err| describe_error(&err.to_string()))?;

    let deadline = Instant::now() + AUTH_WAIT;
    loop {
        match session.stats().state {
            SessionConnectionState::Connected => return Ok(session),
            SessionConnectionState::Failed | SessionConnectionState::Disconnected => {
                session.disconnect();
                return Err("对方拒绝了连接（密码错误或会话已结束）".into());
            }
            _ if Instant::now() >= deadline => {
                session.disconnect();
                return Err("对方没有响应（可能未开启被连、地址不可达或密码不一致）".into());
            }
            _ => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
}

fn build_callbacks(sinks: ViewerSinks) -> SessionCallbacks {
    let ViewerSinks {
        frames,
        events,
        active_track,
        ignored_track,
        cursor,
    } = sinks;

    let on_cursor = cursor.map(|slot| -> Arc<dyn Fn(&CursorFastUpdate) + Send + Sync> {
        Arc::new(move |pkt| {
            slot.update(pkt);
        })
    });

    SessionCallbacks {
        on_video_frame: Some(Arc::new(move |frame| {
            if frame.track_id == ignored_track.load(Ordering::Relaxed) {
                return;
            }
            let seen = active_track.load(Ordering::Relaxed);
            if seen == u16::MAX {
                let _ = active_track.compare_exchange(
                    u16::MAX,
                    frame.track_id,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                );
            }
            if active_track.load(Ordering::Relaxed) != frame.track_id {
                return;
            }
            let chunk = EncodedChunk {
                track_id: frame.track_id,
                frame_id: frame.frame_id,
                bitstream: frame.primary_bitstream.clone(),
                aux_chroma_bitstream: frame.aux_chroma_bitstream.clone(),
                width: frame.width,
                height: frame.height,
                is_keyframe: frame.is_keyframe,
                is_intra_refresh: frame.is_intra_refresh,
                codec: frame.codec,
                chroma: frame.chroma,
            };
            let _ = frames.send(chunk);
        })),
        on_cursor,
        on_ui_event: Some(Arc::new(move |event| {
            let mut guard = events.lock();
            if guard.len() >= 256 {
                guard.remove(0);
            }
            guard.push(event);
        })),
        ..SessionCallbacks::default()
    }
}

fn describe_error(raw: &str) -> String {
    if raw.contains("offline") {
        format!("对方不在线（{raw}）")
    } else {
        format!("连接失败：{raw}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_reflect_platform_hardware_and_ffmpeg_support() {
        let caps = capabilities(60, true);
        #[cfg(target_os = "macos")]
        {
            assert!(caps.supports_hevc_444_hw);
            assert!(caps.supports_dual_nv12_shader);
        }
        #[cfg(windows)]
        {
            assert!(caps.supports_hevc_444_hw);
            assert!(caps.supports_av1_444_hw);
            assert!(!caps.supports_dual_nv12_shader);
            assert!(!capabilities(60, false).supports_hevc_444_hw);
        }
        assert_eq!(caps.max_refresh_hz, 60);
        assert_eq!(capabilities(5, true).max_refresh_hz, 30);
        assert_eq!(capabilities(160, true).max_refresh_hz, 160);
    }

    #[test]
    fn monochrome_and_xor_cursor_decodes_to_half_height_rgba() {
        // 4x2 real cursor -> DXGI reports height = 4 (2 AND rows + 2 XOR rows), pitch = 4 bytes/row.
        let mut pixels = vec![0u8; 4 * 4];
        // Row 0 AND = 0x00 (opaque), Row 0 XOR = 0x80 (first pixel white, rest black)
        pixels[0] = 0x00;
        pixels[8] = 0x80;
        let shape = decode_cursor_shape(&CursorShapePayload {
            format: CursorPixelFormat::MonochromeAndXor,
            width: 4,
            height: 4,
            hotspot_x: 1,
            hotspot_y: 1,
            pixels,
        })
        .expect("decoded monochrome cursor");
        assert_eq!(shape.width, 4);
        assert_eq!(shape.height, 2);
        assert_eq!(&shape.rgba[0..4], &[255, 255, 255, 255]);
        assert_eq!(&shape.rgba[4..8], &[0, 0, 0, 255]);
    }
}
