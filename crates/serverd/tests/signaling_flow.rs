//! Integration tests for host/client signaling against an in-process `ServerDaemon`.
//!
//! Every test starts `ServerDaemon` on loopback ephemeral ports and drives it with minimal TCP
//! `TestPeer` clients (`Register` -> `ConnectRequest` -> `PunchCoordinate`), so no external server
//! or fixed port is needed. The suite covers synchronized `PunchCoordinate` delivery and relay
//! standby ticket policy for different NAT pairs, cluster-key enforcement on signaling frames,
//! rejection of `ConnectRequest` targeting a controller-only operator, rejection of messages
//! before registration, protection of `device_id` records from X25519-key hijacking (online and
//! while offline key pins are retained), half-open connection cleanup via the signaling idle
//! timeout and heartbeat reaper, pending-wake TTL pruning, and encrypted signaling framing
//! round-trips.

use std::net::SocketAddr;
use std::time::Duration;

use prismadesk_net::{read_maybe_encrypted_signaling_frame, write_signaling_frame_auto};
use prismadesk_proto::{DeviceRole, EndpointCandidate, NatType, SignalingMessage, TransportTier};
use prismadesk_serverd::{ServerConfig, ServerDaemon};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};

/// Per-operation timeout for signaling reads and writes so a stalled socket fails the test
/// promptly instead of hanging the suite.
const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Minimal TCP signaling client for these integration tests.
///
/// Owns split read/write halves plus an optional cluster key; when a key is set, `send` and
/// `recv` encrypt and decrypt every frame with the derived key.
struct TestPeer {
    reader: OwnedReadHalf,
    writer: OwnedWriteHalf,
    /// When set, every frame is ChaCha20-Poly1305 encrypted with a key derived from this cluster key.
    key: Option<String>,
}

impl TestPeer {
    /// Connects an unencrypted signaling peer to `addr`.
    ///
    /// # Panics
    ///
    /// Panics if the TCP connection fails or `TCP_NODELAY` cannot be set.
    async fn connect(addr: SocketAddr) -> Self {
        Self::connect_with_key(addr, None).await
    }

    /// Connects to `addr` and stores `key` for encrypting and decrypting every frame when present.
    ///
    /// # Panics
    ///
    /// Panics if the TCP connection fails or `TCP_NODELAY` cannot be set.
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

    /// Sends one signaling frame and waits up to [`IO_TIMEOUT`] for the write to finish.
    ///
    /// # Panics
    ///
    /// Panics if the write times out or fails.
    async fn send(&mut self, msg: &SignalingMessage) {
        tokio::time::timeout(
            IO_TIMEOUT,
            write_signaling_frame_auto(&mut self.writer, msg, self.key.as_deref()),
        )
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
        tokio::time::timeout(
            IO_TIMEOUT,
            read_maybe_encrypted_signaling_frame(&mut self.reader, self.key.as_deref()),
        )
        .await
        .expect("read within timeout")
        .expect("read frame")
    }

    /// Reads one frame within [`IO_TIMEOUT`], returning `Err(())` when the server closes the
    /// connection, the frame is malformed, or the timeout expires.
    ///
    /// Tests use this to assert that a rejected connection produces no reply instead of a message.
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

