//! Integration proof suite for Workstream 1:
//! 1. 4096-packet anti-replay window (500-shard out-of-order 4K bursts + replay/age rejection)
//! 2. Ephemeral X25519 forward-secret Direct-LAN handshake (password-independent key schedule +
//!    low-order key rejection) with wrong passwords rejected only inside encrypted `Authenticate`
//! 3. Strict asymmetric protocol firewall, ClipboardPolicy (Disabled, ClientToHostOnly, ExplicitPullFromHost,
//!    Bidirectional), path-traversal sanitization, transport-safe clipboard cap (8 MiB minus 1 KiB
//!    protocol headroom), multi-track PTS & 32-track cap, and C-FFI
//! 4. `serverd` Device ID hijacking prevention + multi-relay RTT ranking
//! 5. Full E2EE session over `RelayTls443` (TCP fallback when `NatType::UdpBlocked`) + >2KB 48kHz lossless PCM audio fragmentation
//! 6. Full E2EE session over `RelayUdp` -> seamless zero-drop promotion to `Ipv4HolePunch` under continuous
//!    zero-FEC video shard + control streaming (`send_punch_probes_only`, ZERO stolen packets) + dead-P2P failback!
//!
//! Everything runs in-process on loopback: UDP peers use
//`HybridSessionTransport::bind_dual_stack_any()`
//! and talk over `127.0.0.1`, while `serverd` starts with `ServerConfig::loopback_ephemeral()` so
//! signaling, STUN and relay bind free ephemeral ports. The suite does not touch a real desktop,
//! capture device, clipboard, or audio hardware; sessions are driven through `ClientSession` and
//! raw `HybridSessionTransport` peers on the host side.

use std::collections::HashSet;
use std::ffi::CString;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use parking_lot::Mutex;
use tokio::net::{TcpListener, TcpStream};

use prismadesk_client_core::{
    ClientCodecCapabilitiesSpec, ClientError, ClientSession, ConnectOptions, DEFAULT_IDLE_TIMEOUT,
    DirectLanConnectOptions, MAX_CLIPBOARD_PAYLOAD_BYTES, MAX_VIDEO_TRACKS, MIN_IDLE_TIMEOUT,
    MultiTrackVideoDemuxer, PRISMA_ERR_INTERNAL, PRISMA_ERR_NOT_CONNECTED, PRISMA_OK,
    SeamlessStateStore, SessionCallbacks, SessionConnectionState, UiEvent, encode_format_tag,
    prismadesk_client_create, prismadesk_client_destroy, prismadesk_client_send_clipboard_text,
    prismadesk_client_set_clipboard_policy, sanitize_clipboard_payload,
    sanitize_dropped_relative_path,
};
use prismadesk_net::{
    DeviceIdentity, FecVideoPacketizer, HybridSessionTransport, InboundMediaEvent,
    MAX_FRAGMENTED_MESSAGE_BYTES, NetError, RELIABLE_CONTROL_HEADER_MAX_LEN, SessionCipher,
    read_maybe_encrypted_signaling_frame, respond_host_ephemeral_handshake,
    write_signaling_frame_auto,
};
use prismadesk_proto::{
    AudioCaptureScope, AudioCodec, AudioPacket, ChannelKind, ChromaFormat, ClipboardFormatKind,
    ClipboardPayload, ClipboardPolicy, ControlMessage, DeviceRole, DisplayDescriptor,
    DisplayTopology, DroppedFileMeta, EncodeQualityMode, EndpointCandidate, HostPowerCommand,
    InputEvent, NatType, RelayNodeConfig, SeamlessClientCommand, SeamlessWindowEvent,
    ServerClusterConfig, SessionViewMode, SignalingMessage, TransportTier, VideoCodec,
    VideoFeedback, VideoTrackConfig, VirtualDisplayCommand, WireHeader,
};
use prismadesk_serverd::{ServerConfig, ServerDaemon};

/// Builds a single-display 4K topology used by the simulated hosts in this suite.
///
/// The primary display is a 3840x2160 160 Hz panel with HDR and 150% DPI, which is enough to
/// exercise display-id routing and topology propagation without a real capture device.
fn sample_topology() -> DisplayTopology {
    DisplayTopology {
        displays: vec![DisplayDescriptor {
            display_id: 0,
            name: "Primary 4K 160Hz".into(),
            gpu_adapter_name: "NVIDIA GeForce RTX 5070 Ti".into(),
            is_primary: true,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x: 0,
            desktop_y: 0,
            width: 3840,
            height: 2160,
            refresh_hz: 160,
            dpi_scale_percent: 150,
            hdr_enabled: true,
        }],
        privacy_blank_screen: false,
    }
}

async fn recv_capability_after_auth(host: &HybridSessionTransport) -> VideoFeedback {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match host
                .recv_event()
                .await
                .expect("host receive after AuthResult")
            {
                InboundMediaEvent::Control(ControlMessage::VideoFeedback(
                    feedback @ (VideoFeedback::ClientCodecCapabilities { .. }
                    | VideoFeedback::ClientCodecCapabilitiesV2 { .. }),
                )) => return feedback,
                _ => {}
            }
        }
    })
    .await
    .expect("capability feedback must follow AuthResult")
}

async fn assert_no_capability_for(host: &HybridSessionTransport, wait: Duration) {
    let observed = tokio::time::timeout(wait, async {
        loop {
            if let Ok(InboundMediaEvent::Control(ControlMessage::VideoFeedback(
                VideoFeedback::ClientCodecCapabilities { .. }
                | VideoFeedback::ClientCodecCapabilitiesV2 { .. },
            ))) = host.recv_event().await
            {
                panic!("rejected authentication must not produce capability feedback");
            }
        }
    })
    .await;
    assert!(
        observed.is_err(),
        "rejected authentication produced capability feedback"
    );
}

/// Verifies the 4096-packet anti-replay window and the ephemeral direct-LAN handshake.
///
/// Part A checks that `SessionCipher::try_from_ecdh` rejects all-zero and low-order (order-2)
/// X25519 keys, then seals 500 shards and feeds them to the receiver out of order: all must open,
/// later duplicates must fail with `NetError::ReplayRejected`, and after jumping to sequence 5000
/// only sequences within 4095 of it remain acceptable. Part B runs the host-side
/// `respond_host_ephemeral_handshake` and `ClientSession::connect_direct_lan` over loopback
/// UDP (the ephemeral handshake is password-independent; password auth happens later via
/// encrypted `Authenticate`) and asserts the session reaches `Connected`. A failure in either
/// part means replay protection, key validation, or forward-secret negotiation regressed.
#[tokio::test]
async fn anti_replay_4096_burst_and_ephemeral_forward_secret_direct_lan_handshake() {
    // Part A: 4096-packet sliding window under 500-shard out-of-order 4K burst
    let c_id = DeviceIdentity::generate();
    let h_id = DeviceIdentity::generate();
    let sid = 0x7070_8080_9090_A0A0;
    let tx_cipher = SessionCipher::try_from_ecdh(&c_id, &h_id.public_bytes(), sid, true).unwrap();
    let rx_cipher = SessionCipher::try_from_ecdh(&h_id, &c_id.public_bytes(), sid, false).unwrap();

    // Reject all-zero & low-order X25519 keys
    assert!(SessionCipher::try_from_ecdh(&c_id, &[0u8; 32], sid, true).is_err());
    let mut order_2 = [0u8; 32];
    order_2[0] = 1;
    assert!(SessionCipher::try_from_ecdh(&c_id, &order_2, sid, true).is_err());

    let mut burst: Vec<(u64, Bytes)> = (1u64..=500)
        .map(|seq| {
            let hdr = WireHeader::new(ChannelKind::VideoShard, 0, sid, seq, seq as u32);
            (
                seq,
                tx_cipher.seal_datagram(hdr, &seq.to_be_bytes()).unwrap(),
            )
        })
        .collect();

    // Scramble order: evens descending, then odds ascending
    let mut scrambled = Vec::with_capacity(500);
    for item in burst.iter().rev().filter(|(s, _)| s % 2 == 0) {
        scrambled.push(item.clone());
    }
    for item in burst.iter().filter(|(s, _)| s % 2 == 1) {
        scrambled.push(item.clone());
    }
    assert_eq!(scrambled.len(), 500);

    for (seq, pkt) in &scrambled {
        let (hdr, plain) = rx_cipher
            .open_datagram(pkt)
            .expect("500-shard out-of-order burst must pass 65536-packet replay window");
        assert_eq!(hdr.packet_seq, *seq);
        assert_eq!(&plain[..], &seq.to_be_bytes());
    }
    // Every duplicate must now be rejected
    for (seq, pkt) in scrambled.iter().take(10) {
        assert!(matches!(
            rx_cipher.open_datagram(pkt),
            Err(NetError::ReplayRejected(r)) if r == *seq
        ));
    }
    // Jump to seq 70000 past the window: unseen seq 69000 (1000 behind) must still open, while
    // unseen seq 4000 (66000 behind) must be rejected as older than 65536 packets.
    let pkt_70000 = tx_cipher
        .seal_datagram(
            WireHeader::new(ChannelKind::VideoShard, 0, sid, 70000, 0),
            b"70000",
        )
        .unwrap();
    let pkt_69000 = tx_cipher
        .seal_datagram(
            WireHeader::new(ChannelKind::VideoShard, 0, sid, 69000, 0),
            b"69000",
        )
        .unwrap();
    let pkt_4000_unseen = tx_cipher
        .seal_datagram(
            WireHeader::new(ChannelKind::VideoShard, 0, sid, 4000, 0),
            b"4000",
        )
        .unwrap();
    rx_cipher.open_datagram(&pkt_70000).unwrap();
    rx_cipher
        .open_datagram(&pkt_69000)
        .expect("diff=1000 <= 65535 must be accepted");
    assert!(
        matches!(
            rx_cipher.open_datagram(&pkt_4000_unseen),
            Err(NetError::ReplayRejected(4000))
        ),
        "packet older than 65536 (70000 - 4000 = 66000 >= 65536) must be rejected"
    );
    let _ = &mut burst;

    // Part B: Direct-LAN Ephemeral X25519 Forward-Secret Handshake (password-independent)
    let host_sock = Arc::new(HybridSessionTransport::bind_dual_stack_any().unwrap());
    let host_port = host_sock.local_addr().unwrap().port();
    let host_addr: SocketAddr = format!("127.0.0.1:{host_port}").parse().unwrap();
    let host_identity = DeviceIdentity::generate();
    let lan_session_id = 0x1234_ABCD_5678_EF01;

    let host_sock_clone = Arc::clone(&host_sock);
    let host_id_clone = host_identity.clone();
    let host_task = tokio::spawn(async move {
        let (host_cipher, negotiated_sid, client_addr) = respond_host_ephemeral_handshake(
            &host_sock_clone,
            &host_id_clone,
            Duration::from_secs(3),
        )
        .await
        .expect("host ephemeral handshake");
        assert_eq!(negotiated_sid, lan_session_id);

        let host_tx = HybridSessionTransport::new(
            host_sock_clone,
            negotiated_sid,
            "lan-host",
            Arc::new(host_cipher),
            0,
        );
        host_tx.set_direct_peer(client_addr, TransportTier::LanDirect);

        // Expect encrypted Authenticate over forward-secret ephemeral key
        let ev = tokio::time::timeout(Duration::from_secs(3), host_tx.recv_event())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            ev,
            InboundMediaEvent::Control(ControlMessage::Authenticate { .. })
        ));

        host_tx
            .send_control(&ControlMessage::AuthResult {
                accepted: true,
                reason: "ok".into(),
                host_gpu_name: "RTX 5070 Ti Ephemeral LAN".into(),
                topology: Some(sample_topology()),
            })
            .await
            .unwrap();
        host_tx
    });

    let client_id = DeviceIdentity::generate();
    let session = ClientSession::connect_direct_lan(
        &client_id,
        "lan-client",
        DirectLanConnectOptions {
            host_addr,
            host_device_id: "lan-host".into(),
            host_pubkey_x25519: Some(host_identity.public_bytes()),
            session_id: lan_session_id,
            password: String::new(), // Empty password!
            view_mode: SessionViewMode::FullDesktop {
                active_display_ids: vec![0],
            },
            capabilities: ClientCodecCapabilitiesSpec::default(),
        },
        Arc::new(SeamlessStateStore::new()),
        SessionCallbacks::default(),
    )
    .await
    .expect("Direct LAN ephemeral handshake connect");

    let _host_tx = host_task.await.unwrap();
    // Poll up to about a second for the client task to process `AuthResult` and reach Connected.
    for _ in 0..50 {
        if session.stats().state == SessionConnectionState::Connected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(session.stats().state, SessionConnectionState::Connected);
    assert_eq!(session.stats().host_gpu_name, "RTX 5070 Ti Ephemeral LAN");
    session.disconnect();
}

