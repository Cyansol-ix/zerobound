use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::BufMut;
use dashmap::DashMap;
use rand::RngCore;
use rand::rngs::OsRng;
use thiserror::Error;
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tracing::{debug, trace, warn};
use zb_proto::{AEAD_TAG_BYTES, ChannelId, DeviceId, OuterFlags, OuterHeader, PACKET_MAX_PAYLOAD_BYTES};

use crate::registry::current_unix_ms;
use crate::stun::bind_tuned_udp_socket;

pub const DEFAULT_RELAY_UDP_PORT: u16 = 47991;
pub const DEFAULT_RELAY_TTL_SECS: u64 = 300;
/// Default per-session cap: 50 Mbps (~6.25 MB/s) to prevent one relayed session starving a node.
pub const DEFAULT_RELAY_RATE_CAP_BYTES_PER_SEC: u64 = 6_250_000;
/// OuterHeader wire size (12 bytes).
pub const OUTER_HEADER_LEN: usize = 12;
/// Minimum length of an encrypted ZeroBound UDP datagram (12B OuterHeader + 16B AEAD Tag).
pub const MIN_ENCRYPTED_DATAGRAM_LEN: usize = OUTER_HEADER_LEN + AEAD_TAG_BYTES;
/// Maximum allowed relay UDP datagram size.
pub const MAX_RELAY_DATAGRAM_LEN: usize = OUTER_HEADER_LEN + PACKET_MAX_PAYLOAD_BYTES + AEAD_TAG_BYTES;

/// Authenticated endpoint-binding control frame for NAT4 peers whose UDP source port is
/// learned on first packet: `b"ZBRB" (4B) || session_id (4B LE) || role (1B: 0=A,1=B) || token (16B)`.
pub const RELAY_BIND_MAGIC: &[u8; 4] = b"ZBRB";
pub const RELAY_BIND_ACK_MAGIC: &[u8; 4] = b"ZBRA";
/// Authenticated relay-release control frame emitted when a session upgrades 0-RTT from
/// Tier 5 Relay back to direct P2P: `b"ZBRU" (4B) || session_id (4B LE) || role (1B) || token (16B)`.
pub const RELAY_RELEASE_MAGIC: &[u8; 4] = b"ZBRU";
pub const RELAY_RELEASE_ACK_MAGIC: &[u8; 4] = b"ZBRK";
pub const RELAY_BIND_FRAME_LEN: usize = 25;
pub const RELAY_BIND_ACK_LEN: usize = 9;
pub const RELAY_RELEASE_FRAME_LEN: usize = 25;
pub const RELAY_RELEASE_ACK_LEN: usize = 9;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum RelayError {
    #[error("session_id must be non-zero")]
    InvalidSessionId,
    #[error("relay binding already exists for session_id {0}")]
    DuplicateSession(u32),
    #[error("relay binding not found for session_id {0}")]
    SessionNotFound(u32),
    #[error("relay binding expired for session_id {0}")]
    SessionExpired(u32),
    #[error("requester is not an authorized participant of this relay session")]
    Unauthorized,
    #[error("invalid TTL or rate cap")]
    InvalidConfig,
}

/// Participating peer identities and optional pre-known UDP endpoints for a relay binding.
/// Contains routing metadata only — never encryption keys.
#[derive(Debug, Clone, Copy)]
pub struct RelayPeers {
    pub owner_a: DeviceId,
    pub owner_b: DeviceId,
    pub addr_a: Option<SocketAddr>,
    pub addr_b: Option<SocketAddr>,
}

/// Returned to signaling upon allocating a Tier 5 blind micro-relay session.
///
/// NOTE: The relay NEVER receives, stores, or derives any session encryption key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayAllocation {
    pub session_id: u32,
    pub bind_token_a: [u8; 16],
    pub bind_token_b: [u8; 16],
    pub expires_at_ms: u64,
    pub max_bytes_per_sec: u64,
}

#[derive(Debug, Clone)]
struct ByteTokenBucket {
    tokens: f64,
    capacity: f64,
    rate_bytes_per_sec: f64,
    last_refill_ms: u64,
}

impl ByteTokenBucket {
    fn new(rate_bytes_per_sec: u64, now_ms: u64) -> Self {
        let rate = rate_bytes_per_sec.max(1500) as f64;
        // Allow 250ms burst (at least 64 KiB) for IDR frame pacing tolerance.
        let capacity = (rate * 0.25).max(65_536.0);
        Self {
            tokens: capacity,
            capacity,
            rate_bytes_per_sec: rate,
            last_refill_ms: now_ms,
        }
    }

