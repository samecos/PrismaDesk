//! Integration tests for the server half of the cold-boot wake contract.
//!
//! Every test starts `ServerDaemon` with `ServerConfig::loopback_ephemeral()` and connects minimal
//! cleartext TCP signaling peers; WAN-direct tests add a loopback UDP listener. The suite covers
//! `PeerOffline` responses (including registered wake buddies and missing last-seen metadata),
//! LAN wake-buddy dispatch and progress forwarding, server-blasted WAN-direct Magic Packets,
//! failure reports for an offline buddy and server-unsupported smart-plug webhooks, automatic
//! `HostServiceOnline` completion when the woken host registers, and retention of offline last-seen
//! metadata.
//!
//! The wake-buddy half of the same contract lives in
//! `crates/wake-buddy/tests/buddy_wol.rs` (which links a real `WakeBuddy` against a mock
//! signaling server), because neither crate may depend on the other.
use std::net::SocketAddr;
use std::time::Duration;

use prismadesk_net::{build_wol_magic_packet, read_signaling_frame, write_signaling_frame};
use prismadesk_proto::{
    DeviceRole, NatType, SignalingMessage, WakeMethod, WakeStage, WebhookProvider,
};
use prismadesk_serverd::{ServerConfig, ServerDaemon};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpStream, UdpSocket};

/// Per-operation timeout for signaling reads and writes so a stalled socket fails the test
/// promptly instead of hanging the suite.
const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Minimal cleartext TCP signaling client used by the server-side wake tests.
///
/// Each test registers fresh peers against its own loopback daemon using fixed placeholder key,
/// NAT and MAC metadata.
struct TestPeer {
    reader: OwnedReadHalf,
    writer: OwnedWriteHalf,
}

impl TestPeer {
    /// Connects an unencrypted signaling peer to `addr`.
    ///
    /// # Panics
    ///
    /// Panics if the TCP connection fails or `TCP_NODELAY` cannot be set.
    async fn connect(addr: SocketAddr) -> Self {
        let stream = TcpStream::connect(addr).await.expect("connect signaling");
        stream.set_nodelay(true).expect("nodelay");
        let (reader, writer) = stream.into_split();
        Self { reader, writer }
    }

    /// Sends one signaling frame and waits up to [`IO_TIMEOUT`] for the write to finish.
    ///
    /// # Panics
    ///
    /// Panics if the write times out or fails.
    async fn send(&mut self, msg: &SignalingMessage) {
        tokio::time::timeout(IO_TIMEOUT, write_signaling_frame(&mut self.writer, msg))
            .await
            .expect("write within timeout")
            .expect("write frame");
    }

    /// Reads one signaling frame, waiting at most [`IO_TIMEOUT`] for the server.
    ///
    /// # Panics
    ///
    /// Panics if the read times out or fails.
    async fn recv(&mut self) -> SignalingMessage {
        tokio::time::timeout(IO_TIMEOUT, read_signaling_frame(&mut self.reader))
            .await
            .expect("read within timeout")
            .expect("read frame")
    }

    /// Sends a cleartext `Register` with placeholder key material and waits for a successful
    /// `RegisterAck`.
    ///
    /// # Panics
    ///
    /// Panics if the registration is rejected or the reply is not a `RegisterAck`.
    async fn register(&mut self, device_id: &str, role: DeviceRole) {
        self.send(&SignalingMessage::Register {
            device_id: device_id.to_string(),
            device_name: format!("{device_id}-name"),
            role,
            cluster_key: None,
            public_key_x25519: [5u8; 32],
            nat_type: NatType::OpenInternet,
            candidates: vec![],
            host_mac_addrs: vec![],
        })
        .await;
        match self.recv().await {
            SignalingMessage::RegisterAck { ok, .. } => assert!(ok, "registration must succeed"),
            other => panic!("expected RegisterAck, got {other:?}"),
        }
    }
}

/// Placeholder target MAC address used as the Wake-on-LAN target in every test.
const HOST_MAC: [u8; 6] = [0xAA, 0xBB, 0xCC, 0x11, 0x22, 0x33];

/// Verifies that a request for an unknown host returns `PeerOffline` with no last-seen timestamp
/// and the sorted list of online `LanWakeBuddy` device IDs.
///
/// A failure means clients cannot discover a LAN wake buddy when the target host is offline.
#[tokio::test]
async fn offline_host_reports_peer_offline_and_lists_online_wake_buddies() {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");

    let mut buddy = TestPeer::connect(daemon.signaling_addr()).await;
    buddy.register("openwrt-buddy", DeviceRole::LanWakeBuddy).await;
    let mut client = TestPeer::connect(daemon.signaling_addr()).await;
    client
        .register("client", DeviceRole::ControllerClient)
        .await;

    client
        .send(&SignalingMessage::ConnectRequest {
            requester_id: "client".to_string(),
            target_device_id: "powered-off-host".to_string(),
            requester_pubkey: [1u8; 32],
            requester_nat: NatType::FullCone,
            requester_candidates: vec![],
            prefer_relay_standby: false,
        })
        .await;

    match client.recv().await {
        SignalingMessage::PeerOffline {
            target_device_id,
            last_seen_unix_secs,
            registered_wake_buddies,
        } => {
            assert_eq!(target_device_id, "powered-off-host");
            assert!(last_seen_unix_secs.is_none(), "never-seen host has no timestamp");
            assert_eq!(registered_wake_buddies, vec!["openwrt-buddy".to_string()]);
        }
        other => panic!("expected PeerOffline, got {other:?}"),
    }

    daemon.shutdown().await;
}

