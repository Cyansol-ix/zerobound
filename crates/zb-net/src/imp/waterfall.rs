use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::net::UdpSocket;
use zb_proto::wire::write_punch_probe;
use zb_proto::{
    ArenaSlabPool, CGNAT_KEEPALIVE_INTERVAL_SEC, ChannelId, NetPathType, PathProfile, PathState,
    PunchProbePacket, RELAY_SILENT_UPGRADE_INTERVAL_SEC, WAN_RELAY_FALLBACK_TIMEOUT_MS,
};

use crate::contract::{
    CandidateKind, NatBehaviorType, NetCandidate, NetError, NetworkPathEvent, PeerCandidateBundle,
    WaterfallConnector,
};
use crate::imp::migration::{
    MigrationCompleted, MigrationController, execute_active_zero_rtt_migration_retaining_old_socket,
};
use crate::imp::mux::{DscpClass, MuxCryptoSession, SinglePortMux};
use crate::imp::pmtud::DplpmtudStateMachine;
use crate::imp::punch_cone::{
    ConeWaterfallConnector, DEFAULT_CONE_PROBE_INTERVAL_MS, DEFAULT_CONE_PROBE_ROUNDS,
    DEFAULT_LAN_DECISION_WINDOW_MS, PUNCH_FLAG_IS_HOST_SENDER, PUNCH_MSG_ACK, PUNCH_MSG_PROBE,
    PUNCH_MSG_RELAY_UPGRADE, PUNCH_TIER_IPV6, PUNCH_TIER_PORTMAP, build_signed_punch_probe,
    elapsed_us32, verify_incoming_punch_probe, wait_for_sync_window_until,
};
use crate::imp::signal_client::{StandbySignalClient, encode_udp_relay_release_frame};
use crate::imp::symmetric_punch::{
    SymmetricPunchConfig, SymmetricPunchStats, punch_birthday_cone_side, punch_birthday_nat4_side,
    punch_linear_delta_cone_side, punch_linear_delta_nat4_side,
};

/// Default probe burst count for Tier 1 (IPv6 SPI pinholing) and Tier 2 (PortMap) per §3.3.1.
pub const DIRECT_PINHOLE_PROBES: u32 = 3;
/// Inter-probe spacing for Tier 1 / Tier 2 pinholing (`10 ms` per §3.3.1).
pub const DIRECT_PINHOLE_INTERVAL_MS: u64 = 10;
/// Grace window before cascading from Tier 1/2 to Tier 3/4 (`150 ms` per §3.1 flowchart).
pub const DEFAULT_TIER12_RACE_WINDOW_MS: u64 = 150;
/// Short preemption grace given to Tier 1 (`WanIpv6Direct`) if Tier 2 (`WanPortMapDirect`) wins
/// first during a concurrent race (`25 ms`), preventing blackhole Tier 1 from stalling Tier 2.
pub const TIER1_PREEMPTION_GRACE_MS: u64 = 25;
/// Safety margin reserved before `WAN_RELAY_FALLBACK_TIMEOUT_MS` so Relay cutover is strictly `<= 2000 ms`.
const RELAY_CUTOVER_RESERVE_MS: u64 = 30;
const PUNCH_PROBE_WIRE_BYTES: usize = core::mem::size_of::<PunchProbePacket>();

/// Returns `true` iff `ip` is a routable Global Unicast IPv6 address (`2000::/3`),
/// strictly excluding link-local (`fe80::/10`), ULA (`fc00::/7`), loopback (`::1`),
/// unspecified (`::`), multicast (`ff00::/8`), and IPv4-mapped (`::ffff:0:0/96`).
#[inline]
pub const fn is_global_unicast_ipv6(ip: Ipv6Addr) -> bool {
    let seg0 = ip.segments()[0];
    (seg0 & 0xE000) == 0x2000
}

/// Maps a [`NetPathType`] to its default [`PathProfile`] (`Lan` for Tier 0, `WanP2p` for Tier 1..5).
#[inline]
pub const fn path_profile_for_path(path: NetPathType) -> PathProfile {
    match path {
        NetPathType::LanDirect => PathProfile::Lan { fec_ratio_pct: 5 },
        NetPathType::WanIpv6Direct
        | NetPathType::WanPortMapDirect
        | NetPathType::WanStunConeP2p
        | NetPathType::WanSymmetricP2p
        | NetPathType::WanRelayFallback => PathProfile::WanP2p {
            jitter_buffer_min_ms: 2,
            jitter_buffer_max_ms: 15,
            enable_ltr_frames: true,
            enable_opus_fec: true,
            nat_keepalive_sec: CGNAT_KEEPALIVE_INTERVAL_SEC as u16,
        },
    }
}

#[inline]
const fn is_symmetric_nat(nat: NatBehaviorType) -> bool {
    matches!(
        nat,
        NatBehaviorType::SymmetricLinearDeltaNat4 | NatBehaviorType::SymmetricRandomNat4
    )
}

#[inline]
const fn is_open_or_full_cone(nat: NatBehaviorType) -> bool {
    matches!(
        nat,
        NatBehaviorType::OpenInternet | NatBehaviorType::FullConeNat1
    )
}

/// Detailed result returned by [`FullWaterfallConnector::connect_waterfall_on_socket`].
#[derive(Debug)]
pub struct FullWaterfallOutcome {
    pub path_type: NetPathType,
    pub peer_addr: SocketAddr,
    /// Present if a secondary socket (e.g., Tier 1 IPv6 socket or Tier 4 NAT4 winning socket)
    /// won the waterfall and should be promoted to the active media socket.
    pub winning_socket: Option<UdpSocket>,
    pub elapsed_ms: u64,
    pub rtt_min_us: u32,
    pub rejected_forged_probes: u32,
    pub symmetric_stats: Option<SymmetricPunchStats>,
}