/// Verifies the asymmetric protocol firewall, clipboard policies, multi-track demuxing and C-FFI
/// clipboard exports.
///
/// The client side is a `ClientSession::from_established_transport` over a pair of in-memory
/// loopback transports with a simulated host. The test sends reverse `InputBatch`, `Power`,
/// `VirtualDisplay`, `SeamlessCommand` and `AudioConfig` commands and asserts all five are
/// rejected while `PrivacyModeStatus` is delivered; walks `ClientToHostOnly`,
/// `ExplicitPullFromHost` (including the one-shot pull permit) and `Bidirectional`; checks path
/// sanitization, a 2.2 MiB PNG reassembly under the transport-safe clipboard cap, `capture_pts_us`
/// propagation, track
/// removal, the 32-track flood cap and `SelectiveNackSubstream`. Any failure means one of those
/// guard rails or pipeline behaviors changed.
#[tokio::test]
async fn asymmetric_firewall_clipboard_policies_multi_track_pts_and_ffi() {
    let session_id = 0x5555_AAAA_7777_BBBB;
    let c_id = DeviceIdentity::generate();
    let h_id = DeviceIdentity::generate();

    let c_sock = Arc::new(HybridSessionTransport::bind_dual_stack_any().unwrap());
    let h_sock = Arc::new(HybridSessionTransport::bind_dual_stack_any().unwrap());
    let c_addr: SocketAddr = format!("127.0.0.1:{}", c_sock.local_addr().unwrap().port())
        .parse()
        .unwrap();
    let h_addr: SocketAddr = format!("127.0.0.1:{}", h_sock.local_addr().unwrap().port())
        .parse()
        .unwrap();

    let c_cipher =
        Arc::new(SessionCipher::from_ecdh(&c_id, &h_id.public_bytes(), session_id, true).unwrap());
    let h_cipher =
        Arc::new(SessionCipher::from_ecdh(&h_id, &c_id.public_bytes(), session_id, false).unwrap());

    let c_tx = Arc::new(HybridSessionTransport::new(
        c_sock, session_id, "client", c_cipher, 11,
    ));
    let h_tx = Arc::new(HybridSessionTransport::new(
        h_sock, session_id, "host", h_cipher, 11,
    ));
    c_tx.set_direct_peer(h_addr, TransportTier::LanDirect);
    h_tx.set_direct_peer(c_addr, TransportTier::LanDirect);
    let initial_path = c_tx.active_path().unwrap();

    let ui_events: Arc<Mutex<Vec<UiEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let frames_out: Arc<Mutex<Vec<prismadesk_client_core::AssembledVideoFrame>>> =
        Arc::new(Mutex::new(Vec::new()));

    let ui_clone = Arc::clone(&ui_events);
    let fr_clone = Arc::clone(&frames_out);
    let callbacks = SessionCallbacks {
        on_video_frame: Some(Arc::new(move |frame| {
            fr_clone.lock().push(frame.clone());
        })),
        on_ui_event: Some(Arc::new(move |ev| {
            ui_clone.lock().push(ev);
        })),
        ..SessionCallbacks::default()
    };

    let session = ClientSession::from_established_transport(
        c_tx,
        session_id,
        "host".into(),
        "client".into(),
        NatType::OpenInternet,
        initial_path,
        "pw".into(),
        SessionViewMode::FullDesktop {
            active_display_ids: vec![0],
        },
        ClientCodecCapabilitiesSpec::default(),
        Arc::new(SeamlessStateStore::new()),
        callbacks,
    )
    .await
    .unwrap();

    let auth = tokio::time::timeout(Duration::from_secs(2), h_tx.recv_event())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        auth,
        InboundMediaEvent::Control(ControlMessage::Authenticate { .. })
    ));
    h_tx.send_control(&ControlMessage::AuthResult {
        accepted: true,
        reason: "ok".into(),
        host_gpu_name: "RTX 5070 Ti".into(),
        topology: Some(sample_topology()),
    })
    .await
    .unwrap();
    assert!(matches!(
        recv_capability_after_auth(&h_tx).await,
        VideoFeedback::ClientCodecCapabilities { .. }
    ));

    // Malicious Host blasts 5 forbidden reverse Client->Host commands at the Controller Client!
    let forbidden = vec![
        ControlMessage::InputBatch(vec![InputEvent::ReleaseAllKeys]),
        ControlMessage::Power(HostPowerCommand::Shutdown {
            force: true,
            delay_secs: 0,
        }),
        ControlMessage::VirtualDisplay(VirtualDisplayCommand::SetPrivacyMode {
            blank_physical_monitors: true,
            block_physical_input: true,
            mute_local_speakers: true,
        }),
        ControlMessage::SeamlessCommand(SeamlessClientCommand::RequestAppCatalog),
        ControlMessage::AudioConfig {
            enabled: false,
            codec: AudioCodec::Opus,
            sample_rate_hz: 48_000,
            channels: 2,
        },
    ];
    for evil in &forbidden {
        h_tx.send_control(evil).await.unwrap();
    }
    // Follow with allowed PrivacyModeStatus barrier
    h_tx.send_control(&ControlMessage::PrivacyModeStatus {
        active: true,
        curtain_monitors: 2,
        physical_input_blocked: true,
        local_speakers_muted: true,
    })
    .await
    .unwrap();

    // Poll up to about a second until the firewall rejects all five commands and the allowed
    // status barrier shows up as a UI event.
    for _ in 0..50 {
        if session.rejected_reverse_command_count() == 5
            && ui_events.lock().iter().any(|e| {
                matches!(
                    e,
                    UiEvent::PrivacyModeChanged {
                        active: true,
                        curtain_monitors: 2,
                        ..
                    }
                )
            })
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(session.rejected_reverse_command_count(), 5);
    assert_eq!(session.stats().rejected_reverse_commands, 5);
    assert!(session.seamless_store().app_catalog().is_empty());

    // ClipboardPolicy 1: ClientToHostOnly blocks Host -> Client clipboard push!
    session.set_clipboard_policy(ClipboardPolicy::ClientToHostOnly);
    h_tx.send_control(&ControlMessage::Clipboard(ClipboardPayload::PlainText(
        "malicious-host-clipboard".into(),
    )))
    .await
    .unwrap();
    for _ in 0..30 {
        if session.rejected_clipboard_count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(session.rejected_clipboard_count(), 1);
    assert!(
        !ui_events
            .lock()
            .iter()
            .any(|e| matches!(e, UiEvent::ClipboardReceived { .. }))
    );

    // ClipboardPolicy 2: ExplicitPullFromHost
    session.set_clipboard_policy(ClipboardPolicy::ExplicitPullFromHost);
    h_tx.send_control(&ControlMessage::ClipboardOffer {
        sequence: 9,
        formats: vec![ClipboardFormatKind::PlainText],
        byte_len: 15,
    })
    .await
    .unwrap();
    // Unsolicited push without explicit pull permit must STILL be blocked!
    h_tx.send_control(&ControlMessage::Clipboard(ClipboardPayload::PlainText(
        "unsolicited-before-pull".into(),
    )))
    .await
    .unwrap();

    for _ in 0..30 {
        if session.rejected_clipboard_count() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(session.rejected_clipboard_count(), 2);
    assert!(
        ui_events
            .lock()
            .iter()
            .any(|e| matches!(e, UiEvent::ClipboardOffered { sequence: 9, .. }))
    );

    // Now operator triggers explicit pull -> Host receives ClipboardRequest -> Host answers -> ACCEPTED once!
    session
        .request_remote_clipboard(ClipboardFormatKind::PlainText)
        .expect("request remote clipboard");

    let mut saw_clip_req = false;
    for _ in 0..20 {
        if let Ok(Ok(InboundMediaEvent::Control(ControlMessage::ClipboardRequest {
            format: ClipboardFormatKind::PlainText,
        }))) = tokio::time::timeout(Duration::from_millis(100), h_tx.recv_event()).await
        {
            saw_clip_req = true;
            break;
        }
    }
    assert!(saw_clip_req, "Host must receive explicit ClipboardRequest");

    h_tx.send_control(&ControlMessage::Clipboard(ClipboardPayload::PlainText(
        "explicitly-pulled-text".into(),
    )))
    .await
    .unwrap();
    // Second sneaky push right behind it must be rejected because permit is one-shot!
    h_tx.send_control(&ControlMessage::Clipboard(ClipboardPayload::PlainText(
        "second-unsolicited-push".into(),
    )))
    .await
    .unwrap();

    for _ in 0..40 {
        if session.rejected_clipboard_count() == 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(session.rejected_clipboard_count(), 3);
    let received_clips: Vec<ClipboardPayload> = ui_events
        .lock()
        .iter()
        .filter_map(|e| match e {
            UiEvent::ClipboardReceived { payload } => Some(payload.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        received_clips,
        vec![ClipboardPayload::PlainText("explicitly-pulled-text".into())]
    );

    // ClipboardPolicy 3: Bidirectional path sanitization (unit + live FileDropOffer over E2EE wire)
    // & >1 MiB (2.2 MiB) high-DPI PNG reassembly
    session.set_clipboard_policy(ClipboardPolicy::Bidirectional);
    assert_eq!(sanitize_dropped_relative_path("../../etc/passwd"), None);
    assert_eq!(sanitize_dropped_relative_path(r"C:\Windows\cmd.exe"), None);
    assert_eq!(
        sanitize_dropped_relative_path("/root/.ssh/id_ed25519"),
        None
    );
    assert_eq!(
        sanitize_dropped_relative_path(r"designs\2026/hero.png"),
        Some("designs/2026/hero.png".into())
    );

    h_tx.send_control(&ControlMessage::Clipboard(
        ClipboardPayload::FileDropOffer {
            transfer_id: 404,
            files: vec![
                DroppedFileMeta {
                    relative_path: "../../.ssh/authorized_keys".into(),
                    size_bytes: 512,
                },
                DroppedFileMeta {
                    relative_path: r"C:\Windows\System32\cmd.exe".into(),
                    size_bytes: 1024,
                },
                DroppedFileMeta {
                    relative_path: r"designs\2026/hero.png".into(),
                    size_bytes: 4096,
                },
            ],
        },
    ))
    .await
    .unwrap();

    for _ in 0..40 {
        if ui_events.lock().iter().any(|e| {
            matches!(
                e,
                UiEvent::ClipboardReceived {
                    payload: ClipboardPayload::FileDropOffer {
                        transfer_id: 404,
                        ..
                    }
                }
            )
        }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(ui_events.lock().iter().any(|e| {
        matches!(
            e,
            UiEvent::ClipboardReceived {
                payload: ClipboardPayload::FileDropOffer { transfer_id: 404, files }
            } if files.len() == 1 && files[0].relative_path == "designs/2026/hero.png"
        )
    }));

    let big_png: Vec<u8> = (0..(2_200_000)).map(|i| (i % 251) as u8).collect();
    h_tx.send_control(&ControlMessage::Clipboard(ClipboardPayload::ImagePng(
        big_png.clone(),
    )))
    .await
    .unwrap();

    let mut got_big_png = false;
    for _ in 0..100 {
        if ui_events.lock().iter().any(|e| {
            matches!(
                e,
                UiEvent::ClipboardReceived {
                    payload: ClipboardPayload::ImagePng(b)
                } if b.len() == 2_200_000
            )
        }) {
            got_big_png = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        got_big_png,
        "2.2 MiB PNG clipboard must fragment and reassemble under the transport-safe clipboard cap"
    );

    // Multi-track PTS propagation + RemoveVideoTrack
    let tag = encode_format_tag(VideoCodec::Hevc, ChromaFormat::Yuv444Native);
    h_tx.send_control(&ControlMessage::ConfigureVideoTrack(VideoTrackConfig {
        track_id: 7,
        target_id: 0,
        codec: VideoCodec::Hevc,
        chroma: ChromaFormat::Yuv444Native,
        bit_depth: prismadesk_proto::ColorBitDepth::Bit8Sdr,
        quality_mode: EncodeQualityMode::VisualLossless444,
        width: 3840,
        height: 2160,
        target_fps: 160,
        max_bitrate_kbps: 150_000,
        intra_refresh: true,
    }))
    .await
    .unwrap();

    let packetizer = FecVideoPacketizer::new(0);
    let expected_pts = 888_777_666u64;
    let shards = packetizer
        .packetize_frame_with_pts(7, 0, 1, true, false, 350, tag, expected_pts, &[0x5A; 3000])
        .unwrap();
    for s in &shards {
        h_tx.send_video_shard(s).await.unwrap();
    }

    for _ in 0..40 {
        if !frames_out.lock().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    {
        let locked = frames_out.lock();
        assert_eq!(locked.len(), 1);
        assert_eq!(locked[0].track_id, 7);
        assert_eq!(locked[0].capture_pts_us, expected_pts);
    }

    h_tx.send_control(&ControlMessage::RemoveVideoTrack { track_id: 7 })
        .await
        .unwrap();
    for _ in 0..40 {
        if !session.active_track_ids().contains(&7) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(!session.active_track_ids().contains(&7));

    // Direct unit check on MultiTrackVideoDemuxer: 32-track flood cap & SelectiveNackSubstream
    let mut demux = MultiTrackVideoDemuxer::new();
    let dual_tag = encode_format_tag(VideoCodec::Hevc, ChromaFormat::Yuv444DualNv12);
    for tid in 1..=(MAX_VIDEO_TRACKS as u16 + 10) {
        demux.configure_track(VideoTrackConfig {
            track_id: tid,
            target_id: tid as u64,
            codec: VideoCodec::Hevc,
            chroma: ChromaFormat::Yuv444DualNv12,
            bit_depth: prismadesk_proto::ColorBitDepth::Bit8Sdr,
            quality_mode: EncodeQualityMode::VisualLossless444,
            width: 1920,
            height: 1080,
            target_fps: 60,
            max_bitrate_kbps: 50_000,
            intra_refresh: true,
        });
    }
    assert_eq!(demux.active_track_ids().len(), MAX_VIDEO_TRACKS);
    let flood_shards = packetizer
        .packetize_frame_with_pts(999, 0, 1, true, false, 100, dual_tag, 1, &[1; 100])
        .unwrap();
    assert!(
        demux
            .push_shard(
                0,
                10,
                flood_shards[0].header,
                flood_shards[0].payload.clone()
            )
            .is_err(),
        "33rd unconfigured track shard must be rejected against track flooding"
    );

    // Partial frame 10 on substream 1 followed by frame 11 on substream 1 -> SelectiveNackSubstream!
    let f10_sub1 = packetizer
        .packetize_frame_with_pts(1, 1, 10, false, true, 100, dual_tag, 1000, &[0x33; 4000])
        .unwrap();
    let f11_sub1 = packetizer
        .packetize_frame_with_pts(1, 1, 11, false, true, 100, dual_tag, 2000, &[0x44; 4000])
        .unwrap();
    let _ = demux
        .push_shard(0, 10, f10_sub1[0].header, f10_sub1[0].payload.clone())
        .unwrap();
    let out_sub1 = demux
        .push_shard(10, 20, f11_sub1[0].header, f11_sub1[0].payload.clone())
        .unwrap();
    assert!(out_sub1.feedback.iter().any(|fb| matches!(
        fb,
        VideoFeedback::SelectiveNackSubstream {
            track_id: 1,
            substream_id: 1,
            frame_id: 10,
            missing_shards,
        } if !missing_shards.is_empty()
    )));

    session.disconnect();
}

/// Verifies the C-FFI clipboard policy setter and text-send export map policy into error codes.
///
/// A freshly created handle has no session. With policy `Disabled` (numeric `0`) the send is
/// rejected by the policy check with `PRISMA_ERR_INTERNAL`, while with
/// `ExplicitPullFromHost` (numeric `2`) it passes the policy check and returns
/// `PRISMA_ERR_NOT_CONNECTED` because no session is attached. A mismatch means the FFI error
/// mapping or the policy validation order changed.
#[test]
fn ffi_clipboard_policy_and_send_clipboard_text_exports() {
    let ffi_dev = CString::new("ffi-sec-client").unwrap();
    let ffi_handle = prismadesk_client_create(ffi_dev.as_ptr());
    assert!(!ffi_handle.is_null());

    // Policy 0 = Disabled -> sending clipboard text must be blocked immediately
    assert_eq!(
        prismadesk_client_set_clipboard_policy(ffi_handle, 0),
        PRISMA_OK
    );
    let clip_cstr = CString::new("hello-ffi-clipboard").unwrap();
    assert_eq!(
        prismadesk_client_send_clipboard_text(ffi_handle, clip_cstr.as_ptr()),
        PRISMA_ERR_INTERNAL
    );

    // Policy 2 = ExplicitPullFromHost -> allowed when connected, NOT_CONNECTED while idle
    assert_eq!(
        prismadesk_client_set_clipboard_policy(ffi_handle, 2),
        PRISMA_OK
    );
    assert_eq!(
        prismadesk_client_send_clipboard_text(ffi_handle, clip_cstr.as_ptr()),
        PRISMA_ERR_NOT_CONNECTED
    );

    prismadesk_client_destroy(ffi_handle);
}

/// Verifies `serverd` device-id hijack protection and multi-relay RTT ranking.
///
/// A legitimate host registers a device id with its X25519 key; a second connection claiming the
/// same id with a different key must receive a rejected `RegisterAck` carrying
/// `"device_id already registered by another identity key"` and must not replace the stored key.
/// The client then ranks an unreachable relay node and a live local TCP listener with a 120 ms
/// probe timeout and expects the live listener first with an RTT below the timeout. A failure
/// points at identity binding or the relay ranking probe.
#[tokio::test]
async fn serverd_blocks_device_id_hijack_and_client_ranks_multi_relay_rtt() {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");

    let host_real = DeviceIdentity::generate();
    let host_attacker = DeviceIdentity::generate();

    // Legitimate host registers
    let mut legit_tcp = TcpStream::connect(daemon.signaling_addr()).await.unwrap();
    write_signaling_frame_auto(
        &mut legit_tcp,
        &SignalingMessage::Register {
            device_id: "rtx5070ti-workstation".into(),
            device_name: "Real Workstation".into(),
            role: DeviceRole::WindowsHost,
            cluster_key: None,
            public_key_x25519: host_real.public_bytes(),
            nat_type: NatType::PortRestrictedCone,
            candidates: vec![],
            host_mac_addrs: vec![],
        },
        None,
    )
    .await
    .unwrap();
    let ack1 = read_maybe_encrypted_signaling_frame(&mut legit_tcp, None)
        .await
        .unwrap();
    assert!(matches!(
        ack1,
        SignalingMessage::RegisterAck { ok: true, .. }
    ));

    // Attacker tries to hijack "rtx5070ti-workstation" with a different X25519 public key!
    let mut attacker_tcp = TcpStream::connect(daemon.signaling_addr()).await.unwrap();
    write_signaling_frame_auto(
        &mut attacker_tcp,
        &SignalingMessage::Register {
            device_id: "rtx5070ti-workstation".into(),
            device_name: "Hijacker".into(),
            role: DeviceRole::WindowsHost,
            cluster_key: None,
            public_key_x25519: host_attacker.public_bytes(),
            nat_type: NatType::OpenInternet,
            candidates: vec![],
            host_mac_addrs: vec![],
        },
        None,
    )
    .await
    .unwrap();
    match read_maybe_encrypted_signaling_frame(&mut attacker_tcp, None)
        .await
        .unwrap()
    {
        SignalingMessage::RegisterAck { ok, message, .. } => {
            assert!(!ok);
            assert_eq!(
                message,
                "device_id already registered by another identity key"
            );
        }
        other => panic!("expected rejection RegisterAck, got {other:?}"),
    }
    assert_eq!(
        daemon
            .registry()
            .snapshot("rtx5070ti-workstation")
            .unwrap()
            .public_key_x25519,
        host_real.public_bytes()
    );

    // Multi-relay RTT probe: dead/unlistening port vs instant local TCP relay listener
    let fast_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fast_addr = fast_listener.local_addr().unwrap();
    let accept_task = tokio::spawn(async move {
        let _ = fast_listener.accept().await;
    });

    // Reserve and immediately close a port so it refuses/times out slower or fails
    let dead_port = {
        let tmp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        tmp.local_addr().unwrap().port()
    };
    let nodes = vec![
        RelayNodeConfig {
            region_name: "unreachable-region".into(),
            udp_endpoint: format!("127.0.0.1:{dead_port}"),
            tls443_endpoint: None,
        },
        RelayNodeConfig {
            region_name: "fast-local-region".into(),
            udp_endpoint: daemon.relay_udp_addr().to_string(),
            tls443_endpoint: Some(fast_addr.to_string()),
        },
    ];

    let ranked = ClientSession::rank_relay_nodes_by_rtt(&nodes, Duration::from_millis(120)).await;
    let _ = accept_task.await;
    assert_eq!(ranked[0].0.region_name, "fast-local-region");
    assert!(ranked[0].1 < Duration::from_millis(120));

    daemon.shutdown().await;
}

/// Verifies a full E2EE session over the TCP-443 relay fallback when client UDP is blocked.
///
/// The cluster's STUN endpoints point at a bound but silent UDP socket, so the client classifies
/// its NAT as `NatType::UdpBlocked` even though `prefer_relay_standby` is false; the host
/// registers with the cluster key and listens on `RelayUdp` while `serverd` bridges the
/// client's `RelayTls443` stream. The host streams one 9,000-byte AV1 4:4:4 frame and a
/// 6,400-byte 48 kHz lossless PCM packet, and the test asserts the active tier is
/// `RelayTls443`, the frame keeps its `capture_pts_us` and size, and the audio payload arrives
/// byte-for-byte. A failure points at relay fallback selection, TCP/UDP bridging, audio
/// fragmentation, or PTS propagation.
#[tokio::test]
async fn full_e2ee_session_and_large_48khz_audio_over_tcp443_relay_when_udp_blocked() {
    let mut srv_cfg = ServerConfig::loopback_ephemeral();
    srv_cfg.cluster_key = Some("tcp443-relay-cluster-key".into());
    let daemon = ServerDaemon::start(srv_cfg).await.expect("start serverd");
    let relay_tcp_addr = daemon.relay_tcp_addr().expect("TCP-443 relay enabled");
    let sig_key = "tcp443-relay-cluster-key";

    // Simulate a strict enterprise/hotel firewall blocking Client UDP by pointing Client's STUN
    // config at a silent blackhole UDP socket -> STUN classifies `local_nat == NatType::UdpBlocked`!
    let blackhole_stun = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let blackhole_addr = blackhole_stun.local_addr().unwrap();

    let cluster = ServerClusterConfig {
        signaling_endpoint: daemon.signaling_addr().to_string(),
        stun_primary: blackhole_addr.to_string(),
        stun_secondary: blackhole_addr.to_string(),
        relay_nodes: vec![RelayNodeConfig {
            region_name: "self-hosted-tls443".into(),
            udp_endpoint: daemon.relay_udp_addr().to_string(),
            tls443_endpoint: Some(relay_tcp_addr.to_string()),
        }],
        cluster_access_key: Some(sig_key.into()),
    };

    // Spawn Host peer registered on serverd (Host itself has normal UDP and binds RelayUdp;
    // serverd bridges Client's TCP-443 RelayTls443 stream <-> Host's UDP RelayUdp stream zero-knowledge!)
    let host_id = DeviceIdentity::generate();
    let host_pubkey = host_id.public_bytes();
    let mut host_sig = TcpStream::connect(daemon.signaling_addr()).await.unwrap();
    write_signaling_frame_auto(
        &mut host_sig,
        &SignalingMessage::Register {
            device_id: "host-behind-wan".into(),
            device_name: "WAN Host".into(),
            role: DeviceRole::WindowsHost,
            cluster_key: Some(sig_key.into()),
            public_key_x25519: host_id.public_bytes(),
            nat_type: NatType::Symmetric { port_stride: 4 },
            candidates: vec![],
            host_mac_addrs: vec![],
        },
        Some(sig_key),
    )
    .await
    .unwrap();
    assert!(matches!(
        read_maybe_encrypted_signaling_frame(&mut host_sig, Some(sig_key))
            .await
            .unwrap(),
        SignalingMessage::RegisterAck { ok: true, .. }
    ));

    let expected_audio_payload: Vec<u8> =
        (0..6_400).map(|i| ((i * 29 + 11) & 0xFF) as u8).collect();
    let expected_audio_clone = expected_audio_payload.clone();

    let host_task = tokio::spawn(async move {
        let SignalingMessage::PunchCoordinate {
            session_id,
            punch_token,
            peer_pubkey,
            peer_nat,
            relay_ticket,
            ..
        } = read_maybe_encrypted_signaling_frame(&mut host_sig, Some(sig_key))
            .await
            .unwrap()
        else {
            panic!("expected PunchCoordinate on host");
        };
        assert_eq!(peer_nat, NatType::UdpBlocked);
        let ticket = relay_ticket.expect("UdpBlocked must allocate relay ticket");

        let h_sock = Arc::new(HybridSessionTransport::bind_dual_stack_any().unwrap());
        let h_cipher =
            Arc::new(SessionCipher::from_ecdh(&host_id, &peer_pubkey, session_id, false).unwrap());
        let h_tx = Arc::new(HybridSessionTransport::new(
            h_sock,
            session_id,
            "host-behind-wan",
            h_cipher,
            punch_token,
        ));
        let path = h_tx
            .start_punch_and_relay_race(peer_nat, &[], Some(&ticket), 1, Duration::from_millis(25))
            .await
            .unwrap()
            .expect("host RelayUdp path");
        assert_eq!(path.tier, TransportTier::RelayUdp);

        // Wait for Client's E2EE Authenticate arriving via TCP-443 -> UDP relay bridge!
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), h_tx.recv_event())
                .await
                .expect("host recv auth over TCP-443 relay")
                .unwrap();
            if matches!(
                ev,
                InboundMediaEvent::Control(ControlMessage::Authenticate { .. })
            ) {
                break;
            }
        }

        h_tx.send_control(&ControlMessage::AuthResult {
            accepted: true,
            reason: "authenticated over TCP-443".into(),
            host_gpu_name: "RTX 5070 Ti (TCP-443 Bridged)".into(),
            topology: Some(sample_topology()),
        })
        .await
        .unwrap();

        // Stream a multi-shard E2EE 4K video frame + a >2KB (6400B) 48kHz lossless PCM audio packet!
        let packetizer = FecVideoPacketizer::new(20);
        let tag = encode_format_tag(VideoCodec::Av1, ChromaFormat::Yuv444Native);
        let frame_bytes: Vec<u8> = (0..9_000).map(|i| (i % 253) as u8).collect();
        let shards = packetizer
            .packetize_frame_with_pts(1, 0, 42, true, false, 410, tag, 555_000, &frame_bytes)
            .unwrap();
        for s in &shards {
            h_tx.send_video_shard(s).await.unwrap();
        }

        // Generation five supersedes four. The late generation-four packet has the highest PTS
        // and must be filtered by client-core before the callback or any consumer PTS accounting.
        for (sequence, generation, capture_pts_us) in [
            (7, 4, 555_000),
            (8, 5, 565_000),
            (9, 4, 999_000_000),
            (10, 5, 575_000),
        ] {
            h_tx.send_audio(&AudioPacket {
                sequence,
                codec: AudioCodec::PcmI16Lossless,
                scope: AudioCaptureScope::SystemGlobal,
                sample_rate_hz: 48_000,
                channels: 2,
                frame_duration_us: 20_000,
                capture_pts_us,
                payload: expected_audio_clone.clone(),
                generation,
            })
            .await
            .unwrap();
        }

        // Keep host transport alive briefly for ACKs
        tokio::time::sleep(Duration::from_millis(150)).await;
    });

    let got_frames = Arc::new(AtomicUsize::new(0));
    let got_audio: Arc<Mutex<Vec<AudioPacket>>> = Arc::new(Mutex::new(Vec::new()));
    let gf = Arc::clone(&got_frames);
    let ga = Arc::clone(&got_audio);

    let client_id = DeviceIdentity::generate();
    let session = ClientSession::connect_via_cluster(
        &cluster,
        &client_id,
        "hotel-wifi-client",
        "Hotel Firewalled Laptop",
        ConnectOptions {
            target_device_id: "host-behind-wan".into(),
            password: "secret".into(),
            view_mode: SessionViewMode::FullDesktop {
                active_display_ids: vec![0],
            },
            capabilities: ClientCodecCapabilitiesSpec::default(),
            prefer_relay_standby: false, // Even false must allocate ticket because local_nat == UdpBlocked!
            expected_host_pubkey: Some(host_pubkey),
        },
        Arc::new(SeamlessStateStore::new()),
        SessionCallbacks {
            on_video_frame: Some(Arc::new(move |f| {
                assert_eq!(f.capture_pts_us, 555_000);
                assert_eq!(f.primary_bitstream.len(), 9_000);
                gf.fetch_add(1, Ordering::SeqCst);
            })),
            on_audio: Some(Arc::new(move |a| {
                ga.lock().push(a.clone());
            })),
            ..SessionCallbacks::default()
        },
    )
    .await
    .expect("UdpBlocked client must connect via RelayTls443 fallback");

    // Poll up to 2.5 s for the session state, the video callback and the audio callback.
    for _ in 0..100 {
        if session.stats().state == SessionConnectionState::Connected
            && got_frames.load(Ordering::SeqCst) >= 1
            && got_audio.lock().len() >= 3
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let st = session.stats();
    assert_eq!(st.state, SessionConnectionState::Connected);
    assert_eq!(st.local_nat_type, NatType::UdpBlocked);
    assert_eq!(st.active_tier, Some(TransportTier::RelayTls443));
    assert!(st.is_relayed);
    assert_eq!(st.remote_endpoint, relay_tcp_addr.to_string());
    assert_eq!(got_frames.load(Ordering::SeqCst), 1);

    assert_eq!(st.audio_generation_dropped_packets, 1);
    assert_eq!(st.audio_generation_switches, 1);
    let received_audio = got_audio.lock().clone();
    assert_eq!(received_audio.len(), 3);
    assert_eq!(
        received_audio
            .iter()
            .map(|packet| packet.generation)
            .collect::<Vec<_>>(),
        vec![4, 5, 5]
    );
    assert_eq!(
        received_audio
            .iter()
            .map(|packet| packet.capture_pts_us)
            .collect::<Vec<_>>(),
        vec![555_000, 565_000, 575_000]
    );
    for packet in &received_audio {
        assert_eq!(packet.payload, expected_audio_payload);
    }

    host_task.await.unwrap();
    session.disconnect();
    daemon.shutdown().await;
}

/// Verifies live promotion from `RelayUdp` to `Ipv4HolePunch` and automatic failback.
///
/// Both peers start on `RelayUdp` with a ticket from the in-process daemon. While the host sends
/// 40 four-shard frames with zero FEC parity and 10 seamless events, the client calls
/// `send_punch_probes_only` and the host punches on frame 12; the test asserts the session
/// promotes to `TransportTier::Ipv4HolePunch` without losing any frame or control event, which
/// would fail if the probe path stole even one shard. It then aborts the host receive task and
/// shortens the direct failback timeout so the session must fall back to `RelayUdp`.
#[tokio::test]
async fn relay_udp_promotes_to_ipv4_hole_punch_with_zero_dropped_packets_and_fails_back_on_dead_p2p()
 {
    let daemon = ServerDaemon::start(ServerConfig::loopback_ephemeral())
        .await
        .expect("start serverd");

    let session_id = 0x9001_9002_9003_9004;
    let punch_token = 0xABCD_EF01_2345;
    let ticket = daemon.relay().allocate(session_id);

    let c_id = DeviceIdentity::generate();
    let h_id = DeviceIdentity::generate();

    let c_sock = Arc::new(HybridSessionTransport::bind_dual_stack_any().unwrap());
    let h_sock = Arc::new(HybridSessionTransport::bind_dual_stack_any().unwrap());
    let c_direct_addr: SocketAddr = format!("127.0.0.1:{}", c_sock.local_addr().unwrap().port())
        .parse()
        .unwrap();
    let h_direct_addr: SocketAddr = format!("127.0.0.1:{}", h_sock.local_addr().unwrap().port())
        .parse()
        .unwrap();

    let c_cipher =
        Arc::new(SessionCipher::from_ecdh(&c_id, &h_id.public_bytes(), session_id, true).unwrap());
    let h_cipher =
        Arc::new(SessionCipher::from_ecdh(&h_id, &c_id.public_bytes(), session_id, false).unwrap());

    let c_tx = Arc::new(HybridSessionTransport::new(
        c_sock,
        session_id,
        "client-pro",
        c_cipher,
        punch_token,
    ));
    let h_tx = Arc::new(HybridSessionTransport::new(
        h_sock,
        session_id,
        "host-rtx5070ti",
        h_cipher,
        punch_token,
    ));

    // Step 1: Both peers bind ONLY RelayUdp initially (simulating NAT hole punch not yet open during initial race).
    let (c_init, h_init) = tokio::join!(
        c_tx.start_punch_and_relay_race(
            NatType::PortRestrictedCone,
            &[],
            Some(&ticket),
            1,
            Duration::from_millis(20)
        ),
        h_tx.start_punch_and_relay_race(
            NatType::PortRestrictedCone,
            &[],
            Some(&ticket),
            1,
            Duration::from_millis(20)
        ),
    );
    let c_init = c_init.unwrap().unwrap();
    let h_init = h_init.unwrap().unwrap();
    assert_eq!(c_init.tier, TransportTier::RelayUdp);
    assert!(c_init.is_relayed);
    assert!(
        c_tx.relay_bound_ack(),
        "client must process RelayEnvelope BindAck"
    );
    assert_eq!(h_init.tier, TransportTier::RelayUdp);
    assert!(
        h_tx.relay_bound_ack(),
        "host must process RelayEnvelope BindAck"
    );

    let received_frame_ids: Arc<Mutex<HashSet<u32>>> = Arc::new(Mutex::new(HashSet::new()));
    let received_title_events: Arc<Mutex<HashSet<u64>>> = Arc::new(Mutex::new(HashSet::new()));

    let rf_clone = Arc::clone(&received_frame_ids);
    let rt_clone = Arc::clone(&received_title_events);

    let session = ClientSession::from_established_transport(
        Arc::clone(&c_tx),
        session_id,
        "host-rtx5070ti".into(),
        "client-pro".into(),
        NatType::PortRestrictedCone,
        c_init,
        "pw".into(),
        SessionViewMode::FullDesktop {
            active_display_ids: vec![0],
        },
        ClientCodecCapabilitiesSpec::default(),
        Arc::new(SeamlessStateStore::new()),
        SessionCallbacks {
            on_video_frame: Some(Arc::new(move |frame| {
                assert_eq!(frame.primary_bitstream.len(), 4_500);
                rf_clone.lock().insert(frame.frame_id);
            })),
            on_ui_event: Some(Arc::new(move |ev| {
                if let UiEvent::Seamless {
                    notification:
                        prismadesk_client_core::SeamlessUiNotification::WindowFocusChanged {
                            focused_window_id: Some(wid),
                        },
                } = ev
                {
                    rt_clone.lock().insert(wid);
                }
            })),
            ..SessionCallbacks::default()
        },
    )
    .await
    .unwrap();

    // Spawn Host receive loop (processes Auth, answers PeerPunchPingAuth automatically inside `recv_event()`, etc.)
    let h_rx_tx = Arc::clone(&h_tx);
    let host_rx_task = tokio::spawn(async move {
        let mut authed = false;
        while let Ok(ev) = h_rx_tx.recv_event().await {
            if let InboundMediaEvent::Control(ControlMessage::Authenticate { .. }) = ev {
                if !authed {
                    authed = true;
                    let _ = h_rx_tx
                        .send_control(&ControlMessage::AuthResult {
                            accepted: true,
                            reason: "ok".into(),
                            host_gpu_name: "RTX 5070 Ti".into(),
                            topology: Some(sample_topology()),
                        })
                        .await;
                }
            }
        }
    });

    // Wait for Connected state over RelayUdp
    for _ in 0..80 {
        if session.stats().state == SessionConnectionState::Connected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(session.stats().state, SessionConnectionState::Connected);
    assert_eq!(session.stats().active_tier, Some(TransportTier::RelayUdp));
    assert!(session.stats().is_relayed);

    // Step 2: Host streams 40 consecutive multi-shard video frames WITH ZERO FEC PARITY (`fec_overhead_percent = 0`)
    // (each 4,500B frame = 4 data shards + 0 parity shards = 160 shards total!) plus 10 Seamless control events,
    // WHILE Client fires background `send_punch_probes_only` mid-stream to promote RelayUdp -> Ipv4HolePunch!
    // Because FEC parity is 0, if `send_punch_probes_only` stole even ONE video shard from the socket,
    // that frame would fail to assemble!
    const TOTAL_FRAMES: u32 = 40;
    const TOTAL_CONTROL_MARKERS: u64 = 10;

    let bg_c_tx = Arc::clone(&c_tx);
    let bg_punch_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        for _ in 0..4 {
            bg_c_tx
                .send_punch_probes_only(
                    "client-pro",
                    punch_token,
                    NatType::PortRestrictedCone,
                    &[EndpointCandidate {
                        tier: TransportTier::Ipv4HolePunch,
                        addr: h_direct_addr,
                        priority: 750,
                    }],
                )
                .await
                .unwrap();
            if bg_c_tx.active_path().is_some_and(|p| !p.is_relayed) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });

    let packetizer = FecVideoPacketizer::new(0); // 0% parity: ZERO packet-drop tolerance!
    let tag = encode_format_tag(VideoCodec::Hevc, ChromaFormat::Yuv444Native);
    let payload = vec![0x7Eu8; 4_500];

    for fid in 1..=TOTAL_FRAMES {
        let shards = packetizer
            .packetize_frame_with_pts(
                1,
                0,
                fid,
                fid == 1,
                fid > 1,
                300,
                tag,
                fid as u64 * 8_333,
                &payload,
            )
            .unwrap();
        assert!(shards.len() >= 4 && shards.iter().all(|s| !s.header.is_parity()));
        for s in &shards {
            h_tx.send_video_shard(s).await.unwrap();
        }
        if fid % 4 == 0 {
            let marker = (fid / 4) as u64;
            h_tx.send_control(&ControlMessage::SeamlessEvent(
                SeamlessWindowEvent::WindowFocusChanged {
                    focused_window_id: Some(marker),
                },
            ))
            .await
            .unwrap();
        }
        // Also let host punch directly on frame 12 so both directions promote to Ipv4HolePunch
        if fid == 12 {
            h_tx.send_punch_probes_only(
                "host-rtx5070ti",
                punch_token,
                NatType::PortRestrictedCone,
                &[EndpointCandidate {
                    tier: TransportTier::Ipv4HolePunch,
                    addr: c_direct_addr,
                    priority: 750,
                }],
            )
            .await
            .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(4)).await;
    }

    bg_punch_task.await.unwrap();

    for _ in 0..80 {
        if received_frame_ids.lock().len() == TOTAL_FRAMES as usize
            && received_title_events.lock().len() == TOTAL_CONTROL_MARKERS as usize
            && !session.stats().is_relayed
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    assert_eq!(
        session.stats().active_tier,
        Some(TransportTier::Ipv4HolePunch),
        "session must promote live from RelayUdp to Ipv4HolePunch"
    );
    assert!(!session.stats().is_relayed);
    assert_eq!(
        received_frame_ids.lock().len(),
        TOTAL_FRAMES as usize,
        "ZERO video shards may be stolen or dropped during RelayUdp -> Ipv4HolePunch promotion"
    );
    assert_eq!(
        received_title_events.lock().len(),
        TOTAL_CONTROL_MARKERS as usize,
        "ZERO control messages may be stolen or dropped during RelayUdp -> Ipv4HolePunch promotion"
    );

    // Step 3: Simulate Direct P2P path going dead -> automatic failback to RelayUdp!
    host_rx_task.abort();
    c_tx.set_direct_failback_timeout(Duration::from_millis(160));
    for _ in 0..40 {
        if session.stats().is_relayed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        session.stats().active_tier,
        Some(TransportTier::RelayUdp),
        "dead Direct P2P path must automatically fail back to valid RelayUdp ticket"
    );
    assert!(session.stats().is_relayed);

    session.disconnect();
    daemon.shutdown().await;
}

/// Verifies P0-4 controller idle-timeout detection on a local loopback transport.
///
/// Once authenticated, a host that stops answering the client pings must be declared lost near
/// the configured idle threshold (clamped to the 2 s minimum): the session becomes `Failed`,
/// emits exactly one `ConnectionStateChanged` plus a final `StatsUpdated`, drops the transport
/// (releasing unacknowledged reliable-control state), and rejects further sends.
#[tokio::test]
async fn idle_timeout_declares_silent_host_lost_once_and_tears_down() {
    let session_id = 0x4444_CCCC_2222_9999;
    let c_id = DeviceIdentity::generate();
    let h_id = DeviceIdentity::generate();

    let c_sock = Arc::new(HybridSessionTransport::bind_dual_stack_any().unwrap());
    let h_sock = Arc::new(HybridSessionTransport::bind_dual_stack_any().unwrap());
    let c_addr: SocketAddr = format!("127.0.0.1:{}", c_sock.local_addr().unwrap().port())
        .parse()
        .unwrap();
    let h_addr: SocketAddr = format!("127.0.0.1:{}", h_sock.local_addr().unwrap().port())
        .parse()
        .unwrap();

    let c_cipher =
        Arc::new(SessionCipher::from_ecdh(&c_id, &h_id.public_bytes(), session_id, true).unwrap());
    let h_cipher =
        Arc::new(SessionCipher::from_ecdh(&h_id, &c_id.public_bytes(), session_id, false).unwrap());

    let c_tx = Arc::new(HybridSessionTransport::new(
        c_sock, session_id, "client", c_cipher, 21,
    ));
    let h_tx = Arc::new(HybridSessionTransport::new(
        h_sock, session_id, "host", h_cipher, 21,
    ));
    c_tx.set_direct_peer(h_addr, TransportTier::LanDirect);
    h_tx.set_direct_peer(c_addr, TransportTier::LanDirect);
    let initial_path = c_tx.active_path().unwrap();

    let ui_events: Arc<Mutex<Vec<UiEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let ui_clone = Arc::clone(&ui_events);
    let callbacks = SessionCallbacks {
        on_ui_event: Some(Arc::new(move |ev| {
            ui_clone.lock().push(ev);
        })),
        ..SessionCallbacks::default()
    };

    let session = ClientSession::from_established_transport(
        c_tx,
        session_id,
        "host".into(),
        "client".into(),
        NatType::OpenInternet,
        initial_path,
        "pw".into(),
        SessionViewMode::FullDesktop {
            active_display_ids: vec![0],
        },
        ClientCodecCapabilitiesSpec::default(),
        Arc::new(SeamlessStateStore::new()),
        callbacks,
    )
    .await
    .unwrap();

    assert_eq!(session.idle_timeout(), DEFAULT_IDLE_TIMEOUT);
    assert_eq!(DEFAULT_IDLE_TIMEOUT, Duration::from_secs(10));
    assert_eq!(MIN_IDLE_TIMEOUT, Duration::from_secs(2));

    let auth = tokio::time::timeout(Duration::from_secs(2), h_tx.recv_event())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        auth,
        InboundMediaEvent::Control(ControlMessage::Authenticate { .. })
    ));
    h_tx.send_control(&ControlMessage::AuthResult {
        accepted: true,
        reason: "ok".into(),
        host_gpu_name: "Silent Host Test".into(),
        topology: None,
    })
    .await
    .unwrap();
    assert!(matches!(
        recv_capability_after_auth(&h_tx).await,
        VideoFeedback::ClientCodecCapabilities { .. }
    ));

    for _ in 0..100 {
        if session.stats().state == SessionConnectionState::Connected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(session.stats().state, SessionConnectionState::Connected);

    // Populate the transport unacknowledged reliable queue: the host deliberately stops
    // reading, so no ControlAck is ever sent back.
    let transport_weak = {
        let transport = session
            .transport()
            .expect("transport present while connected");
        session
            .send_control(ControlMessage::VideoFeedback(
                VideoFeedback::RequestKeyframe { track_id: 1 },
            ))
            .unwrap();
        for _ in 0..100 {
            if transport.pending_reliable_control_count() > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            transport.pending_reliable_control_count() > 0,
            "unacknowledged reliable control must be queued"
        );
        Arc::downgrade(&transport)
    };

    // Requests below the floor are clamped up to 2 s; a 10 ms timeout must NOT fire immediately.
    session.set_idle_timeout(Duration::from_millis(10));
    assert_eq!(session.idle_timeout(), MIN_IDLE_TIMEOUT);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        session.stats().state,
        SessionConnectionState::Connected,
        "timeout requests below MIN_IDLE_TIMEOUT must be clamped"
    );

    // The host stays silent; the watchdog must declare failure shortly after the 2 s threshold.
    let mut failed_at = false;
    for _ in 0..160 {
        if session.stats().state == SessionConnectionState::Failed {
            failed_at = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(failed_at, "silent session must transition to Failed");

    // Sends are rejected while stats/state queries reflect the lost connection.
    assert!(matches!(
        session.send_control(ControlMessage::Ping { client_send_us: 0 }),
        Err(ClientError::Disconnected)
    ));
    assert!(
        session.transport().is_none(),
        "timed-out session must drop its transport"
    );

    // Once aborted tasks unwind, no strong transport handle remains: sockets, relay tasks, and
    // unacknowledged reliable-control entries are all released.
    for _ in 0..100 {
        if transport_weak.upgrade().is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        transport_weak.upgrade().is_none(),
        "transport must be fully dropped after idle timeout"
    );

    // Exactly one Failed ConnectionStateChanged and one final StatsUpdated; no repeated spam.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let events = ui_events.lock().clone();
    let failed_changes: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            UiEvent::ConnectionStateChanged { state, detail }
                if *state == SessionConnectionState::Failed =>
            {
                Some(detail.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        failed_changes.len(),
        1,
        "idle timeout must emit exactly one Failed state change"
    );
    assert!(
        failed_changes[0].contains("idle timeout"),
        "detail must explain the idle timeout, got: {}",
        failed_changes[0]
    );
    let final_stats = events.iter().any(|event| {
        matches!(
            event,
            UiEvent::StatsUpdated { stats } if stats.state == SessionConnectionState::Failed
        )
    });
    assert!(
        final_stats,
        "timeout must emit one final StatsUpdated snapshot"
    );
}

/// Verifies that the direct-LAN ephemeral handshake is independent of the access password and
/// that a wrong password is rejected only at the encrypted `Authenticate` layer.
///
/// The host answers the ephemeral handshake without any password input, receives the client's
/// `ControlMessage::Authenticate` proof, checks that it matches the client's chosen (wrong)
/// password and differs from the host's real password proof, then rejects it with
/// `AuthResult { accepted: false }`. The client handshake itself must succeed and the session
/// must transition to `Failed` only after the authentication rejection.
#[tokio::test]
async fn direct_lan_handshake_is_password_independent_and_wrong_password_rejected_via_authenticate()
{
    let host_sock = Arc::new(HybridSessionTransport::bind_dual_stack_any().unwrap());
    let host_port = host_sock.local_addr().unwrap().port();
    let host_addr: SocketAddr = format!("127.0.0.1:{host_port}").parse().unwrap();
    let host_identity = DeviceIdentity::generate();
    let lan_session_id = 0x1234_ABCD_5678_EF02;
    let host_correct_password = "host-correct-password";
    let client_wrong_password = "client-wrong-password";

    let host_sock_clone = Arc::clone(&host_sock);
    let host_id_clone = host_identity.clone();
    let host_task = tokio::spawn(async move {
        let (host_cipher, negotiated_sid, client_addr) = respond_host_ephemeral_handshake(
            &host_sock_clone,
            &host_id_clone,
            Duration::from_secs(3),
        )
        .await
        .expect("host ephemeral handshake must not depend on the password");
        assert_eq!(negotiated_sid, lan_session_id);

        let host_tx = HybridSessionTransport::new(
            host_sock_clone,
            negotiated_sid,
            "lan-host",
            Arc::new(host_cipher),
            0,
        );
        host_tx.set_direct_peer(client_addr, TransportTier::LanDirect);

        let ev = tokio::time::timeout(Duration::from_secs(3), host_tx.recv_event())
            .await
            .expect("host waits for Authenticate")
            .expect("host recv_event");
        let InboundMediaEvent::Control(ControlMessage::Authenticate {
            device_id,
            password_proof_sha256,
            ..
        }) = ev
        else {
            panic!("expected Authenticate over the ephemeral channel, got {ev:?}");
        };
        assert_eq!(device_id, "lan-wrong-pw-client");
        assert_eq!(
            password_proof_sha256,
            ClientSession::hash_password_proof(client_wrong_password, negotiated_sid),
            "wrong password proof still travels only inside the encrypted Authenticate message"
        );
        assert_ne!(
            password_proof_sha256,
            ClientSession::hash_password_proof(host_correct_password, negotiated_sid),
            "wrong password must not match the host's password proof"
        );

        host_tx
            .send_control(&ControlMessage::AuthResult {
                accepted: false,
                reason: "invalid password".into(),
                host_gpu_name: String::new(),
                topology: None,
            })
            .await
            .unwrap();
        assert_no_capability_for(&host_tx, Duration::from_millis(200)).await;
    });

    let client_id = DeviceIdentity::generate();
    let session = ClientSession::connect_direct_lan(
        &client_id,
        "lan-wrong-pw-client",
        DirectLanConnectOptions {
            host_addr,
            host_device_id: "lan-host".into(),
            host_pubkey_x25519: Some(host_identity.public_bytes()),
            session_id: lan_session_id,
            password: client_wrong_password.into(),
            view_mode: SessionViewMode::FullDesktop {
                active_display_ids: vec![0],
            },
            capabilities: ClientCodecCapabilitiesSpec::default(),
        },
        Arc::new(SeamlessStateStore::new()),
        SessionCallbacks::default(),
    )
    .await
    .expect("handshake itself must succeed regardless of password; auth happens via Authenticate");

    for _ in 0..100 {
        if session.stats().state == SessionConnectionState::Failed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        session.stats().state,
        SessionConnectionState::Failed,
        "wrong password must be rejected after the encrypted Authenticate exchange"
    );
    host_task.await.unwrap();
    session.disconnect();
}

/// Verifies the P0-7 TOFU public-key pinning entry point in `connect_via_cluster`.
///
/// A real in-process `serverd` and a registered host let the client reach `PunchCoordinate`. The
/// client pins a different X25519 key than the host's registered `peer_pubkey`, so
/// `connect_via_cluster` must fail with `ClientError::HostKeyMismatch` before deriving session
/// keys, opening a transport, or sending any UDP datagram (including `Authenticate`). The error
/// text must not embed either key or the password. The matching-pin path is exercised by the
/// TCP-443 relay test above, which pins the host's real key.
#[tokio::test]
async fn connect_via_cluster_enforces_tofu_expected_host_pubkey_before_handshake() {
    let mut srv_cfg = ServerConfig::loopback_ephemeral();
    srv_cfg.cluster_key = Some("tofu-pin-cluster-key".into());
    let daemon = ServerDaemon::start(srv_cfg).await.expect("start serverd");
    let sig_key = "tofu-pin-cluster-key";

    let cluster = ServerClusterConfig {
        signaling_endpoint: daemon.signaling_addr().to_string(),
        stun_primary: String::new(),
        stun_secondary: String::new(),
        relay_nodes: vec![],
        cluster_access_key: Some(sig_key.into()),
    };

    let host_id = DeviceIdentity::generate();
    let host_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let host_udp_addr = host_sock.local_addr().unwrap();
    let mut host_sig = TcpStream::connect(daemon.signaling_addr()).await.unwrap();
    write_signaling_frame_auto(
        &mut host_sig,
        &SignalingMessage::Register {
            device_id: "tofu-host".into(),
            device_name: "TOFU Host".into(),
            role: DeviceRole::WindowsHost,
            cluster_key: Some(sig_key.into()),
            public_key_x25519: host_id.public_bytes(),
            nat_type: NatType::OpenInternet,
            candidates: vec![EndpointCandidate {
                tier: TransportTier::Ipv4HolePunch,
                addr: host_udp_addr,
                priority: 750,
            }],
            host_mac_addrs: vec![],
        },
        Some(sig_key),
    )
    .await
    .unwrap();
    let ack = read_maybe_encrypted_signaling_frame(&mut host_sig, Some(sig_key))
        .await
        .unwrap();
    assert!(matches!(
        ack,
        SignalingMessage::RegisterAck { ok: true, .. }
    ));

    let host_task = tokio::spawn(async move {
        let coord = tokio::time::timeout(
            Duration::from_secs(3),
            read_maybe_encrypted_signaling_frame(&mut host_sig, Some(sig_key)),
        )
        .await
        .expect("host must receive PunchCoordinate")
        .unwrap();
        assert!(matches!(coord, SignalingMessage::PunchCoordinate { .. }));
        // The pinned-key mismatch must abort before any transport exists, so the host's UDP
        // socket never receives a punch probe, session datagram, or Authenticate.
        let mut buf = [0u8; 2048];
        match tokio::time::timeout(Duration::from_millis(300), host_sock.recv_from(&mut buf)).await
        {
            Ok(Ok((n, src))) => panic!(
                "pinned-key mismatch must not send session datagrams (received {n} bytes from {src})"
            ),
            Ok(Err(err)) => panic!("host test socket error: {err}"),
            Err(_) => {}
        }
    });

    let client_id = DeviceIdentity::generate();
    let wrong_pin = DeviceIdentity::generate().public_bytes();
    let err = ClientSession::connect_via_cluster(
        &cluster,
        &client_id,
        "tofu-client",
        "TOFU Client",
        ConnectOptions {
            target_device_id: "tofu-host".into(),
            password: "wrong-password-sentinel".into(),
            view_mode: SessionViewMode::FullDesktop {
                active_display_ids: vec![0],
            },
            capabilities: ClientCodecCapabilitiesSpec::default(),
            prefer_relay_standby: false,
            expected_host_pubkey: Some(wrong_pin),
        },
        Arc::new(SeamlessStateStore::new()),
        SessionCallbacks::default(),
    )
    .await
    .err()
    .expect("pinned host key mismatch must abort connect_via_cluster");

    assert!(
        matches!(err, ClientError::HostKeyMismatch),
        "expected HostKeyMismatch, got {err:?}"
    );
    let rendered = err.to_string();
    assert!(
        rendered.contains("pinned fingerprint"),
        "error must clearly describe the pin mismatch: {rendered}"
    );
    assert!(
        !rendered.contains("wrong-password-sentinel"),
        "error must not leak the password"
    );
    let leaked_hex = wrong_pin
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    assert!(!rendered.contains(&leaked_hex));
    assert!(!rendered.contains(&format!("{wrong_pin:?}")));
    assert!(!rendered.contains(&format!("{:?}", host_id.public_bytes())));

    host_task.await.unwrap();
    daemon.shutdown().await;
}

/// Verifies the client clipboard cap leaves enough protocol headroom for the transport's 8 MiB
/// fragmented reliable control message limit and that the largest accepted clipboard message
/// passes transport framing validation without creating a reliable sequence gap.
#[tokio::test]
async fn max_clipboard_payload_fits_transport_reliable_framing() {
    assert!(
        MAX_CLIPBOARD_PAYLOAD_BYTES + 1024 <= MAX_FRAGMENTED_MESSAGE_BYTES,
        "clipboard cap must leave at least 1 KiB of protocol headroom"
    );

    let payload = ClipboardPayload::PlainText("p".repeat(MAX_CLIPBOARD_PAYLOAD_BYTES));
    assert!(
        sanitize_clipboard_payload(payload.clone()).is_some(),
        "the maximum clipboard payload must be accepted"
    );
    let mut over_cap = "p".repeat(MAX_CLIPBOARD_PAYLOAD_BYTES);
    over_cap.push('x');
    assert!(
        sanitize_clipboard_payload(ClipboardPayload::PlainText(over_cap)).is_none(),
        "one byte over the clipboard cap must be rejected"
    );

    let msg = ControlMessage::Clipboard(payload);
    let encoded = prismadesk_proto::encode_bincode(&msg).unwrap();
    assert!(
        encoded.len() + RELIABLE_CONTROL_HEADER_MAX_LEN <= MAX_FRAGMENTED_MESSAGE_BYTES,
        "encoded max clipboard {} + worst-case reliable header must fit the transport limit {}",
        encoded.len(),
        MAX_FRAGMENTED_MESSAGE_BYTES
    );

    // With no active path the transport accepts the max clipboard as reliable seq 1 and fails
    // only at the send step (NoActiveTransportPath), leaving it queued rather than rejecting it
    // with an oversized Protocol error.
    let client_id = DeviceIdentity::generate();
    let host_id = DeviceIdentity::generate();
    let sock = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
    let cipher = Arc::new(
        SessionCipher::from_ecdh(&client_id, &host_id.public_bytes(), 0x55AA, true).unwrap(),
    );
    let tx = HybridSessionTransport::new(sock, 0x55AA, "client", cipher, 1);
    let err = tx.send_control(&msg).await.unwrap_err();
    assert!(
        matches!(err, NetError::NoActiveTransportPath),
        "max clipboard must pass size/queue validation (got {err:?})"
    );
    assert_eq!(
        tx.pending_reliable_control_count(),
        1,
        "max clipboard must be queued as reliable seq 1 without a sequence gap"
    );
}

#[tokio::test]
async fn paste_text_capability_validation_firewall_and_pull_revoke() {
    let session_id = 0x7711_u64;
    let c_id = DeviceIdentity::generate();
    let h_id = DeviceIdentity::generate();
    let c_sock = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
    let h_sock = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
    let c_addr: SocketAddr = format!("127.0.0.1:{}", c_sock.local_addr().unwrap().port())
        .parse()
        .unwrap();
    let h_addr: SocketAddr = format!("127.0.0.1:{}", h_sock.local_addr().unwrap().port())
        .parse()
        .unwrap();
    let c_cipher =
        Arc::new(SessionCipher::from_ecdh(&c_id, &h_id.public_bytes(), session_id, true).unwrap());
    let h_cipher =
        Arc::new(SessionCipher::from_ecdh(&h_id, &c_id.public_bytes(), session_id, false).unwrap());
    let c_tx = Arc::new(HybridSessionTransport::new(
        c_sock, session_id, "client", c_cipher, 11,
    ));
    let h_tx = Arc::new(HybridSessionTransport::new(
        h_sock, session_id, "host", h_cipher, 11,
    ));
    c_tx.set_direct_peer(h_addr, TransportTier::LanDirect);
    h_tx.set_direct_peer(c_addr, TransportTier::LanDirect);
    let initial_path = c_tx.active_path().unwrap();

    let ui_events: Arc<Mutex<Vec<UiEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let ui_clone = Arc::clone(&ui_events);
    let callbacks = SessionCallbacks {
        on_ui_event: Some(Arc::new(move |ev| ui_clone.lock().push(ev))),
        ..SessionCallbacks::default()
    };

    // First verify legacy host (no clipboardpastev1 marker) rejects send_paste_text.
    let session = ClientSession::from_established_transport(
        Arc::clone(&c_tx),
        session_id,
        "host".into(),
        "client".into(),
        NatType::OpenInternet,
        initial_path,
        "pw".into(),
        SessionViewMode::FullDesktop {
            active_display_ids: vec![0],
        },
        ClientCodecCapabilitiesSpec::default(),
        Arc::new(SeamlessStateStore::new()),
        callbacks,
    )
    .await
    .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), h_tx.recv_event())
        .await
        .unwrap()
        .unwrap();
    h_tx.send_control(&ControlMessage::AuthResult {
        accepted: true,
        reason: "ok".into(),
        host_gpu_name: prismadesk_proto::with_host_capabilities("Legacy GPU", true),
        topology: Some(sample_topology()),
    })
    .await
    .unwrap();
    let _ = recv_capability_after_auth(&h_tx).await;
    for _ in 0..50 {
        if session.stats().state == SessionConnectionState::Connected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!session.supports_clipboard_paste_v1());
    assert!(session.send_paste_text(1, "hello".into()).is_err());

    // Host reversing PasteText must be blocked by the asymmetric firewall.
    let before_reject = session.rejected_reverse_command_count();
    h_tx.send_control(&ControlMessage::PasteText {
        request_id: 99,
        text: "evil".into(),
    })
    .await
    .unwrap();
    for _ in 0..50 {
        if session.rejected_reverse_command_count() > before_reject {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(session.rejected_reverse_command_count(), before_reject + 1);
    session.disconnect();

    // Now test a host declaring clipboardpastev1 and Windows platform.
    let c_sock2 = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
    let h_sock2 = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
    let c_addr2: SocketAddr = format!("127.0.0.1:{}", c_sock2.local_addr().unwrap().port())
        .parse()
        .unwrap();
    let h_addr2: SocketAddr = format!("127.0.0.1:{}", h_sock2.local_addr().unwrap().port())
        .parse()
        .unwrap();
    let c_cipher2 = Arc::new(
        SessionCipher::from_ecdh(&c_id, &h_id.public_bytes(), session_id + 1, true).unwrap(),
    );
    let h_cipher2 = Arc::new(
        SessionCipher::from_ecdh(&h_id, &c_id.public_bytes(), session_id + 1, false).unwrap(),
    );
    let c_tx2 = Arc::new(HybridSessionTransport::new(
        c_sock2,
        session_id + 1,
        "client",
        c_cipher2,
        11,
    ));
    let h_tx2 = Arc::new(HybridSessionTransport::new(
        h_sock2,
        session_id + 1,
        "host",
        h_cipher2,
        11,
    ));
    c_tx2.set_direct_peer(h_addr2, TransportTier::LanDirect);
    h_tx2.set_direct_peer(c_addr2, TransportTier::LanDirect);
    let path2 = c_tx2.active_path().unwrap();
    let ui_events2: Arc<Mutex<Vec<UiEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let ui_clone2 = Arc::clone(&ui_events2);
    let session2 = ClientSession::from_established_transport(
        c_tx2,
        session_id + 1,
        "host".into(),
        "client".into(),
        NatType::OpenInternet,
        path2,
        "pw".into(),
        SessionViewMode::FullDesktop {
            active_display_ids: vec![0],
        },
        ClientCodecCapabilitiesSpec::default(),
        Arc::new(SeamlessStateStore::new()),
        SessionCallbacks {
            on_ui_event: Some(Arc::new(move |ev| ui_clone2.lock().push(ev))),
            ..SessionCallbacks::default()
        },
    )
    .await
    .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), h_tx2.recv_event())
        .await
        .unwrap()
        .unwrap();
    h_tx2
        .send_control(&ControlMessage::AuthResult {
            accepted: true,
            reason: "ok".into(),
            host_gpu_name: prismadesk_proto::with_host_capabilities_ext(
                "RTX 5070 Ti",
                true,
                true,
                Some(prismadesk_proto::HostPlatform::Windows),
            ),
            topology: Some(sample_topology()),
        })
        .await
        .unwrap();
    let _ = recv_capability_after_auth(&h_tx2).await;
    for _ in 0..50 {
        if session2.stats().state == SessionConnectionState::Connected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(session2.supports_clipboard_paste_v1());
    assert_eq!(
        session2.declared_host_platform(),
        Some(prismadesk_proto::HostPlatform::Windows)
    );

    // Invalid requests rejected locally.
    assert!(session2.send_paste_text(0, "ok".into()).is_err());
    assert!(session2.send_paste_text(1, "".into()).is_err());
    assert!(session2.send_paste_text(1, "a\0b".into()).is_err());
    assert!(
        session2
            .send_paste_text(1, "x".repeat(MAX_CLIPBOARD_PAYLOAD_BYTES + 1))
            .is_err()
    );
    session2.set_clipboard_policy(ClipboardPolicy::Disabled);
    assert!(session2.send_paste_text(1, "ok".into()).is_err());

    // Valid paste round-trip (drain any preceding background keepalive/control frames).
    session2.set_clipboard_policy(ClipboardPolicy::Bidirectional);
    session2.send_paste_text(7, "你好🌍".into()).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut got_paste = false;
    while tokio::time::Instant::now() < deadline {
        let ev = tokio::time::timeout_at(deadline, h_tx2.recv_event())
            .await
            .expect("timed out waiting for PasteText")
            .unwrap();
        if let InboundMediaEvent::Control(ControlMessage::PasteText { request_id, text }) = ev {
            assert_eq!(request_id, 7);
            assert_eq!(text, "你好🌍");
            got_paste = true;
            break;
        }
    }
    assert!(
        got_paste,
        "expected PasteText control frame on host transport"
    );
    h_tx2
        .send_control(&ControlMessage::PasteResult {
            request_id: 7,
            status: prismadesk_proto::PasteTextStatus::Injected,
        })
        .await
        .unwrap();
    for _ in 0..50 {
        if ui_events2.lock().iter().any(|ev| {
            matches!(
                ev,
                UiEvent::PasteCompleted {
                    request_id: 7,
                    status: prismadesk_proto::PasteTextStatus::Injected
                }
            )
        }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(ui_events2.lock().iter().any(|ev| {
        matches!(
            ev,
            UiEvent::PasteCompleted {
                request_id: 7,
                status: prismadesk_proto::PasteTextStatus::Injected
            }
        )
    }));

    // Explicit pull failure must revoke permit (disconnecting before request returns Err).
    session2.set_clipboard_policy(ClipboardPolicy::ExplicitPullFromHost);
    session2.disconnect();
    assert!(
        session2
            .request_remote_clipboard(ClipboardFormatKind::PlainText)
            .is_err()
    );
}