/// Verifies the full LAN wake orchestration: `WakeHostRequest` dispatches `BuddyExecuteWol` to
/// the selected buddy and reports `MagicPacketSent` to the requester, the buddy's own progress
/// report is forwarded back to the requester, and host registration emits a terminal
/// `HostServiceOnline` report and clears the pending wake.
///
/// A failure means the wake request state machine or progress routing is broken.
#[tokio::test]
async fn wake_request_dispatches_to_buddy_and_host_online_completes_it() {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");

    let mut buddy = TestPeer::connect(daemon.signaling_addr()).await;
    buddy.register("openwrt-buddy", DeviceRole::LanWakeBuddy).await;
    let mut client = TestPeer::connect(daemon.signaling_addr()).await;
    client
        .register("client", DeviceRole::ControllerClient)
        .await;

    client
        .send(&SignalingMessage::WakeHostRequest {
            requester_id: "client".to_string(),
            target_device_id: "host-rtx5070ti".to_string(),
            methods: vec![WakeMethod::LanWakeBuddy {
                buddy_device_id: "openwrt-buddy".to_string(),
                target_mac: HOST_MAC,
                broadcast_ip: "192.168.1.255".to_string(),
                wol_port: 9,
            }],
        })
        .await;

    // 1. The LAN buddy receives the exact WoL instruction.
    let request_id = match buddy.recv().await {
        SignalingMessage::BuddyExecuteWol {
            request_id,
            target_device_id,
            target_mac,
            broadcast_ip,
            wol_port,
        } => {
            assert_eq!(target_device_id, "host-rtx5070ti");
            assert_eq!(target_mac, HOST_MAC);
            assert_eq!(broadcast_ip, "192.168.1.255");
            assert_eq!(wol_port, 9);
            request_id
        }
        other => panic!("expected BuddyExecuteWol, got {other:?}"),
    };

    // 2. The requester is notified that the wake command was dispatched.
    match client.recv().await {
        SignalingMessage::WakeProgressReport {
            request_id: report_id,
            target_device_id,
            stage,
            detail,
        } => {
            assert_eq!(report_id, request_id);
            assert_eq!(target_device_id, "host-rtx5070ti");
            assert_eq!(stage, WakeStage::MagicPacketSent);
            assert!(detail.contains("openwrt-buddy"), "detail: {detail}");
            assert!(detail.contains("AA:BB:CC:11:22:33"), "detail: {detail}");
        }
        other => panic!("expected WakeProgressReport, got {other:?}"),
    }

    assert_eq!(daemon.registry().pending_wake_count(), 1);

    // 3. The buddy's own progress report is forwarded back to the waiting client.
    buddy
        .send(&SignalingMessage::WakeProgressReport {
            request_id,
            target_device_id: "host-rtx5070ti".to_string(),
            stage: WakeStage::LanPingResponding,
            detail: "host answered TCP probe".to_string(),
        })
        .await;
    match client.recv().await {
        SignalingMessage::WakeProgressReport {
            request_id: report_id,
            stage,
            detail,
            ..
        } => {
            assert_eq!(report_id, request_id);
            assert_eq!(stage, WakeStage::LanPingResponding);
            assert_eq!(detail, "host answered TCP probe");
        }
        other => panic!("expected forwarded WakeProgressReport, got {other:?}"),
    }

    // 4. When the woken Windows Host registers, `HostServiceOnline` is emitted automatically.
    let mut host = TestPeer::connect(daemon.signaling_addr()).await;
    host.register("host-rtx5070ti", DeviceRole::WindowsHost).await;

    match client.recv().await {
        SignalingMessage::WakeProgressReport {
            request_id: report_id,
            target_device_id,
            stage,
            ..
        } => {
            assert_eq!(report_id, request_id);
            assert_eq!(target_device_id, "host-rtx5070ti");
            assert_eq!(stage, WakeStage::HostServiceOnline);
        }
        other => panic!("expected HostServiceOnline report, got {other:?}"),
    }
    assert_eq!(daemon.registry().pending_wake_count(), 0);

    daemon.shutdown().await;
}

