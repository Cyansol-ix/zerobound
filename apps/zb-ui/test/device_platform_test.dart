import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:zb_ui/core/device_platform.dart';
import 'package:zb_ui/core/session_controller.dart';

void main() {
  group('DevicePlatform classification & icon mapping', () {
    test('classifies Android devices including Xiaomi 23116PN5BC accurately', () {
      final explicitAndroid = devicePlatformInfoFor(
        'Android',
        deviceName: 'Xiaomi 23116PN5BC',
      );
      expect(explicitAndroid.platform, DevicePlatform.android);
      expect(explicitAndroid.badgeIcon, Icons.android_rounded);
      expect(explicitAndroid.previewIcon, Icons.smartphone_rounded);
      expect(explicitAndroid.isNonControllableMobile, isTrue);
      expect(explicitAndroid.badgeIcon, isNot(Icons.window_rounded));

      final shortTag = devicePlatformInfoFor('and', deviceName: 'Xiaomi 23116PN5BC');
      expect(shortTag.platform, DevicePlatform.android);

      final genericTagXiaomi = devicePlatformInfoFor(
        'Desktop',
        deviceName: 'Xiaomi 23116PN5BC',
      );
      expect(genericTagXiaomi.platform, DevicePlatform.android);
      expect(genericTagXiaomi.isNonControllableMobile, isTrue);
    });

    test('distinguishes Windows, macOS, iOS, Linux, and Unknown strictly', () {
      final win = devicePlatformInfoFor('Windows', deviceName: 'Workstation-PC');
      expect(win.platform, DevicePlatform.windows);
      expect(win.badgeIcon, Icons.window_rounded);
      expect(win.isNonControllableMobile, isFalse);

      final mac = devicePlatformInfoFor('macOS', deviceName: 'MacBook-Pro');
      expect(mac.platform, DevicePlatform.macos);
      expect(mac.badgeIcon, Icons.laptop_mac_rounded);
      expect(mac.isNonControllableMobile, isFalse);

      final ios = devicePlatformInfoFor('iOS', deviceName: 'iPhone 16 Pro');
      expect(ios.platform, DevicePlatform.ios);
      expect(ios.badgeIcon, Icons.phone_iphone_rounded);
      expect(ios.isNonControllableMobile, isTrue);

      final linux = devicePlatformInfoFor('Linux', deviceName: 'Ubuntu-Dev');
      expect(linux.platform, DevicePlatform.linux);
      expect(linux.badgeIcon, Icons.terminal_rounded);
      expect(linux.isNonControllableMobile, isFalse);

      // Unknown or generic tags must NEVER fall back to Windows.
      for (final raw in <String?>['', 'Desktop', 'Unknown', 'FreeBSD', null]) {
        final info = devicePlatformInfoFor(raw, deviceName: 'Custom-Host-01');
        expect(info.platform, DevicePlatform.unknown);
        expect(info.badgeIcon, Icons.devices_other_rounded);
        expect(info.badgeIcon, isNot(Icons.window_rounded));
      }
    });

    test('mergeOsTags preserves concrete OS over generic tags even with deviceName', () {
      expect(mergeOsTags('Desktop', 'Android'), 'Android');
      expect(mergeOsTags('Android', 'Desktop'), 'Android');
      expect(
        mergeOsTags('Desktop', 'Android', deviceName: 'Xiaomi 23116PN5BC'),
        'Android',
      );
      expect(
        mergeOsTags('', 'Android', deviceName: 'Xiaomi 23116PN5BC'),
        'Android',
      );
      expect(
        mergeOsTags('Desktop', '', deviceName: 'Xiaomi 23116PN5BC'),
        'Android',
      );
      expect(mergeOsTags('', 'macOS'), 'macOS');
      expect(mergeOsTags('Unknown', 'Windows'), 'Windows');
    });
  });

  group('Device note key isolation & Cloud/LAN stability', () {
    test('codeless LAN hosts with sentinel 100000000 never share a note key', () {
      const hostA = DiscoveredHost(
        hostId: 'host-pc-a-windows',
        displayName: 'PC-A',
        address: '192.168.1.10',
        osTag: 'Windows',
        deviceCode9: 100000000,
      );
      const hostB = DiscoveredHost(
        hostId: 'host-pc-b-macos',
        displayName: 'PC-B',
        address: '192.168.1.11',
        osTag: 'macOS',
        deviceCode9: 100000000,
      );
      final keysA = SessionController.candidateNoteKeysForHost(hostA);
      final keysB = SessionController.candidateNoteKeysForHost(hostB);
      expect(keysA, isNot(contains('code:100000000')));
      expect(keysB, isNot(contains('code:100000000')));
      expect(keysA.toSet().intersection(keysB.toSet()), isEmpty);
    });

    test('host with cloudDeviceId and valid deviceCode9 shares code key across LAN/Cloud', () {
      const cloudView = DiscoveredHost(
        hostId: 'cloud-dev-01',
        displayName: 'Studio-Mac',
        address: '跨网 P2P',
        osTag: 'macOS',
        deviceCode9: 512345678,
        isCloudPeer: true,
        cloudDeviceId: 'dev-01',
      );
      const lanView = DiscoveredHost(
        hostId: 'dev-512345678',
        displayName: 'Studio-Mac',
        address: '192.168.1.20',
        osTag: 'macOS',
        deviceCode9: 512345678,
      );
      final cloudKeys = SessionController.candidateNoteKeysForHost(cloudView);
      final lanKeys = SessionController.candidateNoteKeysForHost(lanView);
      expect(cloudKeys, contains('cloud:dev-01'));
      expect(cloudKeys, contains('code:512345678'));
      expect(lanKeys, contains('code:512345678'));
      expect(cloudKeys.toSet().intersection(lanKeys.toSet()), contains('code:512345678'));
    });
  });

  group('HostConnectionGuide & latency formatting', () {
    test('provides distinct colors and tooltips for LAN, WAN P2P, and offline', () {
      final lan = hostConnectionGuideFor(isOnline: true, isCloudPeer: false);
      final wan = hostConnectionGuideFor(isOnline: true, isCloudPeer: true);
      final off = hostConnectionGuideFor(isOnline: false, isCloudPeer: true);

      expect(lan.mode, HostOnlineMode.lanDirect);
      expect(wan.mode, HostOnlineMode.wanP2p);
      expect(off.mode, HostOnlineMode.offline);
      expect(lan.dotColor, isNot(wan.dotColor));
      expect(wan.dotColor, isNot(off.dotColor));
      expect(lan.tooltip, contains('局域网'));
      expect(wan.tooltip, contains('P2P'));
      expect(off.tooltip, contains('离线'));
    });

    test('formats live latency indicators cleanly', () {
      expect(formatHostLatencyLabel(isOnline: false, rttHintMs: 12.0), '--');
      expect(formatHostLatencyLabel(isOnline: true, rttHintMs: 0.8), '0.8 ms');
      expect(formatHostLatencyLabel(isOnline: true, rttHintMs: 34.6), '35 ms');
      expect(hostLatencyQualityLabel(isOnline: true, rttHintMs: 2.0), '极佳');
      expect(hostLatencyQualityLabel(isOnline: true, rttHintMs: 35.0), '良好');
      expect(hostLatencyQualityLabel(isOnline: true, rttHintMs: 95.0), '一般');
      expect(hostLatencyQualityLabel(isOnline: false, rttHintMs: 5.0), '离线');
    });
  });
}
