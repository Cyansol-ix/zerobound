import 'dart:convert';
import 'dart:io' show Directory, File, pid;
import 'dart:typed_data';

import 'package:path/path.dart' as p;

import 'viewer_prefs.dart';

/// Maximum image payload allowed for wire transfer to the remote host (`2 MiB`).
const int kMaxPrivacyScreensaverImageBytes = 2 * 1024 * 1024;

/// Remote host privacy mode options aligned with `zb_proto::PrivacyMode`.
enum HostPrivacyMode {
  disabled(0, '不启用'),
  blankDisplay(1, '关闭显示屏'),
  screensaver(2, '隐私屏保');

  const HostPrivacyMode(this.wireValue, this.label);

  final int wireValue;
  final String label;

  bool get isActive => this != HostPrivacyMode.disabled;

  static HostPrivacyMode fromWire(int raw) {
    for (final mode in HostPrivacyMode.values) {
      if (mode.wireValue == raw) return mode;
    }
    return HostPrivacyMode.disabled;
  }
}

/// Built-in & custom visual styles aligned with `zb_proto::PrivacyScreensaverStyle`.
enum PrivacyScreensaverPreset {
  obsidianShield(0, '曜黑防窥护盾', 'ZeroBound 隐私防窥保护中'),
  systemMaintenance(1, '系统维护中', '系统正在执行远程维护，请勿关闭电源'),
  focusWave(2, '极简专注幕布', '专注隐私屏保已开启'),
  customImage(3, '自定义图片', '自定义隐私屏保');

  const PrivacyScreensaverPreset(this.wireValue, this.label, this.defaultCaption);

  final int wireValue;
  final String label;
  final String defaultCaption;

  static PrivacyScreensaverPreset fromWire(int raw) {
    for (final preset in PrivacyScreensaverPreset.values) {
      if (preset.wireValue == raw) return preset;
    }
    return PrivacyScreensaverPreset.obsidianShield;
  }
}

/// Persisted custom privacy screensaver settings saved in `privacy_prefs.json`.
class PrivacyScreensaverConfig {
  const PrivacyScreensaverConfig({
    this.preset = PrivacyScreensaverPreset.obsidianShield,
    this.customImagePath = '',
    this.customCaption = '',
    this.blockLocalInput = true,
  });

  final PrivacyScreensaverPreset preset;
  final String customImagePath;
  final String customCaption;
  final bool blockLocalInput;

  PrivacyScreensaverConfig copyWith({
    PrivacyScreensaverPreset? preset,
    String? customImagePath,
    String? customCaption,
    bool? blockLocalInput,
  }) {
    return PrivacyScreensaverConfig(
      preset: preset ?? this.preset,
      customImagePath: customImagePath ?? this.customImagePath,
      customCaption: customCaption ?? this.customCaption,
      blockLocalInput: blockLocalInput ?? this.blockLocalInput,
    );
  }

  /// Packs `(mode, style, flags)` into the compact 32-bit `a` parameter for `INPUT_SET_PRIVACY_MODE (13)`.
  int packControlArgA(HostPrivacyMode mode) {
    var flags = 0x02; // PRIVACY_FLAG_PREFER_IDD_BLACKOUT
    if (blockLocalInput) {
      flags |= 0x01; // PRIVACY_FLAG_BLOCK_LOCAL_INPUT
    }
    return (mode.wireValue & 0xFF) |
        ((preset.wireValue & 0xFF) << 8) |
        ((flags & 0xFF) << 16);
  }

