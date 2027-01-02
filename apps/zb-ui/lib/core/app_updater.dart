import 'dart:convert';
import 'dart:io'
    show
        Directory,
        File,
        FileMode,
        HttpClient,
        HttpClientRequest,
        HttpClientResponse,
        Platform,
        Process,
        ProcessStartMode,
        exit,
        pid;
import 'dart:math' as math;

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';
import 'package:path/path.dart' as p;

import 'app_version.dart';

/// Single downloadable release asset for one OS platform.
class ReleaseAssetInfo {
  const ReleaseAssetInfo({
    required this.name,
    required this.size,
    required this.url,
    required this.proxyUrl,
    this.sha256,
  });

  final String name;
  final int size;
  final String url;
  final String proxyUrl;
  final String? sha256;

  static ReleaseAssetInfo? fromJson(Object? raw) {
    if (raw is! Map<Object?, Object?>) return null;
    final name = (raw['name'] as String?)?.trim() ?? '';
    final url = (raw['url'] as String?)?.trim() ?? '';
    final proxyUrl = (raw['proxyUrl'] as String?)?.trim() ?? '';
    final size = (raw['size'] as num?)?.toInt() ?? 0;
    final sha256 = (raw['sha256'] as String?)?.trim();
    if (name.isEmpty || (url.isEmpty && proxyUrl.isEmpty)) return null;
    return ReleaseAssetInfo(
      name: name,
      size: size,
      url: url,
      proxyUrl: proxyUrl,
      sha256: (sha256 != null && sha256.isNotEmpty) ? sha256 : null,
    );
  }
}

/// Normalized latest-release metadata returned by ZeroBound Worker or GitHub Releases API.
class ReleaseInfo {
  const ReleaseInfo({
    required this.hasRelease,
    required this.version,
    required this.tag,
    required this.name,
    required this.notes,
    required this.publishedAt,
    required this.htmlUrl,
    this.macos,
    this.windows,
    this.android,
  });

  final bool hasRelease;
  final String version;
  final String tag;
  final String name;
  final String notes;
  final String publishedAt;
  final String htmlUrl;
  final ReleaseAssetInfo? macos;
  final ReleaseAssetInfo? windows;
  final ReleaseAssetInfo? android;

  String get displayVersion => version.isEmpty ? kAppVersionLabel : 'V$version';

  ReleaseAssetInfo? get assetForCurrentPlatform {
    if (Platform.isMacOS) return macos;
    if (Platform.isWindows) return windows;
    if (Platform.isAndroid) return android;
    return null;
  }

  static ReleaseInfo? fromWorkerJson(Map<String, Object?> json) {
    if (json['ok'] != true) return null;
    final hasRelease = (json['hasRelease'] as bool?) ?? false;
    final version = ((json['version'] as String?) ?? kAppVersion).trim();
    final tag = ((json['tag'] as String?) ?? 'v$version').trim();
    final name = ((json['name'] as String?) ?? 'ZeroBound V$version').trim();
    final notes = (json['notes'] as String?) ?? '';
    final publishedAt = (json['publishedAt'] as String?) ?? '';
    final htmlUrl =
        (json['htmlUrl'] as String?) ?? 'https://github.com/Cyansol-ix/zerobound/releases';
    final assetsRaw = json['assets'];
    ReleaseAssetInfo? macos;
    ReleaseAssetInfo? windows;
    ReleaseAssetInfo? android;
    if (assetsRaw is Map<Object?, Object?>) {
      macos = ReleaseAssetInfo.fromJson(assetsRaw['macos']);
      windows = ReleaseAssetInfo.fromJson(assetsRaw['windows']);
      android = ReleaseAssetInfo.fromJson(assetsRaw['android']);
    }
    return ReleaseInfo(
      hasRelease: hasRelease,
      version: version,
      tag: tag,
      name: name,
      notes: notes,
      publishedAt: publishedAt,
      htmlUrl: htmlUrl,
      macos: macos,
      windows: windows,
      android: android,
    );
  }

