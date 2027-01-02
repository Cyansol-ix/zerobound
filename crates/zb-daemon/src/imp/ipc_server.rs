//! Pure binary local IPC server (`16B ZbIpcHeader` + compact LE binary payloads, zero JSON).
//!
//! - macOS / Unix: `UnixListener` bound at `$TMPDIR/zb-agent-<uid>.sock` (or configured path)
//!   with `chmod 0600` (`libc::chmod`) and peer verification via `LOCAL_PEERPID` + `getpeereid`.
//! - Windows: Named Pipe endpoints `\\.\pipe\zerobound-ipc-v1` (`zb-agent`) and
//!   `\\.\pipe\zerobound-svc-v1` (`zb-service`) with peer PID validation.

use crate::contract::{
    AgentStatusSnapshot, DaemonError, DaemonIpcServer, DaemonRole, DesktopKind, HostConfig,
    SessionDesktopBridge, TelemetrySnapshot, UI_DETACH_EXIT_DEADLINE_MS,
};
use crate::imp::desktop_bridge::{HostDesktopBridge, desktop_kind_from_u8, net_path_from_u8};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use zb_proto::{
    DEFAULT_MEDIA_UDP_PORT, DeviceCode9, DeviceId, IPC_MAX_PAYLOAD_BYTES, IpcMsgType,
    NetPathType, ProtoError, SliceReader, SliceWriter, ZbIpcHeader, write_ipc_frame,
};

#[cfg(unix)]
use zb_proto::{MAC_IPC_SOCK_PREFIX, parse_ipc_header};

#[cfg(target_os = "windows")]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(target_os = "windows")]
use tokio::net::windows::named_pipe::ServerOptions;
#[cfg(target_os = "windows")]
use zb_proto::{WIN_IPC_PIPE_NAME, WIN_SVC_PIPE_NAME, parse_ipc_header};

#[cfg(unix)]
use std::ffi::CString;
#[cfg(target_os = "macos")]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};

/// Fixed 16-byte IPC header wire length.
pub const IPC_HEADER_BYTES: usize = 16;
/// Fixed 8-byte `Ping` payload length (`timestamp_us: u64` LE).
pub const IPC_PING_PAYLOAD_BYTES: usize = 8;
/// Fixed 8-byte `StartHostCtrl` (`HostConfig`) payload length.
pub const IPC_HOST_CONFIG_BYTES: usize = 8;
/// Fixed 8-byte `SessionDecision` payload length.
pub const IPC_SESSION_DECISION_BYTES: usize = 8;
/// Fixed 8-byte `UiDetach` payload length.
pub const IPC_UI_DETACH_BYTES: usize = 8;
/// Fixed 32-byte `MetricsPush` (`TelemetrySnapshot`) payload length.
pub const IPC_TELEMETRY_SNAPSHOT_BYTES: usize = 32;
/// Fixed 4-byte `SecureDesktopEvt` payload length.
pub const IPC_SECURE_DESKTOP_EVT_BYTES: usize = 4;

/// Maximum UTF-8 byte length for PIN in `StatusSnapshot`.
pub const MAX_IPC_PIN_BYTES: usize = 64;
/// Maximum UTF-8 byte length for peer alias in `SessionRequest`.
pub const MAX_IPC_ALIAS_BYTES: usize = 128;

/// `ZbIpcHeader.flags` bit indicating a server acknowledgement/response frame.
pub const IPC_FLAG_ACK: u8 = 0x01;

/// `SecureDesktopEvtMsg.flags` bit requesting desktop switch & restore.
pub const SECURE_DESKTOP_FLAG_RESTORE: u16 = 0x0001;
/// `SecureDesktopEvtMsg.flags` bit requesting privileged SAS (`Ctrl+Alt+Del`).
pub const SECURE_DESKTOP_FLAG_SEND_SAS: u16 = 0x0002;

/// Converts a raw `u16` wire code into [`IpcMsgType`].
#[inline]
pub const fn ipc_msg_type_from_u16(raw: u16) -> Option<IpcMsgType> {
    match raw {
        0x0001 => Some(IpcMsgType::Ping),
        0x0002 => Some(IpcMsgType::GetStatusReq),
        0x0003 => Some(IpcMsgType::StatusSnapshot),
        0x0010 => Some(IpcMsgType::StartHostCtrl),
        0x0011 => Some(IpcMsgType::SessionRequest),
        0x0012 => Some(IpcMsgType::SessionDecision),
        0x0020 => Some(IpcMsgType::UiDetach),
        0x0030 => Some(IpcMsgType::MetricsPush),
        0x0101 => Some(IpcMsgType::SecureDesktopEvt),
        _ => None,
    }
}

/// Verified OS-level peer credentials extracted from a local IPC connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerCredentials {
    pub pid: u32,
    pub uid: u32,
    pub gid: u32,
}

/// Binary payload for [`IpcMsgType::SessionRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRequestMsg {
    pub session_id: u32,
    pub peer_device_id: DeviceId,
    pub net_path_tier: NetPathType,
    pub unattended: bool,
    pub alias: String,
}

/// Binary payload for [`IpcMsgType::SessionDecision`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionDecisionMsg {
    pub session_id: u32,
    pub accepted: bool,
    pub enable_privacy_screen: bool,
}

/// Binary payload for [`IpcMsgType::UiDetach`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiDetachMsg {
    pub ui_pid: u32,
    pub exit_deadline_ms: u32,
}

/// Binary payload for [`IpcMsgType::SecureDesktopEvt`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecureDesktopEvtMsg {
    pub desktop_kind: DesktopKind,
    pub net_path_tier: NetPathType,
    pub flags: u16,
}

