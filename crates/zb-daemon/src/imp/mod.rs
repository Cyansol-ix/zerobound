//! `zb-daemon` pure-native implementation modules (`zb-service` & `zb-agent`):
//! - `ipc_server`: 16-byte LE binary `ZbIpcHeader` IPC server (`0600` UDS + `LOCAL_PEERPID` on
//!   macOS, Named Pipe on Windows; zero JSON, zero UI/FFI deps).
//! - `standby_loop`: Single-thread `current_thread` Tokio standby loop, 45s zero-allocation
//!   signaling heartbeat ticks, lazy 6.0 MiB `ArenaSlabPool` allocation/reclamation, and
//!   `PrivacyScreenWatchdog`.
//! - `desktop_bridge`: `HostDesktopBridge` implementing `SessionDesktopBridge` for `DefaultUser`,
//!   `WinlogonLock`, `UacSecure`, and privileged SAS delegation.

pub mod desktop_bridge;
pub mod ipc_server;
pub mod live_host;
pub mod session0_uac;
pub mod standby_loop;
pub mod wol;

pub use desktop_bridge::{
    DesktopTransitionCallback, HostDesktopBridge, desktop_kind_from_u8, net_path_from_u8,
};
pub use ipc_server::{
    IPC_FLAG_ACK, IPC_HEADER_BYTES, IPC_HOST_CONFIG_BYTES, IPC_PING_PAYLOAD_BYTES,
    IPC_SECURE_DESKTOP_EVT_BYTES, IPC_SESSION_DECISION_BYTES, IPC_TELEMETRY_SNAPSHOT_BYTES,
    IPC_UI_DETACH_BYTES, LocalIpcServer, MAX_IPC_ALIAS_BYTES, MAX_IPC_PIN_BYTES, PeerCredentials,
    SECURE_DESKTOP_FLAG_RESTORE, SECURE_DESKTOP_FLAG_SEND_SAS, SecureDesktopEvtMsg,
    SessionDecisionMsg, SessionRequestMsg, UiDetachMsg, build_ipc_frame, decode_host_config,
    decode_ping_payload, decode_secure_desktop_evt, decode_session_decision,
    decode_session_request, decode_status_snapshot, decode_telemetry_snapshot, decode_ui_detach,
    default_ipc_endpoint, encode_host_config, encode_ping_payload, encode_secure_desktop_evt,
    encode_session_decision, encode_session_request, encode_status_snapshot,
    encode_telemetry_snapshot, encode_ui_detach, ipc_msg_type_from_u16,
};
#[cfg(unix)]
pub use ipc_server::{extract_unix_peer_credentials, unix_ipc_roundtrip};
pub use session0_uac::{
    DesktopRecoveryPlan, MAX_RECOVERY_PLAN_ACTIONS, ObservedDesktop, RecoveryAction,
    RecoveryCompletion, SESSION0_RECOVERY_SLA_MS, SESSION0_RECOVERY_SLA_US,
    SVC_CTRL_FLAG_REBUILD_CAPTURE, SVC_CTRL_FLAG_REBUILD_INPUT, SVC_CTRL_FLAG_REVOKE_PRIVACY,
    SVC_CTRL_FLAG_RESTORE, SVC_CTRL_FLAG_SEND_SAS, SVC_DESKTOP_CTRL_FRAME_BYTES,
    SVC_DESKTOP_CTRL_PAYLOAD_BYTES, Session0DesktopSupervisor, SvcDesktopControlPayload,
    WtsSessionEvent, decode_svc_control_frame, encode_svc_control_frame,
};
pub use standby_loop::{
    HostMigrationInputGuard, PrivacyRestoreCallback, PrivacyRestoreReason, PrivacyScreenWatchdog,
    SESSION_RECLAIM_DELAY_MS, STANDBY_MAINTENANCE_INTERVAL_MS, StandbyDaemonController,
    build_standby_runtime, monotonic_now_ms,
};
pub use wol::{
    MacAddress, WOL_BURST_COUNT, WOL_DEFAULT_BURST_INTERVAL_MS, WOL_DEFAULT_PORT,
    WOL_MAGIC_PACKET_BYTES, WolBurstReport, WolError, WolTargetEntry, WolTargetRegistry,
    build_wol_magic_packet, default_wol_broadcast_addr, parse_mac_address, send_wol_magic_burst,
    validate_mac_bytes,
};

