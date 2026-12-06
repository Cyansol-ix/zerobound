use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use rand::RngCore;
use rand::rngs::OsRng;
use zb_proto::wire::write_punch_probe;
use zb_proto::{
    AEAD_TAG_BYTES, ArenaSlabPool, CGNAT_KEEPALIVE_INTERVAL_SEC, ChannelId, NetPathType,
    OuterHeader, PACKET_HEADROOM_BYTES, PathProfile, PathState, PunchProbePacket,
};

use crate::contract::{NetError, NetworkPathEvent};
use crate::imp::mux::{MuxCryptoSession, MuxError, MuxEvent, SinglePortMux};
use crate::imp::pmtud::{DplpmtudStateMachine, PMTUD_BASE_MTU};
use crate::imp::punch_cone::{
    PUNCH_FLAG_IS_HOST_SENDER, PUNCH_FLAG_URGENT_UPGRADE, PUNCH_MSG_RELAY_UPGRADE,
    build_signed_punch_probe, tier_hint_for_path,
};
use crate::imp::waterfall::path_profile_for_path;

/// Post-migration protection window duration (`600 ms`) during which OWD baseline re-anchors
/// and conservative FEC/LTR guards prevent spurious congestion collapse on Wi-Fi <-> 5G switch.
pub const MIGRATION_PROTECTION_WINDOW_MS: u64 = 600;
/// Maximum allowed outbound-to-inbound byte amplification ratio (`3x`) toward an unvalidated
/// peer address prior to `PATH_RESPONSE` completion.
pub const MIGRATION_ANTI_AMPLIFICATION_FACTOR: u64 = 3;
/// Default timeout for a pending `PATH_CHALLENGE` validation transaction (`1500 ms`).
pub const MIGRATION_CHALLENGE_TIMEOUT_MS: u64 = 1_500;
/// Fixed stack capacity for concurrent unvalidated migration candidates (zero heap allocation).
pub const MIGRATION_MAX_PENDING_CANDIDATES: usize = 4;
/// Number of consecutive missed CGNAT keepalives before declaring a NAT mapping stale.
pub const CGNAT_KEEPALIVE_MAX_MISSED: u32 = 3;

/// Magic header for encrypted `0x05` path migration / keepalive control frames (`"ZBPM"`).
pub const PATH_PROBE_MAGIC: [u8; 4] = *b"ZBPM";
/// Fixed plaintext wire length of a [`PathProbeFrame`] (`24 bytes`).
pub const PATH_PROBE_FRAME_BYTES: usize = 24;
/// Full encrypted UDP wire length of a [`PathProbeFrame`] (`12B Outer + 24B Body + 16B Tag = 52B`).
pub const PATH_PROBE_ENCRYPTED_WIRE_BYTES: usize =
    core::mem::size_of::<OuterHeader>() + PATH_PROBE_FRAME_BYTES + AEAD_TAG_BYTES;

pub const PATH_PROBE_FLAG_ACTIVE_ROAM: u8 = 0x01;
pub const PATH_PROBE_FLAG_RELAY_UPGRADE: u8 = 0x02;

const PUNCH_WIRE_BYTES: usize = core::mem::size_of::<PunchProbePacket>();

#[inline]
const fn placeholder_addr() -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
}

#[inline]
const fn net_path_from_u16(v: u16) -> NetPathType {
    match v {
        0 => NetPathType::LanDirect,
        1 => NetPathType::WanIpv6Direct,
        2 => NetPathType::WanPortMapDirect,
        3 => NetPathType::WanStunConeP2p,
        4 => NetPathType::WanSymmetricP2p,
        _ => NetPathType::WanRelayFallback,
    }
}

#[inline]
fn constant_time_eq_8(a: &[u8; 8], b: &[u8; 8]) -> bool {
    let mut diff = 0u8;
    let mut i = 0;
    while i < 8 {
        diff |= a[i] ^ b[i];
        i += 1;
    }
    core::hint::black_box(diff) == 0
}

/// Sub-message kind carried inside encrypted `0x05` (`ChannelId::ProbeHeartbeat`) migration frames.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathProbeKind {
    PathChallenge = 1,
    PathResponse = 2,
    CgnatKeepalive = 3,
    CgnatKeepaliveAck = 4,
}

impl PathProbeKind {
    #[inline]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::PathChallenge),
            2 => Some(Self::PathResponse),
            3 => Some(Self::CgnatKeepalive),
            4 => Some(Self::CgnatKeepaliveAck),
            _ => None,
        }
    }
}

/// Fixed 24-byte encrypted `0x05` payload for bidirectional `PATH_CHALLENGE` / `PATH_RESPONSE`
/// address validation and `15 s` CGNAT keepalive probes (zero heap allocation).
///
/// Wire layout (Little-Endian):
/// - `[0..4]`   magic (`"ZBPM"`)
/// - `[4]`      `kind` ([`PathProbeKind`])
/// - `[5]`      `flags` (`PATH_PROBE_FLAG_*`)
/// - `[6..8]`   `path_tier` (`NetPathType as u16`)
/// - `[8..16]`  `challenge_nonce` (`[u8; 8]`)
/// - `[16..24]` `tx_ts_us` (`u64` LE)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathProbeFrame {
    pub kind: PathProbeKind,
    pub flags: u8,
    pub path_type: NetPathType,
    pub challenge_nonce: [u8; 8],
    pub tx_ts_us: u64,
}

impl PathProbeFrame {
    #[inline]
    pub const fn new_challenge(
        path_type: NetPathType,
        flags: u8,
        challenge_nonce: [u8; 8],
        tx_ts_us: u64,
    ) -> Self {
        Self {
            kind: PathProbeKind::PathChallenge,
            flags,
            path_type,
            challenge_nonce,
            tx_ts_us,
        }
    }

    #[inline]
    pub const fn new_response(
        path_type: NetPathType,
        flags: u8,
        echoed_nonce: [u8; 8],
        echoed_tx_ts_us: u64,
    ) -> Self {
        Self {
            kind: PathProbeKind::PathResponse,
            flags,
            path_type,
            challenge_nonce: echoed_nonce,
            tx_ts_us: echoed_tx_ts_us,
        }
    }

