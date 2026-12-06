//! Local binary 16-byte IPC client (`apps/zb-ui` <-> `zb-agent`).
//!
//! Byte-for-byte wire-compatible with `crates/zb-daemon/src/imp/ipc_server.rs`:
//! - Fixed 16-byte little-endian `ZbIpcHeader` (`magic = 0x5A42`, `version = 0x01`,
//!   `payload_len <= 1 MiB`).
//! - Zero JSON text protocol degradation; all payloads are compact little-endian binary.
//! - macOS/Unix: `tokio::net::UnixStream` at `$TMPDIR/zb-agent-<uid>.sock` (custom path supported).
//! - Windows: `tokio::net::windows::named_pipe::ClientOptions` at `\\.\pipe\zerobound-ipc-v1`.

use std::path::PathBuf;
#[cfg(unix)]
use std::path::Path;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use zb_proto::{
    parse_ipc_header, write_ipc_frame, DeviceCode9, DeviceId, IpcMsgType, ProtoError, SliceReader,
    SliceWriter, ZbIpcHeader, IPC_MAX_PAYLOAD_BYTES,
};

#[cfg(unix)]
use zb_proto::MAC_IPC_SOCK_PREFIX;
#[cfg(windows)]
use zb_proto::WIN_IPC_PIPE_NAME;

/// Exact byte size of `ZbIpcHeader` on the wire.
pub const IPC_HEADER_BYTES: usize = 16;
/// Fixed 8-byte `Ping` payload length (`timestamp_us: u64` LE).
pub const IPC_PING_PAYLOAD_BYTES: usize = 8;
/// Fixed 8-byte `StartHostCtrl` (`DaemonHostConfig`) payload length.
pub const IPC_HOST_CONFIG_BYTES: usize = 8;
/// Fixed 8-byte `SessionDecision` request/ACK payload length.
pub const IPC_SESSION_DECISION_BYTES: usize = 8;
/// Fixed 8-byte `UiDetach` request/ACK payload length.
pub const IPC_UI_DETACH_BYTES: usize = 8;
/// Fixed 32-byte `MetricsPush` (`DaemonTelemetrySnapshot`) payload length.
pub const IPC_TELEMETRY_SNAPSHOT_BYTES: usize = 32;
/// Maximum UTF-8 byte length for PIN in `StatusSnapshot`.
pub const MAX_IPC_PIN_BYTES: usize = 64;
/// `ZbIpcHeader.flags` bit indicating a server acknowledgement/response frame.
pub const IPC_FLAG_ACK: u8 = 0x01;
/// Default UI window-close exit deadline in milliseconds (`<= 1000 ms` per AGENTS.md §1.3).
pub const DEFAULT_UI_DETACH_DEADLINE_MS: u32 = 1000;

/// Errors returned by `LocalDaemonIpcClient`.
#[derive(Debug, Error)]
pub enum IpcClientError {
    #[error("IPC transport I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("IPC framing protocol error: {0}")]
    Protocol(#[from] ProtoError),
    #[error("unexpected IPC response message type: expected {expected:#06x}, got {actual:#06x}")]
    UnexpectedMsgType { expected: u16, actual: u16 },
    #[error("IPC response sequence mismatch: expected {expected}, got {actual}")]
    SeqMismatch { expected: u32, actual: u32 },
    #[error("invalid IPC binary payload: {0}")]
    InvalidPayload(&'static str),
}

/// Compact little-endian binary payload for `IpcMsgType::StatusSnapshot` (`0x0003`),
/// byte-for-byte compatible with `zb-daemon::AgentStatusSnapshot`:
/// `device_id[16] + has_code(u8) + device_code(u32 LE) + active_sessions(u32 LE) +
///  flags(u8: 0x01=lan_only_offline, 0x02=signal_connected) + pin_len(u16 LE) + pin_utf8[pin_len]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonStatusSnapshot {
    pub device_id: DeviceId,
    pub device_code: Option<DeviceCode9>,
    pub current_pin: String,
    pub active_sessions: u32,
    pub lan_only_offline: bool,
    pub signal_connected: bool,
}

impl DaemonStatusSnapshot {
    /// Encodes the status snapshot into `zb-daemon`'s compact little-endian binary format.
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        let pin_bytes = self.current_pin.as_bytes();
        if pin_bytes.len() > MAX_IPC_PIN_BYTES {
            return Err(ProtoError::PayloadTooLarge {
                len: pin_bytes.len(),
                max: MAX_IPC_PIN_BYTES,
            });
        }
        let total = 16 + 1 + 4 + 4 + 1 + 2 + pin_bytes.len();
        let mut out = vec![0u8; total];
        let mut w = SliceWriter::new(&mut out);
        w.write_bytes(&self.device_id.0)?;
        match self.device_code {
            Some(code) => {
                w.write_u8(1)?;
                w.write_u32_le(code.0)?;
            }
            None => {
                w.write_u8(0)?;
                w.write_u32_le(0)?;
            }
        }
        w.write_u32_le(self.active_sessions)?;
        let mut flags = 0u8;
        if self.lan_only_offline {
            flags |= 0x01;
        }
        if self.signal_connected {
            flags |= 0x02;
        }
        w.write_u8(flags)?;
        w.write_u16_le(pin_bytes.len() as u16)?;
        w.write_bytes(pin_bytes)?;
        Ok(out)
    }

