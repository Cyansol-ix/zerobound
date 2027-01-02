import 'dart:convert';
import 'dart:io' show Directory, File, Platform, pid;

import 'package:path/path.dart' as p;

/// Estimates the live H.264 target bitrate in Mbps for a given quality preset (`55/72/85/95`),
/// matching the host encoder's `quality_to_bitrate_bps` curve (`8..120 Mbps`).
int estimateQualityBitrateMbps({
  required int quality,
  int width = 1920,
  int height = 1080,
  int fps = 60,
}) {
  final is4k = width >= 3840 || height >= 2160;
  final isUltraFps = fps >= 200;
  final isHighFps = fps >= 120;
  final int baseMbps;
  if (is4k && isHighFps) {
    baseMbps = 110;
  } else if (is4k) {
    baseMbps = 68;
  } else if (isUltraFps) {
    baseMbps = 65;
  } else if (isHighFps) {
    baseMbps = 50;
  } else {
    baseMbps = 32;
  }
  final int scalePct;
  if (quality >= 90) {
    scalePct = 110;
  } else if (quality >= 80) {
    scalePct = 90;
  } else if (quality >= 65) {
    scalePct = 65;
  } else {
    scalePct = 42;
  }
  return ((baseMbps * scalePct) / 100.0).round().clamp(8, 120);
}

/// Lightweight record of a recently connected remote device for mobile/desktop quick reconnect.
class RecentConnectionEntry {
  const RecentConnectionEntry({
    required this.targetKey,
    required this.displayName,
    required this.osTag,
    required this.address,
    this.port = 47990,
    this.deviceCode9 = 0,
    this.isCloudPeer = false,
    this.cloudDeviceId,
    required this.lastConnectedMs,
  });

  final String targetKey;
  final String displayName;
  final String osTag;
  final String address;
  final int port;
  final int deviceCode9;
  final bool isCloudPeer;
  final String? cloudDeviceId;
  final int lastConnectedMs;

  Map<String, Object?> toJson() => <String, Object?>{
        'targetKey': targetKey,
        'displayName': displayName,
        'osTag': osTag,
        'address': address,
        'port': port,
        'deviceCode9': deviceCode9,
        'isCloudPeer': isCloudPeer,
        'cloudDeviceId': cloudDeviceId,
        'lastConnectedMs': lastConnectedMs,
      };

  static RecentConnectionEntry? fromJson(Object? raw) {
    if (raw is! Map<Object?, Object?>) return null;
    final key = (raw['targetKey'] as String?)?.trim() ?? '';
    final name = (raw['displayName'] as String?)?.trim() ?? '';
    if (key.isEmpty || name.isEmpty) return null;
    return RecentConnectionEntry(
      targetKey: key,
      displayName: name,
      osTag: ((raw['osTag'] as String?)?.trim().isNotEmpty ?? false)
          ? (raw['osTag'] as String).trim()
          : 'Unknown',
      address: (raw['address'] as String?) ?? '',
      port: (raw['port'] as num?)?.toInt() ?? 47990,
      deviceCode9: (raw['deviceCode9'] as num?)?.toInt() ?? 0,
      isCloudPeer: (raw['isCloudPeer'] as bool?) ?? false,
      cloudDeviceId: raw['cloudDeviceId'] as String?,
      lastConnectedMs: (raw['lastConnectedMs'] as num?)?.toInt() ?? 0,
    );
  }
}

/// Persistent user display & viewer preferences saved locally across sessions and windows
/// (macOS: `~/Library/Application Support/ZeroBound/viewer_prefs.json`,
///  Windows: `%APPDATA%\ZeroBound\viewer_prefs.json`,
///  Android: `<app filesDir>/viewer_prefs.json`).
class ViewerPrefs {
  static String? _androidFilesDirOverride;

  static void setAndroidFilesDir(String path) {
    if (path.trim().isNotEmpty) {
      _androidFilesDirOverride = path.trim();
    }
  }

  static String? resolveAppDataDir() {
    final env = Platform.environment;
    if (Platform.isMacOS) {
      final home = env['HOME'];
      if (home != null && home.isNotEmpty) {
        return p.join(home, 'Library', 'Application Support', 'ZeroBound');
      }
    } else if (Platform.isWindows) {
      final appData = env['APPDATA'] ?? env['LOCALAPPDATA'];
      if (appData != null && appData.isNotEmpty) {
        return p.join(appData, 'ZeroBound');
      }
    } else if (Platform.isAndroid) {
      if (_androidFilesDirOverride != null && _androidFilesDirOverride!.isNotEmpty) {
        return _androidFilesDirOverride;
      }
      return '/data/user/0/com.zerobound.client/files';
    } else {
      final home = env['HOME'];
      if (home != null && home.isNotEmpty) {
        return p.join(home, '.config', 'zerobound');
      }
    }
    return null;
  }

