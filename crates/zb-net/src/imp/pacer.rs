use std::time::{Duration, Instant};

use zb_proto::ChannelId;

use crate::contract::PacketPacer;

/// Minimum inter-packet pacing spacing in microseconds per §5.2 (`8 us`).
pub const DEFAULT_MIN_PACE_INTERVAL_US: u64 = 8;
/// Tighter inter-packet pacing floor (`4 us`) for ultra-high-refresh streams (`4K@144` / `1080p@240`)
/// so large multi-slice frames finish well inside `35% * T_frame` (`4166 us` / `6944 us`).
pub const HIGH_REFRESH_MIN_PACE_INTERVAL_US: u64 = 4;
/// Default pacing gain numerator (`125 / 100 = 1.25x` estimated bottleneck bandwidth).
pub const DEFAULT_PACING_GAIN_NUM: u64 = 125;
/// Default pacing gain denominator.
pub const DEFAULT_PACING_GAIN_DEN: u64 = 100;
/// Maximum fraction of a frame interval spent pacing a single frame (`35%` per §5.2).
pub const FRAME_PACE_BUDGET_PCT: u64 = 35;
/// Threshold below which microsecond pacing uses `spin_loop()` instead of OS sleep (`250 us` per §5.2).
pub const PACER_SPIN_THRESHOLD_US: u64 = 250;
/// Minimum clamped bandwidth floor (100 kbps) to prevent division by zero.
pub const MIN_ESTIMATED_BPS: u64 = 100_000;

/// Microsecond leaky-bucket / frame-aware packet pacer implementing [`PacketPacer`].
///
/// Smooths bursty I-frame / 4K slices across microsecond intervals to prevent shallow Wi-Fi/router
/// queue tail-drops, while allowing zero-queue immediate bypass for urgent `0x03` input packets.
#[derive(Debug, Clone)]
pub struct MicrosecondPacer {
    estimated_bps: u64,
    pacing_gain_num: u64,
    pacing_gain_den: u64,
    min_interval_us: u64,
    frame_interval_us: u64,
    active_frame_packets: u32,
    next_send_us: u64,
    last_scheduled_us: u64,
    paced_packets_total: u64,
    bypassed_urgent_total: u64,
}

impl MicrosecondPacer {
    /// Creates a new pacer initialized with `estimated_bps` (bits per second).
    pub const fn new(estimated_bps: u64) -> Self {
        let clamped_bps = if estimated_bps < MIN_ESTIMATED_BPS {
            MIN_ESTIMATED_BPS
        } else {
            estimated_bps
        };
        Self {
            estimated_bps: clamped_bps,
            pacing_gain_num: DEFAULT_PACING_GAIN_NUM,
            pacing_gain_den: DEFAULT_PACING_GAIN_DEN,
            min_interval_us: DEFAULT_MIN_PACE_INTERVAL_US,
            frame_interval_us: 0,
            active_frame_packets: 0,
            next_send_us: 0,
            last_scheduled_us: 0,
            paced_packets_total: 0,
            bypassed_urgent_total: 0,
        }
    }

    /// Creates a high-refresh pacer tuned for `4K@144Hz` / `1080p@240Hz` bursts (`4 us` floor).
    pub const fn for_high_refresh(estimated_bps: u64) -> Self {
        Self::new(estimated_bps).with_params(
            DEFAULT_PACING_GAIN_NUM,
            DEFAULT_PACING_GAIN_DEN,
            HIGH_REFRESH_MIN_PACE_INTERVAL_US,
        )
    }

    /// Configures a custom pacing gain fraction (`num / den`) and minimum spacing floor.
    pub const fn with_params(
        mut self,
        pacing_gain_num: u64,
        pacing_gain_den: u64,
        min_interval_us: u64,
    ) -> Self {
        self.pacing_gain_num = if pacing_gain_num == 0 {
            1
        } else {
            pacing_gain_num
        };
        self.pacing_gain_den = if pacing_gain_den == 0 {
            1
        } else {
            pacing_gain_den
        };
        self.min_interval_us = min_interval_us;
        self
    }

    /// Arms the optional frame-budget cap `0.35 * T_frame / N` for the current video frame burst.
    #[inline]
    pub fn begin_frame(&mut self, frame_interval_us: u64, total_packets: u32) {
        self.frame_interval_us = frame_interval_us;
        self.active_frame_packets = total_packets;
    }

    /// Clears the active frame-budget cap after the frame's packets have been queued.
    #[inline]
    pub fn end_frame(&mut self) {
        self.frame_interval_us = 0;
        self.active_frame_packets = 0;
    }

    /// Resets pacing schedule state (e.g., on path migration or reconnect).
    #[inline]
    pub fn reset(&mut self) {
        self.next_send_us = 0;
        self.last_scheduled_us = 0;
    }

