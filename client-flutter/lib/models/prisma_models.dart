// ============================================================================
// Data models mirroring the Rust client-core and proto types exchanged
// through the C ABI JSON API (`prismadesk_client.h`,
// `crates/client-core/src/ffi.rs`).
//
// Enums decode serde wire strings and the JSON factories tolerate missing
// fields with UI-friendly defaults. Snake_case JSON field names must stay in
// sync with the Rust `Serialize`/`Deserialize` structs.
// ============================================================================
import 'dart:convert';

/// Transport priority ladder used by Happy Eyeballs.
///
/// Matches `prismadesk_proto::TransportTier`; lower tiers are preferred. The
/// relay tier is split into UDP (`relayUdp`) and TCP-443 fallback
/// (`relayTls443`); the TCP-443 relay uses length-prefixed framing over plain
/// TCP with end-to-end encrypted payloads.
enum TransportTier {
  /// Tier 0: same-subnet LAN direct UDP.
  lanDirect('Tier 0 • LAN Direct'),
  /// Tier 1: global IPv6 direct UDP path.
  ipv6Direct('Tier 1 • IPv6 Direct'),
  /// Tier 2: router UPnP, NAT-PMP or PCP port mapping.
  upnpMapped('Tier 2 • UPnP Mapped'),
  /// Tier 3: IPv4 UDP hole punching, including symmetric NAT stride prediction.
  ipv4HolePunch('Tier 3 • IPv4 P2P Punch'),
  /// Tier 4a: self-hosted UDP relay (hot-standby).
  relayUdp('Tier 4a • Self-Hosted UDP Relay'),
  /// Tier 4b: self-hosted TCP-443 fallback relay.
  relayTls443('Tier 4b • TLS-443 Relay');

  /// Creates a tier with its display `label`.
  const TransportTier(this.label);
  /// Human-readable tier label shown in the HUD.
  final String label;

  /// Decodes a serialized transport tier variant name, or returns `null` when unknown.
  static TransportTier? fromWire(String? raw) {
    switch (raw) {
      case 'LanDirect':
        return TransportTier.lanDirect;
      case 'Ipv6Direct':
        return TransportTier.ipv6Direct;
      case 'UpnpMapped':
        return TransportTier.upnpMapped;
      case 'Ipv4HolePunch':
        return TransportTier.ipv4HolePunch;
      case 'RelayUdp':
        return TransportTier.relayUdp;
      case 'RelayTls443':
        return TransportTier.relayTls443;
      default:
        return null;
    }
  }
}

/// Video codec negotiated between host and client.
///
/// Matches `prismadesk_proto::VideoCodec`.
enum VideoCodec {
  /// HEVC: primary hardware 4:4:4 and lossless codec.
  hevc('HEVC'),
  /// AV1: next-generation codec with native 4:4:4 on supported encoders.
  av1('AV1'),
  /// H.264: legacy compatibility fallback.
  h264('H.264');

  /// Creates a codec with its display `label`.
  const VideoCodec(this.label);
  /// Short display label such as `HEVC`.
  final String label;

  /// Decodes `Av1` or `H264`; anything else, including `null`, falls back to `hevc`.
  static VideoCodec fromWire(String? raw) {
    switch (raw) {
      case 'Av1':
        return VideoCodec.av1;
      case 'H264':
        return VideoCodec.h264;
      default:
        return VideoCodec.hevc;
    }
  }
}

/// Chroma pipeline strategy for a video track.
///
/// Matches `prismadesk_proto::ChromaFormat`.
enum ChromaFormat {
  /// Native single-stream hardware YUV 4:4:4.
  yuv444Native('4:4:4 Lossless'),
  /// 4:4:4 split across two NV12 substreams and rebuilt in a GPU shader.
  yuv444DualNv12('Dual-NV12 4:4:4'),
  /// Standard YUV 4:2:0 for low-bandwidth WAN links.
  yuv420('4:2:0 WAN'),
  /// Lossless RGB/BGRA dirty-tile patch for mostly static content.
  losslessDirtyTile('Lossless Tile');

  /// Creates a chroma format with its display `label`.
  const ChromaFormat(this.label);
  /// Short display label such as `Dual-NV12 4:4:4`.
  final String label;