  static List<RecentConnectionEntry> loadRecentConnectionsSync() {
    try {
      final base = resolveAppDataDir();
      if (base == null) return <RecentConnectionEntry>[];
      final file = File(p.join(base, 'recent_connections.json'));
      if (!file.existsSync()) return <RecentConnectionEntry>[];
      final decoded = jsonDecode(file.readAsStringSync());
      if (decoded is! List<Object?>) return <RecentConnectionEntry>[];
      return decoded
          .map(RecentConnectionEntry.fromJson)
          .whereType<RecentConnectionEntry>()
          .take(12)
          .toList();
    } on Object {
      return <RecentConnectionEntry>[];
    }
  }

  static void saveRecentConnectionsSync(List<RecentConnectionEntry> items) {
    try {
      final base = resolveAppDataDir();
      if (base == null) return;
      final dir = Directory(base);
      if (!dir.existsSync()) dir.createSync(recursive: true);
      final file = File(p.join(base, 'recent_connections.json'));
      final tmp = File('${file.path}.tmp.$pid.${DateTime.now().microsecondsSinceEpoch}');
      tmp.writeAsStringSync(
        jsonEncode(items.take(12).map((RecentConnectionEntry e) => e.toJson()).toList()),
        flush: true,
      );
      tmp.renameSync(file.path);
    } on Object {
      // Non-fatal in read-only sandboxes.
    }
  }

  static Map<String, String> loadDeviceNotesSync() {
    try {
      final base = resolveAppDataDir();
      if (base == null) return <String, String>{};
      final file = File(p.join(base, 'device_notes.json'));
      if (!file.existsSync()) return <String, String>{};
      final decoded = jsonDecode(file.readAsStringSync());
      if (decoded is! Map<Object?, Object?>) return <String, String>{};
      final result = <String, String>{};
      decoded.forEach((Object? key, Object? value) {
        final k = key?.toString().trim() ?? '';
        final v = value is String ? value.trim() : '';
        if (k.isNotEmpty && v.isNotEmpty) {
          result[k] = v;
        }
      });
      return result;
    } on Object {
      return <String, String>{};
    }
  }

  static void saveDeviceNotesSync(Map<String, String> notes) {
    try {
      final base = resolveAppDataDir();
      if (base == null) return;
      final dir = Directory(base);
      if (!dir.existsSync()) dir.createSync(recursive: true);
      final file = File(p.join(base, 'device_notes.json'));
      final tmp = File('${file.path}.tmp.$pid.${DateTime.now().microsecondsSinceEpoch}');
      final sanitized = <String, String>{};
      notes.forEach((String k, String v) {
        final ck = k.trim();
        final cv = v.trim();
        if (ck.isNotEmpty && cv.isNotEmpty) {
          sanitized[ck] = cv;
        }
      });
      try {
        tmp.writeAsStringSync(jsonEncode(sanitized), flush: true);
        tmp.renameSync(file.path);
      } on Object {
        try {
          if (tmp.existsSync()) tmp.deleteSync();
        } on Object {
          // Best-effort cleanup of temp file.
        }
        rethrow;
      }
    } on Object {
      // Non-fatal in read-only sandboxes.
    }
  }
  const ViewerPrefs({
    this.followHostResolution = true,
    this.width = 1920,
    this.height = 1080,
    this.fps = 120,
    this.quality = 85,
    this.fillViewport = false,
    this.superScreenEnabled = false,
    this.autoHideTopBar = false,
    this.showStatsHud = true,
    this.autoStart = false,
    this.preventSleep = true,
    this.closeToTray = true,
    this.remoteAudioEnabled = true,
    this.modifierProfile = 2,
    this.vrrLowLatencyEnabled = true,
  });

  final bool followHostResolution;
  final int width;
  final int height;
  final int fps;
  final int quality;
  final bool fillViewport;
  final bool superScreenEnabled;
  final bool autoHideTopBar;
  final bool showStatsHud;
  final bool autoStart;
  final bool preventSleep;
  final bool closeToTray;
  final bool remoteAudioEnabled;
  final int modifierProfile;
  final bool vrrLowLatencyEnabled;

