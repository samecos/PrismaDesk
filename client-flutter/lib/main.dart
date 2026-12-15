import 'dart:async';

import 'package:material_ui/material_ui.dart';

import 'ffi/prismadesk_ffi.dart';
import 'models/prisma_models.dart';
import 'screens/dashboard_screen.dart';
import 'screens/network_relay_settings_screen.dart';
import 'screens/remote_desktop_screen.dart';
import 'screens/seamless_app_drawer_screen.dart';

void main() {
  WidgetsFlutterBinding.ensureInitialized();
  runApp(const PrismaDeskApp());
}

/// Shared cross-platform controller bridging `PrismaDeskFfi` and all Flutter screens.
class PrismaAppController extends ChangeNotifier {
  PrismaAppController() : ffi = PrismaDeskFfi.open() {
    ffi.configureCluster(clusterConfig);
    _pollTimer = Timer.periodic(
      const Duration(milliseconds: 120),
      (_) => _drainEventsAndRefresh(),
    );
  }

  final PrismaDeskFfi ffi;
  Timer? _pollTimer;

  int navIndex = 0;
  SessionStats stats = SessionStats.disconnected();
  HostProfile? activeHost;
  int activeDisplayId = 1;
  bool privacyBlankScreen = false;
  int? nativeTextureId;
  NatDiagnosticReport? natDiagnostics;

  final List<WakeProgressEvent> wakeEvents = <WakeProgressEvent>[];
  final List<AnchoredWindowView> seamlessWindows = <AnchoredWindowView>[];

  ServerClusterConfig clusterConfig = ServerClusterConfig(
    signalingEndpoint: 'prisma.home.lan:21116',
    stunPrimary: 'prisma.home.lan:21117',
    stunSecondary: 'prisma.home.lan:21118',
    relayNodes: [
      RelayNodeConfig(
        regionName: 'Home Fiber Relay (Primary)',
        udpEndpoint: 'prisma.home.lan:21119',
        tls443Endpoint: 'prisma.home.lan:443',
        measuredRttMs: 4.2,
      ),
      RelayNodeConfig(
        regionName: 'Tokyo Edge Relay',
        udpEndpoint: 'tyo-relay.prismadesk.net:21119',
        tls443Endpoint: 'tyo-relay.prismadesk.net:443',
        measuredRttMs: 28.5,
      ),
      RelayNodeConfig(
        regionName: 'Frankfurt EU Relay',
        udpEndpoint: 'fra-relay.prismadesk.net:21119',
        tls443Endpoint: 'fra-relay.prismadesk.net:443',
        measuredRttMs: 112.0,
      ),
    ],
    clusterAccessKey: 'prisma-private-cluster-key',
  );

