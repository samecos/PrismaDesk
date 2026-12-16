//! One inbound remote-control session on the host side.
//!
//! Wire contract (identical to `prismadesk-host`): the connecting side sends
//! `Authenticate` first, the host answers `AuthResult`, then one `ConfigureVideoTrack` per
//! active display; video travels as FEC-protected shards stamped with monotonic `capture_pts_us`;
//! the peer pings once a second and reports losses through `VideoFeedback`.
//!
//! Entry point: `run`, spawned per accepted connection by `host::agent` or the cluster
//! signaling loop. Each session runs a Tokio task for the control plane (this module), an egress
//! task that serializes all datagrams onto the transport, and one dedicated OS thread
//! (`prisma-media-<session_id>`) that owns the platform `HostBackend`. Only the newest
//! authenticated session may capture physical displays (see `claim_display_ownership`); this loop
//! is wire-compatible with `crates/host-win/src/session_runner.rs`.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use parking_lot::Mutex;
use prismadesk_net::{
    EncodedVideoShard, FecVideoPacketizer, HybridSessionTransport, InboundMediaEvent, NetError,
    OutboundShardRetransmitCache,
};
use prismadesk_proto::{
    AudioCodec, AudioPacket, ClipboardFormatKind, ClipboardPayload, ControlMessage,
    DisplayMappingReport, DisplayMappingStatus, DisplayTopology, EncodeQualityMode,
    HostPowerCommand, InputEvent, SessionViewMode, VideoFeedback, VideoTrackConfig,
    VirtualDisplayCommand,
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
/// Interval of the session loop's housekeeping tick: authentication timeout, backend-failure
/// check and streaming-ownership check.
const STREAM_CHECK_INTERVAL: Duration = Duration::from_millis(200);
/// Capacity in shards of the outbound retransmit cache used to answer selective NACKs.
const RETRANSMIT_CACHE_ENTRIES: usize = 2048;
/// Consecutive capture / encode failures before the session is given up on.
const MAX_MEDIA_FAILURES: u32 = 60;

/// Process-wide registry of live inbound sessions (`session_id -> preempt flag`).
///
/// DXGI Desktop Duplication allows only **one** duplication object per physical output, so two
/// concurrent sessions can never capture the same displays. The newest authenticated session
/// therefore preempts every older one ("newest operator wins"), which also releases stale
/// duplications immediately instead of waiting for the 15 s peer-silence timeout.
static ACTIVE_SESSIONS: Mutex<BTreeMap<u64, Arc<AtomicBool>>> = Mutex::new(BTreeMap::new());
/// Session currently allowed to stream physical displays (`0` = none).
static STREAM_OWNER: AtomicU64 = AtomicU64::new(0);

/// Registers `session_id` in the live-session registry (returns this session's preempt flag).
fn register_session(session_id: u64) -> Arc<AtomicBool> {
    let preempt = Arc::new(AtomicBool::new(false));
    ACTIVE_SESSIONS
        .lock()
        .insert(session_id, Arc::clone(&preempt));
    preempt
}

/// Claims exclusive physical-display ownership for an **authenticated** session: preempts every
/// older live session (releasing its DXGI duplications) and becomes the only video streamer.
fn claim_display_ownership(session_id: u64) {
    STREAM_OWNER.store(session_id, Ordering::Release);
    for (other_id, flag) in ACTIVE_SESSIONS.lock().iter() {
        if *other_id != session_id {
            flag.store(true, Ordering::Release);
        }
    }
}

/// Removes `session_id` from the registry and frees display ownership when it was the owner.
fn unregister_session(session_id: u64) {
    ACTIVE_SESSIONS.lock().remove(&session_id);
    let _ = STREAM_OWNER.compare_exchange(session_id, 0, Ordering::AcqRel, Ordering::Relaxed);
}

/// Where a session's datagrams come from.
pub enum DatagramSource {
    /// The session owns its UDP socket and reads it directly.
    Socket,
    /// Datagrams are read from a shared socket by the direct-LAN listener and routed here.
    Fed(mpsc::UnboundedReceiver<(Bytes, SocketAddr)>),
}

/// Factory for the platform backend; called once on the session's media thread.
pub type BackendFactory = Arc<dyn Fn() -> Result<Box<dyn HostBackend>, String> + Send + Sync>;

/// Construction parameters for one inbound session, passed to [`run`].
pub struct SessionParams {
    /// Wire session identifier; also keys the live-session registry and display ownership.
    pub session_id: u64,
    /// How the session arrived: `lan` or `cluster`.
    pub via: &'static str,
    /// Peer label until the peer authenticates.
    pub peer_hint: String,
    /// Host settings snapshot for this session (password, quality, FPS, bitrate, FEC overhead).
    pub settings: Arc<HostSettings>,
    /// Factory invoked once on the session's media thread to create the platform backend.
    pub backend: BackendFactory,
    /// Unbounded sink for [`HostEvent`]s reported to the host status by the agent's event pump.
    pub events: mpsc::UnboundedSender<HostEvent>,
}

/// Backend identity and topology captured once at media-thread startup.
struct BackendInfo {
    /// Value of `HostBackend::name`; forwarded as `AuthResult.host_gpu_name`.
    name: String,
    /// Initial display topology, sent in `AuthResult` and updated by virtual-display commands.
    topology: DisplayTopology,
    /// Whether the backend advertises `ReconcileClientDisplays` support.
    supports_display_reconciliation: bool,
}

/// Reply of a virtual-display command run on the media thread: the new topology, optional
/// `(active, curtain_monitors, physical_input_blocked, local_speakers_muted)` privacy status, and
/// optional display-mapping report.
type VirtualDisplayOutcome = Result<
    (
        DisplayTopology,
        Option<(bool, u32, bool, bool)>,
        Option<DisplayMappingReport>,
    ),
    String,
>;

/// Commands sent from the control-plane loop to the session's media thread.
///
/// Delivered over a `std::sync::mpsc` channel; commands that need a result carry a `oneshot`
/// sender that the media thread answers after calling the backend.
enum MediaCmd {
    /// Creates or reconfigures the encoder for `display_id` with the peer capabilities and
    /// requested quality / FPS / bitrate; replies with the negotiated [`TrackProfile`] or an error.
    Configure {
        display_id: u32,
        caps: ClientCaps,
        quality: EncodeQualityMode,
        target_fps: u16,
        max_bitrate_kbps: u32,
        reply: oneshot::Sender<Result<TrackProfile, String>>,
    },
    /// Closes the encoder and capture resources of `display_id`.
    Close {
        display_id: u32,
    },
    /// Starts or stops capture; `on` toggles streaming, `tracks` lists `(track_id, display_id)`
    /// pairs, and `fps` sets the capture period (clamped to `15..=360`).
    SetStreaming {
        on: bool,
        /// `(track_id, display_id)` of every active track.
        tracks: Vec<(u16, u32)>,
        fps: u16,
    },
    /// Reports a lost frame so the encoder stops referencing `damaged_frame_id`;
    /// `last_good_frame_id` is the newest confirmed frame.
    Invalidate {
        display_id: u32,
        damaged_frame_id: u32,
        last_good_frame_id: u32,
    },
    /// Makes the next encoded frame of `display_id` a keyframe.
    ForceKeyframe {
        display_id: u32,
    },
    /// Injects a batch of remote input events.
    Input(Vec<InputEvent>),
    /// Executes an OS power / SAS command.
    Power(HostPowerCommand),
    /// Applies a virtual-display / privacy-mode command and replies with the outcome.
    VirtualDisplay {
        cmd: VirtualDisplayCommand,
        reply: oneshot::Sender<VirtualDisplayOutcome>,
    },
    /// Writes a clipboard payload to the local host clipboard.
    SetClipboard(ClipboardPayload),
    /// Reads the local host clipboard in `format`; any payload is sent as
    /// `ControlMessage::Clipboard`.
    RequestClipboard {
        format: ClipboardFormatKind,
    },
    /// Configures or toggles host audio loopback capture.
    AudioConfig {
        enabled: bool,
        codec: AudioCodec,
        sample_rate_hz: u32,
        channels: u8,
    },
    /// Stops the media loop and drops the backend.
    Shutdown,
}

/// Mutable control-plane state owned by the session loop.
struct CtlState {
    /// Whether the peer has passed `Authenticate`; gates messages that require an authenticated
    /// session.
    authenticated: bool,
    /// Currently requested view mode; starts as full desktop with an empty display list (all
    /// non-sandbox displays).
    view_mode: SessionViewMode,
    /// Latest known host display topology.
    topology: DisplayTopology,
    /// `Some` distinguishes a reconciled empty selection from the legacy "all displays" default.
    mapped_display_ids: Option<Vec<u32>>,
    /// Latest decoder capabilities reported by the peer; starts at [`ClientCaps::default`].
    caps: ClientCaps,
    /// `track_id -> display_id`.
    tracks: BTreeMap<u16, u32>,
    /// Whether `MediaCmd::SetStreaming { on: true, .. }` is currently in effect.
    streaming: bool,
}

/// Outcome of one inbound wait in the session loop.
enum Recv {
    /// A decoded media / control event.
    Event(InboundMediaEvent),
    /// A datagram was consumed without producing an event.
    Idle,
    /// The direct-LAN router dropped the session's feed.
    Closed,
    /// The transport returned an error while receiving or decoding.
    Failed(NetError),
}

/// Runs one session to completion and reports the outcome through `params.events`.
///
/// Sends `HostEvent::SessionStarted` before entering `run_inner`, then
/// `HostEvent::SessionEnded` with reason `"closed"` when the inner loop returns `Ok(())` or the
/// error string otherwise. Errors are logged and reported through the event; this function never
/// returns them.
pub async fn run(
    params: SessionParams,
    transport: Arc<HybridSessionTransport>,
    mut source: DatagramSource,
) {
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

/// Sets up the media thread, egress task and control state, runs the receive loop until it
/// fails, times out or is preempted, then shuts the media thread down and unregisters the session.
///
/// Streaming starts only while the session is authenticated, has an active transport path, and
/// either owns the physical displays (`STREAM_OWNER == session_id`) or no session owns them yet.
///
/// # Errors
///
/// Returns the reason string that ended the session (peer silence, auth timeout, preemption,
/// backend failure, transport error, or an error from a control message).
async fn run_inner(
    params: &SessionParams,
    transport: &Arc<HybridSessionTransport>,
    source: &mut DatagramSource,
) -> Result<(), String> {
    // Newest session wins the physical displays: preempt every older live session so its DXGI
    // Desktop Duplication objects are released before this session binds its own.
    let preempted = register_session(params.session_id);
    let session_guard = SessionGuard(params.session_id);

    let settings = Arc::clone(&params.settings);
    let (media_tx, media_rx) = std_mpsc::channel::<MediaCmd>();
    let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel::<ControlMessage>();
    let (retx_tx, mut retx_rx) = mpsc::unbounded_channel::<EncodedVideoShard>();
    let (shard_tx, mut shard_rx) = mpsc::unbounded_channel::<Vec<EncodedVideoShard>>();
    let (cursor_tx, mut cursor_rx) =
        mpsc::unbounded_channel::<prismadesk_proto::CursorFastUpdate>();
    let (audio_tx, mut audio_rx) = mpsc::unbounded_channel::<AudioPacket>();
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
                    audio_tx,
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

    // Single sender: control, 0ms cursor fast-path, audio, and retransmits take priority over bulk video shards.
    let egress = {
        let transport = Arc::clone(transport);
        tokio::spawn(async move {
            let (mut ctl_open, mut cur_open, mut aud_open, mut retx_open, mut shard_open) =
                (true, true, true, true, true);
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
                    audio = audio_rx.recv(), if aud_open => match audio {
                        Some(pkt) => {
                            let _ = transport.send_audio(&pkt).await;
                        }
                        None => aud_open = false,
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
                if !ctl_open && !cur_open && !aud_open && !retx_open && !shard_open {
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
        topology: info.topology.clone(),
        mapped_display_ids: None,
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
        if preempted.load(Ordering::Acquire) {
            break Err("superseded by a newer remote session".to_string());
        }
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
                if preempted.load(Ordering::Acquire) {
                    break Err("superseded by a newer remote session".to_string());
                }
                // When no authenticated session owns the displays yet (`0`), any authenticated
                // session with an active path may stream; once an owner is set, only it may.
                let is_owner = STREAM_OWNER.load(Ordering::Acquire) == params.session_id;
                let want = state.authenticated
                    && transport.active_path().is_some()
                    && (is_owner || STREAM_OWNER.load(Ordering::Acquire) == 0);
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
                        // Briefly back off so repeated malformed datagrams cannot spin the loop.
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
    drop(session_guard);
    result
}

/// RAII guard that unregisters the session (and frees display ownership) on every exit path.
struct SessionGuard(u64);

impl Drop for SessionGuard {
    fn drop(&mut self) {
        unregister_session(self.0);
    }
}

/// Handles one [`InboundMediaEvent`] from the transport and updates control state.
///
/// Control messages requiring an authenticated session are dropped until `Authenticate` succeeds.
/// Successful authentication claims display ownership and announces `AuthResult`, then syncs
/// tracks; a rejected authentication sends `AuthResult` and fails the session after a short
/// delay so the reply can leave. Video feedback either retransmits cached shards, forwards a
/// keyframe / invalidation request to the media thread, or updates decoder capabilities and
/// resyncs tracks. Virtual-display commands wait for the media thread reply, emit
/// `DisplayTopologyChanged`, `DisplayMappingReport` and `PrivacyModeStatus` as applicable, and
/// resync tracks. Non-control events are logged and ignored.
///
/// # Errors
///
/// Returns an error string when authentication is rejected or when syncing tracks fails (the
/// media thread is gone, or a track configuration command returns an error).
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
        InboundMediaEvent::VideoShard { .. }
        | InboundMediaEvent::Audio(_)
        | InboundMediaEvent::Cursor(_) => {
            debug!(
                session_id = params.session_id,
                "ignoring reverse media from peer"
            );
            return Ok(());
        }
    };

    if msg.requires_authenticated_session() && !state.authenticated {
        debug!(
            session_id = params.session_id,
            "dropping unauthenticated control message"
        );
        return Ok(());
    }

    match msg {
        ControlMessage::Authenticate {
            device_id,
            password_proof_sha256,
            requested_mode,
        } => {
            let accepted = verify_password(
                settings.password.as_deref(),
                &password_proof_sha256,
                params.session_id,
            );
            state.authenticated = accepted;
            if accepted {
                // Newest authenticated session wins the physical displays: preempt older live
                // sessions so their DXGI Desktop Duplication objects are released immediately.
                claim_display_ownership(params.session_id);
            }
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
                host_gpu_name: if info.supports_display_reconciliation {
                    prismadesk_proto::with_display_reconcile_capability(&info.name)
                } else {
                    info.name.clone()
                },
                topology: accepted.then(|| state.topology.clone()),
            });
            if !accepted {
                // Give the rejection a moment to leave before the session is torn down.
                tokio::time::sleep(Duration::from_millis(300)).await;
                return Err("invalid access password".to_string());
            }
            sync_tracks(state, settings, media_tx, ctl_tx).await?;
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
                debug!(
                    track_id,
                    frame_id,
                    requested = missing_shards.len(),
                    retransmitted = found.len(),
                    "selective NACK"
                );
                for shard in found {
                    let _ = retx_tx.send(shard);
                }
            }
            VideoFeedback::SelectiveNackSubstream {
                track_id,
                frame_id,
                missing_shards,
                ..
            } => {
                let found = cache.lock().lookup(track_id, frame_id, &missing_shards);
                for shard in found {
                    let _ = retx_tx.send(shard);
                }
            }
            VideoFeedback::RequestKeyframe { track_id } => {
                if let Some(display_id) = state.tracks.get(&track_id).copied() {
                    let _ = media_tx.send(MediaCmd::ForceKeyframe { display_id });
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
                sync_tracks(state, settings, media_tx, ctl_tx).await?;
            }
        },
        ControlMessage::InputBatch(events) => {
            if !events.is_empty() {
                let _ = media_tx.send(MediaCmd::Input(events));
            }
        }
        ControlMessage::SwitchViewMode(mode) => {
            state.mapped_display_ids = None;
            state.view_mode = mode;
            sync_tracks(state, settings, media_tx, ctl_tx).await?;
        }
        ControlMessage::Power(cmd) => {
            let _ = media_tx.send(MediaCmd::Power(cmd));
        }
        ControlMessage::VirtualDisplay(cmd) => {
            let reconcile_request = match &cmd {
                VirtualDisplayCommand::ReconcileClientDisplays {
                    request_id,
                    displays,
                    ..
                } => Some((*request_id, displays.clone())),
                _ => None,
            };
            let failure_report = |detail: &str| {
                reconcile_request.as_ref().map(|(request_id, displays)| {
                    DisplayMappingReport::failed(*request_id, displays, detail)
                })
            };
            let (reply_tx, reply_rx) = oneshot::channel();
            if media_tx
                .send(MediaCmd::VirtualDisplay {
                    cmd,
                    reply: reply_tx,
                })
                .is_err()
            {
                if let Some(report) = failure_report("media thread stopped before execution") {
                    state.mapped_display_ids = Some(Vec::new());
                    remove_all_tracks_without_backend(state, ctl_tx);
                    let _ = ctl_tx.send(ControlMessage::DisplayMappingReport(report));
                }
                warn!("media thread stopped before virtual display command");
                return Ok(());
            }
            match reply_rx.await {
                Ok(Ok((new_topology, privacy_status, mapping_report))) => {
                    state.topology = new_topology.clone();
                    let _ = ctl_tx.send(ControlMessage::DisplayTopologyChanged(new_topology));
                    if let Some(report) = mapping_report {
                        let mut seen = std::collections::BTreeSet::new();
                        let mapped_ids = report
                            .entries
                            .iter()
                            .filter(|entry| entry.status != DisplayMappingStatus::Failed)
                            .filter_map(|entry| entry.applied.as_ref())
                            .filter(|display| !display.is_seamless_sandbox)
                            .map(|display| display.display_id)
                            .filter(|display_id| seen.insert(*display_id))
                            .collect();
                        state.mapped_display_ids = Some(mapped_ids);
                        let _ = ctl_tx.send(ControlMessage::DisplayMappingReport(report));
                    }
                    if let Some((
                        active,
                        curtain_monitors,
                        physical_input_blocked,
                        local_speakers_muted,
                    )) = privacy_status
                    {
                        let _ = ctl_tx.send(ControlMessage::PrivacyModeStatus {
                            active,
                            curtain_monitors,
                            physical_input_blocked,
                            local_speakers_muted,
                        });
                    }
                    sync_tracks(state, settings, media_tx, ctl_tx).await?;
                }
                Ok(Err(err)) => {
                    if let Some(report) = failure_report(&err) {
                        state.mapped_display_ids = Some(Vec::new());
                        let _ = ctl_tx.send(ControlMessage::DisplayMappingReport(report));
                        sync_tracks(state, settings, media_tx, ctl_tx).await?;
                    }
                    warn!("virtual display command failed: {err}");
                }
                Err(err) => {
                    let detail = err.to_string();
                    if let Some(report) = failure_report(&detail) {
                        state.mapped_display_ids = Some(Vec::new());
                        remove_all_tracks_without_backend(state, ctl_tx);
                        let _ = ctl_tx.send(ControlMessage::DisplayMappingReport(report));
                    }
                    warn!("virtual display command reply failed: {err}");
                }
            }
        }
        ControlMessage::Clipboard(payload) => {
            let _ = media_tx.send(MediaCmd::SetClipboard(payload));
        }
        ControlMessage::ClipboardRequest { format } => {
            let _ = media_tx.send(MediaCmd::RequestClipboard { format });
        }
        ControlMessage::AudioConfig {
            enabled,
            codec,
            sample_rate_hz,
            channels,
        } => {
            let _ = media_tx.send(MediaCmd::AudioConfig {
                enabled,
                codec,
                sample_rate_hz,
                channels,
            });
        }
        other => debug!(
            session_id = params.session_id,
            ?other,
            "ignoring control message"
        ),
    }
    Ok(())
}

/// Announces `RemoveVideoTrack` for every tracked display and clears the track map when the
/// media thread is no longer available to close encoders.
fn remove_all_tracks_without_backend(
    state: &mut CtlState,
    ctl_tx: &mpsc::UnboundedSender<ControlMessage>,
) {
    for track_id in state.tracks.keys().copied().collect::<Vec<_>>() {
        let _ = ctl_tx.send(ControlMessage::RemoveVideoTrack { track_id });
    }
    state.tracks.clear();
}

/// Resolves which `display_id`s should be streamed for `view_mode`.
///
/// For `SessionViewMode::FullDesktop`, listed `active_display_ids` are filtered against the
/// known displays; when `active_display_ids` is empty, all non-sandbox displays are streamed
/// simultaneously so multi-monitor clients immediately receive every screen, and if every display
/// is a sandbox display the first display is used as the fallback. A non-empty list whose ids are
/// all unknown yields an empty selection instead of falling back to every monitor.
/// For `SessionViewMode::SeamlessApp`, only the primary display is selected (the first non-sandbox
/// primary, else the first non-sandbox display, else the first display).
pub fn select_wanted_displays(topology: &DisplayTopology, view_mode: &SessionViewMode) -> Vec<u32> {
    let primary = topology
        .displays
        .iter()
        .find(|d| d.is_primary && !d.is_seamless_sandbox)
        .or_else(|| topology.displays.iter().find(|d| !d.is_seamless_sandbox))
        .or_else(|| topology.displays.first())
        .map(|d| d.display_id);
    let known: Vec<u32> = topology.displays.iter().map(|d| d.display_id).collect();
    match view_mode {
        SessionViewMode::FullDesktop { active_display_ids } => {
            let picked: Vec<u32> = active_display_ids
                .iter()
                .copied()
                .filter(|id| known.contains(id))
                .collect();
            if picked.is_empty() && active_display_ids.is_empty() {
                let all_non_sandbox: Vec<u32> = topology
                    .displays
                    .iter()
                    .filter(|d| !d.is_seamless_sandbox)
                    .map(|d| d.display_id)
                    .collect();
                if all_non_sandbox.is_empty() {
                    primary.into_iter().collect()
                } else {
                    all_non_sandbox
                }
            } else {
                picked
            }
        }
        SessionViewMode::SeamlessApp { .. } => primary.into_iter().collect(),
    }
}

/// Brings the track set in line with the view mode and (re)configures every encoder, announcing
/// each track to the peer. Called again whenever the peer's decoder capabilities or topology change.
///
/// Displays outside the wanted set (also filtered by `mapped_display_ids` when a reconciliation
/// report exists) lose their track via `RemoveVideoTrack`; new displays get the next track id
/// (`1`, or the highest current id plus one). Each wanted display is configured on the media
/// thread and announced with `ConfigureVideoTrack` using the negotiated profile. If streaming is
/// already on, `SetStreaming` is sent again so every track restarts on a keyframe.
///
/// # Errors
///
/// Returns an error string when the media channel is closed or a track configuration fails.
async fn sync_tracks(
    state: &mut CtlState,
    settings: &HostSettings,
    media_tx: &std_mpsc::Sender<MediaCmd>,
    ctl_tx: &mpsc::UnboundedSender<ControlMessage>,
) -> Result<(), String> {
    let view_wanted = select_wanted_displays(&state.topology, &state.view_mode);
    let wanted = if let Some(allowed) = &state.mapped_display_ids {
        view_wanted
            .into_iter()
            .filter(|id| allowed.contains(id))
            .collect()
    } else {
        view_wanted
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
            let _ = ctl_tx.send(ControlMessage::RemoveVideoTrack { track_id });
        }
    }

    let mut next_track_id = state
        .tracks
        .keys()
        .next_back()
        .map_or(1, |max| max.saturating_add(1));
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

/// Owns the platform backend on the dedicated media thread and executes [`MediaCmd`]s.
///
/// Startup creates the backend through the factory and reports its [`BackendInfo`] through
/// `init_tx` before serving commands. While streaming it wakes once per capture period (set by
/// `SetStreaming`, clamped to `15..=360` fps), captures each track, packetizes frames into
/// FEC-protected shards stamped with the shared monotonic `capture_pts_us` clock, records the
/// shards in the retransmit cache, drains up to 16 audio packets (stamping zero PTS from the same
/// clock), and polls host clipboard changes to emit `ClipboardOffer` plus `Clipboard`. While not
/// streaming it wakes every 200 ms to process commands. Multiple tracks are polled with a
/// zero timeout so an idle monitor cannot stall the others.
///
/// After [`MAX_MEDIA_FAILURES`] consecutive capture / encode failures the backend is marked failed,
/// streaming stops and a rejected `AuthResult` is sent so the peer learns why the stream ended.
/// The loop exits on `Shutdown` or when the command channel disconnects.
#[allow(clippy::too_many_arguments)]
fn media_loop(
    session_id: u64,
    factory: BackendFactory,
    settings: Arc<HostSettings>,
    rx: std_mpsc::Receiver<MediaCmd>,
    shard_tx: mpsc::UnboundedSender<Vec<EncodedVideoShard>>,
    cursor_tx: mpsc::UnboundedSender<prismadesk_proto::CursorFastUpdate>,
    audio_tx: mpsc::UnboundedSender<AudioPacket>,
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
        supports_display_reconciliation: backend.supports_display_reconciliation(),
    };
    if init_tx.send(Ok(info)).is_err() {
        return;
    }

    let packetizer = FecVideoPacketizer::new(settings.fec_overhead_percent);
    let session_epoch = Instant::now();
    let mut streaming = false;
    let mut tracks: Vec<(u16, u32)> = Vec::new();
    let mut period = Duration::from_micros(1_000_000 / 160);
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
                let result = backend.configure_track(
                    display_id,
                    caps,
                    quality,
                    target_fps,
                    max_bitrate_kbps,
                );
                if result.is_ok() {
                    backend.force_keyframe(display_id);
                }
                let _ = reply.send(result);
            }
            Ok(MediaCmd::Close { display_id }) => backend.close_track(display_id),
            Ok(MediaCmd::ForceKeyframe { display_id }) => backend.force_keyframe(display_id),
            Ok(MediaCmd::SetStreaming {
                on,
                tracks: next,
                fps,
            }) => {
                streaming = on;
                tracks = next;
                period = Duration::from_micros((1_000_000 / u64::from(fps.clamp(15, 360))).max(1));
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
            Ok(MediaCmd::Power(cmd)) => {
                if let Err(err) = backend.execute_power(cmd) {
                    warn!("power command execution failed: {err}");
                }
            }
            Ok(MediaCmd::VirtualDisplay { cmd, reply }) => {
                let outcome = backend.apply_virtual_display(cmd).map(|topo| {
                    let report = backend.take_display_mapping_report();
                    (topo, backend.privacy_mode_status(), report)
                });
                let _ = reply.send(outcome);
            }
            Ok(MediaCmd::SetClipboard(payload)) => {
                if let Err(err) = backend.set_clipboard(payload) {
                    warn!("set_clipboard failed: {err}");
                }
            }
            Ok(MediaCmd::RequestClipboard { format }) => match backend.get_clipboard(format) {
                Ok(Some(payload)) => {
                    let _ = ctl_tx.send(ControlMessage::Clipboard(payload));
                }
                Ok(None) => {}
                Err(err) => warn!("get_clipboard failed: {err}"),
            },
            Ok(MediaCmd::AudioConfig {
                enabled,
                codec,
                sample_rate_hz,
                channels,
            }) => {
                if let Err(err) = backend.configure_audio(enabled, codec, sample_rate_hz, channels)
                {
                    warn!("configure_audio failed: {err}");
                }
            }
            Ok(MediaCmd::Shutdown) => break,
            Err(std_mpsc::RecvTimeoutError::Timeout) => {}
            Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
        }

        if streaming && Instant::now() >= next_tick {
            next_tick = Instant::now() + period;
            let capture_pts_us = session_epoch.elapsed().as_micros() as u64;
            let multi_track = tracks.len() > 1;
            let single_timeout_ms = ((period.as_millis() as u32) / 2).clamp(1, 8);

            for (idx, &(track_id, display_id)) in tracks.iter().enumerate() {
                // Avoid serial idle monitor stalls across 2..N monitors: non-blocking poll (`0`)
                // whenever streaming multiple tracks or after the first track.
                let timeout_ms = if multi_track || idx > 0 {
                    0
                } else {
                    single_timeout_ms
                };
                match backend.capture_and_encode(display_id, timeout_ms) {
                    Ok(frames) => {
                        failures = 0;
                        if let Some(cursor) = backend.take_cursor(display_id) {
                            let _ = cursor_tx.send(cursor);
                        }
                        for frame in frames {
                            match packetizer.packetize_frame_with_pts(
                                track_id,
                                frame.substream_id,
                                frame.frame_id,
                                frame.is_keyframe,
                                frame.is_intra_refresh,
                                frame.host_encode_us,
                                frame.format_tag,
                                capture_pts_us,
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

            // Drain up to 16 queued 5ms host audio packets and lock their PTS to the shared monotonic clock.
            for _ in 0..16 {
                let Some(mut pkt) = backend.poll_audio() else {
                    break;
                };
                if pkt.capture_pts_us == 0 {
                    pkt.capture_pts_us = session_epoch.elapsed().as_micros() as u64;
                }
                let _ = audio_tx.send(pkt);
            }

            // Poll local host clipboard changes (echo-suppressed) and emit offer + payload.
            if let Some((sequence, formats, byte_len, payload)) = backend.poll_clipboard_change() {
                let _ = ctl_tx.send(ControlMessage::ClipboardOffer {
                    sequence,
                    formats,
                    byte_len,
                });
                let _ = ctl_tx.send(ControlMessage::Clipboard(payload));
            }
        }
    }
    info!(
        session_id,
        injected = backend.injected_input_count(),
        "media thread stopped"
    );
}

/// Constant-time 32-byte digest comparison (no data-dependent branches or early return).
fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    std::hint::black_box(diff) == 0
}

/// Constant-time password proof verification. Only the **session-bound salted** proof
/// `SHA256(password || session_id_be)` is accepted; the unsalted `SHA256(password)` form is a
/// static, cross-session replayable value and is rejected unless `session_id == 0` (legacy peers
/// that cannot bind the session id).
fn verify_password(expected: Option<&str>, proof: &[u8; 32], session_id: u64) -> bool {
    // `None` or an empty string both mean the host is left open (passwordless access).
    let Some(password) = expected.filter(|password| !password.is_empty()) else {
        return true;
    };
    let salted = direct_lan_psk(password, session_id);
    let ok_salted = ct_eq_32(proof, &salted);
    if session_id == 0 {
        let unsalted: [u8; 32] = Sha256::digest(password.as_bytes()).into();
        return ok_salted | ct_eq_32(proof, &unsalted);
    }
    ok_salted
}

/// Computes `SHA256(password || session_id_be)`: the shared secret of a PSK direct-LAN session.
///
/// The same digest is the session-bound password proof sent in `Authenticate` and matches
/// `ClientSession::hash_password_proof` on the connecting side.
pub fn direct_lan_psk(password: &str, session_id: u64) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(password.as_bytes());
    hasher.update(session_id.to_be_bytes());
    hasher.finalize().into()
}

/// Returns the current Unix time in microseconds, or `0` if the clock is earlier than the
/// epoch.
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
    use prismadesk_proto::DisplayDescriptor;

    #[test]
    fn password_check_matches_client_core_proofs_in_constant_time() {
        let session_id = 0x1234_5678_9abc_def0;
        let salted = ClientSession::hash_password_proof("s3cret", session_id);
        assert!(verify_password(Some("s3cret"), &salted, session_id));
        assert!(!verify_password(Some("other"), &salted, session_id));
        // A static unsalted proof must NOT authenticate a real session (cross-session replay).
        let unsalted: [u8; 32] = Sha256::digest(b"s3cret").into();
        assert!(!verify_password(Some("s3cret"), &unsalted, session_id));
        // Legacy peers that cannot bind a session id (session_id == 0) may still use it.
        assert!(verify_password(Some("s3cret"), &unsalted, 0));
        assert!(verify_password(None, &[0u8; 32], session_id));
        assert!(verify_password(Some(""), &[0u8; 32], session_id));
    }

    #[test]
    fn direct_lan_psk_is_the_salted_password_proof() {
        let session_id = 42;
        assert_eq!(
            direct_lan_psk("pw", session_id),
            ClientSession::hash_password_proof("pw", session_id)
        );
    }

    #[test]
    fn empty_active_display_ids_streams_all_non_sandbox_monitors_simultaneously() {
        let mk = |id: u32, primary: bool, sandbox: bool, x: i32| DisplayDescriptor {
            display_id: id,
            name: format!("DISPLAY{id}"),
            gpu_adapter_name: "RTX 5070 Ti".into(),
            is_primary: primary,
            is_virtual_idd: sandbox,
            is_seamless_sandbox: sandbox,
            desktop_x: x,
            desktop_y: 0,
            width: 3840,
            height: 2160,
            refresh_hz: 160,
            dpi_scale_percent: 150,
            hdr_enabled: false,
        };
        let topo = DisplayTopology {
            displays: vec![
                mk(0, true, false, 0),
                mk(1, false, false, 3840),
                mk(2, false, false, 7680),
                mk(3, false, false, 11520),
                mk(100, false, true, 16384),
            ],
            privacy_blank_screen: false,
        };
        let wanted = select_wanted_displays(
            &topo,
            &SessionViewMode::FullDesktop {
                active_display_ids: Vec::new(),
            },
        );
        assert_eq!(wanted, vec![0, 1, 2, 3]);

        let removed_selection = select_wanted_displays(
            &topo,
            &SessionViewMode::FullDesktop {
                active_display_ids: vec![999],
            },
        );
        assert!(
            removed_selection.is_empty(),
            "an explicitly removed display must not fall back to streaming every monitor"
        );
    }
}
