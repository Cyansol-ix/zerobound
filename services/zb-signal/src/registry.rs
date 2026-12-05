use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use dashmap::DashMap;
use rand::Rng;
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use zb_crypto::{CryptoError, DeviceIdentity, PIN_MAX_ATTEMPTS};
use zb_proto::{DeviceCode9, DeviceId, SIGNAL_HEARTBEAT_INTERVAL_SEC};

/// Standardized 45-second client standby heartbeat interval.
pub const HEARTBEAT_INTERVAL_SECS: u64 = SIGNAL_HEARTBEAT_INTERVAL_SEC;
/// ±2s power-saving coalesced timer leeway on Windows/macOS hosts.
pub const HEARTBEAT_LEEWAY_SECS: u64 = 2;
/// Entries silent strictly longer than 110s (> 2 missed 45s beats + ±2s leeway) are evicted.
pub const STALE_TIMEOUT_SECS: u64 = 110;
pub const STALE_TIMEOUT_MS: u64 = STALE_TIMEOUT_SECS * 1000;

const _: () = assert!(
    STALE_TIMEOUT_SECS >= 2 * (HEARTBEAT_INTERVAL_SECS + HEARTBEAT_LEEWAY_SECS),
    "stale timeout must tolerate two 45s heartbeats with power-saving timer leeway"
);

/// 128-slot 1-second resolution timing wheel (> STALE_TIMEOUT_SECS).
const WHEEL_SLOTS: usize = 128;

/// Exponential lockout durations (seconds) triggered after every 3 consecutive PIN failures.
pub const LOCKOUT_LADDER_SECS: [u64; 3] = [10, 60, 300];
pub const MAX_CONSECUTIVE_PIN_FAILURES: u8 = PIN_MAX_ATTEMPTS;

/// Maximum idle retention window (10 minutes) for unlocked rate-limiter entries.
pub const RATE_LIMIT_IDLE_TTL_MS: u64 = 600_000;
/// Hard upper bound on distinct tracked rate-limiter keys to prevent untrusted memory exhaustion.
pub const RATE_LIMIT_MAX_ENTRIES: usize = 65_536;

/// Strict input bounds enforced against untrusted signaling payloads.
pub const MAX_DEVICE_NAME_BYTES: usize = 64;
pub const MAX_ACCOUNT_ID_BYTES: usize = 128;
pub const MAX_FINGERPRINT_BYTES: usize = 128;
pub const MAX_CANDIDATES_PER_DEVICE: usize = 16;

const CODE9_MIN: u32 = 100_000_000;
const CODE9_MAX: u32 = 999_999_999;
const MAX_CODE_ALLOC_ATTEMPTS: usize = 64;

#[derive(Debug, Error)]
pub enum RegistryError {
    #[error("invalid 9-digit device code: {0}")]
    InvalidDeviceCode(u32),
    #[error("device not found")]
    DeviceNotFound,
    #[error("failed to allocate unique 9-digit device code")]
    CodeExhausted,
    #[error("input field '{field}' exceeds limit ({actual} > {max})")]
    InputTooLarge {
        field: &'static str,
        actual: usize,
        max: usize,
    },
    #[error(transparent)]
    Crypto(#[from] CryptoError),
}

/// NAT behavior classification obtained via dual-port RFC 5780 STUN probing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NatType {
    #[default]
    Unknown,
    OpenInternet,
    /// NAT1: Endpoint-Independent Mapping & Filtering.
    FullCone,
    /// NAT2: Endpoint-Independent Mapping, Address-Restricted Filtering.
    AddressRestrictedCone,
    /// NAT3: Endpoint-Independent Mapping, Port-Restricted Filtering.
    PortRestrictedCone,
    /// NAT4: Address/Port-Dependent Mapping.
    Symmetric,
}

/// Transport candidate category matching ZeroBound's 6-tier P2P waterfall.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateKind {
    Lan,
    WanIpv6,
    PortMapped,
    StunReflexive,
    Relay,
}

/// Network endpoint candidate advertised by a peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointCandidate {
    pub addr: SocketAddr,
    pub kind: CandidateKind,
    pub priority: u32,
}

/// Input payload for registering or refreshing an online device.
#[derive(Debug, Clone)]
pub struct DeviceRegistration {
    pub identity: DeviceIdentity,
    pub account_id: Option<String>,
    pub device_name: String,
    pub nat_type: NatType,
    pub port_delta: Option<i16>,
    pub candidates: Vec<EndpointCandidate>,
    pub measured_rtt_ms: u32,
    pub preferred_code: Option<DeviceCode9>,
}

/// Optional metadata refreshed alongside a 45s heartbeat.
#[derive(Debug, Clone, Default)]
pub struct HeartbeatUpdate {
    pub nat_type: Option<NatType>,
    pub port_delta: Option<Option<i16>>,
    pub candidates: Option<Vec<EndpointCandidate>>,
    pub measured_rtt_ms: Option<u32>,
}

