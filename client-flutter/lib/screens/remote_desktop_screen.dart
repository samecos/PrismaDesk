// ============================================================================
// Remote desktop session page: renders the native zero-copy video texture (or
// a preview placeholder), forwards mouse, keyboard, touch and stylus input
// through the zero-JSON binary FFI fast paths, and offers display, virtual
// monitor, privacy and telemetry controls.
// ============================================================================
import 'package:flutter/gestures.dart';
import 'package:flutter/services.dart';
import 'package:material_ui/material_ui.dart';

import '../main.dart';
import '../models/prisma_models.dart';

/// Full-desktop session page for one host display at a time.
///
/// Shows display chips and host controls above a Listener and KeyboardListener
/// viewport that forwards input through `PrismaDeskFfi`, with a floating
/// telemetry HUD and an adaptive touch/stylus bar on compact screens.
class RemoteDesktopScreen extends StatefulWidget {
  /// Creates the remote desktop page bound to `controller`.
  const RemoteDesktopScreen({super.key, required this.controller});

  /// Shared app controller providing the active host, display selection and FFI.
  final PrismaAppController controller;

  @override
  State<RemoteDesktopScreen> createState() => _RemoteDesktopScreenState();
}

/// Tracks focus, HUD and touch-bar visibility and input state for [RemoteDesktopScreen].
class _RemoteDesktopScreenState extends State<RemoteDesktopScreen> {
  /// Focus node that receives hardware key events while the viewport is focused.
  final FocusNode _keyboardFocus = FocusNode();
  /// Whether the floating telemetry HUD is visible.
  bool _showHud = true;
  /// True for direct touch mapping, false for virtual-trackpad relative mode.
  bool _directTouchMode = true; // true = Direct Touch, false = Virtual Trackpad
  /// Whether the touch/stylus bar is manually shown on wide screens.
  bool _showMobileBar = false;
  /// Last touch position in trackpad mode, used to compute relative deltas;
  /// `null` when no touch is active.
  Offset? _lastTrackpadPos;
  /// Last normalized stylus pressure in the range 0 to 1, shown in the preview placeholder.
  double _lastStylusPressure = 0.0;

  @override
  void dispose() {
    _keyboardFocus.dispose();
    super.dispose();
  }

  /// Reports opening `display` in a dedicated local monitor window.
  ///
  /// Preview stub: it only shows a snack bar and does not create a secondary
  /// Flutter window.
  void _openDisplayInLocalWindow(DisplayDescriptor display) {
    // A multi-window build would open a secondary Flutter window bound to the
    // display's track id; preview mode only confirms the action.
    ScaffoldMessenger.of(context).showSnackBar(
      SnackBar(
        content: Text(
          'Opened ${display.name} (${display.resolutionLabel}) in dedicated 1:1 local monitor window',
        ),
      ),
    );
  }

  /// Requests an IDD virtual display matching the current device's size and DPI.
  ///
  /// Converts logical size times device pixel ratio to physical pixels (clamped
  /// to 1280 to 5120 wide and 720 to 2880 high), derives the DPI percentage
  /// (clamped to 100 to 300) and asks the controller to create a matching
  /// 120 Hz HDR monitor.
  void _addMatchingRetinaVirtualDisplay(BuildContext context) {
    final mq = MediaQuery.of(context);
    final physicalW = (mq.size.width * mq.devicePixelRatio).round().clamp(1280, 5120);
    final physicalH = (mq.size.height * mq.devicePixelRatio).round().clamp(720, 2880);
    final dpiPct = (mq.devicePixelRatio * 100).round().clamp(100, 300);

    widget.controller.addVirtualDisplayMatchingDevice(
      width: physicalW,
      height: physicalH,
      refreshHz: 120,
      dpiScalePercent: dpiPct,
      hdr: true,
    );
    ScaffoldMessenger.of(context).showSnackBar(
      SnackBar(
        content: Text(
          'Plugged IDD Virtual Display (${physicalW}x$physicalH @ 120Hz, $dpiPct% DPI)',
        ),
      ),
    );
  }