use crate::contract::{DaemonError, DaemonRole, PrivacyWatchdogConfig};
use std::sync::Arc;
use zb_crypto::{LocalDeviceKeypair, generate_pairing_pin};
use zb_proto::{DEFAULT_MEDIA_UDP_PORT, DeviceCode9};

const DEFAULT_SIGNAL_URL: &str = "wss://signal.zerobound.local/v1";

#[derive(Debug, Clone)]
struct DaemonCliOptions {
    once: bool,
    ipc_path: String,
    udp_port: u16,
    signal_url: String,
}

fn parse_cli_options(role: DaemonRole) -> DaemonCliOptions {
    let mut once = false;
    let mut ipc_path = default_ipc_endpoint(role);
    let mut udp_port = DEFAULT_MEDIA_UDP_PORT;
    let mut signal_url = DEFAULT_SIGNAL_URL.to_string();

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--once" => once = true,
            "--ipc-path" => {
                if let Some(val) = args.next() {
                    ipc_path = val;
                }
            }
            "--port" => {
                if let Some(val) = args.next() {
                    if let Ok(parsed) = val.parse::<u16>() {
                        udp_port = parsed;
                    }
                }
            }
            "--signal-url" => {
                if let Some(val) = args.next() {
                    signal_url = val;
                }
            }
            _ => {}
        }
    }

    DaemonCliOptions {
        once,
        ipc_path,
        udp_port,
        signal_url,
    }
}

fn derive_device_code(device_id: &[u8; 16]) -> DeviceCode9 {
    let raw = u32::from_le_bytes([device_id[0], device_id[1], device_id[2], device_id[3]]);
    DeviceCode9(100_000_000 + (raw % 900_000_000))
}

