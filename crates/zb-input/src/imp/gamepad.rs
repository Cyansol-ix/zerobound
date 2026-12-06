//! 4-Slot Physical/Virtual Gamepad Normalization, Radial Deadzone, Response Curves,
//! Out-of-Order Rejection, Rate Throttling, and Bidirectional Rumble Routing.
//!
//! Aligns with technical specification `03` §3.1 and §3.3.
//! Zero heap allocations on all hot-path normalization, throttling, and wire codecs.

use crate::contract::{GamepadRumbleEvent, GamepadState, MAX_GAMEPAD_SLOTS};
use crate::imp::redundancy::seq_is_newer;
use bitflags::bitflags;
use thiserror::Error;

/// Default radial deadzone in raw `i16` stick units (`8%` of `32767` = `2621`, doc `03` §3.1).
pub const DEFAULT_GAMEPAD_DEADZONE_RAW: u16 = 2621;

/// Default radial deadzone in normalized `[0.0, 1.0]` space (`2621 / 32767 ≈ 0.08`).
pub const DEFAULT_GAMEPAD_DEADZONE_NORM: f32 = 2621.0 / 32767.0;

/// Default outer anti-clipping threshold (`98%`, doc `03` §3.1).
pub const DEFAULT_GAMEPAD_OUTER_ANTI_CLIP_NORM: f32 = 0.98;

/// Active report interval for `120 Hz` mode (`8_333 us`).
pub const GAMEPAD_INTERVAL_120HZ_US: u64 = 8_333;

/// Active report interval for `250 Hz` competitive mode (`4_000 us`).
pub const GAMEPAD_INTERVAL_250HZ_US: u64 = 4_000;

/// Idle keepalive interval when gamepad state is unchanged (`10 Hz` = `100_000 us`, doc `03` §3.1).
pub const GAMEPAD_IDLE_KEEPALIVE_US: u64 = 100_000;

/// Channel `0x03` message type tag for `GamepadState` (`0x04`, doc `03` §1.3).
pub const MSG_TYPE_GAMEPAD_STATE: u8 = 0x04;

/// Channel `0x03` message type tag for `GamepadRumble` (`0x05`, doc `03` §1.3).
pub const MSG_TYPE_GAMEPAD_RUMBLE: u8 = 0x05;

/// Fixed wire size of `GamepadState` (`24` bytes, exact match to packed struct).
pub const GAMEPAD_STATE_WIRE_BYTES: usize = core::mem::size_of::<GamepadState>();

/// Fixed wire size of a `0x03` `0x05` `GamepadRumbleEvent` frame (`1 + 1 + 2 + 2 = 6` bytes).
pub const GAMEPAD_RUMBLE_WIRE_BYTES: usize = 6;

/// Minimum interval (us) between non-zero rumble updates (`16 ms`, doc `03` §3.3.2).
pub const GAMEPAD_RUMBLE_THROTTLE_US: u64 = 16_000;

bitflags! {
    /// Standardized 32-bit gamepad button bitmask (doc `03` §3.1).
    #[repr(transparent)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct GamepadButtons: u32 {
        const DPAD_UP        = 1 << 0;
        const DPAD_DOWN      = 1 << 1;
        const DPAD_LEFT      = 1 << 2;
        const DPAD_RIGHT     = 1 << 3;
        const START          = 1 << 4;
        const BACK           = 1 << 5;
        const LEFT_THUMB     = 1 << 6;  // L3
        const RIGHT_THUMB    = 1 << 7;  // R3
        const LEFT_SHOULDER  = 1 << 8;  // LB / L1
        const RIGHT_SHOULDER = 1 << 9;  // RB / R1
        const GUIDE          = 1 << 10; // Home / Xbox / PS
        const A              = 1 << 12; // Cross
        const B              = 1 << 13; // Circle
        const X              = 1 << 14; // Square
        const Y              = 1 << 15; // Triangle
    }
}

bitflags! {
    /// Status bitflags carried in `GamepadState::flags`.
    #[repr(transparent)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct GamepadFlags: u8 {
        const CONNECTED     = 0x01;
        const GYRO_ATTACHED = 0x02;
    }
}

/// Controller profile hint carried in `GamepadState::profile_hint`.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GamepadProfileHint {
    #[default]
    Xbox360 = 0,
    DualSense = 1,
    SwitchPro = 2,
}

