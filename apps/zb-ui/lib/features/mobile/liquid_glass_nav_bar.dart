import 'dart:async';
import 'dart:math' as math;
import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter/physics.dart';
import 'package:flutter/services.dart';

/// Navigation item descriptor for [LiquidGlassNavBar].
class LiquidGlassNavItem {
  const LiquidGlassNavItem({
    required this.icon,
    required this.selectedIcon,
    required this.label,
    this.showBadge = false,
  });

  final IconData icon;
  final IconData selectedIcon;
  final String label;
  final bool showBadge;
}

/// Interactive CoolApk / iOS 26 style Liquid Glass floating bottom navigation bar.
///
/// Key optical & tactile properties:
/// - Translucent frosted floating glass dock (`BackdropFilter` + subtle specular rim).
/// - Press-and-hold (long press) or horizontal swipe lifts a crystal-clear magnifying
///   glass droplet (`1.0 -> 1.18x`) that smoothly tracks the finger across all tabs with
///   velocity-driven liquid stretch/squish, spring settle physics, and selection haptics.
/// - Magnifies the underlying icons & labels directly inside the moving glass lens,
///   framed by a custom GLSL `FragmentShader` (`assets/shaders/liquid_glass.frag`)
///   rendering Fresnel specular arcs & prismatic cyan/mint/gold/violet chromatic dispersion
///   (with a pure-Canvas prismatic fallback when shaders are unavailable).
/// - Preserves strict single-selection mutual exclusion (only one glass droplet exists).
class LiquidGlassNavBar extends StatefulWidget {
  const LiquidGlassNavBar({
    super.key,
    required this.items,
    required this.selectedIndex,
    required this.onSelected,
    this.height = 64,
    this.borderRadius = 34,
    this.accentColor = const Color(0xFF1677FF),
    this.unselectedColor = const Color(0xFF334155),
  });

  final List<LiquidGlassNavItem> items;
  final int selectedIndex;
  final ValueChanged<int> onSelected;
  final double height;
  final double borderRadius;
  final Color accentColor;
  final Color unselectedColor;

  @override
  State<LiquidGlassNavBar> createState() => _LiquidGlassNavBarState();
}

