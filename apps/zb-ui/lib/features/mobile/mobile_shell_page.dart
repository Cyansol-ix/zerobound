import 'dart:async';
import 'dart:io' show Platform;

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../../core/app_updater.dart';
import '../../core/app_version.dart';
import '../../core/session_controller.dart';
import '../../core/update_widgets.dart';
import '../../core/viewer_prefs.dart';
import 'liquid_glass_nav_bar.dart';

/// Returns true when [osTag] identifies a mobile OS endpoint that acts solely
/// as a controller client and cannot be remotely controlled as a desktop host.
bool isNonControllableMobileOsTag(String osTag) {
  final lower = osTag.trim().toLowerCase();
  return lower.contains('android') ||
      lower.contains('ios') ||
      lower.contains('iphone') ||
      lower.contains('ipad') ||
      lower.contains('mobile') ||
      lower.contains('phone') ||
      lower.contains('harmony');
}

/// Returns true when [host] is a non-controllable mobile endpoint (either by OS
/// tag or by matching the local mobile client device itself).
bool isNonControllableMobileHost(
  DiscoveredHost host,
  SessionController controller,
) {
  if (isNonControllableMobileOsTag(host.osTag)) {
    return true;
  }
  if (Platform.isAndroid || Platform.isIOS) {
    final localDeviceId = controller.cloudSignal.identity?.deviceId ?? '';
    if (localDeviceId.isNotEmpty &&
        host.cloudDeviceId != null &&
        host.cloudDeviceId == localDeviceId) {
      return true;
    }
    final localCode9 = controller.localDaemonStatus?.deviceCode9 ?? 0;
    if (localCode9 >= 100000000 && host.deviceCode9 == localCode9) {
      return true;
    }
    if (!host.isCloudPeer &&
        host.address.isNotEmpty &&
        host.address != '127.0.0.1' &&
        host.address == controller.localLanIp) {
      return true;
    }
    if (host.hostId == 'local-self') {
      return true;
    }
  }
  return false;
}

/// Mobile-first light minimalist shell styled after the user's reference (Image 2):
/// - Soft `#F5F6FA` canvas with pure white rounded cards and subtle shadows
/// - Floating translucent bottom pill navigation bar with 3 tabs:
///   `我的设备` (可控设备), `远程协助`, `我的`
class MobileShellPage extends StatefulWidget {
  const MobileShellPage({
    super.key,
    required this.controller,
    required this.updater,
    required this.onConnectHost,
    required this.onConnectCodeOrIp,
    required this.onOpenAccount,
    required this.onOpenSettings,
    required this.onOpenUpdate,
  });

  final SessionController controller;
  final AppUpdater updater;
  final Future<void> Function(DiscoveredHost host, {bool viewOnly}) onConnectHost;
  final Future<void> Function({
    required String target,
    String? pin,
    String? displayName,
    bool viewOnly,
  }) onConnectCodeOrIp;
  final VoidCallback onOpenAccount;
  final VoidCallback onOpenSettings;
  final VoidCallback onOpenUpdate;

  @override
  State<MobileShellPage> createState() => _MobileShellPageState();
}

class _MobileShellPageState extends State<MobileShellPage> {
  static const Color _bgColor = Color(0xFFF5F6FA);
  static const Color _primaryBlue = Color(0xFF1677FF);
  static const Color _inkDark = Color(0xFF0F172A);
  static const Color _inkMuted = Color(0xFF64748B);

  int _tabIndex = 0; // 0: 我的设备, 1: 远程协助, 2: 我的
  bool _searchVisible = false;
  final TextEditingController _searchCtrl = TextEditingController();
  final TextEditingController _partnerIdCtrl = TextEditingController();
  final TextEditingController _pinCtrl = TextEditingController();
  String? _assistError;

  @override
  void dispose() {
    _searchCtrl.dispose();
    _partnerIdCtrl.dispose();
    _pinCtrl.dispose();
    super.dispose();
  }

  Future<void> _pastePartnerId() async {
    final data = await Clipboard.getData(Clipboard.kTextPlain);
    final raw = data?.text?.trim() ?? '';
    if (raw.isEmpty) return;
    setState(() {
      _partnerIdCtrl.text = raw;
      _assistError = null;
    });
  }

  Future<void> _submitRemoteAssist() async {
    final rawTarget = _partnerIdCtrl.text.trim();
    final pin = _pinCtrl.text.trim();
    if (rawTarget.isEmpty) {
      setState(() => _assistError = '请输入 9 位伙伴设备 ID 或局域网 IP');
      return;
    }
    if (pin.isNotEmpty && !SessionController.isValidPin6(pin)) {
      setState(() => _assistError = '验证码需为 6 位数字（同账号或免密设备可留空）');
      return;
    }
    final targetCode9 = SessionController.parseDeviceCode9(rawTarget);
    if (targetCode9 != null) {
      for (final h in widget.controller.discoveredHosts) {
        if (h.deviceCode9 == targetCode9 &&
            isNonControllableMobileHost(h, widget.controller)) {
          setState(() => _assistError = '目标设备为移动控制端，仅支持控制电脑，暂不支持被控');
          return;
        }
      }
    }
    setState(() => _assistError = null);
    FocusScope.of(context).unfocus();
    await widget.onConnectCodeOrIp(
      target: rawTarget,
      pin: pin.isEmpty ? null : pin,
    );
  }