/// Computes the canonical platform IPC endpoint path/name for `role`.
///
/// - Unix/macOS: `$TMPDIR/zb-agent-<uid>.sock` (or `$TMPDIR/zb-service-<uid>.sock`)
/// - Windows: `\\.\pipe\zerobound-ipc-v1` / `\\.\pipe\zerobound-svc-v1`
pub fn default_ipc_endpoint(role: DaemonRole) -> String {
    #[cfg(unix)]
    {
        // SAFETY: `libc::getuid()` is a thread-safe POSIX syscall with no preconditions.
        let uid = unsafe { libc::getuid() };
        let tmp_dir = std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
        let trimmed = tmp_dir.trim_end_matches('/');
        let base = if trimmed.is_empty() { "/tmp" } else { trimmed };
        let prefix = match role {
            DaemonRole::UserAgent => MAC_IPC_SOCK_PREFIX,
            DaemonRole::SystemService => "zb-service",
        };
        format!("{base}/{prefix}-{uid}.sock")
    }
    #[cfg(target_os = "windows")]
    {
        match role {
            DaemonRole::UserAgent => WIN_IPC_PIPE_NAME.to_string(),
            DaemonRole::SystemService => WIN_SVC_PIPE_NAME.to_string(),
        }
    }
}

// ============================================================================
// Compact Little-Endian Binary Codec (Zero JSON)
// ============================================================================

/// Encodes a `Ping` payload (8B LE `timestamp_us`).
#[inline]
pub fn encode_ping_payload(timestamp_us: u64) -> [u8; IPC_PING_PAYLOAD_BYTES] {
    timestamp_us.to_le_bytes()
}

/// Decodes a `Ping` payload (8B LE `timestamp_us`).
pub fn decode_ping_payload(payload: &[u8]) -> Result<u64, DaemonError> {
    if payload.len() < IPC_PING_PAYLOAD_BYTES {
        return Err(DaemonError::Ipc(ProtoError::BufferTooSmall {
            expected: IPC_PING_PAYLOAD_BYTES,
            actual: payload.len(),
        }));
    }
    let mut r = SliceReader::new(payload);
    Ok(r.read_u64_le()?)
}

/// Encodes [`AgentStatusSnapshot`] into compact little-endian binary format.
pub fn encode_status_snapshot(snapshot: &AgentStatusSnapshot) -> Result<Vec<u8>, DaemonError> {
    let pin_bytes = snapshot.current_pin.as_bytes();
    if pin_bytes.len() > MAX_IPC_PIN_BYTES {
        return Err(DaemonError::Ipc(ProtoError::PayloadTooLarge {
            len: pin_bytes.len(),
            max: MAX_IPC_PIN_BYTES,
        }));
    }
    let total = 16 + 1 + 4 + 4 + 1 + 2 + pin_bytes.len();
    let mut out = vec![0u8; total];
    let mut w = SliceWriter::new(&mut out);
    w.write_bytes(&snapshot.device_id.0)?;
    match snapshot.device_code {
        Some(code) => {
            w.write_u8(1)?;
            w.write_u32_le(code.0)?;
        }
        None => {
            w.write_u8(0)?;
            w.write_u32_le(0)?;
        }
    }
    w.write_u32_le(snapshot.active_sessions)?;
    let mut flags = 0u8;
    if snapshot.lan_only_offline {
        flags |= 0x01;
    }
    if snapshot.signal_connected {
        flags |= 0x02;
    }
    w.write_u8(flags)?;
    w.write_u16_le(pin_bytes.len() as u16)?;
    w.write_bytes(pin_bytes)?;
    Ok(out)
}

/// Decodes [`AgentStatusSnapshot`] from compact little-endian binary format.
pub fn decode_status_snapshot(payload: &[u8]) -> Result<AgentStatusSnapshot, DaemonError> {
    let mut r = SliceReader::new(payload);
    let dev_bytes = r.read_bytes(16)?;
    let mut device_id = [0u8; 16];
    device_id.copy_from_slice(dev_bytes);
    let has_code = r.read_u8()?;
    let raw_code = r.read_u32_le()?;
    let device_code = if has_code != 0 {
        Some(DeviceCode9(raw_code))
    } else {
        None
    };
    let active_sessions = r.read_u32_le()?;
    let flags = r.read_u8()?;
    let pin_len = r.read_u16_le()? as usize;
    if pin_len > MAX_IPC_PIN_BYTES {
        return Err(DaemonError::Ipc(ProtoError::PayloadTooLarge {
            len: pin_len,
            max: MAX_IPC_PIN_BYTES,
        }));
    }
    let pin_slice = r.read_bytes(pin_len)?;
    let current_pin = std::str::from_utf8(pin_slice)
        .map_err(|_| DaemonError::Ipc(ProtoError::InvalidSlot(0)))?
        .to_string();

    Ok(AgentStatusSnapshot {
        device_id: DeviceId(device_id),
        device_code,
        current_pin,
        active_sessions,
        lan_only_offline: (flags & 0x01) != 0,
        signal_connected: (flags & 0x02) != 0,
    })
}

/// Encodes [`HostConfig`] into 8-byte compact little-endian binary format.
pub fn encode_host_config(cfg: &HostConfig) -> [u8; IPC_HOST_CONFIG_BYTES] {
    let mut out = [0u8; IPC_HOST_CONFIG_BYTES];
    out[0..2].copy_from_slice(&cfg.listen_port.to_le_bytes());
    out[2..6].copy_from_slice(&cfg.max_bitrate_kbps.to_le_bytes());
    let mut flags = 0u8;
    if cfg.allow_unattended {
        flags |= 0x01;
    }
    if cfg.lan_only_offline {
        flags |= 0x02;
    }
    out[6] = flags;
    out[7] = 0;
    out
}

/// Decodes [`HostConfig`] from 8-byte compact little-endian binary format.
pub fn decode_host_config(payload: &[u8]) -> Result<HostConfig, DaemonError> {
    if payload.len() < IPC_HOST_CONFIG_BYTES {
        return Err(DaemonError::Ipc(ProtoError::BufferTooSmall {
            expected: IPC_HOST_CONFIG_BYTES,
            actual: payload.len(),
        }));
    }
    let mut r = SliceReader::new(payload);
    let listen_port = r.read_u16_le()?;
    let max_bitrate_kbps = r.read_u32_le()?;
    let flags = r.read_u8()?;
    let _reserved = r.read_u8()?;
    Ok(HostConfig {
        listen_port,
        max_bitrate_kbps,
        allow_unattended: (flags & 0x01) != 0,
        lan_only_offline: (flags & 0x02) != 0,
    })
}

