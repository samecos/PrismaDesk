//! One inbound remote-control session on the host side.
//!
//! Wire contract (identical to `prismadesk-host`): the connecting side sends
//! `Authenticate` first, the host answers `AuthResult`, then one `ConfigureVideoTrack` per
//! display; video travels as FEC-protected shards; the peer pings once a second and reports
//! losses through `VideoFeedback`.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use parking_lot::Mutex;
use prismadesk_net::{
    EncodedVideoShard, FecVideoPacketizer, HybridSessionTransport, InboundMediaEvent, NetError,
    OutboundShardRetransmitCache,
};
use prismadesk_proto::{
    ControlMessage, DisplayTopology, EncodeQualityMode, InputEvent, SessionViewMode, VideoFeedback,
    VideoTrackConfig,
};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

use super::backend::{ClientCaps, HostBackend, TrackProfile};
use super::{HostEvent, HostSettings};

/// The peer is considered gone when nothing arrives for this long (it pings every second).
const PEER_SILENCE_TIMEOUT: Duration = Duration::from_secs(15);
/// A session that never authenticates is dropped.
const AUTH_TIMEOUT: Duration = Duration::from_secs(25);
const STREAM_CHECK_INTERVAL: Duration = Duration::from_millis(200);
const RETRANSMIT_CACHE_ENTRIES: usize = 2048;
/// Consecutive capture / encode failures before the session is given up on.
const MAX_MEDIA_FAILURES: u32 = 60;

/// Where a session's datagrams come from.
pub enum DatagramSource {
    /// The session owns its UDP socket and reads it directly.
    Socket,
    /// Datagrams are read from a shared socket by the direct-LAN listener and routed here.
    Fed(mpsc::UnboundedReceiver<(Bytes, SocketAddr)>),
}

/// Factory for the platform backend; called once on the session's media thread.
pub type BackendFactory = Arc<dyn Fn() -> Result<Box<dyn HostBackend>, String> + Send + Sync>;

pub struct SessionParams {
    pub session_id: u64,
    /// How the session arrived: `lan` or `cluster`.
    pub via: &'static str,
    /// Peer label until the peer authenticates.
    pub peer_hint: String,
    pub settings: Arc<HostSettings>,
    pub backend: BackendFactory,
    pub events: mpsc::UnboundedSender<HostEvent>,
}

struct BackendInfo {
    name: String,
    topology: DisplayTopology,
}

enum MediaCmd {
    Configure {
        display_id: u32,
        caps: ClientCaps,
        quality: EncodeQualityMode,
        target_fps: u16,
        max_bitrate_kbps: u32,
        reply: oneshot::Sender<Result<TrackProfile, String>>,
    },
    Close {
        display_id: u32,
    },
    SetStreaming {
        on: bool,
        /// `(track_id, display_id)` of every active track.
        tracks: Vec<(u16, u32)>,
        fps: u16,
    },
    Invalidate {
        display_id: u32,
        damaged_frame_id: u32,
        last_good_frame_id: u32,
    },
    Input(Vec<InputEvent>),
    Shutdown,
}

struct CtlState {
    authenticated: bool,
    view_mode: SessionViewMode,
    caps: ClientCaps,
    /// `track_id -> display_id`.
    tracks: BTreeMap<u16, u32>,
    streaming: bool,
}

enum Recv {
    Event(InboundMediaEvent),
    Idle,
    Closed,
    Failed(NetError),
}

/// Runs one session to completion and reports the outcome through `params.events`.
pub async fn run(params: SessionParams, transport: Arc<HybridSessionTransport>, mut source: DatagramSource) {
    let _ = params.events.send(HostEvent::SessionStarted {
        session_id: params.session_id,
        peer: params.peer_hint.clone(),
        via: params.via,
    });
    info!(session_id = params.session_id, peer = %params.peer_hint, via = params.via, "inbound session started");
    let outcome = run_inner(&params, &transport, &mut source).await;
    let reason = match outcome {
        Ok(()) => "closed".to_string(),
        Err(err) => err,
    };
    info!(session_id = params.session_id, %reason, "inbound session ended");
    let _ = params.events.send(HostEvent::SessionEnded {
        session_id: params.session_id,
        reason,
    });
}