/// Verifies that a `WakeMethod::WanDirectWol` request makes the server send a 102-byte Magic
/// Packet directly to the supplied DDNS host and port and report `MagicPacketSent`.
///
/// A local UDP listener stands in for a port-forwarded router endpoint. A failure means WAN-direct
/// wake does not reach the target or reports the wrong progress detail.
#[tokio::test]
async fn wan_direct_wol_is_blasted_by_the_server_itself() {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");

    // Local UDP listener standing in for the router's port-forwarded WoL endpoint.
    let wol_listener = UdpSocket::bind("127.0.0.1:0").await.expect("bind wol listener");
    let wol_port = wol_listener.local_addr().expect("addr").port();

    let mut client = TestPeer::connect(daemon.signaling_addr()).await;
    client
        .register("client", DeviceRole::ControllerClient)
        .await;

    client
        .send(&SignalingMessage::WakeHostRequest {
            requester_id: "client".to_string(),
            target_device_id: "host".to_string(),
            methods: vec![WakeMethod::WanDirectWol {
                ddns_host: "127.0.0.1".to_string(),
                port: wol_port,
                target_mac: HOST_MAC,
            }],
        })
        .await;

    let mut buf = vec![0u8; 2048];
    let (len, _src) = tokio::time::timeout(IO_TIMEOUT, wol_listener.recv_from(&mut buf))
        .await
        .expect("magic packet within timeout")
        .expect("recv");
    assert_eq!(len, 102, "Wake-on-LAN Magic Packet must be exactly 102 bytes");
    assert_eq!(&buf[..len], &build_wol_magic_packet(&HOST_MAC)[..]);

    match client.recv().await {
        SignalingMessage::WakeProgressReport { stage, detail, .. } => {
            assert_eq!(stage, WakeStage::MagicPacketSent);
            assert!(detail.contains("WAN-direct"), "detail: {detail}");
        }
        other => panic!("expected WakeProgressReport, got {other:?}"),
    }

    daemon.shutdown().await;
}

/// Verifies that an offline wake buddy and a server-unsupported smart-plug webhook method both
/// produce terminal `WakeStage::Failed` reports for the requester instead of stalling it.
///
/// `serverd` deliberately owns no HTTP client, so `SmartPlugWebhook` fails with a detail naming
/// the entity or topic. The test collects two failure reports and checks that one names the
/// missing buddy and the other names the smart-plug entity. A failure means wake methods that
/// cannot run leave the client waiting or report the wrong cause.
#[tokio::test]
async fn offline_buddy_and_smart_plug_report_failures_without_stalling() {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");

    let mut client = TestPeer::connect(daemon.signaling_addr()).await;
    client
        .register("client", DeviceRole::ControllerClient)
        .await;

    client
        .send(&SignalingMessage::WakeHostRequest {
            requester_id: "client".to_string(),
            target_device_id: "host".to_string(),
            methods: vec![
                WakeMethod::LanWakeBuddy {
                    buddy_device_id: "missing-buddy".to_string(),
                    target_mac: HOST_MAC,
                    broadcast_ip: "192.168.1.255".to_string(),
                    wol_port: 9,
                },
                WakeMethod::SmartPlugWebhook {
                    provider: WebhookProvider::HomeAssistantRest,
                    endpoint_url: "http://ha.local:8123".to_string(),
                    bearer_token: None,
                    entity_or_topic: "switch.pc".to_string(),
                    power_cycle_if_needed: false,
                },
            ],
        })
        .await;

    let mut stages = Vec::new();
    for _ in 0..2 {
        match client.recv().await {
            SignalingMessage::WakeProgressReport { stage, detail, .. } => {
                assert_eq!(stage, WakeStage::Failed);
                assert!(!detail.is_empty());
                stages.push(detail);
            }
            other => panic!("expected failure reports, got {other:?}"),
        }
    }
    assert!(stages[0].contains("missing-buddy"), "{}", stages[0]);
    assert!(stages[1].contains("switch.pc"), "{}", stages[1]);

    daemon.shutdown().await;
}

/// Verifies that after a host disconnects, the registry retains its role and a non-zero last-seen
/// timestamp in the offline record.
///
/// The socket is dropped and the test polls until the server observes EOF. A failure means offline
/// metadata is lost on disconnect, so `PeerOffline` could not report when the host was last seen.
#[tokio::test]
async fn last_seen_metadata_is_retained_for_disconnected_hosts() {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");

    let mut host = TestPeer::connect(daemon.signaling_addr()).await;
    host.register("host", DeviceRole::WindowsHost).await;
    assert!(daemon.registry().is_online("host"));

    drop(host);
    // Wait for the server to observe the EOF.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while daemon.registry().is_online("host") {
        assert!(tokio::time::Instant::now() < deadline, "host must be unregistered");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let record = daemon
        .registry()
        .offline_record("host")
        .expect("offline metadata must be remembered");
    assert_eq!(record.role, DeviceRole::WindowsHost);
    assert!(record.last_seen_unix_secs > 0);

    daemon.shutdown().await;
}
