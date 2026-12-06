use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};

use crate::contract::{CandidateKind, NetCandidate, NetError};

/// Default NAT-PMP (RFC 6886) and PCP (RFC 6887) gateway UDP port.
pub const DEFAULT_NATPMP_PCP_PORT: u16 = 5351;
/// Default SSDP discovery multicast endpoint (`239.255.255.250:1900`).
pub const SSDP_MULTICAST_V4: SocketAddr =
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(239, 255, 255, 250)), 1900);
/// Default port-mapping lease lifetime (`3600 s` = 1 hour per §3.3.2).
pub const DEFAULT_PORT_MAP_LEASE_SECS: u32 = 3600;
/// Lease renewal threshold percentage (`75%` per AGENTS.md §1.3).
pub const PORT_MAP_RENEWAL_THRESHOLD_PCT: u64 = 75;

pub const NATPMP_VERSION: u8 = 0;
pub const NATPMP_OP_EXTERNAL_ADDR: u8 = 0;
pub const NATPMP_OP_MAP_UDP: u8 = 1;
pub const NATPMP_RESP_FLAG: u8 = 0x80;

pub const PCP_VERSION: u8 = 2;
pub const PCP_OP_MAP: u8 = 1;
pub const PCP_RESP_FLAG: u8 = 0x80;
pub const PCP_PROTO_UDP: u8 = 17;
pub const PCP_MAP_PACKET_BYTES: usize = 60;

/// Gateway mapping protocol selected by Tier 2 [`EventDrivenPortMapper`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortMapProtocol {
    Pcp,
    NatPmp,
    UpnpIgd,
}

/// Active external port mapping lease metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivePortMapping {
    pub protocol: PortMapProtocol,
    pub external_addr: SocketAddr,
    pub internal_port: u16,
    pub leased_at_unix_secs: u64,
    pub lease_duration_secs: u32,
    pub upnp_control_url: Option<String>,
    pub upnp_service_type: Option<String>,
    pub pcp_nonce: Option<[u8; 12]>,
}

impl ActivePortMapping {
    /// Returns `true` when at least `75%` of the lease duration has elapsed.
    #[inline]
    pub const fn is_renewal_due(&self, now_unix_secs: u64) -> bool {
        if self.lease_duration_secs == 0 {
            return true;
        }
        let elapsed = now_unix_secs.saturating_sub(self.leased_at_unix_secs);
        let threshold =
            ((self.lease_duration_secs as u64) * PORT_MAP_RENEWAL_THRESHOLD_PCT) / 100;
        elapsed >= threshold
    }

    /// Converts this active port mapping into a Tier 2 `CandidateKind::PortMapped` candidate.
    pub const fn to_candidate(&self, candidate_id: u32, priority: u32) -> NetCandidate {
        NetCandidate {
            candidate_id,
            kind: CandidateKind::PortMapped,
            addr: self.external_addr,
            priority,
        }
    }
}

