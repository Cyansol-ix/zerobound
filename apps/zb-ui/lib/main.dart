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
  WidgetsFlutterBinding.ensureInitialized();
  runApp(const ZeroBoundApp());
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
            ),
            scaffoldBackgroundColor:
                streaming ? Colors.transparent : const Color(0xFF090E1A),
            canvasColor: streaming ? Colors.transparent : const Color(0xFF0F172A),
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
        return Scaffold(
          appBar: AppBar(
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
                  label: const Text('返回透明拉流层'),
                ),
              if (isDesktop)
                IconButton(
                  tooltip: '退出 UI 释放显存 (<= 1000 ms exit(0))',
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
              NavigationDestination(
                icon: Icon(Icons.devices),
                label: '发现与直连',
              ),
              NavigationDestination(
                icon: Icon(Icons.sports_esports),
                label: '游戏 HUD',
              ),
              NavigationDestination(
                icon: Icon(Icons.swap_horiz),
                label: '文件/剪贴板',
              ),
              NavigationDestination(
                icon: Icon(Icons.tune),
                label: '画质与键位',
              ),
            ],
          ),
        );
      },
    );
  }
}
