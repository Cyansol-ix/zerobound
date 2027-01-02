import 'dart:async';
import 'dart:convert';
import 'dart:math' as math;

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../../core/hud_models.dart';
import '../../core/hud_profile_store.dart';
import '../../core/session_controller.dart';

enum _ActionTriggerTab {
  keyboard('键盘单键'),
  chord('组合快捷键'),
  mouse('鼠标按键'),
  gamepad('手柄按键'),
  macro('宏连招');

  const _ActionTriggerTab(this.label);
  final String label;
}

enum _SimpleBehaviorKind {
  tap('点按'),
  hold('长按'),
  toggle('切换'),
  turbo('连发');

  const _SimpleBehaviorKind(this.label);
  final String label;
}

/// Mobile-friendly visual editor for programmable game virtual HUD layouts.
///
/// Supports landscape and portrait layouts with:
/// - Full-screen interactive canvas with normalized coordinate grid & safe-area guides
/// - Direct touch drag-and-drop positioning and on-canvas resize handles
/// - Global and per-control opacity sliders, size/position fine-tuning, and label editing
/// - Visual grouped key-mapping pickers (keyboard A-Z/0-9/F1-F12/arrows/modifiers, mouse,
///   gamepad A/B/X/Y/LB/RB/LT/RT/Start/Back/L3/R3/DPad, chord shortcuts, and timed macros)
/// - Multi-profile local persistence (switch, create blank/template, save-as, rename,
///   duplicate, delete, reset presets, and 64 KiB schema-validated JSON import/export)
class HudEditorPage extends StatefulWidget {
  const HudEditorPage({
    super.key,
    required this.controller,
    this.initialProfiles,
    this.initialActiveProfileId,
    this.profileStore,
    this.onApplyProfile,
    this.onProfilesChanged,
    this.onClose,
  });

  final SessionController controller;
  final List<HudLayoutProfile>? initialProfiles;
  final String? initialActiveProfileId;
  final HudProfileStore? profileStore;
  final void Function(HudLayoutProfile profile)? onApplyProfile;
  final void Function(List<HudLayoutProfile> profiles, String activeProfileId)?
      onProfilesChanged;
  final VoidCallback? onClose;

  @override
  State<HudEditorPage> createState() => _HudEditorPageState();
}

class _HudEditorPageState extends State<HudEditorPage> {
  late final HudProfileStore _store;
  late List<HudLayoutProfile> _profiles;
  late String _activeProfileId;
  late HudLayoutProfile _draft;

  String? _selectedId;
  int _addedCounter = 1;
  bool _hasUnsavedChanges = false;
  bool _showGrid = true;
  bool _inspectorOpen = true;
  int _inspectorTabIndex = 0; // 0 = 控件属性, 1 = 方案管理

  final TextEditingController _labelCtrl = TextEditingController();
  String? _labelBoundControlId;

  @override
  void initState() {
    super.initState();
    _store = widget.profileStore ?? HudProfileStore.instance;
    final loaded = _loadInitialLibrary();
    _profiles = List<HudLayoutProfile>.of(loaded.profiles);
    _activeProfileId = loaded.activeProfileId;
    _draft = loaded.activeProfile;
    _selectedId = _draft.controls.isNotEmpty ? _draft.controls.first.id : null;
    _syncLabelController();
  }

  @override
  void dispose() {
    _labelCtrl.dispose();
    super.dispose();
  }

  HudProfileLibrary _loadInitialLibrary() {
    final List<HudLayoutProfile> baseList;
    String candidateActiveId;
    if (widget.initialProfiles != null && widget.initialProfiles!.isNotEmpty) {
      baseList = List<HudLayoutProfile>.of(widget.initialProfiles!);
      candidateActiveId = widget.initialActiveProfileId ??
          widget.controller.activeHudProfile.profileId;
    } else {
      final persisted = _store.loadSync();
      baseList = List<HudLayoutProfile>.of(persisted.profiles);
      candidateActiveId = widget.initialActiveProfileId ??
          (persisted.findById(widget.controller.activeHudProfile.profileId) != null
              ? widget.controller.activeHudProfile.profileId
              : persisted.activeProfileId);
    }

    final exists = baseList.any(
      (HudLayoutProfile item) => item.profileId == candidateActiveId,
    );
    if (!exists) {
      final ctrlActive = widget.controller.activeHudProfile;
      final ctrlExists = baseList.any(
        (HudLayoutProfile item) => item.profileId == ctrlActive.profileId,
      );
      if (ctrlExists) {
        candidateActiveId = ctrlActive.profileId;
      } else {
        candidateActiveId = baseList.first.profileId;
      }
    }

    return HudProfileLibrary(
      activeProfileId: candidateActiveId,
      profiles: baseList,
    );
  }

  HudControl? get _selectedControl {
    final targetId = _selectedId;
    if (targetId == null) return null;
    for (final ctrl in _draft.controls) {
      if (ctrl.id == targetId) return ctrl;
    }
    return null;
  }

  void _syncLabelController() {
    final selected = _selectedControl;
    final currentLabel = switch (selected?.kind) {
      ActionButtonControl(:final label) => label,
      SkillWheelControl(:final label) => label,
      _ => '',
    };
    if (_labelBoundControlId != selected?.id || _labelCtrl.text != currentLabel) {
      _labelBoundControlId = selected?.id;
      _labelCtrl.value = TextEditingValue(
        text: currentLabel,
        selection: TextSelection.collapsed(offset: currentLabel.length),
      );
    }
  }

  void _selectControl(String? id) {
    setState(() {
      _selectedId = id;
      _syncLabelController();
    });
  }

  void _updateDraft(HudLayoutProfile next, {bool markDirty = true}) {
    setState(() {
      _draft = next;
      if (markDirty) _hasUnsavedChanges = true;
      _syncLabelController();
    });
  }

  void _updateControl(HudControl updated) {
    final nextList = _draft.controls
        .map((HudControl c) => c.id == updated.id ? updated : c)
        .toList();
    _updateDraft(_draft.copyWith(controls: nextList));
  }

  String _nextUniqueControlId(String prefix) {
    final existing = _draft.controls.map((HudControl c) => c.id).toSet();
    while (true) {
      final candidate = '${prefix}_${_addedCounter++}';
      if (!existing.contains(candidate)) return candidate;
    }
  }

  void _addControl(String typeTag) {
    if (_draft.controls.length >= HudLimits.maxHudControls) {
      _showToast('已达到最大控件数上限 (${HudLimits.maxHudControls})');
      return;
    }
    final id = _nextUniqueControlId(typeTag);
    late final HudControl created;
    switch (typeTag) {
      case 'stick':
        created = HudControl(
          id: id,
          priority: 10,
          kind: const VirtualStickControl(
            centerNorm: <double>[0.18, 0.70],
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
            centerNorm: <double>[0.75, 0.62],
            radiusNorm: 0.06,
            cancelRadiusNorm: 0.18,
            aimRangeNorm: 0.30,
            label: '技能',
            skillHid: HidKey.q,
          ),
        );
      case 'macro':
        created = HudControl(
          id: id,
          priority: 20,
          kind: const ActionButtonControl(
            centerNorm: <double>[0.68, 0.45],
            radiusNorm: 0.055,
            label: '宏连招',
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
            centerNorm: <double>[0.80, 0.56],
            radiusNorm: 0.06,
            label: '跳跃',
            trigger: KeyButtonTrigger(HidKey.space),
            behavior: TapBehavior(),
            enablesGyroAim: false,
          ),
        );
    }

    setState(() {
      _draft = _draft.copyWith(controls: <HudControl>[..._draft.controls, created]);
      _selectedId = created.id;
      _hasUnsavedChanges = true;
      _inspectorTabIndex = 0;
      _syncLabelController();
    });
  }

  void _duplicateSelectedControl() {
    final selected = _selectedControl;
    if (selected == null) return;
    if (_draft.controls.length >= HudLimits.maxHudControls) {
      _showToast('已达到最大控件数上限 (${HudLimits.maxHudControls})');
      return;
    }
    final newId = _nextUniqueControlId('copy');
    final HudControlKind shiftedKind = switch (selected.kind) {
      VirtualStickControl k => k.copyWith(
          centerNorm: <double>[
            (k.centerNorm[0] + 0.05).clamp(0.04, 0.96),
            (k.centerNorm[1] + 0.05).clamp(0.04, 0.96),
          ],
        ),
      ActionButtonControl k => k.copyWith(
          centerNorm: <double>[
            (k.centerNorm[0] + 0.05).clamp(0.04, 0.96),
            (k.centerNorm[1] + 0.05).clamp(0.04, 0.96),
          ],
        ),
      SkillWheelControl k => k.copyWith(
          centerNorm: <double>[
            (k.centerNorm[0] + 0.05).clamp(0.04, 0.96),
            (k.centerNorm[1] + 0.05).clamp(0.04, 0.96),
          ],
        ),
      LookPadControl k => k.copyWith(
          regionNorm: <double>[
            (k.regionNorm[0] + 0.02).clamp(0.0, 0.85),
            (k.regionNorm[1] + 0.02).clamp(0.0, 0.85),
            (k.regionNorm[2] + 0.02).clamp(0.15, 1.0),
            (k.regionNorm[3] + 0.02).clamp(0.15, 1.0),
          ],
        ),
    };
    final clone = selected.copyWith(id: newId, kind: shiftedKind);
    setState(() {
      _draft = _draft.copyWith(controls: <HudControl>[..._draft.controls, clone]);
      _selectedId = clone.id;
      _hasUnsavedChanges = true;
      _syncLabelController();
    });
  }

  void _deleteSelectedControl() {
    final targetId = _selectedId;
    if (targetId == null) return;
    final next = _draft.controls.where((HudControl c) => c.id != targetId).toList();
    setState(() {
      _draft = _draft.copyWith(controls: next);
      _selectedId = next.isNotEmpty ? next.first.id : null;
      _hasUnsavedChanges = true;
      _syncLabelController();
    });
  }

  // --- Multi-Profile Persistence & CRUD ---

  void _commitLibrary(HudProfileLibrary saved, {required HudLayoutProfile activeDraft}) {
    setState(() {
      _profiles = List<HudLayoutProfile>.of(saved.profiles);
      _activeProfileId = saved.activeProfileId;
      _draft = activeDraft;
      _hasUnsavedChanges = false;
      final keepSelection =
          _selectedId != null && activeDraft.controls.any((HudControl c) => c.id == _selectedId);
      _selectedId = keepSelection
          ? _selectedId
          : (activeDraft.controls.isNotEmpty ? activeDraft.controls.first.id : null);
      _syncLabelController();
    });
    if (widget.onProfilesChanged != null) {
      widget.onProfilesChanged!(
        List<HudLayoutProfile>.unmodifiable(_profiles),
        _activeProfileId,
      );
    } else if (widget.onApplyProfile != null) {
      widget.onApplyProfile!(activeDraft);
    } else {
      widget.controller.setActiveHudProfile(activeDraft);
    }
  }

  bool _saveAndApplyCurrentDraft({bool silent = false}) {
    try {
      _draft.validate();
      _draft.toJsonString(); // enforce 64 KiB cap
      final next = List<HudLayoutProfile>.of(_profiles);
      final idx = next.indexWhere(
        (HudLayoutProfile item) => item.profileId == _draft.profileId,
      );
      if (idx >= 0) {
        next[idx] = _draft;
      } else {
        next.add(_draft);
      }
      final saved = _store.saveSync(next, _draft.profileId);
      _commitLibrary(saved, activeDraft: saved.activeProfile);
      if (!silent) {
        _showToast('HUD 方案「${_draft.name}」已保存并生效');
      }
      return true;
    } on HudValidationException catch (err) {
      _showToast('校验失败: ${err.message}');
      return false;
    }
  }

  Future<void> _switchToProfile(String targetProfileId) async {
    if (targetProfileId == _draft.profileId && !_hasUnsavedChanges) return;
    if (_hasUnsavedChanges) {
      final decision = await _showDarkDialog<String>(
        builder: (BuildContext ctx) => AlertDialog(
          title: const Text('当前方案有未保存改动'),
          content: Text('切换前是否先保存对「${_draft.name}」的修改？'),
          actions: <Widget>[
            TextButton(
              onPressed: () => Navigator.of(ctx).pop('cancel'),
              child: const Text('取消'),
            ),
            TextButton(
              onPressed: () => Navigator.of(ctx).pop('discard'),
              child: const Text('放弃改动'),
            ),
            FilledButton(
              onPressed: () => Navigator.of(ctx).pop('save'),
              child: const Text('保存并切换'),
            ),
          ],
        ),
      );
      if (!mounted || decision == null || decision == 'cancel') return;
      if (decision == 'save' && !_saveAndApplyCurrentDraft(silent: true)) return;
    }

    try {
      final saved = _store.saveSync(_profiles, targetProfileId);
      _commitLibrary(saved, activeDraft: saved.activeProfile);
      _showToast('已切换至方案「${saved.activeProfile.name}」');
    } on HudValidationException catch (err) {
      _showToast('切换失败: ${err.message}');
    }
  }

  Future<void> _createNewProfileDialog({HudLayoutProfile? template}) async {
    final defaultName = template == null ? '自定义方案 ${_profiles.length + 1}' : '${template.name} 自定义';
    final name = await _promptTextDialog(
      title: template == null ? '新建空白 HUD 方案' : '基于模板新建方案',
      hintText: '输入方案名称（如：CS2 四指、原神手柄）',
      initialValue: defaultName,
      confirmText: '创建',
    );
    if (name == null || !mounted) return;
    try {
      final newId = HudLayoutProfile.generateUniqueProfileId(
        name,
        existingIds: _profiles.map((HudLayoutProfile item) => item.profileId),
      );
      final created = template == null
          ? HudLayoutProfile.blank(profileId: newId, name: name)
          : template.copyWith(profileId: newId, name: name);
      final next = <HudLayoutProfile>[..._profiles, created];
      final saved = _store.saveSync(next, created.profileId);
      _commitLibrary(saved, activeDraft: saved.activeProfile);
      _showToast('已创建并切换至「${created.name}」');
    } on HudValidationException catch (err) {
      _showToast('创建失败: ${err.message}');
    }
  }

