use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use async_trait::async_trait;
use bytes::{Buf, BufMut, BytesMut};
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_tungstenite::tungstenite::Message;
use zb_proto::{
    DeviceCode9, DeviceId, SIGNAL_HEARTBEAT_INTERVAL_SEC, SIGNAL_STANDBY_RING_BYTES,
};

use crate::contract::{
    CandidateKind, LocalEndpointProfile, NatBehaviorType, NetCandidate, NetError,
    PeerCandidateBundle, SignalingTransport,
};

pub const SIGNAL_FRAME_MAGIC: u16 = 0x5A53; // "ZS"
pub const SIGNAL_FRAME_VERSION: u8 = 0x01;
pub const STANDBY_HEARTBEAT_FRAME_BYTES: usize = 16;

pub const WS_OP_ADVERTISE_ENDPOINT: u8 = 0x10;
pub const WS_OP_EXCHANGE_CANDIDATES_REQ: u8 = 0x11;
pub const WS_OP_EXCHANGE_CANDIDATES_RESP: u8 = 0x12;
pub const WS_OP_FORWARD_FRAME: u8 = 0x13;
pub const WS_OP_ACK: u8 = 0x14;
pub const WS_OP_RELEASE_RELAY: u8 = 0x15;
pub const WS_OP_RELAY_UPGRADED: u8 = 0x16;
pub const WS_OP_ERR: u8 = 0x1F;
/// Exact wire size of an authenticated binary `WS_OP_RELEASE_RELAY` frame:
/// `header(4B) || session_id(4B) || role(1B) || new_path_tier(1B) || bind_token(16B) = 26B`.
pub const RELEASE_RELAY_FRAME_BYTES: usize = 26;

/// Magic bytes for UDP zero-decrypt micro-relay binding (`ZBRB`) and release (`ZBRU`) frames.
pub const RELAY_UDP_BIND_MAGIC: &[u8; 4] = b"ZBRB";
pub const RELAY_UDP_RELEASE_MAGIC: &[u8; 4] = b"ZBRU";
pub const RELAY_UDP_RELEASE_ACK_MAGIC: &[u8; 4] = b"ZBRK";
pub const RELAY_UDP_CTRL_FRAME_BYTES: usize = 25;
pub const RELAY_UDP_CTRL_ACK_BYTES: usize = 9;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StandbyMsgKind {
    Ping = 0x01,
    Pong = 0x02,
    PunchInvite = 0x03,
}

impl StandbyMsgKind {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x01 => Some(Self::Ping),
            0x02 => Some(Self::Pong),
            0x03 => Some(Self::PunchInvite),
            _ => None,
        }
    }
}

/// Fixed 16-byte binary standby signaling heartbeat frame (zero heap allocation, no JSON).
///
/// Layout (Little-Endian):
/// - `[0..2]`   magic (`0x5A53`)
/// - `[2]`      version (`0x01`)
/// - `[3]`      msg_kind (`Ping=1`, `Pong=2`, `PunchInvite=3`)
/// - `[4..8]`   seq (`u32`)
/// - `[8..16]`  timestamp_ms (`u64`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StandbyHeartbeatFrame {
    pub msg_kind: StandbyMsgKind,
    pub seq: u32,
    pub timestamp_ms: u64,
}

impl StandbyHeartbeatFrame {
    pub const fn new_ping(seq: u32, timestamp_ms: u64) -> Self {
        Self {
            msg_kind: StandbyMsgKind::Ping,
            seq,
            timestamp_ms,
        }
    }

    pub const fn new_pong(seq: u32, timestamp_ms: u64) -> Self {
        Self {
            msg_kind: StandbyMsgKind::Pong,
            seq,
            timestamp_ms,
        }
    }

