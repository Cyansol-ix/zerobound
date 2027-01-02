use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use rand::RngCore;
use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use tokio::net::UdpSocket;
use zb_proto::{
    DISCOVERY_UDP_PORT, DeviceId, MDNS_SERVICE_TYPE,
};

use crate::contract::{
    CandidateKind, DiscoveryService, LocalEndpointProfile, MDNS_FALLBACK_BROADCAST_DELAY_MS,
    NatBehaviorType, NetCandidate, NetError,
};

pub const MDNS_MULTICAST_V4: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
pub const MDNS_UDP_PORT: u16 = 5353;

pub const DISCOVER_MAGIC: [u8; 4] = *b"ZBDP";
pub const DISCOVER_VERSION: u8 = 1;
pub const DISCOVER_MSG_REQ: u8 = 1;
pub const DISCOVER_MSG_RESP: u8 = 2;
pub const DISCOVER_REQ_MIN_BYTES: usize = 256;
pub const DISCOVER_RESP_BYTES: usize = 128;

pub const MDNS_MAX_TXT_RECORD_BYTES: usize = 450;
pub const WOL_MAGIC_PACKET_BYTES: usize = 102;
pub const WOL_BURST_COUNT: usize = 3;

pub const CODEC_MASK_H264: u8 = 0x01;
pub const CODEC_MASK_HEVC: u8 = 0x02;
pub const CODEC_MASK_AV1: u8 = 0x04;

const DNS_TYPE_A: u16 = 1;
const DNS_TYPE_PTR: u16 = 12;
const DNS_TYPE_TXT: u16 = 16;
const DNS_TYPE_AAAA: u16 = 28;
const DNS_TYPE_SRV: u16 = 33;
const DNS_CLASS_IN: u16 = 1;
const DNS_CLASS_IN_FLUSH: u16 = 0x8001;
const DNS_FLAG_RESPONSE_AA: u16 = 0x8400;
const DNS_MAX_COMPRESSION_HOPS: usize = 16;

// ============================================================================
// Interface Classification & Virtual/Tunnel Filter
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterfaceKind {
    WiredHighSpeed,
    WiredStandard,
    WifiHighBand,
    Wifi24G,
    VirtualOrTunnel,
}

/// Static interface penalty in microseconds per §2.4 of the transport spec.
#[inline]
pub const fn interface_penalty_us(kind: InterfaceKind) -> u32 {
    match kind {
        InterfaceKind::WiredHighSpeed => 0,
        InterfaceKind::WiredStandard => 200,
        InterfaceKind::WifiHighBand => 800,
        InterfaceKind::Wifi24G => 4_000,
        InterfaceKind::VirtualOrTunnel => 50_000,
    }
}

/// Returns `true` if `iface_name` identifies a virtual, container, VPN/tunnel,
/// or Apple AWDL/LLW interface that must be excluded from LAN discovery & routing.
pub fn is_excluded_virtual_interface(iface_name: &str) -> bool {
    let lower = iface_name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return true;
    }

    if lower == "lo" || lower == "lo0" || lower.starts_with("loopback") {
        return true;
    }

    const EXCLUDED_SUBSTRINGS: &[&str] = &[
        "docker",
        "veth",
        "vmnet",
        "utun",
        "vethernet",
        "vboxnet",
        "virtualbox",
        "wintun",
        "wireguard",
        "tailscale",
        "zerotier",
        "hyper-v",
    ];
    if EXCLUDED_SUBSTRINGS.iter().any(|kw| lower.contains(kw)) {
        return true;
    }

    const EXCLUDED_PREFIXES: &[&str] = &[
        "tap-",
        "tap",
        "tun",
        "bridge",
        "ipsec",
        "vnic",
        "feth",
        "llw",
        "awdl",
        "ppp",
        "wg",
        "rmnet",
    ];
    EXCLUDED_PREFIXES.iter().any(|pfx| lower.starts_with(pfx))
}

// ============================================================================
// Pure-Rust Castagnoli CRC32C (0x82F63B78)
// ============================================================================

const CRC32C_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0x82F6_3B78;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// Computes IEEE/Castagnoli CRC32C with zero heap allocation.
pub fn crc32c(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        let idx = ((crc ^ (b as u32)) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32C_TABLE[idx];
    }
    !crc
}

// ============================================================================
// Shared Discovery Metadata Types
// ============================================================================

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsTag {
    Unknown = 0,
    Windows = 1,
    MacOs = 2,
    Android = 3,
    Linux = 4,
    Ios = 5,
}

impl OsTag {
    pub const fn as_txt_str(self) -> &'static str {
        match self {
            Self::Unknown => "unk",
            Self::Windows => "win",
            Self::MacOs => "mac",
            Self::Android => "and",
            Self::Linux => "lin",
            Self::Ios => "ios",
        }
    }

    pub const fn canonical_label(self) -> &'static str {
        match self {
            Self::Unknown => "Unknown",
            Self::Windows => "Windows",
            Self::MacOs => "macOS",
            Self::Android => "Android",
            Self::Linux => "Linux",
            Self::Ios => "iOS",
        }
    }

    pub fn from_txt_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "unk" | "unknown" => Some(Self::Unknown),
            "win" | "windows" | "win32" | "win64" => Some(Self::Windows),
            "mac" | "macos" | "darwin" | "osx" => Some(Self::MacOs),
            "and" | "android" | "harmony" | "harmonyos" => Some(Self::Android),
            "lin" | "linux" => Some(Self::Linux),
            "ios" | "iphone" | "ipad" | "ipados" => Some(Self::Ios),
            _ => None,
        }
    }

    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Unknown),
            1 => Some(Self::Windows),
            2 => Some(Self::MacOs),
            3 => Some(Self::Android),
            4 => Some(Self::Linux),
            5 => Some(Self::Ios),
            _ => None,
        }
    }
}