  Future<void> _saveAsNewProfileDialog() async {
    final name = await _promptTextDialog(
      title: '另存为新方案',
      hintText: '输入新方案名称',
      initialValue: '${_draft.name} (自定义)',
      confirmText: '另存为',
    );
    if (name == null || !mounted) return;
    try {
      final newId = HudLayoutProfile.generateUniqueProfileId(
        name,
        existingIds: _profiles.map((HudLayoutProfile item) => item.profileId),
      );
      final savedAs = _draft.copyWith(profileId: newId, name: name);
      savedAs.validate();
      final next = <HudLayoutProfile>[..._profiles, savedAs];
      final saved = _store.saveSync(next, savedAs.profileId);
      _commitLibrary(saved, activeDraft: saved.activeProfile);
      _showToast('已另存为新方案「${savedAs.name}」');
    } on HudValidationException catch (err) {
      _showToast('另存失败: ${err.message}');
    }
  }

  Future<void> _renameProfileDialog(HudLayoutProfile target) async {
    final newName = await _promptTextDialog(
      title: '重命名 HUD 方案',
      hintText: '输入新的方案名称',
      initialValue: target.name,
      confirmText: '保存名称',
    );
    if (newName == null || !mounted) return;
    try {
      final next = _profiles
          .map(
            (HudLayoutProfile item) =>
                item.profileId == target.profileId ? item.copyWith(name: newName) : item,
          )
          .toList();
      final nextDraft = target.profileId == _draft.profileId
          ? _draft.copyWith(name: newName)
          : _draft;
      final saved = _store.saveSync(next, _activeProfileId);
      _commitLibrary(saved, activeDraft: nextDraft);
      _showToast('方案已重命名为「$newName」');
    } on HudValidationException catch (err) {
      _showToast('重命名失败: ${err.message}');
    }
  }

  void _duplicateProfile(HudLayoutProfile target) {
    try {
      final source = target.profileId == _draft.profileId ? _draft : target;
      final copyName = '${source.name} (副本)';
      final newId = HudLayoutProfile.generateUniqueProfileId(
        copyName,
        existingIds: _profiles.map((HudLayoutProfile item) => item.profileId),
      );
      final clone = source.copyWith(profileId: newId, name: copyName);
      final next = <HudLayoutProfile>[..._profiles, clone];
      final saved = _store.saveSync(next, clone.profileId);
      _commitLibrary(saved, activeDraft: saved.activeProfile);
      _showToast('已复制方案「${clone.name}」');
    } on HudValidationException catch (err) {
      _showToast('复制失败: ${err.message}');
    }
  }

  Future<void> _deleteProfileDialog(HudLayoutProfile target) async {
    if (_profiles.length <= 1) {
      _showToast('至少需要保留 1 套 HUD 方案，无法删除');
      return;
    }
    final ok = await _showDarkDialog<bool>(
      builder: (BuildContext ctx) => AlertDialog(
        title: const Text('删除 HUD 方案'),
        content: Text('确定删除方案「${target.name}」吗？此操作不可撤销。'),
        actions: <Widget>[
          TextButton(
            onPressed: () => Navigator.of(ctx).pop(false),
            child: const Text('取消'),
          ),
          FilledButton(
            style: FilledButton.styleFrom(backgroundColor: Colors.redAccent),
            onPressed: () => Navigator.of(ctx).pop(true),
            child: const Text('确认删除'),
          ),
        ],
      ),
    );
    if (ok != true || !mounted) return;
    try {
      final next = _profiles
          .where((HudLayoutProfile item) => item.profileId != target.profileId)
          .toList();
      final nextActive =
          _activeProfileId == target.profileId ? next.first.profileId : _activeProfileId;
      final saved = _store.saveSync(next, nextActive);
      final nextDraft = target.profileId == _draft.profileId ? saved.activeProfile : _draft;
      _commitLibrary(saved, activeDraft: nextDraft);
      _showToast('已删除方案「${target.name}」');
    } on HudValidationException catch (err) {
      _showToast('删除失败: ${err.message}');
    }
  }

  Future<void> _resetBuiltInPresetsDialog() async {
    final choice = await _showDarkDialog<String>(
      builder: (BuildContext ctx) => AlertDialog(
        title: const Text('恢复默认预设'),
        content: const Text(
          '可选择仅恢复 3 套内置预设（FPS / MOBA / 动作 RPG）并保留自定义方案，或清空全部自定义方案。',
        ),
        actions: <Widget>[
          TextButton(
            onPressed: () => Navigator.of(ctx).pop(),
            child: const Text('取消'),
          ),
          OutlinedButton(
            onPressed: () => Navigator.of(ctx).pop('reset_all'),
            child: const Text('全部重置'),
          ),
          FilledButton(
            onPressed: () => Navigator.of(ctx).pop('keep_custom'),
            child: const Text('恢复内置并保留自定义'),
          ),
        ],
      ),
    );
    if (choice == null || !mounted) return;
    try {
      final keepCustom = choice == 'keep_custom';
      final builtIns = HudLayoutProfile.builtInPresets();
      final next = keepCustom
          ? <HudLayoutProfile>[
              ...builtIns,
              ..._profiles.where((HudLayoutProfile item) => !item.isBuiltIn),
            ]
          : builtIns;
      final nextActive = next.any((HudLayoutProfile item) => item.profileId == _activeProfileId)
          ? _activeProfileId
          : builtIns.first.profileId;
      final saved = _store.saveSync(next, nextActive);
      _commitLibrary(saved, activeDraft: saved.activeProfile);
      _showToast(keepCustom ? '已恢复 3 套内置预设（已保留自定义方案）' : '已重置为 3 套默认预设');
    } on HudValidationException catch (err) {
      _showToast('重置失败: ${err.message}');
    }
  }

  Future<void> _openTemplatePickerDialog() async {
    final selected = await _showDarkDialog<HudLayoutProfile>(
      builder: (BuildContext ctx) => SimpleDialog(
        title: const Text('选择新建模板'),
        children: <Widget>[
          SimpleDialogOption(
            onPressed: () => Navigator.of(ctx).pop(HudLayoutProfile.presetFpsShooter()),
            child: const ListTile(
              contentPadding: EdgeInsets.zero,
              leading: Icon(Icons.my_location),
              title: Text('FPS 射击模板'),
              subtitle: Text('WASD 摇杆 + 视角滑区 + 开火/开镜/换弹/拾取'),
            ),
          ),
          SimpleDialogOption(
            onPressed: () => Navigator.of(ctx).pop(HudLayoutProfile.presetMobaAction()),
            child: const ListTile(
              contentPadding: EdgeInsets.zero,
              leading: Icon(Icons.blur_circular),
              title: Text('MOBA 技能轮盘模板'),
              subtitle: Text('移动摇杆 + Q/W/E/R 技能轮盘 + 普攻/回城'),
            ),
          ),
          SimpleDialogOption(
            onPressed: () => Navigator.of(ctx).pop(HudLayoutProfile.presetActionRpg()),
            child: const ListTile(
              contentPadding: EdgeInsets.zero,
              leading: Icon(Icons.sports_esports),
              title: Text('动作 RPG 手柄模板'),
              subtitle: Text('虚拟手柄左右摇杆 + A/B/X/R3 手柄按键'),
            ),
          ),
        ],
      ),
    );
    if (selected != null && mounted) {
      await _createNewProfileDialog(template: selected);
    }
  }

