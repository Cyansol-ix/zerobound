import 'dart:convert';

/// Schema limits strictly aligned with `crates/zb-input/src/imp/touch_hud.rs`.
abstract final class HudLimits {
  static const int maxHudTouches = 10;
  static const int maxHudControls = 64;
  static const int maxHudJsonBytes = 64 * 1024; // 64 KiB
  static const int maxMacroSequenceSteps = 32;
  static const int maxMacroTotalDelayMs = 5000;
  static const int maxMacroChordKeys = 8;
  static const int maxTurboHz = 30;
  static const int maxGamepadSlots = 4;
}

/// USB HID Usage Page 0x07 scancodes used by built-in presets and HUD editor.
abstract final class HidKey {
  static const int a = 0x04;
  static const int b = 0x05;
  static const int c = 0x06;
  static const int d = 0x07;
  static const int e = 0x08;
  static const int f = 0x09;
  static const int g = 0x0A;
  static const int q = 0x14;
  static const int r = 0x15;
  static const int s = 0x16;
  static const int w = 0x1A;
  static const int num1 = 0x1E;
  static const int num2 = 0x1F;
  static const int num3 = 0x20;
  static const int enter = 0x28;
  static const int escape = 0x29;
  static const int tab = 0x2B;
  static const int space = 0x2C;
  static const int leftCtrl = 0xE0;
  static const int leftShift = 0xE1;
  static const int leftAlt = 0xE2;

  static const Map<int, String> labels = <int, String>{
    a: 'A',
    b: 'B',
    c: 'C',
    d: 'D',
    e: 'E',
    f: 'F',
    g: 'G',
    q: 'Q',
    r: 'R',
    s: 'S',
    w: 'W',
    num1: '1',
    num2: '2',
    num3: '3',
    enter: 'Enter',
    escape: 'Esc',
    tab: 'Tab',
    space: 'Space',
    leftCtrl: 'LCtrl',
    leftShift: 'LShift',
    leftAlt: 'LAlt',
  };

  static String labelOf(int code) => labels[code] ?? 'HID 0x${code.toRadixString(16).toUpperCase()}';
}

/// Standardized gamepad button bits matching `docs/technical/03` §3.1.
abstract final class GamepadButtonBits {
  static const int dpadUp = 1 << 0;
  static const int dpadDown = 1 << 1;
  static const int dpadLeft = 1 << 2;
  static const int dpadRight = 1 << 3;
  static const int start = 1 << 4;
  static const int back = 1 << 5;
  static const int leftThumb = 1 << 6;
  static const int rightThumb = 1 << 7;
  static const int leftShoulder = 1 << 8;
  static const int rightShoulder = 1 << 9;
  static const int guide = 1 << 10;
  static const int a = 1 << 12;
  static const int b = 1 << 13;
  static const int x = 1 << 14;
  static const int y = 1 << 15;
}

abstract final class HudMouseButton {
  static const int left = 0;
  static const int right = 1;
  static const int middle = 2;
}

/// Exception thrown on HUD validation or JSON schema violation.
class HudValidationException implements Exception {
  const HudValidationException(this.message);
  final String message;

  @override
  String toString() => 'HudValidationException: $message';
}

/// Gyroscope aim assist preferences stored alongside HUD profiles.
class GyroAimSettings {
  const GyroAimSettings({
    this.enabled = true,
    this.sensitivityYaw = 18.0,
    this.sensitivityPitch = 14.0,
    this.deadzoneRadS = 0.015,
    this.smoothingAlpha = 0.35,
  });

  final bool enabled;
  final double sensitivityYaw;
  final double sensitivityPitch;
  final double deadzoneRadS;
  final double smoothingAlpha;

  GyroAimSettings copyWith({
    bool? enabled,
    double? sensitivityYaw,
    double? sensitivityPitch,
    double? deadzoneRadS,
    double? smoothingAlpha,
  }) {
    return GyroAimSettings(
      enabled: enabled ?? this.enabled,
      sensitivityYaw: sensitivityYaw ?? this.sensitivityYaw,
      sensitivityPitch: sensitivityPitch ?? this.sensitivityPitch,
      deadzoneRadS: deadzoneRadS ?? this.deadzoneRadS,
      smoothingAlpha: smoothingAlpha ?? this.smoothingAlpha,
    );
  }
}

sealed class VirtualStickMode {
  const VirtualStickMode();

  Map<String, Object?> toJson();

  static VirtualStickMode fromJson(Object? raw) {
    if (raw is! Map<String, Object?>) {
      throw const HudValidationException('VirtualStickMode must be a JSON object');
    }
    if (raw.containsKey('Wasd8Way')) {
      final m = _expectMap(raw['Wasd8Way'], 'Wasd8Way');
      return Wasd8WayStickMode(
        upHid: _expectInt(m['up_hid'], 'up_hid'),
        downHid: _expectInt(m['down_hid'], 'down_hid'),
        leftHid: _expectInt(m['left_hid'], 'left_hid'),
        rightHid: _expectInt(m['right_hid'], 'right_hid'),
        sprintOuterThreshold: _optionalDouble(m['sprint_outer_threshold']),
        sprintHid: _optionalInt(m['sprint_hid']),
      );
    }
    if (raw.containsKey('AnalogGamepad')) {
      final m = _expectMap(raw['AnalogGamepad'], 'AnalogGamepad');
      return AnalogGamepadStickMode(
        slotIndex: _expectInt(m['slot_index'], 'slot_index'),
        isRightStick: _expectBool(m['is_right_stick'], 'is_right_stick'),
      );
    }
    throw const HudValidationException('Unknown VirtualStickMode variant');
  }
}

class Wasd8WayStickMode extends VirtualStickMode {
  const Wasd8WayStickMode({
    required this.upHid,
    required this.downHid,
    required this.leftHid,
    required this.rightHid,
    this.sprintOuterThreshold,
    this.sprintHid,
  });

  final int upHid;
  final int downHid;
  final int leftHid;
  final int rightHid;
  final double? sprintOuterThreshold;
  final int? sprintHid;