  static ReleaseInfo? fromGitHubJson(Map<String, Object?> json) {
    final tag = ((json['tag_name'] as String?) ?? '').trim();
    if (tag.isEmpty) return null;
    final version = tag.replaceFirst(RegExp(r'^[vV]'), '');
    final name = ((json['name'] as String?) ?? 'ZeroBound V$version').trim();
    final notes = (json['body'] as String?) ?? '';
    final publishedAt = (json['published_at'] as String?) ?? '';
    final htmlUrl =
        (json['html_url'] as String?) ?? 'https://github.com/Cyansol-ix/zerobound/releases';

    ReleaseAssetInfo? macos;
    ReleaseAssetInfo? windows;
    ReleaseAssetInfo? android;
    final rawAssets = json['assets'];
    if (rawAssets is List<Object?>) {
      for (final item in rawAssets) {
        if (item is! Map<Object?, Object?>) continue;
        final aName = ((item['name'] as String?) ?? '').trim();
        final dlUrl = ((item['browser_download_url'] as String?) ?? '').trim();
        final size = (item['size'] as num?)?.toInt() ?? 0;
        if (aName.isEmpty || dlUrl.isEmpty) continue;
        final entry = ReleaseAssetInfo(
          name: aName,
          size: size,
          url: dlUrl,
          proxyUrl: '',
        );
        final lower = aName.toLowerCase();
        if (lower.endsWith('.dmg')) {
          if (macos == null || lower.contains('universal')) macos = entry;
        } else if ((lower.endsWith('.zip') && lower.contains('win')) || lower.endsWith('.exe')) {
          if (windows == null || lower.endsWith('.zip')) windows = entry;
        } else if (lower.endsWith('.apk')) {
          if (android == null || lower.contains('arm64')) android = entry;
        }
      }
    }

    return ReleaseInfo(
      hasRelease: true,
      version: version,
      tag: tag,
      name: name,
      notes: notes,
      publishedAt: publishedAt,
      htmlUrl: htmlUrl,
      macos: macos,
      windows: windows,
      android: android,
    );
  }
}

/// Cross-platform online updater supporting macOS (with TCC certificate-preserving upgrade),
/// Windows (in-place ZIP replacement), and Android (FileProvider APK install).
class AppUpdater extends ChangeNotifier {
  static const MethodChannel _androidUpdaterChannel =
      MethodChannel('com.zerobound/android_updater');

  bool _checking = false;
  bool _downloading = false;
  bool _installing = false;
  bool _checkedOnce = false;
  bool _disposed = false;
  ReleaseInfo? _latestRelease;
  double _downloadProgress = 0.0;
  int _downloadedBytes = 0;
  int _totalBytes = 0;
  String _statusText = '当前版本 $kAppVersionLabel';
  String? _error;

  bool get checking => _checking;
  bool get downloading => _downloading;
  bool get installing => _installing;
  bool get busy => _checking || _downloading || _installing;
  bool get checkedOnce => _checkedOnce;
  ReleaseInfo? get latestRelease => _latestRelease;
  double get downloadProgress => _downloadProgress;
  int get downloadedBytes => _downloadedBytes;
  int get totalBytes => _totalBytes;
  String get statusText => _statusText;
  String? get error => _error;

  bool get hasUpdate {
    final rel = _latestRelease;
    if (rel == null || !rel.hasRelease) return false;
    return compareSemver(rel.version, kAppVersion) > 0;
  }

  /// Checks Cloudflare Signal Worker (and falls back to GitHub Releases API) for newer versions.
  Future<bool> checkForUpdates({bool silent = false, bool forceRefresh = false}) async {
    if (_checking || _downloading || _installing) return hasUpdate;
    _checking = true;
    _error = null;
    if (!silent) {
      _statusText = '正在检查新版本...';
    }
    _safeNotify();

    try {
      ReleaseInfo? info = await _fetchWorkerManifest(forceRefresh: forceRefresh);
      info ??= await _fetchGitHubManifest();
      _checkedOnce = true;
      if (info == null) {
        _error = '暂时无法连接更新服务器，请检查网络后重试';
        _statusText = '检查更新失败';
        return false;
      }
      _latestRelease = info;
      if (hasUpdate) {
        _statusText = '发现新版本 ${info.displayVersion}';
      } else {
        _statusText = '当前已是最新版本 $kAppVersionLabel';
      }
      return hasUpdate;
    } on Object catch (err) {
      _checkedOnce = true;
      _error = '检查更新失败: $err';
      _statusText = '检查更新失败';
      return false;
    } finally {
      _checking = false;
      _safeNotify();
    }
  }

  Future<ReleaseInfo?> _fetchWorkerManifest({bool forceRefresh = false}) async {
    final url = forceRefresh ? '$kUpdateManifestUrl?refresh=1' : kUpdateManifestUrl;
    final json = await _getJson(url, timeout: const Duration(seconds: 8));
    if (json == null) return null;
    return ReleaseInfo.fromWorkerJson(json);
  }

  Future<ReleaseInfo?> _fetchGitHubManifest() async {
    final json = await _getJson(
      kGitHubLatestReleaseUrl,
      timeout: const Duration(seconds: 10),
      extraHeaders: const <String, String>{
        'Accept': 'application/vnd.github+json',
      },
    );
    if (json == null) return null;
    return ReleaseInfo.fromGitHubJson(json);
  }

