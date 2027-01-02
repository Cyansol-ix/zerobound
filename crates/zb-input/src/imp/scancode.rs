use crate::contract::{HidKeyCode, ModifierMappingProfile};

/// Standard USB HID Usage Page `0x07` (Keyboard/Keypad) key constants.
pub mod hid {
    use crate::contract::HidKeyCode;

    pub const A: HidKeyCode = HidKeyCode(0x04);
    pub const B: HidKeyCode = HidKeyCode(0x05);
    pub const C: HidKeyCode = HidKeyCode(0x06);
    pub const D: HidKeyCode = HidKeyCode(0x07);
    pub const E: HidKeyCode = HidKeyCode(0x08);
    pub const F: HidKeyCode = HidKeyCode(0x09);
    pub const G: HidKeyCode = HidKeyCode(0x0A);
    pub const H: HidKeyCode = HidKeyCode(0x0B);
    pub const I: HidKeyCode = HidKeyCode(0x0C);
    pub const J: HidKeyCode = HidKeyCode(0x0D);
    pub const K: HidKeyCode = HidKeyCode(0x0E);
    pub const L: HidKeyCode = HidKeyCode(0x0F);
    pub const M: HidKeyCode = HidKeyCode(0x10);
    pub const N: HidKeyCode = HidKeyCode(0x11);
    pub const O: HidKeyCode = HidKeyCode(0x12);
    pub const P: HidKeyCode = HidKeyCode(0x13);
    pub const Q: HidKeyCode = HidKeyCode(0x14);
    pub const R: HidKeyCode = HidKeyCode(0x15);
    pub const S: HidKeyCode = HidKeyCode(0x16);
    pub const T: HidKeyCode = HidKeyCode(0x17);
    pub const U: HidKeyCode = HidKeyCode(0x18);
    pub const V: HidKeyCode = HidKeyCode(0x19);
    pub const W: HidKeyCode = HidKeyCode(0x1A);
    pub const X: HidKeyCode = HidKeyCode(0x1B);
    pub const Y: HidKeyCode = HidKeyCode(0x1C);
    pub const Z: HidKeyCode = HidKeyCode(0x1D);

    pub const NUM_1: HidKeyCode = HidKeyCode(0x1E);
    pub const NUM_2: HidKeyCode = HidKeyCode(0x1F);
    pub const NUM_3: HidKeyCode = HidKeyCode(0x20);
    pub const NUM_4: HidKeyCode = HidKeyCode(0x21);
    pub const NUM_5: HidKeyCode = HidKeyCode(0x22);
    pub const NUM_6: HidKeyCode = HidKeyCode(0x23);
    pub const NUM_7: HidKeyCode = HidKeyCode(0x24);
    pub const NUM_8: HidKeyCode = HidKeyCode(0x25);
    pub const NUM_9: HidKeyCode = HidKeyCode(0x26);
    pub const NUM_0: HidKeyCode = HidKeyCode(0x27);

    pub const ENTER: HidKeyCode = HidKeyCode(0x28);
    pub const ESCAPE: HidKeyCode = HidKeyCode(0x29);
    pub const BACKSPACE: HidKeyCode = HidKeyCode(0x2A);
    pub const TAB: HidKeyCode = HidKeyCode(0x2B);
    pub const SPACE: HidKeyCode = HidKeyCode(0x2C);
    pub const MINUS: HidKeyCode = HidKeyCode(0x2D);
    pub const EQUAL: HidKeyCode = HidKeyCode(0x2E);
    pub const LEFT_BRACKET: HidKeyCode = HidKeyCode(0x2F);
    pub const RIGHT_BRACKET: HidKeyCode = HidKeyCode(0x30);
    pub const BACKSLASH: HidKeyCode = HidKeyCode(0x31);
    pub const SEMICOLON: HidKeyCode = HidKeyCode(0x33);
    pub const QUOTE: HidKeyCode = HidKeyCode(0x34);
    pub const GRAVE: HidKeyCode = HidKeyCode(0x35);
    pub const COMMA: HidKeyCode = HidKeyCode(0x36);
    pub const PERIOD: HidKeyCode = HidKeyCode(0x37);
    pub const SLASH: HidKeyCode = HidKeyCode(0x38);
    pub const CAPS_LOCK: HidKeyCode = HidKeyCode(0x39);

    pub const F1: HidKeyCode = HidKeyCode(0x3A);
    pub const F2: HidKeyCode = HidKeyCode(0x3B);
    pub const F3: HidKeyCode = HidKeyCode(0x3C);
    pub const F4: HidKeyCode = HidKeyCode(0x3D);
    pub const F5: HidKeyCode = HidKeyCode(0x3E);
    pub const F6: HidKeyCode = HidKeyCode(0x3F);
    pub const F7: HidKeyCode = HidKeyCode(0x40);
    pub const F8: HidKeyCode = HidKeyCode(0x41);
    pub const F9: HidKeyCode = HidKeyCode(0x42);
    pub const F10: HidKeyCode = HidKeyCode(0x43);
    pub const F11: HidKeyCode = HidKeyCode(0x44);
    pub const F12: HidKeyCode = HidKeyCode(0x45);

    pub const PRINT_SCREEN: HidKeyCode = HidKeyCode(0x46);
    pub const SCROLL_LOCK: HidKeyCode = HidKeyCode(0x47);
    pub const PAUSE: HidKeyCode = HidKeyCode(0x48);
    pub const INSERT: HidKeyCode = HidKeyCode(0x49);
    pub const HOME: HidKeyCode = HidKeyCode(0x4A);
    pub const PAGE_UP: HidKeyCode = HidKeyCode(0x4B);
    pub const DELETE: HidKeyCode = HidKeyCode(0x4C);
    pub const END: HidKeyCode = HidKeyCode(0x4D);
    pub const PAGE_DOWN: HidKeyCode = HidKeyCode(0x4E);
    pub const ARROW_RIGHT: HidKeyCode = HidKeyCode(0x4F);
    pub const ARROW_LEFT: HidKeyCode = HidKeyCode(0x50);
    pub const ARROW_DOWN: HidKeyCode = HidKeyCode(0x51);
    pub const ARROW_UP: HidKeyCode = HidKeyCode(0x52);

    pub const NUM_LOCK: HidKeyCode = HidKeyCode(0x53);
    pub const KP_DIVIDE: HidKeyCode = HidKeyCode(0x54);
    pub const KP_MULTIPLY: HidKeyCode = HidKeyCode(0x55);
    pub const KP_MINUS: HidKeyCode = HidKeyCode(0x56);
    pub const KP_PLUS: HidKeyCode = HidKeyCode(0x57);
    pub const KP_ENTER: HidKeyCode = HidKeyCode(0x58);
    pub const KP_1: HidKeyCode = HidKeyCode(0x59);
    pub const KP_2: HidKeyCode = HidKeyCode(0x5A);
    pub const KP_3: HidKeyCode = HidKeyCode(0x5B);
    pub const KP_4: HidKeyCode = HidKeyCode(0x5C);
    pub const KP_5: HidKeyCode = HidKeyCode(0x5D);
    pub const KP_6: HidKeyCode = HidKeyCode(0x5E);
    pub const KP_7: HidKeyCode = HidKeyCode(0x5F);
    pub const KP_8: HidKeyCode = HidKeyCode(0x60);
    pub const KP_9: HidKeyCode = HidKeyCode(0x61);
    pub const KP_0: HidKeyCode = HidKeyCode(0x62);
    pub const KP_PERIOD: HidKeyCode = HidKeyCode(0x63);
    pub const NON_US_BACKSLASH: HidKeyCode = HidKeyCode(0x64);
    pub const APPLICATION: HidKeyCode = HidKeyCode(0x65);
    pub const KP_EQUAL: HidKeyCode = HidKeyCode(0x67);
    pub const F13: HidKeyCode = HidKeyCode(0x68);
    pub const F14: HidKeyCode = HidKeyCode(0x69);
    pub const F15: HidKeyCode = HidKeyCode(0x6A);
    pub const F16: HidKeyCode = HidKeyCode(0x6B);
    pub const F17: HidKeyCode = HidKeyCode(0x6C);
    pub const F18: HidKeyCode = HidKeyCode(0x6D);
    pub const F19: HidKeyCode = HidKeyCode(0x6E);
    pub const F20: HidKeyCode = HidKeyCode(0x6F);
    pub const F21: HidKeyCode = HidKeyCode(0x70);
    pub const F22: HidKeyCode = HidKeyCode(0x71);
    pub const F23: HidKeyCode = HidKeyCode(0x72);
    pub const F24: HidKeyCode = HidKeyCode(0x73);

