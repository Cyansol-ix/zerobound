import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../../core/ffi_bridge.dart';
import '../../core/ipc_client.dart';
import '../../core/session_controller.dart';

/// LAN auto-discovery (`_zerobound._udp.local.` / UDP 47988), 9-digit device code (3-3-3) +
/// 6-digit dynamic PIN pairing, local host daemon status over 16B binary IPC, and QR pairing.
class DiscoveryPage extends StatefulWidget {
  const DiscoveryPage({
    super.key,
    required this.controller,
    required this.onEnterStream,
  });

  final SessionController controller;
  final VoidCallback onEnterStream;

  @override
  State<DiscoveryPage> createState() => _DiscoveryPageState();
}

class _DiscoveryPageState extends State<DiscoveryPage> {
  final TextEditingController _deviceCodeCtrl = TextEditingController();
  final TextEditingController _pinCtrl = TextEditingController();
  final TextEditingController _addrCtrl = TextEditingController(text: '127.0.0.1');
  final TextEditingController _portCtrl = TextEditingController(text: '47990');
  bool _allowUnattended = false;
  bool _lanOnlyOffline = false;
  String? _formError;

  @override
  void initState() {
    super.initState();
    widget.controller.refreshLocalDaemonStatus();
  }

  @override
  void dispose() {
    _deviceCodeCtrl.dispose();
    _pinCtrl.dispose();
    _addrCtrl.dispose();
    _portCtrl.dispose();
    super.dispose();
  }

  String _formatCode333(String input) {
    final digits = input.replaceAll(RegExp(r'[^0-9]'), '');
    final clipped = digits.length > 9 ? digits.substring(0, 9) : digits;
    final buf = StringBuffer();
    for (var i = 0; i < clipped.length; i++) {
      if (i == 3 || i == 6) buf.write('-');
      buf.write(clipped[i]);
    }
    return buf.toString();
  }

  Future<void> _connectByPairingForm() async {
    final code = SessionController.parseDeviceCode9(_deviceCodeCtrl.text);
    final pin = _pinCtrl.text.trim();
    if (code == null) {
      setState(() => _formError = '请输入有效的 9 位设备码（格式：XXX-XXX-XXX）');
      return;
    }
    if (!SessionController.isValidPin6(pin)) {
      setState(() => _formError = '请输入 6 位动态配对 PIN');
      return;
    }
    final port = int.tryParse(_portCtrl.text.trim()) ?? 47990;
    if (port < 1024 || port > 65535) {
      setState(() => _formError = 'UDP 端口需位于 1024..65535（默认 47990）');
      return;
    }

    setState(() => _formError = null);
    final cfg = widget.controller.streamConfig.copyWith(
      hostId: 'zb-$code',
      targetAddr: _addrCtrl.text.trim().isEmpty ? '127.0.0.1' : _addrCtrl.text.trim(),
      port: port,
    );
    final ok = await widget.controller.connectToHost(config: cfg, pinCode: pin);
    if (ok && mounted) {
      widget.onEnterStream();
    }
  }

  Future<void> _connectDiscoveredHost(DiscoveredHost host) async {
    final cfg = widget.controller.streamConfig.copyWith(
      hostId: host.hostId,
      targetAddr: host.address,
      port: host.port,
    );
    final ok = await widget.controller.connectToHost(
      config: cfg,
      pinCode: _pinCtrl.text.trim().isEmpty ? null : _pinCtrl.text.trim(),
    );
    if (ok && mounted) {
      widget.onEnterStream();
    }
  }

