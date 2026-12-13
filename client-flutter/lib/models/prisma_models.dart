import 'dart:convert';

/// 5-tier Happy Eyeballs transport priority ladder matching `prismadesk_proto::TransportTier`.
enum TransportTier {
  lanDirect('Tier 0 • LAN Direct'),
  ipv6Direct('Tier 1 • IPv6 Direct'),
  upnpMapped('Tier 2 • UPnP Mapped'),
  ipv4HolePunch('Tier 3 • IPv4 P2P Punch'),
  relayUdp('Tier 4a • Self-Hosted UDP Relay'),
  relayTls443('Tier 4b • TLS-443 Relay');

  const TransportTier(this.label);
  final String label;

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

enum VideoCodec {
  hevc('HEVC'),
  av1('AV1'),
  h264('H.264');

  const VideoCodec(this.label);
  final String label;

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

enum ChromaFormat {
  yuv444Native('4:4:4 Lossless'),
  yuv444DualNv12('Dual-NV12 4:4:4'),
  yuv420('4:2:0 WAN'),
  losslessDirtyTile('Lossless Tile');

  const ChromaFormat(this.label);
  final String label;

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

enum SessionConnectionState {
  disconnected,
  probingNat,
  signaling,
  holePunching,
  authenticating,
  connected,
  failed;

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

enum WakeStage {
  magicPacketSent('Magic Packet Sent'),
  webhookTriggered('Smart Plug Triggered'),
  lanPingResponding('LAN Ping Responding'),
  hostServiceOnline('Session 0 Ready'),
  failed('Wake Failed');

  const WakeStage(this.label);
  final String label;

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

enum HostPowerAction {
  shutdown(0, 'Shutdown'),
  reboot(1, 'Reboot'),
  sleep(2, 'Sleep'),
  hibernate(3, 'Hibernate'),
  lockWorkstation(4, 'Lock Workstation'),
  sendCtrlAltDel(5, 'Send Ctrl+Alt+Del (Session 0)');

  const HostPowerAction(this.code, this.label);
  final int code;
  final String label;
}

class RelayNodeConfig {
  RelayNodeConfig({
    required this.regionName,
    required this.udpEndpoint,
    this.tls443Endpoint,
    this.measuredRttMs,
  });

  final String regionName;
  final String udpEndpoint;
  final String? tls443Endpoint;
  double? measuredRttMs;

  Map<String, dynamic> toJson() => {
        'region_name': regionName,
        'udp_endpoint': udpEndpoint,
        'tls443_endpoint': tls443Endpoint,
      };

  factory RelayNodeConfig.fromJson(Map<String, dynamic> json) => RelayNodeConfig(
        regionName: json['region_name'] as String? ?? 'Custom Relay',
        udpEndpoint: json['udp_endpoint'] as String? ?? '',
        tls443Endpoint: json['tls443_endpoint'] as String?,
      );
}

class ServerClusterConfig {
  ServerClusterConfig({
    required this.signalingEndpoint,
    required this.stunPrimary,
    required this.stunSecondary,
    required this.relayNodes,
    this.clusterAccessKey,
  });

  final String signalingEndpoint;
  final String stunPrimary;
  final String stunSecondary;
  final List<RelayNodeConfig> relayNodes;
  final String? clusterAccessKey;

  Map<String, dynamic> toJson() => {
        'signaling_endpoint': signalingEndpoint,
        'stun_primary': stunPrimary,
        'stun_secondary': stunSecondary,
        'relay_nodes': relayNodes.map((n) => n.toJson()).toList(),
        'cluster_access_key': clusterAccessKey,
      };

  String toJsonString() => jsonEncode(toJson());
}

class WakeMethodConfig {
  const WakeMethodConfig._(this.kind, this.payload);

  final String kind;
  final Map<String, dynamic> payload;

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

  Map<String, dynamic> toJson() => {kind: payload};
}

class WakeProgressEvent {
  const WakeProgressEvent({
    required this.requestId,
    required this.targetDeviceId,
    required this.stage,
    required this.detail,
    required this.source,
  });

  final int requestId;
  final String targetDeviceId;
  final WakeStage stage;
  final String detail;
  final String source;

