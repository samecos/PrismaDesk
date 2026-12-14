//! Connecting side: opens a remote-control session to another machine through `client-core`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use parking_lot::Mutex;
use prismadesk_client_core::{
    ClientCodecCapabilitiesSpec, ClientSession, ConnectOptions, DirectLanConnectOptions,
    SeamlessStateStore, SessionCallbacks, SessionConnectionState, UiEvent,
};
use prismadesk_net::DeviceIdentity;
use prismadesk_proto::{ChromaFormat, ServerClusterConfig, SessionViewMode, VideoCodec};
use tracing::warn;

use crate::config::AppConfig;

/// How long to wait for the host to answer `Authenticate` before giving up.
const AUTH_WAIT: Duration = Duration::from_secs(10);

/// One encoded frame as delivered by `SessionCallbacks::on_video_frame`.
#[derive(Debug, Clone)]
pub struct EncodedChunk {
    pub bitstream: Bytes,
    pub width: u32,
    pub height: u32,
    pub is_keyframe: bool,
    pub codec: VideoCodec,
    /// Read by the Windows decoder to hand 4:4:4 streams to FFmpeg; VideoToolbox takes both.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub chroma: ChromaFormat,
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
}

/// What this client can decode. Media Foundation and VideoToolbox only take 4:2:0, so native
/// 4:4:4 is advertised only when FFmpeg, which can decode it, is there.
pub fn capabilities(max_fps: u16, has_ffmpeg: bool) -> ClientCodecCapabilitiesSpec {
    let software_444 = cfg!(windows) && has_ffmpeg;
    ClientCodecCapabilitiesSpec {
        supports_hevc_444_hw: software_444,
        supports_av1_444_hw: software_444,
        supports_dual_nv12_shader: false,
        supports_hdr10: false,
        max_refresh_hz: max_fps.clamp(30, 120),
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
                    // No host public key is advertised on the LAN, so both sides derive the
                    // session key from the password and the session id carried in the header.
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

    // `connect_*` returns as soon as `Authenticate` is on the wire; the host may not be there.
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
    let ViewerSinks { frames, events } = sinks;
    // One decoder handles one stream, so only the first track is shown.
    let shown_track = AtomicU16::new(u16::MAX);
    let warned_aux = AtomicBool::new(false);
    SessionCallbacks {
        on_video_frame: Some(Arc::new(move |frame| {
            let seen = shown_track.load(Ordering::Relaxed);
            if seen == u16::MAX {
                shown_track.store(frame.track_id, Ordering::Relaxed);
            } else if seen != frame.track_id {
                return;
            }
            if frame.aux_chroma_bitstream.is_some() && !warned_aux.swap(true, Ordering::Relaxed) {
                warn!("host sent a Dual-NV12 chroma substream this client did not advertise; dropping the frame");
                return;
            }
            let chunk = EncodedChunk {
                bitstream: frame.primary_bitstream.clone(),
                width: frame.width,
                height: frame.height,
                is_keyframe: frame.is_keyframe,
                codec: frame.codec,
                chroma: frame.chroma,
            };
            let _ = frames.send(chunk);
        })),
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
    fn capabilities_only_claim_444_when_ffmpeg_is_there() {
        let caps = capabilities(60, true);
        assert_eq!(caps.supports_hevc_444_hw, cfg!(windows));
        assert_eq!(caps.supports_av1_444_hw, cfg!(windows));
        assert!(!caps.supports_dual_nv12_shader);
        assert_eq!(caps.max_refresh_hz, 60);
        assert_eq!(capabilities(5, true).max_refresh_hz, 30);
        let without = capabilities(60, false);
        assert!(!without.supports_hevc_444_hw);
        assert!(!without.supports_av1_444_hw);
    }
}
