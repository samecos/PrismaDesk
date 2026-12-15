//! Integration test #2 — Host + Client signaling: `Register` -> `ConnectRequest` ->
//! both peers receive a synchronized `PunchCoordinate` with a pre-allocated relay ticket.

use std::net::SocketAddr;
use std::time::Duration;

use prismadesk_net::{
    read_maybe_encrypted_signaling_frame, write_signaling_frame, write_signaling_frame_auto,
};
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
    /// When set, every frame is ChaCha20-Poly1305 encrypted with a key derived from this cluster key.
    key: Option<String>,
}

impl TestPeer {
    async fn connect(addr: SocketAddr) -> Self {
        Self::connect_with_key(addr, None).await
    }

    async fn connect_with_key(addr: SocketAddr, key: Option<&str>) -> Self {
        let stream = TcpStream::connect(addr).await.expect("connect signaling");
        stream.set_nodelay(true).expect("nodelay");
        let (reader, writer) = stream.into_split();
        Self {
            reader,
            writer,
            key: key.map(|k| k.to_string()),
        }
    }

    async fn send(&mut self, msg: &SignalingMessage) {
        tokio::time::timeout(
            IO_TIMEOUT,
            write_signaling_frame_auto(&mut self.writer, msg, self.key.as_deref()),
        )
        .await
        .expect("write within timeout")
        .expect("write frame");
    }

    async fn recv(&mut self) -> SignalingMessage {
        tokio::time::timeout(
            IO_TIMEOUT,
            read_maybe_encrypted_signaling_frame(&mut self.reader, self.key.as_deref()),
        )
        .await
        .expect("read within timeout")
        .expect("read frame")
    }

