//! Flutter Rust Bridge v2 (`#[cfg(feature = "frb-v2")]`) ergonomic binding layer.
//!
//! Exposes clean, owned FRB v2-compatible types and functions for `apps/zb-ui` (transparent HUD
//! & session controls) while keeping all video frames strictly on the native zero-copy surface
//! path (`attach_native_surface_addr` hands off raw OS surface pointer addresses; NEVER
//! `FlutterTexture` pixel buffers).

// `flutter_rust_bridge::frb` expands an internal `cfg(frb_expand)` attribute used by FRB codegen.
#![allow(unexpected_cfgs)]

use std::sync::{Arc, OnceLock};

use flutter_rust_bridge::frb;

use crate::contract::{
    ClientRuntimeBridge, ZbCodecType, ZbInputEvent, ZbLinkBadge, ZbSessionMetrics, ZbStreamConfig,
};
use crate::imp::ipc_client::{
    DaemonStatusSnapshot, LocalDaemonIpcClient, DEFAULT_UI_DETACH_DEADLINE_MS,
};
use crate::imp::session::ZbClientRuntime;

static GLOBAL_FRB_RUNTIME: OnceLock<Arc<ZbClientRuntime>> = OnceLock::new();

fn global_runtime() -> &'static Arc<ZbClientRuntime> {
    GLOBAL_FRB_RUNTIME.get_or_init(|| Arc::new(ZbClientRuntime::new()))
}

/// FRB v2 mirror of `ZbCodecType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrbCodecType {
    Auto,
    H264,
    Hevc,
    Av1,
}

impl From<FrbCodecType> for ZbCodecType {
    fn from(v: FrbCodecType) -> Self {
        match v {
            FrbCodecType::Auto => Self::Auto,
            FrbCodecType::H264 => Self::H264,
            FrbCodecType::Hevc => Self::Hevc,
            FrbCodecType::Av1 => Self::Av1,
        }
    }
}

/// FRB v2 mirror of `ZbLinkBadge` for top-bar link status badge rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrbLinkBadge {
    LanDirect,
    Ipv6P2p,
    NatPunchP2p,
    RelayFallback,
}

impl From<ZbLinkBadge> for FrbLinkBadge {
    fn from(v: ZbLinkBadge) -> Self {
        match v {
            ZbLinkBadge::LanDirect => Self::LanDirect,
            ZbLinkBadge::Ipv6P2p => Self::Ipv6P2p,
            ZbLinkBadge::NatPunchP2p => Self::NatPunchP2p,
            ZbLinkBadge::RelayFallback => Self::RelayFallback,
        }
    }
}

/// FRB v2 mirror of `ZbStreamConfig`.
#[derive(Debug, Clone)]
pub struct FrbStreamConfig {
    pub host_id: String,
    pub target_addr: String,
    pub port: u16,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub prefer_codec: FrbCodecType,
    pub chroma_444: bool,
    pub use_virtual_display: bool,
    pub audio_enabled: bool,
}

impl From<FrbStreamConfig> for ZbStreamConfig {
    fn from(c: FrbStreamConfig) -> Self {
        Self {
            host_id: c.host_id,
            target_addr: c.target_addr,
            port: c.port,
            width: c.width,
            height: c.height,
            fps: c.fps,
            bitrate_kbps: c.bitrate_kbps,
            prefer_codec: c.prefer_codec.into(),
            chroma_444: c.chroma_444,
            use_virtual_display: c.use_virtual_display,
            audio_enabled: c.audio_enabled,
        }
    }
}

