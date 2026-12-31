//! Signaling, STUN, wake, power, and authenticated session control messages.
//!
//! [`SignalingMessage`] is exchanged with `prismadesk-serverd` for registration, peer discovery,
//! hole-punch coordination, relay allocation, and remote wakeup. [`StunProbeMessage`] travels over
//! `ChannelKind::StunProbe`, [`RelayControlPacket`] over `ChannelKind::RelayEnvelope`, and
//! [`ControlMessage`] over `ChannelKind::Control` inside the end-to-end encrypted UDP session.
//!
//! Messages are serialized with bincode (signaling frames carry a big-endian `u32` length prefix),
//! so enum variant order and field layout are compatibility-sensitive.

use std::net::SocketAddr;

use serde::{Deserialize, Serialize};

use crate::{
    AudioCodec, ClipboardFormatKind, ClipboardPayload, DisplayMappingReport, DisplayTopology,
    InputEvent, PasteTextStatus, SeamlessClientCommand, SeamlessWindowEvent, SessionViewMode,
    VideoFeedback, VideoTrackConfig, VirtualDisplayCommand,
};

/// Detected NAT mapping behavior from dual-port STUN probing (no Tailscale required).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NatType {
    /// No NAT is present; the device is directly reachable.
    OpenInternet,
    /// Full-cone NAT.
    FullCone,
    /// Address-restricted cone NAT.
    RestrictedCone,
    /// Port-restricted cone NAT.
    PortRestrictedCone,
    /// Symmetric NAT with measured port allocation stride (the delta between consecutive
    /// destination mappings), enabling deterministic port prediction + controlled Birthday-Paradox
    /// hole punching!
    Symmetric {
        /// Port stride between consecutive destination mappings.
        port_stride: i16,
    },
    /// UDP is blocked or blackholed.
    UdpBlocked,
}

/// Connection priority ladder used by Happy Eyeballs; lower discriminants are preferred.
///
/// The explicit discriminants are part of the wire contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum TransportTier {
    /// Tier 0: Same-subnet LAN direct UDP (mDNS / local interface match) — <2ms, 100-300Mbps Lossless 4:4:4.
    LanDirect = 0,
    /// Tier 1: End-to-end Global Unicast IPv6 UDP hole punch — bypasses carrier IPv4 CGNAT completely.
    Ipv6Direct = 1,
    /// Tier 2: Router UPnP / NAT-PMP / PCP port mapping.
    UpnpMapped = 2,
    /// Tier 3: Enhanced IPv4 UDP Hole Punching (Cone-to-Cone & Cone-to-Symmetric stride prediction).
    Ipv4HolePunch = 3,
    /// Tier 4a: Self-hosted high-throughput UDP Relay (hot-standby + seamless promotion to P2P).
    RelayUdp = 4,
    /// Tier 4b: Self-hosted TCP-443 fallback Relay for enterprise/hotel UDP-blocked firewall
    /// bypass.
    ///
    /// Despite the name, this is length-prefixed framing over plain TCP on port 443 (not TLS);
    /// all payloads it carries remain end-to-end ChaCha20-Poly1305 encrypted, so the relay never
    /// sees plaintext.
    RelayTls443 = 5,
}

/// A candidate transport endpoint for a device.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EndpointCandidate {
    /// Transport tier used to reach this endpoint.
    pub tier: TransportTier,
    /// Network address of the candidate endpoint.
    pub addr: SocketAddr,
    /// Priority score within the tier; higher values are preferred.
    pub priority: u32,
}

