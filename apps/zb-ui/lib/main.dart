import 'dart:async';
import 'dart:io' show Platform;

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import 'core/ffi_bridge.dart';
import 'core/session_controller.dart';
import 'features/discovery/discovery_page.dart';
import 'features/hud_editor/hud_editor_page.dart';
import 'features/settings/settings_page.dart';
import 'features/transfer/transfer_panel.dart';
import 'features/viewer/viewer_overlay_page.dart';

void main() {
  runZonedGuarded<void>(
    () {
      WidgetsFlutterBinding.ensureInitialized();
      FlutterError.onError = (FlutterErrorDetails details) {
        FlutterError.presentError(details);
      };
      runApp(const ZeroBoundApp());
    },
    (Object error, StackTrace stack) {
      debugPrint('ZeroBound uncaught error: $error');
    },
  );
}

/// ZeroBound on-demand Flutter Impeller UI root styled after clean macOS / UU Remote light UI.
///
/// In active streaming mode the root switches to `Colors.transparent` (`alpha = 0`) so the
/// underlying native GPU video surface or live stream renders cleanly.
class ZeroBoundApp extends StatefulWidget {
  const ZeroBoundApp({super.key});

  @override
  State<ZeroBoundApp> createState() => _ZeroBoundAppState();
}

class _ZeroBoundAppState extends State<ZeroBoundApp> with WidgetsBindingObserver {
  late final SessionController _controller;

  @override
  void initState() {
    super.initState();
    WidgetsBinding.instance.addObserver(this);
    _controller = SessionController();
    unawaited(_controller.initializeDesktopServices());
  }

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    if (state == AppLifecycleState.inactive ||
        state == AppLifecycleState.paused ||
        state == AppLifecycleState.hidden) {
      _controller.releaseAllKeys();
    } else if (state == AppLifecycleState.detached) {
      unawaited(_controller.handleDesktopWindowClose());
    }
  }

  @override
  void dispose() {
    WidgetsBinding.instance.removeObserver(this);
    _controller.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: _controller,
      builder: (BuildContext context, _) {
        final streaming = _controller.isStreaming;
        return MaterialApp(
          title: 'ZeroBound',
          debugShowCheckedModeBanner: false,
          theme: ThemeData(
            useMaterial3: true,
            brightness: Brightness.light,
            colorScheme: ColorScheme.fromSeed(
              seedColor: const Color(0xFF1677FF),
              brightness: Brightness.light,
              surface: Colors.white,
            ),
            scaffoldBackgroundColor: streaming ? Colors.transparent : Colors.white,
            canvasColor: streaming ? Colors.transparent : Colors.white,
            dividerColor: const Color(0xFFE5E7EB),
            cardTheme: CardThemeData(
              color: Colors.white,
              elevation: 0,
              shape: RoundedRectangleBorder(
                borderRadius: BorderRadius.circular(12),
                side: const BorderSide(color: Color(0xFFE5E7EB)),
              ),
            ),
            inputDecorationTheme: InputDecorationTheme(
              filled: true,
              fillColor: const Color(0xFFF9FAFB),
              contentPadding: const EdgeInsets.symmetric(horizontal: 12, vertical: 10),
              border: OutlineInputBorder(
                borderRadius: BorderRadius.circular(8),
                borderSide: const BorderSide(color: Color(0xFFD1D5DB)),
              ),
              enabledBorder: OutlineInputBorder(
                borderRadius: BorderRadius.circular(8),
                borderSide: const BorderSide(color: Color(0xFFD1D5DB)),
              ),
              focusedBorder: OutlineInputBorder(
                borderRadius: BorderRadius.circular(8),
                borderSide: const BorderSide(color: Color(0xFF1677FF), width: 1.5),
              ),
            ),
          ),
          home: _ZeroBoundShell(controller: _controller),
        );
      },
    );
  }
}

enum _MainSection { deviceDetail, allDevices, remoteAssist, transfer, hudEditor }

class _ZeroBoundShell extends StatefulWidget {
  const _ZeroBoundShell({required this.controller});

  final SessionController controller;

  @override
  State<_ZeroBoundShell> createState() => _ZeroBoundShellState();
}

class _ZeroBoundShellState extends State<_ZeroBoundShell> {
  _MainSection _section = _MainSection.remoteAssist;
  String? _selectedHostId;
  bool _inViewerOverlay = false;
  bool _myDevicesExpanded = true;
  bool _assistExpanded = true;