/// Live device entry stored in `DeviceRegistry`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineDeviceRecord {
    pub device_id: [u8; 16],
    pub device_code: u32,
    pub account_id: Option<String>,
    pub device_name: String,
    pub ed25519_public: [u8; 32],
    pub x25519_public: [u8; 32],
    pub nat_type: NatType,
    pub port_delta: Option<i16>,
    pub candidates: Vec<EndpointCandidate>,
    pub measured_rtt_ms: u32,
    pub registered_at_unix_ms: u64,
    pub last_heartbeat_unix_ms: u64,
    #[serde(skip)]
    pub(crate) wheel_slot: usize,
}

impl OnlineDeviceRecord {
    pub fn device_id(&self) -> DeviceId {
        DeviceId(self.device_id)
    }

    pub fn device_code9(&self) -> DeviceCode9 {
        DeviceCode9(self.device_code)
    }
}

/// Returns current UNIX epoch time in milliseconds.
pub fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

struct HeartbeatWheel {
    slots: Vec<Mutex<HashSet<DeviceId>>>,
    last_tick_sec: AtomicU64,
}

impl HeartbeatWheel {
    fn new() -> Self {
        let mut slots = Vec::with_capacity(WHEEL_SLOTS);
        for _ in 0..WHEEL_SLOTS {
            slots.push(Mutex::new(HashSet::new()));
        }
        Self {
            slots,
            last_tick_sec: AtomicU64::new(0),
        }
    }

    fn slot_for_heartbeat_sec(hb_sec: u64) -> usize {
        ((hb_sec.saturating_add(STALE_TIMEOUT_SECS)) as usize) % WHEEL_SLOTS
    }

    fn schedule(&self, device_id: DeviceId, hb_sec: u64) -> usize {
        let _ = self.last_tick_sec.compare_exchange(
            0,
            hb_sec.saturating_sub(1),
            Ordering::AcqRel,
            Ordering::Relaxed,
        );
        let slot = Self::slot_for_heartbeat_sec(hb_sec);
        let mut guard = self.slots[slot]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(device_id);
        slot
    }

    fn enqueue_slot(&self, device_id: DeviceId, slot: usize) {
        let idx = slot % WHEEL_SLOTS;
        let mut guard = self.slots[idx]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(device_id);
    }

    fn drain_due_slots(&self, now_sec: u64) -> Vec<(usize, HashSet<DeviceId>)> {
        let prev = self.last_tick_sec.load(Ordering::Acquire);
        if prev == 0 {
            let _ = self.last_tick_sec.compare_exchange(
                0,
                now_sec,
                Ordering::AcqRel,
                Ordering::Relaxed,
            );
            return Vec::new();
        }
        if now_sec < prev {
            return Vec::new();
        }

        // Advance cursor monotonically so concurrent callers don't double-drain.
        let prev = self.last_tick_sec.fetch_max(now_sec, Ordering::AcqRel);
        if now_sec < prev {
            return Vec::new();
        }

        let span = now_sec.saturating_sub(prev);
        let mut drained = Vec::new();

        if span >= WHEEL_SLOTS as u64 {
            for (idx, slot) in self.slots.iter().enumerate() {
                let mut guard = slot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if !guard.is_empty() {
                    drained.push((idx, std::mem::take(&mut *guard)));
                }
            }
        } else {
            // Drain from `prev` through `now_sec` inclusive so entries placed in
            // the current second are checked for millisecond-exact > 110_000 ms expiry.
            for sec in prev..=now_sec {
                let idx = (sec as usize) % WHEEL_SLOTS;
                let mut guard = self.slots[idx]
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if !guard.is_empty() {
                    drained.push((idx, std::mem::take(&mut *guard)));
                }
            }
        }

        drained
    }
}

/// Concurrent online device registry mapping 9-digit codes, `DeviceId`s, and optional
/// account IDs, paired with an O(1)-amortized 45s heartbeat eviction timing wheel.
pub struct DeviceRegistry {
    devices: DashMap<DeviceId, OnlineDeviceRecord>,
    code_index: DashMap<DeviceCode9, DeviceId>,
    account_index: DashMap<String, HashSet<DeviceId>>,
    wheel: HeartbeatWheel,
}

impl Default for DeviceRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl DeviceRegistry {
    pub fn new() -> Self {
        Self {
            devices: DashMap::new(),
            code_index: DashMap::new(),
            account_index: DashMap::new(),
            wheel: HeartbeatWheel::new(),
        }
    }

