use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rand::Rng;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::Mutex;
use zb_net::{
    AdaptiveFecCodec, CandidateKind, DplpmtudStateMachine, DscpClass, EventDrivenPortMapper,
    FecMode, FecPolicyInput, FullWaterfallConnector, HybridFecCodec, MAX_SYMMETRIC_DURATION_MS,
    MAX_SYMMETRIC_PROBE_BYTES, MAX_SYMMETRIC_SOCKETS, MAX_SYMMETRIC_TARGET_PORTS,
    MicrosecondPacer, MuxError, NatBehaviorType, NetCandidate, PMTUD_BASE_MTU, PMTUD_FALLBACK_MTU,
    PMTUD_MAX_MTU, PMTUD_STEP1_MTU, PacketPacer, PcpMapRequest, PcpMapResponse,
    PeerCandidateBundle, PmtudState, PortMapGatewayConfig, PortMapProtocol, RelayUpgradeScheduler,
    SinglePortMux, SymmetricPunchConfig, UPNP_SERVICE_WANIP_V1, UPNP_ST_IGD_V1,
    WaterfallConnector, decode_natpmp_ext_addr_response, decode_natpmp_map_udp_response,
    decode_pcp_map_response, encode_natpmp_ext_addr_request, encode_natpmp_map_udp_request,
    encode_pcp_map_request, encode_pcp_map_response, encode_ssdp_msearch,
    encode_upnp_add_port_mapping_http, encode_upnp_get_external_ip_http,
    estimate_linear_port_delta, is_global_unicast_ipv6, is_upnp_http_ok, parse_igd_control_url,
    parse_ssdp_location, parse_upnp_external_ip_response, punch_birthday_nat4_side,
    select_adaptive_fec,
};
use zb_proto::{
    ChannelId, DeviceId, MAX_VIDEO_SLICE_PAYLOAD, NetPathType, PacketSlot, ProtoError,
    RELAY_SILENT_UPGRADE_INTERVAL_SEC, WAN_RELAY_FALLBACK_TIMEOUT_MS,
};

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_millis() as u64
}

// ============================================================================
// Genuine In-Process UDP NAT / SPI Firewall / Relay Simulators (Real Sockets)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SimConeFilter {
    /// Full Cone NAT1: once internal peer sent ANY outbound packet, allow inbound from anyone.
    FullConeNat1,
    /// Address-Restricted NAT2: allow inbound iff internal peer sent outbound to peer's WAN IP.
    AddrRestrictedNat2,
    /// Port-Restricted NAT3 / IPv6 SPI: allow inbound iff internal peer sent outbound to exact
    /// `(peer_wan_ip, peer_wan_port)`.
    PortRestrictedOrSpi,
    /// UPnP / PCP / NAT-PMP Port-Mapped: allows unsolicited inbound once mapping rule is active.
    PortMappedActive,
}

