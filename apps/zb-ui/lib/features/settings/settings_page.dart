import 'dart:async';
import 'dart:io' show Platform;

import 'package:flutter/material.dart';

import '../../core/session_controller.dart';
import '../../core/viewer_prefs.dart';

/// Clean UU Remote light-theme general & OS integration settings tab:
/// Auto-start at login, Prevent system sleep, and Custom main-window close behavior
/// (hide to menu bar / system tray vs direct exit).
class GeneralSystemSettingsTab extends StatelessWidget {
  const GeneralSystemSettingsTab({
    super.key,
    required this.controller,
  });

  final SessionController controller;

  @override
  Widget build(BuildContext context) {
    // Desktop-only OS lifecycle controls (auto-start, prevent-sleep, close-to-tray)
    // must never be displayed on mobile clients.
    if (Platform.isAndroid || Platform.isIOS) {
      return SettingsPage(controller: controller);
    }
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
    final isMobile = Platform.isAndroid || Platform.isIOS;
    return AnimatedBuilder(
      animation: controller,
      builder: (BuildContext context, _) {
        final cfg = controller.streamConfig;
        final quality = controller.jpegQuality;
        final fill = controller.fillViewport;

        return ListView(
          padding: EdgeInsets.all(isMobile ? 16 : 22),
          children: <Widget>[
            const _SectionHeader(
              title: '画质与编码码率',
              subtitle: '实时调整远端画面编码码率（自动保存），码率越高文字与动态细节越锐利',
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
                        label:
                            '流畅 (${estimateQualityBitrateMbps(quality: 55, width: cfg.width, height: cfg.height, fps: cfg.fps)} Mbps)',
                        selected: quality <= 60,
                        onTap: () => controller.setJpegQuality(55),
                      ),
                      _SelectPill(
                        label:
                            '高清 (${estimateQualityBitrateMbps(quality: 72, width: cfg.width, height: cfg.height, fps: cfg.fps)} Mbps)',
                        selected: quality > 60 && quality <= 78,
                        onTap: () => controller.setJpegQuality(72),
                      ),
                      _SelectPill(
                        label:
                            '超清 (${estimateQualityBitrateMbps(quality: 85, width: cfg.width, height: cfg.height, fps: cfg.fps)} Mbps)',
                        selected: quality > 78 && quality <= 90,
                        onTap: () => controller.setJpegQuality(85),
                      ),
                      _SelectPill(
                        label:
                            '原画 (${estimateQualityBitrateMbps(quality: 95, width: cfg.width, height: cfg.height, fps: cfg.fps)} Mbps)',
                        selected: quality > 90,
                        onTap: () => controller.setJpegQuality(95),
                      ),
                    ],
                  ),
                  const SizedBox(height: 10),
                  Row(
                    children: <Widget>[
                      Text(
                        '目标编码码率: ${estimateQualityBitrateMbps(quality: quality, width: cfg.width, height: cfg.height, fps: cfg.fps)} Mbps',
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
              title: '目标帧率与低延迟呈现',
              subtitle: '支持 4K@144Hz / 1080p@240Hz 极限高刷与 VRR / ProMotion 直出（自动保存）',
            ),
            const SizedBox(height: 10),
            _OptionCard(
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: <Widget>[
                  Wrap(
                    spacing: 8,
                    runSpacing: 8,
                    children: const <int>[30, 60, 90, 120, 144, 240].map((int fps) {
                      return _SelectPill(
                        label: '$fps 帧',
                        selected: cfg.fps == fps,
                        onTap: () => controller.updateStreamConfig(cfg.copyWith(fps: fps)),
                      );
                    }).toList(),
                  ),
                  const SizedBox(height: 10),
                  Wrap(
                    spacing: 8,
                    runSpacing: 8,
                    children: <Widget>[
                      _SelectPill(
                        label: 'VRR / 低延迟直出（推荐）',
                        selected: controller.vrrLowLatencyEnabled,
                        onTap: () => controller.setVrrLowLatencyEnabled(true),
                      ),
                      _SelectPill(
                        label: '标准垂直同步',
                        selected: !controller.vrrLowLatencyEnabled,
                        onTap: () => controller.setVrrLowLatencyEnabled(false),
                      ),
                    ],
                  ),
                ],
              ),
            ),

            const SizedBox(height: 18),
            _SectionHeader(
              title: '画面缩放模式',
              subtitle: isMobile
                  ? '控制远控画面在手机屏幕内的铺满方式（自动保存）'
                  : '控制远控画面在当前窗口内的铺满方式（自动保存）',
            ),
            const SizedBox(height: 10),
            _OptionCard(
              child: Wrap(
                spacing: 8,
                runSpacing: 8,
                children: <Widget>[
                  _SelectPill(
                    label: isMobile ? '适应屏幕（保持比例，无裁剪）' : '适应窗口（保持比例，无裁剪）',
                    selected: !fill,
                    onTap: () => controller.setFillViewport(false),
                  ),
                  _SelectPill(
                    label: isMobile ? '铺满屏幕（消除黑边）' : '铺满窗口（消除黑边）',
                    selected: fill,
                    onTap: () => controller.setFillViewport(true),
                  ),
                ],
              ),
            ),

            if (isMobile) ...<Widget>[
              const SizedBox(height: 18),
              const _SectionHeader(
                title: '远程音频',
                subtitle: '控制远控时是否播放被控端电脑声音（自动保存）',
              ),
              const SizedBox(height: 10),
              _OptionCard(
                child: Wrap(
                  spacing: 8,
                  runSpacing: 8,
                  children: <Widget>[
                    _SelectPill(
                      label: '传输被控端声音',
                      selected: controller.remoteAudioEnabled,
                      onTap: () => controller.setRemoteAudioEnabled(true),
                    ),
                    _SelectPill(
                      label: '静音（仅画面）',
                      selected: !controller.remoteAudioEnabled,
                      onTap: () => controller.setRemoteAudioEnabled(false),
                    ),
                  ],
                ),
              ),

              const SizedBox(height: 18),
              const _SectionHeader(
                title: '触控与悬浮偏好',
                subtitle: '移动端触控操控与悬浮状态显示偏好',
              ),
              const SizedBox(height: 10),
              _OptionCard(
                child: Wrap(
                  spacing: 8,
                  runSpacing: 8,
                  children: <Widget>[
                    _SelectPill(
                      label: TouchInteractionMode.directTouch.label,
                      selected: controller.touchMode == TouchInteractionMode.directTouch,
                      onTap: () => controller.setTouchMode(TouchInteractionMode.directTouch),
                    ),
                    _SelectPill(
                      label: TouchInteractionMode.trackpadPointer.label,
                      selected: controller.touchMode == TouchInteractionMode.trackpadPointer,
                      onTap: () => controller.setTouchMode(TouchInteractionMode.trackpadPointer),
                    ),
                    _SelectPill(
                      label: controller.showStatsHud ? '性能浮窗：开启' : '性能浮窗：关闭',
                      selected: controller.showStatsHud,
                      onTap: () => controller.setShowStatsHud(!controller.showStatsHud),
                    ),
                    _SelectPill(
                      label: controller.hudVisible ? '游戏虚拟按键 HUD：开启' : '游戏虚拟按键 HUD：关闭',
                      selected: controller.hudVisible,
                      onTap: () => controller.setHudVisible(!controller.hudVisible),
                    ),
                  ],
                ),
              ),
            ] else ...<Widget>[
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