  @override
  Map<String, Object?> toJson() => <String, Object?>{
        'Wasd8Way': <String, Object?>{
          'up_hid': upHid,
          'down_hid': downHid,
          'left_hid': leftHid,
          'right_hid': rightHid,
          'sprint_outer_threshold': sprintOuterThreshold,
          'sprint_hid': sprintHid,
        },
      };
}

class AnalogGamepadStickMode extends VirtualStickMode {
  const AnalogGamepadStickMode({
    required this.slotIndex,
    required this.isRightStick,
  });

  final int slotIndex;
  final bool isRightStick;

  @override
  Map<String, Object?> toJson() => <String, Object?>{
        'AnalogGamepad': <String, Object?>{
          'slot_index': slotIndex,
          'is_right_stick': isRightStick,
        },
      };
}

sealed class LookPadMode {
  const LookPadMode();

  Object toJson();

  static LookPadMode fromJson(Object? raw) {
    if (raw == 'FpsRelativeMouse') {
      return const FpsRelativeMouseLookMode();
    }
    if (raw is Map<String, Object?> && raw.containsKey('GamepadRightStick')) {
      final m = _expectMap(raw['GamepadRightStick'], 'GamepadRightStick');
      return GamepadRightStickLookMode(
        slotIndex: _expectInt(m['slot_index'], 'slot_index'),
        maxDeltaNorm: _expectDouble(m['max_delta_norm'], 'max_delta_norm'),
      );
    }
    throw const HudValidationException('Unknown LookPadMode variant');
  }
}

class FpsRelativeMouseLookMode extends LookPadMode {
  const FpsRelativeMouseLookMode();

  @override
  Object toJson() => 'FpsRelativeMouse';
}

class GamepadRightStickLookMode extends LookPadMode {
  const GamepadRightStickLookMode({
    required this.slotIndex,
    required this.maxDeltaNorm,
  });

  final int slotIndex;
  final double maxDeltaNorm;

  @override
  Object toJson() => <String, Object?>{
        'GamepadRightStick': <String, Object?>{
          'slot_index': slotIndex,
          'max_delta_norm': maxDeltaNorm,
        },
      };
}

sealed class ButtonTrigger {
  const ButtonTrigger();

  Map<String, Object?> toJson();

  static ButtonTrigger fromJson(Object? raw) {
    final m = _expectMap(raw, 'ButtonTrigger');
    if (m.containsKey('Key')) {
      return KeyButtonTrigger(_expectInt(m['Key'], 'Key'));
    }
    if (m.containsKey('MouseButton')) {
      return MouseButtonTrigger(_expectInt(m['MouseButton'], 'MouseButton'));
    }
    if (m.containsKey('GamepadButton')) {
      final inner = _expectMap(m['GamepadButton'], 'GamepadButton');
      return GamepadButtonTrigger(
        slotIndex: _expectInt(inner['slot_index'], 'slot_index'),
        buttonBit: _expectInt(inner['button_bit'], 'button_bit'),
      );
    }
    throw const HudValidationException('Unknown ButtonTrigger variant');
  }
}

class KeyButtonTrigger extends ButtonTrigger {
  const KeyButtonTrigger(this.hid);
  final int hid;

  @override
  Map<String, Object?> toJson() => <String, Object?>{'Key': hid};
}

class MouseButtonTrigger extends ButtonTrigger {
  const MouseButtonTrigger(this.button);
  final int button;

  @override
  Map<String, Object?> toJson() => <String, Object?>{'MouseButton': button};
}

class GamepadButtonTrigger extends ButtonTrigger {
  const GamepadButtonTrigger({
    required this.slotIndex,
    required this.buttonBit,
  });

  final int slotIndex;
  final int buttonBit;

  @override
  Map<String, Object?> toJson() => <String, Object?>{
        'GamepadButton': <String, Object?>{
          'slot_index': slotIndex,
          'button_bit': buttonBit,
        },
      };
}

sealed class MacroStep {
  const MacroStep();

  Map<String, Object?> toJson();

  static MacroStep fromJson(Object? raw) {
    final m = _expectMap(raw, 'MacroStep');
    if (m.containsKey('KeyDown')) return MacroKeyDown(_expectInt(m['KeyDown'], 'KeyDown'));
    if (m.containsKey('KeyUp')) return MacroKeyUp(_expectInt(m['KeyUp'], 'KeyUp'));
    if (m.containsKey('MouseDown')) return MacroMouseDown(_expectInt(m['MouseDown'], 'MouseDown'));
    if (m.containsKey('MouseUp')) return MacroMouseUp(_expectInt(m['MouseUp'], 'MouseUp'));
    if (m.containsKey('DelayMs')) return MacroDelayMs(_expectInt(m['DelayMs'], 'DelayMs'));
    throw const HudValidationException('Unknown MacroStep variant');
  }
}

class MacroKeyDown extends MacroStep {
  const MacroKeyDown(this.hid);
  final int hid;
  @override
  Map<String, Object?> toJson() => <String, Object?>{'KeyDown': hid};
}

class MacroKeyUp extends MacroStep {
  const MacroKeyUp(this.hid);
  final int hid;
  @override
  Map<String, Object?> toJson() => <String, Object?>{'KeyUp': hid};
}

class MacroMouseDown extends MacroStep {
  const MacroMouseDown(this.button);
  final int button;
  @override
  Map<String, Object?> toJson() => <String, Object?>{'MouseDown': button};
}

class MacroMouseUp extends MacroStep {
  const MacroMouseUp(this.button);
  final int button;
  @override
  Map<String, Object?> toJson() => <String, Object?>{'MouseUp': button};
}

class MacroDelayMs extends MacroStep {
  const MacroDelayMs(this.ms);
  final int ms;
  @override
  Map<String, Object?> toJson() => <String, Object?>{'DelayMs': ms};
}

sealed class ButtonBehavior {
  const ButtonBehavior();

  Object toJson();