    /// Encodes the 16-byte heartbeat frame directly into `out` with zero heap allocation.
    #[inline]
    pub fn encode_into(&self, out: &mut [u8; STANDBY_HEARTBEAT_FRAME_BYTES]) {
        let m = SIGNAL_FRAME_MAGIC.to_le_bytes();
        let s = self.seq.to_le_bytes();
        let t = self.timestamp_ms.to_le_bytes();
        out[0] = m[0];
        out[1] = m[1];
        out[2] = SIGNAL_FRAME_VERSION;
        out[3] = self.msg_kind as u8;
        out[4] = s[0];
        out[5] = s[1];
        out[6] = s[2];
        out[7] = s[3];
        out[8] = t[0];
        out[9] = t[1];
        out[10] = t[2];
        out[11] = t[3];
        out[12] = t[4];
        out[13] = t[5];
        out[14] = t[6];
        out[15] = t[7];
    }

    /// Decodes a 16-byte heartbeat frame with zero heap allocation.
    #[inline]
    pub fn decode(src: &[u8; STANDBY_HEARTBEAT_FRAME_BYTES]) -> Result<Self, NetError> {
        let magic = u16::from_le_bytes([src[0], src[1]]);
        if magic != SIGNAL_FRAME_MAGIC {
            return Err(NetError::Proto(zb_proto::ProtoError::InvalidMagic(magic)));
        }
        if src[2] != SIGNAL_FRAME_VERSION {
            return Err(NetError::Proto(zb_proto::ProtoError::UnsupportedVersion(
                src[2],
            )));
        }
        let msg_kind = StandbyMsgKind::from_u8(src[3])
            .ok_or(NetError::Proto(zb_proto::ProtoError::UnknownChannel(src[3])))?;
        let seq = u32::from_le_bytes([src[4], src[5], src[6], src[7]]);
        let timestamp_ms = u64::from_le_bytes([
            src[8], src[9], src[10], src[11], src[12], src[13], src[14], src[15],
        ]);
        Ok(Self {
            msg_kind,
            seq,
            timestamp_ms,
        })
    }
}

/// Fixed 8 KiB (`SIGNAL_STANDBY_RING_BYTES = 8192`) inline ring buffer for standby signaling.
/// Performs ZERO dynamic heap allocations across push, pop, wraparound, and frame decode.
#[derive(Debug, Clone)]
pub struct StandbyRingBuffer {
    buf: [u8; SIGNAL_STANDBY_RING_BYTES],
    read_pos: usize,
    write_pos: usize,
    len: usize,
}

impl StandbyRingBuffer {
    pub const fn new() -> Self {
        Self {
            buf: [0u8; SIGNAL_STANDBY_RING_BYTES],
            read_pos: 0,
            write_pos: 0,
            len: 0,
        }
    }