  /// Decodes a serialized chroma variant name; unrecognized values fall back to `yuv444Native`.
  static ChromaFormat fromWire(String? raw) {
    switch (raw) {
      case 'Yuv444DualNv12':
        return ChromaFormat.yuv444DualNv12;
      case 'Yuv420':
        return ChromaFormat.yuv420;
      case 'LosslessDirtyTile':
        return ChromaFormat.losslessDirtyTile;
      default:
        return ChromaFormat.yuv444Native;
    }
  }
}

/// High-level lifecycle state of a session, serialized in `snake_case`.
enum SessionConnectionState {
  /// No active session, or the session was closed.
  disconnected,
  /// Probing NAT type and local or reflexive candidates before signaling.
  probingNat,
  /// Connecting to and registering with the signaling server.
  signaling,
  /// Racing P2P hole-punch paths against the relay hot-standby.
  holePunching,
  /// Transport installed and `Authenticate` sent; awaiting `AuthResult`.
  authenticating,
  /// The host accepted authentication.
  connected,
  /// The host rejected authentication.
  failed;

  /// Decodes a snake_case wire string; unrecognized values map to `disconnected`.
  static SessionConnectionState fromWire(String? raw) {
    switch (raw) {
      case 'probing_nat':
        return SessionConnectionState.probingNat;
      case 'signaling':
        return SessionConnectionState.signaling;
      case 'hole_punching':
        return SessionConnectionState.holePunching;
      case 'authenticating':
        return SessionConnectionState.authenticating;
      case 'connected':
        return SessionConnectionState.connected;
      case 'failed':
        return SessionConnectionState.failed;
      default:
        return SessionConnectionState.disconnected;
    }
  }
}

/// Stages reported while a wake plan runs, matching `prismadesk_proto::WakeStage`.
enum WakeStage {
  /// A Wake-on-LAN magic packet was sent.
  magicPacketSent('Magic Packet Sent'),
  /// A configured webhook, such as a smart plug, was triggered.
  webhookTriggered('Smart Plug Triggered'),
  /// The host is responding to LAN ping probes.
  lanPingResponding('LAN Ping Responding'),
  /// The PrismaDesk host service is online.
  hostServiceOnline('Session 0 Ready'),
  /// The wake attempt failed.
  failed('Wake Failed');

  /// Creates a wake stage with its display `label`.
  const WakeStage(this.label);
  /// Human-readable stage label.
  final String label;

  /// Decodes a serialized stage name; unrecognized values map to `failed`.
  static WakeStage fromWire(String? raw) {
    switch (raw) {
      case 'MagicPacketSent':
        return WakeStage.magicPacketSent;
      case 'WebhookTriggered':
        return WakeStage.webhookTriggered;
      case 'LanPingResponding':
        return WakeStage.lanPingResponding;
      case 'HostServiceOnline':
        return WakeStage.hostServiceOnline;
      default:
        return WakeStage.failed;
    }
  }
}

/// OS power and session commands accepted by `prismadesk_client_send_power_action`.
enum HostPowerAction {
  /// Shut down the host (`PRISMA_POWER_SHUTDOWN`, code 0).
  shutdown(0, 'Shutdown'),
  /// Reboot the host (`PRISMA_POWER_REBOOT`, code 1).
  reboot(1, 'Reboot'),
  /// Put the host to sleep (`PRISMA_POWER_SLEEP`, code 2).
  sleep(2, 'Sleep'),
  /// Hibernate the host (`PRISMA_POWER_HIBERNATE`, code 3).
  hibernate(3, 'Hibernate'),
  /// Lock the host workstation (`PRISMA_POWER_LOCK`, code 4).
  lockWorkstation(4, 'Lock Workstation'),
  /// Send Ctrl+Alt+Del to the host session (`PRISMA_POWER_CTRL_ALT_DEL`, code 5).
  sendCtrlAltDel(5, 'Send Ctrl+Alt+Del (Session 0)');

  /// Creates an action with its native `code` and display `label`.
  const HostPowerAction(this.code, this.label);
  /// Numeric action kind passed to the native call.
  final int code;
  /// Display label used in menus and snack bars.
  final String label;
}

