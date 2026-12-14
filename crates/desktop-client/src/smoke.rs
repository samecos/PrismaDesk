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
        },
    ))?;
    println!("connected to {target}");

    let decoder = Decoder::spawn(frames_rx, find_ffmpeg(&cfg.ffmpeg), None);
    let slot = Arc::clone(decoder.slot());
    let started = Instant::now();
    let mut sent = 0u64;
    while started.elapsed() < Duration::from_secs(secs) {
        std::thread::sleep(Duration::from_secs(1));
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
        println!(
            "[{}s] state={:?} tier={:?} relayed={} fps={:.1} mbps={:.1} rtt={:.0}ms codec={:?}/{:?} decoded={} error={:?}",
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
            slot.error()
        );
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
