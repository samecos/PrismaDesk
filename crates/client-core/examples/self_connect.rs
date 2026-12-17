//! Process-level self-connect smoke test.
//!
//! Connects a `prismadesk-client-core` session to a live `prismadesk-host` that is registered
//! with a live `prismadesk-serverd` (typically all three on the same machine) and prints live
//! telemetry: transport tier, relay vs. direct, frames / cursor / audio counters.
//!
//! ```text
//! cargo run -p prismadesk-client-core --example self_connect -- \
//!   --server 127.0.0.1:21116 --stun-primary 127.0.0.1:21117 --stun-secondary 127.0.0.1:21118 \
//!   --relay-udp 127.0.0.1:21119 --cluster-key my-key --device-id win-host-rtx5070ti \
//!   --password secret --secs 10 --request-catalog
//! ```
//!
//! It never injects input or power commands, so it cannot move the host's real cursor or
//! shut the host down.
//!
//! Options: `--server`, `--stun-primary`, `--stun-secondary`, `--relay-udp`, `--cluster-key`,
//! `--device-id`, `--client-id`, `--client-name`, `--password`, `--secs` (default 10),
//! `--request-catalog`, `--client-420-only`, `--all-displays` and `--dump-bitstream <path>`.
//! The three boolean flags may be written without a value. By default the client advertises the
//! default 4:4:4-capable capabilities; `--client-420-only` makes it advertise only a 4:2:0
//! decoder so the host negotiates Dual-NV12. Without `--all-displays` the session asks only for
//! display 0.
//!
//! The example prints telemetry once per second plus a final summary, and exits with an error
//! when no cursor fast-path update arrives during the run. Zero video frames only produce a
//! warning, because a static desktop legitimately yields no frames.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use prismadesk_client_core::{
    AssembledVideoFrame, ClientCodecCapabilitiesSpec, ClientSession, ConnectOptions,
    SeamlessStateStore, SessionCallbacks,
};
use prismadesk_net::DeviceIdentity;
use prismadesk_proto::{
    AudioPacket, CursorFastUpdate, RelayNodeConfig, SeamlessClientCommand, ServerClusterConfig,
    SessionViewMode,
};

