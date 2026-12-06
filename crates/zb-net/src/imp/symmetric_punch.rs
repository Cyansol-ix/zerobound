use std::collections::HashSet;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use rand::Rng;
use tokio::net::UdpSocket;
use zb_proto::wire::write_punch_probe;
use zb_proto::{ChannelId, PunchProbePacket};

use crate::contract::{
    MAX_SYMMETRIC_DURATION_MS, MAX_SYMMETRIC_PROBE_BYTES, MAX_SYMMETRIC_SOCKETS,
    MAX_SYMMETRIC_TARGET_PORTS, NetError, PeerCandidateBundle,
};
use crate::imp::punch_cone::{
    PUNCH_FLAG_IS_HOST_SENDER, PUNCH_MSG_ACK, PUNCH_MSG_PROBE, PUNCH_TIER_SYMMETRIC,
    build_signed_punch_probe, elapsed_us32, verify_incoming_punch_probe,
};

/// Number of predicted ports probed in Stage A (Linear Port Delta Prediction) per §3.5.
pub const LINEAR_DELTA_PROBE_COUNT: usize = 32;
/// Minimum non-privileged ephemeral port.
pub const MIN_EPHEMERAL_PORT: u16 = 1024;
/// Wire size of one `0xF1` `PunchProbePacket` UDP payload (`32 B`).
const PUNCH_PROBE_UDP_BYTES: usize = core::mem::size_of::<PunchProbePacket>();
/// Conservative on-wire accounting per probe (`20B IPv4 + 8B UDP + 32B payload = 60 B`)
/// so even full L3+L4 traffic stays strictly `< MAX_SYMMETRIC_PROBE_BYTES` (`25_600 B`).
pub const ESTIMATED_WIRE_BYTES_PER_PROBE: usize = 60;

/// Configuration for Tier 4 (`WanSymmetricP2p`) linear-delta and controlled birthday-paradox punching.
/// All values are strictly clamped at runtime to the Milestone 0 contract caps (`64` sockets,
/// `256` target ports, `< 25_600 B`, `<= 1200 ms`).
#[derive(Debug, Clone)]
pub struct SymmetricPunchConfig {
    pub bind_ip: IpAddr,
    pub is_host_sender: bool,
    pub max_sockets: usize,
    pub max_target_ports: usize,
    pub max_duration_ms: u64,
    /// Target port pool `(min_port, max_port)` inclusive for Stage B random sampling.
    /// Defaults to `(1024, 65535)`, and may be narrowed to a carrier CGNAT port segment per §3.5.
    pub port_pool: (u16, u16),
}

impl SymmetricPunchConfig {
    pub const fn new(bind_ip: IpAddr, is_host_sender: bool) -> Self {
        Self {
            bind_ip,
            is_host_sender,
            max_sockets: MAX_SYMMETRIC_SOCKETS,
            max_target_ports: MAX_SYMMETRIC_TARGET_PORTS,
            max_duration_ms: MAX_SYMMETRIC_DURATION_MS,
            port_pool: (MIN_EPHEMERAL_PORT, u16::MAX),
        }
    }

    pub const fn with_port_pool(mut self, min_port: u16, max_port: u16) -> Self {
        let lo = if min_port < MIN_EPHEMERAL_PORT {
            MIN_EPHEMERAL_PORT
        } else {
            min_port
        };
        let hi = if max_port < lo { lo } else { max_port };
        self.port_pool = (lo, hi);
        self
    }

    pub const fn clamped_sockets(&self) -> usize {
        if self.max_sockets == 0 {
            1
        } else if self.max_sockets > MAX_SYMMETRIC_SOCKETS {
            MAX_SYMMETRIC_SOCKETS
        } else {
            self.max_sockets
        }
    }

    pub const fn clamped_target_ports(&self) -> usize {
        if self.max_target_ports == 0 {
            1
        } else if self.max_target_ports > MAX_SYMMETRIC_TARGET_PORTS {
            MAX_SYMMETRIC_TARGET_PORTS
        } else {
            self.max_target_ports
        }
    }

    pub const fn clamped_duration_ms(&self) -> u64 {
        if self.max_duration_ms == 0 {
            50
        } else if self.max_duration_ms > MAX_SYMMETRIC_DURATION_MS {
            MAX_SYMMETRIC_DURATION_MS
        } else {
            self.max_duration_ms
        }
    }
}