    #[inline]
    pub const fn new_cgnat_keepalive(
        path_type: NetPathType,
        seq_nonce: [u8; 8],
        tx_ts_us: u64,
    ) -> Self {
        Self {
            kind: PathProbeKind::CgnatKeepalive,
            flags: 0,
            path_type,
            challenge_nonce: seq_nonce,
            tx_ts_us,
        }
    }

    #[inline]
    pub const fn new_cgnat_keepalive_ack(
        path_type: NetPathType,
        echoed_nonce: [u8; 8],
        echoed_tx_ts_us: u64,
    ) -> Self {
        Self {
            kind: PathProbeKind::CgnatKeepaliveAck,
            flags: 0,
            path_type,
            challenge_nonce: echoed_nonce,
            tx_ts_us: echoed_tx_ts_us,
        }
    }

    /// Encodes the 24-byte frame directly into `dst` with zero heap allocation.
    #[inline]
    pub fn encode_into(&self, dst: &mut [u8]) -> Result<usize, NetError> {
        if dst.len() < PATH_PROBE_FRAME_BYTES {
            return Err(NetError::Proto(zb_proto::ProtoError::BufferTooSmall {
                expected: PATH_PROBE_FRAME_BYTES,
                actual: dst.len(),
            }));
        }
        dst[0..4].copy_from_slice(&PATH_PROBE_MAGIC);
        dst[4] = self.kind as u8;
        dst[5] = self.flags;
        dst[6..8].copy_from_slice(&(self.path_type as u16).to_le_bytes());
        dst[8..16].copy_from_slice(&self.challenge_nonce);
        dst[16..24].copy_from_slice(&self.tx_ts_us.to_le_bytes());
        Ok(PATH_PROBE_FRAME_BYTES)
    }

    /// Attempts to decode a 24-byte [`PathProbeFrame`] from decrypted `0x05` payload bytes.
    /// Returns `None` if the payload is not a `"ZBPM"` frame (e.g., it is a 56B `TelemetrySyncPacket`).
    #[inline]
    pub fn decode(src: &[u8]) -> Option<Self> {
        if src.len() < PATH_PROBE_FRAME_BYTES || src[0..4] != PATH_PROBE_MAGIC {
            return None;
        }
        let kind = PathProbeKind::from_u8(src[4])?;
        let flags = src[5];
        let tier = u16::from_le_bytes([src[6], src[7]]);
        let mut challenge_nonce = [0u8; 8];
        challenge_nonce.copy_from_slice(&src[8..16]);
        let tx_ts_us = u64::from_le_bytes([
            src[16], src[17], src[18], src[19], src[20], src[21], src[22], src[23],
        ]);
        Some(Self {
            kind,
            flags,
            path_type: net_path_from_u16(tier),
            challenge_nonce,
            tx_ts_us,
        })
    }
}

/// Signal emitted during the `600 ms` post-migration protection window to coordinate
/// encoder LTR anchoring, adaptive FEC floor, and OWD trendline re-anchoring.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MigrationProtectionSignal {
    pub active: bool,
    pub remaining_ms: u64,
    pub reset_owd_baseline: bool,
    pub min_fec_ratio: f64,
    pub request_ltr_anchor: bool,
}

impl MigrationProtectionSignal {
    pub const INACTIVE: Self = Self {
        active: false,
        remaining_ms: 0,
        reset_owd_baseline: false,
        min_fec_ratio: 0.0,
        request_ltr_anchor: false,
    };
}

/// Detailed completion record emitted upon atomic 0-RTT path switch.
#[derive(Debug, Clone)]
pub struct MigrationCompleted {
    pub event: NetworkPathEvent,
    pub pmtud_reset_mtu: usize,
    pub protection_window_until_ms: u64,
    pub protection_signal: MigrationProtectionSignal,
}

/// Action returned by [`MigrationController`] after processing an authenticated packet
/// from an alternate source address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationAction {
    /// No migration action needed (packet arrived on active validated path).
    None,
    /// Transmit an encrypted `0x05` `PATH_CHALLENGE` to validate the alternate candidate.
    SendPathChallenge {
        target: SocketAddr,
        frame: PathProbeFrame,
    },
    /// Transmit an encrypted `0x05` `PATH_RESPONSE` echoing the peer's challenge, optionally
    /// accompanied by our own `PATH_CHALLENGE` for bidirectional return-routability proof.
    SendPathResponse {
        target: SocketAddr,
        response: PathProbeFrame,
        follow_up_challenge: Option<PathProbeFrame>,
    },
    /// Outbound probe deferred because the `<= 3x` anti-amplification budget for `target`
    /// is currently exhausted until more authenticated bytes arrive from `target`.
    AmplificationLimited { target: SocketAddr },
}

#[derive(Debug, Clone, Copy)]
struct PendingCandidatePath {
    in_use: bool,
    peer_addr: SocketAddr,
    candidate_path_type: NetPathType,
    challenge_nonce: [u8; 8],
    challenge_sent: bool,
    /// Active local migration probes originate from us (so anti-amplification does not
    /// block our own first outbound `PATH_CHALLENGE` to an already-known/signaled peer).
    initiated_locally: bool,
    is_relay_upgrade: bool,
    bytes_received: u64,
    bytes_sent: u64,
    challenge_sent_ms: u64,
    last_activity_ms: u64,
}

impl PendingCandidatePath {
    const fn empty() -> Self {
        Self {
            in_use: false,
            peer_addr: placeholder_addr(),
            candidate_path_type: NetPathType::WanStunConeP2p,
            challenge_nonce: [0u8; 8],
            challenge_sent: false,
            initiated_locally: false,
            is_relay_upgrade: false,
            bytes_received: 0,
            bytes_sent: 0,
            challenge_sent_ms: 0,
            last_activity_ms: 0,
        }
    }

