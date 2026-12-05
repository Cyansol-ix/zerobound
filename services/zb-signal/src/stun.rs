use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use socket2::{Domain, Protocol, Socket, Type};
use thiserror::Error;
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tracing::{debug, trace, warn};

pub const DEFAULT_STUN_PORT_A: u16 = 3478;
pub const DEFAULT_STUN_PORT_B: u16 = 3479;

pub const STUN_HEADER_LEN: usize = 20;
pub const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
pub const STUN_MAGIC_COOKIE_BYTES: [u8; 4] = STUN_MAGIC_COOKIE.to_be_bytes();

pub const MSG_BINDING_REQUEST: u16 = 0x0001;
pub const MSG_BINDING_RESPONSE: u16 = 0x0101;
pub const MSG_BINDING_ERROR: u16 = 0x0111;

pub const ATTR_CHANGE_REQUEST: u16 = 0x0003;
pub const ATTR_ERROR_CODE: u16 = 0x0009;
pub const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
pub const ATTR_RESPONSE_ORIGIN: u16 = 0x802B;
pub const ATTR_OTHER_ADDRESS: u16 = 0x802C;

pub const CHANGE_IP_FLAG: u32 = 0x0000_0004;
pub const CHANGE_PORT_FLAG: u32 = 0x0000_0002;

