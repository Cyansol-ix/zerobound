//! Panic-safe C ABI (`#[cfg(feature = "c-abi")]`) for native Swift/Objective-C/C++/JNI/Dart FFI.
//!
//! Zero-copy guarantees:
//! - `zb_ffi_attach_native_window` / `zb_attach_surface` directly bind raw native surface handles
//!   (`HWND` / `IDCompositionVisual*` / `CAMetalLayer*` / `ANativeWindow*`) atomically.
//! - `zb_push_input_packet` translates a flat `#[repr(C)] ZbCInputPacket` and pushes it directly
//!   into the session's lock-free SPSC ring buffer with ZERO dynamic heap allocation.
//! - Every `extern "C"` entry point validates pointers against null and catches Rust panics via
//!   `std::panic::catch_unwind` to guarantee UB-free FFI boundaries.

use std::ffi::{CStr, CString, c_char, c_void};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;

use crate::contract::{ClientRuntimeBridge, FfiError, ZbInputEvent, ZbSessionMetrics};
use crate::imp::session::ZbClientRuntime;
use zb_input::{KeyboardInputTranslator, ModifierMappingProfile, RemapDirection};

/// C ABI return status codes.
pub const ZB_FFI_OK: i32 = 0;
pub const ZB_FFI_ERR_NULL_PTR: i32 = -1;
pub const ZB_FFI_ERR_SESSION_NOT_FOUND: i32 = -2;
pub const ZB_FFI_ERR_INVALID_SURFACE: i32 = -3;
pub const ZB_FFI_ERR_INPUT_QUEUE_FULL: i32 = -4;
pub const ZB_FFI_ERR_INVALID_ARG: i32 = -5;
pub const ZB_FFI_ERR_CONNECT_FAILED: i32 = -6;
pub const ZB_FFI_ERR_PANIC: i32 = -99;

/// Discriminant values for `ZbCInputPacket::kind`.
pub const ZB_C_INPUT_MOUSE_ABS: u8 = 1;
pub const ZB_C_INPUT_MOUSE_REL: u8 = 2;
pub const ZB_C_INPUT_MOUSE_BUTTON: u8 = 3;
pub const ZB_C_INPUT_MOUSE_WHEEL: u8 = 4;
pub const ZB_C_INPUT_KEY: u8 = 5;
pub const ZB_C_INPUT_GAMEPAD: u8 = 6;

/// Opaque C ABI handle wrapping an `Arc<ZbClientRuntime>`.
pub struct ZbFfiRuntimeHandle {
    runtime: Arc<ZbClientRuntime>,
}

impl ZbFfiRuntimeHandle {
    /// Allocates a heap-owned opaque C handle wrapping an existing `Arc<ZbClientRuntime>`.
    ///
    /// Caller must later release the returned pointer using `zb_ffi_runtime_destroy`.
    pub fn from_arc(runtime: Arc<ZbClientRuntime>) -> *mut Self {
        Box::into_raw(Box::new(Self { runtime }))
    }

    /// Returns a shared reference to the underlying `ZbClientRuntime`.
    #[inline]
    pub fn runtime(&self) -> &Arc<ZbClientRuntime> {
        &self.runtime
    }
}

/// Flat `#[repr(C)]` input event structure passed directly from native OS event hooks / JNI /
/// Swift / Dart FFI into the lock-free SPSC queue with zero heap allocation.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ZbCInputPacket {
    /// One of `ZB_C_INPUT_*` (`1..=6`).
    pub kind: u8,
    /// Mouse button index (`0=Left, 1=Right, 2=Middle`) or Gamepad `slot_index` (`0..=3`).
    pub slot_or_button: u8,
    /// Non-zero for pressed/down, `0` for released/up.
    pub pressed: u8,
    /// Keyboard modifier bitmask.
    pub modifiers: u8,
    /// `norm_x` (MouseAbs), `dx` (MouseRel), `delta_x` (MouseWheel), or `lx` (Gamepad).
    pub x_or_dx: i32,
    /// `norm_y` (MouseAbs), `dy` (MouseRel), `delta_y` (MouseWheel), or `ly` (Gamepad).
    pub y_or_dy: i32,
    /// `hid_scancode` (Key) or `buttons` bitmask (Gamepad).
    pub code_or_buttons: u32,
    /// Gamepad left trigger (`0..=65535`).
    pub lt: u16,
    /// Gamepad right trigger (`0..=65535`).
    pub rt: u16,
    /// Gamepad right stick X.
    pub rx: i16,
    /// Gamepad right stick Y.
    pub ry: i16,
}