    pub const LEFT_CONTROL: HidKeyCode = HidKeyCode(0xE0);
    pub const LEFT_SHIFT: HidKeyCode = HidKeyCode(0xE1);
    pub const LEFT_ALT: HidKeyCode = HidKeyCode(0xE2);
    pub const LEFT_GUI: HidKeyCode = HidKeyCode(0xE3);
    pub const RIGHT_CONTROL: HidKeyCode = HidKeyCode(0xE4);
    pub const RIGHT_SHIFT: HidKeyCode = HidKeyCode(0xE5);
    pub const RIGHT_ALT: HidKeyCode = HidKeyCode(0xE6);
    pub const RIGHT_GUI: HidKeyCode = HidKeyCode(0xE7);
}

/// Complete Windows `SendInput` keyboard descriptor derived from USB HID Page `0x07`.
///
/// Serves as the single cross-crate source of truth for Windows keyboard injection:
/// - Standard AT Set 1 keys set `use_scancode = true` (`KEYEVENTF_SCANCODE`), matching
///   physical keyboards across Win32, UWP, DirectInput, and games.
/// - Special keys (`Pause`, `F13..=F24`) set `use_scancode = false` so `SendInput`
///   dispatches via `wVk` without truncating multi-byte E1 sequences or losing F24 (`0x76`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WinKeyMapping {
    pub vk: u16,
    pub scancode: u16,
    pub extended: bool,
    pub use_scancode: bool,
}

impl WinKeyMapping {
    #[inline]
    pub const fn scancode(vk: u16, scancode: u16, extended: bool) -> Self {
        Self {
            vk,
            scancode,
            extended,
            use_scancode: true,
        }
    }

    #[inline]
    pub const fn virtual_key(vk: u16, scancode: u16, extended: bool) -> Self {
        Self {
            vk,
            scancode,
            extended,
            use_scancode: false,
        }
    }
}

/// Canonical O(1) mapping from USB HID Usage Page `0x07` to Windows `(VK, Set-1 ScanCode,
/// KEYEVENTF_EXTENDEDKEY, KEYEVENTF_SCANCODE)`.
pub const fn hid_to_win_key(hid_code: HidKeyCode) -> Option<WinKeyMapping> {
    let m = match hid_code.0 {
        0x04 => WinKeyMapping::scancode(0x41, 0x1E, false), // A
        0x05 => WinKeyMapping::scancode(0x42, 0x30, false), // B
        0x06 => WinKeyMapping::scancode(0x43, 0x2E, false), // C
        0x07 => WinKeyMapping::scancode(0x44, 0x20, false), // D
        0x08 => WinKeyMapping::scancode(0x45, 0x12, false), // E
        0x09 => WinKeyMapping::scancode(0x46, 0x21, false), // F
        0x0A => WinKeyMapping::scancode(0x47, 0x22, false), // G
        0x0B => WinKeyMapping::scancode(0x48, 0x23, false), // H
        0x0C => WinKeyMapping::scancode(0x49, 0x17, false), // I
        0x0D => WinKeyMapping::scancode(0x4A, 0x24, false), // J
        0x0E => WinKeyMapping::scancode(0x4B, 0x25, false), // K
        0x0F => WinKeyMapping::scancode(0x4C, 0x26, false), // L
        0x10 => WinKeyMapping::scancode(0x4D, 0x32, false), // M
        0x11 => WinKeyMapping::scancode(0x4E, 0x31, false), // N
        0x12 => WinKeyMapping::scancode(0x4F, 0x18, false), // O
        0x13 => WinKeyMapping::scancode(0x50, 0x19, false), // P
        0x14 => WinKeyMapping::scancode(0x51, 0x10, false), // Q
        0x15 => WinKeyMapping::scancode(0x52, 0x13, false), // R
        0x16 => WinKeyMapping::scancode(0x53, 0x1F, false), // S
        0x17 => WinKeyMapping::scancode(0x54, 0x14, false), // T
        0x18 => WinKeyMapping::scancode(0x55, 0x16, false), // U
        0x19 => WinKeyMapping::scancode(0x56, 0x2F, false), // V
        0x1A => WinKeyMapping::scancode(0x57, 0x11, false), // W
        0x1B => WinKeyMapping::scancode(0x58, 0x2D, false), // X
        0x1C => WinKeyMapping::scancode(0x59, 0x15, false), // Y
        0x1D => WinKeyMapping::scancode(0x5A, 0x2C, false), // Z
        0x1E => WinKeyMapping::scancode(0x31, 0x02, false), // 1
        0x1F => WinKeyMapping::scancode(0x32, 0x03, false), // 2
        0x20 => WinKeyMapping::scancode(0x33, 0x04, false), // 3
        0x21 => WinKeyMapping::scancode(0x34, 0x05, false), // 4
        0x22 => WinKeyMapping::scancode(0x35, 0x06, false), // 5
        0x23 => WinKeyMapping::scancode(0x36, 0x07, false), // 6
        0x24 => WinKeyMapping::scancode(0x37, 0x08, false), // 7
        0x25 => WinKeyMapping::scancode(0x38, 0x09, false), // 8
        0x26 => WinKeyMapping::scancode(0x39, 0x0A, false), // 9
        0x27 => WinKeyMapping::scancode(0x30, 0x0B, false), // 0
        0x28 => WinKeyMapping::scancode(0x0D, 0x1C, false), // Return
        0x29 => WinKeyMapping::scancode(0x1B, 0x01, false), // Escape
        0x2A => WinKeyMapping::scancode(0x08, 0x0E, false), // Backspace
        0x2B => WinKeyMapping::scancode(0x09, 0x0F, false), // Tab
        0x2C => WinKeyMapping::scancode(0x20, 0x39, false), // Space
        0x2D => WinKeyMapping::scancode(0xBD, 0x0C, false), // -
        0x2E => WinKeyMapping::scancode(0xBB, 0x0D, false), // =
        0x2F => WinKeyMapping::scancode(0xDB, 0x1A, false), // [
        0x30 => WinKeyMapping::scancode(0xDD, 0x1B, false), // ]
        0x31 => WinKeyMapping::scancode(0xDC, 0x2B, false), // \
        0x33 => WinKeyMapping::scancode(0xBA, 0x27, false), // ;
        0x34 => WinKeyMapping::scancode(0xDE, 0x28, false), // '
        0x35 => WinKeyMapping::scancode(0xC0, 0x29, false), // `
        0x36 => WinKeyMapping::scancode(0xBC, 0x33, false), // ,
        0x37 => WinKeyMapping::scancode(0xBE, 0x34, false), // .
        0x38 => WinKeyMapping::scancode(0xBF, 0x35, false), // /
        0x39 => WinKeyMapping::scancode(0x14, 0x3A, false), // CapsLock
        0x3A => WinKeyMapping::scancode(0x70, 0x3B, false), // F1
        0x3B => WinKeyMapping::scancode(0x71, 0x3C, false), // F2
        0x3C => WinKeyMapping::scancode(0x72, 0x3D, false), // F3
        0x3D => WinKeyMapping::scancode(0x73, 0x3E, false), // F4
        0x3E => WinKeyMapping::scancode(0x74, 0x3F, false), // F5
        0x3F => WinKeyMapping::scancode(0x75, 0x40, false), // F6
        0x40 => WinKeyMapping::scancode(0x76, 0x41, false), // F7
        0x41 => WinKeyMapping::scancode(0x77, 0x42, false), // F8
        0x42 => WinKeyMapping::scancode(0x78, 0x43, false), // F9
        0x43 => WinKeyMapping::scancode(0x79, 0x44, false), // F10
        0x44 => WinKeyMapping::scancode(0x7A, 0x57, false), // F11
        0x45 => WinKeyMapping::scancode(0x7B, 0x58, false), // F12
        0x46 => WinKeyMapping::scancode(0x2C, 0x37, true),  // PrintScreen (E0 37)
        0x47 => WinKeyMapping::scancode(0x91, 0x46, false), // ScrollLock
        0x48 => WinKeyMapping::virtual_key(0x13, 0x45, false), // Pause (VK_PAUSE)
        0x49 => WinKeyMapping::scancode(0x2D, 0x52, true),  // Insert (E0 52)
        0x4A => WinKeyMapping::scancode(0x24, 0x47, true),  // Home (E0 47)
        0x4B => WinKeyMapping::scancode(0x21, 0x49, true),  // PageUp (E0 49)
        0x4C => WinKeyMapping::scancode(0x2E, 0x53, true),  // Delete (E0 53)
        0x4D => WinKeyMapping::scancode(0x23, 0x4F, true),  // End (E0 4F)
        0x4E => WinKeyMapping::scancode(0x22, 0x51, true),  // PageDown (E0 51)
        0x4F => WinKeyMapping::scancode(0x27, 0x4D, true),  // ArrowRight (E0 4D)
        0x50 => WinKeyMapping::scancode(0x25, 0x4B, true),  // ArrowLeft (E0 4B)
        0x51 => WinKeyMapping::scancode(0x28, 0x50, true),  // ArrowDown (E0 50)
        0x52 => WinKeyMapping::scancode(0x26, 0x48, true),  // ArrowUp (E0 48)
        0x53 => WinKeyMapping::scancode(0x90, 0x45, true),  // NumLock (E0 45 on SendInput)
        0x54 => WinKeyMapping::scancode(0x6F, 0x35, true),  // Keypad /
        0x55 => WinKeyMapping::scancode(0x6A, 0x37, false), // Keypad *
        0x56 => WinKeyMapping::scancode(0x6D, 0x4A, false), // Keypad -
        0x57 => WinKeyMapping::scancode(0x6B, 0x4E, false), // Keypad +
        0x58 => WinKeyMapping::scancode(0x0D, 0x1C, true),  // Keypad Enter
        0x59 => WinKeyMapping::scancode(0x61, 0x4F, false), // Keypad 1
        0x5A => WinKeyMapping::scancode(0x62, 0x50, false), // Keypad 2
        0x5B => WinKeyMapping::scancode(0x63, 0x51, false), // Keypad 3
        0x5C => WinKeyMapping::scancode(0x64, 0x4B, false), // Keypad 4
        0x5D => WinKeyMapping::scancode(0x65, 0x4C, false), // Keypad 5
        0x5E => WinKeyMapping::scancode(0x66, 0x4D, false), // Keypad 6
        0x5F => WinKeyMapping::scancode(0x67, 0x47, false), // Keypad 7
        0x60 => WinKeyMapping::scancode(0x68, 0x48, false), // Keypad 8
        0x61 => WinKeyMapping::scancode(0x69, 0x49, false), // Keypad 9
        0x62 => WinKeyMapping::scancode(0x60, 0x52, false), // Keypad 0
        0x63 => WinKeyMapping::scancode(0x6E, 0x53, false), // Keypad .
        0x64 => WinKeyMapping::scancode(0xE2, 0x56, false), // Non-US \ (VK_OEM_102)
        0x65 => WinKeyMapping::scancode(0x5D, 0x5D, true),  // Application / Context Menu
        0x67 => WinKeyMapping::scancode(0xBB, 0x59, false), // Keypad =
        0x68 => WinKeyMapping::virtual_key(0x7C, 0x64, false), // F13
        0x69 => WinKeyMapping::virtual_key(0x7D, 0x65, false), // F14
        0x6A => WinKeyMapping::virtual_key(0x7E, 0x66, false), // F15
        0x6B => WinKeyMapping::virtual_key(0x7F, 0x67, false), // F16
        0x6C => WinKeyMapping::virtual_key(0x80, 0x68, false), // F17
        0x6D => WinKeyMapping::virtual_key(0x81, 0x69, false), // F18
        0x6E => WinKeyMapping::virtual_key(0x82, 0x6A, false), // F19
        0x6F => WinKeyMapping::virtual_key(0x83, 0x6B, false), // F20
        0x70 => WinKeyMapping::virtual_key(0x84, 0x6C, false), // F21
        0x71 => WinKeyMapping::virtual_key(0x85, 0x6D, false), // F22
        0x72 => WinKeyMapping::virtual_key(0x86, 0x6E, false), // F23
        0x73 => WinKeyMapping::virtual_key(0x87, 0x76, false), // F24 (Set-1 scan 0x76)
        0xE0 => WinKeyMapping::scancode(0xA2, 0x1D, false), // LCtrl
        0xE1 => WinKeyMapping::scancode(0xA0, 0x2A, false), // LShift
        0xE2 => WinKeyMapping::scancode(0xA4, 0x38, false), // LAlt
        0xE3 => WinKeyMapping::scancode(0x5B, 0x5B, true),  // LWin (E0 5B)
        0xE4 => WinKeyMapping::scancode(0xA3, 0x1D, true),  // RCtrl (E0 1D)
        0xE5 => WinKeyMapping::scancode(0xA1, 0x36, false), // RShift
        0xE6 => WinKeyMapping::scancode(0xA5, 0x38, true),  // RAlt (E0 38)
        0xE7 => WinKeyMapping::scancode(0x5C, 0x5C, true),  // RWin (E0 5C)
        _ => return None,
    };
    Some(m)
}