    /// Computes the target inter-packet spacing (in microseconds) for a packet of `bytes`
    /// according to §5.2:
    /// `max(min_interval_us, min((bytes * 8) / (1.25 * B_est), (0.35 * T_frame) / N))`.
    #[inline]
    pub fn pace_interval_us(&self, bytes: usize) -> u64 {
        if bytes == 0 {
            return 0;
        }
        let bits = (bytes as u128).saturating_mul(8);
        let paced_bps = ((self.estimated_bps as u128)
            .saturating_mul(self.pacing_gain_num as u128))
            / (self.pacing_gain_den as u128).max(1);
        let denom = paced_bps.max(1);
        // Ceiling division in microseconds so bandwidth is never exceeded by rounding down,
        // clamped to `u64::MAX` to eliminate truncation on extreme inputs.
        let bw_interval_us = bits
            .saturating_mul(1_000_000)
            .div_ceil(denom)
            .min(u64::MAX as u128) as u64;

        let bounded = if self.frame_interval_us > 0 && self.active_frame_packets > 0 {
            let frame_cap_us = self
                .frame_interval_us
                .saturating_mul(FRAME_PACE_BUDGET_PCT)
                / (100u64.saturating_mul(self.active_frame_packets as u64).max(1));
            bw_interval_us.min(frame_cap_us)
        } else {
            bw_interval_us
        };

        let effective_min_us = if self.frame_interval_us > 0
            && self.frame_interval_us <= 7_000
            && self.estimated_bps >= 60_000_000
        {
            self.min_interval_us.min(HIGH_REFRESH_MIN_PACE_INTERVAL_US)
        } else {
            self.min_interval_us
        };

        bounded.max(effective_min_us)
    }

    /// Schedules an outgoing packet on `channel` at `now_us`, returning the exact transmission
    /// timestamp (in microseconds).
    ///
    /// - `ChannelId::RealtimeInput` (`0x03`) performs a **zero-queue urgent bypass**: returns
    ///   `now_us` immediately without waiting behind video pacing backlog or mutating video pace.
    /// - Other channels are smoothly paced without heap allocation; the first packet on an idle
    ///   link is dispatched immediately at `now_us`, and subsequent burst packets are spaced by
    ///   [`Self::pace_interval_us`].
    #[inline]
    pub fn schedule_packet(&mut self, channel: ChannelId, bytes: usize, now_us: u64) -> u64 {
        if channel == ChannelId::RealtimeInput {
            self.bypassed_urgent_total = self.bypassed_urgent_total.saturating_add(1);
            return now_us;
        }
        let send_at = self.next_send_us.max(now_us);
        self.on_packet_queued(bytes, now_us);
        send_at
    }

    /// Returns the timestamp scheduled for the most recently queued packet.
    #[inline]
    pub const fn last_scheduled_us(&self) -> u64 {
        self.last_scheduled_us
    }

    /// Returns the currently configured estimated bandwidth in bits per second.
    #[inline]
    pub const fn estimated_bps(&self) -> u64 {
        self.estimated_bps
    }

    /// Returns the total count of paced packets queued.
    #[inline]
    pub const fn paced_packets_total(&self) -> u64 {
        self.paced_packets_total
    }

    /// Returns the total count of urgent `0x03` packets that bypassed the pacing queue.
    #[inline]
    pub const fn bypassed_urgent_total(&self) -> u64 {
        self.bypassed_urgent_total
    }

    /// Hybrid microsecond wait primitive per §5.2: yields/sleeps while remaining > 250 us,
    /// then uses `core::hint::spin_loop()` for the final <= 250 us to hit sub-millisecond timing
    /// without suffering coarse OS timer ticks.
    pub fn wait_until_instant(target: Instant) {
        let spin_margin = Duration::from_micros(PACER_SPIN_THRESHOLD_US);
        loop {
            let now = Instant::now();
            if now >= target {
                return;
            }
            let remaining = target.saturating_duration_since(now);
            if remaining > spin_margin {
                std::thread::sleep(remaining - spin_margin);
            } else {
                while Instant::now() < target {
                    core::hint::spin_loop();
                }
                return;
            }
        }
    }
}

impl Default for MicrosecondPacer {
    fn default() -> Self {
        Self::new(50_000_000)
    }
}

impl PacketPacer for MicrosecondPacer {
    #[inline]
    fn on_packet_queued(&mut self, bytes: usize, now_us: u64) {
        let interval = self.pace_interval_us(bytes);
        let base = self.next_send_us.max(now_us);
        self.last_scheduled_us = base;
        self.next_send_us = base.saturating_add(interval);
        self.paced_packets_total = self.paced_packets_total.saturating_add(1);
    }

    #[inline]
    fn next_send_time_us(&self) -> u64 {
        self.next_send_us
    }

    #[inline]
    fn update_bandwidth_bps(&mut self, estimated_bps: u64) {
        self.estimated_bps = estimated_bps.max(MIN_ESTIMATED_BPS);
    }
}
