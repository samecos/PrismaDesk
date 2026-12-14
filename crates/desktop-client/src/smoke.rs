//! Window-less run modes used to verify a build on a machine without a desktop session.

use std::sync::Arc;
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use prismadesk_proto::{DEFAULT_LAN_DISCOVERY_PORT, InputEvent, MouseButton};

use crate::config::AppConfig;
use crate::decode::{Decoder, find_ffmpeg};
use crate::discovery::{Beacon, Discovery};
use crate::host::{HostAgent, HostStatus, backend_factory, settings_from_config};
use crate::viewer::{self, ConnectRequest, ViewerSinks};

/// Runs the host side and discovery for `secs` seconds, printing what they see.
pub fn host(cfg: AppConfig, secs: u64) -> Result<(), Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let status = Arc::new(Mutex::new(HostStatus::default()));
    let cluster = cfg.server.to_cluster();
    let agent = HostAgent::start(
        runtime.handle(),
        Arc::new(settings_from_config(&cfg)),
        cluster.clone(),
        cfg.identity(),
        cfg.allow_incoming,
        cfg.direct_port,
        Arc::clone(&status),
        backend_factory(cfg.ffmpeg.clone()),
    );
    let mut beacon = Beacon::new(cfg.device_id.clone(), cfg.device_name.clone());
    beacon.has_password = !cfg.password.is_empty();
    beacon.signaling = cluster.map(|c| c.signaling_endpoint);
    beacon.direct_port = if cfg.allow_incoming { cfg.direct_port } else { 0 };
    let discovery = Discovery::start(beacon, DEFAULT_LAN_DISCOVERY_PORT).ok();
    println!(
        "host smoke: device_id={} direct_port={} discovery={}",
        cfg.device_id,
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

/// Long-running headless host worker spawned inside the physical Windows console session by
/// `PrismaDeskService` (`--console-host`). Automatically hot-reloads `cfg_path` whenever the user
/// saves updated settings in the desktop GUI.
#[cfg(windows)]
pub fn console_host(
    mut cfg: AppConfig,
    cfg_path: std::path::PathBuf,
) -> Result<(), Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let status = Arc::new(Mutex::new(HostStatus::default()));

    let start_pair = |c: &AppConfig| {
        let cluster = c.server.to_cluster();
        let agent = HostAgent::start(
            runtime.handle(),
            Arc::new(settings_from_config(c)),
            cluster.clone(),
            c.identity(),
            c.allow_incoming,
            c.direct_port,
            Arc::clone(&status),
            backend_factory(c.ffmpeg.clone()),
        );
        let mut beacon = Beacon::new(c.device_id.clone(), c.device_name.clone());
        beacon.has_password = !c.password.is_empty();
        beacon.signaling = cluster.map(|cl| cl.signaling_endpoint);
        beacon.direct_port = if c.allow_incoming { c.direct_port } else { 0 };
        let discovery = Discovery::start(beacon, DEFAULT_LAN_DISCOVERY_PORT).ok();
        (agent, discovery)
    };

    let (mut agent, mut discovery) = start_pair(&cfg);
    let mut last_mtime = std::fs::metadata(&cfg_path).and_then(|m| m.modified()).ok();

    runtime.block_on(async {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let st = status.lock().clone();
            if let Some(disc) = &discovery {
                disc.update_beacon(|b| {
                    b.direct_port = if st.direct_listening { st.direct_port } else { 0 };
                    b.busy = !st.sessions.is_empty();
                });
            }
            let cur_mtime = std::fs::metadata(&cfg_path).and_then(|m| m.modified()).ok();
            if cur_mtime.is_some() && cur_mtime != last_mtime {
                last_mtime = cur_mtime;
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

/// Connects to "lan:IP:PORT" or to a device id through the configured server, prints stats for
/// `secs` seconds and succeeds only when at least one frame was decoded. With `send_input` it
/// also sends a few mouse and keyboard events every second.
pub fn connect(
    cfg: AppConfig,
    target: &str,
    secs: u64,
    send_input: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let route = viewer::route_for(&cfg, target)?;
    let (frames_tx, frames_rx) = std_mpsc::channel();
    let events = Arc::new(Mutex::new(Vec::new()));
    let active_track = Arc::new(std::sync::atomic::AtomicU16::new(u16::MAX));
    let ignored_track = Arc::new(std::sync::atomic::AtomicU16::new(u16::MAX));
    let cursor_slot = viewer::RemoteCursorSlot::new(None);
    let session = runtime.block_on(viewer::connect(
        &cfg,
        &cfg.identity(),
        ConnectRequest {
            route,
            password: cfg.password.clone(),
            label: target.to_string(),
        },
        ViewerSinks {
            frames: frames_tx,
            events,
            active_track: Arc::clone(&active_track),
            ignored_track: Arc::clone(&ignored_track),
            cursor: Some(Arc::clone(&cursor_slot)),
        },
    ))?;
    println!("connected to {target}");
    if let Some(topo) = session.topology() {
        for d in &topo.displays {
            println!(
                "  display id={} name=\"{}\" {}x{} @{}Hz primary={}",
                d.display_id, d.name, d.width, d.height, d.refresh_hz, d.is_primary
            );
        }
        if let Ok(want) = std::env::var("PRISMADESK_SMOKE_DISPLAY")
            && let Ok(did) = want.parse::<u32>()
        {
            let prev = active_track.swap(u16::MAX, std::sync::atomic::Ordering::Relaxed);
            if prev != u16::MAX {
                ignored_track.store(prev, std::sync::atomic::Ordering::Relaxed);
            }
            let _ = session.switch_view_mode(prismadesk_proto::SessionViewMode::FullDesktop {
                active_display_ids: vec![did],
            });
            println!("  switched to display_id={did}");
        }
    }

    let kf_cb = viewer::keyframe_requester(&session);
    let decoder = Decoder::spawn_with_recovery(frames_rx, find_ffmpeg(&cfg.ffmpeg), None, Some(kf_cb));
    let slot = Arc::clone(decoder.slot());
    let started = Instant::now();
    let mut sent = 0u64;
    let mut last_ready = None;
    while started.elapsed() < Duration::from_secs(secs) {
        std::thread::sleep(Duration::from_secs(1));
        while let Some(ready) = slot.take() {
            last_ready = Some(ready);
        }
        if send_input {
            let surface_id = session
                .topology()
                .and_then(|t| t.displays.iter().find(|d| d.is_primary).or(t.displays.first()).map(|d| d.display_id as u64))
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
            session.send_input_batch(events).map_err(|e| e.to_string())?;
        }
        let st = session.stats();
        let dec = slot.decoder_info();
        let cur = cursor_slot.snapshot();
        println!(
            "[{}s] state={:?} tier={:?} relayed={} fps={:.1} mbps={:.1} rtt={:.1}ms codec={:?}/{:?} decoded={} backend=\"{}\" hw={} pix={} dec_us={} cursor={}({},{}) error={:?}",
            started.elapsed().as_secs(),
            st.state,
            st.active_tier,
            st.is_relayed,
            st.fps,
            st.bitrate_mbps,
            st.rtt_ms,
            st.active_codec,
            st.active_chroma,
            slot.decoded(),
            dec.backend,
            dec.hardware,
            dec.pixel_format,
            dec.last_decode_us,
            cur.has_updates,
            cur.x,
            cur.y,
            slot.error()
        );
    }
    while let Some(ready) = slot.take() {
        last_ready = Some(ready);
    }
    if let (Ok(path), Some(ready)) = (std::env::var("PRISMADESK_SMOKE_PPM"), last_ready.as_ref()) {
        use std::io::Write;
        let mut f = std::fs::File::create(&path)?;
        writeln!(f, "P6\n{} {}\n255", ready.width, ready.height)?;
        let mut rgb = Vec::with_capacity((ready.width as usize) * (ready.height as usize) * 3);
        for px in ready.image.as_raw().chunks_exact(4) {
            rgb.extend_from_slice(&px[..3]);
        }
        f.write_all(&rgb)?;
        println!("saved decoded frame ({}x{}) to {path}", ready.width, ready.height);
    }
    let decoded = slot.decoded();
    if send_input {
        println!("sent {sent} input events");
    }
    session.disconnect();
    drop(decoder);
    if decoded == 0 {
        return Err("连接成功但没有解出任何画面".into());
    }
    println!("decoded {decoded} frames");
    Ok(())
}
