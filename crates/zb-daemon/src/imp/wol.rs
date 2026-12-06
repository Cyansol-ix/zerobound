//! Wake-on-LAN (WOL) 102-byte AMD Magic Packet builder, strict MAC validator, 3-packet UDP
//! broadcast burst sender, and daemon control-plane WOL target registry.

use crate::contract::DaemonError;
use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::RwLock;
use std::time::Duration;
use thiserror::Error;
use zb_proto::DeviceId;

/// Standard AMD Magic Packet wire length (`6B 0xFF` sync stream + `16 * 6B MAC` = `102 B`).
pub const WOL_MAGIC_PACKET_BYTES: usize = 102;
/// Mandatory burst packet count for reliable LAN wake-up (`3` consecutive magic packets).
pub const WOL_BURST_COUNT: usize = 3;
/// Default Wake-on-LAN UDP discard port (`9`).
pub const WOL_DEFAULT_PORT: u16 = 9;
/// Default interval between consecutive WOL magic packets in a 3-packet burst (`20 ms`).
pub const WOL_DEFAULT_BURST_INTERVAL_MS: u64 = 20;

/// Errors produced by MAC validation or Wake-on-LAN transmission.
#[derive(Debug, Error)]
pub enum WolError {
    #[error("invalid MAC address format: {0}")]
    InvalidFormat(String),
    #[error("all-zero MAC address 00:00:00:00:00:00 is forbidden for WOL")]
    ZeroMac,
    #[error("broadcast MAC address FF:FF:FF:FF:FF:FF is forbidden for WOL")]
    BroadcastMac,
    #[error("multicast MAC address (LSB of first octet == 1) is forbidden for WOL")]
    MulticastMac,
    #[error("unknown registered WOL target device")]
    TargetNotFound,
    #[error("WOL UDP I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl From<WolError> for DaemonError {
    fn from(value: WolError) -> Self {
        match value {
            WolError::Io(io_err) => DaemonError::Io(io_err),
            other => DaemonError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                other.to_string(),
            )),
        }
    }
}

/// Validated unicast IEEE 802 MAC address (non-zero, non-broadcast, non-multicast).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MacAddress(pub [u8; 6]);

impl MacAddress {
    /// Validates raw 6-byte MAC address, rejecting all-zero, broadcast, and multicast addresses.
    pub fn from_bytes(bytes: [u8; 6]) -> Result<Self, WolError> {
        validate_mac_bytes(bytes)?;
        Ok(Self(bytes))
    }

    /// Parses and validates `AA:BB:CC:DD:EE:FF` or `AA-BB-CC-DD-EE-FF` (case-insensitive).
    pub fn parse(input: &str) -> Result<Self, WolError> {
        parse_mac_address(input)
    }

    #[inline]
    pub const fn as_bytes(&self) -> [u8; 6] {
        self.0
    }
}

impl fmt::Display for MacAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
            self.0[0], self.0[1], self.0[2], self.0[3], self.0[4], self.0[5]
        )
    }
}

/// Validates a raw 6-byte MAC address for WOL safety.
///
/// Rejects:
/// - All-zero `00:00:00:00:00:00`
/// - Broadcast `FF:FF:FF:FF:FF:FF`
/// - Multicast MAC (first octet bit 0 set: `(mac[0] & 0x01) != 0`)
#[inline]
pub fn validate_mac_bytes(mac: [u8; 6]) -> Result<(), WolError> {
    if mac == [0u8; 6] {
        return Err(WolError::ZeroMac);
    }
    if mac == [0xFFu8; 6] {
        return Err(WolError::BroadcastMac);
    }
    if (mac[0] & 0x01) != 0 {
        return Err(WolError::MulticastMac);
    }
    Ok(())
}