/// Real two-socket UDP NAT / SPI firewall simulator:
/// `peer_sock <--UDP--> [lan_sock | NAT filter table | wan_sock] <--UDP--> remote_nat.wan_sock`.
struct SimConeNatRouter {
    lan_addr: SocketAddr,
    wan_addr: SocketAddr,
    dropped_inbound: Arc<AtomicUsize>,
    port_map_enabled: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl SimConeNatRouter {
    async fn spawn(
        bind_ip: IpAddr,
        filter: SimConeFilter,
        peer_local_addr: SocketAddr,
        remote_wan_addr: Arc<Mutex<Option<SocketAddr>>>,
    ) -> Self {
        let lan_sock = Arc::new(
            UdpSocket::bind(SocketAddr::new(bind_ip, 0))
                .await
                .expect("bind nat lan sock"),
        );
        let wan_sock = Arc::new(
            UdpSocket::bind(SocketAddr::new(bind_ip, 0))
                .await
                .expect("bind nat wan sock"),
        );
        let lan_addr = lan_sock.local_addr().expect("lan addr");
        let wan_addr = wan_sock.local_addr().expect("wan addr");
        let dropped_inbound = Arc::new(AtomicUsize::new(0));
        let port_map_enabled = Arc::new(AtomicBool::new(filter == SimConeFilter::PortMappedActive));

        let dropped_clone = Arc::clone(&dropped_inbound);
        let pm_clone = Arc::clone(&port_map_enabled);
        let lan_c = Arc::clone(&lan_sock);
        let wan_c = Arc::clone(&wan_sock);

        let task = tokio::spawn(async move {
            let mut has_sent_outbound = false;
            let mut allowed_ips: HashSet<IpAddr> = HashSet::new();
            let mut allowed_addrs: HashSet<SocketAddr> = HashSet::new();
            let mut lan_buf = [0u8; 2048];
            let mut wan_buf = [0u8; 2048];

            loop {
                tokio::select! {
                    res = lan_c.recv_from(&mut lan_buf) => {
                        let Ok((n, src)) = res else { break; };
                        if src != peer_local_addr {
                            continue;
                        }
                        if let Some(dst_wan) = *remote_wan_addr.lock().await {
                            has_sent_outbound = true;
                            allowed_ips.insert(dst_wan.ip());
                            allowed_addrs.insert(dst_wan);
                            let _ = wan_c.send_to(&lan_buf[..n], dst_wan).await;
                        }
                    }
                    res = wan_c.recv_from(&mut wan_buf) => {
                        let Ok((n, src_wan)) = res else { break; };
                        let permitted = if pm_clone.load(Ordering::Relaxed) {
                            true
                        } else {
                            match filter {
                                SimConeFilter::FullConeNat1 => has_sent_outbound,
                                SimConeFilter::AddrRestrictedNat2 => allowed_ips.contains(&src_wan.ip()),
                                SimConeFilter::PortRestrictedOrSpi => allowed_addrs.contains(&src_wan),
                                SimConeFilter::PortMappedActive => true,
                            }
                        };
                        if permitted {
                            let _ = lan_c.send_to(&wan_buf[..n], peer_local_addr).await;
                        } else {
                            dropped_clone.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
        });

        Self {
            lan_addr,
            wan_addr,
            dropped_inbound,
            port_map_enabled,
            task,
        }
    }

    fn enable_port_mapping(&self) {
        self.port_map_enabled.store(true, Ordering::Relaxed);
    }

    fn dropped_count(&self) -> usize {
        self.dropped_inbound.load(Ordering::Relaxed)
    }
}

impl Drop for SimConeNatRouter {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Finds a base port on `127.0.0.1` where `count` linear-delta ports (`base + k * delta`)
/// can all be bound cleanly as real UDP sockets.
async fn allocate_linear_delta_sockets(delta: i16, count: usize) -> (u16, Vec<Arc<UdpSocket>>) {
    let mut rng = rand::thread_rng();
    for _ in 0..200 {
        let base: u16 = rng.gen_range(24_000..52_000);
        let mut socks = Vec::with_capacity(count);
        let mut ok = true;
        for k in 1..=count {
            let port = ((base as i32) + (k as i32) * (delta as i32)) as u16;
            match UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)).await {
                Ok(s) => socks.push(Arc::new(s)),
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            return (base, socks);
        }
    }
    panic!("failed to allocate {count} linear-delta UDP sockets on loopback");
}

/// Allocates `count` real random UDP sockets on `127.0.0.1` inside a carrier CGNAT subscriber
/// port block `[pool_lo, pool_hi]` (length `pool_size`).
async fn allocate_random_pool_sockets(
    pool_size: u16,
    count: usize,
) -> (u16, u16, Vec<Arc<UdpSocket>>) {
    let mut rng = rand::thread_rng();
    for _ in 0..40 {
        let pool_lo: u16 = rng.gen_range(25_000..(60_000 - pool_size));
        let pool_hi: u16 = pool_lo + pool_size - 1;
        let mut used = HashSet::with_capacity(count);
        let mut socks = Vec::with_capacity(count);
        let mut attempts = 0usize;
        while socks.len() < count && attempts < count * 8 {
            attempts += 1;
            let port = rng.gen_range(pool_lo..=pool_hi);
            if !used.insert(port) {
                continue;
            }
            if let Ok(s) =
                UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)).await
            {
                socks.push(Arc::new(s));
            }
        }
        if socks.len() == count {
            return (pool_lo, pool_hi, socks);
        }
    }
    panic!("failed to allocate {count} random-pool UDP sockets on loopback");
}

/// Spawns a real multi-port Symmetric NAT4 router connected to a Port-Restricted NAT3 peer.
///
/// - NAT4 receives outbound packets from `Client` sockets on `nat4_lan_gw` (`127.0.0.1:0`),
///   dynamically binds each new `Client` local socket to the next pre-allocated real external port
///   `ext_socks[i]`, and forwards toward `host_nat3_sock` through NAT3's Port-Restricted gate!
/// - NAT3's Port-Restricted gate DROPS every inbound packet from `ext_port` UNTIL `host_nat3_sock`
///   has genuinely sent an outbound probe packet to `127.0.0.1:ext_port`!
struct SimNat4ToNat3Fabric {
    nat4_lan_gw: SocketAddr,
    nat3_dropped_unsolicited: Arc<AtomicUsize>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl SimNat4ToNat3Fabric {
    async fn spawn(host_nat3_addr: SocketAddr, ext_socks: Vec<Arc<UdpSocket>>) -> Self {
        let nat4_lan_sock = Arc::new(
            UdpSocket::bind("127.0.0.1:0")
                .await
                .expect("bind nat4 lan gw"),
        );
        let nat4_lan_gw = nat4_lan_sock.local_addr().expect("nat4 lan gw addr");
        let nat3_allowed_ports: Arc<Mutex<HashSet<u16>>> = Arc::new(Mutex::new(HashSet::new()));
        let nat3_dropped = Arc::new(AtomicUsize::new(0));
        let ext_to_client: Arc<Mutex<HashMap<u16, SocketAddr>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let client_to_ext: Arc<Mutex<HashMap<SocketAddr, usize>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let mut tasks = Vec::with_capacity(ext_socks.len() + 1);

        // Listener task for each real external NAT4 port socket:
        // receives Host (NAT3) probes hitting `127.0.0.1:ext_port`.
        for ext_sock in &ext_socks {
            let sock = Arc::clone(ext_sock);
            let ext_port = sock.local_addr().expect("ext addr").port();
            let lan_tx = Arc::clone(&nat4_lan_sock);
            let allowed = Arc::clone(&nat3_allowed_ports);
            let map = Arc::clone(&ext_to_client);
            tasks.push(tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                loop {
                    let Ok((n, src)) = sock.recv_from(&mut buf).await else {
                        break;
                    };
                    if src != host_nat3_addr {
                        continue;
                    }
                    // Host (NAT3) just transmitted outbound to `ext_port` -> opens NAT3 pinhole!
                    allowed.lock().await.insert(ext_port);
                    // NAT4 symmetric table check: forward inbound only if a client socket mapped `ext_port`.
                    let maybe_client = map.lock().await.get(&ext_port).copied();
                    if let Some(client_local) = maybe_client {
                        let _ = lan_tx.send_to(&buf[..n], client_local).await;
                    }
                }
            }));
        }

        // Outbound NAT4 task: Client sockets -> nat4_lan_gw -> ext_socks[k] -> (NAT3 filter) -> Host.
        let lan_rx = Arc::clone(&nat4_lan_sock);
        let allowed_out = Arc::clone(&nat3_allowed_ports);
        let dropped_out = Arc::clone(&nat3_dropped);
        let ext_to_client_out = Arc::clone(&ext_to_client);
        let client_to_ext_out = Arc::clone(&client_to_ext);
        tasks.push(tokio::spawn(async move {
            let mut next_slot = 0usize;
            let mut buf = [0u8; 2048];
            loop {
                let Ok((n, client_local)) = lan_rx.recv_from(&mut buf).await else {
                    break;
                };
                let slot_idx = {
                    let mut c2e = client_to_ext_out.lock().await;
                    if let Some(&idx) = c2e.get(&client_local) {
                        idx
                    } else if next_slot < ext_socks.len() {
                        let idx = next_slot;
                        next_slot += 1;
                        c2e.insert(client_local, idx);
                        let ext_port = ext_socks[idx].local_addr().expect("ext addr").port();
                        ext_to_client_out.lock().await.insert(ext_port, client_local);
                        idx
                    } else {
                        continue;
                    }
                };
                let ext_sock = &ext_socks[slot_idx];
                let ext_port = ext_sock.local_addr().expect("ext port").port();
                // Enforce Port-Restricted NAT3 inbound filter on Host's side!
                if allowed_out.lock().await.contains(&ext_port) {
                    let _ = ext_sock.send_to(&buf[..n], host_nat3_addr).await;
                } else {
                    dropped_out.fetch_add(1, Ordering::Relaxed);
                }
            }
        }));

        Self {
            nat4_lan_gw,
            nat3_dropped_unsolicited: nat3_dropped,
            tasks,
        }
    }

    fn nat3_dropped_count(&self) -> usize {
        self.nat3_dropped_unsolicited.load(Ordering::Relaxed)
    }
}

impl Drop for SimNat4ToNat3Fabric {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

// ============================================================================
// NAT-T01: Dual IPv6 + Stateful SPI Firewall -> WanIpv6Direct (<= 250 ms)
// ============================================================================

#[tokio::test]
async fn nat_t01_dual_ipv6_stateful_spi_firewall() {
    // 1. Strict Global Unicast IPv6 2000::/3 filter checks (excluding link-local & ULA).
    assert!(is_global_unicast_ipv6("2001:db8::1".parse().unwrap()));
    assert!(is_global_unicast_ipv6("240e:390:1234::42".parse().unwrap()));
    assert!(is_global_unicast_ipv6("3fff::1".parse().unwrap()));
    assert!(!is_global_unicast_ipv6("fe80::1".parse().unwrap())); // link-local
    assert!(!is_global_unicast_ipv6("fc00::1".parse().unwrap())); // ULA
    assert!(!is_global_unicast_ipv6("fd12:3456::1".parse().unwrap())); // ULA
    assert!(!is_global_unicast_ipv6("::1".parse().unwrap())); // loopback
    assert!(!is_global_unicast_ipv6("::".parse().unwrap())); // unspecified
    assert!(!is_global_unicast_ipv6("ff02::1".parse().unwrap())); // multicast

    // Verify default production FullWaterfallConnector (allow_loopback_ipv6_for_sim == false)
    // strictly rejects link-local, ULA, and loopback IPv6 candidates from Tier 1.
    let prod_v6_sock = UdpSocket::bind("[::1]:0").await.unwrap();
    let prod_conn = FullWaterfallConnector::new(false, NatBehaviorType::OpenInternet)
        .with_timeouts(20, 80);
    let non_global_bundle = PeerCandidateBundle {
        peer_id: DeviceId([0x09; 16]),
        nat_type: NatBehaviorType::OpenInternet,
        nat_port_delta: 0,
        candidates: vec![
            NetCandidate {
                candidate_id: 1,
                kind: CandidateKind::Ipv6Global,
                addr: SocketAddr::new(IpAddr::V6("fe80::1".parse().unwrap()), 47990),
                priority: 1000,
            },
            NetCandidate {
                candidate_id: 2,
                kind: CandidateKind::Ipv6Global,
                addr: SocketAddr::new(IpAddr::V6("fc00::1".parse().unwrap()), 47990),
                priority: 1000,
            },
            NetCandidate {
                candidate_id: 3,
                kind: CandidateKind::Ipv6Global,
                addr: prod_v6_sock.local_addr().unwrap(),
                priority: 1000,
            },
        ],
        punch_start_unix_ms: 0,
        punch_key: [0x11; 32],
        session_token: 0xAA01_9999,
        relay_addr: None,
    };
    assert!(
        prod_conn
            .connect_waterfall_on_socket(&prod_v6_sock, &non_global_bundle)
            .await
            .is_err(),
        "production Tier 1 MUST filter out link-local, ULA, and loopback IPv6 candidates"
    );

    // 2. Real dual Stateful IPv6 SPI firewalls over `[::1]:0` UDP sockets.
    let host_sock = UdpSocket::bind("[::1]:0").await.expect("bind host v6");
    let client_sock = UdpSocket::bind("[::1]:0").await.expect("bind client v6");

    let host_remote_wan = Arc::new(Mutex::new(None));
    let client_remote_wan = Arc::new(Mutex::new(None));

    let spi_host = SimConeNatRouter::spawn(
        IpAddr::V6(Ipv6Addr::LOCALHOST),
        SimConeFilter::PortRestrictedOrSpi,
        host_sock.local_addr().unwrap(),
        Arc::clone(&host_remote_wan),
    )
    .await;
    let spi_client = SimConeNatRouter::spawn(
        IpAddr::V6(Ipv6Addr::LOCALHOST),
        SimConeFilter::PortRestrictedOrSpi,
        client_sock.local_addr().unwrap(),
        Arc::clone(&client_remote_wan),
    )
    .await;

    *host_remote_wan.lock().await = Some(spi_client.wan_addr);
    *client_remote_wan.lock().await = Some(spi_host.wan_addr);

    // Prove SPI firewall genuinely drops unsolicited inbound IPv6 traffic before pinholing.
    let probe_unsolicited = UdpSocket::bind("[::1]:0").await.unwrap();
    probe_unsolicited
        .send_to(b"unsolicited-v6", spi_host.wan_addr)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;
    assert!(
        spi_host.dropped_count() >= 1,
        "IPv6 SPI firewall MUST drop unsolicited inbound packets"
    );

    let punch_key = [0x11u8; 32];
    let session_token = 0xAA01_0001u32;

    let host_bundle = PeerCandidateBundle {
        peer_id: DeviceId([0x02; 16]),
        nat_type: NatBehaviorType::OpenInternet,
        nat_port_delta: 0,
        candidates: vec![
            // Include non-routable link-local & ULA noise to confirm only valid candidate wins.
            NetCandidate {
                candidate_id: 90,
                kind: CandidateKind::Ipv6Global,
                addr: SocketAddr::new(IpAddr::V6("fe80::1234".parse().unwrap()), 47990),
                priority: 9999,
            },
            NetCandidate {
                candidate_id: 91,
                kind: CandidateKind::Ipv6Global,
                addr: SocketAddr::new(IpAddr::V6("fd00::1234".parse().unwrap()), 47990),
                priority: 9998,
            },
            NetCandidate {
                candidate_id: 1,
                kind: CandidateKind::Ipv6Global,
                addr: spi_host.lan_addr,
                priority: 1000,
            },
        ],
        punch_start_unix_ms: 0,
        punch_key,
        session_token,
        relay_addr: None,
    };

    let client_bundle = PeerCandidateBundle {
        peer_id: DeviceId([0x01; 16]),
        nat_type: NatBehaviorType::OpenInternet,
        nat_port_delta: 0,
        candidates: vec![NetCandidate {
            candidate_id: 2,
            kind: CandidateKind::Ipv6Global,
            addr: spi_client.lan_addr,
            priority: 1000,
        }],
        punch_start_unix_ms: 0,
        punch_key,
        session_token,
        relay_addr: None,
    };

    let host_conn = FullWaterfallConnector::new(true, NatBehaviorType::OpenInternet)
        .with_bind_ip(IpAddr::V6(Ipv6Addr::LOCALHOST))
        .with_loopback_ipv6_sim(true);
    let client_conn = FullWaterfallConnector::new(false, NatBehaviorType::OpenInternet)
        .with_bind_ip(IpAddr::V6(Ipv6Addr::LOCALHOST))
        .with_loopback_ipv6_sim(true);

    let start = Instant::now();
    let (h_res, c_res) = tokio::join!(
        host_conn.connect_waterfall_on_socket(&host_sock, &host_bundle),
        client_conn.connect_waterfall_on_socket(&client_sock, &client_bundle),
    );
    let elapsed_ms = start.elapsed().as_millis();

    let h_out = h_res.expect("NAT-T01 host IPv6 pinhole must succeed");
    let c_out = c_res.expect("NAT-T01 client IPv6 pinhole must succeed");

    assert_eq!(h_out.path_type, NetPathType::WanIpv6Direct);
    assert_eq!(c_out.path_type, NetPathType::WanIpv6Direct);
    assert!(
        elapsed_ms <= 250,
        "NAT-T01 IPv6 SPI pinholing took {elapsed_ms} ms (> 250 ms SLA)"
    );
}

// ============================================================================
// NAT-T02: UPnP / NAT-PMP / PCP Port-Map -> WanPortMapDirect (<= 350 ms)
// ============================================================================

#[tokio::test]
async fn nat_t02_upnp_natpmp_pcp_port_map_direct() {
    // Part A: Real mock PCP (RFC 6887) gateway + event-driven 75% lease & zero standby scan test.
    let pcp_gw = UdpSocket::bind("127.0.0.1:0").await.expect("bind pcp gw");
    let pcp_gw_addr = pcp_gw.local_addr().unwrap();
    let pcp_requests = Arc::new(AtomicUsize::new(0));
    let pcp_req_clone = Arc::clone(&pcp_requests);

    let pcp_srv = tokio::spawn(async move {
        let mut buf = [0u8; 256];
        while let Ok((n, src)) = pcp_gw.recv_from(&mut buf).await {
            if n >= 60 && buf[0] == 2 && buf[1] == 1 {
                pcp_req_clone.fetch_add(1, Ordering::Relaxed);
                let mut nonce = [0u8; 12];
                nonce.copy_from_slice(&buf[24..36]);
                let internal_port = u16::from_be_bytes([buf[40], buf[41]]);
                let lifetime = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
                let resp = PcpMapResponse {
                    result_code: 0,
                    lifetime_secs: lifetime,
                    epoch_secs: 42,
                    nonce,
                    protocol: 17,
                    internal_port,
                    assigned_external_port: 47990,
                    assigned_external_ip: IpAddr::V4(Ipv4Addr::new(198, 51, 100, 77)),
                };
                let wire = encode_pcp_map_response(&resp);
                let _ = pcp_gw.send_to(&wire, src).await;
            }
        }
    });

    let mut cfg = PortMapGatewayConfig::new(Ipv4Addr::new(192, 168, 1, 10), None);
    cfg.pcp_natpmp_gateway = Some(pcp_gw_addr);
    cfg.ssdp_target = None;
    cfg.lease_duration_secs = 1000;
    let mut mapper = EventDrivenPortMapper::new(cfg);

    // Startup event maps immediately via PCP.
    let m1 = mapper
        .refresh_if_needed(47990, 10_000)
        .await
        .expect("pcp map")
        .expect("active mapping")
        .clone();
    assert_eq!(m1.protocol, PortMapProtocol::Pcp);
    assert_eq!(m1.external_addr.port(), 47990);
    assert_eq!(pcp_requests.load(Ordering::Relaxed), 1);

    // Standby check at 74% lease (740s elapsed): MUST NOT emit any network request!
    assert!(!mapper.needs_refresh(10_740));
    let _ = mapper.refresh_if_needed(47990, 10_740).await.unwrap();
    assert_eq!(
        pcp_requests.load(Ordering::Relaxed),
        1,
        "standby polling below 75% lease MUST perform zero network traffic"
    );

    // At 75% lease (750s elapsed): triggers renewal!
    assert!(mapper.needs_refresh(10_750));
    let _ = mapper.refresh_if_needed(47990, 10_750).await.unwrap();
    assert_eq!(pcp_requests.load(Ordering::Relaxed), 2);

    // Network interface change immediately triggers refresh even at 1% lease!
    mapper.on_network_interface_changed(Ipv4Addr::new(192, 168, 2, 20));
    assert!(mapper.needs_refresh(10_760));
    let _ = mapper.refresh_if_needed(47990, 10_760).await.unwrap();
    assert_eq!(pcp_requests.load(Ordering::Relaxed), 3);

    pcp_srv.abort();

    // Part A2: Real mock NAT-PMP (RFC 6886) gateway fallback when PCP is rejected/unsupported.
    let natpmp_gw = UdpSocket::bind("127.0.0.1:0").await.expect("bind natpmp gw");
    let natpmp_gw_addr = natpmp_gw.local_addr().unwrap();
    let natpmp_srv = tokio::spawn(async move {
        let mut buf = [0u8; 256];
        while let Ok((n, src)) = natpmp_gw.recv_from(&mut buf).await {
            if n >= 60 && buf[0] == 2 {
                // Reject PCP with unsupported-version result code 1 so mapper falls back to NAT-PMP.
                let mut err_resp = [0u8; 60];
                err_resp[0] = 2;
                err_resp[1] = 0x81;
                err_resp[3] = 1;
                err_resp[24..36].copy_from_slice(&buf[24..36]);
                let _ = natpmp_gw.send_to(&err_resp, src).await;
            } else if n == 2 && buf[0] == 0 && buf[1] == 0 {
                // NAT-PMP external address response
                let resp = [0u8, 128, 0, 0, 0, 0, 0, 10, 203, 0, 113, 55];
                let _ = natpmp_gw.send_to(&resp, src).await;
            } else if n == 12 && buf[0] == 0 && buf[1] == 1 {
                // NAT-PMP UDP map response
                let mut resp = [0u8; 16];
                resp[0] = 0;
                resp[1] = 129;
                resp[8..10].copy_from_slice(&buf[4..6]);
                resp[10..12].copy_from_slice(&47992u16.to_be_bytes());
                resp[12..16].copy_from_slice(&buf[8..12]);
                let _ = natpmp_gw.send_to(&resp, src).await;
            }
        }
    });
    let mut natpmp_cfg = PortMapGatewayConfig::new(Ipv4Addr::new(192, 168, 1, 10), None);
    natpmp_cfg.pcp_natpmp_gateway = Some(natpmp_gw_addr);
    natpmp_cfg.ssdp_target = None;
    let mut natpmp_mapper = EventDrivenPortMapper::new(natpmp_cfg);
    let m_pmp = natpmp_mapper
        .refresh_if_needed(47990, 15_000)
        .await
        .expect("NAT-PMP fallback must succeed")
        .expect("active NAT-PMP mapping")
        .clone();
    assert_eq!(m_pmp.protocol, PortMapProtocol::NatPmp);
    assert_eq!(
        m_pmp.external_addr,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 55)), 47992)
    );
    natpmp_srv.abort();