impl TryFrom<&ZbCInputPacket> for ZbInputEvent {
    type Error = i32;

    #[inline]
    fn try_from(pkt: &ZbCInputPacket) -> Result<Self, Self::Error> {
        let clamp_i16 = |v: i32| v.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        match pkt.kind {
            ZB_C_INPUT_MOUSE_ABS => Ok(ZbInputEvent::MouseAbs {
                norm_x: pkt.x_or_dx as u32,
                norm_y: pkt.y_or_dy as u32,
            }),
            ZB_C_INPUT_MOUSE_REL => Ok(ZbInputEvent::MouseRel {
                dx: clamp_i16(pkt.x_or_dx),
                dy: clamp_i16(pkt.y_or_dy),
            }),
            ZB_C_INPUT_MOUSE_BUTTON => Ok(ZbInputEvent::MouseButton {
                button: pkt.slot_or_button,
                pressed: pkt.pressed != 0,
            }),
            ZB_C_INPUT_MOUSE_WHEEL => Ok(ZbInputEvent::MouseWheel {
                delta_x: clamp_i16(pkt.x_or_dx),
                delta_y: clamp_i16(pkt.y_or_dy),
            }),
            ZB_C_INPUT_KEY => Ok(ZbInputEvent::Key {
                hid_scancode: pkt.code_or_buttons,
                pressed: pkt.pressed != 0,
                modifiers: pkt.modifiers,
            }),
            ZB_C_INPUT_GAMEPAD => Ok(ZbInputEvent::Gamepad {
                slot_index: pkt.slot_or_button,
                buttons: pkt.code_or_buttons,
                lt: pkt.lt,
                rt: pkt.rt,
                lx: clamp_i16(pkt.x_or_dx),
                ly: clamp_i16(pkt.y_or_dy),
                rx: pkt.rx,
                ry: pkt.ry,
            }),
            _ => Err(ZB_FFI_ERR_INVALID_ARG),
        }
    }
}

/// Flat `#[repr(C)]` session metrics snapshot exported for native HUD / link-badge rendering.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ZbCSessionMetrics {
    pub session_id: u64,
    pub link_badge: u8,
    pub reserved: [u8; 3],
    pub rtt_ms: f32,
    pub pipeline_latency_ms: f32,
    pub fps: f32,
    pub bitrate_kbps: u32,
    pub packet_loss_pct: f32,
}

impl From<ZbSessionMetrics> for ZbCSessionMetrics {
    #[inline]
    fn from(m: ZbSessionMetrics) -> Self {
        Self {
            session_id: m.session_id,
            link_badge: m.link_badge as u8,
            reserved: [0; 3],
            rtt_ms: m.rtt_ms,
            pipeline_latency_ms: m.pipeline_latency_ms,
            fps: m.fps,
            bitrate_kbps: m.bitrate_kbps,
            packet_loss_pct: m.packet_loss_pct,
        }
    }
}

#[inline]
const fn map_ffi_error(err: &FfiError) -> i32 {
    match err {
        FfiError::SessionNotFound(_) => ZB_FFI_ERR_SESSION_NOT_FOUND,
        FfiError::InvalidSurfaceHandle => ZB_FFI_ERR_INVALID_SURFACE,
        FfiError::ConnectFailed(_) => ZB_FFI_ERR_CONNECT_FAILED,
        FfiError::InputQueueFull => ZB_FFI_ERR_INPUT_QUEUE_FULL,
    }
}

/// Creates a new opaque `ZbFfiRuntimeHandle`. Returns null only if allocation/init panics.
#[no_mangle]
pub extern "C" fn zb_ffi_runtime_create() -> *mut ZbFfiRuntimeHandle {
    match catch_unwind(|| ZbFfiRuntimeHandle::from_arc(Arc::new(ZbClientRuntime::new()))) {
        Ok(ptr) => ptr,
        Err(_) => core::ptr::null_mut(),
    }
}