/// Complete 6-tier P2P Connection Waterfall implementing [`WaterfallConnector`]:
/// - Tier 0: `LanDirect` (Happy Eyeballs `0..20 ms`)
/// - Tier 1: `WanIpv6Direct` (Global Unicast `2000::/3` bidirectional `0xF1` SPI pinholing)
/// - Tier 2: `WanPortMapDirect` (UPnP-IGD / NAT-PMP / PCP port-mapped direct probe)
/// - Tier 3: `WanStunConeP2p` (`< 10 ms` synchronized Cone NAT simultaneous open)
/// - Tier 4: `WanSymmetricP2p` (Linear port-delta prediction + `64x256` controlled birthday paradox)
/// - Tier 5: `WanRelayFallback` (Deterministic `<= 2000 ms` cutover + `RelayUpgradeScheduler`)
#[derive(Debug, Clone)]
pub struct FullWaterfallConnector {
    pub bind_ip: IpAddr,
    pub is_host_sender: bool,
    pub local_nat_type: NatBehaviorType,
    pub local_nat_port_delta: i16,
    pub iface_penalty_us: u32,
    pub lan_window_ms: u64,
    pub tier12_window_ms: u64,
    pub total_timeout_ms: u64,
    pub cone_probe_rounds: u32,
    pub cone_probe_interval_ms: u64,
    pub symmetric_config: SymmetricPunchConfig,
    /// Disabled (`false`) in production so Tier 1 strictly requires Global Unicast `2000::/3`.
    /// May be enabled explicitly in local `[::1]` loopback simulation tests.
    pub allow_loopback_ipv6_for_sim: bool,
}

impl FullWaterfallConnector {
    pub const fn new(is_host_sender: bool, local_nat_type: NatBehaviorType) -> Self {
        let bind_ip = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        Self {
            bind_ip,
            is_host_sender,
            local_nat_type,
            local_nat_port_delta: 0,
            iface_penalty_us: 0,
            lan_window_ms: DEFAULT_LAN_DECISION_WINDOW_MS,
            tier12_window_ms: DEFAULT_TIER12_RACE_WINDOW_MS,
            total_timeout_ms: WAN_RELAY_FALLBACK_TIMEOUT_MS,
            cone_probe_rounds: DEFAULT_CONE_PROBE_ROUNDS,
            cone_probe_interval_ms: DEFAULT_CONE_PROBE_INTERVAL_MS,
            symmetric_config: SymmetricPunchConfig::new(bind_ip, is_host_sender),
            allow_loopback_ipv6_for_sim: false,
        }
    }

    pub const fn with_bind_ip(mut self, bind_ip: IpAddr) -> Self {
        self.bind_ip = bind_ip;
        self.symmetric_config.bind_ip = bind_ip;
        self
    }

    pub const fn with_local_port_delta(mut self, delta: i16) -> Self {
        self.local_nat_port_delta = delta;
        self
    }

    pub const fn with_timeouts(mut self, lan_window_ms: u64, total_timeout_ms: u64) -> Self {
        self.lan_window_ms = lan_window_ms;
        self.total_timeout_ms = total_timeout_ms;
        self
    }

    pub const fn with_symmetric_config(mut self, cfg: SymmetricPunchConfig) -> Self {
        self.symmetric_config = cfg;
        self
    }

    pub const fn with_loopback_ipv6_sim(mut self, allow: bool) -> Self {
        self.allow_loopback_ipv6_for_sim = allow;
        self
    }

    #[inline]
    fn is_eligible_ipv6_candidate(&self, c: &NetCandidate) -> bool {
        if c.kind != CandidateKind::Ipv6Global {
            return false;
        }
        match c.addr.ip() {
            IpAddr::V6(v6) => {
                is_global_unicast_ipv6(v6)
                    || (self.allow_loopback_ipv6_for_sim && v6.is_loopback())
            }
            IpAddr::V4(_) => false,
        }
    }