    fn consume(&mut self, bytes: usize, now_ms: u64) -> bool {
        if now_ms > self.last_refill_ms {
            let elapsed_secs = (now_ms - self.last_refill_ms) as f64 / 1000.0;
            self.tokens = (self.tokens + elapsed_secs * self.rate_bytes_per_sec).min(self.capacity);
            self.last_refill_ms = now_ms;
        }
        let cost = bytes as f64;
        if self.tokens >= cost {
            self.tokens -= cost;
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone)]
struct RelayBinding {
    session_id: u32,
    owner_a: DeviceId,
    owner_b: DeviceId,
    peer_a: Option<SocketAddr>,
    peer_b: Option<SocketAddr>,
    bind_token_a: [u8; 16],
    bind_token_b: [u8; 16],
    expires_at_ms: u64,
    rate_bucket: ByteTokenBucket,
    packets_forwarded: u64,
    bytes_forwarded: u64,
}

impl RelayBinding {
    fn is_owner(&self, requester: DeviceId) -> bool {
        requester == self.owner_a || requester == self.owner_b
    }
}

/// Summary returned when a Tier 5 relay binding is explicitly released (e.g. after 0-RTT
/// Relay-to-P2P upgrade), allowing signaling to notify the counterpart owner and reclaim state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelayReleaseInfo {
    pub session_id: u32,
    pub owner_a: DeviceId,
    pub owner_b: DeviceId,
    pub packets_forwarded: u64,
    pub bytes_forwarded: u64,
}

impl RelayReleaseInfo {
    #[inline]
    pub fn counterpart_of(&self, requester: DeviceId) -> Option<DeviceId> {
        if requester == self.owner_a {
            Some(self.owner_b)
        } else if requester == self.owner_b {
            Some(self.owner_a)
        } else {
            None
        }
    }

    #[inline]
    pub fn counterpart_for_role(&self, role: u8) -> Option<DeviceId> {
        match role {
            0 => Some(self.owner_b),
            1 => Some(self.owner_a),
            _ => None,
        }
    }
}

#[derive(Debug, Default)]
pub struct RelayMetrics {
    pub packets_forwarded: AtomicU64,
    pub bytes_forwarded: AtomicU64,
    pub bind_acks_sent: AtomicU64,
    pub release_acks_sent: AtomicU64,
    pub bindings_released_on_upgrade: AtomicU64,
    pub dropped_malformed: AtomicU64,
    pub dropped_unknown_session: AtomicU64,
    pub dropped_unauthorized: AtomicU64,
    pub dropped_expired: AtomicU64,
    pub dropped_rate_limited: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForwardDecision {
    ForwardTo(SocketAddr),
    SendBindAck { to: SocketAddr, session_id: u32, role: u8 },
    SendReleaseAck { to: SocketAddr, session_id: u32, role: u8 },
    DropMalformed,
    DropUnknownSession,
    DropUnauthorized,
    DropExpired,
    DropRateLimited,
}

/// Parses ONLY the 12-byte plaintext `OuterHeader` from a UDP datagram without touching or
/// attempting to decrypt the encrypted ciphertext payload.
#[inline]
pub fn parse_outer_header(buf: &[u8]) -> Option<OuterHeader> {
    if buf.len() < OUTER_HEADER_LEN || buf.len() > MAX_RELAY_DATAGRAM_LEN {
        return None;
    }
    let channel_type = buf[0];
    ChannelId::from_u8(channel_type)?;

    let flags = buf[1];
    let hdr_ext = u16::from_le_bytes([buf[2], buf[3]]);
    let session_id = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
    let packet_seq = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);

    if session_id == 0 {
        return None;
    }
    if (flags & OuterFlags::ENCRYPTED.bits()) != 0 && buf.len() < MIN_ENCRYPTED_DATAGRAM_LEN {
        return None;
    }

    Some(OuterHeader {
        channel_type,
        flags,
        hdr_ext,
        session_id,
        packet_seq,
    })
}

