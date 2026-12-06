//! Android Dual-Mode Touch Arbitration (`DirectTouch` / `TrackpadPointer`) and
//! UU-Style Programmable Game Virtual HUD Runtime Engine.
//!
//! Aligns with technical specification `03` §3.4 and §3.5.
//!
//! Feature Isolation:
//! - All runtime types, presets, validation, and hit-test evaluation compile WITHOUT `serde`/`serde_json`.
//! - JSON import/export (`HudLayoutProfile::to_json` / `from_json`) is strictly gated behind
//!   `#[cfg(feature = "hud-json")]` so `zb-daemon` never links `serde_json`.

use crate::contract::{
    GamepadState, HidKeyCode, InputEvent, TouchInteractionMode, MAX_GAMEPAD_SLOTS,
};
use crate::imp::coord_map::NORM_COORD_MAX;
use crate::imp::gamepad::GamepadFlags;
use crate::imp::scancode::hid;
use std::collections::HashSet;
use thiserror::Error;

/// Maximum concurrent multi-touch pointers tracked by the HUD & touch arbitrator (doc `03` §3.5).
pub const MAX_HUD_TOUCHES: usize = 10;

/// Maximum controls permitted in a single `HudLayoutProfile`.
pub const MAX_HUD_CONTROLS: usize = 64;

/// Maximum JSON byte length accepted by `HudLayoutProfile::from_json` (`64 KiB`).
pub const MAX_HUD_JSON_BYTES: usize = 64 * 1024;

/// Maximum steps permitted in a single `MacroSequence` control.
pub const MAX_MACRO_SEQUENCE_STEPS: usize = 32;

/// Maximum cumulative delay (ms) permitted in a single `MacroSequence`.
pub const MAX_MACRO_TOTAL_DELAY_MS: u32 = 5_000;

/// Maximum simultaneous keys in a `MacroChord`.
pub const MAX_MACRO_CHORD_KEYS: usize = 8;

/// Maximum rapid-fire turbo frequency (Hz).
pub const MAX_TURBO_HZ: u8 = 30;

/// Mouse button IDs matching `InputEvent::MouseButton { button, pressed }`.
pub const MOUSE_BTN_LEFT: u8 = 0;
pub const MOUSE_BTN_RIGHT: u8 = 1;
pub const MOUSE_BTN_MIDDLE: u8 = 2;

/// Phase of a touch pointer event from Android `MotionEvent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchPhase {
    Down,
    Move,
    Up,
    Cancel,
}

/// Raw touch pointer event delivered from the native Android `SurfaceView` / `GameHudOverlayView`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TouchPointerEvent {
    pub pointer_id: u32,
    pub phase: TouchPhase,
    pub x_px: f32,
    pub y_px: f32,
    pub timestamp_ms: u64,
}

/// Physical dimensions and density of the touch surface.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TouchSurfaceSpec {
    pub width_px: f32,
    pub height_px: f32,
    /// Display density multiplier (`dp * dpi_density = px`, e.g. `3.0` for xxhdpi).
    pub dpi_density: f32,
}

impl TouchSurfaceSpec {
    #[inline]
    pub fn new(width_px: f32, height_px: f32, dpi_density: f32) -> Self {
        Self {
            width_px: width_px.max(1.0),
            height_px: height_px.max(1.0),
            dpi_density: dpi_density.max(0.5),
        }
    }

    #[inline]
    pub fn dp_to_px(&self, dp: f32) -> f32 {
        dp * self.dpi_density
    }

    #[inline]
    pub fn px_to_norm(&self, x_px: f32, y_px: f32) -> (f32, f32) {
        (
            (x_px / self.width_px).clamp(0.0, 1.0),
            (y_px / self.height_px).clamp(0.0, 1.0),
        )
    }

    #[inline]
    pub fn px_to_norm_u32(&self, x_px: f32, y_px: f32) -> (u32, u32) {
        let (nx, ny) = self.px_to_norm(x_px, y_px);
        (
            (f64::from(nx) * f64::from(NORM_COORD_MAX) + 0.5).floor() as u32,
            (f64::from(ny) * f64::from(NORM_COORD_MAX) + 0.5).floor() as u32,
        )
    }
}

/// Actions emitted by `TouchArbitrator` and `HudRuntimeEngine`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TouchAction {
    /// Standard remote input event forwarded over Channel `0x03`.
    Input(InputEvent),
    /// Local-only viewport pinch zoom in `DirectTouch` mode (never mutates Host resolution).
    ViewportZoom {
        scale_factor: f32,
        focus_x_norm: f32,
        focus_y_norm: f32,
    },
    /// Enables/disables native gyroscope aim assist (e.g. while ADS button is held/toggled).
    GyroAimActive(bool),
}

// ============================================================================
// 1. Programmable Game Virtual HUD Schema & Validation
// ============================================================================

/// Validation errors for `HudLayoutProfile`.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum HudValidationError {
    #[error("profile_id must be 1..=64 bytes")]
    InvalidProfileId,
    #[error("profile name must be 1..=128 bytes")]
    InvalidProfileName,
    #[error("unsupported HUD profile version {0} (expected 1)")]
    UnsupportedVersion(u16),
    #[error("global_opacity out of bounds (expected finite 0.05..=1.0)")]
    InvalidOpacity,
    #[error("too many controls: {count} exceeds maximum {MAX_HUD_CONTROLS}")]
    TooManyControls { count: usize },
    #[error("control id '{0}' is empty or duplicated")]
    InvalidOrDuplicateControlId(String),
    #[error("control '{id}' has out-of-bounds geometry: {reason}")]
    InvalidGeometry { id: String, reason: &'static str },
    #[error("control '{id}' has invalid parameter: {reason}")]
    InvalidParameter { id: String, reason: &'static str },
}

#[cfg(feature = "hud-json")]
#[derive(Debug, Error)]
pub enum HudJsonError {
    #[error("HUD JSON payload exceeds maximum allowed size ({actual} > {MAX_HUD_JSON_BYTES})")]
    JsonTooLarge { actual: usize },
    #[error("HUD JSON parse/serialize error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("HUD profile validation failed: {0}")]
    Validation(#[from] HudValidationError),
}

/// Output mode of a `VirtualStick` HUD control.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "hud-json", derive(serde::Serialize, serde::Deserialize))]
pub enum VirtualStickMode {
    /// 8-way directional keyboard mapping (e.g. `WASD`) with optional outer-ring sprint key.
    Wasd8Way {
        up_hid: u8,
        down_hid: u8,
        left_hid: u8,
        right_hid: u8,
        sprint_outer_threshold: Option<f32>,
        sprint_hid: Option<u8>,
    },
    /// Smooth analog thumbstick mapped to virtual gamepad slot `0..=3`.
    AnalogGamepad {
        slot_index: u8,
        is_right_stick: bool,
    },
}

/// Output mode of a `LookPad` HUD control.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "hud-json", derive(serde::Serialize, serde::Deserialize))]
pub enum LookPadMode {
    /// FPS relative mouse delta (`InputEvent::MouseMoveRel`).
    FpsRelativeMouse,
    /// Virtual gamepad right thumbstick deflection.
    GamepadRightStick { slot_index: u8, max_delta_norm: f32 },
}

/// Target input emitted by an `ActionButton`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "hud-json", derive(serde::Serialize, serde::Deserialize))]
pub enum ButtonTrigger {
    Key(u8),
    MouseButton(u8),
    GamepadButton { slot_index: u8, button_bit: u32 },
}

/// Single step in a timed `MacroSequence`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "hud-json", derive(serde::Serialize, serde::Deserialize))]
pub enum MacroStep {
    KeyDown(u8),
    KeyUp(u8),
    MouseDown(u8),
    MouseUp(u8),
    DelayMs(u16),
}

/// Behavioral mode of an `ActionButton`.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "hud-json", derive(serde::Serialize, serde::Deserialize))]
pub enum ButtonBehavior {
    /// Standard momentary tap/press.
    Tap,
    /// Momentary hold with optional simultaneous drag-to-look (e.g. Fire button on right screen).
    Hold {
        allow_drag_look: bool,
        drag_sensitivity_x: f32,
        drag_sensitivity_y: f32,
    },
    /// Press once to latch on, press again to release (e.g. ADS scope, optionally paired with fire).
    Toggle {
        secondary_trigger: Option<ButtonTrigger>,
    },
    /// Rapid-fire repeat at `hz` (`1..=30`) while held.
    Turbo { hz: u8 },
    /// Simultaneous multi-key chord (e.g. `Shift + E`), pressed in order and released in reverse.
    MacroChord { keys: Vec<u8> },
    /// Timed multi-step macro sequence.
    MacroSequence { steps: Vec<MacroStep> },
}

/// Specific HUD control variant.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "hud-json", derive(serde::Serialize, serde::Deserialize))]
pub enum HudControlKind {
    VirtualStick {
        center_norm: [f32; 2],
        radius_norm: f32,
        deadzone: f32,
        dynamic_center: bool,
        output_mode: VirtualStickMode,
    },
    LookPad {
        /// `[left, top, right, bottom]` in `[0.0, 1.0]`.
        region_norm: [f32; 4],
        sensitivity_x: f32,
        sensitivity_y: f32,
        invert_y: bool,
        output_mode: LookPadMode,
    },
    ActionButton {
        center_norm: [f32; 2],
        radius_norm: f32,
        label: String,
        trigger: ButtonTrigger,
        behavior: ButtonBehavior,
        enables_gyro_aim: bool,
    },
    SkillWheel {
        center_norm: [f32; 2],
        radius_norm: f32,
        cancel_radius_norm: f32,
        aim_range_norm: f32,
        label: String,
        skill_hid: u8,
        confirm_mouse_button: Option<u8>,
        cancel_mouse_button: Option<u8>,
    },
}

/// One positioned HUD control with explicit hit-test priority (higher wins).
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "hud-json", derive(serde::Serialize, serde::Deserialize))]
pub struct HudControl {
    pub id: String,
    pub priority: i8,
    pub kind: HudControlKind,
}

/// Complete programmable virtual game HUD layout profile (doc `03` §3.5).
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "hud-json", derive(serde::Serialize, serde::Deserialize))]
pub struct HudLayoutProfile {
    pub profile_id: String,
    pub name: String,
    pub version: u16,
    pub global_opacity: f32,
    pub controls: Vec<HudControl>,
}

#[inline]
fn valid_norm_pt(pt: [f32; 2]) -> bool {
    pt[0].is_finite() && pt[1].is_finite() && (0.0..=1.0).contains(&pt[0]) && (0.0..=1.0).contains(&pt[1])
}

#[inline]
fn valid_radius(r: f32) -> bool {
    r.is_finite() && (0.01..=0.50).contains(&r)
}

#[inline]
fn valid_sensitivity(s: f32) -> bool {
    s.is_finite() && (0.05..=20.0).contains(&s)
}

