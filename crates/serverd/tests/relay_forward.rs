//! Integration tests for relay session binding and forwarding through an in-process `ServerDaemon`.
//!
//! `ServerConfig::loopback_ephemeral()` enables the UDP relay and the TCP fallback listener on
//! ephemeral loopback ports, so every test uses real local sockets without external network access.
//! The suite covers UDP session binding and `BindAck` peer-bound state, byte-for-byte forwarding
//! and per-session counters, rejection of invalid tokens, unknown sessions and unbound source
//! addresses, end-to-end encrypted `HybridSessionTransport` traffic whose relay path wins with no
//! direct candidates, TCP/UDP bridging over the length-prefixed fallback port, and the HTTP decoy
//! returned to non-PrismaDesk probers.

use std::sync::Arc;
use std::time::Duration;

use prismadesk_net::{DeviceIdentity, HybridSessionTransport, SessionCipher};
use prismadesk_proto::{
    ChannelKind, ControlMessage, NatType, RelayControlPacket, WireHeader, decode_bincode,
};
use prismadesk_serverd::relay::encode_bind_session;
use prismadesk_serverd::{ServerConfig, ServerDaemon};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};

/// Per-operation timeout for relay sockets so a missing reply fails the test promptly instead of
/// hanging the suite.
const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Builds an opaque, already-encrypted `VideoShard` datagram flagged as encrypted and relayed, with
/// an arbitrary payload that the relay must forward verbatim without decryption.
fn fake_session_datagram(session_id: u64, seq: u64, payload: &[u8]) -> Vec<u8> {
    let header = WireHeader::new(
        ChannelKind::VideoShard,
        WireHeader::FLAG_ENCRYPTED | WireHeader::FLAG_RELAYED,
        session_id,
        seq,
        1234,
    );
    let mut out = header.to_bytes().to_vec();
    out.extend_from_slice(payload);
    out
}

/// Receives one relay control datagram, checks its `WireHeader` identifies a `RelayEnvelope` for
/// `session_id`, and decodes the `RelayControlPacket` payload.
///
/// # Panics
///
/// Panics if no datagram arrives within [`IO_TIMEOUT`], the header is invalid or mismatched, or
/// the payload cannot be decoded.
async fn expect_bind_ack(socket: &UdpSocket, session_id: u64) -> RelayControlPacket {
    let mut buf = vec![0u8; 1500];
    let (len, _src) = tokio::time::timeout(IO_TIMEOUT, socket.recv_from(&mut buf))
        .await
        .expect("BindAck within timeout")
        .expect("recv BindAck");
    let header = WireHeader::decode(&buf[..len]).expect("wire header");
    assert_eq!(header.channel, ChannelKind::RelayEnvelope);
    assert_eq!(header.session_id, session_id);
    decode_bincode(&buf[WireHeader::LEN..len]).expect("decode BindAck")
}

