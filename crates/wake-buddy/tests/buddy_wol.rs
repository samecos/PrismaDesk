//! Integration tests for the wake-buddy side of the cold-boot wake contract.
//!
//! The tests drive a real `WakeBuddy` against a small in-process mock signaling server
//! (`MockServer`) and local loopback UDP/TCP listeners, so no `serverd` instance or external
//! network is required.
//! They cover the full WoL flow (a real 102-byte Magic Packet captured locally plus the
//! `WakeProgressReport`), optional TCP boot probing, failure reporting for an invalid broadcast
//! address, one-shot command retries, and the fixed-source-port UDP send path. The server half of
//! the same contract is covered by `crates/serverd/tests/wake_flow.rs`; neither crate depends on
//! the other.

use std::net::SocketAddr;
use std::time::Duration;

use prismadesk_net::{build_wol_magic_packet, read_signaling_frame, write_signaling_frame};
use prismadesk_proto::{DeviceRole, SignalingMessage, WakeStage};
use prismadesk_wake_buddy::{BuddyConfig, BuddyWolCommand, WakeBuddy};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::{mpsc, watch};

/// Per-operation timeout for mock signaling frame reads so a missing reply fails the test promptly
/// instead of hanging the suite.
const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Placeholder target MAC address used as the Wake-on-LAN target in every test.
const HOST_MAC: [u8; 6] = [0xAA, 0xBB, 0xCC, 0x11, 0x22, 0x33];

/// Mock `prismadesk-serverd` signaling endpoint for a single buddy connection.
///
/// Accepts one TCP connection, asserts the buddy's `Register`, answers with `RegisterAck`, pushes
/// the supplied `BuddyExecuteWol`, then forwards every frame the buddy sends into a channel until
/// the connection closes or the receiver is dropped.
struct MockServer {
    addr: SocketAddr,
    frames: mpsc::Receiver<SignalingMessage>,
    handle: tokio::task::JoinHandle<()>,
}

impl MockServer {
    /// Binds an ephemeral loopback listener, spawns the mock server task, and pushes
    /// `buddy_execute` immediately after `RegisterAck`.
    ///
    /// # Panics
    ///
    /// Panics if the listener cannot bind or its address cannot be read.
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

    /// Waits up to [`IO_TIMEOUT`] for the next frame sent by the buddy.
    ///
    /// # Panics
    ///
    /// Panics if no frame arrives in time or the server task has closed the channel.
    async fn next_frame(&mut self) -> SignalingMessage {
        tokio::time::timeout(IO_TIMEOUT, self.frames.recv())
            .await
            .expect("buddy frame within timeout")
            .expect("buddy frame")
    }

    /// Returns the next frame that is not a periodic `Heartbeat`.
    ///
    /// # Panics
    ///
    /// Panics if no non-heartbeat frame arrives within [`IO_TIMEOUT`].
    async fn next_report(&mut self) -> SignalingMessage {
        loop {
            match self.next_frame().await {
                SignalingMessage::Heartbeat { .. } => continue,
                other => return other,
            }
        }
    }
}

/// Verifies that a real `WakeBuddy` registers, handles `BuddyExecuteWol` by sending a 102-byte
/// Magic Packet to the requested UDP endpoint, and reports `MagicPacketSent` with the formatted MAC
/// and packet size in the detail.
///
/// The listener binds loopback and supplies its ephemeral port as `wol_port`, so the test checks
/// the exact packet bytes (sync stream, MAC and full packet) as well as the report. A failure means
/// command handling, packet construction or progress reporting regressed.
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

    // The buddy must also report the send stage back over signaling.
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

    // Signal shutdown and wait for the buddy task before aborting the mock server.
    let _ = shutdown_tx.send(true);
    buddy_task
        .await
        .expect("buddy task")
        .expect("buddy serve_once");
    server.handle.abort();
}

/// Verifies that when `probe_target` is configured, the buddy reports `MagicPacketSent` followed
/// by `LanPingResponding` once a TCP connection to the probe target succeeds.
///
/// A local TCP listener stands in for the freshly booted Windows Host; the WoL target is
/// `127.0.0.1:9` and is not captured here. A failure means the boot probe did not run, did not
/// retry, or reported the wrong stage or target detail.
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

    // First report: Magic Packet sent (the WoL target is 127.0.0.1:9 and is not captured here).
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

    // Signal shutdown and wait for the buddy task before aborting the mock server.
    let _ = shutdown_tx.send(true);
    buddy_task
        .await
        .expect("buddy task")
        .expect("buddy serve_once");
    server.handle.abort();
}

/// Verifies that an unparsable `broadcast_ip` produces a terminal `Failed` progress report
/// containing the offending value without leaving the buddy task hung.
///
/// A failure means invalid wake commands are dropped silently or crash the buddy loop.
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

    // Signal shutdown and wait for the buddy task before aborting the mock server.
    let _ = shutdown_tx.send(true);
    buddy_task
        .await
        .expect("buddy task")
        .expect("buddy serve_once");
    server.handle.abort();
}

/// Verifies that `execute_wol_command` sends between one and three copies of the 102-byte Magic
/// Packet, reports `MagicPacketSent` through the supplied channel, and returns an outcome with the
/// same stage.
///
/// UDP is lossy, so the test drains the listener with a short timeout and accepts 1..=3 arrivals.
/// A failure means retry moderation or the one-shot report contract regressed.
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
    // Drain all copies that arrive within a short idle window; UDP may drop a duplicate.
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

/// Verifies that `send_wol_magic_packet_from` works end to end with source port 0, which asks the
/// OS for an ephemeral source port while still exercising the socket2 send path used for
/// privileged fixed source ports.
///
/// The test only checks that a 102-byte packet reaches the listener, not its exact bytes. A
/// failure means that path is broken even in the common ephemeral-source-port configuration.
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