    #[inline]
    const fn remaining_tx_budget(&self) -> u64 {
        if self.initiated_locally {
            return u64::MAX;
        }
        let max_allowed = self
            .bytes_received
            .saturating_mul(MIGRATION_ANTI_AMPLIFICATION_FACTOR);
        max_allowed.saturating_sub(self.bytes_sent)
    }
}

/// Zero-allocation 0-RTT Connection Migration state machine.
///
/// Enforces:
/// 1. Only packets that already passed `OuterHeader.session_id` + 128-bit `AntiReplay` + AEAD
///    authentication may enter candidate validation (spoofed source IPs can NEVER hijack).
/// 2. Strict `<= 3x` anti-amplification byte cap for every unvalidated remote candidate until
///    bidirectional `PATH_CHALLENGE` / `PATH_RESPONSE` succeeds.
/// 3. Atomic cutover of `MuxCryptoSession::active_peer_addr`, automatic [`DplpmtudStateMachine`]
///    reset to `1200 B`, and a `600 ms` migration protection window signal.
#[derive(Debug, Clone)]
pub struct MigrationController {
    session_id: u32,
    active_path_type: NetPathType,
    active_peer_addr: SocketAddr,
    path_state: PathState,
    pending: [PendingCandidatePath; MIGRATION_MAX_PENDING_CANDIDATES],
    protection_window_until_ms: u64,
    challenge_timeout_ms: u64,
    migrations_completed: u64,
    amplification_blocks: u64,
    rejected_invalid_responses: u64,
}

impl MigrationController {
    pub const fn new(
        session_id: u32,
        initial_path: NetPathType,
        initial_peer_addr: SocketAddr,
    ) -> Self {
        Self {
            session_id,
            active_path_type: initial_path,
            active_peer_addr: initial_peer_addr,
            path_state: PathState::Active,
            pending: [PendingCandidatePath::empty(); MIGRATION_MAX_PENDING_CANDIDATES],
            protection_window_until_ms: 0,
            challenge_timeout_ms: MIGRATION_CHALLENGE_TIMEOUT_MS,
            migrations_completed: 0,
            amplification_blocks: 0,
            rejected_invalid_responses: 0,
        }
    }

