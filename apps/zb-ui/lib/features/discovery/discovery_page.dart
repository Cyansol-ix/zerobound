import 'dart:async';
import 'dart:io' show Platform;

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../../core/session_controller.dart';

/// Clean UU Remote-inspired light discovery & remote-assist page.
///
/// Unattended LAN access is enabled by default on the local daemon; no redundant
/// HostConfig toggle clutter is shown.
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
  final TextEditingController _addrCtrl = TextEditingController();
  final TextEditingController _portCtrl = TextEditingController(text: '47990');
  final TextEditingController _pinCtrl = TextEditingController();
  String? _formError;

  @override
  void initState() {
    super.initState();
    unawaited(widget.controller.refreshLocalDaemonStatus());
  }

  @override
  void dispose() {
    _addrCtrl.dispose();
    _portCtrl.dispose();
    _pinCtrl.dispose();
    super.dispose();
  }

  Future<void> _connectDirect() async {
    final addr = _addrCtrl.text.trim();
    if (addr.isEmpty) {
      setState(() => _formError = '请输入目标设备的局域网 IP 地址');
      return;
    }
    final port = int.tryParse(_portCtrl.text.trim()) ?? 47990;
    if (port < 1024 || port > 65535) {
      setState(() => _formError = '端口需在 1024 - 65535 之间（默认 47990）');
      return;
    }
    final pin = _pinCtrl.text.trim();
    if (pin.isNotEmpty && !SessionController.isValidPin6(pin)) {
      setState(() => _formError = '连接密码需为 6 位数字（无人值守设备可留空）');
      return;
    }

    setState(() => _formError = null);
    if (Platform.isMacOS || Platform.isWindows) {
      await widget.controller.launchViewerWindow(
        hostAddr: addr,
        port: port,
        displayName: addr,
        pinCode: pin.isEmpty ? null : pin,
      );
      return;
    }
    final cfg = widget.controller.streamConfig.copyWith(
      hostId: 'direct-$addr',
      targetAddr: addr,
      port: port,
    );
    final ok = await widget.controller.connectToHost(
      config: cfg,
      pinCode: pin.isEmpty ? null : pin,
    );
    if (ok && mounted) {
      widget.onEnterStream();
    }
  }

  Future<void> _connectDiscoveredHost(DiscoveredHost host) async {
    setState(() => _formError = null);
    final pin = _pinCtrl.text.trim();
    if (Platform.isMacOS || Platform.isWindows) {
      await widget.controller.launchViewerWindow(
        hostAddr: host.address,
        port: host.port,
        displayName: host.displayName,
        pinCode: pin.isEmpty ? null : pin,
      );
      return;
    }
    final cfg = widget.controller.streamConfig.copyWith(
      hostId: host.hostId,
      targetAddr: host.address,
      port: host.port,
    );
    final ok = await widget.controller.connectToHost(
      config: cfg,
      pinCode: pin.isEmpty ? null : pin,
    );
    if (ok && mounted) {
      widget.onEnterStream();
    }
  }

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: widget.controller,
      builder: (BuildContext context, _) {
        final ctrl = widget.controller;
        final status = ctrl.localDaemonStatus;
        final connecting = ctrl.lifecycle == SessionLifecycleState.connecting;
        final hosts = ctrl.discoveredHosts;

        return Column(
          children: <Widget>[
            // Seamless white top header (empty middle spacer drags & double-click zooms on macOS)
            Container(
              height: 54,
              padding: const EdgeInsets.symmetric(horizontal: 26),
              decoration: const BoxDecoration(
                color: Colors.white,
                border: Border(bottom: BorderSide(color: Color(0xFFF1F5F9))),
              ),
              child: Row(
                children: <Widget>[
                  const Text(
                    '远程协助',
                    style: TextStyle(
                      fontSize: 15.5,
                      fontWeight: FontWeight.w700,
                      color: Color(0xFF0F172A),
                    ),
                  ),
                  const SizedBox(width: 12),
                  Container(
                    padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 3.5),
                    decoration: BoxDecoration(
                      color: const Color(0xFFF1F5F9),
                      borderRadius: BorderRadius.circular(20),
                    ),
                    child: Text(
                      '本机 IP: ${ctrl.localLanIp}',
                      style: const TextStyle(
                        fontSize: 12,
                        color: Color(0xFF475569),
                        fontWeight: FontWeight.w500,
                      ),
                    ),
                  ),
                  Expanded(
                    child: Platform.isMacOS
                        ? GestureDetector(
                            behavior: HitTestBehavior.translucent,
                            onPanStart: (DragStartDetails _) => ctrl.startMacWindowDrag(),
                            onDoubleTap: ctrl.toggleMacWindowZoom,
                            child: const SizedBox.expand(),
                          )
                        : const SizedBox.shrink(),
                  ),
                  OutlinedButton.icon(
                    style: OutlinedButton.styleFrom(
                      foregroundColor: const Color(0xFF1E293B),
                      backgroundColor: const Color(0xFFFAFBFC),
                      side: const BorderSide(color: Color(0xFFE2E8F0)),
                      padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 9),
                      shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(20)),
                    ),
                    onPressed: () {
                      ctrl.triggerLanScan();
                      unawaited(ctrl.refreshLocalDaemonStatus());
                      unawaited(ctrl.refreshMacPermissions());
                      ctrl.refreshWinSuperScreenStatus();
                    },
                    icon: const Icon(Icons.refresh_rounded, size: 15.5),
                    label: const Text('刷新设备', style: TextStyle(fontSize: 12.5)),
                  ),
                ],
              ),
            ),

            // Clean scrollable white canvas
            Expanded(
              child: SingleChildScrollView(
                padding: const EdgeInsets.fromLTRB(26, 22, 26, 28),
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: <Widget>[
                    // Top Row: Local Device Card + Direct Connect Card
                    LayoutBuilder(
                      builder: (BuildContext ctx, BoxConstraints box) {
                        final sideBySide = box.maxWidth >= 680;
                        final localCard = _buildLocalDeviceCard(context, ctrl, status);
                        final connectCard = _buildDirectConnectCard(ctrl, connecting);
                        if (sideBySide) {
                          return Row(
                            crossAxisAlignment: CrossAxisAlignment.start,
                            children: <Widget>[
                              Expanded(flex: 5, child: localCard),
                              const SizedBox(width: 18),
                              Expanded(flex: 6, child: connectCard),
                            ],
                          );
                        }
                        return Column(
                          children: <Widget>[
                            localCard,
                            const SizedBox(height: 16),
                            connectCard,
                          ],
                        );
                      },
                    ),

                    const SizedBox(height: 26),

                    // LAN Online Devices Header
                    Row(
                      children: <Widget>[
                        const Text(
                          '局域网在线设备',
                          style: TextStyle(
                            fontSize: 14.5,
                            fontWeight: FontWeight.w700,
                            color: Color(0xFF0F172A),
                          ),
                        ),
                        const SizedBox(width: 8),
                        Container(
                          padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 2),
                          decoration: BoxDecoration(
                            color: const Color(0xFFEFF6FF),
                            borderRadius: BorderRadius.circular(10),
                          ),
                          child: Text(
                            '${hosts.length} 台',
                            style: const TextStyle(
                              fontSize: 11.5,
                              fontWeight: FontWeight.w600,
                              color: Color(0xFF1677FF),
                            ),
                          ),
                        ),
                      ],
                    ),
                    const SizedBox(height: 12),

                    if (hosts.isEmpty)
                      Container(
                        width: double.infinity,
                        padding: const EdgeInsets.symmetric(vertical: 34, horizontal: 20),
                        decoration: BoxDecoration(
                          color: const Color(0xFFF8FAFC),
                          borderRadius: BorderRadius.circular(14),
                          border: Border.all(color: const Color(0xFFE2E8F0)),
                        ),
                        child: Column(
                          children: <Widget>[
                            Icon(Icons.radar_rounded, size: 32, color: Colors.blue.shade300),
                            const SizedBox(height: 10),
                            const Text(
                              '正在自动发现同一局域网下的 ZeroBound 设备',
                              style: TextStyle(
                                fontSize: 13.5,
                                fontWeight: FontWeight.w600,
                                color: Color(0xFF334155),
                              ),
                            ),
                            const SizedBox(height: 4),
                            const Text(
                              '请在另一台电脑上打开 ZeroBound，或在上方输入目标 IP 直接连接',
                              style: TextStyle(fontSize: 12, color: Color(0xFF64748B)),
                            ),
                          ],
                        ),
                      )
                    else
                      Container(
                        decoration: BoxDecoration(
                          color: Colors.white,
                          borderRadius: BorderRadius.circular(14),
                          border: Border.all(color: const Color(0xFFE2E8F0)),
                        ),
                        child: Column(
                          children: <Widget>[
                            for (int i = 0; i < hosts.length; i++) ...<Widget>[
                              _buildLanDeviceRow(hosts[i], connecting),
                              if (i < hosts.length - 1)
                                const Divider(
                                  height: 1,
                                  indent: 18,
                                  endIndent: 18,
                                  color: Color(0xFFF1F5F9),
                                ),
                            ],
                          ],
                        ),
                      ),
                  ],
                ),
              ),
            ),
          ],
        );
      },
    );
  }

  Widget _buildLocalDeviceCard(
    BuildContext context,
    SessionController ctrl,
    dynamic status,
  ) {
    final codeText = status?.formattedDeviceCode ?? '--- --- ---';
    final pinText = status?.currentPin ?? '------';
    final ready = ctrl.daemonConnected;

    return Container(
      padding: const EdgeInsets.all(20),
      decoration: BoxDecoration(
        color: Colors.white,
        borderRadius: BorderRadius.circular(14),
        border: Border.all(color: const Color(0xFFE2E8F0)),
        boxShadow: const <BoxShadow>[
          BoxShadow(color: Color(0x080F172A), blurRadius: 12, offset: Offset(0, 3)),
        ],
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: <Widget>[
          Row(
            children: <Widget>[
              const Text(
                '此设备',
                style: TextStyle(
                  fontSize: 15,
                  fontWeight: FontWeight.w700,
                  color: Color(0xFF0F172A),
                ),
              ),
              const SizedBox(width: 8),
              Container(
                padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 2),
                decoration: BoxDecoration(
                  color: ready ? const Color(0xFFDCFCE7) : const Color(0xFFFEF3C7),
                  borderRadius: BorderRadius.circular(12),
                ),
                child: Row(
                  mainAxisSize: MainAxisSize.min,
                  children: <Widget>[
                    Icon(
                      Icons.circle,
                      size: 7,
                      color: ready ? const Color(0xFF16A34A) : const Color(0xFFD97706),
                    ),
                    const SizedBox(width: 4),
                    Text(
                      ready ? '可被连接 · 无人值守' : '等待本地服务',
                      style: TextStyle(
                        fontSize: 11,
                        fontWeight: FontWeight.w600,
                        color: ready ? const Color(0xFF15803D) : const Color(0xFFB45309),
                      ),
                    ),
                  ],
                ),
              ),
              const Spacer(),
              IconButton(
                tooltip: '复制本机信息',
                visualDensity: VisualDensity.compact,
                icon: const Icon(Icons.copy_rounded, size: 17, color: Color(0xFF64748B)),
                onPressed: () {
                  Clipboard.setData(
                    ClipboardData(text: 'IP: ${ctrl.localLanIp} | 设备码: $codeText | 密码: $pinText'),
                  );
                  ScaffoldMessenger.of(context).showSnackBar(
                    const SnackBar(content: Text('已复制本机 IP、设备码与密码')),
                  );
                },
              ),
            ],
          ),
          const SizedBox(height: 18),
          const Text('本机设备码', style: TextStyle(fontSize: 12, color: Color(0xFF64748B))),
          const SizedBox(height: 4),
          SelectableText(
            codeText,
            style: const TextStyle(
              fontSize: 24,
              fontWeight: FontWeight.w700,
              letterSpacing: 1.5,
              color: Color(0xFF0F172A),
            ),
          ),
          const SizedBox(height: 14),
          Row(
            children: <Widget>[
              Expanded(
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: <Widget>[
                    const Text('临时密码', style: TextStyle(fontSize: 12, color: Color(0xFF64748B))),
                    const SizedBox(height: 3),
                    SelectableText(
                      pinText,
                      style: const TextStyle(
                        fontSize: 18,
                        fontWeight: FontWeight.w700,
                        letterSpacing: 2.2,
                        color: Color(0xFF1677FF),
                      ),
                    ),
                  ],
                ),
              ),
              Expanded(
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: <Widget>[
                    const Text('局域网地址', style: TextStyle(fontSize: 12, color: Color(0xFF64748B))),
                    const SizedBox(height: 3),
                    SelectableText(
                      '${ctrl.localLanIp}:47990',
                      style: const TextStyle(
                        fontSize: 13.5,
                        fontWeight: FontWeight.w600,
                        color: Color(0xFF334155),
                      ),
                    ),
                  ],
                ),
              ),
            ],
          ),
          if (Platform.isMacOS) ...<Widget>[
            const SizedBox(height: 14),
            const Divider(height: 1, color: Color(0xFFF1F5F9)),
            const SizedBox(height: 12),
            Wrap(
              spacing: 8,
              runSpacing: 8,
              children: <Widget>[
                _buildPermissionChip(
                  label: '录屏权限',
                  granted: ctrl.macScreenRecordingGranted,
                  onTap: () => unawaited(ctrl.requestMacScreenRecording()),
                ),
                _buildPermissionChip(
                  label: '鼠标控制',
                  granted: ctrl.macAccessibilityGranted,
                  onTap: () => unawaited(ctrl.requestMacAccessibility()),
                ),
              ],
            ),
          ],
          if (Platform.isWindows) ...<Widget>[
            const SizedBox(height: 14),
            const Divider(height: 1, color: Color(0xFFF1F5F9)),
            const SizedBox(height: 12),
            Wrap(
              spacing: 8,
              runSpacing: 8,
              children: <Widget>[
                _buildPermissionChip(
                  label: '超级屏驱动',
                  granted: ctrl.winSuperScreenDriverInstalled,
                  ungrantedSuffix: '未安装（一键安装）',
                  onTap: () => unawaited(ctrl.installWinSuperScreenDriver()),
                ),
              ],
            ),
          ],
        ],
      ),
    );
  }

  Widget _buildPermissionChip({
    required String label,
    required bool granted,
    String ungrantedSuffix = '未授权（点击授权）',
    required VoidCallback onTap,
  }) {
    return InkWell(
      borderRadius: BorderRadius.circular(8),
      onTap: granted ? null : onTap,
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 5),
        decoration: BoxDecoration(
          color: granted ? const Color(0xFFF0FDF4) : const Color(0xFFFFFBEB),
          borderRadius: BorderRadius.circular(8),
          border: Border.all(
            color: granted ? const Color(0xFFBBF7D0) : const Color(0xFFFDE68A),
          ),
        ),
        child: Row(
          mainAxisSize: MainAxisSize.min,
          children: <Widget>[
            Icon(
              granted ? Icons.check_circle_rounded : Icons.warning_amber_rounded,
              size: 14,
              color: granted ? const Color(0xFF16A34A) : const Color(0xFFD97706),
            ),
            const SizedBox(width: 5),
            Text(
              granted ? '$label · 已就绪' : '$label · $ungrantedSuffix',
              style: TextStyle(
                fontSize: 11.5,
                fontWeight: FontWeight.w600,
                color: granted ? const Color(0xFF15803D) : const Color(0xFFB45309),
              ),
            ),
          ],
        ),
      ),
    );
  }

  Widget _buildDirectConnectCard(SessionController ctrl, bool connecting) {
    final errMsg = _formError ?? ctrl.lastError;
    return Container(
      padding: const EdgeInsets.all(20),
      decoration: BoxDecoration(
        color: Colors.white,
        borderRadius: BorderRadius.circular(14),
        border: Border.all(color: const Color(0xFFE2E8F0)),
        boxShadow: const <BoxShadow>[
          BoxShadow(color: Color(0x080F172A), blurRadius: 12, offset: Offset(0, 3)),
        ],
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: <Widget>[
          const Text(
            '连接远程设备',
            style: TextStyle(
              fontSize: 15,
              fontWeight: FontWeight.w700,
              color: Color(0xFF0F172A),
            ),
          ),
          const SizedBox(height: 4),
          const Text(
            '输入对方局域网 IP 即可直连（已默认开启无人值守，密码可留空）',
            style: TextStyle(fontSize: 12, color: Color(0xFF64748B)),
          ),
          const SizedBox(height: 16),
          Row(
            children: <Widget>[
              Expanded(
                flex: 3,
                child: TextField(
                  controller: _addrCtrl,
                  decoration: const InputDecoration(
                    labelText: '目标 IP 地址',
                    hintText: '例如 192.168.1.100',
                    isDense: true,
                  ),
                  onSubmitted: (_) => unawaited(_connectDirect()),
                ),
              ),
              const SizedBox(width: 10),
              Expanded(
                flex: 1,
                child: TextField(
                  controller: _portCtrl,
                  keyboardType: TextInputType.number,
                  decoration: const InputDecoration(
                    labelText: '端口',
                    isDense: true,
                  ),
                ),
              ),
            ],
          ),
          const SizedBox(height: 12),
          Row(
            children: <Widget>[
              Expanded(
                child: TextField(
                  controller: _pinCtrl,
                  keyboardType: TextInputType.number,
                  decoration: const InputDecoration(
                    labelText: '6 位密码（可选）',
                    hintText: '无人值守可不填',
                    isDense: true,
                  ),
                  onSubmitted: (_) => unawaited(_connectDirect()),
                ),
              ),
              const SizedBox(width: 12),
              SizedBox(
                height: 42,
                child: FilledButton.icon(
                  style: FilledButton.styleFrom(
                    backgroundColor: const Color(0xFF1677FF),
                    foregroundColor: Colors.white,
                    padding: const EdgeInsets.symmetric(horizontal: 20),
                    shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(10)),
                  ),
                  onPressed: connecting ? null : _connectDirect,
                  icon: connecting
                      ? const SizedBox(
                          width: 15,
                          height: 15,
                          child: CircularProgressIndicator(strokeWidth: 2, color: Colors.white),
                        )
                      : const Icon(Icons.arrow_forward_rounded, size: 17),
                  label: Text(connecting ? '连接中...' : '连接桌面'),
                ),
              ),
            ],
          ),
          if (errMsg != null) ...<Widget>[
            const SizedBox(height: 10),
            Text(
              errMsg,
              style: const TextStyle(fontSize: 12, color: Color(0xFFDC2626)),
            ),
          ],
        ],
      ),
    );
  }

  Widget _buildLanDeviceRow(DiscoveredHost host, bool connecting) {
    final isMac = host.osTag.toLowerCase().contains('mac');
    return Padding(
      padding: const EdgeInsets.symmetric(horizontal: 18, vertical: 13),
      child: Row(
        children: <Widget>[
          Container(
            width: 36,
            height: 36,
            decoration: BoxDecoration(
              color: isMac ? const Color(0xFFF1F5F9) : const Color(0xFFEFF6FF),
              borderRadius: BorderRadius.circular(9),
            ),
            child: Icon(
              isMac ? Icons.laptop_mac_rounded : Icons.window_rounded,
              size: 19,
              color: isMac ? const Color(0xFF475569) : const Color(0xFF1677FF),
            ),
          ),
          const SizedBox(width: 14),
          Expanded(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: <Widget>[
                Row(
                  children: <Widget>[
                    Text(
                      host.displayName,
                      style: const TextStyle(
                        fontSize: 14,
                        fontWeight: FontWeight.w600,
                        color: Color(0xFF0F172A),
                      ),
                    ),
                    const SizedBox(width: 8),
                    Container(
                      width: 7,
                      height: 7,
                      decoration: const BoxDecoration(
                        color: Color(0xFF22C55E),
                        shape: BoxShape.circle,
                      ),
                    ),
                    const SizedBox(width: 4),
                    const Text(
                      '在线',
                      style: TextStyle(fontSize: 11.5, color: Color(0xFF16A34A)),
                    ),
                  ],
                ),
                const SizedBox(height: 2),
                Text(
                  '${host.address}:${host.port} · ${host.osTag}',
                  style: const TextStyle(fontSize: 12, color: Color(0xFF64748B)),
                ),
              ],
            ),
          ),
          FilledButton(
            style: FilledButton.styleFrom(
              backgroundColor: const Color(0xFF1677FF),
              foregroundColor: Colors.white,
              padding: const EdgeInsets.symmetric(horizontal: 18, vertical: 10),
              shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(8)),
            ),
            onPressed: connecting ? null : () => unawaited(_connectDiscoveredHost(host)),
            child: const Text('进入桌面', style: TextStyle(fontSize: 13)),
          ),
        ],
      ),
    );
  }
}
