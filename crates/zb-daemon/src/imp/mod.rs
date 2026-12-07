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
    let privacy_watchdog = Arc::new(PrivacyScreenWatchdog::new(PrivacyWatchdogConfig::default()));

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
    run_daemon_with_role(DaemonRole::SystemService)
}