/// Windows AT Set 1 hardware scan code paired with the `E0` extended-key flag
/// (`KEYEVENTF_EXTENDEDKEY` for `SendInput`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WinScanCode {
    pub code: u16,
    pub extended: bool,
}

impl WinScanCode {
    #[inline]
    pub const fn normal(code: u16) -> Self {
        Self {
            code,
            extended: false,
        }
    }

    #[inline]
    pub const fn extended(code: u16) -> Self {
        Self {
            code,
            extended: true,
        }
    }
}

/// Special Windows Set 1 prefix for the Pause/Break key (`E1 1D 45`).
pub const WIN_SCANCODE_PAUSE: u16 = 0xE11D;

#[derive(Clone, Copy)]
struct KeyMapEntry {
    hid: u8,
    win: Option<WinScanCode>,
    mac: Option<u16>,
    android: Option<u32>,
}

const fn entry(hid: u8, win: Option<WinScanCode>, mac: Option<u16>, android: Option<u32>) -> KeyMapEntry {
    KeyMapEntry {
        hid,
        win,
        mac,
        android,
    }
}

/// Canonical bijective mapping table across USB HID Page 0x07, Windows Set 1 ScanCode,
/// macOS `CGKeyCode` (Carbon `HIToolbox/Events.h`), and Android `KeyEvent.KEYCODE_*`.
const KEY_MAP_TABLE: &[KeyMapEntry] = &[
    // Letters A..Z (0x04..=0x1D)
    entry(0x04, Some(WinScanCode::normal(0x1E)), Some(0x00), Some(29)), // A
    entry(0x05, Some(WinScanCode::normal(0x30)), Some(0x0B), Some(30)), // B
    entry(0x06, Some(WinScanCode::normal(0x2E)), Some(0x08), Some(31)), // C
    entry(0x07, Some(WinScanCode::normal(0x20)), Some(0x02), Some(32)), // D
    entry(0x08, Some(WinScanCode::normal(0x12)), Some(0x0E), Some(33)), // E
    entry(0x09, Some(WinScanCode::normal(0x21)), Some(0x03), Some(34)), // F
    entry(0x0A, Some(WinScanCode::normal(0x22)), Some(0x05), Some(35)), // G
    entry(0x0B, Some(WinScanCode::normal(0x23)), Some(0x04), Some(36)), // H
    entry(0x0C, Some(WinScanCode::normal(0x17)), Some(0x22), Some(37)), // I
    entry(0x0D, Some(WinScanCode::normal(0x24)), Some(0x26), Some(38)), // J
    entry(0x0E, Some(WinScanCode::normal(0x25)), Some(0x28), Some(39)), // K
    entry(0x0F, Some(WinScanCode::normal(0x26)), Some(0x25), Some(40)), // L
    entry(0x10, Some(WinScanCode::normal(0x32)), Some(0x2E), Some(41)), // M
    entry(0x11, Some(WinScanCode::normal(0x31)), Some(0x2D), Some(42)), // N
    entry(0x12, Some(WinScanCode::normal(0x18)), Some(0x1F), Some(43)), // O
    entry(0x13, Some(WinScanCode::normal(0x19)), Some(0x23), Some(44)), // P
    entry(0x14, Some(WinScanCode::normal(0x10)), Some(0x0C), Some(45)), // Q
    entry(0x15, Some(WinScanCode::normal(0x13)), Some(0x0F), Some(46)), // R
    entry(0x16, Some(WinScanCode::normal(0x1F)), Some(0x01), Some(47)), // S
    entry(0x17, Some(WinScanCode::normal(0x14)), Some(0x11), Some(48)), // T
    entry(0x18, Some(WinScanCode::normal(0x16)), Some(0x20), Some(49)), // U
    entry(0x19, Some(WinScanCode::normal(0x2F)), Some(0x09), Some(50)), // V
    entry(0x1A, Some(WinScanCode::normal(0x11)), Some(0x0D), Some(51)), // W
    entry(0x1B, Some(WinScanCode::normal(0x2D)), Some(0x07), Some(52)), // X
    entry(0x1C, Some(WinScanCode::normal(0x15)), Some(0x10), Some(53)), // Y
    entry(0x1D, Some(WinScanCode::normal(0x2C)), Some(0x06), Some(54)), // Z
    // Top-row Digits 1..0 (0x1E..=0x27)
    entry(0x1E, Some(WinScanCode::normal(0x02)), Some(0x12), Some(8)),  // 1
    entry(0x1F, Some(WinScanCode::normal(0x03)), Some(0x13), Some(9)),  // 2
    entry(0x20, Some(WinScanCode::normal(0x04)), Some(0x14), Some(10)), // 3
    entry(0x21, Some(WinScanCode::normal(0x05)), Some(0x15), Some(11)), // 4
    entry(0x22, Some(WinScanCode::normal(0x06)), Some(0x17), Some(12)), // 5
    entry(0x23, Some(WinScanCode::normal(0x07)), Some(0x16), Some(13)), // 6
    entry(0x24, Some(WinScanCode::normal(0x08)), Some(0x1A), Some(14)), // 7
    entry(0x25, Some(WinScanCode::normal(0x09)), Some(0x1C), Some(15)), // 8
    entry(0x26, Some(WinScanCode::normal(0x0A)), Some(0x19), Some(16)), // 9
    entry(0x27, Some(WinScanCode::normal(0x0B)), Some(0x1D), Some(7)),  // 0
    // Control, Whitespace & Punctuation (0x28..=0x39)
    entry(0x28, Some(WinScanCode::normal(0x1C)), Some(0x24), Some(66)),  // Enter
    entry(0x29, Some(WinScanCode::normal(0x01)), Some(0x35), Some(111)), // Escape
    entry(0x2A, Some(WinScanCode::normal(0x0E)), Some(0x33), Some(67)),  // Backspace (Android DEL)
    entry(0x2B, Some(WinScanCode::normal(0x0F)), Some(0x30), Some(61)),  // Tab
    entry(0x2C, Some(WinScanCode::normal(0x39)), Some(0x31), Some(62)),  // Space
    entry(0x2D, Some(WinScanCode::normal(0x0C)), Some(0x1B), Some(69)),  // Minus
    entry(0x2E, Some(WinScanCode::normal(0x0D)), Some(0x18), Some(70)),  // Equal
    entry(0x2F, Some(WinScanCode::normal(0x1A)), Some(0x21), Some(71)),  // LeftBracket
    entry(0x30, Some(WinScanCode::normal(0x1B)), Some(0x1E), Some(72)),  // RightBracket
    entry(0x31, Some(WinScanCode::normal(0x2B)), Some(0x2A), Some(73)),  // Backslash
    entry(0x33, Some(WinScanCode::normal(0x27)), Some(0x29), Some(74)),  // Semicolon
    entry(0x34, Some(WinScanCode::normal(0x28)), Some(0x27), Some(75)),  // Quote
    entry(0x35, Some(WinScanCode::normal(0x29)), Some(0x32), Some(68)),  // Grave
    entry(0x36, Some(WinScanCode::normal(0x33)), Some(0x2B), Some(55)),  // Comma
    entry(0x37, Some(WinScanCode::normal(0x34)), Some(0x2F), Some(56)),  // Period
    entry(0x38, Some(WinScanCode::normal(0x35)), Some(0x2C), Some(76)),  // Slash
    entry(0x39, Some(WinScanCode::normal(0x3A)), Some(0x39), Some(115)), // CapsLock
    // Function Keys F1..F12 (0x3A..=0x45)
    entry(0x3A, Some(WinScanCode::normal(0x3B)), Some(0x7A), Some(131)), // F1
    entry(0x3B, Some(WinScanCode::normal(0x3C)), Some(0x78), Some(132)), // F2
    entry(0x3C, Some(WinScanCode::normal(0x3D)), Some(0x63), Some(133)), // F3
    entry(0x3D, Some(WinScanCode::normal(0x3E)), Some(0x76), Some(134)), // F4
    entry(0x3E, Some(WinScanCode::normal(0x3F)), Some(0x60), Some(135)), // F5
    entry(0x3F, Some(WinScanCode::normal(0x40)), Some(0x61), Some(136)), // F6
    entry(0x40, Some(WinScanCode::normal(0x41)), Some(0x62), Some(137)), // F7
    entry(0x41, Some(WinScanCode::normal(0x42)), Some(0x64), Some(138)), // F8
    entry(0x42, Some(WinScanCode::normal(0x43)), Some(0x65), Some(139)), // F9
    entry(0x43, Some(WinScanCode::normal(0x44)), Some(0x6D), Some(140)), // F10
    entry(0x44, Some(WinScanCode::normal(0x57)), Some(0x67), Some(141)), // F11
    entry(0x45, Some(WinScanCode::normal(0x58)), Some(0x6F), Some(142)), // F12
    // System & Navigation Cluster (0x46..=0x52)
    entry(0x46, Some(WinScanCode::extended(0x37)), Some(0x69), Some(120)), // PrintScreen (E0 37 / Mac F13 / SYSRQ)
    entry(0x47, Some(WinScanCode::normal(0x46)), Some(0x6B), Some(116)),   // ScrollLock (Mac F14)
    entry(0x48, Some(WinScanCode::normal(WIN_SCANCODE_PAUSE)), Some(0x71), Some(121)), // Pause (E1 1D 45 / Mac F15 / BREAK)
    entry(0x49, Some(WinScanCode::extended(0x52)), Some(0x72), Some(124)), // Insert (E0 52 / Mac Help)
    entry(0x4A, Some(WinScanCode::extended(0x47)), Some(0x73), Some(122)), // Home (E0 47)
    entry(0x4B, Some(WinScanCode::extended(0x49)), Some(0x74), Some(92)),  // PageUp (E0 49)
    entry(0x4C, Some(WinScanCode::extended(0x53)), Some(0x75), Some(112)), // Delete (E0 53 / Android FORWARD_DEL)
    entry(0x4D, Some(WinScanCode::extended(0x4F)), Some(0x77), Some(123)), // End (E0 4F)
    entry(0x4E, Some(WinScanCode::extended(0x51)), Some(0x79), Some(93)),  // PageDown (E0 51)
    entry(0x4F, Some(WinScanCode::extended(0x4D)), Some(0x7C), Some(22)),  // ArrowRight (E0 4D / DPAD_RIGHT)
    entry(0x50, Some(WinScanCode::extended(0x4B)), Some(0x7B), Some(21)),  // ArrowLeft (E0 4B / DPAD_LEFT)
    entry(0x51, Some(WinScanCode::extended(0x50)), Some(0x7D), Some(20)),  // ArrowDown (E0 50 / DPAD_DOWN)
    entry(0x52, Some(WinScanCode::extended(0x48)), Some(0x7E), Some(19)),  // ArrowUp (E0 48 / DPAD_UP)
    // Keypad / Numpad (0x53..=0x67)
    entry(0x53, Some(WinScanCode::normal(0x45)), Some(0x47), Some(143)),   // NumLock / Mac KeypadClear
    entry(0x54, Some(WinScanCode::extended(0x35)), Some(0x4B), Some(154)), // KP Divide (E0 35)
    entry(0x55, Some(WinScanCode::normal(0x37)), Some(0x43), Some(155)),   // KP Multiply
    entry(0x56, Some(WinScanCode::normal(0x4A)), Some(0x4E), Some(156)),   // KP Minus
    entry(0x57, Some(WinScanCode::normal(0x4E)), Some(0x45), Some(157)),   // KP Plus
    entry(0x58, Some(WinScanCode::extended(0x1C)), Some(0x4C), Some(160)), // KP Enter (E0 1C)
    entry(0x59, Some(WinScanCode::normal(0x4F)), Some(0x53), Some(145)),   // KP 1
    entry(0x5A, Some(WinScanCode::normal(0x50)), Some(0x54), Some(146)),   // KP 2
    entry(0x5B, Some(WinScanCode::normal(0x51)), Some(0x55), Some(147)),   // KP 3
    entry(0x5C, Some(WinScanCode::normal(0x4B)), Some(0x56), Some(148)),   // KP 4
    entry(0x5D, Some(WinScanCode::normal(0x4C)), Some(0x57), Some(149)),   // KP 5
    entry(0x5E, Some(WinScanCode::normal(0x4D)), Some(0x58), Some(150)),   // KP 6
    entry(0x5F, Some(WinScanCode::normal(0x47)), Some(0x59), Some(151)),   // KP 7
    entry(0x60, Some(WinScanCode::normal(0x48)), Some(0x5B), Some(152)),   // KP 8
    entry(0x61, Some(WinScanCode::normal(0x49)), Some(0x5C), Some(153)),   // KP 9
    entry(0x62, Some(WinScanCode::normal(0x52)), Some(0x52), Some(144)),   // KP 0
    entry(0x63, Some(WinScanCode::normal(0x53)), Some(0x41), Some(158)),   // KP Period
    entry(0x64, Some(WinScanCode::normal(0x56)), Some(0x0A), None),        // ISO Non-US Backslash / Mac ISO Section
    entry(0x65, Some(WinScanCode::extended(0x5D)), Some(0x6E), Some(82)),  // Application / Context Menu (E0 5D)
    entry(0x67, Some(WinScanCode::normal(0x59)), Some(0x51), Some(161)),   // KP Equal
    // Modifiers (0xE0..=0xE7)
    entry(0xE0, Some(WinScanCode::normal(0x1D)), Some(0x3B), Some(113)),   // Left Control
    entry(0xE1, Some(WinScanCode::normal(0x2A)), Some(0x38), Some(59)),    // Left Shift
    entry(0xE2, Some(WinScanCode::normal(0x38)), Some(0x3A), Some(57)),    // Left Alt / Option
    entry(0xE3, Some(WinScanCode::extended(0x5B)), Some(0x37), Some(117)), // Left GUI / Win / Cmd (E0 5B)
    entry(0xE4, Some(WinScanCode::extended(0x1D)), Some(0x3E), Some(114)), // Right Control (E0 1D)
    entry(0xE5, Some(WinScanCode::normal(0x36)), Some(0x3C), Some(60)),    // Right Shift
    entry(0xE6, Some(WinScanCode::extended(0x38)), Some(0x3D), Some(58)),  // Right Alt / AltGr / ROption (E0 38)
    entry(0xE7, Some(WinScanCode::extended(0x5C)), Some(0x36), Some(118)), // Right GUI / RWin / RCmd (E0 5C)
];

