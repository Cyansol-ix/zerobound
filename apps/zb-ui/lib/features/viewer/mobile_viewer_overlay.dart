import 'dart:async';
import 'dart:io' show Platform;
import 'dart:math' as math;
import 'dart:ui' show FontFeature;

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../../core/ffi_bridge.dart';
import '../../core/hud_models.dart';
import '../../core/privacy_mode_prefs.dart';
import '../../core/session_controller.dart';
import '../../core/viewer_prefs.dart';
import '../hud_editor/hud_editor_page.dart';
import 'privacy_screensaver_dialog.dart';

enum _AndroidDrawerPage { main, display, security, peripherals }

/// Dedicated mobile/landscape remote control overlay for Android (`alpha = 0` over the
/// zero-copy `SurfaceView` / `AMediaCodec` video plane).
///
/// Visual layout:
/// - Left edge: crisp translucent monospace telemetry HUD (elapsed time, link type, FPS,
///   bitrate, RTT, frame latency, loss, resolution).
/// - Right edge (landscape) / bottom edge (portrait): dark control dock with 4 actions
///   (`操作`, `键盘`, `显示桌面`, `展示所有窗口`).
/// - Floating virtual mouse controls (draggable split LMB/RMB circle + right-edge scroll pill)
///   when `显示鼠标按键` is enabled.
/// - Right slide-out translucent dark drawer (`操作`) with quick tiles (`退出远控`, `旋转屏幕`,
///   `声音`, `麦克风`, `仅观看`), `启用按键映射`, `屏幕触控 / 鼠标指针` switcher,
///   `显示鼠标按键`, and `显示 / 安全 / 外设` sub-panels.
class MobileViewerOverlay extends StatefulWidget {
  const MobileViewerOverlay({
    super.key,
    required this.controller,
    required this.onDisconnected,
    this.remoteHostName,
  });

  final SessionController controller;
  final VoidCallback onDisconnected;
  final String? remoteHostName;

  @override
  State<MobileViewerOverlay> createState() => _MobileViewerOverlayState();
}