/// Lightweight STUN probe sent over `ChannelKind::StunProbe` to `prismadesk-serverd` primary & secondary ports
/// or directly between peers during simultaneous UDP hole punching.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StunProbeMessage {
    /// Client -> STUN Port 1 or Port 2 to measure external mapped `SocketAddr` and symmetric stride.
    BindingRequest {
        /// Identifier echoed by the matching `BindingResponse`.
        transaction_id: u64,
        /// Device identifier of the requester.
        device_id: String,
    },
    /// STUN Server -> Client returning observed public `SocketAddr` and which server port answered.
    BindingResponse {
        /// Transaction identifier copied from the request.
        transaction_id: u64,
        /// Public address observed by the STUN server.
        mapped_addr: SocketAddr,
        /// Server port that answered the request.
        server_port: u16,
    },
    /// Peer <-> Peer simultaneous UDP hole-punch probe with cryptographic tie-breaker token.
    PeerPunchPing {
        /// Shared token correlating the ping with its pong.
        punch_token: u64,
        /// Device identifier of the sender.
        sender_device_id: String,
        /// Transport tier being probed.
        tier: TransportTier,
        /// Sender timestamp in microseconds.
        send_ts_us: u64,
    },
    /// Reply to a peer hole-punch probe.
    PeerPunchPong {
        /// Shared token copied from the ping.
        punch_token: u64,
        /// Device identifier of the responder.
        responder_device_id: String,
        /// Transport tier being probed.
        tier: TransportTier,
        /// Echo of the ping's `send_ts_us`, in microseconds.
        echo_send_ts_us: u64,
    },
    /// Cryptographically authenticated hole-punch probes keyed by the ECDH session key (`auth_mac`),
    /// preventing on-path attackers who sniff `punch_token` from hijacking `active_path`.
    PeerPunchPingAuth {
        /// Shared token correlating the ping with its pong.
        punch_token: u64,
        /// Device identifier of the sender.
        sender_device_id: String,
        /// Transport tier being probed.
        tier: TransportTier,
        /// Sender timestamp in microseconds.
        send_ts_us: u64,
        /// Authentication MAC (16 bytes) keyed by the session key.
        auth_mac: [u8; 16],
    },
    /// Authenticated reply to a hole-punch probe.
    PeerPunchPongAuth {
        /// Shared token copied from the ping.
        punch_token: u64,
        /// Device identifier of the responder.
        responder_device_id: String,
        /// Transport tier being probed.
        tier: TransportTier,
        /// Echo of the ping's `send_ts_us`, in microseconds.
        echo_send_ts_us: u64,
        /// Authentication MAC (16 bytes) keyed by the session key.
        auth_mac: [u8; 16],
    },
}

/// Role advertised by a device during signaling registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceRole {
    /// Windows host machine that captures and streams the desktop.
    WindowsHost,
    /// Controller client that connects to a host.
    ControllerClient,
    /// Ultra-lightweight LAN daemon (`prismadesk-wake-buddy`) running on OpenWrt/NAS/RaspberryPi
    /// to send WoL Magic Packets and monitor host boot status when the Windows PC is powered off.
    LanWakeBuddy,
}

/// Self-hosted signaling & relay configuration (replaces Tailscale completely).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerClusterConfig {
    /// Primary Rendezvous / Signaling server (`host:21116`).
    pub signaling_endpoint: String,
    /// Primary STUN endpoint (`host:21117`).
    pub stun_primary: String,
    /// Secondary STUN endpoint (`host:21118`) used to measure symmetric port stride.
    pub stun_secondary: String,
    /// One or more self-hosted Relay servers (client measures RTT and selects fastest node).
    pub relay_nodes: Vec<RelayNodeConfig>,
    /// Optional server deployment access key so unauthorized outsiders cannot use private relay bandwidth.
    pub cluster_access_key: Option<String>,
}

/// Configuration for one self-hosted relay node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayNodeConfig {
    /// Human-readable region label for the relay node.
    pub region_name: String,
    /// UDP endpoint of the relay.
    pub udp_endpoint: String,
    /// Optional TCP-443 fallback endpoint of the relay.
    pub tls443_endpoint: Option<String>,
}

/// 3-in-1 Cold-Boot Remote Power-On strategies configured per Windows Host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WakeMethod {
    /// Strategy 1: Dispatch wake command via signaling server to an always-on `prismadesk-wake-buddy`
    /// node on the same LAN, which broadcasts Magic Packet and reports boot progress.
    LanWakeBuddy {
        /// Device ID of the registered LAN wake-buddy node.
        buddy_device_id: String,
        /// Target host MAC address (6 bytes).
        target_mac: [u8; 6],
        /// Broadcast address used for the Wake-on-LAN magic packet.
        broadcast_ip: String,
        /// UDP port used for the Wake-on-LAN magic packet.
        wol_port: u16,
    },
    /// Strategy 2: Direct WAN Wake-on-LAN via router DDNS/port-forward + static ARP binding.
    WanDirectWol {
        /// Dynamic DNS host or address of the router.
        ddns_host: String,
        /// WAN port forwarded to the target's Wake-on-LAN port.
        port: u16,
        /// Target host MAC address (6 bytes).
        target_mac: [u8; 6],
    },
    /// Strategy 3: Smart Plug / HomeAssistant / BMC / Webhook integration (+ BIOS "Restore on AC Power Loss").
    SmartPlugWebhook {
        /// Webhook provider flavor.
        provider: WebhookProvider,
        /// Webhook endpoint URL.
        endpoint_url: String,
        /// Optional bearer token for the webhook request.
        bearer_token: Option<String>,
        /// Provider-specific entity or topic identifier.
        entity_or_topic: String,
        /// If true, performs a 5-second power-off -> power-on cycle to force-recover even a frozen/shutdown PC.
        power_cycle_if_needed: bool,
    },
}

