// ============================================================================
// Workstations dashboard: lists preview hosts, shows the active cluster
// banner and drives connections (full desktop or seamless launcher),
// 3-in-1 remote wake progress and one-click host power actions.
// ============================================================================
import 'package:material_ui/material_ui.dart';

import '../main.dart';
import '../models/prisma_models.dart';

/// Dashboard page listing known host workstations.
///
/// Shows an "Engine Preview Mode" chip when `controller` uses the mock FFI
/// and a "Native Rust FFI Active" chip otherwise. Each host card connects
/// directly on the LAN or opens the 3-in-1 wake progress dialog.
class DashboardScreen extends StatelessWidget {
  /// Creates the dashboard bound to `controller`.
  const DashboardScreen({super.key, required this.controller});

  /// Shared app controller providing hosts, cluster info and connection actions.
  final PrismaAppController controller;

  @override
  Widget build(BuildContext context) {
    final width = MediaQuery.sizeOf(context).width;
    final crossAxisCount = width >= 1250 ? 2 : 1;

    return Scaffold(
      appBar: AppBar(
        backgroundColor: const Color(0xFF0E131B),
        title: const Text('PrismaDesk Workstations'),
        actions: [
          Padding(
            padding: const EdgeInsets.only(right: 14),
            child: Chip(
              avatar: Icon(
                controller.ffi.isMockMode
                    ? Icons.science_rounded
                    : Icons.bolt_rounded,
                size: 16,
                color: controller.ffi.isMockMode
                    ? const Color(0xFFFBBF24)
                    : const Color(0xFF34D399),
              ),
              label: Text(
                controller.ffi.isMockMode
                    ? 'Engine Preview Mode'
                    : 'Native Rust FFI Active',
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
            _ClusterStatusBanner(controller: controller),
            const SizedBox(height: 18),
            Expanded(
              child: GridView.builder(
                itemCount: controller.hosts.length,
                gridDelegate: SliverGridDelegateWithFixedCrossAxisCount(
                  crossAxisCount: crossAxisCount,
                  crossAxisSpacing: 16,
                  mainAxisSpacing: 16,
                  mainAxisExtent: 268,
                ),
                itemBuilder: (context, idx) {
                  final host = controller.hosts[idx];
                  return _HostCard(
                    host: host,
                    controller: controller,
                    onOpenWakeDialog: () => _showWakeDialog(context, host),
                  );
                },
              ),
            ),
          ],
        ),
      ),
    );
  }

  /// Triggers a wake plan for `host` and shows a dialog tracking its progress stages.
  ///
  /// The dialog listens to [PrismaAppController] and marks each step reached
  /// when a matching [WakeStage] event arrives. Once `hostServiceOnline` is
  /// reached it offers a Connect Now action that opens the full desktop session.
  Future<void> _showWakeDialog(BuildContext context, HostProfile host) async {
    controller.triggerRemoteWake(host);
    await showDialog<void>(
      context: context,
      // Rebuild the dialog as wake events arrive so step status stays current.
      builder: (ctx) => AnimatedBuilder(
        animation: controller,
        builder: (context, _) {
          final steps = const [
            (WakeStage.magicPacketSent, 'Magic Packet', 'LAN Wake-Buddy + WAN DDNS WoL'),
            (WakeStage.webhookTriggered, 'Smart Plug', 'HomeAssistant / AC Restore Webhook'),
            (WakeStage.lanPingResponding, 'LAN Ping', 'NIC ARP / ICMP Reachability'),
            (WakeStage.hostServiceOnline, 'Session 0 Ready', 'Windows Host Service Online'),
          ];
          final reachedStages = controller.wakeEvents.map((e) => e.stage).toSet();

          return AlertDialog(
            backgroundColor: const Color(0xFF121721),
            title: Row(
              children: [
                const Icon(Icons.power_settings_new_rounded, color: Color(0xFF38BDF8)),
                const SizedBox(width: 10),
                Expanded(
                  child: Text('3-in-1 Remote Power-On • ${host.name}'),
                ),
              ],
            ),
            content: SizedBox(
              width: 520,
              child: Column(
                mainAxisSize: MainAxisSize.min,
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Text(
                    'MAC ${host.macAddress} • ${host.wakeMethods.length} wake strategies dispatched in parallel',
                    style: const TextStyle(color: Color(0xFF8FA0B8), fontSize: 12),
                  ),
                  const SizedBox(height: 16),
                  for (final (stage, title, subtitle) in steps)
                    Padding(
                      padding: const EdgeInsets.only(bottom: 10),
                      child: Row(
                        children: [
                          Icon(
                            reachedStages.contains(stage)
                                ? Icons.check_circle_rounded
                                : Icons.radio_button_unchecked_rounded,
                            color: reachedStages.contains(stage)
                                ? const Color(0xFF34D399)
                                : const Color(0xFF4B5B73),
                            size: 20,
                          ),
                          const SizedBox(width: 10),
                          Expanded(
                            child: Column(
                              crossAxisAlignment: CrossAxisAlignment.start,
                              children: [
                                Text(
                                  title,
                                  style: const TextStyle(fontWeight: FontWeight.w600),
                                ),
                                Text(
                                  controller.wakeEvents
                                          .where((e) => e.stage == stage)
                                          .map((e) => e.detail)
                                          .lastOrNull ??
                                      subtitle,
                                  style: const TextStyle(
                                    fontSize: 12,
                                    color: Color(0xFF8FA0B8),
                                  ),
                                ),
                              ],
                            ),
                          ),
                        ],
                      ),
                    ),
                ],
              ),
            ),
            actions: [
              TextButton(
                onPressed: () => Navigator.of(ctx).pop(),
                child: const Text('Close'),
              ),
              if (reachedStages.contains(WakeStage.hostServiceOnline))
                FilledButton.icon(
                  onPressed: () {
                    Navigator.of(ctx).pop();
                    controller.connectFullDesktop(host);
                  },
                  icon: const Icon(Icons.play_arrow_rounded),
                  label: const Text('Connect Now'),
                ),
            ],
          );
        },
      ),
    );
  }
}

/// Compact banner summarizing the configured signaling endpoint and relay count.
class _ClusterStatusBanner extends StatelessWidget {
  /// Creates the banner bound to `controller`.
  const _ClusterStatusBanner({required this.controller});

