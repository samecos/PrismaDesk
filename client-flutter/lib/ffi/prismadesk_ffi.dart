import 'dart:async';
import 'dart:convert';
import 'dart:ffi' as ffi;
import 'dart:io';

import 'package:ffi/ffi.dart';

import '../models/prisma_models.dart';

// ============================================================================
// Native C-ABI Signatures matching `crates/client-core/include/prismadesk_client.h`
// ============================================================================

typedef _CreateNative = ffi.Pointer<ffi.Void> Function(ffi.Pointer<Utf8>);
typedef _CreateDart = ffi.Pointer<ffi.Void> Function(ffi.Pointer<Utf8>);

typedef _DestroyNative = ffi.Void Function(ffi.Pointer<ffi.Void>);
typedef _DestroyDart = void Function(ffi.Pointer<ffi.Void>);

typedef _FreeStrNative = ffi.Void Function(ffi.Pointer<Utf8>);
typedef _FreeStrDart = void Function(ffi.Pointer<Utf8>);

typedef _HandleStrNative = ffi.Int32 Function(
  ffi.Pointer<ffi.Void>,
  ffi.Pointer<Utf8>,
);
typedef _HandleStrDart = int Function(
  ffi.Pointer<ffi.Void>,
  ffi.Pointer<Utf8>,
);

typedef _HandleOnlyIntNative = ffi.Int32 Function(ffi.Pointer<ffi.Void>);
typedef _HandleOnlyIntDart = int Function(ffi.Pointer<ffi.Void>);

typedef _HandleOnlyStrNative = ffi.Pointer<Utf8> Function(ffi.Pointer<ffi.Void>);
typedef _HandleOnlyStrDart = ffi.Pointer<Utf8> Function(ffi.Pointer<ffi.Void>);

typedef _SendPowerNative = ffi.Int32 Function(
  ffi.Pointer<ffi.Void>,
  ffi.Uint8,
  ffi.Uint8,
  ffi.Uint16,
);
typedef _SendPowerDart = int Function(
  ffi.Pointer<ffi.Void>,
  int,
  int,
  int,
);

typedef _SendPointerNative = ffi.Int32 Function(
  ffi.Pointer<ffi.Void>,
  ffi.Uint64,
  ffi.Uint8,
  ffi.Float,
  ffi.Float,
  ffi.Int32,
  ffi.Int32,
  ffi.Uint8,
  ffi.Uint8,
  ffi.Float,
  ffi.Float,
  ffi.Uint8,
);
typedef _SendPointerDart = int Function(
  ffi.Pointer<ffi.Void>,
  int,
  int,
  double,
  double,
  int,
  int,
  int,
  int,
  double,
  double,
  int,
);

typedef _SendKeyNative = ffi.Int32 Function(
  ffi.Pointer<ffi.Void>,
  ffi.Uint16,
  ffi.Uint16,
  ffi.Uint8,
  ffi.Uint8,
);
typedef _SendKeyDart = int Function(
  ffi.Pointer<ffi.Void>,
  int,
  int,
  int,
  int,
);

typedef _SendTouchPenNative = ffi.Int32 Function(
  ffi.Pointer<ffi.Void>,
  ffi.Uint64,
  ffi.Uint8,
  ffi.Uint32,
  ffi.Uint8,
  ffi.Float,
  ffi.Float,
  ffi.Float,
  ffi.Float,
  ffi.Float,
  ffi.Uint8,
  ffi.Uint8,
);
typedef _SendTouchPenDart = int Function(
  ffi.Pointer<ffi.Void>,
  int,
  int,
  int,
  int,
  double,
  double,
  double,
  double,
  double,
  int,
  int,
);

