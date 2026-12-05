use std::net::SocketAddr;

use dashmap::DashMap;
use rand::RngCore;
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use zb_proto::{DeviceCode9, DeviceId, NetPathType, WAN_RELAY_FALLBACK_TIMEOUT_MS};

use crate::registry::{CandidateKind, EndpointCandidate, NatType, OnlineDeviceRecord};

/// Maximum permitted launch skew between peers for synchronized simultaneous UDP open.
pub const MAX_PUNCH_SYNC_WINDOW_MS: u64 = 10;
/// Scheduling safety buffer beyond the slower peer's one-way delivery latency.
pub const PUNCH_SAFETY_MARGIN_MS: u64 = 20;
/// Minimum lead time from server dispatch to synchronized punch launch.
pub const MIN_PUNCH_LEAD_MS: u64 = 25;
/// Maximum lead time clamp so extreme RTT spikes never stall connection setup.
pub const MAX_PUNCH_LEAD_MS: u64 = 500;
/// Active punch transaction retention TTL for duplicate token prevention.
pub const PUNCH_TX_TTL_MS: u64 = 30_000;
/// Stage A linear NAT4 port prediction burst count (doc §3.5).
pub const LINEAR_NAT4_PREDICT_COUNT: usize = 32;

#[derive(Debug, Error)]
pub enum PunchError {
    #[error("peer candidate list is empty")]
    NoCandidates,
    #[error("failed to allocate unique non-zero session token")]
    TokenExhausted,
    #[error("invalid RTT measurement")]
    InvalidRtt,
}

/// Serializable waterfall tier hint matching `zb_proto::NetPathType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecommendedTier {
    LanDirect,
    WanIpv6Direct,
    WanPortMapDirect,
    WanStunConeP2p,
    WanSymmetricP2p,
    WanRelayFallback,
}

impl From<NetPathType> for RecommendedTier {
    fn from(value: NetPathType) -> Self {
        match value {
            NetPathType::LanDirect => Self::LanDirect,
            NetPathType::WanIpv6Direct => Self::WanIpv6Direct,
            NetPathType::WanPortMapDirect => Self::WanPortMapDirect,
            NetPathType::WanStunConeP2p => Self::WanStunConeP2p,
            NetPathType::WanSymmetricP2p => Self::WanSymmetricP2p,
            NetPathType::WanRelayFallback => Self::WanRelayFallback,
        }
    }
}

impl From<RecommendedTier> for NetPathType {
    fn from(value: RecommendedTier) -> Self {
        match value {
            RecommendedTier::LanDirect => NetPathType::LanDirect,
            RecommendedTier::WanIpv6Direct => NetPathType::WanIpv6Direct,
            RecommendedTier::WanPortMapDirect => NetPathType::WanPortMapDirect,
            RecommendedTier::WanStunConeP2p => NetPathType::WanStunConeP2p,
            RecommendedTier::WanSymmetricP2p => NetPathType::WanSymmetricP2p,
            RecommendedTier::WanRelayFallback => NetPathType::WanRelayFallback,
        }
    }
}

/// Input parameters for one peer participating in a synchronized hole punch.
#[derive(Debug, Clone)]
pub struct PeerPunchContext {
    pub device_id: DeviceId,
    pub device_code: DeviceCode9,
    pub nat_type: NatType,
    pub port_delta: Option<i16>,
    pub candidates: Vec<EndpointCandidate>,
    pub measured_rtt_ms: u32,
}

impl From<&OnlineDeviceRecord> for PeerPunchContext {
    fn from(rec: &OnlineDeviceRecord) -> Self {
        Self {
            device_id: rec.device_id(),
            device_code: rec.device_code9(),
            nat_type: rec.nat_type,
            port_delta: rec.port_delta,
            candidates: rec.candidates.clone(),
            measured_rtt_ms: rec.measured_rtt_ms,
        }
    }
}