    /// Decodes a `StatusSnapshot` payload sent by `zb-daemon`.
    pub fn decode(payload: &[u8]) -> Result<Self, IpcClientError> {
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
            return Err(IpcClientError::Protocol(ProtoError::PayloadTooLarge {
                len: pin_len,
                max: MAX_IPC_PIN_BYTES,
            }));
        }
        let pin_slice = r.read_bytes(pin_len)?;
        let current_pin = std::str::from_utf8(pin_slice)
            .map_err(|_| IpcClientError::InvalidPayload("status snapshot PIN is not valid UTF-8"))?
            .to_string();

        Ok(Self {
            device_id: DeviceId(device_id),
            device_code,
            current_pin,
            active_sessions,
            lan_only_offline: (flags & 0x01) != 0,
            signal_connected: (flags & 0x02) != 0,
        })
    }
}

/// 8-byte little-endian `StartHostCtrl` (`0x0010`) payload matching `zb-daemon::HostConfig`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DaemonHostConfig {
    pub listen_port: u16,
    pub max_bitrate_kbps: u32,
    pub allow_unattended: bool,
    pub lan_only_offline: bool,
}

impl DaemonHostConfig {
    /// Encodes into the exact 8-byte little-endian format expected by `zb-daemon`.
    pub fn encode(&self) -> [u8; IPC_HOST_CONFIG_BYTES] {
        let mut out = [0u8; IPC_HOST_CONFIG_BYTES];
        out[0..2].copy_from_slice(&self.listen_port.to_le_bytes());
        out[2..6].copy_from_slice(&self.max_bitrate_kbps.to_le_bytes());
        let mut flags = 0u8;
        if self.allow_unattended {
            flags |= 0x01;
        }
        if self.lan_only_offline {
            flags |= 0x02;
        }
        out[6] = flags;
        out[7] = 0;
        out
    }

    /// Decodes an 8-byte `HostConfig` payload.
    pub fn decode(payload: &[u8]) -> Result<Self, IpcClientError> {
        if payload.len() < IPC_HOST_CONFIG_BYTES {
            return Err(IpcClientError::Protocol(ProtoError::BufferTooSmall {
                expected: IPC_HOST_CONFIG_BYTES,
                actual: payload.len(),
            }));
        }
        let mut r = SliceReader::new(payload);
        let listen_port = r.read_u16_le()?;
        let max_bitrate_kbps = r.read_u32_le()?;
        let flags = r.read_u8()?;
        let _reserved = r.read_u8()?;
        Ok(Self {
            listen_port,
            max_bitrate_kbps,
            allow_unattended: (flags & 0x01) != 0,
            lan_only_offline: (flags & 0x02) != 0,
        })
    }
}

/// 8-byte little-endian `SessionDecision` (`0x0012`) request payload matching
/// `zb-daemon::SessionDecisionMsg`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionDecisionPayload {
    pub session_id: u32,
    pub accepted: bool,
    pub enable_privacy_screen: bool,
}

impl SessionDecisionPayload {
    pub fn encode(&self) -> [u8; IPC_SESSION_DECISION_BYTES] {
        let mut out = [0u8; IPC_SESSION_DECISION_BYTES];
        out[0..4].copy_from_slice(&self.session_id.to_le_bytes());
        out[4] = u8::from(self.accepted);
        out[5] = u8::from(self.enable_privacy_screen);
        out[6..8].copy_from_slice(&0u16.to_le_bytes());
        out
    }

