use std::collections::VecDeque;
use std::sync::Mutex;

use zb_net::NetworkPathEvent;
use zb_proto::{PACKET_MAX_PAYLOAD_BYTES, PathProfile};

use crate::contract::{EgressPriority, WAN_MIN_TRANSFER_BPS, WAN_TRANSFER_BANDWIDTH_CAP_RATIO};

/// Minimum keepalive transfer rate on LAN when backing off under congestion (256 KB/s).
pub const LAN_MIN_TRANSFER_BPS: u64 = 256 * 1024;
/// Maximum single token-bucket burst on WAN P2P (2 MTU packets) to prevent video queuing jitter.
pub const WAN_MAX_BURST_BYTES: u64 = (PACKET_MAX_PAYLOAD_BYTES * 2) as u64;
/// Maximum token-bucket burst on LAN (64 KB) for high-throughput local transfers.
pub const LAN_MAX_BURST_BYTES: u64 = 65_536;
/// Default pause window on WAN when ΔRTT >= 5 ms or IDR/migration contention occurs (150 ms).
pub const WAN_CONTENTION_PAUSE_US: u64 = 150_000;

const DEFAULT_QUEUE_CAPACITY: usize = 256;
const LAN_DELTA_RTT_RAMP_US: u64 = 800;
const LAN_DELTA_RTT_BACKOFF_US: u64 = 1_500;
const WAN_DELTA_RTT_PAUSE_US: u64 = 5_000;

/// A packet tracked inside the 4-level strict-priority egress scheduler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledPacket<T> {
    pub priority: EgressPriority,
    pub wire_bytes: usize,
    pub enqueue_us: u64,
    pub payload: T,
}

/// Snapshot of the computed bulk-transfer bandwidth allocation policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BandwidthBudget {
    pub profile: PathProfile,
    pub est_bw_bps: u64,
    pub media_bw_bps: u64,
    pub bulk_cap_bps: u64,
    pub max_burst_bytes: u64,
    pub paused: bool,
}

/// Computes the raw bulk-transfer bandwidth cap (bytes/sec) for a given `PathProfile`.
///
/// - `PathProfile::WanP2p`: strictly caps bulk traffic to `30%` (`WAN_TRANSFER_BANDWIDTH_CAP_RATIO`)
///   of remaining non-media bandwidth `(est_bw_bps - media_bw_bps)`, floored at
///   `WAN_MIN_TRANSFER_BPS` (`64 KB/s`) unless `est_bw_bps` itself is smaller.
/// - `PathProfile::Lan`: utilizes remaining non-media bandwidth `(est_bw_bps - media_bw_bps)`,
///   scaled by `lan_cwnd_scale` and floored at `LAN_MIN_TRANSFER_BPS` (`256 KB/s`) unless
///   `est_bw_bps` itself is smaller.
pub fn compute_bulk_cap_bps(
    profile: PathProfile,
    est_bw_bps: u64,
    media_bw_bps: u64,
    lan_cwnd_scale: f64,
) -> u64 {
    if est_bw_bps == 0 {
        return 0;
    }

    let spare = est_bw_bps.saturating_sub(media_bw_bps);
    match profile {
        PathProfile::WanP2p { .. } => {
            let ratio = f64::from(WAN_TRANSFER_BANDWIDTH_CAP_RATIO);
            let thirty_pct_spare = ((spare as f64) * ratio).floor() as u64;
            let floor = WAN_MIN_TRANSFER_BPS.min(est_bw_bps);
            thirty_pct_spare.max(floor).min(est_bw_bps)
        }
        PathProfile::Lan { .. } => {
            let clamped_scale = if lan_cwnd_scale.is_finite() {
                lan_cwnd_scale.clamp(0.05, 1.0)
            } else {
                0.05
            };
            let scaled_spare = ((spare as f64) * clamped_scale).floor() as u64;
            let floor = LAN_MIN_TRANSFER_BPS.min(est_bw_bps);
            scaled_spare.max(floor).min(est_bw_bps)
        }
    }
}