const FAMILY_IPV4: u8 = 0x01;
const FAMILY_IPV6: u8 = 0x02;
const SOCKET_BUF_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum StunError {
    #[error("packet too short ({0} bytes)")]
    TooShort(usize),
    #[error("invalid STUN header bits or magic cookie")]
    InvalidHeader,
    #[error("STUN message length mismatch (header={declared}, actual={actual})")]
    LengthMismatch { declared: usize, actual: usize },
    #[error("unsupported STUN message type: {0:#06x}")]
    UnsupportedMessageType(u16),
    #[error("malformed STUN attribute {attr_type:#06x}")]
    MalformedAttribute { attr_type: u16 },
    #[error("output buffer too small (need {needed}, got {actual})")]
    BufferTooSmall { needed: usize, actual: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StunBindingRequest {
    pub transaction_id: [u8; 12],
    pub change_ip: bool,
    pub change_port: bool,
}

/// Parsed STUN Binding Response (used by wire codec unit & E2E tests).
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StunBindingResponse {
    pub transaction_id: [u8; 12],
    pub xor_mapped_address: Option<SocketAddr>,
    pub response_origin: Option<SocketAddr>,
    pub other_address: Option<SocketAddr>,
}

/// Parses an RFC 5389 / RFC 5780 STUN Binding Request without heap allocations.
pub fn parse_binding_request(buf: &[u8]) -> Result<StunBindingRequest, StunError> {
    if buf.len() < STUN_HEADER_LEN {
        return Err(StunError::TooShort(buf.len()));
    }
    // Top 2 bits of STUN message type MUST be 00.
    if (buf[0] & 0xC0) != 0 {
        return Err(StunError::InvalidHeader);
    }
    let msg_type = u16::from_be_bytes([buf[0], buf[1]]);
    let msg_len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
    if !msg_len.is_multiple_of(4) {
        return Err(StunError::InvalidHeader);
    }
    if buf[4..8] != STUN_MAGIC_COOKIE_BYTES {
        return Err(StunError::InvalidHeader);
    }
    let actual_payload = buf.len() - STUN_HEADER_LEN;
    if actual_payload < msg_len {
        return Err(StunError::LengthMismatch {
            declared: msg_len,
            actual: actual_payload,
        });
    }
    if msg_type != MSG_BINDING_REQUEST {
        return Err(StunError::UnsupportedMessageType(msg_type));
    }

    let mut transaction_id = [0u8; 12];
    transaction_id.copy_from_slice(&buf[8..20]);

    let mut change_ip = false;
    let mut change_port = false;

    let mut offset = STUN_HEADER_LEN;
    let end = STUN_HEADER_LEN + msg_len;
    while offset < end {
        if end - offset < 4 {
            return Err(StunError::MalformedAttribute { attr_type: 0 });
        }
        let attr_type = u16::from_be_bytes([buf[offset], buf[offset + 1]]);
        let attr_len = u16::from_be_bytes([buf[offset + 2], buf[offset + 3]]) as usize;
        offset += 4;
        if end - offset < attr_len {
            return Err(StunError::MalformedAttribute { attr_type });
        }
        let val = &buf[offset..offset + attr_len];
        if attr_type == ATTR_CHANGE_REQUEST {
            if attr_len != 4 {
                return Err(StunError::MalformedAttribute { attr_type });
            }
            let flags = u32::from_be_bytes([val[0], val[1], val[2], val[3]]);
            change_ip = (flags & CHANGE_IP_FLAG) != 0;
            change_port = (flags & CHANGE_PORT_FLAG) != 0;
        }
        let padded = (attr_len + 3) & !3;
        if end - offset < padded {
            return Err(StunError::MalformedAttribute { attr_type });
        }
        offset += padded;
    }

    Ok(StunBindingRequest {
        transaction_id,
        change_ip,
        change_port,
    })
}

/// Encodes an RFC 5389 / RFC 5780 STUN Binding Request (with optional `CHANGE-REQUEST`).
/// Shared with integration tests for live dual-port RFC 5780 verification.
#[allow(dead_code)]
pub fn encode_binding_request(
    transaction_id: &[u8; 12],
    change_ip: bool,
    change_port: bool,
    out: &mut [u8],
) -> Result<usize, StunError> {
    let include_change = change_ip || change_port;
    let attr_len = if include_change { 8 } else { 0 };
    let total = STUN_HEADER_LEN + attr_len;
    if out.len() < total {
        return Err(StunError::BufferTooSmall {
            needed: total,
            actual: out.len(),
        });
    }

    out[0..2].copy_from_slice(&MSG_BINDING_REQUEST.to_be_bytes());
    out[2..4].copy_from_slice(&(attr_len as u16).to_be_bytes());
    out[4..8].copy_from_slice(&STUN_MAGIC_COOKIE_BYTES);
    out[8..20].copy_from_slice(transaction_id);

    if include_change {
        let mut flags = 0u32;
        if change_ip {
            flags |= CHANGE_IP_FLAG;
        }
        if change_port {
            flags |= CHANGE_PORT_FLAG;
        }
        out[20..22].copy_from_slice(&ATTR_CHANGE_REQUEST.to_be_bytes());
        out[22..24].copy_from_slice(&4u16.to_be_bytes());
        out[24..28].copy_from_slice(&flags.to_be_bytes());
    }

    Ok(total)
}

/// Encodes an RFC 5389 / RFC 5780 STUN Binding Success Response with
/// `XOR-MAPPED-ADDRESS` (`0x0020`), `RESPONSE-ORIGIN` (`0x802B`), and `OTHER-ADDRESS` (`0x802C`)
/// directly into `out` with zero heap allocations.
pub fn encode_binding_response(
    transaction_id: &[u8; 12],
    mapped_addr: SocketAddr,
    response_origin: SocketAddr,
    other_address: Option<SocketAddr>,
    out: &mut [u8],
) -> Result<usize, StunError> {
    let mut cursor = STUN_HEADER_LEN;
    if out.len() < STUN_HEADER_LEN {
        return Err(StunError::BufferTooSmall {
            needed: STUN_HEADER_LEN,
            actual: out.len(),
        });
    }

    cursor = write_xor_mapped_addr(out, cursor, transaction_id, mapped_addr)?;
    cursor = write_plain_addr_attr(out, cursor, ATTR_RESPONSE_ORIGIN, response_origin)?;
    if let Some(other) = other_address {
        cursor = write_plain_addr_attr(out, cursor, ATTR_OTHER_ADDRESS, other)?;
    }

    let payload_len = (cursor - STUN_HEADER_LEN) as u16;
    out[0..2].copy_from_slice(&MSG_BINDING_RESPONSE.to_be_bytes());
    out[2..4].copy_from_slice(&payload_len.to_be_bytes());
    out[4..8].copy_from_slice(&STUN_MAGIC_COOKIE_BYTES);
    out[8..20].copy_from_slice(transaction_id);

    Ok(cursor)
}

/// Encodes an RFC 5389 Binding Error Response (e.g., 420 Unknown/Unsupported Change-IP).
pub fn encode_binding_error(
    transaction_id: &[u8; 12],
    error_code: u16,
    reason: &str,
    out: &mut [u8],
) -> Result<usize, StunError> {
    let reason_bytes = reason.as_bytes();
    let val_len = 4 + reason_bytes.len();
    let padded_val_len = (val_len + 3) & !3;
    let attr_total = 4 + padded_val_len;
    let total = STUN_HEADER_LEN + attr_total;
    if out.len() < total {
        return Err(StunError::BufferTooSmall {
            needed: total,
            actual: out.len(),
        });
    }

    out[0..2].copy_from_slice(&MSG_BINDING_ERROR.to_be_bytes());
    out[2..4].copy_from_slice(&(attr_total as u16).to_be_bytes());
    out[4..8].copy_from_slice(&STUN_MAGIC_COOKIE_BYTES);
    out[8..20].copy_from_slice(transaction_id);

    let class = ((error_code / 100) as u8) & 0x07;
    let number = (error_code % 100) as u8;

    out[20..22].copy_from_slice(&ATTR_ERROR_CODE.to_be_bytes());
    out[22..24].copy_from_slice(&(val_len as u16).to_be_bytes());
    out[24] = 0;
    out[25] = 0;
    out[26] = class;
    out[27] = number;
    out[28..28 + reason_bytes.len()].copy_from_slice(reason_bytes);
    for b in &mut out[28 + reason_bytes.len()..total] {
        *b = 0;
    }

    Ok(total)
}

/// Parses a STUN Binding Success Response (used by unit & E2E integration tests).
#[allow(dead_code)]
pub fn parse_binding_response(buf: &[u8]) -> Result<StunBindingResponse, StunError> {
    if buf.len() < STUN_HEADER_LEN {
        return Err(StunError::TooShort(buf.len()));
    }
    if (buf[0] & 0xC0) != 0 || buf[4..8] != STUN_MAGIC_COOKIE_BYTES {
        return Err(StunError::InvalidHeader);
    }
    let msg_type = u16::from_be_bytes([buf[0], buf[1]]);
    let msg_len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
    if !msg_len.is_multiple_of(4) || buf.len() - STUN_HEADER_LEN < msg_len {
        return Err(StunError::LengthMismatch {
            declared: msg_len,
            actual: buf.len() - STUN_HEADER_LEN,
        });
    }
    if msg_type != MSG_BINDING_RESPONSE {
        return Err(StunError::UnsupportedMessageType(msg_type));
    }

    let mut transaction_id = [0u8; 12];
    transaction_id.copy_from_slice(&buf[8..20]);

    let mut xor_mapped_address = None;
    let mut response_origin = None;
    let mut other_address = None;

    let mut offset = STUN_HEADER_LEN;
    let end = STUN_HEADER_LEN + msg_len;
    while offset < end {
        if end - offset < 4 {
            return Err(StunError::MalformedAttribute { attr_type: 0 });
        }
        let attr_type = u16::from_be_bytes([buf[offset], buf[offset + 1]]);
        let attr_len = u16::from_be_bytes([buf[offset + 2], buf[offset + 3]]) as usize;
        offset += 4;
        if end - offset < attr_len {
            return Err(StunError::MalformedAttribute { attr_type });
        }
        let val = &buf[offset..offset + attr_len];
        match attr_type {
            ATTR_XOR_MAPPED_ADDRESS => {
                xor_mapped_address = Some(decode_xor_addr(val, &transaction_id, attr_type)?);
            }
            ATTR_RESPONSE_ORIGIN => {
                response_origin = Some(decode_plain_addr(val, attr_type)?);
            }
            ATTR_OTHER_ADDRESS => {
                other_address = Some(decode_plain_addr(val, attr_type)?);
            }
            _ => {}
        }
        let padded = (attr_len + 3) & !3;
        if end - offset < padded {
            return Err(StunError::MalformedAttribute { attr_type });
        }
        offset += padded;
    }

    Ok(StunBindingResponse {
        transaction_id,
        xor_mapped_address,
        response_origin,
        other_address,
    })
}

fn write_xor_mapped_addr(
    out: &mut [u8],
    offset: usize,
    tx_id: &[u8; 12],
    addr: SocketAddr,
) -> Result<usize, StunError> {
    let val_len = match addr {
        SocketAddr::V4(_) => 8,
        SocketAddr::V6(_) => 20,
    };
    let needed = offset + 4 + val_len;
    if out.len() < needed {
        return Err(StunError::BufferTooSmall {
            needed,
            actual: out.len(),
        });
    }

    out[offset..offset + 2].copy_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
    out[offset + 2..offset + 4].copy_from_slice(&(val_len as u16).to_be_bytes());
    out[offset + 4] = 0;

    let xport = addr.port() ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
    out[offset + 6..offset + 8].copy_from_slice(&xport.to_be_bytes());

    match addr.ip() {
        IpAddr::V4(v4) => {
            out[offset + 5] = FAMILY_IPV4;
            let octets = v4.octets();
            for i in 0..4 {
                out[offset + 8 + i] = octets[i] ^ STUN_MAGIC_COOKIE_BYTES[i];
            }
        }
        IpAddr::V6(v6) => {
            out[offset + 5] = FAMILY_IPV6;
            let octets = v6.octets();
            for i in 0..4 {
                out[offset + 8 + i] = octets[i] ^ STUN_MAGIC_COOKIE_BYTES[i];
            }
            for i in 0..12 {
                out[offset + 12 + i] = octets[4 + i] ^ tx_id[i];
            }
        }
    }

    Ok(needed)
}

fn write_plain_addr_attr(
    out: &mut [u8],
    offset: usize,
    attr_type: u16,
    addr: SocketAddr,
) -> Result<usize, StunError> {
    let val_len = match addr {
        SocketAddr::V4(_) => 8,
        SocketAddr::V6(_) => 20,
    };
    let needed = offset + 4 + val_len;
    if out.len() < needed {
        return Err(StunError::BufferTooSmall {
            needed,
            actual: out.len(),
        });
    }

    out[offset..offset + 2].copy_from_slice(&attr_type.to_be_bytes());
    out[offset + 2..offset + 4].copy_from_slice(&(val_len as u16).to_be_bytes());
    out[offset + 4] = 0;
    out[offset + 6..offset + 8].copy_from_slice(&addr.port().to_be_bytes());

    match addr.ip() {
        IpAddr::V4(v4) => {
            out[offset + 5] = FAMILY_IPV4;
            out[offset + 8..offset + 12].copy_from_slice(&v4.octets());
        }
        IpAddr::V6(v6) => {
            out[offset + 5] = FAMILY_IPV6;
            out[offset + 8..offset + 24].copy_from_slice(&v6.octets());
        }
    }

    Ok(needed)
}

#[allow(dead_code)]
fn decode_xor_addr(
    val: &[u8],
    tx_id: &[u8; 12],
    attr_type: u16,
) -> Result<SocketAddr, StunError> {
    if val.len() < 4 {
        return Err(StunError::MalformedAttribute { attr_type });
    }
    let family = val[1];
    let xport = u16::from_be_bytes([val[2], val[3]]);
    let port = xport ^ ((STUN_MAGIC_COOKIE >> 16) as u16);

    match family {
        FAMILY_IPV4 => {
            if val.len() != 8 {
                return Err(StunError::MalformedAttribute { attr_type });
            }
            let mut octets = [0u8; 4];
            for i in 0..4 {
                octets[i] = val[4 + i] ^ STUN_MAGIC_COOKIE_BYTES[i];
            }
            Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(octets)), port))
        }
        FAMILY_IPV6 => {
            if val.len() != 20 {
                return Err(StunError::MalformedAttribute { attr_type });
            }
            let mut octets = [0u8; 16];
            for i in 0..4 {
                octets[i] = val[4 + i] ^ STUN_MAGIC_COOKIE_BYTES[i];
            }
            for i in 0..12 {
                octets[4 + i] = val[8 + i] ^ tx_id[i];
            }
            Ok(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(octets)), port))
        }
        _ => Err(StunError::MalformedAttribute { attr_type }),
    }
}