    // Part B: Real mock UPnP-IGD (SSDP + HTTP XML + SOAP AddPortMapping + GetExternalIPAddress)
    // activating a real port-mapped router for Host while Client connects from behind strict NAT4!
    let host_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let client_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();

    let host_remote_wan = Arc::new(Mutex::new(None));
    let client_remote_wan = Arc::new(Mutex::new(None));

    // Host router starts WITHOUT port mapping enabled until UPnP AddPortMapping activates it!
    let nat_host = SimConeNatRouter::spawn(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        SimConeFilter::PortRestrictedOrSpi,
        host_sock.local_addr().unwrap(),
        Arc::clone(&host_remote_wan),
    )
    .await;
    let nat_client = SimConeNatRouter::spawn(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        SimConeFilter::PortRestrictedOrSpi,
        client_sock.local_addr().unwrap(),
        Arc::clone(&client_remote_wan),
    )
    .await;

    *host_remote_wan.lock().await = Some(nat_client.wan_addr);
    *client_remote_wan.lock().await = Some(nat_host.wan_addr);

    // Spawn real mock UPnP-IGD SSDP + HTTP SOAP server.
    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let ssdp_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let ssdp_addr = ssdp_sock.local_addr().unwrap();

    let ssdp_task = tokio::spawn(async move {
        let mut buf = [0u8; 1024];
        if let Ok((n, src)) = ssdp_sock.recv_from(&mut buf).await {
            let req = String::from_utf8_lossy(&buf[..n]);
            if req.contains("M-SEARCH") {
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nST: {UPNP_ST_IGD_V1}\r\nLOCATION: http://{http_addr}/rootDesc.xml\r\n\r\n"
                );
                let _ = ssdp_sock.send_to(resp.as_bytes(), src).await;
            }
        }
    });

    let mapped_ext_port = nat_host.wan_addr.port();
    let nat_host_pm_flag = Arc::clone(&nat_host.port_map_enabled);
    let http_task = tokio::spawn(async move {
        for _ in 0..3 {
            let Ok((mut stream, _)) = http_listener.accept().await else {
                break;
            };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let resp = if req.starts_with("GET /rootDesc.xml") {
                let xml = format!(
                    "<root><service><serviceType>{UPNP_SERVICE_WANIP_V1}</serviceType>\
                     <controlURL>/ctl/IPConn</controlURL></service></root>"
                );
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{xml}",
                    xml.len()
                )
            } else if req.contains("AddPortMapping") {
                // Activate the real port mapping rule on the simulated router!
                nat_host_pm_flag.store(true, Ordering::Relaxed);
                let body = "<s:Envelope><s:Body><u:AddPortMappingResponse/></s:Body></s:Envelope>";
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            } else if req.contains("GetExternalIPAddress") {
                let body = "<s:Envelope><s:Body><u:GetExternalIPAddressResponse>\
                            <NewExternalIPAddress>127.0.0.1</NewExternalIPAddress>\
                            </u:GetExternalIPAddressResponse></s:Body></s:Envelope>";
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            } else {
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_string()
            };
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });

    let mut upnp_cfg = PortMapGatewayConfig::new(Ipv4Addr::LOCALHOST, None);
    upnp_cfg.pcp_natpmp_gateway = None;
    upnp_cfg.ssdp_target = Some(ssdp_addr);
    upnp_cfg.requested_external_port = mapped_ext_port;
    let mut upnp_mapper = EventDrivenPortMapper::new(upnp_cfg);

    let start = Instant::now();
    let upnp_active = upnp_mapper
        .refresh_if_needed(host_sock.local_addr().unwrap().port(), 20_000)
        .await
        .expect("UPnP-IGD mapping must succeed")
        .expect("active UPnP mapping")
        .clone();
    assert_eq!(upnp_active.protocol, PortMapProtocol::UpnpIgd);
    assert_eq!(upnp_active.external_addr.port(), mapped_ext_port);
    nat_host.enable_port_mapping();

    // Now Client (behind strict NAT4!) connects via Host's Tier 2 `PortMapped` candidate!
    let punch_key = [0x22u8; 32];
    let session_token = 0xAA02_0002u32;

    let host_bundle = PeerCandidateBundle {
        peer_id: DeviceId([0x22; 16]),
        nat_type: NatBehaviorType::SymmetricRandomNat4,
        nat_port_delta: 0,
        candidates: vec![NetCandidate {
            candidate_id: 1,
            kind: CandidateKind::PortMapped,
            addr: nat_host.lan_addr,
            priority: 2000,
        }],
        punch_start_unix_ms: 0,
        punch_key,
        session_token,
        relay_addr: None,
    };
    let client_bundle = PeerCandidateBundle {
        peer_id: DeviceId([0x21; 16]),
        nat_type: NatBehaviorType::PortRestrictedNat3,
        nat_port_delta: 0,
        candidates: vec![NetCandidate {
            candidate_id: 2,
            kind: CandidateKind::PortMapped,
            addr: nat_client.lan_addr,
            priority: 2000,
        }],
        punch_start_unix_ms: 0,
        punch_key,
        session_token,
        relay_addr: None,
    };

    let host_conn = FullWaterfallConnector::new(true, NatBehaviorType::PortRestrictedNat3)
        .with_bind_ip(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let client_conn = FullWaterfallConnector::new(false, NatBehaviorType::SymmetricRandomNat4)
        .with_bind_ip(IpAddr::V4(Ipv4Addr::LOCALHOST));

    let (h_res, c_res) = tokio::join!(
        host_conn.connect_waterfall_on_socket(&host_sock, &host_bundle),
        client_conn.connect_waterfall_on_socket(&client_sock, &client_bundle),
    );
    let elapsed_ms = start.elapsed().as_millis();

    let h_out = h_res.expect("NAT-T02 host must succeed");
    let c_out = c_res.expect("NAT-T02 client must succeed");
    assert_eq!(h_out.path_type, NetPathType::WanPortMapDirect);
    assert_eq!(c_out.path_type, NetPathType::WanPortMapDirect);
    assert!(
        elapsed_ms <= 350,
        "NAT-T02 UPnP + PortMapDirect took {elapsed_ms} ms (> 350 ms SLA)"
    );

    ssdp_task.abort();
    http_task.abort();
}