/// Production `dart:ffi` binding to `prismadesk-client-core` (`libprismadesk_client_core`)
/// with graceful mock fallback when the compiled native shared library is not bundled in UI preview.
class PrismaDeskFfi {
  PrismaDeskFfi._({
    required this.isMockMode,
    ffi.DynamicLibrary? lib,
    ffi.Pointer<ffi.Void>? handle,
  })  : _lib = lib,
        _handle = handle {
    if (!isMockMode && _lib != null) {
      _destroy = _lib!.lookupFunction<_DestroyNative, _DestroyDart>(
        'prismadesk_client_destroy',
      );
      _freeString = _lib!.lookupFunction<_FreeStrNative, _FreeStrDart>(
        'prismadesk_client_free_string',
      );
      _configureCluster = _lib!.lookupFunction<_HandleStrNative, _HandleStrDart>(
        'prismadesk_client_configure_cluster',
      );
      _probeNatJson =
          _lib!.lookupFunction<_HandleOnlyStrNative, _HandleOnlyStrDart>(
        'prismadesk_client_probe_nat_json',
      );
      _connectJson = _lib!.lookupFunction<_HandleStrNative, _HandleStrDart>(
        'prismadesk_client_connect_json',
      );
      _disconnect =
          _lib!.lookupFunction<_HandleOnlyIntNative, _HandleOnlyIntDart>(
        'prismadesk_client_disconnect',
      );
      _triggerWakeJson = _lib!.lookupFunction<_HandleStrNative, _HandleStrDart>(
        'prismadesk_client_trigger_wake_json',
      );
      _sendPowerAction =
          _lib!.lookupFunction<_SendPowerNative, _SendPowerDart>(
        'prismadesk_client_send_power_action',
      );
      _sendPointer = _lib!.lookupFunction<_SendPointerNative, _SendPointerDart>(
        'prismadesk_client_send_pointer',
      );
      _sendKey = _lib!.lookupFunction<_SendKeyNative, _SendKeyDart>(
        'prismadesk_client_send_key',
      );
      _sendTouchPen =
          _lib!.lookupFunction<_SendTouchPenNative, _SendTouchPenDart>(
        'prismadesk_client_send_touch_pen',
      );
      _sendUnicode = _lib!.lookupFunction<_HandleStrNative, _HandleStrDart>(
        'prismadesk_client_send_unicode',
      );
      _virtualDisplayJson =
          _lib!.lookupFunction<_HandleStrNative, _HandleStrDart>(
        'prismadesk_client_virtual_display_json',
      );
      _seamlessCommandJson =
          _lib!.lookupFunction<_HandleStrNative, _HandleStrDart>(
        'prismadesk_client_seamless_command_json',
      );
      _getSeamlessWindowsJson =
          _lib!.lookupFunction<_HandleOnlyStrNative, _HandleOnlyStrDart>(
        'prismadesk_client_get_seamless_windows_json',
      );
      _getStatsJson =
          _lib!.lookupFunction<_HandleOnlyStrNative, _HandleOnlyStrDart>(
        'prismadesk_client_get_stats_json',
      );
      _pollUiEventJson =
          _lib!.lookupFunction<_HandleOnlyStrNative, _HandleOnlyStrDart>(
        'prismadesk_client_poll_ui_event_json',
      );
    }
  }

  final bool isMockMode;
  final ffi.DynamicLibrary? _lib;
  ffi.Pointer<ffi.Void>? _handle;

  late final _DestroyDart _destroy;
  late final _FreeStrDart _freeString;
  late final _HandleStrDart _configureCluster;
  late final _HandleOnlyStrDart _probeNatJson;
  late final _HandleStrDart _connectJson;
  late final _HandleOnlyIntDart _disconnect;
  late final _HandleStrDart _triggerWakeJson;
  late final _SendPowerDart _sendPowerAction;
  late final _SendPointerDart _sendPointer;
  late final _SendKeyDart _sendKey;
  late final _SendTouchPenDart _sendTouchPen;
  late final _HandleStrDart _sendUnicode;
  late final _HandleStrDart _virtualDisplayJson;
  late final _HandleStrDart _seamlessCommandJson;
  late final _HandleOnlyStrDart _getSeamlessWindowsJson;
  late final _HandleOnlyStrDart _getStatsJson;
  late final _HandleOnlyStrDart _pollUiEventJson;

  final List<String> _mockEventQueue = <String>[];
  SessionStats _mockStats = SessionStats.disconnected();

  static ffi.DynamicLibrary? _tryOpenLibrary() {
    try {
      if (Platform.isMacOS) {
        return ffi.DynamicLibrary.open('libprismadesk_client_core.dylib');
      } else if (Platform.isWindows) {
        return ffi.DynamicLibrary.open('prismadesk_client_core.dll');
      } else if (Platform.isAndroid || Platform.isLinux) {
        return ffi.DynamicLibrary.open('libprismadesk_client_core.so');
      } else if (Platform.isIOS) {
        return ffi.DynamicLibrary.process();
      }
    } catch (_) {
      return null;
    }
    return null;
  }

  factory PrismaDeskFfi.open({String deviceId = 'prismadesk-studio-client'}) {
    final lib = _tryOpenLibrary();
    if (lib == null) {
      return PrismaDeskFfi._(isMockMode: true);
    }
    try {
      final createFn = lib.lookupFunction<_CreateNative, _CreateDart>(
        'prismadesk_client_create',
      );
      final devPtr = deviceId.toNativeUtf8();
      final handle = createFn(devPtr);
      malloc.free(devPtr);
      if (handle == ffi.nullptr) {
        return PrismaDeskFfi._(isMockMode: true);
      }
      return PrismaDeskFfi._(isMockMode: false, lib: lib, handle: handle);
    } catch (_) {
      return PrismaDeskFfi._(isMockMode: true);
    }
  }

