//! Zero-allocation `no_std` wire framing for Host Privacy Mode (`ControlFrameType::PrivacyScreenCtrl = 0x08`).
//!
//! Supports the 4 user-facing capabilities:
//! - `PrivacyMode::Off` (`不启用`)
//! - `PrivacyMode::DisplayOff` (`关闭显示屏` — blank/isolate physical monitors while capture continues)
//! - `PrivacyMode::Screensaver` (`隐私屏保` — full-screen local curtain excluded from capture)
//! - Custom screensaver styling & validated image config (`设置隐私屏保`)
//!
//! Also carries watchdog heartbeat/restore reason codes enforcing the `5000 ms` timeout and
//! `<= 500 ms` emergency restore SLA (`AGENTS.md` §4.5).

use crate::contract::ProtoError;
use crate::imp::wire::{SliceReader, SliceWriter};

/// Fixed 8-byte wire size for [`PrivacyCtrlFrame`].
pub const PRIVACY_CTRL_FRAME_BYTES: usize = 8;

/// Maximum encoded screensaver image payload transmitted over the live control channel (`2 MiB`).
pub const MAX_PRIVACY_SCREENSAVER_IMAGE_BYTES: usize = 2 * 1024 * 1024;

/// Default privacy watchdog heartbeat timeout (`5000 ms` per `AGENTS.md` §4.5).
pub const DEFAULT_PRIVACY_HEARTBEAT_TIMEOUT_MS: u16 = 5_000;

/// Flag bit: block unauthorized local physical keyboard/mouse input while privacy mode is active.
pub const PRIVACY_FLAG_BLOCK_LOCAL_INPUT: u8 = 0x01;
/// Flag bit: prefer Windows IDD virtual-display isolation for `DisplayOff` mode.
pub const PRIVACY_FLAG_PREFER_IDD_BLACKOUT: u8 = 0x02;
/// Flag bit: frame is a periodic watchdog keepalive heartbeat without changing visual style.
pub const PRIVACY_FLAG_HEARTBEAT_KEEPALIVE: u8 = 0x04;
/// Flag bit: frame is a Host -> Client status notification (including watchdog auto-exit).
pub const PRIVACY_FLAG_HOST_STATUS_REPORT: u8 = 0x08;

/// Active privacy mode on the controlled Host.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PrivacyMode {
    /// Disabled (`不启用`): physical monitors and local input operate normally.
    #[default]
    Off = 0,
    /// Blank physical displays (`关闭显示屏`) while virtual display / remote capture continues.
    DisplayOff = 1,
    /// Full-screen local privacy screensaver (`隐私屏保`) excluded from remote capture.
    Screensaver = 2,
}

impl PrivacyMode {
    #[inline]
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::Off),
            1 => Some(Self::DisplayOff),
            2 => Some(Self::Screensaver),
            _ => None,
        }
    }

    #[inline]
    pub const fn is_active(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// Visual theme/style rendered on the local host when `PrivacyMode::Screensaver` is active.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PrivacyScreensaverStyle {
    /// Deep obsidian shield curtain with subtle lock emblem.
    #[default]
    ObsidianShield = 0,
    /// Minimalist system maintenance / update notice screen.
    SystemMaintenance = 1,
    /// Calm dark gradient ambient wave curtain.
    FocusWave = 2,
    /// User-supplied custom image persisted locally and synced to the host.
    CustomImage = 3,
}

impl PrivacyScreensaverStyle {
    #[inline]
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::ObsidianShield),
            1 => Some(Self::SystemMaintenance),
            2 => Some(Self::FocusWave),
            3 => Some(Self::CustomImage),
            _ => None,
        }
    }
}

/// Wire reason code explaining why privacy mode exited or was forcibly revoked by watchdog.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PrivacyRestoreCode {
    #[default]
    None = 0,
    ManualDisable = 1,
    HeartbeatTimeout = 2,
    EmergencyCtrlAltDel = 3,
    EmergencyHotkey = 4,
    SecureDesktopSwitch = 5,
    SessionDisconnect = 6,
}

impl PrivacyRestoreCode {
    #[inline]
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::None),
            1 => Some(Self::ManualDisable),
            2 => Some(Self::HeartbeatTimeout),
            3 => Some(Self::EmergencyCtrlAltDel),
            4 => Some(Self::EmergencyHotkey),
            5 => Some(Self::SecureDesktopSwitch),
            6 => Some(Self::SessionDisconnect),
            _ => None,
        }
    }
}

/// Fixed-size 8-byte `no_std` control payload carried inside `ControlFrameType::PrivacyScreenCtrl`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrivacyCtrlFrame {
    pub mode: PrivacyMode,
    pub style: PrivacyScreensaverStyle,
    pub flags: u8,
    pub restore_code: PrivacyRestoreCode,
    pub heartbeat_timeout_ms: u16,
    pub revision: u16,
}