const fn build_hid_to_win() -> [Option<WinScanCode>; 256] {
    let mut table = [None; 256];
    let mut i = 0;
    while i < KEY_MAP_TABLE.len() {
        let e = KEY_MAP_TABLE[i];
        assert!(table[e.hid as usize].is_none(), "duplicate HID entry in KEY_MAP_TABLE");
        table[e.hid as usize] = e.win;
        i += 1;
    }
    table
}

const fn build_win_normal_to_hid() -> [Option<HidKeyCode>; 128] {
    let mut table = [None; 128];
    let mut i = 0;
    while i < KEY_MAP_TABLE.len() {
        let e = KEY_MAP_TABLE[i];
        if let Some(sc) = e.win {
            if !sc.extended && sc.code < 128 {
                assert!(
                    table[sc.code as usize].is_none(),
                    "duplicate Windows normal scancode"
                );
                table[sc.code as usize] = Some(HidKeyCode(e.hid));
            }
        }
        i += 1;
    }
    table
}

const fn build_win_ext_to_hid() -> [Option<HidKeyCode>; 128] {
    let mut table = [None; 128];
    let mut i = 0;
    while i < KEY_MAP_TABLE.len() {
        let e = KEY_MAP_TABLE[i];
        if let Some(sc) = e.win {
            if sc.extended && sc.code < 128 {
                assert!(
                    table[sc.code as usize].is_none(),
                    "duplicate Windows extended scancode"
                );
                table[sc.code as usize] = Some(HidKeyCode(e.hid));
            }
        }
        i += 1;
    }
    table
}