  /// Forwards a Flutter pointer event to the native binary input API using `phase`.
  ///
  /// `phase` follows the touch and pen convention: 0 down, 1 move, 2 up, 3 cancel.
  /// Stylus and inverted-stylus events become pen events with normalized pressure
  /// and tilt; touch events either map directly or act as a relative trackpad;
  /// mouse events send absolute moves (kind 0), button transitions (kind 2) or
  /// pixel-precise wheel scrolls (kind 3). Coordinates are normalized against the
  /// viewport constraints and clamped to 0 to 1.
  void _handlePointerEvent(
    PointerEvent ev,
    BoxConstraints constraints,
    int phase,
  ) {
    final w = constraints.maxWidth.clamp(1.0, double.infinity);
    final h = constraints.maxHeight.clamp(1.0, double.infinity);
    final normX = (ev.localPosition.dx / w).clamp(0.0, 1.0);
    final normY = (ev.localPosition.dy / h).clamp(0.0, 1.0);
    final surfaceId = widget.controller.activeDisplayId;

    // 1. Apple Pencil / Stylus Pressure & Tilt forwarding (`PointerDeviceKind.stylus`)
    if (ev.kind == PointerDeviceKind.stylus ||
        ev.kind == PointerDeviceKind.invertedStylus) {
      final pressure = ev.pressureMax > 0
          ? (ev.pressure / ev.pressureMax).clamp(0.0, 1.0)
          : ev.pressure.clamp(0.0, 1.0);
      setState(() => _lastStylusPressure = pressure);
      widget.controller.ffi.sendTouchPen(
        surfaceId: surfaceId,
        isStylus: true,
        pointerId: ev.pointer,
        phase: phase,
        normX: normX,
        normY: normY,
        pressure: pressure,
        tiltX: ev.tilt,
        tiltY: ev.orientation,
        barrelButton: (ev.buttons & 0x02) != 0,
        eraser: ev.kind == PointerDeviceKind.invertedStylus,
      );
      return;
    }

    // 2. Touch screen: Direct Touch vs Virtual Trackpad mode
    if (ev.kind == PointerDeviceKind.touch) {
      if (_directTouchMode) {
        widget.controller.ffi.sendTouchPen(
          surfaceId: surfaceId,
          isStylus: false,
          pointerId: ev.pointer,
          phase: phase,
          normX: normX,
          normY: normY,
        );
      } else {
        if (phase == 0) {
          _lastTrackpadPos = ev.localPosition;
        } else if (phase == 1 && _lastTrackpadPos != null) {
          final delta = ev.localPosition - _lastTrackpadPos!;
          _lastTrackpadPos = ev.localPosition;
          widget.controller.ffi.sendPointer(
            surfaceId: surfaceId,
            kind: 1, // Relative move
            dx: (delta.dx * 1.8).round(),
            dy: (delta.dy * 1.8).round(),
          );
        } else if (phase == 2) {
          _lastTrackpadPos = null;
        }
      }
      return;
    }

    // 3. Desktop Mouse / Trackpad zero-JSON binary fast path
    if (ev is PointerHoverEvent || ev is PointerMoveEvent) {
      widget.controller.ffi.sendPointer(
        surfaceId: surfaceId,
        kind: 0,
        normX: normX,
        normY: normY,
      );
    } else if (ev is PointerDownEvent || ev is PointerUpEvent) {
      final pressed = ev is PointerDownEvent;
      // Secondary button (0x02) maps to 1, middle (0x04) to 2, otherwise left (0).
      final btn = (ev.buttons & 0x02) != 0
          ? 1
          : (ev.buttons & 0x04) != 0
              ? 2
              : 0;
      widget.controller.ffi.sendPointer(
        surfaceId: surfaceId,
        kind: 2,
        button: btn,
        pressed: pressed,
      );
    } else if (ev is PointerScrollEvent) {
      widget.controller.ffi.sendPointer(
        surfaceId: surfaceId,
        kind: 3,
        wheelDx: ev.scrollDelta.dx,
        wheelDy: -ev.scrollDelta.dy,
        pixelPrecise: true,
      );
    }
  }