    /// Registers or updates a device at an explicit timestamp (ms) for deterministic testing.
    pub fn register_at(
        &self,
        req: DeviceRegistration,
        now_unix_ms: u64,
    ) -> Result<OnlineDeviceRecord, RegistryError> {
        if req.device_name.len() > MAX_DEVICE_NAME_BYTES {
            return Err(RegistryError::InputTooLarge {
                field: "device_name",
                actual: req.device_name.len(),
                max: MAX_DEVICE_NAME_BYTES,
            });
        }
        if let Some(ref acct) = req.account_id {
            if acct.len() > MAX_ACCOUNT_ID_BYTES {
                return Err(RegistryError::InputTooLarge {
                    field: "account_id",
                    actual: acct.len(),
                    max: MAX_ACCOUNT_ID_BYTES,
                });
            }
        }
        if req.candidates.len() > MAX_CANDIDATES_PER_DEVICE {
            return Err(RegistryError::InputTooLarge {
                field: "candidates",
                actual: req.candidates.len(),
                max: MAX_CANDIDATES_PER_DEVICE,
            });
        }

        let device_id = req.identity.device_id;

        if let Some(pref) = req.preferred_code {
            if !pref.is_valid() {
                return Err(RegistryError::InvalidDeviceCode(pref.0));
            }
        }

        // Preserve existing code if already online, or allocate a unique 9-digit code.
        let existing_prev = self.devices.get(&device_id).map(|r| {
            (
                r.device_code9(),
                r.account_id.clone(),
                r.registered_at_unix_ms,
            )
        });

        let code = match (existing_prev.as_ref().map(|x| x.0), req.preferred_code) {
            (Some(existing), None) => existing,
            (Some(existing), Some(pref)) if existing == pref => existing,
            (existing_opt, Some(pref)) => {
                if let Some(allocated) = self.try_claim_code(pref, device_id) {
                    if let Some(old_code) = existing_opt {
                        self.release_code_if_owned(old_code, device_id);
                    }
                    allocated
                } else if let Some(existing) = existing_opt {
                    existing
                } else {
                    self.allocate_random_code(device_id)?
                }
            }
            (None, None) => self.allocate_random_code(device_id)?,
        };

        // Update account index if account changed.
        if let Some((_, old_acc, _)) = &existing_prev {
            if old_acc != &req.account_id {
                if let Some(old_account_id) = old_acc {
                    self.remove_from_account_index(old_account_id, device_id);
                }
            }
        }
        if let Some(ref account_id) = req.account_id {
            self.account_index
                .entry(account_id.clone())
                .or_default()
                .insert(device_id);
        }

        let hb_sec = now_unix_ms / 1000;
        let wheel_slot = self.wheel.schedule(device_id, hb_sec);
        let registered_at = existing_prev
            .as_ref()
            .map(|x| x.2)
            .unwrap_or(now_unix_ms);

        let record = OnlineDeviceRecord {
            device_id: device_id.0,
            device_code: code.0,
            account_id: req.account_id,
            device_name: req.device_name,
            ed25519_public: req.identity.ed25519_public,
            x25519_public: req.identity.x25519_public,
            nat_type: req.nat_type,
            port_delta: req.port_delta,
            candidates: req.candidates,
            measured_rtt_ms: req.measured_rtt_ms,
            registered_at_unix_ms: registered_at,
            last_heartbeat_unix_ms: now_unix_ms,
            wheel_slot,
        };

        self.devices.insert(device_id, record.clone());
        Ok(record)
    }

    fn try_claim_code(&self, code: DeviceCode9, device_id: DeviceId) -> Option<DeviceCode9> {
        if !code.is_valid() {
            return None;
        }
        match self.code_index.entry(code) {
            dashmap::mapref::entry::Entry::Vacant(v) => {
                v.insert(device_id);
                Some(code)
            }
            dashmap::mapref::entry::Entry::Occupied(o) if *o.get() == device_id => Some(code),
            dashmap::mapref::entry::Entry::Occupied(_) => None,
        }
    }

    fn allocate_random_code(&self, device_id: DeviceId) -> Result<DeviceCode9, RegistryError> {
        for _ in 0..MAX_CODE_ALLOC_ATTEMPTS {
            let candidate = DeviceCode9(OsRng.gen_range(CODE9_MIN..=CODE9_MAX));
            if let Some(claimed) = self.try_claim_code(candidate, device_id) {
                return Ok(claimed);
            }
        }
        Err(RegistryError::CodeExhausted)
    }

    fn release_code_if_owned(&self, code: DeviceCode9, device_id: DeviceId) {
        self.code_index
            .remove_if(&code, |_, owner| *owner == device_id);
    }

    fn remove_from_account_index(&self, account_id: &str, device_id: DeviceId) {
        let mut remove_key = false;
        if let Some(mut entry) = self.account_index.get_mut(account_id) {
            entry.remove(&device_id);
            remove_key = entry.is_empty();
        }
        if remove_key {
            self.account_index
                .remove_if(account_id, |_, set| set.is_empty());
        }
    }

    /// Refreshes a device's 45s heartbeat using its `DeviceId`.
    pub fn heartbeat_by_id_at(
        &self,
        device_id: &DeviceId,
        update: HeartbeatUpdate,
        now_unix_ms: u64,
    ) -> Result<u64, RegistryError> {
        if let Some(ref candidates) = update.candidates {
            if candidates.len() > MAX_CANDIDATES_PER_DEVICE {
                return Err(RegistryError::InputTooLarge {
                    field: "candidates",
                    actual: candidates.len(),
                    max: MAX_CANDIDATES_PER_DEVICE,
                });
            }
        }
        let mut entry = self
            .devices
            .get_mut(device_id)
            .ok_or(RegistryError::DeviceNotFound)?;
        entry.last_heartbeat_unix_ms = now_unix_ms;
        if let Some(nat) = update.nat_type {
            entry.nat_type = nat;
        }
        if let Some(delta) = update.port_delta {
            entry.port_delta = delta;
        }
        if let Some(candidates) = update.candidates {
            entry.candidates = candidates;
        }
        if let Some(rtt) = update.measured_rtt_ms {
            entry.measured_rtt_ms = rtt;
        }
        let new_slot = self.wheel.schedule(*device_id, now_unix_ms / 1000);
        entry.wheel_slot = new_slot;
        Ok(now_unix_ms)
    }