/// Verifies that the UDP relay binds two peers to a pre-allocated session, reports `peer_bound`
/// correctly on each `BindAck`, and forwards encrypted datagrams byte-for-byte in both directions
/// while counting packets and bytes.
///
/// The first binder must see `peer_bound == false` and the second `true`. A failure means session
/// slot binding, bidirectional forwarding or relay accounting regressed.
#[tokio::test]
async fn udp_relay_binds_two_peers_and_acks_peer_bound_state() {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");
    let session_id = 0x1122_3344_5566_7788;
    let ticket = daemon.relay().allocate(session_id);
    assert_eq!(ticket.relay_udp_addr, daemon.relay_udp_addr());

    let peer_a = UdpSocket::bind("127.0.0.1:0").await.expect("bind a");
    let peer_b = UdpSocket::bind("127.0.0.1:0").await.expect("bind b");

    // First binder: no peer yet.
    peer_a
        .send_to(
            &encode_bind_session(session_id, "peer-a", ticket.auth_token),
            ticket.relay_udp_addr,
        )
        .await
        .expect("send bind a");
    match expect_bind_ack(&peer_a, session_id).await {
        RelayControlPacket::BindAck {
            session_id: ack_session,
            peer_bound,
        } => {
            assert_eq!(ack_session, session_id);
            assert!(!peer_bound, "first peer has no counterpart yet");
        }
        other => panic!("expected BindAck, got {other:?}"),
    }

    // Second binder: the session becomes live.
    peer_b
        .send_to(
            &encode_bind_session(session_id, "peer-b", ticket.auth_token),
            ticket.relay_udp_addr,
        )
        .await
        .expect("send bind b");
    match expect_bind_ack(&peer_b, session_id).await {
        RelayControlPacket::BindAck { peer_bound, .. } => {
            assert!(
                peer_bound,
                "second peer must be told its counterpart is bound"
            );
        }
        other => panic!("expected BindAck, got {other:?}"),
    }

    let session = daemon.relay().session(session_id).expect("session");
    assert!(session.is_fully_bound());

    // Zero-decryption forwarding in both directions.
    let to_b = fake_session_datagram(session_id, 1, b"video-shard-a->b");
    peer_a
        .send_to(&to_b, ticket.relay_udp_addr)
        .await
        .expect("send a->b");

    let mut buf = vec![0u8; 1500];
    let (len, _src) = tokio::time::timeout(IO_TIMEOUT, peer_b.recv_from(&mut buf))
        .await
        .expect("forward a->b")
        .expect("recv");
    assert_eq!(&buf[..len], &to_b[..], "relay must forward byte-for-byte");

    let to_a = fake_session_datagram(session_id, 2, b"input-batch-b->a");
    peer_b
        .send_to(&to_a, ticket.relay_udp_addr)
        .await
        .expect("send b->a");
    let (len, _src) = tokio::time::timeout(IO_TIMEOUT, peer_a.recv_from(&mut buf))
        .await
        .expect("forward b->a")
        .expect("recv");
    assert_eq!(&buf[..len], &to_a[..]);

    assert_eq!(session.packets(), 2);
    assert_eq!(session.bytes(), (to_a.len() + to_b.len()) as u64);

    daemon.shutdown().await;
}

/// Verifies that the UDP relay silently drops binds with an invalid token or unknown session id and
/// never forwards datagrams from an unbound source address.
///
/// Each negative case waits briefly for a reply or forwarded packet and expects silence. A failure
/// means an unauthenticated peer could bind to or inject traffic into a relay session.
#[tokio::test]
async fn udp_relay_rejects_invalid_token_and_unknown_session() {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");
    let session_id = 42;
    let ticket = daemon.relay().allocate(session_id);

    let attacker = UdpSocket::bind("127.0.0.1:0").await.expect("bind");
    attacker
        .send_to(
            &encode_bind_session(session_id, "attacker", [0xFFu8; 16]),
            ticket.relay_udp_addr,
        )
        .await
        .expect("send");

    let mut buf = vec![0u8; 1500];
    let silent =
        tokio::time::timeout(Duration::from_millis(400), attacker.recv_from(&mut buf)).await;
    assert!(silent.is_err(), "invalid token must never be acknowledged");

    // Unknown session id is dropped as well.
    attacker
        .send_to(
            &encode_bind_session(0xDEAD_BEEF, "attacker", ticket.auth_token),
            ticket.relay_udp_addr,
        )
        .await
        .expect("send");
    let silent =
        tokio::time::timeout(Duration::from_millis(400), attacker.recv_from(&mut buf)).await;
    assert!(
        silent.is_err(),
        "unknown session must never be acknowledged"
    );

    // Packets from an unbound source are never forwarded.
    let bystander = UdpSocket::bind("127.0.0.1:0").await.expect("bind");
    let legit = UdpSocket::bind("127.0.0.1:0").await.expect("bind");
    legit
        .send_to(
            &encode_bind_session(session_id, "legit", ticket.auth_token),
            ticket.relay_udp_addr,
        )
        .await
        .expect("send");
    let _ = expect_bind_ack(&legit, session_id).await;

    bystander
        .send_to(
            &fake_session_datagram(session_id, 9, b"spoofed"),
            ticket.relay_udp_addr,
        )
        .await
        .expect("send spoof");
    let silent = tokio::time::timeout(Duration::from_millis(400), legit.recv_from(&mut buf)).await;
    assert!(silent.is_err(), "unbound sources must never be forwarded");

    daemon.shutdown().await;
}