impl Default for PrivacyCtrlFrame {
    fn default() -> Self {
        Self {
            mode: PrivacyMode::Off,
            style: PrivacyScreensaverStyle::ObsidianShield,
            flags: PRIVACY_FLAG_BLOCK_LOCAL_INPUT | PRIVACY_FLAG_PREFER_IDD_BLACKOUT,
            restore_code: PrivacyRestoreCode::None,
            heartbeat_timeout_ms: DEFAULT_PRIVACY_HEARTBEAT_TIMEOUT_MS,
            revision: 0,
        }
    }
}

impl PrivacyCtrlFrame {
    /// Creates a client -> host mode-change command frame.
    #[inline]
    pub const fn command(
        mode: PrivacyMode,
        style: PrivacyScreensaverStyle,
        block_local_input: bool,
        revision: u16,
    ) -> Self {
        let mut flags = PRIVACY_FLAG_PREFER_IDD_BLACKOUT;
        if block_local_input {
            flags |= PRIVACY_FLAG_BLOCK_LOCAL_INPUT;
        }
        Self {
            mode,
            style,
            flags,
            restore_code: PrivacyRestoreCode::None,
            heartbeat_timeout_ms: DEFAULT_PRIVACY_HEARTBEAT_TIMEOUT_MS,
            revision,
        }
    }

    /// Creates a host -> client status/watchdog notification frame.
    #[inline]
    pub const fn status_report(
        mode: PrivacyMode,
        style: PrivacyScreensaverStyle,
        restore_code: PrivacyRestoreCode,
        revision: u16,
    ) -> Self {
        Self {
            mode,
            style,
            flags: PRIVACY_FLAG_HOST_STATUS_REPORT,
            restore_code,
            heartbeat_timeout_ms: DEFAULT_PRIVACY_HEARTBEAT_TIMEOUT_MS,
            revision,
        }
    }

    /// Packs the 3-byte compact state `(mode, style, flags)` into a `u32` suitable for
    /// live control input parameters (`a = mode | (style << 8) | (flags << 16)`).
    #[inline]
    pub const fn pack_compact_u32(&self) -> u32 {
        (self.mode as u32) | ((self.style as u32) << 8) | ((self.flags as u32) << 16)
    }

    /// Unpacks `(mode, style, flags)` from a compact `u32` live input argument.
    #[inline]
    pub const fn unpack_compact_u32(packed: u32) -> Option<(PrivacyMode, PrivacyScreensaverStyle, u8)> {
        let mode = match PrivacyMode::from_u8((packed & 0xFF) as u8) {
            Some(m) => m,
            None => return None,
        };
        let style = match PrivacyScreensaverStyle::from_u8(((packed >> 8) & 0xFF) as u8) {
            Some(s) => s,
            None => return None,
        };
        let flags = ((packed >> 16) & 0xFF) as u8;
        Some((mode, style, flags))
    }

    /// Encodes into `dst` (must be `>= 8` bytes) with zero heap allocations.
    #[inline]
    pub fn encode(&self, dst: &mut [u8]) -> Result<usize, ProtoError> {
        let mut w = SliceWriter::new(dst);
        w.write_u8(self.mode as u8)?;
        w.write_u8(self.style as u8)?;
        w.write_u8(self.flags)?;
        w.write_u8(self.restore_code as u8)?;
        w.write_u16_le(self.heartbeat_timeout_ms)?;
        w.write_u16_le(self.revision)?;
        Ok(w.written_len())
    }

    /// Decodes from `src` (`>= 8` bytes) with strict enum validation and zero heap allocations.
    #[inline]
    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut r = SliceReader::new(src);
        let raw_mode = r.read_u8()?;
        let raw_style = r.read_u8()?;
        let flags = r.read_u8()?;
        let raw_reason = r.read_u8()?;
        let heartbeat_timeout_ms = r.read_u16_le()?;
        let revision = r.read_u16_le()?;

        let mode = PrivacyMode::from_u8(raw_mode).ok_or(ProtoError::UnknownChannel(raw_mode))?;
        let style = PrivacyScreensaverStyle::from_u8(raw_style)
            .ok_or(ProtoError::UnknownChannel(raw_style))?;
        let restore_code = PrivacyRestoreCode::from_u8(raw_reason)
            .ok_or(ProtoError::UnknownChannel(raw_reason))?;

        Ok(Self {
            mode,
            style,
            flags,
            restore_code,
            heartbeat_timeout_ms: if heartbeat_timeout_ms == 0 {
                DEFAULT_PRIVACY_HEARTBEAT_TIMEOUT_MS
            } else {
                heartbeat_timeout_ms
            },
            revision,
        })
    }
}

/// Validates a screensaver image byte slice by magic header and size cap (`<= 2 MiB`),
/// returning the canonical file extension (`"png"`, `"jpg"`, `"bmp"`, `"webp"`) if valid.
#[inline]
pub fn validate_privacy_image_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() < 12 || bytes.len() > MAX_PRIVACY_SCREENSAVER_IMAGE_BYTES {
        return None;
    }
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some("png");
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("jpg");
    }
    if bytes.starts_with(b"BM") {
        return Some("bmp");
    }
    if &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    None
}
