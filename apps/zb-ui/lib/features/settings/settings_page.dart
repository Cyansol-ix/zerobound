import 'dart:io' show Platform;

import 'package:flutter/material.dart';

import '../../core/ffi_bridge.dart';
import '../../core/ipc_client.dart';
import '../../core/session_controller.dart';

/// Stream quality, codec preference, YUV444 sharpness, high-refresh presets, IDD virtual monitor
/// client-resolution auto-matching, privacy screen watchdog & Windows Session 0 UAC service status,
/// and cross-platform Mac Cmd<->Ctrl/Win modifier mapping profiles.
class SettingsPage extends StatefulWidget {
  const SettingsPage({
    super.key,
    required this.controller,
  });

  final SessionController controller;

  @override
  State<SettingsPage> createState() => _SettingsPageState();
}

class _SettingsPageState extends State<SettingsPage> {
  bool _autoMatchClientResolution = true;

  void _applyClientViewportToVirtualMonitor(BuildContext context) {
    final mq = MediaQuery.of(context);
    final int rawW = (mq.size.width * mq.devicePixelRatio).round().clamp(1280, 3840).toInt();
    final int rawH = (mq.size.height * mq.devicePixelRatio).round().clamp(720, 2160).toInt();
    final int alignedW = rawW - (rawW % 2);
    final int alignedH = rawH - (rawH % 2);
    final cfg = widget.controller.streamConfig;
    widget.controller.updateStreamConfig(
      cfg.copyWith(
        useVirtualMonitor: true,
        width: alignedW,
        height: alignedH,
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: widget.controller,
      builder: (BuildContext context, _) {
        final ctrl = widget.controller;
        final cfg = ctrl.streamConfig;
        final gyro = ctrl.gyroSettings;
        final status = ctrl.localDaemonStatus;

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
                        ctrl.updateStreamConfig(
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
                          label: '16:9 · 1080p@60',
                          selected: cfg.width == 1920 && cfg.height == 1080 && cfg.fps == 60,
                          onTap: () => ctrl.updateStreamConfig(
                            cfg.copyWith(width: 1920, height: 1080, fps: 60, bitrateKbps: 20000),
                          ),
                        ),
                        _ResolutionChip(
                          label: '16:9 · 1080p@144',
                          selected: cfg.width == 1920 && cfg.height == 1080 && cfg.fps == 144,
                          onTap: () => ctrl.updateStreamConfig(
                            cfg.copyWith(width: 1920, height: 1080, fps: 144, bitrateKbps: 35000),
                          ),
                        ),
                        _ResolutionChip(
                          label: '21:9 · 3440×1440@120',
                          selected: cfg.width == 3440 && cfg.height == 1440,
                          onTap: () => ctrl.updateStreamConfig(
                            cfg.copyWith(
                              useVirtualMonitor: true,
                              width: 3440,
                              height: 1440,
                              fps: 120,
                              bitrateKbps: 55000,
                            ),
                          ),
                        ),
                        _ResolutionChip(
                          label: '20:9 · 2400×1080@120',
                          selected: cfg.width == 2400 && cfg.height == 1080,
                          onTap: () => ctrl.updateStreamConfig(
                            cfg.copyWith(
                              useVirtualMonitor: true,
                              width: 2400,
                              height: 1080,
                              fps: 120,
                              bitrateKbps: 32000,
                            ),
                          ),
                        ),
                        _ResolutionChip(
                          label: '4K@144 · 3840×2160',
                          selected: cfg.width == 3840 && cfg.fps == 144,
                          onTap: () => ctrl.updateStreamConfig(
                            cfg.copyWith(width: 3840, height: 2160, fps: 144, bitrateKbps: 80000),
                          ),
                        ),
                      ],
                    ),
                    const SizedBox(height: 12),
                    Text('目标码率上限: ${(cfg.bitrateKbps / 1000).toStringAsFixed(0)} Mbps'),
                    Slider(
                      value: cfg.bitrateKbps.toDouble().clamp(5000.0, 120000.0).toDouble(),
                      min: 5000.0,
                      max: 120000.0,
                      divisions: 23,
                      onChanged: (double v) => ctrl.updateStreamConfig(
                        cfg.copyWith(bitrateKbps: v.round()),
                      ),
                    ),
                    SwitchListTile(
                      contentPadding: EdgeInsets.zero,
                      title: const Text('YUV444 无损锐利文字模式 (OfficeTextSharp)'),
                      subtitle: const Text('编程/设计场景消除 4:2:0 红蓝小字色度发虚'),
                      value: cfg.chroma444,
                      onChanged: (bool v) => ctrl.updateStreamConfig(
                        cfg.copyWith(chroma444: v),
                      ),
                    ),
                    SwitchListTile(
                      contentPadding: EdgeInsets.zero,
                      title: const Text('启用被控端 IDD 虚拟显示器'),
                      subtitle: const Text('支持无头主机 / 异形比例虚拟屏，会话结束自动回滚原显示器拓扑'),
                      value: cfg.useVirtualMonitor,
                      onChanged: (bool v) {
                        ctrl.updateStreamConfig(cfg.copyWith(useVirtualMonitor: v));
                        if (v && _autoMatchClientResolution) {
                          _applyClientViewportToVirtualMonitor(context);
                        }
                      },
                    ),
                    SwitchListTile(
                      contentPadding: EdgeInsets.zero,
                      title: const Text('虚拟屏自动匹配客户端分辨率'),
                      subtitle: Text(
                        '当前配置：${cfg.width}×${cfg.height}@${cfg.fps}Hz（开启后自动对齐本机屏幕比例消除黑边）',
                      ),
                      value: _autoMatchClientResolution,
                      onChanged: (bool v) {
                        setState(() => _autoMatchClientResolution = v);
                        if (v && cfg.useVirtualMonitor) {
                          _applyClientViewportToVirtualMonitor(context);
                        }
                      },
                    ),
                    if (cfg.useVirtualMonitor)
                      Align(
                        alignment: Alignment.centerLeft,
                        child: OutlinedButton.icon(
                          onPressed: () => _applyClientViewportToVirtualMonitor(context),
                          icon: const Icon(Icons.aspect_ratio, size: 16),
                          label: const Text('立即匹配当前客户端视口分辨率'),
                        ),
                      ),
                    SwitchListTile(
                      contentPadding: EdgeInsets.zero,
                      title: const Text('Opus 48 kHz 超低延迟音频流 (0x02)'),
                      value: cfg.audioEnabled,
                      onChanged: (bool v) => ctrl.updateStreamConfig(
                        cfg.copyWith(audioEnabled: v),
                      ),
                    ),
                  ],
                ),
              ),
            ),
            const SizedBox(height: 16),
            _buildPrivacyAndSession0Card(context, ctrl, status),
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
                        groupValue: ctrl.modifierProfile,
                        onChanged: (ZbModifierMappingProfile? v) {
                          if (v != null) ctrl.setModifierProfile(v);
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
                      selected: <TouchInteractionMode>{ctrl.touchMode},
                      onSelectionChanged: (Set<TouchInteractionMode> s) {
                        if (s.isNotEmpty) ctrl.setTouchMode(s.first);
                      },
                    ),
                    SwitchListTile(
                      contentPadding: EdgeInsets.zero,
                      title: const Text('启用陀螺仪辅助瞄准 (TYPE_GYROSCOPE_UNCALIBRATED)'),
                      value: gyro.enabled,
                      onChanged: (bool v) => ctrl.setGyroSettings(gyro.copyWith(enabled: v)),
                    ),
                    Text('水平 Yaw 灵敏度: ${gyro.sensitivityYaw.toStringAsFixed(1)}'),
                    Slider(
                      value: gyro.sensitivityYaw,
                      min: 4.0,
                      max: 40.0,
                      onChanged: (double v) =>
                          ctrl.setGyroSettings(gyro.copyWith(sensitivityYaw: v)),
                    ),
                    Text('俯仰 Pitch 灵敏度: ${gyro.sensitivityPitch.toStringAsFixed(1)}'),
                    Slider(
                      value: gyro.sensitivityPitch,
                      min: 4.0,
                      max: 40.0,
                      onChanged: (double v) =>
                          ctrl.setGyroSettings(gyro.copyWith(sensitivityPitch: v)),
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

  Widget _buildPrivacyAndSession0Card(
    BuildContext context,
    SessionController ctrl,
    DaemonStatusSnapshot? status,
  ) {
    final svcConnected = ctrl.daemonConnected;
    final platformLabel = Platform.isWindows
        ? r'Windows Session 0 (\\.\pipe\zerobound-svc-v1)'
        : (Platform.isMacOS ? 'macOS LaunchAgent (Aqua + LoginWindow)' : 'Android 控制端');

    return Card(
      child: Padding(
        padding: const EdgeInsets.all(16),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: <Widget>[
            Row(
              children: <Widget>[
                const Icon(Icons.admin_panel_settings, color: Colors.amberAccent),
                const SizedBox(width: 8),
                const Expanded(
                  child: Text(
                    '隐私屏看门狗与 Session 0 UAC 服务状态',
                    style: TextStyle(fontSize: 16, fontWeight: FontWeight.w600),
                  ),
                ),
                IconButton(
                  tooltip: '刷新守护进程 / Session 0 状态',
                  onPressed: () => ctrl.refreshLocalDaemonStatus(),
                  icon: const Icon(Icons.refresh),
                ),
              ],
            ),
            SwitchListTile(
              contentPadding: EdgeInsets.zero,
              title: const Text('默认开启物理黑屏隐私模式'),
              subtitle: const Text(
                '具备 5 秒心跳超时、Winlogon/UAC 切换与 3 次 Ctrl+Alt+Del 硬看门狗 (<= 0.5s 强制恢复物理屏)',
              ),
              value: ctrl.privacyScreenEnabled,
              onChanged: (_) => ctrl.togglePrivacyScreen(),
            ),
            const Divider(height: 16),
            Wrap(
              spacing: 10,
              runSpacing: 8,
              children: <Widget>[
                Chip(
                  avatar: Icon(
                    svcConnected ? Icons.check_circle : Icons.info_outline,
                    size: 16,
                    color: svcConnected ? Colors.lightGreenAccent : Colors.amberAccent,
                  ),
                  label: Text(
                    svcConnected
                        ? '本地守护服务已就绪 (16B 二进制 IPC)'
                        : '本地守护服务未连接（仅主控模式可用）',
                  ),
                ),
                Chip(
                  avatar: const Icon(Icons.layers, size: 16, color: Colors.cyanAccent),
                  label: Text(platformLabel),
                ),
                const Chip(
                  avatar: Icon(Icons.security, size: 16, color: Colors.lightBlueAccent),
                  label: Text('UAC / Winlogon 穿透恢复 SLA <= 150 ms'),
                ),
                const Chip(
                  avatar: Icon(Icons.timer, size: 16, color: Colors.amberAccent),
                  label: Text('隐私屏硬看门狗：5s 心跳 / <= 0.5s 强制亮屏'),
                ),
                if (status != null)
                  Chip(
                    label: Text('活跃会话: ${status.activeSessions} · 设备码: ${status.formattedDeviceCode}'),
                  ),
              ],
            ),
          ],
        ),
      ),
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
