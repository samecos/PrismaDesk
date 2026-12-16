// ============================================================================
// PrismaDesk FFI bridge: `dart:ffi` bindings to the Rust client engine
// (`crates/client-core/src/ffi.rs`, declared in `prismadesk_client.h`).
//
// Loads the platform `client-core` shared library at runtime and falls back
// to an in-memory "Engine Preview Mode" mock when the library cannot be opened
// or no engine handle can be created. JSON payloads match the Rust serde
// models; Rust-owned strings are copied into Dart and released with
// `prismadesk_client_free_string`.
// ============================================================================
import 'dart:async';
import 'dart:convert';
import 'dart:ffi' as ffi;
import 'dart:io';

import 'package:ffi/ffi.dart';

import '../models/prisma_models.dart';

// ============================================================================
// Native C-ABI Signatures matching `crates/client-core/include/prismadesk_client.h`
// ============================================================================

/// Native signature for `prismadesk_client_create`: device id C string to handle pointer.
typedef _CreateNative = ffi.Pointer<ffi.Void> Function(ffi.Pointer<Utf8>);
typedef _CreateDart = ffi.Pointer<ffi.Void> Function(ffi.Pointer<Utf8>);

/// Native signature for `prismadesk_client_destroy`: releases a handle.
typedef _DestroyNative = ffi.Void Function(ffi.Pointer<ffi.Void>);
typedef _DestroyDart = void Function(ffi.Pointer<ffi.Void>);

/// Native signature for `prismadesk_client_free_string`: frees a library-owned string.
typedef _FreeStrNative = ffi.Void Function(ffi.Pointer<Utf8>);
typedef _FreeStrDart = void Function(ffi.Pointer<Utf8>);

/// Native signature for handle + C-string JSON calls returning a status code.
typedef _HandleStrNative = ffi.Int32 Function(
  ffi.Pointer<ffi.Void>,
  ffi.Pointer<Utf8>,
);
typedef _HandleStrDart = int Function(
  ffi.Pointer<ffi.Void>,
  ffi.Pointer<Utf8>,
);

/// Native signature for handle-only calls returning a status code (disconnect).
typedef _HandleOnlyIntNative = ffi.Int32 Function(ffi.Pointer<ffi.Void>);
typedef _HandleOnlyIntDart = int Function(ffi.Pointer<ffi.Void>);

/// Native signature for handle-only calls returning a library-owned string.
typedef _HandleOnlyStrNative = ffi.Pointer<Utf8> Function(ffi.Pointer<ffi.Void>);
typedef _HandleOnlyStrDart = ffi.Pointer<Utf8> Function(ffi.Pointer<ffi.Void>);

/// Native signature for `prismadesk_client_send_power_action` (kind, force, delay).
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

/// Native signature for `prismadesk_client_send_pointer` (binary pointer fast path).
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

/// Native signature for `prismadesk_client_send_key` (binary keyboard fast path).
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

/// Native signature for `prismadesk_client_send_touch_pen` (touch and stylus fast path).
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

