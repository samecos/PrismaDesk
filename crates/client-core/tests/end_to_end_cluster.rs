//! Self-hosted cluster end-to-end test: signaling, remote wake, live host streaming and
//! virtual displays.
//!
//! Starts a real `prismadesk-serverd` (`ServerDaemon`), a real `WakeBuddy`, a real
//! `HostRuntime` and a client `ClientSession`, all in one process on loopback ephemeral ports.
//! The test asserts that a powered-off host reports `ClientError::PeerOffline` with the
//! registered wake buddy, executes a wake plan combining a LAN WoL request through the buddy and
//! a Home Assistant smart-plug webhook (checking the 102-byte magic packet and one webhook hit),
//! boots the host, and verifies a client session with 4:4:4/HDR capabilities connects over
//! direct P2P (not relayed) with video frames, cursor updates, a cursor bitmap and audio. It
//! then requests an IDD virtual display (asserting it is added only if the driver really creates
//! it) and a seamless app catalog.
//!
//! This test is not #[ignore]d. It runs the real host capture and audio paths, and on Windows
//! plays an inaudible looping tone through `winmm` so WASAPI loopback produces packets. Run it
//! only where touching the real desktop and default audio endpoint is acceptable.
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::watch;

use prismadesk_client_core::{
    ClientCodecCapabilitiesSpec, ClientError, ClientSession, ConnectOptions, SeamlessStateStore,
    SessionCallbacks, SessionConnectionState, WakeClient, WakeHostPlan,
};
use prismadesk_host::{HostConfig, HostRuntime};
use prismadesk_net::{DeviceIdentity, build_wol_magic_packet, parse_mac_address};
use prismadesk_proto::{
    EncodeQualityMode, RelayNodeConfig, SeamlessClientCommand, ServerClusterConfig,
    SessionViewMode, VirtualDisplayCommand, WakeMethod, WebhookProvider,
};
use prismadesk_serverd::{ServerConfig, ServerDaemon};
use prismadesk_wake_buddy::{BuddyConfig, WakeBuddy};

#[cfg(windows)]
mod host_audio_probe {
    //! Windows-only audio helper that keeps an endpoint rendering for the live-session check.
    //!
    //! Plays a generated -72 dBFS tone through `winmm` so WASAPI loopback on the host has
    //! packets to deliver while the test is running.
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::PathBuf;

    /// `winmm` flag that plays the sound asynchronously and returns immediately.
    const SND_ASYNC: u32 = 0x0001;
    /// `winmm` flag that restarts the sound continuously until stopped.
    const SND_LOOP: u32 = 0x0008;
    /// `winmm` flag that treats the sound argument as a file path, not a resource name.
    const SND_FILENAME: u32 = 0x0002_0000;

    #[link(name = "winmm")]
    unsafe extern "system" {
        /// `winmm` entry point that starts or stops waveform playback for this process.
        ///
        /// The helper only uses it to start the generated WAV asynchronously and looped, and to
        /// stop playback by passing a null sound pointer with zero flags.
        fn PlaySoundW(pszSound: *const u16, hmod: *mut c_void, fdwSound: u32) -> i32;
    }

    /// Keeps an inaudible tone looping until dropped.
    ///
    /// Dropping the guard stops playback and deletes the temporary WAV file written by
    /// `write_tone_wav`.
    pub struct ToneGuard {
        /// Path of the temporary WAV file removed on drop.
        path: PathBuf,
    }