    #[inline]
    pub const fn capacity(&self) -> usize {
        SIGNAL_STANDBY_RING_BYTES
    }

    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub const fn free_space(&self) -> usize {
        SIGNAL_STANDBY_RING_BYTES - self.len
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn clear(&mut self) {
        self.read_pos = 0;
        self.write_pos = 0;
        self.len = 0;
    }

    /// Appends `data` into the 8 KiB ring buffer, wrapping around the end cleanly without allocating.
    pub fn push_bytes(&mut self, data: &[u8]) -> Result<(), NetError> {
        if data.len() > self.free_space() {
            return Err(NetError::Proto(zb_proto::ProtoError::PayloadTooLarge {
                len: data.len(),
                max: self.free_space(),
            }));
        }
        if data.is_empty() {
            return Ok(());
        }

        let first = (SIGNAL_STANDBY_RING_BYTES - self.write_pos).min(data.len());
        self.buf[self.write_pos..self.write_pos + first].copy_from_slice(&data[..first]);
        let rem = data.len() - first;
        if rem > 0 {
            self.buf[0..rem].copy_from_slice(&data[first..]);
        }
        self.write_pos = (self.write_pos + data.len()) % SIGNAL_STANDBY_RING_BYTES;
        self.len += data.len();
        Ok(())
    }

    /// Peeks `dst.len()` bytes without advancing `read_pos`. Returns `false` if fewer bytes exist.
    pub fn peek_exact(&self, dst: &mut [u8]) -> bool {
        if dst.len() > self.len {
            return false;
        }
        if dst.is_empty() {
            return true;
        }
        let first = (SIGNAL_STANDBY_RING_BYTES - self.read_pos).min(dst.len());
        dst[..first].copy_from_slice(&self.buf[self.read_pos..self.read_pos + first]);
        let rem = dst.len() - first;
        if rem > 0 {
            dst[first..].copy_from_slice(&self.buf[0..rem]);
        }
        true
    }

    /// Consumes `dst.len()` bytes into `dst`, handling wraparound with zero heap allocation.
    pub fn pop_exact(&mut self, dst: &mut [u8]) -> bool {
        if !self.peek_exact(dst) {
            return false;
        }
        self.read_pos = (self.read_pos + dst.len()) % SIGNAL_STANDBY_RING_BYTES;
        self.len -= dst.len();
        true
    }

    /// Encodes and pushes a 16-byte heartbeat frame into the ring buffer with zero allocation.
    pub fn push_heartbeat(&mut self, frame: &StandbyHeartbeatFrame) -> Result<(), NetError> {
        let mut raw = [0u8; STANDBY_HEARTBEAT_FRAME_BYTES];
        frame.encode_into(&mut raw);
        self.push_bytes(&raw)
    }

    /// Pops and decodes the next 16-byte heartbeat frame if available, with zero allocation.
    pub fn pop_heartbeat(&mut self) -> Result<Option<StandbyHeartbeatFrame>, NetError> {
        if self.len < STANDBY_HEARTBEAT_FRAME_BYTES {
            return Ok(None);
        }
        let mut raw = [0u8; STANDBY_HEARTBEAT_FRAME_BYTES];
        self.pop_exact(&mut raw);
        StandbyHeartbeatFrame::decode(&raw).map(Some)
    }
}

impl Default for StandbyRingBuffer {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// Compact Binary WebSocket Signaling Frame Codec (No JSON Tree)
// ============================================================================

fn put_socket_addr(buf: &mut BytesMut, addr: SocketAddr) {
    match addr {
        SocketAddr::V4(v4) => {
            buf.put_u8(4);
            buf.put_slice(&v4.ip().octets());
            buf.put_u16_le(v4.port());
        }
        SocketAddr::V6(v6) => {
            buf.put_u8(6);
            buf.put_slice(&v6.ip().octets());
            buf.put_u16_le(v6.port());
        }
    }
}

fn get_socket_addr(buf: &mut &[u8]) -> Result<SocketAddr, NetError> {
    if buf.is_empty() {
        return Err(NetError::Signaling("truncated socket addr family".into()));
    }
    let fam = buf.get_u8();
    match fam {
        4 => {
            if buf.len() < 6 {
                return Err(NetError::Signaling("truncated IPv4 socket addr".into()));
            }
            let mut oct = [0u8; 4];
            buf.copy_to_slice(&mut oct);
            let port = buf.get_u16_le();
            Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(oct)), port))
        }
        6 => {
            if buf.len() < 18 {
                return Err(NetError::Signaling("truncated IPv6 socket addr".into()));
            }
            let mut oct = [0u8; 16];
            buf.copy_to_slice(&mut oct);
            let port = buf.get_u16_le();
            Ok(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(oct)), port))
        }
        other => Err(NetError::Signaling(format!("invalid IP family: {other}"))),
    }
}

fn put_candidate(buf: &mut BytesMut, cand: &NetCandidate) {
    buf.put_u32_le(cand.candidate_id);
    buf.put_u8(cand.kind as u8);
    buf.put_u32_le(cand.priority);
    put_socket_addr(buf, cand.addr);
}

fn get_candidate(buf: &mut &[u8]) -> Result<NetCandidate, NetError> {
    if buf.len() < 9 {
        return Err(NetError::Signaling("truncated NetCandidate".into()));
    }
    let candidate_id = buf.get_u32_le();
    let kind = match buf.get_u8() {
        0 => CandidateKind::HostLan,
        1 => CandidateKind::Ipv6Global,
        2 => CandidateKind::PortMapped,
        3 => CandidateKind::ServerReflexive,
        4 => CandidateKind::Relay,
        other => return Err(NetError::Signaling(format!("invalid candidate kind: {other}"))),
    };
    let priority = buf.get_u32_le();
    let addr = get_socket_addr(buf)?;
    Ok(NetCandidate {
        candidate_id,
        kind,
        addr,
        priority,
    })
}