/// Destroys a `ZbFfiRuntimeHandle` previously allocated by `zb_ffi_runtime_create` or
/// `ZbFfiRuntimeHandle::from_arc`. Safely ignores null pointers.
///
/// # Safety
/// `runtime_ptr` must either be null or a valid pointer previously returned by
/// `zb_ffi_runtime_create` / `ZbFfiRuntimeHandle::from_arc` that has not yet been freed and is
/// not concurrently accessed by another thread.
#[no_mangle]
pub unsafe extern "C" fn zb_ffi_runtime_destroy(runtime_ptr: *mut ZbFfiRuntimeHandle) {
    if runtime_ptr.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller contract guarantees `runtime_ptr` is a unique, non-null pointer
        // allocated by `Box::into_raw` in `ZbFfiRuntimeHandle::from_arc`.
        let _boxed = unsafe { Box::from_raw(runtime_ptr) };
    }));
}

/// Atomically attaches a platform-native rendering surface (`HWND` / `IDCompositionVisual*`,
/// `CAMetalLayer*`, `ANativeWindow*`) to `session_id` for zero-copy hardware presentation.
///
/// # Safety
/// `runtime_ptr` must be a valid pointer to a live `ZbFfiRuntimeHandle`. `native_handle` must be
/// a valid, non-null OS-native surface handle that remains alive until detached or replaced.
#[no_mangle]
pub unsafe extern "C" fn zb_ffi_attach_native_window(
    runtime_ptr: *mut ZbFfiRuntimeHandle,
    session_id: u64,
    native_handle: *mut c_void,
) -> i32 {
    if runtime_ptr.is_null() {
        return ZB_FFI_ERR_NULL_PTR;
    }
    if native_handle.is_null() {
        return ZB_FFI_ERR_INVALID_SURFACE;
    }

    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `runtime_ptr` was checked non-null and caller guarantees it points to a live
        // `ZbFfiRuntimeHandle` for the duration of this FFI call.
        let handle = unsafe { &*runtime_ptr };
        handle
            .runtime()
            .attach_native_surface(session_id, native_handle)
    }));

    match result {
        Ok(Ok(())) => ZB_FFI_OK,
        Ok(Err(err)) => map_ffi_error(&err),
        Err(_) => ZB_FFI_ERR_PANIC,
    }
}

/// Alias for `zb_ffi_attach_native_window` matching platform C header conventions.
///
/// # Safety
/// Same safety preconditions as `zb_ffi_attach_native_window`.
#[no_mangle]
pub unsafe extern "C" fn zb_attach_surface(
    runtime_ptr: *mut ZbFfiRuntimeHandle,
    session_id: u64,
    native_handle: *mut c_void,
) -> i32 {
    // SAFETY: Directly forwards validated arguments to `zb_ffi_attach_native_window` with
    // identical safety preconditions.
    unsafe { zb_ffi_attach_native_window(runtime_ptr, session_id, native_handle) }
}

/// Atomically detaches the native rendering surface from `session_id`.
///
/// # Safety
/// `runtime_ptr` must be a valid pointer to a live `ZbFfiRuntimeHandle`.
#[no_mangle]
pub unsafe extern "C" fn zb_ffi_detach_native_window(
    runtime_ptr: *mut ZbFfiRuntimeHandle,
    session_id: u64,
) -> i32 {
    if runtime_ptr.is_null() {
        return ZB_FFI_ERR_NULL_PTR;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `runtime_ptr` was checked non-null and caller guarantees liveness during call.
        let handle = unsafe { &*runtime_ptr };
        handle.runtime().detach_native_surface(session_id)
    }));

    match result {
        Ok(Ok(())) => ZB_FFI_OK,
        Ok(Err(err)) => map_ffi_error(&err),
        Err(_) => ZB_FFI_ERR_PANIC,
    }
}

