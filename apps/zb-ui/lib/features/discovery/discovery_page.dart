import 'dart:async';
import 'dart:io' show InternetAddress, InternetAddressType, RawDatagramSocket;
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../../core/ipc_client.dart';
import '../../core/session_controller.dart';

class _SavedWolDevice {
  const _SavedWolDevice({
    required this.id,
    required this.displayName,
    required this.macAddress,
    required this.broadcastHost,
    required this.port,
    this.lastWakeMessage,
  });

  final String id;
  final String displayName;
  final String macAddress;
  final String broadcastHost;
  final int port;
  final String? lastWakeMessage;

  _SavedWolDevice copyWith({
    String? displayName,
    String? macAddress,
    String? broadcastHost,
    int? port,
    String? lastWakeMessage,
  }) {
    return _SavedWolDevice(
      id: id,
      displayName: displayName ?? this.displayName,
      macAddress: macAddress ?? this.macAddress,
      broadcastHost: broadcastHost ?? this.broadcastHost,
      port: port ?? this.port,
      lastWakeMessage: lastWakeMessage ?? this.lastWakeMessage,
    );
  }
}

/// LAN auto-discovery (`_zerobound._udp.local.` / UDP 47988), 9-digit device code (3-3-3) +
/// 6-digit dynamic PIN pairing, local host daemon status over 16B binary IPC, QR pairing,
/// and Wake-on-LAN (WOL) 3-packet magic burst wake for offline saved devices.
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
  static const int _wolMagicBytes = 102;
  static const int _wolBurstCount = 3;

  final TextEditingController _deviceCodeCtrl = TextEditingController();
  final TextEditingController _pinCtrl = TextEditingController();
  final TextEditingController _addrCtrl = TextEditingController(text: '127.0.0.1');
  final TextEditingController _portCtrl = TextEditingController(text: '47990');
  bool _allowUnattended = false;
  bool _lanOnlyOffline = false;
  String? _formError;
  String? _wolFeedbackBanner;

  final List<_SavedWolDevice> _savedOfflineDevices = <_SavedWolDevice>[
    const _SavedWolDevice(
      id: 'saved-workstation-01',
      displayName: '书房台式机 (离线休眠)',
      macAddress: '02:42:AC:11:00:08',
      broadcastHost: '255.255.255.255',
      port: 9,
    ),
  ];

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

  /// Strict MAC parser matching `crates/zb-daemon/src/imp/wol.rs`:
  /// accepts `AA:BB:CC:DD:EE:FF` or `AA-BB-CC-DD-EE-FF` and rejects all-zero,
  /// broadcast (`FF:FF:FF:FF:FF:FF`), and multicast MACs (`(firstByte & 0x01) != 0`).
  static ({List<int>? bytes, String? normalized, String? error}) _parseAndValidateMac(String raw) {
    final trimmed = raw.trim();
    final colonMatch = RegExp(r'^([0-9A-Fa-f]{2}:){5}[0-9A-Fa-f]{2}$').hasMatch(trimmed);
    final dashMatch = RegExp(r'^([0-9A-Fa-f]{2}-){5}[0-9A-Fa-f]{2}$').hasMatch(trimmed);
    if (!colonMatch && !dashMatch) {
      return (
        bytes: null,
        normalized: null,
        error: 'MAC 格式非法，请使用 AA:BB:CC:DD:EE:FF 或 AA-BB-CC-DD-EE-FF',
      );
    }
    final sep = colonMatch ? ':' : '-';
    final parts = trimmed.split(sep);
    final bytes = parts.map((String p) => int.parse(p, radix: 16)).toList(growable: false);

    final isZero = bytes.every((int b) => b == 0x00);
    if (isZero) {
      return (bytes: null, normalized: null, error: '拒绝全零 MAC (00:00:00:00:00:00)');
    }
    final isBroadcast = bytes.every((int b) => b == 0xFF);
    if (isBroadcast) {
      return (bytes: null, normalized: null, error: '拒绝广播 MAC (FF:FF:FF:FF:FF:FF)');
    }
    if ((bytes[0] & 0x01) != 0) {
      return (
        bytes: null,
        normalized: null,
        error: '拒绝组播 MAC（首字节最低位为 1，请填写单播网卡 MAC）',
      );
    }

    final normalized =
        bytes.map((int b) => b.toRadixString(16).toUpperCase().padLeft(2, '0')).join(':');
    return (bytes: bytes, normalized: normalized, error: null);
  }

  static Uint8List _buildWolMagicPacket(List<int> macBytes) {
    final packet = Uint8List(_wolMagicBytes);
    for (var i = 0; i < 6; i++) {
      packet[i] = 0xFF;
    }
    for (var rep = 0; rep < 16; rep++) {
      final offset = 6 + rep * 6;
      for (var b = 0; b < 6; b++) {
        packet[offset + b] = macBytes[b];
      }
    }
    return packet;
  }

  Future<String> _sendWolMagicBurst({
    required List<int> macBytes,
    required String normalizedMac,
    required String broadcastHost,
    required int port,
  }) async {
    final packet = _buildWolMagicPacket(macBytes);
    final targetIp = InternetAddress.tryParse(broadcastHost) ?? InternetAddress('255.255.255.255');
    final isIpv6 = targetIp.type == InternetAddressType.IPv6;
    final bindAddr = isIpv6 ? InternetAddress.anyIPv6 : InternetAddress.anyIPv4;
    RawDatagramSocket? socket;
    try {
      socket = await RawDatagramSocket.bind(bindAddr, 0);
      if (!isIpv6) {
        socket.broadcastEnabled = true;
      }
      for (var i = 0; i < _wolBurstCount; i++) {
        final sent = socket.send(packet, targetIp, port);
        if (sent != _wolMagicBytes) {
          return 'WOL 魔术包发送字节数异常：期望 $_wolMagicBytes B，实际 $sent B';
        }
        if (i + 1 < _wolBurstCount) {
          await Future<void>.delayed(const Duration(milliseconds: 20));
        }
      }
      return '已发送 3 组魔术包 (3 × 102 B) 至 ${targetIp.address}:$port · MAC $normalizedMac';
    } on Object catch (err) {
      return 'WOL 广播发送失败 ($err)';
    } finally {
      socket?.close();
    }
  }

  Future<void> _wakeSavedDevice(_SavedWolDevice device) async {
    final parsed = _parseAndValidateMac(device.macAddress);
    if (parsed.bytes == null || parsed.normalized == null) {
      setState(() => _wolFeedbackBanner = parsed.error ?? 'MAC 地址校验失败');
      return;
    }
    final status = await _sendWolMagicBurst(
      macBytes: parsed.bytes!,
      normalizedMac: parsed.normalized!,
      broadcastHost: device.broadcastHost,
      port: device.port,
    );
    if (!mounted) return;
    setState(() {
      _wolFeedbackBanner = '${device.displayName}：$status';
      final idx = _savedOfflineDevices.indexWhere((_SavedWolDevice d) => d.id == device.id);
      if (idx >= 0) {
        _savedOfflineDevices[idx] = _savedOfflineDevices[idx].copyWith(lastWakeMessage: status);
      }
    });
  }

  void _openWolMacDialog({_SavedWolDevice? existing, DiscoveredHost? offlineHost}) {
    final nameCtrl = TextEditingController(
      text: existing?.displayName ?? offlineHost?.displayName ?? '我的离线主机',
    );
    final macCtrl = TextEditingController(
      text: existing?.macAddress ?? '',
    );
    final bcastCtrl = TextEditingController(
      text: existing?.broadcastHost ?? '255.255.255.255',
    );
    final portCtrl = TextEditingController(
      text: (existing?.port ?? 9).toString(),
    );

    showDialog<void>(
      context: context,
      builder: (BuildContext ctx) {
        String? macError;
        return StatefulBuilder(
          builder: (BuildContext dialogCtx, void Function(void Function()) setLocalState) {
            return AlertDialog(
              title: const Text('Wake-on-LAN (WOL) 远程唤醒与 MAC 录入'),
              content: SingleChildScrollView(
                child: Column(
                  mainAxisSize: MainAxisSize.min,
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: <Widget>[
                    const Text(
                      '录入目标物理网卡单播 MAC（将连续发送 3 组 102 字节标准 AMD 魔术包，严禁全零/广播/组播地址）。',
                      style: TextStyle(fontSize: 12, color: Colors.white70),
                    ),
                    const SizedBox(height: 12),
                    TextField(
                      controller: nameCtrl,
                      decoration: const InputDecoration(
                        labelText: '设备备注名称',
                        border: OutlineInputBorder(),
                      ),
                    ),
                    const SizedBox(height: 10),
                    TextField(
                      controller: macCtrl,
                      decoration: InputDecoration(
                        labelText: 'MAC 地址 (AA:BB:CC:DD:EE:FF 或 AA-BB-CC-DD-EE-FF)',
                        hintText: '02:42:AC:11:00:08',
                        border: const OutlineInputBorder(),
                        errorText: macError,
                      ),
                    ),
                    const SizedBox(height: 10),
                    Row(
                      children: <Widget>[
                        Expanded(
                          flex: 3,
                          child: TextField(
                            controller: bcastCtrl,
                            decoration: const InputDecoration(
                              labelText: '子网广播地址',
                              border: OutlineInputBorder(),
                            ),
                          ),
                        ),
                        const SizedBox(width: 8),
                        Expanded(
                          flex: 1,
                          child: TextField(
                            controller: portCtrl,
                            keyboardType: TextInputType.number,
                            decoration: const InputDecoration(
                              labelText: '端口',
                              border: OutlineInputBorder(),
                            ),
                          ),
                        ),
                      ],
                    ),
                  ],
                ),
              ),
              actions: <Widget>[
                TextButton(
                  onPressed: () => Navigator.of(ctx).pop(),
                  child: const Text('取消'),
                ),
                FilledButton.icon(
                  icon: const Icon(Icons.power_settings_new),
                  label: const Text('保存并发送 3 组魔术包'),
                  onPressed: () async {
                    final parsed = _parseAndValidateMac(macCtrl.text);
                    if (parsed.bytes == null || parsed.normalized == null) {
                      setLocalState(() => macError = parsed.error);
                      return;
                    }
                    final bcast = bcastCtrl.text.trim().isEmpty
                        ? '255.255.255.255'
                        : bcastCtrl.text.trim();
                    if (InternetAddress.tryParse(bcast) == null) {
                      setLocalState(() => macError = '广播地址 IP 格式无效');
                      return;
                    }
                    final port = int.tryParse(portCtrl.text.trim()) ?? 9;
                    if (port < 1 || port > 65535) {
                      setLocalState(() => macError = 'UDP 端口需在 1..65535（默认 9）');
                      return;
                    }

                    final device = _SavedWolDevice(
                      id: existing?.id ??
                          offlineHost?.hostId ??
                          'wol-${DateTime.now().millisecondsSinceEpoch}',
                      displayName: nameCtrl.text.trim().isEmpty ? '离线设备' : nameCtrl.text.trim(),
                      macAddress: parsed.normalized!,
                      broadcastHost: bcast,
                      port: port,
                    );
                    Navigator.of(ctx).pop();

                    final status = await _sendWolMagicBurst(
                      macBytes: parsed.bytes!,
                      normalizedMac: parsed.normalized!,
                      broadcastHost: bcast,
                      port: port,
                    );
                    if (!mounted) return;
                    setState(() {
                      final idx =
                          _savedOfflineDevices.indexWhere((_SavedWolDevice d) => d.id == device.id);
                      final updated = device.copyWith(lastWakeMessage: status);
                      if (idx >= 0) {
                        _savedOfflineDevices[idx] = updated;
                      } else {
                        _savedOfflineDevices.insert(0, updated);
                      }
                      _wolFeedbackBanner = '${updated.displayName}：$status';
                    });
                  },
                ),
              ],
            );
          },
        );
      },
    ).whenComplete(() {
      nameCtrl.dispose();
      macCtrl.dispose();
      bcastCtrl.dispose();
      portCtrl.dispose();
    });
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
                    final code =
                        SessionController.parseDeviceCode9(uri.queryParameters['code'] ?? '');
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
        final wide = MediaQuery.of(context).size.width >= 920;

        return ListView(
          padding: const EdgeInsets.all(24),
          children: <Widget>[
            Row(
              children: <Widget>[
                const Expanded(
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: <Widget>[
                      Text(
                        '设备与直连',
                        style: TextStyle(fontSize: 22, fontWeight: FontWeight.w700),
                      ),
                      SizedBox(height: 4),
                      Text(
                        '局域网自动发现 · 9 位设备码与 6 位动态 PIN 端到端加密直连',
                        style: TextStyle(fontSize: 12, color: Colors.white54),
                      ),
                    ],
                  ),
                ),
                Container(
                  padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 6),
                  decoration: BoxDecoration(
                    color: const Color(0xFF131B2E),
                    borderRadius: BorderRadius.circular(20),
                    border: Border.all(color: const Color(0xFF1E293B)),
                  ),
                  child: Row(
                    mainAxisSize: MainAxisSize.min,
                    children: <Widget>[
                      const Icon(Icons.lan_outlined, size: 15, color: Color(0xFF22D3EE)),
                      const SizedBox(width: 6),
                      Text(
                        '本机 IP: ${widget.controller.localLanIp}',
                        style: const TextStyle(fontSize: 12, fontFamily: 'monospace'),
                      ),
                    ],
                  ),
                ),
                const SizedBox(width: 10),
                FilledButton.tonalIcon(
                  onPressed: () {
                    widget.controller.triggerLanScan();
                    unawaited(widget.controller.refreshLocalDaemonStatus());
                  },
                  icon: const Icon(Icons.radar, size: 17),
                  label: const Text('扫描局域网'),
                ),
              ],
            ),
            const SizedBox(height: 20),
            if (wide)
              Row(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: <Widget>[
                  Expanded(child: _buildLocalDaemonCard(context, status)),
                  const SizedBox(width: 16),
                  Expanded(child: _buildPairingFormCard(context)),
                ],
              )
            else ...<Widget>[
              _buildLocalDaemonCard(context, status),
              const SizedBox(height: 16),
              _buildPairingFormCard(context),
            ],
            const SizedBox(height: 16),
            _buildDiscoveredHostsCard(context, hosts),
            const SizedBox(height: 16),
            _buildSavedOfflineWolCard(context),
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
            const Row(
              children: <Widget>[
                Icon(Icons.radar, color: Colors.lightGreenAccent),
                SizedBox(width: 8),
                Text(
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
                    backgroundColor: host.isOnline ? Colors.teal.shade800 : Colors.blueGrey.shade800,
                    child: Text(host.osTag.substring(0, 1).toUpperCase()),
                  ),
                  title: Text('${host.displayName} (${host.formattedCode})'),
                  subtitle: Text(
                    '${host.address}:${host.port} · ${host.osTag} · '
                    '${host.isOnline ? 'RTT ~${host.rttHintMs.toStringAsFixed(1)} ms' : '离线（支持 WOL 远程开机）'}'
                    '${host.hasIpv6 ? ' · IPv6 Ready' : ''}',
                  ),
                  trailing: host.isOnline
                      ? FilledButton.tonal(
                          onPressed: () => _connectDiscoveredHost(host),
                          child: const Text('连接'),
                        )
                      : OutlinedButton.icon(
                          onPressed: () => _openWolMacDialog(offlineHost: host),
                          icon: const Icon(Icons.power_settings_new, size: 16),
                          label: const Text('WOL 唤醒'),
                        ),
                ),
              ),
          ],
        ),
      ),
    );
  }

  Widget _buildSavedOfflineWolCard(BuildContext context) {
    return Card(
      child: Padding(
        padding: const EdgeInsets.all(16),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: <Widget>[
            Row(
              children: <Widget>[
                const Icon(Icons.power_settings_new, color: Colors.amberAccent),
                const SizedBox(width: 8),
                const Expanded(
                  child: Text(
                    '已保存离线设备 · Wake-on-LAN 远程唤醒 (3 组 102B 魔术包)',
                    style: TextStyle(fontSize: 16, fontWeight: FontWeight.w600),
                  ),
                ),
                OutlinedButton.icon(
                  onPressed: () => _openWolMacDialog(),
                  icon: const Icon(Icons.add_circle_outline, size: 16),
                  label: const Text('录入 MAC'),
                ),
              ],
            ),
            if (_wolFeedbackBanner != null) ...<Widget>[
              const SizedBox(height: 10),
              Container(
                width: double.infinity,
                padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 8),
                decoration: BoxDecoration(
                  color: const Color(0x3322C55E),
                  borderRadius: BorderRadius.circular(8),
                  border: Border.all(color: const Color(0x7722C55E)),
                ),
                child: Row(
                  children: <Widget>[
                    const Icon(Icons.check_circle_outline, size: 16, color: Colors.lightGreenAccent),
                    const SizedBox(width: 8),
                    Expanded(
                      child: Text(
                        _wolFeedbackBanner!,
                        style: const TextStyle(fontSize: 12.5, color: Colors.white),
                      ),
                    ),
                    IconButton(
                      visualDensity: VisualDensity.compact,
                      onPressed: () => setState(() => _wolFeedbackBanner = null),
                      icon: const Icon(Icons.close, size: 16),
                    ),
                  ],
                ),
              ),
            ],
            const SizedBox(height: 10),
            ..._savedOfflineDevices.map(
              (_SavedWolDevice dev) => ListTile(
                contentPadding: EdgeInsets.zero,
                leading: const CircleAvatar(
                  backgroundColor: Color(0xFF1E293B),
                  child: Icon(Icons.computer, color: Colors.amberAccent, size: 18),
                ),
                title: Text(dev.displayName),
                subtitle: Text(
                  'MAC ${dev.macAddress} · 广播 ${dev.broadcastHost}:${dev.port}'
                  '${dev.lastWakeMessage != null ? '\n${dev.lastWakeMessage}' : ''}',
                  style: const TextStyle(fontSize: 12),
                ),
                isThreeLine: dev.lastWakeMessage != null,
                trailing: Wrap(
                  spacing: 6,
                  children: <Widget>[
                    IconButton(
                      tooltip: '编辑 MAC / 广播地址',
                      onPressed: () => _openWolMacDialog(existing: dev),
                      icon: const Icon(Icons.edit, size: 18),
                    ),
                    FilledButton.tonalIcon(
                      onPressed: () => _wakeSavedDevice(dev),
                      icon: const Icon(Icons.bolt, size: 16),
                      label: const Text('WOL 唤醒'),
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
