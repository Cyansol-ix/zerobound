import 'dart:io' show File;

import 'package:flutter/material.dart';

import '../../core/privacy_mode_prefs.dart';
import '../../core/session_controller.dart';

/// Opens the modal configuration dialog for「设置隐私屏保」:
/// lets the user pick built-in privacy themes or a custom local image, edit caption and
/// local-input blocking, preview live, and persist atomically to `privacy_prefs.json`.
Future<void> showPrivacyScreensaverSettingsDialog(
  BuildContext context,
  SessionController controller,
) async {
  final wasWinNative = controller.isWinNativeViewerActive;
  if (wasWinNative) {
    controller.setWinPopoverHole(open: true);
  }
  try {
    await showDialog<void>(
      context: context,
      barrierDismissible: true,
      builder: (BuildContext dialogContext) {
        return _PrivacyScreensaverDialog(controller: controller);
      },
    );
  } finally {
    if (wasWinNative) {
      controller.setWinPopoverHole(open: false);
    }
  }
}

class _PrivacyScreensaverDialog extends StatefulWidget {
  const _PrivacyScreensaverDialog({required this.controller});

  final SessionController controller;

  @override
  State<_PrivacyScreensaverDialog> createState() => _PrivacyScreensaverDialogState();
}

class _PrivacyScreensaverDialogState extends State<_PrivacyScreensaverDialog> {
  late PrivacyScreensaverPreset _preset;
  late String _customImagePath;
  late bool _blockLocalInput;
  late final TextEditingController _captionCtrl;
  late final TextEditingController _pathCtrl;
  String? _validationError;

  @override
  void initState() {
    super.initState();
    final current = widget.controller.privacyScreensaverConfig;
    _preset = current.preset;
    _customImagePath = current.customImagePath;
    _blockLocalInput = current.blockLocalInput;
    _captionCtrl = TextEditingController(text: current.customCaption);
    _pathCtrl = TextEditingController(text: current.customImagePath);
  }

  @override
  void dispose() {
    _captionCtrl.dispose();
    _pathCtrl.dispose();
    super.dispose();
  }

  Future<void> _pickLocalImage() async {
    final picked = await widget.controller.pickPrivacyScreensaverImage();
    if (!mounted || picked == null || picked.isEmpty) return;
    _applyCustomImagePath(picked);
  }

  void _applyCustomImagePath(String rawPath) {
    final imported = PrivacyPrefsStore.importCustomImageSync(rawPath);
    if (imported.error != null || imported.savedPath == null) {
      setState(() {
        _validationError = imported.error ?? '无法读取图片';
      });
      return;
    }
    setState(() {
      _validationError = null;
      _customImagePath = imported.savedPath!;
      _pathCtrl.text = imported.savedPath!;
      _preset = PrivacyScreensaverPreset.customImage;
    });
  }

  PrivacyScreensaverConfig? _buildValidatedConfig() {
    var finalPath = _customImagePath;
    if (_preset == PrivacyScreensaverPreset.customImage) {
      final typed = _pathCtrl.text.trim();
      if (typed.isEmpty) {
        setState(() => _validationError = '请先选择或输入有效的本地图片路径');
        return null;
      }
      if (typed != _customImagePath) {
        final imported = PrivacyPrefsStore.importCustomImageSync(typed);
        if (imported.error != null || imported.savedPath == null) {
          setState(() => _validationError = imported.error ?? '图片路径校验失败');
          return null;
        }
        finalPath = imported.savedPath!;
      } else if (!PrivacyScreensaverConfig.isSafeLocalPath(finalPath) ||
          !File(finalPath).existsSync()) {
        setState(() => _validationError = '自定义屏保图片不存在或格式不支持');
        return null;
      }
    }
    return PrivacyScreensaverConfig(
      preset: _preset,
      customImagePath: finalPath,
      customCaption: PrivacyScreensaverConfig.sanitizeCaption(_captionCtrl.text),
      blockLocalInput: _blockLocalInput,
    );
  }

  void _save({required bool applyNow}) {
    final cfg = _buildValidatedConfig();
    if (cfg == null) return;
    widget.controller.updatePrivacyScreensaverConfig(cfg, applyNow: applyNow);
    Navigator.of(context).pop();
  }

  Color _previewBgColor() {
    switch (_preset) {
      case PrivacyScreensaverPreset.obsidianShield:
        return const Color(0xFF0A0E18);
      case PrivacyScreensaverPreset.systemMaintenance:
        return const Color(0xFF0F172A);
      case PrivacyScreensaverPreset.focusWave:
        return const Color(0xFF0C1320);
      case PrivacyScreensaverPreset.customImage:
        return const Color(0xFF090D16);
    }
  }

  Color _previewAccentColor() {
    switch (_preset) {
      case PrivacyScreensaverPreset.obsidianShield:
        return const Color(0xFF38BDF8);
      case PrivacyScreensaverPreset.systemMaintenance:
        return const Color(0xFF60A5FA);
      case PrivacyScreensaverPreset.focusWave:
        return const Color(0xFF34D399);
      case PrivacyScreensaverPreset.customImage:
        return const Color(0xFF38BDF8);
    }
  }

