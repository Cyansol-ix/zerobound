use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use tokio::net::UdpSocket;
use zb_crypto::{sign_punch_probe, verify_punch_probe};
use zb_proto::wire::{parse_punch_probe, write_punch_probe};
use zb_proto::{
    ChannelId, NetPathType, PunchProbePacket, WAN_RELAY_FALLBACK_TIMEOUT_MS,
};

use crate::contract::{
    CandidateKind, NetCandidate, NetError, PeerCandidateBundle, WaterfallConnector,
};
use crate::imp::mux::{DscpClass, SinglePortMux};

pub const PUNCH_MSG_PROBE: u8 = 1;
pub const PUNCH_MSG_ACK: u8 = 2;
pub const PUNCH_MSG_RELAY_UPGRADE: u8 = 3;

pub const PUNCH_TIER_LAN: u8 = 0;
pub const PUNCH_TIER_IPV6: u8 = 1;
pub const PUNCH_TIER_PORTMAP: u8 = 2;
pub const PUNCH_TIER_STUN_CONE: u8 = 3;
pub const PUNCH_TIER_SYMMETRIC: u8 = 4;

pub const PUNCH_FLAG_IS_HOST_SENDER: u8 = 0x01;
pub const PUNCH_FLAG_URGENT_UPGRADE: u8 = 0x02;

pub const DEFAULT_LAN_DECISION_WINDOW_MS: u64 = 20;
pub const DEFAULT_LAN_STAGGER_MS: u64 = 2;
pub const DEFAULT_LAN_PROBES_PER_CANDIDATE: u32 = 3;
pub const DEFAULT_CONE_PROBE_ROUNDS: u32 = 4;
pub const DEFAULT_CONE_PROBE_INTERVAL_MS: u64 = 20;
pub const CONE_SYNC_SPIN_THRESHOLD_MS: u64 = 2;

const PUNCH_PROBE_WIRE_BYTES: usize = core::mem::size_of::<PunchProbePacket>();

/// Per-candidate Happy Eyeballs probe telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathProbeStats {
    pub candidate_id: u32,
    pub tier: NetPathType,
    pub peer_addr: SocketAddr,
    pub rtt_min_us: u32,
    pub rtt_max_us: u32,
    pub sent_count: u32,
    pub received_count: u32,
    pub iface_penalty_us: u32,
}

impl PathProbeStats {
    pub const fn new(
        candidate_id: u32,
        tier: NetPathType,
        peer_addr: SocketAddr,
        iface_penalty_us: u32,
    ) -> Self {
        Self {
            candidate_id,
            tier,
            peer_addr,
            rtt_min_us: u32::MAX,
            rtt_max_us: 0,
            sent_count: 0,
            received_count: 0,
            iface_penalty_us,
        }
    }

    pub fn record_rtt(&mut self, rtt_us: u32) {
        self.received_count = self.received_count.saturating_add(1);
        if rtt_us < self.rtt_min_us {
            self.rtt_min_us = rtt_us;
        }
        if rtt_us > self.rtt_max_us {
            self.rtt_max_us = rtt_us;
        }
    }

    #[inline]
    pub const fn jitter_us(&self) -> u32 {
        if self.received_count == 0 {
            0
        } else {
            self.rtt_max_us.saturating_sub(self.rtt_min_us)
        }
    }

    #[inline]
    pub const fn loss_count(&self) -> u32 {
        self.sent_count.saturating_sub(self.received_count)
    }

    #[inline]
    pub fn cost_us(&self) -> u64 {
        if self.received_count == 0 {
            return u64::MAX;
        }
        compute_path_cost_us(
            self.rtt_min_us,
            self.jitter_us(),
            self.iface_penalty_us,
            self.loss_count(),
        )
    }
}

/// Happy Eyeballs path cost function per §2.4:
/// `Cost(path) = RTT_min + 2.5 * Jitter + Penalty_iface + 5000 * LossCount` (in microseconds).
#[inline]
pub fn compute_path_cost_us(
    rtt_min_us: u32,
    jitter_us: u32,
    penalty_iface_us: u32,
    loss_count: u32,
) -> u64 {
    let cost = (rtt_min_us as f64)
        + 2.5 * (jitter_us as f64)
        + (penalty_iface_us as f64)
        + 5000.0 * (loss_count as f64);
    cost.round().max(0.0) as u64
}

