import 'dart:async';
import 'dart:io' show Platform;
import 'dart:math' as math;
import 'dart:ui' show FontFeature;

import 'package:flutter/gestures.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../../core/ffi_bridge.dart';
import '../../core/hud_models.dart';
import '../../core/privacy_mode_prefs.dart';
import '../../core/session_controller.dart';
import '../../core/viewer_prefs.dart';
import 'privacy_screensaver_dialog.dart';

class _DisplayTargetOption {
  const _DisplayTargetOption({
    required this.index,
    required this.label,
    required this.subtitle,
    required this.isVirtual,
  });

  final int index;
  final String label;
  final String subtitle;
  final bool isVirtual;
}

class _IddMonitorPreset {
  const _IddMonitorPreset({
    required this.label,
    required this.width,
    required this.height,
    required this.fps,
    required this.bitrateKbps,
  });

  final String label;
  final int width;
  final int height;
  final int fps;
  final int bitrateKbps;
}

/// Transparent (`alpha = 0`) streaming overlay placed above the native zero-copy GPU video
/// host (`DirectComposition` / `CAMetalLayer` / Android `SurfaceView`).
///
/// Renders:
/// 1. Top floating capsule real-time link topology badge (`LAN 直连` / `IPv6 P2P` / `NAT 打洞 P2P` /
///    `Relay 兜底`) + RTT / pipeline latency / FPS / bitrate / loss metrics.
/// 2. Live status banners for privacy screen (`5s` heartbeat watchdog + `3x Ctrl+Alt+Del` escape),
///    `0-RTT` migration `600 ms` input freeze protection, and Session 0 UAC/SAS penetration feedback.
/// 3. Collapsible quick action bar with multi-monitor / IDD virtual display quick-switch menu
///    (`16:9` / `21:9` / `20:9` / `4K@144`), FPS pointer lock, privacy screen, UAC/SAS penetration,
///    anti-stuck-key flush, transfer panel, HUD editor, and disconnect.
/// 4. Mobile/Android programmable virtual game HUD & dual-mode touch interaction layer.
class ViewerOverlayPage extends StatefulWidget {
  const ViewerOverlayPage({
    super.key,
    required this.controller,
    required this.onOpenHudEditor,
    required this.onOpenTransferPanel,
    required this.onOpenSettings,
    required this.onDisconnected,
    this.remoteHostName,
  });

  final SessionController controller;
  final VoidCallback onOpenHudEditor;
  final VoidCallback onOpenTransferPanel;
  final VoidCallback onOpenSettings;
  final VoidCallback onDisconnected;
  final String? remoteHostName;

  @override
  State<ViewerOverlayPage> createState() => _ViewerOverlayPageState();
}

class _ViewerOverlayPageState extends State<ViewerOverlayPage> {
  static const List<_DisplayTargetOption> _displayTargets = <_DisplayTargetOption>[
    _DisplayTargetOption(
      index: 0,
      label: '物理主屏 #1',
      subtitle: 'DXGI / ScreenCaptureKit 主输出',
      isVirtual: false,
    ),
    _DisplayTargetOption(
      index: 1,
      label: '物理副屏 #2',
      subtitle: '异构 DPI 独立虚拟桌面坐标映射',
      isVirtual: false,
    ),
    _DisplayTargetOption(
      index: 2,
      label: '多屏融合视图',
      subtitle: '合并虚拟桌面包围盒全景',
      isVirtual: false,
    ),
    _DisplayTargetOption(
      index: 3,
      label: 'IDD 虚拟显示器',
      subtitle: '动态匹配客户端比例 · 断连自动回滚',
      isVirtual: true,
    ),
  ];

  static const List<_IddMonitorPreset> _displayPresets = <_IddMonitorPreset>[
    _IddMonitorPreset(
      label: '16:9 · 1080p@144',
      width: 1920,
      height: 1080,
      fps: 144,
      bitrateKbps: 35000,
    ),
    _IddMonitorPreset(
      label: '21:9 · 3440×1440@120',
      width: 3440,
      height: 1440,
      fps: 120,
      bitrateKbps: 55000,
    ),
    _IddMonitorPreset(
      label: '20:9 · 2400×1080@120',
      width: 2400,
      height: 1080,
      fps: 120,
      bitrateKbps: 32000,
    ),
    _IddMonitorPreset(
      label: '4K@144 · 3840×2160',
      width: 3840,
      height: 2160,
      fps: 144,
      bitrateKbps: 80000,
    ),
  ];

  static const double _topBarHeight = 34.0;

  bool _toolbarExpanded = false;
  bool _displayMenuExpanded = false;
  String? _activeControlSubmenu; // 'super' | 'display' | 'quality' | 'scale' | 'audio' | 'safety'
  int _selectedDisplayIndex = 0;
  String? _uacStatusNotice;
  Timer? _noticeTimer;

  bool _topBarRevealed = true;
  bool _hoveringTopBar = false;
  bool _lastIsFullscreen = false;
  bool _lastAutoHide = false;
  double _appliedTopInset = _topBarHeight;
  Timer? _autoHideTimer;
  final DateTime _sessionStartedAt = DateTime.now();
  Timer? _elapsedTimer;
  String _elapsedLabel = '00:00:00';

  final FocusNode _viewerFocusNode = FocusNode();
  final Map<int, Offset> _activePointers = <int, Offset>{};
  final Map<int, int> _pointerButtonsMask = <int, int>{};
  final Map<int, Offset> _trackpadDownPos = <int, Offset>{};
  final Map<int, int> _trackpadDownMs = <int, int>{};
  Offset? _lmbDragDownPos;
  final Map<String, Offset> _stickOffsets = <String, Offset>{};
  final Map<String, Offset> _lookPadLastPos = <String, Offset>{};
  final Map<String, Offset> _buttonDragPrev = <String, Offset>{};
  final Map<String, bool> _skillCancelled = <String, bool>{};
  final Set<String> _pressedControlIds = <String>{};
  final Set<String> _toggledControlIds = <String>{};

  bool get _isAutoHideActive =>
      widget.controller.isFullscreen || widget.controller.autoHideTopBar;

  bool get _isMacUnifiedTitlebar =>
      Platform.isMacOS &&
      Platform.environment['ZB_VIEWER_MODE'] == '1' &&
      !widget.controller.isFullscreen;