  static ButtonBehavior fromJson(Object? raw) {
    if (raw == 'Tap') return const TapBehavior();
    final m = _expectMap(raw, 'ButtonBehavior');
    if (m.containsKey('Hold')) {
      final inner = _expectMap(m['Hold'], 'Hold');
      return HoldBehavior(
        allowDragLook: _expectBool(inner['allow_drag_look'], 'allow_drag_look'),
        dragSensitivityX: _expectDouble(inner['drag_sensitivity_x'], 'drag_sensitivity_x'),
        dragSensitivityY: _expectDouble(inner['drag_sensitivity_y'], 'drag_sensitivity_y'),
      );
    }
    if (m.containsKey('Toggle')) {
      final inner = _expectMap(m['Toggle'], 'Toggle');
      final sec = inner['secondary_trigger'];
      return ToggleBehavior(
        secondaryTrigger: sec == null ? null : ButtonTrigger.fromJson(sec),
      );
    }
    if (m.containsKey('Turbo')) {
      final inner = _expectMap(m['Turbo'], 'Turbo');
      return TurboBehavior(hz: _expectInt(inner['hz'], 'hz'));
    }
    if (m.containsKey('MacroChord')) {
      final inner = _expectMap(m['MacroChord'], 'MacroChord');
      final rawKeys = _expectList(inner['keys'], 'keys');
      return MacroChordBehavior(
        keys: rawKeys.map((Object? e) => _expectInt(e, 'keys[]')).toList(),
      );
    }
    if (m.containsKey('MacroSequence')) {
      final inner = _expectMap(m['MacroSequence'], 'MacroSequence');
      final rawSteps = _expectList(inner['steps'], 'steps');
      return MacroSequenceBehavior(
        steps: rawSteps.map(MacroStep.fromJson).toList(),
      );
    }
    throw const HudValidationException('Unknown ButtonBehavior variant');
  }
}

class TapBehavior extends ButtonBehavior {
  const TapBehavior();
  @override
  Object toJson() => 'Tap';
}

class HoldBehavior extends ButtonBehavior {
  const HoldBehavior({
    required this.allowDragLook,
    this.dragSensitivityX = 1.2,
    this.dragSensitivityY = 1.0,
  });

  final bool allowDragLook;
  final double dragSensitivityX;
  final double dragSensitivityY;

  @override
  Object toJson() => <String, Object?>{
        'Hold': <String, Object?>{
          'allow_drag_look': allowDragLook,
          'drag_sensitivity_x': dragSensitivityX,
          'drag_sensitivity_y': dragSensitivityY,
        },
      };
}

class ToggleBehavior extends ButtonBehavior {
  const ToggleBehavior({this.secondaryTrigger});
  final ButtonTrigger? secondaryTrigger;

  @override
  Object toJson() => <String, Object?>{
        'Toggle': <String, Object?>{
          'secondary_trigger': secondaryTrigger?.toJson(),
        },
      };
}

class TurboBehavior extends ButtonBehavior {
  const TurboBehavior({required this.hz});
  final int hz;

  @override
  Object toJson() => <String, Object?>{
        'Turbo': <String, Object?>{'hz': hz},
      };
}

class MacroChordBehavior extends ButtonBehavior {
  const MacroChordBehavior({required this.keys});
  final List<int> keys;

  @override
  Object toJson() => <String, Object?>{
        'MacroChord': <String, Object?>{'keys': keys},
      };
}

class MacroSequenceBehavior extends ButtonBehavior {
  const MacroSequenceBehavior({required this.steps});
  final List<MacroStep> steps;

  @override
  Object toJson() => <String, Object?>{
        'MacroSequence': <String, Object?>{
          'steps': steps.map((MacroStep s) => s.toJson()).toList(),
        },
      };
}

sealed class HudControlKind {
  const HudControlKind();

  Map<String, Object?> toJson();

  static HudControlKind fromJson(Object? raw) {
    final m = _expectMap(raw, 'HudControlKind');
    if (m.containsKey('VirtualStick')) {
      final inner = _expectMap(m['VirtualStick'], 'VirtualStick');
      return VirtualStickControl(
        centerNorm: _expectDoubleList(inner['center_norm'], 2, 'center_norm'),
        radiusNorm: _expectDouble(inner['radius_norm'], 'radius_norm'),
        deadzone: _expectDouble(inner['deadzone'], 'deadzone'),
        dynamicCenter: _expectBool(inner['dynamic_center'], 'dynamic_center'),
        outputMode: VirtualStickMode.fromJson(inner['output_mode']),
      );
    }
    if (m.containsKey('LookPad')) {
      final inner = _expectMap(m['LookPad'], 'LookPad');
      return LookPadControl(
        regionNorm: _expectDoubleList(inner['region_norm'], 4, 'region_norm'),
        sensitivityX: _expectDouble(inner['sensitivity_x'], 'sensitivity_x'),
        sensitivityY: _expectDouble(inner['sensitivity_y'], 'sensitivity_y'),
        invertY: _expectBool(inner['invert_y'], 'invert_y'),
        outputMode: LookPadMode.fromJson(inner['output_mode']),
      );
    }
    if (m.containsKey('ActionButton')) {
      final inner = _expectMap(m['ActionButton'], 'ActionButton');
      return ActionButtonControl(
        centerNorm: _expectDoubleList(inner['center_norm'], 2, 'center_norm'),
        radiusNorm: _expectDouble(inner['radius_norm'], 'radius_norm'),
        label: _expectString(inner['label'], 'label'),
        trigger: ButtonTrigger.fromJson(inner['trigger']),
        behavior: ButtonBehavior.fromJson(inner['behavior']),
        enablesGyroAim: _expectBool(inner['enables_gyro_aim'], 'enables_gyro_aim'),
      );
    }
    if (m.containsKey('SkillWheel')) {
      final inner = _expectMap(m['SkillWheel'], 'SkillWheel');
      return SkillWheelControl(
        centerNorm: _expectDoubleList(inner['center_norm'], 2, 'center_norm'),
        radiusNorm: _expectDouble(inner['radius_norm'], 'radius_norm'),
        cancelRadiusNorm: _expectDouble(inner['cancel_radius_norm'], 'cancel_radius_norm'),
        aimRangeNorm: _expectDouble(inner['aim_range_norm'], 'aim_range_norm'),
        label: _expectString(inner['label'], 'label'),
        skillHid: _expectInt(inner['skill_hid'], 'skill_hid'),
        confirmMouseButton: _optionalInt(inner['confirm_mouse_button']),
        cancelMouseButton: _optionalInt(inner['cancel_mouse_button']),
      );
    }
    throw const HudValidationException('Unknown HudControlKind variant');
  }
}

