import 'dart:io' show Platform;

import 'package:flutter/material.dart';

/// Normalized cross-platform operating system classification for remote endpoints.
/// Unknown or generic tags (e.g. `""`, `"Desktop"`, `"Unknown"`) intentionally resolve
/// to [DevicePlatform.unknown] and NEVER fall back to [DevicePlatform.windows].
enum DevicePlatform {
  windows,
  macos,
  android,
  ios,
  linux,
  unknown,
}

/// Visual and behavioral metadata derived from a normalized [DevicePlatform].
class DevicePlatformInfo {
  const DevicePlatformInfo({
    required this.platform,
    required this.label,
    required this.badgeIcon,
    required this.previewIcon,
    required this.smallOsIcon,
    required this.accentColor,
    required this.heroGradient,
    required this.isNonControllableMobile,
  });

  final DevicePlatform platform;
  final String label;
  final IconData badgeIcon;
  final IconData previewIcon;
  final IconData smallOsIcon;
  final Color accentColor;
  final List<Color> heroGradient;
  final bool isNonControllableMobile;
}

const DevicePlatformInfo _windowsPlatformInfo = DevicePlatformInfo(
  platform: DevicePlatform.windows,
  label: 'Windows',
  badgeIcon: Icons.window_rounded,
  previewIcon: Icons.desktop_windows_rounded,
  smallOsIcon: Icons.window_rounded,
  accentColor: Color(0xFF1677FF),
  heroGradient: <Color>[
    Color(0xFF60A5FA),
    Color(0xFF2563EB),
    Color(0xFF1D4ED8),
  ],
  isNonControllableMobile: false,
);

const DevicePlatformInfo _macosPlatformInfo = DevicePlatformInfo(
  platform: DevicePlatform.macos,
  label: 'macOS',
  badgeIcon: Icons.laptop_mac_rounded,
  previewIcon: Icons.laptop_mac_rounded,
  smallOsIcon: Icons.apple_rounded,
  accentColor: Color(0xFF475569),
  heroGradient: <Color>[
    Color(0xFF64748B),
    Color(0xFF334155),
    Color(0xFF1E293B),
  ],
  isNonControllableMobile: false,
);

const DevicePlatformInfo _androidPlatformInfo = DevicePlatformInfo(
  platform: DevicePlatform.android,
  label: 'Android',
  badgeIcon: Icons.android_rounded,
  previewIcon: Icons.smartphone_rounded,
  smallOsIcon: Icons.android_rounded,
  accentColor: Color(0xFF16A34A),
  heroGradient: <Color>[
    Color(0xFF34D399),
    Color(0xFF059669),
    Color(0xFF047857),
  ],
  isNonControllableMobile: true,
);

const DevicePlatformInfo _iosPlatformInfo = DevicePlatformInfo(
  platform: DevicePlatform.ios,
  label: 'iOS',
  badgeIcon: Icons.phone_iphone_rounded,
  previewIcon: Icons.phone_iphone_rounded,
  smallOsIcon: Icons.apple_rounded,
  accentColor: Color(0xFF334155),
  heroGradient: <Color>[
    Color(0xFF6366F1),
    Color(0xFF4338CA),
    Color(0xFF312E81),
  ],
  isNonControllableMobile: true,
);

const DevicePlatformInfo _linuxPlatformInfo = DevicePlatformInfo(
  platform: DevicePlatform.linux,
  label: 'Linux',
  badgeIcon: Icons.terminal_rounded,
  previewIcon: Icons.computer_rounded,
  smallOsIcon: Icons.terminal_rounded,
  accentColor: Color(0xFFD97706),
  heroGradient: <Color>[
    Color(0xFFF59E0B),
    Color(0xFFD97706),
    Color(0xFFB45309),
  ],
  isNonControllableMobile: false,
);

const DevicePlatformInfo _unknownPlatformInfo = DevicePlatformInfo(
  platform: DevicePlatform.unknown,
  label: '未知设备',
  badgeIcon: Icons.devices_other_rounded,
  previewIcon: Icons.devices_other_rounded,
  smallOsIcon: Icons.devices_other_rounded,
  accentColor: Color(0xFF64748B),
  heroGradient: <Color>[
    Color(0xFF94A3B8),
    Color(0xFF475569),
    Color(0xFF334155),
  ],
  isNonControllableMobile: false,
);

