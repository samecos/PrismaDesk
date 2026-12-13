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

    // 4. Trigger 3-in-1 Remote Power-On (Wake-Buddy LAN WoL + HomeAssistant Smart-Plug Webhook)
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
        default_quality: EncodeQualityMode::HardwareLossless,
        target_fps: 60,
        max_bitrate_kbps: 200_000,
        fec_overhead_percent: 20,
        retransmit_cache_size: 1024,
        service_mode: true,
        dry_run_power: true,
    }));
    let host_task = {
        let rt = Arc::clone(&host_runtime);
        tokio::spawn(async move {
            let _ = rt.run().await;
        })
    };

    // Wait until Host registers online in serverd
    for _ in 0..80 {
        if daemon.registry().is_online("win-rtx5070ti") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(daemon.registry().is_online("win-rtx5070ti"));

    // 6. Client connects to booted RTX 5070 Ti Host -> P2P Hole-Punch + E2EE Auth + 4:4:4 Video + 0ms Cursor + Audio!
    let frames_received = Arc::new(AtomicUsize::new(0));
    let cursors_received = Arc::new(AtomicUsize::new(0));
    let audio_received = Arc::new(AtomicUsize::new(0));

    let f_cnt = Arc::clone(&frames_received);
    let c_cnt = Arc::clone(&cursors_received);
    let a_cnt = Arc::clone(&audio_received);

    let callbacks = SessionCallbacks {
        on_video_frame: Some(Arc::new(move |_frame| {
            f_cnt.fetch_add(1, Ordering::SeqCst);
        })),
        on_cursor: Some(Arc::new(move |_cursor| {
            c_cnt.fetch_add(1, Ordering::SeqCst);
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
            },
            prefer_relay_standby: true,
        },
        Arc::clone(&seamless_store),
        callbacks,
    )
    .await
    .expect("client must punch P2P and connect to RTX 5070 Ti host");

    // Wait for AuthResult + live 4:4:4 frames + cursor + audio
    for _ in 0..80 {
        if session.stats().state == SessionConnectionState::Connected
            && frames_received.load(Ordering::SeqCst) >= 3
            && cursors_received.load(Ordering::SeqCst) >= 2
            && audio_received.load(Ordering::SeqCst) >= 1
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
    assert!(audio_received.load(Ordering::SeqCst) >= 1);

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

    for _ in 0..40 {
        let two_monitors = session
            .topology()
            .map(|t| t.displays.len() >= 2)
            .unwrap_or(false);
        let has_apps = !session.seamless_store().app_catalog().is_empty();
        if two_monitors && has_apps {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let topo = session.topology().expect("topology received");
    assert_eq!(topo.displays.len(), 2);
    assert!(
        topo.displays
            .iter()
            .any(|d| d.is_virtual_idd && d.width == 2732 && d.height == 2048 && d.refresh_hz == 120)
    );
    assert!(!session.seamless_store().app_catalog().is_empty());

    // Clean shutdown
    session.disconnect();
    let _ = buddy_shutdown_tx.send(true);
    host_task.abort();
    buddy_task.abort();
    daemon.shutdown().await;
}