/// Analog thumbstick response curve (doc `03` §3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StickResponseCurve {
    /// `f(t) = t` (1:1 linear passthrough).
    #[default]
    Linear,
    /// `f(t) = sqrt(t)` (fast initial ramp-up for agile movement).
    Aggressive,
    /// `f(t) = t^2` (fine precision around center for aiming).
    Precision,
}

/// Per-stick deadzone, outer anti-clipping, and curve configuration.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StickCurveConfig {
    /// Inner radial deadzone in `[0.0, 0.9)` (default `8%` = `2621 / 32767`).
    pub deadzone_norm: f32,
    /// Outer anti-clipping saturation threshold in `(deadzone_norm, 1.0]` (default `0.98`).
    pub outer_anti_clip_norm: f32,
    pub curve: StickResponseCurve,
}

impl Default for StickCurveConfig {
    fn default() -> Self {
        Self {
            deadzone_norm: DEFAULT_GAMEPAD_DEADZONE_NORM,
            outer_anti_clip_norm: DEFAULT_GAMEPAD_OUTER_ANTI_CLIP_NORM,
            curve: StickResponseCurve::Linear,
        }
    }
}

/// Active gamepad reporting cadence (`120 Hz` or `250 Hz`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GamepadReportRate {
    #[default]
    Hz120,
    Hz250,
}

impl GamepadReportRate {
    #[inline]
    pub const fn interval_us(self) -> u64 {
        match self {
            Self::Hz120 => GAMEPAD_INTERVAL_120HZ_US,
            Self::Hz250 => GAMEPAD_INTERVAL_250HZ_US,
        }
    }
}

/// Per-slot configuration inside `GamepadNormalizer`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GamepadSlotConfig {
    pub left_stick: StickCurveConfig,
    pub right_stick: StickCurveConfig,
    /// Inverts raw Y axes (`-y` -> XInput up-positive), required for Android `MotionEvent.AXIS_Y`.
    pub invert_y_axis: bool,
    /// Swaps Nintendo Switch `A <-> B` and `X <-> Y` face buttons.
    pub swap_ab_xy: bool,
    pub active_rate: GamepadReportRate,
    pub idle_keepalive_us: u64,
}

impl Default for GamepadSlotConfig {
    fn default() -> Self {
        Self {
            left_stick: StickCurveConfig::default(),
            right_stick: StickCurveConfig::default(),
            invert_y_axis: false,
            swap_ab_xy: false,
            active_rate: GamepadReportRate::Hz120,
            idle_keepalive_us: GAMEPAD_IDLE_KEEPALIVE_US,
        }
    }
}

/// Errors returned by gamepad normalization and wire codecs.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum GamepadError {
    #[error("invalid gamepad slot index {slot} (must be < {MAX_GAMEPAD_SLOTS})")]
    InvalidSlot { slot: u8 },
    #[error("buffer too small: need at least {expected} bytes, got {actual}")]
    BufferTooSmall { expected: usize, actual: usize },
    #[error("unexpected channel 0x03 msg_type: expected {expected:#04x}, got {actual:#04x}")]
    UnexpectedMsgType { expected: u8, actual: u8 },
}

/// Swaps Nintendo Switch face buttons: `A <-> B` (`bit 12 <-> bit 13`) and `X <-> Y` (`bit 14 <-> bit 15`).
#[inline]
pub const fn remap_switch_ab_xy(buttons: u32) -> u32 {
    let a = (buttons & GamepadButtons::A.bits()) != 0;
    let b = (buttons & GamepadButtons::B.bits()) != 0;
    let x = (buttons & GamepadButtons::X.bits()) != 0;
    let y = (buttons & GamepadButtons::Y.bits()) != 0;

    let mut out = buttons
        & !(GamepadButtons::A.bits()
            | GamepadButtons::B.bits()
            | GamepadButtons::X.bits()
            | GamepadButtons::Y.bits());
    if a {
        out |= GamepadButtons::B.bits();
    }
    if b {
        out |= GamepadButtons::A.bits();
    }
    if x {
        out |= GamepadButtons::Y.bits();
    }
    if y {
        out |= GamepadButtons::X.bits();
    }
    out
}

