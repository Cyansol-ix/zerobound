import 'dart:math' as math;

import 'package:flutter/material.dart';

import '../../core/hud_models.dart';
import '../../core/session_controller.dart';

/// UU-style programmable Android virtual game HUD visual editor.
///
/// Supports drag positioning, radius/opacity tuning, adding/deleting VirtualStick / LookPad /
/// ActionButton / SkillWheel / Macro controls, preset switching (FPS / MOBA / Action RPG),
/// and strict 64 KiB schema-validated JSON import/export matching `crates/zb-input/src/imp/touch_hud.rs`.
class HudEditorPage extends StatefulWidget {
  const HudEditorPage({
    super.key,
    required this.controller,
  });

  final SessionController controller;

  @override
  State<HudEditorPage> createState() => _HudEditorPageState();
}

class _HudEditorPageState extends State<HudEditorPage> {
  late HudLayoutProfile _draft;
  String? _selectedId;
  int _addedCounter = 1;

  @override
  void initState() {
    super.initState();
    _draft = widget.controller.activeHudProfile;
    _selectedId = _draft.controls.isNotEmpty ? _draft.controls.first.id : null;
  }

  HudControl? get _selectedControl {
    for (final c in _draft.controls) {
      if (c.id == _selectedId) return c;
    }
    return null;
  }

  void _updateControl(HudControl updated) {
    final nextList = _draft.controls
        .map((HudControl c) => c.id == updated.id ? updated : c)
        .toList();
    setState(() {
      _draft = _draft.copyWith(controls: nextList);
    });
  }

  void _addControl(String typeTag) {
    if (_draft.controls.length >= HudLimits.maxHudControls) {
      _showToast('已达到最大控件数上限 (${HudLimits.maxHudControls})');
      return;
    }
    final id = '${typeTag}_${_addedCounter++}';
    late final HudControl created;
    switch (typeTag) {
      case 'stick':
        created = HudControl(
          id: id,
          priority: 10,
          kind: const VirtualStickControl(
            centerNorm: <double>[0.20, 0.65],
            radiusNorm: 0.11,
            deadzone: 0.12,
            dynamicCenter: true,
            outputMode: Wasd8WayStickMode(
              upHid: HidKey.w,
              downHid: HidKey.s,
              leftHid: HidKey.a,
              rightHid: HidKey.d,
              sprintOuterThreshold: 0.92,
              sprintHid: HidKey.leftShift,
            ),
          ),
        );
      case 'lookpad':
        created = HudControl(
          id: id,
          priority: 0,
          kind: const LookPadControl(
            regionNorm: <double>[0.50, 0.10, 0.95, 0.90],
            sensitivityX: 1.3,
            sensitivityY: 1.1,
            invertY: false,
            outputMode: FpsRelativeMouseLookMode(),
          ),
        );
      case 'skill':
        created = HudControl(
          id: id,
          priority: 20,
          kind: const SkillWheelControl(
            centerNorm: <double>[0.75, 0.60],
            radiusNorm: 0.06,
            cancelRadiusNorm: 0.18,
            aimRangeNorm: 0.30,
            label: 'Skill',
            skillHid: HidKey.q,
          ),
        );
      case 'macro':
        created = HudControl(
          id: id,
          priority: 20,
          kind: const ActionButtonControl(
            centerNorm: <double>[0.66, 0.45],
            radiusNorm: 0.055,
            label: 'Macro',
            trigger: KeyButtonTrigger(HidKey.num1),
            behavior: MacroSequenceBehavior(
              steps: <MacroStep>[
                MacroKeyDown(HidKey.num3),
                MacroDelayMs(25),
                MacroKeyUp(HidKey.num3),
                MacroDelayMs(40),
                MacroKeyDown(HidKey.num1),
                MacroDelayMs(25),
                MacroKeyUp(HidKey.num1),
              ],
            ),
            enablesGyroAim: false,
          ),
        );
      default:
        created = HudControl(
          id: id,
          priority: 20,
          kind: const ActionButtonControl(
            centerNorm: <double>[0.80, 0.55],
            radiusNorm: 0.06,
            label: 'Btn',
            trigger: KeyButtonTrigger(HidKey.space),
            behavior: TapBehavior(),
            enablesGyroAim: false,
          ),
        );
    }

    setState(() {
      _draft = _draft.copyWith(controls: <HudControl>[..._draft.controls, created]);
      _selectedId = created.id;
    });
  }