    /// Reads one frame or returns `Err` when the server closed the connection.
    async fn recv_or_closed(&mut self) -> Result<SignalingMessage, ()> {
        match tokio::time::timeout(
            IO_TIMEOUT,
            read_maybe_encrypted_signaling_frame(&mut self.reader, self.key.as_deref()),
        )
        .await
        {
            Ok(Ok(msg)) => Ok(msg),
            _ => Err(()),
        }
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

    // A keyed cluster must reject cleartext signaling outright (the server closes the socket).
    let mut intruder = TestPeer::connect(daemon.signaling_addr()).await;
    intruder
        .send(&SignalingMessage::Register {
            device_id: "intruder".to_string(),
            device_name: "intruder-name".to_string(),
            role: DeviceRole::ControllerClient,
            cluster_key: None,
            public_key_x25519: [3u8; 32],
            nat_type: NatType::FullCone,
            candidates: vec![],
            host_mac_addrs: vec![],
        })
        .await;
    assert!(
        intruder.recv_or_closed().await.is_err(),
        "a keyed cluster must reject cleartext signaling frames"
    );
    assert_eq!(daemon.registry().online_count(), 0);

    let mut authorized = TestPeer::connect_with_key(daemon.signaling_addr(), Some("s3cret")).await;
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
async fn connect_request_targeting_a_controller_client_is_rejected() {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");

    let mut operator = TestPeer::connect(daemon.signaling_addr()).await;
    match operator
        .register("operator-ctl", DeviceRole::ControllerClient, [11u8; 32], None)
        .await
    {
        SignalingMessage::RegisterAck { ok, .. } => assert!(ok),
        other => panic!("expected RegisterAck, got {other:?}"),
    }

    let mut attacker = TestPeer::connect(daemon.signaling_addr()).await;
    match attacker
        .register("attacker", DeviceRole::ControllerClient, [12u8; 32], None)
        .await
    {
        SignalingMessage::RegisterAck { ok, .. } => assert!(ok),
        other => panic!("expected RegisterAck, got {other:?}"),
    }

    attacker
        .send(&SignalingMessage::ConnectRequest {
            requester_id: "attacker".to_string(),
            target_device_id: "operator-ctl".to_string(),
            requester_pubkey: [12u8; 32],
            requester_nat: NatType::PortRestrictedCone,
            requester_candidates: vec![],
            prefer_relay_standby: true,
        })
        .await;

    // The operator must never receive a PunchCoordinate and the attacker must be disconnected.
    assert!(
        attacker.recv_or_closed().await.is_err(),
        "serverd must reject ConnectRequest targeting a ControllerClient operator"
    );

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
    assert!(
        peer.recv_or_closed().await.is_err(),
        "unregistered peers must be disconnected"
    );

    daemon.shutdown().await;
}

#[tokio::test]
async fn serverd_blocks_device_id_hijacking_by_different_x25519_key_while_allowing_same_key_reconnect() {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");

    let legit_key = [0x11u8; 32];
    let imposter_key = [0x99u8; 32];

    let mut legit_host = TestPeer::connect(daemon.signaling_addr()).await;
    match legit_host
        .register("win-rtx5070ti", DeviceRole::WindowsHost, legit_key, None)
        .await
    {
        SignalingMessage::RegisterAck { ok, .. } => assert!(ok),
        other => panic!("expected RegisterAck, got {other:?}"),
    }

    // 1. Imposter tries to hijack "win-rtx5070ti" with a different X25519 public key while legit_host is online!
    let mut imposter = TestPeer::connect(daemon.signaling_addr()).await;
    match imposter
        .register("win-rtx5070ti", DeviceRole::WindowsHost, imposter_key, None)
        .await
    {
        SignalingMessage::RegisterAck { ok, message, .. } => {
            assert!(!ok, "imposter Register must be rejected");
            assert_eq!(message, "device_id already registered by another identity key");
        }
        other => panic!("expected rejection RegisterAck, got {other:?}"),
    }

    // Verify the legitimate host's identity key is untouched in PeerRegistry!
    let snap = daemon
        .registry()
        .snapshot("win-rtx5070ti")
        .expect("legit host must still be online");
    assert_eq!(snap.public_key_x25519, legit_key);

    // 2. Legitimate host reconnects with the SAME X25519 public key -> allowed to replace stale socket!
    let mut legit_reconnect = TestPeer::connect(daemon.signaling_addr()).await;
    match legit_reconnect
        .register("win-rtx5070ti", DeviceRole::WindowsHost, legit_key, None)
        .await
    {
        SignalingMessage::RegisterAck { ok, .. } => {
            assert!(ok, "same X25519 identity key must be allowed to reconnect");
        }
        other => panic!("expected RegisterAck, got {other:?}"),
    }

    // 3. Pending wakes expire cleanly via TTL cleanup so memory never grows unboundedly
    daemon.registry().add_pending_wake(prismadesk_serverd::PendingWake {
        request_id: 777,
        requester_id: "client".into(),
        target_device_id: "offline-pc".into(),
        created_at: std::time::Instant::now() - Duration::from_secs(180),
    });
    assert_eq!(daemon.registry().pending_wake_count(), 1);
    let pruned = daemon
        .registry()
        .prune_expired_wakes(Duration::from_secs(120));
    assert_eq!(pruned, 1);
    assert_eq!(daemon.registry().pending_wake_count(), 0);

    daemon.shutdown().await;
}

#[tokio::test]
async fn encrypted_signaling_framing_roundtrips_with_serverd() {
    let mut config = ServerConfig::loopback_ephemeral();
    config.cluster_key = Some("encrypted-sig-psk".into());
    let daemon = ServerDaemon::start(config).await.expect("start serverd");

    let stream = TcpStream::connect(daemon.signaling_addr()).await.unwrap();
    let (mut reader, mut writer) = stream.into_split();

    prismadesk_net::write_encrypted_signaling_frame(
        &mut writer,
        &SignalingMessage::Register {
            device_id: "enc-host".into(),
            device_name: "Encrypted Host".into(),
            role: DeviceRole::WindowsHost,
            cluster_key: Some("encrypted-sig-psk".into()),
            public_key_x25519: [0x42; 32],
            nat_type: NatType::FullCone,
            candidates: vec![],
            host_mac_addrs: vec![],
        },
        "encrypted-sig-psk",
    )
    .await
    .unwrap();

    let (ack, was_encrypted) = prismadesk_net::read_maybe_encrypted_signaling_frame_with_flag(
        &mut reader,
        Some("encrypted-sig-psk"),
    )
    .await
    .unwrap();
    assert!(was_encrypted, "serverd must reply with encrypted signaling frame");
    assert!(matches!(ack, SignalingMessage::RegisterAck { ok: true, .. }));

    daemon.shutdown().await;
}