    /// Executes the full 6-tier connection waterfall over an existing primary `UdpSocket`.
    pub async fn connect_waterfall_on_socket(
        &self,
        socket: &UdpSocket,
        bundle: &PeerCandidateBundle,
    ) -> Result<FullWaterfallOutcome, NetError> {
        let start = Instant::now();
        let total_ms = self.total_timeout_ms.max(50);
        let overall_deadline = tokio::time::Instant::now() + Duration::from_millis(total_ms);
        let direct_deadline = if bundle.relay_addr.is_some() && total_ms > RELAY_CUTOVER_RESERVE_MS
        {
            overall_deadline - Duration::from_millis(RELAY_CUTOVER_RESERVE_MS)
        } else {
            overall_deadline
        };

        let mut total_rejected_forged = 0u32;
        let mut last_sym_stats: Option<SymmetricPunchStats> = None;

        let cone_helper = ConeWaterfallConnector {
            bind_ip: self.bind_ip,
            is_host_sender: self.is_host_sender,
            iface_penalty_us: self.iface_penalty_us,
            lan_window_ms: self.lan_window_ms,
            total_timeout_ms: total_ms,
            cone_probe_rounds: self.cone_probe_rounds,
            cone_probe_interval_ms: self.cone_probe_interval_ms,
        };

        // --------------------------------------------------------------------
        // Tier 0: LanDirect (0..20 ms Happy Eyeballs)
        // --------------------------------------------------------------------
        let mut lan_candidates: Vec<&NetCandidate> = bundle
            .candidates
            .iter()
            .filter(|c| c.kind == CandidateKind::HostLan)
            .collect();
        lan_candidates.sort_by_key(|c| std::cmp::Reverse(c.priority));

        if !lan_candidates.is_empty() && tokio::time::Instant::now() < direct_deadline {
            let (lan_win, rej) = cone_helper
                .probe_lan_happy_eyeballs(socket, bundle, &lan_candidates, direct_deadline)
                .await?;
            total_rejected_forged = total_rejected_forged.saturating_add(rej);
            if let Some(win) = lan_win {
                return Ok(FullWaterfallOutcome {
                    path_type: NetPathType::LanDirect,
                    peer_addr: win.peer_addr,
                    winning_socket: None,
                    elapsed_ms: start.elapsed().as_millis() as u64,
                    rtt_min_us: win.rtt_min_us,
                    rejected_forged_probes: total_rejected_forged,
                    symmetric_stats: None,
                });
            }
        }

        // --------------------------------------------------------------------
        // Tier 1 (WanIpv6Direct) & Tier 2 (WanPortMapDirect) Priority Race
        // --------------------------------------------------------------------
        let mut ipv6_candidates: Vec<&NetCandidate> = bundle
            .candidates
            .iter()
            .filter(|c| self.is_eligible_ipv6_candidate(c))
            .collect();
        ipv6_candidates.sort_by_key(|c| std::cmp::Reverse(c.priority));

        let mut portmap_candidates: Vec<&NetCandidate> = bundle
            .candidates
            .iter()
            .filter(|c| c.kind == CandidateKind::PortMapped)
            .collect();
        portmap_candidates.sort_by_key(|c| std::cmp::Reverse(c.priority));

        let has_tier34 = bundle
            .candidates
            .iter()
            .any(|c| c.kind == CandidateKind::ServerReflexive);

        let tier12_deadline = if has_tier34 {
            (tokio::time::Instant::now() + Duration::from_millis(self.tier12_window_ms.max(40)))
                .min(direct_deadline)
        } else {
            direct_deadline
        };

        let sock_is_v6 = socket.local_addr().map(|a| a.is_ipv6()).unwrap_or(false);

        if tokio::time::Instant::now() < tier12_deadline {
            if sock_is_v6 {
                // Primary socket is IPv6: run Tier 1 SPI pinholing directly on it.
                if !ipv6_candidates.is_empty() {
                    let (v6_win, rej) = self
                        .probe_direct_pinhole(
                            socket,
                            bundle,
                            &ipv6_candidates,
                            NetPathType::WanIpv6Direct,
                            PUNCH_TIER_IPV6,
                            tier12_deadline,
                        )
                        .await?;
                    total_rejected_forged = total_rejected_forged.saturating_add(rej);
                    if let Some((peer_addr, rtt_min_us)) = v6_win {
                        return Ok(FullWaterfallOutcome {
                            path_type: NetPathType::WanIpv6Direct,
                            peer_addr,
                            winning_socket: None,
                            elapsed_ms: start.elapsed().as_millis() as u64,
                            rtt_min_us,
                            rejected_forged_probes: total_rejected_forged,
                            symmetric_stats: None,
                        });
                    }
                }
            } else {
                // Primary socket is IPv4: attempt to bind a dedicated IPv6 socket for Tier 1 if
                // IPv6 candidates exist. If IPv6 is unavailable (bind Err), fall straight through
                // to Tier 2 PortMap without skipping it!
                let v6_sock_opt = if !ipv6_candidates.is_empty() {
                    let v6_bind = if self.allow_loopback_ipv6_for_sim {
                        SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0)
                    } else {
                        SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
                    };
                    match UdpSocket::bind(v6_bind).await {
                        Ok(s) => Some(s),
                        Err(err) => {
                            tracing::debug!(error = %err, "IPv6 socket bind unavailable; proceeding to Tier 2");
                            None
                        }
                    }
                } else {
                    None
                };

                match (v6_sock_opt, !portmap_candidates.is_empty()) {
                    (Some(v6_sock), true) => {
                        // Concurrent priority race using `tokio::select!`:
                        // - If Tier 1 wins first, immediately cancel Tier 2 and return WanIpv6Direct.
                        // - If Tier 2 wins first, give Tier 1 at most 25ms preemption grace, then
                        //   cancel Tier 1 and return WanPortMapDirect (never stalling on a blackhole).
                        let race_winner: Option<(NetPathType, SocketAddr, u32, bool)> = {
                            let v6_fut = self.probe_direct_pinhole(
                                &v6_sock,
                                bundle,
                                &ipv6_candidates,
                                NetPathType::WanIpv6Direct,
                                PUNCH_TIER_IPV6,
                                tier12_deadline,
                            );
                            let pm_fut = self.probe_direct_pinhole(
                                socket,
                                bundle,
                                &portmap_candidates,
                                NetPathType::WanPortMapDirect,
                                PUNCH_TIER_PORTMAP,
                                tier12_deadline,
                            );
                            tokio::pin!(v6_fut);
                            tokio::pin!(pm_fut);

                            tokio::select! {
                                v6_res = &mut v6_fut => {
                                    if let Ok((opt_win, rej)) = v6_res {
                                        total_rejected_forged = total_rejected_forged.saturating_add(rej);
                                        if let Some((peer_addr, rtt_min_us)) = opt_win {
                                            Some((NetPathType::WanIpv6Direct, peer_addr, rtt_min_us, true))
                                        } else if let Ok((opt_pm, pm_rej)) = pm_fut.await {
                                            total_rejected_forged = total_rejected_forged.saturating_add(pm_rej);
                                            opt_pm.map(|(a, r)| (NetPathType::WanPortMapDirect, a, r, false))
                                        } else {
                                            None
                                        }
                                    } else if let Ok((opt_pm, pm_rej)) = pm_fut.await {
                                        total_rejected_forged = total_rejected_forged.saturating_add(pm_rej);
                                        opt_pm.map(|(a, r)| (NetPathType::WanPortMapDirect, a, r, false))
                                    } else {
                                        None
                                    }
                                }
                                pm_res = &mut pm_fut => {
                                    if let Ok((opt_pm, pm_rej)) = pm_res {
                                        total_rejected_forged = total_rejected_forged.saturating_add(pm_rej);
                                        if let Some((pm_addr, pm_rtt)) = opt_pm {
                                            // Tier 2 won first: allow brief Tier 1 preemption grace only.
                                            let grace = (tokio::time::Instant::now()
                                                + Duration::from_millis(TIER1_PREEMPTION_GRACE_MS))
                                                .min(tier12_deadline);
                                            match tokio::time::timeout_at(grace, &mut v6_fut).await {
                                                Ok(Ok((Some((v6_addr, v6_rtt)), v6_rej))) => {
                                                    total_rejected_forged =
                                                        total_rejected_forged.saturating_add(v6_rej);
                                                    Some((NetPathType::WanIpv6Direct, v6_addr, v6_rtt, true))
                                                }
                                                Ok(Ok((None, v6_rej))) => {
                                                    total_rejected_forged =
                                                        total_rejected_forged.saturating_add(v6_rej);
                                                    Some((NetPathType::WanPortMapDirect, pm_addr, pm_rtt, false))
                                                }
                                                _ => Some((NetPathType::WanPortMapDirect, pm_addr, pm_rtt, false)),
                                            }
                                        } else if let Ok((opt_v6, v6_rej)) = v6_fut.await {
                                            total_rejected_forged = total_rejected_forged.saturating_add(v6_rej);
                                            opt_v6.map(|(a, r)| (NetPathType::WanIpv6Direct, a, r, true))
                                        } else {
                                            None
                                        }
                                    } else if let Ok((opt_v6, v6_rej)) = v6_fut.await {
                                        total_rejected_forged = total_rejected_forged.saturating_add(v6_rej);
                                        opt_v6.map(|(a, r)| (NetPathType::WanIpv6Direct, a, r, true))
                                    } else {
                                        None
                                    }
                                }
                            }
                        };

                        if let Some((path_type, peer_addr, rtt_min_us, use_v6_sock)) = race_winner {
                            return Ok(FullWaterfallOutcome {
                                path_type,
                                peer_addr,
                                winning_socket: if use_v6_sock { Some(v6_sock) } else { None },
                                elapsed_ms: start.elapsed().as_millis() as u64,
                                rtt_min_us,
                                rejected_forged_probes: total_rejected_forged,
                                symmetric_stats: None,
                            });
                        }
                    }
                    (Some(v6_sock), false) => {
                        let (v6_win, rej) = self
                            .probe_direct_pinhole(
                                &v6_sock,
                                bundle,
                                &ipv6_candidates,
                                NetPathType::WanIpv6Direct,
                                PUNCH_TIER_IPV6,
                                tier12_deadline,
                            )
                            .await?;
                        total_rejected_forged = total_rejected_forged.saturating_add(rej);
                        if let Some((peer_addr, rtt_min_us)) = v6_win {
                            return Ok(FullWaterfallOutcome {
                                path_type: NetPathType::WanIpv6Direct,
                                peer_addr,
                                winning_socket: Some(v6_sock),
                                elapsed_ms: start.elapsed().as_millis() as u64,
                                rtt_min_us,
                                rejected_forged_probes: total_rejected_forged,
                                symmetric_stats: None,
                            });
                        }
                    }
                    (None, true) => {
                        let (pm_win, rej) = self
                            .probe_direct_pinhole(
                                socket,
                                bundle,
                                &portmap_candidates,
                                NetPathType::WanPortMapDirect,
                                PUNCH_TIER_PORTMAP,
                                tier12_deadline,
                            )
                            .await?;
                        total_rejected_forged = total_rejected_forged.saturating_add(rej);
                        if let Some((peer_addr, rtt_min_us)) = pm_win {
                            return Ok(FullWaterfallOutcome {
                                path_type: NetPathType::WanPortMapDirect,
                                peer_addr,
                                winning_socket: None,
                                elapsed_ms: start.elapsed().as_millis() as u64,
                                rtt_min_us,
                                rejected_forged_probes: total_rejected_forged,
                                symmetric_stats: None,
                            });
                        }
                    }
                    (None, false) => {}
                }
            }
        }

