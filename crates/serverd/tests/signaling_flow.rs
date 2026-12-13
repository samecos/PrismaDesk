//! Integration test #2 — Host + Client signaling: `Register` -> `ConnectRequest` ->
//! both peers receive a synchronized `PunchCoordinate` with a pre-allocated relay ticket.

use std::net::SocketAddr;
use std::time::Duration;

use prismadesk_net::{read_signaling_frame, write_signaling_frame};
use prismadesk_proto::{
    DeviceRole, EndpointCandidate, NatType, SignalingMessage, TransportTier,
};
use prismadesk_serverd::{ServerConfig, ServerDaemon};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;

const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Minimal signaling client used by the integration tests.
struct TestPeer {
    reader: OwnedReadHalf,
    writer: OwnedWriteHalf,
}

impl TestPeer {
    async fn connect(addr: SocketAddr) -> Self {
        let stream = TcpStream::connect(addr).await.expect("connect signaling");
        stream.set_nodelay(true).expect("nodelay");
        let (reader, writer) = stream.into_split();
        Self { reader, writer }
    }

    async fn send(&mut self, msg: &SignalingMessage) {
        tokio::time::timeout(IO_TIMEOUT, write_signaling_frame(&mut self.writer, msg))
            .await
            .expect("write within timeout")
            .expect("write frame");
    }

    async fn recv(&mut self) -> SignalingMessage {
        tokio::time::timeout(IO_TIMEOUT, read_signaling_frame(&mut self.reader))
            .await
            .expect("read within timeout")
            .expect("read frame")
    }

    async fn register(
        &mut self,
        device_id: &str,
        role: DeviceRole,
        pubkey: [u8; 32],
        cluster_key: Option<&str>,
    ) -> SignalingMessage {
        self.send(&SignalingMessage::Register {
            device_id: device_id.to_string(),
            device_name: format!("{device_id}-name"),
            role,
            cluster_key: cluster_key.map(|k| k.to_string()),
            public_key_x25519: pubkey,
            nat_type: NatType::FullCone,
            candidates: vec![EndpointCandidate {
                tier: TransportTier::Ipv4HolePunch,
                addr: "203.0.113.7:41234".parse().expect("addr"),
                priority: 750,
            }],
            host_mac_addrs: vec![[0xAA, 0xBB, 0xCC, 0x11, 0x22, 0x33]],
        })
        .await;
        self.recv().await
    }
}

