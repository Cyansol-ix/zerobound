import 'dart:async';
import 'dart:io' show Platform;

import 'package:flutter/material.dart';

import '../../core/session_controller.dart';

/// Clean UU Remote light-theme general & OS integration settings tab:
/// Auto-start at login, Prevent system sleep, Custom main-window close behavior
/// (hide to menu bar / system tray vs direct exit), and default View-Only mode.
class GeneralSystemSettingsTab extends StatelessWidget {
  const GeneralSystemSettingsTab({
    super.key,
    required this.controller,
  });

  final SessionController controller;

  @override
  Widget build(BuildContext context) {
    final trayLabel = Platform.isMacOS ? '隐藏至菜单栏' : '隐藏至系统托盘';
    return AnimatedBuilder(
      animation: controller,
      builder: (BuildContext context, _) {
        return ListView(
          padding: const EdgeInsets.all(22),
          children: <Widget>[
            const _SectionHeader(
              title: '开机自启动',
              subtitle: '登录系统后自动静默启动 ZeroBound（可在后台随时被远控）',
            ),
            const SizedBox(height: 10),
            _OptionCard(
              child: Wrap(
                spacing: 8,
                runSpacing: 8,
                children: <Widget>[
                  _SelectPill(
                    label: '开启自启动',
                    selected: controller.autoStart,
                    onTap: () => unawaited(controller.setAutoStart(true)),
                  ),
                  _SelectPill(
                    label: '关闭自启动',
                    selected: !controller.autoStart,
                    onTap: () => unawaited(controller.setAutoStart(false)),
                  ),
                ],
              ),
            ),

            const SizedBox(height: 18),
            const _SectionHeader(
              title: '防止系统休眠',
              subtitle: '保持本机网络在线不进入睡眠状态（仍允许显示器自动息屏节能）',
            ),
            const SizedBox(height: 10),
            _OptionCard(
              child: Wrap(
                spacing: 8,
                runSpacing: 8,
                children: <Widget>[
                  _SelectPill(
                    label: '开启防休眠（推荐）',
                    selected: controller.preventSleep,
                    onTap: () => unawaited(controller.setPreventSleep(true)),
                  ),
                  _SelectPill(
                    label: '遵循系统休眠策略',
                    selected: !controller.preventSleep,
                    onTap: () => unawaited(controller.setPreventSleep(false)),
                  ),
                ],
              ),
            ),

            const SizedBox(height: 18),
            const _SectionHeader(
              title: '关闭主窗口行为',
              subtitle: '自定义点击主窗口关闭按钮时隐藏到后台还是直接退出程序',
            ),
            const SizedBox(height: 10),
            _OptionCard(
              child: Wrap(
                spacing: 8,
                runSpacing: 8,
                children: <Widget>[
                  _SelectPill(
                    label: trayLabel,
                    selected: controller.closeToTray,
                    onTap: () => unawaited(controller.setCloseToTray(true)),
                  ),
                  _SelectPill(
                    label: '直接退出程序',
                    selected: !controller.closeToTray,
                    onTap: () => unawaited(controller.setCloseToTray(false)),
                  ),
                ],
              ),
            ),

            const SizedBox(height: 18),
            const _SectionHeader(
              title: '纯观看模式（默认状态）',
              subtitle: '开启后仅观看远端画面，拦截所有鼠标点击、键盘输入与文件拖放（远控顶栏也可随时切换）',
            ),
            const SizedBox(height: 10),
            _OptionCard(
              child: Wrap(
                spacing: 8,
                runSpacing: 8,
                children: <Widget>[
                  _SelectPill(
                    label: '正常远控操控',
                    selected: !controller.viewOnlyMode,
                    onTap: () => controller.setViewOnlyMode(false),
                  ),
                  _SelectPill(
                    label: '纯观看模式（禁止操控）',
                    selected: controller.viewOnlyMode,
                    onTap: () => controller.setViewOnlyMode(true),
                  ),
                ],
              ),
            ),
          ],
        );
      },
    );
  }
}