/// Synchronized P2P hole-punch invitation dispatched to each peer over signaling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PunchInvite {
    pub target_device_id: [u8; 16],
    pub peer_device_id: [u8; 16],
    pub peer_device_code: u32,
    pub peer_nat_type: NatType,
    pub peer_port_delta: Option<i16>,
    pub peer_candidates: Vec<EndpointCandidate>,
    /// Optional predicted peer ports when peer is a linear symmetric NAT4 (`1 <= delta <= 16`).
    pub predicted_peer_ports: Vec<u16>,
    /// Temporary 32-byte CSPRNG key for `0xF1` HMAC-BLAKE2s-128 punch probe authentication.
    pub punch_key: [u8; 32],
    /// Non-zero 32-bit transaction token embedded in `0xF1` probes to prevent cross-session replay.
    pub session_token: u32,
    /// Server-calibrated UNIX epoch timestamp (ms) at which both peers fire `0xF1` probes.
    pub punch_start_unix_ms: u64,
    /// RTT-compensated relative delay (ms) from receipt of this invite until firing `0xF1` probes.
    pub start_delay_ms: u64,
    /// Target synchronization error budget (strictly <= 10ms).
    pub sync_window_ms: u64,
    /// Total waterfall fallback timeout (2000ms) before entering Tier 5 encrypted micro-relay.
    pub waterfall_timeout_ms: u64,
    /// Initial recommended P2P waterfall tier.
    pub recommended_tier: RecommendedTier,
    /// True if recipient acts as Host (responder), false if Client (initiator).
    pub is_host_role: bool,
}

#[derive(Debug, Clone)]
struct ActivePunchTx {
    created_at_ms: u64,
    expires_at_ms: u64,
}

/// Pair of synchronized invitations ready for concurrent dispatch to Peer A and Peer B.
#[derive(Debug, Clone)]
pub struct CoordinatedPunch {
    pub invite_for_initiator: PunchInvite,
    pub invite_for_responder: PunchInvite,
    pub estimated_skew_ms: u64,
}

/// `< 10 ms` synchronized P2P hole-punch coordinator.
pub struct PunchCoordinator {
    active_tokens: DashMap<u32, ActivePunchTx>,
}

impl Default for PunchCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl PunchCoordinator {
    pub fn new() -> Self {
        Self {
            active_tokens: DashMap::new(),
        }
    }