  /// Encodes the `FRAME_TYPE_PRIVACY_CONFIG (0x09)` payload:
  /// `[style_id: u8][flags: u8][caption_len: u16 LE][caption_utf8][optional validated image_bytes]`.
  Uint8List encodeWireConfigPayload({Uint8List? imageBytesOverride}) {
    final sanitizedCaption = sanitizeCaption(customCaption);
    final captionBytes = truncateUtf8Bytes(sanitizedCaption, 128);
    final cappedCaptionLen = captionBytes.length;

    Uint8List? imgBytes = imageBytesOverride;
    if (imgBytes == null &&
        preset == PrivacyScreensaverPreset.customImage &&
        customImagePath.isNotEmpty) {
      imgBytes = readValidatedImageBytesSync(customImagePath);
    }
    if (imgBytes != null && detectImageExtension(imgBytes) == null) {
      imgBytes = null;
    }

    final totalLen = 4 + cappedCaptionLen + (imgBytes?.length ?? 0);
    final out = Uint8List(totalLen);
    final bd = ByteData.sublistView(out);
    out[0] = preset.wireValue & 0xFF;
    out[1] = blockLocalInput ? 0x01 : 0x00;
    bd.setUint16(2, cappedCaptionLen, Endian.little);
    if (cappedCaptionLen > 0) {
      out.setRange(4, 4 + cappedCaptionLen, captionBytes);
    }
    if (imgBytes != null && imgBytes.isNotEmpty) {
      out.setRange(4 + cappedCaptionLen, totalLen, imgBytes);
    }
    return out;
  }

  Map<String, Object> toJson() => <String, Object>{
        'preset': preset.wireValue,
        'customImagePath': customImagePath,
        'customCaption': sanitizeCaption(customCaption),
        'blockLocalInput': blockLocalInput,
      };

  static PrivacyScreensaverConfig fromJson(Map<String, Object?> json) {
    final presetRaw = (json['preset'] as num?)?.toInt() ?? 0;
    final imgPath = (json['customImagePath'] as String?)?.trim() ?? '';
    final safePath = isSafeLocalPath(imgPath) ? imgPath : '';
    final caption = sanitizeCaption((json['customCaption'] as String?) ?? '');
    return PrivacyScreensaverConfig(
      preset: PrivacyScreensaverPreset.fromWire(presetRaw),
      customImagePath: safePath,
      customCaption: caption,
      blockLocalInput: (json['blockLocalInput'] as bool?) ?? true,
    );
  }

  static String sanitizeCaption(String raw) {
    final cleaned = raw.replaceAll(RegExp(r'[\x00-\x1F\x7F]'), '').trim();
    return cleaned.length <= 64 ? cleaned : cleaned.substring(0, 64);
  }

  /// Truncates [input] on valid Unicode scalar value (rune) boundaries so the encoded
  /// UTF-8 byte sequence never exceeds [maxBytes] and never splits a multi-byte CJK/emoji rune.
  static List<int> truncateUtf8Bytes(String input, int maxBytes) {
    if (input.isEmpty || maxBytes <= 0) return const <int>[];
    final out = <int>[];
    for (final rune in input.runes) {
      final encoded = utf8.encode(String.fromCharCode(rune));
      if (out.length + encoded.length > maxBytes) break;
      out.addAll(encoded);
    }
    return out;
  }

  static bool isSafeLocalPath(String path) {
    if (path.isEmpty || path.length > 1024) return false;
    if (path.contains('\x00') || path.contains('\n') || path.contains('\r')) return false;
    final parts = p.split(path);
    if (parts.contains('..')) return false;
    final ext = p.extension(path).toLowerCase();
    return ext == '.png' || ext == '.jpg' || ext == '.jpeg' || ext == '.bmp' || ext == '.webp';
  }

  /// Validates PNG / JPEG / BMP / WebP magic header and `<= 2 MiB` cap.
  static String? detectImageExtension(Uint8List bytes) {
    if (bytes.length < 12 || bytes.length > kMaxPrivacyScreensaverImageBytes) {
      return null;
    }
    if (bytes[0] == 0x89 && bytes[1] == 0x50 && bytes[2] == 0x4E && bytes[3] == 0x47) {
      return 'png';
    }
    if (bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF) {
      return 'jpg';
    }
    if (bytes[0] == 0x42 && bytes[1] == 0x4D) {
      return 'bmp';
    }
    if (bytes[0] == 0x52 &&
        bytes[1] == 0x49 &&
        bytes[2] == 0x46 &&
        bytes[3] == 0x46 &&
        bytes[8] == 0x57 &&
        bytes[9] == 0x45 &&
        bytes[10] == 0x42 &&
        bytes[11] == 0x50) {
      return 'webp';
    }
    return null;
  }