// ============================================================================
// NAT-T03 (Dual NAT1), NAT-T04 (NAT2 + NAT3), NAT-T05 (Dual NAT3 Multi-Run)
// ============================================================================

async fn run_cone_nat_pair(
    host_filter: SimConeFilter,
    host_nat: NatBehaviorType,
    client_filter: SimConeFilter,
    client_nat: NatBehaviorType,
    session_token: u32,
) -> (NetPathType, NetPathType) {
    let host_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let client_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();

    let host_remote_wan = Arc::new(Mutex::new(None));
    let client_remote_wan = Arc::new(Mutex::new(None));

    let nat_host = SimConeNatRouter::spawn(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        host_filter,
        host_sock.local_addr().unwrap(),
        Arc::clone(&host_remote_wan),
    )
    .await;
    let nat_client = SimConeNatRouter::spawn(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        client_filter,
        client_sock.local_addr().unwrap(),
        Arc::clone(&client_remote_wan),
    )
    .await;

    *host_remote_wan.lock().await = Some(nat_client.wan_addr);
    *client_remote_wan.lock().await = Some(nat_host.wan_addr);

    let punch_key = [0x35u8; 32];
    let punch_start = unix_now_ms() + 25;

    let host_bundle = PeerCandidateBundle {
        peer_id: DeviceId([0x32; 16]),
        nat_type: client_nat,
        nat_port_delta: 0,
        candidates: vec![NetCandidate {
            candidate_id: 10,
            kind: CandidateKind::ServerReflexive,
            addr: nat_host.lan_addr,
            priority: 1000,
        }],
        punch_start_unix_ms: punch_start,
        punch_key,
        session_token,
        relay_addr: None,
    };

    let client_bundle = PeerCandidateBundle {
        peer_id: DeviceId([0x31; 16]),
        nat_type: host_nat,
        nat_port_delta: 0,
        candidates: vec![NetCandidate {
            candidate_id: 20,
            kind: CandidateKind::ServerReflexive,
            addr: nat_client.lan_addr,
            priority: 1000,
        }],
        punch_start_unix_ms: punch_start,
        punch_key,
        session_token,
        relay_addr: None,
    };

    let host_conn = FullWaterfallConnector::new(true, host_nat)
        .with_bind_ip(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let client_conn = FullWaterfallConnector::new(false, client_nat)
        .with_bind_ip(IpAddr::V4(Ipv4Addr::LOCALHOST));

    let (h_res, c_res) = tokio::join!(
        host_conn.connect_waterfall_on_socket(&host_sock, &host_bundle),
        client_conn.connect_waterfall_on_socket(&client_sock, &client_bundle),
    );

    let h_out = h_res.expect("host cone punch must succeed");
    let c_out = c_res.expect("client cone punch must succeed");
    (h_out.path_type, c_out.path_type)
}

#[tokio::test]
async fn nat_t03_dual_nat1_full_cone() {
    for run in 0..3u32 {
        let (hp, cp) = run_cone_nat_pair(
            SimConeFilter::FullConeNat1,
            NatBehaviorType::FullConeNat1,
            SimConeFilter::FullConeNat1,
            NatBehaviorType::FullConeNat1,
            0xAA03_0000 + run,
        )
        .await;
        assert_eq!(hp, NetPathType::WanStunConeP2p);
        assert_eq!(cp, NetPathType::WanStunConeP2p);
    }
}

#[tokio::test]
async fn nat_t04_nat2_addr_restricted_and_nat3_port_restricted() {
    let (hp, cp) = run_cone_nat_pair(
        SimConeFilter::AddrRestrictedNat2,
        NatBehaviorType::AddressRestrictedNat2,
        SimConeFilter::PortRestrictedOrSpi,
        NatBehaviorType::PortRestrictedNat3,
        0xAA04_0001,
    )
    .await;
    assert_eq!(hp, NetPathType::WanStunConeP2p);
    assert_eq!(cp, NetPathType::WanStunConeP2p);
}

#[tokio::test]
async fn nat_t05_dual_nat3_port_restricted_multi_run_zero_deadlock() {
    for run in 0..5u32 {
        let (hp, cp) = run_cone_nat_pair(
            SimConeFilter::PortRestrictedOrSpi,
            NatBehaviorType::PortRestrictedNat3,
            SimConeFilter::PortRestrictedOrSpi,
            NatBehaviorType::PortRestrictedNat3,
            0xAA05_0000 + run,
        )
        .await;
        assert_eq!(hp, NetPathType::WanStunConeP2p, "NAT-T05 run {run} host failed");
        assert_eq!(cp, NetPathType::WanStunConeP2p, "NAT-T05 run {run} client failed");
    }
}

// ============================================================================
// NAT-T06: NAT3 + Linear-Delta NAT4 -> WanSymmetricP2p (<= 16 probes)
// ============================================================================

#[tokio::test]
async fn nat_t06_nat3_and_linear_delta_nat4() {
    // Verify STUN 3-sample stride detection per §3.5.
    let delta: i16 = 2;
    assert_eq!(estimate_linear_port_delta(40_000, 40_002, 40_004), Some(2));
    assert_eq!(estimate_linear_port_delta(40_000, 40_001, 40_003), Some(2));
    assert_eq!(estimate_linear_port_delta(40_000, 51_234, 29_111), None);

    let host_nat3_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let client_nat4_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();

    // Allocate real sequential linear-delta ports: base + 1*delta, base + 2*delta, ...
    // Client's next NAT4 mapping lands on `base + 1*delta` (real UDP socket!).
    let (stun_base_port, ext_socks) = allocate_linear_delta_sockets(delta, 4).await;
    let fabric = SimNat4ToNat3Fabric::spawn(host_nat3_sock.local_addr().unwrap(), ext_socks).await;

    let punch_key = [0x66u8; 32];
    let session_token = 0xAA06_0006u32;
    let punch_start = unix_now_ms() + 20;

    // Host (NAT3) knows Client's last STUN mapped port (`stun_base_port`) and stride `delta = +2`.
    let host_bundle = PeerCandidateBundle {
        peer_id: DeviceId([0x62; 16]),
        nat_type: NatBehaviorType::SymmetricLinearDeltaNat4,
        nat_port_delta: delta,
        candidates: vec![NetCandidate {
            candidate_id: 1,
            kind: CandidateKind::ServerReflexive,
            addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), stun_base_port),
            priority: 1000,
        }],
        punch_start_unix_ms: punch_start,
        punch_key,
        session_token,
        relay_addr: None,
    };

    // Client (Linear-Delta NAT4) sends to Host's NAT3 address via its NAT4 gateway.
    let client_bundle = PeerCandidateBundle {
        peer_id: DeviceId([0x61; 16]),
        nat_type: NatBehaviorType::PortRestrictedNat3,
        nat_port_delta: 0,
        candidates: vec![NetCandidate {
            candidate_id: 2,
            kind: CandidateKind::ServerReflexive,
            addr: fabric.nat4_lan_gw,
            priority: 1000,
        }],
        punch_start_unix_ms: punch_start,
        punch_key,
        session_token,
        relay_addr: None,
    };

    let host_conn = FullWaterfallConnector::new(true, NatBehaviorType::PortRestrictedNat3)
        .with_bind_ip(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let client_conn = FullWaterfallConnector::new(false, NatBehaviorType::SymmetricLinearDeltaNat4)
        .with_bind_ip(IpAddr::V4(Ipv4Addr::LOCALHOST))
        .with_local_port_delta(delta);

    let (h_res, c_res) = tokio::join!(
        host_conn.connect_waterfall_on_socket(&host_nat3_sock, &host_bundle),
        client_conn.connect_waterfall_on_socket(&client_nat4_sock, &client_bundle),
    );

    let h_out = h_res.expect("NAT-T06 Host (NAT3) must hit linear-delta NAT4");
    let c_out = c_res.expect("NAT-T06 Client (Linear-Delta NAT4) must hit NAT3");

    assert_eq!(h_out.path_type, NetPathType::WanSymmetricP2p);
    assert_eq!(c_out.path_type, NetPathType::WanSymmetricP2p);
    let h_stats = h_out.symmetric_stats.expect("host symmetric stats");
    assert!(
        h_stats.probes_sent <= 16,
        "NAT-T06 linear-delta prediction must hit within <= 16 probes, sent {}",
        h_stats.probes_sent
    );
    assert!(h_stats.estimated_wire_bytes < MAX_SYMMETRIC_PROBE_BYTES);
    assert!(h_stats.duration_ms <= MAX_SYMMETRIC_DURATION_MS);
}

