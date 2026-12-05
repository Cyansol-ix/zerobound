use bitflags::bitflags;
use thiserror::Error;
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

// ============================================================================
// 1. Global Network, SLA & Memory Pool Constants
// ============================================================================

pub const MDNS_SERVICE_TYPE: &str = "_zerobound._udp.local.";
pub const DISCOVERY_UDP_PORT: u16 = 47988;
pub const DEFAULT_MEDIA_UDP_PORT: u16 = 47990;
pub const MAX_MEDIA_UDP_PORT: u16 = 48010;

pub const SIGNAL_HEARTBEAT_INTERVAL_SEC: u64 = 45;
pub const SIGNAL_STANDBY_RING_BYTES: usize = 8192;
pub const WAN_RELAY_FALLBACK_TIMEOUT_MS: u64 = 2000;
pub const RELAY_SILENT_UPGRADE_INTERVAL_SEC: u64 = 30;
pub const CGNAT_KEEPALIVE_INTERVAL_SEC: u64 = 15;

pub const INITIAL_UDP_MTU_PAYLOAD: usize = 1200;
pub const MAX_VIDEO_SLICE_PAYLOAD: usize = 1148;

pub const ARENA_SLAB_SLOT_BYTES: usize = 1536;
pub const ARENA_SLAB_SLOT_COUNT: usize = 4096;
pub const PACKET_HEADROOM_BYTES: usize = 64;
pub const PACKET_MAX_PAYLOAD_BYTES: usize = 1408;
pub const AEAD_TAG_BYTES: usize = 16;

pub const IPC_MAGIC: u16 = 0x5A42;
pub const IPC_VERSION: u8 = 0x01;
pub const IPC_MAX_PAYLOAD_BYTES: u32 = 1024 * 1024; // 1 MiB
pub const WIN_IPC_PIPE_NAME: &str = r"\\.\pipe\zerobound-ipc-v1";
pub const WIN_SVC_PIPE_NAME: &str = r"\\.\pipe\zerobound-svc-v1";
pub const MAC_IPC_SOCK_PREFIX: &str = "zb-agent";

// ============================================================================
// 2. Identity & Error Codes
// ============================================================================

#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct DeviceId(pub [u8; 16]);

#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct DeviceCode9(pub u32);

impl DeviceCode9 {
    pub const fn is_valid(self) -> bool {
        self.0 >= 100_000_000 && self.0 <= 999_999_999
    }
}

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ZbErrorCode {
    Ok = 0,
    InvalidPacket = 1001,
    BufferTooSmall = 1002,
    UnsupportedVersion = 1003,
    UnknownChannel = 1004,
    CryptoAuthFailed = 2001,
    ReplayRejected = 2002,
    RateLimited = 2003,
    UntrustedPeer = 2004,
    NetworkTimeout = 3001,
    PunchBudgetExceeded = 3002,
    DeviceLost = 4001,
    DesktopAccessLost = 4002,
    EncoderUnavailable = 4003,
    DecoderUnavailable = 4004,
    UnsupportedPlatform = 5001,
    PermissionDenied = 5002,
    PathTraversalBlocked = 6001,
    PayloadTooLarge = 6002,
    InternalError = 9999,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ProtoError {
    #[error("invalid header magic: {0:#06x}")]
    InvalidMagic(u16),
    #[error("unsupported protocol version: {0}")]
    UnsupportedVersion(u8),
    #[error("unknown channel id: {0:#04x}")]
    UnknownChannel(u8),
    #[error("buffer too small: expected at least {expected} bytes, got {actual}")]
    BufferTooSmall { expected: usize, actual: usize },
    #[error("payload exceeds maximum allowed size ({len} > {max})")]
    PayloadTooLarge { len: usize, max: usize },
    #[error("invalid slot state or index: {0}")]
    InvalidSlot(u32),
}

// ============================================================================
// 3. Single-Port UDP 47990 Wire Headers (Zero-Copy Little-Endian)
// ============================================================================

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChannelId {
    VideoStream = 0x01,
    AudioStream = 0x02,
    RealtimeInput = 0x03,
    ReliableControl = 0x04,
    ProbeHeartbeat = 0x05,
    Handshake = 0xF0,
    PunchProbe = 0xF1,
}

impl ChannelId {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x01 => Some(Self::VideoStream),
            0x02 => Some(Self::AudioStream),
            0x03 => Some(Self::RealtimeInput),
            0x04 => Some(Self::ReliableControl),
            0x05 => Some(Self::ProbeHeartbeat),
            0xF0 => Some(Self::Handshake),
            0xF1 => Some(Self::PunchProbe),
            _ => None,
        }
    }
}