  void _openQrPairingDialog() {
    final qrInputCtrl = TextEditingController();
    showDialog<void>(
      context: context,
      builder: (BuildContext ctx) {
        String? parseError;
        return StatefulBuilder(
          builder: (BuildContext dialogCtx, void Function(void Function()) setLocalState) {
            return AlertDialog(
              title: const Text('扫码配对导入 (ZeroBound URI)'),
              content: Column(
                mainAxisSize: MainAxisSize.min,
                crossAxisAlignment: CrossAxisAlignment.start,
                children: <Widget>[
                  const Text(
                    '粘贴或扫描配对二维码内容（格式：zerobound://pair?code=123456789&pin=654321&addr=192.168.1.10&port=47990）',
                    style: TextStyle(fontSize: 12),
                  ),
                  const SizedBox(height: 12),
                  TextField(
                    controller: qrInputCtrl,
                    decoration: InputDecoration(
                      labelText: '配对 URI',
                      border: const OutlineInputBorder(),
                      errorText: parseError,
                    ),
                    maxLines: 2,
                  ),
                ],
              ),
              actions: <Widget>[
                TextButton(
                  onPressed: () => Navigator.of(ctx).pop(),
                  child: const Text('取消'),
                ),
                FilledButton(
                  onPressed: () {
                    final uri = Uri.tryParse(qrInputCtrl.text.trim());
                    if (uri == null || uri.scheme != 'zerobound') {
                      setLocalState(() => parseError = '无效的 zerobound:// 配对 URI');
                      return;
                    }
                    final code = SessionController.parseDeviceCode9(uri.queryParameters['code'] ?? '');
                    final pin = uri.queryParameters['pin'] ?? '';
                    if (code == null || !SessionController.isValidPin6(pin)) {
                      setLocalState(() => parseError = 'URI 缺少合法的 9 位设备码或 6 位 PIN');
                      return;
                    }
                    _deviceCodeCtrl.text = _formatCode333(code.toString());
                    _pinCtrl.text = pin;
                    if (uri.queryParameters['addr'] != null) {
                      _addrCtrl.text = uri.queryParameters['addr']!;
                    }
                    if (uri.queryParameters['port'] != null) {
                      _portCtrl.text = uri.queryParameters['port']!;
                    }
                    Navigator.of(ctx).pop();
                    setState(() => _formError = null);
                  },
                  child: const Text('填入配对信息'),
                ),
              ],
            );
          },
        );
      },
    ).whenComplete(qrInputCtrl.dispose);
  }

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: widget.controller,
      builder: (BuildContext context, _) {
        final status = widget.controller.localDaemonStatus;
        final hosts = widget.controller.discoveredHosts;

        return ListView(
          padding: const EdgeInsets.all(20),
          children: <Widget>[
            _buildLocalDaemonCard(context, status),
            const SizedBox(height: 16),
            _buildPairingFormCard(context),
            const SizedBox(height: 16),
            _buildDiscoveredHostsCard(context, hosts),
          ],
        );
      },
    );
  }

  Widget _buildLocalDaemonCard(BuildContext context, DaemonStatusSnapshot? status) {
    final connected = widget.controller.daemonConnected;
    return Card(
      child: Padding(
        padding: const EdgeInsets.all(16),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: <Widget>[
            Row(
              children: <Widget>[
                Icon(
                  connected ? Icons.verified_user : Icons.shield_outlined,
                  color: connected ? Colors.greenAccent : Colors.amber,
                ),
                const SizedBox(width: 8),
                const Text(
                  '本机受控状态 (16B 二进制本地 IPC)',
                  style: TextStyle(fontSize: 16, fontWeight: FontWeight.w600),
                ),
                const Spacer(),
                IconButton(
                  tooltip: '刷新本机守护进程状态',
                  onPressed: () => widget.controller.refreshLocalDaemonStatus(),
                  icon: const Icon(Icons.refresh),
                ),
              ],
            ),
            const SizedBox(height: 12),
            Wrap(
              spacing: 24,
              runSpacing: 12,
              children: <Widget>[
                _InfoTile(
                  label: '本机 9 位设备码',
                  value: status?.formattedDeviceCode ?? '--- --- ---',
                  copyable: status?.deviceCode9 != null,
                ),
                _InfoTile(
                  label: '动态 6 位配对 PIN',
                  value: (status?.currentPin.isNotEmpty ?? false) ? status!.currentPin : '------',
                  copyable: status?.currentPin.isNotEmpty ?? false,
                ),
                _InfoTile(
                  label: '活跃受控会话',
                  value: '${status?.activeSessions ?? 0}',
                ),
                _InfoTile(
                  label: '协调信令通道',
                  value: status == null
                      ? '未连接 zb-agent'
                      : (status.lanOnlyOffline
                          ? '纯内网离线模式'
                          : (status.signalConnected ? '已连接 (45s 心跳)' : '重连中')),
                ),
              ],
            ),
            const Divider(height: 24),
            Wrap(
              spacing: 16,
              runSpacing: 8,
              crossAxisAlignment: WrapCrossAlignment.center,
              children: <Widget>[
                FilterChip(
                  label: const Text('允许无人值守'),
                  selected: _allowUnattended,
                  onSelected: (bool v) => setState(() => _allowUnattended = v),
                ),
                FilterChip(
                  label: const Text('纯局域网离线'),
                  selected: _lanOnlyOffline,
                  onSelected: (bool v) => setState(() => _lanOnlyOffline = v),
                ),
                FilledButton.tonalIcon(
                  onPressed: () => widget.controller.applyLocalHostConfig(
                    DaemonHostConfig(
                      listenPort: 47990,
                      maxBitrateKbps: widget.controller.streamConfig.bitrateKbps,
                      allowUnattended: _allowUnattended,
                      lanOnlyOffline: _lanOnlyOffline,
                    ),
                  ),
                  icon: const Icon(Icons.tune),
                  label: const Text('下发 HostConfig'),
                ),
              ],
            ),
          ],
        ),
      ),
    );
  }

  Widget _buildPairingFormCard(BuildContext context) {
    final busy = widget.controller.lifecycle == SessionLifecycleState.connecting;
    return Card(
      child: Padding(
        padding: const EdgeInsets.all(16),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: <Widget>[
            Row(
              children: <Widget>[
                const Icon(Icons.link, color: Colors.cyanAccent),
                const SizedBox(width: 8),
                const Text(
                  '远程设备直连 (9 位设备码 + 6 位 PIN)',
                  style: TextStyle(fontSize: 16, fontWeight: FontWeight.w600),
                ),
                const Spacer(),
                OutlinedButton.icon(
                  onPressed: _openQrPairingDialog,
                  icon: const Icon(Icons.qr_code_scanner),
                  label: const Text('扫码配对'),
                ),
              ],
            ),
            const SizedBox(height: 14),
            Wrap(
              spacing: 12,
              runSpacing: 12,
              children: <Widget>[
                SizedBox(
                  width: 240,
                  child: TextField(
                    controller: _deviceCodeCtrl,
                    keyboardType: TextInputType.number,
                    decoration: const InputDecoration(
                      labelText: '9 位设备码 (3-3-3)',
                      hintText: '123-456-789',
                      border: OutlineInputBorder(),
                    ),
                    onChanged: (String raw) {
                      final formatted = _formatCode333(raw);
                      if (formatted != raw) {
                        _deviceCodeCtrl.value = TextEditingValue(
                          text: formatted,
                          selection: TextSelection.collapsed(offset: formatted.length),
                        );
                      }
                    },
                  ),
                ),
                SizedBox(
                  width: 170,
                  child: TextField(
                    controller: _pinCtrl,
                    keyboardType: TextInputType.number,
                    maxLength: 6,
                    decoration: const InputDecoration(
                      labelText: '6 位动态 PIN',
                      hintText: '654321',
                      counterText: '',
                      border: OutlineInputBorder(),
                    ),
                  ),
                ),
                SizedBox(
                  width: 190,
                  child: TextField(
                    controller: _addrCtrl,
                    decoration: const InputDecoration(
                      labelText: '目标地址 (LAN/IPv6)',
                      border: OutlineInputBorder(),
                    ),
                  ),
                ),
                SizedBox(
                  width: 110,
                  child: TextField(
                    controller: _portCtrl,
                    keyboardType: TextInputType.number,
                    decoration: const InputDecoration(
                      labelText: 'UDP 端口',
                      border: OutlineInputBorder(),
                    ),
                  ),
                ),
              ],
            ),
            if (_formError != null || widget.controller.lastError != null) ...<Widget>[
              const SizedBox(height: 10),
              Text(
                _formError ?? widget.controller.lastError!,
                style: const TextStyle(color: Colors.amberAccent, fontSize: 13),
              ),
            ],
            const SizedBox(height: 14),
            FilledButton.icon(
              onPressed: busy ? null : _connectByPairingForm,
              icon: busy
                  ? const SizedBox(
                      width: 16,
                      height: 16,
                      child: CircularProgressIndicator(strokeWidth: 2),
                    )
                  : const Icon(Icons.play_arrow),
              label: Text(busy ? '正在建立 6 级 P2P 隧道...' : '立即零拷贝直连'),
            ),
          ],
        ),
      ),
    );
  }

  Widget _buildDiscoveredHostsCard(BuildContext context, List<DiscoveredHost> hosts) {
    return Card(
      child: Padding(
        padding: const EdgeInsets.all(16),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: <Widget>[
            Row(
              children: <Widget>[
                const Icon(Icons.radar, color: Colors.lightGreenAccent),
                const SizedBox(width: 8),
                const Text(
                  '局域网自动发现 (_zerobound._udp.local. / UDP 47988)',
                  style: TextStyle(fontSize: 16, fontWeight: FontWeight.w600),
                ),
              ],
            ),
            const SizedBox(height: 12),
            if (hosts.isEmpty)
              const Padding(
                padding: EdgeInsets.symmetric(vertical: 16),
                child: Text(
                  '正在监听同子网 mDNS 与 UDP 47988 广播，发现主机将在 < 500 ms 内出现。',
                  style: TextStyle(color: Colors.white70),
                ),
              )
            else
              ...hosts.map(
                (DiscoveredHost host) => ListTile(
                  contentPadding: EdgeInsets.zero,
                  leading: CircleAvatar(
                    backgroundColor: Colors.teal.shade800,
                    child: Text(host.osTag.substring(0, 1).toUpperCase()),
                  ),
                  title: Text('${host.displayName} (${host.formattedCode})'),
                  subtitle: Text(
                    '${host.address}:${host.port} · ${host.osTag} · RTT ~${host.rttHintMs.toStringAsFixed(1)} ms'
                    '${host.hasIpv6 ? ' · IPv6 Ready' : ''}',
                  ),
                  trailing: FilledButton.tonal(
                    onPressed: () => _connectDiscoveredHost(host),
                    child: const Text('连接'),
                  ),
                ),
              ),
          ],
        ),
      ),
    );
  }
}

class _InfoTile extends StatelessWidget {
  const _InfoTile({
    required this.label,
    required this.value,
    this.copyable = false,
  });

  final String label;
  final String value;
  final bool copyable;

  @override
  Widget build(BuildContext context) {
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: <Widget>[
        Text(label, style: const TextStyle(fontSize: 12, color: Colors.white60)),
        const SizedBox(height: 4),
        Row(
          mainAxisSize: MainAxisSize.min,
          children: <Widget>[
            Text(
              value,
              style: const TextStyle(
                fontSize: 18,
                fontWeight: FontWeight.w700,
                letterSpacing: 1.2,
              ),
            ),
            if (copyable)
              IconButton(
                iconSize: 16,
                tooltip: '复制',
                onPressed: () => Clipboard.setData(ClipboardData(text: value)),
                icon: const Icon(Icons.copy),
              ),
          ],
        ),
      ],
    );
  }
}
