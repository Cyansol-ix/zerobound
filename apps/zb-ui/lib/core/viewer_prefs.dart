import 'dart:convert';
import 'dart:io' show Directory, File, Platform, pid;

import 'package:path/path.dart' as p;

/// Persistent user display & viewer preferences saved locally across sessions and windows
/// (macOS: `~/Library/Application Support/ZeroBound/viewer_prefs.json`,
///  Windows: `%APPDATA%\ZeroBound\viewer_prefs.json`).
class ViewerPrefs {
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
      };

  static ViewerPrefs fromJson(Map<String, Object?> json) {
    final w = ((json['width'] as num?)?.toInt() ?? 1920).clamp(640, 3840);
    final h = ((json['height'] as num?)?.toInt() ?? 1080).clamp(480, 2160);
    final fps = ((json['fps'] as num?)?.toInt() ?? 120).clamp(15, 144);
    final q = ((json['quality'] as num?)?.toInt() ?? 85).clamp(35, 95);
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
    );
  }

  static File? _prefsFile() {
    try {
      final env = Platform.environment;
      String? baseDir;
      if (Platform.isMacOS) {
        final home = env['HOME'];
        if (home != null && home.isNotEmpty) {
          baseDir = p.join(home, 'Library', 'Application Support', 'ZeroBound');
        }
      } else if (Platform.isWindows) {
        final appData = env['APPDATA'] ?? env['LOCALAPPDATA'];
        if (appData != null && appData.isNotEmpty) {
          baseDir = p.join(appData, 'ZeroBound');
        }
      } else {
        final home = env['HOME'];
        if (home != null && home.isNotEmpty) {
          baseDir = p.join(home, '.config', 'zerobound');
        }
      }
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
      if (decoded is Map) {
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