impl HudLayoutProfile {
    /// Validates all fields, coordinate bounds, priorities, and macro limits.
    pub fn validate(&self) -> Result<(), HudValidationError> {
        if self.profile_id.is_empty() || self.profile_id.len() > 64 {
            return Err(HudValidationError::InvalidProfileId);
        }
        if self.name.is_empty() || self.name.len() > 128 {
            return Err(HudValidationError::InvalidProfileName);
        }
        if self.version != 1 {
            return Err(HudValidationError::UnsupportedVersion(self.version));
        }
        if !self.global_opacity.is_finite() || !(0.05..=1.0).contains(&self.global_opacity) {
            return Err(HudValidationError::InvalidOpacity);
        }
        if self.controls.len() > MAX_HUD_CONTROLS {
            return Err(HudValidationError::TooManyControls {
                count: self.controls.len(),
            });
        }

        let mut seen_ids = HashSet::with_capacity(self.controls.len());
        for ctrl in &self.controls {
            if ctrl.id.is_empty() || ctrl.id.len() > 64 || !seen_ids.insert(ctrl.id.as_str()) {
                return Err(HudValidationError::InvalidOrDuplicateControlId(
                    ctrl.id.clone(),
                ));
            }
            match &ctrl.kind {
                HudControlKind::VirtualStick {
                    center_norm,
                    radius_norm,
                    deadzone,
                    output_mode,
                    ..
                } => {
                    if !valid_norm_pt(*center_norm) {
                        return Err(HudValidationError::InvalidGeometry {
                            id: ctrl.id.clone(),
                            reason: "center_norm must be finite within [0.0, 1.0]",
                        });
                    }
                    if !valid_radius(*radius_norm) {
                        return Err(HudValidationError::InvalidGeometry {
                            id: ctrl.id.clone(),
                            reason: "radius_norm must be finite within [0.01, 0.50]",
                        });
                    }
                    if !deadzone.is_finite() || !(0.0..=0.80).contains(deadzone) {
                        return Err(HudValidationError::InvalidParameter {
                            id: ctrl.id.clone(),
                            reason: "deadzone must be finite within [0.0, 0.80]",
                        });
                    }
                    match output_mode {
                        VirtualStickMode::Wasd8Way {
                            sprint_outer_threshold,
                            ..
                        } => {
                            if let Some(th) = sprint_outer_threshold {
                                if !th.is_finite() || !(0.50..=1.0).contains(th) {
                                    return Err(HudValidationError::InvalidParameter {
                                        id: ctrl.id.clone(),
                                        reason: "sprint_outer_threshold must be within [0.50, 1.0]",
                                    });
                                }
                            }
                        }
                        VirtualStickMode::AnalogGamepad { slot_index, .. } => {
                            if *slot_index >= MAX_GAMEPAD_SLOTS {
                                return Err(HudValidationError::InvalidParameter {
                                    id: ctrl.id.clone(),
                                    reason: "gamepad slot_index out of range (0..4)",
                                });
                            }
                        }
                    }
                }
                HudControlKind::LookPad {
                    region_norm,
                    sensitivity_x,
                    sensitivity_y,
                    output_mode,
                    ..
                } => {
                    let [l, t, r, b] = *region_norm;
                    if !valid_norm_pt([l, t]) || !valid_norm_pt([r, b]) || l >= r || t >= b {
                        return Err(HudValidationError::InvalidGeometry {
                            id: ctrl.id.clone(),
                            reason: "region_norm must satisfy 0 <= left < right <= 1 and 0 <= top < bottom <= 1",
                        });
                    }
                    if !valid_sensitivity(*sensitivity_x) || !valid_sensitivity(*sensitivity_y) {
                        return Err(HudValidationError::InvalidParameter {
                            id: ctrl.id.clone(),
                            reason: "sensitivity must be finite within [0.05, 20.0]",
                        });
                    }
                    if let LookPadMode::GamepadRightStick {
                        slot_index,
                        max_delta_norm,
                    } = output_mode
                    {
                        if *slot_index >= MAX_GAMEPAD_SLOTS {
                            return Err(HudValidationError::InvalidParameter {
                                id: ctrl.id.clone(),
                                reason: "gamepad slot_index out of range (0..4)",
                            });
                        }
                        if !max_delta_norm.is_finite() || !(0.02..=0.5).contains(max_delta_norm) {
                            return Err(HudValidationError::InvalidParameter {
                                id: ctrl.id.clone(),
                                reason: "max_delta_norm must be within [0.02, 0.5]",
                            });
                        }
                    }
                }
                HudControlKind::ActionButton {
                    center_norm,
                    radius_norm,
                    trigger,
                    behavior,
                    ..
                } => {
                    if !valid_norm_pt(*center_norm) {
                        return Err(HudValidationError::InvalidGeometry {
                            id: ctrl.id.clone(),
                            reason: "center_norm must be within [0.0, 1.0]",
                        });
                    }
                    if !valid_radius(*radius_norm) {
                        return Err(HudValidationError::InvalidGeometry {
                            id: ctrl.id.clone(),
                            reason: "radius_norm must be within [0.01, 0.50]",
                        });
                    }
                    if let ButtonTrigger::GamepadButton { slot_index, .. } = trigger {
                        if *slot_index >= MAX_GAMEPAD_SLOTS {
                            return Err(HudValidationError::InvalidParameter {
                                id: ctrl.id.clone(),
                                reason: "gamepad slot_index out of range (0..4)",
                            });
                        }
                    }
                    match behavior {
                        ButtonBehavior::Tap => {}
                        ButtonBehavior::Hold {
                            drag_sensitivity_x,
                            drag_sensitivity_y,
                            ..
                        } => {
                            if !valid_sensitivity(*drag_sensitivity_x)
                                || !valid_sensitivity(*drag_sensitivity_y)
                            {
                                return Err(HudValidationError::InvalidParameter {
                                    id: ctrl.id.clone(),
                                    reason: "drag sensitivity must be within [0.05, 20.0]",
                                });
                            }
                        }
                        ButtonBehavior::Toggle { secondary_trigger } => {
                            if let Some(ButtonTrigger::GamepadButton { slot_index, .. }) =
                                secondary_trigger
                            {
                                if *slot_index >= MAX_GAMEPAD_SLOTS {
                                    return Err(HudValidationError::InvalidParameter {
                                        id: ctrl.id.clone(),
                                        reason: "secondary gamepad slot_index out of range (0..4)",
                                    });
                                }
                            }
                        }
                        ButtonBehavior::Turbo { hz } => {
                            if *hz == 0 || *hz > MAX_TURBO_HZ {
                                return Err(HudValidationError::InvalidParameter {
                                    id: ctrl.id.clone(),
                                    reason: "turbo hz must be in 1..=30",
                                });
                            }
                        }
                        ButtonBehavior::MacroChord { keys } => {
                            if keys.is_empty() || keys.len() > MAX_MACRO_CHORD_KEYS {
                                return Err(HudValidationError::InvalidParameter {
                                    id: ctrl.id.clone(),
                                    reason: "macro chord must contain 1..=8 keys",
                                });
                            }
                        }
                        ButtonBehavior::MacroSequence { steps } => {
                            if steps.is_empty() || steps.len() > MAX_MACRO_SEQUENCE_STEPS {
                                return Err(HudValidationError::InvalidParameter {
                                    id: ctrl.id.clone(),
                                    reason: "macro sequence must contain 1..=32 steps",
                                });
                            }
                            let mut total_delay = 0u32;
                            for step in steps {
                                if let MacroStep::DelayMs(ms) = step {
                                    total_delay = total_delay.saturating_add(u32::from(*ms));
                                }
                            }
                            if total_delay > MAX_MACRO_TOTAL_DELAY_MS {
                                return Err(HudValidationError::InvalidParameter {
                                    id: ctrl.id.clone(),
                                    reason: "macro sequence total delay exceeds 5000 ms",
                                });
                            }
                        }
                    }
                }
                HudControlKind::SkillWheel {
                    center_norm,
                    radius_norm,
                    cancel_radius_norm,
                    aim_range_norm,
                    ..
                } => {
                    if !valid_norm_pt(*center_norm) {
                        return Err(HudValidationError::InvalidGeometry {
                            id: ctrl.id.clone(),
                            reason: "center_norm must be within [0.0, 1.0]",
                        });
                    }
                    if !valid_radius(*radius_norm) {
                        return Err(HudValidationError::InvalidGeometry {
                            id: ctrl.id.clone(),
                            reason: "radius_norm must be within [0.01, 0.50]",
                        });
                    }
                    if !cancel_radius_norm.is_finite()
                        || *cancel_radius_norm < *radius_norm
                        || *cancel_radius_norm > 0.75
                    {
                        return Err(HudValidationError::InvalidGeometry {
                            id: ctrl.id.clone(),
                            reason: "cancel_radius_norm must be in [radius_norm, 0.75]",
                        });
                    }
                    if !aim_range_norm.is_finite() || !(0.05..=0.50).contains(aim_range_norm) {
                        return Err(HudValidationError::InvalidParameter {
                            id: ctrl.id.clone(),
                            reason: "aim_range_norm must be within [0.05, 0.50]",
                        });
                    }
                }
            }
        }
        Ok(())
    }