#[tokio::test]
async fn connect_request_pushes_synchronized_punch_coordinate_to_both_peers() {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");

    let host_pubkey = [7u8; 32];
    let client_pubkey = [9u8; 32];

    let mut host = TestPeer::connect(daemon.signaling_addr()).await;
    let mut client = TestPeer::connect(daemon.signaling_addr()).await;

    match host
        .register("host-rtx5070ti", DeviceRole::WindowsHost, host_pubkey, None)
        .await
    {
        SignalingMessage::RegisterAck { ok, message, .. } => {
            assert!(ok, "host registration must succeed: {message}");
        }
        other => panic!("expected RegisterAck, got {other:?}"),
    }
    match client
        .register("client-macbook", DeviceRole::ControllerClient, client_pubkey, None)
        .await
    {
        SignalingMessage::RegisterAck { ok, .. } => assert!(ok),
        other => panic!("expected RegisterAck, got {other:?}"),
    }

    assert_eq!(daemon.registry().online_count(), 2);

    client
        .send(&SignalingMessage::ConnectRequest {
            requester_id: "client-macbook".to_string(),
            target_device_id: "host-rtx5070ti".to_string(),
            requester_pubkey: client_pubkey,
            requester_nat: NatType::PortRestrictedCone,
            requester_candidates: vec![EndpointCandidate {
                tier: TransportTier::Ipv4HolePunch,
                addr: "198.51.100.9:52000".parse().expect("addr"),
                priority: 750,
            }],
            prefer_relay_standby: true,
        })
        .await;

    // Both peers must receive a PunchCoordinate for the *same* session.
    let to_client = client.recv().await;
    let to_host = host.recv().await;

    let (client_msg, host_msg) = match (to_client, to_host) {
        (
            SignalingMessage::PunchCoordinate {
                session_id: c_session,
                punch_token: c_token,
                peer_device_id: c_peer,
                peer_pubkey: c_pubkey,
                peer_nat: c_nat,
                peer_candidates: c_candidates,
                relay_ticket: c_ticket,
            },
            SignalingMessage::PunchCoordinate {
                session_id: h_session,
                punch_token: h_token,
                peer_device_id: h_peer,
                peer_pubkey: h_pubkey,
                peer_nat: h_nat,
                peer_candidates: h_candidates,
                relay_ticket: h_ticket,
            },
        ) => (
            (c_session, c_token, c_peer, c_pubkey, c_nat, c_candidates, c_ticket),
            (h_session, h_token, h_peer, h_pubkey, h_nat, h_candidates, h_ticket),
        ),
        other => panic!("both peers must receive PunchCoordinate, got {other:?}"),
    };

    // Synchronized: identical session id + punch token on both sides.
    assert_eq!(client_msg.0, host_msg.0, "session_id must match");
    assert_eq!(client_msg.1, host_msg.1, "punch_token must match");
    assert_ne!(client_msg.0, 0);

    // Cross-wired peer identity.
    assert_eq!(client_msg.2, "host-rtx5070ti");
    assert_eq!(client_msg.3, host_pubkey);
    assert_eq!(client_msg.4, NatType::FullCone);
    assert_eq!(client_msg.5.len(), 1);

    assert_eq!(host_msg.2, "client-macbook");
    assert_eq!(host_msg.3, client_pubkey);
    assert_eq!(host_msg.4, NatType::PortRestrictedCone);
    assert_eq!(
        host_msg.5[0].addr,
        "198.51.100.9:52000".parse::<SocketAddr>().expect("addr")
    );

    // Both sides must get the same pre-allocated relay ticket.
    let client_ticket = client_msg.6.expect("client relay ticket");
    let host_ticket = host_msg.6.expect("host relay ticket");
    assert_eq!(client_ticket.session_id, client_msg.0);
    assert_eq!(host_ticket.session_id, client_msg.0);
    assert_eq!(client_ticket.auth_token, host_ticket.auth_token);
    assert_eq!(client_ticket.relay_udp_addr, daemon.relay_public_udp_addr());
    assert_eq!(
        client_ticket.relay_tls_addr,
        daemon.relay_public_tcp_addr(),
        "TCP-443 fallback endpoint must be advertised"
    );
    assert!(client_ticket.expires_in_secs > 0);

    // The allocation really exists on the relay.
    assert_eq!(daemon.relay().session_count(), 1);
    let session = daemon
        .relay()
        .session(client_msg.0)
        .expect("relay session allocated");
    assert!(session.matches_token(&client_ticket.auth_token));

    daemon.shutdown().await;
}

#[tokio::test]
async fn relay_ticket_is_omitted_for_cone_to_cone_without_standby_preference() {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");

    let mut host = TestPeer::connect(daemon.signaling_addr()).await;
    let mut client = TestPeer::connect(daemon.signaling_addr()).await;
    host.register("host", DeviceRole::WindowsHost, [1u8; 32], None).await;
    client
        .register("client", DeviceRole::ControllerClient, [2u8; 32], None)
        .await;

    client
        .send(&SignalingMessage::ConnectRequest {
            requester_id: "client".to_string(),
            target_device_id: "host".to_string(),
            requester_pubkey: [2u8; 32],
            requester_nat: NatType::FullCone,
            requester_candidates: vec![],
            prefer_relay_standby: false,
        })
        .await;

    match client.recv().await {
        SignalingMessage::PunchCoordinate { relay_ticket, .. } => {
            assert!(relay_ticket.is_none(), "cone-to-cone needs no relay standby");
        }
        other => panic!("expected PunchCoordinate, got {other:?}"),
    }
    assert!(matches!(
        host.recv().await,
        SignalingMessage::PunchCoordinate { .. }
    ));
    assert_eq!(daemon.relay().session_count(), 0);

    daemon.shutdown().await;
}