  void _openViewerOverlay() {
    setState(() => _inViewerOverlay = true);
  }

  void _closeViewerOverlay() {
    setState(() => _inViewerOverlay = false);
  }

  void _openSettingsModal() {
    showDialog<void>(
      context: context,
      barrierColor: Colors.black26,
      builder: (BuildContext ctx) => _UuSettingsDialog(controller: widget.controller),
    );
  }

  Future<void> _connectSelectedHost(DiscoveredHost host) async {
    final cfg = widget.controller.streamConfig.copyWith(
      hostId: host.hostId,
      targetAddr: host.address,
      port: host.port,
    );
    final ok = await widget.controller.connectToHost(config: cfg);
    if (ok && mounted) {
      _openViewerOverlay();
    } else if (mounted && widget.controller.lastError != null) {
      ScaffoldMessenger.of(context).showSnackBar(
        SnackBar(content: Text(widget.controller.lastError!)),
      );
    }
  }

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: widget.controller,
      builder: (BuildContext context, _) {
        final ctrl = widget.controller;
        if (_inViewerOverlay && ctrl.isStreaming) {
          return ViewerOverlayPage(
            controller: ctrl,
            onOpenHudEditor: () {
              setState(() {
                _inViewerOverlay = false;
                _section = _MainSection.hudEditor;
              });
            },
            onOpenTransferPanel: () {
              setState(() {
                _inViewerOverlay = false;
                _section = _MainSection.transfer;
              });
            },
            onOpenSettings: _openSettingsModal,
            onDisconnected: _closeViewerOverlay,
          );
        }

        final hosts = ctrl.discoveredHosts;
        // Auto-select first discovered host if user hasn't picked one yet and is on default view.
        DiscoveredHost? selectedHost;
        if (_selectedHostId != null) {
          for (final h in hosts) {
            if (h.hostId == _selectedHostId) {
              selectedHost = h;
              break;
            }
          }
        }
        if (selectedHost == null && hosts.isNotEmpty && _section == _MainSection.deviceDetail) {
          selectedHost = hosts.first;
          _selectedHostId = selectedHost.hostId;
        }

        final isDesktop = Platform.isWindows || Platform.isMacOS;
        final wideLayout = MediaQuery.of(context).size.width >= 720;

        if (wideLayout) {
          return Scaffold(
            backgroundColor: Colors.white,
            body: Row(
              children: <Widget>[
                // Left Sidebar (UU Remote style: #F5F6F8)
                Container(
                  width: 232,
                  decoration: const BoxDecoration(
                    color: Color(0xFFF5F6F8),
                    border: Border(right: BorderSide(color: Color(0xFFE5E7EB))),
                  ),
                  child: Column(
                    children: <Widget>[
                      const SizedBox(height: 16),
                      Expanded(
                        child: ListView(
                          padding: const EdgeInsets.symmetric(horizontal: 10),
                          children: <Widget>[
                            _SidebarGroupHeader(
                              icon: Icons.devices_outlined,
                              title: '我的设备',
                              expanded: _myDevicesExpanded,
                              onTap: () =>
                                  setState(() => _myDevicesExpanded = !_myDevicesExpanded),
                            ),
                            if (_myDevicesExpanded) ...<Widget>[
                              for (final host in hosts)
                                _SidebarDeviceTile(
                                  host: host,
                                  selected: _section == _MainSection.deviceDetail &&
                                      selectedHost?.hostId == host.hostId,
                                  onTap: () {
                                    setState(() {
                                      _selectedHostId = host.hostId;
                                      _section = _MainSection.deviceDetail;
                                    });
                                  },
                                ),
                              if (hosts.isEmpty)
                                Padding(
                                  padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 8),
                                  child: Row(
                                    children: <Widget>[
                                      const SizedBox(
                                        width: 12,
                                        height: 12,
                                        child: CircularProgressIndicator(strokeWidth: 1.6),
                                      ),
                                      const SizedBox(width: 8),
                                      Expanded(
                                        child: Text(
                                          '扫描局域网设备中...',
                                          style: TextStyle(
                                            fontSize: 12,
                                            color: Colors.grey.shade600,
                                          ),
                                        ),
                                      ),
                                    ],
                                  ),
                                ),
                              _SidebarNavRow(
                                icon: Icons.grid_view_rounded,
                                iconColor: const Color(0xFF3B82F6),
                                label: '全部设备',
                                selected: _section == _MainSection.allDevices,
                                onTap: () => setState(() => _section = _MainSection.allDevices),
                              ),
                            ],
                            const SizedBox(height: 14),
                            _SidebarGroupHeader(
                              icon: Icons.workspaces_outline,
                              title: '远程协助',
                              expanded: _assistExpanded,
                              onTap: () => setState(() => _assistExpanded = !_assistExpanded),
                            ),
                            if (_assistExpanded) ...<Widget>[
                              _SidebarNavRow(
                                icon: Icons.cast_connected_rounded,
                                iconColor: const Color(0xFF1677FF),
                                label: '开始协助',
                                selected: _section == _MainSection.remoteAssist,
                                onTap: () => setState(() => _section = _MainSection.remoteAssist),
                              ),
                              _SidebarNavRow(
                                icon: Icons.folder_copy_outlined,
                                iconColor: const Color(0xFF2563EB),
                                label: '文件与剪贴板',
                                selected: _section == _MainSection.transfer,
                                onTap: () => setState(() => _section = _MainSection.transfer),
                              ),
                              _SidebarNavRow(
                                icon: Icons.sports_esports_outlined,
                                iconColor: const Color(0xFF0EA5E9),
                                label: '游戏 HUD',
                                selected: _section == _MainSection.hudEditor,
                                onTap: () => setState(() => _section = _MainSection.hudEditor),
                              ),
                            ],
                          ],
                        ),
                      ),
                      // Bottom local agent status bar
                      Container(
                        padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 10),
                        decoration: const BoxDecoration(
                          border: Border(top: BorderSide(color: Color(0xFFE5E7EB))),
                        ),
                        child: Row(
                          children: <Widget>[
                            Container(
                              width: 8,
                              height: 8,
                              decoration: BoxDecoration(
                                color: ctrl.daemonConnected
                                    ? const Color(0xFF22C55E)
                                    : const Color(0xFFF59E0B),
                                shape: BoxShape.circle,
                              ),
                            ),
                            const SizedBox(width: 8),
                            Expanded(
                              child: Column(
                                crossAxisAlignment: CrossAxisAlignment.start,
                                mainAxisSize: MainAxisSize.min,
                                children: <Widget>[
                                  Text(
                                    ctrl.daemonConnected ? '本机已就绪' : '守护进程待机',
                                    style: const TextStyle(
                                      fontSize: 12,
                                      fontWeight: FontWeight.w600,
                                      color: Color(0xFF1F2937),
                                    ),
                                  ),
                                  Text(
                                    ctrl.localLanIp,
                                    style: const TextStyle(
                                      fontSize: 11,
                                      color: Color(0xFF6B7280),
                                    ),
                                  ),
                                ],
                              ),
                            ),
                            IconButton(
                              tooltip: '设置',
                              visualDensity: VisualDensity.compact,
                              icon: const Icon(Icons.settings_outlined, size: 18),
                              color: const Color(0xFF4B5563),
                              onPressed: _openSettingsModal,
                            ),
                            if (isDesktop)
                              IconButton(
                                tooltip: '退出',
                                visualDensity: VisualDensity.compact,
                                icon: const Icon(Icons.power_settings_new_rounded, size: 18),
                                color: const Color(0xFF6B7280),
                                onPressed: () => unawaited(ctrl.handleDesktopWindowClose()),
                              ),
                          ],
                        ),
                      ),
                    ],
                  ),
                ),

                // Right Content Area
                Expanded(
                  child: _buildRightContent(ctrl, selectedHost),
                ),
              ],
            ),
          );
        }

        // Compact mobile layout
        return Scaffold(
          appBar: AppBar(
            title: const Text('ZeroBound'),
            actions: <Widget>[
              IconButton(
                icon: const Icon(Icons.settings_outlined),
                onPressed: _openSettingsModal,
              ),
            ],
          ),
          body: DiscoveryPage(
            controller: ctrl,
            onEnterStream: _openViewerOverlay,
          ),
        );
      },
    );
  }

  Widget _buildRightContent(SessionController ctrl, DiscoveredHost? selectedHost) {
    switch (_section) {
      case _MainSection.deviceDetail:
        if (selectedHost != null) {
          return _UuDeviceDetailPane(
            controller: ctrl,
            host: selectedHost,
            onEnterDesktop: () => unawaited(_connectSelectedHost(selectedHost)),
            onOpenTransfer: () => setState(() => _section = _MainSection.transfer),
            onOpenHud: () => setState(() => _section = _MainSection.hudEditor),
            onOpenSettings: _openSettingsModal,
            onRefreshScan: () {
              ctrl.triggerLanScan();
              unawaited(ctrl.refreshLocalDaemonStatus());
            },
          );
        }
        return DiscoveryPage(
          controller: ctrl,
          onEnterStream: _openViewerOverlay,
        );
      case _MainSection.allDevices:
      case _MainSection.remoteAssist:
        return DiscoveryPage(
          controller: ctrl,
          onEnterStream: _openViewerOverlay,
        );
      case _MainSection.transfer:
        return TransferPanel(controller: ctrl);
      case _MainSection.hudEditor:
        return HudEditorPage(controller: ctrl);
    }
  }
}