    /// Built-in FPS Shooter preset (WASD+Sprint stick, Right LookPad, Fire+drag-look,
    /// Toggle ADS+Gyro, Reload, 12Hz Turbo Pickup, Shift+E Macro Chord).
    pub fn preset_fps_shooter() -> Self {
        Self {
            profile_id: "preset_fps_shooter_v1".to_string(),
            name: "FPS Shooter Universal".to_string(),
            version: 1,
            global_opacity: 0.65,
            controls: vec![
                HudControl {
                    id: "stick_wasd".to_string(),
                    priority: 10,
                    kind: HudControlKind::VirtualStick {
                        center_norm: [0.16, 0.72],
                        radius_norm: 0.12,
                        deadzone: 0.12,
                        dynamic_center: true,
                        output_mode: VirtualStickMode::Wasd8Way {
                            up_hid: hid::W.0,
                            down_hid: hid::S.0,
                            left_hid: hid::A.0,
                            right_hid: hid::D.0,
                            sprint_outer_threshold: Some(0.92),
                            sprint_hid: Some(hid::LEFT_SHIFT.0),
                        },
                    },
                },
                HudControl {
                    id: "pad_right_look".to_string(),
                    priority: 0,
                    kind: HudControlKind::LookPad {
                        region_norm: [0.45, 0.0, 1.0, 1.0],
                        sensitivity_x: 1.45,
                        sensitivity_y: 1.15,
                        invert_y: false,
                        output_mode: LookPadMode::FpsRelativeMouse,
                    },
                },
                HudControl {
                    id: "btn_fire".to_string(),
                    priority: 20,
                    kind: HudControlKind::ActionButton {
                        center_norm: [0.88, 0.65],
                        radius_norm: 0.07,
                        label: "Fire".to_string(),
                        trigger: ButtonTrigger::MouseButton(MOUSE_BTN_LEFT),
                        behavior: ButtonBehavior::Hold {
                            allow_drag_look: true,
                            drag_sensitivity_x: 1.2,
                            drag_sensitivity_y: 1.0,
                        },
                        enables_gyro_aim: false,
                    },
                },
                HudControl {
                    id: "btn_ads".to_string(),
                    priority: 20,
                    kind: HudControlKind::ActionButton {
                        center_norm: [0.91, 0.42],
                        radius_norm: 0.06,
                        label: "ADS".to_string(),
                        trigger: ButtonTrigger::MouseButton(MOUSE_BTN_RIGHT),
                        behavior: ButtonBehavior::Toggle {
                            secondary_trigger: None,
                        },
                        enables_gyro_aim: true,
                    },
                },
                HudControl {
                    id: "btn_reload".to_string(),
                    priority: 20,
                    kind: HudControlKind::ActionButton {
                        center_norm: [0.78, 0.78],
                        radius_norm: 0.05,
                        label: "Reload".to_string(),
                        trigger: ButtonTrigger::Key(hid::R.0),
                        behavior: ButtonBehavior::Tap,
                        enables_gyro_aim: false,
                    },
                },
                HudControl {
                    id: "btn_turbo_pickup".to_string(),
                    priority: 20,
                    kind: HudControlKind::ActionButton {
                        center_norm: [0.72, 0.55],
                        radius_norm: 0.05,
                        label: "Pickup".to_string(),
                        trigger: ButtonTrigger::Key(hid::F.0),
                        behavior: ButtonBehavior::Turbo { hz: 12 },
                        enables_gyro_aim: false,
                    },
                },
                HudControl {
                    id: "btn_tactical_chord".to_string(),
                    priority: 20,
                    kind: HudControlKind::ActionButton {
                        center_norm: [0.76, 0.36],
                        radius_norm: 0.05,
                        label: "Shift+E".to_string(),
                        trigger: ButtonTrigger::Key(hid::E.0),
                        behavior: ButtonBehavior::MacroChord {
                            keys: vec![hid::LEFT_SHIFT.0, hid::E.0],
                        },
                        enables_gyro_aim: false,
                    },
                },
            ],
        }
    }

    /// Built-in MOBA preset (WASD movement wheel, Q/W/E/R directional SkillWheels, Basic Attack, Recall).
    pub fn preset_moba() -> Self {
        Self {
            profile_id: "preset_moba_v1".to_string(),
            name: "MOBA Skill Wheel".to_string(),
            version: 1,
            global_opacity: 0.70,
            controls: vec![
                HudControl {
                    id: "stick_move".to_string(),
                    priority: 10,
                    kind: HudControlKind::VirtualStick {
                        center_norm: [0.15, 0.74],
                        radius_norm: 0.12,
                        deadzone: 0.10,
                        dynamic_center: true,
                        output_mode: VirtualStickMode::Wasd8Way {
                            up_hid: hid::W.0,
                            down_hid: hid::S.0,
                            left_hid: hid::A.0,
                            right_hid: hid::D.0,
                            sprint_outer_threshold: None,
                            sprint_hid: None,
                        },
                    },
                },
                HudControl {
                    id: "skill_q".to_string(),
                    priority: 20,
                    kind: HudControlKind::SkillWheel {
                        center_norm: [0.72, 0.80],
                        radius_norm: 0.06,
                        cancel_radius_norm: 0.18,
                        aim_range_norm: 0.30,
                        label: "Q".to_string(),
                        skill_hid: hid::Q.0,
                        confirm_mouse_button: Some(MOUSE_BTN_LEFT),
                        cancel_mouse_button: Some(MOUSE_BTN_RIGHT),
                    },
                },
                HudControl {
                    id: "skill_w".to_string(),
                    priority: 20,
                    kind: HudControlKind::SkillWheel {
                        center_norm: [0.78, 0.64],
                        radius_norm: 0.06,
                        cancel_radius_norm: 0.18,
                        aim_range_norm: 0.30,
                        label: "W".to_string(),
                        skill_hid: hid::W.0,
                        confirm_mouse_button: Some(MOUSE_BTN_LEFT),
                        cancel_mouse_button: Some(MOUSE_BTN_RIGHT),
                    },
                },
                HudControl {
                    id: "skill_e".to_string(),
                    priority: 20,
                    kind: HudControlKind::SkillWheel {
                        center_norm: [0.87, 0.50],
                        radius_norm: 0.06,
                        cancel_radius_norm: 0.18,
                        aim_range_norm: 0.30,
                        label: "E".to_string(),
                        skill_hid: hid::E.0,
                        confirm_mouse_button: Some(MOUSE_BTN_LEFT),
                        cancel_mouse_button: Some(MOUSE_BTN_RIGHT),
                    },
                },
                HudControl {
                    id: "skill_r".to_string(),
                    priority: 20,
                    kind: HudControlKind::SkillWheel {
                        center_norm: [0.92, 0.32],
                        radius_norm: 0.065,
                        cancel_radius_norm: 0.20,
                        aim_range_norm: 0.35,
                        label: "R".to_string(),
                        skill_hid: hid::R.0,
                        confirm_mouse_button: Some(MOUSE_BTN_LEFT),
                        cancel_mouse_button: Some(MOUSE_BTN_RIGHT),
                    },
                },
                HudControl {
                    id: "btn_attack".to_string(),
                    priority: 20,
                    kind: HudControlKind::ActionButton {
                        center_norm: [0.88, 0.78],
                        radius_norm: 0.075,
                        label: "ATK".to_string(),
                        trigger: ButtonTrigger::MouseButton(MOUSE_BTN_RIGHT),
                        behavior: ButtonBehavior::Tap,
                        enables_gyro_aim: false,
                    },
                },
                HudControl {
                    id: "btn_recall".to_string(),
                    priority: 20,
                    kind: HudControlKind::ActionButton {
                        center_norm: [0.58, 0.86],
                        radius_norm: 0.045,
                        label: "Recall".to_string(),
                        trigger: ButtonTrigger::Key(hid::B.0),
                        behavior: ButtonBehavior::Tap,
                        enables_gyro_aim: false,
                    },
                },
            ],
        }
    }

    /// Built-in Action RPG preset (Analog Gamepad Left Stick, Right Stick LookPad, Face Buttons, Skill Wheel).
    pub fn preset_action_rpg() -> Self {
        use crate::imp::gamepad::GamepadButtons;
        Self {
            profile_id: "preset_action_rpg_v1".to_string(),
            name: "Action RPG Gamepad HUD".to_string(),
            version: 1,
            global_opacity: 0.65,
            controls: vec![
                HudControl {
                    id: "stick_gp_left".to_string(),
                    priority: 10,
                    kind: HudControlKind::VirtualStick {
                        center_norm: [0.16, 0.72],
                        radius_norm: 0.13,
                        deadzone: 0.08,
                        dynamic_center: true,
                        output_mode: VirtualStickMode::AnalogGamepad {
                            slot_index: 0,
                            is_right_stick: false,
                        },
                    },
                },
                HudControl {
                    id: "pad_gp_camera".to_string(),
                    priority: 0,
                    kind: HudControlKind::LookPad {
                        region_norm: [0.48, 0.0, 1.0, 1.0],
                        sensitivity_x: 1.0,
                        sensitivity_y: 1.0,
                        invert_y: false,
                        output_mode: LookPadMode::GamepadRightStick {
                            slot_index: 0,
                            max_delta_norm: 0.15,
                        },
                    },
                },
                HudControl {
                    id: "btn_gp_attack".to_string(),
                    priority: 20,
                    kind: HudControlKind::ActionButton {
                        center_norm: [0.85, 0.74],
                        radius_norm: 0.07,
                        label: "X".to_string(),
                        trigger: ButtonTrigger::GamepadButton {
                            slot_index: 0,
                            button_bit: GamepadButtons::X.bits(),
                        },
                        behavior: ButtonBehavior::Tap,
                        enables_gyro_aim: false,
                    },
                },
                HudControl {
                    id: "btn_gp_dodge".to_string(),
                    priority: 20,
                    kind: HudControlKind::ActionButton {
                        center_norm: [0.92, 0.58],
                        radius_norm: 0.06,
                        label: "B".to_string(),
                        trigger: ButtonTrigger::GamepadButton {
                            slot_index: 0,
                            button_bit: GamepadButtons::B.bits(),
                        },
                        behavior: ButtonBehavior::Tap,
                        enables_gyro_aim: false,
                    },
                },
                HudControl {
                    id: "btn_gp_jump".to_string(),
                    priority: 20,
                    kind: HudControlKind::ActionButton {
                        center_norm: [0.76, 0.84],
                        radius_norm: 0.055,
                        label: "A".to_string(),
                        trigger: ButtonTrigger::GamepadButton {
                            slot_index: 0,
                            button_bit: GamepadButtons::A.bits(),
                        },
                        behavior: ButtonBehavior::Tap,
                        enables_gyro_aim: false,
                    },
                },
                HudControl {
                    id: "btn_gp_lockon".to_string(),
                    priority: 20,
                    kind: HudControlKind::ActionButton {
                        center_norm: [0.82, 0.42],
                        radius_norm: 0.05,
                        label: "Lock".to_string(),
                        trigger: ButtonTrigger::GamepadButton {
                            slot_index: 0,
                            button_bit: GamepadButtons::RIGHT_THUMB.bits(),
                        },
                        behavior: ButtonBehavior::Toggle {
                            secondary_trigger: None,
                        },
                        enables_gyro_aim: false,
                    },
                },
            ],
        }
    }

    /// Exports this profile to validated JSON (only compiled with `feature = "hud-json"`).
    #[cfg(feature = "hud-json")]
    pub fn to_json(&self) -> Result<String, HudJsonError> {
        self.validate()?;
        Ok(serde_json::to_string_pretty(self)?)
    }

    /// Imports and strictly validates a profile from JSON (only compiled with `feature = "hud-json"`).
    #[cfg(feature = "hud-json")]
    pub fn from_json(json: &str) -> Result<Self, HudJsonError> {
        if json.len() > MAX_HUD_JSON_BYTES {
            return Err(HudJsonError::JsonTooLarge { actual: json.len() });
        }
        let profile: Self = serde_json::from_str(json)?;
        profile.validate()?;
        Ok(profile)
    }
}

// ============================================================================
// 2. Programmable Game Virtual HUD Runtime Engine
// ============================================================================

#[derive(Debug, Clone)]
struct ActivePointerBinding {
    pointer_id: u32,
    control_idx: usize,
    anchor_norm: [f32; 2],
    last_px: [f32; 2],
    subpx_rem: [f32; 2],
    /// For VirtualStick Wasd8Way: currently pressed `[up, down, left, right, sprint]`.
    wasd_bits: u8,
    /// For SkillWheel: whether pointer moved beyond cancel radius.
    skill_cancelled: bool,
    /// Last aim normalized coordinates for SkillWheel.
    skill_aim_norm: [f32; 2],
}