impl Default for SymmetricPunchConfig {
    fn default() -> Self {
        Self::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), false)
    }
}

/// Telemetry & resource budget accounting produced by Tier 4 symmetric punching.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SymmetricPunchStats {
    pub sockets_opened: usize,
    pub sockets_closed_immediately: usize,
    pub target_ports_probed: usize,
    pub probes_sent: usize,
    pub udp_payload_bytes: usize,
    pub estimated_wire_bytes: usize,
    pub duration_ms: u64,
    pub rejected_forged_probes: u32,
}

/// Successful Tier 4 (`WanSymmetricP2p`) hit with optional promoted temporary socket.
#[derive(Debug)]
pub struct SymmetricPunchHit {
    pub peer_addr: SocketAddr,
    pub rtt_min_us: u32,
    /// When the NAT4 birthday-paradox side hits on one of its 64 temporary sockets, that
    /// winning socket is returned here while the remaining 63 sockets have already been closed.
    pub winning_socket: Option<UdpSocket>,
}

/// Result of a Tier 4 symmetric punch attempt (includes budget stats even on miss).
#[derive(Debug)]
pub struct SymmetricPunchOutcome {
    pub hit: Option<SymmetricPunchHit>,
    pub stats: SymmetricPunchStats,
}

/// Estimates linear NAT4 port stride `delta` from 3 sequential STUN mapped ports `(p1, p2, p3)`
/// per §3.5: accepts `|d1 - d2| <= 2`, `1 <= |d1| <= 16`, same direction.
pub fn estimate_linear_port_delta(p1: u16, p2: u16, p3: u16) -> Option<i16> {
    let d1 = (p2 as i32) - (p1 as i32);
    let d2 = (p3 as i32) - (p2 as i32);
    if d1 == 0 || d2 == 0 || d1.signum() != d2.signum() {
        return None;
    }
    if (d1 - d2).abs() <= 2 && d1.abs() >= 1 && d1.abs() <= 16 {
        let avg = ((d1 + d2) as f32 / 2.0).round() as i16;
        if avg != 0 {
            return Some(avg);
        }
    }
    None
}

/// Generates up to `count` unique predicted ports `base + k * delta` (`k = 1..=count`)
/// staying strictly within non-privileged port range `1024..=65535`.
pub fn build_linear_delta_ports(base_port: u16, delta: i16, count: usize) -> Vec<u16> {
    let capped = count.min(MAX_SYMMETRIC_TARGET_PORTS);
    let step = if delta == 0 { 1i32 } else { delta as i32 };
    let span = (u16::MAX as i32) - (MIN_EPHEMERAL_PORT as i32) + 1;
    let mut ports = Vec::with_capacity(capped);
    let mut seen = HashSet::with_capacity(capped);

    for k in 1..=(capped as i32) {
        let raw = (base_port as i32) + k * step;
        let offset = (raw - MIN_EPHEMERAL_PORT as i32).rem_euclid(span);
        let port = (MIN_EPHEMERAL_PORT as i32 + offset) as u16;
        if seen.insert(port) {
            ports.push(port);
        }
    }
    ports
}

/// Samples up to `count` unique random ports from `[min_port, max_port]` (capped at `256`).
pub fn sample_unique_target_ports(min_port: u16, max_port: u16, count: usize) -> Vec<u16> {
    let lo = min_port.max(MIN_EPHEMERAL_PORT);
    let hi = max_port.max(lo);
    let pool_size = (hi as usize) - (lo as usize) + 1;
    let target = count.min(MAX_SYMMETRIC_TARGET_PORTS).min(pool_size);

    let mut rng = rand::thread_rng();
    let mut seen = HashSet::with_capacity(target);
    let mut out = Vec::with_capacity(target);

    if target * 2 >= pool_size {
        // Small pool: Fisher-Yates partial shuffle guarantees exact uniqueness in O(pool_size).
        let mut all: Vec<u16> = (lo..=hi).collect();
        for i in 0..target {
            let j = rng.gen_range(i..all.len());
            all.swap(i, j);
            out.push(all[i]);
        }
        return out;
    }

    while out.len() < target {
        let p = rng.gen_range(lo..=hi);
        if seen.insert(p) {
            out.push(p);
        }
    }
    out
}

