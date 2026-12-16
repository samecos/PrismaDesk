//! Networking layer for PrismaDesk: NAT traversal, relay hot-standby, and end-to-end encrypted
//! UDP media transport.
//!
//! Media and control traffic shares one UDP port behind the 28-byte `WireHeader` (a length-
//! prefixed TCP relay carries the same frames when UDP is blocked) and is end-to-end encrypted
//! with a [`SessionCipher`] (X25519 + HKDF-SHA256 + ChaCha20-Poly1305, with the header as AAD).
//! Modules and their responsibilities:
//!
//! * [`crypto`] — session ciphers and their 4096-packet anti-replay window, ephemeral X25519
//!   handshake helpers, MAC-authenticated hole-punch probes, and dual-stack socket address
//!   helpers.
//! * [`fec`] — GF(2^8) Cauchy Reed-Solomon video packetization, frame reassembly, and an
//!   outbound shard retransmit cache.
//! * [`punch_transport`] — [`HybridSessionTransport`], which races LAN, IPv6, UPnP/NAT-PMP,
//!   UDP hole-punching and relay paths, promotes P2P over relay without breaking the stream,
//!   fragments large control messages, and runs the reliable-control ack path.
//! * [`signaling_framing`] — length-prefixed (optionally PSK-encrypted) framing for
//!   `SignalingMessage` streams.
//! * [`stun_nat`] — STUN probing and NAT type classification, NAT-PMP gateway discovery, local
//!   interface candidates, STUN datagram codec, and hole-punch target expansion.
//! * [`wol`] — Wake-on-LAN magic packet construction and MAC address parsing/formatting.
//!
//! Every module is re-exported at the crate root; shared failures are reported through
//! [`NetError`].
use thiserror::Error;

/// End-to-end session cryptography: X25519/HKDF-SHA256/ChaCha20-Poly1305 ciphers, anti-replay
/// window, ephemeral handshake helpers, punch-probe MACs, and dual-stack address utilities.
pub mod crypto;
/// GF(2^8) Cauchy Reed-Solomon video FEC packetizer, frame assembler, and shard retransmit cache.
pub mod fec;
/// Hybrid single-socket UDP/TCP P2P and relay transport ([`HybridSessionTransport`]).
pub mod punch_transport;
/// Length-prefixed framing and optional PSK encryption for TCP/TLS signaling streams.
pub mod signaling_framing;
/// STUN/NAT-PMP discovery, NAT classification, and hole-punch candidate expansion.
pub mod stun_nat;
/// Wake-on-LAN magic packet helpers.
pub mod wol;

pub use crypto::*;
pub use fec::*;
pub use punch_transport::*;
pub use signaling_framing::*;
pub use stun_nat::*;
pub use wol::*;

/// Errors returned by the PrismaDesk networking layer.
///
/// Variants wrap lower-layer failures (`Io`, `Proto`) or describe transport, crypto, replay and
/// FEC violations.
#[derive(Debug, Error)]
pub enum NetError {
    /// An OS socket or other I/O operation failed.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// A `prismadesk_proto` wire encode or decode operation failed.
    #[error("wire protocol error: {0}")]
    Proto(#[from] prismadesk_proto::ProtoError),
    /// Key derivation, AEAD, MAC or handshake validation failed.
    #[error("crypto error: {0}")]
    Crypto(String),
    /// An authenticated datagram was rejected by the anti-replay window; carries the offending
    /// `packet_seq`.
    #[error("replay packet rejected: seq={0}")]
    ReplayRejected(u64),
    /// Video FEC packetization or reassembly failed.
    #[error("FEC erasure coding error: {0}")]
    Fec(String),
    /// The peer violated transport framing or protocol rules.
    #[error("protocol violation: {0}")]
    Protocol(String),
    /// A MAC address string could not be parsed.
    #[error("invalid MAC address: {0}")]
    InvalidMacAddress(String),
    /// No UDP or TCP relay path is currently active, so the datagram cannot be routed.
    #[error("no active P2P or Relay transport path available")]
    NoActiveTransportPath,
}

/// Unit and async loopback tests covering ciphers, anti-replay, FEC, NAT helpers, Wake-on-LAN,
/// hole-punch promotion, fragmentation, and reliable control delivery.
#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::time::Duration;

    use prismadesk_proto::{
        ChannelKind, ControlMessage, EndpointCandidate, NatType, RelayAllocation, TransportTier,
        WireHeader,
    };

    use super::*;

    #[test]
    fn ecdh_session_cipher_and_anti_replay() {
        let client_id = DeviceIdentity::generate();
        let host_id = DeviceIdentity::generate();
        let session_id = 0x1122_3344_5566_7788;

        let client_cipher =
            SessionCipher::from_ecdh(&client_id, &host_id.public_bytes(), session_id, true)
                .expect("client cipher");
        let host_cipher =
            SessionCipher::from_ecdh(&host_id, &client_id.public_bytes(), session_id, false)
                .expect("host cipher");

        let hdr = WireHeader::new(ChannelKind::Control, 0, session_id, 1, 5000);
        let sealed = client_cipher
            .seal_datagram(hdr, b"hello-rtx-5070ti-444")
            .expect("seal");
        let (opened_hdr, plain) = host_cipher.open_datagram(&sealed).expect("open");
        assert_eq!(opened_hdr.packet_seq, 1);
        assert_eq!(&plain[..], b"hello-rtx-5070ti-444");

        // Exact replay must be rejected
        assert!(matches!(
            host_cipher.open_datagram(&sealed),
            Err(NetError::ReplayRejected(1))
        ));
    }

