//! Session desktop bridge (`zb-service` <-> `zb-agent`) for tracking `DefaultUser`,
//! `WinlogonLock`, and `UacSecure` desktop transitions and privileged SAS (`Ctrl+Alt+Del`)
//! delegation.

use crate::contract::{DaemonError, DesktopKind, SessionDesktopBridge};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};
use zb_proto::NetPathType;

/// Callback invoked whenever the host active desktop changes (e.g. UAC prompt or lock screen).
pub type DesktopTransitionCallback = Arc<dyn Fn(DesktopKind, DesktopKind) + Send + Sync>;

/// Converts a wire `u8` tag into a [`DesktopKind`].
#[inline]
pub const fn desktop_kind_from_u8(v: u8) -> Option<DesktopKind> {
    match v {
        0 => Some(DesktopKind::DefaultUser),
        1 => Some(DesktopKind::WinlogonLock),
        2 => Some(DesktopKind::UacSecure),
        _ => None,
    }
}

/// Converts a wire `u8` tier tag into a [`NetPathType`].
#[inline]
pub const fn net_path_from_u8(v: u8) -> Option<NetPathType> {
    match v {
        0 => Some(NetPathType::LanDirect),
        1 => Some(NetPathType::WanIpv6Direct),
        2 => Some(NetPathType::WanPortMapDirect),
        3 => Some(NetPathType::WanStunConeP2p),
        4 => Some(NetPathType::WanSymmetricP2p),
        5 => Some(NetPathType::WanRelayFallback),
        _ => None,
    }
}

#[inline]
fn now_unix_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

/// Cross-platform desktop transition coordinator implementing [`SessionDesktopBridge`].
///
/// Tracks `DefaultUser` / `WinlogonLock` / `UacSecure` state transitions pushed over local
/// binary IPC (`SecureDesktopEvt`) and coordinates path-aware desktop handoff & restore.
pub struct HostDesktopBridge {
    active_desktop: AtomicU8,
    active_path: AtomicU8,
    transition_count: AtomicU64,
    restore_count: AtomicU64,
    last_restore_us: AtomicU64,
    sas_attempts: AtomicU64,
    on_transition: RwLock<Option<DesktopTransitionCallback>>,
}

impl Default for HostDesktopBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl HostDesktopBridge {
    /// Creates a new bridge initialized to `DesktopKind::DefaultUser` and `NetPathType::LanDirect`.
    pub fn new() -> Self {
        Self {
            active_desktop: AtomicU8::new(DesktopKind::DefaultUser as u8),
            active_path: AtomicU8::new(NetPathType::LanDirect as u8),
            transition_count: AtomicU64::new(0),
            restore_count: AtomicU64::new(0),
            last_restore_us: AtomicU64::new(0),
            sas_attempts: AtomicU64::new(0),
            on_transition: RwLock::new(None),
        }
    }

    /// Registers a callback fired whenever the active desktop changes.
    pub fn set_transition_callback(&self, cb: DesktopTransitionCallback) {
        if let Ok(mut guard) = self.on_transition.write() {
            *guard = Some(cb);
        }
    }

    /// Records a secure desktop event (`WinlogonLock` / `UacSecure` / `DefaultUser`) and returns
    /// the previous [`DesktopKind`].
    pub fn on_secure_desktop_event(&self, next: DesktopKind) -> DesktopKind {
        let prev_raw = self.active_desktop.swap(next as u8, Ordering::AcqRel);
        let prev = desktop_kind_from_u8(prev_raw).unwrap_or(DesktopKind::DefaultUser);
        if prev != next {
            self.transition_count.fetch_add(1, Ordering::Relaxed);
            let cb = self
                .on_transition
                .read()
                .ok()
                .and_then(|guard| guard.clone());
            if let Some(callback) = cb {
                callback(prev, next);
            }
        }
        prev
    }

    /// Returns `true` when the host is currently on a privileged secure desktop (`Winlogon` or UAC).
    #[inline]
    pub fn is_secure_desktop(&self) -> bool {
        let kind = desktop_kind_from_u8(self.active_desktop.load(Ordering::Acquire))
            .unwrap_or(DesktopKind::DefaultUser);
        matches!(kind, DesktopKind::WinlogonLock | DesktopKind::UacSecure)
    }

    /// Returns the most recently synchronized network path tier.
    #[inline]
    pub fn active_net_path(&self) -> NetPathType {
        net_path_from_u8(self.active_path.load(Ordering::Acquire))
            .unwrap_or(NetPathType::LanDirect)
    }

    /// Total number of observed desktop transitions.
    #[inline]
    pub fn transition_count(&self) -> u64 {
        self.transition_count.load(Ordering::Relaxed)
    }

    /// Total number of `switch_and_restore` handoff operations executed.
    #[inline]
    pub fn restore_count(&self) -> u64 {
        self.restore_count.load(Ordering::Relaxed)
    }

    /// Timestamp (Unix microseconds) of the most recent restore operation.
    #[inline]
    pub fn last_restore_us(&self) -> u64 {
        self.last_restore_us.load(Ordering::Relaxed)
    }

