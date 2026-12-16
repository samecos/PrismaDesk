// ============================================================================
// Self-hosted P2P and relay cluster settings: edits the signaling, STUN and
// cluster key fields plus the relay node list, runs the native dual-port
// STUN NAT probe and renders its candidates.
// ============================================================================
import 'dart:math';

import 'package:material_ui/material_ui.dart';

import '../main.dart';
import '../models/prisma_models.dart';

/// Settings page for the self-hosted signaling, STUN and relay cluster.
///
/// Edits a local copy of `PrismaAppController.clusterConfig`; pressing Apply
/// Cluster Config pushes the new configuration to the native engine.
class NetworkRelaySettingsScreen extends StatefulWidget {
  /// Creates the settings page bound to `controller`.
  const NetworkRelaySettingsScreen({super.key, required this.controller});

  /// Shared app controller providing the cluster configuration and NAT probe.
  final PrismaAppController controller;

  @override
  State<NetworkRelaySettingsScreen> createState() =>
      _NetworkRelaySettingsScreenState();
}

/// Holds the text controllers and editable relay list for [NetworkRelaySettingsScreen].
class _NetworkRelaySettingsScreenState
    extends State<NetworkRelaySettingsScreen> {
  /// Text controller for the primary signaling endpoint.
  late final TextEditingController _signalingCtrl;
  /// Text controller for the primary STUN endpoint.
  late final TextEditingController _stunPrimaryCtrl;
  /// Text controller for the secondary STUN endpoint.
  late final TextEditingController _stunSecondaryCtrl;
  /// Text controller for the optional cluster access key (obscured input).
  late final TextEditingController _clusterKeyCtrl;
  /// Editable copy of the configured relay nodes.
  late List<RelayNodeConfig> _relays;
  /// Whether the simulated latency test is running; disables the test button.
  bool _testingLatency = false;

  @override
  void initState() {
    super.initState();
    final cfg = widget.controller.clusterConfig;
    _signalingCtrl = TextEditingController(text: cfg.signalingEndpoint);
    _stunPrimaryCtrl = TextEditingController(text: cfg.stunPrimary);
    _stunSecondaryCtrl = TextEditingController(text: cfg.stunSecondary);
    _clusterKeyCtrl = TextEditingController(text: cfg.clusterAccessKey ?? '');
    _relays = List<RelayNodeConfig>.from(cfg.relayNodes);
  }

  @override
  void dispose() {
    _signalingCtrl.dispose();
    _stunPrimaryCtrl.dispose();
    _stunSecondaryCtrl.dispose();
    _clusterKeyCtrl.dispose();
    super.dispose();
  }

  /// Builds a [ServerClusterConfig] from the form fields and applies it to the controller.
  ///
  /// Trims whitespace from endpoints and stores an empty access key as `null`.
  void _saveClusterConfig() {
    final next = ServerClusterConfig(
      signalingEndpoint: _signalingCtrl.text.trim(),
      stunPrimary: _stunPrimaryCtrl.text.trim(),
      stunSecondary: _stunSecondaryCtrl.text.trim(),
      relayNodes: List<RelayNodeConfig>.from(_relays),
      clusterAccessKey:
          _clusterKeyCtrl.text.trim().isEmpty ? null : _clusterKeyCtrl.text.trim(),
    );
    widget.controller.updateClusterConfig(next);
    ScaffoldMessenger.of(context).showSnackBar(
      const SnackBar(
        content: Text('Self-hosted Signaling, Dual-STUN & Relay cluster saved'),
      ),
    );
  }

  /// Simulates a relay latency test by jittering each node's measured RTT.
  ///
  /// Waits 350 ms to show a testing state, then adjusts each
  /// `RelayNodeConfig.measuredRttMs` by up to 2 ms around its current value
  /// (default 35 ms), clamped to 1.2 to 220 ms. This is preview UI behavior
  /// only; it does not probe the relay nodes over the network.
  Future<void> _measureRelayLatencies() async {
    setState(() => _testingLatency = true);
    await Future<void>.delayed(const Duration(milliseconds: 350));
    // Preview-only jitter around the current RTT; no packets are sent.
    final rng = Random();
    for (final node in _relays) {
      final base = node.measuredRttMs ?? 35.0;
      node.measuredRttMs =
          (base + (rng.nextDouble() * 4.0 - 2.0)).clamp(1.2, 220.0);
    }
    setState(() => _testingLatency = false);
  }

  /// Shows a dialog for adding a relay node and appends it to `_relays` on confirm.
  ///
  /// The UDP endpoint is required; the TLS-443 endpoint is stored as `null`
  /// when left blank. The dialog starts with example Singapore values.
  Future<void> _addRelayDialog() async {
    final regionCtrl = TextEditingController(text: 'Singapore Edge Relay');
    final udpCtrl = TextEditingController(text: 'sin-relay.example.com:21119');
    final tlsCtrl = TextEditingController(text: 'sin-relay.example.com:443');

    final added = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        backgroundColor: const Color(0xFF121721),
        title: const Text('Add Self-Hosted Relay Node'),
        content: SizedBox(
          width: 420,
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              TextField(
                controller: regionCtrl,
                decoration: const InputDecoration(labelText: 'Region Label'),
              ),
              const SizedBox(height: 10),
              TextField(
                controller: udpCtrl,
                decoration:
                    const InputDecoration(labelText: 'UDP Relay Endpoint (:21119)'),
              ),
              const SizedBox(height: 10),
              TextField(
                controller: tlsCtrl,
                decoration: const InputDecoration(
                  labelText: 'TLS-443 Disguised Endpoint (Optional)',
                ),
              ),
            ],
          ),
        ),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(ctx, false),
            child: const Text('Cancel'),
          ),
          FilledButton(
            onPressed: () => Navigator.pop(ctx, true),
            child: const Text('Add Relay'),
          ),
        ],
      ),
    );

    if (added == true && udpCtrl.text.trim().isNotEmpty) {
      setState(() {
        _relays.add(
          RelayNodeConfig(
            regionName: regionCtrl.text.trim(),
            udpEndpoint: udpCtrl.text.trim(),
            tls443Endpoint:
                tlsCtrl.text.trim().isEmpty ? null : tlsCtrl.text.trim(),
          ),
        );
      });
    }
  }

  @override
  Widget build(BuildContext context) {
    final diag = widget.controller.natDiagnostics;

    return Scaffold(
      appBar: AppBar(
        backgroundColor: const Color(0xFF0E131B),
        title: const Text('Self-Hosted P2P & Relay Cluster'),
        actions: [
          Padding(
            padding: const EdgeInsets.only(right: 14),
            child: FilledButton.icon(
              onPressed: _saveClusterConfig,
              icon: const Icon(Icons.save_rounded, size: 18),
              label: const Text('Apply Cluster Config'),
            ),
          ),
        ],
      ),
      body: ListView(
        padding: const EdgeInsets.all(20),
        children: [
          // Live Local NAT & IPv6 Diagnostic Card
          Card(
            child: Padding(
              padding: const EdgeInsets.all(18),
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Row(
                    children: [
                      const Icon(Icons.radar_rounded, color: Color(0xFF38BDF8)),
                      const SizedBox(width: 10),
                      const Expanded(
                        child: Text(
                          'Live Local NAT Type & IPv6 Reachability Diagnostic',
                          style: TextStyle(
                            fontSize: 16,
                            fontWeight: FontWeight.w700,
                          ),
                        ),
                      ),
                      FilledButton.tonalIcon(
                        onPressed: widget.controller.runNatDiagnostics,
                        icon: const Icon(Icons.play_arrow_rounded, size: 18),
                        label: const Text('Run Dual-Port STUN Probe'),
                      ),
                    ],
                  ),
                  const SizedBox(height: 12),
                  if (diag == null)
                    const Text(
                      'Press "Run Dual-Port STUN Probe" to measure NAT Cone/Symmetric port stride and Global Unicast IPv6 status (No Tailscale required).',
                      style: TextStyle(color: Color(0xFF8FA0B8)),
                    )
                  else ...[
                    Wrap(
                      spacing: 12,
                      runSpacing: 8,
                      children: [
                        Chip(
                          avatar: const Icon(
                            Icons.router_rounded,
                            size: 16,
                            color: Color(0xFF38BDF8),
                          ),
                          label: Text('NAT: ${diag.natTypeLabel}'),
                        ),
                        Chip(
                          avatar: Icon(
                            diag.hasGlobalIpv6
                                ? Icons.check_circle_rounded
                                : Icons.warning_amber_rounded,
                            size: 16,
                            color: diag.hasGlobalIpv6
                                ? const Color(0xFF34D399)
                                : const Color(0xFFF59E0B),
                          ),
                          label: Text(
                            diag.hasGlobalIpv6
                                ? 'Global IPv6 Direct Ready (CGNAT Bypass)'
                                : 'IPv4 Only (Hole-Punch + Relay Standby)',
                          ),
                        ),
                      ],
                    ),
                    const SizedBox(height: 10),
                    for (final c in diag.candidates)
                      Padding(
                        padding: const EdgeInsets.only(bottom: 4),
                        child: Text(
                          '• $c',
                          style: const TextStyle(
                            fontFamily: 'monospace',
                            fontSize: 12,
                            color: Color(0xFFCBD5E1),
                          ),
                        ),
                      ),
                  ],
                ],
              ),
            ),
          ),
          const SizedBox(height: 16),

          // Signaling & Dual-Port STUN Configuration
          Card(
            child: Padding(
              padding: const EdgeInsets.all(18),
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  const Text(
                    'Rendezvous Signaling & Dual-Port STUN (`prismadesk-serverd`)',
                    style: TextStyle(fontSize: 15, fontWeight: FontWeight.w700),
                  ),
                  const SizedBox(height: 14),
                  TextField(
                    controller: _signalingCtrl,
                    decoration: const InputDecoration(
                      labelText: 'Primary Signaling Endpoint (TCP/TLS :21116)',
                      border: OutlineInputBorder(),
                    ),
                  ),
                  const SizedBox(height: 12),
                  Row(
                    children: [
                      Expanded(
                        child: TextField(
                          controller: _stunPrimaryCtrl,
                          decoration: const InputDecoration(
                            labelText: 'STUN Primary (:21117)',
                            border: OutlineInputBorder(),
                          ),
                        ),
                      ),
                      const SizedBox(width: 12),
                      Expanded(
                        child: TextField(
                          controller: _stunSecondaryCtrl,
                          decoration: const InputDecoration(
                            labelText: 'STUN Secondary (:21118)',
                            border: OutlineInputBorder(),
                          ),
                        ),
                      ),
                    ],
                  ),
                  const SizedBox(height: 12),
                  TextField(
                    controller: _clusterKeyCtrl,
                    obscureText: true,
                    decoration: const InputDecoration(
                      labelText: 'Private Cluster Access Key (Protects Self-Hosted Relay Bandwidth)',
                      border: OutlineInputBorder(),
                    ),
                  ),
                ],
              ),
            ),
          ),
          const SizedBox(height: 16),

          // Multi-Region Relay Nodes
          Card(
            child: Padding(
              padding: const EdgeInsets.all(18),
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Row(
                    children: [
                      const Expanded(
                        child: Text(
                          'Multi-Region Hot-Standby Relay Nodes (E2EE ChaCha20-Poly1305)',
                          style: TextStyle(
                            fontSize: 15,
                            fontWeight: FontWeight.w700,
                          ),
                        ),
                      ),
                      OutlinedButton.icon(
                        onPressed:
                            _testingLatency ? null : _measureRelayLatencies,
                        icon: const Icon(Icons.speed_rounded, size: 16),
                        label: Text(
                          _testingLatency ? 'Testing...' : 'Test Latency',
                        ),
                      ),
                      const SizedBox(width: 10),
                      FilledButton.tonalIcon(
                        onPressed: _addRelayDialog,
                        icon: const Icon(Icons.add_rounded, size: 18),
                        label: const Text('Add Node'),
                      ),
                    ],
                  ),
                  const SizedBox(height: 12),
                  for (var i = 0; i < _relays.length; i++)
                    ListTile(
                      contentPadding: EdgeInsets.zero,
                      leading: const Icon(
                        Icons.dns_rounded,
                        color: Color(0xFF38BDF8),
                      ),
                      title: Text(_relays[i].regionName),
                      subtitle: Text(
                        'UDP: ${_relays[i].udpEndpoint}'
                        '${_relays[i].tls443Endpoint != null ? '  •  TLS-443: ${_relays[i].tls443Endpoint}' : ''}',
                        style: const TextStyle(fontSize: 12),
                      ),
                      trailing: Row(
                        mainAxisSize: MainAxisSize.min,
                        children: [
                          if (_relays[i].measuredRttMs != null)
                            Chip(
                              label: Text(
                                '${_relays[i].measuredRttMs!.toStringAsFixed(1)} ms',
                                style: const TextStyle(
                                  fontFamily: 'monospace',
                                  fontSize: 12,
                                  color: Color(0xFF34D399),
                                ),
                              ),
                            ),
                          IconButton(
                            tooltip: 'Remove relay node',
                            icon: const Icon(Icons.delete_outline_rounded),
                            onPressed: () {
                              setState(() => _relays.removeAt(i));
                            },
                          ),
                        ],
                      ),
                    ),
                ],
              ),
            ),
          ),
        ],
      ),
    );
  }
}