class _SidebarGroupHeader extends StatelessWidget {
  const _SidebarGroupHeader({
    required this.icon,
    required this.title,
    required this.expanded,
    required this.onTap,
  });

  final IconData icon;
  final String title;
  final bool expanded;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    return InkWell(
      borderRadius: BorderRadius.circular(8),
      onTap: onTap,
      child: Padding(
        padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 7),
        child: Row(
          children: <Widget>[
            Icon(icon, size: 16, color: const Color(0xFF4B5563)),
            const SizedBox(width: 8),
            Expanded(
              child: Text(
                title,
                style: const TextStyle(
                  fontSize: 13,
                  fontWeight: FontWeight.w600,
                  color: Color(0xFF374151),
                ),
              ),
            ),
            Icon(
              expanded ? Icons.keyboard_arrow_up_rounded : Icons.keyboard_arrow_down_rounded,
              size: 16,
              color: const Color(0xFF6B7280),
            ),
          ],
        ),
      ),
    );
  }
}

class _SidebarDeviceTile extends StatelessWidget {
  const _SidebarDeviceTile({
    required this.host,
    required this.selected,
    required this.onTap,
  });

  final DiscoveredHost host;
  final bool selected;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    final isMac = host.osTag.toLowerCase().contains('mac');
    return Padding(
      padding: const EdgeInsets.symmetric(vertical: 2),
      child: Material(
        color: selected ? const Color(0xFFE5E7EB) : Colors.transparent,
        borderRadius: BorderRadius.circular(8),
        child: InkWell(
          borderRadius: BorderRadius.circular(8),
          onTap: onTap,
          child: Padding(
            padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 8),
            child: Row(
              children: <Widget>[
                Container(
                  width: 6,
                  height: 6,
                  decoration: const BoxDecoration(
                    color: Color(0xFF22C55E),
                    shape: BoxShape.circle,
                  ),
                ),
                const SizedBox(width: 8),
                Container(
                  width: 22,
                  height: 22,
                  decoration: BoxDecoration(
                    color: isMac ? const Color(0xFF9CA3AF) : const Color(0xFF2563EB),
                    borderRadius: BorderRadius.circular(5),
                  ),
                  child: Icon(
                    isMac ? Icons.laptop_mac : Icons.window_rounded,
                    size: 14,
                    color: Colors.white,
                  ),
                ),
                const SizedBox(width: 9),
                Expanded(
                  child: Text(
                    host.displayName,
                    maxLines: 1,
                    overflow: TextOverflow.ellipsis,
                    style: TextStyle(
                      fontSize: 13,
                      fontWeight: selected ? FontWeight.w600 : FontWeight.w400,
                      color: const Color(0xFF111827),
                    ),
                  ),
                ),
              ],
            ),
          ),
        ),
      ),
    );
  }
}