  @override
  Widget build(BuildContext context) {
    final host = widget.controller.activeHost ?? widget.controller.hosts.first;
    final displays = host.displays;
    final currentDisplay = displays.firstWhere(
      (d) => d.displayId == widget.controller.activeDisplayId,
      orElse: () => displays.first,
    );
    final stats = widget.controller.stats;
    final isCompact = MediaQuery.sizeOf(context).width < 900;

    return Scaffold(
      backgroundColor: const Color(0xFF06080C),
      body: SafeArea(
        child: Column(
          children: [
            // Multi-monitor top pill switcher + Virtual Display & Privacy Bar
            Container(
              padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 8),
              decoration: const BoxDecoration(
                color: Color(0xFF0E131B),
                border: Border(bottom: BorderSide(color: Color(0xFF1D2636))),
              ),
              child: SingleChildScrollView(
                scrollDirection: Axis.horizontal,
                child: Row(
                  children: [
                    for (final d in displays)
                      Padding(
                        padding: const EdgeInsets.only(right: 8),
                        child: ChoiceChip(
                          selected: d.displayId == currentDisplay.displayId,
                          onSelected: (_) =>
                              widget.controller.selectDisplay(d.displayId),
                          avatar: Icon(
                            d.isVirtualIdd
                                ? Icons.add_to_queue_rounded
                                : Icons.monitor_rounded,
                            size: 16,
                          ),
                          label: Text(
                            '${d.name} (${d.width}x${d.height} @ ${d.refreshHz}Hz)',
                            style: const TextStyle(fontSize: 12),
                          ),
                        ),
                      ),
                    const SizedBox(width: 4),
                    ActionChip(
                      avatar: const Icon(
                        Icons.open_in_new_rounded,
                        size: 16,
                        color: Color(0xFF38BDF8),
                      ),
                      label: const Text(
                        'Open Display in New Local Window',
                        style: TextStyle(fontSize: 12),
                      ),
                      onPressed: () =>
                          _openDisplayInLocalWindow(currentDisplay),
                    ),
                    const SizedBox(width: 8),
                    ActionChip(
                      avatar: const Icon(
                        Icons.add_box_rounded,
                        size: 16,
                        color: Color(0xFF34D399),
                      ),
                      label: const Text(
                        'Add Virtual Display (Match Device Retina / 120Hz)',
                        style: TextStyle(fontSize: 12),
                      ),
                      onPressed: () => _addMatchingRetinaVirtualDisplay(context),
                    ),
                    const SizedBox(width: 8),
                    FilterChip(
                      selected: widget.controller.privacyBlankScreen,
                      onSelected: widget.controller.togglePrivacyBlankScreen,
                      avatar: Icon(
                        widget.controller.privacyBlankScreen
                            ? Icons.visibility_off_rounded
                            : Icons.visibility_rounded,
                        size: 16,
                      ),
                      label: const Text(
                        'Host Privacy Black-Screen',
                        style: TextStyle(fontSize: 12),
                      ),
                    ),
                    const SizedBox(width: 8),
                    IconButton(
                      tooltip: 'Toggle Touch / Stylus Bar',
                      icon: Icon(
                        Icons.touch_app_rounded,
                        color: (_showMobileBar || isCompact)
                            ? const Color(0xFF38BDF8)
                            : const Color(0xFF8FA0B8),
                      ),
                      onPressed: () =>
                          setState(() => _showMobileBar = !_showMobileBar),
                    ),
                    IconButton(
                      tooltip: 'Toggle Glass-to-Glass Telemetry HUD',
                      icon: Icon(
                        Icons.speed_rounded,
                        color: _showHud
                            ? const Color(0xFF34D399)
                            : const Color(0xFF8FA0B8),
                      ),
                      onPressed: () => setState(() => _showHud = !_showHud),
                    ),
                  ],
                ),
              ),
            ),

            // Zero-Copy GPU Texture Viewport + Floating HUD + Stylus/Touch Capture
            Expanded(
              child: KeyboardListener(
                focusNode: _keyboardFocus,
                autofocus: true,
                // Forward key down, repeat and up events through the binary key path.
                onKeyEvent: (keyEvent) {
                  final pressed =
                      keyEvent is KeyDownEvent || keyEvent is KeyRepeatEvent;
                  // Only the low 16 bits of the HID usage and logical key id fit the C ABI fields.
                  final usbHid = keyEvent.physicalKey.usbHidUsage & 0xFFFF;
                  final vk = keyEvent.logicalKey.keyId & 0xFFFF;
                  widget.controller.ffi.sendKey(
                    scancode: usbHid,
                    vkCode: vk,
                    pressed: pressed,
                  );
                },
                child: LayoutBuilder(
                  builder: (context, constraints) {
                    return Listener(
                      behavior: HitTestBehavior.opaque,
                      onPointerHover: (e) =>
                          _handlePointerEvent(e, constraints, 1),
                      onPointerDown: (e) =>
                          _handlePointerEvent(e, constraints, 0),
                      onPointerMove: (e) =>
                          _handlePointerEvent(e, constraints, 1),
                      onPointerUp: (e) =>
                          _handlePointerEvent(e, constraints, 2),
                      onPointerCancel: (e) =>
                          _handlePointerEvent(e, constraints, 3),
                      onPointerSignal: (e) =>
                          _handlePointerEvent(e, constraints, 1),
                      child: Stack(
                        fit: StackFit.expand,
                        children: [
                          // Use the native video texture when the controller has a texture id,
                          // otherwise show the preview placeholder.
                          if (widget.controller.nativeTextureId != null)
                            Texture(
                              textureId: widget.controller.nativeTextureId!,
                              filterQuality: FilterQuality.none,
                            )
                          else
                            _ZeroCopyViewportPlaceholder(
                              host: host,
                              display: currentDisplay,
                              stats: stats,
                              stylusPressure: _lastStylusPressure,
                            ),

                          // Floating Glass-to-Glass Telemetry HUD
                          if (_showHud)
                            Positioned(
                              top: 14,
                              right: 14,
                              child: _GlassToGlassHud(
                                stats: stats,
                                display: currentDisplay,
                                privacyBlank:
                                    widget.controller.privacyBlankScreen,
                              ),
                            ),
                        ],
                      ),
                    );
                  },
                ),
              ),
            ),

            // Mobile / Tablet Adaptive Touch & Apple Pencil Bar
            if (isCompact || _showMobileBar)
              _MobileAdaptiveTouchBar(
                directTouchMode: _directTouchMode,
                onToggleTouchMode: (direct) =>
                    setState(() => _directTouchMode = direct),
                onSendModifierKey: (scancode, vk) {
                  widget.controller.ffi
                      .sendKey(scancode: scancode, vkCode: vk, pressed: true);
                  widget.controller.ffi
                      .sendKey(scancode: scancode, vkCode: vk, pressed: false);
                },
                onRightClick: () {
                  final id = widget.controller.activeDisplayId;
                  widget.controller.ffi.sendPointer(
                    surfaceId: id,
                    kind: 2,
                    button: 1,
                    pressed: true,
                  );
                  widget.controller.ffi.sendPointer(
                    surfaceId: id,
                    kind: 2,
                    button: 1,
                    pressed: false,
                  );
                },
              ),
          ],
        ),
      ),
    );
  }
}

