//! Integration test #1 — dual-port STUN responder against a live in-process `ServerDaemon`.

use std::net::SocketAddr;
use std::time::Duration;

use prismadesk_net::{
    decode_stun_datagram, encode_stun_datagram, probe_nat_and_reflexive_candidates,
};
use prismadesk_proto::{NatType, StunProbeMessage, TransportTier};
use prismadesk_serverd::{ServerConfig, ServerDaemon};
use tokio::net::UdpSocket;

#[tokio::test]
async fn dual_port_stun_probe_against_live_daemon() {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");

    let socket = UdpSocket::bind("127.0.0.1:0").await.expect("bind probe socket");
    let local = socket.local_addr().expect("local addr");

    let (nat_type, candidates) = probe_nat_and_reflexive_candidates(
        &socket,
        daemon.stun_primary_addr(),
        daemon.stun_secondary_addr(),
        "integration-client",
        Duration::from_secs(3),
    )
    .await
    .expect("STUN probe");

    // Both STUN ports must answer, otherwise the probe reports `UdpBlocked`.
    assert_ne!(nat_type, NatType::UdpBlocked, "both STUN ports must respond");

    // A single socket talking to two different server ports keeps the same mapped port on
    // loopback, which the analyzer classifies as a port-restricted cone.
    assert_eq!(
        nat_type,
        NatType::PortRestrictedCone,
        "loopback dual-port probe must be classified as cone NAT"
    );

    let reflexive = candidates
        .iter()
        .find(|c| c.tier == TransportTier::Ipv4HolePunch)
        .expect("reflexive candidate must be discovered");
    assert_eq!(reflexive.addr, local, "mapped address must equal the probe socket");
    assert!(reflexive.priority >= 700);

    daemon.shutdown().await;
}

#[tokio::test]
async fn each_stun_port_reports_its_own_server_port() {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");

    for (target, expected_port) in [
        (daemon.stun_primary_addr(), daemon.stun_primary_addr().port()),
        (
            daemon.stun_secondary_addr(),
            daemon.stun_secondary_addr().port(),
        ),
    ] {
        let socket = UdpSocket::bind("127.0.0.1:0").await.expect("bind client");
        let tx_id = 0x0102_0304_0506_0708u64;
        let request = encode_stun_datagram(&StunProbeMessage::BindingRequest {
            transaction_id: tx_id,
            device_id: "raw-probe".to_string(),
        })
        .expect("encode request");
        socket.send_to(&request, target).await.expect("send request");

        let mut buf = [0u8; 1500];
        let (len, from) = tokio::time::timeout(Duration::from_secs(2), socket.recv_from(&mut buf))
            .await
            .expect("STUN reply within timeout")
            .expect("recv");

        // The reply must come from the very port that was probed.
        assert_eq!(from.port(), expected_port);

        match decode_stun_datagram(&buf[..len]).expect("decode reply") {
            StunProbeMessage::BindingResponse {
                transaction_id,
                mapped_addr,
                server_port,
            } => {
                assert_eq!(transaction_id, tx_id, "transaction id must be echoed");
                assert_eq!(mapped_addr, socket.local_addr().expect("local"));
                assert_eq!(server_port, expected_port);
            }
            other => panic!("unexpected STUN reply: {other:?}"),
        }
    }

    daemon.shutdown().await;
}

#[tokio::test]
async fn non_stun_datagrams_are_ignored() {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");

    let socket = UdpSocket::bind("127.0.0.1:0").await.expect("bind client");
    let target: SocketAddr = daemon.stun_primary_addr();
    socket.send_to(b"not-a-prismadesk-datagram", target).await.expect("send junk");

    let mut buf = [0u8; 512];
    let result = tokio::time::timeout(Duration::from_millis(300), socket.recv_from(&mut buf)).await;
    assert!(result.is_err(), "junk must not be answered");

    // The responder must still be alive afterwards.
    let request = encode_stun_datagram(&StunProbeMessage::BindingRequest {
        transaction_id: 99,
        device_id: "after-junk".to_string(),
    })
    .expect("encode");
    socket.send_to(&request, target).await.expect("send request");
    let (len, _) = tokio::time::timeout(Duration::from_secs(2), socket.recv_from(&mut buf))
        .await
        .expect("reply after junk")
        .expect("recv");
    assert!(matches!(
        decode_stun_datagram(&buf[..len]).expect("decode"),
        StunProbeMessage::BindingResponse { transaction_id: 99, .. }
    ));

    daemon.shutdown().await;
}