const fn build_hid_to_mac() -> [Option<u16>; 256] {
    let mut table = [None; 256];
    let mut i = 0;
    while i < KEY_MAP_TABLE.len() {
        let e = KEY_MAP_TABLE[i];
        table[e.hid as usize] = e.mac;
        i += 1;
    }
    table
}

const fn build_mac_to_hid() -> [Option<HidKeyCode>; 128] {
    let mut table = [None; 128];
    let mut i = 0;
    while i < KEY_MAP_TABLE.len() {
        let e = KEY_MAP_TABLE[i];
        if let Some(code) = e.mac {
            assert!((code as usize) < 128, "macOS CGKeyCode exceeds LUT range");
            assert!(
                table[code as usize].is_none(),
                "duplicate macOS CGKeyCode"
            );
            table[code as usize] = Some(HidKeyCode(e.hid));
        }
        i += 1;
    }
    table
}

const fn build_hid_to_android() -> [Option<u32>; 256] {
    let mut table = [None; 256];
    let mut i = 0;
    while i < KEY_MAP_TABLE.len() {
        let e = KEY_MAP_TABLE[i];
        table[e.hid as usize] = e.android;
        i += 1;
    }
    table
}

const fn build_android_to_hid() -> [Option<HidKeyCode>; 256] {
    let mut table = [None; 256];
    let mut i = 0;
    while i < KEY_MAP_TABLE.len() {
        let e = KEY_MAP_TABLE[i];
        if let Some(code) = e.android {
            assert!((code as usize) < 256, "Android KeyCode exceeds LUT range");
            assert!(
                table[code as usize].is_none(),
                "duplicate Android KeyCode"
            );
            table[code as usize] = Some(HidKeyCode(e.hid));
        }
        i += 1;
    }
    table
}

const HID_TO_WIN: [Option<WinScanCode>; 256] = build_hid_to_win();
const WIN_NORMAL_TO_HID: [Option<HidKeyCode>; 128] = build_win_normal_to_hid();
const WIN_EXT_TO_HID: [Option<HidKeyCode>; 128] = build_win_ext_to_hid();
const HID_TO_MAC: [Option<u16>; 256] = build_hid_to_mac();
const MAC_TO_HID: [Option<HidKeyCode>; 128] = build_mac_to_hid();
const HID_TO_ANDROID: [Option<u32>; 256] = build_hid_to_android();
const ANDROID_TO_HID: [Option<HidKeyCode>; 256] = build_android_to_hid();

/// O(1) compile-time LUT: USB HID Usage ID (Page 0x07) -> Windows Set 1 ScanCode.
#[inline]
pub const fn hid_to_win_scancode(hid: HidKeyCode) -> Option<WinScanCode> {
    HID_TO_WIN[hid.0 as usize]
}

/// O(1) compile-time LUT: Windows Set 1 ScanCode -> USB HID Usage ID (Page 0x07).
#[inline]
pub const fn win_scancode_to_hid(scan: WinScanCode) -> Option<HidKeyCode> {
    if !scan.extended && scan.code == WIN_SCANCODE_PAUSE {
        return Some(hid::PAUSE);
    }
    if scan.code >= 128 {
        return None;
    }
    if scan.extended {
        WIN_EXT_TO_HID[scan.code as usize]
    } else {
        WIN_NORMAL_TO_HID[scan.code as usize]
    }
}

/// O(1) compile-time LUT: USB HID Usage ID (Page 0x07) -> macOS `CGKeyCode`.
#[inline]
pub const fn hid_to_mac_keycode(hid: HidKeyCode) -> Option<u16> {
    HID_TO_MAC[hid.0 as usize]
}

/// O(1) compile-time LUT: macOS `CGKeyCode` -> USB HID Usage ID (Page 0x07).
#[inline]
pub const fn mac_keycode_to_hid(keycode: u16) -> Option<HidKeyCode> {
    if keycode >= 128 {
        return None;
    }
    MAC_TO_HID[keycode as usize]
}

/// O(1) compile-time LUT: USB HID Usage ID (Page 0x07) -> Android `KeyEvent.KEYCODE_*`.
#[inline]
pub const fn hid_to_android_keycode(hid: HidKeyCode) -> Option<u32> {
    HID_TO_ANDROID[hid.0 as usize]
}

/// O(1) compile-time LUT: Android `KeyEvent.KEYCODE_*` -> USB HID Usage ID (Page 0x07).
#[inline]
pub const fn android_keycode_to_hid(keycode: u32) -> Option<HidKeyCode> {
    if keycode >= 256 {
        return None;
    }
    ANDROID_TO_HID[keycode as usize]
}

/// A single normalized HID key press or release transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyTransition {
    pub hid: HidKeyCode,
    pub pressed: bool,
}

impl KeyTransition {
    #[inline]
    pub const fn new(hid: HidKeyCode, pressed: bool) -> Self {
        Self { hid, pressed }
    }
}

/// Zero-allocation stack-allocated batch of up to `N` key transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyTransitionBatch<const N: usize> {
    items: [KeyTransition; N],
    len: usize,
}

impl<const N: usize> KeyTransitionBatch<N> {
    #[inline]
    pub const fn empty() -> Self {
        Self {
            items: [KeyTransition {
                hid: HidKeyCode(0),
                pressed: false,
            }; N],
            len: 0,
        }
    }

    #[inline]
    pub fn push(&mut self, transition: KeyTransition) {
        if self.len < N {
            self.items[self.len] = transition;
            self.len += 1;
        }
    }

    #[inline]
    pub fn as_slice(&self) -> &[KeyTransition] {
        &self.items[..self.len]
    }

    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// Operating system pairing direction for modifier remapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemapDirection {
    /// macOS Client controlling a Windows Host.
    MacToWin,
    /// Windows Client controlling a macOS Host.
    WinToMac,
    /// Identical OS family (no cross-OS modifier swap).
    SamePlatform,
}

/// Stateful cross-platform modifier remapper supporting all 3 `ModifierMappingProfile`s
/// with zero heap allocation and stuck-key immunity across runtime profile hot-swaps.
#[derive(Debug, Clone, Copy)]
pub struct ModifierRemapper {
    profile: ModifierMappingProfile,
    direction: RemapDirection,
    /// Tracks the exact remapped HID emitted for each physical modifier `0xE0..=0xE7`
    /// while held, guaranteeing matching release even if profile changes mid-hold.
    held_modifier_emitted: [Option<HidKeyCode>; 8],
    /// Tracks whether a `Cmd+Tab` (Mac->Win) or `Alt+Tab` (Win->Mac) temporary
    /// window-switcher swap is currently engaged for Left (`[0]`) or Right (`[1]`) side.
    switcher_engaged: [bool; 2],
}