fn run_daemon_with_role(role: DaemonRole) -> Result<(), DaemonError> {
    let _ = tracing_subscriber::fmt().with_target(false).try_init();
    let opts = parse_cli_options(role);
    let keypair = LocalDeviceKeypair::generate();
    let device_id = keypair.device_id();
    let device_code = Some(derive_device_code(&device_id.0));
    let initial_pin = generate_pairing_pin();

    let desktop_bridge = Arc::new(HostDesktopBridge::new());
    let privacy_watchdog = Arc::new(PrivacyScreenWatchdog::with_restore_callback(
        PrivacyWatchdogConfig::default(),
        |reason| {
            tracing::warn!(
                ?reason,
                "privacy watchdog triggered forced physical display restoration"
            );
            live_host::force_disable_native_privacy_screen();
        },
    ));

    // On startup, recover any leftover crash topology backup so a prior power-loss
    // during DisplayOff privacy mode can never leave physical monitors blacked out.
    live_host::recover_orphaned_display_backup_if_any();

    // Wire secure desktop transition hook so entering Winlogon/UAC always restores physical displays.
    let wd_for_bridge = Arc::clone(&privacy_watchdog);
    desktop_bridge.set_transition_callback(Arc::new(move |_prev, next| {
        let _ = wd_for_bridge.on_secure_desktop_transition(next);
    }));

    let ipc_server = Arc::new(LocalIpcServer::new(
        role,
        opts.ipc_path,
        device_id,
        device_code,
        initial_pin,
        Arc::clone(&desktop_bridge),
    ));

    let controller = StandbyDaemonController::with_options(
        role,
        ipc_server,
        opts.signal_url,
        desktop_bridge,
        privacy_watchdog,
        opts.udp_port,
        SESSION_RECLAIM_DELAY_MS,
    );

    let rt = build_standby_runtime()?;
    rt.block_on(async move {
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

        if !opts.once {
            let tx_sig = shutdown_tx.clone();
            tokio::spawn(async move {
                wait_for_shutdown_signal().await;
                let _ = tx_sig.send(true);
            });
        }

        controller.run_event_loop(shutdown_rx, opts.once).await
    })
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    let _ = s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Entrypoint for `zb-agent` (interactive user session agent).
pub fn run_agent() -> Result<(), DaemonError> {
    run_daemon_with_role(DaemonRole::UserAgent)
}

/// Entrypoint for `zb-service` (Session 0 / privileged helper service).
pub fn run_service() -> Result<(), DaemonError> {
    #[cfg(target_os = "windows")]
    {
        let opts = parse_cli_options(DaemonRole::SystemService);
        if opts.once {
            return run_daemon_with_role(DaemonRole::SystemService);
        }
        win_scm::run_windows_service_or_console()
    }
    #[cfg(not(target_os = "windows"))]
    {
        run_daemon_with_role(DaemonRole::SystemService)
    }
}

#[cfg(target_os = "windows")]
mod win_scm {
    use super::*;
    use std::ffi::c_void;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU32, Ordering};
    use tokio::sync::watch;

    const SERVICE_WIN32_OWN_PROCESS: u32 = 0x0000_0010;
    const SERVICE_STOPPED: u32 = 0x0000_0001;
    const SERVICE_START_PENDING: u32 = 0x0000_0002;
    const SERVICE_STOP_PENDING: u32 = 0x0000_0003;
    const SERVICE_RUNNING: u32 = 0x0000_0004;
    const SERVICE_ACCEPT_STOP: u32 = 0x0000_0001;
    const SERVICE_ACCEPT_SHUTDOWN: u32 = 0x0000_0004;
    const SERVICE_ACCEPT_SESSIONCHANGE: u32 = 0x0000_0080;

    const SERVICE_CONTROL_STOP: u32 = 0x0000_0001;
    const SERVICE_CONTROL_INTERROGATE: u32 = 0x0000_0004;
    const SERVICE_CONTROL_SHUTDOWN: u32 = 0x0000_0005;
    const SERVICE_CONTROL_SESSIONCHANGE: u32 = 0x0000_000E;

    const WTS_CONSOLE_CONNECT: u32 = 0x1;
    const WTS_CONSOLE_DISCONNECT: u32 = 0x2;
    const WTS_SESSION_LOGON: u32 = 0x5;
    const WTS_SESSION_LOGOFF: u32 = 0x6;
    const WTS_SESSION_LOCK: u32 = 0x7;
    const WTS_SESSION_UNLOCK: u32 = 0x8;

    const ERROR_FAILED_SERVICE_CONTROLLER_CONNECT: u32 = 1063;
    const TOKEN_ALL_ACCESS: u32 = 0x000F_01FF;
    const SECURITY_IMPERSONATION: u32 = 2;
    const TOKEN_PRIMARY: u32 = 1;
    const TOKEN_SESSION_ID_CLASS: u32 = 12;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_UNICODE_ENVIRONMENT: u32 = 0x0000_0400;
    const STILL_ACTIVE: u32 = 259;

    #[repr(C)]
    struct ServiceTableEntryW {
        lp_service_name: *mut u16,
        lp_service_proc: Option<unsafe extern "system" fn(u32, *mut *mut u16)>,
    }

    #[repr(C)]
    struct ServiceStatus {
        dw_service_type: u32,
        dw_current_state: u32,
        dw_controls_accepted: u32,
        dw_win32_exit_code: u32,
        dw_service_specific_exit_code: u32,
        dw_check_point: u32,
        dw_wait_hint: u32,
    }

    #[repr(C)]
    #[allow(dead_code)]
    struct WtsSessionNotification {
        cb_size: u32,
        dw_session_id: u32,
    }

    #[repr(C)]
    #[allow(dead_code)]
    struct StartupInfoW {
        cb: u32,
        lp_reserved: *mut u16,
        lp_desktop: *mut u16,
        lp_title: *mut u16,
        dw_x: u32,
        dw_y: u32,
        dw_x_size: u32,
        dw_y_size: u32,
        dw_x_count_chars: u32,
        dw_y_count_chars: u32,
        dw_fill_attribute: u32,
        dw_flags: u32,
        w_show_window: u16,
        cb_reserved2: u16,
        lp_reserved2: *mut u8,
        h_std_input: *mut c_void,
        h_std_output: *mut c_void,
        h_std_error: *mut c_void,
    }

    #[repr(C)]
    #[allow(dead_code)]
    struct ProcessInformation {
        h_process: *mut c_void,
        h_thread: *mut c_void,
        dw_process_id: u32,
        dw_thread_id: u32,
    }

    type ServiceHandlerExFn =
        unsafe extern "system" fn(u32, u32, *mut c_void, *mut c_void) -> u32;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn StartServiceCtrlDispatcherW(lp_service_start_table: *const ServiceTableEntryW) -> i32;
        fn RegisterServiceCtrlHandlerExW(
            lp_service_name: *const u16,
            lp_handler_proc: ServiceHandlerExFn,
            lp_context: *mut c_void,
        ) -> *mut c_void;
        fn SetServiceStatus(
            h_service_status: *mut c_void,
            lp_service_status: *const ServiceStatus,
        ) -> i32;
        fn OpenProcessToken(
            process_handle: *mut c_void,
            desired_access: u32,
            token_handle: *mut *mut c_void,
        ) -> i32;
        fn DuplicateTokenEx(
            h_existing_token: *mut c_void,
            dw_desired_access: u32,
            lp_token_attributes: *const c_void,
            impersonation_level: u32,
            token_type: u32,
            ph_new_token: *mut *mut c_void,
        ) -> i32;
        fn SetTokenInformation(
            token_handle: *mut c_void,
            token_information_class: u32,
            token_information: *const c_void,
            token_information_length: u32,
        ) -> i32;
        fn CreateProcessAsUserW(
            h_token: *mut c_void,
            lp_application_name: *const u16,
            lp_command_line: *mut u16,
            lp_process_attributes: *const c_void,
            lp_thread_attributes: *const c_void,
            b_inherit_handles: i32,
            dw_creation_flags: u32,
            lp_environment: *const c_void,
            lp_current_directory: *const u16,
            lp_startup_info: *const StartupInfoW,
            lp_process_information: *mut ProcessInformation,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLastError() -> u32;
        fn GetCurrentProcess() -> *mut c_void;
        fn WTSGetActiveConsoleSessionId() -> u32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
        fn GetExitCodeProcess(h_process: *mut c_void, lp_exit_code: *mut u32) -> i32;
        fn TerminateProcess(h_process: *mut c_void, u_exit_code: u32) -> i32;
    }

    struct ScmRuntimeState {
        status_handle: std::sync::atomic::AtomicUsize,
        shutdown_tx: watch::Sender<bool>,
        active_session_id: AtomicU32,
        supervisor: std::sync::Mutex<Session0DesktopSupervisor>,
        desktop_bridge: Arc<HostDesktopBridge>,
        privacy_watchdog: Arc<PrivacyScreenWatchdog>,
        wake_signal: (std::sync::Mutex<u64>, std::sync::Condvar),
    }

    impl ScmRuntimeState {
        fn notify_supervisor(&self) {
            let (lock, cvar) = &self.wake_signal;
            if let Ok(mut epoch) = lock.lock() {
                *epoch = epoch.wrapping_add(1);
                cvar.notify_all();
            }
        }
    }

    static SCM_STATE: OnceLock<Arc<ScmRuntimeState>> = OnceLock::new();

    fn utf16_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn report_service_status(handle: *mut c_void, state: u32, exit_code: u32, wait_hint: u32) {
        if handle.is_null() {
            return;
        }
        let controls = if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
        } else {
            0
        };
        let status = ServiceStatus {
            dw_service_type: SERVICE_WIN32_OWN_PROCESS,
            dw_current_state: state,
            dw_controls_accepted: controls,
            dw_win32_exit_code: exit_code,
            dw_service_specific_exit_code: 0,
            dw_check_point: 0,
            dw_wait_hint: wait_hint,
        };
        // SAFETY: `handle` is a valid SCM `SERVICE_STATUS_HANDLE` from `RegisterServiceCtrlHandlerExW`.
        unsafe {
            let _ = SetServiceStatus(handle, &status);
        }
    }

    unsafe extern "system" fn service_ctrl_handler(
        control: u32,
        event_type: u32,
        event_data: *mut c_void,
        _context: *mut c_void,
    ) -> u32 {
        let Some(st) = SCM_STATE.get() else {
            return 0;
        };
        match control {
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
                let h = st.status_handle.load(Ordering::Acquire) as *mut c_void;
                report_service_status(h, SERVICE_STOP_PENDING, 0, 5_000);
                let _ = st.shutdown_tx.send(true);
                st.notify_supervisor();
                0
            }
            SERVICE_CONTROL_SESSIONCHANGE => {
                let sid = if !event_data.is_null() {
                    // SAFETY: Windows SCM guarantees `event_data` points to `WTSSESSION_NOTIFICATION`
                    // when `control == SERVICE_CONTROL_SESSIONCHANGE`.
                    unsafe { (*(event_data as *const WtsSessionNotification)).dw_session_id }
                } else {
                    // SAFETY: Pure read-only Win32 query.
                    unsafe { WTSGetActiveConsoleSessionId() }
                };
                if sid != 0xFFFF_FFFF {
                    st.active_session_id.store(sid, Ordering::Release);
                }
                let wts_evt = match event_type {
                    WTS_CONSOLE_CONNECT => WtsSessionEvent::ConsoleConnect,
                    WTS_CONSOLE_DISCONNECT => WtsSessionEvent::ConsoleDisconnect,
                    WTS_SESSION_LOGON => WtsSessionEvent::SessionLogon,
                    WTS_SESSION_LOGOFF => WtsSessionEvent::SessionLogoff,
                    WTS_SESSION_LOCK => WtsSessionEvent::SessionLock,
                    WTS_SESSION_UNLOCK => WtsSessionEvent::SessionUnlock,
                    _ => WtsSessionEvent::None,
                };
                if wts_evt != WtsSessionEvent::None {
                    if let Ok(mut sup) = st.supervisor.lock() {
                        let _ = sup.on_wts_event(
                            wts_evt,
                            sid,
                            monotonic_now_ms().saturating_mul(1_000),
                            Some(&st.desktop_bridge),
                            Some(&st.privacy_watchdog),
                        );
                    }
                }
                st.notify_supervisor();
                0
            }
            SERVICE_CONTROL_INTERROGATE => 0,
            _ => 120, // ERROR_CALL_NOT_IMPLEMENTED
        }
    }

    struct ChildAgentProcess {
        session_id: u32,
        handle: *mut c_void,
    }

    impl ChildAgentProcess {
        fn is_alive(&self) -> bool {
            if self.handle.is_null() {
                return false;
            }
            let mut code: u32 = 0;
            // SAFETY: `self.handle` is a live process handle owned by `ChildAgentProcess`.
            unsafe { GetExitCodeProcess(self.handle, &mut code) != 0 && code == STILL_ACTIVE }
        }

        fn terminate_and_close(&mut self) {
            if !self.handle.is_null() {
                // SAFETY: Terminates and closes the owned child `zb-agent.exe` handle on session switch/stop.
                unsafe {
                    if self.is_alive() {
                        let _ = TerminateProcess(self.handle, 0);
                    }
                    let _ = CloseHandle(self.handle);
                }
                self.handle = std::ptr::null_mut();
            }
        }
    }

    impl Drop for ChildAgentProcess {
        fn drop(&mut self) {
            self.terminate_and_close();
        }
    }

    /// Launches `zb-agent.exe` into `target_session_id` on `WinSta0\Default` with the Session 0
    /// service's own `NT AUTHORITY\SYSTEM` token so the interactive agent can open and capture
    /// `WinSta0\Winlogon` (UAC prompts, lock screen, and Ctrl+Alt+Del secure desktop).
    fn spawn_system_agent_in_console_session(target_session_id: u32) -> Option<ChildAgentProcess> {
        if target_session_id == 0 || target_session_id == 0xFFFF_FFFF {
            return None;
        }
        let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
        let agent_path = exe_dir.join("zb-agent.exe");
        if !agent_path.is_file() {
            return None;
        }
        let app_w = utf16_nul(&agent_path.to_string_lossy());
        let mut cmd_w = utf16_nul(&format!("\"{}\"", agent_path.to_string_lossy()));
        let mut desk_w = utf16_nul("WinSta0\\Default");

        // SAFETY: Standard Win32 Session 0 -> Console Session `SYSTEM` token duplication & launch.
        unsafe {
            let mut proc_token: *mut c_void = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut proc_token) == 0
                || proc_token.is_null()
            {
                return None;
            }
            let mut dup_token: *mut c_void = std::ptr::null_mut();
            let dup_ok = DuplicateTokenEx(
                proc_token,
                TOKEN_ALL_ACCESS,
                std::ptr::null(),
                SECURITY_IMPERSONATION,
                TOKEN_PRIMARY,
                &mut dup_token,
            );
            let _ = CloseHandle(proc_token);
            if dup_ok == 0 || dup_token.is_null() {
                return None;
            }

            let sid = target_session_id;
            let set_ok = SetTokenInformation(
                dup_token,
                TOKEN_SESSION_ID_CLASS,
                (&sid as *const u32).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            );
            if set_ok == 0 {
                let _ = CloseHandle(dup_token);
                return None;
            }

            let mut si: StartupInfoW = std::mem::zeroed();
            si.cb = std::mem::size_of::<StartupInfoW>() as u32;
            si.lp_desktop = desk_w.as_mut_ptr();
            let mut pi: ProcessInformation = std::mem::zeroed();

            let created = CreateProcessAsUserW(
                dup_token,
                app_w.as_ptr(),
                cmd_w.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
                std::ptr::null(),
                std::ptr::null(),
                &si,
                &mut pi,
            );
            let _ = CloseHandle(dup_token);
            if created == 0 || pi.h_process.is_null() {
                return None;
            }
            if !pi.h_thread.is_null() {
                let _ = CloseHandle(pi.h_thread);
            }
            Some(ChildAgentProcess {
                session_id: target_session_id,
                handle: pi.h_process,
            })
        }
    }

    unsafe extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
        let _ = tracing_subscriber::fmt().with_target(false).try_init();
        let svc_name = utf16_nul("ZeroBoundService");
        // SAFETY: Registers our SCM handler with a valid NUL-terminated UTF-16 service name.
        let status_handle = unsafe {
            RegisterServiceCtrlHandlerExW(svc_name.as_ptr(), service_ctrl_handler, std::ptr::null_mut())
        };
        if status_handle.is_null() {
            return;
        }
        report_service_status(status_handle, SERVICE_START_PENDING, 0, 5_000);

        let opts = parse_cli_options(DaemonRole::SystemService);
        let keypair = LocalDeviceKeypair::generate();
        let device_id = keypair.device_id();
        let device_code = Some(derive_device_code(&device_id.0));
        let initial_pin = generate_pairing_pin();

        let desktop_bridge = Arc::new(HostDesktopBridge::new());
        let privacy_watchdog = Arc::new(PrivacyScreenWatchdog::new(PrivacyWatchdogConfig::default()));
        let wd_for_bridge = Arc::clone(&privacy_watchdog);
        desktop_bridge.set_transition_callback(Arc::new(move |_prev, next| {
            let _ = wd_for_bridge.on_secure_desktop_transition(next);
        }));

        let ipc_server = Arc::new(LocalIpcServer::new(
            DaemonRole::SystemService,
            opts.ipc_path,
            device_id,
            device_code,
            initial_pin,
            Arc::clone(&desktop_bridge),
        ));
        let controller = StandbyDaemonController::with_options(
            DaemonRole::SystemService,
            ipc_server,
            opts.signal_url,
            Arc::clone(&desktop_bridge),
            Arc::clone(&privacy_watchdog),
            opts.udp_port,
            SESSION_RECLAIM_DELAY_MS,
        );

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        // SAFETY: Read-only Win32 console session query.
        let init_sid = unsafe { WTSGetActiveConsoleSessionId() };
        let runtime_state = Arc::new(ScmRuntimeState {
            status_handle: std::sync::atomic::AtomicUsize::new(status_handle as usize),
            shutdown_tx,
            active_session_id: AtomicU32::new(init_sid),
            supervisor: std::sync::Mutex::new(Session0DesktopSupervisor::new(init_sid)),
            desktop_bridge,
            privacy_watchdog,
            wake_signal: (std::sync::Mutex::new(0), std::sync::Condvar::new()),
        });
        let _ = SCM_STATE.set(Arc::clone(&runtime_state));

        // Event-driven supervisor keeping `zb-agent.exe` alive inside the active interactive
        // console session as `NT AUTHORITY\SYSTEM` so UAC/Winlogon capture always succeeds while
        // staying well under the `< 3 wakeups/s` standby SLA (0.2 wakeups/s coarse fallback).
        let agent_shutdown_rx = shutdown_rx.clone();
        let agent_state = Arc::clone(&runtime_state);
        let supervisor_thread = std::thread::Builder::new()
            .name("zb-svc-session-sup".to_string())
            .spawn(move || {
                let mut child: Option<ChildAgentProcess> = None;
                let mut seen_gen = 0u64;
                while !*agent_shutdown_rx.borrow() {
                    // SAFETY: Pure read-only Win32 query.
                    let cur_sid = unsafe { WTSGetActiveConsoleSessionId() };
                    if cur_sid != 0xFFFF_FFFF && cur_sid != 0 {
                        agent_state.active_session_id.store(cur_sid, Ordering::Release);
                        let need_respawn = match &child {
                            Some(c) => c.session_id != cur_sid || !c.is_alive(),
                            None => true,
                        };
                        if need_respawn {
                            drop(child.take());
                            child = spawn_system_agent_in_console_session(cur_sid);
                        }
                    }
                    let (lock, cvar) = &agent_state.wake_signal;
                    if let Ok(guard) = lock.lock() {
                        if *guard == seen_gen && !*agent_shutdown_rx.borrow() {
                            let (after, _) = cvar
                                .wait_timeout(guard, std::time::Duration::from_secs(5))
                                .unwrap_or_else(|e| e.into_inner());
                            seen_gen = *after;
                        } else {
                            seen_gen = *guard;
                        }
                    }
                }
                drop(child);
            })
            .ok();

        report_service_status(status_handle, SERVICE_RUNNING, 0, 0);
        if let Ok(rt) = build_standby_runtime() {
            let _ = rt.block_on(controller.run_event_loop(shutdown_rx, false));
        }
        let _ = runtime_state.shutdown_tx.send(true);
        runtime_state.notify_supervisor();
        if let Some(h) = supervisor_thread {
            let _ = h.join();
        }
        report_service_status(status_handle, SERVICE_STOPPED, 0, 0);
    }

    pub fn run_windows_service_or_console() -> Result<(), DaemonError> {
        let mut svc_name = utf16_nul("ZeroBoundService");
        let table = [
            ServiceTableEntryW {
                lp_service_name: svc_name.as_mut_ptr(),
                lp_service_proc: Some(service_main),
            },
            ServiceTableEntryW {
                lp_service_name: std::ptr::null_mut(),
                lp_service_proc: None,
            },
        ];
        // SAFETY: `table` is a null-terminated `SERVICE_TABLE_ENTRYW` array pointing to live UTF-16.
        let ok = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
        if ok != 0 {
            return Ok(());
        }
        // SAFETY: Reads thread-local Win32 error code immediately after failed SCM call.
        let err = unsafe { GetLastError() };
        if err == ERROR_FAILED_SERVICE_CONTROLLER_CONNECT {
            // Started interactively from CLI / test harness rather than SCM: run normal loop.
            return run_daemon_with_role(DaemonRole::SystemService);
        }
        Err(DaemonError::Io(std::io::Error::from_raw_os_error(err as i32)))
    }
}
