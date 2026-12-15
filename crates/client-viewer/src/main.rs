//! Minimal PrismaDesk viewer.
//!
//! Connects through `prismadesk-client-core` like any other client, receives encoded frames from
//! `SessionCallbacks::on_video_frame`, decodes them with an `ffmpeg` subprocess (software
//! decode) and paints the newest decoded frame into a plain Win32 GDI window.
//!
//! Usage (three terminals, same cluster key / password / device id):
//!
//!     prismadesk-serverd --signaling-bind 127.0.0.1:21116 --stun-primary-bind 127.0.0.1:21117
//!         --stun-secondary-bind 127.0.0.1:21118 --relay-udp-bind 127.0.0.1:21119 --cluster-key KEY
//!     prismadesk-host --server 127.0.0.1:21116 --stun-primary 127.0.0.1:21117
//!         --stun-secondary 127.0.0.1:21118 --device-id win-host-rtx5070ti --cluster-key KEY
//!         --password PW
//!     prismadesk-viewer --device-id win-host-rtx5070ti --cluster-key KEY --password PW
//!
//! Scope: one display, video plus mouse and keyboard forwarding. No cursor overlay, no audio,
//! no IME text. Ctrl+Shift+Q (or the close button) quits; every other key goes to the host.

// This helper binary is only an entry-point wrapper; allow items that are only reached
// through `main` (which test builds and some IDE analyses do not treat as a live root).
#![allow(dead_code)]

#[cfg_attr(not(windows), allow(dead_code))]
mod decoder;
#[cfg(windows)]
mod window;

#[cfg(not(windows))]
fn main() {
    eprintln!("prismadesk-viewer requires Windows (Win32 GDI window); use prismadesk-desktop on macOS.");
    std::process::exit(1);
}

#[cfg(windows)]
use win_app::main;

#[cfg(windows)]
mod win_app {
    use super::{decoder, window};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
    use std::sync::mpsc;
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use anyhow::{Context, Result, anyhow};
    use clap::Parser;
    use prismadesk_client_core::{
        AssembledVideoFrame, ClientCodecCapabilitiesSpec, ClientSession, ConnectOptions,
        SeamlessStateStore, SessionCallbacks, SessionConnectionState,
    };
    use prismadesk_net::DeviceIdentity;
    use prismadesk_proto::{InputEvent, RelayNodeConfig, ServerClusterConfig, SessionViewMode};
    use tracing::{info, warn};
    use tracing_subscriber::EnvFilter;

    use crate::decoder::{Counters, FrameSlot, VideoChunk};
    use crate::window::{InputSink, ViewerWindow};

/// Warn when the decoder falls this many encoded frames behind the network.
const QUEUE_WARN_DEPTH: u64 = 120;

#[derive(Debug, Parser)]
#[command(
    name = "prismadesk-viewer",
    about = "Minimal PrismaDesk viewer: client-core video callback -> FFmpeg decode -> Win32 window"
)]
struct Args {
    /// Signaling server address (`host:port`).
    #[arg(long, default_value = "127.0.0.1:21116")]
    server: String,

    /// Primary STUN probe server (`host:port`).
    #[arg(long, default_value = "127.0.0.1:21117")]
    stun_primary: String,

    /// Secondary STUN probe server (`host:port`).
    #[arg(long, default_value = "127.0.0.1:21118")]
    stun_secondary: String,

    /// Self-hosted UDP relay (`host:port`).
    #[arg(long, default_value = "127.0.0.1:21119")]
    relay_udp: String,

    /// Optional private cluster access key.
    #[arg(long)]
    cluster_key: Option<String>,

    /// Device ID of the Windows host to view.
    #[arg(long, default_value = "win-host-rtx5070ti")]
    device_id: String,

    /// Host access password (empty when the host runs without one).
    #[arg(long, default_value = "")]
    password: String,

    /// Host display ID to stream.
    #[arg(long, default_value_t = 0)]
    display: u32,

    /// Highest frame rate the host may stream to this viewer.
    #[arg(long, default_value_t = 60)]
    max_fps: u16,

    /// FFmpeg executable used as the software decoder.
    #[arg(long, default_value = "ffmpeg")]
    ffmpeg: String,

    /// Exit automatically after this many seconds (smoke tests).
    #[arg(long)]
    secs: Option<u64>,

    /// Write the first decoded frame to this 32-bit BMP file.
    #[arg(long)]
    snapshot: Option<PathBuf>,
}

