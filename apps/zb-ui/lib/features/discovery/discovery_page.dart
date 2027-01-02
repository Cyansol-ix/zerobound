import 'dart:async';
import 'dart:io' show Platform;

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../../core/ipc_client.dart';
import '../../core/session_controller.dart';

/// Dedicated "开始协助" (Remote Assist) page focused exclusively on sharing this device's
/// 9-digit assist code / PIN and connecting directly by target IP + port.
///
/// The LAN device card grid lives cleanly on `AllDevicesPage` ("全部设备") so the two pages
/// never duplicate each other.
class DiscoveryPage extends StatefulWidget {
  const DiscoveryPage({
    super.key,
    required this.controller,
    required this.onEnterStream,
    this.onOpenAllDevices,
    this.onOpenSettings,
    this.onOpenAccount,
  });

  final SessionController controller;
  final VoidCallback onEnterStream;
  final VoidCallback? onOpenAllDevices;
  final VoidCallback? onOpenSettings;
  final VoidCallback? onOpenAccount;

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
      setState(() => _formError = '请输入目标设备的 9 位设备码（跨网 P2P）或局域网 IP');
      return;
    }
    final pin = _pinCtrl.text.trim();
    if (pin.isNotEmpty && !SessionController.isValidPin6(pin)) {
      setState(() => _formError = '连接密码需为 6 位数字（同账号或无人值守设备可留空）');
      return;
    }

    // Smart detection: 9-digit device code -> Cloudflare SignalHub + 6-tier P2P punch!
    final code9 = SessionController.parseDeviceCode9(addr);
    if (code9 != null) {
      if (!widget.controller.cloudSignal.account.hasSignalUrl) {
        setState(() => _formError = '使用 9 位设备码跨网打洞前，请先配置 Cloudflare 信令服务地址');
        widget.onOpenAccount?.call();
        return;
      }
      setState(() => _formError = null);
      if (Platform.isMacOS || Platform.isWindows) {
        await widget.controller.launchP2pViewerWindow(
          targetCode9: code9,
          displayName: '设备 $addr',
          pinCode: pin.isEmpty ? null : pin,
        );
      }
      return;
    }

    final port = int.tryParse(_portCtrl.text.trim()) ?? 47990;
    if (port < 1024 || port > 65535) {
      setState(() => _formError = '端口需在 1024 - 65535 之间（默认 47990）');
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

  String _streamPresetSummary(SessionController ctrl) {
    final res = ctrl.followHostResolution
        ? '跟随被控端分辨率'
        : '${ctrl.streamConfig.width}×${ctrl.streamConfig.height}';
    final superStr = ctrl.superScreenEnabled ? ' · 超级屏已开启' : '';
    return '$res · ${ctrl.streamConfig.fps} FPS · 画质 ${ctrl.jpegQuality}%$superStr';
  }

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: widget.controller,
      builder: (BuildContext context, _) {
        final ctrl = widget.controller;
        final status = ctrl.localDaemonStatus;
        final connecting = ctrl.lifecycle == SessionLifecycleState.connecting;
        final onlineCount = ctrl.discoveredHosts.length;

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
                  Tooltip(
                    message: '本机局域网直连地址（点击复制到剪贴板）',
                    child: Material(
                      color: const Color(0xFFF1F5F9),
                      borderRadius: BorderRadius.circular(20),
                      child: InkWell(
                        borderRadius: BorderRadius.circular(20),
                        onTap: () {
                          unawaited(
                            Clipboard.setData(ClipboardData(text: '${ctrl.localLanIp}:47990')),
                          );
                          ScaffoldMessenger.of(context).showSnackBar(
                            SnackBar(
                              content: Text('已复制本机直连地址 ${ctrl.localLanIp}:47990'),
                              duration: const Duration(seconds: 2),
                            ),
                          );
                        },
                        child: Padding(
                          padding: const EdgeInsets.symmetric(horizontal: 11, vertical: 5),
                          child: Row(
                            mainAxisSize: MainAxisSize.min,
                            children: <Widget>[
                              const Icon(
                                Icons.lan_outlined,
                                size: 13,
                                color: Color(0xFF475569),
                              ),
                              const SizedBox(width: 5),
                              Text(
                                '本机 IP: ${ctrl.localLanIp}',
                                style: const TextStyle(
                                  fontSize: 12,
                                  color: Color(0xFF475569),
                                  fontWeight: FontWeight.w500,
                                ),
                              ),
                            ],
                          ),
                        ),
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
                      unawaited(ctrl.refreshAllDevices());
                    },
                    icon: const Icon(Icons.refresh_rounded, size: 15.5),
                    label: const Text('刷新状态', style: TextStyle(fontSize: 12.5)),
                  ),
                ],
              ),
            ),

            // Clean scrollable white canvas focused solely on Remote Assist
            Expanded(
              child: SingleChildScrollView(
                padding: const EdgeInsets.fromLTRB(26, 22, 26, 28),
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: <Widget>[
                    // Core Dual-Column Assist Cards: Local Code + Direct Connect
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

                    const SizedBox(height: 22),

                    // Compact Preset & Quick Jump Strip (replaces duplicated LAN device list)
                    Container(
                      width: double.infinity,
                      padding: const EdgeInsets.symmetric(horizontal: 18, vertical: 15),
                      decoration: BoxDecoration(
                        color: const Color(0xFFF8FAFC),
                        borderRadius: BorderRadius.circular(14),
                        border: Border.all(color: const Color(0xFFE2E8F0)),
                      ),
                      child: Wrap(
                        spacing: 12,
                        runSpacing: 12,
                        crossAxisAlignment: WrapCrossAlignment.center,
                        alignment: WrapAlignment.spaceBetween,
                        children: <Widget>[
                          Row(
                            mainAxisSize: MainAxisSize.min,
                            children: <Widget>[
                              Container(
                                width: 36,
                                height: 36,
                                decoration: BoxDecoration(
                                  color: const Color(0xFFEFF6FF),
                                  borderRadius: BorderRadius.circular(10),
                                ),
                                child: const Icon(
                                  Icons.tune_rounded,
                                  size: 18,
                                  color: Color(0xFF1677FF),
                                ),
                              ),
                              const SizedBox(width: 13),
                              Flexible(
                                child: Column(
                                  crossAxisAlignment: CrossAxisAlignment.start,
                                  mainAxisSize: MainAxisSize.min,
                                  children: <Widget>[
                                    const Text(
                                      '当前远控画质与传输预设',
                                      style: TextStyle(
                                        fontSize: 13,
                                        fontWeight: FontWeight.w700,
                                        color: Color(0xFF0F172A),
                                      ),
                                    ),
                                    const SizedBox(height: 2),
                                    Text(
                                      _streamPresetSummary(ctrl),
                                      style: const TextStyle(
                                        fontSize: 12,
                                        color: Color(0xFF64748B),
                                      ),
                                    ),
                                  ],
                                ),
                              ),
                            ],
                          ),
                          Wrap(
                            spacing: 10,
                            runSpacing: 8,
                            crossAxisAlignment: WrapCrossAlignment.center,
                            children: <Widget>[
                              if (widget.onOpenSettings != null)
                                OutlinedButton(
                                  style: OutlinedButton.styleFrom(
                                    foregroundColor: const Color(0xFF334155),
                                    side: const BorderSide(color: Color(0xFFE2E8F0)),
                                    padding: const EdgeInsets.symmetric(
                                      horizontal: 13,
                                      vertical: 9,
                                    ),
                                    shape: RoundedRectangleBorder(
                                      borderRadius: BorderRadius.circular(9),
                                    ),
                                  ),
                                  onPressed: widget.onOpenSettings,
                                  child: const Text('调整画质', style: TextStyle(fontSize: 12.5)),
                                ),
                              if (widget.onOpenAllDevices != null)
                                TextButton.icon(
                                  style: TextButton.styleFrom(
                                    foregroundColor: const Color(0xFF1677FF),
                                    padding: const EdgeInsets.symmetric(
                                      horizontal: 12,
                                      vertical: 9,
                                    ),
                                  ),
                                  onPressed: widget.onOpenAllDevices,
                                  icon: const Icon(Icons.grid_view_rounded, size: 15.5),
                                  label: Text(
                                    onlineCount > 0 ? '查看 $onlineCount 台局域网设备' : '前往全部设备',
                                    style: const TextStyle(fontSize: 12.5),
                                  ),
                                ),
                            ],
                          ),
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
    DaemonStatusSnapshot? status,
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
                  unawaited(
                    Clipboard.setData(
                      ClipboardData(
                        text: 'IP: ${ctrl.localLanIp} | 设备码: $codeText | 密码: $pinText',
                      ),
                    ),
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
            '输入 9 位设备码可跨网 P2P 打洞直连，或输入局域网 IP 秒连（无人值守密码可留空）',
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
                    labelText: '9 位设备码 或 目标 IP 地址',
                    hintText: '如 285 469 831 或 10.104.43.176',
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
                  onPressed: connecting ? null : () => unawaited(_connectDirect()),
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
}
