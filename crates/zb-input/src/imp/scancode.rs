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

    pub const LEFT_CONTROL: HidKeyCode = HidKeyCode(0xE0);
    pub const LEFT_SHIFT: HidKeyCode = HidKeyCode(0xE1);
    pub const LEFT_ALT: HidKeyCode = HidKeyCode(0xE2);
    pub const LEFT_GUI: HidKeyCode = HidKeyCode(0xE3);
    pub const RIGHT_CONTROL: HidKeyCode = HidKeyCode(0xE4);
    pub const RIGHT_SHIFT: HidKeyCode = HidKeyCode(0xE5);
    pub const RIGHT_ALT: HidKeyCode = HidKeyCode(0xE6);
    pub const RIGHT_GUI: HidKeyCode = HidKeyCode(0xE7);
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
                out.push(KeyTransition::new(emitted, false));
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
                    out.push(KeyTransition::new(prev_emitted, false));
                    out.push(KeyTransition::new(target_mod, true));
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