/// Encodes [`SessionRequestMsg`] into compact little-endian binary format.
pub fn encode_session_request(req: &SessionRequestMsg) -> Result<Vec<u8>, DaemonError> {
    let alias_bytes = req.alias.as_bytes();
    if alias_bytes.len() > MAX_IPC_ALIAS_BYTES {
        return Err(DaemonError::Ipc(ProtoError::PayloadTooLarge {
            len: alias_bytes.len(),
            max: MAX_IPC_ALIAS_BYTES,
        }));
    }
    let mut out = vec![0u8; 4 + 16 + 1 + 1 + 2 + alias_bytes.len()];
    let mut w = SliceWriter::new(&mut out);
    w.write_u32_le(req.session_id)?;
    w.write_bytes(&req.peer_device_id.0)?;
    w.write_u8(req.net_path_tier as u8)?;
    w.write_u8(u8::from(req.unattended))?;
    w.write_u16_le(alias_bytes.len() as u16)?;
    w.write_bytes(alias_bytes)?;
    Ok(out)
}

/// Decodes [`SessionRequestMsg`] from compact little-endian binary format.
pub fn decode_session_request(payload: &[u8]) -> Result<SessionRequestMsg, DaemonError> {
    let mut r = SliceReader::new(payload);
    let session_id = r.read_u32_le()?;
    let peer_slice = r.read_bytes(16)?;
    let mut peer_id = [0u8; 16];
    peer_id.copy_from_slice(peer_slice);
    let raw_tier = r.read_u8()?;
    let net_path_tier =
        net_path_from_u8(raw_tier).ok_or(DaemonError::Ipc(ProtoError::UnknownChannel(raw_tier)))?;
    let unattended = r.read_u8()? != 0;
    let alias_len = r.read_u16_le()? as usize;
    if alias_len > MAX_IPC_ALIAS_BYTES {
        return Err(DaemonError::Ipc(ProtoError::PayloadTooLarge {
            len: alias_len,
            max: MAX_IPC_ALIAS_BYTES,
        }));
    }
    let alias_slice = r.read_bytes(alias_len)?;
    let alias = std::str::from_utf8(alias_slice)
        .map_err(|_| DaemonError::Ipc(ProtoError::InvalidSlot(session_id)))?
        .to_string();
    Ok(SessionRequestMsg {
        session_id,
        peer_device_id: DeviceId(peer_id),
        net_path_tier,
        unattended,
        alias,
    })
}

/// Encodes [`SessionDecisionMsg`] into 8-byte compact little-endian binary format.
pub fn encode_session_decision(msg: &SessionDecisionMsg) -> [u8; IPC_SESSION_DECISION_BYTES] {
    let mut out = [0u8; IPC_SESSION_DECISION_BYTES];
    out[0..4].copy_from_slice(&msg.session_id.to_le_bytes());
    out[4] = u8::from(msg.accepted);
    out[5] = u8::from(msg.enable_privacy_screen);
    out[6..8].copy_from_slice(&0u16.to_le_bytes());
    out
}

/// Decodes [`SessionDecisionMsg`] from 8-byte compact little-endian binary format.
pub fn decode_session_decision(payload: &[u8]) -> Result<SessionDecisionMsg, DaemonError> {
    if payload.len() < IPC_SESSION_DECISION_BYTES {
        return Err(DaemonError::Ipc(ProtoError::BufferTooSmall {
            expected: IPC_SESSION_DECISION_BYTES,
            actual: payload.len(),
        }));
    }
    let mut r = SliceReader::new(payload);
    let session_id = r.read_u32_le()?;
    let accepted = r.read_u8()? != 0;
    let enable_privacy_screen = r.read_u8()? != 0;
    let _reserved = r.read_u16_le()?;
    Ok(SessionDecisionMsg {
        session_id,
        accepted,
        enable_privacy_screen,
    })
}

/// Encodes [`UiDetachMsg`] into 8-byte compact little-endian binary format.
pub fn encode_ui_detach(msg: &UiDetachMsg) -> [u8; IPC_UI_DETACH_BYTES] {
    let mut out = [0u8; IPC_UI_DETACH_BYTES];
    out[0..4].copy_from_slice(&msg.ui_pid.to_le_bytes());
    out[4..8].copy_from_slice(&msg.exit_deadline_ms.to_le_bytes());
    out
}

/// Decodes [`UiDetachMsg`] from 8-byte compact little-endian binary format (or empty payload).
pub fn decode_ui_detach(payload: &[u8]) -> Result<UiDetachMsg, DaemonError> {
    if payload.is_empty() {
        return Ok(UiDetachMsg {
            ui_pid: 0,
            exit_deadline_ms: UI_DETACH_EXIT_DEADLINE_MS as u32,
        });
    }
    if payload.len() < IPC_UI_DETACH_BYTES {
        return Err(DaemonError::Ipc(ProtoError::BufferTooSmall {
            expected: IPC_UI_DETACH_BYTES,
            actual: payload.len(),
        }));
    }
    let mut r = SliceReader::new(payload);
    let ui_pid = r.read_u32_le()?;
    let exit_deadline_ms = r.read_u32_le()?;
    Ok(UiDetachMsg {
        ui_pid,
        exit_deadline_ms,
    })
}

/// Encodes [`TelemetrySnapshot`] into exact 32-byte compact little-endian binary format.
pub fn encode_telemetry_snapshot(snap: &TelemetrySnapshot) -> [u8; IPC_TELEMETRY_SNAPSHOT_BYTES] {
    let mut out = [0u8; IPC_TELEMETRY_SNAPSHOT_BYTES];
    out[0..4].copy_from_slice(&snap.rtt_us.to_le_bytes());
    out[4..8].copy_from_slice(&snap.encode_us.to_le_bytes());
    out[8..12].copy_from_slice(&snap.decode_us.to_le_bytes());
    out[12..16].copy_from_slice(&snap.bitrate_kbps.to_le_bytes());
    out[16..18].copy_from_slice(&snap.fps_x10.to_le_bytes());
    out[18..20].copy_from_slice(&snap.loss_permille.to_le_bytes());
    out[20] = snap.path_tier;
    out[21] = snap.idle_0fps;
    out[22] = snap.privacy_active;
    out[23] = snap.reserved0;
    out[24..32].copy_from_slice(&snap.timestamp_us.to_le_bytes());
    out
}