        // --------------------------------------------------------------------
        // Tier 3 (WanStunConeP2p) vs Tier 4 (WanSymmetricP2p) per §3.2 Matrix
        // --------------------------------------------------------------------
        let mut srflx_candidates: Vec<&NetCandidate> = bundle
            .candidates
            .iter()
            .filter(|c| c.kind == CandidateKind::ServerReflexive)
            .collect();
        srflx_candidates.sort_by_key(|c| std::cmp::Reverse(c.priority));

        if !srflx_candidates.is_empty() && tokio::time::Instant::now() < direct_deadline {
            wait_for_sync_window_until(bundle.punch_start_unix_ms, direct_deadline).await;

            let local_nat = self.local_nat_type;
            let peer_nat = bundle.nat_type;
            let local_sym = is_symmetric_nat(local_nat);
            let peer_sym = is_symmetric_nat(peer_nat);

            if (!local_sym && !peer_sym)
                || is_open_or_full_cone(local_nat)
                || is_open_or_full_cone(peer_nat)
            {
                // Tier 3: Cone NAT simultaneous open (< 10ms window).
                let (cone_win, rej) = cone_helper
                    .probe_wan_cone_sync(socket, bundle, &srflx_candidates, direct_deadline)
                    .await?;
                total_rejected_forged = total_rejected_forged.saturating_add(rej);
                if let Some(win) = cone_win {
                    return Ok(FullWaterfallOutcome {
                        path_type: NetPathType::WanStunConeP2p,
                        peer_addr: win.peer_addr,
                        winning_socket: None,
                        elapsed_ms: start.elapsed().as_millis() as u64,
                        rtt_min_us: win.rtt_min_us,
                        rejected_forged_probes: total_rejected_forged,
                        symmetric_stats: None,
                    });
                }
            } else if !local_sym && peer_sym {
                // Local is NAT2/NAT3 Cone, Peer is NAT4 Symmetric -> Tier 4 Cone side.
                let peer_addr = srflx_candidates[0].addr;
                let sym_out = match peer_nat {
                    NatBehaviorType::SymmetricLinearDeltaNat4 => {
                        punch_linear_delta_cone_side(
                            socket,
                            bundle,
                            peer_addr,
                            &self.symmetric_config,
                            direct_deadline,
                        )
                        .await?
                    }
                    _ => {
                        punch_birthday_cone_side(
                            socket,
                            bundle,
                            peer_addr.ip(),
                            &self.symmetric_config,
                            direct_deadline,
                        )
                        .await?
                    }
                };
                total_rejected_forged =
                    total_rejected_forged.saturating_add(sym_out.stats.rejected_forged_probes);
                let stats = sym_out.stats;
                if let Some(hit) = sym_out.hit {
                    return Ok(FullWaterfallOutcome {
                        path_type: NetPathType::WanSymmetricP2p,
                        peer_addr: hit.peer_addr,
                        winning_socket: hit.winning_socket,
                        elapsed_ms: start.elapsed().as_millis() as u64,
                        rtt_min_us: hit.rtt_min_us,
                        rejected_forged_probes: total_rejected_forged,
                        symmetric_stats: Some(stats),
                    });
                }
                last_sym_stats = Some(stats);
            } else if local_sym && !peer_sym {
                // Local is NAT4 Symmetric, Peer is NAT2/NAT3 Cone -> Tier 4 NAT4 side.
                let peer_cone_addr = srflx_candidates[0].addr;
                let sym_out = match local_nat {
                    NatBehaviorType::SymmetricLinearDeltaNat4 => {
                        punch_linear_delta_nat4_side(
                            socket,
                            bundle,
                            peer_cone_addr,
                            &self.symmetric_config,
                            direct_deadline,
                        )
                        .await?
                    }
                    _ => {
                        punch_birthday_nat4_side(
                            bundle,
                            peer_cone_addr,
                            &self.symmetric_config,
                            direct_deadline,
                        )
                        .await?
                    }
                };
                total_rejected_forged =
                    total_rejected_forged.saturating_add(sym_out.stats.rejected_forged_probes);
                let stats = sym_out.stats;
                if let Some(hit) = sym_out.hit {
                    return Ok(FullWaterfallOutcome {
                        path_type: NetPathType::WanSymmetricP2p,
                        peer_addr: hit.peer_addr,
                        winning_socket: hit.winning_socket,
                        elapsed_ms: start.elapsed().as_millis() as u64,
                        rtt_min_us: hit.rtt_min_us,
                        rejected_forged_probes: total_rejected_forged,
                        symmetric_stats: Some(stats),
                    });
                }
                last_sym_stats = Some(stats);
            } else {
                // Dual NAT4 Symmetric per §3.1 flowchart:
                // Only attempt a bounded 300ms linear prediction if peer is linear-delta;
                // Dual Random NAT4 fails fast into Tier 5 Relay well within 2000ms.
                if peer_nat == NatBehaviorType::SymmetricLinearDeltaNat4
                    && bundle.nat_port_delta != 0
                {
                    let quick_deadline =
                        (tokio::time::Instant::now() + Duration::from_millis(300))
                            .min(direct_deadline);
                    let sym_out = punch_linear_delta_cone_side(
                        socket,
                        bundle,
                        srflx_candidates[0].addr,
                        &self.symmetric_config,
                        quick_deadline,
                    )
                    .await?;
                    total_rejected_forged =
                        total_rejected_forged.saturating_add(sym_out.stats.rejected_forged_probes);
                    let stats = sym_out.stats;
                    if let Some(hit) = sym_out.hit {
                        return Ok(FullWaterfallOutcome {
                            path_type: NetPathType::WanSymmetricP2p,
                            peer_addr: hit.peer_addr,
                            winning_socket: hit.winning_socket,
                            elapsed_ms: start.elapsed().as_millis() as u64,
                            rtt_min_us: hit.rtt_min_us,
                            rejected_forged_probes: total_rejected_forged,
                            symmetric_stats: Some(stats),
                        });
                    }
                    last_sym_stats = Some(stats);
                } else {
                    // Brief bounded probe in case a dual-NAT4 path unexpectedly allows direct traffic,
                    // capped at 250ms so Tier 5 Relay cutover completes deterministically <= 2000ms.
                    let quick_deadline =
                        (tokio::time::Instant::now() + Duration::from_millis(250))
                            .min(direct_deadline);
                    let (cone_win, rej) = cone_helper
                        .probe_wan_cone_sync(socket, bundle, &srflx_candidates, quick_deadline)
                        .await?;
                    total_rejected_forged = total_rejected_forged.saturating_add(rej);
                    if let Some(win) = cone_win {
                        return Ok(FullWaterfallOutcome {
                            path_type: NetPathType::WanSymmetricP2p,
                            peer_addr: win.peer_addr,
                            winning_socket: None,
                            elapsed_ms: start.elapsed().as_millis() as u64,
                            rtt_min_us: win.rtt_min_us,
                            rejected_forged_probes: total_rejected_forged,
                            symmetric_stats: None,
                        });
                    }
                }
            }
        }