/// Supported webhook provider flavors for [`WakeMethod::SmartPlugWebhook`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WebhookProvider {
    /// Home Assistant REST API.
    HomeAssistantRest,
    /// HTTP bridge to an MQTT broker.
    MqttBrokerHttpBridge,
    /// Generic JSON HTTP POST endpoint.
    GenericJsonPost,
}

/// OS Power & Session 0 commands executed by the Windows Host System Service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostPowerCommand {
    /// Requests a host shutdown.
    Shutdown {
        /// Whether pending operations should be forced.
        force: bool,
        /// Delay before shutdown in seconds.
        delay_secs: u16,
    },
    /// Requests a host reboot.
    Reboot {
        /// Whether pending operations should be forced.
        force: bool,
    },
    /// Puts the host into sleep.
    Sleep,
    /// Puts the host into hibernation.
    Hibernate,
    /// Locks the host workstation.
    LockWorkstation,
    /// Injects SAS (`Ctrl+Alt+Del`) from the Session 0 service to reach the Windows logon/security
    /// screen remotely.
    SendCtrlAltDel,
}

/// Signaling protocol exchanged over TCP/TLS with `prismadesk-serverd`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SignalingMessage {
    /// Registers a device with the signaling server.
    Register {
        /// Stable device identifier.
        device_id: String,
        /// Human-readable device name.
        device_name: String,
        /// Role claimed by the registering device.
        role: DeviceRole,
        /// Optional cluster access key.
        cluster_key: Option<String>,
        /// Device's long-term X25519 public key (32 bytes).
        public_key_x25519: [u8; 32],
        /// Detected NAT mapping behavior.
        nat_type: NatType,
        /// Current transport endpoint candidates.
        candidates: Vec<EndpointCandidate>,
        /// MAC addresses of host network interfaces, six bytes each.
        host_mac_addrs: Vec<[u8; 6]>,
    },
    /// Acknowledges a registration request.
    RegisterAck {
        /// Whether registration succeeded.
        ok: bool,
        /// Address observed by the server for the registering device.
        observed_ip: SocketAddr,
        /// Human-readable server result or error message.
        message: String,
    },
    /// Periodic registration refresh carrying updated candidates and NAT state.
    Heartbeat {
        /// Device identifier being refreshed.
        device_id: String,
        /// Current transport endpoint candidates.
        candidates: Vec<EndpointCandidate>,
        /// Current detected NAT mapping behavior.
        nat_type: NatType,
    },
    /// Acknowledges a heartbeat and returns server time.
    HeartbeatAck {
        /// Server time in milliseconds.
        server_time_ms: u64,
    },
    /// Client requests P2P connection + optional simultaneous Relay hot-standby ticket to target Host.
    ConnectRequest {
        /// Device identifier of the requester.
        requester_id: String,
        /// Device identifier of the target host.
        target_device_id: String,
        /// Requester's X25519 public key (32 bytes).
        requester_pubkey: [u8; 32],
        /// Requester's detected NAT type.
        requester_nat: NatType,
        /// Requester's transport endpoint candidates.
        requester_candidates: Vec<EndpointCandidate>,
        /// Whether to allocate a relay hot-standby ticket alongside the P2P attempt.
        prefer_relay_standby: bool,
    },
    /// Server instructs both peers to start simultaneous UDP hole punching at a synchronized
    /// moment.
    PunchCoordinate {
        /// Session identifier assigned to the connection.
        session_id: u64,
        /// Shared hole-punch token used in peer probes.
        punch_token: u64,
        /// Device identifier of the remote peer.
        peer_device_id: String,
        /// X25519 public key of the remote peer (32 bytes).
        peer_pubkey: [u8; 32],
        /// Detected NAT type of the remote peer.
        peer_nat: NatType,
        /// Transport endpoint candidates of the remote peer.
        peer_candidates: Vec<EndpointCandidate>,
        /// Pre-allocated Relay ticket so client can stream within 800ms if NAT traversal is still racing,
        /// then seamlessly hot-switch to P2P once `PeerPunchPong` succeeds.
        relay_ticket: Option<RelayAllocation>,
    },
    /// Notifies a requester that the target host is offline and reports wake options.
    PeerOffline {
        /// Device identifier of the offline target.
        target_device_id: String,
        /// Last-seen Unix timestamp in seconds, if known.
        last_seen_unix_secs: Option<u64>,
        /// Device IDs of wake-buddy nodes registered for the target.
        registered_wake_buddies: Vec<String>,
    },
    /// Client -> Signaling Server -> `LanWakeBuddy` (plus server-side WAN WoL blast).
    WakeHostRequest {
        /// Device identifier of the requester.
        requester_id: String,
        /// Device identifier of the host to wake.
        target_device_id: String,
        /// Wake strategies to attempt.
        methods: Vec<WakeMethod>,
    },
    /// Signaling Server -> `LanWakeBuddy` instruction to broadcast WoL Magic Packet on LAN.
    BuddyExecuteWol {
        /// Request identifier echoed in `WakeProgressReport`.
        request_id: u64,
        /// Device identifier of the host to wake.
        target_device_id: String,
        /// Target host MAC address (6 bytes).
        target_mac: [u8; 6],
        /// Broadcast address for the magic packet.
        broadcast_ip: String,
        /// UDP port for the magic packet.
        wol_port: u16,
    },
    /// `LanWakeBuddy` / Server -> Client real-time cold-boot progress update.
    WakeProgressReport {
        /// Request identifier from the wake request.
        request_id: u64,
        /// Device identifier of the host being woken.
        target_device_id: String,
        /// Current wake stage.
        stage: WakeStage,
        /// Human-readable progress detail.
        detail: String,
    },
    /// Signaling Server -> `LanWakeBuddy` instruction to trigger a smart-plug / HomeAssistant /
    /// MQTT-bridge / generic JSON webhook on the host's LAN.
    ///
    /// `prismadesk-serverd` forwards this command verbatim to an online `LanWakeBuddy` and never
    /// performs the HTTP request itself (serverd owns no HTTP client). The optional
    /// `bearer_token` and endpoint configuration are delivered only to the LAN wake-buddy over
    /// the cluster-key-protected signaling connection: serverd does not persist, log or store
    /// these credentials, and the buddy uses them solely for the single request described here.
    ///
    /// Appended after [`SignalingMessage::WakeProgressReport`] to preserve the bincode variant
    /// discriminants of every earlier message.
    BuddyExecuteWebhook {
        /// Request identifier echoed in every `WakeProgressReport` for this wake request.
        request_id: u64,
        /// Device identifier of the host to wake.
        target_device_id: String,
        /// Webhook provider flavor selecting the request URL and JSON body shape.
        provider: WebhookProvider,
        /// Webhook endpoint URL (plain `http://`; the buddy's dependency-free client rejects
        /// HTTPS unless a reverse proxy terminates TLS on the LAN).
        endpoint_url: String,
        /// Optional bearer token sent in the `Authorization: Bearer` header. Delivered only over
        /// the cluster-key-encrypted signaling connection to the LAN wake-buddy; never persisted.
        bearer_token: Option<String>,
        /// Provider-specific entity or topic identifier (for example `switch.pc` for HomeAssistant
        /// or `home/pc/power` for an MQTT bridge).
        entity_or_topic: String,
        /// When true, the buddy powers the plug off, waits, and then powers it back on.
        power_cycle_if_needed: bool,
    },
    /// Starts an encrypted, loopback-only operator exchange on an unregistered connection.
    /// Appended after BuddyExecuteWebhook to preserve all existing bincode discriminants.
    BeginPinRelease,
    /// One-use challenge issued by serverd for the next frame on this connection only.
    PinReleaseChallenge {
        /// Random challenge preventing reuse of a recorded release command.
        nonce: [u8; 16],
    },
    /// Confirms an operator's request to remove one online binding or offline pin.
    ReleaseDevicePin {
        /// Exact device identifier to release.
        device_id: String,
        /// The challenge received on this connection.
        nonce: [u8; 16],
    },
    /// Authenticated server response; the operator connection closes after this message.
    PinReleaseAck {
        /// Challenge of the acknowledged request.
        nonce: [u8; 16],
        /// Whether a binding or pin was present and removed.
        released: bool,
    },
}