/// Encodes an authenticated `ZBRB` endpoint-binding control frame for NAT traversal peers.
/// Shared with integration tests for live UDP relay endpoint binding verification.
#[allow(dead_code)]
pub fn encode_relay_bind_frame(session_id: u32, role: u8, bind_token: &[u8; 16]) -> [u8; RELAY_BIND_FRAME_LEN] {
    let mut frame = [0u8; RELAY_BIND_FRAME_LEN];
    let mut slice = &mut frame[..];
    slice.put_slice(RELAY_BIND_MAGIC);
    slice.put_u32_le(session_id);
    slice.put_u8(role);
    slice.put_slice(bind_token);
    frame
}

/// Encodes an authenticated `ZBRU` relay-release control frame sent after a 0-RTT P2P upgrade.
#[allow(dead_code)]
pub fn encode_relay_release_frame(
    session_id: u32,
    role: u8,
    bind_token: &[u8; 16],
) -> [u8; RELAY_RELEASE_FRAME_LEN] {
    let mut frame = [0u8; RELAY_RELEASE_FRAME_LEN];
    let mut slice = &mut frame[..];
    slice.put_slice(RELAY_RELEASE_MAGIC);
    slice.put_u32_le(session_id);
    slice.put_u8(role);
    slice.put_slice(bind_token);
    frame
}

/// Zero-decrypt blind relay routing table.
///
/// IRON LAW: This structure NEVER stores session encryption keys and NEVER decrypts payloads.
pub struct RelayTable {
    bindings: DashMap<u32, RelayBinding>,
    metrics: Arc<RelayMetrics>,
}

impl Default for RelayTable {
    fn default() -> Self {
        Self::new()
    }
}

impl RelayTable {
    pub fn new() -> Self {
        Self {
            bindings: DashMap::new(),
            metrics: Arc::new(RelayMetrics::default()),
        }
    }

    pub fn metrics(&self) -> Arc<RelayMetrics> {
        Arc::clone(&self.metrics)
    }

    /// Allocates a new Tier 5 blind relay binding with owner identities, TTL, and rate cap.
    pub fn allocate(
        &self,
        session_id: u32,
        peers: RelayPeers,
        ttl_secs: u64,
        max_bytes_per_sec: u64,
        now_ms: u64,
    ) -> Result<RelayAllocation, RelayError> {
        if session_id == 0 {
            return Err(RelayError::InvalidSessionId);
        }
        if ttl_secs == 0 || max_bytes_per_sec == 0 {
            return Err(RelayError::InvalidConfig);
        }

        let mut bind_token_a = [0u8; 16];
        let mut bind_token_b = [0u8; 16];
        OsRng.fill_bytes(&mut bind_token_a);
        OsRng.fill_bytes(&mut bind_token_b);

        let expires_at_ms = now_ms.saturating_add(ttl_secs.saturating_mul(1000));
        let binding = RelayBinding {
            session_id,
            owner_a: peers.owner_a,
            owner_b: peers.owner_b,
            peer_a: peers.addr_a,
            peer_b: peers.addr_b,
            bind_token_a,
            bind_token_b,
            expires_at_ms,
            rate_bucket: ByteTokenBucket::new(max_bytes_per_sec, now_ms),
            packets_forwarded: 0,
            bytes_forwarded: 0,
        };

        match self.bindings.entry(session_id) {
            dashmap::mapref::entry::Entry::Vacant(v) => {
                v.insert(binding);
            }
            dashmap::mapref::entry::Entry::Occupied(mut o) => {
                if o.get().expires_at_ms <= now_ms {
                    o.insert(binding);
                } else {
                    return Err(RelayError::DuplicateSession(session_id));
                }
            }
        }

        Ok(RelayAllocation {
            session_id,
            bind_token_a,
            bind_token_b,
            expires_at_ms,
            max_bytes_per_sec,
        })
    }

    /// Refreshes the TTL of a live relay binding only if `requester` is one of the two
    /// participating owners and the binding has not already expired.
    pub fn refresh_ttl(
        &self,
        session_id: u32,
        requester: DeviceId,
        ttl_secs: u64,
        now_ms: u64,
    ) -> Result<u64, RelayError> {
        if ttl_secs == 0 {
            return Err(RelayError::InvalidConfig);
        }
        let mut entry = self
            .bindings
            .get_mut(&session_id)
            .ok_or(RelayError::SessionNotFound(session_id))?;
        if !entry.is_owner(requester) {
            return Err(RelayError::Unauthorized);
        }
        if entry.expires_at_ms <= now_ms {
            return Err(RelayError::SessionExpired(session_id));
        }
        let new_exp = now_ms.saturating_add(ttl_secs.saturating_mul(1000));
        entry.expires_at_ms = new_exp;
        Ok(new_exp)
    }

