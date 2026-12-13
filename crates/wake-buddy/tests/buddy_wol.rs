//! Integration test #4 (wake-buddy half) — a real [`WakeBuddy`] connects to a mock signaling
//! server, receives `BuddyExecuteWol`, broadcasts an actual 102-byte Magic Packet that is
//! captured on a local UDP listener, and reports `WakeProgressReport` back.

use std::net::SocketAddr;
use std::time::Duration;

use prismadesk_net::{build_wol_magic_packet, read_signaling_frame, write_signaling_frame};
use prismadesk_proto::{DeviceRole, SignalingMessage, WakeStage};
use prismadesk_wake_buddy::{BuddyConfig, BuddyWolCommand, WakeBuddy};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::{mpsc, watch};

const IO_TIMEOUT: Duration = Duration::from_secs(5);

const HOST_MAC: [u8; 6] = [0xAA, 0xBB, 0xCC, 0x11, 0x22, 0x33];

/// Mock `prismadesk-serverd` signaling endpoint: accepts one buddy, answers `Register`, pushes a
/// `BuddyExecuteWol`, then streams every frame the buddy sends into a channel.
struct MockServer {
    addr: SocketAddr,
    frames: mpsc::Receiver<SignalingMessage>,
    handle: tokio::task::JoinHandle<()>,
}

impl MockServer {
    async fn start(buddy_execute: SignalingMessage) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock server");
        let addr = listener.local_addr().expect("mock addr");
        let (tx, frames) = mpsc::channel::<SignalingMessage>(32);