pub fn format_codec_mask(mask: u8) -> String {
    let mut parts = Vec::with_capacity(3);
    if (mask & CODEC_MASK_H264) != 0 {
        parts.push("H264");
    }
    if (mask & CODEC_MASK_HEVC) != 0 {
        parts.push("HEVC");
    }
    if (mask & CODEC_MASK_AV1) != 0 {
        parts.push("AV1");
    }
    if parts.is_empty() {
        "NONE".to_string()
    } else {
        parts.join("|")
    }
}

pub fn parse_codec_mask(s: &str) -> u8 {
    let trimmed = s.trim();
    if let Some(hex) = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X")) {
        return u8::from_str_radix(hex, 16).unwrap_or(0);
    }
    let mut mask = 0u8;
    for tok in trimmed.split('|') {
        match tok.trim().to_ascii_uppercase().as_str() {
            "H264" | "AVC" => mask |= CODEC_MASK_H264,
            "HEVC" | "H265" => mask |= CODEC_MASK_HEVC,
            "AV1" => mask |= CODEC_MASK_AV1,
            _ => {}
        }
    }
    mask
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

fn decode_hex_exact<const N: usize>(s: &str) -> Option<[u8; N]> {
    let bytes = s.as_bytes();
    if bytes.len() < N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

#[inline]
const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

// ============================================================================
// Pure-Rust mDNS (`_zerobound._udp.local.`) DNS-SD PTR/SRV/TXT Codec
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdnsServiceRecord {
    pub instance_name: String,
    pub host_name: String,
    pub device_id: DeviceId,
    pub fingerprint8: [u8; 8],
    pub os_tag: OsTag,
    pub codec_mask: u8,
    pub media_port: u16,
    pub device_name: String,
    pub protocol_ver: u8,
    pub ipv4_addrs: Vec<Ipv4Addr>,
    pub ipv6_addrs: Vec<Ipv6Addr>,
}

fn write_dns_name(name: &str, out: &mut [u8], pos: &mut usize) -> Result<(), NetError> {
    let trimmed = name.trim_end_matches('.');
    for label in trimmed.split('.') {
        if label.is_empty() {
            continue;
        }
        let lb = label.as_bytes();
        if lb.len() > 63 {
            return Err(NetError::Signaling(format!(
                "DNS label exceeds 63 bytes: {}",
                label
            )));
        }
        if *pos + 1 + lb.len() > out.len() {
            return Err(NetError::Signaling("mDNS encode buffer too small".into()));
        }
        out[*pos] = lb.len() as u8;
        *pos += 1;
        out[*pos..*pos + lb.len()].copy_from_slice(lb);
        *pos += lb.len();
    }
    if *pos >= out.len() {
        return Err(NetError::Signaling("mDNS encode buffer too small".into()));
    }
    out[*pos] = 0;
    *pos += 1;
    Ok(())
}

fn read_dns_name(packet: &[u8], start_offset: usize) -> Result<(String, usize), NetError> {
    let mut name = String::new();
    let mut offset = start_offset;
    let mut jumped = false;
    let mut next_after_name = start_offset;
    let mut hops = 0usize;

    loop {
        if offset >= packet.len() {
            return Err(NetError::Signaling("truncated DNS name".into()));
        }
        let len = packet[offset];
        if len == 0 {
            if !jumped {
                next_after_name = offset + 1;
            }
            break;
        }
        if (len & 0xC0) == 0xC0 {
            if offset + 1 >= packet.len() {
                return Err(NetError::Signaling("truncated DNS compression pointer".into()));
            }
            let ptr = (((len & 0x3F) as usize) << 8) | (packet[offset + 1] as usize);
            if ptr >= packet.len() {
                return Err(NetError::Signaling("invalid DNS compression pointer".into()));
            }
            if !jumped {
                next_after_name = offset + 2;
                jumped = true;
            }
            offset = ptr;
            hops += 1;
            if hops > DNS_MAX_COMPRESSION_HOPS {
                return Err(NetError::Signaling("DNS compression pointer loop".into()));
            }
            continue;
        }
        if (len & 0xC0) != 0 {
            return Err(NetError::Signaling("unsupported DNS label bits".into()));
        }
        let label_len = len as usize;
        offset += 1;
        if offset + label_len > packet.len() {
            return Err(NetError::Signaling("truncated DNS label".into()));
        }
        let label = std::str::from_utf8(&packet[offset..offset + label_len])
            .map_err(|_| NetError::Signaling("non-UTF8 DNS label".into()))?;
        if !name.is_empty() {
            name.push('.');
        }
        name.push_str(label);
        offset += label_len;
    }

    if !name.is_empty() {
        name.push('.');
    }
    Ok((name, next_after_name))
}

fn write_u16_be(out: &mut [u8], pos: &mut usize, val: u16) -> Result<(), NetError> {
    if *pos + 2 > out.len() {
        return Err(NetError::Signaling("mDNS encode buffer too small".into()));
    }
    out[*pos..*pos + 2].copy_from_slice(&val.to_be_bytes());
    *pos += 2;
    Ok(())
}

fn write_u32_be(out: &mut [u8], pos: &mut usize, val: u32) -> Result<(), NetError> {
    if *pos + 4 > out.len() {
        return Err(NetError::Signaling("mDNS encode buffer too small".into()));
    }
    out[*pos..*pos + 4].copy_from_slice(&val.to_be_bytes());
    *pos += 4;
    Ok(())
}

/// Encodes an RFC 6762 mDNS PTR query for `service_type` (e.g. `_zerobound._udp.local.`).
pub fn encode_mdns_ptr_query(service_type: &str, out: &mut [u8]) -> Result<usize, NetError> {
    if out.len() < 12 {
        return Err(NetError::Signaling("mDNS query buffer too small".into()));
    }
    out[..12].fill(0);
    // QDCOUNT = 1
    out[4..6].copy_from_slice(&1u16.to_be_bytes());
    let mut pos = 12;
    write_dns_name(service_type, out, &mut pos)?;
    write_u16_be(out, &mut pos, DNS_TYPE_PTR)?;
    write_u16_be(out, &mut pos, DNS_CLASS_IN)?;
    Ok(pos)
}

/// Decodes an mDNS query packet and returns the first queried PTR service name, if any.
pub fn decode_mdns_query(packet: &[u8]) -> Result<Option<String>, NetError> {
    if packet.len() < 12 {
        return Err(NetError::Signaling("mDNS packet shorter than 12B header".into()));
    }
    let flags = u16::from_be_bytes([packet[2], packet[3]]);
    if (flags & 0x8000) != 0 {
        return Ok(None); // Response, not query
    }
    let qdcount = u16::from_be_bytes([packet[4], packet[5]]);
    let mut pos = 12usize;
    for _ in 0..qdcount {
        let (qname, next_pos) = read_dns_name(packet, pos)?;
        if next_pos + 4 > packet.len() {
            return Err(NetError::Signaling("truncated mDNS question".into()));
        }
        let qtype = u16::from_be_bytes([packet[next_pos], packet[next_pos + 1]]);
        pos = next_pos + 4;
        if qtype == DNS_TYPE_PTR {
            return Ok(Some(qname));
        }
    }
    Ok(None)
}

fn push_txt_kv(buf: &mut [u8], pos: &mut usize, key: &str, val: &str) -> Result<(), NetError> {
    let entry_len = key.len() + 1 + val.len();
    if entry_len > 255 {
        return Err(NetError::Signaling("mDNS TXT entry exceeds 255 bytes".into()));
    }
    if *pos + 1 + entry_len > buf.len() || *pos + 1 + entry_len > MDNS_MAX_TXT_RECORD_BYTES {
        return Err(NetError::Signaling(
            "mDNS TXT record exceeds 450-byte limit".into(),
        ));
    }
    buf[*pos] = entry_len as u8;
    *pos += 1;
    buf[*pos..*pos + key.len()].copy_from_slice(key.as_bytes());
    *pos += key.len();
    buf[*pos] = b'=';
    *pos += 1;
    buf[*pos..*pos + val.len()].copy_from_slice(val.as_bytes());
    *pos += val.len();
    Ok(())
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Encodes an mDNS DNS-SD response containing PTR, SRV, TXT, and A/AAAA records.
pub fn encode_mdns_response(
    record: &MdnsServiceRecord,
    ttl_secs: u32,
    out: &mut [u8],
) -> Result<usize, NetError> {
    if out.len() < 12 {
        return Err(NetError::Signaling("mDNS response buffer too small".into()));
    }
    out[..12].fill(0);
    // Flags: QR=1, AA=1
    out[2..4].copy_from_slice(&DNS_FLAG_RESPONSE_AA.to_be_bytes());
    // Answers: PTR + SRV + TXT = 3
    out[6..8].copy_from_slice(&3u16.to_be_bytes());
    // Additional: A + AAAA records
    let arcount = (record.ipv4_addrs.len() + record.ipv6_addrs.len()) as u16;
    out[10..12].copy_from_slice(&arcount.to_be_bytes());

    let mut pos = 12usize;

    // 1. PTR record: _zerobound._udp.local. -> <instance_name>
    write_dns_name(MDNS_SERVICE_TYPE, out, &mut pos)?;
    write_u16_be(out, &mut pos, DNS_TYPE_PTR)?;
    write_u16_be(out, &mut pos, DNS_CLASS_IN)?;
    write_u32_be(out, &mut pos, ttl_secs)?;
    let ptr_rdlen_pos = pos;
    write_u16_be(out, &mut pos, 0)?;
    let ptr_start = pos;
    write_dns_name(&record.instance_name, out, &mut pos)?;
    let ptr_rdlen = (pos - ptr_start) as u16;
    out[ptr_rdlen_pos..ptr_rdlen_pos + 2].copy_from_slice(&ptr_rdlen.to_be_bytes());

    // 2. SRV record: <instance_name> -> (prio=0, weight=0, port=media_port, target=host_name)
    write_dns_name(&record.instance_name, out, &mut pos)?;
    write_u16_be(out, &mut pos, DNS_TYPE_SRV)?;
    write_u16_be(out, &mut pos, DNS_CLASS_IN_FLUSH)?;
    write_u32_be(out, &mut pos, ttl_secs)?;
    let srv_rdlen_pos = pos;
    write_u16_be(out, &mut pos, 0)?;
    let srv_start = pos;
    write_u16_be(out, &mut pos, 0)?; // priority
    write_u16_be(out, &mut pos, 0)?; // weight
    write_u16_be(out, &mut pos, record.media_port)?;
    write_dns_name(&record.host_name, out, &mut pos)?;
    let srv_rdlen = (pos - srv_start) as u16;
    out[srv_rdlen_pos..srv_rdlen_pos + 2].copy_from_slice(&srv_rdlen.to_be_bytes());

    // 3. TXT record: ver, id, fp (8B hex), os, codecs (H264|HEVC|AV1), port, name
    let mut txt_buf = [0u8; MDNS_MAX_TXT_RECORD_BYTES];
    let mut txt_len = 0usize;
    let ver_str = record.protocol_ver.to_string();
    let id_hex = encode_hex_lower(&record.device_id.0);
    let fp_hex = encode_hex_lower(&record.fingerprint8);
    let codecs_str = format_codec_mask(record.codec_mask);
    let port_str = record.media_port.to_string();
    let clean_name = truncate_utf8(&record.device_name, 48);

    push_txt_kv(&mut txt_buf, &mut txt_len, "ver", &ver_str)?;
    push_txt_kv(&mut txt_buf, &mut txt_len, "id", &id_hex)?;
    push_txt_kv(&mut txt_buf, &mut txt_len, "fp", &fp_hex)?;
    push_txt_kv(&mut txt_buf, &mut txt_len, "os", record.os_tag.as_txt_str())?;
    push_txt_kv(&mut txt_buf, &mut txt_len, "codecs", &codecs_str)?;
    push_txt_kv(&mut txt_buf, &mut txt_len, "port", &port_str)?;
    push_txt_kv(&mut txt_buf, &mut txt_len, "name", clean_name)?;

    write_dns_name(&record.instance_name, out, &mut pos)?;
    write_u16_be(out, &mut pos, DNS_TYPE_TXT)?;
    write_u16_be(out, &mut pos, DNS_CLASS_IN_FLUSH)?;
    write_u32_be(out, &mut pos, ttl_secs)?;
    write_u16_be(out, &mut pos, txt_len as u16)?;
    if pos + txt_len > out.len() {
        return Err(NetError::Signaling("mDNS encode buffer too small".into()));
    }
    out[pos..pos + txt_len].copy_from_slice(&txt_buf[..txt_len]);
    pos += txt_len;

    // 4. Additional A records
    for ip4 in &record.ipv4_addrs {
        write_dns_name(&record.host_name, out, &mut pos)?;
        write_u16_be(out, &mut pos, DNS_TYPE_A)?;
        write_u16_be(out, &mut pos, DNS_CLASS_IN_FLUSH)?;
        write_u32_be(out, &mut pos, ttl_secs)?;
        write_u16_be(out, &mut pos, 4)?;
        if pos + 4 > out.len() {
            return Err(NetError::Signaling("mDNS encode buffer too small".into()));
        }
        out[pos..pos + 4].copy_from_slice(&ip4.octets());
        pos += 4;
    }

    // 5. Additional AAAA records
    for ip6 in &record.ipv6_addrs {
        write_dns_name(&record.host_name, out, &mut pos)?;
        write_u16_be(out, &mut pos, DNS_TYPE_AAAA)?;
        write_u16_be(out, &mut pos, DNS_CLASS_IN_FLUSH)?;
        write_u32_be(out, &mut pos, ttl_secs)?;
        write_u16_be(out, &mut pos, 16)?;
        if pos + 16 > out.len() {
            return Err(NetError::Signaling("mDNS encode buffer too small".into()));
        }
        out[pos..pos + 16].copy_from_slice(&ip6.octets());
        pos += 16;
    }

    Ok(pos)
}

/// Decodes an mDNS DNS-SD response into `MdnsServiceRecord`, safely ignoring non-ZeroBound packets.
pub fn decode_mdns_response(packet: &[u8]) -> Result<Option<MdnsServiceRecord>, NetError> {
    if packet.len() < 12 {
        return Err(NetError::Signaling("mDNS response shorter than 12B".into()));
    }
    let flags = u16::from_be_bytes([packet[2], packet[3]]);
    if (flags & 0x8000) == 0 {
        return Ok(None); // Query, not response
    }
    let qdcount = u16::from_be_bytes([packet[4], packet[5]]) as usize;
    let ancount = u16::from_be_bytes([packet[6], packet[7]]) as usize;
    let nscount = u16::from_be_bytes([packet[8], packet[9]]) as usize;
    let arcount = u16::from_be_bytes([packet[10], packet[11]]) as usize;

    let mut pos = 12usize;
    for _ in 0..qdcount {
        let (_, next_pos) = read_dns_name(packet, pos)?;
        if next_pos + 4 > packet.len() {
            return Err(NetError::Signaling("truncated mDNS question section".into()));
        }
        pos = next_pos + 4;
    }

    let total_rr = ancount + nscount + arcount;
    let mut instance_name: Option<String> = None;
    let mut host_name: Option<String> = None;
    let mut srv_port: Option<u16> = None;
    let mut txt_port: Option<u16> = None;
    let mut device_id: Option<DeviceId> = None;
    let mut fingerprint8: Option<[u8; 8]> = None;
    let mut os_tag: Option<OsTag> = None;
    let mut codec_mask: u8 = 0;
    let mut device_name = String::new();
    let mut protocol_ver: u8 = 1;
    let mut ipv4_addrs = Vec::new();
    let mut ipv6_addrs = Vec::new();

    for _ in 0..total_rr {
        let (rr_name, after_name) = read_dns_name(packet, pos)?;
        if after_name + 10 > packet.len() {
            return Err(NetError::Signaling("truncated mDNS RR header".into()));
        }
        let rtype = u16::from_be_bytes([packet[after_name], packet[after_name + 1]]);
        let rdlen = u16::from_be_bytes([packet[after_name + 8], packet[after_name + 9]]) as usize;
        let rdata_start = after_name + 10;
        let rdata_end = rdata_start + rdlen;
        if rdata_end > packet.len() {
            return Err(NetError::Signaling("truncated mDNS RDATA".into()));
        }

        match rtype {
            DNS_TYPE_PTR if rr_name.eq_ignore_ascii_case(MDNS_SERVICE_TYPE) => {
                let (target, _) = read_dns_name(packet, rdata_start)?;
                instance_name = Some(target);
            }
            DNS_TYPE_SRV if rdlen >= 6 => {
                let port = u16::from_be_bytes([packet[rdata_start + 4], packet[rdata_start + 5]]);
                let (target, _) = read_dns_name(packet, rdata_start + 6)?;
                if instance_name.is_none() {
                    instance_name = Some(rr_name);
                }
                srv_port = Some(port);
                host_name = Some(target);
            }
            DNS_TYPE_TXT => {
                let mut tpos = rdata_start;
                while tpos < rdata_end {
                    let slen = packet[tpos] as usize;
                    tpos += 1;
                    if tpos + slen > rdata_end {
                        return Err(NetError::Signaling("truncated mDNS TXT string".into()));
                    }
                    if let Ok(kv) = std::str::from_utf8(&packet[tpos..tpos + slen]) {
                        if let Some((k, v)) = kv.split_once('=') {
                            match k {
                                "ver" => {
                                    if let Ok(vnum) = v.parse::<u8>() {
                                        protocol_ver = vnum;
                                    }
                                }
                                "id" => {
                                    if let Some(id_bytes) = decode_hex_exact::<16>(v) {
                                        device_id = Some(DeviceId(id_bytes));
                                    }
                                }
                                "fp" => {
                                    if let Some(fp_bytes) = decode_hex_exact::<8>(v) {
                                        fingerprint8 = Some(fp_bytes);
                                    }
                                }
                                "os" => {
                                    os_tag = OsTag::from_txt_str(v);
                                }
                                "codecs" | "caps" => {
                                    codec_mask |= parse_codec_mask(v);
                                }
                                "port" => {
                                    if let Ok(p) = v.parse::<u16>() {
                                        txt_port = Some(p);
                                    }
                                }
                                "name" => {
                                    device_name = v.to_string();
                                }
                                _ => {}
                            }
                        }
                    }
                    tpos += slen;
                }
            }
            DNS_TYPE_A if rdlen == 4 => {
                ipv4_addrs.push(Ipv4Addr::new(
                    packet[rdata_start],
                    packet[rdata_start + 1],
                    packet[rdata_start + 2],
                    packet[rdata_start + 3],
                ));
            }
            DNS_TYPE_AAAA if rdlen == 16 => {
                let mut octets = [0u8; 16];
                octets.copy_from_slice(&packet[rdata_start..rdata_end]);
                ipv6_addrs.push(Ipv6Addr::from(octets));
            }
            _ => {}
        }

        pos = rdata_end;
    }

    let (Some(inst), Some(dev_id), Some(fp8)) = (instance_name, device_id, fingerprint8) else {
        return Ok(None);
    };
    let media_port = srv_port.or(txt_port).unwrap_or(zb_proto::DEFAULT_MEDIA_UDP_PORT);
    let host = host_name.unwrap_or_else(|| "zerobound.local.".to_string());

    Ok(Some(MdnsServiceRecord {
        instance_name: inst,
        host_name: host,
        device_id: dev_id,
        fingerprint8: fp8,
        os_tag: os_tag.unwrap_or(OsTag::Unknown),
        codec_mask,
        media_port,
        device_name,
        protocol_ver,
        ipv4_addrs,
        ipv6_addrs,
    }))
}

// ============================================================================
// UDP 47988 Broadcast Probe/Response Codec & Anti-Reflection Protection
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanDiscoverRequest {
    pub os_tag: OsTag,
    pub caps_flags: u8,
    pub nonce: [u8; 16],
    pub client_device_id: DeviceId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanDiscoverResponse {
    pub os_tag: OsTag,
    pub caps_flags: u8,
    pub service_port: u16,
    pub nonce: [u8; 16],
    pub device_id: DeviceId,
    pub pubkey_fingerprint16: [u8; 16],
    pub device_name: String,
}

/// Encodes a 256-byte `DISCOVER_REQ` packet (128B payload + 128B mandatory zero padding).
/// The 256B request vs 128B response enforces a strict 0.5x anti-amplification ratio.
pub fn encode_discover_request(req: &LanDiscoverRequest, out: &mut [u8; DISCOVER_REQ_MIN_BYTES]) -> usize {
    out.fill(0);
    out[0..4].copy_from_slice(&DISCOVER_MAGIC);
    out[4] = DISCOVER_VERSION;
    out[5] = DISCOVER_MSG_REQ;
    out[6] = req.os_tag as u8;
    out[7] = req.caps_flags;
    // ServicePort (0), NameLen (0), Reserved (0) remain 0
    out[12..28].copy_from_slice(&req.nonce);
    out[28..44].copy_from_slice(&req.client_device_id.0);
    // Bytes 44..124 are zero in request; CRC32C covers 0..124
    let checksum = crc32c(&out[0..124]);
    out[124..128].copy_from_slice(&checksum.to_le_bytes());
    // Bytes 128..256 remain zero padding for anti-reflection amplification guard
    DISCOVER_REQ_MIN_BYTES
}

/// Decodes and validates a `DISCOVER_REQ` datagram, rejecting packets shorter than
/// `DISCOVER_REQ_MIN_BYTES` (256 B) or with non-zero anti-reflection padding or invalid CRC32C.
pub fn decode_discover_request(buf: &[u8]) -> Result<LanDiscoverRequest, NetError> {
    if buf.len() < DISCOVER_REQ_MIN_BYTES {
        return Err(NetError::Signaling(format!(
            "anti-reflection rejection: discover request {}B < {}B minimum",
            buf.len(),
            DISCOVER_REQ_MIN_BYTES
        )));
    }
    if buf[0..4] != DISCOVER_MAGIC {
        return Err(NetError::Signaling("invalid ZBDP discovery magic".into()));
    }
    if buf[4] != DISCOVER_VERSION {
        return Err(NetError::Signaling(format!(
            "unsupported ZBDP version: {}",
            buf[4]
        )));
    }
    if buf[5] != DISCOVER_MSG_REQ {
        return Err(NetError::Signaling("expected DISCOVER_REQ msg_type".into()));
    }
    let expected_crc = u32::from_le_bytes([buf[124], buf[125], buf[126], buf[127]]);
    let actual_crc = crc32c(&buf[0..124]);
    if expected_crc != actual_crc {
        return Err(NetError::Signaling("ZBDP request CRC32C mismatch".into()));
    }
    // Anti-reflection padding bytes [128..256] must be zeroed.
    if buf[128..DISCOVER_REQ_MIN_BYTES].iter().any(|&b| b != 0) {
        return Err(NetError::Signaling(
            "anti-reflection rejection: non-zero request padding".into(),
        ));
    }

    let os_tag = OsTag::from_u8(buf[6]).unwrap_or(OsTag::Unknown);
    let caps_flags = buf[7];
    let mut nonce = [0u8; 16];
    nonce.copy_from_slice(&buf[12..28]);
    let mut dev_id = [0u8; 16];
    dev_id.copy_from_slice(&buf[28..44]);

    Ok(LanDiscoverRequest {
        os_tag,
        caps_flags,
        nonce,
        client_device_id: DeviceId(dev_id),
    })
}

/// Encodes a fixed 128-byte `DISCOVER_RESP` packet echoing the caller's `nonce`.
pub fn encode_discover_response(resp: &LanDiscoverResponse, out: &mut [u8; DISCOVER_RESP_BYTES]) -> usize {
    out.fill(0);
    out[0..4].copy_from_slice(&DISCOVER_MAGIC);
    out[4] = DISCOVER_VERSION;
    out[5] = DISCOVER_MSG_RESP;
    out[6] = resp.os_tag as u8;
    out[7] = resp.caps_flags;
    out[8..10].copy_from_slice(&resp.service_port.to_le_bytes());

    let name_slice = truncate_utf8(&resp.device_name, 64);
    out[10] = name_slice.len() as u8;
    out[11] = 0;

    out[12..28].copy_from_slice(&resp.nonce);
    out[28..44].copy_from_slice(&resp.device_id.0);
    out[44..60].copy_from_slice(&resp.pubkey_fingerprint16);
    out[60..60 + name_slice.len()].copy_from_slice(name_slice.as_bytes());

    let checksum = crc32c(&out[0..124]);
    out[124..128].copy_from_slice(&checksum.to_le_bytes());
    DISCOVER_RESP_BYTES
}

/// Decodes and validates a 128-byte `DISCOVER_RESP` packet and optionally checks the echoed nonce.
pub fn decode_discover_response(
    buf: &[u8],
    expected_nonce: Option<&[u8; 16]>,
) -> Result<LanDiscoverResponse, NetError> {
    if buf.len() < DISCOVER_RESP_BYTES {
        return Err(NetError::Signaling(format!(
            "discover response too short: {}B < {}B",
            buf.len(),
            DISCOVER_RESP_BYTES
        )));
    }
    if buf[0..4] != DISCOVER_MAGIC {
        return Err(NetError::Signaling("invalid ZBDP response magic".into()));
    }
    if buf[4] != DISCOVER_VERSION {
        return Err(NetError::Signaling(format!(
            "unsupported ZBDP version: {}",
            buf[4]
        )));
    }
    if buf[5] != DISCOVER_MSG_RESP {
        return Err(NetError::Signaling("expected DISCOVER_RESP msg_type".into()));
    }
    let expected_crc = u32::from_le_bytes([buf[124], buf[125], buf[126], buf[127]]);
    let actual_crc = crc32c(&buf[0..124]);
    if expected_crc != actual_crc {
        return Err(NetError::Signaling("ZBDP response CRC32C mismatch".into()));
    }

    let mut nonce = [0u8; 16];
    nonce.copy_from_slice(&buf[12..28]);
    if let Some(exp) = expected_nonce {
        if &nonce != exp {
            return Err(NetError::Signaling("ZBDP response nonce mismatch".into()));
        }
    }

    let os_tag = OsTag::from_u8(buf[6]).unwrap_or(OsTag::Unknown);
    let caps_flags = buf[7];
    let service_port = u16::from_le_bytes([buf[8], buf[9]]);
    let name_len = (buf[10] as usize).min(64);
    let mut dev_id = [0u8; 16];
    dev_id.copy_from_slice(&buf[28..44]);
    let mut fp16 = [0u8; 16];
    fp16.copy_from_slice(&buf[44..60]);
    let device_name = std::str::from_utf8(&buf[60..60 + name_len])
        .unwrap_or("")
        .to_string();

    Ok(LanDiscoverResponse {
        os_tag,
        caps_flags,
        service_port,
        nonce,
        device_id: DeviceId(dev_id),
        pubkey_fingerprint16: fp16,
        device_name,
    })
}

// ============================================================================
// Dual-Layer Token Bucket Rate Limiter (5 req/s per IP, 50 req/s global)
// ============================================================================

#[derive(Debug, Clone)]
struct TokenBucket {
    tokens: f64,
    capacity: f64,
    refill_per_sec: f64,
    last_refill: Instant,
}

impl TokenBucket {
    fn new(capacity: f64, refill_per_sec: f64, now: Instant) -> Self {
        Self {
            tokens: capacity,
            capacity,
            refill_per_sec,
            last_refill: now,
        }
    }

    fn try_consume(&mut self, now: Instant) -> bool {
        let dt = now.saturating_duration_since(self.last_refill).as_secs_f64();
        self.tokens = (self.tokens + dt * self.refill_per_sec).min(self.capacity);
        self.last_refill = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

#[derive(Debug)]
pub struct DiscoveryRateLimiter {
    global: TokenBucket,
    per_ip: HashMap<IpAddr, TokenBucket>,
}

impl DiscoveryRateLimiter {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            global: TokenBucket::new(50.0, 50.0, now),
            per_ip: HashMap::new(),
        }
    }

    pub fn allow(&mut self, src_ip: IpAddr, now: Instant) -> bool {
        if !self.global.try_consume(now) {
            return false;
        }
        // Bound map cardinality against spoofed-source memory growth.
        if self.per_ip.len() >= 1024 && !self.per_ip.contains_key(&src_ip) {
            self.per_ip
                .retain(|_, b| now.saturating_duration_since(b.last_refill) < Duration::from_secs(10));
        }
        let bucket = self
            .per_ip
            .entry(src_ip)
            .or_insert_with(|| TokenBucket::new(10.0, 5.0, now));
        bucket.try_consume(now)
    }
}

impl Default for DiscoveryRateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// Wake-on-LAN (102-Byte Magic Packet)
// ============================================================================

/// Builds the IEEE/AMD 102-byte Wake-on-LAN magic packet: `6 x 0xFF` + `16 x MAC`.
pub fn build_wol_magic_packet(mac: [u8; 6]) -> [u8; WOL_MAGIC_PACKET_BYTES] {
    let mut pkt = [0u8; WOL_MAGIC_PACKET_BYTES];
    pkt[0..6].fill(0xFF);
    for i in 0..16 {
        let offset = 6 + i * 6;
        pkt[offset..offset + 6].copy_from_slice(&mac);
    }
    pkt
}

// ============================================================================
// LanDiscoveryEngine (`DiscoveryService` Implementation)
// ============================================================================

#[derive(Debug, Clone)]
pub struct LanDiscoveryEngine {
    mdns_target: SocketAddr,
    broadcast_target: SocketAddr,
    fallback_delay_ms: u64,
    local_device_id: DeviceId,
    local_os_tag: OsTag,
    local_caps_flags: u8,
}

impl LanDiscoveryEngine {
    pub fn new(local_device_id: DeviceId, local_os_tag: OsTag, local_caps_flags: u8) -> Self {
        Self {
            mdns_target: SocketAddr::new(IpAddr::V4(MDNS_MULTICAST_V4), MDNS_UDP_PORT),
            broadcast_target: SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), DISCOVERY_UDP_PORT),
            fallback_delay_ms: MDNS_FALLBACK_BROADCAST_DELAY_MS,
            local_device_id,
            local_os_tag,
            local_caps_flags,
        }
    }

    pub fn with_endpoints(
        local_device_id: DeviceId,
        local_os_tag: OsTag,
        local_caps_flags: u8,
        mdns_target: SocketAddr,
        broadcast_target: SocketAddr,
        fallback_delay_ms: u64,
    ) -> Self {
        Self {
            mdns_target,
            broadcast_target,
            fallback_delay_ms,
            local_device_id,
            local_os_tag,
            local_caps_flags,
        }
    }

    /// Processes an incoming UDP `47988` datagram on the Host passive responder side.
    /// Enforces anti-reflection length validation (>= 256B) and dual-layer rate limiting.
    pub fn handle_discover_request(
        datagram: &[u8],
        src_ip: IpAddr,
        rate_limiter: &mut DiscoveryRateLimiter,
        host_profile: &LanDiscoverResponse,
    ) -> Option<[u8; DISCOVER_RESP_BYTES]> {
        if !rate_limiter.allow(src_ip, Instant::now()) {
            return None;
        }
        let req = decode_discover_request(datagram).ok()?;
        let mut resp = host_profile.clone();
        resp.nonce = req.nonce;
        let mut out = [0u8; DISCOVER_RESP_BYTES];
        encode_discover_response(&resp, &mut out);
        Some(out)
    }

    /// Runs mDNS + UDP `47988` fallback discovery and retains peer OS platform metadata
    /// (`os_tag`, `device_name`, `codec_mask`) alongside `LocalEndpointProfile`.
    pub async fn scan_lan_detailed(
        &self,
        timeout_ms: u64,
    ) -> Result<Vec<DiscoveredPeerMetadata>, NetError> {
        let total_dur = Duration::from_millis(timeout_ms.max(10));
        let deadline = tokio::time::Instant::now() + total_dur;

        let sock = bind_ephemeral_udp(self.mdns_target.is_ipv6(), true)?;

        // Phase 1: Send pure-Rust mDNS PTR query for `_zerobound._udp.local.`
        let mut query_buf = [0u8; 128];
        let query_len = encode_mdns_ptr_query(MDNS_SERVICE_TYPE, &mut query_buf)?;
        if let Err(err) = sock.send_to(&query_buf[..query_len], self.mdns_target).await {
            tracing::debug!(error = %err, target = %self.mdns_target, "mDNS PTR send failed");
        }

        // Prepare UDP 47988 fallback broadcast request with random 16B nonce.
        let mut nonce = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut nonce);
        let req = LanDiscoverRequest {
            os_tag: self.local_os_tag,
            caps_flags: self.local_caps_flags,
            nonce,
            client_device_id: self.local_device_id,
        };
        let mut req_buf = [0u8; DISCOVER_REQ_MIN_BYTES];
        encode_discover_request(&req, &mut req_buf);

        let fallback_delay = Duration::from_millis(self.fallback_delay_ms.min(timeout_ms / 2));
        let fallback_at = tokio::time::Instant::now() + fallback_delay;
        let mut fallback_sent = false;
        let mut saw_mdns_response = false;

        let mut discovered: HashMap<DeviceId, DiscoveredPeerMetadata> = HashMap::new();
        let mut rx_buf = [0u8; 1500];

        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }

            if !fallback_sent && !saw_mdns_response && now >= fallback_at {
                fallback_sent = true;
                if let Err(err) = sock.send_to(&req_buf, self.broadcast_target).await {
                    tracing::debug!(
                        error = %err,
                        target = %self.broadcast_target,
                        "UDP 47988 fallback probe send failed"
                    );
                }
            }

            let next_wake = if !fallback_sent && !saw_mdns_response {
                fallback_at.min(deadline)
            } else {
                deadline
            };

            match tokio::time::timeout_at(next_wake, sock.recv_from(&mut rx_buf)).await {
                Ok(Ok((n, src))) => {
                    let pkt = &rx_buf[..n];
                    if n >= 4 && pkt[0..4] == DISCOVER_MAGIC {
                        if let Ok(resp) = decode_discover_response(pkt, Some(&nonce)) {
                            discovered
                                .entry(resp.device_id)
                                .or_insert_with(|| DiscoveredPeerMetadata {
                                    profile: profile_from_discover_resp(&resp, src),
                                    os_tag: resp.os_tag,
                                    device_name: resp.device_name.clone(),
                                    codec_mask: resp.caps_flags,
                                });
                        }
                    } else if let Ok(Some(mdns_rec)) = decode_mdns_response(pkt) {
                        saw_mdns_response = true;
                        discovered
                            .entry(mdns_rec.device_id)
                            .or_insert_with(|| DiscoveredPeerMetadata {
                                profile: profile_from_mdns(&mdns_rec, src),
                                os_tag: mdns_rec.os_tag,
                                device_name: mdns_rec.device_name.clone(),
                                codec_mask: mdns_rec.codec_mask,
                            });
                    }
                }
                Ok(Err(err)) => {
                    tracing::debug!(error = %err, "LAN discovery recv error");
                }
                Err(_) => {
                    // Timeout reached for either fallback trigger or overall scan deadline.
                }
            }
        }

        Ok(discovered.into_values().collect())
    }
}