    /// Zero-allocation fast-path heartbeat refresh by 9-digit code (used by 16-byte binary frames).
    pub fn heartbeat_by_code_at(
        &self,
        code: DeviceCode9,
        now_unix_ms: u64,
    ) -> Result<DeviceId, RegistryError> {
        if !code.is_valid() {
            return Err(RegistryError::InvalidDeviceCode(code.0));
        }
        let device_id = *self
            .code_index
            .get(&code)
            .ok_or(RegistryError::DeviceNotFound)?;
        self.heartbeat_by_id_at(&device_id, HeartbeatUpdate::default(), now_unix_ms)?;
        Ok(device_id)
    }

    pub fn lookup_by_code(&self, code: DeviceCode9) -> Option<OnlineDeviceRecord> {
        if !code.is_valid() {
            return None;
        }
        let device_id = *self.code_index.get(&code)?;
        self.devices.get(&device_id).map(|r| r.clone())
    }

    pub fn lookup_by_id(&self, device_id: &DeviceId) -> Option<OnlineDeviceRecord> {
        self.devices.get(device_id).map(|r| r.clone())
    }

    pub fn list_by_account(&self, account_id: &str) -> Vec<OnlineDeviceRecord> {
        let ids: Vec<DeviceId> = match self.account_index.get(account_id) {
            Some(set) => set.iter().copied().collect(),
            None => return Vec::new(),
        };
        ids.into_iter()
            .filter_map(|id| self.devices.get(&id).map(|r| r.clone()))
            .collect()
    }

    pub fn remove(&self, device_id: &DeviceId) -> Option<OnlineDeviceRecord> {
        let (_, rec) = self.devices.remove(device_id)?;
        self.release_code_if_owned(rec.device_code9(), *device_id);
        if let Some(ref account_id) = rec.account_id {
            self.remove_from_account_index(account_id, *device_id);
        }
        Some(rec)
    }

    /// Evicts all devices whose silence duration strictly exceeds 110s (`STALE_TIMEOUT_MS`),
    /// accommodating 45s heartbeat intervals plus ±2s power-saving timer leeway.
    pub fn evict_stale(&self, now_unix_ms: u64) -> Vec<DeviceId> {
        let now_sec = now_unix_ms / 1000;
        let due_buckets = self.wheel.drain_due_slots(now_sec);
        let mut evicted = Vec::new();

        for (slot_idx, candidates) in due_buckets {
            for device_id in candidates {
                let decision = match self.devices.get(&device_id) {
                    Some(rec) => {
                        let silence_ms = now_unix_ms.saturating_sub(rec.last_heartbeat_unix_ms);
                        if silence_ms > STALE_TIMEOUT_MS {
                            EvictDecision::Evict
                        } else if rec.wheel_slot == slot_idx {
                            // Still within the exact 110.000s boundary; re-check next second.
                            EvictDecision::Requeue((slot_idx + 1) % WHEEL_SLOTS)
                        } else {
                            // Device refreshed its heartbeat and already moved to a newer slot.
                            EvictDecision::Skip
                        }
                    }
                    None => EvictDecision::Skip,
                };

                match decision {
                    EvictDecision::Evict => {
                        if self.remove(&device_id).is_some() {
                            evicted.push(device_id);
                        }
                    }
                    EvictDecision::Requeue(next_slot) => {
                        if let Some(mut rec) = self.devices.get_mut(&device_id) {
                            if rec.wheel_slot == slot_idx {
                                rec.wheel_slot = next_slot;
                                self.wheel.enqueue_slot(device_id, next_slot);
                            }
                        }
                    }
                    EvictDecision::Skip => {}
                }
            }
        }

        evicted
    }

    pub fn online_count(&self) -> usize {
        self.devices.len()
    }
}

enum EvictDecision {
    Evict,
    Requeue(usize),
    Skip,
}

/// Outcome of a 6-digit verification code failure attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinFailureOutcome {
    AllowedRetry { remaining_attempts: u8 },
    Locked { cooldown_secs: u64 },
}

#[derive(Debug, Clone)]
struct RateLimitEntry {
    tokens: f64,
    last_refill_ms: u64,
    last_activity_ms: u64,
    consecutive_failures: u8,
    lockout_tier: u8,
    locked_until_ms: u64,
}

impl RateLimitEntry {
    fn new(capacity: f64, now_ms: u64) -> Self {
        Self {
            tokens: capacity,
            last_refill_ms: now_ms,
            last_activity_ms: now_ms,
            consecutive_failures: 0,
            lockout_tier: 0,
            locked_until_ms: 0,
        }
    }