    /// Releases a relay binding only if `requester` is one of the two participating owners,
    /// returning metadata so signaling can notify the peer counterpart and reclaim state.
    pub fn remove_by_owner_with_info(
        &self,
        session_id: u32,
        requester: DeviceId,
    ) -> Result<Option<RelayReleaseInfo>, RelayError> {
        let is_owner = match self.bindings.get(&session_id) {
            Some(entry) => entry.is_owner(requester),
            None => return Ok(None),
        };
        if !is_owner {
            return Err(RelayError::Unauthorized);
        }
        let removed = self
            .bindings
            .remove_if(&session_id, |_, entry| entry.is_owner(requester));
        if let Some((_, entry)) = removed {
            self.metrics
                .bindings_released_on_upgrade
                .fetch_add(1, Ordering::Relaxed);
            Ok(Some(RelayReleaseInfo {
                session_id: entry.session_id,
                owner_a: entry.owner_a,
                owner_b: entry.owner_b,
                packets_forwarded: entry.packets_forwarded,
                bytes_forwarded: entry.bytes_forwarded,
            }))
        } else {
            Ok(None)
        }
    }

    /// Atomically verifies `(session_id, role, bind_token)` in constant time and removes the
    /// Tier 5 relay binding, returning [`RelayReleaseInfo`] so signaling can notify the peer.
    ///
    /// - Returns `Ok(None)` if no binding exists for `session_id`.
    /// - Returns `Err(RelayError::Unauthorized)` if `role` is invalid or `bind_token` mismatches
    ///   (without mutating or releasing the binding).
    pub fn remove_by_bind_token_with_info(
        &self,
        session_id: u32,
        role: u8,
        bind_token: &[u8; 16],
    ) -> Result<Option<RelayReleaseInfo>, RelayError> {
        let authorized = match self.bindings.get(&session_id) {
            Some(binding) => match role {
                0 => constant_time_eq_16(&binding.bind_token_a, bind_token),
                1 => constant_time_eq_16(&binding.bind_token_b, bind_token),
                _ => false,
            },
            None => return Ok(None),
        };

        if !authorized {
            self.metrics
                .dropped_unauthorized
                .fetch_add(1, Ordering::Relaxed);
            return Err(RelayError::Unauthorized);
        }

        let removed = self.bindings.remove_if(&session_id, |_, binding| match role {
            0 => constant_time_eq_16(&binding.bind_token_a, bind_token),
            1 => constant_time_eq_16(&binding.bind_token_b, bind_token),
            _ => false,
        });

        if let Some((_, entry)) = removed {
            self.metrics
                .bindings_released_on_upgrade
                .fetch_add(1, Ordering::Relaxed);
            Ok(Some(RelayReleaseInfo {
                session_id: entry.session_id,
                owner_a: entry.owner_a,
                owner_b: entry.owner_b,
                packets_forwarded: entry.packets_forwarded,
                bytes_forwarded: entry.bytes_forwarded,
            }))
        } else {
            Ok(None)
        }
    }

    /// Releases a relay binding only if `requester` is one of the two participating owners.
    #[allow(dead_code)]
    pub fn remove_by_owner(
        &self,
        session_id: u32,
        requester: DeviceId,
    ) -> Result<bool, RelayError> {
        Ok(self
            .remove_by_owner_with_info(session_id, requester)?
            .is_some())
    }

    pub fn active_session_count(&self) -> usize {
        self.bindings.len()
    }

    pub fn evict_expired(&self, now_ms: u64) -> usize {
        let mut removed = 0usize;
        self.bindings.retain(|_, b| {
            let keep = b.expires_at_ms > now_ms;
            if !keep {
                removed += 1;
            }
            keep
        });
        removed
    }