    /// Computes a synchronized punch schedule and generates CSPRNG `punch_key` + unique
    /// non-zero `session_token` for both initiator (Client) and responder (Host).
    pub fn coordinate(
        &self,
        initiator: &PeerPunchContext,
        responder: &PeerPunchContext,
        server_now_unix_ms: u64,
    ) -> Result<CoordinatedPunch, PunchError> {
        if initiator.candidates.is_empty() && responder.candidates.is_empty() {
            return Err(PunchError::NoCandidates);
        }

        // Clamp absurd RTT values (> 10s) to fail fast instead of wrapping schedules.
        if initiator.measured_rtt_ms > 10_000 || responder.measured_rtt_ms > 10_000 {
            return Err(PunchError::InvalidRtt);
        }

        let owd_a_ms = u64::from(initiator.measured_rtt_ms).div_ceil(2);
        let owd_b_ms = u64::from(responder.measured_rtt_ms).div_ceil(2);

        // Ensure lead time comfortably exceeds the slower peer's one-way delivery latency.
        let required_lead = owd_a_ms.max(owd_b_ms).saturating_add(PUNCH_SAFETY_MARGIN_MS);
        let lead_time_ms = required_lead.clamp(MIN_PUNCH_LEAD_MS, MAX_PUNCH_LEAD_MS);
        let punch_start_unix_ms = server_now_unix_ms.saturating_add(lead_time_ms);

        // Per-peer relative countdowns compensate for asymmetric server<->peer RTTs so both
        // peers launch 0xF1 probes at the exact same physical instant (< 10ms window).
        let delay_a_ms = lead_time_ms.saturating_sub(owd_a_ms);
        let delay_b_ms = lead_time_ms.saturating_sub(owd_b_ms);

        let fire_a_ms = server_now_unix_ms
            .saturating_add(owd_a_ms)
            .saturating_add(delay_a_ms);
        let fire_b_ms = server_now_unix_ms
            .saturating_add(owd_b_ms)
            .saturating_add(delay_b_ms);
        let estimated_skew_ms = fire_a_ms.abs_diff(fire_b_ms);

        let punch_key = generate_csprng_punch_key();
        let session_token = self.allocate_unique_token(server_now_unix_ms)?;

        let tier = select_recommended_tier(initiator, responder);
        let recommended_tier = RecommendedTier::from(tier);

        let predicted_for_initiator = predict_linear_nat4_ports(responder);
        let predicted_for_responder = predict_linear_nat4_ports(initiator);

        let invite_for_initiator = PunchInvite {
            target_device_id: initiator.device_id.0,
            peer_device_id: responder.device_id.0,
            peer_device_code: responder.device_code.0,
            peer_nat_type: responder.nat_type,
            peer_port_delta: responder.port_delta,
            peer_candidates: responder.candidates.clone(),
            predicted_peer_ports: predicted_for_initiator,
            punch_key,
            session_token,
            punch_start_unix_ms,
            start_delay_ms: delay_a_ms,
            sync_window_ms: MAX_PUNCH_SYNC_WINDOW_MS,
            waterfall_timeout_ms: WAN_RELAY_FALLBACK_TIMEOUT_MS,
            recommended_tier,
            is_host_role: false,
        };

        let invite_for_responder = PunchInvite {
            target_device_id: responder.device_id.0,
            peer_device_id: initiator.device_id.0,
            peer_device_code: initiator.device_code.0,
            peer_nat_type: initiator.nat_type,
            peer_port_delta: initiator.port_delta,
            peer_candidates: initiator.candidates.clone(),
            predicted_peer_ports: predicted_for_responder,
            punch_key,
            session_token,
            punch_start_unix_ms,
            start_delay_ms: delay_b_ms,
            sync_window_ms: MAX_PUNCH_SYNC_WINDOW_MS,
            waterfall_timeout_ms: WAN_RELAY_FALLBACK_TIMEOUT_MS,
            recommended_tier,
            is_host_role: true,
        };

        Ok(CoordinatedPunch {
            invite_for_initiator,
            invite_for_responder,
            estimated_skew_ms,
        })
    }

    fn allocate_unique_token(&self, now_ms: u64) -> Result<u32, PunchError> {
        let mut rng = OsRng;
        for _ in 0..64 {
            let token = rng.next_u32();
            if token == 0 {
                continue;
            }
            if let dashmap::mapref::entry::Entry::Vacant(slot) = self.active_tokens.entry(token) {
                slot.insert(ActivePunchTx {
                    created_at_ms: now_ms,
                    expires_at_ms: now_ms.saturating_add(PUNCH_TX_TTL_MS),
                });
                return Ok(token);
            }
        }
        Err(PunchError::TokenExhausted)
    }

    /// Removes expired punch transaction tokens.
    pub fn evict_expired(&self, now_ms: u64) -> usize {
        let mut removed = 0usize;
        self.active_tokens.retain(|_, tx| {
            let keep = tx.expires_at_ms > now_ms && tx.created_at_ms <= now_ms + PUNCH_TX_TTL_MS;
            if !keep {
                removed += 1;
            }
            keep
        });
        removed
    }

    pub fn active_transaction_count(&self) -> usize {
        self.active_tokens.len()
    }
}

fn generate_csprng_punch_key() -> [u8; 32] {
    let mut key = [0u8; 32];
    OsRng.fill_bytes(&mut key);
    key
}