// ============================================================================
// 1. NAT-PMP (RFC 6886) Wire Codec
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NatPmpExtAddrResponse {
    pub result_code: u16,
    pub epoch_secs: u32,
    pub external_ip: Ipv4Addr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NatPmpMapResponse {
    pub result_code: u16,
    pub epoch_secs: u32,
    pub internal_port: u16,
    pub external_port: u16,
    pub lifetime_secs: u32,
}

/// Encodes a 2-byte RFC 6886 NAT-PMP external address request.
#[inline]
pub const fn encode_natpmp_ext_addr_request() -> [u8; 2] {
    [NATPMP_VERSION, NATPMP_OP_EXTERNAL_ADDR]
}

/// Decodes a 12-byte RFC 6886 NAT-PMP external address response.
pub fn decode_natpmp_ext_addr_response(raw: &[u8]) -> Result<NatPmpExtAddrResponse, NetError> {
    if raw.len() < 12 {
        return Err(NetError::Signaling(format!(
            "NAT-PMP ext-addr response too short: {}B",
            raw.len()
        )));
    }
    if raw[0] != NATPMP_VERSION || raw[1] != (NATPMP_OP_EXTERNAL_ADDR | NATPMP_RESP_FLAG) {
        return Err(NetError::Signaling(format!(
            "unexpected NAT-PMP header: ver={}, op={:#04x}",
            raw[0], raw[1]
        )));
    }
    let result_code = u16::from_be_bytes([raw[2], raw[3]]);
    let epoch_secs = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
    let external_ip = Ipv4Addr::new(raw[8], raw[9], raw[10], raw[11]);
    Ok(NatPmpExtAddrResponse {
        result_code,
        epoch_secs,
        external_ip,
    })
}

/// Encodes a 12-byte RFC 6886 NAT-PMP UDP port mapping request (`lifetime_secs = 0` deletes).
pub fn encode_natpmp_map_udp_request(
    internal_port: u16,
    requested_external_port: u16,
    lifetime_secs: u32,
) -> [u8; 12] {
    let mut out = [0u8; 12];
    out[0] = NATPMP_VERSION;
    out[1] = NATPMP_OP_MAP_UDP;
    out[4..6].copy_from_slice(&internal_port.to_be_bytes());
    out[6..8].copy_from_slice(&requested_external_port.to_be_bytes());
    out[8..12].copy_from_slice(&lifetime_secs.to_be_bytes());
    out
}

/// Decodes a 16-byte RFC 6886 NAT-PMP UDP port mapping response.
pub fn decode_natpmp_map_udp_response(raw: &[u8]) -> Result<NatPmpMapResponse, NetError> {
    if raw.len() < 16 {
        return Err(NetError::Signaling(format!(
            "NAT-PMP UDP map response too short: {}B",
            raw.len()
        )));
    }
    if raw[0] != NATPMP_VERSION || raw[1] != (NATPMP_OP_MAP_UDP | NATPMP_RESP_FLAG) {
        return Err(NetError::Signaling(format!(
            "unexpected NAT-PMP map response header: ver={}, op={:#04x}",
            raw[0], raw[1]
        )));
    }
    let result_code = u16::from_be_bytes([raw[2], raw[3]]);
    let epoch_secs = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
    let internal_port = u16::from_be_bytes([raw[8], raw[9]]);
    let external_port = u16::from_be_bytes([raw[10], raw[11]]);
    let lifetime_secs = u32::from_be_bytes([raw[12], raw[13], raw[14], raw[15]]);
    Ok(NatPmpMapResponse {
        result_code,
        epoch_secs,
        internal_port,
        external_port,
        lifetime_secs,
    })
}

// ============================================================================
// 2. PCP (RFC 6887) Wire Codec
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcpMapRequest {
    pub lifetime_secs: u32,
    pub client_ip: IpAddr,
    pub nonce: [u8; 12],
    pub internal_port: u16,
    pub suggested_external_port: u16,
    pub suggested_external_ip: IpAddr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcpMapResponse {
    pub result_code: u8,
    pub lifetime_secs: u32,
    pub epoch_secs: u32,
    pub nonce: [u8; 12],
    pub protocol: u8,
    pub internal_port: u16,
    pub assigned_external_port: u16,
    pub assigned_external_ip: IpAddr,
}

#[inline]
fn ip_to_pcp_v6_bytes(ip: IpAddr) -> [u8; 16] {
    match ip {
        IpAddr::V4(v4) => v4.to_ipv6_mapped().octets(),
        IpAddr::V6(v6) => v6.octets(),
    }
}

#[inline]
fn pcp_v6_bytes_to_ip(bytes: [u8; 16]) -> IpAddr {
    let v6 = Ipv6Addr::from(bytes);
    if let Some(v4) = v6.to_ipv4_mapped() {
        IpAddr::V4(v4)
    } else {
        IpAddr::V6(v6)
    }
}

/// Encodes a 60-byte RFC 6887 PCP UDP MAP request.
pub fn encode_pcp_map_request(req: &PcpMapRequest) -> [u8; PCP_MAP_PACKET_BYTES] {
    let mut out = [0u8; PCP_MAP_PACKET_BYTES];
    // 24-byte PCP common header
    out[0] = PCP_VERSION;
    out[1] = PCP_OP_MAP; // R = 0 (request), Opcode = 1 (MAP)
    out[4..8].copy_from_slice(&req.lifetime_secs.to_be_bytes());
    out[8..24].copy_from_slice(&ip_to_pcp_v6_bytes(req.client_ip));
    // 36-byte MAP opcode payload
    out[24..36].copy_from_slice(&req.nonce);
    out[36] = PCP_PROTO_UDP;
    out[40..42].copy_from_slice(&req.internal_port.to_be_bytes());
    out[42..44].copy_from_slice(&req.suggested_external_port.to_be_bytes());
    out[44..60].copy_from_slice(&ip_to_pcp_v6_bytes(req.suggested_external_ip));
    out
}

/// Decodes a 60-byte RFC 6887 PCP UDP MAP response.
pub fn decode_pcp_map_response(raw: &[u8]) -> Result<PcpMapResponse, NetError> {
    if raw.len() < PCP_MAP_PACKET_BYTES {
        return Err(NetError::Signaling(format!(
            "PCP MAP response too short: {}B",
            raw.len()
        )));
    }
    if raw[0] != PCP_VERSION || raw[1] != (PCP_OP_MAP | PCP_RESP_FLAG) {
        return Err(NetError::Signaling(format!(
            "unexpected PCP header: ver={}, op={:#04x}",
            raw[0], raw[1]
        )));
    }
    let result_code = raw[3];
    let lifetime_secs = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
    let epoch_secs = u32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]);
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&raw[24..36]);
    let protocol = raw[36];
    let internal_port = u16::from_be_bytes([raw[40], raw[41]]);
    let assigned_external_port = u16::from_be_bytes([raw[42], raw[43]]);
    let mut ext_ip_bytes = [0u8; 16];
    ext_ip_bytes.copy_from_slice(&raw[44..60]);

    Ok(PcpMapResponse {
        result_code,
        lifetime_secs,
        epoch_secs,
        nonce,
        protocol,
        internal_port,
        assigned_external_port,
        assigned_external_ip: pcp_v6_bytes_to_ip(ext_ip_bytes),
    })
}