    /// Number of SAS (`Ctrl+Alt+Del`) delegation attempts observed.
    #[inline]
    pub fn sas_attempts(&self) -> u64 {
        self.sas_attempts.load(Ordering::Relaxed)
    }
}

#[cfg(target_os = "windows")]
mod win_sas {
    use crate::contract::DaemonError;
    use std::ffi::c_void;

    type HModule = *mut c_void;
    type FarProc = *const c_void;
    type SendSasFn = unsafe extern "system" fn(as_user: i32);

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryA(lp_lib_file_name: *const u8) -> HModule;
        fn GetProcAddress(h_module: HModule, lp_proc_name: *const u8) -> FarProc;
        fn FreeLibrary(h_lib_module: HModule) -> i32;
    }

    /// Dynamically loads `sas.dll` and invokes Windows `SendSAS(FALSE)` (requires `zb-service`
    /// running in Session 0 with `SoftwareSASGeneration` enabled).
    pub fn invoke_send_sas() -> Result<(), DaemonError> {
        // SAFETY: `LoadLibraryA` receives a static NUL-terminated ASCII module name `c"sas.dll"`.
        let module = unsafe { LoadLibraryA(c"sas.dll".as_ptr().cast::<u8>()) };
        if module.is_null() {
            return Err(DaemonError::PrivilegeError(
                "failed to load sas.dll for Windows SendSAS".into(),
            ));
        }
        // SAFETY: `module` is a valid non-null HMODULE returned by `LoadLibraryA`, and
        // `c"SendSAS"` is a valid NUL-terminated export symbol name.
        let proc = unsafe { GetProcAddress(module, c"SendSAS".as_ptr().cast::<u8>()) };
        if proc.is_null() {
            // SAFETY: `module` was returned by `LoadLibraryA` and has not yet been freed.
            unsafe {
                FreeLibrary(module);
            }
            return Err(DaemonError::PrivilegeError(
                "SendSAS export not found in sas.dll".into(),
            ));
        }

        // SAFETY: `SendSAS` in `sas.dll` has the exact Win32 ABI `VOID WINAPI SendSAS(BOOL AsUser)`.
        let send_sas: SendSasFn = unsafe { std::mem::transmute::<FarProc, SendSasFn>(proc) };
        // SAFETY: Passing `FALSE` (0) requests Session 0 service-originated SAS injection.
        unsafe {
            send_sas(0);
            FreeLibrary(module);
        }
        Ok(())
    }
}

impl SessionDesktopBridge for HostDesktopBridge {
    fn active_desktop(&self) -> Result<DesktopKind, DaemonError> {
        desktop_kind_from_u8(self.active_desktop.load(Ordering::Acquire))
            .ok_or_else(|| DaemonError::PrivilegeError("corrupted desktop kind state".into()))
    }

    fn switch_and_restore(&self, path: NetPathType) -> Result<(), DaemonError> {
        self.active_path.store(path as u8, Ordering::Release);
        let prev = self.on_secure_desktop_event(DesktopKind::DefaultUser);
        let _ = prev;
        self.restore_count.fetch_add(1, Ordering::Relaxed);
        self.last_restore_us.store(now_unix_us(), Ordering::Release);
        Ok(())
    }

    fn send_sas_cad(&self) -> Result<(), DaemonError> {
        self.sas_attempts.fetch_add(1, Ordering::Relaxed);
        #[cfg(target_os = "windows")]
        {
            win_sas::invoke_send_sas()
        }
        #[cfg(not(target_os = "windows"))]
        {
            Err(DaemonError::UnsupportedPlatform)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn desktop_transitions_and_restore_work() {
        let bridge = HostDesktopBridge::new();
        assert_eq!(bridge.active_desktop().unwrap(), DesktopKind::DefaultUser);
        assert!(!bridge.is_secure_desktop());

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_cb = Arc::clone(&hits);
        bridge.set_transition_callback(Arc::new(move |prev, next| {
            if prev != next {
                hits_cb.fetch_add(1, Ordering::Relaxed);
            }
        }));

        let prev = bridge.on_secure_desktop_event(DesktopKind::UacSecure);
        assert_eq!(prev, DesktopKind::DefaultUser);
        assert!(bridge.is_secure_desktop());
        assert_eq!(bridge.active_desktop().unwrap(), DesktopKind::UacSecure);
        assert_eq!(bridge.transition_count(), 1);
        assert_eq!(hits.load(Ordering::Relaxed), 1);

        bridge
            .switch_and_restore(NetPathType::WanStunConeP2p)
            .unwrap();
        assert_eq!(bridge.active_desktop().unwrap(), DesktopKind::DefaultUser);
        assert_eq!(bridge.active_net_path(), NetPathType::WanStunConeP2p);
        assert_eq!(bridge.restore_count(), 1);
        assert_eq!(bridge.transition_count(), 2);
        assert_eq!(hits.load(Ordering::Relaxed), 2);
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn send_sas_cad_returns_unsupported_platform_on_non_windows() {
        let bridge = HostDesktopBridge::new();
        let err = bridge.send_sas_cad().unwrap_err();
        assert!(matches!(err, DaemonError::UnsupportedPlatform));
        assert_eq!(bridge.sas_attempts(), 1);
    }
}