  static Uint8List? readValidatedImageBytesSync(String path) {
    if (!isSafeLocalPath(path)) return null;
    try {
      final file = File(path);
      if (!file.existsSync()) return null;
      final len = file.lengthSync();
      if (len < 12 || len > kMaxPrivacyScreensaverImageBytes) return null;
      final bytes = file.readAsBytesSync();
      if (detectImageExtension(bytes) == null) return null;
      return bytes;
    } on Object {
      return null;
    }
  }
}

/// Atomic local store for `privacy_prefs.json` and staged custom screensaver image copies.
class PrivacyPrefsStore {
  static File? _prefsFile({String? baseDirOverride}) {
    final base = baseDirOverride ?? ViewerPrefs.resolveAppDataDir();
    if (base == null || base.isEmpty) return null;
    return File(p.join(base, 'privacy_prefs.json'));
  }

  static PrivacyScreensaverConfig loadSync({String? baseDirOverride}) {
    try {
      final file = _prefsFile(baseDirOverride: baseDirOverride);
      if (file == null || !file.existsSync()) {
        return const PrivacyScreensaverConfig();
      }
      final decoded = jsonDecode(file.readAsStringSync());
      if (decoded is Map<String, Object?>) {
        return PrivacyScreensaverConfig.fromJson(decoded);
      }
      if (decoded is Map<Object?, Object?>) {
        return PrivacyScreensaverConfig.fromJson(
          decoded.map<String, Object?>(
            (Object? k, Object? v) => MapEntry<String, Object?>(k.toString(), v),
          ),
        );
      }
    } on Object {
      // Fall back cleanly to defaults.
    }
    return const PrivacyScreensaverConfig();
  }

  static void saveSync(PrivacyScreensaverConfig cfg, {String? baseDirOverride}) {
    try {
      final file = _prefsFile(baseDirOverride: baseDirOverride);
      if (file == null) return;
      final dir = Directory(file.parent.path);
      if (!dir.existsSync()) {
        dir.createSync(recursive: true);
      }
      final tmp = File('${file.path}.tmp.$pid.${DateTime.now().microsecondsSinceEpoch}');
      try {
        tmp.writeAsStringSync(jsonEncode(cfg.toJson()), flush: true);
        tmp.renameSync(file.path);
      } on Object {
        try {
          if (tmp.existsSync()) tmp.deleteSync();
        } on Object {
          // Best-effort cleanup.
        }
        rethrow;
      }
    } on Object {
      // Non-fatal in read-only environments.
    }
  }

  /// Validates and copies a user-selected image into AppData for durable offline persistence.
  /// Returns the copied file path on success, or an error message if invalid/oversized.
  static ({String? savedPath, String? error}) importCustomImageSync(
    String sourcePath, {
    String? baseDirOverride,
  }) {
    final trimmed = sourcePath.trim();
    if (!PrivacyScreensaverConfig.isSafeLocalPath(trimmed)) {
      return (savedPath: null, error: '仅支持本地 PNG / JPG / BMP / WebP 图片路径，且不允许包含上级目录跳转');
    }
    final file = File(trimmed);
    if (!file.existsSync()) {
      return (savedPath: null, error: '所选图片文件不存在');
    }
    final size = file.lengthSync();
    if (size > kMaxPrivacyScreensaverImageBytes) {
      return (savedPath: null, error: '图片体积超过 2 MB 上限，请选择更小的图片');
    }
    final bytes = file.readAsBytesSync();
    final ext = PrivacyScreensaverConfig.detectImageExtension(bytes);
    if (ext == null) {
      return (savedPath: null, error: '图片格式校验失败，请选择有效的 PNG / JPG / BMP / WebP 图片');
    }
    final base = baseDirOverride ?? ViewerPrefs.resolveAppDataDir();
    if (base == null || base.isEmpty) {
      return (savedPath: trimmed, error: null);
    }
    try {
      final dir = Directory(base);
      if (!dir.existsSync()) {
        dir.createSync(recursive: true);
      }
      final dst = File(p.join(base, 'privacy_screensaver.$ext'));
      final tmp = File('${dst.path}.tmp.$pid.${DateTime.now().microsecondsSinceEpoch}');
      tmp.writeAsBytesSync(bytes, flush: true);
      tmp.renameSync(dst.path);
      return (savedPath: dst.path, error: null);
    } on Object catch (e) {
      return (savedPath: null, error: '保存自定义屏保图片失败: $e');
    }
  }
}