/// Extended LAN discovery result preserving peer OS platform and friendly device name
/// without altering the locked `LocalEndpointProfile` contract struct.
#[derive(Debug, Clone)]
pub struct DiscoveredPeerMetadata {
    pub profile: LocalEndpointProfile,
    pub os_tag: OsTag,
    pub device_name: String,
    pub codec_mask: u8,
}

fn profile_from_mdns(rec: &MdnsServiceRecord, src_addr: SocketAddr) -> LocalEndpointProfile {
    let mut ed25519_prefix = [0u8; 32];
    ed25519_prefix[..8].copy_from_slice(&rec.fingerprint8);

    let mut candidates = Vec::new();
    let mut cid = 1u32;
    for ip4 in &rec.ipv4_addrs {
        candidates.push(NetCandidate {
            candidate_id: cid,
            kind: CandidateKind::HostLan,
            addr: SocketAddr::new(IpAddr::V4(*ip4), rec.media_port),
            priority: 1000u32.saturating_sub(cid),
        });
        cid += 1;
    }
    for ip6 in &rec.ipv6_addrs {
        candidates.push(NetCandidate {
            candidate_id: cid,
            kind: CandidateKind::HostLan,
            addr: SocketAddr::new(IpAddr::V6(*ip6), rec.media_port),
            priority: 900u32.saturating_sub(cid),
        });
        cid += 1;
    }
    if candidates.is_empty() {
        candidates.push(NetCandidate {
            candidate_id: 1,
            kind: CandidateKind::HostLan,
            addr: SocketAddr::new(src_addr.ip(), rec.media_port),
            priority: 1000,
        });
    }

    LocalEndpointProfile {
        device_id: rec.device_id,
        device_code: None,
        ed25519_public: ed25519_prefix,
        nat_type: NatBehaviorType::Unknown,
        nat_port_delta: 0,
        candidates,
    }
}