  Future<Map<String, Object?>?> _getJson(
    String url, {
    required Duration timeout,
    Map<String, String> extraHeaders = const <String, String>{},
  }) async {
    final client = HttpClient()..connectionTimeout = timeout;
    try {
      final req = await client.getUrl(Uri.parse(url)).timeout(timeout);
      req.headers.set('User-Agent', 'ZeroBound-Client/$kAppVersion');
      for (final entry in extraHeaders.entries) {
        req.headers.set(entry.key, entry.value);
      }
      final resp = await req.close().timeout(timeout);
      if (resp.statusCode != 200) {
        await resp.drain<void>();
        return null;
      }
      final body = await resp.transform(utf8.decoder).join().timeout(timeout);
      final decoded = jsonDecode(body);
      if (decoded is Map<String, Object?>) return decoded;
      if (decoded is Map<Object?, Object?>) {
        return decoded.map<String, Object?>(
          (Object? k, Object? v) => MapEntry<String, Object?>(k.toString(), v),
        );
      }
      return null;
    } on Object {
      return null;
    } finally {
      client.close(force: true);
    }
  }

  /// Downloads the release package for the current OS and launches in-place upgrade.
  Future<bool> downloadAndInstallUpdate({
    Future<void> Function()? onBeforeExit,
  }) async {
    if (_downloading || _installing) return false;
    final rel = _latestRelease;
    final asset = rel?.assetForCurrentPlatform;
    if (rel == null || asset == null) {
      _error = '当前平台暂无可用安装包，请稍后再试';
      _safeNotify();
      return false;
    }

    _downloading = true;
    _installing = false;
    _error = null;
    _downloadProgress = 0.0;
    _downloadedBytes = 0;
    _totalBytes = asset.size;
    _statusText = '正在下载 ${rel.displayVersion} (${asset.name})...';
    _safeNotify();

    File? downloadedFile;
    try {
      final downloadDir = await _resolveDownloadDirectory();
      if (!downloadDir.existsSync()) {
        downloadDir.createSync(recursive: true);
      }
      final safeName = asset.name.replaceAll(RegExp(r'[^A-Za-z0-9._-]'), '_');
      final targetFile = File(p.join(downloadDir.path, safeName));
      if (targetFile.existsSync()) {
        try {
          targetFile.deleteSync();
        } on Object {
          // Overwrite in-place below.
        }
      }

      final candidates = <String>[
        if (asset.proxyUrl.isNotEmpty) asset.proxyUrl,
        if (asset.url.isNotEmpty) asset.url,
      ];

      Object? lastErr;
      var downloaded = false;
      for (final dlUrl in candidates) {
        try {
          await _downloadWithRangeResume(dlUrl, targetFile, expectedSize: asset.size);
          downloaded = true;
          break;
        } on Object catch (err) {
          lastErr = err;
        }
      }

      if (!downloaded || !targetFile.existsSync()) {
        throw StateError('安装包下载失败: ${lastErr ?? '网络异常'}');
      }

      final actualLen = targetFile.lengthSync();
      final expectedTotal = _totalBytes > 0 ? _totalBytes : asset.size;
      if (actualLen < 256 * 1024 || (expectedTotal > 0 && actualLen != expectedTotal)) {
        throw StateError('安装包大小校验不完整 ($actualLen / $expectedTotal 字节)，已取消安装');
      }

      downloadedFile = targetFile;
      _downloading = false;
      _installing = true;
      _downloadProgress = 1.0;
      _statusText = Platform.isAndroid
          ? '下载完成，正在调起系统安装器...'
          : '下载完成，正在覆盖升级并自动重启...';
      _safeNotify();

      if (Platform.isMacOS) {
        await _installMacOsDmg(targetFile, onBeforeExit: onBeforeExit);
      } else if (Platform.isWindows) {
        await _installWindowsZip(targetFile, onBeforeExit: onBeforeExit);
      } else if (Platform.isAndroid) {
        await _installAndroidApk(targetFile);
      } else {
        throw StateError('当前系统暂不支持自动覆盖升级');
      }
      return true;
    } on Object catch (err) {
      _error = err.toString().replaceFirst('Bad state: ', '');
      _statusText = '升级失败';
      if (downloadedFile != null && !Platform.isAndroid) {
        try {
          if (downloadedFile.existsSync()) downloadedFile.deleteSync();
        } on Object {
          // Best-effort cleanup.
        }
      }
      return false;
    } finally {
      _downloading = false;
      _installing = false;
      _safeNotify();
    }
  }

  Future<Directory> _resolveDownloadDirectory() async {
    if (Platform.isAndroid) {
      try {
        final dirPath = await _androidUpdaterChannel.invokeMethod<String>('getUpdateCacheDir');
        if (dirPath != null && dirPath.isNotEmpty) {
          return Directory(dirPath);
        }
      } on Object {
        // Fallback to system temp.
      }
    }
    return Directory(p.join(Directory.systemTemp.path, 'zerobound_updates'));
  }

  static ({int start, int end, int? total})? _parseContentRange(String? header) {
    if (header == null) return null;
    final match = RegExp(r'^bytes\s+(\d+)-(\d+)/(\d+|\*)$').firstMatch(header.trim());
    if (match == null) return null;
    final start = int.tryParse(match.group(1) ?? '');
    final end = int.tryParse(match.group(2) ?? '');
    final totalRaw = match.group(3);
    final total = (totalRaw != null && totalRaw != '*') ? int.tryParse(totalRaw) : null;
    if (start == null || end == null || end < start) return null;
    return (start: start, end: end, total: total);
  }

