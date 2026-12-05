use thiserror::Error;
use zb_proto::PathState;

pub const STUCK_KEY_TIMEOUT_MS: u64 = 300;
pub const MIGRATION_HOLD_MS: u64 = 600;
pub const INPUT_KEEPALIVE_INTERVAL_MS: u64 = 80;
pub const CURSOR_CACHE_CAPACITY: usize = 64;
pub const MAX_GAMEPAD_SLOTS: u8 = 4;
pub const LAN_INPUT_REDUNDANCY_N: u8 = 3;
pub const WAN_INPUT_REDUNDANCY_N: u8 = 5;

#[derive(Debug, Error)]
pub enum InputError {
    #[error("input injection failed ({code}): {msg}")]
    InjectionFailed { code: i32, msg: String },
    #[error("virtual gamepad driver unavailable: {0}")]
    VirtualGamepadUnavailable(String),
    #[error("unsupported platform operation")]
    UnsupportedPlatform,
}

#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct HidKeyCode(pub u8);

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModifierMappingProfile {
    ProductivitySwap = 0,
    RawGamePassthrough = 1,
    CmdToAltSwap = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PressedKeysBitset {
    pub words: [u64; 4],
}

impl PressedKeysBitset {
    #[inline]
    pub const fn new() -> Self {
        Self { words: [0; 4] }
    }

    #[inline]
    pub fn set(&mut self, hid: u8, pressed: bool) {
        let idx = (hid >> 6) as usize;
        let bit = 1u64 << (hid & 63);
        if pressed {
            self.words[idx] |= bit;
        } else {
            self.words[idx] &= !bit;
        }
    }

    #[inline]
    pub const fn is_pressed(&self, hid: u8) -> bool {
        ((self.words[(hid >> 6) as usize] >> (hid & 63)) & 1) != 0
    }

    #[inline]
    pub const fn any_pressed(&self) -> bool {
        (self.words[0] | self.words[1] | self.words[2] | self.words[3]) != 0
    }

    #[inline]
    pub fn clear(&mut self) {
        self.words = [0; 4];
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorPixelFormat {
    Rgba8888Premul = 0x01,
    Monochrome1bpp = 0x02,
    MaskedColor32 = 0x03,
}

#[repr(C, packed)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorStatePacket {
    pub shape_id: [u8; 16],
    pub norm_x: u32,
    pub norm_y: u32,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub display_index: u8,
    pub flags: u8,
}

#[derive(Debug, Clone)]
pub struct CursorShapeDef {
    pub shape_id: [u8; 16],
    pub format: CursorPixelFormat,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub pixel_data: Vec<u8>,
}

#[repr(C, packed)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscreteInputEvent {
    pub event_seq: u32,
    pub kind: u8,
    pub code: u8,
    pub value: i16,
}

#[repr(C, packed)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputBatchHeader {
    pub current_count: u8,
    pub redundant_count: u8,
    pub mouse_btn_mask: u8,
    pub reserved: u8,
}

#[repr(C, packed)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GamepadState {
    pub slot_index: u8,
    pub profile_hint: u8,
    pub buttons: u32,
    pub left_trigger: u16,
    pub right_trigger: u16,
    pub left_stick_x: i16,
    pub left_stick_y: i16,
    pub right_stick_x: i16,
    pub right_stick_y: i16,
    pub report_seq: u32,
    pub battery_level: u8,
    pub flags: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GamepadRumbleEvent {
    pub slot_index: u8,
    pub large_motor: u16,
    pub small_motor: u16,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchInteractionMode {
    DirectTouch = 0,
    TrackpadPointer = 1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayRect {
    pub display_id: u32,
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    pub dpi_scale_pct: u16,
    pub is_primary: bool,
}

#[derive(Debug, Clone, Default)]
pub struct DisplayTopology {
    pub virtual_left: i32,
    pub virtual_top: i32,
    pub virtual_width: u32,
    pub virtual_height: u32,
    pub displays: Vec<DisplayRect>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    MouseMoveAbs { norm_x: u32, norm_y: u32 },
    MouseMoveRel { dx: i16, dy: i16 },
    MouseButton { button: u8, pressed: bool },
    MouseWheel { delta_x: i16, delta_y: i16 },
    Key { hid: HidKeyCode, pressed: bool, modifiers: u8 },
    Gamepad(GamepadState),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputWatchdogPolicy {
    pub active_timeout_ms: u64,
    pub migration_hold_ms: u64,
    pub path_state: PathState,
}

impl Default for InputWatchdogPolicy {
    fn default() -> Self {
        Self {
            active_timeout_ms: STUCK_KEY_TIMEOUT_MS,
            migration_hold_ms: MIGRATION_HOLD_MS,
            path_state: PathState::Active,
        }
    }
}

pub trait InputInjector: Send + Sync {
    fn inject(&self, event: InputEvent) -> Result<(), InputError>;
    fn ensure_virtual_gamepad(&mut self, slot_index: u8) -> Result<(), InputError>;
    fn remove_virtual_gamepad(&mut self, slot_index: u8) -> Result<(), InputError>;
    fn release_all_keys(&self);
}