  void _showDeviceActionSheet(DiscoveredHost host) {
    if (isNonControllableMobileHost(host, widget.controller)) {
      return;
    }
    unawaited(
      showModalBottomSheet<void>(
        context: context,
        backgroundColor: Colors.white,
        shape: const RoundedRectangleBorder(
          borderRadius: BorderRadius.vertical(top: Radius.circular(22)),
        ),
        builder: (BuildContext ctx) {
        return SafeArea(
          child: Padding(
            padding: const EdgeInsets.fromLTRB(20, 14, 20, 20),
            child: Column(
              mainAxisSize: MainAxisSize.min,
              crossAxisAlignment: CrossAxisAlignment.start,
              children: <Widget>[
                Center(
                  child: Container(
                    width: 36,
                    height: 4,
                    decoration: BoxDecoration(
                      color: const Color(0xFFCBD5E1),
                      borderRadius: BorderRadius.circular(2),
                    ),
                  ),
                ),
                const SizedBox(height: 16),
                Row(
                  children: <Widget>[
                    _buildDeviceAvatar(host.osTag, host.isOnline),
                    const SizedBox(width: 12),
                    Expanded(
                      child: Column(
                        crossAxisAlignment: CrossAxisAlignment.start,
                        children: <Widget>[
                          Text(
                            host.displayName,
                            style: const TextStyle(
                              fontSize: 16,
                              fontWeight: FontWeight.w700,
                              color: _inkDark,
                            ),
                          ),
                          const SizedBox(height: 2),
                          Text(
                            host.isOnline
                                ? '${host.osTag} · ${host.isCloudPeer ? '同账号跨网 P2P' : '局域网直连 (${host.address})'}'
                                : '${host.osTag} · 当前离线',
                            style: const TextStyle(fontSize: 12.5, color: _inkMuted),
                          ),
                        ],
                      ),
                    ),
                  ],
                ),
                const SizedBox(height: 18),
                if (host.isOnline) ...<Widget>[
                  SizedBox(
                    width: double.infinity,
                    child: FilledButton.icon(
                      style: FilledButton.styleFrom(
                        backgroundColor: _primaryBlue,
                        padding: const EdgeInsets.symmetric(vertical: 13),
                        shape: RoundedRectangleBorder(
                          borderRadius: BorderRadius.circular(14),
                        ),
                      ),
                      onPressed: () {
                        Navigator.of(ctx).pop();
                        unawaited(widget.onConnectHost(host, viewOnly: false));
                      },
                      icon: const Icon(Icons.play_arrow_rounded, size: 20),
                      label: const Text(
                        '进入桌面控制',
                        style: TextStyle(fontSize: 14.5, fontWeight: FontWeight.w600),
                      ),
                    ),
                  ),
                  const SizedBox(height: 10),
                  SizedBox(
                    width: double.infinity,
                    child: OutlinedButton.icon(
                      style: OutlinedButton.styleFrom(
                        foregroundColor: _inkDark,
                        side: const BorderSide(color: Color(0xFFE2E8F0)),
                        padding: const EdgeInsets.symmetric(vertical: 12),
                        shape: RoundedRectangleBorder(
                          borderRadius: BorderRadius.circular(14),
                        ),
                      ),
                      onPressed: () {
                        Navigator.of(ctx).pop();
                        unawaited(widget.onConnectHost(host, viewOnly: true));
                      },
                      icon: const Icon(Icons.visibility_outlined, size: 18),
                      label: const Text(
                        '纯观看模式（防误触）',
                        style: TextStyle(fontSize: 14, fontWeight: FontWeight.w500),
                      ),
                    ),
                  ),
                ] else
                  const Padding(
                    padding: EdgeInsets.symmetric(vertical: 8),
                    child: Text(
                      '该设备当前离线，请确认目标电脑已开启 ZeroBound 并联网。',
                      style: TextStyle(fontSize: 13, color: _inkMuted),
                    ),
                  ),
              ],
            ),
          ),
        );
      },
      ),
    );
  }