/// Decodes [`TelemetrySnapshot`] from exact 32-byte compact little-endian binary format.
pub fn decode_telemetry_snapshot(payload: &[u8]) -> Result<TelemetrySnapshot, DaemonError> {
    if payload.len() < IPC_TELEMETRY_SNAPSHOT_BYTES {
        return Err(DaemonError::Ipc(ProtoError::BufferTooSmall {
            expected: IPC_TELEMETRY_SNAPSHOT_BYTES,
            actual: payload.len(),
        }));
    }
    if payload.len() > IPC_TELEMETRY_SNAPSHOT_BYTES {
        return Err(DaemonError::Ipc(ProtoError::PayloadTooLarge {
            len: payload.len(),
            max: IPC_TELEMETRY_SNAPSHOT_BYTES,
        }));
    }
    let mut r = SliceReader::new(payload);
    Ok(TelemetrySnapshot {
        rtt_us: r.read_u32_le()?,
        encode_us: r.read_u32_le()?,
        decode_us: r.read_u32_le()?,
        bitrate_kbps: r.read_u32_le()?,
        fps_x10: r.read_u16_le()?,
        loss_permille: r.read_u16_le()?,
        path_tier: r.read_u8()?,
        idle_0fps: r.read_u8()?,
        privacy_active: r.read_u8()?,
        reserved0: r.read_u8()?,
        timestamp_us: r.read_u64_le()?,
    })
}

/// Encodes [`SecureDesktopEvtMsg`] into 4-byte compact little-endian binary format.
pub fn encode_secure_desktop_evt(msg: &SecureDesktopEvtMsg) -> [u8; IPC_SECURE_DESKTOP_EVT_BYTES] {
    let mut out = [0u8; IPC_SECURE_DESKTOP_EVT_BYTES];
    out[0] = msg.desktop_kind as u8;
    out[1] = msg.net_path_tier as u8;
    out[2..4].copy_from_slice(&msg.flags.to_le_bytes());
    out
}

/// Decodes [`SecureDesktopEvtMsg`] from 4-byte compact little-endian binary format.
pub fn decode_secure_desktop_evt(payload: &[u8]) -> Result<SecureDesktopEvtMsg, DaemonError> {
    if payload.len() < IPC_SECURE_DESKTOP_EVT_BYTES {
        return Err(DaemonError::Ipc(ProtoError::BufferTooSmall {
            expected: IPC_SECURE_DESKTOP_EVT_BYTES,
            actual: payload.len(),
        }));
    }
    let mut r = SliceReader::new(payload);
    let raw_desktop = r.read_u8()?;
    let desktop_kind = desktop_kind_from_u8(raw_desktop)
        .ok_or(DaemonError::Ipc(ProtoError::UnknownChannel(raw_desktop)))?;
    let raw_path = r.read_u8()?;
    let net_path_tier =
        net_path_from_u8(raw_path).ok_or(DaemonError::Ipc(ProtoError::UnknownChannel(raw_path)))?;
    let flags = r.read_u16_le()?;
    Ok(SecureDesktopEvtMsg {
        desktop_kind,
        net_path_tier,
        flags,
    })
}

/// Builds a complete framed IPC packet (`16B ZbIpcHeader + payload`).
pub fn build_ipc_frame(
    msg_type: IpcMsgType,
    seq_id: u32,
    flags: u8,
    payload: &[u8],
) -> Result<Vec<u8>, DaemonError> {
    if payload.len() > IPC_MAX_PAYLOAD_BYTES as usize {
        return Err(DaemonError::Ipc(ProtoError::PayloadTooLarge {
            len: payload.len(),
            max: IPC_MAX_PAYLOAD_BYTES as usize,
        }));
    }
    let header = ZbIpcHeader::new(msg_type, seq_id, payload.len() as u32, flags);
    let mut out = vec![0u8; IPC_HEADER_BYTES + payload.len()];
    write_ipc_frame(&header, payload, &mut out)?;
    Ok(out)
}

// ============================================================================
// Platform Peer Credential Verification
// ============================================================================

#[cfg(target_os = "macos")]
const SOL_LOCAL: libc::c_int = 0;
#[cfg(target_os = "macos")]
const LOCAL_PEERPID: libc::c_int = 0x002;

/// Extracts and validates OS-authenticated peer PID and UID from an accepted Unix domain socket.
///
/// On macOS, uses `getsockopt(fd, SOL_LOCAL, LOCAL_PEERPID, ...)` and `getpeereid(fd, ...)` to
/// enforce same-user (or `root` daemon) access and reject `pid == 0`.
#[cfg(target_os = "macos")]
pub fn extract_unix_peer_credentials(stream: &UnixStream) -> Result<PeerCredentials, DaemonError> {
    let fd = stream.as_raw_fd();

    let mut pid: libc::pid_t = 0;
    let mut pid_len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: `fd` is a live connected Unix domain socket owned by `stream`; `pid` is properly
    // aligned writable storage of size `pid_len` matching macOS `LOCAL_PEERPID` (`pid_t`).
    let rc_pid = unsafe {
        libc::getsockopt(
            fd,
            SOL_LOCAL,
            LOCAL_PEERPID,
            (&mut pid as *mut libc::pid_t).cast::<libc::c_void>(),
            &mut pid_len,
        )
    };
    if rc_pid != 0 || pid <= 0 {
        return Err(DaemonError::UnauthorizedIpcPeer);
    }

    let mut euid: libc::uid_t = u32::MAX;
    let mut egid: libc::gid_t = u32::MAX;
    // SAFETY: `fd` is a valid connected Unix domain socket and `euid`/`egid` are valid writable
    // pointers required by POSIX/BSD `getpeereid`.
    let rc_eid = unsafe { libc::getpeereid(fd, &mut euid, &mut egid) };
    if rc_eid != 0 {
        return Err(DaemonError::UnauthorizedIpcPeer);
    }

    // SAFETY: `libc::getuid()` is a thread-safe syscall with no pointer arguments.
    let local_uid = unsafe { libc::getuid() };
    if euid != local_uid && euid != 0 {
        return Err(DaemonError::UnauthorizedIpcPeer);
    }

    Ok(PeerCredentials {
        pid: pid as u32,
        uid: euid,
        gid: egid,
    })
}