  void _deleteSelected() {
    if (_selectedId == null) return;
    final next = _draft.controls.where((HudControl c) => c.id != _selectedId).toList();
    setState(() {
      _draft = _draft.copyWith(controls: next);
      _selectedId = next.isNotEmpty ? next.first.id : null;
    });
  }

  void _applyAndSave() {
    try {
      widget.controller.setActiveHudProfile(_draft);
      _showToast('HUD 方案「${_draft.name}」校验通过并已应用');
    } on HudValidationException catch (err) {
      _showToast('校验失败: ${err.message}');
    }
  }

  void _openJsonModal() {
    final textCtrl = TextEditingController();
    try {
      textCtrl.text = _draft.toJsonString();
    } on HudValidationException catch (err) {
      textCtrl.text = '// 当前配置存在校验错误: ${err.message}';
    }

    showDialog<void>(
      context: context,
      builder: (BuildContext ctx) {
        String? jsonError;
        return StatefulBuilder(
          builder: (BuildContext dialogCtx, void Function(void Function()) setLocalState) {
            return AlertDialog(
              title: const Text('HUD JSON 方案导入 / 导出 (上限 64 KiB)'),
              content: SizedBox(
                width: 560,
                height: 360,
                child: Column(
                  children: <Widget>[
                    Expanded(
                      child: TextField(
                        controller: textCtrl,
                        maxLines: null,
                        expands: true,
                        style: const TextStyle(fontFamily: 'monospace', fontSize: 12),
                        decoration: InputDecoration(
                          border: const OutlineInputBorder(),
                          errorText: jsonError,
                        ),
                      ),
                    ),
                  ],
                ),
              ),
              actions: <Widget>[
                TextButton(
                  onPressed: () => Navigator.of(ctx).pop(),
                  child: const Text('关闭'),
                ),
                FilledButton(
                  onPressed: () {
                    try {
                      final imported = HudLayoutProfile.fromJsonString(textCtrl.text);
                      setState(() {
                        _draft = imported;
                        _selectedId =
                            imported.controls.isNotEmpty ? imported.controls.first.id : null;
                      });
                      Navigator.of(ctx).pop();
                      _showToast('成功导入 HUD 方案「${imported.name}」');
                    } on Object catch (err) {
                      setLocalState(() => jsonError = err.toString());
                    }
                  },
                  child: const Text('校验并导入'),
                ),
              ],
            );
          },
        );
      },
    ).whenComplete(textCtrl.dispose);
  }

  void _showToast(String msg) {
    if (!mounted) return;
    ScaffoldMessenger.of(context).showSnackBar(SnackBar(content: Text(msg)));
  }

  @override
  Widget build(BuildContext context) {
    return Column(
      children: <Widget>[
        _buildTopEditorBar(),
        Expanded(
          child: Row(
            children: <Widget>[
              Expanded(flex: 3, child: _buildInteractiveCanvas()),
              const VerticalDivider(width: 1),
              SizedBox(width: 300, child: _buildPropertyInspector()),
            ],
          ),
        ),
      ],
    );
  }