impl ModifierRemapper {
    #[inline]
    pub const fn new(profile: ModifierMappingProfile, direction: RemapDirection) -> Self {
        Self {
            profile,
            direction,
            held_modifier_emitted: [None; 8],
            switcher_engaged: [false, false],
        }
    }

    #[inline]
    pub const fn profile(&self) -> ModifierMappingProfile {
        self.profile
    }

    #[inline]
    pub const fn direction(&self) -> RemapDirection {
        self.direction
    }

    #[inline]
    pub fn set_profile(&mut self, profile: ModifierMappingProfile) {
        self.profile = profile;
    }

    #[inline]
    pub fn set_direction(&mut self, direction: RemapDirection) {
        self.direction = direction;
    }

    #[inline]
    pub fn reset(&mut self) {
        self.held_modifier_emitted = [None; 8];
        self.switcher_engaged = [false, false];
    }

    /// Stateless single-key base mapping for the configured profile and direction.
    ///
    /// Note: for `ModifierMappingProfile::CmdToAltSwap`, the base mapping follows
    /// `ProductivitySwap` (`Cmd <-> Ctrl`, `Ctrl -> Win` / `Win -> Ctrl`), while
    /// `process_key()` additionally performs stateful `Cmd+Tab <-> Alt+Tab` translation.
    #[inline]
    pub const fn remap_key_base(&self, key: HidKeyCode) -> HidKeyCode {
        match (self.direction, self.profile) {
            (RemapDirection::SamePlatform, _) => key,
            (_, ModifierMappingProfile::RawGamePassthrough) => key,
            (
                RemapDirection::MacToWin | RemapDirection::WinToMac,
                ModifierMappingProfile::ProductivitySwap | ModifierMappingProfile::CmdToAltSwap,
            ) => match key.0 {
                // Mac Cmd (0xE3/0xE7) <-> Win Ctrl (0xE0/0xE4)
                // Mac Ctrl (0xE0/0xE4) -> Win Win (0xE3/0xE7)
                // Win Ctrl (0xE0/0xE4) -> Mac Cmd (0xE3/0xE7)
                // Win Win (0xE3/0xE7) -> Mac Ctrl (0xE0/0xE4)
                0xE3 => hid::LEFT_CONTROL,
                0xE7 => hid::RIGHT_CONTROL,
                0xE0 => hid::LEFT_GUI,
                0xE4 => hid::RIGHT_GUI,
                // Option (0xE2/0xE6) <-> Alt (0xE2/0xE6)
                _ => key,
            },
        }
    }

    /// Processes a physical key press/release and returns up to 5 resulting normalized
    /// HID transitions (zero heap allocation).
    pub fn process_key(&mut self, key: HidKeyCode, pressed: bool) -> KeyTransitionBatch<5> {
        let mut out = KeyTransitionBatch::<5>::empty();

        // Physical modifier keys occupy 0xE0..=0xE7.
        if key.0 >= 0xE0 && key.0 <= 0xE7 {
            let mod_idx = (key.0 - 0xE0) as usize;
            if pressed {
                let emitted = if let Some(existing) = self.held_modifier_emitted[mod_idx] {
                    existing
                } else {
                    let mapped = self.remap_key_base(key);
                    self.held_modifier_emitted[mod_idx] = Some(mapped);
                    mapped
                };
                out.push(KeyTransition::new(emitted, true));
            } else {
                // Clear window-switcher state if the trigger modifier is released.
                self.clear_switcher_if_trigger(key);
                let emitted = self.held_modifier_emitted[mod_idx]
                    .take()
                    .unwrap_or_else(|| self.remap_key_base(key));
                // Avoid prematurely releasing an emitted modifier if another physical modifier
                // is currently holding the exact same emitted HID (e.g. LOption + LCmd+Tab).
                if !self.is_emitted_by_other_mod(mod_idx, emitted) {
                    out.push(KeyTransition::new(emitted, false));
                }
            }
            return out;
        }

        // Stateful Cmd+Tab (Mac->Win -> Alt+Tab) / Alt+Tab (Win->Mac -> Cmd+Tab) overlay.
        if self.profile == ModifierMappingProfile::CmdToAltSwap && key == hid::TAB && pressed {
            match self.direction {
                RemapDirection::MacToWin => {
                    // Check Left Cmd (0xE3, idx 3) and Right Cmd (0xE7, idx 7).
                    self.engage_switcher_side(3, 0, hid::LEFT_ALT, &mut out);
                    self.engage_switcher_side(7, 1, hid::RIGHT_ALT, &mut out);
                }
                RemapDirection::WinToMac => {
                    // Check Left Alt (0xE2, idx 2) and Right Alt (0xE6, idx 6).
                    self.engage_switcher_side(2, 0, hid::LEFT_GUI, &mut out);
                    self.engage_switcher_side(6, 1, hid::RIGHT_GUI, &mut out);
                }
                RemapDirection::SamePlatform => {}
            }
        }

        out.push(KeyTransition::new(key, pressed));
        out
    }

    /// Returns whether a physical modifier key (`0xE0..=0xE7`) is currently tracked as held.
    #[inline]
    pub fn is_physical_modifier_held(&self, key: HidKeyCode) -> bool {
        if key.0 >= 0xE0 && key.0 <= 0xE7 {
            self.held_modifier_emitted[(key.0 - 0xE0) as usize].is_some()
        } else {
            false
        }
    }

    /// Releases every currently held remapped modifier exactly once and resets internal state.
    pub fn release_all_held(&mut self) -> KeyTransitionBatch<8> {
        let mut out = KeyTransitionBatch::<8>::empty();
        for idx in (0..8).rev() {
            if let Some(emitted) = self.held_modifier_emitted[idx].take() {
                if !out.as_slice().iter().any(|t| t.hid == emitted) {
                    out.push(KeyTransition::new(emitted, false));
                }
            }
        }
        self.switcher_engaged = [false, false];
        out
    }

    #[inline]
    fn is_emitted_by_other_mod(&self, exclude_idx: usize, hid: HidKeyCode) -> bool {
        let mut i = 0;
        while i < 8 {
            if i != exclude_idx {
                if let Some(other) = self.held_modifier_emitted[i] {
                    if other == hid {
                        return true;
                    }
                }
            }
            i += 1;
        }
        false
    }

    fn engage_switcher_side(
        &mut self,
        mod_idx: usize,
        side: usize,
        target_mod: HidKeyCode,
        out: &mut KeyTransitionBatch<5>,
    ) {
        if !self.switcher_engaged[side] {
            if let Some(prev_emitted) = self.held_modifier_emitted[mod_idx] {
                if prev_emitted != target_mod {
                    if !self.is_emitted_by_other_mod(mod_idx, prev_emitted) {
                        out.push(KeyTransition::new(prev_emitted, false));
                    }
                    if !self.is_emitted_by_other_mod(mod_idx, target_mod) {
                        out.push(KeyTransition::new(target_mod, true));
                    }
                    self.held_modifier_emitted[mod_idx] = Some(target_mod);
                }
                self.switcher_engaged[side] = true;
            }
        }
    }

    fn clear_switcher_if_trigger(&mut self, key: HidKeyCode) {
        match (self.direction, key.0) {
            (RemapDirection::MacToWin, 0xE3) | (RemapDirection::WinToMac, 0xE2) => {
                self.switcher_engaged[0] = false;
            }
            (RemapDirection::MacToWin, 0xE7) | (RemapDirection::WinToMac, 0xE6) => {
                self.switcher_engaged[1] = false;
            }
            _ => {}
        }
    }
}

/// Bitmask constants for host lock-key state synchronization (`INPUT_SYNC_LOCK_STATE`).
pub const LOCK_KEY_CAPS_LOCK: u8 = 0x01;
pub const LOCK_KEY_NUM_LOCK: u8 = 0x02;
pub const LOCK_KEY_SCROLL_LOCK: u8 = 0x04;

/// Computes the exact CapsLock pulse needed on the Host to align its toggle state
/// (`host_on`) with the Client's desired state (`desired_on`).
#[inline]
pub const fn reconcile_caps_lock_state(
    desired_on: bool,
    host_on: bool,
) -> Option<[KeyTransition; 2]> {
    if desired_on == host_on {
        None
    } else {
        Some([
            KeyTransition::new(hid::CAPS_LOCK, true),
            KeyTransition::new(hid::CAPS_LOCK, false),
        ])
    }
}