#[derive(Debug, Clone)]
struct TurboRuntime {
    control_idx: usize,
    pointer_id: u32,
    trigger: ButtonTrigger,
    half_period_ms: u64,
    currently_down: bool,
    next_toggle_ms: u64,
}

#[derive(Debug, Clone, Copy)]
struct MacroSequenceRuntime {
    control_idx: usize,
    next_step_idx: usize,
    resume_at_ms: u64,
}

/// Real-time multi-touch HUD evaluator supporting up to 10 concurrent touches.
#[derive(Debug, Clone)]
pub struct HudRuntimeEngine {
    profile: HudLayoutProfile,
    surface: TouchSurfaceSpec,
    bindings: Vec<ActivePointerBinding>,
    /// Per-control latched toggle state (indexed by control index).
    toggle_latched: Vec<bool>,
    /// Active turbo button timers.
    turbos: Vec<TurboRuntime>,
    /// Active timed macro sequences.
    macros: Vec<MacroSequenceRuntime>,
    /// Per-slot virtual gamepad accumulator for HUD gamepad controls.
    virtual_gamepads: [GamepadState; MAX_GAMEPAD_SLOTS as usize],
    /// Count of active controls requesting gyroscope aim assist.
    gyro_aim_refcount: u16,
}

impl HudRuntimeEngine {
    pub fn new(
        profile: HudLayoutProfile,
        surface: TouchSurfaceSpec,
    ) -> Result<Self, HudValidationError> {
        profile.validate()?;
        let ctrl_count = profile.controls.len();
        let virtual_gamepads = core::array::from_fn(|i| GamepadState {
            slot_index: i as u8,
            profile_hint: 0,
            buttons: 0,
            left_trigger: 0,
            right_trigger: 0,
            left_stick_x: 0,
            left_stick_y: 0,
            right_stick_x: 0,
            right_stick_y: 0,
            report_seq: 0,
            battery_level: 255,
            flags: GamepadFlags::CONNECTED.bits(),
        });
        Ok(Self {
            profile,
            surface,
            bindings: Vec::with_capacity(MAX_HUD_TOUCHES),
            toggle_latched: vec![false; ctrl_count],
            turbos: Vec::with_capacity(MAX_HUD_TOUCHES),
            macros: Vec::with_capacity(MAX_HUD_TOUCHES),
            virtual_gamepads,
            gyro_aim_refcount: 0,
        })
    }

    #[inline]
    pub fn profile(&self) -> &HudLayoutProfile {
        &self.profile
    }

    #[inline]
    pub fn set_surface(&mut self, surface: TouchSurfaceSpec) {
        self.surface = surface;
    }

    #[inline]
    pub fn is_pointer_captured(&self, pointer_id: u32) -> bool {
        self.bindings.iter().any(|b| b.pointer_id == pointer_id)
    }

    #[inline]
    pub fn is_gyro_aim_active(&self) -> bool {
        self.gyro_aim_refcount > 0
    }

    /// Hit-tests `(x_px, y_px)` against all HUD controls, returning the highest-priority match.
    pub fn hit_test(&self, x_px: f32, y_px: f32) -> Option<usize> {
        let (nx, ny) = self.surface.px_to_norm(x_px, y_px);
        let mut best: Option<(usize, i8)> = None;

        for (idx, ctrl) in self.profile.controls.iter().enumerate() {
            let hit = match &ctrl.kind {
                HudControlKind::VirtualStick {
                    center_norm,
                    radius_norm,
                    ..
                }
                | HudControlKind::ActionButton {
                    center_norm,
                    radius_norm,
                    ..
                }
                | HudControlKind::SkillWheel {
                    center_norm,
                    radius_norm,
                    ..
                } => {
                    let dx = nx - center_norm[0];
                    let dy = ny - center_norm[1];
                    (dx * dx + dy * dy).sqrt() <= *radius_norm
                }
                HudControlKind::LookPad { region_norm, .. } => {
                    let [l, t, r, b] = *region_norm;
                    nx >= l && nx <= r && ny >= t && ny <= b
                }
            };
            if hit && best.is_none_or(|(_, prio)| ctrl.priority > prio) {
                best = Some((idx, ctrl.priority));
            }
        }
        best.map(|(idx, _)| idx)
    }

    fn emit_trigger_into(
        virtual_gamepads: &mut [GamepadState; MAX_GAMEPAD_SLOTS as usize],
        trigger: ButtonTrigger,
        pressed: bool,
        out: &mut Vec<TouchAction>,
    ) {
        match trigger {
            ButtonTrigger::Key(hid_code) => {
                out.push(TouchAction::Input(InputEvent::Key {
                    hid: HidKeyCode(hid_code),
                    pressed,
                    modifiers: 0,
                }));
            }
            ButtonTrigger::MouseButton(button) => {
                out.push(TouchAction::Input(InputEvent::MouseButton {
                    button,
                    pressed,
                }));
            }
            ButtonTrigger::GamepadButton {
                slot_index,
                button_bit,
            } => {
                if let Some(gp) = virtual_gamepads.get_mut(usize::from(slot_index)) {
                    let mut buttons = gp.buttons;
                    if pressed {
                        buttons |= button_bit;
                    } else {
                        buttons &= !button_bit;
                    }
                    gp.buttons = buttons;
                    let seq = gp.report_seq;
                    gp.report_seq = seq.wrapping_add(1);
                    out.push(TouchAction::Input(InputEvent::Gamepad(*gp)));
                }
            }
        }
    }

    fn update_gyro_ref_into(
        gyro_aim_refcount: &mut u16,
        delta: i16,
        out: &mut Vec<TouchAction>,
    ) {
        let was_active = *gyro_aim_refcount > 0;
        if delta > 0 {
            *gyro_aim_refcount = gyro_aim_refcount.saturating_add(delta as u16);
        } else if delta < 0 {
            *gyro_aim_refcount = gyro_aim_refcount.saturating_sub(delta.unsigned_abs());
        }
        let now_active = *gyro_aim_refcount > 0;
        if was_active != now_active {
            out.push(TouchAction::GyroAimActive(now_active));
        }
    }

    fn update_virtual_stick(
        &mut self,
        binding_idx: usize,
        nx: f32,
        ny: f32,
        out: &mut Vec<TouchAction>,
    ) {
        let control_idx = self.bindings[binding_idx].control_idx;
        let anchor = self.bindings[binding_idx].anchor_norm;
        let prev_bits = self.bindings[binding_idx].wasd_bits;

        let (radius, deadzone, mode) = match &self.profile.controls[control_idx].kind {
            HudControlKind::VirtualStick {
                radius_norm,
                deadzone,
                output_mode,
                ..
            } => (*radius_norm, *deadzone, *output_mode),
            _ => return,
        };

        let dx = (nx - anchor[0]) / radius.max(0.01);
        // Screen Y grows downward; invert so UP is positive.
        let dy = -(ny - anchor[1]) / radius.max(0.01);
        let mag = (dx * dx + dy * dy).sqrt();

        match mode {
            VirtualStickMode::Wasd8Way {
                up_hid,
                down_hid,
                left_hid,
                right_hid,
                sprint_outer_threshold,
                sprint_hid,
            } => {
                let mut next_bits = 0u8;
                if mag > deadzone {
                    // 8-way 45-degree sectors using atan2(dy, dx) in degrees [-180, 180].
                    let deg = dy.atan2(dx).to_degrees();
                    if (22.5..=157.5).contains(&deg) {
                        next_bits |= 0x01; // Up
                    } else if (-157.5..=-22.5).contains(&deg) {
                        next_bits |= 0x02; // Down
                    }
                    if !(-67.5..=67.5).contains(&deg) {
                        if deg.abs() > 112.5 {
                            next_bits |= 0x04; // Left
                        }
                    } else {
                        next_bits |= 0x08; // Right
                    }
                    if let (Some(th), Some(_)) = (sprint_outer_threshold, sprint_hid) {
                        if mag >= th {
                            next_bits |= 0x10; // Sprint
                        }
                    }
                }

                let keys: [(u8, Option<u8>); 5] = [
                    (0x01, Some(up_hid)),
                    (0x02, Some(down_hid)),
                    (0x04, Some(left_hid)),
                    (0x08, Some(right_hid)),
                    (0x10, sprint_hid),
                ];
                // Release cleared directions first, then press newly active ones.
                for (bit, hid_opt) in keys {
                    if let Some(code) = hid_opt {
                        if (prev_bits & bit) != 0 && (next_bits & bit) == 0 {
                            out.push(TouchAction::Input(InputEvent::Key {
                                hid: HidKeyCode(code),
                                pressed: false,
                                modifiers: 0,
                            }));
                        }
                    }
                }
                for (bit, hid_opt) in keys {
                    if let Some(code) = hid_opt {
                        if (prev_bits & bit) == 0 && (next_bits & bit) != 0 {
                            out.push(TouchAction::Input(InputEvent::Key {
                                hid: HidKeyCode(code),
                                pressed: true,
                                modifiers: 0,
                            }));
                        }
                    }
                }
                self.bindings[binding_idx].wasd_bits = next_bits;
            }
            VirtualStickMode::AnalogGamepad {
                slot_index,
                is_right_stick,
            } => {
                let (ax, ay) = if mag <= deadzone || mag <= f32::EPSILON {
                    (0i16, 0i16)
                } else {
                    let scaled = ((mag - deadzone) / (1.0 - deadzone).max(0.01)).clamp(0.0, 1.0);
                    let ux = (dx / mag) * scaled;
                    let uy = (dy / mag) * scaled;
                    (
                        (ux.clamp(-1.0, 1.0) * 32767.0).round() as i16,
                        (uy.clamp(-1.0, 1.0) * 32767.0).round() as i16,
                    )
                };
                if let Some(gp) = self.virtual_gamepads.get_mut(usize::from(slot_index)) {
                    if is_right_stick {
                        gp.right_stick_x = ax;
                        gp.right_stick_y = ay;
                    } else {
                        gp.left_stick_x = ax;
                        gp.left_stick_y = ay;
                    }
                    let seq = gp.report_seq;
                    gp.report_seq = seq.wrapping_add(1);
                    out.push(TouchAction::Input(InputEvent::Gamepad(*gp)));
                }
            }
        }
    }

