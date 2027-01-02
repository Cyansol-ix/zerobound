import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:path/path.dart' as p;
import 'package:zb_ui/core/privacy_mode_prefs.dart';
import 'package:zb_ui/core/viewer_prefs.dart';

void main() {
  group('V014-B4 high-refresh ViewerPrefs', () {
    test('supports 144Hz / 240Hz and vrrLowLatencyEnabled round-trip', () {
      const prefs = ViewerPrefs(
        followHostResolution: false,
        width: 1920,
        height: 1080,
        fps: 240,
        quality: 95,
        vrrLowLatencyEnabled: true,
      );
      final roundTrip = ViewerPrefs.fromJson(prefs.toJson());
      expect(roundTrip.fps, 240);
      expect(roundTrip.vrrLowLatencyEnabled, isTrue);

      final clamped = ViewerPrefs.fromJson(<String, Object?>{
        'fps': 480,
        'vrrLowLatencyEnabled': false,
      });
      expect(clamped.fps, 240);
      expect(clamped.vrrLowLatencyEnabled, isFalse);
    });
  });

  group('V014-B4 Host Privacy Mode & custom screensaver persistence', () {
    test('packs mode/style/flags and encodes wire config payload', () {
      const cfg = PrivacyScreensaverConfig(
        preset: PrivacyScreensaverPreset.systemMaintenance,
        customCaption: '远程维护中\n\x00请勿操作',
        blockLocalInput: true,
      );
      final packed = cfg.packControlArgA(HostPrivacyMode.screensaver);
      expect(packed & 0xFF, HostPrivacyMode.screensaver.wireValue);
      expect((packed >> 8) & 0xFF, PrivacyScreensaverPreset.systemMaintenance.wireValue);
      expect((packed >> 16) & 0x01, 1);

      final pngBytes = Uint8List.fromList(<int>[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 1, 0, 0, 0, 1,
      ]);
      final wire = cfg.encodeWireConfigPayload(imageBytesOverride: pngBytes);
      expect(wire[0], PrivacyScreensaverPreset.systemMaintenance.wireValue);
      expect(wire[1], 1);
      final capLen = ByteData.sublistView(wire).getUint16(2, Endian.little);
      expect(wire.length, 4 + capLen + pngBytes.length);
    });

    test('truncates long CJK captions on valid UTF-8 rune boundaries <= 128 bytes', () {
      const longCjk = '系统正在执行远程维护任务请勿关闭电源或者强行重启本设备等待管理员完成操作后自动恢复屏幕显示内容测试六十个汉字边界';
      const cfg = PrivacyScreensaverConfig(
        preset: PrivacyScreensaverPreset.customImage,
        customCaption: longCjk,
        blockLocalInput: true,
      );
      final pngBytes = Uint8List.fromList(<int>[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 1, 0, 0, 0, 1,
      ]);
      final wire = cfg.encodeWireConfigPayload(imageBytesOverride: pngBytes);
      final capLen = ByteData.sublistView(wire).getUint16(2, Endian.little);
      expect(capLen, lessThanOrEqualTo(128));
      expect(capLen, greaterThan(0));
      final decoded = utf8.decode(wire.sublist(4, 4 + capLen), allowMalformed: false);
      expect(longCjk.startsWith(decoded), isTrue);
      expect(wire.length, 4 + capLen + pngBytes.length);
    });

    test('rejects path traversal and invalid image magic', () {
      expect(PrivacyScreensaverConfig.isSafeLocalPath('../secret.png'), isFalse);
      expect(PrivacyScreensaverConfig.isSafeLocalPath('/tmp/a/../b.jpg'), isFalse);
      expect(PrivacyScreensaverConfig.isSafeLocalPath('/tmp/malware.exe'), isFalse);
      expect(PrivacyScreensaverConfig.isSafeLocalPath('/tmp/banner.webp'), isTrue);

      final badBytes = Uint8List.fromList(<int>[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
      expect(PrivacyScreensaverConfig.detectImageExtension(badBytes), isNull);
    });

    test('atomically persists privacy_prefs.json and imports custom PNG', () {
      final tmpDir = Directory.systemTemp.createTempSync('zb_privacy_test_');
      try {
        final srcImg = File(p.join(tmpDir.path, 'source.png'));
        srcImg.writeAsBytesSync(<int>[
          0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 1, 0, 0, 0, 1,
        ]);
        final imported = PrivacyPrefsStore.importCustomImageSync(
          srcImg.path,
          baseDirOverride: tmpDir.path,
        );
        expect(imported.error, isNull);
        expect(imported.savedPath, isNotNull);
        expect(File(imported.savedPath!).existsSync(), isTrue);

        final cfg = PrivacyScreensaverConfig(
          preset: PrivacyScreensaverPreset.customImage,
          customImagePath: imported.savedPath!,
          customCaption: '自定义防窥',
          blockLocalInput: false,
        );
        PrivacyPrefsStore.saveSync(cfg, baseDirOverride: tmpDir.path);
        final loaded = PrivacyPrefsStore.loadSync(baseDirOverride: tmpDir.path);
        expect(loaded.preset, PrivacyScreensaverPreset.customImage);
        expect(loaded.customImagePath, imported.savedPath);
        expect(loaded.customCaption, '自定义防窥');
        expect(loaded.blockLocalInput, isFalse);
      } finally {
        tmpDir.deleteSync(recursive: true);
      }
    });
  });
}