  final List<HostProfile> hosts = [
    HostProfile(
      deviceId: 'win-rtx5070ti-studio',
      name: 'Studio Workstation (Win11 Pro)',
      gpuName: 'NVIDIA GeForce RTX 5070 Ti',
      codecBadge: 'RTX 5070 Ti • HEVC/AV1 4:4:4 Lossless',
      online: true,
      lanEndpoint: '192.168.1.105:21116',
      macAddress: 'AA:BB:CC:11:22:33',
      wakeMethods: [
        WakeMethodConfig.lanWakeBuddy(
          buddyDeviceId: 'openwrt-wake-buddy',
          targetMac: const [0xAA, 0xBB, 0xCC, 0x11, 0x22, 0x33],
          broadcastIp: '192.168.1.255',
        ),
        WakeMethodConfig.wanDirectWol(
          ddnsHost: 'home.prismadesk.ddns.net',
          port: 9,
          targetMac: const [0xAA, 0xBB, 0xCC, 0x11, 0x22, 0x33],
        ),
        WakeMethodConfig.smartPlugWebhook(
          provider: 'HomeAssistantRest',
          endpointUrl: 'http://192.168.1.10:8123/api/services/switch/turn_on',
          bearerToken: 'ha-local-token',
          entityOrTopic: 'switch.workstation_ac',
        ),
      ],
      displays: [
        const DisplayDescriptor(
          displayId: 1,
          name: 'Display 1 • ProArt 4K OLED',
          gpuAdapterName: 'NVIDIA GeForce RTX 5070 Ti',
          isPrimary: true,
          isVirtualIdd: false,
          isSeamlessSandbox: false,
          desktopX: 0,
          desktopY: 0,
          width: 3840,
          height: 2160,
          refreshHz: 120,
          dpiScalePercent: 150,
          hdrEnabled: true,
        ),
        const DisplayDescriptor(
          displayId: 2,
          name: 'Display 2 • Studio Vertical',
          gpuAdapterName: 'NVIDIA GeForce RTX 5070 Ti',
          isPrimary: false,
          isVirtualIdd: false,
          isSeamlessSandbox: false,
          desktopX: 3840,
          desktopY: 0,
          width: 2560,
          height: 1440,
          refreshHz: 144,
          dpiScalePercent: 125,
          hdrEnabled: false,
        ),
      ],
      lastSeenLabel: 'Online • Session 0 Ready',
    ),
    HostProfile(
      deviceId: 'win-render-node-02',
      name: 'Render Blade (Cold Standby)',
      gpuName: 'NVIDIA GeForce RTX 4090',
      codecBadge: 'RTX 4090 • HEVC 4:4:4 / Dual-NV12',
      online: false,
      lanEndpoint: '192.168.1.118:21116',
      macAddress: 'DE:AD:BE:EF:40:90',
      wakeMethods: [
        WakeMethodConfig.lanWakeBuddy(
          buddyDeviceId: 'openwrt-wake-buddy',
          targetMac: const [0xDE, 0xAD, 0xBE, 0xEF, 0x40, 0x90],
        ),
        WakeMethodConfig.smartPlugWebhook(
          provider: 'HomeAssistantRest',
          endpointUrl: 'http://192.168.1.10:8123/api/services/switch/turn_on',
          entityOrTopic: 'switch.render_blade_ac',
          powerCycleIfNeeded: true,
        ),
      ],
      displays: const [
        DisplayDescriptor(
          displayId: 1,
          name: 'Virtual IDD Headless 4K',
          gpuAdapterName: 'NVIDIA GeForce RTX 4090',
          isPrimary: true,
          isVirtualIdd: true,
          isSeamlessSandbox: false,
          desktopX: 0,
          desktopY: 0,
          width: 3840,
          height: 2160,
          refreshHz: 120,
          dpiScalePercent: 150,
          hdrEnabled: true,
        ),
      ],
      lastSeenLabel: 'Powered Off • 3-in-1 Wake Ready',
    ),
  ];

  final List<RemoteAppEntry> remoteApps = const [
    RemoteAppEntry(
      appId: 'adobe-photoshop',
      displayName: 'Adobe Photoshop 2026',
      executablePath: r'C:\Program Files\Adobe\Adobe Photoshop 2026\Photoshop.exe',
      category: 'Creative 4:4:4',
    ),
    RemoteAppEntry(
      appId: 'blender-4',
      displayName: 'Blender 4.4 RTX',
      executablePath: r'C:\Program Files\Blender Foundation\Blender\blender.exe',
      category: '3D / CAD',
    ),
    RemoteAppEntry(
      appId: 'visual-studio',
      displayName: 'Visual Studio 2026',
      executablePath: r'C:\Program Files\Microsoft Visual Studio\devenv.exe',
      category: 'Engineering',
    ),
    RemoteAppEntry(
      appId: 'autocad',
      displayName: 'AutoCAD Mechanical',
      executablePath: r'C:\Program Files\Autodesk\AutoCAD\acad.exe',
      category: '3D / CAD',
    ),
    RemoteAppEntry(
      appId: 'davinci-resolve',
      displayName: 'DaVinci Resolve Studio',
      executablePath: r'C:\Program Files\Blackmagic Design\DaVinci Resolve\Resolve.exe',
      category: 'Creative 4:4:4',
    ),
    RemoteAppEntry(
      appId: 'ms-excel',
      displayName: 'Microsoft Excel',
      executablePath: r'C:\Program Files\Microsoft Office\root\Office16\EXCEL.EXE',
      category: 'Productivity',
    ),
  ];

  void setNavIndex(int idx) {
    navIndex = idx;
    notifyListeners();
  }

  void updateClusterConfig(ServerClusterConfig next) {
    clusterConfig = next;
    ffi.configureCluster(next);
    notifyListeners();
  }