/// Builds and signs a 32-byte `0xF1` `PunchProbePacket` with HMAC-BLAKE2s-128.
pub fn build_signed_punch_probe(
    punch_key: &[u8; 32],
    msg_kind: u8,
    tier_hint: u8,
    flags: u8,
    candidate_id: u32,
    tx_ts_us32: u32,
    session_token: u32,
) -> PunchProbePacket {
    let mut pkt = PunchProbePacket {
        channel_type: ChannelId::PunchProbe as u8,
        msg_kind,
        tier_hint,
        flags,
        candidate_id,
        tx_ts_us32,
        session_token,
        hmac_tag: [0u8; 16],
    };
    sign_punch_probe(punch_key, &mut pkt);
    pkt
}

/// Parses and authenticates an incoming 32-byte `0xF1` `PunchProbePacket`.
/// Returns `None` if malformed, wrong channel, mismatched `session_token`, or forged HMAC tag.
pub fn verify_incoming_punch_probe(
    raw: &[u8],
    punch_key: &[u8; 32],
    expected_session_token: u32,
) -> Option<PunchProbePacket> {
    let (pkt, _) = parse_punch_probe(raw).ok()?;
    if pkt.channel_type != ChannelId::PunchProbe as u8 {
        return None;
    }
    if pkt.session_token != expected_session_token {
        return None;
    }
    if !verify_punch_probe(punch_key, &pkt) {
        return None;
    }
    Some(pkt)
}

#[inline]
pub(crate) fn tier_hint_for_path(path: NetPathType) -> u8 {
    match path {
        NetPathType::LanDirect => PUNCH_TIER_LAN,
        NetPathType::WanIpv6Direct => PUNCH_TIER_IPV6,
        NetPathType::WanPortMapDirect => PUNCH_TIER_PORTMAP,
        NetPathType::WanStunConeP2p => PUNCH_TIER_STUN_CONE,
        NetPathType::WanSymmetricP2p => PUNCH_TIER_SYMMETRIC,
        NetPathType::WanRelayFallback => PUNCH_TIER_STUN_CONE,
    }
}

#[inline]
pub(crate) fn path_for_candidate_kind(kind: CandidateKind) -> NetPathType {
    match kind {
        CandidateKind::HostLan => NetPathType::LanDirect,
        CandidateKind::Ipv6Global => NetPathType::WanIpv6Direct,
        CandidateKind::PortMapped => NetPathType::WanPortMapDirect,
        CandidateKind::ServerReflexive => NetPathType::WanStunConeP2p,
        CandidateKind::Relay => NetPathType::WanRelayFallback,
    }
}

#[inline]
pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[inline]
pub(crate) fn elapsed_us32(origin: Instant) -> u32 {
    origin.elapsed().as_micros() as u32
}

/// Waits until `punch_start_unix_ms` with sub-millisecond alignment (`< 10 ms` spec target),
/// bounded strictly by a monotonic deadline so wall-clock jumps can never hang the spin loop.
pub(crate) async fn wait_for_sync_window_until(
    punch_start_unix_ms: u64,
    overall_deadline: tokio::time::Instant,
) {
    if punch_start_unix_ms == 0 {
        return;
    }
    let now_ms = now_unix_ms();
    if punch_start_unix_ms <= now_ms {
        return;
    }
    let mono_now = tokio::time::Instant::now();
    let remaining_budget = overall_deadline
        .saturating_duration_since(mono_now)
        .as_millis() as u64;
    // Never spend more than half the total waterfall budget waiting for a sync timestamp.
    let wait_ms = (punch_start_unix_ms - now_ms).min(remaining_budget / 2);
    if wait_ms == 0 {
        return;
    }
    let mono_deadline = (mono_now + Duration::from_millis(wait_ms)).min(overall_deadline);
    if wait_ms > CONE_SYNC_SPIN_THRESHOLD_MS {
        let sleep_until =
            (mono_deadline - Duration::from_millis(CONE_SYNC_SPIN_THRESHOLD_MS)).min(overall_deadline);
        tokio::time::sleep_until(sleep_until).await;
    }
    let target_ms = now_ms.saturating_add(wait_ms);
    while tokio::time::Instant::now() < mono_deadline && now_unix_ms() < target_ms {
        tokio::task::yield_now().await;
    }
}

