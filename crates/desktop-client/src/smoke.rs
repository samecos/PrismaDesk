//! Window-less run modes used to verify a build on a machine without a desktop session.
//!
//! These modes back `--smoke-host`, `--console-host` (Windows only) and `--smoke-connect` from
//! `main.rs` and never create an egui window. `host` runs the embedded `HostAgent` together
//! with LAN discovery for a fixed number of seconds; `console_host` is the long-running host
//! worker spawned by the Windows service inside the active console session and reloads its
//! configuration file when the desktop UI saves settings; `connect` opens a real viewer
//! session, decodes every remote track and prints periodic statistics.
//!
//! Each entry point builds its own multi-threaded tokio runtime and blocks until the run ends.
//! Status is printed to stdout and errors are returned to `main`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use prismadesk_proto::{DEFAULT_LAN_DISCOVERY_PORT, InputEvent, MouseButton, SessionViewMode};

use crate::config::AppConfig;
use crate::decode::find_ffmpeg;
use crate::discovery::{Beacon, Discovery};
use crate::host::{HostAgent, HostStatus, backend_factory, settings_from_config};
use crate::viewer::{self, ConnectRequest, MultiTrackSink, ViewerSinks};

/// Runs the host side and discovery for `secs` seconds, printing what they see.
///
/// Starts a `HostAgent` with `allow_incoming` taken from `cfg.is_hosting_enabled()`, builds the
/// LAN beacon with the matching capability flags, and starts `Discovery` in announcing mode only
/// when hosting is enabled (otherwise passive). Prints one status line per second with the
/// registration state, direct-LAN listener, session count, last error and discovered peers, then
/// stops the agent.
///
/// # Errors
///
/// Returns an error when the tokio runtime cannot be built.
pub fn host(cfg: AppConfig, secs: u64) -> Result<(), Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let status = Arc::new(Mutex::new(HostStatus::default()));
    let cluster = cfg.server.to_cluster();
    let identity = cfg.identity();
    let allow_incoming = cfg.is_hosting_enabled();
    let agent = HostAgent::start(
        runtime.handle(),
        Arc::new(settings_from_config(&cfg)),
        cluster.clone(),
        identity.clone(),
        allow_incoming,
        cfg.direct_port,
        Arc::clone(&status),
        backend_factory(cfg.ffmpeg.clone()),
    );
    let mut beacon = Beacon::new(cfg.device_id.clone(), cfg.device_name.clone());
    beacon.has_password = !cfg.password.is_empty();
    beacon.signaling = cluster.map(|c| c.signaling_endpoint);
    beacon.direct_port = if allow_incoming { cfg.direct_port } else { 0 };
    beacon.public_key_x25519 = allow_incoming.then(|| identity.public_bytes());
    // Discovery is optional for a smoke run: a bind failure (for example port 21120 already in
    // use) only leaves `discovery` as `None`.
    let discovery =
        Discovery::start_with_mode(beacon, DEFAULT_LAN_DISCOVERY_PORT, allow_incoming).ok();
    println!(
        "host smoke: device_id={} allow_incoming={} direct_port={} discovery={}",
        cfg.device_id,
        allow_incoming,
        cfg.direct_port,
        discovery.is_some()
    );

    runtime.block_on(async {
        for second in 1..=secs {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let st = status.lock().clone();
            let peers: Vec<String> = discovery
                .as_ref()
                .map(Discovery::peers)
                .unwrap_or_default()
                .iter()
                .map(|p| format!("{}@{}", p.beacon.device_id, p.addr))
                .collect();
            println!(
                "[{second}s] registered={} direct={}:{} sessions={} error={:?} peers={peers:?}",
                st.registered,
                st.direct_listening,
                st.direct_port,
                st.sessions.len(),
                st.last_error
            );
        }
    });
    agent.stop();
    Ok(())
}

