import 'dart:async';
import 'dart:io' show Platform, exit;

import 'package:flutter/material.dart';

import 'core/app_updater.dart';
import 'core/app_version.dart';
import 'core/cloud_signal_client.dart';
import 'core/p2p_ffi.dart';
import 'core/session_controller.dart';
import 'core/update_widgets.dart';
import 'core/win_native_viewer.dart';
import 'features/discovery/all_devices_page.dart';
import 'features/discovery/discovery_page.dart';
import 'features/mobile/mobile_shell_page.dart';
import 'features/settings/settings_page.dart';
import 'features/viewer/mobile_viewer_overlay.dart';
import 'features/viewer/viewer_overlay_page.dart';

class _ViewerLaunchArgs {
  const _ViewerLaunchArgs({
    required this.host,
    required this.port,
    required this.displayName,
    this.pin,
    this.isP2p = false,
    this.viewOnly = false,
    this.signalUrl = '',
    this.accountToken = '',
    this.targetDeviceId = '',
    this.targetCode9 = 0,
    this.remoteOs = '',
  });

  final String host;
  final int port;
  final String displayName;
  final String? pin;
  final bool isP2p;
  final bool viewOnly;
  final String signalUrl;
  final String accountToken;
  final String targetDeviceId;
  final int targetCode9;
  final String remoteOs;

  static _ViewerLaunchArgs? parse(List<String> args) {
    final env = Platform.environment;
    if (env['ZB_VIEWER_MODE'] == '1') {
      return _ViewerLaunchArgs(
        host: env['ZB_VIEWER_HOST'] ?? '127.0.0.1',
        port: int.tryParse(env['ZB_VIEWER_PORT'] ?? '') ?? 47990,
        displayName: env['ZB_VIEWER_NAME'] ?? '远程桌面',
        pin: env['ZB_VIEWER_PIN'],
        isP2p: env['ZB_VIEWER_P2P'] == '1',
        viewOnly: env['ZB_VIEWER_VIEW_ONLY'] == '1',
        signalUrl: env['ZB_VIEWER_SIGNAL_URL'] ?? '',
        accountToken: env['ZB_VIEWER_ACCOUNT_TOKEN'] ?? '',
        targetDeviceId: env['ZB_VIEWER_TARGET_DEVICE_ID'] ?? '',
        targetCode9: int.tryParse(env['ZB_VIEWER_TARGET_CODE9'] ?? '') ?? 0,
        remoteOs: env['ZB_VIEWER_REMOTE_OS'] ?? '',
      );
    }
    if (!args.contains('--viewer')) return null;
    String host = '127.0.0.1';
    int port = 47990;
    String name = '远程桌面';
    String? pin;
    bool viewOnly = args.contains('--view-only');
    for (final arg in args) {
      if (arg.startsWith('--host=')) {
        host = arg.substring('--host='.length);
      } else if (arg.startsWith('--port=')) {
        port = int.tryParse(arg.substring('--port='.length)) ?? 47990;
      } else if (arg.startsWith('--name=')) {
        name = arg.substring('--name='.length);
      } else if (arg.startsWith('--pin=')) {
        pin = arg.substring('--pin='.length);
      }
    }
    return _ViewerLaunchArgs(
      host: host,
      port: port,
      displayName: name,
      pin: pin,
      viewOnly: viewOnly,
    );
  }
}

void main(List<String> args) {
  runZonedGuarded<void>(
    () {
      WidgetsFlutterBinding.ensureInitialized();
      FlutterError.onError = (FlutterErrorDetails details) {
        FlutterError.presentError(details);
      };
      final viewerArgs = _ViewerLaunchArgs.parse(args);
      if (viewerArgs != null) {
        runApp(_StandaloneViewerApp(launchArgs: viewerArgs));
      } else {
        final startHidden = args.contains('--autostart');
        runApp(ZeroBoundApp(startHidden: startHidden));
      }
    },
    (Object error, StackTrace stack) {
      debugPrint('ZeroBound uncaught error: $error');
    },
  );
}

/// Dedicated independent OS window for a live remote desktop session (`--viewer`),
/// mirroring UU Remote's multi-window architecture.
class _StandaloneViewerApp extends StatefulWidget {
  const _StandaloneViewerApp({required this.launchArgs});

  final _ViewerLaunchArgs launchArgs;

  @override
  State<_StandaloneViewerApp> createState() => _StandaloneViewerAppState();
}

