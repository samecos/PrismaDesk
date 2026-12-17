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
//!
//! This is a Windows-only helper binary (`prismadesk-viewer`). On other platforms `main`
//! prints an error and exits; use `prismadesk-desktop` on macOS. `--secs` and `--snapshot`
//! exist for automated smoke tests.

// This helper binary is only an entry-point wrapper; allow items that are only reached
// through `main` (which test builds and some IDE analyses do not treat as a live root).
#![allow(dead_code)]
// Release builds are GUI executables: hide the extra console window when double-clicked.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

/// FFmpeg subprocess decoder and decoded-frame handoff used by the viewer.
#[cfg_attr(not(windows), allow(dead_code))]
mod decoder;
/// Win32 GDI window, frame painting and input forwarding (Windows only).
#[cfg(windows)]
mod window;

/// Prints a platform error and exits with status 1 on non-Windows targets.
#[cfg(not(windows))]
fn main() {
    eprintln!("prismadesk-viewer requires Windows (Win32 GDI window); use prismadesk-desktop on macOS.");
    std::process::exit(1);
}

#[cfg(windows)]
use win_app::main;

/// Windows entry point: connects the session, spawns decoder and stats threads, and runs the
/// window message loop.
#[cfg(windows)]
mod win_app {
    /// Attaches to the launching terminal's console in release (`windows` subsystem) builds.
    ///
    /// Explorer launches have no parent console; the failed call is harmless.
    fn attach_parent_console() {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn AttachConsole(process_id: u32) -> i32;
        }
        // SAFETY: best-effort Win32 call with no pointers; `ATTACH_PARENT_PROCESS` is 0xFFFFFFFF.
        unsafe {
            let _ = AttachConsole(0xFFFF_FFFF);
        }
    }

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

/// Warn when the decoder falls this many encoded frames behind the network (about two
/// seconds at 60 fps).
const QUEUE_WARN_DEPTH: u64 = 120;

/// Command-line options for `prismadesk-viewer`.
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

/// Connects to the host through the cluster (signalling, STUN and self-hosted relay).
///
/// Builds the codec capabilities this software decoder can handle, installs a video
/// callback that latches the first `track_id`, counts frames and forwards primary
/// bitstreams to the decoder channel, and waits for the session to come up.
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
            // No TCP 443 fallback endpoint for this dev viewer.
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
        // The FFmpeg subprocess decodes H.264 4:2:0 whenever this viewer can decode anything;
        // keep the legacy advertisement so older hosts stay compatible.
        supports_420: None,
    };

    let counters = Arc::clone(counters);
    let track = AtomicU16::new(u16::MAX);
    let warned_aux = AtomicBool::new(false);
    let callbacks = SessionCallbacks {
        on_video_frame: Some(Arc::new(move |frame: &AssembledVideoFrame| {
            // Latch the first track id; frames from any other track are ignored.
            let seen = track.load(Ordering::Relaxed);
            if seen == u16::MAX {
                track.store(frame.track_id, Ordering::Relaxed);
            } else if seen != frame.track_id {
                return; // the host opened another track; this viewer shows one display
            }
            // Warn once if the host sends a Dual-NV12 chroma substream; this viewer cannot
            // reconstruct it and keeps only the primary bitstream.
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
            // The decoder thread decrements `queue_depth` when it dequeues the chunk; undo the
            // increment here if the channel is already closed.
            if tx.send(chunk).is_err() {
                counters.queue_depth.fetch_sub(1, Ordering::Relaxed);
            }
        })),
        ..SessionCallbacks::default()
    };

    // Fresh identity per run; the viewer does not persist device credentials.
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
            // TOFU host-key pinning is not persisted by this minimal viewer yet.
            expected_host_pubkey: None,
        },
        Arc::new(SeamlessStateStore::new()),
        callbacks,
    )
    .await
    .with_context(|| format!("failed to connect to host '{}'", args.device_id))
}

/// Spawns a thread that logs session and pipeline statistics once per second.
///
/// The thread polls `stop` every 50 ms, accumulates decode FPS from the `decoded` counter,
/// sets `ended` when the session reaches `Disconnected` or `Failed`, and warns while the
/// decoder queue is deeper than [`QUEUE_WARN_DEPTH`] frames.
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
                // Advance the schedule by exactly one second so the cadence does not drift
                // with the polling loop.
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

/// Runs the viewer: parses arguments, connects, starts the decoder and stats threads, and
/// pumps the window until it is closed, the `--secs` deadline passes, the decoder stops or
/// the session ends.
///
/// On shutdown it stops the stats thread, disconnects the session, drops the window, joins
/// the decoder thread and shuts the tokio runtime down with a 2 s timeout.
pub(super) fn main() -> Result<()> {
    attach_parent_console();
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
    // The window is created lazily from the first decoded frame, which supplies its size.
    let mut viewer: Option<ViewerWindow> = None;
    let mut snapshot_pending = args.snapshot.clone();
    let mut result: Result<()> = Ok(());

    loop {
        if let Some(window) = viewer.as_mut()
            && !window.pump()
        {
            break;
        }
        // Wait briefly for the newest decoded frame; the rest of the loop pumps the window.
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
            // The decoder thread closed the slot after FFmpeg failed to start or exited.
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

    // Signal both background threads, disconnect the session, read the window drop counter
    // before dropping the window, and let the decoder finish.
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