/// Smooth token-bucket rate limiter for `P3BulkTransfer` traffic.
///
/// Uses integer microsecond accumulation (`bytes * 1_000_000`) to avoid floating-point drift
/// and enforces a tight burst cap on WAN so bulk transfer never bursts across video frames.
#[derive(Debug, Clone)]
pub struct BulkTokenBucket {
    profile: PathProfile,
    est_bw_bps: u64,
    media_bw_bps: u64,
    lan_cwnd_scale: f64,
    rate_bps: u64,
    max_burst_bytes: u64,
    /// Available tokens scaled by 1_000_000 (sub-byte microsecond precision).
    tokens_scaled: u128,
    /// Remaining token debt (scaled by 1_000_000) when a single payload exceeded `max_burst_bytes`.
    debt_scaled: u128,
    last_refill_us: u64,
    pause_until_us: u64,
    manual_paused: bool,
}

impl BulkTokenBucket {
    pub fn new(profile: PathProfile, est_bw_bps: u64, media_bw_bps: u64, now_us: u64) -> Self {
        let rate_bps = compute_bulk_cap_bps(profile, est_bw_bps, media_bw_bps, 1.0);
        let max_burst_bytes = Self::burst_for_profile(profile, rate_bps);
        Self {
            profile,
            est_bw_bps,
            media_bw_bps,
            lan_cwnd_scale: 1.0,
            rate_bps,
            max_burst_bytes,
            // Start with 1 MTU packet worth of credit (capped by max_burst) for clean initial pacing.
            tokens_scaled: u128::from(max_burst_bytes.min(PACKET_MAX_PAYLOAD_BYTES as u64))
                * 1_000_000,
            debt_scaled: 0,
            last_refill_us: now_us,
            pause_until_us: 0,
            manual_paused: false,
        }
    }

    fn burst_for_profile(profile: PathProfile, rate_bps: u64) -> u64 {
        if rate_bps == 0 {
            return 0;
        }
        match profile {
            PathProfile::WanP2p { .. } => WAN_MAX_BURST_BYTES,
            PathProfile::Lan { .. } => LAN_MAX_BURST_BYTES,
        }
    }

    /// Updates path profile and bandwidth estimates, recalculating the bulk transfer ceiling.
    pub fn update_path_profile(
        &mut self,
        profile: PathProfile,
        est_bw_bps: u64,
        media_bw_bps: u64,
        now_us: u64,
    ) {
        self.refill(now_us);
        let switched_to_lan = matches!(profile, PathProfile::Lan { .. })
            && !matches!(self.profile, PathProfile::Lan { .. });
        if switched_to_lan {
            self.lan_cwnd_scale = 1.0;
        }
        self.profile = profile;
        self.est_bw_bps = est_bw_bps;
        self.media_bw_bps = media_bw_bps;
        self.recompute_cap();
    }

    /// Applies RTT queuing gradient and video packet-loss feedback for dynamic backoff/ramp-up.
    pub fn on_rtt_sample(
        &mut self,
        delta_rtt_us: u64,
        video_loss: bool,
        media_queue_empty: bool,
        now_us: u64,
    ) {
        self.refill(now_us);
        match self.profile {
            PathProfile::Lan { .. } => {
                if delta_rtt_us >= LAN_DELTA_RTT_BACKOFF_US || video_loss {
                    self.lan_cwnd_scale = (self.lan_cwnd_scale * 0.5).max(0.05);
                    self.recompute_cap();
                } else if delta_rtt_us < LAN_DELTA_RTT_RAMP_US && media_queue_empty {
                    self.lan_cwnd_scale = (self.lan_cwnd_scale + 0.05).min(1.0);
                    self.recompute_cap();
                }
            }
            PathProfile::WanP2p { .. } => {
                if delta_rtt_us >= WAN_DELTA_RTT_PAUSE_US || video_loss {
                    self.pause_until_us = self
                        .pause_until_us
                        .max(now_us.saturating_add(WAN_CONTENTION_PAUSE_US));
                }
            }
        }
    }