class _StandaloneViewerAppState extends State<_StandaloneViewerApp>
    with WidgetsBindingObserver {
  late final SessionController _controller;
  bool _connectFinished = false;
  bool _restoreWinFullscreen = false;
  String _connectStatusText = '';
  String? _p2pError;
  ClientP2pTunnel? _p2pTunnel;
  Timer? _p2pPollTimer;
  String _resolvedPeerName = '';

  @override
  void initState() {
    super.initState();
    WidgetsBinding.instance.addObserver(this);
    _resolvedPeerName = widget.launchArgs.displayName;
    // Restore Windows viewer window geometry independently BEFORE native video child attaches!
    _restoreWinFullscreen = WinNativeViewer.initWindowState(isViewer: true);
    // SessionController automatically loads persisted ViewerPrefs from disk so every new
    // remote window retains the user's saved resolution, FPS, quality, Super Screen & HUD!
    _controller = SessionController();
    if (widget.launchArgs.remoteOs.isNotEmpty) {
      _controller.setRemoteOsHint(widget.launchArgs.remoteOs);
    }
    if (widget.launchArgs.viewOnly) {
      _controller.setViewOnlyMode(true);
    }
    unawaited(_startSession());
  }

  Future<void> _startSession() async {
    final a = widget.launchArgs;
    _p2pError = null;
    _p2pPollTimer?.cancel();
    _p2pPollTimer = null;
    if (_p2pTunnel != null) {
      await _p2pTunnel!.close();
      _p2pTunnel = null;
    }
    if (a.isP2p) {
      if (mounted) {
        setState(() => _connectStatusText = '正在初始化跨网 P2P 打洞引擎...');
      }
      try {
        final tunnel = await CloudSignalClient.connectClientP2p(
          signalUrl: a.signalUrl,
          accountToken: a.accountToken,
          targetDeviceId: a.targetDeviceId,
          targetCode9: a.targetCode9,
          pinCode: a.pin ?? '',
          fallbackDisplayName: a.displayName,
          onProgress: (String txt) {
            if (mounted) setState(() => _connectStatusText = txt);
          },
        );
        _p2pTunnel = tunnel;
        _resolvedPeerName = tunnel.peerDisplayName;
        if (mounted) {
          setState(() => _connectStatusText = '加密通道已就绪，正在拉起零拷贝硬件画面...');
        }
        final cfg = _controller.streamConfig.copyWith(
          hostId: 'p2p-${a.targetDeviceId.isNotEmpty ? a.targetDeviceId : a.targetCode9}',
          targetAddr: '127.0.0.1',
          port: tunnel.localTunnelPort,
        );
        final ok = await _controller.connectToHost(
          config: cfg,
          pinCode: a.pin,
          linkBadgeOverride: tunnel.linkBadge,
        );
        if (!ok) {
          await tunnel.close();
          _p2pTunnel = null;
        } else {
          _controller.updateExternalP2pTelemetry(tunnel.linkBadge, tunnel.rttMs);

          // Poll P2P link status every 1s to surface live RTT & 30s Relay -> P2P 0-RTT upgrades
          _p2pPollTimer?.cancel();
          _p2pPollTimer = Timer.periodic(const Duration(seconds: 1), (_) {
            final active = _p2pTunnel;
            if (active == null) return;
            final st = P2pFfi.pollStatus(active.sessionHandle);
            if (st.ok) {
              _controller.updateExternalP2pTelemetry(st.linkBadge, st.rttMs);
              if (st.upgradedToP2p && active.relayBridge != null) {
                unawaited(active.relayBridge!.close());
                active.relayBridge = null;
              }
            }
          });
        }
      } on Object catch (err) {
        _p2pError = err.toString().replaceFirst('Bad state: ', '');
      }
    } else {
      final cfg = _controller.streamConfig.copyWith(
        hostId: 'viewer-${a.host}',
        targetAddr: a.host,
        port: a.port,
      );
      await _controller.connectToHost(config: cfg, pinCode: a.pin);
    }
    if (_restoreWinFullscreen && _controller.isStreaming && mounted) {
      _restoreWinFullscreen = false;
      await _controller.setFullscreen(true);
    }
    if (mounted) {
      setState(() => _connectFinished = true);
    }
  }

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    if (state == AppLifecycleState.inactive ||
        state == AppLifecycleState.paused ||
        state == AppLifecycleState.hidden) {
      _controller.releaseAllKeys();
    } else if (state == AppLifecycleState.detached) {
      unawaited(_closeViewerWindow());
    }
  }

  Future<void> _closeViewerWindow() async {
    WinNativeViewer.saveWindowState();
    _p2pPollTimer?.cancel();
    await _controller.disconnect();
    await _p2pTunnel?.close();
    _p2pTunnel = null;
    exit(0);
  }

  @override
  void dispose() {
    WidgetsBinding.instance.removeObserver(this);
    _p2pPollTimer?.cancel();
    unawaited(_p2pTunnel?.close());
    _controller.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: _controller,
      builder: (BuildContext context, _) {
        final a = widget.launchArgs;
        final streaming = _controller.isStreaming;
        return MaterialApp(
          title: 'ZeroBound · $_resolvedPeerName',
          debugShowCheckedModeBanner: false,
          theme: ThemeData(
            useMaterial3: true,
            brightness: Brightness.light,
            colorScheme: ColorScheme.fromSeed(seedColor: const Color(0xFF1677FF)),
            scaffoldBackgroundColor: streaming ? Colors.transparent : const Color(0xFF0F172A),
            canvasColor: streaming ? Colors.transparent : Colors.white,
          ),
          home: _controller.isStreaming
              ? ViewerOverlayPage(
                  controller: _controller,
                  remoteHostName: _resolvedPeerName,
                  onOpenHudEditor: () {},
                  onOpenTransferPanel: () {},
                  onOpenSettings: () {},
                  onDisconnected: () => unawaited(_closeViewerWindow()),
                )
              : Scaffold(
                  backgroundColor: const Color(0xFF0F172A),
                  body: Center(
                    child: Container(
                      width: 400,
                      padding: const EdgeInsets.all(24),
                      decoration: BoxDecoration(
                        color: Colors.white,
                        borderRadius: BorderRadius.circular(14),
                      ),
                      child: Column(
                        mainAxisSize: MainAxisSize.min,
                        children: <Widget>[
                          if (!_connectFinished) ...<Widget>[
                            const CircularProgressIndicator(strokeWidth: 2.5),
                            const SizedBox(height: 16),
                            Text(
                              a.isP2p && _connectStatusText.isNotEmpty
                                  ? _connectStatusText
                                  : '正在连接 $_resolvedPeerName (${a.host}:${a.port})...',
                              textAlign: TextAlign.center,
                              style: const TextStyle(
                                fontSize: 14,
                                fontWeight: FontWeight.w600,
                                color: Color(0xFF0F172A),
                              ),
                            ),
                          ] else ...<Widget>[
                            const Icon(
                              Icons.error_outline_rounded,
                              size: 36,
                              color: Color(0xFFDC2626),
                            ),
                            const SizedBox(height: 12),
                            Text(
                              _p2pError ??
                                  _controller.lastError ??
                                  '连接已断开或无法访问目标主机',
                              textAlign: TextAlign.center,
                              style: const TextStyle(fontSize: 13.5, color: Color(0xFF334155)),
                            ),
                            const SizedBox(height: 18),
                            Row(
                              mainAxisAlignment: MainAxisAlignment.center,
                              children: <Widget>[
                                OutlinedButton(
                                  onPressed: () {
                                    WinNativeViewer.saveWindowState();
                                    exit(0);
                                  },
                                  child: const Text('关闭窗口'),
                                ),
                                const SizedBox(width: 10),
                                FilledButton(
                                  onPressed: () {
                                    setState(() => _connectFinished = false);
                                    unawaited(_startSession());
                                  },
                                  child: const Text('重试连接'),
                                ),
                              ],
                            ),
                          ],
                        ],
                      ),
                    ),
                  ),
                ),
        );
      },
    );
  }
}

/// ZeroBound on-demand Flutter Impeller UI root styled after clean macOS / UU Remote light UI.
///
/// In active streaming mode the root switches to `Colors.transparent` (`alpha = 0`) so the
/// underlying native GPU video surface or live stream renders cleanly.
class ZeroBoundApp extends StatefulWidget {
  const ZeroBoundApp({super.key, this.startHidden = false});

  final bool startHidden;

  @override
  State<ZeroBoundApp> createState() => _ZeroBoundAppState();
}

class _ZeroBoundAppState extends State<ZeroBoundApp> with WidgetsBindingObserver {
  late final SessionController _controller;
  late final AppUpdater _updater;
  Timer? _startupUpdateTimer;
  Timer? _periodicUpdateTimer;
  int _lastResumeUpdateCheckMs = 0;

  @override
  void initState() {
    super.initState();
    WidgetsBinding.instance.addObserver(this);
    // Restore Windows main window geometry independently from remote viewer windows!
    WinNativeViewer.initWindowState(isViewer: false);
    _controller = SessionController();
    _updater = AppUpdater();
    unawaited(_controller.initializeDesktopServices(startHidden: widget.startHidden));
    _startupUpdateTimer = Timer(const Duration(seconds: 3), () {
      if (mounted) {
        unawaited(_updater.checkForUpdates(silent: true));
      }
    });
    _periodicUpdateTimer = Timer.periodic(const Duration(minutes: 10), (_) {
      if (mounted && !_updater.busy) {
        unawaited(_updater.checkForUpdates(silent: true));
      }
    });
  }

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    if (state == AppLifecycleState.resumed) {
      _controller.reloadPersistedPrefs();
      unawaited(_controller.refreshMacPermissions());
      final nowMs = DateTime.now().millisecondsSinceEpoch;
      if (!_updater.busy && (nowMs - _lastResumeUpdateCheckMs) >= 60000) {
        _lastResumeUpdateCheckMs = nowMs;
        unawaited(_updater.checkForUpdates(silent: true));
      }
    } else if (state == AppLifecycleState.inactive ||
        state == AppLifecycleState.paused ||
        state == AppLifecycleState.hidden) {
      _controller.releaseAllKeys();
    } else if (state == AppLifecycleState.detached) {
      WinNativeViewer.saveWindowState();
      unawaited(_controller.handleDesktopWindowClose());
    }
  }

  @override
  void dispose() {
    _startupUpdateTimer?.cancel();
    _periodicUpdateTimer?.cancel();
    WidgetsBinding.instance.removeObserver(this);
    _updater.dispose();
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
            scaffoldBackgroundColor: streaming
                ? Colors.transparent
                : ((Platform.isAndroid || Platform.isIOS)
                    ? const Color(0xFFF5F6FA)
                    : Colors.white),
            canvasColor: streaming
                ? Colors.transparent
                : ((Platform.isAndroid || Platform.isIOS)
                    ? const Color(0xFFF5F6FA)
                    : Colors.white),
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
          home: _ZeroBoundShell(controller: _controller, updater: _updater),
        );
      },
    );
  }
}