class VirtualStickControl extends HudControlKind {
  const VirtualStickControl({
    required this.centerNorm,
    required this.radiusNorm,
    required this.deadzone,
    required this.dynamicCenter,
    required this.outputMode,
  });

  final List<double> centerNorm;
  final double radiusNorm;
  final double deadzone;
  final bool dynamicCenter;
  final VirtualStickMode outputMode;

  VirtualStickControl copyWith({
    List<double>? centerNorm,
    double? radiusNorm,
    double? deadzone,
    bool? dynamicCenter,
    VirtualStickMode? outputMode,
  }) {
    return VirtualStickControl(
      centerNorm: centerNorm ?? this.centerNorm,
      radiusNorm: radiusNorm ?? this.radiusNorm,
      deadzone: deadzone ?? this.deadzone,
      dynamicCenter: dynamicCenter ?? this.dynamicCenter,
      outputMode: outputMode ?? this.outputMode,
    );
  }

  @override
  Map<String, Object?> toJson() => <String, Object?>{
        'VirtualStick': <String, Object?>{
          'center_norm': centerNorm,
          'radius_norm': radiusNorm,
          'deadzone': deadzone,
          'dynamic_center': dynamicCenter,
          'output_mode': outputMode.toJson(),
        },
      };
}

class LookPadControl extends HudControlKind {
  const LookPadControl({
    required this.regionNorm,
    required this.sensitivityX,
    required this.sensitivityY,
    required this.invertY,
    required this.outputMode,
  });

  final List<double> regionNorm;
  final double sensitivityX;
  final double sensitivityY;
  final bool invertY;
  final LookPadMode outputMode;

  LookPadControl copyWith({
    List<double>? regionNorm,
    double? sensitivityX,
    double? sensitivityY,
    bool? invertY,
    LookPadMode? outputMode,
  }) {
    return LookPadControl(
      regionNorm: regionNorm ?? this.regionNorm,
      sensitivityX: sensitivityX ?? this.sensitivityX,
      sensitivityY: sensitivityY ?? this.sensitivityY,
      invertY: invertY ?? this.invertY,
      outputMode: outputMode ?? this.outputMode,
    );
  }

  @override
  Map<String, Object?> toJson() => <String, Object?>{
        'LookPad': <String, Object?>{
          'region_norm': regionNorm,
          'sensitivity_x': sensitivityX,
          'sensitivity_y': sensitivityY,
          'invert_y': invertY,
          'output_mode': outputMode.toJson(),
        },
      };
}

class ActionButtonControl extends HudControlKind {
  const ActionButtonControl({
    required this.centerNorm,
    required this.radiusNorm,
    required this.label,
    required this.trigger,
    required this.behavior,
    required this.enablesGyroAim,
  });

  final List<double> centerNorm;
  final double radiusNorm;
  final String label;
  final ButtonTrigger trigger;
  final ButtonBehavior behavior;
  final bool enablesGyroAim;

  ActionButtonControl copyWith({
    List<double>? centerNorm,
    double? radiusNorm,
    String? label,
    ButtonTrigger? trigger,
    ButtonBehavior? behavior,
    bool? enablesGyroAim,
  }) {
    return ActionButtonControl(
      centerNorm: centerNorm ?? this.centerNorm,
      radiusNorm: radiusNorm ?? this.radiusNorm,
      label: label ?? this.label,
      trigger: trigger ?? this.trigger,
      behavior: behavior ?? this.behavior,
      enablesGyroAim: enablesGyroAim ?? this.enablesGyroAim,
    );
  }

  @override
  Map<String, Object?> toJson() => <String, Object?>{
        'ActionButton': <String, Object?>{
          'center_norm': centerNorm,
          'radius_norm': radiusNorm,
          'label': label,
          'trigger': trigger.toJson(),
          'behavior': behavior.toJson(),
          'enables_gyro_aim': enablesGyroAim,
        },
      };
}

class SkillWheelControl extends HudControlKind {
  const SkillWheelControl({
    required this.centerNorm,
    required this.radiusNorm,
    required this.cancelRadiusNorm,
    required this.aimRangeNorm,
    required this.label,
    required this.skillHid,
    this.confirmMouseButton = HudMouseButton.left,
    this.cancelMouseButton = HudMouseButton.right,
  });

  final List<double> centerNorm;
  final double radiusNorm;
  final double cancelRadiusNorm;
  final double aimRangeNorm;
  final String label;
  final int skillHid;
  final int? confirmMouseButton;
  final int? cancelMouseButton;

  SkillWheelControl copyWith({
    List<double>? centerNorm,
    double? radiusNorm,
    double? cancelRadiusNorm,
    double? aimRangeNorm,
    String? label,
    int? skillHid,
    int? confirmMouseButton,
    int? cancelMouseButton,
  }) {
    return SkillWheelControl(
      centerNorm: centerNorm ?? this.centerNorm,
      radiusNorm: radiusNorm ?? this.radiusNorm,
      cancelRadiusNorm: cancelRadiusNorm ?? this.cancelRadiusNorm,
      aimRangeNorm: aimRangeNorm ?? this.aimRangeNorm,
      label: label ?? this.label,
      skillHid: skillHid ?? this.skillHid,
      confirmMouseButton: confirmMouseButton ?? this.confirmMouseButton,
      cancelMouseButton: cancelMouseButton ?? this.cancelMouseButton,
    );
  }

