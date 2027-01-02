import 'dart:async';
import 'dart:io' show Platform;

import 'package:flutter/material.dart';

import '../../core/device_platform.dart';
import '../../core/session_controller.dart';
import '../mobile/mobile_shell_page.dart';

/// Dedicated "全部设备" (All Devices Hub) page displaying a compact local readiness strip
/// and a clean visual card grid of discovered LAN hosts, completely distinct from the
/// "开始协助" (Remote Assist) peer-code & manual IP connection page.
class AllDevicesPage extends StatelessWidget {
  const AllDevicesPage({
    super.key,
    required this.controller,
    required this.onConnectHost,
    required this.onWatchHost,
    required this.onInspectHost,
    required this.onOpenRemoteAssist,
    required this.onOpenSettings,
    this.onOpenAccount,
  });

  final SessionController controller;
  final Future<void> Function(DiscoveredHost host) onConnectHost;
  final Future<void> Function(DiscoveredHost host) onWatchHost;
  final void Function(DiscoveredHost host) onInspectHost;
  final VoidCallback onOpenRemoteAssist;
  final VoidCallback onOpenSettings;
  final VoidCallback? onOpenAccount;

  String _presetLabel(SessionController ctrl) {
    final res = ctrl.followHostResolution
        ? '跟随被控端'
        : '${ctrl.streamConfig.width}×${ctrl.streamConfig.height}';
    final superTag = ctrl.superScreenEnabled ? ' · 超级屏' : '';
    return '$res · ${ctrl.streamConfig.fps} FPS$superTag';
  }

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: controller,
      builder: (BuildContext context, _) {
        final ctrl = controller;
        final hosts = ctrl.discoveredHosts;
        final onlineLanCount =
            hosts.where((DiscoveredHost h) => h.isOnline && !h.isCloudPeer).length;
        final onlineWanCount =
            hosts.where((DiscoveredHost h) => h.isOnline && h.isCloudPeer).length;
        final offlineCount = hosts.where((DiscoveredHost h) => !h.isOnline).length;
        final onlineCount = onlineLanCount + onlineWanCount;
        final connecting = ctrl.lifecycle == SessionLifecycleState.connecting;
        final ready = ctrl.daemonConnected;

        return Column(
          children: <Widget>[
            // Seamless white top header (empty middle area drags & double-click zooms on macOS)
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
                    '全部设备',
                    style: TextStyle(
                      fontSize: 15.5,
                      fontWeight: FontWeight.w700,
                      color: Color(0xFF0F172A),
                    ),
                  ),
                  const SizedBox(width: 12),
                  Tooltip(
                    message:
                        '绿点 LAN 局域网直连：$onlineLanCount 台 · 蓝点公网 P2P：$onlineWanCount 台 · 灰点离线：$offlineCount 台',
                    child: Container(
                      padding: const EdgeInsets.symmetric(horizontal: 11, vertical: 4.5),
                      decoration: BoxDecoration(
                        color: onlineCount > 0
                            ? const Color(0xFFECFDF5)
                            : const Color(0xFFF1F5F9),
                        borderRadius: BorderRadius.circular(20),
                        border: Border.all(
                          color: onlineCount > 0
                              ? const Color(0xFFA7F3D0)
                              : const Color(0xFFE2E8F0),
                        ),
                      ),
                      child: Row(
                        mainAxisSize: MainAxisSize.min,
                        children: <Widget>[
                          Container(
                            width: 6.5,
                            height: 6.5,
                            decoration: BoxDecoration(
                              color: onlineCount > 0
                                  ? const Color(0xFF16A34A)
                                  : const Color(0xFF94A3B8),
                              shape: BoxShape.circle,
                            ),
                          ),
                          const SizedBox(width: 6),
                          Text(
                            '在线 $onlineCount 台',
                            style: TextStyle(
                              fontSize: 11.5,
                              fontWeight: FontWeight.w600,
                              color: onlineCount > 0
                                  ? const Color(0xFF15803D)
                                  : const Color(0xFF64748B),
                            ),
                          ),
                        ],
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
                    label: const Text('刷新设备', style: TextStyle(fontSize: 12.5)),
                  ),
                ],
              ),
            ),

            // Scrollable Device Hub Body
            Expanded(
              child: SingleChildScrollView(
                padding: const EdgeInsets.fromLTRB(26, 20, 26, 28),
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: <Widget>[
                    // Compact Local Machine Readiness Strip (responsive Wrap avoids narrow overflow)
                    Container(
                      width: double.infinity,
                      padding: const EdgeInsets.symmetric(horizontal: 16, vertical: 13),
                      decoration: BoxDecoration(
                        color: const Color(0xFFF8FAFC),
                        borderRadius: BorderRadius.circular(14),
                        border: Border.all(color: const Color(0xFFE2E8F0)),
                      ),
                      child: Wrap(
                        spacing: 12,
                        runSpacing: 10,
                        crossAxisAlignment: WrapCrossAlignment.center,
                        alignment: WrapAlignment.spaceBetween,
                        children: <Widget>[
                          Row(
                            mainAxisSize: MainAxisSize.min,
                            children: <Widget>[
                              Container(
                                width: 9,
                                height: 9,
                                decoration: BoxDecoration(
                                  color: ctrl.daemonConnected
                                      ? const Color(0xFF22C55E)
                                      : const Color(0xFFF59E0B),
                                  shape: BoxShape.circle,
                                ),
                              ),
                              const SizedBox(width: 11),
                              Column(
                                crossAxisAlignment: CrossAxisAlignment.start,
                                mainAxisSize: MainAxisSize.min,
                                children: <Widget>[
                                  Row(
                                    mainAxisSize: MainAxisSize.min,
                                    children: <Widget>[
                                      ConstrainedBox(
                                        constraints: const BoxConstraints(maxWidth: 220),
                                        child: Text(
                                          Platform.localHostname,
                                          maxLines: 1,
                                          overflow: TextOverflow.ellipsis,
                                          style: const TextStyle(
                                            fontSize: 13.5,
                                            fontWeight: FontWeight.w700,
                                            color: Color(0xFF0F172A),
                                          ),
                                        ),
                                      ),
                                      const SizedBox(width: 7),
                                      Container(
                                        padding: const EdgeInsets.symmetric(
                                          horizontal: 7,
                                          vertical: 1.5,
                                        ),
                                        decoration: BoxDecoration(
                                          color: const Color(0xFFEFF6FF),
                                          borderRadius: BorderRadius.circular(6),
                                        ),
                                        child: const Text(
                                          '本机',
                                          style: TextStyle(
                                            fontSize: 10.5,
                                            fontWeight: FontWeight.w600,
                                            color: Color(0xFF1677FF),
                                          ),
                                        ),
                                      ),
                                    ],
                                  ),
                                  const SizedBox(height: 2),
                                  Text(
                                    '${ctrl.localLanIp}:47990 · ${ready ? '可被连接 · 无人值守' : '守护进程待机'}',
                                    style: const TextStyle(
                                      fontSize: 12,
                                      color: Color(0xFF64748B),
                                    ),
                                  ),
                                ],
                              ),
                            ],
                          ),
                          Wrap(
                            spacing: 6,
                            runSpacing: 6,
                            crossAxisAlignment: WrapCrossAlignment.center,
                            children: <Widget>[
                              if (Platform.isMacOS) ...<Widget>[
                                _CompactStatusChip(
                                  label: '录屏',
                                  ok: ctrl.macScreenRecordingGranted,
                                  onTap: () => unawaited(ctrl.requestMacScreenRecording()),
                                ),
                                _CompactStatusChip(
                                  label: '鼠标',
                                  ok: ctrl.macAccessibilityGranted,
                                  onTap: () => unawaited(ctrl.requestMacAccessibility()),
                                ),
                              ] else if (Platform.isWindows) ...<Widget>[
                                _CompactStatusChip(
                                  label: '超级屏',
                                  ok: ctrl.winSuperScreenDriverInstalled,
                                  missingSuffix: '未安装',
                                  onTap: () => unawaited(ctrl.installWinSuperScreenDriver()),
                                ),
                              ],
                              TextButton.icon(
                                style: TextButton.styleFrom(
                                  foregroundColor: const Color(0xFF1677FF),
                                  padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 8),
                                ),
                                onPressed: onOpenRemoteAssist,
                                icon: const Icon(Icons.qr_code_2_rounded, size: 16),
                                label: const Text(
                                  '协助码 / IP 直连',
                                  style: TextStyle(fontSize: 12.5),
                                ),
                              ),
                            ],
                          ),
                        ],
                      ),
                    ),

                    const SizedBox(height: 22),

                    // Section header + clickable streaming preset badge
                    Row(
                      children: <Widget>[
                        const Text(
                          '我的可控制设备',
                          style: TextStyle(
                            fontSize: 14.5,
                            fontWeight: FontWeight.w700,
                            color: Color(0xFF0F172A),
                          ),
                        ),
                        const Spacer(),
                        InkWell(
                          borderRadius: BorderRadius.circular(16),
                          onTap: onOpenSettings,
                          child: Container(
                            padding: const EdgeInsets.symmetric(horizontal: 11, vertical: 4.5),
                            decoration: BoxDecoration(
                              color: const Color(0xFFF1F5F9),
                              borderRadius: BorderRadius.circular(16),
                            ),
                            child: Row(
                              mainAxisSize: MainAxisSize.min,
                              children: <Widget>[
                                const Icon(
                                  Icons.tune_rounded,
                                  size: 13.5,
                                  color: Color(0xFF475569),
                                ),
                                const SizedBox(width: 5),
                                Text(
                                  '画质预设: ${_presetLabel(ctrl)}',
                                  style: const TextStyle(
                                    fontSize: 11.5,
                                    fontWeight: FontWeight.w500,
                                    color: Color(0xFF475569),
                                  ),
                                ),
                              ],
                            ),
                          ),
                        ),
                      ],
                    ),
                    const SizedBox(height: 14),

                    if (hosts.isEmpty)
                      _buildEmptyState(ctrl)
                    else
                      LayoutBuilder(
                        builder: (BuildContext ctx, BoxConstraints box) {
                          final cols = box.maxWidth >= 1020
                              ? 3
                              : (box.maxWidth >= 560 ? 2 : 1);
                          const spacing = 16.0;
                          final cardWidth = (box.maxWidth - spacing * (cols - 1)) / cols;
                          return Wrap(
                            spacing: spacing,
                            runSpacing: spacing,
                            children: <Widget>[
                              for (final host in hosts)
                                SizedBox(
                                  width: cardWidth,
                                  child: _DeviceGridCard(
                                    controller: ctrl,
                                    host: host,
                                    connecting: connecting,
                                    onConnect: () => unawaited(onConnectHost(host)),
                                    onWatchOnly: () => unawaited(onWatchHost(host)),
                                    onInspect: () => onInspectHost(host),
                                  ),
                                ),
                            ],
                          );
                        },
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

  Widget _buildEmptyState(SessionController ctrl) {
    return Container(
      width: double.infinity,
      padding: const EdgeInsets.symmetric(vertical: 48, horizontal: 24),
      decoration: BoxDecoration(
        color: const Color(0xFFF8FAFC),
        borderRadius: BorderRadius.circular(16),
        border: Border.all(color: const Color(0xFFE2E8F0)),
      ),
      child: Column(
        children: <Widget>[
          Container(
            width: 54,
            height: 54,
            decoration: BoxDecoration(
              color: const Color(0xFFEFF6FF),
              borderRadius: BorderRadius.circular(16),
            ),
            child: const Icon(Icons.radar_rounded, size: 28, color: Color(0xFF1677FF)),
          ),
          const SizedBox(height: 14),
          const Text(
            '暂未发现同一局域网下的在线设备',
            style: TextStyle(
              fontSize: 15,
              fontWeight: FontWeight.w700,
              color: Color(0xFF1E293B),
            ),
          ),
          const SizedBox(height: 6),
          const Text(
            '请确保另一台电脑已打开 ZeroBound 并连接同一网络，或切换到「开始协助」手动输入 IP 直连。',
            textAlign: TextAlign.center,
            style: TextStyle(fontSize: 12.5, color: Color(0xFF64748B)),
          ),
          const SizedBox(height: 20),
          Wrap(
            spacing: 10,
            runSpacing: 10,
            alignment: WrapAlignment.center,
            children: <Widget>[
              OutlinedButton.icon(
                onPressed: () {
                  unawaited(ctrl.refreshAllDevices());
                },
                icon: const Icon(Icons.refresh_rounded, size: 16),
                label: const Text('重新扫描'),
              ),
              if (onOpenAccount != null && !ctrl.cloudSignal.account.isSignedIn)
                OutlinedButton.icon(
                  onPressed: onOpenAccount,
                  icon: const Icon(Icons.cloud_outlined, size: 16),
                  label: const Text('登录同账号跨网同步'),
                ),
              FilledButton.icon(
                style: FilledButton.styleFrom(
                  backgroundColor: const Color(0xFF1677FF),
                  foregroundColor: Colors.white,
                ),
                onPressed: onOpenRemoteAssist,
                icon: const Icon(Icons.cast_connected_rounded, size: 16),
                label: const Text('前往开始协助'),
              ),
            ],
          ),
        ],
      ),
    );
  }
}

class _DeviceGridCard extends StatelessWidget {
  const _DeviceGridCard({
    required this.controller,
    required this.host,
    required this.connecting,
    required this.onConnect,
    required this.onWatchOnly,
    required this.onInspect,
  });

  final SessionController controller;
  final DiscoveredHost host;
  final bool connecting;
  final VoidCallback onConnect;
  final VoidCallback onWatchOnly;
  final VoidCallback onInspect;

  @override
  Widget build(BuildContext context) {
    final platformInfo = devicePlatformInfoFor(host.osTag, deviceName: host.displayName);
    final guide = hostConnectionGuideFor(
      isOnline: host.isOnline,
      isCloudPeer: host.isCloudPeer,
    );
    final isMobileClientOnly = isNonControllableMobileHost(host, controller);
    final note = controller.deviceNoteForHost(host);
    final title = note ?? host.displayName;
    final rttMs = controller.effectiveRttMsForHost(host);
    final rttLabel = formatHostLatencyLabel(isOnline: host.isOnline, rttHintMs: rttMs);

    return Container(
      decoration: BoxDecoration(
        color: Colors.white,
        borderRadius: BorderRadius.circular(14),
        border: Border.all(color: const Color(0xFFE2E8F0)),
        boxShadow: const <BoxShadow>[
          BoxShadow(color: Color(0x0A0F172A), blurRadius: 14, offset: Offset(0, 4)),
        ],
      ),
      clipBehavior: Clip.antiAlias,
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: <Widget>[
          // Visual Desktop/Device Preview Header
          InkWell(
            onTap: (connecting || !host.isOnline || isMobileClientOnly) ? onInspect : onConnect,
            child: Container(
              height: 118,
              width: double.infinity,
              decoration: BoxDecoration(
                gradient: LinearGradient(
                  begin: Alignment.topLeft,
                  end: Alignment.bottomRight,
                  colors: platformInfo.heroGradient,
                ),
              ),
              child: Stack(
                children: <Widget>[
                  Positioned.fill(
                    child: DecoratedBox(
                      decoration: BoxDecoration(
                        gradient: RadialGradient(
                          center: const Alignment(0.65, -0.45),
                          radius: 0.9,
                          colors: <Color>[
                            Colors.white.withValues(alpha: 0.16),
                            Colors.transparent,
                          ],
                        ),
                      ),
                    ),
                  ),
                  // Top-left OS pill
                  Positioned(
                    top: 10,
                    left: 12,
                    child: Tooltip(
                      message: '设备系统平台：${platformInfo.label}',
                      child: Container(
                        padding: const EdgeInsets.symmetric(horizontal: 9, vertical: 3.5),
                        decoration: BoxDecoration(
                          color: Colors.black.withValues(alpha: 0.24),
                          borderRadius: BorderRadius.circular(16),
                        ),
                        child: Row(
                          mainAxisSize: MainAxisSize.min,
                          children: <Widget>[
                            Icon(
                              platformInfo.badgeIcon,
                              size: 12.5,
                              color: Colors.white,
                            ),
                            const SizedBox(width: 5),
                            Text(
                              platformInfo.label,
                              style: const TextStyle(
                                fontSize: 11,
                                fontWeight: FontWeight.w600,
                                color: Colors.white,
                              ),
                            ),
                          ],
                        ),
                      ),
                    ),
                  ),
                  // Top-right online / cross-network P2P badge with Tooltip guidance
                  Positioned(
                    top: 10,
                    right: 12,
                    child: Tooltip(
                      message: guide.tooltip,
                      child: Container(
                        padding: const EdgeInsets.symmetric(horizontal: 9, vertical: 3.5),
                        decoration: BoxDecoration(
                          color: Colors.black.withValues(alpha: 0.28),
                          borderRadius: BorderRadius.circular(16),
                        ),
                        child: Row(
                          mainAxisSize: MainAxisSize.min,
                          children: <Widget>[
                            Icon(
                              Icons.circle,
                              size: 6.5,
                              color: guide.darkSurfaceDotColor,
                            ),
                            const SizedBox(width: 4.5),
                            Text(
                              guide.shortLabel,
                              style: const TextStyle(
                                fontSize: 11,
                                fontWeight: FontWeight.w600,
                                color: Colors.white,
                              ),
                            ),
                          ],
                        ),
                      ),
                    ),
                  ),
                  // Center sleek device emblem
                  Center(
                    child: Container(
                      width: 48,
                      height: 48,
                      decoration: BoxDecoration(
                        color: Colors.white.withValues(alpha: 0.14),
                        borderRadius: BorderRadius.circular(14),
                        border: Border.all(color: Colors.white.withValues(alpha: 0.24)),
                      ),
                      child: Icon(
                        platformInfo.previewIcon,
                        size: 25,
                        color: Colors.white,
                      ),
                    ),
                  ),
                  // Bottom-right live latency indicator
                  if (host.isOnline)
                    Positioned(
                      bottom: 8,
                      right: 12,
                      child: Tooltip(
                        message: '参考延迟：$rttLabel（${hostLatencyQualityLabel(isOnline: host.isOnline, rttHintMs: rttMs)}）',
                        child: Container(
                          padding: const EdgeInsets.symmetric(horizontal: 7.5, vertical: 2.5),
                          decoration: BoxDecoration(
                            color: Colors.black.withValues(alpha: 0.26),
                            borderRadius: BorderRadius.circular(12),
                          ),
                          child: Row(
                            mainAxisSize: MainAxisSize.min,
                            children: <Widget>[
                              const Icon(
                                Icons.speed_rounded,
                                size: 11,
                                color: Colors.white,
                              ),
                              const SizedBox(width: 3.5),
                              Text(
                                rttLabel,
                                style: const TextStyle(
                                  fontSize: 10.5,
                                  fontWeight: FontWeight.w600,
                                  color: Colors.white,
                                ),
                              ),
                            ],
                          ),
                        ),
                      ),
                    ),
                ],
              ),
            ),
          ),

          // Card Info & Action Row
          Padding(
            padding: const EdgeInsets.fromLTRB(15, 13, 15, 14),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: <Widget>[
                Row(
                  children: <Widget>[
                    Expanded(
                      child: Text(
                        title,
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: const TextStyle(
                          fontSize: 14.5,
                          fontWeight: FontWeight.w700,
                          color: Color(0xFF0F172A),
                        ),
                      ),
                    ),
                    if (note != null) ...<Widget>[
                      const SizedBox(width: 6),
                      Flexible(
                        child: Text(
                          host.displayName,
                          maxLines: 1,
                          overflow: TextOverflow.ellipsis,
                          style: const TextStyle(
                            fontSize: 11,
                            color: Color(0xFF94A3B8),
                          ),
                        ),
                      ),
                    ],
                  ],
                ),
                const SizedBox(height: 3),
                Text(
                  host.isCloudPeer
                      ? (host.isOnline ? '同账号跨网直连 · P2P 打洞' : '同账号设备 · 当前离线')
                      : '${host.address}:${host.port} · ${host.sameAccount ? '同账号 · 局域网直连' : '局域网直连'}',
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: const TextStyle(fontSize: 12, color: Color(0xFF64748B)),
                ),
                const SizedBox(height: 13),
                if (isMobileClientOnly)
                  Row(
                    children: <Widget>[
                      Expanded(
                        child: Container(
                          padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 8.5),
                          decoration: BoxDecoration(
                            color: const Color(0xFFF1F5F9),
                            borderRadius: BorderRadius.circular(9),
                          ),
                          child: const Row(
                            mainAxisSize: MainAxisSize.min,
                            children: <Widget>[
                              Icon(
                                Icons.smartphone_rounded,
                                size: 14,
                                color: Color(0xFF64748B),
                              ),
                              SizedBox(width: 6),
                              Flexible(
                                child: Text(
                                  '移动控制端（仅控电脑）',
                                  maxLines: 1,
                                  overflow: TextOverflow.ellipsis,
                                  style: TextStyle(
                                    fontSize: 12,
                                    fontWeight: FontWeight.w500,
                                    color: Color(0xFF475569),
                                  ),
                                ),
                              ),
                            ],
                          ),
                        ),
                      ),
                      const SizedBox(width: 6),
                      OutlinedButton(
                        style: OutlinedButton.styleFrom(
                          foregroundColor: const Color(0xFF475569),
                          side: const BorderSide(color: Color(0xFFE2E8F0)),
                          padding: const EdgeInsets.symmetric(horizontal: 11, vertical: 10),
                          shape: RoundedRectangleBorder(
                            borderRadius: BorderRadius.circular(9),
                          ),
                        ),
                        onPressed: onInspect,
                        child: const Text('详情', style: TextStyle(fontSize: 12.5)),
                      ),
                    ],
                  )
                else
                  Row(
                    children: <Widget>[
                      Expanded(
                        child: FilledButton.icon(
                          style: FilledButton.styleFrom(
                            backgroundColor: const Color(0xFF1677FF),
                            foregroundColor: Colors.white,
                            padding: const EdgeInsets.symmetric(vertical: 10),
                            shape: RoundedRectangleBorder(
                              borderRadius: BorderRadius.circular(9),
                            ),
                          ),
                          onPressed: (connecting || !host.isOnline) ? null : onConnect,
                          icon: Icon(
                            host.isOnline ? Icons.play_arrow_rounded : Icons.cloud_off_rounded,
                            size: 17,
                          ),
                          label: Text(
                            host.isOnline ? '进入桌面' : '设备离线',
                            style: const TextStyle(fontSize: 13, fontWeight: FontWeight.w600),
                          ),
                        ),
                      ),
                      const SizedBox(width: 6),
                      Tooltip(
                        message: '纯观看模式（仅看画面不操控）',
                        child: OutlinedButton.icon(
                          style: OutlinedButton.styleFrom(
                            foregroundColor: const Color(0xFF0F766E),
                            side: const BorderSide(color: Color(0xFF99F6E4)),
                            backgroundColor: const Color(0xFFF0FDFA),
                            padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 10),
                            shape: RoundedRectangleBorder(
                              borderRadius: BorderRadius.circular(9),
                            ),
                          ),
                          onPressed: (connecting || !host.isOnline) ? null : onWatchOnly,
                          icon: const Icon(Icons.visibility_outlined, size: 15),
                          label: const Text(
                            '观看',
                            style: TextStyle(fontSize: 12.5, fontWeight: FontWeight.w600),
                          ),
                        ),
                      ),
                      const SizedBox(width: 6),
                      OutlinedButton(
                        style: OutlinedButton.styleFrom(
                          foregroundColor: const Color(0xFF475569),
                          side: const BorderSide(color: Color(0xFFE2E8F0)),
                          padding: const EdgeInsets.symmetric(horizontal: 11, vertical: 10),
                          shape: RoundedRectangleBorder(
                            borderRadius: BorderRadius.circular(9),
                          ),
                        ),
                        onPressed: onInspect,
                        child: const Text('详情', style: TextStyle(fontSize: 12.5)),
                      ),
                    ],
                  ),
              ],
            ),
          ),
        ],
      ),
    );
  }
}