        // --------------------------------------------------------------------
        // Tier 5: WanRelayFallback (Deterministic <= 2000 ms cutover)
        // --------------------------------------------------------------------
        if let Some(relay_addr) = bundle.relay_addr {
            return Ok(FullWaterfallOutcome {
                path_type: NetPathType::WanRelayFallback,
                peer_addr: relay_addr,
                winning_socket: None,
                elapsed_ms: start.elapsed().as_millis() as u64,
                rtt_min_us: 0,
                rejected_forged_probes: total_rejected_forged,
                symmetric_stats: last_sym_stats,
            });
        }

        Err(NetError::ConnectTimeout {
            elapsed_ms: start.elapsed().as_millis() as u64,
        })
    }

    /// Bidirectional `0xF1` pinhole probe loop used for Tier 1 (`WanIpv6Direct` SPI pinholing)
    /// and Tier 2 (`WanPortMapDirect`).
    async fn probe_direct_pinhole(
        &self,
        socket: &UdpSocket,
        bundle: &PeerCandidateBundle,
        candidates: &[&NetCandidate],
        _path_type: NetPathType,
        tier_hint: u8,
        deadline: tokio::time::Instant,
    ) -> Result<(Option<(SocketAddr, u32)>, u32), NetError> {
        let origin = Instant::now();
        let flags = if self.is_host_sender {
            PUNCH_FLAG_IS_HOST_SENDER
        } else {
            0
        };

        let mut next_round = 0u32;
        let mut next_send_at = tokio::time::Instant::now();
        let mut rx_buf = [0u8; 256];
        let mut tx_buf = [0u8; PUNCH_PROBE_WIRE_BYTES];
        let mut rejected_forged = 0u32;
        let mut got_ack = false;
        let mut answered_probe = false;
        let mut winning_peer: Option<SocketAddr> = None;
        let mut rtt_min_us = u32::MAX;
        let mut settle_deadline: Option<tokio::time::Instant> = None;

        loop {
            let now = tokio::time::Instant::now();
            let eff_deadline = match settle_deadline {
                Some(sd) => sd.min(deadline),
                None => deadline,
            };
            if now >= eff_deadline || (got_ack && answered_probe) {
                break;
            }

            if next_round < DIRECT_PINHOLE_PROBES && now >= next_send_at {
                next_round += 1;
                for c in candidates {
                    let pkt = build_signed_punch_probe(
                        &bundle.punch_key,
                        PUNCH_MSG_PROBE,
                        tier_hint,
                        flags,
                        c.candidate_id,
                        elapsed_us32(origin),
                        bundle.session_token,
                    );
                    let _ = write_punch_probe(&pkt, &mut tx_buf);
                    let _ = socket.send_to(&tx_buf, c.addr).await;
                }
                next_send_at = now + Duration::from_millis(DIRECT_PINHOLE_INTERVAL_MS);
            }

            let next_wake = if next_round < DIRECT_PINHOLE_PROBES {
                next_send_at.min(eff_deadline)
            } else {
                eff_deadline
            };

            match tokio::time::timeout_at(next_wake, socket.recv_from(&mut rx_buf)).await {
                Ok(Ok((n, src))) => {
                    if n == 0 || rx_buf[0] != ChannelId::PunchProbe as u8 {
                        continue;
                    }
                    let Some(pkt) = verify_incoming_punch_probe(
                        &rx_buf[..n],
                        &bundle.punch_key,
                        bundle.session_token,
                    ) else {
                        rejected_forged = rejected_forged.saturating_add(1);
                        continue;
                    };

                    match pkt.msg_kind {
                        PUNCH_MSG_PROBE | PUNCH_MSG_RELAY_UPGRADE => {
                            let ack = build_signed_punch_probe(
                                &bundle.punch_key,
                                PUNCH_MSG_ACK,
                                tier_hint,
                                flags,
                                pkt.candidate_id,
                                pkt.tx_ts_us32,
                                bundle.session_token,
                            );
                            let _ = write_punch_probe(&ack, &mut tx_buf);
                            let _ = socket.send_to(&tx_buf, src).await;
                            answered_probe = true;
                            if winning_peer.is_none() {
                                winning_peer = Some(src);
                            }
                            if !got_ack {
                                let probe = build_signed_punch_probe(
                                    &bundle.punch_key,
                                    PUNCH_MSG_PROBE,
                                    tier_hint,
                                    flags,
                                    pkt.candidate_id,
                                    elapsed_us32(origin),
                                    bundle.session_token,
                                );
                                let _ = write_punch_probe(&probe, &mut tx_buf);
                                let _ = socket.send_to(&tx_buf, src).await;
                            }
                        }
                        PUNCH_MSG_ACK => {
                            let rtt = elapsed_us32(origin).wrapping_sub(pkt.tx_ts_us32);
                            rtt_min_us = rtt_min_us.min(rtt);
                            winning_peer = Some(src);
                            got_ack = true;
                            if settle_deadline.is_none() {
                                settle_deadline =
                                    Some(tokio::time::Instant::now() + Duration::from_millis(20));
                            }
                        }
                        _ => {}
                    }
                }
                Ok(Err(err)) => {
                    tracing::debug!(error = %err, tier_hint, "direct pinhole recv error");
                }
                Err(_) => {}
            }
        }

        let win = if got_ack {
            winning_peer.map(|addr| (addr, if rtt_min_us == u32::MAX { 0 } else { rtt_min_us }))
        } else {
            None
        };
        Ok((win, rejected_forged))
    }
}