/// Evaluates ZeroBound's 6-tier P2P waterfall & RFC 5780 NAT reachability matrix.
pub fn select_recommended_tier(a: &PeerPunchContext, b: &PeerPunchContext) -> NetPathType {
    let has_lan_a = a.candidates.iter().any(|c| c.kind == CandidateKind::Lan);
    let has_lan_b = b.candidates.iter().any(|c| c.kind == CandidateKind::Lan);
    if has_lan_a && has_lan_b && share_private_lan_prefix(&a.candidates, &b.candidates) {
        return NetPathType::LanDirect;
    }

    let has_v6_a = a.candidates.iter().any(|c| c.kind == CandidateKind::WanIpv6);
    let has_v6_b = b.candidates.iter().any(|c| c.kind == CandidateKind::WanIpv6);
    if has_v6_a && has_v6_b {
        return NetPathType::WanIpv6Direct;
    }

    let has_port_map = a
        .candidates
        .iter()
        .chain(b.candidates.iter())
        .any(|c| c.kind == CandidateKind::PortMapped);
    if has_port_map {
        return NetPathType::WanPortMapDirect;
    }

    use NatType::*;
    match (a.nat_type, b.nat_type) {
        (OpenInternet | FullCone, _) | (_, OpenInternet | FullCone) => NetPathType::WanStunConeP2p,
        (
            AddressRestrictedCone | PortRestrictedCone | Unknown,
            AddressRestrictedCone | PortRestrictedCone | Unknown,
        ) => NetPathType::WanStunConeP2p,
        (Symmetric, AddressRestrictedCone | PortRestrictedCone | Unknown)
        | (AddressRestrictedCone | PortRestrictedCone | Unknown, Symmetric) => {
            NetPathType::WanSymmetricP2p
        }
        (Symmetric, Symmetric) => {
            if is_linear_delta(a.port_delta) || is_linear_delta(b.port_delta) {
                NetPathType::WanSymmetricP2p
            } else {
                NetPathType::WanRelayFallback
            }
        }
    }
}

fn share_private_lan_prefix(a: &[EndpointCandidate], b: &[EndpointCandidate]) -> bool {
    for ca in a.iter().filter(|c| c.kind == CandidateKind::Lan) {
        for cb in b.iter().filter(|c| c.kind == CandidateKind::Lan) {
            if let (SocketAddr::V4(va), SocketAddr::V4(vb)) = (ca.addr, cb.addr) {
                let oa = va.ip().octets();
                let ob = vb.ip().octets();
                if oa[0] == ob[0] && oa[1] == ob[1] && oa[2] == ob[2] {
                    return true;
                }
            }
        }
    }
    false
}

fn is_linear_delta(delta: Option<i16>) -> bool {
    matches!(delta, Some(d) if (1..=16).contains(&d))
}