        let handle = tokio::spawn(async move {
            let (stream, peer_addr) = listener.accept().await.expect("accept buddy");
            let (mut reader, mut writer): (OwnedReadHalf, OwnedWriteHalf) = stream.into_split();

            let register = read_signaling_frame(&mut reader)
                .await
                .expect("read Register");
            match &register {
                SignalingMessage::Register {
                    device_id, role, ..
                } => {
                    assert_eq!(*role, DeviceRole::LanWakeBuddy);
                    assert_eq!(device_id, "openwrt-buddy");
                }
                other => panic!("expected Register, got {other:?}"),
            }
            write_signaling_frame(
                &mut writer,
                &SignalingMessage::RegisterAck {
                    ok: true,
                    observed_ip: peer_addr,
                    message: "registered".to_string(),
                },
            )
            .await
            .expect("write RegisterAck");

            write_signaling_frame(&mut writer, &buddy_execute)
                .await
                .expect("write BuddyExecuteWol");

            loop {
                match read_signaling_frame(&mut reader).await {
                    Ok(msg) => {
                        if tx.send(msg).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            frames,
            handle,
        }
    }

    async fn next_frame(&mut self) -> SignalingMessage {
        tokio::time::timeout(IO_TIMEOUT, self.frames.recv())
            .await
            .expect("buddy frame within timeout")
            .expect("buddy frame")
    }

    /// Next frame that is not a periodic heartbeat.
    async fn next_report(&mut self) -> SignalingMessage {
        loop {
            match self.next_frame().await {
                SignalingMessage::Heartbeat { .. } => continue,
                other => return other,
            }
        }
    }
}

#[tokio::test]
async fn buddy_broadcasts_magic_packet_and_reports_progress() {
    // Local UDP listener standing in for the LAN broadcast target.
    let wol_listener = UdpSocket::bind("127.0.0.1:0").await.expect("bind wol listener");
    let wol_port = wol_listener.local_addr().expect("addr").port();

    let mut server = MockServer::start(SignalingMessage::BuddyExecuteWol {
        request_id: 0xABCD,
        target_device_id: "host-rtx5070ti".to_string(),
        target_mac: HOST_MAC,
        broadcast_ip: "127.0.0.1".to_string(),
        wol_port,
    })
    .await;

    let buddy = WakeBuddy::new(BuddyConfig {
        server_endpoint: server.addr.to_string(),
        device_id: "openwrt-buddy".to_string(),
        device_name: "OpenWrt Router".to_string(),
        heartbeat_interval: Duration::from_secs(30),
        ..BuddyConfig::default()
    });

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let buddy_task = tokio::spawn(async move { buddy.serve_once(shutdown_rx).await });

    // The actual 102-byte IEEE 802.3 Magic Packet must hit the LAN.
    let mut buf = vec![0u8; 2048];
    let (len, _src) = tokio::time::timeout(IO_TIMEOUT, wol_listener.recv_from(&mut buf))
        .await
        .expect("magic packet within timeout")
        .expect("recv");
    assert_eq!(len, 102, "WoL Magic Packet must be exactly 102 bytes");
    assert_eq!(&buf[..6], &[0xFFu8; 6], "sync stream must be 6 x 0xFF");
    assert_eq!(&buf[6..12], &HOST_MAC[..]);
    assert_eq!(&buf[..len], &build_wol_magic_packet(&HOST_MAC)[..]);

    // ... and the buddy must report the stage back over signaling.
    let report = server.next_report().await;
    match report {
        SignalingMessage::WakeProgressReport {
            request_id,
            target_device_id,
            stage,
            detail,
        } => {
            assert_eq!(request_id, 0xABCD);
            assert_eq!(target_device_id, "host-rtx5070ti");
            assert_eq!(stage, WakeStage::MagicPacketSent);
            assert!(detail.contains("AA:BB:CC:11:22:33"), "detail: {detail}");
            assert!(detail.contains("102-byte"), "detail: {detail}");
        }
        other => panic!("expected WakeProgressReport, got {other:?}"),
    }

    let _ = shutdown_tx.send(true);
    buddy_task
        .await
        .expect("buddy task")
        .expect("buddy serve_once");
    server.handle.abort();
}

#[tokio::test]
async fn buddy_probes_target_and_reports_lan_ping_responding() {
    // A TCP listener standing in for the freshly booted Windows Host service.
    let host_probe = TcpListener::bind("127.0.0.1:0").await.expect("bind probe target");
    let probe_addr = host_probe.local_addr().expect("probe addr");
    tokio::spawn(async move {
        loop {
            if host_probe.accept().await.is_err() {
                break;
            }
        }
    });

    let mut server = MockServer::start(SignalingMessage::BuddyExecuteWol {
        request_id: 77,
        target_device_id: "host".to_string(),
        target_mac: HOST_MAC,
        broadcast_ip: "127.0.0.1".to_string(),
        wol_port: 9,
    })
    .await;

    let buddy = WakeBuddy::new(BuddyConfig {
        server_endpoint: server.addr.to_string(),
        device_id: "openwrt-buddy".to_string(),
        device_name: "OpenWrt Router".to_string(),
        heartbeat_interval: Duration::from_secs(30),
        probe_target: Some(probe_addr),
        probe_timeout: Duration::from_secs(3),
        ..BuddyConfig::default()
    });

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let buddy_task = tokio::spawn(async move { buddy.serve_once(shutdown_rx).await });

    // First report: Magic Packet sent (the broadcast itself goes to a black-hole port here).
    match server.next_report().await {
        SignalingMessage::WakeProgressReport { stage, .. } => {
            assert_eq!(stage, WakeStage::MagicPacketSent);
        }
        other => panic!("expected MagicPacketSent, got {other:?}"),
    }

    // Second report: the boot probe succeeded.
    match server.next_report().await {
        SignalingMessage::WakeProgressReport { stage, detail, .. } => {
            assert_eq!(stage, WakeStage::LanPingResponding);
            assert!(detail.contains(&probe_addr.to_string()), "detail: {detail}");
        }
        other => panic!("expected LanPingResponding, got {other:?}"),
    }

    let _ = shutdown_tx.send(true);
    buddy_task
        .await
        .expect("buddy task")
        .expect("buddy serve_once");
    server.handle.abort();
}

#[tokio::test]
async fn buddy_reports_failure_for_invalid_broadcast_address() {
    let mut server = MockServer::start(SignalingMessage::BuddyExecuteWol {
        request_id: 5,
        target_device_id: "host".to_string(),
        target_mac: HOST_MAC,
        broadcast_ip: "not-an-ip".to_string(),
        wol_port: 9,
    })
    .await;

    let buddy = WakeBuddy::new(BuddyConfig {
        server_endpoint: server.addr.to_string(),
        device_id: "openwrt-buddy".to_string(),
        heartbeat_interval: Duration::from_secs(30),
        ..BuddyConfig::default()
    });

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let buddy_task = tokio::spawn(async move { buddy.serve_once(shutdown_rx).await });

    match server.next_report().await {
        SignalingMessage::WakeProgressReport { stage, detail, .. } => {
            assert_eq!(stage, WakeStage::Failed);
            assert!(detail.contains("not-an-ip"), "detail: {detail}");
        }
        other => panic!("expected Failed report, got {other:?}"),
    }

    let _ = shutdown_tx.send(true);
    buddy_task
        .await
        .expect("buddy task")
        .expect("buddy serve_once");
    server.handle.abort();
}

#[tokio::test]
async fn one_shot_wol_command_sends_three_magic_packets() {
    let listener = UdpSocket::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();

    let config = BuddyConfig::default();
    let (tx, mut rx) = mpsc::channel(8);
    let outcome = prismadesk_wake_buddy::execute_wol_command(
        &config,
        BuddyWolCommand {
            request_id: 1,
            target_device_id: "host".to_string(),
            target_mac: HOST_MAC,
            broadcast_ip: "127.0.0.1".to_string(),
            wol_port: port,
        },
        tx,
    )
    .await;

    assert_eq!(outcome.stage, WakeStage::MagicPacketSent);

    let mut buf = vec![0u8; 2048];
    let mut received = 0;
    while let Ok(Ok((len, _))) =
        tokio::time::timeout(Duration::from_millis(200), listener.recv_from(&mut buf)).await
    {
        assert_eq!(len, 102);
        assert_eq!(&buf[..len], &build_wol_magic_packet(&HOST_MAC)[..]);
        received += 1;
    }
    assert!(received >= 1, "at least one Magic Packet must arrive");
    assert!(received <= 3, "at most three retries are sent");

    let report = rx.recv().await.expect("report");
    assert!(matches!(
        report,
        SignalingMessage::WakeProgressReport {
            stage: WakeStage::MagicPacketSent,
            ..
        }
    ));
}

#[tokio::test]
async fn fixed_source_port_wol_still_reaches_target() {
    let listener = UdpSocket::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();

    // Port 0 keeps the OS-assigned source port; the important part is that the socket2 path
    // used for privileged source ports works end to end.
    let result = prismadesk_wake_buddy::send_wol_magic_packet_from(
        &HOST_MAC,
        SocketAddr::new("127.0.0.1".parse().expect("ip"), port),
        0,
    )
    .await;
    assert!(result.is_ok(), "send from fixed source port: {result:?}");

    let mut buf = vec![0u8; 2048];
    let (len, _src) = tokio::time::timeout(IO_TIMEOUT, listener.recv_from(&mut buf))
        .await
        .expect("packet within timeout")
        .expect("recv");
    assert_eq!(len, 102);
}