fn nat_behavior_from_u8(v: u8) -> NatBehaviorType {
    match v {
        1 => NatBehaviorType::OpenInternet,
        2 => NatBehaviorType::FullConeNat1,
        3 => NatBehaviorType::AddressRestrictedNat2,
        4 => NatBehaviorType::PortRestrictedNat3,
        5 => NatBehaviorType::SymmetricLinearDeltaNat4,
        6 => NatBehaviorType::SymmetricRandomNat4,
        _ => NatBehaviorType::Unknown,
    }
}

fn write_ws_header(buf: &mut BytesMut, op: u8) {
    buf.put_u16_le(SIGNAL_FRAME_MAGIC);
    buf.put_u8(SIGNAL_FRAME_VERSION);
    buf.put_u8(op);
}

fn check_ws_header(buf: &mut &[u8], expected_op: u8) -> Result<(), NetError> {
    if buf.len() < 4 {
        return Err(NetError::Signaling("signaling frame shorter than 4B".into()));
    }
    let magic = buf.get_u16_le();
    let ver = buf.get_u8();
    let op = buf.get_u8();
    if magic != SIGNAL_FRAME_MAGIC {
        return Err(NetError::Proto(zb_proto::ProtoError::InvalidMagic(magic)));
    }
    if ver != SIGNAL_FRAME_VERSION {
        return Err(NetError::Proto(zb_proto::ProtoError::UnsupportedVersion(ver)));
    }
    if op != expected_op {
        return Err(NetError::Signaling(format!(
            "unexpected signaling op: expected {expected_op:#04x}, got {op:#04x}"
        )));
    }
    Ok(())
}

pub fn encode_advertise_frame(profile: &LocalEndpointProfile) -> Vec<u8> {
    let mut buf = BytesMut::with_capacity(64 + profile.candidates.len() * 28);
    write_ws_header(&mut buf, WS_OP_ADVERTISE_ENDPOINT);
    buf.put_slice(&profile.device_id.0);
    buf.put_u32_le(profile.device_code.map_or(0, |c| c.0));
    buf.put_slice(&profile.ed25519_public);
    buf.put_u8(profile.nat_type as u8);
    buf.put_i16_le(profile.nat_port_delta);
    buf.put_u16_le(profile.candidates.len().min(u16::MAX as usize) as u16);
    for c in profile.candidates.iter().take(u16::MAX as usize) {
        put_candidate(&mut buf, c);
    }
    buf.to_vec()
}

pub fn decode_advertise_frame(raw: &[u8]) -> Result<LocalEndpointProfile, NetError> {
    let mut cur = raw;
    check_ws_header(&mut cur, WS_OP_ADVERTISE_ENDPOINT)?;
    if cur.len() < 16 + 4 + 32 + 1 + 2 + 2 {
        return Err(NetError::Signaling("truncated advertise frame".into()));
    }
    let mut dev_id = [0u8; 16];
    cur.copy_to_slice(&mut dev_id);
    let code_raw = cur.get_u32_le();
    let device_code = if code_raw == 0 {
        None
    } else {
        Some(DeviceCode9(code_raw))
    };
    let mut ed25519_public = [0u8; 32];
    cur.copy_to_slice(&mut ed25519_public);
    let nat_type = nat_behavior_from_u8(cur.get_u8());
    let nat_port_delta = cur.get_i16_le();
    let count = cur.get_u16_le() as usize;
    let mut candidates = Vec::with_capacity(count.min(64));
    for _ in 0..count {
        candidates.push(get_candidate(&mut cur)?);
    }
    Ok(LocalEndpointProfile {
        device_id: DeviceId(dev_id),
        device_code,
        ed25519_public,
        nat_type,
        nat_port_delta,
        candidates,
    })
}