fn predict_linear_nat4_ports(peer: &PeerPunchContext) -> Vec<u16> {
    if peer.nat_type != NatType::Symmetric {
        return Vec::new();
    }
    let Some(delta) = peer.port_delta.filter(|d| (1..=16).contains(d)) else {
        return Vec::new();
    };
    let Some(base_port) = peer
        .candidates
        .iter()
        .find(|c| c.kind == CandidateKind::StunReflexive)
        .map(|c| c.addr.port())
    else {
        return Vec::new();
    };

    let mut ports = Vec::with_capacity(LINEAR_NAT4_PREDICT_COUNT);
    for step in 1..=(LINEAR_NAT4_PREDICT_COUNT as i32) {
        let predicted = i32::from(base_port) + step * i32::from(delta);
        if (1024..=65535).contains(&predicted) {
            ports.push(predicted as u16);
        }
    }
    ports
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4};

    fn make_peer(
        id: u8,
        code: u32,
        nat: NatType,
        port_delta: Option<i16>,
        rtt_ms: u32,
        kind: CandidateKind,
        addr: SocketAddr,
    ) -> PeerPunchContext {
        PeerPunchContext {
            device_id: DeviceId([id; 16]),
            device_code: DeviceCode9(code),
            nat_type: nat,
            port_delta,
            candidates: vec![EndpointCandidate {
                addr,
                kind,
                priority: 100,
            }],
            measured_rtt_ms: rtt_ms,
        }
    }

    #[test]
    fn synchronized_punch_achieves_sub_10ms_window_under_asymmetric_rtt() {
        let coord = PunchCoordinator::new();
        let peer_a = make_peer(
            1,
            100_000_001,
            NatType::PortRestrictedCone,
            None,
            12,
            CandidateKind::StunReflexive,
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 10), 47990)),
        );
        let peer_b = make_peer(
            2,
            200_000_002,
            NatType::PortRestrictedCone,
            None,
            94,
            CandidateKind::StunReflexive,
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 20), 47990)),
        );

        let now = 1_700_000_123_000u64;
        let result = coord.coordinate(&peer_a, &peer_b, now).expect("coordinate");

        assert!(
            result.estimated_skew_ms < MAX_PUNCH_SYNC_WINDOW_MS,
            "skew {}ms must be < 10ms",
            result.estimated_skew_ms
        );
        assert_eq!(result.invite_for_initiator.sync_window_ms, 10);
        assert_eq!(
            result.invite_for_initiator.punch_key,
            result.invite_for_responder.punch_key
        );
        assert_ne!(result.invite_for_initiator.punch_key, [0u8; 32]);
        assert_ne!(result.invite_for_initiator.session_token, 0);
        assert_eq!(
            result.invite_for_initiator.session_token,
            result.invite_for_responder.session_token
        );
        assert_eq!(
            result.invite_for_initiator.punch_start_unix_ms,
            result.invite_for_responder.punch_start_unix_ms
        );
        // Faster peer (RTT 12ms -> OWD 6ms) waits longer than slower peer (RTT 94ms -> OWD 47ms).
        assert!(
            result.invite_for_initiator.start_delay_ms
                > result.invite_for_responder.start_delay_ms
        );
        assert_eq!(
            result.invite_for_initiator.recommended_tier,
            RecommendedTier::WanStunConeP2p
        );
    }

    #[test]
    fn generates_unique_punch_keys_and_tokens_and_predicts_linear_nat4_ports() {
        let coord = PunchCoordinator::new();
        let nat4_mobile = make_peer(
            3,
            300_000_003,
            NatType::Symmetric,
            Some(2),
            60,
            CandidateKind::StunReflexive,
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 33), 40000)),
        );
        let nat3_home = make_peer(
            4,
            400_000_004,
            NatType::PortRestrictedCone,
            None,
            24,
            CandidateKind::StunReflexive,
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 44), 47990)),
        );

        let c1 = coord
            .coordinate(&nat4_mobile, &nat3_home, 50_000)
            .expect("c1");
        let c2 = coord
            .coordinate(&nat4_mobile, &nat3_home, 50_010)
            .expect("c2");

        assert_ne!(
            c1.invite_for_initiator.punch_key,
            c2.invite_for_initiator.punch_key
        );
        assert_ne!(
            c1.invite_for_initiator.session_token,
            c2.invite_for_initiator.session_token
        );
        assert_eq!(
            c1.invite_for_responder.recommended_tier,
            RecommendedTier::WanSymmetricP2p
        );
        assert_eq!(
            c1.invite_for_responder.predicted_peer_ports.len(),
            LINEAR_NAT4_PREDICT_COUNT
        );
        assert_eq!(c1.invite_for_responder.predicted_peer_ports[0], 40002);
        assert_eq!(c1.invite_for_responder.predicted_peer_ports[31], 40064);

        assert_eq!(coord.evict_expired(50_000 + PUNCH_TX_TTL_MS + 100), 2);
        assert_eq!(coord.active_transaction_count(), 0);
    }
}