    fn refill(&mut self, capacity: f64, refill_per_sec: f64, now_ms: u64) {
        if now_ms > self.last_refill_ms {
            let elapsed_secs = (now_ms - self.last_refill_ms) as f64 / 1000.0;
            self.tokens = (self.tokens + elapsed_secs * refill_per_sec).min(capacity);
            self.last_refill_ms = now_ms;
        }
        if now_ms > self.last_activity_ms {
            self.last_activity_ms = now_ms;
        }
    }

    fn remaining_lock_secs(&self, now_ms: u64) -> Option<u64> {
        if now_ms < self.locked_until_ms {
            let rem_ms = self.locked_until_ms - now_ms;
            Some(rem_ms.div_ceil(1000))
        } else {
            None
        }
    }
}

/// Token-bucket + per-source-IP / device-fingerprint brute-force limiter.
///
/// Every 3 consecutive 6-digit verification code failures trigger exponential
/// backoff lockouts: `10s -> 60s -> 300s`. Enforces idle TTL eviction and a hard
/// upper capacity bound to prevent memory exhaustion under untrusted traffic.
pub struct AuthRateLimiter {
    entries: DashMap<String, RateLimitEntry>,
    bucket_capacity: f64,
    refill_per_sec: f64,
    idle_ttl_ms: u64,
    max_entries: usize,
}

impl Default for AuthRateLimiter {
    fn default() -> Self {
        Self::new(10.0, 2.0)
    }
}

impl AuthRateLimiter {
    pub fn new(bucket_capacity: f64, refill_per_sec: f64) -> Self {
        Self::with_limits(
            bucket_capacity,
            refill_per_sec,
            RATE_LIMIT_IDLE_TTL_MS,
            RATE_LIMIT_MAX_ENTRIES,
        )
    }

    pub fn with_limits(
        bucket_capacity: f64,
        refill_per_sec: f64,
        idle_ttl_ms: u64,
        max_entries: usize,
    ) -> Self {
        Self {
            entries: DashMap::new(),
            bucket_capacity: bucket_capacity.max(1.0),
            refill_per_sec: refill_per_sec.max(0.1),
            idle_ttl_ms: idle_ttl_ms.max(1_000),
            max_entries: max_entries.max(2),
        }
    }

    fn ip_key(ip: IpAddr) -> String {
        format!("ip:{ip}")
    }

    fn fp_key(fingerprint: &str) -> String {
        format!("fp:{fingerprint}")
    }

    fn ensure_capacity_for_insert(&self, key: &str, now_ms: u64) {
        if self.entries.contains_key(key) || self.entries.len() < self.max_entries {
            return;
        }
        self.evict_stale(now_ms);
        if self.entries.len() >= self.max_entries {
            self.evict_oldest_to_cap(self.max_entries.saturating_sub(1), now_ms);
        }
    }

    /// Evicts idle unlocked rate-limit entries older than `idle_ttl_ms` and enforces
    /// the hard `max_entries` cap so untrusted IP/fingerprint floods cannot grow memory unboundedly.
    pub fn evict_stale(&self, now_ms: u64) -> usize {
        let mut removed = 0usize;
        self.entries.retain(|_, entry| {
            let is_locked = entry.locked_until_ms > now_ms;
            let is_recent = now_ms.saturating_sub(entry.last_activity_ms) <= self.idle_ttl_ms;
            let keep = is_locked || is_recent;
            if !keep {
                removed += 1;
            }
            keep
        });
        if self.entries.len() > self.max_entries {
            removed += self.evict_oldest_to_cap(self.max_entries, now_ms);
        }
        removed
    }

    fn evict_oldest_to_cap(&self, target_len: usize, now_ms: u64) -> usize {
        let current_len = self.entries.len();
        if current_len <= target_len {
            return 0;
        }
        let need_evict = current_len - target_len;
        let mut candidates: Vec<(bool, u64, String)> = self
            .entries
            .iter()
            .map(|r| {
                let is_locked = r.value().locked_until_ms > now_ms;
                // Unlocked entries (false) sort before locked entries (true), then oldest first.
                (is_locked, r.value().last_activity_ms, r.key().clone())
            })
            .collect();
        candidates.sort_by_key(|(locked, ts, _)| (*locked, *ts));

        let mut removed = 0usize;
        for (_, _, key) in candidates.into_iter().take(need_evict) {
            if self.entries.remove(&key).is_some() {
                removed += 1;
            }
        }
        removed
    }

    #[allow(dead_code)]
    pub fn tracked_entries(&self) -> usize {
        self.entries.len()
    }