#[inline]
fn can_spend_probe(stats: &SymmetricPunchStats) -> bool {
    stats.estimated_wire_bytes + ESTIMATED_WIRE_BYTES_PER_PROBE < MAX_SYMMETRIC_PROBE_BYTES
        && stats.udp_payload_bytes + PUNCH_PROBE_UDP_BYTES < MAX_SYMMETRIC_PROBE_BYTES
}

#[inline]
fn record_sent_probe(stats: &mut SymmetricPunchStats) {
    stats.probes_sent = stats.probes_sent.saturating_add(1);
    stats.udp_payload_bytes = stats.udp_payload_bytes.saturating_add(PUNCH_PROBE_UDP_BYTES);
    stats.estimated_wire_bytes = stats
        .estimated_wire_bytes
        .saturating_add(ESTIMATED_WIRE_BYTES_PER_PROBE);
}

// ============================================================================
// Stage A: Linear Port Delta Prediction (Cone Side & NAT4 Side)
// ============================================================================

/// Cone-NAT side of Stage A (`SymmetricLinearDeltaNat4` peer): sends paced probes to predicted
/// ports `base + k * delta` (`k = 1..=32`) and stops immediately once bidirectional ACK succeeds.
pub async fn punch_linear_delta_cone_side(
    socket: &UdpSocket,
    bundle: &PeerCandidateBundle,
    peer_srflx_addr: SocketAddr,
    config: &SymmetricPunchConfig,
    overall_deadline: tokio::time::Instant,
) -> Result<SymmetricPunchOutcome, NetError> {
    let origin = Instant::now();
    let max_dur = Duration::from_millis(config.clamped_duration_ms());
    let deadline = (tokio::time::Instant::now() + max_dur).min(overall_deadline);
    let flags = if config.is_host_sender {
        PUNCH_FLAG_IS_HOST_SENDER
    } else {
        0
    };

    let delta = if bundle.nat_port_delta != 0 {
        bundle.nat_port_delta
    } else {
        1
    };
    let ports = build_linear_delta_ports(peer_srflx_addr.port(), delta, LINEAR_DELTA_PROBE_COUNT);
    let mut stats = SymmetricPunchStats::default();
    let mut rx_buf = [0u8; 256];
    let mut tx_buf = [0u8; PUNCH_PROBE_UDP_BYTES];

    let mut next_port_idx = 0usize;
    let mut next_send_at = tokio::time::Instant::now();
    let mut winning_peer: Option<SocketAddr> = None;
    let mut rtt_min_us = u32::MAX;
    let mut got_ack = false;
    let mut answered_probe = false;
    let mut settle_deadline: Option<tokio::time::Instant> = None;

    loop {
        let now = tokio::time::Instant::now();
        let eff_deadline = match settle_deadline {
            Some(sd) => sd.min(deadline),
            None => deadline,
        };
        if now >= eff_deadline {
            break;
        }
        if got_ack && answered_probe {
            break;
        }

        // Send 2 predicted ports per 4ms tick so hits on k=1..4 finish with <= 8..16 probes.
        if !got_ack && next_port_idx < ports.len() && now >= next_send_at {
            for _ in 0..2 {
                if next_port_idx >= ports.len() || !can_spend_probe(&stats) {
                    break;
                }
                let port = ports[next_port_idx];
                let cid = next_port_idx as u32;
                next_port_idx += 1;
                let target = SocketAddr::new(peer_srflx_addr.ip(), port);

                let pkt = build_signed_punch_probe(
                    &bundle.punch_key,
                    PUNCH_MSG_PROBE,
                    PUNCH_TIER_SYMMETRIC,
                    flags,
                    cid,
                    elapsed_us32(origin),
                    bundle.session_token,
                );
                let _ = write_punch_probe(&pkt, &mut tx_buf);
                if socket.send_to(&tx_buf, target).await.is_ok() {
                    record_sent_probe(&mut stats);
                    stats.target_ports_probed = stats.target_ports_probed.saturating_add(1);
                }
            }
            next_send_at = now + Duration::from_millis(4);
        }

        let next_wake = if !got_ack && next_port_idx < ports.len() {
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
                    stats.rejected_forged_probes = stats.rejected_forged_probes.saturating_add(1);
                    continue;
                };

                match pkt.msg_kind {
                    PUNCH_MSG_PROBE => {
                        let ack = build_signed_punch_probe(
                            &bundle.punch_key,
                            PUNCH_MSG_ACK,
                            PUNCH_TIER_SYMMETRIC,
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
                        if !got_ack && can_spend_probe(&stats) {
                            let probe = build_signed_punch_probe(
                                &bundle.punch_key,
                                PUNCH_MSG_PROBE,
                                PUNCH_TIER_SYMMETRIC,
                                flags,
                                pkt.candidate_id,
                                elapsed_us32(origin),
                                bundle.session_token,
                            );
                            let _ = write_punch_probe(&probe, &mut tx_buf);
                            if socket.send_to(&tx_buf, src).await.is_ok() {
                                record_sent_probe(&mut stats);
                            }
                        }
                    }
                    PUNCH_MSG_ACK => {
                        let rtt = elapsed_us32(origin).wrapping_sub(pkt.tx_ts_us32);
                        rtt_min_us = rtt_min_us.min(rtt);
                        winning_peer = Some(src);
                        got_ack = true;
                        if settle_deadline.is_none() {
                            settle_deadline =
                                Some(tokio::time::Instant::now() + Duration::from_millis(25));
                        }
                    }
                    _ => {}
                }
            }
            Ok(Err(err)) => {
                tracing::debug!(error = %err, "linear-delta cone recv error");
            }
            Err(_) => {}
        }
    }

    stats.duration_ms = origin.elapsed().as_millis() as u64;
    let hit = if got_ack {
        winning_peer.map(|peer_addr| SymmetricPunchHit {
            peer_addr,
            rtt_min_us: if rtt_min_us == u32::MAX { 0 } else { rtt_min_us },
            winning_socket: None,
        })
    } else {
        None
    };

    Ok(SymmetricPunchOutcome { hit, stats })
}