/// Zero-copy, zero-allocation lock-free push of a native `ZbCInputPacket` into the session's
/// SPSC `0x03` input ring buffer.
///
/// # Safety
/// `runtime_ptr` must point to a live `ZbFfiRuntimeHandle`, and `packet` must point to a properly
/// initialized `ZbCInputPacket` for the duration of the call.
#[no_mangle]
pub unsafe extern "C" fn zb_push_input_packet(
    runtime_ptr: *mut ZbFfiRuntimeHandle,
    session_id: u64,
    packet: *const ZbCInputPacket,
) -> i32 {
    if runtime_ptr.is_null() || packet.is_null() {
        return ZB_FFI_ERR_NULL_PTR;
    }

    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Both pointers were checked non-null and caller guarantees validity/alignment
        // for the synchronous duration of this FFI invocation.
        let handle = unsafe { &*runtime_ptr };
        // SAFETY: `packet` is non-null and points to an initialized `ZbCInputPacket`.
        let pkt_ref = unsafe { &*packet };
        let event = match ZbInputEvent::try_from(pkt_ref) {
            Ok(ev) => ev,
            Err(code) => return code,
        };
        match handle.runtime().push_input_event(session_id, event) {
            Ok(()) => ZB_FFI_OK,
            Err(err) => map_ffi_error(&err),
        }
    }));

    result.unwrap_or(ZB_FFI_ERR_PANIC)
}

/// Copies the latest wait-free session metrics snapshot into `out_metrics` for HUD / link-badge UI.
///
/// # Safety
/// `runtime_ptr` must point to a live `ZbFfiRuntimeHandle` and `out_metrics` must be a valid,
/// properly aligned writable pointer to `ZbCSessionMetrics`.
#[no_mangle]
pub unsafe extern "C" fn zb_ffi_get_session_metrics(
    runtime_ptr: *mut ZbFfiRuntimeHandle,
    session_id: u64,
    out_metrics: *mut ZbCSessionMetrics,
) -> i32 {
    if runtime_ptr.is_null() || out_metrics.is_null() {
        return ZB_FFI_ERR_NULL_PTR;
    }

    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `runtime_ptr` was checked non-null and points to a live handle.
        let handle = unsafe { &*runtime_ptr };
        match handle.runtime().get_session_metrics(session_id) {
            Ok(metrics) => {
                let c_metrics = ZbCSessionMetrics::from(metrics);
                // SAFETY: `out_metrics` was checked non-null and caller guarantees it is writable
                // and properly aligned for `ZbCSessionMetrics`.
                unsafe {
                    core::ptr::write(out_metrics, c_metrics);
                }
                ZB_FFI_OK
            }
            Err(err) => map_ffi_error(&err),
        }
    }));

    result.unwrap_or(ZB_FFI_ERR_PANIC)
}

/// Disconnects `session_id`, triggers anti-stuck-key `release_all_keys()`, detaches the native
/// surface, and reclaims all session resources.
///
/// # Safety
/// `runtime_ptr` must point to a live `ZbFfiRuntimeHandle`.
#[no_mangle]
pub unsafe extern "C" fn zb_ffi_disconnect_host(
    runtime_ptr: *mut ZbFfiRuntimeHandle,
    session_id: u64,
) -> i32 {
    if runtime_ptr.is_null() {
        return ZB_FFI_ERR_NULL_PTR;
    }

    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `runtime_ptr` was checked non-null and points to a live handle.
        let handle = unsafe { &*runtime_ptr };
        handle.runtime().disconnect_host(session_id)
    }));

    match result {
        Ok(Ok(())) => ZB_FFI_OK,
        Ok(Err(err)) => map_ffi_error(&err),
        Err(_) => ZB_FFI_ERR_PANIC,
    }
}

/// Enables or disables Client -> Host `0x02` microphone uplink transmission on `session_id`.
///
/// # Safety
/// `runtime_ptr` must point to a live `ZbFfiRuntimeHandle`.
#[no_mangle]
pub unsafe extern "C" fn zb_ffi_set_mic_enabled(
    runtime_ptr: *mut ZbFfiRuntimeHandle,
    session_id: u64,
    enabled: u8,
) -> i32 {
    if runtime_ptr.is_null() {
        return ZB_FFI_ERR_NULL_PTR;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `runtime_ptr` was checked non-null and points to a live handle.
        let handle = unsafe { &*runtime_ptr };
        handle
            .runtime()
            .set_mic_enabled(session_id, enabled != 0)
    }));
    match result {
        Ok(Ok(())) => ZB_FFI_OK,
        Ok(Err(err)) => map_ffi_error(&err),
        Err(_) => ZB_FFI_ERR_PANIC,
    }
}

