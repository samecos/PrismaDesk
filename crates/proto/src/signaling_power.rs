use std::net::SocketAddr;

use serde::{Deserialize, Serialize};

use crate::{
    AudioCodec, ClipboardFormatKind, ClipboardPayload, DisplayMappingReport, DisplayTopology,
    InputEvent, SeamlessClientCommand, SeamlessWindowEvent, SessionViewMode, VideoFeedback,
    VideoTrackConfig, VirtualDisplayCommand,
};

/// Detected NAT mapping behavior from dual-port STUN probing (no Tailscale required).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NatType {
    OpenInternet,
    FullCone,
    RestrictedCone,
    PortRestrictedCone,
    /// Symmetric NAT with measured port allocation stride (`delta` between consecutive destination mappings),
    /// enabling deterministic port prediction + controlled Birthday-Paradox hole punching!
    Symmetric {
        port_stride: i16,
    },
    UdpBlocked,
}

/// 5-tier Happy Eyeballs connection priority ladder.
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
    /// Tier 4b: Self-hosted TCP-443 disguised Relay for enterprise/hotel UDP-blocked firewall bypass.
    /// NOTE: this is length-prefixed framing over plain TCP on port 443 (not TLS); all payloads it
    /// carries remain end-to-end ChaCha20-Poly1305 encrypted, so the relay never sees plaintext.
    RelayTls443 = 5,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EndpointCandidate {
    pub tier: TransportTier,
    pub addr: SocketAddr,
    pub priority: u32,
}