  void _showAssistHelpSheet() {
    unawaited(
      showModalBottomSheet<void>(
        context: context,
        backgroundColor: Colors.white,
        shape: const RoundedRectangleBorder(
          borderRadius: BorderRadius.vertical(top: Radius.circular(22)),
        ),
        builder: (BuildContext ctx) {
        return SafeArea(
          child: Padding(
            padding: const EdgeInsets.fromLTRB(22, 18, 22, 24),
            child: Column(
              mainAxisSize: MainAxisSize.min,
              crossAxisAlignment: CrossAxisAlignment.start,
              children: const <Widget>[
                Text(
                  '如何连接远端电脑？',
                  style: TextStyle(fontSize: 16.5, fontWeight: FontWeight.w700, color: _inkDark),
                ),
                SizedBox(height: 12),
                Text(
                  '1. 同账号免密直连：在「我的」登录与电脑相同的账号，在线电脑会自动出现在「我的设备」中，点击「连接」即可自动完成跨网 P2P 打洞或局域网直连。\n\n'
                  '2. 9 位设备码远程协助：在「远程协助」输入伙伴电脑上的 9 位设备 ID（与 6 位验证码），自动走端到端加密通道直连。\n\n'
                  '3. 局域网 IP 直连：也可直接输入局域网 IP（如 192.168.1.20）极速直连。',
                  style: TextStyle(fontSize: 13, height: 1.55, color: Color(0xFF475569)),
                ),
              ],
            ),
          ),
        );
      },
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: Listenable.merge(<Listenable>[widget.controller, widget.updater]),
      builder: (BuildContext context, _) {
        final ctrl = widget.controller;
        final connecting = ctrl.lifecycle == SessionLifecycleState.connecting;

        return Scaffold(
          backgroundColor: _bgColor,
          body: Stack(
            children: <Widget>[
              SafeArea(
                bottom: false,
                child: IndexedStack(
                  index: _tabIndex,
                  children: <Widget>[
                    _buildMyDevicesTab(ctrl),
                    _buildRemoteAssistTab(ctrl),
                    _buildProfileTab(ctrl),
                  ],
                ),
              ),
              // Floating translucent pill bottom navigation bar (matching Image 2)
              Align(
                alignment: Alignment.bottomCenter,
                child: SafeArea(
                  top: false,
                  child: Padding(
                    padding: const EdgeInsets.fromLTRB(26, 0, 26, 12),
                    child: _buildFloatingBottomBar(),
                  ),
                ),
              ),
              // Connecting status modal overlay
              if (connecting)
                Positioned.fill(
                  child: Container(
                    color: Colors.black45,
                    child: Center(
                      child: Container(
                        width: 280,
                        padding: const EdgeInsets.fromLTRB(22, 22, 22, 18),
                        decoration: BoxDecoration(
                          color: Colors.white,
                          borderRadius: BorderRadius.circular(20),
                          boxShadow: const <BoxShadow>[
                            BoxShadow(
                              color: Color(0x22000000),
                              blurRadius: 24,
                              offset: Offset(0, 8),
                            ),
                          ],
                        ),
                        child: Column(
                          mainAxisSize: MainAxisSize.min,
                          children: <Widget>[
                            const SizedBox(
                              width: 30,
                              height: 30,
                              child: CircularProgressIndicator(
                                strokeWidth: 2.8,
                                color: _primaryBlue,
                              ),
                            ),
                            const SizedBox(height: 14),
                            Text(
                              ctrl.inWindowP2pStatus.isNotEmpty
                                  ? ctrl.inWindowP2pStatus
                                  : '正在建立零拷贝安全连接...',
                              textAlign: TextAlign.center,
                              style: const TextStyle(
                                fontSize: 13.5,
                                fontWeight: FontWeight.w600,
                                color: _inkDark,
                              ),
                            ),
                            const SizedBox(height: 12),
                            TextButton(
                              onPressed: () => unawaited(ctrl.disconnect()),
                              child: const Text('取消连接'),
                            ),
                          ],
                        ),
                      ),
                    ),
                  ),
                ),
            ],
          ),
        );
      },
    );
  }

  Widget _buildFloatingBottomBar() {
    return LiquidGlassNavBar(
      selectedIndex: _tabIndex,
      onSelected: (int index) {
        if (_tabIndex != index) {
          setState(() => _tabIndex = index);
        }
      },
      items: <LiquidGlassNavItem>[
        const LiquidGlassNavItem(
          icon: Icons.desktop_windows_outlined,
          selectedIcon: Icons.desktop_windows_rounded,
          label: '我的设备',
        ),
        const LiquidGlassNavItem(
          icon: Icons.swap_horiz_rounded,
          selectedIcon: Icons.swap_horiz_rounded,
          label: '远程协助',
        ),
        LiquidGlassNavItem(
          icon: Icons.person_outline_rounded,
          selectedIcon: Icons.person_rounded,
          label: '我的',
          showBadge: widget.updater.hasUpdate,
        ),
      ],
    );
  }

  // ---------------- TAB 1: 可控设备 (我的设备) ----------------

  Widget _buildMyDevicesTab(SessionController ctrl) {
    final query = _searchCtrl.text.trim().toLowerCase();
    final allHosts = ctrl.discoveredHosts.where((DiscoveredHost h) {
      if (query.isEmpty) return true;
      return h.displayName.toLowerCase().contains(query) ||
          h.osTag.toLowerCase().contains(query) ||
          h.address.toLowerCase().contains(query);
    }).toList();
    final onlineHosts = allHosts.where((DiscoveredHost h) => h.isOnline).toList();
    final offlineHosts = allHosts.where((DiscoveredHost h) => !h.isOnline).toList();
    final signedIn = ctrl.cloudSignal.account.isSignedIn;

    return RefreshIndicator(
      color: _primaryBlue,
      onRefresh: () => ctrl.refreshAllDevices(),
      child: ListView(
        physics: const AlwaysScrollableScrollPhysics(),
        padding: const EdgeInsets.fromLTRB(18, 10, 18, 106),
        children: <Widget>[
          // Top action circle icons (+ and search) matching Image 2
          Row(
            mainAxisAlignment: MainAxisAlignment.end,
            children: <Widget>[
              _buildTopCircleIconButton(
                icon: Icons.add_rounded,
                tooltip: '输入设备码 / IP',
                onTap: () => setState(() => _tabIndex = 1),
              ),
              const SizedBox(width: 10),
              _buildTopCircleIconButton(
                icon: _searchVisible ? Icons.close_rounded : Icons.search_rounded,
                tooltip: '搜索设备',
                onTap: () => setState(() {
                  _searchVisible = !_searchVisible;
                  if (!_searchVisible) _searchCtrl.clear();
                }),
              ),
            ],
          ),
          const SizedBox(height: 6),
          const Text(
            '可控设备',
            style: TextStyle(
              fontSize: 28,
              fontWeight: FontWeight.w800,
              color: _inkDark,
              letterSpacing: -0.5,
            ),
          ),
          const SizedBox(height: 3),
          Text(
            '${onlineHosts.length}台在线 · ${offlineHosts.length}台离线',
            style: const TextStyle(fontSize: 13, color: _inkMuted),
          ),
          if (_searchVisible) ...<Widget>[
            const SizedBox(height: 12),
            TextField(
              controller: _searchCtrl,
              onChanged: (_) => setState(() {}),
              decoration: InputDecoration(
                hintText: '搜索设备名称、系统或 IP...',
                prefixIcon: const Icon(Icons.search_rounded, size: 19, color: _inkMuted),
                filled: true,
                fillColor: Colors.white,
                isDense: true,
                contentPadding: const EdgeInsets.symmetric(horizontal: 14, vertical: 11),
                border: OutlineInputBorder(
                  borderRadius: BorderRadius.circular(14),
                  borderSide: const BorderSide(color: Color(0xFFE2E8F0)),
                ),
                enabledBorder: OutlineInputBorder(
                  borderRadius: BorderRadius.circular(14),
                  borderSide: const BorderSide(color: Color(0xFFE2E8F0)),
                ),
              ),
            ),
          ],
          if (!signedIn) ...<Widget>[
            const SizedBox(height: 14),
            GestureDetector(
              onTap: widget.onOpenAccount,
              child: Container(
                padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 12),
                decoration: BoxDecoration(
                  color: const Color(0xFFEFF6FF),
                  borderRadius: BorderRadius.circular(16),
                  border: Border.all(color: const Color(0xFFBFDBFE)),
                ),
                child: const Row(
                  children: <Widget>[
                    Icon(Icons.cloud_outlined, size: 20, color: _primaryBlue),
                    SizedBox(width: 10),
                    Expanded(
                      child: Text(
                        '登录与电脑相同的账号，自动同步跨网在线设备并支持免密 P2P 直连',
                        style: TextStyle(
                          fontSize: 12.5,
                          fontWeight: FontWeight.w500,
                          color: Color(0xFF1D4ED8),
                        ),
                      ),
                    ),
                    Icon(Icons.chevron_right_rounded, size: 18, color: _primaryBlue),
                  ],
                ),
              ),
            ),
          ],
          const SizedBox(height: 18),
          Text(
            '在线设备 (${onlineHosts.length})',
            style: const TextStyle(
              fontSize: 13,
              fontWeight: FontWeight.w600,
              color: Color(0xFF475569),
            ),
          ),
          const SizedBox(height: 10),
          if (onlineHosts.isEmpty)
            Container(
              padding: const EdgeInsets.symmetric(horizontal: 20, vertical: 28),
              decoration: _whiteCardDecoration(),
              child: Column(
                children: <Widget>[
                  const Icon(Icons.devices_other_rounded, size: 34, color: Color(0xFFCBD5E1)),
                  const SizedBox(height: 10),
                  const Text(
                    '暂未发现在线设备',
                    style: TextStyle(fontSize: 14.5, fontWeight: FontWeight.w600, color: _inkDark),
                  ),
                  const SizedBox(height: 4),
                  const Text(
                    '下拉刷新扫描局域网，或在「我的」登录同账号同步跨网电脑',
                    textAlign: TextAlign.center,
                    style: TextStyle(fontSize: 12, color: _inkMuted),
                  ),
                  const SizedBox(height: 12),
                  OutlinedButton.icon(
                    onPressed: () => unawaited(ctrl.refreshAllDevices()),
                    icon: const Icon(Icons.refresh_rounded, size: 16),
                    label: const Text('立即刷新'),
                  ),
                ],
              ),
            )
          else
            for (final host in onlineHosts) ...<Widget>[
              _buildOnlineDeviceCard(host, ctrl),
              const SizedBox(height: 11),
            ],
          if (offlineHosts.isNotEmpty) ...<Widget>[
            const SizedBox(height: 12),
            Text(
              '离线设备 (${offlineHosts.length})',
              style: const TextStyle(
                fontSize: 13,
                fontWeight: FontWeight.w600,
                color: Color(0xFF475569),
              ),
            ),
            const SizedBox(height: 10),
            for (final host in offlineHosts) ...<Widget>[
              _buildOfflineDeviceCard(host, ctrl),
              const SizedBox(height: 10),
            ],
          ],
        ],
      ),
    );
  }