/// Linear-Delta NAT4 side of Stage A: emits `0xF1` probes from the single local socket to the
/// Cone peer's known public address so the NAT4 allocates its predicted next port `base + delta`.
pub async fn punch_linear_delta_nat4_side(
    socket: &UdpSocket,
    bundle: &PeerCandidateBundle,
    peer_cone_addr: SocketAddr,
    config: &SymmetricPunchConfig,
    overall_deadline: tokio::time::Instant,
) -> Result<SymmetricPunchOutcome, NetError> {
    let origin = Instant::now();
    let max_dur = Duration::from_millis(config.clamped_duration_ms());
    let deadline = (tokio::time::Instant::now() + max_dur).min(overall_deadline);
    let flags = if config.is_host_sender {
        PUNCH_FLAG_IS_HOST_SENDER
    } else {
        0
    };

    let mut stats = SymmetricPunchStats::default();
    let mut rx_buf = [0u8; 256];
    let mut tx_buf = [0u8; PUNCH_PROBE_UDP_BYTES];
    let mut rounds = 0u32;
    let mut next_send_at = tokio::time::Instant::now();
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

        if rounds < 8 && now >= next_send_at && can_spend_probe(&stats) {
            rounds += 1;
            let pkt = build_signed_punch_probe(
                &bundle.punch_key,
                PUNCH_MSG_PROBE,
                PUNCH_TIER_SYMMETRIC,
                flags,
                rounds,
                elapsed_us32(origin),
                bundle.session_token,
            );
            let _ = write_punch_probe(&pkt, &mut tx_buf);
            if socket.send_to(&tx_buf, peer_cone_addr).await.is_ok() {
                record_sent_probe(&mut stats);
                if stats.target_ports_probed == 0 {
                    stats.target_ports_probed = 1;
                }
            }
            next_send_at = now + Duration::from_millis(15);
        }

        let next_wake = if rounds < 8 {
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
                    stats.rejected_forged_probes = stats.rejected_forged_probes.saturating_add(1);
                    continue;
                };

                match pkt.msg_kind {
                    PUNCH_MSG_PROBE => {
                        let ack = build_signed_punch_probe(
                            &bundle.punch_key,
                            PUNCH_MSG_ACK,
                            PUNCH_TIER_SYMMETRIC,
                            flags,
                            pkt.candidate_id,
                            pkt.tx_ts_us32,
                            bundle.session_token,
                        );
                        let _ = write_punch_probe(&ack, &mut tx_buf);
                        let _ = socket.send_to(&tx_buf, src).await;
                        answered_probe = true;
                        winning_peer = Some(src);
                        if !got_ack && can_spend_probe(&stats) {
                            let follow = build_signed_punch_probe(
                                &bundle.punch_key,
                                PUNCH_MSG_PROBE,
                                PUNCH_TIER_SYMMETRIC,
                                flags,
                                0xFFFF,
                                elapsed_us32(origin),
                                bundle.session_token,
                            );
                            let _ = write_punch_probe(&follow, &mut tx_buf);
                            if socket.send_to(&tx_buf, src).await.is_ok() {
                                record_sent_probe(&mut stats);
                            }
                        }
                    }
                    PUNCH_MSG_ACK => {
                        let rtt = elapsed_us32(origin).wrapping_sub(pkt.tx_ts_us32);
                        rtt_min_us = rtt_min_us.min(rtt);
                        winning_peer = Some(src);
                        got_ack = true;
                        if settle_deadline.is_none() {
                            settle_deadline =
                                Some(tokio::time::Instant::now() + Duration::from_millis(25));
                        }
                    }
                    _ => {}
                }
            }
            Ok(Err(err)) => {
                tracing::debug!(error = %err, "linear-delta nat4 recv error");
            }
            Err(_) => {}
        }
    }

    stats.duration_ms = origin.elapsed().as_millis() as u64;
    let hit = if got_ack {
        winning_peer.map(|peer_addr| SymmetricPunchHit {
            peer_addr,
            rtt_min_us: if rtt_min_us == u32::MAX { 0 } else { rtt_min_us },
            winning_socket: None,
        })
    } else {
        None
    };

    Ok(SymmetricPunchOutcome { hit, stats })
}