  @override
  Map<String, Object?> toJson() => <String, Object?>{
        'SkillWheel': <String, Object?>{
          'center_norm': centerNorm,
          'radius_norm': radiusNorm,
          'cancel_radius_norm': cancelRadiusNorm,
          'aim_range_norm': aimRangeNorm,
          'label': label,
          'skill_hid': skillHid,
          'confirm_mouse_button': confirmMouseButton,
          'cancel_mouse_button': cancelMouseButton,
        },
      };
}

class HudControl {
  const HudControl({
    required this.id,
    required this.priority,
    required this.kind,
  });

  final String id;
  final int priority;
  final HudControlKind kind;

  HudControl copyWith({
    String? id,
    int? priority,
    HudControlKind? kind,
  }) {
    return HudControl(
      id: id ?? this.id,
      priority: priority ?? this.priority,
      kind: kind ?? this.kind,
    );
  }

  Map<String, Object?> toJson() => <String, Object?>{
        'id': id,
        'priority': priority,
        'kind': kind.toJson(),
      };

  factory HudControl.fromJson(Object? raw) {
    final m = _expectMap(raw, 'HudControl');
    return HudControl(
      id: _expectString(m['id'], 'id'),
      priority: _expectInt(m['priority'], 'priority'),
      kind: HudControlKind.fromJson(m['kind']),
    );
  }
}

/// Complete programmable virtual game HUD layout profile strictly matching
/// `crates/zb-input/src/imp/touch_hud.rs::HudLayoutProfile`.
class HudLayoutProfile {
  const HudLayoutProfile({
    required this.profileId,
    required this.name,
    this.version = 1,
    this.globalOpacity = 0.65,
    required this.controls,
  });

  final String profileId;
  final String name;
  final int version;
  final double globalOpacity;
  final List<HudControl> controls;

  HudLayoutProfile copyWith({
    String? profileId,
    String? name,
    int? version,
    double? globalOpacity,
    List<HudControl>? controls,
  }) {
    return HudLayoutProfile(
      profileId: profileId ?? this.profileId,
      name: name ?? this.name,
      version: version ?? this.version,
      globalOpacity: globalOpacity ?? this.globalOpacity,
      controls: controls ?? this.controls,
    );
  }

  /// Validates all fields, bounds, priorities, and macro constraints identically to Rust.
  void validate() {
    if (profileId.isEmpty || utf8.encode(profileId).length > 64) {
      throw const HudValidationException('profile_id must be 1..=64 bytes');
    }
    if (name.isEmpty || utf8.encode(name).length > 128) {
      throw const HudValidationException('name must be 1..=128 bytes');
    }
    if (version != 1) {
      throw HudValidationException('unsupported HUD profile version $version (expected 1)');
    }
    if (!globalOpacity.isFinite || globalOpacity < 0.05 || globalOpacity > 1.0) {
      throw const HudValidationException('global_opacity must be finite within [0.05, 1.0]');
    }
    if (controls.length > HudLimits.maxHudControls) {
      throw HudValidationException(
        'controls count ${controls.length} exceeds ${HudLimits.maxHudControls}',
      );
    }

    final seenIds = <String>{};
    for (final ctrl in controls) {
      if (ctrl.id.isEmpty || utf8.encode(ctrl.id).length > 64 || !seenIds.add(ctrl.id)) {
        throw HudValidationException('control id "${ctrl.id}" is empty or duplicated');
      }
      if (ctrl.priority < -128 || ctrl.priority > 127) {
        throw HudValidationException('control "${ctrl.id}" priority must fit i8 (-128..127)');
      }
      _validateKind(ctrl.id, ctrl.kind);
    }
  }