// ============================================================================
// NAT-T07: NAT3 + Random NAT4 -> Controlled 64x256 Birthday Paradox
//          (< 25 KB, <= 64 sockets, <= 1.2 s, immediate drop of 63 sockets)
// ============================================================================

#[tokio::test]
async fn nat_t07_nat3_and_random_nat4_controlled_birthday_paradox() {
    let host_nat3_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let client_primary_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();

    // Realistic carrier CGNAT4 subscriber port block (N = 2048 ports).
    // With S = 64 sockets and K = 256 probes: P_hit = 1 - exp(-(64*256)/2048) = 99.966%.
    let (pool_lo, pool_hi, ext_socks) = allocate_random_pool_sockets(2048, MAX_SYMMETRIC_SOCKETS).await;
    let stun_sample_port = ext_socks[0].local_addr().unwrap().port();
    let fabric = SimNat4ToNat3Fabric::spawn(host_nat3_sock.local_addr().unwrap(), ext_socks).await;

    let punch_key = [0x77u8; 32];
    let session_token = 0xAA07_0007u32;
    let punch_start = unix_now_ms() + 20;

    let host_bundle = PeerCandidateBundle {
        peer_id: DeviceId([0x72; 16]),
        nat_type: NatBehaviorType::SymmetricRandomNat4,
        nat_port_delta: 0,
        candidates: vec![NetCandidate {
            candidate_id: 1,
            kind: CandidateKind::ServerReflexive,
            addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), stun_sample_port),
            priority: 1000,
        }],
        punch_start_unix_ms: punch_start,
        punch_key,
        session_token,
        relay_addr: None,
    };

    let client_bundle = PeerCandidateBundle {
        peer_id: DeviceId([0x71; 16]),
        nat_type: NatBehaviorType::PortRestrictedNat3,
        nat_port_delta: 0,
        candidates: vec![NetCandidate {
            candidate_id: 2,
            kind: CandidateKind::ServerReflexive,
            addr: fabric.nat4_lan_gw,
            priority: 1000,
        }],
        punch_start_unix_ms: punch_start,
        punch_key,
        session_token,
        relay_addr: None,
    };

    let host_sym_cfg = SymmetricPunchConfig::new(IpAddr::V4(Ipv4Addr::LOCALHOST), true)
        .with_port_pool(pool_lo, pool_hi);
    let client_sym_cfg = SymmetricPunchConfig::new(IpAddr::V4(Ipv4Addr::LOCALHOST), false);

    let host_conn = FullWaterfallConnector::new(true, NatBehaviorType::PortRestrictedNat3)
        .with_bind_ip(IpAddr::V4(Ipv4Addr::LOCALHOST))
        .with_symmetric_config(host_sym_cfg);
    let client_conn = FullWaterfallConnector::new(false, NatBehaviorType::SymmetricRandomNat4)
        .with_bind_ip(IpAddr::V4(Ipv4Addr::LOCALHOST))
        .with_symmetric_config(client_sym_cfg);

    let (h_res, c_res) = tokio::join!(
        host_conn.connect_waterfall_on_socket(&host_nat3_sock, &host_bundle),
        client_conn.connect_waterfall_on_socket(&client_primary_sock, &client_bundle),
    );

    let h_out = h_res.expect("NAT-T07 Host (NAT3) must collide with Random NAT4");
    let c_out = c_res.expect("NAT-T07 Client (Random NAT4) must collide with NAT3");

    assert_eq!(h_out.path_type, NetPathType::WanSymmetricP2p);
    assert_eq!(c_out.path_type, NetPathType::WanSymmetricP2p);

    // Confirm NAT3 genuinely dropped unsolicited NAT4 probes prior to collision!
    assert!(
        fabric.nat3_dropped_count() > 0,
        "Port-Restricted NAT3 must genuinely drop initial unsolicited NAT4 probes"
    );

    let h_stats = h_out.symmetric_stats.expect("host stats");
    let c_stats = c_out.symmetric_stats.expect("client stats");

    // Verify ALL hard Tier 4 resource & traffic budgets!
    assert!(c_stats.sockets_opened > 0 && c_stats.sockets_opened <= MAX_SYMMETRIC_SOCKETS);
    assert_eq!(
        c_stats.sockets_closed_immediately,
        c_stats.sockets_opened - 1,
        "NAT4 side MUST immediately close all losing temporary sockets (e.g. 63 of 64) on hit"
    );
    assert!(c_out.winning_socket.is_some(), "winning NAT4 socket must be promoted");
    assert!(h_stats.target_ports_probed <= MAX_SYMMETRIC_TARGET_PORTS);
    assert!(
        h_stats.estimated_wire_bytes + c_stats.estimated_wire_bytes < MAX_SYMMETRIC_PROBE_BYTES,
        "combined birthday-paradox wire bytes must stay strictly < 25,600 B"
    );
    assert!(h_stats.duration_ms <= MAX_SYMMETRIC_DURATION_MS);
    assert!(c_stats.duration_ms <= MAX_SYMMETRIC_DURATION_MS);

    // Verify full 64-socket exhaustion & cleanup when punching a silent blackhole peer!
    let blackhole = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let bh_cfg = SymmetricPunchConfig {
        bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        is_host_sender: false,
        max_sockets: 999, // intentionally oversized to prove clamping to MAX_SYMMETRIC_SOCKETS (64)
        max_target_ports: 999,
        max_duration_ms: 150,
        port_pool: (1024, u16::MAX),
    };
    let bh_deadline = tokio::time::Instant::now() + Duration::from_millis(200);
    let bh_out = punch_birthday_nat4_side(
        &client_bundle,
        blackhole.local_addr().unwrap(),
        &bh_cfg,
        bh_deadline,
    )
    .await
    .expect("blackhole punch returns Ok(None)");
    assert!(bh_out.hit.is_none());
    assert_eq!(bh_out.stats.sockets_opened, MAX_SYMMETRIC_SOCKETS);
    assert_eq!(
        bh_out.stats.sockets_closed_immediately, MAX_SYMMETRIC_SOCKETS,
        "all 64 temporary sockets MUST be closed immediately on timeout"
    );
    assert!(bh_out.stats.estimated_wire_bytes < MAX_SYMMETRIC_PROBE_BYTES);
    assert!(bh_out.stats.duration_ms <= MAX_SYMMETRIC_DURATION_MS);
}

// ============================================================================
// NAT-T08: Dual Random NAT4 -> Deterministic <= 2000 ms Relay Fallback
//          + Simulated NAT Relaxation -> Silent Background Upgrade to P2P
// ============================================================================