  Widget _buildOnlineDeviceCard(DiscoveredHost host, SessionController ctrl) {
    final isMobileClient = isNonControllableMobileHost(host, ctrl);
    final subtitle = isMobileClient
        ? '${host.osTag} · 移动控制端（仅主控）'
        : (host.isCloudPeer
            ? '${host.osTag} · 跨网 P2P'
            : '${host.osTag} · 局域网在线');
    return GestureDetector(
      onTap: isMobileClient ? null : () => _showDeviceActionSheet(host),
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 13),
        decoration: _whiteCardDecoration(),
        child: Row(
          children: <Widget>[
            _buildDeviceAvatar(host.osTag, true),
            const SizedBox(width: 13),
            Expanded(
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: <Widget>[
                  Text(
                    host.displayName,
                    maxLines: 1,
                    overflow: TextOverflow.ellipsis,
                    style: const TextStyle(
                      fontSize: 15,
                      fontWeight: FontWeight.w700,
                      color: _inkDark,
                    ),
                  ),
                  const SizedBox(height: 4),
                  Row(
                    children: <Widget>[
                      Icon(
                        _smallOsIcon(host.osTag),
                        size: 13,
                        color: const Color(0xFF94A3B8),
                      ),
                      const SizedBox(width: 4),
                      Expanded(
                        child: Text(
                          subtitle,
                          maxLines: 1,
                          overflow: TextOverflow.ellipsis,
                          style: const TextStyle(fontSize: 12, color: _inkMuted),
                        ),
                      ),
                    ],
                  ),
                ],
              ),
            ),
            const SizedBox(width: 8),
            if (isMobileClient)
              _buildControllerOnlyBadge()
            else
              FilledButton(
                style: FilledButton.styleFrom(
                  backgroundColor: _primaryBlue,
                  foregroundColor: Colors.white,
                  minimumSize: const Size(64, 34),
                  padding: const EdgeInsets.symmetric(horizontal: 16, vertical: 0),
                  shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(20)),
                  elevation: 0,
                ),
                onPressed: () => unawaited(widget.onConnectHost(host, viewOnly: false)),
                child: const Text(
                  '连接',
                  style: TextStyle(fontSize: 13, fontWeight: FontWeight.w600),
                ),
              ),
          ],
        ),
      ),
    );
  }

  Widget _buildOfflineDeviceCard(DiscoveredHost host, SessionController ctrl) {
    final isMobileClient = isNonControllableMobileHost(host, ctrl);
    return GestureDetector(
      onTap: isMobileClient ? null : () => _showDeviceActionSheet(host),
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 13),
        decoration: _whiteCardDecoration(),
        child: Row(
          children: <Widget>[
            _buildDeviceAvatar(host.osTag, false),
            const SizedBox(width: 13),
            Expanded(
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: <Widget>[
                  Text(
                    host.displayName,
                    maxLines: 1,
                    overflow: TextOverflow.ellipsis,
                    style: const TextStyle(
                      fontSize: 15,
                      fontWeight: FontWeight.w600,
                      color: Color(0xFF334155),
                    ),
                  ),
                  const SizedBox(height: 4),
                  Row(
                    children: <Widget>[
                      Icon(
                        _smallOsIcon(host.osTag),
                        size: 13,
                        color: const Color(0xFF94A3B8),
                      ),
                      const SizedBox(width: 4),
                      Expanded(
                        child: Text(
                          isMobileClient
                              ? '${host.osTag} · 离线 · 仅作控制端'
                              : '${host.osTag} · 离线',
                          maxLines: 1,
                          overflow: TextOverflow.ellipsis,
                          style: const TextStyle(fontSize: 12, color: Color(0xFF94A3B8)),
                        ),
                      ),
                    ],
                  ),
                ],
              ),
            ),
            if (isMobileClient)
              _buildControllerOnlyBadge()
            else
              const Icon(Icons.chevron_right_rounded, size: 19, color: Color(0xFFCBD5E1)),
          ],
        ),
      ),
    );
  }

  Widget _buildControllerOnlyBadge() {
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 5),
      decoration: BoxDecoration(
        color: const Color(0xFFF1F5F9),
        borderRadius: BorderRadius.circular(14),
        border: Border.all(color: const Color(0xFFE2E8F0)),
      ),
      child: const Text(
        '仅作控制端',
        style: TextStyle(
          fontSize: 11.5,
          fontWeight: FontWeight.w600,
          color: _inkMuted,
        ),
      ),
    );
  }

  // ---------------- TAB 2: 远程协助 ----------------

  Widget _buildRemoteAssistTab(SessionController ctrl) {
    final recents = ctrl.recentConnections;
    return ListView(
      padding: const EdgeInsets.fromLTRB(18, 10, 18, 106),
      children: <Widget>[
        Row(
          mainAxisAlignment: MainAxisAlignment.end,
          children: <Widget>[
            _buildTopCircleIconButton(
              icon: Icons.content_paste_go_rounded,
              tooltip: '粘贴剪贴板设备码',
              onTap: () => unawaited(_pastePartnerId()),
            ),
            const SizedBox(width: 10),
            _buildTopCircleIconButton(
              icon: Icons.help_outline_rounded,
              tooltip: '连接说明',
              onTap: _showAssistHelpSheet,
            ),
          ],
        ),
        const SizedBox(height: 6),
        const Text(
          '远程协助',
          style: TextStyle(
            fontSize: 28,
            fontWeight: FontWeight.w800,
            color: _inkDark,
            letterSpacing: -0.5,
          ),
        ),
        const SizedBox(height: 14),
        // Main Partner Device Card matching Image 2 right screen
        Container(
          padding: const EdgeInsets.fromLTRB(18, 20, 18, 16),
          decoration: _whiteCardDecoration(radius: 22),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: <Widget>[
              const Text(
                '远控伙伴电脑',
                style: TextStyle(
                  fontSize: 16.5,
                  fontWeight: FontWeight.w700,
                  color: _inkDark,
                ),
              ),
              const SizedBox(height: 4),
              const Text(
                '当前为移动控制端，仅支持控制电脑 · 输入伙伴 9 位设备 ID 或局域网 IP',
                style: TextStyle(fontSize: 12.5, color: _inkMuted),
              ),
              const SizedBox(height: 16),
              const Text(
                '伙伴的设备ID',
                style: TextStyle(
                  fontSize: 13,
                  fontWeight: FontWeight.w600,
                  color: Color(0xFF334155),
                ),
              ),
              const SizedBox(height: 8),
              TextField(
                controller: _partnerIdCtrl,
                keyboardType: TextInputType.text,
                decoration: InputDecoration(
                  hintText: '请输入 9 位设备 ID 或局域网 IP',
                  hintStyle: const TextStyle(fontSize: 13.5, color: Color(0xFF94A3B8)),
                  prefixIcon: const Icon(
                    Icons.desktop_windows_outlined,
                    size: 19,
                    color: _inkMuted,
                  ),
                  suffixIcon: IconButton(
                    tooltip: '粘贴',
                    icon: const Icon(Icons.content_paste_rounded, size: 18, color: _inkMuted),
                    onPressed: () => unawaited(_pastePartnerId()),
                  ),
                  filled: true,
                  fillColor: const Color(0xFFF3F5F9),
                  contentPadding: const EdgeInsets.symmetric(horizontal: 14, vertical: 13),
                  border: OutlineInputBorder(
                    borderRadius: BorderRadius.circular(13),
                    borderSide: BorderSide.none,
                  ),
                  enabledBorder: OutlineInputBorder(
                    borderRadius: BorderRadius.circular(13),
                    borderSide: BorderSide.none,
                  ),
                  focusedBorder: OutlineInputBorder(
                    borderRadius: BorderRadius.circular(13),
                    borderSide: const BorderSide(color: _primaryBlue, width: 1.4),
                  ),
                ),
              ),
              const SizedBox(height: 14),
              const Text(
                '验证码（可选）',
                style: TextStyle(
                  fontSize: 13,
                  fontWeight: FontWeight.w600,
                  color: Color(0xFF334155),
                ),
              ),
              const SizedBox(height: 8),
              TextField(
                controller: _pinCtrl,
                keyboardType: TextInputType.number,
                maxLength: 6,
                decoration: InputDecoration(
                  hintText: '请输入验证码',
                  hintStyle: const TextStyle(fontSize: 13.5, color: Color(0xFF94A3B8)),
                  counterText: '',
                  prefixIcon: const Icon(Icons.key_outlined, size: 19, color: _inkMuted),
                  filled: true,
                  fillColor: const Color(0xFFF3F5F9),
                  contentPadding: const EdgeInsets.symmetric(horizontal: 14, vertical: 13),
                  border: OutlineInputBorder(
                    borderRadius: BorderRadius.circular(13),
                    borderSide: BorderSide.none,
                  ),
                  enabledBorder: OutlineInputBorder(
                    borderRadius: BorderRadius.circular(13),
                    borderSide: BorderSide.none,
                  ),
                  focusedBorder: OutlineInputBorder(
                    borderRadius: BorderRadius.circular(13),
                    borderSide: const BorderSide(color: _primaryBlue, width: 1.4),
                  ),
                ),
              ),
              if (_assistError != null) ...<Widget>[
                const SizedBox(height: 10),
                Text(
                  _assistError!,
                  style: const TextStyle(fontSize: 12, color: Color(0xFFDC2626)),
                ),
              ],
              const SizedBox(height: 18),
              SizedBox(
                width: double.infinity,
                height: 48,
                child: FilledButton(
                  style: FilledButton.styleFrom(
                    backgroundColor: _primaryBlue,
                    foregroundColor: Colors.white,
                    shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(24)),
                    elevation: 0,
                  ),
                  onPressed: ctrl.lifecycle == SessionLifecycleState.connecting
                      ? null
                      : () => unawaited(_submitRemoteAssist()),
                  child: const Text(
                    '开始远控',
                    style: TextStyle(fontSize: 15.5, fontWeight: FontWeight.w700),
                  ),
                ),
              ),
              const SizedBox(height: 12),
              const Row(
                mainAxisAlignment: MainAxisAlignment.center,
                children: <Widget>[
                  Icon(Icons.lock_rounded, size: 13, color: Color(0xFF94A3B8)),
                  SizedBox(width: 5),
                  Text(
                    '端到端加密 · 安全连接',
                    style: TextStyle(fontSize: 11.5, color: Color(0xFF94A3B8)),
                  ),
                ],
              ),
            ],
          ),
        ),
        const SizedBox(height: 20),
        const Text(
          '最近连接',
          style: TextStyle(
            fontSize: 13.5,
            fontWeight: FontWeight.w600,
            color: Color(0xFF475569),
          ),
        ),
        const SizedBox(height: 10),
        if (recents.isEmpty)
          Container(
            padding: const EdgeInsets.symmetric(horizontal: 18, vertical: 22),
            decoration: _whiteCardDecoration(),
            child: const Text(
              '暂无最近连接记录，连接成功后将自动保留在这里以便一键重连。',
              style: TextStyle(fontSize: 12.5, color: _inkMuted),
            ),
          )
        else
          Container(
            decoration: _whiteCardDecoration(),
            child: Column(
              children: <Widget>[
                for (int i = 0; i < recents.length; i++) ...<Widget>[
                  _buildRecentRow(ctrl, recents[i]),
                  if (i < recents.length - 1)
                    const Divider(height: 1, indent: 16, endIndent: 16, color: Color(0xFFF1F5F9)),
                ],
              ],
            ),
          ),
      ],
    );
  }

  Widget _buildRecentRow(SessionController ctrl, RecentConnectionEntry entry) {
    DiscoveredHost? liveMatch;
    for (final h in ctrl.discoveredHosts) {
      if ((entry.cloudDeviceId != null && h.cloudDeviceId == entry.cloudDeviceId) ||
          (entry.deviceCode9 >= 100000000 && h.deviceCode9 == entry.deviceCode9) ||
          (!entry.isCloudPeer && entry.address.isNotEmpty && h.address == entry.address)) {
        liveMatch = h;
        break;
      }
    }
    final isMobileClient = isNonControllableMobileOsTag(entry.osTag) ||
        (liveMatch != null && isNonControllableMobileHost(liveMatch, ctrl));
    final online = liveMatch != null ? liveMatch.isOnline : !entry.isCloudPeer;
    final statusText = isMobileClient
        ? '${liveMatch?.osTag ?? entry.osTag} · 移动控制端（仅主控）'
        : (liveMatch != null
            ? (liveMatch.isOnline ? '${liveMatch.osTag} · 在线' : '${liveMatch.osTag} · 离线')
            : (entry.isCloudPeer
                ? '${entry.osTag} · 跨网 P2P'
                : '${entry.osTag} · ${entry.address}'));

    return Padding(
      padding: const EdgeInsets.symmetric(horizontal: 16, vertical: 13),
      child: Row(
        children: <Widget>[
          Expanded(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: <Widget>[
                Text(
                  entry.displayName,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: const TextStyle(
                    fontSize: 14.5,
                    fontWeight: FontWeight.w600,
                    color: _inkDark,
                  ),
                ),
                const SizedBox(height: 4),
                Row(
                  children: <Widget>[
                    Container(
                      width: 6.5,
                      height: 6.5,
                      decoration: BoxDecoration(
                        color: online ? const Color(0xFF22C55E) : const Color(0xFF94A3B8),
                        shape: BoxShape.circle,
                      ),
                    ),
                    const SizedBox(width: 6),
                    Expanded(
                      child: Text(
                        statusText,
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: const TextStyle(fontSize: 12, color: _inkMuted),
                      ),
                    ),
                  ],
                ),
              ],
            ),
          ),
          if (isMobileClient)
            _buildControllerOnlyBadge()
          else
            TextButton(
              style: TextButton.styleFrom(
                backgroundColor: const Color(0xFFEBF3FF),
                foregroundColor: _primaryBlue,
                minimumSize: const Size(58, 32),
                padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 0),
                shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(16)),
              ),
              onPressed: () {
                if (liveMatch != null && liveMatch.isOnline) {
                  unawaited(widget.onConnectHost(liveMatch, viewOnly: false));
                  return;
                }
                final target = entry.deviceCode9 >= 100000000
                    ? entry.deviceCode9.toString()
                    : entry.address;
                if (target.isNotEmpty) {
                  unawaited(
                    widget.onConnectCodeOrIp(
                      target: target,
                      displayName: entry.displayName,
                    ),
                  );
                }
              },
              child: const Text(
                '连接',
                style: TextStyle(fontSize: 12.5, fontWeight: FontWeight.w600),
              ),
            ),
        ],
      ),
    );
  }

  // ---------------- TAB 3: 我的 ----------------

  Widget _buildProfileTab(SessionController ctrl) {
    final acc = ctrl.cloudSignal.account;
    final signedIn = acc.isSignedIn;
    final initial = signedIn && acc.username.isNotEmpty
        ? acc.username.substring(0, 1).toUpperCase()
        : 'Z';

    return ListView(
      padding: const EdgeInsets.fromLTRB(18, 16, 18, 106),
      children: <Widget>[
        const Text(
          '我的',
          style: TextStyle(
            fontSize: 28,
            fontWeight: FontWeight.w800,
            color: _inkDark,
            letterSpacing: -0.5,
          ),
        ),
        const SizedBox(height: 16),
        // Account Management Card
        GestureDetector(
          onTap: widget.onOpenAccount,
          child: Container(
            padding: const EdgeInsets.all(16),
            decoration: _whiteCardDecoration(radius: 20),
            child: Row(
              children: <Widget>[
                Container(
                  width: 48,
                  height: 48,
                  decoration: BoxDecoration(
                    color: signedIn ? _primaryBlue : const Color(0xFFEBF3FF),
                    borderRadius: BorderRadius.circular(15),
                  ),
                  child: Center(
                    child: signedIn
                        ? Text(
                            initial,
                            style: const TextStyle(
                              color: Colors.white,
                              fontSize: 20,
                              fontWeight: FontWeight.w700,
                            ),
                          )
                        : const Icon(Icons.person_outline_rounded, size: 24, color: _primaryBlue),
                  ),
                ),
                const SizedBox(width: 14),
                Expanded(
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: <Widget>[
                      Text(
                        signedIn ? acc.username : '登录 / 注册账号',
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: const TextStyle(
                          fontSize: 16,
                          fontWeight: FontWeight.w700,
                          color: _inkDark,
                        ),
                      ),
                      const SizedBox(height: 3),
                      Row(
                        children: <Widget>[
                          Container(
                            width: 7,
                            height: 7,
                            decoration: BoxDecoration(
                              color: ctrl.cloudSignal.connected
                                  ? const Color(0xFF22C55E)
                                  : const Color(0xFFF59E0B),
                              shape: BoxShape.circle,
                            ),
                          ),
                          const SizedBox(width: 6),
                          Text(
                            signedIn
                                ? (ctrl.cloudSignal.connected ? '云端已连 · P2P 就绪' : '云端重连中...')
                                : '登录后自动同步我的设备',
                            style: const TextStyle(fontSize: 12.5, color: _inkMuted),
                          ),
                        ],
                      ),
                    ],
                  ),
                ),
                const Icon(Icons.chevron_right_rounded, color: Color(0xFF94A3B8)),
              ],
            ),
          ),
        ),
        const SizedBox(height: 10),
        Container(
          padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 10),
          decoration: BoxDecoration(
            color: const Color(0xFFF1F5F9),
            borderRadius: BorderRadius.circular(14),
            border: Border.all(color: const Color(0xFFE2E8F0)),
          ),
          child: const Row(
            children: <Widget>[
              Icon(Icons.smartphone_rounded, size: 16, color: _inkMuted),
              SizedBox(width: 8),
              Expanded(
                child: Text(
                  '当前为移动控制端，仅支持控制电脑（不可被其他设备远控）',
                  style: TextStyle(fontSize: 12, color: Color(0xFF475569)),
                ),
              ),
            ],
          ),
        ),
        const SizedBox(height: 14),
        // Stream & Mobile Control Preferences
        Container(
          decoration: _whiteCardDecoration(radius: 20),
          child: Column(
            children: <Widget>[
              ListTile(
                leading: const Icon(Icons.tune_rounded, color: _primaryBlue),
                title: const Text(
                  '画质与帧率设置',
                  style: TextStyle(fontSize: 14.5, fontWeight: FontWeight.w600, color: _inkDark),
                ),
                subtitle: Text(
                  '${ctrl.followHostResolution ? '跟随被控端' : '${ctrl.streamConfig.width}×${ctrl.streamConfig.height}'} · ${ctrl.streamConfig.fps} FPS',
                  style: const TextStyle(fontSize: 12, color: _inkMuted),
                ),
                trailing: const Icon(Icons.chevron_right_rounded, color: Color(0xFF94A3B8)),
                onTap: widget.onOpenSettings,
              ),
              const Divider(height: 1, indent: 16, endIndent: 16, color: Color(0xFFF1F5F9)),
              ListTile(
                leading: const Icon(Icons.touch_app_outlined, color: _primaryBlue),
                title: const Text(
                  '触控操控模式',
                  style: TextStyle(fontSize: 14.5, fontWeight: FontWeight.w600, color: _inkDark),
                ),
                subtitle: Text(
                  ctrl.touchMode.label,
                  style: const TextStyle(fontSize: 12, color: _inkMuted),
                ),
                trailing: SegmentedButton<TouchInteractionMode>(
                  showSelectedIcon: false,
                  style: const ButtonStyle(
                    visualDensity: VisualDensity.compact,
                    tapTargetSize: MaterialTapTargetSize.shrinkWrap,
                  ),
                  segments: const <ButtonSegment<TouchInteractionMode>>[
                    ButtonSegment<TouchInteractionMode>(
                      value: TouchInteractionMode.directTouch,
                      label: Text('触屏', style: TextStyle(fontSize: 11.5)),
                    ),
                    ButtonSegment<TouchInteractionMode>(
                      value: TouchInteractionMode.trackpadPointer,
                      label: Text('触控板', style: TextStyle(fontSize: 11.5)),
                    ),
                  ],
                  selected: <TouchInteractionMode>{ctrl.touchMode},
                  onSelectionChanged: (Set<TouchInteractionMode> sel) {
                    if (sel.isNotEmpty) ctrl.setTouchMode(sel.first);
                  },
                ),
              ),
              const Divider(height: 1, indent: 16, endIndent: 16, color: Color(0xFFF1F5F9)),
              SwitchListTile(
                secondary: const Icon(Icons.volume_up_outlined, color: _primaryBlue),
                title: const Text(
                  '传输被控端声音',
                  style: TextStyle(fontSize: 14.5, fontWeight: FontWeight.w600, color: _inkDark),
                ),
                subtitle: const Text(
                  '远控时低延迟播放远端系统声音',
                  style: TextStyle(fontSize: 12, color: _inkMuted),
                ),
                value: ctrl.remoteAudioEnabled,
                onChanged: ctrl.setRemoteAudioEnabled,
              ),
              const Divider(height: 1, indent: 16, endIndent: 16, color: Color(0xFFF1F5F9)),
              SwitchListTile(
                secondary: const Icon(Icons.sports_esports_outlined, color: _primaryBlue),
                title: const Text(
                  '游戏悬浮虚拟按键 HUD',
                  style: TextStyle(fontSize: 14.5, fontWeight: FontWeight.w600, color: _inkDark),
                ),
                subtitle: const Text(
                  '远控全屏时叠加可编程触控摇杆与按键',
                  style: TextStyle(fontSize: 12, color: _inkMuted),
                ),
                value: ctrl.hudVisible,
                onChanged: ctrl.setHudVisible,
              ),
            ],
          ),
        ),
        const SizedBox(height: 14),
        // Online Update & Version Card (with Image 1 circular green up-arrow upgrade button)
        GestureDetector(
          onTap: widget.onOpenUpdate,
          child: Container(
            padding: const EdgeInsets.symmetric(horizontal: 16, vertical: 14),
            decoration: _whiteCardDecoration(radius: 20),
            child: Row(
              children: <Widget>[
                if (widget.updater.hasUpdate)
                  UpgradeCircleButton(
                    updater: widget.updater,
                    onTap: widget.onOpenUpdate,
                    size: 36,
                  )
                else
                  Container(
                    width: 36,
                    height: 36,
                    decoration: BoxDecoration(
                      color: const Color(0xFFEFF6FF),
                      borderRadius: BorderRadius.circular(11),
                    ),
                    child: const Icon(
                      Icons.info_outline_rounded,
                      size: 20,
                      color: _primaryBlue,
                    ),
                  ),
                const SizedBox(width: 13),
                Expanded(
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: <Widget>[
                      const Text(
                        '软件版本与在线升级',
                        style: TextStyle(
                          fontSize: 14.5,
                          fontWeight: FontWeight.w600,
                          color: _inkDark,
                        ),
                      ),
                      const SizedBox(height: 2),
                      Text(
                        widget.updater.hasUpdate
                            ? '当前 $kAppVersionLabel · 发现新版本 ${widget.updater.latestRelease?.displayVersion ?? ''}'
                            : '当前版本 $kAppVersionLabel · 点击检查更新',
                        style: TextStyle(
                          fontSize: 12,
                          color: widget.updater.hasUpdate
                              ? const Color(0xFF16A34A)
                              : _inkMuted,
                        ),
                      ),
                    ],
                  ),
                ),
                const Icon(Icons.chevron_right_rounded, color: Color(0xFF94A3B8)),
              ],
            ),
          ),
        ),
      ],
    );
  }

  // ---------------- Shared Helpers ----------------

  BoxDecoration _whiteCardDecoration({double radius = 18}) {
    return BoxDecoration(
      color: Colors.white,
      borderRadius: BorderRadius.circular(radius),
      boxShadow: const <BoxShadow>[
        BoxShadow(
          color: Color(0x0B0F172A),
          blurRadius: 16,
          offset: Offset(0, 4),
        ),
      ],
    );
  }

  Widget _buildTopCircleIconButton({
    required IconData icon,
    required String tooltip,
    required VoidCallback onTap,
  }) {
    return Tooltip(
      message: tooltip,
      child: Material(
        color: Colors.white,
        shape: const CircleBorder(),
        elevation: 0,
        child: InkWell(
          customBorder: const CircleBorder(),
          onTap: onTap,
          child: Container(
            width: 38,
            height: 38,
            decoration: const BoxDecoration(
              shape: BoxShape.circle,
              color: Colors.white,
              boxShadow: <BoxShadow>[
                BoxShadow(
                  color: Color(0x100F172A),
                  blurRadius: 10,
                  offset: Offset(0, 3),
                ),
              ],
            ),
            child: Icon(icon, size: 20, color: const Color(0xFF1E293B)),
          ),
        ),
      ),
    );
  }

  Widget _buildDeviceAvatar(String osTag, bool online) {
    final lower = osTag.toLowerCase();
    final IconData iconData;
    if (lower.contains('mac')) {
      iconData = Icons.laptop_mac_rounded;
    } else if (lower.contains('ipad') || lower.contains('tablet')) {
      iconData = Icons.tablet_android_rounded;
    } else if (isNonControllableMobileOsTag(osTag)) {
      iconData = Icons.smartphone_rounded;
    } else if (lower.contains('linux')) {
      iconData = Icons.computer_rounded;
    } else {
      iconData = Icons.desktop_windows_rounded;
    }
    return Stack(
      clipBehavior: Clip.none,
      children: <Widget>[
        Container(
          width: 46,
          height: 46,
          decoration: BoxDecoration(
            color: const Color(0xFFEEF2F8),
            borderRadius: BorderRadius.circular(13),
          ),
          child: Icon(
            iconData,
            size: 24,
            color: online ? const Color(0xFF475569) : const Color(0xFF94A3B8),
          ),
        ),
        Positioned(
          right: -2,
          bottom: -2,
          child: Container(
            width: 12,
            height: 12,
            decoration: BoxDecoration(
              color: online ? const Color(0xFF22C55E) : const Color(0xFF94A3B8),
              shape: BoxShape.circle,
              border: Border.all(color: Colors.white, width: 2),
            ),
          ),
        ),
      ],
    );
  }

  IconData _smallOsIcon(String osTag) {
    final lower = osTag.toLowerCase();
    if (lower.contains('mac') ||
        lower.contains('ios') ||
        lower.contains('iphone') ||
        lower.contains('ipad')) {
      return Icons.apple_rounded;
    }
    if (lower.contains('android')) return Icons.android_rounded;
    if (lower.contains('phone') || lower.contains('mobile')) {
      return Icons.smartphone_rounded;
    }
    if (lower.contains('linux')) return Icons.terminal_rounded;
    return Icons.window_rounded;
  }
}