/// Outcome metadata produced by [`ConeWaterfallConnector::connect_waterfall_on_socket`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaterfallOutcome {
    pub path_type: NetPathType,
    pub peer_addr: SocketAddr,
    pub winning_cost_us: u64,
    pub rtt_min_us: u32,
    pub rejected_forged_probes: u32,
}

/// Implements Tier 0 (`LanDirect` Happy Eyeballs) and Tier 1/2/3 (`WanStunConeP2p`
/// synchronized `< 10 ms` window bidirectional `0xF1` authenticated punching).
#[derive(Debug, Clone)]
pub struct ConeWaterfallConnector {
    pub bind_ip: IpAddr,
    pub is_host_sender: bool,
    pub iface_penalty_us: u32,
    pub lan_window_ms: u64,
    pub total_timeout_ms: u64,
    pub cone_probe_rounds: u32,
    pub cone_probe_interval_ms: u64,
}

impl ConeWaterfallConnector {
    pub const fn new(is_host_sender: bool) -> Self {
        Self {
            bind_ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            is_host_sender,
            iface_penalty_us: 0,
            lan_window_ms: DEFAULT_LAN_DECISION_WINDOW_MS,
            total_timeout_ms: WAN_RELAY_FALLBACK_TIMEOUT_MS,
            cone_probe_rounds: DEFAULT_CONE_PROBE_ROUNDS,
            cone_probe_interval_ms: DEFAULT_CONE_PROBE_INTERVAL_MS,
        }
    }

    pub const fn with_bind_ip(mut self, bind_ip: IpAddr) -> Self {
        self.bind_ip = bind_ip;
        self
    }

    pub const fn with_iface_penalty_us(mut self, penalty_us: u32) -> Self {
        self.iface_penalty_us = penalty_us;
        self
    }

    pub const fn with_timeouts(mut self, lan_window_ms: u64, total_timeout_ms: u64) -> Self {
        self.lan_window_ms = lan_window_ms;
        self.total_timeout_ms = total_timeout_ms;
        self
    }