  static void _validateKind(String id, HudControlKind kind) {
    switch (kind) {
      case VirtualStickControl():
        _checkNormPoint(id, kind.centerNorm);
        _checkRadius(id, kind.radiusNorm);
        if (!kind.deadzone.isFinite || kind.deadzone < 0.0 || kind.deadzone > 0.80) {
          throw HudValidationException('control "$id": deadzone must be in [0.0, 0.80]');
        }
        switch (kind.outputMode) {
          case Wasd8WayStickMode(
              :final upHid,
              :final downHid,
              :final leftHid,
              :final rightHid,
              :final sprintOuterThreshold,
              :final sprintHid,
            ):
            _checkU8(id, 'up_hid', upHid);
            _checkU8(id, 'down_hid', downHid);
            _checkU8(id, 'left_hid', leftHid);
            _checkU8(id, 'right_hid', rightHid);
            if (sprintHid != null) {
              _checkU8(id, 'sprint_hid', sprintHid);
            }
            if (sprintOuterThreshold != null &&
                (!sprintOuterThreshold.isFinite ||
                    sprintOuterThreshold < 0.50 ||
                    sprintOuterThreshold > 1.0)) {
              throw HudValidationException(
                'control "$id": sprint_outer_threshold must be in [0.50, 1.0]',
              );
            }
          case AnalogGamepadStickMode(:final slotIndex):
            if (slotIndex < 0 || slotIndex >= HudLimits.maxGamepadSlots) {
              throw HudValidationException('control "$id": gamepad slot_index out of 0..3');
            }
        }

      case LookPadControl():
        if (kind.regionNorm.length != 4) {
          throw HudValidationException('control "$id": region_norm must have 4 elements');
        }
        final l = kind.regionNorm[0];
        final t = kind.regionNorm[1];
        final r = kind.regionNorm[2];
        final b = kind.regionNorm[3];
        _checkNormPoint(id, <double>[l, t]);
        _checkNormPoint(id, <double>[r, b]);
        if (l >= r || t >= b) {
          throw HudValidationException('control "$id": region_norm must satisfy l < r and t < b');
        }
        _checkSensitivity(id, kind.sensitivityX);
        _checkSensitivity(id, kind.sensitivityY);
        if (kind.outputMode case GamepadRightStickLookMode(:final slotIndex, :final maxDeltaNorm)) {
          if (slotIndex < 0 || slotIndex >= HudLimits.maxGamepadSlots) {
            throw HudValidationException('control "$id": gamepad slot_index out of 0..3');
          }
          if (!maxDeltaNorm.isFinite || maxDeltaNorm < 0.02 || maxDeltaNorm > 0.50) {
            throw HudValidationException('control "$id": max_delta_norm must be in [0.02, 0.50]');
          }
        }

      case ActionButtonControl():
        _checkNormPoint(id, kind.centerNorm);
        _checkRadius(id, kind.radiusNorm);
        _validateButtonTrigger(id, kind.trigger);
        switch (kind.behavior) {
          case TapBehavior():
            break;
          case HoldBehavior(:final dragSensitivityX, :final dragSensitivityY):
            _checkSensitivity(id, dragSensitivityX);
            _checkSensitivity(id, dragSensitivityY);
          case ToggleBehavior(:final secondaryTrigger):
            if (secondaryTrigger != null) {
              _validateButtonTrigger(id, secondaryTrigger);
            }
          case TurboBehavior(:final hz):
            if (hz < 1 || hz > HudLimits.maxTurboHz) {
              throw HudValidationException('control "$id": turbo hz must be in 1..30');
            }
          case MacroChordBehavior(:final keys):
            if (keys.isEmpty || keys.length > HudLimits.maxMacroChordKeys) {
              throw HudValidationException('control "$id": macro chord requires 1..8 keys');
            }
            for (final k in keys) {
              _checkU8(id, 'macro_chord.keys', k);
            }
          case MacroSequenceBehavior(:final steps):
            if (steps.isEmpty || steps.length > HudLimits.maxMacroSequenceSteps) {
              throw HudValidationException('control "$id": macro sequence requires 1..32 steps');
            }
            var totalDelay = 0;
            for (final step in steps) {
              switch (step) {
                case MacroKeyDown(:final hid):
                  _checkU8(id, 'MacroStep.KeyDown', hid);
                case MacroKeyUp(:final hid):
                  _checkU8(id, 'MacroStep.KeyUp', hid);
                case MacroMouseDown(:final button):
                  _checkU8(id, 'MacroStep.MouseDown', button);
                case MacroMouseUp(:final button):
                  _checkU8(id, 'MacroStep.MouseUp', button);
                case MacroDelayMs(:final ms):
                  _checkU16(id, 'MacroStep.DelayMs', ms);
                  totalDelay += ms;
              }
            }
            if (totalDelay > HudLimits.maxMacroTotalDelayMs) {
              throw HudValidationException(
                'control "$id": macro sequence delay $totalDelay exceeds 5000 ms',
              );
            }
        }

      case SkillWheelControl():
        _checkNormPoint(id, kind.centerNorm);
        _checkRadius(id, kind.radiusNorm);
        _checkU8(id, 'skill_hid', kind.skillHid);
        if (kind.confirmMouseButton != null) {
          _checkU8(id, 'confirm_mouse_button', kind.confirmMouseButton!);
        }
        if (kind.cancelMouseButton != null) {
          _checkU8(id, 'cancel_mouse_button', kind.cancelMouseButton!);
        }
        if (!kind.cancelRadiusNorm.isFinite ||
            kind.cancelRadiusNorm < kind.radiusNorm ||
            kind.cancelRadiusNorm > 0.75) {
          throw HudValidationException(
            'control "$id": cancel_radius_norm must be in [radius_norm, 0.75]',
          );
        }
        if (!kind.aimRangeNorm.isFinite ||
            kind.aimRangeNorm < 0.05 ||
            kind.aimRangeNorm > 0.50) {
          throw HudValidationException('control "$id": aim_range_norm must be in [0.05, 0.50]');
        }
    }
  }

  static void _validateButtonTrigger(String id, ButtonTrigger trigger) {
    switch (trigger) {
      case KeyButtonTrigger(:final hid):
        _checkU8(id, 'trigger.Key', hid);
      case MouseButtonTrigger(:final button):
        _checkU8(id, 'trigger.MouseButton', button);
      case GamepadButtonTrigger(:final slotIndex, :final buttonBit):
        if (slotIndex < 0 || slotIndex >= HudLimits.maxGamepadSlots) {
          throw HudValidationException('control "$id": gamepad slot_index out of 0..3');
        }
        _checkU32(id, 'trigger.GamepadButton.button_bit', buttonBit);
    }
  }

  static void _checkU8(String id, String field, int value) {
    if (value < 0 || value > 0xFF) {
      throw HudValidationException('control "$id": $field=$value must fit u8 (0..255)');
    }
  }

  static void _checkU16(String id, String field, int value) {
    if (value < 0 || value > 0xFFFF) {
      throw HudValidationException('control "$id": $field=$value must fit u16 (0..65535)');
    }
  }

  static void _checkU32(String id, String field, int value) {
    if (value < 0 || value > 0xFFFFFFFF) {
      throw HudValidationException('control "$id": $field=$value must fit u32 (0..4294967295)');
    }
  }

  static void _checkNormPoint(String id, List<double> pt) {
    if (pt.length != 2 ||
        !pt[0].isFinite ||
        !pt[1].isFinite ||
        pt[0] < 0.0 ||
        pt[0] > 1.0 ||
        pt[1] < 0.0 ||
        pt[1] > 1.0) {
      throw HudValidationException('control "$id": center_norm must be finite within [0.0, 1.0]');
    }
  }

  static void _checkRadius(String id, double r) {
    if (!r.isFinite || r < 0.01 || r > 0.50) {
      throw HudValidationException('control "$id": radius_norm must be finite within [0.01, 0.50]');
    }
  }

  static void _checkSensitivity(String id, double s) {
    if (!s.isFinite || s < 0.05 || s > 20.0) {
      throw HudValidationException('control "$id": sensitivity must be finite within [0.05, 20.0]');
    }
  }

  Map<String, Object?> toJson() => <String, Object?>{
        'profile_id': profileId,
        'name': name,
        'version': version,
        'global_opacity': globalOpacity,
        'controls': controls.map((HudControl c) => c.toJson()).toList(),
      };

