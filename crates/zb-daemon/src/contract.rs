use thiserror::Error;
use zb_proto::{DeviceCode9, DeviceId, NetPathType, ZbIpcHeader};

pub const STANDBY_RAM_BUDGET_BYTES: u64 = 15 * 1024 * 1024;
pub const UI_DETACH_EXIT_DEADLINE_MS: u64 = 1000;
pub const PRIVACY_HEARTBEAT_TIMEOUT_MS: u64 = 5000;
pub const PRIVACY_FORCE_RESTORE_MAX_MS: u64 = 500;
pub const METRICS_PUSH_INTERVAL_MS: u64 = 500;

#[derive(Debug, Error)]
pub enum DaemonError {
    #[error("IPC framing error: {0}")]
    Ipc(#[from] zb_proto::ProtoError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("unauthorized local IPC peer")]
    UnauthorizedIpcPeer,
    #[error("service privilege operation failed: {0}")]
    PrivilegeError(String),
    #[error("unsupported platform")]
    UnsupportedPlatform,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonRole {
    SystemService = 0, // zb-service (Session 0 / root helper)
    UserAgent = 1,     // zb-agent (User interactive session)
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopKind {
    DefaultUser = 0,
    WinlogonLock = 1,
    UacSecure = 2,
}

#[derive(Debug, Clone)]
pub struct HostConfig {
    pub listen_port: u16,
    pub max_bitrate_kbps: u32,
    pub allow_unattended: bool,
    pub lan_only_offline: bool,
}

#[derive(Debug, Clone)]
pub struct AgentStatusSnapshot {
    pub device_id: DeviceId,
    pub device_code: Option<DeviceCode9>,
    pub current_pin: String,
    pub active_sessions: u32,
    pub lan_only_offline: bool,
    pub signal_connected: bool,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TelemetrySnapshot {
    pub rtt_us: u32,
    pub encode_us: u32,
    pub decode_us: u32,
    pub bitrate_kbps: u32,
    pub fps_x10: u16,
    pub loss_permille: u16,
    pub path_tier: u8,
    pub idle_0fps: u8,
    pub privacy_active: u8,
    pub reserved0: u8,
    pub timestamp_us: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrivacyWatchdogConfig {
    pub heartbeat_timeout_ms: u64,
    pub force_restore_max_ms: u64,
    pub cad_emergency_exit_count: u8,
}

impl Default for PrivacyWatchdogConfig {
    fn default() -> Self {
        Self {
            heartbeat_timeout_ms: PRIVACY_HEARTBEAT_TIMEOUT_MS,
            force_restore_max_ms: PRIVACY_FORCE_RESTORE_MAX_MS,
            cad_emergency_exit_count: 3,
        }
    }
}

pub trait DaemonIpcServer: Send + Sync {
    fn endpoint_name(&self) -> &str;
    fn verify_peer_pid(&self, pid: u32) -> Result<(), DaemonError>;
    fn handle_frame(&self, header: &ZbIpcHeader, payload: &[u8]) -> Result<Vec<u8>, DaemonError>;
}

pub trait SessionDesktopBridge: Send + Sync {
    fn active_desktop(&self) -> Result<DesktopKind, DaemonError>;
    fn switch_and_restore(&self, path: NetPathType) -> Result<(), DaemonError>;
    fn send_sas_cad(&self) -> Result<(), DaemonError>;
}