/// Extracts and validates peer credentials via `SO_PEERCRED` on non-macOS Unix platforms.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn extract_unix_peer_credentials(stream: &UnixStream) -> Result<PeerCredentials, DaemonError> {
    let cred = stream
        .peer_cred()
        .map_err(|_| DaemonError::UnauthorizedIpcPeer)?;
    let pid = cred.pid().ok_or(DaemonError::UnauthorizedIpcPeer)?;
    if pid <= 0 {
        return Err(DaemonError::UnauthorizedIpcPeer);
    }
    // SAFETY: `libc::getuid()` is a thread-safe POSIX syscall with no preconditions.
    let local_uid = unsafe { libc::getuid() };
    let euid = cred.uid();
    if euid != local_uid && euid != 0 {
        return Err(DaemonError::UnauthorizedIpcPeer);
    }
    Ok(PeerCredentials {
        pid: pid as u32,
        uid: euid,
        gid: cred.gid(),
    })
}

// ============================================================================
// LocalIpcServer Implementation
// ============================================================================

struct IpcSharedState {
    host_config: HostConfig,
    status: AgentStatusSnapshot,
    latest_telemetry: TelemetrySnapshot,
    pending_sessions: HashMap<u32, SessionRequestMsg>,
    active_session_ids: HashMap<u32, bool>,
}

/// Local binary IPC server implementing [`DaemonIpcServer`].
pub struct LocalIpcServer {
    role: DaemonRole,
    endpoint: String,
    desktop_bridge: Arc<HostDesktopBridge>,
    state: RwLock<IpcSharedState>,
    ui_detached: AtomicBool,
    last_ui_pid: AtomicU32,
    frames_handled: AtomicU64,
}

impl LocalIpcServer {
    /// Creates a new `LocalIpcServer` bound to `endpoint` with initial identity & status state.
    pub fn new(
        role: DaemonRole,
        endpoint: impl Into<String>,
        device_id: DeviceId,
        device_code: Option<DeviceCode9>,
        initial_pin: impl Into<String>,
        desktop_bridge: Arc<HostDesktopBridge>,
    ) -> Self {
        let host_config = HostConfig {
            listen_port: DEFAULT_MEDIA_UDP_PORT,
            max_bitrate_kbps: 25_000,
            allow_unattended: true,
            lan_only_offline: false,
        };
        let status = AgentStatusSnapshot {
            device_id,
            device_code,
            current_pin: initial_pin.into(),
            active_sessions: 0,
            lan_only_offline: false,
            signal_connected: false,
        };
        Self {
            role,
            endpoint: endpoint.into(),
            desktop_bridge,
            state: RwLock::new(IpcSharedState {
                host_config,
                status,
                latest_telemetry: TelemetrySnapshot::default(),
                pending_sessions: HashMap::new(),
                active_session_ids: HashMap::new(),
            }),
            ui_detached: AtomicBool::new(false),
            last_ui_pid: AtomicU32::new(0),
            frames_handled: AtomicU64::new(0),
        }
    }

    /// Returns the daemon role (`SystemService` or `UserAgent`).
    #[inline]
    pub const fn role(&self) -> DaemonRole {
        self.role
    }

    /// Returns a clone of the current [`HostConfig`].
    pub fn host_config(&self) -> HostConfig {
        self.state
            .read()
            .expect("ipc state lock")
            .host_config
            .clone()
    }

    /// Returns a clone of the current [`AgentStatusSnapshot`].
    pub fn status_snapshot(&self) -> AgentStatusSnapshot {
        self.state.read().expect("ipc state lock").status.clone()
    }

    /// Returns the most recently pushed [`TelemetrySnapshot`].
    pub fn latest_telemetry(&self) -> TelemetrySnapshot {
        self.state.read().expect("ipc state lock").latest_telemetry
    }

    /// Updates `active_sessions` reported in [`AgentStatusSnapshot`].
    pub fn set_active_sessions(&self, count: u32) {
        if let Ok(mut st) = self.state.write() {
            st.status.active_sessions = count;
        }
    }

    /// Updates signaling connection status reported in [`AgentStatusSnapshot`].
    pub fn set_signal_connected(&self, connected: bool) {
        if let Ok(mut st) = self.state.write() {
            st.status.signal_connected = connected;
        }
    }

    /// Updates the stored [`TelemetrySnapshot`].
    pub fn update_telemetry(&self, snapshot: TelemetrySnapshot) {
        if let Ok(mut st) = self.state.write() {
            st.latest_telemetry = snapshot;
        }
    }

    /// Returns whether the UI has signaled `UiDetach`.
    #[inline]
    pub fn is_ui_detached(&self) -> bool {
        self.ui_detached.load(Ordering::Acquire)
    }

    /// Returns the last UI PID reported in `UiDetach`.
    #[inline]
    pub fn last_ui_pid(&self) -> u32 {
        self.last_ui_pid.load(Ordering::Acquire)
    }

    /// Total number of valid IPC frames processed.
    #[inline]
    pub fn frames_handled(&self) -> u64 {
        self.frames_handled.load(Ordering::Relaxed)
    }

    /// Binds a Unix Domain Socket at `self.endpoint` and enforces `chmod 0600` via `libc::chmod`.
    #[cfg(unix)]
    pub fn bind_unix(&self) -> Result<UnixListener, DaemonError> {
        let path = Path::new(&self.endpoint);
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(DaemonError::Io(err)),
        }

        let listener = UnixListener::bind(path)?;