const List<String> _androidModelPrefixes = <String>[
  'xiaomi',
  'redmi',
  'poco',
  'mi ',
  'huawei',
  'honor',
  'oppo',
  'vivo',
  'iqoo',
  'oneplus',
  'realme',
  'pixel',
  'samsung',
  'galaxy',
  'sm-',
  'meizu',
  'nubia',
  'rog phone',
];

/// Parses [rawOsTag] (and optionally [deviceName] when the OS tag is missing or generic)
/// into a canonical [DevicePlatform].
DevicePlatform parseDevicePlatform(String? rawOsTag, {String? deviceName}) {
  final tag = (rawOsTag ?? '').trim().toLowerCase();
  if (tag.isNotEmpty) {
    if (tag == 'and' ||
        tag.contains('android') ||
        tag.contains('harmony') ||
        tag.contains('ohos')) {
      return DevicePlatform.android;
    }
    if (tag == 'ios' ||
        tag.contains('iphone') ||
        tag.contains('ipad') ||
        tag.contains('ipados')) {
      return DevicePlatform.ios;
    }
    if (tag == 'mac' ||
        tag.contains('macos') ||
        tag.contains('darwin') ||
        tag.contains('osx') ||
        tag.contains('macbook') ||
        tag.contains('imac')) {
      return DevicePlatform.macos;
    }
    if (tag == 'win' ||
        tag == 'win32' ||
        tag == 'win64' ||
        tag.contains('windows')) {
      return DevicePlatform.windows;
    }
    if (tag == 'lin' ||
        tag.contains('linux') ||
        tag.contains('ubuntu') ||
        tag.contains('debian') ||
        tag.contains('fedora') ||
        tag.contains('arch')) {
      return DevicePlatform.linux;
    }
    if (tag.contains('mobile') || tag.contains('phone')) {
      return DevicePlatform.android;
    }
  }

  // Only inspect deviceName hints when rawOsTag is absent or generic (e.g. "Desktop"/"Unknown").
  final isGenericTag =
      tag.isEmpty || tag == 'desktop' || tag == 'unknown' || tag == 'unk' || tag == 'other';
  if (isGenericTag && deviceName != null) {
    final name = deviceName.trim().toLowerCase();
    if (name.isNotEmpty) {
      if (name.contains('iphone') || name.contains('ipad')) {
        return DevicePlatform.ios;
      }
      for (final prefix in _androidModelPrefixes) {
        if (name.startsWith(prefix) || name.contains('android')) {
          return DevicePlatform.android;
        }
      }
    }
  }

  return DevicePlatform.unknown;
}

/// Returns the complete visual and behavioral descriptor for [rawOsTag].
DevicePlatformInfo devicePlatformInfoFor(String? rawOsTag, {String? deviceName}) {
  switch (parseDevicePlatform(rawOsTag, deviceName: deviceName)) {
    case DevicePlatform.windows:
      return _windowsPlatformInfo;
    case DevicePlatform.macos:
      return _macosPlatformInfo;
    case DevicePlatform.android:
      return _androidPlatformInfo;
    case DevicePlatform.ios:
      return _iosPlatformInfo;
    case DevicePlatform.linux:
      return _linuxPlatformInfo;
    case DevicePlatform.unknown:
      return _unknownPlatformInfo;
  }
}

/// Returns the canonical OS tag string for the current host/client process.
String currentLocalOsTag() {
  if (Platform.isMacOS) return 'macOS';
  if (Platform.isWindows) return 'Windows';
  if (Platform.isAndroid) return 'Android';
  if (Platform.isIOS) return 'iOS';
  if (Platform.isLinux) return 'Linux';
  return 'Unknown';
}

/// Merges two OS tags, preferring whichever explicitly resolves to a concrete platform
/// over generic/unknown tags. Only falls back to [deviceName] heuristics when both tags
/// are unknown or generic.
String mergeOsTags(String preferred, String fallback, {String? deviceName}) {
  final preferredPlatform = parseDevicePlatform(preferred);
  if (preferredPlatform != DevicePlatform.unknown) {
    return preferred.trim();
  }
  final fallbackPlatform = parseDevicePlatform(fallback);
  if (fallbackPlatform != DevicePlatform.unknown) {
    return fallback.trim();
  }
  final inferredPlatform = parseDevicePlatform(null, deviceName: deviceName);
  if (inferredPlatform != DevicePlatform.unknown) {
    return devicePlatformInfoFor(null, deviceName: deviceName).label;
  }
  final cleanedPreferred = preferred.trim();
  if (cleanedPreferred.isNotEmpty) return cleanedPreferred;
  final cleanedFallback = fallback.trim();
  return cleanedFallback.isNotEmpty ? cleanedFallback : 'Unknown';
}