#[async_trait]
impl WaterfallConnector for FullWaterfallConnector {
    async fn connect_waterfall(
        &self,
        bundle: &PeerCandidateBundle,
        local_port: u16,
    ) -> Result<(NetPathType, SocketAddr), NetError> {
        let mux = SinglePortMux::bind_explicit(
            SocketAddr::new(self.bind_ip, local_port),
            DscpClass::Ef,
        )?;
        let outcome = self.connect_waterfall_on_socket(mux.socket(), bundle).await?;
        Ok((outcome.path_type, outcome.peer_addr))
    }
}

// ============================================================================
// Tier 5 Background Silent Relay-to-P2P Upgrade Scheduler (30 s / Net Switch)
// ============================================================================

/// Metadata identifying an active Tier 5 Relay binding so it can be torn down immediately
/// once a background silent P2P upgrade succeeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelayReleaseBinding {
    pub relay_addr: SocketAddr,
    pub session_id: u32,
    pub role: u8,
    pub bind_token: [u8; 16],
}

/// Outcome of [`RelayUpgradeScheduler::attempt_verified_silent_upgrade`].
#[derive(Debug, Clone)]
pub struct VerifiedRelayUpgrade {
    pub migration: MigrationCompleted,
    pub udp_release_sent: bool,
    pub signal_release_notified: bool,
}