  /// Validates and encodes to pretty JSON enforcing the 64 KiB cap.
  String toJsonString() {
    validate();
    final encoded = const JsonEncoder.withIndent('  ').convert(toJson());
    final byteLen = utf8.encode(encoded).length;
    if (byteLen > HudLimits.maxHudJsonBytes) {
      throw HudValidationException(
        'HUD JSON size $byteLen exceeds maximum ${HudLimits.maxHudJsonBytes} bytes',
      );
    }
    return encoded;
  }

  /// Parses and strictly validates a JSON HUD profile enforcing the 64 KiB cap before decode.
  static HudLayoutProfile fromJsonString(String rawJson) {
    final byteLen = utf8.encode(rawJson).length;
    if (byteLen > HudLimits.maxHudJsonBytes) {
      throw HudValidationException(
        'HUD JSON payload ($byteLen bytes) exceeds maximum ${HudLimits.maxHudJsonBytes} bytes',
      );
    }
    final decoded = jsonDecode(rawJson);
    final m = _expectMap(decoded, 'HudLayoutProfile');
    final rawControls = _expectList(m['controls'], 'controls');
    final profile = HudLayoutProfile(
      profileId: _expectString(m['profile_id'], 'profile_id'),
      name: _expectString(m['name'], 'name'),
      version: _expectInt(m['version'], 'version'),
      globalOpacity: _expectDouble(m['global_opacity'], 'global_opacity'),
      controls: rawControls.map(HudControl.fromJson).toList(),
    );
    profile.validate();
    return profile;
  }