/// Normalizes a raw `(x, y)` thumbstick pair with optional Android Y-axis inversion,
/// circular radial deadzone, outer anti-clipping (`98%`), and selected response curve.
pub fn normalize_stick_pair(
    raw_x: i16,
    raw_y: i16,
    invert_y: bool,
    cfg: &StickCurveConfig,
) -> (i16, i16) {
    let x = (f32::from(raw_x) / 32767.0).clamp(-1.0, 1.0);
    let mut y = (f32::from(raw_y) / 32767.0).clamp(-1.0, 1.0);
    if invert_y {
        y = -y;
    }

    let dz_raw = if cfg.deadzone_norm.is_finite() {
        cfg.deadzone_norm
    } else {
        DEFAULT_GAMEPAD_DEADZONE_NORM
    };
    let dz = dz_raw.clamp(0.0, 0.90);
    let outer_raw = if cfg.outer_anti_clip_norm.is_finite() {
        cfg.outer_anti_clip_norm
    } else {
        DEFAULT_GAMEPAD_OUTER_ANTI_CLIP_NORM
    };
    let outer = outer_raw.clamp(dz + 0.01, 1.0);

    let mag = (x * x + y * y).sqrt();
    if mag <= dz || mag <= f32::EPSILON {
        return (0, 0);
    }

    let normalized_mag = ((mag - dz) / (outer - dz)).clamp(0.0, 1.0);
    let curved = match cfg.curve {
        StickResponseCurve::Linear => normalized_mag,
        StickResponseCurve::Aggressive => normalized_mag.sqrt(),
        StickResponseCurve::Precision => normalized_mag * normalized_mag,
    };

    let inv_mag = 1.0 / mag;
    let out_x = (x * inv_mag * curved).clamp(-1.0, 1.0);
    let out_y = (y * inv_mag * curved).clamp(-1.0, 1.0);

    (
        (out_x * 32767.0).round() as i16,
        (out_y * 32767.0).round() as i16,
    )
}

/// Outcome of `GamepadNormalizer::process_report`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GamepadProcessResult {
    /// Normalized report should be transmitted / injected now.
    Emit(GamepadState),
    /// Report dropped because `report_seq` is older than or equal to the last accepted sequence.
    DroppedOutOfOrder { seq: u32, last_seq: u32 },
    /// Report accepted for sequence tracking but suppressed by `120/250 Hz` active or `10 Hz` idle throttling.
    Throttled,
}

#[derive(Debug, Clone, Copy, Default)]
struct SlotRuntime {
    config: GamepadSlotConfig,
    last_seq: Option<u32>,
    last_emitted_state: Option<GamepadState>,
    last_emit_us: u64,
}

#[inline]
fn payload_fields_equal(a: &GamepadState, b: &GamepadState) -> bool {
    let ab = a.buttons;
    let bb = b.buttons;
    let alt = a.left_trigger;
    let blt = b.left_trigger;
    let art = a.right_trigger;
    let brt = b.right_trigger;
    let alx = a.left_stick_x;
    let blx = b.left_stick_x;
    let aly = a.left_stick_y;
    let bly = b.left_stick_y;
    let arx = a.right_stick_x;
    let brx = b.right_stick_x;
    let ary = a.right_stick_y;
    let bry = b.right_stick_y;

    a.slot_index == b.slot_index
        && a.profile_hint == b.profile_hint
        && ab == bb
        && alt == blt
        && art == brt
        && alx == blx
        && aly == bly
        && arx == brx
        && ary == bry
        && a.battery_level == b.battery_level
        && a.flags == b.flags
}

/// 4-slot physical/virtual gamepad normalizer with radial deadzone, 3 response curves,
/// Android Y-axis inversion, Switch A/B-X/Y swap, out-of-order rejection, and rate throttling.
#[derive(Debug, Clone)]
pub struct GamepadNormalizer {
    slots: [SlotRuntime; MAX_GAMEPAD_SLOTS as usize],
}

impl Default for GamepadNormalizer {
    fn default() -> Self {
        Self::new()
    }
}

impl GamepadNormalizer {
    pub fn new() -> Self {
        Self {
            slots: [SlotRuntime::default(); MAX_GAMEPAD_SLOTS as usize],
        }
    }

    pub fn slot_config(&self, slot_index: u8) -> Result<&GamepadSlotConfig, GamepadError> {
        let idx = usize::from(slot_index);
        self.slots
            .get(idx)
            .map(|s| &s.config)
            .ok_or(GamepadError::InvalidSlot { slot: slot_index })
    }