/// Configuration for one self-hosted relay node.
///
/// Mirrors `prismadesk_proto::RelayNodeConfig`; `measuredRttMs` is a
/// client-side UI value that is not serialized.
class RelayNodeConfig {
  /// Creates a relay node entry from its region name and endpoints.
  RelayNodeConfig({
    required this.regionName,
    required this.udpEndpoint,
    this.tls443Endpoint,
    this.measuredRttMs,
  });

  /// Human-readable region label.
  final String regionName;
  /// UDP endpoint of the relay (`host:port`).
  final String udpEndpoint;
  /// Optional TCP-443 fallback endpoint.
  final String? tls443Endpoint;
  /// Locally measured RTT in milliseconds; local UI state only.
  double? measuredRttMs;

  /// Serializes the node fields expected inside `ServerClusterConfig` JSON.
  Map<String, dynamic> toJson() => {
        'region_name': regionName,
        'udp_endpoint': udpEndpoint,
        'tls443_endpoint': tls443Endpoint,
      };

  /// Parses a relay node, defaulting the region name to `Custom Relay` and the UDP endpoint to
  /// empty.
  factory RelayNodeConfig.fromJson(Map<String, dynamic> json) => RelayNodeConfig(
        regionName: json['region_name'] as String? ?? 'Custom Relay',
        udpEndpoint: json['udp_endpoint'] as String? ?? '',
        tls443Endpoint: json['tls443_endpoint'] as String?,
      );
}

/// Self-hosted signaling, STUN and relay cluster configuration.
///
/// Mirrors `prismadesk_proto::ServerClusterConfig`.
class ServerClusterConfig {
  /// Creates a cluster configuration from its endpoints and relay nodes.
  ServerClusterConfig({
    required this.signalingEndpoint,
    required this.stunPrimary,
    required this.stunSecondary,
    required this.relayNodes,
    this.clusterAccessKey,
  });

  /// Primary rendezvous and signaling endpoint (`host:21116`).
  final String signalingEndpoint;
  /// Primary STUN endpoint used to measure the public mapping.
  final String stunPrimary;
  /// Secondary STUN endpoint used to measure symmetric port stride.
  final String stunSecondary;
  /// Candidate self-hosted relay nodes.
  final List<RelayNodeConfig> relayNodes;
  /// Optional access key for a private cluster; `null` when unset.
  final String? clusterAccessKey;

  /// Serializes the snake_case JSON object accepted by `prismadesk_client_configure_cluster`.
  Map<String, dynamic> toJson() => {
        'signaling_endpoint': signalingEndpoint,
        'stun_primary': stunPrimary,
        'stun_secondary': stunSecondary,
        'relay_nodes': relayNodes.map((n) => n.toJson()).toList(),
        'cluster_access_key': clusterAccessKey,
      };

  /// Returns `toJson` encoded as a JSON string.
  String toJsonString() => jsonEncode(toJson());
}

/// One wake strategy in a `WakeHostPlan`.
///
/// Stored as the serde externally tagged `{variant: payload}` object expected
/// by `prismadesk_proto::WakeMethod`.
class WakeMethodConfig {
  /// Creates a method from its Rust `WakeMethod` variant name and payload.
  const WakeMethodConfig._(this.kind, this.payload);

  /// Variant name such as `LanWakeBuddy`.
  final String kind;
  /// Variant fields in snake_case JSON form.
  final Map<String, dynamic> payload;

  /// Builds a `LanWakeBuddy` strategy dispatched through a LAN wake-buddy node.
  ///
  /// `targetMac` must be six bytes; `broadcastIp` defaults to `192.168.1.255`
  /// and `wolPort` to 9.
  factory WakeMethodConfig.lanWakeBuddy({
    required String buddyDeviceId,
    required List<int> targetMac,
    String broadcastIp = '192.168.1.255',
    int wolPort = 9,
  }) =>
      WakeMethodConfig._('LanWakeBuddy', {
        'buddy_device_id': buddyDeviceId,
        'target_mac': targetMac,
        'broadcast_ip': broadcastIp,
        'wol_port': wolPort,
      });

  /// Builds a `WanDirectWol` strategy sending a magic packet to a router DDNS host and port.
  factory WakeMethodConfig.wanDirectWol({
    required String ddnsHost,
    required int port,
    required List<int> targetMac,
  }) =>
      WakeMethodConfig._('WanDirectWol', {
        'ddns_host': ddnsHost,
        'port': port,
        'target_mac': targetMac,
      });