/// Progress stages reported while waking a host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WakeStage {
    /// A Wake-on-LAN magic packet was sent.
    MagicPacketSent,
    /// A configured webhook was triggered.
    WebhookTriggered,
    /// The host is responding to LAN pings.
    LanPingResponding,
    /// The PrismaDesk host service is online.
    HostServiceOnline,
    /// The wake attempt failed.
    Failed,
}

/// Relay session ticket allocated for a connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayAllocation {
    /// Session identifier this allocation belongs to.
    pub session_id: u64,
    /// UDP address of the relay.
    pub relay_udp_addr: SocketAddr,
    /// Optional TCP relay fallback address.
    pub relay_tls_addr: Option<SocketAddr>,
    /// Relay authentication token (16 bytes).
    pub auth_token: [u8; 16],
    /// Lifetime of the allocation in seconds.
    pub expires_in_secs: u32,
}

/// Relay framing header inside `ChannelKind::RelayEnvelope`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RelayControlPacket {
    /// Binds a relay session for a device.
    BindSession {
        /// Session identifier to bind.
        session_id: u64,
        /// Device identifier performing the bind.
        device_id: String,
        /// Relay authentication token (16 bytes).
        auth_token: [u8; 16],
    },
    /// Acknowledges a session bind and reports whether the peer is bound.
    BindAck {
        /// Session identifier being acknowledged.
        session_id: u64,
        /// Whether the remote peer is already bound to this session.
        peer_bound: bool,
    },
}