  Widget _buildTopEditorBar() {
    return Material(
      color: const Color(0xFF111827),
      child: Padding(
        padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 8),
        child: Wrap(
          spacing: 8,
          runSpacing: 8,
          crossAxisAlignment: WrapCrossAlignment.center,
          children: <Widget>[
            DropdownButton<String>(
              value: _presetKeyFor(_draft.profileId),
              items: const <DropdownMenuItem<String>>[
                DropdownMenuItem(value: 'fps', child: Text('预设: FPS 射击')),
                DropdownMenuItem(value: 'moba', child: Text('预设: MOBA 技能轮盘')),
                DropdownMenuItem(value: 'arpg', child: Text('预设: Action RPG 手柄')),
              ],
              onChanged: (String? key) {
                if (key == null) return;
                final preset = switch (key) {
                  'moba' => HudLayoutProfile.presetMobaAction(),
                  'arpg' => HudLayoutProfile.presetActionRpg(),
                  _ => HudLayoutProfile.presetFpsShooter(),
                };
                setState(() {
                  _draft = preset;
                  _selectedId = preset.controls.first.id;
                });
              },
            ),
            FilledButton.tonalIcon(
              onPressed: () => _addControl('stick'),
              icon: const Icon(Icons.gamepad, size: 16),
              label: const Text('+摇杆'),
            ),
            FilledButton.tonalIcon(
              onPressed: () => _addControl('btn'),
              icon: const Icon(Icons.radio_button_checked, size: 16),
              label: const Text('+按键'),
            ),
            FilledButton.tonalIcon(
              onPressed: () => _addControl('skill'),
              icon: const Icon(Icons.blur_circular, size: 16),
              label: const Text('+轮盘'),
            ),
            FilledButton.tonalIcon(
              onPressed: () => _addControl('lookpad'),
              icon: const Icon(Icons.crop_free, size: 16),
              label: const Text('+视口'),
            ),
            FilledButton.tonalIcon(
              onPressed: () => _addControl('macro'),
              icon: const Icon(Icons.bolt, size: 16),
              label: const Text('+宏序列'),
            ),
            OutlinedButton.icon(
              onPressed: _openJsonModal,
              icon: const Icon(Icons.code, size: 16),
              label: const Text('JSON 导入/导出'),
            ),
            FilledButton.icon(
              onPressed: _applyAndSave,
              icon: const Icon(Icons.check, size: 16),
              label: const Text('保存并生效'),
            ),
          ],
        ),
      ),
    );
  }

  String _presetKeyFor(String profileId) {
    if (profileId.contains('moba')) return 'moba';
    if (profileId.contains('action_rpg')) return 'arpg';
    return 'fps';
  }

  Widget _buildInteractiveCanvas() {
    return Container(
      margin: const EdgeInsets.all(12),
      decoration: BoxDecoration(
        color: const Color(0xFF0B1120),
        borderRadius: BorderRadius.circular(12),
        border: Border.all(color: Colors.white24),
      ),
      child: LayoutBuilder(
        builder: (BuildContext context, BoxConstraints constraints) {
          final size = Size(constraints.maxWidth, constraints.maxHeight);
          final minDim = math.min(size.width, size.height);
          return Stack(
            children: <Widget>[
              const Center(
                child: Text(
                  '拖拽调整 HUD 控件归一化位置 [0.0..1.0]',
                  style: TextStyle(color: Colors.white24, fontSize: 13),
                ),
              ),
              ..._draft.controls.map((HudControl ctrl) {
                final selected = ctrl.id == _selectedId;
                return _buildEditableControlWidget(ctrl, size, minDim, selected);
              }),
            ],
          );
        },
      ),
    );
  }

  Widget _buildEditableControlWidget(
    HudControl ctrl,
    Size canvas,
    double minDim,
    bool selected,
  ) {
    switch (ctrl.kind) {
      case LookPadControl(:final regionNorm):
        final left = regionNorm[0] * canvas.width;
        final top = regionNorm[1] * canvas.height;
        final width = (regionNorm[2] - regionNorm[0]) * canvas.width;
        final height = (regionNorm[3] - regionNorm[1]) * canvas.height;
        return Positioned(
          left: left,
          top: top,
          width: width,
          height: height,
          child: GestureDetector(
            onTap: () => setState(() => _selectedId = ctrl.id),
            child: Container(
              decoration: BoxDecoration(
                color: Colors.blueAccent.withAlpha(selected ? 45 : 22),
                border: Border.all(
                  color: selected ? Colors.amberAccent : Colors.blueAccent.withAlpha(120),
                  width: selected ? 2 : 1,
                ),
              ),
              alignment: Alignment.topLeft,
              padding: const EdgeInsets.all(6),
              child: Text(
                'LookPad (${ctrl.id})',
                style: const TextStyle(fontSize: 11, color: Colors.white70),
              ),
            ),
          ),
        );

      case VirtualStickControl(:final centerNorm, :final radiusNorm):
        return _buildDraggableCircle(
          ctrl: ctrl,
          canvas: canvas,
          minDim: minDim,
          centerNorm: centerNorm,
          radiusNorm: radiusNorm,
          label: 'STICK',
          color: Colors.cyanAccent,
          selected: selected,
          onCenterChanged: (List<double> next) {
            final k = ctrl.kind as VirtualStickControl;
            _updateControl(ctrl.copyWith(kind: k.copyWith(centerNorm: next)));
          },
        );

      case ActionButtonControl(:final centerNorm, :final radiusNorm, :final label):
        return _buildDraggableCircle(
          ctrl: ctrl,
          canvas: canvas,
          minDim: minDim,
          centerNorm: centerNorm,
          radiusNorm: radiusNorm,
          label: label,
          color: Colors.greenAccent,
          selected: selected,
          onCenterChanged: (List<double> next) {
            final k = ctrl.kind as ActionButtonControl;
            _updateControl(ctrl.copyWith(kind: k.copyWith(centerNorm: next)));
          },
        );

      case SkillWheelControl(:final centerNorm, :final radiusNorm, :final label):
        return _buildDraggableCircle(
          ctrl: ctrl,
          canvas: canvas,
          minDim: minDim,
          centerNorm: centerNorm,
          radiusNorm: radiusNorm,
          label: '轮盘 $label',
          color: Colors.purpleAccent,
          selected: selected,
          onCenterChanged: (List<double> next) {
            final k = ctrl.kind as SkillWheelControl;
            _updateControl(ctrl.copyWith(kind: k.copyWith(centerNorm: next)));
          },
        );
    }
  }

  Widget _buildDraggableCircle({
    required HudControl ctrl,
    required Size canvas,
    required double minDim,
    required List<double> centerNorm,
    required double radiusNorm,
    required String label,
    required Color color,
    required bool selected,
    required void Function(List<double>) onCenterChanged,
  }) {
    final radiusPx = radiusNorm * minDim;
    final left = centerNorm[0] * canvas.width - radiusPx;
    final top = centerNorm[1] * canvas.height - radiusPx;

    return Positioned(
      left: left,
      top: top,
      width: radiusPx * 2,
      height: radiusPx * 2,
      child: Opacity(
        opacity: _draft.globalOpacity,
        child: GestureDetector(
          onTap: () => setState(() => _selectedId = ctrl.id),
          onPanUpdate: (DragUpdateDetails d) {
            setState(() => _selectedId = ctrl.id);
            final nx = (centerNorm[0] + d.delta.dx / math.max(1.0, canvas.width)).clamp(0.02, 0.98);
            final ny = (centerNorm[1] + d.delta.dy / math.max(1.0, canvas.height)).clamp(0.02, 0.98);
            onCenterChanged(<double>[nx, ny]);
          },
          child: Container(
            decoration: BoxDecoration(
              shape: BoxShape.circle,
              color: color.withAlpha(selected ? 110 : 60),
              border: Border.all(
                color: selected ? Colors.amberAccent : color,
                width: selected ? 2.5 : 1.5,
              ),
            ),
            alignment: Alignment.center,
            child: Text(
              label,
              textAlign: TextAlign.center,
              style: const TextStyle(fontSize: 11, fontWeight: FontWeight.w700),
            ),
          ),
        ),
      ),
    );
  }

  Widget _buildPropertyInspector() {
    final selected = _selectedControl;
    return ListView(
      padding: const EdgeInsets.all(14),
      children: <Widget>[
        const Text('全局属性', style: TextStyle(fontWeight: FontWeight.w700)),
        const SizedBox(height: 8),
        Text('透明度: ${(_draft.globalOpacity * 100).round()}%'),
        Slider(
          value: _draft.globalOpacity.clamp(0.05, 1.0),
          min: 0.05,
          max: 1.0,
          onChanged: (double v) => setState(() => _draft = _draft.copyWith(globalOpacity: v)),
        ),
        const Divider(),
        if (selected == null)
          const Text('点击画布中的控件编辑属性', style: TextStyle(color: Colors.white60))
        else ...<Widget>[
          Row(
            children: <Widget>[
              Expanded(
                child: Text(
                  '控件: ${selected.id}',
                  style: const TextStyle(fontWeight: FontWeight.w700),
                  overflow: TextOverflow.ellipsis,
                ),
              ),
              IconButton(
                tooltip: '删除控件',
                onPressed: _deleteSelected,
                icon: const Icon(Icons.delete_outline, color: Colors.redAccent),
              ),
            ],
          ),
          Text('命中优先级 (Priority): ${selected.priority}'),
          Slider(
            value: selected.priority.toDouble().clamp(-128.0, 127.0),
            min: -128.0,
            max: 127.0,
            divisions: 255,
            onChanged: (double v) => _updateControl(selected.copyWith(priority: v.round())),
          ),
          ..._buildKindSpecificInspector(selected),
        ],
      ],
    );
  }

  List<Widget> _buildKindSpecificInspector(HudControl ctrl) {
    switch (ctrl.kind) {
      case VirtualStickControl():
        final k = ctrl.kind as VirtualStickControl;
        return <Widget>[
          Text('半径: ${k.radiusNorm.toStringAsFixed(2)}'),
          Slider(
            value: k.radiusNorm.clamp(0.01, 0.50),
            min: 0.01,
            max: 0.50,
            onChanged: (double v) => _updateControl(ctrl.copyWith(kind: k.copyWith(radiusNorm: v))),
          ),
          Text('死区: ${(k.deadzone * 100).round()}%'),
          Slider(
            value: k.deadzone.clamp(0.0, 0.80),
            min: 0.0,
            max: 0.80,
            onChanged: (double v) => _updateControl(ctrl.copyWith(kind: k.copyWith(deadzone: v))),
          ),
          SwitchListTile(
            contentPadding: EdgeInsets.zero,
            title: const Text('动态落点中心'),
            value: k.dynamicCenter,
            onChanged: (bool v) =>
                _updateControl(ctrl.copyWith(kind: k.copyWith(dynamicCenter: v))),
          ),
        ];

      case LookPadControl():
        final k = ctrl.kind as LookPadControl;
        return <Widget>[
          Text('水平灵敏度: ${k.sensitivityX.toStringAsFixed(2)}'),
          Slider(
            value: k.sensitivityX.clamp(0.05, 20.0),
            min: 0.05,
            max: 20.0,
            onChanged: (double v) =>
                _updateControl(ctrl.copyWith(kind: k.copyWith(sensitivityX: v))),
          ),
          Text('垂直灵敏度: ${k.sensitivityY.toStringAsFixed(2)}'),
          Slider(
            value: k.sensitivityY.clamp(0.05, 20.0),
            min: 0.05,
            max: 20.0,
            onChanged: (double v) =>
                _updateControl(ctrl.copyWith(kind: k.copyWith(sensitivityY: v))),
          ),
          SwitchListTile(
            contentPadding: EdgeInsets.zero,
            title: const Text('反转 Y 轴'),
            value: k.invertY,
            onChanged: (bool v) => _updateControl(ctrl.copyWith(kind: k.copyWith(invertY: v))),
          ),
        ];

      case ActionButtonControl():
        final k = ctrl.kind as ActionButtonControl;
        return <Widget>[
          Text('按钮半径: ${k.radiusNorm.toStringAsFixed(2)}'),
          Slider(
            value: k.radiusNorm.clamp(0.01, 0.50),
            min: 0.01,
            max: 0.50,
            onChanged: (double v) => _updateControl(ctrl.copyWith(kind: k.copyWith(radiusNorm: v))),
          ),
          SwitchListTile(
            contentPadding: EdgeInsets.zero,
            title: const Text('按住激活陀螺仪瞄准'),
            value: k.enablesGyroAim,
            onChanged: (bool v) =>
                _updateControl(ctrl.copyWith(kind: k.copyWith(enablesGyroAim: v))),
          ),
          if (k.behavior case TurboBehavior(:final hz)) ...<Widget>[
            Text('连发频率: $hz Hz (上限 ${HudLimits.maxTurboHz} Hz)'),
            Slider(
              value: hz.toDouble().clamp(1.0, HudLimits.maxTurboHz.toDouble()),
              min: 1.0,
              max: HudLimits.maxTurboHz.toDouble(),
              divisions: HudLimits.maxTurboHz - 1,
              onChanged: (double v) => _updateControl(
                ctrl.copyWith(kind: k.copyWith(behavior: TurboBehavior(hz: v.round()))),
              ),
            ),
          ],
        ];

      case SkillWheelControl():
        final k = ctrl.kind as SkillWheelControl;
        final safeMinCancel = k.radiusNorm.clamp(0.01, 0.50);
        return <Widget>[
          Text('技能键: ${HidKey.labelOf(k.skillHid)}'),
          Text('按钮半径: ${k.radiusNorm.toStringAsFixed(2)}'),
          Slider(
            value: safeMinCancel,
            min: 0.01,
            max: 0.50,
            onChanged: (double v) => _updateControl(
              ctrl.copyWith(
                kind: k.copyWith(
                  radiusNorm: v,
                  cancelRadiusNorm: math.max(k.cancelRadiusNorm, v).clamp(v, 0.75),
                ),
              ),
            ),
          ),
          Text('取消施法半径: ${k.cancelRadiusNorm.toStringAsFixed(2)}'),
          Slider(
            value: k.cancelRadiusNorm.clamp(safeMinCancel, 0.75),
            min: safeMinCancel,
            max: 0.75,
            onChanged: (double v) =>
                _updateControl(ctrl.copyWith(kind: k.copyWith(cancelRadiusNorm: v))),
          ),
        ];
    }
  }
}