  void runNatDiagnostics() {
    natDiagnostics = ffi.probeNatDiagnostics();
    notifyListeners();
  }

  void connectFullDesktop(HostProfile host) {
    activeHost = host;
    activeDisplayId = host.displays.isNotEmpty ? host.displays.first.displayId : 1;
    ffi.connectDirectLan(
      hostAddr: host.lanEndpoint,
      hostDeviceId: host.deviceId,
      password: 'studio-session-password',
      viewMode: {
        'FullDesktop': {
          'active_display_ids': [activeDisplayId],
        },
      },
    );
    stats = ffi.getStats();
    navIndex = 2; // Jump to Remote Desktop screen
    notifyListeners();
  }

  void connectSeamlessLauncher(HostProfile host) {
    activeHost = host;
    ffi.connectDirectLan(
      hostAddr: host.lanEndpoint,
      hostDeviceId: host.deviceId,
      password: 'studio-session-password',
      viewMode: {
        'SeamlessApp': {
          'app_id': 'catalog',
          'use_virtual_display_sandbox': true,
          'isolate_process_audio': true,
        },
      },
    );
    stats = ffi.getStats();
    navIndex = 3; // Jump to Seamless App Drawer screen
    notifyListeners();
  }

  void disconnectSession() {
    ffi.disconnect();
    stats = ffi.getStats();
    seamlessWindows.clear();
    notifyListeners();
  }

  void triggerRemoteWake(HostProfile host) {
    wakeEvents.clear();
    notifyListeners();
    ffi.triggerWakePlan(
      targetDeviceId: host.deviceId,
      methods: host.wakeMethods,
    );
  }

  void sendHostPowerAction(HostPowerAction action, {bool force = false}) {
    ffi.sendPowerAction(action, force: force);
  }

  void selectDisplay(int displayId) {
    activeDisplayId = displayId;
    notifyListeners();
  }

  void addVirtualDisplayMatchingDevice({
    required int width,
    required int height,
    required int refreshHz,
    required int dpiScalePercent,
    bool hdr = true,
  }) {
    ffi.sendVirtualDisplayCommand({
      'CreateMonitor': {
        'width': width,
        'height': height,
        'refresh_hz': refreshHz,
        'dpi_scale_percent': dpiScalePercent,
        'hdr': hdr,
        'for_seamless_sandbox': false,
      },
    });
    final host = activeHost ?? hosts.first;
    final nextId = (host.displays.isEmpty
            ? 0
            : host.displays
                .map((d) => d.displayId)
                .reduce((a, b) => a > b ? a : b)) +
        1;
    host.displays.add(
      DisplayDescriptor(
        displayId: nextId,
        name: 'Virtual IDD $nextId • Retina ${refreshHz}Hz',
        gpuAdapterName: host.gpuName,
        isPrimary: false,
        isVirtualIdd: true,
        isSeamlessSandbox: false,
        desktopX: 6400,
        desktopY: 0,
        width: width,
        height: height,
        refreshHz: refreshHz,
        dpiScalePercent: dpiScalePercent,
        hdrEnabled: hdr,
      ),
    );
    activeDisplayId = nextId;
    notifyListeners();
  }

  void togglePrivacyBlankScreen(bool enabled) {
    privacyBlankScreen = enabled;
    ffi.sendVirtualDisplayCommand({
      'SetPrivacyBlankPhysicalMonitors': {'enabled': enabled},
    });
    notifyListeners();
  }

  void launchSeamlessApp(
    RemoteAppEntry app, {
    required bool useVirtualDisplaySandbox,
    required bool isolateProcessAudio,
  }) {
    ffi.sendSeamlessCommand({
      'LaunchApp': {
        'app_id': app.appId,
        'override_path': null,
        'args': app.defaultArgs,
        'initial_viewport': {
          'x': 120,
          'y': 80,
          'width': 1440,
          'height': 900,
        },
        'use_virtual_display_sandbox': useVirtualDisplaySandbox,
        'isolate_process_audio': isolateProcessAudio,
      },
    });

    if (ffi.isMockMode) {
      final winId = 0x1000 + seamlessWindows.length * 2 + 1;
      seamlessWindows.add(
        AnchoredWindowView(
          meta: SeamlessWindowMetadata(
            windowId: winId,
            ownerWindowId: 0,
            processId: 8400 + seamlessWindows.length,
            videoTrackId: 10 + seamlessWindows.length,
            kind: SeamlessWindowKind.mainWindow,
            title: app.displayName,
            bounds: const WindowBounds(x: 80, y: 60, width: 720, height: 460),
            dpiScalePercent: 200,
            isResizable: true,
            isFocused: true,
            zOrder: seamlessWindows.length + 1,
          ),
          isTransientPopup: false,
          parentAnchorOffsetX: 0,
          parentAnchorOffsetY: 0,
          hasResolvedOwner: false,
        ),
      );
      notifyListeners();
    }
  }