    /// Sends a `Register` with fixed placeholder key material and NAT metadata and returns the
    /// first reply frame (normally `RegisterAck`).
    ///
    /// `cluster_key` is both embedded in the message and, when present on the peer, used for frame
    /// encryption, matching how keyed cluster clients register.
    ///
    /// # Panics
    ///
    /// Panics if sending or receiving fails within [`IO_TIMEOUT`].
    async fn register(
        &mut self,
        device_id: &str,
        role: DeviceRole,
        pubkey: [u8; 32],
        cluster_key: Option<&str>,
    ) -> SignalingMessage {
        // Placeholder candidate and MAC values only need to be well-formed for registry
        // bookkeeping; signaling tests never dial them.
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

/// Verifies that `ConnectRequest` makes the server push a synchronized `PunchCoordinate` to both
/// the host and the requester, with a matching pre-allocated relay ticket in both copies.
///
/// The requester sets `prefer_relay_standby`, so `serverd` must allocate a relay session,
/// advertise both UDP and TCP fallback endpoints, and return the same ticket token to both peers.
/// A failure means session id/token synchronization, peer identity wiring, relay ticket
/// allocation or advertised fallback endpoints regressed.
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
        .register(
            "client-macbook",
            DeviceRole::ControllerClient,
            client_pubkey,
            None,
        )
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
            (
                c_session,
                c_token,
                c_peer,
                c_pubkey,
                c_nat,
                c_candidates,
                c_ticket,
            ),
            (
                h_session,
                h_token,
                h_peer,
                h_pubkey,
                h_nat,
                h_candidates,
                h_ticket,
            ),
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

/// Verifies that a cone-to-cone request without standby preference receives a `PunchCoordinate`
/// with no relay ticket and creates no relay session.
///
/// A failure means the server either allocates relay standby for easy NAT pairs or fails to notify
/// the host.
#[tokio::test]
async fn relay_ticket_is_omitted_for_cone_to_cone_without_standby_preference() {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");

    let mut host = TestPeer::connect(daemon.signaling_addr()).await;
    let mut client = TestPeer::connect(daemon.signaling_addr()).await;
    host.register("host", DeviceRole::WindowsHost, [1u8; 32], None)
        .await;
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
            assert!(
                relay_ticket.is_none(),
                "cone-to-cone needs no relay standby"
            );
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

/// Verifies that a symmetric-to-symmetric NAT pair forces a relay standby ticket even when the
/// requester sets `prefer_relay_standby` to false.
///
/// The host starts as `FullCone`, so a single symmetric requester still gets no ticket; after a
/// `Heartbeat` updates the host to `Symmetric`, the next request must include a ticket. A failure
/// means the standby policy no longer treats two symmetric NATs as unable to punch directly.
#[tokio::test]
async fn symmetric_pair_forces_relay_standby_even_without_preference() {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");

    let mut host = TestPeer::connect(daemon.signaling_addr()).await;
    let mut client = TestPeer::connect(daemon.signaling_addr()).await;
    host.register("host", DeviceRole::WindowsHost, [1u8; 32], None)
        .await;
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

/// Verifies that a configured cluster key rejects cleartext signaling and admits peers that frame
/// signaling with the derived key and present the key on `Register`.
///
/// The placeholder cluster key is configured only on the test daemon and peers. A failure means
/// keyed deployments either accept cleartext frames, leave a rejected intruder connected, or
/// reject correctly keyed peers.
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
        .register(
            "authorized",
            DeviceRole::ControllerClient,
            [4u8; 32],
            Some("s3cret"),
        )
        .await
    {
        SignalingMessage::RegisterAck { ok, .. } => assert!(ok),
        other => panic!("expected RegisterAck, got {other:?}"),
    }
    assert_eq!(daemon.registry().online_count(), 1);

    daemon.shutdown().await;
}

/// Verifies that `ConnectRequest` targeting a registered `ControllerClient` is rejected by closing
/// the attacker's connection.
///
/// The test asserts the attacker's disconnect and does not read the target operator's socket; a
/// failure means one operator could target another operator, leaking candidates or obtaining a
/// relay ticket against a control machine.
#[tokio::test]
async fn connect_request_targeting_a_controller_client_is_rejected() {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");

    let mut operator = TestPeer::connect(daemon.signaling_addr()).await;
    match operator
        .register(
            "operator-ctl",
            DeviceRole::ControllerClient,
            [11u8; 32],
            None,
        )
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

    // The server rejects before pushing any coordinate to the target and closes the attacker's
    // connection; the assertion observes the disconnect (the target socket is not read here).
    assert!(
        attacker.recv_or_closed().await.is_err(),
        "serverd must reject ConnectRequest targeting a ControllerClient operator"
    );

    daemon.shutdown().await;
}

/// Verifies that messages sent before `Register` are rejected by closing the connection without a
/// reply.
///
/// A `Heartbeat` from an unregistered peer must not receive a `HeartbeatAck` or stay connected. A
/// failure means unregistered peers can drive registry updates.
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

/// Verifies that an online `device_id` cannot be hijacked with a different X25519 key, that the
/// same identity key may reconnect, and that expired pending wakes are pruned.
///
/// The imposter's `RegisterAck` must be rejected with the identity-conflict message while the
/// legitimate host's stored public key stays intact; a reconnect with the original key must
/// succeed. The final section directly exercises `prune_expired_wakes` with a 180-second-old
/// pending wake and a 120-second TTL. A failure means identity takeover, reconnect or wake-record
/// cleanup regressed.
#[tokio::test]
async fn serverd_blocks_device_id_hijacking_by_different_x25519_key_while_allowing_same_key_reconnect()
 {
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

    // 1. An imposter tries to take over "win-rtx5070ti" with a different X25519 public key while
    //    the legitimate host is still online.
    let mut imposter = TestPeer::connect(daemon.signaling_addr()).await;
    match imposter
        .register("win-rtx5070ti", DeviceRole::WindowsHost, imposter_key, None)
        .await
    {
        SignalingMessage::RegisterAck { ok, message, .. } => {
            assert!(!ok, "imposter Register must be rejected");
            assert_eq!(
                message,
                "device_id already registered by another identity key"
            );
        }
        other => panic!("expected rejection RegisterAck, got {other:?}"),
    }

    // Verify the legitimate host's identity key is untouched in PeerRegistry!
    let snap = daemon
        .registry()
        .snapshot("win-rtx5070ti")
        .expect("legit host must still be online");
    assert_eq!(snap.public_key_x25519, legit_key);

    // 2. Re-registering with the same X25519 identity key is allowed and replaces the existing
    //    connection.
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

    // 3. Pending wakes older than the TTL are pruned so memory does not grow unboundedly.
    daemon
        .registry()
        .add_pending_wake(prismadesk_serverd::PendingWake {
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

/// Verifies that encrypted signaling framing round-trips against a keyed daemon and that the
/// server answers with an encrypted `RegisterAck`.
///
/// A raw TCP connection sends `write_encrypted_signaling_frame` and reads with
/// `read_maybe_encrypted_signaling_frame_with_flag`, using a placeholder cluster key. A failure
/// means the server fails to decrypt keyed frames or replies in cleartext to a keyed client.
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
    assert!(
        was_encrypted,
        "serverd must reply with encrypted signaling frame"
    );
    assert!(matches!(
        ack,
        SignalingMessage::RegisterAck { ok: true, .. }
    ));

    daemon.shutdown().await;
}

/// Verifies that a device_id remains pinned to its last registered X25519 public key after the
/// device disconnects, and releases the pin when the same key reconnects.
///
/// A cluster-key holder using a different public key to hijack the disconnected device_id must
/// receive a negative RegisterAck, the persisted offline record must keep the original key, and
/// a reconnect with the original key must succeed and clear the offline record. A failure means
/// powering a host off is enough to steal its device_id.
#[tokio::test]
async fn offline_device_key_pin_rejects_different_key_and_allows_same_key_reconnect() {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");

    let legit_key = [0x21u8; 32];
    let imposter_key = [0x77u8; 32];

    let mut host = TestPeer::connect(daemon.signaling_addr()).await;
    match host
        .register("office-host", DeviceRole::WindowsHost, legit_key, None)
        .await
    {
        SignalingMessage::RegisterAck { ok, .. } => assert!(ok),
        other => panic!("expected RegisterAck, got {other:?}"),
    }
    drop(host);

    // Wait for the server to observe EOF and move the device offline.
    let deadline = tokio::time::Instant::now() + IO_TIMEOUT;
    while daemon.registry().is_online("office-host") {
        assert!(
            tokio::time::Instant::now() < deadline,
            "host must go offline"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let record = daemon
        .registry()
        .offline_record("office-host")
        .expect("offline record retained");
    assert_eq!(record.public_key_x25519, legit_key);

    // A different key claiming the same offline device_id must be rejected.
    let mut imposter = TestPeer::connect(daemon.signaling_addr()).await;
    match imposter
        .register("office-host", DeviceRole::WindowsHost, imposter_key, None)
        .await
    {
        SignalingMessage::RegisterAck { ok, message, .. } => {
            assert!(!ok, "offline device_id takeover must be rejected");
            assert_eq!(
                message,
                "device_id already registered by another identity key"
            );
        }
        other => panic!("expected rejection RegisterAck, got {other:?}"),
    }
    assert!(!daemon.registry().is_online("office-host"));
    assert_eq!(
        daemon
            .registry()
            .offline_record("office-host")
            .expect("original pin retained")
            .public_key_x25519,
        legit_key
    );

    // Same key may reconnect after going offline and clears the offline record.
    let mut reconnect = TestPeer::connect(daemon.signaling_addr()).await;
    match reconnect
        .register("office-host", DeviceRole::WindowsHost, legit_key, None)
        .await
    {
        SignalingMessage::RegisterAck { ok, .. } => assert!(ok, "same key reconnect must succeed"),
        other => panic!("expected RegisterAck, got {other:?}"),
    }
    assert!(daemon.registry().is_online("office-host"));
    assert!(daemon.registry().offline_record("office-host").is_none());

    daemon.shutdown().await;
}

/// Verifies that the configured offline record TTL eventually releases the identity key pin.
///
/// Uses a short TTL so after the window elapses a different public key may register the same
/// device_id; within the window it is rejected. A failure means the offline pin never expires.
#[tokio::test]
async fn offline_key_pin_expires_after_configured_ttl() {
    let mut config = ServerConfig::loopback_ephemeral();
    config.offline_record_ttl = Duration::from_millis(200);
    config.heartbeat_reap_interval = Duration::from_millis(50);
    let daemon = ServerDaemon::start(config).await.expect("start serverd");

    let old_key = [0x31u8; 32];
    let new_key = [0x65u8; 32];

    let mut host = TestPeer::connect(daemon.signaling_addr()).await;
    match host
        .register("ttl-host", DeviceRole::WindowsHost, old_key, None)
        .await
    {
        SignalingMessage::RegisterAck { ok, .. } => assert!(ok),
        other => panic!("expected RegisterAck, got {other:?}"),
    }
    drop(host);
    let deadline = tokio::time::Instant::now() + IO_TIMEOUT;
    while daemon.registry().is_online("ttl-host") {
        assert!(
            tokio::time::Instant::now() < deadline,
            "host must go offline"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Wait past the 200 ms offline TTL, letting the reaper or lazy check expire the record.
    tokio::time::sleep(Duration::from_millis(320)).await;
    let mut newcomer = TestPeer::connect(daemon.signaling_addr()).await;
    match newcomer
        .register("ttl-host", DeviceRole::WindowsHost, new_key, None)
        .await
    {
        SignalingMessage::RegisterAck { ok, .. } => {
            assert!(ok, "expired offline pin must allow a new key");
        }
        other => panic!("expected RegisterAck, got {other:?}"),
    }

    daemon.shutdown().await;
}

/// Verifies that an idle signaling connection (no frames ever sent) is closed by the configured
/// per-frame read timeout, moves a registered device offline, and does not leak the socket.
///
/// A failure means a half-open client can keep a connection task and FD forever.
#[tokio::test]
async fn signaling_idle_timeout_closes_half_open_connections() {
    let mut config = ServerConfig::loopback_ephemeral();
    config.signaling_idle_timeout = Duration::from_millis(200);
    let daemon = ServerDaemon::start(config).await.expect("start serverd");

    let key = [0x41u8; 32];
    let mut host = TestPeer::connect(daemon.signaling_addr()).await;
    match host
        .register("idle-host", DeviceRole::WindowsHost, key, None)
        .await
    {
        SignalingMessage::RegisterAck { ok, .. } => assert!(ok),
        other => panic!("expected RegisterAck, got {other:?}"),
    }

    // After 200 ms of silence the server must close the socket.
    let started = tokio::time::Instant::now();
    assert!(
        host.recv_or_closed().await.is_err(),
        "idle signaling connection must be closed by the read timeout"
    );
    assert!(
        started.elapsed() < IO_TIMEOUT,
        "read timeout must close the connection promptly"
    );

    let deadline = tokio::time::Instant::now() + IO_TIMEOUT;
    while daemon.registry().is_online("idle-host") {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed-out connection must be unregistered"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let record = daemon
        .registry()
        .offline_record("idle-host")
        .expect("timed-out host moved offline with key pin");
    assert_eq!(record.public_key_x25519, key);

    daemon.shutdown().await;
}

/// Verifies that the heartbeat reaper's `prune_stale` closes the timed-out peer's TCP connection
/// instead of only changing registry state, and keeps the offline key pin afterwards.
///
/// Uses a short heartbeat timeout while leaving the idle read timeout long, so only the reaper
/// can close the connection. A failure means `prune_stale` leaks the half-open socket/task.
#[tokio::test]
async fn prune_stale_closes_timed_out_connection_and_pins_key() {
    let mut config = ServerConfig::loopback_ephemeral();
    config.heartbeat_timeout = Duration::from_millis(200);
    config.heartbeat_reap_interval = Duration::from_millis(50);
    let daemon = ServerDaemon::start(config).await.expect("start serverd");

    let key = [0x51u8; 32];
    let mut host = TestPeer::connect(daemon.signaling_addr()).await;
    match host
        .register("silent-host", DeviceRole::WindowsHost, key, None)
        .await
    {
        SignalingMessage::RegisterAck { ok, .. } => assert!(ok),
        other => panic!("expected RegisterAck, got {other:?}"),
    }

    assert!(
        host.recv_or_closed().await.is_err(),
        "heartbeat reaper must close the half-open signaling connection"
    );
    assert!(!daemon.registry().is_online("silent-host"));
    let record = daemon
        .registry()
        .offline_record("silent-host")
        .expect("demoted host moved offline");
    assert_eq!(record.public_key_x25519, key);

    // The offline pin still rejects a different key after reaper demotion.
    let mut imposter = TestPeer::connect(daemon.signaling_addr()).await;
    match imposter
        .register("silent-host", DeviceRole::WindowsHost, [0x99u8; 32], None)
        .await
    {
        SignalingMessage::RegisterAck { ok, .. } => assert!(!ok),
        other => panic!("expected rejection RegisterAck, got {other:?}"),
    }

    daemon.shutdown().await;
}