const PRIVACY_CURTAIN_COVERAGE_VERIFIED: u32 = 1 << 31;
const PRIVACY_CURTAIN_COUNT_MASK: u32 = 0x7fff;
const PRIVACY_PHYSICAL_MONITOR_SHIFT: u32 = 15;

/// Decoded curtain coverage from `PrivacyModeStatus.curtain_monitors`.
///
/// New hosts mark actual per-monitor accounting with the otherwise unreachable high bit and pack
/// physical/curtain counts into 15-bit fields. Legacy hosts send a plain count and are therefore
/// deliberately `unverified`; old clients can still decode the unchanged `u32` wire field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrivacyCurtainCoverage {
    /// Live curtain windows reported by the host.
    pub curtain_monitors: u32,
    /// Physical monitors the host attempted to cover, or zero for a legacy report.
    pub physical_monitors: u32,
    /// Whether the host supplied verified component-level accounting.
    pub verified: bool,
}

/// Packs verified curtain coverage without changing the existing control-message layout.
/// Counts above the 15-bit budget fall back to a legacy plain count and are treated as unverified.
pub fn encode_privacy_curtain_coverage(curtain_monitors: u32, physical_monitors: u32) -> u32 {
    if curtain_monitors > PRIVACY_CURTAIN_COUNT_MASK
        || physical_monitors > PRIVACY_CURTAIN_COUNT_MASK
    {
        return curtain_monitors;
    }
    PRIVACY_CURTAIN_COVERAGE_VERIFIED
        | (physical_monitors << PRIVACY_PHYSICAL_MONITOR_SHIFT)
        | curtain_monitors
}

/// Decodes verified curtain coverage, preserving legacy plain counts as unverified.
pub fn decode_privacy_curtain_coverage(wire: u32) -> PrivacyCurtainCoverage {
    if wire & PRIVACY_CURTAIN_COVERAGE_VERIFIED == 0 {
        return PrivacyCurtainCoverage {
            curtain_monitors: wire,
            physical_monitors: 0,
            verified: false,
        };
    }
    PrivacyCurtainCoverage {
        curtain_monitors: wire & PRIVACY_CURTAIN_COUNT_MASK,
        physical_monitors: (wire >> PRIVACY_PHYSICAL_MONITOR_SHIFT) & PRIVACY_CURTAIN_COUNT_MASK,
        verified: true,
    }
}