/// `dart:ffi` binding to the Rust client engine with a mock preview fallback.
///
/// Instances are created with `open`. When the platform shared library is
/// missing or the native handle cannot be created, the instance enters mock
/// ("Engine Preview Mode") mode: every call succeeds locally, `getStats`
/// returns in-memory telemetry and wake progress events are synthesized with
/// timers.
///
/// Outside mock mode the instance owns one native `PrismaClientHandle`
/// created by `prismadesk_client_create`; call `dispose` to release it.
/// Native calls, including connect and NAT probe, block the calling thread
/// until the library returns.
/// with graceful mock fallback when the compiled native shared library is not bundled in UI preview.
class PrismaDeskFfi {
  /// Creates a binding, resolving every C symbol when a native handle is supplied.
  ///
  /// When `isMockMode` is true the `late final` function fields stay
  /// uninitialized because every public method short-circuits in mock mode.
  PrismaDeskFfi._({
    required this.isMockMode,
    ffi.DynamicLibrary? lib,
    ffi.Pointer<ffi.Void>? handle,
  })  : _lib = lib,
        _handle = handle {
    if (!isMockMode && _lib != null) {
      _destroy = _lib.lookupFunction<_DestroyNative, _DestroyDart>(
        'prismadesk_client_destroy',
      );
      _freeString = _lib.lookupFunction<_FreeStrNative, _FreeStrDart>(
        'prismadesk_client_free_string',
      );
      _configureCluster = _lib.lookupFunction<_HandleStrNative, _HandleStrDart>(
        'prismadesk_client_configure_cluster',
      );
      _probeNatJson =
          _lib.lookupFunction<_HandleOnlyStrNative, _HandleOnlyStrDart>(
        'prismadesk_client_probe_nat_json',
      );
      _connectJson = _lib.lookupFunction<_HandleStrNative, _HandleStrDart>(
        'prismadesk_client_connect_json',
      );
      _disconnect =
          _lib.lookupFunction<_HandleOnlyIntNative, _HandleOnlyIntDart>(
        'prismadesk_client_disconnect',
      );
      _triggerWakeJson = _lib.lookupFunction<_HandleStrNative, _HandleStrDart>(
        'prismadesk_client_trigger_wake_json',
      );
      _sendPowerAction =
          _lib.lookupFunction<_SendPowerNative, _SendPowerDart>(
        'prismadesk_client_send_power_action',
      );
      _sendPointer = _lib.lookupFunction<_SendPointerNative, _SendPointerDart>(
        'prismadesk_client_send_pointer',
      );
      _sendKey = _lib.lookupFunction<_SendKeyNative, _SendKeyDart>(
        'prismadesk_client_send_key',
      );
      _sendTouchPen =
          _lib.lookupFunction<_SendTouchPenNative, _SendTouchPenDart>(
        'prismadesk_client_send_touch_pen',
      );
      _sendUnicode = _lib.lookupFunction<_HandleStrNative, _HandleStrDart>(
        'prismadesk_client_send_unicode',
      );
      _virtualDisplayJson =
          _lib.lookupFunction<_HandleStrNative, _HandleStrDart>(
        'prismadesk_client_virtual_display_json',
      );
      _seamlessCommandJson =
          _lib.lookupFunction<_HandleStrNative, _HandleStrDart>(
        'prismadesk_client_seamless_command_json',
      );
      _getSeamlessWindowsJson =
          _lib.lookupFunction<_HandleOnlyStrNative, _HandleOnlyStrDart>(
        'prismadesk_client_get_seamless_windows_json',
      );
      _getStatsJson =
          _lib.lookupFunction<_HandleOnlyStrNative, _HandleOnlyStrDart>(
        'prismadesk_client_get_stats_json',
      );
      _pollUiEventJson =
          _lib.lookupFunction<_HandleOnlyStrNative, _HandleOnlyStrDart>(
        'prismadesk_client_poll_ui_event_json',
      );
    }
  }

  /// Whether this instance serves mock preview data instead of the Rust engine.
  final bool isMockMode;
  /// Dynamically loaded client-core library, or `null` in mock mode.
  final ffi.DynamicLibrary? _lib;
  /// Native `PrismaClientHandle*` owned by this binding; set to `ffi.nullptr` after `dispose`.
  ffi.Pointer<ffi.Void>? _handle;