    pub fn decode(payload: &[u8]) -> Result<Self, IpcClientError> {
        if payload.len() < IPC_SESSION_DECISION_BYTES {
            return Err(IpcClientError::Protocol(ProtoError::BufferTooSmall {
                expected: IPC_SESSION_DECISION_BYTES,
                actual: payload.len(),
            }));
        }
        let mut r = SliceReader::new(payload);
        let session_id = r.read_u32_le()?;
        let accepted = r.read_u8()? != 0;
        let enable_privacy_screen = r.read_u8()? != 0;
        let _reserved = r.read_u16_le()?;
        Ok(Self {
            session_id,
            accepted,
            enable_privacy_screen,
        })
    }
}

/// 8-byte little-endian ACK payload returned by `zb-daemon` for `IpcMsgType::SessionDecision`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionDecisionAck {
    pub session_id: u32,
    pub active_sessions: u32,
}

impl SessionDecisionAck {
    pub fn encode(&self) -> [u8; IPC_SESSION_DECISION_BYTES] {
        let mut out = [0u8; IPC_SESSION_DECISION_BYTES];
        out[0..4].copy_from_slice(&self.session_id.to_le_bytes());
        out[4..8].copy_from_slice(&self.active_sessions.to_le_bytes());
        out
    }

    pub fn decode(payload: &[u8]) -> Result<Self, IpcClientError> {
        if payload.len() < IPC_SESSION_DECISION_BYTES {
            return Err(IpcClientError::Protocol(ProtoError::BufferTooSmall {
                expected: IPC_SESSION_DECISION_BYTES,
                actual: payload.len(),
            }));
        }
        let mut r = SliceReader::new(payload);
        let session_id = r.read_u32_le()?;
        let active_sessions = r.read_u32_le()?;
        Ok(Self {
            session_id,
            active_sessions,
        })
    }
}

/// 8-byte little-endian `UiDetach` (`0x0020`) request payload matching `zb-daemon::UiDetachMsg`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiDetachPayload {
    pub ui_pid: u32,
    pub exit_deadline_ms: u32,
}

impl UiDetachPayload {
    pub fn encode(&self) -> [u8; IPC_UI_DETACH_BYTES] {
        let mut out = [0u8; IPC_UI_DETACH_BYTES];
        out[0..4].copy_from_slice(&self.ui_pid.to_le_bytes());
        out[4..8].copy_from_slice(&self.exit_deadline_ms.to_le_bytes());
        out
    }

    pub fn decode(payload: &[u8]) -> Result<Self, IpcClientError> {
        if payload.len() < IPC_UI_DETACH_BYTES {
            return Err(IpcClientError::Protocol(ProtoError::BufferTooSmall {
                expected: IPC_UI_DETACH_BYTES,
                actual: payload.len(),
            }));
        }
        let mut r = SliceReader::new(payload);
        let ui_pid = r.read_u32_le()?;
        let exit_deadline_ms = r.read_u32_le()?;
        Ok(Self {
            ui_pid,
            exit_deadline_ms,
        })
    }
}

/// 8-byte little-endian ACK payload returned by `zb-daemon` for `IpcMsgType::UiDetach`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiDetachAck {
    pub effective_deadline_ms: u32,
    pub active_sessions: u32,
}

impl UiDetachAck {
    pub fn encode(&self) -> [u8; IPC_UI_DETACH_BYTES] {
        let mut out = [0u8; IPC_UI_DETACH_BYTES];
        out[0..4].copy_from_slice(&self.effective_deadline_ms.to_le_bytes());
        out[4..8].copy_from_slice(&self.active_sessions.to_le_bytes());
        out
    }

    pub fn decode(payload: &[u8]) -> Result<Self, IpcClientError> {
        if payload.len() < IPC_UI_DETACH_BYTES {
            return Err(IpcClientError::Protocol(ProtoError::BufferTooSmall {
                expected: IPC_UI_DETACH_BYTES,
                actual: payload.len(),
            }));
        }
        let mut r = SliceReader::new(payload);
        let effective_deadline_ms = r.read_u32_le()?;
        let active_sessions = r.read_u32_le()?;
        Ok(Self {
            effective_deadline_ms,
            active_sessions,
        })
    }
}