  /// Demonstrates a Win32 `#32768` context popup menu anchored to a parent seamless window.
  void spawnAnchoredPopupDemo(AnchoredWindowView parent) {
    final popupId = parent.meta.windowId + 0x5000;
    seamlessWindows.removeWhere((w) => w.meta.windowId == popupId);
    seamlessWindows.add(
      AnchoredWindowView(
        meta: SeamlessWindowMetadata(
          windowId: popupId,
          ownerWindowId: parent.meta.windowId,
          processId: parent.meta.processId,
          videoTrackId: parent.meta.videoTrackId + 100,
          kind: SeamlessWindowKind.popupMenu,
          title: '#32768 Context Menu',
          bounds: WindowBounds(
            x: parent.meta.bounds.x + 180,
            y: parent.meta.bounds.y + 92,
            width: 220,
            height: 210,
          ),
          dpiScalePercent: parent.meta.dpiScalePercent,
          isResizable: false,
          isFocused: false,
          zOrder: 99,
        ),
        isTransientPopup: true,
        parentAnchorOffsetX: 180,
        parentAnchorOffsetY: 92,
        hasResolvedOwner: true,
      ),
    );
    notifyListeners();
  }

  void closeSeamlessWindow(int windowId) {
    ffi.sendSeamlessCommand({
      'CloseWindow': {'window_id': windowId},
    });
    seamlessWindows.removeWhere(
      (w) => w.meta.windowId == windowId || w.meta.ownerWindowId == windowId,
    );
    notifyListeners();
  }

  void _drainEventsAndRefresh() {
    var changed = false;
    while (true) {
      final ev = ffi.pollUiEvent();
      if (ev == null) break;
      changed = true;
      final type = ev['type'] as String?;
      if (type == 'wake_progress' && ev['progress'] is Map<String, dynamic>) {
        final progress = WakeProgressEvent.fromJson(
          ev['progress'] as Map<String, dynamic>,
        );
        wakeEvents.add(progress);
        if (progress.stage == WakeStage.hostServiceOnline) {
          for (final h in hosts) {
            if (h.deviceId == progress.targetDeviceId) {
              h.online = true;
              h.lastSeenLabel = 'Online • Session 0 Ready (Woken)';
            }
          }
        }
      } else if (type == 'stats_updated' && ev['stats'] is Map<String, dynamic>) {
        stats = SessionStats.fromJson(ev['stats'] as Map<String, dynamic>);
      } else if (type == 'seamless' &&
          ev['notification'] is Map<String, dynamic>) {
        final windows = ffi.getSeamlessWindows();
        if (windows.isNotEmpty) {
          seamlessWindows
            ..clear()
            ..addAll(windows);
        }
      }
    }
    if (changed) {
      notifyListeners();
    }
  }

  @override
  void dispose() {
    _pollTimer?.cancel();
    ffi.dispose();
    super.dispose();
  }
}

class PrismaDeskApp extends StatefulWidget {
  const PrismaDeskApp({super.key});

  @override
  State<PrismaDeskApp> createState() => _PrismaDeskAppState();
}

class _PrismaDeskAppState extends State<PrismaDeskApp> {
  late final PrismaAppController _controller;

  @override
  void initState() {
    super.initState();
    _controller = PrismaAppController();
  }