/// Coordinates periodic (`30 s` default) and network-change-triggered background silent
/// re-punching while a session is running over `Tier 5: WanRelayFallback`, producing a 0-RTT
/// [`NetworkPathEvent`] upon direct P2P upgrade without disrupting active media streams.
#[derive(Debug, Clone)]
pub struct RelayUpgradeScheduler {
    upgrade_interval_ms: u64,
    last_attempt_unix_ms: u64,
    network_change_pending: bool,
    state: PathState,
    attempts_total: u64,
    upgrades_succeeded: u64,
}

impl RelayUpgradeScheduler {
    pub const fn new(initial_now_unix_ms: u64) -> Self {
        Self {
            upgrade_interval_ms: RELAY_SILENT_UPGRADE_INTERVAL_SEC * 1000,
            last_attempt_unix_ms: initial_now_unix_ms,
            network_change_pending: false,
            state: PathState::Active,
            attempts_total: 0,
            upgrades_succeeded: 0,
        }
    }

    pub const fn with_interval_secs(mut self, interval_secs: u64) -> Self {
        self.upgrade_interval_ms = interval_secs.saturating_mul(1000);
        self
    }

    #[inline]
    pub const fn upgrade_interval_secs(&self) -> u64 {
        self.upgrade_interval_ms / 1000
    }

    #[inline]
    pub const fn state(&self) -> PathState {
        self.state
    }

    #[inline]
    pub const fn attempts_total(&self) -> u64 {
        self.attempts_total
    }

    #[inline]
    pub const fn upgrades_succeeded(&self) -> u64 {
        self.upgrades_succeeded
    }

    /// Signals a network transition (e.g., `Wi-Fi <-> 5G` or IP change) so the scheduler
    /// triggers an immediate silent P2P re-punch without waiting for the 30s timer.
    pub fn on_network_change(&mut self) {
        self.network_change_pending = true;
    }

    /// Returns `true` iff the session is currently on `WanRelayFallback` and either a network
    /// change is pending or `>= upgrade_interval_secs` (default `30 s`) elapsed since last try.
    #[inline]
    pub const fn should_attempt_upgrade(
        &self,
        current_path: NetPathType,
        now_unix_ms: u64,
    ) -> bool {
        if !matches!(current_path, NetPathType::WanRelayFallback) {
            return false;
        }
        if self.network_change_pending {
            return true;
        }
        now_unix_ms.saturating_sub(self.last_attempt_unix_ms) >= self.upgrade_interval_ms
    }

    /// Executes a non-disruptive direct-only re-punch attempt over `socket`.
    ///
    /// If a direct P2P tier (`LanDirect` .. `WanSymmetricP2p`) succeeds, returns
    /// `Some((NetworkPathEvent, Option<UdpSocket>))` with `is_zero_rtt_migration = true`;
    /// otherwise returns `None` so the active Relay stream continues uninterrupted.
    pub async fn attempt_silent_upgrade(
        &mut self,
        connector: &FullWaterfallConnector,
        socket: &UdpSocket,
        bundle: &PeerCandidateBundle,
        session_id: u32,
        now_unix_ms: u64,
    ) -> Option<(NetworkPathEvent, Option<UdpSocket>)> {
        self.network_change_pending = false;
        self.last_attempt_unix_ms = now_unix_ms;
        self.attempts_total = self.attempts_total.saturating_add(1);
        self.state = PathState::RelayToP2pUpgrade;

        // Strip relay_addr so the silent probe only succeeds if a genuine direct P2P path opens.
        let mut direct_only = bundle.clone();
        direct_only.relay_addr = None;

        match connector
            .connect_waterfall_on_socket(socket, &direct_only)
            .await
        {
            Ok(outcome) if outcome.path_type != NetPathType::WanRelayFallback => {
                self.state = PathState::Active;
                self.upgrades_succeeded = self.upgrades_succeeded.saturating_add(1);
                let event = NetworkPathEvent {
                    session_id,
                    old_path: NetPathType::WanRelayFallback,
                    new_path: outcome.path_type,
                    active_profile: path_profile_for_path(outcome.path_type),
                    peer_addr: outcome.peer_addr,
                    rtt_us: outcome.rtt_min_us,
                    is_zero_rtt_migration: true,
                };
                Some((event, outcome.winning_socket))
            }
            _ => {
                self.state = PathState::Active;
                None
            }
        }
    }