    /// Temporarily pauses `P3BulkTransfer` until `until_us` (e.g. during IDR recovery or 0-RTT migration).
    pub fn pause_until(&mut self, until_us: u64) {
        self.pause_until_us = self.pause_until_us.max(until_us);
    }

    /// Explicitly pauses or resumes `P3BulkTransfer`.
    pub fn set_manual_paused(&mut self, paused: bool) {
        self.manual_paused = paused;
    }

    pub fn is_paused(&self, now_us: u64) -> bool {
        self.manual_paused || now_us < self.pause_until_us
    }

    pub fn budget(&self, now_us: u64) -> BandwidthBudget {
        let paused = self.is_paused(now_us);
        BandwidthBudget {
            profile: self.profile,
            est_bw_bps: self.est_bw_bps,
            media_bw_bps: self.media_bw_bps,
            bulk_cap_bps: if paused { 0 } else { self.rate_bps },
            max_burst_bytes: self.max_burst_bytes,
            paused,
        }
    }

    pub fn current_cap_bps(&self) -> u64 {
        if self.manual_paused {
            0
        } else {
            self.rate_bps
        }
    }

    fn recompute_cap(&mut self) {
        self.rate_bps = compute_bulk_cap_bps(
            self.profile,
            self.est_bw_bps,
            self.media_bw_bps,
            self.lan_cwnd_scale,
        );
        self.max_burst_bytes = Self::burst_for_profile(self.profile, self.rate_bps);
        let max_scaled = u128::from(self.max_burst_bytes) * 1_000_000;
        if self.tokens_scaled > max_scaled {
            self.tokens_scaled = max_scaled;
        }
    }

    fn refill(&mut self, now_us: u64) {
        if now_us <= self.last_refill_us {
            return;
        }
        let elapsed_us = now_us - self.last_refill_us;
        self.last_refill_us = now_us;

        if self.rate_bps == 0 {
            return;
        }

        let mut added = u128::from(elapsed_us).saturating_mul(u128::from(self.rate_bps));
        if self.debt_scaled > 0 {
            if added >= self.debt_scaled {
                added -= self.debt_scaled;
                self.debt_scaled = 0;
            } else {
                self.debt_scaled -= added;
                return;
            }
        }

        let max_scaled = u128::from(self.max_burst_bytes) * 1_000_000;
        self.tokens_scaled = self.tokens_scaled.saturating_add(added).min(max_scaled);
    }

    /// Attempts to consume `bytes` of bulk transfer credit at `now_us`.
    /// Returns `Ok(())` if permitted now, or `Err(wait_us)` indicating how many microseconds
    /// until the bucket can permit this transmission.
    pub fn try_consume(&mut self, bytes: usize, now_us: u64) -> Result<(), u64> {
        self.refill(now_us);

        if self.manual_paused || self.rate_bps == 0 {
            return Err(u64::MAX);
        }
        if now_us < self.pause_until_us {
            return Err(self.pause_until_us - now_us);
        }

        let needed = u128::from(bytes as u64) * 1_000_000;
        let max_scaled = u128::from(self.max_burst_bytes) * 1_000_000;

        if self.debt_scaled > 0 {
            let wait = self.debt_scaled.div_ceil(u128::from(self.rate_bps));
            return Err(u64::try_from(wait).unwrap_or(u64::MAX));
        }

        if needed <= max_scaled {
            if self.tokens_scaled >= needed {
                self.tokens_scaled -= needed;
                Ok(())
            } else {
                let deficit = needed - self.tokens_scaled;
                let wait = deficit.div_ceil(u128::from(self.rate_bps));
                Err(u64::try_from(wait).unwrap_or(u64::MAX))
            }
        } else {
            // Payload exceeds max burst (e.g. a full 64 KB chunk): require full bucket credit
            // to start, then carry the remainder as debt so long-term rate matches `rate_bps`.
            if self.tokens_scaled >= max_scaled {
                let remainder = needed - self.tokens_scaled;
                self.tokens_scaled = 0;
                self.debt_scaled = remainder;
                Ok(())
            } else {
                let deficit = max_scaled - self.tokens_scaled;
                let wait = deficit.div_ceil(u128::from(self.rate_bps));
                Err(u64::try_from(wait).unwrap_or(u64::MAX))
            }
        }
    }
}