    pub const fn with_challenge_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.challenge_timeout_ms = timeout_ms;
        self
    }

    #[inline]
    pub const fn session_id(&self) -> u32 {
        self.session_id
    }

    #[inline]
    pub const fn active_path_type(&self) -> NetPathType {
        self.active_path_type
    }

    #[inline]
    pub const fn active_peer_addr(&self) -> SocketAddr {
        self.active_peer_addr
    }

    #[inline]
    pub const fn path_state(&self) -> PathState {
        self.path_state
    }

    #[inline]
    pub const fn migrations_completed(&self) -> u64 {
        self.migrations_completed
    }

    #[inline]
    pub const fn amplification_blocks(&self) -> u64 {
        self.amplification_blocks
    }

    #[inline]
    pub const fn rejected_invalid_responses(&self) -> u64 {
        self.rejected_invalid_responses
    }

    /// Returns `true` iff `now_ms` falls within the `600 ms` post-migration protection window.
    #[inline]
    pub const fn is_in_protection_window(&self, now_ms: u64) -> bool {
        now_ms < self.protection_window_until_ms
    }

    /// Returns the remaining milliseconds of the post-migration protection window (`0` if inactive).
    #[inline]
    pub const fn remaining_protection_window_ms(&self, now_ms: u64) -> u64 {
        self.protection_window_until_ms.saturating_sub(now_ms)
    }

    /// Produces a [`MigrationProtectionSignal`] for downstream congestion control and FEC policy.
    #[inline]
    pub const fn protection_signal(&self, now_ms: u64) -> MigrationProtectionSignal {
        let rem = self.remaining_protection_window_ms(now_ms);
        if rem == 0 {
            MigrationProtectionSignal::INACTIVE
        } else {
            MigrationProtectionSignal {
                active: true,
                remaining_ms: rem,
                reset_owd_baseline: true,
                min_fec_ratio: 0.12,
                request_ltr_anchor: true,
            }
        }
    }

    /// Checks whether sending `send_bytes` to `addr` respects the `<= 3x` anti-amplification rule.
    /// The validated active peer address is always permitted.
    #[inline]
    pub fn can_send_bytes(&self, addr: SocketAddr, send_bytes: usize) -> bool {
        if addr == self.active_peer_addr {
            return true;
        }
        match self.find_pending(addr) {
            Some(idx) => self.pending[idx].remaining_tx_budget() >= send_bytes as u64,
            None => false,
        }
    }

    /// Charges `send_bytes` against an unvalidated candidate's `<= 3x` anti-amplification budget.
    /// Returns `Err(NetError::MigrationRejected)` if sending would exceed `3 * bytes_received`.
    pub fn record_outbound_bytes(&mut self, addr: SocketAddr, send_bytes: usize) -> Result<(), NetError> {
        if addr == self.active_peer_addr {
            return Ok(());
        }
        let Some(idx) = self.find_pending(addr) else {
            self.amplification_blocks = self.amplification_blocks.saturating_add(1);
            return Err(NetError::MigrationRejected(self.session_id));
        };
        let slot = &mut self.pending[idx];
        if slot.remaining_tx_budget() < send_bytes as u64 {
            self.amplification_blocks = self.amplification_blocks.saturating_add(1);
            return Err(NetError::MigrationRejected(self.session_id));
        }
        slot.bytes_sent = slot.bytes_sent.saturating_add(send_bytes as u64);
        Ok(())
    }

    /// Initiates an **active local migration** (e.g., Wi-Fi -> 5G local socket switch or
    /// Relay -> P2P direct upgrade) toward `target_peer_addr`.
    ///
    /// Returns the encrypted `0x05` `PATH_CHALLENGE` frame to transmit on the new local socket.
    pub fn begin_active_migration(
        &mut self,
        target_peer_addr: SocketAddr,
        target_path_type: NetPathType,
        is_relay_upgrade: bool,
        challenge_nonce: [u8; 8],
        now_ms: u64,
        now_us: u64,
    ) -> PathProbeFrame {
        self.evict_expired_candidates(now_ms);
        let idx = self.alloc_or_get_slot(target_peer_addr, now_ms);
        self.pending[idx] = PendingCandidatePath {
            in_use: true,
            peer_addr: target_peer_addr,
            candidate_path_type: target_path_type,
            challenge_nonce,
            challenge_sent: true,
            initiated_locally: true,
            is_relay_upgrade,
            bytes_received: 0,
            bytes_sent: PATH_PROBE_ENCRYPTED_WIRE_BYTES as u64,
            challenge_sent_ms: now_ms,
            last_activity_ms: now_ms,
        };
        self.path_state = if is_relay_upgrade {
            PathState::RelayToP2pUpgrade
        } else {
            PathState::PathMigrating
        };

        let mut flags = PATH_PROBE_FLAG_ACTIVE_ROAM;
        if is_relay_upgrade {
            flags |= PATH_PROBE_FLAG_RELAY_UPGRADE;
        }
        PathProbeFrame::new_challenge(target_path_type, flags, challenge_nonce, now_us)
    }

    /// Called when an **already-authenticated** packet (`SessionID` + AntiReplay + AEAD verified)
    /// arrives from `src` with `rx_wire_bytes`.
    ///
    /// - If `src == active_peer_addr`, returns `MigrationAction::None`.
    /// - If `src != active_peer_addr`, credits `rx_wire_bytes` to `src`'s anti-amplification
    ///   budget and emits a `PATH_CHALLENGE` (if within the `<= 3x` cap) to validate `src`
    ///   before switching the active path.
    pub fn on_authenticated_rx(
        &mut self,
        src: SocketAddr,
        rx_wire_bytes: usize,
        inferred_path_type: NetPathType,
        challenge_nonce: [u8; 8],
        now_ms: u64,
        now_us: u64,
    ) -> MigrationAction {
        if src == self.active_peer_addr {
            return MigrationAction::None;
        }
        self.evict_expired_candidates(now_ms);
        let idx = self.alloc_or_get_slot(src, now_ms);
        let slot = &mut self.pending[idx];
        let is_new = !slot.in_use || slot.peer_addr != src;
        if is_new {
            *slot = PendingCandidatePath {
                in_use: true,
                peer_addr: src,
                candidate_path_type: inferred_path_type,
                challenge_nonce,
                challenge_sent: false,
                initiated_locally: false,
                is_relay_upgrade: false,
                bytes_received: rx_wire_bytes as u64,
                bytes_sent: 0,
                challenge_sent_ms: 0,
                last_activity_ms: now_ms,
            };
        } else {
            slot.bytes_received = slot.bytes_received.saturating_add(rx_wire_bytes as u64);
            slot.last_activity_ms = now_ms;
        }

        if slot.challenge_sent {
            return MigrationAction::None;
        }

        if slot.remaining_tx_budget() < PATH_PROBE_ENCRYPTED_WIRE_BYTES as u64 {
            self.amplification_blocks = self.amplification_blocks.saturating_add(1);
            return MigrationAction::AmplificationLimited { target: src };
        }

        slot.challenge_sent = true;
        slot.challenge_sent_ms = now_ms;
        slot.bytes_sent = slot
            .bytes_sent
            .saturating_add(PATH_PROBE_ENCRYPTED_WIRE_BYTES as u64);
        self.path_state = PathState::PathMigrating;

        MigrationAction::SendPathChallenge {
            target: src,
            frame: PathProbeFrame::new_challenge(
                slot.candidate_path_type,
                0,
                slot.challenge_nonce,
                now_us,
            ),
        }
    }

    /// Handles an authenticated incoming `0x05` `PATH_CHALLENGE` from `src`.
    ///
    /// Echoes `PATH_RESPONSE` (subject to the `<= 3x` anti-amplification budget when `src` is not
    /// yet validated) and optionally issues our own `PATH_CHALLENGE` back to `src` so both sides
    /// prove return routability before promoting the new peer address.
    pub fn on_path_challenge_received(
        &mut self,
        src: SocketAddr,
        rx_wire_bytes: usize,
        challenge: &PathProbeFrame,
        local_challenge_nonce: [u8; 8],
        now_ms: u64,
        now_us: u64,
    ) -> MigrationAction {
        let is_upgrade = (challenge.flags & PATH_PROBE_FLAG_RELAY_UPGRADE) != 0;
        let response = PathProbeFrame::new_response(
            challenge.path_type,
            challenge.flags,
            challenge.challenge_nonce,
            challenge.tx_ts_us,
        );

        if src == self.active_peer_addr {
            return MigrationAction::SendPathResponse {
                target: src,
                response,
                follow_up_challenge: None,
            };
        }

        self.evict_expired_candidates(now_ms);
        let idx = self.alloc_or_get_slot(src, now_ms);
        let slot = &mut self.pending[idx];
        let is_new = !slot.in_use || slot.peer_addr != src;
        if is_new {
            *slot = PendingCandidatePath {
                in_use: true,
                peer_addr: src,
                candidate_path_type: challenge.path_type,
                challenge_nonce: local_challenge_nonce,
                challenge_sent: false,
                initiated_locally: false,
                is_relay_upgrade: is_upgrade,
                bytes_received: rx_wire_bytes as u64,
                bytes_sent: 0,
                challenge_sent_ms: 0,
                last_activity_ms: now_ms,
            };
        } else {
            slot.bytes_received = slot.bytes_received.saturating_add(rx_wire_bytes as u64);
            slot.last_activity_ms = now_ms;
            slot.candidate_path_type = challenge.path_type;
            slot.is_relay_upgrade |= is_upgrade;
        }

        if slot.remaining_tx_budget() < PATH_PROBE_ENCRYPTED_WIRE_BYTES as u64 {
            self.amplification_blocks = self.amplification_blocks.saturating_add(1);
            return MigrationAction::AmplificationLimited { target: src };
        }
        slot.bytes_sent = slot
            .bytes_sent
            .saturating_add(PATH_PROBE_ENCRYPTED_WIRE_BYTES as u64);

        let follow_up_challenge = if !slot.challenge_sent
            && slot.remaining_tx_budget() >= PATH_PROBE_ENCRYPTED_WIRE_BYTES as u64
        {
            slot.challenge_sent = true;
            slot.challenge_sent_ms = now_ms;
            slot.bytes_sent = slot
                .bytes_sent
                .saturating_add(PATH_PROBE_ENCRYPTED_WIRE_BYTES as u64);
            self.path_state = if slot.is_relay_upgrade {
                PathState::RelayToP2pUpgrade
            } else {
                PathState::PathMigrating
            };
            Some(PathProbeFrame::new_challenge(
                slot.candidate_path_type,
                challenge.flags,
                slot.challenge_nonce,
                now_us,
            ))
        } else {
            None
        };

        MigrationAction::SendPathResponse {
            target: src,
            response,
            follow_up_challenge,
        }
    }

    /// Validates an authenticated `0x05` `PATH_RESPONSE` from `src`.
    ///
    /// If `response.challenge_nonce` matches the outstanding challenge for `src`, atomically:
    /// 1. Switches `session.active_peer_addr` to `src`,
    /// 2. Updates `active_path_type` and `PathState::Active`,
    /// 3. Resets `pmtud` back to `PMTUD_BASE_MTU` (`1200 B`),
    /// 4. Arms the `600 ms` migration protection window, and
    /// 5. Returns [`MigrationCompleted`] with `is_zero_rtt_migration = true`.
    pub fn on_path_response_received(
        &mut self,
        src: SocketAddr,
        response: &PathProbeFrame,
        now_ms: u64,
        now_us: u64,
        session: &mut MuxCryptoSession,
        pmtud: &mut DplpmtudStateMachine,
    ) -> Result<MigrationCompleted, NetError> {
        if response.kind != PathProbeKind::PathResponse {
            self.rejected_invalid_responses = self.rejected_invalid_responses.saturating_add(1);
            return Err(NetError::MigrationRejected(self.session_id));
        }

        self.evict_expired_candidates(now_ms);
        let Some(idx) = self.find_pending(src) else {
            self.rejected_invalid_responses = self.rejected_invalid_responses.saturating_add(1);
            return Err(NetError::MigrationRejected(self.session_id));
        };

        let slot = self.pending[idx];
        let challenge_expired =
            now_ms.saturating_sub(slot.challenge_sent_ms) >= self.challenge_timeout_ms;
        if !slot.challenge_sent
            || challenge_expired
            || !constant_time_eq_8(&slot.challenge_nonce, &response.challenge_nonce)
        {
            if challenge_expired {
                self.pending[idx] = PendingCandidatePath::empty();
            }
            self.rejected_invalid_responses = self.rejected_invalid_responses.saturating_add(1);
            return Err(NetError::MigrationRejected(self.session_id));
        }

        let old_path = self.active_path_type;
        let new_path = slot.candidate_path_type;
        let rtt_us = now_us
            .saturating_sub(response.tx_ts_us)
            .min(u32::MAX as u64) as u32;

        // Clear validated candidate and any stale lower-priority candidates.
        self.pending[idx] = PendingCandidatePath::empty();

        // Atomic session + path state commit.
        self.active_peer_addr = src;
        self.active_path_type = new_path;
        self.path_state = PathState::Active;
        self.migrations_completed = self.migrations_completed.saturating_add(1);
        self.protection_window_until_ms = now_ms.saturating_add(MIGRATION_PROTECTION_WINDOW_MS);

        session.set_active_peer_addr(src);
        pmtud.on_path_migrated(now_ms);

        let event = NetworkPathEvent {
            session_id: self.session_id,
            old_path,
            new_path,
            active_profile: path_profile_for_path(new_path),
            peer_addr: src,
            rtt_us,
            is_zero_rtt_migration: true,
        };

        Ok(MigrationCompleted {
            event,
            pmtud_reset_mtu: PMTUD_BASE_MTU,
            protection_window_until_ms: self.protection_window_until_ms,
            protection_signal: self.protection_signal(now_ms),
        })
    }

    #[inline]
    fn find_pending(&self, addr: SocketAddr) -> Option<usize> {
        let mut i = 0;
        while i < MIGRATION_MAX_PENDING_CANDIDATES {
            if self.pending[i].in_use && self.pending[i].peer_addr == addr {
                return Some(i);
            }
            i += 1;
        }
        None
    }

    fn evict_expired_candidates(&mut self, now_ms: u64) {
        let mut any_active = false;
        let mut i = 0;
        while i < MIGRATION_MAX_PENDING_CANDIDATES {
            if self.pending[i].in_use {
                if now_ms.saturating_sub(self.pending[i].last_activity_ms)
                    >= self.challenge_timeout_ms
                {
                    self.pending[i] = PendingCandidatePath::empty();
                } else {
                    any_active = true;
                }
            }
            i += 1;
        }
        if !any_active {
            self.path_state = PathState::Active;
        }
    }

    fn alloc_or_get_slot(&mut self, addr: SocketAddr, now_ms: u64) -> usize {
        if let Some(existing) = self.find_pending(addr) {
            return existing;
        }
        let mut oldest_idx = 0usize;
        let mut oldest_ts = u64::MAX;
        let mut i = 0;
        while i < MIGRATION_MAX_PENDING_CANDIDATES {
            if !self.pending[i].in_use {
                return i;
            }
            if self.pending[i].last_activity_ms < oldest_ts {
                oldest_ts = self.pending[i].last_activity_ms;
                oldest_idx = i;
            }
            i += 1;
        }
        let _ = now_ms;
        oldest_idx
    }
}