        let c_path = CString::new(self.endpoint.as_str()).map_err(|_| {
            DaemonError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "IPC socket path contains interior NUL byte",
            ))
        })?;

        // SAFETY: `c_path` is a valid NUL-terminated C string referring to the freshly bound Unix
        // domain socket file; `0o600` restricts read/write strictly to the owning user.
        let rc = unsafe { libc::chmod(c_path.as_ptr(), 0o600) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            let _ = std::fs::remove_file(path);
            return Err(DaemonError::Io(err));
        }

        Ok(listener)
    }

    /// Removes the Unix domain socket file on graceful daemon shutdown.
    #[cfg(unix)]
    pub fn cleanup_unix_socket(&self) {
        let _ = std::fs::remove_file(&self.endpoint);
    }

    /// Serves a single authenticated Unix domain socket client until EOF or framing error.
    #[cfg(unix)]
    pub async fn serve_unix_connection(
        self: Arc<Self>,
        mut stream: UnixStream,
    ) -> Result<PeerCredentials, DaemonError> {
        let creds = extract_unix_peer_credentials(&stream)?;
        self.verify_peer_pid(creds.pid)?;

        let mut hdr_buf = [0u8; IPC_HEADER_BYTES];
        loop {
            match stream.read_exact(&mut hdr_buf).await {
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return Ok(creds);
                }
                Err(err) => return Err(DaemonError::Io(err)),
            }

            // Validate magic, version, and <= 1 MiB payload length BEFORE allocating!
            let (header, _) = parse_ipc_header(&hdr_buf)?;
            let payload_len = header.payload_len as usize;
            let mut payload = vec![0u8; payload_len];
            if payload_len > 0 {
                stream.read_exact(&mut payload).await?;
            }

            let response_frame = self.handle_frame(&header, &payload)?;
            stream.write_all(&response_frame).await?;
            stream.flush().await?;
        }
    }

    /// Runs the Windows Named Pipe (`\\.\pipe\zerobound-ipc-v1`) binary IPC server loop until
    /// `shutdown_rx` signals exit.
    #[cfg(target_os = "windows")]
    pub async fn serve_windows_named_pipe(
        self: Arc<Self>,
        mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
    ) {
        let mut first_instance = true;
        loop {
            let server_pipe = match ServerOptions::new()
                .first_pipe_instance(first_instance)
                .create(&self.endpoint)
            {
                Ok(pipe) => {
                    first_instance = false;
                    pipe
                }
                Err(err) => {
                    tracing::warn!(endpoint = %self.endpoint, error = %err, "failed to create Windows Named Pipe");
                    tokio::select! {
                        _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => continue,
                        _ = shutdown_rx.changed() => break,
                    }
                }
            };

            let connected = tokio::select! {
                res = server_pipe.connect() => res,
                _ = shutdown_rx.changed() => break,
            };

            match connected {
                Ok(()) => {
                    // Verify Named Pipe client PID per AGENTS.md §1.4.4 before accepting any frame.
                    let peer_ok = {
                        use std::os::windows::io::AsRawHandle;
                        #[link(name = "kernel32")]
                        unsafe extern "system" {
                            fn GetNamedPipeClientProcessId(
                                pipe: *mut std::ffi::c_void,
                                client_process_id: *mut u32,
                            ) -> i32;
                        }
                        let mut client_pid: u32 = 0;
                        // SAFETY: `server_pipe` is a connected Windows Named Pipe handle and
                        // `client_pid` is a valid writable `u32`.
                        let got = unsafe {
                            GetNamedPipeClientProcessId(
                                server_pipe.as_raw_handle(),
                                &mut client_pid,
                            )
                        };
                        got != 0 && self.verify_peer_pid(client_pid).is_ok()
                    };
                    if !peer_ok {
                        tracing::warn!(endpoint = %self.endpoint, "rejected unauthorized Windows Named Pipe peer");
                        drop(server_pipe);
                        continue;
                    }
                    let ipc = Arc::clone(&self);
                    tokio::spawn(async move {
                        let mut pipe = server_pipe;
                        let mut hdr_buf = [0u8; IPC_HEADER_BYTES];
                        while pipe.read_exact(&mut hdr_buf).await.is_ok() {
                            let Ok((header, _)) = parse_ipc_header(&hdr_buf) else {
                                break;
                            };
                            let payload_len = header.payload_len as usize;
                            let mut payload = vec![0u8; payload_len];
                            if payload_len > 0 && pipe.read_exact(&mut payload).await.is_err() {
                                break;
                            }
                            let Ok(resp) = ipc.handle_frame(&header, &payload) else {
                                break;
                            };
                            if pipe.write_all(&resp).await.is_err() || pipe.flush().await.is_err() {
                                break;
                            }
                        }
                    });
                }
                Err(err) => {
                    tracing::warn!(error = %err, "Windows Named Pipe connect error");
                }
            }
        }
    }
}

impl DaemonIpcServer for LocalIpcServer {
    fn endpoint_name(&self) -> &str {
        &self.endpoint
    }