  Future<void> _openJsonModal() async {
    final textCtrl = TextEditingController();
    try {
      textCtrl.text = _draft.toJsonString();
    } on HudValidationException catch (err) {
      textCtrl.text = '// 当前配置存在校验错误: ${err.message}';
    }

    await _showDarkDialog<void>(
      builder: (BuildContext ctx) {
        String? jsonError;
        return StatefulBuilder(
          builder: (BuildContext dialogCtx, void Function(void Function()) setLocalState) {
            final bytes = utf8.encode(textCtrl.text).length;
            final overLimit = bytes > HudLimits.maxHudJsonBytes;
            return AlertDialog(
              title: const Text('HUD 方案 JSON 导入 / 导出'),
              content: SizedBox(
                width: 540,
                height: 340,
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.stretch,
                  children: <Widget>[
                    Row(
                      children: <Widget>[
                        Text(
                          '当前体积: ${(bytes / 1024).toStringAsFixed(1)} / 64.0 KiB',
                          style: TextStyle(
                            fontSize: 12,
                            color: overLimit ? Colors.redAccent : Colors.white70,
                          ),
                        ),
                        const Spacer(),
                        TextButton.icon(
                          onPressed: () {
                            unawaited(Clipboard.setData(ClipboardData(text: textCtrl.text)));
                            _showToast('已复制方案 JSON 到剪贴板');
                          },
                          icon: const Icon(Icons.copy, size: 15),
                          label: const Text('复制'),
                        ),
                      ],
                    ),
                    const SizedBox(height: 6),
                    Expanded(
                      child: TextField(
                        controller: textCtrl,
                        maxLines: null,
                        expands: true,
                        onChanged: (_) => setLocalState(() => jsonError = null),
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
                OutlinedButton(
                  onPressed: () {
                    try {
                      final imported = HudLayoutProfile.fromJsonString(textCtrl.text);
                      final freshId = HudLayoutProfile.generateUniqueProfileId(
                        imported.name,
                        existingIds: _profiles.map((HudLayoutProfile item) => item.profileId),
                      );
                      final asNew = imported.copyWith(profileId: freshId);
                      final saved = _store.saveSync(
                        <HudLayoutProfile>[..._profiles, asNew],
                        asNew.profileId,
                      );
                      _commitLibrary(saved, activeDraft: saved.activeProfile);
                      Navigator.of(ctx).pop();
                      _showToast('已作为新方案导入「${asNew.name}」');
                    } on Object catch (err) {
                      setLocalState(() => jsonError = err.toString());
                    }
                  },
                  child: const Text('导入为新方案'),
                ),
                FilledButton(
                  onPressed: () {
                    try {
                      final imported = HudLayoutProfile.fromJsonString(textCtrl.text);
                      final replaced = imported.copyWith(profileId: _draft.profileId);
                      _updateDraft(replaced);
                      Navigator.of(ctx).pop();
                      _showToast('已载入至当前草稿「${replaced.name}」，点击保存生效');
                    } on Object catch (err) {
                      setLocalState(() => jsonError = err.toString());
                    }
                  },
                  child: const Text('覆盖当前草稿'),
                ),
              ],
            );
          },
        );
      },
    );
    textCtrl.dispose();
  }

  Future<String?> _promptTextDialog({
    required String title,
    required String hintText,
    required String initialValue,
    required String confirmText,
  }) async {
    final textCtrl = TextEditingController(text: initialValue);
    String? error;
    final result = await _showDarkDialog<String>(
      builder: (BuildContext ctx) => StatefulBuilder(
        builder: (BuildContext dialogCtx, void Function(void Function()) setLocalState) =>
            AlertDialog(
          title: Text(title),
          content: TextField(
            controller: textCtrl,
            autofocus: true,
            maxLength: 48,
            decoration: InputDecoration(
              hintText: hintText,
              border: const OutlineInputBorder(),
              errorText: error,
            ),
            onSubmitted: (_) {
              final trimmed = textCtrl.text.trim();
              if (trimmed.isEmpty) {
                setLocalState(() => error = '名称不能为空');
                return;
              }
              Navigator.of(ctx).pop(trimmed);
            },
          ),
          actions: <Widget>[
            TextButton(
              onPressed: () => Navigator.of(ctx).pop(),
              child: const Text('取消'),
            ),
            FilledButton(
              onPressed: () {
                final trimmed = textCtrl.text.trim();
                if (trimmed.isEmpty) {
                  setLocalState(() => error = '名称不能为空');
                  return;
                }
                if (utf8.encode(trimmed).length > 128) {
                  setLocalState(() => error = '名称过长（上限 128 字节）');
                  return;
                }
                Navigator.of(ctx).pop(trimmed);
              },
              child: Text(confirmText),
            ),
          ],
        ),
      ),
    );
    textCtrl.dispose();
    return result;
  }

  // --- Visual Key & Gamepad Pickers ---

  Future<int?> _showHidKeyPicker({
    required int currentCode,
    String title = '选择键盘按键',
  }) async {
    var activeGroupIndex = 0;
    for (var i = 0; i < HidKey.groups.length; i++) {
      if (HidKey.groups[i].codes.contains(currentCode)) {
        activeGroupIndex = i;
        break;
      }
    }

    return _showDarkDialog<int>(
      builder: (BuildContext ctx) => StatefulBuilder(
        builder: (BuildContext dialogCtx, void Function(void Function()) setLocalState) {
          final group = HidKey.groups[activeGroupIndex];
          return AlertDialog(
            title: Text(title, style: const TextStyle(fontSize: 16)),
            contentPadding: const EdgeInsets.fromLTRB(16, 12, 16, 8),
            content: SizedBox(
              width: 480,
              height: 320,
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.stretch,
                children: <Widget>[
                  SingleChildScrollView(
                    scrollDirection: Axis.horizontal,
                    child: Row(
                      children: List<Widget>.generate(HidKey.groups.length, (int i) {
                        final selected = i == activeGroupIndex;
                        return Padding(
                          padding: const EdgeInsets.only(right: 6),
                          child: ChoiceChip(
                            label: Text(
                              HidKey.groups[i].title,
                              style: const TextStyle(fontSize: 12),
                            ),
                            selected: selected,
                            onSelected: (_) => setLocalState(() => activeGroupIndex = i),
                          ),
                        );
                      }),
                    ),
                  ),
                  const SizedBox(height: 10),
                  Expanded(
                    child: SingleChildScrollView(
                      child: Wrap(
                        spacing: 6,
                        runSpacing: 6,
                        children: group.codes.map((int code) {
                          final isCurrent = code == currentCode;
                          return ChoiceChip(
                            label: Text(
                              HidKey.labelOf(code),
                              style: const TextStyle(fontSize: 12, fontWeight: FontWeight.w600),
                            ),
                            selected: isCurrent,
                            onSelected: (_) => Navigator.of(ctx).pop(code),
                          );
                        }).toList(),
                      ),
                    ),
                  ),
                ],
              ),
            ),
            actions: <Widget>[
              TextButton(
                onPressed: () => Navigator.of(ctx).pop(),
                child: const Text('取消'),
              ),
            ],
          );
        },
      ),
    );
  }

  Future<int?> _showGamepadButtonPicker({required int currentBit}) {
    return _showDarkDialog<int>(
      builder: (BuildContext ctx) => AlertDialog(
        title: const Text('选择手柄按键', style: TextStyle(fontSize: 16)),
        content: SizedBox(
          width: 420,
          child: Wrap(
            spacing: 8,
            runSpacing: 8,
            children: GamepadButtonBits.allButtons.map((int bit) {
              final isCurrent = bit == currentBit;
              return ChoiceChip(
                label: Text(
                  GamepadButtonBits.labelOf(bit),
                  style: const TextStyle(fontSize: 12.5, fontWeight: FontWeight.w600),
                ),
                selected: isCurrent,
                onSelected: (_) => Navigator.of(ctx).pop(bit),
              );
            }).toList(),
          ),
        ),
        actions: <Widget>[
          TextButton(
            onPressed: () => Navigator.of(ctx).pop(),
            child: const Text('取消'),
          ),
        ],
      ),
    );
  }

  Future<MacroStep?> _showAddMacroStepDialog() async {
    final choice = await _showDarkDialog<String>(
      builder: (BuildContext ctx) => SimpleDialog(
        title: const Text('添加宏步骤'),
        children: <Widget>[
          SimpleDialogOption(
            onPressed: () => Navigator.of(ctx).pop('key_tap'),
            child: const ListTile(
              contentPadding: EdgeInsets.zero,
              leading: Icon(Icons.keyboard_outlined),
              title: Text('键盘按下 + 松开 (快捷)'),
              subtitle: Text('自动添加 KeyDown -> 25ms -> KeyUp'),
            ),
          ),
          SimpleDialogOption(
            onPressed: () => Navigator.of(ctx).pop('key_down'),
            child: const ListTile(
              contentPadding: EdgeInsets.zero,
              leading: Icon(Icons.arrow_downward),
              title: Text('键盘按下 (KeyDown)'),
            ),
          ),
          SimpleDialogOption(
            onPressed: () => Navigator.of(ctx).pop('key_up'),
            child: const ListTile(
              contentPadding: EdgeInsets.zero,
              leading: Icon(Icons.arrow_upward),
              title: Text('键盘松开 (KeyUp)'),
            ),
          ),
          SimpleDialogOption(
            onPressed: () => Navigator.of(ctx).pop('mouse_down'),
            child: const ListTile(
              contentPadding: EdgeInsets.zero,
              leading: Icon(Icons.mouse_outlined),
              title: Text('鼠标按下 (MouseDown)'),
            ),
          ),
          SimpleDialogOption(
            onPressed: () => Navigator.of(ctx).pop('mouse_up'),
            child: const ListTile(
              contentPadding: EdgeInsets.zero,
              leading: Icon(Icons.mouse),
              title: Text('鼠标松开 (MouseUp)'),
            ),
          ),
          SimpleDialogOption(
            onPressed: () => Navigator.of(ctx).pop('delay'),
            child: const ListTile(
              contentPadding: EdgeInsets.zero,
              leading: Icon(Icons.timer_outlined),
              title: Text('插入延时 (DelayMs)'),
            ),
          ),
        ],
      ),
    );
    if (choice == null || !mounted) return null;
    if (choice == 'key_down' || choice == 'key_up') {
      final code = await _showHidKeyPicker(currentCode: HidKey.space);
      if (code == null) return null;
      return choice == 'key_down' ? MacroKeyDown(code) : MacroKeyUp(code);
    }
    if (choice == 'mouse_down' || choice == 'mouse_up') {
      final btn = await _showDarkDialog<int>(
        builder: (BuildContext ctx) => SimpleDialog(
          title: const Text('选择鼠标按键'),
          children: <int>[
            HudMouseButton.left,
            HudMouseButton.right,
            HudMouseButton.middle,
          ]
              .map(
                (int b) => SimpleDialogOption(
                  onPressed: () => Navigator.of(ctx).pop(b),
                  child: Text(HudMouseButton.labelOf(b)),
                ),
              )
              .toList(),
        ),
      );
      if (btn == null) return null;
      return choice == 'mouse_down' ? MacroMouseDown(btn) : MacroMouseUp(btn);
    }
    if (choice == 'delay') {
      final raw = await _promptTextDialog(
        title: '设置延时毫秒数',
        hintText: '1 ~ 2000 (总延时上限 5000 ms)',
        initialValue: '40',
        confirmText: '添加',
      );
      if (raw == null) return null;
      final ms = int.tryParse(raw.trim());
      if (ms == null || ms < 1 || ms > 5000) {
        _showToast('请输入 1..5000 的有效毫秒数');
        return null;
      }
      return MacroDelayMs(ms);
    }
    // Special quick tap handled via sentinel delay=-1? Handle cleanly in caller instead.
    if (choice == 'key_tap') {
      final code = await _showHidKeyPicker(currentCode: HidKey.num1, title: '选择快捷点击按键');
      if (code == null) return null;
      // Return KeyDown here? Better: insert all 3 steps directly via helper below.
      return MacroKeyDown(code | 0x10000);
    }
    return null;
  }

  void _showToast(String msg) {
    if (!mounted) return;
    ScaffoldMessenger.of(context)
      ..hideCurrentSnackBar()
      ..showSnackBar(
        SnackBar(
          content: Text(msg),
          duration: const Duration(milliseconds: 2200),
          behavior: SnackBarBehavior.floating,
        ),
      );
  }

  Future<void> _handleClose() async {
    if (_hasUnsavedChanges) {
      final action = await _showDarkDialog<String>(
        builder: (BuildContext ctx) => AlertDialog(
          title: const Text('退出 HUD 编辑器'),
          content: Text('方案「${_draft.name}」有未保存修改，是否保存后退出？'),
          actions: <Widget>[
            TextButton(
              onPressed: () => Navigator.of(ctx).pop('cancel'),
              child: const Text('继续编辑'),
            ),
            TextButton(
              onPressed: () => Navigator.of(ctx).pop('discard'),
              child: const Text('放弃修改'),
            ),
            FilledButton(
              onPressed: () => Navigator.of(ctx).pop('save'),
              child: const Text('保存并退出'),
            ),
          ],
        ),
      );
      if (!mounted || action == null || action == 'cancel') return;
      if (action == 'save' && !_saveAndApplyCurrentDraft(silent: true)) return;
    }
    if (widget.onClose != null) {
      widget.onClose!.call();
    } else if (Navigator.of(context).canPop()) {
      Navigator.of(context).pop();
    }
  }

  static ThemeData _buildDarkEditorTheme() {
    const surfaceBg = Color(0xFF101726);
    const cardBg = Color(0xFF162033);
    const textPrimary = Color(0xFFF1F5F9);
    const textSecondary = Color(0xFFCBD5E1);
    const accent = Color(0xFF3B82F6);
    final base = ThemeData.dark(useMaterial3: true);
    final scheme = ColorScheme.fromSeed(
      seedColor: accent,
      brightness: Brightness.dark,
      surface: surfaceBg,
      onSurface: textPrimary,
      onSurfaceVariant: textSecondary,
    );
    return base.copyWith(
      colorScheme: scheme,
      scaffoldBackgroundColor: const Color(0xEC090D16),
      textTheme: base.textTheme.apply(
        bodyColor: textPrimary,
        displayColor: textPrimary,
      ),
      iconTheme: const IconThemeData(color: textSecondary),
      listTileTheme: const ListTileThemeData(
        textColor: textPrimary,
        subtitleTextStyle: TextStyle(color: textSecondary, fontSize: 12),
        iconColor: textSecondary,
      ),
      inputDecorationTheme: InputDecorationTheme(
        filled: true,
        fillColor: cardBg,
        labelStyle: const TextStyle(color: textSecondary, fontSize: 12.5),
        hintStyle: const TextStyle(color: Color(0xFF94A3B8), fontSize: 12.5),
        helperStyle: const TextStyle(color: Color(0xFF94A3B8), fontSize: 11.5),
        border: OutlineInputBorder(
          borderRadius: BorderRadius.circular(10),
          borderSide: const BorderSide(color: Color(0x38FFFFFF)),
        ),
        enabledBorder: OutlineInputBorder(
          borderRadius: BorderRadius.circular(10),
          borderSide: const BorderSide(color: Color(0x30FFFFFF)),
        ),
        focusedBorder: OutlineInputBorder(
          borderRadius: BorderRadius.circular(10),
          borderSide: const BorderSide(color: accent, width: 1.4),
        ),
      ),
      segmentedButtonTheme: SegmentedButtonThemeData(
        style: ButtonStyle(
          foregroundColor: WidgetStateProperty.resolveWith<Color>(
            (Set<WidgetState> states) => states.contains(WidgetState.selected)
                ? const Color(0xFF0F172A)
                : textPrimary,
          ),
          backgroundColor: WidgetStateProperty.resolveWith<Color>(
            (Set<WidgetState> states) => states.contains(WidgetState.selected)
                ? const Color(0xFFE2E8F0)
                : const Color(0xFF162033),
          ),
          side: WidgetStateProperty.all(const BorderSide(color: Color(0x38FFFFFF))),
        ),
      ),
      chipTheme: base.chipTheme.copyWith(
        backgroundColor: cardBg,
        selectedColor: const Color(0xFF1D4ED8),
        labelStyle: const TextStyle(color: textPrimary, fontSize: 12),
        secondaryLabelStyle: const TextStyle(color: Colors.white, fontSize: 12),
        side: const BorderSide(color: Color(0x30FFFFFF)),
      ),
      outlinedButtonTheme: OutlinedButtonThemeData(
        style: OutlinedButton.styleFrom(
          foregroundColor: textPrimary,
          side: const BorderSide(color: Color(0x40FFFFFF)),
        ),
      ),
      textButtonTheme: TextButtonThemeData(
        style: TextButton.styleFrom(foregroundColor: const Color(0xFF93C5FD)),
      ),
      popupMenuTheme: const PopupMenuThemeData(
        color: Color(0xFF111827),
        textStyle: TextStyle(color: textPrimary, fontSize: 13),
      ),
    );
  }

  Future<T?> _showDarkDialog<T>({
    required WidgetBuilder builder,
    bool barrierDismissible = true,
  }) {
    return showDialog<T>(
      context: context,
      barrierDismissible: barrierDismissible,
      builder: (BuildContext ctx) => Theme(
        data: _buildDarkEditorTheme(),
        child: builder(ctx),
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    return Theme(
      data: _buildDarkEditorTheme(),
      child: Scaffold(
      backgroundColor: const Color(0xEC090D16),
      body: SafeArea(
        child: Column(
          children: <Widget>[
            _buildTopToolbar(),
            Expanded(
              child: LayoutBuilder(
                builder: (BuildContext context, BoxConstraints constraints) {
                  final isLandscapeWide =
                      constraints.maxWidth >= 660 && constraints.maxWidth > constraints.maxHeight;
                  if (isLandscapeWide) {
                    final drawerWidth = math.min(320.0, constraints.maxWidth * 0.42);
                    return Row(
                      children: <Widget>[
                        Expanded(
                          child: Stack(
                            children: <Widget>[
                              Positioned.fill(child: _buildInteractiveCanvas()),
                              if (!_inspectorOpen)
                                Positioned(
                                  right: 12,
                                  top: 12,
                                  child: _buildReopenInspectorPill(),
                                ),
                            ],
                          ),
                        ),
                        if (_inspectorOpen) ...<Widget>[
                          const VerticalDivider(width: 1, color: Color(0x28FFFFFF)),
                          SizedBox(
                            width: drawerWidth,
                            child: _buildInspectorPanel(compactHeader: false),
                          ),
                        ],
                      ],
                    );
                  }

                  // Portrait / compact phone layout: canvas on top, collapsible bottom sheet below.
                  final bottomHeight = (constraints.maxHeight * 0.47).clamp(240.0, 380.0);
                  return Column(
                    children: <Widget>[
                      Expanded(
                        child: Stack(
                          children: <Widget>[
                            Positioned.fill(child: _buildInteractiveCanvas()),
                            if (!_inspectorOpen)
                              Positioned(
                                right: 12,
                                bottom: 12,
                                child: _buildReopenInspectorPill(),
                              ),
                          ],
                        ),
                      ),
                      if (_inspectorOpen) ...<Widget>[
                        const Divider(height: 1, color: Color(0x28FFFFFF)),
                        SizedBox(
                          height: bottomHeight,
                          child: _buildInspectorPanel(compactHeader: true),
                        ),
                      ],
                    ],
                  );
                },
              ),
            ),
          ],
        ),
      ),
      ),
    );
  }

  Widget _buildReopenInspectorPill() {
    final sel = _selectedControl;
    return Material(
      color: const Color(0xDD111827),
      borderRadius: BorderRadius.circular(20),
      child: InkWell(
        borderRadius: BorderRadius.circular(20),
        onTap: () => setState(() => _inspectorOpen = true),
        child: Container(
          padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 7),
          decoration: BoxDecoration(
            borderRadius: BorderRadius.circular(20),
            border: Border.all(color: const Color(0x44FFFFFF)),
          ),
          child: Row(
            mainAxisSize: MainAxisSize.min,
            children: <Widget>[
              const Icon(Icons.tune, size: 15, color: Color(0xFF60A5FA)),
              const SizedBox(width: 6),
              Text(
                sel == null ? '展开属性面板' : '编辑 ${sel.id}',
                style: const TextStyle(
                  color: Colors.white,
                  fontSize: 12,
                  fontWeight: FontWeight.w600,
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }

  Widget _buildTopToolbar() {
    final canClose = widget.onClose != null || Navigator.of(context).canPop();
    return Container(
      height: 48,
      decoration: const BoxDecoration(
        color: Color(0xFF101726),
        border: Border(bottom: BorderSide(color: Color(0x26FFFFFF))),
      ),
      child: SingleChildScrollView(
        scrollDirection: Axis.horizontal,
        padding: const EdgeInsets.symmetric(horizontal: 8),
        child: Row(
          children: <Widget>[
            if (canClose)
              IconButton(
                tooltip: '关闭编辑器',
                onPressed: () => unawaited(_handleClose()),
                icon: const Icon(Icons.arrow_back_ios_new, size: 17, color: Colors.white),
              ),
            // Profile selector pill
            InkWell(
              borderRadius: BorderRadius.circular(10),
              onTap: () {
                setState(() {
                  _inspectorOpen = true;
                  _inspectorTabIndex = 1;
                });
              },
              child: Container(
                padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 6),
                decoration: BoxDecoration(
                  color: const Color(0x22FFFFFF),
                  borderRadius: BorderRadius.circular(10),
                  border: Border.all(color: const Color(0x33FFFFFF)),
                ),
                child: Row(
                  mainAxisSize: MainAxisSize.min,
                  children: <Widget>[
                    const Icon(Icons.layers_outlined, size: 15, color: Color(0xFF60A5FA)),
                    const SizedBox(width: 6),
                    ConstrainedBox(
                      constraints: const BoxConstraints(maxWidth: 150),
                      child: Text(
                        _draft.name,
                        overflow: TextOverflow.ellipsis,
                        style: const TextStyle(
                          color: Colors.white,
                          fontSize: 12.5,
                          fontWeight: FontWeight.w600,
                        ),
                      ),
                    ),
                    if (_hasUnsavedChanges) ...<Widget>[
                      const SizedBox(width: 5),
                      Container(
                        width: 7,
                        height: 7,
                        decoration: const BoxDecoration(
                          shape: BoxShape.circle,
                          color: Colors.amberAccent,
                        ),
                      ),
                    ],
                    const SizedBox(width: 4),
                    const Icon(Icons.expand_more, size: 16, color: Colors.white70),
                  ],
                ),
              ),
            ),
            const SizedBox(width: 8),
            // Add control dropdown menu
            PopupMenuButton<String>(
              tooltip: '添加 HUD 控件',
              onSelected: _addControl,
              itemBuilder: (BuildContext ctx) => const <PopupMenuEntry<String>>[
                PopupMenuItem<String>(
                  value: 'stick',
                  child: Row(
                    children: <Widget>[
                      Icon(Icons.gamepad, size: 18),
                      SizedBox(width: 8),
                      Text('添加虚拟摇杆 (WASD / 手柄)'),
                    ],
                  ),
                ),
                PopupMenuItem<String>(
                  value: 'btn',
                  child: Row(
                    children: <Widget>[
                      Icon(Icons.radio_button_checked, size: 18),
                      SizedBox(width: 8),
                      Text('添加动作按键 (键鼠 / 手柄)'),
                    ],
                  ),
                ),
                PopupMenuItem<String>(
                  value: 'skill',
                  child: Row(
                    children: <Widget>[
                      Icon(Icons.blur_circular, size: 18),
                      SizedBox(width: 8),
                      Text('添加技能轮盘 (MOBA)'),
                    ],
                  ),
                ),
                PopupMenuItem<String>(
                  value: 'lookpad',
                  child: Row(
                    children: <Widget>[
                      Icon(Icons.crop_free, size: 18),
                      SizedBox(width: 8),
                      Text('添加视角滑区 (LookPad)'),
                    ],
                  ),
                ),
                PopupMenuItem<String>(
                  value: 'macro',
                  child: Row(
                    children: <Widget>[
                      Icon(Icons.bolt, size: 18),
                      SizedBox(width: 8),
                      Text('添加宏连招按键'),
                    ],
                  ),
                ),
              ],
              child: Container(
                padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 6),
                decoration: BoxDecoration(
                  color: const Color(0x332577FF),
                  borderRadius: BorderRadius.circular(10),
                  border: Border.all(color: const Color(0x662577FF)),
                ),
                child: const Row(
                  mainAxisSize: MainAxisSize.min,
                  children: <Widget>[
                    Icon(Icons.add, size: 16, color: Color(0xFF93C5FD)),
                    SizedBox(width: 4),
                    Text(
                      '添加控件',
                      style: TextStyle(
                        color: Colors.white,
                        fontSize: 12.5,
                        fontWeight: FontWeight.w600,
                      ),
                    ),
                  ],
                ),
              ),
            ),
            const SizedBox(width: 6),
            IconButton(
              tooltip: _showGrid ? '隐藏坐标网格' : '显示坐标网格',
              onPressed: () => setState(() => _showGrid = !_showGrid),
              icon: Icon(
                _showGrid ? Icons.grid_on : Icons.grid_off,
                size: 18,
                color: _showGrid ? const Color(0xFF60A5FA) : Colors.white54,
              ),
            ),
            IconButton(
              tooltip: _inspectorOpen ? '折叠属性抽屉' : '展开属性抽屉',
              onPressed: () => setState(() => _inspectorOpen = !_inspectorOpen),
              icon: Icon(
                _inspectorOpen ? Icons.view_sidebar : Icons.view_sidebar_outlined,
                size: 18,
                color: _inspectorOpen ? const Color(0xFF60A5FA) : Colors.white70,
              ),
            ),
            IconButton(
              tooltip: 'JSON 导入 / 导出',
              onPressed: () => unawaited(_openJsonModal()),
              icon: const Icon(Icons.code, size: 18, color: Colors.white70),
            ),
            const SizedBox(width: 4),
            FilledButton.icon(
              style: FilledButton.styleFrom(
                backgroundColor: const Color(0xFF2577FF),
                padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 6),
                minimumSize: const Size(0, 32),
              ),
              onPressed: () => _saveAndApplyCurrentDraft(),
              icon: const Icon(Icons.check, size: 16),
              label: const Text('保存生效', style: TextStyle(fontSize: 12.5)),
            ),
          ],
        ),
      ),
    );
  }

  // --- Interactive Canvas ---

  Widget _buildInteractiveCanvas() {
    final orderedControls = List<HudControl>.of(_draft.controls)
      ..sort((HudControl a, HudControl b) => a.priority.compareTo(b.priority));

    return Container(
      margin: const EdgeInsets.all(8),
      decoration: BoxDecoration(
        color: const Color(0xFF070C17),
        borderRadius: BorderRadius.circular(12),
        border: Border.all(color: const Color(0x30FFFFFF)),
      ),
      clipBehavior: Clip.antiAlias,
      child: LayoutBuilder(
        builder: (BuildContext context, BoxConstraints constraints) {
          final size = Size(
            math.max(1.0, constraints.maxWidth),
            math.max(1.0, constraints.maxHeight),
          );
          final minDim = math.min(size.width, size.height);
          return Stack(
            fit: StackFit.expand,
            children: <Widget>[
              if (_showGrid)
                const IgnorePointer(
                  child: CustomPaint(
                    painter: _HudGridPainter(),
                  ),
                ),
              if (_draft.controls.isEmpty)
                const Center(
                  child: Text(
                    '当前方案为空 · 点击顶部「+ 添加控件」开始自由排布',
                    style: TextStyle(color: Colors.white38, fontSize: 13),
                  ),
                ),
              ...orderedControls.map((HudControl ctrl) {
                final selected = ctrl.id == _selectedId;
                return _buildEditableControlWidget(ctrl, size, minDim, selected);
              }),
              // Top-left live coordinate readout pill for selected control
              if (_selectedControl != null)
                Positioned(
                  left: 10,
                  top: 10,
                  child: IgnorePointer(
                    child: _buildCoordinateReadout(_selectedControl!),
                  ),
                ),
            ],
          );
        },
      ),
    );
  }

  Widget _buildCoordinateReadout(HudControl ctrl) {
    final String coordText = switch (ctrl.kind) {
      VirtualStickControl(:final centerNorm, :final radiusNorm) =>
        'X:${(centerNorm[0] * 100).toStringAsFixed(1)}%  Y:${(centerNorm[1] * 100).toStringAsFixed(1)}%  R:${(radiusNorm * 100).toStringAsFixed(1)}%',
      ActionButtonControl(:final centerNorm, :final radiusNorm) =>
        'X:${(centerNorm[0] * 100).toStringAsFixed(1)}%  Y:${(centerNorm[1] * 100).toStringAsFixed(1)}%  R:${(radiusNorm * 100).toStringAsFixed(1)}%',
      SkillWheelControl(:final centerNorm, :final radiusNorm) =>
        'X:${(centerNorm[0] * 100).toStringAsFixed(1)}%  Y:${(centerNorm[1] * 100).toStringAsFixed(1)}%  R:${(radiusNorm * 100).toStringAsFixed(1)}%',
      LookPadControl(:final regionNorm) =>
        'L:${(regionNorm[0] * 100).round()}% T:${(regionNorm[1] * 100).round()}% '
            'W:${((regionNorm[2] - regionNorm[0]) * 100).round()}% '
            'H:${((regionNorm[3] - regionNorm[1]) * 100).round()}%',
    };
    final effAlpha = (ctrl.effectiveOpacity(_draft.globalOpacity) * 100).round();
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 5),
      decoration: BoxDecoration(
        color: const Color(0xCC0F172A),
        borderRadius: BorderRadius.circular(14),
        border: Border.all(color: const Color(0x33FFFFFF)),
      ),
      child: Text(
        '${ctrl.id} · $coordText · 透明 $effAlpha%',
        style: const TextStyle(
          fontFamily: 'monospace',
          fontSize: 11,
          color: Color(0xFF93C5FD),
        ),
      ),
    );
  }

  Widget _buildEditableControlWidget(
    HudControl ctrl,
    Size canvas,
    double minDim,
    bool selected,
  ) {
    final effOpacity = ctrl.effectiveOpacity(_draft.globalOpacity);
    switch (ctrl.kind) {
      case LookPadControl():
        final k = ctrl.kind as LookPadControl;
        final region = k.regionNorm;
        final left = region[0] * canvas.width;
        final top = region[1] * canvas.height;
        final width = math.max(24.0, (region[2] - region[0]) * canvas.width);
        final height = math.max(24.0, (region[3] - region[1]) * canvas.height);
        final modeTag = k.outputMode is FpsRelativeMouseLookMode ? 'FPS鼠标' : '手柄右摇杆';

        return Positioned(
          left: left,
          top: top,
          width: width,
          height: height,
          child: Opacity(
            opacity: effOpacity,
            child: Stack(
              children: <Widget>[
                Positioned.fill(
                  child: GestureDetector(
                    onTap: () => _selectControl(ctrl.id),
                    onPanUpdate: (DragUpdateDetails d) {
                      if (_selectedId != ctrl.id) _selectControl(ctrl.id);
                      final wNorm = region[2] - region[0];
                      final hNorm = region[3] - region[1];
                      final nextL =
                          (region[0] + d.delta.dx / canvas.width).clamp(0.0, 1.0 - wNorm);
                      final nextT =
                          (region[1] + d.delta.dy / canvas.height).clamp(0.0, 1.0 - hNorm);
                      _updateControl(
                        ctrl.copyWith(
                          kind: k.copyWith(
                            regionNorm: <double>[nextL, nextT, nextL + wNorm, nextT + hNorm],
                          ),
                        ),
                      );
                    },
                    child: Container(
                      decoration: BoxDecoration(
                        color: const Color(0xFF3B82F6).withAlpha(selected ? 50 : 24),
                        borderRadius: BorderRadius.circular(8),
                        border: Border.all(
                          color: selected
                              ? Colors.amberAccent
                              : const Color(0xFF60A5FA).withAlpha(140),
                          width: selected ? 2.0 : 1.0,
                        ),
                      ),
                      alignment: Alignment.topLeft,
                      padding: const EdgeInsets.all(6),
                      child: Text(
                        '视角滑区 · $modeTag',
                        style: const TextStyle(
                          fontSize: 11,
                          color: Colors.white70,
                          fontWeight: FontWeight.w600,
                        ),
                      ),
                    ),
                  ),
                ),
                if (selected)
                  Positioned(
                    right: 2,
                    bottom: 2,
                    child: GestureDetector(
                      onPanUpdate: (DragUpdateDetails d) {
                        final nextR =
                            (region[2] + d.delta.dx / canvas.width).clamp(region[0] + 0.08, 1.0);
                        final nextB =
                            (region[3] + d.delta.dy / canvas.height).clamp(region[1] + 0.08, 1.0);
                        _updateControl(
                          ctrl.copyWith(
                            kind: k.copyWith(
                              regionNorm: <double>[region[0], region[1], nextR, nextB],
                            ),
                          ),
                        );
                      },
                      child: Container(
                        width: 22,
                        height: 22,
                        decoration: BoxDecoration(
                          color: Colors.amberAccent,
                          borderRadius: BorderRadius.circular(6),
                        ),
                        child: const Icon(
                          Icons.open_in_full,
                          size: 13,
                          color: Color(0xFF0F172A),
                        ),
                      ),
                    ),
                  ),
              ],
            ),
          ),
        );

      case VirtualStickControl():
        final k = ctrl.kind as VirtualStickControl;
        final subtitle = switch (k.outputMode) {
          Wasd8WayStickMode(:final upHid, :final leftHid, :final downHid, :final rightHid) =>
            '${HidKey.labelOf(upHid)}${HidKey.labelOf(leftHid)}${HidKey.labelOf(downHid)}${HidKey.labelOf(rightHid)}',
          AnalogGamepadStickMode(:final isRightStick) => isRightStick ? 'GP-R' : 'GP-L',
        };
        return _buildDraggableCircle(
          ctrl: ctrl,
          canvas: canvas,
          minDim: minDim,
          centerNorm: k.centerNorm,
          radiusNorm: k.radiusNorm,
          effectiveOpacity: effOpacity,
          label: '摇杆',
          subtitle: subtitle,
          color: Colors.cyanAccent,
          selected: selected,
          onCenterChanged: (List<double> next) =>
              _updateControl(ctrl.copyWith(kind: k.copyWith(centerNorm: next))),
          onRadiusChanged: (double nextR) =>
              _updateControl(ctrl.copyWith(kind: k.copyWith(radiusNorm: nextR))),
        );

      case ActionButtonControl():
        final k = ctrl.kind as ActionButtonControl;
        final subtitle = switch (k.behavior) {
          MacroChordBehavior(:final keys) => keys.map(HidKey.labelOf).join('+'),
          MacroSequenceBehavior(:final steps) => '宏(${steps.length}步)',
          TurboBehavior(:final hz) => '${k.trigger.shortDisplayLabel()}·${hz}Hz',
          _ => k.trigger.shortDisplayLabel(),
        };
        return _buildDraggableCircle(
          ctrl: ctrl,
          canvas: canvas,
          minDim: minDim,
          centerNorm: k.centerNorm,
          radiusNorm: k.radiusNorm,
          effectiveOpacity: effOpacity,
          label: k.label,
          subtitle: subtitle,
          color: const Color(0xFF34D399),
          selected: selected,
          onCenterChanged: (List<double> next) =>
              _updateControl(ctrl.copyWith(kind: k.copyWith(centerNorm: next))),
          onRadiusChanged: (double nextR) =>
              _updateControl(ctrl.copyWith(kind: k.copyWith(radiusNorm: nextR))),
        );

      case SkillWheelControl():
        final k = ctrl.kind as SkillWheelControl;
        return _buildDraggableCircle(
          ctrl: ctrl,
          canvas: canvas,
          minDim: minDim,
          centerNorm: k.centerNorm,
          radiusNorm: k.radiusNorm,
          effectiveOpacity: effOpacity,
          label: k.label,
          subtitle: '轮盘·${HidKey.labelOf(k.skillHid)}',
          color: const Color(0xFFC084FC),
          selected: selected,
          onCenterChanged: (List<double> next) =>
              _updateControl(ctrl.copyWith(kind: k.copyWith(centerNorm: next))),
          onRadiusChanged: (double nextR) => _updateControl(
            ctrl.copyWith(
              kind: k.copyWith(
                radiusNorm: nextR,
                cancelRadiusNorm: math.max(k.cancelRadiusNorm, nextR).clamp(nextR, 0.75),
              ),
            ),
          ),
        );
    }
  }

  Widget _buildDraggableCircle({
    required HudControl ctrl,
    required Size canvas,
    required double minDim,
    required List<double> centerNorm,
    required double radiusNorm,
    required double effectiveOpacity,
    required String label,
    required String subtitle,
    required Color color,
    required bool selected,
    required void Function(List<double>) onCenterChanged,
    required void Function(double) onRadiusChanged,
  }) {
    final radiusPx = (radiusNorm * minDim).clamp(18.0, minDim * 0.48);
    final left = centerNorm[0] * canvas.width - radiusPx;
    final top = centerNorm[1] * canvas.height - radiusPx;
    final diameter = radiusPx * 2;

    return Positioned(
      left: left,
      top: top,
      width: diameter,
      height: diameter,
      child: Stack(
        clipBehavior: Clip.none,
        children: <Widget>[
          Positioned.fill(
            child: Opacity(
              opacity: effectiveOpacity,
              child: GestureDetector(
                onTap: () => _selectControl(ctrl.id),
                onPanUpdate: (DragUpdateDetails d) {
                  if (_selectedId != ctrl.id) _selectControl(ctrl.id);
                  final nx = (centerNorm[0] + d.delta.dx / canvas.width).clamp(0.02, 0.98);
                  final ny = (centerNorm[1] + d.delta.dy / canvas.height).clamp(0.02, 0.98);
                  onCenterChanged(<double>[nx, ny]);
                },
                child: Container(
                  decoration: BoxDecoration(
                    shape: BoxShape.circle,
                    color: color.withAlpha(selected ? 110 : 58),
                    border: Border.all(
                      color: selected ? Colors.amberAccent : color,
                      width: selected ? 2.5 : 1.5,
                    ),
                  ),
                  alignment: Alignment.center,
                  padding: const EdgeInsets.all(4),
                  child: Column(
                    mainAxisAlignment: MainAxisAlignment.center,
                    children: <Widget>[
                      Text(
                        label,
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        textAlign: TextAlign.center,
                        style: const TextStyle(
                          fontSize: 11.5,
                          fontWeight: FontWeight.w700,
                          color: Colors.white,
                        ),
                      ),
                      if (diameter >= 48)
                        Text(
                          subtitle,
                          maxLines: 1,
                          overflow: TextOverflow.ellipsis,
                          textAlign: TextAlign.center,
                          style: const TextStyle(
                            fontSize: 9.5,
                            color: Colors.white70,
                          ),
                        ),
                    ],
                  ),
                ),
              ),
            ),
          ),
          if (selected)
            Positioned(
              right: -4,
              bottom: -4,
              child: GestureDetector(
                onPanUpdate: (DragUpdateDetails d) {
                  final deltaR = (d.delta.dx + d.delta.dy) * 0.5 / math.max(1.0, minDim);
                  final nextR = (radiusNorm + deltaR).clamp(0.02, 0.45);
                  onRadiusChanged(nextR);
                },
                child: Container(
                  width: 20,
                  height: 20,
                  decoration: BoxDecoration(
                    color: Colors.amberAccent,
                    shape: BoxShape.circle,
                    border: Border.all(color: const Color(0xFF0F172A), width: 1.5),
                  ),
                  child: const Icon(
                    Icons.open_in_full,
                    size: 11,
                    color: Color(0xFF0F172A),
                  ),
                ),
              ),
            ),
        ],
      ),
    );
  }

  // --- Collapsible Inspector Drawer ---

  Widget _buildInspectorPanel({required bool compactHeader}) {
    return Container(
      color: const Color(0xFF101726),
      child: Column(
        children: <Widget>[
          Container(
            padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 6),
            decoration: const BoxDecoration(
              border: Border(bottom: BorderSide(color: Color(0x22FFFFFF))),
            ),
            child: Row(
              children: <Widget>[
                Expanded(
                  child: SegmentedButton<int>(
                    showSelectedIcon: false,
                    style: const ButtonStyle(
                      visualDensity: VisualDensity.compact,
                    ),
                    segments: <ButtonSegment<int>>[
                      const ButtonSegment<int>(
                        value: 0,
                        label: Text('控件属性', style: TextStyle(fontSize: 12)),
                      ),
                      ButtonSegment<int>(
                        value: 1,
                        label: Text(
                          '方案 (${_profiles.length})',
                          style: const TextStyle(fontSize: 12),
                        ),
                      ),
                    ],
                    selected: <int>{_inspectorTabIndex},
                    onSelectionChanged: (Set<int> s) {
                      if (s.isNotEmpty) {
                        setState(() => _inspectorTabIndex = s.first);
                      }
                    },
                  ),
                ),
                const SizedBox(width: 4),
                IconButton(
                  tooltip: '折叠面板',
                  visualDensity: VisualDensity.compact,
                  onPressed: () => setState(() => _inspectorOpen = false),
                  icon: Icon(
                    compactHeader ? Icons.keyboard_arrow_down : Icons.chevron_right,
                    color: Colors.white70,
                  ),
                ),
              ],
            ),
          ),
          Expanded(
            child: _inspectorTabIndex == 0
                ? _buildControlInspectorTab()
                : _buildProfilesManagerTab(),
          ),
        ],
      ),
    );
  }

  Widget _buildControlInspectorTab() {
    final selected = _selectedControl;
    return ListView(
      padding: const EdgeInsets.fromLTRB(12, 10, 12, 20),
      children: <Widget>[
        _buildSectionCard(
          title: '全局显示',
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: <Widget>[
              _buildSliderRow(
                label: '全局透明度',
                valueText: '${(_draft.globalOpacity * 100).round()}%',
                value: _draft.globalOpacity.clamp(
                  HudLimits.minGlobalOpacity,
                  HudLimits.maxControlOpacity,
                ),
                min: HudLimits.minGlobalOpacity,
                max: HudLimits.maxControlOpacity,
                onChanged: (double v) => _updateDraft(_draft.copyWith(globalOpacity: v)),
              ),
            ],
          ),
        ),
        const SizedBox(height: 10),
        if (selected == null)
          _buildSectionCard(
            title: '未选中控件',
            child: const Text(
              '点击画布中任意控件以调整位置、大小、透明度与键位映射，或点击顶部「添加控件」。',
              style: TextStyle(color: Colors.white60, fontSize: 12.5),
            ),
          )
        else ...<Widget>[
          _buildSelectedControlHeader(selected),
          const SizedBox(height: 10),
          _buildOpacityAndGeometryCard(selected),
          const SizedBox(height: 10),
          _buildKindSpecificCard(selected),
        ],
      ],
    );
  }

  Widget _buildSelectedControlHeader(HudControl selected) {
    final kindTitle = switch (selected.kind) {
      VirtualStickControl() => '虚拟摇杆',
      LookPadControl() => '视角滑区',
      ActionButtonControl() => '动作按键',
      SkillWheelControl() => '技能轮盘',
    };
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 8),
      decoration: BoxDecoration(
        color: const Color(0x18FFFFFF),
        borderRadius: BorderRadius.circular(10),
        border: Border.all(color: const Color(0x28FFFFFF)),
      ),
      child: Row(
        children: <Widget>[
          Container(
            padding: const EdgeInsets.symmetric(horizontal: 7, vertical: 2),
            decoration: BoxDecoration(
              color: const Color(0x332577FF),
              borderRadius: BorderRadius.circular(6),
            ),
            child: Text(
              kindTitle,
              style: const TextStyle(
                fontSize: 11,
                fontWeight: FontWeight.w700,
                color: Color(0xFF93C5FD),
              ),
            ),
          ),
          const SizedBox(width: 8),
          Expanded(
            child: Text(
              selected.id,
              overflow: TextOverflow.ellipsis,
              style: const TextStyle(
                fontSize: 13,
                fontWeight: FontWeight.w700,
                color: Color(0xFFF1F5F9),
              ),
            ),
          ),
          IconButton(
            tooltip: '复制控件',
            visualDensity: VisualDensity.compact,
            onPressed: _duplicateSelectedControl,
            icon: const Icon(Icons.copy_outlined, size: 17, color: Colors.white70),
          ),
          IconButton(
            tooltip: '删除控件',
            visualDensity: VisualDensity.compact,
            onPressed: _deleteSelectedControl,
            icon: const Icon(Icons.delete_outline, size: 18, color: Colors.redAccent),
          ),
        ],
      ),
    );
  }

  Widget _buildOpacityAndGeometryCard(HudControl ctrl) {
    final hasCustomOpacity = ctrl.opacity != null;
    final ctrlOpacity = (ctrl.opacity ?? _draft.globalOpacity)
        .clamp(HudLimits.minControlOpacity, HudLimits.maxControlOpacity);

    return _buildSectionCard(
      title: '外观、位置与尺寸',
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: <Widget>[
          Row(
            children: <Widget>[
              const Expanded(
                child: Text(
                  '独立透明度（覆盖全局）',
                  style: TextStyle(fontSize: 12.5, color: Color(0xFFE2E8F0)),
                ),
              ),
              Switch.adaptive(
                value: hasCustomOpacity,
                onChanged: (bool enable) {
                  if (enable) {
                    _updateControl(ctrl.copyWith(opacity: ctrlOpacity));
                  } else {
                    _updateControl(ctrl.copyWith(clearOpacity: true));
                  }
                },
              ),
            ],
          ),
          if (hasCustomOpacity)
            _buildSliderRow(
              label: '控件透明度',
              valueText: '${(ctrlOpacity * 100).round()}%',
              value: ctrlOpacity,
              min: HudLimits.minControlOpacity,
              max: HudLimits.maxControlOpacity,
              onChanged: (double v) => _updateControl(ctrl.copyWith(opacity: v)),
            ),
          ..._buildGeometryControls(ctrl),
          _buildSliderRow(
            label: '命中层级 (Priority)',
            valueText: '${ctrl.priority}',
            value: ctrl.priority.toDouble().clamp(-128.0, 127.0),
            min: -128.0,
            max: 127.0,
            divisions: 255,
            onChanged: (double v) => _updateControl(ctrl.copyWith(priority: v.round())),
          ),
        ],
      ),
    );
  }