pub fn encode_exchange_candidates_req(peer_id: &DeviceId, local_candidates: &[NetCandidate]) -> Vec<u8> {
    let mut buf = BytesMut::with_capacity(24 + local_candidates.len() * 28);
    write_ws_header(&mut buf, WS_OP_EXCHANGE_CANDIDATES_REQ);
    buf.put_slice(&peer_id.0);
    buf.put_u16_le(local_candidates.len().min(u16::MAX as usize) as u16);
    for c in local_candidates.iter().take(u16::MAX as usize) {
        put_candidate(&mut buf, c);
    }
    buf.to_vec()
}

pub fn decode_exchange_candidates_req(raw: &[u8]) -> Result<(DeviceId, Vec<NetCandidate>), NetError> {
    let mut cur = raw;
    check_ws_header(&mut cur, WS_OP_EXCHANGE_CANDIDATES_REQ)?;
    if cur.len() < 18 {
        return Err(NetError::Signaling("truncated exchange_candidates req".into()));
    }
    let mut dev = [0u8; 16];
    cur.copy_to_slice(&mut dev);
    let count = cur.get_u16_le() as usize;
    let mut cands = Vec::with_capacity(count.min(64));
    for _ in 0..count {
        cands.push(get_candidate(&mut cur)?);
    }
    Ok((DeviceId(dev), cands))
}

pub fn encode_candidate_bundle_resp(bundle: &PeerCandidateBundle) -> Vec<u8> {
    let mut buf = BytesMut::with_capacity(96 + bundle.candidates.len() * 28);
    write_ws_header(&mut buf, WS_OP_EXCHANGE_CANDIDATES_RESP);
    buf.put_slice(&bundle.peer_id.0);
    buf.put_u8(bundle.nat_type as u8);
    buf.put_i16_le(bundle.nat_port_delta);
    buf.put_u64_le(bundle.punch_start_unix_ms);
    buf.put_slice(&bundle.punch_key);
    buf.put_u32_le(bundle.session_token);
    if let Some(relay) = bundle.relay_addr {
        buf.put_u8(1);
        put_socket_addr(&mut buf, relay);
    } else {
        buf.put_u8(0);
    }
    buf.put_u16_le(bundle.candidates.len().min(u16::MAX as usize) as u16);
    for c in bundle.candidates.iter().take(u16::MAX as usize) {
        put_candidate(&mut buf, c);
    }
    buf.to_vec()
}

pub fn decode_candidate_bundle_resp(raw: &[u8]) -> Result<PeerCandidateBundle, NetError> {
    let mut cur = raw;
    check_ws_header(&mut cur, WS_OP_EXCHANGE_CANDIDATES_RESP)?;
    if cur.len() < 16 + 1 + 2 + 8 + 32 + 4 + 1 {
        return Err(NetError::Signaling("truncated candidate bundle resp".into()));
    }
    let mut peer_id = [0u8; 16];
    cur.copy_to_slice(&mut peer_id);
    let nat_type = nat_behavior_from_u8(cur.get_u8());
    let nat_port_delta = cur.get_i16_le();
    let punch_start_unix_ms = cur.get_u64_le();
    let mut punch_key = [0u8; 32];
    cur.copy_to_slice(&mut punch_key);
    let session_token = cur.get_u32_le();
    let has_relay = cur.get_u8();
    let relay_addr = if has_relay != 0 {
        Some(get_socket_addr(&mut cur)?)
    } else {
        None
    };
    if cur.len() < 2 {
        return Err(NetError::Signaling("truncated candidate count".into()));
    }
    let count = cur.get_u16_le() as usize;
    let mut candidates = Vec::with_capacity(count.min(64));
    for _ in 0..count {
        candidates.push(get_candidate(&mut cur)?);
    }
    Ok(PeerCandidateBundle {
        peer_id: DeviceId(peer_id),
        nat_type,
        nat_port_delta,
        candidates,
        punch_start_unix_ms,
        punch_key,
        session_token,
        relay_addr,
    })
}

pub fn encode_forward_frame(peer_id: &DeviceId, payload: &[u8]) -> Vec<u8> {
    let mut buf = BytesMut::with_capacity(24 + payload.len());
    write_ws_header(&mut buf, WS_OP_FORWARD_FRAME);
    buf.put_slice(&peer_id.0);
    buf.put_u32_le(payload.len() as u32);
    buf.put_slice(payload);
    buf.to_vec()
}