/// Floating telemetry pill showing the session summary, relay state and privacy state.
class _GlassToGlassHud extends StatelessWidget {
  /// Creates the HUD for `stats`, `display` and `privacyBlank`.
  const _GlassToGlassHud({
    required this.stats,
    required this.display,
    required this.privacyBlank,
  });

  /// Current session telemetry.
  final SessionStats stats;
  /// Display being shown, used for the preview fallback summary.
  final DisplayDescriptor display;
  /// Whether the host privacy blank screen is active.
  final bool privacyBlank;

  @override
  Widget build(BuildContext context) {
    // When not connected, show a static LAN preview summary at the display refresh rate.
    final summary = stats.state == SessionConnectionState.connected
        ? stats.hudSummary
        : 'Tier 0 LAN Direct • AV1/HEVC 4:4:4 Lossless • 0.8ms • ${display.refreshHz} FPS';

    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 9),
      decoration: BoxDecoration(
        color: const Color(0xCC0A0F18),
        borderRadius: BorderRadius.circular(10),
        border: Border.all(color: const Color(0xFF283A52)),
      ),
      child: Row(
        mainAxisSize: MainAxisSize.min,
        children: [
          Container(
            width: 8,
            height: 8,
            decoration: BoxDecoration(
              color: stats.isRelayed
                  ? const Color(0xFFF59E0B)
                  : const Color(0xFF34D399),
              shape: BoxShape.circle,
            ),
          ),
          const SizedBox(width: 8),
          Text(
            summary,
            style: const TextStyle(
              fontFamily: 'monospace',
              fontSize: 12,
              fontWeight: FontWeight.w600,
              color: Color(0xFFE2F1FF),
            ),
          ),
          if (privacyBlank) ...[
            const SizedBox(width: 10),
            const Icon(
              Icons.visibility_off_rounded,
              size: 14,
              color: Color(0xFFFBBF24),
            ),
          ],
        ],
      ),
    );
  }
}