/// Pushes 48 kHz mono (`channels = 1`) or stereo (`channels = 2`) `f32` microphone PCM samples
/// into the session's lock-free SPSC `0x02` uplink ring buffer. Returns number of frames enqueued
/// (`>= 0`) or a negative `ZB_FFI_ERR_*` code.
///
/// # Safety
/// `runtime_ptr` must point to a live `ZbFfiRuntimeHandle`, and `samples` must point to at least
/// `sample_count` readable `f32` elements.
#[no_mangle]
pub unsafe extern "C" fn zb_ffi_push_mic_pcm(
    runtime_ptr: *mut ZbFfiRuntimeHandle,
    session_id: u64,
    channels: u8,
    samples: *const f32,
    sample_count: u32,
) -> i32 {
    if runtime_ptr.is_null() || (sample_count > 0 && samples.is_null()) {
        return ZB_FFI_ERR_NULL_PTR;
    }
    if channels != 1 && channels != 2 {
        return ZB_FFI_ERR_INVALID_ARG;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `runtime_ptr` is non-null and guaranteed live for this call.
        let handle = unsafe { &*runtime_ptr };
        let slice = if sample_count == 0 {
            &[]
        } else {
            // SAFETY: Caller guarantees `samples` points to `sample_count` readable `f32`s.
            unsafe { core::slice::from_raw_parts(samples, sample_count as usize) }
        };
        match handle
            .runtime()
            .push_mic_pcm_f32(session_id, channels, slice)
        {
            Ok(frames) => frames as i32,
            Err(err) => map_ffi_error(&err),
        }
    }));
    result.unwrap_or(ZB_FFI_ERR_PANIC)
}

fn string_to_c_ptr(s: String) -> *mut c_char {
    match CString::new(s) {
        Ok(cs) => cs.into_raw(),
        Err(_) => match CString::new("{\"ok\":false,\"error\":\"nul_in_string\"}") {
            Ok(cs) => cs.into_raw(),
            Err(_) => core::ptr::null_mut(),
        },
    }
}

/// Returns this process's stable P2P cryptographic identity JSON (`deviceId`, `ed25519PubHex`,
/// `x25519PubHex`). Caller must release the returned pointer with `zb_p2p_free_string`.
#[no_mangle]
pub extern "C" fn zb_p2p_identity_json() -> *mut c_char {
    match catch_unwind(zb_net::local_identity_json) {
        Ok(json) => string_to_c_ptr(json),
        Err(_) => core::ptr::null_mut(),
    }
}

/// Prepares a warm tuned UDP socket (`4 MiB` buffers), probes dual STUN servers (default
/// Cloudflare STUN + secondary STUN) + global IPv6 + primary LAN IPv4, and returns candidate JSON.
///
/// # Safety
/// `stun_csv` may be null (uses defaults) or a valid NUL-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn zb_p2p_prepare_json(stun_csv: *const c_char) -> *mut c_char {
    let result = catch_unwind(AssertUnwindSafe(|| {
        let csv = if stun_csv.is_null() {
            ""
        } else {
            // SAFETY: Caller guarantees `stun_csv` is a valid NUL-terminated C string when non-null.
            unsafe { CStr::from_ptr(stun_csv) }.to_str().unwrap_or("")
        };
        match zb_net::prepare_p2p_socket(csv) {
            Ok(prep) => zb_net::prepared_socket_to_json(&prep),
            Err(err) => format!("{{\"ok\":false,\"error\":\"{}\"}}", err.replace('"', "'")),
        }
    }));
    match result {
        Ok(json) => string_to_c_ptr(json),
        Err(_) => core::ptr::null_mut(),
    }
}