  List<Widget> _buildGeometryControls(HudControl ctrl) {
    switch (ctrl.kind) {
      case VirtualStickControl():
        final k = ctrl.kind as VirtualStickControl;
        return <Widget>[
          _buildSliderRow(
            label: '摇杆大小 (半径)',
            valueText: '${(k.radiusNorm * 100).toStringAsFixed(1)}%',
            value: k.radiusNorm.clamp(0.02, 0.45),
            min: 0.02,
            max: 0.45,
            onChanged: (double v) => _updateControl(ctrl.copyWith(kind: k.copyWith(radiusNorm: v))),
          ),
          _buildNudgeRow(
            centerNorm: k.centerNorm,
            onChanged: (List<double> next) =>
                _updateControl(ctrl.copyWith(kind: k.copyWith(centerNorm: next))),
          ),
        ];

      case ActionButtonControl():
        final k = ctrl.kind as ActionButtonControl;
        return <Widget>[
          _buildSliderRow(
            label: '按钮大小 (半径)',
            valueText: '${(k.radiusNorm * 100).toStringAsFixed(1)}%',
            value: k.radiusNorm.clamp(0.02, 0.45),
            min: 0.02,
            max: 0.45,
            onChanged: (double v) => _updateControl(ctrl.copyWith(kind: k.copyWith(radiusNorm: v))),
          ),
          _buildNudgeRow(
            centerNorm: k.centerNorm,
            onChanged: (List<double> next) =>
                _updateControl(ctrl.copyWith(kind: k.copyWith(centerNorm: next))),
          ),
        ];

      case SkillWheelControl():
        final k = ctrl.kind as SkillWheelControl;
        return <Widget>[
          _buildSliderRow(
            label: '轮盘大小 (半径)',
            valueText: '${(k.radiusNorm * 100).toStringAsFixed(1)}%',
            value: k.radiusNorm.clamp(0.02, 0.45),
            min: 0.02,
            max: 0.45,
            onChanged: (double v) => _updateControl(
              ctrl.copyWith(
                kind: k.copyWith(
                  radiusNorm: v,
                  cancelRadiusNorm: math.max(k.cancelRadiusNorm, v).clamp(v, 0.75),
                ),
              ),
            ),
          ),
          _buildNudgeRow(
            centerNorm: k.centerNorm,
            onChanged: (List<double> next) =>
                _updateControl(ctrl.copyWith(kind: k.copyWith(centerNorm: next))),
          ),
        ];

      case LookPadControl():
        final k = ctrl.kind as LookPadControl;
        final region = k.regionNorm;
        final curW = (region[2] - region[0]).clamp(0.08, 1.0);
        final curH = (region[3] - region[1]).clamp(0.08, 1.0);
        return <Widget>[
          _buildSliderRow(
            label: '区域宽度',
            valueText: '${(curW * 100).round()}%',
            value: curW,
            min: 0.08,
            max: 1.0,
            onChanged: (double w) {
              final nextL = region[0].clamp(0.0, 1.0 - w);
              _updateControl(
                ctrl.copyWith(
                  kind: k.copyWith(
                    regionNorm: <double>[nextL, region[1], nextL + w, region[3]],
                  ),
                ),
              );
            },
          ),
          _buildSliderRow(
            label: '区域高度',
            valueText: '${(curH * 100).round()}%',
            value: curH,
            min: 0.08,
            max: 1.0,
            onChanged: (double h) {
              final nextT = region[1].clamp(0.0, 1.0 - h);
              _updateControl(
                ctrl.copyWith(
                  kind: k.copyWith(
                    regionNorm: <double>[region[0], nextT, region[2], nextT + h],
                  ),
                ),
              );
            },
          ),
        ];
    }
  }