/// MacBook `Fn`-layer key pairs where releasing `Fn` before the physical key causes macOS
/// to deliver `keyDown` for one HID and `keyUp` for its base/shifted twin.
#[inline]
pub const fn mac_fn_pair_partner(hid_code: HidKeyCode) -> Option<HidKeyCode> {
    match hid_code.0 {
        0x4A => Some(hid::ARROW_LEFT),  // Home <-> Left Arrow
        0x50 => Some(hid::HOME),        // Left Arrow <-> Home
        0x4D => Some(hid::ARROW_RIGHT), // End <-> Right Arrow
        0x4F => Some(hid::END),         // Right Arrow <-> End
        0x4B => Some(hid::ARROW_UP),    // PageUp <-> Up Arrow
        0x52 => Some(hid::PAGE_UP),     // Up Arrow <-> PageUp
        0x4E => Some(hid::ARROW_DOWN),  // PageDown <-> Down Arrow
        0x51 => Some(hid::PAGE_DOWN),   // Down Arrow <-> PageDown
        0x4C => Some(hid::BACKSPACE),   // Forward Delete <-> Backspace
        0x2A => Some(hid::DELETE),      // Backspace <-> Forward Delete
        0x58 => Some(hid::ENTER),       // Keypad Enter <-> Return
        0x28 => Some(hid::KP_ENTER),    // Return <-> Keypad Enter
        _ => None,
    }
}

/// macOS `NSEvent.ModifierFlags` bit masks (device-independent & device-dependent).
pub mod mac_flags {
    pub const CAPS_LOCK: u64 = 0x0001_0000;
    pub const SHIFT: u64 = 0x0002_0000;
    pub const CONTROL: u64 = 0x0004_0000;
    pub const OPTION: u64 = 0x0008_0000;
    pub const COMMAND: u64 = 0x0010_0000;

    pub const DEV_LCTRL: u64 = 0x0001;
    pub const DEV_LSHIFT: u64 = 0x0002;
    pub const DEV_RSHIFT: u64 = 0x0004;
    pub const DEV_LCMD: u64 = 0x0008;
    pub const DEV_RCMD: u64 = 0x0010;
    pub const DEV_LALT: u64 = 0x0020;
    pub const DEV_RALT: u64 = 0x0040;
    pub const DEV_RCTRL: u64 = 0x2000;
}

/// Unified zero-allocation macOS -> Remote OS keyboard input translator.
///
/// Combines:
/// - `mac_keycode_to_hid` physical key translation (`F1..=F12`, arrows, `Esc`, `Tab`, `Delete`,
///   `Home/End/PageUp/PageDown`, modifiers, keypad),
/// - `ModifierRemapper` (`ProductivitySwap` / `CmdToAltSwap` / `RawGamePassthrough`),
/// - MacBook `Fn`-layer release mismatch reconciliation (prevents stuck `Home/End/PgUp/PgDn/Delete`),
/// - Long-press key repeat forwarding for regular keys (suppresses modifier/CapsLock repeat),
/// - Robust `flagsChanged` handling (device-dependent masks + Cocoa fallback + missed-release drift cleanup),
/// - `MacCapsLockPulseSynthesizer` state tracking, and
/// - Ordered LIFO `release_all_held()` (releases non-modifiers before modifiers).
#[derive(Debug, Clone, Copy)]
pub struct KeyboardInputTranslator {
    remapper: ModifierRemapper,
    caps_synth: MacCapsLockPulseSynthesizer,
    held_non_modifiers: [u8; 32],
    held_non_mod_len: usize,
}

impl KeyboardInputTranslator {
    #[inline]
    pub const fn new(
        profile: ModifierMappingProfile,
        direction: RemapDirection,
        initial_caps_lock_on: bool,
    ) -> Self {
        Self {
            remapper: ModifierRemapper::new(profile, direction),
            caps_synth: MacCapsLockPulseSynthesizer::new(initial_caps_lock_on),
            held_non_modifiers: [0; 32],
            held_non_mod_len: 0,
        }
    }

    #[inline]
    pub const fn profile(&self) -> ModifierMappingProfile {
        self.remapper.profile()
    }

    #[inline]
    pub const fn direction(&self) -> RemapDirection {
        self.remapper.direction()
    }

    #[inline]
    pub fn set_profile(&mut self, profile: ModifierMappingProfile) {
        self.remapper.set_profile(profile);
    }

    #[inline]
    pub fn set_direction(&mut self, direction: RemapDirection) {
        self.remapper.set_direction(direction);
    }

    #[inline]
    pub const fn is_caps_lock_on(&self) -> bool {
        self.caps_synth.is_caps_lock_on()
    }

    /// Updates internal CapsLock tracker without emitting a pulse (e.g. paired with host
    /// `INPUT_SYNC_LOCK_STATE` on session connect or window focus regain).
    #[inline]
    pub fn sync_caps_lock(&mut self, caps_lock_on: bool) {
        self.caps_synth.sync_state(caps_lock_on);
    }

    #[inline]
    pub fn has_held_keys(&self) -> bool {
        if self.held_non_mod_len > 0 {
            return true;
        }
        for code in 0xE0..=0xE7u8 {
            if self.remapper.is_physical_modifier_held(HidKeyCode(code)) {
                return true;
            }
        }
        false
    }

    /// Translates a macOS `keyDown` / `keyUp` event (`CGKeyCode`) into zero or more normalized
    /// HID transitions ready for the remote Host.
    pub fn process_mac_key(
        &mut self,
        mac_keycode: u16,
        pressed: bool,
        is_repeat: bool,
    ) -> KeyTransitionBatch<8> {
        let mut out = KeyTransitionBatch::<8>::empty();
        let Some(hid_code) = mac_keycode_to_hid(mac_keycode) else {
            return out;
        };

        // Never forward synthetic key repeats for modifiers or CapsLock.
        if is_repeat && (hid_code == hid::CAPS_LOCK || (hid_code.0 >= 0xE0 && hid_code.0 <= 0xE7)) {
            return out;
        }

        if hid_code == hid::CAPS_LOCK {
            // Physical CapsLock is handled via `process_mac_flags_changed`; ignore raw down/up.
            return out;
        }

        if hid_code.0 >= 0xE0 && hid_code.0 <= 0xE7 {
            let batch = self.remapper.process_key(hid_code, pressed);
            for &t in batch.as_slice() {
                out.push(t);
            }
            return out;
        }

        if pressed {
            if !self.is_non_mod_held(hid_code.0) {
                self.push_non_mod(hid_code.0);
            }
            let batch = self.remapper.process_key(hid_code, true);
            for &t in batch.as_slice() {
                out.push(t);
            }
        } else if self.remove_non_mod(hid_code.0) {
            let batch = self.remapper.process_key(hid_code, false);
            for &t in batch.as_slice() {
                out.push(t);
            }
        } else if let Some(partner) = mac_fn_pair_partner(hid_code) {
            if self.remove_non_mod(partner.0) {
                let batch = self.remapper.process_key(partner, false);
                for &t in batch.as_slice() {
                    out.push(t);
                }
            } else {
                // Still forward keyUp for idempotency if keyDown happened before focus.
                out.push(KeyTransition::new(hid_code, false));
            }
        } else {
            out.push(KeyTransition::new(hid_code, false));
        }

        out
    }

    /// Translates a macOS `flagsChanged` event (`CGKeyCode` + raw `NSEvent.modifierFlags`).
    ///
    /// Handles:
    /// - CapsLock toggle synthesis (`Down(0x39)` + `Up(0x39)`),
    /// - Left/Right modifier resolution via device masks with Cocoa fallback for BT/3rd-party keyboards,
    /// - Drift cleanup whenever a modifier group flag drops to 0 after missed OS events.
    pub fn process_mac_flags_changed(
        &mut self,
        mac_keycode: u16,
        modifier_flags: u64,
    ) -> KeyTransitionBatch<12> {
        let mut out = KeyTransitionBatch::<12>::empty();

        // 1. CapsLock state transition (whether delivered with keycode 0x39 or combined).
        let now_caps = (modifier_flags & mac_flags::CAPS_LOCK) != 0;
        if let Some(pulse) = self.caps_synth.on_flags_changed(now_caps) {
            out.push(pulse[0]);
            out.push(pulse[1]);
        }

        // 2. Evaluate desired pressed state for all 8 physical modifiers using device masks
        //    with device-independent Cocoa fallback when device bits are zero.
        let mods: [(u16, HidKeyCode, u64, u64, u64); 8] = [
            (0x3B, hid::LEFT_CONTROL, mac_flags::DEV_LCTRL, mac_flags::DEV_RCTRL, mac_flags::CONTROL),
            (0x3E, hid::RIGHT_CONTROL, mac_flags::DEV_RCTRL, mac_flags::DEV_LCTRL, mac_flags::CONTROL),
            (0x38, hid::LEFT_SHIFT, mac_flags::DEV_LSHIFT, mac_flags::DEV_RSHIFT, mac_flags::SHIFT),
            (0x3C, hid::RIGHT_SHIFT, mac_flags::DEV_RSHIFT, mac_flags::DEV_LSHIFT, mac_flags::SHIFT),
            (0x3A, hid::LEFT_ALT, mac_flags::DEV_LALT, mac_flags::DEV_RALT, mac_flags::OPTION),
            (0x3D, hid::RIGHT_ALT, mac_flags::DEV_RALT, mac_flags::DEV_LALT, mac_flags::OPTION),
            (0x37, hid::LEFT_GUI, mac_flags::DEV_LCMD, mac_flags::DEV_RCMD, mac_flags::COMMAND),
            (0x36, hid::RIGHT_GUI, mac_flags::DEV_RCMD, mac_flags::DEV_LCMD, mac_flags::COMMAND),
        ];

        for (kc, hid_code, dev_mask, peer_dev_mask, group_mask) in mods {
            let group_on = (modifier_flags & group_mask) != 0;
            let dev_on = (modifier_flags & dev_mask) != 0;
            let peer_on = (modifier_flags & peer_dev_mask) != 0;
            let was_held = self.remapper.is_physical_modifier_held(hid_code);

            let desired_down = if !group_on {
                // Group flag is definitely off -> force release even if a prior up event was dropped.
                false
            } else if dev_on {
                true
            } else if peer_on {
                // Peer side accounts for the active group flag; this side is not down.
                false
            } else if mac_keycode == kc {
                // Third-party/BT keyboard or synthetic CGEvent without lower-16-bit device mask:
                // trust the Cocoa group bit for the modifier key that actually triggered flagsChanged.
                true
            } else {
                was_held
            };

            if desired_down != was_held {
                let batch = self.remapper.process_key(hid_code, desired_down);
                for &t in batch.as_slice() {
                    out.push(t);
                }
            }
        }

        out
    }