    pub fn set_slot_config(
        &mut self,
        slot_index: u8,
        config: GamepadSlotConfig,
    ) -> Result<(), GamepadError> {
        let idx = usize::from(slot_index);
        let slot = self
            .slots
            .get_mut(idx)
            .ok_or(GamepadError::InvalidSlot { slot: slot_index })?;
        slot.config = config;
        Ok(())
    }

    /// Resets sequence and emission state for a slot (e.g. when a physical controller unplugs).
    pub fn reset_slot(&mut self, slot_index: u8) -> Result<(), GamepadError> {
        let idx = usize::from(slot_index);
        let slot = self
            .slots
            .get_mut(idx)
            .ok_or(GamepadError::InvalidSlot { slot: slot_index })?;
        slot.last_seq = None;
        slot.last_emitted_state = None;
        slot.last_emit_us = 0;
        Ok(())
    }

    /// Pure deterministic normalization of a raw `GamepadState` using the slot's configured
    /// deadzone, anti-clipping, response curve, Y-axis flip, and Switch A/B-X/Y swap.
    pub fn normalize_state(&self, raw: &GamepadState) -> Result<GamepadState, GamepadError> {
        let slot_index = raw.slot_index;
        let cfg = self.slot_config(slot_index)?;

        let raw_lx = raw.left_stick_x;
        let raw_ly = raw.left_stick_y;
        let raw_rx = raw.right_stick_x;
        let raw_ry = raw.right_stick_y;
        let raw_buttons = raw.buttons;
        let lt = raw.left_trigger;
        let rt = raw.right_trigger;
        let seq = raw.report_seq;

        let (lx, ly) = normalize_stick_pair(raw_lx, raw_ly, cfg.invert_y_axis, &cfg.left_stick);
        let (rx, ry) = normalize_stick_pair(raw_rx, raw_ry, cfg.invert_y_axis, &cfg.right_stick);
        let buttons = if cfg.swap_ab_xy {
            remap_switch_ab_xy(raw_buttons)
        } else {
            raw_buttons
        };

        Ok(GamepadState {
            slot_index,
            profile_hint: raw.profile_hint,
            buttons,
            left_trigger: lt,
            right_trigger: rt,
            left_stick_x: lx,
            left_stick_y: ly,
            right_stick_x: rx,
            right_stick_y: ry,
            report_seq: seq,
            battery_level: raw.battery_level,
            flags: raw.flags,
        })
    }

    /// Validates out-of-order `report_seq`, normalizes axes/buttons, and applies `120 Hz` / `250 Hz`
    /// active vs `10 Hz` idle keepalive throttling.
    pub fn process_report(
        &mut self,
        raw: &GamepadState,
        now_us: u64,
    ) -> Result<GamepadProcessResult, GamepadError> {
        let slot_index = raw.slot_index;
        if slot_index >= MAX_GAMEPAD_SLOTS {
            return Err(GamepadError::InvalidSlot { slot: slot_index });
        }

        let incoming_seq = raw.report_seq;
        if let Some(last_seq) = self.slots[usize::from(slot_index)].last_seq {
            if !seq_is_newer(incoming_seq, last_seq) {
                return Ok(GamepadProcessResult::DroppedOutOfOrder {
                    seq: incoming_seq,
                    last_seq,
                });
            }
        }

        let normalized = self.normalize_state(raw)?;
        let slot = &mut self.slots[usize::from(slot_index)];
        slot.last_seq = Some(incoming_seq);

        let should_emit = match slot.last_emitted_state {
            None => true,
            Some(prev) => {
                let elapsed = now_us.saturating_sub(slot.last_emit_us);
                if payload_fields_equal(&prev, &normalized) {
                    elapsed >= slot.config.idle_keepalive_us
                } else {
                    elapsed >= slot.config.active_rate.interval_us()
                }
            }
        };

        if should_emit {
            slot.last_emitted_state = Some(normalized);
            slot.last_emit_us = now_us;
            Ok(GamepadProcessResult::Emit(normalized))
        } else {
            Ok(GamepadProcessResult::Throttled)
        }
    }
}