#[tokio::test]
async fn symmetric_pair_forces_relay_standby_even_without_preference() {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");

    let mut host = TestPeer::connect(daemon.signaling_addr()).await;
    let mut client = TestPeer::connect(daemon.signaling_addr()).await;
    host.register("host", DeviceRole::WindowsHost, [1u8; 32], None).await;
    client
        .register("client", DeviceRole::ControllerClient, [2u8; 32], None)
        .await;

    client
        .send(&SignalingMessage::ConnectRequest {
            requester_id: "client".to_string(),
            target_device_id: "host".to_string(),
            requester_pubkey: [2u8; 32],
            requester_nat: NatType::Symmetric { port_stride: 2 },
            requester_candidates: vec![],
            prefer_relay_standby: false,
        })
        .await;

    // The host registered as FullCone, so a single symmetric side is not enough — first verify
    // that no ticket is issued, then flip the host to symmetric via a heartbeat.
    match client.recv().await {
        SignalingMessage::PunchCoordinate { relay_ticket, .. } => {
            assert!(relay_ticket.is_none());
        }
        other => panic!("expected PunchCoordinate, got {other:?}"),
    }
    let _ = host.recv().await;

    host.send(&SignalingMessage::Heartbeat {
        device_id: "host".to_string(),
        candidates: vec![],
        nat_type: NatType::Symmetric { port_stride: 4 },
    })
    .await;
    match host.recv().await {
        SignalingMessage::HeartbeatAck { server_time_ms } => assert!(server_time_ms > 0),
        other => panic!("expected HeartbeatAck, got {other:?}"),
    }

    client
        .send(&SignalingMessage::ConnectRequest {
            requester_id: "client".to_string(),
            target_device_id: "host".to_string(),
            requester_pubkey: [2u8; 32],
            requester_nat: NatType::Symmetric { port_stride: 2 },
            requester_candidates: vec![],
            prefer_relay_standby: false,
        })
        .await;

    match client.recv().await {
        SignalingMessage::PunchCoordinate { relay_ticket, .. } => {
            assert!(
                relay_ticket.is_some(),
                "symmetric <-> symmetric must force a relay hot-standby ticket"
            );
        }
        other => panic!("expected PunchCoordinate, got {other:?}"),
    }

    daemon.shutdown().await;
}

#[tokio::test]
async fn cluster_key_is_enforced_on_register() {
    let mut config = ServerConfig::loopback_ephemeral();
    config.cluster_key = Some("s3cret".to_string());
    let daemon = ServerDaemon::start(config).await.expect("start serverd");

    let mut intruder = TestPeer::connect(daemon.signaling_addr()).await;
    match intruder
        .register("intruder", DeviceRole::ControllerClient, [3u8; 32], None)
        .await
    {
        SignalingMessage::RegisterAck { ok, message, .. } => {
            assert!(!ok, "registration without key must be rejected");
            assert!(message.contains("cluster access key"));
        }
        other => panic!("expected RegisterAck, got {other:?}"),
    }
    assert_eq!(daemon.registry().online_count(), 0);

    let mut authorized = TestPeer::connect(daemon.signaling_addr()).await;
    match authorized
        .register("authorized", DeviceRole::ControllerClient, [4u8; 32], Some("s3cret"))
        .await
    {
        SignalingMessage::RegisterAck { ok, .. } => assert!(ok),
        other => panic!("expected RegisterAck, got {other:?}"),
    }
    assert_eq!(daemon.registry().online_count(), 1);

    daemon.shutdown().await;
}

#[tokio::test]
async fn messages_before_register_are_rejected() {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");

    let mut peer = TestPeer::connect(daemon.signaling_addr()).await;
    peer.send(&SignalingMessage::Heartbeat {
        device_id: "ghost".to_string(),
        candidates: vec![],
        nat_type: NatType::OpenInternet,
    })
    .await;

    // The server closes the connection without answering.
    let closed = tokio::time::timeout(IO_TIMEOUT, read_signaling_frame(&mut peer.reader))
        .await
        .expect("no hang");
    assert!(closed.is_err(), "unregistered peers must be disconnected");

    daemon.shutdown().await;
}