bitflags! {
    #[repr(transparent)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct OuterFlags: u8 {
        const ENCRYPTED = 0x01;
        const KEY_PHASE = 0x02;
        const DIR_H2C   = 0x04;
        const URGENT    = 0x08;
    }
}

/// 12-byte outer plaintext header (serves as AEAD AAD).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct OuterHeader {
    pub channel_type: u8,
    pub flags: u8,
    pub hdr_ext: u16,
    pub session_id: u32,
    pub packet_seq: u32,
}

/// Constructs implicit 96-bit AEAD nonce with zero wire overhead:
/// `direction_byte(1B) || key_epoch(3B BE/LE) || full_seq_64(8B LE)`.
#[inline]
pub const fn build_implicit_nonce(dir_h2c: bool, key_epoch: u32, full_seq_64: u64) -> [u8; 12] {
    let dir = if dir_h2c { 0x01u8 } else { 0x00u8 };
    let epoch = (key_epoch & 0x00FF_FFFF).to_le_bytes();
    let seq = full_seq_64.to_le_bytes();
    [
        dir, epoch[0], epoch[1], epoch[2], seq[0], seq[1], seq[2], seq[3], seq[4], seq[5], seq[6],
        seq[7],
    ]
}

/// 24-byte `0x01` video slice/FEC packet header.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct VideoPacketHeader {
    pub capture_ts_us: u64,
    pub frame_id: u32,
    pub group_id: u16,
    pub pkt_idx: u16,
    pub data_cnt: u16,
    pub fec_cnt: u16,
    pub orig_len: u16,
    pub slice_idx: u8,
    pub codec_flags: u8,
}

/// 16-byte `0x02` Opus audio packet header.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct AudioPacketHeader {
    pub capture_ts_us: u64,
    pub frame_seq: u32,
    pub payload_len: u16,
    pub codec_flags: u8,
    pub red_cnt: u8,
}

/// 16-byte `0x03` Client -> Host input packet header.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct InputPacketHeader {
    pub client_ts_us: u64,
    pub input_seq: u32,
    pub ack_cursor_hash: u16,
    pub event_count: u8,
    pub flags: u8,
}

/// 16-byte input entry embedded after `InputPacketHeader`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct InputEventEntry {
    pub x_or_dx: i32,
    pub y_or_dy: i32,
    pub code_or_aux: u32,
    pub modifiers: u16,
    pub seq_delta: u8,
    pub ev_type: u8,
}

/// 16-byte `0x03` Host -> Client hardware cursor update header.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct CursorUpdateHeader {
    pub host_ts_us: u64,
    pub cursor_seq: u32,
    pub cursor_hash: u16,
    pub flags: u8,
    pub reserved: u8,
}

/// 12-byte cursor shape bitmap chunk metadata.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct CursorShapeMeta {
    pub pos_x: u16,
    pub pos_y: u16,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u8,
    pub hotspot_y: u8,
    pub chunk_idx: u8,
    pub chunk_total: u8,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlFrameType {
    SessionNegotiate = 0x01,
    SwitchMonitor = 0x02,
    ResizeResolution = 0x03,
    RpsiGdrControl = 0x04,
    ClipboardSync = 0x05,
    FileTransferChunk = 0x06,
    RekeyNotice = 0x07,
    PrivacyScreenCtrl = 0x08,
    VirtualDisplayCtrl = 0x09,
    DesktopSwitchNotice = 0x0A,
}

/// 16-byte `0x04` reliable multi-stream ARQ control header.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct ControlStreamHeader {
    pub conv_seq: u32,
    pub unacked_sn: u32,
    pub stream_id: u16,
    pub wnd: u16,
    pub payload_len: u16,
    pub arq_cmd: u8,
    pub frame_type: u8,
}

