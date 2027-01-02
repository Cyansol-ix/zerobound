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

/// Interactive iOS 26 / CoolApk style Liquid Glass floating bottom navigation bar.
///
/// Key optical & tactile properties:
/// - Translucent frosted floating glass dock (`BackdropFilter` + subtle specular rim) so
///   scrolling cards and colors softly bleed through the glass bar.
/// - Always-alive refractive crystal glass droplet powered by Impeller's
///   `ui.ImageFilter.shader` (`assets/shaders/liquid_glass.frag`) which samples the real
///   backdrop (`sampler2D uTexture`) with Snell curved-bevel lens refraction, convex
///   magnification, and true 3-channel RGB chromatic dispersion (with a clean blur +
///   prismatic Canvas fallback when shader image filters are unavailable).
/// - Underdamped iOS 26 Q-弹 jelly spring physics:
///   - Press-down tactile squash (`_jellyController`),
///   - Elastic release swell & vertical/horizontal wobble (`damping: 10.5`),
///   - Bouncy underdamped horizontal glide with overshoot & velocity stretch (`damping: 14.0`),
///   - Full long-press and horizontal swipe drag across tabs with rubber-band edge resist
///     and crisp selection haptics.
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
  late final AnimationController _jellyController;

  ui.FragmentProgram? _program;
  bool _isDragging = false;
  int _lastHapticIndex = 0;
  double _dragVelocity = 0.0; // normalized -1.0 .. 1.0
  double _lastDragLocalDx = 0.0;
  double _dockInnerWidth = 1.0;

  // Underdamped iOS 26 Q-弹 spring curves (noticeable bouncy overshoot & jelly settle)
  static const SpringDescription _slideSpring = SpringDescription(
    mass: 1.0,
    stiffness: 380.0,
    damping: 14.0,
  );
  static const SpringDescription _liftSpring = SpringDescription(
    mass: 0.95,
    stiffness: 420.0,
    damping: 13.5,
  );
  static const SpringDescription _jellySpring = SpringDescription(
    mass: 0.85,
    stiffness: 520.0,
    damping: 10.5,
  );
  static const SpringDescription _velocityDecaySpring = SpringDescription(
    mass: 1.0,
    stiffness: 240.0,
    damping: 13.0,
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
    _liftController = AnimationController.unbounded(
      vsync: this,
      value: 0.0,
    );
    _velocityController = AnimationController.unbounded(
      vsync: this,
      value: 0.0,
    );
    _jellyController = AnimationController.unbounded(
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
      final nextIdx = _clampedSelectedIndex;
      final delta = nextIdx.toDouble() - _posController.value;
      _animateToIndex(nextIdx, velocityTabsPerSec: (delta * 2.4).clamp(-6.0, 6.0));
      _kickJelly(velocity: 5.5);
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
    _jellyController.dispose();
    super.dispose();
  }

  void _springLiftTo(double target, {double velocity = 0.0}) {
    final sim = SpringSimulation(
      _liftSpring,
      _liftController.value,
      target,
      velocity,
    );
    unawaited(_liftController.animateWith(sim));
  }

  void _kickJelly({double? from, double target = 0.0, double velocity = 0.0}) {
    final start = from ?? _jellyController.value;
    final sim = SpringSimulation(
      _jellySpring,
      start,
      target,
      velocity,
    );
    unawaited(_jellyController.animateWith(sim));
  }

  void _animateToIndex(int targetIndex, {double velocityTabsPerSec = 0.0}) {
    final target = targetIndex.toDouble();
    final delta = target - _posController.value;
    final sim = SpringSimulation(
      _slideSpring,
      _posController.value,
      target,
      velocityTabsPerSec.clamp(-12.0, 12.0),
    );
    unawaited(_posController.animateWith(sim));

    // Inject horizontal stretch impulse along travel direction so taps stretch like liquid!
    final travelImpulse = (delta.clamp(-2.0, 2.0) * 0.45 + velocityTabsPerSec * 0.08)
        .clamp(-1.0, 1.0);
    _dragVelocity = 0.0;
    final velSim = SpringSimulation(
      _velocityDecaySpring,
      travelImpulse,
      0.0,
      0.0,
    );
    unawaited(_velocityController.animateWith(velSim));
  }

  double _dxToFloatIndex(double localDx) {
    final count = widget.items.length;
    if (count <= 1 || _dockInnerWidth <= 1.0) return 0.0;
    final itemW = _dockInnerWidth / count;
    // Rubber-band overscroll at outer edges for authentic iOS / CoolApk elasticity.
    final raw = (localDx - itemW * 0.5) / itemW;
    final maxIdx = (count - 1).toDouble();
    if (raw < 0.0) {
      return raw * 0.28;
    }
    if (raw > maxIdx) {
      return maxIdx + (raw - maxIdx) * 0.28;
    }
    return raw;
  }

  void _handleTapDown(double localDx) {
    if (widget.items.isEmpty) return;
    // Tactile press-down squash & instant glass swell anticipation.
    _kickJelly(target: -0.26, velocity: -4.5);
    _springLiftTo(0.55, velocity: 4.5);
  }

  void _handleTapCancel() {
    if (!_isDragging) {
      _springLiftTo(0.0, velocity: -2.0);
      _kickJelly(target: 0.0, velocity: 4.0);
    }
  }

  void _beginInteractiveDrag(double localDx) {
    if (widget.items.isEmpty) return;
    _isDragging = true;
    _lastDragLocalDx = localDx;
    _posController.stop();
    _velocityController.stop();
    final target = _dxToFloatIndex(localDx);
    final sim = SpringSimulation(_slideSpring, _posController.value, target, 0.0);
    unawaited(_posController.animateWith(sim));
    final idx = target.round().clamp(0, widget.items.length - 1);
    _lastHapticIndex = idx;
    unawaited(HapticFeedback.lightImpact());
    // Lush Q-弹 pop into lifted magnifying glass droplet
    _springLiftTo(1.0, velocity: 6.0);
    _kickJelly(target: 0.0, velocity: 5.5);
  }

  void _updateInteractiveDrag(double localDx, {double? explicitDeltaDx}) {
    if (!_isDragging || widget.items.isEmpty) return;
    final deltaDx = explicitDeltaDx ?? (localDx - _lastDragLocalDx);
    _lastDragLocalDx = localDx;
    final nextPos = _dxToFloatIndex(localDx);
    _posController.stop();
    _posController.value = nextPos;
    final itemW = (_dockInnerWidth / widget.items.length).clamp(24.0, 400.0);
    final instantNormVel = (deltaDx / itemW * 7.5).clamp(-1.0, 1.0);
    _dragVelocity = _dragVelocity * 0.52 + instantNormVel * 0.48;
    _velocityController.value = _dragVelocity;

    final nearest = nextPos.round().clamp(0, widget.items.length - 1);
    if (nearest != _lastHapticIndex) {
      _lastHapticIndex = nearest;
      unawaited(HapticFeedback.selectionClick());
      // Subtle jelly ripple each time the droplet glides over a new tab!
      _kickJelly(target: 0.0, velocity: 3.2);
    }
  }

  void _endInteractiveDrag({double pxPerSec = 0.0}) {
    if (!_isDragging || widget.items.isEmpty) return;
    _isDragging = false;
    final count = widget.items.length;
    final itemW = (_dockInnerWidth / count).clamp(24.0, 400.0);
    final tabsPerSec = pxPerSec / itemW;
    // Project slightly along flick direction so quick flicks advance cleanly.
    final projected = _posController.value + (tabsPerSec * 0.065).clamp(-0.48, 0.48);
    final targetIdx = projected.round().clamp(0, count - 1);

    _springLiftTo(0.0, velocity: -3.0);
    _kickJelly(target: 0.0, velocity: -6.2);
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
    final travel = idx.toDouble() - _posController.value;
    unawaited(HapticFeedback.selectionClick());

    // Authentic iOS 26 Q-弹 pop: elastic upward swell + bouncy settle!
    _springLiftTo(0.0, velocity: 7.5);
    _kickJelly(target: 0.0, velocity: 6.8);
    _animateToIndex(idx, velocityTabsPerSec: (travel * 2.8).clamp(-7.5, 7.5));
    if (idx != _clampedSelectedIndex) {
      widget.onSelected(idx);
    }
  }

  ui.ImageFilter _buildDropletBackdropFilter({
    required double lift,
    required double velocity,
    required double radiusRatio,
  }) {
    final prog = _program;
    if (prog != null && ui.ImageFilter.isShaderFilterSupported) {
      final shader = prog.fragmentShader();
      // Indices 0..1 (uSize) and sampler 0 (uTexture) are auto-populated by Impeller.
      shader
        ..setFloat(2, lift.clamp(0.0, 1.25))
        ..setFloat(3, velocity.clamp(-1.0, 1.0))
        ..setFloat(4, radiusRatio.clamp(0.08, 0.5))
        ..setFloat(5, widget.accentColor.r)
        ..setFloat(6, widget.accentColor.g)
        ..setFloat(7, widget.accentColor.b);
      return ui.ImageFilter.shader(shader);
    }
    final sigma = 1.8 + lift.clamp(0.0, 1.0) * 2.4;
    return ui.ImageFilter.blur(sigmaX: sigma, sigmaY: sigma);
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
    final bool useRealShaderRefraction =
        _program != null && ui.ImageFilter.isShaderFilterSupported;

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
            onTapDown: (TapDownDetails details) {
              _handleTapDown(details.localPosition.dx - dockPadding);
            },
            onTapCancel: _handleTapCancel,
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
                _jellyController,
              ]),
              builder: (BuildContext context, Widget? child) {
                final pos = _posController.value;
                final rawLift = _liftController.value;
                final lift = rawLift.clamp(-0.08, 1.35);
                final liftPos = lift.clamp(0.0, 1.25);
                final vel = _velocityController.value.clamp(-1.0, 1.0);
                final speed = vel.abs();
                final jelly = _jellyController.value.clamp(-0.45, 0.45);

                // Active visual index follows the glass droplet live while gliding/dragging.
                final activeVisualIdx = pos.round().clamp(0, widget.items.length - 1);

                // Authentic iOS 26 Q-弹 volume-preserving squash-and-stretch geometry:
                // - Negative jelly (press down) widens X and flattens Y;
                // - Positive jelly (release bounce) swells Y and tightens X;
                // - Horizontal swipe velocity stretches X and slims Y like liquid mercury;
                // - Lift swells the crystal droplet beyond the dock edges!
                final stretchX =
                    (1.0 + liftPos * 0.16 + speed * 0.17 - jelly * 0.16).clamp(0.84, 1.42);
                final stretchY =
                    (1.0 + liftPos * 0.28 - speed * 0.09 + jelly * 0.22).clamp(0.80, 1.46);
                final dropletW = itemWidth * stretchX;
                final dropletH = innerHeight * stretchY;
                final dropletCenterX = dockPadding + (pos + 0.5) * itemWidth;
                final dropletLeft = dropletCenterX - dropletW * 0.5;
                final dropletTop = (widget.height - dropletH) * 0.5;
                final dropletRadius = math.min(dropletH * 0.5, innerRadius + liftPos * 6.5);
                final radiusRatio = dropletRadius / math.max(1.0, dropletH);

                // Fallback optical magnification factor when shader filter is unavailable
                final fallbackLensMag = 1.0 + 0.04 + liftPos * 0.16 + jelly * 0.05;

                return SizedBox(
                  height: widget.height,
                  child: Stack(
                    clipBehavior: Clip.none,
                    children: <Widget>[
                      // 1. Clearer Translucent Frosted Floating Dock Base
                      Positioned.fill(
                        child: DecoratedBox(
                          decoration: BoxDecoration(
                            borderRadius: BorderRadius.circular(widget.borderRadius),
                            boxShadow: <BoxShadow>[
                              BoxShadow(
                                color: const Color(0xFF0F172A).withValues(alpha: 0.11),
                                blurRadius: 28,
                                spreadRadius: -2,
                                offset: const Offset(0, 10),
                              ),
                              BoxShadow(
                                color: widget.accentColor.withValues(alpha: 0.07),
                                blurRadius: 14,
                                offset: const Offset(0, 2),
                              ),
                            ],
                          ),
                          child: ClipRRect(
                            borderRadius: BorderRadius.circular(widget.borderRadius),
                            child: BackdropFilter(
                              filter: ui.ImageFilter.blur(sigmaX: 16, sigmaY: 16),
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
                                        Colors.white.withValues(alpha: 0.64),
                                        const Color(0xFFF6FAFF).withValues(alpha: 0.50),
                                        const Color(0xFFECF3FC).withValues(alpha: 0.60),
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

                      // 2. Subtle Resting Accent Glow Under Active Tab (fades smoothly as glass lifts)
                      if (liftPos < 0.75)
                        Positioned(
                          left: dockPadding +
                              pos.clamp(0.0, (widget.items.length - 1).toDouble()) * itemWidth,
                          top: dockPadding,
                          width: itemWidth,
                          height: innerHeight,
                          child: IgnorePointer(
                            child: Opacity(
                              opacity: (1.0 - liftPos * 1.25).clamp(0.0, 1.0),
                              child: DecoratedBox(
                                decoration: BoxDecoration(
                                  borderRadius: BorderRadius.circular(innerRadius),
                                  gradient: LinearGradient(
                                    begin: Alignment.topLeft,
                                    end: Alignment.bottomRight,
                                    colors: <Color>[
                                      widget.accentColor.withValues(alpha: 0.12),
                                      widget.accentColor.withValues(alpha: 0.05),
                                    ],
                                  ),
                                ),
                              ),
                            ),
                          ),
                        ),

                      // 3. Base Tab Row (painted underneath the droplet so Impeller ImageFilter.shader
                      //    captures and optically refracts/magnifies these live icons & labels!)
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

                      // 4. Always-Alive Real Optical Refraction Liquid Glass Droplet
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
                                  color: const Color(0xFF0F172A).withValues(
                                    alpha: 0.06 + 0.14 * liftPos.clamp(0.0, 1.0),
                                  ),
                                  blurRadius: 10 + 16 * liftPos,
                                  spreadRadius: -1,
                                  offset: Offset(vel * 3.5, 3 + 6 * liftPos),
                                ),
                                BoxShadow(
                                  color: widget.accentColor.withValues(
                                    alpha: 0.08 + 0.16 * liftPos.clamp(0.0, 1.0),
                                  ),
                                  blurRadius: 14,
                                  offset: const Offset(0, 2),
                                ),
                              ],
                            ),
                            child: ClipRRect(
                              borderRadius: BorderRadius.circular(dropletRadius),
                              child: useRealShaderRefraction
                                  // Impeller Real Optical Snell Refraction + RGB Dispersion Filter
                                  ? BackdropFilter(
                                      filter: _buildDropletBackdropFilter(
                                        lift: liftPos,
                                        velocity: vel,
                                        radiusRatio: radiusRatio,
                                      ),
                                      child: const SizedBox.expand(),
                                    )
                                  // Non-Impeller graceful fallback: frosted lens + magnified tab row + prism rim
                                  : Stack(
                                      children: <Widget>[
                                        Positioned.fill(
                                          child: BackdropFilter(
                                            filter: _buildDropletBackdropFilter(
                                              lift: liftPos,
                                              velocity: vel,
                                              radiusRatio: radiusRatio,
                                            ),
                                            child: ColoredBox(
                                              color: Colors.white.withValues(
                                                alpha: 0.14 + 0.08 * liftPos.clamp(0.0, 1.0),
                                              ),
                                            ),
                                          ),
                                        ),
                                        Positioned(
                                          left: dockPadding - dropletLeft,
                                          top: dockPadding - dropletTop,
                                          width: innerW,
                                          height: innerHeight,
                                          child: Transform(
                                            alignment: Alignment(
                                              ((dropletCenterX - dockPadding) / innerW) * 2.0 -
                                                  1.0,
                                              0.0,
                                            ),
                                            transform: Matrix4.diagonal3Values(
                                              fallbackLensMag,
                                              fallbackLensMag,
                                              1.0,
                                            ),
                                            child: _buildTabRow(
                                              activeVisualIdx: activeVisualIdx,
                                              inLens: true,
                                            ),
                                          ),
                                        ),
                                        Positioned.fill(
                                          child: CustomPaint(
                                            painter: _LiquidGlassFallbackRimPainter(
                                              lift: (0.28 + liftPos * 0.72).clamp(0.0, 1.0),
                                              radius: dropletRadius,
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

/// Pure-Canvas prismatic chromatic dispersion + specular glass fallback when
/// `ui.ImageFilter.isShaderFilterSupported` is unavailable (non-Impeller backends).
class _LiquidGlassFallbackRimPainter extends CustomPainter {
  const _LiquidGlassFallbackRimPainter({
    required this.lift,
    required this.radius,
  });

  final double lift;
  final double radius;

  @override
  void paint(Canvas canvas, Size size) {
    final rect = Offset.zero & size;
    final rrect = RRect.fromRectAndRadius(rect.deflate(1.0), Radius.circular(radius));
    final prismPaint = Paint()
      ..style = PaintingStyle.stroke
      ..strokeWidth = 3.0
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
  bool shouldRepaint(covariant _LiquidGlassFallbackRimPainter oldDelegate) {
    return oldDelegate.lift != lift || oldDelegate.radius != radius;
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
