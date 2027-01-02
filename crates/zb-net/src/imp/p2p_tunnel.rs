//! End-to-end cross-network P2P engine bridging ZeroBound's 6-tier NAT traversal waterfall,
//! RFC 5389 dual-STUN probing, 1-RTT `Noise_IK` handshake, in-place `ZbAeadCipher` encryption,
//! 128-bit `AntiReplayTracker`, 4B `SessionID` 0-RTT migration, and Tier 5 encrypted Relay
//! fallback with a 30-second silent P2P upgrader.
//!
//! Designed so both macOS and Windows zero-copy hardware H.264 engines (`MacLiveHost` /
//! `MainFlutterWindowLive` / `zb_live_h264_win`) stream seamlessly across arbitrary NATs without
//! modifying any Milestone 0 locked contract files.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rand::RngCore;
use socket2::{Domain, Protocol, SockRef, Socket, Type};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{mpsc, watch};
use zb_crypto::{
    AntiReplayTracker, CipherSuite, InMemoryTrustStore, LocalDeviceKeypair, NoiseHandshakeSession,
    NoiseIkSession, SessionAead, TrustStore, TrustedPeerRecord, ZbAeadCipher, expand_seq_64,
};
use zb_proto::wire::write_punch_probe;
use zb_proto::{
    AEAD_TAG_BYTES, ChannelId, DeviceId, PACKET_HEADROOM_BYTES, PacketSlot, PunchProbePacket,
    WAN_RELAY_FALLBACK_TIMEOUT_MS,
};

use crate::contract::{
    MAX_SYMMETRIC_DURATION_MS, MAX_SYMMETRIC_PROBE_BYTES, MAX_SYMMETRIC_SOCKETS,
    MAX_SYMMETRIC_TARGET_PORTS, NatBehaviorType, SOCKET_RECV_SEND_BUF_BYTES,
};
use crate::imp::port_map::{
    SSDP_MULTICAST_V4, UPNP_MAX_HTTP_RESPONSE_BYTES, UPNP_ST_IGD_V1, encode_ssdp_msearch,
    encode_upnp_add_port_mapping_http, encode_upnp_get_external_ip_http, is_upnp_http_ok,
    parse_igd_control_url, parse_ssdp_location, parse_upnp_external_ip_response,
};
use crate::imp::punch_cone::{
    PUNCH_FLAG_IS_HOST_SENDER, PUNCH_MSG_ACK, PUNCH_MSG_PROBE, PUNCH_MSG_RELAY_UPGRADE,
    PUNCH_TIER_IPV6, PUNCH_TIER_LAN, PUNCH_TIER_PORTMAP, PUNCH_TIER_STUN_CONE,
    PUNCH_TIER_SYMMETRIC, build_signed_punch_probe, verify_incoming_punch_probe,
};
use crate::imp::symmetric_punch::build_linear_delta_ports;
use crate::imp::waterfall::is_global_unicast_ipv6;

const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
const STUN_BINDING_REQUEST: u16 = 0x0001;
const STUN_BINDING_SUCCESS: u16 = 0x0101;
const STUN_ATTR_MAPPED_ADDR: u16 = 0x0001;
const STUN_ATTR_XOR_MAPPED_ADDR: u16 = 0x0020;

const OUTER_HDR_BYTES: usize = 12;
const MAX_TUNNEL_PLAINTEXT_BYTES: usize = 1140; // 12 + 1140 + 16 = 1168B <= 1200B MTU
const INNER_DATA_HDR_BYTES: usize = 4; // [stream_seq: u32]
const INNER_ACK_BYTES: usize = 12; // [ack_seq: u32][sack_bits: u64]
const MAX_INFLIGHT_PACKETS: usize = 512;
const PUNCH_TEMP_SOCK_BUF_BYTES: usize = 64 * 1024;
const ACK_EVERY_N_PACKETS: u32 = 16;
const MAX_PACKET_RETRANSMITS: u32 = 64;
const MAX_RX_REORDER_PACKETS: usize = 2048;
const MAX_LOCAL_TCP_BACKLOG_CHUNKS: usize = 2048;
const PEER_INACTIVITY_TIMEOUT_SECS: u64 = 45;
const CGNAT_KEEPALIVE_SECS: u64 = 15;
const RELAY_UPGRADE_INTERVAL_SECS: u64 = 30;
const HANDSHAKE_TIMEOUT_MS: u64 = 3_500;
const PURE_P2P_PUNCH_TIMEOUT_PHASE0_MS: u64 = 900;
const PURE_P2P_PUNCH_TIMEOUT_RETRY_MS: u64 = 650;

const TUNNEL_CH_DATA: u8 = ChannelId::ReliableControl as u8; // 0x04
const TUNNEL_CH_ACK: u8 = ChannelId::ProbeHeartbeat as u8; // 0x05
const TUNNEL_CH_NOISE: u8 = ChannelId::Handshake as u8; // 0xF0
const TUNNEL_CH_PUNCH: u8 = ChannelId::PunchProbe as u8; // 0xF1

const PUNCH_WIRE_BYTES: usize = core::mem::size_of::<PunchProbePacket>();

#[inline]
fn encode_punch_bytes(pkt: &PunchProbePacket) -> [u8; PUNCH_WIRE_BYTES] {
    let mut out = [0u8; PUNCH_WIRE_BYTES];
    let _ = write_punch_probe(pkt, &mut out);
    out
}

const DATA_FLAG_FIN: u8 = 0x01;
const ACK_FLAG_KEEPALIVE: u8 = 0x01;

/// Wire candidate exchanged over signaling (`services/zb-signal-cf`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelCandidate {
    pub kind: String, // "lan" | "ipv6" | "port_mapped" | "stun" | "relay"
    pub addr: SocketAddr,
    pub priority: u32,
}

/// Prepared warm UDP socket + dual-STUN NAT classification result.
#[derive(Debug, Clone)]
pub struct PreparedP2pSocket {
    pub handle: u64,
    pub local_port: u16,
    pub nat_type: NatBehaviorType,
    pub nat_port_delta: i16,
    pub candidates: Vec<TunnelCandidate>,
}

/// Parameters required to launch a Host or Client P2P punch + encrypted tunnel session.
#[derive(Debug, Clone)]
pub struct P2pSessionLaunchConfig {
    pub prepared_handle: u64,
    pub is_host: bool,
    pub session_id: u32,
    pub session_token: u32,
    pub punch_key: [u8; 32],
    pub punch_start_unix_ms: u64,
    pub server_unix_ms: u64,
    pub punch_delay_ms: Option<u64>,
    pub peer_x25519_pub: [u8; 32],
    pub peer_ed25519_pub: [u8; 32],
    pub peer_nat_type: NatBehaviorType,
    pub peer_nat_delta: i16,
    /// Disjoint phase index (`0..=7`) for fast sequential multi-phase asymmetric NAT4<->NAT3 punching.
    pub punch_phase: u8,
    pub peer_candidates: Vec<TunnelCandidate>,
    pub host_target_port: u16,
    /// When `false` (default for Cloudflare signaling), never falls back to slow TCP/WSS relay;
    /// runs pure P2P waterfall and reports exact NAT/IPv6 diagnostics if unreachable.
    pub allow_relay: bool,
    /// When `true` and local NAT is Cone (non-symmetric), returns the still-open warm UDP socket
    /// back into `warm_sockets` under `prepared_handle` if a pure-P2P phase misses, preserving
    /// all router NAT3 pinholes cumulatively across sequential phases (`256 -> 512 -> ... -> 2048`).
    pub reuse_warm_on_fail: bool,
}

/// Live observable state for UI / FFI status polling.
#[derive(Debug, Clone)]
pub struct P2pSessionStatus {
    pub state: String, // "punching" | "handshaking" | "connected" | "need_relay" | "failed" | "closed"
    pub link_badge: u8, // 0=LAN, 1=IPv6 P2P, 2=NAT Punch P2P, 3=Relay
    pub rtt_ms: f32,
    pub peer_addr: String,
    pub local_tunnel_port: u16,
    pub relay_bridge_port: u16,
    pub need_relay: bool,
    pub upgraded_to_p2p: bool,
    pub error: String,
}

struct WarmSocketEntry {
    v4_socket: std::net::UdpSocket,
    v6_socket: Option<std::net::UdpSocket>,
    bind_v4_ip: Option<Ipv4Addr>,
    nat_type: NatBehaviorType,
    created_at: Instant,
}

struct ActiveSessionEntry {
    shutdown_tx: watch::Sender<bool>,
    state: Arc<Mutex<P2pSessionStatus>>,
}

struct BridgeContext {
    transport_sid: u32,
    cfg: P2pSessionLaunchConfig,
    upgrade_udp: Option<Arc<UdpSocket>>,
    status_state: Arc<Mutex<P2pSessionStatus>>,
    link_badge_atomic: Arc<AtomicU8>,
    rtt_us_atomic: Arc<AtomicU32>,
    upgraded_atomic: Arc<AtomicBool>,
}

struct P2pRegistry {
    runtime: tokio::runtime::Runtime,
    identity: LocalDeviceKeypair,
    next_handle: AtomicU64,
    warm_sockets: Mutex<HashMap<u64, WarmSocketEntry>>,
    sessions: Mutex<HashMap<u64, ActiveSessionEntry>>,
}

fn persistent_identity_path() -> Option<std::path::PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")?;
        let mut p = std::path::PathBuf::from(home);
        p.push("Library");
        p.push("Application Support");
        p.push("ZeroBound");
        p.push("device_key.bin");
        Some(p)
    }
    #[cfg(target_os = "windows")]
    {
        let app_data = std::env::var_os("APPDATA")?;
        let mut p = std::path::PathBuf::from(app_data);
        p.push("ZeroBound");
        p.push("device_key.bin");
        Some(p)
    }
    #[cfg(target_os = "android")]
    {
        Some(std::path::PathBuf::from(
            "/data/user/0/com.zerobound.client/files/device_key.bin",
        ))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "android")))]
    {
        let home = std::env::var_os("HOME")?;
        let mut p = std::path::PathBuf::from(home);
        p.push(".config");
        p.push("zerobound");
        p.push("device_key.bin");
        Some(p)
    }
}

fn load_or_create_persistent_identity() -> LocalDeviceKeypair {
    if let Some(path) = persistent_identity_path() {
        if let Ok(mut bytes) = std::fs::read(&path) {
            if bytes.len() == 32 {
                let mut seed = [0u8; 32];
                seed.copy_from_slice(&bytes);
                bytes.fill(0);
                return LocalDeviceKeypair::from_ed25519_seed(seed);
            }
            bytes.fill(0);
        }
        let mut seed = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut seed);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = path.with_extension("bin.tmp");
        let write_ok = {
            use std::io::Write;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            opts.open(&tmp).and_then(|mut f| f.write_all(&seed)).is_ok()
        };
        if write_ok {
            let _ = std::fs::rename(&tmp, &path);
        }
        return LocalDeviceKeypair::from_ed25519_seed(seed);
    }
    LocalDeviceKeypair::generate()
}

static REGISTRY: OnceLock<P2pRegistry> = OnceLock::new();

fn registry() -> &'static P2pRegistry {
    REGISTRY.get_or_init(|| {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("zb-p2p")
            .enable_all()
            .build()
            .expect("failed to initialize zb-p2p tokio runtime");
        P2pRegistry {
            runtime,
            identity: load_or_create_persistent_identity(),
            next_handle: AtomicU64::new(1),
            warm_sockets: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
        }
    })
}

/// Returns this process's stable identity (Ed25519 + X25519 public keys & derived DeviceId).
pub fn local_identity_json() -> String {
    let reg = registry();
    let dev_id = reg.identity.device_id();
    format!(
        "{{\"deviceId\":\"{}\",\"ed25519PubHex\":\"{}\",\"x25519PubHex\":\"{}\"}}",
        bytes_to_hex(&dev_id.0),
        bytes_to_hex(&reg.identity.ed25519_public_bytes()),
        bytes_to_hex(&reg.identity.x25519_public_bytes()),
    )
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn bytes_to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

pub fn hex_to_bytes(hex: &str) -> Option<Vec<u8>> {
    let trimmed = hex.trim();
    if !trimmed.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(trimmed.len() / 2);
    let raw = trimmed.as_bytes();
    for i in (0..raw.len()).step_by(2) {
        let hi = hex_nibble(raw[i])?;
        let lo = hex_nibble(raw[i + 1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

pub fn nat_type_to_wire(nat: NatBehaviorType) -> &'static str {
    match nat {
        NatBehaviorType::OpenInternet => "open",
        NatBehaviorType::FullConeNat1 => "full_cone",
        NatBehaviorType::AddressRestrictedNat2 => "restricted_cone",
        NatBehaviorType::PortRestrictedNat3 => "port_restricted_cone",
        NatBehaviorType::SymmetricLinearDeltaNat4 => "symmetric_linear",
        NatBehaviorType::SymmetricRandomNat4 => "symmetric_random",
        NatBehaviorType::Unknown => "unknown",
    }
}

pub fn nat_type_from_wire(s: &str) -> NatBehaviorType {
    match s.trim().to_ascii_lowercase().as_str() {
        "open" | "open_internet" => NatBehaviorType::OpenInternet,
        "full_cone" | "nat1" => NatBehaviorType::FullConeNat1,
        "restricted_cone" | "nat2" => NatBehaviorType::AddressRestrictedNat2,
        "port_restricted_cone" | "cone" | "nat3" => NatBehaviorType::PortRestrictedNat3,
        "symmetric_linear" | "symmetric_delta" => NatBehaviorType::SymmetricLinearDeltaNat4,
        "symmetric_random" | "symmetric" | "nat4" => NatBehaviorType::SymmetricRandomNat4,
        _ => NatBehaviorType::Unknown,
    }
}

// ---------------------------------------------------------------------------
// RFC 5389 STUN Binding Request / XOR-MAPPED-ADDRESS Parser (zero deps)
// ---------------------------------------------------------------------------

/// Builds a 20-byte RFC 5389 STUN Binding Request with a random 12-byte transaction ID.
pub fn build_stun_binding_request(tx_id: &[u8; 12]) -> [u8; 20] {
    let mut pkt = [0u8; 20];
    pkt[0..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    pkt[2..4].copy_from_slice(&0u16.to_be_bytes());
    pkt[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    pkt[8..20].copy_from_slice(tx_id);
    pkt
}

/// Parses an RFC 5389 STUN Binding Response, verifying `tx_id` and extracting
/// `XOR-MAPPED-ADDRESS` (preferred) or `MAPPED-ADDRESS`.
pub fn parse_stun_binding_response(buf: &[u8], expected_tx_id: &[u8; 12]) -> Option<SocketAddr> {
    if buf.len() < 20 {
        return None;
    }
    let msg_type = u16::from_be_bytes([buf[0], buf[1]]);
    let msg_len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
    let cookie = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    if msg_type != STUN_BINDING_SUCCESS || cookie != STUN_MAGIC_COOKIE {
        return None;
    }
    if &buf[8..20] != expected_tx_id {
        return None;
    }
    let end = (20 + msg_len).min(buf.len());
    let mut offset = 20;
    let mut mapped_fallback: Option<SocketAddr> = None;

    while offset + 4 <= end {
        let attr_type = u16::from_be_bytes([buf[offset], buf[offset + 1]]);
        let attr_len = u16::from_be_bytes([buf[offset + 2], buf[offset + 3]]) as usize;
        offset += 4;
        if offset + attr_len > end {
            break;
        }
        let val = &buf[offset..offset + attr_len];
        if attr_type == STUN_ATTR_XOR_MAPPED_ADDR && attr_len >= 8 {
            let family = val[1];
            let xport = u16::from_be_bytes([val[2], val[3]]) ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
            if family == 0x01 && attr_len >= 8 {
                let xip = u32::from_be_bytes([val[4], val[5], val[6], val[7]]) ^ STUN_MAGIC_COOKIE;
                return Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(xip)), xport));
            } else if family == 0x02 && attr_len >= 20 {
                let mut mask = [0u8; 16];
                mask[0..4].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
                mask[4..16].copy_from_slice(expected_tx_id);
                let mut octets = [0u8; 16];
                for i in 0..16 {
                    octets[i] = val[4 + i] ^ mask[i];
                }
                return Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(octets)), xport));
            }
        } else if attr_type == STUN_ATTR_MAPPED_ADDR && attr_len >= 8 {
            let family = val[1];
            let port = u16::from_be_bytes([val[2], val[3]]);
            if family == 0x01 {
                mapped_fallback = Some(SocketAddr::new(
                    IpAddr::V4(Ipv4Addr::new(val[4], val[5], val[6], val[7])),
                    port,
                ));
            }
        }
        // STUN attributes are padded to 4-byte boundaries.
        let padded = (attr_len + 3) & !3;
        offset += padded;
    }
    mapped_fallback
}

#[cfg(target_os = "macos")]
fn macos_find_ifindex_for_ip(target: IpAddr) -> Option<u32> {
    use std::ffi::{c_char, c_int, c_uint, c_void};

    #[repr(C)]
    struct SockAddr {
        sa_len: u8,
        sa_family: u8,
        sa_data: [u8; 14],
    }

    #[repr(C)]
    struct SockAddrIn {
        sin_len: u8,
        sin_family: u8,
        sin_port: u16,
        sin_addr: u32,
        sin_zero: [u8; 8],
    }

    #[repr(C)]
    struct SockAddrIn6 {
        sin6_len: u8,
        sin6_family: u8,
        sin6_port: u16,
        sin6_flowinfo: u32,
        sin6_addr: [u8; 16],
        sin6_scope_id: u32,
    }

    #[repr(C)]
    struct IfAddrs {
        ifa_next: *mut IfAddrs,
        ifa_name: *mut c_char,
        ifa_flags: c_uint,
        ifa_addr: *mut SockAddr,
        ifa_netmask: *mut SockAddr,
        ifa_dstaddr: *mut SockAddr,
        ifa_data: *mut c_void,
    }

    unsafe extern "C" {
        fn getifaddrs(ifap: *mut *mut IfAddrs) -> c_int;
        fn freeifaddrs(ifa: *mut IfAddrs);
        fn if_nametoindex(ifname: *const c_char) -> c_uint;
    }

    const AF_INET: u8 = 2;
    const AF_INET6: u8 = 30;

    let mut head: *mut IfAddrs = std::ptr::null_mut();
    // SAFETY: Standard POSIX `getifaddrs` populates `head` and is always paired with `freeifaddrs`.
    if unsafe { getifaddrs(&mut head) } != 0 || head.is_null() {
        return None;
    }

    let mut found: Option<u32> = None;
    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: `cur` is a valid linked-list node allocated by `getifaddrs` until `freeifaddrs`.
        let node = unsafe { &*cur };
        if !node.ifa_addr.is_null() && !node.ifa_name.is_null() {
            // SAFETY: `node.ifa_addr` is non-null and holds at least `SockAddr` header bytes.
            let sa_hdr = unsafe { std::ptr::read_unaligned(node.ifa_addr) };
            let sa_len = usize::from(sa_hdr.sa_len);
            let matched = match (target, sa_hdr.sa_family) {
                (IpAddr::V4(v4), AF_INET) if sa_len >= std::mem::size_of::<SockAddrIn>() => {
                    // SAFETY: `family == AF_INET` and `sa_len >= size_of::<SockAddrIn>()` allow unaligned read.
                    let sa = unsafe { std::ptr::read_unaligned(node.ifa_addr.cast::<SockAddrIn>()) };
                    Ipv4Addr::from(u32::from_be(sa.sin_addr)) == v4
                }
                (IpAddr::V6(v6), AF_INET6) if sa_len >= std::mem::size_of::<SockAddrIn6>() => {
                    // SAFETY: `family == AF_INET6` and `sa_len >= size_of::<SockAddrIn6>()` allow unaligned read.
                    let sa = unsafe { std::ptr::read_unaligned(node.ifa_addr.cast::<SockAddrIn6>()) };
                    Ipv6Addr::from(sa.sin6_addr) == v6
                }
                _ => false,
            };
            if matched {
                // SAFETY: `node.ifa_name` is a valid NUL-terminated C string from `getifaddrs`.
                let idx = unsafe { if_nametoindex(node.ifa_name) };
                if idx != 0 {
                    found = Some(idx);
                    break;
                }
            }
        }
        cur = node.ifa_next;
    }
    // SAFETY: Releases the linked list allocated by `getifaddrs`.
    unsafe { freeifaddrs(head) };
    found
}