/// Encodes a 60-byte RFC 6887 PCP UDP MAP response (used by gateways and tests).
pub fn encode_pcp_map_response(resp: &PcpMapResponse) -> [u8; PCP_MAP_PACKET_BYTES] {
    let mut out = [0u8; PCP_MAP_PACKET_BYTES];
    out[0] = PCP_VERSION;
    out[1] = PCP_OP_MAP | PCP_RESP_FLAG;
    out[3] = resp.result_code;
    out[4..8].copy_from_slice(&resp.lifetime_secs.to_be_bytes());
    out[8..12].copy_from_slice(&resp.epoch_secs.to_be_bytes());
    out[24..36].copy_from_slice(&resp.nonce);
    out[36] = resp.protocol;
    out[40..42].copy_from_slice(&resp.internal_port.to_be_bytes());
    out[42..44].copy_from_slice(&resp.assigned_external_port.to_be_bytes());
    out[44..60].copy_from_slice(&ip_to_pcp_v6_bytes(resp.assigned_external_ip));
    out
}

// ============================================================================
// 3. UPnP-IGD (SSDP + HTTP SOAP) Wire Codec
// ============================================================================

pub const UPNP_SERVICE_WANIP_V1: &str = "urn:schemas-upnp-org:service:WANIPConnection:1";
pub const UPNP_SERVICE_WANPPP_V1: &str = "urn:schemas-upnp-org:service:WANPPPConnection:1";
pub const UPNP_ST_IGD_V1: &str = "urn:schemas-upnp-org:device:InternetGatewayDevice:1";

/// Encodes an SSDP `M-SEARCH` datagram for UPnP InternetGatewayDevice discovery.
pub fn encode_ssdp_msearch(search_target: &str, mx_secs: u8) -> String {
    format!(
        "M-SEARCH * HTTP/1.1\r\n\
         HOST: 239.255.255.250:1900\r\n\
         MAN: \"ssdp:discover\"\r\n\
         MX: {mx_secs}\r\n\
         ST: {search_target}\r\n\r\n"
    )
}

/// Extracts the `LOCATION` header URL from an SSDP response datagram (case-insensitive).
pub fn parse_ssdp_location(raw_response: &str) -> Option<String> {
    for line in raw_response.lines() {
        let trimmed = line.trim();
        if let Some((key, val)) = trimmed.split_once(':') {
            if key.trim().eq_ignore_ascii_case("location") {
                let url = val.trim();
                if !url.is_empty() {
                    return Some(url.to_string());
                }
            }
        }
    }
    None
}

/// Parses a UPnP IGD device description XML document, returning `(service_type, control_url)`
/// for `WANIPConnection:1` or `WANPPPConnection:1`.
pub fn parse_igd_control_url(xml: &str) -> Option<(String, String)> {
    let mut rest = xml;
    while let Some(start) = rest.find("<service>") {
        let after = &rest[start + "<service>".len()..];
        let Some(end) = after.find("</service>") else {
            break;
        };
        let block = &after[..end];
        if let (Some(stype), Some(ctrl)) = (
            extract_xml_tag(block, "serviceType"),
            extract_xml_tag(block, "controlURL"),
        ) {
            if stype.contains("WANIPConnection") || stype.contains("WANPPPConnection") {
                return Some((stype.trim().to_string(), ctrl.trim().to_string()));
            }
        }
        rest = &after[end + "</service>".len()..];
    }
    None
}