/// Exact 32-byte little-endian `MetricsPush` (`0x0030`) payload matching
/// `zb-daemon::TelemetrySnapshot`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DaemonTelemetrySnapshot {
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

impl DaemonTelemetrySnapshot {
    pub fn encode(&self) -> [u8; IPC_TELEMETRY_SNAPSHOT_BYTES] {
        let mut out = [0u8; IPC_TELEMETRY_SNAPSHOT_BYTES];
        out[0..4].copy_from_slice(&self.rtt_us.to_le_bytes());
        out[4..8].copy_from_slice(&self.encode_us.to_le_bytes());
        out[8..12].copy_from_slice(&self.decode_us.to_le_bytes());
        out[12..16].copy_from_slice(&self.bitrate_kbps.to_le_bytes());
        out[16..18].copy_from_slice(&self.fps_x10.to_le_bytes());
        out[18..20].copy_from_slice(&self.loss_permille.to_le_bytes());
        out[20] = self.path_tier;
        out[21] = self.idle_0fps;
        out[22] = self.privacy_active;
        out[23] = self.reserved0;
        out[24..32].copy_from_slice(&self.timestamp_us.to_le_bytes());
        out
    }

    pub fn decode(payload: &[u8]) -> Result<Self, IpcClientError> {
        if payload.len() < IPC_TELEMETRY_SNAPSHOT_BYTES {
            return Err(IpcClientError::Protocol(ProtoError::BufferTooSmall {
                expected: IPC_TELEMETRY_SNAPSHOT_BYTES,
                actual: payload.len(),
            }));
        }
        if payload.len() > IPC_TELEMETRY_SNAPSHOT_BYTES {
            return Err(IpcClientError::Protocol(ProtoError::PayloadTooLarge {
                len: payload.len(),
                max: IPC_TELEMETRY_SNAPSHOT_BYTES,
            }));
        }
        let mut r = SliceReader::new(payload);
        Ok(Self {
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
}

/// Returns the default platform local IPC endpoint path:
/// - macOS/Unix: `$TMPDIR/zb-agent-<uid>.sock`
/// - Windows: `\\.\pipe\zerobound-ipc-v1`
pub fn default_ipc_endpoint_path() -> PathBuf {
    #[cfg(unix)]
    {
        let uid = current_unix_uid();
        std::env::temp_dir().join(format!("{MAC_IPC_SOCK_PREFIX}-{uid}.sock"))
    }
    #[cfg(windows)]
    {
        PathBuf::from(WIN_IPC_PIPE_NAME)
    }
}

#[cfg(unix)]
fn current_unix_uid() -> u32 {
    unsafe extern "C" {
        fn getuid() -> u32;
    }
    // SAFETY: POSIX `getuid(2)` is thread-safe, always succeeds, and takes no pointers.
    unsafe { getuid() }
}

#[cfg(unix)]
type PlatformIpcStream = tokio::net::UnixStream;

#[cfg(windows)]
type PlatformIpcStream = tokio::net::windows::named_pipe::NamedPipeClient;

/// Async local binary IPC client connecting `apps/zb-ui` to `zb-agent`.
pub struct LocalDaemonIpcClient {
    stream: PlatformIpcStream,
    next_seq: u32,
}

impl LocalDaemonIpcClient {
    /// Connects to the default platform local IPC endpoint (`$TMPDIR/zb-agent-<uid>.sock` on
    /// macOS/Unix or `\\.\pipe\zerobound-ipc-v1` on Windows).
    pub async fn connect_default() -> Result<Self, IpcClientError> {
        let path = default_ipc_endpoint_path();
        #[cfg(unix)]
        {
            Self::connect_unix(&path).await
        }
        #[cfg(windows)]
        {
            Self::connect_named_pipe(&path.to_string_lossy()).await
        }
    }

    /// Connects to a Unix Domain Socket at `path`.
    #[cfg(unix)]
    pub async fn connect_unix(path: impl AsRef<Path>) -> Result<Self, IpcClientError> {
        let stream = tokio::net::UnixStream::connect(path.as_ref()).await?;
        Ok(Self {
            stream,
            next_seq: 1,
        })
    }

    /// Connects to a Windows Named Pipe at `pipe_name`.
    #[cfg(windows)]
    pub async fn connect_named_pipe(pipe_name: &str) -> Result<Self, IpcClientError> {
        let stream = tokio::net::windows::named_pipe::ClientOptions::new().open(pipe_name)?;
        Ok(Self {
            stream,
            next_seq: 1,
        })
    }

    /// Wraps an already connected platform stream.
    #[cfg(unix)]
    pub fn from_unix_stream(stream: tokio::net::UnixStream) -> Self {
        Self {
            stream,
            next_seq: 1,
        }
    }

    /// Sends a single framed binary IPC message with a validated 16-byte `ZbIpcHeader`.
    pub async fn send_frame(
        &mut self,
        msg_type: IpcMsgType,
        flags: u8,
        payload: &[u8],
    ) -> Result<u32, IpcClientError> {
        if payload.len() > IPC_MAX_PAYLOAD_BYTES as usize {
            return Err(IpcClientError::Protocol(ProtoError::PayloadTooLarge {
                len: payload.len(),
                max: IPC_MAX_PAYLOAD_BYTES as usize,
            }));
        }

        let seq_id = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        let hdr = ZbIpcHeader::new(msg_type, seq_id, payload.len() as u32, flags);

        // Fast zero-allocation path for control frames <= 240 bytes.
        if payload.len() <= 240 {
            let mut stack_buf = [0u8; IPC_HEADER_BYTES + 240];
            let written = write_ipc_frame(&hdr, payload, &mut stack_buf)?;
            self.stream.write_all(&stack_buf[..written]).await?;
        } else {
            let mut frame = vec![0u8; IPC_HEADER_BYTES + payload.len()];
            let written = write_ipc_frame(&hdr, payload, &mut frame)?;
            self.stream.write_all(&frame[..written]).await?;
        }
        self.stream.flush().await?;
        Ok(seq_id)
    }

    /// Reads and strictly validates one binary IPC frame (rejects invalid magic, version, or
    /// oversized `payload_len > 1 MiB` BEFORE allocating any payload buffer).
    pub async fn recv_frame(&mut self) -> Result<(ZbIpcHeader, Vec<u8>), IpcClientError> {
        let mut hdr_buf = [0u8; IPC_HEADER_BYTES];
        self.stream.read_exact(&mut hdr_buf).await?;
        let (hdr, _) = parse_ipc_header(&hdr_buf)?;
        hdr.validate()?;

        let payload_len = hdr.payload_len as usize;
        let mut payload = vec![0u8; payload_len];
        if payload_len > 0 {
            self.stream.read_exact(&mut payload).await?;
        }
        Ok((hdr, payload))
    }

    /// Sends `IpcMsgType::Ping` carrying an 8-byte LE `timestamp_us`, reads the server's 8-byte
    /// `Ping` echo ACK, and returns the echoed `timestamp_us`.
    pub async fn ping(&mut self, timestamp_us: u64) -> Result<u64, IpcClientError> {
        let req_payload = timestamp_us.to_le_bytes();
        let seq = self.send_frame(IpcMsgType::Ping, 0, &req_payload).await?;
        let (hdr, resp) = self.recv_frame().await?;
        validate_reply_header(&hdr, IpcMsgType::Ping, seq)?;
        if resp.len() < IPC_PING_PAYLOAD_BYTES {
            return Err(IpcClientError::Protocol(ProtoError::BufferTooSmall {
                expected: IPC_PING_PAYLOAD_BYTES,
                actual: resp.len(),
            }));
        }
        let mut r = SliceReader::new(&resp);
        Ok(r.read_u64_le()?)
    }

    /// Queries the local `zb-agent` (`GetStatusReq` -> `StatusSnapshot`) for device ID, 9-digit
    /// device code, active session count, flags, and current pairing PIN.
    pub async fn get_status(&mut self) -> Result<DaemonStatusSnapshot, IpcClientError> {
        let seq = self.send_frame(IpcMsgType::GetStatusReq, 0, &[]).await?;
        let (hdr, payload) = self.recv_frame().await?;
        validate_reply_header(&hdr, IpcMsgType::StatusSnapshot, seq)?;
        DaemonStatusSnapshot::decode(&payload)
    }

    /// Sends an 8-byte `StartHostCtrl` (`HostConfig`) command and receives the updated
    /// `StatusSnapshot` (`0x0003`) returned by `zb-daemon`.
    pub async fn start_host_ctrl(
        &mut self,
        cfg: DaemonHostConfig,
    ) -> Result<DaemonStatusSnapshot, IpcClientError> {
        let payload = cfg.encode();
        let seq = self
            .send_frame(IpcMsgType::StartHostCtrl, 0, &payload)
            .await?;
        let (hdr, resp) = self.recv_frame().await?;
        validate_reply_header(&hdr, IpcMsgType::StatusSnapshot, seq)?;
        DaemonStatusSnapshot::decode(&resp)
    }

    /// Sends an 8-byte `SessionDecision` (`0x0012`) and reads & validates the mandatory 8-byte
    /// `SessionDecision` ACK (`session_id`, `active_sessions`) returned by `zb-daemon`.
    pub async fn send_session_decision(
        &mut self,
        decision: SessionDecisionPayload,
    ) -> Result<SessionDecisionAck, IpcClientError> {
        let payload = decision.encode();
        let seq = self
            .send_frame(IpcMsgType::SessionDecision, 0, &payload)
            .await?;
        let (hdr, resp) = self.recv_frame().await?;
        validate_reply_header(&hdr, IpcMsgType::SessionDecision, seq)?;
        let ack = SessionDecisionAck::decode(&resp)?;
        if ack.session_id != decision.session_id {
            return Err(IpcClientError::InvalidPayload(
                "SessionDecision ACK session_id mismatch",
            ));
        }
        Ok(ack)
    }

    /// Sends an 8-byte `UiDetach` (`0x0020`) containing `(ui_pid, exit_deadline_ms)` and reads &
    /// validates the mandatory 8-byte `UiDetach` ACK (`effective_deadline_ms`, `active_sessions`).
    pub async fn send_ui_detach(
        &mut self,
        ui_pid: u32,
        exit_deadline_ms: u32,
    ) -> Result<UiDetachAck, IpcClientError> {
        let payload = UiDetachPayload {
            ui_pid,
            exit_deadline_ms,
        }
        .encode();
        let seq = self.send_frame(IpcMsgType::UiDetach, 0, &payload).await?;
        let (hdr, resp) = self.recv_frame().await?;
        validate_reply_header(&hdr, IpcMsgType::UiDetach, seq)?;
        UiDetachAck::decode(&resp)
    }

    /// Queries the latest 32-byte `TelemetrySnapshot` via `IpcMsgType::MetricsPush` (`0x0030`).
    pub async fn query_metrics(&mut self) -> Result<DaemonTelemetrySnapshot, IpcClientError> {
        let seq = self.send_frame(IpcMsgType::MetricsPush, 0, &[]).await?;
        let (hdr, resp) = self.recv_frame().await?;
        validate_reply_header(&hdr, IpcMsgType::MetricsPush, seq)?;
        DaemonTelemetrySnapshot::decode(&resp)
    }

    /// Pushes a 32-byte `TelemetrySnapshot` via `IpcMsgType::MetricsPush` (`0x0030`) and reads
    /// the echoed 32-byte ACK snapshot.
    pub async fn push_metrics(
        &mut self,
        snapshot: DaemonTelemetrySnapshot,
    ) -> Result<DaemonTelemetrySnapshot, IpcClientError> {
        let payload = snapshot.encode();
        let seq = self
            .send_frame(IpcMsgType::MetricsPush, 0, &payload)
            .await?;
        let (hdr, resp) = self.recv_frame().await?;
        validate_reply_header(&hdr, IpcMsgType::MetricsPush, seq)?;
        DaemonTelemetrySnapshot::decode(&resp)
    }
}

#[inline]
fn validate_reply_header(
    hdr: &ZbIpcHeader,
    expected_msg_type: IpcMsgType,
    expected_seq: u32,
) -> Result<(), IpcClientError> {
    if hdr.msg_type != expected_msg_type as u16 {
        return Err(IpcClientError::UnexpectedMsgType {
            expected: expected_msg_type as u16,
            actual: hdr.msg_type,
        });
    }
    if hdr.seq_id != expected_seq {
        return Err(IpcClientError::SeqMismatch {
            expected: expected_seq,
            actual: hdr.seq_id,
        });
    }
    Ok(())
}