#[inline]
fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parses a standard MAC address string (`AA:BB:CC:DD:EE:FF` or `AA-BB-CC-DD-EE-FF`) and enforces
/// strict unicast validation (rejecting zero, broadcast, and multicast addresses).
pub fn parse_mac_address(input: &str) -> Result<MacAddress, WolError> {
    let trimmed = input.trim();
    let raw = trimmed.as_bytes();
    if raw.len() != 17 {
        return Err(WolError::InvalidFormat(trimmed.to_string()));
    }

    let sep = raw[2];
    if sep != b':' && sep != b'-' {
        return Err(WolError::InvalidFormat(trimmed.to_string()));
    }

    let mut bytes = [0u8; 6];
    for (idx, slot) in bytes.iter_mut().enumerate() {
        let base = idx * 3;
        if idx > 0 && raw[base - 1] != sep {
            return Err(WolError::InvalidFormat(trimmed.to_string()));
        }
        let hi = decode_hex_nibble(raw[base])
            .ok_or_else(|| WolError::InvalidFormat(trimmed.to_string()))?;
        let lo = decode_hex_nibble(raw[base + 1])
            .ok_or_else(|| WolError::InvalidFormat(trimmed.to_string()))?;
        *slot = (hi << 4) | lo;
    }

    MacAddress::from_bytes(bytes)
}

/// Constructs the exact 102-byte AMD Magic Packet (`[0xFF; 6]` + `16 * mac[6]`) on the stack with
/// zero dynamic heap allocations.
pub fn build_wol_magic_packet(mac: [u8; 6]) -> Result<[u8; WOL_MAGIC_PACKET_BYTES], WolError> {
    validate_mac_bytes(mac)?;
    let mut pkt = [0u8; WOL_MAGIC_PACKET_BYTES];
    pkt[0..6].fill(0xFF);
    for rep in 0..16 {
        let start = 6 + rep * 6;
        pkt[start..start + 6].copy_from_slice(&mac);
    }
    Ok(pkt)
}

/// Default WOL broadcast destination (`255.255.255.255:9`).
#[inline]
pub const fn default_wol_broadcast_addr() -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), WOL_DEFAULT_PORT)
}

/// Report returned after transmitting a 3-packet Wake-on-LAN magic burst.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WolBurstReport {
    pub mac: MacAddress,
    pub target: SocketAddr,
    pub packets_sent: usize,
    pub bytes_per_packet: usize,
    pub total_bytes: usize,
}

/// Sends **3 consecutive** standard 102-byte AMD Wake-on-LAN magic packets to `target_broadcast`
/// (defaulting to `255.255.255.255:9` when `None`), enabling `SO_BROADCAST` for IPv4 sockets and
/// spacing packets by `interval`.
pub fn send_wol_magic_burst(
    mac: [u8; 6],
    target_broadcast: Option<SocketAddr>,
    interval: Duration,
) -> Result<WolBurstReport, WolError> {
    let validated = MacAddress::from_bytes(mac)?;
    let packet = build_wol_magic_packet(validated.0)?;
    let target = target_broadcast.unwrap_or_else(default_wol_broadcast_addr);

    let bind_addr = match target {
        SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
    };

    let socket = UdpSocket::bind(bind_addr)?;
    if target.is_ipv4() {
        socket.set_broadcast(true)?;
    }

    let mut total_bytes = 0usize;
    for i in 0..WOL_BURST_COUNT {
        let sent = socket.send_to(&packet, target)?;
        if sent != WOL_MAGIC_PACKET_BYTES {
            return Err(WolError::Io(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                format!("short WOL send: expected {WOL_MAGIC_PACKET_BYTES} bytes, sent {sent}"),
            )));
        }
        total_bytes += sent;
        if i + 1 < WOL_BURST_COUNT && !interval.is_zero() {
            std::thread::sleep(interval);
        }
    }

    Ok(WolBurstReport {
        mac: validated,
        target,
        packets_sent: WOL_BURST_COUNT,
        bytes_per_packet: WOL_MAGIC_PACKET_BYTES,
        total_bytes,
    })
}

/// Registered offline peer entry stored in `zb-daemon`'s control-plane WOL registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WolTargetEntry {
    pub device_id: DeviceId,
    pub mac: MacAddress,
    pub broadcast_addr: SocketAddr,
}