#[allow(dead_code)]
fn decode_plain_addr(val: &[u8], attr_type: u16) -> Result<SocketAddr, StunError> {
    if val.len() < 4 {
        return Err(StunError::MalformedAttribute { attr_type });
    }
    let family = val[1];
    let port = u16::from_be_bytes([val[2], val[3]]);

    match family {
        FAMILY_IPV4 => {
            if val.len() != 8 {
                return Err(StunError::MalformedAttribute { attr_type });
            }
            let octets = [val[4], val[5], val[6], val[7]];
            Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(octets)), port))
        }
        FAMILY_IPV6 => {
            if val.len() != 20 {
                return Err(StunError::MalformedAttribute { attr_type });
            }
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&val[4..20]);
            Ok(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(octets)), port))
        }
        _ => Err(StunError::MalformedAttribute { attr_type }),
    }
}

/// Binds a non-blocking UDP socket via `socket2` with `SO_REUSEADDR` and 4 MiB buffers.
pub fn bind_tuned_udp_socket(addr: SocketAddr) -> std::io::Result<UdpSocket> {
    let domain = match addr {
        SocketAddr::V4(_) => Domain::IPV4,
        SocketAddr::V6(_) => Domain::IPV6,
    };
    let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_reuse_address(true)?;
    let _ = sock.set_recv_buffer_size(SOCKET_BUF_BYTES);
    let _ = sock.set_send_buffer_size(SOCKET_BUF_BYTES);
    sock.set_nonblocking(true)?;
    sock.bind(&addr.into())?;
    let std_sock: std::net::UdpSocket = sock.into();
    UdpSocket::from_std(std_sock)
}