    #[test]
    fn gf256_fec_recovers_multiple_dropped_4k_video_shards() {
        let packetizer = FecVideoPacketizer::new(25);
        // Simulate a ~35 KB encoded HEVC 4:4:4 slice (~28 data shards + 7 parity shards)
        let original_frame: Vec<u8> = (0..35_000).map(|i| ((i * 73 + 19) & 0xFF) as u8).collect();

        let shards = packetizer
            .packetize_frame(1, 0, 1001, true, false, 420, 0x00, &original_frame)
            .expect("packetize");
        assert!(shards.len() > 28);

        let mut assembler = FecFrameAssembler::new(8);
        let mut recovered = None;

        // Drop 4 arbitrary data shards (0, 5, 13, 21) — parity shards must recover the exact frame!
        for shard in shards {
            if matches!(shard.header.shard_index, 0 | 5 | 13 | 21) {
                continue;
            }
            if let Some(frame) = assembler
                .push_shard(shard.header, shard.payload)
                .expect("push shard")
            {
                recovered = Some(frame);
                break;
            }
        }

        let recovered = recovered.expect("FEC must reconstruct frame despite 4 lost shards");
        assert_eq!(&recovered[..original_frame.len()], &original_frame[..]);
    }

    #[test]
    fn symmetric_nat_stride_prediction_expands_candidates() {
        let base: SocketAddr = "203.0.113.10:40000".parse().unwrap();
        let expanded = expand_hole_punch_targets(
            NatType::Symmetric { port_stride: 4 },
            &[EndpointCandidate {
                tier: TransportTier::Ipv4HolePunch,
                addr: base,
                priority: 750,
            }],
            8,
        );
        assert_eq!(expanded.len(), 9);
        assert!(
            expanded
                .iter()
                .any(|c| c.addr == "203.0.113.10:40004".parse().unwrap())
        );
        assert!(
            expanded
                .iter()
                .any(|c| c.addr == "203.0.113.10:40032".parse().unwrap())
        );
    }

    #[test]
    fn wol_magic_packet_format() {
        let mac = parse_mac_address("AA:BB:CC:11:22:33").expect("parse mac");
        let pkt = build_wol_magic_packet(&mac);
        assert_eq!(&pkt[0..6], &[0xFF; 6]);
        assert_eq!(&pkt[6..12], &mac);
        assert_eq!(&pkt[96..102], &mac);
    }

    #[tokio::test]
    async fn simultaneous_hole_punch_promotes_relay_to_direct_p2p() {
        let client_key = DeviceIdentity::generate();
        let host_key = DeviceIdentity::generate();
        let session_id = 777;
        let punch_token = 999_888;

        let client_sock = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
        let host_sock = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
        let dummy_relay = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());

        let client_addr = SocketAddr::new(
            "127.0.0.1".parse().unwrap(),
            client_sock.local_addr().unwrap().port(),
        );
        let host_addr = SocketAddr::new(
            "127.0.0.1".parse().unwrap(),
            host_sock.local_addr().unwrap().port(),
        );
        let relay_addr = SocketAddr::new(
            "127.0.0.1".parse().unwrap(),
            dummy_relay.local_addr().unwrap().port(),
        );

        let c_cipher = Arc::new(
            SessionCipher::from_ecdh(&client_key, &host_key.public_bytes(), session_id, true)
                .unwrap(),
        );
        let h_cipher = Arc::new(
            SessionCipher::from_ecdh(&host_key, &client_key.public_bytes(), session_id, false)
                .unwrap(),
        );

        let client_tx = Arc::new(HybridSessionTransport::new(
            client_sock,
            session_id,
            "client-mac",
            c_cipher,
            punch_token,
        ));
        let host_tx = Arc::new(HybridSessionTransport::new(
            host_sock,
            session_id,
            "host-rtx5070ti",
            h_cipher,
            punch_token,
        ));

        let relay_ticket = RelayAllocation {
            session_id,
            relay_udp_addr: relay_addr,
            relay_tls_addr: None,
            auth_token: [7u8; 16],
            expires_in_secs: 60,
        };

        let host_clone = Arc::clone(&host_tx);
        let host_task = tokio::spawn(async move {
            host_clone
                .start_punch_and_relay_race(
                    NatType::PortRestrictedCone,
                    &[EndpointCandidate {
                        tier: TransportTier::Ipv4HolePunch,
                        addr: client_addr,
                        priority: 750,
                    }],
                    Some(&relay_ticket),
                    3,
                    Duration::from_millis(25),
                )
                .await
                .unwrap()
        });