/// Semantic connection state for the three status dot colors (green / blue / gray).
enum HostOnlineMode {
  lanDirect,
  wanP2p,
  offline,
}

/// Unified color, label, and tooltip guide for device online status dots and capsules.
class HostConnectionGuide {
  const HostConnectionGuide({
    required this.mode,
    required this.dotColor,
    required this.darkSurfaceDotColor,
    required this.shortLabel,
    required this.summaryLabel,
    required this.tooltip,
  });

  final HostOnlineMode mode;
  final Color dotColor;
  final Color darkSurfaceDotColor;
  final String shortLabel;
  final String summaryLabel;
  final String tooltip;

  String tooltipWithLatency(double rttHintMs) {
    if (mode == HostOnlineMode.offline) return tooltip;
    final latency = formatHostLatencyLabel(isOnline: true, rttHintMs: rttHintMs);
    return '$tooltip\n当前参考延迟：$latency（点击刷新状态）';
  }
}

const HostConnectionGuide _lanDirectGuide = HostConnectionGuide(
  mode: HostOnlineMode.lanDirect,
  dotColor: Color(0xFF22C55E),
  darkSurfaceDotColor: Color(0xFF4ADE80),
  shortLabel: 'LAN 在线',
  summaryLabel: '局域网直连',
  tooltip: '绿点 · 局域网直连在线：同子网零中继超低延迟直连',
);

const HostConnectionGuide _wanP2pGuide = HostConnectionGuide(
  mode: HostOnlineMode.wanP2p,
  dotColor: Color(0xFF0EA5E9),
  darkSurfaceDotColor: Color(0xFF38BDF8),
  shortLabel: '跨网 P2P',
  summaryLabel: '公网 P2P 在线',
  tooltip: '蓝点 · 公网 P2P 在线：同账号跨网端到端加密打洞直连',
);

const HostConnectionGuide _offlineGuide = HostConnectionGuide(
  mode: HostOnlineMode.offline,
  dotColor: Color(0xFF94A3B8),
  darkSurfaceDotColor: Color(0xFF94A3B8),
  shortLabel: '离线',
  summaryLabel: '当前离线',
  tooltip: '灰点 · 设备离线：未检测到局域网或信令在线心跳',
);

/// Resolves the unified status dot color, label, and tooltip guidance for a device.
HostConnectionGuide hostConnectionGuideFor({
  required bool isOnline,
  required bool isCloudPeer,
}) {
  if (!isOnline) return _offlineGuide;
  return isCloudPeer ? _wanP2pGuide : _lanDirectGuide;
}

/// Formats a peer's RTT hint in milliseconds for concise display in cards and headers.
String formatHostLatencyLabel({
  required bool isOnline,
  required double rttHintMs,
}) {
  if (!isOnline || !rttHintMs.isFinite || rttHintMs <= 0) {
    return '--';
  }
  if (rttHintMs < 10.0) {
    return '${rttHintMs.toStringAsFixed(1)} ms';
  }
  return '${rttHintMs.round()} ms';
}

/// Returns a qualitative latency label (`极佳` / `良好` / `一般` / `离线`).
String hostLatencyQualityLabel({
  required bool isOnline,
  required double rttHintMs,
}) {
  if (!isOnline || !rttHintMs.isFinite || rttHintMs <= 0) return '离线';
  if (rttHintMs <= 15.0) return '极佳';
  if (rttHintMs <= 60.0) return '良好';
  return '一般';
}

/// Returns a semantic color for displaying a peer's latency badge.
Color hostLatencyColor({
  required bool isOnline,
  required double rttHintMs,
}) {
  if (!isOnline || !rttHintMs.isFinite || rttHintMs <= 0) {
    return const Color(0xFF94A3B8);
  }
  if (rttHintMs <= 15.0) return const Color(0xFF16A34A);
  if (rttHintMs <= 60.0) return const Color(0xFFD97706);
  return const Color(0xFFDC2626);
}
