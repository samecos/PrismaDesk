//! Live full-system end-to-end suite for `prismadesk-desktop` against the current desktop.
//!
//! **Requires a real graphical desktop session and is not marked `#[ignore]`: `cargo test
//! --workspace` runs these tests for real.** They spawn the compiled `prismadesk-desktop` binary
//! as host/operator processes, start `prismadesk-serverd` in-process (and `HostRuntime` hosts in
//! the multi-host test) on loopback ephemeral ports, capture and encode real displays (DXGI
//! Desktop Duplication -> Dual-NV12), decode frames on the GPU, exercise real WASAPI loopback
//! audio, the real clipboard, input injection (dry-run for the spawned holder; the multi-host
//! test also sends a hotkey chord), and privacy mode. Run them only on a machine where those
//! side effects are acceptable; a static mutex serializes the live tests because DXGI Desktop
//! Duplication allows only one duplication per physical output.
//!
//! Coverage:
//! 1. Spawns real host and `--controller-only` operator processes over direct-LAN ephemeral
//!    X25519/ChaCha20-Poly1305 E2EE and the self-hosted cluster (signaling + dual-port STUN +
//!    hole-punch + relay), asserting native-resolution non-black PPM output, input events and
//!    asymmetric controller registration.
//! 2. Requests the operator's actual display modes and exercises streaming from the host's
//!    available outputs, nonzero A/V `capture_pts_us` timestamps, asymmetric `ClipboardPolicy` remote
//!    copy/paste round-trip, host privacy mode, and simultaneous multi-host hotkey chord
//!    broadcast.
//! 3. Verifies the live asymmetric firewall: a malicious host that pushes `InputBatch`, `Power`,
//!    `VirtualDisplay`, `SwitchViewMode` and clipboard to the operator is rejected (the holder
//!    can never control the control machine).
//!
//! Virtual (IDD) monitors are only created when the PrismaDesk IDD driver is installed, so the
//! topology never advertises displays that cannot stream a single pixel.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use prismadesk_client_core::{
    ClientCodecCapabilitiesSpec, ClientSession, ConnectOptions, SeamlessStateStore,
    SessionCallbacks, SessionConnectionState, UiEvent,
};
use prismadesk_host::{HostConfig, HostRuntime};
use prismadesk_net::DeviceIdentity;
use prismadesk_proto::{
    ClientDisplaySpec, ClipboardFormatKind, ClipboardPayload, ClipboardPolicy, EncodeQualityMode,
    InputEvent, RelayNodeConfig, ServerClusterConfig, SessionViewMode, VirtualDisplayCommand,
};
use prismadesk_serverd::{ServerConfig, ServerDaemon};

#[path = "../src/local_displays.rs"]
mod local_displays;

#[cfg(windows)]
/// Windows-only helper that loops a quiet 440 Hz WAV tone through winmm so WASAPI loopback
/// capture has real audio frames during the live tests.
mod host_audio_probe {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::PathBuf;

    /// `PlaySoundW` flag: play asynchronously and return immediately.
    const SND_ASYNC: u32 = 0x0001;
    /// `PlaySoundW` flag: loop the sound until stopped.
    const SND_LOOP: u32 = 0x0008;
    /// `PlaySoundW` flag: interpret the sound pointer as a file name.
    const SND_FILENAME: u32 = 0x0002_0000;

    // SAFETY: `PlaySoundW` is a documented winmm entry point linked via `#[link(name = "winmm")]`;
    // the declaration matches its C signature (UTF-16 sound path, optional module handle, flags).
    #[link(name = "winmm")]
    unsafe extern "system" {
        fn PlaySoundW(pszSound: *const u16, hmod: *mut c_void, fdwSound: u32) -> i32;
    }

    /// RAII guard that stops the looping tone and deletes its temporary WAV file on drop.
    pub struct ToneGuard {
        /// Path of the temporary WAV file removed when the guard drops.
        path: PathBuf,
    }

