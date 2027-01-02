//! Live remote desktop host service for `zb-agent` (TCP/47990):
//! - Authenticates incoming client with the active 6-digit PIN (or unattended mode).
//! - Streams live screen frames using native OS frameworks (macOS `CoreGraphics` + `ImageIO`
//!   in-memory JPEG; Windows `GDI32`/`User32` BMP) with zero temp files and zero standby overhead.
//! - Injects real remote mouse/wheel/keyboard events via macOS `CGEventPost` / Windows `SendInput`.

use crate::imp::ipc_server::LocalIpcServer;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const MAGIC_HELLO_V1: &[u8; 4] = b"ZBHI";
const MAGIC_HELLO_V2: &[u8; 4] = b"ZBH2";
const MAGIC_OK: &[u8; 4] = b"ZBOK";
const MAGIC_ERR: &[u8; 4] = b"ZBER";

const FRAME_TYPE_JPEG: u8 = 0x01;
#[cfg(target_os = "windows")]
const FRAME_TYPE_H264: u8 = 0x02;
const FRAME_TYPE_INPUT: u8 = 0x03;
const FRAME_TYPE_FILE: u8 = 0x04;
const FRAME_TYPE_PING: u8 = 0x05;
const FRAME_TYPE_CLIPBOARD: u8 = 0x06;
const FRAME_TYPE_AUDIO_DOWN: u8 = 0x07;
const FRAME_TYPE_AUDIO_UP: u8 = 0x08;
const FRAME_TYPE_PRIVACY_CONFIG: u8 = 0x09;
const FRAME_TYPE_PRIVACY_STATUS: u8 = 0x0A;

const MAX_PRIVACY_CONFIG_BYTES: usize = zb_proto::MAX_PRIVACY_SCREENSAVER_IMAGE_BYTES + 512;
const MAX_PRIVACY_CAPTION_BYTES: usize = 128;

const AUDIO_CODEC_PCM16: u8 = 1;
const AUDIO_CODEC_ZB_LOWDELAY: u8 = 2;
const AUDIO_FLAG_STATUS_JSON: u8 = 0x80;
const MAX_AUDIO_UP_BYTES: usize = 16_384;

const CLIP_KIND_TEXT: u8 = 1;
const CLIP_KIND_PNG: u8 = 2;
const MAX_CLIPBOARD_BYTES: usize = 32 * 1024 * 1024; // 32 MiB per AGENTS.md §4.5

pub(crate) fn fnv1a_64_clip(kind: u8, data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    h ^= u64::from(kind);
    h = h.wrapping_mul(0x0000_0100_0000_01b3);
    for &b in data {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Maps USB HID Usage Page 0x07 scancodes (including full Numpad, F1-F24, navigation, modifiers,
/// and extended keys) to exact `(Windows VK, PS/2 Set-1 Hardware ScanCode, KEYEVENTF_EXTENDEDKEY)`.
/// Backed by `zb_input::hid_to_win_key` as the single cross-crate source of truth.
#[cfg(test)]
pub(crate) fn hid_to_win_vk_scan_pure(hid: u16) -> (u16, u16, bool) {
    if hid > u16::from(u8::MAX) {
        return (0, 0, false);
    }
    match zb_input::hid_to_win_key(zb_input::HidKeyCode(hid as u8)) {
        Some(m) => (m.vk, m.scancode, m.extended),
        None => (0, 0, false),
    }
}

#[cfg(test)]
pub(crate) fn hid_to_win_vk_pure(hid: u16) -> (u16, bool) {
    let (vk, _scan, ext) = hid_to_win_vk_scan_pure(hid);
    (vk, ext)
}

/// Maps USB HID Usage Page 0x07 scancodes to macOS CoreGraphics virtual keycodes (`CGKeyCode`).
/// Backed by `zb_input::hid_to_mac_keycode` as the single cross-crate source of truth.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn hid_to_mac_keycode_pure(hid: u16) -> Option<u16> {
    if hid > u16::from(u8::MAX) {
        return None;
    }
    zb_input::hid_to_mac_keycode(zb_input::HidKeyCode(hid as u8))
}

struct ClipboardAntiLoop {
    last_synced_hash: std::sync::atomic::AtomicU64,
    last_remote_seq: std::sync::atomic::AtomicU32,
    last_os_seq: std::sync::atomic::AtomicU32,
    out_seq: std::sync::atomic::AtomicU32,
}

const FILE_SUB_START: u8 = 1;
const FILE_SUB_CHUNK: u8 = 2;
const FILE_SUB_FINISH: u8 = 3;
const FILE_SUB_CANCEL: u8 = 4;
const FILE_SUB_PULL_REQ: u8 = 5;
const FILE_SUB_MKDIR: u8 = 6;
const HOST_FILE_TAG_START: u8 = 1;
const HOST_FILE_TAG_CHUNK: u8 = 2;
const HOST_FILE_TAG_FINISH: u8 = 3;
const HOST_FILE_TAG_CANCEL: u8 = 4;
const HOST_FILE_TAG_EMPTY: u8 = 5;
const HOST_FILE_TAG_MKDIR: u8 = 6;
const MAX_TRANSFER_ENTRIES: usize = 2000;
const MAX_TRANSFER_DEPTH: usize = 16;
const MAX_FILE_CHUNK_BYTES: usize = 65_536;
const MAX_FILE_TOTAL_BYTES: u64 = 4 * 1024 * 1024 * 1024; // 4 GiB hard cap

#[cfg(any(target_os = "macos", target_os = "windows"))]
const INPUT_MOUSE_ABS: u8 = 1;
#[cfg(any(target_os = "macos", target_os = "windows"))]
const INPUT_MOUSE_BTN: u8 = 2;
#[cfg(any(target_os = "macos", target_os = "windows"))]
const INPUT_MOUSE_WHEEL: u8 = 3;
#[cfg(any(target_os = "macos", target_os = "windows"))]
const INPUT_KEY: u8 = 4;
#[cfg(target_os = "windows")]
const INPUT_SYNC_LOCK_STATE: u8 = 10;
#[cfg(any(target_os = "macos", target_os = "windows"))]
const INPUT_UNICODE_CHAR: u8 = 12;

/// Encodes a wire Unicode scalar value (`u32`) into 1 or 2 UTF-16 code units for OS-level
/// Unicode text injection (`SendInput(KEYEVENTF_UNICODE)` / `CGEventKeyboardSetUnicodeString`).
/// Rejects invalid Unicode scalars, surrogates, and NUL.
#[cfg_attr(not(any(target_os = "macos", target_os = "windows", test)), allow(dead_code))]
pub(crate) fn encode_unicode_scalar_utf16_pure(raw_scalar: u32) -> Option<([u16; 2], usize)> {
    if raw_scalar == 0 {
        return None;
    }
    let ch = char::from_u32(raw_scalar)?;
    let mut buf = [0u16; 2];
    let len = ch.encode_utf16(&mut buf).len();
    Some((buf, len))
}

/// Returns `true` when a UTF-16 `GetUserObjectInformationW(UOI_NAME)` desktop name
/// equals `"Default"` (ASCII case-insensitive, ignoring trailing NULs).
/// Any non-empty other name (such as `"Winlogon"` during UAC / lock screen) returns `false`.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) fn is_win_desktop_name_default(units: &[u16]) -> bool {
    let mut end = units.len();
    while end > 0 && units[end - 1] == 0 {
        end -= 1;
    }
    const DEFAULT_ASCII: &[u8] = b"default";
    if end != DEFAULT_ASCII.len() {
        return false;
    }
    units[..end].iter().zip(DEFAULT_ASCII.iter()).all(|(&u, &b)| {
        u <= 0x7F && (u as u8).to_ascii_lowercase() == b
    })
}

#[cfg(target_os = "windows")]
const HOST_OS_NAME: &str = "windows";
#[cfg(target_os = "macos")]
const HOST_OS_NAME: &str = "macos";
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const HOST_OS_NAME: &str = "linux";
/// Maps normalized `(0..=65535)` cursor coords on the captured monitor `(origin_x, origin_y,
/// cap_w, cap_h)` into exact Windows `SendInput` `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`
/// `(0..=65535)` coordinates across virtual desktop `(vx, vy, vw, vh)`.
///
/// Uses pixel-center rounding `((rel * 65536 + 32767) / vlen)` so both `floor(dx * vw / 65536)`
/// and `MulDiv(dx, vw, 65536)` land on the exact target physical pixel `k` with zero off-by-one.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn map_win_abs_to_virtual_desk_pure(
    ax: i32,
    ay: i32,
    origin_x: i32,
    origin_y: i32,
    cap_w: u32,
    cap_h: u32,
    vx: i32,
    vy: i32,
    vw: i32,
    vh: i32,
) -> (i32, i32, i32, i32) {
    let cw = cap_w.max(1) as i64;
    let ch = cap_h.max(1) as i64;
    let clamped_x = ax.clamp(0, 65535) as i64;
    let clamped_y = ay.clamp(0, 65535) as i64;
    let px = origin_x + ((clamped_x * (cw - 1) + 32767) / 65535) as i32;
    let py = origin_y + ((clamped_y * (ch - 1) + 32767) / 65535) as i32;

    let vwidth = vw.max(1) as i64;
    let vheight = vh.max(1) as i64;
    let rel_x = (px as i64 - vx as i64).clamp(0, vwidth - 1);
    let rel_y = (py as i64 - vy as i64).clamp(0, vheight - 1);
    let abs_dx = ((rel_x * 65536 + 32767) / vwidth).clamp(0, 65535) as i32;
    let abs_dy = ((rel_y * 65536 + 32767) / vheight).clamp(0, 65535) as i32;
    (px, py, abs_dx, abs_dy)
}

/// Adaptive Windows mouse injection tier escalated ONLY when a prior `SendInput` fails
/// to move the OS cursor after an asynchronous >= 14 ms RIT settle window (eliminating
/// both 1 us `GetCursorPos` drag-breaking races and silent `SendInput` cursor freezes).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WinMouseMoveTier {
    /// Primary hardware RIT `SendInput` (`ABSOLUTE` on single primary monitor; `+VIRTUALDESK` on multi-monitor).
    SendInputPrimary = 0,
    /// Alternate `SendInput` flipping `VIRTUALDESK` + re-attaching active WinSta0 input desktop.
    SendInputAltFlag = 1,
    /// Closed-loop relative hardware RIT `SendInput(MOUSEEVENTF_MOVE)` (preserves native drag & submenus).
    SendInputRelative = 2,
    /// Guaranteed `SetCursorPos` fallback (survives UIPI & strict filter drivers) + `mouse_event` assist.
    SetCursorPosFallback = 3,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
impl WinMouseMoveTier {
    const fn next(self) -> Self {
        match self {
            Self::SendInputPrimary => Self::SendInputAltFlag,
            Self::SendInputAltFlag => Self::SendInputRelative,
            Self::SendInputRelative | Self::SetCursorPosFallback => Self::SetCursorPosFallback,
        }
    }
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Debug, Clone, Copy)]
struct PendingWinCursorProbe {
    origin_x: i32,
    origin_y: i32,
    target_x: i32,
    target_y: i32,
    sent_us: u64,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) struct WinCursorHealthTracker {
    tier: WinMouseMoveTier,
    fail_streak: u8,
    tier_entered_us: u64,
    pending: Option<PendingWinCursorProbe>,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
impl WinCursorHealthTracker {
    const SETTLE_US: u64 = 14_000;
    const RECOVERY_PROBE_US: u64 = 4_000_000;

    pub(crate) const fn new() -> Self {
        Self {
            tier: WinMouseMoveTier::SendInputPrimary,
            fail_streak: 0,
            tier_entered_us: 0,
            pending: None,
        }
    }

    #[cfg(test)]
    pub(crate) const fn tier(&self) -> WinMouseMoveTier {
        self.tier
    }

    /// Evaluates whether the previous asynchronous `SendInput` move actually converged after
    /// `SETTLE_US` (14 ms). Returns `(current_tier, should_reattach_input_desktop)`.
    pub(crate) fn evaluate_before_input(
        &mut self,
        actual_pos: Option<(i32, i32)>,
        now_us: u64,
        any_button_down: bool,
    ) -> (WinMouseMoveTier, bool) {
        let mut reattach = false;
        if let Some(p) = self.pending {
            if now_us.saturating_sub(p.sent_us) >= Self::SETTLE_US {
                self.pending = None;
                if let Some((ax, ay)) = actual_pos {
                    let moved = (ax - p.origin_x).abs().max((ay - p.origin_y).abs());
                    let dist = (ax - p.target_x).abs().max((ay - p.target_y).abs());
                    let requested = (p.target_x - p.origin_x)
                        .abs()
                        .max((p.target_y - p.origin_y).abs());
                    if requested >= 10 && moved < 3 && dist > 8 {
                        self.fail_streak = self.fail_streak.saturating_add(1);
                        if self.fail_streak >= 2 {
                            self.fail_streak = 0;
                            self.tier = self.tier.next();
                            self.tier_entered_us = now_us;
                            reattach = true;
                        }
                    } else {
                        self.fail_streak = 0;
                    }
                }
            }
        } else if self.tier != WinMouseMoveTier::SendInputPrimary
            && !any_button_down
            && now_us.saturating_sub(self.tier_entered_us) >= Self::RECOVERY_PROBE_US
        {
            // Periodically probe Tier 0 while idle so transient UIPI elevation self-heals.
            self.tier = WinMouseMoveTier::SendInputPrimary;
            self.fail_streak = 0;
            self.tier_entered_us = now_us;
        }
        (self.tier, reattach)
    }

    pub(crate) fn record_send_result(
        &mut self,
        sent_ok: bool,
        origin: Option<(i32, i32)>,
        target: (i32, i32),
        now_us: u64,
    ) {
        if !sent_ok {
            self.fail_streak = 0;
            self.tier = self.tier.next();
            self.tier_entered_us = now_us;
            self.pending = None;
            return;
        }
        if self.tier != WinMouseMoveTier::SetCursorPosFallback && self.pending.is_none() {
            if let Some((ox, oy)) = origin {
                let req = (target.0 - ox).abs().max((target.1 - oy).abs());
                if req >= 10 {
                    self.pending = Some(PendingWinCursorProbe {
                        origin_x: ox,
                        origin_y: oy,
                        target_x: target.0,
                        target_y: target.1,
                        sent_us: now_us,
                    });
                }
            }
        }
    }
}

const INPUT_SET_CONFIG: u8 = 5;
const INPUT_SET_QUALITY: u8 = 6;
const INPUT_REQUEST_IDR: u8 = 7;
const INPUT_SET_SUPER_SCREEN: u8 = 8;
const INPUT_SET_AUDIO_CONFIG: u8 = 9;
const INPUT_SEND_SAS: u8 = 11;
const INPUT_SET_PRIVACY_MODE: u8 = 13;

/// Forces immediate native privacy screen teardown (safe to invoke from watchdog or shutdown).
pub fn force_disable_native_privacy_screen() {
    platform::privacy_disable();
}

/// Best-effort startup check recovering any orphaned physical-display topology backup left
/// behind by an abrupt power loss during `DisplayOff` privacy mode.
pub fn recover_orphaned_display_backup_if_any() {
    platform::privacy_recover_crash_backup();
}

/// Persisted custom screensaver settings received from the remote controller for the session.
#[derive(Debug, Clone, Default)]
struct LivePrivacyConfigState {
    style: zb_proto::PrivacyScreensaverStyle,
    block_local_input: bool,
    caption: String,
    image_path: Option<String>,
}

fn encode_privacy_status_bytes(
    mode: zb_proto::PrivacyMode,
    style: zb_proto::PrivacyScreensaverStyle,
    restore_code: zb_proto::PrivacyRestoreCode,
    revision: u16,
) -> Vec<u8> {
    let frame = zb_proto::PrivacyCtrlFrame::status_report(mode, style, restore_code, revision);
    let mut out = vec![0u8; zb_proto::PRIVACY_CTRL_FRAME_BYTES];
    let _ = frame.encode(&mut out);
    out
}

/// Parses a `FRAME_TYPE_PRIVACY_CONFIG (0x09)` payload:
/// `[style_id: u8][flags: u8][caption_len: u16 LE][caption_utf8][optional image_bytes]`.
/// Validates image magic bytes & `<= 2 MiB` size cap and writes custom images to a fixed safe
/// filename under `std::env::temp_dir()` (zero path traversal possible).
pub(crate) fn parse_and_stage_privacy_config(
    payload: &[u8],
) -> Option<(zb_proto::PrivacyScreensaverStyle, bool, String, Option<String>)> {
    if payload.len() < 4 || payload.len() > MAX_PRIVACY_CONFIG_BYTES {
        return None;
    }
    let style = zb_proto::PrivacyScreensaverStyle::from_u8(payload[0])?;
    let block_local_input = (payload[1] & zb_proto::PRIVACY_FLAG_BLOCK_LOCAL_INPUT) != 0;
    let caption_len = usize::from(u16::from_le_bytes([payload[2], payload[3]]));
    if caption_len > MAX_PRIVACY_CAPTION_BYTES || 4 + caption_len > payload.len() {
        return None;
    }
    let raw_caption = std::str::from_utf8(&payload[4..4 + caption_len]).ok()?;
    let caption: String = raw_caption
        .chars()
        .filter(|&c| !c.is_control() || c == ' ')
        .take(64)
        .collect();
    let img_bytes = &payload[4 + caption_len..];
    let image_path = if !img_bytes.is_empty() {
        let ext = zb_proto::validate_privacy_image_magic(img_bytes)?;
        let dst_path = std::env::temp_dir().join(format!("zb_privacy_screensaver.{ext}"));
        let tmp_path = std::env::temp_dir().join(format!("zb_privacy_screensaver.{ext}.tmp"));
        std::fs::write(&tmp_path, img_bytes).ok()?;
        std::fs::rename(&tmp_path, &dst_path).ok()?;
        Some(dst_path.to_string_lossy().into_owned())
    } else {
        None
    };
    Some((style, block_local_input, caption, image_path))
}

/// Spawns the live host TCP listener on `0.0.0.0:<port>` until `shutdown_rx` signals exit.
pub async fn run_live_host_listener(
    port: u16,
    ipc_server: Arc<LocalIpcServer>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    let bind_addr = format!("0.0.0.0:{port}");
    let listener = match TcpListener::bind(&bind_addr).await {
        Ok(l) => l,
        Err(err) => {
            tracing::warn!(addr = %bind_addr, error = %err, "live host TCP bind failed");
            return;
        }
    };
    let _ = listener.set_ttl(64);
    tracing::info!(addr = %bind_addr, "live host remote desktop listener ready");

    loop {
        tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, peer)) => {
                        let _ = stream.set_nodelay(true);
                        tune_live_tcp_send_buffer(&stream);
                        let ipc = Arc::clone(&ipc_server);
                        tokio::spawn(async move {
                            tracing::info!(%peer, "incoming live remote session");
                            let _ = handle_live_client(stream, ipc).await;
                            tracing::info!(%peer, "live remote session ended");
                        });
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "live host accept error");
                    }
                }
            }
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
}

/// Enlarges the live TCP socket `SO_SNDBUF` to `2 MiB` so 120Hz/144Hz H.264 bursts never
/// stall inside the default 64 KiB kernel send buffer and trigger IDR backpressure storms.
fn tune_live_tcp_send_buffer(stream: &TcpStream) {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let fd = stream.as_raw_fd();
        let snd_buf: libc::c_int = 2 * 1024 * 1024;
        // SAFETY: `fd` is a valid live TCP socket and `snd_buf` points to an initialized `c_int`.
        unsafe {
            let _ = libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&snd_buf as *const libc::c_int).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::io::AsRawSocket;
        #[link(name = "ws2_32")]
        unsafe extern "system" {
            fn setsockopt(
                s: usize,
                level: i32,
                optname: i32,
                optval: *const u8,
                optlen: i32,
            ) -> i32;
        }
        const SOL_SOCKET: i32 = 0xFFFF;
        const SO_SNDBUF: i32 = 0x1001;
        let raw_sock = stream.as_raw_socket() as usize;
        let snd_buf: i32 = 2 * 1024 * 1024;
        // SAFETY: `raw_sock` is a live WinSock TCP handle and `snd_buf` is a 4-byte integer.
        unsafe {
            let _ = setsockopt(
                raw_sock,
                SOL_SOCKET,
                SO_SNDBUF,
                (&snd_buf as *const i32).cast::<u8>(),
                std::mem::size_of::<i32>() as i32,
            );
        }
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        let _ = stream;
    }
}