async fn connect(
    args: &Args,
    tx: mpsc::Sender<VideoChunk>,
    counters: &Arc<Counters>,
) -> Result<Arc<ClientSession>> {
    let cluster = ServerClusterConfig {
        signaling_endpoint: args.server.clone(),
        stun_primary: args.stun_primary.clone(),
        stun_secondary: args.stun_secondary.clone(),
        relay_nodes: vec![RelayNodeConfig {
            region_name: "self-hosted".into(),
            udp_endpoint: args.relay_udp.clone(),
            tls443_endpoint: None,
        }],
        cluster_access_key: args.cluster_key.clone(),
    };
    // FFmpeg's software HEVC decoder handles native 4:4:4, so the host may send it. Dual-NV12
    // needs a chroma-reconstruction shader this viewer does not have, and 10-bit is not needed.
    let capabilities = ClientCodecCapabilitiesSpec {
        supports_hevc_444_hw: true,
        supports_av1_444_hw: false,
        supports_dual_nv12_shader: false,
        supports_hdr10: false,
        max_refresh_hz: args.max_fps.max(30),
    };

    let counters = Arc::clone(counters);
    let track = AtomicU16::new(u16::MAX);
    let warned_aux = AtomicBool::new(false);
    let callbacks = SessionCallbacks {
        on_video_frame: Some(Arc::new(move |frame: &AssembledVideoFrame| {
            let seen = track.load(Ordering::Relaxed);
            if seen == u16::MAX {
                track.store(frame.track_id, Ordering::Relaxed);
            } else if seen != frame.track_id {
                return; // the host opened another track; this viewer shows one display
            }
            if frame.aux_chroma_bitstream.is_some() && !warned_aux.swap(true, Ordering::Relaxed) {
                warn!(
                    "ignoring Dual-NV12 chroma substream; this viewer handles single-stream video only"
                );
            }
            counters.received.fetch_add(1, Ordering::Relaxed);
            counters.queue_depth.fetch_add(1, Ordering::Relaxed);
            let chunk = VideoChunk {
                bitstream: frame.primary_bitstream.clone(),
                width: frame.width,
                height: frame.height,
                is_keyframe: frame.is_keyframe,
                codec: frame.codec,
            };
            if tx.send(chunk).is_err() {
                counters.queue_depth.fetch_sub(1, Ordering::Relaxed);
            }
        })),
        ..SessionCallbacks::default()
    };

    let identity = DeviceIdentity::generate();
    ClientSession::connect_via_cluster(
        &cluster,
        &identity,
        "prismadesk-viewer",
        "PrismaDesk Minimal Viewer",
        ConnectOptions {
            target_device_id: args.device_id.clone(),
            password: args.password.clone(),
            view_mode: SessionViewMode::FullDesktop {
                active_display_ids: vec![args.display],
            },
            capabilities,
            prefer_relay_standby: true,
        },
        Arc::new(SeamlessStateStore::new()),
        callbacks,
    )
    .await
    .with_context(|| format!("failed to connect to host '{}'", args.device_id))
}

fn spawn_stats(
    session: Arc<ClientSession>,
    counters: Arc<Counters>,
    stop: Arc<AtomicBool>,
    ended: Arc<AtomicBool>,
    started: Instant,
) -> Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("viewer-stats".into())
        .spawn(move || {
            let mut next_tick = Instant::now() + Duration::from_secs(1);
            let mut previous_tick = Instant::now();
            let mut previous_decoded = 0u64;
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(50));
                let now = Instant::now();
                if now < next_tick {
                    continue;
                }
                next_tick += Duration::from_secs(1);
                let interval = now.duration_since(previous_tick).as_secs_f32().max(0.001);
                previous_tick = now;

                let stats = session.stats();
                let decoded = counters.decoded.load(Ordering::Relaxed);
                let decode_fps = (decoded - previous_decoded) as f32 / interval;
                previous_decoded = decoded;
                let queued = counters.queue_depth.load(Ordering::Relaxed);
                info!(
                    t = started.elapsed().as_secs(),
                    state = ?stats.state,
                    tier = ?stats.active_tier,
                    relayed = stats.is_relayed,
                    rtt_ms = stats.rtt_ms,
                    net_fps = stats.fps,
                    mbps = stats.bitrate_mbps,
                    codec = ?stats.active_codec,
                    chroma = ?stats.active_chroma,
                    received = counters.received.load(Ordering::Relaxed),
                    queued,
                    decoded,
                    decode_fps,
                    displayed = counters.displayed.load(Ordering::Relaxed),
                    inputs = counters.input_sent.load(Ordering::Relaxed),
                    "viewer stats"
                );
                if matches!(
                    stats.state,
                    SessionConnectionState::Disconnected | SessionConnectionState::Failed
                ) {
                    ended.store(true, Ordering::Relaxed);
                }
                if queued > QUEUE_WARN_DEPTH {
                    warn!(
                        queued,
                        "decoder is falling behind the network; latency is growing"
                    );
                }
            }
        })
        .context("spawn stats thread")
}