  /// Builds a `SmartPlugWebhook` strategy.
  ///
  /// `provider` is a `WebhookProvider` variant name such as `HomeAssistantRest`
  /// or `MqttBrokerHttpBridge`; `powerCycleIfNeeded` defaults to `false`.
  factory WakeMethodConfig.smartPlugWebhook({
    required String provider,
    required String endpointUrl,
    String? bearerToken,
    required String entityOrTopic,
    bool powerCycleIfNeeded = false,
  }) =>
      WakeMethodConfig._('SmartPlugWebhook', {
        'provider': provider,
        'endpoint_url': endpointUrl,
        'bearer_token': bearerToken,
        'entity_or_topic': entityOrTopic,
        'power_cycle_if_needed': powerCycleIfNeeded,
      });

  /// Returns `{kind: payload}` for embedding in a `WakeHostPlan.methods` array.
  Map<String, dynamic> toJson() => {kind: payload};
}

/// One wake-plan progress update parsed from a `wake_progress` UI event.
class WakeProgressEvent {
  /// Creates a wake progress event.
  const WakeProgressEvent({
    required this.requestId,
    required this.targetDeviceId,
    required this.stage,
    required this.detail,
    required this.source,
  });

  /// Random identifier shared by events from one wake-plan execution.
  final int requestId;
  /// Device id of the host being woken.
  final String targetDeviceId;
  /// Wake stage reported by the client or signaling server.
  final WakeStage stage;
  /// Human-readable status or failure detail.
  final String detail;
  /// Event origin, for example `client_webhook` or `signaling_wake_buddy`.
  final String source;

  /// Parses the `progress` object, defaulting missing fields and using `client` as the source.
  factory WakeProgressEvent.fromJson(Map<String, dynamic> json) =>
      WakeProgressEvent(
        requestId: (json['request_id'] as num?)?.toInt() ?? 0,
        targetDeviceId: json['target_device_id'] as String? ?? '',
        stage: WakeStage.fromWire(json['stage'] as String?),
        detail: json['detail'] as String? ?? '',
        source: json['source'] as String? ?? 'client',
      );
}

/// Metadata for one host display (physical, virtual IDD or seamless sandbox).
class DisplayDescriptor {
  /// Creates a display descriptor.
  const DisplayDescriptor({
    required this.displayId,
    required this.name,
    required this.gpuAdapterName,
    required this.isPrimary,
    required this.isVirtualIdd,
    required this.isSeamlessSandbox,
    required this.desktopX,
    required this.desktopY,
    required this.width,
    required this.height,
    required this.refreshHz,
    required this.dpiScalePercent,
    required this.hdrEnabled,
  });

  /// Host display identifier.
  final int displayId;
  /// Display name.
  final String name;
  /// Name of the GPU adapter driving the display.
  final String gpuAdapterName;
  /// Whether this is the host's primary display.
  final bool isPrimary;
  /// Whether the display is a PrismaDesk IDD virtual monitor.
  final bool isVirtualIdd;
  /// Whether the display is reserved as a Seamless app sandbox.
  final bool isSeamlessSandbox;
  /// Horizontal origin in signed virtual-desktop pixels.
  final int desktopX;
  /// Vertical origin in signed virtual-desktop pixels.
  final int desktopY;
  /// Width in pixels.
  final int width;
  /// Height in pixels.
  final int height;
  /// Refresh rate in hertz.
  final int refreshHz;
  /// DPI scaling percentage (100 = 100%).
  final int dpiScalePercent;
  /// Whether HDR is enabled.
  final bool hdrEnabled;

  /// Formats `widthxheight @ refreshHzHz` for display.
  String get resolutionLabel => '${width}x$height @ ${refreshHz}Hz';