/// Safe little-endian wire encoder for `GamepadState` (`24` bytes).
pub fn encode_gamepad_state(state: &GamepadState, out: &mut [u8]) -> Result<usize, GamepadError> {
    if state.slot_index >= MAX_GAMEPAD_SLOTS {
        return Err(GamepadError::InvalidSlot {
            slot: state.slot_index,
        });
    }
    if out.len() < GAMEPAD_STATE_WIRE_BYTES {
        return Err(GamepadError::BufferTooSmall {
            expected: GAMEPAD_STATE_WIRE_BYTES,
            actual: out.len(),
        });
    }
    let buttons = state.buttons;
    let lt = state.left_trigger;
    let rt = state.right_trigger;
    let lx = state.left_stick_x;
    let ly = state.left_stick_y;
    let rx = state.right_stick_x;
    let ry = state.right_stick_y;
    let seq = state.report_seq;

    out[0] = state.slot_index;
    out[1] = state.profile_hint;
    out[2..6].copy_from_slice(&buttons.to_le_bytes());
    out[6..8].copy_from_slice(&lt.to_le_bytes());
    out[8..10].copy_from_slice(&rt.to_le_bytes());
    out[10..12].copy_from_slice(&lx.to_le_bytes());
    out[12..14].copy_from_slice(&ly.to_le_bytes());
    out[14..16].copy_from_slice(&rx.to_le_bytes());
    out[16..18].copy_from_slice(&ry.to_le_bytes());
    out[18..22].copy_from_slice(&seq.to_le_bytes());
    out[22] = state.battery_level;
    out[23] = state.flags;
    Ok(GAMEPAD_STATE_WIRE_BYTES)
}

/// Safe little-endian wire decoder for `GamepadState` (`24` bytes).
pub fn decode_gamepad_state(buf: &[u8]) -> Result<GamepadState, GamepadError> {
    if buf.len() < GAMEPAD_STATE_WIRE_BYTES {
        return Err(GamepadError::BufferTooSmall {
            expected: GAMEPAD_STATE_WIRE_BYTES,
            actual: buf.len(),
        });
    }
    let slot_index = buf[0];
    if slot_index >= MAX_GAMEPAD_SLOTS {
        return Err(GamepadError::InvalidSlot { slot: slot_index });
    }
    Ok(GamepadState {
        slot_index,
        profile_hint: buf[1],
        buttons: u32::from_le_bytes([buf[2], buf[3], buf[4], buf[5]]),
        left_trigger: u16::from_le_bytes([buf[6], buf[7]]),
        right_trigger: u16::from_le_bytes([buf[8], buf[9]]),
        left_stick_x: i16::from_le_bytes([buf[10], buf[11]]),
        left_stick_y: i16::from_le_bytes([buf[12], buf[13]]),
        right_stick_x: i16::from_le_bytes([buf[14], buf[15]]),
        right_stick_y: i16::from_le_bytes([buf[16], buf[17]]),
        report_seq: u32::from_le_bytes([buf[18], buf[19], buf[20], buf[21]]),
        battery_level: buf[22],
        flags: buf[23],
    })
}

/// Scheduled outbound rumble transmission returned by `GamepadRumbleRouter`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RumbleDispatch {
    pub event: GamepadRumbleEvent,
    /// Number of times to transmit on `0x03` (`1` normally, `2` for urgent `(0, 0)` stop rumble).
    pub send_count: u8,
}

#[derive(Debug, Clone, Copy, Default)]
struct RumbleSlotState {
    large_motor: u16,
    small_motor: u16,
    last_send_us: Option<u64>,
}

/// Bidirectional `0x03` `0x05` `GamepadRumbleEvent` router with `16 ms` throttling,
/// immediate double-send `(0, 0)` stop bypass, safe clamping, and disconnect zeroing (doc `03` §3.3).
#[derive(Debug, Clone, Copy)]
pub struct GamepadRumbleRouter {
    slots: [RumbleSlotState; MAX_GAMEPAD_SLOTS as usize],
    throttle_us: u64,
}

impl Default for GamepadRumbleRouter {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl GamepadRumbleRouter {
    #[inline]
    pub const fn new() -> Self {
        Self {
            slots: [RumbleSlotState {
                large_motor: 0,
                small_motor: 0,
                last_send_us: None,
            }; MAX_GAMEPAD_SLOTS as usize],
            throttle_us: GAMEPAD_RUMBLE_THROTTLE_US,
        }
    }

