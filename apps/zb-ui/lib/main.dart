import 'dart:async';
import 'dart:io' show Platform;

import 'package:flutter/material.dart';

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

/// ZeroBound on-demand Flutter Impeller UI root.
///
/// In active streaming mode the entire widget tree switches to `Colors.transparent` (`alpha = 0`)
/// so the underlying native hardware video surface (`DirectComposition` / `CAMetalLayer` /
/// Android `SurfaceView`) presents zero-copy frames directly to the OS compositor.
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
      // Anti-stuck-key guarantee: immediately release all pressed keys/mouse buttons on focus loss.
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
            brightness: Brightness.dark,
            colorScheme: ColorScheme.fromSeed(
              seedColor: const Color(0xFF06B6D4),
              brightness: Brightness.dark,
              surface: const Color(0xFF111827),
            ),
            scaffoldBackgroundColor:
                streaming ? Colors.transparent : const Color(0xFF0A0E17),
            canvasColor: streaming ? Colors.transparent : const Color(0xFF111827),
            cardTheme: CardThemeData(
              color: const Color(0xFF131B2E),
              elevation: 0,
              shape: RoundedRectangleBorder(
                borderRadius: BorderRadius.circular(14),
                side: const BorderSide(color: Color(0xFF1E293B)),
              ),
            ),
            inputDecorationTheme: InputDecorationTheme(
              filled: true,
              fillColor: const Color(0xFF0B1120),
              border: OutlineInputBorder(
                borderRadius: BorderRadius.circular(10),
                borderSide: const BorderSide(color: Color(0xFF26334D)),
              ),
              enabledBorder: OutlineInputBorder(
                borderRadius: BorderRadius.circular(10),
                borderSide: const BorderSide(color: Color(0xFF26334D)),
              ),
              focusedBorder: OutlineInputBorder(
                borderRadius: BorderRadius.circular(10),
                borderSide: const BorderSide(color: Color(0xFF22D3EE), width: 1.5),
              ),
            ),
          ),
          home: _ZeroBoundShell(controller: _controller),
        );
      },
    );
  }
}

class _ZeroBoundShell extends StatefulWidget {
  const _ZeroBoundShell({required this.controller});

  final SessionController controller;

  @override
  State<_ZeroBoundShell> createState() => _ZeroBoundShellState();
}

class _ZeroBoundShellState extends State<_ZeroBoundShell> {
  int _tabIndex = 0;
  bool _inViewerOverlay = false;

  void _openViewerOverlay() {
    setState(() => _inViewerOverlay = true);
  }

  void _closeViewerOverlay() {
    setState(() => _inViewerOverlay = false);
  }

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: widget.controller,
      builder: (BuildContext context, _) {
        if (_inViewerOverlay && widget.controller.isStreaming) {
          return ViewerOverlayPage(
            controller: widget.controller,
            onOpenHudEditor: () {
              setState(() {
                _inViewerOverlay = false;
                _tabIndex = 1;
              });
            },
            onOpenTransferPanel: () {
              setState(() {
                _inViewerOverlay = false;
                _tabIndex = 2;
              });
            },
            onOpenSettings: () {
              setState(() {
                _inViewerOverlay = false;
                _tabIndex = 3;
              });
            },
            onDisconnected: _closeViewerOverlay,
          );
        }

        final pages = <Widget>[
          DiscoveryPage(
            controller: widget.controller,
            onEnterStream: _openViewerOverlay,
          ),
          HudEditorPage(controller: widget.controller),
          TransferPanel(controller: widget.controller),
          SettingsPage(controller: widget.controller),
        ];

        final isDesktop = Platform.isWindows || Platform.isMacOS;
        final wideLayout = MediaQuery.of(context).size.width >= 720;
        final daemonOk = widget.controller.daemonConnected;

        if (wideLayout) {
          return Scaffold(
            body: Row(
              children: <Widget>[
                Container(
                  width: 210,
                  decoration: const BoxDecoration(
                    color: Color(0xFF0E1422),
                    border: Border(right: BorderSide(color: Color(0xFF1E293B))),
                  ),
                  child: Column(
                    children: <Widget>[
                      const SizedBox(height: 20),
                      Padding(
                        padding: const EdgeInsets.symmetric(horizontal: 18),
                        child: Row(
                          children: <Widget>[
                            Container(
                              width: 34,
                              height: 34,
                              decoration: BoxDecoration(
                                gradient: const LinearGradient(
                                  colors: <Color>[Color(0xFF06B6D4), Color(0xFF3B82F6)],
                                ),
                                borderRadius: BorderRadius.circular(10),
                              ),
                              child: const Icon(Icons.bolt, color: Colors.white, size: 20),
                            ),
                            const SizedBox(width: 10),
                            const Expanded(
                              child: Column(
                                crossAxisAlignment: CrossAxisAlignment.start,
                                children: <Widget>[
                                  Text(
                                    'ZeroBound',
                                    style: TextStyle(
                                      fontSize: 15,
                                      fontWeight: FontWeight.w700,
                                      letterSpacing: 0.3,
                                    ),
                                  ),
                                  Text(
                                    '零界远程 · 0.1.0',
                                    style: TextStyle(fontSize: 11, color: Colors.white54),
                                  ),
                                ],
                              ),
                            ),
                          ],
                        ),
                      ),
                      const SizedBox(height: 24),
                      _SidebarNavItem(
                        icon: Icons.devices_rounded,
                        label: '设备与直连',
                        selected: _tabIndex == 0,
                        onTap: () => setState(() => _tabIndex = 0),
                      ),
                      _SidebarNavItem(
                        icon: Icons.sports_esports_rounded,
                        label: '游戏 HUD',
                        selected: _tabIndex == 1,
                        onTap: () => setState(() => _tabIndex = 1),
                      ),
                      _SidebarNavItem(
                        icon: Icons.swap_horiz_rounded,
                        label: '文件与剪贴板',
                        selected: _tabIndex == 2,
                        onTap: () => setState(() => _tabIndex = 2),
                      ),
                      _SidebarNavItem(
                        icon: Icons.tune_rounded,
                        label: '画质与键位',
                        selected: _tabIndex == 3,
                        onTap: () => setState(() => _tabIndex = 3),
                      ),
                      const Spacer(),
                      if (widget.controller.isStreaming)
                        Padding(
                          padding: const EdgeInsets.fromLTRB(14, 0, 14, 10),
                          child: SizedBox(
                            width: double.infinity,
                            child: FilledButton.icon(
                              onPressed: _openViewerOverlay,
                              icon: const Icon(Icons.fullscreen, size: 18),
                              label: const Text('返回拉流画面'),
                            ),
                          ),
                        ),
                      Container(
                        margin: const EdgeInsets.fromLTRB(14, 0, 14, 14),
                        padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 10),
                        decoration: BoxDecoration(
                          color: const Color(0xFF131B2E),
                          borderRadius: BorderRadius.circular(10),
                          border: Border.all(color: const Color(0xFF1E293B)),
                        ),
                        child: Row(
                          children: <Widget>[
                            Container(
                              width: 8,
                              height: 8,
                              decoration: BoxDecoration(
                                color: daemonOk ? const Color(0xFF22C55E) : const Color(0xFFF59E0B),
                                shape: BoxShape.circle,
                              ),
                            ),
                            const SizedBox(width: 8),
                            Expanded(
                              child: Text(
                                daemonOk ? '内核在线' : '内核待机',
                                style: const TextStyle(fontSize: 12, color: Colors.white70),
                              ),
                            ),
                            if (isDesktop)
                              InkWell(
                                borderRadius: BorderRadius.circular(6),
                                onTap: () => widget.controller.handleDesktopWindowClose(),
                                child: const Padding(
                                  padding: EdgeInsets.all(4),
                                  child: Icon(Icons.power_settings_new, size: 16, color: Colors.white60),
                                ),
                              ),
                          ],
                        ),
                      ),
                    ],
                  ),
                ),
                Expanded(
                  child: IndexedStack(
                    index: _tabIndex,
                    children: pages,
                  ),
                ),
              ],
            ),
          );
        }