  /// Shared app controller providing the cluster configuration and navigation.
  final PrismaAppController controller;

  @override
  Widget build(BuildContext context) {
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 16, vertical: 12),
      decoration: BoxDecoration(
        color: const Color(0xFF121925),
        borderRadius: BorderRadius.circular(12),
        border: Border.all(color: const Color(0xFF233044)),
      ),
      child: Wrap(
        spacing: 16,
        runSpacing: 8,
        crossAxisAlignment: WrapCrossAlignment.center,
        children: [
          const Row(
            mainAxisSize: MainAxisSize.min,
            children: [
              Icon(Icons.shield_rounded, color: Color(0xFF34D399), size: 18),
              SizedBox(width: 8),
              Text(
                'Zero-Tailscale Self-Hosted P2P',
                style: TextStyle(fontWeight: FontWeight.w600),
              ),
            ],
          ),
          Text(
            'Signaling: ${controller.clusterConfig.signalingEndpoint}',
            style: const TextStyle(color: Color(0xFF9FB0C8), fontSize: 12),
          ),
          Text(
            'Relays: ${controller.clusterConfig.relayNodes.length} active regions',
            style: const TextStyle(color: Color(0xFF9FB0C8), fontSize: 12),
          ),
          TextButton.icon(
            onPressed: () => controller.setNavIndex(1),
            icon: const Icon(Icons.tune_rounded, size: 16),
            label: const Text('Configure Cluster'),
          ),
        ],
      ),
    );
  }
}

/// Card for one host showing status, codec badge, display count and action buttons.
class _HostCard extends StatelessWidget {
  /// Creates a host card for `host`.
  const _HostCard({
    required this.host,
    required this.controller,
    required this.onOpenWakeDialog,
  });