  factory WakeProgressEvent.fromJson(Map<String, dynamic> json) =>
      WakeProgressEvent(
        requestId: (json['request_id'] as num?)?.toInt() ?? 0,
        targetDeviceId: json['target_device_id'] as String? ?? '',
        stage: WakeStage.fromWire(json['stage'] as String?),
        detail: json['detail'] as String? ?? '',
        source: json['source'] as String? ?? 'client',
      );
}

class DisplayDescriptor {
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

  final int displayId;
  final String name;
  final String gpuAdapterName;
  final bool isPrimary;
  final bool isVirtualIdd;
  final bool isSeamlessSandbox;
  final int desktopX;
  final int desktopY;
  final int width;
  final int height;
  final int refreshHz;
  final int dpiScalePercent;
  final bool hdrEnabled;

  String get resolutionLabel => '${width}x$height @ ${refreshHz}Hz';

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

class RemoteAppEntry {
  const RemoteAppEntry({
    required this.appId,
    required this.displayName,
    required this.executablePath,
    this.category = 'Productivity',
    this.defaultArgs = const [],
  });

  final String appId;
  final String displayName;
  final String executablePath;
  final String category;
  final List<String> defaultArgs;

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

enum SeamlessWindowKind {
  mainWindow,
  popupMenu,
  comboDropdown,
  tooltip,
  dialog,
  secondaryWindow;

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

class WindowBounds {
  const WindowBounds({
    required this.x,
    required this.y,
    required this.width,
    required this.height,
  });

  final int x;
  final int y;
  final int width;
  final int height;

  Map<String, dynamic> toJson() => {
        'x': x,
        'y': y,
        'width': width,
        'height': height,
      };

  factory WindowBounds.fromJson(Map<String, dynamic> json) => WindowBounds(
        x: (json['x'] as num?)?.toInt() ?? 0,
        y: (json['y'] as num?)?.toInt() ?? 0,
        width: (json['width'] as num?)?.toInt() ?? 800,
        height: (json['height'] as num?)?.toInt() ?? 600,
      );
}

class SeamlessWindowMetadata {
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

  final int windowId;
  final int ownerWindowId;
  final int processId;
  final int videoTrackId;
  final SeamlessWindowKind kind;
  final String title;
  final WindowBounds bounds;
  final int dpiScalePercent;
  final bool isResizable;
  final bool isFocused;
  final int zOrder;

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

class AnchoredWindowView {
  const AnchoredWindowView({
    required this.meta,
    required this.isTransientPopup,
    required this.parentAnchorOffsetX,
    required this.parentAnchorOffsetY,
    required this.hasResolvedOwner,
  });

  final SeamlessWindowMetadata meta;
  final bool isTransientPopup;
  final int parentAnchorOffsetX;
  final int parentAnchorOffsetY;
  final bool hasResolvedOwner;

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

class SessionStats {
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

  final SessionConnectionState state;
  final int sessionId;
  final String targetDeviceId;
  final TransportTier? activeTier;
  final bool isRelayed;
  final String remoteEndpoint;
  final String localNatLabel;
  final double rttMs;
  final double fps;
  final double bitrateMbps;
  final VideoCodec activeCodec;
  final ChromaFormat activeChroma;
  final int fecRecoveredFrames;
  final int nacksSent;
  final int rfiSent;
  final String hostGpuName;
  final double hostEncodeMs;
  final double networkTransitMs;

  String get hudSummary {
    final tierLabel = activeTier?.label ?? 'Standby';
    return '$tierLabel • ${activeCodec.label} ${activeChroma.label} • '
        '${rttMs.toStringAsFixed(1)}ms • ${fps.round()} FPS';
  }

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

class NatDiagnosticReport {
  const NatDiagnosticReport({
    required this.natTypeLabel,
    required this.hasGlobalIpv6,
    required this.candidates,
  });

  final String natTypeLabel;
  final bool hasGlobalIpv6;
  final List<String> candidates;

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

class HostProfile {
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

  final String deviceId;
  final String name;
  final String gpuName;
  final String codecBadge;
  bool online;
  final String lanEndpoint;
  final String macAddress;
  final List<WakeMethodConfig> wakeMethods;
  final List<DisplayDescriptor> displays;
  String lastSeenLabel;
}