  /// Downloads an update package in resilient 4 MiB HTTP `Range` chunks with up to 4 retries per
  /// chunk so Cloudflare Worker proxy streams & mobile networks NEVER fail from long-stream resets.
  Future<void> _downloadWithRangeResume(
    String url,
    File targetFile, {
    required int expectedSize,
  }) async {
    const int chunkBytes = 4 * 1024 * 1024;
    const int maxChunkRetries = 4;
    const int maxPackageBytes = 256 * 1024 * 1024;

    if (targetFile.existsSync()) {
      try {
        targetFile.deleteSync();
      } on Object {
        // Recreate below.
      }
    }

    var total = expectedSize;
    var received = 0;
    var lastNotifyMs = 0;
    _totalBytes = total;
    _downloadedBytes = 0;
    _downloadProgress = 0.0;
    _safeNotify();

    // If total size is unknown, fall back to single-stream download with retries.
    if (total <= 0) {
      await _streamSinglePassWithRetry(url, targetFile, expectedSize: expectedSize);
      return;
    }

    var chunkIterations = 0;
    final int maxChunks = (total ~/ chunkBytes) + 32;

    while (received < total) {
      chunkIterations++;
      if (chunkIterations > maxChunks) {
        throw StateError('分片下载次数超出上限 ($chunkIterations)');
      }
      final int rangeEnd = math.min(received + chunkBytes - 1, total - 1);
      var chunkDone = false;
      Object? lastErr;

      for (var attempt = 0; attempt < maxChunkRetries; attempt++) {
        final client = HttpClient()
          ..connectionTimeout = const Duration(seconds: 20)
          ..idleTimeout = const Duration(seconds: 20);
        try {
          final HttpClientRequest req =
              await client.getUrl(Uri.parse(url)).timeout(const Duration(seconds: 20));
          req.headers.set('User-Agent', 'ZeroBound-Updater/$kAppVersion');
          req.headers.set('Accept-Encoding', 'identity');
          req.headers.set('Connection', 'close');
          req.headers.set('Range', 'bytes=$received-$rangeEnd');
          final HttpClientResponse resp = await req.close().timeout(const Duration(seconds: 30));

          if (resp.statusCode == 206) {
            final parsedCr = _parseContentRange(resp.headers.value('content-range'));
            if (parsedCr == null || parsedCr.start != received) {
              await resp.drain<void>();
              throw StateError(
                'Content-Range 偏移不匹配 (${resp.headers.value('content-range') ?? 'missing'}, expected $received)',
              );
            }
            if (parsedCr.total != null) {
              final crTotal = parsedCr.total!;
              if (crTotal <= 0 || crTotal > maxPackageBytes || crTotal < received) {
                await resp.drain<void>();
                throw StateError('Content-Range 总长度异常 ($crTotal)');
              }
              total = crTotal;
              _totalBytes = total;
            }
            final int expectedLen = parsedCr.end - parsedCr.start + 1;
            if (expectedLen <= 0 || expectedLen > chunkBytes) {
              await resp.drain<void>();
              throw StateError('分片声明长度越界 ($expectedLen)');
            }
            final buffer = <int>[];
            await for (final part in resp.timeout(const Duration(seconds: 25))) {
              buffer.addAll(part);
              if (buffer.length > expectedLen) {
                throw StateError('分片超出声明长度 (${buffer.length}/$expectedLen)');
              }
              final nowMs = DateTime.now().millisecondsSinceEpoch;
              if (nowMs - lastNotifyMs >= 120) {
                lastNotifyMs = nowMs;
                final cur = received + buffer.length;
                _downloadedBytes = cur;
                _downloadProgress = (cur / total).clamp(0.0, 0.99);
                _safeNotify();
              }
            }
            if (buffer.length != expectedLen ||
                (resp.contentLength > 0 && buffer.length != resp.contentLength)) {
              throw StateError('分片长度不完整 (${buffer.length}/$expectedLen)');
            }
            final raf = targetFile.openSync(mode: FileMode.append);
            try {
              raf.writeFromSync(buffer);
            } finally {
              raf.closeSync();
            }
            received += buffer.length;
            _downloadedBytes = received;
            _downloadProgress = (received / total).clamp(0.0, 1.0);
            _safeNotify();
            chunkDone = true;
            break;
          } else if (resp.statusCode == 200) {
            // Upstream ignored Range: write entire body cleanly from byte 0, verify exact length,
            // and return immediately so mismatched/truncated bodies retry instead of looping.
            final respTotal = resp.contentLength > 0 ? resp.contentLength : total;
            if (respTotal > 0) {
              _totalBytes = respTotal;
            }
            final sink = targetFile.openWrite(mode: FileMode.write);
            var fullGot = 0;
            try {
              await for (final part in resp.timeout(const Duration(seconds: 30))) {
                sink.add(part);
                fullGot += part.length;
                final nowMs = DateTime.now().millisecondsSinceEpoch;
                if (nowMs - lastNotifyMs >= 120) {
                  lastNotifyMs = nowMs;
                  _downloadedBytes = fullGot;
                  if (respTotal > 0) {
                    _downloadProgress = (fullGot / respTotal).clamp(0.0, 0.99);
                  }
                  _safeNotify();
                }
              }
              await sink.flush();
            } finally {
              await sink.close();
            }
            if (fullGot <= 0 ||
                (resp.contentLength > 0 && fullGot != resp.contentLength) ||
                (expectedSize > 0 && fullGot != expectedSize)) {
              throw StateError('完整下载长度异常 ($fullGot/$respTotal)');
            }
            _downloadedBytes = fullGot;
            _downloadProgress = 1.0;
            _safeNotify();
            return;
          } else {
            await resp.drain<void>();
            throw StateError('HTTP ${resp.statusCode}');
          }
        } on Object catch (err) {
          lastErr = err;
          if (attempt + 1 < maxChunkRetries) {
            await Future<void>.delayed(Duration(milliseconds: 500 * (attempt + 1)));
          }
        } finally {
          client.close(force: true);
        }
      }

      if (!chunkDone) {
        throw StateError('下载中断: ${lastErr ?? '网络超时'}');
      }
    }
  }