    /// Processes a touch event against the HUD.
    ///
    /// Returns `true` if the HUD consumed this pointer (caller must bypass desktop pointer movement).
    pub fn process_touch(&mut self, ev: TouchPointerEvent, out: &mut Vec<TouchAction>) -> bool {
        match ev.phase {
            TouchPhase::Down => {
                if self.bindings.len() >= MAX_HUD_TOUCHES {
                    return false;
                }
                let Some(ctrl_idx) = self.hit_test(ev.x_px, ev.y_px) else {
                    return false;
                };
                let (nx, ny) = self.surface.px_to_norm(ev.x_px, ev.y_px);

                let anchor_norm = match &self.profile.controls[ctrl_idx].kind {
                    HudControlKind::VirtualStick {
                        center_norm,
                        dynamic_center,
                        ..
                    } => {
                        if *dynamic_center {
                            [nx, ny]
                        } else {
                            *center_norm
                        }
                    }
                    HudControlKind::SkillWheel { center_norm, .. } => *center_norm,
                    _ => [nx, ny],
                };

                self.bindings.push(ActivePointerBinding {
                    pointer_id: ev.pointer_id,
                    control_idx: ctrl_idx,
                    anchor_norm,
                    last_px: [ev.x_px, ev.y_px],
                    subpx_rem: [0.0, 0.0],
                    wasd_bits: 0,
                    skill_cancelled: false,
                    skill_aim_norm: [0.5, 0.5],
                });
                let bind_idx = self.bindings.len() - 1;

                let is_stick = matches!(
                    self.profile.controls[ctrl_idx].kind,
                    HudControlKind::VirtualStick { .. }
                );
                if is_stick {
                    self.update_virtual_stick(bind_idx, nx, ny, out);
                    return true;
                }

                match &self.profile.controls[ctrl_idx].kind {
                    HudControlKind::VirtualStick { .. } | HudControlKind::LookPad { .. } => {}
                    HudControlKind::ActionButton {
                        trigger,
                        behavior,
                        enables_gyro_aim,
                        ..
                    } => {
                        let trigger = *trigger;
                        let enables_gyro_aim = *enables_gyro_aim;
                        match behavior {
                            ButtonBehavior::Tap | ButtonBehavior::Hold { .. } => {
                                Self::emit_trigger_into(
                                    &mut self.virtual_gamepads,
                                    trigger,
                                    true,
                                    out,
                                );
                                if enables_gyro_aim {
                                    Self::update_gyro_ref_into(
                                        &mut self.gyro_aim_refcount,
                                        1,
                                        out,
                                    );
                                }
                            }
                            ButtonBehavior::Toggle { secondary_trigger } => {
                                let new_state = !self.toggle_latched[ctrl_idx];
                                self.toggle_latched[ctrl_idx] = new_state;
                                Self::emit_trigger_into(
                                    &mut self.virtual_gamepads,
                                    trigger,
                                    new_state,
                                    out,
                                );
                                if let Some(sec) = *secondary_trigger {
                                    Self::emit_trigger_into(
                                        &mut self.virtual_gamepads,
                                        sec,
                                        new_state,
                                        out,
                                    );
                                }
                                if enables_gyro_aim {
                                    Self::update_gyro_ref_into(
                                        &mut self.gyro_aim_refcount,
                                        if new_state { 1 } else { -1 },
                                        out,
                                    );
                                }
                            }
                            ButtonBehavior::Turbo { hz } => {
                                Self::emit_trigger_into(
                                    &mut self.virtual_gamepads,
                                    trigger,
                                    true,
                                    out,
                                );
                                let half_period_ms = (500u64 / u64::from((*hz).max(1))).max(16);
                                if self.turbos.len() < MAX_HUD_TOUCHES {
                                    self.turbos.push(TurboRuntime {
                                        control_idx: ctrl_idx,
                                        pointer_id: ev.pointer_id,
                                        trigger,
                                        half_period_ms,
                                        currently_down: true,
                                        next_toggle_ms: ev
                                            .timestamp_ms
                                            .saturating_add(half_period_ms),
                                    });
                                }
                                if enables_gyro_aim {
                                    Self::update_gyro_ref_into(
                                        &mut self.gyro_aim_refcount,
                                        1,
                                        out,
                                    );
                                }
                            }
                            ButtonBehavior::MacroChord { keys } => {
                                for &k in keys {
                                    out.push(TouchAction::Input(InputEvent::Key {
                                        hid: HidKeyCode(k),
                                        pressed: true,
                                        modifiers: 0,
                                    }));
                                }
                                if enables_gyro_aim {
                                    Self::update_gyro_ref_into(
                                        &mut self.gyro_aim_refcount,
                                        1,
                                        out,
                                    );
                                }
                            }
                            ButtonBehavior::MacroSequence { steps } => {
                                let mut runtime = MacroSequenceRuntime {
                                    control_idx: ctrl_idx,
                                    next_step_idx: 0,
                                    resume_at_ms: ev.timestamp_ms,
                                };
                                Self::advance_macro(&mut runtime, steps, ev.timestamp_ms, out);
                                if runtime.next_step_idx < steps.len()
                                    && self.macros.len() < MAX_HUD_TOUCHES
                                {
                                    self.macros.push(runtime);
                                }
                            }
                        }
                    }
                    HudControlKind::SkillWheel { skill_hid, .. } => {
                        out.push(TouchAction::Input(InputEvent::Key {
                            hid: HidKeyCode(*skill_hid),
                            pressed: true,
                            modifiers: 0,
                        }));
                    }
                }
                true
            }
            TouchPhase::Move => {
                let Some(bind_idx) = self
                    .bindings
                    .iter()
                    .position(|b| b.pointer_id == ev.pointer_id)
                else {
                    return false;
                };
                let ctrl_idx = self.bindings[bind_idx].control_idx;
                let (nx, ny) = self.surface.px_to_norm(ev.x_px, ev.y_px);
                let delta_px_x = ev.x_px - self.bindings[bind_idx].last_px[0];
                let delta_px_y = ev.y_px - self.bindings[bind_idx].last_px[1];
                self.bindings[bind_idx].last_px = [ev.x_px, ev.y_px];

                let is_stick = matches!(
                    self.profile.controls[ctrl_idx].kind,
                    HudControlKind::VirtualStick { .. }
                );
                if is_stick {
                    self.update_virtual_stick(bind_idx, nx, ny, out);
                    return true;
                }

                match &self.profile.controls[ctrl_idx].kind {
                    HudControlKind::VirtualStick { .. } => {}
                    HudControlKind::LookPad {
                        sensitivity_x,
                        sensitivity_y,
                        invert_y,
                        output_mode,
                        ..
                    } => {
                        let sensitivity_x = *sensitivity_x;
                        let sensitivity_y = *sensitivity_y;
                        let invert_y = *invert_y;
                        match *output_mode {
                            LookPadMode::FpsRelativeMouse => {
                                let sy = if invert_y {
                                    -sensitivity_y
                                } else {
                                    sensitivity_y
                                };
                                let fx = delta_px_x * sensitivity_x
                                    + self.bindings[bind_idx].subpx_rem[0];
                                let fy = delta_px_y * sy + self.bindings[bind_idx].subpx_rem[1];
                                let ix = fx.trunc();
                                let iy = fy.trunc();
                                self.bindings[bind_idx].subpx_rem = [fx - ix, fy - iy];
                                let dx = ix.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
                                let dy = iy.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
                                if dx != 0 || dy != 0 {
                                    out.push(TouchAction::Input(InputEvent::MouseMoveRel {
                                        dx,
                                        dy,
                                    }));
                                }
                            }
                            LookPadMode::GamepadRightStick {
                                slot_index,
                                max_delta_norm,
                            } => {
                                let anchor = self.bindings[bind_idx].anchor_norm;
                                let rx = ((nx - anchor[0]) / max_delta_norm * sensitivity_x)
                                    .clamp(-1.0, 1.0);
                                let mut ry = (-(ny - anchor[1]) / max_delta_norm * sensitivity_y)
                                    .clamp(-1.0, 1.0);
                                if invert_y {
                                    ry = -ry;
                                }
                                if let Some(gp) =
                                    self.virtual_gamepads.get_mut(usize::from(slot_index))
                                {
                                    gp.right_stick_x = (rx * 32767.0).round() as i16;
                                    gp.right_stick_y = (ry * 32767.0).round() as i16;
                                    let seq = gp.report_seq;
                                    gp.report_seq = seq.wrapping_add(1);
                                    out.push(TouchAction::Input(InputEvent::Gamepad(*gp)));
                                }
                            }
                        }
                    }
                    HudControlKind::ActionButton {
                        behavior:
                            ButtonBehavior::Hold {
                                allow_drag_look: true,
                                drag_sensitivity_x,
                                drag_sensitivity_y,
                            },
                        ..
                    } => {
                        let fx =
                            delta_px_x * *drag_sensitivity_x + self.bindings[bind_idx].subpx_rem[0];
                        let fy =
                            delta_px_y * *drag_sensitivity_y + self.bindings[bind_idx].subpx_rem[1];
                        let ix = fx.trunc();
                        let iy = fy.trunc();
                        self.bindings[bind_idx].subpx_rem = [fx - ix, fy - iy];
                        let dx = ix.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
                        let dy = iy.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
                        if dx != 0 || dy != 0 {
                            out.push(TouchAction::Input(InputEvent::MouseMoveRel { dx, dy }));
                        }
                    }
                    HudControlKind::ActionButton { .. } => {}
                    HudControlKind::SkillWheel {
                        center_norm,
                        radius_norm,
                        cancel_radius_norm,
                        aim_range_norm,
                        ..
                    } => {
                        let dx = nx - center_norm[0];
                        let dy = ny - center_norm[1];
                        let dist = (dx * dx + dy * dy).sqrt();
                        self.bindings[bind_idx].skill_cancelled =
                            *cancel_radius_norm > *radius_norm && dist > *cancel_radius_norm;
                        if !self.bindings[bind_idx].skill_cancelled && dist > f32::EPSILON {
                            let ratio = (dist / (*radius_norm).max(0.01)).clamp(0.0, 1.0);
                            let aim_x =
                                (0.5 + (dx / dist) * ratio * *aim_range_norm).clamp(0.0, 1.0);
                            let aim_y =
                                (0.5 + (dy / dist) * ratio * *aim_range_norm).clamp(0.0, 1.0);
                            self.bindings[bind_idx].skill_aim_norm = [aim_x, aim_y];
                            out.push(TouchAction::Input(InputEvent::MouseMoveAbs {
                                norm_x: (f64::from(aim_x) * f64::from(NORM_COORD_MAX) + 0.5).floor()
                                    as u32,
                                norm_y: (f64::from(aim_y) * f64::from(NORM_COORD_MAX) + 0.5).floor()
                                    as u32,
                            }));
                        }
                    }
                }
                true
            }
            TouchPhase::Up | TouchPhase::Cancel => {
                let Some(bind_idx) = self
                    .bindings
                    .iter()
                    .position(|b| b.pointer_id == ev.pointer_id)
                else {
                    return false;
                };
                let binding = self.bindings.remove(bind_idx);
                let cancelled = ev.phase == TouchPhase::Cancel || binding.skill_cancelled;
                self.release_binding(binding, cancelled, out);
                true
            }
        }
    }