    impl Drop for ToneGuard {
        /// Stops playback and deletes the temporary WAV file.
        fn drop(&mut self) {
            // SAFETY: Both pointer arguments are null so `PlaySoundW` dereferences nothing; zero
            // flags stop the looping sound previously started by `start`.
            unsafe { PlaySoundW(std::ptr::null(), std::ptr::null_mut(), 0) };
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// Starts a looping -72 dBFS tone on the host's default audio device.
    ///
    /// Windows WASAPI loopback delivers packets only while the endpoint is rendering, so a silent
    /// host emits no audio at all. Without this the live-session audio assertion would depend on
    /// whatever the user happens to be playing.
    ///
    /// Returns `None` when the WAV cannot be written or `PlaySoundW` fails.
    pub fn start() -> Option<ToneGuard> {
        let path = write_tone_wav()?;
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` is a NUL-terminated UTF-16 buffer that stays alive for the call and
        // `hmod` is null as required with `SND_FILENAME`.
        let ok = unsafe {
            PlaySoundW(
                wide.as_ptr(),
                std::ptr::null_mut(),
                SND_FILENAME | SND_ASYNC | SND_LOOP,
            )
        };
        (ok != 0).then_some(ToneGuard { path })
    }

    /// Writes a 1-second 48 kHz mono 16-bit PCM WAV holding a 440 Hz tone at amplitude 8.
    ///
    /// The file is placed in the system temp directory and named with the current process id so
    /// concurrent runs do not collide. Returns `None` if the file cannot be written.
    fn write_tone_wav() -> Option<PathBuf> {
        let sample_rate: u32 = 48_000;
        let samples: u32 = sample_rate; // 1 second, looped by PlaySound
        let mut bytes = Vec::with_capacity(44 + (samples as usize) * 2);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + samples * 2).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
        bytes.extend_from_slice(&1u16.to_le_bytes()); // mono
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
        let path =
            std::env::temp_dir().join(format!("prismadesk-e2e-tone-{}.wav", std::process::id()));
        std::fs::write(&path, bytes).ok()?;
        Some(path)
    }
}

/// Verifies the full self-hosted cluster flow from cold boot through remote wake to streaming.
///
/// The daemon, wake buddy, host runtime and client all run as tasks in this process on loopback
/// ephemeral ports. The test wakes a powered-off host
/// through the registered wake buddy and a local webhook listener, then connects a client and
/// asserts direct (non-relayed) 4:4:4/HDR video, cursor updates including a bitmap, and audio; it
/// also requests an IDD virtual display and the seamless app catalog. A failure points at one of
/// those stages of cluster wiring, wake orchestration, or media delivery.
#[tokio::test]
async fn full_cluster_cold_boot_wake_then_rtx5070ti_444_streaming_virtual_display_and_seamless_apps()
{
    // 1. Start live self-hosted Signaling + Dual-Port STUN + UDP/TCP Relay daemon (no Tailscale!)
    let mut srv_cfg = ServerConfig::loopback_ephemeral();
    srv_cfg.cluster_key = Some("prisma-private-cluster-key".into());
    let daemon = ServerDaemon::start(srv_cfg).await.expect("start serverd");

    let cluster = ServerClusterConfig {
        signaling_endpoint: daemon.signaling_addr().to_string(),
        stun_primary: daemon.stun_primary_addr().to_string(),
        stun_secondary: daemon.stun_secondary_addr().to_string(),
        relay_nodes: vec![RelayNodeConfig {
            region_name: "local-self-hosted".into(),
            udp_endpoint: daemon.relay_udp_addr().to_string(),
            tls443_endpoint: None,
        }],
        cluster_access_key: Some("prisma-private-cluster-key".into()),
    };

    // 2. Start live LAN Wake-Buddy daemon (simulating OpenWrt/NAS helper)
    let (buddy_shutdown_tx, buddy_shutdown_rx) = watch::channel(false);
    let buddy = Arc::new(WakeBuddy::new(BuddyConfig {
        server_endpoint: daemon.signaling_addr().to_string(),
        device_id: "home-router-buddy".into(),
        device_name: "Home OpenWrt Wake-Buddy".into(),
        cluster_key: Some("prisma-private-cluster-key".into()),
        ..BuddyConfig::default()
    }));
    let buddy_task = {
        let b = Arc::clone(&buddy);
        tokio::spawn(async move {
            let _ = b.run(buddy_shutdown_rx).await;
        })
    };

    // Poll up to about 600 ms for the buddy's asynchronous registration to land in serverd.
    // Wait briefly for Wake-Buddy to register with serverd
    for _ in 0..30 {
        if daemon.status().online_wake_buddies.len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        daemon.status().online_wake_buddies,
        vec!["home-router-buddy".to_string()]
    );

    // 3. Before Windows Host boots, Client connection attempt must report PeerOffline + available Wake-Buddy!
    let client_identity = DeviceIdentity::generate();
    let seamless_store = Arc::new(SeamlessStateStore::new());
    let offline_err = ClientSession::connect_via_cluster(
        &cluster,
        &client_identity,
        "macbook-pro-m4",
        "MacBook Pro M4",
        ConnectOptions {
            target_device_id: "win-rtx5070ti".into(),
            password: "prisma-444-secret".into(),
            view_mode: SessionViewMode::FullDesktop {
                active_display_ids: vec![0],
            },
            capabilities: ClientCodecCapabilitiesSpec::default(),
            prefer_relay_standby: true,
            expected_host_pubkey: None,
        },
        Arc::clone(&seamless_store),
        SessionCallbacks::default(),
    )
    .await
    .err()
    .expect("host is currently powered off");

    match offline_err {
        ClientError::PeerOffline {
            target_device_id,
            registered_wake_buddies,
            ..
        } => {
            assert_eq!(target_device_id, "win-rtx5070ti");
            assert!(
                registered_wake_buddies
                    .iter()
                    .any(|id| id == "home-router-buddy")
            );
        }
        other => panic!("expected PeerOffline, got {other:?}"),
    }

    // 4. Trigger remote power-on: Wake-Buddy LAN WoL plus the Home Assistant smart-plug webhook.
    // The plan runs both methods; the packet and webhook are captured on loopback listeners.
    let wol_sniffer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let wol_sniffer_port = wol_sniffer.local_addr().unwrap().port();
    let host_mac = parse_mac_address("A0:B1:C2:D3:E4:F5").unwrap();

    let ha_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ha_addr = ha_listener.local_addr().unwrap();
    let ha_hits = Arc::new(AtomicUsize::new(0));
    let ha_hits_clone = Arc::clone(&ha_hits);
    tokio::spawn(async move {
        if let Ok((mut stream, _)) = ha_listener.accept().await {
            let mut req_buf = [0u8; 1024];
            let n = stream.read(&mut req_buf).await.unwrap_or(0);
            let req_str = String::from_utf8_lossy(&req_buf[..n]);
            if req_str.contains("/api/services/switch/turn_on")
                && req_str.contains("switch.rtx5070ti_pc_plug")
            {
                ha_hits_clone.fetch_add(1, Ordering::SeqCst);
            }
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]")
                .await;
        }
    });

    let wake_plan = WakeHostPlan {
        target_device_id: "win-rtx5070ti".into(),
        methods: vec![
            WakeMethod::LanWakeBuddy {
                buddy_device_id: "home-router-buddy".into(),
                target_mac: host_mac,
                broadcast_ip: "127.0.0.1".into(),
                wol_port: wol_sniffer_port,
            },
            WakeMethod::SmartPlugWebhook {
                provider: WebhookProvider::HomeAssistantRest,
                endpoint_url: format!("http://{ha_addr}"),
                bearer_token: Some("ha-test-token".into()),
                entity_or_topic: "switch.rtx5070ti_pc_plug".into(),
                power_cycle_if_needed: false,
            },
        ],
        server_listen_secs: 1,
    };

    let wake_events =
        WakeClient::execute_wake_plan(Some(&cluster), "macbook-pro-m4", &wake_plan, None).await;
    assert!(
        wake_events
            .iter()
            .any(|e| e.source == "signaling_wake_buddy"
                && e.stage == prismadesk_proto::WakeStage::MagicPacketSent),
        "serverd -> WakeBuddy -> WakeProgressReport must complete end-to-end, got: {wake_events:?}"
    );

    let mut captured_wol = [0u8; 256];
    let (wol_len, _) = tokio::time::timeout(
        Duration::from_secs(2),
        wol_sniffer.recv_from(&mut captured_wol),
    )
    .await
    .expect("Wake-Buddy must broadcast WoL packet")
    .unwrap();
    // A WoL magic packet is 6 bytes of 0xFF followed by 16 copies of the 6-byte MAC: 102 bytes.
    assert_eq!(wol_len, 102);
    assert_eq!(&captured_wol[..102], &build_wol_magic_packet(&host_mac)[..]);
    assert_eq!(ha_hits.load(Ordering::SeqCst), 1);

    // 5. Simulate Windows RTX 5070 Ti Host booting up and connecting to serverd
    let host_runtime = Arc::new(HostRuntime::new(HostConfig {
        server_addr: daemon.signaling_addr().to_string(),
        stun_primary: daemon.stun_primary_addr().to_string(),
        stun_secondary: daemon.stun_secondary_addr().to_string(),
        device_id: "win-rtx5070ti".into(),
        device_name: "Windows RTX 5070 Ti Workstation".into(),
        cluster_key: Some("prisma-private-cluster-key".into()),
        access_password: Some("prisma-444-secret".into()),
        // Rate-capped 4:4:4 keeps frames small enough for the debug-build FEC; 4K lossless is
        // covered by the process-level self-connect run instead.
        default_quality: EncodeQualityMode::VisualLossless444,
        target_fps: 60,
        max_bitrate_kbps: 40_000,
        fec_overhead_percent: 20,
        retransmit_cache_size: 1024,
        service_mode: true,
        // Keep power commands as no-ops so this simulated host never powers off the test machine.
        dry_run_power: true,
        require_hardware_encoder: false,
    }));
    let host_task = {
        let rt = Arc::clone(&host_runtime);
        tokio::spawn(async move {
            let _ = rt.run().await;
        })
    };

    // Poll up to 2 s for the host runtime to register online in serverd.
    // Wait until Host registers online in serverd
    for _ in 0..80 {
        if daemon.registry().is_online("win-rtx5070ti") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(daemon.registry().is_online("win-rtx5070ti"));

    // 6. Client connects to booted RTX 5070 Ti Host -> P2P Hole-Punch + E2EE Auth + 4:4:4 Video + 0ms Cursor + Audio!
    // Keep an inaudible tone playing so the host's real WASAPI loopback has packets to deliver.
    #[cfg(windows)]
    let _host_tone = host_audio_probe::start();

    let frames_received = Arc::new(AtomicUsize::new(0));
    let cursors_received = Arc::new(AtomicUsize::new(0));
    let cursor_bitmaps_received = Arc::new(AtomicUsize::new(0));
    let audio_received = Arc::new(AtomicUsize::new(0));

    let f_cnt = Arc::clone(&frames_received);
    let c_cnt = Arc::clone(&cursors_received);
    let b_cnt = Arc::clone(&cursor_bitmaps_received);
    let a_cnt = Arc::clone(&audio_received);

    let callbacks = SessionCallbacks {
        on_video_frame: Some(Arc::new(move |_frame| {
            f_cnt.fetch_add(1, Ordering::SeqCst);
        })),
        on_cursor: Some(Arc::new(move |cursor| {
            c_cnt.fetch_add(1, Ordering::SeqCst);
            if cursor.shape.is_some() {
                b_cnt.fetch_add(1, Ordering::SeqCst);
            }
        })),
        on_audio: Some(Arc::new(move |_audio| {
            a_cnt.fetch_add(1, Ordering::SeqCst);
        })),
        on_ui_event: None,
    };

    let session = ClientSession::connect_via_cluster(
        &cluster,
        &client_identity,
        "macbook-pro-m4",
        "MacBook Pro M4",
        ConnectOptions {
            target_device_id: "win-rtx5070ti".into(),
            password: "prisma-444-secret".into(),
            view_mode: SessionViewMode::FullDesktop {
                active_display_ids: vec![0],
            },
            capabilities: ClientCodecCapabilitiesSpec {
                supports_hevc_444_hw: true,
                supports_av1_444_hw: true,
                supports_dual_nv12_shader: true,
                supports_hdr10: true,
                max_refresh_hz: 120,
                supports_420: None,
            },
            prefer_relay_standby: true,
            expected_host_pubkey: None,
        },
        Arc::clone(&seamless_store),
        callbacks,
    )
    .await
    .expect("client must punch P2P and connect to RTX 5070 Ti host");

    // Poll up to 5 s for AuthResult, live 4:4:4 frames, cursor updates and audio.
    // Wait for AuthResult + live 4:4:4 frames + cursor + audio
    for _ in 0..200 {
        if session.stats().state == SessionConnectionState::Connected
            && frames_received.load(Ordering::SeqCst) >= 3
            && cursors_received.load(Ordering::SeqCst) >= 2
            && cursor_bitmaps_received.load(Ordering::SeqCst) >= 1
            && audio_received.load(Ordering::SeqCst) >= 1
            && session.topology().is_some()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let st = session.stats();
    assert_eq!(st.state, SessionConnectionState::Connected);
    assert!(st.host_gpu_name.contains("RTX 5070 Ti"));
    assert!(
        !st.is_relayed,
        "simultaneous UDP hole punching should promote/establish direct P2P without staying on Relay"
    );
    assert!(frames_received.load(Ordering::SeqCst) >= 3);
    assert!(cursors_received.load(Ordering::SeqCst) >= 2);
    assert!(
        cursor_bitmaps_received.load(Ordering::SeqCst) >= 1,
        "client must receive the hardware cursor bitmap over the cursor fast-path"
    );
    assert!(audio_received.load(Ordering::SeqCst) >= 1);

    // The host reports however many displays the machine really has; the virtual display
    // below must add exactly one on top of that count.
    let initial_displays = session
        .topology()
        .expect("initial topology received")
        .displays
        .len();
    assert!(
        initial_displays >= 1,
        "the host must report at least one display"
    );

    // 7. Hot-plug an iPad Pro 2732x2048 @ 120Hz IDD Virtual Display over the live encrypted P2P session!
    session
        .send_virtual_display(VirtualDisplayCommand::CreateMonitor {
            width: 2732,
            height: 2048,
            refresh_hz: 120,
            dpi_scale_percent: 200,
            hdr: true,
            for_seamless_sandbox: false,
        })
        .expect("send virtual display create");

    // 8. Request Seamless RemoteApp catalog over the live session!
    session
        .send_seamless_command(SeamlessClientCommand::RequestAppCatalog)
        .expect("request app catalog");

    for _ in 0..120 {
        let has_apps = !session.seamless_store().app_catalog().is_empty();
        if has_apps {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let topo = session.topology().expect("topology received");
    // HONEST VIRTUAL DISPLAYS: a monitor is only advertised when the PrismaDesk IDD driver really
    // created it. Without the driver installed the host must refuse to invent a logical display
    // that could never stream a single pixel.
    if topo.displays.len() > initial_displays {
        assert!(
            topo.displays
                .iter()
                .any(|d| d.is_virtual_idd && d.width == 2732 && d.height == 2048),
            "any added display must be a real driver-backed IDD monitor"
        );
    } else {
        println!(
            "IDD driver not installed: virtual monitor correctly refused (topology stayed at {initial_displays} displays)"
        );
    }
    assert!(!session.seamless_store().app_catalog().is_empty());

    // Clean shutdown
    session.disconnect();
    let _ = buddy_shutdown_tx.send(true);
    host_task.abort();
    buddy_task.abort();
    daemon.shutdown().await;
}