enum _MainSection { deviceDetail, allDevices, remoteAssist }

class _ZeroBoundShell extends StatefulWidget {
  const _ZeroBoundShell({
    required this.controller,
    required this.updater,
  });

  final SessionController controller;
  final AppUpdater updater;

  @override
  State<_ZeroBoundShell> createState() => _ZeroBoundShellState();
}

class _ZeroBoundShellState extends State<_ZeroBoundShell> {
  _MainSection _section = _MainSection.allDevices;
  String? _selectedHostId;
  String _activeRemoteName = '远程桌面';
  bool _inViewerOverlay = false;
  bool _myDevicesExpanded = true;
  bool _assistExpanded = true;

  void _openViewerOverlay({String? remoteName}) {
    setState(() {
      if (remoteName != null && remoteName.isNotEmpty) {
        _activeRemoteName = remoteName;
      }
      _inViewerOverlay = true;
    });
  }

  void _closeViewerOverlay() {
    setState(() => _inViewerOverlay = false);
  }

  void _openSettingsModal({int initialTab = 0}) {
    showDialog<void>(
      context: context,
      barrierColor: Colors.black26,
      builder: (BuildContext ctx) => _UuSettingsDialog(
        controller: widget.controller,
        initialTab: initialTab,
      ),
    );
  }

  void _openAccountModal() {
    showDialog<void>(
      context: context,
      barrierColor: Colors.black26,
      builder: (BuildContext ctx) => _CloudAccountDialog(controller: widget.controller),
    );
  }

  void _openUpdateModal() {
    unawaited(
      showAppUpdateDialog(
        context,
        updater: widget.updater,
        onBeforeExit: (Platform.isMacOS || Platform.isWindows)
            ? () => widget.controller.handleDesktopWindowClose(exitDeadlineMs: 900)
            : null,
      ),
    );
  }

  Future<void> _connectCodeOrIpInWindow({
    required String target,
    String? pin,
    String? displayName,
    bool viewOnly = false,
  }) async {
    final trimmed = target.trim();
    if (trimmed.isEmpty) return;

    final code9 = SessionController.parseDeviceCode9(trimmed);
    if (code9 != null) {
      for (final h in widget.controller.discoveredHosts) {
        if (h.deviceCode9 == code9 &&
            isNonControllableMobileHost(h, widget.controller)) {
          if (mounted) {
            ScaffoldMessenger.of(context).showSnackBar(
              SnackBar(content: Text('${h.displayName} 为移动控制端，仅支持控制电脑，暂不支持被控')),
            );
          }
          return;
        }
      }
      final label = (displayName != null && displayName.isNotEmpty) ? displayName : '设备 $trimmed';
      if (Platform.isMacOS || Platform.isWindows) {
        await widget.controller.launchP2pViewerWindow(
          targetCode9: code9,
          displayName: label,
          pinCode: pin,
          viewOnly: viewOnly,
        );
        return;
      }
      final ok = await widget.controller.connectInWindowP2p(
        targetCode9: code9,
        displayName: label,
        pinCode: pin,
        viewOnly: viewOnly,
      );
      if (ok && mounted) {
        _openViewerOverlay(remoteName: label);
      } else if (mounted && widget.controller.lastError != null) {
        ScaffoldMessenger.of(context).showSnackBar(
          SnackBar(content: Text(widget.controller.lastError!)),
        );
      }
      return;
    }

    String addr = trimmed;
    int port = 47990;
    final lastColon = trimmed.lastIndexOf(':');
    if (lastColon > 0 && !trimmed.contains(']')) {
      final maybePort = int.tryParse(trimmed.substring(lastColon + 1));
      if (maybePort != null && maybePort >= 1024 && maybePort <= 65535) {
        addr = trimmed.substring(0, lastColon);
        port = maybePort;
      }
    }
    final label = (displayName != null && displayName.isNotEmpty) ? displayName : addr;
    if (Platform.isMacOS || Platform.isWindows) {
      await widget.controller.launchViewerWindow(
        hostAddr: addr,
        port: port,
        displayName: label,
        pinCode: pin,
        viewOnly: viewOnly,
      );
      return;
    }
    widget.controller.setViewOnlyMode(viewOnly);
    final cfg = widget.controller.streamConfig.copyWith(
      hostId: 'direct-$addr',
      targetAddr: addr,
      port: port,
    );
    final ok = await widget.controller.connectToHost(config: cfg, pinCode: pin);
    if (ok && mounted) {
      widget.controller.recordRecentConnection(
        targetKey: 'lan-$addr:$port',
        displayName: label,
        osTag: 'Desktop',
        address: addr,
        port: port,
      );
      _openViewerOverlay(remoteName: label);
    } else if (mounted && widget.controller.lastError != null) {
      ScaffoldMessenger.of(context).showSnackBar(
        SnackBar(content: Text(widget.controller.lastError!)),
      );
    }
  }