#[tokio::test]
async fn nat_t08_dual_random_nat4_relay_fallback_and_silent_upgrade() {
    let client_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let relay_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let relay_addr = relay_sock.local_addr().unwrap();
    let unreachable_nat4_blackhole = UdpSocket::bind("127.0.0.1:0").await.unwrap();

    let punch_key = [0x88u8; 32];
    let session_token = 0xAA08_0008u32;

    let bundle_dual_nat4 = PeerCandidateBundle {
        peer_id: DeviceId([0x82; 16]),
        nat_type: NatBehaviorType::SymmetricRandomNat4,
        nat_port_delta: 0,
        candidates: vec![NetCandidate {
            candidate_id: 1,
            kind: CandidateKind::ServerReflexive,
            addr: unreachable_nat4_blackhole.local_addr().unwrap(),
            priority: 1000,
        }],
        punch_start_unix_ms: 0,
        punch_key,
        session_token,
        relay_addr: Some(relay_addr),
    };

    let client_conn = FullWaterfallConnector::new(false, NatBehaviorType::SymmetricRandomNat4)
        .with_bind_ip(IpAddr::V4(Ipv4Addr::LOCALHOST));

    let start = Instant::now();
    let out = client_conn
        .connect_waterfall_on_socket(&client_sock, &bundle_dual_nat4)
        .await
        .expect("NAT-T08 must cut over cleanly to Tier 5 Relay");
    let cutover_ms = start.elapsed().as_millis() as u64;

    assert_eq!(out.path_type, NetPathType::WanRelayFallback);
    assert_eq!(out.peer_addr, relay_addr);
    assert!(
        cutover_ms <= WAN_RELAY_FALLBACK_TIMEOUT_MS,
        "NAT-T08 Relay cutover took {cutover_ms} ms (> {WAN_RELAY_FALLBACK_TIMEOUT_MS} ms SLA)"
    );

    // Also test the `WaterfallConnector` trait entrypoint directly.
    let (trait_path, trait_addr) = client_conn
        .connect_waterfall(&bundle_dual_nat4, 0)
        .await
        .expect("WaterfallConnector trait call");
    assert_eq!(trait_path, NetPathType::WanRelayFallback);
    assert_eq!(trait_addr, relay_addr);

    // Verify RelayUpgradeScheduler 30s interval + immediate network-switch trigger.
    let t0 = 1_750_000_000_000u64;
    let mut scheduler = RelayUpgradeScheduler::new(t0);
    assert_eq!(
        scheduler.upgrade_interval_secs(),
        RELAY_SILENT_UPGRADE_INTERVAL_SEC
    );
    assert!(!scheduler.should_attempt_upgrade(NetPathType::WanRelayFallback, t0 + 29_999));
    assert!(scheduler.should_attempt_upgrade(NetPathType::WanRelayFallback, t0 + 30_000));
    assert!(!scheduler.should_attempt_upgrade(NetPathType::WanStunConeP2p, t0 + 60_000));

    // Trigger immediate upgrade via network change (e.g., 5G -> Wi-Fi NAT relaxation).
    scheduler.on_network_change();
    assert!(scheduler.should_attempt_upgrade(NetPathType::WanRelayFallback, t0 + 1_000));

    // Simulate NAT relaxation: both peers now sit behind reachable Cone NAT3 routers!
    let relaxed_host_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let relaxed_client_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let h_rem = Arc::new(Mutex::new(None));
    let c_rem = Arc::new(Mutex::new(None));
    let nat_h = SimConeNatRouter::spawn(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        SimConeFilter::PortRestrictedOrSpi,
        relaxed_host_sock.local_addr().unwrap(),
        Arc::clone(&h_rem),
    )
    .await;
    let nat_c = SimConeNatRouter::spawn(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        SimConeFilter::PortRestrictedOrSpi,
        relaxed_client_sock.local_addr().unwrap(),
        Arc::clone(&c_rem),
    )
    .await;
    *h_rem.lock().await = Some(nat_c.wan_addr);
    *c_rem.lock().await = Some(nat_h.wan_addr);

    let sync_ts = unix_now_ms() + 20;
    let relaxed_host_bundle = PeerCandidateBundle {
        peer_id: DeviceId([0x81; 16]),
        nat_type: NatBehaviorType::PortRestrictedNat3,
        nat_port_delta: 0,
        candidates: vec![NetCandidate {
            candidate_id: 11,
            kind: CandidateKind::ServerReflexive,
            addr: nat_h.lan_addr,
            priority: 1000,
        }],
        punch_start_unix_ms: sync_ts,
        punch_key,
        session_token,
        relay_addr: Some(relay_addr),
    };
    let relaxed_client_bundle = PeerCandidateBundle {
        peer_id: DeviceId([0x82; 16]),
        nat_type: NatBehaviorType::PortRestrictedNat3,
        nat_port_delta: 0,
        candidates: vec![NetCandidate {
            candidate_id: 22,
            kind: CandidateKind::ServerReflexive,
            addr: nat_c.lan_addr,
            priority: 1000,
        }],
        punch_start_unix_ms: sync_ts,
        punch_key,
        session_token,
        relay_addr: Some(relay_addr),
    };

    let upgraded_host_conn = FullWaterfallConnector::new(true, NatBehaviorType::PortRestrictedNat3)
        .with_bind_ip(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let upgraded_client_conn =
        FullWaterfallConnector::new(false, NatBehaviorType::PortRestrictedNat3)
            .with_bind_ip(IpAddr::V4(Ipv4Addr::LOCALHOST));

    let session_id = 0xCAFE_BABEu32;
    let (h_upg, c_upg) = tokio::join!(
        upgraded_host_conn.connect_waterfall_on_socket(&relaxed_host_sock, &relaxed_host_bundle),
        scheduler.attempt_silent_upgrade(
            &upgraded_client_conn,
            &relaxed_client_sock,
            &relaxed_client_bundle,
            session_id,
            t0 + 1_000,
        ),
    );

    assert_eq!(h_upg.expect("host relaxed punch").path_type, NetPathType::WanStunConeP2p);
    let (path_evt, _) = c_upg.expect("RelayUpgradeScheduler must silently upgrade back to P2P");
    assert_eq!(path_evt.session_id, session_id);
    assert_eq!(path_evt.old_path, NetPathType::WanRelayFallback);
    assert_eq!(path_evt.new_path, NetPathType::WanStunConeP2p);
    assert!(path_evt.is_zero_rtt_migration);
    assert_eq!(scheduler.upgrades_succeeded(), 1);
}

// ============================================================================
// Hybrid Adaptive Reed-Solomon / XOR FEC Tests (K=12, M=4 burst loss + errors)
// ============================================================================

#[test]
fn rs_fec_multi_shard_burst_loss_recovery_and_policy() {
    let mut codec = HybridFecCodec::new();
    let k = 12usize;
    let m = 4usize;
    let shard_len = 1148usize;

    let originals: Vec<Vec<u8>> = (0..k)
        .map(|s| {
            (0..shard_len)
                .map(|i| ((s * 37 + i * 13 + 7) & 0xFF) as u8)
                .collect()
        })
        .collect();
    let data_refs: Vec<&[u8]> = originals.iter().map(|v| v.as_slice()).collect();

    let mut parity: Vec<Vec<u8>> = (0..m).map(|_| vec![0u8; shard_len]).collect();
    let mut parity_mut: Vec<&mut [u8]> = parity.iter_mut().map(|v| v.as_mut_slice()).collect();

    codec
        .encode_parity(&data_refs, &mut parity_mut)
        .expect("encode K=12 M=4 RS parity");

    // Test 3 different simultaneous 4-shard loss patterns (burst, scattered, mixed data+parity).
    let loss_patterns: [[usize; 4]; 3] = [
        [0, 1, 2, 3],   // contiguous 4-packet burst loss
        [0, 4, 7, 11],  // scattered 4 data shards lost
        [2, 6, 10, 13], // 3 data shards + 1 parity shard lost
    ];

    for pattern in loss_patterns {
        // Path A: trait `AdaptiveFecCodec::recover_missing`
        let mut backing: Vec<Vec<u8>> = originals.clone();
        backing.extend(parity.clone());
        let mut opt_shards: Vec<Option<&mut [u8]>> = backing
            .iter_mut()
            .enumerate()
            .map(|(idx, buf)| {
                if pattern.contains(&idx) {
                    None
                } else {
                    Some(buf.as_mut_slice())
                }
            })
            .collect();

        let expected_missing_data = pattern.iter().filter(|&&i| i < k).count();
        let recovered = codec
            .recover_missing(&mut opt_shards, k)
            .expect("RS must recover up to M=4 simultaneous losses");
        assert_eq!(recovered, expected_missing_data);

        for &idx in &pattern {
            if idx < k {
                assert_eq!(
                    codec.recovered_shard(idx),
                    Some(originals[idx].as_slice()),
                    "bit-exact mismatch on shard {idx} for pattern {pattern:?}"
                );
            }
        }

        // Path B: zero-alloc in-place `recover_with_present`
        let mut backing2: Vec<Vec<u8>> = originals.clone();
        backing2.extend(parity.clone());
        let mut present = vec![true; k + m];
        for &idx in &pattern {
            present[idx] = false;
            backing2[idx].fill(0xEE); // poison missing buffers
        }
        let mut slices: Vec<&mut [u8]> = backing2.iter_mut().map(|v| v.as_mut_slice()).collect();
        let rec2 = codec
            .recover_with_present(&mut slices, &present, k)
            .expect("in-place RS recovery");
        assert_eq!(rec2, expected_missing_data);
        for i in 0..k {
            assert_eq!(backing2[i], originals[i]);
        }
    }

    // Fast XOR path (M = 1, losing 1 shard).
    let mut xor_parity = [vec![0u8; 512]];
    let xor_data: Vec<Vec<u8>> = (0..6)
        .map(|s| (0..512).map(|i| ((s * 53 + i) & 0xFF) as u8).collect())
        .collect();
    let xor_refs: Vec<&[u8]> = xor_data.iter().map(|v| v.as_slice()).collect();
    let mut xor_pmut: Vec<&mut [u8]> = xor_parity.iter_mut().map(|v| v.as_mut_slice()).collect();
    codec.encode_parity(&xor_refs, &mut xor_pmut).unwrap();

    let mut xor_all = xor_data.clone();
    xor_all.push(xor_parity[0].clone());
    xor_all[3].fill(0);
    let xor_present = [true, true, true, false, true, true, true];
    let mut xor_slices: Vec<&mut [u8]> = xor_all.iter_mut().map(|v| v.as_mut_slice()).collect();
    assert_eq!(codec.recover_with_present(&mut xor_slices, &xor_present, 6).unwrap(), 1);
    assert_eq!(xor_all[3], xor_data[3]);

    // Zero panics on invalid / truncated / unrecoverable shard sets!
    let mut bad_a = vec![1u8; 100];
    let mut bad_b = vec![2u8; 80]; // mismatched length
    let mut bad_shards = [Some(bad_a.as_mut_slice()), Some(bad_b.as_mut_slice())];
    assert!(codec.recover_missing(&mut bad_shards, 2).is_err());

    let mut too_few_a = vec![1u8; 64];
    let mut too_few = [Some(too_few_a.as_mut_slice()), None, None];
    assert!(codec.recover_missing(&mut too_few, 2).is_err());

    let mut empty_shards: [Option<&mut [u8]>; 0] = [];
    assert!(codec.recover_missing(&mut empty_shards, 0).is_err());

    // Dynamic FEC ratio selection: 5% LAN baseline -> up to 35% WAN/burst.
    let lan_clean = select_adaptive_fec(FecPolicyInput {
        data_shards: 10,
        loss_rate_permille: 0,
        burst_loss_x100: 100,
        is_wan: false,
        is_wired_lan: true,
        is_key_or_ltr_frame: false,
    });
    assert!((lan_clean.ratio - 0.05).abs() < 1e-6);
    assert_eq!(lan_clean.mode, FecMode::XorParity);
    assert_eq!(lan_clean.parity_shards, 1);

    let wan_burst = select_adaptive_fec(FecPolicyInput {
        data_shards: 20,
        loss_rate_permille: 120, // 12% loss
        burst_loss_x100: 350,    // 3.5 burst length
        is_wan: true,
        is_wired_lan: false,
        is_key_or_ltr_frame: true,
    });
    assert!((wan_burst.ratio - 0.35).abs() < 1e-6);
    assert_eq!(wan_burst.mode, FecMode::ReedSolomon);
    assert_eq!(wan_burst.parity_shards, 7);
}

// ============================================================================
// Microsecond PacketPacer + 0x03 Urgent Bypass Tests
// ============================================================================

#[test]
fn packet_pacer_microsecond_spacing_and_urgent_0x03_bypass() {
    // 80 Mbps -> 1.25x pacing = 100 Mbps -> 1200B (9600 bits) = 96 us spacing!
    let mut pacer = MicrosecondPacer::new(80_000_000);
    assert_eq!(pacer.pace_interval_us(1200), 96);

    let t0 = 10_000u64;
    let s0 = pacer.schedule_packet(ChannelId::VideoStream, 1200, t0);
    let s1 = pacer.schedule_packet(ChannelId::VideoStream, 1200, t0);
    let s2 = pacer.schedule_packet(ChannelId::VideoStream, 1200, t0);
    assert_eq!(s0, t0);
    assert_eq!(s1, t0 + 96);
    assert_eq!(s2, t0 + 192);
    assert_eq!(pacer.next_send_time_us(), t0 + 288);

    // Urgent 0x03 RealtimeInput MUST bypass pacing backlog with 0 us queue wait!
    let urgent_tx = pacer.schedule_packet(ChannelId::RealtimeInput, 108, t0 + 10);
    assert_eq!(urgent_tx, t0 + 10);
    assert_eq!(pacer.bypassed_urgent_total(), 1);
    assert_eq!(pacer.next_send_time_us(), t0 + 288);

    // Updating bandwidth doubles rate -> halves spacing!
    pacer.update_bandwidth_bps(160_000_000);
    assert_eq!(pacer.pace_interval_us(1200), 48);

    // Frame budget cap: 144Hz (6944 us), 80 packets -> 0.35 * 6944 / 80 = 30 us cap.
    pacer.begin_frame(6_944, 80);
    assert_eq!(pacer.pace_interval_us(1200), 30);
    pacer.end_frame();
}

// ============================================================================
// RFC 8899 DPLPMTUD State Machine Tests
// ============================================================================

#[test]
fn dplpmtud_step_up_lock_blackhole_fallback_and_migration_reset() {
    let mut pmtud = DplpmtudStateMachine::new(1_000).with_timings(2_000, 100, 300);
    assert_eq!(pmtud.state(), PmtudState::Base1200);
    assert_eq!(pmtud.active_mtu(), PMTUD_BASE_MTU);
    assert_eq!(pmtud.max_video_slice_payload(), MAX_VIDEO_SLICE_PAYLOAD);

    // Must not probe before 2000ms stability dwell time.
    assert!(pmtud.poll_probe(2_500).is_none());

    // Step 1: 1200 -> 1360 after 3 consecutive ACKs.
    let mut now = 3_000u64;
    for i in 0..3 {
        let req = pmtud.poll_probe(now).expect("probe 1360");
        assert_eq!(req.probe_size, PMTUD_STEP1_MTU);
        let promoted = pmtud.on_probe_ack(req.probe_seq, req.probe_size, now + 10);
        if i < 2 {
            assert_eq!(promoted, None);
        } else {
            assert_eq!(promoted, Some(PMTUD_STEP1_MTU));
        }
        now += 120;
    }
    assert_eq!(pmtud.state(), PmtudState::Active1360);
    assert_eq!(pmtud.active_mtu(), PMTUD_STEP1_MTU);

    // Step 2: 1360 -> 1400 after 3 consecutive ACKs.
    for i in 0..3 {
        let req = pmtud.poll_probe(now).expect("probe 1400");
        assert_eq!(req.probe_size, PMTUD_MAX_MTU);
        let promoted = pmtud.on_probe_ack(req.probe_seq, req.probe_size, now + 10);
        if i < 2 {
            assert_eq!(promoted, None);
        } else {
            assert_eq!(promoted, Some(PMTUD_MAX_MTU));
        }
        now += 120;
    }
    assert_eq!(pmtud.state(), PmtudState::Active1400);
    assert_eq!(pmtud.active_mtu(), PMTUD_MAX_MTU);

    // Blackhole cascade: 1400 -> 1360 -> 1200 -> 1120.
    assert_eq!(pmtud.on_data_blackhole_suspected(now), PMTUD_STEP1_MTU);
    assert_eq!(pmtud.on_data_blackhole_suspected(now + 10), PMTUD_BASE_MTU);
    assert_eq!(pmtud.on_data_blackhole_suspected(now + 20), PMTUD_FALLBACK_MTU);
    assert_eq!(pmtud.state(), PmtudState::Fallback1120);

    // 0-RTT path migration resets cleanly back to Base1200 and probes again.
    pmtud.on_path_migrated(10_000);
    assert_eq!(pmtud.state(), PmtudState::Base1200);
    assert_eq!(pmtud.active_mtu(), PMTUD_BASE_MTU);

    // Probe 1360 failing twice locks at 1200.
    let p1 = pmtud.poll_probe(12_000).expect("probe 1360 #1");
    assert_eq!(pmtud.on_probe_timeout(p1.probe_seq, 12_350), None);
    let p2 = pmtud.poll_probe(12_400).expect("probe 1360 #2");
    assert_eq!(
        pmtud.on_probe_timeout(p2.probe_seq, 12_750),
        Some(PMTUD_BASE_MTU)
    );
    assert_eq!(pmtud.state(), PmtudState::Locked1200);
    assert!(pmtud.poll_probe(13_500).is_none());
}

// ============================================================================
// Wire Codec Tests: NAT-PMP, PCP, UPnP-IGD & Mux Bounds Hygiene
// ============================================================================

#[test]
fn port_map_wire_codecs_natpmp_pcp_upnp() {
    // NAT-PMP (RFC 6886)
    assert_eq!(encode_natpmp_ext_addr_request(), [0, 0]);
    let raw_ext = [0u8, 128, 0, 0, 0, 0, 1, 2, 203, 0, 113, 9];
    let dec_ext = decode_natpmp_ext_addr_response(&raw_ext).unwrap();
    assert_eq!(dec_ext.result_code, 0);
    assert_eq!(dec_ext.external_ip, Ipv4Addr::new(203, 0, 113, 9));

    let map_req = encode_natpmp_map_udp_request(47990, 47990, 3600);
    assert_eq!(map_req[0], 0);
    assert_eq!(map_req[1], 1);
    let mut raw_map = [0u8; 16];
    raw_map[0] = 0;
    raw_map[1] = 129;
    raw_map[8..10].copy_from_slice(&47990u16.to_be_bytes());
    raw_map[10..12].copy_from_slice(&47995u16.to_be_bytes());
    raw_map[12..16].copy_from_slice(&3600u32.to_be_bytes());
    let dec_map = decode_natpmp_map_udp_response(&raw_map).unwrap();
    assert_eq!(dec_map.internal_port, 47990);
    assert_eq!(dec_map.external_port, 47995);
    assert_eq!(dec_map.lifetime_secs, 3600);
    assert!(decode_natpmp_map_udp_response(&raw_map[..8]).is_err());

    // PCP (RFC 6887)
    let pcp_req = PcpMapRequest {
        lifetime_secs: 3600,
        client_ip: IpAddr::V4(Ipv4Addr::new(192, 168, 1, 55)),
        nonce: [0xAB; 12],
        internal_port: 47990,
        suggested_external_port: 47990,
        suggested_external_ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
    };
    let wire_req = encode_pcp_map_request(&pcp_req);
    assert_eq!(wire_req.len(), 60);
    assert_eq!(wire_req[0], 2);
    assert_eq!(wire_req[1], 1);

    let pcp_resp = PcpMapResponse {
        result_code: 0,
        lifetime_secs: 3600,
        epoch_secs: 99,
        nonce: [0xAB; 12],
        protocol: 17,
        internal_port: 47990,
        assigned_external_port: 47990,
        assigned_external_ip: IpAddr::V4(Ipv4Addr::new(198, 51, 100, 12)),
    };
    let wire_resp = encode_pcp_map_response(&pcp_resp);
    let dec_pcp = decode_pcp_map_response(&wire_resp).unwrap();
    assert_eq!(dec_pcp, pcp_resp);
    assert!(decode_pcp_map_response(&wire_resp[..20]).is_err());

    // UPnP-IGD SSDP / XML / SOAP
    let msearch = encode_ssdp_msearch(UPNP_ST_IGD_V1, 2);
    assert!(msearch.contains("M-SEARCH * HTTP/1.1"));
    assert_eq!(
        parse_ssdp_location("HTTP/1.1 200 OK\r\nLocation: http://192.168.1.1:5000/desc.xml\r\n"),
        Some("http://192.168.1.1:5000/desc.xml".to_string())
    );
    let sample_xml = "<root><service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>\
                      <controlURL>/upnp/control/WANIPConn1</controlURL></service></root>";
    assert_eq!(
        parse_igd_control_url(sample_xml),
        Some((
            UPNP_SERVICE_WANIP_V1.to_string(),
            "/upnp/control/WANIPConn1".to_string()
        ))
    );
    let add_http = encode_upnp_add_port_mapping_http(
        "192.168.1.1:5000",
        "/upnp/control/WANIPConn1",
        UPNP_SERVICE_WANIP_V1,
        47990,
        Ipv4Addr::new(192, 168, 1, 55),
        47990,
        3600,
    );
    assert!(add_http.contains("AddPortMapping"));
    let ip_http = encode_upnp_get_external_ip_http(
        "192.168.1.1:5000",
        "/upnp/control/WANIPConn1",
        UPNP_SERVICE_WANIP_V1,
    );
    assert!(ip_http.contains("GetExternalIPAddress"));
    assert_eq!(
        parse_upnp_external_ip_response(
            "HTTP/1.1 200 OK\r\n\r\n<NewExternalIPAddress>203.0.113.42</NewExternalIPAddress>"
        ),
        Some(Ipv4Addr::new(203, 0, 113, 42))
    );
    assert!(is_upnp_http_ok("HTTP/1.1 200 OK\r\n\r\n<ok/>"));
    assert!(!is_upnp_http_ok("HTTP/1.1 500 Internal Server Error\r\n\r\n<s:Fault/>"));
}

#[tokio::test]
async fn mux_oversized_wire_len_rejected_without_panic() {
    let mux = SinglePortMux::bind_explicit(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        DscpClass::Default,
    )
    .expect("bind mux");
    let mut slot = PacketSlot::default();
    let oversized_len = slot.buf.len() + 100;
    let err = mux
        .dispatch_inbound_slot(
            &mut slot,
            oversized_len,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 12345),
            None,
        )
        .expect_err("oversized wire_len must return PayloadTooLarge instead of panicking");
    assert!(matches!(
        err,
        MuxError::Proto(ProtoError::PayloadTooLarge { .. })
    ));
}