/// Long-running headless host worker spawned inside the active Windows session by
/// `PrismaDeskService` (`--console-host`).
///
/// Starts a `HostAgent` and LAN discovery respecting `cfg.is_hosting_enabled()`. Every second it
/// publishes the live host state into the beacon (the bound direct port while the listener is
/// running, and the busy flag while sessions exist). It automatically hot-reloads `cfg_path`
/// whenever the file's modification time changes (for example when the user saves updated settings
/// or switches back to strict `ControllerOnly` mode in the desktop GUI).
///
/// # Errors
///
/// Returns an error only when the tokio runtime cannot be built; the loop runs until the process
/// is terminated by the service supervisor.
#[cfg(windows)]
pub fn console_host(
    mut cfg: AppConfig,
    cfg_path: std::path::PathBuf,
) -> Result<(), Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let status = Arc::new(Mutex::new(HostStatus::default()));

    // Starts a fresh host agent and discovery pair; discovery failures are non-fatal.
    let start_pair = |c: &AppConfig| {
        let cluster = c.server.to_cluster();
        let identity = c.identity();
        let allow = c.is_hosting_enabled();
        let agent = HostAgent::start(
            runtime.handle(),
            Arc::new(settings_from_config(c)),
            cluster.clone(),
            identity.clone(),
            allow,
            c.direct_port,
            Arc::clone(&status),
            backend_factory(c.ffmpeg.clone()),
        );
        let mut beacon = Beacon::new(c.device_id.clone(), c.device_name.clone());
        beacon.has_password = !c.password.is_empty();
        beacon.signaling = cluster.map(|cl| cl.signaling_endpoint);
        beacon.direct_port = if allow { c.direct_port } else { 0 };
        beacon.public_key_x25519 = allow.then(|| identity.public_bytes());
        let discovery = Discovery::start_with_mode(beacon, DEFAULT_LAN_DISCOVERY_PORT, allow).ok();
        (agent, discovery)
    };

    let (mut agent, mut discovery) = start_pair(&cfg);
    // Remember the configuration file's modification time to detect saves from the UI.
    let mut last_mtime = std::fs::metadata(&cfg_path).and_then(|m| m.modified()).ok();

    runtime.block_on(async {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let st = status.lock().clone();
            if let Some(disc) = &discovery {
                // Publish live listener state so a stale direct port is withdrawn once the
                // listener stops.
                disc.update_beacon(|b| {
                    b.direct_port = if st.direct_listening {
                        st.direct_port
                    } else {
                        0
                    };
                    b.busy = !st.sessions.is_empty();
                });
            }
            let cur_mtime = std::fs::metadata(&cfg_path).and_then(|m| m.modified()).ok();
            if cur_mtime.is_some() && cur_mtime != last_mtime {
                last_mtime = cur_mtime;
                // Reload and honor the user's saved role mode (`ControllerOnly` vs `HostOrPeer`)
                // instead of overriding an explicit switch back to controller-only mode.
                let (reloaded, _) = crate::config::load_or_create_at(Some(&cfg_path));
                cfg = reloaded;
                agent.stop();
                if let Some(mut d) = discovery.take() {
                    d.stop();
                }
                *status.lock() = HostStatus::default();
                let pair = start_pair(&cfg);
                agent = pair.0;
                discovery = pair.1;
            }
        }
    });
    Ok(())
}