/// 56-byte `0x05` PTP-lite clock sync, path probe & 50ms telemetry packet.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct TelemetrySyncPacket {
    pub t1_send_us: u64,
    pub t2_recv_us: u64,
    pub t3_reply_us: u64,
    pub probe_seq: u32,
    pub decode_p50_us: u32,
    pub decode_p95_us: u32,
    pub rx_bitrate_kbps: u32,
    pub last_decoded_frame_id: u32,
    pub owd_gradient_us: i32,
    pub loss_rate_permille: u16,
    pub jitter_buffer_us: u16,
    pub burst_loss_x100: u16,
    pub msg_kind: u8,
    pub render_queue_depth: u8,
}

/// 32-byte `0xF1` authenticated P2P hole-punching & migration probe.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct PunchProbePacket {
    pub channel_type: u8,
    pub msg_kind: u8,
    pub tier_hint: u8,
    pub flags: u8,
    pub candidate_id: u32,
    pub tx_ts_us32: u32,
    pub session_token: u32,
    pub hmac_tag: [u8; 16],
}

// ============================================================================
// 4. Local Binary IPC Contract (16-Byte Little-Endian Header)
// ============================================================================

#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcMsgType {
    Ping = 0x0001,
    GetStatusReq = 0x0002,
    StatusSnapshot = 0x0003,
    StartHostCtrl = 0x0010,
    SessionRequest = 0x0011,
    SessionDecision = 0x0012,
    UiDetach = 0x0020,
    MetricsPush = 0x0030,
    SecureDesktopEvt = 0x0101,
}

/// 16-byte fixed IPC frame header (`magic = 0x5A42`, `version = 0x01`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct ZbIpcHeader {
    pub magic: u16,
    pub version: u8,
    pub flags: u8,
    pub msg_type: u16,
    pub reserved: u16,
    pub seq_id: u32,
    pub payload_len: u32,
}

impl ZbIpcHeader {
    pub const fn new(msg_type: IpcMsgType, seq_id: u32, payload_len: u32, flags: u8) -> Self {
        Self {
            magic: IPC_MAGIC,
            version: IPC_VERSION,
            flags,
            msg_type: msg_type as u16,
            reserved: 0,
            seq_id,
            payload_len,
        }
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.magic != IPC_MAGIC {
            return Err(ProtoError::InvalidMagic(self.magic));
        }
        if self.version != IPC_VERSION {
            return Err(ProtoError::UnsupportedVersion(self.version));
        }
        if self.payload_len > IPC_MAX_PAYLOAD_BYTES {
            return Err(ProtoError::PayloadTooLarge {
                len: self.payload_len as usize,
                max: IPC_MAX_PAYLOAD_BYTES as usize,
            });
        }
        Ok(())
    }
}

// ============================================================================
// 5. Pre-Allocated 1536B PacketSlot (Cacheline-Aligned, Zero-Alloc Hot Path)
// ============================================================================

/// Fixed 1536-byte packet slot:
/// - `buf[0..64)`: headroom for outer header/nonce construction
/// - `buf[64..1472)`: up to 1408 bytes plaintext/ciphertext payload
/// - `buf[1472..1488)`: 16-byte AEAD authentication tag tailroom
/// - remaining 48 bytes: slot metadata (`total_wire_len`, offsets, `slab_idx`)
#[repr(C, align(64))]
#[derive(Clone, Copy, Debug)]
pub struct PacketSlot {
    pub buf: [u8; 1488],
    pub total_wire_len: u32,
    pub payload_offset: u16,
    pub payload_len: u16,
    pub slab_idx: u32,
    pub flags: u32,
    pub reserved: [u8; 32],
}

impl Default for PacketSlot {
    fn default() -> Self {
        Self {
            buf: [0u8; 1488],
            total_wire_len: 0,
            payload_offset: PACKET_HEADROOM_BYTES as u16,
            payload_len: 0,
            slab_idx: 0,
            flags: 0,
            reserved: [0u8; 32],
        }
    }
}