#[cfg(target_os = "windows")]
fn windows_disable_udp_connreset(std_sock: &std::net::UdpSocket) {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawSocket;

    const SIO_UDP_CONNRESET: u32 = 0x9800_000C;
    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn WSAIoctl(
            s: usize,
            dw_io_control_code: u32,
            lpv_in_buffer: *mut c_void,
            cb_in_buffer: u32,
            lpv_out_buffer: *mut c_void,
            cb_out_buffer: u32,
            lpcb_bytes_returned: *mut u32,
            lp_overlapped: *mut c_void,
            lp_completion_routine: *mut c_void,
        ) -> i32;
    }
    let mut enable: u32 = 0; // FALSE: suppress ICMP Port Unreachable WSAECONNRESET
    let mut bytes_returned: u32 = 0;
    // SAFETY: Valid Winsock2 handle and properly sized 4-byte BOOL input buffer.
    unsafe {
        let _ = WSAIoctl(
            std_sock.as_raw_socket() as usize,
            SIO_UDP_CONNRESET,
            (&mut enable as *mut u32).cast::<c_void>(),
            std::mem::size_of::<u32>() as u32,
            std::ptr::null_mut(),
            0,
            &mut bytes_returned,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
    }
}

fn bind_dns_udp_v4_ip(bind_ip: Ipv4Addr) -> std::io::Result<std::net::UdpSocket> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    #[cfg(target_os = "macos")]
    if !bind_ip.is_unspecified() && !bind_ip.is_loopback() {
        if let Some(if_idx) = macos_find_ifindex_for_ip(IpAddr::V4(bind_ip)) {
            let _ = sock.bind_device_by_index_v4(std::num::NonZeroU32::new(if_idx));
        }
    }
    sock.bind(&SocketAddr::new(IpAddr::V4(bind_ip), 0).into())?;
    let std_sock: std::net::UdpSocket = sock.into();
    #[cfg(target_os = "windows")]
    windows_disable_udp_connreset(&std_sock);
    Ok(std_sock)
}

fn bind_udp_v4_ip_with_buf(
    bind_ip: Ipv4Addr,
    port: u16,
    buf_bytes: usize,
) -> std::io::Result<std::net::UdpSocket> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    let _ = sock.set_reuse_address(true);
    let _ = sock.set_recv_buffer_size(buf_bytes);
    let _ = sock.set_send_buffer_size(buf_bytes);
    #[cfg(target_os = "macos")]
    if !bind_ip.is_unspecified() && !bind_ip.is_loopback() {
        if let Some(if_idx) = macos_find_ifindex_for_ip(IpAddr::V4(bind_ip)) {
            // Pin outbound/inbound packets directly onto the physical NIC (`IP_BOUND_IF`),
            // bypassing Clash / Mihomo / sing-box `utun` default routes at the macOS kernel level!
            let _ = sock.bind_device_by_index_v4(std::num::NonZeroU32::new(if_idx));
        }
    }
    sock.bind(&SocketAddr::new(IpAddr::V4(bind_ip), port).into())?;
    let std_sock: std::net::UdpSocket = sock.into();
    #[cfg(target_os = "windows")]
    windows_disable_udp_connreset(&std_sock);
    std_sock.set_nonblocking(true)?;
    Ok(std_sock)
}

fn bind_tuned_udp_v4_ip(bind_ip: Ipv4Addr, port: u16) -> std::io::Result<std::net::UdpSocket> {
    bind_udp_v4_ip_with_buf(bind_ip, port, SOCKET_RECV_SEND_BUF_BYTES)
}

/// Lightweight 64 KiB socket for Tier 4 temporary symmetric punch pools (63 sockets = ~8 MB
/// instead of ~504 MB of Windows Winsock AFD non-paged buffers); the single winning socket is
/// immediately promoted to 4 MB via `upgrade_udp_socket_buffers`.
fn bind_punch_udp_v4_ip(bind_ip: Ipv4Addr, port: u16) -> std::io::Result<std::net::UdpSocket> {
    bind_udp_v4_ip_with_buf(bind_ip, port, PUNCH_TEMP_SOCK_BUF_BYTES)
}

fn upgrade_udp_socket_buffers(sock: &UdpSocket) {
    let sock_ref = SockRef::from(sock);
    let _ = sock_ref.set_recv_buffer_size(SOCKET_RECV_SEND_BUF_BYTES);
    let _ = sock_ref.set_send_buffer_size(SOCKET_RECV_SEND_BUF_BYTES);
}

fn bind_tuned_udp_v4(port: u16) -> std::io::Result<std::net::UdpSocket> {
    bind_tuned_udp_v4_ip(Ipv4Addr::UNSPECIFIED, port)
}

fn bind_tuned_udp_v6_ip(bind_ip: Ipv6Addr, port: u16) -> std::io::Result<std::net::UdpSocket> {
    let sock = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    let _ = sock.set_only_v6(true);
    let _ = sock.set_reuse_address(true);
    let _ = sock.set_recv_buffer_size(SOCKET_RECV_SEND_BUF_BYTES);
    let _ = sock.set_send_buffer_size(SOCKET_RECV_SEND_BUF_BYTES);
    #[cfg(target_os = "macos")]
    if !bind_ip.is_unspecified() && !bind_ip.is_loopback() {
        if let Some(if_idx) = macos_find_ifindex_for_ip(IpAddr::V6(bind_ip)) {
            let _ = sock.bind_device_by_index_v6(std::num::NonZeroU32::new(if_idx));
        }
    }
    sock.bind(&SocketAddr::new(IpAddr::V6(bind_ip), port).into())?;
    let std_sock: std::net::UdpSocket = sock.into();
    std_sock.set_nonblocking(true)?;
    Ok(std_sock)
}

fn is_clash_fakeip(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    o[0] == 198 && (o[1] == 18 || o[1] == 19)
}

/// Skips an RFC 1035 domain name in `resp` starting at `start`, handling pure labels,
/// pure compression pointers (`0xC0 0xXX`), and mixed label+pointer chains cleanly.
fn skip_dns_name(resp: &[u8], start: usize) -> Option<usize> {
    let mut off = start;
    let mut steps = 0usize;
    while off < resp.len() && steps < 128 {
        steps += 1;
        let b = resp[off];
        if b == 0 {
            return Some(off + 1);
        }
        if (b & 0xC0) == 0xC0 {
            return (off + 2 <= resp.len()).then_some(off + 2);
        }
        if (b & 0xC0) != 0 {
            return None; // Invalid reserved label bits
        }
        let label_len = usize::from(b);
        off = off.checked_add(1 + label_len)?;
        if off > resp.len() {
            return None;
        }
    }
    None
}

/// Parses an RFC 1035 DNS response and returns the first non-FakeIP, non-loopback IPv4 A record.
fn parse_dns_a_response(
    resp: &[u8],
    expected_tx_id: &[u8; 2],
    question_end: usize,
) -> Option<Ipv4Addr> {
    if resp.len() < 12 || resp.len() < question_end || resp[0..2] != *expected_tx_id {
        return None;
    }
    let ancount = u16::from_be_bytes([resp[6], resp[7]]) as usize;
    let mut off = question_end;
    for _ in 0..ancount {
        off = skip_dns_name(resp, off)?;
        if off + 10 > resp.len() {
            return None;
        }
        let rtype = u16::from_be_bytes([resp[off], resp[off + 1]]);
        let rdlen = u16::from_be_bytes([resp[off + 8], resp[off + 9]]) as usize;
        off += 10;
        if off + rdlen > resp.len() {
            return None;
        }
        if rtype == 1 && rdlen == 4 {
            let ip = Ipv4Addr::new(resp[off], resp[off + 1], resp[off + 2], resp[off + 3]);
            if !is_clash_fakeip(ip) && !ip.is_unspecified() && !ip.is_loopback() {
                return Some(ip);
            }
        }
        off += rdlen;
    }
    None
}

/// Minimal RFC 1035 UDP DNS A-record query bound to the physical LAN IPv4 so Clash TUN FakeIP
/// (`198.18.0.0/15`) never intercepts STUN resolution or forces STUN UDP into `utun`.
fn query_direct_dns_a(domain: &str, bind_ip: Option<Ipv4Addr>) -> Option<Ipv4Addr> {
    let trimmed = domain.trim().trim_end_matches('.');
    if trimmed.is_empty() {
        return None;
    }
    let mut query = Vec::with_capacity(64);
    let mut tx_id = [0u8; 2];
    rand::thread_rng().fill_bytes(&mut tx_id);
    query.extend_from_slice(&tx_id);
    query.extend_from_slice(&[0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
    for label in trimmed.split('.') {
        let bytes = label.as_bytes();
        if bytes.is_empty() || bytes.len() > 63 {
            return None;
        }
        query.push(bytes.len() as u8);
        query.extend_from_slice(bytes);
    }
    query.push(0);
    query.extend_from_slice(&[0x00, 0x01, 0x00, 0x01]); // QTYPE=A, QCLASS=IN

    let sock = bind_dns_udp_v4_ip(bind_ip.unwrap_or(Ipv4Addr::UNSPECIFIED)).ok()?;
    let _ = sock.set_read_timeout(Some(Duration::from_millis(220)));
    let mut resp = [0u8; 512];

    for dns_ip in [
        Ipv4Addr::new(223, 5, 5, 5),
        Ipv4Addr::new(119, 29, 29, 29),
    ] {
        let dns_addr = SocketAddr::new(IpAddr::V4(dns_ip), 53);
        if sock.send_to(&query, dns_addr).is_err() {
            continue;
        }
        let Ok((n, src)) = sock.recv_from(&mut resp) else {
            continue;
        };
        if src.ip() != IpAddr::V4(dns_ip) {
            continue;
        }
        if let Some(ip) = parse_dns_a_response(&resp[..n], &tx_id, query.len()) {
            return Some(ip);
        }
    }
    None
}

fn stun_dns_cache() -> &'static Mutex<HashMap<String, (SocketAddr, Instant)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (SocketAddr, Instant)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn resolve_stun_endpoint_v4(entry: &str, bind_ip: Option<Ipv4Addr>) -> Option<SocketAddr> {
    if let Ok(sock_addr) = entry.parse::<SocketAddr>() {
        return sock_addr.is_ipv4().then_some(sock_addr);
    }
    if let Ok(map) = stun_dns_cache().lock() {
        if let Some(&(cached, ts)) = map.get(entry) {
            if ts.elapsed() < Duration::from_secs(600) {
                return Some(cached);
            }
        }
    }
    let (host, port_str) = entry.rsplit_once(':')?;
    let port: u16 = port_str.parse().ok()?;
    // Prefer direct 220ms UDP DNS over physical NIC first (avoids slow Windows getaddrinfo
    // stalls & Clash FakeIP); fall back to OS resolver only if direct UDP DNS fails.
    let resolved = query_direct_dns_a(host, bind_ip)
        .map(|ip| SocketAddr::new(IpAddr::V4(ip), port))
        .or_else(|| {
            entry.to_socket_addrs().ok().and_then(|addrs| {
                addrs.into_iter().find_map(|addr| match addr {
                    SocketAddr::V4(v4_sa)
                        if !is_clash_fakeip(*v4_sa.ip()) && !v4_sa.ip().is_loopback() =>
                    {
                        Some(SocketAddr::V4(v4_sa))
                    }
                    _ => None,
                })
            })
        });
    if let Some(addr) = resolved {
        if let Ok(mut map) = stun_dns_cache().lock() {
            if map.len() >= 64 {
                map.retain(|_, &mut (_, ts)| ts.elapsed() < Duration::from_secs(600));
                if map.len() >= 64 {
                    map.clear();
                }
            }
            map.insert(entry.to_owned(), (addr, Instant::now()));
        }
    }
    resolved
}

/// Opportunistic Tier 2 RFC 6886 NAT-PMP UDP mapping against the local `/24` gateway (`x.x.x.1:5351`).
/// Strictly rejects non-public external IPs (RFC 1918 private, RFC 6598 CGNAT `100.64.0.0/10`,
/// Clash FakeIP `198.18.0.0/15`, link-local, loopback) so CGNAT is never misclassified as NAT1.
fn try_nat_pmp_map_udp(lan_v4: Ipv4Addr, local_port: u16) -> Option<SocketAddr> {
    let o = lan_v4.octets();
    let gw = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(o[0], o[1], o[2], 1)), 5351);
    let sock = std::net::UdpSocket::bind(SocketAddr::new(IpAddr::V4(lan_v4), 0)).ok()?;
    let _ = sock.set_read_timeout(Some(Duration::from_millis(160)));

    // Step 1: Request external IPv4 address (version=0, opcode=0)
    sock.send_to(&[0u8, 0u8], gw).ok()?;
    let mut buf = [0u8; 32];
    let (n, src1) = sock.recv_from(&mut buf).ok()?;
    if src1 != gw || n < 12 || buf[0] != 0 || buf[1] != 128 || u16::from_be_bytes([buf[2], buf[3]]) != 0 {
        return None;
    }
    let ext_ip = Ipv4Addr::new(buf[8], buf[9], buf[10], buf[11]);
    if ext_ip.is_private() || !is_usable_lan_ipv4(ext_ip) {
        return None;
    }

    // Step 2: Request UDP port mapping (version=0, opcode=1, lifetime=1800s)
    let mut req = [0u8; 12];
    req[0] = 0;
    req[1] = 1; // Map UDP
    req[4..6].copy_from_slice(&local_port.to_be_bytes());
    req[6..8].copy_from_slice(&local_port.to_be_bytes());
    req[8..12].copy_from_slice(&1800u32.to_be_bytes());
    sock.send_to(&req, gw).ok()?;
    let (n2, src2) = sock.recv_from(&mut buf).ok()?;
    if src2 != gw || n2 < 16 || buf[0] != 0 || buf[1] != 129 || u16::from_be_bytes([buf[2], buf[3]]) != 0 {
        return None;
    }
    let ext_port = u16::from_be_bytes([buf[10], buf[11]]);
    if ext_port == 0 {
        return None;
    }
    Some(SocketAddr::new(IpAddr::V4(ext_ip), ext_port))
}

fn has_invalid_http_token_bytes(s: &str, forbid_xml_quotes: bool) -> bool {
    s.bytes().any(|b| {
        b <= 0x20 || b == 0x7F || (forbid_xml_quotes && (b == b'"' || b == b'<' || b == b'>'))
    })
}

fn parse_private_lan_http_url(url: &str) -> Option<(String, SocketAddr, String)> {
    let rest = url.strip_prefix("http://")?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if has_invalid_http_token_bytes(path, false) {
        return None;
    }
    let (host_str, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().ok()?),
        None => (authority, 80u16),
    };
    if port == 0 {
        return None;
    }
    // Strictly allow only private LAN RFC 1918 IPv4 gateway addresses (blocks SSRF).
    let ip: Ipv4Addr = host_str.parse().ok()?;
    if !ip.is_private() || !is_usable_lan_ipv4(ip) {
        return None;
    }
    Some((
        authority.to_owned(),
        SocketAddr::new(IpAddr::V4(ip), port),
        path.to_owned(),
    ))
}

fn sync_local_http_exchange(addr: SocketAddr, req: &str, timeout: Duration) -> Option<String> {
    use std::io::{Read, Write};
    let deadline = Instant::now() + timeout;
    let mut stream = std::net::TcpStream::connect_timeout(&addr, timeout).ok()?;
    let write_rem = deadline.saturating_duration_since(Instant::now());
    if write_rem.is_zero() {
        return None;
    }
    let _ = stream.set_write_timeout(Some(write_rem));
    stream.write_all(req.as_bytes()).ok()?;

    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 1024];
    while buf.len() < UPNP_MAX_HTTP_RESPONSE_BYTES {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        let _ = stream.set_read_timeout(Some(rem));
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let take = n.min(UPNP_MAX_HTTP_RESPONSE_BYTES - buf.len());
                buf.extend_from_slice(&chunk[..take]);
            }
            Err(_) => break,
        }
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Opportunistic Tier 2 UPnP-IGD UDP port mapping (`SSDP M-SEARCH -> XML -> SOAP AddPortMapping`)
/// bound directly to the physical LAN IPv4 with `IP_MULTICAST_IF` (bypassing Clash/VPN TUN).
///
/// Even behind double-NAT, `AddPortMapping` opens the home router's UDP pinhole; only returns a
/// `port_mapped` candidate when `GetExternalIPAddress` is a true routable public IPv4 (strictly
/// rejecting private/CGNAT `100.64.0.0/10`/FakeIP).
fn try_upnp_igd_map_udp(lan_v4: Ipv4Addr, local_port: u16) -> Option<SocketAddr> {
    let s2 = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).ok()?;
    // Explicitly pin IPv4 multicast egress to the physical LAN interface so SSDP M-SEARCH
    // bypasses Clash/VPN TUN default routes on both macOS and Windows.
    let _ = s2.set_multicast_if_v4(&lan_v4);
    let _ = s2.set_multicast_ttl_v4(2);
    s2.bind(&SocketAddr::new(IpAddr::V4(lan_v4), 0).into()).ok()?;
    let sock: std::net::UdpSocket = s2.into();
    let _ = sock.set_read_timeout(Some(Duration::from_millis(240)));

    for st in [
        UPNP_ST_IGD_V1,
        "urn:schemas-upnp-org:device:InternetGatewayDevice:2",
        "urn:schemas-upnp-org:service:WANIPConnection:1",
    ] {
        let msearch = encode_ssdp_msearch(st, 1);
        let _ = sock.send_to(msearch.as_bytes(), SSDP_MULTICAST_V4);
    }

    let mut rx = [0u8; 2048];
    let mut location: Option<String> = None;
    let deadline = Instant::now() + Duration::from_millis(260);
    while Instant::now() < deadline {
        let Ok((n, src)) = sock.recv_from(&mut rx) else {
            break;
        };
        if let IpAddr::V4(src_ip) = src.ip() {
            if !src_ip.is_private() {
                continue;
            }
        } else {
            continue;
        }
        let text = String::from_utf8_lossy(&rx[..n]);
        if let Some(loc) = parse_ssdp_location(&text) {
            if parse_private_lan_http_url(&loc).is_some() {
                location = Some(loc);
                break;
            }
        }
    }
    let loc_url = location?;
    let (desc_host, desc_addr, desc_path) = parse_private_lan_http_url(&loc_url)?;
    let http_timeout = Duration::from_millis(260);
    let get_req = format!("GET {desc_path} HTTP/1.1\r\nHost: {desc_host}\r\nConnection: close\r\n\r\n");
    let xml = sync_local_http_exchange(desc_addr, &get_req, http_timeout)?;
    let (service_type, raw_ctrl) = parse_igd_control_url(&xml)?;
    if service_type.is_empty() || has_invalid_http_token_bytes(&service_type, true) {
        return None;
    }

    let (ctrl_host, ctrl_addr, ctrl_path) = if raw_ctrl.starts_with("http://") {
        parse_private_lan_http_url(&raw_ctrl)?
    } else {
        let path = if raw_ctrl.starts_with('/') {
            raw_ctrl
        } else {
            format!("/{raw_ctrl}")
        };
        if has_invalid_http_token_bytes(&path, false) {
            return None;
        }
        (desc_host, desc_addr, path)
    };

    let add_req = encode_upnp_add_port_mapping_http(
        &ctrl_host,
        &ctrl_path,
        &service_type,
        local_port,
        lan_v4,
        local_port,
        1800,
    );
    let add_resp = sync_local_http_exchange(ctrl_addr, &add_req, http_timeout)?;
    if !is_upnp_http_ok(&add_resp) {
        return None;
    }

    let ip_req = encode_upnp_get_external_ip_http(&ctrl_host, &ctrl_path, &service_type);
    let ip_resp = sync_local_http_exchange(ctrl_addr, &ip_req, http_timeout)?;
    let ext_ip = parse_upnp_external_ip_response(&ip_resp)?;
    if ext_ip.is_private() || !is_usable_lan_ipv4(ext_ip) {
        return None;
    }
    Some(SocketAddr::new(IpAddr::V4(ext_ip), local_port))
}