    /// Runs the Tier 0 (`LanDirect`) -> Tier 1/2/3 (`WanIpv6Direct` / `WanPortMapDirect` /
    /// `WanStunConeP2p`) authenticated `0xF1` waterfall directly over an existing `UdpSocket`.
    pub async fn connect_waterfall_on_socket(
        &self,
        socket: &UdpSocket,
        bundle: &PeerCandidateBundle,
    ) -> Result<WaterfallOutcome, NetError> {
        let start = Instant::now();
        let overall_deadline =
            tokio::time::Instant::now() + Duration::from_millis(self.total_timeout_ms.max(20));
        let mut total_rejected_forged = 0u32;

        // Stage 1: Tier 0 LanDirect (Happy Eyeballs staggered 2ms probing, 20ms window)
        let mut lan_candidates: Vec<&NetCandidate> = bundle
            .candidates
            .iter()
            .filter(|c| c.kind == CandidateKind::HostLan)
            .collect();
        lan_candidates.sort_by_key(|a| std::cmp::Reverse(a.priority));

        if !lan_candidates.is_empty() {
            let (outcome, rejected) = self
                .probe_lan_happy_eyeballs(socket, bundle, &lan_candidates, overall_deadline)
                .await?;
            total_rejected_forged = total_rejected_forged.saturating_add(rejected);
            if let Some(mut win) = outcome {
                win.rejected_forged_probes = total_rejected_forged;
                return Ok(win);
            }
        }

        // Stage 2: Tier 1/2/3 WAN Direct / Cone NAT Synchronized (< 10ms) Simultaneous Open
        let mut wan_candidates: Vec<&NetCandidate> = bundle
            .candidates
            .iter()
            .filter(|c| {
                matches!(
                    c.kind,
                    CandidateKind::Ipv6Global
                        | CandidateKind::PortMapped
                        | CandidateKind::ServerReflexive
                )
            })
            .collect();
        wan_candidates.sort_by(|a, b| {
            path_for_candidate_kind(a.kind)
                .cmp(&path_for_candidate_kind(b.kind))
                .then_with(|| b.priority.cmp(&a.priority))
        });

        if !wan_candidates.is_empty() {
            // Wait for synchronized `punch_start_unix_ms` (< 10ms window alignment).
            self.wait_for_sync_window(bundle.punch_start_unix_ms, overall_deadline)
                .await;

            let (outcome, rejected) = self
                .probe_wan_cone_sync(socket, bundle, &wan_candidates, overall_deadline)
                .await?;
            total_rejected_forged = total_rejected_forged.saturating_add(rejected);
            if let Some(mut win) = outcome {
                win.rejected_forged_probes = total_rejected_forged;
                return Ok(win);
            }
        }

        // Stage 3: Relay fallback only if direct tiers failed and relay_addr was supplied.
        if let Some(relay_addr) = bundle.relay_addr {
            return Ok(WaterfallOutcome {
                path_type: NetPathType::WanRelayFallback,
                peer_addr: relay_addr,
                winning_cost_us: u64::MAX,
                rtt_min_us: 0,
                rejected_forged_probes: total_rejected_forged,
            });
        }

        Err(NetError::ConnectTimeout {
            elapsed_ms: start.elapsed().as_millis() as u64,
        })
    }

    /// Waits until `punch_start_unix_ms` with sub-millisecond alignment (< 10ms spec target).
    async fn wait_for_sync_window(
        &self,
        punch_start_unix_ms: u64,
        overall_deadline: tokio::time::Instant,
    ) {
        wait_for_sync_window_until(punch_start_unix_ms, overall_deadline).await;
    }