class _MobileViewerOverlayState extends State<MobileViewerOverlay>
    with WidgetsBindingObserver {
  static const double _landscapeDockWidth = 68.0;
  static const double _portraitDockHeight = 62.0;

  bool _drawerOpen = false;
  _AndroidDrawerPage _drawerPage = _AndroidDrawerPage.main;
  bool _keyboardBarVisible = false;
  bool _showVirtualMouse = true;
  bool _portraitOrientation = false;
  bool _lmbDragLocked = false;
  double _trackpadSensitivity = 1.45;

  // Sticky modifier latches for mobile shortcut keyboard bar
  final Set<int> _latchedModifiers = <int>{};
  final TextEditingController _imeTextCtrl = TextEditingController();
  final FocusNode _imeFocusNode = FocusNode();
  String _lastImeText = '';
  String _lastCommittedSnippet = '';

  // Session telemetry clock & transient toast
  final DateTime _sessionStartedAt = DateTime.now();
  Timer? _elapsedTimer;
  String _elapsedLabel = '00:00:00';
  String? _noticeText;
  Timer? _noticeTimer;

  // Video inset sync (keeps native SurfaceView 1:1 aligned with Flutter touch canvas)
  double _appliedRightInset = -1.0;
  double _appliedBottomInset = -1.0;

  // Floating virtual mouse & vertical scroll pill geometry
  Offset? _mouseBtnPos;
  double _scrollThumbOffsetY = 0.0;
  double _scrollAccumPx = 0.0;

  // Multi-touch gesture tracking & 120Hz visible virtual cursor state
  final Map<int, Offset> _activePointers = <int, Offset>{};
  final Map<int, Offset> _pointerDownPos = <int, Offset>{};
  final Map<int, int> _pointerDownMs = <int, int>{};
  int _maxPointersInGesture = 0;
  double _cursorNormX = 0.5;
  double _cursorNormY = 0.5;
  bool _cursorPressPulse = false;
  Timer? _cursorPulseTimer;
  double _twoFingerScrollAccum = 0.0;
  bool _directDragStarted = false;
  bool _directLongPressFired = false;
  Timer? _directLongPressTimer;
  int _lastTrackpadTapUpMs = 0;
  Offset _lastTrackpadTapUpPos = Offset.zero;
  bool _trackpadDoubleTapDragging = false;

  // Optional Game HUD control trackers
  final Map<String, Offset> _stickOffsets = <String, Offset>{};
  final Set<String> _pressedHudIds = <String>{};
  final Set<String> _toggledHudIds = <String>{};
  final Map<String, Timer> _turboTimers = <String, Timer>{};
  final Map<String, Offset> _holdDragLastPos = <String, Offset>{};
  final Map<String, Offset> _lookPadLastPos = <String, Offset>{};
  final Map<String, Offset> _skillWheelOffsets = <String, Offset>{};
  int _macroRunGeneration = 0;

  @override
  void initState() {
    super.initState();
    WidgetsBinding.instance.addObserver(this);
    widget.controller.onAudioNotice = (String msg) {
      if (mounted) _showNotice(msg);
    };
    widget.controller.onPrivacyNotice = (String msg) {
      if (mounted) _showNotice(msg);
    };
    if (Platform.isAndroid) {
      widget.controller.setAndroidImeCallback(
        onCommitText: _onNativeImeCommitText,
        onSpecialKey: _onNativeImeSpecialKey,
      );
    }
    _elapsedTimer = Timer.periodic(const Duration(seconds: 1), (_) {
      if (!mounted) return;
      final d = DateTime.now().difference(_sessionStartedAt);
      final hh = (d.inHours % 100).toString().padLeft(2, '0');
      final mm = (d.inMinutes % 60).toString().padLeft(2, '0');
      final ss = (d.inSeconds % 60).toString().padLeft(2, '0');
      setState(() => _elapsedLabel = '$hh:$mm:$ss');
    });
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (!mounted) return;
      if (widget.controller.touchMode == TouchInteractionMode.trackpadPointer &&
          !widget.controller.viewOnlyMode) {
        _syncVirtualCursorToRemote(immediate: true);
      }
      if (Platform.isAndroid && widget.controller.isStreaming) {
        widget.controller.requestKeyframe();
      }
    });
  }

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    if (!mounted) return;
    if (state == AppLifecycleState.inactive || state == AppLifecycleState.paused) {
      _cancelAllHudTimers();
      widget.controller.releaseAllKeys();
    } else if (state == AppLifecycleState.resumed) {
      if (widget.controller.isStreaming) {
        widget.controller.requestKeyframe();
      }
    }
  }

  void _cancelAllHudTimers() {
    _macroRunGeneration++;
    for (final timer in _turboTimers.values) {
      timer.cancel();
    }
    _turboTimers.clear();
    _pressedHudIds.clear();
    _toggledHudIds.clear();
    _holdDragLastPos.clear();
    _lookPadLastPos.clear();
    _skillWheelOffsets.clear();
    widget.controller.setGyroAimActive(false);
  }

  @override
  void didUpdateWidget(covariant MobileViewerOverlay oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (oldWidget.controller != widget.controller) {
      oldWidget.controller.onAudioNotice = null;
      oldWidget.controller.onPrivacyNotice = null;
      widget.controller.onAudioNotice = (String msg) {
        if (mounted) _showNotice(msg);
      };
      widget.controller.onPrivacyNotice = (String msg) {
        if (mounted) _showNotice(msg);
      };
    }
  }

  @override
  void dispose() {
    WidgetsBinding.instance.removeObserver(this);
    widget.controller.onAudioNotice = null;
    widget.controller.onPrivacyNotice = null;
    if (Platform.isAndroid) {
      widget.controller.setAndroidImeCallback();
      unawaited(widget.controller.hideAndroidNativeIme());
    }
    _cancelAllHudTimers();
    _releaseLatchedModifiers();
    if (_lmbDragLocked) {
      widget.controller.sendMouseButton(HudMouseButton.left, false);
      _lmbDragLocked = false;
    }
    _directLongPressTimer?.cancel();
    _cursorPulseTimer?.cancel();
    _elapsedTimer?.cancel();
    _noticeTimer?.cancel();
    _imeTextCtrl.dispose();
    _imeFocusNode.dispose();
    unawaited(widget.controller.setAndroidVideoInsets(rightDp: 0.0, bottomDp: 0.0));
    super.dispose();
  }

  void _showNotice(String msg) {
    _noticeTimer?.cancel();
    setState(() => _noticeText = msg);
    _noticeTimer = Timer(const Duration(seconds: 3), () {
      if (mounted) setState(() => _noticeText = null);
    });
  }

  void _syncInsetsIfNeeded(double rightDp, double bottomDp) {
    if ((rightDp - _appliedRightInset).abs() < 0.5 &&
        (bottomDp - _appliedBottomInset).abs() < 0.5) {
      return;
    }
    _appliedRightInset = rightDp;
    _appliedBottomInset = bottomDp;
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (!mounted) return;
      unawaited(
        widget.controller.setAndroidVideoInsets(
          rightDp: rightDp,
          bottomDp: bottomDp,
        ),
      );
    });
  }

  Rect _videoContentRect(Size viewport) {
    final vw = math.max(1.0, viewport.width);
    final vh = math.max(1.0, viewport.height);
    if (widget.controller.fillViewport) {
      return Rect.fromLTWH(0.0, 0.0, vw, vh);
    }
    final srcW = math.max(1.0, widget.controller.remoteScreenWidth.toDouble());
    final srcH = math.max(1.0, widget.controller.remoteScreenHeight.toDouble());
    final fitted = applyBoxFit(BoxFit.contain, Size(srcW, srcH), Size(vw, vh));
    final dstW = math.max(1.0, fitted.destination.width);
    final dstH = math.max(1.0, fitted.destination.height);
    return Rect.fromLTWH((vw - dstW) / 2.0, (vh - dstH) / 2.0, dstW, dstH);
  }

  (int, int) _toNormCoords(Offset pos, Size viewport) {
    final rect = _videoContentRect(viewport);
    final nxFrac = ((pos.dx - rect.left) / rect.width).clamp(0.0, 1.0);
    final nyFrac = ((pos.dy - rect.top) / rect.height).clamp(0.0, 1.0);
    return ((nxFrac * 1000000.0).round(), (nyFrac * 1000000.0).round());
  }

  Offset _normToScreenPos(double nx, double ny, Size viewport) {
    final rect = _videoContentRect(viewport);
    return Offset(
      rect.left + nx.clamp(0.0, 1.0) * rect.width,
      rect.top + ny.clamp(0.0, 1.0) * rect.height,
    );
  }

  void _syncVirtualCursorToRemote({bool immediate = false}) {
    final nx = (_cursorNormX.clamp(0.0, 1.0) * 1000000.0).round();
    final ny = (_cursorNormY.clamp(0.0, 1.0) * 1000000.0).round();
    widget.controller.sendMouseAbs(nx, ny, immediate: immediate);
  }

  void _pulseCursor() {
    _cursorPulseTimer?.cancel();
    if (!_cursorPressPulse) {
      setState(() => _cursorPressPulse = true);
    }
    _cursorPulseTimer = Timer(const Duration(milliseconds: 160), () {
      if (mounted) setState(() => _cursorPressPulse = false);
    });
  }

  // --- Touch Canvas Gesture Engine (Trackpad Pointer + Direct Touch) ---

  void _onCanvasPointerDown(PointerDownEvent ev, Size viewport) {
    if (_drawerOpen) {
      setState(() => _drawerOpen = false);
      return;
    }
    if (widget.controller.viewOnlyMode) return;

    final nowMs = DateTime.now().millisecondsSinceEpoch;
    _activePointers[ev.pointer] = ev.localPosition;
    _pointerDownPos[ev.pointer] = ev.localPosition;
    _pointerDownMs[ev.pointer] = nowMs;
    _maxPointersInGesture = math.max(_maxPointersInGesture, _activePointers.length);

    if (_activePointers.length >= 2) {
      // Multi-finger gesture takes precedence: cancel any pending single-finger long-press.
      _directLongPressTimer?.cancel();
      _directLongPressTimer = null;
      _twoFingerScrollAccum = 0.0;
      if (_directDragStarted) {
        _directDragStarted = false;
        widget.controller.sendMouseButton(HudMouseButton.left, false);
      }
      if (_trackpadDoubleTapDragging) {
        setState(() => _trackpadDoubleTapDragging = false);
        widget.controller.sendMouseButton(HudMouseButton.left, false);
      }
      return;
    }

    // Single-finger down
    if (widget.controller.touchMode == TouchInteractionMode.directTouch) {
      _directDragStarted = false;
      _directLongPressFired = false;
      final (nx, ny) = _toNormCoords(ev.localPosition, viewport);
      _cursorNormX = (nx / 1000000.0).clamp(0.0, 1.0);
      _cursorNormY = (ny / 1000000.0).clamp(0.0, 1.0);
      widget.controller.sendMouseAbs(nx, ny, immediate: true);
      _directLongPressTimer?.cancel();
      _directLongPressTimer = Timer(const Duration(milliseconds: 460), () {
        if (!mounted ||
            _activePointers.length != 1 ||
            _directDragStarted ||
            widget.controller.viewOnlyMode) {
          return;
        }
        _directLongPressFired = true;
        unawaited(HapticFeedback.mediumImpact());
        widget.controller.sendMouseButton(HudMouseButton.right, true);
        widget.controller.sendMouseButton(HudMouseButton.right, false);
      });
    } else {
      // Trackpad pointer mode: detect double-tap-and-hold drag gesture
      if (!_lmbDragLocked &&
          (nowMs - _lastTrackpadTapUpMs) <= 280 &&
          (ev.localPosition - _lastTrackpadTapUpPos).distance <= 36.0) {
        setState(() => _trackpadDoubleTapDragging = true);
        _syncVirtualCursorToRemote(immediate: true);
        widget.controller.sendMouseButton(HudMouseButton.left, true);
      }
    }
  }

  void _onCanvasPointerMove(PointerMoveEvent ev, Size viewport) {
    if (widget.controller.viewOnlyMode) return;
    final prev = _activePointers[ev.pointer];
    if (prev == null) return;
    _activePointers[ev.pointer] = ev.localPosition;

    // Two-finger vertical scroll works in BOTH modes!
    if (_activePointers.length >= 2) {
      final dy = ev.localPosition.dy - prev.dy;
      _twoFingerScrollAccum += dy;
      const double pxPerStep = 22.0;
      if (_twoFingerScrollAccum.abs() >= pxPerStep) {
        final steps = (_twoFingerScrollAccum / pxPerStep).truncate();
        _twoFingerScrollAccum -= steps * pxPerStep;
        if (steps != 0) {
          widget.controller.sendMouseWheel(0, steps);
        }
      }
      return;
    }

    if (_maxPointersInGesture >= 2) return;

    if (widget.controller.touchMode == TouchInteractionMode.directTouch) {
      if (_directLongPressFired) return;
      final downPos = _pointerDownPos[ev.pointer] ?? ev.localPosition;
      if (!_directDragStarted && (ev.localPosition - downPos).distance >= 8.0) {
        _directLongPressTimer?.cancel();
        _directLongPressTimer = null;
        _directDragStarted = true;
        final (dnx, dny) = _toNormCoords(downPos, viewport);
        _cursorNormX = (dnx / 1000000.0).clamp(0.0, 1.0);
        _cursorNormY = (dny / 1000000.0).clamp(0.0, 1.0);
        widget.controller.sendMouseAbs(dnx, dny, immediate: true);
        widget.controller.sendMouseButton(HudMouseButton.left, true);
      }
      if (_directDragStarted) {
        final (nx, ny) = _toNormCoords(ev.localPosition, viewport);
        _cursorNormX = (nx / 1000000.0).clamp(0.0, 1.0);
        _cursorNormY = (ny / 1000000.0).clamp(0.0, 1.0);
        widget.controller.sendMouseAbs(nx, ny);
      }
    } else {
      // Smooth 120Hz virtual cursor tracking locked 1:1 to exact normalized remote coordinates!
      final rect = _videoContentRect(viewport);
      final dx = (ev.localPosition.dx - prev.dx) * _trackpadSensitivity;
      final dy = (ev.localPosition.dy - prev.dy) * _trackpadSensitivity;
      final nextX = (_cursorNormX + dx / rect.width).clamp(0.0, 1.0);
      final nextY = (_cursorNormY + dy / rect.height).clamp(0.0, 1.0);
      if ((nextX - _cursorNormX).abs() > 1e-6 || (nextY - _cursorNormY).abs() > 1e-6) {
        setState(() {
          _cursorNormX = nextX;
          _cursorNormY = nextY;
        });
        _syncVirtualCursorToRemote();
      }
    }
  }

  void _onCanvasPointerUp(PointerUpEvent ev, Size viewport) {
    final downPos = _pointerDownPos.remove(ev.pointer);
    final downMs = _pointerDownMs.remove(ev.pointer) ?? 0;
    _activePointers.remove(ev.pointer);
    _directLongPressTimer?.cancel();
    _directLongPressTimer = null;

    if (widget.controller.viewOnlyMode) {
      if (_activePointers.isEmpty) _maxPointersInGesture = 0;
      return;
    }

    final nowMs = DateTime.now().millisecondsSinceEpoch;
    final elapsed = nowMs - downMs;
    final travel = downPos != null ? (ev.localPosition - downPos).distance : 999.0;

    if (_maxPointersInGesture >= 2) {
      // Two-finger quick tap -> Right click at exact visible cursor tip
      if (_activePointers.isEmpty && elapsed <= 260 && travel <= 18.0) {
        unawaited(HapticFeedback.lightImpact());
        if (widget.controller.touchMode == TouchInteractionMode.trackpadPointer) {
          _syncVirtualCursorToRemote(immediate: true);
          _pulseCursor();
        }
        widget.controller.sendMouseButton(HudMouseButton.right, true);
        widget.controller.sendMouseButton(HudMouseButton.right, false);
      }
      if (_activePointers.isEmpty) {
        _maxPointersInGesture = 0;
        _twoFingerScrollAccum = 0.0;
      }
      return;
    }

    if (widget.controller.touchMode == TouchInteractionMode.directTouch) {
      if (_directDragStarted) {
        final (nx, ny) = _toNormCoords(ev.localPosition, viewport);
        _cursorNormX = (nx / 1000000.0).clamp(0.0, 1.0);
        _cursorNormY = (ny / 1000000.0).clamp(0.0, 1.0);
        widget.controller.sendMouseAbs(nx, ny, immediate: true);
        widget.controller.sendMouseButton(HudMouseButton.left, false);
        _directDragStarted = false;
      } else if (!_directLongPressFired) {
        final (nx, ny) = _toNormCoords(ev.localPosition, viewport);
        _cursorNormX = (nx / 1000000.0).clamp(0.0, 1.0);
        _cursorNormY = (ny / 1000000.0).clamp(0.0, 1.0);
        widget.controller.sendMouseAbs(nx, ny, immediate: true);
        widget.controller.sendMouseButton(HudMouseButton.left, true);
        widget.controller.sendMouseButton(HudMouseButton.left, false);
      }
      _directLongPressFired = false;
    } else {
      if (_trackpadDoubleTapDragging) {
        setState(() => _trackpadDoubleTapDragging = false);
        _syncVirtualCursorToRemote(immediate: true);
        widget.controller.sendMouseButton(HudMouseButton.left, false);
      } else if (elapsed <= 240 && travel <= 12.0) {
        _syncVirtualCursorToRemote(immediate: true);
        _pulseCursor();
        if (_lmbDragLocked) {
          _setLmbDragLocked(false);
        } else {
          widget.controller.sendMouseButton(HudMouseButton.left, true);
          widget.controller.sendMouseButton(HudMouseButton.left, false);
          _lastTrackpadTapUpMs = nowMs;
          _lastTrackpadTapUpPos = ev.localPosition;
        }
      }
    }

    if (_activePointers.isEmpty) {
      _maxPointersInGesture = 0;
    }
  }

  void _onCanvasPointerCancel(PointerCancelEvent ev) {
    _activePointers.remove(ev.pointer);
    _pointerDownPos.remove(ev.pointer);
    _pointerDownMs.remove(ev.pointer);
    _directLongPressTimer?.cancel();
    _directLongPressTimer = null;
    if (_directDragStarted) {
      _directDragStarted = false;
      widget.controller.sendMouseButton(HudMouseButton.left, false);
    }
    if (_trackpadDoubleTapDragging) {
      setState(() => _trackpadDoubleTapDragging = false);
      widget.controller.sendMouseButton(HudMouseButton.left, false);
    }
    if (_activePointers.isEmpty) {
      _maxPointersInGesture = 0;
    }
  }

  void _setLmbDragLocked(bool locked) {
    if (_lmbDragLocked == locked) return;
    setState(() => _lmbDragLocked = locked);
    if (widget.controller.touchMode == TouchInteractionMode.trackpadPointer) {
      _syncVirtualCursorToRemote(immediate: true);
    }
    widget.controller.sendMouseButton(HudMouseButton.left, locked);
    unawaited(HapticFeedback.mediumImpact());
  }

  // --- Mobile Keyboard & PC Shortcuts ---

  void _toggleModifierLatch(int hid) {
    setState(() {
      if (_latchedModifiers.contains(hid)) {
        _latchedModifiers.remove(hid);
        widget.controller.sendKey(hid, false);
      } else {
        _latchedModifiers.add(hid);
        widget.controller.sendKey(hid, true);
      }
    });
  }

  void _releaseLatchedModifiers() {
    if (_latchedModifiers.isEmpty) return;
    final mods = List<int>.from(_latchedModifiers);
    _latchedModifiers.clear();
    for (final m in mods) {
      widget.controller.sendKey(m, false);
    }
  }

  void _tapHidKey(int hid, {bool autoReleaseModifiers = true}) {
    widget.controller.sendKey(hid, true);
    widget.controller.sendKey(hid, false);
    if (autoReleaseModifiers && _latchedModifiers.isNotEmpty) {
      setState(_releaseLatchedModifiers);
    }
  }

  static (int, bool)? _asciiToHid(int unit) {
    if (unit >= 0x61 && unit <= 0x7A) return (0x04 + (unit - 0x61), false); // a-z
    if (unit >= 0x41 && unit <= 0x5A) return (0x04 + (unit - 0x41), true); // A-Z
    if (unit >= 0x31 && unit <= 0x39) return (0x1E + (unit - 0x31), false); // 1-9
    switch (unit) {
      case 0x30:
        return (0x27, false); // 0
      case 0x20:
        return (0x2C, false); // space
      case 0x0A:
        return (0x28, false); // enter
      case 0x2D:
        return (0x2D, false); // -
      case 0x5F:
        return (0x2D, true); // _
      case 0x3D:
        return (0x2E, false); // =
      case 0x2B:
        return (0x2E, true); // +
      case 0x5B:
        return (0x2F, false); // [
      case 0x7B:
        return (0x2F, true); // {
      case 0x5D:
        return (0x30, false); // ]
      case 0x7D:
        return (0x30, true); // }
      case 0x5C:
        return (0x31, false); // \
      case 0x7C:
        return (0x31, true); // |
      case 0x3B:
        return (0x33, false); // ;
      case 0x3A:
        return (0x33, true); // :
      case 0x27:
        return (0x34, false); // '
      case 0x22:
        return (0x34, true); // "
      case 0x60:
        return (0x35, false); // `
      case 0x7E:
        return (0x35, true); // ~
      case 0x2C:
        return (0x36, false); // ,
      case 0x3C:
        return (0x36, true); // <
      case 0x2E:
        return (0x37, false); // .
      case 0x3E:
        return (0x37, true); // >
      case 0x2F:
        return (0x38, false); // /
      case 0x3F:
        return (0x38, true); // ?
      case 0x21:
        return (0x1E, true); // !
      case 0x40:
        return (0x1F, true); // @
      case 0x23:
        return (0x20, true); // #
      case 0x24:
        return (0x21, true); // $
      case 0x25:
        return (0x22, true); // %
      case 0x5E:
        return (0x23, true); // ^
      case 0x26:
        return (0x24, true); // &
      case 0x2A:
        return (0x25, true); // *
      case 0x28:
        return (0x26, true); // (
      case 0x29:
        return (0x27, true); // )
      default:
        return null;
    }
  }

  void _onNativeImeCommitText(String text, bool handledNatively) {
    if (!mounted || widget.controller.viewOnlyMode || text.isEmpty) return;
    final runes = text.runes.toList();
    if (_latchedModifiers.isNotEmpty && runes.length == 1 && runes.first < 0x80) {
      final mapped = _asciiToHid(runes.first);
      if (mapped != null) {
        final (hid, needShift) = mapped;
        if (needShift && !_latchedModifiers.contains(HidKey.leftShift)) {
          widget.controller.sendKey(HidKey.leftShift, true);
        }
        widget.controller.sendKey(hid, true);
        widget.controller.sendKey(hid, false);
        if (needShift && !_latchedModifiers.contains(HidKey.leftShift)) {
          widget.controller.sendKey(HidKey.leftShift, false);
        }
        setState(() {
          _releaseLatchedModifiers();
          _lastCommittedSnippet = text;
        });
        return;
      }
    }
    if (_latchedModifiers.isNotEmpty) {
      setState(_releaseLatchedModifiers);
    }
    if (!handledNatively) {
      widget.controller.sendUnicodeText(text);
    }
    final trimmed = text.replaceAll('\n', '↵').replaceAll('\r', '');
    if (trimmed.isNotEmpty) {
      setState(() {
        _lastCommittedSnippet =
            trimmed.length > 16 ? '${trimmed.substring(0, 16)}…' : trimmed;
      });
    }
  }

  void _onNativeImeSpecialKey(String key, int hidCode, int repeat, bool handledNatively) {
    if (!mounted || widget.controller.viewOnlyMode || handledNatively || hidCode <= 0) {
      return;
    }
    final count = repeat.clamp(1, 16);
    for (int i = 0; i < count; i++) {
      _tapHidKey(hidCode, autoReleaseModifiers: key != 'backspace');
    }
  }

  void _onImeChanged(String next) {
    // Wait until IME composition commits so Chinese/CJK pinyin is never split prematurely.
    if (!_imeTextCtrl.value.composing.isCollapsed) {
      return;
    }
    if (next.length < _lastImeText.length) {
      final delCount = _lastImeText.length - next.length;
      for (int i = 0; i < delCount; i++) {
        _tapHidKey(0x2A, autoReleaseModifiers: false); // Backspace
      }
    } else if (next.length > _lastImeText.length) {
      final added = next.substring(_lastImeText.length);
      final nonAscii = added.runes.any((int r) => r >= 0x80);
      if (nonAscii) {
        if (_latchedModifiers.isNotEmpty) {
          setState(_releaseLatchedModifiers);
        }
        widget.controller.sendUnicodeText(added);
      } else {
        for (final unit in added.codeUnits) {
          final mapped = _asciiToHid(unit);
          if (mapped == null) {
            widget.controller.sendUnicodeText(String.fromCharCode(unit));
            continue;
          }
          final (hid, needShift) = mapped;
          if (needShift && !_latchedModifiers.contains(HidKey.leftShift)) {
            widget.controller.sendKey(HidKey.leftShift, true);
          }
          widget.controller.sendKey(hid, true);
          widget.controller.sendKey(hid, false);
          if (needShift && !_latchedModifiers.contains(HidKey.leftShift)) {
            widget.controller.sendKey(HidKey.leftShift, false);
          }
        }
        if (_latchedModifiers.isNotEmpty) {
          setState(_releaseLatchedModifiers);
        }
      }
    }
    _lastImeText = next;
    // Keep the invisible sentinel buffer short so backspace always has characters to delete.
    if (_imeTextCtrl.text.length > 48) {
      const sentinel = '        ';
      _lastImeText = sentinel;
      _imeTextCtrl.value = const TextEditingValue(
        text: sentinel,
        selection: TextSelection.collapsed(offset: sentinel.length),
      );
    }
  }

  void _toggleKeyboardBar() {
    setState(() {
      _keyboardBarVisible = !_keyboardBarVisible;
      if (_keyboardBarVisible) {
        _drawerOpen = false;
        _lastCommittedSnippet = '';
        if (!Platform.isAndroid) {
          const sentinel = '        ';
          _lastImeText = sentinel;
          _imeTextCtrl.value = const TextEditingValue(
            text: sentinel,
            selection: TextSelection.collapsed(offset: sentinel.length),
          );
        }
      } else {
        _imeFocusNode.unfocus();
        _releaseLatchedModifiers();
      }
    });
    if (Platform.isAndroid) {
      if (_keyboardBarVisible) {
        unawaited(widget.controller.showAndroidNativeIme(directSend: false));
      } else {
        unawaited(widget.controller.hideAndroidNativeIme());
      }
      return;
    }
    if (_keyboardBarVisible) {
      WidgetsBinding.instance.addPostFrameCallback((_) {
        if (mounted && _keyboardBarVisible) {
          _imeFocusNode.requestFocus();
        }
      });
    }
  }

  Future<void> _openHudEditor() async {
    final ctrl = widget.controller;
    if (Platform.isAndroid) {
      unawaited(ctrl.hideAndroidNativeIme());
    }
    setState(() {
      _drawerOpen = false;
      _keyboardBarVisible = false;
    });
    await Navigator.of(context).push<void>(
      MaterialPageRoute<void>(
        builder: (BuildContext ctx) => HudEditorPage(
          controller: ctrl,
          initialProfiles: ctrl.hudProfiles,
          initialActiveProfileId: ctrl.activeHudProfileId,
          onApplyProfile: ctrl.setActiveHudProfile,
          onProfilesChanged: ctrl.saveHudProfiles,
          onClose: () => Navigator.of(ctx).pop(),
        ),
      ),
    );
    if (mounted && Platform.isAndroid && ctrl.isStreaming) {
      ctrl.requestKeyframe();
    }
  }

  void _toggleOrientation() {
    final nextPortrait = !_portraitOrientation;
    setState(() {
      _portraitOrientation = nextPortrait;
      _mouseBtnPos = null; // Re-anchor floating mouse cleanly for new aspect ratio
    });
    unawaited(
      widget.controller.setAndroidOrientation(nextPortrait ? 'portrait' : 'landscape'),
    );
  }

  void _dispatchHudTrigger(ButtonTrigger trigger, bool pressed) {
    switch (trigger) {
      case KeyButtonTrigger(:final hid):
        widget.controller.sendKey(hid, pressed);
      case MouseButtonTrigger(:final button):
        widget.controller.sendMouseButton(button, pressed);
      case GamepadButtonTrigger(:final slotIndex, :final buttonBit):
        final isLt = (buttonBit & GamepadButtonBits.leftTrigger) != 0;
        final isRt = (buttonBit & GamepadButtonBits.rightTrigger) != 0;
        final digitalButtons = buttonBit & 0xFFFF;
        widget.controller.sendGamepad(
          slotIndex: slotIndex,
          buttons: pressed ? digitalButtons : 0,
          lt: (pressed && isLt) ? 65535 : 0,
          rt: (pressed && isRt) ? 65535 : 0,
          lx: 0,
          ly: 0,
          rx: 0,
          ry: 0,
        );
    }
  }

  Future<void> _executeMacroSequence(List<MacroStep> steps) async {
    final gen = _macroRunGeneration;
    for (final step in steps) {
      if (!mounted || gen != _macroRunGeneration || !widget.controller.isStreaming) {
        return;
      }
      switch (step) {
        case MacroKeyDown(:final hid):
          widget.controller.sendKey(hid, true);
        case MacroKeyUp(:final hid):
          widget.controller.sendKey(hid, false);
        case MacroMouseDown(:final button):
          widget.controller.sendMouseButton(button, true);
        case MacroMouseUp(:final button):
          widget.controller.sendMouseButton(button, false);
        case MacroDelayMs(:final ms):
          await Future<void>.delayed(Duration(milliseconds: ms.clamp(1, 5000)));
      }
    }
  }

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: widget.controller,
      builder: (BuildContext context, _) {
        final ctrl = widget.controller;
        final metrics = ctrl.metrics;
        final media = MediaQuery.of(context);
        final screenSize = media.size;
        final isLandscape = screenSize.width >= screenSize.height;
        final double dockRight = isLandscape ? _landscapeDockWidth : 0.0;
        final double dockBottom = isLandscape ? 0.0 : _portraitDockHeight;

        _syncInsetsIfNeeded(dockRight, dockBottom);

        return Scaffold(
          backgroundColor: Colors.transparent,
          resizeToAvoidBottomInset: false,
          body: Stack(
            fit: StackFit.expand,
            children: <Widget>[
              // 1. Full-screen transparent video & touch canvas aligned 1:1 with native SurfaceView
              Positioned.fill(
                right: dockRight,
                bottom: dockBottom,
                child: LayoutBuilder(
                  builder: (BuildContext context, BoxConstraints box) {
                    final viewport = Size(box.maxWidth, box.maxHeight);
                    final defaultMousePos = Offset(
                      math.max(16.0, viewport.width - 118.0),
                      math.max(16.0, viewport.height * 0.50 - 29.0),
                    );
                    final mousePos = _clampOffset(
                      _mouseBtnPos ?? defaultMousePos,
                      viewport,
                      const Size(60, 60),
                    );
                    final cursorPos = _normToScreenPos(
                      _cursorNormX,
                      _cursorNormY,
                      viewport,
                    );

                    return Stack(
                      fit: StackFit.expand,
                      children: <Widget>[
                        Listener(
                          behavior: HitTestBehavior.opaque,
                          onPointerDown: (PointerDownEvent e) =>
                              _onCanvasPointerDown(e, viewport),
                          onPointerMove: (PointerMoveEvent e) =>
                              _onCanvasPointerMove(e, viewport),
                          onPointerUp: (PointerUpEvent e) =>
                              _onCanvasPointerUp(e, viewport),
                          onPointerCancel: _onCanvasPointerCancel,
                          child: const SizedBox.expand(),
                        ),

                        // Optional programmable Game HUD buttons (toggled via 「启用按键映射」)
                        if (ctrl.hudVisible && !ctrl.viewOnlyMode)
                          ...(List<HudControl>.of(ctrl.activeHudProfile.controls)
                                ..sort((HudControl a, HudControl b) =>
                                    a.priority.compareTo(b.priority)))
                              .map(
                            (HudControl hc) => _buildHudControl(
                              hc,
                              viewport,
                              ctrl.activeHudProfile.globalOpacity,
                            ),
                          ),

                        // Left-margin translucent monospace telemetry overlay (matches Reference Fig 1 & 2)
                        if (ctrl.showStatsHud)
                          Positioned(
                            left: math.max(10.0, media.padding.left + 6.0),
                            top: math.max(14.0, media.padding.top + 8.0),
                            child: IgnorePointer(
                              child: _buildLeftTelemetryHud(metrics),
                            ),
                          ),

                        // 120Hz visible virtual mouse pointer arrow in 「鼠标指针」 mode
                        if (ctrl.touchMode == TouchInteractionMode.trackpadPointer &&
                            !ctrl.viewOnlyMode)
                          Positioned(
                            left: cursorPos.dx - 10.0,
                            top: cursorPos.dy - 10.0,
                            child: IgnorePointer(
                              child: CustomPaint(
                                size: const Size(38, 42),
                                painter: _VirtualCursorArrowPainter(
                                  activePulse: _cursorPressPulse ||
                                      _lmbDragLocked ||
                                      _trackpadDoubleTapDragging,
                                  dragLocked: _lmbDragLocked || _trackpadDoubleTapDragging,
                                ),
                              ),
                            ),
                          ),

                        // Floating right-edge vertical scroll pill (matches Reference Fig 1)
                        if (_showVirtualMouse && !ctrl.viewOnlyMode)
                          Positioned(
                            right: 8.0,
                            top: math.max(18.0, (viewport.height - 148.0) * 0.5),
                            child: _buildVerticalScrollPill(),
                          ),

                        // Draggable floating split LMB/RMB mouse button (matches Reference Fig 1)
                        if (_showVirtualMouse && !ctrl.viewOnlyMode)
                          Positioned(
                            left: mousePos.dx,
                            top: mousePos.dy,
                            child: _buildFloatingMouseButton(viewport, mousePos),
                          ),

                        // LMB drag-lock active indicator pill
                        if (_lmbDragLocked && !ctrl.viewOnlyMode)
                          Positioned(
                            top: 12.0,
                            left: 0,
                            right: 0,
                            child: Center(
                              child: GestureDetector(
                                onTap: () => _setLmbDragLocked(false),
                                child: Container(
                                  padding: const EdgeInsets.symmetric(
                                    horizontal: 12,
                                    vertical: 5,
                                  ),
                                  decoration: BoxDecoration(
                                    color: const Color(0xDF1677FF),
                                    borderRadius: BorderRadius.circular(16),
                                  ),
                                  child: const Text(
                                    '左键拖拽锁定中 · 轻点屏幕或按钮松开',
                                    style: TextStyle(
                                      color: Colors.white,
                                      fontSize: 11.5,
                                      fontWeight: FontWeight.w600,
                                    ),
                                  ),
                                ),
                              ),
                            ),
                          ),

                        // Transient feedback toast
                        if (_noticeText != null)
                          Positioned(
                            top: _lmbDragLocked ? 46.0 : 12.0,
                            left: 16.0,
                            right: 16.0,
                            child: IgnorePointer(
                              child: Center(
                                child: Container(
                                  padding: const EdgeInsets.symmetric(
                                    horizontal: 14,
                                    vertical: 7,
                                  ),
                                  decoration: BoxDecoration(
                                    color: const Color(0xDD111827),
                                    borderRadius: BorderRadius.circular(18),
                                    border: Border.all(color: const Color(0x33FFFFFF)),
                                  ),
                                  child: Text(
                                    _noticeText!,
                                    textAlign: TextAlign.center,
                                    style: const TextStyle(
                                      color: Colors.white,
                                      fontSize: 12,
                                      fontWeight: FontWeight.w500,
                                    ),
                                  ),
                                ),
                              ),
                            ),
                          ),

                        // Floating mobile PC shortcut & IME bar (when 「键盘」 is active)
                        if (_keyboardBarVisible && !ctrl.viewOnlyMode)
                          Positioned(
                            left: 8.0,
                            right: 8.0,
                            bottom: math.max(8.0, media.viewInsets.bottom + 6.0),
                            child: _buildMobileKeyboardBar(),
                          ),
                      ],
                    );
                  },
                ),
              ),

              // 2. Slide-out dark translucent Control Drawer (matches Reference Fig 2)
              if (isLandscape)
                AnimatedPositioned(
                  duration: const Duration(milliseconds: 200),
                  curve: Curves.easeOutCubic,
                  top: 0,
                  bottom: 0,
                  right: _drawerOpen ? dockRight : -332.0,
                  width: math.min(316.0, screenSize.width * 0.44),
                  child: _buildControlDrawer(ctrl, metrics, isLandscape: true),
                )
              else
                AnimatedPositioned(
                  duration: const Duration(milliseconds: 200),
                  curve: Curves.easeOutCubic,
                  left: 0,
                  right: 0,
                  bottom: _drawerOpen ? dockBottom : -(screenSize.height * 0.68),
                  height: math.min(430.0, screenSize.height * 0.60),
                  child: _buildControlDrawer(ctrl, metrics, isLandscape: false),
                ),

              // 3. Always-accessible Pure-Black Control Dock (Right in landscape / Bottom in portrait)
              if (isLandscape)
                Positioned(
                  top: 0,
                  bottom: 0,
                  right: 0,
                  width: dockRight,
                  child: _buildLandscapeRightDock(ctrl),
                )
              else
                Positioned(
                  left: 0,
                  right: 0,
                  bottom: 0,
                  height: dockBottom,
                  child: _buildPortraitBottomDock(ctrl),
                ),
            ],
          ),
        );
      },
    );
  }

  Offset _clampOffset(Offset pos, Size viewport, Size childSize) {
    final maxX = math.max(0.0, viewport.width - childSize.width);
    final maxY = math.max(0.0, viewport.height - childSize.height);
    return Offset(pos.dx.clamp(0.0, maxX), pos.dy.clamp(0.0, maxY));
  }

  // --- Left Telemetry Overlay (Reference Fig 1 & 2) ---

  String _linkProtocolTag(ZbLinkBadge badge) {
    switch (badge) {
      case ZbLinkBadge.lanDirect:
        return 'UDP LAN';
      case ZbLinkBadge.ipv6P2p:
        return 'IPv6 P2P';
      case ZbLinkBadge.natPunchP2p:
        return 'UDP P2P';
      case ZbLinkBadge.relayFallback:
        return 'RELAY';
    }
  }

  String _formatBitrate(int kbps) {
    if (kbps >= 1000) {
      return '${(kbps / 1000.0).toStringAsFixed(1)} Mbps';
    }
    return '$kbps Kbps';
  }

  String _formatResolutionTag(int w, int h) {
    if (h >= 2100 || w >= 3800) return '4K';
    if (h >= 1400 || w >= 2500) return '2K';
    if (h >= 1000 || w >= 1900) return '1080P';
    if (h >= 700 || w >= 1200) return '720P';
    return '${w}x$h';
  }

  Widget _buildLeftTelemetryHud(ZbSessionMetrics metrics) {
    final ctrl = widget.controller;
    final lines = <String>[
      _elapsedLabel,
      _linkProtocolTag(metrics.linkBadge),
      '${metrics.fps.round()} fps',
      _formatBitrate(metrics.bitrateKbps),
      '${metrics.rttMs.round()} ms',
      '${metrics.pipelineLatencyMs.round()} ms frm.',
      '${metrics.packetLossPct.toStringAsFixed(1)}% loss',
      _formatResolutionTag(ctrl.remoteScreenWidth, ctrl.remoteScreenHeight),
      ctrl.viewOnlyMode ? '仅观看' : 'Wi-Fi',
    ];
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      mainAxisSize: MainAxisSize.min,
      children: lines
          .map(
            (String t) => Text(
              t,
              style: const TextStyle(
                color: Color(0xC8F1F5F9),
                fontSize: 10.5,
                height: 1.42,
                fontFamily: 'monospace',
                fontFeatures: <FontFeature>[FontFeature.tabularFigures()],
                shadows: <Shadow>[
                  Shadow(color: Color(0xDD000000), blurRadius: 3, offset: Offset(0, 1)),
                ],
              ),
            ),
          )
          .toList(growable: false),
    );
  }

  // --- Floating Split Virtual Mouse & Vertical Scroll Pill (Reference Fig 1) ---

  Widget _buildFloatingMouseButton(Size viewport, Offset currentPos) {
    return GestureDetector(
      onPanUpdate: (DragUpdateDetails d) {
        setState(() {
          final base = _mouseBtnPos ?? currentPos;
          _mouseBtnPos = _clampOffset(base + d.delta, viewport, const Size(60, 60));
        });
      },
      child: Container(
        width: 60,
        height: 60,
        decoration: BoxDecoration(
          shape: BoxShape.circle,
          color: _lmbDragLocked ? const Color(0x992577FF) : const Color(0x661E2430),
          border: Border.all(
            color: _lmbDragLocked ? const Color(0xFF60A5FA) : const Color(0x4DFFFFFF),
            width: 1.2,
          ),
        ),
        child: Stack(
          alignment: Alignment.center,
          children: <Widget>[
            IgnorePointer(
              child: CustomPaint(
                size: const Size(34, 42),
                painter: _VirtualMouseGlyphPainter(leftLocked: _lmbDragLocked),
              ),
            ),
            Row(
              children: <Widget>[
                Expanded(
                  child: GestureDetector(
                    behavior: HitTestBehavior.opaque,
                    onTap: () {
                      if (widget.controller.touchMode == TouchInteractionMode.trackpadPointer) {
                        _syncVirtualCursorToRemote(immediate: true);
                        _pulseCursor();
                      }
                      if (_lmbDragLocked) {
                        _setLmbDragLocked(false);
                      } else {
                        unawaited(HapticFeedback.selectionClick());
                        widget.controller.sendMouseButton(HudMouseButton.left, true);
                        widget.controller.sendMouseButton(HudMouseButton.left, false);
                      }
                    },
                    onLongPress: () => _setLmbDragLocked(!_lmbDragLocked),
                    child: const SizedBox.expand(),
                  ),
                ),
                Expanded(
                  child: GestureDetector(
                    behavior: HitTestBehavior.opaque,
                    onTap: () {
                      if (widget.controller.touchMode == TouchInteractionMode.trackpadPointer) {
                        _syncVirtualCursorToRemote(immediate: true);
                        _pulseCursor();
                      }
                      unawaited(HapticFeedback.lightImpact());
                      widget.controller.sendMouseButton(HudMouseButton.right, true);
                      widget.controller.sendMouseButton(HudMouseButton.right, false);
                    },
                    child: const SizedBox.expand(),
                  ),
                ),
              ],
            ),
          ],
        ),
      ),
    );
  }

  Widget _buildVerticalScrollPill() {
    return GestureDetector(
      onVerticalDragStart: (_) {
        _scrollAccumPx = 0.0;
      },
      onVerticalDragUpdate: (DragUpdateDetails d) {
        setState(() {
          _scrollThumbOffsetY = (_scrollThumbOffsetY + d.delta.dy).clamp(-42.0, 42.0);
        });
        _scrollAccumPx += d.delta.dy;
        const double stepPx = 14.0;
        if (_scrollAccumPx.abs() >= stepPx) {
          final steps = (_scrollAccumPx / stepPx).truncate();
          _scrollAccumPx -= steps * stepPx;
          if (steps != 0) {
            // Dragging down scrolls page down (negative wheel delta on Windows/macOS).
            widget.controller.sendMouseWheel(0, -steps);
          }
        }
      },
      onVerticalDragEnd: (_) {
        setState(() => _scrollThumbOffsetY = 0.0);
        _scrollAccumPx = 0.0;
      },
      onVerticalDragCancel: () {
        setState(() => _scrollThumbOffsetY = 0.0);
        _scrollAccumPx = 0.0;
      },
      child: Container(
        width: 34,
        height: 148,
        decoration: BoxDecoration(
          color: const Color(0x6694A3B8),
          borderRadius: BorderRadius.circular(17),
          border: Border.all(color: const Color(0x33FFFFFF)),
        ),
        child: Center(
          child: Transform.translate(
            offset: Offset(0, _scrollThumbOffsetY),
            child: Container(
              width: 26,
              height: 54,
              decoration: BoxDecoration(
                color: const Color(0xF2FFFFFF),
                borderRadius: BorderRadius.circular(13),
                boxShadow: const <BoxShadow>[
                  BoxShadow(color: Color(0x44000000), blurRadius: 4, offset: Offset(0, 2)),
                ],
              ),
              child: const Column(
                mainAxisAlignment: MainAxisAlignment.spaceEvenly,
                children: <Widget>[
                  Icon(Icons.arrow_drop_up_rounded, size: 18, color: Color(0xFF2577FF)),
                  Icon(Icons.circle, size: 6, color: Color(0xFF2577FF)),
                  Icon(Icons.arrow_drop_down_rounded, size: 18, color: Color(0xFF2577FF)),
                ],
              ),
            ),
          ),
        ),
      ),
    );
  }

  // --- Right Vertical Dock (Landscape) & Bottom Dock (Portrait) ---

  Widget _buildLandscapeRightDock(SessionController ctrl) {
    return Container(
      decoration: const BoxDecoration(
        color: Color(0xFF000000),
        border: Border(left: BorderSide(color: Color(0x1FFFFFFF))),
      ),
      child: SafeArea(
        left: false,
        top: false,
        bottom: false,
        child: Column(
          mainAxisAlignment: MainAxisAlignment.spaceEvenly,
          children: <Widget>[
            _DockActionButton(
              icon: Icons.tune_rounded,
              label: '操作',
              active: _drawerOpen,
              onTap: () => setState(() {
                _drawerOpen = !_drawerOpen;
                if (_drawerOpen) {
                  _drawerPage = _AndroidDrawerPage.main;
                  _keyboardBarVisible = false;
                  _imeFocusNode.unfocus();
                  if (Platform.isAndroid) {
                    unawaited(ctrl.hideAndroidNativeIme());
                  }
                }
              }),
            ),
            _DockActionButton(
              icon: Icons.keyboard_alt_outlined,
              label: '键盘',
              active: _keyboardBarVisible,
              onTap: _toggleKeyboardBar,
            ),
            _DockActionButton(
              icon: Icons.desktop_windows_outlined,
              label: '显示桌面',
              onTap: () {
                if (ctrl.viewOnlyMode) {
                  _showNotice('仅观看模式下无法操作远端桌面');
                  return;
                }
                ctrl.sendShortcutCombo(const <int>[0xE3, 0x07]); // Win+D
                _showNotice('已发送显示桌面 (Win+D)');
              },
            ),
            _DockActionButton(
              icon: Icons.grid_view_outlined,
              label: '展示所\n有窗口',
              onTap: () {
                if (ctrl.viewOnlyMode) {
                  _showNotice('仅观看模式下无法操作远端桌面');
                  return;
                }
                ctrl.sendShortcutCombo(const <int>[0xE3, 0x2B]); // Win+Tab
                _showNotice('已发送展示所有窗口 (Win+Tab)');
              },
            ),
          ],
        ),
      ),
    );
  }

  Widget _buildPortraitBottomDock(SessionController ctrl) {
    return Container(
      decoration: const BoxDecoration(
        color: Color(0xFF000000),
        border: Border(top: BorderSide(color: Color(0x1FFFFFFF))),
      ),
      child: Row(
        mainAxisAlignment: MainAxisAlignment.spaceEvenly,
        children: <Widget>[
          _DockActionButton(
            icon: Icons.tune_rounded,
            label: '操作',
            active: _drawerOpen,
            onTap: () => setState(() {
              _drawerOpen = !_drawerOpen;
              if (_drawerOpen) {
                _drawerPage = _AndroidDrawerPage.main;
                _keyboardBarVisible = false;
                _imeFocusNode.unfocus();
                if (Platform.isAndroid) {
                  unawaited(ctrl.hideAndroidNativeIme());
                }
              }
            }),
          ),
          _DockActionButton(
            icon: Icons.keyboard_alt_outlined,
            label: '键盘',
            active: _keyboardBarVisible,
            onTap: _toggleKeyboardBar,
          ),
          _DockActionButton(
            icon: Icons.desktop_windows_outlined,
            label: '显示桌面',
            onTap: () {
              if (ctrl.viewOnlyMode) return;
              ctrl.sendShortcutCombo(const <int>[0xE3, 0x07]);
            },
          ),
          _DockActionButton(
            icon: Icons.grid_view_outlined,
            label: '所有窗口',
            onTap: () {
              if (ctrl.viewOnlyMode) return;
              ctrl.sendShortcutCombo(const <int>[0xE3, 0x2B]);
            },
          ),
        ],
      ),
    );
  }

  // --- Right Translucent Slide-Out Control Drawer (Reference Fig 2) ---

  Widget _buildControlDrawer(
    SessionController ctrl,
    ZbSessionMetrics metrics, {
    required bool isLandscape,
  }) {
    return Material(
      color: const Color(0xE820252E),
      borderRadius: isLandscape
          ? const BorderRadius.horizontal(left: Radius.circular(14))
          : const BorderRadius.vertical(top: Radius.circular(18)),
      clipBehavior: Clip.antiAlias,
      child: Container(
        decoration: BoxDecoration(
          border: Border(
            left: isLandscape
                ? const BorderSide(color: Color(0x26FFFFFF))
                : BorderSide.none,
            top: !isLandscape
                ? const BorderSide(color: Color(0x26FFFFFF))
                : BorderSide.none,
          ),
        ),
        child: switch (_drawerPage) {
          _AndroidDrawerPage.main => _buildDrawerMainPage(ctrl, metrics),
          _AndroidDrawerPage.display => _buildDrawerDisplayPage(ctrl),
          _AndroidDrawerPage.security => _buildDrawerSecurityPage(ctrl),
          _AndroidDrawerPage.peripherals => _buildDrawerPeripheralsPage(ctrl),
        },
      ),
    );
  }

  Widget _buildDrawerMainPage(SessionController ctrl, ZbSessionMetrics metrics) {
    final String statusLabel = ctrl.privacyScreenEnabled
        ? '防窥隐私屏已开启 · 5s 心跳保护中'
        : (ctrl.viewOnlyMode
            ? '仅观看模式 · 输入已锁定'
            : '${widget.remoteHostName ?? '远程桌面'} · ${metrics.linkBadge.label}');
    final Color statusColor = ctrl.privacyScreenEnabled
        ? const Color(0xFF4ADE80)
        : const Color(0xFFF59E0B);

    return ListView(
      padding: const EdgeInsets.fromLTRB(14, 12, 14, 16),
      children: <Widget>[
        // Top status header
        Row(
          children: <Widget>[
            Icon(Icons.verified_user_outlined, size: 16, color: statusColor),
            const SizedBox(width: 6),
            Expanded(
              child: Text(
                statusLabel,
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: TextStyle(
                  color: statusColor,
                  fontSize: 12.5,
                  fontWeight: FontWeight.w600,
                ),
              ),
            ),
          ],
        ),
        const SizedBox(height: 12),

        // Quick-action rounded square tiles row (exact match to Reference Fig 2)
        SizedBox(
          height: 68,
          child: ListView(
            scrollDirection: Axis.horizontal,
            children: <Widget>[
              _QuickSquareTile(
                icon: Icons.logout_rounded,
                label: '退出远控',
                onTap: () {
                  setState(() => _drawerOpen = false);
                  unawaited(
                    ctrl.disconnect().then((_) {
                      if (mounted) widget.onDisconnected();
                    }),
                  );
                },
              ),
              const SizedBox(width: 10),
              _QuickSquareTile(
                icon: Icons.screen_rotation_rounded,
                label: '旋转屏幕',
                active: _portraitOrientation,
                onTap: _toggleOrientation,
              ),
              const SizedBox(width: 10),
              _QuickSquareTile(
                icon: ctrl.remoteAudioEnabled
                    ? Icons.volume_up_rounded
                    : Icons.volume_off_rounded,
                label: '声音',
                active: ctrl.remoteAudioEnabled,
                onTap: () => ctrl.setRemoteAudioEnabled(!ctrl.remoteAudioEnabled),
              ),
              const SizedBox(width: 10),
              _QuickSquareTile(
                icon: ctrl.micEnabled ? Icons.mic_rounded : Icons.mic_off_rounded,
                label: '麦克风',
                active: ctrl.micEnabled,
                onTap: () => ctrl.setMicEnabled(!ctrl.micEnabled),
              ),
              const SizedBox(width: 10),
              _QuickSquareTile(
                icon: Icons.visibility_outlined,
                label: '仅观看',
                active: ctrl.viewOnlyMode,
                onTap: () => ctrl.setViewOnlyMode(!ctrl.viewOnlyMode),
              ),
            ],
          ),
        ),
        const SizedBox(height: 14),

        const Text(
          '操作',
          style: TextStyle(
            color: Color(0x99FFFFFF),
            fontSize: 12,
            fontWeight: FontWeight.w500,
          ),
        ),
        const SizedBox(height: 8),

        // Key mapping toggle + profile quick-switcher + custom layout editor card
        Container(
          padding: const EdgeInsets.fromLTRB(12, 6, 12, 10),
          decoration: BoxDecoration(
            color: const Color(0x21FFFFFF),
            borderRadius: BorderRadius.circular(14),
          ),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: <Widget>[
              Row(
                children: <Widget>[
                  Container(
                    width: 24,
                    height: 24,
                    alignment: Alignment.center,
                    decoration: BoxDecoration(
                      borderRadius: BorderRadius.circular(6),
                      border: Border.all(color: Colors.white70, width: 1.4),
                    ),
                    child: const Text(
                      'A',
                      style: TextStyle(
                        color: Colors.white,
                        fontSize: 12,
                        fontWeight: FontWeight.w700,
                      ),
                    ),
                  ),
                  const SizedBox(width: 10),
                  const Expanded(
                    child: Text(
                      '启用按键映射',
                      style: TextStyle(color: Colors.white, fontSize: 14),
                    ),
                  ),
                  Switch.adaptive(
                    value: ctrl.hudVisible,
                    activeTrackColor: const Color(0xFF2577FF),
                    onChanged: (bool v) => ctrl.setHudVisible(v),
                  ),
                ],
              ),
              if (ctrl.hudProfiles.isNotEmpty) ...<Widget>[
                const SizedBox(height: 6),
                SingleChildScrollView(
                  scrollDirection: Axis.horizontal,
                  child: Row(
                    children: <Widget>[
                      for (final profile in ctrl.hudProfiles)
                        Padding(
                          padding: const EdgeInsets.only(right: 6),
                          child: InkWell(
                            borderRadius: BorderRadius.circular(8),
                            onTap: () {
                              ctrl.selectHudProfile(profile.profileId);
                              if (!ctrl.hudVisible) {
                                ctrl.setHudVisible(true);
                              }
                              _showNotice('已切换按键方案：${profile.name}');
                            },
                            child: Container(
                              padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 5),
                              decoration: BoxDecoration(
                                color: profile.profileId == ctrl.activeHudProfileId
                                    ? const Color(0xFF2577FF)
                                    : const Color(0x1EFFFFFF),
                                borderRadius: BorderRadius.circular(8),
                                border: Border.all(
                                  color: profile.profileId == ctrl.activeHudProfileId
                                      ? const Color(0xFF60A5FA)
                                      : const Color(0x28FFFFFF),
                                ),
                              ),
                              child: Text(
                                profile.name,
                                style: const TextStyle(
                                  color: Colors.white,
                                  fontSize: 11.5,
                                  fontWeight: FontWeight.w600,
                                ),
                              ),
                            ),
                          ),
                        ),
                    ],
                  ),
                ),
              ],
              const SizedBox(height: 8),
              InkWell(
                borderRadius: BorderRadius.circular(10),
                onTap: () => unawaited(_openHudEditor()),
                child: Container(
                  padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 8),
                  decoration: BoxDecoration(
                    color: const Color(0x18FFFFFF),
                    borderRadius: BorderRadius.circular(10),
                    border: Border.all(color: const Color(0x26FFFFFF)),
                  ),
                  child: const Row(
                    mainAxisAlignment: MainAxisAlignment.center,
                    children: <Widget>[
                      Icon(Icons.dashboard_customize_outlined, color: Colors.white, size: 15),
                      SizedBox(width: 6),
                      Text(
                        '自定义虚拟按键布局与方案',
                        style: TextStyle(
                          color: Colors.white,
                          fontSize: 12.5,
                          fontWeight: FontWeight.w600,
                        ),
                      ),
                    ],
                  ),
                ),
              ),
            ],
          ),
        ),
        const SizedBox(height: 10),

        // 屏幕触控 / 鼠标指针 segment + 显示鼠标按键 switch card (Reference Fig 2)
        Container(
          decoration: BoxDecoration(
            color: const Color(0x21FFFFFF),
            borderRadius: BorderRadius.circular(14),
          ),
          clipBehavior: Clip.antiAlias,
          child: Column(
            children: <Widget>[
              Row(
                children: <Widget>[
                  Expanded(
                    child: _ModeSegmentButton(
                      label: '屏幕触控',
                      selected: ctrl.touchMode == TouchInteractionMode.directTouch,
                      onTap: () => ctrl.setTouchMode(TouchInteractionMode.directTouch),
                    ),
                  ),
                  Expanded(
                    child: _ModeSegmentButton(
                      label: '鼠标指针',
                      selected: ctrl.touchMode == TouchInteractionMode.trackpadPointer,
                      onTap: () {
                        ctrl.setTouchMode(TouchInteractionMode.trackpadPointer);
                        _syncVirtualCursorToRemote(immediate: true);
                      },
                    ),
                  ),
                ],
              ),
              const Divider(height: 1, color: Color(0x1EFFFFFF)),
              Padding(
                padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 6),
                child: Row(
                  children: <Widget>[
                    const Expanded(
                      child: Text(
                        '显示鼠标按键',
                        style: TextStyle(color: Colors.white, fontSize: 14),
                      ),
                    ),
                    Switch.adaptive(
                      value: _showVirtualMouse,
                      activeTrackColor: const Color(0xFF2577FF),
                      onChanged: (bool v) => setState(() => _showVirtualMouse = v),
                    ),
                  ],
                ),
              ),
            ],
          ),
        ),
        const SizedBox(height: 10),

        // Navigation list card: 显示 / 安全 / 外设
        Container(
          decoration: BoxDecoration(
            color: const Color(0x21FFFFFF),
            borderRadius: BorderRadius.circular(14),
          ),
          child: Column(
            children: <Widget>[
              _DrawerNavItem(
                icon: Icons.desktop_windows_outlined,
                title: '显示',
                trailing:
                    '${_formatResolutionTag(ctrl.streamConfig.width, ctrl.streamConfig.height)} · ${ctrl.streamConfig.fps}Hz',
                onTap: () => setState(() => _drawerPage = _AndroidDrawerPage.display),
              ),
              const Divider(height: 1, indent: 42, color: Color(0x1AFFFFFF)),
              _DrawerNavItem(
                icon: Icons.shield_outlined,
                title: '安全',
                onTap: () => setState(() => _drawerPage = _AndroidDrawerPage.security),
              ),
              const Divider(height: 1, indent: 42, color: Color(0x1AFFFFFF)),
              _DrawerNavItem(
                icon: Icons.gamepad_outlined,
                title: '外设',
                onTap: () => setState(() => _drawerPage = _AndroidDrawerPage.peripherals),
              ),
            ],
          ),
        ),
      ],
    );
  }

  Widget _buildSubPageHeader(String title) {
    return Padding(
      padding: const EdgeInsets.only(bottom: 12),
      child: Row(
        children: <Widget>[
          InkWell(
            borderRadius: BorderRadius.circular(8),
            onTap: () => setState(() => _drawerPage = _AndroidDrawerPage.main),
            child: const Padding(
              padding: EdgeInsets.all(4),
              child: Icon(Icons.arrow_back_ios_new_rounded, size: 16, color: Colors.white),
            ),
          ),
          const SizedBox(width: 6),
          Text(
            title,
            style: const TextStyle(
              color: Colors.white,
              fontSize: 15,
              fontWeight: FontWeight.w600,
            ),
          ),
        ],
      ),
    );
  }

  Widget _buildDrawerDisplayPage(SessionController ctrl) {
    final cfg = ctrl.streamConfig;
    return ListView(
      padding: const EdgeInsets.fromLTRB(14, 12, 14, 16),
      children: <Widget>[
        _buildSubPageHeader('显示'),
        const Text('分辨率', style: TextStyle(color: Color(0x99FFFFFF), fontSize: 12)),
        const SizedBox(height: 8),
        Wrap(
          spacing: 8,
          runSpacing: 8,
          children: <Widget>[
            _DrawerChoiceChip(
              label: '跟随被控端',
              selected: ctrl.followHostResolution && !ctrl.superScreenEnabled,
              onTap: () => ctrl.setFollowHostResolution(true),
            ),
            _DrawerChoiceChip(
              label: '720P',
              selected: !ctrl.followHostResolution && cfg.width == 1280,
              onTap: () => ctrl.updateStreamConfig(
                cfg.copyWith(width: 1280, height: 720, useVirtualMonitor: false),
                followHost: false,
              ),
            ),
            _DrawerChoiceChip(
              label: '1080P',
              selected: !ctrl.followHostResolution && cfg.width == 1920,
              onTap: () => ctrl.updateStreamConfig(
                cfg.copyWith(width: 1920, height: 1080, useVirtualMonitor: false),
                followHost: false,
              ),
            ),
            _DrawerChoiceChip(
              label: '2K',
              selected: !ctrl.followHostResolution && cfg.width == 2560,
              onTap: () => ctrl.updateStreamConfig(
                cfg.copyWith(width: 2560, height: 1440, useVirtualMonitor: false),
                followHost: false,
              ),
            ),
            _DrawerChoiceChip(
              label: '4K',
              selected: !ctrl.followHostResolution && cfg.width == 3840,
              onTap: () => ctrl.updateStreamConfig(
                cfg.copyWith(width: 3840, height: 2160, useVirtualMonitor: false),
                followHost: false,
              ),
            ),
          ],
        ),
        const SizedBox(height: 14),
        const Text('帧率', style: TextStyle(color: Color(0x99FFFFFF), fontSize: 12)),
        const SizedBox(height: 8),
        Wrap(
          spacing: 8,
          runSpacing: 8,
          children: <int>[30, 60, 90, 120, 144, 240]
              .map(
                (int fps) => _DrawerChoiceChip(
                  label: '$fps FPS',
                  selected: cfg.fps == fps,
                  onTap: () => ctrl.updateStreamConfig(cfg.copyWith(fps: fps)),
                ),
              )
              .toList(growable: false),
        ),
        const SizedBox(height: 14),
        const Text('画质与码率', style: TextStyle(color: Color(0x99FFFFFF), fontSize: 12)),
        const SizedBox(height: 8),
        Wrap(
          spacing: 8,
          runSpacing: 8,
          children: const <(String, int)>[(
            '流畅',
            55,
          ), (
            '均衡',
            72,
          ), (
            '高清',
            85,
          ), (
            '原画',
            95,
          )]
              .map(
                ((String, int) item) => _DrawerChoiceChip(
                  label:
                      '${item.$1} · ${estimateQualityBitrateMbps(quality: item.$2, width: ctrl.followHostResolution ? ctrl.remoteScreenWidth : cfg.width, height: ctrl.followHostResolution ? ctrl.remoteScreenHeight : cfg.height, fps: cfg.fps)} Mbps',
                  selected: (ctrl.jpegQuality - item.$2).abs() <= 5,
                  onTap: () => ctrl.setJpegQuality(item.$2),
                ),
              )
              .toList(growable: false),
        ),
        const SizedBox(height: 14),
        Container(
          padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 4),
          decoration: BoxDecoration(
            color: const Color(0x21FFFFFF),
            borderRadius: BorderRadius.circular(12),
          ),
          child: Row(
            children: <Widget>[
              const Expanded(
                child: Text('画面铺满全屏', style: TextStyle(color: Colors.white, fontSize: 13.5)),
              ),
              Switch.adaptive(
                value: ctrl.fillViewport,
                activeTrackColor: const Color(0xFF2577FF),
                onChanged: (bool v) => ctrl.setFillViewport(v),
              ),
            ],
          ),
        ),
        const SizedBox(height: 10),
        Container(
          padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 4),
          decoration: BoxDecoration(
            color: const Color(0x21FFFFFF),
            borderRadius: BorderRadius.circular(12),
          ),
          child: Row(
            children: <Widget>[
              const Expanded(
                child: Text('VRR / 低延迟直出', style: TextStyle(color: Colors.white, fontSize: 13.5)),
              ),
              Switch.adaptive(
                value: ctrl.vrrLowLatencyEnabled,
                activeTrackColor: const Color(0xFF2577FF),
                onChanged: (bool v) => ctrl.setVrrLowLatencyEnabled(v),
              ),
            ],
          ),
        ),
      ],
    );
  }

  Widget _buildDrawerSecurityPage(SessionController ctrl) {
    return ListView(
      padding: const EdgeInsets.fromLTRB(14, 12, 14, 16),
      children: <Widget>[
        _buildSubPageHeader('安全'),
        Container(
          decoration: BoxDecoration(
            color: const Color(0x21FFFFFF),
            borderRadius: BorderRadius.circular(12),
          ),
          child: Column(
            children: <Widget>[
              Padding(
                padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 4),
                child: Row(
                  children: <Widget>[
                    const Expanded(
                      child: Text('显示左上角状态数据', style: TextStyle(color: Colors.white, fontSize: 13.5)),
                    ),
                    Switch.adaptive(
                      value: ctrl.showStatsHud,
                      activeTrackColor: const Color(0xFF2577FF),
                      onChanged: (bool v) => ctrl.setShowStatsHud(v),
                    ),
                  ],
                ),
              ),
              const Divider(height: 1, color: Color(0x1AFFFFFF)),
              Padding(
                padding: const EdgeInsets.fromLTRB(12, 10, 12, 12),
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: <Widget>[
                    const Text(
                      '被控端防窥模式',
                      style: TextStyle(
                        color: Colors.white,
                        fontSize: 13.5,
                        fontWeight: FontWeight.w600,
                      ),
                    ),
                    const SizedBox(height: 8),
                    Wrap(
                      spacing: 8,
                      runSpacing: 8,
                      children: <Widget>[
                        _DrawerChoiceChip(
                          label: '不启用',
                          selected: ctrl.hostPrivacyMode == HostPrivacyMode.disabled,
                          onTap: () => ctrl.setHostPrivacyMode(HostPrivacyMode.disabled),
                        ),
                        _DrawerChoiceChip(
                          label: '关闭显示屏',
                          selected: ctrl.hostPrivacyMode == HostPrivacyMode.blankDisplay,
                          onTap: () => ctrl.setHostPrivacyMode(HostPrivacyMode.blankDisplay),
                        ),
                        _DrawerChoiceChip(
                          label: '隐私屏保',
                          selected: ctrl.hostPrivacyMode == HostPrivacyMode.screensaver,
                          onTap: () => ctrl.setHostPrivacyMode(HostPrivacyMode.screensaver),
                        ),
                      ],
                    ),
                    const SizedBox(height: 10),
                    _DrawerActionButton(
                      icon: Icons.wallpaper_outlined,
                      label: '设置隐私屏保（${ctrl.privacyScreensaverConfig.preset.label}）',
                      onTap: () {
                        unawaited(showPrivacyScreensaverSettingsDialog(context, ctrl));
                      },
                    ),
                  ],
                ),
              ),
            ],
          ),
        ),
        const SizedBox(height: 12),
        _DrawerActionButton(
          icon: Icons.keyboard_hide_outlined,
          label: '释放全部按键（防卡键）',
          onTap: () {
            _setLmbDragLocked(false);
            _releaseLatchedModifiers();
            ctrl.releaseAllKeys();
            _showNotice('已释放所有按住的键盘与鼠标状态');
          },
        ),
        const SizedBox(height: 8),
        _DrawerActionButton(
          icon: Icons.admin_panel_settings_outlined,
          label: '发送 Ctrl + Alt + Del',
          onTap: () {
            if (ctrl.viewOnlyMode) return;
            ctrl.sendShortcutCombo(const <int>[HidKey.leftCtrl, HidKey.leftAlt, 0x4C]);
            _showNotice('已发送 Ctrl+Alt+Del');
          },
        ),
      ],
    );
  }

  Widget _buildDrawerPeripheralsPage(SessionController ctrl) {
    return ListView(
      padding: const EdgeInsets.fromLTRB(14, 12, 14, 16),
      children: <Widget>[
        _buildSubPageHeader('外设'),
        Container(
          padding: const EdgeInsets.all(12),
          decoration: BoxDecoration(
            color: const Color(0x21FFFFFF),
            borderRadius: BorderRadius.circular(12),
          ),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: <Widget>[
              Row(
                children: <Widget>[
                  const Text(
                    '鼠标指针灵敏度',
                    style: TextStyle(color: Colors.white, fontSize: 13.5),
                  ),
                  const Spacer(),
                  Text(
                    '${_trackpadSensitivity.toStringAsFixed(2)}x',
                    style: const TextStyle(color: Color(0xFF60A5FA), fontSize: 12.5),
                  ),
                ],
              ),
              Slider(
                value: _trackpadSensitivity,
                min: 0.6,
                max: 2.6,
                activeColor: const Color(0xFF2577FF),
                onChanged: (double v) => setState(() => _trackpadSensitivity = v),
              ),
            ],
          ),
        ),
        const SizedBox(height: 10),
        _DrawerActionButton(
          icon: Icons.center_focus_strong_outlined,
          label: '重置悬浮鼠标位置',
          onTap: () {
            setState(() => _mouseBtnPos = null);
            _showNotice('悬浮鼠标按钮已重置');
          },
        ),
      ],
    );
  }

  // --- Floating Mobile Keyboard & PC Shortcut Strip ---

  Widget _buildMobileKeyboardBar() {
    return Container(
      padding: const EdgeInsets.fromLTRB(10, 8, 10, 8),
      decoration: BoxDecoration(
        color: const Color(0xEB181C24),
        borderRadius: BorderRadius.circular(14),
        border: Border.all(color: const Color(0x33FFFFFF)),
      ),
      child: Column(
        mainAxisSize: MainAxisSize.min,
        children: <Widget>[
          Row(
            children: <Widget>[
              Expanded(
                child: Platform.isAndroid
                    ? InkWell(
                        borderRadius: BorderRadius.circular(8),
                        onTap: () => unawaited(
                          widget.controller.showAndroidNativeIme(directSend: false),
                        ),
                        child: Container(
                          height: 34,
                          padding: const EdgeInsets.symmetric(horizontal: 10),
                          alignment: Alignment.centerLeft,
                          decoration: BoxDecoration(
                            color: const Color(0x22FFFFFF),
                            borderRadius: BorderRadius.circular(8),
                            border: Border.all(color: const Color(0x28FFFFFF)),
                          ),
                          child: Row(
                            children: <Widget>[
                              const Icon(
                                Icons.translate_rounded,
                                color: Color(0xFF60A5FA),
                                size: 15,
                              ),
                              const SizedBox(width: 6),
                              Expanded(
                                child: Text(
                                  _lastCommittedSnippet.isEmpty
                                      ? '中/英文系统输入法已就绪（点此唤起键盘）'
                                      : '已发送：$_lastCommittedSnippet（点此继续输入）',
                                  maxLines: 1,
                                  overflow: TextOverflow.ellipsis,
                                  style: const TextStyle(
                                    color: Colors.white,
                                    fontSize: 12.5,
                                  ),
                                ),
                              ),
                            ],
                          ),
                        ),
                      )
                    : SizedBox(
                        height: 34,
                        child: TextField(
                          controller: _imeTextCtrl,
                          focusNode: _imeFocusNode,
                          onChanged: _onImeChanged,
                          onSubmitted: (_) {
                            _tapHidKey(HidKey.enter);
                            const sentinel = '        ';
                            _lastImeText = sentinel;
                            _imeTextCtrl.value = const TextEditingValue(
                              text: sentinel,
                              selection: TextSelection.collapsed(offset: sentinel.length),
                            );
                            _imeFocusNode.requestFocus();
                          },
                          style: const TextStyle(color: Colors.white, fontSize: 13),
                          decoration: InputDecoration(
                            hintText: '输入中/英文或数字直发远端（支持快捷组合键）',
                            hintStyle: const TextStyle(color: Color(0x88FFFFFF), fontSize: 12),
                            filled: true,
                            fillColor: const Color(0x22FFFFFF),
                            contentPadding:
                                const EdgeInsets.symmetric(horizontal: 10, vertical: 6),
                            border: OutlineInputBorder(
                              borderRadius: BorderRadius.circular(8),
                              borderSide: BorderSide.none,
                            ),
                          ),
                        ),
                      ),
              ),
              const SizedBox(width: 8),
              InkWell(
                borderRadius: BorderRadius.circular(8),
                onTap: _toggleKeyboardBar,
                child: Container(
                  padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 7),
                  decoration: BoxDecoration(
                    color: const Color(0x26FFFFFF),
                    borderRadius: BorderRadius.circular(8),
                  ),
                  child: const Text(
                    '收起',
                    style: TextStyle(color: Colors.white, fontSize: 12),
                  ),
                ),
              ),
            ],
          ),
          const SizedBox(height: 8),
          SingleChildScrollView(
            scrollDirection: Axis.horizontal,
            child: Row(
              children: <Widget>[
                _KeyPill(
                  label: 'Esc',
                  onTap: () => _tapHidKey(HidKey.escape),
                ),
                _KeyPill(
                  label: 'Tab',
                  onTap: () => _tapHidKey(HidKey.tab),
                ),
                _KeyPill(
                  label: 'Ctrl',
                  latched: _latchedModifiers.contains(HidKey.leftCtrl),
                  onTap: () => _toggleModifierLatch(HidKey.leftCtrl),
                ),
                _KeyPill(
                  label: 'Alt',
                  latched: _latchedModifiers.contains(HidKey.leftAlt),
                  onTap: () => _toggleModifierLatch(HidKey.leftAlt),
                ),
                _KeyPill(
                  label: 'Shift',
                  latched: _latchedModifiers.contains(HidKey.leftShift),
                  onTap: () => _toggleModifierLatch(HidKey.leftShift),
                ),
                _KeyPill(
                  label: 'Win',
                  latched: _latchedModifiers.contains(0xE3),
                  onTap: () => _toggleModifierLatch(0xE3),
                ),
                _KeyPill(
                  label: '复制',
                  onTap: () => widget.controller.sendShortcutCombo(
                    const <int>[HidKey.leftCtrl, HidKey.c],
                  ),
                ),
                _KeyPill(
                  label: '粘贴',
                  onTap: () => widget.controller.sendShortcutCombo(
                    const <int>[HidKey.leftCtrl, 0x19],
                  ),
                ),
                _KeyPill(
                  label: '全选',
                  onTap: () => widget.controller.sendShortcutCombo(
                    const <int>[HidKey.leftCtrl, HidKey.a],
                  ),
                ),
                _KeyPill(
                  label: '撤销',
                  onTap: () => widget.controller.sendShortcutCombo(
                    const <int>[HidKey.leftCtrl, 0x1D],
                  ),
                ),
                _KeyPill(label: '←', onTap: () => _tapHidKey(0x50)),
                _KeyPill(label: '↑', onTap: () => _tapHidKey(0x52)),
                _KeyPill(label: '↓', onTap: () => _tapHidKey(0x51)),
                _KeyPill(label: '→', onTap: () => _tapHidKey(0x4F)),
                _KeyPill(label: 'Del', onTap: () => _tapHidKey(0x4C)),
                _KeyPill(label: '退格', onTap: () => _tapHidKey(0x2A)),
                _KeyPill(label: '回车', onTap: () => _tapHidKey(HidKey.enter)),
              ],
            ),
          ),
        ],
      ),
    );
  }

  // --- Optional Programmable Game HUD Layer ---

  void _onActionButtonDown(
    String id,
    ButtonTrigger trigger,
    ButtonBehavior behavior,
    bool enablesGyroAim,
    Offset localPos,
  ) {
    if (enablesGyroAim && behavior is! ToggleBehavior) {
      widget.controller.setGyroAimActive(true);
    }
    switch (behavior) {
      case TapBehavior():
        setState(() => _pressedHudIds.add(id));
        _dispatchHudTrigger(trigger, true);
      case HoldBehavior(:final allowDragLook):
        setState(() => _pressedHudIds.add(id));
        if (allowDragLook) {
          _holdDragLastPos[id] = localPos;
        }
        _dispatchHudTrigger(trigger, true);
      case ToggleBehavior(:final secondaryTrigger):
        final nowActive = !_toggledHudIds.contains(id);
        setState(() {
          if (nowActive) {
            _toggledHudIds.add(id);
          } else {
            _toggledHudIds.remove(id);
          }
        });
        if (enablesGyroAim) {
          widget.controller.setGyroAimActive(nowActive);
        }
        _dispatchHudTrigger(trigger, nowActive);
        if (secondaryTrigger != null) {
          _dispatchHudTrigger(secondaryTrigger, nowActive);
        }
      case TurboBehavior(:final hz):
        setState(() => _pressedHudIds.add(id));
        _turboTimers[id]?.cancel();
        _dispatchHudTrigger(trigger, true);
        _dispatchHudTrigger(trigger, false);
        final periodMs = (1000 / hz.clamp(1, HudLimits.maxTurboHz)).round().clamp(33, 1000);
        _turboTimers[id] = Timer.periodic(Duration(milliseconds: periodMs), (_) {
          if (!mounted || !_pressedHudIds.contains(id)) return;
          _dispatchHudTrigger(trigger, true);
          _dispatchHudTrigger(trigger, false);
        });
      case MacroChordBehavior(:final keys):
        setState(() => _pressedHudIds.add(id));
        for (final hid in keys) {
          widget.controller.sendKey(hid, true);
        }
      case MacroSequenceBehavior(:final steps):
        setState(() => _pressedHudIds.add(id));
        unawaited(_executeMacroSequence(steps));
    }
  }

  void _onActionButtonMove(String id, ButtonBehavior behavior, Offset localPos) {
    if (behavior case HoldBehavior(
      allowDragLook: true,
      :final dragSensitivityX,
      :final dragSensitivityY,
    )) {
      final prev = _holdDragLastPos[id];
      _holdDragLastPos[id] = localPos;
      if (prev != null) {
        final dx = ((localPos.dx - prev.dx) * dragSensitivityX).round();
        final dy = ((localPos.dy - prev.dy) * dragSensitivityY).round();
        if (dx != 0 || dy != 0) {
          widget.controller.sendMouseRel(dx, dy);
        }
      }
    }
  }

  void _onActionButtonUp(
    String id,
    ButtonTrigger trigger,
    ButtonBehavior behavior,
    bool enablesGyroAim,
  ) {
    if (enablesGyroAim && behavior is! ToggleBehavior) {
      widget.controller.setGyroAimActive(false);
    }
    _holdDragLastPos.remove(id);
    switch (behavior) {
      case TapBehavior():
      case HoldBehavior():
        setState(() => _pressedHudIds.remove(id));
        _dispatchHudTrigger(trigger, false);
      case ToggleBehavior():
        break; // State stays toggled until tapped again
      case TurboBehavior():
        _turboTimers.remove(id)?.cancel();
        setState(() => _pressedHudIds.remove(id));
      case MacroChordBehavior(:final keys):
        setState(() => _pressedHudIds.remove(id));
        for (final hid in keys.reversed) {
          widget.controller.sendKey(hid, false);
        }
      case MacroSequenceBehavior():
        setState(() => _pressedHudIds.remove(id));
    }
  }

  Widget _buildHudControl(HudControl control, Size viewport, double globalOpacity) {
    final minDim = math.min(viewport.width, viewport.height);
    final double effOpacity = control.effectiveOpacity(globalOpacity).clamp(0.15, 1.0);

    switch (control.kind) {
      case VirtualStickControl(
          :final centerNorm,
          :final radiusNorm,
          :final deadzone,
          :final outputMode,
        ):
        final cx = centerNorm[0] * viewport.width;
        final cy = centerNorm[1] * viewport.height;
        final r = (radiusNorm * minDim).clamp(28.0, 140.0);
        final knob = _stickOffsets[control.id] ?? Offset.zero;
        return Positioned(
          left: cx - r,
          top: cy - r,
          width: r * 2,
          height: r * 2,
          child: Opacity(
            opacity: effOpacity,
            child: Listener(
              behavior: HitTestBehavior.opaque,
              onPointerDown: (PointerDownEvent e) =>
                  _updateStick(control.id, outputMode, deadzone, e.localPosition, r),
              onPointerMove: (PointerMoveEvent e) =>
                  _updateStick(control.id, outputMode, deadzone, e.localPosition, r),
              onPointerUp: (_) => _resetStick(control.id, outputMode),
              onPointerCancel: (_) => _resetStick(control.id, outputMode),
              child: Container(
                decoration: BoxDecoration(
                  shape: BoxShape.circle,
                  color: const Color(0x44000000),
                  border: Border.all(color: Colors.white54, width: 1.5),
                ),
                child: Center(
                  child: Transform.translate(
                    offset: knob,
                    child: Container(
                      width: r * 0.72,
                      height: r * 0.72,
                      decoration: const BoxDecoration(
                        shape: BoxShape.circle,
                        color: Color(0xCCFFFFFF),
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
        final cx = centerNorm[0] * viewport.width;
        final cy = centerNorm[1] * viewport.height;
        final r = (radiusNorm * minDim).clamp(18.0, 96.0);
        final pressed = _pressedHudIds.contains(control.id) || _toggledHudIds.contains(control.id);
        return Positioned(
          left: cx - r,
          top: cy - r,
          width: r * 2,
          height: r * 2,
          child: Opacity(
            opacity: effOpacity,
            child: Listener(
              behavior: HitTestBehavior.opaque,
              onPointerDown: (PointerDownEvent e) =>
                  _onActionButtonDown(control.id, trigger, behavior, enablesGyroAim, e.localPosition),
              onPointerMove: (PointerMoveEvent e) =>
                  _onActionButtonMove(control.id, behavior, e.localPosition),
              onPointerUp: (_) =>
                  _onActionButtonUp(control.id, trigger, behavior, enablesGyroAim),
              onPointerCancel: (_) =>
                  _onActionButtonUp(control.id, trigger, behavior, enablesGyroAim),
              child: Container(
                alignment: Alignment.center,
                padding: const EdgeInsets.all(4),
                decoration: BoxDecoration(
                  shape: BoxShape.circle,
                  color: pressed ? const Color(0xCC2577FF) : const Color(0x66111827),
                  border: Border.all(
                    color: pressed ? const Color(0xFF93C5FD) : Colors.white70,
                    width: 1.4,
                  ),
                ),
                child: FittedBox(
                  fit: BoxFit.scaleDown,
                  child: Text(
                    label,
                    textAlign: TextAlign.center,
                    style: const TextStyle(
                      color: Colors.white,
                      fontSize: 12,
                      fontWeight: FontWeight.w700,
                    ),
                  ),
                ),
              ),
            ),
          ),
        );

      case LookPadControl(
          :final regionNorm,
          :final sensitivityX,
          :final sensitivityY,
          :final invertY,
          :final outputMode,
        ):
        final left = regionNorm[0] * viewport.width;
        final top = regionNorm[1] * viewport.height;
        final width = ((regionNorm[2] - regionNorm[0]) * viewport.width).clamp(32.0, viewport.width);
        final height = ((regionNorm[3] - regionNorm[1]) * viewport.height).clamp(32.0, viewport.height);
        return Positioned(
          left: left,
          top: top,
          width: width,
          height: height,
          child: Listener(
            behavior: HitTestBehavior.translucent,
            onPointerDown: (PointerDownEvent e) {
              _lookPadLastPos[control.id] = e.localPosition;
            },
            onPointerMove: (PointerMoveEvent e) {
              final prev = _lookPadLastPos[control.id];
              _lookPadLastPos[control.id] = e.localPosition;
              if (prev == null) return;
              final rawDx = e.localPosition.dx - prev.dx;
              final rawDy = (e.localPosition.dy - prev.dy) * (invertY ? -1.0 : 1.0);
              switch (outputMode) {
                case FpsRelativeMouseLookMode():
                  final dx = (rawDx * sensitivityX).round();
                  final dy = (rawDy * sensitivityY).round();
                  if (dx != 0 || dy != 0) {
                    widget.controller.sendMouseRel(dx, dy);
                  }
                case GamepadRightStickLookMode(:final slotIndex, :final maxDeltaNorm):
                  final denom = math.max(12.0, maxDeltaNorm * minDim);
                  final rx = ((rawDx * sensitivityX / denom).clamp(-1.0, 1.0) * 32767).round();
                  final ry = ((-rawDy * sensitivityY / denom).clamp(-1.0, 1.0) * 32767).round();
                  widget.controller.sendGamepad(
                    slotIndex: slotIndex,
                    buttons: 0,
                    lt: 0,
                    rt: 0,
                    lx: 0,
                    ly: 0,
                    rx: rx,
                    ry: ry,
                  );
              }
            },
            onPointerUp: (_) {
              _lookPadLastPos.remove(control.id);
              if (outputMode case GamepadRightStickLookMode(:final slotIndex)) {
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
            },
            onPointerCancel: (_) => _lookPadLastPos.remove(control.id),
            child: const SizedBox.expand(),
          ),
        );

      case SkillWheelControl(
          :final centerNorm,
          :final radiusNorm,
          :final cancelRadiusNorm,
          :final aimRangeNorm,
          :final label,
          :final skillHid,
          :final confirmMouseButton,
          :final cancelMouseButton,
        ):
        final cx = centerNorm[0] * viewport.width;
        final cy = centerNorm[1] * viewport.height;
        final r = (radiusNorm * minDim).clamp(20.0, 88.0);
        final cancelPx = (cancelRadiusNorm * minDim).clamp(r * 1.4, 220.0);
        final aimPx = math.max(16.0, aimRangeNorm * minDim);
        final offset = _skillWheelOffsets[control.id];
        final isCancelling = offset != null && offset.distance >= cancelPx;
        return Positioned(
          left: cx - r,
          top: cy - r,
          width: r * 2,
          height: r * 2,
          child: Opacity(
            opacity: effOpacity,
            child: Listener(
              behavior: HitTestBehavior.opaque,
              onPointerDown: (_) {
                setState(() => _skillWheelOffsets[control.id] = Offset.zero);
                widget.controller.sendKey(skillHid, true);
              },
              onPointerMove: (PointerMoveEvent e) {
                final delta = e.localPosition - Offset(r, r);
                setState(() => _skillWheelOffsets[control.id] = delta);
                final nx = (0.5 + (delta.dx / aimPx).clamp(-0.45, 0.45)).clamp(0.0, 1.0);
                final ny = (0.5 + (delta.dy / aimPx).clamp(-0.45, 0.45)).clamp(0.0, 1.0);
                widget.controller.sendMouseAbs((nx * 1000000).round(), (ny * 1000000).round());
              },
              onPointerUp: (_) {
                final cur = _skillWheelOffsets.remove(control.id);
                final cancelled = cur != null && cur.distance >= cancelPx;
                setState(() {});
                widget.controller.sendKey(skillHid, false);
                if (cancelled) {
                  if (cancelMouseButton != null) {
                    widget.controller.sendMouseButton(cancelMouseButton, true);
                    widget.controller.sendMouseButton(cancelMouseButton, false);
                  }
                } else if (confirmMouseButton != null) {
                  widget.controller.sendMouseButton(confirmMouseButton, true);
                  widget.controller.sendMouseButton(confirmMouseButton, false);
                }
              },
              onPointerCancel: (_) {
                setState(() => _skillWheelOffsets.remove(control.id));
                widget.controller.sendKey(skillHid, false);
              },
              child: Container(
                alignment: Alignment.center,
                decoration: BoxDecoration(
                  shape: BoxShape.circle,
                  color: isCancelling
                      ? const Color(0xCCDC2626)
                      : (offset != null ? const Color(0xCC2577FF) : const Color(0x66111827)),
                  border: Border.all(
                    color: isCancelling ? const Color(0xFFFCA5A5) : Colors.white70,
                    width: 1.5,
                  ),
                ),
                child: FittedBox(
                  fit: BoxFit.scaleDown,
                  child: Text(
                    isCancelling ? '取消' : label,
                    textAlign: TextAlign.center,
                    style: const TextStyle(
                      color: Colors.white,
                      fontSize: 12,
                      fontWeight: FontWeight.w700,
                    ),
                  ),
                ),
              ),
            ),
          ),
        );
    }
  }

  void _updateStick(
    String id,
    VirtualStickMode mode,
    double deadzone,
    Offset local,
    double radius,
  ) {
    final center = Offset(radius, radius);
    var delta = local - center;
    if (delta.distance > radius) {
      delta = Offset.fromDirection(delta.direction, radius);
    }
    setState(() => _stickOffsets[id] = delta);
    final nx = (delta.dx / radius).clamp(-1.0, 1.0);
    final ny = (delta.dy / radius).clamp(-1.0, 1.0);
    final mag = math.sqrt(nx * nx + ny * ny);
    switch (mode) {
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
  }

  void _resetStick(String id, VirtualStickMode mode) {
    setState(() => _stickOffsets.remove(id));
    switch (mode) {
      case Wasd8WayStickMode(
          :final upHid,
          :final downHid,
          :final leftHid,
          :final rightHid,
          :final sprintHid,
        ):
        widget.controller.sendKey(upHid, false);
        widget.controller.sendKey(downHid, false);
        widget.controller.sendKey(leftHid, false);
        widget.controller.sendKey(rightHid, false);
        if (sprintHid != null) {
          widget.controller.sendKey(sprintHid, false);
        }
      case AnalogGamepadStickMode(:final slotIndex):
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
}

class _DockActionButton extends StatelessWidget {
  const _DockActionButton({
    required this.icon,
    required this.label,
    required this.onTap,
    this.active = false,
  });

  final IconData icon;
  final String label;
  final VoidCallback onTap;
  final bool active;

  @override
  Widget build(BuildContext context) {
    final color = active ? const Color(0xFF3B82F6) : const Color(0xFFE2E8F0);
    return InkWell(
      onTap: onTap,
      borderRadius: BorderRadius.circular(10),
      child: Padding(
        padding: const EdgeInsets.symmetric(horizontal: 6, vertical: 8),
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: <Widget>[
            Icon(icon, size: 22, color: color),
            const SizedBox(height: 4),
            Text(
              label,
              textAlign: TextAlign.center,
              style: TextStyle(
                color: color,
                fontSize: 11,
                height: 1.2,
                fontWeight: active ? FontWeight.w600 : FontWeight.w400,
              ),
            ),
          ],
        ),
      ),
    );
  }
}

class _QuickSquareTile extends StatelessWidget {
  const _QuickSquareTile({
    required this.icon,
    required this.label,
    required this.onTap,
    this.active = false,
  });

  final IconData icon;
  final String label;
  final VoidCallback onTap;
  final bool active;

  @override
  Widget build(BuildContext context) {
    return InkWell(
      borderRadius: BorderRadius.circular(14),
      onTap: onTap,
      child: Container(
        width: 66,
        height: 66,
        decoration: BoxDecoration(
          color: active ? const Color(0xFF2577FF) : const Color(0x28FFFFFF),
          borderRadius: BorderRadius.circular(14),
        ),
        child: Column(
          mainAxisAlignment: MainAxisAlignment.center,
          children: <Widget>[
            Icon(icon, color: Colors.white, size: 23),
            const SizedBox(height: 5),
            Text(
              label,
              style: const TextStyle(
                color: Colors.white,
                fontSize: 11.5,
                fontWeight: FontWeight.w500,
              ),
            ),
          ],
        ),
      ),
    );
  }
}

class _ModeSegmentButton extends StatelessWidget {
  const _ModeSegmentButton({
    required this.label,
    required this.selected,
    required this.onTap,
  });

  final String label;
  final bool selected;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    return InkWell(
      onTap: onTap,
      child: Container(
        height: 48,
        alignment: Alignment.center,
        decoration: BoxDecoration(
          color: selected ? const Color(0xFF2577FF) : Colors.transparent,
        ),
        child: Column(
          mainAxisAlignment: MainAxisAlignment.center,
          children: <Widget>[
            Text(
              label,
              style: TextStyle(
                color: selected ? Colors.white : const Color(0xCCFFFFFF),
                fontSize: 14,
                fontWeight: selected ? FontWeight.w600 : FontWeight.w400,
              ),
            ),
            if (selected) ...<Widget>[
              const SizedBox(height: 3),
              Container(
                width: 14,
                height: 2.5,
                decoration: BoxDecoration(
                  color: Colors.white,
                  borderRadius: BorderRadius.circular(2),
                ),
              ),
            ],
          ],
        ),
      ),
    );
  }
}

class _DrawerNavItem extends StatelessWidget {
  const _DrawerNavItem({
    required this.icon,
    required this.title,
    required this.onTap,
    this.trailing,
  });

  final IconData icon;
  final String title;
  final VoidCallback onTap;
  final String? trailing;

  @override
  Widget build(BuildContext context) {
    return InkWell(
      onTap: onTap,
      child: Padding(
        padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 13),
        child: Row(
          children: <Widget>[
            Icon(icon, size: 20, color: const Color(0xE6FFFFFF)),
            const SizedBox(width: 12),
            Expanded(
              child: Text(
                title,
                style: const TextStyle(color: Colors.white, fontSize: 14.5),
              ),
            ),
            if (trailing != null) ...<Widget>[
              Text(
                trailing!,
                style: const TextStyle(color: Color(0x99FFFFFF), fontSize: 12),
              ),
              const SizedBox(width: 4),
            ],
            const Icon(Icons.chevron_right_rounded, size: 20, color: Color(0x99FFFFFF)),
          ],
        ),
      ),
    );
  }
}

class _DrawerChoiceChip extends StatelessWidget {
  const _DrawerChoiceChip({
    required this.label,
    required this.selected,
    required this.onTap,
  });

  final String label;
  final bool selected;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    return InkWell(
      borderRadius: BorderRadius.circular(10),
      onTap: onTap,
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 7),
        decoration: BoxDecoration(
          color: selected ? const Color(0xFF2577FF) : const Color(0x21FFFFFF),
          borderRadius: BorderRadius.circular(10),
        ),
        child: Text(
          label,
          style: TextStyle(
            color: selected ? Colors.white : const Color(0xCCFFFFFF),
            fontSize: 12.5,
            fontWeight: selected ? FontWeight.w600 : FontWeight.w400,
          ),
        ),
      ),
    );
  }
}

class _DrawerActionButton extends StatelessWidget {
  const _DrawerActionButton({
    required this.icon,
    required this.label,
    required this.onTap,
  });

  final IconData icon;
  final String label;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    return InkWell(
      borderRadius: BorderRadius.circular(12),
      onTap: onTap,
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 12),
        decoration: BoxDecoration(
          color: const Color(0x21FFFFFF),
          borderRadius: BorderRadius.circular(12),
        ),
        child: Row(
          children: <Widget>[
            Icon(icon, size: 19, color: Colors.white),
            const SizedBox(width: 10),
            Expanded(
              child: Text(
                label,
                style: const TextStyle(color: Colors.white, fontSize: 13.5),
              ),
            ),
          ],
        ),
      ),
    );
  }
}

class _KeyPill extends StatelessWidget {
  const _KeyPill({
    required this.label,
    required this.onTap,
    this.latched = false,
  });

  final String label;
  final VoidCallback onTap;
  final bool latched;

  @override
  Widget build(BuildContext context) {
    return Padding(
      padding: const EdgeInsets.only(right: 6),
      child: InkWell(
        borderRadius: BorderRadius.circular(8),
        onTap: onTap,
        child: Container(
          padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 6),
          decoration: BoxDecoration(
            color: latched ? const Color(0xFF2577FF) : const Color(0x26FFFFFF),
            borderRadius: BorderRadius.circular(8),
          ),
          child: Text(
            label,
            style: const TextStyle(
              color: Colors.white,
              fontSize: 12,
              fontWeight: FontWeight.w500,
            ),
          ),
        ),
      ),
    );
  }
}

class _VirtualMouseGlyphPainter extends CustomPainter {
  const _VirtualMouseGlyphPainter({required this.leftLocked});

  final bool leftLocked;

  @override
  void paint(Canvas canvas, Size size) {
    final rect = Rect.fromLTWH(2, 2, size.width - 4, size.height - 4);
    final rrect = RRect.fromRectAndRadius(rect, Radius.circular(size.width * 0.48));

    final bodyFill = Paint()..color = const Color(0xD8E2E8F0);
    canvas.drawRRect(rrect, bodyFill);

    if (leftLocked) {
      canvas.save();
      canvas.clipRRect(rrect);
      canvas.drawRect(
        Rect.fromLTWH(rect.left, rect.top, rect.width / 2, rect.height * 0.46),
        Paint()..color = const Color(0xFF2577FF),
      );
      canvas.restore();
    }

    final stroke = Paint()
      ..color = const Color(0xFF1E293B)
      ..style = PaintingStyle.stroke
      ..strokeWidth = 1.6;
    canvas.drawRRect(rrect, stroke);

    final midX = rect.center.dx;
    final splitY = rect.top + rect.height * 0.44;
    canvas.drawLine(Offset(rect.left + 1, splitY), Offset(rect.right - 1, splitY), stroke);
    canvas.drawLine(Offset(midX, rect.top + 1), Offset(midX, splitY), stroke);
  }

  @override
  bool shouldRepaint(covariant _VirtualMouseGlyphPainter oldDelegate) {
    return oldDelegate.leftLocked != leftLocked;
  }
}

/// High-contrast 120Hz local virtual mouse pointer arrow rendered in Android 「鼠标指针」 mode
/// with its exact click hotspot anchored at `(10, 10)` inside the `38x42` canvas.
class _VirtualCursorArrowPainter extends CustomPainter {
  const _VirtualCursorArrowPainter({
    required this.activePulse,
    required this.dragLocked,
  });

  final bool activePulse;
  final bool dragLocked;

  @override
  void paint(Canvas canvas, Size size) {
    const Offset tip = Offset(10.0, 10.0);

    if (activePulse) {
      final ringPaint = Paint()
        ..color = dragLocked ? const Color(0x662577FF) : const Color(0x553B82F6)
        ..style = PaintingStyle.fill;
      canvas.drawCircle(tip, dragLocked ? 9.5 : 8.0, ringPaint);
      final ringStroke = Paint()
        ..color = const Color(0xE62577FF)
        ..style = PaintingStyle.stroke
        ..strokeWidth = 1.4;
      canvas.drawCircle(tip, dragLocked ? 9.5 : 8.0, ringStroke);
    }

    final Path arrow = Path()
      ..moveTo(tip.dx, tip.dy)
      ..lineTo(tip.dx, tip.dy + 21.0)
      ..lineTo(tip.dx + 5.6, tip.dy + 16.0)
      ..lineTo(tip.dx + 9.4, tip.dy + 24.0)
      ..lineTo(tip.dx + 12.6, tip.dy + 22.5)
      ..lineTo(tip.dx + 8.8, tip.dy + 14.7)
      ..lineTo(tip.dx + 15.6, tip.dy + 14.7)
      ..close();

    // Soft drop shadow for high visibility on both bright white pages and dark games.
    canvas.drawPath(
      arrow.shift(const Offset(1.0, 1.5)),
      Paint()
        ..color = const Color(0x66000000)
        ..style = PaintingStyle.fill,
    );

    canvas.drawPath(
      arrow,
      Paint()
        ..color = dragLocked ? const Color(0xFFDBEAFE) : Colors.white
        ..style = PaintingStyle.fill,
    );

    canvas.drawPath(
      arrow,
      Paint()
        ..color = dragLocked ? const Color(0xFF1D4ED8) : const Color(0xFF0F172A)
        ..style = PaintingStyle.stroke
        ..strokeWidth = 1.65
        ..strokeJoin = StrokeJoin.round,
    );
  }

  @override
  bool shouldRepaint(covariant _VirtualCursorArrowPainter oldDelegate) {
    return oldDelegate.activePulse != activePulse || oldDelegate.dragLocked != dragLocked;
  }
}