  void dispose() {
    if (!isMockMode && _handle != null && _handle != ffi.nullptr) {
      _destroy(_handle!);
      _handle = ffi.nullptr;
    }
  }

  int _callWithUtf8(_HandleStrDart fn, String text) {
    final ptr = text.toNativeUtf8();
    try {
      return fn(_handle!, ptr);
    } finally {
      malloc.free(ptr);
    }
  }

  String? _readAndFreeOwnedString(ffi.Pointer<Utf8> ptr) {
    if (ptr == ffi.nullptr) return null;
    try {
      return ptr.toDartString();
    } finally {
      _freeString(ptr);
    }
  }

  bool configureCluster(ServerClusterConfig config) {
    if (isMockMode) return true;
    return _callWithUtf8(_configureCluster, config.toJsonString()) == 0;
  }

  NatDiagnosticReport probeNatDiagnostics() {
    if (isMockMode) {
      return const NatDiagnosticReport(
        natTypeLabel: 'PortRestrictedCone (Dual-Port STUN verified)',
        hasGlobalIpv6: true,
        candidates: [
          'LanDirect → 192.168.1.42:51820',
          'Ipv6Direct → [240e:3b1:8200::42]:51820',
          'Ipv4HolePunch → 203.0.113.88:51820',
        ],
      );
    }
    final raw = _readAndFreeOwnedString(_probeNatJson(_handle!));
    if (raw == null) {
      return const NatDiagnosticReport(
        natTypeLabel: 'Unknown',
        hasGlobalIpv6: false,
        candidates: [],
      );
    }
    return NatDiagnosticReport.fromJson(
      jsonDecode(raw) as Map<String, dynamic>,
    );
  }

  bool connectCluster({
    required String targetDeviceId,
    required String password,
    required Map<String, dynamic> viewMode,
    bool preferRelayStandby = true,
  }) {
    if (isMockMode) {
      _mockStats = SessionStats(
        state: SessionConnectionState.connected,
        sessionId: 0x5070BEEF,
        targetDeviceId: targetDeviceId,
        activeTier: TransportTier.lanDirect,
        isRelayed: false,
        remoteEndpoint: '192.168.1.105:21116',
        localNatLabel: 'PortRestrictedCone',
        rttMs: 0.8,
        fps: 120.0,
        bitrateMbps: 142.6,
        activeCodec: VideoCodec.av1,
        activeChroma: ChromaFormat.yuv444Native,
        fecRecoveredFrames: 3,
        nacksSent: 0,
        rfiSent: 0,
        hostGpuName: 'NVIDIA GeForce RTX 5070 Ti',
        hostEncodeMs: 1.4,
        networkTransitMs: 0.4,
      );
      return true;
    }
    final payload = jsonEncode({
      'mode': 'cluster',
      'target_device_id': targetDeviceId,
      'password': password,
      'view_mode': viewMode,
      'prefer_relay_standby': preferRelayStandby,
    });
    return _callWithUtf8(_connectJson, payload) == 0;
  }

  bool connectDirectLan({
    required String hostAddr,
    required String hostDeviceId,
    required String password,
    required Map<String, dynamic> viewMode,
  }) {
    if (isMockMode) {
      return connectCluster(
        targetDeviceId: hostDeviceId,
        password: password,
        viewMode: viewMode,
      );
    }
    final payload = jsonEncode({
      'mode': 'direct_lan',
      'host_addr': hostAddr,
      'host_device_id': hostDeviceId,
      'password': password,
      'view_mode': viewMode,
    });
    return _callWithUtf8(_connectJson, payload) == 0;
  }

  void disconnect() {
    if (isMockMode) {
      _mockStats = SessionStats.disconnected();
      return;
    }
    _disconnect(_handle!);
  }

  bool triggerWakePlan({
    required String targetDeviceId,
    required List<WakeMethodConfig> methods,
  }) {
    if (isMockMode) {
      _scheduleMockWakeEvents(targetDeviceId);
      return true;
    }
    final payload = jsonEncode({
      'target_device_id': targetDeviceId,
      'methods': methods.map((m) => m.toJson()).toList(),
      'server_listen_secs': 8,
    });
    return _callWithUtf8(_triggerWakeJson, payload) == 0;
  }