    fn release_binding(
        &mut self,
        binding: ActivePointerBinding,
        cancelled: bool,
        out: &mut Vec<TouchAction>,
    ) {
        let ctrl_idx = binding.control_idx;
        match &self.profile.controls[ctrl_idx].kind {
            HudControlKind::VirtualStick { output_mode, .. } => match *output_mode {
                VirtualStickMode::Wasd8Way {
                    up_hid,
                    down_hid,
                    left_hid,
                    right_hid,
                    sprint_hid,
                    ..
                } => {
                    let keys: [(u8, Option<u8>); 5] = [
                        (0x01, Some(up_hid)),
                        (0x02, Some(down_hid)),
                        (0x04, Some(left_hid)),
                        (0x08, Some(right_hid)),
                        (0x10, sprint_hid),
                    ];
                    for (bit, hid_opt) in keys {
                        if let Some(code) = hid_opt {
                            if (binding.wasd_bits & bit) != 0 {
                                out.push(TouchAction::Input(InputEvent::Key {
                                    hid: HidKeyCode(code),
                                    pressed: false,
                                    modifiers: 0,
                                }));
                            }
                        }
                    }
                }
                VirtualStickMode::AnalogGamepad {
                    slot_index,
                    is_right_stick,
                } => {
                    if let Some(gp) = self.virtual_gamepads.get_mut(usize::from(slot_index)) {
                        if is_right_stick {
                            gp.right_stick_x = 0;
                            gp.right_stick_y = 0;
                        } else {
                            gp.left_stick_x = 0;
                            gp.left_stick_y = 0;
                        }
                        let seq = gp.report_seq;
                        gp.report_seq = seq.wrapping_add(1);
                        out.push(TouchAction::Input(InputEvent::Gamepad(*gp)));
                    }
                }
            },
            HudControlKind::LookPad { output_mode, .. } => {
                if let LookPadMode::GamepadRightStick { slot_index, .. } = *output_mode {
                    if let Some(gp) = self.virtual_gamepads.get_mut(usize::from(slot_index)) {
                        gp.right_stick_x = 0;
                        gp.right_stick_y = 0;
                        let seq = gp.report_seq;
                        gp.report_seq = seq.wrapping_add(1);
                        out.push(TouchAction::Input(InputEvent::Gamepad(*gp)));
                    }
                }
            }
            HudControlKind::ActionButton {
                trigger,
                behavior,
                enables_gyro_aim,
                ..
            } => {
                let trigger = *trigger;
                let enables_gyro_aim = *enables_gyro_aim;
                match behavior {
                    ButtonBehavior::Tap | ButtonBehavior::Hold { .. } => {
                        Self::emit_trigger_into(&mut self.virtual_gamepads, trigger, false, out);
                        if enables_gyro_aim {
                            Self::update_gyro_ref_into(&mut self.gyro_aim_refcount, -1, out);
                        }
                    }
                    ButtonBehavior::Toggle { .. } => {
                        // Toggle stays latched until next press.
                    }
                    ButtonBehavior::Turbo { .. } => {
                        let mut was_down = false;
                        self.turbos.retain(|t| {
                            if t.pointer_id == binding.pointer_id && t.control_idx == ctrl_idx {
                                was_down = t.currently_down;
                                false
                            } else {
                                true
                            }
                        });
                        if was_down {
                            Self::emit_trigger_into(
                                &mut self.virtual_gamepads,
                                trigger,
                                false,
                                out,
                            );
                        }
                        if enables_gyro_aim {
                            Self::update_gyro_ref_into(&mut self.gyro_aim_refcount, -1, out);
                        }
                    }
                    ButtonBehavior::MacroChord { keys } => {
                        for &k in keys.iter().rev() {
                            out.push(TouchAction::Input(InputEvent::Key {
                                hid: HidKeyCode(k),
                                pressed: false,
                                modifiers: 0,
                            }));
                        }
                        if enables_gyro_aim {
                            Self::update_gyro_ref_into(&mut self.gyro_aim_refcount, -1, out);
                        }
                    }
                    ButtonBehavior::MacroSequence { .. } => {}
                }
            }
            HudControlKind::SkillWheel {
                skill_hid,
                confirm_mouse_button,
                cancel_mouse_button,
                ..
            } => {
                if cancelled {
                    if let Some(btn) = *cancel_mouse_button {
                        out.push(TouchAction::Input(InputEvent::MouseButton {
                            button: btn,
                            pressed: true,
                        }));
                        out.push(TouchAction::Input(InputEvent::MouseButton {
                            button: btn,
                            pressed: false,
                        }));
                    }
                } else {
                    let [aim_x, aim_y] = binding.skill_aim_norm;
                    out.push(TouchAction::Input(InputEvent::MouseMoveAbs {
                        norm_x: (f64::from(aim_x) * f64::from(NORM_COORD_MAX) + 0.5).floor() as u32,
                        norm_y: (f64::from(aim_y) * f64::from(NORM_COORD_MAX) + 0.5).floor() as u32,
                    }));
                    if let Some(btn) = *confirm_mouse_button {
                        out.push(TouchAction::Input(InputEvent::MouseButton {
                            button: btn,
                            pressed: true,
                        }));
                        out.push(TouchAction::Input(InputEvent::MouseButton {
                            button: btn,
                            pressed: false,
                        }));
                    }
                }
                out.push(TouchAction::Input(InputEvent::Key {
                    hid: HidKeyCode(*skill_hid),
                    pressed: false,
                    modifiers: 0,
                }));
            }
        }
    }

    fn advance_macro(
        runtime: &mut MacroSequenceRuntime,
        steps: &[MacroStep],
        now_ms: u64,
        out: &mut Vec<TouchAction>,
    ) {
        while runtime.next_step_idx < steps.len() && now_ms >= runtime.resume_at_ms {
            let step = steps[runtime.next_step_idx];
            runtime.next_step_idx += 1;
            match step {
                MacroStep::KeyDown(code) => {
                    out.push(TouchAction::Input(InputEvent::Key {
                        hid: HidKeyCode(code),
                        pressed: true,
                        modifiers: 0,
                    }));
                }
                MacroStep::KeyUp(code) => {
                    out.push(TouchAction::Input(InputEvent::Key {
                        hid: HidKeyCode(code),
                        pressed: false,
                        modifiers: 0,
                    }));
                }
                MacroStep::MouseDown(btn) => {
                    out.push(TouchAction::Input(InputEvent::MouseButton {
                        button: btn,
                        pressed: true,
                    }));
                }
                MacroStep::MouseUp(btn) => {
                    out.push(TouchAction::Input(InputEvent::MouseButton {
                        button: btn,
                        pressed: false,
                    }));
                }
                MacroStep::DelayMs(ms) => {
                    runtime.resume_at_ms = now_ms.saturating_add(u64::from(ms));
                    break;
                }
            }
        }
    }

    /// Advances active turbo repeaters and timed macro sequences at `now_ms` with zero heap allocation.
    pub fn tick(&mut self, now_ms: u64, out: &mut Vec<TouchAction>) {
        for turbo in &mut self.turbos {
            if now_ms >= turbo.next_toggle_ms {
                turbo.currently_down = !turbo.currently_down;
                turbo.next_toggle_ms = now_ms.saturating_add(turbo.half_period_ms);
                Self::emit_trigger_into(
                    &mut self.virtual_gamepads,
                    turbo.trigger,
                    turbo.currently_down,
                    out,
                );
            }
        }

        for mac in &mut self.macros {
            if let HudControlKind::ActionButton {
                behavior: ButtonBehavior::MacroSequence { steps },
                ..
            } = &self.profile.controls[mac.control_idx].kind
            {
                Self::advance_macro(mac, steps, now_ms, out);
            }
        }
        let controls = &self.profile.controls;
        self.macros.retain(|m| {
            matches!(
                &controls[m.control_idx].kind,
                HudControlKind::ActionButton {
                    behavior: ButtonBehavior::MacroSequence { steps },
                    ..
                } if m.next_step_idx < steps.len()
            )
        });
    }

    /// Releases all active touches, toggled buttons, turbo repeaters, and virtual sticks
    /// (called on focus loss / session disconnect to guarantee zero stuck inputs).
    pub fn release_all(&mut self, out: &mut Vec<TouchAction>) {
        while let Some(binding) = self.bindings.pop() {
            self.release_binding(binding, true, out);
        }
        for idx in 0..self.toggle_latched.len() {
            if self.toggle_latched[idx] {
                self.toggle_latched[idx] = false;
                if let HudControlKind::ActionButton {
                    trigger,
                    behavior: ButtonBehavior::Toggle { secondary_trigger },
                    ..
                } = &self.profile.controls[idx].kind
                {
                    let trig = *trigger;
                    let sec = *secondary_trigger;
                    Self::emit_trigger_into(&mut self.virtual_gamepads, trig, false, out);
                    if let Some(s) = sec {
                        Self::emit_trigger_into(&mut self.virtual_gamepads, s, false, out);
                    }
                }
            }
        }
        self.turbos.clear();
        self.macros.clear();
        if self.gyro_aim_refcount > 0 {
            self.gyro_aim_refcount = 0;
            out.push(TouchAction::GyroAimActive(false));
        }
    }
}

// ============================================================================
// 3. Android Dual-Mode Touch Arbitrator (DirectTouch & TrackpadPointer)
// ============================================================================

/// Selects how two-finger parallel motion behaves in `TrackpadPointer` mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrackpadTwoFingerMode {
    /// Two-finger parallel slide emits vertical/horizontal `MouseWheel` scroll (doc `03` §3.4).
    #[default]
    Scroll,
    /// Two-finger parallel slide holds Left mouse button and drags pointer (`2-finger drag`).
    Drag,
}

/// Configurable thresholds for `TouchArbitrator` (defaults aligned with doc `03` §3.4).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TouchArbitratorConfig {
    pub touch_slop_dp: f32,
    pub tap_max_ms: u64,
    pub double_tap_window_ms: u64,
    pub long_press_ms: u64,
    pub two_finger_tap_max_ms: u64,
    pub two_finger_tap_max_move_dp: f32,
    pub pinch_threshold_dp: f32,
    /// Right-edge scroll strip width in `[0.0, 0.25]` for `TrackpadPointer` edge scroll.
    pub edge_scroll_margin_norm: f32,
    pub trackpad_base_sensitivity: f32,
    pub trackpad_accel_factor: f32,
    pub trackpad_max_accel: f32,
    pub trackpad_two_finger_mode: TrackpadTwoFingerMode,
}

