import 'dart:io' show Platform;
import 'dart:math' as math;

import 'package:flutter/material.dart';

import '../../core/ffi_bridge.dart';
import '../../core/hud_models.dart';
import '../../core/session_controller.dart';

/// Transparent (`alpha = 0`) streaming overlay placed above the native zero-copy GPU video
/// host (`DirectComposition` / `CAMetalLayer` / Android `SurfaceView`).
///
/// Renders:
/// 1. Top floating capsule real-time link topology badge (`LAN 直连` / `IPv6 P2P` / `NAT 打洞 P2P` /
///    `Relay 兜底`) + RTT / pipeline latency / FPS / bitrate / loss metrics.
/// 2. Collapsible quick action bar (FPS pointer lock, privacy screen, virtual monitor indicator,
///    SAS `Ctrl+Alt+Del`, key release flush, transfer panel, HUD editor, disconnect).
/// 3. Mobile/Android programmable virtual game HUD & dual-mode touch interaction layer.
class ViewerOverlayPage extends StatefulWidget {
  const ViewerOverlayPage({
    super.key,
    required this.controller,
    required this.onOpenHudEditor,
    required this.onOpenTransferPanel,
    required this.onOpenSettings,
    required this.onDisconnected,
  });

  final SessionController controller;
  final VoidCallback onOpenHudEditor;
  final VoidCallback onOpenTransferPanel;
  final VoidCallback onOpenSettings;
  final VoidCallback onDisconnected;

  @override
  State<ViewerOverlayPage> createState() => _ViewerOverlayPageState();
}

class _ViewerOverlayPageState extends State<ViewerOverlayPage> {
  bool _toolbarExpanded = false;
  final Map<int, Offset> _activePointers = <int, Offset>{};
  final Map<String, Offset> _stickOffsets = <String, Offset>{};
  final Map<String, Offset> _lookPadLastPos = <String, Offset>{};
  final Map<String, Offset> _buttonDragPrev = <String, Offset>{};
  final Map<String, bool> _skillCancelled = <String, bool>{};
  final Set<String> _pressedControlIds = <String>{};
  final Set<String> _toggledControlIds = <String>{};

  @override
  void dispose() {
    _activePointers.clear();
    _stickOffsets.clear();
    _lookPadLastPos.clear();
    _buttonDragPrev.clear();
    _skillCancelled.clear();
    _pressedControlIds.clear();
    _toggledControlIds.clear();
    super.dispose();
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

  void _handleBackgroundPointerDown(PointerDownEvent ev, Size viewport) {
    _activePointers[ev.pointer] = ev.localPosition;
    if (widget.controller.touchMode == TouchInteractionMode.directTouch) {
      final (nx, ny) = _toNormCoords(ev.localPosition, viewport);
      widget.controller.sendMouseAbs(nx, ny);
      widget.controller.sendMouseButton(HudMouseButton.left, true);
    }
  }

  void _handleBackgroundPointerMove(PointerMoveEvent ev, Size viewport) {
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
    }
  }

  void _handleBackgroundPointerUp(PointerUpEvent ev) {
    _activePointers.remove(ev.pointer);
    if (widget.controller.touchMode == TouchInteractionMode.directTouch) {
      widget.controller.sendMouseButton(HudMouseButton.left, false);
    }
  }

  void _handleBackgroundPointerCancel(PointerCancelEvent ev) {
    _activePointers.remove(ev.pointer);
    widget.controller.releaseAllKeys();
  }