  Widget _buildNudgeRow({
    required List<double> centerNorm,
    required void Function(List<double>) onChanged,
  }) {
    void nudge(double dx, double dy) {
      onChanged(<double>[
        (centerNorm[0] + dx).clamp(0.02, 0.98),
        (centerNorm[1] + dy).clamp(0.02, 0.98),
      ]);
    }

    return Padding(
      padding: const EdgeInsets.only(top: 4, bottom: 4),
      child: Row(
        children: <Widget>[
          const Text('位置微调', style: TextStyle(fontSize: 12, color: Colors.white70)),
          const Spacer(),
          _NudgeButton(icon: Icons.keyboard_arrow_left, onTap: () => nudge(-0.005, 0)),
          const SizedBox(width: 4),
          _NudgeButton(icon: Icons.keyboard_arrow_up, onTap: () => nudge(0, -0.005)),
          const SizedBox(width: 4),
          _NudgeButton(icon: Icons.keyboard_arrow_down, onTap: () => nudge(0, 0.005)),
          const SizedBox(width: 4),
          _NudgeButton(icon: Icons.keyboard_arrow_right, onTap: () => nudge(0.005, 0)),
        ],
      ),
    );
  }

  Widget _buildKindSpecificCard(HudControl ctrl) {
    switch (ctrl.kind) {
      case ActionButtonControl():
        return _buildActionButtonInspector(ctrl, ctrl.kind as ActionButtonControl);
      case VirtualStickControl():
        return _buildVirtualStickInspector(ctrl, ctrl.kind as VirtualStickControl);
      case SkillWheelControl():
        return _buildSkillWheelInspector(ctrl, ctrl.kind as SkillWheelControl);
      case LookPadControl():
        return _buildLookPadInspector(ctrl, ctrl.kind as LookPadControl);
    }
  }