/// Lightweight STUN probe sent over `ChannelKind::StunProbe` to `prismadesk-serverd` primary & secondary ports
/// or directly between peers during simultaneous UDP hole punching.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StunProbeMessage {
    /// Client -> STUN Port 1 or Port 2 to measure external mapped `SocketAddr` and symmetric stride.
    BindingRequest {
        transaction_id: u64,
        device_id: String,
    },
    /// STUN Server -> Client returning observed public `SocketAddr` and which server port answered.
    BindingResponse {
        transaction_id: u64,
        mapped_addr: SocketAddr,
        server_port: u16,
    },
    /// Peer <-> Peer simultaneous UDP hole-punch probe with cryptographic tie-breaker token.
    PeerPunchPing {
        punch_token: u64,
        sender_device_id: String,
        tier: TransportTier,
        send_ts_us: u64,
    },
    PeerPunchPong {
        punch_token: u64,
        responder_device_id: String,
        tier: TransportTier,
        echo_send_ts_us: u64,
    },
    /// Cryptographically authenticated hole-punch probes keyed by the ECDH session key (`auth_mac`),
    /// preventing on-path attackers who sniff `punch_token` from hijacking `active_path`.
    PeerPunchPingAuth {
        punch_token: u64,
        sender_device_id: String,
        tier: TransportTier,
        send_ts_us: u64,
        auth_mac: [u8; 16],
    },
    PeerPunchPongAuth {
        punch_token: u64,
        responder_device_id: String,
        tier: TransportTier,
        echo_send_ts_us: u64,
        auth_mac: [u8; 16],
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceRole {
    WindowsHost,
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
    /// Dual-port STUN endpoints (`host:21117`, `host:21118`) for NAT type & stride analysis.
    pub stun_primary: String,
    pub stun_secondary: String,
    /// One or more self-hosted Relay servers (client measures RTT and selects fastest node).
    pub relay_nodes: Vec<RelayNodeConfig>,
    /// Optional server deployment access key so unauthorized outsiders cannot use private relay bandwidth.
    pub cluster_access_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayNodeConfig {
    pub region_name: String,
    pub udp_endpoint: String,
    pub tls443_endpoint: Option<String>,
}

/// 3-in-1 Cold-Boot Remote Power-On strategies configured per Windows Host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WakeMethod {
    /// Strategy 1: Dispatch wake command via signaling server to an always-on `prismadesk-wake-buddy`
    /// node on the same LAN, which broadcasts Magic Packet and reports boot progress.
    LanWakeBuddy {
        buddy_device_id: String,
        target_mac: [u8; 6],
        broadcast_ip: String,
        wol_port: u16,
    },
    /// Strategy 2: Direct WAN Wake-on-LAN via router DDNS/port-forward + static ARP binding.
    WanDirectWol {
        ddns_host: String,
        port: u16,
        target_mac: [u8; 6],
    },
    /// Strategy 3: Smart Plug / HomeAssistant / BMC / Webhook integration (+ BIOS "Restore on AC Power Loss").
    SmartPlugWebhook {
        provider: WebhookProvider,
        endpoint_url: String,
        bearer_token: Option<String>,
        entity_or_topic: String,
        /// If true, performs a 5-second power-off -> power-on cycle to force-recover even a frozen/shutdown PC.
        power_cycle_if_needed: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WebhookProvider {
    HomeAssistantRest,
    MqttBrokerHttpBridge,
    GenericJsonPost,
}

/// OS Power & Session 0 commands executed by the Windows Host System Service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostPowerCommand {
    Shutdown {
        force: bool,
        delay_secs: u16,
    },
    Reboot {
        force: bool,
    },
    Sleep,
    Hibernate,
    LockWorkstation,
    /// Inject SAS (`Ctrl+Alt+Del`) from Session 0 service to unlock Windows logon screen remotely.
    SendCtrlAltDel,
}

/// Signaling protocol exchanged over TCP/TLS with `prismadesk-serverd`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SignalingMessage {
    Register {
        device_id: String,
        device_name: String,
        role: DeviceRole,
        cluster_key: Option<String>,
        public_key_x25519: [u8; 32],
        nat_type: NatType,
        candidates: Vec<EndpointCandidate>,
        host_mac_addrs: Vec<[u8; 6]>,
    },
    RegisterAck {
        ok: bool,
        observed_ip: SocketAddr,
        message: String,
    },
    Heartbeat {
        device_id: String,
        candidates: Vec<EndpointCandidate>,
        nat_type: NatType,
    },
    HeartbeatAck {
        server_time_ms: u64,
    },
    /// Client requests P2P connection + optional simultaneous Relay hot-standby ticket to target Host.
    ConnectRequest {
        requester_id: String,
        target_device_id: String,
        requester_pubkey: [u8; 32],
        requester_nat: NatType,
        requester_candidates: Vec<EndpointCandidate>,
        prefer_relay_standby: bool,
    },
    /// Server instructs BOTH peers at exact synchronized moment to start simultaneous UDP hole punching!
    PunchCoordinate {
        session_id: u64,
        punch_token: u64,
        peer_device_id: String,
        peer_pubkey: [u8; 32],
        peer_nat: NatType,
        peer_candidates: Vec<EndpointCandidate>,
        /// Pre-allocated Relay ticket so client can stream within 800ms if NAT traversal is still racing,
        /// then seamlessly hot-switch to P2P once `PeerPunchPong` succeeds.
        relay_ticket: Option<RelayAllocation>,
    },
    PeerOffline {
        target_device_id: String,
        last_seen_unix_secs: Option<u64>,
        registered_wake_buddies: Vec<String>,
    },
    /// Client -> Signaling Server -> `LanWakeBuddy` (plus server-side WAN WoL blast).
    WakeHostRequest {
        requester_id: String,
        target_device_id: String,
        methods: Vec<WakeMethod>,
    },
    /// Signaling Server -> `LanWakeBuddy` instruction to broadcast WoL Magic Packet on LAN.
    BuddyExecuteWol {
        request_id: u64,
        target_device_id: String,
        target_mac: [u8; 6],
        broadcast_ip: String,
        wol_port: u16,
    },
    /// `LanWakeBuddy` / Server -> Client real-time cold-boot progress update.
    WakeProgressReport {
        request_id: u64,
        target_device_id: String,
        stage: WakeStage,
        detail: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WakeStage {
    MagicPacketSent,
    WebhookTriggered,
    LanPingResponding,
    HostServiceOnline,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayAllocation {
    pub session_id: u64,
    pub relay_udp_addr: SocketAddr,
    pub relay_tls_addr: Option<SocketAddr>,
    pub auth_token: [u8; 16],
    pub expires_in_secs: u32,
}

/// Relay framing header inside `ChannelKind::RelayEnvelope`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RelayControlPacket {
    BindSession {
        session_id: u64,
        device_id: String,
        auth_token: [u8; 16],
    },
    BindAck {
        session_id: u64,
        peer_bound: bool,
    },
}

/// Encrypted end-to-end session control messages carried over `ChannelKind::Control`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ControlMessage {
    Ping {
        client_send_us: u64,
    },
    Pong {
        client_send_us: u64,
        host_recv_us: u64,
    },
    Authenticate {
        device_id: String,
        password_proof_sha256: [u8; 32],
        requested_mode: SessionViewMode,
    },
    AuthResult {
        accepted: bool,
        reason: String,
        host_gpu_name: String,
        topology: Option<DisplayTopology>,
    },
    ConfigureVideoTrack(VideoTrackConfig),
    RemoveVideoTrack {
        track_id: u16,
    },
    VideoFeedback(VideoFeedback),
    SwitchViewMode(SessionViewMode),
    VirtualDisplay(VirtualDisplayCommand),
    DisplayTopologyChanged(DisplayTopology),
    /// Host -> Client report confirming real Privacy Mode curtain & physical input lock state.
    PrivacyModeStatus {
        active: bool,
        curtain_monitors: u32,
        physical_input_blocked: bool,
        local_speakers_muted: bool,
    },
    SeamlessCommand(SeamlessClientCommand),
    SeamlessEvent(SeamlessWindowEvent),
    InputBatch(Vec<InputEvent>),
    Clipboard(ClipboardPayload),
    /// Host -> Client lightweight notification that remote clipboard changed (for asymmetric explicit-pull mode).
    ClipboardOffer {
        sequence: u64,
        formats: Vec<ClipboardFormatKind>,
        byte_len: u64,
    },
    /// Client -> Host explicit pull request for the remote machine's current clipboard in `format`.
    ClipboardRequest {
        format: ClipboardFormatKind,
    },
    /// Client -> Host audio streaming configuration / mute control.
    AudioConfig {
        enabled: bool,
        codec: AudioCodec,
        sample_rate_hz: u32,
        channels: u8,
    },
    /// Host -> Client periodic A/V clock correlation anchor.
    MediaSyncClock {
        host_monotonic_us: u64,
        track_id: u16,
        video_frame_id: u32,
        audio_sequence: u32,
    },
    Power(HostPowerCommand),
    /// Seamless transport promotion notification when background P2P hole punch beats active Relay.
    PromoteTransport {
        new_tier: TransportTier,
        probe_token: u64,
    },
    /// Host -> Client per-display result for ReconcileClientDisplays.
    DisplayMappingReport(DisplayMappingReport),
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
        )
    }

    /// Returns `true` iff the Host MUST verify `session.authenticated == true` before executing this message.
    pub fn requires_authenticated_session(&self) -> bool {
        !matches!(
            self,
            Self::Ping { .. } | Self::Pong { .. } | Self::Authenticate { .. }
        )
    }
}