    /// Checks lockout state and consumes 1 token from both the IP and fingerprint buckets.
    pub fn check_allowed(
        &self,
        source_ip: IpAddr,
        device_fingerprint: &str,
        now_ms: u64,
    ) -> Result<(), CryptoError> {
        let keys = [Self::ip_key(source_ip), Self::fp_key(device_fingerprint)];

        // First verify neither key is currently locked out.
        for key in &keys {
            if let Some(entry) = self.entries.get(key) {
                if let Some(cooldown_secs) = entry.remaining_lock_secs(now_ms) {
                    return Err(CryptoError::RateLimited { cooldown_secs });
                }
            }
        }

        // Next check token bucket capacity on both keys before deducting.
        for key in &keys {
            self.ensure_capacity_for_insert(key, now_ms);
            let mut entry = self
                .entries
                .entry(key.clone())
                .or_insert_with(|| RateLimitEntry::new(self.bucket_capacity, now_ms));
            entry.refill(self.bucket_capacity, self.refill_per_sec, now_ms);
            if entry.tokens < 1.0 {
                let needed = 1.0 - entry.tokens;
                let wait_secs = (needed / self.refill_per_sec).ceil().max(1.0) as u64;
                return Err(CryptoError::RateLimited {
                    cooldown_secs: wait_secs,
                });
            }
        }

        for key in &keys {
            if let Some(mut entry) = self.entries.get_mut(key) {
                entry.tokens = (entry.tokens - 1.0).max(0.0);
                entry.last_activity_ms = now_ms;
            }
        }

        Ok(())
    }

    /// Records a failed 6-digit verification code attempt for both source IP and device fingerprint.
    pub fn record_pin_failure(
        &self,
        source_ip: IpAddr,
        device_fingerprint: &str,
        now_ms: u64,
    ) -> PinFailureOutcome {
        let ip_outcome = self.record_failure_for_key(&Self::ip_key(source_ip), now_ms);
        let fp_outcome = self.record_failure_for_key(&Self::fp_key(device_fingerprint), now_ms);

        match (ip_outcome, fp_outcome) {
            (
                PinFailureOutcome::Locked { cooldown_secs: a },
                PinFailureOutcome::Locked { cooldown_secs: b },
            ) => PinFailureOutcome::Locked {
                cooldown_secs: a.max(b),
            },
            (PinFailureOutcome::Locked { cooldown_secs }, _)
            | (_, PinFailureOutcome::Locked { cooldown_secs }) => {
                PinFailureOutcome::Locked { cooldown_secs }
            }
            (
                PinFailureOutcome::AllowedRetry {
                    remaining_attempts: a,
                },
                PinFailureOutcome::AllowedRetry {
                    remaining_attempts: b,
                },
            ) => PinFailureOutcome::AllowedRetry {
                remaining_attempts: a.min(b),
            },
        }
    }

    fn record_failure_for_key(&self, key: &str, now_ms: u64) -> PinFailureOutcome {
        self.ensure_capacity_for_insert(key, now_ms);
        let mut entry = self
            .entries
            .entry(key.to_owned())
            .or_insert_with(|| RateLimitEntry::new(self.bucket_capacity, now_ms));
        entry.last_activity_ms = now_ms;

        if let Some(rem) = entry.remaining_lock_secs(now_ms) {
            return PinFailureOutcome::Locked { cooldown_secs: rem };
        }

        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        if entry.consecutive_failures >= MAX_CONSECUTIVE_PIN_FAILURES {
            let tier_idx = (entry.lockout_tier as usize).min(LOCKOUT_LADDER_SECS.len() - 1);
            let cooldown_secs = LOCKOUT_LADDER_SECS[tier_idx];
            entry.locked_until_ms = now_ms.saturating_add(cooldown_secs * 1000);
            entry.lockout_tier = entry.lockout_tier.saturating_add(1);
            entry.consecutive_failures = 0;
            PinFailureOutcome::Locked { cooldown_secs }
        } else {
            PinFailureOutcome::AllowedRetry {
                remaining_attempts: MAX_CONSECUTIVE_PIN_FAILURES - entry.consecutive_failures,
            }
        }
    }

    /// Resets consecutive failures and backoff tier upon verified success from an authorized host.
    pub fn record_pin_success(&self, source_ip: IpAddr, device_fingerprint: &str) {
        for key in [Self::ip_key(source_ip), Self::fp_key(device_fingerprint)] {
            if let Some(mut entry) = self.entries.get_mut(&key) {
                entry.consecutive_failures = 0;
                entry.lockout_tier = 0;
                entry.locked_until_ms = 0;
            }
        }
    }

    /// Returns remaining lockout cooldown in seconds if either IP or fingerprint is locked.
    pub fn remaining_lockout_secs(
        &self,
        source_ip: IpAddr,
        device_fingerprint: &str,
        now_ms: u64,
    ) -> Option<u64> {
        let mut max_rem: Option<u64> = None;
        for key in [Self::ip_key(source_ip), Self::fp_key(device_fingerprint)] {
            if let Some(entry) = self.entries.get(&key) {
                if let Some(rem) = entry.remaining_lock_secs(now_ms) {
                    max_rem = Some(max_rem.map_or(rem, |prev| prev.max(rem)));
                }
            }
        }
        max_rem
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4};