  /// Parses a display descriptor, defaulting to `1920x1080` at 60 Hz and 100% DPI.
  factory DisplayDescriptor.fromJson(Map<String, dynamic> json) =>
      DisplayDescriptor(
        displayId: (json['display_id'] as num?)?.toInt() ?? 0,
        name: json['name'] as String? ?? 'Display',
        gpuAdapterName: json['gpu_adapter_name'] as String? ?? '',
        isPrimary: json['is_primary'] as bool? ?? false,
        isVirtualIdd: json['is_virtual_idd'] as bool? ?? false,
        isSeamlessSandbox: json['is_seamless_sandbox'] as bool? ?? false,
        desktopX: (json['desktop_x'] as num?)?.toInt() ?? 0,
        desktopY: (json['desktop_y'] as num?)?.toInt() ?? 0,
        width: (json['width'] as num?)?.toInt() ?? 1920,
        height: (json['height'] as num?)?.toInt() ?? 1080,
        refreshHz: (json['refresh_hz'] as num?)?.toInt() ?? 60,
        dpiScalePercent: (json['dpi_scale_percent'] as num?)?.toInt() ?? 100,
        hdrEnabled: json['hdr_enabled'] as bool? ?? false,
      );
}

/// One launchable application published for Seamless RemoteApp mode.
class RemoteAppEntry {
  /// Creates a RemoteApp catalog entry.
  const RemoteAppEntry({
    required this.appId,
    required this.displayName,
    required this.executablePath,
    this.category = 'Productivity',
    this.defaultArgs = const [],
  });

  /// Stable application identifier used in launch commands.
  final String appId;
  /// Human-readable application name.
  final String displayName;
  /// Path to the application executable on the host.
  final String executablePath;
  /// UI grouping category; defaults to `Productivity`.
  final String category;
  /// Default command-line arguments for the launch.
  final List<String> defaultArgs;

  /// Parses host-provided fields, defaulting missing strings to empty
  /// values and leaving `category` at `Productivity`.
  factory RemoteAppEntry.fromJson(Map<String, dynamic> json) => RemoteAppEntry(
        appId: json['app_id'] as String? ?? '',
        displayName: json['display_name'] as String? ?? 'App',
        executablePath: json['executable_path'] as String? ?? '',
        defaultArgs: (json['default_args'] as List<dynamic>?)
                ?.map((e) => e.toString())
                .toList() ??
            const [],
      );
}

/// Classification of a tracked host window.
///
/// Matches `prismadesk_proto::SeamlessWindowKind`.
enum SeamlessWindowKind {
  /// Main top-level application window.
  mainWindow,
  /// Context or popup menu such as Win32 `#32768`.
  popupMenu,
  /// ComboBox dropdown list.
  comboDropdown,
  /// Transient hover tooltip.
  tooltip,
  /// Owned modal or modeless dialog.
  dialog,
  /// Floating palette or secondary document window of the same process.
  secondaryWindow;

  /// Decodes a serialized kind name; unrecognized values map to `mainWindow`.
  static SeamlessWindowKind fromWire(String? raw) {
    switch (raw) {
      case 'PopupMenu':
        return SeamlessWindowKind.popupMenu;
      case 'ComboDropdown':
        return SeamlessWindowKind.comboDropdown;
      case 'Tooltip':
        return SeamlessWindowKind.tooltip;
      case 'Dialog':
        return SeamlessWindowKind.dialog;
      case 'SecondaryWindow':
        return SeamlessWindowKind.secondaryWindow;
      default:
        return SeamlessWindowKind.mainWindow;
    }
  }
}

/// Window rectangle in signed desktop coordinates.
class WindowBounds {
  /// Creates window bounds in pixels.
  const WindowBounds({
    required this.x,
    required this.y,
    required this.width,
    required this.height,
  });

  /// Horizontal origin in pixels.
  final int x;
  /// Vertical origin in pixels.
  final int y;
  /// Window width in pixels.
  final int width;
  /// Window height in pixels.
  final int height;

  /// Serializes the bounds as a JSON object.
  Map<String, dynamic> toJson() => {
        'x': x,
        'y': y,
        'width': width,
        'height': height,
      };

  /// Parses bounds, defaulting to `800x600` at origin `(0, 0)`.
  factory WindowBounds.fromJson(Map<String, dynamic> json) => WindowBounds(
        x: (json['x'] as num?)?.toInt() ?? 0,
        y: (json['y'] as num?)?.toInt() ?? 0,
        width: (json['width'] as num?)?.toInt() ?? 800,
        height: (json['height'] as num?)?.toInt() ?? 600,
      );
}