#[derive(Debug, Default)]
pub struct StunMetrics {
    pub requests_handled: AtomicU64,
    pub change_port_replies: AtomicU64,
    pub invalid_packets: AtomicU64,
}

/// Dual-port RFC 5780 STUN server (`port_a` & `port_b`, default `3478` & `3479`).
pub struct DualPortStunServer {
    sock_a: Arc<UdpSocket>,
    sock_b: Arc<UdpSocket>,
    addr_a: SocketAddr,
    addr_b: SocketAddr,
    metrics: Arc<StunMetrics>,
}

impl DualPortStunServer {
    pub fn bind(bind_a: SocketAddr, bind_b: SocketAddr) -> std::io::Result<Self> {
        let sock_a = bind_tuned_udp_socket(bind_a)?;
        let sock_b = bind_tuned_udp_socket(bind_b)?;
        let addr_a = sock_a.local_addr()?;
        let addr_b = sock_b.local_addr()?;
        Ok(Self {
            sock_a: Arc::new(sock_a),
            sock_b: Arc::new(sock_b),
            addr_a,
            addr_b,
            metrics: Arc::new(StunMetrics::default()),
        })
    }

    pub fn addr_a(&self) -> SocketAddr {
        self.addr_a
    }

    pub fn addr_b(&self) -> SocketAddr {
        self.addr_b
    }