/// Generates a cryptographically random 8-byte `PATH_CHALLENGE` nonce with zero heap allocation.
#[inline]
pub fn generate_challenge_nonce() -> [u8; 8] {
    let mut nonce = [0u8; 8];
    OsRng.fill_bytes(&mut nonce);
    nonce
}

/// Same as [`execute_active_zero_rtt_migration`], but returns the replaced previous
/// [`tokio::net::UdpSocket`] so callers (such as Relay-to-P2P upgrade over IPv4 -> IPv6)
/// can transmit a final `ZBRU` release frame over the original address-family socket before drop.
#[allow(clippy::too_many_arguments)]
pub async fn execute_active_zero_rtt_migration_retaining_old_socket(
    active_mux: &mut SinglePortMux,
    new_mux: SinglePortMux,
    pool: &mut ArenaSlabPool,
    session: &mut MuxCryptoSession,
    controller: &mut MigrationController,
    pmtud: &mut DplpmtudStateMachine,
    target_peer_addr: SocketAddr,
    target_path_type: NetPathType,
    is_relay_upgrade: bool,
    optional_pinhole: Option<(&[u8; 32], u32, bool)>,
    now_ms: u64,
    timeout_ms: u64,
) -> Result<(MigrationCompleted, tokio::net::UdpSocket), NetError> {
    let origin = Instant::now();
    let nonce = generate_challenge_nonce();

    if let Some((punch_key, session_token, is_host_sender)) = optional_pinhole {
        let mut flags = if is_host_sender {
            PUNCH_FLAG_IS_HOST_SENDER
        } else {
            0
        };
        if is_relay_upgrade {
            flags |= PUNCH_FLAG_URGENT_UPGRADE;
        }
        let pkt = build_signed_punch_probe(
            punch_key,
            PUNCH_MSG_RELAY_UPGRADE,
            tier_hint_for_path(target_path_type),
            flags,
            0,
            0,
            session_token,
        );
        let mut wire = [0u8; PUNCH_WIRE_BYTES];
        let _ = write_punch_probe(&pkt, &mut wire);
        let _ = new_mux.send_raw(&wire, target_peer_addr).await;
    }

    let challenge = controller.begin_active_migration(
        target_peer_addr,
        target_path_type,
        is_relay_upgrade,
        nonce,
        now_ms,
        0,
    );

    send_path_probe_frame(&new_mux, pool, session, &challenge, target_peer_addr)
        .await
        .map_err(NetError::from)?;

    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms.max(20));
    let mut retry_at = tokio::time::Instant::now() + Duration::from_millis(15);
    let mut completion: Option<MigrationCompleted> = None;

    let rx_idx = pool.acquire().ok_or(NetError::from(MuxError::SlabExhausted))?;
    let loop_res: Result<MigrationCompleted, NetError> = async {
        loop {
            let now_inst = tokio::time::Instant::now();
            if now_inst >= deadline {
                return Err(NetError::ConnectTimeout {
                    elapsed_ms: origin.elapsed().as_millis() as u64,
                });
            }
            if now_inst >= retry_at && completion.is_none() {
                let _ = send_path_probe_frame(&new_mux, pool, session, &challenge, target_peer_addr)
                    .await;
                retry_at = now_inst + Duration::from_millis(15);
            }

            let wake = retry_at.min(deadline);
            let slot = pool.slot_mut(rx_idx).map_err(NetError::Proto)?;
            if let Ok(Ok(MuxEvent::EncryptedData {
                channel: ChannelId::ProbeHeartbeat,
                payload_len,
                src,
                ..
            })) = tokio::time::timeout_at(wake, new_mux.recv_dispatch_slot(slot, Some(session)))
                .await
            {
                let frame_opt = PathProbeFrame::decode(
                    &slot.buf[PACKET_HEADROOM_BYTES..PACKET_HEADROOM_BYTES + payload_len],
                );
                let elapsed_ms = origin.elapsed().as_millis() as u64;
                let elapsed_us = origin.elapsed().as_micros() as u64;

                if let Some(frame) = frame_opt {
                    match frame.kind {
                        PathProbeKind::PathResponse => {
                            if let Ok(done) = controller.on_path_response_received(
                                src,
                                &frame,
                                now_ms.saturating_add(elapsed_ms),
                                elapsed_us,
                                session,
                                pmtud,
                            ) {
                                completion = Some(done);
                                // Brief drain check in case peer's reverse PATH_CHALLENGE
                                // is immediately queued behind PATH_RESPONSE.
                                let drain_until = tokio::time::Instant::now()
                                    + Duration::from_millis(5);
                                if let Ok(Ok(MuxEvent::EncryptedData {
                                    channel: ChannelId::ProbeHeartbeat,
                                    payload_len: dlen,
                                    src: dsrc,
                                    ..
                                })) = tokio::time::timeout_at(
                                    drain_until,
                                    new_mux.recv_dispatch_slot(slot, Some(session)),
                                )
                                .await
                                {
                                    if let Some(dframe) = PathProbeFrame::decode(
                                        &slot.buf
                                            [PACKET_HEADROOM_BYTES..PACKET_HEADROOM_BYTES + dlen],
                                    ) {
                                        if dframe.kind == PathProbeKind::PathChallenge {
                                            let resp = PathProbeFrame::new_response(
                                                dframe.path_type,
                                                dframe.flags,
                                                dframe.challenge_nonce,
                                                dframe.tx_ts_us,
                                            );
                                            let _ = send_path_probe_frame(
                                                &new_mux, pool, session, &resp, dsrc,
                                            )
                                            .await;
                                        }
                                    }
                                }
                                break;
                            }
                        }
                        PathProbeKind::PathChallenge => {
                            let resp = PathProbeFrame::new_response(
                                frame.path_type,
                                frame.flags,
                                frame.challenge_nonce,
                                frame.tx_ts_us,
                            );
                            let _ =
                                send_path_probe_frame(&new_mux, pool, session, &resp, src).await;
                        }
                        PathProbeKind::CgnatKeepalive | PathProbeKind::CgnatKeepaliveAck => {}
                    }
                }
            }
        }
        completion.ok_or(NetError::MigrationRejected(controller.session_id()))
    }
    .await;
    let _ = pool.release(rx_idx);

    let done = loop_res?;
    // Atomically promote the new local socket into `active_mux` and return the previous socket.
    let old_sock = active_mux.swap_socket(new_mux.into_socket())?;
    Ok((done, old_sock))
}