  /// Host workstation rendered by this card.
  final HostProfile host;
  /// Shared app controller used for power actions and connections.
  final PrismaAppController controller;
  /// Opens the wake progress dialog for this host.
  final VoidCallback onOpenWakeDialog;

  @override
  Widget build(BuildContext context) {
    final onlineColor =
        host.online ? const Color(0xFF34D399) : const Color(0xFFF59E0B);

    return Card(
      child: Padding(
        padding: const EdgeInsets.all(18),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              children: [
                Container(
                  width: 10,
                  height: 10,
                  decoration: BoxDecoration(
                    color: onlineColor,
                    shape: BoxShape.circle,
                  ),
                ),
                const SizedBox(width: 8),
                Expanded(
                  child: Text(
                    host.name,
                    style: const TextStyle(
                      fontSize: 16,
                      fontWeight: FontWeight.w700,
                    ),
                    overflow: TextOverflow.ellipsis,
                  ),
                ),
                // Power actions are sent immediately, without a confirmation step.
                PopupMenuButton<HostPowerAction>(
                  tooltip: '1-Click Host Power Control',
                  icon: const Icon(Icons.power_settings_new_rounded),
                  onSelected: (action) {
                    controller.sendHostPowerAction(action);
                    ScaffoldMessenger.of(context).showSnackBar(
                      SnackBar(
                        content: Text('Sent "${action.label}" to ${host.name}'),
                      ),
                    );
                  },
                  itemBuilder: (_) => HostPowerAction.values
                      .map(
                        (a) => PopupMenuItem(
                          value: a,
                          child: Text(a.label),
                        ),
                      )
                      .toList(),
                ),
              ],
            ),
            const SizedBox(height: 6),
            Text(
              '${host.lastSeenLabel} • LAN ${host.lanEndpoint}',
              style: const TextStyle(fontSize: 12, color: Color(0xFF8FA0B8)),
            ),
            const SizedBox(height: 12),
            Container(
              padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 6),
              decoration: BoxDecoration(
                color: const Color(0xFF192434),
                borderRadius: BorderRadius.circular(8),
                border: Border.all(color: const Color(0xFF2B3D57)),
              ),
              child: Row(
                mainAxisSize: MainAxisSize.min,
                children: [
                  const Icon(
                    Icons.memory_rounded,
                    size: 16,
                    color: Color(0xFF38BDF8),
                  ),
                  const SizedBox(width: 6),
                  Flexible(
                    child: Text(
                      host.codecBadge,
                      style: const TextStyle(
                        fontSize: 12,
                        fontWeight: FontWeight.w600,
                        color: Color(0xFFBAE6FD),
                      ),
                      overflow: TextOverflow.ellipsis,
                    ),
                  ),
                ],
              ),
            ),
            const SizedBox(height: 10),
            Text(
              '${host.displays.length} Display(s) • MAC ${host.macAddress}',
              style: const TextStyle(fontSize: 12, color: Color(0xFF8FA0B8)),
            ),
            const Spacer(),
            Wrap(
              spacing: 10,
              runSpacing: 8,
              children: [
                // Offline hosts offer the wake flow; online hosts can connect or re-test wake.
                if (host.online) ...[
                  FilledButton.icon(
                    onPressed: () => controller.connectFullDesktop(host),
                    icon: const Icon(Icons.monitor_rounded, size: 18),
                    label: const Text('Full Multi-Monitor Desktop'),
                  ),
                  OutlinedButton.icon(
                    onPressed: () => controller.connectSeamlessLauncher(host),
                    icon: const Icon(Icons.apps_rounded, size: 18),
                    label: const Text('Seamless Apps'),
                  ),
                ] else
                  FilledButton.tonalIcon(
                    onPressed: onOpenWakeDialog,
                    icon: const Icon(Icons.bolt_rounded, size: 18),
                    label: const Text('1-Click Remote Power On (3-in-1 Wake)'),
                  ),
                if (host.online)
                  TextButton.icon(
                    onPressed: onOpenWakeDialog,
                    icon: const Icon(Icons.restart_alt_rounded, size: 16),
                    label: const Text('Test Wake'),
                  ),
              ],
            ),
          ],
        ),
      ),
    );
  }
}
