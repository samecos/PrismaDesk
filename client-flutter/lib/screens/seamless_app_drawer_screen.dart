import 'dart:io';

import 'package:material_ui/material_ui.dart';

import '../main.dart';
import '../models/prisma_models.dart';

class SeamlessAppDrawerScreen extends StatefulWidget {
  const SeamlessAppDrawerScreen({super.key, required this.controller});

  final PrismaAppController controller;

  @override
  State<SeamlessAppDrawerScreen> createState() =>
      _SeamlessAppDrawerScreenState();
}

class _SeamlessAppDrawerScreenState extends State<SeamlessAppDrawerScreen> {
  String _searchQuery = '';
  bool _useVirtualSandbox = true;
  bool _isolateProcessAudio = true;

  bool get _isDesktopHost =>
      Platform.isMacOS || Platform.isWindows || Platform.isLinux;

  @override
  Widget build(BuildContext context) {
    final filteredApps = widget.controller.remoteApps
        .where(
          (app) =>
              _searchQuery.isEmpty ||
              app.displayName.toLowerCase().contains(_searchQuery.toLowerCase()) ||
              app.category.toLowerCase().contains(_searchQuery.toLowerCase()),
        )
        .toList();

    final windows = widget.controller.seamlessWindows;

    return Scaffold(
      appBar: AppBar(
        backgroundColor: const Color(0xFF0E131B),
        title: const Text('Seamless RemoteApp Launcher & Window Host'),
        actions: [
          Padding(
            padding: const EdgeInsets.only(right: 12),
            child: Chip(
              avatar: Icon(
                _isDesktopHost
                    ? Icons.web_asset_rounded
                    : Icons.tablet_mac_rounded,
                size: 16,
                color: const Color(0xFF38BDF8),
              ),
              label: Text(
                _isDesktopHost
                    ? 'Native Borderless Multi-Window Host'
                    : 'Adaptive Tablet / Mobile Stage',
                style: const TextStyle(fontSize: 12),
              ),
            ),
          ),
        ],
      ),
      body: Padding(
        padding: const EdgeInsets.all(20),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            // Launcher Controls Row
            Wrap(
              spacing: 12,
              runSpacing: 10,
              crossAxisAlignment: WrapCrossAlignment.center,
              children: [
                SizedBox(
                  width: 300,
                  child: TextField(
                    onChanged: (v) => setState(() => _searchQuery = v),
                    decoration: const InputDecoration(
                      prefixIcon: Icon(Icons.search_rounded),
                      hintText: 'Search Windows RemoteApps...',
                      isDense: true,
                      border: OutlineInputBorder(),
                    ),
                  ),
                ),
                FilterChip(
                  selected: _useVirtualSandbox,
                  onSelected: (v) => setState(() => _useVirtualSandbox = v),
                  avatar: const Icon(Icons.layers_rounded, size: 16),
                  label: const Text('IDD Virtual Display Sandbox'),
                ),
                FilterChip(
                  selected: _isolateProcessAudio,
                  onSelected: (v) => setState(() => _isolateProcessAudio = v),
                  avatar: const Icon(Icons.graphic_eq_rounded, size: 16),
                  label: const Text('WASAPI Process-Isolated Audio'),
                ),
              ],
            ),
            const SizedBox(height: 16),

            // Remote Windows App Launcher Grid
            SizedBox(
              height: 152,
              child: ListView.separated(
                scrollDirection: Axis.horizontal,
                itemCount: filteredApps.length,
                separatorBuilder: (_, __) => const SizedBox(width: 12),
                itemBuilder: (context, idx) {
                  final app = filteredApps[idx];
                  return SizedBox(
                    width: 225,
                    child: Card(
                      child: InkWell(
                        borderRadius: BorderRadius.circular(14),
                        onTap: () => widget.controller.launchSeamlessApp(
                          app,
                          useVirtualDisplaySandbox: _useVirtualSandbox,
                          isolateProcessAudio: _isolateProcessAudio,
                        ),
                        child: Padding(
                          padding: const EdgeInsets.all(14),
                          child: Column(
                            crossAxisAlignment: CrossAxisAlignment.start,
                            children: [
                              Row(
                                children: [
                                  Container(
                                    width: 34,
                                    height: 34,
                                    decoration: BoxDecoration(
                                      color: const Color(0xFF1A2638),
                                      borderRadius: BorderRadius.circular(9),
                                    ),
                                    child: const Icon(
                                      Icons.window_rounded,
                                      color: Color(0xFF38BDF8),
                                      size: 20,
                                    ),
                                  ),
                                  const Spacer(),
                                  Chip(
                                    visualDensity: VisualDensity.compact,
                                    label: Text(
                                      app.category,
                                      style: const TextStyle(fontSize: 10),
                                    ),
                                  ),
                                ],
                              ),
                              const SizedBox(height: 10),
                              Text(
                                app.displayName,
                                style: const TextStyle(
                                  fontWeight: FontWeight.w700,
                                  fontSize: 14,
                                ),
                                overflow: TextOverflow.ellipsis,
                              ),
                              const Spacer(),
                              const Row(
                                children: [
                                  Icon(
                                    Icons.rocket_launch_rounded,
                                    size: 14,
                                    color: Color(0xFF34D399),
                                  ),
                                  SizedBox(width: 6),
                                  Text(
                                    'Launch Seamless',
                                    style: TextStyle(
                                      fontSize: 12,
                                      color: Color(0xFF34D399),
                                    ),
                                  ),
                                ],
                              ),
                            ],
                          ),
                        ),
                      ),
                    ),
                  );
                },
              ),
            ),
            const SizedBox(height: 18),

            // Seamless Borderless Window Host Stage (MainWindow + #32768 PopupMenu + Dialogs)
            Row(
              children: [
                const Text(
                  'Active Seamless Windows & Anchored Popups',
                  style: TextStyle(fontSize: 15, fontWeight: FontWeight.w700),
                ),
                const Spacer(),
                Text(
                  '${windows.length} tracked HWND(s)',
                  style: const TextStyle(fontSize: 12, color: Color(0xFF8FA0B8)),
                ),
              ],
            ),
            const SizedBox(height: 10),
            Expanded(
              child: Container(
                width: double.infinity,
                decoration: BoxDecoration(
                  color: const Color(0xFF0A0E15),
                  borderRadius: BorderRadius.circular(14),
                  border: Border.all(color: const Color(0xFF1F2B3D)),
                ),
                child: windows.isEmpty
                    ? const Center(
                        child: Text(
                          'Click any Windows application above to launch it in isolated Seamless RemoteApp mode.\n'
                          'Main windows, #32768 context menus, dropdowns, and dialogs render borderlessly with parent-relative anchoring.',
                          textAlign: TextAlign.center,
                          style: TextStyle(color: Color(0xFF7D90AA)),
                        ),
                      )
                    : Stack(
                        children: [
                          for (final win in windows)
                            _SeamlessAnchoredWindowSurface(
                              view: win,
                              allWindows: windows,
                              onSpawnPopup: () =>
                                  widget.controller.spawnAnchoredPopupDemo(win),
                              onClose: () => widget.controller
                                  .closeSeamlessWindow(win.meta.windowId),
                            ),
                        ],
                      ),
              ),
            ),
          ],
        ),
      ),
    );
  }
}