  @override
  void dispose() {
    _controller.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    const obsidianBg = Color(0xFF0A0D12);
    const surfaceCard = Color(0xFF121721);
    const prismCyan = Color(0xFF38BDF8);
    const emeraldTelemetry = Color(0xFF34D399);

    final theme = ThemeData(
      useMaterial3: true,
      brightness: Brightness.dark,
      scaffoldBackgroundColor: obsidianBg,
      colorScheme: const ColorScheme.dark(
        primary: prismCyan,
        secondary: emeraldTelemetry,
        surface: surfaceCard,
        onSurface: Color(0xFFE6EDF6),
      ),
      cardTheme: CardThemeData(
        color: surfaceCard,
        elevation: 0,
        shape: RoundedRectangleBorder(
          borderRadius: BorderRadius.circular(14),
          side: const BorderSide(color: Color(0xFF222B3B)),
        ),
      ),
      chipTheme: const ChipThemeData(
        backgroundColor: Color(0xFF192231),
        side: BorderSide(color: Color(0xFF283449)),
      ),
    );

    return MaterialApp(
      title: 'PrismaDesk',
      debugShowCheckedModeBanner: false,
      theme: theme,
      home: AnimatedBuilder(
        animation: _controller,
        builder: (context, _) => _PrismaShell(controller: _controller),
      ),
    );
  }
}

class _PrismaShell extends StatelessWidget {
  const _PrismaShell({required this.controller});

  final PrismaAppController controller;

  @override
  Widget build(BuildContext context) {
    final isWide = MediaQuery.sizeOf(context).width >= 900;
    final pages = [
      DashboardScreen(controller: controller),
      NetworkRelaySettingsScreen(controller: controller),
      RemoteDesktopScreen(controller: controller),
      SeamlessAppDrawerScreen(controller: controller),
    ];

    const destinations = [
      (Icons.desktop_windows_rounded, 'Workstations'),
      (Icons.hub_rounded, 'Network & Relay'),
      (Icons.monitor_rounded, 'Remote Desktop'),
      (Icons.apps_rounded, 'Seamless Apps'),
    ];

    if (isWide) {
      return Scaffold(
        body: Row(
          children: [
            NavigationRail(
              backgroundColor: const Color(0xFF0E131B),
              selectedIndex: controller.navIndex,
              onDestinationSelected: controller.setNavIndex,
              extended: MediaQuery.sizeOf(context).width >= 1220,
              leading: Padding(
                padding: const EdgeInsets.symmetric(vertical: 18, horizontal: 12),
                child: Row(
                  mainAxisSize: MainAxisSize.min,
                  children: [
                    Container(
                      width: 34,
                      height: 34,
                      decoration: BoxDecoration(
                        gradient: const LinearGradient(
                          colors: [Color(0xFF38BDF8), Color(0xFF34D399)],
                        ),
                        borderRadius: BorderRadius.circular(10),
                      ),
                      child: const Icon(
                        Icons.auto_awesome_mosaic_rounded,
                        color: Color(0xFF071018),
                        size: 20,
                      ),
                    ),
                    if (MediaQuery.sizeOf(context).width >= 1220) ...[
                      const SizedBox(width: 10),
                      const Column(
                        crossAxisAlignment: CrossAxisAlignment.start,
                        children: [
                          Text(
                            'PrismaDesk',
                            style: TextStyle(
                              fontWeight: FontWeight.w700,
                              fontSize: 16,
                              letterSpacing: 0.3,
                            ),
                          ),
                          Text(
                            '4:4:4 Zero-Copy Studio',
                            style: TextStyle(
                              fontSize: 11,
                              color: Color(0xFF8FA0B8),
                            ),
                          ),
                        ],
                      ),
                    ],
                  ],
                ),
              ),
              destinations: destinations
                  .map(
                    (d) => NavigationRailDestination(
                      icon: Icon(d.$1),
                      label: Text(d.$2),
                    ),
                  )
                  .toList(),
            ),
            const VerticalDivider(width: 1, color: Color(0xFF1D2534)),
            Expanded(child: pages[controller.navIndex]),
          ],
        ),
      );
    }

    return Scaffold(
      body: pages[controller.navIndex],
      bottomNavigationBar: NavigationBar(
        backgroundColor: const Color(0xFF0E131B),
        selectedIndex: controller.navIndex,
        onDestinationSelected: controller.setNavIndex,
        destinations: destinations
            .map(
              (d) => NavigationDestination(
                icon: Icon(d.$1),
                label: d.$2,
              ),
            )
            .toList(),
      ),
    );
  }
}