  Widget _buildPreviewCard() {
    final caption = _captionCtrl.text.trim().isEmpty
        ? _preset.defaultCaption
        : _captionCtrl.text.trim();
    final hasValidImage = _preset == PrivacyScreensaverPreset.customImage &&
        _customImagePath.isNotEmpty &&
        File(_customImagePath).existsSync();

    return ClipRRect(
      borderRadius: BorderRadius.circular(12),
      child: Container(
        height: 156,
        width: double.infinity,
        decoration: BoxDecoration(
          color: _previewBgColor(),
          border: Border.all(
            color: const Color(0xFF38BDF8).withValues(alpha: 0.25),
          ),
          borderRadius: BorderRadius.circular(12),
        ),
        child: Stack(
          fit: StackFit.expand,
          children: <Widget>[
            if (hasValidImage)
              Image.file(
                File(_customImagePath),
                fit: BoxFit.cover,
                errorBuilder: (_, __, ___) => const Center(
                  child: Text(
                    '图片预览加载失败',
                    style: TextStyle(color: Color(0xFF94A3B8), fontSize: 12),
                  ),
                ),
              )
            else
              Center(
                child: Padding(
                  padding: const EdgeInsets.symmetric(horizontal: 20),
                  child: Column(
                    mainAxisSize: MainAxisSize.min,
                    children: <Widget>[
                      Container(
                        width: 44,
                        height: 4,
                        decoration: BoxDecoration(
                          color: _previewAccentColor(),
                          borderRadius: BorderRadius.circular(999),
                        ),
                      ),
                      const SizedBox(height: 14),
                      Text(
                        caption,
                        maxLines: 2,
                        overflow: TextOverflow.ellipsis,
                        textAlign: TextAlign.center,
                        style: const TextStyle(
                          color: Color(0xFFF1F5F9),
                          fontSize: 16,
                          fontWeight: FontWeight.w600,
                        ),
                      ),
                    ],
                  ),
                ),
              ),
            Positioned(
              left: 12,
              right: 12,
              bottom: 10,
              child: Container(
                padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 4),
                decoration: BoxDecoration(
                  color: Colors.black.withValues(alpha: 0.45),
                  borderRadius: BorderRadius.circular(6),
                ),
                child: const Text(
                  '被控端紧急退出：Ctrl+Alt+P / Ctrl+Alt+Del（macOS: ⌃⌥P）',
                  textAlign: TextAlign.center,
                  style: TextStyle(color: Color(0xFFCBD5E1), fontSize: 10.5),
                ),
              ),
            ),
          ],
        ),
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    return Dialog(
      backgroundColor: const Color(0xFF111827),
      shape: RoundedRectangleBorder(
        borderRadius: BorderRadius.circular(16),
        side: BorderSide(color: Colors.white.withValues(alpha: 0.12)),
      ),
      child: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 480),
        child: SingleChildScrollView(
          padding: const EdgeInsets.all(20),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: <Widget>[
              Row(
                children: <Widget>[
                  const Icon(
                    Icons.privacy_tip_outlined,
                    color: Color(0xFF38BDF8),
                    size: 22,
                  ),
                  const SizedBox(width: 8),
                  const Expanded(
                    child: Text(
                      '设置被控端隐私屏保',
                      style: TextStyle(
                        color: Colors.white,
                        fontSize: 17,
                        fontWeight: FontWeight.w700,
                      ),
                    ),
                  ),
                  IconButton(
                    icon: const Icon(Icons.close_rounded, color: Color(0xFF94A3B8), size: 20),
                    onPressed: () => Navigator.of(context).pop(),
                  ),
                ],
              ),
              const SizedBox(height: 12),
              _buildPreviewCard(),
              const SizedBox(height: 14),
              const Text(
                '屏保样式',
                style: TextStyle(color: Color(0xFFCBD5E1), fontSize: 12.5, fontWeight: FontWeight.w600),
              ),
              const SizedBox(height: 8),
              Wrap(
                spacing: 8,
                runSpacing: 8,
                children: PrivacyScreensaverPreset.values.map((PrivacyScreensaverPreset p) {
                  final selected = _preset == p;
                  return InkWell(
                    borderRadius: BorderRadius.circular(8),
                    onTap: () => setState(() {
                      _preset = p;
                      _validationError = null;
                    }),
                    child: Container(
                      padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 7),
                      decoration: BoxDecoration(
                        color: selected
                            ? const Color(0xFF2563EB)
                            : Colors.white.withValues(alpha: 0.06),
                        borderRadius: BorderRadius.circular(8),
                        border: Border.all(
                          color: selected
                              ? const Color(0xFF60A5FA)
                              : Colors.white.withValues(alpha: 0.12),
                        ),
                      ),
                      child: Text(
                        p.label,
                        style: TextStyle(
                          color: selected ? Colors.white : const Color(0xFFE2E8F0),
                          fontSize: 12.5,
                          fontWeight: selected ? FontWeight.w600 : FontWeight.w500,
                        ),
                      ),
                    ),
                  );
                }).toList(growable: false),
              ),
              if (_preset == PrivacyScreensaverPreset.customImage) ...<Widget>[
                const SizedBox(height: 14),
                const Text(
                  '自定义图片（PNG / JPG / BMP / WebP，<= 2 MB）',
                  style: TextStyle(color: Color(0xFFCBD5E1), fontSize: 12),
                ),
                const SizedBox(height: 6),
                Row(
                  children: <Widget>[
                    Expanded(
                      child: TextField(
                        controller: _pathCtrl,
                        style: const TextStyle(color: Colors.white, fontSize: 12.5),
                        decoration: InputDecoration(
                          isDense: true,
                          hintText: '选择或输入本地图片路径',
                          hintStyle: const TextStyle(color: Color(0xFF64748B), fontSize: 12),
                          filled: true,
                          fillColor: Colors.white.withValues(alpha: 0.06),
                          border: OutlineInputBorder(
                            borderRadius: BorderRadius.circular(8),
                            borderSide: BorderSide(color: Colors.white.withValues(alpha: 0.14)),
                          ),
                        ),
                      ),
                    ),
                    const SizedBox(width: 8),
                    FilledButton.tonalIcon(
                      onPressed: _pickLocalImage,
                      icon: const Icon(Icons.image_outlined, size: 16),
                      label: const Text('选择图片'),
                    ),
                  ],
                ),
              ],
              const SizedBox(height: 12),
              const Text(
                '自定义提示文案（可选，最多 64 字）',
                style: TextStyle(color: Color(0xFFCBD5E1), fontSize: 12),
              ),
              const SizedBox(height: 6),
              TextField(
                controller: _captionCtrl,
                maxLength: 64,
                onChanged: (_) => setState(() {}),
                style: const TextStyle(color: Colors.white, fontSize: 13),
                decoration: InputDecoration(
                  isDense: true,
                  counterText: '',
                  hintText: _preset.defaultCaption,
                  hintStyle: const TextStyle(color: Color(0xFF64748B), fontSize: 12.5),
                  filled: true,
                  fillColor: Colors.white.withValues(alpha: 0.06),
                  border: OutlineInputBorder(
                    borderRadius: BorderRadius.circular(8),
                    borderSide: BorderSide(color: Colors.white.withValues(alpha: 0.14)),
                  ),
                ),
              ),
              const SizedBox(height: 10),
              SwitchListTile.adaptive(
                contentPadding: EdgeInsets.zero,
                dense: true,
                activeTrackColor: const Color(0xFF2563EB),
                title: const Text(
                  '防窥期间屏蔽被控端本地键鼠输入',
                  style: TextStyle(color: Colors.white, fontSize: 13),
                ),
                subtitle: const Text(
                  '放行远程注入事件及 Ctrl+Alt+Del / 紧急退出热键',
                  style: TextStyle(color: Color(0xFF94A3B8), fontSize: 11.5),
                ),
                value: _blockLocalInput,
                onChanged: (bool v) => setState(() => _blockLocalInput = v),
              ),
              if (_validationError != null) ...<Widget>[
                const SizedBox(height: 8),
                Text(
                  _validationError!,
                  style: const TextStyle(color: Color(0xFFF87171), fontSize: 12),
                ),
              ],
              const SizedBox(height: 10),
              Container(
                padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 8),
                decoration: BoxDecoration(
                  color: const Color(0xFF10B981).withValues(alpha: 0.12),
                  borderRadius: BorderRadius.circular(8),
                  border: Border.all(
                    color: const Color(0xFF10B981).withValues(alpha: 0.28),
                  ),
                ),
                child: const Row(
                  children: <Widget>[
                    Icon(Icons.shield_outlined, color: Color(0xFF34D399), size: 16),
                    SizedBox(width: 8),
                    Expanded(
                      child: Text(
                        '5 秒心跳超时 + Ctrl+Alt+Del 硬看门狗：断连或进程异常将在 0.5 秒内自动恢复物理显示与本地输入。',
                        style: TextStyle(color: Color(0xFFD1FAE5), fontSize: 11.5, height: 1.35),
                      ),
                    ),
                  ],
                ),
              ),
              const SizedBox(height: 16),
              Row(
                mainAxisAlignment: MainAxisAlignment.end,
                children: <Widget>[
                  TextButton(
                    onPressed: () => Navigator.of(context).pop(),
                    child: const Text('取消'),
                  ),
                  const SizedBox(width: 8),
                  OutlinedButton(
                    onPressed: () => _save(applyNow: false),
                    child: const Text('仅保存'),
                  ),
                  const SizedBox(width: 8),
                  FilledButton(
                    onPressed: () => _save(applyNow: true),
                    child: const Text('保存并启用屏保'),
                  ),
                ],
              ),
            ],
          ),
        ),
      ),
    );
  }
}