/// Encrypted end-to-end session control messages carried over `ChannelKind::Control`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ControlMessage {
    /// Liveness probe carrying the client send timestamp in microseconds.
    Ping {
        /// Client timestamp in microseconds, echoed in `Pong`.
        client_send_us: u64,
    },
    /// Reply to `Ping` carrying the echoed client timestamp and host receive timestamp.
    Pong {
        /// Echoed client send timestamp in microseconds.
        client_send_us: u64,
        /// Host receive timestamp in microseconds.
        host_recv_us: u64,
    },
    /// Authenticates a client session with the host.
    Authenticate {
        /// Client device identifier.
        device_id: String,
        /// 32-byte SHA-256 password proof.
        password_proof_sha256: [u8; 32],
        /// Requested session view mode.
        requested_mode: SessionViewMode,
    },
    /// Host response to `Authenticate` with session metadata and optional topology.
    AuthResult {
        /// Whether authentication succeeded.
        accepted: bool,
        /// Human-readable acceptance or rejection reason.
        reason: String,
        /// Host GPU name; may carry `DISPLAY_RECONCILE_CAPABILITY_SUFFIX`.
        host_gpu_name: String,
        /// Current host display topology when available.
        topology: Option<DisplayTopology>,
    },
    /// Host configures or updates a video track on the client.
    ConfigureVideoTrack(VideoTrackConfig),
    /// Host removes a video track from the client.
    RemoveVideoTrack {
        /// Video track identifier to remove.
        track_id: u16,
    },
    /// Client sends decoder feedback for a video track.
    VideoFeedback(VideoFeedback),
    /// Client requests a different session view mode.
    SwitchViewMode(SessionViewMode),
    /// Client sends a virtual-display or display-mapping command.
    VirtualDisplay(VirtualDisplayCommand),
    /// Host reports a change in display topology.
    DisplayTopologyChanged(DisplayTopology),
    /// Host -> Client report confirming real Privacy Mode curtain & physical input lock state.
    PrivacyModeStatus {
        /// Whether privacy mode is active.
        active: bool,
        /// Number of monitors covered by the privacy curtain.
        curtain_monitors: u32,
        /// Whether physical host input is blocked.
        physical_input_blocked: bool,
        /// Whether local host speakers are muted.
        local_speakers_muted: bool,
    },
    /// Client sends a seamless-window command.
    SeamlessCommand(SeamlessClientCommand),
    /// Host sends a seamless-window lifecycle or geometry event.
    SeamlessEvent(SeamlessWindowEvent),
    /// Client sends a batch of input events.
    InputBatch(Vec<InputEvent>),
    /// Carries clipboard content in either direction, subject to the client's clipboard policy.
    Clipboard(ClipboardPayload),
    /// Host -> Client lightweight notification that remote clipboard changed (for asymmetric explicit-pull mode).
    ClipboardOffer {
        /// Clipboard sequence number for this change.
        sequence: u64,
        /// Clipboard formats available for this offer.
        formats: Vec<ClipboardFormatKind>,
        /// Size of the offered clipboard data in bytes.
        byte_len: u64,
    },
    /// Client -> Host explicit pull request for the remote machine's current clipboard in `format`.
    ClipboardRequest {
        /// Clipboard format requested by the client.
        format: ClipboardFormatKind,
    },
    /// Client -> Host audio streaming configuration / mute control.
    AudioConfig {
        /// Whether audio streaming is enabled.
        enabled: bool,
        /// Requested audio codec.
        codec: AudioCodec,
        /// Requested sample rate in hertz.
        sample_rate_hz: u32,
        /// Requested channel count.
        channels: u8,
    },
    /// Host -> Client periodic A/V clock correlation anchor.
    MediaSyncClock {
        /// Host monotonic clock timestamp in microseconds.
        host_monotonic_us: u64,
        /// Video track associated with this anchor.
        track_id: u16,
        /// Video frame associated with this anchor.
        video_frame_id: u32,
        /// Audio packet sequence associated with this anchor.
        audio_sequence: u32,
    },
    /// Client requests a host power or session action.
    Power(HostPowerCommand),
    /// Seamless transport promotion notification when background P2P hole punch beats active Relay.
    PromoteTransport {
        /// Transport tier that won the probe.
        new_tier: TransportTier,
        /// Token identifying the probe that won promotion.
        probe_token: u64,
    },
    /// Host -> Client per-display result for ReconcileClientDisplays.
    DisplayMappingReport(DisplayMappingReport),
    /// Client -> Host atomic plain-text clipboard write followed by `Ctrl+V` injection.
    ///
    /// Appended after `DisplayMappingReport` (discriminant 22) to keep all earlier enum
    /// discriminants unchanged.
    PasteText {
        /// Session-unique identifier echoed in `PasteResult`.
        request_id: u64,
        /// Plain-text snapshot captured at the paste gesture.
        text: String,
    },
    /// Host -> Client outcome for a previous `PasteText` request.
    ///
    /// Appended as discriminant 23.
    PasteResult {
        /// Identifier echoed from `PasteText`.
        request_id: u64,
        /// Outcome of the write-then-paste sequence.
        status: PasteTextStatus,
    },
}