/// Control-plane registry mapping saved `DeviceId` entries to validated WOL MAC & broadcast targets.
#[derive(Default)]
pub struct WolTargetRegistry {
    targets: RwLock<HashMap<DeviceId, WolTargetEntry>>,
}

impl WolTargetRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers or updates a validated WOL target for `device_id`.
    pub fn register(
        &self,
        device_id: DeviceId,
        mac: [u8; 6],
        broadcast_addr: Option<SocketAddr>,
    ) -> Result<WolTargetEntry, WolError> {
        let validated = MacAddress::from_bytes(mac)?;
        let entry = WolTargetEntry {
            device_id,
            mac: validated,
            broadcast_addr: broadcast_addr.unwrap_or_else(default_wol_broadcast_addr),
        };
        if let Ok(mut guard) = self.targets.write() {
            guard.insert(device_id, entry);
        }
        Ok(entry)
    }

    /// Looks up a registered WOL target by `device_id`.
    pub fn get(&self, device_id: &DeviceId) -> Option<WolTargetEntry> {
        self.targets
            .read()
            .ok()
            .and_then(|guard| guard.get(device_id).copied())
    }

    /// Removes a registered WOL target.
    pub fn remove(&self, device_id: &DeviceId) -> Option<WolTargetEntry> {
        self.targets
            .write()
            .ok()
            .and_then(|mut guard| guard.remove(device_id))
    }

    /// Triggers a 3-packet WOL magic burst for a registered `device_id`.
    pub fn trigger_for_device(
        &self,
        device_id: &DeviceId,
        interval: Duration,
    ) -> Result<WolBurstReport, WolError> {
        let entry = self.get(device_id).ok_or(WolError::TargetNotFound)?;
        send_wol_magic_burst(entry.mac.0, Some(entry.broadcast_addr), interval)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_parser_accepts_colon_and_dash_and_rejects_illegal_addresses() {
        let m1 = parse_mac_address("aa:bb:cc:dd:ee:ff").unwrap();
        let m2 = parse_mac_address("AA-BB-CC-DD-EE-FF").unwrap();
        assert_eq!(m1, m2);
        assert_eq!(m1.0, [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);

        assert!(matches!(
            parse_mac_address("00:00:00:00:00:00"),
            Err(WolError::ZeroMac)
        ));
        assert!(matches!(
            parse_mac_address("FF:FF:FF:FF:FF:FF"),
            Err(WolError::BroadcastMac)
        ));
        // Multicast bit (LSB of first octet = 1)
        assert!(matches!(
            parse_mac_address("01:00:5E:00:00:01"),
            Err(WolError::MulticastMac)
        ));
        assert!(matches!(
            parse_mac_address("33-33-00-00-00-01"),
            Err(WolError::MulticastMac)
        ));
        // Mixed separator or bad length
        assert!(matches!(
            parse_mac_address("AA:BB-CC:DD:EE:FF"),
            Err(WolError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_mac_address("AA:BB:CC:DD:EE"),
            Err(WolError::InvalidFormat(_))
        ));
    }

    #[test]
    fn magic_packet_layout_and_loopback_3_burst_delivery() {
        let mac = [0x02, 0x1A, 0x2B, 0x3C, 0x4D, 0x5E];
        let pkt = build_wol_magic_packet(mac).unwrap();
        assert_eq!(pkt.len(), 102);
        assert_eq!(&pkt[0..6], &[0xFF; 6]);
        for rep in 0..16 {
            let off = 6 + rep * 6;
            assert_eq!(&pkt[off..off + 6], &mac);
        }

        let rx = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let rx_addr = rx.local_addr().unwrap();

        let report = send_wol_magic_burst(mac, Some(rx_addr), Duration::from_millis(1)).unwrap();
        assert_eq!(report.packets_sent, 3);
        assert_eq!(report.bytes_per_packet, 102);
        assert_eq!(report.total_bytes, 306);

        let mut buf = [0u8; 256];
        for _ in 0..3 {
            let (n, _) = rx.recv_from(&mut buf).unwrap();
            assert_eq!(n, 102);
            assert_eq!(&buf[..102], &pkt);
        }
    }
}