  /// Bound `prismadesk_client_destroy` symbol; uninitialized in mock mode.
  late final _DestroyDart _destroy;
  /// Bound `prismadesk_client_free_string` symbol; uninitialized in mock mode.
  late final _FreeStrDart _freeString;
  /// Bound `prismadesk_client_configure_cluster` symbol; uninitialized in mock mode.
  late final _HandleStrDart _configureCluster;
  /// Bound `prismadesk_client_probe_nat_json` symbol; uninitialized in mock mode.
  late final _HandleOnlyStrDart _probeNatJson;
  /// Bound `prismadesk_client_connect_json` symbol; uninitialized in mock mode.
  late final _HandleStrDart _connectJson;
  /// Bound `prismadesk_client_disconnect` symbol; uninitialized in mock mode.
  late final _HandleOnlyIntDart _disconnect;
  /// Bound `prismadesk_client_trigger_wake_json` symbol; uninitialized in mock mode.
  late final _HandleStrDart _triggerWakeJson;
  /// Bound `prismadesk_client_send_power_action` symbol; uninitialized in mock mode.
  late final _SendPowerDart _sendPowerAction;
  /// Bound `prismadesk_client_send_pointer` symbol; uninitialized in mock mode.
  late final _SendPointerDart _sendPointer;
  /// Bound `prismadesk_client_send_key` symbol; uninitialized in mock mode.
  late final _SendKeyDart _sendKey;
  /// Bound `prismadesk_client_send_touch_pen` symbol; uninitialized in mock mode.
  late final _SendTouchPenDart _sendTouchPen;
  /// Bound `prismadesk_client_send_unicode` symbol; uninitialized in mock mode.
  late final _HandleStrDart _sendUnicode;
  /// Bound `prismadesk_client_virtual_display_json` symbol; uninitialized in mock mode.
  late final _HandleStrDart _virtualDisplayJson;
  /// Bound `prismadesk_client_seamless_command_json` symbol; uninitialized in mock mode.
  late final _HandleStrDart _seamlessCommandJson;
  /// Bound `prismadesk_client_get_seamless_windows_json` symbol; uninitialized in mock mode.
  late final _HandleOnlyStrDart _getSeamlessWindowsJson;
  /// Bound `prismadesk_client_get_stats_json` symbol; uninitialized in mock mode.
  late final _HandleOnlyStrDart _getStatsJson;
  /// Bound `prismadesk_client_poll_ui_event_json` symbol; uninitialized in mock mode.
  late final _HandleOnlyStrDart _pollUiEventJson;

  /// Synthetic `wake_progress` event payloads queued in mock mode.
  final List<String> _mockEventQueue = <String>[];
  /// Canned session telemetry returned by `getStats` in mock mode.
  SessionStats _mockStats = SessionStats.disconnected();

  /// Opens the platform client-core shared library, returning `null` on failure.
  ///
  /// macOS, Windows and Android/Linux load `libprismadesk_client_core.dylib`,
  /// `prismadesk_client_core.dll` and `libprismadesk_client_core.so` by name;
  /// iOS resolves symbols from the current process. Any load error is swallowed
  /// so callers fall back to mock mode.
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

  /// Opens the native client engine, falling back to mock preview mode.
  ///
  /// `deviceId` is passed to `prismadesk_client_create` as a NUL-terminated
  /// UTF-8 string and its native buffer is freed immediately after the call.
  /// Returns a mock instance when the shared library is unavailable, when
  /// `prismadesk_client_create` returns `NULL`, or when symbol lookup throws.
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

  /// Destroys the native engine handle, disconnecting any active session.
  ///
  /// A no-op in mock mode or when the handle was already destroyed. After
  /// disposal, later native calls pass a `NULL` handle and fail through the
  /// library's `PRISMA_ERR_NULL_HANDLE` paths.
  void dispose() {
    if (!isMockMode && _handle != null && _handle != ffi.nullptr) {
      _destroy(_handle!);
      _handle = ffi.nullptr;
    }
  }

  /// Invokes `fn` with `text` encoded as NUL-terminated UTF-8 and the handle.
  ///
  /// The temporary native buffer is always freed. Returns the raw `int32_t`
  /// status code from the C function (`0` is `PRISMA_OK`).
  int _callWithUtf8(_HandleStrDart fn, String text) {
    final ptr = text.toNativeUtf8();
    try {
      return fn(_handle!, ptr);
    } finally {
      malloc.free(ptr);
    }
  }