impl Default for TouchArbitratorConfig {
    fn default() -> Self {
        Self {
            touch_slop_dp: 12.0,
            tap_max_ms: 200,
            double_tap_window_ms: 220,
            long_press_ms: 400,
            two_finger_tap_max_ms: 250,
            two_finger_tap_max_move_dp: 16.0,
            pinch_threshold_dp: 24.0,
            edge_scroll_margin_norm: 0.06,
            trackpad_base_sensitivity: 1.0,
            trackpad_accel_factor: 1.8,
            trackpad_max_accel: 3.0,
            trackpad_two_finger_mode: TrackpadTwoFingerMode::Scroll,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct DesktopFinger {
    pointer_id: u32,
    down_x: f32,
    down_y: f32,
    last_x: f32,
    last_y: f32,
    down_ms: u64,
    last_ms: u64,
    max_move_px: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GestureState {
    Idle,
    SinglePending,
    TrackpadMove,
    EdgeScroll,
    DirectDrag,
    LongPressRight,
    TapUpWaitDouble { up_ms: u64, x_px_bits: u32, y_px_bits: u32 },
    DoubleTapDrag,
    MultiPending {
        start_ms: u64,
        init_dist_bits: u32,
        last_dist_bits: u32,
        tap_disqualified: bool,
    },
    TwoFingerScroll,
    TwoFingerDrag,
    PinchZoom { last_dist_bits: u32 },
}

/// Dual-mode Android touch interaction arbitrator with HUD hit-test priority (doc `03` §3.4).
#[derive(Debug, Clone)]
pub struct TouchArbitrator {
    mode: TouchInteractionMode,
    surface: TouchSurfaceSpec,
    config: TouchArbitratorConfig,
    state: GestureState,
    fingers: Vec<DesktopFinger>,
    hud_pointers: Vec<u32>,
    subpx_rem: [f32; 2],
    scroll_rem_px: f32,
    viewport_zoom: f32,
}

impl TouchArbitrator {
    pub fn new(
        mode: TouchInteractionMode,
        surface: TouchSurfaceSpec,
        config: TouchArbitratorConfig,
    ) -> Self {
        Self {
            mode,
            surface,
            config,
            state: GestureState::Idle,
            fingers: Vec::with_capacity(MAX_HUD_TOUCHES),
            hud_pointers: Vec::with_capacity(MAX_HUD_TOUCHES),
            subpx_rem: [0.0, 0.0],
            scroll_rem_px: 0.0,
            viewport_zoom: 1.0,
        }
    }

    #[inline]
    pub const fn mode(&self) -> TouchInteractionMode {
        self.mode
    }

    #[inline]
    pub fn set_mode(&mut self, mode: TouchInteractionMode) {
        self.mode = mode;
    }

    #[inline]
    pub fn set_config(&mut self, config: TouchArbitratorConfig) {
        self.config = config;
    }

    #[inline]
    pub const fn viewport_zoom(&self) -> f32 {
        self.viewport_zoom
    }

    #[inline]
    pub fn is_hud_captured(&self, pointer_id: u32) -> bool {
        self.hud_pointers.contains(&pointer_id)
    }

    /// Processes a touch event with HUD hit-test priority.
    ///
    /// Touches landing on an active `HudRuntimeEngine` control are claimed exclusively by the HUD
    /// and never leak into desktop pointer movement.
    pub fn process_touch_with_hud(
        &mut self,
        ev: TouchPointerEvent,
        hud: Option<&mut HudRuntimeEngine>,
        out: &mut Vec<TouchAction>,
    ) {
        if let Some(hud_engine) = hud {
            if self.hud_pointers.contains(&ev.pointer_id) {
                hud_engine.process_touch(ev, out);
                if matches!(ev.phase, TouchPhase::Up | TouchPhase::Cancel) {
                    self.hud_pointers.retain(|&id| id != ev.pointer_id);
                }
                return;
            }
            if ev.phase == TouchPhase::Down && hud_engine.process_touch(ev, out) {
                self.hud_pointers.push(ev.pointer_id);
                return;
            }
        }

        self.process_desktop_touch(ev, out);
    }

    /// Processes a pure desktop touch event (no HUD overlay attached).
    #[inline]
    pub fn process_touch(&mut self, ev: TouchPointerEvent, out: &mut Vec<TouchAction>) {
        self.process_touch_with_hud(ev, None, out);
    }

    /// Advances time-based gestures (400 ms long-press right-click, 220 ms single-tap commit)
    /// as well as optional HUD turbo/macro timers.
    pub fn tick_with_hud(
        &mut self,
        now_ms: u64,
        hud: Option<&mut HudRuntimeEngine>,
        out: &mut Vec<TouchAction>,
    ) {
        if let Some(hud_engine) = hud {
            hud_engine.tick(now_ms, out);
        }

        match self.state {
            GestureState::SinglePending => {
                if let Some(f) = self.fingers.first() {
                    let slop_px = self.surface.dp_to_px(self.config.touch_slop_dp);
                    if f.max_move_px <= slop_px
                        && now_ms.saturating_sub(f.down_ms) >= self.config.long_press_ms
                    {
                        self.state = GestureState::LongPressRight;
                        if self.mode == TouchInteractionMode::DirectTouch {
                            let (norm_x, norm_y) = self.surface.px_to_norm_u32(f.last_x, f.last_y);
                            out.push(TouchAction::Input(InputEvent::MouseMoveAbs {
                                norm_x,
                                norm_y,
                            }));
                        }
                        out.push(TouchAction::Input(InputEvent::MouseButton {
                            button: MOUSE_BTN_RIGHT,
                            pressed: true,
                        }));
                    }
                }
            }
            GestureState::TapUpWaitDouble {
                up_ms,
                x_px_bits,
                y_px_bits,
            } if now_ms.saturating_sub(up_ms) >= self.config.double_tap_window_ms => {
                let x_px = f32::from_bits(x_px_bits);
                let y_px = f32::from_bits(y_px_bits);
                self.emit_left_click(x_px, y_px, out);
                self.state = GestureState::Idle;
            }
            _ => {}
        }
    }

    #[inline]
    pub fn tick(&mut self, now_ms: u64, out: &mut Vec<TouchAction>) {
        self.tick_with_hud(now_ms, None, out);
    }

    fn emit_left_click(&self, x_px: f32, y_px: f32, out: &mut Vec<TouchAction>) {
        if self.mode == TouchInteractionMode::DirectTouch {
            let (norm_x, norm_y) = self.surface.px_to_norm_u32(x_px, y_px);
            out.push(TouchAction::Input(InputEvent::MouseMoveAbs {
                norm_x,
                norm_y,
            }));
        }
        out.push(TouchAction::Input(InputEvent::MouseButton {
            button: MOUSE_BTN_LEFT,
            pressed: true,
        }));
        out.push(TouchAction::Input(InputEvent::MouseButton {
            button: MOUSE_BTN_LEFT,
            pressed: false,
        }));
    }

    fn emit_trackpad_delta(
        &mut self,
        dx_px: f32,
        dy_px: f32,
        dt_ms: u64,
        out: &mut Vec<TouchAction>,
    ) {
        let dist_dp = (dx_px * dx_px + dy_px * dy_px).sqrt() / self.surface.dpi_density;
        let speed_dp_per_ms = dist_dp / (dt_ms.max(1) as f32);
        let gain = (self.config.trackpad_base_sensitivity
            * (1.0 + self.config.trackpad_accel_factor * speed_dp_per_ms))
            .clamp(
                self.config.trackpad_base_sensitivity,
                self.config.trackpad_base_sensitivity * self.config.trackpad_max_accel,
            );

        let fx = (dx_px / self.surface.dpi_density) * gain + self.subpx_rem[0];
        let fy = (dy_px / self.surface.dpi_density) * gain + self.subpx_rem[1];
        let ix = fx.trunc();
        let iy = fy.trunc();
        self.subpx_rem = [fx - ix, fy - iy];
        let dx = ix.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
        let dy = iy.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
        if dx != 0 || dy != 0 {
            out.push(TouchAction::Input(InputEvent::MouseMoveRel { dx, dy }));
        }
    }

    fn emit_vertical_scroll(&mut self, dy_px: f32, out: &mut Vec<TouchAction>) {
        self.scroll_rem_px += dy_px;
        let step_px = self.surface.dp_to_px(8.0).max(1.0);
        let ticks = (self.scroll_rem_px / step_px).trunc();
        if ticks != 0.0 {
            self.scroll_rem_px -= ticks * step_px;
            // Natural scroll: moving fingers down scrolls content down (+delta_y * 30).
            let delta_y = (ticks * 30.0).clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
            if delta_y != 0 {
                out.push(TouchAction::Input(InputEvent::MouseWheel {
                    delta_x: 0,
                    delta_y,
                }));
            }
        }
    }

    fn finger_distance(&self) -> f32 {
        if self.fingers.len() < 2 {
            return 0.0;
        }
        let dx = self.fingers[0].last_x - self.fingers[1].last_x;
        let dy = self.fingers[0].last_y - self.fingers[1].last_y;
        (dx * dx + dy * dy).sqrt()
    }

    fn process_desktop_touch(&mut self, ev: TouchPointerEvent, out: &mut Vec<TouchAction>) {
        let slop_px = self.surface.dp_to_px(self.config.touch_slop_dp);

        match ev.phase {
            TouchPhase::Down => {
                let finger = DesktopFinger {
                    pointer_id: ev.pointer_id,
                    down_x: ev.x_px,
                    down_y: ev.y_px,
                    last_x: ev.x_px,
                    last_y: ev.y_px,
                    down_ms: ev.timestamp_ms,
                    last_ms: ev.timestamp_ms,
                    max_move_px: 0.0,
                };
                self.fingers.push(finger);

                if self.fingers.len() == 1 {
                    if let GestureState::TapUpWaitDouble { up_ms, .. } = self.state {
                        if self.mode == TouchInteractionMode::TrackpadPointer
                            && ev.timestamp_ms.saturating_sub(up_ms)
                                <= self.config.double_tap_window_ms
                        {
                            self.state = GestureState::DoubleTapDrag;
                            out.push(TouchAction::Input(InputEvent::MouseButton {
                                button: MOUSE_BTN_LEFT,
                                pressed: true,
                            }));
                            return;
                        }
                    }
                    self.state = GestureState::SinglePending;
                    self.subpx_rem = [0.0, 0.0];
                    self.scroll_rem_px = 0.0;
                } else if self.fingers.len() == 2 {
                    // Release any in-progress single-finger button before entering multi-touch.
                    if matches!(
                        self.state,
                        GestureState::DirectDrag | GestureState::DoubleTapDrag
                    ) {
                        out.push(TouchAction::Input(InputEvent::MouseButton {
                            button: MOUSE_BTN_LEFT,
                            pressed: false,
                        }));
                    } else if self.state == GestureState::LongPressRight {
                        out.push(TouchAction::Input(InputEvent::MouseButton {
                            button: MOUSE_BTN_RIGHT,
                            pressed: false,
                        }));
                    }
                    let dist = self.finger_distance();
                    self.state = GestureState::MultiPending {
                        start_ms: ev.timestamp_ms,
                        init_dist_bits: dist.to_bits(),
                        last_dist_bits: dist.to_bits(),
                        tap_disqualified: false,
                    };
                }
            }
            TouchPhase::Move => {
                let Some(idx) = self
                    .fingers
                    .iter()
                    .position(|f| f.pointer_id == ev.pointer_id)
                else {
                    return;
                };
                let prev_x = self.fingers[idx].last_x;
                let prev_y = self.fingers[idx].last_y;
                let prev_ms = self.fingers[idx].last_ms;
                let dx_px = ev.x_px - prev_x;
                let dy_px = ev.y_px - prev_y;
                let dt_ms = ev.timestamp_ms.saturating_sub(prev_ms);

                self.fingers[idx].last_x = ev.x_px;
                self.fingers[idx].last_y = ev.y_px;
                self.fingers[idx].last_ms = ev.timestamp_ms;

                let dist_from_down = ((ev.x_px - self.fingers[idx].down_x).powi(2)
                    + (ev.y_px - self.fingers[idx].down_y).powi(2))
                .sqrt();
                if dist_from_down > self.fingers[idx].max_move_px {
                    self.fingers[idx].max_move_px = dist_from_down;
                }

                match self.state {
                    GestureState::SinglePending => {
                        if dist_from_down > slop_px {
                            match self.mode {
                                TouchInteractionMode::TrackpadPointer => {
                                    let (down_nx, _) = self.surface.px_to_norm(
                                        self.fingers[idx].down_x,
                                        self.fingers[idx].down_y,
                                    );
                                    if down_nx >= 1.0 - self.config.edge_scroll_margin_norm {
                                        self.state = GestureState::EdgeScroll;
                                        self.emit_vertical_scroll(dy_px, out);
                                    } else {
                                        self.state = GestureState::TrackpadMove;
                                        self.emit_trackpad_delta(dx_px, dy_px, dt_ms, out);
                                    }
                                }
                                TouchInteractionMode::DirectTouch => {
                                    self.state = GestureState::DirectDrag;
                                    let (norm_x, norm_y) = self.surface.px_to_norm_u32(
                                        self.fingers[idx].down_x,
                                        self.fingers[idx].down_y,
                                    );
                                    out.push(TouchAction::Input(InputEvent::MouseMoveAbs {
                                        norm_x,
                                        norm_y,
                                    }));
                                    out.push(TouchAction::Input(InputEvent::MouseButton {
                                        button: MOUSE_BTN_LEFT,
                                        pressed: true,
                                    }));
                                    let (cur_nx, cur_ny) =
                                        self.surface.px_to_norm_u32(ev.x_px, ev.y_px);
                                    out.push(TouchAction::Input(InputEvent::MouseMoveAbs {
                                        norm_x: cur_nx,
                                        norm_y: cur_ny,
                                    }));
                                }
                            }
                        }
                    }
                    GestureState::TrackpadMove | GestureState::DoubleTapDrag => {
                        self.emit_trackpad_delta(dx_px, dy_px, dt_ms, out);
                    }
                    GestureState::EdgeScroll => {
                        self.emit_vertical_scroll(dy_px, out);
                    }
                    GestureState::DirectDrag => {
                        let (norm_x, norm_y) = self.surface.px_to_norm_u32(ev.x_px, ev.y_px);
                        out.push(TouchAction::Input(InputEvent::MouseMoveAbs {
                            norm_x,
                            norm_y,
                        }));
                    }
                    GestureState::MultiPending {
                        start_ms,
                        init_dist_bits,
                        tap_disqualified,
                        ..
                    } => {
                        let init_dist = f32::from_bits(init_dist_bits);
                        let cur_dist = self.finger_distance();
                        let pinch_delta_px = (cur_dist - init_dist).abs();
                        let pinch_thresh_px = self.surface.dp_to_px(self.config.pinch_threshold_dp);
                        let max_tap_move = self
                            .surface
                            .dp_to_px(self.config.two_finger_tap_max_move_dp);
                        let disqualified =
                            tap_disqualified || self.fingers.iter().any(|f| f.max_move_px >= max_tap_move);
                        self.state = GestureState::MultiPending {
                            start_ms,
                            init_dist_bits,
                            last_dist_bits: cur_dist.to_bits(),
                            tap_disqualified: disqualified,
                        };

                        if self.mode == TouchInteractionMode::DirectTouch
                            && pinch_delta_px > pinch_thresh_px
                        {
                            self.state = GestureState::PinchZoom {
                                last_dist_bits: cur_dist.to_bits(),
                            };
                            self.apply_pinch_zoom(init_dist, cur_dist, out);
                        } else if self.fingers.iter().any(|f| f.max_move_px > slop_px) {
                            let inv_n = 1.0 / (self.fingers.len().max(1) as f32);
                            match (self.mode, self.config.trackpad_two_finger_mode) {
                                (
                                    TouchInteractionMode::TrackpadPointer,
                                    TrackpadTwoFingerMode::Drag,
                                ) => {
                                    self.state = GestureState::TwoFingerDrag;
                                    out.push(TouchAction::Input(InputEvent::MouseButton {
                                        button: MOUSE_BTN_LEFT,
                                        pressed: true,
                                    }));
                                    self.emit_trackpad_delta(dx_px * inv_n, dy_px * inv_n, dt_ms, out);
                                }
                                _ => {
                                    self.state = GestureState::TwoFingerScroll;
                                    self.emit_vertical_scroll(dy_px * inv_n, out);
                                }
                            }
                        }
                    }
                    GestureState::PinchZoom { last_dist_bits } => {
                        let prev_dist = f32::from_bits(last_dist_bits);
                        let cur_dist = self.finger_distance();
                        self.state = GestureState::PinchZoom {
                            last_dist_bits: cur_dist.to_bits(),
                        };
                        self.apply_pinch_zoom(prev_dist, cur_dist, out);
                    }
                    GestureState::TwoFingerScroll => {
                        let inv_n = 1.0 / (self.fingers.len().max(1) as f32);
                        self.emit_vertical_scroll(dy_px * inv_n, out);
                    }
                    GestureState::TwoFingerDrag => {
                        let inv_n = 1.0 / (self.fingers.len().max(1) as f32);
                        self.emit_trackpad_delta(dx_px * inv_n, dy_px * inv_n, dt_ms, out);
                    }
                    _ => {}
                }
            }
            TouchPhase::Up | TouchPhase::Cancel => {
                let Some(idx) = self
                    .fingers
                    .iter()
                    .position(|f| f.pointer_id == ev.pointer_id)
                else {
                    return;
                };
                let finger = self.fingers.remove(idx);

                if ev.phase == TouchPhase::Cancel {
                    self.release_active_buttons(out);
                    if self.fingers.is_empty() {
                        self.state = GestureState::Idle;
                    }
                    return;
                }

                match self.state {
                    GestureState::SinglePending => {
                        let duration = ev.timestamp_ms.saturating_sub(finger.down_ms);
                        if finger.max_move_px <= slop_px && duration < self.config.tap_max_ms {
                            match self.mode {
                                TouchInteractionMode::DirectTouch => {
                                    // Direct touch commits tap click immediately with zero delay.
                                    self.emit_left_click(ev.x_px, ev.y_px, out);
                                    self.state = GestureState::Idle;
                                }
                                TouchInteractionMode::TrackpadPointer => {
                                    // Wait up to 220ms for double-tap-drag before committing click.
                                    self.state = GestureState::TapUpWaitDouble {
                                        up_ms: ev.timestamp_ms,
                                        x_px_bits: ev.x_px.to_bits(),
                                        y_px_bits: ev.y_px.to_bits(),
                                    };
                                }
                            }
                        } else {
                            self.state = GestureState::Idle;
                        }
                    }
                    GestureState::DirectDrag | GestureState::DoubleTapDrag => {
                        out.push(TouchAction::Input(InputEvent::MouseButton {
                            button: MOUSE_BTN_LEFT,
                            pressed: false,
                        }));
                        self.state = GestureState::Idle;
                    }
                    GestureState::LongPressRight => {
                        out.push(TouchAction::Input(InputEvent::MouseButton {
                            button: MOUSE_BTN_RIGHT,
                            pressed: false,
                        }));
                        self.state = GestureState::Idle;
                    }
                    GestureState::MultiPending {
                        start_ms,
                        init_dist_bits,
                        last_dist_bits,
                        tap_disqualified,
                    } => {
                        let max_move = self
                            .surface
                            .dp_to_px(self.config.two_finger_tap_max_move_dp);
                        let disqualified = tap_disqualified || finger.max_move_px >= max_move;
                        if self.fingers.is_empty() {
                            if !disqualified
                                && ev.timestamp_ms.saturating_sub(start_ms)
                                    <= self.config.two_finger_tap_max_ms
                            {
                                out.push(TouchAction::Input(InputEvent::MouseButton {
                                    button: MOUSE_BTN_RIGHT,
                                    pressed: true,
                                }));
                                out.push(TouchAction::Input(InputEvent::MouseButton {
                                    button: MOUSE_BTN_RIGHT,
                                    pressed: false,
                                }));
                            }
                            self.state = GestureState::Idle;
                        } else {
                            self.state = GestureState::MultiPending {
                                start_ms,
                                init_dist_bits,
                                last_dist_bits,
                                tap_disqualified: disqualified,
                            };
                        }
                    }
                    GestureState::TwoFingerDrag => {
                        if self.fingers.is_empty() {
                            out.push(TouchAction::Input(InputEvent::MouseButton {
                                button: MOUSE_BTN_LEFT,
                                pressed: false,
                            }));
                            self.state = GestureState::Idle;
                        }
                    }
                    GestureState::TrackpadMove
                    | GestureState::EdgeScroll
                    | GestureState::TwoFingerScroll
                    | GestureState::PinchZoom { .. } => {
                        if self.fingers.is_empty() {
                            self.state = GestureState::Idle;
                        }
                    }
                    GestureState::Idle | GestureState::TapUpWaitDouble { .. } => {}
                }
            }
        }
    }

    fn apply_pinch_zoom(&mut self, prev_dist: f32, cur_dist: f32, out: &mut Vec<TouchAction>) {
        if prev_dist <= 1.0 || cur_dist <= 1.0 || self.fingers.len() < 2 {
            return;
        }
        let ratio = cur_dist / prev_dist;
        self.viewport_zoom = (self.viewport_zoom * ratio).clamp(1.0, 4.0);
        let mid_x = (self.fingers[0].last_x + self.fingers[1].last_x) * 0.5;
        let mid_y = (self.fingers[0].last_y + self.fingers[1].last_y) * 0.5;
        let (focus_x_norm, focus_y_norm) = self.surface.px_to_norm(mid_x, mid_y);
        out.push(TouchAction::ViewportZoom {
            scale_factor: self.viewport_zoom,
            focus_x_norm,
            focus_y_norm,
        });
    }

    fn release_active_buttons(&self, out: &mut Vec<TouchAction>) {
        match self.state {
            GestureState::DirectDrag
            | GestureState::DoubleTapDrag
            | GestureState::TwoFingerDrag => {
                out.push(TouchAction::Input(InputEvent::MouseButton {
                    button: MOUSE_BTN_LEFT,
                    pressed: false,
                }));
            }
            GestureState::LongPressRight => {
                out.push(TouchAction::Input(InputEvent::MouseButton {
                    button: MOUSE_BTN_RIGHT,
                    pressed: false,
                }));
            }
            _ => {}
        }
    }
}