    /// Full production background silent Relay-to-P2P upgrade executor:
    /// 1. Binds a **dedicated background probe socket** so live media over `active_mux` (Relay)
    ///    is NEVER interrupted while probing;
    /// 2. Runs direct-only `FullWaterfallConnector` (`Tier 0..4`, `relay_addr = None`) on the
    ///    background socket;
    /// 3. Once a direct P2P path opens, performs bidirectional `SessionID` + AEAD
    ///    `PATH_CHALLENGE`/`PATH_RESPONSE` validation and atomically swaps `active_mux`, updates
    ///    `session.active_peer_addr`, resets `pmtud` to `1200 B`, and arms the `600 ms` protection
    ///    window;
    /// 4. Sends an authenticated `ZBRU` UDP relay-release frame and/or `StandbySignalClient`
    ///    release notification to reclaim the old Tier 5 Relay binding immediately.
    #[allow(clippy::too_many_arguments)]
    pub async fn attempt_verified_silent_upgrade(
        &mut self,
        connector: &FullWaterfallConnector,
        active_mux: &mut SinglePortMux,
        pool: &mut ArenaSlabPool,
        session: &mut MuxCryptoSession,
        migration: &mut MigrationController,
        pmtud: &mut DplpmtudStateMachine,
        bundle: &PeerCandidateBundle,
        relay_binding: Option<&RelayReleaseBinding>,
        signal_client: Option<&StandbySignalClient>,
        now_unix_ms: u64,
        verify_timeout_ms: u64,
    ) -> Option<VerifiedRelayUpgrade> {
        self.network_change_pending = false;
        self.last_attempt_unix_ms = now_unix_ms;
        self.attempts_total = self.attempts_total.saturating_add(1);
        self.state = PathState::RelayToP2pUpgrade;

        // Dedicated probe socket isolates background probing from the live Relay media stream.
        let probe_bind = SocketAddr::new(connector.bind_ip, 0);
        let Ok(probe_mux) = SinglePortMux::bind_explicit(probe_bind, DscpClass::Ef) else {
            self.state = PathState::Active;
            return None;
        };

        let mut direct_only = bundle.clone();
        direct_only.relay_addr = None;

        let outcome = match connector
            .connect_waterfall_on_socket(probe_mux.socket(), &direct_only)
            .await
        {
            Ok(out) if out.path_type != NetPathType::WanRelayFallback => out,
            _ => {
                self.state = PathState::Active;
                return None;
            }
        };

        // If Tier 1/Tier 4 promoted an alternate winning socket, adopt it into `probe_mux`.
        let mut verified_mux = probe_mux;
        if let Some(winning_sock) = outcome.winning_socket {
            if verified_mux.swap_socket(winning_sock).is_err() {
                self.state = PathState::Active;
                return None;
            }
        }

        // Before swapping `active_mux`, capture the relay-release payload so we can release on
        // the relay path cleanly right after 0-RTT direct verification succeeds.
        let udp_release_frame = relay_binding.map(|rb| {
            (
                rb.relay_addr,
                encode_udp_relay_release_frame(rb.session_id, rb.role, &rb.bind_token),
            )
        });

        // Verify the newly punched direct path end-to-end with `SessionID` + AEAD
        // `PATH_CHALLENGE`/`PATH_RESPONSE` before switching live media off Relay.
        // Retain `old_relay_sock` briefly so the UDP `ZBRU` release frame is sent on the
        // original Relay socket's address family (avoiding EAFNOSUPPORT on IPv4 Relay -> IPv6 P2P).
        let (completed, old_relay_sock) = match execute_active_zero_rtt_migration_retaining_old_socket(
            active_mux,
            verified_mux,
            pool,
            session,
            migration,
            pmtud,
            outcome.peer_addr,
            outcome.path_type,
            true,
            None,
            now_unix_ms,
            verify_timeout_ms,
        )
        .await
        {
            Ok(pair) => pair,
            Err(_) => {
                self.state = PathState::Active;
                return None;
            }
        };

        let mut udp_release_sent = false;
        if let Some((relay_addr, frame)) = udp_release_frame {
            if old_relay_sock.send_to(&frame, relay_addr).await.is_ok() {
                udp_release_sent = true;
            }
        }
        drop(old_relay_sock);

        let mut signal_release_notified = false;
        if let (Some(client), Some(rb)) = (signal_client, relay_binding) {
            if client
                .notify_relay_released(
                    rb.session_id,
                    rb.role,
                    outcome.path_type as u8,
                    &rb.bind_token,
                )
                .await
                .is_ok()
            {
                signal_release_notified = true;
            }
        }

        self.state = PathState::Active;
        self.upgrades_succeeded = self.upgrades_succeeded.saturating_add(1);

        Some(VerifiedRelayUpgrade {
            migration: completed,
            udp_release_sent,
            signal_release_notified,
        })
    }
}