  /// Copies a library-allocated C string into a Dart string and frees it.
  ///
  /// Returns `null` when `ptr` is `NULL`; otherwise the native string is
  /// released with `prismadesk_client_free_string` even if decoding throws.
  String? _readAndFreeOwnedString(ffi.Pointer<Utf8> ptr) {
    if (ptr == ffi.nullptr) return null;
    try {
      return ptr.toDartString();
    } finally {
      _freeString(ptr);
    }
  }

  /// Stores `config` on the native handle for later cluster connects and NAT probes.
  ///
  /// Serializes [ServerClusterConfig] to the `cluster_json` accepted by
  /// `prismadesk_client_configure_cluster` and returns whether the call
  /// returned `PRISMA_OK`. Always returns `true` in mock mode.
  bool configureCluster(ServerClusterConfig config) {
    if (isMockMode) return true;
    return _callWithUtf8(_configureCluster, config.toJsonString()) == 0;
  }

  /// Runs the dual-port STUN/NAT probe and returns a parsed diagnostic report.
  ///
  /// Blocks the calling thread while `prismadesk_client_probe_nat_json` runs.
  /// Returns canned `PortRestrictedCone` data in mock mode, and an `Unknown`
  /// report with no candidates when the native call fails or returns `NULL`.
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

  /// Connects to `targetDeviceId` through the configured signaling/relay cluster.
  ///
  /// Sends `{"mode":"cluster", ...}` with `ConnectOptions` fields to
  /// `prismadesk_client_connect_json`; `preferRelayStandby` defaults to `true`.
  /// Returns whether the native call returned `PRISMA_OK`; a session-establishment
  /// failure also queues a `connect_failed` UI event (null-handle, invalid-UTF-8
  /// and JSON-parse failures return early without one). In mock mode it stores
  /// canned connected telemetry in `_mockStats` and returns `true`.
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

  /// Connects directly to a host on the local network without signaling.
  ///
  /// Sends `{"mode":"direct_lan", ...}` with `DirectLanConnectOptions`
  /// fields to `prismadesk_client_connect_json`. In mock mode delegates to
  /// `connectCluster` so the preview still shows a connected session. Returns
  /// whether the native call returned `PRISMA_OK`.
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

  /// Disconnects the active session, if any.
  ///
  /// Ignores the native status code. In mock mode resets `_mockStats` to the
  /// disconnected baseline; the native side leaves the Seamless window store
  /// untouched until the next connect.
  void disconnect() {
    if (isMockMode) {
      _mockStats = SessionStats.disconnected();
      return;
    }
    _disconnect(_handle!);
  }

  /// Starts the asynchronous 3-in-1 wake plan for `targetDeviceId`.
  ///
  /// Sends a `WakeHostPlan` JSON containing `methods` and
  /// `server_listen_secs` 8 to `prismadesk_client_trigger_wake_json`. Progress
  /// arrives later as `wake_progress` UI events polled by `pollUiEvent`. In
  /// mock mode schedules four synthetic progress events with timers and
  /// returns `true`.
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

  /// Queues four synthetic `wake_progress` events for mock mode.
  ///
  /// Each stage is appended after its timer delay (250 to 2800 ms); the timers
  /// are fire-and-forget and are not cancelled when the binding is disposed.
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

  /// Sends a one-click host power or session command.
  ///
  /// `force` applies to shutdown and reboot and `delaySecs` to shutdown, as in
  /// `prismadesk_client_send_power_action`. Returns whether the native call
  /// returned `PRISMA_OK`; always `true` in mock mode.
  bool sendPowerAction(
    HostPowerAction action, {
    bool force = false,
    int delaySecs = 0,
  }) {
    if (isMockMode) return true;
    return _sendPowerAction(_handle!, action.code, force ? 1 : 0, delaySecs) ==
        0;
  }