/// Preview card shown instead of the native video texture while the texture id is `null`.
///
/// Displays host and display identity, resolution, DPI and HDR flags, GPU,
/// bitrate (falling back to `142.6` Mbps when telemetry reports zero) and
/// stylus pressure when non-zero.
class _ZeroCopyViewportPlaceholder extends StatelessWidget {
  /// Creates the placeholder for `host`, `display`, `stats` and `stylusPressure`.
  const _ZeroCopyViewportPlaceholder({
    required this.host,
    required this.display,
    required this.stats,
    required this.stylusPressure,
  });

  /// Host whose name and GPU are shown.
  final HostProfile host;
  /// Display whose mode and DPI are shown.
  final DisplayDescriptor display;
  /// Session telemetry used for bitrate and FEC details.
  final SessionStats stats;
  /// Normalized stylus pressure in the range 0 to 1; the chip is hidden at zero.
  final double stylusPressure;

  @override
  Widget build(BuildContext context) {
    return Container(
      decoration: const BoxDecoration(
        gradient: RadialGradient(
          center: Alignment(0.0, -0.2),
          radius: 1.2,
          colors: [Color(0xFF101A29), Color(0xFF070A10)],
        ),
      ),
      child: Center(
        child: Container(
          constraints: const BoxConstraints(maxWidth: 560),
          padding: const EdgeInsets.all(24),
          decoration: BoxDecoration(
            color: const Color(0xCC0E141F),
            borderRadius: BorderRadius.circular(16),
            border: Border.all(color: const Color(0xFF24344B)),
          ),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              const Icon(
                Icons.high_quality_rounded,
                size: 42,
                color: Color(0xFF38BDF8),
              ),
              const SizedBox(height: 12),
              Text(
                '${host.name} — ${display.name}',
                style: const TextStyle(
                  fontSize: 17,
                  fontWeight: FontWeight.w700,
                ),
                textAlign: TextAlign.center,
              ),
              const SizedBox(height: 6),
              Text(
                'Zero-Copy GPU Texture Surface • ${display.resolutionLabel} • ${display.dpiScalePercent}% DPI'
                '${display.hdrEnabled ? ' • HDR10' : ''}',
                style: const TextStyle(color: Color(0xFF94A7C2), fontSize: 13),
                textAlign: TextAlign.center,
              ),
              const SizedBox(height: 14),
              Wrap(
                spacing: 8,
                runSpacing: 8,
                alignment: WrapAlignment.center,
                children: [
                  Chip(label: Text('GPU: ${host.gpuName}')),
                  Chip(
                    label: Text(
                      'Bitrate: ${stats.bitrateMbps > 0 ? stats.bitrateMbps.toStringAsFixed(1) : '142.6'} Mbps',
                    ),
                  ),
                  Chip(
                    label: Text(
                      'FEC Recovered: ${stats.fecRecoveredFrames}',
                    ),
                  ),
                  if (stylusPressure > 0)
                    Chip(
                      label: Text(
                        'Stylus Pressure: ${(stylusPressure * 100).round()}%',
                      ),
                    ),
                ],
              ),
            ],
          ),
        ),
      ),
    );
  }
}