/// Parses `--key value` arguments and bare boolean flags into a map.
///
/// The flags `request-catalog`, `client-420-only` and `all-displays` are stored with the value
/// `"true"`; every other argument must be followed by a value. Returns an error for a
/// non-`--` argument or a value that is missing.
fn parse_args() -> Result<HashMap<String, String>> {
    let mut map = HashMap::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let Some(key) = arg.strip_prefix("--") else {
            bail!("unexpected argument: {arg}");
        };
        // Bare flags consume no following argument; all other options take a value.
        if key == "request-catalog" || key == "client-420-only" || key == "all-displays" {
            map.insert(key.to_string(), "true".into());
            continue;
        }
        let value = args
            .next()
            .with_context(|| format!("missing value for --{key}"))?;
        map.insert(key.to_string(), value);
    }
    Ok(map)
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = parse_args()?;
    let get = |key: &str, default: &str| {
        args.get(key)
            .cloned()
            .unwrap_or_else(|| default.to_string())
    };
    let secs: u64 = get("secs", "10")
        .parse()
        .context("--secs must be an integer number of seconds")?;

    let cluster = ServerClusterConfig {
        signaling_endpoint: get("server", "127.0.0.1:21116"),
        stun_primary: get("stun-primary", "127.0.0.1:21117"),
        stun_secondary: get("stun-secondary", "127.0.0.1:21118"),
        relay_nodes: vec![RelayNodeConfig {
            region_name: "local-self-hosted".into(),
            udp_endpoint: get("relay-udp", "127.0.0.1:21119"),
            tls443_endpoint: None,
        }],
        cluster_access_key: args.get("cluster-key").cloned(),
    };
    let target_device_id = get("device-id", "win-host-rtx5070ti");

    let frames = Arc::new(AtomicUsize::new(0));
    let frame_bytes = Arc::new(AtomicU64::new(0));
    let dual_frames = Arc::new(AtomicUsize::new(0));
    let track_frames: Arc<Mutex<HashMap<u16, usize>>> = Arc::new(Mutex::new(HashMap::new()));
    let cursors = Arc::new(AtomicUsize::new(0));
    let cursor_bitmaps = Arc::new(AtomicUsize::new(0));
    let cursor_shape: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let audio_packets = Arc::new(AtomicUsize::new(0));
    let audio_bytes = Arc::new(AtomicU64::new(0));
    let last_cursor: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let last_frame: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let bitstream_dump: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));

    // Callbacks update the live counters and remember the latest frame and cursor for the summary.
    let callbacks = SessionCallbacks {
        on_video_frame: Some(Arc::new({
            let frames = Arc::clone(&frames);
            let frame_bytes = Arc::clone(&frame_bytes);
            let last_frame = Arc::clone(&last_frame);
            let bitstream_dump = Arc::clone(&bitstream_dump);
            let dual_frames = Arc::clone(&dual_frames);
            let track_frames = Arc::clone(&track_frames);
            move |frame: &AssembledVideoFrame| {
                frames.fetch_add(1, Ordering::SeqCst);
                *track_frames.lock().entry(frame.track_id).or_insert(0) += 1;
                if frame.aux_chroma_bitstream.is_some() {
                    dual_frames.fetch_add(1, Ordering::SeqCst);
                }
                frame_bytes.fetch_add(frame.primary_bitstream.len() as u64, Ordering::SeqCst);
                bitstream_dump
                    .lock()
                    .extend_from_slice(&frame.primary_bitstream);
                *last_frame.lock() = Some(format!(
                    "track={} frame_id={} {}x{} codec={:?} chroma={:?} keyframe={} bytes={} aux={} fec_recovered={}",
                    frame.track_id,
                    frame.frame_id,
                    frame.width,
                    frame.height,
                    frame.codec,
                    frame.chroma,
                    frame.is_keyframe,
                    frame.primary_bitstream.len(),
                    frame
                        .aux_chroma_bitstream
                        .as_ref()
                        .map(|b| b.len())
                        .unwrap_or(0),
                    frame.fec_recovered,
                ));
            }
        })),
        on_cursor: Some(Arc::new({
            let cursors = Arc::clone(&cursors);
            let cursor_bitmaps = Arc::clone(&cursor_bitmaps);
            let cursor_shape = Arc::clone(&cursor_shape);
            let last_cursor = Arc::clone(&last_cursor);
            move |cursor: &CursorFastUpdate| {
                cursors.fetch_add(1, Ordering::SeqCst);
                if let Some(shape) = cursor.shape.as_ref() {
                    cursor_bitmaps.fetch_add(1, Ordering::SeqCst);
                    *cursor_shape.lock() = Some(format!(
                        "{:?} {}x{} hotspot=({},{}) {} bytes",
                        shape.format,
                        shape.width,
                        shape.height,
                        shape.hotspot_x,
                        shape.hotspot_y,
                        shape.pixels.len()
                    ));
                }
                *last_cursor.lock() = Some(format!(
                    "surface={} x={} y={} visible={} shape_hash={:#x} shape={}",
                    cursor.surface_id,
                    cursor.x,
                    cursor.y,
                    cursor.visible,
                    cursor.shape_hash,
                    cursor
                        .shape
                        .as_ref()
                        .map(|s| format!(
                            "{:?} {}x{} hotspot=({},{}) {} bytes",
                            s.format,
                            s.width,
                            s.height,
                            s.hotspot_x,
                            s.hotspot_y,
                            s.pixels.len()
                        ))
                        .unwrap_or_else(|| "cached".into()),
                ));
            }
        })),
        on_audio: Some(Arc::new({
            let audio_packets = Arc::clone(&audio_packets);
            let audio_bytes = Arc::clone(&audio_bytes);
            move |audio: &AudioPacket| {
                audio_packets.fetch_add(1, Ordering::SeqCst);
                audio_bytes.fetch_add(audio.payload.len() as u64, Ordering::SeqCst);
            }
        })),
        on_ui_event: None,
    };

    // A 4:2:0-only client makes the host negotiate Dual-NV12 (two 4:2:0 substreams); otherwise
    // the default capabilities advertise 4:4:4 support.
    let capabilities = if args.contains_key("client-420-only") {
        ClientCodecCapabilitiesSpec {
            supports_hevc_444_hw: false,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: true,
            supports_hdr10: false,
            max_refresh_hz: 120,
            supports_420: None,
        }
    } else {
        ClientCodecCapabilitiesSpec::default()
    };

    let identity = DeviceIdentity::generate();
    let store = Arc::new(SeamlessStateStore::new());
    let started = Instant::now();
    let session = ClientSession::connect_via_cluster(
        &cluster,
        &identity,
        &get("client-id", "self-connect-client"),
        &get("client-name", "Self-Connect Smoke Test"),
        ConnectOptions {
            target_device_id: target_device_id.clone(),
            password: get("password", ""),
            view_mode: SessionViewMode::FullDesktop {
                // An empty list asks the host for one track per active display.
                active_display_ids: if args.contains_key("all-displays") {
                    Vec::new()
                } else {
                    vec![0]
                },
            },
            capabilities,
            // Keep a relay bound as a standby path while punching so the session can fall back.
            prefer_relay_standby: true,
            expected_host_pubkey: None,
        },
        Arc::clone(&store),
        callbacks,
    )
    .await
    .with_context(|| format!("failed to connect to host '{target_device_id}'"))?;
    println!("connected to {target_device_id} in {:?}", started.elapsed());

    if args.contains_key("request-catalog") {
        session
            .send_seamless_command(SeamlessClientCommand::RequestAppCatalog)
            .context("request app catalog")?;
    }

    // Print a telemetry line once per second until `--secs` has elapsed.
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let stats = session.stats();
        println!(
            "t={:>2}s state={:?} tier={:?} relayed={} remote={} rtt={:.2}ms fps={:.1} mbps={:.2} codec={:?} chroma={:?} fec_recovered={} nacks={} frames={} cursors={} audio_pkts={} host_gpu={}",
            started.elapsed().as_secs(),
            stats.state,
            stats.active_tier,
            stats.is_relayed,
            stats.remote_endpoint,
            stats.rtt_ms,
            stats.fps,
            stats.bitrate_mbps,
            stats.active_codec,
            stats.active_chroma,
            stats.fec_recovered_frames,
            stats.nacks_sent,
            frames.load(Ordering::SeqCst),
            cursors.load(Ordering::SeqCst),
            audio_packets.load(Ordering::SeqCst),
            stats.host_gpu_name,
        );
    }

    println!("--- summary ---");
    if let Some(frame) = last_frame.lock().as_ref() {
        println!("last_frame:  {frame}");
    }
    if let Some(cursor) = last_cursor.lock().as_ref() {
        println!("last_cursor: {cursor}");
    }
    if let Some(shape) = cursor_shape.lock().as_ref() {
        println!(
            "cursor_bitmap: {shape} ({} update(s) carried a bitmap)",
            cursor_bitmaps.load(Ordering::SeqCst)
        );
    }
    if let Some(topology) = session.topology() {
        for display in &topology.displays {
            println!(
                "display {}: {} {}x{}@{}Hz gpu={} virtual_idd={}",
                display.display_id,
                display.name,
                display.width,
                display.height,
                display.refresh_hz,
                display.gpu_adapter_name,
                display.is_virtual_idd
            );
        }
    }
    let catalog = store.app_catalog();
    println!("app_catalog: {} entries", catalog.len());
    for app in catalog.iter().take(5) {
        println!("  - {} -> {}", app.display_name, app.executable_path);
    }
    println!(
        "frames={} frame_bytes={} dual_nv12_frames={} cursors={} audio_packets={} audio_bytes={}",
        frames.load(Ordering::SeqCst),
        frame_bytes.load(Ordering::SeqCst),
        dual_frames.load(Ordering::SeqCst),
        cursors.load(Ordering::SeqCst),
        audio_packets.load(Ordering::SeqCst),
        audio_bytes.load(Ordering::SeqCst),
    );

    let per_track = track_frames.lock();
    let mut by_track: Vec<(u16, usize)> = per_track.iter().map(|(id, n)| (*id, *n)).collect();
    by_track.sort_unstable();
    let by_track: Vec<String> = by_track.iter().map(|(id, n)| format!("{id}:{n}")).collect();
    println!("frames_by_track: {}", by_track.join(" "));

    if let Some(path) = args.get("dump-bitstream") {
        let bytes = bitstream_dump.lock();
        std::fs::write(path, &*bytes).with_context(|| format!("write bitstream dump to {path}"))?;
        println!("bitstream_dump: {path} ({} bytes)", bytes.len());
    }

    session.disconnect();

    if frames.load(Ordering::SeqCst) == 0 {
        println!(
            "warning: no desktop change detected during the run (static desktop), so there were no video frames"
        );
    }
    // A missing cursor fast-path update means the session never delivered live updates, so treat
    // it as a failed smoke run; an unchanged desktop is allowed to yield no frames.
    if cursors.load(Ordering::SeqCst) == 0 {
        bail!("no cursor fast-path updates received");
    }
    Ok(())
}