class _SeamlessAnchoredWindowSurface extends StatelessWidget {
  const _SeamlessAnchoredWindowSurface({
    required this.view,
    required this.allWindows,
    required this.onSpawnPopup,
    required this.onClose,
  });

  final AnchoredWindowView view;
  final List<AnchoredWindowView> allWindows;
  final VoidCallback onSpawnPopup;
  final VoidCallback onClose;

  @override
  Widget build(BuildContext context) {
    // Compute exact parent-anchored screen coordinates for transient #32768 popups & dialogs
    double left = view.meta.bounds.x.toDouble().clamp(12.0, 520.0).toDouble();
    double top = view.meta.bounds.y.toDouble().clamp(12.0, 260.0).toDouble();
    if (view.hasResolvedOwner) {
      final owner = allWindows
          .where((w) => w.meta.windowId == view.meta.ownerWindowId)
          .firstOrNull;
      if (owner != null) {
        left = owner.meta.bounds.x.toDouble().clamp(12.0, 520.0).toDouble() +
            view.parentAnchorOffsetX;
        top = owner.meta.bounds.y.toDouble().clamp(12.0, 260.0).toDouble() +
            view.parentAnchorOffsetY;
      }
    }

    final width = view.meta.bounds.width.toDouble().clamp(180.0, 560.0).toDouble();
    final height = view.meta.bounds.height.toDouble().clamp(140.0, 340.0).toDouble();

    return Positioned(
      left: left,
      top: top,
      width: width,
      height: height,
      child: Material(
        elevation: view.isTransientPopup ? 16 : 6,
        color: view.isTransientPopup
            ? const Color(0xF0182232)
            : const Color(0xFF121A26),
        shape: RoundedRectangleBorder(
          borderRadius: BorderRadius.circular(view.isTransientPopup ? 8 : 12),
          side: BorderSide(
            color: view.isTransientPopup
                ? const Color(0xFF38BDF8)
                : const Color(0xFF2B3A52),
          ),
        ),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Container(
              padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 6),
              decoration: const BoxDecoration(
                color: Color(0xFF182233),
                borderRadius: BorderRadius.vertical(top: Radius.circular(11)),
              ),
              child: Row(
                children: [
                  Icon(
                    view.isTransientPopup
                        ? Icons.menu_open_rounded
                        : Icons.web_asset_rounded,
                    size: 15,
                    color: const Color(0xFF38BDF8),
                  ),
                  const SizedBox(width: 6),
                  Expanded(
                    child: Text(
                      '${view.meta.title} • Track #${view.meta.videoTrackId}',
                      style: const TextStyle(
                        fontSize: 12,
                        fontWeight: FontWeight.w600,
                      ),
                      overflow: TextOverflow.ellipsis,
                    ),
                  ),
                  if (!view.isTransientPopup)
                    IconButton(
                      visualDensity: VisualDensity.compact,
                      tooltip: 'Simulate #32768 Anchored Popup Menu',
                      icon: const Icon(Icons.more_vert_rounded, size: 16),
                      onPressed: onSpawnPopup,
                    ),
                  IconButton(
                    visualDensity: VisualDensity.compact,
                    tooltip: 'Close Remote Window',
                    icon: const Icon(Icons.close_rounded, size: 16),
                    onPressed: onClose,
                  ),
                ],
              ),
            ),
            Expanded(
              child: Padding(
                padding: const EdgeInsets.all(12),
                child: view.isTransientPopup
                    ? Column(
                        crossAxisAlignment: CrossAxisAlignment.start,
                        children: [
                          Text(
                            'Anchored (${view.parentAnchorOffsetX}, ${view.parentAnchorOffsetY}) to HWND 0x${view.meta.ownerWindowId.toRadixString(16)}',
                            style: const TextStyle(
                              fontSize: 11,
                              color: Color(0xFF38BDF8),
                            ),
                          ),
                          const Divider(height: 16),
                          const Text('• Export 16-bit PNG (4:4:4)'),
                          const SizedBox(height: 6),
                          const Text('• Color Profile: Display P3'),
                          const SizedBox(height: 6),
                          const Text('• Copy to Local Clipboard'),
                        ],
                      )
                    : Center(
                        child: Text(
                          'Zero-Copy WGC D3D11 Window Surface\n'
                          'HWND 0x${view.meta.windowId.toRadixString(16)} • PID ${view.meta.processId} • ${view.meta.dpiScalePercent}% DPI',
                          textAlign: TextAlign.center,
                          style: const TextStyle(
                            fontSize: 12,
                            color: Color(0xFF93A8C4),
                          ),
                        ),
                      ),
              ),
            ),
          ],
        ),
      ),
    );
  }
}