/// Connects to "lan:IP:PORT" or to a device id through the configured server, decodes all remote
/// display tracks simultaneously, prints stats for `secs` seconds and succeeds only when at least
/// one frame was decoded.
///
/// The target is resolved by `viewer::route_for`. Background threads drain queued audio packets
/// and sample presented video PTS every 5 ms so A/V skew reflects real playback instead of the
/// 1 Hz stats loop. With `send_input` it also sends an absolute mouse move, a left click and an
/// "A" key press/release every second to the primary display (or the first display when none is
/// primary). When `PRISMADESK_SMOKE_DISPLAY` holds a numeric display id, the session switches to
/// that single display after connecting. When `PRISMADESK_SMOKE_PPM` names a file, the last
/// decoded frame is written there as a binary PPM (P6).
///
/// # Errors
///
/// Returns an error when the route cannot be resolved, connecting fails, sending input fails,
/// the PPM file cannot be written, or the session ends without decoding a frame.
pub fn connect(
    cfg: AppConfig,
    target: &str,
    secs: u64,
    send_input: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    crate::local_displays::refresh_platform_display_metrics();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let route = viewer::route_for(&cfg, target)?;
    let tracks = MultiTrackSink::new(find_ffmpeg(&cfg.ffmpeg), None);
    #[cfg(target_os = "macos")]
    let smoke_zerocopy = std::env::var("PRISMADESK_SMOKE_ZEROCOPY")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "on"));
    let events = Arc::new(Mutex::new(Vec::new()));
    let cursor_slot = viewer::RemoteCursorSlot::new(None);
    let viewer_sess = runtime.block_on(viewer::connect(
        &cfg,
        &cfg.identity(),
        ConnectRequest {
            route,
            password: cfg.password.clone(),
            label: target.to_string(),
            pinned_host_pubkey: None,
            known_lan_platform: None,
        },
        ViewerSinks {
            tracks: Arc::clone(&tracks),
            events,
            cursor: Some(Arc::clone(&cursor_slot)),
            audio_sink: None,
        },
    ))?;
    let session = Arc::clone(&viewer_sess.session);
    println!("connected to {target}");
    if let Some(topo) = session.topology() {
        for d in &topo.displays {
            println!(
                "  display id={} name=\"{}\" {}x{} @{}Hz primary={}",
                d.display_id, d.name, d.width, d.height, d.refresh_hz, d.is_primary
            );
        }
        // Optional display selection for automated checks: a numeric display id switches the
        // session to that single display.
        if let Ok(want) = std::env::var("PRISMADESK_SMOKE_DISPLAY")
            && let Ok(did) = want.parse::<u32>()
        {
            let _ = session.switch_view_mode(SessionViewMode::FullDesktop {
                active_display_ids: vec![did],
            });
            println!("  switched to display_id={did}");
        }
    }

    let started = Instant::now();
    let av_clock = crate::audio_out::AvSyncClock::new();
    let audio_player = Arc::new(crate::audio_out::AudioPlayer::spawn(Arc::clone(&av_clock)));
    audio_player.set_muted(!cfg.audio_enabled);
    let viewer_sess = Arc::new(Mutex::new(viewer_sess));
    // Continuously drain the bounded audio queue into the WASAPI renderer (5ms cadence) so the
    // measured A/V skew reflects real production behavior instead of the 1 Hz stats loop.
    // Audio drain thread spawn failure is non-fatal for a smoke run.
    let audio_drain = {
        let player = Arc::clone(&audio_player);
        let sink = Arc::clone(&viewer_sess);
        std::thread::Builder::new()
            .name("prisma-smoke-audio".into())
            .spawn(move || {
                while started.elapsed() < Duration::from_secs(secs + 2) {
                    let packets = sink.lock().drain_audio_packets();
                    for pkt in packets {
                        player.push_packet(pkt);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            })
            .ok()
    };
    // Continuously record the newest presented video PTS per track so `AvSyncClock` compares true
    // presentation instants instead of a 1 Hz stale sample.
    let video_pts_probe = {
        let tracks_probe = Arc::clone(&tracks);
        let clock = Arc::clone(&av_clock);
        std::thread::Builder::new()
            .name("prisma-smoke-vpts".into())
            .spawn(move || {
                while started.elapsed() < Duration::from_secs(secs + 2) {
                    for (tid, _meta, slot) in tracks_probe.track_snapshots() {
                        #[cfg(target_os = "macos")]
                        if smoke_zerocopy {
                            slot.set_gpu_surface_enabled(true);
                        }
                        let pts = slot.last_capture_pts_us();
                        if pts > 0 {
                            clock.record_track_video_pts(tid, pts);
                        }
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            })
            .ok()
    };
    let mut sent = 0u64;
    let mut last_ready = None;
    while started.elapsed() < Duration::from_secs(secs) {
        std::thread::sleep(Duration::from_secs(1));
        let mut total_decoded = 0u64;
        let mut first_dec = crate::decode::DecoderInfo::default();
        let mut first_err = None;
        for (tid, _meta, slot) in tracks.track_snapshots() {
            #[cfg(target_os = "macos")]
            if smoke_zerocopy {
                slot.set_gpu_surface_enabled(true);
            }
            total_decoded += slot.decoded();
            if first_dec.backend.is_empty() {
                first_dec = slot.decoder_info();
            }
            if first_err.is_none() {
                first_err = slot.error();
            }
            while let Some(ready) = slot.take() {
                let pts = slot.last_capture_pts_us();
                if pts > 0 {
                    av_clock.record_track_video_pts(tid, pts);
                }
                last_ready = Some(ready);
            }
        }

        if send_input {
            let surface_id = session
                .topology()
                .and_then(|t| {
                    t.displays
                        .iter()
                        .find(|d| d.is_primary)
                        .or(t.displays.first())
                        .map(|d| d.display_id as u64)
                })
                .unwrap_or(0);
            let events = vec![
                InputEvent::MouseMoveAbsolute {
                    surface_id,
                    norm_x: 0.25,
                    norm_y: 0.25,
                },
                InputEvent::MouseButton {
                    surface_id,
                    button: MouseButton::Left,
                    pressed: true,
                },
                InputEvent::MouseButton {
                    surface_id,
                    button: MouseButton::Left,
                    pressed: false,
                },
                InputEvent::KeyboardKey {
                    scancode: 0x1E,
                    vk_code: 0x41,
                    pressed: true,
                    is_extended: false,
                },
                InputEvent::KeyboardKey {
                    scancode: 0x1E,
                    vk_code: 0x41,
                    pressed: false,
                    is_extended: false,
                },
            ];
            sent += events.len() as u64;
            session
                .send_input_batch(events)
                .map_err(|e| e.to_string())?;
        }
        let st = session.stats();
        let cur = cursor_slot.snapshot();
        let aud = audio_player.telemetry();
        println!(
            "[{}s] state={:?} tier={:?} relayed={} tracks={} fps={:.1} mbps={:.1} rtt={:.1}ms codec={:?}/{:?} decoded={} backend=\"{}\" hw={} pix={} dec_us={} audio_pkts={} av_skew={:.1}ms cursor={}({},{}) error={:?}",
            started.elapsed().as_secs(),
            st.state,
            st.active_tier,
            st.is_relayed,
            tracks.track_ids().len(),
            st.fps,
            st.bitrate_mbps,
            st.rtt_ms,
            st.active_codec,
            st.active_chroma,
            total_decoded,
            first_dec.backend,
            first_dec.hardware,
            first_dec.pixel_format,
            first_dec.last_decode_us,
            viewer_sess
                .lock()
                .audio_packets_received
                .load(std::sync::atomic::Ordering::Relaxed),
            aud.av_skew_ms,
            cur.has_updates,
            cur.x,
            cur.y,
            first_err
        );
    }

    let mut total_decoded = 0u64;
    for (_tid, _meta, slot) in tracks.track_snapshots() {
        total_decoded += slot.decoded();
        while let Some(ready) = slot.take() {
            last_ready = Some(ready);
        }
    }
    // Write the last decoded frame as binary PPM (P6) when requested; the frame is RGBA in
    // memory, so the alpha byte of each pixel is dropped.
    if let (Ok(path), Some(ready)) = (std::env::var("PRISMADESK_SMOKE_PPM"), last_ready.as_ref()) {
        use std::io::Write;
        let mut f = std::fs::File::create(&path)?;
        writeln!(f, "P6\n{} {}\n255", ready.width, ready.height)?;
        let mut rgb = Vec::with_capacity((ready.width as usize) * (ready.height as usize) * 3);
        let img = ready.materialize_color_image();
        for px in img.as_raw().chunks_exact(4) {
            rgb.extend_from_slice(&px[..3]);
        }
        f.write_all(&rgb)?;
        println!(
            "saved decoded frame ({}x{}) to {path}",
            ready.width, ready.height
        );
    }
    if send_input {
        println!("sent {sent} input events");
    }
    session.disconnect();
    if let Some(handle) = audio_drain {
        let _ = handle.join();
    }
    if let Some(handle) = video_pts_probe {
        let _ = handle.join();
    }
    drop(viewer_sess);
    // A session that never produced a decoded picture is a failed smoke run even if it connected.
    if total_decoded == 0 {
        return Err("连接成功但没有解出任何画面".into());
    }
    println!(
        "decoded {total_decoded} frames across {} track(s)",
        tracks.track_ids().len()
    );
    Ok(())
}