/// FRB v2 mirror of `ZbInputEvent`.
#[derive(Debug, Clone, Copy)]
pub enum FrbInputEvent {
    MouseAbs {
        norm_x: u32,
        norm_y: u32,
    },
    MouseRel {
        dx: i16,
        dy: i16,
    },
    MouseButton {
        button: u8,
        pressed: bool,
    },
    MouseWheel {
        delta_x: i16,
        delta_y: i16,
    },
    Key {
        hid_scancode: u32,
        pressed: bool,
        modifiers: u8,
    },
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

impl From<FrbInputEvent> for ZbInputEvent {
    fn from(e: FrbInputEvent) -> Self {
        match e {
            FrbInputEvent::MouseAbs { norm_x, norm_y } => Self::MouseAbs { norm_x, norm_y },
            FrbInputEvent::MouseRel { dx, dy } => Self::MouseRel { dx, dy },
            FrbInputEvent::MouseButton { button, pressed } => {
                Self::MouseButton { button, pressed }
            }
            FrbInputEvent::MouseWheel { delta_x, delta_y } => {
                Self::MouseWheel { delta_x, delta_y }
            }
            FrbInputEvent::Key {
                hid_scancode,
                pressed,
                modifiers,
            } => Self::Key {
                hid_scancode,
                pressed,
                modifiers,
            },
            FrbInputEvent::Gamepad {
                slot_index,
                buttons,
                lt,
                rt,
                lx,
                ly,
                rx,
                ry,
            } => Self::Gamepad {
                slot_index,
                buttons,
                lt,
                rt,
                lx,
                ly,
                rx,
                ry,
            },
        }
    }
}

/// FRB v2 mirror of `ZbSessionMetrics`.
#[derive(Debug, Clone, Copy)]
pub struct FrbSessionMetrics {
    pub session_id: u64,
    pub link_badge: FrbLinkBadge,
    pub rtt_ms: f32,
    pub pipeline_latency_ms: f32,
    pub fps: f32,
    pub bitrate_kbps: u32,
    pub packet_loss_pct: f32,
}

impl From<ZbSessionMetrics> for FrbSessionMetrics {
    fn from(m: ZbSessionMetrics) -> Self {
        Self {
            session_id: m.session_id,
            link_badge: m.link_badge.into(),
            rtt_ms: m.rtt_ms,
            pipeline_latency_ms: m.pipeline_latency_ms,
            fps: m.fps,
            bitrate_kbps: m.bitrate_kbps,
            packet_loss_pct: m.packet_loss_pct,
        }
    }
}

/// FRB v2 mirror of local daemon status fetched via 16-byte binary IPC (`StatusSnapshot`).
#[derive(Debug, Clone)]
pub struct FrbDaemonStatus {
    pub device_id: Vec<u8>,
    pub device_code_9: Option<u32>,
    pub current_pin: String,
    pub active_sessions: u32,
    pub lan_only_offline: bool,
    pub signal_connected: bool,
}

impl From<DaemonStatusSnapshot> for FrbDaemonStatus {
    fn from(s: DaemonStatusSnapshot) -> Self {
        Self {
            device_id: s.device_id.0.to_vec(),
            device_code_9: s.device_code.map(|c| c.0),
            current_pin: s.current_pin,
            active_sessions: s.active_sessions,
            lan_only_offline: s.lan_only_offline,
            signal_connected: s.signal_connected,
        }
    }
}

/// Connects to a remote ZeroBound host and returns the allocated `session_id`.
#[frb]
pub async fn connect_host(
    config: FrbStreamConfig,
    pin_code: Option<String>,
) -> Result<u64, String> {
    global_runtime()
        .connect_host(config.into(), pin_code)
        .await
        .map_err(|e| e.to_string())
}

/// Atomically binds a platform-native zero-copy rendering surface handle address
/// (`HWND`/`IDCompositionVisual*`, `CAMetalLayer*`, or `ANativeWindow*`) to `session_id`.
#[frb(sync)]
pub fn attach_native_surface_addr(session_id: u64, native_handle_addr: usize) -> Result<(), String> {
    global_runtime()
        .attach_native_surface_addr(session_id, native_handle_addr)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Atomically detaches the native rendering surface from `session_id`.
#[frb(sync)]
pub fn detach_native_surface(session_id: u64) -> Result<(), String> {
    global_runtime()
        .detach_native_surface(session_id)
        .map_err(|e| e.to_string())
}

/// Pushes a realtime input event into the session's lock-free SPSC `0x03` ring buffer.
#[frb(sync)]
pub fn push_input_event(session_id: u64, event: FrbInputEvent) -> Result<(), String> {
    global_runtime()
        .push_input_event(session_id, event.into())
        .map_err(|e| e.to_string())
}

/// Reads the wait-free session metrics snapshot for HUD and top-bar link badge display.
#[frb(sync)]
pub fn get_session_metrics(session_id: u64) -> Result<FrbSessionMetrics, String> {
    global_runtime()
        .get_session_metrics(session_id)
        .map(FrbSessionMetrics::from)
        .map_err(|e| e.to_string())
}

/// Disconnects `session_id`, releases all pressed keys, and frees session resources.
#[frb(sync)]
pub fn disconnect_host(session_id: u64) -> Result<(), String> {
    global_runtime()
        .disconnect_host(session_id)
        .map_err(|e| e.to_string())
}

/// Enables or disables Host Privacy Mode (`0=Off`, `1=DisplayOff`, `2=Screensaver`) and
/// screensaver style (`0=ObsidianShield`, `1=SystemMaintenance`, `2=FocusWave`, `3=CustomImage`).
#[frb(sync)]
pub fn set_privacy_mode(
    session_id: u64,
    mode: u8,
    style: u8,
    block_local_input: bool,
) -> Result<u16, String> {
    let parsed_mode = zb_proto::PrivacyMode::from_u8(mode)
        .ok_or_else(|| format!("invalid privacy mode: {mode}"))?;
    let parsed_style = zb_proto::PrivacyScreensaverStyle::from_u8(style)
        .ok_or_else(|| format!("invalid privacy screensaver style: {style}"))?;
    global_runtime()
        .set_privacy_mode(session_id, parsed_mode, parsed_style, block_local_input)
        .map_err(|e| e.to_string())
}

/// Enables or disables Client -> Host `0x02` microphone uplink on `session_id`.
#[frb(sync)]
pub fn set_mic_enabled(session_id: u64, enabled: bool) -> Result<(), String> {
    global_runtime()
        .set_mic_enabled(session_id, enabled)
        .map_err(|e| e.to_string())
}

/// Pushes 48 kHz mono/stereo `f32` microphone PCM into the session's lock-free SPSC `0x02` uplink ring.
#[frb(sync)]
pub fn push_mic_pcm_f32(session_id: u64, channels: u8, samples: Vec<f32>) -> Result<u32, String> {
    global_runtime()
        .push_mic_pcm_f32(session_id, channels, &samples)
        .map(|n| n as u32)
        .map_err(|e| e.to_string())
}

/// Queries the local `zb-agent` daemon status over the 16-byte binary IPC socket/pipe.
#[frb]
pub async fn query_local_daemon_status(
    custom_endpoint: Option<String>,
) -> Result<FrbDaemonStatus, String> {
    let mut client = connect_ipc_endpoint(custom_endpoint).await?;
    client
        .get_status()
        .await
        .map(FrbDaemonStatus::from)
        .map_err(|e| e.to_string())
}

/// Sends `UI_DETACH` to local `zb-agent` before closing the desktop UI process and returns the
/// daemon-enforced effective exit deadline in milliseconds.
#[frb]
pub async fn notify_ui_detach(custom_endpoint: Option<String>) -> Result<u32, String> {
    let mut client = connect_ipc_endpoint(custom_endpoint).await?;
    client
        .send_ui_detach(std::process::id(), DEFAULT_UI_DETACH_DEADLINE_MS)
        .await
        .map(|ack| ack.effective_deadline_ms)
        .map_err(|e| e.to_string())
}

async fn connect_ipc_endpoint(
    custom_endpoint: Option<String>,
) -> Result<LocalDaemonIpcClient, String> {
    match custom_endpoint {
        Some(path) => {
            #[cfg(unix)]
            {
                LocalDaemonIpcClient::connect_unix(path)
                    .await
                    .map_err(|e| e.to_string())
            }
            #[cfg(windows)]
            {
                LocalDaemonIpcClient::connect_named_pipe(&path)
                    .await
                    .map_err(|e| e.to_string())
            }
        }
        None => LocalDaemonIpcClient::connect_default()
            .await
            .map_err(|e| e.to_string()),
    }
}