    #[inline]
    pub const fn with_throttle_us(throttle_us: u64) -> Self {
        Self {
            slots: [RumbleSlotState {
                large_motor: 0,
                small_motor: 0,
                last_send_us: None,
            }; MAX_GAMEPAD_SLOTS as usize],
            throttle_us,
        }
    }

    /// Converts 8-bit ViGEm motor values (`0..=255`) into 16-bit `GamepadRumbleEvent` (`0..=65535`).
    #[inline]
    pub const fn from_vigem_u8(
        slot_index: u8,
        large_motor_u8: u8,
        small_motor_u8: u8,
    ) -> Result<GamepadRumbleEvent, GamepadError> {
        if slot_index >= MAX_GAMEPAD_SLOTS {
            return Err(GamepadError::InvalidSlot { slot: slot_index });
        }
        Ok(GamepadRumbleEvent {
            slot_index,
            large_motor: (large_motor_u8 as u16) * 257,
            small_motor: (small_motor_u8 as u16) * 257,
        })
    }

    /// Computes Android linear-motor weighted haptics amplitude `0..=255` (doc `03` §3.3.3):
    /// `amp = clamp((large_u8 * 0.7 + small_u8 * 0.3), 1, 255)` when active, `0` when stopped.
    #[inline]
    pub fn to_android_linear_amplitude(event: GamepadRumbleEvent) -> u8 {
        if event.large_motor == 0 && event.small_motor == 0 {
            return 0;
        }
        let large_u8 = f32::from((event.large_motor >> 8) as u8);
        let small_u8 = f32::from((event.small_motor >> 8) as u8);
        let weighted = (large_u8 * 0.7 + small_u8 * 0.3).round();
        weighted.clamp(1.0, 255.0) as u8
    }

    /// Encodes a `0x03` `0x05` `GamepadRumbleEvent` frame into `6` bytes.
    pub fn encode_wire(
        event: GamepadRumbleEvent,
        out: &mut [u8],
    ) -> Result<usize, GamepadError> {
        if event.slot_index >= MAX_GAMEPAD_SLOTS {
            return Err(GamepadError::InvalidSlot {
                slot: event.slot_index,
            });
        }
        if out.len() < GAMEPAD_RUMBLE_WIRE_BYTES {
            return Err(GamepadError::BufferTooSmall {
                expected: GAMEPAD_RUMBLE_WIRE_BYTES,
                actual: out.len(),
            });
        }
        out[0] = MSG_TYPE_GAMEPAD_RUMBLE;
        out[1] = event.slot_index;
        out[2..4].copy_from_slice(&event.large_motor.to_le_bytes());
        out[4..6].copy_from_slice(&event.small_motor.to_le_bytes());
        Ok(GAMEPAD_RUMBLE_WIRE_BYTES)
    }

    /// Decodes a `0x03` `0x05` `GamepadRumbleEvent` frame from `6` bytes with slot validation.
    pub fn decode_wire(buf: &[u8]) -> Result<GamepadRumbleEvent, GamepadError> {
        if buf.len() < GAMEPAD_RUMBLE_WIRE_BYTES {
            return Err(GamepadError::BufferTooSmall {
                expected: GAMEPAD_RUMBLE_WIRE_BYTES,
                actual: buf.len(),
            });
        }
        if buf[0] != MSG_TYPE_GAMEPAD_RUMBLE {
            return Err(GamepadError::UnexpectedMsgType {
                expected: MSG_TYPE_GAMEPAD_RUMBLE,
                actual: buf[0],
            });
        }
        let slot_index = buf[1];
        if slot_index >= MAX_GAMEPAD_SLOTS {
            return Err(GamepadError::InvalidSlot { slot: slot_index });
        }
        Ok(GamepadRumbleEvent {
            slot_index,
            large_motor: u16::from_le_bytes([buf[2], buf[3]]),
            small_motor: u16::from_le_bytes([buf[4], buf[5]]),
        })
    }