    /// Evaluates an incoming UDP datagram and determines its blind forwarding destination.
    ///
    /// Performs ZERO decryption: only inspects either the 25B `ZBRB` endpoint bind frame or
    /// the 12B plaintext `OuterHeader.session_id`.
    pub fn route_datagram(
        &self,
        packet: &[u8],
        src_addr: SocketAddr,
        now_ms: u64,
    ) -> ForwardDecision {
        // 1. Authenticated NAT endpoint bind frame (`ZBRB`).
        if packet.len() == RELAY_BIND_FRAME_LEN && &packet[0..4] == RELAY_BIND_MAGIC {
            return self.handle_bind_frame(packet, src_addr, now_ms);
        }

        // 1b. Authenticated Relay-to-P2P upgrade release frame (`ZBRU`).
        if packet.len() == RELAY_RELEASE_FRAME_LEN && &packet[0..4] == RELAY_RELEASE_MAGIC {
            return self.handle_release_frame(packet, src_addr);
        }

        // 2. Standard encrypted media/input/control datagram (`OuterHeader + Ciphertext + 16B Tag`).
        let Some(header) = parse_outer_header(packet) else {
            self.metrics
                .dropped_malformed
                .fetch_add(1, Ordering::Relaxed);
            return ForwardDecision::DropMalformed;
        };

        let Some(mut binding) = self.bindings.get_mut(&header.session_id) else {
            self.metrics
                .dropped_unknown_session
                .fetch_add(1, Ordering::Relaxed);
            return ForwardDecision::DropUnknownSession;
        };

        debug_assert_eq!(binding.session_id, header.session_id);

        if binding.expires_at_ms <= now_ms {
            self.metrics.dropped_expired.fetch_add(1, Ordering::Relaxed);
            return ForwardDecision::DropExpired;
        }

        // Strict source-endpoint authorization check: only registered peer_a <-> peer_b may pass.
        let target = if binding.peer_a == Some(src_addr) {
            binding.peer_b
        } else if binding.peer_b == Some(src_addr) {
            binding.peer_a
        } else {
            self.metrics
                .dropped_unauthorized
                .fetch_add(1, Ordering::Relaxed);
            return ForwardDecision::DropUnauthorized;
        };

        let Some(dst_addr) = target else {
            // Peer counterpart has not bound its endpoint yet.
            self.metrics
                .dropped_unauthorized
                .fetch_add(1, Ordering::Relaxed);
            return ForwardDecision::DropUnauthorized;
        };

        if !binding.rate_bucket.consume(packet.len(), now_ms) {
            self.metrics
                .dropped_rate_limited
                .fetch_add(1, Ordering::Relaxed);
            return ForwardDecision::DropRateLimited;
        }

        binding.packets_forwarded = binding.packets_forwarded.saturating_add(1);
        binding.bytes_forwarded = binding.bytes_forwarded.saturating_add(packet.len() as u64);

        self.metrics
            .packets_forwarded
            .fetch_add(1, Ordering::Relaxed);
        self.metrics
            .bytes_forwarded
            .fetch_add(packet.len() as u64, Ordering::Relaxed);

        ForwardDecision::ForwardTo(dst_addr)
    }

    fn handle_bind_frame(
        &self,
        packet: &[u8],
        src_addr: SocketAddr,
        now_ms: u64,
    ) -> ForwardDecision {
        let session_id = u32::from_le_bytes([packet[4], packet[5], packet[6], packet[7]]);
        let role = packet[8];
        let token = &packet[9..25];

        let Some(mut binding) = self.bindings.get_mut(&session_id) else {
            self.metrics
                .dropped_unknown_session
                .fetch_add(1, Ordering::Relaxed);
            return ForwardDecision::DropUnknownSession;
        };

        if binding.expires_at_ms <= now_ms {
            self.metrics.dropped_expired.fetch_add(1, Ordering::Relaxed);
            return ForwardDecision::DropExpired;
        }

        let token_ok = match role {
            0 => constant_time_eq_16(&binding.bind_token_a, token),
            1 => constant_time_eq_16(&binding.bind_token_b, token),
            _ => false,
        };

        if !token_ok {
            self.metrics
                .dropped_unauthorized
                .fetch_add(1, Ordering::Relaxed);
            return ForwardDecision::DropUnauthorized;
        }

        if role == 0 {
            binding.peer_a = Some(src_addr);
        } else {
            binding.peer_b = Some(src_addr);
        }

        self.metrics.bind_acks_sent.fetch_add(1, Ordering::Relaxed);
        ForwardDecision::SendBindAck {
            to: src_addr,
            session_id,
            role,
        }
    }

    fn handle_release_frame(&self, packet: &[u8], src_addr: SocketAddr) -> ForwardDecision {
        let session_id = u32::from_le_bytes([packet[4], packet[5], packet[6], packet[7]]);
        let role = packet[8];
        let mut token = [0u8; 16];
        token.copy_from_slice(&packet[9..25]);

        match self.remove_by_bind_token_with_info(session_id, role, &token) {
            Ok(Some(_)) => {
                self.metrics
                    .release_acks_sent
                    .fetch_add(1, Ordering::Relaxed);
                ForwardDecision::SendReleaseAck {
                    to: src_addr,
                    session_id,
                    role,
                }
            }
            Ok(None) => {
                self.metrics
                    .dropped_unknown_session
                    .fetch_add(1, Ordering::Relaxed);
                ForwardDecision::DropUnknownSession
            }
            Err(RelayError::Unauthorized) => ForwardDecision::DropUnauthorized,
            Err(_) => ForwardDecision::DropMalformed,
        }
    }
}

