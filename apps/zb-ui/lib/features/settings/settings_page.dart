import 'package:flutter/material.dart';

import '../../core/ffi_bridge.dart';
import '../../core/session_controller.dart';

/// Stream quality, codec preference, YUV444 sharpness, high-refresh presets, virtual monitor /
/// privacy screen switches, and cross-platform Mac Cmd<->Ctrl/Win modifier mapping profiles.
class SettingsPage extends StatelessWidget {
  const SettingsPage({
    super.key,
    required this.controller,
  });

  final SessionController controller;

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: controller,
      builder: (BuildContext context, _) {
        final cfg = controller.streamConfig;
        final gyro = controller.gyroSettings;

        return ListView(
          padding: const EdgeInsets.all(20),
          children: <Widget>[
            Card(
              child: Padding(
                padding: const EdgeInsets.all(16),
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: <Widget>[
                    const Text(
                      '编解码与零拷贝画质配置 (0 B-Frame / Multi-Slice)',
                      style: TextStyle(fontSize: 16, fontWeight: FontWeight.w600),
                    ),
                    const SizedBox(height: 12),
                    SegmentedButton<ZbCodecType>(
                      segments: ZbCodecType.values
                          .map(
                            (ZbCodecType c) => ButtonSegment<ZbCodecType>(
                              value: c,
                              label: Text(c.label),
                            ),
                          )
                          .toList(),
                      selected: <ZbCodecType>{cfg.preferCodec},
                      onSelectionChanged: (Set<ZbCodecType> selection) {
                        if (selection.isEmpty) return;
                        controller.updateStreamConfig(
                          cfg.copyWith(preferCodec: selection.first),
                        );
                      },
                    ),
                    const SizedBox(height: 16),
                    const Text('分辨率与高刷新率档位', style: TextStyle(fontWeight: FontWeight.w600)),
                    const SizedBox(height: 8),
                    Wrap(
                      spacing: 8,
                      runSpacing: 8,
                      children: <Widget>[
                        _ResolutionChip(
                          label: '1080p @ 60Hz',
                          selected: cfg.width == 1920 && cfg.fps == 60,
                          onTap: () => controller.updateStreamConfig(
                            cfg.copyWith(width: 1920, height: 1080, fps: 60, bitrateKbps: 20000),
                          ),
                        ),
                        _ResolutionChip(
                          label: '1080p @ 144Hz',
                          selected: cfg.width == 1920 && cfg.fps == 144,
                          onTap: () => controller.updateStreamConfig(
                            cfg.copyWith(width: 1920, height: 1080, fps: 144, bitrateKbps: 35000),
                          ),
                        ),
                        _ResolutionChip(
                          label: '1080p @ 240Hz',
                          selected: cfg.width == 1920 && cfg.fps == 240,
                          onTap: () => controller.updateStreamConfig(
                            cfg.copyWith(width: 1920, height: 1080, fps: 240, bitrateKbps: 50000),
                          ),
                        ),
                        _ResolutionChip(
                          label: '4K @ 144Hz',
                          selected: cfg.width == 3840 && cfg.fps == 144,
                          onTap: () => controller.updateStreamConfig(
                            cfg.copyWith(width: 3840, height: 2160, fps: 144, bitrateKbps: 80000),
                          ),
                        ),
                      ],
                    ),
                    const SizedBox(height: 12),
                    Text('目标码率上限: ${(cfg.bitrateKbps / 1000).toStringAsFixed(0)} Mbps'),
                    Slider(
                      value: cfg.bitrateKbps.toDouble().clamp(5000, 120000),
                      min: 5000,
                      max: 120000,
                      divisions: 23,
                      onChanged: (double v) => controller.updateStreamConfig(
                        cfg.copyWith(bitrateKbps: v.round()),
                      ),
                    ),
                    SwitchListTile(
                      contentPadding: EdgeInsets.zero,
                      title: const Text('YUV444 无损锐利文字模式 (OfficeTextSharp)'),
                      subtitle: const Text('编程/设计场景消除 4:2:0 红蓝小字色度发虚'),
                      value: cfg.chroma444,
                      onChanged: (bool v) => controller.updateStreamConfig(
                        cfg.copyWith(chroma444: v),
                      ),
                    ),
                    SwitchListTile(
                      contentPadding: EdgeInsets.zero,
                      title: const Text('启用被控端 IDD 虚拟显示器'),
                      subtitle: const Text('按客户端分辨率自动创建虚拟屏，断连自动回滚原显示器拓扑'),
                      value: cfg.useVirtualMonitor,
                      onChanged: (bool v) => controller.updateStreamConfig(
                        cfg.copyWith(useVirtualMonitor: v),
                      ),
                    ),
                    SwitchListTile(
                      contentPadding: EdgeInsets.zero,
                      title: const Text('默认开启物理黑屏隐私模式'),
                      subtitle: const Text('具备 5 秒心跳超时与 Ctrl+Alt+Del 硬看门狗 (<= 0.5s 强制恢复)'),
                      value: controller.privacyScreenEnabled,
                      onChanged: (_) => controller.togglePrivacyScreen(),
                    ),
                    SwitchListTile(
                      contentPadding: EdgeInsets.zero,
                      title: const Text('Opus 48 kHz 超低延迟音频流 (0x02)'),
                      value: cfg.audioEnabled,
                      onChanged: (bool v) => controller.updateStreamConfig(
                        cfg.copyWith(audioEnabled: v),
                      ),
                    ),
                  ],
                ),
              ),
            ),
            const SizedBox(height: 16),
            Card(
              child: Padding(
                padding: const EdgeInsets.all(16),
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: <Widget>[
                    const Text(
                      '跨平台修饰键映射 (Mac Cmd <-> Ctrl / Win)',
                      style: TextStyle(fontSize: 16, fontWeight: FontWeight.w600),
                    ),
                    const SizedBox(height: 8),
                    ...ZbModifierMappingProfile.values.map(
                      (ZbModifierMappingProfile profile) => RadioListTile<ZbModifierMappingProfile>(
                        contentPadding: EdgeInsets.zero,
                        title: Text(profile.label),
                        value: profile,
                        groupValue: controller.modifierProfile,
                        onChanged: (ZbModifierMappingProfile? v) {
                          if (v != null) controller.setModifierProfile(v);
                        },
                      ),
                    ),
                  ],
                ),
              ),
            ),
            const SizedBox(height: 16),
            Card(
              child: Padding(
                padding: const EdgeInsets.all(16),
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: <Widget>[
                    const Text(
                      '移动端触控与陀螺仪体感瞄准',
                      style: TextStyle(fontSize: 16, fontWeight: FontWeight.w600),
                    ),
                    const SizedBox(height: 8),
                    SegmentedButton<TouchInteractionMode>(
                      segments: TouchInteractionMode.values
                          .map(
                            (TouchInteractionMode m) => ButtonSegment<TouchInteractionMode>(
                              value: m,
                              label: Text(m.label),
                            ),
                          )
                          .toList(),
                      selected: <TouchInteractionMode>{controller.touchMode},
                      onSelectionChanged: (Set<TouchInteractionMode> s) {
                        if (s.isNotEmpty) controller.setTouchMode(s.first);
                      },
                    ),
                    SwitchListTile(
                      contentPadding: EdgeInsets.zero,
                      title: const Text('启用陀螺仪辅助瞄准 (TYPE_GYROSCOPE_UNCALIBRATED)'),
                      value: gyro.enabled,
                      onChanged: (bool v) => controller.setGyroSettings(gyro.copyWith(enabled: v)),
                    ),
                    Text('水平 Yaw 灵敏度: ${gyro.sensitivityYaw.toStringAsFixed(1)}'),
                    Slider(
                      value: gyro.sensitivityYaw,
                      min: 4.0,
                      max: 40.0,
                      onChanged: (double v) =>
                          controller.setGyroSettings(gyro.copyWith(sensitivityYaw: v)),
                    ),
                    Text('俯仰 Pitch 灵敏度: ${gyro.sensitivityPitch.toStringAsFixed(1)}'),
                    Slider(
                      value: gyro.sensitivityPitch,
                      min: 4.0,
                      max: 40.0,
                      onChanged: (double v) =>
                          controller.setGyroSettings(gyro.copyWith(sensitivityPitch: v)),
                    ),
                  ],
                ),
              ),
            ),
          ],
        );
      },
    );
  }
}

class _ResolutionChip extends StatelessWidget {
  const _ResolutionChip({
    required this.label,
    required this.selected,
    required this.onTap,
  });

  final String label;
  final bool selected;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    return ChoiceChip(
      label: Text(label),
      selected: selected,
      onSelected: (_) => onTap(),
    );
  }
}