/// Clean UU Remote light-theme settings page where EVERY option persists automatically to disk
/// and takes immediate real effect on the live remote desktop session.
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
        final quality = controller.jpegQuality;
        final fill = controller.fillViewport;

        return ListView(
          padding: const EdgeInsets.all(22),
          children: <Widget>[
            const _SectionHeader(
              title: '画质清晰度',
              subtitle: '实时调整远端画面编码质量（自动保存），数值越高文字越锐利',
            ),
            const SizedBox(height: 10),
            _OptionCard(
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: <Widget>[
                  Wrap(
                    spacing: 8,
                    runSpacing: 8,
                    children: <Widget>[
                      _SelectPill(
                        label: '流畅 (55%)',
                        selected: quality <= 60,
                        onTap: () => controller.setJpegQuality(55),
                      ),
                      _SelectPill(
                        label: '高清 (72%)',
                        selected: quality > 60 && quality <= 78,
                        onTap: () => controller.setJpegQuality(72),
                      ),
                      _SelectPill(
                        label: '超清 (85%)',
                        selected: quality > 78 && quality <= 90,
                        onTap: () => controller.setJpegQuality(85),
                      ),
                      _SelectPill(
                        label: '原画 (95%)',
                        selected: quality > 90,
                        onTap: () => controller.setJpegQuality(95),
                      ),
                    ],
                  ),
                  const SizedBox(height: 10),
                  Row(
                    children: <Widget>[
                      Text(
                        '自定义清晰度: $quality%',
                        style: const TextStyle(fontSize: 12.5, color: Color(0xFF475569)),
                      ),
                      Expanded(
                        child: Slider(
                          value: quality.toDouble(),
                          min: 35,
                          max: 95,
                          divisions: 12,
                          activeColor: const Color(0xFF1677FF),
                          onChanged: (double v) => controller.setJpegQuality(v.round()),
                        ),
                      ),
                    ],
                  ),
                ],
              ),
            ),

            const SizedBox(height: 18),
            const _SectionHeader(
              title: '采集分辨率上限',
              subtitle: '自动持久化保存，远控中切换会立即生效',
            ),
            const SizedBox(height: 10),
            _OptionCard(
              child: Wrap(
                spacing: 8,
                runSpacing: 8,
                children: <Widget>[
                  _SelectPill(
                    label: '跟随被控端原生分辨率',
                    selected: controller.followHostResolution && !controller.superScreenEnabled,
                    onTap: () => controller.setFollowHostResolution(true),
                  ),
                  for (final item in const <(String, int, int)>[
                    ('720p 极速 (1280×720)', 1280, 720),
                    ('900p 流畅 (1600×900)', 1600, 900),
                    ('1080p 清晰 (1920×1080)', 1920, 1080),
                    ('2K 超清 (2560×1440)', 2560, 1440),
                    ('4K 原生 (3840×2160)', 3840, 2160),
                  ])
                    _SelectPill(
                      label: item.$1,
                      selected: !controller.followHostResolution &&
                          !controller.superScreenEnabled &&
                          cfg.width == item.$2,
                      onTap: () => controller.updateStreamConfig(
                        cfg.copyWith(width: item.$2, height: item.$3),
                        followHost: false,
                      ),
                    ),
                ],
              ),
            ),

            const SizedBox(height: 18),
            const _SectionHeader(
              title: '目标帧率',
              subtitle: '控制被控端采集与推送上限（自动保存）',
            ),
            const SizedBox(height: 10),
            _OptionCard(
              child: Wrap(
                spacing: 8,
                runSpacing: 8,
                children: const <int>[30, 60, 90, 120].map((int fps) {
                  return _SelectPill(
                    label: '$fps 帧',
                    selected: cfg.fps == fps,
                    onTap: () => controller.updateStreamConfig(cfg.copyWith(fps: fps)),
                  );
                }).toList(),
              ),
            ),

            const SizedBox(height: 18),
            const _SectionHeader(
              title: '画面缩放模式',
              subtitle: '控制远控画面在当前窗口内的铺满方式（自动保存）',
            ),
            const SizedBox(height: 10),
            _OptionCard(
              child: Wrap(
                spacing: 8,
                runSpacing: 8,
                children: <Widget>[
                  _SelectPill(
                    label: '适应窗口（保持比例，无裁剪）',
                    selected: !fill,
                    onTap: () => controller.setFillViewport(false),
                  ),
                  _SelectPill(
                    label: '铺满窗口（消除黑边）',
                    selected: fill,
                    onTap: () => controller.setFillViewport(true),
                  ),
                ],
              ),
            ),

            const SizedBox(height: 18),
            const _SectionHeader(
              title: '顶栏与性能浮窗',
              subtitle: '窗口与全屏交互偏好（自动保存）',
            ),
            const SizedBox(height: 10),
            _OptionCard(
              child: Wrap(
                spacing: 8,
                runSpacing: 8,
                children: <Widget>[
                  _SelectPill(
                    label: controller.autoHideTopBar ? '窗口顶栏：自动上移隐藏' : '窗口顶栏：常驻显示',
                    selected: controller.autoHideTopBar,
                    onTap: () => controller.setAutoHideTopBar(!controller.autoHideTopBar),
                  ),
                  _SelectPill(
                    label: controller.showStatsHud ? '右下角性能浮窗：开启' : '右下角性能浮窗：关闭',
                    selected: controller.showStatsHud,
                    onTap: () => controller.setShowStatsHud(!controller.showStatsHud),
                  ),
                ],
              ),
            ),
          ],
        );
      },
    );
  }
}