/// Metadata for one host window tracked in Seamless mode.
class SeamlessWindowMetadata {
  /// Creates window metadata.
  const SeamlessWindowMetadata({
    required this.windowId,
    required this.ownerWindowId,
    required this.processId,
    required this.videoTrackId,
    required this.kind,
    required this.title,
    required this.bounds,
    required this.dpiScalePercent,
    required this.isResizable,
    required this.isFocused,
    required this.zOrder,
  });

  /// Unique window handle identifier (`HWND` bits on Windows).
  final int windowId;
  /// Owner or parent window id, or 0 for a root window.
  final int ownerWindowId;
  /// Process id that owns the window.
  final int processId;
  /// Video track streaming this window's surface.
  final int videoTrackId;
  /// Window classification used for popup and dialog handling.
  final SeamlessWindowKind kind;
  /// Current window title.
  final String title;
  /// Current window rectangle.
  final WindowBounds bounds;
  /// DPI scaling percentage for the window (100 = 100%).
  final int dpiScalePercent;
  /// Whether the window can be resized.
  final bool isResizable;
  /// Whether the window currently has focus.
  final bool isFocused;
  /// Host z-order value used to sort proxy windows.
  final int zOrder;

  /// Parses window metadata, defaulting bounds to `800x600` and `is_resizable` to `true`.
  factory SeamlessWindowMetadata.fromJson(Map<String, dynamic> json) =>
      SeamlessWindowMetadata(
        windowId: (json['window_id'] as num?)?.toInt() ?? 0,
        ownerWindowId: (json['owner_window_id'] as num?)?.toInt() ?? 0,
        processId: (json['process_id'] as num?)?.toInt() ?? 0,
        videoTrackId: (json['video_track_id'] as num?)?.toInt() ?? 0,
        kind: SeamlessWindowKind.fromWire(json['kind'] as String?),
        title: json['title'] as String? ?? '',
        bounds: WindowBounds.fromJson(
          (json['bounds'] as Map<String, dynamic>?) ?? const {},
        ),
        dpiScalePercent: (json['dpi_scale_percent'] as num?)?.toInt() ?? 100,
        isResizable: json['is_resizable'] as bool? ?? true,
        isFocused: json['is_focused'] as bool? ?? false,
        zOrder: (json['z_order'] as num?)?.toInt() ?? 0,
      );
}

/// Enriched Seamless window descriptor with parent-relative anchor offsets.
///
/// Mirrors `client_core::seamless_state::AnchoredWindowView`: popup menus,
/// dropdowns, tooltips and dialogs are positioned relative to their resolved
/// owner window.
class AnchoredWindowView {
  /// Creates an anchored window view.
  const AnchoredWindowView({
    required this.meta,
    required this.isTransientPopup,
    required this.parentAnchorOffsetX,
    required this.parentAnchorOffsetY,
    required this.hasResolvedOwner,
  });

  /// Underlying window metadata supplied by the host.
  final SeamlessWindowMetadata meta;
  /// Whether this is a transient child window
  /// (`PopupMenu`, `ComboDropdown`, `Tooltip` or `Dialog`).
  final bool isTransientPopup;
  /// X offset relative to the owner window's top-left corner; may be negative.
  final int parentAnchorOffsetX;
  /// Y offset relative to the owner window's top-left corner; may be negative.
  final int parentAnchorOffsetY;
  /// Whether the owner window was resolved when the view was built.
  final bool hasResolvedOwner;

  /// Parses an anchored window view, defaulting missing fields to empty metadata and zero offsets.
  factory AnchoredWindowView.fromJson(Map<String, dynamic> json) =>
      AnchoredWindowView(
        meta: SeamlessWindowMetadata.fromJson(
          (json['meta'] as Map<String, dynamic>?) ?? const {},
        ),
        isTransientPopup: json['is_transient_popup'] as bool? ?? false,
        parentAnchorOffsetX:
            (json['parent_anchor_offset_x'] as num?)?.toInt() ?? 0,
        parentAnchorOffsetY:
            (json['parent_anchor_offset_y'] as num?)?.toInt() ?? 0,
        hasResolvedOwner: json['has_resolved_owner'] as bool? ?? false,
      );
}