  /// Sends a pointer event over the zero-JSON binary input path.
  ///
  /// `kind` selects the payload: 0 sends normalized absolute coordinates
  /// (`normX`/`normY`), 1 sends relative deltas (`dx`/`dy`), 2 sends a button
  /// transition (`button` 0 left, 1 right, 2 middle, 3 back, others forward;
  /// `pressed`), and 3 sends wheel deltas (`wheelDx`/`wheelDy`;
  /// `pixelPrecise`). The native status code is ignored, so events sent without
  /// a connected session are dropped. No-op in mock mode.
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

  /// Sends a keyboard event over the zero-JSON binary input path.
  ///
  /// `scancode` is forwarded as the hardware scan code and `vkCode` as the
  /// virtual-key code; `isExtended` marks extended keys. The native status
  /// code is ignored. No-op in mock mode.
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

  /// Sends a touch or stylus/pen event over the zero-JSON binary input path.
  ///
  /// When `isStylus` is true the pen fields (`pressure`, `tiltX`, `tiltY`,
  /// `barrelButton`, `eraser`) are sent and `pointerId` is ignored; otherwise
  /// a touch point identified by `pointerId` is sent. `phase` is 0 down,
  /// 1 move, 2 up and any other value cancels, matching
  /// `prismadesk_client_send_touch_pen`. The native status code is ignored.
  /// No-op in mock mode.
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

  /// Injects `text` as a Unicode text input event.
  ///
  /// The native engine copies the UTF-8 string, and the returned status code is
  /// ignored. No-op in mock mode.
  void sendUnicode(String text) {
    if (isMockMode) return;
    _callWithUtf8(_sendUnicode, text);
  }

  /// Sends a `VirtualDisplayCommand` JSON object to the connected host.
  ///
  /// Returns whether the native call returned `PRISMA_OK`; this is false when
  /// no session is connected or the JSON is rejected. Always `true` in mock
  /// mode.
  bool sendVirtualDisplayCommand(Map<String, dynamic> cmd) {
    if (isMockMode) return true;
    return _callWithUtf8(_virtualDisplayJson, jsonEncode(cmd)) == 0;
  }

  /// Sends a `SeamlessClientCommand` JSON object to the connected host.
  ///
  /// Returns whether the native call returned `PRISMA_OK`. Always `true` in
  /// mock mode.
  bool sendSeamlessCommand(Map<String, dynamic> cmd) {
    if (isMockMode) return true;
    return _callWithUtf8(_seamlessCommandJson, jsonEncode(cmd)) == 0;
  }

  /// Returns the current Seamless RemoteApp window-tree snapshot.
  ///
  /// Parses the JSON array returned by
  /// `prismadesk_client_get_seamless_windows_json` into [AnchoredWindowView]
  /// entries. Returns an empty list in mock mode or when the native call
  /// returns `NULL`.
  List<AnchoredWindowView> getSeamlessWindows() {
    if (isMockMode) return const [];
    final raw = _readAndFreeOwnedString(_getSeamlessWindowsJson(_handle!));
    if (raw == null) return const [];
    final list = jsonDecode(raw) as List<dynamic>;
    return list
        .map((e) => AnchoredWindowView.fromJson(e as Map<String, dynamic>))
        .toList();
  }

  /// Returns the latest session telemetry snapshot.
  ///
  /// Parses `SessionStats` JSON from `prismadesk_client_get_stats_json`,
  /// falling back to `SessionStats.disconnected` when the native call returns
  /// `NULL`. In mock mode returns the in-memory `_mockStats` updated by
  /// connect and disconnect.
  SessionStats getStats() {
    if (isMockMode) return _mockStats;
    final raw = _readAndFreeOwnedString(_getStatsJson(_handle!));
    if (raw == null) return SessionStats.disconnected();
    return SessionStats.fromJson(jsonDecode(raw) as Map<String, dynamic>);
  }

  /// Pops the oldest queued UI event, or returns `null` when the queue is empty.
  ///
  /// Events are JSON objects tagged by `type`, for example `wake_progress`,
  /// `stats_updated`, `seamless` or `error`. In mock mode pops from
  /// `_mockEventQueue` instead of the native FIFO queue.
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
