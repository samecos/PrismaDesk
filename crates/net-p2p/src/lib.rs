//! Networking layer for PrismaDesk: NAT traversal, relay hot-standby, and end-to-end encrypted
//! UDP media transport.
//!
//! Media and control traffic shares one UDP port behind the 28-byte `WireHeader` (a length-
//! prefixed TCP relay carries the same frames when UDP is blocked) and is end-to-end encrypted
//! with a [`SessionCipher`] (X25519 + HKDF-SHA256 + ChaCha20-Poly1305, with the header as AAD).
//! Modules and their responsibilities:
//!
//! * [`crypto`] — session ciphers and their 65536-packet anti-replay window, ephemeral X25519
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
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use bytes::BytesMut;
    use prismadesk_proto::{
        ChannelKind, ClipboardPayload, ControlAckPacket, ControlMessage, EndpointCandidate,
        InputEvent, NatType, RelayAllocation, RelayControlPacket, TransportTier, VideoFeedback,
        WireHeader, decode_bincode, encode_bincode,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
            host_sock, session_id, "host", h_cipher, 1,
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
        let frame: Vec<u8> = (0..700_000)
            .map(|i| ((i * 31 + (i >> 7)) & 0xFF) as u8)
            .collect();
        let shards = packetizer
            .packetize_frame(1, 0, 7, true, false, 900, 0x00, &frame)
            .expect("packetize");
        let data_total = shards.iter().filter(|s| !s.header.is_parity()).count();
        assert!(
            data_total > MAX_FEC_BLOCK_DATA_SHARDS * 2,
            "frame must span at least three blocks, got {data_total} data shards"
        );
        assert!(
            shards.iter().all(|s| s.header.fec_block_count == 3
                && s.header.frame_data_shards as usize == data_total)
        );

        // Missing-shard reporting uses frame-wide indices.
        let mut probe = FecFrameAssembler::new(8);
        for shard in shards.iter().filter(|s| !s.header.is_parity()).take(3) {
            assert!(
                probe
                    .push_shard(shard.header, shard.payload.clone())
                    .unwrap()
                    .is_none()
            );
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
    fn replay_window_65536_accepts_500_shard_out_of_order_burst_and_rejects_old_and_replayed_packets()
     {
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
                .expect("65536-packet window must never drop legitimate 500-shard OOO burst");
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

        // Advance to seq 1 + REPLAY_WINDOW_SIZE (65537): seq 1 now has diff == REPLAY_WINDOW_SIZE
        // -> too old -> rejected; fresh seq 65536 (diff = 1) was never received -> accepted;
        // unseen seq 501 (diff = 65036 < 65536) -> still accepted inside the enlarged window.
        let far_seq = 1 + REPLAY_WINDOW_SIZE;
        let near_seq = REPLAY_WINDOW_SIZE;
        let pkt_far = tx_cipher
            .seal_datagram(
                WireHeader::new(ChannelKind::VideoShard, 0, session_id, far_seq, 0),
                b"far",
            )
            .unwrap();
        let pkt_near = tx_cipher
            .seal_datagram(
                WireHeader::new(ChannelKind::VideoShard, 0, session_id, near_seq, 0),
                b"near",
            )
            .unwrap();
        let pkt_501 = tx_cipher
            .seal_datagram(
                WireHeader::new(ChannelKind::VideoShard, 0, session_id, 501, 0),
                b"501",
            )
            .unwrap();

        rx_cipher
            .open_datagram(&pkt_far)
            .expect("accept fresh far_seq");
        rx_cipher
            .open_datagram(&pkt_near)
            .expect("accept OOO near_seq (diff=1)");
        rx_cipher
            .open_datagram(&pkt_501)
            .expect("accept OOO 501 (diff=65036 < 65536)");

        // Replay of 501 and expired packet 1 (far_seq - 1 == REPLAY_WINDOW_SIZE) must fail.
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
                respond_host_ephemeral_handshake_datagram(&fake_hello, &id),
                Err(NetError::Crypto(msg)) if msg.contains("non-contributory")
            ));
        }

        // Full async UDP ephemeral handshake (password-independent key schedule) works end-to-end
        let host_identity = DeviceIdentity::generate();
        let client_sock = HybridSessionTransport::bind_dual_stack_any().unwrap();
        let host_sock = HybridSessionTransport::bind_dual_stack_any().unwrap();
        let host_addr: SocketAddr = format!("127.0.0.1:{}", host_sock.local_addr().unwrap().port())
            .parse()
            .unwrap();

        let host_id_clone = host_identity.clone();
        let expected_host_pk = host_identity.public_bytes();
        let host_fut =
            respond_host_ephemeral_handshake(&host_sock, &host_id_clone, Duration::from_secs(2));
        let client_fut = perform_client_ephemeral_handshake(
            &client_sock,
            host_addr,
            0x4455_6677,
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

        // A second handshake with the exact same session_id MUST derive completely different
        // forward-secret keys (cannot decrypt handshake #1's ciphertext!).
        let host_id_clone2 = host_identity.clone();
        let (host_res2, client_res2) = tokio::join!(
            respond_host_ephemeral_handshake(&host_sock, &host_id_clone2, Duration::from_secs(2)),
            perform_client_ephemeral_handshake(
                &client_sock,
                host_addr,
                0x4455_6677,
                None,
                Duration::from_secs(2)
            )
        );
        let (host_cipher_2, _, _) = host_res2.expect("host ephemeral handshake 2");
        let (_client_cipher_2, _) = client_res2.expect("client ephemeral handshake 2");
        assert!(
            host_cipher_2.open_datagram(&sealed_1).is_err(),
            "forward-secret ephemeral keys must differ across sessions even with identical session_id"
        );
    }

    #[tokio::test]
    async fn ephemeral_handshake_rejects_mismatched_expected_host_pubkey() {
        let host_identity = DeviceIdentity::generate();
        let wrong_expected = DeviceIdentity::generate().public_bytes();
        let client_sock = HybridSessionTransport::bind_dual_stack_any().unwrap();
        let host_sock = HybridSessionTransport::bind_dual_stack_any().unwrap();
        let host_addr: SocketAddr = format!("127.0.0.1:{}", host_sock.local_addr().unwrap().port())
            .parse()
            .unwrap();

        let host_id_clone = host_identity.clone();
        let host_fut =
            respond_host_ephemeral_handshake(&host_sock, &host_id_clone, Duration::from_secs(2));
        let client_fut = perform_client_ephemeral_handshake(
            &client_sock,
            host_addr,
            0x8899_AABB,
            Some(&wrong_expected),
            Duration::from_secs(2),
        );

        let (host_res, client_res) = tokio::join!(host_fut, client_fut);
        host_res.expect("host sends HostHello before client verifies the pin");
        let err = match client_res {
            Err(err) => err,
            Ok(_) => panic!("pinned host key mismatch must abort the handshake"),
        };
        assert!(
            matches!(&err, NetError::Crypto(msg) if msg.contains("host identity public key mismatch")),
            "unexpected mismatch error: {err:?}"
        );
    }

    #[tokio::test]
    async fn authenticated_punch_mac_blocks_spoofed_token_hijack() {
        let c_key = DeviceIdentity::generate();
        let h_key = DeviceIdentity::generate();
        let session_id = 5150;
        let punch_token = 0x9988_7766;

        let c_cipher = Arc::new(
            SessionCipher::from_ecdh(&c_key, &h_key.public_bytes(), session_id, true).unwrap(),
        );
        let h_cipher = Arc::new(
            SessionCipher::from_ecdh(&h_key, &c_key.public_bytes(), session_id, false).unwrap(),
        );

        let host_sock = Arc::new(HybridSessionTransport::bind_dual_stack_any().unwrap());
        let host_tx =
            HybridSessionTransport::new(host_sock, session_id, "host", h_cipher, punch_token);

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
        let forged_ping =
            encode_stun_datagram(&prismadesk_proto::StunProbeMessage::PeerPunchPingAuth {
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
        assert!(
            res.is_none(),
            "forged PeerPunchPingAuth must never promote active_path"
        );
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
        let valid_ping =
            encode_stun_datagram(&prismadesk_proto::StunProbeMessage::PeerPunchPingAuth {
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
        assert!(
            matches!(res, Some(InboundMediaEvent::PathPromoted(p)) if p.remote_addr == legit_addr)
        );
    }

    #[tokio::test]
    async fn large_48khz_pcm_audio_fragments_and_dual_stack_ipv6_ipv4_works() {
        let client_key = DeviceIdentity::generate();
        let host_key = DeviceIdentity::generate();
        let session_id = 8899;

        let client_sock = Arc::new(HybridSessionTransport::bind_dual_stack_any().unwrap());
        let host_sock = Arc::new(HybridSessionTransport::bind_dual_stack_any().unwrap());
        let both_v6 = client_sock.local_addr().unwrap().is_ipv6()
            && host_sock.local_addr().unwrap().is_ipv6();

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
            host_sock, session_id, "host", h_cipher, 7,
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
            generation: 9,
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
                let reply =
                    encode_stun_datagram(&prismadesk_proto::StunProbeMessage::BindingResponse {
                        transaction_id,
                        mapped_addr: "203.0.113.55:41000".parse().unwrap(),
                        server_port: s1_addr.port(),
                    })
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
                let reply =
                    encode_stun_datagram(&prismadesk_proto::StunProbeMessage::BindingResponse {
                        transaction_id,
                        mapped_addr: "203.0.113.55:41008".parse().unwrap(),
                        server_port: s2_addr.port(),
                    })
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
            host_sock, session_id, "host", h_cipher, 1,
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

        let state_1 =
            ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 1001 });
        let state_2 =
            ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 1002 });
        client_tx.send_control(&state_1).await.unwrap();
        client_tx.send_control(&state_2).await.unwrap();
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
            InboundMediaEvent::Control(ref msg) if *msg == state_1
        ));
        assert!(matches!(
            ev2,
            InboundMediaEvent::Control(ref msg) if *msg == state_2
        ));

        let _ = pump_task.await;
        assert_eq!(
            client_tx.pending_reliable_control_count(),
            0,
            "all reliable control frames must clear from retransmission queue once ACKed"
        );
        proxy_task.abort();
    }

    fn make_bind_ack(session_id: u64, peer_bound: bool) -> bytes::Bytes {
        let body = encode_bincode(&RelayControlPacket::BindAck {
            session_id,
            peer_bound,
        })
        .unwrap();
        let hdr = WireHeader::new(
            ChannelKind::RelayEnvelope,
            WireHeader::FLAG_RELAYED,
            session_id,
            0,
            0,
        );
        let mut raw = BytesMut::with_capacity(WireHeader::LEN + body.len());
        hdr.encode(&mut raw);
        raw.extend_from_slice(&body);
        raw.freeze()
    }

    #[tokio::test]
    async fn reliable_control_never_skips_missing_seq_after_timeout_or_ooo_overflow() {
        let client_key = DeviceIdentity::generate();
        let host_key = DeviceIdentity::generate();
        let session_id = 0x5151_7171;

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
            host_sock, session_id, "host", h_cipher, 1,
        ));
        client_tx.set_direct_peer(proxy_addr, TransportTier::LanDirect);
        host_tx.set_direct_peer(proxy_addr, TransportTier::LanDirect);

        const TOTAL: u64 = 70;
        let release_c2h = Arc::new(AtomicBool::new(false));
        let release_proxy = Arc::clone(&release_c2h);
        let proxy_task = tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            loop {
                let Ok((n, src)) = proxy_sock.recv_from(&mut buf).await else {
                    break;
                };
                if src == client_addr {
                    let pkt_seq = WireHeader::decode(&buf[..n])
                        .map(|h| h.packet_seq)
                        .unwrap_or(u64::MAX);
                    // Drop packet_seq 1 (the initial reliable seq 1 frame) and freeze c2h traffic
                    // after the initial 70-frame burst until recovery is released.
                    let forward = if pkt_seq == 1 {
                        false
                    } else if pkt_seq <= TOTAL {
                        true
                    } else {
                        release_proxy.load(Ordering::Acquire)
                    };
                    if forward {
                        let _ = proxy_sock.send_to(&buf[..n], host_addr).await;
                    }
                } else {
                    let _ = proxy_sock.send_to(&buf[..n], client_addr).await;
                }
            }
        });

        // Send 70 reliable state messages while seq 1 is dropped; only seq 2..=70 reach the host.
        for i in 1..=TOTAL {
            client_tx
                .send_control(&ControlMessage::VideoFeedback(
                    VideoFeedback::RequestKeyframe { track_id: i as u16 },
                ))
                .await
                .unwrap();
        }
        assert_eq!(client_tx.pending_reliable_control_count(), TOTAL as usize);

        // Keep both endpoints pumped so ACKs and maintenance ticks are processed.
        let host_pump = Arc::clone(&host_tx);
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel::<ControlMessage>();
        let host_task = tokio::spawn(async move {
            loop {
                match host_pump.recv_event().await {
                    Ok(InboundMediaEvent::Control(msg)) => {
                        if event_tx.send(msg).is_err() {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });
        let client_pump = Arc::clone(&client_tx);
        let client_task = tokio::spawn(async move {
            loop {
                let _ = client_pump.recv_event().await;
            }
        });

        // Wait well past the old 300 ms force-flush timeout while 64 out-of-order messages fill
        // the receive buffer and 5 more overflow it.
        tokio::time::sleep(Duration::from_millis(550)).await;
        assert!(
            event_rx.try_recv().is_err(),
            "receiver must not skip missing seq 1 or deliver overflowed seqs after 300ms/64 packets"
        );
        assert!(
            client_tx.pending_reliable_control_count() > 0,
            "missing seq 1 must remain unacknowledged (no forged cumulative ACK)"
        );

        // Release retransmissions: seq 1 arrives, the buffered successors drain in order, and the
        // overflowed tail is retransmitted and delivered in order as well.
        release_c2h.store(true, Ordering::Release);
        let mut received = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while received.len() < TOTAL as usize {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let msg = tokio::time::timeout(remaining, event_rx.recv())
                .await
                .expect("all reliable state messages must be delivered after retransmission")
                .expect("event channel closed");
            match msg {
                ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id }) => {
                    received.push(track_id as u64)
                }
                other => panic!("unexpected control message: {other:?}"),
            }
        }
        assert_eq!(received, (1..=TOTAL).collect::<Vec<_>>());

        let drain_deadline = Instant::now() + Duration::from_secs(2);
        while client_tx.pending_reliable_control_count() != 0 && Instant::now() < drain_deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            client_tx.pending_reliable_control_count(),
            0,
            "all retransmitted messages must clear once acknowledged"
        );
        host_task.abort();
        client_task.abort();
        proxy_task.abort();
    }

    #[tokio::test]
    async fn pure_pointer_move_batches_bypass_reliable_queue_and_sequence() {
        let client_key = DeviceIdentity::generate();
        let host_key = DeviceIdentity::generate();
        let session_id = 0x600D_F00D;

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
            host_sock, session_id, "host", h_cipher, 1,
        ));
        client_tx.set_direct_peer(proxy_addr, TransportTier::LanDirect);
        host_tx.set_direct_peer(proxy_addr, TransportTier::LanDirect);

        // Proxy drops the first c2h datagram (the initial reliable state message, reliable seq
        // 1) and forwards everything after it.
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

        // A reliable state message takes seq 1 and is dropped; it remains queued.
        let first_state =
            ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 7 });
        client_tx.send_control(&first_state).await.unwrap();
        assert_eq!(client_tx.pending_reliable_control_count(), 1);
        assert_eq!(client_tx.next_reliable_control_seq_for_test(), 2);

        let host_pump = Arc::clone(&host_tx);
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel::<ControlMessage>();
        let host_task = tokio::spawn(async move {
            loop {
                match host_pump.recv_event().await {
                    Ok(InboundMediaEvent::Control(msg)) => {
                        if event_tx.send(msg).is_err() {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });

        // 50 pure pointer-move batches must bypass the reliable stream entirely.
        for i in 0..50u32 {
            client_tx
                .send_control(&ControlMessage::InputBatch(vec![
                    InputEvent::MouseMoveAbsolute {
                        surface_id: 0,
                        norm_x: i as f32 / 100.0,
                        norm_y: 0.25,
                    },
                    InputEvent::MouseMoveRelative {
                        dx: i as i32,
                        dy: -1,
                    },
                ]))
                .await
                .unwrap();
        }
        assert_eq!(
            client_tx.pending_reliable_control_count(),
            1,
            "pure pointer moves must not enter the reliable queue"
        );
        assert_eq!(
            client_tx.next_reliable_control_seq_for_test(),
            2,
            "pure pointer moves must not consume reliable sequence numbers"
        );

        // The host receives all 50 pointer batches promptly even though reliable seq 1 is missing.
        let mut moves = 0usize;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while moves < 50 {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let msg = tokio::time::timeout(remaining, event_rx.recv())
                .await
                .expect("pointer moves must arrive while reliable seq 1 is still missing")
                .expect("event channel closed");
            match msg {
                ControlMessage::InputBatch(events) => {
                    assert!(events.iter().all(|event| matches!(
                        event,
                        InputEvent::MouseMoveAbsolute { .. } | InputEvent::MouseMoveRelative { .. }
                    )));
                    moves += 1;
                }
                other => panic!("unexpected event before reliable recovery: {other:?}"),
            }
        }

        // A non-empty relative-only batch is also latest-state-wins and stays off the reliable queue.
        let pure_relative =
            ControlMessage::InputBatch(vec![InputEvent::MouseMoveRelative { dx: 3, dy: 4 }]);
        client_tx.send_control(&pure_relative).await.unwrap();
        assert_eq!(client_tx.pending_reliable_control_count(), 1);
        assert_eq!(client_tx.next_reliable_control_seq_for_test(), 2);
        let got_relative = tokio::time::timeout(Duration::from_secs(2), event_rx.recv())
            .await
            .expect("relative-only pointer move must arrive promptly")
            .expect("event channel closed");
        assert_eq!(got_relative, pure_relative);

        // Mixed batches and empty batches stay strictly reliable.
        let mixed = ControlMessage::InputBatch(vec![
            InputEvent::MouseMoveAbsolute {
                surface_id: 0,
                norm_x: 0.5,
                norm_y: 0.5,
            },
            InputEvent::KeyboardKey {
                scancode: 0x1e,
                vk_code: 0x41,
                pressed: true,
                is_extended: false,
            },
        ]);
        let empty = ControlMessage::InputBatch(Vec::new());
        client_tx.send_control(&mixed).await.unwrap();
        client_tx.send_control(&empty).await.unwrap();
        assert_eq!(client_tx.pending_reliable_control_count(), 3);
        assert_eq!(
            client_tx.next_reliable_control_seq_for_test(),
            4,
            "mixed and empty batches consume reliable sequence numbers"
        );

        // Pumping the client retransmits seq 1; the host drains seq 1..=3 in order.
        let client_pump = Arc::clone(&client_tx);
        let client_task = tokio::spawn(async move {
            loop {
                let _ = client_pump.recv_event().await;
            }
        });
        let mut reliable_events = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while reliable_events.len() < 3 {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let msg = tokio::time::timeout(remaining, event_rx.recv())
                .await
                .expect("reliable messages must arrive after seq 1 retransmission")
                .expect("event channel closed");
            reliable_events.push(msg);
        }
        assert_eq!(reliable_events[0], first_state);
        assert_eq!(reliable_events[1], mixed);
        assert_eq!(reliable_events[2], empty);

        let drain_deadline = Instant::now() + Duration::from_secs(2);
        while client_tx.pending_reliable_control_count() != 0 && Instant::now() < drain_deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(client_tx.pending_reliable_control_count(), 0);
        host_task.abort();
        client_task.abort();
        proxy_task.abort();
    }

    #[tokio::test]
    async fn fed_receive_delivers_reliable_controls_in_order_once_and_clears_ack_queue() {
        let (sender, receiver) = direct_pair(0x0F01_0001);
        let sender_addr =
            SocketAddr::from(([127, 0, 0, 1], sender.socket().local_addr().unwrap().port()));
        receiver.set_direct_peer(sender_addr, TransportTier::LanDirect);
        let keyframe = |id: u16| {
            ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: id })
        };
        let track_of = |received: &FedReceive| match received {
            FedReceive::Event(InboundMediaEvent::Control(ControlMessage::VideoFeedback(
                VideoFeedback::RequestKeyframe { track_id },
            ))) => Some(*track_id),
            _ => None,
        };

        // Capture the 68 reliable datagrams (initial 1..=3 plus 4..=68) before the receiver
        // processes any of them so the Fed channel can be driven explicitly.
        for id in 1..=68u16 {
            sender.send_control(&keyframe(id)).await.unwrap();
        }
        let mut packets = Vec::new();
        let mut buf = [0u8; 4096];
        for _ in 0..68 {
            let (n, src) = tokio::time::timeout(
                Duration::from_secs(1),
                receiver.socket().recv_from(&mut buf),
            )
            .await
            .expect("capture reliable datagram")
            .unwrap();
            assert_eq!(normalize_socket_addr(src), sender_addr);
            packets.push(buf[..n].to_vec());
        }
        assert_eq!(sender.pending_reliable_control_count(), 68);

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let send_raw = |tx: &tokio::sync::mpsc::UnboundedSender<(bytes::Bytes, SocketAddr)>,
                        track_id: u16| {
            tx.send((
                bytes::Bytes::from(packets[track_id as usize - 1].clone()),
                sender_addr,
            ))
            .unwrap();
        };
        let mut delivered = Vec::new();

        // Input 2 -> 1: delivering 1 must also release the buffered 2 without needing another
        // datagram to arrive on the Fed channel.
        send_raw(&tx, 2);
        assert!(matches!(
            receiver.recv_fed_event(&mut rx).await.unwrap(),
            FedReceive::Idle
        ));
        send_raw(&tx, 1);
        let first = receiver.recv_fed_event(&mut rx).await.unwrap();
        delivered.push(track_of(&first).expect("first event is reliable control 1"));
        let second = receiver.recv_fed_event(&mut rx).await.unwrap();
        delivered.push(track_of(&second).expect("second event is reliable control 2"));
        assert_eq!(delivered, vec![1, 2]);

        // Append 3, then send duplicates which must be consumed without redelivery.
        send_raw(&tx, 3);
        let third = receiver.recv_fed_event(&mut rx).await.unwrap();
        delivered.push(track_of(&third).expect("third event is reliable control 3"));
        assert_eq!(delivered, vec![1, 2, 3]);
        // Wait for one RTO and let the sender retransmit; the first three retransmissions are
        // fresh ciphertexts (new packet_seq) for already-delivered reliable seq 1..=3. They must
        // pass the replay window and be deduplicated by the reliable receiver.
        tokio::time::sleep(Duration::from_millis(90)).await;
        sender.poll_maintenance().await.unwrap();
        for duplicate in 1..=8u16 {
            let (n, src) = tokio::time::timeout(
                Duration::from_secs(1),
                receiver.socket().recv_from(&mut buf),
            )
            .await
            .unwrap_or_else(|_| panic!("missing retransmission for reliable seq {duplicate}"))
            .unwrap();
            assert_eq!(normalize_socket_addr(src), sender_addr);
            if duplicate <= 3 {
                tx.send((bytes::Bytes::copy_from_slice(&buf[..n]), sender_addr))
                    .unwrap();
                assert!(
                    matches!(
                        receiver.recv_fed_event(&mut rx).await.unwrap(),
                        FedReceive::Idle
                    ),
                    "duplicate reliable control {duplicate} must not be delivered again"
                );
            }
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(20), receiver.recv_fed_event(&mut rx))
                .await
                .is_err(),
            "no event may be pending after duplicates"
        );

        // 64 out-of-order messages (5..=68) wait behind missing 4, filling the receive window.
        for track_id in (5..=68u16).rev() {
            send_raw(&tx, track_id);
            let received = receiver.recv_fed_event(&mut rx).await.unwrap();
            assert!(
                matches!(received, FedReceive::Idle),
                "out-of-order reliable control {track_id} must be buffered, not delivered"
            );
        }
        // Receiving 4 releases 4..=68 in order; every successor must come out of the ready queue
        // without another Fed datagram.
        send_raw(&tx, 4);
        let fourth = receiver.recv_fed_event(&mut rx).await.unwrap();
        delivered.push(track_of(&fourth).expect("released reliable control 4"));
        for expected in 5..=68u16 {
            let received = receiver.recv_fed_event(&mut rx).await.unwrap();
            let track_id = track_of(&received).unwrap_or_else(|| {
                panic!("expected reliable control {expected}, got {received:?}")
            });
            assert_eq!(track_id, expected);
            delivered.push(track_id);
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(20), receiver.recv_fed_event(&mut rx))
                .await
                .is_err(),
            "all reliable controls must be delivered exactly once"
        );
        assert_eq!(delivered, (1..=68u16).collect::<Vec<_>>());

        // Feed every ControlAck back to the sender; the final cumulative ACK drains the queue.
        let mut acks = Vec::new();
        loop {
            match tokio::time::timeout(
                Duration::from_millis(50),
                sender.socket().recv_from(&mut buf),
            )
            .await
            {
                Ok(Ok((n, src))) => acks.push((buf[..n].to_vec(), src)),
                _ => break,
            }
        }
        assert!(
            !acks.is_empty(),
            "receiver must have acknowledged reliable frames"
        );
        acks.reverse();
        for (ack, src) in acks {
            sender.handle_raw_datagram(&ack, src).await.unwrap();
        }
        assert_eq!(sender.pending_reliable_control_count(), 0);
    }

    #[tokio::test]
    async fn reliable_control_retransmits_under_continuous_inbound_traffic() {
        let (client_tx, host_tx) = direct_pair(0x0F01_0002);
        let client_addr = SocketAddr::from((
            [127, 0, 0, 1],
            client_tx.socket().local_addr().unwrap().port(),
        ));
        host_tx.set_direct_peer(client_addr, TransportTier::LanDirect);

        let keyframe =
            ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 9 });
        client_tx.send_control(&keyframe).await.unwrap();
        let mut dropped = [0u8; 4096];
        let (n, src) = tokio::time::timeout(
            Duration::from_secs(1),
            host_tx.socket().recv_from(&mut dropped),
        )
        .await
        .expect("initial reliable datagram")
        .unwrap();
        assert_eq!(normalize_socket_addr(src), client_addr);
        assert!(n > 0);
        assert_eq!(client_tx.pending_reliable_control_count(), 1);

        let host_ping = Arc::clone(&host_tx);
        let ping_task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_millis(10));
            ticker.tick().await;
            for n in 0..30u64 {
                ticker.tick().await;
                let _ = host_ping
                    .send_control(&ControlMessage::Ping { client_send_us: n })
                    .await;
            }
        });

        let client_pump = Arc::clone(&client_tx);
        let pings_seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pings_seen_pump = Arc::clone(&pings_seen);
        let client_task = tokio::spawn(async move {
            loop {
                match client_pump.recv_event().await {
                    Ok(InboundMediaEvent::Control(ControlMessage::Ping { .. })) => {
                        pings_seen_pump.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });

        let host_pump = Arc::clone(&host_tx);
        let (keyframe_tx, mut keyframe_rx) = tokio::sync::mpsc::unbounded_channel();
        let host_task = tokio::spawn(async move {
            loop {
                match host_pump.recv_event().await {
                    Ok(InboundMediaEvent::Control(ControlMessage::VideoFeedback(
                        VideoFeedback::RequestKeyframe { track_id },
                    ))) => {
                        let _ = keyframe_tx.send((track_id, Instant::now()));
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });

        let started = Instant::now();
        let (track_id, delivered_at) = tokio::time::timeout(
            Duration::from_millis(160),
            keyframe_rx.recv(),
        )
        .await
        .expect("retransmission must arrive within two initial RTOs while inbound traffic is busy")
        .expect("keyframe channel closed");
        assert_eq!(track_id, 9);
        assert!(delivered_at.duration_since(started) <= Duration::from_millis(160));
        assert!(
            pings_seen.load(Ordering::Relaxed) >= 2,
            "inbound Ping stream must be flowing while retransmission happens"
        );

        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            keyframe_rx.try_recv().is_err(),
            "application must receive the reliable keyframe only once"
        );
        assert_eq!(client_tx.pending_reliable_control_count(), 0);
        ping_task.abort();
        host_task.abort();
        client_task.abort();
    }

    #[tokio::test]
    async fn fed_session_maintains_retransmits_lease_and_failback_under_continuous_traffic() {
        let client_key = DeviceIdentity::generate();
        let host_key = DeviceIdentity::generate();
        let session_id = 0x0F01_0003;
        let client_sock = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
        let host_sock = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
        let client_addr =
            SocketAddr::from(([127, 0, 0, 1], client_sock.local_addr().unwrap().port()));
        let host_addr = SocketAddr::from(([127, 0, 0, 1], host_sock.local_addr().unwrap().port()));
        let c_cipher = Arc::new(
            SessionCipher::from_ecdh(&client_key, &host_key.public_bytes(), session_id, true)
                .unwrap(),
        );
        let h_cipher = Arc::new(
            SessionCipher::from_ecdh(&host_key, &client_key.public_bytes(), session_id, false)
                .unwrap(),
        );
        let client = Arc::new(HybridSessionTransport::new(
            client_sock,
            session_id,
            "client",
            c_cipher,
            1,
        ));
        let host = Arc::new(HybridSessionTransport::new(
            host_sock, session_id, "host", h_cipher, 1,
        ));
        client.set_direct_peer(host_addr, TransportTier::LanDirect);
        host.set_direct_peer(client_addr, TransportTier::LanDirect);

        let relay_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = relay_sock.local_addr().unwrap();
        let ticket = RelayAllocation {
            session_id,
            relay_udp_addr: relay_addr,
            relay_tls_addr: None,
            auth_token: [0x5A; 16],
            expires_in_secs: 5,
        };
        host.set_relay_ticket(ticket.clone());

        // The direct-LAN listener owns the shared socket read side and forwards raw datagrams to
        // the Fed channel; the session transport only uses `recv_fed_event`.
        let (fed_tx, mut fed_rx) =
            tokio::sync::mpsc::unbounded_channel::<(bytes::Bytes, SocketAddr)>();
        let pump_socket = Arc::clone(host.socket());
        let pump_tx = fed_tx.clone();
        let pump_task = tokio::spawn(async move {
            let mut buf = [0u8; 16 * 1024];
            loop {
                match pump_socket.recv_from(&mut buf).await {
                    Ok((n, src)) => {
                        if pump_tx
                            .send((bytes::Bytes::copy_from_slice(&buf[..n]), src))
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        let host_pings = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let host_pings_loop = Arc::clone(&host_pings);
        let (promoted_tx, mut promoted_rx) = tokio::sync::mpsc::unbounded_channel();
        let host_pump = Arc::clone(&host);
        let host_task = tokio::spawn(async move {
            loop {
                match host_pump.recv_fed_event(&mut fed_rx).await {
                    Ok(FedReceive::Event(InboundMediaEvent::Control(ControlMessage::Ping {
                        ..
                    }))) => {
                        host_pings_loop.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(FedReceive::Event(InboundMediaEvent::PathPromoted(path))) => {
                        let _ = promoted_tx.send(path);
                    }
                    Ok(FedReceive::Event(_)) | Ok(FedReceive::Idle) => {}
                    Ok(FedReceive::Closed) | Err(_) => break,
                }
            }
        });

        let stop_pings = Arc::new(AtomicBool::new(false));
        let ping_client = Arc::clone(&client);
        let stop_pings_loop = Arc::clone(&stop_pings);
        let ping_task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_millis(10));
            ticker.tick().await;
            let mut n = 0u64;
            while !stop_pings_loop.load(Ordering::Relaxed) {
                ticker.tick().await;
                if ping_client
                    .send_control(&ControlMessage::Ping { client_send_us: n })
                    .await
                    .is_err()
                {
                    break;
                }
                n += 1;
            }
        });
        let ping_deadline = Instant::now() + Duration::from_secs(1);
        while host_pings.load(Ordering::Relaxed) < 2 {
            assert!(
                Instant::now() < ping_deadline,
                "inbound Ping stream did not start"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Drop the first reliable keyframe while the 10 ms Ping stream is running; the next
        // reliable command does not exist, so only maintenance can retransmit it.
        let keyframe =
            ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 77 });
        let started = Instant::now();
        host.send_control(&keyframe).await.unwrap();
        let mut drop_buf = [0u8; 4096];
        let (n, src) = tokio::time::timeout(
            Duration::from_secs(1),
            client.socket().recv_from(&mut drop_buf),
        )
        .await
        .expect("initial reliable keyframe datagram")
        .unwrap();
        assert_eq!(normalize_socket_addr(src), host_addr);
        assert!(n > 0);
        assert_eq!(host.pending_reliable_control_count(), 1);

        let (keyframe_tx, mut keyframe_rx) = tokio::sync::mpsc::unbounded_channel();
        let client_pump = Arc::clone(&client);
        let client_task = tokio::spawn(async move {
            loop {
                match client_pump.recv_event().await {
                    Ok(InboundMediaEvent::Control(ControlMessage::VideoFeedback(
                        VideoFeedback::RequestKeyframe { track_id },
                    ))) => {
                        let _ = keyframe_tx.send((track_id, Instant::now()));
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });
        let (track_id, delivered_at) =
            tokio::time::timeout(Duration::from_millis(160), keyframe_rx.recv())
                .await
                .expect(
                    "Fed receive must retransmit within two initial RTOs under continuous traffic",
                )
                .expect("keyframe channel closed");
        assert_eq!(track_id, 77);
        assert!(delivered_at.duration_since(started) <= Duration::from_millis(160));
        assert!(host_pings.load(Ordering::Relaxed) >= 2);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            keyframe_rx.try_recv().is_err(),
            "Fed application must receive the retransmitted keyframe only once"
        );
        let ack_deadline = Instant::now() + Duration::from_secs(1);
        while host.pending_reliable_control_count() != 0 && Instant::now() < ack_deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(host.pending_reliable_control_count(), 0);

        // Simulate two near-expiry intervals (3 s each, covering more than the 5 s ticket TTL).
        // Each time the busy Fed loop must send a keepalive and refresh the relay ticket.
        for cycle in 0..2 {
            let pings_before = host_pings.load(Ordering::Relaxed);
            host.backdate_relay_ticket_for_test(Duration::from_secs(3));
            host.backdate_relay_keepalive_for_test(Duration::from_secs(2));
            let mut relay_buf = [0u8; 512];
            let (n, src) = tokio::time::timeout(
                Duration::from_millis(500),
                relay_sock.recv_from(&mut relay_buf),
            )
            .await
            .unwrap_or_else(|_| {
                panic!("cycle {cycle}: keepalive not sent while inbound traffic is busy")
            })
            .unwrap();
            assert_eq!(normalize_socket_addr(src), host_addr);
            assert_eq!(
                WireHeader::decode(&relay_buf[..n]).unwrap().channel,
                ChannelKind::RelayEnvelope
            );
            match decode_bincode::<RelayControlPacket>(&relay_buf[WireHeader::LEN..n]).unwrap() {
                RelayControlPacket::BindSession {
                    session_id: sid,
                    auth_token,
                    ..
                } => {
                    assert_eq!(sid, session_id);
                    assert_eq!(auth_token, ticket.auth_token);
                }
                other => panic!("expected BindSession keepalive, got {other:?}"),
            }
            assert!(
                host.relay_ticket_refreshed_elapsed_for_test().unwrap() < Duration::from_secs(1),
                "cycle {cycle}: keepalive must refresh the relay ticket"
            );
            assert!(host.relay_ticket_is_valid_for_test());
            let stream_deadline = Instant::now() + Duration::from_millis(100);
            while host_pings.load(Ordering::Relaxed) <= pings_before
                && Instant::now() < stream_deadline
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(
                host_pings.load(Ordering::Relaxed) > pings_before,
                "cycle {cycle}: inbound stream must remain active during renewal"
            );
        }

        // Direct link becomes silent: maintenance must fail back to the still-valid relay ticket.
        stop_pings.store(true, Ordering::Relaxed);
        ping_task.abort();
        let _ = ping_task.await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        let pings_before_quiet = host_pings.load(Ordering::Relaxed);
        host.set_direct_failback_timeout(Duration::from_millis(50));
        host.backdate_inbound_activity_for_test(Duration::from_secs(10));
        let path = tokio::time::timeout(Duration::from_millis(500), promoted_rx.recv())
            .await
            .expect("direct-path silence must fail back to relay while Fed loop is running")
            .expect("path channel closed");
        assert_eq!(path.tier, TransportTier::RelayUdp);
        assert!(path.is_relayed);
        assert_eq!(path.remote_addr, normalize_socket_addr(relay_addr));
        assert_eq!(host.active_path().unwrap().tier, TransportTier::RelayUdp);
        assert_eq!(host_pings.load(Ordering::Relaxed), pings_before_quiet);
        let mut failback_buf = [0u8; 512];
        let (n, _) = tokio::time::timeout(
            Duration::from_millis(500),
            relay_sock.recv_from(&mut failback_buf),
        )
        .await
        .expect("failback must send a BindSession to the UDP relay")
        .unwrap();
        assert_eq!(
            WireHeader::decode(&failback_buf[..n]).unwrap().channel,
            ChannelKind::RelayEnvelope
        );

        // Disconnecting the Fed session leaves no background maintenance task holding the
        // transport alive.
        pump_task.abort();
        let _ = pump_task.await;
        drop(fed_tx);
        let host_result = tokio::time::timeout(Duration::from_millis(500), host_task)
            .await
            .expect("Fed session loop must exit when its channel closes");
        assert!(host_result.is_ok(), "Fed session loop should exit cleanly");
        assert_eq!(
            Arc::strong_count(&host),
            1,
            "disconnect must not leave a maintenance task holding the transport"
        );
        client_task.abort();
        let _ = client_task.await;
    }

    #[tokio::test]
    async fn s01_disconnect_aborts_tcp_relay_and_leaves_zero_maintenance_tasks() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let client_key = DeviceIdentity::generate();
        let host_key = DeviceIdentity::generate();
        let session_id = 0x0F01_0099;
        let client_sock = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
        let cipher = Arc::new(
            SessionCipher::from_ecdh(&client_key, &host_key.public_bytes(), session_id, true)
                .unwrap(),
        );
        let transport = Arc::new(HybridSessionTransport::new(
            client_sock,
            session_id,
            "s01-client",
            cipher,
            1,
        ));

        // Before TCP relay is attached, the transport owns zero background tasks; maintenance runs
        // inline inside recv_event / recv_fed_event rather than in a detached background task.
        assert_eq!(transport.tcp_task_count(), 0);
        assert_eq!(Arc::strong_count(&transport), 1);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_tcp_addr = listener.local_addr().unwrap();
        let auth_token = [0x42; 16];
        let server_task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let bind_len = stream.read_u16().await.unwrap() as usize;
            let mut bind_buf = vec![0u8; bind_len];
            stream.read_exact(&mut bind_buf).await.unwrap();
            let ack = make_bind_ack(session_id, true);
            stream.write_u16(ack.len() as u16).await.unwrap();
            stream.write_all(&ack).await.unwrap();
            stream.flush().await.unwrap();
            // Wait until the client disconnects and aborts both TCP relay reader/writer tasks.
            let mut eof_buf = [0u8; 16];
            stream.read(&mut eof_buf).await.unwrap()
        });

        let ticket = RelayAllocation {
            session_id,
            relay_udp_addr: SocketAddr::from(([127, 0, 0, 1], 1)),
            relay_tls_addr: Some(relay_tcp_addr),
            auth_token,
            expires_in_secs: 60,
        };
        transport.connect_tcp_relay(&ticket).await.unwrap();
        assert_eq!(
            transport.tcp_task_count(),
            2,
            "TCP relay spawns exactly reader and writer tasks while connected"
        );

        let (fed_tx, mut fed_rx) =
            tokio::sync::mpsc::unbounded_channel::<(bytes::Bytes, SocketAddr)>();
        let driver_transport = Arc::clone(&transport);
        let driver = tokio::spawn(async move {
            loop {
                match driver_transport.recv_fed_event(&mut fed_rx).await {
                    Ok(FedReceive::Closed) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });

        // Closing the Fed channel terminates the receive/maintenance driver cleanly.
        drop(fed_tx);
        tokio::time::timeout(Duration::from_millis(500), driver)
            .await
            .expect("Fed receive driver must exit promptly on disconnect")
            .expect("Fed receive driver should not panic");
        assert_eq!(
            Arc::strong_count(&transport),
            1,
            "no detached maintenance task may retain the transport after disconnect"
        );

        // Dropping the transport aborts the TCP relay tasks immediately, closing the TCP stream.
        drop(transport);
        let bytes_read = tokio::time::timeout(Duration::from_millis(500), server_task)
            .await
            .expect("dropping transport must abort TCP relay tasks and close the socket")
            .expect("relay mock task should exit cleanly");
        assert_eq!(
            bytes_read, 0,
            "server must observe clean EOF after teardown"
        );
    }

    #[tokio::test]
    async fn relay_ticket_refreshes_on_bind_ack_and_keepalive_but_expired_ticket_is_not_revived() {
        let client_key = DeviceIdentity::generate();
        let host_key = DeviceIdentity::generate();
        let session_id = 0x2020_1200;
        let sock = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
        let cipher = Arc::new(
            SessionCipher::from_ecdh(&client_key, &host_key.public_bytes(), session_id, true)
                .unwrap(),
        );
        let relay_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = relay_sock.local_addr().unwrap();
        let tx = HybridSessionTransport::new(sock, session_id, "client", cipher, 1);
        let ticket = RelayAllocation {
            session_id,
            relay_udp_addr: relay_addr,
            relay_tls_addr: None,
            auth_token: [0x5A; 16],
            expires_in_secs: 5,
        };
        tx.set_relay_ticket(ticket.clone());
        assert!(tx.relay_ticket_is_valid_for_test());

        // A matching UDP BindAck refreshes the stored ticket timestamp.
        tx.backdate_relay_ticket_for_test(Duration::from_secs(4));
        assert!(tx.relay_ticket_refreshed_elapsed_for_test().unwrap() >= Duration::from_secs(3));
        let bind_ack = make_bind_ack(session_id, true);
        let ev = tx.handle_raw_datagram(&bind_ack, relay_addr).await.unwrap();
        assert!(ev.is_none());
        assert!(tx.relay_bound_ack());
        assert!(tx.relay_peer_bound());
        assert!(
            tx.relay_ticket_refreshed_elapsed_for_test().unwrap() < Duration::from_secs(1),
            "matching BindAck must refresh relay ticket timestamp"
        );
        assert!(tx.relay_ticket_is_valid_for_test());

        // A BindAck for another session must not refresh or touch the stored ticket.
        tx.backdate_relay_ticket_for_test(Duration::from_secs(4));
        let wrong_ack = make_bind_ack(session_id.wrapping_add(1), false);
        assert!(
            tx.handle_raw_datagram(&wrong_ack, relay_addr)
                .await
                .unwrap()
                .is_none()
        );
        assert!(tx.relay_ticket_refreshed_elapsed_for_test().unwrap() >= Duration::from_secs(3));

        // An already-expired ticket must not be revived by a late BindAck.
        tx.backdate_relay_ticket_for_test(Duration::from_secs(10));
        assert!(!tx.relay_ticket_is_valid_for_test());
        assert!(
            tx.handle_raw_datagram(&bind_ack, relay_addr)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            !tx.relay_ticket_is_valid_for_test(),
            "expired relay ticket must not be revived by a late BindAck"
        );
        assert!(tx.relay_ticket_refreshed_elapsed_for_test().unwrap() >= Duration::from_secs(9));

        // A successfully sent periodic BindSession keepalive refreshes a still-valid ticket.
        tx.set_relay_ticket(ticket.clone());
        tx.backdate_relay_ticket_for_test(Duration::from_secs(4));
        tx.backdate_relay_keepalive_for_test(Duration::from_secs(30));
        assert!(tx.poll_maintenance().await.unwrap().is_none());
        assert!(
            tx.relay_ticket_refreshed_elapsed_for_test().unwrap() < Duration::from_secs(1),
            "successfully sent keepalive must refresh relay ticket timestamp"
        );
        assert!(tx.relay_ticket_is_valid_for_test());

        let mut buf = [0u8; 512];
        let (n, _) = tokio::time::timeout(Duration::from_secs(1), relay_sock.recv_from(&mut buf))
            .await
            .expect("keepalive datagram must reach the relay")
            .unwrap();
        let hdr = WireHeader::decode(&buf[..n]).unwrap();
        assert_eq!(hdr.channel, ChannelKind::RelayEnvelope);
        match decode_bincode::<RelayControlPacket>(&buf[WireHeader::LEN..n]).unwrap() {
            RelayControlPacket::BindSession {
                session_id: sid,
                auth_token,
                ..
            } => {
                assert_eq!(sid, session_id);
                assert_eq!(auth_token, ticket.auth_token);
            }
            other => panic!("expected BindSession, got {other:?}"),
        }

        // An expired ticket causes poll_maintenance to return early without sending a keepalive.
        tx.backdate_relay_ticket_for_test(Duration::from_secs(10));
        tx.backdate_relay_keepalive_for_test(Duration::from_secs(30));
        assert!(tx.poll_maintenance().await.unwrap().is_none());
        assert!(!tx.relay_ticket_is_valid_for_test());
        assert!(tx.relay_ticket_refreshed_elapsed_for_test().unwrap() >= Duration::from_secs(9));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), relay_sock.recv_from(&mut buf))
                .await
                .is_err(),
            "expired ticket must not trigger keepalives"
        );
    }

    #[tokio::test]
    async fn tcp_relay_bind_ack_refreshes_stored_ticket() {
        let client_key = DeviceIdentity::generate();
        let host_key = DeviceIdentity::generate();
        let session_id = 0x7878_4433;
        let sock = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
        let cipher = Arc::new(
            SessionCipher::from_ecdh(&client_key, &host_key.public_bytes(), session_id, true)
                .unwrap(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tls_addr = listener.local_addr().unwrap();
        let ticket = RelayAllocation {
            session_id,
            relay_udp_addr: "127.0.0.1:29999".parse().unwrap(),
            relay_tls_addr: Some(tls_addr),
            auth_token: [0x33; 16],
            expires_in_secs: 5,
        };
        let tx = Arc::new(HybridSessionTransport::new(
            sock, session_id, "client", cipher, 1,
        ));

        let server_tx = Arc::clone(&tx);
        let server_task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let len = stream.read_u16().await.unwrap() as usize;
            let mut bind = vec![0u8; len];
            stream.read_exact(&mut bind).await.unwrap();
            // Backdate the ticket to nearly expired just before the BindAck arrives.
            server_tx.backdate_relay_ticket_for_test(Duration::from_millis(4500));
            let ack = make_bind_ack(session_id, true);
            stream.write_u16(ack.len() as u16).await.unwrap();
            stream.write_all(&ack).await.unwrap();
            stream.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        let path = tx.connect_tcp_relay(&ticket).await.unwrap();
        assert_eq!(path.tier, TransportTier::RelayTls443);
        assert!(tx.relay_bound_ack());
        assert!(tx.relay_peer_bound());
        let elapsed = tx
            .relay_ticket_refreshed_elapsed_for_test()
            .expect("ticket stored");
        assert!(
            elapsed < Duration::from_secs(1),
            "TCP BindAck must refresh relay ticket timestamp (elapsed={elapsed:?})"
        );
        assert!(tx.relay_ticket_is_valid_for_test());
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn large_paced_control_message_is_fragmented_and_reassembled() {
        let (client_tx, host_tx) = direct_pair(5151);

        // ~280 KiB plain text -> ~244 fragments, crossing multiple 32-fragment pacing batches.
        let text = "PrismaDesk paced clipboard payload ".repeat(8000);
        let msg = ControlMessage::Clipboard(prismadesk_proto::ClipboardPayload::PlainText(text));
        let expected = msg.clone();
        let encoded_len = prismadesk_proto::encode_bincode(&msg).unwrap().len();
        assert!(
            encoded_len > 200_000,
            "test payload must span many fragments, got {encoded_len}"
        );

        let sender = Arc::clone(&client_tx);
        let send_task = tokio::spawn(async move { sender.send_control(&msg).await.unwrap() });

        let ev = tokio::time::timeout(Duration::from_secs(10), host_tx.recv_event())
            .await
            .expect("paced fragmented control message must reassemble within 10s")
            .expect("recv_event");
        send_task.await.unwrap();
        match ev {
            InboundMediaEvent::Control(decoded) => assert_eq!(decoded, expected),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    /// Builds a `ControlMessage::Clipboard(PlainText)` whose bincode encoding is exactly
    /// `target_len` bytes, adjusting the string length for the bincode length prefix.
    fn clipboard_message_with_encoded_len(target_len: usize) -> ControlMessage {
        let empty = ControlMessage::Clipboard(ClipboardPayload::PlainText(String::new()));
        let base = encode_bincode(&empty).unwrap().len();
        let mut text_len = target_len.saturating_sub(base);
        for _ in 0..8 {
            let msg = ControlMessage::Clipboard(ClipboardPayload::PlainText("a".repeat(text_len)));
            let len = encode_bincode(&msg).unwrap().len();
            if len == target_len {
                return msg;
            }
            if len < target_len {
                text_len += target_len - len;
            } else {
                text_len -= len - target_len;
            }
        }
        panic!("could not construct a clipboard message with encoded length {target_len}");
    }

    #[tokio::test]
    async fn oversized_reliable_control_is_rejected_without_sequence_gap_and_next_state_delivered()
    {
        let (client_tx, host_tx) = direct_pair(0x1111_2222);

        // Raw 8 MiB text already exceeds MAX_FRAGMENTED_MESSAGE_BYTES once the bincode envelope
        // and reliable header are added.
        let oversized = ControlMessage::Clipboard(ClipboardPayload::PlainText(
            "x".repeat(MAX_FRAGMENTED_MESSAGE_BYTES),
        ));
        let err = client_tx
            .send_control(&oversized)
            .await
            .expect_err("oversized reliable control must be rejected");
        assert!(
            matches!(err, NetError::Protocol(_)),
            "unexpected error: {err:?}"
        );
        assert_eq!(
            client_tx.pending_reliable_control_count(),
            0,
            "rejected message must not enter the reliable queue"
        );
        assert_eq!(
            client_tx.next_reliable_control_seq_for_test(),
            1,
            "rejected message must not consume a reliable sequence number"
        );

        // Keep the sender pumped so ACKs are processed, then send two normal state messages:
        // they must arrive in order as seq 1 and seq 2 with no permanent hole.
        let client_pump = Arc::clone(&client_tx);
        let client_task = tokio::spawn(async move {
            loop {
                let _ = client_pump.recv_event().await;
            }
        });

        let first = ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 1 });
        let second = ControlMessage::AudioConfig {
            enabled: true,
            codec: prismadesk_proto::AudioCodec::PcmI16Lossless,
            sample_rate_hz: 48_000,
            channels: 2,
        };
        client_tx.send_control(&first).await.unwrap();
        let ev1 = tokio::time::timeout(Duration::from_secs(2), host_tx.recv_event())
            .await
            .expect("first state message after rejected oversized message must arrive")
            .unwrap();
        match ev1 {
            InboundMediaEvent::Control(msg) => assert_eq!(msg, first),
            other => panic!("unexpected event: {other:?}"),
        }
        client_tx.send_control(&second).await.unwrap();
        let ev2 = tokio::time::timeout(Duration::from_secs(2), host_tx.recv_event())
            .await
            .expect("second state message must arrive in order")
            .unwrap();
        match ev2 {
            InboundMediaEvent::Control(msg) => assert_eq!(msg, second),
            other => panic!("unexpected event: {other:?}"),
        }
        let drain_deadline = Instant::now() + Duration::from_secs(2);
        while client_tx.pending_reliable_control_count() != 0 && Instant::now() < drain_deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(client_tx.pending_reliable_control_count(), 0);
        assert_eq!(client_tx.next_reliable_control_seq_for_test(), 3);
        client_task.abort();
    }

    #[tokio::test]
    async fn reliable_control_size_boundary_rejects_without_sequence_gap() {
        // The worst-case header bound really covers bincode's maximum u32 varints.
        let worst_header = encode_bincode(&prismadesk_proto::ReliableControlHeader {
            reliable_seq: u32::MAX,
            cumulative_ack: u32::MAX,
        })
        .unwrap();
        assert!(worst_header.len() <= RELIABLE_CONTROL_HEADER_MAX_LEN);

        let make_transport = |session_id: u64| {
            let client_key = DeviceIdentity::generate();
            let host_key = DeviceIdentity::generate();
            let sock = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
            let cipher = Arc::new(
                SessionCipher::from_ecdh(&client_key, &host_key.public_bytes(), session_id, true)
                    .unwrap(),
            );
            HybridSessionTransport::new(sock, session_id, "client", cipher, 1)
        };

        // Exact upper boundary accepted: encoded payload + worst-case header == 8 MiB.
        let tx = make_transport(0x1001);
        let at_limit = clipboard_message_with_encoded_len(
            MAX_FRAGMENTED_MESSAGE_BYTES - RELIABLE_CONTROL_HEADER_MAX_LEN,
        );
        let err = tx.send_control(&at_limit).await.unwrap_err();
        assert!(
            matches!(err, NetError::NoActiveTransportPath),
            "boundary-sized message must pass validation and fail only on the missing path: {err:?}"
        );
        assert_eq!(tx.pending_reliable_control_count(), 1);
        assert_eq!(tx.next_reliable_control_seq_for_test(), 2);

        // One byte over the boundary is rejected before allocating a sequence number.
        let tx = make_transport(0x1002);
        let over_limit = clipboard_message_with_encoded_len(
            MAX_FRAGMENTED_MESSAGE_BYTES - RELIABLE_CONTROL_HEADER_MAX_LEN + 1,
        );
        let err = tx.send_control(&over_limit).await.unwrap_err();
        assert!(matches!(err, NetError::Protocol(ref m) if m.contains("too large")));
        assert_eq!(tx.pending_reliable_control_count(), 0);
        assert_eq!(tx.next_reliable_control_seq_for_test(), 1);
        // A following normal message still takes seq 1 (the rejection created no gap).
        let normal = ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 3 });
        assert!(matches!(
            tx.send_control(&normal).await.unwrap_err(),
            NetError::NoActiveTransportPath
        ));
        assert_eq!(tx.pending_reliable_control_count(), 1);
        assert_eq!(tx.next_reliable_control_seq_for_test(), 2);
    }

    #[tokio::test]
    async fn reliable_control_queue_count_limit_rejects_without_gap_and_recovers_after_ack() {
        let (client_tx, host_tx) = direct_pair(0x2001);
        let mut sent = Vec::new();
        for i in 0..MAX_PENDING_RELIABLE_CONTROL_MESSAGES {
            let msg = ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe {
                track_id: i as u16,
            });
            client_tx.send_control(&msg).await.unwrap();
            sent.push(msg);
        }
        assert_eq!(
            client_tx.pending_reliable_control_count(),
            MAX_PENDING_RELIABLE_CONTROL_MESSAGES
        );
        assert_eq!(
            client_tx.next_reliable_control_seq_for_test(),
            MAX_PENDING_RELIABLE_CONTROL_MESSAGES as u32 + 1
        );

        let extra =
            ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 9999 });
        let err = client_tx
            .send_control(&extra)
            .await
            .expect_err("full reliable queue must reject new messages");
        assert!(
            matches!(err, NetError::Protocol(ref m) if m.contains("reliable control queue full")),
            "unexpected error: {err:?}"
        );
        assert_eq!(
            client_tx.pending_reliable_control_count(),
            MAX_PENDING_RELIABLE_CONTROL_MESSAGES,
            "rejected message must not enter the queue"
        );
        assert_eq!(
            client_tx.next_reliable_control_seq_for_test(),
            MAX_PENDING_RELIABLE_CONTROL_MESSAGES as u32 + 1,
            "rejected message must not consume a reliable sequence number"
        );

        // Pump both ends so the host receives and ACKs the 256 queued messages in order.
        let host_pump = Arc::clone(&host_tx);
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel::<ControlMessage>();
        let host_task = tokio::spawn(async move {
            loop {
                match host_pump.recv_event().await {
                    Ok(InboundMediaEvent::Control(msg)) => {
                        if event_tx.send(msg).is_err() {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });
        let client_pump = Arc::clone(&client_tx);
        let client_task = tokio::spawn(async move {
            loop {
                let _ = client_pump.recv_event().await;
            }
        });
        for (expected_idx, expected) in sent.iter().enumerate() {
            let msg = tokio::time::timeout(Duration::from_secs(3), event_rx.recv())
                .await
                .unwrap_or_else(|_| panic!("message {expected_idx} was not delivered"))
                .expect("event channel closed");
            assert_eq!(&msg, expected);
        }
        let drain_deadline = Instant::now() + Duration::from_secs(3);
        while client_tx.pending_reliable_control_count() != 0 && Instant::now() < drain_deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(client_tx.pending_reliable_control_count(), 0);

        // After ACKs free the queue, a new message is accepted and delivered as the next seq.
        let after =
            ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 4242 });
        client_tx.send_control(&after).await.unwrap();
        let msg = tokio::time::timeout(Duration::from_secs(2), event_rx.recv())
            .await
            .expect("post-ACK message must be delivered")
            .expect("event channel closed");
        assert_eq!(msg, after);
        assert_eq!(
            client_tx.next_reliable_control_seq_for_test(),
            MAX_PENDING_RELIABLE_CONTROL_MESSAGES as u32 + 2
        );
        host_task.abort();
        client_task.abort();
    }

    #[tokio::test]
    async fn reliable_control_queue_byte_limit_rejects_without_gap_and_ack_frees_space() {
        let client_key = DeviceIdentity::generate();
        let host_key = DeviceIdentity::generate();
        let session_id = 0x2002;
        let sock = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
        let c_cipher = Arc::new(
            SessionCipher::from_ecdh(&client_key, &host_key.public_bytes(), session_id, true)
                .unwrap(),
        );
        let h_cipher =
            SessionCipher::from_ecdh(&host_key, &client_key.public_bytes(), session_id, false)
                .unwrap();
        let tx = HybridSessionTransport::new(sock, session_id, "client", c_cipher, 1);

        // ~6 MiB encoded each: two fit in the 16 MiB queue byte budget, a third does not.
        let big_msg =
            ControlMessage::Clipboard(ClipboardPayload::PlainText("b".repeat(6 * 1024 * 1024)));
        for _ in 0..2 {
            assert!(matches!(
                tx.send_control(&big_msg).await.unwrap_err(),
                NetError::NoActiveTransportPath
            ));
        }
        assert_eq!(tx.pending_reliable_control_count(), 2);
        assert_eq!(tx.next_reliable_control_seq_for_test(), 3);

        let err = tx
            .send_control(&big_msg)
            .await
            .expect_err("byte budget overflow must reject the message");
        assert!(
            matches!(err, NetError::Protocol(ref m) if m.contains("reliable control queue full")),
            "unexpected error: {err:?}"
        );
        assert_eq!(tx.pending_reliable_control_count(), 2);
        assert_eq!(tx.next_reliable_control_seq_for_test(), 3);

        // Acknowledge seq 1 with a valid host-sealed ControlAckPacket: space is freed without
        // touching the sequence counter, and a new normal message takes seq 3.
        let ack = ControlAckPacket {
            ack_seq: 1,
            selective_bitmap: 0,
        };
        let ack_body = encode_bincode(&ack).unwrap();
        let ack_hdr = WireHeader::new(
            ChannelKind::Control,
            WireHeader::FLAG_ENCRYPTED | WireHeader::FLAG_CONTROL_ACK,
            session_id,
            1,
            0,
        );
        let sealed = h_cipher.seal_datagram(ack_hdr, &ack_body).unwrap();
        tx.handle_raw_datagram(&sealed, "127.0.0.1:20000".parse().unwrap())
            .await
            .unwrap();
        assert_eq!(tx.pending_reliable_control_count(), 1);
        assert_eq!(tx.next_reliable_control_seq_for_test(), 3);

        let small = ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 55 });
        assert!(matches!(
            tx.send_control(&small).await.unwrap_err(),
            NetError::NoActiveTransportPath
        ));
        assert_eq!(tx.pending_reliable_control_count(), 2);
        assert_eq!(tx.next_reliable_control_seq_for_test(), 4);
    }

    #[tokio::test]
    async fn ping_pong_stay_immediate_while_large_reliable_message_is_pending() {
        let client_key = DeviceIdentity::generate();
        let host_key = DeviceIdentity::generate();
        let session_id = 0x3001;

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
            host_sock, session_id, "host", h_cipher, 1,
        ));
        client_tx.set_direct_peer(proxy_addr, TransportTier::LanDirect);
        host_tx.set_direct_peer(proxy_addr, TransportTier::LanDirect);

        // The proxy drops fragmented (large) datagrams while `drop_large` is set, forwarding
        // only small datagrams such as Ping/Pong.
        let drop_large = Arc::new(AtomicBool::new(true));
        let proxy_drop = Arc::clone(&drop_large);
        let proxy_task = tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            loop {
                let Ok((n, src)) = proxy_sock.recv_from(&mut buf).await else {
                    break;
                };
                let dst = if src == client_addr {
                    host_addr
                } else {
                    client_addr
                };
                if n > 800 && proxy_drop.load(Ordering::Acquire) {
                    continue;
                }
                let _ = proxy_sock.send_to(&buf[..n], dst).await;
            }
        });

        // Queue a large reliable clipboard message (~200 KiB -> ~180 fragments); every fragment
        // is dropped, so it stays pending and keeps retransmitting.
        let text = "PrismaDesk large pending clipboard payload ".repeat(5000);
        let expected_text = text.clone();
        let large_msg = ControlMessage::Clipboard(ClipboardPayload::PlainText(text));
        client_tx.send_control(&large_msg).await.unwrap();
        assert_eq!(client_tx.pending_reliable_control_count(), 1);
        assert_eq!(client_tx.next_reliable_control_seq_for_test(), 2);

        // Pump both peer receive loops and collect decoded Control events.
        let host_pump = Arc::clone(&host_tx);
        let (host_event_tx, mut host_event_rx) =
            tokio::sync::mpsc::unbounded_channel::<ControlMessage>();
        let host_task = tokio::spawn(async move {
            loop {
                match host_pump.recv_event().await {
                    Ok(InboundMediaEvent::Control(msg)) => {
                        if host_event_tx.send(msg).is_err() {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });
        let client_pump = Arc::clone(&client_tx);
        let (client_event_tx, mut client_event_rx) =
            tokio::sync::mpsc::unbounded_channel::<ControlMessage>();
        let client_task = tokio::spawn(async move {
            loop {
                match client_pump.recv_event().await {
                    Ok(InboundMediaEvent::Control(msg)) => {
                        if client_event_tx.send(msg).is_err() {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });

        // Ping must reach the host immediately despite the pending large reliable message.
        let ping = ControlMessage::Ping {
            client_send_us: 123_456,
        };
        let ping_started = Instant::now();
        client_tx.send_control(&ping).await.unwrap();
        let got_ping = tokio::time::timeout(Duration::from_millis(500), host_event_rx.recv())
            .await
            .expect("Ping must not be blocked by the pending large reliable message")
            .expect("host event channel closed");
        assert_eq!(got_ping, ping);
        assert!(ping_started.elapsed() < Duration::from_millis(500));

        // The Pong reply must come back immediately and consume no reliable sequence number.
        let pong = ControlMessage::Pong {
            client_send_us: 123_456,
            host_recv_us: 999,
        };
        host_tx.send_control(&pong).await.unwrap();
        let got_pong = tokio::time::timeout(Duration::from_millis(500), client_event_rx.recv())
            .await
            .expect("Pong must not be blocked by the pending large reliable message")
            .expect("client event channel closed");
        assert_eq!(got_pong, pong);
        assert_eq!(client_tx.pending_reliable_control_count(), 1);
        assert_eq!(
            client_tx.next_reliable_control_seq_for_test(),
            2,
            "Ping/Pong must bypass the reliable queue and sequence space"
        );

        // Let the large message through: the next whole-message retransmission must reassemble
        // and be acknowledged.
        drop_large.store(false, Ordering::Release);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut got_large = None;
        while got_large.is_none() && tokio::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, host_event_rx.recv()).await {
                Ok(Some(ControlMessage::Clipboard(ClipboardPayload::PlainText(got_text)))) => {
                    got_large = Some(got_text)
                }
                Ok(Some(other)) => {
                    panic!("unexpected control message while waiting for clipboard: {other:?}")
                }
                Ok(None) | Err(_) => break,
            }
        }
        assert_eq!(
            got_large.expect("large clipboard must deliver once fragments flow"),
            expected_text
        );
        let drain_deadline = Instant::now() + Duration::from_secs(3);
        while client_tx.pending_reliable_control_count() != 0 && Instant::now() < drain_deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(client_tx.pending_reliable_control_count(), 0);
        assert_eq!(client_tx.next_reliable_control_seq_for_test(), 2);
        host_task.abort();
        client_task.abort();
        proxy_task.abort();
    }

    #[tokio::test]
    async fn fragmented_reassembly_refreshes_and_scales_timeout_before_expiry() {
        let client_key = DeviceIdentity::generate();
        let host_key = DeviceIdentity::generate();
        let sock = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
        let cipher = Arc::new(
            SessionCipher::from_ecdh(&client_key, &host_key.public_bytes(), 0x4001, true).unwrap(),
        );
        let tx = HybridSessionTransport::new(sock, 0x4001, "client", cipher, 1);
        let fragment = |message_id: u32, index: u16, count: u16, fill: u8, len: usize| {
            let mut v = Vec::with_capacity(8 + len);
            v.extend_from_slice(&message_id.to_be_bytes());
            v.extend_from_slice(&index.to_be_bytes());
            v.extend_from_slice(&count.to_be_bytes());
            v.extend(std::iter::repeat_n(fill, len));
            v
        };
        tx.set_reassembly_timeout_base_for_test(Duration::from_millis(50));

        // (a) Refresh: a 3-fragment message times out after 50 ms + 6 ms = 56 ms. Fragments
        // arrive 35 ms apart, so the ~70 ms span exceeds the timeout unless each one refreshes
        // the message's last-update time.
        let f10 = fragment(1, 0, 3, b'a', 8);
        let f11 = fragment(1, 1, 3, b'b', 8);
        let f12 = fragment(1, 2, 3, b'c', 8);
        assert!(
            tx.accept_fragment_for_test(ChannelKind::Control, &f10)
                .is_none()
        );
        tokio::time::sleep(Duration::from_millis(35)).await;
        assert!(
            tx.accept_fragment_for_test(ChannelKind::Control, &f11)
                .is_none()
        );
        tokio::time::sleep(Duration::from_millis(35)).await;
        let body = tx
            .accept_fragment_for_test(ChannelKind::Control, &f12)
            .expect(
                "refreshing per fragment must keep slow reassembly alive past the base timeout",
            );
        let mut expected = vec![b'a'; 8];
        expected.extend_from_slice(&[b'b'; 8]);
        expected.extend_from_slice(&[b'c'; 8]);
        assert_eq!(&body[..], &expected[..]);

        // (b) Size scaling: a 200-fragment message gets 50 ms + 400 ms = 450 ms. A 120 ms gap
        // exceeds the base timeout but stays within the scaled one.
        let count: u16 = 200;
        assert!(
            tx.accept_fragment_for_test(ChannelKind::Control, &fragment(2, 0, count, 0x5A, 4))
                .is_none()
        );
        tokio::time::sleep(Duration::from_millis(120)).await;
        let mut completed = None;
        for idx in 1..count {
            completed = tx
                .accept_fragment_for_test(ChannelKind::Control, &fragment(2, idx, count, 0x5A, 4));
            if idx + 1 < count {
                assert!(completed.is_none());
            }
        }
        let body = completed.expect("size-scaled timeout must keep a large reassembly alive");
        assert_eq!(body.len(), count as usize * 4);

        // (c) Truly abandoned partial messages still expire and release their buffers.
        tx.set_reassembly_timeout_base_for_test(Duration::from_millis(30));
        assert!(
            tx.accept_fragment_for_test(ChannelKind::Control, &fragment(3, 0, 2, 1, 4))
                .is_none()
        );
        assert_eq!(tx.pending_reassembly_count_for_test(), 1);
        tokio::time::sleep(Duration::from_millis(60)).await;
        // Feeding the remaining fragment triggers the purge: the stale first fragment is gone,
        // so the new arrival starts a fresh incomplete reassembly instead of completing.
        assert!(
            tx.accept_fragment_for_test(ChannelKind::Control, &fragment(3, 1, 2, 1, 4))
                .is_none()
        );
        assert_eq!(tx.pending_reassembly_count_for_test(), 1);

        // Default timeout scales for an 8 MiB (~7282-fragment) message well past the 5 s base.
        let scaled = HybridSessionTransport::reassembly_timeout_for_test(
            MAX_FRAGMENTED_MESSAGE_BYTES.div_ceil(1152),
        );
        assert!(scaled > Duration::from_secs(15), "scaled={scaled:?}");
        assert!(scaled <= Duration::from_secs(30));
    }

    #[tokio::test]
    async fn dead_tcp_relay_fails_back_to_udp_relay_and_keeps_sending() {
        let client_key = DeviceIdentity::generate();
        let host_key = DeviceIdentity::generate();
        let session_id = 0x7007_4433;
        let sock = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
        let cipher = Arc::new(
            SessionCipher::from_ecdh(&client_key, &host_key.public_bytes(), session_id, true)
                .unwrap(),
        );
        let relay_udp_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let relay_udp_addr = relay_udp_sock.local_addr().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tls_addr = listener.local_addr().unwrap();
        let ticket = RelayAllocation {
            session_id,
            relay_udp_addr,
            relay_tls_addr: Some(tls_addr),
            auth_token: [0x66; 16],
            expires_in_secs: 30,
        };
        let tx = Arc::new(HybridSessionTransport::new(
            sock, session_id, "client", cipher, 1,
        ));

        let server_task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let len = stream.read_u16().await.unwrap() as usize;
            let mut bind = vec![0u8; len];
            stream.read_exact(&mut bind).await.unwrap();
            let ack = make_bind_ack(session_id, true);
            stream.write_u16(ack.len() as u16).await.unwrap();
            stream.write_all(&ack).await.unwrap();
            stream.flush().await.unwrap();
            // Simulate the relay server closing the TCP connection (EOF / write failure).
            drop(stream);
        });

        let path = tx.connect_tcp_relay(&ticket).await.unwrap();
        assert_eq!(path.tier, TransportTier::RelayTls443);
        server_task.await.unwrap();

        // recv_event observes the closed TCP reader channel / maintenance detects the dead
        // connection and returns the promoted UDP relay fallback.
        let ev = tokio::time::timeout(Duration::from_secs(2), tx.recv_event())
            .await
            .expect("dead TCP relay must produce a failback event")
            .unwrap();
        let new_path = match ev {
            InboundMediaEvent::PathPromoted(path) => path,
            other => panic!("expected PathPromoted, got {other:?}"),
        };
        assert_eq!(new_path.tier, TransportTier::RelayUdp);
        assert!(new_path.is_relayed);
        assert_eq!(new_path.remote_addr, relay_udp_addr);
        assert_eq!(tx.active_path().unwrap().tier, TransportTier::RelayUdp);
        assert!(!tx.tcp_relay_alive_for_test());
        assert!(!tx.has_tcp_inbound_receiver_for_test());

        // The fallback must have sent a UDP BindSession to relay_udp_addr.
        let mut buf = [0u8; 512];
        let (n, _) =
            tokio::time::timeout(Duration::from_secs(1), relay_udp_sock.recv_from(&mut buf))
                .await
                .expect("UDP relay fallback must send BindSession")
                .unwrap();
        let hdr = WireHeader::decode(&buf[..n]).unwrap();
        assert_eq!(hdr.channel, ChannelKind::RelayEnvelope);
        match decode_bincode::<RelayControlPacket>(&buf[WireHeader::LEN..n]).unwrap() {
            RelayControlPacket::BindSession {
                session_id: sid,
                auth_token,
                ..
            } => {
                assert_eq!(sid, session_id);
                assert_eq!(auth_token, ticket.auth_token);
            }
            other => panic!("expected BindSession, got {other:?}"),
        }

        // Subsequent sends now use the UDP relay path.
        let state = ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 5 });
        tx.send_control(&state).await.unwrap();
        let (n, _) =
            tokio::time::timeout(Duration::from_secs(1), relay_udp_sock.recv_from(&mut buf))
                .await
                .expect("outbound control must use the UDP relay after fallback")
                .unwrap();
        let hdr = WireHeader::decode(&buf[..n]).unwrap();
        assert_eq!(hdr.channel, ChannelKind::Control);
        assert_ne!(hdr.flags & WireHeader::FLAG_RELIABLE_CONTROL, 0);
        assert_ne!(hdr.flags & WireHeader::FLAG_ENCRYPTED, 0);
    }
}