async fn handle_live_client(
    mut stream: TcpStream,
    ipc_server: Arc<LocalIpcServer>,
) -> std::io::Result<()> {
    // 1. Handshake: ZBH2 (Hardware H.264) or ZBHI (JPEG) + 6-byte ASCII PIN
    let mut hello = [0u8; 10];
    stream.read_exact(&mut hello).await?;
    let want_h264 = if &hello[0..4] == MAGIC_HELLO_V2 {
        true
    } else if &hello[0..4] == MAGIC_HELLO_V1 {
        false
    } else {
        let _ = stream.write_all(MAGIC_ERR).await;
        return Ok(());
    };
    let client_pin = std::str::from_utf8(&hello[4..10]).unwrap_or("");
    let snap = ipc_server.status_snapshot();
    let cfg = ipc_server.host_config();
    if !cfg.allow_unattended && !snap.current_pin.is_empty() && client_pin != snap.current_pin {
        let _ = stream.write_all(MAGIC_ERR).await;
        return Ok(());
    }

    let (scr_w, scr_h) = platform::screen_dimensions();
    let mut ok_resp = [0u8; 8];
    ok_resp[0..4].copy_from_slice(MAGIC_OK);
    ok_resp[4..6].copy_from_slice(&(scr_w as u16).to_le_bytes());
    ok_resp[6..8].copy_from_slice(&(scr_h as u16).to_le_bytes());
    stream.write_all(&ok_resp).await?;
    stream.flush().await?;

    struct HeldInputReleaseGuard;
    impl Drop for HeldInputReleaseGuard {
        fn drop(&mut self) {
            platform::release_held_inputs();
        }
    }
    let _release_guard = HeldInputReleaseGuard;

    let (privacy_status_tx, mut privacy_status_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
    let privacy_rev = Arc::new(std::sync::atomic::AtomicU16::new(0));
    let privacy_cfg_state = Arc::new(std::sync::Mutex::new(LivePrivacyConfigState {
        style: zb_proto::PrivacyScreensaverStyle::ObsidianShield,
        block_local_input: true,
        caption: String::new(),
        image_path: None,
    }));
    let status_tx_for_wd = privacy_status_tx.clone();
    let rev_for_wd = Arc::clone(&privacy_rev);
    let session_privacy_watchdog = Arc::new(
        crate::imp::standby_loop::PrivacyScreenWatchdog::with_restore_callback(
            crate::contract::PrivacyWatchdogConfig::default(),
            move |reason| {
                platform::privacy_disable();
                let rev = rev_for_wd
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                    .wrapping_add(1);
                let bytes = encode_privacy_status_bytes(
                    zb_proto::PrivacyMode::Off,
                    zb_proto::PrivacyScreensaverStyle::ObsidianShield,
                    reason.to_wire_code(),
                    rev,
                );
                let _ = status_tx_for_wd.try_send(bytes);
            },
        ),
    );
    struct PrivacySessionGuard(Arc<crate::imp::standby_loop::PrivacyScreenWatchdog>);
    impl Drop for PrivacySessionGuard {
        fn drop(&mut self) {
            if self.0.is_privacy_active() {
                let _ = self.0.force_restore(
                    crate::imp::standby_loop::PrivacyRestoreReason::NormalSessionEnd,
                );
            } else {
                platform::privacy_disable();
            }
        }
    }
    let _privacy_guard = PrivacySessionGuard(Arc::clone(&session_privacy_watchdog));

    let (mut reader, mut writer) = stream.into_split();

    let target_max_width = Arc::new(std::sync::atomic::AtomicU32::new(scr_w));
    let target_max_height = Arc::new(std::sync::atomic::AtomicU32::new(scr_h));
    let target_fps = Arc::new(std::sync::atomic::AtomicU32::new(120));
    let target_quality = Arc::new(std::sync::atomic::AtomicU32::new(85));
    let super_screen_enabled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let force_idr = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let remote_audio_enabled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mic_enabled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cfg_w = Arc::clone(&target_max_width);
    let cfg_h = Arc::clone(&target_max_height);
    let cfg_fps = Arc::clone(&target_fps);
    let cfg_q = Arc::clone(&target_quality);
    let cfg_super = Arc::clone(&super_screen_enabled);
    let cfg_idr = Arc::clone(&force_idr);
    let cfg_audio = Arc::clone(&remote_audio_enabled);
    let cfg_mic = Arc::clone(&mic_enabled);
    let wd_for_in = Arc::clone(&session_privacy_watchdog);
    let cfg_privacy_for_in = Arc::clone(&privacy_cfg_state);
    let rev_for_in = Arc::clone(&privacy_rev);
    let status_tx_for_in = privacy_status_tx.clone();
    let stop_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let pull_stop = Arc::clone(&stop_flag);
    let pull_in_progress = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let next_host_tid = Arc::new(std::sync::atomic::AtomicU32::new(1));
    let (ack_tx, mut ack_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    let (clip_tx, mut clip_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(4);
    let (audio_down_tx, mut audio_down_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
    let audio_status_tx = audio_down_tx.clone();
    let (mic_up_tx, mic_up_rx) = std::sync::mpsc::sync_channel::<(u8, Vec<u8>)>(16);
    let clip_loop = Arc::new(ClipboardAntiLoop {
        last_synced_hash: std::sync::atomic::AtomicU64::new(0),
        last_remote_seq: std::sync::atomic::AtomicU32::new(0),
        last_os_seq: std::sync::atomic::AtomicU32::new(platform::clipboard_seq()),
        out_seq: std::sync::atomic::AtomicU32::new(0),
    });
    let clip_loop_in = Arc::clone(&clip_loop);

    // 2. Spawn real-time input injection, live config, 0x04 file transfer & 0x06 clipboard task
    let input_task = tokio::spawn(async move {
        let mut hdr = [0u8; 10];
        let mut active_file: Option<ActiveIncomingFile> = None;
        let mut file_buf: Vec<u8> = Vec::new();
        let mut mic_lowdelay_rx = zb_audio::AudioUplinkReceiver::new(
            zb_proto::PathProfile::default(),
            zb_audio::AudioFrameDuration::Ms10,
        )
        .ok();
        let mut mic_decode_stereo = [0.0f32; zb_audio::MAX_INTERLEAVED_SAMPLES];
        loop {
            if reader.read_exact(&mut hdr).await.is_err() {
                break;
            }
            match hdr[0] {
                FRAME_TYPE_INPUT => {
                    let kind = hdr[1];
                    let a = i32::from_le_bytes([hdr[2], hdr[3], hdr[4], hdr[5]]);
                    let b = i32::from_le_bytes([hdr[6], hdr[7], hdr[8], hdr[9]]);
                    if wd_for_in.is_privacy_active() {
                        wd_for_in.on_heartbeat(crate::imp::standby_loop::monotonic_now_ms());
                        platform::privacy_heartbeat();
                    }
                    if kind == INPUT_SET_CONFIG {
                        if a >= 640 {
                            let nw = a.clamp(640, 3840) as u32;
                            cfg_w.store(nw, std::sync::atomic::Ordering::Relaxed);
                            cfg_h.store(0, std::sync::atomic::Ordering::Relaxed);
                        }
                        if b >= 15 {
                            cfg_fps.store(
                                b.clamp(15, 240) as u32,
                                std::sync::atomic::Ordering::Relaxed,
                            );
                        }
                        cfg_idr.store(true, std::sync::atomic::Ordering::Relaxed);
                    } else if kind == INPUT_SET_QUALITY {
                        if a >= 30 {
                            cfg_q.store(
                                a.clamp(35, 95) as u32,
                                std::sync::atomic::Ordering::Relaxed,
                            );
                            cfg_idr.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                    } else if kind == INPUT_REQUEST_IDR {
                        cfg_idr.store(true, std::sync::atomic::Ordering::Relaxed);
                    } else if kind == INPUT_SET_SUPER_SCREEN {
                        if a <= 0 {
                            // Disable Super Screen and restore physical monitor
                            cfg_super.store(false, std::sync::atomic::Ordering::Relaxed);
                            cfg_w.store(scr_w, std::sync::atomic::Ordering::Relaxed);
                            cfg_h.store(scr_h, std::sync::atomic::Ordering::Relaxed);
                        } else {
                            let nw = a.clamp(1280, 3840) as u32;
                            let nh = ((b as u32) >> 16).clamp(720, 2160);
                            let nfps = ((b as u32) & 0xFFFF).clamp(15, 240);
                            cfg_w.store(nw, std::sync::atomic::Ordering::Relaxed);
                            cfg_h.store(nh, std::sync::atomic::Ordering::Relaxed);
                            cfg_fps.store(nfps, std::sync::atomic::Ordering::Relaxed);
                            cfg_super.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                        cfg_idr.store(true, std::sync::atomic::Ordering::Relaxed);
                    } else if kind == INPUT_SET_PRIVACY_MODE {
                        if let Some((mode, style, flags)) =
                            zb_proto::PrivacyCtrlFrame::unpack_compact_u32(a as u32)
                        {
                            let block_local =
                                (flags & zb_proto::PRIVACY_FLAG_BLOCK_LOCAL_INPUT) != 0;
                            let (img_path, caption) = {
                                let mut st = cfg_privacy_for_in
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                st.style = style;
                                st.block_local_input = block_local;
                                (st.image_path.clone(), st.caption.clone())
                            };
                            let wd_clone = Arc::clone(&wd_for_in);
                            let status_tx = status_tx_for_in.clone();
                            let rev_gen = Arc::clone(&rev_for_in);
                            tokio::task::spawn_blocking(move || {
                                let now_ms = crate::imp::standby_loop::monotonic_now_ms();
                                if mode.is_active() {
                                    let applied = platform::privacy_apply(
                                        mode,
                                        style,
                                        block_local,
                                        img_path.as_deref(),
                                        &caption,
                                    );
                                    if applied {
                                        wd_clone.activate_mode(mode, style, now_ms);
                                    } else {
                                        wd_clone.deactivate();
                                    }
                                    let effective = if applied {
                                        mode
                                    } else {
                                        zb_proto::PrivacyMode::Off
                                    };
                                    let rev = rev_gen
                                        .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                                        .wrapping_add(1);
                                    let _ = status_tx.try_send(encode_privacy_status_bytes(
                                        effective,
                                        style,
                                        zb_proto::PrivacyRestoreCode::None,
                                        rev,
                                    ));
                                } else {
                                    wd_clone.deactivate();
                                    platform::privacy_disable();
                                    let rev = rev_gen
                                        .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                                        .wrapping_add(1);
                                    let _ = status_tx.try_send(encode_privacy_status_bytes(
                                        zb_proto::PrivacyMode::Off,
                                        style,
                                        zb_proto::PrivacyRestoreCode::ManualDisable,
                                        rev,
                                    ));
                                }
                            });
                        }
                    } else if kind == INPUT_SET_AUDIO_CONFIG {
                        let want_audio = a != 0;
                        let want_mic = b != 0;
                        cfg_audio.store(want_audio, std::sync::atomic::Ordering::Release);
                        cfg_mic.store(want_mic, std::sync::atomic::Ordering::Release);
                        let status_tx = audio_status_tx.clone();
                        // Offload COM/CoreAudio route probe off real-time input_task so mouse
                        // and keyboard input NEVER stalls during audio negotiation.
                        tokio::task::spawn_blocking(move || {
                            let route = platform::mic_route_info();
                            let status_json = format!(
                                "{{\"hostOs\":\"{}\",\"audioSupported\":{},\"micRoute\":\"{}\",\"micDevice\":\"{}\"}}",
                                HOST_OS_NAME,
                                platform::audio_supported(),
                                route.0,
                                route.1.replace('\\', "\\\\").replace('"', "\\\"")
                            );
                            let mut status_pkt = Vec::with_capacity(8 + status_json.len());
                            status_pkt.extend_from_slice(&[
                                AUDIO_FLAG_STATUS_JSON,
                                0,
                                48,
                                0,
                                0,
                                0,
                                0,
                                0,
                            ]);
                            status_pkt.extend_from_slice(status_json.as_bytes());
                            let _ = status_tx.try_send(status_pkt);
                        });
                    } else if kind == INPUT_SEND_SAS {
                        // Remote Ctrl+Alt+Del (SendSAS) penetration: revoke privacy first per
                        // AGENTS.md §4.5 so local screen is never left blacked out on Winlogon.
                        if wd_for_in.is_privacy_active() {
                            let _ = wd_for_in.force_restore(
                                crate::imp::standby_loop::PrivacyRestoreReason::EmergencyCtrlAltDel,
                            );
                        }
                        tokio::task::spawn_blocking(platform::trigger_send_sas);
                    } else {
                        let (cur_w, cur_h) = platform::screen_dimensions();
                        platform::inject_input(kind, a, b, cur_w, cur_h);
                    }
                }
                FRAME_TYPE_FILE => {
                    let sub_kind = hdr[1];
                    let transfer_id = u32::from_le_bytes([hdr[2], hdr[3], hdr[4], hdr[5]]);
                    let payload_len = u32::from_le_bytes([hdr[6], hdr[7], hdr[8], hdr[9]]) as usize;
                    if payload_len > MAX_FILE_CHUNK_BYTES {
                        active_file = None;
                        let _ = ack_tx.try_send(encode_file_ack_json(
                            transfer_id,
                            false,
                            "",
                            "chunk_too_large",
                        ));
                        break;
                    }
                    file_buf.resize(payload_len, 0);
                    if payload_len > 0 && reader.read_exact(&mut file_buf).await.is_err() {
                        break;
                    }
                    if sub_kind == FILE_SUB_PULL_REQ {
                        // Cancel any in-flight Explorer drag cleanly (Escape BEFORE LMB UP so
                        // Explorer aborts DoDragDrop without moving the file), then serialize pull!
                        let (cur_w, cur_h) = platform::screen_dimensions();
                        #[cfg(any(target_os = "macos", target_os = "windows"))]
                        {
                            platform::inject_input(INPUT_KEY, 0x29, 1, cur_w, cur_h);
                            platform::inject_input(INPUT_KEY, 0x29, 0, cur_w, cur_h);
                            platform::inject_input(INPUT_MOUSE_BTN, 0, 0, cur_w, cur_h);
                        }
                        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
                        let _ = (cur_w, cur_h);
                        if pull_in_progress
                            .compare_exchange(
                                false,
                                true,
                                std::sync::atomic::Ordering::AcqRel,
                                std::sync::atomic::Ordering::Relaxed,
                            )
                            .is_ok()
                        {
                            struct PullResetGuard(Arc<std::sync::atomic::AtomicBool>);
                            impl Drop for PullResetGuard {
                                fn drop(&mut self) {
                                    self.0.store(false, std::sync::atomic::Ordering::Release);
                                }
                            }
                            let guard = PullResetGuard(Arc::clone(&pull_in_progress));
                            let tx_clone = ack_tx.clone();
                            let st_clone = Arc::clone(&pull_stop);
                            let tid_gen = Arc::clone(&next_host_tid);
                            tokio::task::spawn_blocking(move || {
                                let _guard = guard;
                                std::thread::sleep(Duration::from_millis(35));
                                stream_selected_host_files_to_client(tx_clone, st_clone, tid_gen);
                            });
                        }
                    } else {
                        handle_incoming_file_packet(
                            sub_kind,
                            transfer_id,
                            &file_buf[..payload_len],
                            &mut active_file,
                            &ack_tx,
                        );
                    }
                }
                FRAME_TYPE_CLIPBOARD => {
                    let clip_kind = hdr[1];
                    let clip_seq = u32::from_le_bytes([hdr[2], hdr[3], hdr[4], hdr[5]]);
                    let payload_len = u32::from_le_bytes([hdr[6], hdr[7], hdr[8], hdr[9]]) as usize;
                    if payload_len == 0 || payload_len > MAX_CLIPBOARD_BYTES {
                        break;
                    }
                    let mut clip_data = vec![0u8; payload_len];
                    if reader.read_exact(&mut clip_data).await.is_err() {
                        break;
                    }
                    if clip_kind == CLIP_KIND_TEXT || clip_kind == CLIP_KIND_PNG {
                        let hash = fnv1a_64_clip(clip_kind, &clip_data);
                        let prev_seq = clip_loop_in
                            .last_remote_seq
                            .load(std::sync::atomic::Ordering::Acquire);
                        let prev_hash = clip_loop_in
                            .last_synced_hash
                            .load(std::sync::atomic::Ordering::Acquire);
                        if (clip_seq == 0 || clip_seq != prev_seq) && prev_hash != hash {
                            if clip_seq != 0 {
                                clip_loop_in
                                    .last_remote_seq
                                    .store(clip_seq, std::sync::atomic::Ordering::Release);
                            }
                            clip_loop_in
                                .last_synced_hash
                                .store(hash, std::sync::atomic::Ordering::Release);
                            let tracker = Arc::clone(&clip_loop_in);
                            let _ = tokio::task::spawn_blocking(move || {
                                if platform::clipboard_write(clip_kind, &clip_data) {
                                    let seq = platform::clipboard_seq();
                                    tracker
                                        .last_os_seq
                                        .store(seq, std::sync::atomic::Ordering::Release);
                                }
                            })
                            .await;
                        }
                    }
                }
                FRAME_TYPE_AUDIO_UP => {
                    let codec_ch = hdr[1];
                    let _seq = u32::from_le_bytes([hdr[2], hdr[3], hdr[4], hdr[5]]);
                    let payload_len = u32::from_le_bytes([hdr[6], hdr[7], hdr[8], hdr[9]]) as usize;
                    if payload_len == 0 || payload_len > MAX_AUDIO_UP_BYTES {
                        break;
                    }
                    let mut pcm_buf = vec![0u8; payload_len];
                    if reader.read_exact(&mut pcm_buf).await.is_err() {
                        break;
                    }
                    if cfg_mic.load(std::sync::atomic::Ordering::Acquire) {
                        let codec_id = codec_ch & 0x0F;
                        let channels = ((codec_ch >> 4) & 0x0F).clamp(1, 2);
                        if codec_id == AUDIO_CODEC_PCM16 {
                            let _ = mic_up_tx.try_send((channels, pcm_buf));
                        } else if codec_id == AUDIO_CODEC_ZB_LOWDELAY {
                            if let Some(ref mut dec) = mic_lowdelay_rx {
                                if let Ok((n_stereo, _)) =
                                    dec.decode_uplink_packet(&pcm_buf, false, &mut mic_decode_stereo)
                                {
                                    if n_stereo > 0 {
                                        let out_bytes = (n_stereo / 2) * usize::from(channels) * 2;
                                        let mut out_pcm = vec![0u8; out_bytes];
                                        if let Ok(written) = zb_audio::f32_stereo_to_pcm16_le(
                                            &mic_decode_stereo[..n_stereo],
                                            channels,
                                            &mut out_pcm,
                                        ) {
                                            out_pcm.truncate(written);
                                            let _ = mic_up_tx.try_send((channels, out_pcm));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                FRAME_TYPE_PRIVACY_CONFIG => {
                    let payload_len =
                        u32::from_le_bytes([hdr[6], hdr[7], hdr[8], hdr[9]]) as usize;
                    if payload_len == 0 || payload_len > MAX_PRIVACY_CONFIG_BYTES {
                        break;
                    }
                    let mut cfg_buf = vec![0u8; payload_len];
                    if reader.read_exact(&mut cfg_buf).await.is_err() {
                        break;
                    }
                    let wd_clone = Arc::clone(&wd_for_in);
                    let cfg_state = Arc::clone(&cfg_privacy_for_in);
                    tokio::task::spawn_blocking(move || {
                        if let Some((style, block_local, caption, new_img_path)) =
                            parse_and_stage_privacy_config(&cfg_buf)
                        {
                            let final_img = {
                                let mut st = cfg_state.lock().unwrap_or_else(|e| e.into_inner());
                                st.style = style;
                                st.block_local_input = block_local;
                                st.caption = caption.clone();
                                if let Some(p) = new_img_path {
                                    st.image_path = Some(p);
                                }
                                st.image_path.clone()
                            };
                            if wd_clone.active_mode() == zb_proto::PrivacyMode::Screensaver {
                                let _ = platform::privacy_apply(
                                    zb_proto::PrivacyMode::Screensaver,
                                    style,
                                    block_local,
                                    final_img.as_deref(),
                                    &caption,
                                );
                                wd_clone.on_heartbeat(crate::imp::standby_loop::monotonic_now_ms());
                                platform::privacy_heartbeat();
                            }
                        }
                    });
                }
                FRAME_TYPE_PING => {
                    // Keepalive ping from client feeds the 5000ms privacy watchdog!
                    if wd_for_in.is_privacy_active() {
                        wd_for_in.on_heartbeat(crate::imp::standby_loop::monotonic_now_ms());
                        platform::privacy_heartbeat();
                    }
                }
                _ => break,
            }
        }
        platform::release_held_inputs();
        drop(mic_up_tx);
        drop(active_file);
    });

    // 3. Hardware H.264 stream (Windows DXGI + MediaFoundation via zb_live_h264.dll) when client
    // negotiated `ZBH2`, falling back seamlessly to multi-worker JPEG `0x01` if unavailable.
    let next_seq = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let last_sent_seq = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let next_tick_us = Arc::new(std::sync::atomic::AtomicU64::new(0));
    // Larger 12-frame buffer absorbs transient Wi-Fi micro-bursts at 120Hz without
    // triggering self-sustaining IDR storms while preserving low-latency drop behavior.
    let (frame_tx, mut frame_rx) = tokio::sync::mpsc::channel::<(u64, u8, Vec<u8>)>(12);
    let session_start = Instant::now();

    let mut capture_handles = Vec::new();
    let started_h264 = if want_h264 {
        platform::try_spawn_h264_capture(
            Arc::clone(&stop_flag),
            Arc::clone(&target_max_width),
            Arc::clone(&target_max_height),
            Arc::clone(&target_fps),
            Arc::clone(&target_quality),
            Arc::clone(&super_screen_enabled),
            Arc::clone(&force_idr),
            Arc::clone(&next_seq),
            frame_tx.clone(),
        )
    } else {
        false
    };

    if !started_h264 {
        let worker_count: usize = if cfg!(target_os = "windows") { 4 } else { 2 };
        for idx in 0..worker_count {
            let cap_stop = Arc::clone(&stop_flag);
            let cap_w = Arc::clone(&target_max_width);
            let cap_fps = Arc::clone(&target_fps);
            let cap_q = Arc::clone(&target_quality);
            let seq_gen = Arc::clone(&next_seq);
            let tick_clock = Arc::clone(&next_tick_us);
            let tx = frame_tx.clone();
            if let Ok(h) = std::thread::Builder::new()
                .name(format!("zb-live-cap-{idx}"))
                .spawn(move || {
                    while !cap_stop.load(std::sync::atomic::Ordering::Relaxed) {
                        let fps = cap_fps.load(std::sync::atomic::Ordering::Relaxed).clamp(15, 240);
                        let interval_us = 1_000_000u64 / u64::from(fps);
                        let now_us = session_start.elapsed().as_micros() as u64;
                        let slot_us = tick_clock.try_update(
                            std::sync::atomic::Ordering::AcqRel,
                            std::sync::atomic::Ordering::Acquire,
                            |cur| {
                                if cur <= now_us {
                                    Some(now_us + interval_us)
                                } else {
                                    Some(cur + interval_us)
                                }
                            },
                        );
                        if let Ok(scheduled_us) = slot_us {
                            if scheduled_us > now_us {
                                let wait_us = (scheduled_us - now_us).min(100_000);
                                std::thread::sleep(Duration::from_micros(wait_us));
                            }
                        }
                        if cap_stop.load(std::sync::atomic::Ordering::Relaxed) {
                            break;
                        }
                        let seq = seq_gen.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                        let max_w = cap_w.load(std::sync::atomic::Ordering::Relaxed);
                        let quality = cap_q.load(std::sync::atomic::Ordering::Relaxed).clamp(35, 95);
                        if let Some(bytes) = platform::capture_screen_frame(max_w, quality) {
                            if !bytes.is_empty() && bytes.len() <= 8 * 1024 * 1024 {
                                match tx.try_send((seq, FRAME_TYPE_JPEG, bytes)) {
                                    Ok(()) => {}
                                    Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {}
                                    Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => break,
                                }
                            }
                        }
                    }
                })
            {
                capture_handles.push(h);
            }
        }
    }
    drop(frame_tx);

    // Active-session Host -> Client clipboard monitor (zero standby wakeups when idle).
    if platform::clipboard_supported() {
        let clip_stop = Arc::clone(&stop_flag);
        let clip_tracker = Arc::clone(&clip_loop);
        if let Ok(h) = std::thread::Builder::new()
            .name("zb-live-clip".to_string())
            .spawn(move || {
                let mut scratch = Vec::<u8>::new();
                while !clip_stop.load(std::sync::atomic::Ordering::Relaxed) {
                    for _ in 0..4 {
                        if clip_stop.load(std::sync::atomic::Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    let seq = platform::clipboard_seq();
                    if seq == 0
                        || seq
                            == clip_tracker
                                .last_os_seq
                                .load(std::sync::atomic::Ordering::Acquire)
                    {
                        continue;
                    }
                    clip_tracker
                        .last_os_seq
                        .store(seq, std::sync::atomic::Ordering::Release);
                    if let Some((kind, len)) = platform::clipboard_read_into(&mut scratch) {
                        if len > 0 && len <= MAX_CLIPBOARD_BYTES {
                            let data = &scratch[..len];
                            let hash = fnv1a_64_clip(kind, data);
                            if hash
                                != clip_tracker
                                    .last_synced_hash
                                    .load(std::sync::atomic::Ordering::Acquire)
                            {
                                clip_tracker
                                    .last_synced_hash
                                    .store(hash, std::sync::atomic::Ordering::Release);
                                let out_seq = clip_tracker
                                    .out_seq
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                    .wrapping_add(1);
                                let mut pkt = Vec::with_capacity(5 + len);
                                pkt.push(kind);
                                pkt.extend_from_slice(&out_seq.to_le_bytes());
                                pkt.extend_from_slice(data);
                                let _ = clip_tx.try_send(pkt);
                            }
                        }
                    }
                    if scratch.capacity() > 1024 * 1024 {
                        scratch = Vec::new();
                    }
                }
            })
        {
            capture_handles.push(h);
        }
    } else {
        drop(clip_tx);
    }

    if let Some(audio_h) = platform::try_spawn_audio_capture(
        Arc::clone(&stop_flag),
        Arc::clone(&remote_audio_enabled),
        audio_down_tx.clone(),
    ) {
        capture_handles.push(audio_h);
    }
    if let Some(mic_h) = platform::try_spawn_mic_playback(
        Arc::clone(&stop_flag),
        Arc::clone(&mic_enabled),
        mic_up_rx,
        audio_down_tx.clone(),
    ) {
        capture_handles.push(mic_h);
    }
    drop(audio_down_tx);

    loop {
        if input_task.is_finished() {
            break;
        }
        // Poll 5000ms privacy watchdog & native emergency-escape state on every cycle.
        let _ = session_privacy_watchdog.tick(crate::imp::standby_loop::monotonic_now_ms());
        if session_privacy_watchdog.is_privacy_active() && !platform::privacy_is_active() {
            let _ = session_privacy_watchdog
                .force_restore(crate::imp::standby_loop::PrivacyRestoreReason::EmergencyHotkey);
        }
        enum OutPacket {
            PrivacyStatus(Vec<u8>),
            AudioDown(Vec<u8>),
            ControlAck(Vec<u8>),
            Clipboard(Vec<u8>),
            VideoFrame(u64, u8, Vec<u8>),
        }
        let next_out = tokio::select! {
            biased;
            Some(priv_bytes) = privacy_status_rx.recv() => Some(OutPacket::PrivacyStatus(priv_bytes)),
            Some(audio_bytes) = audio_down_rx.recv() => Some(OutPacket::AudioDown(audio_bytes)),
            Some(ack_bytes) = ack_rx.recv() => Some(OutPacket::ControlAck(ack_bytes)),
            Some(clip_bytes) = clip_rx.recv() => Some(OutPacket::Clipboard(clip_bytes)),
            f = frame_rx.recv() => f.map(|(seq, ftype, bytes)| OutPacket::VideoFrame(seq, ftype, bytes)),
            _ = tokio::time::sleep(Duration::from_millis(200)) => continue,
        };
        let Some(out_pkt) = next_out else {
            break;
        };
        let (ftype, bytes) = match out_pkt {
            OutPacket::PrivacyStatus(priv_bytes) => (FRAME_TYPE_PRIVACY_STATUS, priv_bytes),
            OutPacket::AudioDown(audio_bytes) => (FRAME_TYPE_AUDIO_DOWN, audio_bytes),
            OutPacket::ControlAck(ack_bytes) => (FRAME_TYPE_FILE, ack_bytes),
            OutPacket::Clipboard(clip_bytes) => (FRAME_TYPE_CLIPBOARD, clip_bytes),
            OutPacket::VideoFrame(seq, ftype, bytes) => {
                let prev = last_sent_seq.load(std::sync::atomic::Ordering::Relaxed);
                if seq <= prev {
                    continue;
                }
                last_sent_seq.store(seq, std::sync::atomic::Ordering::Relaxed);
                (ftype, bytes)
            }
        };

        let ts_us = session_start.elapsed().as_micros() as u64;
        let mut frame_hdr = [0u8; 13];
        frame_hdr[0] = ftype;
        frame_hdr[1..5].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
        frame_hdr[5..13].copy_from_slice(&ts_us.to_le_bytes());
        if writer.write_all(&frame_hdr).await.is_err()
            || writer.write_all(&bytes).await.is_err()
        {
            break;
        }
    }

    stop_flag.store(true, std::sync::atomic::Ordering::Release);
    drop(frame_rx);
    for handle in capture_handles {
        let _ = handle.join();
    }

    input_task.abort();
    let _ = input_task.await;
    platform::release_held_inputs();
    Ok(())
}

// ---------------------------------------------------------------------------
// Cross-Device Drag-and-Drop File Receiver (0x04, strict path-traversal defense)
// ---------------------------------------------------------------------------

struct ActiveIncomingFile {
    transfer_id: u32,
    sanitized_name: String,
    dest_dir: std::path::PathBuf,
    tmp_path: std::path::PathBuf,
    total_size: u64,
    received: u64,
    file: Option<std::fs::File>,
}

impl Drop for ActiveIncomingFile {
    fn drop(&mut self) {
        self.file.take();
        if !self.tmp_path.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.tmp_path);
        }
    }
}

fn json_escape_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => {}
            ch => out.push(ch),
        }
    }
    out
}

fn encode_file_ack_json(transfer_id: u32, ok: bool, saved_path: &str, error: &str) -> Vec<u8> {
    format!(
        "{{\"transferId\":{},\"ok\":{},\"savedPath\":\"{}\",\"error\":\"{}\"}}",
        transfer_id,
        if ok { "true" } else { "false" },
        json_escape_str(saved_path),
        json_escape_str(error),
    )
    .into_bytes()
}

fn is_windows_reserved_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Strictly sanitizes a remote drag-dropped filename per AGENTS.md §4.5:
/// rejects `..` traversal, absolute/drive-prefixed paths, strips illegal cross-platform characters,
/// guards Windows reserved device names, and bounds UTF-8 length to <= 200 bytes.
pub(crate) fn sanitize_transfer_filename(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 512 {
        return None;
    }
    // Reject absolute Unix/UNC paths, drive-letter paths (e.g. `C:\...`), and ANY `..` segment.
    let bytes = trimmed.as_bytes();
    if bytes[0] == b'/' || bytes[0] == b'\\' {
        return None;
    }
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return None;
    }
    for seg in trimmed.split(['/', '\\']) {
        if seg == ".." {
            return None;
        }
    }
    // Never accept multi-segment relative paths either; senders must transmit a pure basename.
    if trimmed.contains('/') || trimmed.contains('\\') {
        return None;
    }

    let mut clean = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        if (ch as u32) < 0x20 || ch == '\u{7F}' {
            continue;
        }
        match ch {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => clean.push('_'),
            _ => clean.push(ch),
        }
    }
    let clean = clean.trim().trim_end_matches(['.', ' ']).to_owned();
    if clean.is_empty() || clean == "." || clean == ".." {
        return None;
    }

    let mut final_name = if is_windows_reserved_device_name(&clean) {
        format!("_{clean}")
    } else {
        clean
    };

    if final_name.len() > 200 {
        // Preserve short extension when truncating long filenames on UTF-8 boundaries.
        let ext = final_name
            .rsplit_once('.')
            .and_then(|(s, e)| (!s.is_empty() && e.len() <= 16).then_some(e));
        if let Some(ext_str) = ext {
            let max_stem = 200usize.saturating_sub(ext_str.len() + 1);
            let mut stem_end = max_stem.min(final_name.len());
            while stem_end > 0 && !final_name.is_char_boundary(stem_end) {
                stem_end -= 1;
            }
            final_name = format!("{}.{}", &final_name[..stem_end], ext_str);
        } else {
            let mut end = 200;
            while end > 0 && !final_name.is_char_boundary(end) {
                end -= 1;
            }
            final_name.truncate(end);
        }
    }

    let final_name = final_name.trim_end_matches(['.', ' ']).to_owned();
    if final_name.is_empty() || final_name == "." || final_name == ".." {
        return None;
    }
    Some(final_name)
}

/// Strictly sanitizes a multi-segment relative transfer path (e.g. `MyFolder/sub/file.txt`)
/// while rejecting absolute/drive/UNC paths, `..`/`.` traversal, depth > 16, or UTF-8 > 480 bytes.
pub(crate) fn sanitize_transfer_relpath(raw: &str) -> Option<Vec<String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 480 {
        return None;
    }
    let bytes = trimmed.as_bytes();
    if bytes[0] == b'/' || bytes[0] == b'\\' {
        return None;
    }
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return None;
    }
    let normalized = trimmed.replace('\\', "/");
    let raw_segs: Vec<&str> = normalized.split('/').collect();
    if raw_segs.is_empty() || raw_segs.len() > MAX_TRANSFER_DEPTH {
        return None;
    }
    let mut out = Vec::with_capacity(raw_segs.len());
    for seg in raw_segs {
        if seg.is_empty() || seg == "." || seg == ".." {
            return None;
        }
        let clean = sanitize_transfer_filename(seg)?;
        out.push(clean);
    }
    Some(out)
}

fn ensure_safe_subdir(base_dir: &std::path::Path, segments: &[String]) -> Option<std::path::PathBuf> {
    let mut cur = base_dir.to_path_buf();
    for seg in segments {
        cur.push(seg);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return None;
                }
            }
            Err(_) => {
                if std::fs::create_dir(&cur).is_err() {
                    let meta = std::fs::symlink_metadata(&cur).ok()?;
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return None;
                    }
                }
            }
        }
    }
    Some(cur)
}

struct PullEntry {
    local_path: std::path::PathBuf,
    rel_path: String,
    is_dir: bool,
}

fn collect_pull_entries(roots: &[std::path::PathBuf]) -> Vec<PullEntry> {
    fn walk_dir(
        dir: &std::path::Path,
        rel_prefix: &str,
        depth: usize,
        out: &mut Vec<PullEntry>,
    ) {
        if out.len() >= MAX_TRANSFER_ENTRIES || depth > MAX_TRANSFER_DEPTH {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else {
            out.push(PullEntry {
                local_path: dir.to_path_buf(),
                rel_path: rel_prefix.to_owned(),
                is_dir: true,
            });
            return;
        };
        let mut added_child = false;
        for entry in rd.flatten() {
            if out.len() >= MAX_TRANSFER_ENTRIES {
                break;
            }
            let p = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let child_rel = format!("{rel_prefix}/{name}");
            if child_rel.len() > 480 {
                continue;
            }
            if meta.is_dir() {
                added_child = true;
                walk_dir(&p, &child_rel, depth + 1, out);
            } else if meta.is_file() {
                added_child = true;
                out.push(PullEntry {
                    local_path: p,
                    rel_path: child_rel,
                    is_dir: false,
                });
            }
        }
        if !added_child && out.len() < MAX_TRANSFER_ENTRIES {
            out.push(PullEntry {
                local_path: dir.to_path_buf(),
                rel_path: rel_prefix.to_owned(),
                is_dir: true,
            });
        }
    }

    let mut out = Vec::new();
    for root in roots {
        if out.len() >= MAX_TRANSFER_ENTRIES {
            break;
        }
        let Ok(meta) = std::fs::symlink_metadata(root) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let Some(base) = root.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if base.is_empty() || base.len() > 480 {
            continue;
        }
        if meta.is_dir() {
            walk_dir(root, base, 1, &mut out);
        } else if meta.is_file() {
            out.push(PullEntry {
                local_path: root.clone(),
                rel_path: base.to_owned(),
                is_dir: false,
            });
        }
    }
    out
}

fn default_file_drop_dir() -> Option<std::path::PathBuf> {
    // 1. Prefer the currently active / frontmost File Explorer folder on the host!
    if let Some(active_dir) = platform::active_drop_directory() {
        if active_dir.is_dir() {
            return Some(active_dir);
        }
    }

    // 2. Fallback to Desktop, then Downloads/ZeroBound
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("USERPROFILE").map(std::path::PathBuf::from)?;
    #[cfg(not(target_os = "windows"))]
    let base = std::env::var_os("HOME").map(std::path::PathBuf::from)?;

    let desktop = base.join("Desktop");
    if desktop.is_dir() {
        return Some(desktop);
    }
    let dl = base.join("Downloads").join("ZeroBound");
    if std::fs::create_dir_all(&dl).is_ok() {
        return Some(dl);
    }
    None
}

fn stream_selected_host_files_to_client(
    tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    next_tid: Arc<std::sync::atomic::AtomicU32>,
) {
    use std::io::Read;
    let selected = platform::selected_shell_files();
    let entries = collect_pull_entries(&selected);
    if entries.is_empty() {
        let mut pkt = Vec::with_capacity(64);
        pkt.push(HOST_FILE_TAG_EMPTY);
        pkt.extend_from_slice("远端未选中可传输的文件或文件夹".as_bytes());
        let _ = tx.blocking_send(pkt);
        return;
    }

    let mut read_buf = vec![0u8; MAX_FILE_CHUNK_BYTES];
    for entry in entries {
        if stop.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        let Some(segs) = sanitize_transfer_relpath(&entry.rel_path) else {
            continue;
        };
        let clean_rel = segs.join("/");
        if clean_rel.len() > 480 {
            continue;
        }

        let mut tid = next_tid.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if tid == 0 {
            tid = next_tid.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }

        if entry.is_dir {
            let mut mk_pkt = Vec::with_capacity(5 + clean_rel.len());
            mk_pkt.push(HOST_FILE_TAG_MKDIR);
            mk_pkt.extend_from_slice(&tid.to_le_bytes());
            mk_pkt.extend_from_slice(clean_rel.as_bytes());
            if tx.blocking_send(mk_pkt).is_err() {
                break;
            }
            continue;
        }

        let Ok(meta) = std::fs::symlink_metadata(&entry.local_path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_FILE_TOTAL_BYTES {
            continue;
        }
        let Ok(mut file) = std::fs::File::open(&entry.local_path) else {
            continue;
        };

        let total_size = meta.len();
        let mut start_pkt = Vec::with_capacity(13 + clean_rel.len());
        start_pkt.push(HOST_FILE_TAG_START);
        start_pkt.extend_from_slice(&tid.to_le_bytes());
        start_pkt.extend_from_slice(&total_size.to_le_bytes());
        start_pkt.extend_from_slice(clean_rel.as_bytes());
        if tx.blocking_send(start_pkt).is_err() {
            break;
        }

        let mut failed = false;
        loop {
            if stop.load(std::sync::atomic::Ordering::Relaxed) {
                failed = true;
                break;
            }
            match file.read(&mut read_buf) {
                Ok(0) => break,
                Ok(n) => {
                    let mut chunk_pkt = Vec::with_capacity(5 + n);
                    chunk_pkt.push(HOST_FILE_TAG_CHUNK);
                    chunk_pkt.extend_from_slice(&tid.to_le_bytes());
                    chunk_pkt.extend_from_slice(&read_buf[..n]);
                    if tx.blocking_send(chunk_pkt).is_err() {
                        failed = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(_) => {
                    failed = true;
                    break;
                }
            }
        }

        let mut end_pkt = [0u8; 5];
        end_pkt[0] = if failed {
            HOST_FILE_TAG_CANCEL
        } else {
            HOST_FILE_TAG_FINISH
        };
        end_pkt[1..5].copy_from_slice(&tid.to_le_bytes());
        let _ = tx.blocking_send(end_pkt.to_vec());
        if failed {
            break;
        }
    }
}

fn allocate_unique_dest_path(dir: &std::path::Path, sanitized: &str) -> std::path::PathBuf {
    let direct = dir.join(sanitized);
    if !direct.exists() {
        return direct;
    }
    let (stem, ext) = match sanitized.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && e.len() <= 20 => (s, Some(e)),
        _ => (sanitized, None),
    };
    for idx in 1..=999u32 {
        let candidate_name = match ext {
            Some(e) => format!("{stem} ({idx}).{e}"),
            None => format!("{stem} ({idx})"),
        };
        let cand = dir.join(candidate_name);
        if !cand.exists() {
            return cand;
        }
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    dir.join(format!("{ts}_{sanitized}"))
}

fn handle_incoming_file_packet(
    sub_kind: u8,
    transfer_id: u32,
    payload: &[u8],
    active: &mut Option<ActiveIncomingFile>,
    ack_tx: &tokio::sync::mpsc::Sender<Vec<u8>>,
) {
    use std::io::Write;
    match sub_kind {
        FILE_SUB_MKDIR => {
            if payload.is_empty() || payload.len() > 480 {
                let _ = ack_tx.try_send(encode_file_ack_json(
                    transfer_id,
                    false,
                    "",
                    "invalid_dirname",
                ));
                return;
            }
            let Ok(raw_rel) = std::str::from_utf8(payload) else {
                let _ = ack_tx.try_send(encode_file_ack_json(
                    transfer_id,
                    false,
                    "",
                    "invalid_dirname_utf8",
                ));
                return;
            };
            let Some(segs) = sanitize_transfer_relpath(raw_rel) else {
                let _ = ack_tx.try_send(encode_file_ack_json(
                    transfer_id,
                    false,
                    "",
                    "invalid_dirname",
                ));
                return;
            };
            let Some(base_dir) = default_file_drop_dir() else {
                let _ = ack_tx.try_send(encode_file_ack_json(
                    transfer_id,
                    false,
                    "",
                    "dest_dir_unavailable",
                ));
                return;
            };
            if ensure_safe_subdir(&base_dir, &segs).is_none() {
                let _ = ack_tx.try_send(encode_file_ack_json(
                    transfer_id,
                    false,
                    "",
                    "mkdir_failed",
                ));
                return;
            }
            let leaf = base_dir.file_name().and_then(|s| s.to_str()).unwrap_or("");
            let dir_label = if leaf.eq_ignore_ascii_case("Desktop") || leaf.is_empty() {
                "桌面".to_owned()
            } else if leaf.eq_ignore_ascii_case("ZeroBound") {
                "下载/ZeroBound".to_owned()
            } else {
                leaf.to_owned()
            };
            let root_folder = segs.first().map(String::as_str).unwrap_or("");
            let _ = ack_tx.try_send(encode_file_ack_json(
                transfer_id,
                true,
                &format!("{dir_label}/{root_folder}"),
                "",
            ));
        }
        FILE_SUB_START => {
            *active = None; // Cleanly drop any prior incomplete transfer
            if payload.len() < 9 || payload.len() > 512 {
                let _ = ack_tx.try_send(encode_file_ack_json(
                    transfer_id,
                    false,
                    "",
                    "invalid_start_header",
                ));
                return;
            }
            let total_size = u64::from_le_bytes([
                payload[0], payload[1], payload[2], payload[3], payload[4], payload[5], payload[6],
                payload[7],
            ]);
            if total_size > MAX_FILE_TOTAL_BYTES {
                let _ = ack_tx.try_send(encode_file_ack_json(
                    transfer_id,
                    false,
                    "",
                    "file_too_large",
                ));
                return;
            }
            let raw_name = match std::str::from_utf8(&payload[8..]) {
                Ok(s) => s,
                Err(_) => {
                    let _ = ack_tx.try_send(encode_file_ack_json(
                        transfer_id,
                        false,
                        "",
                        "invalid_filename_utf8",
                    ));
                    return;
                }
            };
            let Some(segs) = sanitize_transfer_relpath(raw_name) else {
                let _ = ack_tx.try_send(encode_file_ack_json(
                    transfer_id,
                    false,
                    "",
                    "invalid_filename",
                ));
                return;
            };
            let Some(sanitized) = segs.last().cloned() else {
                let _ = ack_tx.try_send(encode_file_ack_json(
                    transfer_id,
                    false,
                    "",
                    "invalid_filename",
                ));
                return;
            };
            let Some(base_dir) = default_file_drop_dir() else {
                let _ = ack_tx.try_send(encode_file_ack_json(
                    transfer_id,
                    false,
                    "",
                    "dest_dir_unavailable",
                ));
                return;
            };
            let parent_segs = &segs[..segs.len() - 1];
            let Some(dest_dir) = ensure_safe_subdir(&base_dir, parent_segs) else {
                let _ = ack_tx.try_send(encode_file_ack_json(
                    transfer_id,
                    false,
                    "",
                    "mkdir_failed",
                ));
                return;
            };
            let tmp_name = format!(
                ".zb_{}_{}_{}.zbpart",
                std::process::id(),
                transfer_id,
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0)
            );
            let tmp_path = dest_dir.join(tmp_name);
            let file = match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)
            {
                Ok(f) => f,
                Err(_) => {
                    let _ = ack_tx.try_send(encode_file_ack_json(
                        transfer_id,
                        false,
                        "",
                        "create_temp_failed",
                    ));
                    return;
                }
            };
            *active = Some(ActiveIncomingFile {
                transfer_id,
                sanitized_name: sanitized,
                dest_dir,
                tmp_path,
                total_size,
                received: 0,
                file: Some(file),
            });
        }
        FILE_SUB_CHUNK => {
            let Some(cur) = active.as_mut() else {
                return;
            };
            if cur.transfer_id != transfer_id {
                return;
            }
            let next_total = cur.received.saturating_add(payload.len() as u64);
            if next_total > cur.total_size || next_total > MAX_FILE_TOTAL_BYTES {
                *active = None;
                let _ = ack_tx.try_send(encode_file_ack_json(
                    transfer_id,
                    false,
                    "",
                    "size_overflow",
                ));
                return;
            }
            if let Some(ref mut f) = cur.file {
                if f.write_all(payload).is_err() {
                    *active = None;
                    let _ = ack_tx.try_send(encode_file_ack_json(
                        transfer_id,
                        false,
                        "",
                        "disk_write_failed",
                    ));
                    return;
                }
                cur.received = next_total;
            }
        }
        FILE_SUB_FINISH => {
            let Some(mut cur) = active.take() else {
                let _ = ack_tx.try_send(encode_file_ack_json(
                    transfer_id,
                    false,
                    "",
                    "no_active_transfer",
                ));
                return;
            };
            if cur.transfer_id != transfer_id || cur.received != cur.total_size {
                let _ = ack_tx.try_send(encode_file_ack_json(
                    transfer_id,
                    false,
                    "",
                    "size_mismatch",
                ));
                return;
            }
            if let Some(mut f) = cur.file.take() {
                if f.flush().is_err() {
                    let _ = ack_tx.try_send(encode_file_ack_json(
                        transfer_id,
                        false,
                        "",
                        "flush_failed",
                    ));
                    return;
                }
            }
            let dst_path = allocate_unique_dest_path(&cur.dest_dir, &cur.sanitized_name);
            if dst_path.parent() != Some(cur.dest_dir.as_path()) {
                let _ = ack_tx.try_send(encode_file_ack_json(
                    transfer_id,
                    false,
                    "",
                    "invalid_dest_parent",
                ));
                return;
            }
            if std::fs::rename(&cur.tmp_path, &dst_path).is_ok() {
                cur.tmp_path.clear(); // Prevent Drop from deleting the finalized file
                let final_name = dst_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&cur.sanitized_name);
                let leaf = cur.dest_dir.file_name().and_then(|s| s.to_str()).unwrap_or("");
                let dir_label = if leaf.eq_ignore_ascii_case("Desktop") || leaf.is_empty() {
                    "桌面".to_owned()
                } else if leaf.eq_ignore_ascii_case("ZeroBound") {
                    "下载/ZeroBound".to_owned()
                } else {
                    leaf.to_owned()
                };
                let _ = ack_tx.try_send(encode_file_ack_json(
                    transfer_id,
                    true,
                    &format!("{dir_label}/{final_name}"),
                    "",
                ));
            } else {
                let _ = ack_tx.try_send(encode_file_ack_json(
                    transfer_id,
                    false,
                    "",
                    "rename_failed",
                ));
            }
        }
        FILE_SUB_CANCEL => {
            *active = None;
        }
        _ => {}
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::ffi::c_void;

    type CGDirectDisplayID = u32;
    type CGImageRef = *mut c_void;
    type CFMutableDataRef = *mut c_void;
    type CFStringRef = *mut c_void;
    type CFNumberRef = *mut c_void;
    type CFDictionaryRef = *mut c_void;
    type CGImageDestinationRef = *mut c_void;
    type CGEventRef = *mut c_void;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGMainDisplayID() -> CGDirectDisplayID;
        fn CGDisplayPixelsWide(display: CGDirectDisplayID) -> usize;
        fn CGDisplayPixelsHigh(display: CGDirectDisplayID) -> usize;
        fn CGDisplayCreateImage(display: CGDirectDisplayID) -> CGImageRef;
        fn CGImageRelease(image: CGImageRef);
        fn CGWarpMouseCursorPosition(new_cursor_position: CGPoint) -> i32;
        fn CGAssociateMouseAndMouseCursorPosition(connected: bool) -> i32;
        fn CGEventCreateMouseEvent(
            source: *const c_void,
            mouse_type: u32,
            mouse_cursor_position: CGPoint,
            mouse_button: u32,
        ) -> CGEventRef;
        fn CGEventCreateScrollWheelEvent(
            source: *const c_void,
            units: u32,
            wheel_count: u32,
            wheel1: i32,
            wheel2: i32,
        ) -> CGEventRef;
        fn CGEventCreateKeyboardEvent(
            source: *const c_void,
            virtual_key: u16,
            key_down: bool,
        ) -> CGEventRef;
        fn CGEventKeyboardSetUnicodeString(
            event: CGEventRef,
            string_length: usize,
            unicode_string: *const u16,
        );
        fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
        fn CGEventPost(tap: u32, event: CGEventRef);
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> bool;
        fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> bool;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFBooleanTrue: *const c_void;
        fn CFDataCreateMutable(allocator: *const c_void, capacity: isize) -> CFMutableDataRef;
        fn CFDataGetLength(the_data: CFMutableDataRef) -> isize;
        fn CFDataGetBytePtr(the_data: CFMutableDataRef) -> *const u8;
        fn CFStringCreateWithBytes(
            alloc: *const c_void,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external_representation: u8,
        ) -> CFStringRef;
        fn CFNumberCreate(
            allocator: *const c_void,
            the_type: isize,
            value_ptr: *const c_void,
        ) -> CFNumberRef;
        fn CFDictionaryCreate(
            allocator: *const c_void,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CFDictionaryRef;
        fn CFRelease(cf: *const c_void);
    }

    fn ensure_accessibility_prompted() {
        static CHECKED: std::sync::Once = std::sync::Once::new();
        CHECKED.call_once(|| {
            // SAFETY: CoreFoundation / ApplicationServices accessibility trust check.
            unsafe {
                if !AXIsProcessTrusted() {
                    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
                    let key_bytes = b"AXTrustedCheckOptionPrompt";
                    let key = CFStringCreateWithBytes(
                        std::ptr::null(),
                        key_bytes.as_ptr(),
                        key_bytes.len() as isize,
                        K_CF_STRING_ENCODING_UTF8,
                        0,
                    );
                    if !key.is_null() {
                        let keys: [*const c_void; 1] = [key.cast()];
                        let vals: [*const c_void; 1] = [kCFBooleanTrue];
                        let dict = CFDictionaryCreate(
                            std::ptr::null(),
                            keys.as_ptr(),
                            vals.as_ptr(),
                            1,
                            std::ptr::null(),
                            std::ptr::null(),
                        );
                        if !dict.is_null() {
                            let _ = AXIsProcessTrustedWithOptions(dict);
                            CFRelease(dict);
                        }
                        CFRelease(key);
                    }
                }
            }
        });
    }

    #[link(name = "ImageIO", kind = "framework")]
    unsafe extern "C" {
        fn CGImageDestinationCreateWithData(
            data: CFMutableDataRef,
            uti: CFStringRef,
            count: usize,
            options: *const c_void,
        ) -> CGImageDestinationRef;
        fn CGImageDestinationAddImage(
            idst: CGImageDestinationRef,
            image: CGImageRef,
            properties: *const c_void,
        );
        fn CGImageDestinationFinalize(idst: CGImageDestinationRef) -> bool;
    }

    pub fn screen_dimensions() -> (u32, u32) {
        // SAFETY: CoreGraphics display dimension queries are read-only and thread-safe.
        unsafe {
            let id = CGMainDisplayID();
            let w = CGDisplayPixelsWide(id) as u32;
            let h = CGDisplayPixelsHigh(id) as u32;
            (w.max(1280), h.max(720))
        }
    }

    pub fn capture_screen_frame(max_width: u32, quality_pct: u32) -> Option<Vec<u8>> {
        // SAFETY: All CoreFoundation/CoreGraphics/ImageIO handles are checked for null and
        // released before returning.
        unsafe {
            let disp = CGMainDisplayID();
            let img = CGDisplayCreateImage(disp);
            if img.is_null() {
                return None;
            }
            let data = CFDataCreateMutable(std::ptr::null(), 0);
            if data.is_null() {
                CGImageRelease(img);
                return None;
            }
            const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
            let uti_bytes = b"public.jpeg";
            let uti = CFStringCreateWithBytes(
                std::ptr::null(),
                uti_bytes.as_ptr(),
                uti_bytes.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
                0,
            );
            if uti.is_null() {
                CFRelease(data);
                CGImageRelease(img);
                return None;
            }
            let dest = CGImageDestinationCreateWithData(data, uti, 1, std::ptr::null());
            CFRelease(uti);
            if dest.is_null() {
                CFRelease(data);
                CGImageRelease(img);
                return None;
            }
            // Fast JPEG encoding properties: quality = 0.55, max pixel size = 1440px.
            // Shrinks Retina 4K/5K frames from ~2.5 MB (~4 FPS) to ~60 KB (~25-30 FPS).
            const K_CF_NUMBER_FLOAT64_TYPE: isize = 13;
            const K_CF_NUMBER_INT32_TYPE: isize = 3;
            let q_key_bytes = b"kCGImageDestinationLossyCompressionQuality";
            let q_key = CFStringCreateWithBytes(
                std::ptr::null(),
                q_key_bytes.as_ptr(),
                q_key_bytes.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
                0,
            );
            let quality: f64 = (quality_pct.clamp(35, 95) as f64) / 100.0;
            let q_val = CFNumberCreate(
                std::ptr::null(),
                K_CF_NUMBER_FLOAT64_TYPE,
                (&quality as *const f64).cast::<c_void>(),
            );
            let s_key_bytes = b"kCGImageDestinationImageMaxPixelSize";
            let s_key = CFStringCreateWithBytes(
                std::ptr::null(),
                s_key_bytes.as_ptr(),
                s_key_bytes.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
                0,
            );
            let max_px: i32 = max_width.clamp(640, 3840) as i32;
            let s_val = CFNumberCreate(
                std::ptr::null(),
                K_CF_NUMBER_INT32_TYPE,
                (&max_px as *const i32).cast::<c_void>(),
            );
            let keys: [*const c_void; 2] = [q_key.cast(), s_key.cast()];
            let vals: [*const c_void; 2] = [q_val.cast(), s_val.cast()];
            let props = if !q_key.is_null() && !q_val.is_null() && !s_key.is_null() && !s_val.is_null() {
                CFDictionaryCreate(
                    std::ptr::null(),
                    keys.as_ptr(),
                    vals.as_ptr(),
                    2,
                    std::ptr::null(),
                    std::ptr::null(),
                )
            } else {
                std::ptr::null_mut()
            };

            CGImageDestinationAddImage(dest, img, props);
            let finalized = CGImageDestinationFinalize(dest);
            if !props.is_null() {
                CFRelease(props);
            }
            if !q_key.is_null() {
                CFRelease(q_key);
            }
            if !q_val.is_null() {
                CFRelease(q_val);
            }
            if !s_key.is_null() {
                CFRelease(s_key);
            }
            if !s_val.is_null() {
                CFRelease(s_val);
            }
            CFRelease(dest);
            CGImageRelease(img);

            let out = if finalized {
                let len = CFDataGetLength(data);
                let ptr = CFDataGetBytePtr(data);
                if len > 0 && !ptr.is_null() {
                    Some(std::slice::from_raw_parts(ptr, len as usize).to_vec())
                } else {
                    None
                }
            } else {
                None
            };
            CFRelease(data);
            out
        }
    }

    static MAC_LAST_X: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
    static MAC_LAST_Y: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
    static MAC_LEFT_DOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    static MAC_RIGHT_DOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    pub fn inject_input(kind: u8, a: i32, b: i32, scr_w: u32, scr_h: u32) {
        use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
        ensure_accessibility_prompted();

        static LAST_CLICK_MS: AtomicU64 = AtomicU64::new(0);
        static CLICK_COUNT: AtomicI32 = AtomicI32::new(1);

        // Use kCGSessionEventTap (1) which works reliably for user-session remote agents.
        const K_CG_SESSION_EVENT_TAP: u32 = 1;
        const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
        const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
        const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
        const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
        const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
        const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
        const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
        const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
        const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;

        // SAFETY: CoreGraphics events are created, posted to session tap, and released immediately.
        unsafe {
            match kind {
                INPUT_MOUSE_ABS => {
                    let x = ((a.clamp(0, 65535) as f64) / 65535.0) * (scr_w as f64);
                    let y = ((b.clamp(0, 65535) as f64) / 65535.0) * (scr_h as f64);
                    MAC_LAST_X.store(x.round() as i32, Ordering::Relaxed);
                    MAC_LAST_Y.store(y.round() as i32, Ordering::Relaxed);
                    let pt = CGPoint { x, y };
                    let (ev_type, btn) = if MAC_LEFT_DOWN.load(Ordering::Relaxed) {
                        (K_CG_EVENT_LEFT_MOUSE_DRAGGED, 0)
                    } else if MAC_RIGHT_DOWN.load(Ordering::Relaxed) {
                        (K_CG_EVENT_RIGHT_MOUSE_DRAGGED, 1)
                    } else {
                        let _ = CGWarpMouseCursorPosition(pt);
                        let _ = CGAssociateMouseAndMouseCursorPosition(true);
                        (K_CG_EVENT_MOUSE_MOVED, 0)
                    };
                    let ev = CGEventCreateMouseEvent(std::ptr::null(), ev_type, pt, btn);
                    if !ev.is_null() {
                        CGEventPost(K_CG_SESSION_EVENT_TAP, ev);
                        CFRelease(ev);
                    }
                }
                INPUT_MOUSE_BTN => {
                    let pt = CGPoint {
                        x: MAC_LAST_X.load(Ordering::Relaxed) as f64,
                        y: MAC_LAST_Y.load(Ordering::Relaxed) as f64,
                    };
                    let pressed = b != 0;
                    // Track double-click state within 450ms for macOS Finder/apps.
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    let click_state = if a == 0 && pressed {
                        let prev = LAST_CLICK_MS.swap(now_ms, Ordering::Relaxed);
                        let next = if now_ms.saturating_sub(prev) <= 450 {
                            (CLICK_COUNT.load(Ordering::Relaxed) + 1).min(3)
                        } else {
                            1
                        };
                        CLICK_COUNT.store(next, Ordering::Relaxed);
                        next
                    } else {
                        CLICK_COUNT.load(Ordering::Relaxed).max(1)
                    };
                    if a == 0 {
                        MAC_LEFT_DOWN.store(pressed, Ordering::Relaxed);
                    } else if a == 1 {
                        MAC_RIGHT_DOWN.store(pressed, Ordering::Relaxed);
                    }
                    // HudMouseButton: 0 = left, 1 = right, 2 = middle
                    let (ev_type, btn) = match a {
                        0 => (
                            if pressed {
                                K_CG_EVENT_LEFT_MOUSE_DOWN
                            } else {
                                K_CG_EVENT_LEFT_MOUSE_UP
                            },
                            0,
                        ),
                        1 => (
                            if pressed {
                                K_CG_EVENT_RIGHT_MOUSE_DOWN
                            } else {
                                K_CG_EVENT_RIGHT_MOUSE_UP
                            },
                            1,
                        ),
                        _ => (
                            if pressed {
                                K_CG_EVENT_OTHER_MOUSE_DOWN
                            } else {
                                K_CG_EVENT_OTHER_MOUSE_UP
                            },
                            2,
                        ),
                    };
                    let _ = CGWarpMouseCursorPosition(pt);
                    let ev = CGEventCreateMouseEvent(std::ptr::null(), ev_type, pt, btn);
                    if !ev.is_null() {
                        // kCGMouseEventClickState = 1
                        CGEventSetIntegerValueField(ev, 1, i64::from(click_state));
                        CGEventPost(K_CG_SESSION_EVENT_TAP, ev);
                        CFRelease(ev);
                    }
                }
                INPUT_MOUSE_WHEEL => {
                    let ev = CGEventCreateScrollWheelEvent(std::ptr::null(), 0, 2, b, a);
                    if !ev.is_null() {
                        CGEventPost(K_CG_SESSION_EVENT_TAP, ev);
                        CFRelease(ev);
                    }
                }
                INPUT_KEY => {
                    if let Some(vk) = hid_to_mac_keycode_pure((a & 0xFF) as u16) {
                        let ev = CGEventCreateKeyboardEvent(std::ptr::null(), vk, b != 0);
                        if !ev.is_null() {
                            CGEventPost(K_CG_SESSION_EVENT_TAP, ev);
                            CFRelease(ev);
                        }
                    }
                }
                INPUT_UNICODE_CHAR => {
                    if let Some((utf16, len)) = encode_unicode_scalar_utf16_pure(a as u32) {
                        let down = CGEventCreateKeyboardEvent(std::ptr::null(), 0, true);
                        if !down.is_null() {
                            CGEventKeyboardSetUnicodeString(down, len, utf16.as_ptr());
                            CGEventPost(K_CG_SESSION_EVENT_TAP, down);
                            CFRelease(down);
                        }
                        let up = CGEventCreateKeyboardEvent(std::ptr::null(), 0, false);
                        if !up.is_null() {
                            CGEventKeyboardSetUnicodeString(up, len, utf16.as_ptr());
                            CGEventPost(K_CG_SESSION_EVENT_TAP, up);
                            CFRelease(up);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    pub fn release_held_inputs() {
        use std::sync::atomic::Ordering;
        const K_CG_SESSION_EVENT_TAP: u32 = 1;
        const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
        const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;

        let rel_left = MAC_LEFT_DOWN.swap(false, Ordering::AcqRel);
        let rel_right = MAC_RIGHT_DOWN.swap(false, Ordering::AcqRel);
        if !rel_left && !rel_right {
            return;
        }
        let pt = CGPoint {
            x: MAC_LAST_X.load(Ordering::Relaxed) as f64,
            y: MAC_LAST_Y.load(Ordering::Relaxed) as f64,
        };
        // SAFETY: Posts synthetic mouse-up events for any held buttons on disconnect and releases them.
        unsafe {
            if rel_left {
                let ev = CGEventCreateMouseEvent(std::ptr::null(), K_CG_EVENT_LEFT_MOUSE_UP, pt, 0);
                if !ev.is_null() {
                    CGEventPost(K_CG_SESSION_EVENT_TAP, ev);
                    CFRelease(ev);
                }
            }
            if rel_right {
                let ev = CGEventCreateMouseEvent(std::ptr::null(), K_CG_EVENT_RIGHT_MOUSE_UP, pt, 1);
                if !ev.is_null() {
                    CGEventPost(K_CG_SESSION_EVENT_TAP, ev);
                    CFRelease(ev);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn try_spawn_h264_capture(
        _stop: Arc<std::sync::atomic::AtomicBool>,
        _target_w: Arc<std::sync::atomic::AtomicU32>,
        _target_h: Arc<std::sync::atomic::AtomicU32>,
        _target_fps: Arc<std::sync::atomic::AtomicU32>,
        _target_q: Arc<std::sync::atomic::AtomicU32>,
        _super_screen: Arc<std::sync::atomic::AtomicBool>,
        _force_idr: Arc<std::sync::atomic::AtomicBool>,
        _next_seq: Arc<std::sync::atomic::AtomicU64>,
        _tx: tokio::sync::mpsc::Sender<(u64, u8, Vec<u8>)>,
    ) -> bool {
        false
    }

    pub fn active_drop_directory() -> Option<std::path::PathBuf> {
        None
    }

    pub fn selected_shell_files() -> Vec<std::path::PathBuf> {
        Vec::new()
    }

    pub fn clipboard_supported() -> bool {
        false
    }

    pub fn clipboard_seq() -> u32 {
        0
    }

    pub fn clipboard_read_into(_buf: &mut Vec<u8>) -> Option<(u8, usize)> {
        None
    }

    pub fn clipboard_write(_kind: u8, _data: &[u8]) -> bool {
        false
    }

    pub fn audio_supported() -> bool {
        false
    }

    pub fn mic_route_info() -> (String, String) {
        ("none".to_owned(), String::new())
    }

    pub fn try_spawn_audio_capture(
        _stop: Arc<std::sync::atomic::AtomicBool>,
        _enabled: Arc<std::sync::atomic::AtomicBool>,
        _tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    ) -> Option<std::thread::JoinHandle<()>> {
        None
    }

    pub fn try_spawn_mic_playback(
        _stop: Arc<std::sync::atomic::AtomicBool>,
        _enabled: Arc<std::sync::atomic::AtomicBool>,
        _rx: std::sync::mpsc::Receiver<(u8, Vec<u8>)>,
        _status_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    ) -> Option<std::thread::JoinHandle<()>> {
        None
    }

    pub fn trigger_send_sas() {}

    pub fn privacy_apply(
        _mode: zb_proto::PrivacyMode,
        _style: zb_proto::PrivacyScreensaverStyle,
        _block_local_input: bool,
        _image_path: Option<&str>,
        _caption: &str,
    ) -> bool {
        false
    }

    pub fn privacy_disable() {}

    pub fn privacy_heartbeat() {}

    pub fn privacy_is_active() -> bool {
        false
    }

    pub fn privacy_recover_crash_backup() {}
}

#[cfg(target_os = "windows")]
mod platform {
    use super::*;
    use std::ffi::c_void;

    #[repr(C)]
    struct MouseInput {
        dx: i32,
        dy: i32,
        mouse_data: u32,
        dw_flags: u32,
        time: u32,
        dw_extra_info: usize,
    }

    #[repr(C)]
    struct KeybdInput {
        w_vk: u16,
        w_scan: u16,
        dw_flags: u32,
        time: u32,
        dw_extra_info: usize,
    }

    #[repr(C)]
    union InputUnion {
        mi: std::mem::ManuallyDrop<MouseInput>,
        ki: std::mem::ManuallyDrop<KeybdInput>,
    }

    #[repr(C)]
    struct WinInput {
        r#type: u32,
        u: InputUnion,
    }

    #[repr(C)]
    struct WinPoint {
        x: i32,
        y: i32,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetProcessDPIAware() -> i32;
        fn GetSystemMetrics(index: i32) -> i32;
        fn GetCursorPos(lp_point: *mut WinPoint) -> i32;
        fn SetCursorPos(x: i32, y: i32) -> i32;
        fn GetKeyState(n_virt_key: i32) -> i16;
        fn GetForegroundWindow() -> *mut c_void;
        fn GetWindowThreadProcessId(hwnd: *mut c_void, lpdw_process_id: *mut u32) -> u32;
        fn AttachThreadInput(id_attach: u32, id_attach_to: u32, f_attach: i32) -> i32;
        fn SendInput(c_inputs: u32, p_inputs: *const WinInput, cb_size: i32) -> u32;
        fn mouse_event(dw_flags: u32, dx: i32, dy: i32, dw_data: u32, dw_extra_info: usize);
        fn OpenInputDesktop(dw_flags: u32, f_inherit: i32, dw_desired_access: u32) -> *mut c_void;
        fn GetThreadDesktop(dw_thread_id: u32) -> *mut c_void;
        fn GetUserObjectInformationW(
            h_obj: *mut c_void,
            n_index: i32,
            pv_info: *mut c_void,
            n_length: u32,
            lpn_length_needed: *mut u32,
        ) -> i32;
        fn SetThreadDesktop(h_desktop: *mut c_void) -> i32;
        fn CloseDesktop(h_desktop: *mut c_void) -> i32;
        fn GetDC(hwnd: *mut c_void) -> *mut c_void;
        fn ReleaseDC(hwnd: *mut c_void, hdc: *mut c_void) -> i32;
    }

    #[repr(C)]
    struct EncoderParameter {
        guid: Guid,
        number_of_values: u32,
        value_type: u32,
        value: *const c_void,
    }

    #[repr(C)]
    struct EncoderParameters {
        count: u32,
        parameter: [EncoderParameter; 1],
    }

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    #[repr(C)]
    struct GdiplusStartupInput {
        gdiplus_version: u32,
        debug_event_callback: usize,
        suppress_background_thread: i32,
        suppress_external_codecs: i32,
    }

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CreateStreamOnHGlobal(
            hglobal: *mut c_void,
            delete_on_release: i32,
            ppstm: *mut *mut c_void,
        ) -> i32;
        fn GetHGlobalFromStream(pstm: *mut c_void, phglobal: *mut *mut c_void) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThread() -> *mut c_void;
        fn GetCurrentThreadId() -> u32;
        fn SetThreadPriority(h_thread: *mut c_void, n_priority: i32) -> i32;
        fn GlobalLock(hmem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(hmem: *mut c_void) -> i32;
        fn GlobalSize(hmem: *mut c_void) -> usize;
        fn LoadLibraryA(lp_lib_file_name: *const u8) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *const c_void;
    }

    #[link(name = "gdiplus")]
    unsafe extern "system" {
        fn GdiplusStartup(
            token: *mut usize,
            input: *const GdiplusStartupInput,
            output: *mut c_void,
        ) -> i32;
        fn GdipCreateBitmapFromHBITMAP(
            hbm: *mut c_void,
            hpal: *mut c_void,
            bitmap: *mut *mut c_void,
        ) -> i32;
        fn GdipSaveImageToStream(
            image: *mut c_void,
            stream: *mut c_void,
            clsid_encoder: *const Guid,
            encoder_params: *const c_void,
        ) -> i32;
        fn GdipDisposeImage(image: *mut c_void) -> i32;
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn CreateCompatibleDC(hdc: *mut c_void) -> *mut c_void;
        fn CreateCompatibleBitmap(hdc: *mut c_void, cx: i32, cy: i32) -> *mut c_void;
        fn SelectObject(hdc: *mut c_void, h: *mut c_void) -> *mut c_void;
        fn BitBlt(
            hdc: *mut c_void,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            hdc_src: *mut c_void,
            x1: i32,
            y1: i32,
            rop: u32,
        ) -> i32;
        fn SetStretchBltMode(hdc: *mut c_void, mode: i32) -> i32;
        fn StretchBlt(
            hdc_dest: *mut c_void,
            x_dest: i32,
            y_dest: i32,
            w_dest: i32,
            h_dest: i32,
            hdc_src: *mut c_void,
            x_src: i32,
            y_src: i32,
            w_src: i32,
            h_src: i32,
            rop: u32,
        ) -> i32;
        fn DeleteObject(ho: *mut c_void) -> i32;
        fn DeleteDC(hdc: *mut c_void) -> i32;
    }

    fn ensure_gdiplus() {
        static TOKEN: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        let _ = TOKEN.get_or_init(|| {
            let mut tok = 0usize;
            let inp = GdiplusStartupInput {
                gdiplus_version: 1,
                debug_event_callback: 0,
                suppress_background_thread: 0,
                suppress_external_codecs: 0,
            };
            // SAFETY: One-time Per-Monitor-V2 DPI awareness & GDI+ initialization so mouse
            // coordinates and capture align 1:1 with physical pixels at any Windows DPI scale.
            unsafe {
                type SetDpiCtxFn = unsafe extern "system" fn(isize) -> i32;
                let user32 = LoadLibraryA(c"user32.dll".as_ptr().cast::<u8>());
                let mut per_mon_ok = false;
                if !user32.is_null() {
                    let sym = GetProcAddress(
                        user32,
                        c"SetProcessDpiAwarenessContext".as_ptr().cast::<u8>(),
                    );
                    if !sym.is_null() {
                        let f: SetDpiCtxFn = std::mem::transmute(sym);
                        // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 = (DPI_AWARENESS_CONTEXT)-4
                        per_mon_ok = f(-4) != 0;
                    }
                }
                if !per_mon_ok {
                    let _ = SetProcessDPIAware();
                }
                let _ = GdiplusStartup(&mut tok, &inp, std::ptr::null_mut());
            }
            tok
        });
    }

    pub fn screen_dimensions() -> (u32, u32) {
        ensure_gdiplus();
        // SAFETY: `GetSystemMetrics` is a pure read-only Win32 query.
        unsafe {
            let w = GetSystemMetrics(0).max(1280) as u32;
            let h = GetSystemMetrics(1).max(720) as u32;
            (w, h)
        }
    }

    pub fn capture_screen_frame(max_width: u32, quality_pct: u32) -> Option<Vec<u8>> {
        ensure_gdiplus();
        // Bind calling thread to active WinSta0 input desktop (Winlogon/UAC or Default)
        // so layered system dialogs and UAC secure desktops remain visible in GDI fallback.
        sync_thread_to_input_desktop();
        const SRCCOPY_CAPTUREBLT: u32 = 0x40CC_0020; // SRCCOPY | CAPTUREBLT for WS_EX_LAYERED popups
        const CLSID_JPEG: Guid = Guid {
            data1: 0x557C_F401,
            data2: 0x1A04,
            data3: 0x11D3,
            data4: [0x9A, 0x73, 0x00, 0x00, 0xF8, 0x1E, 0xF3, 0x2E],
        };
        const ENCODER_QUALITY_GUID: Guid = Guid {
            data1: 0x1D5B_E4B5,
            data2: 0xFA4A,
            data3: 0x452D,
            data4: [0x9C, 0xDD, 0x5D, 0xB3, 0x51, 0x05, 0xE7, 0xEB],
        };
        // SAFETY: All GDI/GDI+/COM handles are checked and released on every return path.
        unsafe {
            let (src_w, src_h) = screen_dimensions();
            let cap_w = max_width.clamp(640, 3840);
            let (w, h) = if src_w > cap_w {
                let dst_h = ((src_h as u64 * cap_w as u64) / src_w as u64).max(1) as u32;
                (cap_w, dst_h)
            } else {
                (src_w, src_h)
            };
            let hdc_screen = GetDC(std::ptr::null_mut());
            if hdc_screen.is_null() {
                return None;
            }
            let hdc_mem = CreateCompatibleDC(hdc_screen);
            let hbm = CreateCompatibleBitmap(hdc_screen, w as i32, h as i32);
            if hdc_mem.is_null() || hbm.is_null() {
                if !hbm.is_null() {
                    DeleteObject(hbm);
                }
                if !hdc_mem.is_null() {
                    DeleteDC(hdc_mem);
                }
                ReleaseDC(std::ptr::null_mut(), hdc_screen);
                return None;
            }
            let old = SelectObject(hdc_mem, hbm);
            if w == src_w && h == src_h {
                // Fast 1:1 BitBlt + CAPTUREBLT captures layered system popups & UAC dimmers.
                let _ = BitBlt(
                    hdc_mem,
                    0,
                    0,
                    w as i32,
                    h as i32,
                    hdc_screen,
                    0,
                    0,
                    SRCCOPY_CAPTUREBLT,
                );
            } else {
                // COLORONCOLOR (3) is 3x faster than HALFTONE for real-time 60 FPS scaling.
                let _ = SetStretchBltMode(hdc_mem, 3);
                let _ = StretchBlt(
                    hdc_mem,
                    0,
                    0,
                    w as i32,
                    h as i32,
                    hdc_screen,
                    0,
                    0,
                    src_w as i32,
                    src_h as i32,
                    SRCCOPY_CAPTUREBLT,
                );
            }
            SelectObject(hdc_mem, old);
            DeleteDC(hdc_mem);
            ReleaseDC(std::ptr::null_mut(), hdc_screen);

            // Encode HBITMAP directly to in-memory JPEG via GDI+ (~100 KB vs 6.2 MB BMP).
            let mut gp_bmp: *mut c_void = std::ptr::null_mut();
            let st_bmp = GdipCreateBitmapFromHBITMAP(hbm, std::ptr::null_mut(), &mut gp_bmp);
            DeleteObject(hbm);
            if st_bmp != 0 || gp_bmp.is_null() {
                return None;
            }

            let mut pstm: *mut c_void = std::ptr::null_mut();
            if CreateStreamOnHGlobal(std::ptr::null_mut(), 1, &mut pstm) != 0 || pstm.is_null() {
                GdipDisposeImage(gp_bmp);
                return None;
            }

            let quality_val: u32 = quality_pct.clamp(35, 95);
            let enc_params = EncoderParameters {
                count: 1,
                parameter: [EncoderParameter {
                    guid: ENCODER_QUALITY_GUID,
                    number_of_values: 1,
                    value_type: 4, // EncoderParameterValueTypeLong
                    value: (&quality_val as *const u32).cast::<c_void>(),
                }],
            };
            let st_save = GdipSaveImageToStream(
                gp_bmp,
                pstm,
                &CLSID_JPEG,
                (&enc_params as *const EncoderParameters).cast::<c_void>(),
            );
            GdipDisposeImage(gp_bmp);

            let out = if st_save == 0 {
                let mut hglob: *mut c_void = std::ptr::null_mut();
                if GetHGlobalFromStream(pstm, &mut hglob) == 0 && !hglob.is_null() {
                    let size = GlobalSize(hglob);
                    let ptr = GlobalLock(hglob);
                    let res = if !ptr.is_null() && size > 0 {
                        Some(std::slice::from_raw_parts(ptr.cast::<u8>(), size).to_vec())
                    } else {
                        None
                    };
                    if !ptr.is_null() {
                        GlobalUnlock(hglob);
                    }
                    res
                } else {
                    None
                }
            } else {
                None
            };

            // Release COM IStream (vtable slot 2: IUnknown::Release)
            let vtbl = *(pstm as *const *const unsafe extern "system" fn(*mut c_void) -> u32);
            let release_fn = *vtbl.add(2);
            let _ = release_fn(pstm);

            out
        }
    }

    static CAP_ORIGIN_X: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
    static CAP_ORIGIN_Y: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
    static CAP_WIDTH: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    static CAP_HEIGHT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    static HELD_MOUSE_MASK: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
    static HELD_KEY_HIDS: std::sync::Mutex<Vec<u16>> = std::sync::Mutex::new(Vec::new());
    static CURSOR_HEALTH: std::sync::Mutex<WinCursorHealthTracker> =
        std::sync::Mutex::new(WinCursorHealthTracker::new());

    fn mono_now_us() -> u64 {
        static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        EPOCH.get_or_init(Instant::now).elapsed().as_micros() as u64
    }

    struct ThreadOwnedDesktop(std::cell::Cell<*mut c_void>);

    impl ThreadOwnedDesktop {
        const fn new() -> Self {
            Self(std::cell::Cell::new(std::ptr::null_mut()))
        }

        fn replace(&self, new_hdesk: *mut c_void) {
            let prev = self.0.replace(new_hdesk);
            if !prev.is_null() {
                // SAFETY: `prev` was previously opened by `OpenInputDesktop` and is no longer
                // bound to this thread because `SetThreadDesktop(new_hdesk)` already succeeded.
                unsafe {
                    let _ = CloseDesktop(prev);
                }
            }
        }
    }

    impl Drop for ThreadOwnedDesktop {
        fn drop(&mut self) {
            let h = self.0.replace(std::ptr::null_mut());
            if !h.is_null() {
                // SAFETY: Best-effort close on thread teardown for owned `OpenInputDesktop` handle.
                unsafe {
                    let _ = CloseDesktop(h);
                }
            }
        }
    }

    thread_local! {
        static OWNED_INPUT_DESKTOP: ThreadOwnedDesktop = const { ThreadOwnedDesktop::new() };
        static LAST_DESKTOP_SYNC_US: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
        static LAST_DESKTOP_IS_SECURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    fn read_desktop_name(hdesk: *mut c_void) -> Option<([u16; 128], usize)> {
        if hdesk.is_null() {
            return None;
        }
        const UOI_NAME: i32 = 2;
        let mut buf = [0u16; 128];
        let mut needed: u32 = 0;
        // SAFETY: `buf` is valid writable memory of size `size_of_val(&buf)` bytes.
        let ok = unsafe {
            GetUserObjectInformationW(
                hdesk,
                UOI_NAME,
                buf.as_mut_ptr().cast::<c_void>(),
                std::mem::size_of_val(&buf) as u32,
                &mut needed,
            )
        };
        if ok == 0 {
            return None;
        }
        let units = ((needed as usize) / 2).min(buf.len());
        Some((buf, units))
    }

    /// Synchronizes the calling windowless thread to the active interactive input desktop
    /// (e.g. `WinSta0\Default` or `WinSta0\Winlogon` during UAC / lock screen) and returns
    /// `true` when the active input desktop is a non-`Default` secure desktop.
    fn sync_thread_to_input_desktop() -> bool {
        // Prefer MAXIMUM_ALLOWED so SYSTEM threads receive full DESKTOP_ALL_ACCESS needed for
        // `SendInput` on `WinSta0\Winlogon`; fall back to narrower masks if constrained.
        const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
        const DESKTOP_INPUT_RIGHTS: u32 = 0x01FF;
        const DESKTOP_MIN_RIGHTS: u32 = 0x0181;
        // SAFETY: Opens the active interactive WinSta0 input desktop; compares UOI_NAME against
        // the calling thread's current desktop so `CloseDesktop` is never called on an in-use
        // handle (zero HDESK kernel handle leak per AGENTS.md §2.3).
        unsafe {
            let mut hdesk = OpenInputDesktop(0, 0, MAXIMUM_ALLOWED);
            if hdesk.is_null() {
                hdesk = OpenInputDesktop(0, 0, DESKTOP_INPUT_RIGHTS);
            }
            if hdesk.is_null() {
                hdesk = OpenInputDesktop(0, 0, DESKTOP_MIN_RIGHTS);
            }
            if hdesk.is_null() {
                return LAST_DESKTOP_IS_SECURE.with(|c| c.get());
            }
            let new_name = read_desktop_name(hdesk);
            let is_secure = new_name
                .as_ref()
                .map(|(buf, len)| !is_win_desktop_name_default(&buf[..*len]))
                .unwrap_or(false);
            LAST_DESKTOP_IS_SECURE.with(|c| c.set(is_secure));
            LAST_DESKTOP_SYNC_US.with(|c| c.set(mono_now_us()));

            let cur = GetThreadDesktop(GetCurrentThreadId());
            if let (Some((a_buf, a_len)), Some((b_buf, b_len))) = (read_desktop_name(cur), new_name)
            {
                if a_len == b_len && a_buf[..a_len] == b_buf[..b_len] {
                    let _ = CloseDesktop(hdesk);
                    return is_secure;
                }
            }
            if SetThreadDesktop(hdesk) != 0 {
                OWNED_INPUT_DESKTOP.with(|slot| slot.replace(hdesk));
            } else {
                let _ = CloseDesktop(hdesk);
            }
            is_secure
        }
    }

    fn sync_thread_to_input_desktop_throttled(force: bool) -> bool {
        let now_us = mono_now_us();
        let prev_secure = LAST_DESKTOP_IS_SECURE.with(|c| c.get());
        let last_us = LAST_DESKTOP_SYNC_US.with(|c| c.get());
        let interval_us = if prev_secure { 20_000 } else { 35_000 };
        if force || now_us.saturating_sub(last_us) >= interval_us {
            sync_thread_to_input_desktop()
        } else {
            prev_secure
        }
    }

    enum WinInputCmd {
        Inject {
            kind: u8,
            a: i32,
            b: i32,
            scr_w: u32,
            scr_h: u32,
        },
        ReleaseAll,
    }

    /// Lazily spawns a single clean, windowless Win32 input thread (`zb-win-input`) on the first
    /// active remote input event (zero threads in standby per AGENTS.md §1.4).
    ///
    /// Why dedicated & windowless:
    /// 1. `SetThreadDesktop` fails with `ERROR_BUSY` if a thread has ever created windows/hooks
    ///    or called `AttachThreadInput`. Keeping this thread pure guarantees seamless desktop
    ///    re-attachment between `WinSta0\Default` and `WinSta0\Winlogon` (UAC / lock screen).
    /// 2. Serializes mouse moves and button clicks on one OS thread so Tokio worker hopping
    ///    never sends a click on a stale desktop handle.
    fn win_input_worker_tx() -> &'static std::sync::mpsc::SyncSender<WinInputCmd> {
        static TX: std::sync::OnceLock<std::sync::mpsc::SyncSender<WinInputCmd>> =
            std::sync::OnceLock::new();
        TX.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::sync_channel::<WinInputCmd>(512);
            let _ = std::thread::Builder::new()
                .name("zb-win-input".to_string())
                .spawn(move || {
                    const THREAD_PRIORITY_TIME_CRITICAL: i32 = 15;
                    // SAFETY: Boosts this dedicated T1 input thread per AGENTS.md §3.4.
                    unsafe {
                        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
                    }
                    let _ = sync_thread_to_input_desktop();
                    while let Ok(cmd) = rx.recv() {
                        match cmd {
                            WinInputCmd::Inject {
                                kind,
                                a,
                                b,
                                scr_w,
                                scr_h,
                            } => inject_input_on_worker(kind, a, b, scr_w, scr_h),
                            WinInputCmd::ReleaseAll => release_held_inputs_on_worker(),
                        }
                    }
                });
            tx
        })
    }

    fn build_win_key_input(mapping: zb_input::WinKeyMapping, pressed: bool) -> WinInput {
        const INPUT_KEYBOARD: u32 = 1;
        const KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
        const KEYEVENTF_KEYUP: u32 = 0x0002;
        const KEYEVENTF_SCANCODE: u32 = 0x0008;

        let mut flags = if pressed { 0 } else { KEYEVENTF_KEYUP };
        if mapping.extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        let (w_vk, w_scan) = if mapping.use_scancode && mapping.scancode != 0 {
            flags |= KEYEVENTF_SCANCODE;
            (0u16, mapping.scancode)
        } else {
            (mapping.vk, mapping.scancode)
        };
        WinInput {
            r#type: INPUT_KEYBOARD,
            u: InputUnion {
                ki: std::mem::ManuallyDrop::new(KeybdInput {
                    w_vk,
                    w_scan,
                    dw_flags: flags,
                    time: 0,
                    dw_extra_info: 0,
                }),
            },
        }
    }

    fn query_win_caps_lock_on() -> bool {
        const VK_CAPITAL: i32 = 0x14;
        // SAFETY: Attaching briefly to the foreground window thread ensures `GetKeyState`
        // reflects the live interactive CapsLock toggle bit even from a headless worker thread.
        unsafe {
            let cur_tid = GetCurrentThreadId();
            let fg_hwnd = GetForegroundWindow();
            let fg_tid = if !fg_hwnd.is_null() {
                GetWindowThreadProcessId(fg_hwnd, std::ptr::null_mut())
            } else {
                0
            };
            let attached = fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(cur_tid, fg_tid, 1) != 0;
            let state = GetKeyState(VK_CAPITAL);
            if attached {
                let _ = AttachThreadInput(cur_tid, fg_tid, 0);
            }
            (state & 0x0001) != 0
        }
    }

    pub fn release_held_inputs() {
        let _ = win_input_worker_tx().send(WinInputCmd::ReleaseAll);
    }

    fn release_held_inputs_on_worker() {
        let _ = sync_thread_to_input_desktop();
        const INPUT_MOUSE: u32 = 0;
        const MOUSEEVENTF_LEFTUP: u32 = 0x0004;
        const MOUSEEVENTF_RIGHTUP: u32 = 0x0010;
        const MOUSEEVENTF_MIDDLEUP: u32 = 0x0040;
        const MOUSEEVENTF_XUP: u32 = 0x0100;

        let mask = HELD_MOUSE_MASK.swap(0, std::sync::atomic::Ordering::AcqRel);
        let btns: [(u8, u32, u32); 5] = [
            (0, MOUSEEVENTF_LEFTUP, 0),
            (1, MOUSEEVENTF_RIGHTUP, 0),
            (2, MOUSEEVENTF_MIDDLEUP, 0),
            (3, MOUSEEVENTF_XUP, 1),
            (4, MOUSEEVENTF_XUP, 2),
        ];
        for (bit, flag, mdata) in btns {
            if (mask & (1u8 << bit)) != 0 {
                let inp = WinInput {
                    r#type: INPUT_MOUSE,
                    u: InputUnion {
                        mi: std::mem::ManuallyDrop::new(MouseInput {
                            dx: 0,
                            dy: 0,
                            mouse_data: mdata,
                            dw_flags: flag,
                            time: 0,
                            dw_extra_info: 0,
                        }),
                    },
                };
                // SAFETY: Valid Win32 `INPUT` struct releasing a previously held button.
                unsafe {
                    if SendInput(1, &inp, std::mem::size_of::<WinInput>() as i32) == 0 {
                        mouse_event(flag, 0, 0, mdata, 0);
                    }
                }
            }
        }
        let keys: Vec<u16> = match HELD_KEY_HIDS.lock() {
            Ok(mut g) => std::mem::take(&mut *g),
            Err(_) => Vec::new(),
        };
        for hid in keys.into_iter().rev() {
            if hid > u16::from(u8::MAX) {
                continue;
            }
            let Some(mapping) = zb_input::hid_to_win_key(zb_input::HidKeyCode(hid as u8)) else {
                continue;
            };
            let inp = build_win_key_input(mapping, false);
            // SAFETY: Valid Win32 `INPUT` struct releasing a previously held key.
            unsafe {
                let _ = SendInput(1, &inp, std::mem::size_of::<WinInput>() as i32);
            }
        }
    }

    pub fn inject_input(kind: u8, a: i32, b: i32, scr_w: u32, scr_h: u32) {
        if kind == INPUT_SYNC_LOCK_STATE {
            // Query foreground CapsLock on the caller thread so `zb-win-input` never calls
            // `AttachThreadInput` and stays 100% windowless for `SetThreadDesktop`.
            let lock_bits = (a & 0xFF) as u8;
            let valid_mask = (b & 0xFF) as u8;
            if (valid_mask & zb_input::LOCK_KEY_CAPS_LOCK) != 0 {
                let desired_caps = (lock_bits & zb_input::LOCK_KEY_CAPS_LOCK) != 0;
                let host_caps = query_win_caps_lock_on();
                if let Some(pulse) = zb_input::reconcile_caps_lock_state(desired_caps, host_caps) {
                    let tx = win_input_worker_tx();
                    let hid = i32::from(zb_input::hid::CAPS_LOCK.0);
                    let _ = tx.send(WinInputCmd::Inject {
                        kind: INPUT_KEY,
                        a: hid,
                        b: if pulse[0].pressed { 1 } else { 0 },
                        scr_w,
                        scr_h,
                    });
                    let _ = tx.send(WinInputCmd::Inject {
                        kind: INPUT_KEY,
                        a: hid,
                        b: if pulse[1].pressed { 1 } else { 0 },
                        scr_w,
                        scr_h,
                    });
                }
            }
            return;
        }
        let cmd = WinInputCmd::Inject {
            kind,
            a,
            b,
            scr_w,
            scr_h,
        };
        let tx = win_input_worker_tx();
        if kind == INPUT_MOUSE_ABS {
            // High-frequency pointer moves may coalesce under transient backpressure; clicks & keys never drop.
            let _ = tx.try_send(cmd);
        } else {
            let _ = tx.send(cmd);
        }
    }

    fn inject_input_on_worker(kind: u8, a: i32, b: i32, scr_w: u32, scr_h: u32) {
        use std::sync::atomic::{AtomicI32, Ordering};
        static LAST_TARGET_X: AtomicI32 = AtomicI32::new(i32::MIN);
        static LAST_TARGET_Y: AtomicI32 = AtomicI32::new(i32::MIN);

        // CRITICAL (V0.1.6): `SendInput` returns `1` (NOT `0`) even when called from a thread
        // still attached to the inactive `Default` desktop during a UAC (`Winlogon`) prompt!
        // Always sync desktop unconditionally on clicks/wheel/keys, and every 20-35ms on moves.
        let on_secure_desktop = sync_thread_to_input_desktop_throttled(kind != INPUT_MOUSE_ABS);

        let origin_x = CAP_ORIGIN_X.load(Ordering::Relaxed);
        let origin_y = CAP_ORIGIN_Y.load(Ordering::Relaxed);
        let eff_w = match CAP_WIDTH.load(Ordering::Relaxed) {
            0 => scr_w,
            w => w,
        };
        let eff_h = match CAP_HEIGHT.load(Ordering::Relaxed) {
            0 => scr_h,
            h => h,
        };

        const INPUT_MOUSE: u32 = 0;
        const MOUSEEVENTF_MOVE: u32 = 0x0001;
        const MOUSEEVENTF_LEFTDOWN: u32 = 0x0002;
        const MOUSEEVENTF_LEFTUP: u32 = 0x0004;
        const MOUSEEVENTF_RIGHTDOWN: u32 = 0x0008;
        const MOUSEEVENTF_RIGHTUP: u32 = 0x0010;
        const MOUSEEVENTF_MIDDLEDOWN: u32 = 0x0020;
        const MOUSEEVENTF_MIDDLEUP: u32 = 0x0040;
        const MOUSEEVENTF_XDOWN: u32 = 0x0080;
        const MOUSEEVENTF_XUP: u32 = 0x0100;
        const MOUSEEVENTF_WHEEL: u32 = 0x0800;
        const MOUSEEVENTF_HWHEEL: u32 = 0x1000;
        const MOUSEEVENTF_VIRTUALDESK: u32 = 0x4000;
        const MOUSEEVENTF_ABSOLUTE: u32 = 0x8000;
        const SM_XVIRTUALSCREEN: i32 = 76;
        const SM_YVIRTUALSCREEN: i32 = 77;
        const SM_CXVIRTUALSCREEN: i32 = 78;
        const SM_CYVIRTUALSCREEN: i32 = 79;

        let read_cursor_pos = || -> Option<(i32, i32)> {
            let mut cur = WinPoint {
                x: i32::MIN,
                y: i32::MIN,
            };
            // SAFETY: `cur` is a valid stack-allocated `POINT`.
            if unsafe { GetCursorPos(&mut cur) != 0 } {
                Some((cur.x, cur.y))
            } else {
                None
            }
        };

        let send_abs_mouse = |abs_dx: i32, abs_dy: i32, use_virtual_desk: bool| -> bool {
            let flags = if use_virtual_desk {
                MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK
            } else {
                MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE
            };
            let mv = WinInput {
                r#type: INPUT_MOUSE,
                u: InputUnion {
                    mi: std::mem::ManuallyDrop::new(MouseInput {
                        dx: abs_dx,
                        dy: abs_dy,
                        mouse_data: 0,
                        dw_flags: flags,
                        time: 0,
                        dw_extra_info: 0,
                    }),
                },
            };
            // SAFETY: `mv` is a properly initialized Win32 `INPUT` struct (40 bytes on x64).
            unsafe { SendInput(1, &mv, std::mem::size_of::<WinInput>() as i32) > 0 }
        };

        let send_rel_mouse = |dx: i32, dy: i32| -> bool {
            let mv = WinInput {
                r#type: INPUT_MOUSE,
                u: InputUnion {
                    mi: std::mem::ManuallyDrop::new(MouseInput {
                        dx,
                        dy,
                        mouse_data: 0,
                        dw_flags: MOUSEEVENTF_MOVE,
                        time: 0,
                        dw_extra_info: 0,
                    }),
                },
            };
            // SAFETY: `mv` is a properly initialized Win32 `INPUT` struct.
            unsafe { SendInput(1, &mv, std::mem::size_of::<WinInput>() as i32) > 0 }
        };

        let move_cursor_adaptive = |px: i32,
                                    py: i32,
                                    abs_dx: i32,
                                    abs_dy: i32,
                                    is_primary_single: bool,
                                    cur_pos: Option<(i32, i32)>| {
            let now_us = mono_now_us();
            let any_btn = HELD_MOUSE_MASK.load(Ordering::Relaxed) != 0;
            let (tier, reattach) = match CURSOR_HEALTH.lock() {
                Ok(mut h) => h.evaluate_before_input(cur_pos, now_us, any_btn),
                Err(_) => (WinMouseMoveTier::SendInputPrimary, false),
            };
            if reattach {
                let _ = sync_thread_to_input_desktop();
            }

            let sent_ok = match tier {
                WinMouseMoveTier::SendInputPrimary => {
                    // On single primary monitors, `MOVE | ABSOLUTE` without `VIRTUALDESK`
                    // avoids mouse filter/VDD quirks while preserving 100% native RIT dragging!
                    send_abs_mouse(abs_dx, abs_dy, !is_primary_single)
                }
                WinMouseMoveTier::SendInputAltFlag => {
                    if is_primary_single {
                        send_abs_mouse(abs_dx, abs_dy, true)
                    } else if let Some((cx, cy)) = cur_pos {
                        // On multi-monitor / Super Screen topologies, never drop VIRTUALDESK with
                        // virtual-desktop coords (which would map onto monitor 0); step straight to
                        // closed-loop hardware relative motion!
                        let dx = (px - cx).clamp(-2048, 2048);
                        let dy = (py - cy).clamp(-2048, 2048);
                        if dx == 0 && dy == 0 {
                            true
                        } else {
                            send_rel_mouse(dx, dy)
                        }
                    } else {
                        send_abs_mouse(abs_dx, abs_dy, true)
                    }
                }
                WinMouseMoveTier::SendInputRelative => {
                    if let Some((cx, cy)) = cur_pos {
                        let dx = (px - cx).clamp(-2048, 2048);
                        let dy = (py - cy).clamp(-2048, 2048);
                        if dx == 0 && dy == 0 {
                            true
                        } else {
                            send_rel_mouse(dx, dy)
                        }
                    } else {
                        send_abs_mouse(abs_dx, abs_dy, !is_primary_single)
                    }
                }
                WinMouseMoveTier::SetCursorPosFallback => {
                    // Guaranteed cursor movement even when UIPI or a driver filter blocks SendInput.
                    // SAFETY: Standard Win32 cursor positioning API.
                    unsafe {
                        let _ = SetCursorPos(px, py);
                        if any_btn {
                            // Trigger live WM_MOUSEMOVE during drags without conflicting double-warps.
                            mouse_event(MOUSEEVENTF_MOVE, 0, 0, 0, 0);
                        }
                    }
                    true
                }
            };

            if !sent_ok {
                let _ = sync_thread_to_input_desktop();
                // Immediate fallback so this exact move event is never lost on SendInput()==0.
                // SAFETY: Standard Win32 cursor positioning API.
                unsafe {
                    let _ = SetCursorPos(px, py);
                }
            }
            if let Ok(mut h) = CURSOR_HEALTH.lock() {
                h.record_send_result(sent_ok, cur_pos, (px, py), now_us);
            }
        };

        let inp = match kind {
            INPUT_MOUSE_ABS => {
                // SAFETY: Pure read-only Win32 virtual desktop bounds queries.
                let (vx, vy, vw, vh) = unsafe {
                    (
                        GetSystemMetrics(SM_XVIRTUALSCREEN),
                        GetSystemMetrics(SM_YVIRTUALSCREEN),
                        GetSystemMetrics(SM_CXVIRTUALSCREEN).max(eff_w as i32),
                        GetSystemMetrics(SM_CYVIRTUALSCREEN).max(eff_h as i32),
                    )
                };
                let (px, py, abs_dx, abs_dy) = map_win_abs_to_virtual_desk_pure(
                    a, b, origin_x, origin_y, eff_w, eff_h, vx, vy, vw, vh,
                );
                let prev_x = LAST_TARGET_X.swap(px, Ordering::Relaxed);
                let prev_y = LAST_TARGET_Y.swap(py, Ordering::Relaxed);
                let cur_pos = read_cursor_pos();
                if prev_x == px && prev_y == py && cur_pos == Some((px, py)) {
                    return;
                }
                let is_primary_single = origin_x == 0
                    && origin_y == 0
                    && vx == 0
                    && vy == 0
                    && vw == eff_w as i32
                    && vh == eff_h as i32;
                move_cursor_adaptive(px, py, abs_dx, abs_dy, is_primary_single, cur_pos);
                return;
            }
            INPUT_MOUSE_BTN => {
                let pressed = b != 0;
                let btn_bit: u8 = match a {
                    0..=4 => 1u8 << (a as u8),
                    _ => 0,
                };
                if btn_bit != 0 {
                    if pressed {
                        HELD_MOUSE_MASK.fetch_or(btn_bit, Ordering::AcqRel);
                    } else {
                        HELD_MOUSE_MASK.fetch_and(!btn_bit, Ordering::AcqRel);
                    }
                }
                // Check async health (never 1us race!) and only position via SetCursorPos when
                // we are already in SetCursorPosFallback (so RIT drag & cascading submenus never break).
                let cur_pos = read_cursor_pos();
                let now_us = mono_now_us();
                let (tier, reattach) = match CURSOR_HEALTH.lock() {
                    Ok(mut h) => h.evaluate_before_input(
                        cur_pos,
                        now_us,
                        HELD_MOUSE_MASK.load(Ordering::Relaxed) != 0,
                    ),
                    Err(_) => (WinMouseMoveTier::SendInputPrimary, false),
                };
                if reattach {
                    let _ = sync_thread_to_input_desktop();
                }
                if on_secure_desktop || tier == WinMouseMoveTier::SetCursorPosFallback {
                    let tx = LAST_TARGET_X.load(Ordering::Relaxed);
                    let ty = LAST_TARGET_Y.load(Ordering::Relaxed);
                    if tx != i32::MIN && ty != i32::MIN {
                        let drifted = cur_pos
                            .map(|(cx, cy)| (cx - tx).abs() > 2 || (cy - ty).abs() > 2)
                            .unwrap_or(true);
                        if drifted {
                            // SAFETY: Ensures cursor sits squarely on target button on UAC secure
                            // desktop (Winlogon) or when SendInput movement was proven blocked.
                            unsafe {
                                let _ = SetCursorPos(tx, ty);
                            }
                        }
                    }
                }

                // HudMouseButton: 0 = left, 1 = right, 2 = middle, 3 = X1 (Back), 4 = X2 (Forward)
                let (btn_flag, mdata) = match a {
                    0 => (if pressed { MOUSEEVENTF_LEFTDOWN } else { MOUSEEVENTF_LEFTUP }, 0u32),
                    1 => (if pressed { MOUSEEVENTF_RIGHTDOWN } else { MOUSEEVENTF_RIGHTUP }, 0u32),
                    2 => (if pressed { MOUSEEVENTF_MIDDLEDOWN } else { MOUSEEVENTF_MIDDLEUP }, 0u32),
                    3 => (if pressed { MOUSEEVENTF_XDOWN } else { MOUSEEVENTF_XUP }, 1u32),
                    4 => (if pressed { MOUSEEVENTF_XDOWN } else { MOUSEEVENTF_XUP }, 2u32),
                    _ => (if pressed { MOUSEEVENTF_MIDDLEDOWN } else { MOUSEEVENTF_MIDDLEUP }, 0u32),
                };
                let btn_inp = WinInput {
                    r#type: INPUT_MOUSE,
                    u: InputUnion {
                        mi: std::mem::ManuallyDrop::new(MouseInput {
                            dx: 0,
                            dy: 0,
                            mouse_data: mdata,
                            dw_flags: btn_flag,
                            time: 0,
                            dw_extra_info: 0,
                        }),
                    },
                };
                // SAFETY: `btn_inp` is a properly initialized Win32 `INPUT` struct.
                unsafe {
                    if SendInput(1, &btn_inp, std::mem::size_of::<WinInput>() as i32) == 0 {
                        let _ = sync_thread_to_input_desktop();
                        if SendInput(1, &btn_inp, std::mem::size_of::<WinInput>() as i32) == 0 {
                            mouse_event(btn_flag, 0, 0, mdata, 0);
                        }
                    }
                }
                return;
            }
            INPUT_MOUSE_WHEEL => {
                if b != 0 {
                    let v_inp = WinInput {
                        r#type: INPUT_MOUSE,
                        u: InputUnion {
                            mi: std::mem::ManuallyDrop::new(MouseInput {
                                dx: 0,
                                dy: 0,
                                mouse_data: (b.saturating_mul(120)) as u32,
                                dw_flags: MOUSEEVENTF_WHEEL,
                                time: 0,
                                dw_extra_info: 0,
                            }),
                        },
                    };
                    // SAFETY: `v_inp` is a properly initialized Win32 `INPUT` struct.
                    unsafe {
                        if SendInput(1, &v_inp, std::mem::size_of::<WinInput>() as i32) == 0 {
                            let _ = sync_thread_to_input_desktop();
                            mouse_event(MOUSEEVENTF_WHEEL, 0, 0, (b.saturating_mul(120)) as u32, 0);
                        }
                    }
                }
                if a != 0 {
                    let h_inp = WinInput {
                        r#type: INPUT_MOUSE,
                        u: InputUnion {
                            mi: std::mem::ManuallyDrop::new(MouseInput {
                                dx: 0,
                                dy: 0,
                                mouse_data: (a.saturating_mul(120)) as u32,
                                dw_flags: MOUSEEVENTF_HWHEEL,
                                time: 0,
                                dw_extra_info: 0,
                            }),
                        },
                    };
                    // SAFETY: `h_inp` is a properly initialized Win32 `INPUT` struct.
                    unsafe {
                        if SendInput(1, &h_inp, std::mem::size_of::<WinInput>() as i32) == 0 {
                            let _ = sync_thread_to_input_desktop();
                            mouse_event(
                                MOUSEEVENTF_HWHEEL,
                                0,
                                0,
                                (a.saturating_mul(120)) as u32,
                                0,
                            );
                        }
                    }
                }
                return;
            }
            INPUT_KEY => {
                let hid = (a & 0xFF) as u16;
                let Some(mapping) = zb_input::hid_to_win_key(zb_input::HidKeyCode(hid as u8)) else {
                    return;
                };
                if let Ok(mut g) = HELD_KEY_HIDS.lock() {
                    if b != 0 {
                        if !g.contains(&hid) {
                            g.push(hid);
                        }
                    } else {
                        g.retain(|&k| k != hid);
                    }
                }
                build_win_key_input(mapping, b != 0)
            }
            INPUT_UNICODE_CHAR => {
                const INPUT_KEYBOARD: u32 = 1;
                const KEYEVENTF_KEYUP: u32 = 0x0002;
                const KEYEVENTF_UNICODE: u32 = 0x0004;
                let Some((utf16, len)) = encode_unicode_scalar_utf16_pure(a as u32) else {
                    return;
                };
                let make_unicode_key = |unit: u16, key_up: bool| -> WinInput {
                    WinInput {
                        r#type: INPUT_KEYBOARD,
                        u: InputUnion {
                            ki: std::mem::ManuallyDrop::new(KeybdInput {
                                w_vk: 0,
                                w_scan: unit,
                                dw_flags: if key_up {
                                    KEYEVENTF_UNICODE | KEYEVENTF_KEYUP
                                } else {
                                    KEYEVENTF_UNICODE
                                },
                                time: 0,
                                dw_extra_info: 0,
                            }),
                        },
                    }
                };
                let cb_size = std::mem::size_of::<WinInput>() as i32;
                if len == 1 {
                    let inputs = [
                        make_unicode_key(utf16[0], false),
                        make_unicode_key(utf16[0], true),
                    ];
                    // SAFETY: `inputs` is a 2-element initialized Win32 `INPUT` array.
                    unsafe {
                        if SendInput(2, inputs.as_ptr(), cb_size) == 0 {
                            let _ = sync_thread_to_input_desktop();
                            let _ = SendInput(2, inputs.as_ptr(), cb_size);
                        }
                    }
                } else {
                    let inputs = [
                        make_unicode_key(utf16[0], false),
                        make_unicode_key(utf16[1], false),
                        make_unicode_key(utf16[0], true),
                        make_unicode_key(utf16[1], true),
                    ];
                    // SAFETY: `inputs` is a 4-element initialized Win32 `INPUT` array for a UTF-16 surrogate pair.
                    unsafe {
                        if SendInput(4, inputs.as_ptr(), cb_size) == 0 {
                            let _ = sync_thread_to_input_desktop();
                            let _ = SendInput(4, inputs.as_ptr(), cb_size);
                        }
                    }
                }
                return;
            }
            _ => return,
        };
        // SAFETY: `inp` is a properly initialized Win32 `INPUT` struct.
        unsafe {
            if SendInput(1, &inp, std::mem::size_of::<WinInput>() as i32) == 0 {
                let _ = sync_thread_to_input_desktop();
                let _ = SendInput(1, &inp, std::mem::size_of::<WinInput>() as i32);
            }
        }
    }

    type ShellQueryFn = unsafe extern "C" fn(*mut u8, u32) -> i32;
    type ClipSeqFn = unsafe extern "C" fn() -> u32;
    type ClipReadFn = unsafe extern "C" fn(*mut u8, *mut u8, u32) -> i32;
    type ClipWriteFn = unsafe extern "C" fn(u8, *const u8, u32) -> i32;

    fn load_live_h264_module() -> Option<*mut c_void> {
        static MOD: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        let raw = *MOD.get_or_init(|| {
            // SAFETY: Loads our bundled zb_live_h264.dll lazily on active session demand.
            unsafe { LoadLibraryA(c"zb_live_h264.dll".as_ptr().cast::<u8>()) as usize }
        });
        (raw != 0).then_some(raw as *mut c_void)
    }

    pub fn clipboard_supported() -> bool {
        let Some(hmod) = load_live_h264_module() else {
            return false;
        };
        // SAFETY: Symbol existence checks on loaded zb_live_h264.dll.
        unsafe {
            !GetProcAddress(hmod, c"zb_win_clipboard_seq".as_ptr().cast::<u8>()).is_null()
                && !GetProcAddress(hmod, c"zb_win_clipboard_read".as_ptr().cast::<u8>()).is_null()
                && !GetProcAddress(hmod, c"zb_win_clipboard_write".as_ptr().cast::<u8>()).is_null()
        }
    }

    pub fn clipboard_seq() -> u32 {
        let Some(hmod) = load_live_h264_module() else {
            return 0;
        };
        // SAFETY: Valid symbol lookup & C ABI call into zb_live_h264.dll.
        unsafe {
            let p_fn = GetProcAddress(hmod, c"zb_win_clipboard_seq".as_ptr().cast::<u8>());
            if p_fn.is_null() {
                return 0;
            }
            let f = std::mem::transmute::<*const c_void, ClipSeqFn>(p_fn);
            f()
        }
    }

    pub fn clipboard_read_into(buf: &mut Vec<u8>) -> Option<(u8, usize)> {
        let hmod = load_live_h264_module()?;
        // SAFETY: Valid symbol lookup & bounded buffer call into zb_live_h264.dll.
        let f = unsafe {
            let p_fn = GetProcAddress(hmod, c"zb_win_clipboard_read".as_ptr().cast::<u8>());
            if p_fn.is_null() {
                return None;
            }
            std::mem::transmute::<*const c_void, ClipReadFn>(p_fn)
        };
        if buf.len() < 262_144 {
            buf.resize(262_144, 0);
        }
        let mut kind: u8 = 0;
        // SAFETY: `kind` and `buf` pointers are valid for `buf.len()` bytes.
        let mut n = unsafe { f(&mut kind, buf.as_mut_ptr(), buf.len() as u32) };
        if n < -1 {
            let needed = (-n) as usize;
            if needed == 0 || needed > MAX_CLIPBOARD_BYTES {
                return None;
            }
            buf.resize(needed, 0);
            // SAFETY: Retry read with exact required capacity <= 32 MiB.
            n = unsafe { f(&mut kind, buf.as_mut_ptr(), buf.len() as u32) };
        }
        if n <= 0 || (kind != CLIP_KIND_TEXT && kind != CLIP_KIND_PNG) {
            return None;
        }
        let len = (n as usize).min(buf.len());
        Some((kind, len))
    }

    pub fn clipboard_write(kind: u8, data: &[u8]) -> bool {
        if data.is_empty() || data.len() > MAX_CLIPBOARD_BYTES {
            return false;
        }
        let Some(hmod) = load_live_h264_module() else {
            return false;
        };
        // SAFETY: Valid symbol lookup & read-only data slice passed to zb_live_h264.dll.
        unsafe {
            let p_fn = GetProcAddress(hmod, c"zb_win_clipboard_write".as_ptr().cast::<u8>());
            if p_fn.is_null() {
                return false;
            }
            let f = std::mem::transmute::<*const c_void, ClipWriteFn>(p_fn);
            f(kind, data.as_ptr(), data.len() as u32) != 0
        }
    }

    pub fn active_drop_directory() -> Option<std::path::PathBuf> {
        let hmod = load_live_h264_module()?;
        // SAFETY: Valid symbol lookup and bounded buffer call into zb_live_h264.dll.
        let p_fn = unsafe { GetProcAddress(hmod, c"zb_win_shell_get_active_dir".as_ptr().cast::<u8>()) };
        if p_fn.is_null() {
            return None;
        }
        let mut buf = vec![0u8; 4096];
        // SAFETY: `p_fn` matches `ShellQueryFn` ABI exported by zb_live_h264.dll.
        let n = unsafe {
            let f = std::mem::transmute::<*const c_void, ShellQueryFn>(p_fn);
            f(buf.as_mut_ptr(), buf.len() as u32)
        };
        if n <= 0 {
            return None;
        }
        let s = std::str::from_utf8(&buf[..(n as usize).min(buf.len())]).ok()?.trim();
        if s.is_empty() {
            return None;
        }
        let path = std::path::PathBuf::from(s);
        path.is_dir().then_some(path)
    }

    pub fn selected_shell_files() -> Vec<std::path::PathBuf> {
        let Some(hmod) = load_live_h264_module() else {
            return Vec::new();
        };
        // SAFETY: Valid symbol lookup and bounded buffer call into zb_live_h264.dll.
        let p_fn = unsafe { GetProcAddress(hmod, c"zb_win_shell_get_selected_files".as_ptr().cast::<u8>()) };
        if p_fn.is_null() {
            return Vec::new();
        }
        let mut buf = vec![0u8; 32768];
        // SAFETY: `p_fn` matches `ShellQueryFn` ABI exported by zb_live_h264.dll.
        let n = unsafe {
            let f = std::mem::transmute::<*const c_void, ShellQueryFn>(p_fn);
            f(buf.as_mut_ptr(), buf.len() as u32)
        };
        if n <= 0 {
            return Vec::new();
        }
        let Ok(text) = std::str::from_utf8(&buf[..(n as usize).min(buf.len())]) else {
            return Vec::new();
        };
        text.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(std::path::PathBuf::from)
            .filter(|p| {
                std::fs::symlink_metadata(p)
                    .map(|m| !m.file_type().is_symlink() && (m.is_file() || m.is_dir()))
                    .unwrap_or(false)
            })
            .collect()
    }

    type AudioCapCreateFn = unsafe extern "C" fn() -> *mut c_void;
    type AudioCapReadFn = unsafe extern "C" fn(*mut c_void, *mut u8, u32, u32) -> i32;
    type AudioCapDestroyFn = unsafe extern "C" fn(*mut c_void);
    type MicSinkCreateFn = unsafe extern "C" fn(*mut u8, u32) -> *mut c_void;
    type MicSinkWriteFn = unsafe extern "C" fn(*mut c_void, u8, *const u8, u32) -> i32;
    type MicSinkDestroyFn = unsafe extern "C" fn(*mut c_void);
    type MicProbeFn = unsafe extern "C" fn(*mut u8, u32) -> i32;

    fn parse_route_tag(raw: &str) -> (String, String) {
        if let Some((kind, name)) = raw.split_once(':') {
            (kind.trim().to_owned(), name.trim().to_owned())
        } else {
            ("speaker".to_owned(), raw.trim().to_owned())
        }
    }

    pub fn audio_supported() -> bool {
        let Some(hmod) = load_live_h264_module() else {
            return false;
        };
        // SAFETY: Read-only symbol existence checks on loaded zb_live_h264.dll.
        unsafe {
            !GetProcAddress(hmod, c"zb_win_audio_cap_create".as_ptr().cast::<u8>()).is_null()
                && !GetProcAddress(hmod, c"zb_win_audio_cap_read".as_ptr().cast::<u8>()).is_null()
                && !GetProcAddress(hmod, c"zb_win_audio_cap_destroy".as_ptr().cast::<u8>())
                    .is_null()
        }
    }

    pub fn mic_route_info() -> (String, String) {
        let Some(hmod) = load_live_h264_module() else {
            return ("none".to_owned(), String::new());
        };
        // SAFETY: Valid symbol lookup & bounded buffer call into zb_live_h264.dll.
        let p_fn = unsafe { GetProcAddress(hmod, c"zb_win_mic_probe_route".as_ptr().cast::<u8>()) };
        if p_fn.is_null() {
            return ("speaker".to_owned(), String::new());
        }
        let mut buf = [0u8; 256];
        // SAFETY: `p_fn` matches `MicProbeFn` ABI exported by zb_live_h264.dll.
        let n = unsafe {
            let f = std::mem::transmute::<*const c_void, MicProbeFn>(p_fn);
            f(buf.as_mut_ptr(), buf.len() as u32)
        };
        if n <= 0 {
            return ("speaker".to_owned(), String::new());
        }
        let s = std::str::from_utf8(&buf[..(n as usize).min(buf.len())]).unwrap_or("");
        parse_route_tag(s)
    }

    pub fn try_spawn_audio_capture(
        stop: Arc<std::sync::atomic::AtomicBool>,
        enabled: Arc<std::sync::atomic::AtomicBool>,
        tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    ) -> Option<std::thread::JoinHandle<()>> {
        let hmod = load_live_h264_module()?;
        // SAFETY: Dynamically look up WASAPI loopback capture exports from zb_live_h264.dll.
        let (create_fn, read_fn, destroy_fn) = unsafe {
            let p_c = GetProcAddress(hmod, c"zb_win_audio_cap_create".as_ptr().cast::<u8>());
            let p_r = GetProcAddress(hmod, c"zb_win_audio_cap_read".as_ptr().cast::<u8>());
            let p_d = GetProcAddress(hmod, c"zb_win_audio_cap_destroy".as_ptr().cast::<u8>());
            if p_c.is_null() || p_r.is_null() || p_d.is_null() {
                return None;
            }
            (
                std::mem::transmute::<*const c_void, AudioCapCreateFn>(p_c),
                std::mem::transmute::<*const c_void, AudioCapReadFn>(p_r),
                std::mem::transmute::<*const c_void, AudioCapDestroyFn>(p_d),
            )
        };
        std::thread::Builder::new()
            .name("zb-win-audio-cap".to_string())
            .spawn(move || {
                let mut cap: *mut c_void = std::ptr::null_mut();
                let mut pcm_buf = vec![0u8; 7680]; // up to 40ms @ 48kHz stereo PCM16
                let mut seq: u32 = 0;
                while !stop.load(std::sync::atomic::Ordering::Acquire) {
                    if !enabled.load(std::sync::atomic::Ordering::Acquire) {
                        if !cap.is_null() {
                            // SAFETY: Destroy active WASAPI loopback handle immediately when muted.
                            unsafe { destroy_fn(cap) };
                            cap = std::ptr::null_mut();
                        }
                        std::thread::sleep(Duration::from_millis(25));
                        continue;
                    }
                    if cap.is_null() {
                        // SAFETY: Create WASAPI loopback capture on demand when client requests audio.
                        cap = unsafe { create_fn() };
                        if cap.is_null() {
                            std::thread::sleep(Duration::from_millis(250));
                            continue;
                        }
                    }
                    // SAFETY: `cap` is valid and `pcm_buf` has `pcm_buf.len()` writable bytes.
                    let n = unsafe { read_fn(cap, pcm_buf.as_mut_ptr(), pcm_buf.len() as u32, 20) };
                    if n > 0 {
                        let len = (n as usize).min(pcm_buf.len());
                        seq = seq.wrapping_add(1);
                        let mut pkt = Vec::with_capacity(8 + len);
                        pkt.push(AUDIO_CODEC_PCM16);
                        pkt.push(2);  // stereo
                        pkt.push(48); // 48 kHz
                        pkt.push(0);
                        pkt.extend_from_slice(&seq.to_le_bytes());
                        pkt.extend_from_slice(&pcm_buf[..len]);
                        match tx.try_send(pkt) {
                            Ok(()) => {}
                            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {}
                            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => break,
                        }
                    } else if n < 0 {
                        // SAFETY: Recreate capture handle after transient audio error.
                        unsafe { destroy_fn(cap) };
                        cap = std::ptr::null_mut();
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
                if !cap.is_null() {
                    // SAFETY: Release WASAPI loopback handle before thread exit.
                    unsafe { destroy_fn(cap) };
                }
            })
            .ok()
    }

    pub fn try_spawn_mic_playback(
        stop: Arc<std::sync::atomic::AtomicBool>,
        enabled: Arc<std::sync::atomic::AtomicBool>,
        rx: std::sync::mpsc::Receiver<(u8, Vec<u8>)>,
        status_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    ) -> Option<std::thread::JoinHandle<()>> {
        let hmod = load_live_h264_module()?;
        // SAFETY: Dynamically look up WASAPI mic sink exports from zb_live_h264.dll.
        let (create_fn, write_fn, destroy_fn) = unsafe {
            let p_c = GetProcAddress(hmod, c"zb_win_mic_sink_create".as_ptr().cast::<u8>());
            let p_w = GetProcAddress(hmod, c"zb_win_mic_sink_write".as_ptr().cast::<u8>());
            let p_d = GetProcAddress(hmod, c"zb_win_mic_sink_destroy".as_ptr().cast::<u8>());
            if p_c.is_null() || p_w.is_null() || p_d.is_null() {
                return None;
            }
            (
                std::mem::transmute::<*const c_void, MicSinkCreateFn>(p_c),
                std::mem::transmute::<*const c_void, MicSinkWriteFn>(p_w),
                std::mem::transmute::<*const c_void, MicSinkDestroyFn>(p_d),
            )
        };
        std::thread::Builder::new()
            .name("zb-win-mic-sink".to_string())
            .spawn(move || {
                let mut sink: *mut c_void = std::ptr::null_mut();
                while !stop.load(std::sync::atomic::Ordering::Acquire) {
                    if !enabled.load(std::sync::atomic::Ordering::Acquire) {
                        if !sink.is_null() {
                            // SAFETY: Release WASAPI mic sink immediately when mic is muted.
                            unsafe { destroy_fn(sink) };
                            sink = std::ptr::null_mut();
                        }
                        match rx.recv_timeout(Duration::from_millis(30)) {
                            Ok(_) => {}
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                        continue;
                    }
                    if sink.is_null() {
                        let mut route_buf = [0u8; 256];
                        // SAFETY: Valid buffer passed to `zb_win_mic_sink_create`.
                        sink = unsafe { create_fn(route_buf.as_mut_ptr(), route_buf.len() as u32) };
                        if sink.is_null() {
                            std::thread::sleep(Duration::from_millis(200));
                            continue;
                        }
                        let raw_len = route_buf.iter().position(|&b| b == 0).unwrap_or(route_buf.len());
                        let (rkind, rdev) =
                            parse_route_tag(std::str::from_utf8(&route_buf[..raw_len]).unwrap_or(""));
                        let mic_active = rkind != "none";
                        let status_json = format!(
                            "{{\"hostOs\":\"{}\",\"audioSupported\":true,\"micRequested\":true,\"micActive\":{},\"micRoute\":\"{}\",\"micDevice\":\"{}\"}}",
                            HOST_OS_NAME,
                            mic_active,
                            rkind,
                            rdev.replace('\\', "\\\\").replace('"', "\\\"")
                        );
                        let mut pkt = Vec::with_capacity(8 + status_json.len());
                        pkt.extend_from_slice(&[AUDIO_FLAG_STATUS_JSON, 0, 48, 0, 0, 0, 0, 0]);
                        pkt.extend_from_slice(status_json.as_bytes());
                        let _ = status_tx.try_send(pkt);
                    }
                    match rx.recv_timeout(Duration::from_millis(30)) {
                        Ok((channels, pcm)) => {
                            if !pcm.is_empty() && !sink.is_null() {
                                // SAFETY: `sink` is valid and `pcm` is a valid byte slice.
                                let rc = unsafe {
                                    write_fn(sink, channels, pcm.as_ptr(), pcm.len() as u32)
                                };
                                if rc < 0 {
                                    // SAFETY: `sink` was returned by `create_fn` above and is non-null;
                                    // destroy it once and clear the pointer to avoid double-free.
                                    unsafe { destroy_fn(sink) };
                                    sink = std::ptr::null_mut();
                                }
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                if !sink.is_null() {
                    // SAFETY: Destroy WASAPI mic sink before thread exit.
                    unsafe { destroy_fn(sink) };
                }
            })
            .ok()
    }

    type EncCreateExFn = unsafe extern "C" fn(u32, u32, u32, u32, i32) -> *mut c_void;
    type EncGetRectFn = unsafe extern "C" fn(*mut c_void, *mut i32, *mut i32, *mut u32, *mut u32);
    type EncStepFn = unsafe extern "C" fn(*mut c_void, u32, i32, *mut u8, u32) -> i32;
    type EncSetBitrateFn = unsafe extern "C" fn(*mut c_void, u32);
    type EncPaceUsFn = unsafe extern "C" fn(i64);
    type EncDestroyFn = unsafe extern "C" fn(*mut c_void);

    fn quality_to_bitrate_bps(q: u32, w: u32, h: u32, fps: u32) -> u32 {
        let is_4k = w >= 3840 || h >= 2160;
        let is_ultra_fps = fps >= 200;
        let is_high_fps = fps >= 120;
        let base = if is_4k && is_high_fps {
            110_000_000u32
        } else if is_4k {
            68_000_000u32
        } else if is_ultra_fps {
            65_000_000u32
        } else if is_high_fps {
            50_000_000u32
        } else {
            32_000_000u32
        };
        let scale_pct = if q >= 90 {
            110u64
        } else if q >= 80 {
            90u64
        } else if q >= 65 {
            65u64
        } else {
            42u64
        };
        ((u64::from(base) * scale_pct) / 100).clamp(8_000_000, 120_000_000) as u32
    }

    struct WinH264Subscriber {
        stop: Arc<std::sync::atomic::AtomicBool>,
        target_w: Arc<std::sync::atomic::AtomicU32>,
        target_h: Arc<std::sync::atomic::AtomicU32>,
        target_fps: Arc<std::sync::atomic::AtomicU32>,
        target_q: Arc<std::sync::atomic::AtomicU32>,
        super_screen: Arc<std::sync::atomic::AtomicBool>,
        force_idr: Arc<std::sync::atomic::AtomicBool>,
        next_seq: Arc<std::sync::atomic::AtomicU64>,
        tx: tokio::sync::mpsc::Sender<(u64, u8, Vec<u8>)>,
        waiting_for_idr: bool,
        last_drop_idr: Instant,
        pending_deferred_idr: bool,
    }

    struct WinSharedH264Hub {
        subscribers: std::sync::Mutex<Vec<WinH264Subscriber>>,
        force_idr_global: std::sync::atomic::AtomicBool,
    }

    fn shared_h264_hub_slot() -> &'static std::sync::Mutex<Option<Arc<WinSharedH264Hub>>> {
        static HUB: std::sync::OnceLock<std::sync::Mutex<Option<Arc<WinSharedH264Hub>>>> =
            std::sync::OnceLock::new();
        HUB.get_or_init(|| std::sync::Mutex::new(None))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn try_spawn_h264_capture(
        stop: Arc<std::sync::atomic::AtomicBool>,
        target_w: Arc<std::sync::atomic::AtomicU32>,
        target_h: Arc<std::sync::atomic::AtomicU32>,
        target_fps: Arc<std::sync::atomic::AtomicU32>,
        target_q: Arc<std::sync::atomic::AtomicU32>,
        super_screen: Arc<std::sync::atomic::AtomicBool>,
        force_idr: Arc<std::sync::atomic::AtomicBool>,
        next_seq: Arc<std::sync::atomic::AtomicU64>,
        tx: tokio::sync::mpsc::Sender<(u64, u8, Vec<u8>)>,
    ) -> bool {
        let init_w = target_w.load(std::sync::atomic::Ordering::Relaxed);
        let init_h = target_h.load(std::sync::atomic::Ordering::Relaxed);
        let init_fps = target_fps.load(std::sync::atomic::Ordering::Relaxed).clamp(15, 240);
        let init_q = target_q.load(std::sync::atomic::Ordering::Relaxed);
        let init_br = quality_to_bitrate_bps(init_q, init_w, init_h, init_fps);
        let init_super = super_screen.load(std::sync::atomic::Ordering::Relaxed);

        let subscriber = WinH264Subscriber {
            stop,
            target_w,
            target_h,
            target_fps,
            target_q,
            super_screen,
            force_idr,
            next_seq,
            tx,
            waiting_for_idr: true,
            last_drop_idr: Instant::now()
                .checked_sub(Duration::from_secs(2))
                .unwrap_or_else(Instant::now),
            pending_deferred_idr: false,
        };

        // Fast path: if a single DXGI hardware H.264 encoder hub is already running for another
        // connected controller (e.g., Mac + Android phone simultaneously), attach to the shared
        // fan-out hub and request an immediate IDR so the second device never hits DXGI
        // `DuplicateOutput` `E_INVALIDARG` or falls back to JPEG black-screen!
        let mut hub_guard = match shared_h264_hub_slot().lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        if let Some(existing_hub) = hub_guard.as_ref() {
            if let Ok(mut subs) = existing_hub.subscribers.lock() {
                subs.push(subscriber);
                existing_hub
                    .force_idr_global
                    .store(true, std::sync::atomic::Ordering::Release);
                return true;
            }
        }

        // Dynamically load zb_live_h264.dll on demand (zero eager GPU DLL imports during standby).
        // SAFETY: Standard Win32 LoadLibraryA/GetProcAddress for our bundled DLL next to zb-agent.exe.
        let (create_ex_fn, get_rect_fn, step_fn, set_br_fn, pace_us_fn, destroy_fn) = unsafe {
            let hmod = LoadLibraryA(c"zb_live_h264.dll".as_ptr().cast::<u8>());
            if hmod.is_null() {
                return false;
            }
            let p_create = GetProcAddress(hmod, c"zb_win_h264_enc_create_ex".as_ptr().cast::<u8>());
            let p_rect = GetProcAddress(hmod, c"zb_win_h264_enc_get_capture_rect".as_ptr().cast::<u8>());
            let p_step = GetProcAddress(hmod, c"zb_win_h264_enc_step".as_ptr().cast::<u8>());
            let p_br = GetProcAddress(hmod, c"zb_win_h264_enc_set_bitrate".as_ptr().cast::<u8>());
            let p_pace = GetProcAddress(hmod, c"zb_win_h264_enc_pace_us".as_ptr().cast::<u8>());
            let p_destroy = GetProcAddress(hmod, c"zb_win_h264_enc_destroy".as_ptr().cast::<u8>());
            if p_create.is_null()
                || p_rect.is_null()
                || p_step.is_null()
                || p_br.is_null()
                || p_destroy.is_null()
            {
                return false;
            }
            let pace_opt: Option<EncPaceUsFn> = if p_pace.is_null() {
                None
            } else {
                Some(std::mem::transmute::<*const c_void, EncPaceUsFn>(p_pace))
            };
            (
                std::mem::transmute::<*const c_void, EncCreateExFn>(p_create),
                std::mem::transmute::<*const c_void, EncGetRectFn>(p_rect),
                std::mem::transmute::<*const c_void, EncStepFn>(p_step),
                std::mem::transmute::<*const c_void, EncSetBitrateFn>(p_br),
                pace_opt,
                std::mem::transmute::<*const c_void, EncDestroyFn>(p_destroy),
            )
        };

        // SAFETY: Valid function pointer from zb_live_h264.dll.
        let initial_enc = unsafe { create_ex_fn(init_w, init_h, init_fps, init_br, i32::from(init_super)) };
        if initial_enc.is_null() {
            return false;
        }
        let mut rx = 0i32;
        let mut ry = 0i32;
        let mut rw = 0u32;
        let mut rh = 0u32;
        // SAFETY: Query exact captured desktop monitor bounds for mouse coordinate mapping.
        unsafe {
            get_rect_fn(initial_enc, &mut rx, &mut ry, &mut rw, &mut rh);
        }
        CAP_ORIGIN_X.store(rx, std::sync::atomic::Ordering::Relaxed);
        CAP_ORIGIN_Y.store(ry, std::sync::atomic::Ordering::Relaxed);
        CAP_WIDTH.store(rw, std::sync::atomic::Ordering::Relaxed);
        CAP_HEIGHT.store(rh, std::sync::atomic::Ordering::Relaxed);
        let initial_enc_addr = initial_enc as usize;

        let hub = Arc::new(WinSharedH264Hub {
            subscribers: std::sync::Mutex::new(vec![subscriber]),
            force_idr_global: std::sync::atomic::AtomicBool::new(true),
        });
        *hub_guard = Some(Arc::clone(&hub));
        drop(hub_guard);

        let hub_for_thread = Arc::clone(&hub);
        let spawned = std::thread::Builder::new()
            .name("zb-win-dxgi-h264".to_string())
            .spawn(move || {
                let hub = hub_for_thread;
                let mut enc = initial_enc_addr as *mut c_void;
                let mut cur_w = init_w;
                let mut cur_h = init_h;
                let mut cur_fps = init_fps;
                let mut cur_br = init_br;
                let mut cur_super = init_super;
                let mut out_buf = vec![0u8; 4 * 1024 * 1024];
                let pace_epoch = Instant::now();
                let mut next_deadline_ns: u64 = 0;
                let mut fps_rem_acc: u64 = 0;

                // Zero-allocation Annex-B scanner checking for IDR slice (NAL type 5) or SPS (7).
                let is_annexb_idr = |buf: &[u8]| -> bool {
                    let mut i = 0usize;
                    while i + 4 <= buf.len() {
                        if buf[i] == 0 && buf[i + 1] == 0 {
                            let nal_idx = if buf[i + 2] == 1 {
                                i + 3
                            } else if i + 4 < buf.len() && buf[i + 2] == 0 && buf[i + 3] == 1 {
                                i + 4
                            } else {
                                i += 1;
                                continue;
                            };
                            if nal_idx < buf.len() {
                                let nal_type = buf[nal_idx] & 0x1F;
                                if nal_type == 5 || nal_type == 7 {
                                    return true;
                                }
                                i = nal_idx + 1;
                                continue;
                            }
                        }
                        i += 1;
                    }
                    false
                };

                loop {
                    let frame_start = Instant::now();

                    // 1. Prune closed subscribers and aggregate active stream targets across all clients.
                    let (want_w, want_h, want_fps, want_q, want_super, mut need_idr) = {
                        let mut subs = match hub.subscribers.lock() {
                            Ok(g) => g,
                            Err(e) => e.into_inner(),
                        };
                        subs.retain(|s| {
                            !s.stop.load(std::sync::atomic::Ordering::Relaxed) && !s.tx.is_closed()
                        });
                        if subs.is_empty() {
                            drop(subs);
                            // Atomically detach hub only if still empty to avoid racing a new joiner.
                            let mut slot = match shared_h264_hub_slot().lock() {
                                Ok(g) => g,
                                Err(e) => e.into_inner(),
                            };
                            let still_empty = hub
                                .subscribers
                                .lock()
                                .map(|g| g.is_empty())
                                .unwrap_or(true);
                            if still_empty {
                                // Destroy the DXGI encoder WHILE still holding `slot` so a
                                // rapidly reconnecting client cannot race `create_ex_fn` against
                                // an unreleased `IDXGIOutputDuplication` handle!
                                CAP_ORIGIN_X.store(0, std::sync::atomic::Ordering::Relaxed);
                                CAP_ORIGIN_Y.store(0, std::sync::atomic::Ordering::Relaxed);
                                CAP_WIDTH.store(0, std::sync::atomic::Ordering::Relaxed);
                                CAP_HEIGHT.store(0, std::sync::atomic::Ordering::Relaxed);
                                // SAFETY: Free native DXGI/MF encoder before releasing hub slot.
                                unsafe {
                                    if !enc.is_null() {
                                        destroy_fn(enc);
                                        enc = std::ptr::null_mut();
                                    }
                                }
                                if let Some(cur_hub) = slot.as_ref() {
                                    if Arc::ptr_eq(cur_hub, &hub) {
                                        *slot = None;
                                    }
                                }
                                break;
                            }
                            continue;
                        }
                        let mut max_w = 0u32;
                        let mut max_h = 0u32;
                        let mut max_fps = 15u32;
                        let mut max_q = 35u32;
                        let mut any_super = false;
                        let mut any_idr = hub
                            .force_idr_global
                            .swap(false, std::sync::atomic::Ordering::AcqRel);
                        for s in subs.iter_mut() {
                            let sw = s.target_w.load(std::sync::atomic::Ordering::Relaxed);
                            let sh = s.target_h.load(std::sync::atomic::Ordering::Relaxed);
                            let sfps = s
                                .target_fps
                                .load(std::sync::atomic::Ordering::Relaxed)
                                .clamp(15, 240);
                            let sq = s.target_q.load(std::sync::atomic::Ordering::Relaxed);
                            if sw > max_w || (sw == max_w && sh > max_h) {
                                max_w = sw;
                                max_h = sh;
                            }
                            if sfps > max_fps {
                                max_fps = sfps;
                            }
                            if sq > max_q {
                                max_q = sq;
                            }
                            if s.super_screen.load(std::sync::atomic::Ordering::Relaxed) {
                                any_super = true;
                            }
                            if s.force_idr.swap(false, std::sync::atomic::Ordering::AcqRel) {
                                any_idr = true;
                            }
                            if s.pending_deferred_idr
                                && s.last_drop_idr.elapsed() >= Duration::from_secs(1)
                            {
                                s.pending_deferred_idr = false;
                                s.last_drop_idr = Instant::now();
                                any_idr = true;
                            }
                        }
                        (max_w, max_h, max_fps, max_q, any_super, any_idr)
                    };

                    let want_br = quality_to_bitrate_bps(want_q, want_w, want_h, want_fps);

                    if want_w != cur_w
                        || want_h != cur_h
                        || want_fps != cur_fps
                        || want_super != cur_super
                    {
                        // SAFETY: Rebuild encoder & Super Screen cleanly on resolution/FPS/VDD change.
                        unsafe {
                            if !enc.is_null() {
                                destroy_fn(enc);
                            }
                            enc = create_ex_fn(
                                want_w,
                                want_h,
                                want_fps,
                                want_br,
                                i32::from(want_super),
                            );
                        }
                        if enc.is_null() {
                            break;
                        }
                        let mut nx = 0i32;
                        let mut ny = 0i32;
                        let mut nw = 0u32;
                        let mut nh = 0u32;
                        // SAFETY: Refresh capture bounds after Super Screen switch.
                        unsafe {
                            get_rect_fn(enc, &mut nx, &mut ny, &mut nw, &mut nh);
                        }
                        CAP_ORIGIN_X.store(nx, std::sync::atomic::Ordering::Relaxed);
                        CAP_ORIGIN_Y.store(ny, std::sync::atomic::Ordering::Relaxed);
                        CAP_WIDTH.store(nw, std::sync::atomic::Ordering::Relaxed);
                        CAP_HEIGHT.store(nh, std::sync::atomic::Ordering::Relaxed);

                        cur_w = want_w;
                        cur_h = want_h;
                        cur_fps = want_fps;
                        cur_br = want_br;
                        cur_super = want_super;
                        if let Ok(mut subs) = hub.subscribers.lock() {
                            for s in subs.iter_mut() {
                                s.waiting_for_idr = true;
                            }
                        }
                        hub.force_idr_global
                            .store(true, std::sync::atomic::Ordering::Release);
                        need_idr = true;
                    } else if want_br != cur_br {
                        // SAFETY: Live bitrate adjustment on active encoder handle.
                        unsafe {
                            set_br_fn(enc, want_br);
                        }
                        cur_br = want_br;
                    }

                    let timeout_ms = (1000 / cur_fps).clamp(2, 33);
                    // SAFETY: `enc` is non-null and `out_buf` has `out_buf.len()` writable bytes.
                    let n = unsafe {
                        step_fn(
                            enc,
                            timeout_ms,
                            if need_idr { 1 } else { 0 },
                            out_buf.as_mut_ptr(),
                            out_buf.len() as u32,
                        )
                    };
                    if n > 0 {
                        let frame_slice = &out_buf[..n as usize];
                        let frame_is_idr = is_annexb_idr(frame_slice);
                        if need_idr && !frame_is_idr {
                            hub.force_idr_global
                                .store(true, std::sync::atomic::Ordering::Release);
                        }
                        if let Ok(mut subs) = hub.subscribers.lock() {
                            for s in subs.iter_mut() {
                                if s.stop.load(std::sync::atomic::Ordering::Relaxed) {
                                    continue;
                                }
                                if s.waiting_for_idr && !frame_is_idr {
                                    if !s.pending_deferred_idr
                                        && s.last_drop_idr.elapsed() >= Duration::from_secs(1)
                                    {
                                        s.last_drop_idr = Instant::now();
                                        hub.force_idr_global
                                            .store(true, std::sync::atomic::Ordering::Release);
                                    }
                                    continue;
                                }
                                let seq = s
                                    .next_seq
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                    + 1;
                                match s.tx.try_send((seq, FRAME_TYPE_H264, frame_slice.to_vec())) {
                                    Ok(()) => {
                                        if frame_is_idr {
                                            s.waiting_for_idr = false;
                                            s.pending_deferred_idr = false;
                                        }
                                    }
                                    Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                                        s.waiting_for_idr = true;
                                        if s.last_drop_idr.elapsed() >= Duration::from_secs(1) {
                                            s.last_drop_idr = Instant::now();
                                            s.pending_deferred_idr = false;
                                            hub.force_idr_global
                                                .store(true, std::sync::atomic::Ordering::Release);
                                        } else {
                                            s.pending_deferred_idr = true;
                                        }
                                    }
                                    Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                                        s.stop.store(true, std::sync::atomic::Ordering::Relaxed);
                                    }
                                }
                            }
                        }
                        // Exact Bresenham nanosecond cadence anchored to a monotonic schedule.
                        let fps64 = u64::from(cur_fps.max(15));
                        let base_ns = 1_000_000_000u64 / fps64;
                        let rem_ns = 1_000_000_000u64 % fps64;
                        fps_rem_acc = fps_rem_acc.saturating_add(rem_ns);
                        let extra_ns = if fps_rem_acc >= fps64 {
                            fps_rem_acc -= fps64;
                            1u64
                        } else {
                            0u64
                        };
                        let step_ns = base_ns + extra_ns;
                        let now_ns = pace_epoch.elapsed().as_nanos() as u64;
                        if next_deadline_ns == 0
                            || now_ns > next_deadline_ns.saturating_add(step_ns * 2)
                        {
                            next_deadline_ns = now_ns.saturating_add(step_ns);
                        } else {
                            next_deadline_ns = next_deadline_ns.saturating_add(step_ns);
                        }
                        if next_deadline_ns > now_ns {
                            let rem_us = ((next_deadline_ns - now_ns) / 1_000).min(50_000) as i64;
                            if rem_us >= 200 {
                                if let Some(pace_fn) = pace_us_fn {
                                    // SAFETY: High-resolution waitable timer avoids Win11 15.6ms Sleep stall.
                                    unsafe {
                                        pace_fn(rem_us);
                                    }
                                } else {
                                    std::thread::sleep(Duration::from_micros(rem_us as u64));
                                }
                            }
                        }
                    } else {
                        if need_idr {
                            hub.force_idr_global
                                .store(true, std::sync::atomic::Ordering::Release);
                        }
                        if n < 0 {
                            std::thread::sleep(Duration::from_millis(10));
                        } else if frame_start.elapsed() < Duration::from_millis(1) {
                            if let Some(pace_fn) = pace_us_fn {
                                // SAFETY: High-resolution 1ms waitable timer sleep (no busy-spin).
                                unsafe {
                                    pace_fn(1000);
                                }
                            } else {
                                std::thread::sleep(Duration::from_millis(1));
                            }
                        }
                    }
                }

                // Fallback cleanup if the loop exited due to encoder rebuild failure:
                // destroy DXGI handle before clearing hub slot so reconnects never race.
                let mut slot = match shared_h264_hub_slot().lock() {
                    Ok(g) => g,
                    Err(e) => e.into_inner(),
                };
                CAP_ORIGIN_X.store(0, std::sync::atomic::Ordering::Relaxed);
                CAP_ORIGIN_Y.store(0, std::sync::atomic::Ordering::Relaxed);
                CAP_WIDTH.store(0, std::sync::atomic::Ordering::Relaxed);
                CAP_HEIGHT.store(0, std::sync::atomic::Ordering::Relaxed);
                // SAFETY: Free native DXGI/MF encoder and restore physical display before thread exit.
                unsafe {
                    if !enc.is_null() {
                        destroy_fn(enc);
                    }
                }
                if let Some(cur_hub) = slot.as_ref() {
                    if Arc::ptr_eq(cur_hub, &hub) {
                        *slot = None;
                    }
                }
                drop(slot);
            })
            .is_ok();

        if !spawned {
            if let Ok(mut slot) = shared_h264_hub_slot().lock() {
                if let Some(cur_hub) = slot.as_ref() {
                    if Arc::ptr_eq(cur_hub, &hub) {
                        *slot = None;
                    }
                }
            }
            // SAFETY: Clean up native encoder handle if spawning the hub thread failed.
            unsafe {
                destroy_fn(initial_enc_addr as *mut c_void);
            }
            return false;
        }
        true
    }

    /// Triggers Windows `SendSAS(FALSE)` (`Ctrl+Alt+Del`) directly when running privileged, or
    /// delegates over the local 16B binary IPC pipe `\\.\pipe\zerobound-svc-v1` to Session 0
    /// `ZeroBoundService` (`zb-service.exe`).
    pub fn trigger_send_sas() {
        use crate::contract::{DesktopKind, SessionDesktopBridge};
        let bridge = crate::imp::desktop_bridge::HostDesktopBridge::new();
        if bridge.send_sas_cad().is_ok() {
            return;
        }
        // Fallback: delegate to Session 0 `zb-service` via binary `SecureDesktopEvt` IPC frame.
        use std::io::Write;
        let payload = crate::imp::ipc_server::encode_secure_desktop_evt(
            &crate::imp::ipc_server::SecureDesktopEvtMsg {
                desktop_kind: DesktopKind::WinlogonLock,
                net_path_tier: zb_proto::NetPathType::LanDirect,
                flags: crate::imp::ipc_server::SECURE_DESKTOP_FLAG_SEND_SAS,
            },
        );
        if let Ok(frame) = crate::imp::ipc_server::build_ipc_frame(
            zb_proto::IpcMsgType::SecureDesktopEvt,
            1,
            0,
            &payload,
        ) {
            if let Ok(mut pipe) = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(zb_proto::WIN_SVC_PIPE_NAME)
            {
                let _ = pipe.write_all(&frame);
                let _ = pipe.flush();
            }
        }
    }

    type PrivacyApplyFn =
        unsafe extern "C" fn(u8, u8, u8, *const u8, *const u8) -> i32;
    type PrivacyDisableFn = unsafe extern "C" fn() -> i32;
    type PrivacyHeartbeatFn = unsafe extern "C" fn();
    type PrivacyIsActiveFn = unsafe extern "C" fn() -> i32;
    type PrivacyRecoverBackupFn = unsafe extern "C" fn() -> i32;

    pub fn privacy_apply(
        mode: zb_proto::PrivacyMode,
        style: zb_proto::PrivacyScreensaverStyle,
        block_local_input: bool,
        image_path: Option<&str>,
        caption: &str,
    ) -> bool {
        let Some(hmod) = load_live_h264_module() else {
            return false;
        };
        let img_c = image_path
            .and_then(|s| std::ffi::CString::new(s).ok());
        let cap_c = std::ffi::CString::new(caption).ok();
        // SAFETY: Valid dynamic symbol lookup and null-terminated UTF-8 pointers into zb_live_h264.dll.
        unsafe {
            let p_fn = GetProcAddress(hmod, c"zb_win_live_privacy_apply".as_ptr().cast::<u8>());
            if p_fn.is_null() {
                return false;
            }
            let f = std::mem::transmute::<*const c_void, PrivacyApplyFn>(p_fn);
            let img_ptr = img_c
                .as_ref()
                .map_or(std::ptr::null(), |c| c.as_ptr().cast::<u8>());
            let cap_ptr = cap_c
                .as_ref()
                .map_or(std::ptr::null(), |c| c.as_ptr().cast::<u8>());
            f(
                mode as u8,
                style as u8,
                u8::from(block_local_input),
                img_ptr,
                cap_ptr,
            ) == 0
        }
    }

    pub fn privacy_disable() {
        let Some(hmod) = load_live_h264_module() else {
            return;
        };
        // SAFETY: Valid dynamic symbol lookup into zb_live_h264.dll.
        unsafe {
            let p_fn = GetProcAddress(hmod, c"zb_win_live_privacy_disable".as_ptr().cast::<u8>());
            if !p_fn.is_null() {
                let f = std::mem::transmute::<*const c_void, PrivacyDisableFn>(p_fn);
                let _ = f();
            }
        }
    }

    pub fn privacy_heartbeat() {
        let Some(hmod) = load_live_h264_module() else {
            return;
        };
        // SAFETY: Valid dynamic symbol lookup into zb_live_h264.dll.
        unsafe {
            let p_fn =
                GetProcAddress(hmod, c"zb_win_live_privacy_heartbeat".as_ptr().cast::<u8>());
            if !p_fn.is_null() {
                let f = std::mem::transmute::<*const c_void, PrivacyHeartbeatFn>(p_fn);
                f();
            }
        }
    }

    pub fn privacy_is_active() -> bool {
        let Some(hmod) = load_live_h264_module() else {
            return false;
        };
        // SAFETY: Valid dynamic symbol lookup into zb_live_h264.dll.
        unsafe {
            let p_fn =
                GetProcAddress(hmod, c"zb_win_live_privacy_is_active".as_ptr().cast::<u8>());
            if p_fn.is_null() {
                return false;
            }
            let f = std::mem::transmute::<*const c_void, PrivacyIsActiveFn>(p_fn);
            f() != 0
        }
    }

    pub fn privacy_recover_crash_backup() {
        let Some(hmod) = load_live_h264_module() else {
            return;
        };
        // SAFETY: Valid dynamic symbol lookup into zb_live_h264.dll.
        unsafe {
            let p_fn =
                GetProcAddress(hmod, c"zb_win_live_privacy_recover_backup".as_ptr().cast::<u8>());
            if !p_fn.is_null() {
                let f = std::mem::transmute::<*const c_void, PrivacyRecoverBackupFn>(p_fn);
                let _ = f();
            }
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod platform {
    use super::*;

    pub fn screen_dimensions() -> (u32, u32) {
        (1920, 1080)
    }
    pub fn capture_screen_frame(_max_width: u32, _quality_pct: u32) -> Option<Vec<u8>> {
        None
    }
    pub fn inject_input(_kind: u8, _a: i32, _b: i32, _scr_w: u32, _scr_h: u32) {}
    pub fn release_held_inputs() {}
    #[allow(clippy::too_many_arguments)]
    pub fn try_spawn_h264_capture(
        _stop: Arc<std::sync::atomic::AtomicBool>,
        _target_w: Arc<std::sync::atomic::AtomicU32>,
        _target_h: Arc<std::sync::atomic::AtomicU32>,
        _target_fps: Arc<std::sync::atomic::AtomicU32>,
        _target_q: Arc<std::sync::atomic::AtomicU32>,
        _super_screen: Arc<std::sync::atomic::AtomicBool>,
        _force_idr: Arc<std::sync::atomic::AtomicBool>,
        _next_seq: Arc<std::sync::atomic::AtomicU64>,
        _tx: tokio::sync::mpsc::Sender<(u64, u8, Vec<u8>)>,
    ) -> bool {
        false
    }

    pub fn active_drop_directory() -> Option<std::path::PathBuf> {
        None
    }

    pub fn selected_shell_files() -> Vec<std::path::PathBuf> {
        Vec::new()
    }

    pub fn clipboard_supported() -> bool {
        false
    }

    pub fn clipboard_seq() -> u32 {
        0
    }

    pub fn clipboard_read_into(_buf: &mut Vec<u8>) -> Option<(u8, usize)> {
        None
    }

    pub fn clipboard_write(_kind: u8, _data: &[u8]) -> bool {
        false
    }

    pub fn audio_supported() -> bool {
        false
    }

    pub fn mic_route_info() -> (String, String) {
        ("none".to_owned(), String::new())
    }

    pub fn try_spawn_audio_capture(
        _stop: Arc<std::sync::atomic::AtomicBool>,
        _enabled: Arc<std::sync::atomic::AtomicBool>,
        _tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    ) -> Option<std::thread::JoinHandle<()>> {
        None
    }

    pub fn try_spawn_mic_playback(
        _stop: Arc<std::sync::atomic::AtomicBool>,
        _enabled: Arc<std::sync::atomic::AtomicBool>,
        _rx: std::sync::mpsc::Receiver<(u8, Vec<u8>)>,
        _status_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    ) -> Option<std::thread::JoinHandle<()>> {
        None
    }

    pub fn trigger_send_sas() {}

    pub fn privacy_apply(
        _mode: zb_proto::PrivacyMode,
        _style: zb_proto::PrivacyScreensaverStyle,
        _block_local_input: bool,
        _image_path: Option<&str>,
        _caption: &str,
    ) -> bool {
        false
    }

    pub fn privacy_disable() {}

    pub fn privacy_heartbeat() {}

    pub fn privacy_is_active() -> bool {
        false
    }

    pub fn privacy_recover_crash_backup() {}
}

#[cfg(test)]
mod file_transfer_tests {
    use super::*;

    #[test]
    fn sanitize_transfer_filename_blocks_traversal_and_reserved_names() {
        assert_eq!(
            sanitize_transfer_filename("report_2026.pdf").as_deref(),
            Some("report_2026.pdf")
        );
        assert_eq!(
            sanitize_transfer_filename("截图:01?.png").as_deref(),
            Some("截图_01_.png")
        );
        assert_eq!(
            sanitize_transfer_filename("CON.txt").as_deref(),
            Some("_CON.txt")
        );
        assert_eq!(
            sanitize_transfer_filename("nul").as_deref(),
            Some("_nul")
        );
        // Must strictly block traversal and absolute/drive paths
        assert!(sanitize_transfer_filename("../evil.exe").is_none());
        assert!(sanitize_transfer_filename("..\\evil.exe").is_none());
        assert!(sanitize_transfer_filename("sub/file.txt").is_none());
        assert!(sanitize_transfer_filename("/etc/passwd").is_none());
        assert!(sanitize_transfer_filename("C:\\Windows\\system32\\cmd.exe").is_none());
        assert!(sanitize_transfer_filename("..").is_none());
        assert!(sanitize_transfer_filename(".").is_none());
        assert!(sanitize_transfer_filename("   ").is_none());
    }

    #[test]
    fn sanitize_transfer_relpath_supports_nested_folders_and_blocks_traversal() {
        assert_eq!(
            sanitize_transfer_relpath("ProjectA/sub/report:1.pdf"),
            Some(vec![
                "ProjectA".to_owned(),
                "sub".to_owned(),
                "report_1.pdf".to_owned(),
            ])
        );
        assert_eq!(
            sanitize_transfer_relpath("ProjectA\\CON\\readme.txt"),
            Some(vec![
                "ProjectA".to_owned(),
                "_CON".to_owned(),
                "readme.txt".to_owned(),
            ])
        );
        // Must strictly reject traversal, empty segments, absolute/drive paths, & excessive depth
        assert!(sanitize_transfer_relpath("ProjectA/../evil.txt").is_none());
        assert!(sanitize_transfer_relpath("ProjectA/./evil.txt").is_none());
        assert!(sanitize_transfer_relpath("ProjectA//evil.txt").is_none());
        assert!(sanitize_transfer_relpath("/etc/passwd").is_none());
        assert!(sanitize_transfer_relpath("\\Windows\\win.ini").is_none());
        assert!(sanitize_transfer_relpath("D:\\AI Agent\\a.txt").is_none());
        let too_deep = (0..17).map(|i| format!("d{i}")).collect::<Vec<_>>().join("/");
        assert!(sanitize_transfer_relpath(&too_deep).is_none());
    }

    #[test]
    fn hid_numpad_and_extended_key_mappings_cover_win_and_mac() {
        // Numpad 0..9 + Decimal + Operators + Numpad Enter + NumLock on Windows
        assert_eq!(hid_to_win_vk_pure(0x62), (0x60, false)); // KP0 -> VK_NUMPAD0
        for d in 1u16..=9 {
            assert_eq!(hid_to_win_vk_pure(0x58 + d), (0x60 + d, false));
        }
        assert_eq!(hid_to_win_vk_pure(0x63), (0x6E, false)); // KP . -> VK_DECIMAL
        assert_eq!(hid_to_win_vk_pure(0x54), (0x6F, true));  // KP / -> VK_DIVIDE (extended)
        assert_eq!(hid_to_win_vk_pure(0x55), (0x6A, false)); // KP * -> VK_MULTIPLY
        assert_eq!(hid_to_win_vk_pure(0x56), (0x6D, false)); // KP - -> VK_SUBTRACT
        assert_eq!(hid_to_win_vk_pure(0x57), (0x6B, false)); // KP + -> VK_ADD
        assert_eq!(hid_to_win_vk_pure(0x58), (0x0D, true));  // KP Enter -> VK_RETURN + EXTENDED
        assert_eq!(hid_to_win_vk_pure(0x53), (0x90, true));  // NumLock
        // F1..F12 + Navigation
        assert_eq!(hid_to_win_vk_pure(0x3A), (0x70, false));
        assert_eq!(hid_to_win_vk_pure(0x45), (0x7B, false));
        assert_eq!(hid_to_win_vk_pure(0x49), (0x2D, true));  // Insert
        assert_eq!(hid_to_win_vk_pure(0x4A), (0x24, true));  // Home
        assert_eq!(hid_to_win_vk_pure(0x4E), (0x22, true));  // PageDown
        // Numpad + F1..F12 on macOS
        assert_eq!(hid_to_mac_keycode_pure(0x62), Some(0x52)); // KP0
        assert_eq!(hid_to_mac_keycode_pure(0x59), Some(0x53)); // KP1
        assert_eq!(hid_to_mac_keycode_pure(0x61), Some(0x5C)); // KP9
        assert_eq!(hid_to_mac_keycode_pure(0x63), Some(0x41)); // KP.
        assert_eq!(hid_to_mac_keycode_pure(0x58), Some(0x4C)); // KP Enter
        assert_eq!(hid_to_mac_keycode_pure(0x53), Some(0x47)); // Clear / NumLock
        assert_eq!(hid_to_mac_keycode_pure(0x3A), Some(0x7A)); // F1
        assert_eq!(hid_to_mac_keycode_pure(0x45), Some(0x6F)); // F12
        // Clipboard anti-loop FNV-1a distinguishes text vs PNG payloads
        assert_ne!(fnv1a_64_clip(CLIP_KIND_TEXT, b"hello"), fnv1a_64_clip(CLIP_KIND_PNG, b"hello"));
        assert_eq!(fnv1a_64_clip(CLIP_KIND_TEXT, b"abc"), fnv1a_64_clip(CLIP_KIND_TEXT, b"abc"));
    }

    #[test]
    fn win_virtual_desk_abs_mapping_hits_exact_pixel_on_all_monitors_and_resolutions() {
        // Primary single monitor (1920x1080, 2560x1440, 3840x2160)
        for &(w, h) in &[(1920u32, 1080u32), (2560, 1440), (3840, 2160)] {
            for px_expected in [0i32, 1, 2, 17, 500, (w as i32) / 2, w as i32 - 2, w as i32 - 1] {
                let ax = ((px_expected as i64 * 65535 + (w as i64 - 1) / 2) / (w as i64 - 1)) as i32;
                let (px, _py, abs_dx, _abs_dy) =
                    map_win_abs_to_virtual_desk_pure(ax, 32768, 0, 0, w, h, 0, 0, w as i32, h as i32);
                assert_eq!(px, px_expected);
                // Verify BOTH Win32 floor(dx * vw / 65536) AND MulDiv(dx, vw, 65536) land on exact px!
                let floor_landed = (abs_dx as i64 * w as i64) / 65536;
                let round_landed = (abs_dx as i64 * w as i64 + 32768) / 65536;
                assert_eq!(floor_landed, px as i64, "floor mismatch w={w} px={px} dx={abs_dx}");
                assert_eq!(round_landed, px as i64, "round mismatch w={w} px={px} dx={abs_dx}");
            }
        }
        // Multi-monitor & Super Screen with negative left monitor (-1920..4480 => vw=6400)
        let (px, py, abs_dx, abs_dy) = map_win_abs_to_virtual_desk_pure(
            65535, 65535, 1920, 0, 2560, 1440, -1920, 0, 6400, 1440,
        );
        assert_eq!((px, py), (1920 + 2559, 1439));
        let landed_x = -1920 + (abs_dx as i64 * 6400) / 65536;
        let landed_y = (abs_dy as i64 * 1440) / 65536;
        assert_eq!((landed_x, landed_y), (1920 + 2559, 1439));
    }

    #[test]
    fn win_cursor_health_tracker_never_races_and_escalates_on_silent_drop() {
        let mut t = WinCursorHealthTracker::new();
        assert_eq!(t.tier(), WinMouseMoveTier::SendInputPrimary);

        // 1. Healthy RIT move: checked within 2ms (before 14ms settle) must NOT escalate
        let (tier, reattach) = t.evaluate_before_input(Some((100, 100)), 1_000, false);
        assert_eq!((tier, reattach), (WinMouseMoveTier::SendInputPrimary, false));
        t.record_send_result(true, Some((100, 100)), (300, 300), 1_000);
        let (tier, reattach) = t.evaluate_before_input(Some((100, 100)), 3_000, true);
        assert_eq!((tier, reattach), (WinMouseMoveTier::SendInputPrimary, false));
        // After 15ms, cursor landed at target -> stays on Tier 0!
        let (tier, reattach) = t.evaluate_before_input(Some((300, 300)), 16_000, true);
        assert_eq!((tier, reattach), (WinMouseMoveTier::SendInputPrimary, false));

        // 2. Silent drop (SendInput returned >0, cursor frozen after 14ms x2) -> escalates 0->1->2->3
        for expected in [
            WinMouseMoveTier::SendInputAltFlag,
            WinMouseMoveTier::SendInputRelative,
            WinMouseMoveTier::SetCursorPosFallback,
        ] {
            let base = 100_000 + (expected as u64) * 100_000;
            t.record_send_result(true, Some((100, 100)), (400, 400), base);
            let (_, r1) = t.evaluate_before_input(Some((100, 100)), base + 15_000, false);
            assert!(!r1);
            t.record_send_result(true, Some((100, 100)), (450, 450), base + 15_000);
            let (next_tier, r2) = t.evaluate_before_input(Some((100, 100)), base + 30_000, false);
            assert_eq!(next_tier, expected);
            assert!(r2);
        }

        // 3. After 4s idle (no buttons down), probes Tier 0 again so transient UIPI self-heals!
        let (healed_tier, _) = t.evaluate_before_input(Some((450, 450)), 5_000_000, false);
        assert_eq!(healed_tier, WinMouseMoveTier::SendInputPrimary);
    }

    #[test]
    fn win_desktop_name_default_distinguishes_default_and_winlogon() {
        let def: Vec<u16> = "Default\0".encode_utf16().collect();
        let def_lower: Vec<u16> = "default".encode_utf16().collect();
        let winlogon: Vec<u16> = "Winlogon\0".encode_utf16().collect();
        let screensaver: Vec<u16> = "Screen-saver\0".encode_utf16().collect();
        assert!(is_win_desktop_name_default(&def));
        assert!(is_win_desktop_name_default(&def_lower));
        assert!(!is_win_desktop_name_default(&winlogon));
        assert!(!is_win_desktop_name_default(&screensaver));
        assert!(!is_win_desktop_name_default(&[]));
    }

    #[test]
    fn unicode_scalar_utf16_encoding_handles_cjk_punctuation_and_emoji() {
        // BMP Chinese character '你' (U+4F60)
        assert_eq!(
            encode_unicode_scalar_utf16_pure('你' as u32),
            Some(([0x4F60, 0], 1))
        );
        // Full-width Chinese punctuation '，' (U+FF0C)
        assert_eq!(
            encode_unicode_scalar_utf16_pure('，' as u32),
            Some(([0xFF0C, 0], 1))
        );
        // Supplementary plane emoji '😀' (U+1F600 -> surrogate pair D83D DE00)
        assert_eq!(
            encode_unicode_scalar_utf16_pure('😀' as u32),
            Some(([0xD83D, 0xDE00], 2))
        );
        // Reject NUL, lone surrogates, and out-of-range scalars
        assert_eq!(encode_unicode_scalar_utf16_pure(0), None);
        assert_eq!(encode_unicode_scalar_utf16_pure(0xD800), None);
        assert_eq!(encode_unicode_scalar_utf16_pure(0x11_0000), None);
    }
}