/// 4-level strict-priority egress scheduler (`P0 > P1 > P2 > P3`).
///
/// Guarantees that `P3BulkTransfer` never preempts or blocks `P0RealtimeInput`,
/// `P1RealtimeMedia`, or `P2ControlAndClipboardOffer`, and paces `P3BulkTransfer`
/// according to the active `PathProfile` budget.
#[derive(Debug)]
pub struct EgressScheduler<T> {
    p0_input: VecDeque<ScheduledPacket<T>>,
    p1_media: VecDeque<ScheduledPacket<T>>,
    p2_control: VecDeque<ScheduledPacket<T>>,
    p3_bulk: VecDeque<ScheduledPacket<T>>,
    bulk_limiter: BulkTokenBucket,
}

impl<T> EgressScheduler<T> {
    pub fn new(profile: PathProfile, est_bw_bps: u64, media_bw_bps: u64, now_us: u64) -> Self {
        Self {
            p0_input: VecDeque::with_capacity(DEFAULT_QUEUE_CAPACITY),
            p1_media: VecDeque::with_capacity(DEFAULT_QUEUE_CAPACITY),
            p2_control: VecDeque::with_capacity(DEFAULT_QUEUE_CAPACITY),
            p3_bulk: VecDeque::with_capacity(DEFAULT_QUEUE_CAPACITY),
            bulk_limiter: BulkTokenBucket::new(profile, est_bw_bps, media_bw_bps, now_us),
        }
    }

    /// Enqueues a packet into its strict priority lane.
    pub fn enqueue(&mut self, priority: EgressPriority, wire_bytes: usize, now_us: u64, payload: T) {
        let packet = ScheduledPacket {
            priority,
            wire_bytes,
            enqueue_us: now_us,
            payload,
        };
        match priority {
            EgressPriority::P0RealtimeInput => self.p0_input.push_back(packet),
            EgressPriority::P1RealtimeMedia => self.p1_media.push_back(packet),
            EgressPriority::P2ControlAndClipboardOffer => self.p2_control.push_back(packet),
            EgressPriority::P3BulkTransfer => self.p3_bulk.push_back(packet),
        }
    }

    /// Dequeues the highest-priority ready packet at timestamp `now_us`.
    ///
    /// - `P0`, `P1`, and `P2` always bypass bulk rate limiting and strictly preempt `P3`.
    /// - `P3` is dequeued only when `P0..P2` are empty and the `BulkTokenBucket` has credit.
    pub fn dequeue_at(&mut self, now_us: u64) -> Option<ScheduledPacket<T>> {
        if let Some(pkt) = self.p0_input.pop_front() {
            return Some(pkt);
        }
        if let Some(pkt) = self.p1_media.pop_front() {
            return Some(pkt);
        }
        if let Some(pkt) = self.p2_control.pop_front() {
            return Some(pkt);
        }

        let front_bytes = self.p3_bulk.front().map(|pkt| pkt.wire_bytes)?;
        match self.bulk_limiter.try_consume(front_bytes, now_us) {
            Ok(()) => self.p3_bulk.pop_front(),
            Err(_) => None,
        }
    }

    /// Returns the earliest timestamp `>= now_us` when the next queued packet can be sent.
    pub fn next_ready_us(&mut self, now_us: u64) -> Option<u64> {
        if !self.p0_input.is_empty() || !self.p1_media.is_empty() || !self.p2_control.is_empty() {
            return Some(now_us);
        }
        let front_bytes = self.p3_bulk.front().map(|pkt| pkt.wire_bytes)?;
        let mut probe = self.bulk_limiter.clone();
        match probe.try_consume(front_bytes, now_us) {
            Ok(()) => Some(now_us),
            Err(u64::MAX) => None,
            Err(wait_us) => Some(now_us.saturating_add(wait_us)),
        }
    }