    pub(crate) async fn probe_lan_happy_eyeballs(
        &self,
        socket: &UdpSocket,
        bundle: &PeerCandidateBundle,
        candidates: &[&NetCandidate],
        overall_deadline: tokio::time::Instant,
    ) -> Result<(Option<WaterfallOutcome>, u32), NetError> {
        let origin = Instant::now();
        let window_deadline = (tokio::time::Instant::now()
            + Duration::from_millis(self.lan_window_ms.max(5)))
        .min(overall_deadline);

        let flags = if self.is_host_sender {
            PUNCH_FLAG_IS_HOST_SENDER
        } else {
            0
        };

        let mut stats_by_id: HashMap<u32, PathProbeStats> = HashMap::new();
        for c in candidates {
            stats_by_id.insert(
                c.candidate_id,
                PathProbeStats::new(c.candidate_id, NetPathType::LanDirect, c.addr, self.iface_penalty_us),
            );
        }

        let mut send_schedule: Vec<(tokio::time::Instant, u32, SocketAddr)> =
            Vec::with_capacity(candidates.len() * DEFAULT_LAN_PROBES_PER_CANDIDATE as usize);
        let base_instant = tokio::time::Instant::now();
        for (idx, c) in candidates.iter().enumerate() {
            let stagger = Duration::from_millis((idx as u64) * DEFAULT_LAN_STAGGER_MS);
            for rep in 0..DEFAULT_LAN_PROBES_PER_CANDIDATE {
                let fire_at = base_instant + stagger + Duration::from_millis(rep as u64);
                send_schedule.push((fire_at, c.candidate_id, c.addr));
            }
        }
        send_schedule.sort_by_key(|(at, _, _)| *at);

        let mut next_send_idx = 0usize;
        let mut rx_buf = [0u8; 256];
        let mut tx_buf = [0u8; PUNCH_PROBE_WIRE_BYTES];
        let mut rejected_forged = 0u32;
        let mut answered_peer_probe = false;
        let mut ack_deadline: Option<tokio::time::Instant> = None;

        loop {
            let now = tokio::time::Instant::now();
            while next_send_idx < send_schedule.len() && send_schedule[next_send_idx].0 <= now {
                let (_, cid, addr) = send_schedule[next_send_idx];
                next_send_idx += 1;

                let pkt = build_signed_punch_probe(
                    &bundle.punch_key,
                    PUNCH_MSG_PROBE,
                    PUNCH_TIER_LAN,
                    flags,
                    cid,
                    elapsed_us32(origin),
                    bundle.session_token,
                );
                let _ = write_punch_probe(&pkt, &mut tx_buf);
                if socket.send_to(&tx_buf, addr).await.is_ok() {
                    if let Some(st) = stats_by_id.get_mut(&cid) {
                        st.sent_count = st.sent_count.saturating_add(1);
                    }
                }
            }

            let effective_deadline = match ack_deadline {
                Some(ad) => ad.min(window_deadline),
                None => window_deadline,
            };
            if now >= effective_deadline {
                break;
            }

            // Early-exit optimization per §2.4: top wired candidate got all 3 ACKs with RTT < 1ms
            // and peer probe has been answered.
            if answered_peer_probe {
                if let Some(top) = stats_by_id.get(&candidates[0].candidate_id) {
                    if top.received_count >= DEFAULT_LAN_PROBES_PER_CANDIDATE
                        && top.rtt_min_us < 1_000
                        && origin.elapsed() >= Duration::from_millis(3)
                    {
                        break;
                    }
                }
            }

            let next_wake = if next_send_idx < send_schedule.len() {
                send_schedule[next_send_idx].0.min(effective_deadline)
            } else {
                effective_deadline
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
                                pkt.tier_hint,
                                flags,
                                pkt.candidate_id,
                                pkt.tx_ts_us32,
                                bundle.session_token,
                            );
                            let _ = write_punch_probe(&ack, &mut tx_buf);
                            let _ = socket.send_to(&tx_buf, src).await;
                            answered_peer_probe = true;
                        }
                        PUNCH_MSG_ACK => {
                            let rtt_us = elapsed_us32(origin).wrapping_sub(pkt.tx_ts_us32);
                            if let Some(st) = stats_by_id.get_mut(&pkt.candidate_id) {
                                st.peer_addr = src;
                                st.record_rtt(rtt_us);
                            } else if let Some(st) =
                                stats_by_id.values_mut().find(|s| s.peer_addr == src)
                            {
                                st.record_rtt(rtt_us);
                            }
                            if ack_deadline.is_none() && answered_peer_probe {
                                ack_deadline = Some(
                                    tokio::time::Instant::now() + Duration::from_millis(6),
                                );
                            }
                        }
                        _ => {}
                    }
                }
                Ok(Err(err)) => {
                    tracing::debug!(error = %err, "LAN Happy Eyeballs recv error");
                }
                Err(_) => {}
            }
        }

        let winner = stats_by_id
            .values()
            .filter(|st| st.received_count > 0)
            .min_by_key(|st| st.cost_us())
            .map(|st| WaterfallOutcome {
                path_type: NetPathType::LanDirect,
                peer_addr: st.peer_addr,
                winning_cost_us: st.cost_us(),
                rtt_min_us: st.rtt_min_us,
                rejected_forged_probes: rejected_forged,
            });

        Ok((winner, rejected_forged))
    }

    pub(crate) async fn probe_wan_cone_sync(
        &self,
        socket: &UdpSocket,
        bundle: &PeerCandidateBundle,
        candidates: &[&NetCandidate],
        overall_deadline: tokio::time::Instant,
    ) -> Result<(Option<WaterfallOutcome>, u32), NetError> {
        let origin = Instant::now();
        let flags = if self.is_host_sender {
            PUNCH_FLAG_IS_HOST_SENDER
        } else {
            0
        };

        let mut stats_by_id: HashMap<u32, PathProbeStats> = HashMap::new();
        for c in candidates {
            stats_by_id.insert(
                c.candidate_id,
                PathProbeStats::new(
                    c.candidate_id,
                    path_for_candidate_kind(c.kind),
                    c.addr,
                    self.iface_penalty_us,
                ),
            );
        }

        let mut next_round = 0u32;
        let mut next_send_at = tokio::time::Instant::now();
        let mut rx_buf = [0u8; 256];
        let mut tx_buf = [0u8; PUNCH_PROBE_WIRE_BYTES];
        let mut rejected_forged = 0u32;
        let mut got_ack = false;
        let mut answered_peer_probe = false;
        let mut settle_deadline: Option<tokio::time::Instant> = None;

        loop {
            let now = tokio::time::Instant::now();

            if next_round < self.cone_probe_rounds && now >= next_send_at {
                next_round += 1;
                for c in candidates {
                    let path_type = path_for_candidate_kind(c.kind);
                    let pkt = build_signed_punch_probe(
                        &bundle.punch_key,
                        PUNCH_MSG_PROBE,
                        tier_hint_for_path(path_type),
                        flags,
                        c.candidate_id,
                        elapsed_us32(origin),
                        bundle.session_token,
                    );
                    let _ = write_punch_probe(&pkt, &mut tx_buf);
                    if socket.send_to(&tx_buf, c.addr).await.is_ok() {
                        if let Some(st) = stats_by_id.get_mut(&c.candidate_id) {
                            st.sent_count = st.sent_count.saturating_add(1);
                        }
                    }
                }
                next_send_at = now + Duration::from_millis(self.cone_probe_interval_ms.max(5));
            }

            let effective_deadline = match settle_deadline {
                Some(sd) => sd.min(overall_deadline),
                None => overall_deadline,
            };
            if now >= effective_deadline {
                break;
            }
            if got_ack && answered_peer_probe {
                // Both directions verified; exit promptly.
                break;
            }

            let next_wake = if next_round < self.cone_probe_rounds {
                next_send_at.min(effective_deadline)
            } else {
                effective_deadline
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
                                pkt.tier_hint,
                                flags,
                                pkt.candidate_id,
                                pkt.tx_ts_us32,
                                bundle.session_token,
                            );
                            let _ = write_punch_probe(&ack, &mut tx_buf);
                            let _ = socket.send_to(&tx_buf, src).await;
                            answered_peer_probe = true;
                        }
                        PUNCH_MSG_ACK => {
                            let rtt_us = elapsed_us32(origin).wrapping_sub(pkt.tx_ts_us32);
                            if let Some(st) = stats_by_id.get_mut(&pkt.candidate_id) {
                                st.peer_addr = src;
                                st.record_rtt(rtt_us);
                            } else if let Some(st) =
                                stats_by_id.values_mut().find(|s| s.peer_addr == src)
                            {
                                st.record_rtt(rtt_us);
                            }
                            got_ack = true;
                            if settle_deadline.is_none() {
                                // Brief grace window so the remote peer's in-flight PROBE can be
                                // ACKed symmetrically without race conditions.
                                settle_deadline = Some(
                                    tokio::time::Instant::now() + Duration::from_millis(25),
                                );
                            }
                        }
                        _ => {}
                    }
                }
                Ok(Err(err)) => {
                    tracing::debug!(error = %err, "WAN Cone punch recv error");
                }
                Err(_) => {}
            }
        }

        // Select winning reachable candidate: lowest tier first (IPv6 < PortMap < Cone),
        // breaking ties by lowest Happy Eyeballs Cost(path).
        let winner = stats_by_id
            .values()
            .filter(|st| st.received_count > 0)
            .min_by(|a, b| a.tier.cmp(&b.tier).then_with(|| a.cost_us().cmp(&b.cost_us())))
            .map(|st| WaterfallOutcome {
                path_type: st.tier,
                peer_addr: st.peer_addr,
                winning_cost_us: st.cost_us(),
                rtt_min_us: st.rtt_min_us,
                rejected_forged_probes: rejected_forged,
            });

        Ok((winner, rejected_forged))
    }
}

#[async_trait]
impl WaterfallConnector for ConeWaterfallConnector {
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