/// Executes an active 0-RTT local interface migration (e.g., Wi-Fi -> 5G or Relay -> P2P)
/// over `new_mux` without interrupting or tearing down `session`:
/// 1. Optionally emits an HMAC-authenticated `0xF1` pinhole warmup probe (`punch_key` + `session_token`),
/// 2. Emits an encrypted `0x05` `PATH_CHALLENGE` carrying `SessionID` + AEAD tag,
/// 3. Processes inbound packets on `new_mux` (answering peer's reverse `PATH_CHALLENGE` if sent),
/// 4. On verified `PATH_RESPONSE`, atomically swaps `active_mux`'s underlying socket to `new_mux`,
///    updates `session.active_peer_addr`, resets `pmtud`, and arms the `600 ms` protection window.
#[allow(clippy::too_many_arguments)]
pub async fn execute_active_zero_rtt_migration(
    active_mux: &mut SinglePortMux,
    new_mux: SinglePortMux,
    pool: &mut ArenaSlabPool,
    session: &mut MuxCryptoSession,
    controller: &mut MigrationController,
    pmtud: &mut DplpmtudStateMachine,
    target_peer_addr: SocketAddr,
    target_path_type: NetPathType,
    is_relay_upgrade: bool,
    optional_pinhole: Option<(&[u8; 32], u32, bool)>,
    now_ms: u64,
    timeout_ms: u64,
) -> Result<MigrationCompleted, NetError> {
    let (done, old_sock) = execute_active_zero_rtt_migration_retaining_old_socket(
        active_mux,
        new_mux,
        pool,
        session,
        controller,
        pmtud,
        target_peer_addr,
        target_path_type,
        is_relay_upgrade,
        optional_pinhole,
        now_ms,
        timeout_ms,
    )
    .await?;
    drop(old_sock);
    Ok(done)
}