class _CompactStatusChip extends StatelessWidget {
  const _CompactStatusChip({
    required this.label,
    required this.ok,
    this.missingSuffix = '未授权',
    required this.onTap,
  });

  final String label;
  final bool ok;
  final String missingSuffix;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    return InkWell(
      borderRadius: BorderRadius.circular(8),
      onTap: ok ? null : onTap,
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 8.5, vertical: 4.5),
        decoration: BoxDecoration(
          color: ok ? const Color(0xFFF0FDF4) : const Color(0xFFFFFBEB),
          borderRadius: BorderRadius.circular(8),
          border: Border.all(
            color: ok ? const Color(0xFFBBF7D0) : const Color(0xFFFDE68A),
          ),
        ),
        child: Row(
          mainAxisSize: MainAxisSize.min,
          children: <Widget>[
            Icon(
              ok ? Icons.check_circle_rounded : Icons.warning_amber_rounded,
              size: 13,
              color: ok ? const Color(0xFF16A34A) : const Color(0xFFD97706),
            ),
            const SizedBox(width: 4),
            Text(
              ok ? '$label就绪' : '$label$missingSuffix',
              style: TextStyle(
                fontSize: 11,
                fontWeight: FontWeight.w600,
                color: ok ? const Color(0xFF15803D) : const Color(0xFFB45309),
              ),
            ),
          ],
        ),
      ),
    );
  }
}