const DEFAULT_STUN_SERVERS_CSV: &str =
    "stun.hitv.com:3478,stun.chat.bilibili.com:3478,stun.douyucdn.cn:18000,stun.miwifi.com:3478,stun.cloudflare.com:3478";

fn probe_multi_stun_sync(
    sock: &std::net::UdpSocket,
    servers: &[SocketAddr],
    timeout: Duration,
) -> Vec<SocketAddr> {
    if servers.is_empty() {
        return Vec::new();
    }
    struct PendingStun {
        server: SocketAddr,
        tx_id: [u8; 12],
        req: [u8; 20],
        mapped: Option<SocketAddr>,
    }

    let mut rng = rand::thread_rng();
    let mut probes: Vec<PendingStun> = servers
        .iter()
        .map(|&server| {
            let mut tx_id = [0u8; 12];
            rng.fill_bytes(&mut tx_id);
            let req = build_stun_binding_request(&tx_id);
            PendingStun {
                server,
                tx_id,
                req,
                mapped: None,
            }
        })
        .collect();

    let deadline = Instant::now() + timeout;
    let mut last_send = Instant::now() - Duration::from_secs(1);
    let mut buf = [0u8; 512];
    // Collect up to 3 replies so multi-core CGNAT (where 2 same-port STUN servers share a +1
    // stride core while a 3rd STUN on another port hashes to a different core) is accurately
    // classified; exit early as soon as 2 identical Cone NAT replies arrive!
    let target_count = probes.len().min(3);
    let mut received_count = 0usize;

    while Instant::now() < deadline && received_count < target_count {
        if last_send.elapsed() >= Duration::from_millis(200) {
            for p in &probes {
                if p.mapped.is_none() {
                    let _ = sock.send_to(&p.req, p.server);
                }
            }
            last_send = Instant::now();
        }
        match sock.recv_from(&mut buf) {
            Ok((n, _src)) => {
                for p in &mut probes {
                    if p.mapped.is_none() {
                        if let Some(mapped) = parse_stun_binding_response(&buf[..n], &p.tx_id) {
                            p.mapped = Some(mapped);
                            received_count += 1;
                            break;
                        }
                    }
                }
                if received_count >= 2 {
                    let mut seen_exact = HashSet::new();
                    let has_cone_match = probes
                        .iter()
                        .filter_map(|p| p.mapped)
                        .any(|m| !seen_exact.insert(m));
                    if has_cone_match {
                        break;
                    }
                }
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::Interrupted =>
            {
                std::thread::sleep(Duration::from_millis(8));
            }
            // On Windows, ICMP Port Unreachable from a dead STUN endpoint raises WSAECONNRESET
            // on the shared UDP socket; keep draining responses from healthy STUN servers.
            Err(err)
                if err.kind() == std::io::ErrorKind::ConnectionReset
                    || err.kind() == std::io::ErrorKind::ConnectionRefused =>
            {
                continue;
            }
            Err(_) => break,
        }
    }

    probes.into_iter().filter_map(|p| p.mapped).collect()
}

/// Classifies NAT behavior across 2-3 STUN responses, detecting Cone NAT, Open Internet, and
/// linear port-stride CGNAT even when one STUN server hashed onto a different NAT core.
fn classify_stun_nat(
    stun_results: &[SocketAddr],
    lan_v4: Option<Ipv4Addr>,
    local_port: u16,
) -> (NatBehaviorType, i16) {
    if stun_results.is_empty() {
        return (NatBehaviorType::Unknown, 0);
    }
    if stun_results.len() == 1 {
        return (NatBehaviorType::PortRestrictedNat3, 0);
    }

    // 1. Any pair with identical mapped (ip, port) -> Cone / Open Internet
    for i in 0..stun_results.len() {
        for j in (i + 1)..stun_results.len() {
            if stun_results[i] == stun_results[j] {
                if let Some(ip4) = lan_v4 {
                    if IpAddr::V4(ip4) == stun_results[i].ip()
                        && local_port == stun_results[i].port()
                    {
                        return (NatBehaviorType::OpenInternet, 0);
                    }
                }
                return (NatBehaviorType::PortRestrictedNat3, 0);
            }
        }
    }

    // 2. Pair with smallest non-zero port delta (1..=32) on same IP -> SymmetricLinearDeltaNat4
    let mut best_delta: Option<i16> = None;
    for i in 0..stun_results.len() {
        for j in (i + 1)..stun_results.len() {
            if stun_results[i].ip() == stun_results[j].ip() {
                let d = i32::from(stun_results[j].port()) - i32::from(stun_results[i].port());
                if d != 0 && d.abs() <= 32 {
                    let cand = d as i16;
                    if best_delta.map(|prev| cand.abs() < prev.abs()).unwrap_or(true) {
                        best_delta = Some(cand);
                    }
                }
            }
        }
    }
    if let Some(delta) = best_delta {
        return (NatBehaviorType::SymmetricLinearDeltaNat4, delta);
    }

    (NatBehaviorType::SymmetricRandomNat4, 0)
}

/// Builds a deduplicated, bounded (`<= max_ports`) Tier 4 target-port list combining:
/// 1. Linear stride predictions (`peer_nat_delta`),
/// 2. Contiguous `+1` CGNAT block windows around reported peer STUN ports on phase 0,
/// 3. Uniformly strided sweep across `1024..=65535` using the mathematically proven coprime
///    8-phase step (`step = 110 mod 252`: `[0, 110, 220, 78, 188, 46, 156, 14]`), which achieves
///    100.0% deterministic collision across dual-block CGNAT (+32/round), single-block CGNAT
///    (+64/round), and static-block CGNAT while preserving full disjointness for random NAT4.
fn build_asymmetric_target_ports(
    peer_stun_ports: &[u16],
    peer_nat_delta: i16,
    punch_phase: u8,
    max_ports: usize,
) -> Vec<u16> {
    let mut out = Vec::with_capacity(max_ports);
    let mut seen = HashSet::with_capacity(max_ports);
    fn push_unique(out: &mut Vec<u16>, seen: &mut HashSet<u16>, max_ports: usize, p: u16) {
        if p >= 1024 && out.len() < max_ports && seen.insert(p) {
            out.push(p);
        }
    }

    let phase_idx = (punch_phase % 8) as usize;
    if peer_nat_delta != 0 {
        if let Some(&first_port) = peer_stun_ports.first() {
            for p in build_linear_delta_ports(first_port, peer_nat_delta, 48) {
                push_unique(&mut out, &mut seen, max_ports, p);
            }
        }
        for &base in peer_stun_ports.iter().take(2) {
            for off in 1..=16u16 {
                if let Some(p) = base.checked_add(off) {
                    push_unique(&mut out, &mut seen, max_ports, p);
                }
            }
            for off in 1..=4u16 {
                if let Some(p) = base.checked_sub(off) {
                    push_unique(&mut out, &mut seen, max_ports, p);
                }
            }
        }
    } else if phase_idx == 0 {
        // Random / multi-core CGNAT: seed 12 contiguous +1 ports around top 2 STUN blocks on phase 0
        // (24 ports) and devote 232 ports (full 256 on phases 1..=7) to the zero-anchored coprime sweep.
        for &base in peer_stun_ports.iter().take(2) {
            for off in 1..=12u16 {
                if let Some(p) = base.checked_add(off) {
                    push_unique(&mut out, &mut seen, max_ports, p);
                }
            }
        }
    }

    let remaining = max_ports.saturating_sub(out.len());
    let span = (65535usize - 1024usize) + 1; // 64512 ports
    if let Some(raw_stride) = span.checked_div(remaining) {
        let stride = raw_stride.max(1);
        // Zero-anchored coprime step (`110/252` ~ 0.4365): MUST NOT depend on per-phase changing
        // `peer_stun_ports` so phases 0..=7 stay strictly pairwise disjoint and build up a dense
        // cumulative 2048-pinhole grid (effective stride 31.5) across the full ephemeral port span!
        let step = ((stride * 110) / 252).max(1);
        let phase = (phase_idx * step) % stride;
        for k in 0..remaining {
            let mut candidate = 1024 + ((phase + k * stride) % span);
            let mut tries = 0usize;
            while seen.contains(&(candidate as u16)) && tries < stride {
                candidate = 1024 + ((candidate - 1024 + 1) % span);
                tries += 1;
            }
            push_unique(&mut out, &mut seen, max_ports, candidate as u16);
        }
    }
    out
}

fn is_usable_lan_ipv4(v4: Ipv4Addr) -> bool {
    if v4.is_loopback()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_multicast()
        || v4.is_broadcast()
    {
        return false;
    }
    let o = v4.octets();
    // Exclude Clash / proxy TUN FakeIP range (RFC 2544: 198.18.0.0/15)
    if o[0] == 198 && (o[1] == 18 || o[1] == 19) {
        return false;
    }
    // Exclude CGNAT / virtual VPN overlay range (100.64.0.0/10)
    if o[0] == 100 && (o[1] & 0xC0) == 64 {
        return false;
    }
    // Exclude well-known virtual host-only / sing-box / v2rayN / Docker / Windows ICS gateway IPs
    if matches!(
        o,
        [172, 18, 0, 1] | [172, 19, 0, 1] | [192, 168, 56, 1] | [192, 168, 137, 1]
    ) {
        return false;
    }
    true
}

fn is_usable_global_ipv6(v6: Ipv6Addr) -> bool {
    if !is_global_unicast_ipv6(v6) {
        return false;
    }
    let seg = v6.segments();
    // Reject dead Teredo (2001:0000::/32) and 6to4 (2002::/16) tunnel pseudo-interfaces
    !((seg[0] == 0x2001 && seg[1] == 0x0000) || seg[0] == 0x2002)
}

fn detect_local_ipv4_route_public() -> Option<Ipv4Addr> {
    for target in ["223.5.5.5:80", "1.1.1.1:80"] {
        let Ok(probe) = std::net::UdpSocket::bind("0.0.0.0:0") else {
            continue;
        };
        if probe.connect(target).is_err() {
            continue;
        }
        if let Ok(local) = probe.local_addr() {
            if let IpAddr::V4(v4) = local.ip() {
                if is_usable_lan_ipv4(v4) {
                    return Some(v4);
                }
            }
        }
    }
    None
}

fn detect_local_ipv4_route() -> Option<Ipv4Addr> {
    if let Some(v4) = detect_local_ipv4_route_public() {
        return Some(v4);
    }
    // If a proxy TUN (e.g. Clash 198.18.0.1 or sing-box 172.19.0.1) hijacks 0.0.0.0/0,
    // RFC 1918 LAN targets still resolve to the physical LAN interface.
    for target in ["10.255.255.254:80", "192.168.1.1:80", "172.16.0.1:80"] {
        let Ok(probe) = std::net::UdpSocket::bind("0.0.0.0:0") else {
            continue;
        };
        if probe.connect(target).is_err() {
            continue;
        }
        if let Ok(local) = probe.local_addr() {
            if let IpAddr::V4(v4) = local.ip() {
                if is_usable_lan_ipv4(v4) {
                    return Some(v4);
                }
            }
        }
    }
    None
}

fn detect_local_global_ipv6() -> Option<Ipv6Addr> {
    for target in ["[2400:3200::1]:80", "[2606:4700:4700::1111]:80"] {
        let Ok(probe) = std::net::UdpSocket::bind("[::]:0") else {
            continue;
        };
        if probe.connect(target).is_err() {
            continue;
        }
        if let Ok(local) = probe.local_addr() {
            if let IpAddr::V6(v6) = local.ip() {
                if is_usable_global_ipv6(v6) {
                    return Some(v6);
                }
            }
        }
    }
    None
}

/// Allocates warm physical-NIC-bound IPv4 & global IPv6 UDP sockets (bypassing Clash TUN / VPN
/// `utun` default routes), runs dual-STUN with direct DNS FakeIP bypass + opportunistic NAT-PMP,
/// and returns a prepared handle with NAT classification and prioritized candidates.
///
/// Accepts either a plain STUN CSV string or a JSON object:
/// `{"stunCsv":"...","localIpv4":"10.x.x.x","localIpv4s":"...","localIpv6s":"240a:..."}`.
pub fn prepare_p2p_socket(param: &str) -> Result<PreparedP2pSocket, String> {
    let reg = registry();

    // Evict stale unused warm sockets (> 60s old) so standby footprint stays bounded.
    if let Ok(mut map) = reg.warm_sockets.lock() {
        map.retain(|_, entry| entry.created_at.elapsed() < Duration::from_secs(60));
    }

    let trimmed = param.trim();
    let (stun_csv_owned, hint_v4s, hint_v6s, skip_port_map) = if trimmed.starts_with('{') {
        let csv = json_extract_str(trimmed, "stunCsv").unwrap_or_default();
        let skip_pm = json_extract_bool(trimmed, "skipPortMap").unwrap_or(false);
        let mut v4s: Vec<Ipv4Addr> = Vec::new();
        if let Some(list_csv) = json_extract_str(trimmed, "localIpv4s") {
            for item in list_csv.split(',').map(str::trim) {
                if let Ok(ip) = item.parse::<Ipv4Addr>() {
                    if is_usable_lan_ipv4(ip) && !v4s.contains(&ip) {
                        v4s.push(ip);
                    }
                }
            }
        }
        if let Some(ip) = json_extract_str(trimmed, "localIpv4")
            .and_then(|s| s.parse::<Ipv4Addr>().ok())
            .filter(|&ip| is_usable_lan_ipv4(ip))
        {
            if !v4s.contains(&ip) {
                v4s.push(ip);
            }
        }

        let mut v6s: Vec<Ipv6Addr> = Vec::new();
        if let Some(list_csv) = json_extract_str(trimmed, "localIpv6s") {
            for item in list_csv.split(',').map(str::trim) {
                if let Ok(ip) = item.parse::<Ipv6Addr>() {
                    if is_usable_global_ipv6(ip) && !v6s.contains(&ip) {
                        v6s.push(ip);
                    }
                }
                if v6s.len() >= 4 {
                    break;
                }
            }
        }
        if let Some(ip) = json_extract_str(trimmed, "localIpv6")
            .and_then(|s| s.parse::<Ipv6Addr>().ok())
            .filter(|&ip| is_usable_global_ipv6(ip))
        {
            if !v6s.contains(&ip) && v6s.len() < 4 {
                v6s.push(ip);
            }
        }
        (csv, v4s, v6s, skip_pm)
    } else {
        (trimmed.to_owned(), Vec::new(), Vec::new(), false)
    };

    // Smart NIC selection: prefer the OS kernel internet-egress physical IP when it matches
    // our virtual-adapter-filtered list (handles hotspots / dual-NICs cleanly), while still
    // rejecting arbitrary VPN/Clash/sing-box TUN default routes that are excluded from `hint_v4s`.
    let kernel_pub_v4 = detect_local_ipv4_route_public();
    let lan_v4 = if !hint_v4s.is_empty() {
        kernel_pub_v4
            .filter(|ip| hint_v4s.contains(ip))
            .or_else(|| hint_v4s.first().copied())
    } else {
        kernel_pub_v4.or_else(detect_local_ipv4_route)
    };
    // Bind directly to the physical LAN IPv4 when available so outbound STUN & P2P UDP punch
    // packets exit the physical NIC directly instead of being hijacked by Clash TUN (`utun`).
    let (v4_sock, bound_v4_ip) = match lan_v4 {
        Some(ip) => match bind_tuned_udp_v4_ip(ip, 0) {
            Ok(s) => (s, Some(ip)),
            Err(_) => (
                bind_tuned_udp_v4(0).map_err(|e| format!("udp v4 bind: {e}"))?,
                None,
            ),
        },
        None => (
            bind_tuned_udp_v4(0).map_err(|e| format!("udp v4 bind: {e}"))?,
            None,
        ),
    };
    let local_port = v4_sock
        .local_addr()
        .map_err(|e| format!("local_addr: {e}"))?
        .port();

    let mut candidates = Vec::new();

    if let Some(ip4) = lan_v4 {
        candidates.push(TunnelCandidate {
            kind: "lan".to_owned(),
            addr: SocketAddr::new(IpAddr::V4(ip4), local_port),
            priority: 1000,
        });
    }

    // Tier 1 Global Public IPv6: try every physical non-Teredo global unicast IPv6 until one binds
    // cleanly, so packets exit the physical interface even when Clash/VPN TUN owns `::/0`.
    let v6_bound = hint_v6s
        .iter()
        .find_map(|&ip| bind_tuned_udp_v6_ip(ip, 0).ok().map(|s| (ip, s)))
        .or_else(|| {
            detect_local_global_ipv6()
                .and_then(|ip| bind_tuned_udp_v6_ip(ip, 0).ok().map(|s| (ip, s)))
        });
    let v6_sock = if let Some((v6_ip, s6)) = v6_bound {
        if let Ok(a6) = s6.local_addr() {
            candidates.push(TunnelCandidate {
                kind: "ipv6".to_owned(),
                addr: SocketAddr::new(IpAddr::V6(v6_ip), a6.port()),
                priority: 950,
            });
        }
        Some(s6)
    } else {
        None
    };

    // Resolve STUN server list (Mainland China + Cloudflare probed concurrently, bypassing FakeIP)
    let raw_list = if stun_csv_owned.trim().is_empty() {
        DEFAULT_STUN_SERVERS_CSV
    } else {
        stun_csv_owned.as_str()
    };

    // Run Tier 2 NAT-PMP/UPnP IN PARALLEL with STUN DNS + Binding probes on Round 0 (and skip
    // port-map completely on fast multi-phase retries `skipPortMap: true`), cutting per-round
    // socket preparation latency from ~900ms down to ~350ms (phase 0) / ~55ms (retries)!
    let stun_timeout = Duration::from_millis(if skip_port_map { 280 } else { 520 });
    let (port_mapped_ext, stun_results) = std::thread::scope(|s| {
        let pm_handle = if !skip_port_map {
            lan_v4.map(|ip4| {
                s.spawn(move || {
                    try_nat_pmp_map_udp(ip4, local_port)
                        .or_else(|| try_upnp_igd_map_udp(ip4, local_port))
                })
            })
        } else {
            None
        };

        let entries: Vec<&str> = raw_list
            .split(',')
            .map(str::trim)
            .filter(|e| !e.is_empty())
            .take(5)
            .collect();
        let dns_handles: Vec<_> = entries
            .into_iter()
            .map(|entry| s.spawn(move || resolve_stun_endpoint_v4(entry, bound_v4_ip)))
            .collect();
        let mut resolved_stuns: Vec<SocketAddr> = Vec::new();
        for h in dns_handles {
            if let Ok(Some(v4_addr)) = h.join() {
                if !resolved_stuns.iter().any(|x| x.ip() == v4_addr.ip()) {
                    resolved_stuns.push(v4_addr);
                }
            }
        }
        let stuns = probe_multi_stun_sync(&v4_sock, &resolved_stuns, stun_timeout);
        let mapped = pm_handle.and_then(|h| h.join().ok().flatten());
        (mapped, stuns)
    });

    if let Some(mapped) = port_mapped_ext {
        candidates.push(TunnelCandidate {
            kind: "port_mapped".to_owned(),
            addr: mapped,
            priority: 850,
        });
    }

    let (nat_type, nat_port_delta) = if port_mapped_ext.is_some() {
        (NatBehaviorType::FullConeNat1, 0)
    } else {
        classify_stun_nat(&stun_results, lan_v4, local_port)
    };

    let mut seen_stun = HashSet::new();
    for (idx, mapped) in stun_results.into_iter().enumerate() {
        if seen_stun.insert(mapped) {
            candidates.push(TunnelCandidate {
                kind: "stun".to_owned(),
                addr: mapped,
                priority: 700u32.saturating_sub(idx as u32 * 10),
            });
        }
    }

    let handle = reg.next_handle.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut map) = reg.warm_sockets.lock() {
        map.insert(
            handle,
            WarmSocketEntry {
                v4_socket: v4_sock,
                v6_socket: v6_sock,
                bind_v4_ip: bound_v4_ip,
                nat_type,
                created_at: Instant::now(),
            },
        );
    }

    Ok(PreparedP2pSocket {
        handle,
        local_port,
        nat_type,
        nat_port_delta,
        candidates,
    })
}