  Future<void> _streamSinglePassWithRetry(
    String url,
    File targetFile, {
    required int expectedSize,
  }) async {
    Object? lastErr;
    for (var attempt = 0; attempt < 3; attempt++) {
      final client = HttpClient()
        ..connectionTimeout = const Duration(seconds: 20)
        ..idleTimeout = const Duration(seconds: 20);
      try {
        final HttpClientRequest req =
            await client.getUrl(Uri.parse(url)).timeout(const Duration(seconds: 20));
        req.headers.set('User-Agent', 'ZeroBound-Updater/$kAppVersion');
        req.headers.set('Accept-Encoding', 'identity');
        req.headers.set('Connection', 'close');
        final HttpClientResponse resp = await req.close().timeout(const Duration(seconds: 30));
        if (resp.statusCode != 200) {
          await resp.drain<void>();
          throw StateError('HTTP ${resp.statusCode}');
        }
        final total = resp.contentLength > 0 ? resp.contentLength : expectedSize;
        _totalBytes = total;
        _downloadedBytes = 0;
        _downloadProgress = 0.0;
        _safeNotify();

        final sink = targetFile.openWrite(mode: FileMode.write);
        var received = 0;
        var lastNotifyMs = 0;
        try {
          await for (final chunk in resp.timeout(const Duration(seconds: 30))) {
            sink.add(chunk);
            received += chunk.length;
            final nowMs = DateTime.now().millisecondsSinceEpoch;
            if (nowMs - lastNotifyMs >= 120) {
              lastNotifyMs = nowMs;
              _downloadedBytes = received;
              if (total > 0) {
                _downloadProgress = (received / total).clamp(0.0, 0.99);
              }
              _safeNotify();
            }
          }
          await sink.flush();
        } finally {
          await sink.close();
        }
        if (received <= 0 ||
            (resp.contentLength > 0 && received != resp.contentLength) ||
            (total > 0 && received != total)) {
          throw StateError('下载长度不完整 ($received/$total)');
        }
        _downloadedBytes = received;
        _downloadProgress = 1.0;
        _safeNotify();
        return;
      } on Object catch (err) {
        lastErr = err;
        if (attempt + 1 < 3) {
          await Future<void>.delayed(Duration(milliseconds: 600 * (attempt + 1)));
        }
      } finally {
        client.close(force: true);
      }
    }
    throw StateError('下载失败: ${lastErr ?? '网络异常'}');
  }

  String _detectMacTargetAppPath() {
    var cur = File(Platform.resolvedExecutable).parent;
    for (var i = 0; i < 6; i++) {
      if (cur.path.endsWith('.app')) {
        // Avoid writing back into a read-only mounted DMG volume.
        if (cur.path.startsWith('/Volumes/')) {
          return '/Applications/ZeroBound.app';
        }
        return cur.path;
      }
      final parent = cur.parent;
      if (parent.path == cur.path) break;
      cur = parent;
    }
    return '/Applications/ZeroBound.app';
  }