impl ControlMessage {
    /// Returns `true` iff this message is strictly an asymmetric Client -> Host control command
    /// that a Host is NEVER authorized to execute against a Controller Client.
    pub fn is_client_to_host_only(&self) -> bool {
        matches!(
            self,
            Self::Authenticate { .. }
                | Self::VideoFeedback(_)
                | Self::SwitchViewMode(_)
                | Self::VirtualDisplay(_)
                | Self::SeamlessCommand(_)
                | Self::InputBatch(_)
                | Self::ClipboardRequest { .. }
                | Self::AudioConfig { .. }
                | Self::Power(_)
                | Self::PasteText { .. }
        )
    }

    /// Returns `true` iff a Controller Client is permitted to accept this message from a Host.
    ///
    /// This is an **allow-list**: any newly added `ControlMessage` variant is rejected by default
    /// until it is explicitly reviewed and listed here (fail-closed asymmetric safety).
    pub fn is_host_to_client_allowed(&self) -> bool {
        matches!(
            self,
            Self::Ping { .. }
                | Self::Pong { .. }
                | Self::AuthResult { .. }
                | Self::ConfigureVideoTrack(_)
                | Self::RemoveVideoTrack { .. }
                | Self::DisplayTopologyChanged(_)
                | Self::PrivacyModeStatus { .. }
                | Self::SeamlessEvent(_)
                | Self::Clipboard(_)
                | Self::ClipboardOffer { .. }
                | Self::MediaSyncClock { .. }
                | Self::PromoteTransport { .. }
                | Self::DisplayMappingReport(_)
                | Self::PasteResult { .. }
        )
    }

