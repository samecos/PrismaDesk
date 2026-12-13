use thiserror::Error;

pub mod crypto;
pub mod fec;
pub mod punch_transport;
pub mod signaling_framing;
pub mod stun_nat;
pub mod wol;

pub use crypto::*;
pub use fec::*;
pub use punch_transport::*;
pub use signaling_framing::*;
pub use stun_nat::*;
pub use wol::*;

#[derive(Debug, Error)]
pub enum NetError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("wire protocol error: {0}")]
    Proto(#[from] prismadesk_proto::ProtoError),
    #[error("crypto error: {0}")]
    Crypto(String),
    #[error("replay packet rejected: seq={0}")]
    ReplayRejected(u64),
    #[error("FEC erasure coding error: {0}")]
    Fec(String),
    #[error("protocol violation: {0}")]
    Protocol(String),
    #[error("invalid MAC address: {0}")]
    InvalidMacAddress(String),
    #[error("no active P2P or Relay transport path available")]
    NoActiveTransportPath,
}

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
}