  _ActionTriggerTab _activeTriggerTabOf(ActionButtonControl k) {
    if (k.behavior is MacroChordBehavior) return _ActionTriggerTab.chord;
    if (k.behavior is MacroSequenceBehavior) return _ActionTriggerTab.macro;
    return switch (k.trigger) {
      KeyButtonTrigger() => _ActionTriggerTab.keyboard,
      MouseButtonTrigger() => _ActionTriggerTab.mouse,
      GamepadButtonTrigger() => _ActionTriggerTab.gamepad,
    };
  }

  _SimpleBehaviorKind _simpleBehaviorOf(ButtonBehavior b) {
    return switch (b) {
      HoldBehavior() => _SimpleBehaviorKind.hold,
      ToggleBehavior() => _SimpleBehaviorKind.toggle,
      TurboBehavior() => _SimpleBehaviorKind.turbo,
      _ => _SimpleBehaviorKind.tap,
    };
  }

  Widget _buildActionButtonInspector(HudControl ctrl, ActionButtonControl k) {
    final activeTab = _activeTriggerTabOf(k);
    final isSimpleTrigger =
        activeTab != _ActionTriggerTab.chord && activeTab != _ActionTriggerTab.macro;

    return _buildSectionCard(
      title: '键位映射与触发行为',
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: <Widget>[
          TextField(
            controller: _labelCtrl,
            maxLength: 16,
            style: const TextStyle(fontSize: 13),
            decoration: const InputDecoration(
              labelText: '按钮显示名称',
              isDense: true,
              counterText: '',
              border: OutlineInputBorder(),
            ),
            onChanged: (String text) {
              _updateControl(ctrl.copyWith(kind: k.copyWith(label: text)));
            },
          ),
          const SizedBox(height: 10),
          const Text('映射类型', style: TextStyle(fontSize: 12, color: Colors.white70)),
          const SizedBox(height: 6),
          Wrap(
            spacing: 6,
            runSpacing: 6,
            children: _ActionTriggerTab.values.map((_ActionTriggerTab tab) {
              return ChoiceChip(
                label: Text(tab.label, style: const TextStyle(fontSize: 11.5)),
                selected: tab == activeTab,
                onSelected: (_) => _switchActionTriggerTab(ctrl, k, tab),
              );
            }).toList(),
          ),
          const SizedBox(height: 10),
          if (activeTab == _ActionTriggerTab.keyboard) _buildKeyboardTriggerPicker(ctrl, k),
          if (activeTab == _ActionTriggerTab.mouse) _buildMouseTriggerPicker(ctrl, k),
          if (activeTab == _ActionTriggerTab.gamepad) _buildGamepadTriggerPicker(ctrl, k),
          if (activeTab == _ActionTriggerTab.chord) _buildChordEditor(ctrl, k),
          if (activeTab == _ActionTriggerTab.macro) _buildMacroSequenceEditor(ctrl, k),
          if (isSimpleTrigger) ...<Widget>[
            const Divider(height: 20, color: Color(0x22FFFFFF)),
            const Text('按压行为模式', style: TextStyle(fontSize: 12, color: Colors.white70)),
            const SizedBox(height: 6),
            Wrap(
              spacing: 6,
              runSpacing: 6,
              children: _SimpleBehaviorKind.values.map((_SimpleBehaviorKind bk) {
                return ChoiceChip(
                  label: Text(bk.label, style: const TextStyle(fontSize: 11.5)),
                  selected: bk == _simpleBehaviorOf(k.behavior),
                  onSelected: (_) {
                    final ButtonBehavior nextBehavior = switch (bk) {
                      _SimpleBehaviorKind.tap => const TapBehavior(),
                      _SimpleBehaviorKind.hold => const HoldBehavior(allowDragLook: true),
                      _SimpleBehaviorKind.toggle => const ToggleBehavior(),
                      _SimpleBehaviorKind.turbo => const TurboBehavior(hz: 12),
                    };
                    _updateControl(ctrl.copyWith(kind: k.copyWith(behavior: nextBehavior)));
                  },
                );
              }).toList(),
            ),
            if (k.behavior case HoldBehavior hold) ...<Widget>[
              SwitchListTile(
                contentPadding: EdgeInsets.zero,
                dense: true,
                title: const Text('按住同时拖动视角', style: TextStyle(fontSize: 12.5)),
                value: hold.allowDragLook,
                onChanged: (bool v) => _updateControl(
                  ctrl.copyWith(kind: k.copyWith(behavior: hold.copyWith(allowDragLook: v))),
                ),
              ),
              if (hold.allowDragLook) ...<Widget>[
                _buildSliderRow(
                  label: '拖动 X 灵敏度',
                  valueText: hold.dragSensitivityX.toStringAsFixed(2),
                  value: hold.dragSensitivityX.clamp(0.05, 10.0),
                  min: 0.05,
                  max: 10.0,
                  onChanged: (double v) => _updateControl(
                    ctrl.copyWith(
                      kind: k.copyWith(behavior: hold.copyWith(dragSensitivityX: v)),
                    ),
                  ),
                ),
                _buildSliderRow(
                  label: '拖动 Y 灵敏度',
                  valueText: hold.dragSensitivityY.toStringAsFixed(2),
                  value: hold.dragSensitivityY.clamp(0.05, 10.0),
                  min: 0.05,
                  max: 10.0,
                  onChanged: (double v) => _updateControl(
                    ctrl.copyWith(
                      kind: k.copyWith(behavior: hold.copyWith(dragSensitivityY: v)),
                    ),
                  ),
                ),
              ],
            ],
            if (k.behavior case TurboBehavior(:final hz))
              _buildSliderRow(
                label: '连发频率',
                valueText: '$hz Hz',
                value: hz.toDouble().clamp(1.0, HudLimits.maxTurboHz.toDouble()),
                min: 1.0,
                max: HudLimits.maxTurboHz.toDouble(),
                divisions: HudLimits.maxTurboHz - 1,
                onChanged: (double v) => _updateControl(
                  ctrl.copyWith(kind: k.copyWith(behavior: TurboBehavior(hz: v.round()))),
                ),
              ),
          ],
          const Divider(height: 18, color: Color(0x22FFFFFF)),
          SwitchListTile(
            contentPadding: EdgeInsets.zero,
            dense: true,
            title: const Text('按住激活陀螺仪瞄准', style: TextStyle(fontSize: 12.5)),
            value: k.enablesGyroAim,
            onChanged: (bool v) =>
                _updateControl(ctrl.copyWith(kind: k.copyWith(enablesGyroAim: v))),
          ),
        ],
      ),
    );
  }

  void _switchActionTriggerTab(
    HudControl ctrl,
    ActionButtonControl k,
    _ActionTriggerTab tab,
  ) {
    final ButtonBehavior baseSimple = (k.behavior is MacroChordBehavior ||
            k.behavior is MacroSequenceBehavior)
        ? const TapBehavior()
        : k.behavior;
    switch (tab) {
      case _ActionTriggerTab.keyboard:
        final nextTrigger =
            k.trigger is KeyButtonTrigger ? k.trigger : const KeyButtonTrigger(HidKey.space);
        _updateControl(
          ctrl.copyWith(kind: k.copyWith(trigger: nextTrigger, behavior: baseSimple)),
        );
      case _ActionTriggerTab.mouse:
        final nextTrigger = k.trigger is MouseButtonTrigger
            ? k.trigger
            : const MouseButtonTrigger(HudMouseButton.left);
        _updateControl(
          ctrl.copyWith(kind: k.copyWith(trigger: nextTrigger, behavior: baseSimple)),
        );
      case _ActionTriggerTab.gamepad:
        final nextTrigger = k.trigger is GamepadButtonTrigger
            ? k.trigger
            : const GamepadButtonTrigger(slotIndex: 0, buttonBit: GamepadButtonBits.a);
        _updateControl(
          ctrl.copyWith(kind: k.copyWith(trigger: nextTrigger, behavior: baseSimple)),
        );
      case _ActionTriggerTab.chord:
        final currentChord = k.behavior is MacroChordBehavior
            ? k.behavior
            : const MacroChordBehavior(keys: <int>[HidKey.leftShift, HidKey.e]);
        final fallbackKey =
            k.trigger is KeyButtonTrigger ? k.trigger : const KeyButtonTrigger(HidKey.e);
        _updateControl(
          ctrl.copyWith(kind: k.copyWith(trigger: fallbackKey, behavior: currentChord)),
        );
      case _ActionTriggerTab.macro:
        final currentMacro = k.behavior is MacroSequenceBehavior
            ? k.behavior
            : const MacroSequenceBehavior(
                steps: <MacroStep>[
                  MacroKeyDown(HidKey.num1),
                  MacroDelayMs(30),
                  MacroKeyUp(HidKey.num1),
                ],
              );
        _updateControl(ctrl.copyWith(kind: k.copyWith(behavior: currentMacro)));
    }
  }

  Widget _buildKeyboardTriggerPicker(HudControl ctrl, ActionButtonControl k) {
    final currentHid = k.trigger is KeyButtonTrigger
        ? (k.trigger as KeyButtonTrigger).hid
        : HidKey.space;
    return _buildKeyBindTile(
      label: '绑定键盘键位',
      valueText: HidKey.labelOf(currentHid),
      onTap: () async {
        final picked = await _showHidKeyPicker(currentCode: currentHid);
        if (picked != null && mounted) {
          _updateControl(ctrl.copyWith(kind: k.copyWith(trigger: KeyButtonTrigger(picked))));
        }
      },
    );
  }

  Widget _buildMouseTriggerPicker(HudControl ctrl, ActionButtonControl k) {
    final currentBtn = k.trigger is MouseButtonTrigger
        ? (k.trigger as MouseButtonTrigger).button
        : HudMouseButton.left;
    return Wrap(
      spacing: 6,
      runSpacing: 6,
      children: <int>[
        HudMouseButton.left,
        HudMouseButton.right,
        HudMouseButton.middle,
      ].map((int btn) {
        return ChoiceChip(
          label: Text(HudMouseButton.labelOf(btn), style: const TextStyle(fontSize: 12)),
          selected: currentBtn == btn,
          onSelected: (_) =>
              _updateControl(ctrl.copyWith(kind: k.copyWith(trigger: MouseButtonTrigger(btn)))),
        );
      }).toList(),
    );
  }

  Widget _buildGamepadTriggerPicker(HudControl ctrl, ActionButtonControl k) {
    final gp = k.trigger is GamepadButtonTrigger
        ? k.trigger as GamepadButtonTrigger
        : const GamepadButtonTrigger(slotIndex: 0, buttonBit: GamepadButtonBits.a);
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: <Widget>[
        _buildKeyBindTile(
          label: '手柄按键',
          valueText: GamepadButtonBits.labelOf(gp.buttonBit),
          onTap: () async {
            final picked = await _showGamepadButtonPicker(currentBit: gp.buttonBit);
            if (picked != null && mounted) {
              _updateControl(
                ctrl.copyWith(kind: k.copyWith(trigger: gp.copyWith(buttonBit: picked))),
              );
            }
          },
        ),
        const SizedBox(height: 8),
        _buildGamepadSlotRow(
          slotIndex: gp.slotIndex,
          onChanged: (int slot) => _updateControl(
            ctrl.copyWith(kind: k.copyWith(trigger: gp.copyWith(slotIndex: slot))),
          ),
        ),
      ],
    );
  }

  Widget _buildChordEditor(HudControl ctrl, ActionButtonControl k) {
    final chord = k.behavior as MacroChordBehavior;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: <Widget>[
        Text(
          '同时按下组合键 (${chord.keys.length}/${HudLimits.maxMacroChordKeys})',
          style: const TextStyle(fontSize: 12, color: Colors.white70),
        ),
        const SizedBox(height: 6),
        Wrap(
          spacing: 6,
          runSpacing: 6,
          children: <Widget>[
            ...List<Widget>.generate(chord.keys.length, (int i) {
              return InputChip(
                label: Text(
                  HidKey.labelOf(chord.keys[i]),
                  style: const TextStyle(fontSize: 12, fontWeight: FontWeight.w600),
                ),
                onDeleted: chord.keys.length > 1
                    ? () {
                        final nextKeys = List<int>.of(chord.keys)..removeAt(i);
                        _updateControl(
                          ctrl.copyWith(
                            kind: k.copyWith(behavior: MacroChordBehavior(keys: nextKeys)),
                          ),
                        );
                      }
                    : null,
              );
            }),
            if (chord.keys.length < HudLimits.maxMacroChordKeys)
              ActionChip(
                avatar: const Icon(Icons.add, size: 15),
                label: const Text('添加键', style: TextStyle(fontSize: 12)),
                onPressed: () async {
                  final picked = await _showHidKeyPicker(
                    currentCode: HidKey.leftCtrl,
                    title: '添加组合键成员',
                  );
                  if (picked != null && mounted) {
                    _updateControl(
                      ctrl.copyWith(
                        kind: k.copyWith(
                          behavior: MacroChordBehavior(keys: <int>[...chord.keys, picked]),
                        ),
                      ),
                    );
                  }
                },
              ),
          ],
        ),
      ],
    );
  }

  Widget _buildMacroSequenceEditor(HudControl ctrl, ActionButtonControl k) {
    final seq = k.behavior as MacroSequenceBehavior;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: <Widget>[
        Row(
          children: <Widget>[
            Expanded(
              child: Text(
                '宏步骤 (${seq.steps.length}/${HudLimits.maxMacroSequenceSteps} · ${seq.totalDelayMs}/${HudLimits.maxMacroTotalDelayMs}ms)',
                style: const TextStyle(fontSize: 11.5, color: Colors.white70),
              ),
            ),
            TextButton.icon(
              onPressed: seq.steps.length >= HudLimits.maxMacroSequenceSteps
                  ? null
                  : () async {
                      final added = await _showAddMacroStepDialog();
                      if (added == null || !mounted) return;
                      final nextSteps = List<MacroStep>.of(seq.steps);
                      if (added is MacroKeyDown && added.hid >= 0x10000) {
                        final realHid = added.hid & 0xFF;
                        if (nextSteps.length + 3 > HudLimits.maxMacroSequenceSteps) {
                          _showToast('步骤数超出上限 (${HudLimits.maxMacroSequenceSteps})');
                          return;
                        }
                        if (seq.totalDelayMs + 25 > HudLimits.maxMacroTotalDelayMs) {
                          _showToast('累计延时超出 5000 ms 上限');
                          return;
                        }
                        nextSteps.addAll(<MacroStep>[
                          MacroKeyDown(realHid),
                          const MacroDelayMs(25),
                          MacroKeyUp(realHid),
                        ]);
                      } else {
                        if (added is MacroDelayMs &&
                            seq.totalDelayMs + added.ms > HudLimits.maxMacroTotalDelayMs) {
                          _showToast('累计延时超出 5000 ms 上限');
                          return;
                        }
                        nextSteps.add(added);
                      }
                      _updateControl(
                        ctrl.copyWith(
                          kind: k.copyWith(behavior: MacroSequenceBehavior(steps: nextSteps)),
                        ),
                      );
                    },
              icon: const Icon(Icons.add, size: 15),
              label: const Text('添加步骤', style: TextStyle(fontSize: 12)),
            ),
          ],
        ),
        const SizedBox(height: 4),
        ...List<Widget>.generate(seq.steps.length, (int i) {
          final step = seq.steps[i];
          return Container(
            margin: const EdgeInsets.only(bottom: 4),
            padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 4),
            decoration: BoxDecoration(
              color: const Color(0x14FFFFFF),
              borderRadius: BorderRadius.circular(6),
            ),
            child: Row(
              children: <Widget>[
                Text(
                  '${i + 1}. ${step.describe()}',
                  style: const TextStyle(fontSize: 12),
                ),
                const Spacer(),
                if (seq.steps.length > 1)
                  InkWell(
                    onTap: () {
                      final nextSteps = List<MacroStep>.of(seq.steps)..removeAt(i);
                      _updateControl(
                        ctrl.copyWith(
                          kind: k.copyWith(behavior: MacroSequenceBehavior(steps: nextSteps)),
                        ),
                      );
                    },
                    child: const Icon(Icons.close, size: 15, color: Colors.white54),
                  ),
              ],
            ),
          );
        }),
      ],
    );
  }

  Widget _buildVirtualStickInspector(HudControl ctrl, VirtualStickControl k) {
    final isWasd = k.outputMode is Wasd8WayStickMode;
    return _buildSectionCard(
      title: '摇杆映射配置',
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: <Widget>[
          SegmentedButton<bool>(
            showSelectedIcon: false,
            style: const ButtonStyle(visualDensity: VisualDensity.compact),
            segments: const <ButtonSegment<bool>>[
              ButtonSegment<bool>(
                value: true,
                label: Text('键盘 8 向', style: TextStyle(fontSize: 12)),
              ),
              ButtonSegment<bool>(
                value: false,
                label: Text('模拟手柄摇杆', style: TextStyle(fontSize: 12)),
              ),
            ],
            selected: <bool>{isWasd},
            onSelectionChanged: (Set<bool> s) {
              final nextWasd = s.first;
              if (nextWasd == isWasd) return;
              final nextMode = nextWasd
                  ? const Wasd8WayStickMode(
                      upHid: HidKey.w,
                      downHid: HidKey.s,
                      leftHid: HidKey.a,
                      rightHid: HidKey.d,
                      sprintOuterThreshold: 0.92,
                      sprintHid: HidKey.leftShift,
                    )
                  : const AnalogGamepadStickMode(slotIndex: 0, isRightStick: false);
              _updateControl(ctrl.copyWith(kind: k.copyWith(outputMode: nextMode)));
            },
          ),
          const SizedBox(height: 10),
          if (k.outputMode case Wasd8WayStickMode wasd) ...<Widget>[
            Row(
              children: <Widget>[
                Expanded(
                  child: _buildKeyBindTile(
                    label: '上',
                    valueText: HidKey.labelOf(wasd.upHid),
                    onTap: () async {
                      final code = await _showHidKeyPicker(
                        currentCode: wasd.upHid,
                        title: '选择摇杆「上」方向键',
                      );
                      if (code != null && mounted) {
                        _updateControl(
                          ctrl.copyWith(kind: k.copyWith(outputMode: wasd.copyWith(upHid: code))),
                        );
                      }
                    },
                  ),
                ),
                const SizedBox(width: 6),
                Expanded(
                  child: _buildKeyBindTile(
                    label: '下',
                    valueText: HidKey.labelOf(wasd.downHid),
                    onTap: () async {
                      final code = await _showHidKeyPicker(
                        currentCode: wasd.downHid,
                        title: '选择摇杆「下」方向键',
                      );
                      if (code != null && mounted) {
                        _updateControl(
                          ctrl.copyWith(
                            kind: k.copyWith(outputMode: wasd.copyWith(downHid: code)),
                          ),
                        );
                      }
                    },
                  ),
                ),
              ],
            ),
            const SizedBox(height: 6),
            Row(
              children: <Widget>[
                Expanded(
                  child: _buildKeyBindTile(
                    label: '左',
                    valueText: HidKey.labelOf(wasd.leftHid),
                    onTap: () async {
                      final code = await _showHidKeyPicker(
                        currentCode: wasd.leftHid,
                        title: '选择摇杆「左」方向键',
                      );
                      if (code != null && mounted) {
                        _updateControl(
                          ctrl.copyWith(
                            kind: k.copyWith(outputMode: wasd.copyWith(leftHid: code)),
                          ),
                        );
                      }
                    },
                  ),
                ),
                const SizedBox(width: 6),
                Expanded(
                  child: _buildKeyBindTile(
                    label: '右',
                    valueText: HidKey.labelOf(wasd.rightHid),
                    onTap: () async {
                      final code = await _showHidKeyPicker(
                        currentCode: wasd.rightHid,
                        title: '选择摇杆「右」方向键',
                      );
                      if (code != null && mounted) {
                        _updateControl(
                          ctrl.copyWith(
                            kind: k.copyWith(outputMode: wasd.copyWith(rightHid: code)),
                          ),
                        );
                      }
                    },
                  ),
                ),
              ],
            ),
            const SizedBox(height: 6),
            Wrap(
              spacing: 6,
              children: <Widget>[
                ActionChip(
                  label: const Text('快速设 WASD', style: TextStyle(fontSize: 11)),
                  onPressed: () => _updateControl(
                    ctrl.copyWith(
                      kind: k.copyWith(
                        outputMode: wasd.copyWith(
                          upHid: HidKey.w,
                          downHid: HidKey.s,
                          leftHid: HidKey.a,
                          rightHid: HidKey.d,
                        ),
                      ),
                    ),
                  ),
                ),
                ActionChip(
                  label: const Text('快速设方向键', style: TextStyle(fontSize: 11)),
                  onPressed: () => _updateControl(
                    ctrl.copyWith(
                      kind: k.copyWith(
                        outputMode: wasd.copyWith(
                          upHid: HidKey.arrowUp,
                          downHid: HidKey.arrowDown,
                          leftHid: HidKey.arrowLeft,
                          rightHid: HidKey.arrowRight,
                        ),
                      ),
                    ),
                  ),
                ),
              ],
            ),
            const SizedBox(height: 4),
            SwitchListTile(
              contentPadding: EdgeInsets.zero,
              dense: true,
              title: const Text('推至外圈自动冲刺', style: TextStyle(fontSize: 12.5)),
              value: wasd.sprintHid != null,
              onChanged: (bool enable) {
                final nextWasd = enable
                    ? wasd.copyWith(
                        sprintHid: HidKey.leftShift,
                        sprintOuterThreshold: wasd.sprintOuterThreshold ?? 0.90,
                      )
                    : wasd.copyWith(clearSprint: true);
                _updateControl(ctrl.copyWith(kind: k.copyWith(outputMode: nextWasd)));
              },
            ),
            if (wasd.sprintHid != null) ...<Widget>[
              _buildKeyBindTile(
                label: '外圈冲刺键',
                valueText: HidKey.labelOf(wasd.sprintHid!),
                onTap: () async {
                  final code = await _showHidKeyPicker(
                    currentCode: wasd.sprintHid!,
                    title: '选择外圈冲刺按键',
                  );
                  if (code != null && mounted) {
                    _updateControl(
                      ctrl.copyWith(kind: k.copyWith(outputMode: wasd.copyWith(sprintHid: code))),
                    );
                  }
                },
              ),
              _buildSliderRow(
                label: '冲刺触发外圈阈值',
                valueText: '${((wasd.sprintOuterThreshold ?? 0.90) * 100).round()}%',
                value: (wasd.sprintOuterThreshold ?? 0.90).clamp(0.50, 1.0),
                min: 0.50,
                max: 1.0,
                onChanged: (double v) => _updateControl(
                  ctrl.copyWith(
                    kind: k.copyWith(outputMode: wasd.copyWith(sprintOuterThreshold: v)),
                  ),
                ),
              ),
            ],
          ] else if (k.outputMode case AnalogGamepadStickMode gpStick) ...<Widget>[
            Row(
              children: <Widget>[
                ChoiceChip(
                  label: const Text('左摇杆 (LS)', style: TextStyle(fontSize: 12)),
                  selected: !gpStick.isRightStick,
                  onSelected: (_) => _updateControl(
                    ctrl.copyWith(
                      kind: k.copyWith(outputMode: gpStick.copyWith(isRightStick: false)),
                    ),
                  ),
                ),
                const SizedBox(width: 8),
                ChoiceChip(
                  label: const Text('右摇杆 (RS)', style: TextStyle(fontSize: 12)),
                  selected: gpStick.isRightStick,
                  onSelected: (_) => _updateControl(
                    ctrl.copyWith(
                      kind: k.copyWith(outputMode: gpStick.copyWith(isRightStick: true)),
                    ),
                  ),
                ),
              ],
            ),
            const SizedBox(height: 8),
            _buildGamepadSlotRow(
              slotIndex: gpStick.slotIndex,
              onChanged: (int slot) => _updateControl(
                ctrl.copyWith(
                  kind: k.copyWith(outputMode: gpStick.copyWith(slotIndex: slot)),
                ),
              ),
            ),
          ],
          const Divider(height: 18, color: Color(0x22FFFFFF)),
          _buildSliderRow(
            label: '死区 (Deadzone)',
            valueText: '${(k.deadzone * 100).round()}%',
            value: k.deadzone.clamp(0.0, 0.80),
            min: 0.0,
            max: 0.80,
            onChanged: (double v) => _updateControl(ctrl.copyWith(kind: k.copyWith(deadzone: v))),
          ),
          SwitchListTile(
            contentPadding: EdgeInsets.zero,
            dense: true,
            title: const Text('动态落点中心', style: TextStyle(fontSize: 12.5)),
            value: k.dynamicCenter,
            onChanged: (bool v) =>
                _updateControl(ctrl.copyWith(kind: k.copyWith(dynamicCenter: v))),
          ),
        ],
      ),
    );
  }

  Widget _buildSkillWheelInspector(HudControl ctrl, SkillWheelControl k) {
    final minCancel = k.radiusNorm.clamp(0.01, 0.50);
    return _buildSectionCard(
      title: '技能轮盘配置',
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: <Widget>[
          TextField(
            controller: _labelCtrl,
            maxLength: 12,
            style: const TextStyle(fontSize: 13),
            decoration: const InputDecoration(
              labelText: '轮盘名称',
              isDense: true,
              counterText: '',
              border: OutlineInputBorder(),
            ),
            onChanged: (String text) => _updateControl(ctrl.copyWith(kind: k.copyWith(label: text))),
          ),
          const SizedBox(height: 10),
          _buildKeyBindTile(
            label: '技能触发键',
            valueText: HidKey.labelOf(k.skillHid),
            onTap: () async {
              final picked = await _showHidKeyPicker(
                currentCode: k.skillHid,
                title: '选择技能触发键',
              );
              if (picked != null && mounted) {
                _updateControl(ctrl.copyWith(kind: k.copyWith(skillHid: picked)));
              }
            },
          ),
          const SizedBox(height: 8),
          _buildOptionalMouseDropdown(
            label: '确认施法键',
            value: k.confirmMouseButton,
            onChanged: (int? v) => _updateControl(
              ctrl.copyWith(
                kind: v == null
                    ? k.copyWith(clearConfirmMouseButton: true)
                    : k.copyWith(confirmMouseButton: v),
              ),
            ),
          ),
          const SizedBox(height: 6),
          _buildOptionalMouseDropdown(
            label: '取消施法键',
            value: k.cancelMouseButton,
            onChanged: (int? v) => _updateControl(
              ctrl.copyWith(
                kind: v == null
                    ? k.copyWith(clearCancelMouseButton: true)
                    : k.copyWith(cancelMouseButton: v),
              ),
            ),
          ),
          const SizedBox(height: 6),
          _buildSliderRow(
            label: '取消施法半径',
            valueText: '${(k.cancelRadiusNorm * 100).toStringAsFixed(1)}%',
            value: k.cancelRadiusNorm.clamp(minCancel, 0.75),
            min: minCancel,
            max: 0.75,
            onChanged: (double v) =>
                _updateControl(ctrl.copyWith(kind: k.copyWith(cancelRadiusNorm: v))),
          ),
          _buildSliderRow(
            label: '指向瞄准范围',
            valueText: '${(k.aimRangeNorm * 100).toStringAsFixed(1)}%',
            value: k.aimRangeNorm.clamp(0.05, 0.50),
            min: 0.05,
            max: 0.50,
            onChanged: (double v) =>
                _updateControl(ctrl.copyWith(kind: k.copyWith(aimRangeNorm: v))),
          ),
        ],
      ),
    );
  }

  Widget _buildLookPadInspector(HudControl ctrl, LookPadControl k) {
    final isFps = k.outputMode is FpsRelativeMouseLookMode;
    return _buildSectionCard(
      title: '视角滑区配置',
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: <Widget>[
          SegmentedButton<bool>(
            showSelectedIcon: false,
            style: const ButtonStyle(visualDensity: VisualDensity.compact),
            segments: const <ButtonSegment<bool>>[
              ButtonSegment<bool>(
                value: true,
                label: Text('FPS 相对鼠标', style: TextStyle(fontSize: 12)),
              ),
              ButtonSegment<bool>(
                value: false,
                label: Text('手柄右摇杆', style: TextStyle(fontSize: 12)),
              ),
            ],
            selected: <bool>{isFps},
            onSelectionChanged: (Set<bool> s) {
              final nextFps = s.first;
              if (nextFps == isFps) return;
              final nextMode = nextFps
                  ? const FpsRelativeMouseLookMode()
                  : const GamepadRightStickLookMode(slotIndex: 0, maxDeltaNorm: 0.15);
              _updateControl(ctrl.copyWith(kind: k.copyWith(outputMode: nextMode)));
            },
          ),
          const SizedBox(height: 8),
          if (k.outputMode case GamepadRightStickLookMode gpLook) ...<Widget>[
            _buildGamepadSlotRow(
              slotIndex: gpLook.slotIndex,
              onChanged: (int slot) => _updateControl(
                ctrl.copyWith(kind: k.copyWith(outputMode: gpLook.copyWith(slotIndex: slot))),
              ),
            ),
            _buildSliderRow(
              label: '满偏滑距',
              valueText: '${(gpLook.maxDeltaNorm * 100).round()}%',
              value: gpLook.maxDeltaNorm.clamp(0.02, 0.50),
              min: 0.02,
              max: 0.50,
              onChanged: (double v) => _updateControl(
                ctrl.copyWith(kind: k.copyWith(outputMode: gpLook.copyWith(maxDeltaNorm: v))),
              ),
            ),
          ],
          _buildSliderRow(
            label: '水平灵敏度 X',
            valueText: k.sensitivityX.toStringAsFixed(2),
            value: k.sensitivityX.clamp(0.05, 10.0),
            min: 0.05,
            max: 10.0,
            onChanged: (double v) =>
                _updateControl(ctrl.copyWith(kind: k.copyWith(sensitivityX: v))),
          ),
          _buildSliderRow(
            label: '垂直灵敏度 Y',
            valueText: k.sensitivityY.toStringAsFixed(2),
            value: k.sensitivityY.clamp(0.05, 10.0),
            min: 0.05,
            max: 10.0,
            onChanged: (double v) =>
                _updateControl(ctrl.copyWith(kind: k.copyWith(sensitivityY: v))),
          ),
          SwitchListTile(
            contentPadding: EdgeInsets.zero,
            dense: true,
            title: const Text('反转 Y 轴视角', style: TextStyle(fontSize: 12.5)),
            value: k.invertY,
            onChanged: (bool v) => _updateControl(ctrl.copyWith(kind: k.copyWith(invertY: v))),
          ),
        ],
      ),
    );
  }

  // --- Multi-Profile Management Tab ---

  Widget _buildProfilesManagerTab() {
    return ListView(
      padding: const EdgeInsets.fromLTRB(12, 10, 12, 20),
      children: <Widget>[
        _buildSectionCard(
          title: '快捷方案操作',
          child: Wrap(
            spacing: 6,
            runSpacing: 6,
            children: <Widget>[
              FilledButton.tonalIcon(
                style: FilledButton.styleFrom(visualDensity: VisualDensity.compact),
                onPressed: () => unawaited(_createNewProfileDialog()),
                icon: const Icon(Icons.note_add_outlined, size: 15),
                label: const Text('新建空白', style: TextStyle(fontSize: 12)),
              ),
              FilledButton.tonalIcon(
                style: FilledButton.styleFrom(visualDensity: VisualDensity.compact),
                onPressed: () => unawaited(_openTemplatePickerDialog()),
                icon: const Icon(Icons.dashboard_customize_outlined, size: 15),
                label: const Text('模板新建', style: TextStyle(fontSize: 12)),
              ),
              FilledButton.tonalIcon(
                style: FilledButton.styleFrom(visualDensity: VisualDensity.compact),
                onPressed: () => unawaited(_saveAsNewProfileDialog()),
                icon: const Icon(Icons.save_as_outlined, size: 15),
                label: const Text('另存为', style: TextStyle(fontSize: 12)),
              ),
              OutlinedButton.icon(
                style: OutlinedButton.styleFrom(visualDensity: VisualDensity.compact),
                onPressed: () => unawaited(_openJsonModal()),
                icon: const Icon(Icons.code, size: 15),
                label: const Text('JSON', style: TextStyle(fontSize: 12)),
              ),
              OutlinedButton.icon(
                style: OutlinedButton.styleFrom(visualDensity: VisualDensity.compact),
                onPressed: () => unawaited(_resetBuiltInPresetsDialog()),
                icon: const Icon(Icons.restore, size: 15),
                label: const Text('重置默认', style: TextStyle(fontSize: 12)),
              ),
            ],
          ),
        ),
        const SizedBox(height: 10),
        Text(
          '已保存方案 (${_profiles.length}/${HudProfileStore.maxSavedProfiles})',
          style: const TextStyle(fontSize: 12, color: Colors.white70, fontWeight: FontWeight.w600),
        ),
        const SizedBox(height: 6),
        ..._profiles.map((HudLayoutProfile prof) {
          final isActive = prof.profileId == _draft.profileId;
          final effective = isActive ? _draft : prof;
          return Container(
            margin: const EdgeInsets.only(bottom: 8),
            decoration: BoxDecoration(
              color: isActive ? const Color(0x2A2577FF) : const Color(0x14FFFFFF),
              borderRadius: BorderRadius.circular(10),
              border: Border.all(
                color: isActive ? const Color(0xFF3B82F6) : const Color(0x22FFFFFF),
              ),
            ),
            child: InkWell(
              borderRadius: BorderRadius.circular(10),
              onTap: () => unawaited(_switchToProfile(prof.profileId)),
              child: Padding(
                padding: const EdgeInsets.fromLTRB(10, 8, 6, 8),
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: <Widget>[
                    Row(
                      children: <Widget>[
                        Expanded(
                          child: Text(
                            effective.name,
                            overflow: TextOverflow.ellipsis,
                            style: const TextStyle(
                              fontSize: 13,
                              fontWeight: FontWeight.w700,
                              color: Colors.white,
                            ),
                          ),
                        ),
                        if (prof.isBuiltIn)
                          _buildMiniTag('内置', const Color(0xFF64748B)),
                        if (isActive) ...<Widget>[
                          const SizedBox(width: 4),
                          _buildMiniTag(
                            _hasUnsavedChanges ? '编辑中*' : '当前',
                            const Color(0xFF2577FF),
                          ),
                        ],
                      ],
                    ),
                    const SizedBox(height: 4),
                    Row(
                      children: <Widget>[
                        Text(
                          '${effective.controls.length} 控件 · 透明 ${(effective.globalOpacity * 100).round()}%',
                          style: const TextStyle(fontSize: 11, color: Colors.white60),
                        ),
                        const Spacer(),
                        IconButton(
                          tooltip: '重命名',
                          visualDensity: VisualDensity.compact,
                          padding: EdgeInsets.zero,
                          constraints: const BoxConstraints(minWidth: 30, minHeight: 28),
                          onPressed: () => unawaited(_renameProfileDialog(effective)),
                          icon: const Icon(Icons.edit_outlined, size: 16, color: Colors.white70),
                        ),
                        IconButton(
                          tooltip: '复制方案',
                          visualDensity: VisualDensity.compact,
                          padding: EdgeInsets.zero,
                          constraints: const BoxConstraints(minWidth: 30, minHeight: 28),
                          onPressed: () => _duplicateProfile(effective),
                          icon: const Icon(Icons.copy_outlined, size: 16, color: Colors.white70),
                        ),
                        IconButton(
                          tooltip: _profiles.length <= 1 ? '至少保留 1 套方案' : '删除方案',
                          visualDensity: VisualDensity.compact,
                          padding: EdgeInsets.zero,
                          constraints: const BoxConstraints(minWidth: 30, minHeight: 28),
                          onPressed: _profiles.length <= 1
                              ? null
                              : () => unawaited(_deleteProfileDialog(effective)),
                          icon: Icon(
                            Icons.delete_outline,
                            size: 16,
                            color: _profiles.length <= 1 ? Colors.white24 : Colors.redAccent,
                          ),
                        ),
                      ],
                    ),
                  ],
                ),
              ),
            ),
          );
        }),
      ],
    );
  }

  // --- Shared UI Primitives ---

  Widget _buildSectionCard({
    required String title,
    required Widget child,
  }) {
    return Container(
      padding: const EdgeInsets.all(10),
      decoration: BoxDecoration(
        color: const Color(0x14FFFFFF),
        borderRadius: BorderRadius.circular(10),
        border: Border.all(color: const Color(0x1EFFFFFF)),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: <Widget>[
          Text(
            title,
            style: const TextStyle(
              fontSize: 12,
              fontWeight: FontWeight.w700,
              color: Color(0xFF93C5FD),
            ),
          ),
          const SizedBox(height: 8),
          child,
        ],
      ),
    );
  }

  Widget _buildSliderRow({
    required String label,
    required String valueText,
    required double value,
    required double min,
    required double max,
    int? divisions,
    required void Function(double) onChanged,
  }) {
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: <Widget>[
        Row(
          children: <Widget>[
            Expanded(
              child: Text(
                label,
                style: const TextStyle(fontSize: 12, color: Color(0xFFE2E8F0)),
              ),
            ),
            Text(
              valueText,
              style: const TextStyle(
                fontSize: 11.5,
                color: Color(0xFF93C5FD),
                fontWeight: FontWeight.w600,
              ),
            ),
          ],
        ),
        SliderTheme(
          data: SliderTheme.of(context).copyWith(
            trackHeight: 3,
            thumbShape: const RoundSliderThumbShape(enabledThumbRadius: 7),
            overlayShape: const RoundSliderOverlayShape(overlayRadius: 14),
          ),
          child: Slider(
            value: value.clamp(min, max),
            min: min,
            max: max,
            divisions: divisions,
            onChanged: onChanged,
          ),
        ),
      ],
    );
  }

  Widget _buildKeyBindTile({
    required String label,
    required String valueText,
    required Future<void> Function() onTap,
  }) {
    return InkWell(
      borderRadius: BorderRadius.circular(8),
      onTap: () => unawaited(onTap()),
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 8),
        decoration: BoxDecoration(
          color: const Color(0x1EFFFFFF),
          borderRadius: BorderRadius.circular(8),
          border: Border.all(color: const Color(0x33FFFFFF)),
        ),
        child: Row(
          children: <Widget>[
            Expanded(
              child: Text(
                label,
                style: const TextStyle(fontSize: 12, color: Colors.white70),
              ),
            ),
            Container(
              padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 3),
              decoration: BoxDecoration(
                color: const Color(0x402577FF),
                borderRadius: BorderRadius.circular(6),
              ),
              child: Text(
                valueText,
                style: const TextStyle(
                  fontSize: 12,
                  fontWeight: FontWeight.w700,
                  color: Colors.white,
                ),
              ),
            ),
          ],
        ),
      ),
    );
  }

  Widget _buildGamepadSlotRow({
    required int slotIndex,
    required void Function(int) onChanged,
  }) {
    return Row(
      children: <Widget>[
        const Text('手柄槽位', style: TextStyle(fontSize: 12, color: Colors.white70)),
        const Spacer(),
        ...List<Widget>.generate(HudLimits.maxGamepadSlots, (int i) {
          return Padding(
            padding: const EdgeInsets.only(left: 4),
            child: ChoiceChip(
              label: Text('P${i + 1}', style: const TextStyle(fontSize: 11)),
              selected: slotIndex == i,
              onSelected: (_) => onChanged(i),
            ),
          );
        }),
      ],
    );
  }

  Widget _buildOptionalMouseDropdown({
    required String label,
    required int? value,
    required void Function(int?) onChanged,
  }) {
    return Row(
      children: <Widget>[
        Expanded(child: Text(label, style: const TextStyle(fontSize: 12, color: Colors.white70))),
        DropdownButton<int?>(
          value: value,
          isDense: true,
          items: const <DropdownMenuItem<int?>>[
            DropdownMenuItem<int?>(value: null, child: Text('无', style: TextStyle(fontSize: 12))),
            DropdownMenuItem<int?>(
              value: HudMouseButton.left,
              child: Text('鼠标左键 (LMB)', style: TextStyle(fontSize: 12)),
            ),
            DropdownMenuItem<int?>(
              value: HudMouseButton.right,
              child: Text('鼠标右键 (RMB)', style: TextStyle(fontSize: 12)),
            ),
            DropdownMenuItem<int?>(
              value: HudMouseButton.middle,
              child: Text('鼠标中键 (MMB)', style: TextStyle(fontSize: 12)),
            ),
          ],
          onChanged: onChanged,
        ),
      ],
    );
  }

  Widget _buildMiniTag(String text, Color bg) {
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 6, vertical: 2),
      decoration: BoxDecoration(
        color: bg.withAlpha(180),
        borderRadius: BorderRadius.circular(5),
      ),
      child: Text(
        text,
        style: const TextStyle(fontSize: 10, color: Colors.white, fontWeight: FontWeight.w600),
      ),
    );
  }
}