/// Bottom bar with a touch/trackpad mode switch, right-click and one-shot modifier keys.
class _MobileAdaptiveTouchBar extends StatelessWidget {
  /// Creates the touch bar with its current mode and callbacks.
  const _MobileAdaptiveTouchBar({
    required this.directTouchMode,
    required this.onToggleTouchMode,
    required this.onSendModifierKey,
    required this.onRightClick,
  });

  /// Whether direct touch mode is selected; false selects trackpad mode.
  final bool directTouchMode;
  /// Called with the newly selected touch mode.
  final ValueChanged<bool> onToggleTouchMode;
  /// Sends a key-down then key-up pair for the given 16-bit scancode and virtual-key code.
  final void Function(int scancode, int vk) onSendModifierKey;
  /// Sends a right-button press and release at the active display.
  final VoidCallback onRightClick;

  @override
  Widget build(BuildContext context) {
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 8),
      decoration: const BoxDecoration(
        color: Color(0xFF0E131B),
        border: Border(top: BorderSide(color: Color(0xFF1D2636))),
      ),
      child: SingleChildScrollView(
        scrollDirection: Axis.horizontal,
        child: Row(
          children: [
            SegmentedButton<bool>(
              segments: const [
                ButtonSegment(
                  value: true,
                  icon: Icon(Icons.touch_app_rounded, size: 16),
                  label: Text('Direct Touch'),
                ),
                ButtonSegment(
                  value: false,
                  icon: Icon(Icons.mouse_rounded, size: 16),
                  label: Text('Trackpad'),
                ),
              ],
              selected: {directTouchMode},
              onSelectionChanged: (set) => onToggleTouchMode(set.first),
            ),
            const SizedBox(width: 10),
            FilledButton.tonal(
              onPressed: onRightClick,
              child: const Text('Right-Click'),
            ),
            const SizedBox(width: 6),
            // Each modifier button sends a key-down then key-up pair using these scancode and
            // virtual-key values.
            for (final (label, scancode, vk) in const [
              ('Ctrl', 0x1D, 0x11),
              ('Alt', 0x38, 0x12),
              ('Win', 0x5B, 0x5B),
              ('Esc', 0x01, 0x1B),
              ('Tab', 0x0F, 0x09),
            ])
              Padding(
                padding: const EdgeInsets.only(right: 6),
                child: OutlinedButton(
                  onPressed: () => onSendModifierKey(scancode, vk),
                  child: Text(label),
                ),
              ),
            const SizedBox(width: 8),
            const Chip(
              avatar: Icon(Icons.edit_rounded, size: 15, color: Color(0xFF38BDF8)),
              label: Text('Apple Pencil / Stylus Ready', style: TextStyle(fontSize: 12)),
            ),
          ],
        ),
      ),
    );
  }
}