  @override
  void initState() {
    super.initState();
    PaintingBinding.instance.imageCache.maximumSize = 8;
    PaintingBinding.instance.imageCache.maximumSizeBytes = 32 * 1024 * 1024;
    if (widget.controller.streamConfig.useVirtualMonitor) {
      _selectedDisplayIndex = 3;
    }
    _lastIsFullscreen = widget.controller.isFullscreen;
    _lastAutoHide = widget.controller.autoHideTopBar;
    _topBarRevealed = !_isAutoHideActive;

    widget.controller.addListener(_onControllerUpdated);
    widget.controller.onNativeVideoClicked = () {
      if (mounted && _toolbarExpanded) {
        _setControlCenterState(expanded: false, submenu: null);
      }
    };
    widget.controller.onWinTopEdgeHover = () {
      if (mounted && _isAutoHideActive && !_topBarRevealed) {
        _revealTopBar();
      }
    };
    widget.controller.onWinCornerMenuRequested = () {
      if (mounted && widget.controller.isWinNativeViewerActive) {
        _openWindowsNativeControlMenu();
      }
    };
    widget.controller.onAudioNotice = (String msg) {
      if (mounted) {
        _showTransientNotice(msg);
      }
    };
    widget.controller.onPrivacyNotice = (String msg) {
      if (mounted) {
        _showTransientNotice(msg);
      }
    };

    _elapsedTimer = Timer.periodic(const Duration(seconds: 1), (_) {
      if (!mounted) return;
      final d = DateTime.now().difference(_sessionStartedAt);
      final hh = (d.inHours % 100).toString().padLeft(2, '0');
      final mm = (d.inMinutes % 60).toString().padLeft(2, '0');
      final ss = (d.inSeconds % 60).toString().padLeft(2, '0');
      setState(() => _elapsedLabel = '$hh:$mm:$ss');
    });

    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (mounted) _syncNativeTopInset(force: true);
    });
  }

  @override
  void didUpdateWidget(covariant ViewerOverlayPage oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (oldWidget.controller != widget.controller) {
      oldWidget.controller.removeListener(_onControllerUpdated);
      oldWidget.controller.onNativeVideoClicked = null;
      oldWidget.controller.onWinTopEdgeHover = null;
      oldWidget.controller.onWinCornerMenuRequested = null;
      oldWidget.controller.onAudioNotice = null;
      oldWidget.controller.onPrivacyNotice = null;

      _lastIsFullscreen = widget.controller.isFullscreen;
      _lastAutoHide = widget.controller.autoHideTopBar;
      widget.controller.addListener(_onControllerUpdated);
      widget.controller.onNativeVideoClicked = () {
        if (mounted && _toolbarExpanded) {
          _setControlCenterState(expanded: false, submenu: null);
        }
      };
      widget.controller.onWinTopEdgeHover = () {
        if (mounted && _isAutoHideActive && !_topBarRevealed) {
          _revealTopBar();
        }
      };
      widget.controller.onWinCornerMenuRequested = () {
        if (mounted && widget.controller.isWinNativeViewerActive) {
          _openWindowsNativeControlMenu();
        }
      };
      widget.controller.onAudioNotice = (String msg) {
        if (mounted) {
          _showTransientNotice(msg);
        }
      };
      widget.controller.onPrivacyNotice = (String msg) {
        if (mounted) {
          _showTransientNotice(msg);
        }
      };
      _syncNativeTopInset(force: true);
    }
  }

  void _onControllerUpdated() {
    if (!mounted) return;
    final ctrl = widget.controller;
    final fsChanged = ctrl.isFullscreen != _lastIsFullscreen;
    final ahChanged = ctrl.autoHideTopBar != _lastAutoHide;
    if (!fsChanged && !ahChanged) return;

    _lastIsFullscreen = ctrl.isFullscreen;
    _lastAutoHide = ctrl.autoHideTopBar;

    if (ctrl.isFullscreen) {
      // Entering fullscreen: immediately hide top bar to match UU Remote Fig 3!
      _autoHideTimer?.cancel();
      setState(() {
        _topBarRevealed = false;
        _toolbarExpanded = false;
        _activeControlSubmenu = null;
      });
    } else if (!ctrl.autoHideTopBar) {
      // Returning to windowed mode: show slim unified Fig 4 bar cleanly!
      _autoHideTimer?.cancel();
      setState(() => _topBarRevealed = true);
    } else {
      _scheduleAutoHide();
    }
    _syncNativeTopInset(force: true);
  }

  void _syncNativeTopInset({bool force = false}) {
    final ctrl = widget.controller;
    final double targetInset;
    if (ctrl.isWinNativeViewerActive) {
      // On Windows, native SwapChain sits over Flutter: give 34dp when bar is visible, 0 when hidden.
      targetInset = (_isAutoHideActive && !_topBarRevealed) ? 0.0 : _topBarHeight;
    } else {
      // On macOS, Flutter floats transparently over AVSampleBufferDisplayLayer:
      // in fullscreen/auto-hide, keep inset=0 so bar slides over video with ZERO resize jump!
      targetInset = _isAutoHideActive ? 0.0 : _topBarHeight;
    }
    if (force || (targetInset - _appliedTopInset).abs() > 0.1) {
      _appliedTopInset = targetInset;
      ctrl.setNativeTopInset(targetInset);
    }
  }

  void _revealTopBar() {
    _autoHideTimer?.cancel();
    if (!_topBarRevealed) {
      setState(() => _topBarRevealed = true);
      _syncNativeTopInset();
    }
    if (_isAutoHideActive && !_hoveringTopBar && !_toolbarExpanded) {
      _scheduleAutoHide();
    }
  }

  void _scheduleAutoHide() {
    _autoHideTimer?.cancel();
    if (!_isAutoHideActive) return;
    _autoHideTimer = Timer(const Duration(milliseconds: 2200), () {
      if (!mounted || !_isAutoHideActive || _hoveringTopBar || _toolbarExpanded) return;
      setState(() => _topBarRevealed = false);
      _syncNativeTopInset();
    });
  }

  void _setControlCenterState({required bool expanded, String? submenu}) {
    setState(() {
      _toolbarExpanded = expanded;
      _activeControlSubmenu = expanded ? submenu : null;
    });
    if (!expanded && _isAutoHideActive && !_hoveringTopBar) {
      _scheduleAutoHide();
    } else if (expanded) {
      _autoHideTimer?.cancel();
    }
  }

  void _openWindowsNativeControlMenu() {
    final ctrl = widget.controller;
    final cfg = ctrl.streamConfig;
    final cmd = ctrl.openWinNativeMenu();
    switch (cmd) {
      case 501:
        ctrl.setSuperScreen(enabled: true, width: 2560, height: 1440, fps: cfg.fps);
      case 502:
        ctrl.setSuperScreen(enabled: true, width: 3840, height: 2160, fps: cfg.fps);
      case 503:
        ctrl.setSuperScreen(enabled: true, width: 3440, height: 1440, fps: cfg.fps);
      case 500:
        ctrl.setSuperScreen(enabled: false, fps: cfg.fps, followHostResolution: true);
      case 100:
        ctrl.setFollowHostResolution(true);
      case 101:
        ctrl.updateStreamConfig(cfg.copyWith(width: 1280, height: 720, useVirtualMonitor: false), followHost: false);
      case 102:
        ctrl.updateStreamConfig(cfg.copyWith(width: 1600, height: 900, useVirtualMonitor: false), followHost: false);
      case 103:
        ctrl.updateStreamConfig(cfg.copyWith(width: 1920, height: 1080, useVirtualMonitor: false), followHost: false);
      case 104:
        ctrl.updateStreamConfig(cfg.copyWith(width: 2560, height: 1440, useVirtualMonitor: false), followHost: false);
      case 105:
        ctrl.updateStreamConfig(cfg.copyWith(width: 3840, height: 2160, useVirtualMonitor: false), followHost: false);
      case 201:
        ctrl.setJpegQuality(95);
      case 202:
        ctrl.setJpegQuality(85);
      case 203:
        ctrl.setJpegQuality(72);
      case 204:
        ctrl.setJpegQuality(55);
      case 211:
        ctrl.updateStreamConfig(cfg.copyWith(fps: 120));
      case 212:
        ctrl.updateStreamConfig(cfg.copyWith(fps: 90));
      case 213:
        ctrl.updateStreamConfig(cfg.copyWith(fps: 60));
      case 214:
        ctrl.updateStreamConfig(cfg.copyWith(fps: 30));
      case 215:
        ctrl.updateStreamConfig(cfg.copyWith(fps: 144));
      case 216:
        ctrl.updateStreamConfig(cfg.copyWith(fps: 240));
      case 301:
        ctrl.setFillViewport(false);
      case 302:
        ctrl.setFillViewport(true);
      case 310:
        unawaited(ctrl.toggleFullscreen());
      case 311:
        ctrl.setAutoHideTopBar(!ctrl.autoHideTopBar);
      case 312:
        ctrl.setShowStatsHud(!ctrl.showStatsHud);
      case 313:
        ctrl.setVrrLowLatencyEnabled(!ctrl.vrrLowLatencyEnabled);
      case 800:
        ctrl.setHostPrivacyMode(HostPrivacyMode.disabled);
      case 801:
        ctrl.setHostPrivacyMode(HostPrivacyMode.blankDisplay);
      case 802:
        ctrl.setHostPrivacyMode(HostPrivacyMode.screensaver);
      case 803:
        unawaited(showPrivacyScreensaverSettingsDialog(context, ctrl));
      case 401:
        _triggerUacSasPenetration();
      case 402:
        ctrl.releaseAllKeys();
      case 403:
        ctrl.pullRemoteSelectedFiles();
      case 404:
        ctrl.setViewOnlyMode(!ctrl.viewOnlyMode);
      case 701:
        ctrl.setRemoteAudioEnabled(!ctrl.remoteAudioEnabled);
      case 702:
        ctrl.setMicEnabled(!ctrl.micEnabled);
      case 600:
        unawaited(ctrl.disconnect().then((_) => widget.onDisconnected()));
      default:
        break;
    }
  }

  @override
  void dispose() {
    widget.controller.removeListener(_onControllerUpdated);
    widget.controller.onNativeVideoClicked = null;
    widget.controller.onWinTopEdgeHover = null;
    widget.controller.onWinCornerMenuRequested = null;
    widget.controller.onAudioNotice = null;
    widget.controller.onPrivacyNotice = null;
    widget.controller.setWinPopoverHole(open: false);
    _autoHideTimer?.cancel();
    _elapsedTimer?.cancel();
    _noticeTimer?.cancel();
    _viewerFocusNode.dispose();
    _activePointers.clear();
    _pointerButtonsMask.clear();
    _stickOffsets.clear();
    _lookPadLastPos.clear();
    _buttonDragPrev.clear();
    _skillCancelled.clear();
    _pressedControlIds.clear();
    _toggledControlIds.clear();
    super.dispose();
  }

  void _showTransientNotice(String message) {
    _noticeTimer?.cancel();
    setState(() => _uacStatusNotice = message);
    _noticeTimer = Timer(const Duration(seconds: 4), () {
      if (mounted) {
        setState(() => _uacStatusNotice = null);
      }
    });
  }

  void _triggerUacSasPenetration() {
    final ctrl = widget.controller;
    ctrl.sendSasCad();
    if (ctrl.privacyScreenEnabled) {
      ctrl.togglePrivacyScreen();
    }
    _showTransientNotice(
      'Session 0 UAC / Ctrl+Alt+Del (SendSAS) 穿透已触发 · 安全桌面恢复 <= 150 ms · 隐私屏已自动撤除',
    );
  }

  void _selectDisplayTarget(_DisplayTargetOption option) {
    final cfg = widget.controller.streamConfig;
    setState(() => _selectedDisplayIndex = option.index);
    widget.controller.updateStreamConfig(
      cfg.copyWith(useVirtualMonitor: option.isVirtual),
    );
    _showTransientNotice(
      option.isVirtual
          ? '已切换至 IDD 虚拟显示器 (${cfg.width}×${cfg.height}@${cfg.fps}Hz)，会话结束自动回滚原拓扑'
          : '已切换显示输出：${option.label}',
    );
  }

  void _applyDisplayPreset(_IddMonitorPreset preset) {
    final cfg = widget.controller.streamConfig;
    setState(() => _selectedDisplayIndex = 3);
    widget.controller.updateStreamConfig(
      cfg.copyWith(
        useVirtualMonitor: true,
        width: preset.width,
        height: preset.height,
        fps: preset.fps,
        bitrateKbps: preset.bitrateKbps,
      ),
    );
    _showTransientNotice('IDD 虚拟屏档位已应用：${preset.label}');
  }

  Color _badgeColor(ZbLinkBadge badge) {
    switch (badge) {
      case ZbLinkBadge.lanDirect:
        return const Color(0xFF22C55E); // Green
      case ZbLinkBadge.ipv6P2p:
        return const Color(0xFF3B82F6); // Blue
      case ZbLinkBadge.natPunchP2p:
        return const Color(0xFF06B6D4); // Cyan
      case ZbLinkBadge.relayFallback:
        return const Color(0xFFF59E0B); // Amber
    }
  }

  static const List<(int, int)> _mouseMaskToButton = <(int, int)>[
    (kPrimaryMouseButton, HudMouseButton.left),
    (kSecondaryMouseButton, HudMouseButton.right),
    (kMiddleMouseButton, HudMouseButton.middle),
    (kBackMouseButton, 3),
    (kForwardMouseButton, 4),
  ];

  void _syncPointerButtonMask(int pointerId, int newMask, Offset pos, Size viewport) {
    final prevMask = _pointerButtonsMask[pointerId] ?? 0;
    if (prevMask == newMask) return;
    _pointerButtonsMask[pointerId] = newMask;
    final (nx, ny) = _toNormCoords(pos, viewport);
    widget.controller.sendMouseAbs(nx, ny, immediate: true);
    for (final (bit, btn) in _mouseMaskToButton) {
      final wasDown = (prevMask & bit) != 0;
      final isDown = (newMask & bit) != 0;
      if (!wasDown && isDown) {
        if (btn == HudMouseButton.left) {
          _lmbDragDownPos = pos;
        }
        widget.controller.sendMouseButton(btn, true);
      } else if (wasDown && !isDown) {
        widget.controller.sendMouseButton(btn, false);
      }
    }
  }

  void _handleBackgroundPointerHover(PointerHoverEvent ev, Size viewport) {
    if (widget.controller.viewOnlyMode) return;
    final (nx, ny) = _toNormCoords(ev.localPosition, viewport);
    widget.controller.sendMouseAbs(nx, ny);
  }

  void _handleBackgroundPointerSignal(PointerSignalEvent ev) {
    if (widget.controller.viewOnlyMode) return;
    if (ev is PointerScrollEvent) {
      final dy = (-ev.scrollDelta.dy / 40.0).round();
      final dx = (ev.scrollDelta.dx / 40.0).round();
      if (dx != 0 || dy != 0) {
        widget.controller.sendMouseWheel(dx, dy);
      }
    }
  }

  KeyEventResult _handleKeyEvent(FocusNode node, KeyEvent ev) {
    if (widget.controller.viewOnlyMode) return KeyEventResult.ignored;
    // On macOS native viewer window, MainFlutterWindow.sendEvent captures ALL hardware keys
    // natively (bypassing macOS Chinese IME & Flutter focus loss), so avoid double-sending.
    if (Platform.isMacOS && widget.controller.isNativeVideoActive) {
      return KeyEventResult.handled;
    }
    final usage = ev.physicalKey.usbHidUsage;
    if ((usage & 0xFFFF0000) != 0x00070000) return KeyEventResult.ignored;
    final hid = usage & 0xFF;
    if (hid == 0) return KeyEventResult.ignored;
    if (ev is KeyDownEvent || ev is KeyRepeatEvent) {
      widget.controller.sendKey(hid, true);
      return KeyEventResult.handled;
    }
    if (ev is KeyUpEvent) {
      widget.controller.sendKey(hid, false);
      return KeyEventResult.handled;
    }
    return KeyEventResult.ignored;
  }

  void _handleBackgroundPointerDown(PointerDownEvent ev, Size viewport) {
    if (_toolbarExpanded) {
      _setControlCenterState(expanded: false, submenu: null);
    }
    if (!_viewerFocusNode.hasFocus) {
      _viewerFocusNode.requestFocus();
    }
    if (widget.controller.viewOnlyMode) return;
    _activePointers[ev.pointer] = ev.localPosition;
    if (widget.controller.touchMode == TouchInteractionMode.directTouch) {
      // Touch screens report ev.buttons == 0 or kPrimaryMouseButton; default touch to Left click.
      final effMask = ev.buttons != 0 ? ev.buttons : kPrimaryMouseButton;
      _syncPointerButtonMask(ev.pointer, effMask, ev.localPosition, viewport);
    } else {
      _trackpadDownPos[ev.pointer] = ev.localPosition;
      _trackpadDownMs[ev.pointer] = DateTime.now().millisecondsSinceEpoch;
    }
  }

  void _handleBackgroundPointerMove(PointerMoveEvent ev, Size viewport) {
    if (widget.controller.viewOnlyMode) return;
    final prev = _activePointers[ev.pointer] ?? ev.localPosition;
    _activePointers[ev.pointer] = ev.localPosition;

    if (widget.controller.relativePointerLocked ||
        widget.controller.touchMode == TouchInteractionMode.trackpadPointer) {
      final dx = (ev.localPosition.dx - prev.dx).round();
      final dy = (ev.localPosition.dy - prev.dy).round();
      if (dx != 0 || dy != 0) {
        widget.controller.sendMouseRel(dx, dy);
      }
    } else {
      final (nx, ny) = _toNormCoords(ev.localPosition, viewport);
      widget.controller.sendMouseAbs(nx, ny);
      // Track chorded mouse button presses/releases mid-drag (e.g. LMB + RMB simultaneously)!
      if (ev.kind == PointerDeviceKind.mouse) {
        _syncPointerButtonMask(ev.pointer, ev.buttons, ev.localPosition, viewport);
      }
    }
  }

  void _handleBackgroundPointerUp(PointerUpEvent ev, Size viewport) {
    if (widget.controller.viewOnlyMode) {
      _activePointers.remove(ev.pointer);
      _pointerButtonsMask.remove(ev.pointer);
      _lmbDragDownPos = null;
      return;
    }
    _activePointers.remove(ev.pointer);
    final prevMask = _pointerButtonsMask.remove(ev.pointer) ?? kPrimaryMouseButton;
    final hadLeft = (prevMask & kPrimaryMouseButton) != 0;
    final downPos = hadLeft ? _lmbDragDownPos : null;
    if (hadLeft) {
      _lmbDragDownPos = null;
    }
    final pos = ev.localPosition;
    final droppedOutside =
        downPos != null &&
        (pos.dx < -8 || pos.dy < -8 || pos.dx > viewport.width + 8 || pos.dy > viewport.height + 8) &&
        (pos - downPos).distance >= 24.0;
    if (widget.controller.touchMode == TouchInteractionMode.directTouch) {
      if (droppedOutside) {
        // Cancel remote Explorer/Finder drag BEFORE releasing LMB so remote files are never moved.
        widget.controller.sendKey(0x29, true);
        widget.controller.sendKey(0x29, false);
      } else {
        final (nx, ny) = _toNormCoords(pos, viewport);
        widget.controller.sendMouseAbs(nx, ny, immediate: true);
      }
      for (final (bit, btn) in _mouseMaskToButton) {
        if ((prevMask & bit) != 0) {
          widget.controller.sendMouseButton(btn, false);
        }
      }
    } else {
      final tpDown = _trackpadDownPos.remove(ev.pointer);
      final tpMs = _trackpadDownMs.remove(ev.pointer) ?? 0;
      final elapsed = DateTime.now().millisecondsSinceEpoch - tpMs;
      if (tpDown != null && elapsed <= 240 && (pos - tpDown).distance < 12.0) {
        final btn = _activePointers.isNotEmpty ? HudMouseButton.right : HudMouseButton.left;
        widget.controller.sendMouseButton(btn, true);
        widget.controller.sendMouseButton(btn, false);
      }
    }
    if (droppedOutside) {
      widget.controller.pullRemoteSelectedFiles(fromEdgeDrag: true);
    }
  }

  void _handleBackgroundPointerCancel(PointerCancelEvent ev) {
    _activePointers.remove(ev.pointer);
    _pointerButtonsMask.remove(ev.pointer);
    _trackpadDownPos.remove(ev.pointer);
    _trackpadDownMs.remove(ev.pointer);
    _lmbDragDownPos = null;
    widget.controller.releaseAllKeys();
  }

  (int, int) _toNormCoords(Offset pos, Size viewport) {
    final vw = math.max(1.0, viewport.width);
    final vh = math.max(1.0, viewport.height);
    if (widget.controller.fillViewport) {
      final nx = ((pos.dx / vw).clamp(0.0, 1.0) * 1000000.0).round();
      final ny = ((pos.dy / vh).clamp(0.0, 1.0) * 1000000.0).round();
      return (nx, ny);
    }
    // Map cursor accurately onto the actual BoxFit.contain rendered image rect (zero letterbox drift).
    final srcW = math.max(1.0, widget.controller.remoteScreenWidth.toDouble());
    final srcH = math.max(1.0, widget.controller.remoteScreenHeight.toDouble());
    final fitted = applyBoxFit(BoxFit.contain, Size(srcW, srcH), Size(vw, vh));
    final dstW = math.max(1.0, fitted.destination.width);
    final dstH = math.max(1.0, fitted.destination.height);
    final offsetX = (vw - dstW) / 2.0;
    final offsetY = (vh - dstH) / 2.0;
    final nx = (((pos.dx - offsetX) / dstW).clamp(0.0, 1.0) * 1000000.0).round();
    final ny = (((pos.dy - offsetY) / dstH).clamp(0.0, 1.0) * 1000000.0).round();
    return (nx, ny);
  }

  void _dispatchTrigger(ButtonTrigger trigger, bool pressed) {
    switch (trigger) {
      case KeyButtonTrigger(:final hid):
        widget.controller.sendKey(hid, pressed);
      case MouseButtonTrigger(:final button):
        widget.controller.sendMouseButton(button, pressed);
      case GamepadButtonTrigger(:final slotIndex, :final buttonBit):
        widget.controller.sendGamepad(
          slotIndex: slotIndex,
          buttons: pressed ? buttonBit : 0,
          lt: 0,
          rt: 0,
          lx: 0,
          ly: 0,
          rx: 0,
          ry: 0,
        );
    }
  }

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: widget.controller,
      builder: (BuildContext context, _) {
        final ctrl = widget.controller;
        final metrics = ctrl.metrics;
        final profile = ctrl.activeHudProfile;
        final isMigrating = ctrl.lifecycle == SessionLifecycleState.migrating;
        final autoHide = _isAutoHideActive;
        final double videoTopPadding =
            ctrl.isAndroidNativeVideoActive
                ? 0.0
                : (ctrl.isWinNativeViewerActive
                    ? ((autoHide && !_topBarRevealed) ? 0.0 : _topBarHeight)
                    : (autoHide ? 0.0 : _topBarHeight));

        return Scaffold(
          // MANDATORY: alpha = 0 transparent surface exposing native GPU video layer underneath.
          backgroundColor: Colors.transparent,
          body: Focus(
            focusNode: _viewerFocusNode,
            autofocus: true,
            onKeyEvent: _handleKeyEvent,
            child: Stack(
              fit: StackFit.expand,
              children: <Widget>[
                // 1. Video Viewport & Remote Pointer Layer (sits at top=34 in pinned windowed mode,
                //    top=0 in fullscreen / auto-hide mode so remote screen fills 100% with 0px jump!).
                Positioned.fill(
                  top: videoTopPadding,
                  child: LayoutBuilder(
                    builder: (BuildContext context, BoxConstraints constraints) {
                      final viewport = Size(constraints.maxWidth, constraints.maxHeight);
                      final decodedImage = ctrl.decodedFrame;
                      return Stack(
                        fit: StackFit.expand,
                        children: <Widget>[
                          if (ctrl.isNativeVideoActive)
                            const Positioned.fill(
                              child: ColoredBox(color: Colors.transparent),
                            )
                          else if (decodedImage != null)
                            Positioned.fill(
                              child: ColoredBox(
                                color: Colors.black,
                                child: RawImage(
                                  image: decodedImage,
                                  fit: ctrl.fillViewport ? BoxFit.fill : BoxFit.contain,
                                  filterQuality: FilterQuality.medium,
                                ),
                              ),
                            )
                          else
                            const Positioned.fill(
                              child: ColoredBox(
                                color: Color(0xFF090D16),
                                child: Center(
                                  child: Column(
                                    mainAxisSize: MainAxisSize.min,
                                    children: <Widget>[
                                      CircularProgressIndicator(strokeWidth: 2.5),
                                      SizedBox(height: 14),
                                      Text(
                                        '已建立连接，正在接收远端桌面画面...',
                                        style: TextStyle(color: Colors.white70, fontSize: 13),
                                      ),
                                    ],
                                  ),
                                ),
                              ),
                            ),

                          // Pointer & hover capture layer for desktop / direct-touch / trackpad input.
                          Positioned.fill(
                            child: MouseRegion(
                              onHover: (PointerHoverEvent e) =>
                                  _handleBackgroundPointerHover(e, viewport),
                              child: Listener(
                                behavior: HitTestBehavior.opaque,
                                onPointerDown: (PointerDownEvent e) =>
                                    _handleBackgroundPointerDown(e, viewport),
                                onPointerMove: (PointerMoveEvent e) =>
                                    _handleBackgroundPointerMove(e, viewport),
                                onPointerUp: (PointerUpEvent e) =>
                                    _handleBackgroundPointerUp(e, viewport),
                                onPointerCancel: _handleBackgroundPointerCancel,
                                onPointerSignal: _handleBackgroundPointerSignal,
                                child: const SizedBox.expand(),
                              ),
                            ),
                          ),

                          // Programmable Virtual Game HUD Layer (Android / optional desktop preview).
                          if (ctrl.hudVisible)
                            ...profile.controls.map(
                              (HudControl hudCtrl) => _buildLiveHudControl(
                                hudCtrl,
                                viewport,
                                profile.globalOpacity,
                              ),
                            ),
                        ],
                      );
                    },
                  ),
                ),

                // 2. Top-edge hover sensor (when auto-hidden on macOS/fallback, moving cursor to
                //    top 6px anywhere smoothly slides the slim top bar down with ZERO floating icon).
                if (autoHide && !_topBarRevealed && !ctrl.isWinNativeViewerActive)
                  Positioned(
                    top: 0,
                    left: 0,
                    right: 0,
                    height: 6,
                    child: MouseRegion(
                      opaque: false,
                      hitTestBehavior: HitTestBehavior.translucent,
                      onEnter: (_) => _revealTopBar(),
                      child: const SizedBox.expand(),
                    ),
                  ),

                // 3. Auto-hiding UU Remote Top Control Bar (Windowed = Fig 4; Fullscreen slides up!)
                AnimatedPositioned(
                  duration: const Duration(milliseconds: 180),
                  curve: Curves.easeOutCubic,
                  top: (!autoHide || _topBarRevealed) ? 0 : -(_topBarHeight + 4),
                  left: 0,
                  right: 0,
                  height: _topBarHeight,
                  child: MouseRegion(
                    onEnter: (_) {
                      _hoveringTopBar = true;
                      _autoHideTimer?.cancel();
                    },
                    onExit: (_) {
                      _hoveringTopBar = false;
                      if (_isAutoHideActive && !_toolbarExpanded) {
                        _scheduleAutoHide();
                      }
                    },
                    child: _buildUuTopControlBar(metrics, isMigrating),
                  ),
                ),

                // 4. Floating Banners & Cascading Light-Blue UU "控制中心" Popover
                Positioned(
                  top: _topBarHeight + 6,
                  left: 12,
                  right: 12,
                  child: Column(
                    mainAxisSize: MainAxisSize.min,
                    crossAxisAlignment: CrossAxisAlignment.end,
                    children: <Widget>[
                      if (isMigrating) ...<Widget>[
                        _buildMigrationProtectionBanner(),
                        const SizedBox(height: 6),
                      ],
                      if (ctrl.privacyScreenEnabled) ...<Widget>[
                        _buildPrivacyWatchdogBadge(),
                        const SizedBox(height: 6),
                      ],
                      if (_uacStatusNotice != null) ...<Widget>[
                        _buildUacStatusNoticeBanner(_uacStatusNotice!),
                        const SizedBox(height: 6),
                      ],
                      if (_toolbarExpanded) _buildUuControlCenterPopover(),
                    ],
                  ),
                ),

                // 6. Compact Dark Translucent Bottom-Right Stats HUD (matches UU Figs 3 & 4!)
                //    (Windows renders an identical native WS_EX_LAYERED HUD above D3D11 SwapChain.)
                if (ctrl.showStatsHud && !ctrl.isWinNativeViewerActive)
                  Positioned(
                    right: 10,
                    bottom: 10,
                    child: IgnorePointer(
                      child: _buildBottomRightStatsHud(metrics),
                    ),
                  ),

                // 7. Cross-Device Drag-and-Drop Hover Guide Overlay (macOS; non-blocking)
                if (ctrl.fileDropHovering && !ctrl.isWinNativeViewerActive)
                  Positioned.fill(
                    top: videoTopPadding,
                    child: IgnorePointer(
                      child: _buildFileDropHoverOverlay(),
                    ),
                  ),

                // 8. Bottom-Center Floating File Transfer Progress / Saved Toast (macOS)
                //    (Windows displays a matching native WS_EX_LAYERED toast above D3D11 SwapChain.)
                if (ctrl.activeDragTransfer != null && !ctrl.isWinNativeViewerActive)
                  Positioned(
                    left: 0,
                    right: 0,
                    bottom: 16,
                    child: IgnorePointer(
                      child: Center(
                        child: _buildDragTransferToast(ctrl.activeDragTransfer!),
                      ),
                    ),
                  ),
              ],
            ),
          ),
        );
      },
    );
  }

  Widget _buildFileDropHoverOverlay() {
    return Container(
      color: const Color(0x331677FF),
      child: Center(
        child: Container(
          padding: const EdgeInsets.symmetric(horizontal: 24, vertical: 16),
          decoration: BoxDecoration(
            color: const Color(0xEC0F172A),
            borderRadius: BorderRadius.circular(14),
            border: Border.all(color: const Color(0xFF60A5FA), width: 1.5),
            boxShadow: const <BoxShadow>[
              BoxShadow(color: Color(0x55000000), blurRadius: 20, offset: Offset(0, 8)),
            ],
          ),
          child: const Row(
            mainAxisSize: MainAxisSize.min,
            children: <Widget>[
              Icon(Icons.file_upload_outlined, color: Color(0xFF60A5FA), size: 22),
              SizedBox(width: 10),
              Text(
                '松开鼠标即可将文件或文件夹传输到远端当前目录',
                style: TextStyle(
                  color: Colors.white,
                  fontSize: 14,
                  fontWeight: FontWeight.w600,
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }

  Widget _buildDragTransferToast(ActiveDragTransferStatus tr) {
    final pct = (tr.progress * 100).round();
    final Color accent = !tr.completed
        ? const Color(0xFF3B82F6)
        : (tr.ok ? const Color(0xFF22C55E) : const Color(0xFFEF4444));
    final String titleText;
    if (!tr.completed) {
      titleText = '${tr.isUpload ? '正在传输' : '正在拉取'} ${tr.fileName}  $pct%';
    } else if (tr.ok) {
      final dst = tr.savedPath.isNotEmpty ? tr.savedPath : tr.fileName;
      titleText = '${tr.isUpload ? '已保存至远端' : '已保存至本机'}：$dst';
    } else {
      titleText = tr.error.isNotEmpty ? tr.error : '传输失败：${tr.fileName}';
    }

    return Container(
      constraints: const BoxConstraints(minWidth: 260, maxWidth: 420),
      padding: const EdgeInsets.fromLTRB(14, 9, 14, 8),
      decoration: BoxDecoration(
        color: const Color(0xE8161D29),
        borderRadius: BorderRadius.circular(10),
        border: Border.all(color: accent.withValues(alpha: 0.45)),
        boxShadow: const <BoxShadow>[
          BoxShadow(color: Color(0x4D000000), blurRadius: 14, offset: Offset(0, 6)),
        ],
      ),
      child: Column(
        mainAxisSize: MainAxisSize.min,
        crossAxisAlignment: CrossAxisAlignment.start,
        children: <Widget>[
          Row(
            mainAxisSize: MainAxisSize.min,
            children: <Widget>[
              Icon(
                !tr.completed
                    ? (tr.isUpload ? Icons.upload_file_rounded : Icons.download_rounded)
                    : (tr.ok ? Icons.check_circle_rounded : Icons.error_outline_rounded),
                size: 15,
                color: accent,
              ),
              const SizedBox(width: 7),
              Flexible(
                child: Text(
                  titleText,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: const TextStyle(
                    color: Color(0xFFECF2F8),
                    fontSize: 12,
                    fontWeight: FontWeight.w500,
                  ),
                ),
              ),
            ],
          ),
          const SizedBox(height: 6),
          ClipRRect(
            borderRadius: BorderRadius.circular(2),
            child: LinearProgressIndicator(
              value: tr.completed ? 1.0 : tr.progress,
              minHeight: 3,
              backgroundColor: const Color(0xFF334155),
              valueColor: AlwaysStoppedAnimation<Color>(accent),
            ),
          ),
        ],
      ),
    );
  }

  /// Crisp 34px UU Remote windowed top bar (Fig 4): ONLY hostname + active screen pill +
  /// green signal bars + elapsed timer on the left, and clean "控制中心" on the right.
  Widget _buildTopBarTransferPill(ActiveDragTransferStatus tr) {
    final pct = (tr.progress * 100).round();
    final Color fg = !tr.completed
        ? const Color(0xFF1677FF)
        : (tr.ok ? const Color(0xFF15803D) : const Color(0xFFDC2626));
    final String label = !tr.completed
        ? '${tr.isUpload ? '传文件中' : '拉取中'} $pct%'
        : (tr.ok ? (tr.isUpload ? '✓ 已保存至远端' : '✓ 已拉取至本机') : '✕ 传输失败');
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 2),
      decoration: BoxDecoration(
        color: fg.withValues(alpha: 0.10),
        borderRadius: BorderRadius.circular(10),
        border: Border.all(color: fg.withValues(alpha: 0.30)),
      ),
      child: Text(
        label,
        style: TextStyle(
          color: fg,
          fontSize: 11,
          fontWeight: FontWeight.w600,
        ),
      ),
    );
  }

  Widget _buildUuTopControlBar(ZbSessionMetrics metrics, bool isMigrating) {
    final ctrl = widget.controller;
    final cfg = ctrl.streamConfig;
    final badgeColor = _badgeColor(metrics.linkBadge);
    final screenTag = ctrl.superScreenEnabled
        ? (cfg.width >= 3800
            ? '超级屏 4K'
            : (cfg.width == 3440 ? '带鱼超级屏' : '超级屏 2K'))
        : '物理屏';

    return Container(
      height: _topBarHeight,
      padding: EdgeInsets.only(left: _isMacUnifiedTitlebar ? 74 : 12, right: 10),
      decoration: const BoxDecoration(
        color: Color(0xF2EEF2F7),
        border: Border(bottom: BorderSide(color: Color(0xFFD6DFEA))),
      ),
      child: Row(
        children: <Widget>[
          if (widget.remoteHostName != null && widget.remoteHostName!.isNotEmpty) ...<Widget>[
            Text(
              widget.remoteHostName!,
              maxLines: 1,
              overflow: TextOverflow.ellipsis,
              style: const TextStyle(
                color: Color(0xFF1E293B),
                fontSize: 12,
                fontWeight: FontWeight.w600,
              ),
            ),
            const SizedBox(width: 8),
          ],
          Container(
            padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 3),
            decoration: BoxDecoration(
              color: Colors.white,
              borderRadius: BorderRadius.circular(6),
              border: Border.all(
                color: ctrl.superScreenEnabled
                    ? const Color(0xFF93C5FD)
                    : const Color(0xFFD5DFEC),
              ),
            ),
            child: Row(
              mainAxisSize: MainAxisSize.min,
              children: <Widget>[
                Icon(
                  ctrl.superScreenEnabled
                      ? Icons.auto_awesome_mosaic_outlined
                      : Icons.desktop_windows_outlined,
                  size: 12,
                  color: ctrl.superScreenEnabled
                      ? const Color(0xFF1677FF)
                      : const Color(0xFF475569),
                ),
                const SizedBox(width: 4),
                Text(
                  screenTag,
                  style: TextStyle(
                    color: ctrl.superScreenEnabled
                        ? const Color(0xFF1677FF)
                        : const Color(0xFF1E293B),
                    fontSize: 11.5,
                    fontWeight: FontWeight.w500,
                  ),
                ),
              ],
            ),
          ),
          if (ctrl.viewOnlyMode) ...<Widget>[
            const SizedBox(width: 8),
            Tooltip(
              message: '当前为纯观看模式（禁止键鼠操控与拖放），点击恢复操控',
              child: InkWell(
                borderRadius: BorderRadius.circular(6),
                onTap: () => ctrl.setViewOnlyMode(false),
                child: Container(
                  padding: const EdgeInsets.symmetric(horizontal: 7, vertical: 2),
                  decoration: BoxDecoration(
                    color: const Color(0xFFFEF3C7),
                    borderRadius: BorderRadius.circular(6),
                    border: Border.all(color: const Color(0xFFF59E0B)),
                  ),
                  child: const Row(
                    mainAxisSize: MainAxisSize.min,
                    children: <Widget>[
                      Icon(Icons.visibility_outlined, size: 12, color: Color(0xFFB45309)),
                      SizedBox(width: 4),
                      Text(
                        '纯观看',
                        style: TextStyle(
                          color: Color(0xFFB45309),
                          fontSize: 11,
                          fontWeight: FontWeight.w600,
                        ),
                      ),
                    ],
                  ),
                ),
              ),
            ),
          ],
          const SizedBox(width: 10),
          Icon(
            Icons.signal_cellular_alt_rounded,
            size: 14,
            color: isMigrating ? Colors.amber : badgeColor,
          ),
          const SizedBox(width: 4),
          Text(
            _elapsedLabel,
            style: const TextStyle(
              color: Color(0xFF475569),
              fontSize: 11.5,
              fontFeatures: <FontFeature>[FontFeature.tabularFigures()],
            ),
          ),
          if (ctrl.activeDragTransfer != null) ...<Widget>[
            const SizedBox(width: 10),
            _buildTopBarTransferPill(ctrl.activeDragTransfer!),
          ],
          Expanded(
            child: Listener(
              behavior: HitTestBehavior.translucent,
              onPointerDown: (PointerDownEvent ev) {
                if ((ev.buttons & kPrimaryMouseButton) != 0) {
                  ctrl.startMacWindowDrag();
                }
              },
              child: GestureDetector(
                behavior: HitTestBehavior.translucent,
                onDoubleTap: () => unawaited(ctrl.toggleFullscreen()),
                child: const SizedBox.expand(),
              ),
            ),
          ),
          Tooltip(
            message: ctrl.remoteAudioEnabled ? '关闭被控端声音' : '开启被控端声音',
            child: InkWell(
              borderRadius: BorderRadius.circular(6),
              onTap: () => ctrl.setRemoteAudioEnabled(!ctrl.remoteAudioEnabled),
              child: Padding(
                padding: const EdgeInsets.all(5),
                child: Icon(
                  ctrl.remoteAudioEnabled
                      ? Icons.volume_up_rounded
                      : Icons.volume_off_rounded,
                  size: 14,
                  color: ctrl.remoteAudioEnabled
                      ? const Color(0xFF1677FF)
                      : const Color(0xFF94A3B8),
                ),
              ),
            ),
          ),
          const SizedBox(width: 2),
          Tooltip(
            message: ctrl.viewOnlyMode
                ? '纯观看模式下已禁用麦克风传音'
                : (ctrl.micEnabled ? '关闭本机麦克风传音' : '开启本机麦克风传音'),
            child: InkWell(
              borderRadius: BorderRadius.circular(6),
              onTap: () => ctrl.setMicEnabled(!ctrl.micEnabled),
              child: Padding(
                padding: const EdgeInsets.all(5),
                child: Icon(
                  ctrl.micEnabled ? Icons.mic_rounded : Icons.mic_off_rounded,
                  size: 14,
                  color: ctrl.viewOnlyMode
                      ? const Color(0xFFCBD5E1)
                      : (ctrl.micEnabled
                          ? const Color(0xFFEF4444)
                          : const Color(0xFF64748B)),
                ),
              ),
            ),
          ),
          const SizedBox(width: 2),
          Tooltip(
            message: ctrl.viewOnlyMode ? '退出纯观看模式（恢复操控）' : '开启纯观看模式（禁止误触）',
            child: InkWell(
              borderRadius: BorderRadius.circular(6),
              onTap: () => ctrl.setViewOnlyMode(!ctrl.viewOnlyMode),
              child: Padding(
                padding: const EdgeInsets.all(5),
                child: Icon(
                  ctrl.viewOnlyMode
                      ? Icons.visibility_rounded
                      : Icons.visibility_outlined,
                  size: 14,
                  color: ctrl.viewOnlyMode
                      ? const Color(0xFFD97706)
                      : const Color(0xFF64748B),
                ),
              ),
            ),
          ),
          const SizedBox(width: 2),
          Tooltip(
            message: ctrl.autoHideTopBar ? '固定顶部栏' : '自动上移隐藏顶部栏',
            child: InkWell(
              borderRadius: BorderRadius.circular(6),
              onTap: () => ctrl.setAutoHideTopBar(!ctrl.autoHideTopBar),
              child: Padding(
                padding: const EdgeInsets.all(5),
                child: Icon(
                  ctrl.autoHideTopBar
                      ? Icons.push_pin_outlined
                      : Icons.vertical_align_top_rounded,
                  size: 14,
                  color: ctrl.autoHideTopBar
                      ? const Color(0xFF1677FF)
                      : const Color(0xFF64748B),
                ),
              ),
            ),
          ),
          const SizedBox(width: 2),
          Tooltip(
            message: ctrl.isFullscreen ? '退出全屏' : '进入全屏',
            child: InkWell(
              borderRadius: BorderRadius.circular(6),
              onTap: () => unawaited(ctrl.toggleFullscreen()),
              child: Padding(
                padding: const EdgeInsets.all(5),
                child: Icon(
                  ctrl.isFullscreen
                      ? Icons.fullscreen_exit_rounded
                      : Icons.fullscreen_rounded,
                  size: 15,
                  color: const Color(0xFF475569),
                ),
              ),
            ),
          ),
          const SizedBox(width: 4),
          Material(
            color: _toolbarExpanded ? const Color(0xFFDCE8FA) : Colors.transparent,
            borderRadius: BorderRadius.circular(6),
            child: InkWell(
              borderRadius: BorderRadius.circular(6),
              onTap: () {
                if (widget.controller.isWinNativeViewerActive) {
                  _openWindowsNativeControlMenu();
                  return;
                }
                _setControlCenterState(
                  expanded: !_toolbarExpanded,
                  submenu: null,
                );
              },
              child: const Padding(
                padding: EdgeInsets.symmetric(horizontal: 8, vertical: 4),
                child: Row(
                  mainAxisSize: MainAxisSize.min,
                  children: <Widget>[
                    Icon(Icons.tune_rounded, size: 14, color: Color(0xFF334155)),
                    SizedBox(width: 5),
                    Text(
                      '控制中心',
                      style: TextStyle(
                        color: Color(0xFF1E293B),
                        fontSize: 12,
                        fontWeight: FontWeight.w500,
                      ),
                    ),
                  ],
                ),
              ),
            ),
          ),
        ],
      ),
    );
  }

  /// Compact bottom-right dark translucent monospace telemetry box (matches UU Figs 3 & 4).
  Widget _buildBottomRightStatsHud(ZbSessionMetrics metrics) {
    final ctrl = widget.controller;
    final bitrateMbps = (metrics.bitrateKbps / 1000.0).toStringAsFixed(1);
    final resH = ctrl.remoteScreenHeight > 0 ? ctrl.remoteScreenHeight : ctrl.streamConfig.height;
    final engine = ctrl.decodeEngineBadge.isNotEmpty ? ' · ${ctrl.decodeEngineBadge}' : '';
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 6),
      decoration: BoxDecoration(
        color: const Color(0xBF1E232B),
        borderRadius: BorderRadius.circular(6),
      ),
      child: DefaultTextStyle(
        style: const TextStyle(
          color: Color(0xF0EDF2F7),
          fontSize: 10.5,
          height: 1.32,
          fontFamily: 'Menlo',
          fontFeatures: <FontFeature>[FontFeature.tabularFigures()],
        ),
        child: Column(
          mainAxisSize: MainAxisSize.min,
          crossAxisAlignment: CrossAxisAlignment.start,
          children: <Widget>[
            Text('$_elapsedLabel${ctrl.viewOnlyMode ? ' · 纯观看' : ''}'),
            Text(metrics.linkBadge.label),
            Text('${metrics.fps.toStringAsFixed(0)} fps'),
            Text('$bitrateMbps Mbps'),
            Text('${metrics.rttMs.toStringAsFixed(1)} ms'),
            Text('${resH}P$engine'),
          ],
        ),
      ),
    );
  }

  Widget _buildUuControlCenterPopover() {
    final ctrl = widget.controller;
    final cfg = ctrl.streamConfig;
    return Row(
      mainAxisSize: MainAxisSize.min,
      crossAxisAlignment: CrossAxisAlignment.start,
      children: <Widget>[
        if (_activeControlSubmenu != null) ...<Widget>[
          _buildUuSubmenuCard(_activeControlSubmenu!, cfg),
          const SizedBox(width: 6),
        ],
        Container(
          width: 210,
          padding: const EdgeInsets.symmetric(vertical: 6, horizontal: 6),
          decoration: BoxDecoration(
            color: const Color(0xF5EBF3FE),
            borderRadius: BorderRadius.circular(12),
            border: Border.all(color: const Color(0xFFBBD6FA)),
            boxShadow: const <BoxShadow>[
              BoxShadow(
                color: Color(0x28000000),
                blurRadius: 18,
                offset: Offset(0, 6),
              ),
            ],
          ),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: <Widget>[
              _buildUuMenuRow(
                icon: Icons.auto_awesome_mosaic_outlined,
                label: ctrl.superScreenEnabled ? '超级屏 (已开启)' : '超级屏 (虚拟屏)',
                hasArrow: true,
                active: _activeControlSubmenu == 'super',
                onTap: () => _setControlCenterState(expanded: true, submenu: 'super'),
              ),
              _buildUuMenuRow(
                icon: Icons.monitor_outlined,
                label: '分辨率 (${cfg.width}×${cfg.height})',
                hasArrow: true,
                active: _activeControlSubmenu == 'display',
                onTap: () => _setControlCenterState(expanded: true, submenu: 'display'),
              ),
              _buildUuMenuRow(
                icon: Icons.photo_size_select_actual_outlined,
                label: '画质与帧率',
                hasArrow: true,
                active: _activeControlSubmenu == 'quality',
                onTap: () => _setControlCenterState(expanded: true, submenu: 'quality'),
              ),
              _buildUuMenuRow(
                icon: Icons.aspect_ratio_rounded,
                label: '窗口与画面',
                hasArrow: true,
                active: _activeControlSubmenu == 'scale',
                onTap: () => _setControlCenterState(expanded: true, submenu: 'scale'),
              ),
              _buildUuMenuRow(
                icon: ctrl.hostPrivacyMode.isActive
                    ? Icons.visibility_off_rounded
                    : Icons.privacy_tip_outlined,
                label: switch (ctrl.hostPrivacyMode) {
                  HostPrivacyMode.disabled => '被控端防窥模式',
                  HostPrivacyMode.blankDisplay => '被控端防窥模式 (已熄屏)',
                  HostPrivacyMode.screensaver => '被控端防窥模式 (屏保中)',
                },
                hasArrow: true,
                active: _activeControlSubmenu == 'privacy',
                onTap: () => _setControlCenterState(expanded: true, submenu: 'privacy'),
              ),
              _buildUuMenuRow(
                icon: ctrl.remoteAudioEnabled
                    ? Icons.volume_up_outlined
                    : Icons.volume_off_outlined,
                label: ctrl.micEnabled ? '声音与麦克风 (麦开)' : '声音与麦克风',
                hasArrow: true,
                active: _activeControlSubmenu == 'audio',
                onTap: () => _setControlCenterState(expanded: true, submenu: 'audio'),
              ),
              _buildUuMenuRow(
                icon: Icons.keyboard_command_key_rounded,
                label: '快捷操作',
                hasArrow: true,
                active: _activeControlSubmenu == 'safety',
                onTap: () => _setControlCenterState(expanded: true, submenu: 'safety'),
              ),
              const Divider(height: 10, color: Color(0xFFC7DCFA)),
              _buildUuMenuRow(
                icon: ctrl.viewOnlyMode
                    ? Icons.visibility_rounded
                    : Icons.visibility_outlined,
                label: ctrl.viewOnlyMode ? '纯观看模式 (已开启)' : '纯观看模式',
                active: ctrl.viewOnlyMode,
                onTap: () {
                  ctrl.setViewOnlyMode(!ctrl.viewOnlyMode);
                  _setControlCenterState(expanded: false, submenu: null);
                },
              ),
              _buildUuMenuRow(
                icon: ctrl.isFullscreen
                    ? Icons.fullscreen_exit_rounded
                    : Icons.fullscreen_rounded,
                label: ctrl.isFullscreen ? '退出全屏' : '进入全屏',
                onTap: () {
                  _setControlCenterState(expanded: false, submenu: null);
                  unawaited(ctrl.toggleFullscreen());
                },
              ),
              _buildUuMenuRow(
                icon: Icons.logout_rounded,
                label: '退出远控',
                isDestructive: true,
                onTap: () async {
                  await ctrl.disconnect();
                  widget.onDisconnected();
                },
              ),
            ],
          ),
        ),
      ],
    );
  }

  Widget _buildUuSubmenuCard(String submenu, ZbStreamConfig cfg) {
    final ctrl = widget.controller;
    return Container(
      width: 245,
      padding: const EdgeInsets.symmetric(vertical: 6, horizontal: 6),
      decoration: BoxDecoration(
        color: const Color(0xF5EBF3FE),
        borderRadius: BorderRadius.circular(12),
        border: Border.all(color: const Color(0xFFBBD6FA)),
        boxShadow: const <BoxShadow>[
          BoxShadow(
            color: Color(0x28000000),
            blurRadius: 18,
            offset: Offset(0, 6),
          ),
        ],
      ),
      child: Column(
        mainAxisSize: MainAxisSize.min,
        children: <Widget>[
          if (submenu == 'super') ...<Widget>[
            _buildUuCheckRow(
              label: '2K 超级屏 (2560 × 1440)',
              checked: ctrl.superScreenEnabled && cfg.width == 2560 && cfg.height == 1440,
              onTap: () => ctrl.setSuperScreen(enabled: true, width: 2560, height: 1440, fps: cfg.fps),
            ),
            _buildUuCheckRow(
              label: '4K 超级屏 (3840 × 2160)',
              checked: ctrl.superScreenEnabled && cfg.width == 3840 && cfg.height == 2160,
              onTap: () => ctrl.setSuperScreen(enabled: true, width: 3840, height: 2160, fps: cfg.fps),
            ),
            _buildUuCheckRow(
              label: '2K 带鱼超级屏 (3440 × 1440)',
              checked: ctrl.superScreenEnabled && cfg.width == 3440 && cfg.height == 1440,
              onTap: () => ctrl.setSuperScreen(enabled: true, width: 3440, height: 1440, fps: cfg.fps),
            ),
            const Divider(height: 10, color: Color(0xFFC7DCFA)),
            _buildUuCheckRow(
              label: '关闭超级屏（恢复物理显示器）',
              checked: !ctrl.superScreenEnabled,
              onTap: () => ctrl.setSuperScreen(enabled: false, fps: cfg.fps, followHostResolution: true),
            ),
          ] else if (submenu == 'display') ...<Widget>[
            _buildUuCheckRow(
              label: '跟随被控端 (${ctrl.remoteScreenWidth} × ${ctrl.remoteScreenHeight})',
              checked: !ctrl.superScreenEnabled && ctrl.followHostResolution,
              onTap: () => ctrl.setFollowHostResolution(true),
            ),
            const Divider(height: 10, color: Color(0xFFC7DCFA)),
            _buildUuCheckRow(
              label: '极速高帧 (1280 × 720)',
              checked: !ctrl.superScreenEnabled && !ctrl.followHostResolution && cfg.width == 1280,
              onTap: () => ctrl.updateStreamConfig(cfg.copyWith(width: 1280, height: 720), followHost: false),
            ),
            _buildUuCheckRow(
              label: '流畅均衡 (1600 × 900)',
              checked: !ctrl.superScreenEnabled && !ctrl.followHostResolution && cfg.width == 1600,
              onTap: () => ctrl.updateStreamConfig(cfg.copyWith(width: 1600, height: 900), followHost: false),
            ),
            _buildUuCheckRow(
              label: '1080p 清晰 (1920 × 1080)',
              checked: !ctrl.superScreenEnabled && !ctrl.followHostResolution && cfg.width == 1920,
              onTap: () => ctrl.updateStreamConfig(cfg.copyWith(width: 1920, height: 1080), followHost: false),
            ),
            _buildUuCheckRow(
              label: '2K 清晰 (2560 × 1440)',
              checked: !ctrl.superScreenEnabled && !ctrl.followHostResolution && cfg.width == 2560,
              onTap: () => ctrl.updateStreamConfig(cfg.copyWith(width: 2560, height: 1440), followHost: false),
            ),
            _buildUuCheckRow(
              label: '4K 原生 (3840 × 2160)',
              checked: !ctrl.superScreenEnabled && !ctrl.followHostResolution && cfg.width == 3840,
              onTap: () => ctrl.updateStreamConfig(cfg.copyWith(width: 3840, height: 2160), followHost: false),
            ),
          ] else if (submenu == 'quality') ...<Widget>[
            _buildUuCheckRow(
              label:
                  '原画清晰 (${estimateQualityBitrateMbps(quality: 95, width: ctrl.followHostResolution ? ctrl.remoteScreenWidth : cfg.width, height: ctrl.followHostResolution ? ctrl.remoteScreenHeight : cfg.height, fps: cfg.fps)} Mbps)',
              checked: ctrl.jpegQuality >= 90,
              onTap: () => ctrl.setJpegQuality(95),
            ),
            _buildUuCheckRow(
              label:
                  '超清清晰 (${estimateQualityBitrateMbps(quality: 85, width: ctrl.followHostResolution ? ctrl.remoteScreenWidth : cfg.width, height: ctrl.followHostResolution ? ctrl.remoteScreenHeight : cfg.height, fps: cfg.fps)} Mbps)',
              checked: ctrl.jpegQuality >= 80 && ctrl.jpegQuality < 90,
              onTap: () => ctrl.setJpegQuality(85),
            ),
            _buildUuCheckRow(
              label:
                  '高清均衡 (${estimateQualityBitrateMbps(quality: 72, width: ctrl.followHostResolution ? ctrl.remoteScreenWidth : cfg.width, height: ctrl.followHostResolution ? ctrl.remoteScreenHeight : cfg.height, fps: cfg.fps)} Mbps)',
              checked: ctrl.jpegQuality >= 65 && ctrl.jpegQuality < 80,
              onTap: () => ctrl.setJpegQuality(72),
            ),
            _buildUuCheckRow(
              label:
                  '流畅省流 (${estimateQualityBitrateMbps(quality: 55, width: ctrl.followHostResolution ? ctrl.remoteScreenWidth : cfg.width, height: ctrl.followHostResolution ? ctrl.remoteScreenHeight : cfg.height, fps: cfg.fps)} Mbps)',
              checked: ctrl.jpegQuality < 65,
              onTap: () => ctrl.setJpegQuality(55),
            ),
            const Divider(height: 10, color: Color(0xFFC7DCFA)),
            for (final fps in const <int>[240, 144, 120, 90, 60, 30])
              _buildUuCheckRow(
                label: fps == 240
                    ? '240 帧（极限高刷 · 1080p）'
                    : (fps == 144 ? '144 帧（电竞高刷 · 支持 4K）' : '$fps 帧'),
                checked: cfg.fps == fps,
                onTap: () => ctrl.updateStreamConfig(cfg.copyWith(fps: fps)),
              ),
            const Divider(height: 10, color: Color(0xFFC7DCFA)),
            _buildUuCheckRow(
              label: '极限预设：1080p @ 240Hz',
              checked: !ctrl.followHostResolution && cfg.width == 1920 && cfg.fps == 240,
              onTap: () => ctrl.updateStreamConfig(
                cfg.copyWith(width: 1920, height: 1080, fps: 240, useVirtualMonitor: false),
                followHost: false,
              ),
            ),
            _buildUuCheckRow(
              label: '极限预设：4K @ 144Hz',
              checked: !ctrl.followHostResolution && cfg.width == 3840 && cfg.fps == 144,
              onTap: () => ctrl.updateStreamConfig(
                cfg.copyWith(width: 3840, height: 2160, fps: 144, useVirtualMonitor: false),
                followHost: false,
              ),
            ),
          ] else if (submenu == 'scale') ...<Widget>[
            _buildUuCheckRow(
              label: '适应窗口（保持比例，无裁剪）',
              checked: !ctrl.fillViewport,
              onTap: () => ctrl.setFillViewport(false),
            ),
            _buildUuCheckRow(
              label: '铺满窗口（消除黑边）',
              checked: ctrl.fillViewport,
              onTap: () => ctrl.setFillViewport(true),
            ),
            const Divider(height: 10, color: Color(0xFFC7DCFA)),
            _buildUuCheckRow(
              label: 'VRR / 低延迟直出 (ProMotion / Tearing)',
              checked: ctrl.vrrLowLatencyEnabled,
              onTap: () => ctrl.setVrrLowLatencyEnabled(!ctrl.vrrLowLatencyEnabled),
            ),
            _buildUuCheckRow(
              label: '自动上移隐藏顶部栏',
              checked: ctrl.autoHideTopBar,
              onTap: () => ctrl.setAutoHideTopBar(!ctrl.autoHideTopBar),
            ),
            _buildUuCheckRow(
              label: '显示右下角性能浮窗',
              checked: ctrl.showStatsHud,
              onTap: () => ctrl.setShowStatsHud(!ctrl.showStatsHud),
            ),
          ] else if (submenu == 'privacy') ...<Widget>[
            _buildUuCheckRow(
              label: '不启用',
              checked: ctrl.hostPrivacyMode == HostPrivacyMode.disabled,
              onTap: () {
                ctrl.setHostPrivacyMode(HostPrivacyMode.disabled);
                _setControlCenterState(expanded: false, submenu: null);
              },
            ),
            _buildUuCheckRow(
              label: '关闭显示屏（熄灭被控端物理屏）',
              checked: ctrl.hostPrivacyMode == HostPrivacyMode.blankDisplay,
              onTap: () {
                ctrl.setHostPrivacyMode(HostPrivacyMode.blankDisplay);
                _setControlCenterState(expanded: false, submenu: null);
              },
            ),
            _buildUuCheckRow(
              label: '隐私屏保（被控端全屏防窥遮罩）',
              checked: ctrl.hostPrivacyMode == HostPrivacyMode.screensaver,
              onTap: () {
                ctrl.setHostPrivacyMode(HostPrivacyMode.screensaver);
                _setControlCenterState(expanded: false, submenu: null);
              },
            ),
            const Divider(height: 10, color: Color(0xFFC7DCFA)),
            _buildUuMenuRow(
              icon: Icons.wallpaper_outlined,
              label: '设置隐私屏保...',
              onTap: () {
                _setControlCenterState(expanded: false, submenu: null);
                unawaited(showPrivacyScreensaverSettingsDialog(context, ctrl));
              },
            ),
            const Divider(height: 10, color: Color(0xFFC7DCFA)),
            Padding(
              padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 4),
              child: Text(
                '当前样式：${ctrl.privacyScreensaverConfig.preset.label} · 5s 心跳超时与 Ctrl+Alt+Del / Ctrl+Alt+P 看门狗实时保护',
                style: const TextStyle(
                  fontSize: 11,
                  height: 1.35,
                  color: Color(0xFF475569),
                ),
              ),
            ),
          ] else if (submenu == 'audio') ...<Widget>[
            _buildUuCheckRow(
              label: '接收被控端声音',
              checked: ctrl.remoteAudioEnabled,
              onTap: () => ctrl.setRemoteAudioEnabled(!ctrl.remoteAudioEnabled),
            ),
            _buildUuCheckRow(
              label: ctrl.viewOnlyMode
                  ? '开启本机麦克风（纯观看已禁用）'
                  : '开启本机麦克风传音',
              checked: ctrl.micEnabled,
              onTap: () => ctrl.setMicEnabled(!ctrl.micEnabled),
            ),
            const Divider(height: 10, color: Color(0xFFC7DCFA)),
            Padding(
              padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 5),
              child: Text(
                ctrl.micRouteKind == 'virtual' && ctrl.micDeviceName.isNotEmpty
                    ? '远端虚拟麦克风已就绪：${ctrl.micDeviceName}（可在远端微信/游戏声音输入中选择）'
                    : '未检测到远端虚拟麦克风（已禁止扬声器外放）。请在被控端安装免费 VB-Cable（Win）或 BlackHole 2ch（Mac），安装后自动接入',
                style: const TextStyle(
                  fontSize: 11,
                  height: 1.35,
                  color: Color(0xFF475569),
                ),
              ),
            ),
          ] else if (submenu == 'safety') ...<Widget>[
            _buildUuMenuRow(
              icon: Icons.file_download_outlined,
              label: '拉取远端选中文件到本机',
              onTap: () {
                _setControlCenterState(expanded: false, submenu: null);
                ctrl.pullRemoteSelectedFiles();
              },
            ),
            const Divider(height: 10, color: Color(0xFFC7DCFA)),
            _buildUuMenuRow(
              icon: Icons.admin_panel_settings_outlined,
              label: '发送 Ctrl+Alt+Del (UAC)',
              onTap: _triggerUacSasPenetration,
            ),
            _buildUuMenuRow(
              icon: Icons.keyboard_hide_outlined,
              label: '一键释放卡键',
              onTap: ctrl.releaseAllKeys,
            ),
          ],
        ],
      ),
    );
  }

  Widget _buildUuMenuRow({
    required IconData icon,
    required String label,
    bool hasArrow = false,
    bool active = false,
    bool isDestructive = false,
    required VoidCallback onTap,
  }) {
    final fg = active
        ? Colors.white
        : (isDestructive ? const Color(0xFFDC2626) : const Color(0xFF1F2937));
    return Material(
      color: active ? const Color(0xFF1677FF) : Colors.transparent,
      borderRadius: BorderRadius.circular(7),
      child: InkWell(
        borderRadius: BorderRadius.circular(7),
        onTap: onTap,
        child: Padding(
          padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 7),
          child: Row(
            children: <Widget>[
              Icon(icon, size: 15, color: fg),
              const SizedBox(width: 8),
              Expanded(
                child: Text(
                  label,
                  style: TextStyle(fontSize: 12.5, color: fg, fontWeight: FontWeight.w500),
                ),
              ),
              if (hasArrow) Icon(Icons.chevron_right_rounded, size: 16, color: fg),
            ],
          ),
        ),
      ),
    );
  }

  Widget _buildUuCheckRow({
    required String label,
    required bool checked,
    required VoidCallback onTap,
  }) {
    return Material(
      color: Colors.transparent,
      borderRadius: BorderRadius.circular(7),
      child: InkWell(
        borderRadius: BorderRadius.circular(7),
        onTap: onTap,
        child: Padding(
          padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 7),
          child: Row(
            children: <Widget>[
              SizedBox(
                width: 18,
                child: checked
                    ? const Icon(Icons.check_rounded, size: 15, color: Color(0xFF1677FF))
                    : null,
              ),
              const SizedBox(width: 4),
              Expanded(
                child: Text(
                  label,
                  style: TextStyle(
                    fontSize: 12.5,
                    color: const Color(0xFF1F2937),
                    fontWeight: checked ? FontWeight.w600 : FontWeight.w400,
                  ),
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }

  Widget _buildTopLinkBadgeCapsule(ZbSessionMetrics metrics, bool isMigrating) {
    final badgeColor = _badgeColor(metrics.linkBadge);
    final bitrateMbps = (metrics.bitrateKbps / 1000.0).toStringAsFixed(1);
    final cfg = widget.controller.streamConfig;

    return Align(
      alignment: Alignment.topCenter,
      child: Material(
        color: const Color(0xB80F172A),
        shape: const StadiumBorder(
          side: BorderSide(color: Color(0x44FFFFFF)),
        ),
        child: InkWell(
          customBorder: const StadiumBorder(),
          onTap: () => setState(() {
            _toolbarExpanded = !_toolbarExpanded;
            if (!_toolbarExpanded) {
              _displayMenuExpanded = false;
            }
          }),
          child: Padding(
            padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 7),
            child: Wrap(
              spacing: 12,
              crossAxisAlignment: WrapCrossAlignment.center,
              children: <Widget>[
                Row(
                  mainAxisSize: MainAxisSize.min,
                  children: <Widget>[
                    Container(
                      width: 9,
                      height: 9,
                      decoration: BoxDecoration(
                        color: isMigrating ? Colors.amberAccent : badgeColor,
                        shape: BoxShape.circle,
                        boxShadow: <BoxShadow>[
                          BoxShadow(
                            color: (isMigrating ? Colors.amberAccent : badgeColor).withAlpha(160),
                            blurRadius: 6,
                          ),
                        ],
                      ),
                    ),
                    const SizedBox(width: 6),
                    Text(
                      isMigrating ? '0-RTT 迁移保护 (600ms)' : metrics.linkBadge.label,
                      style: TextStyle(
                        color: isMigrating ? Colors.amberAccent : badgeColor,
                        fontWeight: FontWeight.w700,
                        fontSize: 12,
                      ),
                    ),
                  ],
                ),
                Text(
                  'RTT ${metrics.rttMs.toStringAsFixed(1)}ms',
                  style: const TextStyle(color: Colors.white, fontSize: 12),
                ),
                Text(
                  '管线 ${metrics.pipelineLatencyMs.toStringAsFixed(1)}ms',
                  style: const TextStyle(color: Colors.white70, fontSize: 12),
                ),
                Text(
                  '${metrics.fps.toStringAsFixed(0)} FPS',
                  style: const TextStyle(color: Colors.lightGreenAccent, fontSize: 12),
                ),
                Text(
                  '$bitrateMbps Mbps',
                  style: const TextStyle(color: Colors.white70, fontSize: 12),
                ),
                Text(
                  '丢包 ${metrics.packetLossPct.toStringAsFixed(2)}%',
                  style: TextStyle(
                    color: metrics.packetLossPct > 1.0 ? Colors.amberAccent : Colors.white70,
                    fontSize: 12,
                  ),
                ),
                if (cfg.useVirtualMonitor)
                  Text(
                    'IDD ${cfg.width}×${cfg.height}',
                    style: const TextStyle(color: Colors.cyanAccent, fontSize: 11),
                  ),
                Icon(
                  _toolbarExpanded ? Icons.expand_less : Icons.expand_more,
                  size: 16,
                  color: Colors.white70,
                ),
              ],
            ),
          ),
        ),
      ),
    );
  }

  Widget _buildMigrationProtectionBanner() {
    return Align(
      alignment: Alignment.topCenter,
      child: Material(
        color: const Color(0xD978350F),
        borderRadius: BorderRadius.circular(10),
        child: const Padding(
          padding: EdgeInsets.symmetric(horizontal: 12, vertical: 6),
          child: Row(
            mainAxisSize: MainAxisSize.min,
            children: <Widget>[
              Icon(Icons.sync_lock, size: 15, color: Colors.amberAccent),
              SizedBox(width: 6),
              Flexible(
                child: Text(
                  '0-RTT 网络迁移中 · 600ms 输入冻结保护已激活（按键防丢 / 相对鼠标合并 / 超时自动释放防卡键）',
                  style: TextStyle(color: Colors.white, fontSize: 12, fontWeight: FontWeight.w500),
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }

  Widget _buildPrivacyWatchdogBadge() {
    return Align(
      alignment: Alignment.topCenter,
      child: Material(
        color: const Color(0xD93B0764),
        shape: RoundedRectangleBorder(
          borderRadius: BorderRadius.circular(10),
          side: const BorderSide(color: Color(0x88E879F9)),
        ),
        child: Padding(
          padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 6),
          child: Wrap(
            spacing: 10,
            runSpacing: 4,
            crossAxisAlignment: WrapCrossAlignment.center,
            children: <Widget>[
              const Icon(Icons.visibility_off, size: 15, color: Colors.amberAccent),
              Text(
                widget.controller.hostPrivacyMode == HostPrivacyMode.screensaver
                    ? '被控端隐私屏保已开启 · 5s 心跳看门狗武装中 · Ctrl+Alt+P / Ctrl+Alt+Del 或断连 <= 0.5s 恢复'
                    : '被控端已关闭物理显示屏 · 5s 心跳看门狗武装中 · Ctrl+Alt+P / Ctrl+Alt+Del 或断连 <= 0.5s 恢复',
                style: const TextStyle(color: Colors.white, fontSize: 11.5),
              ),
              InkWell(
                onTap: () => widget.controller.setHostPrivacyMode(HostPrivacyMode.disabled),
                child: const Text(
                  '立即关闭',
                  style: TextStyle(
                    color: Colors.amberAccent,
                    fontSize: 11.5,
                    fontWeight: FontWeight.w700,
                    decoration: TextDecoration.underline,
                  ),
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }

  Widget _buildUacStatusNoticeBanner(String notice) {
    return Align(
      alignment: Alignment.topCenter,
      child: Material(
        color: const Color(0xDD0F172A),
        shape: RoundedRectangleBorder(
          borderRadius: BorderRadius.circular(10),
          side: const BorderSide(color: Color(0x8838BDF8)),
        ),
        child: Padding(
          padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 6),
          child: Row(
            mainAxisSize: MainAxisSize.min,
            children: <Widget>[
              const Icon(Icons.admin_panel_settings, size: 15, color: Colors.cyanAccent),
              const SizedBox(width: 6),
              Flexible(
                child: Text(
                  notice,
                  style: const TextStyle(color: Colors.white, fontSize: 11.5),
                ),
              ),
              const SizedBox(width: 8),
              InkWell(
                onTap: () => setState(() => _uacStatusNotice = null),
                child: const Icon(Icons.close, size: 14, color: Colors.white70),
              ),
            ],
          ),
        ),
      ),
    );
  }

  Widget _buildQuickControlToolbar() {
    final ctrl = widget.controller;
    final cfg = ctrl.streamConfig;
    return Material(
      color: const Color(0xD60B1120),
      borderRadius: BorderRadius.circular(14),
      child: Padding(
        padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 8),
        child: Wrap(
          spacing: 8,
          runSpacing: 8,
          alignment: WrapAlignment.center,
          children: <Widget>[
            ActionChip(
              avatar: Icon(
                cfg.useVirtualMonitor ? Icons.monitor : Icons.desktop_windows,
                size: 16,
                color: _displayMenuExpanded || cfg.useVirtualMonitor ? Colors.cyanAccent : null,
              ),
              label: Text(
                cfg.useVirtualMonitor
                    ? '多屏 / IDD 虚拟屏 (${cfg.width}×${cfg.height})'
                    : '多屏 / IDD 切换',
              ),
              onPressed: () => setState(() => _displayMenuExpanded = !_displayMenuExpanded),
            ),
            ActionChip(
              avatar: Icon(
                ctrl.relativePointerLocked ? Icons.gps_fixed : Icons.mouse,
                size: 16,
              ),
              label: Text(ctrl.relativePointerLocked ? 'FPS 锁定中 (Ctrl+Alt+Shift 释放)' : 'FPS 鼠标锁'),
              onPressed: () => ctrl.setRelativePointerLock(!ctrl.relativePointerLocked),
            ),
            ActionChip(
              avatar: Icon(
                ctrl.privacyScreenEnabled ? Icons.visibility_off : Icons.visibility,
                size: 16,
                color: ctrl.privacyScreenEnabled ? Colors.amberAccent : null,
              ),
              label: Text(ctrl.privacyScreenEnabled ? '隐私屏 (5s 看门狗)' : '隐私屏'),
              onPressed: ctrl.togglePrivacyScreen,
            ),
            ActionChip(
              avatar: const Icon(Icons.admin_panel_settings, size: 16, color: Colors.lightBlueAccent),
              label: const Text('UAC / Ctrl+Alt+Del 穿透'),
              onPressed: _triggerUacSasPenetration,
            ),
            ActionChip(
              avatar: const Icon(Icons.keyboard_hide, size: 16),
              label: const Text('释放卡键'),
              onPressed: ctrl.releaseAllKeys,
            ),
            const Chip(
              avatar: Icon(Icons.shield_moon, size: 15, color: Colors.greenAccent),
              label: Text('0-RTT 600ms 输入保护'),
            ),
            ActionChip(
              avatar: const Icon(Icons.sports_esports, size: 16),
              label: Text(ctrl.hudVisible ? '隐藏 HUD' : '显示 HUD'),
              onPressed: () => ctrl.setHudVisible(!ctrl.hudVisible),
            ),
            ActionChip(
              avatar: const Icon(Icons.edit, size: 16),
              label: const Text('HUD 编辑器'),
              onPressed: widget.onOpenHudEditor,
            ),
            if (Platform.isAndroid)
              ActionChip(
                avatar: const Icon(Icons.touch_app, size: 16),
                label: Text(ctrl.touchMode.label),
                onPressed: () => ctrl.setTouchMode(
                  ctrl.touchMode == TouchInteractionMode.directTouch
                      ? TouchInteractionMode.trackpadPointer
                      : TouchInteractionMode.directTouch,
                ),
              ),
            ActionChip(
              avatar: const Icon(Icons.swap_horiz, size: 16),
              label: const Text('文件/剪贴板'),
              onPressed: widget.onOpenTransferPanel,
            ),
            ActionChip(
              avatar: const Icon(Icons.settings, size: 16),
              label: const Text('画质/映射'),
              onPressed: widget.onOpenSettings,
            ),
            ActionChip(
              backgroundColor: Colors.red.shade900,
              avatar: const Icon(Icons.call_end, size: 16, color: Colors.white),
              label: const Text('断开连接', style: TextStyle(color: Colors.white)),
              onPressed: () async {
                await ctrl.disconnect();
                widget.onDisconnected();
              },
            ),
          ],
        ),
      ),
    );
  }

  Widget _buildMultiMonitorIddMenu() {
    final cfg = widget.controller.streamConfig;
    return ConstrainedBox(
      constraints: const BoxConstraints(maxWidth: 720),
      child: Material(
        color: const Color(0xE80F172A),
        shape: RoundedRectangleBorder(
          borderRadius: BorderRadius.circular(14),
          side: const BorderSide(color: Color(0x5538BDF8)),
        ),
        child: Padding(
          padding: const EdgeInsets.all(14),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            mainAxisSize: MainAxisSize.min,
            children: <Widget>[
              Row(
                children: <Widget>[
                  const Icon(Icons.monitor, size: 18, color: Colors.cyanAccent),
                  const SizedBox(width: 8),
                  const Text(
                    '多屏与 IDD 虚拟显示器快速切换',
                    style: TextStyle(color: Colors.white, fontWeight: FontWeight.w700, fontSize: 13.5),
                  ),
                  const Spacer(),
                  const Text('IDD 虚拟屏开关', style: TextStyle(color: Colors.white70, fontSize: 12)),
                  const SizedBox(width: 6),
                  Switch(
                    value: cfg.useVirtualMonitor,
                    onChanged: (bool enabled) {
                      setState(() => _selectedDisplayIndex = enabled ? 3 : 0);
                      widget.controller.updateStreamConfig(
                        cfg.copyWith(useVirtualMonitor: enabled),
                      );
                    },
                  ),
                ],
              ),
              const SizedBox(height: 8),
              Wrap(
                spacing: 8,
                runSpacing: 8,
                children: _displayTargets.map((_DisplayTargetOption opt) {
                  final selected = _selectedDisplayIndex == opt.index;
                  return ChoiceChip(
                    selected: selected,
                    label: Text(opt.label),
                    tooltip: opt.subtitle,
                    onSelected: (_) => _selectDisplayTarget(opt),
                  );
                }).toList(),
              ),
              const SizedBox(height: 10),
              const Text(
                'IDD 虚拟屏比例与高刷档位 (16:9 / 21:9 / 20:9 / 4K@144)',
                style: TextStyle(color: Colors.white70, fontSize: 12),
              ),
              const SizedBox(height: 6),
              Wrap(
                spacing: 8,
                runSpacing: 8,
                children: _displayPresets.map((_IddMonitorPreset preset) {
                  final active = cfg.useVirtualMonitor &&
                      cfg.width == preset.width &&
                      cfg.height == preset.height &&
                      cfg.fps == preset.fps;
                  return ChoiceChip(
                    selected: active,
                    label: Text(preset.label),
                    onSelected: (_) => _applyDisplayPreset(preset),
                  );
                }).toList(),
              ),
            ],
          ),
        ),
      ),
    );
  }

  Widget _buildLiveHudControl(HudControl ctrl, Size viewport, double globalOpacity) {
    final minDim = math.min(viewport.width, viewport.height);
    switch (ctrl.kind) {
      case LookPadControl(:final regionNorm, :final sensitivityX, :final sensitivityY, :final invertY):
        final left = regionNorm[0] * viewport.width;
        final top = regionNorm[1] * viewport.height;
        final width = (regionNorm[2] - regionNorm[0]) * viewport.width;
        final height = (regionNorm[3] - regionNorm[1]) * viewport.height;
        return Positioned(
          left: left,
          top: top,
          width: width,
          height: height,
          child: Listener(
            behavior: HitTestBehavior.translucent,
            onPointerDown: (PointerDownEvent e) => _lookPadLastPos[ctrl.id] = e.localPosition,
            onPointerMove: (PointerMoveEvent e) {
              final prev = _lookPadLastPos[ctrl.id];
              if (prev != null) {
                final dx = ((e.localPosition.dx - prev.dx) * sensitivityX).round();
                final rawDy = (e.localPosition.dy - prev.dy) * sensitivityY;
                final dy = (invertY ? -rawDy : rawDy).round();
                if (dx != 0 || dy != 0) {
                  widget.controller.sendMouseRel(dx, dy);
                }
              }
              _lookPadLastPos[ctrl.id] = e.localPosition;
            },
            onPointerUp: (_) => _lookPadLastPos.remove(ctrl.id),
            onPointerCancel: (_) => _lookPadLastPos.remove(ctrl.id),
            child: const SizedBox.expand(),
          ),
        );

      case VirtualStickControl(:final centerNorm, :final radiusNorm, :final deadzone, :final outputMode):
        final radiusPx = radiusNorm * minDim;
        final cx = centerNorm[0] * viewport.width;
        final cy = centerNorm[1] * viewport.height;
        final knobOffset = _stickOffsets[ctrl.id] ?? Offset.zero;
        void releaseStick() {
          setState(() => _stickOffsets[ctrl.id] = Offset.zero);
          if (outputMode case Wasd8WayStickMode(
            :final upHid,
            :final downHid,
            :final leftHid,
            :final rightHid,
            :final sprintHid,
          )) {
            widget.controller.sendKey(upHid, false);
            widget.controller.sendKey(downHid, false);
            widget.controller.sendKey(leftHid, false);
            widget.controller.sendKey(rightHid, false);
            if (sprintHid != null) {
              widget.controller.sendKey(sprintHid, false);
            }
          } else if (outputMode case AnalogGamepadStickMode(:final slotIndex)) {
            widget.controller.sendGamepad(
              slotIndex: slotIndex,
              buttons: 0,
              lt: 0,
              rt: 0,
              lx: 0,
              ly: 0,
              rx: 0,
              ry: 0,
            );
          }
        }
        return Positioned(
          left: cx - radiusPx,
          top: cy - radiusPx,
          width: radiusPx * 2,
          height: radiusPx * 2,
          child: Opacity(
            opacity: globalOpacity,
            child: Listener(
              onPointerMove: (PointerMoveEvent e) {
                final raw = e.localPosition - Offset(radiusPx, radiusPx);
                final dist = raw.distance;
                final clamped = dist > radiusPx ? raw * (radiusPx / dist) : raw;
                setState(() => _stickOffsets[ctrl.id] = clamped);

                final double nx = (clamped.dx / radiusPx).clamp(-1.0, 1.0).toDouble();
                final double ny = (clamped.dy / radiusPx).clamp(-1.0, 1.0).toDouble();
                final mag = math.sqrt(nx * nx + ny * ny);
                switch (outputMode) {
                  case Wasd8WayStickMode(
                      :final upHid,
                      :final downHid,
                      :final leftHid,
                      :final rightHid,
                      :final sprintOuterThreshold,
                      :final sprintHid,
                    ):
                    widget.controller.sendKey(upHid, mag > deadzone && ny < -0.35);
                    widget.controller.sendKey(downHid, mag > deadzone && ny > 0.35);
                    widget.controller.sendKey(leftHid, mag > deadzone && nx < -0.35);
                    widget.controller.sendKey(rightHid, mag > deadzone && nx > 0.35);
                    if (sprintOuterThreshold != null && sprintHid != null) {
                      widget.controller.sendKey(sprintHid, mag >= sprintOuterThreshold);
                    }
                  case AnalogGamepadStickMode(:final slotIndex, :final isRightStick):
                    final sx = mag > deadzone ? (nx * 32767).round() : 0;
                    final sy = mag > deadzone ? (-ny * 32767).round() : 0;
                    widget.controller.sendGamepad(
                      slotIndex: slotIndex,
                      buttons: 0,
                      lt: 0,
                      rt: 0,
                      lx: isRightStick ? 0 : sx,
                      ly: isRightStick ? 0 : sy,
                      rx: isRightStick ? sx : 0,
                      ry: isRightStick ? sy : 0,
                    );
                }
              },
              onPointerUp: (_) => releaseStick(),
              onPointerCancel: (_) => releaseStick(),
              child: Container(
                decoration: BoxDecoration(
                  shape: BoxShape.circle,
                  color: Colors.white.withAlpha(24),
                  border: Border.all(color: Colors.cyanAccent.withAlpha(180), width: 2),
                ),
                child: Center(
                  child: Transform.translate(
                    offset: knobOffset,
                    child: Container(
                      width: radiusPx * 0.72,
                      height: radiusPx * 0.72,
                      decoration: BoxDecoration(
                        shape: BoxShape.circle,
                        color: Colors.cyanAccent.withAlpha(110),
                        border: Border.all(color: Colors.white, width: 1.5),
                      ),
                    ),
                  ),
                ),
              ),
            ),
          ),
        );

      case ActionButtonControl(
          :final centerNorm,
          :final radiusNorm,
          :final label,
          :final trigger,
          :final behavior,
          :final enablesGyroAim,
        ):
        final radiusPx = radiusNorm * minDim;
        final cx = centerNorm[0] * viewport.width;
        final cy = centerNorm[1] * viewport.height;
        final active =
            _pressedControlIds.contains(ctrl.id) || _toggledControlIds.contains(ctrl.id);
        void releaseButton() {
          _buttonDragPrev.remove(ctrl.id);
          if (behavior is ToggleBehavior) return;
          setState(() => _pressedControlIds.remove(ctrl.id));
          if (behavior case MacroChordBehavior(:final keys)) {
            for (final k in keys.reversed) {
              widget.controller.sendKey(k, false);
            }
          } else {
            _dispatchTrigger(trigger, false);
          }
          if (enablesGyroAim) widget.controller.setGyroAimActive(false);
        }
        return Positioned(
          left: cx - radiusPx,
          top: cy - radiusPx,
          width: radiusPx * 2,
          height: radiusPx * 2,
          child: Opacity(
            opacity: globalOpacity,
            child: Listener(
              onPointerDown: (PointerDownEvent e) {
                _buttonDragPrev[ctrl.id] = e.localPosition;
                if (behavior is ToggleBehavior) {
                  final nextOn = !_toggledControlIds.contains(ctrl.id);
                  setState(() {
                    if (nextOn) {
                      _toggledControlIds.add(ctrl.id);
                    } else {
                      _toggledControlIds.remove(ctrl.id);
                    }
                  });
                  _dispatchTrigger(trigger, nextOn);
                  if (enablesGyroAim) widget.controller.setGyroAimActive(nextOn);
                } else {
                  setState(() => _pressedControlIds.add(ctrl.id));
                  if (behavior case MacroChordBehavior(:final keys)) {
                    for (final k in keys) {
                      widget.controller.sendKey(k, true);
                    }
                  } else {
                    _dispatchTrigger(trigger, true);
                  }
                  if (enablesGyroAim) widget.controller.setGyroAimActive(true);
                }
              },
              onPointerMove: (PointerMoveEvent e) {
                if (behavior case HoldBehavior(
                  :final allowDragLook,
                  :final dragSensitivityX,
                  :final dragSensitivityY,
                )) {
                  final prev = _buttonDragPrev[ctrl.id];
                  if (allowDragLook && prev != null) {
                    final dx = ((e.localPosition.dx - prev.dx) * dragSensitivityX).round();
                    final dy = ((e.localPosition.dy - prev.dy) * dragSensitivityY).round();
                    if (dx != 0 || dy != 0) {
                      widget.controller.sendMouseRel(dx, dy);
                    }
                  }
                  _buttonDragPrev[ctrl.id] = e.localPosition;
                }
              },
              onPointerUp: (_) => releaseButton(),
              onPointerCancel: (_) => releaseButton(),
              child: Container(
                decoration: BoxDecoration(
                  shape: BoxShape.circle,
                  color: active ? Colors.cyanAccent.withAlpha(150) : Colors.black.withAlpha(120),
                  border: Border.all(
                    color: active ? Colors.white : Colors.white70,
                    width: 2,
                  ),
                ),
                alignment: Alignment.center,
                child: Text(
                  label,
                  style: const TextStyle(
                    color: Colors.white,
                    fontWeight: FontWeight.w700,
                    fontSize: 12,
                  ),
                ),
              ),
            ),
          ),
        );

      case SkillWheelControl(
          :final centerNorm,
          :final radiusNorm,
          :final cancelRadiusNorm,
          :final label,
          :final skillHid,
          :final confirmMouseButton,
          :final cancelMouseButton,
        ):
        final radiusPx = radiusNorm * minDim;
        final cancelPx = cancelRadiusNorm * minDim;
        final cx = centerNorm[0] * viewport.width;
        final cy = centerNorm[1] * viewport.height;
        void finishSkillWheel({required bool forceCancel}) {
          final isCancelled = forceCancel || (_skillCancelled[ctrl.id] ?? false);
          _skillCancelled.remove(ctrl.id);
          setState(() => _pressedControlIds.remove(ctrl.id));
          widget.controller.sendKey(skillHid, false);
          final btn = isCancelled ? cancelMouseButton : confirmMouseButton;
          if (btn != null) {
            widget.controller.sendMouseButton(btn, true);
            widget.controller.sendMouseButton(btn, false);
          }
        }
        return Positioned(
          left: cx - radiusPx,
          top: cy - radiusPx,
          width: radiusPx * 2,
          height: radiusPx * 2,
          child: Opacity(
            opacity: globalOpacity,
            child: Listener(
              onPointerDown: (_) {
                _skillCancelled[ctrl.id] = false;
                setState(() => _pressedControlIds.add(ctrl.id));
                widget.controller.sendKey(skillHid, true);
              },
              onPointerMove: (PointerMoveEvent e) {
                final delta = e.localPosition - Offset(radiusPx, radiusPx);
                _skillCancelled[ctrl.id] = delta.distance > cancelPx;
              },
              onPointerUp: (_) => finishSkillWheel(forceCancel: false),
              onPointerCancel: (_) => finishSkillWheel(forceCancel: true),
              child: Container(
                decoration: BoxDecoration(
                  shape: BoxShape.circle,
                  color: _pressedControlIds.contains(ctrl.id)
                      ? Colors.purpleAccent.withAlpha(160)
                      : Colors.deepPurple.withAlpha(120),
                  border: Border.all(color: Colors.purpleAccent, width: 2),
                ),
                alignment: Alignment.center,
                child: Text(
                  label,
                  style: const TextStyle(
                    color: Colors.white,
                    fontWeight: FontWeight.bold,
                  ),
                ),
              ),
            ),
          ),
        );
    }
  }
}