        let client_path = client_tx
            .start_punch_and_relay_race(
                NatType::PortRestrictedCone,
                &[EndpointCandidate {
                    tier: TransportTier::Ipv4HolePunch,
                    addr: host_addr,
                    priority: 750,
                }],
                None,
                3,
                Duration::from_millis(25),
            )
            .await
            .unwrap()
            .expect("client must punch direct path");

        let host_path = host_task.await.unwrap().expect("host path");
        assert!(!client_path.is_relayed);
        assert!(!host_path.is_relayed);
        assert_eq!(client_path.remote_addr, host_addr);

        // Verify encrypted control traffic flows directly over the punched UDP path
        client_tx
            .send_control(&ControlMessage::Ping { client_send_us: 42 })
            .await
            .unwrap();
        let ev = host_tx.recv_event().await.unwrap();
        match ev {
            InboundMediaEvent::Control(ControlMessage::Ping { client_send_us }) => {
                assert_eq!(client_send_us, 42);
            }
            other => panic!("unexpected event: {:?}", other),
        }
    }

    /// Two loopback transports sharing one E2EE session, with the sender's direct path set.
    fn direct_pair(session_id: u64) -> (Arc<HybridSessionTransport>, Arc<HybridSessionTransport>) {
        let client_key = DeviceIdentity::generate();
        let host_key = DeviceIdentity::generate();

        let client_sock = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
        let host_sock = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
        let host_addr = SocketAddr::new(
            "127.0.0.1".parse().unwrap(),
            host_sock.local_addr().unwrap().port(),
        );

        let c_cipher = Arc::new(
            SessionCipher::from_ecdh(&client_key, &host_key.public_bytes(), session_id, true)
                .unwrap(),
        );
        let h_cipher = Arc::new(
            SessionCipher::from_ecdh(&host_key, &client_key.public_bytes(), session_id, false)
                .unwrap(),
        );
        let client_tx = Arc::new(HybridSessionTransport::new(
            client_sock,
            session_id,
            "client",
            c_cipher,
            1,
        ));
        let host_tx = Arc::new(HybridSessionTransport::new(
            host_sock,
            session_id,
            "host",
            h_cipher,
            1,
        ));
        client_tx.set_direct_peer(host_addr, TransportTier::LanDirect);
        (client_tx, host_tx)
    }

    #[tokio::test]
    async fn large_control_message_is_fragmented_and_reassembled() {
        let (client_tx, host_tx) = direct_pair(4242);

        // A catalog-sized payload (~28 KB encoded): far beyond one MTU-sized datagram.
        let apps: Vec<prismadesk_proto::RemoteAppEntry> = (0..400)
            .map(|i| prismadesk_proto::RemoteAppEntry {
                app_id: format!("app-{i}"),
                display_name: format!("Application {i}"),
                executable_path: format!(r"C:\Program Files\Vendor {i}\application.exe"),
                default_args: Vec::new(),
                working_dir: None,
                icon_png: Vec::new(),
            })
            .collect();
        let msg = ControlMessage::SeamlessEvent(
            prismadesk_proto::SeamlessWindowEvent::AppCatalogUpdated { apps },
        );
        let encoded_len = prismadesk_proto::encode_bincode(&msg).unwrap().len();
        assert!(
            encoded_len > 10_000,
            "test message must span many fragments, got {encoded_len} bytes"
        );
        let expected = msg.clone();

        let sender = Arc::clone(&client_tx);
        let send_task = tokio::spawn(async move { sender.send_control(&msg).await.unwrap() });

        let ev = tokio::time::timeout(Duration::from_secs(5), host_tx.recv_event())
            .await
            .expect("fragmented control message must reassemble within 5s")
            .expect("recv_event");
        send_task.await.unwrap();

        match ev {
            InboundMediaEvent::Control(decoded) => assert_eq!(decoded, expected),
            other => panic!("unexpected event: {:?}", other),
        }
    }

    #[tokio::test]
    async fn large_cursor_shape_is_fragmented_and_reassembled() {
        let (client_tx, host_tx) = direct_pair(4343);

        // A 64x64 RGBA cursor bitmap (16 KB): larger than one datagram, like real high-DPI cursors.
        let update = prismadesk_proto::CursorFastUpdate {
            surface_id: 0,
            x: 1920,
            y: 1080,
            visible: true,
            shape_hash: 0xDEAD_BEEF_CAFE_BABE,
            shape: Some(prismadesk_proto::CursorShapePayload {
                format: prismadesk_proto::CursorPixelFormat::Rgba8,
                width: 64,
                height: 64,
                hotspot_x: 3,
                hotspot_y: 5,
                pixels: (0..64 * 64 * 4).map(|i| (i % 251) as u8).collect(),
            }),
        };
        let expected = update.clone();

        let sender = Arc::clone(&client_tx);
        let send_task = tokio::spawn(async move { sender.send_cursor(&update).await.unwrap() });

        let ev = tokio::time::timeout(Duration::from_secs(5), host_tx.recv_event())
            .await
            .expect("fragmented cursor update must reassemble within 5s")
            .expect("recv_event");
        send_task.await.unwrap();

        match ev {
            InboundMediaEvent::Cursor(decoded) => assert_eq!(decoded, expected),
            other => panic!("unexpected event: {:?}", other),
        }
    }

    #[test]
    fn multi_block_fec_reassembles_a_frame_larger_than_one_gf256_block() {
        let packetizer = FecVideoPacketizer::new(20);
        // ~700 KB -> more than 500 data shards -> three independent GF(256) FEC blocks.
        let frame: Vec<u8> = (0..700_000).map(|i| ((i * 31 + (i >> 7)) & 0xFF) as u8).collect();
        let shards = packetizer
            .packetize_frame(1, 0, 7, true, false, 900, 0x00, &frame)
            .expect("packetize");
        let data_total = shards.iter().filter(|s| !s.header.is_parity()).count();
        assert!(
            data_total > MAX_FEC_BLOCK_DATA_SHARDS * 2,
            "frame must span at least three blocks, got {data_total} data shards"
        );
        assert!(shards.iter().all(|s| s.header.fec_block_count == 3
            && s.header.frame_data_shards as usize == data_total));

        // Missing-shard reporting uses frame-wide indices.
        let mut probe = FecFrameAssembler::new(8);
        for shard in shards.iter().filter(|s| !s.header.is_parity()).take(3) {
            assert!(probe.push_shard(shard.header, shard.payload.clone()).unwrap().is_none());
        }
        let missing = probe.missing_data_shards(1, 0, 7);
        assert_eq!(missing.len(), data_total - 3);
        assert_eq!(&missing[..3], &[3, 4, 5]);

        // Drop the first five data shards of every block; each block's parity must recover them.
        let mut assembler = FecFrameAssembler::new(8);
        let mut dropped = 0usize;
        let mut delivered = None;
        for shard in shards {
            let local = shard.header.shard_index as usize % MAX_FEC_BLOCK_DATA_SHARDS;
            if !shard.header.is_parity() && local < 5 {
                dropped += 1;
                continue;
            }
            if let Some(out) = assembler
                .push_shard(shard.header, shard.payload)
                .expect("push shard")
            {
                delivered = Some(out);
            }
        }
        assert_eq!(dropped, 15);
        let out = delivered.expect("frame must be reassembled from parity");
        assert_eq!(&out[..frame.len()], &frame[..]);
    }

    #[test]
    fn replay_window_4096_accepts_500_shard_out_of_order_4k_burst_and_rejects_replays() {
        let client_id = DeviceIdentity::generate();
        let host_id = DeviceIdentity::generate();
        let session_id = 0xCAFE_BABE_1234_5678;

        let tx_cipher =
            SessionCipher::from_ecdh(&client_id, &host_id.public_bytes(), session_id, true)
                .unwrap();
        let rx_cipher =
            SessionCipher::from_ecdh(&host_id, &client_id.public_bytes(), session_id, false)
                .unwrap();

        // Seal 500 shards representing a 4K 160Hz keyframe burst
        let mut datagrams: Vec<(u64, bytes::Bytes)> = (1u64..=500)
            .map(|seq| {
                let hdr = WireHeader::new(ChannelKind::VideoShard, 0, session_id, seq, seq as u32);
                let ct = tx_cipher
                    .seal_datagram(hdr, &seq.to_be_bytes())
                    .expect("seal");
                (seq, ct)
            })
            .collect();

        // Deliver in worst-case reversed + interleaved order (simulating Relay -> Direct P2P path switch
        // where seq 500 arrives on Direct P2P before seq 1..499 drain from Relay).
        datagrams.reverse();
        for (expected_seq, ct) in &datagrams {
            let (hdr, plain) = rx_cipher
                .open_datagram(ct)
                .expect("4096-packet window must never drop legitimate 500-shard OOO burst");
            assert_eq!(hdr.packet_seq, *expected_seq);
            assert_eq!(&plain[..], &expected_seq.to_be_bytes());
        }

        // Actual replays anywhere in the 500-shard burst must be rejected
        for &(seq, ref ct) in datagrams.iter().step_by(37) {
            assert!(matches!(
                rx_cipher.open_datagram(ct),
                Err(NetError::ReplayRejected(r)) if r == seq
            ));
        }

        // Advance sequence to 4097: seq 2 (diff = 4095) was already received -> rejected;
        // fresh seq 4096 (diff = 1) was never received -> accepted; seq 1 (diff = 4096) -> too old -> rejected.
        let pkt_4097 = tx_cipher
            .seal_datagram(
                WireHeader::new(ChannelKind::VideoShard, 0, session_id, 4097, 4097),
                b"4097",
            )
            .unwrap();
        let pkt_4096 = tx_cipher
            .seal_datagram(
                WireHeader::new(ChannelKind::VideoShard, 0, session_id, 4096, 4096),
                b"4096",
            )
            .unwrap();
        let pkt_501 = tx_cipher
            .seal_datagram(
                WireHeader::new(ChannelKind::VideoShard, 0, session_id, 501, 501),
                b"501",
            )
            .unwrap();

        rx_cipher.open_datagram(&pkt_4097).expect("accept 4097");
        rx_cipher.open_datagram(&pkt_4096).expect("accept OOO 4096");
        rx_cipher
            .open_datagram(&pkt_501)
            .expect("accept OOO 501 (diff=3596 < 4096)");

        // Replay of 501 and expired packet 1 (4097 - 1 == 4096 >= REPLAY_WINDOW_SIZE) must fail
        assert!(matches!(
            rx_cipher.open_datagram(&pkt_501),
            Err(NetError::ReplayRejected(501))
        ));
        let (_, pkt_1) = datagrams.iter().find(|(s, _)| *s == 1).unwrap();
        assert!(matches!(
            rx_cipher.open_datagram(pkt_1),
            Err(NetError::ReplayRejected(1))
        ));
    }

    #[tokio::test]
    async fn ephemeral_x25519_handshake_forward_secrecy_and_low_order_key_rejection() {
        let id = DeviceIdentity::generate();
        // Known non-contributory / low-order Curve25519 points (0, 1, order-4, order-8)
        let bad_points: [[u8; 32]; 3] = [
            [0u8; 32],
            {
                let mut p = [0u8; 32];
                p[0] = 1;
                p
            },
            [
                0xe0, 0xeb, 0x7a, 0x7c, 0x3b, 0x41, 0xb8, 0xae, 0x16, 0x56, 0xe3, 0xfa, 0xf1, 0x9f,
                0xc4, 0x6a, 0xda, 0x09, 0x8d, 0xeb, 0x9c, 0x32, 0xb1, 0xfd, 0x86, 0x62, 0x05, 0x16,
                0x5f, 0x49, 0xb8, 0x00,
            ],
        ];
        for bad in &bad_points {
            assert!(matches!(
                SessionCipher::try_from_ecdh(&id, bad, 99, true),
                Err(NetError::Crypto(msg)) if msg.contains("non-contributory")
            ));
            let fake_hello = encode_handshake_datagram(
                99,
                &prismadesk_proto::HandshakeMessage::ClientHello {
                    session_id: 99,
                    client_ephemeral_pubkey: *bad,
                    client_nonce: [7u8; 16],
                },
            )
            .unwrap();
            assert!(matches!(
                respond_host_ephemeral_handshake_datagram(&fake_hello, &id, Some("")),
                Err(NetError::Crypto(msg)) if msg.contains("non-contributory")
            ));
        }

        // Full async UDP ephemeral handshake with EMPTY password produces working forward-secret keys
        let host_identity = DeviceIdentity::generate();
        let client_sock = HybridSessionTransport::bind_dual_stack_any().unwrap();
        let host_sock = HybridSessionTransport::bind_dual_stack_any().unwrap();
        let host_addr: SocketAddr = format!("127.0.0.1:{}", host_sock.local_addr().unwrap().port())
            .parse()
            .unwrap();

        let host_id_clone = host_identity.clone();
        let expected_host_pk = host_identity.public_bytes();
        let host_fut = respond_host_ephemeral_handshake(
            &host_sock,
            &host_id_clone,
            Some(""),
            Duration::from_secs(2),
        );
        let client_fut = perform_client_ephemeral_handshake(
            &client_sock,
            host_addr,
            0x4455_6677,
            Some(""),
            Some(&expected_host_pk),
            Duration::from_secs(2),
        );

        let (host_res, client_res) = tokio::join!(host_fut, client_fut);
        let (host_cipher_1, sid, _) = host_res.expect("host ephemeral handshake 1");
        let (client_cipher_1, observed_host_pk) = client_res.expect("client ephemeral handshake 1");
        assert_eq!(sid, 0x4455_6677);
        assert_eq!(observed_host_pk, host_identity.public_bytes());

        let sealed_1 = client_cipher_1
            .seal_datagram(
                WireHeader::new(ChannelKind::Control, 0, sid, 1, 100),
                b"lan-forward-secret",
            )
            .unwrap();
        let (_, plain_1) = host_cipher_1.open_datagram(&sealed_1).unwrap();
        assert_eq!(&plain_1[..], b"lan-forward-secret");

        // A second handshake with the exact same session_id and empty password MUST derive completely
        // different forward-secret keys (cannot decrypt handshake #1's ciphertext!).
        let host_id_clone2 = host_identity.clone();
        let (host_res2, client_res2) = tokio::join!(
            respond_host_ephemeral_handshake(
                &host_sock,
                &host_id_clone2,
                None,
                Duration::from_secs(2)
            ),
            perform_client_ephemeral_handshake(
                &client_sock,
                host_addr,
                0x4455_6677,
                None,
                None,
                Duration::from_secs(2)
            )
        );
        let (host_cipher_2, _, _) = host_res2.expect("host ephemeral handshake 2");
        let (_client_cipher_2, _) = client_res2.expect("client ephemeral handshake 2");
        assert!(
            host_cipher_2.open_datagram(&sealed_1).is_err(),
            "forward-secret ephemeral keys must differ across sessions even with identical session_id and empty password"
        );
    }

    #[tokio::test]
    async fn authenticated_punch_mac_blocks_spoofed_token_hijack() {
        let c_key = DeviceIdentity::generate();
        let h_key = DeviceIdentity::generate();
        let session_id = 5150;
        let punch_token = 0x9988_7766;

        let c_cipher =
            Arc::new(SessionCipher::from_ecdh(&c_key, &h_key.public_bytes(), session_id, true).unwrap());
        let h_cipher =
            Arc::new(SessionCipher::from_ecdh(&h_key, &c_key.public_bytes(), session_id, false).unwrap());

        let host_sock = Arc::new(HybridSessionTransport::bind_dual_stack_any().unwrap());
        let host_tx = HybridSessionTransport::new(host_sock, session_id, "host", h_cipher, punch_token);

        let relay_addr: SocketAddr = "127.0.0.1:29999".parse().unwrap();
        host_tx.set_relay_ticket(RelayAllocation {
            session_id,
            relay_udp_addr: relay_addr,
            relay_tls_addr: None,
            auth_token: [1u8; 16],
            expires_in_secs: 60,
        });

        // Spoofer knows exact `punch_token` and `session_id`, but lacks the ECDH session key -> invalid MAC!
        let attacker_addr: SocketAddr = "198.51.100.66:44444".parse().unwrap();
        let forged_ping = encode_stun_datagram(&prismadesk_proto::StunProbeMessage::PeerPunchPingAuth {
            punch_token,
            sender_device_id: "client".into(),
            tier: TransportTier::Ipv4HolePunch,
            send_ts_us: 12345,
            auth_mac: [0xAA; 16],
        })
        .unwrap();
        let res = host_tx
            .handle_raw_datagram(&forged_ping, attacker_addr)
            .await
            .unwrap();
        assert!(res.is_none(), "forged PeerPunchPingAuth must never promote active_path");
        assert!(host_tx.active_path().is_none());

        // Authentic MAC computed from client's SessionCipher promotes immediately
        let legit_addr: SocketAddr = "127.0.0.1:51234".parse().unwrap();
        let valid_mac = c_cipher.compute_punch_mac(
            session_id,
            punch_token,
            "client",
            TransportTier::Ipv4HolePunch,
            12345,
        );
        let valid_ping = encode_stun_datagram(&prismadesk_proto::StunProbeMessage::PeerPunchPingAuth {
            punch_token,
            sender_device_id: "client".into(),
            tier: TransportTier::Ipv4HolePunch,
            send_ts_us: 12345,
            auth_mac: valid_mac,
        })
        .unwrap();
        let res = host_tx
            .handle_raw_datagram(&valid_ping, legit_addr)
            .await
            .unwrap();
        assert!(matches!(res, Some(InboundMediaEvent::PathPromoted(p)) if p.remote_addr == legit_addr));
    }

    #[tokio::test]
    async fn large_48khz_pcm_audio_fragments_and_dual_stack_ipv6_ipv4_works() {
        let client_key = DeviceIdentity::generate();
        let host_key = DeviceIdentity::generate();
        let session_id = 8899;

        let client_sock = Arc::new(HybridSessionTransport::bind_dual_stack_any().unwrap());
        let host_sock = Arc::new(HybridSessionTransport::bind_dual_stack_any().unwrap());
        let both_v6 =
            client_sock.local_addr().unwrap().is_ipv6() && host_sock.local_addr().unwrap().is_ipv6();

        // Target via IPv6 loopback `[::1]` when dual-stack v6 is active, and test IPv4 `127.0.0.1` on the SAME socket!
        let host_port = host_sock.local_addr().unwrap().port();
        let host_v4: SocketAddr = format!("127.0.0.1:{host_port}").parse().unwrap();

        let c_cipher = Arc::new(
            SessionCipher::from_ecdh(&client_key, &host_key.public_bytes(), session_id, true)
                .unwrap(),
        );
        let h_cipher = Arc::new(
            SessionCipher::from_ecdh(&host_key, &client_key.public_bytes(), session_id, false)
                .unwrap(),
        );

        let client_tx = Arc::new(HybridSessionTransport::new(
            client_sock,
            session_id,
            "client",
            c_cipher,
            7,
        ));
        let host_tx = Arc::new(HybridSessionTransport::new(
            host_sock,
            session_id,
            "host",
            h_cipher,
            7,
        ));

        // 1. Send >2KB (7680 bytes = 20ms 48kHz 8-ch 16-bit lossless PCM) over IPv4 mapped on dual-stack socket
        client_tx.set_direct_peer(host_v4, TransportTier::LanDirect);
        let pcm_payload: Vec<u8> = (0..7_680).map(|i| ((i * 17 + 3) & 0xFF) as u8).collect();
        let audio = prismadesk_proto::AudioPacket {
            sequence: 101,
            codec: prismadesk_proto::AudioCodec::PcmI16Lossless,
            scope: prismadesk_proto::AudioCaptureScope::SystemGlobal,
            sample_rate_hz: 48_000,
            channels: 8,
            frame_duration_us: 20_000,
            capture_pts_us: 123_456_789,
            payload: pcm_payload,
        };
        let expected_audio = audio.clone();
        client_tx.send_audio(&audio).await.unwrap();

        let ev = tokio::time::timeout(Duration::from_secs(3), host_tx.recv_event())
            .await
            .expect("fragmented 48kHz PCM audio within 3s")
            .unwrap();
        match ev {
            InboundMediaEvent::Audio(got) => assert_eq!(got, expected_audio),
            other => panic!("expected Audio, got {other:?}"),
        }

        // 2. Now switch target on the SAME dual-stack socket to native IPv6 `[::1]`!
        if both_v6 {
            let host_v6: SocketAddr = format!("[::1]:{host_port}").parse().unwrap();
            client_tx.set_direct_peer(host_v6, TransportTier::Ipv6Direct);
            client_tx
                .send_control(&ControlMessage::Ping {
                    client_send_us: 777,
                })
                .await
                .unwrap();
            let ev6 = tokio::time::timeout(Duration::from_secs(3), host_tx.recv_event())
                .await
                .expect("IPv6 ping on dual-stack socket")
                .unwrap();
            assert!(matches!(
                ev6,
                InboundMediaEvent::Control(ControlMessage::Ping {
                    client_send_us: 777
                })
            ));
        }
    }

    #[tokio::test]
    async fn nat_pmp_gateway_probe_discovers_upnp_mapped_candidate_and_stun_retries_loss() {
        // 1. Mock RFC 6886 NAT-PMP gateway
        let gw_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_sock.local_addr().unwrap();

        let gw_task = tokio::spawn(async move {
            let mut buf = [0u8; 128];
            for _ in 0..2 {
                let (n, src) = gw_sock.recv_from(&mut buf).await.unwrap();
                if n == 2 && buf[0] == 0 && buf[1] == 0 {
                    // External IPv4 response: 198.51.100.42
                    let resp = [0u8, 128, 0, 0, 0, 0, 1, 0, 198, 51, 100, 42];
                    gw_sock.send_to(&resp, src).await.unwrap();
                } else if n >= 12 && buf[0] == 0 && buf[1] == 1 {
                    let internal_port = u16::from_be_bytes([buf[4], buf[5]]);
                    let mapped_port = 61234u16;
                    let mut resp = [0u8; 16];
                    resp[0] = 0;
                    resp[1] = 129;
                    resp[8..10].copy_from_slice(&internal_port.to_be_bytes());
                    resp[10..12].copy_from_slice(&mapped_port.to_be_bytes());
                    resp[12..16].copy_from_slice(&3600u32.to_be_bytes());
                    gw_sock.send_to(&resp, src).await.unwrap();
                }
            }
        });

        let cand = probe_nat_pmp_gateway(
            gw_addr,
            Some("192.168.1.50".parse().unwrap()),
            50000,
            3600,
            Duration::from_millis(120),
        )
        .await
        .unwrap()
        .expect("NAT-PMP candidate");
        gw_task.await.unwrap();
        assert_eq!(cand.tier, TransportTier::UpnpMapped);
        assert_eq!(cand.addr, "198.51.100.42:61234".parse().unwrap());

        // 2. Lossy STUN server that drops the first BindingRequest on port 1 -> retry recovers it!
        let stun1 = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let stun2 = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let s1_addr = stun1.local_addr().unwrap();
        let s2_addr = stun2.local_addr().unwrap();

        let s1_task = tokio::spawn(async move {
            let mut buf = [0u8; 512];
            // Drop attempt #1 intentionally
            let _ = stun1.recv_from(&mut buf).await.unwrap();
            // Answer attempt #2
            let (n, src) = stun1.recv_from(&mut buf).await.unwrap();
            if let Ok(prismadesk_proto::StunProbeMessage::BindingRequest {
                transaction_id, ..
            }) = decode_stun_datagram(&buf[..n])
            {
                let reply = encode_stun_datagram(
                    &prismadesk_proto::StunProbeMessage::BindingResponse {
                        transaction_id,
                        mapped_addr: "203.0.113.55:41000".parse().unwrap(),
                        server_port: s1_addr.port(),
                    },
                )
                .unwrap();
                stun1.send_to(&reply, src).await.unwrap();
            }
        });
        let s2_task = tokio::spawn(async move {
            let mut buf = [0u8; 512];
            let (n, src) = stun2.recv_from(&mut buf).await.unwrap();
            if let Ok(prismadesk_proto::StunProbeMessage::BindingRequest {
                transaction_id, ..
            }) = decode_stun_datagram(&buf[..n])
            {
                let reply = encode_stun_datagram(
                    &prismadesk_proto::StunProbeMessage::BindingResponse {
                        transaction_id,
                        mapped_addr: "203.0.113.55:41008".parse().unwrap(),
                        server_port: s2_addr.port(),
                    },
                )
                .unwrap();
                stun2.send_to(&reply, src).await.unwrap();
            }
        });

        let probe_sock = HybridSessionTransport::bind_dual_stack_any().unwrap();
        let (nat, cands) = probe_nat_and_reflexive_candidates(
            &probe_sock,
            s1_addr,
            s2_addr,
            "test-dev",
            Duration::from_millis(600),
        )
        .await
        .unwrap();
        s1_task.await.unwrap();
        s2_task.await.unwrap();
        assert_eq!(nat, NatType::Symmetric { port_stride: 8 });
        assert!(
            cands
                .iter()
                .any(|c| c.addr == "203.0.113.55:41000".parse().unwrap())
        );
    }

    #[test]
    fn substream_aware_retransmit_cache_disambiguates_dual_nv12_shards() {
        let packetizer = FecVideoPacketizer::new(0);
        let s0 = packetizer
            .packetize_frame_with_pts(1, 0, 55, true, false, 100, 0x01, 900_000, &[0xAA; 800])
            .unwrap();
        let s1 = packetizer
            .packetize_frame_with_pts(1, 1, 55, true, false, 100, 0x01, 900_000, &[0xBB; 800])
            .unwrap();

        let mut cache = OutboundShardRetransmitCache::new(64);
        cache.record_all(s0);
        cache.record_all(s1);

        let only_sub0 = cache.lookup_substream(1, 0, 55, &[0]);
        let only_sub1 = cache.lookup_substream(1, 1, 55, &[0]);
        assert_eq!(only_sub0.len(), 1);
        assert_eq!(only_sub1.len(), 1);
        assert_eq!(only_sub0[0].header.substream_id, 0);
        assert_eq!(only_sub0[0].payload[0], 0xAA);
        assert_eq!(only_sub1[0].header.substream_id, 1);
        assert_eq!(only_sub1[0].payload[0], 0xBB);
        assert_eq!(only_sub1[0].header.capture_pts_us, 900_000);
    }

    #[tokio::test]
    async fn reliable_control_retransmits_dropped_packet_in_order_and_clears_on_ack() {
        let client_key = DeviceIdentity::generate();
        let host_key = DeviceIdentity::generate();
        let session_id = 0x3141_5926;

        let client_sock = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
        let proxy_sock = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let host_sock = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());

        let client_addr: SocketAddr =
            format!("127.0.0.1:{}", client_sock.local_addr().unwrap().port())
                .parse()
                .unwrap();
        let proxy_addr = proxy_sock.local_addr().unwrap();
        let host_addr: SocketAddr = format!("127.0.0.1:{}", host_sock.local_addr().unwrap().port())
            .parse()
            .unwrap();

        let c_cipher = Arc::new(
            SessionCipher::from_ecdh(&client_key, &host_key.public_bytes(), session_id, true)
                .unwrap(),
        );
        let h_cipher = Arc::new(
            SessionCipher::from_ecdh(&host_key, &client_key.public_bytes(), session_id, false)
                .unwrap(),
        );

        let client_tx = Arc::new(HybridSessionTransport::new(
            client_sock,
            session_id,
            "client",
            c_cipher,
            1,
        ));
        let host_tx = Arc::new(HybridSessionTransport::new(
            host_sock,
            session_id,
            "host",
            h_cipher,
            1,
        ));
        client_tx.set_direct_peer(proxy_addr, TransportTier::LanDirect);
        host_tx.set_direct_peer(proxy_addr, TransportTier::LanDirect);

        // Lossy proxy drops the VERY FIRST client->host control packet (seq 1), forwards seq 2
        // and all ACKs + retransmissions!
        let proxy_task = tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            let mut dropped_first_c2h = false;
            loop {
                let Ok((n, src)) = proxy_sock.recv_from(&mut buf).await else {
                    break;
                };
                if src == client_addr {
                    if !dropped_first_c2h {
                        dropped_first_c2h = true;
                        continue;
                    }
                    let _ = proxy_sock.send_to(&buf[..n], host_addr).await;
                } else {
                    let _ = proxy_sock.send_to(&buf[..n], client_addr).await;
                }
            }
        });

        client_tx
            .send_control(&ControlMessage::Ping {
                client_send_us: 1001,
            })
            .await
            .unwrap();
        client_tx
            .send_control(&ControlMessage::Ping {
                client_send_us: 1002,
            })
            .await
            .unwrap();
        assert_eq!(client_tx.pending_reliable_control_count(), 2);

        // Let client pump maintenance / receive selective ACK so seq 1 is fast-retransmitted
        let c_pump = Arc::clone(&client_tx);
        let pump_task = tokio::spawn(async move {
            let _ = tokio::time::timeout(Duration::from_millis(500), c_pump.recv_event()).await;
        });

        let ev1 = tokio::time::timeout(Duration::from_secs(2), host_tx.recv_event())
            .await
            .expect("ev1")
            .unwrap();
        let ev2 = tokio::time::timeout(Duration::from_secs(2), host_tx.recv_event())
            .await
            .expect("ev2")
            .unwrap();

        assert!(matches!(
            ev1,
            InboundMediaEvent::Control(ControlMessage::Ping {
                client_send_us: 1001
            })
        ));
        assert!(matches!(
            ev2,
            InboundMediaEvent::Control(ControlMessage::Ping {
                client_send_us: 1002
            })
        ));

        let _ = pump_task.await;
        assert_eq!(
            client_tx.pending_reliable_control_count(),
            0,
            "all reliable control frames must clear from retransmission queue once ACKed"
        );
        proxy_task.abort();
    }
}