    /// Releases every currently held key in strict LIFO order (non-modifiers first, then
    /// remapped modifiers last) and clears internal held state.
    pub fn release_all_held(&mut self) -> KeyTransitionBatch<40> {
        let mut out = KeyTransitionBatch::<40>::empty();
        while self.held_non_mod_len > 0 {
            self.held_non_mod_len -= 1;
            let code = self.held_non_modifiers[self.held_non_mod_len];
            self.held_non_modifiers[self.held_non_mod_len] = 0;
            out.push(KeyTransition::new(HidKeyCode(code), false));
        }
        let mod_releases = self.remapper.release_all_held();
        for &t in mod_releases.as_slice() {
            out.push(t);
        }
        out
    }

    #[inline]
    fn is_non_mod_held(&self, code: u8) -> bool {
        let mut i = 0;
        while i < self.held_non_mod_len {
            if self.held_non_modifiers[i] == code {
                return true;
            }
            i += 1;
        }
        false
    }

    #[inline]
    fn push_non_mod(&mut self, code: u8) {
        if self.held_non_mod_len < self.held_non_modifiers.len() {
            self.held_non_modifiers[self.held_non_mod_len] = code;
            self.held_non_mod_len += 1;
        }
    }

    #[inline]
    fn remove_non_mod(&mut self, code: u8) -> bool {
        let mut i = 0;
        while i < self.held_non_mod_len {
            if self.held_non_modifiers[i] == code {
                // Shift remaining entries left to preserve chronological press order.
                let mut j = i;
                while j + 1 < self.held_non_mod_len {
                    self.held_non_modifiers[j] = self.held_non_modifiers[j + 1];
                    j += 1;
                }
                self.held_non_mod_len -= 1;
                self.held_non_modifiers[self.held_non_mod_len] = 0;
                return true;
            }
            i += 1;
        }
        false
    }
}

/// Default 1ms deduplication window for Windows synthetic `LControl + RMenu` AltGr pairs.
pub const ALTGR_DEDUP_WINDOW_US: u64 = 1_000;

#[derive(Debug, Clone, Copy)]
struct PendingLctrl {
    pressed: bool,
    timestamp_us: u64,
}

/// Deduplicates Windows European-keyboard `AltGr` synthetic sequences, where the OS
/// injects a fake `LControl (0xE0)` immediately before `RMenu / RightAlt (0xE6)`
/// within 1ms (`<= 1000 us`), preventing spurious remote `Ctrl+Alt` chords.
#[derive(Debug, Clone, Copy)]
pub struct AltGrDeduplicator {
    window_us: u64,
    pending_lctrl: Option<PendingLctrl>,
    altgr_active: bool,
}

impl Default for AltGrDeduplicator {
    fn default() -> Self {
        Self::new()
    }
}

impl AltGrDeduplicator {
    #[inline]
    pub const fn new() -> Self {
        Self::with_window_us(ALTGR_DEDUP_WINDOW_US)
    }

    #[inline]
    pub const fn with_window_us(window_us: u64) -> Self {
        Self {
            window_us,
            pending_lctrl: None,
            altgr_active: false,
        }
    }

    #[inline]
    pub const fn has_pending(&self) -> bool {
        self.pending_lctrl.is_some()
    }

    #[inline]
    pub const fn is_altgr_active(&self) -> bool {
        self.altgr_active
    }

    #[inline]
    pub fn reset(&mut self) {
        self.pending_lctrl = None;
        self.altgr_active = false;
    }

    /// Processes a Windows keyboard transition at `timestamp_us`.
    /// Returns 0, 1, or 2 normalized transitions with zero heap allocation.
    pub fn process(
        &mut self,
        hid: HidKeyCode,
        pressed: bool,
        timestamp_us: u64,
    ) -> KeyTransitionBatch<2> {
        let mut out = KeyTransitionBatch::<2>::empty();

        if hid == hid::LEFT_CONTROL {
            // Buffer LControl Down always (might precede AltGr Down), and buffer
            // LControl Up when AltGr is currently active (might precede AltGr Up).
            if pressed || self.altgr_active {
                if let Some(prev) = self.pending_lctrl.replace(PendingLctrl {
                    pressed,
                    timestamp_us,
                }) {
                    out.push(KeyTransition::new(hid::LEFT_CONTROL, prev.pressed));
                }
                return out;
            }
            // Regular LControl Up while AltGr is not active: flush any pending first.
            if let Some(prev) = self.pending_lctrl.take() {
                out.push(KeyTransition::new(hid::LEFT_CONTROL, prev.pressed));
            }
            out.push(KeyTransition::new(hid::LEFT_CONTROL, false));
            return out;
        }

        if hid == hid::RIGHT_ALT {
            if let Some(prev) = self.pending_lctrl.take() {
                let within_window =
                    timestamp_us.saturating_sub(prev.timestamp_us) <= self.window_us;
                if within_window && prev.pressed == pressed {
                    // Confirmed Windows fake LControl + RMenu pair: suppress LControl.
                    self.altgr_active = pressed;
                    out.push(KeyTransition::new(hid::RIGHT_ALT, pressed));
                    return out;
                }
                // Outside 1ms window or mismatched edge: pending LControl was genuine.
                out.push(KeyTransition::new(hid::LEFT_CONTROL, prev.pressed));
            }
            self.altgr_active = pressed;
            out.push(KeyTransition::new(hid::RIGHT_ALT, pressed));
            return out;
        }

        // Any other key immediately flushes a buffered LControl so normal Ctrl+<key>
        // chords incur zero artificial latency.
        if let Some(prev) = self.pending_lctrl.take() {
            out.push(KeyTransition::new(hid::LEFT_CONTROL, prev.pressed));
        }
        out.push(KeyTransition::new(hid, pressed));
        out
    }

    /// Flushes a buffered `LControl` event once more than `window_us` (default 1ms)
    /// has elapsed without a matching `RightAlt` event.
    pub fn poll_expired(&mut self, now_us: u64) -> Option<KeyTransition> {
        if let Some(prev) = self.pending_lctrl {
            if now_us.saturating_sub(prev.timestamp_us) > self.window_us {
                self.pending_lctrl = None;
                return Some(KeyTransition::new(hid::LEFT_CONTROL, prev.pressed));
            }
        }
        None
    }
}

/// Converts macOS `NSEvent` `flagsChanged` CapsLock state transitions into standard
/// `KeyDown(0x39) + KeyUp(0x39)` pulses for the remote Host.
#[derive(Debug, Clone, Copy, Default)]
pub struct MacCapsLockPulseSynthesizer {
    caps_lock_on: bool,
}

impl MacCapsLockPulseSynthesizer {
    #[inline]
    pub const fn new(initial_caps_lock_on: bool) -> Self {
        Self {
            caps_lock_on: initial_caps_lock_on,
        }
    }

    #[inline]
    pub const fn is_caps_lock_on(&self) -> bool {
        self.caps_lock_on
    }

    /// Synchronizes internal CapsLock latch without emitting a pulse (e.g. on focus gain).
    #[inline]
    pub fn sync_state(&mut self, caps_lock_on: bool) {
        self.caps_lock_on = caps_lock_on;
    }

    /// Invoked on macOS `flagsChanged`. Emits `Some([Down(0x39), Up(0x39)])` whenever
    /// the `.capsLock` modifier flag changes state, and `None` otherwise.
    #[inline]
    pub fn on_flags_changed(&mut self, new_caps_lock_on: bool) -> Option<[KeyTransition; 2]> {
        if new_caps_lock_on == self.caps_lock_on {
            return None;
        }
        self.caps_lock_on = new_caps_lock_on;
        Some([
            KeyTransition::new(hid::CAPS_LOCK, true),
            KeyTransition::new(hid::CAPS_LOCK, false),
        ])
    }
}