    fn verify_peer_pid(&self, pid: u32) -> Result<(), DaemonError> {
        if pid == 0 || pid > i32::MAX as u32 {
            return Err(DaemonError::UnauthorizedIpcPeer);
        }

        #[cfg(unix)]
        {
            // SAFETY: Calling `libc::kill(pid, 0)` performs only an OS existence & permission
            // check without delivering any signal. `pid` was verified to be in `1..=i32::MAX`.
            let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
            if rc != 0 {
                return Err(DaemonError::UnauthorizedIpcPeer);
            }
            Ok(())
        }

        #[cfg(target_os = "windows")]
        {
            // On Windows, Named Pipe peer verification checks the client PID obtained from
            // `GetNamedPipeClientProcessId` against an openable same-session/SYSTEM process.
            const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn OpenProcess(
                    desired_access: u32,
                    inherit_handle: i32,
                    process_id: u32,
                ) -> *mut std::ffi::c_void;
                fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
            }
            // SAFETY: `OpenProcess` is called with read-only `PROCESS_QUERY_LIMITED_INFORMATION`
            // and a non-zero `pid`; any non-null handle returned is closed immediately.
            let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
            if handle.is_null() {
                return Err(DaemonError::UnauthorizedIpcPeer);
            }
            // SAFETY: `handle` is non-null and owned exclusively by this call.
            unsafe {
                CloseHandle(handle);
            }
            Ok(())
        }
    }

    fn handle_frame(&self, header: &ZbIpcHeader, payload: &[u8]) -> Result<Vec<u8>, DaemonError> {
        header.validate()?;
        if header.payload_len as usize != payload.len() {
            return Err(DaemonError::Ipc(ProtoError::BufferTooSmall {
                expected: header.payload_len as usize,
                actual: payload.len(),
            }));
        }

        let msg_type = ipc_msg_type_from_u16(header.msg_type).ok_or(DaemonError::Ipc(
            ProtoError::UnknownChannel((header.msg_type & 0xFF) as u8),
        ))?;

        self.frames_handled.fetch_add(1, Ordering::Relaxed);

        match msg_type {
            IpcMsgType::Ping => {
                let ts_us = decode_ping_payload(payload)?;
                let resp = encode_ping_payload(ts_us);
                build_ipc_frame(IpcMsgType::Ping, header.seq_id, IPC_FLAG_ACK, &resp)
            }
            IpcMsgType::GetStatusReq => {
                let snapshot = self.status_snapshot();
                let resp = encode_status_snapshot(&snapshot)?;
                build_ipc_frame(
                    IpcMsgType::StatusSnapshot,
                    header.seq_id,
                    IPC_FLAG_ACK,
                    &resp,
                )
            }
            IpcMsgType::StatusSnapshot => {
                let snapshot = decode_status_snapshot(payload)?;
                if let Ok(mut st) = self.state.write() {
                    st.status = snapshot.clone();
                }
                let resp = encode_status_snapshot(&snapshot)?;
                build_ipc_frame(
                    IpcMsgType::StatusSnapshot,
                    header.seq_id,
                    IPC_FLAG_ACK,
                    &resp,
                )
            }
            IpcMsgType::StartHostCtrl => {
                let cfg = decode_host_config(payload)?;
                let updated_status = {
                    let mut st = self.state.write().expect("ipc state lock");
                    st.host_config = cfg.clone();
                    st.status.lan_only_offline = cfg.lan_only_offline;
                    st.status.clone()
                };
                let resp = encode_status_snapshot(&updated_status)?;
                build_ipc_frame(
                    IpcMsgType::StatusSnapshot,
                    header.seq_id,
                    IPC_FLAG_ACK,
                    &resp,
                )
            }
            IpcMsgType::SessionRequest => {
                let req = decode_session_request(payload)?;
                let auto_accepted = {
                    let mut st = self.state.write().expect("ipc state lock");
                    let allow = req.unattended && st.host_config.allow_unattended;
                    if allow {
                        st.active_session_ids.insert(req.session_id, false);
                        st.status.active_sessions = st.active_session_ids.len() as u32;
                    } else {
                        st.pending_sessions.insert(req.session_id, req.clone());
                    }
                    allow
                };
                let mut resp = [0u8; 5];
                resp[0..4].copy_from_slice(&req.session_id.to_le_bytes());
                resp[4] = u8::from(auto_accepted);
                build_ipc_frame(
                    IpcMsgType::SessionRequest,
                    header.seq_id,
                    IPC_FLAG_ACK,
                    &resp,
                )
            }
            IpcMsgType::SessionDecision => {
                let decision = decode_session_decision(payload)?;
                let active_sessions = {
                    let mut st = self.state.write().expect("ipc state lock");
                    st.pending_sessions.remove(&decision.session_id);
                    if decision.accepted {
                        st.active_session_ids
                            .insert(decision.session_id, decision.enable_privacy_screen);
                    } else {
                        st.active_session_ids.remove(&decision.session_id);
                    }
                    st.status.active_sessions = st.active_session_ids.len() as u32;
                    st.status.active_sessions
                };
                let mut resp = [0u8; 8];
                resp[0..4].copy_from_slice(&decision.session_id.to_le_bytes());
                resp[4..8].copy_from_slice(&active_sessions.to_le_bytes());
                build_ipc_frame(
                    IpcMsgType::SessionDecision,
                    header.seq_id,
                    IPC_FLAG_ACK,
                    &resp,
                )
            }
            IpcMsgType::UiDetach => {
                let msg = decode_ui_detach(payload)?;
                self.ui_detached.store(true, Ordering::Release);
                self.last_ui_pid.store(msg.ui_pid, Ordering::Release);
                let active_sessions = self.status_snapshot().active_sessions;
                let mut resp = [0u8; 8];
                let effective_deadline = if msg.exit_deadline_ms == 0 {
                    UI_DETACH_EXIT_DEADLINE_MS as u32
                } else {
                    msg.exit_deadline_ms.min(UI_DETACH_EXIT_DEADLINE_MS as u32)
                };
                resp[0..4].copy_from_slice(&effective_deadline.to_le_bytes());
                resp[4..8].copy_from_slice(&active_sessions.to_le_bytes());
                build_ipc_frame(IpcMsgType::UiDetach, header.seq_id, IPC_FLAG_ACK, &resp)
            }
            IpcMsgType::MetricsPush => {
                let snap = if payload.is_empty() {
                    self.latest_telemetry()
                } else {
                    let decoded = decode_telemetry_snapshot(payload)?;
                    self.update_telemetry(decoded);
                    decoded
                };
                let resp = encode_telemetry_snapshot(&snap);
                build_ipc_frame(IpcMsgType::MetricsPush, header.seq_id, IPC_FLAG_ACK, &resp)
            }
            IpcMsgType::SecureDesktopEvt => {
                let evt = decode_secure_desktop_evt(payload)?;
                self.desktop_bridge
                    .on_secure_desktop_event(evt.desktop_kind);
                if (evt.flags & SECURE_DESKTOP_FLAG_RESTORE) != 0 {
                    self.desktop_bridge.switch_and_restore(evt.net_path_tier)?;
                }
                if (evt.flags & SECURE_DESKTOP_FLAG_SEND_SAS) != 0 {
                    self.desktop_bridge.send_sas_cad()?;
                }
                let active = self.desktop_bridge.active_desktop()?;
                let path = self.desktop_bridge.active_net_path();
                let resp = [active as u8, path as u8, 0u8, 0u8];
                build_ipc_frame(
                    IpcMsgType::SecureDesktopEvt,
                    header.seq_id,
                    IPC_FLAG_ACK,
                    &resp,
                )
            }
        }
    }
}