  ViewerPrefs copyWith({
    bool? followHostResolution,
    int? width,
    int? height,
    int? fps,
    int? quality,
    bool? fillViewport,
    bool? superScreenEnabled,
    bool? autoHideTopBar,
    bool? showStatsHud,
    bool? autoStart,
    bool? preventSleep,
    bool? closeToTray,
    bool? remoteAudioEnabled,
    int? modifierProfile,
    bool? vrrLowLatencyEnabled,
  }) {
    return ViewerPrefs(
      followHostResolution: followHostResolution ?? this.followHostResolution,
      width: width ?? this.width,
      height: height ?? this.height,
      fps: fps ?? this.fps,
      quality: quality ?? this.quality,
      fillViewport: fillViewport ?? this.fillViewport,
      superScreenEnabled: superScreenEnabled ?? this.superScreenEnabled,
      autoHideTopBar: autoHideTopBar ?? this.autoHideTopBar,
      showStatsHud: showStatsHud ?? this.showStatsHud,
      autoStart: autoStart ?? this.autoStart,
      preventSleep: preventSleep ?? this.preventSleep,
      closeToTray: closeToTray ?? this.closeToTray,
      remoteAudioEnabled: remoteAudioEnabled ?? this.remoteAudioEnabled,
      modifierProfile: modifierProfile ?? this.modifierProfile,
      vrrLowLatencyEnabled: vrrLowLatencyEnabled ?? this.vrrLowLatencyEnabled,
    );
  }

  Map<String, Object> toJson() => <String, Object>{
        'followHostResolution': followHostResolution,
        'width': width,
        'height': height,
        'fps': fps,
        'quality': quality,
        'fillViewport': fillViewport,
        'superScreenEnabled': superScreenEnabled,
        'autoHideTopBar': autoHideTopBar,
        'showStatsHud': showStatsHud,
        'autoStart': autoStart,
        'preventSleep': preventSleep,
        'closeToTray': closeToTray,
        'remoteAudioEnabled': remoteAudioEnabled,
        'modifierProfile': modifierProfile,
        'vrrLowLatencyEnabled': vrrLowLatencyEnabled,
      };

  static ViewerPrefs fromJson(Map<String, Object?> json) {
    final w = ((json['width'] as num?)?.toInt() ?? 1920).clamp(640, 3840);
    final h = ((json['height'] as num?)?.toInt() ?? 1080).clamp(480, 2160);
    final fps = ((json['fps'] as num?)?.toInt() ?? 120).clamp(15, 240);
    final q = ((json['quality'] as num?)?.toInt() ?? 85).clamp(35, 95);
    final modProf = ((json['modifierProfile'] as num?)?.toInt() ?? 2).clamp(0, 2);
    return ViewerPrefs(
      followHostResolution: (json['followHostResolution'] as bool?) ?? true,
      width: w,
      height: h,
      fps: fps,
      quality: q,
      fillViewport: (json['fillViewport'] as bool?) ?? false,
      superScreenEnabled: (json['superScreenEnabled'] as bool?) ?? false,
      autoHideTopBar: (json['autoHideTopBar'] as bool?) ?? false,
      showStatsHud: (json['showStatsHud'] as bool?) ?? true,
      autoStart: (json['autoStart'] as bool?) ?? false,
      preventSleep: (json['preventSleep'] as bool?) ?? true,
      closeToTray: (json['closeToTray'] as bool?) ?? true,
      remoteAudioEnabled: (json['remoteAudioEnabled'] as bool?) ?? true,
      modifierProfile: modProf,
      vrrLowLatencyEnabled: (json['vrrLowLatencyEnabled'] as bool?) ?? true,
    );
  }

  static File? _prefsFile() {
    try {
      final baseDir = resolveAppDataDir();
      if (baseDir == null || baseDir.isEmpty) return null;
      return File(p.join(baseDir, 'viewer_prefs.json'));
    } on Object {
      return null;
    }
  }

  static ViewerPrefs loadSync() {
    try {
      final file = _prefsFile();
      if (file == null || !file.existsSync()) return const ViewerPrefs();
      final decoded = jsonDecode(file.readAsStringSync());
      if (decoded is Map<String, Object?>) {
        return fromJson(decoded);
      }
      if (decoded is Map<Object?, Object?>) {
        return fromJson(
          decoded.map<String, Object?>(
            (Object? k, Object? v) => MapEntry<String, Object?>(k.toString(), v),
          ),
        );
      }
    } on Object {
      // Fall back cleanly to defaults if file is missing or unreadable.
    }
    return const ViewerPrefs();
  }

  void saveSync() {
    try {
      final file = _prefsFile();
      if (file == null) return;
      final dir = Directory(file.parent.path);
      if (!dir.existsSync()) {
        dir.createSync(recursive: true);
      }
      final tmp = File('${file.path}.tmp.$pid.${DateTime.now().microsecondsSinceEpoch}');
      try {
        tmp.writeAsStringSync(jsonEncode(toJson()), flush: true);
        // Atomic replace on both POSIX (rename(2)) and Windows (MoveFileExW MOVEFILE_REPLACE_EXISTING).
        tmp.renameSync(file.path);
      } on Object {
        try {
          if (tmp.existsSync()) tmp.deleteSync();
        } on Object {
          // Best-effort cleanup of temp file.
        }
        rethrow;
      }
    } on Object {
      // Non-fatal in read-only sandboxes or widget tests.
    }
  }
}