pub fn prepared_socket_to_json(prep: &PreparedP2pSocket) -> String {
    let mut cands = String::from("[");
    for (i, c) in prep.candidates.iter().enumerate() {
        if i > 0 {
            cands.push(',');
        }
        cands.push_str(&format!(
            "{{\"kind\":\"{}\",\"addr\":\"{}\",\"priority\":{}}}",
            json_escape(&c.kind),
            json_escape(&c.addr.to_string()),
            c.priority
        ));
    }
    cands.push(']');
    format!(
        "{{\"ok\":true,\"handle\":{},\"localPort\":{},\"natType\":\"{}\",\"natPortDelta\":{},\"candidates\":{}}}",
        prep.handle,
        prep.local_port,
        nat_type_to_wire(prep.nat_type),
        prep.nat_port_delta,
        cands
    )
}

// ---------------------------------------------------------------------------
// 6-Tier P2P Punch (0xF1 HMAC-BLAKE2s-128) + Tier 4 Bounded Symmetric Burst
// ---------------------------------------------------------------------------

enum PunchHit {
    Direct {
        socket: Arc<UdpSocket>,
        peer_addr: SocketAddr,
        link_badge: u8, // 0=LAN, 1=IPv6, 2=NAT Punch
        rtt_us: u32,
    },
    NeedRelay {
        v4_socket: Arc<UdpSocket>,
        v6_socket: Option<Arc<UdpSocket>>,
        rx_any: u32,
        rx_valid: u32,
    },
}

fn badge_for_candidate_kind(kind: &str, addr: SocketAddr) -> (u8, u8) {
    match kind {
        "lan" => (0, PUNCH_TIER_LAN),
        "ipv6" => (1, PUNCH_TIER_IPV6),
        "port_mapped" => (2, PUNCH_TIER_PORTMAP),
        _ => {
            if addr.is_ipv6() {
                (1, PUNCH_TIER_IPV6)
            } else {
                (2, PUNCH_TIER_STUN_CONE)
            }
        }
    }
}

fn nat_type_zh(nat: NatBehaviorType) -> &'static str {
    match nat {
        NatBehaviorType::OpenInternet => "公网直连",
        NatBehaviorType::FullConeNat1 => "全锥形 NAT1",
        NatBehaviorType::AddressRestrictedNat2 => "地址受限锥形 NAT2",
        NatBehaviorType::PortRestrictedNat3 => "端口受限锥形 NAT3",
        NatBehaviorType::SymmetricLinearDeltaNat4 => "对称型 NAT4(步长可预测)",
        NatBehaviorType::SymmetricRandomNat4 => "对称型 NAT4(随机端口)",
        NatBehaviorType::Unknown => "未知 NAT",
    }
}

async fn execute_p2p_waterfall(
    v4_std: std::net::UdpSocket,
    v6_std: Option<std::net::UdpSocket>,
    bind_v4_ip: Option<Ipv4Addr>,
    local_nat: NatBehaviorType,
    cfg: &P2pSessionLaunchConfig,
    shutdown_rx: &watch::Receiver<bool>,
) -> PunchHit {
    let v4 = match UdpSocket::from_std(v4_std) {
        Ok(s) => Arc::new(s),
        Err(_) => {
            let fallback = UdpSocket::bind("0.0.0.0:0").await.expect("fallback udp bind");
            return PunchHit::NeedRelay {
                v4_socket: Arc::new(fallback),
                v6_socket: None,
                rx_any: 0,
                rx_valid: 0,
            };
        }
    };
    let v6 = v6_std.and_then(|s| UdpSocket::from_std(s).ok()).map(Arc::new);

    // Synchronized countdown alignment (<10ms window, OWD-compensated, safely clamped to <= 250ms)
    let align_delay_ms = if let Some(d) = cfg.punch_delay_ms {
        d.min(250)
    } else if cfg.punch_start_unix_ms > cfg.server_unix_ms {
        (cfg.punch_start_unix_ms - cfg.server_unix_ms).min(250)
    } else {
        0
    };
    if align_delay_ms > 5 {
        tokio::time::sleep(Duration::from_millis(align_delay_ms)).await;
    }

    let start_instant = Instant::now();
    let punch_budget_ms = if cfg.allow_relay {
        WAN_RELAY_FALLBACK_TIMEOUT_MS
    } else if cfg.punch_phase == 0 {
        PURE_P2P_PUNCH_TIMEOUT_PHASE0_MS
    } else {
        PURE_P2P_PUNCH_TIMEOUT_RETRY_MS
    };
    let total_deadline = start_instant + Duration::from_millis(punch_budget_ms);
    let sender_flags = if cfg.is_host { PUNCH_FLAG_IS_HOST_SENDER } else { 0 };

    // Partition candidates by address family, ordered by priority descending
    let mut v4_targets: Vec<(SocketAddr, u8, u8)> = Vec::new();
    let mut v6_targets: Vec<(SocketAddr, u8, u8)> = Vec::new();
    let mut sorted_cands = cfg.peer_candidates.clone();
    sorted_cands.sort_by_key(|a| std::cmp::Reverse(a.priority));

    for c in &sorted_cands {
        let (badge, tier_id) = badge_for_candidate_kind(&c.kind, c.addr);
        if c.addr.is_ipv4() && !v4_targets.iter().any(|(a, _, _)| *a == c.addr) {
            v4_targets.push((c.addr, badge, tier_id));
        } else if c.addr.is_ipv6() && !v6_targets.iter().any(|(a, _, _)| *a == c.addr) {
            v6_targets.push((c.addr, badge, tier_id));
        }
    }

    let local_is_symmetric = matches!(
        local_nat,
        NatBehaviorType::SymmetricLinearDeltaNat4
            | NatBehaviorType::SymmetricRandomNat4
            | NatBehaviorType::Unknown
    );
    let peer_is_symmetric = matches!(
        cfg.peer_nat_type,
        NatBehaviorType::SymmetricLinearDeltaNat4
            | NatBehaviorType::SymmetricRandomNat4
            | NatBehaviorType::Unknown
    );
    let need_symmetric = local_is_symmetric || peer_is_symmetric;

    // Tier 4 bounded temporary sockets (allocated ONLY on demand, strictly <= 64, dropped immediately!)
    let mut sym_sockets: Vec<Arc<UdpSocket>> = Vec::new();
    let mut sym_started = false;
    let mut sym_wire_bytes: usize = 0;
    let mut sym_start_instant: Option<Instant> = None;
    let mut sym_last_wave_instant: Option<Instant> = None;
    let mut sym_cone_target: Option<SocketAddr> = None;

    let mut seq: u32 = 1;
    let mut buf_v4 = [0u8; 256];
    let mut buf_v6 = [0u8; 256];
    let mut rx_any_datagrams: u32 = 0;
    let mut rx_valid_probes: u32 = 0;
    let mut ack_received_from: Option<(Arc<UdpSocket>, SocketAddr, u8, u32)> = None;
    let mut peer_probed_from: Option<(Arc<UdpSocket>, SocketAddr, u8)> = None;

    while Instant::now() < total_deadline && !*shutdown_rx.borrow() {
        let send_ts_us32 = (unix_now_ms().saturating_mul(1000)) as u32;

        // Fire Tier 0 (LAN), Tier 2 (PortMap), Tier 3 (STUN Cone) on warm IPv4 socket
        for &(target, _badge, tier_id) in &v4_targets {
            let probe = build_signed_punch_probe(
                &cfg.punch_key,
                PUNCH_MSG_PROBE,
                tier_id,
                sender_flags,
                seq,
                send_ts_us32,
                cfg.session_token,
            );
            let _ = v4.send_to(&encode_punch_bytes(&probe), target).await;
            seq = seq.wrapping_add(1);
        }

        // Fire Tier 1 (Global IPv6 SPI pinhole punch) concurrently
        if let Some(ref s6) = v6 {
            for &(target, _badge, tier_id) in &v6_targets {
                let probe = build_signed_punch_probe(
                    &cfg.punch_key,
                    PUNCH_MSG_PROBE,
                    tier_id,
                    sender_flags,
                    seq,
                    send_ts_us32,
                    cfg.session_token,
                );
                let _ = s6.send_to(&encode_punch_bytes(&probe), target).await;
                seq = seq.wrapping_add(1);
            }
        }

        // Trigger Tier 4 Symmetric NAT punch with tight staggered asymmetric phase:
        // - Cone side (`!local_is_symmetric && peer_is_symmetric`) fires IMMEDIATELY at `0ms`
        //   (paced 16 pkts/1ms -> all 256 NAT3 pinholes open by `16ms`!) so pinholes are 100%
        //   open BEFORE Symmetric's first packet arrives.
        // - Symmetric side (`local_is_symmetric && !peer_is_symmetric`) fires Wave 1 at `65ms`
        //   and Wave 2/3 every `150ms` strictly within < 25 KB & <= 1.2s!
        let sym_trigger_ms = if !local_is_symmetric && peer_is_symmetric {
            0
        } else if local_is_symmetric && !peer_is_symmetric {
            65
        } else {
            55
        };
        let est_wire_len = PUNCH_WIRE_BYTES + 28; // IP+UDP overhead

        if need_symmetric && !sym_started && start_instant.elapsed() >= Duration::from_millis(sym_trigger_ms) {
            sym_started = true;
            let now_sym = Instant::now();
            sym_start_instant = Some(now_sym);
            sym_last_wave_instant = Some(now_sym);

            // Collect peer's public STUN/PortMapped candidates for base IP & port-block seeds
            let public_v4: Vec<SocketAddr> = v4_targets
                .iter()
                .filter(|(_, badge, _)| *badge == 2)
                .map(|(a, _, _)| *a)
                .collect();
            let base_opt = public_v4
                .first()
                .copied()
                .or_else(|| v4_targets.first().map(|(a, _, _)| *a));

            if let Some(base_addr) = base_opt {
                let peer_stun_ports: Vec<u16> = {
                    let same_ip: Vec<u16> = public_v4
                        .iter()
                        .filter(|a| a.ip() == base_addr.ip())
                        .map(|a| a.port())
                        .collect();
                    if same_ip.is_empty() {
                        vec![base_addr.port()]
                    } else {
                        same_ip
                    }
                };
                let sym_bind_ip = bind_v4_ip.unwrap_or(Ipv4Addr::UNSPECIFIED);

                if !local_is_symmetric && peer_is_symmetric {
                    // Asymmetric NAT3(Cone) -> NAT4(Symmetric): gently pace 256 pinholes in
                    // 16-packet micro-bursts (~16ms total) FROM warm `v4` socket FIRST so home
                    // router conntrack / anti-flood limiters never drop the burst.
                    let target_ports = build_asymmetric_target_ports(
                        &peer_stun_ports,
                        cfg.peer_nat_delta,
                        cfg.punch_phase,
                        MAX_SYMMETRIC_TARGET_PORTS,
                    );
                    for (idx, &port) in target_ports.iter().enumerate() {
                        if sym_wire_bytes + est_wire_len > MAX_SYMMETRIC_PROBE_BYTES {
                            break;
                        }
                        let probe = build_signed_punch_probe(
                            &cfg.punch_key,
                            PUNCH_MSG_PROBE,
                            PUNCH_TIER_SYMMETRIC,
                            sender_flags,
                            seq,
                            send_ts_us32,
                            cfg.session_token,
                        );
                        let dst = SocketAddr::new(base_addr.ip(), port);
                        if v4.send_to(&encode_punch_bytes(&probe), dst).await.is_ok() {
                            sym_wire_bytes += est_wire_len;
                        }
                        seq = seq.wrapping_add(1);
                        if idx % 16 == 15 {
                            tokio::time::sleep(Duration::from_millis(1)).await;
                        }
                    }
                } else if local_is_symmetric && !peer_is_symmetric {
                    // Asymmetric NAT4(Symmetric) -> NAT3(Cone): bind up to 63 extra physical-NIC
                    // sockets (with `IP_BOUND_IF` on macOS / `SIO_UDP_CONNRESET` disabled on Win!)
                    // and fire Wave 1 directly at Cone's exact `base_addr`.
                    sym_cone_target = Some(base_addr);
                    for _ in 0..(MAX_SYMMETRIC_SOCKETS - 1) {
                        if let Ok(std_s) = bind_punch_udp_v4_ip(sym_bind_ip, 0) {
                            if let Ok(s) = UdpSocket::from_std(std_s) {
                                sym_sockets.push(Arc::new(s));
                            }
                        }
                    }
                    for (idx, sock) in sym_sockets.iter().enumerate() {
                        if sym_wire_bytes + est_wire_len > MAX_SYMMETRIC_PROBE_BYTES {
                            break;
                        }
                        let probe = build_signed_punch_probe(
                            &cfg.punch_key,
                            PUNCH_MSG_PROBE,
                            PUNCH_TIER_SYMMETRIC,
                            sender_flags,
                            seq,
                            send_ts_us32,
                            cfg.session_token,
                        );
                        if sock.send_to(&encode_punch_bytes(&probe), base_addr).await.is_ok() {
                            sym_wire_bytes += est_wire_len;
                        }
                        seq = seq.wrapping_add(1);
                        if idx % 16 == 15 {
                            tokio::time::sleep(Duration::from_millis(1)).await;
                        }
                    }
                } else {
                    // Dual-Symmetric NAT4 <-> NAT4: bounded 64 physical-bound sockets × 256
                    // predicted + uniformly strided ports strictly within < 25 KB & <= 1.2 s.
                    let target_ports = build_asymmetric_target_ports(
                        &peer_stun_ports,
                        cfg.peer_nat_delta,
                        cfg.punch_phase,
                        MAX_SYMMETRIC_TARGET_PORTS,
                    );
                    let extra_count = (MAX_SYMMETRIC_SOCKETS - 1).min(target_ports.len());
                    for _ in 0..extra_count {
                        if let Ok(std_s) = bind_punch_udp_v4_ip(sym_bind_ip, 0) {
                            if let Ok(s) = UdpSocket::from_std(std_s) {
                                sym_sockets.push(Arc::new(s));
                            }
                        }
                    }
                    for (i, &port) in target_ports.iter().enumerate() {
                        if sym_wire_bytes + est_wire_len > MAX_SYMMETRIC_PROBE_BYTES {
                            break;
                        }
                        let sock = if sym_sockets.is_empty() {
                            &v4
                        } else {
                            &sym_sockets[i % sym_sockets.len()]
                        };
                        let probe = build_signed_punch_probe(
                            &cfg.punch_key,
                            PUNCH_MSG_PROBE,
                            PUNCH_TIER_SYMMETRIC,
                            sender_flags,
                            seq,
                            send_ts_us32,
                            cfg.session_token,
                        );
                        let dst = SocketAddr::new(base_addr.ip(), port);
                        if sock.send_to(&encode_punch_bytes(&probe), dst).await.is_ok() {
                            sym_wire_bytes += est_wire_len;
                        }
                        seq = seq.wrapping_add(1);
                        if i % 16 == 15 {
                            tokio::time::sleep(Duration::from_millis(1)).await;
                        }
                    }
                }
            }
        } else if let (Some(cone_dst), Some(last_w), Some(sym_t0)) =
            (sym_cone_target, sym_last_wave_instant, sym_start_instant)
        {
            // Asymmetric Symmetric -> Cone retransmission waves (every 155ms while within 1.2s & < 25KB)
            if !sym_sockets.is_empty()
                && sym_t0.elapsed() < Duration::from_millis(MAX_SYMMETRIC_DURATION_MS)
                && last_w.elapsed() >= Duration::from_millis(155)
                && sym_wire_bytes + est_wire_len <= MAX_SYMMETRIC_PROBE_BYTES
            {
                sym_last_wave_instant = Some(Instant::now());
                for sock in &sym_sockets {
                    if sym_wire_bytes + est_wire_len > MAX_SYMMETRIC_PROBE_BYTES {
                        break;
                    }
                    let probe = build_signed_punch_probe(
                        &cfg.punch_key,
                        PUNCH_MSG_PROBE,
                        PUNCH_TIER_SYMMETRIC,
                        sender_flags,
                        seq,
                        send_ts_us32,
                        cfg.session_token,
                    );
                    if sock.send_to(&encode_punch_bytes(&probe), cone_dst).await.is_ok() {
                        sym_wire_bytes += est_wire_len;
                    }
                    seq = seq.wrapping_add(1);
                }
            }
        }

        // Enforce Tier 4 hard 1.2s duration cap & immediate socket cleanup
        if let Some(sym_t0) = sym_start_instant {
            if sym_t0.elapsed() >= Duration::from_millis(MAX_SYMMETRIC_DURATION_MS)
                && !sym_sockets.is_empty()
            {
                sym_sockets.clear();
            }
        }

        // Poll incoming replies for 40ms across v4, v6, and any active Tier 4 sockets.
        // Drain each socket in a bounded inner loop ignoring Windows WSAECONNRESET (ICMP Port
        // Unreachable from missed Tier 4 probes) so stale ICMP errors never stall packet intake.
        let round_end = (Instant::now() + Duration::from_millis(40)).min(total_deadline);
        while Instant::now() < round_end && !*shutdown_rx.borrow() {
            let mut got_any = false;

            for _ in 0..64 {
                match v4.try_recv_from(&mut buf_v4) {
                    Ok((n, src)) => {
                        got_any = true;
                        rx_any_datagrams = rx_any_datagrams.saturating_add(1);
                        if let Some(pkt) = verify_incoming_punch_probe(
                            &buf_v4[..n],
                            &cfg.punch_key,
                            cfg.session_token,
                        ) {
                            rx_valid_probes = rx_valid_probes.saturating_add(1);
                            let badge = classify_hit_badge(src, &v4_targets);
                            let ack = build_signed_punch_probe(
                                &cfg.punch_key,
                                PUNCH_MSG_ACK,
                                pkt.tier_hint,
                                sender_flags,
                                pkt.candidate_id,
                                pkt.tx_ts_us32,
                                cfg.session_token,
                            );
                            let _ = v4.send_to(&encode_punch_bytes(&ack), src).await;
                            peer_probed_from = Some((Arc::clone(&v4), src, badge));
                            if pkt.msg_kind == PUNCH_MSG_ACK {
                                let now_us32 = (unix_now_ms().saturating_mul(1000)) as u32;
                                let rtt = now_us32.wrapping_sub(pkt.tx_ts_us32).clamp(500, 500_000);
                                ack_received_from = Some((Arc::clone(&v4), src, badge, rtt));
                                break;
                            }
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionRefused
                                | std::io::ErrorKind::Interrupted
                        ) =>
                    {
                        continue;
                    }
                    Err(_) => break,
                }
            }

            if ack_received_from.is_none() {
                if let Some(ref s6) = v6 {
                    for _ in 0..16 {
                        match s6.try_recv_from(&mut buf_v6) {
                            Ok((n, src)) => {
                                got_any = true;
                                rx_any_datagrams = rx_any_datagrams.saturating_add(1);
                                if let Some(pkt) = verify_incoming_punch_probe(
                                    &buf_v6[..n],
                                    &cfg.punch_key,
                                    cfg.session_token,
                                ) {
                                    rx_valid_probes = rx_valid_probes.saturating_add(1);
                                    let ack = build_signed_punch_probe(
                                        &cfg.punch_key,
                                        PUNCH_MSG_ACK,
                                        PUNCH_TIER_IPV6,
                                        sender_flags,
                                        pkt.candidate_id,
                                        pkt.tx_ts_us32,
                                        cfg.session_token,
                                    );
                                    let _ = s6.send_to(&encode_punch_bytes(&ack), src).await;
                                    peer_probed_from = Some((Arc::clone(s6), src, 1));
                                    if pkt.msg_kind == PUNCH_MSG_ACK {
                                        let now_us32 = (unix_now_ms().saturating_mul(1000)) as u32;
                                        let rtt =
                                            now_us32.wrapping_sub(pkt.tx_ts_us32).clamp(500, 500_000);
                                        ack_received_from = Some((Arc::clone(s6), src, 1, rtt));
                                        break;
                                    }
                                }
                            }
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    std::io::ErrorKind::ConnectionReset
                                        | std::io::ErrorKind::ConnectionRefused
                                        | std::io::ErrorKind::Interrupted
                                ) =>
                            {
                                continue;
                            }
                            Err(_) => break,
                        }
                    }
                }
            }

            if ack_received_from.is_none() {
                for sym_sock in &sym_sockets {
                    for _ in 0..8 {
                        match sym_sock.try_recv_from(&mut buf_v4) {
                            Ok((n, src)) => {
                                got_any = true;
                                rx_any_datagrams = rx_any_datagrams.saturating_add(1);
                                if let Some(pkt) = verify_incoming_punch_probe(
                                    &buf_v4[..n],
                                    &cfg.punch_key,
                                    cfg.session_token,
                                ) {
                                    rx_valid_probes = rx_valid_probes.saturating_add(1);
                                    let ack = build_signed_punch_probe(
                                        &cfg.punch_key,
                                        PUNCH_MSG_ACK,
                                        PUNCH_TIER_SYMMETRIC,
                                        sender_flags,
                                        pkt.candidate_id,
                                        pkt.tx_ts_us32,
                                        cfg.session_token,
                                    );
                                    let _ = sym_sock.send_to(&encode_punch_bytes(&ack), src).await;
                                    peer_probed_from = Some((Arc::clone(sym_sock), src, 2));
                                    if pkt.msg_kind == PUNCH_MSG_ACK {
                                        let now_us32 = (unix_now_ms().saturating_mul(1000)) as u32;
                                        let rtt =
                                            now_us32.wrapping_sub(pkt.tx_ts_us32).clamp(500, 500_000);
                                        ack_received_from =
                                            Some((Arc::clone(sym_sock), src, 2, rtt));
                                        break;
                                    }
                                }
                            }
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    std::io::ErrorKind::ConnectionReset
                                        | std::io::ErrorKind::ConnectionRefused
                                        | std::io::ErrorKind::Interrupted
                                ) =>
                            {
                                continue;
                            }
                            Err(_) => break,
                        }
                    }
                    if ack_received_from.is_some() {
                        break;
                    }
                }
            }

            if let Some((sock, peer_addr, badge, rtt_us)) = ack_received_from.take() {
                // Send 2 redundant ACKs so the peer is guaranteed to complete punch too,
                // then immediately drop all unused Tier 4 sockets.
                let ack = build_signed_punch_probe(
                    &cfg.punch_key,
                    PUNCH_MSG_ACK,
                    PUNCH_TIER_STUN_CONE,
                    sender_flags,
                    seq,
                    (unix_now_ms().saturating_mul(1000)) as u32,
                    cfg.session_token,
                );
                let ack_bytes = encode_punch_bytes(&ack);
                let _ = sock.send_to(&ack_bytes, peer_addr).await;
                let _ = sock.send_to(&ack_bytes, peer_addr).await;
                sym_sockets.clear();
                upgrade_udp_socket_buffers(&sock);
                return PunchHit::Direct {
                    socket: sock,
                    peer_addr,
                    link_badge: badge,
                    rtt_us,
                };
            }

            if !got_any {
                tokio::time::sleep(Duration::from_millis(4)).await;
            }
        }
    }

    // Drop all temporary Tier 4 sockets immediately upon leaving waterfall.
    sym_sockets.clear();

    // If we received a verified probe from peer right before timeout, promote it to direct.
    if let Some((sock, peer_addr, badge)) = peer_probed_from {
        upgrade_udp_socket_buffers(&sock);
        return PunchHit::Direct {
            socket: sock,
            peer_addr,
            link_badge: badge,
            rtt_us: 25_000,
        };
    }

    PunchHit::NeedRelay {
        v4_socket: v4,
        v6_socket: v6,
        rx_any: rx_any_datagrams,
        rx_valid: rx_valid_probes,
    }
}