// ============================================================================
// Tier 1 / Tier 2 Concurrent Race Regression Tests (Zero Blackhole Stall)
// ============================================================================

#[tokio::test]
async fn tier12_race_cancels_blackhole_branch_promptly_without_stalling() {
    let punch_key = [0x5Au8; 32];
    let session_token = 0xBEEF_1212u32;

    // Case A: Reachable Tier 1 (IPv6) + Blackhole Tier 2 (PortMap), NO srflx (full 2000ms budget).
    // Must immediately cancel blackhole Tier 2 and return WanIpv6Direct in <= 150 ms!
    let client_v4_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let blackhole_v4 = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let peer_v6_sock = UdpSocket::bind("[::1]:0").await.unwrap();
    let peer_v6_addr = peer_v6_sock.local_addr().unwrap();

    // Lightweight authenticated IPv6 peer responder answering 0xF1 probes (including RELAY_UPGRADE).
    let peer_v6_task = tokio::spawn(async move {
        let mut rx = [0u8; 256];
        let mut tx = [0u8; 32];
        for _ in 0..4 {
            let Ok(Ok((n, src))) =
                tokio::time::timeout(Duration::from_millis(200), peer_v6_sock.recv_from(&mut rx))
                    .await
            else {
                break;
            };
            if let Some(pkt) =
                zb_net::verify_incoming_punch_probe(&rx[..n], &punch_key, session_token)
            {
                if pkt.msg_kind == zb_net::PUNCH_MSG_PROBE
                    || pkt.msg_kind == zb_net::PUNCH_MSG_RELAY_UPGRADE
                {
                    let ack = zb_net::build_signed_punch_probe(
                        &punch_key,
                        zb_net::PUNCH_MSG_ACK,
                        pkt.tier_hint,
                        zb_net::PUNCH_FLAG_IS_HOST_SENDER,
                        pkt.candidate_id,
                        pkt.tx_ts_us32,
                        session_token,
                    );
                    let _ = zb_proto::wire::write_punch_probe(&ack, &mut tx);
                    let _ = peer_v6_sock.send_to(&tx, src).await;
                    let probe = zb_net::build_signed_punch_probe(
                        &punch_key,
                        zb_net::PUNCH_MSG_RELAY_UPGRADE,
                        pkt.tier_hint,
                        zb_net::PUNCH_FLAG_IS_HOST_SENDER,
                        pkt.candidate_id,
                        123,
                        session_token,
                    );
                    let _ = zb_proto::wire::write_punch_probe(&probe, &mut tx);
                    let _ = peer_v6_sock.send_to(&tx, src).await;
                }
            }
        }
    });

    let bundle_v6_wins = PeerCandidateBundle {
        peer_id: DeviceId([0xA1; 16]),
        nat_type: NatBehaviorType::PortRestrictedNat3,
        nat_port_delta: 0,
        candidates: vec![
            NetCandidate {
                candidate_id: 1,
                kind: CandidateKind::Ipv6Global,
                addr: peer_v6_addr,
                priority: 2000,
            },
            NetCandidate {
                candidate_id: 2,
                kind: CandidateKind::PortMapped,
                addr: blackhole_v4.local_addr().unwrap(),
                priority: 1500,
            },
        ],
        punch_start_unix_ms: 0,
        punch_key,
        session_token,
        relay_addr: None,
    };

    let conn = FullWaterfallConnector::new(false, NatBehaviorType::PortRestrictedNat3)
        .with_bind_ip(IpAddr::V4(Ipv4Addr::LOCALHOST))
        .with_loopback_ipv6_sim(true);

    let t0 = Instant::now();
    let out_a = conn
        .connect_waterfall_on_socket(&client_v4_sock, &bundle_v6_wins)
        .await
        .expect("Case A: Tier 1 IPv6 must win immediately");
    let elapsed_a = t0.elapsed().as_millis();
    assert_eq!(out_a.path_type, NetPathType::WanIpv6Direct);
    assert!(out_a.winning_socket.is_some());
    assert!(
        elapsed_a <= 150,
        "Case A stalled for {elapsed_a} ms (blackhole Tier 2 was not cancelled promptly)"
    );
    peer_v6_task.abort();

    // Case B: Blackhole Tier 1 (IPv6) + Reachable Tier 2 (PortMap), NO srflx (full 2000ms budget).
    // Must give Tier 1 at most 25ms preemption grace, cancel blackhole Tier 1, and return
    // WanPortMapDirect in <= 150 ms!
    let client_v4_sock2 = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let blackhole_v6 = UdpSocket::bind("[::1]:0").await.unwrap();
    let peer_v4_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let peer_v4_addr = peer_v4_sock.local_addr().unwrap();

    let peer_v4_task = tokio::spawn(async move {
        let mut rx = [0u8; 256];
        let mut tx = [0u8; 32];
        for _ in 0..4 {
            let Ok(Ok((n, src))) =
                tokio::time::timeout(Duration::from_millis(200), peer_v4_sock.recv_from(&mut rx))
                    .await
            else {
                break;
            };
            if let Some(pkt) =
                zb_net::verify_incoming_punch_probe(&rx[..n], &punch_key, session_token)
            {
                if pkt.msg_kind == zb_net::PUNCH_MSG_PROBE
                    || pkt.msg_kind == zb_net::PUNCH_MSG_RELAY_UPGRADE
                {
                    let ack = zb_net::build_signed_punch_probe(
                        &punch_key,
                        zb_net::PUNCH_MSG_ACK,
                        pkt.tier_hint,
                        zb_net::PUNCH_FLAG_IS_HOST_SENDER,
                        pkt.candidate_id,
                        pkt.tx_ts_us32,
                        session_token,
                    );
                    let _ = zb_proto::wire::write_punch_probe(&ack, &mut tx);
                    let _ = peer_v4_sock.send_to(&tx, src).await;
                    let probe = zb_net::build_signed_punch_probe(
                        &punch_key,
                        zb_net::PUNCH_MSG_PROBE,
                        pkt.tier_hint,
                        zb_net::PUNCH_FLAG_IS_HOST_SENDER,
                        pkt.candidate_id,
                        456,
                        session_token,
                    );
                    let _ = zb_proto::wire::write_punch_probe(&probe, &mut tx);
                    let _ = peer_v4_sock.send_to(&tx, src).await;
                }
            }
        }
    });

    let bundle_pm_wins = PeerCandidateBundle {
        peer_id: DeviceId([0xA2; 16]),
        nat_type: NatBehaviorType::PortRestrictedNat3,
        nat_port_delta: 0,
        candidates: vec![
            NetCandidate {
                candidate_id: 1,
                kind: CandidateKind::Ipv6Global,
                addr: blackhole_v6.local_addr().unwrap(),
                priority: 2000,
            },
            NetCandidate {
                candidate_id: 2,
                kind: CandidateKind::PortMapped,
                addr: peer_v4_addr,
                priority: 1500,
            },
        ],
        punch_start_unix_ms: 0,
        punch_key,
        session_token,
        relay_addr: None,
    };

    let t1 = Instant::now();
    let out_b = conn
        .connect_waterfall_on_socket(&client_v4_sock2, &bundle_pm_wins)
        .await
        .expect("Case B: Tier 2 PortMap must win promptly after 25ms grace");
    let elapsed_b = t1.elapsed().as_millis();
    assert_eq!(out_b.path_type, NetPathType::WanPortMapDirect);
    assert!(out_b.winning_socket.is_none());
    assert!(
        elapsed_b <= 150,
        "Case B stalled for {elapsed_b} ms (blackhole Tier 1 was not cancelled promptly)"
    );
    peer_v4_task.abort();
}