/// Helper to encrypt and transmit a 24-byte [`PathProbeFrame`] on `ChannelId::ProbeHeartbeat`
/// (`0x05`) directly through `pool` with zero heap allocation.
pub async fn send_path_probe_frame(
    mux: &SinglePortMux,
    pool: &mut ArenaSlabPool,
    session: &mut MuxCryptoSession,
    frame: &PathProbeFrame,
    target: SocketAddr,
) -> Result<usize, MuxError> {
    mux.send_encrypted_from_pool(
        pool,
        session,
        ChannelId::ProbeHeartbeat,
        true,
        target,
        |dst| {
            frame.encode_into(dst).map_err(|e| match e {
                NetError::Proto(p) => MuxError::Proto(p),
                other => MuxError::Io(std::io::Error::other(other.to_string())),
            })
        },
    )
    .await
}

// ============================================================================
// 15 s CGNAT Keepalive State Machine (Active WAN Sessions Only)
// ============================================================================

/// `15 s` CGNAT NAT mapping keepalive state machine (`AGENTS.md` §2.2, Tech Doc §5.6.2).
///
/// - **Active WAN P2P / Relay sessions** (`PathProfile::WanP2p`): emits lightweight `0x05`
///   [`PathProbeKind::CgnatKeepalive`] after `15 s` (`CGNAT_KEEPALIVE_INTERVAL_SEC`) of idle
///   silence so carrier-grade NAT bindings (often 30 s UDP timeout) never silently expire.
/// - **LAN sessions** (`PathProfile::Lan`) & **Standby mode**: strictly suppressed (standby
///   signaling remains locked to `45 s` `StandbyHeartbeatFrame` per `AGENTS.md` §1.3.2).
#[derive(Debug, Clone)]
pub struct CgnatKeepaliveStateMachine {
    interval_ms: u64,
    last_tx_ms: u64,
    last_rx_ms: u64,
    last_keepalive_sent_ms: u64,
    keepalive_seq: u64,
    pending_nonce: Option<[u8; 8]>,
    keepalives_sent: u64,
    keepalives_acked: u64,
    consecutive_missed: u32,
}

impl CgnatKeepaliveStateMachine {
    pub const fn new(initial_now_ms: u64) -> Self {
        Self {
            interval_ms: CGNAT_KEEPALIVE_INTERVAL_SEC * 1000,
            last_tx_ms: initial_now_ms,
            last_rx_ms: initial_now_ms,
            last_keepalive_sent_ms: 0,
            keepalive_seq: 1,
            pending_nonce: None,
            keepalives_sent: 0,
            keepalives_acked: 0,
            consecutive_missed: 0,
        }
    }

    pub const fn with_interval_ms(mut self, interval_ms: u64) -> Self {
        self.interval_ms = interval_ms;
        self
    }

    #[inline]
    pub const fn interval_ms(&self) -> u64 {
        self.interval_ms
    }

    #[inline]
    pub const fn keepalives_sent(&self) -> u64 {
        self.keepalives_sent
    }

    #[inline]
    pub const fn keepalives_acked(&self) -> u64 {
        self.keepalives_acked
    }

    #[inline]
    pub const fn consecutive_missed(&self) -> u32 {
        self.consecutive_missed
    }

    /// Records normal outbound media/input/control traffic (resets idle silence timer).
    #[inline]
    pub fn on_data_tx(&mut self, now_ms: u64) {
        self.last_tx_ms = now_ms;
    }

    /// Records normal inbound authenticated traffic (proves NAT mapping is alive).
    #[inline]
    pub fn on_data_rx(&mut self, now_ms: u64) {
        self.last_rx_ms = now_ms;
        self.consecutive_missed = 0;
        self.pending_nonce = None;
    }