fn profile_from_discover_resp(
    resp: &LanDiscoverResponse,
    src_addr: SocketAddr,
) -> LocalEndpointProfile {
    let mut ed25519_prefix = [0u8; 32];
    ed25519_prefix[..16].copy_from_slice(&resp.pubkey_fingerprint16);

    LocalEndpointProfile {
        device_id: resp.device_id,
        device_code: None,
        ed25519_public: ed25519_prefix,
        nat_type: NatBehaviorType::Unknown,
        nat_port_delta: 0,
        candidates: vec![NetCandidate {
            candidate_id: 1,
            kind: CandidateKind::HostLan,
            addr: SocketAddr::new(src_addr.ip(), resp.service_port),
            priority: 950,
        }],
    }
}

fn bind_ephemeral_udp(is_ipv6: bool, enable_broadcast: bool) -> Result<UdpSocket, NetError> {
    let domain = if is_ipv6 { Domain::IPV6 } else { Domain::IPV4 };
    let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    if enable_broadcast && !is_ipv6 {
        sock.set_broadcast(true)?;
    }
    let bind_addr = if is_ipv6 {
        SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
    } else {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
    };
    sock.bind(&SockAddr::from(bind_addr))?;
    sock.set_nonblocking(true)?;
    let std_sock: std::net::UdpSocket = sock.into();
    Ok(UdpSocket::from_std(std_sock)?)
}

#[async_trait]
impl DiscoveryService for LanDiscoveryEngine {
    async fn scan_lan(&self, timeout_ms: u64) -> Result<Vec<LocalEndpointProfile>, NetError> {
        let detailed = self.scan_lan_detailed(timeout_ms).await?;
        Ok(detailed.into_iter().map(|item| item.profile).collect())
    }

    fn send_wol(&self, mac: [u8; 6], broadcast_addr: SocketAddr) -> Result<(), NetError> {
        let domain = if broadcast_addr.is_ipv6() {
            Domain::IPV6
        } else {
            Domain::IPV4
        };
        let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
        if broadcast_addr.is_ipv4() {
            sock.set_broadcast(true)?;
        }
        let bind_addr = if broadcast_addr.is_ipv6() {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
        } else {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
        };
        sock.bind(&SockAddr::from(bind_addr))?;

        let magic_packet = build_wol_magic_packet(mac);
        let target = SockAddr::from(broadcast_addr);
        for _ in 0..WOL_BURST_COUNT {
            sock.send_to(&magic_packet, &target)?;
        }
        Ok(())
    }
}