    /// Submits a rumble update for a slot, clamping motor intensity to `max_intensity` (`<= 65535`).
    ///
    /// - Stop signal `(0, 0)` immediately bypasses the `16 ms` throttle and requests `send_count = 2`.
    /// - Non-zero updates respect the `16 ms` throttle unless unchanged.
    pub fn submit_clamped(
        &mut self,
        slot_index: u8,
        large_motor: u16,
        small_motor: u16,
        max_intensity: u16,
        now_us: u64,
    ) -> Result<Option<RumbleDispatch>, GamepadError> {
        if slot_index >= MAX_GAMEPAD_SLOTS {
            return Err(GamepadError::InvalidSlot { slot: slot_index });
        }
        let clamped_large = large_motor.min(max_intensity);
        let clamped_small = small_motor.min(max_intensity);
        let slot = &mut self.slots[usize::from(slot_index)];

        let is_stop = clamped_large == 0 && clamped_small == 0;
        let unchanged = slot.large_motor == clamped_large && slot.small_motor == clamped_small;
        if unchanged && slot.last_send_us.is_some() {
            return Ok(None);
        }

        if is_stop {
            slot.large_motor = 0;
            slot.small_motor = 0;
            slot.last_send_us = Some(now_us);
            return Ok(Some(RumbleDispatch {
                event: GamepadRumbleEvent {
                    slot_index,
                    large_motor: 0,
                    small_motor: 0,
                },
                send_count: 2,
            }));
        }

        if let Some(prev) = slot.last_send_us {
            if now_us.saturating_sub(prev) < self.throttle_us {
                return Ok(None);
            }
        }

        slot.large_motor = clamped_large;
        slot.small_motor = clamped_small;
        slot.last_send_us = Some(now_us);
        Ok(Some(RumbleDispatch {
            event: GamepadRumbleEvent {
                slot_index,
                large_motor: clamped_large,
                small_motor: clamped_small,
            },
            send_count: 1,
        }))
    }

    /// Submits a full-range (`0..=65535`) rumble update.
    #[inline]
    pub fn submit(
        &mut self,
        event: GamepadRumbleEvent,
        now_us: u64,
    ) -> Result<Option<RumbleDispatch>, GamepadError> {
        self.submit_clamped(
            event.slot_index,
            event.large_motor,
            event.small_motor,
            u16::MAX,
            now_us,
        )
    }

    /// Emits a zeroing stop-rumble dispatch when a single controller slot disconnects.
    pub fn on_slot_disconnected(
        &mut self,
        slot_index: u8,
    ) -> Result<Option<RumbleDispatch>, GamepadError> {
        if slot_index >= MAX_GAMEPAD_SLOTS {
            return Err(GamepadError::InvalidSlot { slot: slot_index });
        }
        let slot = &mut self.slots[usize::from(slot_index)];
        let was_active = slot.large_motor != 0 || slot.small_motor != 0;
        slot.large_motor = 0;
        slot.small_motor = 0;
        slot.last_send_us = None;
        if was_active {
            Ok(Some(RumbleDispatch {
                event: GamepadRumbleEvent {
                    slot_index,
                    large_motor: 0,
                    small_motor: 0,
                },
                send_count: 2,
            }))
        } else {
            Ok(None)
        }
    }

    /// Zeroes all 4 slots on session disconnect, writing stop dispatches into `out` (stack-friendly, zero heap).
    pub fn zero_all_slots(&mut self, out: &mut [Option<RumbleDispatch>; MAX_GAMEPAD_SLOTS as usize]) -> usize {
        let mut count = 0usize;
        for slot_idx in 0..MAX_GAMEPAD_SLOTS {
            let slot = &mut self.slots[usize::from(slot_idx)];
            let was_active = slot.large_motor != 0 || slot.small_motor != 0;
            slot.large_motor = 0;
            slot.small_motor = 0;
            slot.last_send_us = None;
            if was_active {
                out[count] = Some(RumbleDispatch {
                    event: GamepadRumbleEvent {
                        slot_index: slot_idx,
                        large_motor: 0,
                        small_motor: 0,
                    },
                    send_count: 2,
                });
                count += 1;
            }
        }
        for item in out.iter_mut().skip(count) {
            *item = None;
        }
        count
    }

    /// Returns the currently tracked `(large_motor, small_motor)` for a slot.
    pub fn current_motors(&self, slot_index: u8) -> Result<(u16, u16), GamepadError> {
        if slot_index >= MAX_GAMEPAD_SLOTS {
            return Err(GamepadError::InvalidSlot { slot: slot_index });
        }
        let slot = self.slots[usize::from(slot_index)];
        Ok((slot.large_motor, slot.small_motor))
    }
}