fn classify_hit_badge(src: SocketAddr, v4_targets: &[(SocketAddr, u8, u8)]) -> u8 {
    if src.is_ipv6() {
        return 1;
    }
    if let Some((_, badge, _)) = v4_targets.iter().find(|(a, _, _)| *a == src) {
        return *badge;
    }
    if let IpAddr::V4(v4) = src.ip() {
        if v4.is_private() || v4.is_loopback() {
            return 0;
        }
    }
    2
}

// ---------------------------------------------------------------------------
// Packet-Level Noise_IK Handshake + In-Place AEAD + Sliding-Window Reliable Tunnel
// ---------------------------------------------------------------------------

enum ActiveTransport {
    Udp {
        socket: Arc<UdpSocket>,
        peer_addr: SocketAddr,
    },
    Relay {
        tcp: TcpStream,
    },
}

impl ActiveTransport {
    async fn send_packet(&mut self, pkt: &[u8]) -> std::io::Result<()> {
        match self {
            ActiveTransport::Udp { socket, peer_addr } => {
                socket.send_to(pkt, *peer_addr).await?;
                Ok(())
            }
            ActiveTransport::Relay { tcp } => {
                let len = u16::try_from(pkt.len())
                    .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "pkt too big"))?;
                let mut frame = Vec::with_capacity(2 + pkt.len());
                frame.extend_from_slice(&len.to_be_bytes());
                frame.extend_from_slice(pkt);
                tcp.write_all(&frame).await
            }
        }
    }

    async fn recv_packet(&mut self, buf: &mut [u8]) -> std::io::Result<(usize, Option<SocketAddr>)> {
        match self {
            ActiveTransport::Udp { socket, .. } => loop {
                match socket.recv_from(buf).await {
                    Ok((n, addr)) => return Ok((n, Some(addr))),
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionRefused
                                | std::io::ErrorKind::Interrupted
                        ) =>
                    {
                        // On Windows, delayed ICMP Port Unreachable from missed Tier 4 probes
                        // surfaces as WSAECONNRESET on the shared UDP socket; ignore and keep
                        // receiving authenticated tunnel packets.
                        continue;
                    }
                    Err(err) => return Err(err),
                }
            },
            ActiveTransport::Relay { tcp } => {
                let mut len_buf = [0u8; 2];
                tcp.read_exact(&mut len_buf).await?;
                let n = u16::from_be_bytes(len_buf) as usize;
                if n > buf.len() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "relay frame exceeds MTU",
                    ));
                }
                tcp.read_exact(&mut buf[..n]).await?;
                Ok((n, None))
            }
        }
    }
}

fn build_nonce(session_id: u32, seq64: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[0..4].copy_from_slice(&session_id.to_le_bytes());
    nonce[4..12].copy_from_slice(&seq64.to_le_bytes());
    nonce
}

fn encrypt_tunnel_packet(
    cipher: &ZbAeadCipher,
    slot: &mut PacketSlot,
    channel: u8,
    flags: u8,
    session_id: u32,
    seq64: u64,
    plaintext: &[u8],
) -> Result<usize, String> {
    let offset = PACKET_HEADROOM_BYTES;
    slot.payload_offset = offset as u16;
    let aad_start = offset - OUTER_HDR_BYTES;
    slot.buf[aad_start] = channel;
    slot.buf[aad_start + 1] = flags;
    slot.buf[aad_start + 2] = 0;
    slot.buf[aad_start + 3] = 0;
    slot.buf[aad_start + 4..aad_start + 8].copy_from_slice(&session_id.to_le_bytes());
    slot.buf[aad_start + 8..aad_start + 12].copy_from_slice(&(seq64 as u32).to_le_bytes());
    slot.buf[offset..offset + plaintext.len()].copy_from_slice(plaintext);

    let nonce = build_nonce(session_id, seq64);
    let ct_len = cipher
        .encrypt_in_place(slot, OUTER_HDR_BYTES, plaintext.len(), &nonce)
        .map_err(|e| format!("aead encrypt: {e}"))?;
    Ok(OUTER_HDR_BYTES + ct_len)
}

fn decrypt_tunnel_packet(
    cipher: &ZbAeadCipher,
    replay: &mut AntiReplayTracker,
    slot: &mut PacketSlot,
    raw: &[u8],
    expected_session_id: u32,
) -> Result<(u8, u8, usize), String> {
    if raw.len() < OUTER_HDR_BYTES + AEAD_TAG_BYTES {
        return Err("short packet".to_owned());
    }
    let sid = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
    if sid != expected_session_id {
        return Err("session_id mismatch".to_owned());
    }
    let seq32 = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
    let seq64 = expand_seq_64(replay.highest_seq(), seq32);
    if !replay.pre_check(seq64) {
        return Err("replay rejected".to_owned());
    }

    let offset = PACKET_HEADROOM_BYTES;
    slot.payload_offset = offset as u16;
    let aad_start = offset - OUTER_HDR_BYTES;
    if raw.len() > slot.buf.len().saturating_sub(aad_start) {
        return Err("oversized packet".to_owned());
    }
    slot.buf[aad_start..aad_start + raw.len()].copy_from_slice(raw);

    let nonce = build_nonce(expected_session_id, seq64);
    let ct_with_tag_len = raw.len() - OUTER_HDR_BYTES;
    let pt_len = cipher
        .decrypt_in_place(slot, OUTER_HDR_BYTES, ct_with_tag_len, &nonce)
        .map_err(|e| format!("aead decrypt: {e}"))?;
    replay.commit(seq64);

    Ok((raw[0], raw[1], pt_len))
}

async fn run_noise_ik_handshake(
    transport: &mut ActiveTransport,
    cfg: &P2pSessionLaunchConfig,
    local_keypair: &LocalDeviceKeypair,
) -> Result<(ZbAeadCipher, ZbAeadCipher, u32), String> {
    let suite = CipherSuite::ChaCha20Poly1305;
    let deadline = Instant::now() + Duration::from_millis(HANDSHAKE_TIMEOUT_MS);
    let mut rx_buf = [0u8; 1400];

    if !cfg.is_host {
        // Client = Noise_IK Initiator
        let mut noise = NoiseIkSession::new_initiator(local_keypair, &cfg.peer_x25519_pub, suite)
            .map_err(|e| format!("noise init: {e}"))?;
        let mut msg1 = [0u8; 512];
        let m1_len = noise
            .write_message(&cfg.session_id.to_le_bytes(), &mut msg1)
            .map_err(|e| format!("noise write msg1: {e}"))?;
        let mut wire1 = Vec::with_capacity(6 + m1_len);
        wire1.push(TUNNEL_CH_NOISE);
        wire1.push(1); // Msg1
        wire1.extend_from_slice(&cfg.session_id.to_le_bytes());
        wire1.extend_from_slice(&msg1[..m1_len]);

        let mut last_send = Instant::now() - Duration::from_secs(1);
        while Instant::now() < deadline {
            if last_send.elapsed() >= Duration::from_millis(80) {
                let _ = transport.send_packet(&wire1).await;
                last_send = Instant::now();
            }
            match tokio::time::timeout(Duration::from_millis(60), transport.recv_packet(&mut rx_buf))
                .await
            {
                Ok(Ok((n, _)))
                    if n > 6
                        && rx_buf[0] == TUNNEL_CH_NOISE
                        && rx_buf[1] == 2
                        && u32::from_le_bytes([rx_buf[2], rx_buf[3], rx_buf[4], rx_buf[5]])
                            == cfg.session_id =>
                {
                    let mut payload_out = [0u8; 128];
                    noise
                        .read_message(&rx_buf[6..n], &mut payload_out)
                        .map_err(|e| format!("noise read msg2: {e}"))?;
                    let keys = noise
                        .into_transport_keys()
                        .map_err(|e| format!("noise keys: {e}"))?;
                    let (h2c, c2h) = keys
                        .build_ciphers()
                        .map_err(|e| format!("noise ciphers: {e}"))?;
                    // Client encrypts with c2h, decrypts with h2c
                    return Ok((c2h, h2c, keys.session_id));
                }
                Ok(Err(e)) => return Err(format!("handshake recv: {e}")),
                _ => {}
            }
        }
        Err("Noise_IK initiator handshake timed out".to_owned())
    } else {
        // Host = Noise_IK Responder (strictly authorizes peer's X25519 key in TrustStore)
        let mut trust = InMemoryTrustStore::new();
        let mut peer_dev_id = [0u8; 16];
        peer_dev_id.copy_from_slice(&cfg.peer_ed25519_pub[..16]);
        let _ = trust.upsert_peer(TrustedPeerRecord {
            device_id: DeviceId(peer_dev_id),
            ed25519_public: cfg.peer_ed25519_pub,
            x25519_public: cfg.peer_x25519_pub,
            alias: "p2p-peer".to_owned(),
            paired_at_unix_secs: unix_now_ms() / 1000,
            unattended_allowed: true,
        });

        let mut noise = NoiseIkSession::new_responder(local_keypair, suite, &trust)
            .map_err(|e| format!("noise resp: {e}"))?;
        while Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(80), transport.recv_packet(&mut rx_buf))
                .await
            {
                Ok(Ok((n, maybe_addr)))
                    if n > 6
                        && rx_buf[0] == TUNNEL_CH_NOISE
                        && rx_buf[1] == 1
                        && u32::from_le_bytes([rx_buf[2], rx_buf[3], rx_buf[4], rx_buf[5]])
                            == cfg.session_id =>
                {
                    if let (ActiveTransport::Udp { peer_addr, .. }, Some(src)) =
                        (&mut *transport, maybe_addr)
                    {
                        *peer_addr = src;
                    }
                    let mut payload_out = [0u8; 128];
                    noise
                        .read_message(&rx_buf[6..n], &mut payload_out)
                        .map_err(|e| format!("noise read msg1: {e}"))?;
                    let mut msg2 = [0u8; 512];
                    let m2_len = noise
                        .write_message(&cfg.session_id.to_le_bytes(), &mut msg2)
                        .map_err(|e| format!("noise write msg2: {e}"))?;
                    let mut wire2 = Vec::with_capacity(6 + m2_len);
                    wire2.push(TUNNEL_CH_NOISE);
                    wire2.push(2); // Msg2
                    wire2.extend_from_slice(&cfg.session_id.to_le_bytes());
                    wire2.extend_from_slice(&msg2[..m2_len]);
                    // Send Msg2 twice for UDP loss resilience
                    let _ = transport.send_packet(&wire2).await;
                    let _ = transport.send_packet(&wire2).await;

                    let keys = noise
                        .into_transport_keys()
                        .map_err(|e| format!("noise keys: {e}"))?;
                    let (h2c, c2h) = keys
                        .build_ciphers()
                        .map_err(|e| format!("noise ciphers: {e}"))?;
                    // Host encrypts with h2c, decrypts with c2h
                    return Ok((h2c, c2h, keys.session_id));
                }
                Ok(Err(e)) => return Err(format!("handshake recv: {e}")),
                _ => {}
            }
        }
        Err("Noise_IK responder handshake timed out".to_owned())
    }
}

struct SentChunk {
    stream_seq: u32,
    flags: u8,
    payload: Vec<u8>,
    last_sent: Instant,
    retransmits: u32,
}

struct AckSendCtx<'a> {
    transport: &'a mut ActiveTransport,
    tx_cipher: &'a ZbAeadCipher,
    tx_slot: &'a mut PacketSlot,
    transport_sid: u32,
    tx_pkt_seq: &'a mut u64,
}

async fn send_tunnel_ack_frame(
    ctx: AckSendCtx<'_>,
    rx_expected_seq: u32,
    rx_reorder: &BTreeMap<u32, (u8, Vec<u8>)>,
    flags: u8,
) -> bool {
    let mut sack_bits: u64 = 0;
    for &seq_k in rx_reorder.keys() {
        if seq_k > rx_expected_seq {
            let diff = seq_k - rx_expected_seq;
            if diff <= 64 {
                sack_bits |= 1u64 << (diff - 1);
            }
        }
    }
    let mut ack_pt = [0u8; INNER_ACK_BYTES];
    ack_pt[0..4].copy_from_slice(&rx_expected_seq.to_le_bytes());
    ack_pt[4..12].copy_from_slice(&sack_bits.to_le_bytes());
    if let Ok(wire_len) = encrypt_tunnel_packet(
        ctx.tx_cipher,
        ctx.tx_slot,
        TUNNEL_CH_ACK,
        flags,
        ctx.transport_sid,
        *ctx.tx_pkt_seq,
        &ack_pt,
    ) {
        *ctx.tx_pkt_seq += 1;
        let aad_start = PACKET_HEADROOM_BYTES - OUTER_HDR_BYTES;
        return ctx
            .transport
            .send_packet(&ctx.tx_slot.buf[aad_start..aad_start + wire_len])
            .await
            .is_ok();
    }
    false
}

fn drain_tcp_write_backlog(
    local_tx: &mpsc::Sender<Option<Vec<u8>>>,
    backlog: &mut VecDeque<Option<Vec<u8>>>,
) -> bool {
    while let Some(front) = backlog.pop_front() {
        match local_tx.try_send(front) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(item)) => {
                backlog.push_front(item);
                return true;
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                return false;
            }
        }
    }
    true
}

