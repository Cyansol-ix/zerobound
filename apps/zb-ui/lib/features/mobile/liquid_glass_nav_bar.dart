import 'dart:ui' as ui;

import 'package:flutter/material.dart';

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

/// Pure Flutter Impeller frosted Liquid Glass floating bottom navigation bar.
///
/// Designed around the optical principles of Kyant's Apache-2.0 Liquid Glass
/// aesthetic (Gaussian frosted blur, translucent multi-stop mist base, specular
/// refraction rim highlight, and a single continuously sliding glass capsule
/// indicator) with zero external package dependencies.
///
/// Guarantees strict single-selection mutual exclusion: individual tab items
/// never paint a background decoration or Material splash/highlight layer; only
/// one shared [AnimatedPositioned] glass capsule exists in the widget tree.
class LiquidGlassNavBar extends StatelessWidget {
  const LiquidGlassNavBar({
    super.key,
    required this.items,
    required this.selectedIndex,
    required this.onSelected,
    this.height = 64,
    this.borderRadius = 34,
    this.accentColor = const Color(0xFF1677FF),
    this.unselectedColor = const Color(0xFF64748B),
  });

  final List<LiquidGlassNavItem> items;
  final int selectedIndex;
  final ValueChanged<int> onSelected;
  final double height;
  final double borderRadius;
  final Color accentColor;
  final Color unselectedColor;

  @override
  Widget build(BuildContext context) {
    if (items.isEmpty) {
      return const SizedBox.shrink();
    }
    final safeIndex = selectedIndex < 0
        ? 0
        : (selectedIndex >= items.length ? items.length - 1 : selectedIndex);
    final rawInner = borderRadius - 6.0;
    final innerRadius = rawInner < 12.0
        ? (borderRadius < 12.0 ? borderRadius : 12.0)
        : rawInner;

    return MediaQuery.withClampedTextScaling(
      minScaleFactor: 0.85,
      maxScaleFactor: 1.12,
      child: DecoratedBox(
        decoration: BoxDecoration(
          borderRadius: BorderRadius.circular(borderRadius),
          boxShadow: const <BoxShadow>[
            BoxShadow(
              color: Color(0x180F172A),
              blurRadius: 28,
              spreadRadius: -2,
              offset: Offset(0, 10),
            ),
            BoxShadow(
              color: Color(0x101677FF),
              blurRadius: 12,
              offset: Offset(0, 2),
            ),
          ],
        ),
        child: ClipRRect(
          borderRadius: BorderRadius.circular(borderRadius),
          child: BackdropFilter(
            filter: ui.ImageFilter.blur(sigmaX: 24, sigmaY: 24),
            child: CustomPaint(
              foregroundPainter: _LiquidGlassRimPainter(radius: borderRadius),
              child: Container(
                height: height,
                decoration: BoxDecoration(
                  borderRadius: BorderRadius.circular(borderRadius),
                  gradient: const LinearGradient(
                    begin: Alignment.topCenter,
                    end: Alignment.bottomCenter,
                    colors: <Color>[
                      Color(0xD9FFFFFF),
                      Color(0xB8F8FAFF),
                      Color(0xCCEAF2FC),
                    ],
                    stops: <double>[0.0, 0.52, 1.0],
                  ),
                ),
                padding: const EdgeInsets.all(5),
                child: LayoutBuilder(
                  builder: (BuildContext context, BoxConstraints constraints) {
                    final itemWidth = constraints.maxWidth / items.length;
                    return Stack(
                      children: <Widget>[
                        // Single exclusive sliding Liquid Glass capsule indicator.
                        AnimatedPositioned(
                          duration: const Duration(milliseconds: 280),
                          curve: Curves.easeOutCubic,
                          left: itemWidth * safeIndex,
                          top: 0,
                          bottom: 0,
                          width: itemWidth,
                          child: IgnorePointer(
                            child: _LiquidGlassCapsule(radius: innerRadius),
                          ),
                        ),
                        // Transparent tab items (no per-item background fill or splash).
                        Row(
                          children: <Widget>[
                            for (int i = 0; i < items.length; i++)
                              Expanded(
                                child: _LiquidGlassTabItem(
                                  item: items[i],
                                  active: i == safeIndex,
                                  accentColor: accentColor,
                                  unselectedColor: unselectedColor,
                                  onTap: () => onSelected(i),
                                ),
                              ),
                          ],
                        ),
                      ],
                    );
                  },
                ),
              ),
            ),
          ),
        ),
      ),
    );
  }
}