    /// Records receipt of a matching `CgnatKeepaliveAck` frame.
    #[inline]
    pub fn on_keepalive_ack(&mut self, frame: &PathProbeFrame, now_ms: u64) -> bool {
        if frame.kind != PathProbeKind::CgnatKeepaliveAck {
            return false;
        }
        if let Some(expected) = self.pending_nonce {
            if constant_time_eq_8(&expected, &frame.challenge_nonce) {
                self.pending_nonce = None;
                self.last_rx_ms = now_ms;
                self.consecutive_missed = 0;
                self.keepalives_acked = self.keepalives_acked.saturating_add(1);
                return true;
            }
        }
        false
    }

    /// Returns `true` when `>= 3` consecutive keepalives went unacknowledged, indicating the
    /// carrier NAT mapping likely aged out and a 0-RTT migration / re-punch should trigger.
    #[inline]
    pub const fn is_mapping_stale(&self) -> bool {
        self.consecutive_missed >= CGNAT_KEEPALIVE_MAX_MISSED
    }

    /// Polls whether a lightweight `0x05` `CgnatKeepalive` frame should be emitted at `now_ms`.
    ///
    /// Strictly returns `None` for:
    /// - Inactive / standby sessions (`session_active == false`),
    /// - `PathProfile::Lan`,
    /// - Active WAN sessions with traffic within the last `interval_ms` (default `15_000 ms`).
    pub fn poll_keepalive(
        &mut self,
        session_active: bool,
        profile: PathProfile,
        active_path: NetPathType,
        now_ms: u64,
        now_us: u64,
    ) -> Option<PathProbeFrame> {
        if !session_active {
            return None;
        }
        let effective_interval_ms = match profile {
            PathProfile::Lan { .. } => return None,
            PathProfile::WanP2p {
                nat_keepalive_sec, ..
            } => {
                if nat_keepalive_sec == 0 {
                    return None;
                }
                let profile_ms = (nat_keepalive_sec as u64).saturating_mul(1000);
                self.interval_ms.min(profile_ms)
            }
        };

        let last_activity = self.last_tx_ms.max(self.last_rx_ms);
        if now_ms.saturating_sub(last_activity) < effective_interval_ms {
            return None;
        }
        if self.last_keepalive_sent_ms > 0
            && now_ms.saturating_sub(self.last_keepalive_sent_ms) < effective_interval_ms
        {
            return None;
        }

        if self.pending_nonce.is_some() {
            self.consecutive_missed = self.consecutive_missed.saturating_add(1);
        }

        let seq = self.keepalive_seq;
        self.keepalive_seq = self.keepalive_seq.wrapping_add(1).max(1);
        let nonce = seq.to_le_bytes();
        self.pending_nonce = Some(nonce);
        self.last_keepalive_sent_ms = now_ms;
        self.last_tx_ms = now_ms;
        self.keepalives_sent = self.keepalives_sent.saturating_add(1);

        Some(PathProbeFrame::new_cgnat_keepalive(
            active_path,
            nonce,
            now_us,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zb_crypto::{CipherSuite, ZbAeadCipher};

    fn test_session(sid: u32, peer: SocketAddr) -> MuxCryptoSession {
        let k1 = [0x11u8; 32];
        let k2 = [0x22u8; 32];
        MuxCryptoSession::new(
            sid,
            true,
            1,
            ZbAeadCipher::from_key32(CipherSuite::Aes256Gcm, &k1).expect("tx"),
            ZbAeadCipher::from_key32(CipherSuite::Aes256Gcm, &k2).expect("rx"),
            peer,
        )
        .with_auto_migrate(false)
    }

    #[test]
    fn on_path_response_rejects_non_response_kind_and_expired_challenge() {
        let sid = 0x1234_5678u32;
        let orig_peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 40000);
        let new_peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 40001);
        let nonce = [0xA1, 0xB2, 0xC3, 0xD4, 0xE5, 0xF6, 0x07, 0x18];

        let mut sess = test_session(sid, orig_peer);
        let mut pmtud = DplpmtudStateMachine::new(0);
        let mut ctrl = MigrationController::new(sid, NetPathType::LanDirect, orig_peer)
            .with_challenge_timeout_ms(500);

        let challenge = ctrl.begin_active_migration(
            new_peer,
            NetPathType::WanStunConeP2p,
            false,
            nonce,
            1_000,
            1_000_000,
        );

        // 1. Passing a PathChallenge (wrong kind, even with matching nonce!) MUST be rejected.
        assert!(matches!(
            ctrl.on_path_response_received(
                new_peer,
                &challenge,
                1_050,
                1_050_000,
                &mut sess,
                &mut pmtud,
            ),
            Err(NetError::MigrationRejected(id)) if id == sid
        ));
        assert_eq!(sess.active_peer_addr(), orig_peer);

        // 2. Passing a CgnatKeepalive (wrong kind, matching nonce!) MUST also be rejected.
        let keepalive =
            PathProbeFrame::new_cgnat_keepalive(NetPathType::WanStunConeP2p, nonce, 1_060_000);
        assert!(matches!(
            ctrl.on_path_response_received(
                new_peer,
                &keepalive,
                1_060,
                1_060_000,
                &mut sess,
                &mut pmtud,
            ),
            Err(NetError::MigrationRejected(id)) if id == sid
        ));
        assert_eq!(sess.active_peer_addr(), orig_peer);

        // 3. Valid PathResponse arriving AFTER challenge_timeout_ms (500 ms) MUST be rejected!
        let valid_resp =
            PathProbeFrame::new_response(NetPathType::WanStunConeP2p, 0, nonce, 1_000_000);
        assert!(matches!(
            ctrl.on_path_response_received(
                new_peer,
                &valid_resp,
                1_600,
                1_600_000,
                &mut sess,
                &mut pmtud,
            ),
            Err(NetError::MigrationRejected(id)) if id == sid
        ));
        assert_eq!(sess.active_peer_addr(), orig_peer);
        assert_eq!(ctrl.migrations_completed(), 0);
        assert_eq!(ctrl.rejected_invalid_responses(), 3);
    }
}