async fn run_encrypted_stream_bridge(
    mut transport: ActiveTransport,
    tx_cipher: ZbAeadCipher,
    rx_cipher: ZbAeadCipher,
    local_stream: TcpStream,
    ctx: BridgeContext,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let BridgeContext {
        transport_sid,
        cfg,
        upgrade_udp,
        status_state,
        link_badge_atomic,
        rtt_us_atomic,
        upgraded_atomic,
    } = ctx;
    let _ = local_stream.set_nodelay(true);
    // Decouple local TCP writes from the UDP/ACK loop so brief viewer pauses (e.g. Windows
    // SwapChain resize or D3D11VA decode bursts) NEVER block UDP intake or SACK flushing!
    let (mut local_read, mut local_write) = local_stream.into_split();
    let (local_tx, mut local_rx) = mpsc::channel::<Option<Vec<u8>>>(512);
    let writer_task = tokio::spawn(async move {
        while let Some(item) = local_rx.recv().await {
            match item {
                Some(chunk) => {
                    if !chunk.is_empty() && local_write.write_all(&chunk).await.is_err() {
                        break;
                    }
                }
                None => {
                    let _ = local_write.shutdown().await;
                    break;
                }
            }
        }
    });
    let mut tcp_write_backlog: VecDeque<Option<Vec<u8>>> = VecDeque::new();

    let mut tx_slot = Box::new(PacketSlot::default());
    let mut rx_slot = Box::new(PacketSlot::default());
    let mut replay = AntiReplayTracker::new();

    let mut tx_pkt_seq: u64 = 1;
    let mut next_stream_seq: u32 = 1;
    let mut rx_expected_seq: u32 = 1;
    let mut inflight: BTreeMap<u32, SentChunk> = BTreeMap::new();
    let mut rx_reorder: BTreeMap<u32, (u8, Vec<u8>)> = BTreeMap::new();

    let mut tcp_read_buf = vec![0u8; MAX_TUNNEL_PLAINTEXT_BYTES - INNER_DATA_HDR_BYTES];
    let mut tx_pt_buf = Vec::with_capacity(MAX_TUNNEL_PLAINTEXT_BYTES);
    let mut wire_rx_buf = [0u8; 1500];
    let mut ack_dirty = false;
    let mut unacked_rx_count: u32 = 0;
    let tunnel_start = Instant::now();
    let mut tx_pacer = crate::imp::pacer::MicrosecondPacer::new(64_000_000);
    let mut paced_bps: u64 = 64_000_000;
    use crate::contract::PacketPacer as _;
    let mut last_tx_activity = Instant::now();
    let mut last_rx_activity = Instant::now();
    let mut last_upgrade_try = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_millis(4));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut upgrade_buf = [0u8; 256];
    let sender_flags = if cfg.is_host { PUNCH_FLAG_IS_HOST_SENDER } else { 0 };

    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        if !drain_tcp_write_backlog(&local_tx, &mut tcp_write_backlog) {
            break;
        }

        let can_read_tcp = inflight.len() < MAX_INFLIGHT_PACKETS;

        // Fair select (NO `biased;`): prevents high-bitrate incoming H.264 bursts from starving
        // `tick.tick()` SACK flushes, retransmits, and outgoing control/input frames!
        tokio::select! {
            _ = shutdown_rx.changed() => {
                break;
            }

            // 1. Incoming encrypted packet from UDP P2P or Tier 5 Cloudflare Relay
            pkt_res = transport.recv_packet(&mut wire_rx_buf) => {
                match pkt_res {
                    Ok((n, maybe_src)) => {
                        if n == 0 {
                            continue;
                        }
                        // Ignore lingering 0xF1 punch probes after connected
                        if wire_rx_buf[0] == TUNNEL_CH_PUNCH {
                            if let (ActiveTransport::Udp { socket, .. }, Some(src)) = (&transport, maybe_src) {
                                if let Some(p) = verify_incoming_punch_probe(
                                    &wire_rx_buf[..n],
                                    &cfg.punch_key,
                                    cfg.session_token,
                                ) {
                                    let ack = build_signed_punch_probe(
                                        &cfg.punch_key,
                                        PUNCH_MSG_ACK,
                                        p.tier_hint,
                                        sender_flags,
                                        p.candidate_id,
                                        p.tx_ts_us32,
                                        cfg.session_token,
                                    );
                                    let _ = socket.send_to(&encode_punch_bytes(&ack), src).await;
                                }
                            }
                            continue;
                        }

                        if let Ok((ch, flags, pt_len)) = decrypt_tunnel_packet(
                            &rx_cipher,
                            &mut replay,
                            &mut rx_slot,
                            &wire_rx_buf[..n],
                            transport_sid,
                        ) {
                            last_rx_activity = Instant::now();
                            // 0-RTT Address Migration: authenticated AEAD packet from a new source
                            // atomically migrates UDP peer_addr without re-handshaking!
                            if let (ActiveTransport::Udp { peer_addr, .. }, Some(src)) =
                                (&mut transport, maybe_src)
                            {
                                if *peer_addr != src {
                                    *peer_addr = src;
                                    if let Ok(mut st) = status_state.lock() {
                                        st.peer_addr = src.to_string();
                                    }
                                }
                            }

                            let pt = &rx_slot.buf[PACKET_HEADROOM_BYTES..PACKET_HEADROOM_BYTES + pt_len];
                            if ch == TUNNEL_CH_DATA && pt.len() >= INNER_DATA_HDR_BYTES {
                                let sseq = u32::from_le_bytes([pt[0], pt[1], pt[2], pt[3]]);
                                let data = &pt[INNER_DATA_HDR_BYTES..];
                                let is_out_of_order = sseq > rx_expected_seq;
                                if sseq >= rx_expected_seq
                                    && rx_reorder.len() < MAX_RX_REORDER_PACKETS
                                    && !rx_reorder.contains_key(&sseq)
                                {
                                    rx_reorder.insert(sseq, (flags, data.to_vec()));
                                }
                                ack_dirty = true;
                                unacked_rx_count = unacked_rx_count.saturating_add(1);

                                // Deliver all contiguous in-order chunks to local TCP writer non-blockingly
                                let mut got_fin = false;
                                while let Some((f, chunk)) = rx_reorder.remove(&rx_expected_seq) {
                                    rx_expected_seq = rx_expected_seq.wrapping_add(1);
                                    if !chunk.is_empty() {
                                        if tcp_write_backlog.is_empty() {
                                            match local_tx.try_send(Some(chunk)) {
                                                Ok(()) => {}
                                                Err(mpsc::error::TrySendError::Full(item)) => {
                                                    tcp_write_backlog.push_back(item);
                                                }
                                                Err(mpsc::error::TrySendError::Closed(_)) => {
                                                    got_fin = true;
                                                    break;
                                                }
                                            }
                                        } else if tcp_write_backlog.len() < MAX_LOCAL_TCP_BACKLOG_CHUNKS {
                                            tcp_write_backlog.push_back(Some(chunk));
                                        } else {
                                            // Local viewer stalled beyond 2048-chunk (~2.3 MB) buffer
                                            got_fin = true;
                                            break;
                                        }
                                    }
                                    if (f & DATA_FLAG_FIN) != 0 {
                                        if tcp_write_backlog.is_empty() {
                                            let _ = local_tx.try_send(None);
                                        } else {
                                            tcp_write_backlog.push_back(None);
                                        }
                                        got_fin = true;
                                        break;
                                    }
                                }

                                // Immediate SACK every 16 packets or on any reordering gap so
                                // high-bitrate Win->Win streams never stall waiting for an 8ms tick!
                                if (unacked_rx_count >= ACK_EVERY_N_PACKETS || is_out_of_order)
                                    && send_tunnel_ack_frame(
                                        AckSendCtx {
                                            transport: &mut transport,
                                            tx_cipher: &tx_cipher,
                                            tx_slot: &mut tx_slot,
                                            transport_sid,
                                            tx_pkt_seq: &mut tx_pkt_seq,
                                        },
                                        rx_expected_seq,
                                        &rx_reorder,
                                        0,
                                    )
                                    .await
                                {
                                    ack_dirty = false;
                                    unacked_rx_count = 0;
                                    last_tx_activity = Instant::now();
                                }

                                if got_fin {
                                    break;
                                }
                            } else if ch == TUNNEL_CH_ACK && pt.len() >= INNER_ACK_BYTES {
                                let cum_ack = u32::from_le_bytes([pt[0], pt[1], pt[2], pt[3]]);
                                let sack_bits = u64::from_le_bytes([
                                    pt[4], pt[5], pt[6], pt[7], pt[8], pt[9], pt[10], pt[11],
                                ]);
                                let now = Instant::now();
                                let mut sample_rtt_us: Option<u32> = None;

                                // Remove cumulatively acknowledged packets
                                let done_keys: Vec<u32> = inflight
                                    .keys()
                                    .copied()
                                    .take_while(|&k| k < cum_ack)
                                    .collect();
                                let acked_any = !done_keys.is_empty();
                                for k in done_keys {
                                    if let Some(sent) = inflight.remove(&k) {
                                        if sent.retransmits == 0 {
                                            sample_rtt_us =
                                                Some(now.duration_since(sent.last_sent).as_micros().min(500_000) as u32);
                                        }
                                    }
                                }
                                // Remove selectively acknowledged packets
                                for bit in 0..64u32 {
                                    if (sack_bits & (1u64 << bit)) != 0 {
                                        let sacked_seq = cum_ack.wrapping_add(bit + 1);
                                        inflight.remove(&sacked_seq);
                                    }
                                }
                                // Fast retransmit the missing gap head immediately when SACK signals loss
                                if sack_bits != 0 {
                                    let cur_rtt_ms = (rtt_us_atomic.load(Ordering::Relaxed) / 1000).max(24) as u64;
                                    let fast_rto = Duration::from_millis((cur_rtt_ms / 2).clamp(12, 100));
                                    if let Some(missing) = inflight.get_mut(&cum_ack) {
                                        if now.duration_since(missing.last_sent) >= fast_rto {
                                            tx_pt_buf.clear();
                                            tx_pt_buf.extend_from_slice(&missing.stream_seq.to_le_bytes());
                                            tx_pt_buf.extend_from_slice(&missing.payload);
                                            if let Ok(wire_len) = encrypt_tunnel_packet(
                                                &tx_cipher,
                                                &mut tx_slot,
                                                TUNNEL_CH_DATA,
                                                missing.flags,
                                                transport_sid,
                                                tx_pkt_seq,
                                                &tx_pt_buf,
                                            ) {
                                                tx_pkt_seq += 1;
                                                let aad_start = PACKET_HEADROOM_BYTES - OUTER_HDR_BYTES;
                                                let _ = transport
                                                    .send_packet(&tx_slot.buf[aad_start..aad_start + wire_len])
                                                    .await;
                                                missing.last_sent = now;
                                                missing.retransmits = missing.retransmits.saturating_add(1);
                                                last_tx_activity = now;
                                                // Gently pull back pacing ceiling on loss to smooth retries.
                                                paced_bps = (paced_bps.saturating_mul(92) / 100).max(16_000_000);
                                                tx_pacer.update_bandwidth_bps(paced_bps);
                                            }
                                        }
                                    }
                                } else if acked_any {
                                    // Smooth recovery of pacing rate on clean cumulative ACK progress.
                                    paced_bps = (paced_bps.saturating_add(250_000)).min(96_000_000);
                                    tx_pacer.update_bandwidth_bps(paced_bps);
                                }
                                // Reply once to a keepalive ping (with flags=0, no ping-pong loop) so
                                // both sides keep `last_rx_activity` fresh during 0fps static idle!
                                if (flags & ACK_FLAG_KEEPALIVE) != 0
                                    && last_tx_activity.elapsed() >= Duration::from_secs(5)
                                {
                                    ack_dirty = true;
                                }
                                if let Some(rtt) = sample_rtt_us {
                                    let prev = rtt_us_atomic.load(Ordering::Relaxed);
                                    let smooth = if prev == 0 { rtt } else { (prev * 7 + rtt) / 8 };
                                    rtt_us_atomic.store(smooth, Ordering::Relaxed);
                                    if let Ok(mut st) = status_state.lock() {
                                        st.rtt_ms = (smooth as f32) / 1000.0;
                                    }
                                }
                            }
                        }
                    }
                    Err(_) => break,
                }
            }

            // 2. Outgoing plaintext bytes from local H.264 Host or Viewer TCP loopback
            read_res = local_read.read(&mut tcp_read_buf), if can_read_tcp => {
                match read_res {
                    Ok(0) => {
                        let sseq = next_stream_seq;
                        let mut pt = Vec::with_capacity(INNER_DATA_HDR_BYTES);
                        pt.extend_from_slice(&sseq.to_le_bytes());
                        if let Ok(wire_len) = encrypt_tunnel_packet(
                            &tx_cipher,
                            &mut tx_slot,
                            TUNNEL_CH_DATA,
                            DATA_FLAG_FIN,
                            transport_sid,
                            tx_pkt_seq,
                            &pt,
                        ) {
                            let aad_start = PACKET_HEADROOM_BYTES - OUTER_HDR_BYTES;
                            let _ = transport.send_packet(&tx_slot.buf[aad_start..aad_start + wire_len]).await;
                        }
                        break;
                    }
                    Ok(n) => {
                        let sseq = next_stream_seq;
                        next_stream_seq = next_stream_seq.wrapping_add(1);
                        tx_pt_buf.clear();
                        tx_pt_buf.extend_from_slice(&sseq.to_le_bytes());
                        tx_pt_buf.extend_from_slice(&tcp_read_buf[..n]);

                        if let Ok(wire_len) = encrypt_tunnel_packet(
                            &tx_cipher,
                            &mut tx_slot,
                            TUNNEL_CH_DATA,
                            0,
                            transport_sid,
                            tx_pkt_seq,
                            &tx_pt_buf,
                        ) {
                            // Microsecond UDP Pacing for large video burst chunks (> 128 B) while
                            // allowing small interactive input/control frames to bypass with 0 delay.
                            if n > 128 {
                                let now_us = tunnel_start.elapsed().as_micros() as u64;
                                let send_at_us = tx_pacer.schedule_packet(
                                    zb_proto::ChannelId::VideoStream,
                                    wire_len,
                                    now_us,
                                );
                                if send_at_us > now_us.saturating_add(250) {
                                    let wait_us = (send_at_us - now_us).min(2_000);
                                    tokio::time::sleep(Duration::from_micros(wait_us)).await;
                                }
                            }
                            tx_pkt_seq += 1;
                            let aad_start = PACKET_HEADROOM_BYTES - OUTER_HDR_BYTES;
                            if transport.send_packet(&tx_slot.buf[aad_start..aad_start + wire_len]).await.is_err() {
                                break;
                            }
                            last_tx_activity = Instant::now();
                            inflight.insert(
                                sseq,
                                SentChunk {
                                    stream_seq: sseq,
                                    flags: 0,
                                    payload: tcp_read_buf[..n].to_vec(),
                                    last_sent: Instant::now(),
                                    retransmits: 0,
                                },
                            );
                        }
                    }
                    Err(_) => break,
                }
            }

            // 3. Periodic SACK flush, fast RTO retransmit, 15s CGNAT keepalive & 30s Relay->P2P upgrader
            _ = tick.tick() => {
                let now = Instant::now();

                // Dead-peer watchdog: avoid permanent freeze if peer disappears mid-session
                if last_rx_activity.elapsed() >= Duration::from_secs(PEER_INACTIVITY_TIMEOUT_SECS) {
                    break;
                }

                // Immediate SACK flush or 15s CGNAT keepalive
                if ack_dirty || last_tx_activity.elapsed() >= Duration::from_secs(CGNAT_KEEPALIVE_SECS) {
                    let flags = if ack_dirty { 0 } else { ACK_FLAG_KEEPALIVE };
                    if send_tunnel_ack_frame(
                        AckSendCtx {
                            transport: &mut transport,
                            tx_cipher: &tx_cipher,
                            tx_slot: &mut tx_slot,
                            transport_sid,
                            tx_pkt_seq: &mut tx_pkt_seq,
                        },
                        rx_expected_seq,
                        &rx_reorder,
                        flags,
                    )
                    .await
                    {
                        ack_dirty = false;
                        unacked_rx_count = 0;
                        last_tx_activity = now;
                    }
                }

                // Selective RTO retransmit (fast WAN recovery without TCP head-of-line stalls)
                let cur_rtt_ms = (rtt_us_atomic.load(Ordering::Relaxed) / 1000).max(16) as u64;
                let rto = Duration::from_millis((cur_rtt_ms * 2).clamp(24, 250));
                let mut resend_count = 0usize;
                let mut peer_unresponsive = false;
                for chunk in inflight.values_mut() {
                    if chunk.retransmits >= MAX_PACKET_RETRANSMITS {
                        peer_unresponsive = true;
                        break;
                    }
                    if resend_count >= 16 {
                        break;
                    }
                    if now.duration_since(chunk.last_sent) >= rto {
                        tx_pt_buf.clear();
                        tx_pt_buf.extend_from_slice(&chunk.stream_seq.to_le_bytes());
                        tx_pt_buf.extend_from_slice(&chunk.payload);
                        if let Ok(wire_len) = encrypt_tunnel_packet(
                            &tx_cipher,
                            &mut tx_slot,
                            TUNNEL_CH_DATA,
                            chunk.flags,
                            transport_sid,
                            tx_pkt_seq,
                            &tx_pt_buf,
                        ) {
                            tx_pkt_seq += 1;
                            let aad_start = PACKET_HEADROOM_BYTES - OUTER_HDR_BYTES;
                            let _ = transport.send_packet(&tx_slot.buf[aad_start..aad_start + wire_len]).await;
                            chunk.last_sent = now;
                            chunk.retransmits = chunk.retransmits.saturating_add(1);
                            resend_count += 1;
                        }
                    }
                }
                if peer_unresponsive {
                    break;
                }

                // Tier 5 -> Direct P2P 30-second silent background upgrader (0-RTT SessionID switchover)
                if matches!(transport, ActiveTransport::Relay { .. }) {
                    if let Some(ref udp_sock) = upgrade_udp {
                        if last_upgrade_try.elapsed() >= Duration::from_secs(RELAY_UPGRADE_INTERVAL_SECS) {
                            last_upgrade_try = now;
                            let ts_us32 = (unix_now_ms().saturating_mul(1000)) as u32;
                            for c in &cfg.peer_candidates {
                                if c.addr.is_ipv4() {
                                    let probe = build_signed_punch_probe(
                                        &cfg.punch_key,
                                        PUNCH_MSG_RELAY_UPGRADE,
                                        PUNCH_TIER_STUN_CONE,
                                        sender_flags,
                                        tx_pkt_seq as u32,
                                        ts_us32,
                                        cfg.session_token,
                                    );
                                    let _ = udp_sock.send_to(&encode_punch_bytes(&probe), c.addr).await;
                                }
                            }
                        }
                        if let Ok((n, src)) = udp_sock.try_recv_from(&mut upgrade_buf) {
                            if let Some(pkt) = verify_incoming_punch_probe(
                                &upgrade_buf[..n],
                                &cfg.punch_key,
                                cfg.session_token,
                            ) {
                                // Always answer with redundant ACKs so peer can confirm bidirectionality.
                                let ack = build_signed_punch_probe(
                                    &cfg.punch_key,
                                    PUNCH_MSG_ACK,
                                    PUNCH_TIER_STUN_CONE,
                                    sender_flags,
                                    pkt.candidate_id,
                                    pkt.tx_ts_us32,
                                    cfg.session_token,
                                );
                                let ack_bytes = encode_punch_bytes(&ack);
                                let _ = udp_sock.send_to(&ack_bytes, src).await;
                                let _ = udp_sock.send_to(&ack_bytes, src).await;
                                // Only drop Cloudflare Relay and perform 0-RTT cutover after
                                // receiving bidirectional PUNCH_MSG_ACK confirmation!
                                if pkt.msg_kind == PUNCH_MSG_ACK {
                                    transport = ActiveTransport::Udp {
                                        socket: Arc::clone(udp_sock),
                                        peer_addr: src,
                                    };
                                    link_badge_atomic.store(2, Ordering::Release);
                                    upgraded_atomic.store(true, Ordering::Release);
                                    if let Ok(mut st) = status_state.lock() {
                                        st.link_badge = 2;
                                        st.need_relay = false;
                                        st.upgraded_to_p2p = true;
                                        st.peer_addr = src.to_string();
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    for item in tcp_write_backlog {
        if tokio::time::timeout(Duration::from_millis(50), local_tx.send(item))
            .await
            .is_err()
        {
            break;
        }
    }
    drop(local_tx);
    let mut writer_task = writer_task;
    if tokio::time::timeout(Duration::from_millis(150), &mut writer_task)
        .await
        .is_err()
    {
        writer_task.abort();
    }
}

/// Starts a background Host or Client P2P session using a previously prepared warm socket.
/// Immediately returns `(session_handle, local_tunnel_port, relay_bridge_port)`.
pub fn start_p2p_session(cfg: P2pSessionLaunchConfig) -> Result<(u64, u16, u16), String> {
    let reg = registry();

    let (v4_std, v6_std, bind_v4_ip, local_nat) = {
        let mut taken = None;
        let max_wait_iters = if cfg.reuse_warm_on_fail && cfg.prepared_handle != 0 {
            15
        } else {
            1
        };
        for attempt in 0..max_wait_iters {
            {
                let mut map = reg
                    .warm_sockets
                    .lock()
                    .map_err(|_| "warm socket lock poisoned".to_owned())?;
                if let Some(entry) = map.remove(&cfg.prepared_handle) {
                    taken = Some((entry.v4_socket, entry.v6_socket, entry.bind_v4_ip, entry.nat_type));
                    break;
                }
            }
            if attempt + 1 < max_wait_iters {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        if let Some(found) = taken {
            found
        } else {
            (
                bind_tuned_udp_v4(0).map_err(|e| format!("udp fallback bind: {e}"))?,
                None,
                None,
                NatBehaviorType::Unknown,
            )
        }
    };
    let local_has_ipv6 = v6_std.is_some();

    // Bind local loopback TCP bridge(s) synchronously so caller gets exact ports immediately
    let client_listener = if !cfg.is_host {
        let l = std::net::TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("local tunnel bind: {e}"))?;
        l.set_nonblocking(true)
            .map_err(|e| format!("local tunnel nonblocking: {e}"))?;
        Some(l)
    } else {
        None
    };
    let local_tunnel_port = client_listener
        .as_ref()
        .and_then(|l| l.local_addr().ok())
        .map(|a| a.port())
        .unwrap_or(0);

    let relay_listener = std::net::TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("relay bridge bind: {e}"))?;
    relay_listener
        .set_nonblocking(true)
        .map_err(|e| format!("relay bridge nonblocking: {e}"))?;
    let relay_bridge_port = relay_listener
        .local_addr()
        .map_err(|e| format!("relay bridge addr: {e}"))?
        .port();

    let session_handle = reg.next_handle.fetch_add(1, Ordering::Relaxed);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let status = Arc::new(Mutex::new(P2pSessionStatus {
        state: "punching".to_owned(),
        link_badge: 2,
        rtt_ms: 0.0,
        peer_addr: String::new(),
        local_tunnel_port,
        relay_bridge_port,
        need_relay: false,
        upgraded_to_p2p: false,
        error: String::new(),
    }));
    let need_relay = Arc::new(AtomicBool::new(false));
    let link_badge = Arc::new(AtomicU8::new(2));
    let rtt_us = Arc::new(AtomicU32::new(0));
    let upgraded_to_p2p = Arc::new(AtomicBool::new(false));

    if let Ok(mut map) = reg.sessions.lock() {
        map.insert(
            session_handle,
            ActiveSessionEntry {
                shutdown_tx,
                state: Arc::clone(&status),
            },
        );
    }

    let status_bg = Arc::clone(&status);
    let need_relay_bg = Arc::clone(&need_relay);
    let link_badge_bg = Arc::clone(&link_badge);
    let rtt_us_bg = Arc::clone(&rtt_us);
    let upgraded_bg = Arc::clone(&upgraded_to_p2p);

    reg.runtime.spawn(async move {
        let hit = execute_p2p_waterfall(
            v4_std,
            v6_std,
            bind_v4_ip,
            local_nat,
            &cfg,
            &shutdown_rx,
        )
        .await;

        let (mut transport, upgrade_udp) = match hit {
            PunchHit::Direct {
                socket,
                peer_addr,
                link_badge: badge,
                rtt_us: init_rtt,
            } => {
                // Immediately close unused local loopback relay listener on Direct P2P success.
                drop(relay_listener);
                link_badge_bg.store(badge, Ordering::Release);
                rtt_us_bg.store(init_rtt, Ordering::Release);
                if let Ok(mut st) = status_bg.lock() {
                    st.state = "handshaking".to_owned();
                    st.link_badge = badge;
                    st.rtt_ms = (init_rtt as f32) / 1000.0;
                    st.peer_addr = peer_addr.to_string();
                }
                (ActiveTransport::Udp { socket, peer_addr }, None)
            }
            PunchHit::NeedRelay {
                v4_socket,
                v6_socket,
                rx_any,
                rx_valid,
            } => {
                if !cfg.allow_relay {
                    drop(relay_listener);
                    let local_is_cone = !matches!(
                        local_nat,
                        NatBehaviorType::SymmetricLinearDeltaNat4
                            | NatBehaviorType::SymmetricRandomNat4
                            | NatBehaviorType::Unknown
                    );
                    // Preserve Cone NAT3 router pinholes cumulatively across sequential retry
                    // phases (`256 -> 512 -> ... -> 2048` simultaneous open pinholes!) by returning
                    // the live warm socket back under `cfg.prepared_handle` BEFORE marking failed!
                    if cfg.reuse_warm_on_fail && local_is_cone && cfg.prepared_handle != 0 {
                        if let Some(std_v4) =
                            Arc::try_unwrap(v4_socket).ok().and_then(|s| s.into_std().ok())
                        {
                            let std_v6 = v6_socket.and_then(|s| {
                                Arc::try_unwrap(s).ok().and_then(|u| u.into_std().ok())
                            });
                            if let Ok(mut map) = registry().warm_sockets.lock() {
                                map.insert(
                                    cfg.prepared_handle,
                                    WarmSocketEntry {
                                        v4_socket: std_v4,
                                        v6_socket: std_v6,
                                        bind_v4_ip,
                                        nat_type: local_nat,
                                        created_at: Instant::now(),
                                    },
                                );
                            }
                        }
                    } else {
                        drop(v4_socket);
                        drop(v6_socket);
                    }
                    let peer_has_ipv6 = cfg.peer_candidates.iter().any(|c| c.addr.is_ipv6());
                    let diag = format!(
                        "P2P 直连打洞失败（本机: {} / IPv6:{}，对方: {} / IPv6:{}，探针收包:{}/{}，相位:{}；已禁用高延迟 Cloudflare 中继）。建议确认两端已开启公网 IPv6，或在路由器启用 UPnP/锥形 NAT。",
                        nat_type_zh(local_nat),
                        if local_has_ipv6 { "有" } else { "无" },
                        nat_type_zh(cfg.peer_nat_type),
                        if peer_has_ipv6 { "有" } else { "无" },
                        rx_valid,
                        rx_any,
                        cfg.punch_phase + 1,
                    );
                    if let Ok(mut st) = status_bg.lock() {
                        st.state = "failed".to_owned();
                        st.need_relay = false;
                        st.error = diag;
                    }
                    return;
                }
                need_relay_bg.store(true, Ordering::Release);
                link_badge_bg.store(3, Ordering::Release);
                if let Ok(mut st) = status_bg.lock() {
                    st.state = "need_relay".to_owned();
                    st.link_badge = 3;
                    st.need_relay = true;
                    st.peer_addr = "relay".to_owned();
                }
                // Wait up to 8 seconds for an explicitly configured low-latency relay bridge
                let tokio_rl = match TcpListener::from_std(relay_listener) {
                    Ok(l) => l,
                    Err(e) => {
                        if let Ok(mut st) = status_bg.lock() {
                            st.state = "failed".to_owned();
                            st.error = format!("relay listener: {e}");
                        }
                        return;
                    }
                };
                match tokio::time::timeout(Duration::from_secs(8), tokio_rl.accept()).await {
                    Ok(Ok((tcp, _))) => {
                        let _ = tcp.set_nodelay(true);
                        if let Ok(mut st) = status_bg.lock() {
                            st.state = "handshaking".to_owned();
                        }
                        (ActiveTransport::Relay { tcp }, Some(v4_socket))
                    }
                    _ => {
                        if let Ok(mut st) = status_bg.lock() {
                            st.state = "failed".to_owned();
                            st.error = "P2P 打洞超时且未建立中继连接".to_owned();
                        }
                        return;
                    }
                }
            }
        };

        // 1-RTT Noise_IK Handshake (derives ChaCha20-Poly1305 directional keys)
        let (tx_cipher, rx_cipher, transport_sid) =
            match run_noise_ik_handshake(&mut transport, &cfg, &registry().identity).await {
                Ok(v) => v,
                Err(e) => {
                    if let Ok(mut st) = status_bg.lock() {
                        st.state = "failed".to_owned();
                        st.error = e;
                    }
                    return;
                }
            };

        if let Ok(mut st) = status_bg.lock() {
            st.state = "connected".to_owned();
        }

        // Attach local loopback H.264 stream (Host -> connect 127.0.0.1:47990; Client -> accept local viewer)
        let local_stream = if cfg.is_host {
            let target = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), cfg.host_target_port);
            match TcpStream::connect(target).await {
                Ok(s) => s,
                Err(e) => {
                    if let Ok(mut st) = status_bg.lock() {
                        st.state = "failed".to_owned();
                        st.error = format!("local host 127.0.0.1:{}: {e}", cfg.host_target_port);
                    }
                    return;
                }
            }
        } else {
            let Some(std_l) = client_listener else {
                return;
            };
            let tokio_l = match TcpListener::from_std(std_l) {
                Ok(l) => l,
                Err(_) => return,
            };
            match tokio::time::timeout(Duration::from_secs(10), tokio_l.accept()).await {
                Ok(Ok((s, _))) => s,
                _ => {
                    if let Ok(mut st) = status_bg.lock() {
                        st.state = "failed".to_owned();
                        st.error = "local viewer did not attach to P2P tunnel".to_owned();
                    }
                    return;
                }
            }
        };

        run_encrypted_stream_bridge(
            transport,
            tx_cipher,
            rx_cipher,
            local_stream,
            BridgeContext {
                transport_sid,
                cfg,
                upgrade_udp,
                status_state: Arc::clone(&status_bg),
                link_badge_atomic: link_badge_bg,
                rtt_us_atomic: rtt_us_bg,
                upgraded_atomic: upgraded_bg,
            },
            shutdown_rx,
        )
        .await;

        if let Ok(mut st) = status_bg.lock() {
            if st.state != "failed" {
                st.state = "closed".to_owned();
            }
        }
    });

    Ok((session_handle, local_tunnel_port, relay_bridge_port))
}

pub fn poll_p2p_session_json(session_handle: u64) -> String {
    let reg = registry();
    let snapshot = reg
        .sessions
        .lock()
        .ok()
        .and_then(|map| map.get(&session_handle).map(|e| Arc::clone(&e.state)))
        .and_then(|arc| arc.lock().ok().map(|s| s.clone()));

    match snapshot {
        Some(st) => format!(
            "{{\"ok\":true,\"state\":\"{}\",\"linkBadge\":{},\"rttMs\":{:.2},\"peerAddr\":\"{}\",\"localTunnelPort\":{},\"relayBridgePort\":{},\"needRelay\":{},\"upgradedToP2p\":{},\"error\":\"{}\"}}",
            json_escape(&st.state),
            st.link_badge,
            st.rtt_ms,
            json_escape(&st.peer_addr),
            st.local_tunnel_port,
            st.relay_bridge_port,
            st.need_relay,
            st.upgraded_to_p2p,
            json_escape(&st.error),
        ),
        None => "{\"ok\":false,\"state\":\"closed\",\"error\":\"session_not_found\"}".to_owned(),
    }
}

pub fn stop_p2p_session(session_handle: u64) {
    let reg = registry();
    if let Ok(mut map) = reg.sessions.lock() {
        if let Some(entry) = map.remove(&session_handle) {
            let _ = entry.shutdown_tx.send(true);
        }
    }
}

// ---------------------------------------------------------------------------
// Minimal Zero-Dependency JSON Parser for `zb_p2p_start_session_json`
// ---------------------------------------------------------------------------

fn json_extract_str(src: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let pos = src.find(&needle)?;
    let rest = &src[pos + needle.len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    if !after.starts_with('"') {
        return None;
    }
    let mut out = String::new();
    let mut chars = after[1..].chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => {
                if let Some(esc) = chars.next() {
                    out.push(esc);
                }
            }
            other => out.push(other),
        }
    }
    None
}

fn json_extract_i64(src: &str, key: &str) -> Option<i64> {
    let needle = format!("\"{key}\"");
    let pos = src.find(&needle)?;
    let rest = &src[pos + needle.len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    let end = after
        .find(|c: char| !(c.is_ascii_digit() || c == '-'))
        .unwrap_or(after.len());
    after[..end].parse::<i64>().ok()
}

fn json_extract_bool(src: &str, key: &str) -> Option<bool> {
    let needle = format!("\"{key}\"");
    let pos = src.find(&needle)?;
    let rest = &src[pos + needle.len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    if after.starts_with("true") {
        Some(true)
    } else if after.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

fn json_extract_candidates(src: &str) -> Vec<TunnelCandidate> {
    let mut out = Vec::new();
    let Some(pos) = src.find("\"peerCandidates\"") else {
        return out;
    };
    let rest = &src[pos..];
    let Some(arr_start) = rest.find('[') else {
        return out;
    };

    // Scan to the matching array-closing `]` respecting JSON string quotes & escapes so
    // bracketed IPv6 literals like `"[2001:db8::1]:54322"` never prematurely terminate the array!
    let bytes = rest.as_bytes();
    let mut idx = arr_start + 1;
    let mut depth = 1usize;
    let mut in_str = false;
    let mut escaped = false;
    let mut arr_end_abs: Option<usize> = None;
    while idx < bytes.len() {
        let b = bytes[idx];
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
        } else {
            match b {
                b'"' => in_str = true,
                b'[' => depth += 1,
                b']' => {
                    depth -= 1;
                    if depth == 0 {
                        arr_end_abs = Some(idx);
                        break;
                    }
                }
                _ => {}
            }
        }
        idx += 1;
    }
    let Some(arr_end) = arr_end_abs else {
        return out;
    };

    // Extract each `{...}` candidate object cleanly (also quote-aware).
    let arr_bytes = &bytes[arr_start + 1..arr_end];
    let mut i = 0usize;
    while i < arr_bytes.len() {
        if arr_bytes[i] == b'{' {
            let obj_start = i;
            let mut obj_depth = 1usize;
            let mut obj_in_str = false;
            let mut obj_esc = false;
            i += 1;
            while i < arr_bytes.len() && obj_depth > 0 {
                let b = arr_bytes[i];
                if obj_in_str {
                    if obj_esc {
                        obj_esc = false;
                    } else if b == b'\\' {
                        obj_esc = true;
                    } else if b == b'"' {
                        obj_in_str = false;
                    }
                } else {
                    match b {
                        b'"' => obj_in_str = true,
                        b'{' => obj_depth += 1,
                        b'}' => obj_depth -= 1,
                        _ => {}
                    }
                }
                i += 1;
            }
            if obj_depth == 0 {
                if let Ok(obj) = std::str::from_utf8(&arr_bytes[obj_start..i]) {
                    if let (Some(kind), Some(addr_str)) =
                        (json_extract_str(obj, "kind"), json_extract_str(obj, "addr"))
                    {
                        if let Ok(addr) = addr_str.parse::<SocketAddr>() {
                            let priority =
                                json_extract_i64(obj, "priority").unwrap_or(100).max(0) as u32;
                            out.push(TunnelCandidate {
                                kind,
                                addr,
                                priority,
                            });
                        }
                    }
                }
            }
        } else {
            i += 1;
        }
    }
    out
}

/// Parses a JSON launch request from Dart/FFI and starts the P2P session.
pub fn start_p2p_session_from_json(raw_json: &str) -> String {
    let prepared_handle = json_extract_i64(raw_json, "preparedHandle").unwrap_or(0) as u64;
    let is_host = json_extract_bool(raw_json, "isHost").unwrap_or(false);
    let session_id = json_extract_i64(raw_json, "sessionId").unwrap_or(1) as u32;
    let session_token = json_extract_i64(raw_json, "sessionToken").unwrap_or(1) as u32;
    let punch_start_unix_ms = json_extract_i64(raw_json, "punchStartUnixMs").unwrap_or(0) as u64;
    let server_unix_ms = json_extract_i64(raw_json, "serverUnixMs").unwrap_or(0) as u64;
    let punch_delay_ms = json_extract_i64(raw_json, "punchDelayMs")
        .and_then(|v| if v >= 0 { Some(v as u64) } else { None });
    let host_target_port = json_extract_i64(raw_json, "hostTargetPort").unwrap_or(47990) as u16;
    let peer_nat_type = json_extract_str(raw_json, "peerNatType")
        .map(|s| nat_type_from_wire(&s))
        .unwrap_or(NatBehaviorType::Unknown);
    let peer_nat_delta = json_extract_i64(raw_json, "peerNatPortDelta").unwrap_or(0) as i16;
    let punch_phase = json_extract_i64(raw_json, "punchPhase").unwrap_or(0).clamp(0, 7) as u8;
    let allow_relay = json_extract_bool(raw_json, "allowRelay").unwrap_or(false);
    let reuse_warm_on_fail = json_extract_bool(raw_json, "reuseWarmOnFail").unwrap_or(false);

    let Some(punch_key_vec) = json_extract_str(raw_json, "punchKeyHex").and_then(|s| hex_to_bytes(&s))
    else {
        return "{\"ok\":false,\"error\":\"invalid_punch_key\"}".to_owned();
    };
    let Some(peer_x_vec) = json_extract_str(raw_json, "peerX25519PubHex").and_then(|s| hex_to_bytes(&s))
    else {
        return "{\"ok\":false,\"error\":\"invalid_peer_x25519_pub\"}".to_owned();
    };
    let Some(peer_ed_vec) =
        json_extract_str(raw_json, "peerEd25519PubHex").and_then(|s| hex_to_bytes(&s))
    else {
        return "{\"ok\":false,\"error\":\"invalid_peer_ed25519_pub\"}".to_owned();
    };

    if punch_key_vec.len() != 32 || peer_x_vec.len() != 32 || peer_ed_vec.len() != 32 {
        return "{\"ok\":false,\"error\":\"key_length_must_be_32\"}".to_owned();
    }

    let mut punch_key = [0u8; 32];
    let mut peer_x25519_pub = [0u8; 32];
    let mut peer_ed25519_pub = [0u8; 32];
    punch_key.copy_from_slice(&punch_key_vec);
    peer_x25519_pub.copy_from_slice(&peer_x_vec);
    peer_ed25519_pub.copy_from_slice(&peer_ed_vec);

    let cfg = P2pSessionLaunchConfig {
        prepared_handle,
        is_host,
        session_id,
        session_token,
        punch_key,
        punch_start_unix_ms,
        server_unix_ms,
        punch_delay_ms,
        peer_x25519_pub,
        peer_ed25519_pub,
        peer_nat_type,
        peer_nat_delta,
        punch_phase,
        peer_candidates: json_extract_candidates(raw_json),
        host_target_port,
        allow_relay,
        reuse_warm_on_fail,
    };

    match start_p2p_session(cfg) {
        Ok((session_handle, local_tunnel_port, relay_bridge_port)) => format!(
            "{{\"ok\":true,\"sessionHandle\":{},\"localTunnelPort\":{},\"relayBridgePort\":{}}}",
            session_handle, local_tunnel_port, relay_bridge_port
        ),
        Err(e) => format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn stun_binding_request_and_xor_mapped_ipv4_roundtrip() {
        let tx_id = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC];
        let req = build_stun_binding_request(&tx_id);
        assert_eq!(req.len(), 20);
        assert_eq!(&req[4..8], &STUN_MAGIC_COOKIE.to_be_bytes());
        assert_eq!(&req[8..20], &tx_id);

        // Synthesize RFC 5389 Binding Success Response with XOR-MAPPED-ADDRESS 203.0.113.42:54321
        let target_ip = Ipv4Addr::new(203, 0, 113, 42);
        let target_port: u16 = 54321;
        let xport = target_port ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
        let xip = u32::from(target_ip) ^ STUN_MAGIC_COOKIE;

        let mut resp = Vec::new();
        resp.extend_from_slice(&STUN_BINDING_SUCCESS.to_be_bytes());
        resp.extend_from_slice(&12u16.to_be_bytes()); // attr hdr(4) + val(8)
        resp.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
        resp.extend_from_slice(&tx_id);
        resp.extend_from_slice(&STUN_ATTR_XOR_MAPPED_ADDR.to_be_bytes());
        resp.extend_from_slice(&8u16.to_be_bytes());
        resp.push(0);
        resp.push(0x01); // IPv4
        resp.extend_from_slice(&xport.to_be_bytes());
        resp.extend_from_slice(&xip.to_be_bytes());

        let parsed = parse_stun_binding_response(&resp, &tx_id).expect("valid STUN response");
        assert_eq!(parsed, SocketAddr::new(IpAddr::V4(target_ip), target_port));

        // Mismatched transaction ID must be rejected
        let wrong_tx = [0u8; 12];
        assert!(parse_stun_binding_response(&resp, &wrong_tx).is_none());
    }

    #[test]
    fn end_to_end_udp_punch_noise_ik_aead_stream_roundtrip() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        rt.block_on(async {
            // Mock local H.264 host echoing bytes back over TCP loopback
            let mock_host = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mock_host_port = mock_host.local_addr().unwrap().port();
            tokio::spawn(async move {
                if let Ok((mut s, _)) = mock_host.accept().await {
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = s.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let _ = s.write_all(&buf[..n]).await;
                    }
                }
            });

            // Bind two local UDP sockets simulating Host & Client behind NAT
            let host_udp = bind_tuned_udp_v4(0).unwrap();
            let client_udp = bind_tuned_udp_v4(0).unwrap();
            let host_port = host_udp.local_addr().unwrap().port();
            let client_port = client_udp.local_addr().unwrap().port();

            let host_kp = LocalDeviceKeypair::generate();
            let client_kp = LocalDeviceKeypair::generate();
            let punch_key = [0xAB; 32];
            let now_ms = unix_now_ms();

            let host_cfg = P2pSessionLaunchConfig {
                prepared_handle: 0,
                is_host: true,
                session_id: 777,
                session_token: 888,
                punch_key,
                punch_start_unix_ms: now_ms + 30,
                server_unix_ms: now_ms,
                punch_delay_ms: Some(30),
                peer_x25519_pub: client_kp.x25519_public_bytes(),
                peer_ed25519_pub: client_kp.ed25519_public_bytes(),
                peer_nat_type: NatBehaviorType::PortRestrictedNat3,
                peer_nat_delta: 0,
                punch_phase: 0,
                peer_candidates: vec![TunnelCandidate {
                    kind: "stun".to_owned(),
                    addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), client_port),
                    priority: 700,
                }],
                host_target_port: mock_host_port,
                allow_relay: false,
                reuse_warm_on_fail: false,
            };
            let client_cfg = P2pSessionLaunchConfig {
                prepared_handle: 0,
                is_host: false,
                session_id: 777,
                session_token: 888,
                punch_key,
                punch_start_unix_ms: now_ms + 30,
                server_unix_ms: now_ms,
                punch_delay_ms: Some(30),
                peer_x25519_pub: host_kp.x25519_public_bytes(),
                peer_ed25519_pub: host_kp.ed25519_public_bytes(),
                peer_nat_type: NatBehaviorType::PortRestrictedNat3,
                peer_nat_delta: 0,
                punch_phase: 0,
                peer_candidates: vec![TunnelCandidate {
                    kind: "stun".to_owned(),
                    addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), host_port),
                    priority: 700,
                }],
                host_target_port: 0,
                allow_relay: false,
                reuse_warm_on_fail: false,
            };

            let (_sd_tx, sd_rx) = watch::channel(false);
            let (h_hit, c_hit) = tokio::join!(
                execute_p2p_waterfall(
                    host_udp,
                    None,
                    None,
                    NatBehaviorType::PortRestrictedNat3,
                    &host_cfg,
                    &sd_rx
                ),
                execute_p2p_waterfall(
                    client_udp,
                    None,
                    None,
                    NatBehaviorType::PortRestrictedNat3,
                    &client_cfg,
                    &sd_rx
                ),
            );

            let (mut h_tr, mut c_tr) = match (h_hit, c_hit) {
                (
                    PunchHit::Direct {
                        socket: hs,
                        peer_addr: hp,
                        ..
                    },
                    PunchHit::Direct {
                        socket: cs,
                        peer_addr: cp,
                        ..
                    },
                ) => (
                    ActiveTransport::Udp {
                        socket: hs,
                        peer_addr: hp,
                    },
                    ActiveTransport::Udp {
                        socket: cs,
                        peer_addr: cp,
                    },
                ),
                _ => panic!("expected direct UDP punch hit on both peers"),
            };

            let (h_res, c_res) = tokio::join!(
                run_noise_ik_handshake(&mut h_tr, &host_cfg, &host_kp),
                run_noise_ik_handshake(&mut c_tr, &client_cfg, &client_kp),
            );
            let (h_tx, h_rx, h_sid) = h_res.expect("host Noise_IK");
            let (c_tx, c_rx, c_sid) = c_res.expect("client Noise_IK");
            assert_eq!(h_sid, c_sid);

            // Pipe 64 KB through encrypted UDP tunnel -> mock_host -> back to client
            let client_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client_l_port = client_l.local_addr().unwrap().port();
            let (sh_tx, sh_rx1) = watch::channel(false);
            let sh_rx2 = sh_tx.subscribe();

            let host_tcp = TcpStream::connect(("127.0.0.1", mock_host_port)).await.unwrap();
            let dummy_status = Arc::new(Mutex::new(P2pSessionStatus {
                state: "connected".to_owned(),
                link_badge: 2,
                rtt_ms: 1.0,
                peer_addr: String::new(),
                local_tunnel_port: 0,
                relay_bridge_port: 0,
                need_relay: false,
                upgraded_to_p2p: false,
                error: String::new(),
            }));

            let h_task = tokio::spawn(run_encrypted_stream_bridge(
                h_tr,
                h_tx,
                h_rx,
                host_tcp,
                BridgeContext {
                    transport_sid: h_sid,
                    cfg: host_cfg,
                    upgrade_udp: None,
                    status_state: Arc::clone(&dummy_status),
                    link_badge_atomic: Arc::new(AtomicU8::new(2)),
                    rtt_us_atomic: Arc::new(AtomicU32::new(1000)),
                    upgraded_atomic: Arc::new(AtomicBool::new(false)),
                },
                sh_rx1,
            ));

            let c_accept = tokio::spawn(async move {
                let (s, _) = client_l.accept().await.unwrap();
                run_encrypted_stream_bridge(
                    c_tr,
                    c_tx,
                    c_rx,
                    s,
                    BridgeContext {
                        transport_sid: c_sid,
                        cfg: client_cfg,
                        upgrade_udp: None,
                        status_state: dummy_status,
                        link_badge_atomic: Arc::new(AtomicU8::new(2)),
                        rtt_us_atomic: Arc::new(AtomicU32::new(1000)),
                        upgraded_atomic: Arc::new(AtomicBool::new(false)),
                    },
                    sh_rx2,
                )
                .await;
            });

            let mut viewer = TcpStream::connect(("127.0.0.1", client_l_port)).await.unwrap();
            let payload: Vec<u8> = (0..65536u32).map(|i| (i % 251) as u8).collect();
            viewer.write_all(&payload).await.unwrap();
            let mut echoed = vec![0u8; payload.len()];
            viewer.read_exact(&mut echoed).await.unwrap();
            assert_eq!(echoed, payload);

            let _ = sh_tx.send(true);
            let _ = h_task.await;
            let _ = c_accept.await;
        });
    }

    #[test]
    fn json_extract_candidates_handles_ipv6_brackets_and_subsequent_stun() {
        let sample = r#"{"peerCandidates":[{"kind":"lan","addr":"10.104.43.58:54321","priority":1000},{"kind":"ipv6","addr":"[2001:db8::1]:54322","priority":900},{"kind":"stun","addr":"203.0.113.42:54321","priority":700}]}"#;
        let parsed = json_extract_candidates(sample);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].kind, "lan");
        assert_eq!(parsed[1].kind, "ipv6");
        assert_eq!(parsed[1].addr, "[2001:db8::1]:54322".parse::<SocketAddr>().unwrap());
        assert_eq!(parsed[2].kind, "stun");
        assert_eq!(parsed[2].addr, "203.0.113.42:54321".parse::<SocketAddr>().unwrap());
    }

    #[test]
    fn decrypt_tunnel_packet_rejects_oversized_datagram_without_panic() {
        let cipher = ZbAeadCipher::from_key32(CipherSuite::ChaCha20Poly1305, &[0x42; 32]).unwrap();
        let mut replay = AntiReplayTracker::new();
        let mut slot = Box::new(PacketSlot::default());
        let mut oversized = vec![0u8; 1500];
        oversized[4..8].copy_from_slice(&99u32.to_le_bytes());
        oversized[8..12].copy_from_slice(&1u32.to_le_bytes());
        let err = decrypt_tunnel_packet(&cipher, &mut replay, &mut slot, &oversized, 99)
            .expect_err("oversized packet must error safely instead of panicking");
        assert!(err.contains("oversized"));
    }

    #[test]
    fn is_usable_lan_ipv4_filters_fakeip_and_cgnat() {
        assert!(is_usable_lan_ipv4(Ipv4Addr::new(10, 104, 43, 58)));
        assert!(is_usable_lan_ipv4(Ipv4Addr::new(192, 168, 31, 19)));
        assert!(is_usable_lan_ipv4(Ipv4Addr::new(172, 20, 10, 2)));
        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(198, 18, 0, 1)));
        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(198, 19, 12, 34)));
        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(100, 64, 0, 1)));
        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(100, 100, 1, 1)));
        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(127, 0, 0, 1)));
        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(169, 254, 1, 2)));
    }

    #[test]
    fn probe_multi_stun_sync_collects_two_live_servers_past_dead_first() {
        fn build_mock_stun_resp(tx_id: &[u8; 12], mapped: SocketAddr) -> [u8; 32] {
            let mut resp = [0u8; 32];
            resp[0..2].copy_from_slice(&STUN_BINDING_SUCCESS.to_be_bytes());
            resp[2..4].copy_from_slice(&12u16.to_be_bytes());
            resp[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
            resp[8..20].copy_from_slice(tx_id);
            resp[20..22].copy_from_slice(&STUN_ATTR_XOR_MAPPED_ADDR.to_be_bytes());
            resp[22..24].copy_from_slice(&8u16.to_be_bytes());
            resp[25] = 0x01;
            let xport = mapped.port() ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
            resp[26..28].copy_from_slice(&xport.to_be_bytes());
            if let IpAddr::V4(v4) = mapped.ip() {
                let xip = u32::from(v4) ^ STUN_MAGIC_COOKIE;
                resp[28..32].copy_from_slice(&xip.to_be_bytes());
            }
            resp
        }

        let dead_sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let dead_addr = dead_sock.local_addr().unwrap();
        drop(dead_sock);

        let srv1 = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let srv1_addr = srv1.local_addr().unwrap();
        let srv2 = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let srv2_addr = srv2.local_addr().unwrap();
        srv1.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        srv2.set_read_timeout(Some(Duration::from_millis(500))).unwrap();

        let expected1: SocketAddr = "203.0.113.10:40001".parse().unwrap();
        let expected2: SocketAddr = "203.0.113.10:40001".parse().unwrap();

        let t1 = std::thread::spawn(move || {
            let mut b = [0u8; 64];
            if let Ok((n, src)) = srv1.recv_from(&mut b) {
                if n >= 20 {
                    let mut tx = [0u8; 12];
                    tx.copy_from_slice(&b[8..20]);
                    let resp = build_mock_stun_resp(&tx, expected1);
                    let _ = srv1.send_to(&resp, src);
                }
            }
        });
        let t2 = std::thread::spawn(move || {
            let mut b = [0u8; 64];
            if let Ok((n, src)) = srv2.recv_from(&mut b) {
                if n >= 20 {
                    let mut tx = [0u8; 12];
                    tx.copy_from_slice(&b[8..20]);
                    let resp = build_mock_stun_resp(&tx, expected2);
                    let _ = srv2.send_to(&resp, src);
                }
            }
        });

        let client = bind_tuned_udp_v4(0).unwrap();
        let results = probe_multi_stun_sync(
            &client,
            &[dead_addr, srv1_addr, srv2_addr],
            Duration::from_millis(600),
        );
        let _ = t1.join();
        let _ = t2.join();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0], expected1);
        assert_eq!(results[1], expected2);
    }

    #[test]
    fn is_clash_fakeip_detects_rfc2544_benchmark_range() {
        assert!(is_clash_fakeip(Ipv4Addr::new(198, 18, 0, 1)));
        assert!(is_clash_fakeip(Ipv4Addr::new(198, 18, 0, 55)));
        assert!(is_clash_fakeip(Ipv4Addr::new(198, 19, 255, 254)));
        assert!(!is_clash_fakeip(Ipv4Addr::new(198, 20, 0, 1)));
        assert!(!is_clash_fakeip(Ipv4Addr::new(111, 8, 4, 247)));
        assert!(!is_clash_fakeip(Ipv4Addr::new(10, 104, 43, 58)));
    }

    #[test]
    fn parse_dns_a_response_handles_cname_and_mixed_label_pointer() {
        let tx = [0xAB, 0xCD];
        let mut pkt = Vec::new();
        // Header: tx, flags=0x8180, qdcount=1, ancount=2, nscount=0, arcount=0
        pkt.extend_from_slice(&tx);
        pkt.extend_from_slice(&[0x81, 0x80, 0x00, 0x01, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00]);
        // Question: "stun.hitv.com" (offset 12)
        pkt.extend_from_slice(b"\x04stun\x04hitv\x03com\x00\x00\x01\x00\x01");
        let q_end = pkt.len();

        // Answer 1 (CNAME): pure pointer to 12 (0xC0 0x0C), type=5 (CNAME), rdata = "cdn" + ptr to 17 ("hitv.com")
        pkt.extend_from_slice(&[0xC0, 0x0C, 0x00, 0x05, 0x00, 0x01, 0x00, 0x00, 0x00, 0x3C]);
        pkt.extend_from_slice(&[0x00, 0x06, 0x03, b'c', b'd', b'n', 0xC0, 0x11]);

        // Answer 2 (A): mixed label ("cdn") + compression pointer (0xC0 0x11), type=1 (A), IP=111.8.4.247
        pkt.extend_from_slice(&[0x03, b'c', b'd', b'n', 0xC0, 0x11]);
        pkt.extend_from_slice(&[0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x3C, 0x00, 0x04]);
        pkt.extend_from_slice(&[111, 8, 4, 247]);

        let ip = parse_dns_a_response(&pkt, &tx, q_end).expect("must resolve A past CNAME + mixed ptr");
        assert_eq!(ip, Ipv4Addr::new(111, 8, 4, 247));
    }

    #[test]
    fn classify_stun_nat_detects_linear_stride_across_multi_core_cgnat() {
        let replies = vec![
            "223.160.188.37:36848".parse::<SocketAddr>().unwrap(),
            "223.160.188.37:58429".parse::<SocketAddr>().unwrap(),
            "223.160.188.37:36849".parse::<SocketAddr>().unwrap(),
        ];
        let (nat, delta) = classify_stun_nat(&replies, Some(Ipv4Addr::new(10, 104, 43, 58)), 53087);
        assert_eq!(nat, NatBehaviorType::SymmetricLinearDeltaNat4);
        assert_eq!(delta, 1);

        let cone = vec![
            "203.0.113.5:50000".parse::<SocketAddr>().unwrap(),
            "203.0.113.5:50000".parse::<SocketAddr>().unwrap(),
        ];
        assert_eq!(
            classify_stun_nat(&cone, Some(Ipv4Addr::new(192, 168, 1, 10)), 50000),
            (NatBehaviorType::PortRestrictedNat3, 0)
        );
    }

    #[test]
    fn build_asymmetric_target_ports_respects_budget_and_disjoint_phases() {
        let ports =
            build_asymmetric_target_ports(&[36848, 58429], 1, 0, MAX_SYMMETRIC_TARGET_PORTS);
        assert_eq!(ports.len(), MAX_SYMMETRIC_TARGET_PORTS);
        let uniq: HashSet<u16> = ports.iter().copied().collect();
        assert_eq!(uniq.len(), MAX_SYMMETRIC_TARGET_PORTS);
        // Must cover contiguous +1 predictions on BOTH STUN blocks
        assert!(uniq.contains(&36849));
        assert!(uniq.contains(&36860));
        assert!(uniq.contains(&58430));
        assert!(uniq.contains(&58440));

        // Random NAT4 phases 1..=7 must produce pairwise disjoint full-span sweeps even when
        // peer's STUN port changes randomly between rounds (zero-anchored coprime grid!)
        let phase_sets: Vec<HashSet<u16>> = (1..=7u8)
            .map(|ph| {
                let varying_stun = 10000u16.wrapping_add(u16::from(ph) * 4321);
                build_asymmetric_target_ports(&[varying_stun], 0, ph, 256)
                    .into_iter()
                    .collect()
            })
            .collect();
        for s in &phase_sets {
            assert_eq!(s.len(), 256);
        }
        for i in 0..phase_sets.len() {
            for j in (i + 1)..phase_sets.len() {
                assert!(phase_sets[i].is_disjoint(&phase_sets[j]));
            }
        }

        // Virtual host/TUN IPs & Teredo/6to4 IPv6 must be rejected
        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(172, 18, 0, 1)));
        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(172, 19, 0, 1)));
        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(192, 168, 56, 1)));
        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(192, 168, 137, 1)));
        assert!(!is_usable_global_ipv6("2001:0:5ef5:79fb::1".parse().unwrap()));
        assert!(!is_usable_global_ipv6("2002:c000:0201::1".parse().unwrap()));
        assert!(is_usable_global_ipv6("2409:8a55:1234::1".parse().unwrap()));
    }

    #[test]
    fn parse_private_lan_http_url_blocks_ssrf_port0_and_crlf() {
        let (hdr, addr, path) =
            parse_private_lan_http_url("http://192.168.1.1:5000/rootDesc.xml").unwrap();
        assert_eq!(hdr, "192.168.1.1:5000");
        assert_eq!(addr, "192.168.1.1:5000".parse::<SocketAddr>().unwrap());
        assert_eq!(path, "/rootDesc.xml");

        assert!(parse_private_lan_http_url("http://192.168.1.1:0/rootDesc.xml").is_none());
        assert!(parse_private_lan_http_url("http://192.168.1.1:5000/a\r\nEvil: 1").is_none());
        assert!(parse_private_lan_http_url("http://192.168.1.1:5000/a b").is_none());
        assert!(parse_private_lan_http_url("http://127.0.0.1:5000/rootDesc.xml").is_none());
        assert!(parse_private_lan_http_url("http://169.254.169.254/latest/meta-data").is_none());
        assert!(parse_private_lan_http_url("http://100.64.0.1:5000/rootDesc.xml").is_none());
        assert!(parse_private_lan_http_url("http://1.1.1.1:80/").is_none());
        assert!(parse_private_lan_http_url("http://evil.example/rootDesc.xml").is_none());
        assert!(has_invalid_http_token_bytes("urn:bad\"\r\n", true));
    }

    #[test]
    fn reuse_warm_on_fail_returns_cone_socket_with_same_local_port() {
        let reg = registry();
        let handle = reg.next_handle.fetch_add(1, Ordering::Relaxed);
        let std_sock = bind_tuned_udp_v4(0).unwrap();
        let orig_port = std_sock.local_addr().unwrap().port();
        reg.warm_sockets.lock().unwrap().insert(
            handle,
            WarmSocketEntry {
                v4_socket: std_sock,
                v6_socket: None,
                bind_v4_ip: None,
                nat_type: NatBehaviorType::PortRestrictedNat3,
                created_at: Instant::now(),
            },
        );

        let peer_kp = LocalDeviceKeypair::generate();
        let cfg = P2pSessionLaunchConfig {
            prepared_handle: handle,
            is_host: true,
            session_id: 909,
            session_token: 910,
            punch_key: [0x5A; 32],
            punch_start_unix_ms: 0,
            server_unix_ms: 0,
            punch_delay_ms: Some(0),
            peer_x25519_pub: peer_kp.x25519_public_bytes(),
            peer_ed25519_pub: peer_kp.ed25519_public_bytes(),
            peer_nat_type: NatBehaviorType::SymmetricRandomNat4,
            peer_nat_delta: 0,
            punch_phase: 1,
            peer_candidates: Vec::new(),
            host_target_port: 47990,
            allow_relay: false,
            reuse_warm_on_fail: true,
        };
        let (sid, _, _) = start_p2p_session(cfg).unwrap();
        // Immediately stop punching session; warm Cone socket must return under same handle
        stop_p2p_session(sid);
        let mut returned_port = None;
        for _ in 0..40 {
            if let Some(entry) = reg.warm_sockets.lock().unwrap().remove(&handle) {
                returned_port = Some(entry.v4_socket.local_addr().unwrap().port());
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(returned_port, Some(orig_port));
    }
}