  /// Built-in FPS Shooter preset matching `HudLayoutProfile::preset_fps_shooter`.
  static HudLayoutProfile presetFpsShooter() {
    return const HudLayoutProfile(
      profileId: 'preset_fps_shooter_v1',
      name: 'FPS Shooter Universal',
      version: 1,
      globalOpacity: 0.65,
      controls: <HudControl>[
        HudControl(
          id: 'stick_wasd',
          priority: 10,
          kind: VirtualStickControl(
            centerNorm: <double>[0.16, 0.72],
            radiusNorm: 0.12,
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
        ),
        HudControl(
          id: 'pad_right_look',
          priority: 0,
          kind: LookPadControl(
            regionNorm: <double>[0.45, 0.0, 1.0, 1.0],
            sensitivityX: 1.45,
            sensitivityY: 1.15,
            invertY: false,
            outputMode: FpsRelativeMouseLookMode(),
          ),
        ),
        HudControl(
          id: 'btn_fire',
          priority: 20,
          kind: ActionButtonControl(
            centerNorm: <double>[0.88, 0.65],
            radiusNorm: 0.07,
            label: 'Fire',
            trigger: MouseButtonTrigger(HudMouseButton.left),
            behavior: HoldBehavior(
              allowDragLook: true,
              dragSensitivityX: 1.2,
              dragSensitivityY: 1.0,
            ),
            enablesGyroAim: false,
          ),
        ),
        HudControl(
          id: 'btn_ads',
          priority: 20,
          kind: ActionButtonControl(
            centerNorm: <double>[0.91, 0.42],
            radiusNorm: 0.06,
            label: 'ADS',
            trigger: MouseButtonTrigger(HudMouseButton.right),
            behavior: ToggleBehavior(),
            enablesGyroAim: true,
          ),
        ),
        HudControl(
          id: 'btn_reload',
          priority: 20,
          kind: ActionButtonControl(
            centerNorm: <double>[0.78, 0.78],
            radiusNorm: 0.05,
            label: 'Reload',
            trigger: KeyButtonTrigger(HidKey.r),
            behavior: TapBehavior(),
            enablesGyroAim: false,
          ),
        ),
        HudControl(
          id: 'btn_turbo_pickup',
          priority: 20,
          kind: ActionButtonControl(
            centerNorm: <double>[0.72, 0.55],
            radiusNorm: 0.05,
            label: 'Pickup',
            trigger: KeyButtonTrigger(HidKey.f),
            behavior: TurboBehavior(hz: 12),
            enablesGyroAim: false,
          ),
        ),
        HudControl(
          id: 'btn_tactical_chord',
          priority: 20,
          kind: ActionButtonControl(
            centerNorm: <double>[0.76, 0.36],
            radiusNorm: 0.05,
            label: 'Shift+E',
            trigger: KeyButtonTrigger(HidKey.e),
            behavior: MacroChordBehavior(keys: <int>[HidKey.leftShift, HidKey.e]),
            enablesGyroAim: false,
          ),
        ),
      ],
    );
  }

  /// Built-in MOBA preset matching `HudLayoutProfile::preset_moba`.
  static HudLayoutProfile presetMobaAction() {
    return const HudLayoutProfile(
      profileId: 'preset_moba_v1',
      name: 'MOBA Skill Wheel',
      version: 1,
      globalOpacity: 0.70,
      controls: <HudControl>[
        HudControl(
          id: 'stick_move',
          priority: 10,
          kind: VirtualStickControl(
            centerNorm: <double>[0.15, 0.74],
            radiusNorm: 0.12,
            deadzone: 0.10,
            dynamicCenter: true,
            outputMode: Wasd8WayStickMode(
              upHid: HidKey.w,
              downHid: HidKey.s,
              leftHid: HidKey.a,
              rightHid: HidKey.d,
            ),
          ),
        ),
        HudControl(
          id: 'skill_q',
          priority: 20,
          kind: SkillWheelControl(
            centerNorm: <double>[0.72, 0.80],
            radiusNorm: 0.06,
            cancelRadiusNorm: 0.18,
            aimRangeNorm: 0.30,
            label: 'Q',
            skillHid: HidKey.q,
          ),
        ),
        HudControl(
          id: 'skill_w',
          priority: 20,
          kind: SkillWheelControl(
            centerNorm: <double>[0.78, 0.64],
            radiusNorm: 0.06,
            cancelRadiusNorm: 0.18,
            aimRangeNorm: 0.30,
            label: 'W',
            skillHid: HidKey.w,
          ),
        ),
        HudControl(
          id: 'skill_e',
          priority: 20,
          kind: SkillWheelControl(
            centerNorm: <double>[0.87, 0.50],
            radiusNorm: 0.06,
            cancelRadiusNorm: 0.18,
            aimRangeNorm: 0.30,
            label: 'E',
            skillHid: HidKey.e,
          ),
        ),
        HudControl(
          id: 'skill_r',
          priority: 20,
          kind: SkillWheelControl(
            centerNorm: <double>[0.92, 0.32],
            radiusNorm: 0.065,
            cancelRadiusNorm: 0.20,
            aimRangeNorm: 0.35,
            label: 'R',
            skillHid: HidKey.r,
          ),
        ),
        HudControl(
          id: 'btn_attack',
          priority: 20,
          kind: ActionButtonControl(
            centerNorm: <double>[0.88, 0.78],
            radiusNorm: 0.075,
            label: 'ATK',
            trigger: MouseButtonTrigger(HudMouseButton.right),
            behavior: TapBehavior(),
            enablesGyroAim: false,
          ),
        ),
        HudControl(
          id: 'btn_recall',
          priority: 20,
          kind: ActionButtonControl(
            centerNorm: <double>[0.58, 0.86],
            radiusNorm: 0.045,
            label: 'Recall',
            trigger: KeyButtonTrigger(HidKey.b),
            behavior: TapBehavior(),
            enablesGyroAim: false,
          ),
        ),
      ],
    );
  }

  /// Built-in Action RPG Gamepad preset matching `HudLayoutProfile::preset_action_rpg`.
  static HudLayoutProfile presetActionRpg() {
    return const HudLayoutProfile(
      profileId: 'preset_action_rpg_v1',
      name: 'Action RPG Gamepad HUD',
      version: 1,
      globalOpacity: 0.65,
      controls: <HudControl>[
        HudControl(
          id: 'stick_gp_left',
          priority: 10,
          kind: VirtualStickControl(
            centerNorm: <double>[0.16, 0.72],
            radiusNorm: 0.13,
            deadzone: 0.08,
            dynamicCenter: true,
            outputMode: AnalogGamepadStickMode(slotIndex: 0, isRightStick: false),
          ),
        ),
        HudControl(
          id: 'pad_gp_camera',
          priority: 0,
          kind: LookPadControl(
            regionNorm: <double>[0.48, 0.0, 1.0, 1.0],
            sensitivityX: 1.0,
            sensitivityY: 1.0,
            invertY: false,
            outputMode: GamepadRightStickLookMode(slotIndex: 0, maxDeltaNorm: 0.15),
          ),
        ),
        HudControl(
          id: 'btn_gp_attack',
          priority: 20,
          kind: ActionButtonControl(
            centerNorm: <double>[0.85, 0.74],
            radiusNorm: 0.07,
            label: 'X',
            trigger: GamepadButtonTrigger(slotIndex: 0, buttonBit: GamepadButtonBits.x),
            behavior: TapBehavior(),
            enablesGyroAim: false,
          ),
        ),
        HudControl(
          id: 'btn_gp_dodge',
          priority: 20,
          kind: ActionButtonControl(
            centerNorm: <double>[0.92, 0.58],
            radiusNorm: 0.06,
            label: 'B',
            trigger: GamepadButtonTrigger(slotIndex: 0, buttonBit: GamepadButtonBits.b),
            behavior: TapBehavior(),
            enablesGyroAim: false,
          ),
        ),
        HudControl(
          id: 'btn_gp_jump',
          priority: 20,
          kind: ActionButtonControl(
            centerNorm: <double>[0.76, 0.84],
            radiusNorm: 0.055,
            label: 'A',
            trigger: GamepadButtonTrigger(slotIndex: 0, buttonBit: GamepadButtonBits.a),
            behavior: TapBehavior(),
            enablesGyroAim: false,
          ),
        ),
        HudControl(
          id: 'btn_gp_lockon',
          priority: 20,
          kind: ActionButtonControl(
            centerNorm: <double>[0.82, 0.42],
            radiusNorm: 0.05,
            label: 'Lock',
            trigger: GamepadButtonTrigger(slotIndex: 0, buttonBit: GamepadButtonBits.rightThumb),
            behavior: ToggleBehavior(),
            enablesGyroAim: false,
          ),
        ),
      ],
    );
  }
}

Map<String, Object?> _expectMap(Object? raw, String field) {
  if (raw is Map<String, Object?>) return raw;
  if (raw is Map) {
    return raw.map<String, Object?>((Object? k, Object? v) => MapEntry(k.toString(), v));
  }
  throw HudValidationException('Expected JSON object for "$field"');
}

List<Object?> _expectList(Object? raw, String field) {
  if (raw is List<Object?>) return raw;
  throw HudValidationException('Expected JSON array for "$field"');
}

String _expectString(Object? raw, String field) {
  if (raw is String) return raw;
  throw HudValidationException('Expected string for "$field"');
}

int _expectInt(Object? raw, String field) {
  if (raw is int) return raw;
  if (raw is num && raw == raw.toInt()) return raw.toInt();
  throw HudValidationException('Expected integer for "$field"');
}

int? _optionalInt(Object? raw) {
  if (raw == null) return null;
  return _expectInt(raw, 'optional_int');
}

double _expectDouble(Object? raw, String field) {
  if (raw is num) return raw.toDouble();
  throw HudValidationException('Expected number for "$field"');
}

double? _optionalDouble(Object? raw) {
  if (raw == null) return null;
  return _expectDouble(raw, 'optional_double');
}

bool _expectBool(Object? raw, String field) {
  if (raw is bool) return raw;
  throw HudValidationException('Expected boolean for "$field"');
}

List<double> _expectDoubleList(Object? raw, int expectedLen, String field) {
  final list = _expectList(raw, field);
  if (list.length != expectedLen) {
    throw HudValidationException('Expected $expectedLen numbers for "$field"');
  }
  return list.map((Object? e) => _expectDouble(e, field)).toList();
}