class _SectionHeader extends StatelessWidget {
  const _SectionHeader({required this.title, required this.subtitle});

  final String title;
  final String subtitle;

  @override
  Widget build(BuildContext context) {
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: <Widget>[
        Text(
          title,
          style: const TextStyle(
            fontSize: 13.5,
            fontWeight: FontWeight.w700,
            color: Color(0xFF0F172A),
          ),
        ),
        const SizedBox(height: 2),
        Text(
          subtitle,
          style: const TextStyle(fontSize: 12, color: Color(0xFF64748B)),
        ),
      ],
    );
  }
}

class _OptionCard extends StatelessWidget {
  const _OptionCard({required this.child});

  final Widget child;

  @override
  Widget build(BuildContext context) {
    return Container(
      width: double.infinity,
      padding: const EdgeInsets.all(14),
      decoration: BoxDecoration(
        color: const Color(0xFFF8FAFC),
        borderRadius: BorderRadius.circular(12),
        border: Border.all(color: const Color(0xFFE2E8F0)),
      ),
      child: child,
    );
  }
}

class _SelectPill extends StatelessWidget {
  const _SelectPill({
    required this.label,
    required this.selected,
    required this.onTap,
  });

  final String label;
  final bool selected;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    return Material(
      color: selected ? const Color(0xFF1677FF) : Colors.white,
      borderRadius: BorderRadius.circular(8),
      child: InkWell(
        borderRadius: BorderRadius.circular(8),
        onTap: onTap,
        child: Container(
          padding: const EdgeInsets.symmetric(horizontal: 13, vertical: 8),
          decoration: BoxDecoration(
            borderRadius: BorderRadius.circular(8),
            border: Border.all(
              color: selected ? const Color(0xFF1677FF) : const Color(0xFFCBD5E1),
            ),
          ),
          child: Text(
            label,
            style: TextStyle(
              fontSize: 12.5,
              fontWeight: selected ? FontWeight.w600 : FontWeight.w500,
              color: selected ? Colors.white : const Color(0xFF334155),
            ),
          ),
        ),
      ),
    );
  }
}