pub fn decode_forward_frame(raw: &[u8]) -> Result<(DeviceId, Vec<u8>), NetError> {
    let mut cur = raw;
    check_ws_header(&mut cur, WS_OP_FORWARD_FRAME)?;
    if cur.len() < 20 {
        return Err(NetError::Signaling("truncated forward frame".into()));
    }
    let mut peer = [0u8; 16];
    cur.copy_to_slice(&mut peer);
    let len = cur.get_u32_le() as usize;
    if cur.len() < len {
        return Err(NetError::Signaling("truncated forward payload".into()));
    }
    Ok((DeviceId(peer), cur[..len].to_vec()))
}

pub fn encode_ack_frame() -> [u8; 4] {
    let m = SIGNAL_FRAME_MAGIC.to_le_bytes();
    [m[0], m[1], SIGNAL_FRAME_VERSION, WS_OP_ACK]
}

/// Encodes an authenticated 26-byte binary `WS_OP_RELEASE_RELAY` frame:
/// `header(4B) || session_id(4B LE) || role(1B) || new_path_tier(1B) || bind_token(16B)`.
pub fn encode_release_relay_frame(
    session_id: u32,
    role: u8,
    new_path_tier: u8,
    bind_token: &[u8; 16],
) -> [u8; RELEASE_RELAY_FRAME_BYTES] {
    let mut out = [0u8; RELEASE_RELAY_FRAME_BYTES];
    let m = SIGNAL_FRAME_MAGIC.to_le_bytes();
    out[0] = m[0];
    out[1] = m[1];
    out[2] = SIGNAL_FRAME_VERSION;
    out[3] = WS_OP_RELEASE_RELAY;
    out[4..8].copy_from_slice(&session_id.to_le_bytes());
    out[8] = role;
    out[9] = new_path_tier;
    out[10..26].copy_from_slice(bind_token);
    out
}

/// Decodes an authenticated 26-byte `WS_OP_RELEASE_RELAY` frame into
/// `(session_id, role, new_path_tier, bind_token)`.
pub fn decode_release_relay_frame(raw: &[u8]) -> Result<(u32, u8, u8, [u8; 16]), NetError> {
    let mut cur = raw;
    check_ws_header(&mut cur, WS_OP_RELEASE_RELAY)?;
    if cur.len() < RELEASE_RELAY_FRAME_BYTES - 4 {
        return Err(NetError::Signaling("truncated release_relay frame".into()));
    }
    let session_id = cur.get_u32_le();
    let role = cur.get_u8();
    let new_path_tier = cur.get_u8();
    let mut bind_token = [0u8; 16];
    cur.copy_to_slice(&mut bind_token);
    Ok((session_id, role, new_path_tier, bind_token))
}

/// Encodes a 25-byte zero-allocation UDP `ZBRU` authenticated relay-release control frame
/// matching `services/zb-signal/src/relay.rs` (contains bind token only; zero media keys).
#[inline]
pub fn encode_udp_relay_release_frame(
    session_id: u32,
    role: u8,
    bind_token: &[u8; 16],
) -> [u8; RELAY_UDP_CTRL_FRAME_BYTES] {
    let mut out = [0u8; RELAY_UDP_CTRL_FRAME_BYTES];
    out[0..4].copy_from_slice(RELAY_UDP_RELEASE_MAGIC);
    out[4..8].copy_from_slice(&session_id.to_le_bytes());
    out[8] = role;
    out[9..25].copy_from_slice(bind_token);
    out
}

/// Parses a 9-byte UDP `ZBRK` relay-release acknowledgement frame into `(session_id, role)`.
#[inline]
pub fn decode_udp_relay_release_ack(raw: &[u8]) -> Option<(u32, u8)> {
    if raw.len() != RELAY_UDP_CTRL_ACK_BYTES || &raw[0..4] != RELAY_UDP_RELEASE_ACK_MAGIC {
        return None;
    }
    let session_id = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
    Some((session_id, raw[8]))
}