class _SidebarNavRow extends StatelessWidget {
  const _SidebarNavRow({
    required this.icon,
    required this.iconColor,
    required this.label,
    required this.selected,
    required this.onTap,
  });

  final IconData icon;
  final Color iconColor;
  final String label;
  final bool selected;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    return Padding(
      padding: const EdgeInsets.symmetric(vertical: 2),
      child: Material(
        color: selected ? const Color(0xFFE5E7EB) : Colors.transparent,
        borderRadius: BorderRadius.circular(8),
        child: InkWell(
          borderRadius: BorderRadius.circular(8),
          onTap: onTap,
          child: Padding(
            padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 8),
            child: Row(
              children: <Widget>[
                Icon(icon, size: 17, color: iconColor),
                const SizedBox(width: 10),
                Expanded(
                  child: Text(
                    label,
                    style: TextStyle(
                      fontSize: 13,
                      fontWeight: selected ? FontWeight.w600 : FontWeight.w400,
                      color: const Color(0xFF1F2937),
                    ),
                  ),
                ),
              ],
            ),
          ),
        ),
      ),
    );
  }
}

/// UU Remote-style Device Detail Pane with Hero "进入桌面 ->" preview card & 4-column action bar.
class _UuDeviceDetailPane extends StatelessWidget {
  const _UuDeviceDetailPane({
    required this.controller,
    required this.host,
    required this.onEnterDesktop,
    required this.onOpenTransfer,
    required this.onOpenHud,
    required this.onOpenSettings,
    required this.onRefreshScan,
  });