/// Starts a background Host or Client 6-tier P2P punch + 1-RTT `Noise_IK` + in-place AEAD
/// encrypted tunnel session from JSON config. Returns `{ok, sessionHandle, localTunnelPort,
/// relayBridgePort}`.
///
/// # Safety
/// `config_json` must be a non-null, valid NUL-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn zb_p2p_start_session_json(config_json: *const c_char) -> *mut c_char {
    if config_json.is_null() {
        return string_to_c_ptr("{\"ok\":false,\"error\":\"null_config\"}".to_owned());
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `config_json` was checked non-null and caller guarantees valid NUL termination.
        let raw = unsafe { CStr::from_ptr(config_json) }.to_str().unwrap_or("");
        zb_net::start_p2p_session_from_json(raw)
    }));
    match result {
        Ok(json) => string_to_c_ptr(json),
        Err(_) => core::ptr::null_mut(),
    }
}

/// Sets Host Privacy Mode (`0=Off`, `1=DisplayOff`, `2=Screensaver`) and screensaver style
/// (`0=ObsidianShield`, `1=SystemMaintenance`, `2=FocusWave`, `3=CustomImage`) on `session_id`.
///
/// # Safety
/// `handle` must point to a live `ZbFfiRuntimeHandle` created by `zb_ffi_runtime_create`.
#[no_mangle]
pub unsafe extern "C" fn zb_ffi_set_privacy_mode(
    handle: *mut ZbFfiRuntimeHandle,
    session_id: u64,
    mode: u8,
    style: u8,
    block_local_input: u8,
) -> i32 {
    if handle.is_null() {
        return ZB_FFI_ERR_NULL_PTR;
    }
    let Some(parsed_mode) = zb_proto::PrivacyMode::from_u8(mode) else {
        return ZB_FFI_ERR_INVALID_ARG;
    };
    let Some(parsed_style) = zb_proto::PrivacyScreensaverStyle::from_u8(style) else {
        return ZB_FFI_ERR_INVALID_ARG;
    };
    let res = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `handle` is non-null and guaranteed live by caller contract.
        let h = unsafe { &*handle };
        match h.runtime.set_privacy_mode(
            session_id,
            parsed_mode,
            parsed_style,
            block_local_input != 0,
        ) {
            Ok(_) => ZB_FFI_OK,
            Err(FfiError::SessionNotFound(_)) => ZB_FFI_ERR_SESSION_NOT_FOUND,
            Err(_) => ZB_FFI_ERR_INVALID_ARG,
        }
    }));
    res.unwrap_or(ZB_FFI_ERR_PANIC)
}

/// Polls the live status JSON of an active P2P session (`state`, `linkBadge`, `rttMs`,
/// `peerAddr`, `localTunnelPort`, `relayBridgePort`, `needRelay`, `upgradedToP2p`, `error`).
#[no_mangle]
pub extern "C" fn zb_p2p_poll_status_json(session_handle: u64) -> *mut c_char {
    match catch_unwind(|| zb_net::poll_p2p_session_json(session_handle)) {
        Ok(json) => string_to_c_ptr(json),
        Err(_) => core::ptr::null_mut(),
    }
}

/// Gracefully shuts down an active P2P session and releases all sockets and buffers.
#[no_mangle]
pub extern "C" fn zb_p2p_stop_session(session_handle: u64) {
    let _ = catch_unwind(|| zb_net::stop_p2p_session(session_handle));
}

/// Frees a C string previously returned by `zb_p2p_*_json`. Safely ignores null pointers.
///
/// # Safety
/// `ptr` must either be null or a pointer previously returned by `zb_p2p_*_json` that has not yet
/// been freed.
#[no_mangle]
pub unsafe extern "C" fn zb_p2p_free_string(ptr: *mut c_char) {
    if ptr.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller contract guarantees `ptr` came from `CString::into_raw` in this module.
        let _ = unsafe { CString::from_raw(ptr) };
    }));
}

// ============================================================================
// Cross-platform Keyboard Translator C ABI (backed by `zb_input`)
// ============================================================================

/// Flat `#[repr(C)]` single key transition returned by `zb_kbd_translator_*`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ZbCKeyTransition {
    pub hid: u8,
    pub pressed: u8,
}