pub(super) fn main() -> Result<()> {
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let started = Instant::now();
    let counters = Arc::new(Counters::default());
    let slot = Arc::new(FrameSlot::new());
    let stop = Arc::new(AtomicBool::new(false));
    let ended = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<VideoChunk>();

    let runtime = tokio::runtime::Runtime::new().context("build tokio runtime")?;
    let session = runtime.block_on(connect(&args, tx, &counters))?;
    info!(
        device_id = %args.device_id,
        display = args.display,
        "connected; waiting for the first keyframe"
    );

    let decoder_thread = {
        let slot = Arc::clone(&slot);
        let counters = Arc::clone(&counters);
        let stop = Arc::clone(&stop);
        let ffmpeg = args.ffmpeg.clone();
        std::thread::Builder::new()
            .name("ffmpeg-writer".into())
            .spawn(move || decoder::run(rx, slot, counters, &ffmpeg, stop))
            .context("spawn decoder thread")?
    };
    let stats_thread = spawn_stats(
        Arc::clone(&session),
        Arc::clone(&counters),
        Arc::clone(&stop),
        Arc::clone(&ended),
        started,
    )?;

    let input_sink: InputSink = {
        let session = Arc::clone(&session);
        let counters = Arc::clone(&counters);
        Arc::new(move |events: Vec<InputEvent>| {
            counters
                .input_sent
                .fetch_add(events.len() as u64, Ordering::Relaxed);
            if session.send_input_batch(events).is_err() {
                warn!("input events dropped: session is not running");
            }
        })
    };

    let deadline = args.secs.map(|secs| started + Duration::from_secs(secs));
    let mut viewer: Option<ViewerWindow> = None;
    let mut snapshot_pending = args.snapshot.clone();
    let mut result: Result<()> = Ok(());

    loop {
        if let Some(window) = viewer.as_mut()
            && !window.pump()
        {
            break;
        }
        if let Some(frame) = slot.take(Duration::from_millis(8)) {
            if viewer.is_none() {
                let title = format!(
                    "PrismaDesk Viewer - {} (display {}) - Ctrl+Shift+Q to quit",
                    args.device_id, args.display
                );
                match ViewerWindow::create(
                    &title,
                    frame.width,
                    frame.height,
                    Arc::clone(&input_sink),
                    args.display as u64,
                ) {
                    Ok(window) => {
                        let (left, top, right, bottom) = window.window_rect();
                        info!(
                            left,
                            top,
                            right,
                            bottom,
                            source_width = frame.width,
                            source_height = frame.height,
                            "viewer window created"
                        );
                        viewer = Some(window);
                    }
                    Err(err) => {
                        result = Err(err.context("create viewer window"));
                        break;
                    }
                }
            }
            if let Some(path) = snapshot_pending.take() {
                if let Err(err) = window::write_bmp(&path, &frame) {
                    result = Err(anyhow::Error::new(err)
                        .context(format!("write snapshot to {}", path.display())));
                    break;
                }
                info!(path = %path.display(), "wrote first-frame snapshot");
            }
            if let Some(window) = viewer.as_mut() {
                window.set_frame(frame);
                counters.displayed.fetch_add(1, Ordering::Relaxed);
            }
        } else if slot.is_closed() {
            result = Err(anyhow!(
                "decoder stopped before the next frame; is '{}' installed and on PATH?",
                args.ffmpeg
            ));
            break;
        }
        if ended.load(Ordering::Relaxed) {
            result = Err(anyhow!(
                "session ended (host disconnected or transport failed)"
            ));
            break;
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            break;
        }
    }

    stop.store(true, Ordering::Relaxed);
    let _ = stats_thread.join();
    session.disconnect();
    let echoes_dropped = viewer.as_ref().map_or(0, ViewerWindow::echoes_dropped);
    drop(viewer);
    let _ = decoder_thread.join();
    runtime.shutdown_timeout(Duration::from_secs(2));
    info!(
        received = counters.received.load(Ordering::Relaxed),
        decoded = counters.decoded.load(Ordering::Relaxed),
        displayed = counters.displayed.load(Ordering::Relaxed),
        echoes_dropped,
        "viewer stopped"
    );
    result
}
}