/// Client helper that sends one binary IPC frame over a Unix domain socket and reads one framed
/// response (`16B ZbIpcHeader + payload`).
#[cfg(unix)]
pub async fn unix_ipc_roundtrip(
    stream: &mut UnixStream,
    req_frame: &[u8],
) -> Result<(ZbIpcHeader, Vec<u8>), DaemonError> {
    stream.write_all(req_frame).await?;
    stream.flush().await?;

    let mut hdr_buf = [0u8; IPC_HEADER_BYTES];
    stream.read_exact(&mut hdr_buf).await?;
    let (hdr, _) = parse_ipc_header(&hdr_buf)?;
    let mut payload = vec![0u8; hdr.payload_len as usize];
    if !payload.is_empty() {
        stream.read_exact(&mut payload).await?;
    }
    Ok((hdr, payload))
}

#[cfg(test)]
mod tests {
    use super::*;
    use zb_proto::{IPC_MAGIC, IPC_VERSION, parse_ipc_frame};

    fn test_server() -> LocalIpcServer {
        LocalIpcServer::new(
            DaemonRole::UserAgent,
            "/tmp/zb-unit-test.sock",
            DeviceId([0x42; 16]),
            Some(DeviceCode9(123_456_789)),
            "654321",
            Arc::new(HostDesktopBridge::new()),
        )
    }

    #[test]
    fn binary_codec_roundtrips_all_ipc_messages() {
        let server = test_server();

        // Ping
        let ping_pl = encode_ping_payload(9_876_543_210);
        let ping_hdr = ZbIpcHeader::new(IpcMsgType::Ping, 1, ping_pl.len() as u32, 0);
        let resp = server.handle_frame(&ping_hdr, &ping_pl).unwrap();
        let (rh, rpl, _) = parse_ipc_frame(&resp).unwrap();
        assert_eq!(rh.msg_type, IpcMsgType::Ping as u16);
        assert_eq!(decode_ping_payload(rpl).unwrap(), 9_876_543_210);

        // StartHostCtrl -> StatusSnapshot
        let cfg = HostConfig {
            listen_port: 47992,
            max_bitrate_kbps: 45_000,
            allow_unattended: true,
            lan_only_offline: true,
        };
        let cfg_pl = encode_host_config(&cfg);
        let cfg_hdr = ZbIpcHeader::new(IpcMsgType::StartHostCtrl, 2, cfg_pl.len() as u32, 0);
        let resp = server.handle_frame(&cfg_hdr, &cfg_pl).unwrap();
        let (rh, rpl, _) = parse_ipc_frame(&resp).unwrap();
        assert_eq!(rh.msg_type, IpcMsgType::StatusSnapshot as u16);
        let snap = decode_status_snapshot(rpl).unwrap();
        assert!(snap.lan_only_offline);
        assert_eq!(snap.device_code, Some(DeviceCode9(123_456_789)));
        assert_eq!(snap.current_pin, "654321");

        // MetricsPush (32B exact)
        let metrics = TelemetrySnapshot {
            rtt_us: 1_250,
            encode_us: 1_800,
            decode_us: 1_400,
            bitrate_kbps: 24_500,
            fps_x10: 1440,
            loss_permille: 2,
            path_tier: NetPathType::LanDirect as u8,
            idle_0fps: 0,
            privacy_active: 1,
            reserved0: 0,
            timestamp_us: 55_667_788,
        };
        let m_pl = encode_telemetry_snapshot(&metrics);
        assert_eq!(m_pl.len(), 32);
        let m_hdr = ZbIpcHeader::new(IpcMsgType::MetricsPush, 3, 32, 0);
        let resp = server.handle_frame(&m_hdr, &m_pl).unwrap();
        let (rh, rpl, _) = parse_ipc_frame(&resp).unwrap();
        assert_eq!(rh.msg_type, IpcMsgType::MetricsPush as u16);
        assert_eq!(decode_telemetry_snapshot(rpl).unwrap(), metrics);
    }

    #[test]
    fn rejects_invalid_magic_version_and_oversized_payload() {
        let server = test_server();
        let bad_magic = ZbIpcHeader {
            magic: 0xDEAD,
            version: IPC_VERSION,
            flags: 0,
            msg_type: IpcMsgType::Ping as u16,
            reserved: 0,
            seq_id: 1,
            payload_len: 8,
        };
        assert!(matches!(
            server.handle_frame(&bad_magic, &[0u8; 8]),
            Err(DaemonError::Ipc(ProtoError::InvalidMagic(0xDEAD)))
        ));

        let bad_ver = ZbIpcHeader {
            magic: IPC_MAGIC,
            version: 0x99,
            flags: 0,
            msg_type: IpcMsgType::Ping as u16,
            reserved: 0,
            seq_id: 2,
            payload_len: 8,
        };
        assert!(matches!(
            server.handle_frame(&bad_ver, &[0u8; 8]),
            Err(DaemonError::Ipc(ProtoError::UnsupportedVersion(0x99)))
        ));

        let oversized = ZbIpcHeader {
            magic: IPC_MAGIC,
            version: IPC_VERSION,
            flags: 0,
            msg_type: IpcMsgType::Ping as u16,
            reserved: 0,
            seq_id: 3,
            payload_len: IPC_MAX_PAYLOAD_BYTES + 1,
        };
        assert!(matches!(
            server.handle_frame(&oversized, &[]),
            Err(DaemonError::Ipc(ProtoError::PayloadTooLarge { .. }))
        ));
    }

    #[test]
    fn verify_peer_pid_rejects_zero_and_accepts_current_pid() {
        let server = test_server();
        assert!(matches!(
            server.verify_peer_pid(0),
            Err(DaemonError::UnauthorizedIpcPeer)
        ));
        assert!(server.verify_peer_pid(std::process::id()).is_ok());
    }
}