// ============================================================================
// Stage B: Controlled 64x256 Birthday Paradox Multi-Port Probing
// ============================================================================

/// NAT4 side of Stage B (`SymmetricRandomNat4` local vs Cone peer):
///
/// Opens up to `<= 64` temporary UDP sockets (`MAX_SYMMETRIC_SOCKETS`), fires 1 authenticated
/// `0xF1` probe per socket in paced batches of 16 toward `peer_cone_addr`, and **IMMEDIATELY
/// drops/closes all losing temporary sockets** (e.g., 63 sockets on hit, or all 64 on timeout)
/// while enforcing `< 25_600 B` and `<= 1200 ms` hard caps.
pub async fn punch_birthday_nat4_side(
    bundle: &PeerCandidateBundle,
    peer_cone_addr: SocketAddr,
    config: &SymmetricPunchConfig,
    overall_deadline: tokio::time::Instant,
) -> Result<SymmetricPunchOutcome, NetError> {
    let origin = Instant::now();
    let max_dur = Duration::from_millis(config.clamped_duration_ms());
    let deadline = (tokio::time::Instant::now() + max_dur).min(overall_deadline);
    let target_sockets = config.clamped_sockets();
    let flags = if config.is_host_sender {
        PUNCH_FLAG_IS_HOST_SENDER
    } else {
        0
    };

    let mut stats = SymmetricPunchStats::default();
    // Use nonblocking `std::net::UdpSocket` during the bounded 64-socket sweep so direct
    // nonblocking `recv_from` always polls the OS kernel socket buffer (without edge-triggered
    // readiness cache stalls) and allocates zero per-tick futures. The single winning socket is
    // promoted to `tokio::net::UdpSocket::from_std` while the remaining 63 are dropped immediately.
    let mut sockets: Vec<Option<std::net::UdpSocket>> = Vec::with_capacity(target_sockets);
    let mut rx_buf = [0u8; 256];
    let mut tx_buf = [0u8; PUNCH_PROBE_UDP_BYTES];

    let mut next_batch_at = tokio::time::Instant::now();
    // (sock, src, rtt_min, got_ack, answered_probe)
    let mut winner: Option<(std::net::UdpSocket, SocketAddr, u32, bool, bool)> = None;

    while tokio::time::Instant::now() < deadline && winner.is_none() {
        let now = tokio::time::Instant::now();

        // Open and fire in 4 paced batches of 16 sockets (up to 64 total per §3.5).
        if sockets.len() < target_sockets && now >= next_batch_at {
            let batch_end = (sockets.len() + 16).min(target_sockets);
            while sockets.len() < batch_end && can_spend_probe(&stats) {
                let idx = sockets.len();
                let sock = std::net::UdpSocket::bind(SocketAddr::new(config.bind_ip, 0))?;
                sock.set_nonblocking(true)?;
                let pkt = build_signed_punch_probe(
                    &bundle.punch_key,
                    PUNCH_MSG_PROBE,
                    PUNCH_TIER_SYMMETRIC,
                    flags,
                    idx as u32,
                    elapsed_us32(origin),
                    bundle.session_token,
                );
                let _ = write_punch_probe(&pkt, &mut tx_buf);
                if sock.send_to(&tx_buf, peer_cone_addr).is_ok() {
                    record_sent_probe(&mut stats);
                    stats.target_ports_probed = 1;
                }
                sockets.push(Some(sock));
                stats.sockets_opened = stats.sockets_opened.saturating_add(1);
            }
            next_batch_at = now + Duration::from_millis(15);
        }

        // Non-blocking sweep over all active temporary sockets for incoming authenticated 0xF1.
        for sock_slot in sockets.iter_mut() {
            let Some(sock) = sock_slot.as_ref() else {
                continue;
            };
            loop {
                match sock.recv_from(&mut rx_buf) {
                    Ok((n, src)) => {
                        if n == 0 || rx_buf[0] != ChannelId::PunchProbe as u8 {
                            continue;
                        }
                        let Some(pkt) = verify_incoming_punch_probe(
                            &rx_buf[..n],
                            &bundle.punch_key,
                            bundle.session_token,
                        ) else {
                            stats.rejected_forged_probes =
                                stats.rejected_forged_probes.saturating_add(1);
                            continue;
                        };

                        match pkt.msg_kind {
                            PUNCH_MSG_PROBE => {
                                // Immediate hit! Extract winning socket and reply with ACK + PROBE.
                                if let Some(win_sock) = sock_slot.take() {
                                    let ack = build_signed_punch_probe(
                                        &bundle.punch_key,
                                        PUNCH_MSG_ACK,
                                        PUNCH_TIER_SYMMETRIC,
                                        flags,
                                        pkt.candidate_id,
                                        pkt.tx_ts_us32,
                                        bundle.session_token,
                                    );
                                    let _ = write_punch_probe(&ack, &mut tx_buf);
                                    let _ = win_sock.send_to(&tx_buf, src);
                                    if can_spend_probe(&stats) {
                                        let probe = build_signed_punch_probe(
                                            &bundle.punch_key,
                                            PUNCH_MSG_PROBE,
                                            PUNCH_TIER_SYMMETRIC,
                                            flags,
                                            pkt.candidate_id,
                                            elapsed_us32(origin),
                                            bundle.session_token,
                                        );
                                        let _ = write_punch_probe(&probe, &mut tx_buf);
                                        if win_sock.send_to(&tx_buf, src).is_ok() {
                                            record_sent_probe(&mut stats);
                                        }
                                    }
                                    winner = Some((win_sock, src, u32::MAX, false, true));
                                }
                                break;
                            }
                            PUNCH_MSG_ACK => {
                                let rtt = elapsed_us32(origin).wrapping_sub(pkt.tx_ts_us32);
                                if let Some(win_sock) = sock_slot.take() {
                                    // Immediately echo an ACK so the Cone peer also receives
                                    // bidirectional confirmation even if its follow-up PROBE is in flight.
                                    let ack = build_signed_punch_probe(
                                        &bundle.punch_key,
                                        PUNCH_MSG_ACK,
                                        PUNCH_TIER_SYMMETRIC,
                                        flags,
                                        pkt.candidate_id,
                                        pkt.tx_ts_us32,
                                        bundle.session_token,
                                    );
                                    let _ = write_punch_probe(&ack, &mut tx_buf);
                                    let _ = win_sock.send_to(&tx_buf, src);
                                    winner = Some((win_sock, src, rtt, true, false));
                                }
                                break;
                            }
                            _ => {}
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
            if winner.is_some() {
                break;
            }
        }

        if winner.is_some() {
            break;
        }

        let sleep_until = (tokio::time::Instant::now() + Duration::from_millis(2)).min(deadline);
        tokio::time::sleep_until(sleep_until).await;
    }

    // IMMEDIATELY close/drop ALL remaining losing temporary sockets (63 on hit, or all 64 on miss).
    for slot in sockets.iter_mut() {
        if slot.take().is_some() {
            stats.sockets_closed_immediately = stats.sockets_closed_immediately.saturating_add(1);
        }
    }
    sockets.clear();

    // Promote the winning nonblocking std socket to Tokio UdpSocket and finish symmetric handshake.
    let hit = if let Some((std_win_sock, peer_addr, mut rtt_min_us, mut got_ack, mut answered_probe)) =
        winner
    {
        let win_sock = UdpSocket::from_std(std_win_sock)?;
        let confirm_window = if got_ack {
            Duration::from_millis(30)
        } else {
            Duration::from_millis(120)
        };
        let confirm_deadline = (tokio::time::Instant::now() + confirm_window).min(deadline);
        while !(got_ack && answered_probe) && tokio::time::Instant::now() < confirm_deadline {
            match tokio::time::timeout_at(confirm_deadline, win_sock.recv_from(&mut rx_buf)).await {
                Ok(Ok((n, src))) => {
                    if n == 0 || rx_buf[0] != ChannelId::PunchProbe as u8 {
                        continue;
                    }
                    let Some(pkt) = verify_incoming_punch_probe(
                        &rx_buf[..n],
                        &bundle.punch_key,
                        bundle.session_token,
                    ) else {
                        stats.rejected_forged_probes =
                            stats.rejected_forged_probes.saturating_add(1);
                        continue;
                    };
                    if pkt.msg_kind == PUNCH_MSG_PROBE {
                        let ack = build_signed_punch_probe(
                            &bundle.punch_key,
                            PUNCH_MSG_ACK,
                            PUNCH_TIER_SYMMETRIC,
                            flags,
                            pkt.candidate_id,
                            pkt.tx_ts_us32,
                            bundle.session_token,
                        );
                        let _ = write_punch_probe(&ack, &mut tx_buf);
                        let _ = win_sock.send_to(&tx_buf, src).await;
                        answered_probe = true;
                    } else if pkt.msg_kind == PUNCH_MSG_ACK {
                        let rtt = elapsed_us32(origin).wrapping_sub(pkt.tx_ts_us32);
                        rtt_min_us = rtt_min_us.min(rtt);
                        got_ack = true;
                    }
                }
                Ok(Err(_)) | Err(_) => break,
            }
        }
        Some(SymmetricPunchHit {
            peer_addr,
            rtt_min_us: if rtt_min_us == u32::MAX { 0 } else { rtt_min_us },
            winning_socket: Some(win_sock),
        })
    } else {
        None
    };

    stats.duration_ms = origin.elapsed().as_millis() as u64;
    Ok(SymmetricPunchOutcome { hit, stats })
}

/// Cone-NAT side of Stage B (Cone `NAT2/NAT3` local vs `SymmetricRandomNat4` peer):
///
/// Uses the single existing `socket` (opening 0 extra sockets) to probe up to `<= 256` unique
/// random target ports in `config.port_pool` within `<= 1200 ms` and `< 25_600 B`.
pub async fn punch_birthday_cone_side(
    socket: &UdpSocket,
    bundle: &PeerCandidateBundle,
    peer_ip: IpAddr,
    config: &SymmetricPunchConfig,
    overall_deadline: tokio::time::Instant,
) -> Result<SymmetricPunchOutcome, NetError> {
    let origin = Instant::now();
    let max_dur = Duration::from_millis(config.clamped_duration_ms());
    let deadline = (tokio::time::Instant::now() + max_dur).min(overall_deadline);
    let flags = if config.is_host_sender {
        PUNCH_FLAG_IS_HOST_SENDER
    } else {
        0
    };

    let target_ports = sample_unique_target_ports(
        config.port_pool.0,
        config.port_pool.1,
        config.clamped_target_ports(),
    );

    let mut stats = SymmetricPunchStats::default();
    let mut rx_buf = [0u8; 256];
    let mut tx_buf = [0u8; PUNCH_PROBE_UDP_BYTES];

    let mut next_idx = 0usize;
    let mut next_batch_at = tokio::time::Instant::now();
    let mut got_ack = false;
    let mut answered_probe = false;
    let mut winning_peer: Option<SocketAddr> = None;
    let mut rtt_min_us = u32::MAX;
    let mut settle_deadline: Option<tokio::time::Instant> = None;

    // 8 batches of 32 ports across ~700ms (comfortably inside the 1200ms hard cap).
    let batch_size = 32usize;
    let batch_interval_ms = 60u64;

    loop {
        let now = tokio::time::Instant::now();
        let eff_deadline = match settle_deadline {
            Some(sd) => sd.min(deadline),
            None => deadline,
        };
        if now >= eff_deadline || (got_ack && answered_probe) {
            break;
        }

        if !got_ack && next_idx < target_ports.len() && now >= next_batch_at {
            let batch_end = (next_idx + batch_size).min(target_ports.len());
            while next_idx < batch_end && can_spend_probe(&stats) {
                let port = target_ports[next_idx];
                let cid = next_idx as u32;
                next_idx += 1;
                let target = SocketAddr::new(peer_ip, port);

                let pkt = build_signed_punch_probe(
                    &bundle.punch_key,
                    PUNCH_MSG_PROBE,
                    PUNCH_TIER_SYMMETRIC,
                    flags,
                    cid,
                    elapsed_us32(origin),
                    bundle.session_token,
                );
                let _ = write_punch_probe(&pkt, &mut tx_buf);
                if socket.send_to(&tx_buf, target).await.is_ok() {
                    record_sent_probe(&mut stats);
                    stats.target_ports_probed = stats.target_ports_probed.saturating_add(1);
                }
            }
            next_batch_at = now + Duration::from_millis(batch_interval_ms);
        }

        let next_wake = if !got_ack && next_idx < target_ports.len() {
            next_batch_at.min(eff_deadline)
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
                    stats.rejected_forged_probes = stats.rejected_forged_probes.saturating_add(1);
                    continue;
                };

                match pkt.msg_kind {
                    PUNCH_MSG_PROBE => {
                        let ack = build_signed_punch_probe(
                            &bundle.punch_key,
                            PUNCH_MSG_ACK,
                            PUNCH_TIER_SYMMETRIC,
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
                        if !got_ack && can_spend_probe(&stats) {
                            let probe = build_signed_punch_probe(
                                &bundle.punch_key,
                                PUNCH_MSG_PROBE,
                                PUNCH_TIER_SYMMETRIC,
                                flags,
                                pkt.candidate_id,
                                elapsed_us32(origin),
                                bundle.session_token,
                            );
                            let _ = write_punch_probe(&probe, &mut tx_buf);
                            if socket.send_to(&tx_buf, src).await.is_ok() {
                                record_sent_probe(&mut stats);
                            }
                        }
                    }
                    PUNCH_MSG_ACK => {
                        let rtt = elapsed_us32(origin).wrapping_sub(pkt.tx_ts_us32);
                        rtt_min_us = rtt_min_us.min(rtt);
                        winning_peer = Some(src);
                        got_ack = true;
                        if settle_deadline.is_none() {
                            settle_deadline =
                                Some(tokio::time::Instant::now() + Duration::from_millis(25));
                        }
                    }
                    _ => {}
                }
            }
            Ok(Err(err)) => {
                tracing::debug!(error = %err, "birthday cone recv error");
            }
            Err(_) => {}
        }
    }

    stats.duration_ms = origin.elapsed().as_millis() as u64;
    let hit = if got_ack {
        winning_peer.map(|peer_addr| SymmetricPunchHit {
            peer_addr,
            rtt_min_us: if rtt_min_us == u32::MAX { 0 } else { rtt_min_us },
            winning_socket: None,
        })
    } else {
        None
    };

    Ok(SymmetricPunchOutcome { hit, stats })
}