// ============================================================================
// 6. Shared Cross-Module Media & Network Domain Enums/Structs
// ============================================================================

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Bgra8Unorm = 0,
    Rgba8Unorm = 1,
    Nv12 = 2,
    P010 = 3,
    Rgb10A2 = 4,
    Yuv444 = 5,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorSpace {
    Bt709Limited = 0,
    Bt709Full = 1,
    Bt2020PqHdr = 2,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodecType {
    H264 = 1,
    Hevc = 2,
    Av1 = 3,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodingProfileMode {
    LowLatencyGaming = 0,
    OfficeTextSharp = 1,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HardwareBackend {
    WindowsNvenc = 1,
    WindowsAmf = 2,
    WindowsIntelVpl = 3,
    WindowsMediaFoundation = 4,
    MacOsVideoToolbox = 5,
    AndroidMediaCodec = 6,
    SoftwareFallback = 255,
}

/// 6-tier P2P waterfall path classification (Tier 0 .. Tier 5).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum NetPathType {
    LanDirect = 0,
    WanIpv6Direct = 1,
    WanPortMapDirect = 2,
    WanStunConeP2p = 3,
    WanSymmetricP2p = 4,
    WanRelayFallback = 5,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathProfile {
    Lan {
        fec_ratio_pct: u8,
    },
    WanP2p {
        jitter_buffer_min_ms: u16,
        jitter_buffer_max_ms: u16,
        enable_ltr_frames: bool,
        enable_opus_fec: bool,
        nat_keepalive_sec: u16,
    },
}

impl Default for PathProfile {
    fn default() -> Self {
        Self::WanP2p {
            jitter_buffer_min_ms: 2,
            jitter_buffer_max_ms: 15,
            enable_ltr_frames: true,
            enable_opus_fec: true,
            nat_keepalive_sec: CGNAT_KEEPALIVE_INTERVAL_SEC as u16,
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathState {
    Active = 0,
    PathMigrating = 1,
    RelayToP2pUpgrade = 2,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct FrameTimestamp {
    pub capture_start_us: u64,
    pub capture_done_us: u64,
    pub encode_done_us: u64,
    pub frame_seq: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct DirtyRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[cfg(test)]
mod contract_layout_tests {
    use super::*;
    use core::mem::{align_of, size_of};

    #[test]
    fn wire_headers_match_exact_byte_sizes() {
        assert_eq!(size_of::<OuterHeader>(), 12);
        assert_eq!(size_of::<VideoPacketHeader>(), 24);
        assert_eq!(size_of::<AudioPacketHeader>(), 16);
        assert_eq!(size_of::<InputPacketHeader>(), 16);
        assert_eq!(size_of::<InputEventEntry>(), 16);
        assert_eq!(size_of::<CursorUpdateHeader>(), 16);
        assert_eq!(size_of::<CursorShapeMeta>(), 12);
        assert_eq!(size_of::<ControlStreamHeader>(), 16);
        assert_eq!(size_of::<TelemetrySyncPacket>(), 56);
        assert_eq!(size_of::<PunchProbePacket>(), 32);
        assert_eq!(size_of::<ZbIpcHeader>(), 16);
        assert_eq!(size_of::<FrameTimestamp>(), 32);
        assert_eq!(size_of::<DirtyRect>(), 16);
    }

    #[test]
    fn packet_slot_matches_1536b_cacheline_contract() {
        assert_eq!(size_of::<PacketSlot>(), ARENA_SLAB_SLOT_BYTES);
        assert_eq!(align_of::<PacketSlot>(), 64);
    }

    #[test]
    fn implicit_nonce_and_ipc_header_roundtrip() {
        let n_h2c = build_implicit_nonce(true, 3, 42);
        let n_c2h = build_implicit_nonce(false, 3, 42);
        assert_ne!(n_h2c, n_c2h);
        assert_eq!(n_h2c[0], 0x01);
        assert_eq!(n_c2h[0], 0x00);

        let hdr = ZbIpcHeader::new(IpcMsgType::StatusSnapshot, 99, 256, 0x01);
        assert!(hdr.validate().is_ok());
        let bytes = hdr.as_bytes();
        assert_eq!(bytes.len(), 16);
        let parsed = ZbIpcHeader::read_from_bytes(bytes).expect("valid 16B header");
        assert_eq!(parsed, hdr);
    }
}