fn extract_xml_tag<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let s = xml.find(&open)? + open.len();
    let e = xml[s..].find(&close)?;
    Some(&xml[s..s + e])
}

/// Builds a SOAP `AddPortMapping` HTTP/1.1 POST request targeting `control_path`.
pub fn encode_upnp_add_port_mapping_http(
    host_header: &str,
    control_path: &str,
    service_type: &str,
    external_port: u16,
    internal_ip: Ipv4Addr,
    internal_port: u16,
    lease_secs: u32,
) -> String {
    let body = format!(
        "<?xml version=\"1.0\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body>\
         <u:AddPortMapping xmlns:u=\"{service_type}\">\
         <NewRemoteHost></NewRemoteHost>\
         <NewExternalPort>{external_port}</NewExternalPort>\
         <NewProtocol>UDP</NewProtocol>\
         <NewInternalPort>{internal_port}</NewInternalPort>\
         <NewInternalClient>{internal_ip}</NewInternalClient>\
         <NewEnabled>1</NewEnabled>\
         <NewPortMappingDescription>ZeroBound</NewPortMappingDescription>\
         <NewLeaseDuration>{lease_secs}</NewLeaseDuration>\
         </u:AddPortMapping>\
         </s:Body></s:Envelope>"
    );
    format!(
        "POST {control_path} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Content-Type: text/xml; charset=\"utf-8\"\r\n\
         Content-Length: {}\r\n\
         SOAPACTION: \"{service_type}#AddPortMapping\"\r\n\
         Connection: close\r\n\r\n\
         {body}",
        body.len()
    )
}

/// Builds a SOAP `DeletePortMapping` HTTP/1.1 POST request.
pub fn encode_upnp_delete_port_mapping_http(
    host_header: &str,
    control_path: &str,
    service_type: &str,
    external_port: u16,
) -> String {
    let body = format!(
        "<?xml version=\"1.0\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body>\
         <u:DeletePortMapping xmlns:u=\"{service_type}\">\
         <NewRemoteHost></NewRemoteHost>\
         <NewExternalPort>{external_port}</NewExternalPort>\
         <NewProtocol>UDP</NewProtocol>\
         </u:DeletePortMapping>\
         </s:Body></s:Envelope>"
    );
    format!(
        "POST {control_path} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Content-Type: text/xml; charset=\"utf-8\"\r\n\
         Content-Length: {}\r\n\
         SOAPACTION: \"{service_type}#DeletePortMapping\"\r\n\
         Connection: close\r\n\r\n\
         {body}",
        body.len()
    )
}

/// Builds a SOAP `GetExternalIPAddress` HTTP/1.1 POST request.
pub fn encode_upnp_get_external_ip_http(
    host_header: &str,
    control_path: &str,
    service_type: &str,
) -> String {
    let body = format!(
        "<?xml version=\"1.0\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body>\
         <u:GetExternalIPAddress xmlns:u=\"{service_type}\"/>\
         </s:Body></s:Envelope>"
    );
    format!(
        "POST {control_path} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Content-Type: text/xml; charset=\"utf-8\"\r\n\
         Content-Length: {}\r\n\
         SOAPACTION: \"{service_type}#GetExternalIPAddress\"\r\n\
         Connection: close\r\n\r\n\
         {body}",
        body.len()
    )
}

/// Extracts `<NewExternalIPAddress>` from a UPnP `GetExternalIPAddressResponse` SOAP body.
pub fn parse_upnp_external_ip_response(http_or_xml: &str) -> Option<Ipv4Addr> {
    let raw = extract_xml_tag(http_or_xml, "NewExternalIPAddress")?;
    raw.trim().parse::<Ipv4Addr>().ok()
}

/// Checks if an HTTP SOAP response indicates `200 OK` without a SOAP Fault.
pub fn is_upnp_http_ok(http_response: &str) -> bool {
    let first_line = http_response.lines().next().unwrap_or_default();
    first_line.contains(" 200 ") && !http_response.contains("Fault")
}

/// Parses `http://host:port/path` into `(host_header, SocketAddr_or_hostport, path)`.
fn parse_http_url(url: &str) -> Option<(String, String, String)> {
    let without_scheme = url.strip_prefix("http://")?;
    let (authority, path) = match without_scheme.find('/') {
        Some(idx) => (&without_scheme[..idx], &without_scheme[idx..]),
        None => (without_scheme, "/"),
    };
    let host_port = if authority.contains(':') {
        authority.to_string()
    } else {
        format!("{authority}:80")
    };
    Some((authority.to_string(), host_port, path.to_string()))
}