    pub fn metrics(&self) -> Arc<StunMetrics> {
        Arc::clone(&self.metrics)
    }

    /// Runs the dual-port RFC 5780 STUN loop until shutdown is signaled.
    pub async fn run(self, mut shutdown: watch::Receiver<bool>) {
        let mut buf_a = [0u8; 512];
        let mut buf_b = [0u8; 512];
        let mut tx_buf = [0u8; 512];

        debug!(
            port_a = %self.addr_a,
            port_b = %self.addr_b,
            "dual-port RFC 5780 STUN server listening"
        );

        loop {
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                res = self.sock_a.recv_from(&mut buf_a) => {
                    match res {
                        Ok((len, peer)) => {
                            self.handle_packet(
                                &buf_a[..len],
                                peer,
                                &self.sock_a,
                                self.addr_a,
                                &self.sock_b,
                                self.addr_b,
                                &mut tx_buf,
                            ).await;
                        }
                        Err(err) => {
                            warn!(error = %err, "STUN port_a recv error");
                        }
                    }
                }
                res = self.sock_b.recv_from(&mut buf_b) => {
                    match res {
                        Ok((len, peer)) => {
                            self.handle_packet(
                                &buf_b[..len],
                                peer,
                                &self.sock_b,
                                self.addr_b,
                                &self.sock_a,
                                self.addr_a,
                                &mut tx_buf,
                            ).await;
                        }
                        Err(err) => {
                            warn!(error = %err, "STUN port_b recv error");
                        }
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_packet(
        &self,
        packet: &[u8],
        peer: SocketAddr,
        recv_sock: &UdpSocket,
        recv_addr: SocketAddr,
        alt_sock: &UdpSocket,
        alt_addr: SocketAddr,
        tx_buf: &mut [u8; 512],
    ) {
        let req = match parse_binding_request(packet) {
            Ok(r) => r,
            Err(err) => {
                self.metrics.invalid_packets.fetch_add(1, Ordering::Relaxed);
                trace!(%peer, error = %err, "dropped invalid STUN packet");
                return;
            }
        };

        self.metrics
            .requests_handled
            .fetch_add(1, Ordering::Relaxed);

        // If Change-IP is requested when both sockets share the same IP, reply with STUN error 420.
        if req.change_ip && recv_addr.ip() == alt_addr.ip() {
            if let Ok(len) = encode_binding_error(
                &req.transaction_id,
                420,
                "Change-IP unavailable on single-IP host",
                tx_buf,
            ) {
                let _ = recv_sock.send_to(&tx_buf[..len], peer).await;
            }
            return;
        }

        let use_alt = req.change_port || req.change_ip;
        let (reply_sock, origin_addr, other_addr) = if use_alt {
            self.metrics
                .change_port_replies
                .fetch_add(1, Ordering::Relaxed);
            (alt_sock, alt_addr, recv_addr)
        } else {
            (recv_sock, recv_addr, alt_addr)
        };

        match encode_binding_response(
            &req.transaction_id,
            peer,
            origin_addr,
            Some(other_addr),
            tx_buf,
        ) {
            Ok(len) => {
                if let Err(err) = reply_sock.send_to(&tx_buf[..len], peer).await {
                    warn!(%peer, error = %err, "STUN send_to failed");
                }
            }
            Err(err) => {
                warn!(%peer, error = %err, "STUN encode response failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};

    #[test]
    fn roundtrip_ipv4_and_ipv6_binding_messages() {
        let tx_id = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC];
        let mut req_buf = [0u8; 64];
        let req_len = encode_binding_request(&tx_id, false, true, &mut req_buf).expect("encode req");
        assert_eq!(req_len, 28);

        let parsed_req = parse_binding_request(&req_buf[..req_len]).expect("parse req");
        assert_eq!(parsed_req.transaction_id, tx_id);
        assert!(!parsed_req.change_ip);
        assert!(parsed_req.change_port);

        // IPv4 response roundtrip
        let mapped_v4 = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 42), 54321));
        let origin_v4 = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 1), 3478));
        let other_v4 = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 1), 3479));
        let mut resp_buf = [0u8; 128];
        let resp_len =
            encode_binding_response(&tx_id, mapped_v4, origin_v4, Some(other_v4), &mut resp_buf)
                .expect("encode v4 resp");
        let parsed_v4 = parse_binding_response(&resp_buf[..resp_len]).expect("parse v4 resp");
        assert_eq!(parsed_v4.transaction_id, tx_id);
        assert_eq!(parsed_v4.xor_mapped_address, Some(mapped_v4));
        assert_eq!(parsed_v4.response_origin, Some(origin_v4));
        assert_eq!(parsed_v4.other_address, Some(other_v4));

        // IPv6 response roundtrip
        let mapped_v6 = SocketAddr::V6(SocketAddrV6::new(
            Ipv6Addr::new(0x2001, 0x0db8, 0x85a3, 0, 0, 0x8a2e, 0x0370, 0x7334),
            47990,
            0,
            0,
        ));
        let origin_v6 = SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 3478, 0, 0));
        let other_v6 = SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 3479, 0, 0));
        let resp_v6_len =
            encode_binding_response(&tx_id, mapped_v6, origin_v6, Some(other_v6), &mut resp_buf)
                .expect("encode v6 resp");
        let parsed_v6 = parse_binding_response(&resp_buf[..resp_v6_len]).expect("parse v6 resp");
        assert_eq!(parsed_v6.xor_mapped_address, Some(mapped_v6));
        assert_eq!(parsed_v6.response_origin, Some(origin_v6));
        assert_eq!(parsed_v6.other_address, Some(other_v6));
    }

    #[tokio::test]
    async fn dual_port_stun_change_port_responds_from_port_b() {
        let server = DualPortStunServer::bind(
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)),
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)),
        )
        .expect("bind dual-port STUN");
        let addr_a = server.addr_a();
        let addr_b = server.addr_b();
        assert_ne!(addr_a.port(), addr_b.port());

        let (tx_shutdown, rx_shutdown) = watch::channel(false);
        let handle = tokio::spawn(server.run(rx_shutdown));

        let client = UdpSocket::bind("127.0.0.1:0").await.expect("bind client");
        let client_addr = client.local_addr().expect("client addr");

        // 1. Standard Binding Request to port_a -> response from port_a with OTHER-ADDRESS=port_b.
        let tx1 = [1u8; 12];
        let mut pkt = [0u8; 64];
        let len1 = encode_binding_request(&tx1, false, false, &mut pkt).expect("encode req1");
        client.send_to(&pkt[..len1], addr_a).await.expect("send1");

        let mut rx = [0u8; 256];
        let (n1, from1) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client.recv_from(&mut rx),
        )
        .await
        .expect("timeout1")
        .expect("recv1");
        assert_eq!(from1, addr_a);
        let resp1 = parse_binding_response(&rx[..n1]).expect("parse resp1");
        assert_eq!(resp1.transaction_id, tx1);
        assert_eq!(resp1.xor_mapped_address, Some(client_addr));
        assert_eq!(resp1.response_origin, Some(addr_a));
        assert_eq!(resp1.other_address, Some(addr_b));

        // 2. CHANGE-REQUEST(Change-Port) sent to port_a -> response MUST arrive from port_b!
        let tx2 = [2u8; 12];
        let len2 = encode_binding_request(&tx2, false, true, &mut pkt).expect("encode req2");
        client.send_to(&pkt[..len2], addr_a).await.expect("send2");

        let (n2, from2) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client.recv_from(&mut rx),
        )
        .await
        .expect("timeout2")
        .expect("recv2");
        assert_eq!(from2, addr_b, "Change-Port reply must originate from port_b");
        let resp2 = parse_binding_response(&rx[..n2]).expect("parse resp2");
        assert_eq!(resp2.transaction_id, tx2);
        assert_eq!(resp2.xor_mapped_address, Some(client_addr));
        assert_eq!(resp2.response_origin, Some(addr_b));
        assert_eq!(resp2.other_address, Some(addr_a));

        let _ = tx_shutdown.send(true);
        let _ = handle.await;
    }

    #[tokio::test]
    async fn malformed_and_truncated_stun_datagrams_are_dropped_without_disrupting_service() {
        // Unit-level parser rejection checks.
        assert_eq!(parse_binding_request(&[]), Err(StunError::TooShort(0)));
        assert_eq!(parse_binding_request(&[0u8; 19]), Err(StunError::TooShort(19)));

        // Bad magic cookie.
        let mut bad_magic = [0u8; 20];
        bad_magic[1] = 0x01;
        bad_magic[4..8].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(parse_binding_request(&bad_magic), Err(StunError::InvalidHeader));

        // Non-zero top 2 bits.
        let mut bad_bits = [0u8; 20];
        bad_bits[0] = 0xC0;
        bad_bits[4..8].copy_from_slice(&STUN_MAGIC_COOKIE_BYTES);
        assert_eq!(parse_binding_request(&bad_bits), Err(StunError::InvalidHeader));

        // Declared attribute length exceeds actual buffer (truncated attribute).
        let mut truncated_attr = [0u8; 24];
        truncated_attr[1] = 0x01;
        truncated_attr[3] = 8; // claims 8 bytes of attributes, only 4 present
        truncated_attr[4..8].copy_from_slice(&STUN_MAGIC_COOKIE_BYTES);
        assert_eq!(
            parse_binding_request(&truncated_attr),
            Err(StunError::LengthMismatch {
                declared: 8,
                actual: 4
            })
        );

        // Malformed CHANGE-REQUEST length != 4.
        let mut bad_cr = [0u8; 28];
        bad_cr[1] = 0x01;
        bad_cr[3] = 8;
        bad_cr[4..8].copy_from_slice(&STUN_MAGIC_COOKIE_BYTES);
        bad_cr[20..22].copy_from_slice(&ATTR_CHANGE_REQUEST.to_be_bytes());
        bad_cr[22..24].copy_from_slice(&2u16.to_be_bytes());
        assert_eq!(
            parse_binding_request(&bad_cr),
            Err(StunError::MalformedAttribute {
                attr_type: ATTR_CHANGE_REQUEST
            })
        );

        // Live UDP server drops malformed datagrams cleanly and continues answering valid ones.
        let server = DualPortStunServer::bind(
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)),
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)),
        )
        .expect("bind dual-port STUN");
        let addr_a = server.addr_a();
        let metrics = server.metrics();
        let (tx_shutdown, rx_shutdown) = watch::channel(false);
        let handle = tokio::spawn(server.run(rx_shutdown));

        let client = UdpSocket::bind("127.0.0.1:0").await.expect("bind client");
        client.send_to(b"short", addr_a).await.expect("send short");
        client.send_to(&bad_magic, addr_a).await.expect("send bad magic");
        client
            .send_to(&truncated_attr, addr_a)
            .await
            .expect("send truncated");

        // Follow immediately with a valid Binding Request and verify clean response.
        let tx = [0x42u8; 12];
        let mut req = [0u8; 64];
        let req_len = encode_binding_request(&tx, false, false, &mut req).unwrap();
        client.send_to(&req[..req_len], addr_a).await.unwrap();

        let mut rx = [0u8; 256];
        let (n, from) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client.recv_from(&mut rx),
        )
        .await
        .expect("valid STUN response after malformed packets")
        .expect("recv");
        assert_eq!(from, addr_a);
        let resp = parse_binding_response(&rx[..n]).unwrap();
        assert_eq!(resp.transaction_id, tx);
        assert_eq!(metrics.invalid_packets.load(Ordering::Relaxed), 3);

        let _ = tx_shutdown.send(true);
        let _ = handle.await;
    }
}