/// Verifies that two `HybridSessionTransport` peers using ECDH-derived `SessionCipher`s exchange
/// control messages through a pre-allocated UDP relay when no direct path exists.
///
/// Both sides race with `NatType::UdpBlocked`, an empty candidate list and the relay ticket, so the
/// relay path must win and both peers must bind before traffic flows. A failure means the relay
/// path is not selected, end-to-end encryption/decryption fails, or control messages are lost.
#[tokio::test]
async fn encrypted_session_traffic_flows_through_udp_relay() {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");

    let session_id = 0xABCD_1234_5678_9ABC;
    let punch_token = 4242;
    let ticket = daemon.relay().allocate(session_id);

    let client_identity = DeviceIdentity::generate();
    let host_identity = DeviceIdentity::generate();

    let client_cipher = Arc::new(
        SessionCipher::from_ecdh(
            &client_identity,
            &host_identity.public_bytes(),
            session_id,
            true,
        )
        .expect("client cipher"),
    );
    let host_cipher = Arc::new(
        SessionCipher::from_ecdh(
            &host_identity,
            &client_identity.public_bytes(),
            session_id,
            false,
        )
        .expect("host cipher"),
    );

    let client = Arc::new(HybridSessionTransport::new(
        Arc::new(HybridSessionTransport::bind_any_ipv4(0).expect("client socket")),
        session_id,
        "client-macbook",
        client_cipher,
        punch_token,
    ));
    let host = Arc::new(HybridSessionTransport::new(
        Arc::new(HybridSessionTransport::bind_any_ipv4(0).expect("host socket")),
        session_id,
        "host-rtx5070ti",
        host_cipher,
        punch_token,
    ));

    // Both sides bind the pre-allocated relay ticket as their Tier-4 hot standby. No direct
    // candidates are advertised, so the relay path must win the Happy Eyeballs race.
    let (client_path, host_path) = tokio::join!(
        client.start_punch_and_relay_race(
            NatType::UdpBlocked,
            &[],
            Some(&ticket),
            1,
            Duration::from_millis(20),
        ),
        host.start_punch_and_relay_race(
            NatType::UdpBlocked,
            &[],
            Some(&ticket),
            1,
            Duration::from_millis(20),
        ),
    );
    let client_path = client_path.expect("client race").expect("client path");
    let host_path = host_path.expect("host race").expect("host path");
    assert!(client_path.is_relayed);
    assert!(host_path.is_relayed);
    assert_eq!(client_path.remote_addr, ticket.relay_udp_addr);

    // Wait until the relay observed both bindings before streaming.
    let session = daemon.relay().session(session_id).expect("session");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !session.is_fully_bound() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "both peers must bind the relay session"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Client -> Host through the relay, decrypted end-to-end by the host (the relay never holds
    // the session key).
    client
        .send_control(&ControlMessage::Ping { client_send_us: 42 })
        .await
        .expect("send control");

    let event = tokio::time::timeout(IO_TIMEOUT, host.recv_event())
        .await
        .expect("relayed control within timeout")
        .expect("recv event");
    match event {
        prismadesk_net::InboundMediaEvent::Control(ControlMessage::Ping { client_send_us }) => {
            assert_eq!(client_send_us, 42);
        }
        other => panic!("unexpected inbound event: {other:?}"),
    }

    // Host -> Client control message (`AuthResult`) through the relay.
    host.send_control(&ControlMessage::AuthResult {
        accepted: true,
        reason: "ok".to_string(),
        host_gpu_name: "RTX 5070 Ti".to_string(),
        topology: None,
    })
    .await
    .expect("send control");

    let event = tokio::time::timeout(IO_TIMEOUT, client.recv_event())
        .await
        .expect("relayed control within timeout")
        .expect("recv event");
    match event {
        prismadesk_net::InboundMediaEvent::Control(ControlMessage::AuthResult {
            accepted,
            host_gpu_name,
            ..
        }) => {
            assert!(accepted);
            assert_eq!(host_gpu_name, "RTX 5070 Ti");
        }
        other => panic!("unexpected inbound event: {other:?}"),
    }

    assert!(session.packets() >= 2);
    assert!(session.bytes() > 0);

    daemon.shutdown().await;
}

/// Verifies that a TCP fallback peer and a UDP peer can bind the same relay session, exchange
/// datagrams byte-for-byte in both directions using the fallback's `u16` length-prefixed framing,
/// and that an HTTP prober receives only the HTTP 400 decoy.
///
/// A failure means mixed UDP/TCP sessions cannot communicate or the disguised fallback leaks
/// protocol behavior to active scanners.
#[tokio::test]
async fn tcp_fallback_relay_bridges_with_udp_peer() {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");
    let relay_tcp = daemon.relay_tcp_addr().expect("TCP fallback enabled");
    let session_id = 0x0F0F_1E1E_2D2D_3C3C;
    let ticket = daemon.relay().allocate(session_id);

    // UDP peer binds first.
    let udp_peer = UdpSocket::bind("127.0.0.1:0").await.expect("bind udp");
    udp_peer
        .send_to(
            &encode_bind_session(session_id, "udp-host", ticket.auth_token),
            ticket.relay_udp_addr,
        )
        .await
        .expect("send bind");
    match expect_bind_ack(&udp_peer, session_id).await {
        RelayControlPacket::BindAck { peer_bound, .. } => assert!(!peer_bound),
        other => panic!("expected BindAck, got {other:?}"),
    }

    // TCP peer binds through the disguised fallback port.
    let mut tcp_peer = TcpStream::connect(relay_tcp).await.expect("connect tcp");
    tcp_peer.set_nodelay(true).expect("nodelay");
    // The TCP fallback carries the same relay control packets and encrypted datagrams as UDP, each
    // prefixed with a big-endian `u16` length.
    let bind = encode_bind_session(session_id, "tcp-client", ticket.auth_token);
    tcp_peer
        .write_all(&(bind.len() as u16).to_be_bytes())
        .await
        .expect("write len");
    tcp_peer.write_all(&bind).await.expect("write bind");

    let len = tokio::time::timeout(IO_TIMEOUT, tcp_peer.read_u16())
        .await
        .expect("ack len")
        .expect("read len") as usize;
    let mut ack = vec![0u8; len];
    tcp_peer.read_exact(&mut ack).await.expect("read ack");
    let header = WireHeader::decode(&ack).expect("header");
    assert_eq!(header.channel, ChannelKind::RelayEnvelope);
    match decode_bincode::<RelayControlPacket>(&ack[WireHeader::LEN..]).expect("decode") {
        RelayControlPacket::BindAck {
            session_id: ack_session,
            peer_bound,
        } => {
            assert_eq!(ack_session, session_id);
            assert!(peer_bound, "TCP peer must see the UDP peer as bound");
        }
        other => panic!("expected BindAck, got {other:?}"),
    }

    // UDP -> TCP bridging.
    let from_udp = fake_session_datagram(session_id, 11, b"video-from-udp-host");
    udp_peer
        .send_to(&from_udp, ticket.relay_udp_addr)
        .await
        .expect("send udp");
    let len = tokio::time::timeout(IO_TIMEOUT, tcp_peer.read_u16())
        .await
        .expect("bridged len")
        .expect("read len") as usize;
    let mut bridged = vec![0u8; len];
    tcp_peer.read_exact(&mut bridged).await.expect("read body");
    assert_eq!(bridged, from_udp, "TCP bridge must be byte-exact");

    // TCP -> UDP bridging.
    let from_tcp = fake_session_datagram(session_id, 12, b"input-from-tcp-client");
    tcp_peer
        .write_all(&(from_tcp.len() as u16).to_be_bytes())
        .await
        .expect("write len");
    tcp_peer.write_all(&from_tcp).await.expect("write body");

    let mut buf = vec![0u8; 1500];
    let (len, _src) = tokio::time::timeout(IO_TIMEOUT, udp_peer.recv_from(&mut buf))
        .await
        .expect("bridged udp")
        .expect("recv");
    assert_eq!(&buf[..len], &from_tcp[..]);

    // A non-PrismaDesk prober must only ever see an HTTP decoy.
    let mut prober = TcpStream::connect(relay_tcp).await.expect("connect prober");
    prober
        .write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .expect("write");
    let mut decoy = vec![0u8; 256];
    let n = tokio::time::timeout(IO_TIMEOUT, prober.read(&mut decoy))
        .await
        .expect("decoy within timeout")
        .expect("read decoy");
    assert!(
        String::from_utf8_lossy(&decoy[..n]).starts_with("HTTP/1.1 400"),
        "active probers must only see an HTTP decoy"
    );

    daemon.shutdown().await;
}

/// Verifies that a UDP peer whose NAT mapping drifts can re-bind the same logical device_id
/// from its new source without consuming a second slot, and that forwarding from the counterpart
/// follows the newest address while the stale source is no longer accepted.
///
/// A failure means NAT port drift can lock the session with SessionFull, keep black-holing
/// traffic to the old port, or let a stale source keep injecting datagrams.
#[tokio::test]
async fn udp_nat_port_drift_same_device_updates_forwarding_target() {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");
    let session_id = 0x2233_4455_6677_8899;
    let ticket = daemon.relay().allocate(session_id);

    let peer_a_old = UdpSocket::bind("127.0.0.1:0").await.expect("bind a old");
    let peer_a_new = UdpSocket::bind("127.0.0.1:0").await.expect("bind a new");
    let peer_b = UdpSocket::bind("127.0.0.1:0").await.expect("bind b");

    peer_a_old
        .send_to(
            &encode_bind_session(session_id, "controller-x", ticket.auth_token),
            ticket.relay_udp_addr,
        )
        .await
        .expect("send bind a old");
    match expect_bind_ack(&peer_a_old, session_id).await {
        RelayControlPacket::BindAck { peer_bound, .. } => assert!(!peer_bound),
        other => panic!("expected BindAck, got {other:?}"),
    }

    peer_b
        .send_to(
            &encode_bind_session(session_id, "host-y", ticket.auth_token),
            ticket.relay_udp_addr,
        )
        .await
        .expect("send bind b");
    match expect_bind_ack(&peer_b, session_id).await {
        RelayControlPacket::BindAck { peer_bound, .. } => assert!(peer_bound),
        other => panic!("expected BindAck, got {other:?}"),
    }

    // The same device_id re-binds from a new NAT-mapped port: still one slot, still paired.
    peer_a_new
        .send_to(
            &encode_bind_session(session_id, "controller-x", ticket.auth_token),
            ticket.relay_udp_addr,
        )
        .await
        .expect("send bind a new");
    match expect_bind_ack(&peer_a_new, session_id).await {
        RelayControlPacket::BindAck { peer_bound, .. } => {
            assert!(peer_bound, "counterpart must still be paired after drift");
        }
        other => panic!("expected BindAck, got {other:?}"),
    }
    let session = daemon.relay().session(session_id).expect("session");
    assert!(session.is_fully_bound());

    // Counterpart -> drifted peer must arrive at the newest address only.
    let from_b = fake_session_datagram(session_id, 21, b"to-new-address");
    peer_b
        .send_to(&from_b, ticket.relay_udp_addr)
        .await
        .expect("send b");
    let mut buf = vec![0u8; 1500];
    let (len, _) = tokio::time::timeout(IO_TIMEOUT, peer_a_new.recv_from(&mut buf))
        .await
        .expect("forward to new address within timeout")
        .expect("recv new");
    assert_eq!(&buf[..len], &from_b[..]);

    let stale =
        tokio::time::timeout(Duration::from_millis(300), peer_a_old.recv_from(&mut buf)).await;
    assert!(stale.is_err(), "old NAT address must not receive forwards");

    // Drifted peer -> counterpart works, and its old source can no longer inject traffic.
    let from_a = fake_session_datagram(session_id, 22, b"from-new-address");
    peer_a_new
        .send_to(&from_a, ticket.relay_udp_addr)
        .await
        .expect("send a new");
    let (len, _) = tokio::time::timeout(IO_TIMEOUT, peer_b.recv_from(&mut buf))
        .await
        .expect("forward to counterpart within timeout")
        .expect("recv b");
    assert_eq!(&buf[..len], &from_a[..]);

    peer_a_old
        .send_to(
            &fake_session_datagram(session_id, 23, b"stale-source"),
            ticket.relay_udp_addr,
        )
        .await
        .expect("send stale");
    let stale = tokio::time::timeout(Duration::from_millis(300), peer_b.recv_from(&mut buf)).await;
    assert!(stale.is_err(), "stale source must not be forwarded");

    daemon.shutdown().await;
}

/// Verifies that one logical device_id using both UDP and the TCP-443 fallback shares a single
/// relay slot: the TCP bind is acknowledged instead of rejected as SessionFull, traffic follows
/// the latest transport, and a stale TCP close cannot clear a newer UDP binding.
///
/// A failure means a client racing UDP with TCP fallback can fill both slots, loop traffic back
/// to itself, or lose its binding when the old transport closes.
#[tokio::test]
async fn same_device_udp_and_tcp_fallback_share_one_relay_slot() {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");
    let relay_tcp = daemon.relay_tcp_addr().expect("TCP fallback enabled");
    let session_id = 0x3344_5566_7788_99AA;
    let ticket = daemon.relay().allocate(session_id);

    let udp_a = UdpSocket::bind("127.0.0.1:0").await.expect("bind a");
    let udp_a_next = UdpSocket::bind("127.0.0.1:0").await.expect("bind a next");
    let udp_b = UdpSocket::bind("127.0.0.1:0").await.expect("bind b");

    udp_a
        .send_to(
            &encode_bind_session(session_id, "client-z", ticket.auth_token),
            ticket.relay_udp_addr,
        )
        .await
        .expect("send bind a");
    let _ = expect_bind_ack(&udp_a, session_id).await;

    udp_b
        .send_to(
            &encode_bind_session(session_id, "host-z", ticket.auth_token),
            ticket.relay_udp_addr,
        )
        .await
        .expect("send bind b");
    match expect_bind_ack(&udp_b, session_id).await {
        RelayControlPacket::BindAck { peer_bound, .. } => assert!(peer_bound),
        other => panic!("expected BindAck, got {other:?}"),
    }

    // Same logical client races a TCP-443 fallback bind while its UDP bind is still present.
    let mut tcp_a = TcpStream::connect(relay_tcp).await.expect("connect tcp");
    tcp_a.set_nodelay(true).expect("nodelay");
    let bind = encode_bind_session(session_id, "client-z", ticket.auth_token);
    tcp_a
        .write_all(&(bind.len() as u16).to_be_bytes())
        .await
        .expect("write len");
    tcp_a.write_all(&bind).await.expect("write bind");

    let ack_len = tokio::time::timeout(IO_TIMEOUT, tcp_a.read_u16())
        .await
        .expect("tcp ack len")
        .expect("read ack len") as usize;
    let mut ack = vec![0u8; ack_len];
    tcp_a.read_exact(&mut ack).await.expect("read ack body");
    match decode_bincode::<RelayControlPacket>(&ack[WireHeader::LEN..]).expect("decode ack") {
        RelayControlPacket::BindAck { peer_bound, .. } => {
            assert!(
                peer_bound,
                "TCP fallback bind for the same device must pair with the other device, not SessionFull"
            );
        }
        other => panic!("expected BindAck, got {other:?}"),
    }
    let session = daemon.relay().session(session_id).expect("session");
    assert!(session.is_fully_bound());

    // UDP counterpart -> TCP fallback now that the same device's latest transport is TCP.
    let from_b = fake_session_datagram(session_id, 31, b"udp-to-tcp-same-device");
    udp_b
        .send_to(&from_b, ticket.relay_udp_addr)
        .await
        .expect("send b");
    let len = tokio::time::timeout(IO_TIMEOUT, tcp_a.read_u16())
        .await
        .expect("bridged len")
        .expect("read len") as usize;
    let mut bridged = vec![0u8; len];
    tcp_a.read_exact(&mut bridged).await.expect("read body");
    assert_eq!(bridged, from_b);

    // TCP fallback -> UDP counterpart.
    let from_tcp = fake_session_datagram(session_id, 32, b"tcp-to-udp-same-device");
    tcp_a
        .write_all(&(from_tcp.len() as u16).to_be_bytes())
        .await
        .expect("write len");
    tcp_a.write_all(&from_tcp).await.expect("write body");
    let mut buf = vec![0u8; 1500];
    let (len, _) = tokio::time::timeout(IO_TIMEOUT, udp_b.recv_from(&mut buf))
        .await
        .expect("bridged udp")
        .expect("recv");
    assert_eq!(&buf[..len], &from_tcp[..]);

    // Switching the same device back to a fresh UDP port updates the slot in place again.
    udp_a_next
        .send_to(
            &encode_bind_session(session_id, "client-z", ticket.auth_token),
            ticket.relay_udp_addr,
        )
        .await
        .expect("send bind a udp again");
    match expect_bind_ack(&udp_a_next, session_id).await {
        RelayControlPacket::BindAck { peer_bound, .. } => assert!(peer_bound),
        other => panic!("expected BindAck, got {other:?}"),
    }
    assert!(session.is_fully_bound());

    let to_latest = fake_session_datagram(session_id, 33, b"after-udp-switch");
    udp_b
        .send_to(&to_latest, ticket.relay_udp_addr)
        .await
        .expect("send b after switch");
    let (len, _) = tokio::time::timeout(IO_TIMEOUT, udp_a_next.recv_from(&mut buf))
        .await
        .expect("forward to latest udp")
        .expect("recv latest");
    assert_eq!(&buf[..len], &to_latest[..]);

    // Closing the old TCP fallback must not unbind the newer UDP binding for the same device.
    drop(tcp_a);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(session.is_fully_bound());

    let after_close = fake_session_datagram(session_id, 34, b"after-tcp-close");
    udp_b
        .send_to(&after_close, ticket.relay_udp_addr)
        .await
        .expect("send b after close");
    let (len, _) = tokio::time::timeout(IO_TIMEOUT, udp_a_next.recv_from(&mut buf))
        .await
        .expect("forward after stale tcp close")
        .expect("recv after close");
    assert_eq!(&buf[..len], &after_close[..]);

    daemon.shutdown().await;
}

/// Verifies that a TCP fallback connection still waiting for its first frame is closed promptly
/// when the daemon shuts down, instead of keeping the connection task and socket alive for the
/// full first-frame timeout.
#[tokio::test]
async fn tcp_relay_idle_connection_closes_on_shutdown() {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");
    let relay_tcp = daemon.relay_tcp_addr().expect("TCP fallback enabled");
    let mut idle = TcpStream::connect(relay_tcp)
        .await
        .expect("connect idle tcp");
    // Let the accept loop hand the socket to handle_tcp_connection, then stay silent so it is
    // blocked in the first-frame read select.
    tokio::time::sleep(Duration::from_millis(50)).await;

    daemon.shutdown().await;

    let mut buf = [0u8; 16];
    let read = tokio::time::timeout(Duration::from_secs(2), idle.read(&mut buf))
        .await
        .expect("server must close idle TCP relay connection promptly on shutdown");
    match read {
        Ok(0) => {}
        Ok(n) => panic!("expected EOF on shutdown, got {n} bytes"),
        Err(err) => panic!("expected clean EOF on shutdown, got {err}"),
    }
}