/// Opaque C ABI handle wrapping a thread-safe `KeyboardInputTranslator`.
pub struct ZbKbdTranslatorHandle {
    inner: std::sync::Mutex<KeyboardInputTranslator>,
}

#[inline]
const fn decode_modifier_profile(code: u8) -> ModifierMappingProfile {
    match code {
        0 => ModifierMappingProfile::ProductivitySwap,
        1 => ModifierMappingProfile::RawGamePassthrough,
        2 => ModifierMappingProfile::CmdToAltSwap,
        _ => ModifierMappingProfile::CmdToAltSwap,
    }
}

#[inline]
const fn decode_remap_direction(code: u8) -> RemapDirection {
    match code {
        1 => RemapDirection::MacToWin,
        2 => RemapDirection::WinToMac,
        _ => RemapDirection::SamePlatform,
    }
}

unsafe fn write_transitions(
    transitions: &[zb_input::KeyTransition],
    out_buf: *mut ZbCKeyTransition,
    cap: u32,
) -> i32 {
    if transitions.is_empty() {
        return 0;
    }
    if out_buf.is_null() || cap == 0 {
        return ZB_FFI_ERR_NULL_PTR;
    }
    let count = transitions.len().min(cap as usize);
    for (i, &t) in transitions.iter().take(count).enumerate() {
        // SAFETY: Caller guarantees `out_buf` points to at least `cap` writable `ZbCKeyTransition`s.
        unsafe {
            core::ptr::write(
                out_buf.add(i),
                ZbCKeyTransition {
                    hid: t.hid.0,
                    pressed: u8::from(t.pressed),
                },
            );
        }
    }
    count as i32
}

/// Creates a new `ZbKbdTranslatorHandle`.
/// - `profile`: `0 = ProductivitySwap`, `1 = RawGamePassthrough`, `2 = CmdToAltSwap`
/// - `direction`: `0 = SamePlatform`, `1 = MacToWin`, `2 = WinToMac`
#[no_mangle]
pub extern "C" fn zb_kbd_translator_create(
    profile: u8,
    direction: u8,
    initial_caps_on: u8,
) -> *mut ZbKbdTranslatorHandle {
    match catch_unwind(|| {
        Box::into_raw(Box::new(ZbKbdTranslatorHandle {
            inner: std::sync::Mutex::new(KeyboardInputTranslator::new(
                decode_modifier_profile(profile),
                decode_remap_direction(direction),
                initial_caps_on != 0,
            )),
        }))
    }) {
        Ok(ptr) => ptr,
        Err(_) => core::ptr::null_mut(),
    }
}

/// Destroys a `ZbKbdTranslatorHandle`. Safely ignores null pointers.
///
/// # Safety
/// `handle` must be null or a valid pointer previously returned by `zb_kbd_translator_create`.
#[no_mangle]
pub unsafe extern "C" fn zb_kbd_translator_destroy(handle: *mut ZbKbdTranslatorHandle) {
    if handle.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller guarantees `handle` is uniquely owned and allocated by `Box::into_raw`.
        let _ = unsafe { Box::from_raw(handle) };
    }));
}

/// Updates the active modifier mapping profile and OS direction on the translator.
///
/// # Safety
/// `handle` must point to a live `ZbKbdTranslatorHandle`.
#[no_mangle]
pub unsafe extern "C" fn zb_kbd_translator_configure(
    handle: *mut ZbKbdTranslatorHandle,
    profile: u8,
    direction: u8,
) -> i32 {
    if handle.is_null() {
        return ZB_FFI_ERR_NULL_PTR;
    }
    let res = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `handle` is non-null and guaranteed live for the duration of the call.
        let h = unsafe { &*handle };
        let Ok(mut tr) = h.inner.lock() else {
            return ZB_FFI_ERR_PANIC;
        };
        tr.set_profile(decode_modifier_profile(profile));
        tr.set_direction(decode_remap_direction(direction));
        ZB_FFI_OK
    }));
    res.unwrap_or(ZB_FFI_ERR_PANIC)
}