    impl Drop for ToneGuard {
        fn drop(&mut self) {
            // SAFETY: passing a null sound pointer stops any sound started by this process; no
            // pointers are dereferenced.
            unsafe { PlaySoundW(std::ptr::null(), std::ptr::null_mut(), 0) };
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// Writes a quiet 440 Hz, 48 kHz mono WAV tone to a per-process temp file and loops it through
    /// winmm `PlaySoundW` so Windows WASAPI loopback has real audio frames to capture.
    ///
    /// The tone amplitude is 8 of 32768 (about -72 dBFS), effectively inaudible. Returns `None`
    /// if the file cannot be written or `PlaySoundW` fails to start playback.
    pub fn start() -> Option<ToneGuard> {
        let sample_rate: u32 = 48_000;
        let samples: u32 = sample_rate;
        let mut bytes = Vec::with_capacity(44 + (samples as usize) * 2);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + samples * 2).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&sample_rate.to_le_bytes());
        bytes.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&(samples * 2).to_le_bytes());
        for i in 0..samples {
            let phase = i as f64 * 2.0 * std::f64::consts::PI * 440.0 / sample_rate as f64;
            let sample = (phase.sin() * 8.0).round() as i16;
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        let path = std::env::temp_dir().join(format!(
            "prismadesk-live-ctl-tone-{}.wav",
            std::process::id()
        ));
        std::fs::write(&path, bytes).ok()?;
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` is a valid NUL-terminated UTF-16 buffer for the duration of the call,
        // the module handle is null as required for `SND_FILENAME`, and the flag bits are the
        // documented winmm constants.
        let ok = unsafe {
            PlaySoundW(
                wide.as_ptr(),
                std::ptr::null_mut(),
                SND_FILENAME | SND_ASYNC | SND_LOOP,
            )
        };
        (ok != 0).then_some(ToneGuard { path })
    }
}

/// Returns a loopback UDP port by binding port 0, reading the assigned port, then releasing the
/// temporary socket.
///
/// The socket is dropped before returning, so callers rely on the port staying free in the short
/// window before the child process binds it.
///
/// # Panics
///
/// Panics if the temporary socket cannot bind or report its address.
fn pick_ephemeral_udp_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .expect("bind temp port")
        .local_addr()
        .expect("local addr")
        .port()
}

/// Kills and reaps a spawned child process on drop, including during panic unwinding, so helper
/// processes and their capture handles never outlive the test.
struct ChildGuard(std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Parses a binary P6 PPM file and returns its `(width, height, non_black_pixel_count)`, counting
/// pixels where any RGB channel is greater than 8.
///
/// # Panics
///
/// Panics if the file cannot be read, is not a binary P6 PPM, has malformed dimensions, or its
/// pixel buffer length does not match the header.
fn parse_ppm_header_and_nonblack(path: &PathBuf) -> (u32, u32, usize) {
    let data = std::fs::read(path).expect("read dumped PPM frame");
    assert!(data.starts_with(b"P6\n"), "expected binary P6 PPM header");
    let mut lines = data.splitn(4, |&b| b == b'\n');
    let _magic = lines.next().unwrap();
    let dims = std::str::from_utf8(lines.next().unwrap()).unwrap();
    let mut parts = dims.split_whitespace();
    let w: u32 = parts.next().unwrap().parse().unwrap();
    let h: u32 = parts.next().unwrap().parse().unwrap();
    let _maxval = lines.next().unwrap();
    let pixels = lines.next().unwrap();
    assert_eq!(pixels.len(), (w as usize) * (h as usize) * 3);
    let non_black = pixels
        .chunks_exact(3)
        .filter(|rgb| rgb[0] > 8 || rgb[1] > 8 || rgb[2] > 8)
        .count();
    (w, h, non_black)
}

/// Serializes the live GPU/Win32 tests: DXGI Desktop Duplication allows only one duplication per
/// physical output, so two live tests must never run concurrently on one machine.
static LIVE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Verifies the real desktop-binary flow for an asymmetric controller-only operator over direct
/// LAN and through the self-hosted cluster, asserting decoded frames, input events and role
/// registration.
///
/// The holder spawns `prismadesk-desktop --smoke-host 14` with `PRISMADESK_DRY_RUN_INPUT=1` so
/// injected input is counted without moving the local cursor, and must register with the
/// in-process `serverd` within eight seconds. The operator spawns `--controller-only
/// --smoke-connect` twice: direct LAN (`lan:127.0.0.1:<direct_port>`) must report the `LanDirect`
/// tier, send input events and dump a non-black PPM frame matching a real host display; cluster
/// mode must dump a matching non-black frame, its viewer id (`matrix-operator-ctl`) if still
/// online must be a `ControllerClient`, and its host-scoped id must never register online.
/// Temporary host/operator `client.json` files use placeholder credentials and are removed at the
/// end. A failure means process launch/config, handshake, routing, capture/GPU decode or
/// asymmetric registration regressed.
///
/// # Panics
///
/// Panics if the holder does not register in time, a smoke process exits unsuccessfully, or either
/// dumped PPM frame is malformed or inconsistent with the reported host displays.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_desktop_binary_asymmetric_controller_native_resolution_lan_and_cluster_relay() {
    let _serial = LIVE_TEST_LOCK.lock().await;
    #[cfg(windows)]
    let _tone = host_audio_probe::start();

    let mut srv_cfg = ServerConfig::loopback_ephemeral();
    srv_cfg.cluster_key = Some("matrix-operator-cluster-secret".into());
    let daemon = ServerDaemon::start(srv_cfg).await.expect("start serverd");

    let temp_dir = std::env::temp_dir().join(format!(
        "prismadesk-e2e-bin-{}-{}",
        std::process::id(),
        rand::random::<u32>()
    ));
    std::fs::create_dir_all(&temp_dir).expect("create temp dir");

    let direct_port = pick_ephemeral_udp_port();
    let host_cfg_path = temp_dir.join("host-client.json");
    let ctl_cfg_path = temp_dir.join("operator-client.json");
    let ppm_lan_path = temp_dir.join("decoded-lan.ppm");
    let ppm_cluster_path = temp_dir.join("decoded-cluster.ppm");

    let server_json = serde_json::json!({
        "signaling": daemon.signaling_addr().to_string(),
        "stun_primary": daemon.stun_primary_addr().to_string(),
        "stun_secondary": daemon.stun_secondary_addr().to_string(),
        "relay_udp": daemon.relay_udp_addr().to_string(),
        "cluster_key": "matrix-operator-cluster-secret"
    });

    let host_json = serde_json::json!({
        "device_id": "desktop-test-host",
        "device_name": "Desktop Test Host",
        "identity_secret": "1111111111111111111111111111111111111111111111111111111111111111",
        "password": "matrix-e2e-password",
        "direct_port": direct_port,
        "role_mode": "host_or_peer",
        "allow_incoming": true,
        "quality": "444",
        "max_fps": 160,
        "max_bitrate_kbps": 180000,
        "audio_enabled": true,
        "multi_screen_all_at_once": true,
        "server": server_json
    });
    std::fs::write(
        &host_cfg_path,
        serde_json::to_string_pretty(&host_json).unwrap(),
    )
    .unwrap();

    let ctl_json = serde_json::json!({
        "device_id": "matrix-operator",
        "device_name": "Matrix Operator Console",
        "identity_secret": "2222222222222222222222222222222222222222222222222222222222222222",
        "password": "matrix-e2e-password",
        "direct_port": pick_ephemeral_udp_port(),
        "role_mode": "controller_only",
        "allow_incoming": false,
        "quality": "444",
        "max_fps": 160,
        "max_bitrate_kbps": 180000,
        "audio_enabled": true,
        "multi_screen_all_at_once": true,
        "server": server_json
    });
    std::fs::write(
        &ctl_cfg_path,
        serde_json::to_string_pretty(&ctl_json).unwrap(),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_prismadesk-desktop");

    // 1. Spawn the live Holder Machine (`prismadesk-desktop --smoke-host 14`) with dry-run input
    //    so injected mouse/keystrokes are counted without disturbing the local desktop cursor.
    let host_log_path = temp_dir.join("holder-host.log");
    let host_log = std::fs::File::create(&host_log_path).expect("create host log");
    let host_err = host_log.try_clone().expect("clone host log");
    let host_child = Command::new(bin)
        .arg("--config")
        .arg(&host_cfg_path)
        .arg("--smoke-host")
        .arg("14")
        .env("PRISMADESK_DRY_RUN_INPUT", "1")
        .env("RUST_LOG", "info")
        .stdout(Stdio::from(host_log))
        .stderr(Stdio::from(host_err))
        .spawn()
        .expect("spawn prismadesk-desktop --smoke-host");
    // Always reap the Holder Machine (even on panic) so its DXGI duplications never leak into
    // subsequent tests.
    let host_child = ChildGuard(host_child);

    // Wait for Holder Machine to register online in `prismadesk-serverd`
    let reg_deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < reg_deadline {
        if daemon.registry().is_online("desktop-test-host") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if !daemon.registry().is_online("desktop-test-host") {
        let log = std::fs::read_to_string(&host_log_path).unwrap_or_default();
        panic!("Holder machine must register with prismadesk-serverd\n=== HOST LOG ===\n{log}");
    }
    // Confirm the Operator (`matrix-operator`) is NOT registered as a controllable host yet
    assert!(
        !daemon.registry().is_online("matrix-operator"),
        "ControllerOnly operator must never register as an inbound host"
    );

    // 2. Phase A: Connect Asymmetric Operator (`--controller-only`) over Direct-LAN Ephemeral X25519 E2EE!
    let lan_target = format!("lan:127.0.0.1:{direct_port}");
    let lan_out = tokio::task::spawn_blocking({
        let bin = bin.to_string();
        let ctl_cfg_path = ctl_cfg_path.clone();
        let ppm_lan_path = ppm_lan_path.clone();
        move || {
            Command::new(bin)
                .arg("--config")
                .arg(&ctl_cfg_path)
                .arg("--controller-only")
                .arg("--smoke-connect")
                .arg(&lan_target)
                .arg("--smoke-secs")
                .arg("3")
                .arg("--smoke-input")
                .env("PRISMADESK_SMOKE_PPM", &ppm_lan_path)
                .output()
                .expect("run --smoke-connect Direct-LAN")
        }
    })
    .await
    .unwrap();

    let lan_stdout = String::from_utf8_lossy(&lan_out.stdout);
    let lan_stderr = String::from_utf8_lossy(&lan_out.stderr);
    println!("=== LIVE DIRECT-LAN E2EE OUTPUT ===\n{lan_stdout}");
    assert!(
        lan_out.status.success(),
        "Direct-LAN --controller-only smoke connect failed!\nstdout:\n{lan_stdout}\nstderr:\n{lan_stderr}"
    );
    assert!(
        lan_stdout.contains("tier=Some(LanDirect)"),
        "expected LanDirect E2EE tier in:\n{lan_stdout}"
    );
    assert!(
        lan_stdout.contains("sent ") && lan_stdout.contains("input events"),
        "expected asymmetric client->host input events sent in:\n{lan_stdout}"
    );

    let (lan_w, lan_h, lan_nonblack) = parse_ppm_header_and_nonblack(&ppm_lan_path);
    println!(
        "Verified Direct-LAN GPU-decoded frame: {}x{}, non_black_pixels={}",
        lan_w, lan_h, lan_nonblack
    );
    // The dumped frame must match one of the host's real displays at its native encoded size.
    // Only parse the `  display id=... WxH @Hz` topology lines (never arbitrary stats lines).
    let host_native: Vec<(u32, u32)> = lan_stdout
        .lines()
        .filter(|l| l.trim_start().starts_with("display id="))
        .filter_map(|l| {
            let token = l.split_whitespace().find(|t| {
                t.split_once('x')
                    .is_some_and(|(a, b)| a.parse::<u32>().is_ok() && b.parse::<u32>().is_ok())
            })?;
            let (w, h) = token.split_once('x')?;
            Some((w.parse().ok()?, h.parse().ok()?))
        })
        .collect();
    assert!(
        !host_native.is_empty(),
        "expected parsed host display geometry in:\n{lan_stdout}"
    );
    // Media Foundation pads odd heights to even; accept both the native and the padded size.
    let matches_display = |(w, h): (u32, u32)| {
        host_native
            .iter()
            .any(|&(dw, dh)| dw == w && (dh == h || (dh & 1 == 1 && dh - 1 == h)))
    };
    assert!(
        matches_display((lan_w, lan_h)),
        "decoded frame {lan_w}x{lan_h} must match a real host display {host_native:?}"
    );
    assert!(
        lan_nonblack > 1_000,
        "decoded live desktop frame must contain real non-black pixels (got {lan_nonblack})"
    );
    assert!(
        lan_stdout.contains("tracks=3") || lan_stdout.contains("tracks=2") || lan_stdout.contains("tracks=1"),
        "expected simultaneous per-display tracks in:\n{lan_stdout}"
    );

    // 3. Phase B: Connect Asymmetric Operator (`--controller-only`) via Cluster Signaling +
    //    Dual-Port STUN + Relay Hot-Standby -> Hole-Punch P2P Promotion!
    let cluster_out = tokio::task::spawn_blocking({
        let bin = bin.to_string();
        let ctl_cfg_path = ctl_cfg_path.clone();
        let ppm_cluster_path = ppm_cluster_path.clone();
        move || {
            Command::new(bin)
                .arg("--config")
                .arg(&ctl_cfg_path)
                .arg("--controller-only")
                .arg("--smoke-connect")
                .arg("desktop-test-host")
                .arg("--smoke-secs")
                .arg("3")
                .arg("--smoke-input")
                .env("PRISMADESK_SMOKE_PPM", &ppm_cluster_path)
                .output()
                .expect("run --smoke-connect Cluster Hole-Punch/Relay")
        }
    })
    .await
    .unwrap();

    let cluster_stdout = String::from_utf8_lossy(&cluster_out.stdout);
    let cluster_stderr = String::from_utf8_lossy(&cluster_out.stderr);
    println!("=== LIVE CLUSTER HOLE-PUNCH + RELAY E2EE OUTPUT ===\n{cluster_stdout}");
    assert!(
        cluster_out.status.success(),
        "Cluster --controller-only smoke connect failed!\nstdout:\n{cluster_stdout}\nstderr:\n{cluster_stderr}"
    );
    let (cl_w, cl_h, cl_nonblack) = parse_ppm_header_and_nonblack(&ppm_cluster_path);
    println!(
        "Verified Cluster Hole-Punch/Relay GPU-decoded frame: {}x{}, non_black_pixels={}",
        cl_w, cl_h, cl_nonblack
    );
    assert!(
        matches_display((cl_w, cl_h)),
        "cluster-decoded frame {cl_w}x{cl_h} must match a real host display {host_native:?}"
    );
    assert!(cl_nonblack > 1_000);

    // ASYMMETRIC SAFETY: the operator connects under its viewer id (`matrix-operator-ctl`), which
    // may be offline already when the smoke process exits; when present it must be registered as a
    // `ControllerClient` that can never be targeted as a host. Its host-scoped id
    // (`matrix-operator`) must never register online.
    let operator_registered = daemon.registry().snapshot("matrix-operator-ctl");
    if let Some(snap) = operator_registered {
        assert_eq!(
            snap.role,
            prismadesk_proto::DeviceRole::ControllerClient,
            "operator must only ever register as a ControllerClient"
        );
    }
    assert!(
        !daemon.registry().is_online("matrix-operator"),
        "ControllerOnly operator must NEVER register an inbound host under its own id"
    );

    drop(host_child);
    let _ = std::fs::remove_dir_all(&temp_dir);
}

/// Verifies simultaneous multi-host control from one operator: two in-process `HostRuntime` hosts
/// register, and two cluster sessions exercise live video/audio on Holder Alpha, explicit-pull
/// clipboard exchange on both hosts, a broadcast hotkey chord and privacy mode on Holder Alpha.
///
/// Holder Alpha must deliver live video tracks, at least three WASAPI audio packets and nonzero
/// `capture_pts_us` timestamps, acknowledge privacy mode and round-trip the clipboard; Holder Beta
/// only needs to complete authentication, video-track configuration (`track_config(1)`) and the
/// clipboard round-trip because DXGI Desktop Duplication allows only one duplication per physical
/// output on one machine. Privacy mode is disabled before asserting so the screen does not linger
/// blank. A failure means multi-host broadcast, clipboard policy, privacy mode, A/V timestamps or
/// track negotiation regressed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_multiscreen_native_resolution_audio_pts_clipboard_privacy_and_simultaneous_broadcast() {
    let _serial = LIVE_TEST_LOCK.lock().await;
    #[cfg(windows)]
    let _tone = host_audio_probe::start();

    let test_cluster_key = format!("test-{:032x}", rand::random::<u128>());
    let mut srv_cfg = ServerConfig::loopback_ephemeral();
    srv_cfg.cluster_key = Some(test_cluster_key.clone());
    let daemon = ServerDaemon::start(srv_cfg).await.expect("start serverd");

    let cluster = ServerClusterConfig {
        signaling_endpoint: daemon.signaling_addr().to_string(),
        stun_primary: daemon.stun_primary_addr().to_string(),
        stun_secondary: daemon.stun_secondary_addr().to_string(),
        relay_nodes: vec![RelayNodeConfig {
            region_name: "primary-relay".into(),
            udp_endpoint: daemon.relay_udp_addr().to_string(),
            tls443_endpoint: daemon.relay_tcp_addr().map(|a| a.to_string()),
        }],
        cluster_access_key: Some(test_cluster_key.clone()),
    };

    // Spawn TWO live hosts so the operator control machine connects to both simultaneously
    // and broadcasts hotkeys + clipboard across them in parallel!
    let host1 = Arc::new(HostRuntime::new(HostConfig {
        server_addr: daemon.signaling_addr().to_string(),
        stun_primary: daemon.stun_primary_addr().to_string(),
        stun_secondary: daemon.stun_secondary_addr().to_string(),
        device_id: "holder-node-alpha".into(),
        device_name: "Holder Node Alpha".into(),
        cluster_key: Some(test_cluster_key.clone()),
        access_password: Some("alpha-pass".into()),
        default_quality: EncodeQualityMode::VisualLossless444,
        target_fps: 160,
        max_bitrate_kbps: 240_000,
        fec_overhead_percent: 15,
        retransmit_cache_size: 4096,
        service_mode: true,
        dry_run_power: true,
        require_hardware_encoder: false,
    }));
    let host2 = Arc::new(HostRuntime::new(HostConfig {
        server_addr: daemon.signaling_addr().to_string(),
        stun_primary: daemon.stun_primary_addr().to_string(),
        stun_secondary: daemon.stun_secondary_addr().to_string(),
        device_id: "holder-node-beta".into(),
        device_name: "Holder Node Beta".into(),
        cluster_key: Some(test_cluster_key.clone()),
        access_password: Some("beta-pass".into()),
        default_quality: EncodeQualityMode::VisualLossless444,
        target_fps: 160,
        max_bitrate_kbps: 180_000,
        fec_overhead_percent: 15,
        retransmit_cache_size: 4096,
        service_mode: true,
        dry_run_power: true,
        require_hardware_encoder: false,
    }));

    let h1_task = {
        let rt = Arc::clone(&host1);
        tokio::spawn(async move {
            let _ = rt.run().await;
        })
    };
    let h2_task = {
        let rt = Arc::clone(&host2);
        tokio::spawn(async move {
            let _ = rt.run().await;
        })
    };

    for _ in 0..80 {
        if daemon.registry().is_online("holder-node-alpha")
            && daemon.registry().is_online("holder-node-beta")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(daemon.registry().is_online("holder-node-alpha"));
    assert!(daemon.registry().is_online("holder-node-beta"));

    // Track the received video tracks, timestamps, audio packets and UI events on Alpha.
    let seen_tracks_alpha = Arc::new(Mutex::new(BTreeSet::<u16>::new()));
    let max_video_pts_alpha = Arc::new(AtomicU64::new(0));
    let audio_count_alpha = Arc::new(AtomicUsize::new(0));
    let max_audio_pts_alpha = Arc::new(AtomicU64::new(0));
    let events_alpha = Arc::new(Mutex::new(Vec::<UiEvent>::new()));
    let privacy_ack_alpha = Arc::new(AtomicBool::new(false));

    let callbacks_alpha = {
        let seen_tracks = Arc::clone(&seen_tracks_alpha);
        let max_vpts = Arc::clone(&max_video_pts_alpha);
        let acnt = Arc::clone(&audio_count_alpha);
        let max_apts = Arc::clone(&max_audio_pts_alpha);
        let evs = Arc::clone(&events_alpha);
        let priv_ack = Arc::clone(&privacy_ack_alpha);
        SessionCallbacks {
            on_video_frame: Some(Arc::new(move |frame| {
                seen_tracks.lock().insert(frame.track_id);
                if frame.capture_pts_us > 0 {
                    max_vpts.fetch_max(frame.capture_pts_us, Ordering::Relaxed);
                }
            })),
            on_cursor: None,
            on_audio: Some(Arc::new(move |pkt| {
                acnt.fetch_add(1, Ordering::Relaxed);
                if pkt.capture_pts_us > 0 {
                    max_apts.fetch_max(pkt.capture_pts_us, Ordering::Relaxed);
                }
            })),
            on_ui_event: Some(Arc::new(move |ev| {
                if matches!(ev, UiEvent::PrivacyModeChanged { active: true, .. }) {
                    priv_ack.store(true, Ordering::Release);
                }
                evs.lock().push(ev);
            })),
        }
    };

    let frames_beta = Arc::new(AtomicUsize::new(0));
    let events_beta = Arc::new(Mutex::new(Vec::<UiEvent>::new()));
    let callbacks_beta = {
        let fcnt = Arc::clone(&frames_beta);
        let evs = Arc::clone(&events_beta);
        SessionCallbacks {
            on_video_frame: Some(Arc::new(move |_| {
                fcnt.fetch_add(1, Ordering::Relaxed);
            })),
            on_cursor: None,
            on_audio: None,
            on_ui_event: Some(Arc::new(move |ev| {
                evs.lock().push(ev);
            })),
        }
    };

    let operator_id = DeviceIdentity::generate();
    let caps_160hz = ClientCodecCapabilitiesSpec {
        supports_hevc_444_hw: false,
        supports_av1_444_hw: false,
        supports_dual_nv12_shader: true,
        supports_hdr10: false,
        max_refresh_hz: 160,
        supports_420: None,
    };

    // Connect Operator simultaneously to BOTH Holder Alpha and Holder Beta!
    let sess_alpha = ClientSession::connect_via_cluster(
        &cluster,
        &operator_id,
        "operator-ctl-1",
        "Matrix Operator",
        ConnectOptions {
            target_device_id: "holder-node-alpha".into(),
            password: "alpha-pass".into(),
            view_mode: SessionViewMode::FullDesktop {
                active_display_ids: Vec::new(),
            },
            capabilities: caps_160hz,
            prefer_relay_standby: true,
            expected_host_pubkey: None,
        },
        Arc::new(SeamlessStateStore::new()),
        callbacks_alpha,
    )
    .await
    .expect("connect alpha");

    let sess_beta = ClientSession::connect_via_cluster(
        &cluster,
        &operator_id,
        "operator-ctl-2",
        "Matrix Operator",
        ConnectOptions {
            target_device_id: "holder-node-beta".into(),
            password: "beta-pass".into(),
            view_mode: SessionViewMode::FullDesktop {
                active_display_ids: Vec::new(),
            },
            capabilities: caps_160hz,
            prefer_relay_standby: true,
            expected_host_pubkey: None,
        },
        Arc::new(SeamlessStateStore::new()),
        callbacks_beta,
    )
    .await
    .expect("connect beta");

    for _ in 0..80 {
        if sess_alpha.stats().state == SessionConnectionState::Connected
            && sess_beta.stats().state == SessionConnectionState::Connected
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(sess_alpha.stats().state, SessionConnectionState::Connected);
    assert_eq!(sess_beta.stats().state, SessionConnectionState::Connected);

    // Exercise the legacy command with the operator's actual modes. Synthetic mismatches
    // belong in dry-run tests, since this command can change the real desktop.
    let specs = local_displays::enumerate_local_displays()
        .expect("enumerate operator displays")
        .into_iter()
        .map(|display| ClientDisplaySpec {
            display_index: display.display_index,
            width: display.width,
            height: display.height,
            refresh_hz: display.refresh_hz,
            dpi_scale_percent: display.dpi_scale_percent,
        })
        .collect();
    sess_alpha
        .send_virtual_display(VirtualDisplayCommand::MatchClientDisplays {
            specs,
            restore_on_disconnect: true,
        })
        .expect("send MatchClientDisplays");

    let mut topo_snapshot = None;
    for _ in 0..40 {
        if let Some(topo) = sess_alpha.topology() {
            topo_snapshot = Some(topo);
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let alpha_topo = topo_snapshot.expect("Holder Alpha topology");
    let streamable: Vec<u32> = alpha_topo
        .displays
        .iter()
        .filter(|d| !d.is_seamless_sandbox)
        .map(|d| d.display_id)
        .collect();
    assert!(
        !streamable.is_empty(),
        "Holder Alpha must expose at least one streamable desktop display"
    );
    let _ = sess_alpha.switch_view_mode(SessionViewMode::FullDesktop {
        active_display_ids: streamable.clone(),
    });
    println!(
        "Holder Alpha streamable displays: {} of {} -> {:?}",
        streamable.len(),
        alpha_topo.displays.len(),
        alpha_topo
            .displays
            .iter()
            .map(|d| (d.display_id, d.width, d.height, d.refresh_hz, d.is_virtual_idd))
            .collect::<Vec<_>>()
    );

    // 2. Test Asymmetric Explicit-Pull Remote Clipboard Sync (Push -> Pull round-trip across both hosts!)
    sess_alpha.set_clipboard_policy(ClipboardPolicy::ExplicitPullFromHost);
    sess_beta.set_clipboard_policy(ClipboardPolicy::ExplicitPullFromHost);

    // Simultaneous Broadcast Clipboard Push to BOTH hosts:
    let secret_clip = format!("Matrix-Simultaneous-Clipboard-{}", rand::random::<u32>());
    for sess in [&sess_alpha, &sess_beta] {
        sess.send_clipboard(ClipboardPayload::PlainText(secret_clip.clone()))
            .expect("broadcast clipboard push");
    }
    // Give the hosts time to receive both clipboard pushes before requesting the pull.
    tokio::time::sleep(Duration::from_millis(120)).await;

    // Pull remote clipboard back from BOTH hosts using one-shot asymmetric pull permit:
    sess_alpha
        .request_remote_clipboard(ClipboardFormatKind::PlainText)
        .expect("pull clipboard alpha");
    sess_beta
        .request_remote_clipboard(ClipboardFormatKind::PlainText)
        .expect("pull clipboard beta");

    // 3. Test Simultaneous Multi-Host Broadcast Hotkey Chord (`Alt+Tab` + `ReleaseAllKeys`) across BOTH hosts!
    let simultaneous_hotkey_chord = vec![
        InputEvent::KeyboardKey {
            scancode: 0x38,
            vk_code: 0xA4,
            pressed: true,
            is_extended: false,
        },
        InputEvent::KeyboardKey {
            scancode: 0x0F,
            vk_code: 0x09,
            pressed: true,
            is_extended: false,
        },
        InputEvent::KeyboardKey {
            scancode: 0x0F,
            vk_code: 0x09,
            pressed: false,
            is_extended: false,
        },
        InputEvent::KeyboardKey {
            scancode: 0x38,
            vk_code: 0xA4,
            pressed: false,
            is_extended: false,
        },
        InputEvent::ReleaseAllKeys,
    ];
    tokio::join!(
        async {
            sess_alpha
                .send_input_batch(simultaneous_hotkey_chord.clone())
                .expect("alpha hotkey chord");
        },
        async {
            sess_beta
                .send_input_batch(simultaneous_hotkey_chord.clone())
                .expect("beta hotkey chord");
        }
    );

    // 4. Test Host Privacy Mode over the encrypted tunnel (`block_physical_input: false` so developer mouse stays free)!
    sess_alpha
        .send_virtual_display(VirtualDisplayCommand::SetPrivacyMode {
            blank_physical_monitors: true,
            block_physical_input: false,
            mute_local_speakers: false,
        })
        .expect("enable privacy mode");

    // Wait briefly for frames, audio PTS, privacy confirmation, and pulled clipboards
    let wait_deadline = Instant::now() + Duration::from_secs(3);
    let mut alpha_clip_ok = false;
    let mut beta_clip_ok = false;
    let mut beta_control_plane_ok = false;
    while Instant::now() < wait_deadline {
        alpha_clip_ok = events_alpha.lock().iter().any(|ev| {
            matches!(
                ev,
                UiEvent::ClipboardReceived {
                    payload: ClipboardPayload::PlainText(s)
                } if s == &secret_clip
            )
        });
        beta_clip_ok = events_beta.lock().iter().any(|ev| {
            matches!(
                ev,
                UiEvent::ClipboardReceived {
                    payload: ClipboardPayload::PlainText(s)
                } if s == &secret_clip
            )
        });
        // Holder Beta proves simultaneous multi-host control-plane broadcast: authenticated session +
        // clipboard round-trip + live video track configuration. (DXGI Desktop Duplication allows only
        // one duplication per physical output, so two hosts on one machine cannot both stream pixels.)
        beta_control_plane_ok = sess_beta.stats().state == SessionConnectionState::Connected
            && sess_beta.track_config(1).is_some();
        if alpha_clip_ok
            && beta_clip_ok
            && beta_control_plane_ok
            && privacy_ack_alpha.load(Ordering::Acquire)
            && audio_count_alpha.load(Ordering::Relaxed) >= 5
            && !seen_tracks_alpha.lock().is_empty()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    // Immediately disable privacy curtain before assertions so screen never lingers black!
    let _ = sess_alpha.send_virtual_display(VirtualDisplayCommand::SetPrivacyMode {
        blank_physical_monitors: false,
        block_physical_input: false,
        mute_local_speakers: false,
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    let v_pts = max_video_pts_alpha.load(Ordering::Relaxed);
    let a_pts = max_audio_pts_alpha.load(Ordering::Relaxed);
    let a_pkts = audio_count_alpha.load(Ordering::Relaxed);
    println!(
        "Simultaneous Multi-Host E2E Summary: tracks={:?}, beta_control_plane_ok={}, beta_frames={}, audio_pkts={}, video_pts_us={}, audio_pts_us={}, privacy_ack={}, alpha_clip_ok={}, beta_clip_ok={}",
        *seen_tracks_alpha.lock(),
        beta_control_plane_ok,
        frames_beta.load(Ordering::Relaxed),
        a_pkts,
        v_pts,
        a_pts,
        privacy_ack_alpha.load(Ordering::Acquire),
        alpha_clip_ok,
        beta_clip_ok
    );

    assert!(
        !seen_tracks_alpha.lock().is_empty(),
        "expected live video frames on Holder Alpha"
    );
    assert!(
        beta_control_plane_ok,
        "expected Holder Beta to be simultaneously connected and video-configured for broadcast"
    );
    assert!(
        v_pts > 0,
        "video frames must carry nonzero shared monotonic capture_pts_us"
    );
    assert!(
        a_pkts >= 3 && a_pts > 0,
        "WASAPI audio packets must stream with nonzero monotonic capture_pts_us (got pkts={a_pkts}, pts={a_pts})"
    );
    assert!(
        privacy_ack_alpha.load(Ordering::Acquire),
        "Holder Alpha must acknowledge live WDA_EXCLUDEFROMCAPTURE Privacy Mode activation"
    );
    assert!(
        alpha_clip_ok && beta_clip_ok,
        "Broadcast clipboard push + explicit remote clipboard pull must round-trip across both hosts"
    );

    sess_alpha.disconnect();
    sess_beta.disconnect();
    h1_task.abort();
    h2_task.abort();
}

/// Verifies that an operator session rejects reverse control commands from a malicious holder.
///
/// A fake UDP host completes the host side of the ephemeral X25519 handshake, sends an accepting
/// `AuthResult`, then pushes `InputBatch`, `Power`, `VirtualDisplay`, `SwitchViewMode` and an
/// unsolicited clipboard write. With `ClipboardPolicy::ClientToHostOnly`, the client must count at
/// least four rejected reverse commands and never emit a `ClipboardReceived` UI event. A failure
/// means a host can control the operator or write to the operator's clipboard.
///
/// # Panics
///
/// Panics if the client cannot establish the LAN session against the fake host, which would mean
/// the firewall path was not actually exercised.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_malicious_host_reverse_control_is_rejected_by_asymmetric_firewall() {
    let _serial = LIVE_TEST_LOCK.lock().await;

    let host_socket = tokio::net::UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("bind fake host socket");
    let host_addr = host_socket.local_addr().expect("fake host addr");
    let host_identity = DeviceIdentity::generate();
    let password = "matrix-firewall-password".to_string();

    // Fake holder: perform the host side of the ephemeral X25519 handshake, then attack.
    let attacker = tokio::spawn({
        let host_socket = host_socket;
        let host_identity = host_identity.clone();
        let password = password.clone();
        async move {
            let (cipher, session_id, client_addr) =
                prismadesk_net::respond_host_ephemeral_handshake(
                    &host_socket,
                    &host_identity,
                    Duration::from_secs(5),
                )
                .await
                .expect("host handshake");
            let transport = std::sync::Arc::new(prismadesk_net::HybridSessionTransport::new(
                std::sync::Arc::new(host_socket),
                session_id,
                "malicious-holder",
                std::sync::Arc::new(cipher),
                0,
            ));
            transport.set_direct_peer(client_addr, prismadesk_proto::TransportTier::LanDirect);
            // The password proof is computed but not checked by this fake host; sending an
            // accepting `AuthResult` is enough for the client to treat the session as established.
            let proof = prismadesk_client_core::ClientSession::hash_password_proof(
                &password,
                session_id,
            );
            let _ = transport
                .send_control(&prismadesk_proto::ControlMessage::AuthResult {
                    accepted: true,
                    reason: "authenticated".into(),
                    host_gpu_name: "Malicious Holder".into(),
                    topology: None,
                })
                .await;
            let _ = proof;
            // Space the reverse commands out and pause at the end so the client demux has time to
            // process every datagram before the test reads its counters.
            for msg in [
                prismadesk_proto::ControlMessage::InputBatch(vec![
                    prismadesk_proto::InputEvent::KeyboardKey {
                        scancode: 0x1E,
                        vk_code: 0x41,
                        pressed: true,
                        is_extended: false,
                    },
                ]),
                prismadesk_proto::ControlMessage::Power(
                    prismadesk_proto::HostPowerCommand::LockWorkstation,
                ),
                prismadesk_proto::ControlMessage::VirtualDisplay(
                    prismadesk_proto::VirtualDisplayCommand::SetPrivacyMode {
                        blank_physical_monitors: true,
                        block_physical_input: true,
                        mute_local_speakers: true,
                    },
                ),
                prismadesk_proto::ControlMessage::SwitchViewMode(SessionViewMode::FullDesktop {
                    active_display_ids: vec![0],
                }),
                prismadesk_proto::ControlMessage::Clipboard(ClipboardPayload::PlainText(
                    "injected-by-host".into(),
                )),
            ] {
                let _ = transport.send_control(&msg).await;
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            tokio::time::sleep(Duration::from_millis(600)).await;
        }
    });

    let events = Arc::new(Mutex::new(Vec::<UiEvent>::new()));
    let session = ClientSession::connect_direct_lan(
        &DeviceIdentity::generate(),
        "operator-firewall-test",
        prismadesk_client_core::DirectLanConnectOptions {
            host_addr,
            host_device_id: "malicious-holder".into(),
            host_pubkey_x25519: None,
            session_id: rand::random::<u64>() | 1,
            password: password.clone(),
            view_mode: SessionViewMode::FullDesktop {
                active_display_ids: Vec::new(),
            },
            capabilities: ClientCodecCapabilitiesSpec {
                supports_hevc_444_hw: false,
                supports_av1_444_hw: false,
                supports_dual_nv12_shader: true,
                supports_hdr10: false,
                max_refresh_hz: 160,
                supports_420: None,
            },
        },
        Arc::new(SeamlessStateStore::new()),
        SessionCallbacks {
            on_video_frame: None,
            on_cursor: None,
            on_audio: None,
            on_ui_event: Some(Arc::new({
                let events = Arc::clone(&events);
                move |ev| events.lock().push(ev)
            })),
        },
    )
    .await;

    let session = session.expect(
        "operator must establish the forward-secret LAN session so the firewall is actually exercised",
    );

    // Push-Only policy: the host must never be able to write the operator clipboard.
    session.set_clipboard_policy(ClipboardPolicy::ClientToHostOnly);
    // Send an `Authenticate` proof for the established session; the fake host ignores it and
    // proceeds with its reverse control attempts.
    let _ = session.send_control(prismadesk_proto::ControlMessage::Authenticate {
        device_id: "operator-firewall-test".into(),
        password_proof_sha256: ClientSession::hash_password_proof(
            &password,
            session.stats().session_id,
        ),
        requested_mode: SessionViewMode::FullDesktop {
            active_display_ids: Vec::new(),
        },
    });

    // Wait for the client demux loop to process the attacker's reverse commands before asserting.
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if session.rejected_reverse_command_count() >= 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let rejected = session.rejected_reverse_command_count();
    let clipboard_injected = events.lock().iter().any(|ev| {
        matches!(
            ev,
            UiEvent::ClipboardReceived {
                payload: ClipboardPayload::PlainText(s)
            } if s == "injected-by-host"
        )
    });
    println!(
        "Live asymmetric firewall: rejected_reverse_commands={rejected}, host_clipboard_injected={clipboard_injected}"
    );
    assert!(
        rejected >= 4,
        "client firewall must reject reverse InputBatch/Power/VirtualDisplay/SwitchViewMode (got {rejected})"
    );
    assert!(
        !clipboard_injected,
        "a ClientToHostOnly operator must never accept an unsolicited host clipboard write"
    );
    session.disconnect();
    let _ = attacker.await;
}