  final SessionController controller;
  final DiscoveredHost host;
  final VoidCallback onEnterDesktop;
  final VoidCallback onOpenTransfer;
  final VoidCallback onOpenHud;
  final VoidCallback onOpenSettings;
  final VoidCallback onRefreshScan;

  @override
  Widget build(BuildContext context) {
    final connecting = controller.lifecycle == SessionLifecycleState.connecting;
    return Column(
      children: <Widget>[
        // Top Header Bar
        Container(
          height: 58,
          padding: const EdgeInsets.symmetric(horizontal: 24),
          decoration: const BoxDecoration(
            color: Colors.white,
            border: Border(bottom: BorderSide(color: Color(0xFFF3F4F6))),
          ),
          child: Row(
            children: <Widget>[
              Container(
                padding: const EdgeInsets.symmetric(horizontal: 9, vertical: 3),
                decoration: BoxDecoration(
                  color: const Color(0xFF111827),
                  borderRadius: BorderRadius.circular(20),
                ),
                child: const Row(
                  mainAxisSize: MainAxisSize.min,
                  children: <Widget>[
                    Icon(Icons.circle, size: 7, color: Color(0xFF22C55E)),
                    SizedBox(width: 5),
                    Text(
                      '在线',
                      style: TextStyle(
                        color: Colors.white,
                        fontSize: 11.5,
                        fontWeight: FontWeight.w600,
                      ),
                    ),
                  ],
                ),
              ),
              const SizedBox(width: 10),
              Text(
                host.displayName,
                style: const TextStyle(
                  fontSize: 16,
                  fontWeight: FontWeight.w700,
                  color: Color(0xFF111827),
                ),
              ),
              const SizedBox(width: 10),
              Text(
                '${host.address}:${host.port} · ${host.osTag}',
                style: const TextStyle(fontSize: 12, color: Color(0xFF6B7280)),
              ),
              const Spacer(),
              // Floating right action pill (UU style)
              Container(
                padding: const EdgeInsets.symmetric(horizontal: 6, vertical: 3),
                decoration: BoxDecoration(
                  color: const Color(0xFFF9FAFB),
                  borderRadius: BorderRadius.circular(24),
                  border: Border.all(color: const Color(0xFFE5E7EB)),
                ),
                child: Row(
                  mainAxisSize: MainAxisSize.min,
                  children: <Widget>[
                    IconButton(
                      tooltip: '扫描刷新',
                      visualDensity: VisualDensity.compact,
                      icon: const Icon(Icons.refresh_rounded, size: 18),
                      onPressed: onRefreshScan,
                    ),
                    IconButton(
                      tooltip: '文件传输',
                      visualDensity: VisualDensity.compact,
                      icon: const Icon(Icons.folder_open_rounded, size: 18),
                      onPressed: onOpenTransfer,
                    ),
                    IconButton(
                      tooltip: '设置',
                      visualDensity: VisualDensity.compact,
                      icon: const Icon(Icons.tune_rounded, size: 18),
                      onPressed: onOpenSettings,
                    ),
                  ],
                ),
              ),
            ],
          ),
        ),

        // Main Scrollable Body
        Expanded(
          child: SingleChildScrollView(
            padding: const EdgeInsets.fromLTRB(28, 22, 28, 28),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: <Widget>[
                // Hero Preview Card + Attached 4-Column Action Bar
                Container(
                  decoration: BoxDecoration(
                    color: Colors.white,
                    borderRadius: BorderRadius.circular(14),
                    border: Border.all(color: const Color(0xFFE5E7EB)),
                    boxShadow: const <BoxShadow>[
                      BoxShadow(
                        color: Color(0x0A000000),
                        blurRadius: 16,
                        offset: Offset(0, 4),
                      ),
                    ],
                  ),
                  clipBehavior: Clip.antiAlias,
                  child: Column(
                    children: <Widget>[
                      // Frosted Blue Bloom Wallpaper Area
                      InkWell(
                        onTap: connecting ? null : onEnterDesktop,
                        child: Container(
                          height: 245,
                          width: double.infinity,
                          decoration: const BoxDecoration(
                            gradient: LinearGradient(
                              begin: Alignment.topLeft,
                              end: Alignment.bottomRight,
                              colors: <Color>[
                                Color(0xFF93C5FD),
                                Color(0xFF2563EB),
                                Color(0xFF1D4ED8),
                                Color(0xFF60A5FA),
                              ],
                              stops: <double>[0.0, 0.42, 0.7, 1.0],
                            ),
                          ),
                          child: Stack(
                            children: <Widget>[
                              // Subtle radial bloom glow
                              Positioned.fill(
                                child: DecoratedBox(
                                  decoration: BoxDecoration(
                                    gradient: RadialGradient(
                                      center: const Alignment(0.15, -0.1),
                                      radius: 0.85,
                                      colors: <Color>[
                                        const Color(0xFF1E40AF).withAlpha(180),
                                        Colors.transparent,
                                      ],
                                    ),
                                  ),
                                ),
                              ),
                              Align(
                                alignment: const Alignment(0, 0.62),
                                child: Container(
                                  padding: const EdgeInsets.symmetric(
                                    horizontal: 22,
                                    vertical: 10,
                                  ),
                                  decoration: BoxDecoration(
                                    color: Colors.black.withAlpha(70),
                                    borderRadius: BorderRadius.circular(24),
                                    border: Border.all(color: Colors.white.withAlpha(75)),
                                  ),
                                  child: Row(
                                    mainAxisSize: MainAxisSize.min,
                                    children: <Widget>[
                                      if (connecting) ...<Widget>[
                                        const SizedBox(
                                          width: 15,
                                          height: 15,
                                          child: CircularProgressIndicator(
                                            strokeWidth: 2,
                                            color: Colors.white,
                                          ),
                                        ),
                                        const SizedBox(width: 10),
                                        const Text(
                                          '正在连接...',
                                          style: TextStyle(
                                            color: Colors.white,
                                            fontSize: 15,
                                            fontWeight: FontWeight.w600,
                                          ),
                                        ),
                                      ] else ...<Widget>[
                                        const Text(
                                          '进入桌面',
                                          style: TextStyle(
                                            color: Colors.white,
                                            fontSize: 15.5,
                                            fontWeight: FontWeight.w600,
                                            letterSpacing: 0.4,
                                          ),
                                        ),
                                        const SizedBox(width: 8),
                                        const Icon(
                                          Icons.arrow_forward_rounded,
                                          color: Colors.white,
                                          size: 18,
                                        ),
                                      ],
                                    ],
                                  ),
                                ),
                              ),
                            ],
                          ),
                        ),
                      ),

                      // Attached Action Strip
                      Container(
                        height: 52,
                        color: Colors.white,
                        child: Row(
                          children: <Widget>[
                            _HeroActionCell(
                              icon: Icons.drive_file_move_outline,
                              label: '文件传输',
                              onTap: onOpenTransfer,
                            ),
                            const VerticalDivider(width: 1, indent: 14, endIndent: 14),
                            _HeroActionCell(
                              icon: Icons.play_circle_outline_rounded,
                              label: '进入远控',
                              onTap: onEnterDesktop,
                            ),
                            const VerticalDivider(width: 1, indent: 14, endIndent: 14),
                            _HeroActionCell(
                              icon: Icons.sports_esports_outlined,
                              label: '游戏 HUD',
                              onTap: onOpenHud,
                            ),
                            const VerticalDivider(width: 1, indent: 14, endIndent: 14),
                            _HeroActionCell(
                              icon: Icons.tune_rounded,
                              label: '画质与键位',
                              onTap: onOpenSettings,
                            ),
                          ],
                        ),
                      ),
                    ],
                  ),
                ),

                const SizedBox(height: 26),
                const Text(
                  '本机信息与快速启动',
                  style: TextStyle(
                    fontSize: 14,
                    fontWeight: FontWeight.w700,
                    color: Color(0xFF111827),
                  ),
                ),
                const SizedBox(height: 12),

                // Local Device Code Quick Card
                Container(
                  width: double.infinity,
                  padding: const EdgeInsets.all(18),
                  decoration: BoxDecoration(
                    color: const Color(0xFFF9FAFB),
                    borderRadius: BorderRadius.circular(12),
                    border: Border.all(color: const Color(0xFFE5E7EB)),
                  ),
                  child: Row(
                    children: <Widget>[
                      Expanded(
                        child: Column(
                          crossAxisAlignment: CrossAxisAlignment.start,
                          children: <Widget>[
                            const Text(
                              '本机 9 位设备码',
                              style: TextStyle(fontSize: 12, color: Color(0xFF6B7280)),
                            ),
                            const SizedBox(height: 4),
                            Text(
                              controller.localDaemonStatus?.formattedDeviceCode ?? '--- --- ---',
                              style: const TextStyle(
                                fontSize: 20,
                                fontWeight: FontWeight.w700,
                                letterSpacing: 1.2,
                                color: Color(0xFF111827),
                              ),
                            ),
                          ],
                        ),
                      ),
                      Expanded(
                        child: Column(
                          crossAxisAlignment: CrossAxisAlignment.start,
                          children: <Widget>[
                            const Text(
                              '动态 6 位配对 PIN',
                              style: TextStyle(fontSize: 12, color: Color(0xFF6B7280)),
                            ),
                            const SizedBox(height: 4),
                            Text(
                              controller.localDaemonStatus?.currentPin ?? '------',
                              style: const TextStyle(
                                fontSize: 20,
                                fontWeight: FontWeight.w700,
                                letterSpacing: 2.0,
                                color: Color(0xFF1677FF),
                              ),
                            ),
                          ],
                        ),
                      ),
                      OutlinedButton.icon(
                        icon: const Icon(Icons.copy_rounded, size: 15),
                        label: const Text('复制'),
                        onPressed: () {
                          final code =
                              controller.localDaemonStatus?.formattedDeviceCode ?? '';
                          final pin = controller.localDaemonStatus?.currentPin ?? '';
                          if (code.isNotEmpty) {
                            Clipboard.setData(ClipboardData(text: '$code / PIN: $pin'));
                            ScaffoldMessenger.of(context).showSnackBar(
                              const SnackBar(content: Text('已复制本机设备码与 PIN')),
                            );
                          }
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
    );
  }
}

class _HeroActionCell extends StatelessWidget {
  const _HeroActionCell({
    required this.icon,
    required this.label,
    required this.onTap,
  });

  final IconData icon;
  final String label;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    return Expanded(
      child: InkWell(
        onTap: onTap,
        child: Center(
          child: Row(
            mainAxisSize: MainAxisSize.min,
            children: <Widget>[
              Icon(icon, size: 16, color: const Color(0xFF374151)),
              const SizedBox(width: 6),
              Text(
                label,
                style: const TextStyle(
                  fontSize: 13,
                  fontWeight: FontWeight.w500,
                  color: Color(0xFF1F2937),
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }
}

/// UU Remote-style 4-Tab Light Settings Dialog (常规 / 安全 / 键盘 / 网络).
class _UuSettingsDialog extends StatefulWidget {
  const _UuSettingsDialog({required this.controller});

  final SessionController controller;

  @override
  State<_UuSettingsDialog> createState() => _UuSettingsDialogState();
}

class _UuSettingsDialogState extends State<_UuSettingsDialog> {
  int _tab = 2; // Default to 键盘 or 常规

  @override
  Widget build(BuildContext context) {
    return Dialog(
      backgroundColor: Colors.white,
      surfaceTintColor: Colors.white,
      shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(16)),
      child: SizedBox(
        width: 640,
        height: 540,
        child: Column(
          children: <Widget>[
            // Top Title + 4 Icon Tabs
            Padding(
              padding: const EdgeInsets.fromLTRB(20, 14, 14, 10),
              child: Row(
                children: <Widget>[
                  const Spacer(),
                  const Text(
                    '设置',
                    style: TextStyle(
                      fontSize: 15,
                      fontWeight: FontWeight.w700,
                      color: Color(0xFF111827),
                    ),
                  ),
                  const Spacer(),
                  IconButton(
                    visualDensity: VisualDensity.compact,
                    icon: const Icon(Icons.close_rounded, size: 18),
                    onPressed: () => Navigator.of(context).pop(),
                  ),
                ],
              ),
            ),
            Row(
              mainAxisAlignment: MainAxisAlignment.center,
              children: <Widget>[
                _SettingsTopTab(
                  icon: Icons.settings_outlined,
                  label: '常规',
                  selected: _tab == 0,
                  onTap: () => setState(() => _tab = 0),
                ),
                _SettingsTopTab(
                  icon: Icons.lock_outline_rounded,
                  label: '安全',
                  selected: _tab == 1,
                  onTap: () => setState(() => _tab = 1),
                ),
                _SettingsTopTab(
                  icon: Icons.keyboard_alt_outlined,
                  label: '键盘',
                  selected: _tab == 2,
                  onTap: () => setState(() => _tab = 2),
                ),
                _SettingsTopTab(
                  icon: Icons.language_rounded,
                  label: '网络',
                  selected: _tab == 3,
                  onTap: () => setState(() => _tab = 3),
                ),
              ],
            ),
            const Divider(height: 1),
            Expanded(
              child: _tab == 2
                  ? _buildKeyboardTab()
                  : SettingsPage(controller: widget.controller),
            ),
          ],
        ),
      ),
    );
  }

  Widget _buildKeyboardTab() {
    const shortcuts = <(String, List<String>)>[
      ('使用被控端鼠标 / 解锁鼠标', <String>['⌃', '⌥', '↩']),
      ('被控时解除防窥隐私屏', <String>['⌃', '⌥', 'P']),
      ('切换上一个屏幕', <String>['⌥', '⌘', 'B']),
      ('切换下一个屏幕', <String>['⌥', '⌘', 'N']),
      ('显示 / 隐藏游戏悬浮 HUD', <String>['⌃', '⌥', 'G']),
      ('发送 Ctrl+Alt+Delete 组合键', <String>['⌃', '⌥', '⌦']),
    ];

    return ListView(
      padding: const EdgeInsets.all(22),
      children: <Widget>[
        const Text(
          '功能快捷键',
          style: TextStyle(fontSize: 13.5, fontWeight: FontWeight.w700, color: Color(0xFF111827)),
        ),
        const SizedBox(height: 4),
        const Text(
          '按下以下快捷键时，仅在本地触发对应功能，不会发送到被控端。',
          style: TextStyle(fontSize: 12, color: Color(0xFF6B7280)),
        ),
        const SizedBox(height: 12),
        Container(
          decoration: BoxDecoration(
            color: const Color(0xFFF9FAFB),
            borderRadius: BorderRadius.circular(12),
            border: Border.all(color: const Color(0xFFE5E7EB)),
          ),
          child: Column(
            children: <Widget>[
              for (int i = 0; i < shortcuts.length; i++) ...<Widget>[
                Padding(
                  padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 10),
                  child: Row(
                    children: <Widget>[
                      Expanded(
                        child: Text(
                          shortcuts[i].$1,
                          style: const TextStyle(fontSize: 13, color: Color(0xFF1F2937)),
                        ),
                      ),
                      for (final key in shortcuts[i].$2)
                        Container(
                          margin: const EdgeInsets.only(left: 5),
                          padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 3),
                          decoration: BoxDecoration(
                            color: const Color(0xFFE0F2FE),
                            borderRadius: BorderRadius.circular(5),
                          ),
                          child: Text(
                            key,
                            style: const TextStyle(
                              fontSize: 12,
                              fontWeight: FontWeight.w600,
                              color: Color(0xFF0284C7),
                            ),
                          ),
                        ),
                    ],
                  ),
                ),
                if (i < shortcuts.length - 1) const Divider(height: 1, indent: 14, endIndent: 14),
              ],
            ],
          ),
        ),
      ],
    );
  }
}

class _SettingsTopTab extends StatelessWidget {
  const _SettingsTopTab({
    required this.icon,
    required this.label,
    required this.selected,
    required this.onTap,
  });

  final IconData icon;
  final String label;
  final bool selected;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    final fg = selected ? const Color(0xFF1677FF) : const Color(0xFF6B7280);
    return InkWell(
      borderRadius: BorderRadius.circular(10),
      onTap: onTap,
      child: Container(
        width: 68,
        padding: const EdgeInsets.symmetric(vertical: 8),
        margin: const EdgeInsets.symmetric(horizontal: 6, vertical: 4),
        decoration: BoxDecoration(
          color: selected ? const Color(0xFFF0F7FF) : Colors.transparent,
          borderRadius: BorderRadius.circular(10),
        ),
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: <Widget>[
            Icon(icon, size: 22, color: fg),
            const SizedBox(height: 4),
            Text(
              label,
              style: TextStyle(
                fontSize: 12,
                fontWeight: selected ? FontWeight.w600 : FontWeight.w400,
                color: fg,
              ),
            ),
          ],
        ),
      ),
    );
  }
}