        return Scaffold(
          appBar: AppBar(
            backgroundColor: const Color(0xFF0E1422),
            title: const Row(
              children: <Widget>[
                Icon(Icons.bolt, color: Colors.cyanAccent),
                SizedBox(width: 8),
                Text('ZeroBound 零界远程'),
              ],
            ),
            actions: <Widget>[
              if (widget.controller.isStreaming)
                FilledButton.tonalIcon(
                  onPressed: _openViewerOverlay,
                  icon: const Icon(Icons.fullscreen),
                  label: const Text('返回拉流'),
                ),
              if (isDesktop)
                IconButton(
                  tooltip: '退出 UI 释放显存',
                  onPressed: () => widget.controller.handleDesktopWindowClose(),
                  icon: const Icon(Icons.power_settings_new),
                ),
            ],
          ),
          body: IndexedStack(
            index: _tabIndex,
            children: pages,
          ),
          bottomNavigationBar: NavigationBar(
            selectedIndex: _tabIndex,
            onDestinationSelected: (int idx) => setState(() => _tabIndex = idx),
            destinations: const <NavigationDestination>[
              NavigationDestination(icon: Icon(Icons.devices), label: '设备与直连'),
              NavigationDestination(icon: Icon(Icons.sports_esports), label: '游戏 HUD'),
              NavigationDestination(icon: Icon(Icons.swap_horiz), label: '文件/剪贴板'),
              NavigationDestination(icon: Icon(Icons.tune), label: '画质与键位'),
            ],
          ),
        );
      },
    );
  }
}

class _SidebarNavItem extends StatelessWidget {
  const _SidebarNavItem({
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
    return Padding(
      padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 3),
      child: Material(
        color: selected ? const Color(0xFF16243D) : Colors.transparent,
        borderRadius: BorderRadius.circular(10),
        child: InkWell(
          borderRadius: BorderRadius.circular(10),
          onTap: onTap,
          child: Container(
            padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 11),
            decoration: BoxDecoration(
              borderRadius: BorderRadius.circular(10),
              border: Border.all(
                color: selected ? const Color(0xFF0891B2).withValues(alpha: 0.6) : Colors.transparent,
              ),
            ),
            child: Row(
              children: <Widget>[
                Icon(
                  icon,
                  size: 19,
                  color: selected ? const Color(0xFF22D3EE) : Colors.white60,
                ),
                const SizedBox(width: 11),
                Text(
                  label,
                  style: TextStyle(
                    fontSize: 13,
                    fontWeight: selected ? FontWeight.w600 : FontWeight.w500,
                    color: selected ? Colors.white : Colors.white70,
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