  Future<void> _connectSelectedHost(DiscoveredHost host, {bool viewOnly = false}) async {
    if (isNonControllableMobileHost(host, widget.controller)) {
      if (mounted) {
        ScaffoldMessenger.of(context).showSnackBar(
          SnackBar(content: Text('${host.displayName} 为移动控制端，仅支持控制电脑，暂不支持被控')),
        );
      }
      return;
    }
    if (!host.isOnline) {
      if (mounted) {
        ScaffoldMessenger.of(context).showSnackBar(
          SnackBar(content: Text('${host.displayName} 当前处于离线状态')),
        );
      }
      return;
    }
    widget.controller.recordRecentConnection(
      targetKey: host.isCloudPeer ? 'cloud-${host.cloudDeviceId ?? host.hostId}' : host.hostId,
      displayName: host.displayName,
      osTag: host.osTag,
      address: host.address,
      port: host.port,
      deviceCode9: host.deviceCode9,
      isCloudPeer: host.isCloudPeer,
      cloudDeviceId: host.cloudDeviceId,
    );
    if (host.isCloudPeer) {
      if (Platform.isMacOS || Platform.isWindows) {
        final launched = await widget.controller.launchP2pViewerWindow(
          targetDeviceId: host.cloudDeviceId ?? '',
          targetCode9: host.deviceCode9,
          displayName: host.displayName,
          viewOnly: viewOnly,
          remoteOs: host.osTag,
        );
        if (!launched && mounted && widget.controller.lastError != null) {
          ScaffoldMessenger.of(context).showSnackBar(
            SnackBar(content: Text(widget.controller.lastError!)),
          );
        }
        return;
      }
      final ok = await widget.controller.connectInWindowP2p(
        targetDeviceId: host.cloudDeviceId ?? '',
        targetCode9: host.deviceCode9,
        displayName: host.displayName,
        viewOnly: viewOnly,
      );
      if (ok && mounted) {
        _openViewerOverlay(remoteName: host.displayName);
      } else if (mounted && widget.controller.lastError != null) {
        ScaffoldMessenger.of(context).showSnackBar(
          SnackBar(content: Text(widget.controller.lastError!)),
        );
      }
      return;
    }
    if (Platform.isMacOS || Platform.isWindows) {
      final launched = await widget.controller.launchViewerWindow(
        hostAddr: host.address,
        port: host.port,
        displayName: host.displayName,
        viewOnly: viewOnly,
        remoteOs: host.osTag,
      );
      if (!launched && mounted && widget.controller.lastError != null) {
        ScaffoldMessenger.of(context).showSnackBar(
          SnackBar(content: Text(widget.controller.lastError!)),
        );
      }
      return;
    }
    widget.controller.setViewOnlyMode(viewOnly);
    final cfg = widget.controller.streamConfig.copyWith(
      hostId: host.hostId,
      targetAddr: host.address,
      port: host.port,
    );
    final ok = await widget.controller.connectToHost(config: cfg);
    if (ok && mounted) {
      _openViewerOverlay(remoteName: host.displayName);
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
          if (Platform.isAndroid) {
            return MobileViewerOverlay(
              controller: ctrl,
              remoteHostName: _activeRemoteName,
              onDisconnected: _closeViewerOverlay,
            );
          }
          return ViewerOverlayPage(
            controller: ctrl,
            remoteHostName: _activeRemoteName,
            onOpenHudEditor: _openSettingsModal,
            onOpenTransferPanel: _openSettingsModal,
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
        final isMobileOs = Platform.isAndroid || Platform.isIOS;
        final wideLayout = !isMobileOs && MediaQuery.of(context).size.width >= 720;

        if (wideLayout) {
          final isMac = Platform.isMacOS;
          return Scaffold(
            backgroundColor: Colors.white,
            body: Row(
              children: <Widget>[
                // Left Sidebar (seamless full-height unified macOS / UU Remote style)
                Container(
                  width: 232,
                  decoration: const BoxDecoration(
                    color: Color(0xFFF6F8FB),
                    border: Border(right: BorderSide(color: Color(0xFFE8EDF3))),
                  ),
                  child: Column(
                    children: <Widget>[
                      if (isMac)
                        // Native macOS traffic-light safe box (0..74px) + draggable remainder
                        Row(
                          children: <Widget>[
                            const SizedBox(width: 74, height: 44),
                            Expanded(
                              child: _MacWindowDragArea(
                                controller: ctrl,
                                child: const SizedBox(height: 44),
                              ),
                            ),
                          ],
                        )
                      else
                        const SizedBox(height: 14),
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
                            ],
                          ],
                        ),
                      ),
                      // Bottom-left footer: Account Management + Image-1 Upgrade Button + Settings/Quit
                      Container(
                        padding: const EdgeInsets.fromLTRB(10, 10, 10, 11),
                        decoration: const BoxDecoration(
                          border: Border(top: BorderSide(color: Color(0xFFE8EDF3))),
                        ),
                        child: Column(
                          mainAxisSize: MainAxisSize.min,
                          children: <Widget>[
                            _SidebarAccountBanner(
                              cloud: ctrl.cloudSignal,
                              onTap: _openAccountModal,
                            ),
                            const SizedBox(height: 8),
                            Row(
                              children: <Widget>[
                                InkWell(
                                  borderRadius: BorderRadius.circular(8),
                                  onTap: _openUpdateModal,
                                  child: Padding(
                                    padding: const EdgeInsets.symmetric(
                                      horizontal: 6,
                                      vertical: 4,
                                    ),
                                    child: Text(
                                      kAppVersionLabel,
                                      style: const TextStyle(
                                        fontSize: 11.5,
                                        fontWeight: FontWeight.w600,
                                        color: Color(0xFF64748B),
                                      ),
                                    ),
                                  ),
                                ),
                                const Spacer(),
                                AnimatedBuilder(
                                  animation: widget.updater,
                                  builder: (BuildContext context, _) {
                                    if (!widget.updater.hasUpdate) {
                                      return const SizedBox.shrink();
                                    }
                                    return Padding(
                                      padding: const EdgeInsets.only(right: 4),
                                      child: UpgradeCircleButton(
                                        updater: widget.updater,
                                        onTap: _openUpdateModal,
                                        size: 30,
                                      ),
                                    );
                                  },
                                ),
                                IconButton(
                                  tooltip: '系统与画质设置',
                                  visualDensity: VisualDensity.compact,
                                  icon: const Icon(Icons.settings_outlined, size: 18),
                                  color: const Color(0xFF4B5563),
                                  onPressed: () => _openSettingsModal(initialTab: 0),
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

        // Mobile / Android / Narrow Layout matching Image 2 (3-tab floating pill bottom bar)
        return MobileShellPage(
          controller: ctrl,
          updater: widget.updater,
          onConnectHost: _connectSelectedHost,
          onConnectCodeOrIp: _connectCodeOrIpInWindow,
          onOpenAccount: _openAccountModal,
          onOpenSettings: () => _openSettingsModal(initialTab: 1),
          onOpenUpdate: _openUpdateModal,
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
            onWatchOnly: () => unawaited(_connectSelectedHost(selectedHost, viewOnly: true)),
            onOpenSettings: () => _openSettingsModal(initialTab: 1),
            onRefreshScan: () {
              unawaited(ctrl.refreshAllDevices());
            },
          );
        }
        return AllDevicesPage(
          controller: ctrl,
          onConnectHost: _connectSelectedHost,
          onWatchHost: (DiscoveredHost h) => _connectSelectedHost(h, viewOnly: true),
          onInspectHost: (DiscoveredHost h) {
            setState(() {
              _selectedHostId = h.hostId;
              _section = _MainSection.deviceDetail;
            });
          },
          onOpenRemoteAssist: () => setState(() => _section = _MainSection.remoteAssist),
          onOpenSettings: _openSettingsModal,
          onOpenAccount: _openAccountModal,
        );
      case _MainSection.allDevices:
        return AllDevicesPage(
          controller: ctrl,
          onConnectHost: _connectSelectedHost,
          onWatchHost: (DiscoveredHost h) => _connectSelectedHost(h, viewOnly: true),
          onInspectHost: (DiscoveredHost h) {
            setState(() {
              _selectedHostId = h.hostId;
              _section = _MainSection.deviceDetail;
            });
          },
          onOpenRemoteAssist: () => setState(() => _section = _MainSection.remoteAssist),
          onOpenSettings: _openSettingsModal,
          onOpenAccount: _openAccountModal,
        );
      case _MainSection.remoteAssist:
        return DiscoveryPage(
          controller: ctrl,
          onEnterStream: _openViewerOverlay,
          onOpenAllDevices: () => setState(() => _section = _MainSection.allDevices),
          onOpenSettings: _openSettingsModal,
          onOpenAccount: _openAccountModal,
        );
    }
  }
}

/// Draggable titlebar region for macOS seamless full-size content view windows.
/// Must ONLY wrap empty non-interactive header spacers so clicks on buttons never trigger drag.
class _MacWindowDragArea extends StatelessWidget {
  const _MacWindowDragArea({
    required this.controller,
    required this.child,
  });

  final SessionController controller;
  final Widget child;

  @override
  Widget build(BuildContext context) {
    if (!Platform.isMacOS) return child;
    return GestureDetector(
      behavior: HitTestBehavior.translucent,
      onPanStart: (DragStartDetails _) => controller.startMacWindowDrag(),
      onDoubleTap: controller.toggleMacWindowZoom,
      child: child,
    );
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
        color: selected ? const Color(0xFFEBF3FF) : Colors.transparent,
        borderRadius: BorderRadius.circular(9),
        child: InkWell(
          borderRadius: BorderRadius.circular(9),
          hoverColor: const Color(0xFFEDF2F7),
          onTap: onTap,
          child: Padding(
            padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 8),
            child: Row(
              children: <Widget>[
                Container(
                  width: 6,
                  height: 6,
                  decoration: BoxDecoration(
                    color: !host.isOnline
                        ? const Color(0xFF94A3B8)
                        : (host.isCloudPeer
                            ? const Color(0xFF0EA5E9)
                            : const Color(0xFF22C55E)),
                    shape: BoxShape.circle,
                  ),
                ),
                const SizedBox(width: 8),
                Container(
                  width: 22,
                  height: 22,
                  decoration: BoxDecoration(
                    color: isMac ? const Color(0xFF64748B) : const Color(0xFF1677FF),
                    borderRadius: BorderRadius.circular(6),
                  ),
                  child: Icon(
                    isMac ? Icons.laptop_mac_rounded : Icons.window_rounded,
                    size: 13.5,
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
                      fontWeight: selected ? FontWeight.w600 : FontWeight.w500,
                      color: selected ? const Color(0xFF1677FF) : const Color(0xFF1E293B),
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
        color: selected ? const Color(0xFFEBF3FF) : Colors.transparent,
        borderRadius: BorderRadius.circular(9),
        child: InkWell(
          borderRadius: BorderRadius.circular(9),
          hoverColor: const Color(0xFFEDF2F7),
          onTap: onTap,
          child: Padding(
            padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 8.5),
            child: Row(
              children: <Widget>[
                Icon(icon, size: 17, color: selected ? const Color(0xFF1677FF) : iconColor),
                const SizedBox(width: 10),
                Expanded(
                  child: Text(
                    label,
                    style: TextStyle(
                      fontSize: 13,
                      fontWeight: selected ? FontWeight.w600 : FontWeight.w500,
                      color: selected ? const Color(0xFF1677FF) : const Color(0xFF334155),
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
    required this.onWatchOnly,
    required this.onOpenSettings,
    required this.onRefreshScan,
  });

  final SessionController controller;
  final DiscoveredHost host;
  final VoidCallback onEnterDesktop;
  final VoidCallback onWatchOnly;
  final VoidCallback onOpenSettings;
  final VoidCallback onRefreshScan;

  @override
  Widget build(BuildContext context) {
    final connecting = controller.lifecycle == SessionLifecycleState.connecting;
    return Column(
      children: <Widget>[
        // Seamless Top Header Bar (empty middle area draggable on macOS unified titlebar)
        Container(
          height: 54,
          padding: const EdgeInsets.symmetric(horizontal: 24),
          decoration: const BoxDecoration(
            color: Colors.white,
            border: Border(bottom: BorderSide(color: Color(0xFFF1F5F9))),
          ),
          child: Row(
            children: <Widget>[
              Container(
                padding: const EdgeInsets.symmetric(horizontal: 9, vertical: 3),
                decoration: BoxDecoration(
                  color: const Color(0xFF111827),
                  borderRadius: BorderRadius.circular(20),
                ),
                child: Row(
                  mainAxisSize: MainAxisSize.min,
                  children: <Widget>[
                    Icon(
                      Icons.circle,
                      size: 7,
                      color: !host.isOnline
                          ? const Color(0xFF94A3B8)
                          : (host.isCloudPeer
                              ? const Color(0xFF38BDF8)
                              : const Color(0xFF22C55E)),
                    ),
                    const SizedBox(width: 5),
                    Text(
                      !host.isOnline
                          ? '离线'
                          : (host.isCloudPeer ? '跨网 P2P' : 'LAN 在线'),
                      style: const TextStyle(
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
                host.isCloudPeer
                    ? '${host.isOnline ? '同账号跨网 P2P' : '离线'} · ${host.osTag}'
                    : '${host.address}:${host.port} · ${host.osTag}',
                style: const TextStyle(fontSize: 12, color: Color(0xFF6B7280)),
              ),
              Expanded(
                child: _MacWindowDragArea(
                  controller: controller,
                  child: const SizedBox.expand(),
                ),
              ),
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
                      tooltip: '画质与帧率设置',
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

                      // Attached 4-Column Action Strip (100% real working actions)
                      Container(
                        height: 52,
                        color: Colors.white,
                        child: Row(
                          children: <Widget>[
                            _HeroActionCell(
                              icon: Icons.play_circle_outline_rounded,
                              label: '进入桌面',
                              onTap: onEnterDesktop,
                            ),
                            const VerticalDivider(width: 1, indent: 14, endIndent: 14),
                            _HeroActionCell(
                              icon: Icons.visibility_outlined,
                              label: '观看模式',
                              onTap: onWatchOnly,
                            ),
                            const VerticalDivider(width: 1, indent: 14, endIndent: 14),
                            _HeroActionCell(
                              icon: Icons.tune_rounded,
                              label: '画质与帧率',
                              onTap: onOpenSettings,
                            ),
                            const VerticalDivider(width: 1, indent: 14, endIndent: 14),
                            _HeroActionCell(
                              icon: Icons.refresh_rounded,
                              label: '刷新状态',
                              onTap: onRefreshScan,
                            ),
                          ],
                        ),
                      ),
                    ],
                  ),
                ),

                const SizedBox(height: 24),
                const Text(
                  '连接信息与当前画质预设',
                  style: TextStyle(
                    fontSize: 14,
                    fontWeight: FontWeight.w700,
                    color: Color(0xFF111827),
                  ),
                ),
                const SizedBox(height: 12),

                // Remote Host Connection & Stream Preset Summary Card (no duplicated local device code)
                Container(
                  width: double.infinity,
                  padding: const EdgeInsets.all(18),
                  decoration: BoxDecoration(
                    color: const Color(0xFFF8FAFC),
                    borderRadius: BorderRadius.circular(12),
                    border: Border.all(color: const Color(0xFFE2E8F0)),
                  ),
                  child: Row(
                    children: <Widget>[
                      Expanded(
                        child: Column(
                          crossAxisAlignment: CrossAxisAlignment.start,
                          children: <Widget>[
                            Text(
                              host.isCloudPeer ? '连接方式' : '直连地址',
                              style: const TextStyle(fontSize: 12, color: Color(0xFF64748B)),
                            ),
                            const SizedBox(height: 4),
                            SelectableText(
                              host.isCloudPeer
                                  ? (host.isOnline ? '同账号跨网 P2P 打洞' : '设备当前离线')
                                  : '${host.address}:${host.port}',
                              style: const TextStyle(
                                fontSize: 15,
                                fontWeight: FontWeight.w700,
                                color: Color(0xFF0F172A),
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
                              '目标画质与帧率',
                              style: TextStyle(fontSize: 12, color: Color(0xFF64748B)),
                            ),
                            const SizedBox(height: 4),
                            Text(
                              '${controller.followHostResolution ? '跟随被控端' : '${controller.streamConfig.width}×${controller.streamConfig.height}'} · ${controller.streamConfig.fps} FPS',
                              style: const TextStyle(
                                fontSize: 15,
                                fontWeight: FontWeight.w700,
                                color: Color(0xFF1677FF),
                              ),
                            ),
                          ],
                        ),
                      ),
                      OutlinedButton.icon(
                        icon: const Icon(Icons.tune_rounded, size: 15),
                        label: const Text('调整画质'),
                        onPressed: onOpenSettings,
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

/// UU Remote-style 3-Tab Light Settings Dialog (常规 / 画质与帧率 / 快捷键).
class _UuSettingsDialog extends StatefulWidget {
  const _UuSettingsDialog({
    required this.controller,
    this.initialTab = 0,
  });

  final SessionController controller;
  final int initialTab;

  @override
  State<_UuSettingsDialog> createState() => _UuSettingsDialogState();
}

class _UuSettingsDialogState extends State<_UuSettingsDialog> {
  late int _tab; // 0: 常规, 1: 画质与帧率, 2: 快捷键

  @override
  void initState() {
    super.initState();
    _tab = widget.initialTab.clamp(0, 2);
  }

  @override
  Widget build(BuildContext context) {
    final isMobile = Platform.isAndroid || Platform.isIOS;
    if (isMobile) {
      return Dialog(
        backgroundColor: Colors.white,
        surfaceTintColor: Colors.white,
        insetPadding: const EdgeInsets.symmetric(horizontal: 16, vertical: 24),
        shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(18)),
        child: ConstrainedBox(
          constraints: const BoxConstraints(maxWidth: 560, maxHeight: 620),
          child: Column(
            children: <Widget>[
              Padding(
                padding: const EdgeInsets.fromLTRB(20, 14, 12, 10),
                child: Row(
                  children: <Widget>[
                    const Spacer(),
                    const Text(
                      '画质与操控设置',
                      style: TextStyle(
                        fontSize: 15.5,
                        fontWeight: FontWeight.w700,
                        color: Color(0xFF111827),
                      ),
                    ),
                    const Spacer(),
                    IconButton(
                      visualDensity: VisualDensity.compact,
                      icon: const Icon(Icons.close_rounded, size: 19),
                      onPressed: () => Navigator.of(context).pop(),
                    ),
                  ],
                ),
              ),
              const Divider(height: 1),
              Expanded(
                child: SettingsPage(controller: widget.controller),
              ),
            ],
          ),
        ),
      );
    }

    return Dialog(
      backgroundColor: Colors.white,
      surfaceTintColor: Colors.white,
      shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(16)),
      child: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 640, maxHeight: 560),
        child: Column(
          children: <Widget>[
            // Top Title + Icon Tabs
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
                  label: '常规与系统',
                  selected: _tab == 0,
                  onTap: () => setState(() => _tab = 0),
                ),
                _SettingsTopTab(
                  icon: Icons.tune_rounded,
                  label: '画质与帧率',
                  selected: _tab == 1,
                  onTap: () => setState(() => _tab = 1),
                ),
                _SettingsTopTab(
                  icon: Icons.keyboard_alt_outlined,
                  label: '快捷键',
                  selected: _tab == 2,
                  onTap: () => setState(() => _tab = 2),
                ),
              ],
            ),
            const Divider(height: 1),
            Expanded(
              child: _tab == 0
                  ? GeneralSystemSettingsTab(controller: widget.controller)
                  : (_tab == 1
                      ? SettingsPage(controller: widget.controller)
                      : _buildKeyboardTab()),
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
        width: 92,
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

/// Sidebar account banner showing either a 1-click "登录跨网账号" button or the active
/// signed-in username + Cloudflare signaling live presence dot.
class _SidebarAccountBanner extends StatelessWidget {
  const _SidebarAccountBanner({
    required this.cloud,
    required this.onTap,
  });

  final CloudSignalClient cloud;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    final acc = cloud.account;
    final signedIn = acc.isSignedIn;
    final online = cloud.connected;
    final initial = signedIn && acc.username.isNotEmpty
        ? acc.username.substring(0, 1).toUpperCase()
        : 'Z';

    return Material(
      color: signedIn ? Colors.white : const Color(0xFFEFF6FF),
      borderRadius: BorderRadius.circular(10),
      child: InkWell(
        borderRadius: BorderRadius.circular(10),
        onTap: onTap,
        child: Container(
          padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 9),
          decoration: BoxDecoration(
            borderRadius: BorderRadius.circular(10),
            border: Border.all(
              color: signedIn ? const Color(0xFFE2E8F0) : const Color(0xFFBFDBFE),
            ),
          ),
          child: Row(
            children: <Widget>[
              Container(
                width: 28,
                height: 28,
                decoration: BoxDecoration(
                  color: signedIn ? const Color(0xFF1677FF) : const Color(0xFFDBEAFE),
                  borderRadius: BorderRadius.circular(8),
                ),
                child: Center(
                  child: signedIn
                      ? Text(
                          initial,
                          style: const TextStyle(
                            color: Colors.white,
                            fontSize: 13,
                            fontWeight: FontWeight.w700,
                          ),
                        )
                      : const Icon(
                          Icons.cloud_outlined,
                          size: 16,
                          color: Color(0xFF1677FF),
                        ),
                ),
              ),
              const SizedBox(width: 9),
              Expanded(
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  mainAxisSize: MainAxisSize.min,
                  children: <Widget>[
                    Text(
                      signedIn ? acc.username : '登录同账号 · 跨网直连',
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                      style: TextStyle(
                        fontSize: 12.5,
                        fontWeight: FontWeight.w700,
                        color: signedIn ? const Color(0xFF0F172A) : const Color(0xFF1D4ED8),
                      ),
                    ),
                    const SizedBox(height: 1),
                    Row(
                      children: <Widget>[
                        Container(
                          width: 6,
                          height: 6,
                          decoration: BoxDecoration(
                            color: online
                                ? const Color(0xFF22C55E)
                                : (acc.hasSignalUrl
                                    ? const Color(0xFFF59E0B)
                                    : const Color(0xFF94A3B8)),
                            shape: BoxShape.circle,
                          ),
                        ),
                        const SizedBox(width: 4.5),
                        Expanded(
                          child: Text(
                            online
                                ? (signedIn ? '云端已连 · P2P 就绪' : '跨网就绪 · 点击登录')
                                : '正在连接跨网服务...',
                            maxLines: 1,
                            overflow: TextOverflow.ellipsis,
                            style: const TextStyle(fontSize: 10.5, color: Color(0xFF64748B)),
                          ),
                        ),
                      ],
                    ),
                  ],
                ),
              ),
              const Icon(Icons.chevron_right_rounded, size: 16, color: Color(0xFF94A3B8)),
            ],
          ),
        ),
      ),
    );
  }
}

/// Clean modal dialog for Same-Account Login/Registration (signaling endpoint is built-in).
class _CloudAccountDialog extends StatefulWidget {
  const _CloudAccountDialog({required this.controller});

  final SessionController controller;

  @override
  State<_CloudAccountDialog> createState() => _CloudAccountDialogState();
}

class _CloudAccountDialogState extends State<_CloudAccountDialog> {
  late final TextEditingController _userCtrl;
  final TextEditingController _codeCtrl = TextEditingController();
  final TextEditingController _passCtrl = TextEditingController();
  bool _isRegister = false;
  bool _busy = false;
  bool _sendingCode = false;
  int _cooldownSec = 0;
  Timer? _cooldownTimer;
  String? _codeSentNotice;
  String? _error;

  @override
  void initState() {
    super.initState();
    final acc = widget.controller.cloudSignal.account;
    _userCtrl = TextEditingController(text: acc.username);
  }

  @override
  void dispose() {
    _cooldownTimer?.cancel();
    _userCtrl.dispose();
    _codeCtrl.dispose();
    _passCtrl.dispose();
    super.dispose();
  }

  void _startCooldown(int seconds) {
    if (seconds <= 0) return;
    _cooldownTimer?.cancel();
    setState(() => _cooldownSec = seconds);
    _cooldownTimer = Timer.periodic(const Duration(seconds: 1), (Timer t) {
      if (!mounted) {
        t.cancel();
        return;
      }
      if (_cooldownSec <= 1) {
        t.cancel();
        setState(() => _cooldownSec = 0);
      } else {
        setState(() => _cooldownSec -= 1);
      }
    });
  }

  Future<void> _requestEmailCode() async {
    final email = _userCtrl.text.trim();
    final emailErr = _validateRegisterEmailClient(email);
    if (emailErr != null) {
      setState(() {
        _error = emailErr;
        _codeSentNotice = null;
      });
      return;
    }
    setState(() {
      _sendingCode = true;
      _error = null;
      _codeSentNotice = null;
    });
    final cloud = widget.controller.cloudSignal;
    final url = cloud.account.signalUrl.trim().isNotEmpty
        ? cloud.account.signalUrl.trim()
        : kDefaultCloudSignalUrl;
    final res = await cloud.sendRegisterCode(signalUrl: url, email: email);
    if (!mounted) return;
    setState(() => _sendingCode = false);
    if (res.error != null) {
      setState(() => _error = res.error);
      if (res.cooldownSec > 0) {
        _startCooldown(res.cooldownSec);
      }
    } else {
      setState(() => _codeSentNotice = '验证码已发送至 $email，10 分钟内有效（若未收到请检查垃圾箱）');
      _startCooldown(res.cooldownSec > 0 ? res.cooldownSec : 60);
    }
  }

  static const Set<String> _reservedLocalNames = <String>{
    'admin', 'administrator', 'root', 'sysadmin', 'superadmin', 'system', 'sys',
    'support', 'security', 'staff', 'official', 'zerobound', 'zb', 'postmaster',
    'hostmaster', 'webmaster', 'abuse', 'noreply', 'owner', 'mod', 'moderator',
    'operator', 'service', 'help', 'helpdesk', 'info', 'contact', 'billing',
    'finance', 'legal', 'privacy', 'devops', 'ops', 'api', 'bot', 'daemon',
    'guest', 'anonymous', 'test', 'testing', 'demo', 'null', 'undefined',
    'superuser', 'master', 'ceo', 'cto', 'founder', 'kefu', 'guanliyuan', 'guanli', 'houtai',
  };

  static const List<String> _reservedPrefixes = <String>[
    'admin', 'root', 'sysadmin', 'superadmin', 'zerobound', 'official', 'support',
    'staff', 'security', 'moderator', 'postmaster', 'webmaster', 'hostmaster',
    'noreply', 'kefu', 'guanliyuan',
  ];

  static String? _validateRegisterEmailClient(String raw) {
    final email = raw.trim().toLowerCase();
    if (email.length < 6 || email.length > 64) {
      return '注册必须使用有效邮箱地址（6-64 位，例如 yourname@qq.com）';
    }
    final atIdx = email.indexOf('@');
    if (atIdx <= 0 || atIdx != email.lastIndexOf('@') || atIdx >= email.length - 1) {
      return '账号注册仅支持标准邮箱格式（例如 yourname@qq.com）';
    }
    final local = email.substring(0, atIdx);
    final domain = email.substring(atIdx + 1);
    if (local.length < 2 ||
        local.length > 48 ||
        local.contains('..') ||
        !RegExp(r'^[a-z0-9](?:[a-z0-9._+-]*[a-z0-9])?$').hasMatch(local)) {
      return '邮箱前缀格式不正确';
    }
    if (domain.length < 4 ||
        !domain.contains('.') ||
        !RegExp(r'^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?)+$')
            .hasMatch(domain)) {
      return '邮箱域名格式无效';
    }
    final tld = domain.substring(domain.lastIndexOf('.') + 1);
    if (!RegExp(r'^[a-z]{2,16}$').hasMatch(tld) ||
        const <String>{'local', 'localhost', 'invalid', 'internal', 'lan'}.contains(tld)) {
      return '请使用常用有效邮箱域名注册';
    }
    final baseLocal = local.split('+').first;
    final compact = baseLocal.replaceAll(RegExp(r'[._-]'), '');
    if (_reservedLocalNames.contains(baseLocal) ||
        _reservedLocalNames.contains(compact) ||
        compact.endsWith('admin') ||
        _reservedPrefixes.any((String p) => compact.startsWith(p))) {
      return '该邮箱前缀属于系统保留或敏感名称（如 admin/root/system 等），请更换其他邮箱';
    }
    return null;
  }

  Future<void> _submitAuth() async {
    final user = _userCtrl.text.trim();
    final pass = _passCtrl.text;
    final code = _codeCtrl.text.trim();
    if (_isRegister) {
      final emailErr = _validateRegisterEmailClient(user);
      if (emailErr != null) {
        setState(() => _error = emailErr);
        return;
      }
      if (!RegExp(r'^[0-9]{6}$').hasMatch(code)) {
        setState(() => _error = '请输入 6 位邮箱验证码（请先点击「获取验证码」）');
        return;
      }
    } else if (user.length < 3) {
      setState(() => _error = '请输入注册邮箱或已有账号（至少 3 位字符）');
      return;
    }
    if (pass.length < 6) {
      setState(() => _error = '密码需至少 6 位');
      return;
    }
    setState(() {
      _busy = true;
      _error = null;
    });
    final cloud = widget.controller.cloudSignal;
    final url = cloud.account.signalUrl.trim().isNotEmpty
        ? cloud.account.signalUrl.trim()
        : kDefaultCloudSignalUrl;
    final err = _isRegister
        ? await cloud.registerAccount(
            signalUrl: url,
            username: user,
            password: pass,
            verificationCode: code,
          )
        : await cloud.loginAccount(signalUrl: url, username: user, password: pass);
    if (!mounted) return;
    if (err != null) {
      setState(() {
        _busy = false;
        _error = err;
      });
    } else {
      Navigator.of(context).pop();
    }
  }

  Future<void> _refreshCloudSync() async {
    setState(() {
      _busy = true;
      _error = null;
    });
    await widget.controller.cloudSignal.reconnectNow();
    if (mounted) {
      Navigator.of(context).pop();
    }
  }

  @override
  Widget build(BuildContext context) {
    final cloud = widget.controller.cloudSignal;
    final acc = cloud.account;

    return Dialog(
      backgroundColor: Colors.white,
      surfaceTintColor: Colors.white,
      shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(16)),
      child: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 420),
        child: SingleChildScrollView(
          padding: const EdgeInsets.fromLTRB(24, 18, 24, 22),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: <Widget>[
              Row(
                children: <Widget>[
                  Text(
                    acc.isSignedIn ? '跨网同账号管理' : '登录同账号 · 跨网 P2P 打洞',
                    style: const TextStyle(
                      fontSize: 15.5,
                      fontWeight: FontWeight.w700,
                      color: Color(0xFF0F172A),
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
              const SizedBox(height: 6),
              const Text(
                '在多台电脑登录同一账号后，跨网设备将自动出现在「全部设备」中并支持免密一键 P2P 打洞直连。',
                style: TextStyle(fontSize: 12, color: Color(0xFF64748B)),
              ),
              const SizedBox(height: 16),
              if (acc.isSignedIn) ...<Widget>[
                Container(
                  width: double.infinity,
                  padding: const EdgeInsets.all(14),
                  decoration: BoxDecoration(
                    color: const Color(0xFFF8FAFC),
                    borderRadius: BorderRadius.circular(12),
                    border: Border.all(color: const Color(0xFFE2E8F0)),
                  ),
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: <Widget>[
                      Row(
                        children: <Widget>[
                          const Text(
                            '当前账号：',
                            style: TextStyle(fontSize: 12.5, color: Color(0xFF64748B)),
                          ),
                          Text(
                            acc.username,
                            style: const TextStyle(
                              fontSize: 13.5,
                              fontWeight: FontWeight.w700,
                              color: Color(0xFF0F172A),
                            ),
                          ),
                          const Spacer(),
                          Container(
                            padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 2),
                            decoration: BoxDecoration(
                              color: cloud.connected
                                  ? const Color(0xFFDCFCE7)
                                  : const Color(0xFFFEF3C7),
                              borderRadius: BorderRadius.circular(10),
                            ),
                            child: Text(
                              cloud.connected ? '云端在线' : '重连中',
                              style: TextStyle(
                                fontSize: 11,
                                fontWeight: FontWeight.w600,
                                color: cloud.connected
                                    ? const Color(0xFF15803D)
                                    : const Color(0xFFB45309),
                              ),
                            ),
                          ),
                        ],
                      ),
                      const SizedBox(height: 6),
                      Text(
                        '已同步同账号其他设备：${cloud.accountDevices.length} 台',
                        style: const TextStyle(fontSize: 12, color: Color(0xFF64748B)),
                      ),
                    ],
                  ),
                ),
                const SizedBox(height: 16),
                Row(
                  children: <Widget>[
                    OutlinedButton(
                      style: OutlinedButton.styleFrom(foregroundColor: const Color(0xFFDC2626)),
                      onPressed: _busy
                          ? null
                          : () async {
                              await cloud.logout();
                              if (context.mounted) Navigator.of(context).pop();
                            },
                      child: const Text('退出登录'),
                    ),
                    const Spacer(),
                    FilledButton(
                      style: FilledButton.styleFrom(backgroundColor: const Color(0xFF1677FF)),
                      onPressed: _busy ? null : _refreshCloudSync,
                      child: const Text('刷新同步'),
                    ),
                  ],
                ),
              ] else ...<Widget>[
                Row(
                  children: <Widget>[
                    ChoiceChip(
                      label: const Text('登录账号'),
                      selected: !_isRegister,
                      onSelected: (_) => setState(() {
                        _isRegister = false;
                        _error = null;
                        _codeSentNotice = null;
                      }),
                    ),
                    const SizedBox(width: 8),
                    ChoiceChip(
                      label: const Text('邮箱注册'),
                      selected: _isRegister,
                      onSelected: (_) => setState(() {
                        _isRegister = true;
                        _error = null;
                      }),
                    ),
                  ],
                ),
                if (_isRegister) ...<Widget>[
                  const SizedBox(height: 8),
                  const Text(
                    '为防止恶意注册，新账号需通过真实邮箱验证码验证；禁止使用 admin / root / system 等保留前缀。',
                    style: TextStyle(fontSize: 11.5, color: Color(0xFF64748B)),
                  ),
                ],
                const SizedBox(height: 12),
                TextField(
                  controller: _userCtrl,
                  keyboardType: TextInputType.emailAddress,
                  decoration: InputDecoration(
                    labelText: _isRegister ? '邮箱地址（必填）' : '账号（邮箱或已有用户名）',
                    hintText: _isRegister ? '例如 yourname@qq.com' : '输入注册邮箱或已有账号',
                    isDense: true,
                  ),
                ),
                if (_isRegister) ...<Widget>[
                  const SizedBox(height: 10),
                  Row(
                    crossAxisAlignment: CrossAxisAlignment.end,
                    children: <Widget>[
                      Expanded(
                        child: TextField(
                          controller: _codeCtrl,
                          keyboardType: TextInputType.number,
                          maxLength: 6,
                          decoration: const InputDecoration(
                            labelText: '邮箱验证码（6 位）',
                            hintText: '输入邮件中的 6 位数字',
                            counterText: '',
                            isDense: true,
                          ),
                        ),
                      ),
                      const SizedBox(width: 10),
                      OutlinedButton(
                        onPressed: (_sendingCode || _cooldownSec > 0 || _busy)
                            ? null
                            : () => unawaited(_requestEmailCode()),
                        style: OutlinedButton.styleFrom(
                          padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 11),
                          shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(8)),
                        ),
                        child: Text(
                          _sendingCode
                              ? '发送中...'
                              : (_cooldownSec > 0 ? '${_cooldownSec}s 后重发' : '获取验证码'),
                          style: const TextStyle(fontSize: 12.5, fontWeight: FontWeight.w600),
                        ),
                      ),
                    ],
                  ),
                  if (_codeSentNotice != null) ...<Widget>[
                    const SizedBox(height: 6),
                    Text(
                      _codeSentNotice!,
                      style: const TextStyle(fontSize: 11.5, color: Color(0xFF15803D)),
                    ),
                  ],
                ],
                const SizedBox(height: 10),
                TextField(
                  controller: _passCtrl,
                  obscureText: true,
                  decoration: const InputDecoration(
                    labelText: '密码（至少 6 位）',
                    isDense: true,
                  ),
                  onSubmitted: (_) => unawaited(_submitAuth()),
                ),
                if (_error != null) ...<Widget>[
                  const SizedBox(height: 10),
                  Text(_error!, style: const TextStyle(fontSize: 12, color: Color(0xFFDC2626))),
                ],
                const SizedBox(height: 18),
                SizedBox(
                  width: double.infinity,
                  child: FilledButton(
                    style: FilledButton.styleFrom(
                      backgroundColor: const Color(0xFF1677FF),
                      padding: const EdgeInsets.symmetric(vertical: 12),
                      shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(10)),
                    ),
                    onPressed: _busy ? null : _submitAuth,
                    child: Text(
                      _busy ? '连接中...' : (_isRegister ? '注册并登录' : '登录并同步设备'),
                      style: const TextStyle(fontSize: 14, fontWeight: FontWeight.w600),
                    ),
                  ),
                ),
              ],
            ],
          ),
        ),
      ),
    );
  }
}