async fn run_inner(
    params: &SessionParams,
    transport: &Arc<HybridSessionTransport>,
    source: &mut DatagramSource,
) -> Result<(), String> {
    let settings = Arc::clone(&params.settings);
    let (media_tx, media_rx) = std_mpsc::channel::<MediaCmd>();
    let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel::<ControlMessage>();
    let (retx_tx, mut retx_rx) = mpsc::unbounded_channel::<EncodedVideoShard>();
    let (shard_tx, mut shard_rx) = mpsc::unbounded_channel::<Vec<EncodedVideoShard>>();
    let (cursor_tx, mut cursor_rx) = mpsc::unbounded_channel::<prismadesk_proto::CursorFastUpdate>();
    let (init_tx, init_rx) = oneshot::channel::<Result<BackendInfo, String>>();
    let cache = Arc::new(Mutex::new(OutboundShardRetransmitCache::new(
        RETRANSMIT_CACHE_ENTRIES,
    )));
    let backend_failed = Arc::new(AtomicBool::new(false));

    let media_thread = {
        let factory = Arc::clone(&params.backend);
        let settings = Arc::clone(&settings);
        let cache = Arc::clone(&cache);
        let backend_failed = Arc::clone(&backend_failed);
        let ctl_tx = ctl_tx.clone();
        let session_id = params.session_id;
        std::thread::Builder::new()
            .name(format!("prisma-media-{session_id}"))
            .spawn(move || {
                media_loop(
                    session_id,
                    factory,
                    settings,
                    media_rx,
                    shard_tx,
                    cursor_tx,
                    ctl_tx,
                    cache,
                    backend_failed,
                    init_tx,
                )
            })
            .map_err(|e| format!("spawn media thread: {e}"))?
    };

    // The backend must exist before the peer can authenticate: its topology goes into AuthResult.
    let info = init_rx
        .await
        .map_err(|_| "media thread stopped during startup".to_string())??;
    info!(session_id = params.session_id, backend = %info.name, displays = info.topology.displays.len(), "host backend ready");

    // Single sender: control, 0ms cursor fast-path, and retransmits take priority over bulk video shards.
    let egress = {
        let transport = Arc::clone(transport);
        tokio::spawn(async move {
            let (mut ctl_open, mut cur_open, mut retx_open, mut shard_open) = (true, true, true, true);
            loop {
                tokio::select! { biased;
                    msg = ctl_rx.recv(), if ctl_open => match msg {
                        Some(msg) => {
                            if let Err(err) = transport.send_control(&msg).await {
                                warn!("control send failed: {err}");
                            }
                        }
                        None => ctl_open = false,
                    },
                    cursor = cursor_rx.recv(), if cur_open => match cursor {
                        Some(cursor) => {
                            let _ = transport.send_cursor(&cursor).await;
                        }
                        None => cur_open = false,
                    },
                    shard = retx_rx.recv(), if retx_open => match shard {
                        Some(shard) => {
                            let _ = transport.send_video_shard(&shard).await;
                        }
                        None => retx_open = false,
                    },
                    batch = shard_rx.recv(), if shard_open => match batch {
                        Some(shards) => {
                            for (i, shard) in shards.iter().enumerate() {
                                if let Err(err) = transport.send_video_shard(shard).await {
                                    if !matches!(err, NetError::NoActiveTransportPath) {
                                        warn!("video shard send failed: {err}");
                                    }
                                    break;
                                }
                                if i % 16 == 15 {
                                    tokio::task::yield_now().await;
                                }
                            }
                        }
                        None => shard_open = false,
                    },
                }
                if !ctl_open && !cur_open && !retx_open && !shard_open {
                    break;
                }
            }
        })
    };

    let mut state = CtlState {
        authenticated: false,
        view_mode: SessionViewMode::FullDesktop {
            active_display_ids: Vec::new(),
        },
        caps: ClientCaps::default(),
        tracks: BTreeMap::new(),
        streaming: false,
    };
    let started = Instant::now();
    let mut last_inbound = Instant::now();
    let mut error_streak = 0u32;
    let mut check = tokio::time::interval(STREAM_CHECK_INTERVAL);
    check.tick().await;

    let result = loop {
        let silence_left = PEER_SILENCE_TIMEOUT.saturating_sub(last_inbound.elapsed());
        let recv = async {
            match source {
                DatagramSource::Socket => match transport.recv_event().await {
                    Ok(ev) => Recv::Event(ev),
                    Err(err) => Recv::Failed(err),
                },
                DatagramSource::Fed(rx) => match rx.recv().await {
                    Some((raw, src)) => match transport.handle_raw_datagram(&raw, src).await {
                        Ok(Some(ev)) => Recv::Event(ev),
                        Ok(None) => Recv::Idle,
                        Err(err) => Recv::Failed(err),
                    },
                    None => Recv::Closed,
                },
            }
        };

        tokio::select! {
            _ = check.tick() => {
                if !state.authenticated && started.elapsed() > AUTH_TIMEOUT {
                    break Err("peer never authenticated".to_string());
                }
                if backend_failed.load(Ordering::Relaxed) {
                    break Err("host capture/encode failed".to_string());
                }
                let want = state.authenticated && transport.active_path().is_some();
                if want != state.streaming {
                    state.streaming = want;
                    let _ = media_tx.send(MediaCmd::SetStreaming {
                        on: want,
                        tracks: state.tracks.iter().map(|(t, d)| (*t, *d)).collect(),
                        fps: settings.target_fps,
                    });
                    info!(session_id = params.session_id, streaming = want, "video streaming toggled");
                }
            }
            received = tokio::time::timeout(silence_left, recv) => {
                let received = match received {
                    Ok(r) => r,
                    Err(_) => break Err("peer silent for 15 s".to_string()),
                };
                match received {
                    Recv::Event(ev) => {
                        last_inbound = Instant::now();
                        error_streak = 0;
                        match handle_event(params, &settings, &info, &mut state, ev, &media_tx, &ctl_tx, &retx_tx, &cache).await {
                            Ok(()) => {}
                            Err(err) => break Err(err),
                        }
                    }
                    Recv::Idle => {}
                    Recv::Closed => break Err("direct-LAN listener closed the session".to_string()),
                    Recv::Failed(err) => {
                        error_streak += 1;
                        debug!(session_id = params.session_id, "discarding inbound datagram: {err}");
                        if error_streak > 200 {
                            break Err(format!("transport error: {err}"));
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
            }
        }
    };

    let _ = media_tx.send(MediaCmd::Shutdown);
    egress.abort();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = media_thread.join();
    })
    .await;
    result
}

#[allow(clippy::too_many_arguments)]
async fn handle_event(
    params: &SessionParams,
    settings: &HostSettings,
    info: &BackendInfo,
    state: &mut CtlState,
    event: InboundMediaEvent,
    media_tx: &std_mpsc::Sender<MediaCmd>,
    ctl_tx: &mpsc::UnboundedSender<ControlMessage>,
    retx_tx: &mpsc::UnboundedSender<EncodedVideoShard>,
    cache: &Arc<Mutex<OutboundShardRetransmitCache>>,
) -> Result<(), String> {
    let msg = match event {
        InboundMediaEvent::Control(msg) => msg,
        InboundMediaEvent::PathPromoted(path) => {
            info!(session_id = params.session_id, tier = ?path.tier, relayed = path.is_relayed, remote = %path.remote_addr, "transport path ready");
            return Ok(());
        }
        InboundMediaEvent::VideoShard { .. } | InboundMediaEvent::Audio(_) | InboundMediaEvent::Cursor(_) => {
            debug!(session_id = params.session_id, "ignoring reverse media from peer");
            return Ok(());
        }
    };

    match msg {
        ControlMessage::Authenticate {
            device_id,
            password_proof_sha256,
            requested_mode,
        } => {
            let accepted = verify_password(settings.password.as_deref(), &password_proof_sha256, params.session_id);
            state.authenticated = accepted;
            let reason = if accepted {
                state.view_mode = requested_mode;
                let _ = params.events.send(HostEvent::SessionAuthenticated {
                    session_id: params.session_id,
                    peer_device_id: device_id.clone(),
                });
                info!(session_id = params.session_id, peer = %device_id, "peer authenticated");
                "authenticated".to_string()
            } else {
                warn!(session_id = params.session_id, peer = %device_id, "peer authentication rejected");
                "invalid access password".to_string()
            };
            let _ = ctl_tx.send(ControlMessage::AuthResult {
                accepted,
                reason,
                host_gpu_name: info.name.clone(),
                topology: accepted.then(|| info.topology.clone()),
            });
            if !accepted {
                // Give the rejection a moment to leave before the session is torn down.
                tokio::time::sleep(Duration::from_millis(300)).await;
                return Err("invalid access password".to_string());
            }
            sync_tracks(state, settings, &info.topology, media_tx, ctl_tx).await?;
        }
        ControlMessage::Ping { client_send_us } => {
            let _ = ctl_tx.send(ControlMessage::Pong {
                client_send_us,
                host_recv_us: now_us(),
            });
        }
        ControlMessage::VideoFeedback(feedback) => match feedback {
            VideoFeedback::SelectiveNack {
                track_id,
                frame_id,
                missing_shards,
            } => {
                let found = cache.lock().lookup(track_id, frame_id, &missing_shards);
                debug!(track_id, frame_id, requested = missing_shards.len(), retransmitted = found.len(), "selective NACK");
                for shard in found {
                    let _ = retx_tx.send(shard);
                }
            }
            VideoFeedback::InvalidateReferenceFrame {
                track_id,
                damaged_frame_id,
                last_good_frame_id,
            } => {
                if let Some(display_id) = state.tracks.get(&track_id).copied() {
                    let _ = media_tx.send(MediaCmd::Invalidate {
                        display_id,
                        damaged_frame_id,
                        last_good_frame_id,
                    });
                }
            }
            VideoFeedback::ClientCodecCapabilities {
                supports_hevc_444_hw,
                supports_av1_444_hw,
                supports_dual_nv12_shader,
                supports_hdr10,
                max_refresh_hz,
            } => {
                state.caps = ClientCaps {
                    supports_hevc_444_hw,
                    supports_av1_444_hw,
                    supports_dual_nv12_shader,
                    supports_hdr10,
                    max_refresh_hz,
                };
                if state.authenticated {
                    sync_tracks(state, settings, &info.topology, media_tx, ctl_tx).await?;
                }
            }
        },
        ControlMessage::InputBatch(events) => {
            if state.authenticated && !events.is_empty() {
                let _ = media_tx.send(MediaCmd::Input(events));
            }
        }
        ControlMessage::SwitchViewMode(mode) => {
            state.view_mode = mode;
            if state.authenticated {
                sync_tracks(state, settings, &info.topology, media_tx, ctl_tx).await?;
            }
        }
        other => debug!(session_id = params.session_id, ?other, "ignoring control message"),
    }
    Ok(())
}

/// Brings the track set in line with the view mode and (re)configures every encoder, announcing
/// each track to the peer. Called again whenever the peer's decoder capabilities change.
async fn sync_tracks(
    state: &mut CtlState,
    settings: &HostSettings,
    topology: &DisplayTopology,
    media_tx: &std_mpsc::Sender<MediaCmd>,
    ctl_tx: &mpsc::UnboundedSender<ControlMessage>,
) -> Result<(), String> {
    let primary = topology
        .displays
        .iter()
        .find(|d| d.is_primary)
        .or_else(|| topology.displays.first())
        .map(|d| d.display_id);
    let known: Vec<u32> = topology.displays.iter().map(|d| d.display_id).collect();
    let wanted: Vec<u32> = match &state.view_mode {
        SessionViewMode::FullDesktop { active_display_ids } => {
            let picked: Vec<u32> = active_display_ids
                .iter()
                .copied()
                .filter(|id| known.contains(id))
                .collect();
            if picked.is_empty() {
                primary.into_iter().collect()
            } else {
                picked
            }
        }
        // Seamless RemoteApp is Windows-only; the desktop client streams the primary display.
        SessionViewMode::SeamlessApp { .. } => primary.into_iter().collect(),
    };

    let stale: Vec<u16> = state
        .tracks
        .iter()
        .filter(|(_, display)| !wanted.contains(display))
        .map(|(track, _)| *track)
        .collect();
    for track_id in stale {
        if let Some(display_id) = state.tracks.remove(&track_id) {
            let _ = media_tx.send(MediaCmd::Close { display_id });
        }
    }

    let mut next_track_id = state.tracks.keys().next_back().map_or(1, |max| max.saturating_add(1));
    for display_id in wanted {
        let track_id = match state.tracks.iter().find(|(_, d)| **d == display_id) {
            Some((track, _)) => *track,
            None => {
                let track = next_track_id;
                next_track_id = next_track_id.saturating_add(1);
                state.tracks.insert(track, display_id);
                track
            }
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        media_tx
            .send(MediaCmd::Configure {
                display_id,
                caps: state.caps,
                quality: settings.quality,
                target_fps: settings.target_fps,
                max_bitrate_kbps: settings.max_bitrate_kbps,
                reply: reply_tx,
            })
            .map_err(|_| "media thread stopped".to_string())?;
        let profile = reply_rx
            .await
            .map_err(|_| "media thread stopped".to_string())??;
        info!(
            track_id,
            display_id,
            codec = ?profile.codec,
            chroma = ?profile.chroma,
            width = profile.width,
            height = profile.height,
            fps = profile.target_fps,
            "video track configured"
        );
        let _ = ctl_tx.send(ControlMessage::ConfigureVideoTrack(VideoTrackConfig {
            track_id,
            target_id: display_id as u64,
            codec: profile.codec,
            chroma: profile.chroma,
            bit_depth: profile.bit_depth,
            quality_mode: profile.quality_mode,
            width: profile.width,
            height: profile.height,
            target_fps: profile.target_fps,
            max_bitrate_kbps: profile.max_bitrate_kbps,
            intra_refresh: profile.intra_refresh,
        }));
    }

    if state.streaming {
        // The track set or its encoders changed: restart streaming so every track begins on a keyframe.
        let _ = media_tx.send(MediaCmd::SetStreaming {
            on: true,
            tracks: state.tracks.iter().map(|(t, d)| (*t, *d)).collect(),
            fps: settings.target_fps,
        });
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn media_loop(
    session_id: u64,
    factory: BackendFactory,
    settings: Arc<HostSettings>,
    rx: std_mpsc::Receiver<MediaCmd>,
    shard_tx: mpsc::UnboundedSender<Vec<EncodedVideoShard>>,
    cursor_tx: mpsc::UnboundedSender<prismadesk_proto::CursorFastUpdate>,
    ctl_tx: mpsc::UnboundedSender<ControlMessage>,
    cache: Arc<Mutex<OutboundShardRetransmitCache>>,
    backend_failed: Arc<AtomicBool>,
    init_tx: oneshot::Sender<Result<BackendInfo, String>>,
) {
    let mut backend = match factory() {
        Ok(backend) => backend,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };
    let info = BackendInfo {
        name: backend.name(),
        topology: backend.topology(),
    };
    if init_tx.send(Ok(info)).is_err() {
        return;
    }

    let packetizer = FecVideoPacketizer::new(settings.fec_overhead_percent);
    let mut streaming = false;
    let mut tracks: Vec<(u16, u32)> = Vec::new();
    let mut period = Duration::from_millis(16);
    let mut next_tick = Instant::now();
    let mut failures = 0u32;

    loop {
        let wait = if streaming {
            next_tick.saturating_duration_since(Instant::now())
        } else {
            Duration::from_millis(200)
        };
        match rx.recv_timeout(wait) {
            Ok(MediaCmd::Configure {
                display_id,
                caps,
                quality,
                target_fps,
                max_bitrate_kbps,
                reply,
            }) => {
                let result = backend.configure_track(display_id, caps, quality, target_fps, max_bitrate_kbps);
                if result.is_ok() {
                    backend.force_keyframe(display_id);
                }
                let _ = reply.send(result);
            }
            Ok(MediaCmd::Close { display_id }) => backend.close_track(display_id),
            Ok(MediaCmd::SetStreaming { on, tracks: next, fps }) => {
                streaming = on;
                tracks = next;
                period = Duration::from_micros(1_000_000 / u64::from(fps.clamp(15, 240)));
                next_tick = Instant::now();
                if on {
                    for (_, display_id) in &tracks {
                        backend.force_keyframe(*display_id);
                    }
                }
            }
            Ok(MediaCmd::Invalidate {
                display_id,
                damaged_frame_id,
                last_good_frame_id,
            }) => backend.invalidate_reference(display_id, damaged_frame_id, last_good_frame_id),
            Ok(MediaCmd::Input(events)) => {
                if let Err(err) = backend.inject_input(&events) {
                    warn!("input injection failed: {err}");
                }
            }
            Ok(MediaCmd::Shutdown) => break,
            Err(std_mpsc::RecvTimeoutError::Timeout) => {}
            Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
        }

        if streaming && Instant::now() >= next_tick {
            next_tick = Instant::now() + period;
            let timeout_ms = ((period.as_millis() as u32) / (tracks.len().max(1) as u32) / 2).clamp(1, 50);
            for (track_id, display_id) in tracks.clone() {
                match backend.capture_and_encode(display_id, timeout_ms) {
                    Ok(frames) => {
                        failures = 0;
                        if let Some(cursor) = backend.take_cursor(display_id) {
                            let _ = cursor_tx.send(cursor);
                        }
                        for frame in frames {
                            match packetizer.packetize_frame(
                                track_id,
                                frame.substream_id,
                                frame.frame_id,
                                frame.is_keyframe,
                                frame.is_intra_refresh,
                                frame.host_encode_us,
                                frame.format_tag,
                                &frame.bitstream,
                            ) {
                                Ok(shards) => {
                                    cache.lock().record_all(shards.clone());
                                    let _ = shard_tx.send(shards);
                                }
                                Err(err) => warn!(track_id, "FEC packetization failed: {err}"),
                            }
                        }
                    }
                    Err(err) => {
                        failures += 1;
                        if failures == 1 || failures % 10 == 0 {
                            warn!(display_id, failures, "capture/encode failed: {err}");
                        }
                        if failures >= MAX_MEDIA_FAILURES {
                            streaming = false;
                            backend_failed.store(true, Ordering::Relaxed);
                            let _ = ctl_tx.send(ControlMessage::AuthResult {
                                accepted: false,
                                reason: format!("host capture/encode failed: {err}"),
                                host_gpu_name: String::new(),
                                topology: None,
                            });
                        }
                    }
                }
            }
        }
    }
    info!(session_id, injected = backend.injected_input_count(), "media thread stopped");
}

/// Accepts both proof forms the protocol allows: `SHA256(password)` and the session-bound
/// `SHA256(password || session_id_be)` that `client-core` sends.
fn verify_password(expected: Option<&str>, proof: &[u8; 32], session_id: u64) -> bool {
    let Some(password) = expected else {
        return true;
    };
    let unsalted = Sha256::digest(password.as_bytes());
    let mut salted = Sha256::new();
    salted.update(password.as_bytes());
    salted.update(session_id.to_be_bytes());
    let salted = salted.finalize();
    proof == unsalted.as_slice() || proof == salted.as_slice()
}

/// `SHA256(password || session_id_be)`: the shared secret of a direct-LAN session.
pub fn direct_lan_psk(password: &str, session_id: u64) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(password.as_bytes());
    hasher.update(session_id.to_be_bytes());
    hasher.finalize().into()
}

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use prismadesk_client_core::ClientSession;

    #[test]
    fn password_check_matches_client_core_proofs() {
        let session_id = 0x1234_5678_9abc_def0;
        let salted = ClientSession::hash_password_proof("s3cret", session_id);
        assert!(verify_password(Some("s3cret"), &salted, session_id));
        assert!(!verify_password(Some("other"), &salted, session_id));
        let unsalted: [u8; 32] = Sha256::digest(b"s3cret").into();
        assert!(verify_password(Some("s3cret"), &unsalted, session_id));
        assert!(verify_password(None, &[0u8; 32], session_id));
    }

    #[test]
    fn direct_lan_psk_is_the_salted_password_proof() {
        let session_id = 42;
        assert_eq!(
            direct_lan_psk("pw", session_id),
            ClientSession::hash_password_proof("pw", session_id)
        );
    }
}