class _LiquidGlassNavBarState extends State<LiquidGlassNavBar>
    with TickerProviderStateMixin {
  static ui.FragmentProgram? _cachedProgram;
  static bool _programLoadAttempted = false;

  late final AnimationController _posController;
  late final AnimationController _liftController;
  late final AnimationController _velocityController;

  ui.FragmentProgram? _program;
  bool _isDragging = false;
  int _lastHapticIndex = 0;
  double _dragVelocity = 0.0; // normalized -1.0 .. 1.0
  double _lastDragLocalDx = 0.0;
  double _dockInnerWidth = 1.0;

  static const SpringDescription _slideSpring = SpringDescription(
    mass: 0.9,
    stiffness: 340.0,
    damping: 24.0,
  );

  int get _clampedSelectedIndex {
    if (widget.items.isEmpty) return 0;
    return widget.selectedIndex.clamp(0, widget.items.length - 1);
  }

  @override
  void initState() {
    super.initState();
    final initIdx = _clampedSelectedIndex;
    _lastHapticIndex = initIdx;
    _posController = AnimationController.unbounded(
      vsync: this,
      value: initIdx.toDouble(),
    );
    _liftController = AnimationController(
      vsync: this,
      duration: const Duration(milliseconds: 220),
      reverseDuration: const Duration(milliseconds: 260),
    );
    _velocityController = AnimationController.unbounded(
      vsync: this,
      value: 0.0,
    );
    _ensureShaderLoaded();
  }

  Future<void> _ensureShaderLoaded() async {
    if (_cachedProgram != null) {
      if (mounted) setState(() => _program = _cachedProgram);
      return;
    }
    if (_programLoadAttempted) return;
    _programLoadAttempted = true;
    try {
      final prog = await ui.FragmentProgram.fromAsset('assets/shaders/liquid_glass.frag');
      _cachedProgram = prog;
      if (mounted) {
        setState(() => _program = prog);
      }
    } on Object {
      // Fallback prismatic Canvas painter handles rendering cleanly without runtime errors.
    }
  }

  @override
  void didUpdateWidget(covariant LiquidGlassNavBar oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (!_isDragging && oldWidget.selectedIndex != widget.selectedIndex) {
      _animateToIndex(_clampedSelectedIndex);
    }
    if (widget.items.isNotEmpty && _posController.value > widget.items.length - 1) {
      _posController.value = (widget.items.length - 1).toDouble();
    }
  }

  @override
  void dispose() {
    _posController.dispose();
    _liftController.dispose();
    _velocityController.dispose();
    super.dispose();
  }

  void _animateToIndex(int targetIndex, {double velocityTabsPerSec = 0.0}) {
    final target = targetIndex.toDouble();
    final sim = SpringSimulation(
      _slideSpring,
      _posController.value,
      target,
      velocityTabsPerSec.clamp(-10.0, 10.0),
    );
    unawaited(_posController.animateWith(sim));
    _decayVelocity();
  }

  void _decayVelocity() {
    _dragVelocity = 0.0;
    final sim = SpringSimulation(
      const SpringDescription(mass: 1.0, stiffness: 260.0, damping: 18.0),
      _velocityController.value,
      0.0,
      0.0,
    );
    unawaited(_velocityController.animateWith(sim));
  }

  double _dxToFloatIndex(double localDx) {
    final count = widget.items.length;
    if (count <= 1 || _dockInnerWidth <= 1.0) return 0.0;
    final itemW = _dockInnerWidth / count;
    // Allow subtle rubber-band overscroll (0.18 tab) at outer edges, matching CoolApk feel.
    final raw = (localDx - itemW * 0.5) / itemW;
    final maxIdx = (count - 1).toDouble();
    if (raw < 0.0) {
      return raw * 0.25;
    }
    if (raw > maxIdx) {
      return maxIdx + (raw - maxIdx) * 0.25;
    }
    return raw;
  }

  void _beginInteractiveDrag(double localDx) {
    if (widget.items.isEmpty) return;
    _isDragging = true;
    _lastDragLocalDx = localDx;
    _posController.stop();
    _velocityController.stop();
    final target = _dxToFloatIndex(localDx);
    _posController.value = target;
    final idx = target.round().clamp(0, widget.items.length - 1);
    _lastHapticIndex = idx;
    unawaited(HapticFeedback.lightImpact());
    unawaited(_liftController.animateTo(1.0, curve: Curves.easeOutBack));
  }

  void _updateInteractiveDrag(double localDx, {double? explicitDeltaDx}) {
    if (!_isDragging || widget.items.isEmpty) return;
    final deltaDx = explicitDeltaDx ?? (localDx - _lastDragLocalDx);
    _lastDragLocalDx = localDx;
    final nextPos = _dxToFloatIndex(localDx);
    _posController.value = nextPos;
    final itemW = (_dockInnerWidth / widget.items.length).clamp(24.0, 400.0);
    final instantNormVel = (deltaDx / itemW * 6.5).clamp(-1.0, 1.0);
    _dragVelocity = _dragVelocity * 0.55 + instantNormVel * 0.45;
    _velocityController.value = _dragVelocity;

    final nearest = nextPos.round().clamp(0, widget.items.length - 1);
    if (nearest != _lastHapticIndex) {
      _lastHapticIndex = nearest;
      unawaited(HapticFeedback.selectionClick());
    }
  }

  void _endInteractiveDrag({double pxPerSec = 0.0}) {
    if (!_isDragging || widget.items.isEmpty) return;
    _isDragging = false;
    final count = widget.items.length;
    final itemW = (_dockInnerWidth / count).clamp(24.0, 400.0);
    final tabsPerSec = pxPerSec / itemW;
    // Project slightly along flick direction so quick flicks advance cleanly.
    final projected = _posController.value + (tabsPerSec * 0.06).clamp(-0.45, 0.45);
    final targetIdx = projected.round().clamp(0, count - 1);

    unawaited(_liftController.animateTo(0.0, curve: Curves.easeOutCubic));
    _animateToIndex(targetIdx, velocityTabsPerSec: tabsPerSec);

    if (targetIdx != _clampedSelectedIndex) {
      unawaited(HapticFeedback.selectionClick());
      widget.onSelected(targetIdx);
    }
  }

  void _handleTapAt(double localDx) {
    if (widget.items.isEmpty) return;
    final count = widget.items.length;
    final itemW = (_dockInnerWidth / count).clamp(1.0, 1000.0);
    final idx = (localDx / itemW).floor().clamp(0, count - 1);
    unawaited(HapticFeedback.selectionClick());
    // Trigger a brief subtle glass swell pulse even on taps.
    unawaited(
      _liftController.animateTo(0.45, duration: const Duration(milliseconds: 110)).then((_) {
        if (mounted && !_isDragging) {
          unawaited(_liftController.animateTo(0.0, curve: Curves.easeOutCubic));
        }
      }),
    );
    _animateToIndex(idx);
    if (idx != _clampedSelectedIndex) {
      widget.onSelected(idx);
    }
  }

  @override
  Widget build(BuildContext context) {
    if (widget.items.isEmpty) {
      return const SizedBox.shrink();
    }
    const dockPadding = 5.0;
    final rawInner = widget.borderRadius - 5.0;
    final innerRadius = rawInner < 14.0
        ? (widget.borderRadius < 14.0 ? widget.borderRadius : 14.0)
        : rawInner;

    return MediaQuery.withClampedTextScaling(
      minScaleFactor: 0.85,
      maxScaleFactor: 1.12,
      child: LayoutBuilder(
        builder: (BuildContext context, BoxConstraints constraints) {
          final totalW = constraints.maxWidth.isFinite ? constraints.maxWidth : 320.0;
          final innerW = math.max(1.0, totalW - dockPadding * 2);
          _dockInnerWidth = innerW;
          final itemWidth = innerW / widget.items.length;
          final innerHeight = math.max(36.0, widget.height - dockPadding * 2);

          return GestureDetector(
            behavior: HitTestBehavior.opaque,
            onTapUp: (TapUpDetails details) {
              _handleTapAt(details.localPosition.dx - dockPadding);
            },
            onLongPressStart: (LongPressStartDetails details) {
              _beginInteractiveDrag(details.localPosition.dx - dockPadding);
            },
            onLongPressMoveUpdate: (LongPressMoveUpdateDetails details) {
              _updateInteractiveDrag(details.localPosition.dx - dockPadding);
            },
            onLongPressEnd: (LongPressEndDetails details) {
              _endInteractiveDrag(pxPerSec: details.velocity.pixelsPerSecond.dx);
            },
            onHorizontalDragStart: (DragStartDetails details) {
              _beginInteractiveDrag(details.localPosition.dx - dockPadding);
            },
            onHorizontalDragUpdate: (DragUpdateDetails details) {
              _updateInteractiveDrag(
                details.localPosition.dx - dockPadding,
                explicitDeltaDx: details.delta.dx,
              );
            },
            onHorizontalDragEnd: (DragEndDetails details) {
              _endInteractiveDrag(pxPerSec: details.velocity.pixelsPerSecond.dx);
            },
            onHorizontalDragCancel: () => _endInteractiveDrag(),
            child: AnimatedBuilder(
              animation: Listenable.merge(<Listenable>[
                _posController,
                _liftController,
                _velocityController,
              ]),
              builder: (BuildContext context, Widget? child) {
                final pos = _posController.value;
                final lift = _liftController.value.clamp(0.0, 1.25);
                final vel = _velocityController.value.clamp(-1.0, 1.0);
                final speed = vel.abs();

                // Active visual index follows the glass droplet live while dragging.
                final activeVisualIdx = pos.round().clamp(0, widget.items.length - 1);

                // CoolApk-style magnifying glass droplet geometry:
                // swells smoothly on press/drag (overflowing dock slightly) and stretches
                // horizontally with swipe velocity before springing back.
                final stretchX = 1.0 + lift * 0.14 + speed * 0.12;
                final stretchY = 1.0 + lift * 0.24 - speed * 0.06;
                final dropletW = itemWidth * stretchX;
                final dropletH = innerHeight * stretchY;
                final dropletCenterX = dockPadding + (pos + 0.5) * itemWidth;
                final dropletLeft = dropletCenterX - dropletW * 0.5;
                final dropletTop = (widget.height - dropletH) * 0.5;
                final dropletRadius = math.min(dropletH * 0.5, innerRadius + lift * 6.0);

                // Optical magnification factor inside the glass lens (1.0 resting -> 1.18 dragged)
                final lensMag = 1.0 + lift * 0.18;

                return SizedBox(
                  height: widget.height,
                  child: Stack(
                    clipBehavior: Clip.none,
                    children: <Widget>[
                      // 1. Translucent Frosted Floating Dock Base
                      Positioned.fill(
                        child: DecoratedBox(
                          decoration: BoxDecoration(
                            borderRadius: BorderRadius.circular(widget.borderRadius),
                            boxShadow: <BoxShadow>[
                              BoxShadow(
                                color: const Color(0xFF0F172A).withValues(alpha: 0.10),
                                blurRadius: 28,
                                spreadRadius: -2,
                                offset: const Offset(0, 10),
                              ),
                              BoxShadow(
                                color: widget.accentColor.withValues(alpha: 0.06),
                                blurRadius: 12,
                                offset: const Offset(0, 2),
                              ),
                            ],
                          ),
                          child: ClipRRect(
                            borderRadius: BorderRadius.circular(widget.borderRadius),
                            child: BackdropFilter(
                              filter: ui.ImageFilter.blur(sigmaX: 20, sigmaY: 20),
                              child: CustomPaint(
                                foregroundPainter: _LiquidGlassDockRimPainter(
                                  radius: widget.borderRadius,
                                ),
                                child: DecoratedBox(
                                  decoration: BoxDecoration(
                                    borderRadius: BorderRadius.circular(widget.borderRadius),
                                    gradient: LinearGradient(
                                      begin: Alignment.topCenter,
                                      end: Alignment.bottomCenter,
                                      colors: <Color>[
                                        Colors.white.withValues(alpha: 0.78),
                                        const Color(0xFFF8FAFF).withValues(alpha: 0.64),
                                        const Color(0xFFEEF4FC).withValues(alpha: 0.72),
                                      ],
                                      stops: const <double>[0.0, 0.52, 1.0],
                                    ),
                                  ),
                                ),
                              ),
                            ),
                          ),
                        ),
                      ),

                      // 2. Resting subtle pill backing (fades out cleanly as the crystal lens lifts)
                      if (lift < 0.85)
                        Positioned(
                          left: dockPadding + pos.clamp(0.0, (widget.items.length - 1).toDouble()) * itemWidth,
                          top: dockPadding,
                          width: itemWidth,
                          height: innerHeight,
                          child: IgnorePointer(
                            child: Opacity(
                              opacity: (1.0 - lift * 1.15).clamp(0.0, 1.0),
                              child: DecoratedBox(
                                decoration: BoxDecoration(
                                  borderRadius: BorderRadius.circular(innerRadius),
                                  gradient: LinearGradient(
                                    begin: Alignment.topLeft,
                                    end: Alignment.bottomRight,
                                    colors: <Color>[
                                      widget.accentColor.withValues(alpha: 0.14),
                                      widget.accentColor.withValues(alpha: 0.08),
                                    ],
                                  ),
                                  border: Border.all(
                                    color: Colors.white.withValues(alpha: 0.85),
                                    width: 0.9,
                                  ),
                                ),
                              ),
                            ),
                          ),
                        ),

                      // 3. Base Tab Row (cleanly rendered over frosted dock)
                      Positioned(
                        left: dockPadding,
                        right: dockPadding,
                        top: dockPadding,
                        bottom: dockPadding,
                        child: _buildTabRow(
                          activeVisualIdx: activeVisualIdx,
                          inLens: false,
                        ),
                      ),

                      // 4. Interactive Magnifying Liquid Glass Droplet (CoolApk lens + chromatic rim)
                      if (lift > 0.01)
                        Positioned(
                          left: dropletLeft,
                          top: dropletTop,
                          width: dropletW,
                          height: dropletH,
                          child: IgnorePointer(
                            child: DecoratedBox(
                              decoration: BoxDecoration(
                                borderRadius: BorderRadius.circular(dropletRadius),
                                boxShadow: <BoxShadow>[
                                  BoxShadow(
                                    color: const Color(0xFF0F172A).withValues(alpha: 0.16 * lift.clamp(0.0, 1.0)),
                                    blurRadius: 18 * lift + 6,
                                    spreadRadius: -1,
                                    offset: Offset(vel * 3.0, 6 * lift + 2),
                                  ),
                                  BoxShadow(
                                    color: widget.accentColor.withValues(alpha: 0.18 * lift.clamp(0.0, 1.0)),
                                    blurRadius: 14,
                                    offset: const Offset(0, 2),
                                  ),
                                ],
                              ),
                              child: ClipRRect(
                                borderRadius: BorderRadius.circular(dropletRadius),
                                child: Stack(
                                  children: <Widget>[
                                    // Subtle refractive backdrop blur inside the droplet
                                    Positioned.fill(
                                      child: BackdropFilter(
                                        filter: ui.ImageFilter.blur(
                                          sigmaX: 2.5 + lift * 2.0,
                                          sigmaY: 2.5 + lift * 2.0,
                                        ),
                                        child: ColoredBox(
                                          color: Colors.white.withValues(alpha: 0.18),
                                        ),
                                      ),
                                    ),
                                    // Magnified copy of the underlying tab row aligned to the droplet's center
                                    Positioned(
                                      left: dockPadding - dropletLeft,
                                      top: dockPadding - dropletTop,
                                      width: innerW,
                                      height: innerHeight,
                                      child: Transform(
                                        alignment: Alignment(
                                          ((dropletCenterX - dockPadding) / innerW) * 2.0 - 1.0,
                                          0.0,
                                        ),
                                        transform: Matrix4.diagonal3Values(lensMag, lensMag, 1.0),
                                        child: _buildTabRow(
                                          activeVisualIdx: activeVisualIdx,
                                          inLens: true,
                                        ),
                                      ),
                                    ),
                                    // GLSL Fresnel + chromatic dispersion rainbow rim overlay
                                    Positioned.fill(
                                      child: CustomPaint(
                                        painter: _LiquidGlassDropletOpticalPainter(
                                          program: _program,
                                          lift: lift.clamp(0.0, 1.0),
                                          velocity: vel,
                                          radius: dropletRadius,
                                          accentColor: widget.accentColor,
                                        ),
                                      ),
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
            ),
          );
        },
      ),
    );
  }

  Widget _buildTabRow({
    required int activeVisualIdx,
    required bool inLens,
  }) {
    return Row(
      children: <Widget>[
        for (int i = 0; i < widget.items.length; i++)
          Expanded(
            child: _LiquidGlassTabItem(
              item: widget.items[i],
              active: i == activeVisualIdx,
              inLens: inLens,
              accentColor: widget.accentColor,
              unselectedColor: widget.unselectedColor,
            ),
          ),
      ],
    );
  }
}

class _LiquidGlassTabItem extends StatelessWidget {
  const _LiquidGlassTabItem({
    required this.item,
    required this.active,
    required this.inLens,
    required this.accentColor,
    required this.unselectedColor,
  });

  final LiquidGlassNavItem item;
  final bool active;
  final bool inLens;
  final Color accentColor;
  final Color unselectedColor;

  @override
  Widget build(BuildContext context) {
    final fgColor = (active || inLens) ? accentColor : unselectedColor;
    return Semantics(
      button: !inLens,
      selected: active,
      excludeSemantics: inLens,
      label: item.label,
      child: Padding(
        padding: const EdgeInsets.symmetric(horizontal: 4),
        child: Column(
          mainAxisAlignment: MainAxisAlignment.center,
          children: <Widget>[
            Stack(
              clipBehavior: Clip.none,
              children: <Widget>[
                Icon(
                  (active || inLens) ? item.selectedIcon : item.icon,
                  size: 21,
                  color: fgColor,
                ),
                if (item.showBadge)
                  Positioned(
                    right: -4,
                    top: -2,
                    child: Container(
                      width: 7,
                      height: 7,
                      decoration: const BoxDecoration(
                        color: Color(0xFFEF4444),
                        shape: BoxShape.circle,
                      ),
                    ),
                  ),
              ],
            ),
            const SizedBox(height: 2),
            Text(
              item.label,
              maxLines: 1,
              softWrap: false,
              overflow: TextOverflow.ellipsis,
              style: TextStyle(
                fontSize: 10.5,
                height: 1.15,
                fontWeight: (active || inLens) ? FontWeight.w700 : FontWeight.w500,
                color: fgColor,
              ),
            ),
          ],
        ),
      ),
    );
  }
}

/// Paints the optical Fresnel + prismatic chromatic-dispersion glass droplet using
/// our GLSL `FragmentShader` (`assets/shaders/liquid_glass.frag`), with a rich
/// multi-layer Canvas prismatic fallback if the shader program is unavailable.
class _LiquidGlassDropletOpticalPainter extends CustomPainter {
  const _LiquidGlassDropletOpticalPainter({
    required this.program,
    required this.lift,
    required this.velocity,
    required this.radius,
    required this.accentColor,
  });

  final ui.FragmentProgram? program;
  final double lift;
  final double velocity;
  final double radius;
  final Color accentColor;

  @override
  void paint(Canvas canvas, Size size) {
    final rect = Offset.zero & size;
    final prog = program;
    if (prog != null) {
      final shader = prog.fragmentShader();
      shader
        ..setFloat(0, size.width)
        ..setFloat(1, size.height)
        ..setFloat(2, lift)
        ..setFloat(3, velocity)
        ..setFloat(4, radius)
        ..setFloat(5, accentColor.r)
        ..setFloat(6, accentColor.g)
        ..setFloat(7, accentColor.b);
      canvas.drawRect(rect, Paint()..shader = shader);
      return;
    }

    // Pure-Canvas prismatic chromatic dispersion + specular glass fallback.
    final rrect = RRect.fromRectAndRadius(rect.deflate(1.0), Radius.circular(radius));
    final prismPaint = Paint()
      ..style = PaintingStyle.stroke
      ..strokeWidth = 3.2
      ..shader = SweepGradient(
        colors: <Color>[
          const Color(0xFF38BDF8).withValues(alpha: 0.72 * lift),
          const Color(0xFF34D399).withValues(alpha: 0.65 * lift),
          const Color(0xFFFBBF24).withValues(alpha: 0.58 * lift),
          const Color(0xFFA78BFA).withValues(alpha: 0.65 * lift),
          const Color(0xFF38BDF8).withValues(alpha: 0.72 * lift),
        ],
      ).createShader(rect);
    canvas.drawRRect(rrect, prismPaint);

    final crispRim = Paint()
      ..style = PaintingStyle.stroke
      ..strokeWidth = 1.2
      ..color = Colors.white.withValues(alpha: 0.85 * lift);
    canvas.drawRRect(RRect.fromRectAndRadius(rect.deflate(0.6), Radius.circular(radius)), crispRim);
  }

  @override
  bool shouldRepaint(covariant _LiquidGlassDropletOpticalPainter oldDelegate) {
    return oldDelegate.program != program ||
        oldDelegate.lift != lift ||
        oldDelegate.velocity != velocity ||
        oldDelegate.radius != radius ||
        oldDelegate.accentColor != accentColor;
  }
}

/// Paints a crisp 1px specular refraction rim around the outer floating glass dock.
class _LiquidGlassDockRimPainter extends CustomPainter {
  const _LiquidGlassDockRimPainter({required this.radius});

  final double radius;

  @override
  void paint(Canvas canvas, Size size) {
    final rect = Offset.zero & size;
    final rrect = RRect.fromRectAndRadius(
      rect.deflate(0.5),
      Radius.circular(radius),
    );
    final rimPaint = Paint()
      ..style = PaintingStyle.stroke
      ..strokeWidth = 1.0
      ..shader = const LinearGradient(
        begin: Alignment.topCenter,
        end: Alignment.bottomCenter,
        colors: <Color>[
          Color(0xF5FFFFFF),
          Color(0x70CBD5E1),
          Color(0xA6FFFFFF),
        ],
        stops: <double>[0.0, 0.55, 1.0],
      ).createShader(rect);
    canvas.drawRRect(rrect, rimPaint);
  }

  @override
  bool shouldRepaint(covariant _LiquidGlassDockRimPainter oldDelegate) {
    return oldDelegate.radius != radius;
  }
}