#[inline]
fn constant_time_eq_16(a: &[u8; 16], b: &[u8]) -> bool {
    if b.len() != 16 {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..16 {
        diff |= a[i] ^ b[i];
    }
    core::hint::black_box(diff) == 0
}

/// UDP zero-decrypt micro-relay server loop.
pub struct MicroRelayServer {
    socket: UdpSocket,
    local_addr: SocketAddr,
    table: Arc<RelayTable>,
}

impl MicroRelayServer {
    pub fn bind(bind_addr: SocketAddr, table: Arc<RelayTable>) -> std::io::Result<Self> {
        let socket = bind_tuned_udp_socket(bind_addr)?;
        let local_addr = socket.local_addr()?;
        Ok(Self {
            socket,
            local_addr,
            table,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Runs the zero-allocation blind UDP forwarding loop until shutdown is signaled.
    pub async fn run(self, mut shutdown: watch::Receiver<bool>) {
        let mut buf = [0u8; 2048];
        let mut ack_buf = [0u8; RELAY_BIND_ACK_LEN];
        ack_buf[0..4].copy_from_slice(RELAY_BIND_ACK_MAGIC);
        let mut rel_ack_buf = [0u8; RELAY_RELEASE_ACK_LEN];
        rel_ack_buf[0..4].copy_from_slice(RELAY_RELEASE_ACK_MAGIC);

        debug!(addr = %self.local_addr, "Tier 5 zero-decrypt micro-relay listening");

        loop {
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                res = self.socket.recv_from(&mut buf) => {
                    match res {
                        Ok((len, src)) => {
                            let now_ms = current_unix_ms();
                            match self.table.route_datagram(&buf[..len], src, now_ms) {
                                ForwardDecision::ForwardTo(dst) => {
                                    // Blind verbatim forwarding: ciphertext and AEAD tag untouched.
                                    if let Err(err) = self.socket.send_to(&buf[..len], dst).await {
                                        warn!(%src, %dst, error = %err, "relay forward send_to failed");
                                    }
                                }
                                ForwardDecision::SendBindAck { to, session_id, role } => {
                                    ack_buf[4..8].copy_from_slice(&session_id.to_le_bytes());
                                    ack_buf[8] = role;
                                    if let Err(err) = self.socket.send_to(&ack_buf, to).await {
                                        warn!(%to, error = %err, "relay bind ack send_to failed");
                                    }
                                }
                                ForwardDecision::SendReleaseAck { to, session_id, role } => {
                                    rel_ack_buf[4..8].copy_from_slice(&session_id.to_le_bytes());
                                    rel_ack_buf[8] = role;
                                    if let Err(err) = self.socket.send_to(&rel_ack_buf, to).await {
                                        warn!(%to, error = %err, "relay release ack send_to failed");
                                    }
                                }
                                decision => {
                                    trace!(%src, ?decision, len, "relay dropped datagram");
                                }
                            }
                        }
                        Err(err) => {
                            warn!(error = %err, "micro-relay recv_from error");
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4};

    fn build_encrypted_datagram(session_id: u32, seq: u32, payload: &[u8]) -> Vec<u8> {
        let mut pkt = Vec::with_capacity(OUTER_HEADER_LEN + payload.len() + AEAD_TAG_BYTES);
        pkt.push(ChannelId::VideoStream as u8);
        pkt.push(OuterFlags::ENCRYPTED.bits());
        pkt.extend_from_slice(&0u16.to_le_bytes());
        pkt.extend_from_slice(&session_id.to_le_bytes());
        pkt.extend_from_slice(&seq.to_le_bytes());
        pkt.extend_from_slice(payload);
        // Opaque 16-byte AEAD tag (relay never inspects or decrypts it).
        pkt.extend_from_slice(&[0xA5u8; AEAD_TAG_BYTES]);
        pkt
    }

    #[test]
    fn relay_table_enforces_authorization_ttl_and_rate_cap() {
        let table = RelayTable::new();
        let peer_a = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 41001));
        let peer_b = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 41002));
        let attacker = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 49999));

        let owner_a = DeviceId([0xA1; 16]);
        let owner_b = DeviceId([0xB2; 16]);
        let intruder = DeviceId([0xFF; 16]);

        let now = 100_000u64;
        table
            .allocate(
                0x1234_5678,
                RelayPeers {
                    owner_a,
                    owner_b,
                    addr_a: Some(peer_a),
                    addr_b: Some(peer_b),
                },
                60,
                100_000,
                now,
            )
            .expect("allocate");

        // Non-owner cannot refresh or release another session's relay binding.
        assert_eq!(
            table.refresh_ttl(0x1234_5678, intruder, 60, now + 5),
            Err(RelayError::Unauthorized)
        );
        assert_eq!(
            table.remove_by_owner(0x1234_5678, intruder),
            Err(RelayError::Unauthorized)
        );
        assert_eq!(table.active_session_count(), 1);

        let dgram = build_encrypted_datagram(0x1234_5678, 1, b"opaque-aead-ciphertext");

        // Authorized peer A -> peer B
        assert_eq!(
            table.route_datagram(&dgram, peer_a, now + 10),
            ForwardDecision::ForwardTo(peer_b)
        );
        // Authorized peer B -> peer A
        assert_eq!(
            table.route_datagram(&dgram, peer_b, now + 20),
            ForwardDecision::ForwardTo(peer_a)
        );
        // Unauthorized third party -> dropped!
        assert_eq!(
            table.route_datagram(&dgram, attacker, now + 30),
            ForwardDecision::DropUnauthorized
        );
        // Exceed per-session rate cap (burst capacity is 65_536B for 100_000 B/s).
        let big_dgram = build_encrypted_datagram(0x1234_5678, 2, &[0xCCu8; 1300]);
        let mut rate_limited_seen = false;
        for _ in 0..80 {
            if table.route_datagram(&big_dgram, peer_a, now + 35)
                == ForwardDecision::DropRateLimited
            {
                rate_limited_seen = true;
                break;
            }
        }
        assert!(rate_limited_seen, "per-session relay rate cap must trigger");
        // Expired TTL -> dropped AND refresh_ttl MUST reject reviving an expired session!
        assert_eq!(
            table.route_datagram(&dgram, peer_a, now + 60_001),
            ForwardDecision::DropExpired
        );
        assert_eq!(
            table.refresh_ttl(0x1234_5678, owner_a, 60, now + 60_001),
            Err(RelayError::SessionExpired(0x1234_5678))
        );
        assert_eq!(table.evict_expired(now + 60_001), 1);
    }

    #[tokio::test]
    async fn real_udp_micro_relay_forwards_blindly_and_drops_unauthorized() {
        let table = Arc::new(RelayTable::new());
        let server = MicroRelayServer::bind(
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)),
            Arc::clone(&table),
        )
        .expect("bind micro-relay");
        let relay_addr = server.local_addr();

        let (tx_shutdown, rx_shutdown) = watch::channel(false);
        let handle = tokio::spawn(server.run(rx_shutdown));

        let peer_a = UdpSocket::bind("127.0.0.1:0").await.expect("bind a");
        let peer_b = UdpSocket::bind("127.0.0.1:0").await.expect("bind b");
        let rogue = UdpSocket::bind("127.0.0.1:0").await.expect("bind rogue");

        let sid = 0xCAFE_BABEu32;
        table
            .allocate(
                sid,
                RelayPeers {
                    owner_a: DeviceId([0x01; 16]),
                    owner_b: DeviceId([0x02; 16]),
                    addr_a: Some(peer_a.local_addr().unwrap()),
                    addr_b: Some(peer_b.local_addr().unwrap()),
                },
                120,
                DEFAULT_RELAY_RATE_CAP_BYTES_PER_SEC,
                current_unix_ms(),
            )
            .expect("allocate relay");

        let ciphertext = build_encrypted_datagram(sid, 42, b"e2e-encrypted-video-slice-payload");

        // 1. Rogue sends valid-looking session_id from unauthorized socket -> must be dropped.
        rogue.send_to(&ciphertext, relay_addr).await.expect("rogue send");
        let mut rx_b = [0u8; 256];
        let rogue_res = tokio::time::timeout(
            std::time::Duration::from_millis(120),
            peer_b.recv_from(&mut rx_b),
        )
        .await;
        assert!(rogue_res.is_err(), "unauthorized datagram must never be forwarded");
        assert_eq!(
            table.metrics().dropped_unauthorized.load(Ordering::Relaxed),
            1
        );

        // 2. Peer A sends ciphertext -> Peer B receives identical untouched bytes.
        peer_a.send_to(&ciphertext, relay_addr).await.expect("a send");
        let (n, from) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            peer_b.recv_from(&mut rx_b),
        )
        .await
        .expect("timeout b")
        .expect("recv b");
        assert_eq!(from, relay_addr);
        assert_eq!(&rx_b[..n], ciphertext.as_slice());

        // 3. Peer B replies -> Peer A receives identical untouched bytes.
        let reply = build_encrypted_datagram(sid, 43, b"e2e-encrypted-input-packet");
        peer_b.send_to(&reply, relay_addr).await.expect("b send");
        let mut rx_a = [0u8; 256];
        let (na, from_a) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            peer_a.recv_from(&mut rx_a),
        )
        .await
        .expect("timeout a")
        .expect("recv a");
        assert_eq!(from_a, relay_addr);
        assert_eq!(&rx_a[..na], reply.as_slice());

        let _ = tx_shutdown.send(true);
        let _ = handle.await;
    }

    #[tokio::test]
    async fn udp_zbru_release_reclaims_binding_and_rejects_bad_token() {
        let table = Arc::new(RelayTable::new());
        let server = MicroRelayServer::bind(
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)),
            Arc::clone(&table),
        )
        .expect("bind micro-relay");
        let relay_addr = server.local_addr();

        let (tx_shutdown, rx_shutdown) = watch::channel(false);
        let handle = tokio::spawn(server.run(rx_shutdown));

        let peer_a = UdpSocket::bind("127.0.0.1:0").await.expect("bind a");
        let peer_b = UdpSocket::bind("127.0.0.1:0").await.expect("bind b");
        let sid = 0x55AA_1122u32;

        let alloc = table
            .allocate(
                sid,
                RelayPeers {
                    owner_a: DeviceId([0x11; 16]),
                    owner_b: DeviceId([0x22; 16]),
                    addr_a: Some(peer_a.local_addr().expect("addr a")),
                    addr_b: Some(peer_b.local_addr().expect("addr b")),
                },
                120,
                DEFAULT_RELAY_RATE_CAP_BYTES_PER_SEC,
                current_unix_ms(),
            )
            .expect("allocate");
        assert_eq!(table.active_session_count(), 1);

        // Wrong bind_token MUST be rejected and binding MUST remain active.
        let forged_release = encode_relay_release_frame(sid, 0, &[0xFF; 16]);
        peer_a
            .send_to(&forged_release, relay_addr)
            .await
            .expect("send forged release");
        let mut rx = [0u8; 64];
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(80), peer_a.recv_from(&mut rx))
                .await
                .is_err(),
            "forged ZBRU must not receive ACK"
        );
        assert_eq!(table.active_session_count(), 1);

        // Valid ZBRU release frame with authentic bind_token_a MUST reclaim binding immediately.
        let valid_release = encode_relay_release_frame(sid, 0, &alloc.bind_token_a);
        peer_a
            .send_to(&valid_release, relay_addr)
            .await
            .expect("send valid release");
        let (n, from) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            peer_a.recv_from(&mut rx),
        )
        .await
        .expect("release ack timeout")
        .expect("release ack recv");
        assert_eq!(from, relay_addr);
        assert_eq!(n, RELAY_RELEASE_ACK_LEN);
        assert_eq!(&rx[0..4], RELAY_RELEASE_ACK_MAGIC);
        assert_eq!(u32::from_le_bytes([rx[4], rx[5], rx[6], rx[7]]), sid);
        assert_eq!(rx[8], 0);
        assert_eq!(table.active_session_count(), 0);
        assert_eq!(
            table
                .metrics()
                .bindings_released_on_upgrade
                .load(Ordering::Relaxed),
            1
        );

        // Subsequent media datagrams for the reclaimed session MUST be dropped.
        let stale_pkt = build_encrypted_datagram(sid, 99, b"after-p2p-upgrade");
        peer_a
            .send_to(&stale_pkt, relay_addr)
            .await
            .expect("send stale");
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(80), peer_b.recv_from(&mut rx))
                .await
                .is_err(),
            "reclaimed relay binding must not forward further datagrams"
        );

        let _ = tx_shutdown.send(true);
        let _ = handle.await;
    }
}