/// Live session telemetry snapshot parsed from `SessionStats` JSON.
class SessionStats {
  /// Creates a telemetry snapshot.
  const SessionStats({
    required this.state,
    required this.sessionId,
    required this.targetDeviceId,
    required this.activeTier,
    required this.isRelayed,
    required this.remoteEndpoint,
    required this.localNatLabel,
    required this.rttMs,
    required this.fps,
    required this.bitrateMbps,
    required this.activeCodec,
    required this.activeChroma,
    required this.fecRecoveredFrames,
    required this.nacksSent,
    required this.rfiSent,
    required this.hostGpuName,
    required this.hostEncodeMs,
    required this.networkTransitMs,
  });

  /// Current session lifecycle state.
  final SessionConnectionState state;
  /// Session identifier assigned by signaling or chosen for direct LAN.
  final int sessionId;
  /// Device id of the host.
  final String targetDeviceId;
  /// Transport tier of the active path, or `null` when no path is installed.
  final TransportTier? activeTier;
  /// Whether the active path traverses a relay.
  final bool isRelayed;
  /// Socket address of the active remote endpoint.
  final String remoteEndpoint;
  /// Locally detected NAT type label; defaults to `PortRestrictedCone`.
  final String localNatLabel;
  /// Round-trip time to the host in milliseconds.
  final double rttMs;
  /// Incoming video frame rate in frames per second.
  final double fps;
  /// Incoming video bitrate in megabits per second.
  final double bitrateMbps;
  /// Codec of the most recently configured or received track.
  final VideoCodec activeCodec;
  /// Chroma format of the most recently configured or received track.
  final ChromaFormat activeChroma;
  /// Cumulative frames recovered by FEC parity.
  final int fecRecoveredFrames;
  /// Cumulative selective NACK feedback sent.
  final int nacksSent;
  /// Cumulative reference-frame invalidation feedback sent.
  final int rfiSent;
  /// Host GPU name reported in `AuthResult`.
  final String hostGpuName;
  /// Last host encode duration in milliseconds.
  final double hostEncodeMs;
  /// Last measured network transit time in milliseconds.
  final double networkTransitMs;

  /// Formats the compact HUD line: tier, codec and chroma, RTT in ms and rounded FPS.
  ///
  /// Uses `Standby` when `activeTier` is `null`.
  String get hudSummary {
    final tierLabel = activeTier?.label ?? 'Standby';
    return '$tierLabel • ${activeCodec.label} ${activeChroma.label} • '
        '${rttMs.toStringAsFixed(1)}ms • ${fps.round()} FPS';
  }

  /// Returns a disconnected baseline snapshot; codec and chroma default to AV1 4:4:4 native.
  factory SessionStats.disconnected() => const SessionStats(
        state: SessionConnectionState.disconnected,
        sessionId: 0,
        targetDeviceId: '',
        activeTier: null,
        isRelayed: false,
        remoteEndpoint: '',
        localNatLabel: 'PortRestrictedCone',
        rttMs: 0,
        fps: 0,
        bitrateMbps: 0,
        activeCodec: VideoCodec.av1,
        activeChroma: ChromaFormat.yuv444Native,
        fecRecoveredFrames: 0,
        nacksSent: 0,
        rfiSent: 0,
        hostGpuName: '',
        hostEncodeMs: 0,
        networkTransitMs: 0,
      );