// ============================================================================
// StandbySignalClient (`SignalingTransport` + 8 KiB Zero-Alloc Heartbeat Ring)
// ============================================================================

struct StandbyRings {
    tx: StandbyRingBuffer,
    rx: StandbyRingBuffer,
}

/// Signaling client supporting:
/// 1. Fixed 8 KiB (`SIGNAL_STANDBY_RING_BYTES`) inline ring buffer for 45s 16-byte binary
///    standby heartbeats with ZERO dynamic heap allocations.
/// 2. Active WebSocket binary transport (`tokio-tungstenite`) for on-demand candidate exchange.
pub struct StandbySignalClient {
    endpoint_url: String,
    heartbeat_interval_secs: u64,
    rings: Mutex<StandbyRings>,
    heartbeat_seq: AtomicU32,
    last_pong_ms: AtomicU64,
}

impl StandbySignalClient {
    pub fn new(endpoint_url: impl Into<String>) -> Self {
        let rings = Mutex::new(StandbyRings {
            tx: StandbyRingBuffer::new(),
            rx: StandbyRingBuffer::new(),
        });
        // Prime OS mutex backing (e.g. macOS os_unfair_lock lazy box) once during construction
        // so the standby heartbeat loop performs strictly ZERO dynamic heap allocations.
        drop(rings.lock());
        Self {
            endpoint_url: endpoint_url.into(),
            heartbeat_interval_secs: SIGNAL_HEARTBEAT_INTERVAL_SEC,
            rings,
            heartbeat_seq: AtomicU32::new(1),
            last_pong_ms: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn endpoint_url(&self) -> &str {
        &self.endpoint_url
    }

    #[inline]
    pub const fn heartbeat_interval_secs(&self) -> u64 {
        self.heartbeat_interval_secs
    }

    #[inline]
    pub fn last_pong_ms(&self) -> u64 {
        self.last_pong_ms.load(Ordering::Relaxed)
    }

    /// Enqueues a 16-byte binary standby heartbeat ping into the 8 KiB TX ring buffer
    /// with ZERO dynamic heap allocations.
    pub fn enqueue_standby_ping(&self, now_ms: u64) -> Result<StandbyHeartbeatFrame, NetError> {
        let seq = self.heartbeat_seq.fetch_add(1, Ordering::Relaxed);
        let frame = StandbyHeartbeatFrame::new_ping(seq, now_ms);
        let mut rings = self
            .rings
            .lock()
            .map_err(|_| NetError::Signaling("standby rings lock poisoned".into()))?;
        rings.tx.push_heartbeat(&frame)?;
        Ok(frame)
    }

    /// Pops one 16-byte encoded frame from the 8 KiB TX ring buffer with ZERO allocation.
    pub fn drain_tx_heartbeat(
        &self,
        out: &mut [u8; STANDBY_HEARTBEAT_FRAME_BYTES],
    ) -> Result<bool, NetError> {
        let mut rings = self
            .rings
            .lock()
            .map_err(|_| NetError::Signaling("standby rings lock poisoned".into()))?;
        Ok(rings.tx.pop_exact(out))
    }

    /// Feeds incoming raw standby stream bytes into the 8 KiB RX ring buffer with ZERO allocation.
    pub fn feed_rx_bytes(&self, bytes: &[u8]) -> Result<(), NetError> {
        let mut rings = self
            .rings
            .lock()
            .map_err(|_| NetError::Signaling("standby rings lock poisoned".into()))?;
        rings.rx.push_bytes(bytes)
    }

    /// Decodes the next 16-byte standby frame from the 8 KiB RX ring buffer with ZERO allocation.
    pub fn poll_rx_heartbeat(&self) -> Result<Option<StandbyHeartbeatFrame>, NetError> {
        let mut rings = self
            .rings
            .lock()
            .map_err(|_| NetError::Signaling("standby rings lock poisoned".into()))?;
        let frame = rings.rx.pop_heartbeat()?;
        if let Some(f) = frame {
            if f.msg_kind == StandbyMsgKind::Pong {
                self.last_pong_ms.store(f.timestamp_ms, Ordering::Relaxed);
            }
        }
        Ok(frame)
    }

    /// Executes one full 16-byte binary heartbeat ping/pong exchange over any async byte stream
    /// using the fixed 8 KiB ring buffers with ZERO dynamic heap allocations.
    pub async fn run_standby_heartbeat_tick<S>(
        &self,
        stream: &mut S,
        now_ms: u64,
    ) -> Result<StandbyHeartbeatFrame, NetError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let _ping = self.enqueue_standby_ping(now_ms)?;
        let mut tx_raw = [0u8; STANDBY_HEARTBEAT_FRAME_BYTES];
        if !self.drain_tx_heartbeat(&mut tx_raw)? {
            return Err(NetError::Signaling("standby tx ring unexpectedly empty".into()));
        }
        stream.write_all(&tx_raw).await?;

        let mut rx_raw = [0u8; STANDBY_HEARTBEAT_FRAME_BYTES];
        stream.read_exact(&mut rx_raw).await?;
        self.feed_rx_bytes(&rx_raw)?;
        self.poll_rx_heartbeat()?
            .ok_or_else(|| NetError::Signaling("incomplete standby heartbeat frame".into()))
    }

    /// Notifies `zb-signal` with the authenticated `(session_id, role, bind_token)` that a
    /// Tier 5 Relay session upgraded 0-RTT to direct P2P (`new_path_tier`) so the server can
    /// verify ownership and immediately tear down and reclaim the Relay binding.
    pub async fn notify_relay_released(
        &self,
        session_id: u32,
        role: u8,
        new_path_tier: u8,
        bind_token: &[u8; 16],
    ) -> Result<(), NetError> {
        let req = encode_release_relay_frame(session_id, role, new_path_tier, bind_token).to_vec();
        let resp = self.ws_roundtrip(req).await?;
        let mut cur = resp.as_slice();
        check_ws_header(&mut cur, WS_OP_ACK)
    }

    async fn ws_roundtrip(&self, outbound: Vec<u8>) -> Result<Vec<u8>, NetError> {
        let (mut ws, _resp) = tokio_tungstenite::connect_async(&self.endpoint_url)
            .await
            .map_err(|e| NetError::Signaling(format!("WebSocket connect failed: {e}")))?;

        ws.send(Message::Binary(outbound))
            .await
            .map_err(|e| NetError::Signaling(format!("WebSocket send failed: {e}")))?;

        while let Some(msg) = ws.next().await {
            match msg {
                Ok(Message::Binary(data)) => {
                    let _ = ws.close(None).await;
                    return Ok(data);
                }
                Ok(Message::Ping(payload)) => {
                    let _ = ws.send(Message::Pong(payload)).await;
                }
                Ok(Message::Close(_)) => {
                    return Err(NetError::Signaling("WebSocket closed before response".into()));
                }
                Ok(_) => {}
                Err(e) => {
                    return Err(NetError::Signaling(format!("WebSocket recv failed: {e}")));
                }
            }
        }
        Err(NetError::Signaling("WebSocket stream ended without response".into()))
    }
}

#[async_trait]
impl SignalingTransport for StandbySignalClient {
    async fn advertise_endpoint(&self, profile: &LocalEndpointProfile) -> Result<(), NetError> {
        let req = encode_advertise_frame(profile);
        let resp = self.ws_roundtrip(req).await?;
        let mut cur = resp.as_slice();
        check_ws_header(&mut cur, WS_OP_ACK)
    }

    async fn exchange_candidates(
        &self,
        peer_id: &DeviceId,
        local_candidates: &[NetCandidate],
    ) -> Result<PeerCandidateBundle, NetError> {
        let req = encode_exchange_candidates_req(peer_id, local_candidates);
        let resp = self.ws_roundtrip(req).await?;
        decode_candidate_bundle_resp(&resp)
    }

    async fn send_signaling_frame(&self, peer_id: &DeviceId, payload: &[u8]) -> Result<(), NetError> {
        let req = encode_forward_frame(peer_id, payload);
        let resp = self.ws_roundtrip(req).await?;
        let mut cur = resp.as_slice();
        check_ws_header(&mut cur, WS_OP_ACK)
    }
}