    fn sample_registration(id_byte: u8, account: Option<&str>) -> DeviceRegistration {
        DeviceRegistration {
            identity: DeviceIdentity {
                device_id: DeviceId([id_byte; 16]),
                ed25519_public: [id_byte.wrapping_add(1); 32],
                x25519_public: [id_byte.wrapping_add(2); 32],
            },
            account_id: account.map(ToOwned::to_owned),
            device_name: format!("Host-{id_byte}"),
            nat_type: NatType::PortRestrictedCone,
            port_delta: Some(2),
            candidates: vec![EndpointCandidate {
                addr: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, id_byte), 47990)),
                kind: CandidateKind::Lan,
                priority: 100,
            }],
            measured_rtt_ms: 14,
            preferred_code: None,
        }
    }

    #[test]
    fn allocates_valid_9_digit_codes_and_supports_account_lookup() {
        let registry = DeviceRegistry::new();
        let t0 = 1_700_000_000_000u64;

        let r1 = registry
            .register_at(sample_registration(1, Some("acct-alpha")), t0)
            .expect("register r1");
        let r2 = registry
            .register_at(sample_registration(2, Some("acct-alpha")), t0)
            .expect("register r2");

        assert!(r1.device_code9().is_valid());
        assert!(r2.device_code9().is_valid());
        assert_ne!(r1.device_code, r2.device_code);

        let looked_up = registry
            .lookup_by_code(r1.device_code9())
            .expect("lookup by 9-digit code");
        assert_eq!(looked_up.device_id, [1u8; 16]);
        assert_eq!(looked_up.nat_type, NatType::PortRestrictedCone);
        assert_eq!(looked_up.port_delta, Some(2));

        let acct_devices = registry.list_by_account("acct-alpha");
        assert_eq!(acct_devices.len(), 2);
    }

    #[test]
    fn heartbeat_45s_refresh_keeps_alive_and_evicts_over_110s_silence() {
        let registry = DeviceRegistry::new();
        let t0 = 1_700_000_000_000u64;

        let active = registry
            .register_at(sample_registration(10, None), t0)
            .expect("register active");
        let silent = registry
            .register_at(sample_registration(11, None), t0)
            .expect("register silent");

        // Active device sends 45s heartbeats with +2s power-saving leeway.
        registry
            .heartbeat_by_code_at(active.device_code9(), t0 + 47_000)
            .expect("first heartbeat");
        registry
            .heartbeat_by_code_at(active.device_code9(), t0 + 94_000)
            .expect("second heartbeat");

        // At +110.000s exact boundary, neither device exceeds 110s silence.
        assert!(registry.evict_stale(t0 + 110_000).is_empty());
        assert_eq!(registry.online_count(), 2);

        // At +111.000s, silent device has been silent 111s (>110s) and must be evicted,
        // while active device was refreshed at +94s (only 17s silent) and remains online.
        let evicted = registry.evict_stale(t0 + 111_000);
        assert_eq!(evicted, vec![silent.device_id()]);
        assert!(registry.lookup_by_code(silent.device_code9()).is_none());
        assert!(registry.lookup_by_code(active.device_code9()).is_some());
        assert_eq!(registry.online_count(), 1);

        // Full wheel wrap (> 128s jump): remaining device also evicted once > 110s silent.
        let evicted_wrap = registry.evict_stale(t0 + 350_000);
        assert_eq!(evicted_wrap, vec![active.device_id()]);
        assert_eq!(registry.online_count(), 0);
    }

    #[test]
    fn auth_rate_limiter_enforces_3_failure_exponential_backoff_10_60_300() {
        let limiter = AuthRateLimiter::new(100.0, 100.0);
        let ip = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7));
        let fp = "device-fp-abc";
        let mut now = 1_000_000u64;

        // Round 1: 3 consecutive failures -> 10s lock.
        assert_eq!(
            limiter.record_pin_failure(ip, fp, now),
            PinFailureOutcome::AllowedRetry {
                remaining_attempts: 2
            }
        );
        assert_eq!(
            limiter.record_pin_failure(ip, fp, now),
            PinFailureOutcome::AllowedRetry {
                remaining_attempts: 1
            }
        );
        assert_eq!(
            limiter.record_pin_failure(ip, fp, now),
            PinFailureOutcome::Locked { cooldown_secs: 10 }
        );
        assert!(matches!(
            limiter.check_allowed(ip, fp, now + 5_000),
            Err(CryptoError::RateLimited { cooldown_secs: 5 })
        ));

        // Round 2: after 10s expires, 3 more consecutive failures -> 60s lock.
        now += 10_000;
        assert!(limiter.check_allowed(ip, fp, now).is_ok());
        assert_eq!(
            limiter.record_pin_failure(ip, fp, now),
            PinFailureOutcome::AllowedRetry {
                remaining_attempts: 2
            }
        );
        assert_eq!(
            limiter.record_pin_failure(ip, fp, now),
            PinFailureOutcome::AllowedRetry {
                remaining_attempts: 1
            }
        );
        assert_eq!(
            limiter.record_pin_failure(ip, fp, now),
            PinFailureOutcome::Locked { cooldown_secs: 60 }
        );
        assert_eq!(limiter.remaining_lockout_secs(ip, fp, now + 10_000), Some(50));

        // Round 3: after 60s expires, 3 more consecutive failures -> 300s lock.
        now += 60_000;
        assert!(limiter.check_allowed(ip, fp, now).is_ok());
        limiter.record_pin_failure(ip, fp, now);
        limiter.record_pin_failure(ip, fp, now);
        assert_eq!(
            limiter.record_pin_failure(ip, fp, now),
            PinFailureOutcome::Locked { cooldown_secs: 300 }
        );

        // Round 4: capped at 300s.
        now += 300_000;
        limiter.record_pin_failure(ip, fp, now);
        limiter.record_pin_failure(ip, fp, now);
        assert_eq!(
            limiter.record_pin_failure(ip, fp, now),
            PinFailureOutcome::Locked { cooldown_secs: 300 }
        );

        // Success resets the ladder back to initial state.
        now += 300_000;
        limiter.record_pin_success(ip, fp);
        limiter.record_pin_failure(ip, fp, now);
        limiter.record_pin_failure(ip, fp, now);
        assert_eq!(
            limiter.record_pin_failure(ip, fp, now),
            PinFailureOutcome::Locked { cooldown_secs: 10 }
        );
    }

    #[test]
    fn auth_rate_limiter_token_bucket_throttles_burst() {
        let limiter = AuthRateLimiter::new(2.0, 1.0);
        let ip = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 9));
        let fp = "burst-fp";
        let now = 50_000u64;

        assert!(limiter.check_allowed(ip, fp, now).is_ok());
        assert!(limiter.check_allowed(ip, fp, now).is_ok());
        assert!(matches!(
            limiter.check_allowed(ip, fp, now),
            Err(CryptoError::RateLimited { cooldown_secs: 1 })
        ));
        // After 1 second refill, 1 token is available again.
        assert!(limiter.check_allowed(ip, fp, now + 1_000).is_ok());
    }

    #[test]
    fn auth_rate_limiter_evicts_stale_entries_and_enforces_hard_cap() {
        let limiter = AuthRateLimiter::with_limits(10.0, 10.0, 5_000, 6);
        let locked_ip = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1));
        let idle_ip = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 2));
        let t0 = 100_000u64;

        // Trigger a 10s lock on locked_ip / locked-fp (longer than 5s idle TTL).
        limiter.record_pin_failure(locked_ip, "locked-fp", t0);
        limiter.record_pin_failure(locked_ip, "locked-fp", t0);
        assert_eq!(
            limiter.record_pin_failure(locked_ip, "locked-fp", t0),
            PinFailureOutcome::Locked { cooldown_secs: 10 }
        );
        // Normal unlocked traffic on idle_ip / idle-fp.
        assert!(limiter.check_allowed(idle_ip, "idle-fp", t0).is_ok());
        assert_eq!(limiter.tracked_entries(), 4);

        // At t0 + 6_000ms (> 5s idle TTL, < 10s lock): idle entries evicted, locked retained!
        let evicted = limiter.evict_stale(t0 + 6_000);
        assert_eq!(evicted, 2);
        assert_eq!(limiter.tracked_entries(), 2);
        assert!(limiter.remaining_lockout_secs(locked_ip, "locked-fp", t0 + 6_000).is_some());

        // Spraying many distinct IPs/fingerprints never exceeds max_entries (6).
        for i in 10u8..40u8 {
            let ip = IpAddr::V4(Ipv4Addr::new(203, 0, 113, i));
            let fp = format!("spray-fp-{i}");
            let _ = limiter.check_allowed(ip, &fp, t0 + 7_000 + u64::from(i));
            assert!(
                limiter.tracked_entries() <= 6,
                "tracked entries {} exceeded hard cap 6",
                limiter.tracked_entries()
            );
        }
    }

    #[test]
    fn registry_rejects_oversized_untrusted_fields() {
        let registry = DeviceRegistry::new();
        let mut bad_name = sample_registration(50, None);
        bad_name.device_name = "x".repeat(MAX_DEVICE_NAME_BYTES + 1);
        assert!(matches!(
            registry.register_at(bad_name, 1_000),
            Err(RegistryError::InputTooLarge {
                field: "device_name",
                ..
            })
        ));

        let mut bad_acct = sample_registration(51, Some(&"a".repeat(MAX_ACCOUNT_ID_BYTES + 1)));
        bad_acct.device_name = "ok".to_owned();
        assert!(matches!(
            registry.register_at(bad_acct, 1_000),
            Err(RegistryError::InputTooLarge {
                field: "account_id",
                ..
            })
        ));

        let mut bad_cands = sample_registration(52, None);
        bad_cands.candidates = (0..=MAX_CANDIDATES_PER_DEVICE)
            .map(|i| EndpointCandidate {
                addr: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 40000 + i as u16)),
                kind: CandidateKind::Lan,
                priority: 10,
            })
            .collect();
        assert!(matches!(
            registry.register_at(bad_cands, 1_000),
            Err(RegistryError::InputTooLarge {
                field: "candidates",
                ..
            })
        ));
    }
}