  /// Parses `SessionStats` JSON from the native engine.
  ///
  /// `local_nat_type` accepts either a plain string such as `PortRestrictedCone`
  /// or a serde `Symmetric` object containing `port_stride`. Unknown enum
  /// values use the fallback defaults of the corresponding `fromWire` decoders,
  /// and fields not modeled here, such as `rejected_reverse_commands`, are ignored.
  factory SessionStats.fromJson(Map<String, dynamic> json) {
    final natRaw = json['local_nat_type'];
    String natLabel = 'PortRestrictedCone';
    if (natRaw is String) {
      natLabel = natRaw;
    } else if (natRaw is Map<String, dynamic> && natRaw.containsKey('Symmetric')) {
      final stride = (natRaw['Symmetric'] as Map<String, dynamic>)['port_stride'];
      natLabel = 'Symmetric NAT (stride $stride)';
    }

    return SessionStats(
      state: SessionConnectionState.fromWire(json['state'] as String?),
      sessionId: (json['session_id'] as num?)?.toInt() ?? 0,
      targetDeviceId: json['target_device_id'] as String? ?? '',
      activeTier: TransportTier.fromWire(json['active_tier'] as String?),
      isRelayed: json['is_relayed'] as bool? ?? false,
      remoteEndpoint: json['remote_endpoint'] as String? ?? '',
      localNatLabel: natLabel,
      rttMs: (json['rtt_ms'] as num?)?.toDouble() ?? 0.0,
      fps: (json['fps'] as num?)?.toDouble() ?? 0.0,
      bitrateMbps: (json['bitrate_mbps'] as num?)?.toDouble() ?? 0.0,
      activeCodec: VideoCodec.fromWire(json['active_codec'] as String?),
      activeChroma: ChromaFormat.fromWire(json['active_chroma'] as String?),
      fecRecoveredFrames: (json['fec_recovered_frames'] as num?)?.toInt() ?? 0,
      nacksSent: (json['nacks_sent'] as num?)?.toInt() ?? 0,
      rfiSent: (json['rfi_sent'] as num?)?.toInt() ?? 0,
      hostGpuName: json['host_gpu_name'] as String? ?? '',
      hostEncodeMs: (json['host_encode_ms'] as num?)?.toDouble() ?? 0.0,
      networkTransitMs: (json['network_transit_ms'] as num?)?.toDouble() ?? 0.0,
    );
  }
}

/// NAT and IPv6 diagnostic report returned by `prismadesk_client_probe_nat_json`.
class NatDiagnosticReport {
  /// Creates a diagnostic report.
  const NatDiagnosticReport({
    required this.natTypeLabel,
    required this.hasGlobalIpv6,
    required this.candidates,
  });

  /// Human-readable NAT type label; symmetric NAT includes the port stride.
  final String natTypeLabel;
  /// Whether at least one gathered candidate uses the IPv6 direct tier.
  final bool hasGlobalIpv6;
  /// String summaries of gathered local and reflexive candidates.
  final List<String> candidates;

  /// Parses the probe report JSON.
  ///
  /// `nat_type` is either a string or a serde `Symmetric` object; candidates
  /// are formatted as `tier → addr`. Missing fields default to
  /// `PortRestrictedCone`, no IPv6 and an empty candidate list.
  factory NatDiagnosticReport.fromJson(Map<String, dynamic> json) {
    final natRaw = json['nat_type'];
    String natLabel = 'PortRestrictedCone';
    if (natRaw is String) {
      natLabel = natRaw;
    } else if (natRaw is Map<String, dynamic> && natRaw.containsKey('Symmetric')) {
      final stride = (natRaw['Symmetric'] as Map<String, dynamic>)['port_stride'];
      natLabel = 'Symmetric (stride=$stride)';
    }
    final candList = (json['candidates'] as List<dynamic>? ?? const [])
        .map((e) {
          final map = e as Map<String, dynamic>;
          return '${map['tier']} → ${map['addr']}';
        })
        .toList();

    return NatDiagnosticReport(
      natTypeLabel: natLabel,
      hasGlobalIpv6: json['has_global_ipv6'] as bool? ?? false,
      candidates: candList,
    );
  }
}

/// Host workstation entry shown on the dashboard.
class HostProfile {
  /// Creates a host profile entry.
  HostProfile({
    required this.deviceId,
    required this.name,
    required this.gpuName,
    required this.codecBadge,
    required this.online,
    required this.lanEndpoint,
    required this.macAddress,
    required this.wakeMethods,
    required this.displays,
    required this.lastSeenLabel,
  });

  /// Device id reported to signaling and used for wake requests.
  final String deviceId;
  /// Display name of the workstation.
  final String name;
  /// Host GPU name.
  final String gpuName;
  /// Short codec and chroma capability badge.
  final String codecBadge;
  /// Whether the workstation is online; updated when a wake event completes.
  bool online;
  /// Direct LAN `host:port` endpoint.
  final String lanEndpoint;
  /// Host MAC address formatted for display.
  final String macAddress;
  /// Wake strategies dispatched for this host.
  final List<WakeMethodConfig> wakeMethods;
  /// Displays advertised by the host; locally added virtual displays are appended here.
  final List<DisplayDescriptor> displays;
  /// Status line shown on the host card.
  String lastSeenLabel;
}