    /// Returns `true` iff the Host MUST verify `session.authenticated == true` before executing this message.
    ///
    /// `Ping`, `Pong`, and `Authenticate` are the only exemptions.
    pub fn requires_authenticated_session(&self) -> bool {
        !matches!(
            self,
            Self::Ping { .. } | Self::Pong { .. } | Self::Authenticate { .. }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{decode_bincode, encode_bincode};

    #[test]
    fn buddy_execute_webhook_roundtrips_and_is_appended_last() {
        let msg = SignalingMessage::BuddyExecuteWebhook {
            request_id: 0xABCD,
            target_device_id: "host-rtx5070ti".to_string(),
            provider: WebhookProvider::HomeAssistantRest,
            endpoint_url: "http://ha.local:8123".to_string(),
            bearer_token: Some("ha-secret".to_string()),
            entity_or_topic: "switch.pc".to_string(),
            power_cycle_if_needed: true,
        };
        let encoded = encode_bincode(&msg).expect("encode webhook command");
        let decoded: SignalingMessage = decode_bincode(&encoded).expect("decode webhook command");
        assert_eq!(decoded, msg);

        // The new variant is appended after `WakeProgressReport`, so bincode encodes it as the
        // next enum discriminant and does not renumber any existing message.
        let report = SignalingMessage::WakeProgressReport {
            request_id: 1,
            target_device_id: "host".to_string(),
            stage: WakeStage::MagicPacketSent,
            detail: "sent".to_string(),
        };
        let report_raw = encode_bincode(&report).expect("encode report");
        let webhook_raw = encode_bincode(&msg).expect("encode webhook");
        assert_eq!(report_raw[0], 9, "WakeProgressReport keeps discriminant 9");
        assert_eq!(
            webhook_raw[0], 10,
            "BuddyExecuteWebhook must be appended as discriminant 10"
        );
    }

    #[test]
    fn pin_release_messages_roundtrip_after_legacy_signaling_variants() {
        let nonce = [7; 16];
        let messages = [
            SignalingMessage::BeginPinRelease,
            SignalingMessage::PinReleaseChallenge { nonce },
            SignalingMessage::ReleaseDevicePin {
                device_id: "test-device".into(),
                nonce,
            },
            SignalingMessage::PinReleaseAck {
                nonce,
                released: true,
            },
        ];
        for (index, msg) in messages.iter().enumerate() {
            let raw = encode_bincode(msg).expect("encode operator message");
            assert_eq!(raw[0], 11 + index as u8);
            let decoded: SignalingMessage = decode_bincode(&raw).expect("decode operator message");
            assert_eq!(&decoded, msg);
        }
    }

    #[test]
    fn privacy_curtain_coverage_marks_verified_counts_and_preserves_legacy_counts() {
        let wire = encode_privacy_curtain_coverage(1, 2);
        let decoded = decode_privacy_curtain_coverage(wire);
        assert!(decoded.verified);
        assert_eq!(decoded.curtain_monitors, 1);
        assert_eq!(decoded.physical_monitors, 2);

        let legacy = decode_privacy_curtain_coverage(1);
        assert!(!legacy.verified);
        assert_eq!(legacy.curtain_monitors, 1);
        assert_eq!(legacy.physical_monitors, 0);

        let overflow = decode_privacy_curtain_coverage(encode_privacy_curtain_coverage(0x8000, 2));
        assert!(!overflow.verified);
    }

    #[test]
    fn privacy_mode_status_keeps_legacy_bincode_layout() {
        // ControlMessage discriminant 10 followed by the original four fields.
        let legacy_bytes = [10, 1, 2, 1, 0];
        let decoded: ControlMessage = decode_bincode(&legacy_bytes).expect("decode legacy status");
        assert_eq!(
            decoded,
            ControlMessage::PrivacyModeStatus {
                active: true,
                curtain_monitors: 2,
                physical_input_blocked: true,
                local_speakers_muted: false,
            }
        );

        let msg = ControlMessage::PrivacyModeStatus {
            active: false,
            curtain_monitors: encode_privacy_curtain_coverage(1, 2),
            physical_input_blocked: true,
            local_speakers_muted: false,
        };
        let encoded = encode_bincode(&msg).expect("encode verified status");
        let roundtrip: ControlMessage = decode_bincode(&encoded).expect("decode verified status");
        assert_eq!(roundtrip, msg);
        assert_eq!(encoded[0], 10);

        #[derive(Debug, Deserialize)]
        enum LegacyControlMessage {
            V0,
            V1,
            V2,
            V3,
            V4,
            V5,
            V6,
            V7,
            V8,
            V9,
            PrivacyModeStatus {
                active: bool,
                curtain_monitors: u32,
                physical_input_blocked: bool,
                local_speakers_muted: bool,
            },
        }
        let legacy: LegacyControlMessage =
            decode_bincode(&encoded).expect("old four-field decoder reads new status");
        let LegacyControlMessage::PrivacyModeStatus {
            active,
            curtain_monitors,
            physical_input_blocked,
            local_speakers_muted,
        } = legacy
        else {
            panic!("expected legacy privacy status");
        };
        assert!(!active);
        assert_eq!(curtain_monitors, encode_privacy_curtain_coverage(1, 2));
        assert!(physical_input_blocked);
        assert!(!local_speakers_muted);
    }

    #[test]
    fn paste_text_and_paste_result_are_appended_with_strict_direction_and_auth() {
        let paste = ControlMessage::PasteText {
            request_id: 42,
            text: "你好🌍\nline2\t!".to_owned(),
        };
        let paste_raw = encode_bincode(&paste).expect("encode PasteText");
        assert_eq!(paste_raw[0], 22, "PasteText must be discriminant 22");
        assert_eq!(
            decode_bincode::<ControlMessage>(&paste_raw).expect("decode PasteText"),
            paste
        );
        assert!(paste.is_client_to_host_only());
        assert!(!paste.is_host_to_client_allowed());
        assert!(paste.requires_authenticated_session());

        for status in [
            PasteTextStatus::Injected,
            PasteTextStatus::WriteFailed,
            PasteTextStatus::WriteUnknown,
            PasteTextStatus::TargetChanged,
            PasteTextStatus::InjectFailed,
            PasteTextStatus::Rejected,
        ] {
            let result = ControlMessage::PasteResult {
                request_id: 42,
                status,
            };
            let result_raw = encode_bincode(&result).expect("encode PasteResult");
            assert_eq!(result_raw[0], 23, "PasteResult must be discriminant 23");
            assert_eq!(
                decode_bincode::<ControlMessage>(&result_raw).expect("decode PasteResult"),
                result
            );
            assert!(!result.is_client_to_host_only());
            assert!(result.is_host_to_client_allowed());
            assert!(result.requires_authenticated_session());
        }

        let mapping_raw = encode_bincode(&ControlMessage::DisplayMappingReport(
            DisplayMappingReport::failed(1, &[], "test"),
        ))
        .expect("encode DisplayMappingReport");
        assert_eq!(
            mapping_raw[0], 21,
            "DisplayMappingReport must keep discriminant 21"
        );
    }
}