class _LiquidGlassCapsule extends StatelessWidget {
  const _LiquidGlassCapsule({required this.radius});

  final double radius;

  @override
  Widget build(BuildContext context) {
    return DecoratedBox(
      decoration: BoxDecoration(
        borderRadius: BorderRadius.circular(radius),
        gradient: const LinearGradient(
          begin: Alignment.topLeft,
          end: Alignment.bottomRight,
          colors: <Color>[
            Color(0xEBF4F9FF),
            Color(0xC9D8EAFF),
            Color(0xDEEDF5FF),
          ],
          stops: <double>[0.0, 0.55, 1.0],
        ),
        border: Border.all(
          color: const Color(0xEBFFFFFF),
          width: 1.0,
        ),
        boxShadow: const <BoxShadow>[
          BoxShadow(
            color: Color(0x1F1677FF),
            blurRadius: 12,
            offset: Offset(0, 3),
          ),
          BoxShadow(
            color: Color(0x99FFFFFF),
            blurRadius: 3,
            offset: Offset(0, -1),
          ),
        ],
      ),
      child: Align(
        alignment: Alignment.topCenter,
        child: Container(
          height: 1.5,
          margin: const EdgeInsets.fromLTRB(16, 1.5, 16, 0),
          decoration: BoxDecoration(
            borderRadius: BorderRadius.circular(1),
            gradient: const LinearGradient(
              colors: <Color>[
                Color(0x00FFFFFF),
                Color(0xF0FFFFFF),
                Color(0x00FFFFFF),
              ],
            ),
          ),
        ),
      ),
    );
  }
}

class _LiquidGlassTabItem extends StatelessWidget {
  const _LiquidGlassTabItem({
    required this.item,
    required this.active,
    required this.accentColor,
    required this.unselectedColor,
    required this.onTap,
  });

  final LiquidGlassNavItem item;
  final bool active;
  final Color accentColor;
  final Color unselectedColor;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    final fgColor = active ? accentColor : unselectedColor;
    return Semantics(
      button: true,
      selected: active,
      label: item.label,
      child: GestureDetector(
        behavior: HitTestBehavior.opaque,
        onTap: onTap,
        child: Padding(
          padding: const EdgeInsets.symmetric(horizontal: 4),
          child: Column(
            mainAxisAlignment: MainAxisAlignment.center,
            children: <Widget>[
              Stack(
                clipBehavior: Clip.none,
                children: <Widget>[
                  Icon(
                    active ? item.selectedIcon : item.icon,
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
              AnimatedDefaultTextStyle(
                duration: const Duration(milliseconds: 220),
                curve: Curves.easeOutCubic,
                style: TextStyle(
                  fontSize: 10.5,
                  height: 1.15,
                  fontWeight: active ? FontWeight.w700 : FontWeight.w500,
                  color: fgColor,
                ),
                child: Text(
                  item.label,
                  maxLines: 1,
                  softWrap: false,
                  overflow: TextOverflow.ellipsis,
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }
}

/// Paints a 1px specular refraction rim around the floating glass pill.
class _LiquidGlassRimPainter extends CustomPainter {
  const _LiquidGlassRimPainter({required this.radius});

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
          Color(0x75CBD5E1),
          Color(0xA6FFFFFF),
        ],
        stops: <double>[0.0, 0.55, 1.0],
      ).createShader(rect);
    canvas.drawRRect(rrect, rimPaint);
  }

  @override
  bool shouldRepaint(covariant _LiquidGlassRimPainter oldDelegate) {
    return oldDelegate.radius != radius;
  }
}
