use std::ffi::c_void;
use thiserror::Error;
use zb_proto::NetPathType;

#[derive(Debug, Error)]
pub enum FfiError {
    #[error("session {0} not found")]
    SessionNotFound(u64),
    #[error("invalid native surface handle")]
    InvalidSurfaceHandle,
    #[error("connection failed: {0}")]
    ConnectFailed(String),
    #[error("input queue full")]
    InputQueueFull,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZbCodecType {
    Auto = 0,
    H264 = 1,
    Hevc = 2,
    Av1 = 3,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZbLinkBadge {
    LanDirect = 0,
    Ipv6P2p = 1,
    NatPunchP2p = 2,
    RelayFallback = 3,
}

impl From<NetPathType> for ZbLinkBadge {
    fn from(path: NetPathType) -> Self {
        match path {
            NetPathType::LanDirect => Self::LanDirect,
            NetPathType::WanIpv6Direct => Self::Ipv6P2p,
            NetPathType::WanPortMapDirect
            | NetPathType::WanStunConeP2p
            | NetPathType::WanSymmetricP2p => Self::NatPunchP2p,
            NetPathType::WanRelayFallback => Self::RelayFallback,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ZbStreamConfig {
    pub host_id: String,
    pub target_addr: String,
    pub port: u16,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub prefer_codec: ZbCodecType,
    pub chroma_444: bool,
    pub use_virtual_display: bool,
    pub audio_enabled: bool,
}

#[derive(Debug, Clone, Copy)]
pub enum ZbInputEvent {
    MouseAbs { norm_x: u32, norm_y: u32 },
    MouseRel { dx: i16, dy: i16 },
    MouseButton { button: u8, pressed: bool },
    MouseWheel { delta_x: i16, delta_y: i16 },
    Key { hid_scancode: u32, pressed: bool, modifiers: u8 },
    Gamepad {
        slot_index: u8,
        buttons: u32,
        lt: u16,
        rt: u16,
        lx: i16,
        ly: i16,
        rx: i16,
        ry: i16,
    },
}

#[derive(Debug, Clone, Copy)]
pub struct ZbSessionMetrics {
    pub session_id: u64,
    pub link_badge: ZbLinkBadge,
    pub rtt_ms: f32,
    pub pipeline_latency_ms: f32,
    pub fps: f32,
    pub bitrate_kbps: u32,
    pub packet_loss_pct: f32,
}

#[async_trait::async_trait]
pub trait ClientRuntimeBridge: Send + Sync {
    async fn connect_host(&self, config: ZbStreamConfig, pin_code: Option<String>) -> Result<u64, FfiError>;
    fn attach_native_surface(&self, session_id: u64, native_handle: *mut c_void) -> Result<(), FfiError>;
    fn push_input_event(&self, session_id: u64, event: ZbInputEvent) -> Result<(), FfiError>;
    fn disconnect_host(&self, session_id: u64) -> Result<(), FfiError>;
}