  (int, int) _toNormCoords(Offset pos, Size viewport) {
    final w = math.max(1.0, viewport.width);
    final h = math.max(1.0, viewport.height);
    final nx = ((pos.dx / w).clamp(0.0, 1.0) * 1000000.0).round();
    final ny = ((pos.dy / h).clamp(0.0, 1.0) * 1000000.0).round();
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
        final metrics = widget.controller.metrics;
        final profile = widget.controller.activeHudProfile;

        return Scaffold(
          // MANDATORY: alpha = 0 transparent surface exposing native GPU video layer underneath.
          backgroundColor: Colors.transparent,
          body: LayoutBuilder(
            builder: (BuildContext context, BoxConstraints constraints) {
              final viewport = Size(constraints.maxWidth, constraints.maxHeight);
              return Stack(
                fit: StackFit.expand,
                children: <Widget>[
                  // Transparent pointer capture layer for desktop / direct-touch / trackpad input.
                  Listener(
                    behavior: HitTestBehavior.translucent,
                    onPointerDown: (PointerDownEvent e) =>
                        _handleBackgroundPointerDown(e, viewport),
                    onPointerMove: (PointerMoveEvent e) =>
                        _handleBackgroundPointerMove(e, viewport),
                    onPointerUp: _handleBackgroundPointerUp,
                    onPointerCancel: _handleBackgroundPointerCancel,
                    child: const SizedBox.expand(),
                  ),

                  // Programmable Virtual Game HUD Layer (Android / optional desktop preview).
                  if (widget.controller.hudVisible)
                    ...profile.controls.map(
                      (HudControl ctrl) => _buildLiveHudControl(
                        ctrl,
                        viewport,
                        profile.globalOpacity,
                      ),
                    ),

                  // Top Floating Capsule: Real-Time Link Topology Badge & Quick Controls.
                  Positioned(
                    top: 12,
                    left: 12,
                    right: 12,
                    child: SafeArea(
                      child: Column(
                        mainAxisSize: MainAxisSize.min,
                        children: <Widget>[
                          _buildTopLinkBadgeCapsule(metrics),
                          if (_toolbarExpanded) ...<Widget>[
                            const SizedBox(height: 8),
                            _buildQuickControlToolbar(),
                          ],
                        ],
                      ),
                    ),
                  ),
                ],
              );
            },
          ),
        );
      },
    );
  }

  Widget _buildTopLinkBadgeCapsule(ZbSessionMetrics metrics) {
    final badgeColor = _badgeColor(metrics.linkBadge);
    final bitrateMbps = (metrics.bitrateKbps / 1000.0).toStringAsFixed(1);

    return Align(
      alignment: Alignment.topCenter,
      child: Material(
        color: const Color(0xB80F172A),
        shape: const StadiumBorder(
          side: BorderSide(color: Color(0x44FFFFFF)),
        ),
        child: InkWell(
          customBorder: const StadiumBorder(),
          onTap: () => setState(() => _toolbarExpanded = !_toolbarExpanded),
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
                        color: badgeColor,
                        shape: BoxShape.circle,
                        boxShadow: <BoxShadow>[
                          BoxShadow(color: badgeColor.withAlpha(160), blurRadius: 6),
                        ],
                      ),
                    ),
                    const SizedBox(width: 6),
                    Text(
                      metrics.linkBadge.label,
                      style: TextStyle(
                        color: badgeColor,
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

  Widget _buildQuickControlToolbar() {
    final ctrl = widget.controller;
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
              label: Text(ctrl.privacyScreenEnabled ? '隐私屏已开启 (5s 看门狗)' : '隐私屏'),
              onPressed: ctrl.togglePrivacyScreen,
            ),
            if (ctrl.streamConfig.useVirtualMonitor)
              const Chip(
                avatar: Icon(Icons.monitor, size: 16, color: Colors.cyanAccent),
                label: Text('IDD 虚拟屏'),
              ),
            ActionChip(
              avatar: const Icon(Icons.security, size: 16),
              label: const Text('Ctrl+Alt+Del'),
              onPressed: () => ctrl.sendShortcutCombo(<int>[
                HidKey.leftCtrl,
                HidKey.leftAlt,
                0x4C, // HID Delete
              ]),
            ),
            ActionChip(
              avatar: const Icon(Icons.keyboard_hide, size: 16),
              label: const Text('释放卡键'),
              onPressed: ctrl.releaseAllKeys,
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

                final nx = (clamped.dx / radiusPx).clamp(-1.0, 1.0);
                final ny = (clamped.dy / radiusPx).clamp(-1.0, 1.0);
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