fn resolve_control_url(base_url: &str, control_url: &str) -> Option<(String, String, String)> {
    if control_url.starts_with("http://") {
        return parse_http_url(control_url);
    }
    let (host_hdr, host_port, _) = parse_http_url(base_url)?;
    let path = if control_url.starts_with('/') {
        control_url.to_string()
    } else {
        format!("/{control_url}")
    };
    Some((host_hdr, host_port, path))
}

/// Maximum UPnP-IGD HTTP XML/SOAP response size (`64 KiB`) to protect daemon standby RAM budget.
pub const UPNP_MAX_HTTP_RESPONSE_BYTES: usize = 64 * 1024;

async fn http_exchange(host_port: &str, request: &str, timeout: Duration) -> Result<String, NetError> {
    let mut stream = tokio::time::timeout(timeout, TcpStream::connect(host_port))
        .await
        .map_err(|_| NetError::Signaling(format!("UPnP HTTP connect timeout to {host_port}")))??;
    tokio::time::timeout(timeout, stream.write_all(request.as_bytes()))
        .await
        .map_err(|_| NetError::Signaling("UPnP HTTP write timeout".to_string()))??;
    let mut buf = Vec::with_capacity(2048);
    let mut bounded = stream.take(UPNP_MAX_HTTP_RESPONSE_BYTES as u64);
    let _ = tokio::time::timeout(timeout, bounded.read_to_end(&mut buf)).await;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

// ============================================================================
// 4. Async Protocol Clients (PCP -> NAT-PMP -> UPnP-IGD)
// ============================================================================

/// Attempts a UDP port mapping via RFC 6887 PCP against `gateway`.
pub async fn request_pcp_mapping(
    gateway: SocketAddr,
    local_ip: IpAddr,
    internal_port: u16,
    suggested_external_port: u16,
    lease_secs: u32,
    timeout: Duration,
    now_unix_secs: u64,
) -> Result<ActivePortMapping, NetError> {
    let bind_addr = if gateway.is_ipv6() {
        SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
    } else {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
    };
    let sock = UdpSocket::bind(bind_addr).await?;
    let mut nonce = [0u8; 12];
    let seed = now_unix_secs.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (internal_port as u64);
    nonce[..8].copy_from_slice(&seed.to_le_bytes());
    nonce[8..12].copy_from_slice(&((internal_port as u32) ^ 0x5A42_1234).to_le_bytes());

    let req = PcpMapRequest {
        lifetime_secs: lease_secs,
        client_ip: local_ip,
        nonce,
        internal_port,
        suggested_external_port,
        suggested_external_ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
    };
    let wire = encode_pcp_map_request(&req);
    sock.send_to(&wire, gateway).await?;

    let mut rx = [0u8; 256];
    let (n, _) = tokio::time::timeout(timeout, sock.recv_from(&mut rx))
        .await
        .map_err(|_| NetError::Signaling("PCP response timeout".to_string()))??;
    let resp = decode_pcp_map_response(&rx[..n])?;
    if resp.nonce != nonce {
        return Err(NetError::Signaling("PCP response nonce mismatch".to_string()));
    }
    if resp.result_code != 0 {
        return Err(NetError::Signaling(format!(
            "PCP gateway rejected MAP with result_code={}",
            resp.result_code
        )));
    }
    if resp.assigned_external_port == 0 {
        return Err(NetError::Signaling(
            "PCP gateway assigned external port 0".to_string(),
        ));
    }

    Ok(ActivePortMapping {
        protocol: PortMapProtocol::Pcp,
        external_addr: SocketAddr::new(resp.assigned_external_ip, resp.assigned_external_port),
        internal_port,
        leased_at_unix_secs: now_unix_secs,
        lease_duration_secs: resp.lifetime_secs,
        upnp_control_url: None,
        upnp_service_type: None,
        pcp_nonce: Some(nonce),
    })
}

/// Attempts a UDP port mapping via RFC 6886 NAT-PMP against `gateway`.
pub async fn request_natpmp_mapping(
    gateway: SocketAddr,
    internal_port: u16,
    requested_external_port: u16,
    lease_secs: u32,
    timeout: Duration,
    now_unix_secs: u64,
) -> Result<ActivePortMapping, NetError> {
    let sock = UdpSocket::bind("0.0.0.0:0").await?;
    let mut rx = [0u8; 64];

    // Step 1: Query gateway external IPv4 address.
    let ext_req = encode_natpmp_ext_addr_request();
    sock.send_to(&ext_req, gateway).await?;
    let (n1, _) = tokio::time::timeout(timeout, sock.recv_from(&mut rx))
        .await
        .map_err(|_| NetError::Signaling("NAT-PMP external-address timeout".to_string()))??;
    let ext_resp = decode_natpmp_ext_addr_response(&rx[..n1])?;
    if ext_resp.result_code != 0 {
        return Err(NetError::Signaling(format!(
            "NAT-PMP external-address error code {}",
            ext_resp.result_code
        )));
    }

    // Step 2: Request UDP port mapping.
    let map_req = encode_natpmp_map_udp_request(internal_port, requested_external_port, lease_secs);
    sock.send_to(&map_req, gateway).await?;
    let (n2, _) = tokio::time::timeout(timeout, sock.recv_from(&mut rx))
        .await
        .map_err(|_| NetError::Signaling("NAT-PMP UDP map timeout".to_string()))??;
    let map_resp = decode_natpmp_map_udp_response(&rx[..n2])?;
    if map_resp.result_code != 0 {
        return Err(NetError::Signaling(format!(
            "NAT-PMP UDP map error code {}",
            map_resp.result_code
        )));
    }
    if map_resp.external_port == 0 {
        return Err(NetError::Signaling(
            "NAT-PMP gateway returned external port 0".to_string(),
        ));
    }

    Ok(ActivePortMapping {
        protocol: PortMapProtocol::NatPmp,
        external_addr: SocketAddr::new(IpAddr::V4(ext_resp.external_ip), map_resp.external_port),
        internal_port,
        leased_at_unix_secs: now_unix_secs,
        lease_duration_secs: map_resp.lifetime_secs,
        upnp_control_url: None,
        upnp_service_type: None,
        pcp_nonce: None,
    })
}

/// Attempts a UDP port mapping via UPnP-IGD (`SSDP M-SEARCH -> XML desc -> SOAP AddPortMapping`).
pub async fn request_upnp_igd_mapping(
    ssdp_target: SocketAddr,
    internal_ip: Ipv4Addr,
    internal_port: u16,
    requested_external_port: u16,
    lease_secs: u32,
    timeout: Duration,
    now_unix_secs: u64,
) -> Result<ActivePortMapping, NetError> {
    let sock = UdpSocket::bind("0.0.0.0:0").await?;
    let msearch = encode_ssdp_msearch(UPNP_ST_IGD_V1, 1);
    sock.send_to(msearch.as_bytes(), ssdp_target).await?;

    let mut rx = [0u8; 2048];
    let (n, _) = tokio::time::timeout(timeout, sock.recv_from(&mut rx))
        .await
        .map_err(|_| NetError::Signaling("UPnP SSDP discovery timeout".to_string()))??;
    let ssdp_resp = String::from_utf8_lossy(&rx[..n]);
    let location = parse_ssdp_location(&ssdp_resp)
        .ok_or_else(|| NetError::Signaling("UPnP SSDP response missing LOCATION".to_string()))?;

    // Fetch IGD XML description.
    let (desc_host, desc_host_port, desc_path) = parse_http_url(&location)
        .ok_or_else(|| NetError::Signaling(format!("invalid UPnP LOCATION URL: {location}")))?;
    let get_req = format!(
        "GET {desc_path} HTTP/1.1\r\nHost: {desc_host}\r\nConnection: close\r\n\r\n"
    );
    let xml_resp = http_exchange(&desc_host_port, &get_req, timeout).await?;
    let (service_type, raw_ctrl) = parse_igd_control_url(&xml_resp)
        .ok_or_else(|| NetError::Signaling("UPnP XML missing WANIPConnection controlURL".to_string()))?;

    let (ctrl_host, ctrl_host_port, ctrl_path) = resolve_control_url(&location, &raw_ctrl)
        .ok_or_else(|| NetError::Signaling(format!("invalid UPnP controlURL: {raw_ctrl}")))?;

    // SOAP AddPortMapping
    let ext_port = if requested_external_port == 0 {
        internal_port
    } else {
        requested_external_port
    };
    let add_req = encode_upnp_add_port_mapping_http(
        &ctrl_host,
        &ctrl_path,
        &service_type,
        ext_port,
        internal_ip,
        internal_port,
        lease_secs,
    );
    let add_resp = http_exchange(&ctrl_host_port, &add_req, timeout).await?;
    if !is_upnp_http_ok(&add_resp) {
        return Err(NetError::Signaling(
            "UPnP AddPortMapping SOAP call failed".to_string(),
        ));
    }

    // SOAP GetExternalIPAddress
    let ip_req = encode_upnp_get_external_ip_http(&ctrl_host, &ctrl_path, &service_type);
    let ip_resp = http_exchange(&ctrl_host_port, &ip_req, timeout).await?;
    let ext_ip = parse_upnp_external_ip_response(&ip_resp)
        .ok_or_else(|| NetError::Signaling("UPnP GetExternalIPAddress parse failed".to_string()))?;

    Ok(ActivePortMapping {
        protocol: PortMapProtocol::UpnpIgd,
        external_addr: SocketAddr::new(IpAddr::V4(ext_ip), ext_port),
        internal_port,
        leased_at_unix_secs: now_unix_secs,
        lease_duration_secs: lease_secs,
        upnp_control_url: Some(format!("http://{ctrl_host_port}{ctrl_path}")),
        upnp_service_type: Some(service_type),
        pcp_nonce: None,
    })
}

// ============================================================================
// 5. Event-Driven Port Mapper (Zero Periodic Standby SSDP Scanning)
// ============================================================================

/// Gateway endpoints and timing configuration for [`EventDrivenPortMapper`].
#[derive(Debug, Clone)]
pub struct PortMapGatewayConfig {
    pub pcp_natpmp_gateway: Option<SocketAddr>,
    pub ssdp_target: Option<SocketAddr>,
    pub local_lan_ip: Ipv4Addr,
    pub requested_external_port: u16,
    pub lease_duration_secs: u32,
    pub request_timeout_ms: u64,
}

impl PortMapGatewayConfig {
    pub const fn new(local_lan_ip: Ipv4Addr, gateway_ip: Option<Ipv4Addr>) -> Self {
        let pcp_gw = match gateway_ip {
            Some(ip) => Some(SocketAddr::new(IpAddr::V4(ip), DEFAULT_NATPMP_PCP_PORT)),
            None => None,
        };
        Self {
            pcp_natpmp_gateway: pcp_gw,
            ssdp_target: Some(SSDP_MULTICAST_V4),
            local_lan_ip,
            requested_external_port: 0,
            lease_duration_secs: DEFAULT_PORT_MAP_LEASE_SECS,
            request_timeout_ms: 250,
        }
    }
}

/// Strictly event-driven Tier 2 port mapper (`PCP -> NAT-PMP -> UPnP-IGD`).
///
/// Obeys Zero-Overhead standby rules:
/// - **ZERO** periodic background SSDP scanning during standby.
/// - Refreshes **ONLY** on initial activation, explicit [`Self::on_network_interface_changed`],
///   or when the active lease reaches `>= 75%` of its duration.
#[derive(Debug, Clone)]
pub struct EventDrivenPortMapper {
    config: PortMapGatewayConfig,
    active: Option<ActivePortMapping>,
    interface_changed: bool,
    refresh_count: u64,
}

impl EventDrivenPortMapper {
    pub const fn new(config: PortMapGatewayConfig) -> Self {
        Self {
            config,
            active: None,
            interface_changed: true, // initial event on startup
            refresh_count: 0,
        }
    }

    /// Marks the local network interface as changed (e.g., Link Up / IP Change / Wi-Fi <-> 5G),
    /// scheduling an event-driven port-mapping refresh on the next `refresh_if_needed` call.
    pub fn on_network_interface_changed(&mut self, new_local_ip: Ipv4Addr) {
        self.config.local_lan_ip = new_local_ip;
        self.interface_changed = true;
    }

    /// Returns `true` ONLY if a network interface change occurred or the active lease is at >= 75%.
    #[inline]
    pub const fn needs_refresh(&self, now_unix_secs: u64) -> bool {
        if self.interface_changed {
            return true;
        }
        match &self.active {
            Some(mapping) => mapping.is_renewal_due(now_unix_secs),
            None => false,
        }
    }

    #[inline]
    pub const fn active_mapping(&self) -> Option<&ActivePortMapping> {
        self.active.as_ref()
    }

    #[inline]
    pub const fn refresh_count(&self) -> u64 {
        self.refresh_count
    }

    /// Performs an event-driven refresh ONLY when [`Self::needs_refresh`] is `true`.
    /// Tries protocols in strict §3.3.2 priority order: **PCP -> NAT-PMP -> UPnP-IGD**.
    ///
    /// Returns `Ok(Some(&ActivePortMapping))` if a mapping is active, or `Ok(None)` if no refresh
    /// was needed and no mapping exists (zero network traffic emitted).
    pub async fn refresh_if_needed(
        &mut self,
        internal_port: u16,
        now_unix_secs: u64,
    ) -> Result<Option<&ActivePortMapping>, NetError> {
        if !self.needs_refresh(now_unix_secs) {
            return Ok(self.active.as_ref());
        }

        self.interface_changed = false;
        self.refresh_count = self.refresh_count.saturating_add(1);

        let timeout = Duration::from_millis(self.config.request_timeout_ms.max(25));
        let req_ext_port = if self.config.requested_external_port != 0 {
            self.config.requested_external_port
        } else {
            internal_port
        };
        let lease = self.config.lease_duration_secs;
        let mut last_err = None;

        // 1. PCP (RFC 6887)
        if let Some(gw) = self.config.pcp_natpmp_gateway {
            match request_pcp_mapping(
                gw,
                IpAddr::V4(self.config.local_lan_ip),
                internal_port,
                req_ext_port,
                lease,
                timeout,
                now_unix_secs,
            )
            .await
            {
                Ok(mapping) => {
                    self.active = Some(mapping);
                    return Ok(self.active.as_ref());
                }
                Err(err) => {
                    tracing::debug!(error = %err, "PCP port mapping unavailable, trying NAT-PMP");
                }
            }

            // 2. NAT-PMP (RFC 6886)
            match request_natpmp_mapping(
                gw,
                internal_port,
                req_ext_port,
                lease,
                timeout,
                now_unix_secs,
            )
            .await
            {
                Ok(mapping) => {
                    self.active = Some(mapping);
                    return Ok(self.active.as_ref());
                }
                Err(err) => {
                    tracing::debug!(error = %err, "NAT-PMP port mapping unavailable, trying UPnP-IGD");
                    last_err = Some(err);
                }
            }
        }

        // 3. UPnP-IGD (SSDP + SOAP AddPortMapping)
        if let Some(ssdp) = self.config.ssdp_target {
            match request_upnp_igd_mapping(
                ssdp,
                self.config.local_lan_ip,
                internal_port,
                req_ext_port,
                lease,
                timeout,
                now_unix_secs,
            )
            .await
            {
                Ok(mapping) => {
                    self.active = Some(mapping);
                    return Ok(self.active.as_ref());
                }
                Err(err) => {
                    tracing::debug!(error = %err, "UPnP-IGD port mapping unavailable");
                    last_err = Some(err);
                }
            }
        }

        Err(last_err.unwrap_or_else(|| {
            NetError::Signaling("no port-mapping gateway configured".to_string())
        }))
    }

    /// Gracefully deletes the currently active port mapping on daemon exit.
    pub async fn release_mapping(&mut self) -> Result<(), NetError> {
        let Some(active) = self.active.take() else {
            return Ok(());
        };
        let timeout = Duration::from_millis(self.config.request_timeout_ms.max(25));

        match active.protocol {
            PortMapProtocol::Pcp => {
                if let Some(gw) = self.config.pcp_natpmp_gateway {
                    let bind_addr = if gw.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
                    let sock = UdpSocket::bind(bind_addr).await?;
                    let req = PcpMapRequest {
                        lifetime_secs: 0,
                        client_ip: IpAddr::V4(self.config.local_lan_ip),
                        nonce: active.pcp_nonce.unwrap_or([0u8; 12]),
                        internal_port: active.internal_port,
                        suggested_external_port: 0,
                        suggested_external_ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                    };
                    let _ = sock.send_to(&encode_pcp_map_request(&req), gw).await;
                }
            }
            PortMapProtocol::NatPmp => {
                if let Some(gw) = self.config.pcp_natpmp_gateway {
                    let sock = UdpSocket::bind("0.0.0.0:0").await?;
                    let req = encode_natpmp_map_udp_request(active.internal_port, 0, 0);
                    let _ = sock.send_to(&req, gw).await;
                }
            }
            PortMapProtocol::UpnpIgd => {
                if let (Some(ctrl_url), Some(stype)) =
                    (active.upnp_control_url.as_deref(), active.upnp_service_type.as_deref())
                {
                    if let Some((host_hdr, host_port, path)) = parse_http_url(ctrl_url) {
                        let del = encode_upnp_delete_port_mapping_http(
                            &host_hdr,
                            &path,
                            stype,
                            active.external_addr.port(),
                        );
                        let _ = http_exchange(&host_port, &del, timeout).await;
                    }
                }
            }
        }
        Ok(())
    }
}