class _NudgeButton extends StatelessWidget {
  const _NudgeButton({
    required this.icon,
    required this.onTap,
  });

  final IconData icon;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    return Material(
      color: const Color(0x22FFFFFF),
      borderRadius: BorderRadius.circular(6),
      child: InkWell(
        borderRadius: BorderRadius.circular(6),
        onTap: onTap,
        child: Padding(
          padding: const EdgeInsets.all(4),
          child: Icon(icon, size: 16, color: Colors.white),
        ),
      ),
    );
  }
}

class _HudGridPainter extends CustomPainter {
  const _HudGridPainter();

  @override
  void paint(Canvas canvas, Size size) {
    final minorPaint = Paint()
      ..color = const Color(0x16FFFFFF)
      ..strokeWidth = 0.8;
    final centerPaint = Paint()
      ..color = const Color(0x3360A5FA)
      ..strokeWidth = 1.0;
    final safeZonePaint = Paint()
      ..color = const Color(0x2634D399)
      ..style = PaintingStyle.stroke
      ..strokeWidth = 1.0;

    for (var i = 1; i < 10; i++) {
      final frac = i / 10.0;
      final paint = i == 5 ? centerPaint : minorPaint;
      final x = size.width * frac;
      final y = size.height * frac;
      canvas.drawLine(Offset(x, 0), Offset(x, size.height), paint);
      canvas.drawLine(Offset(0, y), Offset(size.width, y), paint);
    }

    // 4% normalized safe-area boundary guide.
    final safeRect = Rect.fromLTRB(
      size.width * 0.04,
      size.height * 0.04,
      size.width * 0.96,
      size.height * 0.96,
    );
    canvas.drawRect(safeRect, safeZonePaint);
  }

  @override
  bool shouldRepaint(covariant CustomPainter oldDelegate) => false;
}