/// Translates a macOS `keyDown` / `keyUp` event into normalized HID transitions.
///
/// # Safety
/// `handle` must point to a live `ZbKbdTranslatorHandle`, and `out_buf` must be writable for `cap` items.
#[no_mangle]
pub unsafe extern "C" fn zb_kbd_translator_process_mac_key(
    handle: *mut ZbKbdTranslatorHandle,
    mac_keycode: u16,
    pressed: u8,
    is_repeat: u8,
    out_buf: *mut ZbCKeyTransition,
    cap: u32,
) -> i32 {
    if handle.is_null() {
        return ZB_FFI_ERR_NULL_PTR;
    }
    let res = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `handle` is non-null and guaranteed live for the duration of the call.
        let h = unsafe { &*handle };
        let Ok(mut tr) = h.inner.lock() else {
            return ZB_FFI_ERR_PANIC;
        };
        let batch = tr.process_mac_key(mac_keycode, pressed != 0, is_repeat != 0);
        // SAFETY: Caller guarantees `out_buf` has capacity `cap` when non-null.
        unsafe { write_transitions(batch.as_slice(), out_buf, cap) }
    }));
    res.unwrap_or(ZB_FFI_ERR_PANIC)
}

/// Translates a macOS `flagsChanged` event into normalized HID transitions.
///
/// # Safety
/// `handle` must point to a live `ZbKbdTranslatorHandle`, and `out_buf` must be writable for `cap` items.
#[no_mangle]
pub unsafe extern "C" fn zb_kbd_translator_process_mac_flags(
    handle: *mut ZbKbdTranslatorHandle,
    mac_keycode: u16,
    modifier_flags: u64,
    out_buf: *mut ZbCKeyTransition,
    cap: u32,
) -> i32 {
    if handle.is_null() {
        return ZB_FFI_ERR_NULL_PTR;
    }
    let res = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `handle` is non-null and guaranteed live for the duration of the call.
        let h = unsafe { &*handle };
        let Ok(mut tr) = h.inner.lock() else {
            return ZB_FFI_ERR_PANIC;
        };
        let batch = tr.process_mac_flags_changed(mac_keycode, modifier_flags);
        // SAFETY: Caller guarantees `out_buf` has capacity `cap` when non-null.
        unsafe { write_transitions(batch.as_slice(), out_buf, cap) }
    }));
    res.unwrap_or(ZB_FFI_ERR_PANIC)
}

/// Synchronizes internal CapsLock latch without emitting a pulse.
///
/// # Safety
/// `handle` must point to a live `ZbKbdTranslatorHandle`.
#[no_mangle]
pub unsafe extern "C" fn zb_kbd_translator_sync_capslock(
    handle: *mut ZbKbdTranslatorHandle,
    caps_lock_on: u8,
) -> i32 {
    if handle.is_null() {
        return ZB_FFI_ERR_NULL_PTR;
    }
    let res = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `handle` is non-null and guaranteed live for the duration of the call.
        let h = unsafe { &*handle };
        let Ok(mut tr) = h.inner.lock() else {
            return ZB_FFI_ERR_PANIC;
        };
        tr.sync_caps_lock(caps_lock_on != 0);
        ZB_FFI_OK
    }));
    res.unwrap_or(ZB_FFI_ERR_PANIC)
}

/// Releases all held keys in strict LIFO order (non-modifiers first, remapped modifiers last).
///
/// # Safety
/// `handle` must point to a live `ZbKbdTranslatorHandle`, and `out_buf` must be writable for `cap` items.
#[no_mangle]
pub unsafe extern "C" fn zb_kbd_translator_release_all(
    handle: *mut ZbKbdTranslatorHandle,
    out_buf: *mut ZbCKeyTransition,
    cap: u32,
) -> i32 {
    if handle.is_null() {
        return ZB_FFI_ERR_NULL_PTR;
    }
    let res = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `handle` is non-null and guaranteed live for the duration of the call.
        let h = unsafe { &*handle };
        let Ok(mut tr) = h.inner.lock() else {
            return ZB_FFI_ERR_PANIC;
        };
        let batch = tr.release_all_held();
        // SAFETY: Caller guarantees `out_buf` has capacity `cap` when non-null.
        unsafe { write_transitions(batch.as_slice(), out_buf, cap) }
    }));
    res.unwrap_or(ZB_FFI_ERR_PANIC)
}