  static String _shQuote(String s) => "'${s.replaceAll("'", "'\"'\"'")}'";

  Future<void> _installMacOsDmg(
    File dmgFile, {
    Future<void> Function()? onBeforeExit,
  }) async {
    final targetApp = _detectMacTargetAppPath();
    final scriptFile = File(p.join(Directory.systemTemp.path, 'zb_macos_upgrade_$pid.sh'));
    final mountPoint = p.join(Directory.systemTemp.path, 'zb_dmg_mnt_$pid');

    // Detached shell updater:
    // 1. Waits for current ZeroBound process exit & stops zb-agent.
    // 2. Mounts DMG, swaps .app atomically via ditto (with rollback on error).
    // 3. Preserves macOS TCC permissions:
    //    - If the new release DMG carries an official non-adhoc certificate signature, keep it
    //      intact (constant Designated Requirement across versions for ALL users).
    //    - If the new release DMG is ad-hoc signed, inspect the previous installed app's local
    //      Keychain signing identity (or "ZeroBound Local Signer") and re-sign with it so
    //      macOS Screen Recording & Accessibility permissions stay bound without re-granting.
    final script = '''#!/bin/sh
set -eu
LOG_FILE="/tmp/zb_macos_upgrade.log"
exec >"\$LOG_FILE" 2>&1
PARENT_PID=$pid
DMG_PATH=${_shQuote(dmgFile.path)}
TARGET_APP=${_shQuote(targetApp)}
MNT_DIR=${_shQuote(mountPoint)}
BACKUP_APP="\${TARGET_APP}.zb-prev"

# Wait up to 15s for the UI process to exit cleanly
i=0
while [ \$i -lt 30 ]; do
  if ! kill -0 "\$PARENT_PID" 2>/dev/null; then
    break
  fi
  sleep 0.5
  i=\$((i + 1))
done
pkill -x zb-agent 2>/dev/null || true
pkill -x zb_ui 2>/dev/null || true
sleep 0.3

# Record current app's non-adhoc Authority (if signed locally or with developer cert)
OLD_AUTH=""
if [ -d "\$TARGET_APP" ]; then
  OLD_AUTH=\$(codesign -dvvv "\$TARGET_APP" 2>&1 | sed -n 's/^Authority=//p' | head -n 1 || true)
fi

mkdir -p "\$MNT_DIR"
cleanup() {
  hdiutil detach "\$MNT_DIR" -force >/dev/null 2>&1 || true
  rmdir "\$MNT_DIR" >/dev/null 2>&1 || true
  rm -f "\$DMG_PATH" "\$0" >/dev/null 2>&1 || true
}
trap cleanup EXIT

hdiutil attach "\$DMG_PATH" -nobrowse -readonly -mountpoint "\$MNT_DIR" >/dev/null
SRC_APP="\$MNT_DIR/ZeroBound.app"
if [ ! -d "\$SRC_APP" ]; then
  SRC_APP=\$(find "\$MNT_DIR" -maxdepth 2 -name "*.app" -type d | head -n 1 || true)
fi
if [ -z "\$SRC_APP" ] || [ ! -d "\$SRC_APP" ]; then
  echo "ZeroBound.app not found inside DMG"
  exit 1
fi

NEW_IS_ADHOC=0
if codesign -dv "\$SRC_APP" 2>&1 | grep -q 'Signature=adhoc'; then
  NEW_IS_ADHOC=1
fi

rm -rf "\$BACKUP_APP"
if [ -d "\$TARGET_APP" ]; then
  mv "\$TARGET_APP" "\$BACKUP_APP"
fi

if ! ditto "\$SRC_APP" "\$TARGET_APP"; then
  rm -rf "\$TARGET_APP"
  if [ -d "\$BACKUP_APP" ]; then
    mv "\$BACKUP_APP" "\$TARGET_APP"
  fi
  exit 1
fi

xattr -dr com.apple.quarantine "\$TARGET_APP" >/dev/null 2>&1 || true

# Preserve local Keychain code-signing identity when installing an ad-hoc DMG so macOS TCC never resets
if [ "\$NEW_IS_ADHOC" -eq 1 ]; then
  SIGN_ID=""
  if [ -n "\$OLD_AUTH" ] && security find-identity -v -p codesigning 2>/dev/null | grep -Fq "\"\$OLD_AUTH\""; then
    SIGN_ID="\$OLD_AUTH"
  elif security find-identity -v -p codesigning 2>/dev/null | grep -Fq '"ZeroBound Local Signer"'; then
    SIGN_ID="ZeroBound Local Signer"
  fi
  if [ -n "\$SIGN_ID" ]; then
    if [ -f "\$TARGET_APP/Contents/Frameworks/libzb_ffi.dylib" ]; then
      codesign --force --sign "\$SIGN_ID" --timestamp=none "\$TARGET_APP/Contents/Frameworks/libzb_ffi.dylib" || true
    fi
    if [ -f "\$TARGET_APP/Contents/MacOS/zb-agent" ]; then
      codesign --force --sign "\$SIGN_ID" --timestamp=none "\$TARGET_APP/Contents/MacOS/zb-agent" || true
    fi
    codesign --force --deep --sign "\$SIGN_ID" --timestamp=none "\$TARGET_APP" || true
  fi
fi

rm -rf "\$BACKUP_APP"
open -n "\$TARGET_APP"
''';

    scriptFile.writeAsStringSync(script, flush: true);
    await Process.run('chmod', <String>['+x', scriptFile.path]);
    await Process.start(
      '/bin/sh',
      <String>[scriptFile.path],
      mode: ProcessStartMode.detached,
    );

    if (onBeforeExit != null) {
      await onBeforeExit();
    }
    exit(0);
  }

  static String _psQuote(String s) => "'${s.replaceAll("'", "''")}'";

  Future<void> _installWindowsZip(
    File zipFile, {
    Future<void> Function()? onBeforeExit,
  }) async {
    final installDir = File(Platform.resolvedExecutable).parent.path;
    final scriptFile = File(p.join(Directory.systemTemp.path, 'zb_win_upgrade_$pid.ps1'));
    final stageDir = p.join(Directory.systemTemp.path, 'zb_win_stage_$pid');
    final logFile = p.join(Directory.systemTemp.path, 'zb_win_upgrade.log');
    final psExe = p.join(
      Platform.environment['SystemRoot'] ?? r'C:\Windows',
      'System32',
      'WindowsPowerShell',
      'v1.0',
      'powershell.exe',
    );
    final psExecutable = File(psExe).existsSync() ? psExe : 'powershell.exe';

    final ps = '''
\$ErrorActionPreference = "Stop"
\$ParentPid = $pid
\$ZipPath = ${_psQuote(zipFile.path)}
\$InstallDir = (${_psQuote(installDir)}).TrimEnd('\\')
\$StageDir = (${_psQuote(stageDir)}).TrimEnd('\\')
\$LogPath = ${_psQuote(logFile)}
\$HadServiceRunning = \$false

function Write-Log(\$msg) {
  try { Add-Content -LiteralPath \$LogPath -Value ("[\$(Get-Date -Format 'HH:mm:ss')] " + \$msg) -Encoding UTF8 } catch {}
}

function Notify-ShellIcons() {
  try {
    Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class ZbShellNotify {
  [DllImport("shell32.dll")]
  public static extern void SHChangeNotify(int wEventId, uint uFlags, IntPtr dwItem1, IntPtr dwItem2);
}
"@ -ErrorAction SilentlyContinue
    [ZbShellNotify]::SHChangeNotify(0x08000000, 0x0000, [IntPtr]::Zero, [IntPtr]::Zero)
  } catch {}
}

function Show-UpgradeError(\$detail) {
  try {
    Add-Type -AssemblyName PresentationFramework -ErrorAction SilentlyContinue
    [System.Windows.MessageBox]::Show(
      "ZeroBound 自动升级失败，已保留旧版本并尝试重新启动。`n`n原因：\$detail`n日志：\$LogPath",
      "ZeroBound 更新失败",
      [System.Windows.MessageBoxButton]::OK,
      [System.Windows.MessageBoxImage]::Warning
    ) | Out-Null
  } catch {}
}

try {
  Write-Log "Starting Windows upgrade to \$InstallDir (zip=\$ZipPath)"
  for (\$i = 0; \$i -lt 30; \$i++) {
    if (-not (Get-Process -Id \$ParentPid -ErrorAction SilentlyContinue)) { break }
    Start-Sleep -Milliseconds 250
  }

  # 1. Stop Session 0 ZeroBoundService FIRST so it cannot respawn SYSTEM zb-agent.exe during copy
  try {
    \$svc = Get-Service -Name "ZeroBoundService" -ErrorAction SilentlyContinue
    if (\$svc -and \$svc.Status -ne "Stopped") {
      \$HadServiceRunning = \$true
      Write-Log "Stopping ZeroBoundService..."
      Stop-Service -Name "ZeroBoundService" -Force -ErrorAction SilentlyContinue
      & sc.exe stop ZeroBoundService | Out-Null
      for (\$w = 0; \$w -lt 20; \$w++) {
        \$cur = Get-Service -Name "ZeroBoundService" -ErrorAction SilentlyContinue
        if (-not \$cur -or \$cur.Status -eq "Stopped") { break }
        Start-Sleep -Milliseconds 250
      }
    }
  } catch {}

  # 2. Force-terminate any lingering ZeroBound / zb-agent / zb-service processes so DLL handles release
  try {
    \$ErrorActionPreference = "Continue"
    Get-Process -Name "ZeroBound","zb-agent","zb-service" -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
    & taskkill.exe /F /IM zb-service.exe /IM zb-agent.exe /IM ZeroBound.exe 2>\$null | Out-Null
    & sc.exe stop ZeroBoundService 2>\$null | Out-Null
  } catch {}
  \$ErrorActionPreference = "Stop"
  Start-Sleep -Milliseconds 700

  # 3. Extract using .NET ZipFile (far more resilient than PS 5.1 Expand-Archive on long paths & AV locks)
  if (Test-Path -LiteralPath \$StageDir) { Remove-Item -LiteralPath \$StageDir -Recurse -Force }
  New-Item -ItemType Directory -Path \$StageDir -Force | Out-Null
  Add-Type -AssemblyName System.IO.Compression.FileSystem
  [System.IO.Compression.ZipFile]::ExtractToDirectory(\$ZipPath, \$StageDir)

  \$exeHit = Get-ChildItem -LiteralPath \$StageDir -Filter "ZeroBound.exe" -Recurse | Select-Object -First 1
  if (-not \$exeHit) { throw "ZeroBound.exe not found in update archive" }
  \$sourceRoot = \$exeHit.Directory.FullName.TrimEnd('\\')
  Write-Log "Extracted source root: \$sourceRoot"

  # 4. Copy updated runtime with robocopy + -LiteralPath fallback (safe with brackets/CJK paths)
  \$copied = \$false
  if (Get-Command robocopy.exe -ErrorAction SilentlyContinue) {
    & robocopy.exe \$sourceRoot \$InstallDir /E /IS /IT /R:8 /W:1 /NFL /NDL /NJH /NJS | Out-Null
    if (\$LASTEXITCODE -lt 8) { \$copied = \$true }
    Write-Log "robocopy exit=\$LASTEXITCODE copied=\$copied"
  }
  if (-not \$copied) {
    for (\$attempt = 0; \$attempt -lt 8; \$attempt++) {
      try {
        Get-ChildItem -LiteralPath \$sourceRoot -Force | ForEach-Object {
          Copy-Item -LiteralPath \$_.FullName -Destination \$InstallDir -Recurse -Force
        }
        \$copied = \$true
        break
      } catch {
        if (\$attempt -eq 7) { throw }
        Start-Sleep -Milliseconds 700
      }
    }
  }

  # 5. Flush Explorer/Taskbar IconCache and restart ZeroBoundService if it was active before upgrade
  Notify-ShellIcons
  if (\$HadServiceRunning) {
    try {
      Write-Log "Restarting ZeroBoundService..."
      Start-Service -Name "ZeroBoundService" -ErrorAction SilentlyContinue
    } catch {}
  }

  Start-Process -FilePath (Join-Path \$InstallDir "ZeroBound.exe") -WorkingDirectory \$InstallDir
  Write-Log "Relaunched ZeroBound.exe successfully"
  Remove-Item -LiteralPath \$ZipPath -Force -ErrorAction SilentlyContinue
} catch {
  \$errMsg = \$_.Exception.Message
  Write-Log ("UPGRADE_ERROR: " + \$errMsg)
  if (\$HadServiceRunning) {
    try { Start-Service -Name "ZeroBoundService" -ErrorAction SilentlyContinue } catch {}
  }
  Show-UpgradeError \$errMsg
  try {
    \$oldExe = Join-Path \$InstallDir "ZeroBound.exe"
    if (Test-Path -LiteralPath \$oldExe) {
      Start-Process -FilePath \$oldExe -WorkingDirectory \$InstallDir
    }
  } catch {}
} finally {
  Remove-Item -LiteralPath \$StageDir -Recurse -Force -ErrorAction SilentlyContinue
  Remove-Item -LiteralPath \$MyInvocation.MyCommand.Path -Force -ErrorAction SilentlyContinue
}
''';

    // CRITICAL: Write UTF-8 WITH BOM (EF BB BF) so Windows PowerShell 5.1 reads non-ASCII /
    // Chinese install & %TEMP% paths accurately instead of falling back to GBK/ANSI!
    final bomBytes = <int>[0xEF, 0xBB, 0xBF, ...utf8.encode(ps)];
    scriptFile.writeAsBytesSync(bomBytes, flush: true);
    await Process.start(
      psExecutable,
      <String>[
        '-NoProfile',
        '-NonInteractive',
        '-ExecutionPolicy',
        'Bypass',
        '-WindowStyle',
        'Hidden',
        '-File',
        scriptFile.path,
      ],
      mode: ProcessStartMode.detached,
    );
    await Future<void>.delayed(const Duration(milliseconds: 180));

    if (onBeforeExit != null) {
      await onBeforeExit();
    }
    exit(0);
  }

  Future<void> _installAndroidApk(File apkFile) async {
    final res = await _androidUpdaterChannel.invokeMethod<Map<Object?, Object?>>(
      'installApk',
      <String, Object>{'path': apkFile.path},
    );
    final needsPerm = (res?['needsPermission'] as bool?) ?? false;
    if (needsPerm) {
      _statusText = '请在系统设置中允许 ZeroBound 安装更新包，返回后再次点击立即升级';
      _safeNotify();
      return;
    }
    _statusText = '已拉起 Android 系统安装界面，请确认安装';
    _safeNotify();
  }

  void _safeNotify() {
    if (!_disposed) {
      notifyListeners();
    }
  }

  @override
  void dispose() {
    _disposed = true;
    super.dispose();
  }
}