  void _scheduleMockWakeEvents(String targetDeviceId) {
    final stages = [
      (
        250,
        'MagicPacketSent',
        '3x IEEE 802.3 WoL Magic Packets dispatched via LAN Wake-Buddy + WAN DDNS',
      ),
      (
        900,
        'WebhookTriggered',
        'HomeAssistant switch.workstation_ac confirmed AC power ON',
      ),
      (
        1800,
        'LanPingResponding',
        'Host NIC responded to ARP/ICMP probe on 192.168.1.105 (0.6ms)',
      ),
      (
        2800,
        'HostServiceOnline',
        'Windows Session 0 PrismaDesk Host Service online & ready for unlock!',
      ),
    ];
    for (final (delayMs, stage, detail) in stages) {
      Timer(Duration(milliseconds: delayMs), () {
        _mockEventQueue.add(jsonEncode({
          'type': 'wake_progress',
          'progress': {
            'request_id': 9001,
            'target_device_id': targetDeviceId,
            'stage': stage,
            'detail': detail,
            'source': 'wake_orchestrator',
          },
        }));
      });
    }
  }

  bool sendPowerAction(
    HostPowerAction action, {
    bool force = false,
    int delaySecs = 0,
  }) {
    if (isMockMode) return true;
    return _sendPowerAction(_handle!, action.code, force ? 1 : 0, delaySecs) ==
        0;
  }

  /// Zero-JSON binary pointer input FFI (`kind`: 0=AbsMove, 1=RelMove, 2=Button, 3=Wheel).
  void sendPointer({
    required int surfaceId,
    required int kind,
    double normX = 0,
    double normY = 0,
    int dx = 0,
    int dy = 0,
    int button = 0,
    bool pressed = false,
    double wheelDx = 0,
    double wheelDy = 0,
    bool pixelPrecise = false,
  }) {
    if (isMockMode) return;
    _sendPointer(
      _handle!,
      surfaceId,
      kind,
      normX,
      normY,
      dx,
      dy,
      button,
      pressed ? 1 : 0,
      wheelDx,
      wheelDy,
      pixelPrecise ? 1 : 0,
    );
  }

  /// Zero-JSON hardware scancode keyboard input FFI.
  void sendKey({
    required int scancode,
    required int vkCode,
    required bool pressed,
    bool isExtended = false,
  }) {
    if (isMockMode) return;
    _sendKey(
      _handle!,
      scancode,
      vkCode,
      pressed ? 1 : 0,
      isExtended ? 1 : 0,
    );
  }

  /// Zero-JSON multi-touch & Apple Pencil / Stylus pressure + tilt FFI.
  void sendTouchPen({
    required int surfaceId,
    required bool isStylus,
    required int pointerId,
    required int phase,
    required double normX,
    required double normY,
    double pressure = 1.0,
    double tiltX = 0.0,
    double tiltY = 0.0,
    bool barrelButton = false,
    bool eraser = false,
  }) {
    if (isMockMode) return;
    _sendTouchPen(
      _handle!,
      surfaceId,
      isStylus ? 1 : 0,
      pointerId,
      phase,
      normX,
      normY,
      pressure,
      tiltX,
      tiltY,
      barrelButton ? 1 : 0,
      eraser ? 1 : 0,
    );
  }

  void sendUnicode(String text) {
    if (isMockMode) return;
    _callWithUtf8(_sendUnicode, text);
  }

  bool sendVirtualDisplayCommand(Map<String, dynamic> cmd) {
    if (isMockMode) return true;
    return _callWithUtf8(_virtualDisplayJson, jsonEncode(cmd)) == 0;
  }

  bool sendSeamlessCommand(Map<String, dynamic> cmd) {
    if (isMockMode) return true;
    return _callWithUtf8(_seamlessCommandJson, jsonEncode(cmd)) == 0;
  }

  List<AnchoredWindowView> getSeamlessWindows() {
    if (isMockMode) return const [];
    final raw = _readAndFreeOwnedString(_getSeamlessWindowsJson(_handle!));
    if (raw == null) return const [];
    final list = jsonDecode(raw) as List<dynamic>;
    return list
        .map((e) => AnchoredWindowView.fromJson(e as Map<String, dynamic>))
        .toList();
  }

  SessionStats getStats() {
    if (isMockMode) return _mockStats;
    final raw = _readAndFreeOwnedString(_getStatsJson(_handle!));
    if (raw == null) return SessionStats.disconnected();
    return SessionStats.fromJson(jsonDecode(raw) as Map<String, dynamic>);
  }

  Map<String, dynamic>? pollUiEvent() {
    if (isMockMode) {
      if (_mockEventQueue.isEmpty) return null;
      return jsonDecode(_mockEventQueue.removeAt(0)) as Map<String, dynamic>;
    }
    final raw = _readAndFreeOwnedString(_pollUiEventJson(_handle!));
    if (raw == null) return null;
    return jsonDecode(raw) as Map<String, dynamic>;
  }
}