    pub fn update_path_profile(
        &mut self,
        profile: PathProfile,
        est_bw_bps: u64,
        media_bw_bps: u64,
        now_us: u64,
    ) {
        self.bulk_limiter
            .update_path_profile(profile, est_bw_bps, media_bw_bps, now_us);
    }

    /// Applies a `zb_net::NetworkPathEvent` transition, updating the active `PathProfile`
    /// and transiently pausing `P3BulkTransfer` during 0-RTT path migration windows.
    pub fn on_network_path_event(
        &mut self,
        event: &NetworkPathEvent,
        est_bw_bps: u64,
        media_bw_bps: u64,
        now_us: u64,
    ) {
        self.bulk_limiter
            .update_path_profile(event.active_profile, est_bw_bps, media_bw_bps, now_us);
        if event.is_zero_rtt_migration {
            self.bulk_limiter
                .pause_until(now_us.saturating_add(WAN_CONTENTION_PAUSE_US));
        }
    }

    pub fn on_rtt_sample(&mut self, delta_rtt_us: u64, video_loss: bool, now_us: u64) {
        let media_empty = self.p1_media.is_empty();
        self.bulk_limiter
            .on_rtt_sample(delta_rtt_us, video_loss, media_empty, now_us);
    }

    pub fn pause_bulk_until(&mut self, until_us: u64) {
        self.bulk_limiter.pause_until(until_us);
    }

    pub fn set_bulk_paused(&mut self, paused: bool) {
        self.bulk_limiter.set_manual_paused(paused);
    }

    pub fn bulk_budget(&self, now_us: u64) -> BandwidthBudget {
        self.bulk_limiter.budget(now_us)
    }

    pub fn queue_len(&self, priority: EgressPriority) -> usize {
        match priority {
            EgressPriority::P0RealtimeInput => self.p0_input.len(),
            EgressPriority::P1RealtimeMedia => self.p1_media.len(),
            EgressPriority::P2ControlAndClipboardOffer => self.p2_control.len(),
            EgressPriority::P3BulkTransfer => self.p3_bulk.len(),
        }
    }

    pub fn total_queued(&self) -> usize {
        self.p0_input.len() + self.p1_media.len() + self.p2_control.len() + self.p3_bulk.len()
    }
}

/// Thread-safe rate controller shared by `FileTransferEngine` (`&self` methods).
#[derive(Debug)]
pub struct SharedBulkRateController {
    inner: Mutex<BulkTokenBucket>,
}

impl SharedBulkRateController {
    pub fn new(profile: PathProfile, est_bw_bps: u64, media_bw_bps: u64, now_us: u64) -> Self {
        Self {
            inner: Mutex::new(BulkTokenBucket::new(
                profile,
                est_bw_bps,
                media_bw_bps,
                now_us,
            )),
        }
    }

    fn lock_bucket(&self) -> std::sync::MutexGuard<'_, BulkTokenBucket> {
        match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    pub fn update_path_profile(
        &self,
        profile: PathProfile,
        est_bw_bps: u64,
        media_bw_bps: u64,
        now_us: u64,
    ) {
        self.lock_bucket()
            .update_path_profile(profile, est_bw_bps, media_bw_bps, now_us);
    }

    pub fn on_rtt_sample(
        &self,
        delta_rtt_us: u64,
        video_loss: bool,
        media_queue_empty: bool,
        now_us: u64,
    ) {
        self.lock_bucket()
            .on_rtt_sample(delta_rtt_us, video_loss, media_queue_empty, now_us);
    }

    pub fn pause_until(&self, until_us: u64) {
        self.lock_bucket().pause_until(until_us);
    }

    pub fn set_manual_paused(&self, paused: bool) {
        self.lock_bucket().set_manual_paused(paused);
    }

    pub fn try_consume(&self, bytes: usize, now_us: u64) -> Result<(), u64> {
        self.lock_bucket().try_consume(bytes, now_us)
    }

    pub fn budget(&self, now_us: u64) -> BandwidthBudget {
        self.lock_bucket().budget(now_us)
    }
}
